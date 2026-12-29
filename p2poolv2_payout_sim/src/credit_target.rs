// SPDX-FileCopyrightText: 2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Study tables comparing a per-job credit target against today's single
//! chain-wide weak target (`MAINNET-READY.md`, section 5).

use crate::asks::{AskRule, CapRule, WeakAsks};
use crate::constants::{
    ASK_WEAK_SHARES_PER_MONTH, MINI_CEILING_DIFFICULTY, WEAK_ASK_DIVISOR, WEAK_FILL, WEAK_FILL_MAX,
    WEAK_RATIO_MAX,
};
use crate::miners::{MinerKind, MinerMix};
use crate::races::ForkChoice;
use crate::report::{
    expected_ratio, income_ratio, markdown_table, optional, percent, pool_percent, rounded,
    two_decimals,
};
use crate::scenario::{Report, Scenario, ShareRaces};
use crate::study::{
    REFUSING_FRACTIONS, coalition_gain, refusing_asic_gain, run_refusing_groups, scale_scenario,
    signed_percent, smallest_regular_miner, vs_fair,
};
use crate::tables::{run_scenarios, weak_ratio};

const CREDIT_MIXES: [MinerMix; 3] = [MinerMix::HalfIndustrial, MinerMix::Medium, MinerMix::Zipf];
const BUDGET_MIXES: [MinerMix; 4] = [
    MinerMix::HalfIndustrial,
    MinerMix::MostlyIndustrial,
    MinerMix::Medium,
    MinerMix::Zipf,
];
const CREDIT_HASHRATE_MULTIPLES: [f64; 3] = [1.0, 10.0, 100.0];
const CREDIT_POOL_FRACTIONS: [f64; 2] = [0.10, 0.30];
const BUDGET_POOLS: [(f64, f64); 2] = [(1.0, 0.10), (10.0, 0.30)];
const BUDGET_CUTS: [f64; 4] = [0.0, 0.0025, 0.005, 0.01];
const REFUSING_POOLS: [f64; 2] = [0.01, 0.10];
const REFUSING_MIXES: [MinerMix; 2] = [MinerMix::HalfIndustrial, MinerMix::MostlyIndustrial];
const REFUSING_CUTS: [f64; 4] = [0.0, 0.01, 0.02, 0.05];
const DEPTH_VALUES: [usize; 4] = [6, 12, 24, 48];
const DEPTH_CUTS: [f64; 3] = [0.0, 0.01, 0.05];
const FORK_CHOICES: [ForkChoice; 3] = [
    ForkChoice::ShareWork,
    ForkChoice::WeakWork,
    ForkChoice::WeakWorkSiblings,
];
const RAISED_RATIO_MAX: u64 = 4_096;

/// The adopted BCH asks rule: genesis ratio 32 and cap following asks.
fn adopted_asks() -> WeakAsks {
    WeakAsks {
        rule: AskRule {
            genesis_ratio: WEAK_FILL,
            cap: CapRule::FollowsAsks {
                divisor: WEAK_ASK_DIVISOR,
            },
            ..AskRule::default()
        },
        ..WeakAsks::default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CreditRule {
    Today,
    TodayAsks,
    Credit256,
    Credit4096,
    CreditAsks,
    CreditFill320,
}

impl CreditRule {
    const ALL: [CreditRule; 5] = [
        CreditRule::Today,
        CreditRule::TodayAsks,
        CreditRule::Credit256,
        CreditRule::Credit4096,
        CreditRule::CreditAsks,
    ];

    fn name(self) -> &'static str {
        match self {
            CreditRule::Today => "today",
            CreditRule::TodayAsks => "today + asks",
            CreditRule::Credit256 => "credit (R_MAX 256)",
            CreditRule::Credit4096 => "credit (R_MAX 4096)",
            CreditRule::CreditAsks => "credit + asks",
            CreditRule::CreditFill320 => "credit (fill 320)",
        }
    }

    fn apply(self, base: Scenario) -> Scenario {
        match self {
            CreditRule::Today => Scenario {
                weak_ratio_max: WEAK_RATIO_MAX,
                weak_asks: None,
                credit_target_per_month: None,
                ..base
            },
            CreditRule::TodayAsks => Scenario {
                weak_asks: Some(adopted_asks()),
                credit_target_per_month: None,
                ..base
            },
            CreditRule::Credit256 => Scenario {
                weak_ratio_max: WEAK_RATIO_MAX,
                weak_asks: None,
                credit_target_per_month: Some(ASK_WEAK_SHARES_PER_MONTH),
                ..base
            },
            CreditRule::Credit4096 => Scenario {
                weak_ratio_max: RAISED_RATIO_MAX,
                weak_asks: None,
                credit_target_per_month: Some(ASK_WEAK_SHARES_PER_MONTH),
                ..base
            },
            CreditRule::CreditAsks => Scenario {
                weak_asks: Some(adopted_asks()),
                credit_target_per_month: Some(ASK_WEAK_SHARES_PER_MONTH),
                ..base
            },
            CreditRule::CreditFill320 => Scenario {
                weak_fill: WEAK_FILL_MAX,
                weak_cap: 2 * WEAK_FILL_MAX,
                weak_ratio_max: RAISED_RATIO_MAX,
                weak_asks: None,
                credit_target_per_month: Some(ASK_WEAK_SHARES_PER_MONTH),
                ..base
            },
        }
    }
}

fn three_decimals_percent(fraction: f64) -> String {
    format!("{:.3}%", fraction * 100.0)
}

fn home_cuts(report: &Report) -> (f64, f64) {
    let (fair, paid, received) = report
        .classes
        .iter()
        .filter(|class| class.kind == MinerKind::Home)
        .fold((0.0, 0.0, 0.0), |(fair, paid, received), class| {
            (
                fair + class.fair_income_per_month,
                paid + class.includer_paid_per_month,
                received + class.includer_received_per_month,
            )
        });
    (paid / fair, received / fair)
}

fn honest_weak_lost(report: &Report) -> f64 {
    let races = report
        .home_chain()
        .races
        .as_ref()
        .expect("refusing tables run share races");
    races.queue.carrying_expired_fraction + races.carrying_lost_fraction
}

fn stale_of(report: &Report, on_carrying_node: bool) -> Option<f64> {
    let (stale, found) = report
        .classes
        .iter()
        .filter(|class| {
            class.kind != MinerKind::Tracked && class.on_carrying_node == on_carrying_node
        })
        .fold((0.0, 0.0), |(stale, found), class| {
            (
                stale + class.found_share_rate * class.stale_rate,
                found + class.found_share_rate,
            )
        });
    (found > 0.0).then(|| stale / found)
}

fn fork_choice_name(report: &Report) -> &'static str {
    report
        .scenario
        .share_races
        .map_or("-", |share_races| share_races.fork_choice.name())
}

/// Table 1: per-job credit target versus today's single weak target across
/// mixes, hashrate multiples, and pool fractions.
pub fn credit_target(base: &Scenario) -> String {
    let mut labels = Vec::with_capacity(
        CREDIT_MIXES.len()
            * CREDIT_HASHRATE_MULTIPLES.len()
            * CREDIT_POOL_FRACTIONS.len()
            * CreditRule::ALL.len(),
    );
    let mut scenarios = Vec::with_capacity(labels.capacity());
    CREDIT_MIXES.iter().for_each(|mix| {
        CREDIT_HASHRATE_MULTIPLES.iter().for_each(|multiple| {
            CREDIT_POOL_FRACTIONS.iter().for_each(|fraction| {
                CreditRule::ALL.iter().for_each(|rule| {
                    let scenario = rule.apply(Scenario {
                        mix: *mix,
                        ..scale_scenario(base, *multiple, *fraction)
                    });
                    labels.push(rule.name());
                    scenarios.push(scenario);
                });
            });
        });
    });
    let reports = run_scenarios(&scenarios);
    let mut rows = Vec::with_capacity(reports.len());
    reports.iter().zip(labels).for_each(|(report, rule_name)| {
        let chain = report.home_chain();
        let weak = chain.weak.unwrap_or_default();
        let weak_difficulty =
            (chain.asert_difficulty / weak.mean_ratio).max(MINI_CEILING_DIFFICULTY);
        let bitaxe = &report.miners[0];
        let asic = &report.miners[1];
        rows.push(vec![
            report.scenario.mix.name().to_string(),
            format!("x{}", report.scenario.hashrate_multiple),
            pool_percent(report.scenario.pool_fraction),
            rule_name.to_string(),
            rounded(weak.carried_per_share),
            weak_ratio(report),
            rounded(report.weak_shares_per_second()),
            rounded(report.bytes_per_second() / 1_000.0),
            rounded(smallest_regular_miner(weak_difficulty) / 1.0e12),
            rounded(bitaxe.weak_shares_per_month),
            rounded(bitaxe.payments_per_month),
            percent(bitaxe.months_without_payment),
            optional(bitaxe.swing, two_decimals),
            income_ratio(bitaxe),
            rounded(asic.weak_shares_per_month),
            income_ratio(asic),
        ]);
    });
    let headers = [
        "Mix",
        "BCH hashrate",
        "Pool",
        "Rule",
        "Weak a share",
        "R",
        "Weak/s",
        "KB/s",
        "Smallest 3/mo (TH/s)",
        "Bitaxe weak/mo",
        "Bitaxe pay/mo",
        "Bitaxe empty months",
        "Bitaxe swing",
        "Bitaxe vs fair",
        "ASIC weak/mo",
        "ASIC vs fair",
    ];
    markdown_table(&headers, &rows)
}

/// Table 2: includer cut budget comparing today's rule against per-job credit
/// targets (`R_MAX = 4,096`), using the flat stale rate (matching
/// `ask_study::includer_cut_budget`) and covering both ends of the weak budget
/// at `x10, 30%`.
pub fn credit_target_budget(base: &Scenario) -> String {
    let base_rules: &[CreditRule] = &[CreditRule::Today, CreditRule::Credit4096];
    let high_budget_rules: &[CreditRule] = &[
        CreditRule::Today,
        CreditRule::Credit4096,
        CreditRule::CreditFill320,
    ];
    let pool_rules: [((f64, f64), &[CreditRule]); BUDGET_POOLS.len()] = [
        (BUDGET_POOLS[0], base_rules),
        (BUDGET_POOLS[1], high_budget_rules),
    ];
    let total_groups: usize = pool_rules
        .iter()
        .map(|(_, rules)| BUDGET_MIXES.len() * rules.len() * BUDGET_CUTS.len())
        .sum();
    let mut labels = Vec::with_capacity(total_groups);
    let mut groups = Vec::with_capacity(total_groups);
    pool_rules.iter().for_each(|((multiple, fraction), rules)| {
        BUDGET_MIXES.iter().for_each(|mix| {
            rules.iter().for_each(|rule| {
                BUDGET_CUTS.iter().for_each(|cut| {
                    let scenario = rule.apply(Scenario {
                        mix: *mix,
                        includer_cut: *cut,
                        share_races: None,
                        ..scale_scenario(base, *multiple, *fraction)
                    });
                    labels.push(rule.name());
                    groups.push(scenario);
                });
            });
        });
    });
    let reports = run_refusing_groups(&groups);
    let mut rows = Vec::with_capacity(groups.len());
    reports
        .chunks(REFUSING_FRACTIONS.len())
        .zip(labels)
        .for_each(|(group, rule_name)| {
            let all_carry = &group[0];
            let half_refuse = &group[1];
            let most_refuse = &group[2];
            let (paid, received) = home_cuts(all_carry);
            let weak = all_carry.home_chain().weak.unwrap_or_default();
            rows.push(vec![
                format!("x{}", all_carry.scenario.hashrate_multiple),
                pool_percent(all_carry.scenario.pool_fraction),
                all_carry.scenario.mix.name().to_string(),
                rule_name.to_string(),
                rounded(weak.carried_per_share),
                weak_ratio(all_carry),
                percent(all_carry.scenario.includer_cut),
                three_decimals_percent(paid),
                three_decimals_percent(received),
                format!("{:+.3}%", (received - paid) * 100.0),
                format!("{:.3}", vs_fair(all_carry, 0)),
                signed_percent(refusing_asic_gain(all_carry, all_carry)),
                optional(coalition_gain(half_refuse, all_carry), signed_percent),
                optional(coalition_gain(most_refuse, all_carry), signed_percent),
                format!("{:.3}", vs_fair(most_refuse, 0)),
            ]);
        });
    let headers = [
        "BCH hashrate",
        "Pool",
        "Mix",
        "Rule",
        "Weak a share",
        "R",
        "INCLUDER_CUT",
        "Home pay",
        "Home get back",
        "Home net",
        "Bitaxe vs fair",
        "Lone refuser gains",
        "50% refusing gain",
        "90% refusing gain",
        "Bitaxe vs fair (90% refusing)",
    ];
    markdown_table(&headers, &rows)
}

/// Table 3: refusing-coalition share races under per-job credit targets
/// (`R_MAX = 4,096`).
pub fn credit_target_refusing(base: &Scenario) -> String {
    let mut groups = Vec::with_capacity(
        REFUSING_POOLS.len() * REFUSING_MIXES.len() * FORK_CHOICES.len() * REFUSING_CUTS.len(),
    );
    REFUSING_POOLS.iter().for_each(|fraction| {
        REFUSING_MIXES.iter().for_each(|mix| {
            FORK_CHOICES.iter().for_each(|fork_choice| {
                REFUSING_CUTS.iter().for_each(|cut| {
                    groups.push(CreditRule::Credit4096.apply(Scenario {
                        mix: *mix,
                        pool_fraction: *fraction,
                        includer_cut: *cut,
                        share_races: Some(ShareRaces::without_losses(*fork_choice)),
                        ..scale_scenario(base, 1.0, *fraction)
                    }));
                });
            });
        });
    });
    let reports = run_refusing_groups(&groups);
    let mut rows = Vec::with_capacity(reports.len());
    reports.chunks(REFUSING_FRACTIONS.len()).for_each(|group| {
        let all_carry = &group[0];
        group.iter().for_each(|report| {
            let scenario = &report.scenario;
            let races = report
                .home_chain()
                .races
                .as_ref()
                .expect("refusing table runs share races");
            rows.push(vec![
                pool_percent(scenario.pool_fraction),
                scenario.mix.name().to_string(),
                fork_choice_name(report).to_string(),
                percent(scenario.includer_cut),
                percent(scenario.non_carrying_fraction),
                percent(honest_weak_lost(report)),
                optional(stale_of(report, true), percent),
                optional(stale_of(report, false), percent),
                rounded(races.replaced_per_share),
                expected_ratio(&report.miners[0]),
                expected_ratio(&report.miners[1]),
                expected_ratio(&report.miners[2]),
                optional(coalition_gain(report, all_carry), signed_percent),
                signed_percent(refusing_asic_gain(report, all_carry)),
            ]);
        });
    });
    let headers = [
        "Pool",
        "Mix",
        "Fork choice",
        "INCLUDER_CUT",
        "Refusing",
        "Honest weak lost",
        "Honest stale",
        "Refusing stale",
        "Tips replaced per share",
        "Bitaxe vs fair",
        "Carrying ASIC vs fair",
        "Refusing ASIC vs fair",
        "Coalition gains",
        "Refusing ASIC gains",
    ];
    markdown_table(&headers, &rows)
}

/// Table 4: `WEAK_DEPTH` and `INCLUDER_CUT` sweep under per-job credit targets
/// (`R_MAX = 4,096`).
pub fn credit_target_weak_depth(base: &Scenario) -> String {
    let fork_choices = [ForkChoice::WeakWork, ForkChoice::WeakWorkSiblings];
    let mut groups = Vec::with_capacity(
        REFUSING_POOLS.len() * fork_choices.len() * DEPTH_VALUES.len() * DEPTH_CUTS.len(),
    );
    REFUSING_POOLS.iter().for_each(|fraction| {
        fork_choices.iter().for_each(|fork_choice| {
            DEPTH_VALUES.iter().for_each(|depth| {
                DEPTH_CUTS.iter().for_each(|cut| {
                    groups.push(CreditRule::Credit4096.apply(Scenario {
                        mix: MinerMix::HalfIndustrial,
                        pool_fraction: *fraction,
                        weak_depth: *depth,
                        includer_cut: *cut,
                        share_races: Some(ShareRaces::without_losses(*fork_choice)),
                        ..scale_scenario(base, 1.0, *fraction)
                    }));
                });
            });
        });
    });
    let reports = run_refusing_groups(&groups);
    let mut rows = Vec::with_capacity(groups.len() * (REFUSING_FRACTIONS.len() - 1));
    reports.chunks(REFUSING_FRACTIONS.len()).for_each(|group| {
        let all_carry = &group[0];
        group[1..].iter().for_each(|report| {
            let scenario = &report.scenario;
            rows.push(vec![
                pool_percent(scenario.pool_fraction),
                fork_choice_name(report).to_string(),
                scenario.weak_depth.to_string(),
                percent(scenario.includer_cut),
                percent(scenario.non_carrying_fraction),
                percent(honest_weak_lost(report)),
                expected_ratio(&report.miners[0]),
                optional(report.miners[0].swing, two_decimals),
                optional(coalition_gain(report, all_carry), signed_percent),
                signed_percent(refusing_asic_gain(report, all_carry)),
                signed_percent(refusing_asic_gain(all_carry, all_carry)),
            ]);
        });
    });
    let headers = [
        "Pool",
        "Fork choice",
        "WEAK_DEPTH",
        "INCLUDER_CUT",
        "Refusing",
        "Honest weak lost",
        "Bitaxe vs fair",
        "Bitaxe swing",
        "Coalition gains",
        "Refusing ASIC gains",
        "Lone refuser gains",
    ];
    markdown_table(&headers, &rows)
}

#[cfg(test)]
mod tests;
