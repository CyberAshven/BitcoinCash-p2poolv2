// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Payloads kept for another look, each store with its own cap in bytes, as
//! in the lab.
//!
//! - [`WaitingSet`]: payloads that passed every check but are not held: the
//!   held store was full of payloads paying as much per byte or more, a
//!   payload paying more pushed them out, or a coin they spend was spent.
//!   One whose coin was spent is remembered until the block that spent it
//!   could no longer be undone, in case a reorg brings the coin back. When
//!   the store is full the payload paying least per byte is forgotten.
//! - [`UncheckedSet`]: payloads the checking node gave no verdict on, to be
//!   checked again with the next template. When the store is full the
//!   oldest is forgotten.

use crate::out_of_band::bar::Route;
use crate::out_of_band::held::HeldPayload;
use crate::out_of_band::payload::Payload;
use bitcoin::{OutPoint, Txid};
use std::collections::{HashMap, HashSet};
use tokio::time::Instant;

/// Bytes of waiting payloads one node keeps, as in the lab.
pub const DEFAULT_MAX_WAITING_BYTES: u64 = 8_000_000;

/// Bytes of payloads without a verdict one node keeps, as in the lab.
pub const DEFAULT_MAX_UNCHECKED_BYTES: u64 = 8_000_000;

/// A coin found spent, and where the chain was then.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Spent {
    /// The coin.
    pub coin: OutPoint,
    /// The ticks of the newest block read when it was found spent.
    pub ticks: i64,
    /// When it was found spent.
    pub at: Instant,
}

/// A payload that passed every check and is not held.
#[derive(Debug, Clone, PartialEq)]
pub struct Waiting {
    /// The payload, its fee, route, check time and first-seen place.
    pub payload: HeldPayload,
    /// Set when a coin it spends was found spent: it is then remembered
    /// while a reorg could bring the coin back, and looked at again only
    /// once the coin is unspent.
    pub spent: Option<Spent>,
    /// The tip at which its spent coin was last looked up.
    pub looked_at: Option<String>,
}

/// The waiting payloads, by id.
#[derive(Debug, Clone)]
pub struct WaitingSet {
    payloads: HashMap<Txid, Waiting>,
    bytes: u64,
    max_bytes: u64,
}

impl WaitingSet {
    /// An empty store keeping at most `max_bytes` of payloads.
    pub fn new(max_bytes: u64) -> Self {
        Self {
            payloads: HashMap::new(),
            bytes: 0,
            max_bytes,
        }
    }

    /// How many payloads wait.
    pub fn len(&self) -> usize {
        self.payloads.len()
    }

    /// Whether none does.
    pub fn is_empty(&self) -> bool {
        self.payloads.is_empty()
    }

    /// Their bytes.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Whether the payload `id` waits.
    pub fn contains(&self, id: &Txid) -> bool {
        self.payloads.contains_key(id)
    }

    /// The waiting payload `id`.
    pub fn get(&self, id: &Txid) -> Option<&Waiting> {
        self.payloads.get(id)
    }

    /// The waiting payload `id`, to change.
    pub fn get_mut(&mut self, id: &Txid) -> Option<&mut Waiting> {
        self.payloads.get_mut(id)
    }

    /// The largest fee among them.
    pub fn largest_fee(&self) -> u64 {
        self.payloads
            .values()
            .map(|waiting| waiting.payload.fee)
            .max()
            .unwrap_or(0)
    }

    /// The waiting payloads that spend any of `coins`.
    pub fn spending<'a>(&'a self, coins: &'a [OutPoint]) -> impl Iterator<Item = &'a Waiting> {
        self.payloads.values().filter(|waiting| {
            waiting
                .payload
                .payload
                .spends()
                .any(|coin| coins.contains(&coin))
        })
    }

    /// The distinct unspent waiting payloads other than `payload` itself
    /// that share a transaction or a spent coin with `payload`, sorted by id.
    pub fn conflicting_unspent(&self, payload: &Payload) -> Vec<Txid> {
        let own_id = payload.id();
        let mut txids = HashSet::with_capacity(payload.txids().len());
        for txid in payload.txids() {
            txids.insert(*txid);
        }
        let mut coins = HashSet::with_capacity(payload.input_count());
        for coin in payload.spends() {
            coins.insert(coin);
        }
        let mut ids: Vec<Txid> = self
            .payloads
            .iter()
            .filter(|(id, waiting)| {
                **id != own_id
                    && waiting.spent.is_none()
                    && (waiting
                        .payload
                        .payload
                        .txids()
                        .iter()
                        .any(|txid| txids.contains(txid))
                        || waiting
                            .payload
                            .payload
                            .spends()
                            .any(|coin| coins.contains(&coin)))
            })
            .map(|(id, _)| *id)
            .collect();
        ids.sort();
        ids
    }

    /// Keep `waiting`, replacing what was kept for the same id, then forget
    /// the payloads paying least per byte (the latest seen first among
    /// equals) while the store is over its cap. Returns the ids forgotten,
    /// which may include `waiting`'s own.
    pub fn keep(&mut self, waiting: Waiting) -> Vec<Txid> {
        let id = waiting.payload.payload.id();
        self.remove(&id);
        self.bytes += waiting.payload.payload.size();
        self.payloads.insert(id, waiting);
        let mut forgotten = Vec::new();
        while self.bytes > self.max_bytes {
            let Some(cheapest) = self
                .payloads
                .values()
                .min_by(|a, b| {
                    a.payload
                        .cmp_fee_rate(&b.payload)
                        .then_with(|| b.payload.seen.cmp(&a.payload.seen))
                })
                .map(|waiting| waiting.payload.payload.id())
            else {
                break;
            };
            self.remove(&cheapest);
            forgotten.push(cheapest);
        }
        forgotten
    }

    /// Stop keeping `id`, returning it.
    pub fn remove(&mut self, id: &Txid) -> Option<Waiting> {
        let waiting = self.payloads.remove(id)?;
        self.bytes -= waiting.payload.payload.size();
        Some(waiting)
    }

    /// The ids in the order second looks take them: first seen first, then
    /// the higher fee.
    pub fn in_look_order(&self) -> Vec<Txid> {
        let mut payloads: Vec<&Waiting> = self.payloads.values().collect();
        payloads.sort_by(|a, b| {
            a.payload
                .seen
                .cmp(&b.payload.seen)
                .then_with(|| b.payload.fee.cmp(&a.payload.fee))
        });
        payloads
            .iter()
            .map(|waiting| waiting.payload.payload.id())
            .collect()
    }
}

/// A payload the checking node gave no verdict on.
#[derive(Debug, Clone, PartialEq)]
pub struct Unchecked {
    /// The payload.
    pub payload: Payload,
    /// How this node first saw it.
    pub route: Route,
    /// Its place in the order payloads were first seen in.
    pub seen: u64,
    /// How many looks since have had no verdict either.
    pub tries: u32,
}

/// The payloads without a verdict, by id.
#[derive(Debug, Clone)]
pub struct UncheckedSet {
    payloads: HashMap<Txid, Unchecked>,
    bytes: u64,
    max_bytes: u64,
}

impl UncheckedSet {
    /// An empty store keeping at most `max_bytes` of payloads.
    pub fn new(max_bytes: u64) -> Self {
        Self {
            payloads: HashMap::new(),
            bytes: 0,
            max_bytes,
        }
    }

    /// How many payloads have no verdict.
    pub fn len(&self) -> usize {
        self.payloads.len()
    }

    /// Whether none lacks one.
    pub fn is_empty(&self) -> bool {
        self.payloads.is_empty()
    }

    /// Their bytes.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// The payload `id`, if it has no verdict.
    pub fn get(&self, id: &Txid) -> Option<&Unchecked> {
        self.payloads.get(id)
    }

    /// The payload `id`, to change.
    pub fn get_mut(&mut self, id: &Txid) -> Option<&mut Unchecked> {
        self.payloads.get_mut(id)
    }

    /// Keep `unchecked` unless it is kept already, then forget the oldest
    /// (first seen first) while the store is over its cap. Returns the ids
    /// forgotten, which may include `unchecked`'s own.
    pub fn keep(&mut self, unchecked: Unchecked) -> Vec<Txid> {
        let id = unchecked.payload.id();
        if !self.payloads.contains_key(&id) {
            self.bytes += unchecked.payload.size();
            self.payloads.insert(id, unchecked);
        }
        let mut forgotten = Vec::new();
        while self.bytes > self.max_bytes {
            let Some(oldest) = self
                .payloads
                .values()
                .min_by_key(|unchecked| unchecked.seen)
                .map(|unchecked| unchecked.payload.id())
            else {
                break;
            };
            self.remove(&oldest);
            forgotten.push(oldest);
        }
        forgotten
    }

    /// Stop keeping `id`, returning it.
    pub fn remove(&mut self, id: &Txid) -> Option<Unchecked> {
        let unchecked = self.payloads.remove(id)?;
        self.bytes -= unchecked.payload.size();
        Some(unchecked)
    }

    /// The ids in the order second looks take them: fewest looks without a
    /// verdict first, then first seen first. One that got no verdict again
    /// goes behind the others.
    pub fn in_look_order(&self) -> Vec<Txid> {
        let mut payloads: Vec<&Unchecked> = self.payloads.values().collect();
        payloads.sort_by(|a, b| a.tries.cmp(&b.tries).then_with(|| a.seen.cmp(&b.seen)));
        payloads
            .iter()
            .map(|unchecked| unchecked.payload.id())
            .collect()
    }
}

#[cfg(test)]
mod tests;
