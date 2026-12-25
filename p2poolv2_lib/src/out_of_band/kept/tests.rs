// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;
use crate::out_of_band::test_support::{coin, held, tx};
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

/// [`waiting`], remembered since its coin was found spent, `after` seconds
/// from now.
fn spent(seed: u8, fee: u64, seen: u64, after: u64) -> Waiting {
    Waiting {
        spent: Some(Spent {
            coin: coin(seed, 0),
            ticks: 600,
            at: Instant::now() + Duration::from_secs(after),
        }),
        ..waiting(seed, fee, seen)
    }
}

/// The size of one test payload: every one here has one input and one
/// output, so all are the same size.
fn size() -> u64 {
    waiting(1, 0, 0).payload.payload.size()
}

/// A store with room for `count` payloads that wait, and as many remembered
/// for a spent coin.
fn room_for(count: u64) -> WaitingSet {
    WaitingSet::new(count * size(), count * size())
}

fn id_of(waiting: &Waiting) -> Txid {
    waiting.payload.payload.id()
}

#[test]
fn the_waiting_store_takes_up_to_its_cap_and_not_a_byte_more() {
    // Exactly two payloads fit.
    let mut set = WaitingSet::new(2 * size(), 0);
    assert!(set.keep(waiting(1, 1_000, 0)).is_empty());
    assert!(set.keep(waiting(2, 2_000, 1)).is_empty());
    assert_eq!(set.bytes(), 2 * size());
    // One byte less and the third pushes out the one paying least.
    let mut set = WaitingSet::new(3 * size() - 1, 0);
    set.keep(waiting(1, 1_000, 0));
    set.keep(waiting(2, 2_000, 1));
    let cheapest = waiting(3, 500, 2).payload.payload.id();
    assert_eq!(set.keep(waiting(3, 500, 2)), vec![cheapest]);
    assert_eq!(set.len(), 2);
}

/// What it pays does not count: the newest may just have been mined, in a
/// block whose template is still to come.
#[test]
fn past_their_cap_the_payload_spent_first_is_forgotten() {
    let first = spent(1, 9_000, 0, 1);
    let kept = [spent(2, 2_000, 1, 2), spent(3, 1_000, 2, 3)];
    let mut exact = WaitingSet::new(0, 3 * size());
    let mut short = WaitingSet::new(0, 3 * size() - 1);
    for set in [&mut exact, &mut short] {
        assert!(set.keep(kept[0].clone()).is_empty());
        assert!(set.keep(first.clone()).is_empty());
    }
    assert!(exact.keep(kept[1].clone()).is_empty());
    assert_eq!(short.keep(kept[1].clone()), vec![id_of(&first)]);
    assert_eq!((exact.bytes(), short.bytes()), (3 * size(), 2 * size()));
}

/// A public transaction can take a coin of all that is held, and pushes
/// nothing out that waits to be mined.
#[test]
fn payloads_with_a_spent_coin_and_those_that_wait_take_no_room_from_each_other() {
    let mut set = room_for(1);
    let (waits, remembered) = (waiting(1, 1_000, 0), spent(2, 9_000, 1, 0));
    assert!(set.keep(waits.clone()).is_empty());
    assert!(set.keep(remembered.clone()).is_empty());
    assert_eq!(set.bytes(), 2 * size());
    let dearer = waiting(3, 2_000, 2);
    assert_eq!(set.keep(dearer), vec![id_of(&waits)]);
    assert_eq!(set.keep(spent(4, 1_000, 3, 1)), vec![id_of(&remembered)]);
    assert_eq!((set.len(), set.bytes()), (2, 2 * size()));
}

/// The bytes go with a payload when it loses its coin.
#[test]
fn a_payload_that_loses_its_coin_makes_room_for_one_that_waits() {
    let mut set = room_for(1);
    set.keep(waiting(1, 1_000, 0));
    assert!(set.keep(spent(1, 1_000, 0, 0)).is_empty());
    assert!(set.keep(waiting(2, 500, 1)).is_empty());
    assert_eq!(set.len(), 2);
}

#[test]
fn a_full_waiting_store_forgets_the_payload_paying_least_per_byte() {
    let mut set = room_for(2);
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
    let mut set = room_for(2);
    set.keep(waiting(1, 1_000, 0));
    set.keep(waiting(2, 1_000, 1));
    let latest = waiting(3, 1_000, 2);
    let latest_id = latest.payload.payload.id();
    assert_eq!(set.keep(latest), vec![latest_id]);
}

#[test]
fn keeping_a_waiting_payload_again_replaces_it_and_counts_its_bytes_once() {
    let mut set = room_for(2);
    set.keep(waiting(1, 1_000, 0));
    set.keep(spent(1, 1_000, 0, 0));
    assert_eq!(set.len(), 1);
    assert_eq!(set.bytes(), size());
    let id = id_of(&waiting(1, 1_000, 0));
    assert!(set.get(&id).unwrap().spent.is_some());
    set.note_look(&id, "tip");
    assert_eq!(set.get(&id).unwrap().looked_at.as_deref(), Some("tip"));
    assert!(set.remove(&id).is_some());
    assert_eq!(set.bytes(), 0);
}

#[test]
fn second_looks_take_waiting_payloads_first_seen_first_then_by_fee() {
    let mut set = room_for(3);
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
    let mut set = room_for(10);
    set.keep(spent(1, 3_000, 0, 0));
    set.keep(waiting(2, 1_000, 1));
    let fees: Vec<u64> = set.for_room().map(|held| held.fee).collect();
    assert_eq!(fees, vec![1_000]);
    assert_eq!(set.len(), 2);
}

/// One remembered for a spent coin stays: it lost another one before.
#[test]
fn only_payloads_that_wait_for_room_leave_with_a_coin_they_spend() {
    let mut set = room_for(3);
    let lost = [waiting(1, 1_000, 0), waiting(2, 1_000, 1)];
    for payload in &lost {
        set.keep(payload.clone());
    }
    set.keep(waiting(3, 1_000, 2));
    set.keep(spent(4, 1_000, 3, 0));
    let removed: Vec<Txid> = set
        .remove_spending(&HashSet::from([coin(2, 0), coin(1, 0), coin(4, 0)]))
        .iter()
        .map(|payload| payload.payload.id())
        .collect();
    assert_eq!(removed, lost.each_ref().map(id_of));
    assert_eq!((set.len(), set.bytes()), (2, 2 * size()));
}

/// A block that mines a payload takes it out, and its bytes with it.
#[test]
fn what_a_block_mined_no_longer_waits() {
    let mut waiting_payloads = room_for(10);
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
    let mut set = room_for(2);
    let unspent = waiting(1, 10_000, 0);
    let unspent_id = id_of(&unspent);
    set.keep(unspent);
    set.keep(spent(2, 10_000, 1, 0));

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
        .spending(&HashSet::from([coin(1, 0), coin(9, 0)]))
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

/// Which of them was slow is not known, so none gets in for less later.
#[test]
fn each_transaction_of_a_package_stands_for_its_whole_check() {
    let mut times = CheckTimes::new(10);
    assert_eq!(times.of(&checked(&[1, 2]), SLOW), SLOW);
    assert_eq!(times.of(&checked(&[1]), FAST), SLOW);
    assert_eq!(times.of(&checked(&[2]), FAST), SLOW);
}

#[test]
fn a_check_counts_once_for_all_transactions_that_were_in_it() {
    let mut times = CheckTimes::new(10);
    times.of(&checked(&[1, 2]), SLOW);
    assert_eq!(times.of(&checked(&[1, 2, 3]), FAST), SLOW + FAST);
}

#[test]
fn transactions_checked_apart_take_the_time_of_both_checks() {
    let mut times = CheckTimes::new(10);
    times.of(&checked(&[1]), SLOW);
    times.of(&checked(&[2]), FAST);
    assert_eq!(times.of(&checked(&[1, 2]), Duration::ZERO), SLOW + FAST);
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
