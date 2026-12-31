// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The relayer's side: what a node announces for others.

use super::super::private::REQUEST_BLOCKS;
use super::super::relay::PAID_REST;
use super::*;
use crate::out_of_band::notes::RelayingStatus;
use crate::out_of_band::offer::Price;
use bitcoin::{Amount, PubkeyHash, TxOut};

/// What the relayer of these tests asks for a payload.
pub(super) const PRICE: u64 = 20_000;

/// Where it wants that paid.
fn price_script() -> ScriptBuf {
    ScriptBuf::new_p2pkh(&PubkeyHash::from_byte_array([0x33; 20]))
}

/// A book that announces for others, swaps and paid, with a peer id. Keys 1
/// to 8 have 100 shares each, its own `own_worth`.
pub(super) fn relayer(own_worth: u64, count: usize) -> (Pool, Vec<PeerId>) {
    let mut work: Vec<(KeyHash, u64)> = (1..=8).map(|seed| (hash_of(seed), 100)).collect();
    work.push((hash_of(9), own_worth));
    let mut pool = Pool::with_work(work);
    pool.book.settings.offer = Offer {
        swaps: true,
        price: Some(Price {
            sats: PRICE,
            script: price_script(),
        }),
    };
    pool.book.set_peer_id(PeerId::random());
    let peers = pool.peers(count);
    (pool, peers)
}

/// A payload of its own for each `seed` that pays the relayer `sats`.
pub(super) fn paying(seed: u8, sats: u64) -> Payload {
    let mut transaction = tx_with(&[coin(seed, 0)], &ScriptBuf::new(), &[1_000], 1_000);
    transaction.output.push(TxOut {
        value: Amount::from_sat(sats),
        script_pubkey: price_script(),
    });
    Payload::from_transactions(vec![transaction]).unwrap()
}

/// The request to announce what `claim` names, signed by `signer`.
fn request(claim: Claim, signer: u8) -> OutOfBandMessage {
    let request = claim
        .sign(
            Purpose::Swap,
            &key(signer),
            settings().network,
            settings().genesis,
        )
        .unwrap();
    OutOfBandMessage::Swap(request)
}

/// The claim a node signs when it asks for `payload`, which pays 5,000.
fn asked(payload: &Payload) -> Claim {
    Claim {
        expiry: NEXT - 1 + REQUEST_BLOCKS,
        ..claim(payload, 5_000)
    }
}

fn declined(peer: PeerId, payload: &Payload) -> Action {
    Action::Send(peer, OutOfBandMessage::Declined(payload.id()))
}

impl Pool {
    /// `peer` asks for `payload` with the key `signer`.
    fn swap(&mut self, peer: PeerId, payload: &Payload, signer: u8) -> Vec<Action> {
        self.tell(peer, request(asked(payload), signer))
    }

    /// `peer` asks for `payload`, which pays this node.
    pub(super) fn paid(&mut self, peer: PeerId, payload: &Payload) -> Vec<Action> {
        self.tell(peer, OutOfBandMessage::Relay(asked(payload)))
    }

    /// `peer` serves the `payload` it asked for, which is checked at once.
    pub(super) fn checks(&mut self, peer: PeerId, payload: &Payload) {
        let expected = check(payload, Route::Note, Some(asked(payload)));
        assert_eq!(self.serve(peer, payload, 0), vec![expected]);
    }

    pub(super) fn relaying(&mut self) -> RelayingStatus {
        self.book.status(self.now).relaying.unwrap()
    }
}

/// The payload is fetched from the peer that asked, checked, and announced
/// to every peer with this node's own note, the same one it would sign for a
/// payload of its own.
#[test]
fn a_payload_is_announced_for_another_miner() {
    let payload = payload(1);
    let (mut pool, peers) = relayer(100, 3);
    assert_eq!(
        pool.swap(peers[0], &payload, 1),
        vec![ask(peers[0], &payload, 0)]
    );
    pool.checks(peers[0], &payload);
    let actions = pool.accept(&payload, 5_000);

    let mut own = Pool::new();
    let (_, _answer) = own.submit(&payload, Announce::Fast);
    own.accept(&payload, 5_000);
    let notes = own.book.shelf.notes(10);
    assert_eq!(notes[0].key_hash(), hash_of(9));
    // The peer that asked learns with everyone else that it is done.
    let message = OutOfBandMessage::Notes(notes.clone());
    assert_eq!(told(actions, &message), sorted(&peers));
    assert_eq!(pool.book.shelf.notes(10), notes);
    assert_eq!((pool.left(1), pool.left(9)), (200, 200));
}

/// The request is signed for a few blocks more than a note of the relayer's
/// own, so a block found meanwhile leaves no trace in the note.
#[test]
fn a_block_found_meanwhile_does_not_show_in_the_note() {
    let last = REQUEST_BLOCKS - OWN_NOTE_BLOCKS;
    for (blocks, is_plain) in [(0, true), (last, true), (last + 1, false)] {
        let (mut pool, peers) = relayer(100, 1);
        let payload = payload(1);
        pool.on_block(NEXT + blocks, Vec::new());
        pool.swap(peers[0], &payload, 1);
        pool.serve(peers[0], &payload, 0);
        pool.accept(&payload, 5_000);
        let expiry = pool.book.shelf.notes(1)[0].claim.expiry;
        let own = NEXT + blocks - 1 + OWN_NOTE_BLOCKS;
        assert_eq!(expiry == own, is_plain, "{blocks} blocks");
        assert_eq!(expiry, own.min(asked(&payload).expiry));
    }
}

/// The request is good for a few blocks more than the note. One signed again
/// for those alone would show that someone asked for it.
#[test]
fn a_note_for_another_is_not_signed_again() {
    let (mut pool, peers) = relayer(100, 1);
    let payload = payload(1);
    pool.swap(peers[0], &payload, 1);
    pool.checks(peers[0], &payload);
    pool.accept(&payload, 5_000);
    pool.on_block(NEXT - 1 + OWN_NOTE_BLOCKS, Vec::new());
    assert_eq!(pool.book.shelf.len(), 1);
    pool.on_block(NEXT + OWN_NOTE_BLOCKS, Vec::new());
    assert!(pool.book.shelf.is_empty());
    assert!(pool.book.entries.is_empty());
}

/// A request that ends sooner than a note of this node's own.
#[test]
fn a_note_for_another_ends_with_the_request() {
    let (mut pool, peers) = relayer(100, 1);
    let payload = payload(1);
    let sooner = claim(&payload, 5_000);
    pool.tell(peers[0], request(sooner, 1));
    pool.serve(peers[0], &payload, 0);
    pool.accept(&payload, 5_000);
    let expiry = sooner.expiry;
    assert_eq!(pool.book.shelf.notes(1)[0].claim.expiry, expiry);
    pool.on_block(expiry, Vec::new());
    assert_eq!(pool.book.shelf.len(), 1);
    pool.on_block(expiry + 1, Vec::new());
    assert!(pool.book.shelf.is_empty());
    assert!(pool.book.entries.is_empty());
}

/// Each reason to turn a request down, answered at once. The peer did
/// nothing wrong.
#[test]
fn a_request_this_node_cannot_meet_is_declined() {
    type Change = fn(&mut Pool, &mut Claim);
    let cases: [(&str, u8, Change); 8] = [
        ("taken", 1, |_, _| {}),
        ("no swaps", 1, |pool, _| {
            pool.book.settings.offer.swaps = false;
        }),
        ("under the bar", 1, |_, claim| {
            claim.fee = u64::from(claim.size) - 1;
        }),
        ("expired", 1, |_, claim| claim.expiry = NEXT - 1),
        ("a key without work", 10, |_, _| {}),
        ("a key with nothing left", 1, |pool, _| {
            for _ in 0..200 {
                pool.book.ledger.lost(&hash_of(1), pool.now);
            }
        }),
        ("refused before", 1, |pool, claim| {
            pool.book.refuse_until(claim.id, Barred::Notes, NEXT);
        }),
        ("no room of its own", 1, |pool, _| {
            for _ in 0..200 {
                pool.book.ledger.lost(&hash_of(9), pool.now);
            }
        }),
    ];
    for (name, signer, change) in cases {
        let (mut pool, peers) = relayer(100, 1);
        let payload = payload(1);
        let mut asked = asked(&payload);
        change(&mut pool, &mut asked);
        let expected = match name {
            "taken" => ask(peers[0], &payload, 0),
            _ => declined(peers[0], &payload),
        };
        let actions = pool.tell(peers[0], request(asked, signer));
        assert_eq!(actions, vec![expected], "{name}");
        assert!(pool.book.peers.contains_key(&peers[0]), "{name}");
    }
    // A note is no request, though the same key signed it.
    let (mut pool, peers) = relayer(100, 1);
    let payload = payload(1);
    let actions = pool.tell(peers[0], OutOfBandMessage::Swap(note(&payload, 1, 5_000)));
    assert_eq!(actions, vec![declined(peers[0], &payload)]);
}

/// Another miner is to announce it, which this node says to no one.
#[test]
fn what_this_node_sent_out_it_announces_for_no_peer() {
    let (mut pool, peers) = relayer(100, 1);
    let payload = payload(1);
    let (_, _answer) = pool.submit(&payload, Announce::Private);
    assert_eq!(
        pool.swap(peers[0], &payload, 1),
        vec![declined(peers[0], &payload)]
    );
}

#[test]
fn a_peer_with_a_badly_signed_request_is_shunned() {
    let (mut pool, peers) = relayer(100, 1);
    let payload = payload(1);
    let elsewhere = claim(&payload, 5_000)
        .sign(
            Purpose::Swap,
            &key(1),
            BitcoinCashNetwork::Chipnet,
            settings().genesis,
        )
        .unwrap();
    let actions = pool.tell(peers[0], OutOfBandMessage::Swap(elsewhere));
    assert_eq!(actions, Vec::new());
    assert!(!pool.book.peers.contains_key(&peers[0]));
}

/// A request for a node that does nothing for others.
#[test]
fn a_node_without_an_offer_declines_everything() {
    let mut pool = Pool::new();
    let peer = pool.peers(1)[0];
    let payload = paying(1, PRICE);
    assert_eq!(pool.swap(peer, &payload, 1), vec![declined(peer, &payload)]);
    assert_eq!(pool.paid(peer, &payload), vec![declined(peer, &payload)]);
    assert_eq!(pool.book.status(pool.now).relaying, None);
}

/// What a payload announced for another costs, and whom: the key that asked,
/// and once the pool has this node's note, this node's too.
#[test]
fn a_swap_uses_the_allowance_of_the_key_that_asked() {
    let text = String::new;
    for (refused, left) in [
        (under_bar(), 199),
        (Refused::Held(text()), 199),
        (Refused::FalseClaim(text()), 0),
    ] {
        let (mut pool, peers) = relayer(100, 2);
        let payload = payload(1);
        pool.swap(peers[0], &payload, 1);
        pool.serve(peers[0], &payload, 0);
        assert_eq!(
            pool.refuse(&payload, refused.clone()),
            vec![declined(peers[0], &payload)]
        );
        assert_eq!((pool.left(1), pool.left(9)), (left, 200), "{refused:?}");
        assert_eq!(pool.relaying().lost, 0);
    }
    for (fate, left, lost) in [
        (MINED, 200, 0),
        (Fate::Gone, 200, 0),
        (Fate::LostRace, 199, 1),
    ] {
        let (mut pool, peers) = relayer(100, 1);
        let payload = payload(1);
        pool.swap(peers[0], &payload, 1);
        pool.serve(peers[0], &payload, 0);
        pool.accept(&payload, 5_000);
        assert_eq!(pool.settle(&payload, fate.clone()), Vec::new());
        assert_eq!((pool.left(1), pool.left(9)), (left, left), "{fate:?}");
        assert_eq!(pool.relaying().lost, lost, "{fate:?}");
        assert!(pool.book.shelf.is_empty());
    }
}

/// A payload that came too early is looked at again after the next block,
/// and the peer hears nothing before that.
#[test]
fn a_request_that_came_too_early_waits_for_the_next_block() {
    let (mut pool, peers) = relayer(100, 1);
    let payload = payload(1);
    pool.swap(peers[0], &payload, 1);
    pool.serve(peers[0], &payload, 0);
    assert_eq!(pool.refuse(&payload, lost_race()), Vec::new());
    let again = check(&payload, Route::Note, Some(asked(&payload)));
    assert_eq!(pool.on_block(NEXT + 1, Vec::new()), vec![again]);
    assert_eq!(
        pool.refuse(&payload, lost_race()),
        vec![declined(peers[0], &payload)]
    );
    assert_eq!((pool.left(1), pool.left(9)), (199, 200));
}

/// This node announces for others at most half of what its key may lose in a
/// week, counting what it lost for them, and never more than its key has
/// left.
#[test]
fn half_of_the_allowance_is_for_others() {
    // Four a week, so two for others.
    let (mut pool, peers) = relayer(2, 3);
    let payloads = [1, 2, 3].map(payload);
    assert_eq!(pool.relaying().room, 2);
    for (index, (peer, payload)) in peers.iter().zip(&payloads).enumerate() {
        let expected = if index < 2 {
            ask(*peer, payload, 0)
        } else {
            declined(*peer, payload)
        };
        assert_eq!(pool.swap(*peer, payload, 1), vec![expected]);
    }
    assert_eq!((pool.relaying().room, pool.relaying().under_way), (0, 2));
    // One that was mined makes room, one that was lost does not.
    for (peer, payload) in peers.iter().zip(&payloads[..2]) {
        pool.serve(*peer, payload, 0);
        pool.accept(payload, 5_000);
    }
    pool.settle(&payloads[0], MINED);
    assert_eq!(pool.relaying().room, 1);
    pool.settle(&payloads[1], Fate::LostRace);
    assert_eq!((pool.relaying().room, pool.relaying().under_way), (1, 0));
    assert_eq!(
        pool.swap(peers[2], &payloads[2], 1),
        vec![ask(peers[2], &payloads[2], 0)]
    );
    // What it lost with notes of its own leaves less for everyone.
    let (mut pool, _) = relayer(2, 0);
    for room in [2, 2, 1, 0] {
        pool.book.ledger.lost(&hash_of(9), pool.now);
        assert_eq!(pool.relaying().room, room);
    }
    pool.now += LEDGER_SPAN;
    assert_eq!(pool.relaying().room, 2);
}

/// Two miners asked for the same payload: both hear how it goes.
#[test]
fn every_peer_that_asked_hears_of_it() {
    for is_taken in [true, false] {
        let (mut pool, peers) = relayer(100, 3);
        let payload = payload(1);
        assert_eq!(pool.swap(peers[0], &payload, 1).len(), 1);
        assert_eq!(pool.swap(peers[1], &payload, 2), Vec::new());
        // Asked twice is asked once.
        assert_eq!(pool.swap(peers[0], &payload, 1), Vec::new());
        pool.serve(peers[0], &payload, 0);
        if is_taken {
            let actions = pool.accept(&payload, 5_000);
            let message = OutOfBandMessage::Notes(pool.book.shelf.notes(1));
            assert_eq!(told(actions, &message), sorted(&peers));
            // One that asks later is told at once.
            let later = PeerId::random();
            pool.book.on_peer_joined(later, false, pool.now);
            pool.actions();
            assert_eq!(
                pool.swap(later, &payload, 3),
                vec![Action::Send(later, message)]
            );
        } else {
            let actions = pool.refuse(&payload, under_bar());
            let message = OutOfBandMessage::Declined(payload.id());
            assert_eq!(told(actions, &message), sorted(&peers[..2]));
            assert_eq!((pool.left(1), pool.left(2)), (199, 200));
        }
    }
}

/// A peer that goes, or does not send what it asked for, is not answered,
/// and its key pays for the time this node waited.
#[test]
fn a_peer_that_does_not_deliver_is_not_waited_for() {
    let (mut pool, peers) = relayer(100, 1);
    let payload = payload(1);
    pool.swap(peers[0], &payload, 1);
    pool.book.on_peer_left(peers[0], pool.now);
    assert_eq!(pool.actions(), Vec::new());
    pool.now += SOURCE_WAIT;
    assert_eq!(pool.actions(), Vec::new());
    assert!(pool.book.entries.is_empty());
    assert_eq!((pool.left(1), pool.left(9)), (199, 200));

    let (mut pool, peers) = relayer(100, 1);
    pool.swap(peers[0], &payload, 1);
    pool.now += CHUNK_DEADLINE;
    assert_eq!(pool.actions(), Vec::new());
    pool.now += SOURCE_WAIT;
    assert_eq!(pool.actions(), vec![declined(peers[0], &payload)]);
    assert_eq!(pool.left(1), 199);
}

/// The payload pays this node in its own outputs, and is announced like any
/// other. The payment counts once it is mined.
#[test]
fn a_payload_that_pays_is_announced() {
    for (fate, mined) in [(MINED, 1), (Fate::LostRace, 0), (Fate::Gone, 0)] {
        let (mut pool, peers) = relayer(100, 2);
        let payload = paying(1, PRICE + 5);
        assert_eq!(
            pool.paid(peers[0], &payload),
            vec![ask(peers[0], &payload, 0)]
        );
        pool.checks(peers[0], &payload);
        let actions = pool.accept(&payload, 5_000);
        let notes = pool.book.shelf.notes(10);
        assert_eq!(notes[0].key_hash(), hash_of(9));
        assert_eq!(
            told(actions, &OutOfBandMessage::Notes(notes)),
            sorted(&peers)
        );
        assert_eq!(pool.relaying().paid_mined, 0);
        pool.settle(&payload, fate);
        let status = pool.relaying();
        assert_eq!(status.paid_mined, mined);
        assert_eq!(status.income_sats, mined * (PRICE + 5));
        assert_eq!(status.lost, pool.left(9).abs_diff(200));
    }
}

/// Whether it pays is seen before it costs a check, to the satoshi.
#[test]
fn a_payload_that_pays_less_is_not_checked() {
    for (sats, is_checked) in [(PRICE, true), (PRICE - 1, false)] {
        let (mut pool, peers) = relayer(100, 1);
        let payload = paying(1, sats);
        pool.paid(peers[0], &payload);
        let actions = pool.serve(peers[0], &payload, 0);
        assert_eq!(!actions.is_empty(), is_checked);
        assert_eq!(pool.book.peers.contains_key(&peers[0]), is_checked);
        assert_eq!(pool.book.entries.len(), usize::from(is_checked));
    }
}

/// One that is announced both ways goes on for the other when it does not
/// pay.
#[test]
fn an_unpaid_payload_goes_on_with_its_note() {
    let (mut pool, peers) = relayer(100, 2);
    let payload = payload(1);
    pool.paid(peers[0], &payload);
    let note = note(&payload, 1, 5_000);
    pool.note(peers[1], &note);
    assert_eq!(
        pool.serve(peers[0], &payload, 0),
        vec![check(&payload, Route::Note, Some(note.claim))]
    );
    assert!(!pool.book.peers.contains_key(&peers[0]));
    pool.accept(&payload, 5_000);
    assert_eq!(pool.book.shelf.notes(10), vec![note]);
}

/// Nothing stands behind a paid payload but the payment, so it waits until
/// every payload a key answers for is checked.
#[test]
fn paid_payloads_wait_for_the_others() {
    let (mut pool, peers) = relayer(100, 4);
    let first = payload(1);
    pool.note(peers[0], &note(&first, 1, 5_000));
    pool.serve(peers[0], &first, 0);
    let paid = [paying(2, PRICE), paying(3, 2 * PRICE)];
    for (peer, payload) in peers[1..].iter().zip(&paid) {
        assert_eq!(pool.paid(*peer, payload), vec![ask(*peer, payload, 0)]);
    }
    for (peer, payload) in peers[1..].iter().zip(&paid) {
        assert_eq!(pool.serve(*peer, payload, 0), Vec::new());
    }
    let noted = payload(4);
    pool.note(peers[3], &note(&noted, 1, 5_000));
    pool.serve(peers[3], &noted, 0);
    let next = |actions: Vec<Action>| {
        let checks: Vec<Txid> = actions
            .iter()
            .filter_map(|action| match action {
                Action::Check { payload, .. } => Some(payload.id()),
                _ => None,
            })
            .collect();
        checks
    };
    assert_eq!(next(pool.accept(&first, 5_000)), vec![noted.id()]);
    // Then as they came: paying more buys no place.
    assert_eq!(next(pool.accept(&noted, 5_000)), vec![paid[0].id()]);
    assert_eq!(next(pool.accept(&paid[0], 5_000)), vec![paid[1].id()]);
}

/// After a look at a paid payload for nothing the next waits, so long that
/// such looks take a sixtieth of the time at most.
#[test]
fn a_look_for_nothing_is_paid_for_with_a_rest() {
    let took = Duration::from_millis(500);
    let (mut pool, peers) = relayer(100, 3);
    let payloads = [1, 2, 3].map(|seed| paying(seed, PRICE));
    for (peer, payload) in peers.iter().zip(&payloads[..2]) {
        pool.paid(*peer, payload);
    }
    pool.checks(peers[0], &payloads[0]);
    pool.serve(peers[1], &payloads[1], 0);
    pool.now += took;
    // The peer may be a block ahead, so it is not blamed.
    assert_eq!(
        pool.refuse(&payloads[0], lost_race()),
        vec![declined(peers[0], &payloads[0])]
    );
    assert!(pool.book.peers.contains_key(&peers[0]));
    // A key's payload does not wait with them.
    let noted = payload(4);
    pool.note(peers[2], &note(&noted, 1, 5_000));
    let checked = check(&noted, Route::Note, Some(claim(&noted, 5_000)));
    assert_eq!(pool.serve(peers[2], &noted, 0), vec![checked]);
    pool.accept(&noted, 5_000);
    pool.now += took * PAID_REST - Duration::from_millis(1);
    assert_eq!(pool.actions(), Vec::new());
    pool.now += Duration::from_millis(1);
    let second = check(&payloads[1], Route::Note, Some(asked(&payloads[1])));
    assert_eq!(pool.actions(), vec![second]);
    // One that is taken makes nobody wait.
    pool.now += took;
    pool.accept(&payloads[1], 5_000);
    pool.paid(peers[2], &payloads[2]);
    pool.checks(peers[2], &payloads[2]);
}

/// A peer whose paid payload is not as it said is not listened to.
#[test]
fn a_false_paid_request_is_the_peers_doing() {
    let (mut pool, peers) = relayer(100, 1);
    let payload = paying(1, PRICE);
    pool.paid(peers[0], &payload);
    pool.serve(peers[0], &payload, 0);
    pool.refuse(&payload, Refused::FalseClaim(String::new()));
    assert!(!pool.book.peers.contains_key(&peers[0]));
    assert!(pool.book.entries.is_empty());
    // It said it would pay a higher fee, which another's check showed.
    let (mut pool, peers) = relayer(100, 2);
    let greedy = claim(&payload, 5_001);
    pool.tell(peers[0], OutOfBandMessage::Relay(greedy));
    pool.note(peers[1], &note(&payload, 1, 5_000));
    pool.serve(peers[0], &payload, 0);
    pool.accept(&payload, 5_000);
    assert!(!pool.book.peers.contains_key(&peers[0]));
    assert_eq!(pool.left(1), 200);
}

/// A peer has one paid payload waiting at a time, and none that is under way
/// already.
#[test]
fn a_peer_has_one_paid_payload_waiting() {
    let (mut pool, peers) = relayer(100, 2);
    let payloads = [paying(1, PRICE), paying(2, PRICE)];
    assert_eq!(pool.paid(peers[0], &payloads[0]).len(), 1);
    assert_eq!(
        pool.paid(peers[0], &payloads[1]),
        vec![declined(peers[0], &payloads[1])]
    );
    assert_eq!(
        pool.paid(peers[1], &payloads[0]),
        vec![declined(peers[1], &payloads[0])]
    );
    // Once it is announced, the next.
    pool.serve(peers[0], &payloads[0], 0);
    pool.accept(&payloads[0], 5_000);
    assert_eq!(
        pool.paid(peers[0], &payloads[1]),
        vec![ask(peers[0], &payloads[1], 0)]
    );
}

/// Paid payloads have half of the half.
#[test]
fn a_quarter_of_the_allowance_is_for_payment() {
    // Four a week: two for others, one of them for pay.
    let (mut pool, peers) = relayer(2, 3);
    let payloads = [paying(1, PRICE), paying(2, PRICE)];
    assert_eq!(pool.paid(peers[0], &payloads[0]).len(), 1);
    assert_eq!(
        pool.paid(peers[1], &payloads[1]),
        vec![declined(peers[1], &payloads[1])]
    );
    let swapped = payload(3);
    assert_eq!(
        pool.swap(peers[2], &swapped, 1),
        vec![ask(peers[2], &swapped, 0)]
    );
    // Lost, it keeps its place for a week.
    pool.serve(peers[0], &payloads[0], 0);
    pool.accept(&payloads[0], 5_000);
    pool.settle(&payloads[0], Fate::LostRace);
    assert_eq!(
        pool.paid(peers[1], &payloads[1]),
        vec![declined(peers[1], &payloads[1])]
    );
    pool.now += LEDGER_SPAN;
    pool.actions();
    assert_eq!(pool.relaying().lost, 0);
}

/// Peers are told what this node does for others when they are asked for
/// their notes, signed for this node.
#[test]
fn peers_are_told_the_offer() {
    let own = PeerId::random();
    let (mut pool, _) = relayer(100, 0);
    pool.book.set_peer_id(own);
    let peer = PeerId::random();
    pool.book.on_peer_joined(peer, false, pool.now);
    let sent = pool.actions();
    let [
        Action::Send(_, OutOfBandMessage::GetNotes),
        Action::Send(to, OutOfBandMessage::Offer(offer)),
    ] = &sent[..]
    else {
        panic!("{sent:?}");
    };
    assert_eq!(*to, peer);
    assert!(offer.is_of(settings().genesis, &own));
    assert_eq!(offer.key_hash(), hash_of(9));
    assert_eq!(offer.offer, pool.book.settings.offer);
    // And again every ten minutes.
    pool.now += ASK_EVERY;
    assert_eq!(pool.actions(), sent);
    // A node without a key offers nothing.
    pool.book.key = None;
    pool.book.set_peer_id(own);
    pool.now += ASK_EVERY;
    assert_eq!(pool.actions(), pool_idle(&[peer]));
}

#[test]
fn the_status_tells_what_this_node_does_for_others() {
    let (mut pool, peers) = relayer(100, 1);
    assert_eq!(
        pool.relaying(),
        RelayingStatus {
            swaps: true,
            price_sats: Some(PRICE),
            address: Some("bchreg:qqenxvenxvenxvenxvenxvenxvenxvenxvdyxn9v4m".to_string()),
            room: 100,
            paid_room: 50,
            under_way: 0,
            lost: 0,
            paid_mined: 0,
            income_sats: 0,
        }
    );
    pool.swap(peers[0], &payload(1), 1);
    let status = pool.relaying();
    assert_eq!((status.room, status.under_way), (99, 1));
    assert_eq!(status.paid_room, 50);
}

/// A payload that paid the peer that asked for it, and the message with which
/// this node answers when the pool asks `pool_bar` of it.
fn answered_at(pool_bar: u64) -> (Payload, PeerId, Vec<Action>) {
    let (mut pool, peers) = relayer(100, 1);
    let payload = payload(1);
    pool.swap(peers[0], &payload, 1);
    pool.checks(peers[0], &payload);
    let accepted = Accepted {
        pool_bar,
        ..accepted(&payload, 5_000)
    };
    let actions = pool.settle(&payload, Fate::Accepted(accepted));
    (payload, peers[0], actions)
}

#[test]
fn a_payload_at_the_pools_bar_is_announced_for_another() {
    let (_, peer, actions) = answered_at(5_000);
    let announced =
        matches!(&actions[..], [Action::Send(to, OutOfBandMessage::Notes(_))] if *to == peer);
    assert!(announced, "{actions:?}");
}

/// This node takes it and mines it, and most others would not: it is for the
/// next miner to announce, or for none.
#[test]
fn a_payload_a_satoshi_under_the_pools_bar_is_declined() {
    let (payload, peer, actions) = answered_at(5_001);
    assert_eq!(actions, vec![declined(peer, &payload)]);
}

#[test]
fn a_node_that_asks_no_price_has_no_room_for_pay() {
    let (mut pool, _) = relayer(100, 0);
    let mut offer = pool.book.settings.offer.clone();
    offer.price = None;
    pool.book.settings.offer = offer;
    pool.book.set_peer_id(PeerId::random());
    let status = pool.relaying();
    assert_eq!((status.room, status.paid_room), (100, 0));
}

/// A wallet-signed request is checked like a share-key request, and this
/// node announces the payload with its own note.
#[test]
fn a_wallet_signed_request_is_announced_for_another_miner() {
    let (mut pool, peers) = relayer(100, 2);
    let payload = payload(1);
    let request = wallet_ticket(asked(&payload), Purpose::Swap, 1);
    assert_eq!(
        pool.tell(peers[0], OutOfBandMessage::Swap(request)),
        vec![ask(peers[0], &payload, 0)]
    );
    pool.checks(peers[0], &payload);
    let actions = pool.accept(&payload, 5_000);
    let notes = pool.book.shelf.notes(10);
    assert_eq!(notes[0].key_hash(), hash_of(9));
    assert_eq!(
        told(actions, &OutOfBandMessage::Notes(notes)),
        sorted(&peers)
    );
    assert_eq!((pool.left(1), pool.left(9)), (200, 200));
}

/// A wallet-signed note is declined as a request, and the peer is not shamed
/// for a misfiled note.
#[test]
fn a_wallet_note_is_no_request() {
    let (mut pool, peers) = relayer(100, 1);
    let payload = payload(1);
    let note = wallet_ticket(claim(&payload, 5_000), Purpose::Note, 1);
    assert_eq!(
        pool.tell(peers[0], OutOfBandMessage::Swap(note)),
        vec![declined(peers[0], &payload)]
    );
    assert!(pool.book.peers.contains_key(&peers[0]));
}
