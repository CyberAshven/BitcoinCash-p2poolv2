// SPDX-FileCopyrightText: 2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The best selfish mining attack against the share chain's rules: a Markov
//! decision process in the manner of Sapirshtein, Sompolinsky and Zohar
//! (*Optimal Selfish Mining Strategies in Bitcoin*, FC 2016), extended with
//! the share chain's uncles (upstream issue #162).
//!
//! [`crate::selfish`] runs a family of strategies on an explicit share tree.
//! This model finds the policy that earns the attacker the largest part of
//! what the chain pays, over every policy its state can tell apart:
//!
//! - The attacker's shares and the honest shares since the share both build
//!   on (the fork point), and whether the last share found was honest (a tie
//!   published now wins `gamma` of the honest hashrate), the attacker's (a
//!   tie wins none, as honest miners saw their tip first), or a tie is
//!   running, as in Sapirshtein et al.
//! - Under rules with uncles, the uncles that change chain work or pay:
//!   honest shares that the attacker's chain names as uncles, whether the
//!   honest branch names the attacker's first share once it is published
//!   (`find_uncles` names siblings), and the orphans of earlier races that
//!   shares on the fork point can still name, by how far below it they are,
//!   and which of them the attacker's chain names.
//!
//! The actions are Sapirshtein et al.'s: adopt the honest chain, publishing
//! every withheld share, as those may still be paid as uncles; override it
//! with the shortest prefix that has more chain work; match it with the
//! prefix of equal chain work right after an honest share; or wait. Where
//! uncle work counts, the attacker may also wait or override with its next
//! share naming the honest shares in reach as uncles, for their work (after
//! an override, the orphans of the race just won): under uncle work in fork
//! choice those of the public chain it races and the orphans an honest share
//! could name too, under the proposed sibling rule only the race's first
//! honest share and those orphans, the siblings of its chain.
//!
//! The model leaves out some moves of the tree, all the attacker's, so its
//! optimum still bounds what withholding earns from below: a private chain
//! that names honest uncles is published whole, never in part or to tie, and
//! names none while a tie it published runs; a race ends when either side
//! reaches a limit of shares, where the attacker must adopt or override.
//! Under uncle work in fork choice the attacker also never names an honest
//! orphan that no honest share could name, though validation accepts it,
//! nor its own orphans above the fork point; under the sibling rule those
//! are not uncles at all.

use crate::report::{markdown_table, pool_percent};
use crate::selfish::{
    ATTACKER_FRACTIONS, Absorb, GAMMAS, Naming, Outcome, PAYING_GAIN, Plan, Race, Rules, Strategy,
    eyal_sirer_revenue, run,
};
use crate::tables::parallel_map;
use p2poolv2_netsim::constants::{MAX_UNCLES, MAX_UNCLES_DEPTH, UNCLE_PAID_FRACTION};
use p2poolv2_netsim::random::SimulationRandom;
use std::collections::HashMap;
use std::mem;
use std::ops::Add;
use std::ops::Range;

/// Shares on either side at which a race must end, in the tables.
pub const RACE_LIMIT: u8 = 30;

/// Sapirshtein et al.'s limit for their table 2.
pub const PAPER_RACE_LIMIT: u8 = 95;

/// Sapirshtein et al.'s table 2 (Bitcoin's rules, `gamma` 0): the attacker
/// part, SM1's revenue and their optimal policy's revenue.
pub const PAPER_TABLE: [(f64, f64, f64); 7] = [
    (1.0 / 3.0, 1.0 / 3.0, 0.33705),
    (0.35, 0.36650, 0.37077),
    (0.375, 0.42118, 0.42600),
    (0.4, 0.48372, 0.48866),
    (0.425, 0.55801, 0.56808),
    (0.45, 0.65177, 0.66891),
    (0.475, 0.78254, 0.80172),
];

/// Attacker parts of the check against the tree simulation.
const CHECK_FRACTIONS: [f64; 3] = [0.2, 0.3, 0.4];

/// `gamma` of the check against the tree simulation.
const CHECK_GAMMA: f64 = 0.5;

/// Shares found in each tree run of the check.
pub const SHARES_PER_CHECK: u64 = 400_000;

/// Strategies of the check against the tree simulation: SM1 and the lead-
/// and equal-fork-stubborn variations, which this model expresses exactly.
const CHECK_STRATEGIES: [Strategy; 4] = [
    Strategy::SM1,
    Strategy {
        lead_stubborn: true,
        ..Strategy::SM1
    },
    Strategy {
        equal_fork_stubborn: true,
        ..Strategy::SM1
    },
    Strategy {
        lead_stubborn: true,
        equal_fork_stubborn: true,
        ..Strategy::SM1
    },
];

/// Tenths of a share: rewards are kept exact in them.
const TENTHS: u32 = 10;

/// Tenths of a share an uncle pays its owner; its nephew's owner is paid the
/// rest.
const UNCLE_TENTHS: u32 = (UNCLE_PAID_FRACTION * TENTHS as f64) as u32;

/// Depths below the fork point at which an orphan whose parent is on the
/// chain can still be named by a share on the fork point.
const ORPHAN_DEPTHS: u8 = MAX_UNCLES_DEPTH as u8;

/// One bit for each depth in [`ORPHAN_DEPTHS`].
const DEPTH_BITS: u8 = (1 << ORPHAN_DEPTHS) - 1;

/// Honest shares of the race below the attacker's next share that it can
/// name: the heights it reaches.
const REACH: u8 = MAX_UNCLES_DEPTH as u8;

/// Span of the gain bounds at which relative value iteration stops.
const TOLERANCE: f64 = 1e-10;

/// A gain above this is taken as more than zero.
const POSITIVE_GAIN: f64 = 1e-9;

/// Sweeps after which relative value iteration gives up.
const MAX_SWEEPS: usize = 2_000_000;

/// Weight of the new values in each sweep: below one makes every policy's
/// chain aperiodic, which value iteration needs to converge.
const APERIODICITY: f64 = 0.95;

/// Precision of the thresholds, as a part of the pool's hashrate.
const THRESHOLD_PRECISION: f64 = 1e-4;

/// Dinkelbach steps after which the optimum gives up.
const MAX_RATIO_STEPS: usize = 64;

/// The tie state of a race.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Fork {
    /// The last share found was the attacker's: a tie published now wins no
    /// honest miner.
    Irrelevant,
    /// The last share found was honest: a tie published now wins `gamma` of
    /// the honest hashrate.
    Relevant,
    /// A tie the attacker published is running.
    Active,
}

/// Orphans of earlier races that shares on the fork point can still name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Pending {
    Nothing,
    /// The attacker lost the last race: its orphans that its next share on
    /// the fork point names, bit `d` for one `d` shares below the fork
    /// point, and the depth of the one an honest share names too (the race's
    /// first, a sibling of the honest chain), if it can.
    Attacker {
        depths: u8,
        honest_reach: Option<u8>,
    },
    /// The attacker won the last race: honest orphans an honest share on the
    /// fork point names, by depth, and those of them the attacker's chain
    /// names since.
    Honest {
        depths: u8,
        named: u8,
    },
}

/// What the attacker does at a decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Give up the race: mine on the honest tip.
    Adopt,
    /// Publish the shortest prefix with more chain work than the honest tip.
    Override,
    /// Publish the prefix with the honest tip's chain work.
    Match,
    /// Keep mining on the private tip.
    Wait,
    /// Keep mining on the private tip, naming the race's honest shares in
    /// reach as uncles.
    WaitAbsorbing,
    /// Override, and name the honest shares in the next share's reach as
    /// uncles: the orphans of the race just won.
    OverrideAbsorbing,
}

impl Action {
    /// Whether the attacker's next share names the honest shares in reach.
    fn absorbs(self) -> bool {
        matches!(self, Action::WaitAbsorbing | Action::OverrideAbsorbing)
    }
}

/// Who finds the next share.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Event {
    /// The attacker: `alpha`.
    Attacker = 0,
    /// An honest miner, with no tie running: `1 - alpha`.
    Honest = 1,
    /// An honest miner on the attacker's side of a tie: `gamma (1 - alpha)`.
    TieWon = 2,
    /// An honest miner on its own side of a tie: `(1 - gamma)(1 - alpha)`.
    TieLost = 3,
}

impl Event {
    /// Each event's probability, by its number.
    fn probabilities(alpha: f64, gamma: f64) -> [f64; 4] {
        [
            alpha,
            1.0 - alpha,
            gamma * (1.0 - alpha),
            (1.0 - gamma) * (1.0 - alpha),
        ]
    }
}

/// What a race pays, in tenths of a share.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Reward {
    attacker: u32,
    honest: u32,
}

impl Add for Reward {
    type Output = Reward;

    fn add(self, other: Reward) -> Reward {
        Reward {
            attacker: self.attacker + other.attacker,
            honest: self.honest + other.honest,
        }
    }
}

/// Orphan bits `by` shares deeper, those out of reach dropped.
fn deeper(depths: u8, by: u8) -> u8 {
    if by >= ORPHAN_DEPTHS {
        0
    } else {
        (depths << by) & DEPTH_BITS
    }
}

/// A decision point: the race since the fork point, after a share is found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct State {
    /// The attacker's shares since the fork point, published or not.
    attacker_shares: u8,
    /// Honest shares since the fork point.
    honest_shares: u8,
    fork: Fork,
    /// Honest shares of the race the attacker's chain names as uncles.
    absorbed: u8,
    /// Whether the attacker's chain names the honest shares at its tip's
    /// height less two (bit 0) and less one (bit 1).
    named: u8,
    /// Whether the honest branch names the attacker's first share.
    first_named: bool,
    pending: Pending,
}

impl State {
    /// The first decision: nothing found yet.
    const START: State = State {
        attacker_shares: 0,
        honest_shares: 0,
        fork: Fork::Irrelevant,
        absorbed: 0,
        named: 0,
        first_named: false,
        pending: Pending::Nothing,
    };

    /// The attacker's orphans its first share names.
    fn own_orphans(&self) -> u32 {
        match self.pending {
            Pending::Attacker { depths, .. } => depths.count_ones(),
            _ => 0,
        }
    }

    /// Whether the first honest share names an orphan of the attacker.
    fn honest_names_attacker_orphan(&self) -> bool {
        matches!(
            self.pending,
            Pending::Attacker {
                honest_reach: Some(_),
                ..
            }
        )
    }

    /// Honest orphans the first honest share names.
    fn honest_orphans(&self) -> u32 {
        match self.pending {
            Pending::Honest { depths, .. } => depths.count_ones(),
            _ => 0,
        }
    }

    /// Uncle work the attacker's first share adds.
    fn own_orphan_work(&self, rules: Rules) -> u32 {
        if rules.counts_uncle_work() {
            self.own_orphans()
        } else {
            0
        }
    }

    /// Chain work of the attacker's first `prefix` shares above the fork
    /// point. A chain naming honest uncles is only ever taken whole.
    fn attacker_work(&self, rules: Rules, prefix: u8) -> u32 {
        let uncles = if prefix == 0 || !rules.counts_uncle_work() {
            0
        } else if prefix == self.attacker_shares {
            self.own_orphans() + u32::from(self.absorbed)
        } else {
            self.own_orphans()
        };
        u32::from(prefix) + uncles
    }

    /// Chain work of the honest branch above the fork point.
    fn honest_work(&self, rules: Rules) -> u32 {
        let uncles = if self.honest_shares == 0 || !rules.counts_uncle_work() {
            0
        } else {
            u32::from(self.first_named)
                + u32::from(self.honest_names_attacker_orphan())
                + self.honest_orphans()
        };
        u32::from(self.honest_shares) + uncles
    }

    /// The attacker's chain work less the honest branch's.
    fn lead(&self, rules: Rules) -> i64 {
        i64::from(self.attacker_work(rules, self.attacker_shares))
            - i64::from(self.honest_work(rules))
    }

    /// The prefix with the honest branch's chain work: what a match
    /// publishes, or the published part of a running tie.
    fn tying_prefix(&self, rules: Rules) -> Option<u8> {
        if self.absorbed > 0 {
            None
        } else {
            let prefix =
                i64::from(self.honest_work(rules)) - i64::from(self.own_orphan_work(rules));
            u8::try_from(prefix)
                .ok()
                .filter(|&prefix| (1..=self.attacker_shares).contains(&prefix))
        }
    }

    /// The shortest prefix with more chain work than the honest branch.
    fn overriding_prefix(&self, rules: Rules) -> Option<u8> {
        let honest_work = self.honest_work(rules);
        if self.absorbed > 0 {
            (self.attacker_work(rules, self.attacker_shares) > honest_work)
                .then_some(self.attacker_shares)
        } else {
            let prefix =
                (i64::from(honest_work) - i64::from(self.own_orphan_work(rules)) + 1).max(1);
            u8::try_from(prefix)
                .ok()
                .filter(|&prefix| prefix <= self.attacker_shares)
        }
    }

    /// The honest share of the race at `offset` in the reach of the
    /// attacker's next share (its height less three, plus the offset), if
    /// the race has one.
    fn reached_honest_share(&self, offset: u8) -> Option<u8> {
        (u32::from(self.attacker_shares) + u32::from(offset))
            .checked_sub(2)
            .and_then(|index| u8::try_from(index).ok())
            .filter(|&index| index >= 1 && index <= self.honest_shares)
    }

    /// The depth below the fork point of the honest orphan at `offset` in
    /// the reach of the attacker's next share, if one there is still free to
    /// name: one an honest share on the fork point names, a sibling of the
    /// attacker's chain.
    fn reached_orphan(&self, offset: u8) -> Option<u8> {
        match self.pending {
            Pending::Honest { depths, named } => (REACH - 1)
                .checked_sub(self.attacker_shares.saturating_add(offset))
                .filter(|&depth| (depths & !named) & (1 << depth) != 0),
            _ => None,
        }
    }

    /// Bits for the honest shares in the attacker's next share's reach that
    /// it can still name, by offset: the race's (only the first under the
    /// sibling rule) and the honest orphans above.
    fn absorbable(&self, rules: Rules) -> u8 {
        (0..REACH)
            .filter(|&offset| {
                let named = offset < REACH - 1 && self.named & (1 << offset) != 0;
                let race_share = self
                    .reached_honest_share(offset)
                    .filter(|&index| index == 1 || !rules.siblings_only());
                (race_share.is_some() && !named) || self.reached_orphan(offset).is_some()
            })
            .fold(0, |bits, offset| bits | (1 << offset))
    }

    /// Whether the attacker's chain names the race's first honest share.
    fn names_first_honest_share(&self) -> bool {
        (0..REACH - 1).any(|offset| {
            self.reached_honest_share(offset) == Some(1) && self.named & (1 << offset) != 0
        })
    }

    /// The same state with what cannot matter cleared, so equal races are
    /// one state.
    fn canonical(mut self, rules: Rules) -> State {
        let existing = (0..REACH - 1)
            .filter(|&offset| self.reached_honest_share(offset).is_some())
            .fold(0, |bits, offset| bits | (1 << offset));
        self.named &= existing;
        if !rules.names_uncles() {
            self.first_named = false;
            self.pending = Pending::Nothing;
        }
        // Orphans out of the next share's reach are out of every later
        // share's reach, and a win takes them deeper still.
        let in_reach = (1u8 << REACH.saturating_sub(self.attacker_shares)) - 1;
        self.pending = match self.pending {
            Pending::Attacker { depths: 0, .. } | Pending::Honest { depths: 0, .. } => {
                Pending::Nothing
            }
            Pending::Honest { depths, named } => Pending::Honest {
                depths,
                named: named & depths & in_reach,
            },
            pending => pending,
        };
        self
    }

    /// The attacker finds a share on its tip, naming the honest shares in
    /// reach when `absorbing`.
    fn attacker_finds(&self, rules: Rules, absorbing: bool) -> State {
        let absorbed_now = if absorbing { self.absorbable(rules) } else { 0 };
        let one_below = ((self.named | absorbed_now) >> 1) & 1;
        let at_tip = (absorbed_now >> 2) & 1;
        let orphans_now = (0..REACH)
            .filter(|&offset| absorbed_now & (1 << offset) != 0)
            .filter_map(|offset| self.reached_orphan(offset))
            .fold(0, |bits, depth| bits | (1 << depth));
        let pending = match self.pending {
            Pending::Honest { depths, named } => Pending::Honest {
                depths,
                named: named | orphans_now,
            },
            pending => pending,
        };
        State {
            attacker_shares: self.attacker_shares + 1,
            fork: if self.fork == Fork::Active {
                Fork::Active
            } else {
                Fork::Irrelevant
            },
            absorbed: self.absorbed + absorbed_now.count_ones() as u8,
            named: one_below | (at_tip << 1),
            pending,
            ..*self
        }
        .canonical(rules)
    }

    /// An honest miner finds a share on the honest tip. While a tie runs,
    /// it names the attacker's published first share if in reach.
    fn honest_finds(&self, rules: Rules) -> State {
        let names_first =
            self.fork == Fork::Active && (1..=MAX_UNCLES_DEPTH as u8).contains(&self.honest_shares);
        State {
            honest_shares: self.honest_shares + 1,
            fork: Fork::Relevant,
            first_named: self.first_named || names_first,
            ..*self
        }
        .canonical(rules)
    }

    /// The attacker publishes its first `prefix` shares and they win: what
    /// the race pays and the decision before the next race.
    fn attacker_wins(&self, rules: Rules, prefix: u8) -> (Reward, State) {
        let uncles = rules.names_uncles();
        let absorbed = if uncles && prefix == self.attacker_shares {
            u32::from(self.absorbed)
        } else {
            0
        };
        let own_orphans = if uncles { self.own_orphans() } else { 0 };
        let reward = Reward {
            attacker: TENTHS * (u32::from(prefix) + own_orphans)
                + (TENTHS - UNCLE_TENTHS) * absorbed,
            honest: UNCLE_TENTHS * absorbed,
        };
        let earlier = match self.pending {
            // Orphans the winning chain names are paid there; a chain naming
            // any is only ever taken whole.
            Pending::Honest { depths, named } => deeper(depths & !named, prefix),
            _ => 0,
        };
        let first_orphaned =
            self.honest_shares >= 1 && prefix <= ORPHAN_DEPTHS && !self.names_first_honest_share();
        let first = if first_orphaned { 1 << (prefix - 1) } else { 0 };
        let next = State {
            attacker_shares: self.attacker_shares - prefix,
            pending: Pending::Honest {
                depths: earlier | first,
                named: 0,
            },
            ..State::START
        };
        (reward, next.canonical(rules))
    }

    /// The attacker gives up and publishes its withheld shares: what the
    /// race pays and the decision before the next race.
    fn adopt(&self, rules: Rules) -> (Reward, State) {
        let uncles = rules.names_uncles();
        let attacker_uncles = u32::from(uncles && self.first_named)
            + u32::from(uncles && self.honest_names_attacker_orphan());
        let honest_orphans = if uncles { self.honest_orphans() } else { 0 };
        let reward = Reward {
            attacker: UNCLE_TENTHS * attacker_uncles,
            honest: TENTHS * (u32::from(self.honest_shares) + honest_orphans)
                + (TENTHS - UNCLE_TENTHS) * attacker_uncles,
        };
        let earlier = match self.pending {
            Pending::Attacker {
                depths,
                honest_reach,
            } => {
                let unnamed = honest_reach.map_or(depths, |depth| depths & !(1 << depth));
                deeper(unnamed, self.honest_shares)
            }
            _ => 0,
        };
        let lost = (1..=self.attacker_shares.min(self.honest_shares))
            .filter(|&index| index > 1 || !self.first_named)
            .filter(|&index| index == 1 || !rules.siblings_only())
            .map(|index| self.honest_shares - index)
            .filter(|&depth| depth < ORPHAN_DEPTHS)
            .fold(0, |bits, depth| bits | (1 << depth));
        let honest_reach = self.honest_shares.checked_sub(1).filter(|&depth| {
            self.attacker_shares >= 1 && !self.first_named && depth < ORPHAN_DEPTHS
        });
        let next = State {
            pending: Pending::Attacker {
                depths: earlier | lost,
                honest_reach,
            },
            ..State::START
        };
        (reward, next.canonical(rules))
    }

    /// The actions open at this decision, in a fixed order.
    fn actions(&self, rules: Rules, limit: u8) -> Vec<Action> {
        let open = self.attacker_shares < limit && self.honest_shares < limit;
        [
            (Action::Adopt, self.honest_shares >= 1),
            (Action::Override, self.overriding_prefix(rules).is_some()),
            (
                Action::Match,
                open && self.fork == Fork::Relevant && self.tying_prefix(rules).is_some(),
            ),
            (Action::Wait, open),
            (
                Action::WaitAbsorbing,
                open && rules.counts_uncle_work()
                    && self.fork != Fork::Active
                    && self.absorbable(rules) != 0,
            ),
            (
                Action::OverrideAbsorbing,
                rules.counts_uncle_work()
                    && self.overriding_prefix(rules).is_some_and(|prefix| {
                        self.attacker_wins(rules, prefix).1.absorbable(rules) != 0
                    }),
            ),
        ]
        .into_iter()
        .filter(|(_, offered)| *offered)
        .map(|(action, _)| action)
        .collect()
    }

    /// Who may find the next share from here, what that pays and the
    /// decision it leads to; `absorbing` when the attacker's share names the
    /// race's honest shares.
    fn events(&self, rules: Rules, absorbing: bool) -> Vec<(Event, Reward, State)> {
        let mut events = Vec::with_capacity(3);
        events.push((
            Event::Attacker,
            Reward::default(),
            self.attacker_finds(rules, absorbing),
        ));
        if self.fork == Fork::Active {
            let prefix = self
                .tying_prefix(rules)
                .expect("a running tie has a prefix with the honest chain work");
            let (reward, after) = self.attacker_wins(rules, prefix);
            events.push((Event::TieWon, reward, after.honest_finds(rules)));
            events.push((Event::TieLost, Reward::default(), self.honest_finds(rules)));
        } else {
            events.push((Event::Honest, Reward::default(), self.honest_finds(rules)));
        }
        events
    }

    /// What `action` leads to: each event with what it pays and the next
    /// decision.
    fn outcomes(&self, rules: Rules, action: Action) -> Vec<(Event, Reward, State)> {
        let (reward, after, absorbing) = match action {
            Action::Adopt => {
                let (reward, after) = self.adopt(rules);
                (reward, after, false)
            }
            Action::Override | Action::OverrideAbsorbing => {
                let prefix = self
                    .overriding_prefix(rules)
                    .expect("override is open only with an overriding prefix");
                let (reward, after) = self.attacker_wins(rules, prefix);
                (reward, after, action == Action::OverrideAbsorbing)
            }
            Action::Match => (
                Reward::default(),
                State {
                    fork: Fork::Active,
                    ..*self
                },
                false,
            ),
            Action::Wait => (Reward::default(), *self, false),
            Action::WaitAbsorbing => (Reward::default(), *self, true),
        };
        after
            .events(rules, absorbing)
            .into_iter()
            .map(|(event, event_reward, next)| (event, reward + event_reward, next))
            .collect()
    }

    /// What a strategy of the tree simulation does here (trail 0, never
    /// naming honest uncles), if open.
    fn strategy_action(&self, rules: Rules, strategy: Strategy) -> Action {
        let lead = self.lead(rules);
        match self.fork {
            Fork::Active => {
                let prefix = self
                    .tying_prefix(rules)
                    .expect("a running tie has a prefix with the honest chain work");
                if self.attacker_shares - prefix == 1 && !strategy.equal_fork_stubborn {
                    Action::Override
                } else {
                    Action::Wait
                }
            }
            Fork::Irrelevant => Action::Wait,
            Fork::Relevant if self.attacker_shares == 0 || lead < -(strategy.trail as i64) => {
                Action::Adopt
            }
            Fork::Relevant if lead < 0 => Action::Wait,
            Fork::Relevant if lead == 0 => Action::Match,
            Fork::Relevant if lead == 1 && !strategy.lead_stubborn => Action::Override,
            Fork::Relevant if self.tying_prefix(rules).is_some() => Action::Match,
            Fork::Relevant => Action::Override,
        }
    }
}

/// A choice's next decision, the event leading to it, and what it pays.
#[derive(Debug, Clone, Copy)]
struct Successor {
    next: u32,
    event: Event,
    attacker: u16,
    honest: u16,
}

/// What a policy earns for each share found, in shares.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Earnings {
    /// Paid to the attacker.
    pub attacker: f64,
    /// Paid to anyone: one less the part of shares never paid.
    pub paid: f64,
}

impl Earnings {
    /// The attacker's part of what the chain pays.
    pub fn revenue(&self) -> f64 {
        self.attacker / self.paid
    }
}

/// What the tree simulation measured playing a policy of the model.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Replay {
    /// What the tree's final chain paid.
    pub outcome: Outcome,
    /// Decisions at which the tree's lead in chain work was not the
    /// model's.
    pub mismatches: u64,
}

/// A sweep's result: bounds on the gain and the policy reached.
struct Sweep {
    lower: f64,
    upper: f64,
    policy: Vec<u8>,
}

/// Every decision reachable from the start under some policy, with its
/// actions and their outcomes, for one rule set and race limit.
pub struct Model {
    rules: Rules,
    states: Vec<State>,
    /// Each decision's first choice, and one more closing the last.
    first_choice: Vec<u32>,
    actions: Vec<Action>,
    /// Each choice's first successor, and one more closing the last.
    first_successor: Vec<u32>,
    successors: Vec<Successor>,
}

impl Model {
    /// Enumerate the decisions under `rules` with races ending at `limit`
    /// shares on either side.
    pub fn build(rules: Rules, limit: u8) -> Self {
        let capacity = 1 << 16;
        let mut index: HashMap<State, u32> = HashMap::with_capacity(capacity);
        let mut states = Vec::with_capacity(capacity);
        let mut first_choice = Vec::with_capacity(capacity + 1);
        let mut actions = Vec::with_capacity(4 * capacity);
        let mut first_successor = Vec::with_capacity(4 * capacity + 1);
        let mut successors = Vec::with_capacity(12 * capacity);
        states.push(State::START);
        index.insert(State::START, 0);
        let mut cursor = 0;
        while cursor < states.len() {
            let state = states[cursor];
            first_choice.push(actions.len() as u32);
            state.actions(rules, limit).into_iter().for_each(|action| {
                first_successor.push(successors.len() as u32);
                actions.push(action);
                state
                    .outcomes(rules, action)
                    .into_iter()
                    .for_each(|(event, reward, next)| {
                        let next_index = *index.entry(next).or_insert_with(|| {
                            states.push(next);
                            (states.len() - 1) as u32
                        });
                        successors.push(Successor {
                            next: next_index,
                            event,
                            attacker: u16::try_from(reward.attacker)
                                .expect("a race pays in u16 tenths"),
                            honest: u16::try_from(reward.honest)
                                .expect("a race pays in u16 tenths"),
                        });
                    });
            });
            cursor += 1;
        }
        first_choice.push(actions.len() as u32);
        first_successor.push(successors.len() as u32);
        Self {
            rules,
            states,
            first_choice,
            actions,
            first_successor,
            successors,
        }
    }

    /// Decisions in the model.
    pub fn len(&self) -> usize {
        self.states.len()
    }

    /// Whether the model has no decision; never, as the start is one.
    pub fn is_empty(&self) -> bool {
        self.states.is_empty()
    }

    /// A decision's choices, as indices.
    fn choices(&self, state: usize) -> Range<usize> {
        self.first_choice[state] as usize..self.first_choice[state + 1] as usize
    }

    /// A choice's expected reward, weighted per channel, plus the expected
    /// value of where it leads.
    fn choice_value(
        &self,
        choice: usize,
        probabilities: &[f64; 4],
        weights: (f64, f64),
        values: &[f64],
    ) -> f64 {
        let range =
            self.first_successor[choice] as usize..self.first_successor[choice + 1] as usize;
        self.successors[range]
            .iter()
            .map(|successor| {
                let reward = (weights.0 * f64::from(successor.attacker)
                    + weights.1 * f64::from(successor.honest))
                    / f64::from(TENTHS);
                probabilities[successor.event as usize] * (reward + values[successor.next as usize])
            })
            .sum()
    }

    /// Relative value iteration for the best average reward per share, the
    /// attacker's tenths weighted by `weights.0` and the honest miners' by
    /// `weights.1`; with `policy`, for that policy only. `values` carry over
    /// between calls to start closer.
    fn iterate(
        &self,
        probabilities: &[f64; 4],
        weights: (f64, f64),
        policy: Option<&[u8]>,
        values: &mut [f64],
    ) -> Sweep {
        let mut updated = vec![0.0; self.states.len()];
        let mut chosen = vec![0u8; self.states.len()];
        let mut lower = f64::NEG_INFINITY;
        let mut upper = f64::INFINITY;
        let mut sweeps = 0;
        while upper - lower > TOLERANCE && sweeps < MAX_SWEEPS {
            updated
                .iter_mut()
                .zip(chosen.iter_mut())
                .enumerate()
                .for_each(|(state, (value, choice))| {
                    let choices = self.choices(state);
                    let (best_offset, best_value) = match policy {
                        Some(policy) => {
                            let offset = policy[state];
                            let value = self.choice_value(
                                choices.start + offset as usize,
                                probabilities,
                                weights,
                                values,
                            );
                            (offset, value)
                        }
                        None => choices.enumerate().fold(
                            (0, f64::NEG_INFINITY),
                            |best, (offset, choice)| {
                                let value =
                                    self.choice_value(choice, probabilities, weights, values);
                                if value > best.1 {
                                    (offset as u8, value)
                                } else {
                                    best
                                }
                            },
                        ),
                    };
                    *value = (1.0 - APERIODICITY) * values[state] + APERIODICITY * best_value;
                    *choice = best_offset;
                });
            let (low, high) = updated.iter().zip(values.iter()).fold(
                (f64::INFINITY, f64::NEG_INFINITY),
                |(low, high), (updated, value)| {
                    (low.min(updated - value), high.max(updated - value))
                },
            );
            lower = low / APERIODICITY;
            upper = high / APERIODICITY;
            let anchor = updated[0];
            values
                .iter_mut()
                .zip(updated.iter())
                .for_each(|(value, updated)| *value = updated - anchor);
            sweeps += 1;
        }
        assert!(
            upper - lower <= TOLERANCE,
            "relative value iteration did not converge in {MAX_SWEEPS} sweeps"
        );
        Sweep {
            lower,
            upper,
            policy: chosen,
        }
    }

    /// What `policy` earns for each share found.
    pub fn evaluate(&self, alpha: f64, gamma: f64, policy: &[u8]) -> Earnings {
        let probabilities = Event::probabilities(alpha, gamma);
        let mut values = vec![0.0; self.states.len()];
        let attacker = self.iterate(&probabilities, (1.0, 0.0), Some(policy), &mut values);
        let paid = self.iterate(&probabilities, (1.0, 1.0), Some(policy), &mut values);
        Earnings {
            attacker: (attacker.lower + attacker.upper) / 2.0,
            paid: (paid.lower + paid.upper) / 2.0,
        }
    }

    /// The policy with the largest revenue and what it earns, by
    /// Dinkelbach's method: the best policy for the attacker's pay less
    /// `rho` times all pay, with `rho` the revenue of the last best, until
    /// no policy gains.
    pub fn optimum(&self, alpha: f64, gamma: f64) -> (Earnings, Vec<u8>) {
        let probabilities = Event::probabilities(alpha, gamma);
        let mut values = vec![0.0; self.states.len()];
        let mut rho = alpha;
        let mut steps = 0;
        let mut best = None;
        while best.is_none() {
            let sweep = self.iterate(&probabilities, (1.0 - rho, -rho), None, &mut values);
            let earnings = self.evaluate(alpha, gamma, &sweep.policy);
            steps += 1;
            if sweep.upper <= POSITIVE_GAIN || earnings.revenue() <= rho || steps >= MAX_RATIO_STEPS
            {
                best = Some((earnings, sweep.policy));
            } else {
                rho = earnings.revenue();
            }
        }
        best.expect("the loop ends with a policy")
    }

    /// Whether some policy's revenue beats `alpha` times `1 + gain`.
    pub fn beats(&self, alpha: f64, gamma: f64, gain: f64) -> bool {
        let probabilities = Event::probabilities(alpha, gamma);
        let rho = alpha * (1.0 + gain);
        let mut values = vec![0.0; self.states.len()];
        let sweep = self.iterate(&probabilities, (1.0 - rho, -rho), None, &mut values);
        sweep.lower > POSITIVE_GAIN
    }

    /// The smallest attacker part whose best revenue beats its part times
    /// `1 + gain`, to [`THRESHOLD_PRECISION`], by bisection.
    pub fn threshold(&self, gamma: f64, gain: f64) -> f64 {
        let mut low = 0.0;
        let mut high = 0.5;
        while high - low > THRESHOLD_PRECISION {
            let middle = (low + high) / 2.0;
            if self.beats(middle, gamma, gain) {
                high = middle;
            } else {
                low = middle;
            }
        }
        high
    }

    /// A tree simulation strategy as a policy: trail 0 and never naming
    /// honest uncles, the strategies this model expresses exactly.
    pub fn strategy_policy(&self, strategy: Strategy) -> Vec<u8> {
        assert!(
            strategy.trail == 0 && strategy.absorb == Absorb::Never,
            "only trail 0 strategies that never name honest uncles map onto the model"
        );
        self.states
            .iter()
            .enumerate()
            .map(|(state, decision)| {
                let open = &self.actions[self.choices(state)];
                let wanted = decision.strategy_action(self.rules, strategy);
                let fallback = if open.contains(&Action::Override) {
                    Action::Override
                } else {
                    Action::Adopt
                };
                [wanted, fallback]
                    .into_iter()
                    .find_map(|action| open.iter().position(|&choice| choice == action))
                    .expect("every decision can adopt or override") as u8
            })
            .collect()
    }

    /// Play `policy` on the tree simulation for `shares` shares, the
    /// model's decision kept in step with the tree's events, and count the
    /// decisions at which the tree's lead in chain work is not the model's:
    /// the check that the model's state follows the node's rules.
    pub fn replay(
        &self,
        alpha: f64,
        gamma: f64,
        policy: &[u8],
        shares: u64,
        random: &SimulationRandom,
    ) -> Replay {
        let mut race = Race::new(self.rules, Plan::Honest, alpha, gamma, random);
        let mut decision = 0;
        let mut mismatches = 0;
        (0..shares).for_each(|_| {
            let state = self.states[decision];
            if race.lead() != state.lead(self.rules) {
                mismatches += 1;
            }
            let choice = self.first_choice[decision] as usize + policy[decision] as usize;
            let action = self.actions[choice];
            let published = usize::from(state.attacker_shares) - race.withheld();
            match action {
                Action::Adopt => race.adopt(),
                Action::Override | Action::OverrideAbsorbing => {
                    let prefix = state
                        .overriding_prefix(self.rules)
                        .expect("override is open only with an overriding prefix");
                    race.publish_oldest(usize::from(prefix) - published);
                }
                Action::Match => {
                    let prefix = state
                        .tying_prefix(self.rules)
                        .expect("match is open only with a tying prefix");
                    race.publish_oldest(usize::from(prefix) - published);
                }
                Action::Wait | Action::WaitAbsorbing => {}
            }
            let tie_running =
                action == Action::Match || (state.fork == Fork::Active && action == Action::Wait);
            let event = if race.attacker_is_next() {
                race.withhold(if action.absorbs() {
                    Naming::Racing
                } else {
                    Naming::Own
                });
                Event::Attacker
            } else {
                match (tie_running, race.honest_share()) {
                    (false, _) => Event::Honest,
                    (true, true) => Event::TieWon,
                    (true, false) => Event::TieLost,
                }
            };
            let range =
                self.first_successor[choice] as usize..self.first_successor[choice + 1] as usize;
            decision = self.successors[range]
                .iter()
                .find(|successor| successor.event == event)
                .map(|successor| successor.next as usize)
                .expect("every event of a choice has a successor");
        });
        Replay {
            outcome: race.outcome(),
            mismatches,
        }
    }

    /// How often `policy` reaches each decision in the long run, by power
    /// iteration on its chain made aperiodic.
    fn frequencies(&self, alpha: f64, gamma: f64, policy: &[u8]) -> Vec<f64> {
        let probabilities = Event::probabilities(alpha, gamma);
        let mut frequencies = vec![0.0; self.states.len()];
        frequencies[0] = 1.0;
        let mut next = vec![0.0; self.states.len()];
        let mut change = f64::INFINITY;
        let mut steps = 0;
        while change > TOLERANCE && steps < MAX_SWEEPS {
            next.iter_mut()
                .zip(frequencies.iter())
                .for_each(|(next, frequency)| *next = (1.0 - APERIODICITY) * frequency);
            frequencies
                .iter()
                .enumerate()
                .for_each(|(state, &frequency)| {
                    let choice = self.first_choice[state] as usize + policy[state] as usize;
                    let range = self.first_successor[choice] as usize
                        ..self.first_successor[choice + 1] as usize;
                    self.successors[range].iter().for_each(|successor| {
                        next[successor.next as usize] +=
                            APERIODICITY * frequency * probabilities[successor.event as usize];
                    });
                });
            change = next
                .iter()
                .zip(frequencies.iter())
                .map(|(next, frequency)| (next - frequency).abs())
                .sum();
            mem::swap(&mut frequencies, &mut next);
            steps += 1;
        }
        frequencies
    }

    /// The part of the attacker's shares found while naming honest shares
    /// as uncles under `policy`: every decision is followed by the
    /// attacker's share with the same probability, so it is how often the
    /// policy's next share names them.
    pub fn absorbing_part(&self, alpha: f64, gamma: f64, policy: &[u8]) -> f64 {
        self.frequencies(alpha, gamma, policy)
            .iter()
            .enumerate()
            .filter(|(state, _)| {
                let choice = self.first_choice[*state] as usize + policy[*state] as usize;
                self.actions[choice].absorbs()
            })
            .map(|(_, frequency)| frequency)
            .sum()
    }
}

/// The attacker's revenue as a percentage with three decimals.
fn three_decimal_percent(fraction: f64) -> String {
    format!("{:.3}%", fraction * 100.0)
}

/// A gain as a signed percentage with one decimal.
fn signed_percent(fraction: f64) -> String {
    format!("{:+.1}%", fraction * 100.0)
}

/// The tables of the optimal attack: the checks against Sapirshtein et al.
/// and the tree simulation, the best gain under each rule set, and where
/// withholding starts to pay.
pub fn selfish_mdp(seed: u64) -> String {
    tables(seed, RACE_LIMIT, PAPER_RACE_LIMIT, SHARES_PER_CHECK)
}

/// The tables with races ending at `limit` shares, `paper_limit` for the
/// check against Sapirshtein et al., and `shares` in each tree run.
fn tables(seed: u64, limit: u8, paper_limit: u8, shares: u64) -> String {
    let mut text = String::new();
    text.push_str(&paper_table(paper_limit));
    let models: Vec<Model> = parallel_map(&Rules::ALL, |&rules| Model::build(rules, limit));
    text.push_str(&tree_check_table(&models, seed, shares));
    text.push_str(&optimum_check_table(&models, seed, shares));
    models.iter().for_each(|model| {
        text.push_str(&format!(
            "\n### Best attack: {}\n\nThe attacker's revenue over its part of the shares found, less one, for the best policy ({} decisions, races up to {} shares a side).{}\n\n",
            model.rules.name(),
            model.len(),
            limit,
            scope(model.rules)
        ));
        text.push_str(&gain_table(model));
    });
    text.push_str(&format!(
        "\n### Smallest attacker part where the best attack gains (more than 0, more than {:.0}%)\n\n",
        PAYING_GAIN * 100.0
    ));
    text.push_str(&threshold_table(&models));
    text
}

fn paper_table(limit: u8) -> String {
    let model = Model::build(Rules::Bitcoin, limit);
    let sm1 = model.strategy_policy(Strategy::SM1);
    let rows: Vec<Vec<String>> =
        parallel_map(&PAPER_TABLE, |&(alpha, paper_sm1, paper_optimum)| {
            let (optimum, _) = model.optimum(alpha, 0.0);
            vec![
                format!("{alpha:.3}"),
                format!("{paper_sm1:.5}"),
                format!("{:.5}", eyal_sirer_revenue(alpha, 0.0)),
                format!("{:.5}", model.evaluate(alpha, 0.0, &sm1).revenue()),
                format!("{paper_optimum:.5}"),
                format!("{:.5}", optimum.revenue()),
            ]
        });
    format!(
        "### Check: Bitcoin's rules against Sapirshtein et al.\n\nThe attacker's revenue at `gamma` 0, races up to {limit} shares a side, against their table 2 (races up to 95).\n\n{}",
        markdown_table(
            &[
                "attacker",
                "SM1, paper",
                "SM1, Eyal and Sirer",
                "SM1, MDP",
                "optimum, paper",
                "optimum, MDP",
            ],
            &rows
        )
    )
}

/// One row of the check against the tree simulation.
#[derive(Debug, Clone, Copy)]
struct CheckJob {
    rules_index: usize,
    alpha: f64,
    strategy: Strategy,
}

fn tree_check_table(models: &[Model], seed: u64, shares: u64) -> String {
    let jobs: Vec<CheckJob> = (1..Rules::ALL.len())
        .flat_map(|rules_index| {
            CHECK_FRACTIONS.iter().flat_map(move |&alpha| {
                CHECK_STRATEGIES.iter().map(move |&strategy| CheckJob {
                    rules_index,
                    alpha,
                    strategy,
                })
            })
        })
        .collect();
    let base = SimulationRandom::from_seed(seed);
    let rows: Vec<Vec<String>> = parallel_map(&jobs, |job| {
        let model = &models[job.rules_index];
        let policy = model.strategy_policy(job.strategy);
        let mdp = model.evaluate(job.alpha, CHECK_GAMMA, &policy).revenue();
        let tree = run(
            model.rules,
            Plan::Withhold(job.strategy),
            job.alpha,
            CHECK_GAMMA,
            shares,
            &base,
        );
        vec![
            model.rules.name().to_string(),
            pool_percent(job.alpha),
            job.strategy.name(),
            three_decimal_percent(tree.attacker_revenue),
            three_decimal_percent(mdp),
        ]
    });
    format!(
        "\n### Check: strategies of the tree simulation in the MDP\n\nThe attacker's revenue at `gamma` {CHECK_GAMMA}, from {shares} shares on the tree and exactly from the MDP.\n\n{}",
        markdown_table(&["rules", "attacker", "strategy", "tree", "MDP"], &rows)
    )
}

/// What the best attack under `rules` leaves out, for its table.
fn scope(rules: Rules) -> &'static str {
    match rules {
        Rules::UncleWork => {
            " Its withheld shares name, besides its own orphans, only honest shares of the public chain they race and those an honest share could name, and a chain naming them is published whole. Validation accepts more, so these gains are lower bounds."
        }
        Rules::SiblingUncles => {
            " A withheld chain naming honest uncles is published whole, never in part or to tie, so these gains are lower bounds."
        }
        Rules::Bitcoin | Rules::UnclesPaid => "",
    }
}

/// The MDP's best policy at a few attacker parts, played on the tree.
fn optimum_check_table(models: &[Model], seed: u64, shares: u64) -> String {
    let jobs: Vec<(usize, f64)> = (0..models.len())
        .flat_map(|model_index| {
            CHECK_FRACTIONS
                .iter()
                .map(move |&alpha| (model_index, alpha))
        })
        .collect();
    let base = SimulationRandom::from_seed(seed);
    let rows: Vec<Vec<String>> = parallel_map(&jobs, |&(model_index, alpha)| {
        let model = &models[model_index];
        let (earnings, policy) = model.optimum(alpha, CHECK_GAMMA);
        let replay = model.replay(alpha, CHECK_GAMMA, &policy, shares, &base);
        vec![
            model.rules.name().to_string(),
            pool_percent(alpha),
            three_decimal_percent(replay.outcome.attacker_revenue),
            three_decimal_percent(earnings.revenue()),
            replay.mismatches.to_string(),
        ]
    });
    format!(
        "\n### Check: the best attack played on the tree simulation\n\nThe MDP's best policy at `gamma` {CHECK_GAMMA}, played for {shares} shares on the tree, which applies the node's rules share by share, beside the MDP's exact revenue. The last column counts the decisions at which the tree's lead in chain work is not the MDP's.\n\n{}",
        markdown_table(
            &["rules", "attacker", "tree", "MDP", "decisions off the MDP"],
            &rows
        )
    )
}

fn gain_table(model: &Model) -> String {
    let cells: Vec<(f64, f64)> = ATTACKER_FRACTIONS
        .iter()
        .flat_map(|&alpha| GAMMAS.iter().map(move |&gamma| (alpha, gamma)))
        .collect();
    let gains = parallel_map(&cells, |&(alpha, gamma)| {
        let (earnings, policy) = model.optimum(alpha, gamma);
        let absorbing = if model.rules.counts_uncle_work() {
            model.absorbing_part(alpha, gamma, &policy)
        } else {
            0.0
        };
        (
            earnings.revenue() / alpha - 1.0,
            (1.0 - earnings.paid).max(0.0),
            absorbing,
        )
    });
    let mut headers = vec!["attacker".to_string()];
    GAMMAS
        .iter()
        .for_each(|gamma| headers.push(format!("gamma {gamma}")));
    headers.push("unpaid shares, gamma 0.5".to_string());
    if model.rules.counts_uncle_work() {
        headers.push("attacker shares naming honest uncles, gamma 0.5".to_string());
    }
    let rows: Vec<Vec<String>> = ATTACKER_FRACTIONS
        .iter()
        .enumerate()
        .map(|(alpha_index, &alpha)| {
            let mut row = vec![pool_percent(alpha)];
            let row_cells = &gains[alpha_index * GAMMAS.len()..(alpha_index + 1) * GAMMAS.len()];
            row_cells
                .iter()
                .for_each(|(gain, _, _)| row.push(signed_percent(*gain)));
            let middle = GAMMAS
                .iter()
                .position(|&gamma| gamma == CHECK_GAMMA)
                .expect("the tables include gamma 0.5");
            row.push(format!("{:.1}%", row_cells[middle].1 * 100.0));
            if model.rules.counts_uncle_work() {
                row.push(format!("{:.0}%", row_cells[middle].2 * 100.0));
            }
            row
        })
        .collect();
    let header_cells: Vec<&str> = headers.iter().map(String::as_str).collect();
    markdown_table(&header_cells, &rows)
}

fn threshold_table(models: &[Model]) -> String {
    let cells: Vec<(usize, f64, f64)> = (0..models.len())
        .flat_map(|model_index| {
            GAMMAS.iter().flat_map(move |&gamma| {
                [0.0, PAYING_GAIN]
                    .into_iter()
                    .map(move |gain| (model_index, gamma, gain))
            })
        })
        .collect();
    let thresholds = parallel_map(&cells, |&(model_index, gamma, gain)| {
        models[model_index].threshold(gamma, gain)
    });
    let mut headers = vec!["rules".to_string()];
    GAMMAS
        .iter()
        .for_each(|gamma| headers.push(format!("gamma {gamma}")));
    let rows: Vec<Vec<String>> = models
        .iter()
        .enumerate()
        .map(|(model_index, model)| {
            let mut row = vec![model.rules.name().to_string()];
            (0..GAMMAS.len()).for_each(|gamma_index| {
                let first = (model_index * GAMMAS.len() + gamma_index) * 2;
                row.push(format!(
                    "{:.2}%, {:.2}%",
                    thresholds[first] * 100.0,
                    thresholds[first + 1] * 100.0
                ));
            });
            row
        })
        .collect();
    let header_cells: Vec<&str> = headers.iter().map(String::as_str).collect();
    markdown_table(&header_cells, &rows)
}

#[cfg(test)]
mod tests;

/// Uncles a share may name must fit the attacker's reach: each of its
/// shares names at most the honest shares in its reach.
const _: () = assert!(REACH as usize <= MAX_UNCLES);
