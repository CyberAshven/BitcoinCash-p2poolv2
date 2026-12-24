// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What this node says of a payload to whoever asks later.

use super::*;

/// What this node can say.
type Said = Option<Result<Submitted, Refused>>;

impl Pool {
    fn look(&self, payload: &Payload) -> Said {
        self.book.look(&payload.id())
    }
}

/// A book that has a payload checked, which a peer announced and sent.
fn checking() -> (Pool, Payload) {
    let mut pool = Pool::new();
    let peer = pool.peers(1)[0];
    let payload = payload(1);
    pool.note(peer, &note(&payload, 1, 5_000));
    pool.serve(peer, &payload, 0);
    (pool, payload)
}

/// A book that offers a payload to the pool.
fn offering() -> (Pool, Payload) {
    let (mut pool, payload) = checking();
    pool.accept(&payload, 5_000);
    (pool, payload)
}

fn no_verdict(reason: &str, kept: bool) -> Refused {
    Refused::NoVerdict {
        reason: reason.to_string(),
        kept,
    }
}

fn mined_in(height: u32) -> Said {
    Some(Err(Refused::AlreadyPublic {
        reason: format!("block {height} holds it"),
        mined_at: Some(height),
    }))
}

#[test]
fn nothing_is_said_of_a_payload_nobody_sent() {
    assert_eq!(Pool::new().look(&payload(1)), None);
}

#[test]
fn a_payload_a_peer_is_to_send_is_not_here_yet() {
    let mut pool = Pool::new();
    let peer = pool.peers(1)[0];
    let payload = payload(1);
    pool.note(peer, &note(&payload, 1, 5_000));
    let coming = "the pool told this node of it, and a peer is to send it";
    assert_eq!(pool.look(&payload), Some(Err(no_verdict(coming, false))));
}

#[test]
fn a_payload_that_waits_for_its_check_is_here() {
    let (pool, payload) = checking();
    let waits = no_verdict("it waits for its check", true);
    assert_eq!(pool.look(&payload), Some(Err(waits)));
}

#[test]
fn a_payload_that_came_too_early_waits_for_the_next_block() {
    let (mut pool, payload) = checking();
    pool.refuse(&payload, lost_race());
    let early = no_verdict("this node looks at it again after the next block", true);
    assert_eq!(pool.look(&payload), Some(Err(early)));
}

#[test]
fn a_payload_the_node_gives_no_verdict_on_waits_for_it() {
    let (mut pool, payload) = checking();
    pool.refuse(&payload, no_verdict("", true));
    let unsettled = no_verdict("it waits for the node's verdict already", true);
    assert_eq!(pool.look(&payload), Some(Err(unsettled)));
}

#[test]
fn a_payload_offered_to_the_pool_is_announced() {
    let (pool, payload) = offering();
    let announced = Submitted::announced(accepted(&payload, 5_000));
    assert_eq!(pool.look(&payload), Some(Ok(announced)));
}

#[test]
fn a_refused_payload_is_known_with_the_reason() {
    let (mut pool, payload) = checking();
    pool.refuse(&payload, under_bar());
    assert_eq!(pool.look(&payload), Some(Err(under_bar())));
}

#[test]
fn a_false_claim_says_nothing_of_its_payload() {
    let (mut pool, payload) = checking();
    pool.refuse(&payload, Refused::FalseClaim(String::new()));
    assert_eq!(pool.look(&payload), None);
}

#[test]
fn a_payload_that_lost_a_coin_is_known_to_have() {
    let (mut pool, payload) = offering();
    pool.settle(&payload, Fate::LostRace);
    let lost = Refused::LostRace("a coin it spends was spent first".to_string());
    assert_eq!(pool.look(&payload), Some(Err(lost)));
}

#[test]
fn a_mined_payload_is_known_with_its_block() {
    let (mut pool, payload) = offering();
    pool.settle(&payload, Fate::Mined { height: NEXT });
    assert_eq!(pool.look(&payload), mined_in(NEXT));
}

/// Another chain of blocks took over from the one that held it.
#[test]
fn a_payload_mined_again_is_known_with_its_new_block() {
    let (mut pool, payload) = offering();
    pool.settle(&payload, Fate::Mined { height: NEXT });
    pool.settle(&payload, Fate::Mined { height: NEXT + 1 });
    assert_eq!(pool.look(&payload), mined_in(NEXT + 1));
}

/// That chain does not hold it, so this node holds it again.
#[test]
fn a_mined_payload_that_is_held_again_is_with_the_pool_once_more() {
    let (mut pool, payload) = offering();
    pool.settle(&payload, Fate::Mined { height: NEXT });
    pool.accept(&payload, 5_000);
    let announced = Submitted::announced(accepted(&payload, 5_000));
    assert_eq!(pool.look(&payload), Some(Ok(announced)));
}

#[test]
fn a_mined_payload_that_never_came_here_is_not_known() {
    let mut pool = Pool::new();
    let payload = payload(1);
    pool.settle(&payload, MINED);
    assert_eq!(pool.look(&payload), None);
}

#[test]
fn a_payload_taken_after_all_is_not_known_as_refused() {
    let mut pool = Pool::new();
    let payload = payload(1);
    let (_, _first) = pool.submit(&payload, Announce::Fast);
    pool.refuse(&payload, under_bar());
    let (_, _second) = pool.submit(&payload, Announce::Fast);
    pool.accept(&payload, 5_000);
    pool.settle(&payload, Fate::Gone);
    assert_eq!(pool.look(&payload), Some(Err(no_longer_kept())));
}

#[test]
fn a_payload_that_is_no_longer_kept_was_here() {
    let (mut pool, payload) = offering();
    pool.settle(&payload, Fate::Gone);
    assert_eq!(pool.look(&payload), Some(Err(no_longer_kept())));
}

/// Another chain of blocks took over, and spent its coin in another way.
#[test]
fn a_mined_payload_that_loses_a_coin_later_is_known_to_have() {
    let (mut pool, payload) = offering();
    pool.settle(&payload, Fate::Mined { height: NEXT });
    pool.settle(&payload, Fate::LostRace);
    let lost = Refused::LostRace("a coin it spends was spent first".to_string());
    assert_eq!(pool.look(&payload), Some(Err(lost)));
}

/// A book of a node whose key has no work, which keeps a payload that it
/// cannot announce.
fn keeping_alone() -> (Pool, Payload, Submitted) {
    let mut pool = Pool::with_work(Vec::new());
    let payload = payload(1);
    let (_, mut answer) = pool.submit(&payload, Announce::Fast);
    pool.accept(&payload, 5_000);
    let submitted = answer.try_recv().unwrap().unwrap();
    assert!(submitted.not_announced.is_some());
    (pool, payload, submitted)
}

#[test]
fn a_payload_that_only_this_node_has_is_known_as_such() {
    let (pool, payload, submitted) = keeping_alone();
    assert_eq!(pool.look(&payload), Some(Ok(submitted)));
}

#[test]
fn a_payload_that_only_this_node_had_is_known_with_its_block() {
    let (mut pool, payload, _) = keeping_alone();
    pool.settle(&payload, Fate::Mined { height: NEXT });
    assert_eq!(pool.look(&payload), mined_in(NEXT));
}

#[test]
fn a_payload_that_only_this_node_had_is_known_to_be_gone() {
    let (mut pool, payload, _) = keeping_alone();
    pool.settle(&payload, Fate::Gone);
    assert_eq!(pool.look(&payload), Some(Err(no_longer_kept())));
}

/// A book that offers an envelope's payload, once the block after its commit's
/// is there: nobody fetches it any more, and every node that has it keeps it.
fn after_its_envelope() -> (Pool, Payload) {
    let mut pool = Pool::new();
    let payload = payload(1);
    pool.with_envelope(commit(&payload, 5_000, 1));
    let (_, _answer) = pool.submit(&payload, Announce::Envelope);
    pool.accept(&payload, 5_000);
    pool.on_block(NEXT + 1, Vec::new());
    assert!(pool.book.entries.is_empty());
    (pool, payload)
}

#[test]
fn an_envelopes_payload_is_with_the_pool_after_the_next_block() {
    let (pool, payload) = after_its_envelope();
    let submitted = Submitted::announced(accepted(&payload, 5_000));
    assert_eq!(pool.look(&payload), Some(Ok(submitted)));
}

#[test]
fn an_envelopes_payload_mined_blocks_later_is_known_with_its_block() {
    let (mut pool, payload) = after_its_envelope();
    pool.settle(&payload, Fate::Mined { height: NEXT + 5 });
    assert_eq!(pool.look(&payload), mined_in(NEXT + 5));
}

#[test]
fn an_outcome_is_known_for_as_long_as_a_note_holds() {
    let (mut pool, payload) = checking();
    pool.refuse(&payload, under_bar());
    pool.on_block(NEXT - 1 + OWN_NOTE_BLOCKS, Vec::new());
    assert_eq!(pool.look(&payload), Some(Err(under_bar())));
}

#[test]
fn an_outcome_is_forgotten_a_block_later() {
    let (mut pool, payload) = checking();
    pool.refuse(&payload, under_bar());
    pool.on_block(NEXT + OWN_NOTE_BLOCKS, Vec::new());
    assert_eq!(pool.look(&payload), None);
}

#[test]
fn the_oldest_outcome_makes_room_for_another() {
    let mut pool = Pool::new();
    pool.book.remember(numbered(0), under_bar());
    pool.on_block(NEXT + 1, Vec::new());
    for index in 1..=MAX_REFUSED as u32 {
        pool.book.remember(numbered(index), under_bar());
    }
    assert_eq!(pool.book.outcomes.len(), MAX_REFUSED);
    assert_eq!(pool.book.look(&numbered(0)), None);
    assert_eq!(pool.book.look(&numbered(1)), Some(Err(under_bar())));
}
