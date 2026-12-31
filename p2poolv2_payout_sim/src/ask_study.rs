// SPDX-FileCopyrightText: 2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The tables that test section 6 of the design page: weak shares whose
//! number follows what the miners at the minimum ask for (`crate::asks`).
//!
//! Every table runs the adopted design as the scale table does: the band,
//! weak shares and payout levels, every proof on a job at the minimum
//! credited at the weak work, and every class at the payout level a node
//! would leave its machine at.

use crate::asks::{AskRule, WeakAsks};
use crate::constants::{MINI_CEILING_DIFFICULTY, WEAK_FILL_MAX};
use crate::miners::{MinerKind, MinerMix};
use crate::report::{
    income_ratio, markdown_table, optional, percent, pool_percent, rounded, two_decimals,
};
use crate::scenario::{Report, Scenario};
use crate::study::{
    REFUSING_FRACTIONS, ScaleLever, coalition_gain, lever_scenario, refusing_asic_gain,
    run_refusing_groups, scale_scenario, signed_percent, smallest_regular_miner, vs_fair,
};
use crate::tables::{run_scenarios, weak_ratio};

/// Pool sizes of the ask tables, as parts of Bitcoin Cash's hashrate.
const ASK_POOL_FRACTIONS: [f64; 2] = [0.10, 0.30];

/// Bitcoin Cash hashrate multiples of the settling table: today's 3.7 EH/s
/// up to Bitcoin's, about 270 times it.
const ASK_HASHRATE_MULTIPLES: [f64; 4] = [1.0, 10.0, 100.0, 270.0];

/// The hashrate multiple the other ask tables run at: ten times today's,
/// where a pool at 10% of Bitcoin Cash is as large as all of it is today.
const ASK_STUDY_MULTIPLE: f64 = 10.0;

/// The miner mixes of the mixes table, in table order.
pub(crate) const ASK_MIXES: [MinerMix; 7] = [
    MinerMix::Home,
    MinerMix::HalfIndustrial,
    MinerMix::MostlyIndustrial,
    MinerMix::AlmostAllIndustrial,
    MinerMix::Zipf,
    MinerMix::Medium,
    MinerMix::MediumFewBig,
];

/// `WEAK_ASK_DIVISOR` values of the constants table.
const ASK_DIVISORS: [u64; 3] = [16, 64, 256];

/// Node defaults of the constants table: weak shares a month below which a
/// miner's node asks.
const ASK_NODE_DEFAULTS: [f64; 3] = [4.0, 16.0, 64.0];

/// `WEAK_FILL_MAX` values of the constants table.
const ASK_FILL_MAXIMA: [u64; 3] = [64, 160, 320];

/// Parts of the hashrate at the minimum that ask whatever their miners
/// find, in the attack table.
const ALWAYS_ASKING: [f64; 5] = [0.0, 0.01, 0.02, 0.05, 0.25];

/// Parts of the hashrate at the minimum that never ask, in the attack table.
const NEVER_ASKING: [f64; 4] = [0.5, 0.9, 0.97, 0.99];

/// Fractions of chain shares from nodes that carry no asking weak share, in
/// the attack table.
const CENSORING_SHARES: [f64; 4] = [0.25, 0.5, 0.75, 0.9];

/// `INCLUDER_CUT` values of the budget table: the rule's 1% and below.
const BUDGET_INCLUDER_CUTS: [f64; 4] = [0.0, 0.0025, 0.005, 0.01];

/// Bitcoin Cash's hashrate over today's in the share count table: Bitcoin's.
const BITCOIN_LEVEL_MULTIPLE: f64 = 270.0;

/// How many times today's weak shares a share the share count table credits:
/// today's 32, the asks' ceiling of 320, and that ceiling in each of 10, 100
/// and 1,000 share chains nested under one.
const SHARE_COUNT_TIMES: [u64; 5] = [1, 10, 100, 1_000, 10_000];

/// The miner mixes of the budget table: half the hashrate on industrial
/// machines, and nearly all of it.
const BUDGET_MIXES: [MinerMix; 2] = [MinerMix::HalfIndustrial, MinerMix::AlmostAllIndustrial];

/// The pools of the budget table, each with the Bitcoin Cash hashrate over
/// today's, the pool's part of it and its weak share rule: a small pool,
/// where farms mine heavier shares than the minimum and pay no cut, and a
/// large one at both ends of the weak budget.
const BUDGET_POOLS: [(f64, f64, WeakRule); 3] = [
    (1.0, 0.01, WeakRule::Today),
    (ASK_STUDY_MULTIPLE, 0.30, WeakRule::Today),
    (ASK_STUDY_MULTIPLE, 0.30, WeakRule::AtTheCeiling),
];

/// How a row's weak shares are steered.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum WeakRule {
    /// The rules as they are: `WEAK_FILL` weak shares a share.
    Today,
    /// The proposal.
    Asks(WeakAsks),
    /// The rules as they are with `WEAK_FILL` raised to the proposal's
    /// `WEAK_FILL_MAX`, the other way to give small miners more credit.
    AtTheCeiling,
}

impl WeakRule {
    fn name(&self) -> &'static str {
        match self {
            WeakRule::Today => "today",
            WeakRule::Asks(_) => "asks",
            WeakRule::AtTheCeiling => "fill 320",
        }
    }
}

/// The scale table's scenario at `multiple` and `fraction`, its weak shares
/// steered by `rule`.
pub(crate) fn ruled_scenario(
    base: &Scenario,
    multiple: f64,
    fraction: f64,
    rule: WeakRule,
) -> Scenario {
    match rule {
        WeakRule::Today => scale_scenario(base, multiple, fraction),
        WeakRule::Asks(asks) => Scenario {
            weak_asks: Some(asks),
            ..scale_scenario(base, multiple, fraction)
        },
        WeakRule::AtTheCeiling => {
            let today = scale_scenario(base, multiple, fraction);
            let times = WEAK_FILL_MAX / today.weak_fill;
            lever_scenario(base, multiple, fraction, ScaleLever::WeakShares(times))
        }
    }
}

/// The cells every ask table ends with: what the chain's weak shares settle
/// at, what relaying them costs, and what the Bitaxe and the ASIC get.
pub(crate) fn outcome_cells(report: &Report) -> Vec<String> {
    let chain = report.home_chain();
    let weak = chain.weak.unwrap_or_default();
    let weak_difficulty = (chain.asert_difficulty / weak.mean_ratio).max(MINI_CEILING_DIFFICULTY);
    let mut cells = vec![
        rounded(weak.carried_per_share),
        weak_ratio(report),
        percent(weak.asking_fraction),
        rounded(report.weak_shares_per_second()),
        rounded(report.bytes_per_second() / 1_000.0),
        rounded(smallest_regular_miner(weak_difficulty) / 1.0e12),
    ];
    report.miners.iter().for_each(|miner| {
        cells.extend([
            rounded(miner.weak_shares_per_month),
            rounded(miner.payments_per_month),
            percent(miner.months_without_payment),
            optional(miner.swing, two_decimals),
            income_ratio(miner),
        ]);
    });
    cells
}

/// The headers of `outcome_cells`, after the `leading` ones.
pub(crate) fn outcome_headers(leading: &[&str]) -> Vec<String> {
    let mut headers: Vec<String> = leading.iter().map(|cell| cell.to_string()).collect();
    headers.extend(
        [
            "Weak a share",
            "R",
            "Asking",
            "Weak/s",
            "KB/s",
            "Smallest miner with 3 weak shares a month (TH/s)",
        ]
        .iter()
        .map(|cell| cell.to_string()),
    );
    ["Bitaxe", "ASIC"].iter().for_each(|name| {
        headers.extend(
            ["weak/mo", "pay/mo", "empty months", "swing", "vs fair"]
                .iter()
                .map(|column| format!("{name} {column}")),
        );
    });
    headers
}

/// A table of `rows`, each a scenario with its leading cells.
pub(crate) fn ask_table(leading: &[&str], rows: Vec<(Vec<String>, Scenario)>) -> String {
    let (labels, scenarios): (Vec<Vec<String>>, Vec<Scenario>) = rows.into_iter().unzip();
    let reports = run_scenarios(&scenarios);
    let rows: Vec<Vec<String>> = labels
        .into_iter()
        .zip(&reports)
        .map(|(mut cells, report)| {
            cells.extend(outcome_cells(report));
            cells
        })
        .collect();
    let headers = outcome_headers(leading);
    let headers: Vec<&str> = headers.iter().map(String::as_str).collect();
    markdown_table(&headers, &rows)
}

/// Where the asks settle: today's rule, the proposal and `WEAK_FILL` raised
/// to the proposal's ceiling, at 10 and 30% of Bitcoin Cash and 1 to 270
/// times today's hashrate, 50% industrial.
pub fn weak_asks(base: &Scenario) -> String {
    let rules = [
        WeakRule::Today,
        WeakRule::Asks(WeakAsks::default()),
        WeakRule::AtTheCeiling,
    ];
    let rows = ASK_HASHRATE_MULTIPLES
        .into_iter()
        .flat_map(|multiple| {
            ASK_POOL_FRACTIONS.into_iter().flat_map(move |fraction| {
                rules.into_iter().map(move |rule| {
                    (
                        vec![
                            format!("x{multiple}"),
                            pool_percent(fraction),
                            rule.name().to_string(),
                        ],
                        ruled_scenario(base, multiple, fraction, rule),
                    )
                })
            })
        })
        .collect();
    ask_table(&["BCH hashrate", "Pool", "Rule"], rows)
}

/// The proposal in every miner mix, beside today's rule, at ten times
/// today's hashrate.
pub fn weak_asks_mixes(base: &Scenario) -> String {
    let rules = [WeakRule::Today, WeakRule::Asks(WeakAsks::default())];
    let rows = ASK_MIXES
        .into_iter()
        .flat_map(|mix| {
            ASK_POOL_FRACTIONS.into_iter().flat_map(move |fraction| {
                rules.into_iter().map(move |rule| {
                    (
                        vec![
                            mix.name().to_string(),
                            pool_percent(fraction),
                            rule.name().to_string(),
                        ],
                        Scenario {
                            mix,
                            ..ruled_scenario(base, ASK_STUDY_MULTIPLE, fraction, rule)
                        },
                    )
                })
            })
        })
        .collect();
    ask_table(&["Mix", "Pool", "Rule"], rows)
}

/// The proposal's constants: `WEAK_ASK_DIVISOR`, the node default and
/// `WEAK_FILL_MAX`, each varied alone from the proposed values, in a pool at
/// 30% of a Bitcoin Cash ten times today's, in the 50% industrial and Zipf
/// mixes.
pub fn weak_asks_constants(base: &Scenario) -> String {
    let proposed = WeakAsks::default();
    let divisors = ASK_DIVISORS.into_iter().map(|ask_divisor| WeakAsks {
        rule: AskRule {
            ask_divisor,
            ..proposed.rule
        },
        ..proposed
    });
    let node_defaults = ASK_NODE_DEFAULTS
        .into_iter()
        .map(|weak_shares_per_month| WeakAsks {
            weak_shares_per_month,
            ..proposed
        });
    let fill_maxima = ASK_FILL_MAXIMA.into_iter().map(|weak_fill_max| WeakAsks {
        rule: AskRule {
            weak_fill_max,
            ..proposed.rule
        },
        ..proposed
    });
    let variants: Vec<WeakAsks> = divisors.chain(node_defaults).chain(fill_maxima).collect();
    let rows = [MinerMix::HalfIndustrial, MinerMix::Zipf]
        .into_iter()
        .flat_map(|mix| {
            variants.clone().into_iter().map(move |asks| {
                (
                    vec![
                        mix.name().to_string(),
                        asks.rule.ask_divisor.to_string(),
                        asks.weak_shares_per_month.to_string(),
                        asks.rule.weak_fill_max.to_string(),
                    ],
                    Scenario {
                        mix,
                        ..ruled_scenario(base, ASK_STUDY_MULTIPLE, 0.30, WeakRule::Asks(asks))
                    },
                )
            })
        })
        .collect();
    ask_table(
        &[
            "Mix",
            "WEAK_ASK_DIVISOR",
            "Node default (weak shares a month)",
            "WEAK_FILL_MAX",
        ],
        rows,
    )
}

/// The attacks on the asks. Hashrate that asks whatever its miners find, in
/// a pool that needs no more weak shares (10% of today's Bitcoin Cash).
/// Then, in a pool that does (30% of a Bitcoin Cash ten times today's):
/// hashrate that never asks, the industrial miners mining at the minimum
/// without asking, and nodes that carry no weak share that asks.
pub fn weak_asks_attacks(base: &Scenario) -> String {
    let proposed = WeakAsks::default();
    let asking = WeakRule::Asks(proposed);
    let needy = |rule: WeakRule| ruled_scenario(base, ASK_STUDY_MULTIPLE, 0.30, rule);
    let mut rows: Vec<(Vec<String>, Scenario)> = Vec::with_capacity(24);
    let mut push = |attack: &str, size: String, pool: &str, scenario: Scenario| {
        rows.push((vec![attack.to_string(), size, pool.to_string()], scenario));
    };
    ALWAYS_ASKING.into_iter().for_each(|always_asking| {
        push(
            "asks whatever it finds",
            percent(always_asking),
            "x1, 10%",
            ruled_scenario(
                base,
                1.0,
                0.10,
                WeakRule::Asks(WeakAsks {
                    always_asking,
                    ..proposed
                }),
            ),
        );
    });
    push(
        "none, today's rule",
        "-".to_string(),
        "x10, 30%",
        needy(WeakRule::Today),
    );
    push("none", "-".to_string(), "x10, 30%", needy(asking));
    NEVER_ASKING.into_iter().for_each(|never_asking| {
        push(
            "never asks",
            percent(never_asking),
            "x10, 30%",
            needy(WeakRule::Asks(WeakAsks {
                never_asking,
                ..proposed
            })),
        );
    });
    [WeakRule::Today, asking].into_iter().for_each(|rule| {
        push(
            "industrial miners at the minimum",
            rule.name().to_string(),
            "x10, 30%",
            Scenario {
                big_node_at_minimum: true,
                ..needy(rule)
            },
        );
    });
    CENSORING_SHARES.into_iter().for_each(|censoring_shares| {
        push(
            "carries no asking weak share",
            percent(censoring_shares),
            "x10, 30%",
            needy(WeakRule::Asks(WeakAsks {
                censoring_shares,
                ..proposed
            })),
        );
    });
    ask_table(&["Attack", "Its part", "BCH hashrate, pool"], rows)
}

/// What more credited work alone does for a small miner at Bitcoin's
/// hashrate: the rules as they are with up to 10,000 times today's weak
/// shares a share, as many as chains nested under the share chain would add
/// between them. No node could check these counts; the table asks what they
/// would be worth.
pub fn share_count_limit(base: &Scenario) -> String {
    let rows = ASK_POOL_FRACTIONS
        .into_iter()
        .flat_map(|fraction| {
            SHARE_COUNT_TIMES.into_iter().map(move |times| {
                (
                    vec![pool_percent(fraction), format!("x{times}")],
                    lever_scenario(
                        base,
                        BITCOIN_LEVEL_MULTIPLE,
                        fraction,
                        ScaleLever::WeakShares(times),
                    ),
                )
            })
        })
        .collect();
    ask_table(&["Pool", "Weak shares over today's"], rows)
}

/// What the includer's cut costs the home miners, and what refusing to carry
/// others' weak shares earns at each cut, in a small pool and in a large one
/// at 32 and at 320 weak shares a share.
///
/// The asks' own queue has no refusing nodes, so the upper end runs a fixed
/// `WEAK_FILL` of 320, where the asks settle in such a pool.
pub fn includer_cut_budget(base: &Scenario) -> String {
    let groups: Vec<Scenario> = BUDGET_POOLS
        .into_iter()
        .flat_map(|(multiple, fraction, rule)| {
            BUDGET_MIXES.into_iter().flat_map(move |mix| {
                BUDGET_INCLUDER_CUTS.into_iter().map(move |cut| Scenario {
                    mix,
                    includer_cut: cut,
                    ..ruled_scenario(base, multiple, fraction, rule)
                })
            })
        })
        .collect();
    let reports = run_refusing_groups(&groups);
    let rows: Vec<Vec<String>> = reports
        .chunks(REFUSING_FRACTIONS.len())
        .map(|group| budget_row(&group[0], &group[1], &group[2]))
        .collect();
    let headers = [
        "BCH hashrate",
        "Pool",
        "Mix",
        "Hashrate at the minimum",
        "Weak a share",
        "INCLUDER_CUT",
        "Home miners pay",
        "Home miners get back",
        "Home miners, net",
        "Bitaxe vs fair",
        "Lone refuser gains",
        "50% refusing gain",
        "90% refusing gain",
        "Bitaxe vs fair, 90% refusing",
    ];
    markdown_table(&headers, &rows)
}

/// One row of the budget table: the run where every node carries, and the
/// ones where half and nine tenths of the hashrate refuse.
fn budget_row(all_carry: &Report, half_refuse: &Report, most_refuse: &Report) -> Vec<String> {
    let (paid, received) = home_cuts(all_carry);
    let weak = all_carry.home_chain().weak.unwrap_or_default();
    vec![
        format!("x{}", all_carry.scenario.hashrate_multiple),
        percent(all_carry.scenario.pool_fraction),
        all_carry.scenario.mix.name().to_string(),
        percent(all_carry.home_chain().minimum_hashrate_fraction),
        rounded(weak.carried_per_share),
        percent(all_carry.scenario.includer_cut),
        three_decimals_percent(paid),
        three_decimals_percent(received),
        format!("{:+.3}%", (received - paid) * 100.0),
        format!("{:.3}", vs_fair(all_carry, 0)),
        signed_percent(refusing_asic_gain(all_carry, all_carry)),
        optional(coalition_gain(half_refuse, all_carry), signed_percent),
        optional(coalition_gain(most_refuse, all_carry), signed_percent),
        format!("{:.3}", vs_fair(most_refuse, 0)),
    ]
}

/// What the home miners pay in includer cuts and what their own shares
/// receive as carriers, each as a part of their fair income.
pub(crate) fn home_cuts(report: &Report) -> (f64, f64) {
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

pub(crate) fn three_decimals_percent(fraction: f64) -> String {
    format!("{:.3}%", fraction * 100.0)
}

#[cfg(test)]
mod tests;
