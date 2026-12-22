// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;

const KEY: KeyHash = [1; 20];
const OTHER: KeyHash = [2; 20];

#[test]
fn a_key_may_lose_two_notes_for_each_share() {
    let now = Instant::now();
    let mut ledger = Ledger::default();
    assert_eq!(ledger.allowance(&KEY, 0, now).left(), 0);
    assert_eq!(ledger.allowance(&KEY, 1, now).left(), 2);
    ledger.lost(&KEY, now);
    assert_eq!(ledger.allowance(&KEY, 1, now).left(), 1);
    ledger.lost(&KEY, now);
    assert_eq!(ledger.allowance(&KEY, 1, now).left(), 0);
    ledger.lost(&KEY, now);
    assert_eq!(ledger.allowance(&KEY, 1, now).left(), 0);
    // Another share found gives two more.
    assert_eq!(ledger.allowance(&KEY, 2, now).left(), 1);
    assert_eq!(ledger.allowance(&OTHER, 1, now).left(), 2);
}

#[test]
fn a_lost_note_counts_for_a_week() {
    let start = Instant::now();
    let mut ledger = Ledger::default();
    ledger.lost(&KEY, start);
    let second = Duration::from_secs(1);
    assert_eq!(
        ledger
            .allowance(&KEY, 1, start + LEDGER_SPAN - second)
            .left(),
        1
    );
    assert_eq!(ledger.allowance(&KEY, 1, start + LEDGER_SPAN).left(), 2);
}

#[test]
fn losses_an_hour_apart_leave_one_by_one() {
    let start = Instant::now();
    let mut ledger = Ledger::default();
    ledger.lost(&KEY, start);
    ledger.lost(&KEY, start + COUNT_SPAN - Duration::from_secs(1));
    ledger.lost(&KEY, start + COUNT_SPAN);
    let week = start + LEDGER_SPAN;
    assert_eq!(ledger.allowance(&KEY, 5, week).lost, 1);
    assert_eq!(ledger.allowance(&KEY, 5, week + COUNT_SPAN).lost, 0);
}

#[test]
fn a_false_claim_pauses_the_key_for_a_week() {
    let start = Instant::now();
    let mut ledger = Ledger::default();
    ledger.false_claim(&KEY, start);
    let second = Duration::from_secs(1);
    let allowance = ledger.allowance(&KEY, 1_000, start + second);
    assert_eq!(allowance.left(), 0);
    assert_eq!(allowance.paused, Some(LEDGER_SPAN - second));
    assert!(!ledger.begin(&KEY, 1_000, start + LEDGER_SPAN - second));
    assert!(ledger.begin(&KEY, 1_000, start + LEDGER_SPAN));
}

/// Notes under way count until they end, so a burst cannot cost more than
/// the allowance.
#[test]
fn notes_under_way_never_pass_the_allowance() {
    let now = Instant::now();
    let mut ledger = Ledger::default();
    assert!(!ledger.begin(&KEY, 0, now));
    assert!(ledger.begin(&KEY, 1, now));
    assert!(ledger.begin(&KEY, 1, now));
    assert!(!ledger.begin(&KEY, 1, now));
    ledger.end(&KEY);
    ledger.lost(&KEY, now);
    assert!(!ledger.begin(&KEY, 1, now));
    ledger.end(&KEY);
    assert!(ledger.begin(&KEY, 1, now));
}

#[test]
fn records_that_say_nothing_are_forgotten() {
    let start = Instant::now();
    let mut ledger = Ledger::default();
    ledger.lost(&KEY, start);
    assert!(ledger.begin(&OTHER, 1, start));
    assert_eq!(ledger.len(), 2);
    ledger.forget_old(start + LEDGER_SPAN);
    assert_eq!(ledger.len(), 1);
    ledger.end(&OTHER);
    ledger.forget_old(start + LEDGER_SPAN);
    assert!(ledger.is_empty());
}
