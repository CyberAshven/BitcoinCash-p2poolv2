// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use crate::out_of_band::test_support::{coin, held, tx};

fn waiting(seed: u8, fee: u64, seen: u64) -> Waiting {
    Waiting {
        payload: held(vec![tx(&[coin(seed, 0)], &[1_000])], fee, Route::Note, seen),
        spent: None,
        looked_at: None,
    }
}

fn unchecked(seed: u8, seen: u64) -> Unchecked {
    Unchecked {
        payload: Payload::from_transactions(vec![tx(&[coin(seed, 0)], &[1_000])]).unwrap(),
        route: Route::Note,
        seen,
        tries: 0,
    }
}

/// The size of one test payload: every one here has one input and one
/// output, so all are the same size.
fn size() -> u64 {
    waiting(1, 0, 0).payload.payload.size()
}

#[test]
fn the_waiting_store_takes_up_to_its_cap_and_not_a_byte_more() {
    // Exactly two payloads fit.
    let mut set = WaitingSet::new(2 * size());
    assert!(set.keep(waiting(1, 1_000, 0)).is_empty());
    assert!(set.keep(waiting(2, 2_000, 1)).is_empty());
    assert_eq!(set.bytes(), 2 * size());
    // One byte less and the third pushes out the one paying least.
    let mut set = WaitingSet::new(3 * size() - 1);
    set.keep(waiting(1, 1_000, 0));
    set.keep(waiting(2, 2_000, 1));
    let cheapest = waiting(3, 500, 2).payload.payload.id();
    assert_eq!(set.keep(waiting(3, 500, 2)), vec![cheapest]);
    assert_eq!(set.len(), 2);
}

#[test]
fn a_full_waiting_store_forgets_the_payload_paying_least_per_byte() {
    let mut set = WaitingSet::new(2 * size());
    let low = waiting(1, 1_000, 0);
    let low_id = low.payload.payload.id();
    set.keep(low);
    set.keep(waiting(2, 3_000, 1));
    assert_eq!(set.keep(waiting(3, 2_000, 2)), vec![low_id]);
    assert!(!set.contains(&low_id));
    assert_eq!(set.largest_fee(), 3_000);
}

#[test]
fn at_the_same_fee_the_latest_seen_waiting_payload_is_forgotten() {
    let mut set = WaitingSet::new(2 * size());
    set.keep(waiting(1, 1_000, 0));
    set.keep(waiting(2, 1_000, 1));
    let latest = waiting(3, 1_000, 2);
    let latest_id = latest.payload.payload.id();
    assert_eq!(set.keep(latest), vec![latest_id]);
}

#[test]
fn keeping_a_waiting_payload_again_replaces_it_and_counts_its_bytes_once() {
    let mut set = WaitingSet::new(DEFAULT_MAX_WAITING_BYTES);
    set.keep(waiting(1, 1_000, 0));
    let mut again = waiting(1, 1_000, 0);
    again.spent = Some(Spent {
        coin: coin(1, 0),
        ticks: 600,
        at: Instant::now(),
    });
    set.keep(again);
    assert_eq!(set.len(), 1);
    assert_eq!(set.bytes(), size());
    let id = waiting(1, 1_000, 0).payload.payload.id();
    assert!(set.get_mut(&id).unwrap().spent.is_some());
    assert!(set.remove(&id).is_some());
    assert_eq!(set.bytes(), 0);
}

#[test]
fn second_looks_take_waiting_payloads_first_seen_first_then_by_fee() {
    let mut set = WaitingSet::new(DEFAULT_MAX_WAITING_BYTES);
    let later = waiting(1, 9_000, 5);
    let first_low = waiting(2, 1_000, 3);
    let first_high = waiting(3, 2_000, 3);
    let order = vec![
        first_high.payload.payload.id(),
        first_low.payload.payload.id(),
        later.payload.payload.id(),
    ];
    set.keep(later);
    set.keep(first_low);
    set.keep(first_high);
    assert_eq!(set.in_look_order(), order);
}

#[test]
fn the_unchecked_store_takes_up_to_its_cap_and_then_forgets_the_oldest() {
    let mut set = UncheckedSet::new(2 * size());
    assert!(set.keep(unchecked(1, 0)).is_empty());
    assert!(set.keep(unchecked(2, 1)).is_empty());
    assert_eq!(set.bytes(), 2 * size());
    let oldest = unchecked(1, 0).payload.id();
    assert_eq!(set.keep(unchecked(3, 2)), vec![oldest]);
    assert_eq!(set.len(), 2);
    // One byte over the cap of one payload: the second pushes out the first.
    let mut set = UncheckedSet::new(2 * size() - 1);
    set.keep(unchecked(1, 0));
    assert_eq!(set.keep(unchecked(2, 1)), vec![oldest]);
}

#[test]
fn an_unchecked_payload_is_kept_once_with_its_first_place() {
    let mut set = UncheckedSet::new(DEFAULT_MAX_UNCHECKED_BYTES);
    set.keep(unchecked(1, 0));
    set.keep(unchecked(1, 7));
    assert_eq!(set.len(), 1);
    assert_eq!(set.bytes(), size());
    let id = unchecked(1, 0).payload.id();
    assert_eq!(set.get_mut(&id).unwrap().seen, 0);
}

#[test]
fn one_that_got_no_verdict_again_goes_behind_the_others() {
    let mut set = UncheckedSet::new(DEFAULT_MAX_UNCHECKED_BYTES);
    set.keep(unchecked(1, 0));
    set.keep(unchecked(2, 1));
    let first = unchecked(1, 0).payload.id();
    let second = unchecked(2, 1).payload.id();
    assert_eq!(set.in_look_order(), vec![first, second]);
    set.get_mut(&first).unwrap().tries += 1;
    assert_eq!(set.in_look_order(), vec![second, first]);
}

#[test]
fn conflicting_unspent_skips_spent_waiting_payloads() {
    let mut set = WaitingSet::new(DEFAULT_MAX_WAITING_BYTES);
    let unspent = waiting(1, 10_000, 0);
    let unspent_id = unspent.payload.payload.id();
    let mut spent_entry = waiting(2, 10_000, 1);
    spent_entry.spent = Some(Spent {
        coin: coin(2, 0),
        ticks: 600,
        at: Instant::now(),
    });
    set.keep(unspent);
    set.keep(spent_entry);

    let rival = Payload::from_transactions(vec![
        tx(&[coin(1, 0)], &[2_000]),
        tx(&[coin(2, 0)], &[2_000]),
    ])
    .unwrap();
    assert_eq!(set.conflicting_unspent(&rival), vec![unspent_id]);
}
