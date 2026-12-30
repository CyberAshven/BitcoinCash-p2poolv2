// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What a visitor of this node's public page who mines may have announced,
//! for a signature of the key that owns the shares.

use super::super::relay::MAX_VISITORS;
use super::relay::{PRICE, paying, relayer};
use super::visitor::{Answer, TOOK, announced, paid_check, told_visitor};
use super::*;
use crate::out_of_band::voucher::tests::voucher;

/// The last height the page offers a line to sign for.
const EXPIRY: u32 = NEXT - 1 + OWN_NOTE_BLOCKS;

impl Pool {
    /// A visitor hands in `payload` with a signature of the key `signer`, for
    /// a line that ends at `expiry`.
    fn vouched_until(
        &mut self,
        payload: &Payload,
        signer: u8,
        expiry: u32,
    ) -> (Vec<Action>, Answer) {
        let signed = voucher(
            signer,
            self.book.settings.network,
            self.book.settings.genesis,
            &payload.id(),
            expiry,
        );
        self.submit(payload, Announce::Visitor(Some(signed)))
    }

    fn vouched(&mut self, payload: &Payload, signer: u8) -> (Vec<Action>, Answer) {
        self.vouched_until(payload, signer, EXPIRY)
    }
}

/// The check of a `payload` that a miner vouches for up to `expiry`.
fn check_until(payload: &Payload, expiry: u32) -> Action {
    let claim = Claim {
        fee: 0,
        expiry,
        ..claim(payload, 0)
    };
    check_for_pool(payload, Route::Note, Some(claim))
}

fn vouched_check(payload: &Payload) -> Action {
    check_until(payload, EXPIRY)
}

/// Why nobody looks at it, as the visitor was told.
fn unpaid(answer: &mut Answer) -> String {
    match told_visitor(answer) {
        Some(Err(Refused::Unpaid(reason))) => reason,
        other => panic!("{other:?}"),
    }
}

/// The pool sees this node's note, which says nothing of the miner.
#[test]
fn a_miner_has_a_payload_announced_for_a_signature() {
    let (mut pool, peers) = relayer(100, 2);
    let payload = payload(1);
    let (actions, mut answer) = pool.vouched(&payload, 1);
    assert_eq!(actions, vec![vouched_check(&payload)]);
    assert_eq!(told_visitor(&mut answer), None);

    let actions = pool.accept(&payload, 5_000);
    let notes = pool.book.shelf.notes(10);
    assert_eq!(notes, vec![own_note(&payload, 5_000)]);
    let message = OutOfBandMessage::Notes(notes);
    assert_eq!(told(actions, &message), sorted(&peers));
    assert_eq!(told_visitor(&mut answer), announced(&payload, 5_000));
    assert_eq!((pool.left(1), pool.left(9)), (200, 200));
}

/// The note this node signs for a payload of its own.
fn own_note(payload: &Payload, fee: u64) -> SignedClaim {
    let mut own = Pool::new();
    let (_, _answer) = own.submit(payload, Announce::Fast);
    own.accept(payload, fee);
    own.book.shelf.notes(1)[0].clone()
}

#[test]
fn the_announcement_ends_where_the_signature_does() {
    let (mut pool, _) = relayer(100, 0);
    let payload = payload(1);
    let (_, _answer) = pool.vouched_until(&payload, 1, NEXT + 20);
    pool.accept(&payload, 5_000);
    assert_eq!(pool.book.shelf.notes(1)[0].claim.expiry, NEXT + 20);
    pool.on_block(NEXT + 20, Vec::new());
    assert_eq!(pool.book.shelf.len(), 1);
    pool.on_block(NEXT + 21, Vec::new());
    assert!(pool.book.shelf.is_empty());
    assert!(pool.book.entries.is_empty());
}

/// One signed again for the last ten blocks would show that someone asked for
/// it.
#[test]
fn an_announcement_for_a_signature_is_not_signed_again() {
    let (mut pool, _) = relayer(100, 0);
    let payload = payload(1);
    let (_, _answer) = pool.vouched_until(&payload, 1, NEXT + 999);
    pool.accept(&payload, 5_000);
    pool.on_block(EXPIRY, Vec::new());
    assert_eq!(pool.book.shelf.len(), 1);
    pool.on_block(EXPIRY + 1, Vec::new());
    assert!(pool.book.shelf.is_empty());
    assert!(pool.book.entries.is_empty());
}

#[test]
fn a_key_without_work_vouches_for_nothing() {
    let (mut pool, _) = relayer(100, 0);
    let (actions, mut answer) = pool.vouched(&payload(1), 10);
    assert_eq!(actions, Vec::new());
    assert!(pool.book.entries.is_empty());
    let reason = unpaid(&mut answer);
    // Its address as the wallet shows it, and as the miner sets it.
    assert!(reason.starts_with("signed by bchreg:q"), "{reason}");
    assert!(reason.contains("rp2pool:q"), "{reason}");
    assert!(reason.contains("no share in the last week"), "{reason}");
}

/// The signature then gives a key that is nobody's.
#[test]
fn a_signature_for_another_payload_vouches_for_nothing() {
    let (mut pool, _) = relayer(100, 0);
    let network = settings().network;
    let signed = voucher(1, network, settings().genesis, &payload(2).id(), EXPIRY);
    let (actions, mut answer) = pool.submit(&payload(1), Announce::Visitor(Some(signed)));
    assert_eq!(actions, Vec::new());
    let reason = unpaid(&mut answer);
    assert!(reason.contains("no share in the last week"), "{reason}");
}

#[test]
fn a_node_that_announces_for_no_miner_takes_no_signature() {
    let (mut pool, _) = relayer(100, 0);
    pool.book.settings.offer.swaps = false;
    let (actions, mut answer) = pool.vouched(&payload(1), 1);
    assert_eq!(actions, Vec::new());
    let reason = unpaid(&mut answer);
    assert_eq!(reason, "this node announces nothing for other miners");
}

#[test]
fn a_node_without_a_share_key_takes_no_signature() {
    let (mut pool, _) = relayer(100, 0);
    pool.book.key = None;
    let (actions, mut answer) = pool.vouched(&payload(1), 1);
    assert_eq!(actions, Vec::new());
    let told = told_visitor(&mut answer);
    assert!(
        matches!(told, Some(Err(Refused::NotRelayed(_)))),
        "{told:?}"
    );
}

#[test]
fn a_signature_may_end_with_the_next_block() {
    let (mut pool, _) = relayer(100, 0);
    let payload = payload(1);
    let (actions, _answer) = pool.vouched_until(&payload, 1, NEXT);
    assert_eq!(actions, vec![check_until(&payload, NEXT)]);
}

#[test]
fn a_signature_that_ended_with_the_last_block_is_late() {
    let (mut pool, _) = relayer(100, 0);
    let (actions, mut answer) = pool.vouched_until(&payload(1), 1, NEXT - 1);
    assert_eq!(actions, Vec::new());
    assert_eq!(unpaid(&mut answer), "it was signed for until block 999");
}

#[test]
fn a_signature_may_end_a_thousand_blocks_from_the_tip() {
    let (mut pool, _) = relayer(100, 0);
    let payload = payload(1);
    let (actions, _answer) = pool.vouched_until(&payload, 1, NEXT + 999);
    assert_eq!(actions, vec![check_until(&payload, NEXT + 999)]);
}

#[test]
fn a_signature_that_ends_later_is_not_taken() {
    let (mut pool, _) = relayer(100, 0);
    let (actions, mut answer) = pool.vouched_until(&payload(1), 1, NEXT + 1_000);
    assert_eq!(actions, Vec::new());
    assert_eq!(unpaid(&mut answer), "it was signed for until block 2000");
}

#[test]
fn a_look_for_nothing_costs_the_miner_one() {
    let (mut pool, _) = relayer(100, 0);
    let payload = payload(1);
    let (_, mut answer) = pool.vouched(&payload, 1);
    assert_eq!(pool.refuse(&payload, under_bar()), Vec::new());
    assert_eq!(told_visitor(&mut answer), Some(Err(under_bar())));
    assert_eq!((pool.left(1), pool.left(9)), (199, 200));
    assert_eq!(pool.relaying().lost, 0);
}

/// Without a node the miner could not know, and claimed nothing.
#[test]
fn a_payload_that_can_never_be_mined_costs_the_miner_one() {
    let (mut pool, _) = relayer(100, 0);
    let payload = payload(1);
    let (_, mut answer) = pool.vouched(&payload, 1);
    let invalid = Refused::Invalid("mandatory-script-verify-flag-failed".to_string());
    pool.refuse(&payload, invalid.clone());
    assert_eq!(told_visitor(&mut answer), Some(Err(invalid)));
    assert_eq!(pool.left(1), 199);
}

/// Whoever saw it on its way could use up the miner's allowance with it.
#[test]
fn a_signature_buys_one_look() {
    let (mut pool, _) = relayer(100, 0);
    let payload = payload(1);
    let (_, _first) = pool.vouched(&payload, 1);
    pool.refuse(&payload, lost_race());
    pool.on_block(NEXT + 1, Vec::new());
    let (actions, mut second) = pool.vouched(&payload, 1);
    assert_eq!(actions, Vec::new());
    let reason = unpaid(&mut second);
    assert!(reason.contains("one buys one look"), "{reason}");
    assert_eq!(pool.left(1), 199);
}

/// What it lacked may be there then: a coin it spends may have confirmed.
#[test]
fn after_the_next_block_the_miner_may_sign_again() {
    let (mut pool, _) = relayer(100, 0);
    let payload = payload(1);
    let (_, _first) = pool.vouched(&payload, 1);
    pool.refuse(&payload, lost_race());
    pool.on_block(NEXT + 1, Vec::new());
    let (actions, _second) = pool.vouched_until(&payload, 1, EXPIRY + 1);
    assert_eq!(actions, vec![check_until(&payload, EXPIRY + 1)]);
}

#[test]
fn a_miners_look_for_nothing_keeps_no_note_out() {
    let (mut pool, peers) = relayer(100, 1);
    let payload = payload(1);
    let (_, _answer) = pool.vouched(&payload, 1);
    pool.refuse(&payload, lost_race());
    assert_eq!(
        pool.note(peers[0], &note(&payload, 1, 5_000)),
        vec![ask(peers[0], &payload, 0)]
    );
}

#[test]
fn a_miner_does_not_wait_for_the_visitors_who_pay() {
    let (mut pool, _) = relayer(100, 0);
    let theirs = paying(1, PRICE);
    let (_, _theirs) = pool.visit(&theirs);
    pool.now += TOOK;
    pool.refuse(&theirs, under_bar());
    // They rest now.
    let (actions, _next) = pool.visit(&paying(2, PRICE));
    assert_eq!(actions, Vec::new());
    let payload = payload(3);
    let (actions, _answer) = pool.vouched(&payload, 1);
    assert_eq!(actions, vec![vouched_check(&payload)]);
}

#[test]
fn a_miner_who_waits_for_an_answer_goes_before_the_notes() {
    let (mut pool, peers) = relayer(100, 2);
    let first = payload(1);
    pool.note(peers[0], &note(&first, 1, 5_000));
    pool.serve(peers[0], &first, 0);
    let noted = payload(2);
    pool.note(peers[1], &note(&noted, 2, 9_000));
    assert_eq!(pool.serve(peers[1], &noted, 0), Vec::new());
    let payload = payload(3);
    let (actions, _answer) = pool.vouched(&payload, 3);
    assert_eq!(actions, Vec::new());
    assert_eq!(
        pool.refuse(&first, under_bar()),
        vec![vouched_check(&payload)]
    );
}

/// Four miners' payloads, one of them being checked.
fn full_of_miners() -> (Pool, Vec<PeerId>, Vec<Answer>) {
    let (mut pool, peers) = relayer(100, 1);
    let payloads = [1, 2, 3, 4].map(payload);
    assert_eq!(payloads.len(), MAX_VISITORS);
    let answers = payloads
        .each_ref()
        .map(|payload| pool.vouched(payload, 1).1);
    (pool, peers, Vec::from(answers))
}

#[test]
fn four_miners_wait_at_one_time() {
    let (mut pool, _, mut answers) = full_of_miners();
    assert_eq!(answers.iter_mut().filter_map(told_visitor).count(), 0);
    let (actions, mut answer) = pool.vouched(&payload(5), 2);
    assert_eq!(actions, Vec::new());
    let full = Refused::no_verdict("others wait before it");
    assert_eq!(told_visitor(&mut answer), Some(Err(full)));
}

#[test]
fn miners_who_wait_take_no_place_of_those_who_pay() {
    let (mut pool, _, _answers) = full_of_miners();
    let (_, mut answer) = pool.visit(&paying(5, PRICE));
    assert_eq!(told_visitor(&mut answer), None);
    assert_eq!(pool.book.entries.len(), 5);
}

#[test]
fn miners_who_wait_keep_no_note_from_being_fetched() {
    let (mut pool, peers, _answers) = full_of_miners();
    let payload = payload(5);
    assert_eq!(
        pool.note(peers[0], &note(&payload, 2, 5_000)),
        vec![ask(peers[0], &payload, 0)]
    );
}

#[test]
fn a_miner_has_no_more_under_way_than_the_key_may_lose() {
    let (mut pool, _) = relayer(100, 0);
    pool.book.work = ShareWork::of(vec![(hash_of(1), 1), (hash_of(9), 100)]);
    let (_, _first) = pool.vouched(&payload(1), 1);
    let (_, mut second) = pool.vouched(&payload(2), 1);
    assert_eq!(told_visitor(&mut second), None);
    let (_, mut third) = pool.vouched(&payload(3), 1);
    let full = Refused::no_verdict("its key has as many under way as it may lose");
    assert_eq!(told_visitor(&mut third), Some(Err(full)));
}

#[test]
fn miners_share_what_the_key_may_lose_for_others() {
    // Two a week: one for others.
    let (mut pool, _) = relayer(1, 0);
    let (_, mut first) = pool.vouched(&payload(1), 1);
    assert_eq!(told_visitor(&mut first), None);
    let (_, mut second) = pool.vouched(&payload(2), 2);
    let told = told_visitor(&mut second);
    assert!(
        matches!(told, Some(Err(Refused::NotRelayed(_)))),
        "{told:?}"
    );
}

/// The answer is the one of a node that is full, so that it does not tell
/// where the payload came from.
#[test]
fn what_another_miner_announces_for_this_node_it_announces_for_no_visitor() {
    let (mut pool, _) = relayer(100, 0);
    let payload = payload(1);
    let (_, _private) = pool.submit(&payload, Announce::Private);
    let (actions, mut answer) = pool.vouched(&payload, 1);
    assert_eq!(actions, Vec::new());
    let full = "this node announces as much for others as its relayer key may";
    assert_eq!(
        told_visitor(&mut answer),
        Some(Err(Refused::NotRelayed(full.to_string())))
    );
}

/// The pool lost it by this node's note, which the miner had asked for.
#[test]
fn a_race_lost_later_costs_both_keys_one() {
    let (mut pool, _) = relayer(100, 0);
    let payload = payload(1);
    let (_, _answer) = pool.vouched(&payload, 1);
    pool.accept(&payload, 5_000);
    pool.settle(&payload, Fate::LostRace);
    assert_eq!((pool.left(1), pool.left(9)), (199, 199));
    assert_eq!(pool.relaying().lost, 1);
}

#[test]
fn a_miners_payload_that_is_mined_costs_nothing() {
    let (mut pool, _) = relayer(100, 0);
    let payload = payload(1);
    let (_, _answer) = pool.vouched(&payload, 1);
    pool.accept(&payload, 5_000);
    pool.settle(&payload, MINED);
    assert_eq!((pool.left(1), pool.left(9)), (200, 200));
    assert_eq!(pool.relaying().paid_mined, 0);
}

#[test]
fn a_payment_counts_when_the_signature_does_not() {
    let (mut pool, _) = relayer(100, 0);
    let payload = paying(1, PRICE);
    let (actions, _answer) = pool.vouched(&payload, 10);
    assert_eq!(actions, vec![paid_check(&payload)]);
}

/// The envelope asks for more than a note.
#[test]
fn a_signature_counts_when_the_envelope_does_not() {
    let (mut pool, _) = relayer(100, 0);
    let payload = payload(1);
    pool.with_envelope(commit(&payload, 5_000, 1));
    let (actions, mut answer) = pool.vouched(&payload, 1);
    assert_eq!(
        actions,
        vec![check_for_pool(&payload, Route::Envelope, None)]
    );
    assert_eq!(
        pool.refuse(&payload, under_bar()),
        vec![vouched_check(&payload)]
    );
    pool.accept(&payload, 5_000);
    assert_eq!(told_visitor(&mut answer), announced(&payload, 5_000));
}

#[test]
fn a_miner_who_comes_again_waits_for_the_same_check() {
    let (mut pool, _) = relayer(100, 0);
    let payload = payload(1);
    let (_, mut first) = pool.vouched(&payload, 1);
    let (actions, mut second) = pool.vouched(&payload, 1);
    assert_eq!(actions, Vec::new());
    pool.accept(&payload, 5_000);
    assert_eq!(told_visitor(&mut first), announced(&payload, 5_000));
    assert_eq!(told_visitor(&mut second), announced(&payload, 5_000));
}

#[test]
fn a_miner_is_not_served_before_the_first_template() {
    let (mut pool, _) = relayer(100, 0);
    pool.book.on_tip(None, pool.now);
    let (actions, mut answer) = pool.vouched(&payload(1), 1);
    assert_eq!(actions, Vec::new());
    let early = Refused::no_verdict("there is no template yet");
    assert_eq!(told_visitor(&mut answer), Some(Err(early)));
}

/// Until then this node knows of no key that has work.
#[test]
fn a_miner_waits_until_the_week_is_counted() {
    let (mut pool, _) = relayer(100, 0);
    pool.book.work = uncounted();
    let (actions, mut answer) = pool.vouched(&payload(1), 1);
    assert_eq!(actions, Vec::new());
    let early = Refused::no_verdict(NOT_COUNTED);
    assert_eq!(told_visitor(&mut answer), Some(Err(early)));
}
