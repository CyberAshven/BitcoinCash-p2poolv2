// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;
use crate::out_of_band::envelope;
use crate::out_of_band::ledger::LEDGER_SPAN;
use crate::out_of_band::payload::PayloadError;
use crate::out_of_band::service::Placed;
use crate::out_of_band::test_support::{coin, tx, tx_with};
use crate::out_of_band::voucher::ticket_text;
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use bitcoin::consensus::encode::serialize;
use bitcoin::hashes::Hash;
use bitcoin::secp256k1::{Message, Secp256k1, SecretKey};
use bitcoin::sign_message::{MessageSignature, signed_msg_hash};
use bitcoin::{CompactTarget, NetworkKind, PrivateKey, ScriptBuf};

mod look;
mod private;
mod relay;
mod visitor;
mod voucher;

/// The height of the next block in most tests.
const NEXT: u32 = 1_000;

/// Mined in the next block.
const MINED: Fate = Fate::Mined { height: NEXT };

/// The bar's settings make it the ordinary fee alone: one satoshi a byte.
fn settings() -> NotesSettings {
    NotesSettings {
        genesis: BlockHash::from_byte_array([0x11; 32]),
        bar: BarSettings {
            margin: 0.0,
            ..BarSettings::default()
        },
        envelope: EnvelopeSettings::default(),
        max_payload_bytes: 2_000_000,
        offer: Offer::default(),
        network: BitcoinCashNetwork::Regtest,
    }
}

fn key(seed: u8) -> TradeKey {
    TradeKey::new(PrivateKey::from_slice(&[seed; 32], NetworkKind::Test).unwrap())
}

/// A key of its own for each `index`, for more keys than a byte names.
fn many_key(index: u32) -> TradeKey {
    let mut secret = [0u8; 32];
    secret[..4].copy_from_slice(&(index + 1).to_le_bytes());
    TradeKey::new(PrivateKey::from_slice(&secret, NetworkKind::Test).unwrap())
}

fn hash_of(seed: u8) -> KeyHash {
    key(seed).pubkey_hash()
}

/// The week's work before this node counted it.
fn uncounted() -> ShareWork {
    ShareWork::new(CompactTarget::from_consensus(0x1d00_ffff))
}

/// An id of its own for each `index`.
fn numbered(index: u32) -> Txid {
    let mut bytes = [0; 32];
    bytes[..4].copy_from_slice(&index.to_le_bytes());
    Txid::from_byte_array(bytes)
}

fn tip(next_height: u32, commits: Vec<Commit>) -> Option<Tip> {
    Some(Tip {
        next_height,
        reward: 312_500_000,
        interval: Duration::from_secs(60),
        largest_payload: 31_998_919,
        commits,
    })
}

/// A payload of its own for each `seed`, 1,000 bytes and some.
fn payload(seed: u8) -> Payload {
    let transaction = tx_with(&[coin(seed, 0)], &ScriptBuf::new(), &[1_000], 1_000);
    Payload::from_transactions(vec![transaction]).unwrap()
}

/// A small payload of its own for each `index`.
fn small(index: u32) -> Payload {
    let mut transaction = tx(&[coin(2, index)], &[1_000]);
    transaction.lock_time = bitcoin::absolute::LockTime::from_consensus(index);
    Payload::from_transactions(vec![transaction]).unwrap()
}

/// A payload of its own for each `seed`, of about `size` bytes.
fn payload_of(seed: u8, size: usize) -> Payload {
    let transaction = tx_with(&[coin(seed, 0)], &ScriptBuf::new(), &[1_000], size);
    Payload::from_transactions(vec![transaction]).unwrap()
}

fn claim(payload: &Payload, fee: u64) -> Claim {
    Claim {
        id: payload.id(),
        fee,
        size: payload.size() as u32,
        expiry: NEXT + 100,
    }
}

fn signed(claim: Claim, signer: u8) -> SignedClaim {
    claim
        .sign(
            Purpose::Note,
            &key(signer),
            settings().network,
            settings().genesis,
        )
        .unwrap()
}

/// A note for `payload` by the key of `signer`, claiming `fee`.
fn note(payload: &Payload, signer: u8, fee: u64) -> SignedClaim {
    note_by_key(payload, &key(signer), fee)
}

/// A note for `payload` by `signer`, claiming `fee`.
fn note_by_key(payload: &Payload, signer: &TradeKey, fee: u64) -> SignedClaim {
    claim(payload, fee)
        .sign(
            Purpose::Note,
            signer,
            settings().network,
            settings().genesis,
        )
        .unwrap()
}

/// `claim`, signed in the wallet of `signer` for `purpose` on the share
/// chain's network: the ticket a node gets from its own miner's page.
fn wallet_ticket(claim: Claim, purpose: Purpose, signer: u8) -> SignedClaim {
    let network = settings().network;
    let genesis = settings().genesis;
    let text = ticket_text(network, genesis, purpose, &claim);
    let digest = signed_msg_hash(&text);
    let message = Message::from_digest(digest.to_byte_array());
    let secret = SecretKey::from_slice(&[signer; 32]).unwrap();
    let signature = Secp256k1::new().sign_ecdsa_recoverable(&message, &secret);
    let signature = BASE64_STANDARD.encode(MessageSignature::new(signature, true).serialize());
    SignedClaim::wallet(claim, purpose, &signature, network, genesis).unwrap()
}

fn accepted(payload: &Payload, fee: u64) -> Accepted {
    Accepted {
        id: payload.id(),
        txids: payload.txids().to_vec(),
        size: payload.size(),
        fee,
        bar: 0,
        pool_bar: 0,
        check_ms: 1,
        placed: Placed::Held,
    }
}

fn commit(payload: &Payload, burned: u64, block: u8) -> Commit {
    Commit {
        note: envelope::Note {
            id: payload.id(),
            size: payload.size() as u32,
            expiry: NEXT + 50,
        },
        burned,
        block: BlockHash::from_byte_array([block; 32]),
        height: NEXT - 1,
    }
}

/// A book with its clock.
struct Pool {
    book: NoteBook,
    now: Instant,
}

impl Pool {
    /// A book that knows the tip, and keys 1 to 9 with 100 shares each. Its
    /// own key is number 9.
    fn new() -> Self {
        Self::with_work((1..=9).map(|seed| (hash_of(seed), 100)).collect())
    }

    fn with_work(work: Vec<(KeyHash, u64)>) -> Self {
        let mut pool = Self {
            book: NoteBook::new(
                settings(),
                Some(key(9)),
                Shelf::default(),
                ShareWork::of(work),
            ),
            now: Instant::now(),
        };
        pool.book.on_tip(tip(NEXT, Vec::new()), pool.now);
        pool
    }

    /// What there is to do, now.
    fn actions(&mut self) -> Vec<Action> {
        self.book.advance(self.now);
        self.book.take_actions()
    }

    /// `count` peers, and the messages their coming causes forgotten.
    fn peers(&mut self, count: usize) -> Vec<PeerId> {
        let peers: Vec<PeerId> = (0..count).map(|_| PeerId::random()).collect();
        for peer in &peers {
            self.book.on_peer_joined(*peer, false, self.now);
        }
        self.actions();
        peers
    }

    fn tell(&mut self, peer: PeerId, message: OutOfBandMessage) -> Vec<Action> {
        self.book.on_message(peer, message, self.now);
        self.actions()
    }

    fn note(&mut self, peer: PeerId, note: &SignedClaim) -> Vec<Action> {
        self.tell(peer, OutOfBandMessage::Notes(vec![note.clone()]))
    }

    /// `peer` answers a request for `payload` from `offset`.
    fn serve(&mut self, peer: PeerId, payload: &Payload, offset: usize) -> Vec<Action> {
        let bytes = payload.bytes();
        let end = bytes.len().min(offset + CHUNK_BYTES);
        self.tell(
            peer,
            OutOfBandMessage::Payload(Chunk {
                id: payload.id(),
                size: bytes.len() as u32,
                offset: offset as u32,
                bytes: bytes[offset..end].to_vec(),
            }),
        )
    }

    fn settle(&mut self, payload: &Payload, fate: Fate) -> Vec<Action> {
        self.book.on_settled(
            Settled {
                id: payload.id(),
                fate,
            },
            self.now,
        );
        self.actions()
    }

    fn accept(&mut self, payload: &Payload, fee: u64) -> Vec<Action> {
        self.settle(payload, Fate::Accepted(accepted(payload, fee)))
    }

    fn refuse(&mut self, payload: &Payload, refused: Refused) -> Vec<Action> {
        self.settle(payload, Fate::Refused(refused))
    }

    /// The payload announced by `note` from `peer`, fetched, checked and
    /// taken.
    fn live(&mut self, peer: PeerId, payload: &Payload, note: &SignedClaim) {
        assert_eq!(self.note(peer, note), vec![ask(peer, payload, 0)]);
        assert_eq!(
            self.serve(peer, payload, 0),
            vec![check(payload, Route::Note, Some(note.claim))]
        );
        self.accept(payload, note.claim.fee);
        assert!(self.book.shelf.chunk(&peer, &payload.id(), 0).is_some());
    }

    /// `peer` serves `payload` and sends its id alone.
    fn id(&mut self, peer: PeerId, payload: &Payload) -> Vec<Action> {
        self.tell(peer, OutOfBandMessage::Inventory(vec![payload.id()]))
    }

    /// The next block is at `next_height`, and the newest holds `commits`.
    fn on_block(&mut self, next_height: u32, commits: Vec<Commit>) -> Vec<Action> {
        self.book.on_tip(tip(next_height, commits), self.now);
        self.actions()
    }

    fn left(&mut self, signer: u8) -> u64 {
        let key = hash_of(signer);
        let worth = self.book.work.worth(&key);
        self.book.ledger.allowance(&key, worth, self.now).left()
    }

    /// The operator sends `payload`.
    fn submit(
        &mut self,
        payload: &Payload,
        announce: Announce,
    ) -> (Vec<Action>, oneshot::Receiver<Result<Submitted, Refused>>) {
        let (reply, answer) = oneshot::channel();
        self.book
            .on_submission(payload.clone(), announce, reply, self.now);
        (self.actions(), answer)
    }
}

fn ask(peer: PeerId, payload: &Payload, offset: u32) -> Action {
    Action::Send(
        peer,
        OutOfBandMessage::GetPayload {
            id: payload.id(),
            offset,
        },
    )
}

fn check(payload: &Payload, route: Route, claim: Option<Claim>) -> Action {
    Action::Check {
        payload: payload.clone(),
        route,
        claim,
        is_for_pool: false,
        after: Duration::ZERO,
    }
}

/// The check of a payload handed to this node, to announce it.
fn check_for_pool(payload: &Payload, route: Route, claim: Option<Claim>) -> Action {
    Action::Check {
        payload: payload.clone(),
        route,
        claim,
        is_for_pool: true,
        after: Duration::ZERO,
    }
}

fn under_bar() -> Refused {
    Refused::UnderBar { fee: 1, bar: 2 }
}

fn lost_race() -> Refused {
    Refused::LostRace(String::new())
}

fn already_public(mined_at: Option<u32>) -> Refused {
    Refused::AlreadyPublic {
        reason: String::new(),
        mined_at,
    }
}

/// The peers `actions` tell of a payload, sorted, all with `message`.
fn told(actions: Vec<Action>, message: &OutOfBandMessage) -> Vec<PeerId> {
    let mut peers: Vec<PeerId> = actions
        .into_iter()
        .map(|action| match action {
            Action::Send(peer, sent) if sent == *message => peer,
            other => panic!("{other:?}"),
        })
        .collect();
    peers.sort();
    peers
}

fn sorted(peers: &[PeerId]) -> Vec<PeerId> {
    let mut peers = peers.to_vec();
    peers.sort();
    peers
}

/// Announced, fetched, checked, taken: then every other peer hears of it.
#[test]
fn a_payload_that_passes_goes_on_to_the_other_peers() {
    let mut pool = Pool::new();
    let peers = pool.peers(3);
    let payload = payload(1);
    let note = note(&payload, 1, 5_000);
    assert_eq!(pool.note(peers[0], &note), vec![ask(peers[0], &payload, 0)]);
    assert_eq!(
        pool.serve(peers[0], &payload, 0),
        vec![check(&payload, Route::Note, Some(note.claim))]
    );
    let message = OutOfBandMessage::Notes(vec![note.clone()]);
    let actions = pool.accept(&payload, 5_000);
    assert_eq!(told(actions, &message), sorted(&peers[1..]));
    assert_eq!(pool.book.shelf.notes(10), vec![note.clone()]);
    assert_eq!(pool.left(1), 200);
    // Nothing more to do when it is announced again.
    assert_eq!(pool.note(peers[1], &note), Vec::new());
}

#[test]
fn a_large_payload_comes_in_chunks() {
    let mut pool = Pool::new();
    let peer = pool.peers(1)[0];
    let payload = payload_of(1, 2 * CHUNK_BYTES + 5);
    let note = note(&payload, 1, 1_000_000);
    pool.note(peer, &note);
    assert_eq!(
        pool.serve(peer, &payload, 0),
        vec![ask(peer, &payload, CHUNK_BYTES as u32)]
    );
    // Each chunk has its own deadline.
    pool.now += CHUNK_DEADLINE - Duration::from_secs(1);
    assert_eq!(
        pool.serve(peer, &payload, CHUNK_BYTES),
        vec![ask(peer, &payload, 2 * CHUNK_BYTES as u32)]
    );
    pool.now += CHUNK_DEADLINE - Duration::from_secs(1);
    assert_eq!(
        pool.serve(peer, &payload, 2 * CHUNK_BYTES),
        vec![check(&payload, Route::Note, Some(note.claim))]
    );
}

/// The limits a note is held to before anything is fetched, each one step
/// either side.
#[test]
fn a_note_out_of_bounds_is_ignored() {
    let payload = payload(1);
    let good = claim(&payload, payload.size());
    let with = |change: &dyn Fn(&mut Claim)| {
        let mut claim = good;
        change(&mut claim);
        claim
    };
    let max = settings().max_payload_bytes as u32;
    let cases = [
        (good, true),
        // The fee at the bar, and one under.
        (with(&|claim| claim.fee -= 1), false),
        // The next block, and the one before it.
        (with(&|claim| claim.expiry = NEXT), true),
        (with(&|claim| claim.expiry = NEXT - 1), false),
        // A thousand blocks after the tip, and one more.
        (with(&|claim| claim.expiry = NEXT - 1 + 1_000), true),
        (with(&|claim| claim.expiry = NEXT + 1_000), false),
        // The smallest transaction, and a byte less.
        (with(&|claim| claim.size = 65), true),
        (with(&|claim| claim.size = 64), false),
        // The largest payload the service holds, and a byte more.
        (
            with(&|claim| {
                claim.size = max;
                claim.fee = u64::from(max);
            }),
            true,
        ),
        (
            with(&|claim| {
                claim.size = max + 1;
                claim.fee = u64::from(max) + 1;
            }),
            false,
        ),
    ];
    for (claim, is_fetched) in cases {
        let mut pool = Pool::new();
        let peer = pool.peers(1)[0];
        let actions = pool.note(peer, &signed(claim, 1));
        assert_eq!(!actions.is_empty(), is_fetched, "{claim:?}");
        // The peer did nothing wrong: nodes set their own bounds.
        assert!(pool.book.peers.contains_key(&peer));
    }
}

/// What the next block has no room for is refused here, so its bytes are not
/// fetched.
#[test]
fn a_note_for_more_than_the_next_block_holds_is_ignored() {
    let payload = payload(1);
    let size = payload.size();
    for (largest_payload, is_fetched) in [(size, true), (size - 1, false)] {
        let mut pool = Pool::new();
        let small = tip(NEXT, Vec::new()).map(|tip| Tip {
            largest_payload,
            ..tip
        });
        pool.book.on_tip(small, pool.now);
        let peer = pool.peers(1)[0];
        let actions = pool.note(peer, &signed(claim(&payload, size), 1));
        assert_eq!(!actions.is_empty(), is_fetched);
    }
}

/// A key without work, or that used its allowance, is not listened to.
#[test]
fn a_note_needs_a_key_with_something_left() {
    let mut pool = Pool::with_work(vec![(hash_of(1), 1)]);
    let peer = pool.peers(1)[0];
    let payloads = [payload(1), payload(2), payload(3)];
    assert_eq!(pool.note(peer, &note(&payloads[0], 2, 5_000)), Vec::new());
    for payload in &payloads[..2] {
        assert_eq!(
            pool.note(peer, &note(payload, 1, 5_000)),
            vec![ask(peer, payload, 0)]
        );
        pool.serve(peer, payload, 0);
        pool.refuse(payload, under_bar());
    }
    assert_eq!(pool.left(1), 0);
    assert_eq!(pool.note(peer, &note(&payloads[2], 1, 5_000)), Vec::new());
    // A week after the first was lost it may lose one again.
    pool.now += LEDGER_SPAN;
    assert!(!pool.note(peer, &note(&payloads[2], 1, 5_000)).is_empty());
}

/// A peer that announces a ticket of a key with no counted work yet is asked
/// once more when the next count gives that key work.
#[test]
fn a_workless_note_asks_its_peer_again_once_when_the_key_gets_work() {
    let mut pool = Pool::with_work(Vec::new());
    let peers = pool.peers(2);
    let payload = payload(1);
    let note = note(&payload, 1, 5_000);
    let other_key = many_key(0);
    let other = note_by_key(&payload, &other_key, 5_000);
    assert_eq!(pool.note(peers[0], &note), Vec::new());
    assert_eq!(pool.note(peers[1], &other), Vec::new());
    // The next count gives the first key work: its peer is asked once more.
    pool.book
        .on_work(ShareWork::of([(hash_of(1), 100)]), pool.now);
    assert_eq!(
        pool.book.take_actions(),
        vec![Action::Send(peers[0], OutOfBandMessage::GetNotes)]
    );
    // The other key still had no work at that count, so it was forgotten;
    // the next count gives it work and asks nobody.
    pool.book.on_work(
        ShareWork::of([(hash_of(1), 100), (other_key.pubkey_hash(), 100)]),
        pool.now,
    );
    assert_eq!(pool.book.take_actions(), Vec::new());
    // A later count asks nothing more.
    pool.book
        .on_work(ShareWork::of([(hash_of(1), 101)]), pool.now);
    assert_eq!(pool.book.take_actions(), Vec::new());
    // The peer's note now fetches the payload.
    assert_eq!(pool.note(peers[0], &note), vec![ask(peers[0], &payload, 0)]);
}

/// A key that used up its tickets is not remembered as one without work; a
/// key that has no work yet is.
#[test]
fn a_key_that_used_up_its_tickets_is_not_remembered() {
    let mut pool = Pool::with_work(vec![(hash_of(1), 1)]);
    let peers = pool.peers(2);
    let payloads = [payload(1), payload(2), payload(3)];
    assert_eq!(
        pool.note(peers[0], &note(&payloads[0], 1, 5_000)),
        vec![ask(peers[0], &payloads[0], 0)]
    );
    pool.serve(peers[0], &payloads[0], 0);
    pool.refuse(&payloads[0], under_bar());
    assert_eq!(
        pool.note(peers[0], &note(&payloads[1], 1, 5_000)),
        vec![ask(peers[0], &payloads[1], 0)]
    );
    pool.serve(peers[0], &payloads[1], 0);
    pool.refuse(&payloads[1], under_bar());
    assert_eq!(pool.left(1), 0);
    assert_eq!(
        pool.note(peers[0], &note(&payloads[2], 1, 5_000)),
        Vec::new()
    );
    let fresh_key = many_key(0);
    let fresh = note_by_key(&payloads[2], &fresh_key, 5_000);
    assert_eq!(pool.note(peers[1], &fresh), Vec::new());
    pool.book.on_work(
        ShareWork::of([(hash_of(1), 1), (fresh_key.pubkey_hash(), 100)]),
        pool.now,
    );
    assert_eq!(
        pool.book.take_actions(),
        vec![Action::Send(peers[1], OutOfBandMessage::GetNotes)]
    );
}

/// One key has one entry in the list of keys without work, pointing at the
/// first peer that announced it.
#[test]
fn one_key_has_one_entry_in_the_workless_list() {
    let mut pool = Pool::with_work(Vec::new());
    let peers = pool.peers(2);
    let payload = payload(1);
    let note = note(&payload, 1, 5_000);
    assert_eq!(pool.note(peers[0], &note), Vec::new());
    assert_eq!(pool.note(peers[1], &note), Vec::new());
    pool.book
        .on_work(ShareWork::of([(hash_of(1), 100)]), pool.now);
    assert_eq!(
        pool.book.take_actions(),
        vec![Action::Send(peers[0], OutOfBandMessage::GetNotes)]
    );
}

/// A workless key's entry leaves the list when its peer leaves, and the next
/// announcement makes a new one.
#[test]
fn a_workless_entry_leaves_when_its_peer_leaves() {
    let mut pool = Pool::with_work(Vec::new());
    let peers = pool.peers(2);
    let payload = payload(1);
    let note = note_by_key(&payload, &many_key(0), 5_000);
    assert_eq!(pool.note(peers[0], &note), Vec::new());
    pool.book.on_peer_left(peers[0], pool.now);
    assert_eq!(pool.note(peers[1], &note), Vec::new());
    pool.book
        .on_work(ShareWork::of([(many_key(0).pubkey_hash(), 100)]), pool.now);
    assert_eq!(
        pool.book.take_actions(),
        vec![Action::Send(peers[1], OutOfBandMessage::GetNotes)]
    );
}

/// The list of keys without work holds one key fewer than its size: the
/// oldest key is still remembered.
#[test]
fn workless_notes_list_holds_one_key_fewer_than_its_size() {
    let mut pool = Pool::with_work(Vec::new());
    let peers = pool.peers(1);
    let payload = payload(1);
    for index in 0..(MAX_NOTES_PER_MESSAGE as u32 - 1) {
        let note = note_by_key(&payload, &many_key(index), 5_000);
        assert_eq!(pool.note(peers[0], &note), Vec::new());
    }
    pool.book
        .on_work(ShareWork::of([(many_key(0).pubkey_hash(), 100)]), pool.now);
    assert_eq!(
        pool.book.take_actions(),
        vec![Action::Send(peers[0], OutOfBandMessage::GetNotes)]
    );
}

/// The list of keys without work holds its full size: the oldest key is
/// still remembered.
#[test]
fn workless_notes_list_holds_its_full_size() {
    let mut pool = Pool::with_work(Vec::new());
    let peers = pool.peers(1);
    let payload = payload(1);
    for index in 0..(MAX_NOTES_PER_MESSAGE as u32) {
        let note = note_by_key(&payload, &many_key(index), 5_000);
        assert_eq!(pool.note(peers[0], &note), Vec::new());
    }
    pool.book
        .on_work(ShareWork::of([(many_key(0).pubkey_hash(), 100)]), pool.now);
    assert_eq!(
        pool.book.take_actions(),
        vec![Action::Send(peers[0], OutOfBandMessage::GetNotes)]
    );
}

/// One key more than the list's size drops the oldest key and keeps the
/// newest.
#[test]
fn workless_notes_list_at_its_size_and_one_more_drops_the_oldest() {
    let mut pool = Pool::with_work(Vec::new());
    let peers = pool.peers(2);
    let payload = payload(1);
    for index in 0..(MAX_NOTES_PER_MESSAGE as u32) {
        let note = note_by_key(&payload, &many_key(index), 5_000);
        assert_eq!(pool.note(peers[0], &note), Vec::new());
    }
    let newest = many_key(MAX_NOTES_PER_MESSAGE as u32);
    let note = note_by_key(&payload, &newest, 5_000);
    assert_eq!(pool.note(peers[1], &note), Vec::new());
    let oldest = many_key(0);
    pool.book.on_work(
        ShareWork::of([(oldest.pubkey_hash(), 100), (newest.pubkey_hash(), 100)]),
        pool.now,
    );
    assert_eq!(
        pool.book.take_actions(),
        vec![Action::Send(peers[1], OutOfBandMessage::GetNotes)]
    );
}

#[test]
fn a_key_has_no_more_under_way_than_it_may_lose() {
    let mut pool = Pool::with_work(vec![(hash_of(1), 1), (hash_of(2), 1)]);
    let peers = pool.peers(4);
    let payloads: Vec<Payload> = (1..=4).map(payload).collect();
    assert!(
        !pool
            .note(peers[0], &note(&payloads[0], 1, 5_000))
            .is_empty()
    );
    assert!(
        !pool
            .note(peers[1], &note(&payloads[1], 1, 5_000))
            .is_empty()
    );
    assert_eq!(
        pool.note(peers[2], &note(&payloads[2], 1, 9_000)),
        Vec::new()
    );
    // Another key's is not held up.
    assert!(
        !pool
            .note(peers[3], &note(&payloads[3], 2, 5_000))
            .is_empty()
    );
    // One that passed makes room.
    pool.serve(peers[0], &payloads[0], 0);
    let actions = pool.accept(&payloads[0], 5_000);
    assert!(
        actions.contains(&ask(peers[2], &payloads[2], 0)),
        "{actions:?}"
    );
}

/// A bad signature is the peer's doing: an honest one checked it.
#[test]
fn a_peer_with_a_badly_signed_note_is_shunned_for_a_day() {
    let mut pool = Pool::new();
    let peers = pool.peers(2);
    let payload = payload(1);
    let elsewhere = claim(&payload, 5_000)
        .sign(
            Purpose::Note,
            &key(1),
            BitcoinCashNetwork::Chipnet,
            settings().genesis,
        )
        .unwrap();
    assert_eq!(pool.note(peers[0], &elsewhere), Vec::new());
    let good = note(&payload, 1, 5_000);
    assert_eq!(pool.note(peers[0], &good), Vec::new());
    pool.now += SHUN_SPAN - Duration::from_secs(1);
    pool.book.on_peer_joined(peers[0], false, pool.now);
    assert_eq!(pool.note(peers[0], &good), pool_idle(&peers[1..]));
    pool.now += Duration::from_secs(1);
    pool.book.on_peer_joined(peers[0], false, pool.now);
    pool.actions();
    assert_eq!(pool.note(peers[0], &good), vec![ask(peers[0], &payload, 0)]);
}

/// What a book with nothing to do asks after ten minutes.
fn pool_idle(peers: &[PeerId]) -> Vec<Action> {
    peers
        .iter()
        .map(|peer| Action::Send(*peer, OutOfBandMessage::GetNotes))
        .collect()
}

/// Bytes that are not the payload's: the next peer that announced it is
/// asked, and its key pays nothing.
#[test]
fn a_peer_that_sends_other_bytes_is_shunned() {
    let mut pool = Pool::new();
    let peers = pool.peers(2);
    let payload = payload(1);
    let note = note(&payload, 1, 5_000);
    pool.note(peers[0], &note);
    pool.note(peers[1], &note);
    let mut bytes = payload.bytes();
    bytes[10] ^= 1;
    let wrong = OutOfBandMessage::Payload(Chunk {
        id: payload.id(),
        size: bytes.len() as u32,
        offset: 0,
        bytes,
    });
    assert_eq!(pool.tell(peers[0], wrong), vec![ask(peers[1], &payload, 0)]);
    assert!(!pool.book.peers.contains_key(&peers[0]));
    assert_eq!(pool.left(1), 200);
    pool.serve(peers[1], &payload, 0);
    assert_eq!(pool.accept(&payload, 5_000), Vec::new());
}

/// Every way a chunk can differ from what was asked for. All but another
/// size, which a rival block's commit may give it, are the peer's doing.
#[test]
fn a_chunk_other_than_the_one_asked_for_is_refused() {
    let payload = payload(1);
    let bytes = payload.bytes();
    let good = Chunk {
        id: payload.id(),
        size: bytes.len() as u32,
        offset: 0,
        bytes: bytes.clone(),
    };
    let mut other_size = good.clone();
    other_size.size += 1;
    let mut other_offset = good.clone();
    other_offset.offset = 1;
    let mut shorter = good.clone();
    shorter.bytes.pop();
    let mut longer = good.clone();
    longer.bytes.push(0);
    for (chunk, is_shunned) in [
        (other_size, false),
        (other_offset, true),
        (shorter, true),
        (longer, true),
    ] {
        let mut pool = Pool::new();
        let peers = pool.peers(2);
        pool.note(peers[0], &note(&payload, 1, 5_000));
        // From a peer that was not asked it says nothing.
        pool.tell(peers[1], OutOfBandMessage::Payload(chunk.clone()));
        assert!(pool.book.peers.contains_key(&peers[1]));
        pool.tell(peers[0], OutOfBandMessage::Payload(chunk.clone()));
        let is_listened_to = pool.book.peers.contains_key(&peers[0]);
        assert_eq!(is_listened_to, !is_shunned, "{chunk:?}");
        // Nobody else delivers it either, which its key answers for.
        pool.now += SOURCE_WAIT;
        assert_eq!(pool.actions(), Vec::new());
        assert!(pool.book.entries.is_empty());
        assert_eq!(pool.left(1), 199);
    }
}

/// A note that gives a payload another size is its key's false claim. The
/// peer that serves the payload under a true note, by that key or another,
/// is not blamed for it.
#[test]
fn a_false_size_is_held_against_its_key_alone() {
    let payload = payload(1);
    let smaller = Claim {
        size: payload.size() as u32 - 1,
        ..claim(&payload, 5_000)
    };
    for signer in [1, 2] {
        let mut pool = Pool::new();
        let peers = pool.peers(2);
        let honest = note(&payload, signer, 5_000);
        pool.note(peers[0], &signed(smaller, 1));
        pool.note(peers[1], &honest);
        pool.now += ASK_NEXT;
        assert_eq!(pool.actions(), vec![ask(peers[1], &payload, 0)]);
        assert_eq!(
            pool.serve(peers[1], &payload, 0),
            vec![check(&payload, Route::Note, Some(smaller))]
        );
        assert!(pool.book.peers.contains_key(&peers[1]));
        let next = match signer {
            1 => Vec::new(),
            _ => vec![check(&payload, Route::Note, Some(honest.claim))],
        };
        let refused = Refused::FalseClaim("size".to_string());
        assert_eq!(pool.refuse(&payload, refused), next);
        assert_eq!((pool.left(1), pool.left(2)), (0, 200));
    }
}

/// Bytes that are no transaction, under the id their hash gives: whoever
/// signed for them never had a payload, and the peer that passed them on did
/// not check them.
#[test]
fn a_note_for_no_transaction_pauses_its_key() {
    let mut pool = Pool::new();
    let peers = pool.peers(2);
    let junk = vec![0xab; 100];
    let claim = Claim {
        id: Txid::hash(&junk),
        fee: 5_000,
        size: 100,
        expiry: NEXT + 100,
    };
    assert_eq!(
        Payload::from_bytes(claim.id, &junk),
        Err(BytesError::NotAPayload(PayloadError::NotATransaction(0)))
    );
    pool.note(peers[0], &signed(claim, 1));
    // Another payload of the same key was asked for, and one of another key
    // waits for that peer.
    let theirs = payload(2);
    let other = payload(3);
    pool.note(peers[1], &note(&theirs, 1, 5_000));
    pool.note(peers[1], &note(&other, 2, 5_000));
    assert_eq!(pool.book.entries.len(), 3);
    assert_eq!(
        pool.tell(
            peers[0],
            OutOfBandMessage::Payload(Chunk {
                id: claim.id,
                size: 100,
                offset: 0,
                bytes: junk,
            })
        ),
        vec![ask(peers[1], &other, 0)]
    );
    assert_eq!(pool.left(1), 0);
    assert_eq!(pool.left(2), 200);
    assert_eq!(pool.book.entries.len(), 1);
    assert!(!pool.book.peers.contains_key(&peers[0]));
    // No key's note brings that id back.
    assert_eq!(pool.note(peers[1], &signed(claim, 3)), Vec::new());
    assert_eq!(pool.book.entries.len(), 1);
}

/// The txids of a package, joined, hash to its id. Who announces the package
/// at their size made a false claim, and the package itself goes on.
#[test]
fn the_joined_txids_of_a_package_do_not_keep_it_out() {
    let mut spent = coin(1, 0);
    let transactions = [5_000, 4_000, 3_000].map(|value| {
        let transaction = tx(&[spent], &[value]);
        spent = bitcoin::OutPoint::new(transaction.compute_txid(), 0);
        transaction
    });
    let package = Payload::from_transactions(transactions.to_vec()).unwrap();
    let joined: Vec<u8> = package
        .txids()
        .iter()
        .flat_map(|txid| txid.to_byte_array())
        .collect();
    let false_size = Claim {
        size: joined.len() as u32,
        ..claim(&package, 9_000)
    };
    let honest = note(&package, 1, 5_000);
    let chunk = OutOfBandMessage::Payload(Chunk {
        id: package.id(),
        size: false_size.size,
        offset: 0,
        bytes: joined,
    });
    // Whichever note comes first.
    for is_false_first in [true, false] {
        let mut pool = Pool::new();
        let peers = pool.peers(2);
        let mut notes = [
            (peers[0], signed(false_size, 2)),
            (peers[1], honest.clone()),
        ];
        if !is_false_first {
            notes.reverse();
        }
        for (peer, note) in &notes {
            pool.note(*peer, note);
        }
        pool.now += ASK_NEXT;
        pool.actions();
        pool.tell(peers[0], chunk.clone());
        assert!(!pool.book.peers.contains_key(&peers[0]));
        assert_eq!((pool.left(1), pool.left(2)), (200, 0));
        assert_eq!(
            pool.serve(peers[1], &package, 0),
            vec![check(&package, Route::Note, Some(honest.claim))]
        );
        // The size stays barred, whoever signs for it.
        let again = signed(false_size, 3);
        assert_eq!(pool.note(peers[1], &again), Vec::new());
        assert_eq!(pool.book.entries[&package.id()].wants.len(), 1);
    }
}

/// A note that claims too high a fee does not keep out the payload another
/// key announced truly.
#[test]
fn a_false_claim_leaves_the_payload_to_the_next_key() {
    let mut pool = Pool::new();
    let peers = pool.peers(3);
    let payload = payload(1);
    let greedy = note(&payload, 1, 50_000);
    let honest = note(&payload, 2, 5_000);
    pool.note(peers[0], &greedy);
    pool.note(peers[1], &honest);
    assert_eq!(
        pool.serve(peers[0], &payload, 0),
        vec![check(&payload, Route::Note, Some(greedy.claim))]
    );
    // The bytes are here already.
    assert_eq!(
        pool.refuse(&payload, Refused::FalseClaim("fee".to_string())),
        vec![check(&payload, Route::Note, Some(honest.claim))]
    );
    assert_eq!(pool.left(1), 0);
    let actions = pool.accept(&payload, 5_000);
    assert_eq!(
        actions,
        vec![Action::Send(
            peers[2],
            OutOfBandMessage::Notes(vec![honest.clone()])
        )]
    );
    assert_eq!(pool.left(2), 200);
    assert_eq!(pool.book.shelf.notes(10), vec![honest]);
}

/// What a refused payload costs its key, and that it is not fetched again.
#[test]
fn a_refused_payload_costs_its_key_what_it_is_to_blame_for() {
    let text = String::new;
    for (refused, left, again) in [
        (Refused::Held(text()), 199, false),
        (under_bar(), 199, false),
        (Refused::FalseClaim(text()), 0, false),
        // In a block found since the note came.
        (already_public(Some(NEXT)), 200, false),
        (
            Refused::NoVerdict {
                reason: text(),
                kept: false,
            },
            200,
            true,
        ),
    ] {
        let mut pool = Pool::new();
        let peers = pool.peers(2);
        let payload = payload(1);
        let note = note(&payload, 1, 5_000);
        pool.note(peers[0], &note);
        pool.serve(peers[0], &payload, 0);
        assert_eq!(pool.refuse(&payload, refused.clone()), Vec::new());
        assert_eq!(pool.left(1), left, "{refused:?}");
        assert!(pool.book.entries.is_empty());
        assert!(pool.book.shelf.is_empty());
        assert_eq!(!pool.note(peers[1], &note).is_empty(), again, "{refused:?}");
    }
}

/// A peer may be a block ahead of this node, with a coin confirmed that this
/// one does not know yet, or the next block may mine what is public already.
/// The payload, whose bytes stay here, is looked at once more after that
/// block, and its key pays only if that fails too.
#[test]
fn a_payload_that_came_too_early_is_looked_at_again() {
    /// A pool whose first look at a payload ended with `refused`, after the
    /// next block.
    fn looked_at(expiry: u32, refused: &Refused) -> (Pool, Vec<PeerId>, Payload, SignedClaim) {
        let mut pool = Pool::new();
        let peers = pool.peers(2);
        let payload = payload(1);
        let note = signed(
            Claim {
                expiry,
                ..claim(&payload, 5_000)
            },
            1,
        );
        pool.note(peers[0], &note);
        pool.serve(peers[0], &payload, 0);
        assert_eq!(pool.refuse(&payload, refused.clone()), Vec::new());
        assert_eq!(pool.left(1), 200);
        // More commits on the same height change nothing.
        let rival = commit(&small(1), 1_000, 7);
        pool.book.on_tip(tip(NEXT, vec![rival]), pool.now);
        assert_eq!(pool.actions(), Vec::new());
        pool.book.on_tip(tip(NEXT + 1, Vec::new()), pool.now);
        (pool, peers, payload, note)
    }
    for (refused, left) in [
        (Refused::LostRace(String::new()), 199),
        (Refused::Rules(String::new()), 199),
        // In the public mempool, and in a block found before the note came.
        (already_public(None), 199),
        (already_public(Some(NEXT - 1)), 199),
        // Looked at twice, it can never be mined: a false claim.
        (Refused::Invalid(String::new()), 0),
    ] {
        // This node was behind. The peer may be gone by now.
        for is_there in [true, false] {
            let (mut pool, peers, payload, note) = looked_at(NEXT + 1, &refused);
            if !is_there {
                pool.book.on_peer_left(peers[0], pool.now);
            }
            let again = check(&payload, Route::Note, Some(note.claim));
            assert_eq!(pool.actions(), vec![again]);
            assert_eq!(
                pool.accept(&payload, 5_000),
                vec![Action::Send(peers[1], OutOfBandMessage::Notes(vec![note]))]
            );
            assert_eq!(pool.left(1), 200);
        }
        // It was not: there is no third look.
        let (mut pool, peers, payload, note) = looked_at(NEXT + 1, &refused);
        pool.actions();
        assert_eq!(pool.refuse(&payload, refused.clone()), Vec::new());
        assert_eq!(pool.left(1), left, "{refused:?}");
        assert!(pool.book.entries.is_empty());
        let is_barred = pool.note(peers[1], &note).is_empty();
        assert!(is_barred, "{refused:?}");
        // Its note ended with the block it waited for.
        let (mut pool, ..) = looked_at(NEXT, &refused);
        assert_eq!(pool.actions(), Vec::new());
        assert_eq!(pool.left(1), 199);
        assert!(pool.book.entries.is_empty());
    }
}

/// It was public at the first look, and the block that came since mined it:
/// its note was in time.
#[test]
fn a_payload_mined_by_the_block_it_waited_for_costs_nothing() {
    let mut pool = Pool::new();
    let peer = pool.peers(1)[0];
    let payload = payload(1);
    let note = note(&payload, 1, 5_000);
    pool.note(peer, &note);
    pool.serve(peer, &payload, 0);
    pool.refuse(&payload, already_public(None));
    let again = check(&payload, Route::Note, Some(note.claim));
    assert_eq!(pool.on_block(NEXT + 1, Vec::new()), vec![again]);
    pool.refuse(&payload, already_public(Some(NEXT)));
    assert_eq!(pool.left(1), 200);
    assert!(pool.book.entries.is_empty());
}

/// The operator had a look, and the note still has its second.
#[test]
fn the_operator_hears_at_once_that_a_payload_came_too_early() {
    let mut pool = Pool::new();
    let peer = pool.peers(1)[0];
    let payload = payload(1);
    let note = note(&payload, 1, 5_000);
    pool.note(peer, &note);
    pool.serve(peer, &payload, 0);
    let (_, mut answer) = pool.submit(&payload, Announce::Fast);
    assert_eq!(pool.refuse(&payload, lost_race()), Vec::new());
    assert_eq!(answer.try_recv().unwrap(), Err(lost_race()));
    let again = check(&payload, Route::Note, Some(note.claim));
    assert_eq!(pool.on_block(NEXT + 1, Vec::new()), vec![again]);
}

/// The bytes kept for a second look come to no more than the largest
/// payload. Those past that are fetched again.
#[test]
fn the_bytes_kept_for_a_second_look_are_bounded() {
    let payloads = [payload(1), payload(2)];
    let both = payloads[0].size() + payloads[1].size();
    for (max_payload_bytes, are_kept) in [(both, true), (both - 1, false)] {
        let mut pool = Pool::new();
        pool.book.settings.max_payload_bytes = max_payload_bytes;
        let peers = pool.peers(2);
        for (peer, payload) in peers.iter().zip(&payloads) {
            pool.note(*peer, &note(payload, 1, 5_000));
            pool.serve(*peer, payload, 0);
            assert_eq!(pool.refuse(payload, lost_race()), Vec::new());
        }
        let checked = |payload: &Payload| {
            let claim = claim(payload, 5_000);
            check(payload, Route::Note, Some(claim))
        };
        let mut expected = vec![checked(&payloads[0])];
        if !are_kept {
            expected.push(ask(peers[1], &payloads[1], 0));
        }
        assert_eq!(pool.on_block(NEXT + 1, Vec::new()), expected);
        let next = pool.accept(&payloads[0], 5_000);
        assert_eq!(next.contains(&checked(&payloads[1])), are_kept);
        // The peer has dropped the other since, which settles it.
        if !are_kept {
            pool.tell(peers[1], OutOfBandMessage::NotFound(payloads[1].id()));
            assert!(!pool.book.entries.contains_key(&payloads[1].id()));
            assert_eq!(pool.left(1), 199);
        }
    }
}

/// A coin held by a rival is lost to a note, but an envelope may win it, and
/// what refuses one of them says nothing of the other.
#[test]
fn a_refused_note_leaves_the_envelope_its_chance() {
    let held = || Refused::Held(String::new());
    let payload = payload(1);
    let note = note(&payload, 1, 5_000);
    let ids = OutOfBandMessage::Inventory(vec![payload.id()]);
    let commits = tip(NEXT, vec![commit(&payload, 9_000, 7)]);
    let envelope = check(&payload, Route::Envelope, None);

    // One after the other.
    let mut pool = Pool::new();
    let peers = pool.peers(2);
    pool.note(peers[0], &note);
    pool.serve(peers[0], &payload, 0);
    pool.refuse(&payload, held());
    pool.book.on_tip(commits.clone(), pool.now);
    let asked = pool.tell(peers[0], ids.clone());
    assert_eq!(asked, vec![ask(peers[0], &payload, 0)]);
    assert_eq!(pool.serve(peers[0], &payload, 0), vec![envelope.clone()]);
    assert_eq!(pool.refuse(&payload, held()), Vec::new());
    assert_eq!(pool.tell(peers[1], ids.clone()), Vec::new());

    // Both at once: the envelope goes first, and the bytes are here for the
    // note.
    let mut pool = Pool::new();
    let peer = pool.peers(1)[0];
    pool.book.on_tip(commits, pool.now);
    pool.note(peer, &note);
    pool.tell(peer, ids);
    assert_eq!(pool.serve(peer, &payload, 0), vec![envelope]);
    let by_note = check(&payload, Route::Note, Some(note.claim));
    assert_eq!(pool.refuse(&payload, held()), vec![by_note]);
    assert_eq!(pool.refuse(&payload, held()), Vec::new());
    assert_eq!(pool.left(1), 199);
}

/// A coin missing here refuses an envelope for good, whose bytes are late
/// after the next block, and the note behind it only for now.
#[test]
fn a_note_behind_an_envelope_that_came_too_early_is_looked_at_again() {
    let mut pool = Pool::new();
    let peer = pool.peers(1)[0];
    let payload = payload(1);
    let note = note(&payload, 1, 5_000);
    pool.on_block(NEXT, vec![commit(&payload, 9_000, 7)]);
    pool.id(peer, &payload);
    pool.note(peer, &note);
    pool.serve(peer, &payload, 0);
    let by_note = check(&payload, Route::Note, Some(note.claim));
    assert_eq!(pool.refuse(&payload, lost_race()), vec![by_note]);
    assert_eq!(pool.refuse(&payload, lost_race()), Vec::new());
    assert_eq!(pool.left(1), 200);
    let by_note = check(&payload, Route::Note, Some(note.claim));
    assert_eq!(pool.on_block(NEXT + 1, Vec::new()), vec![by_note]);
}

/// An envelope does not wait for the next block with a note that came too
/// early: it would be late.
#[test]
fn an_envelope_does_not_wait_with_its_early_note() {
    let mut pool = Pool::new();
    let peer = pool.peers(1)[0];
    let payload = payload(1);
    pool.on_block(NEXT, vec![commit(&payload, 9_000, 7)]);
    pool.note(peer, &note(&payload, 1, 5_000));
    pool.serve(peer, &payload, 0);
    assert_eq!(pool.refuse(&payload, lost_race()), Vec::new());
    assert_eq!(
        pool.id(peer, &payload),
        vec![check(&payload, Route::Envelope, None)]
    );
    // Taken after all, so its note was right.
    pool.accept(&payload, 9_000);
    assert_eq!(pool.left(1), 200);
}

/// Its commit came while the note was being checked.
#[test]
fn an_envelope_that_came_during_the_check_of_an_early_note_goes_on() {
    let mut pool = Pool::new();
    let peer = pool.peers(1)[0];
    let payload = payload(1);
    pool.note(peer, &note(&payload, 1, 5_000));
    pool.serve(peer, &payload, 0);
    pool.on_block(NEXT, vec![commit(&payload, 9_000, 7)]);
    assert_eq!(pool.id(peer, &payload), Vec::new());
    assert_eq!(
        pool.refuse(&payload, lost_race()),
        vec![check(&payload, Route::Envelope, None)]
    );
}

/// What refused an envelope ends with its block: another commit for the
/// payload gets its own look, in the next block or in a rival of this one.
#[test]
fn another_commit_gives_a_refused_envelope_another_look() {
    for next_height in [NEXT, NEXT + 1] {
        let mut pool = Pool::new();
        let peer = pool.peers(1)[0];
        let payload = payload(1);
        pool.on_block(NEXT, vec![commit(&payload, 2_000, 7)]);
        pool.id(peer, &payload);
        pool.serve(peer, &payload, 0);
        assert_eq!(pool.refuse(&payload, under_bar()), Vec::new());
        assert_eq!(pool.id(peer, &payload), Vec::new());
        pool.on_block(next_height, vec![commit(&payload, 9_000, 8)]);
        assert_eq!(pool.id(peer, &payload), vec![ask(peer, &payload, 0)]);
    }
}

/// A payload taken shows what it pays, and with that which notes for it are
/// false, whichever of them it was checked with.
#[test]
fn every_note_for_a_payload_taken_is_held_to_its_claim() {
    let mut pool = Pool::new();
    let peer = pool.peers(1)[0];
    let payload = payload(1);
    let truth = claim(&payload, 5_000);
    let another_size = Claim {
        size: truth.size - 1,
        ..truth
    };
    let too_much = Claim {
        fee: truth.fee + 1,
        ..truth
    };
    let first = signed(truth, 1);
    for note in [
        first.clone(),
        signed(another_size, 2),
        signed(too_much, 3),
        signed(truth, 4),
    ] {
        pool.note(peer, &note);
    }
    pool.serve(peer, &payload, 0);
    pool.accept(&payload, 5_000);
    assert_eq!(
        [1, 2, 3, 4].map(|signer| pool.left(signer)),
        [200, 0, 0, 200]
    );
    assert_eq!(pool.book.shelf.notes(10), vec![first]);
}

/// A payload still in doubt when its second look has no verdict costs its key
/// one if it ends without being taken, and no more; one that was mined was
/// good after all.
#[test]
fn a_payload_in_doubt_costs_its_key_one_at_most() {
    for (fate, left) in [
        (Fate::LostRace, 199),
        (Fate::Gone, 199),
        (MINED, 200),
        (Fate::Refused(lost_race()), 199),
    ] {
        let mut pool = Pool::new();
        let peer = pool.peers(1)[0];
        let payload = payload(1);
        pool.note(peer, &note(&payload, 1, 5_000));
        pool.serve(peer, &payload, 0);
        pool.refuse(&payload, lost_race());
        pool.on_block(NEXT + 1, Vec::new());
        let kept = Refused::NoVerdict {
            reason: String::new(),
            kept: true,
        };
        pool.refuse(&payload, kept);
        assert_eq!(pool.left(1), 200);
        pool.settle(&payload, fate.clone());
        assert_eq!(pool.left(1), left, "{fate:?}");
        assert!(pool.book.entries.is_empty(), "{fate:?}");
    }
}

/// Without a verdict the service keeps the payload and the book waits, the
/// next check free to start.
#[test]
fn a_payload_without_a_verdict_is_settled_later() {
    let mut pool = Pool::new();
    let peers = pool.peers(2);
    let (first, second) = (payload(1), payload(2));
    let first_note = note(&first, 1, 5_000);
    pool.note(peers[0], &first_note);
    pool.note(peers[1], &note(&second, 2, 4_000));
    pool.serve(peers[0], &first, 0);
    // One check at a time.
    assert_eq!(pool.serve(peers[1], &second, 0), Vec::new());
    let kept = Refused::NoVerdict {
        reason: String::new(),
        kept: true,
    };
    assert_eq!(
        pool.refuse(&first, kept.clone()),
        vec![check(&second, Route::Note, Some(claim(&second, 4_000)))]
    );
    assert_eq!(pool.left(1), 200);
    // Another submission of it gets no verdict either: its bytes stay.
    assert_eq!(pool.refuse(&first, kept), Vec::new());
    assert_eq!(
        pool.accept(&first, 5_000),
        vec![Action::Send(
            peers[1],
            OutOfBandMessage::Notes(vec![first_note])
        )]
    );
}

/// A peer that does not answer holds nothing up: the next is asked after a
/// few seconds, up to three at a time, and the silent one is given up on.
#[test]
fn the_next_peer_is_asked_while_one_is_silent() {
    let mut pool = Pool::new();
    let peers = pool.peers(MAX_ASKED + 2);
    let payload = payload(1);
    let note = note(&payload, 1, 5_000);
    let started = pool.now;
    let first = pool.note(peers[0], &note);
    assert_eq!(first, vec![ask(peers[0], &payload, 0)]);
    for peer in &peers[1..] {
        assert_eq!(pool.note(*peer, &note), Vec::new());
    }
    let millisecond = Duration::from_millis(1);
    for next in &peers[1..MAX_ASKED] {
        pool.now += ASK_NEXT - millisecond;
        assert_eq!(pool.actions(), Vec::new());
        pool.now += millisecond;
        assert_eq!(pool.actions(), vec![ask(*next, &payload, 0)]);
    }
    pool.now = started + CHUNK_DEADLINE - millisecond;
    assert_eq!(pool.actions(), Vec::new());
    pool.now += millisecond;
    assert_eq!(pool.actions(), vec![ask(peers[MAX_ASKED], &payload, 0)]);
    assert!(!pool.book.entries[&payload.id()].is_served_by(peers[0]));
    assert_eq!(pool.left(1), 200);
}

/// The first peer to send some of a payload serves the rest. What another
/// that was asked sends after that says nothing.
#[test]
fn the_first_peer_to_answer_serves_the_rest() {
    let mut pool = Pool::new();
    let peers = pool.peers(2);
    let payload = payload_of(1, CHUNK_BYTES + 100);
    let note = note(&payload, 1, 1_000_000);
    pool.note(peers[0], &note);
    pool.note(peers[1], &note);
    pool.now += ASK_NEXT;
    assert_eq!(pool.actions(), vec![ask(peers[1], &payload, 0)]);
    assert_eq!(
        pool.serve(peers[1], &payload, 0),
        vec![ask(peers[1], &payload, CHUNK_BYTES as u32)]
    );
    assert_eq!(pool.serve(peers[0], &payload, 0), Vec::new());
    assert_eq!(pool.book.peers[&peers[0]].stalls, 0);
    assert_eq!(
        pool.serve(peers[1], &payload, CHUNK_BYTES),
        vec![check(&payload, Route::Note, Some(note.claim))]
    );
}

/// Of the peers that announced a payload, the one that left fewest
/// undelivered is asked first, then one this node dialed: anyone can dial
/// this node.
#[test]
fn a_peer_that_delivers_is_asked_first() {
    let mut pool = Pool::new();
    let [stranger, dialed] = [PeerId::random(), PeerId::random()];
    pool.book.on_peer_joined(stranger, false, pool.now);
    pool.book.on_peer_joined(dialed, true, pool.now);
    pool.actions();
    let announced = |pool: &mut Pool, payload: &Payload| {
        let notes = OutOfBandMessage::Notes(vec![note(payload, 1, 5_000)]);
        for peer in [stranger, dialed] {
            pool.book.on_message(peer, notes.clone(), pool.now);
        }
        pool.actions()
    };
    let [first, second, third] = [1, 2, 3].map(payload);
    assert_eq!(announced(&mut pool, &first), vec![ask(dialed, &first, 0)]);
    // It has the payload no longer, so from now on the other goes first.
    let gone = OutOfBandMessage::NotFound(first.id());
    assert_eq!(pool.tell(dialed, gone), vec![ask(stranger, &first, 0)]);
    pool.serve(stranger, &first, 0);
    pool.accept(&first, 5_000);
    assert_eq!(
        announced(&mut pool, &second),
        vec![ask(stranger, &second, 0)]
    );
    // Until it delivers one.
    pool.now += ASK_NEXT;
    assert_eq!(pool.actions(), vec![ask(dialed, &second, 0)]);
    pool.serve(dialed, &second, 0);
    pool.accept(&second, 5_000);
    assert_eq!(announced(&mut pool, &third), vec![ask(dialed, &third, 0)]);
}

/// A peer may pass a note on without having its payload. That costs the
/// note's key nothing while another peer delivers it, and something when
/// none does.
#[test]
fn a_payload_no_peer_delivered_waits_for_another() {
    let mut pool = Pool::with_work(vec![(hash_of(1), 1)]);
    let peers = pool.peers(3);
    let payloads = [payload(1), payload(2), payload(3)];
    let notes = payloads.each_ref().map(|payload| note(payload, 1, 5_000));
    for (peer, note) in peers.iter().zip(&notes[..2]) {
        assert_eq!(pool.note(*peer, note).len(), 1);
    }
    pool.now += CHUNK_DEADLINE;
    assert_eq!(pool.actions(), Vec::new());
    // Both are still held against the key, so a third has no room.
    assert_eq!(pool.note(peers[2], &notes[2]), Vec::new());
    pool.now += SOURCE_WAIT - Duration::from_millis(1);
    assert_eq!(pool.actions(), Vec::new());
    assert_eq!(pool.left(1), 2);
    // The first comes from another peer in time.
    assert_eq!(
        pool.note(peers[1], &notes[0]),
        vec![ask(peers[1], &payloads[0], 0)]
    );
    pool.serve(peers[1], &payloads[0], 0);
    let actions = pool.accept(&payloads[0], 5_000);
    assert!(actions.contains(&ask(peers[2], &payloads[2], 0)));
    assert_eq!(pool.left(1), 2);
    // The second does not.
    pool.now += Duration::from_millis(1);
    assert_eq!(pool.actions(), Vec::new());
    assert!(!pool.book.entries.contains_key(&payloads[1].id()));
    assert_eq!(pool.left(1), 1);
}

/// A peer that goes in the middle of a payload and comes back sends its
/// notes again.
#[test]
fn a_peer_that_comes_back_is_asked_again() {
    let mut pool = Pool::new();
    let peer = pool.peers(1)[0];
    let payload = payload(1);
    let note = note(&payload, 1, 5_000);
    pool.note(peer, &note);
    pool.book.on_peer_left(peer, pool.now);
    assert_eq!(pool.actions(), Vec::new());
    pool.now += SOURCE_WAIT - Duration::from_millis(1);
    pool.book.on_peer_joined(peer, false, pool.now);
    assert_eq!(pool.actions(), pool_idle(&[peer]));
    assert_eq!(pool.note(peer, &note), vec![ask(peer, &payload, 0)]);
    pool.serve(peer, &payload, 0);
    pool.accept(&payload, 5_000);
    assert_eq!(pool.left(1), 200);
}

/// A peer that says nothing, that stops after a part of the payload, or that
/// has another size of it, three times in a row.
#[test]
fn three_payloads_in_a_row_undelivered_shun_a_peer() {
    let failures: [fn(&mut Pool, PeerId, &Payload); 3] = [
        |pool, _, _| pool.now += CHUNK_DEADLINE,
        |pool, peer, payload| {
            pool.serve(peer, payload, 0);
            pool.now += CHUNK_DEADLINE;
        },
        |pool, peer, payload| {
            let chunk = Chunk {
                id: payload.id(),
                size: payload.size() as u32 + 1,
                offset: 0,
                bytes: payload.bytes()[..CHUNK_BYTES].to_vec(),
            };
            pool.tell(peer, OutOfBandMessage::Payload(chunk));
        },
    ];
    for fail in failures {
        let mut pool = Pool::new();
        let peer = pool.peers(1)[0];
        let announce = |pool: &mut Pool, seed: u8| {
            let payload = payload_of(seed, CHUNK_BYTES + 100);
            pool.note(peer, &note(&payload, 1, 1_000_000));
            payload
        };
        for seed in 1..=2 {
            let payload = announce(&mut pool, seed);
            fail(&mut pool, peer, &payload);
            pool.actions();
        }
        // One delivered whole starts the count again.
        let delivered = announce(&mut pool, 3);
        pool.serve(peer, &delivered, 0);
        pool.serve(peer, &delivered, CHUNK_BYTES);
        pool.accept(&delivered, 1_000_000);
        for seed in 4..=6 {
            assert!(pool.book.peers.contains_key(&peer), "{seed}");
            let payload = announce(&mut pool, seed);
            fail(&mut pool, peer, &payload);
            pool.actions();
        }
        assert!(!pool.book.peers.contains_key(&peer));
    }
}

/// A large package dripped in just inside each chunk's deadline ends at the
/// whole payload's.
#[test]
fn a_slow_drip_ends_with_the_whole_deadline() {
    let mut pool = Pool::new();
    pool.book.settings.max_payload_bytes = 8_000_000;
    let peer = pool.peers(1)[0];
    let transactions = (0..4)
        .map(|vout| tx_with(&[coin(1, vout)], &ScriptBuf::new(), &[1_000], 900_000))
        .collect();
    let payload = Payload::from_transactions(transactions).unwrap();
    let whole = FETCH_DEADLINE + Duration::from_secs(payload.size().div_ceil(32 * 1024));
    let started = pool.now;
    pool.note(peer, &note(&payload, 1, 4_000_000));
    let mut offset = 0;
    while pool.now.duration_since(started) < whole {
        assert!(pool.book.entries.contains_key(&payload.id()));
        pool.serve(peer, &payload, offset);
        offset += CHUNK_BYTES;
        assert!(offset < payload.size() as usize, "it came in time");
        pool.now += CHUNK_DEADLINE - Duration::from_secs(1);
    }
    pool.actions();
    let stage = &pool.book.entries[&payload.id()].stage;
    assert!(matches!(stage, Stage::Queued), "{stage:?}");
    pool.now += SOURCE_WAIT;
    pool.actions();
    assert!(pool.book.entries.is_empty());
    assert_eq!(pool.left(1), 199);
}

/// A payload that left the peer's shelf since: nobody's fault.
#[test]
fn a_payload_no_longer_served_costs_nothing() {
    let mut pool = Pool::new();
    let peers = pool.peers(2);
    let payload = payload(1);
    let note = note(&payload, 1, 5_000);
    pool.note(peers[0], &note);
    // From a peer that was not asked it says nothing.
    pool.tell(peers[1], OutOfBandMessage::NotFound(payload.id()));
    assert_eq!(pool.book.entries.len(), 1);
    pool.tell(peers[0], OutOfBandMessage::NotFound(payload.id()));
    assert!(pool.book.entries.is_empty());
    assert_eq!(pool.left(1), 200);
    assert!(pool.book.peers.contains_key(&peers[0]));
}

/// A peer that goes in the middle leaves its payload to the next.
#[test]
fn a_peer_that_leaves_is_asked_for_nothing_more() {
    let mut pool = Pool::new();
    let peers = pool.peers(2);
    let (first, second) = (payload(1), payload(2));
    let first_note = note(&first, 1, 5_000);
    pool.note(peers[0], &first_note);
    pool.note(peers[0], &note(&second, 2, 4_000));
    pool.note(peers[1], &first_note);
    pool.book.on_peer_left(peers[0], pool.now);
    assert_eq!(pool.actions(), vec![ask(peers[1], &first, 0)]);
    // The one it had not been asked for is dropped, at no cost.
    assert!(!pool.book.entries.contains_key(&second.id()));
    assert_eq!((pool.left(1), pool.left(2)), (200, 200));
}

/// One at a time from a peer, the highest claimed fee first.
#[test]
fn the_notes_that_pay_most_are_fetched_first() {
    let mut pool = Pool::new();
    let peers = pool.peers(5);
    let payloads: Vec<Payload> = (1..=6).map(payload).collect();
    // Two from one peer.
    for (index, payload) in payloads[..2].iter().enumerate() {
        let note = note(payload, 1, 5_000 + index as u64);
        pool.book
            .on_message(peers[0], OutOfBandMessage::Notes(vec![note]), pool.now);
    }
    assert_eq!(pool.actions(), vec![ask(peers[0], &payloads[1], 0)]);
    // One each from four more.
    for (index, payload) in payloads[2..].iter().enumerate() {
        let note = note(payload, 1, 6_000 + index as u64);
        pool.book.on_message(
            peers[index + 1],
            OutOfBandMessage::Notes(vec![note]),
            pool.now,
        );
    }
    assert_eq!(
        pool.actions(),
        vec![
            ask(peers[4], &payloads[5], 0),
            ask(peers[3], &payloads[4], 0),
            ask(peers[2], &payloads[3], 0),
            ask(peers[1], &payloads[2], 0),
        ]
    );
}

/// Every peer may be asked for the first bytes of a payload, which takes no
/// room. The rest of a large one comes for four at a time.
#[test]
fn large_payloads_come_four_at_a_time() {
    let mut pool = Pool::new();
    let peers = pool.peers(MAX_NOTE_FETCHES + 1);
    let payloads: Vec<Payload> = (1..)
        .map(|seed| payload_of(seed, CHUNK_BYTES + 100))
        .take(peers.len())
        .collect();
    for (peer, payload) in peers.iter().zip(&payloads) {
        let asked = pool.note(*peer, &note(payload, 1, 1_000_000));
        assert_eq!(asked, vec![ask(*peer, payload, 0)]);
    }
    let rest = |index: usize| ask(peers[index], &payloads[index], CHUNK_BYTES as u32);
    for index in 0..MAX_NOTE_FETCHES {
        let asked = pool.serve(peers[index], &payloads[index], 0);
        assert_eq!(asked, vec![rest(index)]);
    }
    let last = MAX_NOTE_FETCHES;
    assert_eq!(pool.serve(peers[last], &payloads[last], 0), Vec::new());
    // One being checked still takes up its place; one taken makes room.
    let checked = claim(&payloads[0], 1_000_000);
    assert_eq!(
        pool.serve(peers[0], &payloads[0], CHUNK_BYTES),
        vec![check(&payloads[0], Route::Note, Some(checked))]
    );
    let actions = pool.accept(&payloads[0], 1_000_000);
    assert!(actions.contains(&rest(last)), "{actions:?}");
}

/// What waits for room is not late: its time starts when it goes on.
#[test]
fn a_payload_that_waits_for_room_is_not_late() {
    let mut pool = Pool::new();
    let peers = pool.peers(MAX_NOTE_FETCHES + 1);
    let payloads: Vec<Payload> = (1..)
        .map(|seed| payload_of(seed, CHUNK_BYTES + 100))
        .take(peers.len())
        .collect();
    for (peer, payload) in peers.iter().zip(&payloads) {
        pool.note(*peer, &note(payload, 1, 1_000_000));
    }
    for (peer, payload) in peers.iter().zip(&payloads) {
        pool.serve(*peer, payload, 0);
    }
    // The four before it stop.
    let (peer, last) = (peers[MAX_NOTE_FETCHES], &payloads[MAX_NOTE_FETCHES]);
    pool.now += CHUNK_DEADLINE;
    let rest = ask(peer, last, CHUNK_BYTES as u32);
    assert_eq!(pool.actions(), vec![rest]);
    pool.now += CHUNK_DEADLINE - Duration::from_millis(1);
    assert_eq!(
        pool.serve(peer, last, CHUNK_BYTES),
        vec![check(last, Route::Note, Some(claim(last, 1_000_000)))]
    );
}

/// While as many payloads as there is room for wait for their check, no peer
/// is asked for another.
#[test]
fn nothing_more_is_fetched_while_checks_wait() {
    for (waiting, is_asked) in [(MAX_NOTE_FETCHES - 1, true), (MAX_NOTE_FETCHES, false)] {
        let mut pool = Pool::new();
        let peers = pool.peers(waiting + 1);
        for (seed, peer) in (1..).zip(&peers[..waiting]) {
            let payload = payload(seed);
            pool.note(*peer, &note(&payload, 1, 9_000));
            pool.serve(*peer, &payload, 0);
        }
        let next = payload(100);
        let asked = pool.note(peers[waiting], &note(&next, 1, 5_000));
        assert_eq!(!asked.is_empty(), is_asked);
        // One taken makes room.
        let actions = pool.accept(&payload(1), 9_000);
        assert_eq!(actions.contains(&ask(peers[waiting], &next, 0)), !is_asked);
    }
}

#[test]
fn the_queue_keeps_the_notes_that_pay_most() {
    let mut pool = Pool::new();
    // The peer is being asked for one already, so the rest wait.
    let peer = pool.peers(1)[0];
    pool.note(peer, &note(&payload(1), 1, 100_000));
    for index in 0..MAX_QUEUED_NOTES as u32 {
        pool.note(peer, &note(&small(index), 1, 5_000 + u64::from(index)));
    }
    assert_eq!(pool.book.entries.len(), MAX_QUEUED_NOTES + 1);
    // One that pays less than all of them does not come in.
    let poor = small(10_000);
    pool.note(peer, &note(&poor, 1, 4_999));
    assert!(!pool.book.entries.contains_key(&poor.id()));
    // One that pays more takes the place of the poorest.
    let rich = small(20_000);
    pool.note(peer, &note(&rich, 1, 9_000));
    assert_eq!(pool.book.entries.len(), MAX_QUEUED_NOTES + 1);
    assert!(pool.book.entries.contains_key(&rich.id()));
    assert!(!pool.book.entries.contains_key(&small(0).id()));
    assert!(pool.book.entries.contains_key(&small(1).id()));
}

/// A high claim costs nothing until it is checked, so a key with more notes
/// waiting than it may lose is the first to make room.
#[test]
fn one_key_does_not_push_out_the_notes_of_others() {
    // Key 2 may lose as many as wait here, key 1 one fewer.
    let work = |left: usize| left as u64 / 2;
    let mut pool = Pool::with_work(vec![
        (hash_of(1), work(MAX_QUEUED_NOTES - 2)),
        (hash_of(2), work(MAX_QUEUED_NOTES)),
    ]);
    let peer = pool.peers(1)[0];
    pool.note(peer, &note(&payload(1), 2, 100_000));
    let modest = small(0);
    pool.note(peer, &note(&modest, 2, 5_000));
    for index in 1..MAX_QUEUED_NOTES as u32 {
        pool.note(peer, &note(&small(index), 1, 50_000 + u64::from(index)));
    }
    assert_eq!(pool.book.entries.len(), MAX_QUEUED_NOTES + 1);
    pool.note(peer, &note(&small(1_000), 1, 90_000));
    assert_eq!(pool.book.entries.len(), MAX_QUEUED_NOTES + 1);
    assert!(pool.book.entries.contains_key(&modest.id()));
    assert!(!pool.book.entries.contains_key(&small(1).id()));
}

/// Checking a signature costs this node, so it checks only so many for one
/// peer.
#[test]
fn a_peer_has_only_so_many_signatures_checked() {
    let mut pool = Pool::new();
    let peers = pool.peers(2);
    let payload = payload(1);
    let note = note(&payload, 1, 5_000);
    let now = pool.now;
    let mut checked = |peer: &PeerId, now: Instant| {
        let known = pool.book.peers.get_mut(peer).unwrap();
        (0..=SIGNATURE_BURST)
            .take_while(|_| known.may_check(now))
            .count() as u64
    };
    assert_eq!(checked(&peers[0], now), SIGNATURE_BURST);
    assert_eq!(pool.note(peers[0], &note), Vec::new());
    // Another peer's are its own.
    assert_eq!(pool.note(peers[1], &note), vec![ask(peers[1], &payload, 0)]);
    // A note checked once is not checked again.
    pool.note(peers[0], &note);
    assert!(pool.book.entries[&payload.id()].is_served_by(peers[0]));
    pool.now += Duration::from_millis(1_000 / SIGNATURES_PER_SECOND);
    let second = self::payload(2);
    let actions = pool.note(peers[0], &self::note(&second, 1, 5_000));
    assert_eq!(actions, vec![ask(peers[0], &second, 0)]);
}

/// Notes stay out until the tip and the week's work are known, and then
/// every peer is asked for what it has.
#[test]
fn peers_are_asked_for_their_notes() {
    let now = Instant::now();
    let mut book = NoteBook::new(settings(), None, Shelf::default(), uncounted());
    let mut pool = {
        let first = PeerId::random();
        book.on_peer_joined(first, false, now);
        let mut pool = Pool { book, now };
        assert_eq!(pool.actions(), Vec::new());
        assert_eq!(pool.note(first, &note(&payload(1), 1, 5_000)), Vec::new());
        pool.book.on_tip(tip(NEXT, Vec::new()), now);
        assert_eq!(pool.actions(), Vec::new());
        pool.book.on_work(ShareWork::of([(hash_of(1), 100)]), now);
        assert_eq!(pool.actions(), pool_idle(&[first]));
        pool.now += Duration::from_secs(60);
        let second = PeerId::random();
        pool.book.on_peer_joined(second, false, pool.now);
        assert_eq!(pool.actions(), pool_idle(&[second]));
        // Ten minutes after the first question, the peer asked longest ago.
        pool.now += ASK_EVERY - Duration::from_secs(61);
        assert_eq!(pool.actions(), Vec::new());
        pool.now += Duration::from_secs(1);
        assert_eq!(pool.actions(), pool_idle(&[first]));
        pool.now += ASK_EVERY;
        assert_eq!(pool.actions(), pool_idle(&[second]));
        pool
    };
    // More work changes nothing.
    pool.book
        .on_work(ShareWork::of([(hash_of(1), 101)]), pool.now);
    assert_eq!(pool.actions(), Vec::new());
}

/// A workless question from on_work does not move the ten-minute round.
#[test]
fn a_workless_question_does_not_move_the_round_clock() {
    let mut pool = Pool::with_work(Vec::new());
    let peers = pool.peers(2);
    pool.now += ASK_EVERY;
    let round = pool.actions();
    assert_eq!(round.len(), 1, "{round:?}");
    assert!(matches!(
        round[0],
        Action::Send(_, OutOfBandMessage::GetNotes)
    ));
    pool.now += Duration::from_secs(9 * 60);
    let payload = payload(1);
    let note = note(&payload, 1, 5_000);
    assert_eq!(pool.note(peers[0], &note), Vec::new());
    pool.book
        .on_work(ShareWork::of([(hash_of(1), 100)]), pool.now);
    assert_eq!(
        pool.book.take_actions(),
        vec![Action::Send(peers[0], OutOfBandMessage::GetNotes)]
    );
    pool.now += Duration::from_secs(60) - Duration::from_secs(1);
    assert_eq!(pool.actions(), Vec::new());
    pool.now += Duration::from_secs(1);
    assert_eq!(
        pool.actions(),
        vec![Action::Send(peers[1], OutOfBandMessage::GetNotes)]
    );
}

/// A peer that joins nine minutes after the round does not move its clock.
#[test]
fn a_late_peer_joining_does_not_move_the_round_clock() {
    let mut pool = Pool::with_work(Vec::new());
    let first = pool.peers(1)[0];
    pool.now += ASK_EVERY;
    assert_eq!(
        pool.actions(),
        vec![Action::Send(first, OutOfBandMessage::GetNotes)]
    );
    pool.now += Duration::from_secs(9 * 60);
    let second = PeerId::random();
    pool.book.on_peer_joined(second, false, pool.now);
    assert_eq!(
        pool.actions(),
        vec![Action::Send(second, OutOfBandMessage::GetNotes)]
    );
    pool.now += Duration::from_secs(60) - Duration::from_secs(1);
    assert_eq!(pool.actions(), Vec::new());
    pool.now += Duration::from_secs(1);
    assert_eq!(
        pool.actions(),
        vec![Action::Send(first, OutOfBandMessage::GetNotes)]
    );
}

/// A count while there is no template asks nobody for a workless key; the
/// peers are asked when the template comes back.
#[test]
fn a_workless_key_waits_for_a_template_before_its_peer_is_asked() {
    let mut pool = Pool::with_work(Vec::new());
    let peers = pool.peers(2);
    let payload = payload(1);
    let note = note(&payload, 1, 5_000);
    assert_eq!(pool.note(peers[0], &note), Vec::new());
    pool.book.on_tip(None, pool.now);
    assert_eq!(pool.actions(), Vec::new());
    pool.book
        .on_work(ShareWork::of([(hash_of(1), 100)]), pool.now);
    assert_eq!(pool.book.take_actions(), Vec::new());
    pool.book.on_tip(tip(NEXT, Vec::new()), pool.now);
    let actions = pool.book.take_actions();
    assert_eq!(told(actions, &OutOfBandMessage::GetNotes), sorted(&peers));
}

/// An envelope's bytes are taken from any peer that has them once its
/// commit is in the newest block, and go on by id.
#[test]
fn an_envelope_goes_through_the_pool_by_its_id() {
    let mut pool = Pool::new();
    let peers = pool.peers(2);
    let payload = payload(1);
    let commit = commit(&payload, 9_000, 7);
    pool.book.on_tip(tip(NEXT + 1, vec![commit]), pool.now);
    assert_eq!(
        pool.tell(peers[0], OutOfBandMessage::Inventory(vec![payload.id()])),
        vec![ask(peers[0], &payload, 0)]
    );
    assert_eq!(
        pool.serve(peers[0], &payload, 0),
        vec![check(&payload, Route::Envelope, None)]
    );
    let told = OutOfBandMessage::Inventory(vec![payload.id()]);
    assert_eq!(
        pool.accept(&payload, 9_000),
        vec![Action::Send(peers[1], told.clone())]
    );
    assert_eq!(pool.book.shelf.notes(10), Vec::new());
    // A peer that comes now hears of it too.
    let third = PeerId::random();
    pool.book.on_peer_joined(third, false, pool.now);
    assert!(pool.actions().contains(&Action::Send(third, told)));
    // After the next block nobody takes it any more.
    pool.book.on_tip(tip(NEXT + 2, Vec::new()), pool.now);
    assert!(pool.book.shelf.is_empty());
    assert!(pool.book.entries.is_empty());
}

/// A peer may see the block before this node does.
#[test]
fn an_id_sent_before_its_block_waits_for_it() {
    let mut pool = Pool::new();
    let peers = pool.peers(2);
    let (payload, unknown) = (payload(1), payload(2));
    let ids = OutOfBandMessage::Inventory(vec![payload.id(), unknown.id()]);
    assert_eq!(pool.tell(peers[0], ids), Vec::new());
    pool.book
        .on_tip(tip(NEXT + 1, vec![commit(&payload, 9_000, 7)]), pool.now);
    assert_eq!(pool.actions(), vec![ask(peers[0], &payload, 0)]);
    // An id no commit of that block names is forgotten with it.
    assert!(pool.book.early.is_empty());
}

/// Each peer has room for the ids it sends early, which no other can fill.
#[test]
fn the_ids_of_one_peer_leave_room_for_anothers() {
    let mut pool = Pool::new();
    let peers = pool.peers(2);
    let (last, past) = (payload(1), payload(2));
    let mut ids: Vec<Txid> = (1..MAX_EARLY_IDS as u32)
        .map(|index| small(index).id())
        .collect();
    ids.push(last.id());
    pool.tell(peers[0], OutOfBandMessage::Inventory(ids));
    pool.tell(peers[0], OutOfBandMessage::Inventory(vec![past.id()]));
    pool.tell(peers[1], OutOfBandMessage::Inventory(vec![past.id()]));
    let commits = vec![commit(&last, 9_000, 7), commit(&past, 8_000, 7)];
    pool.book.on_tip(tip(NEXT + 1, commits), pool.now);
    assert_eq!(
        pool.actions(),
        vec![ask(peers[0], &last, 0), ask(peers[1], &past, 0)]
    );
}

/// An envelope's bytes are late after the next block, so notes that take
/// their time never keep it waiting, not even at the peer that sends one.
#[test]
fn slow_notes_do_not_hold_up_an_envelope() {
    let mut pool = Pool::new();
    let peers = pool.peers(MAX_NOTE_FETCHES);
    let urgent = payload(100);
    pool.on_block(NEXT, vec![commit(&urgent, 9_000, 7)]);
    for (seed, peer) in (1..).zip(&peers) {
        let payload = payload_of(seed, CHUNK_BYTES + 100);
        pool.note(*peer, &note(&payload, 1, 1_000_000));
        let asked = pool.serve(*peer, &payload, 0);
        assert_eq!(asked, vec![ask(*peer, &payload, CHUNK_BYTES as u32)]);
    }
    assert_eq!(pool.id(peers[0], &urgent), vec![ask(peers[0], &urgent, 0)]);
}

/// Envelopes have more room than notes, but not without end.
#[test]
fn so_many_envelopes_are_fetched_at_once() {
    let mut pool = Pool::new();
    let peers = pool.peers(MAX_ENVELOPE_FETCHES + 1);
    let payloads: Vec<Payload> = (1..)
        .map(|seed| payload_of(seed, CHUNK_BYTES + 100))
        .take(peers.len())
        .collect();
    let commits = payloads
        .iter()
        .map(|payload| commit(payload, 9_000, 7))
        .collect();
    pool.on_block(NEXT, commits);
    let rest = |index: usize| ask(peers[index], &payloads[index], CHUNK_BYTES as u32);
    let last = MAX_ENVELOPE_FETCHES;
    for (index, (peer, payload)) in peers.iter().zip(&payloads).enumerate() {
        assert_eq!(pool.id(*peer, payload), vec![ask(*peer, payload, 0)]);
        let expected = if index < last {
            vec![rest(index)]
        } else {
            Vec::new()
        };
        assert_eq!(pool.serve(*peer, payload, 0), expected);
    }
    pool.serve(peers[0], &payloads[0], CHUNK_BYTES);
    let actions = pool.accept(&payloads[0], 9_000);
    assert!(actions.contains(&rest(last)), "{actions:?}");
}

/// Anyone may sign notes for a payload that others committed to. They keep
/// its envelope waiting neither by their place in line, nor by a key with no
/// room left, nor by their number.
#[test]
fn an_envelope_goes_ahead_of_the_notes_for_its_payload() {
    let work = (1..=9).map(|seed| (hash_of(seed), if seed == 1 { 1 } else { 100 }));
    let mut pool = Pool::with_work(work.collect());
    let peers = pool.peers(4);
    let urgent = payload(100);
    pool.on_block(NEXT, vec![commit(&urgent, 9_000, 7)]);
    // Key 1 has as much under way as it may lose.
    for (seed, peer) in (1..).zip(&peers[..2]) {
        assert_eq!(pool.note(*peer, &note(&payload(seed), 1, 5_000)).len(), 1);
    }
    for signer in 1..=MAX_WANTS as u8 + 1 {
        let asked = pool.note(peers[2], &note(&urgent, signer, 5_000));
        assert_eq!(asked, Vec::new());
    }
    assert_eq!(pool.book.entries[&urgent.id()].wants.len(), MAX_WANTS);
    // The peer that sent the notes has the payload as well as any.
    let asked = pool.id(peers[3], &urgent);
    assert_eq!(asked, vec![ask(peers[2], &urgent, 0)]);
    assert_eq!(
        pool.serve(peers[2], &urgent, 0),
        vec![check(&urgent, Route::Envelope, None)]
    );
}

/// Burning more for the same id under a false size keeps no payload out: the
/// bytes of any size a commit gives it are taken, and their hash decides.
#[test]
fn a_commit_with_a_false_size_does_not_keep_the_payload_out() {
    let payload = payload(1);
    let size = payload.size() as u32;
    for false_size in [65, size - 1, size + 1] {
        let mut rival = commit(&payload, 9_000, 7);
        rival.note.size = false_size;
        let mut pool = Pool::new();
        let peers = pool.peers(2);
        pool.on_block(NEXT, vec![commit(&payload, 2_000, 7), rival]);
        assert_eq!(
            pool.id(peers[0], &payload),
            vec![ask(peers[0], &payload, 0)]
        );
        assert_eq!(
            pool.serve(peers[0], &payload, 0),
            vec![check(&payload, Route::Envelope, None)]
        );
        let message = OutOfBandMessage::Inventory(vec![payload.id()]);
        let actions = pool.accept(&payload, 2_000);
        assert_eq!(told(actions, &message), peers[1..]);
        // A size that none gives it is not taken.
        let mut pool = Pool::new();
        let peer = pool.peers(1)[0];
        pool.on_block(NEXT, vec![rival]);
        pool.id(peer, &payload);
        assert_eq!(pool.serve(peer, &payload, 0), Vec::new());
        let stage = &pool.book.entries[&payload.id()].stage;
        assert!(matches!(stage, Stage::Queued), "{stage:?}");
    }
}

/// A peer that sent the id alone serves the payload by its note once the
/// envelope is late.
#[test]
fn a_peer_that_sent_the_id_serves_the_payload_for_a_note() {
    let mut pool = Pool::new();
    let peers = pool.peers(2);
    let payload = payload(1);
    let note = note(&payload, 1, 5_000);
    pool.on_block(NEXT, vec![commit(&payload, 9_000, 7)]);
    pool.id(peers[0], &payload);
    pool.note(peers[1], &note);
    pool.on_block(NEXT + 1, Vec::new());
    assert_eq!(
        pool.serve(peers[0], &payload, 0),
        vec![check(&payload, Route::Note, Some(note.claim))]
    );
}

/// A payload fetched for an envelope that goes on for a note counts among
/// what the note's key has under way.
#[test]
fn a_note_that_takes_over_from_an_envelope_needs_room() {
    // Key 1 may have two under way.
    let mut pool = Pool::with_work(vec![(hash_of(1), 1)]);
    let peers = pool.peers(4);
    let [first, second, third, urgent] = [1, 2, 3, 4].map(payload);
    pool.on_block(NEXT, vec![commit(&urgent, 9_000, 7)]);
    pool.note(peers[0], &note(&first, 1, 5_000));
    pool.note(peers[1], &note(&second, 1, 5_000));
    assert_eq!(pool.note(peers[2], &note(&third, 1, 5_000)), Vec::new());
    pool.id(peers[3], &urgent);
    let by_note = note(&urgent, 1, 5_000);
    pool.note(peers[3], &by_note);
    // Its bytes come while the first is checked, and then the next block.
    pool.serve(peers[0], &first, 0);
    assert_eq!(pool.serve(peers[3], &urgent, 0), Vec::new());
    pool.on_block(NEXT + 1, Vec::new());
    let actions = pool.accept(&first, 5_000);
    assert!(actions.contains(&check(&urgent, Route::Note, Some(by_note.claim))));
    assert!(!actions.contains(&ask(peers[2], &third, 0)));
    // The third has its turn after it.
    let actions = pool.accept(&urgent, 5_000);
    assert!(actions.contains(&ask(peers[2], &third, 0)), "{actions:?}");
}

/// A payload announced both ways goes on with its note once its envelope is
/// late, to the peers that know of none.
#[test]
fn a_payload_goes_on_with_its_note_after_its_envelope() {
    let mut pool = Pool::new();
    let peers = pool.peers(3);
    let payload = payload(1);
    let note = note(&payload, 1, 5_000);
    pool.on_block(NEXT, vec![commit(&payload, 9_000, 7)]);
    pool.id(peers[0], &payload);
    pool.note(peers[1], &note);
    pool.serve(peers[0], &payload, 0);
    let by_id = OutOfBandMessage::Inventory(vec![payload.id()]);
    let actions = pool.accept(&payload, 9_000);
    assert_eq!(told(actions, &by_id), peers[2..]);
    assert_eq!(pool.book.shelf.notes(10), Vec::new());

    let by_note = OutOfBandMessage::Notes(vec![note.clone()]);
    let actions = pool.on_block(NEXT + 1, Vec::new());
    assert_eq!(told(actions, &by_note), sorted(&[peers[0], peers[2]]));
    assert_eq!(pool.book.shelf.notes(10), vec![note.clone()]);
    // And ends with the note.
    let expiry = note.claim.expiry;
    assert_eq!(pool.on_block(expiry, Vec::new()), Vec::new());
    assert_eq!(pool.book.shelf.len(), 1);
    pool.on_block(expiry + 1, Vec::new());
    assert!(pool.book.shelf.is_empty());
    assert!(pool.book.entries.is_empty());
}

/// The node lost touch with its own for a moment: the newest block's commits
/// are still the ones it knew.
#[test]
fn envelopes_stay_open_while_there_is_no_template() {
    let mut pool = Pool::new();
    let peers = pool.peers(2);
    let (live, coming) = (payload(1), payload(2));
    let commits = vec![commit(&live, 9_000, 7), commit(&coming, 8_000, 7)];
    pool.on_block(NEXT, commits.clone());
    pool.id(peers[0], &live);
    pool.serve(peers[0], &live, 0);
    pool.accept(&live, 9_000);
    pool.book.on_tip(None, pool.now);
    // Nothing is fetched meanwhile.
    assert_eq!(pool.id(peers[1], &coming), Vec::new());
    let actions = pool.on_block(NEXT, commits);
    assert!(actions.contains(&ask(peers[1], &coming, 0)), "{actions:?}");
    assert!(pool.book.shelf.chunk(&peers[0], &live.id(), 0).is_some());
}

/// The bytes are late once the next block is found, wherever they are.
#[test]
fn an_envelope_ends_with_the_next_block() {
    let fetching = payload(1);
    let checking = payload(2);
    let mut pool = Pool::new();
    let peers = pool.peers(3);
    let commits = vec![commit(&fetching, 9_000, 7), commit(&checking, 8_000, 7)];
    pool.book.on_tip(tip(NEXT + 1, commits), pool.now);
    pool.tell(peers[0], OutOfBandMessage::Inventory(vec![fetching.id()]));
    pool.tell(peers[1], OutOfBandMessage::Inventory(vec![checking.id()]));
    pool.serve(peers[1], &checking, 0);
    pool.book.on_tip(tip(NEXT + 2, Vec::new()), pool.now);
    assert!(!pool.book.entries.contains_key(&fetching.id()));
    // The service had it in time and holds it, but no peer takes it now.
    assert_eq!(pool.accept(&checking, 8_000), Vec::new());
    assert!(pool.book.entries.is_empty());
    assert!(pool.book.shelf.is_empty());
}

/// Envelopes go before notes, whose bytes can wait, by the amount burned:
/// to be fetched, and to be checked.
#[test]
fn envelopes_go_first_by_the_amount_burned() {
    let mut pool = Pool::new();
    let peers = pool.peers(2);
    let (small, large, noted) = (payload(1), payload(2), payload(3));
    let commits = vec![commit(&small, 2_000, 7), commit(&large, 3_000, 7)];
    pool.on_block(NEXT, commits);
    let first = OutOfBandMessage::Notes(vec![note(&noted, 1, 1_000_000)]);
    pool.book.on_message(peers[0], first, pool.now);
    let ids = OutOfBandMessage::Inventory(vec![small.id(), large.id()]);
    assert_eq!(
        pool.tell(peers[0], ids),
        vec![ask(peers[0], &large, 0), ask(peers[0], &noted, 0)]
    );
    assert_eq!(pool.id(peers[1], &small), vec![ask(peers[1], &small, 0)]);
    // All three are here while the first of them is checked.
    pool.serve(peers[1], &small, 0);
    pool.serve(peers[0], &noted, 0);
    pool.serve(peers[0], &large, 0);
    let next = |actions: Vec<Action>| match &actions[..] {
        [Action::Check { payload, .. }] => payload.id(),
        other => panic!("{other:?}"),
    };
    assert_eq!(next(pool.refuse(&small, under_bar())), large.id());
    assert_eq!(next(pool.refuse(&large, under_bar())), noted.id());
}

/// An envelope under its doubled bar may still clear a note's.
#[test]
fn a_note_behind_an_envelope_under_its_bar_is_tried() {
    let mut pool = Pool::new();
    let peer = pool.peers(1)[0];
    let payload = payload(1);
    let note = note(&payload, 1, 5_000);
    pool.book
        .on_tip(tip(NEXT, vec![commit(&payload, 9_000, 7)]), pool.now);
    pool.tell(peer, OutOfBandMessage::Inventory(vec![payload.id()]));
    pool.note(peer, &note);
    pool.serve(peer, &payload, 0);
    assert_eq!(
        pool.refuse(&payload, under_bar()),
        vec![check(&payload, Route::Note, Some(note.claim))]
    );
    pool.refuse(&payload, under_bar());
    assert!(pool.book.entries.is_empty());
    assert_eq!(pool.left(1), 199);
}

/// The operator's payload goes out under this node's own key once the
/// service took it.
#[test]
fn the_operators_payload_is_announced_with_the_nodes_key() {
    let mut pool = Pool::new();
    let peer = pool.peers(1)[0];
    let payload = payload(1);
    let (actions, mut answer) = pool.submit(&payload, Announce::Fast);
    let checked = Claim {
        id: payload.id(),
        fee: 0,
        size: payload.size() as u32,
        expiry: u32::MAX,
    };
    assert_eq!(
        actions,
        vec![check_for_pool(&payload, Route::Local, Some(checked))]
    );
    assert!(answer.try_recv().is_err());
    let own = signed(
        Claim {
            expiry: NEXT - 1 + OWN_NOTE_BLOCKS,
            ..claim(&payload, 5_000)
        },
        9,
    );
    let sent = pool.accept(&payload, 5_000);
    let [Action::Send(to, OutOfBandMessage::Notes(notes))] = &sent[..] else {
        panic!("{sent:?}");
    };
    assert_eq!(*to, peer);
    assert_eq!(notes[0].claim, own.claim);
    assert_eq!(notes[0].key_hash(), hash_of(9));
    assert!(notes[0].is_signed(settings().network, settings().genesis));
    assert_eq!(
        answer.try_recv().unwrap(),
        Ok(Submitted {
            accepted: accepted(&payload, 5_000),
            not_announced: None,
        })
    );
    // Sent again, it is answered at once.
    let (actions, mut answer) = pool.submit(&payload, Announce::Fast);
    assert_eq!(actions, Vec::new());
    assert!(answer.try_recv().unwrap().is_ok());
}

/// A note of this node's is signed again when it expires, while its payload
/// is held.
#[test]
fn the_nodes_own_note_is_signed_again() {
    let mut pool = Pool::new();
    let peer = pool.peers(1)[0];
    let payload = payload(1);
    let (_, _answer) = pool.submit(&payload, Announce::Fast);
    pool.accept(&payload, 5_000);
    let last = NEXT - 1 + OWN_NOTE_BLOCKS;
    pool.book.on_tip(tip(last, Vec::new()), pool.now);
    assert_eq!(pool.actions(), Vec::new());
    pool.book.on_tip(tip(last + 1, Vec::new()), pool.now);
    let sent = pool.actions();
    let [Action::Send(to, OutOfBandMessage::Notes(notes))] = &sent[..] else {
        panic!("{sent:?}");
    };
    assert_eq!(*to, peer);
    assert_eq!(notes[0].claim.expiry, last + OWN_NOTE_BLOCKS);
    assert_eq!(pool.book.shelf.notes(10), *notes);
}

/// Held all the same, and the operator hears why the pool was not told.
#[test]
fn a_payload_that_cannot_be_announced_is_held_here() {
    let submitted = |pool: &mut Pool| {
        pool.peers(1);
        let payload = payload(1);
        let (_, mut answer) = pool.submit(&payload, Announce::Fast);
        assert_eq!(pool.accept(&payload, 5_000), Vec::new());
        assert!(pool.book.shelf.is_empty());
        let submitted = answer.try_recv().unwrap().unwrap();
        assert_eq!(submitted.accepted, accepted(&payload, 5_000));
        submitted.not_announced.unwrap()
    };
    // No share deep enough.
    let mut pool = Pool::with_work(vec![(hash_of(1), 100)]);
    assert!(submitted(&mut pool).contains("no share in the last week"));
    // No key.
    let mut pool = Pool::new();
    pool.book.key = None;
    assert!(submitted(&mut pool).contains("relayer_key_path"));
    // Its allowance is used up.
    let mut pool = Pool::with_work(vec![(hash_of(9), 1)]);
    let now = pool.now;
    pool.book.ledger.lost(&hash_of(9), now);
    pool.book.ledger.lost(&hash_of(9), now);
    assert!(submitted(&mut pool).contains("lost 2 notes"));
    // Paused.
    let mut pool = Pool::new();
    pool.book.ledger.false_claim(&hash_of(9), now);
    assert!(submitted(&mut pool).contains("168 more hours"));
}

#[test]
fn the_operators_payload_is_not_announced_before_the_week_is_counted() {
    let mut pool = Pool::new();
    pool.book.work = uncounted();
    let payload = payload(1);
    let (_, mut answer) = pool.submit(&payload, Announce::Fast);
    assert_eq!(pool.accept(&payload, 5_000), Vec::new());
    let submitted = answer.try_recv().unwrap().unwrap();
    assert_eq!(submitted.not_announced, Some(NOT_COUNTED.to_string()));
}

#[test]
fn a_lost_race_of_the_nodes_own_note_counts() {
    let mut pool = Pool::new();
    pool.peers(1);
    let payload = payload(1);
    let (_, _answer) = pool.submit(&payload, Announce::Fast);
    pool.accept(&payload, 5_000);
    pool.settle(&payload, Fate::LostRace);
    assert_eq!(pool.left(9), 199);
    assert!(pool.book.shelf.is_empty());
    let own = pool.book.status(pool.now).relayer_key.unwrap();
    assert_eq!((own.worth, own.lost, own.allowance_left), (100, 1, 199));
}

/// A note signed elsewhere is checked before its payload is.
#[test]
fn a_payload_comes_with_a_note_signed_elsewhere() {
    let payload = payload(1);
    let other = self::payload(2);
    let good = note(&payload, 3, 5_000);
    let mut pool = Pool::new();
    let peer = pool.peers(1)[0];
    let elsewhere = claim(&payload, 5_000)
        .sign(
            Purpose::Note,
            &key(3),
            BitcoinCashNetwork::Chipnet,
            settings().genesis,
        )
        .unwrap();
    for wrong in [note(&other, 3, 5_000), elsewhere] {
        let (actions, mut answer) = pool.submit(&payload, Announce::With(wrong));
        assert_eq!(actions, Vec::new());
        assert!(matches!(
            answer.try_recv().unwrap(),
            Err(Refused::FalseClaim(_))
        ));
    }
    let (actions, mut answer) = pool.submit(&payload, Announce::With(good.clone()));
    assert_eq!(
        actions,
        vec![check_for_pool(&payload, Route::Local, Some(good.claim))]
    );
    assert_eq!(
        pool.accept(&payload, 6_000),
        vec![Action::Send(peer, OutOfBandMessage::Notes(vec![good]))]
    );
    assert_eq!(answer.try_recv().unwrap().unwrap().not_announced, None);
    // A thousand blocks after the tip is the furthest any node takes.
    let far = signed(
        Claim {
            expiry: NEXT + 1_000,
            ..claim(&other, 5_000)
        },
        3,
    );
    let (_, mut answer) = pool.submit(&other, Announce::With(far));
    assert_eq!(pool.accept(&other, 5_000), Vec::new());
    let not_announced = answer.try_recv().unwrap().unwrap().not_announced;
    assert!(not_announced.unwrap().contains("expires at height"));
}

/// Two submissions of one payload, the second with a note that claims too
/// much for it. Each hears how the payload is announced.
#[test]
fn a_second_note_for_the_operators_payload_must_be_true_too() {
    let payload = payload(1);
    for (fee, is_announced) in [(5_000, true), (5_001, false)] {
        let mut pool = Pool::with_work(vec![(hash_of(3), 100)]);
        pool.peers(1);
        // This node's own key has no work, so its note is not taken.
        let (_, mut first) = pool.submit(&payload, Announce::Fast);
        let given = note(&payload, 3, fee);
        let (_, mut second) = pool.submit(&payload, Announce::With(given));
        assert_eq!(
            pool.accept(&payload, 5_000).len(),
            usize::from(is_announced)
        );
        for answer in [&mut first, &mut second] {
            let submitted = answer.try_recv().unwrap().unwrap();
            assert_eq!(submitted.not_announced.is_none(), is_announced);
        }
        assert_eq!(pool.left(3), 200);
    }
}

/// The operator's own false claim reaches nobody, so it costs nothing.
#[test]
fn a_false_claim_of_the_operators_is_answered() {
    let mut pool = Pool::new();
    pool.peers(1);
    let payload = payload(1);
    let (_, mut answer) = pool.submit(&payload, Announce::With(note(&payload, 3, 9_000)));
    let refused = Refused::FalseClaim("fee".to_string());
    assert_eq!(pool.refuse(&payload, refused.clone()), Vec::new());
    assert_eq!(answer.try_recv().unwrap(), Err(refused));
    assert_eq!(pool.left(3), 200);
    assert!(pool.book.entries.is_empty());
}

#[test]
fn the_operators_envelope_needs_its_commit() {
    let mut pool = Pool::new();
    let peer = pool.peers(1)[0];
    let payload = payload(1);
    let (actions, mut answer) = pool.submit(&payload, Announce::Envelope);
    assert_eq!(actions, Vec::new());
    assert!(matches!(
        answer.try_recv().unwrap(),
        Err(Refused::Envelope(_))
    ));
    pool.book
        .on_tip(tip(NEXT + 1, vec![commit(&payload, 9_000, 7)]), pool.now);
    let (actions, mut answer) = pool.submit(&payload, Announce::Envelope);
    assert_eq!(
        actions,
        vec![check_for_pool(&payload, Route::Envelope, None)]
    );
    assert_eq!(
        pool.accept(&payload, 9_000),
        vec![Action::Send(
            peer,
            OutOfBandMessage::Inventory(vec![payload.id()])
        )]
    );
    assert_eq!(answer.try_recv().unwrap().unwrap().not_announced, None);
}

/// The operator has the bytes a peer is still sending: they are checked at
/// once, and what the peer sends later says nothing.
#[test]
fn a_submission_takes_over_a_fetch() {
    let mut pool = Pool::with_work(vec![(hash_of(1), 1), (hash_of(9), 1)]);
    let peers = pool.peers(2);
    let payload = payload(1);
    pool.note(peers[0], &note(&payload, 1, 5_000));
    let (actions, mut answer) = pool.submit(&payload, Announce::Fast);
    assert!(matches!(&actions[..], [Action::Check { route, .. }] if *route == Route::Local));
    assert_eq!(pool.serve(peers[0], &payload, 0), Vec::new());
    let sent = pool.accept(&payload, 5_000);
    // The peer that had it already is not told.
    assert!(matches!(&sent[..], [Action::Send(to, _)] if *to == peers[1]));
    assert!(answer.try_recv().unwrap().is_ok());
    // The peer's note is not held against its key any more.
    let now = pool.now;
    assert!(pool.book.ledger.begin(&hash_of(1), 1, now));
    assert!(pool.book.ledger.begin(&hash_of(1), 1, now));
}

/// The operator sends a payload while the service checks a peer's copy: one
/// check answers both.
#[test]
fn a_submission_joins_the_check_under_way() {
    let mut pool = Pool::new();
    let peer = pool.peers(1)[0];
    let payload = payload(1);
    pool.note(peer, &note(&payload, 1, 9_000));
    pool.serve(peer, &payload, 0);
    let (actions, mut answer) = pool.submit(&payload, Announce::Fast);
    assert_eq!(actions, Vec::new());
    // The peer's note claimed too much; the operator's submission is next.
    let actions = pool.refuse(&payload, Refused::FalseClaim("fee".to_string()));
    assert!(matches!(&actions[..], [Action::Check { route, .. }] if *route == Route::Local));
    assert!(answer.try_recv().is_err());
    pool.accept(&payload, 5_000);
    assert!(answer.try_recv().unwrap().is_ok());
    assert_eq!(pool.book.shelf.notes(1)[0].key_hash(), hash_of(9));
}

/// Mined, spent, expired: the payload is offered no more, and only a lost
/// race costs its key.
#[test]
fn a_live_payload_leaves_with_its_fate() {
    for (fate, left, again) in [
        (MINED, 200, false),
        (Fate::LostRace, 199, false),
        (Fate::Gone, 200, true),
    ] {
        let mut pool = Pool::new();
        let peers = pool.peers(2);
        let payload = payload(1);
        let note = note(&payload, 1, 5_000);
        pool.live(peers[0], &payload, &note);
        pool.settle(&payload, fate.clone());
        assert!(pool.book.shelf.is_empty(), "{fate:?}");
        assert_eq!(pool.left(1), left, "{fate:?}");
        assert_eq!(!pool.note(peers[1], &note).is_empty(), again, "{fate:?}");
    }
}

/// The answer to another submission of a live payload changes nothing.
#[test]
fn a_live_payload_stays_through_another_answer() {
    let mut pool = Pool::new();
    let peer = pool.peers(1)[0];
    let payload = payload(1);
    pool.live(peer, &payload, &note(&payload, 1, 5_000));
    pool.refuse(&payload, Refused::Held(String::new()));
    pool.accept(&payload, 5_000);
    assert_eq!(pool.book.shelf.len(), 1);
    assert_eq!(pool.left(1), 200);
}

/// A note is offered up to the last block it may be mined in.
#[test]
fn a_live_note_leaves_at_its_expiry() {
    let mut pool = Pool::new();
    let peers = pool.peers(2);
    let payload = payload(1);
    let note = note(&payload, 1, 5_000);
    pool.live(peers[0], &payload, &note);
    let expiry = note.claim.expiry;
    pool.book.on_tip(tip(expiry, Vec::new()), pool.now);
    assert_eq!(pool.book.shelf.len(), 1);
    pool.book.on_tip(tip(expiry + 1, Vec::new()), pool.now);
    assert!(pool.book.shelf.is_empty());
    assert!(pool.book.entries.is_empty());
}

/// Refused payloads are remembered up to their notes' expiry, so many at
/// most.
#[test]
fn what_was_refused_is_forgotten_in_time() {
    let mut pool = Pool::new();
    for index in 0..=MAX_REFUSED as u32 {
        pool.book
            .refuse_until(numbered(index), Barred::All, NEXT + index);
    }
    assert_eq!(pool.book.refused.len(), MAX_REFUSED);
    // The one that would have been forgotten first made room.
    assert!(!pool.book.is_refused(&numbered(0), &[Barred::All]));
    assert!(pool.book.is_refused(&numbered(1), &[Barred::All]));
    pool.book.on_tip(tip(NEXT + 1, Vec::new()), pool.now);
    assert!(pool.book.is_refused(&numbered(1), &[Barred::All]));
    pool.book.on_tip(tip(NEXT + 2, Vec::new()), pool.now);
    assert!(!pool.book.is_refused(&numbered(1), &[Barred::All]));
}

/// A note that ends sooner may be the last that was refused.
#[test]
fn a_payload_stays_refused_as_long_as_it_ever_was() {
    let mut pool = Pool::new();
    pool.book
        .refuse_until(numbered(0), Barred::Notes, NEXT + 10);
    pool.book.refuse_until(numbered(0), Barred::Notes, NEXT);
    pool.on_block(NEXT + 10, Vec::new());
    assert!(pool.book.is_refused(&numbered(0), &[Barred::Notes]));
}

#[test]
fn the_status_counts_what_the_book_holds() {
    let mut pool = Pool::new();
    let peers = pool.peers(2);
    let live = payload(1);
    pool.live(peers[0], &live, &note(&live, 1, 5_000));
    pool.note(peers[0], &note(&payload(2), 1, 5_000));
    pool.serve(peers[0], &payload(2), 0);
    pool.note(peers[0], &note(&payload(3), 1, 4_000));
    let status = pool.book.status(pool.now);
    assert_eq!(
        (status.peers, status.queued, status.under_way, status.live),
        (2, 1, 1, 1)
    );
    assert_eq!(status.next_height, NEXT);
    assert_eq!(
        status.relayer_key.unwrap().key_hash,
        hex::encode(hash_of(9))
    );
}

#[test]
fn the_status_says_when_the_week_is_counted() {
    let mut pool = Pool::new();
    assert!(pool.book.status(pool.now).work_counted);
}

#[test]
fn the_status_says_that_the_week_is_not_counted_yet() {
    let mut pool = Pool::new();
    pool.book.work = uncounted();
    assert!(!pool.book.status(pool.now).work_counted);
}

/// The bytes a peer sends are the payload's transactions one after another.
#[test]
fn a_package_is_fetched_whole() {
    let parent = tx(&[coin(1, 0)], &[5_000]);
    let child = tx(
        &[bitcoin::OutPoint::new(parent.compute_txid(), 0)],
        &[3_000],
    );
    let bytes = [serialize(&parent), serialize(&child)].concat();
    let payload = Payload::from_transactions(vec![parent, child]).unwrap();
    assert_eq!(payload.bytes(), bytes);
    let mut pool = Pool::new();
    let peer = pool.peers(1)[0];
    let note = note(&payload, 1, 5_000);
    pool.live(peer, &payload, &note);
    assert_eq!(
        pool.book
            .shelf
            .chunk(&peer, &payload.id(), 0)
            .unwrap()
            .bytes,
        bytes
    );
}

/// The operator's own page signs a ticket in the miner's wallet, and this
/// node announces it as the share-key ticket of that key, with no key here.
#[test]
fn the_operators_wallet_signed_note_is_announced_without_a_key_here() {
    let mut pool = Pool::new();
    let peers = pool.peers(2);
    let payload = payload(1);
    let claim = Claim {
        expiry: NEXT - 1 + OWN_NOTE_BLOCKS,
        ..claim(&payload, 5_000)
    };
    let wallet = wallet_ticket(claim, Purpose::Note, 1);
    let (actions, mut answer) = pool.submit(&payload, Announce::With(wallet.clone()));
    assert_eq!(
        actions,
        vec![check_for_pool(&payload, Route::Local, Some(claim))]
    );
    assert!(answer.try_recv().is_err());
    let actions = pool.accept(&payload, 5_000);
    let message = OutOfBandMessage::Notes(vec![wallet.clone()]);
    assert_eq!(told(actions, &message), sorted(&peers));
    assert_eq!(pool.book.shelf.notes(10), vec![wallet.clone()]);
    let submitted = answer.try_recv().unwrap().unwrap();
    assert_eq!(submitted.not_announced, None);
    // A lost race is charged to the wallet's key, not this node's.
    pool.settle(&payload, Fate::LostRace);
    assert_eq!((pool.left(1), pool.left(9)), (199, 200));
}

/// A wallet-signed ticket travels to the peers like any note, and they hold
/// the key it recovers to its work and allowance.
#[test]
fn a_peers_wallet_signed_note_is_taken_like_a_share_keys() {
    let mut pool = Pool::new();
    let peers = pool.peers(2);
    let payload = payload(1);
    let wallet = wallet_ticket(claim(&payload, 5_000), Purpose::Note, 1);
    assert_eq!(
        pool.note(peers[0], &wallet),
        vec![ask(peers[0], &payload, 0)]
    );
    assert_eq!(
        pool.serve(peers[0], &payload, 0),
        vec![check(&payload, Route::Note, Some(wallet.claim))]
    );
    let actions = pool.accept(&payload, 5_000);
    let message = OutOfBandMessage::Notes(vec![wallet.clone()]);
    assert_eq!(told(actions, &message), sorted(&peers[1..]));
    assert_eq!(pool.book.shelf.notes(10), vec![wallet]);
    // A lost race is charged to the wallet's key, not this node's.
    pool.settle(&payload, Fate::LostRace);
    assert_eq!((pool.left(1), pool.left(9)), (199, 200));
}

/// The wallet's key must have work; a ticket with no share behind it is held
/// here and the operator reads why it was not announced.
#[test]
fn a_wallet_signed_note_needs_work_behind_its_key() {
    let mut pool = Pool::with_work(vec![(hash_of(9), 100)]);
    let payload = payload(1);
    let wallet = wallet_ticket(claim(&payload, 5_000), Purpose::Note, 1);
    let (_, mut answer) = pool.submit(&payload, Announce::With(wallet));
    let actions = pool.accept(&payload, 5_000);
    assert!(pool.book.shelf.is_empty());
    assert!(actions.is_empty());
    let submitted = answer.try_recv().unwrap().unwrap();
    assert!(
        submitted
            .not_announced
            .unwrap()
            .contains("no share in the last week")
    );
}

/// A peer that sends a wallet-signed note with a broken signature is not
/// listened to for a day, like a broken share-key note.
#[test]
fn a_peer_with_a_broken_wallet_note_is_shunned() {
    let mut pool = Pool::new();
    let peers = pool.peers(2);
    let payload = payload(1);
    let wallet = wallet_ticket(claim(&payload, 5_000), Purpose::Note, 1);
    // One byte of the key hash no longer matches the signature.
    let mut bytes = serialize(&wallet);
    *bytes.last_mut().unwrap() ^= 1;
    let broken = bitcoin::consensus::encode::deserialize::<SignedClaim>(&bytes).unwrap();
    assert_eq!(pool.note(peers[0], &broken), Vec::new());
    assert!(!pool.book.peers.contains_key(&peers[0]));
    assert!(pool.book.peers.contains_key(&peers[1]));
}
