// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;

const SUBSIDY: u64 = 312_500_000;
const TEN_MINUTES: Duration = Duration::from_secs(600);
const ONE_MINUTE: Duration = Duration::from_secs(60);

#[test]
fn the_lab_megabyte_loses_about_170_000_sat_per_hop() {
    // lab.md: 1 MB, hash-heavy as measured, checked in 0.13 s: a delay of
    // 0.33 s per hop and an expected loss of 170,000 sat per hop.
    let settings = BarSettings::default();
    let delay = settings.delay_per_hop(974_144, Duration::from_millis(130));
    assert!((delay.as_secs_f64() - 0.323).abs() < 0.001, "{delay:?}");
    let bar = settings.bar(
        974_144,
        Duration::from_millis(130),
        SUBSIDY,
        TEN_MINUTES,
        Route::Note,
    );
    let loss_per_hop = (bar - 974_144) / 6;
    assert!(
        (165_000..=172_000).contains(&loss_per_hop),
        "{loss_per_hop}"
    );
}

#[test]
fn the_bar_in_satoshis_stays_with_one_minute_blocks() {
    // A tenth of the reward ten times as often: within the 3% the lab
    // found the linear bar overcharges by.
    let settings = BarSettings::default();
    let check = Duration::from_millis(105);
    let ten = settings.bar(974_144, check, SUBSIDY, TEN_MINUTES, Route::Note);
    let one = settings.bar(974_144, check, SUBSIDY / 10, ONE_MINUTE, Route::Note);
    assert!(one <= ten);
    assert!(ten - one < ten / 33, "{ten} {one}");
}

#[test]
fn an_envelope_pays_twice_the_bar_by_default() {
    let settings = BarSettings::default();
    let check = Duration::from_millis(4);
    let note = settings.bar(1_000, check, SUBSIDY, TEN_MINUTES, Route::Note);
    let local = settings.bar(1_000, check, SUBSIDY, TEN_MINUTES, Route::Local);
    let envelope = settings.bar(1_000, check, SUBSIDY, TEN_MINUTES, Route::Envelope);
    assert_eq!(note, local);
    assert!(envelope.abs_diff(2 * note) <= 1, "{note} {envelope}");

    let half = BarSettings {
        envelope_surcharge_percent: 50,
        ..BarSettings::default()
    };
    let envelope = half.bar(1_000, check, SUBSIDY, TEN_MINUTES, Route::Envelope);
    assert!(envelope.abs_diff(note * 3 / 2) <= 1, "{note} {envelope}");
}

#[test]
fn no_risk_leaves_the_ordinary_fee() {
    let settings = BarSettings {
        round_trip: Duration::ZERO,
        ..BarSettings::default()
    };
    // No reward at risk: the bar is 1 sat per byte, rounded up.
    assert_eq!(
        settings.bar(1_001, Duration::ZERO, 0, TEN_MINUTES, Route::Note),
        1_001
    );
    let zero_margin = BarSettings {
        margin: 0.0,
        ..BarSettings::default()
    };
    assert_eq!(
        zero_margin.bar(
            250,
            Duration::from_secs(1),
            SUBSIDY,
            TEN_MINUTES,
            Route::Note
        ),
        250
    );
}

/// The pool as a node sees it that has this margin and burn price.
fn pool(margin: f64, price_per_kb: u64) -> PoolBar {
    PoolBar {
        bar: BarSettings {
            margin,
            ..BarSettings::default()
        },
        envelope: EnvelopeSettings {
            price_per_kb,
            ..EnvelopeSettings::default()
        },
        reward: SUBSIDY,
        interval: TEN_MINUTES,
    }
}

fn least_fee(margin: f64) -> u64 {
    pool(margin, 1_000).least_fee(1_000, Duration::from_millis(4), Route::Note)
}

#[test]
fn the_pool_asks_the_usual_fee_when_this_node_asks_less() {
    assert_eq!(least_fee(1.5), least_fee(3.0));
}

#[test]
fn the_pool_asks_this_nodes_fee_when_it_asks_more() {
    let usual = least_fee(3.0) - 1_000;
    let more = least_fee(6.0) - 1_000;
    assert!(more.abs_diff(2 * usual) <= 1, "{usual} {more}");
}

#[test]
fn the_pool_asks_the_usual_burn_when_this_node_asks_less() {
    assert_eq!(pool(3.0, 999).least_burn(1_000), 1_000);
}

#[test]
fn the_pool_asks_this_nodes_burn_when_it_asks_more() {
    assert_eq!(pool(3.0, 1_001).least_burn(1_000), 1_001);
}

#[test]
fn a_slower_check_raises_the_bar() {
    let settings = BarSettings::default();
    let fast = settings.bar(
        1_000,
        Duration::from_millis(4),
        SUBSIDY,
        ONE_MINUTE,
        Route::Note,
    );
    let slow = settings.bar(
        1_000,
        Duration::from_millis(400),
        SUBSIDY,
        ONE_MINUTE,
        Route::Note,
    );
    assert!(slow > fast);
}
