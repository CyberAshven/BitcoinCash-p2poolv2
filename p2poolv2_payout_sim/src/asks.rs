// SPDX-FileCopyrightText: 2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Weak shares whose number follows what the miners at the minimum ask for:
//! the proposal of section 6 of the design page
//! (`docs/sharechain/small-miners-design.md`), not a rule of the chain.
//!
//! Today the weak ratio `R` steers the weak shares a share carries towards
//! `WEAK_FILL`, whatever the pool's size. Under the proposal a weak share
//! asks for an easier weak target when its node wanted one for its miner,
//! and while more than one in `WEAK_ASK_DIVISOR` of the weak shares a share
//! carried ask, `R` rises instead, up to `WEAK_FILL_MAX` weak shares a
//! share. Without asks `R` moves as it does today.
//!
//! As in [`crate::weak`], only counts are simulated. A class of miners asks
//! while the weak ratio in force is below the ratio at which one of its
//! miners finds the node default's weak shares a month, so the asking part
//! of the weak shares found follows the ratio share by share.
//!
//! [`AskRule`] also holds the variants `crate::ask_paths` compares for the
//! path from genesis: a faster way down ([`RatioDescent`]), a cap that
//! follows the asks ([`CapRule`]) and the genesis share's ratio.

use crate::constants::{
    ASK_WEAK_SHARES_PER_MONTH, FIXED_POINT_ONE, WEAK_ASK_DIVISOR, WEAK_FILL, WEAK_FILL_MAX,
    WEAK_RATIO_ASK_MAX, WEAK_RATIO_MAX, WEAK_RATIO_STEP_DIVISOR,
};
use crate::sampling::poisson;
use crate::weak::{Carried, ClassWeakAccum, ClassWeakStats, WaitingWeakShares, WeakQueueOutcome};
use p2poolv2_netsim::random::SimulationRandom;

/// How the ratio comes down after a share that was not asked and carried
/// more than `WEAK_FILL`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RatioDescent {
    /// One step of `1/256` of the ratio, as on the way up: the rule as
    /// section 6 writes it (PR #118).
    Step,
    /// At once to `R * WEAK_FILL / count`, but never below `R / bound`.
    Proportional {
        /// The most the ratio may fall in one share: to `1/bound` of itself.
        bound: u64,
    },
}

/// How many weak shares one share may carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapRule {
    /// Always twice `WEAK_FILL_MAX`, 640: the rule as section 6 writes it
    /// (PR #118).
    Fixed,
    /// Twice `WEAK_FILL`, today's `WEAK_CAP` of 64, unless more than one in
    /// `divisor` of the weak shares the share carries ask; then twice
    /// `WEAK_FILL_MAX`. With `divisor` at `WEAK_ASK_DIVISOR` the cap opens
    /// as the ratio's step counts a share asked; at twice `WEAK_FILL_MAX`
    /// one asking weak share opens it.
    FollowsAsks {
        /// More than one in this many carried weak shares must ask.
        divisor: u64,
    },
}

/// The proposed rule's constants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AskRule {
    /// `WEAK_FILL`: the weak shares a share the ratio steers towards without
    /// asks, today's rule.
    pub weak_fill: u64,
    /// `WEAK_FILL_MAX`: the most weak shares a share asks may steer towards.
    pub weak_fill_max: u64,
    /// `WEAK_ASK_DIVISOR`: a share was asked when more than one in this many
    /// of the weak shares it carried ask.
    pub ask_divisor: u64,
    /// `R_MAX`: the largest ratio without asks, today's rule.
    pub ratio_max: u64,
    /// `R_ASK_MAX`: the largest ratio asks may reach.
    pub ratio_ask_max: u64,
    /// The genesis share's weak ratio, a whole multiple: `R_MAX` in the
    /// rule as written.
    pub genesis_ratio: u64,
    /// How the ratio comes down without asks.
    pub descent: RatioDescent,
    /// How many weak shares a share may carry.
    pub cap: CapRule,
}

impl AskRule {
    /// The most weak shares one share may carry: twice `WEAK_FILL_MAX`, as
    /// `WEAK_CAP` is twice `WEAK_FILL` today.
    pub fn weak_cap(&self) -> u64 {
        2 * self.weak_fill_max
    }

    /// The most weak shares a share may carry when too few of them ask,
    /// under [`CapRule::FollowsAsks`]: twice `WEAK_FILL`, today's `WEAK_CAP`.
    pub fn idle_cap(&self) -> u64 {
        2 * self.weak_fill
    }
}

impl Default for AskRule {
    /// The rule with the constants section 6 of the design page proposes.
    fn default() -> Self {
        Self {
            weak_fill: WEAK_FILL,
            weak_fill_max: WEAK_FILL_MAX,
            ask_divisor: WEAK_ASK_DIVISOR,
            ratio_max: WEAK_RATIO_MAX,
            ratio_ask_max: WEAK_RATIO_ASK_MAX,
            genesis_ratio: WEAK_RATIO_MAX,
            descent: RatioDescent::Step,
            cap: CapRule::Fixed,
        }
    }
}

/// The proposal as a scenario runs it: the rule, the node default that
/// asks, and the ways a pool's hashrate may depart from that default.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WeakAsks {
    /// The rule.
    pub rule: AskRule,
    /// Node default: a miner's node asks while the miner expects fewer than
    /// this many weak shares a month.
    pub weak_shares_per_month: f64,
    /// Part of the hashrate at the minimum whose weak shares ask whatever
    /// their miners find.
    pub always_asking: f64,
    /// Part of the hashrate at the minimum whose weak shares never ask.
    pub never_asking: f64,
    /// Fraction of chain shares from nodes that carry no weak share that
    /// asks.
    pub censoring_shares: f64,
}

impl Default for WeakAsks {
    /// The proposed rule and node default, every node following it.
    fn default() -> Self {
        Self {
            rule: AskRule::default(),
            weak_shares_per_month: ASK_WEAK_SHARES_PER_MONTH,
            always_asking: 0.0,
            never_asking: 0.0,
            censoring_shares: 0.0,
        }
    }
}

/// The weak ratio of a share under the proposal, in units of 1/1024, from
/// its parent's ratio, the weak shares its parent carried and how many of
/// those asked.
///
/// Asked, the ratio rises one step, up to `R_ASK_MAX`. Not asked, it moves
/// as today: down above `WEAK_FILL`, up below it as far as `R_MAX`. A ratio
/// that asks left above `R_MAX` comes back down once nobody asks. Under
/// [`RatioDescent::Proportional`] a share that was not asked and carried
/// more than `WEAK_FILL` takes the ratio down to `R * WEAK_FILL / count` at
/// once, at most to `R / bound`.
pub fn next_weak_ratio_with_asks(
    parent_ratio: u64,
    parent_carried: u64,
    parent_asking: u64,
    rule: &AskRule,
) -> u64 {
    let step = parent_ratio / WEAK_RATIO_STEP_DIVISOR;
    let idle_max = rule.ratio_max * FIXED_POINT_ONE;
    let asked =
        parent_carried <= rule.weak_fill_max && parent_asking * rule.ask_divisor > parent_carried;
    let moved = if asked {
        (parent_ratio + step).min(rule.ratio_ask_max * FIXED_POINT_ONE)
    } else if parent_carried > rule.weak_fill {
        match rule.descent {
            RatioDescent::Step => parent_ratio - step,
            RatioDescent::Proportional { bound } => {
                (parent_ratio * rule.weak_fill / parent_carried).max(parent_ratio / bound)
            }
        }
    } else if parent_ratio > idle_max {
        parent_ratio - step
    } else if parent_carried < rule.weak_fill {
        (parent_ratio + step).min(idle_max)
    } else {
        parent_ratio
    };
    moved.max(FIXED_POINT_ONE)
}

/// How many weak shares of each kind one share takes at each depth under
/// `rule`, from the `asking` and `silent` weak shares waiting (index `d`
/// holds those whose parent is `d + 1` shares below the share): the oldest
/// first, the two kinds in proportion at each depth, up to the cap. A share
/// from a censoring node takes silent ones only, and so under
/// [`CapRule::FollowsAsks`] at most the idle cap. Under
/// [`CapRule::FollowsAsks`] a share whose weak shares ask too seldom to
/// carry more than the idle cap leaves its newest silent ones waiting, until
/// more than one in the rule's divisor of what it carries ask or it is down
/// to the idle cap.
pub(crate) fn carry_plan(
    asking: &[u64],
    silent: &[u64],
    rule: &AskRule,
    censoring: bool,
) -> Vec<Carried> {
    let mut plan = vec![Carried::default(); asking.len()];
    if censoring {
        let cap = match rule.cap {
            CapRule::Fixed => rule.weak_cap(),
            CapRule::FollowsAsks { .. } => rule.idle_cap(),
        };
        let mut taken_total = 0;
        (0..silent.len()).rev().for_each(|depth| {
            let taken = (cap - taken_total).min(silent[depth]);
            plan[depth].non_carrying = taken;
            taken_total += taken;
        });
        return plan;
    }
    let cap = rule.weak_cap();
    let mut total = 0;
    let mut asking_total = 0;
    (0..asking.len()).rev().for_each(|depth| {
        let waiting = asking[depth] + silent[depth];
        let taken = (cap - total).min(waiting);
        if taken > 0 {
            let asking_taken = ((taken * asking[depth] + waiting / 2) / waiting)
                .min(asking[depth])
                .max(taken.saturating_sub(silent[depth]));
            plan[depth] = Carried {
                carrying: asking_taken,
                non_carrying: taken - asking_taken,
            };
            total += taken;
            asking_total += asking_taken;
        }
    });
    //* The asking weak shares times the divisor: the share may carry fewer
    //* than that, or the idle cap.
    let opening = match rule.cap {
        CapRule::Fixed => None,
        CapRule::FollowsAsks { divisor } => Some(asking_total * divisor),
    };
    if let Some(opening) = opening.filter(|opening| *opening <= total && total > rule.idle_cap()) {
        let allowed = rule.idle_cap().max(opening.saturating_sub(1));
        let mut excess = total - allowed;
        plan.iter_mut().for_each(|depth| {
            let left = excess.min(depth.non_carrying);
            depth.non_carrying -= left;
            excess -= left;
        });
    }
    plan
}

/// Take `plan` (from [`carry_plan`]) out of `waiting`.
fn take_plan(waiting: &mut WaitingWeakShares, plan: &[Carried]) -> Carried {
    let mut carried = Carried::default();
    plan.iter().enumerate().for_each(|(depth, taken)| {
        waiting.carrying[depth] -= taken.carrying;
        waiting.non_carrying[depth] -= taken.non_carrying;
        carried.carrying += taken.carrying;
        carried.non_carrying += taken.non_carrying;
    });
    carried
}

/// One class of miners at the minimum, as the ask queue sees it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AskClass {
    /// Full shares a share period the class finds.
    pub minimum_shares_per_period: f64,
    /// The class's weak shares ask while the weak ratio in force is below
    /// this: infinity for a class that always asks, zero for one that never
    /// does.
    pub asks_below_ratio: f64,
}

/// What the ask queue depends on.
#[derive(Debug, Clone)]
pub struct AskQueueInputs {
    /// The classes at the minimum.
    pub classes: Vec<AskClass>,
    /// The rule.
    pub rule: AskRule,
    /// `WEAK_DEPTH`.
    pub weak_depth: usize,
    /// The weak ratio at which the weak target reaches the chain's ceiling.
    /// No weak share asks at or above it: nothing is easier than the ceiling.
    pub ceiling_ratio: f64,
    /// Fraction of chain shares from nodes that carry no weak share that
    /// asks.
    pub censoring_share_fraction: f64,
    /// Chain shares to measure over.
    pub shares: usize,
    /// Chain shares to run first and not measure, while the ratio settles
    /// from `R_MAX`.
    pub warmup_shares: usize,
}

/// Running sums over the measured shares.
#[derive(Default)]
struct Tally {
    shares: u64,
    full_shares: u64,
    time: f64,
    ratio_time: f64,
    found: u64,
    carried: u64,
    carried_asking: u64,
    expired: u64,
}

/// `numerator / denominator`, zero when the denominator is.
fn ratio_or_zero(numerator: f64, denominator: f64) -> f64 {
    if denominator > 0.0 {
        numerator / denominator
    } else {
        0.0
    }
}

/// Run the weak share queue under the proposed rule and report what it
/// settles at. The queue's two kinds stand for the weak shares that ask and
/// those that do not; every node carries both, except a censoring node,
/// which carries only those that do not ask.
pub fn simulate_ask_queue(
    inputs: &AskQueueInputs,
    random: &mut SimulationRandom,
) -> WeakQueueOutcome {
    let cap = inputs.rule.weak_cap();
    let mut waiting = WaitingWeakShares::new(inputs.weak_depth);
    let mut tip_ratio = inputs.rule.genesis_ratio * FIXED_POINT_ONE;
    let mut tip_carried = 0;
    let mut tip_asking = 0;
    let mut tally = Tally::default();
    (0..inputs.warmup_shares + inputs.shares).for_each(|share| {
        //* Find weak shares on the tip until the next chain share.
        let interval = random.next_exponential(1.0);
        let ratio = (tip_ratio as f64 / FIXED_POINT_ONE as f64)
            .min(inputs.ceiling_ratio)
            .max(1.0);
        let (found_asking, found_silent) =
            inputs
                .classes
                .iter()
                .fold((0, 0), |(asking, silent), class| {
                    let found = poisson(
                        random,
                        (ratio - 1.0) * class.minimum_shares_per_period * interval,
                    );
                    if ratio < class.asks_below_ratio.min(inputs.ceiling_ratio) {
                        (asking + found, silent)
                    } else {
                        (asking, silent + found)
                    }
                });
        //* The next share takes its ratio from the tip and carries what it may.
        let child_ratio =
            next_weak_ratio_with_asks(tip_ratio, tip_carried, tip_asking, &inputs.rule);
        let (expired_asking, expired_silent) = waiting.deepen(found_asking, found_silent);
        let censoring = random.next_bool(inputs.censoring_share_fraction);
        let plan = carry_plan(
            &waiting.carrying,
            &waiting.non_carrying,
            &inputs.rule,
            censoring,
        );
        let carried = take_plan(&mut waiting, &plan);
        tip_ratio = child_ratio;
        tip_carried = carried.total();
        tip_asking = carried.carrying;
        //* Count it once the ratio has settled.
        if share >= inputs.warmup_shares {
            tally.shares += 1;
            tally.time += interval;
            tally.ratio_time += ratio * interval;
            tally.found += found_asking + found_silent;
            tally.carried += carried.total();
            tally.carried_asking += carried.carrying;
            tally.expired += expired_asking + expired_silent;
            if carried.total() >= cap {
                tally.full_shares += 1;
            }
        }
    });
    let shares = tally.shares as f64;
    let carried_per_share = ratio_or_zero(tally.carried as f64, shares);
    WeakQueueOutcome {
        mean_ratio: ratio_or_zero(tally.ratio_time, tally.time).max(1.0),
        arrivals_per_share: ratio_or_zero(tally.found as f64, shares),
        carried_per_share,
        carried_per_carrying_share: carried_per_share,
        carrying_expired_fraction: ratio_or_zero(tally.expired as f64, tally.found as f64),
        non_carrying_expired_fraction: 0.0,
        full_share_fraction: ratio_or_zero(tally.full_shares as f64, shares),
        asking_fraction: ratio_or_zero(tally.carried_asking as f64, tally.carried as f64),
    }
}

/// One class of miners at the minimum in the credit-target ask queue.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CreditAskClass {
    /// Full shares a share period this slice of the class finds.
    pub minimum_shares_per_period: f64,
    /// Weak ratio below which this slice's weak shares ask.
    pub asks_below_ratio: f64,
    /// Largest weak ratio applied to this slice (`f64::INFINITY` when uncapped).
    pub max_ratio: f64,
    /// Index of the owning class in the chain's class slice.
    pub chain_class_index: usize,
    /// Fraction of the owning class represented by this slice.
    pub class_weight: f64,
}

/// Inputs for the ask queue with per-job credit targets.
#[derive(Debug, Clone)]
pub struct CreditAskQueueInputs {
    /// The slices of classes at the minimum.
    pub classes: Vec<CreditAskClass>,
    /// Number of classes in the chain (classes omitted from `classes` get
    /// default stats).
    pub chain_class_count: usize,
    /// The ask rule.
    pub rule: AskRule,
    /// `WEAK_DEPTH`.
    pub weak_depth: usize,
    /// Weak ratio at which the weak target reaches the chain's ceiling.
    pub ceiling_ratio: f64,
    /// Fraction of chain shares from nodes that carry no asking weak share.
    pub censoring_share_fraction: f64,
    /// Chain shares to measure over.
    pub shares: usize,
    /// Warmup shares run before measuring.
    pub warmup_shares: usize,
}

/// Run the ask queue with per-class weak-ratio caps and report both the
/// aggregate queue outcome and each chain class's time-weighted statistics.
pub fn simulate_credit_ask_queue(
    inputs: &CreditAskQueueInputs,
    random: &mut SimulationRandom,
) -> (WeakQueueOutcome, Vec<ClassWeakStats>) {
    let cap = inputs.rule.weak_cap();
    let mut waiting = WaitingWeakShares::new(inputs.weak_depth);
    let mut tip_ratio = inputs.rule.genesis_ratio * FIXED_POINT_ONE;
    let mut tip_carried = 0;
    let mut tip_asking = 0;
    let mut tally = Tally::default();
    let mut accum = ClassWeakAccum::new(inputs.chain_class_count);
    (0..inputs.warmup_shares + inputs.shares).for_each(|share| {
        let interval = random.next_exponential(1.0);
        let ratio = (tip_ratio as f64 / FIXED_POINT_ONE as f64)
            .min(inputs.ceiling_ratio)
            .max(1.0);
        let (found_asking, found_silent) =
            inputs
                .classes
                .iter()
                .fold((0, 0), |(asking, silent), class| {
                    let class_ratio = ratio.min(class.max_ratio).max(1.0);
                    let found = poisson(
                        random,
                        (class_ratio - 1.0) * class.minimum_shares_per_period * interval,
                    );
                    if share >= inputs.warmup_shares {
                        accum.record(
                            class.chain_class_index,
                            interval * class.class_weight,
                            class_ratio,
                        );
                    }
                    if ratio < class.asks_below_ratio.min(inputs.ceiling_ratio) {
                        (asking + found, silent)
                    } else {
                        (asking, silent + found)
                    }
                });
        let child_ratio =
            next_weak_ratio_with_asks(tip_ratio, tip_carried, tip_asking, &inputs.rule);
        let (expired_asking, expired_silent) = waiting.deepen(found_asking, found_silent);
        let censoring = random.next_bool(inputs.censoring_share_fraction);
        let plan = carry_plan(
            &waiting.carrying,
            &waiting.non_carrying,
            &inputs.rule,
            censoring,
        );
        let carried = take_plan(&mut waiting, &plan);
        tip_ratio = child_ratio;
        tip_carried = carried.total();
        tip_asking = carried.carrying;
        if share >= inputs.warmup_shares {
            tally.shares += 1;
            tally.time += interval;
            tally.ratio_time += ratio * interval;
            tally.found += found_asking + found_silent;
            tally.carried += carried.total();
            tally.carried_asking += carried.carrying;
            tally.expired += expired_asking + expired_silent;
            if carried.total() >= cap {
                tally.full_shares += 1;
            }
        }
    });
    let shares = tally.shares as f64;
    let carried_per_share = ratio_or_zero(tally.carried as f64, shares);
    let outcome = WeakQueueOutcome {
        mean_ratio: ratio_or_zero(tally.ratio_time, tally.time).max(1.0),
        arrivals_per_share: ratio_or_zero(tally.found as f64, shares),
        carried_per_share,
        carried_per_carrying_share: carried_per_share,
        carrying_expired_fraction: ratio_or_zero(tally.expired as f64, tally.found as f64),
        non_carrying_expired_fraction: 0.0,
        full_share_fraction: ratio_or_zero(tally.full_shares as f64, shares),
        asking_fraction: ratio_or_zero(tally.carried_asking as f64, tally.carried as f64),
    };
    (outcome, accum.finish(tally.time))
}

#[cfg(test)]
mod tests;
