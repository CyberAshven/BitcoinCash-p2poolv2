// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What a visitor of this node's public page may have announced.

use super::super::relay::{MAX_VISITORS, PAID_REST};
use super::relay::{PRICE, paying, relayer};
use super::*;

/// How long a check in these tests takes.
pub(super) const TOOK: Duration = Duration::from_millis(500);

/// Where the answer to a visitor comes.
pub(super) type Answer = oneshot::Receiver<Result<Submitted, Refused>>;

impl Pool {
    pub(super) fn visit(&mut self, payload: &Payload) -> (Vec<Action>, Answer) {
        self.submit(payload, Announce::Visitor(None))
    }

    /// The newest block holds `commit`.
    pub(super) fn with_envelope(&mut self, commit: Commit) {
        self.book.on_tip(tip(NEXT, vec![commit]), self.now);
        self.actions();
    }
}

/// The check of a `payload` that pays this node. A visitor says nothing of
/// its fee.
pub(super) fn paid_check(payload: &Payload) -> Action {
    let claim = Claim {
        fee: 0,
        expiry: NEXT - 1 + OWN_NOTE_BLOCKS,
        ..claim(payload, 0)
    };
    check_for_pool(payload, Route::Note, Some(claim))
}

/// What the visitor was told, if anything yet.
pub(super) fn told_visitor(answer: &mut Answer) -> Option<Result<Submitted, Refused>> {
    answer.try_recv().ok()
}

/// The node cannot say yet, and keeps the payload.
fn without_a_verdict() -> Refused {
    Refused::NoVerdict {
        reason: String::new(),
        kept: true,
    }
}

pub(super) fn announced(payload: &Payload, fee: u64) -> Option<Result<Submitted, Refused>> {
    Some(Ok(Submitted {
        accepted: accepted(payload, fee),
        not_announced: None,
    }))
}

#[test]
fn a_visitors_payload_that_pays_is_announced_with_this_nodes_key() {
    let (mut pool, peers) = relayer(100, 2);
    let payload = paying(1, PRICE);
    let (actions, mut answer) = pool.visit(&payload);
    assert_eq!(actions, vec![paid_check(&payload)]);
    assert_eq!(told_visitor(&mut answer), None);

    let actions = pool.accept(&payload, 5_000);
    let notes = pool.book.shelf.notes(10);
    assert_eq!(notes[0].key_hash(), hash_of(9));
    assert_eq!(notes[0].claim.expiry, NEXT - 1 + OWN_NOTE_BLOCKS);
    let message = OutOfBandMessage::Notes(notes);
    assert_eq!(told(actions, &message), sorted(&peers));
    assert_eq!(told_visitor(&mut answer), announced(&payload, 5_000));
}

#[test]
fn a_visitors_payment_counts_once_it_is_mined() {
    let (mut pool, _) = relayer(100, 0);
    let payload = paying(1, PRICE + 5);
    let (_, _answer) = pool.visit(&payload);
    pool.accept(&payload, 5_000);
    assert_eq!(pool.relaying().income_sats, 0);
    pool.settle(&payload, MINED);
    assert_eq!(pool.relaying().paid_mined, 1);
    assert_eq!(pool.relaying().income_sats, PRICE + 5);
}

#[test]
fn a_visitors_payload_a_satoshi_short_is_not_checked() {
    let (mut pool, _) = relayer(100, 0);
    let (actions, mut answer) = pool.visit(&paying(1, PRICE - 1));
    assert_eq!(actions, Vec::new());
    assert!(pool.book.entries.is_empty());
    let Some(Err(Refused::Unpaid(reason))) = told_visitor(&mut answer) else {
        panic!("it was not refused for its payment");
    };
    assert!(reason.contains("19999 of 20000 sat"), "{reason}");
}

#[test]
fn a_node_that_asks_no_price_wants_an_envelope() {
    let (mut pool, _) = relayer(100, 0);
    pool.book.settings.offer.price = None;
    let (actions, mut answer) = pool.visit(&paying(1, PRICE));
    assert_eq!(actions, Vec::new());
    let unpaid =
        Refused::Unpaid("no envelope in the newest block names it and burns enough".to_string());
    assert_eq!(told_visitor(&mut answer), Some(Err(unpaid)));
}

#[test]
fn an_envelope_lets_a_visitors_payload_in() {
    let (mut pool, peers) = relayer(100, 2);
    let payload = payload(1);
    pool.with_envelope(commit(&payload, 5_000, 1));
    let (actions, mut answer) = pool.visit(&payload);
    assert_eq!(
        actions,
        vec![check_for_pool(&payload, Route::Envelope, None)]
    );
    let actions = pool.accept(&payload, 5_000);
    let message = OutOfBandMessage::Inventory(vec![payload.id()]);
    assert_eq!(told(actions, &message), sorted(&peers));
    assert_eq!(told_visitor(&mut answer), announced(&payload, 5_000));
}

#[test]
fn an_envelope_that_names_another_size_lets_nothing_in() {
    let (mut pool, _) = relayer(100, 0);
    let payload = payload(1);
    let mut commit = commit(&payload, 5_000, 1);
    commit.note.size += 1;
    pool.with_envelope(commit);
    let (actions, mut answer) = pool.visit(&payload);
    assert_eq!(actions, Vec::new());
    let told = told_visitor(&mut answer);
    assert!(matches!(told, Some(Err(Refused::Unpaid(_)))), "{told:?}");
}

#[test]
fn an_envelope_buys_a_visitor_one_look() {
    let (mut pool, _) = relayer(100, 0);
    let payload = payload(1);
    pool.with_envelope(commit(&payload, 5_000, 1));
    let (_, mut first) = pool.visit(&payload);
    pool.refuse(&payload, under_bar());
    assert_eq!(told_visitor(&mut first), Some(Err(under_bar())));
    let (actions, mut second) = pool.visit(&payload);
    assert_eq!(actions, Vec::new());
    let told = told_visitor(&mut second);
    assert!(matches!(told, Some(Err(Refused::Envelope(_)))), "{told:?}");
}

/// The pool has it, so nothing more has to be paid for it.
#[test]
fn a_visitor_who_comes_again_after_the_envelopes_block_pays_nothing_more() {
    let (mut pool, _) = relayer(100, 0);
    let payload = payload(1);
    pool.with_envelope(commit(&payload, 5_000, 1));
    let (_, _first) = pool.visit(&payload);
    pool.accept(&payload, 5_000);
    pool.on_block(NEXT + 1, Vec::new());
    let (actions, mut second) = pool.visit(&payload);
    assert_eq!(actions, Vec::new());
    assert_eq!(told_visitor(&mut second), announced(&payload, 5_000));
}

/// The coin's other transaction may be on its way in private.
#[test]
fn a_visitor_reads_no_id_of_the_transaction_that_spends_the_same_coin() {
    let (mut pool, _) = relayer(100, 0);
    let payload = paying(1, PRICE);
    let (_, _first) = pool.visit(&payload);
    pool.refuse(
        &payload,
        Refused::Held("spent by 77, seen first".to_string()),
    );
    pool.book.settings.offer.price = None;
    let (_, mut second) = pool.visit(&payload);
    let Some(Err(Refused::Unpaid(reason))) = told_visitor(&mut second) else {
        panic!("something answered for it");
    };
    assert!(reason.contains("another transaction here"), "{reason}");
    assert!(!reason.contains("77"), "{reason}");
}

#[test]
fn a_visitors_payment_counts_when_its_envelope_does_not() {
    let (mut pool, _) = relayer(100, 0);
    let payload = paying(1, PRICE);
    pool.with_envelope(commit(&payload, 5_000, 1));
    let (actions, mut answer) = pool.visit(&payload);
    assert_eq!(
        actions,
        vec![check_for_pool(&payload, Route::Envelope, None)]
    );
    let actions = pool.refuse(&payload, under_bar());
    assert_eq!(actions, vec![paid_check(&payload)]);
    assert_eq!(told_visitor(&mut answer), None);
    pool.accept(&payload, 5_000);
    assert_eq!(told_visitor(&mut answer), announced(&payload, 5_000));
}

#[test]
fn a_visitor_who_comes_again_waits_for_the_same_check() {
    let (mut pool, _) = relayer(100, 0);
    let payload = paying(1, PRICE);
    let (_, mut first) = pool.visit(&payload);
    let (actions, mut second) = pool.visit(&payload);
    assert_eq!(actions, Vec::new());
    assert_eq!(told_visitor(&mut second), None);
    pool.accept(&payload, 5_000);
    assert_eq!(told_visitor(&mut first), announced(&payload, 5_000));
    assert_eq!(told_visitor(&mut second), announced(&payload, 5_000));
}

#[test]
fn a_visitor_who_comes_again_later_learns_that_it_is_announced() {
    let (mut pool, _) = relayer(100, 0);
    let payload = paying(1, PRICE);
    let (_, _first) = pool.visit(&payload);
    pool.accept(&payload, 5_000);
    let (actions, mut second) = pool.visit(&payload);
    assert_eq!(actions, Vec::new());
    assert_eq!(told_visitor(&mut second), announced(&payload, 5_000));
}

#[test]
fn a_visitor_waits_for_the_check_of_a_note() {
    let (mut pool, peers) = relayer(100, 1);
    let payload = paying(1, PRICE);
    let note = note(&payload, 1, 5_000);
    pool.note(peers[0], &note);
    pool.serve(peers[0], &payload, 0);
    let (actions, mut answer) = pool.visit(&payload);
    assert_eq!(actions, Vec::new());
    assert_eq!(told_visitor(&mut answer), None);
    pool.accept(&payload, 5_000);
    assert_eq!(told_visitor(&mut answer), announced(&payload, 5_000));
    assert_eq!(pool.book.shelf.notes(10), vec![note]);
}

/// The key of the note has a second look at it to lose, which no visitor
/// takes away. The visitor does not wait for that one.
#[test]
fn a_visitor_takes_no_second_look_from_a_note() {
    let (mut pool, peers) = relayer(100, 1);
    let payload = paying(1, PRICE);
    pool.note(peers[0], &note(&payload, 1, 5_000));
    pool.serve(peers[0], &payload, 0);
    let (_, mut answer) = pool.visit(&payload);
    assert_eq!(pool.refuse(&payload, lost_race()), Vec::new());
    assert_eq!(told_visitor(&mut answer), Some(Err(lost_race())));
    assert_eq!(pool.left(1), 200);
    let early = pool.book.look(&payload.id());
    let waits = matches!(early, Some(Err(Refused::NoVerdict { kept: true, .. })));
    assert!(waits, "{early:?}");
}

/// The payment stands by itself.
#[test]
fn a_false_note_leaves_the_visitor_who_pays_a_look() {
    let (mut pool, peers) = relayer(100, 1);
    let payload = paying(1, PRICE);
    pool.note(peers[0], &note(&payload, 1, 9_000));
    pool.serve(peers[0], &payload, 0);
    let (_, mut answer) = pool.visit(&payload);
    let refused = Refused::FalseClaim("fee".to_string());
    assert_eq!(pool.refuse(&payload, refused), vec![paid_check(&payload)]);
    assert_eq!(told_visitor(&mut answer), None);
    pool.accept(&payload, 5_000);
    assert_eq!(told_visitor(&mut answer), announced(&payload, 5_000));
    assert_eq!(pool.left(1), 0);
}

#[test]
fn a_visitors_bytes_spare_the_question_for_them() {
    let (mut pool, peers) = relayer(100, 1);
    pool.note(peers[0], &note(&payload(1), 1, 9_000));
    // One question to a peer at a time, so this one has to wait.
    let payload = paying(2, PRICE);
    let note = note(&payload, 1, 5_000);
    assert_eq!(pool.note(peers[0], &note), Vec::new());
    let (actions, mut answer) = pool.visit(&payload);
    let by_note = check(&payload, Route::Note, Some(note.claim));
    assert_eq!(actions, vec![by_note]);
    pool.accept(&payload, 5_000);
    assert_eq!(told_visitor(&mut answer), announced(&payload, 5_000));
}

/// What the peer sends after that says nothing.
#[test]
fn a_visitors_bytes_come_before_a_peers_answer() {
    let (mut pool, peers) = relayer(100, 1);
    let payload = paying(1, PRICE);
    let note = note(&payload, 1, 5_000);
    assert_eq!(pool.note(peers[0], &note), vec![ask(peers[0], &payload, 0)]);
    let (actions, _answer) = pool.visit(&payload);
    let by_note = check(&payload, Route::Note, Some(note.claim));
    assert_eq!(actions, vec![by_note]);
    assert_eq!(pool.serve(peers[0], &payload, 0), Vec::new());
    assert!(pool.book.peers.contains_key(&peers[0]));
}

#[test]
fn a_visitors_bytes_come_before_the_rest_of_a_peers() {
    let (mut pool, peers) = relayer(100, 1);
    let payload = payload_of(1, CHUNK_BYTES + 100);
    let note = note(&payload, 1, 1_000_000);
    pool.note(peers[0], &note);
    let rest = ask(peers[0], &payload, CHUNK_BYTES as u32);
    assert_eq!(pool.serve(peers[0], &payload, 0), vec![rest]);
    let (actions, _answer) = pool.visit(&payload);
    let by_note = check(&payload, Route::Note, Some(note.claim));
    assert_eq!(actions, vec![by_note]);
}

/// The note stands behind it, so its bytes are welcome all the same.
#[test]
fn a_visitor_who_brings_nothing_but_the_bytes_is_told_that_they_are_here() {
    let (mut pool, peers) = relayer(100, 1);
    let payload = payload(1);
    let note = note(&payload, 1, 5_000);
    pool.note(peers[0], &note);
    let (actions, mut answer) = pool.visit(&payload);
    let by_note = check(&payload, Route::Note, Some(note.claim));
    assert_eq!(actions, vec![by_note]);
    let here = Refused::NoVerdict {
        reason: "the pool told this node of it already, and it waits for its check".to_string(),
        kept: true,
    };
    assert_eq!(told_visitor(&mut answer), Some(Err(here)));
}

/// As many as there is room for wait for their check.
#[test]
fn a_visitors_bytes_do_not_push_in_among_the_notes() {
    let (mut pool, peers) = relayer(100, MAX_NOTE_FETCHES + 1);
    for (seed, peer) in (1..).zip(&peers[..MAX_NOTE_FETCHES]) {
        let payload = payload(seed);
        pool.note(*peer, &note(&payload, 1, 9_000));
        pool.serve(*peer, &payload, 0);
    }
    let payload = paying(100, PRICE);
    pool.note(peers[MAX_NOTE_FETCHES], &note(&payload, 1, 5_000));
    let (actions, mut answer) = pool.visit(&payload);
    assert_eq!(actions, Vec::new());
    let full = Refused::no_verdict("others wait before it");
    assert_eq!(told_visitor(&mut answer), Some(Err(full)));
}

#[test]
fn a_visitor_does_not_bring_an_early_note_forward() {
    let (mut pool, peers) = relayer(100, 1);
    let payload = paying(1, PRICE);
    pool.note(peers[0], &note(&payload, 1, 5_000));
    pool.serve(peers[0], &payload, 0);
    pool.refuse(&payload, lost_race());
    let (actions, mut answer) = pool.visit(&payload);
    assert_eq!(actions, Vec::new());
    let early = Refused::NoVerdict {
        reason: "this node looks at it again after the next block".to_string(),
        kept: true,
    };
    assert_eq!(told_visitor(&mut answer), Some(Err(early)));
}

/// It would be late after the next block.
#[test]
fn a_visitors_envelope_does_not_wait_with_an_early_note() {
    let (mut pool, peers) = relayer(100, 1);
    let payload = payload(1);
    pool.note(peers[0], &note(&payload, 1, 5_000));
    pool.serve(peers[0], &payload, 0);
    pool.refuse(&payload, lost_race());
    pool.with_envelope(commit(&payload, 5_000, 1));
    let (actions, mut answer) = pool.visit(&payload);
    let by_envelope = check_for_pool(&payload, Route::Envelope, None);
    assert_eq!(actions, vec![by_envelope]);
    pool.accept(&payload, 5_000);
    assert_eq!(told_visitor(&mut answer), announced(&payload, 5_000));
}

/// The peer said that it pays this node.
#[test]
fn a_visitors_bytes_show_that_a_peers_payload_does_not_pay() {
    let (mut pool, peers) = relayer(100, 1);
    let payload = paying(1, PRICE - 1);
    pool.paid(peers[0], &payload);
    let (actions, mut answer) = pool.visit(&payload);
    assert_eq!(actions, Vec::new());
    let told = told_visitor(&mut answer);
    assert!(matches!(told, Some(Err(Refused::Unpaid(_)))), "{told:?}");
    assert!(!pool.book.peers.contains_key(&peers[0]));
    assert!(pool.book.entries.is_empty());
}

#[test]
fn after_a_look_for_nothing_the_next_visitor_waits() {
    let (mut pool, _) = relayer(100, 0);
    let payloads = [paying(1, PRICE), paying(2, PRICE)];
    let (_, _first) = pool.visit(&payloads[0]);
    let (_, _second) = pool.visit(&payloads[1]);
    pool.now += TOOK;
    assert_eq!(pool.refuse(&payloads[0], under_bar()), Vec::new());
    pool.now += TOOK * PAID_REST - Duration::from_millis(1);
    assert_eq!(pool.actions(), Vec::new());
    pool.now += Duration::from_millis(1);
    assert_eq!(pool.actions(), vec![paid_check(&payloads[1])]);
}

/// The node had no verdict on the first, and others were looked at while it
/// waited for one.
#[test]
fn an_answer_that_comes_late_cuts_no_rest_short() {
    let (mut pool, _) = relayer(100, 0);
    let payloads = [paying(1, PRICE), paying(2, PRICE), paying(3, PRICE)];
    let _answers = payloads.each_ref().map(|payload| pool.visit(payload).1);
    let next = pool.refuse(&payloads[0], without_a_verdict());
    assert_eq!(next, vec![paid_check(&payloads[1])]);
    pool.now += TOOK;
    pool.refuse(&payloads[1], under_bar());
    pool.refuse(&payloads[0], under_bar());
    pool.now += TOOK * PAID_REST - Duration::from_millis(1);
    assert_eq!(pool.actions(), Vec::new());
    pool.now += Duration::from_millis(1);
    assert_eq!(pool.actions(), vec![paid_check(&payloads[2])]);
}

/// How long the node takes to have one says nothing of the payload.
#[test]
fn the_wait_for_a_verdict_is_followed_by_no_rest() {
    let (mut pool, _) = relayer(100, 0);
    let payloads = [paying(1, PRICE), paying(2, PRICE)];
    let (_, _first) = pool.visit(&payloads[0]);
    pool.refuse(&payloads[0], without_a_verdict());
    pool.now += Duration::from_secs(600);
    pool.refuse(&payloads[0], under_bar());
    let (actions, _second) = pool.visit(&payloads[1]);
    assert_eq!(actions, vec![paid_check(&payloads[1])]);
}

/// Anyone can keep the visitors waiting, and holds up no peer with it.
#[test]
fn a_peer_that_pays_does_not_wait_for_the_visitors() {
    let (mut pool, peers) = relayer(100, 1);
    let payloads = [paying(1, PRICE), paying(2, PRICE), paying(3, PRICE)];
    let (_, _first) = pool.visit(&payloads[0]);
    let (_, _second) = pool.visit(&payloads[1]);
    pool.now += TOOK;
    pool.refuse(&payloads[0], under_bar());
    assert_eq!(
        pool.paid(peers[0], &payloads[2]),
        vec![ask(peers[0], &payloads[2], 0)]
    );
    pool.checks(peers[0], &payloads[2]);
}

#[test]
fn a_visitor_does_not_wait_for_the_peers_that_pay() {
    let (mut pool, peers) = relayer(100, 1);
    let theirs = paying(1, PRICE);
    pool.paid(peers[0], &theirs);
    pool.checks(peers[0], &theirs);
    pool.now += TOOK;
    pool.refuse(&theirs, under_bar());
    let payload = paying(2, PRICE);
    let (actions, _answer) = pool.visit(&payload);
    assert_eq!(actions, vec![paid_check(&payload)]);
}

/// Four payloads of visitors, one of them being checked.
fn full_of_visitors() -> (Pool, [Payload; 4], Vec<Answer>) {
    let (mut pool, _) = relayer(100, 0);
    let payloads = [1, 2, 3, 4].map(|seed| paying(seed, PRICE));
    assert_eq!(payloads.len(), MAX_VISITORS);
    let answers = payloads.each_ref().map(|payload| pool.visit(payload).1);
    (pool, payloads, Vec::from(answers))
}

#[test]
fn four_visitors_wait_at_one_time() {
    let (mut pool, _, mut answers) = full_of_visitors();
    assert_eq!(answers.iter_mut().filter_map(told_visitor).count(), 0);
    let (actions, mut answer) = pool.visit(&paying(5, PRICE));
    assert_eq!(actions, Vec::new());
    let full = Refused::no_verdict("others wait before it");
    assert_eq!(told_visitor(&mut answer), Some(Err(full)));
}

#[test]
fn a_visitors_place_is_free_once_its_payload_is_announced() {
    let (mut pool, payloads, _answers) = full_of_visitors();
    pool.accept(&payloads[0], 5_000);
    let (_, mut answer) = pool.visit(&paying(5, PRICE));
    assert_eq!(told_visitor(&mut answer), None);
    assert_eq!(pool.book.entries.len(), 5);
}

#[test]
fn visitors_share_what_the_key_may_lose_for_pay() {
    // Four a week: two for others, one of them for pay.
    let (mut pool, peers) = relayer(2, 1);
    pool.paid(peers[0], &paying(1, PRICE));
    let (actions, mut answer) = pool.visit(&paying(2, PRICE));
    assert_eq!(actions, Vec::new());
    let told = told_visitor(&mut answer);
    assert!(
        matches!(told, Some(Err(Refused::NotRelayed(_)))),
        "{told:?}"
    );
}

#[test]
fn a_visitor_is_not_served_before_the_first_template() {
    let (mut pool, _) = relayer(100, 0);
    pool.book.on_tip(None, pool.now);
    let (actions, mut answer) = pool.visit(&paying(1, PRICE));
    assert_eq!(actions, Vec::new());
    let early = Refused::no_verdict("there is no template yet");
    assert_eq!(told_visitor(&mut answer), Some(Err(early)));
}

/// Until then no other node would take a note of this node's.
#[test]
fn a_visitor_who_pays_waits_until_the_week_is_counted() {
    let (mut pool, _) = relayer(100, 0);
    pool.book.work = uncounted();
    let (actions, mut answer) = pool.visit(&paying(1, PRICE));
    assert_eq!(actions, Vec::new());
    let early = Refused::no_verdict(NOT_COUNTED);
    assert_eq!(told_visitor(&mut answer), Some(Err(early)));
}

#[test]
fn a_visitor_whose_envelope_is_late_is_told() {
    let (mut pool, _) = relayer(100, 0);
    let payload = payload(1);
    pool.with_envelope(commit(&payload, 5_000, 1));
    // The check of another is under way.
    pool.book.checking = Some(paying(2, PRICE).id());
    let (_, mut answer) = pool.visit(&payload);
    assert_eq!(told_visitor(&mut answer), None);
    pool.on_block(NEXT + 1, Vec::new());
    let late = Refused::no_verdict("a block or another transaction of its key came first");
    assert_eq!(told_visitor(&mut answer), Some(Err(late)));
    assert!(pool.book.entries.is_empty());
}

/// What it lacked may be there now: a coin it spends may have confirmed.
#[test]
fn a_refused_visitor_may_come_again() {
    let (mut pool, _) = relayer(100, 0);
    let payload = paying(1, PRICE);
    let (_, mut first) = pool.visit(&payload);
    pool.refuse(&payload, lost_race());
    assert_eq!(told_visitor(&mut first), Some(Err(lost_race())));
    let (actions, _second) = pool.visit(&payload);
    assert_eq!(actions, vec![paid_check(&payload)]);
}

/// The visitor asks what became of it, and does not pay for that.
#[test]
fn a_visitor_without_an_envelope_hears_how_the_last_look_went() {
    let (mut pool, _) = relayer(100, 0);
    let payload = payload(1);
    pool.with_envelope(commit(&payload, 5_000, 1));
    let (_, _first) = pool.visit(&payload);
    pool.refuse(&payload, under_bar());
    pool.on_block(NEXT + 1, Vec::new());
    let (actions, mut second) = pool.visit(&payload);
    assert_eq!(actions, Vec::new());
    let unpaid = format!(
        "no envelope in the newest block names it and burns enough. The last look at it: {}",
        under_bar()
    );
    assert_eq!(
        told_visitor(&mut second),
        Some(Err(Refused::Unpaid(unpaid)))
    );
}

#[test]
fn a_mined_payload_handed_in_again_costs_no_look() {
    let (mut pool, _) = relayer(100, 0);
    let payload = paying(1, PRICE);
    let (_, _first) = pool.visit(&payload);
    pool.accept(&payload, 5_000);
    pool.settle(&payload, MINED);
    let (actions, mut second) = pool.visit(&payload);
    assert_eq!(actions, Vec::new());
    let mined = Refused::AlreadyPublic {
        reason: "block 1000 holds it".to_string(),
        mined_at: Some(NEXT),
    };
    assert_eq!(told_visitor(&mut second), Some(Err(mined)));
}

#[test]
fn a_payload_that_lost_its_race_costs_no_other_look() {
    let (mut pool, _) = relayer(100, 0);
    let payload = paying(1, PRICE);
    let (_, _first) = pool.visit(&payload);
    pool.accept(&payload, 5_000);
    pool.settle(&payload, Fate::LostRace);
    let (actions, mut second) = pool.visit(&payload);
    assert_eq!(actions, Vec::new());
    let lost = Refused::LostRace(SPENT_FIRST.to_string());
    assert_eq!(told_visitor(&mut second), Some(Err(lost)));
}

#[test]
fn a_visitors_look_for_nothing_keeps_no_paying_peer_out() {
    let (mut pool, peers) = relayer(100, 1);
    let payload = paying(1, PRICE);
    let (_, _answer) = pool.visit(&payload);
    pool.refuse(&payload, lost_race());
    assert_eq!(
        pool.paid(peers[0], &payload),
        vec![ask(peers[0], &payload, 0)]
    );
}

#[test]
fn the_status_says_what_the_pool_asks() {
    let (mut pool, _) = relayer(100, 0);
    let asked = PoolBar {
        bar: settings().bar,
        envelope: EnvelopeSettings::default(),
        reward: 312_500_000,
        interval: Duration::from_secs(60),
    };
    assert_eq!(pool.book.status(pool.now).pool_bar, Some(asked));
}

#[test]
fn the_status_says_nothing_of_it_before_the_first_template() {
    let (mut pool, _) = relayer(100, 0);
    pool.book.on_tip(None, pool.now);
    assert_eq!(pool.book.status(pool.now).pool_bar, None);
}

#[test]
fn a_visitors_payload_is_announced_for_as_long_as_one_of_this_nodes_own() {
    let (mut pool, _) = relayer(100, 0);
    let payload = paying(1, PRICE);
    let (_, _answer) = pool.visit(&payload);
    pool.accept(&payload, 5_000);
    pool.on_block(NEXT - 1 + OWN_NOTE_BLOCKS, Vec::new());
    assert_eq!(pool.book.shelf.len(), 1);
    pool.on_block(NEXT + OWN_NOTE_BLOCKS, Vec::new());
    assert!(pool.book.shelf.is_empty());
    assert!(pool.book.entries.is_empty());
}
