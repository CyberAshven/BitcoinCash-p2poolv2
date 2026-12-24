// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Payloads kept for another look, each store with its own cap in bytes, as
//! in the lab.
//!
//! - [`WaitingSet`]: payloads that passed every check but are not held: the
//!   held store was full of payloads paying as much per byte or more, a
//!   payload paying more pushed them out, or a coin they spend was spent.
//!   One whose coin was spent is remembered until the block that spent it
//!   could no longer be undone, in case a reorg brings the coin back. Each
//!   kind has a cap of its own, so what no block can take now pushes none out
//!   that waits for room. Of those that wait for room the one paying least
//!   per byte is forgotten when they are too many, of the others the one
//!   spent first: the newest may just have been mined, in a block whose
//!   template is still to come.
//! - [`UncheckedSet`]: payloads the checking node gave no verdict on, to be
//!   checked again with the next template. When the store is full the
//!   oldest is forgotten.
//!
//! [`CheckTimes`] remembers how long the node took over each transaction at
//! first, whatever becomes of its payload.

use crate::out_of_band::bar::Route;
use crate::out_of_band::held::HeldPayload;
use crate::out_of_band::payload::Payload;
use bitcoin::consensus::serialize;
use bitcoin::{OutPoint, Transaction, Txid};
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Duration;
use tokio::time::Instant;

/// Bytes of waiting payloads one node keeps, as in the lab.
pub const DEFAULT_MAX_WAITING_BYTES: u64 = 8_000_000;

/// Bytes of payloads without a verdict one node keeps, as in the lab.
pub const DEFAULT_MAX_UNCHECKED_BYTES: u64 = 8_000_000;

/// Bytes of recent public mempool spends kept so an envelope arriving
/// between template refreshes can still build a double-spend proof.
pub const DEFAULT_MAX_RECENT_SPEND_BYTES: u64 = 4_000_000;

/// Transactions whose check time one node remembers.
pub const DEFAULT_MAX_CHECK_TIMES: usize = 10_000;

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
    for_room: Bytes,
    spent: Bytes,
}

/// The bytes of some of the payloads kept, and their cap.
#[derive(Debug, Clone, Copy)]
struct Bytes {
    kept: u64,
    max: u64,
}

impl Bytes {
    fn are_too_many(&self) -> bool {
        self.kept > self.max
    }
}

impl WaitingSet {
    /// An empty store keeping at most `max_bytes` of payloads that wait for
    /// room, and `max_spent_bytes` of those remembered for a spent coin.
    pub fn new(max_bytes: u64, max_spent_bytes: u64) -> Self {
        let none_of = |max| Bytes { kept: 0, max };
        Self {
            payloads: HashMap::new(),
            for_room: none_of(max_bytes),
            spent: none_of(max_spent_bytes),
        }
    }

    /// The bytes of those remembered for a spent coin, or of those that wait
    /// for room.
    fn bytes_of(&mut self, is_spent: bool) -> &mut Bytes {
        if is_spent {
            &mut self.spent
        } else {
            &mut self.for_room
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

    /// The bytes of all of them.
    pub fn bytes(&self) -> u64 {
        self.for_room.kept + self.spent.kept
    }

    /// Whether the payload `id` waits.
    pub fn contains(&self, id: &Txid) -> bool {
        self.payloads.contains_key(id)
    }

    /// The waiting payload `id`.
    pub fn get(&self, id: &Txid) -> Option<&Waiting> {
        self.payloads.get(id)
    }

    /// Remember that the spent coin of the payload `id` was looked up at
    /// `tip`.
    pub fn note_look(&mut self, id: &Txid, tip: &str) {
        if let Some(waiting) = self.payloads.get_mut(id) {
            waiting.looked_at = Some(tip.to_string());
        }
    }

    /// The payloads that wait for room, not those remembered for a spent
    /// coin.
    pub fn for_room(&self) -> impl Iterator<Item = &HeldPayload> {
        self.payloads
            .values()
            .filter(|waiting| waiting.spent.is_none())
            .map(|waiting| &waiting.payload)
    }

    /// The waiting payloads that spend any of `coins`.
    pub fn spending<'a>(
        &'a self,
        coins: &'a HashSet<OutPoint>,
    ) -> impl Iterator<Item = &'a Waiting> {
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
    /// others like it while their bytes are too many. Returns the ids
    /// forgotten, which may include `waiting`'s own.
    pub fn keep(&mut self, waiting: Waiting) -> Vec<Txid> {
        let id = waiting.payload.payload.id();
        self.remove(&id);
        let is_spent = waiting.spent.is_some();
        self.bytes_of(is_spent).kept += waiting.payload.payload.size();
        self.payloads.insert(id, waiting);
        let mut forgotten = Vec::new();
        while self.bytes_of(is_spent).are_too_many()
            && let Some(next) = self.next_to_forget(is_spent)
        {
            self.remove(&next);
            forgotten.push(next);
        }
        forgotten
    }

    /// The payload to forget first: of those remembered for a spent coin the
    /// one spent first, of those that wait for room the one paying least per
    /// byte, the latest seen among equals.
    fn next_to_forget(&self, is_spent: bool) -> Option<Txid> {
        let mut alike: Vec<&Waiting> = self.payloads.values().collect();
        alike.retain(|waiting| waiting.spent.is_some() == is_spent);
        let next = alike.into_iter().min_by(|a, b| match (&a.spent, &b.spent) {
            (Some(first), Some(second)) => first
                .at
                .cmp(&second.at)
                .then_with(|| a.payload.seen.cmp(&b.payload.seen)),
            _ => a
                .payload
                .cmp_fee_rate(&b.payload)
                .then_with(|| b.payload.seen.cmp(&a.payload.seen)),
        });
        next.map(|waiting| waiting.payload.payload.id())
    }

    /// Stop keeping `id`, returning it.
    pub fn remove(&mut self, id: &Txid) -> Option<Waiting> {
        let waiting = self.payloads.remove(id)?;
        self.bytes_of(waiting.spent.is_some()).kept -= waiting.payload.payload.size();
        Some(waiting)
    }

    /// Stop keeping the payloads that are `wanted`, and return them in the
    /// order second looks take them.
    fn take(&mut self, wanted: impl Fn(&Waiting) -> bool) -> Vec<HeldPayload> {
        let mut ids = self.in_look_order();
        ids.retain(|id| self.get(id).is_some_and(&wanted));
        ids.iter()
            .filter_map(|id| self.remove(id))
            .map(|waiting| waiting.payload)
            .collect()
    }

    /// Stop keeping every payload that a block of `txids` completes, and
    /// return them: the block mined them.
    pub fn remove_mined(&mut self, txids: &HashSet<Txid>) -> Vec<HeldPayload> {
        self.take(|waiting| waiting.payload.payload.is_completed_by(txids))
    }

    /// Stop keeping every payload that waits for room and spends any of
    /// `coins`, and return them: none can be mined now.
    pub fn remove_spending(&mut self, coins: &HashSet<OutPoint>) -> Vec<HeldPayload> {
        self.take(|waiting| {
            waiting.spent.is_none()
                && waiting
                    .payload
                    .payload
                    .spends()
                    .any(|coin| coins.contains(&coin))
        })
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
    /// Whether it pays what the whole pool asks, since this node is to
    /// announce it for whoever handed it in.
    pub is_for_pool: bool,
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

    /// The unchecked payloads that spend any of `coins`.
    pub fn spending<'a>(
        &'a self,
        coins: &'a HashSet<OutPoint>,
    ) -> impl Iterator<Item = &'a Unchecked> {
        self.payloads
            .values()
            .filter(|unchecked| unchecked.payload.spends().any(|coin| coins.contains(&coin)))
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

/// Recent public mempool transactions indexed by the coins they spend, so
/// that an envelope arriving before the next template still finds its
/// conflicting payment and builds a double-spend proof.
#[derive(Debug, Clone)]
pub struct RecentSpends {
    by_txid: HashMap<Txid, (Transaction, u64)>,
    by_coin: HashMap<OutPoint, Txid>,
    order: VecDeque<Txid>,
    bytes: u64,
    max_bytes: u64,
}

impl RecentSpends {
    /// An empty cache keeping at most `max_bytes` of serialized transactions.
    pub fn new(max_bytes: u64) -> Self {
        Self {
            by_txid: HashMap::new(),
            by_coin: HashMap::new(),
            order: VecDeque::new(),
            bytes: 0,
            max_bytes,
        }
    }

    /// How many transactions are kept.
    pub fn len(&self) -> usize {
        self.by_txid.len()
    }

    /// Whether none is kept.
    pub fn is_empty(&self) -> bool {
        self.by_txid.is_empty()
    }

    /// Total serialized bytes kept.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Record `transaction`, evicting oldest entries first if needed to fit
    /// within `max_bytes`. Duplicates and transactions larger than the cap
    /// are ignored.
    pub fn record(&mut self, transaction: Transaction) {
        let txid = transaction.compute_txid();
        if self.by_txid.contains_key(&txid) {
            return;
        }
        let size = serialize(&transaction).len() as u64;
        if size > self.max_bytes {
            return;
        }
        while self.bytes.saturating_add(size) > self.max_bytes {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.remove_txid(&oldest);
        }
        for input in &transaction.input {
            self.by_coin.insert(input.previous_output, txid);
        }
        self.bytes += size;
        self.by_txid.insert(txid, (transaction, size));
        self.order.push_back(txid);
    }

    /// Whether the transaction `txid` is kept.
    pub fn contains(&self, txid: &Txid) -> bool {
        self.by_txid.contains_key(txid)
    }

    /// The txid of the cached transaction that spends `coin`, if any.
    pub fn spender(&self, coin: &OutPoint) -> Option<Txid> {
        self.by_coin.get(coin).copied()
    }

    /// A cached transaction spending `coin`, if any.
    pub fn spending(&self, coin: &OutPoint) -> Option<&Transaction> {
        self.by_coin
            .get(coin)
            .and_then(|txid| self.by_txid.get(txid))
            .map(|(transaction, _)| transaction)
    }

    /// Forget any cached transactions that were mined in `transactions`.
    pub fn remove_mined(&mut self, transactions: &[Transaction]) {
        let mut removed_any = false;
        for transaction in transactions {
            let txid = transaction.compute_txid();
            if self.remove_txid(&txid) {
                removed_any = true;
            }
        }
        if removed_any {
            self.order.retain(|txid| self.by_txid.contains_key(txid));
        }
    }

    fn remove_txid(&mut self, txid: &Txid) -> bool {
        let Some((transaction, size)) = self.by_txid.remove(txid) else {
            return false;
        };
        for input in &transaction.input {
            if self.by_coin.get(&input.previous_output) == Some(txid) {
                self.by_coin.remove(&input.previous_output);
            }
        }
        self.bytes -= size;
        true
    }
}

/// How long the node took over the payload it first checked each transaction
/// in. It keeps the signatures it has found good, so it is through a second
/// look at them sooner than any other node is at its first: what a payload
/// costs the pool is what the first look took.
///
/// Which of a payload's transactions took the time is not known, so each
/// stands for all of it, once. A time is not measured anew later, however
/// busy the node was: that would let whoever waits have a slow transaction
/// in for the price of a fast one.
#[derive(Debug, Clone)]
pub struct CheckTimes {
    by_txid: HashMap<Txid, FirstCheck>,
    order: VecDeque<Txid>,
    /// First checks so far.
    checks: u64,
    max: usize,
}

/// The first check of some transactions of a payload.
#[derive(Debug, Clone, Copy)]
struct FirstCheck {
    /// Which of the first checks it was.
    number: u64,
    time: Duration,
}

impl CheckTimes {
    /// No times yet, remembering those of at most `max` transactions.
    pub fn new(max: usize) -> Self {
        Self {
            by_txid: HashMap::new(),
            order: VecDeque::new(),
            checks: 0,
            max,
        }
    }

    /// The check time of `payload`, whose proposal just took `measured`:
    /// that of every first check its known transactions were in, and
    /// `measured` if some of them are new.
    pub fn of(&mut self, payload: &Payload, measured: Duration) -> Duration {
        let mut firsts: HashMap<u64, Duration> = HashMap::new();
        let mut new = Vec::new();
        for txid in payload.txids() {
            match self.by_txid.get(txid) {
                Some(first) => {
                    firsts.insert(first.number, first.time);
                }
                None => new.push(*txid),
            }
        }
        if !new.is_empty() {
            self.checks += 1;
            let first = FirstCheck {
                number: self.checks,
                time: measured,
            };
            firsts.insert(first.number, first.time);
            for txid in new {
                self.remember(txid, first);
            }
        }
        firsts.values().sum()
    }

    fn remember(&mut self, txid: Txid, first: FirstCheck) {
        self.by_txid.insert(txid, first);
        self.order.push_back(txid);
        if self.order.len() > self.max
            && let Some(oldest) = self.order.pop_front()
        {
            self.by_txid.remove(&oldest);
        }
    }
}

#[cfg(test)]
mod tests;
