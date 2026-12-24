// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The payloads that passed every check, waiting for a block.
//!
//! First seen holds: a payload that spends a coin a held payload spends is
//! refused, whatever it pays, and nothing is ever replaced for a higher
//! fee. Payloads are taken into templates by fee per byte, highest first;
//! at the same fee a payload that came with a note goes before one that
//! came in an envelope, then the one seen first. The store is bounded in
//! bytes: when it is full, a payload paying more per byte than the
//! cheapest held one pushes that one out; otherwise it is not taken.

use crate::out_of_band::bar::Route;
use crate::out_of_band::payload::Payload;
use bitcoin::{OutPoint, Txid};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::time::Duration;

/// Bytes of held payloads one node keeps, as in the lab.
pub const DEFAULT_MAX_HELD_BYTES: u64 = 8_000_000;

/// A payload that passed every check.
#[derive(Debug, Clone, PartialEq)]
pub struct HeldPayload {
    /// The payload.
    pub payload: Payload,
    /// Its fee in satoshis, over the whole package.
    pub fee: u64,
    /// What each of its transactions pays, in their order.
    pub fees: Vec<u64>,
    /// How this node first saw it.
    pub route: Route,
    /// How long its proposal took the node to check.
    pub check_time: Duration,
    /// Its place in the order it was first seen in: lower is earlier.
    pub seen: u64,
    /// The height of the next block when the service took it.
    pub taken_at: u32,
    /// The most SigChecks a block had left when it did not fit: it runs more
    /// than these. 0 until then.
    pub sig_checks_over: u64,
}

impl HeldPayload {
    /// Fee per byte, compared exactly: `self.fee / self.size` against
    /// `other.fee / other.size` by cross-multiplying.
    pub(crate) fn cmp_fee_rate(&self, other: &Self) -> Ordering {
        let mine = u128::from(self.fee) * u128::from(other.payload.size());
        let theirs = u128::from(other.fee) * u128::from(self.payload.size());
        mine.cmp(&theirs)
    }

    /// The order templates take payloads in: highest fee per byte first,
    /// then notes before envelopes, then first seen.
    pub fn cmp_priority(&self, other: &Self) -> Ordering {
        other
            .cmp_fee_rate(self)
            .then_with(|| route_rank(self.route).cmp(&route_rank(other.route)))
            .then_with(|| self.seen.cmp(&other.seen))
    }
}

/// Notes and payloads handed to this node first, envelopes last.
fn route_rank(route: Route) -> u8 {
    match route {
        Route::Local | Route::Note => 0,
        Route::Envelope => 1,
    }
}

/// Why the store did not take a payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HoldError {
    /// One of its transactions is held already.
    AlreadyHeld(Txid),
    /// It spends a coin a payload seen first spends.
    Conflict { coin: OutPoint, held: Txid },
    /// It is larger than the whole store.
    LargerThanStore { size: u64, cap: u64 },
    /// The store is full of payloads paying at least as much per byte.
    Full,
}

impl fmt::Display for HoldError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyHeld(txid) => write!(f, "{txid} is held already"),
            Self::Conflict { coin, held } => {
                write!(f, "{coin} is spent by {held}, seen first")
            }
            Self::LargerThanStore { size, cap } => {
                write!(f, "{size} bytes, more than the {cap} held in all")
            }
            Self::Full => write!(
                f,
                "the store is full of payloads paying at least as much per byte"
            ),
        }
    }
}

impl std::error::Error for HoldError {}

/// The held payloads, by id ([`Payload::id`]).
#[derive(Debug, Clone)]
pub struct HeldSet {
    payloads: HashMap<Txid, HeldPayload>,
    /// Each held transaction's payload.
    by_txid: HashMap<Txid, Txid>,
    /// Each coin a held payload spends, and that payload.
    by_coin: HashMap<OutPoint, Txid>,
    bytes: u64,
    max_bytes: u64,
    next_seen: u64,
}

impl HeldSet {
    /// An empty store keeping at most `max_bytes` of payloads.
    pub fn new(max_bytes: u64) -> Self {
        Self {
            payloads: HashMap::new(),
            by_txid: HashMap::new(),
            by_coin: HashMap::new(),
            bytes: 0,
            max_bytes,
            next_seen: 0,
        }
    }

    /// How many payloads are held.
    pub fn len(&self) -> usize {
        self.payloads.len()
    }

    /// Whether none is.
    pub fn is_empty(&self) -> bool {
        self.payloads.is_empty()
    }

    /// The bytes held.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// The store's cap in bytes.
    pub fn max_bytes(&self) -> u64 {
        self.max_bytes
    }

    /// The held payload with id `id`.
    pub fn get(&self, id: &Txid) -> Option<&HeldPayload> {
        self.payloads.get(id)
    }

    /// The payload holding `txid`, if one does.
    pub fn holding(&self, txid: &Txid) -> Option<&HeldPayload> {
        self.by_txid.get(txid).and_then(|id| self.payloads.get(id))
    }

    /// The held payload that spends `coin`, if one does.
    pub fn spending(&self, coin: &OutPoint) -> Option<&HeldPayload> {
        self.by_coin.get(coin).and_then(|id| self.payloads.get(id))
    }

    /// The next place in the order payloads are first seen in. Take it when
    /// a payload is first seen, before its checks, so a payload that waited
    /// on its proposal keeps its place.
    pub fn next_seen(&mut self) -> u64 {
        let seen = self.next_seen;
        self.next_seen += 1;
        seen
    }

    /// The distinct held payloads other than `payload` itself that share a
    /// transaction or a spent coin with `payload`, sorted by id.
    pub fn conflicting(&self, payload: &Payload) -> Vec<Txid> {
        let own_id = payload.id();
        let mut ids: Vec<Txid> = payload
            .txids()
            .iter()
            .filter_map(|txid| self.by_txid.get(txid).copied())
            .chain(
                payload
                    .spends()
                    .filter_map(|coin| self.by_coin.get(&coin).copied()),
            )
            .filter(|id| *id != own_id)
            .collect();
        ids.sort();
        ids.dedup();
        ids
    }

    /// Whether `payload` could be held as things stand: none of its
    /// transactions held, none of its coins spent by a held payload.
    pub fn check(&self, payload: &Payload) -> Result<(), HoldError> {
        if let Some(txid) = payload
            .txids()
            .iter()
            .find(|txid| self.by_txid.contains_key(*txid))
        {
            return Err(HoldError::AlreadyHeld(*txid));
        }
        if let Some((coin, held)) = payload
            .spends()
            .find_map(|coin| self.by_coin.get(&coin).map(|held| (coin, *held)))
        {
            return Err(HoldError::Conflict { coin, held });
        }
        Ok(())
    }

    /// Hold `held`, pushing out the cheapest held payloads if the store
    /// would be over its cap and they pay less per byte. Returns the
    /// payloads pushed out.
    pub fn hold(&mut self, held: HeldPayload) -> Result<Vec<HeldPayload>, HoldError> {
        self.check(&held.payload)?;
        let size = held.payload.size();
        if size > self.max_bytes {
            return Err(HoldError::LargerThanStore {
                size,
                cap: self.max_bytes,
            });
        }
        let mut cheapest: Vec<&HeldPayload> = self.payloads.values().collect();
        cheapest.sort_by(|a, b| a.cmp_fee_rate(b).then_with(|| b.seen.cmp(&a.seen)));
        let mut freed = 0;
        let mut evict = Vec::new();
        for candidate in cheapest {
            if self.bytes - freed + size <= self.max_bytes {
                break;
            }
            if candidate.cmp_fee_rate(&held) != Ordering::Less {
                return Err(HoldError::Full);
            }
            freed += candidate.payload.size();
            evict.push(candidate.payload.id());
        }
        if self.bytes - freed + size > self.max_bytes {
            return Err(HoldError::Full);
        }
        let pushed: Vec<HeldPayload> = evict.iter().filter_map(|id| self.remove(id)).collect();
        let id = held.payload.id();
        for txid in held.payload.txids() {
            self.by_txid.insert(*txid, id);
        }
        for coin in held.payload.spends() {
            self.by_coin.insert(coin, id);
        }
        self.bytes += size;
        self.payloads.insert(id, held);
        Ok(pushed)
    }

    /// Remember that the payload `id` did not fit into the `left` SigChecks
    /// of a block.
    pub fn did_not_fit(&mut self, id: &Txid, left: u64) {
        if let Some(held) = self.payloads.get_mut(id) {
            held.sig_checks_over = held.sig_checks_over.max(left);
        }
    }

    /// Stop holding the payload `id`, returning it.
    pub fn remove(&mut self, id: &Txid) -> Option<HeldPayload> {
        let held = self.payloads.remove(id)?;
        for txid in held.payload.txids() {
            self.by_txid.remove(txid);
        }
        for coin in held.payload.spends() {
            self.by_coin.remove(&coin);
        }
        self.bytes -= held.payload.size();
        Some(held)
    }

    /// Stop holding every payload that spends one of `coins`, returning
    /// them: a public spend of a held coin wins.
    pub fn remove_spending<'a>(
        &mut self,
        coins: impl IntoIterator<Item = &'a OutPoint>,
    ) -> Vec<HeldPayload> {
        let mut ids: Vec<Txid> = coins
            .into_iter()
            .filter_map(|coin| self.by_coin.get(coin).copied())
            .collect();
        ids.sort();
        ids.dedup();
        ids.iter().filter_map(|id| self.remove(id)).collect()
    }

    /// Stop holding every payload that a block of `txids` completes, and
    /// return them: the block mined them.
    pub fn remove_mined(&mut self, txids: &HashSet<Txid>) -> Vec<HeldPayload> {
        let mut ids: Vec<Txid> = self
            .payloads
            .iter()
            .filter(|(_, held)| held.payload.is_completed_by(txids))
            .map(|(id, _)| *id)
            .collect();
        ids.sort();
        ids.iter().filter_map(|id| self.remove(id)).collect()
    }

    /// Whether `size` more bytes fit in the store without pushing a held
    /// payload out.
    pub fn has_room_for(&self, size: u64) -> bool {
        self.bytes.saturating_add(size) <= self.max_bytes
    }

    /// The held payloads in the order templates take them.
    pub fn by_priority(&self) -> Vec<&HeldPayload> {
        let mut payloads: Vec<&HeldPayload> = self.payloads.values().collect();
        payloads.sort_by(|a, b| a.cmp_priority(b));
        payloads
    }
}

#[cfg(test)]
mod tests;
