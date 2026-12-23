// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Announcing the payloads of others with this node's own share key.
//!
//! A peer asks this node to, with a request its share key signed (a *swap*)
//! or with a payload that pays this node's price. This node fetches the
//! payload from it, has it checked like any other, and signs a note of its
//! own. To the rest of the pool it is one more note of this node.
//!
//! That note may be lost, and other nodes then use up this node's allowance.
//! So this node takes on for others at most half of what its key may lose in
//! a week, and half of that for payment ([`NoteBook::room_for_others`]). A
//! swap also uses up the allowance of the key that asked, here. Behind a paid
//! payload stands nothing but the payment: it waits until nothing else does,
//! one at a time ([`Lane::Paid`]), and after a check of one for nothing the
//! next waits [`PAID_REST`] times as long as that took.
//!
//! The peer hears how it went: it gets the note, or that this node declined.

use super::*;
use crate::out_of_band::ledger::Losses;
use crate::out_of_band::notes::RelayingStatus;
use bitcoin::ScriptBuf;
use p2poolv2_wallet::payout_address::PayoutAddress;

/// How many times as long as the check of a paid payload took, when it was
/// for nothing, the next one waits: such checks take up a sixtieth of the
/// time at most, and a quick one holds up nobody.
pub(super) const PAID_REST: u32 = 60;

/// Why a peer that sent a false or unpaid request is not listened to.
pub(super) const FALSE_REQUEST: &str = "it asked to announce a payload that is not as it said";

/// A peer's request to announce a payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Relay {
    /// The peer that asked, which has the bytes.
    pub(super) peer: PeerId,
    /// What it says of the payload.
    pub(super) claim: Claim,
    /// The share key that signed the request; none when the payload pays
    /// this node instead.
    pub(super) key: Option<KeyHash>,
    /// What it pays this node, in satoshis, once its bytes are here.
    pub(super) paid: u64,
}

/// What others asked this node to announce.
#[derive(Debug, Default)]
pub(super) struct Relaying {
    /// The payloads asked for whose outcome a peer waits for.
    waiting: Vec<(Txid, PeerId)>,
    /// The notes lost for swaps, and for paid payloads.
    lost_swaps: Losses,
    lost_paid: Losses,
    /// When the check of the last paid payload began.
    paid_check_began: Option<Instant>,
    /// When paid payloads are looked at again.
    paid_paused_until: Option<Instant>,
    /// The paid payloads mined since this node started, and what they paid.
    paid_mined: u64,
    income: u64,
}

impl Relaying {
    /// `peer` waits for nothing any more.
    pub(super) fn forget(&mut self, peer: PeerId) {
        self.waiting.retain(|(_, asker)| *asker != peer);
    }

    /// The payload of `relay` was mined.
    pub(super) fn mined(&mut self, relay: &Relay) {
        if relay.key.is_none() {
            self.paid_mined += 1;
            self.income = self.income.saturating_add(relay.paid);
        }
    }

    /// This node's note for `relay` was lost.
    pub(super) fn lost(&mut self, relay: &Relay, now: Instant) {
        match relay.key {
            Some(_) => self.lost_swaps.add(now),
            None => self.lost_paid.add(now),
        }
    }

    /// The check of a paid payload begins at `now`.
    pub(super) fn begin_paid_check(&mut self, now: Instant) {
        self.paid_check_began = Some(now);
    }

    /// Whether paid payloads wait at `now`.
    pub(super) fn is_paused(&self, now: Instant) -> bool {
        self.paid_paused_until.is_some_and(|until| now < until)
    }
}

/// The address `script` stands for on `network`.
pub(super) fn pay_address(script: &ScriptBuf, network: BitcoinCashNetwork) -> Option<String> {
    PayoutAddress::from_script(script, network.legacy_network())
        .ok()?
        .cashaddr(network.share_network())
}

impl NoteBook {
    /// `peer` asks this node to announce a payload, with `request` signed by
    /// a share key.
    pub(super) fn on_swap(&mut self, peer: PeerId, request: SignedClaim, now: Instant) {
        let claim = request.claim;
        if self.tell_if_live(peer, &claim.id) || self.is_waited_for(peer, &claim.id) {
            return;
        }
        let key = request.key_hash();
        if let Err(why) = self.may_swap(peer, &request, &key, now) {
            debug!("Payload {} of {peer} is not announced: {why}", claim.id);
            self.send(peer, OutOfBandMessage::Declined(claim.id));
            return;
        }
        if !request.is_signed(self.settings.genesis) {
            self.shun(peer, now, "it sent a request with a bad signature");
            return;
        }
        let want = Want::Relay(Relay {
            peer,
            claim,
            key: Some(key),
            paid: 0,
        });
        self.take_on(peer, claim, want, now);
    }

    /// Whether this node may announce the payload of `request`, signed by
    /// `key`, for `peer`. The signature is checked last, by the caller.
    fn may_swap(
        &mut self,
        peer: PeerId,
        request: &SignedClaim,
        key: &KeyHash,
        now: Instant,
    ) -> Result<(), &'static str> {
        let claim = &request.claim;
        if request.purpose != Purpose::Swap || !self.settings.offer.swaps {
            return Err("this node does not do that");
        }
        self.may_take_on(claim, Barred::Key(*key), now)?;
        let under_way = self.relays(|relay| relay.key == Some(*key));
        if self.key_allowance(key, now).left() <= under_way {
            return Err("its key has nothing left");
        }
        if let Some(entry) = self.entries.get(&claim.id)
            && !entry.has_room_for(key)
            && !entry.wants.iter().any(|want| want.peer_key() == Some(*key))
        {
            return Err("other keys announced it");
        }
        if !self.may_check(peer, now) {
            return Err("it sends too many");
        }
        Ok(())
    }

    /// `peer` asks this node to announce the payload `claim` names, which
    /// pays this node's price.
    pub(super) fn on_paid_request(&mut self, peer: PeerId, claim: Claim, now: Instant) {
        if self.tell_if_live(peer, &claim.id) || self.is_waited_for(peer, &claim.id) {
            return;
        }
        if let Err(why) = self.may_be_paid(peer, &claim, now) {
            debug!("Payload {} of {peer} is not announced: {why}", claim.id);
            self.send(peer, OutOfBandMessage::Declined(claim.id));
            return;
        }
        let want = Want::Relay(Relay {
            peer,
            claim,
            key: None,
            paid: 0,
        });
        self.take_on(peer, claim, want, now);
    }

    /// Whether this node may look at the payload `claim` names, which `peer`
    /// says pays it.
    fn may_be_paid(
        &mut self,
        peer: PeerId,
        claim: &Claim,
        now: Instant,
    ) -> Result<(), &'static str> {
        if self.settings.offer.price.is_none() {
            return Err("this node does not do that");
        }
        self.may_take_on(claim, Barred::Paid, now)?;
        if self.entries.contains_key(&claim.id) {
            return Err("it is under way already");
        }
        let waits = |entry: &Entry| {
            !matches!(entry.stage, Stage::Live(_))
                && entry.wants.iter().any(
                    |want| matches!(want, Want::Relay(relay) if relay.key.is_none() && relay.peer == peer),
                )
        };
        if self.entries.values().any(waits) {
            return Err("another of its payloads waits");
        }
        Ok(())
    }

    /// Whether this node may take the payload `claim` names on for others,
    /// unless it refuses it from `by`.
    fn may_take_on(&mut self, claim: &Claim, by: Barred, now: Instant) -> Result<(), &'static str> {
        if !self.is_worth_fetching(claim) {
            return Err("it is not worth fetching as it says it is");
        }
        if self.is_refused_as(claim, by) {
            return Err("it was refused before");
        }
        if self.room_for_others(by == Barred::Paid, now) == 0 {
            return Err("this node announces as much for others as it may");
        }
        Ok(())
    }

    /// Fetch the payload `claim` names from `peer`, which waits to hear how it
    /// goes, for `want`.
    fn take_on(&mut self, peer: PeerId, claim: Claim, want: Want, now: Instant) {
        let source = Source {
            peer,
            size: Some(claim.size),
            asks: true,
        };
        self.relaying.waiting.push((claim.id, peer));
        let key = want.peer_key();
        if let Some(entry) = self.entries.get_mut(&claim.id) {
            entry.add_source(source);
            // Otherwise the key's own note announces it.
            if key.is_some_and(|key| entry.has_room_for(&key)) {
                entry.add_want(want);
            }
            return;
        }
        self.queue(claim.id, want, source);
        self.trim_queue(now);
    }

    /// Answer `peer` at once if the payload `id` is offered to the pool.
    fn tell_if_live(&mut self, peer: PeerId, id: &Txid) -> bool {
        let is_live = self
            .entries
            .get(id)
            .is_some_and(|entry| matches!(entry.stage, Stage::Live(_)));
        if is_live {
            let announcement = Self::announcement(id, self.shelf.note(id));
            self.send(peer, announcement);
        }
        is_live
    }

    /// Whether `peer` waits for the payload `id` already.
    fn is_waited_for(&self, peer: PeerId, id: &Txid) -> bool {
        self.relaying.waiting.contains(&(*id, peer))
    }

    /// Tell the peers whose payloads came to nothing. The others got the
    /// announcement.
    pub(super) fn answer_requests(&mut self) {
        for (id, peer) in std::mem::take(&mut self.relaying.waiting) {
            match self.entries.get(&id).map(|entry| &entry.stage) {
                Some(Stage::Live(_)) => {}
                Some(_) => self.relaying.waiting.push((id, peer)),
                None => self.send(peer, OutOfBandMessage::Declined(id)),
            }
        }
    }

    /// The payloads under way or offered to the pool for others, of the
    /// requests `is_counted` finds.
    fn relays(&self, is_counted: impl Fn(&Relay) -> bool) -> u64 {
        let relays = self.entries.values().filter(|entry| {
            entry
                .wants
                .iter()
                .any(|want| matches!(want, Want::Relay(relay) if is_counted(relay)))
        });
        relays.count() as u64
    }

    /// How many more payloads this node may announce for others now: half of
    /// what its key may lose in a week, less what it lost for them in the
    /// last week and what it may still lose for them, and never more than its
    /// key has left. Paid ones have half of that half.
    fn room_for_others(&mut self, is_paid: bool, now: Instant) -> u64 {
        let Some(own) = self.own_key() else {
            return 0;
        };
        let allowance = self.key_allowance(&own, now);
        let under_way = self.relays(|_| true);
        let paid_under_way = self.relays(|relay| relay.key.is_none());
        let lost_paid = self.relaying.lost_paid.count(now);
        let lost = self.relaying.lost_swaps.count(now) + lost_paid;
        let half = allowance.weekly / 2;
        let room = half
            .saturating_sub(lost + under_way)
            .min(allowance.left().saturating_sub(under_way));
        if is_paid {
            room.min(half.div_ceil(2).saturating_sub(lost_paid + paid_under_way))
        } else {
            room
        }
    }

    /// Whether `relay` pays this node, or need not.
    pub(super) fn is_paid_for(&self, relay: &Relay) -> bool {
        relay.key.is_some()
            || self
                .settings
                .offer
                .price
                .as_ref()
                .is_some_and(|price| relay.paid >= price.sats)
    }

    /// The bytes of the payload `id` are here: if it is to pay this node, see
    /// whether it does before it costs a check.
    pub(super) fn look_for_payment(&mut self, id: Txid, now: Instant) {
        let Some(entry) = self.entries.get_mut(&id) else {
            return;
        };
        let (Stage::Fetched(payload), Some(price)) = (&entry.stage, &self.settings.offer.price)
        else {
            return;
        };
        let paid = price.paid_by(payload);
        let mut unpaid = Vec::new();
        for want in &mut entry.wants {
            if let Want::Relay(relay) = want
                && relay.key.is_none()
            {
                relay.paid = paid;
                if paid < price.sats {
                    unpaid.push(relay.peer);
                }
            }
        }
        if unpaid.is_empty() {
            return;
        }
        self.drop_wants(&id, now, |want| Barred::Paid.covers(want));
        for peer in unpaid {
            self.shun(peer, now, FALSE_REQUEST);
        }
    }

    /// The payload of `relay`, which was to pay this node, was checked for
    /// nothing.
    pub(super) fn paid_check_failed(&mut self, relay: &Relay, refused: &Refused, now: Instant) {
        let began = self.relaying.paid_check_began.take();
        let took = began.map_or(Duration::ZERO, |began| now.duration_since(began));
        self.relaying.paid_paused_until = Some(now + took * PAID_REST);
        if matches!(refused, Refused::FalseClaim(_)) {
            self.shun(relay.peer, now, FALSE_REQUEST);
        }
    }

    /// What this node does for others; `None` when it does nothing.
    pub(super) fn relaying_status(&mut self, now: Instant) -> Option<RelayingStatus> {
        // An offer is signed only with a key, and for a node that has a name.
        let offer = self.offer.as_ref()?.offer.clone();
        let price = offer.price.as_ref();
        Some(RelayingStatus {
            swaps: offer.swaps,
            price_sats: price.map(|price| price.sats),
            address: price.and_then(|price| pay_address(&price.script, self.settings.network)),
            room: self.room_for_others(!offer.swaps, now),
            under_way: self.relays(|_| true),
            lost: self.relaying.lost_swaps.count(now) + self.relaying.lost_paid.count(now),
            paid_mined: self.relaying.paid_mined,
            income_sats: self.relaying.income,
        })
    }
}
