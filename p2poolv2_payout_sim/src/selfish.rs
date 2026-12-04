// SPDX-FileCopyrightText: 2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Selfish mining against the share chain's fork choice and uncle rules
//! (upstream issue #162, `docs/known-attacks.md`).
//!
//! One attacker with a fixed part of the pool's hashrate withholds shares
//! and publishes them when that pays, against honest miners who follow the
//! share chain's rules. Every share is kept in an explicit tree with its
//! parent, height, owner, uncles and chain work, so the rules are applied as
//! the node applies them rather than as a Markov chain of leads:
//!
//! - A share's chain work is its parent's, plus its own, plus under
//!   [`Rules::UncleWork`] the own work of each uncle it names
//!   (`organise_header.rs`). Every share here has the same work, 1.
//! - Honest miners mine on the published share with the most chain work and
//!   keep the first seen on a tie (`should_extend_candidates`,
//!   `should_reorg_candidate`), except that a part `gamma` of them mine on
//!   a share the attacker publishes to tie the honest tip, as in Eyal and
//!   Sirer's model.
//! - Honest shares name uncles as `find_uncles` picks them: siblings of the
//!   nephew's three nearest ancestors, not named by those ancestors, most
//!   chain work first, then lowest hash, at most `MAX_UNCLES`.
//! - The attacker names any uncle that validation accepts
//!   (`validate_uncle_positions`): one to `MAX_UNCLES_DEPTH` heights below
//!   the nephew, not one of its three nearest ancestors, not named by them.
//!   It needs no parent on the nephew's chain, so the attacker can name
//!   honest shares that are on the public chain its private chain races.
//! - [`Rules::SiblingUncles`], proposed here, adds one rule: an uncle must be
//!   a sibling of one of the nephew's three nearest ancestors, which is what
//!   `find_uncles` picks for honest shares anyway.
//! - The final chain pays each of its shares 1, each uncle 9/10 to the
//!   uncle's owner and 1/10 to the nephew's owner (`pplns_window.rs`).
//!
//! Each step one share is found, the attacker's with probability `alpha`.
//! There is no latency and so no stale share between honest miners; weak
//! shares are left out, as their work never counts in fork choice; the
//! Bitcoin Cash blocks the pool finds are taken to pay the final chain's
//! window, which is long against any fork here.
//!
//! The attacker's strategies are Eyal and Sirer's SM1 and Nayak et al.'s
//! stubborn variations (lead, equal fork, trail by `j`), with leads counted
//! in chain work, each with three ways of naming honest uncles. The best of
//! them is a lower bound on what withholding can earn, not the optimum.

use crate::report::{markdown_table, pool_percent};
use crate::tables::parallel_map;
use p2poolv2_netsim::constants::{MAX_UNCLES, MAX_UNCLES_DEPTH, UNCLE_PAID_FRACTION};
use p2poolv2_netsim::random::SimulationRandom;
use std::cmp::Reverse;
use std::collections::VecDeque;

/// Shares found in each run of the tables.
pub const SHARES_PER_RUN: u64 = 400_000;

/// The attacker's parts of the pool's hashrate.
pub const ATTACKER_FRACTIONS: [f64; 9] = [0.05, 0.10, 0.15, 0.20, 0.25, 0.30, 0.35, 0.40, 0.45];

/// Parts of the honest hashrate that mine on the attacker's share when it
/// publishes one that ties the honest tip (Eyal and Sirer's `gamma`).
pub const GAMMAS: [f64; 3] = [0.0, 0.5, 1.0];

/// A gain above this is taken as withholding that pays.
pub const PAYING_GAIN: f64 = 0.01;

/// Trail depths `j` of the trail-stubborn strategies.
const TRAILS: [u64; 5] = [0, 1, 2, 4, 8];

/// No share: the parent of genesis.
const NO_SHARE: u32 = u32::MAX;

/// The genesis share's index.
const GENESIS: u32 = 0;

/// The most uncles a nephew's nearest ancestors can name between them.
const ANCESTRY_UNCLES: usize = MAX_UNCLES_DEPTH * MAX_UNCLES;

/// Who found a share.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Owner {
    /// The withholding miner.
    Attacker,
    /// Everyone else.
    Honest,
}

/// The fork choice and uncle rules of a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rules {
    /// No uncles; a chain's work is its shares' work. For the check
    /// against Eyal and Sirer.
    Bitcoin,
    /// Uncles paid, but their work not in fork choice: the Bitcoin Cash
    /// share chain (#234), and upstream's before commit 604fe3ce.
    UnclesPaid,
    /// Uncles paid, and their work in their nephew's chain work: upstream's
    /// share chain since commit 604fe3ce, and Bitcoin Cash's before #234.
    UncleWork,
    /// Uncle work in fork choice with one more uncle rule, proposed here: an
    /// uncle must be a sibling of one of the nephew's three nearest
    /// ancestors, as `find_uncles` picks them.
    SiblingUncles,
}

impl Rules {
    /// Every rule set, in table order.
    pub const ALL: [Rules; 4] = [
        Rules::Bitcoin,
        Rules::UnclesPaid,
        Rules::UncleWork,
        Rules::SiblingUncles,
    ];

    /// Name in tables.
    pub fn name(&self) -> &'static str {
        match self {
            Rules::Bitcoin => "Bitcoin (no uncles)",
            Rules::UnclesPaid => "uncles paid, not in fork choice",
            Rules::UncleWork => "uncle work in fork choice (upstream)",
            Rules::SiblingUncles => "uncle work, uncles only siblings (proposed)",
        }
    }

    /// Whether shares name uncles.
    pub fn names_uncles(&self) -> bool {
        !matches!(self, Rules::Bitcoin)
    }

    /// Whether an uncle's work counts in its nephew's chain work.
    pub fn counts_uncle_work(&self) -> bool {
        matches!(self, Rules::UncleWork | Rules::SiblingUncles)
    }

    /// Whether an uncle must be a sibling of one of the nephew's three
    /// nearest ancestors.
    pub fn siblings_only(&self) -> bool {
        matches!(self, Rules::SiblingUncles)
    }

    /// The ways of naming honest uncles worth trying: naming them only
    /// helps when their work counts.
    fn absorbs(&self) -> &'static [Absorb] {
        if self.counts_uncle_work() {
            &[Absorb::Never, Absorb::WhenBehind, Absorb::Always]
        } else {
            &[Absorb::Never]
        }
    }
}

/// When the attacker's withheld shares name honest shares as uncles. Its
/// own published shares it always names first: they pay it in full.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Absorb {
    /// Never: an honest uncle pays honest miners 9/10.
    Never,
    /// Only on a share found while behind or tied, for the work.
    WhenBehind,
    /// On every share.
    Always,
}

/// Which honest shares a withheld share names as uncles. It names its own
/// published shares first whatever this says: they pay it in full.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Naming {
    /// None.
    Own,
    /// Those on the public chain it races, and those an honest share on its
    /// parent could name: the ones the MDP's states follow.
    Racing,
    /// Every one validation accepts.
    AnyHonest,
}

/// A withholding strategy: SM1 with Nayak et al.'s stubborn variations,
/// leads counted in chain work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Strategy {
    /// Lead-stubborn: when an honest share leaves it one ahead, publish
    /// only enough to tie instead of overriding.
    pub lead_stubborn: bool,
    /// Equal-fork-stubborn: after tying, keep the next own share withheld
    /// instead of publishing it to win.
    pub equal_fork_stubborn: bool,
    /// Trail-stubborn: keep racing until more than this far behind.
    pub trail: u64,
    /// When withheld shares name honest uncles.
    pub absorb: Absorb,
}

impl Strategy {
    /// Eyal and Sirer's SM1.
    pub const SM1: Strategy = Strategy {
        lead_stubborn: false,
        equal_fork_stubborn: false,
        trail: 0,
        absorb: Absorb::Never,
    };

    /// Name in tables: SM1, or the stubborn letters (L, F, T`j`), then how
    /// it names honest uncles.
    pub fn name(&self) -> String {
        let mut name = String::new();
        if self.lead_stubborn {
            name.push('L');
        }
        if self.equal_fork_stubborn {
            name.push('F');
        }
        if self.trail > 0 {
            name.push_str(&format!("T{}", self.trail));
        }
        if name.is_empty() {
            name.push_str("SM1");
        }
        match self.absorb {
            Absorb::Never => {}
            Absorb::WhenBehind => name.push_str(", absorbs behind"),
            Absorb::Always => name.push_str(", absorbs"),
        }
        name
    }
}

/// What the attacker does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Plan {
    /// Mine and publish as an honest miner: the baseline.
    Honest,
    /// Withhold by a strategy.
    Withhold(Strategy),
}

impl Plan {
    /// Every plan tried under `rules`: honest, then each strategy.
    pub fn all(rules: Rules) -> Vec<Plan> {
        let mut plans = vec![Plan::Honest];
        [false, true].into_iter().for_each(|lead_stubborn| {
            [false, true].into_iter().for_each(|equal_fork_stubborn| {
                TRAILS.into_iter().for_each(|trail| {
                    rules.absorbs().iter().for_each(|&absorb| {
                        plans.push(Plan::Withhold(Strategy {
                            lead_stubborn,
                            equal_fork_stubborn,
                            trail,
                            absorb,
                        }));
                    });
                });
            });
        });
        plans
    }

    /// Name in tables.
    pub fn name(&self) -> String {
        match self {
            Plan::Honest => "honest".to_string(),
            Plan::Withhold(strategy) => strategy.name(),
        }
    }
}

/// One share of the tree.
#[derive(Debug, Clone, Copy)]
struct Share {
    parent: u32,
    height: u32,
    owner: Owner,
    uncles: [u32; MAX_UNCLES],
    uncle_count: u8,
    chain_work: u64,
    /// Stands in for the share's hash in `find_uncles`' tie-break.
    hash: u64,
    published: bool,
}

/// A nephew's nearest ancestors and the uncles they name.
#[derive(Debug, Clone, Copy)]
struct RecentAncestry {
    shares: [u32; MAX_UNCLES_DEPTH],
    share_count: usize,
    named: [u32; ANCESTRY_UNCLES],
    named_count: usize,
}

impl RecentAncestry {
    fn contains(&self, id: u32) -> bool {
        self.shares[..self.share_count].contains(&id)
    }

    fn names(&self, id: u32) -> bool {
        self.named[..self.named_count].contains(&id)
    }
}

/// Every share found, with genesis at index 0.
#[derive(Debug, Clone)]
pub struct ShareTree {
    rules: Rules,
    shares: Vec<Share>,
    by_height: Vec<Vec<u32>>,
}

impl ShareTree {
    /// A tree holding only genesis.
    pub fn new(rules: Rules) -> Self {
        let genesis = Share {
            parent: NO_SHARE,
            height: 0,
            owner: Owner::Honest,
            uncles: [NO_SHARE; MAX_UNCLES],
            uncle_count: 0,
            chain_work: 0,
            hash: 0,
            published: true,
        };
        Self {
            rules,
            shares: vec![genesis],
            by_height: vec![vec![GENESIS]],
        }
    }

    /// The genesis share.
    pub fn genesis(&self) -> u32 {
        GENESIS
    }

    /// Add a share on `parent` naming `uncles`; returns its index.
    pub fn add(
        &mut self,
        parent: u32,
        owner: Owner,
        uncles: &[u32],
        hash: u64,
        published: bool,
    ) -> u32 {
        assert!(uncles.len() <= MAX_UNCLES, "too many uncles");
        let parent_share = self.shares[parent as usize];
        let height = parent_share.height + 1;
        let uncle_work = if self.rules.counts_uncle_work() {
            uncles.len() as u64
        } else {
            0
        };
        let mut named = [NO_SHARE; MAX_UNCLES];
        named[..uncles.len()].copy_from_slice(uncles);
        let id = u32::try_from(self.shares.len()).expect("fewer shares than u32::MAX");
        self.shares.push(Share {
            parent,
            height,
            owner,
            uncles: named,
            uncle_count: uncles.len() as u8,
            chain_work: parent_share.chain_work + 1 + uncle_work,
            hash,
            published,
        });
        let level = height as usize;
        if self.by_height.len() == level {
            self.by_height.push(Vec::new());
        }
        self.by_height[level].push(id);
        id
    }

    /// A share's chain work.
    pub fn chain_work(&self, id: u32) -> u64 {
        self.shares[id as usize].chain_work
    }

    /// A share's height.
    pub fn height(&self, id: u32) -> u32 {
        self.shares[id as usize].height
    }

    /// A share's parent.
    pub fn parent(&self, id: u32) -> u32 {
        self.shares[id as usize].parent
    }

    /// Who found a share.
    pub fn owner(&self, id: u32) -> Owner {
        self.shares[id as usize].owner
    }

    /// The uncles a share names.
    pub fn uncles(&self, id: u32) -> &[u32] {
        let share = &self.shares[id as usize];
        &share.uncles[..share.uncle_count as usize]
    }

    /// Whether a share is published.
    pub fn is_published(&self, id: u32) -> bool {
        self.shares[id as usize].published
    }

    /// Shares found, genesis left out.
    pub fn found(&self) -> usize {
        self.shares.len() - 1
    }

    fn publish(&mut self, id: u32) {
        self.shares[id as usize].published = true;
    }

    /// The parent and the two shares above it, and the uncles they name:
    /// what `collect_recent_ancestry` and `find_uncles` read.
    fn recent_ancestry(&self, parent: u32) -> RecentAncestry {
        let mut ancestry = RecentAncestry {
            shares: [NO_SHARE; MAX_UNCLES_DEPTH],
            share_count: 0,
            named: [NO_SHARE; ANCESTRY_UNCLES],
            named_count: 0,
        };
        let mut current = parent;
        while ancestry.share_count < MAX_UNCLES_DEPTH && current != NO_SHARE {
            ancestry.shares[ancestry.share_count] = current;
            ancestry.share_count += 1;
            self.uncles(current).iter().for_each(|&uncle| {
                ancestry.named[ancestry.named_count] = uncle;
                ancestry.named_count += 1;
            });
            current = self.parent(current);
        }
        ancestry
    }

    /// The uncles an honest node names for a share on `base`, as
    /// `find_uncles` picks them: published children of the three shares
    /// above `base` that are not on its ancestry and not named by it, most
    /// chain work first, then lowest hash.
    pub fn honest_uncles(&self, base: u32) -> Vec<u32> {
        let ancestry = self.recent_ancestry(base);
        let mut candidates: Vec<u32> = Vec::with_capacity(2 * MAX_UNCLES);
        ancestry.shares[..ancestry.share_count]
            .iter()
            .for_each(|&ancestor| {
                let parent = self.parent(ancestor);
                if parent == NO_SHARE {
                    return;
                }
                self.by_height[self.height(ancestor) as usize]
                    .iter()
                    .filter(|&&sibling| {
                        sibling != ancestor
                            && self.parent(sibling) == parent
                            && self.is_published(sibling)
                            && !ancestry.names(sibling)
                    })
                    .for_each(|&sibling| candidates.push(sibling));
            });
        candidates.sort_by_key(|&id| (Reverse(self.chain_work(id)), self.shares[id as usize].hash));
        candidates.truncate(MAX_UNCLES);
        candidates
    }

    /// The uncles the attacker names for a share on `parent`: any published
    /// share validation accepts, its own first, then the honest ones
    /// `naming` allows, deepest first. `public_tip` is the honest tip its
    /// private chain races.
    pub fn attacker_uncles(&self, parent: u32, naming: Naming, public_tip: u32) -> Vec<u32> {
        let ancestry = self.recent_ancestry(parent);
        let nephew_height = self.height(parent) + 1;
        let lowest = nephew_height.saturating_sub(MAX_UNCLES_DEPTH as u32).max(1);
        let public = if naming == Naming::Racing {
            self.chain_down_to(public_tip, lowest)
        } else {
            Vec::new()
        };
        let mut own: Vec<u32> = Vec::with_capacity(2 * MAX_UNCLES);
        let mut honest: Vec<u32> = Vec::new();
        (lowest..nephew_height).for_each(|height| {
            self.by_height[height as usize]
                .iter()
                .filter(|&&id| {
                    self.is_published(id)
                        && !ancestry.contains(id)
                        && !ancestry.names(id)
                        && (!self.rules.siblings_only() || self.is_sibling(id, &ancestry))
                })
                .for_each(|&id| match (self.owner(id), naming) {
                    (Owner::Attacker, _) => own.push(id),
                    (Owner::Honest, Naming::AnyHonest) => honest.push(id),
                    (Owner::Honest, Naming::Racing)
                        if public.contains(&id) || self.is_sibling(id, &ancestry) =>
                    {
                        honest.push(id)
                    }
                    (Owner::Honest, _) => {}
                });
        });
        own.extend(honest);
        own.truncate(MAX_UNCLES);
        own
    }

    /// Whether `id` is a sibling of one of the shares in `ancestry`.
    fn is_sibling(&self, id: u32, ancestry: &RecentAncestry) -> bool {
        let parent = self.parent(id);
        ancestry.shares[..ancestry.share_count]
            .iter()
            .any(|&ancestor| ancestor != id && self.parent(ancestor) == parent)
    }

    /// The shares of the chain ending at `tip`, from the tip down to height
    /// `lowest`.
    fn chain_down_to(&self, tip: u32, lowest: u32) -> Vec<u32> {
        let mut chain = Vec::with_capacity(MAX_UNCLES_DEPTH);
        let mut current = tip;
        while current != NO_SHARE && self.height(current) >= lowest {
            chain.push(current);
            current = self.parent(current);
        }
        chain
    }

    /// What the chain ending at `tip` pays the attacker and honest miners,
    /// in shares: 1 for each share, 9/10 of an uncle to its owner and 1/10
    /// to its nephew's owner. Genesis is not paid.
    pub fn credit(&self, tip: u32) -> Credit {
        let mut credit = Credit::default();
        let mut current = tip;
        while current != GENESIS && current != NO_SHARE {
            let owner = self.owner(current);
            credit.add(owner, 1.0);
            credit.chain_shares += 1;
            self.uncles(current).iter().for_each(|&uncle| {
                credit.add(self.owner(uncle), UNCLE_PAID_FRACTION);
                credit.add(owner, 1.0 - UNCLE_PAID_FRACTION);
                credit.uncles += 1;
            });
            current = self.parent(current);
        }
        credit
    }
}

/// What a chain pays.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Credit {
    /// Shares' worth paid to the attacker.
    pub attacker: f64,
    /// Shares' worth paid to honest miners.
    pub honest: f64,
    /// Shares on the chain.
    pub chain_shares: u64,
    /// Uncles the chain names.
    pub uncles: u64,
}

impl Credit {
    fn add(&mut self, owner: Owner, amount: f64) {
        match owner {
            Owner::Attacker => self.attacker += amount,
            Owner::Honest => self.honest += amount,
        }
    }
}

/// What one run measured.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Outcome {
    /// The attacker's part of the shares found.
    pub attacker_found: f64,
    /// The attacker's part of what the final chain pays.
    pub attacker_revenue: f64,
    /// Shares found that the final chain pays nothing for, over all found.
    pub unpaid: f64,
}

impl Outcome {
    /// The attacker's revenue over its fair part, less one: positive when
    /// withholding pays.
    pub fn gain(&self) -> f64 {
        self.attacker_revenue / self.attacker_found - 1.0
    }
}

/// One race: the tree, the honest tip and the attacker's state.
pub(crate) struct Race {
    tree: ShareTree,
    plan: Plan,
    alpha: f64,
    gamma: f64,
    /// The published share with the most chain work, first seen on a tie.
    best: u32,
    /// A share the attacker published with the best share's chain work.
    contender: Option<u32>,
    /// The share the attacker mines on.
    attacker_tip: u32,
    /// The attacker's withheld shares, oldest first, each the parent of the
    /// next.
    private: VecDeque<u32>,
    /// Who finds each share: the same in every plan of a cell.
    finders: SimulationRandom,
    /// Hashes and the honest side of each tie.
    random: SimulationRandom,
}

impl Race {
    pub(crate) fn new(
        rules: Rules,
        plan: Plan,
        alpha: f64,
        gamma: f64,
        random: &SimulationRandom,
    ) -> Self {
        let tree = ShareTree::new(rules);
        let genesis = tree.genesis();
        Self {
            tree,
            plan,
            alpha,
            gamma,
            best: genesis,
            contender: None,
            attacker_tip: genesis,
            private: VecDeque::new(),
            finders: random.branch(0),
            random: random.branch(1),
        }
    }

    fn step(&mut self) {
        if self.attacker_is_next() {
            self.attacker_finds();
        } else {
            self.honest_finds();
        }
    }

    /// Draw who finds the next share: the attacker with probability
    /// `alpha`.
    pub(crate) fn attacker_is_next(&mut self) -> bool {
        self.finders.next_bool(self.alpha)
    }

    /// The attacker's tip's chain work less the honest tip's.
    pub(crate) fn lead(&self) -> i64 {
        self.tree.chain_work(self.attacker_tip) as i64 - self.tree.chain_work(self.best) as i64
    }

    /// The share an honest miner mines on.
    fn honest_parent(&mut self) -> u32 {
        match self.contender {
            Some(contender) if self.random.next_bool(self.gamma) => contender,
            _ => self.best,
        }
    }

    fn honest_uncles(&self, parent: u32) -> Vec<u32> {
        if self.tree.rules.names_uncles() {
            self.tree.honest_uncles(parent)
        } else {
            Vec::new()
        }
    }

    fn honest_finds(&mut self) {
        self.honest_share();
        if let Plan::Withhold(strategy) = self.plan {
            self.after_honest_share(strategy);
        }
    }

    /// An honest miner finds a share and publishes it; true when it mined on
    /// the attacker's side of a tie.
    pub(crate) fn honest_share(&mut self) -> bool {
        let parent = self.honest_parent();
        let uncles = self.honest_uncles(parent);
        let hash = self.random.next_u64();
        let id = self.tree.add(parent, Owner::Honest, &uncles, hash, true);
        let on_contender = self.contender == Some(parent);
        self.on_published(id);
        on_contender
    }

    fn attacker_finds(&mut self) {
        match self.plan {
            Plan::Honest => {
                let parent = self.honest_parent();
                let uncles = self.honest_uncles(parent);
                let hash = self.random.next_u64();
                let id = self.tree.add(parent, Owner::Attacker, &uncles, hash, true);
                self.on_published(id);
            }
            Plan::Withhold(strategy) => self.attacker_withholds(strategy),
        }
    }

    fn attacker_withholds(&mut self, strategy: Strategy) {
        let parent = self.attacker_tip;
        let lead = self.lead();
        let absorb_honest = match strategy.absorb {
            Absorb::Never => false,
            Absorb::WhenBehind => lead < 0 || (lead == 0 && parent != self.best),
            Absorb::Always => true,
        };
        let on_own_tie = self.contender == Some(parent);
        self.withhold(if absorb_honest {
            Naming::AnyHonest
        } else {
            Naming::Own
        });
        // Caught up from behind, it keeps the share: honest miners saw their
        // tip first, so a tie published now would win none of them.
        if self.lead() > 0 && on_own_tie && self.private.len() == 1 && !strategy.equal_fork_stubborn
        {
            // The share after a tie it published wins the tie.
            self.publish_all();
        }
    }

    fn after_honest_share(&mut self, strategy: Strategy) {
        if self.private.is_empty() {
            self.attacker_tip = self.best;
            return;
        }
        let lead = self.lead();
        if lead < -(strategy.trail as i64) {
            self.adopt();
        } else if lead < 0 {
            // Trail-stubborn: keep racing.
        } else if lead == 0 || (lead == 1 && !strategy.lead_stubborn) {
            // Tie the honest tip, or override it while one ahead.
            self.publish_all();
        } else {
            self.publish_to_match();
        }
    }

    /// The attacker finds a share on its tip and withholds it, naming the
    /// honest shares `naming` allows as uncles.
    pub(crate) fn withhold(&mut self, naming: Naming) {
        let parent = self.attacker_tip;
        let uncles = if self.tree.rules.names_uncles() {
            self.tree.attacker_uncles(parent, naming, self.best)
        } else {
            Vec::new()
        };
        let hash = self.random.next_u64();
        let id = self.tree.add(parent, Owner::Attacker, &uncles, hash, false);
        self.private.push_back(id);
        self.attacker_tip = id;
    }

    /// Shares the attacker withholds.
    pub(crate) fn withheld(&self) -> usize {
        self.private.len()
    }

    /// Publish the `count` oldest withheld shares.
    pub(crate) fn publish_oldest(&mut self, count: usize) {
        (0..count).for_each(|_| {
            let id = self
                .private
                .pop_front()
                .expect("publishes only shares it withholds");
            self.publish(id);
        });
    }

    /// Give up the race: publish the withheld shares, which can still be
    /// uncles, and mine on the honest tip.
    pub(crate) fn adopt(&mut self) {
        self.publish_all();
        self.attacker_tip = self.best;
    }

    fn publish_all(&mut self) {
        while let Some(id) = self.private.pop_front() {
            self.publish(id);
        }
    }

    /// Publish withheld shares, oldest first, until the last one published
    /// has at least the honest tip's chain work.
    fn publish_to_match(&mut self) {
        let target = self.tree.chain_work(self.best);
        while let Some(id) = self.private.pop_front() {
            self.publish(id);
            if self.tree.chain_work(id) >= target {
                break;
            }
        }
    }

    fn publish(&mut self, id: u32) {
        self.tree.publish(id);
        self.on_published(id);
    }

    /// Honest fork choice: strictly more chain work moves the tip; equal
    /// chain work leaves the first seen and makes a contender.
    fn on_published(&mut self, id: u32) {
        let work = self.tree.chain_work(id);
        let best_work = self.tree.chain_work(self.best);
        if work > best_work {
            self.best = id;
            self.contender = None;
        } else if work == best_work && id != self.best {
            self.contender = Some(id);
        }
    }

    /// The chain the run ends on: the most chain work among published shares
    /// and the attacker's withheld tip.
    fn final_tip(&self) -> u32 {
        if self.tree.chain_work(self.attacker_tip) > self.tree.chain_work(self.best) {
            self.attacker_tip
        } else {
            self.best
        }
    }

    pub(crate) fn outcome(&self) -> Outcome {
        let credit = self.tree.credit(self.final_tip());
        let found = self.tree.found() as f64;
        let attacker_found = self
            .tree
            .shares
            .iter()
            .skip(1)
            .filter(|share| share.owner == Owner::Attacker)
            .count() as f64;
        let paid = credit.attacker + credit.honest;
        Outcome {
            attacker_found: attacker_found / found,
            attacker_revenue: credit.attacker / paid,
            unpaid: 1.0 - paid / found,
        }
    }
}

/// Run `shares` steps of one plan. Plans run from the same `random` see
/// the same sequence of finders.
pub fn run(
    rules: Rules,
    plan: Plan,
    alpha: f64,
    gamma: f64,
    shares: u64,
    random: &SimulationRandom,
) -> Outcome {
    let mut race = Race::new(rules, plan, alpha, gamma, random);
    (0..shares).for_each(|_| race.step());
    race.outcome()
}

/// Eyal and Sirer's closed form for SM1's revenue under Bitcoin's rules
/// (*Majority is not Enough*, 2014, equation 8).
pub fn eyal_sirer_revenue(alpha: f64, gamma: f64) -> f64 {
    let honest = 1.0 - alpha;
    let numerator =
        alpha * honest * honest * (4.0 * alpha + gamma * (1.0 - 2.0 * alpha)) - alpha.powi(3);
    let denominator = 1.0 - alpha * (1.0 + (2.0 - alpha) * alpha);
    numerator / denominator
}

/// One run of the grid.
#[derive(Debug, Clone, Copy)]
struct Job {
    rules: Rules,
    plan: Plan,
    alpha: f64,
    gamma: f64,
    cell: u64,
}

/// The best plan of one cell and what it measured.
#[derive(Debug, Clone)]
struct Best {
    plan: Plan,
    outcome: Outcome,
}

/// Every grid run's outcome, by rules, attacker part and gamma.
struct Grid {
    jobs: Vec<Job>,
    outcomes: Vec<Outcome>,
}

impl Grid {
    fn run(seed: u64, shares: u64) -> Self {
        let mut jobs = Vec::new();
        Rules::ALL.into_iter().for_each(|rules| {
            ATTACKER_FRACTIONS
                .iter()
                .enumerate()
                .for_each(|(alpha_index, &alpha)| {
                    GAMMAS.iter().enumerate().for_each(|(gamma_index, &gamma)| {
                        let cell = (alpha_index * GAMMAS.len() + gamma_index) as u64;
                        Plan::all(rules).into_iter().for_each(|plan| {
                            jobs.push(Job {
                                rules,
                                plan,
                                alpha,
                                gamma,
                                cell,
                            });
                        });
                    });
                });
        });
        let base = SimulationRandom::from_seed(seed);
        let outcomes = parallel_map(&jobs, |job| {
            run(
                job.rules,
                job.plan,
                job.alpha,
                job.gamma,
                shares,
                &base.branch(job.cell),
            )
        });
        Self { jobs, outcomes }
    }

    fn cell(&self, rules: Rules, alpha: f64, gamma: f64) -> impl Iterator<Item = (Plan, Outcome)> {
        self.jobs
            .iter()
            .zip(self.outcomes.iter())
            .filter(move |(job, _)| job.rules == rules && job.alpha == alpha && job.gamma == gamma)
            .map(|(job, outcome)| (job.plan, *outcome))
    }

    fn outcome(&self, rules: Rules, plan: Plan, alpha: f64, gamma: f64) -> Outcome {
        self.cell(rules, alpha, gamma)
            .find(|(cell_plan, _)| *cell_plan == plan)
            .map(|(_, outcome)| outcome)
            .expect("every plan ran in every cell")
    }

    /// The withholding plan with the highest gain in a cell.
    fn best_withholding(&self, rules: Rules, alpha: f64, gamma: f64) -> Best {
        self.cell(rules, alpha, gamma)
            .filter(|(plan, _)| *plan != Plan::Honest)
            .map(|(plan, outcome)| Best { plan, outcome })
            .max_by(|left, right| left.outcome.gain().total_cmp(&right.outcome.gain()))
            .expect("every cell has withholding plans")
    }
}

/// A gain as a signed percentage with one decimal.
fn signed_percent(fraction: f64) -> String {
    format!("{:+.1}%", fraction * 100.0)
}

/// A fraction as a percentage with one decimal.
fn one_decimal_percent(fraction: f64) -> String {
    format!("{:.1}%", fraction * 100.0)
}

/// The selfish mining tables: the check against Eyal and Sirer, the best
/// strategy under each rule set, what it costs the pool, and where
/// withholding starts to pay.
pub fn selfish_mining(seed: u64) -> String {
    tables(seed, SHARES_PER_RUN)
}

/// The selfish mining tables with `shares` found in each run.
fn tables(seed: u64, shares: u64) -> String {
    let grid = Grid::run(seed, shares);
    let mut text = String::new();
    text.push_str(&check_table(&grid));
    Rules::ALL.into_iter().for_each(|rules| {
        text.push_str(&format!(
            "\n### Best strategy: {}\n\nThe attacker's revenue over its part of the shares found, less one, for the best of {} withholding strategies.\n\n",
            rules.name(),
            Plan::all(rules).len() - 1
        ));
        text.push_str(&best_table(&grid, rules));
    });
    text.push_str("\n### Shares the final chain pays nothing for (best strategy, gamma 0.5)\n\n");
    text.push_str(&unpaid_table(&grid));
    text.push_str(&format!(
        "\n### Smallest attacker part where withholding gains more than {}\n\n",
        one_decimal_percent(PAYING_GAIN)
    ));
    text.push_str(&threshold_table(&grid));
    text
}

fn check_table(grid: &Grid) -> String {
    let mut headers = vec!["attacker".to_string()];
    GAMMAS.iter().for_each(|gamma| {
        headers.push(format!("gamma {gamma} simulated"));
        headers.push(format!("gamma {gamma} formula"));
    });
    let rows: Vec<Vec<String>> = ATTACKER_FRACTIONS
        .iter()
        .map(|&alpha| {
            let mut row = vec![pool_percent(alpha)];
            GAMMAS.iter().for_each(|&gamma| {
                let outcome =
                    grid.outcome(Rules::Bitcoin, Plan::Withhold(Strategy::SM1), alpha, gamma);
                row.push(one_decimal_percent(outcome.attacker_revenue));
                row.push(one_decimal_percent(eyal_sirer_revenue(alpha, gamma)));
            });
            row
        })
        .collect();
    let header_cells: Vec<&str> = headers.iter().map(String::as_str).collect();
    format!(
        "### Check: SM1 under Bitcoin's rules against Eyal and Sirer\n\nThe attacker's revenue, simulated and from the closed form.\n\n{}",
        markdown_table(&header_cells, &rows)
    )
}

fn best_table(grid: &Grid, rules: Rules) -> String {
    let mut headers = vec!["attacker".to_string()];
    GAMMAS
        .iter()
        .for_each(|gamma| headers.push(format!("gamma {gamma}")));
    let rows: Vec<Vec<String>> = ATTACKER_FRACTIONS
        .iter()
        .map(|&alpha| {
            let mut row = vec![pool_percent(alpha)];
            GAMMAS.iter().for_each(|&gamma| {
                let best = grid.best_withholding(rules, alpha, gamma);
                row.push(format!(
                    "{} ({})",
                    signed_percent(best.outcome.gain()),
                    best.plan.name()
                ));
            });
            row
        })
        .collect();
    let header_cells: Vec<&str> = headers.iter().map(String::as_str).collect();
    markdown_table(&header_cells, &rows)
}

fn unpaid_table(grid: &Grid) -> String {
    let mut headers = vec!["attacker".to_string()];
    Rules::ALL
        .iter()
        .for_each(|rules| headers.push(rules.name().to_string()));
    let rows: Vec<Vec<String>> = ATTACKER_FRACTIONS
        .iter()
        .map(|&alpha| {
            let mut row = vec![pool_percent(alpha)];
            Rules::ALL.into_iter().for_each(|rules| {
                let best = grid.best_withholding(rules, alpha, 0.5);
                row.push(one_decimal_percent(best.outcome.unpaid));
            });
            row
        })
        .collect();
    let header_cells: Vec<&str> = headers.iter().map(String::as_str).collect();
    markdown_table(&header_cells, &rows)
}

fn threshold_table(grid: &Grid) -> String {
    let mut headers = vec!["rules".to_string()];
    GAMMAS
        .iter()
        .for_each(|gamma| headers.push(format!("gamma {gamma}")));
    let rows: Vec<Vec<String>> = Rules::ALL
        .into_iter()
        .map(|rules| {
            let mut row = vec![rules.name().to_string()];
            GAMMAS.iter().for_each(|&gamma| {
                let paying = ATTACKER_FRACTIONS.iter().find(|&&alpha| {
                    grid.best_withholding(rules, alpha, gamma).outcome.gain() > PAYING_GAIN
                });
                row.push(match paying {
                    Some(&alpha) if alpha == ATTACKER_FRACTIONS[0] => {
                        format!("{} or less", pool_percent(alpha))
                    }
                    Some(&alpha) => pool_percent(alpha),
                    None => format!(
                        "above {}",
                        pool_percent(ATTACKER_FRACTIONS[ATTACKER_FRACTIONS.len() - 1])
                    ),
                });
            });
            row
        })
        .collect();
    let header_cells: Vec<&str> = headers.iter().map(String::as_str).collect();
    markdown_table(&header_cells, &rows)
}

#[cfg(test)]
mod tests;
