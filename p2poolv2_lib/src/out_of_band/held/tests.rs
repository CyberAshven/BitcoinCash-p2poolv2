// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;
use crate::out_of_band::test_support::{coin, held, tx};

#[test]
fn the_first_seen_spend_of_a_coin_holds_whatever_the_later_one_pays() {
    let mut set = HeldSet::new(DEFAULT_MAX_HELD_BYTES);
    let first = held(vec![tx(&[coin(1, 0)], &[1_000])], 10_000, Route::Note, 0);
    let first_id = first.payload.id();
    set.hold(first).unwrap();
    let rival = held(vec![tx(&[coin(1, 0)], &[500])], 1_000_000, Route::Note, 1);
    assert_eq!(
        set.hold(rival),
        Err(HoldError::Conflict {
            coin: coin(1, 0),
            held: first_id
        })
    );
    assert_eq!(set.len(), 1);
    assert_eq!(set.spending(&coin(1, 0)).unwrap().fee, 10_000);
}

#[test]
fn a_held_transaction_is_not_held_twice() {
    let mut set = HeldSet::new(DEFAULT_MAX_HELD_BYTES);
    let transaction = tx(&[coin(1, 0)], &[1_000]);
    set.hold(held(vec![transaction.clone()], 10_000, Route::Note, 0))
        .unwrap();
    assert_eq!(
        set.hold(held(vec![transaction.clone()], 10_000, Route::Envelope, 1)),
        Err(HoldError::AlreadyHeld(transaction.compute_txid()))
    );
}

#[test]
fn templates_take_the_highest_fee_per_byte_first_then_notes_then_first_seen() {
    let mut set = HeldSet::new(DEFAULT_MAX_HELD_BYTES);
    let size = held(vec![tx(&[coin(1, 0)], &[1_000])], 0, Route::Note, 0)
        .payload
        .size();
    let cheap = held(vec![tx(&[coin(1, 0)], &[1_000])], size, Route::Note, 0);
    let envelope = held(
        vec![tx(&[coin(2, 0)], &[1_000])],
        5 * size,
        Route::Envelope,
        1,
    );
    let note = held(vec![tx(&[coin(3, 0)], &[1_000])], 5 * size, Route::Note, 2);
    let later_note = held(vec![tx(&[coin(4, 0)], &[1_000])], 5 * size, Route::Local, 3);
    let rich = held(
        vec![tx(&[coin(5, 0)], &[1_000])],
        9 * size,
        Route::Envelope,
        4,
    );
    let expected: Vec<Txid> = [&rich, &note, &later_note, &envelope, &cheap]
        .iter()
        .map(|held| held.payload.id())
        .collect();
    for payload in [cheap, envelope, note, later_note, rich] {
        set.hold(payload).unwrap();
    }
    let order: Vec<Txid> = set
        .by_priority()
        .iter()
        .map(|held| held.payload.id())
        .collect();
    assert_eq!(order, expected);
}

#[test]
fn a_full_store_pushes_out_only_payloads_paying_less_per_byte() {
    let one = held(vec![tx(&[coin(1, 0)], &[1_000])], 1_000, Route::Note, 0);
    let size = one.payload.size();
    let mut set = HeldSet::new(2 * size);
    set.hold(one.clone()).unwrap();
    set.hold(held(
        vec![tx(&[coin(2, 0)], &[1_000])],
        2_000,
        Route::Note,
        1,
    ))
    .unwrap();
    assert_eq!(set.bytes(), 2 * size);

    // As much per byte as the cheapest held: not taken.
    assert_eq!(
        set.hold(held(
            vec![tx(&[coin(3, 0)], &[1_000])],
            1_000,
            Route::Note,
            2
        )),
        Err(HoldError::Full)
    );
    // One satoshi more: the cheapest goes.
    let pushed = set
        .hold(held(
            vec![tx(&[coin(3, 0)], &[1_000])],
            1_001,
            Route::Note,
            3,
        ))
        .unwrap();
    assert_eq!(pushed, vec![one.clone()]);
    assert_eq!(set.len(), 2);
    assert_eq!(set.bytes(), 2 * size);
    assert!(set.spending(&coin(1, 0)).is_none());
}

#[test]
fn a_payload_larger_than_the_store_is_not_taken() {
    let payload = held(vec![tx(&[coin(1, 0)], &[1_000])], 1_000, Route::Note, 0);
    let size = payload.payload.size();
    let mut set = HeldSet::new(size - 1);
    assert_eq!(
        set.hold(payload.clone()),
        Err(HoldError::LargerThanStore {
            size,
            cap: size - 1
        })
    );
    let mut set = HeldSet::new(size);
    assert_eq!(set.hold(payload), Ok(Vec::new()));
}

#[test]
fn a_public_spend_removes_the_payload_and_frees_its_coins() {
    let mut set = HeldSet::new(DEFAULT_MAX_HELD_BYTES);
    let parent = tx(&[coin(1, 0)], &[9_000]);
    let child = tx(&[OutPoint::new(parent.compute_txid(), 0)], &[6_000]);
    let package = held(vec![parent.clone(), child.clone()], 4_000, Route::Note, 0);
    let id = package.payload.id();
    set.hold(package).unwrap();
    set.hold(held(
        vec![tx(&[coin(2, 0)], &[1_000])],
        1_000,
        Route::Note,
        1,
    ))
    .unwrap();
    assert_eq!(set.holding(&child.compute_txid()).unwrap().payload.id(), id);

    let removed = set.remove_spending(&[coin(1, 0), coin(9, 9)]);
    assert_eq!(removed.len(), 1);
    assert_eq!(removed[0].payload.id(), id);
    assert!(set.holding(&parent.compute_txid()).is_none());
    assert!(set.spending(&coin(1, 0)).is_none());
    assert_eq!(set.len(), 1);
    // The coin is free again for a new payload.
    set.hold(held(
        vec![tx(&[coin(1, 0)], &[1_000])],
        1_000,
        Route::Note,
        2,
    ))
    .unwrap();
}

/// A store that holds a parent and its child, with their txids.
fn holding_a_package() -> (HeldSet, Txid, Txid) {
    let mut set = HeldSet::new(DEFAULT_MAX_HELD_BYTES);
    let parent = tx(&[coin(1, 0)], &[9_000]);
    let child = tx(&[OutPoint::new(parent.compute_txid(), 0)], &[6_000]);
    let txids = (parent.compute_txid(), child.compute_txid());
    set.hold(held(vec![parent, child], 4_000, Route::Note, 0))
        .unwrap();
    (set, txids.0, txids.1)
}

#[test]
fn a_package_is_mined_with_its_last_transaction() {
    let (mut set, _parent, child) = holding_a_package();
    assert_eq!(set.remove_mined(&HashSet::from([child])).len(), 1);
    assert!(set.is_empty());
    assert_eq!(set.bytes(), 0);
}

#[test]
fn a_package_is_not_mined_with_its_parent_alone() {
    let (mut set, parent, _child) = holding_a_package();
    assert!(set.remove_mined(&HashSet::from([parent])).is_empty());
    assert_eq!(set.len(), 1);
}

#[test]
fn seen_numbers_go_up() {
    let mut set = HeldSet::new(1);
    assert_eq!(set.next_seen(), 0);
    assert_eq!(set.next_seen(), 1);
}

#[test]
fn conflicting_returns_every_distinct_held_payload_sharing_a_coin_or_tx() {
    let mut set = HeldSet::new(DEFAULT_MAX_HELD_BYTES);
    let first = held(vec![tx(&[coin(1, 0)], &[1_000])], 10_000, Route::Note, 0);
    let second = held(vec![tx(&[coin(2, 0)], &[1_000])], 10_000, Route::Note, 1);
    let first_id = first.payload.id();
    let second_id = second.payload.id();
    set.hold(first.clone()).unwrap();
    set.hold(second).unwrap();

    // Rival spends both coins twice over: each held payload appears once.
    let rival = Payload::from_transactions(vec![
        tx(&[coin(1, 0)], &[2_000]),
        tx(&[coin(2, 0)], &[2_000]),
    ])
    .unwrap();
    let mut expected = vec![first_id, second_id];
    expected.sort();
    assert_eq!(set.conflicting(&rival), expected);
    // A payload does not conflict with itself.
    assert!(set.conflicting(&first.payload).is_empty());
    // A package containing the held transaction conflicts with it by txid.
    let child = tx(&[OutPoint::new(first_id, 0)], &[500]);
    let package =
        Payload::from_transactions(vec![first.payload.transactions()[0].clone(), child]).unwrap();
    assert_eq!(set.conflicting(&package), vec![first_id]);
}

#[test]
fn a_payload_remembers_the_most_sig_checks_it_did_not_fit_into() {
    let payload = held(vec![tx(&[coin(1, 0)], &[1_000])], 1_000, Route::Note, 0);
    let id = payload.payload.id();
    let mut set = HeldSet::new(DEFAULT_MAX_HELD_BYTES);
    set.hold(payload).unwrap();
    assert_eq!(set.get(&id).unwrap().sig_checks_over, 0);
    set.did_not_fit(&id, 5);
    set.did_not_fit(&id, 3);
    assert_eq!(set.get(&id).unwrap().sig_checks_over, 5);
}
