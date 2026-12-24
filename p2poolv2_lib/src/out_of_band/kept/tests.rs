// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;
use crate::out_of_band::test_support::{coin, held, p2pkh_unlock, tx, tx_with};
use bitcoin::hashes::Hash;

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
        is_for_pool: false,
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
    let best = set.for_room().map(|held| held.fee).max();
    assert_eq!(best, Some(3_000));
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

/// A payload remembered in case a reorg brings its coin back takes no room.
#[test]
fn a_payload_whose_coin_is_spent_does_not_wait_for_room() {
    let mut set = WaitingSet::new(10 * size());
    let mut spent = waiting(1, 3_000, 0);
    spent.spent = Some(Spent {
        coin: coin(1, 0),
        ticks: 0,
        at: Instant::now(),
    });
    set.keep(spent);
    set.keep(waiting(2, 1_000, 1));
    let fees: Vec<u64> = set.for_room().map(|held| held.fee).collect();
    assert_eq!(fees, vec![1_000]);
    assert_eq!(set.len(), 2);
}

/// A block that mines a payload takes it out, and its bytes with it.
#[test]
fn what_a_block_mined_no_longer_waits() {
    let mut waiting_payloads = WaitingSet::new(10 * size());
    let ids: Vec<Txid> = (1..=3)
        .map(|seed| {
            let waiting = waiting(seed, 1_000, u64::from(seed));
            let id = waiting.payload.payload.id();
            assert!(waiting_payloads.keep(waiting).is_empty());
            id
        })
        .collect();
    let unknown = Txid::from_byte_array([0xee; 32]);
    let mined: Vec<Txid> = waiting_payloads
        .remove_mined(&HashSet::from([ids[2], unknown, ids[0]]))
        .iter()
        .map(|payload| payload.payload.id())
        .collect();
    assert_eq!(mined, vec![ids[0], ids[2]]);
    assert_eq!(waiting_payloads.in_look_order(), vec![ids[1]]);
    assert_eq!(waiting_payloads.bytes(), size());
    assert!(
        waiting_payloads
            .remove_mined(&HashSet::from([unknown]))
            .is_empty()
    );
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

#[test]
fn recent_spends_indexes_every_input_and_evicts_oldest_at_the_cap() {
    let first = tx(&[coin(1, 0), coin(1, 1)], &[1_000]);
    let second = tx(&[coin(2, 0)], &[1_000]);
    let third = tx(&[coin(3, 0)], &[1_000]);
    let first_size = serialize(&first).len() as u64;
    let second_size = serialize(&second).len() as u64;
    let third_size = serialize(&third).len() as u64;

    // Exact cap holds both first and second.
    let mut cache = RecentSpends::new(first_size + second_size);
    cache.record(first.clone());
    cache.record(second.clone());
    assert_eq!(cache.len(), 2);
    assert_eq!(cache.bytes(), first_size + second_size);
    assert_eq!(cache.spending(&coin(1, 0)), Some(&first));
    assert_eq!(cache.spending(&coin(1, 1)), Some(&first));
    assert_eq!(cache.spending(&coin(2, 0)), Some(&second));

    // One byte over cap evicts the oldest transaction and all its inputs.
    let mut tight = RecentSpends::new(first_size + second_size + third_size - 1);
    tight.record(first.clone());
    tight.record(second.clone());
    tight.record(third.clone());
    assert_eq!(tight.len(), 2);
    assert!(tight.spending(&coin(1, 0)).is_none());
    assert!(tight.spending(&coin(1, 1)).is_none());
    assert_eq!(tight.spending(&coin(2, 0)), Some(&second));
    assert_eq!(tight.spending(&coin(3, 0)), Some(&third));
}

#[test]
fn recent_spends_removes_mined_transactions_and_ignores_duplicates_and_oversized() {
    let first = tx(&[coin(1, 0)], &[1_000]);
    let first_size = serialize(&first).len() as u64;
    let mut cache = RecentSpends::new(first_size);
    cache.record(first.clone());
    cache.record(first.clone());
    assert_eq!(cache.len(), 1);
    assert_eq!(cache.bytes(), first_size);

    // Larger than cap is ignored without evicting what fits.
    let bigger = tx(&[coin(2, 0), coin(2, 1)], &[1_000]);
    assert!(serialize(&bigger).len() as u64 > first_size);
    cache.record(bigger);
    assert_eq!(cache.len(), 1);
    assert_eq!(cache.spending(&coin(1, 0)), Some(&first));

    cache.remove_mined(std::slice::from_ref(&first));
    assert!(cache.is_empty());
    assert_eq!(cache.bytes(), 0);
    assert!(cache.spending(&coin(1, 0)).is_none());
}

#[test]
fn unchecked_set_spending_finds_payloads_spending_the_coins() {
    let mut set = UncheckedSet::new(DEFAULT_MAX_UNCHECKED_BYTES);
    let first = unchecked(1, 0);
    let second = unchecked(2, 1);
    let first_id = first.payload.id();
    set.keep(first);
    set.keep(second);

    let matches: Vec<Txid> = set
        .spending(&[coin(1, 0), coin(9, 0)])
        .map(|entry| entry.payload.id())
        .collect();
    assert_eq!(matches, vec![first_id]);
}

/// A payload of one transaction for each `seed`.
fn checked(seeds: &[u8]) -> Payload {
    let transactions = seeds
        .iter()
        .map(|&seed| tx(&[coin(seed, 0)], &[1_000]))
        .collect();
    Payload::from_transactions(transactions).unwrap()
}

const FAST: Duration = Duration::from_millis(1);
const SLOW: Duration = Duration::from_millis(800);

/// The node has the signatures by then.
#[test]
fn a_second_faster_check_leaves_the_first_time() {
    let mut times = CheckTimes::new(10);
    assert_eq!(times.of(&checked(&[1]), SLOW), SLOW);
    assert_eq!(times.of(&checked(&[1]), FAST), SLOW);
}

/// The node was busy with something else.
#[test]
fn a_second_slower_check_leaves_the_first_time() {
    let mut times = CheckTimes::new(10);
    assert_eq!(times.of(&checked(&[1]), FAST), FAST);
    assert_eq!(times.of(&checked(&[1]), SLOW), FAST);
}

#[test]
fn a_package_takes_what_its_known_transaction_took_and_what_the_new_one_takes() {
    let mut times = CheckTimes::new(10);
    times.of(&checked(&[1]), SLOW);
    assert_eq!(times.of(&checked(&[1, 2]), FAST), SLOW + FAST);
    assert_eq!(times.of(&checked(&[2]), SLOW), FAST);
}

/// By their size, which is the same here, and to the last nanosecond.
#[test]
fn the_transactions_of_a_package_share_its_check_time() {
    let mut times = CheckTimes::new(10);
    let measured = Duration::from_nanos(1_000);
    assert_eq!(times.of(&checked(&[1, 2, 3]), measured), measured);
    let shares = [1, 2, 3].map(|seed| times.of(&checked(&[seed]), SLOW).as_nanos());
    assert_eq!(shares, [333, 333, 334]);
}

#[test]
fn a_larger_transaction_takes_the_larger_share() {
    let mut times = CheckTimes::new(10);
    let small = tx(&[coin(1, 0)], &[1_000]);
    let large = tx_with(&[coin(2, 0)], &p2pkh_unlock(0x41), &[1_000], 10_000);
    let payload = Payload::from_transactions(vec![small, large.clone()]).unwrap();
    times.of(&payload, SLOW);
    let large = Payload::from_transactions(vec![large]).unwrap();
    let share = times.of(&large, FAST).as_secs_f64() / SLOW.as_secs_f64();
    let expected = large.size() as f64 / payload.size() as f64;
    assert!((share - expected).abs() < 0.000_001, "{share}");
}

#[test]
fn the_oldest_check_time_is_forgotten_past_the_cap() {
    let mut times = CheckTimes::new(2);
    times.of(&checked(&[1]), SLOW);
    times.of(&checked(&[2]), SLOW);
    assert_eq!(times.of(&checked(&[1]), FAST), SLOW);
    times.of(&checked(&[3]), SLOW);
    assert_eq!(times.of(&checked(&[2]), FAST), SLOW);
    assert_eq!(times.of(&checked(&[1]), FAST), FAST);
}
