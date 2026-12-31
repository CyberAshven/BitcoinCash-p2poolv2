// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The sender's side: what a node has other miners announce.

use super::super::private::{
    DECLINED_SPAN, MAX_ERRANDS, MAX_TOLD, RELAYER_DEADLINE, REQUEST_BLOCKS, SILENT_SPAN,
    STOPPED_SPAN,
};
use super::*;
use crate::out_of_band::notes::{ErrandState, ErrandStatus, RelayerStatus};
use crate::out_of_band::offer::Price;
use crate::out_of_band::service::Quote;
use bitcoin::{Amount, PubkeyHash, TxOut};

/// What every payload of these tests pays its miner.
const FEE: u64 = 5_000;

/// The least fee the service takes one for.
const BAR: u64 = 1_500;

/// How long it looked at one, in milliseconds.
const CHECK_MS: u64 = 40;

/// What a relayer asks for a payload.
const PRICE: u64 = 20_000;

const MOMENT: Duration = Duration::from_millis(1);

/// The offer to announce for anyone with work.
fn swaps() -> Offer {
    Offer {
        swaps: true,
        price: None,
    }
}

/// The offer to announce what pays [`PRICE`].
fn for_pay() -> Offer {
    Offer {
        swaps: false,
        price: Some(Price {
            sats: PRICE,
            script: price_script(),
        }),
    }
}

fn price_script() -> ScriptBuf {
    ScriptBuf::new_p2pkh(&PubkeyHash::from_byte_array([0x33; 20]))
}

/// A payload that pays a relayer `sats`.
fn paying(sats: u64) -> Payload {
    let mut transaction = tx_with(&[coin(1, 0)], &ScriptBuf::new(), &[1_000], 1_000);
    transaction.output.push(TxOut {
        value: Amount::from_sat(sats),
        script_pubkey: price_script(),
    });
    Payload::from_transactions(vec![transaction]).unwrap()
}

/// What the service finds of `payload` when it pays `fee`.
fn quote(payload: &Payload, fee: u64) -> Quote {
    Quote {
        id: payload.id(),
        txids: payload.txids().to_vec(),
        size: payload.size(),
        fee,
        check_ms: CHECK_MS,
        bar: BAR,
        envelope_bar: 2 * BAR,
        envelope_burn: BAR,
    }
}

/// A book, and for each of `signers` a peer that announces for others with
/// that key.
fn sender(signers: &[u8]) -> (Pool, Vec<PeerId>) {
    let mut pool = Pool::new();
    let peers = pool.peers(signers.len());
    for (peer, signer) in peers.iter().zip(signers) {
        assert_eq!(pool.offer(*peer, *signer, swaps()), Vec::new());
    }
    (pool, peers)
}

/// `actions` without the questions for notes, which time alone brings.
fn news(mut actions: Vec<Action>) -> Vec<Action> {
    actions.retain(|action| !matches!(action, Action::Send(_, OutOfBandMessage::GetNotes)));
    actions
}

/// The peer that `actions` ask to announce a payload, and do nothing else.
fn asked_peer(actions: Vec<Action>) -> PeerId {
    match &actions[..] {
        [Action::Send(peer, OutOfBandMessage::Swap(_) | OutOfBandMessage::Relay(_))] => *peer,
        _ => panic!("{actions:?}"),
    }
}

fn stopped(reason: &str) -> Option<ErrandState> {
    Some(ErrandState::Stopped {
        reason: reason.to_string(),
    })
}

impl Pool {
    /// `peer` tells what it does for others with the key of `signer`.
    fn offer(&mut self, peer: PeerId, signer: u8, offer: Offer) -> Vec<Action> {
        let offer = offer.sign(&key(signer), settings().genesis, &peer).unwrap();
        self.tell(peer, OutOfBandMessage::Offer(offer))
    }

    /// The service answers what `payload` pays.
    fn quoted(&mut self, payload: &Payload, quoted: Result<Quote, Refused>) -> Vec<Action> {
        self.book.on_quote(payload.id(), quoted, self.now);
        news(self.actions())
    }

    /// It pays [`FEE`]. Returns the peer asked to announce it.
    fn asked_after_quote(&mut self, payload: &Payload) -> PeerId {
        asked_peer(self.quoted(payload, Ok(quote(payload, FEE))))
    }

    /// The operator has another miner announce `payload`. Returns the peer
    /// that was asked.
    fn send_private(&mut self, payload: &Payload) -> PeerId {
        let (actions, _answer) = self.submit(payload, Announce::Private);
        assert_eq!(news(actions), vec![Action::Quote(payload.clone())]);
        self.asked_after_quote(payload)
    }

    fn decline(&mut self, peer: PeerId, payload: &Payload) -> Vec<Action> {
        news(self.tell(peer, OutOfBandMessage::Declined(payload.id())))
    }

    /// Every miner that is asked to announce `payload` declines, `first` to
    /// begin with. Returns how many were asked.
    fn everyone_declines(&mut self, payload: &Payload, first: PeerId) -> usize {
        let (mut asked, mut count) = (first, 1);
        while !self.decline(asked, payload).is_empty() {
            asked = self.asked_after_quote(payload);
            count += 1;
        }
        count
    }

    /// What there is to do `span` later.
    fn later(&mut self, span: Duration) -> Vec<Action> {
        self.now += span;
        news(self.actions())
    }

    fn errands(&mut self) -> Vec<ErrandStatus> {
        self.book.status(self.now).sent_through_relayers
    }

    /// How far the only payload sent out has come.
    fn errand(&mut self) -> Option<ErrandState> {
        let mut errands = self.errands();
        assert!(errands.len() <= 1, "{errands:?}");
        errands.pop().map(|errand| errand.state)
    }

    /// Whether `peer` may fetch `payload` from this node.
    fn serves(&self, peer: &PeerId, payload: &Payload) -> bool {
        self.book.shelf.chunk(peer, &payload.id(), 0).is_some()
    }
}

/// One miner alone learns of the payload. Once it announced it, this node
/// treats it like any other payload of the pool.
#[test]
fn a_payload_goes_to_one_other_miner() {
    let (mut pool, relayers) = sender(&[1, 2]);
    let watcher = pool.peers(1)[0];
    let payload = payload(1);
    // The service looks at it without holding it.
    let (actions, mut answer) = pool.submit(&payload, Announce::Private);
    assert_eq!(actions, vec![Action::Quote(payload.clone())]);
    assert!(answer.try_recv().is_err());
    assert_eq!(pool.errand(), Some(ErrandState::Quoting));

    let actions = pool.quoted(&payload, Ok(quote(&payload, FEE)));
    let [Action::Send(relayer, OutOfBandMessage::Swap(request))] = &actions[..] else {
        panic!("{actions:?}");
    };
    let expected = Claim {
        id: payload.id(),
        fee: FEE,
        size: payload.size() as u32,
        expiry: NEXT - 1 + REQUEST_BLOCKS,
    };
    assert_eq!((request.claim, request.purpose), (expected, Purpose::Swap));
    assert_eq!(request.key_hash(), hash_of(9));
    assert!(request.is_signed(settings().network, settings().genesis));
    let submitted = answer.try_recv().unwrap().unwrap();
    assert_eq!(submitted.accepted.placed, Placed::WithRelayer);
    assert_eq!(
        (submitted.accepted.fee, submitted.not_announced),
        (FEE, None)
    );

    for peer in relayers.iter().chain([&watcher]) {
        assert_eq!(pool.serves(peer, &payload), peer == relayer);
    }
    assert_eq!(pool.book.shelf.notes(10), Vec::new());
    assert!(pool.book.entries.is_empty());
    let signer = if *relayer == relayers[0] { 1 } else { 2 };
    let key_hash = hex::encode(hash_of(signer));
    let status = pool.errands();
    assert_eq!(
        status,
        vec![ErrandStatus {
            id: payload.id(),
            size: payload.size(),
            fee: Some(FEE),
            state: ErrandState::Asked {
                relayer: key_hash.clone()
            },
            told: vec![key_hash],
        }]
    );

    // Its check begins as late as that of a node that never saw it ends.
    let note = note(&payload, signer, FEE);
    assert_eq!(pool.note(watcher, &note), vec![ask(watcher, &payload, 0)]);
    let check = Action::Check {
        payload: payload.clone(),
        route: Route::Note,
        claim: Some(note.claim),
        is_for_pool: false,
        after: Duration::from_millis(CHECK_MS),
    };
    assert_eq!(pool.serve(watcher, &payload, 0), vec![check]);
    let actions = pool.accept(&payload, FEE);
    let message = OutOfBandMessage::Notes(vec![note.clone()]);
    assert_eq!(told(actions, &message), sorted(&relayers));
    let expiry = note.claim.expiry;
    assert_eq!(pool.errand(), Some(ErrandState::Announced { expiry }));
    assert!(relayers.iter().all(|peer| pool.serves(peer, &payload)));
    pool.settle(&payload, MINED);
    assert_eq!(pool.errand(), None);
}

/// Without a miner that takes it the payload waits. What it pays is worked
/// out again in each block, once there is one.
#[test]
fn a_payload_waits_for_another_miner() {
    for is_next_block in [false, true] {
        let mut pool = Pool::new();
        let peer = pool.peers(1)[0];
        let payload = payload(1);
        let (_, mut answer) = pool.submit(&payload, Announce::Private);
        let quote = quote(&payload, FEE);
        assert_eq!(pool.quoted(&payload, Ok(quote.clone())), Vec::new());
        assert!(answer.try_recv().unwrap().is_ok());
        assert_eq!(pool.errand(), Some(ErrandState::Waiting));
        assert!(pool.book.shelf.is_empty());
        if is_next_block {
            assert_eq!(pool.on_block(NEXT + 1, Vec::new()), Vec::new());
            let actions = pool.offer(peer, 1, swaps());
            assert_eq!(actions, vec![Action::Quote(payload.clone())]);
            // Once for each block.
            assert_eq!(pool.actions(), Vec::new());
            assert_eq!(pool.asked_after_quote(&payload), peer);
        } else {
            assert_eq!(asked_peer(pool.offer(peer, 1, swaps())), peer);
        }
    }
}

/// What the look at a payload in a later block means for it.
#[test]
fn a_payload_is_looked_at_again_before_a_miner_is_asked() {
    let no_verdict = Refused::NoVerdict {
        reason: String::new(),
        kept: false,
    };
    let payload = payload(1);
    let poor = Refused::UnderBar {
        fee: BAR - 1,
        bar: BAR,
    };
    for (quoted, state) in [
        (Err(already_public(None)), None),
        (Err(no_verdict), Some(ErrandState::Waiting)),
        (Err(lost_race()), stopped(&lost_race().to_string())),
        (Ok(quote(&payload, BAR - 1)), stopped(&poor.to_string())),
    ] {
        let mut pool = Pool::new();
        let peer = pool.peers(1)[0];
        pool.submit(&payload, Announce::Private);
        pool.quoted(&payload, Ok(quote(&payload, FEE)));
        pool.on_block(NEXT + 1, Vec::new());
        pool.offer(peer, 1, swaps());
        assert_eq!(pool.quoted(&payload, quoted), Vec::new());
        assert_eq!(pool.errand(), state);
        assert!(pool.book.shelf.is_empty());
    }
}

/// A miner that declined is asked again after an hour.
#[test]
fn a_miner_that_declines_is_followed_by_the_next() {
    let (mut pool, peers) = sender(&[1, 2]);
    let payload = payload(1);
    let first = pool.send_private(&payload);
    let second = *peers.iter().find(|peer| **peer != first).unwrap();
    // Only the one that was asked can decline.
    assert_eq!(pool.decline(second, &payload), Vec::new());
    assert!(pool.serves(&first, &payload));
    let look = vec![Action::Quote(payload.clone())];
    assert_eq!(pool.decline(first, &payload), look);
    assert!(pool.book.shelf.is_empty());
    assert_eq!(pool.asked_after_quote(&payload), second);
    assert_eq!(pool.decline(second, &payload), Vec::new());
    assert_eq!(pool.errand(), Some(ErrandState::Waiting));
    assert_eq!(pool.later(DECLINED_SPAN - MOMENT), Vec::new());
    assert_eq!(pool.later(MOMENT), look);
    assert!(peers.contains(&pool.asked_after_quote(&payload)));
    assert_eq!(pool.errands()[0].told.len(), 2);
}

/// A miner has five minutes and what the size adds. One that announced
/// nothing by then is not asked for a day.
#[test]
fn a_silent_miner_is_followed_by_the_next() {
    for (size, seconds) in [(1_000, 1), (100_000, 4)] {
        let (mut pool, _) = sender(&[1, 2]);
        let payload = payload_of(1, size);
        let look = vec![Action::Quote(payload.clone())];
        let span = RELAYER_DEADLINE + Duration::from_secs(seconds);
        let first = pool.send_private(&payload);
        assert_eq!(pool.later(span - MOMENT), Vec::new());
        assert_eq!(pool.later(MOMENT), look);
        let second = pool.asked_after_quote(&payload);
        assert_ne!(first, second);
        pool.decline(second, &payload);
        // An hour later it is the second's turn again.
        assert_eq!(pool.later(DECLINED_SPAN), look);
        assert_eq!(pool.asked_after_quote(&payload), second);
        assert_eq!(pool.later(span), Vec::new());
        let rest = SILENT_SPAN - DECLINED_SPAN - span;
        assert_eq!(pool.later(rest - MOMENT), Vec::new());
        assert_eq!(pool.later(MOMENT), look);
        assert_eq!(pool.asked_after_quote(&payload), first);
    }
}

/// A miner whose note came did its part, though no peer delivered the
/// payload here. It is asked again, before another learns of it.
#[test]
fn a_miner_whose_note_came_is_asked_again() {
    let (mut pool, _) = sender(&[1, 2]);
    let watcher = pool.peers(1)[0];
    let payload = payload(1);
    let first = pool.send_private(&payload);
    let is_first = pool.errands()[0].told[0] == hex::encode(hash_of(1));
    let signer = if is_first { 1 } else { 2 };
    pool.note(watcher, &note(&payload, signer, FEE));
    pool.tell(watcher, OutOfBandMessage::NotFound(payload.id()));
    assert!(pool.book.entries.is_empty());
    let span = RELAYER_DEADLINE + Duration::from_secs(1);
    assert_eq!(pool.later(span), vec![Action::Quote(payload.clone())]);
    assert_eq!(pool.asked_after_quote(&payload), first);
}

/// A second time is no accident: the next miner is asked, and this one is
/// left alone for a day.
#[test]
fn a_miner_whose_note_came_twice_without_the_payload_is_followed_by_the_next() {
    let (mut pool, peers) = sender(&[1, 2]);
    let watcher = pool.peers(1)[0];
    let payload = payload(1);
    let first = pool.send_private(&payload);
    let signer = if first == peers[0] { 1 } else { 2 };
    let note = note(&payload, signer, FEE);
    let span = RELAYER_DEADLINE + Duration::from_secs(1);
    let asked = [0, 1].map(|_| {
        pool.note(watcher, &note);
        pool.tell(watcher, OutOfBandMessage::NotFound(payload.id()));
        assert_eq!(pool.later(span), vec![Action::Quote(payload.clone())]);
        pool.asked_after_quote(&payload)
    });
    assert_eq!((asked[0], asked[1] == first), (first, false));
}

/// A payload the only other miner announced as this node asked, and `refused`
/// here: once more after the next block, if it may have come too early.
fn announced_and_refused(refused: &Refused) -> (Pool, PeerId, Payload) {
    let (mut pool, peers) = sender(&[1]);
    let payload = payload(1);
    pool.send_private(&payload);
    pool.note(peers[0], &note(&payload, 1, FEE));
    pool.serve(peers[0], &payload, 0);
    pool.refuse(&payload, refused.clone());
    if !pool.on_block(NEXT + 1, Vec::new()).is_empty() {
        pool.refuse(&payload, refused.clone());
    }
    (pool, peers[0], payload)
}

/// The pool has it all the same.
#[test]
fn a_miner_does_not_pay_for_a_payload_this_node_cannot_hold() {
    let held = Refused::Held(String::new());
    let (mut pool, relayer, payload) = announced_and_refused(&held);
    assert_eq!(pool.left(1), 200);
    let expiry = NEXT + 100;
    assert_eq!(pool.errand(), Some(ErrandState::Announced { expiry }));
    assert!(!pool.serves(&relayer, &payload));
}

#[test]
fn a_miner_does_not_pay_for_a_payload_under_this_nodes_bar() {
    let (mut pool, ..) = announced_and_refused(&under_bar());
    assert_eq!(pool.left(1), 200);
    let expiry = NEXT + 100;
    assert_eq!(pool.errand(), Some(ErrandState::Announced { expiry }));
}

/// It needs no miner any more.
#[test]
fn a_miner_does_not_pay_for_a_payload_that_became_public() {
    let (mut pool, ..) = announced_and_refused(&already_public(None));
    assert_eq!(pool.left(1), 200);
    assert_eq!(pool.errand(), None);
}

/// It was this node that asked for it.
#[test]
fn a_miner_does_not_pay_for_a_payload_whose_coin_was_spent() {
    let (mut pool, ..) = announced_and_refused(&lost_race());
    assert_eq!(pool.left(1), 200);
    assert_eq!(pool.errand(), stopped(&lost_race().to_string()));
}

/// The note is the miner's own, and says more than the payload pays.
#[test]
fn a_miner_that_announces_with_a_false_note_is_paused() {
    let (mut pool, ..) = announced_and_refused(&Refused::FalseClaim(String::new()));
    assert_eq!(pool.left(1), 0);
}

/// Three miners learn of a payload at most, however often it is sent.
#[test]
fn three_miners_learn_of_a_payload() {
    let (mut pool, _) = sender(&[1, 2, 3, 4]);
    let payload = payload(1);
    let look = vec![Action::Quote(payload.clone())];
    let mut asked = vec![pool.send_private(&payload)];
    while asked.len() < MAX_TOLD {
        assert_eq!(pool.decline(asked[asked.len() - 1], &payload), look);
        asked.push(pool.asked_after_quote(&payload));
    }
    assert_eq!(pool.decline(asked[MAX_TOLD - 1], &payload), Vec::new());
    let reason = "as many relayers as may know of it did not announce it";
    assert_eq!(pool.errand(), stopped(reason));
    assert_eq!(
        sorted(&asked)
            .windows(2)
            .filter(|two| two[0] == two[1])
            .count(),
        0
    );

    let (actions, _answer) = pool.submit(&payload, Announce::Private);
    assert_eq!(actions, look);
    assert_eq!(pool.quoted(&payload, Ok(quote(&payload, FEE))), Vec::new());
    // The look at it still holds, since no block came.
    let again = asked_peer(pool.later(DECLINED_SPAN));
    assert!(asked.contains(&again));
    assert_eq!(pool.errands()[0].told.len(), MAX_TOLD);
}

/// The miners asked against a request want no pay, and those that do are
/// others.
#[test]
fn three_more_miners_learn_of_a_payload_that_pays_after_all() {
    let (mut pool, _) = sender(&[1, 2, 3, 4]);
    let payees = pool.peers(4);
    for (peer, signer) in payees.iter().zip(5..) {
        pool.offer(*peer, signer, for_pay());
    }
    let payload = paying(PRICE);
    let first = pool.send_private(&payload);
    assert_eq!(pool.everyone_declines(&payload, first), MAX_TOLD);
    let (_, _answer) = pool.submit(&payload, Announce::Paid);
    let first = pool.asked_after_quote(&payload);
    assert_eq!(pool.everyone_declines(&payload, first), MAX_TOLD);
    assert_eq!(pool.errands()[0].told.len(), 2 * MAX_TOLD);
}

#[test]
fn a_payload_sent_against_a_request_again_goes_to_no_fourth_miner() {
    let (mut pool, _) = sender(&[1, 2, 3, 4]);
    let payee = pool.peers(1)[0];
    pool.offer(payee, 5, for_pay());
    let payload = paying(PRICE);
    let first = pool.send_private(&payload);
    pool.everyone_declines(&payload, first);
    let (_, _paid) = pool.submit(&payload, Announce::Paid);
    assert_eq!(pool.asked_after_quote(&payload), payee);
    pool.decline(payee, &payload);
    let (_, _again) = pool.submit(&payload, Announce::Private);
    assert_eq!(pool.quoted(&payload, Ok(quote(&payload, FEE))), Vec::new());
    assert_eq!(pool.errand(), Some(ErrandState::Waiting));
    assert_eq!(pool.errands()[0].told.len(), MAX_TOLD + 1);
}

/// One that came to nothing is shown for a day.
#[test]
fn a_payload_that_came_to_nothing_is_shown_for_a_day() {
    let (mut pool, _) = sender(&[1]);
    let payload = payload(1);
    pool.send_private(&payload);
    pool.settle(&payload, Fate::LostRace);
    let state = stopped("a coin it spends was spent first");
    assert_eq!(pool.errand(), state);
    assert!(pool.book.shelf.is_empty());
    assert_eq!(pool.later(STOPPED_SPAN - MOMENT), Vec::new());
    assert_eq!(pool.errand(), state);
    pool.later(MOMENT);
    assert_eq!(pool.errand(), None);
}

/// Who is asked: another miner that takes swaps and whose notes the pool
/// still listens to.
#[test]
fn only_a_miner_with_work_is_asked() {
    type Change = fn(&mut Pool);
    let cases: [(&str, u8, Offer, Change, bool); 6] = [
        ("a miner", 1, swaps(), |_| {}, true),
        ("this node's own key", 9, swaps(), |_| {}, false),
        ("a key without work", 10, swaps(), |_| {}, false),
        ("one that wants pay", 1, for_pay(), |_| {}, false),
        (
            "a key with nothing left",
            1,
            swaps(),
            |pool| {
                for _ in 0..200 {
                    pool.book.ledger.lost(&hash_of(1), pool.now);
                }
            },
            false,
        ),
        (
            "a paused key",
            1,
            swaps(),
            |pool| pool.book.ledger.false_claim(&hash_of(1), pool.now),
            false,
        ),
    ];
    for (name, signer, offer, change, is_asked) in cases {
        let mut pool = Pool::new();
        let peer = pool.peers(1)[0];
        pool.offer(peer, signer, offer);
        change(&mut pool);
        let payload = payload(1);
        pool.submit(&payload, Announce::Private);
        let actions = pool.quoted(&payload, Ok(quote(&payload, FEE)));
        assert_eq!(actions.len(), usize::from(is_asked), "{name}");
    }
}

/// Anyone can dial this node, so a miner it dialed itself comes first,
/// however little work it has.
#[test]
fn a_miner_this_node_dialed_is_asked_first() {
    let work = [(1, 1), (2, 1_000_000), (9, 100)];
    let mut pool = Pool::with_work(work.map(|(seed, worth)| (hash_of(seed), worth)).into());
    let (dialed, other) = (PeerId::random(), pool.peers(1)[0]);
    pool.book.on_peer_joined(dialed, true, pool.now);
    pool.actions();
    pool.offer(other, 2, swaps());
    pool.offer(dialed, 1, swaps());
    assert_eq!(pool.send_private(&payload(1)), dialed);
}

/// Each week has its miner, drawn with the odds the work of each gives it:
/// it learns of everything this node sends, and no other learns anything.
#[test]
fn each_week_has_its_miner() {
    const WEEKS: u32 = 400;
    const BLOCKS: u32 = 7 * 24 * 60;
    let work = [(1, 300), (2, 100), (9, 100)];
    let mut pool = Pool::with_work(work.map(|(seed, worth)| (hash_of(seed), worth)).into());
    let peers = pool.peers(2);
    pool.offer(peers[0], 1, swaps());
    pool.offer(peers[1], 2, swaps());
    let mut first = 0;
    for week in 1..=WEEKS {
        let blocks = [week * BLOCKS, week * BLOCKS + BLOCKS - 1];
        let asked = blocks.map(|height| {
            pool.on_block(height, Vec::new());
            let payload = small(height);
            let peer = pool.send_private(&payload);
            pool.settle(&payload, MINED);
            peer
        });
        assert_eq!(asked[0], asked[1]);
        first += u32::from(asked[0] == peers[0]);
    }
    // Three of four, give or take five standard deviations.
    assert!(first.abs_diff(WEEKS * 3 / 4) < 44, "{first}");
}

/// The draw hangs on the key alone, so a restart asks no other miner.
#[test]
fn a_restart_asks_the_same_miner() {
    let asked = [0, 1].map(|_| {
        let (mut pool, _) = sender(&[1, 2, 3, 4, 5, 6, 7, 8]);
        pool.send_private(&payload(1));
        pool.errands()[0].told.clone()
    });
    assert_eq!(asked[0], asked[1]);
}

/// What the service does not take, or finds too poor, goes to no one: to the
/// satoshi.
#[test]
fn a_payload_that_is_refused_goes_to_no_one() {
    let payload = payload(1);
    let poor = Refused::UnderBar {
        fee: BAR - 1,
        bar: BAR,
    };
    let no_verdict = Refused::NoVerdict {
        reason: String::new(),
        kept: false,
    };
    for (quoted, refused) in [
        (Ok(quote(&payload, BAR)), None),
        (Ok(quote(&payload, BAR - 1)), Some(poor)),
        (Err(lost_race()), Some(lost_race())),
        (Err(no_verdict.clone()), Some(no_verdict)),
    ] {
        let (mut pool, _) = sender(&[1]);
        let (_, mut answer) = pool.submit(&payload, Announce::Private);
        let actions = pool.quoted(&payload, quoted);
        let is_refused = refused.is_some();
        assert_eq!(answer.try_recv().unwrap().err(), refused);
        assert_eq!(actions.is_empty(), is_refused);
        assert_eq!(pool.errands().is_empty(), is_refused);
        assert_eq!(pool.book.shelf.is_empty(), is_refused);
    }
}

/// Without a key that other nodes listen to no request can be signed.
#[test]
fn a_request_needs_a_key_with_something_left() {
    type Change = fn(&mut Pool);
    let changes: [Change; 3] = [
        |pool| pool.book.key = None,
        |pool| pool.book.ledger.false_claim(&hash_of(9), pool.now),
        |pool| pool.book.work = ShareWork::of(vec![(hash_of(1), 100)]),
    ];
    for change in changes {
        let (mut pool, _) = sender(&[1]);
        change(&mut pool);
        let (actions, mut answer) = pool.submit(&payload(1), Announce::Private);
        assert_eq!(actions, Vec::new());
        let refused = answer.try_recv().unwrap().unwrap_err();
        assert!(matches!(refused, Refused::NotRelayed(_)), "{refused:?}");
        assert_eq!(pool.errand(), None);
    }
}

/// A request signed elsewhere is sent as it is, to a miner that did not sign
/// it.
#[test]
fn a_request_signed_elsewhere_is_sent_as_it_is() {
    let sign = |claim: Claim, signer: u8| {
        claim
            .sign(
                Purpose::Swap,
                &key(signer),
                settings().network,
                settings().genesis,
            )
            .unwrap()
    };
    let payload = payload(1);
    let request = sign(claim(&payload, FEE), 1);
    let (mut pool, peers) = sender(&[1, 2]);
    pool.book.key = None;
    let (actions, mut answer) = pool.submit(&payload, Announce::With(request.clone()));
    assert_eq!(actions, vec![Action::Quote(payload.clone())]);
    let actions = pool.quoted(&payload, Ok(quote(&payload, FEE)));
    let expected = Action::Send(peers[1], OutOfBandMessage::Swap(request.clone()));
    assert_eq!(actions, vec![expected]);
    assert!(answer.try_recv().unwrap().is_ok());

    // It says more than the payload pays, to the satoshi.
    let (mut pool, _) = sender(&[1, 2]);
    let (_, mut answer) = pool.submit(&payload, Announce::With(request.clone()));
    pool.quoted(&payload, Ok(quote(&payload, FEE - 1)));
    let refused = answer.try_recv().unwrap().unwrap_err();
    assert!(matches!(refused, Refused::FalseClaim(_)), "{refused:?}");

    // It names another payload, or has expired.
    let other = sign(claim(&small(1), FEE), 1);
    let late = Claim {
        expiry: NEXT - 1,
        ..claim(&payload, FEE)
    };
    for request in [other, sign(late, 1)] {
        let (mut pool, _) = sender(&[1, 2]);
        let (actions, mut answer) = pool.submit(&payload, Announce::With(request));
        assert_eq!(actions, Vec::new());
        assert!(answer.try_recv().unwrap().is_err());
    }

    // It ends while it waits for a miner.
    let mut pool = Pool::new();
    let peer = pool.peers(1)[0];
    let expiry = request.claim.expiry;
    pool.submit(&payload, Announce::With(request));
    pool.quoted(&payload, Ok(quote(&payload, FEE)));
    pool.on_block(expiry + 1, Vec::new());
    pool.offer(peer, 2, swaps());
    assert_eq!(pool.quoted(&payload, Ok(quote(&payload, FEE))), Vec::new());
    assert_eq!(
        pool.errand(),
        stopped("the request signed for it has expired")
    );
}

/// A payload that pays a miner goes to one whose price it meets, to the
/// satoshi, and needs no key.
#[test]
fn a_payload_that_pays_goes_to_a_miner_whose_price_it_meets() {
    for (sats, is_sent) in [(PRICE, true), (PRICE - 1, false)] {
        let (mut pool, _) = sender(&[1]);
        pool.book.key = None;
        let peer = pool.peers(1)[0];
        pool.offer(peer, 2, for_pay());
        let payload = paying(sats);
        let (actions, mut answer) = pool.submit(&payload, Announce::Paid);
        if !is_sent {
            assert_eq!(actions, Vec::new());
            let refused = answer.try_recv().unwrap().unwrap_err();
            assert!(matches!(refused, Refused::NotRelayed(_)), "{refused:?}");
            continue;
        }
        assert_eq!(actions, vec![Action::Quote(payload.clone())]);
        let claim = Claim {
            expiry: NEXT - 1 + REQUEST_BLOCKS,
            ..claim(&payload, FEE)
        };
        assert_eq!(
            pool.quoted(&payload, Ok(quote(&payload, FEE))),
            vec![Action::Send(peer, OutOfBandMessage::Relay(claim))]
        );
        assert!(pool.serves(&peer, &payload));
    }
}

/// The pool takes no more notes from it, so it could do nothing for its price.
#[test]
fn a_miner_with_nothing_left_is_not_paid() {
    let mut pool = Pool::new();
    let peer = pool.peers(1)[0];
    pool.offer(peer, 2, for_pay());
    for _ in 0..200 {
        pool.book.ledger.lost(&hash_of(2), pool.now);
    }
    let (actions, mut answer) = pool.submit(&paying(PRICE), Announce::Paid);
    assert_eq!(actions, Vec::new());
    let nobody = "it pays the price of no connected miner that takes one now";
    assert_eq!(
        answer.try_recv().unwrap(),
        Err(Refused::NotRelayed(nobody.to_string()))
    );
}

/// What other miners announce for this node is held in memory: a hundred
/// payloads at most, and no more bytes than the largest payload has.
#[test]
fn what_is_sent_out_is_bounded() {
    let send = |pool: &mut Pool, payload: &Payload| {
        let (actions, mut answer) = pool.submit(payload, Announce::Private);
        match answer.try_recv() {
            Ok(outcome) => {
                assert!(matches!(outcome, Err(Refused::NotRelayed(_))));
                assert_eq!(actions, Vec::new());
                false
            }
            Err(_) => true,
        }
    };
    let mut pool = Pool::new();
    for index in 0..MAX_ERRANDS as u32 {
        assert!(send(&mut pool, &small(index)));
    }
    let next = small(MAX_ERRANDS as u32);
    assert!(!send(&mut pool, &next));
    // One that came to nothing makes room.
    pool.settle(&small(7), Fate::LostRace);
    assert_eq!(pool.errands().len(), MAX_ERRANDS);
    assert!(send(&mut pool, &next));
    assert!(
        pool.errands()
            .iter()
            .all(|errand| errand.id != small(7).id())
    );

    let payloads = [payload_of(1, 60_000), payload_of(2, 50_000)];
    let both = payloads[0].size() + payloads[1].size();
    for (max_bytes, has_room) in [(both, true), (both - 1, false)] {
        let mut pool = Pool::new();
        pool.book.settings.max_payload_bytes = max_bytes;
        assert!(send(&mut pool, &payloads[0]));
        assert_eq!(send(&mut pool, &payloads[1]), has_room);
    }
}

/// Sent twice, the payload is sent out once, and both callers are answered.
#[test]
fn a_payload_sent_twice_is_sent_out_once() {
    let (mut pool, _) = sender(&[1]);
    let payload = payload(1);
    let (_, mut first) = pool.submit(&payload, Announce::Private);
    let (actions, mut second) = pool.submit(&payload, Announce::Private);
    assert_eq!(actions, Vec::new());
    pool.asked_after_quote(&payload);
    let (actions, mut third) = pool.submit(&payload, Announce::Private);
    assert_eq!(actions, Vec::new());
    let answers = [&mut first, &mut second, &mut third].map(|answer| answer.try_recv().unwrap());
    assert!(
        answers
            .iter()
            .all(|answer| *answer == answers[0] && answer.is_ok())
    );
    assert_eq!(pool.errands().len(), 1);
}

/// A payload this node announces itself needs no other miner, whichever was
/// asked for first.
#[test]
fn a_payload_this_node_announces_goes_to_no_other_miner() {
    let payload = payload(1);
    let (mut pool, _) = sender(&[1]);
    let relayer = pool.send_private(&payload);
    let given = note(&payload, 2, FEE);
    let (actions, _answer) = pool.submit(&payload, Announce::With(given.clone()));
    let expected = check_for_pool(&payload, Route::Local, Some(given.claim));
    assert_eq!(actions, vec![expected]);
    assert_eq!(pool.errand(), None);
    assert!(!pool.serves(&relayer, &payload));

    pool.accept(&payload, FEE);
    let (actions, mut answer) = pool.submit(&payload, Announce::Private);
    assert_eq!(actions, Vec::new());
    let submitted = answer.try_recv().unwrap().unwrap();
    assert_eq!(submitted.accepted.placed, Placed::Held);
    assert_eq!(pool.errand(), None);
}

/// A payload whose note ended before a block took it is announced again, by
/// the miner that knows of it.
#[test]
fn a_payload_whose_note_ended_is_sent_again() {
    let (mut pool, _) = sender(&[1, 2, 3, 4, 5, 6, 7, 8]);
    let watcher = pool.peers(1)[0];
    let payload = payload(1);
    let relayer = pool.send_private(&payload);
    let told = pool.errands()[0].told.clone();
    let signer = (1..=8).find(|seed| hex::encode(hash_of(*seed)) == told[0]);
    let note = note(&payload, signer.unwrap(), FEE);
    pool.note(watcher, &note);
    pool.serve(watcher, &payload, 0);
    pool.accept(&payload, FEE);
    let expiry = note.claim.expiry;
    assert_eq!(pool.on_block(expiry, Vec::new()), Vec::new());
    assert_eq!(pool.errand(), Some(ErrandState::Announced { expiry }));
    let actions = pool.on_block(expiry + 1, Vec::new());
    assert_eq!(actions, vec![Action::Quote(payload.clone())]);
    assert_eq!(pool.asked_after_quote(&payload), relayer);
    assert_eq!(pool.errands()[0].told, told);
}

/// What the peers do for others, most work first. A peer answers for its
/// own offer, and the last one it made counts.
#[test]
fn the_status_lists_the_miners_that_announce_for_others() {
    let work = [(1, 10), (2, 20), (9, 100)];
    let mut pool = Pool::with_work(work.map(|(seed, worth)| (hash_of(seed), worth)).into());
    let peers = pool.peers(3);
    pool.offer(peers[0], 1, swaps());
    pool.offer(peers[1], 2, for_pay());
    pool.offer(peers[2], 3, Offer::default());
    let miner = |signer: u8, worth: u64, price_sats: Option<u64>| RelayerStatus {
        key_hash: hex::encode(hash_of(signer)),
        worth,
        swaps: price_sats.is_none(),
        price_sats,
        address: price_sats
            .map(|_| "bchreg:qqenxvenxvenxvenxvenxvenxvenxvenxvdyxn9v4m".to_string()),
        price: price_sats.and_then(|_| for_pay().price),
    };
    let relayers = |pool: &mut Pool| pool.book.status(pool.now).relayers;
    let expected = vec![miner(2, 20, Some(PRICE)), miner(1, 10, None)];
    assert_eq!(relayers(&mut pool), expected);
    // It does nothing for others any more.
    pool.offer(peers[1], 2, Offer::default());
    assert_eq!(relayers(&mut pool), expected[1..]);
    // The offer of another node.
    let stolen = swaps()
        .sign(&key(1), settings().genesis, &peers[0])
        .unwrap();
    pool.tell(peers[2], OutOfBandMessage::Offer(stolen));
    assert!(!pool.book.peers.contains_key(&peers[2]));
    pool.book.on_peer_left(peers[0], pool.now);
    assert_eq!(relayers(&mut pool), Vec::new());
}

#[test]
fn the_status_does_not_list_this_nodes_relayer_key() {
    let (mut pool, _) = sender(&[9]);
    assert_eq!(pool.book.status(pool.now).relayers, Vec::new());
}

#[test]
fn the_status_lists_no_miner_without_work() {
    let (mut pool, _) = sender(&[10]);
    assert_eq!(pool.book.status(pool.now).relayers, Vec::new());
}

#[test]
fn the_status_lists_a_miner_that_declined_again_after_an_hour() {
    let (mut pool, _) = sender(&[1]);
    let payload = payload(1);
    let asked = pool.send_private(&payload);
    pool.decline(asked, &payload);
    pool.now += DECLINED_SPAN - MOMENT;
    assert_eq!(pool.book.status(pool.now).relayers, Vec::new());
    pool.now += MOMENT;
    assert_eq!(pool.book.status(pool.now).relayers.len(), 1);
}

/// A wallet-signed request sends a payload to another miner with no key on
/// this node, just like the share-key request.
#[test]
fn a_wallet_signed_request_goes_to_another_miner() {
    let (mut pool, relayers) = sender(&[1, 2]);
    let payload = payload(1);
    let expected = Claim {
        id: payload.id(),
        fee: FEE,
        size: payload.size() as u32,
        expiry: NEXT - 1 + REQUEST_BLOCKS,
    };
    let request = wallet_ticket(expected, Purpose::Swap, 7);
    let (actions, mut answer) = pool.submit(&payload, Announce::With(request.clone()));
    assert_eq!(actions, vec![Action::Quote(payload.clone())]);
    let actions = pool.quoted(&payload, Ok(quote(&payload, FEE)));
    let [Action::Send(relayer, OutOfBandMessage::Swap(sent))] = &actions[..] else {
        panic!("{actions:?}");
    };
    assert_eq!(*relayer, relayers[0]);
    assert_eq!(sent.purpose, Purpose::Swap);
    assert_eq!(sent.key_hash(), hash_of(7));
    assert!(sent.is_signed(settings().network, settings().genesis));
    assert_eq!(sent.claim, expected);
    let submitted = answer.try_recv().unwrap().unwrap();
    assert_eq!(submitted.accepted.placed, Placed::WithRelayer);
}
