// SPDX-FileCopyrightText: 2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;
use crate::constants::HOME_MINER_HASHRATE;
use crate::tables::base_scenario;

/// A share at `0.0` counts from here on.
const COUNTS: f64 = COUNTED_AFTER_SECONDS;

#[test]
fn a_share_counts_for_a_week_from_100_shares_on() {
    let without = time_without(&[0.0], 0.0, COUNTS + 2.0 * WEEK_SECONDS);
    assert_eq!(
        without,
        (COUNTS + WEEK_SECONDS) / (COUNTS + 2.0 * WEEK_SECONDS)
    );
}

#[test]
fn shares_a_week_apart_leave_no_time_without() {
    let finds = [0.0, WEEK_SECONDS, 2.0 * WEEK_SECONDS];
    assert_eq!(
        time_without(&finds, COUNTS, COUNTS + 3.0 * WEEK_SECONDS),
        0.0
    );
}

#[test]
fn shares_more_than_a_week_apart_leave_the_time_between() {
    let finds = [0.0, WEEK_SECONDS + 60.0];
    let without = time_without(&finds, COUNTS, COUNTS + 2.0 * WEEK_SECONDS + 60.0);
    assert_eq!(without, 60.0 / (2.0 * WEEK_SECONDS + 60.0));
}

#[test]
fn a_note_before_the_share_counts_is_held_back() {
    assert_eq!(count_held_back(&[0.0], &[COUNTS - 1.0], 2, || false), 1);
}

#[test]
fn a_note_from_when_the_share_counts_goes_out() {
    assert_eq!(count_held_back(&[0.0], &[COUNTS], 2, || false), 0);
}

#[test]
fn a_note_just_inside_the_share_s_week_goes_out() {
    let note = COUNTS + WEEK_SECONDS - 1.0;
    assert_eq!(count_held_back(&[0.0], &[note], 2, || false), 0);
}

#[test]
fn a_note_at_the_end_of_the_share_s_week_is_held_back() {
    let note = COUNTS + WEEK_SECONDS;
    assert_eq!(count_held_back(&[0.0], &[note], 2, || false), 1);
}

#[test]
fn the_third_note_waits_after_two_lost_on_one_share() {
    let notes = [COUNTS, COUNTS + 1.0, COUNTS + 2.0];
    assert_eq!(count_held_back(&[0.0], &notes, 2, || true), 1);
}

#[test]
fn two_shares_allow_four_lost_notes() {
    let notes = [
        COUNTS,
        COUNTS + 1.0,
        COUNTS + 2.0,
        COUNTS + 3.0,
        COUNTS + 4.0,
    ];
    assert_eq!(count_held_back(&[0.0, 0.0], &notes, 2, || true), 1);
}

/// The first share counts until the second one does, so one always counts.
#[test]
fn a_lost_note_counts_just_short_of_a_week() {
    let notes = [COUNTS, COUNTS + WEEK_SECONDS - 1.0];
    assert_eq!(count_held_back(&[0.0, WEEK_SECONDS], &notes, 1, || true), 1);
}

#[test]
fn a_lost_note_is_forgotten_after_a_week() {
    let notes = [COUNTS, COUNTS + WEEK_SECONDS];
    assert_eq!(count_held_back(&[0.0, WEEK_SECONDS], &notes, 1, || true), 0);
}

#[test]
fn a_miner_who_finds_nothing_announces_nothing() {
    let sender = Sender {
        finds_per_week: 0.0,
        notes_per_week: 10.0,
        lost_fraction: 0.0,
        lost_per_share: 2,
    };
    let outcome = simulate_sender(&sender, 100, &mut SimulationRandom::from_seed(1));
    assert_eq!(outcome.time_without, 1.0);
    assert_eq!(outcome.held_back, 1.0);
}

/// With one find a week on average, a week has none e^-1 of the time, and a
/// sender who loses nothing is held back just then.
#[test]
fn who_loses_nothing_waits_only_while_nothing_counts() {
    let sender = Sender {
        finds_per_week: 1.0,
        notes_per_week: 10.0,
        lost_fraction: 0.0,
        lost_per_share: 2,
    };
    let outcome = simulate_sender(&sender, 20_000, &mut SimulationRandom::from_seed(1));
    let expected = (-1.0_f64).exp();
    assert!((outcome.time_without - expected).abs() < 0.01);
    assert!((outcome.held_back - expected).abs() < 0.01);
}

#[test]
fn half_of_all_first_shares_come_within_the_median() {
    assert_eq!(
        first_wait_seconds(1.0, 0.5),
        WEEK_SECONDS * 2.0_f64.ln() + COUNTS
    );
}

/// The Bitaxe's finds in the payout simulation and its work over the weak
/// difficulty are the same count, so a larger key's may be taken from its
/// hashrate alone.
#[test]
fn a_bitaxe_finds_what_its_hashrate_is_worth() {
    let base = Scenario {
        weak_queue_shares: 50_000,
        ..base_scenario(200, 1)
    };
    let reports = run_pools(&base, &[(1.0, 0.10)]);
    let finds = bitaxe_finds_per_week(&reports[0]);
    let worth = worth_per_week(&reports[0], HOME_MINER_HASHRATE);
    assert!(
        (finds / worth - 1.0).abs() < 0.05,
        "{finds} against {worth}"
    );
}
