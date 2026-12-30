// SPDX-FileCopyrightText: 2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;
use crate::miners::{MinerKind, TrackedMiner};
use crate::scenario::{Report, WeakCredit};
use crate::tables::{Table, base_scenario, tracked_with_non_carrying_asic};
use crate::weak::{
    WeakClass, WeakQueueInputs, simulate_weak_queue, simulate_weak_queue_with_classes,
};
use p2poolv2_netsim::random::SimulationRandom;

fn assert_cut_conserved(report: &Report) {
    let paid: f64 = report
        .classes
        .iter()
        .map(|class| class.includer_paid_per_month)
        .sum();
    let received: f64 = report
        .classes
        .iter()
        .map(|class| class.includer_received_per_month)
        .sum();
    let scale = paid.max(received).max(1.0);
    assert!(
        (paid - received).abs() / scale < 1e-9,
        "paid={paid}, received={received}"
    );
}

#[test]
fn expected_income_equals_fair_income_with_zero_cut_and_no_stale_shares() {
    let scenario = CreditRule::Credit4096.apply(Scenario {
        mix: MinerMix::HalfIndustrial,
        pool_fraction: 0.10,
        stale_rate: 0.0,
        includer_cut: 0.0,
        weak_depth: 48,
        weak_queue_shares: 100_000,
        ..scale_scenario(&base_scenario(1, 1), 1.0, 0.10)
    });
    let report = scenario.run();
    let outliers: Vec<String> = report
        .classes
        .iter()
        .filter_map(|class| {
            let ratio = class.expected_income_per_month / class.fair_income_per_month;
            ((ratio - 1.0).abs() >= 1e-3).then(|| format!("{}={ratio}", class.name))
        })
        .collect();
    assert!(outliers.is_empty(), "class income outliers: {outliers:?}");
}

#[test]
fn includer_cut_is_conserved_with_zero_refusing_and_races() {
    let flat = CreditRule::Credit4096.apply(Scenario {
        mix: MinerMix::HalfIndustrial,
        pool_fraction: 0.10,
        non_carrying_fraction: 0.0,
        includer_cut: 0.01,
        weak_queue_shares: 50_000,
        ..scale_scenario(&base_scenario(1, 7), 1.0, 0.10)
    });
    assert_cut_conserved(&flat.run());

    let raced = Scenario {
        share_races: Some(ShareRaces::without_losses(ForkChoice::WeakWorkSiblings)),
        ..flat
    };
    assert_cut_conserved(&raced.run());
}

#[test]
fn includer_cut_is_conserved_with_half_refusing_and_races() {
    let flat = CreditRule::Credit4096.apply(Scenario {
        mix: MinerMix::HalfIndustrial,
        pool_fraction: 0.10,
        non_carrying_fraction: 0.5,
        includer_cut: 0.01,
        weak_queue_shares: 50_000,
        ..scale_scenario(&base_scenario(1, 7), 1.0, 0.10)
    });
    assert_cut_conserved(&flat.run());

    let raced = Scenario {
        share_races: Some(ShareRaces::without_losses(ForkChoice::WeakWorkSiblings)),
        ..flat
    };
    assert_cut_conserved(&raced.run());
}

#[test]
fn includer_cut_is_conserved_with_ninety_percent_refusing_and_races() {
    let flat = CreditRule::Credit4096.apply(Scenario {
        mix: MinerMix::HalfIndustrial,
        pool_fraction: 0.10,
        non_carrying_fraction: 0.9,
        includer_cut: 0.01,
        weak_queue_shares: 50_000,
        ..scale_scenario(&base_scenario(1, 7), 1.0, 0.10)
    });
    assert_cut_conserved(&flat.run());

    let raced = Scenario {
        share_races: Some(ShareRaces::without_losses(ForkChoice::WeakWorkSiblings)),
        ..flat
    };
    assert_cut_conserved(&raced.run());
}

#[test]
fn includer_cut_is_conserved_when_all_nodes_are_non_carrying() {
    let report = CreditRule::Credit4096
        .apply(Scenario {
            mix: MinerMix::HalfIndustrial,
            pool_fraction: 0.10,
            non_carrying_fraction: 1.0,
            includer_cut: 0.01,
            tracked: vec![
                TrackedMiner {
                    on_carrying_node: false,
                    ..TrackedMiner::bitaxe()
                },
                TrackedMiner::non_carrying_asic(),
            ],
            weak_queue_shares: 50_000,
            ..scale_scenario(&base_scenario(1, 7), 1.0, 0.10)
        })
        .run();
    assert_cut_conserved(&report);
}

#[test]
fn simulate_weak_queue_with_classes_matches_legacy_when_uncapped() {
    let inputs = WeakQueueInputs {
        carrying_minimum_shares_per_period: 0.7,
        non_carrying_minimum_shares_per_period: 0.3,
        carrying_share_fraction: 0.6,
        weak_cap: 64,
        weak_fill: 32,
        weak_depth: 48,
        ratio_max: 256,
        ceiling_ratio: 1.0e9,
        shares: 20_000,
        warmup_shares: 5_000,
    };
    let classes = [
        WeakClass {
            shares_per_period: 0.7,
            max_ratio: f64::INFINITY,
            on_carrying_node: true,
        },
        WeakClass {
            shares_per_period: 0.3,
            max_ratio: f64::INFINITY,
            on_carrying_node: false,
        },
    ];
    let legacy = simulate_weak_queue(&inputs, &mut SimulationRandom::from_seed(42));
    let het =
        simulate_weak_queue_with_classes(&inputs, &classes, &mut SimulationRandom::from_seed(42));
    assert_eq!(legacy, het.queue);
    assert_eq!(het.classes.len(), 2);
    assert!(
        (het.classes[0].mean_inv_ratio + het.classes[0].mean_weak_work_per_share - 1.0).abs()
            < 1e-12
    );
    assert!(
        (het.classes[1].mean_inv_ratio + het.classes[1].mean_weak_work_per_share - 1.0).abs()
            < 1e-12
    );
}

#[test]
fn large_miners_produce_no_weak_shares_and_pay_no_cut_under_credit_target() {
    let scenario = CreditRule::Credit4096.apply(Scenario {
        mix: MinerMix::HalfIndustrial,
        pool_fraction: 0.10,
        includer_cut: 0.01,
        weak_queue_shares: 50_000,
        ..scale_scenario(&base_scenario(1, 1), 1.0, 0.10)
    });
    let report = scenario.run();
    let industrial_count = report
        .classes
        .iter()
        .filter(|class| class.kind == MinerKind::Industrial)
        .count();
    assert!(industrial_count > 0);
    let violating: Vec<String> = report
        .classes
        .iter()
        .filter(|class| {
            class.kind == MinerKind::Industrial
                && (class.weak_rate != 0.0 || class.includer_paid_per_month != 0.0)
        })
        .map(|class| {
            format!(
                "{}(weak_rate={}, paid={})",
                class.name, class.weak_rate, class.includer_paid_per_month
            )
        })
        .collect();
    assert!(
        violating.is_empty(),
        "industrial classes with weak shares or cut: {violating:?}"
    );
}

#[test]
fn home_miners_pay_net_includer_cut_to_industrial_miners_at_1x_pool() {
    let base = base_scenario(1, 1);
    let half = CreditRule::Credit4096
        .apply(Scenario {
            mix: MinerMix::HalfIndustrial,
            pool_fraction: 0.10,
            includer_cut: 0.01,
            weak_queue_shares: 50_000,
            ..scale_scenario(&base, 1.0, 0.10)
        })
        .run();
    let (half_paid, half_recv) = home_cuts(&half);
    let half_net = half_recv - half_paid;
    assert!(
        half_net < -0.004 && half_net > -0.006,
        "half_net={half_net}"
    );

    let mostly = CreditRule::Credit4096
        .apply(Scenario {
            mix: MinerMix::MostlyIndustrial,
            pool_fraction: 0.10,
            includer_cut: 0.01,
            weak_queue_shares: 50_000,
            ..scale_scenario(&base, 1.0, 0.10)
        })
        .run();
    let (mostly_paid, mostly_recv) = home_cuts(&mostly);
    let mostly_net = mostly_recv - mostly_paid;
    assert!(
        mostly_net < -0.008 && mostly_net > -0.010,
        "mostly_net={mostly_net}"
    );
}

#[test]
fn bitaxe_gets_more_weak_shares_with_raised_ratio_max_at_10x_30_percent() {
    let base = base_scenario(10, 1);
    let scenario_base = Scenario {
        mix: MinerMix::HalfIndustrial,
        weak_credit: WeakCredit::WeakWork,
        weak_queue_shares: 100_000,
        ..scale_scenario(&base, 10.0, 0.30)
    };
    let today = CreditRule::Today.apply(scenario_base.clone()).run();
    let credit = CreditRule::Credit4096.apply(scenario_base).run();
    assert!(
        credit.miners[0].weak_shares_per_month > today.miners[0].weak_shares_per_month,
        "credit={} today={}",
        credit.miners[0].weak_shares_per_month,
        today.miners[0].weak_shares_per_month
    );
}

#[test]
fn all_four_credit_target_tables_are_registered() {
    assert_eq!(Table::parse("credit-target"), Ok(Table::CreditTarget));
    assert_eq!(
        Table::parse("credit-target-budget"),
        Ok(Table::CreditTargetBudget)
    );
    assert_eq!(
        Table::parse("credit-target-refusing"),
        Ok(Table::CreditTargetRefusing)
    );
    assert_eq!(
        Table::parse("credit-target-weak-depth"),
        Ok(Table::CreditTargetWeakDepth)
    );
}

#[test]
fn lone_refuser_gain_is_zero_at_zero_cut_half_industrial_without_races() {
    let base = base_scenario(1, 1);
    let zero_cut = CreditRule::Credit4096
        .apply(Scenario {
            mix: MinerMix::HalfIndustrial,
            pool_fraction: 0.10,
            includer_cut: 0.0,
            share_races: None,
            tracked: tracked_with_non_carrying_asic(),
            weak_queue_shares: 50_000,
            ..scale_scenario(&base, 1.0, 0.10)
        })
        .run();
    let zero_gain = refusing_asic_gain(&zero_cut, &zero_cut);
    assert!(zero_gain.abs() < 1e-12, "zero_gain={zero_gain}");

    let one_percent = CreditRule::Credit4096
        .apply(Scenario {
            mix: MinerMix::HalfIndustrial,
            pool_fraction: 0.10,
            includer_cut: 0.01,
            share_races: None,
            tracked: tracked_with_non_carrying_asic(),
            weak_queue_shares: 50_000,
            ..scale_scenario(&base, 1.0, 0.10)
        })
        .run();
    let one_gain = refusing_asic_gain(&one_percent, &one_percent);
    assert!(one_gain < 0.0, "one_gain={one_gain}");
}

#[test]
fn lone_refuser_gain_is_zero_at_zero_cut_mostly_industrial_without_races() {
    let base = base_scenario(1, 1);
    let zero_cut = CreditRule::Credit4096
        .apply(Scenario {
            mix: MinerMix::MostlyIndustrial,
            pool_fraction: 0.10,
            includer_cut: 0.0,
            share_races: None,
            tracked: tracked_with_non_carrying_asic(),
            weak_queue_shares: 50_000,
            ..scale_scenario(&base, 1.0, 0.10)
        })
        .run();
    let zero_gain = refusing_asic_gain(&zero_cut, &zero_cut);
    assert!(zero_gain.abs() < 1e-12, "zero_gain={zero_gain}");

    let one_percent = CreditRule::Credit4096
        .apply(Scenario {
            mix: MinerMix::MostlyIndustrial,
            pool_fraction: 0.10,
            includer_cut: 0.01,
            share_races: None,
            tracked: tracked_with_non_carrying_asic(),
            weak_queue_shares: 50_000,
            ..scale_scenario(&base, 1.0, 0.10)
        })
        .run();
    let one_gain = refusing_asic_gain(&one_percent, &one_percent);
    assert!(one_gain < 0.0, "one_gain={one_gain}");
}

#[test]
fn credit_asks_beats_today_asks_on_bandwidth_and_small_miner_credit() {
    let base = base_scenario(10, 1);
    let ten_percent = Scenario {
        mix: MinerMix::HalfIndustrial,
        weak_credit: WeakCredit::WeakWork,
        weak_queue_shares: 50_000,
        ..scale_scenario(&base, 10.0, 0.10)
    };
    let today_10 = CreditRule::TodayAsks.apply(ten_percent.clone()).run();
    let credit_10 = CreditRule::CreditAsks.apply(ten_percent).run();
    assert!(
        credit_10.bytes_per_second() < today_10.bytes_per_second(),
        "credit={} today={}",
        credit_10.bytes_per_second(),
        today_10.bytes_per_second()
    );

    let thirty_percent = Scenario {
        mix: MinerMix::HalfIndustrial,
        weak_credit: WeakCredit::WeakWork,
        weak_queue_shares: 50_000,
        ..scale_scenario(&base, 10.0, 0.30)
    };
    let today_30 = CreditRule::TodayAsks.apply(thirty_percent.clone()).run();
    let credit_30 = CreditRule::CreditAsks.apply(thirty_percent).run();
    assert!(
        credit_30.miners[0].weak_shares_per_month > today_30.miners[0].weak_shares_per_month,
        "credit={} today={}",
        credit_30.miners[0].weak_shares_per_month,
        today_30.miners[0].weak_shares_per_month
    );
}

#[test]
fn credit_fill_320_conserves_includer_cut() {
    let report = CreditRule::CreditFill320
        .apply(Scenario {
            mix: MinerMix::HalfIndustrial,
            includer_cut: 0.01,
            non_carrying_fraction: 0.5,
            weak_queue_shares: 50_000,
            ..scale_scenario(&base_scenario(1, 7), 10.0, 0.30)
        })
        .run();
    assert_cut_conserved(&report);
}

#[test]
fn zipf_10x_30_percent_lone_refuser_loses_includer_cut_at_ratio_max_4096() {
    let report = CreditRule::Credit4096
        .apply(Scenario {
            mix: MinerMix::Zipf,
            includer_cut: 0.01,
            share_races: None,
            tracked: tracked_with_non_carrying_asic(),
            weak_queue_shares: 50_000,
            ..scale_scenario(&base_scenario(1, 1), 10.0, 0.30)
        })
        .run();
    let gain = refusing_asic_gain(&report, &report);
    assert!(gain < -0.002, "expected loss below -0.2%, got {gain}");
    assert_cut_conserved(&report);
}

#[test]
fn zipf_10x_30_percent_lone_refuser_loses_includer_cut_at_fill_320() {
    let report = CreditRule::CreditFill320
        .apply(Scenario {
            mix: MinerMix::Zipf,
            includer_cut: 0.01,
            share_races: None,
            tracked: tracked_with_non_carrying_asic(),
            weak_queue_shares: 50_000,
            ..scale_scenario(&base_scenario(1, 1), 10.0, 0.30)
        })
        .run();
    let gain = refusing_asic_gain(&report, &report);
    assert!(gain < -0.002, "expected loss below -0.2%, got {gain}");
    assert_cut_conserved(&report);
}
