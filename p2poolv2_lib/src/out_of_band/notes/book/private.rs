// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Having another miner announce a payload: what this node sends out that
//! way, its *errands*.
//!
//! Such a payload is not held here, goes into no block template of this node
//! and is offered to no one. The service works out what it pays
//! ([`Action::Quote`]). Then one connected relayer is asked at a time, with a
//! request signed by a share key, or with the payload alone when it pays the
//! relayer's price. That relayer alone may fetch the bytes. It announces the
//! payload with a note of its own, and from then on this node treats the
//! payload like any other it hears of, so that nothing it does tells the pool
//! where the payload came from.
//!
//! A relayer learns the key, this node and the payload. So this node turns
//! to the same relayers for a week, drawn at random with the odds their work
//! gives them, and tells at most [`MAX_TOLD`] of them about one payload.
//!
//! Errands are kept in memory alone.

use super::relay::pay_address;
use super::*;
use crate::out_of_band::note::{Ticket, tagged_digest};
use crate::out_of_band::notes::{ErrandState, ErrandStatus, RelayerStatus};
use crate::out_of_band::service::{Placed, Quote};
use bitcoin::consensus::encode::serialize;
use bitcoin::hashes::{Hash, sha256};
use bitcoin::secp256k1::rand::random;

/// Payloads sent out at one time. Their bytes together are at most those of
/// the largest payload.
pub(super) const MAX_ERRANDS: usize = 100;

/// Relayers that learn of one payload at most.
pub(super) const MAX_TOLD: usize = 3;

/// How long a relayer has to announce a payload, before what its size adds.
pub(super) const RELAYER_DEADLINE: Duration = Duration::from_secs(5 * 60);

/// How long a relayer that declined is not asked again.
pub(super) const DECLINED_SPAN: Duration = Duration::from_secs(60 * 60);

/// How long one that announced nothing in time is not.
pub(super) const SILENT_SPAN: Duration = Duration::from_secs(24 * 60 * 60);

/// How long an errand that came to nothing is still shown.
pub(super) const STOPPED_SPAN: Duration = Duration::from_secs(24 * 60 * 60);

/// How many blocks ahead a request to a relayer is signed: five more than a
/// note of the relayer's own. So a block found meanwhile does not make its
/// note end sooner than its others, which would show that it was asked for.
pub(super) const REQUEST_BLOCKS: u32 = OWN_NOTE_BLOCKS + 5;

/// What the draw of a week's relayers is tagged with.
const CHOICE_TAG: &[u8] = b"p2poolv2/out-of-band/relayer-choice";

/// The seconds of a week, after which the relayers are drawn again.
const WEEK: u64 = 7 * 24 * 60 * 60;

/// What a relayer is asked with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Against {
    /// A request this node's own share key signs.
    OwnKey,
    /// A request signed elsewhere.
    Given(SignedClaim),
    /// The payload alone, which pays the relayer's price.
    Payment,
}

/// How far an errand has come.
#[derive(Debug, Clone, PartialEq, Eq)]
enum State {
    /// The service works out what it pays.
    Quoting,
    /// It waits for a relayer, or for the next block to be quoted again.
    Waiting,
    /// A relayer was asked, and has until then.
    Asked {
        relayer: KeyHash,
        peer: PeerId,
        until: Instant,
        /// Whether the relayer's note has come.
        is_heard: bool,
    },
    /// The pool has it, by a note that ends at this height.
    Announced { expiry: u32 },
    /// It came to nothing.
    Stopped { why: String, since: Instant },
}

/// A payload another miner is to announce.
#[derive(Debug)]
struct Errand {
    payload: Payload,
    against: Against,
    state: State,
    /// What it pays, by the last look at it.
    quote: Option<Quote>,
    /// The height of the next block at that look; `None` once a relayer
    /// failed since.
    quoted_at: Option<u32>,
    /// The height of the next block when the service was last asked.
    tried_at: Option<u32>,
    /// The relayers that know of it.
    told: Vec<KeyHash>,
    /// The operator's submissions waiting for the first quote.
    replies: Vec<Reply>,
}

impl Errand {
    fn answer(&mut self, outcome: &Result<Submitted, Refused>) {
        for reply in self.replies.drain(..) {
            // The operator may have gone.
            let _ = reply.send(outcome.clone());
        }
    }
}

/// What this node has other miners announce.
#[derive(Debug)]
pub(super) struct Errands {
    /// In the order they came.
    list: Vec<Errand>,
    /// The relayers not to ask, until when.
    unwilling: HashMap<KeyHash, Instant>,
    /// What a week's relayers are drawn from: always the same for one share
    /// key, so that a restart does not draw again.
    secret: [u8; 32],
}

impl Errands {
    /// None yet, on the share chain with this `genesis`, for the node that
    /// signs with `key`.
    pub(super) fn new(key: Option<&TradeKey>, genesis: BlockHash) -> Self {
        // A signature that never leaves this node.
        let signed = key.and_then(|key| {
            let digest = tagged_digest(CHOICE_TAG, &[genesis.as_byte_array()]);
            Ticket::sign(key, &digest).ok()
        });
        let secret = match signed {
            Some(ticket) => sha256::Hash::hash(&serialize(&ticket)).to_byte_array(),
            None => random(),
        };
        Self {
            list: Vec::new(),
            unwilling: HashMap::new(),
            secret,
        }
    }

    fn get(&self, id: &Txid) -> Option<&Errand> {
        self.list.iter().find(|errand| errand.payload.id() == *id)
    }

    fn get_mut(&mut self, id: &Txid) -> Option<&mut Errand> {
        self.list
            .iter_mut()
            .find(|errand| errand.payload.id() == *id)
    }

    fn remove(&mut self, id: &Txid) -> Option<Errand> {
        let place = self
            .list
            .iter()
            .position(|errand| errand.payload.id() == *id)?;
        Some(self.list.remove(place))
    }

    /// Whether there is room for the payload `id` of `size` bytes, among at
    /// most `max_bytes` in all. What came to nothing makes room first.
    fn make_room(&mut self, id: &Txid, size: u64, max_bytes: u64) -> bool {
        loop {
            let (count, bytes) = self
                .list
                .iter()
                .filter(|errand| errand.payload.id() != *id)
                .fold((0, size), |(count, bytes), errand| {
                    (count + 1, bytes + errand.payload.size())
                });
            if count < MAX_ERRANDS && bytes <= max_bytes {
                return true;
            }
            let Some(stopped) = self.list.iter().position(|errand| {
                errand.payload.id() != *id && matches!(errand.state, State::Stopped { .. })
            }) else {
                return false;
            };
            self.list.remove(stopped);
        }
    }

    /// Where `relayer`, whose work is `worth`, stands in the order of
    /// `week`, lowest first. It is first with the odds its work gives it.
    fn score(&self, relayer: &KeyHash, worth: u64, week: u64) -> f64 {
        let drawn = tagged_digest(CHOICE_TAG, &[&self.secret, &week.to_le_bytes(), relayer]);
        let mut first = [0; 8];
        first.copy_from_slice(&drawn[..8]);
        // Above zero and at most one.
        let share = (u64::from_le_bytes(first) as f64 + 1.0) / (u64::MAX as f64 + 1.0);
        -share.ln() / worth as f64
    }
}

/// The answer for a payload that `quote` found good, to be announced by
/// another miner.
fn sent_out(quote: &Quote) -> Submitted {
    Submitted {
        accepted: Accepted {
            id: quote.id,
            txids: quote.txids.clone(),
            size: quote.size,
            fee: quote.fee,
            bar: quote.bar,
            pool_bar: quote.bar,
            check_ms: quote.check_ms,
            placed: Placed::WithRelayer,
        },
        not_announced: None,
    }
}

impl NoteBook {
    /// Have another miner announce `payload`, which the operator sent.
    pub(super) fn send_out(
        &mut self,
        payload: Payload,
        against: Against,
        reply: Reply,
        now: Instant,
    ) {
        let id = payload.id();
        if let Some(Stage::Live(accepted)) = self.entries.get(&id).map(|entry| &entry.stage) {
            let _ = reply.send(Ok(Submitted {
                accepted: accepted.clone(),
                not_announced: None,
            }));
            return;
        }
        if let Some(errand) = self.errands.get_mut(&id)
            && errand.against == against
            && !matches!(errand.state, State::Stopped { .. })
        {
            // It is on its way already.
            match &errand.quote {
                Some(quote) => {
                    let _ = reply.send(Ok(sent_out(quote)));
                }
                None => errand.replies.push(reply),
            }
            return;
        }
        if let Err(why) = self.may_send_out(&payload, &against, now) {
            let _ = reply.send(Err(Refused::NotRelayed(why)));
            return;
        }
        self.shelf.take_back(&id);
        let (told, mut replies) = match self.errands.remove(&id) {
            Some(before) => (before.told, before.replies),
            None => Default::default(),
        };
        replies.push(reply);
        self.actions.push(Action::Quote(payload.clone()));
        let tried_at = Some(self.next_height());
        self.errands.list.push(Errand {
            payload,
            against,
            state: State::Quoting,
            quote: None,
            quoted_at: None,
            tried_at,
            told,
            replies,
        });
    }

    /// Whether a relayer would take `payload`, as far as this node can tell.
    fn may_send_out(
        &mut self,
        payload: &Payload,
        against: &Against,
        now: Instant,
    ) -> Result<(), String> {
        let max_bytes = self.settings.max_payload_bytes;
        if !self
            .errands
            .make_room(&payload.id(), payload.size(), max_bytes)
        {
            return Err(
                "this node has other miners announce as much as it can already".to_string(),
            );
        }
        match against {
            Against::OwnKey => {
                let key = self.own_key().ok_or(NO_KEY)?;
                self.may_announce(&key, now)
            }
            Against::Given(request) => {
                self.check_expiry(&request.claim)?;
                self.may_announce(&request.key_hash(), now)
            }
            Against::Payment => {
                let is_paid = self
                    .peers
                    .values()
                    .filter_map(|known| known.offer.as_ref()?.offer.price.as_ref())
                    .any(|price| price.is_met_by(payload));
                if is_paid {
                    Ok(())
                } else {
                    Err("it pays the price of no connected relayer".to_string())
                }
            }
        }
    }

    /// The service worked out what the payload `id` pays, for a relayer to
    /// announce it, or refused it.
    pub fn on_quote(&mut self, id: Txid, quoted: Result<Quote, Refused>, now: Instant) {
        let next_height = self.next_height();
        let Some(errand) = self.errands.get_mut(&id) else {
            return;
        };
        let judged = quoted.and_then(|quote| {
            if let Against::Given(request) = &errand.against {
                check_claim(&request.claim, quote.size, quote.fee).map_err(Refused::FalseClaim)?;
            }
            if quote.fee < quote.bar {
                return Err(Refused::UnderBar {
                    fee: quote.fee,
                    bar: quote.bar,
                });
            }
            Ok(quote)
        });
        let is_first = errand.quote.is_none();
        // It may have been announced meanwhile, or have stopped.
        let is_waited_for = errand.state == State::Quoting;
        match judged {
            Ok(quote) => {
                errand.answer(&Ok(sent_out(&quote)));
                errand.quote = Some(quote);
                errand.quoted_at = Some(next_height);
                if is_waited_for {
                    errand.state = State::Waiting;
                }
            }
            Err(refused) if is_first => {
                errand.answer(&Err(refused));
                self.drop_errand(&id);
            }
            Err(_) if !is_waited_for => {}
            // It needs no miner any more.
            Err(Refused::AlreadyPublic { .. }) => self.drop_errand(&id),
            Err(Refused::NoVerdict { .. }) => errand.state = State::Waiting,
            Err(refused) => self.stop_errand(&id, &refused.to_string(), now),
        }
    }

    /// Go on with the payloads other miners are to announce.
    pub(super) fn run_errands(&mut self, now: Instant) {
        if !self.is_ready() {
            return;
        }
        let next_height = self.next_height();
        self.errands.unwilling.retain(|_, until| *until > now);
        self.errands.list.retain(|errand| {
            !matches!(errand.state, State::Stopped { since, .. }
                if now.duration_since(since) >= STOPPED_SPAN)
        });
        let ids: Vec<Txid> = self
            .errands
            .list
            .iter()
            .map(|errand| errand.payload.id())
            .collect();
        for id in ids {
            // A note for it is being looked at, or holds.
            if self.entries.contains_key(&id) {
                continue;
            }
            let Some(errand) = self.errands.get_mut(&id) else {
                continue;
            };
            match errand.state {
                State::Asked {
                    relayer,
                    until,
                    is_heard,
                    ..
                } if now >= until => {
                    // One whose note came did its part.
                    let span = if is_heard {
                        Duration::ZERO
                    } else {
                        SILENT_SPAN
                    };
                    self.relayer_failed(&id, relayer, span, now);
                }
                // The note ended, and no block has it.
                State::Announced { expiry } if expiry < next_height => {
                    errand.state = State::Waiting;
                }
                _ => {}
            }
            self.ask_relayer(&id, now);
        }
    }

    /// Ask the next relayer to announce the payload `id`, if it waits for one
    /// and there is one. What it pays is worked out anew on each block, and
    /// after a relayer failed, before another learns of it.
    fn ask_relayer(&mut self, id: &Txid, now: Instant) {
        let next_height = self.next_height();
        let is_waiting = self
            .errands
            .get(id)
            .is_some_and(|errand| errand.state == State::Waiting);
        if !is_waiting {
            return;
        }
        let Some((relayer, peer)) = self.next_relayer(id, now) else {
            return;
        };
        let Some(errand) = self.errands.get_mut(id) else {
            return;
        };
        let quote = match &errand.quote {
            Some(quote) if errand.quoted_at == Some(next_height) => quote,
            _ => {
                if errand.tried_at != Some(next_height) {
                    errand.tried_at = Some(next_height);
                    errand.state = State::Quoting;
                    self.actions.push(Action::Quote(errand.payload.clone()));
                }
                return;
            }
        };
        let claim = Claim {
            id: *id,
            fee: quote.fee,
            // No payload the service takes is larger.
            size: u32::try_from(quote.size).unwrap_or(u32::MAX),
            expiry: next_height - 1 + REQUEST_BLOCKS,
        };
        let request = match (&errand.against, &self.key) {
            (Against::OwnKey, Some(key)) => claim
                .sign(Purpose::Swap, key, self.settings.genesis)
                .map(OutOfBandMessage::Swap)
                .map_err(|error| error.to_string()),
            (Against::OwnKey, None) => Err(NO_KEY.to_string()),
            (Against::Given(request), _) if request.claim.expiry < next_height => {
                Err("the request signed for it has expired".to_string())
            }
            (Against::Given(request), _) => Ok(OutOfBandMessage::Swap(request.clone())),
            (Against::Payment, _) => Ok(OutOfBandMessage::Relay(claim)),
        };
        match request {
            Ok(request) => {
                debug!("Asking {peer} to announce payload {id}");
                errand.state = State::Asked {
                    relayer,
                    peer,
                    until: now + RELAYER_DEADLINE + time_to_send(claim.size),
                    is_heard: false,
                };
                if !errand.told.contains(&relayer) {
                    errand.told.push(relayer);
                }
                self.shelf.lend(*id, errand.payload.bytes(), peer);
                self.send(peer, request);
            }
            Err(why) => self.stop_errand(id, &why, now),
        }
    }

    /// The relayer to ask about the payload `id`, and its key: one that knows
    /// of it already, then one this node dialed, then the first in this
    /// week's order. `None` when no peer that would do it is connected, or
    /// none may learn of it any more.
    fn next_relayer(&mut self, id: &Txid, now: Instant) -> Option<(KeyHash, PeerId)> {
        let errand = self.errands.get(id)?;
        let told = errand.told.clone();
        // It would be no other miner.
        let asker = match &errand.against {
            Against::Given(request) => Some(request.key_hash()),
            Against::OwnKey | Against::Payment => None,
        };
        let own = self.own_key();
        let fitting: Vec<(KeyHash, PeerId, bool)> = self
            .peers
            .iter()
            .filter_map(|(peer, known)| {
                let signed = known.offer.as_ref()?;
                let key = signed.key_hash();
                let does_it = match &errand.against {
                    Against::OwnKey | Against::Given(_) => signed.offer.swaps,
                    Against::Payment => signed
                        .offer
                        .price
                        .as_ref()
                        .is_some_and(|price| price.is_met_by(&errand.payload)),
                };
                let may_know = told.contains(&key) || told.len() < MAX_TOLD;
                let is_other = Some(key) != own && Some(key) != asker;
                let unwilling = self.errands.unwilling.get(&key);
                let is_willing = unwilling.is_none_or(|until| *until <= now);
                (does_it && may_know && is_other && is_willing).then_some((
                    key,
                    *peer,
                    known.is_dialed,
                ))
            })
            .collect();
        let week = self.week();
        let mut best = None;
        for (key, peer, is_dialed) in fitting {
            // Its notes are ignored without work, or with too many lost.
            if self.key_allowance(&key, now).left() == 0 {
                continue;
            }
            let score = self.errands.score(&key, self.work.worth(&key), week);
            let place = (!told.contains(&key), !is_dialed, score, peer);
            if best.is_none_or(|(first, _)| place < first) {
                best = Some((place, key));
            }
        }
        best.map(|((.., peer), key)| (key, peer))
    }

    /// The number of this week, by the chain's height.
    fn week(&self) -> u64 {
        self.tip.as_ref().map_or(0, |tip| {
            u64::from(tip.next_height) * tip.interval.as_secs() / WEEK
        })
    }

    /// `relayer` does not announce the payload `id`, and is asked nothing for
    /// `span`. The next relayer is asked, unless as many as may know of the
    /// payload have failed.
    fn relayer_failed(&mut self, id: &Txid, relayer: KeyHash, span: Duration, now: Instant) {
        self.shelf.take_back(id);
        self.errands.unwilling.insert(relayer, now + span);
        let unwilling = self.errands.unwilling.clone();
        let Some(errand) = self.errands.get_mut(id) else {
            return;
        };
        errand.state = State::Waiting;
        errand.quoted_at = None;
        errand.tried_at = None;
        let is_known_enough = errand.told.len() >= MAX_TOLD
            && errand
                .told
                .iter()
                .all(|told| unwilling.get(told).is_some_and(|until| *until > now));
        if is_known_enough {
            self.stop_errand(
                id,
                "as many relayers as may know of it did not announce it",
                now,
            );
        }
    }

    /// `peer` does not announce the payload `id` this node asked it to.
    pub(super) fn on_declined(&mut self, peer: PeerId, id: Txid, now: Instant) {
        if let Some(errand) = self.errands.get(&id)
            && let State::Asked {
                relayer,
                peer: asked,
                ..
            } = errand.state
            && asked == peer
        {
            debug!("{peer} does not announce payload {id}");
            self.relayer_failed(&id, relayer, DECLINED_SPAN, now);
        }
    }

    /// `peer` told what it does for others.
    pub(super) fn on_offer(&mut self, peer: PeerId, offer: SignedOffer, now: Instant) {
        let is_known = self
            .peers
            .get(&peer)
            .is_none_or(|known| known.offer.as_ref() == Some(&offer));
        if is_known || !self.may_check(peer, now) {
            return;
        }
        if !offer.is_of(self.settings.genesis, &peer) {
            self.shun(peer, now, "it sent an offer with a bad signature");
            return;
        }
        if let Some(known) = self.peers.get_mut(&peer) {
            known.offer = Some(offer);
        }
    }

    /// A note for the payload `id` came, signed by `key`.
    pub(super) fn errand_is_heard(&mut self, id: &Txid, key: &KeyHash) {
        if let Some(errand) = self.errands.get_mut(id)
            && let State::Asked {
                relayer, is_heard, ..
            } = &mut errand.state
            && relayer == key
        {
            *is_heard = true;
        }
    }

    /// The payload `id` is offered to the pool, announced with `note` if it
    /// has one.
    pub(super) fn errand_is_live(&mut self, id: &Txid, note: Option<&SignedClaim>) {
        let expiry = note.map_or(self.next_height(), |note| note.claim.expiry);
        if let Some(errand) = self.errands.get_mut(id) {
            errand.state = State::Announced { expiry };
        }
    }

    /// No other miner is to announce the payload `id` any more.
    pub(super) fn drop_errand(&mut self, id: &Txid) {
        if let Some(mut errand) = self.errands.remove(id) {
            self.shelf.take_back(id);
            errand.answer(&Err(Refused::NotRelayed(
                "it needs no other miner any more".to_string(),
            )));
        }
    }

    /// The payload `id` came to nothing with other miners.
    pub(super) fn stop_errand(&mut self, id: &Txid, why: &str, now: Instant) {
        if let Some(errand) = self.errands.get_mut(id) {
            info!("Payload {id} is not announced by another miner: {why}");
            errand.answer(&Err(Refused::NotRelayed(why.to_string())));
            errand.state = State::Stopped {
                why: why.to_string(),
                since: now,
            };
            self.shelf.take_back(id);
        }
    }

    /// How long the check of the payload `id` waits: as long as its quote
    /// took, if this node had another miner announce it. A Bitcoin Cash node
    /// checks scripts it has seen faster, and an answer sooner than anyone
    /// else's would tell where the payload came from.
    pub(super) fn check_delay(&self, id: &Txid) -> Duration {
        self.errands
            .get(id)
            .and_then(|errand| errand.quote.as_ref())
            .map_or(Duration::ZERO, |quote| {
                Duration::from_millis(quote.check_ms)
            })
    }

    /// The peers that announce payloads for others, most work first.
    pub(super) fn relayers(&self) -> Vec<RelayerStatus> {
        let mut relayers: Vec<RelayerStatus> = self
            .peers
            .values()
            .filter_map(|known| known.offer.as_ref())
            .filter(|signed| !signed.offer.is_empty())
            .map(|signed| {
                let key = signed.key_hash();
                let price = signed.offer.price.as_ref();
                RelayerStatus {
                    key_hash: hex::encode(key),
                    worth: self.work.worth(&key),
                    swaps: signed.offer.swaps,
                    price_sats: price.map(|price| price.sats),
                    address: price
                        .and_then(|price| pay_address(&price.script, self.settings.network)),
                    price: price.cloned(),
                }
            })
            .collect();
        relayers
            .sort_by(|a, b| (Reverse(a.worth), &a.key_hash).cmp(&(Reverse(b.worth), &b.key_hash)));
        relayers
    }

    /// The payloads other miners are to announce, in the order they came.
    pub(super) fn errands_status(&self) -> Vec<ErrandStatus> {
        self.errands
            .list
            .iter()
            .map(|errand| ErrandStatus {
                id: errand.payload.id(),
                size: errand.payload.size(),
                fee: errand.quote.as_ref().map(|quote| quote.fee),
                state: match &errand.state {
                    State::Quoting => ErrandState::Quoting,
                    State::Waiting => ErrandState::Waiting,
                    State::Asked { relayer, .. } => ErrandState::Asked {
                        relayer: hex::encode(relayer),
                    },
                    State::Announced { expiry } => ErrandState::Announced { expiry: *expiry },
                    State::Stopped { why, .. } => ErrandState::Stopped {
                        reason: why.clone(),
                    },
                },
                told: errand.told.iter().map(hex::encode).collect(),
            })
            .collect()
    }
}
