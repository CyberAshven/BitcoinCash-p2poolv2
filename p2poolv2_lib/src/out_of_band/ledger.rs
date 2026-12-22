// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What each share key's notes have cost this node: its allowance.
//!
//! A key may send any number of notes whose payloads are mined. A note that
//! made this node work for nothing uses one of the key's allowance, two for
//! each weak share's worth it found in the last week; a false claim pauses
//! the key for a week. The ledger is this node's own, held in memory and
//! never shared, so it needs no rule.

use crate::out_of_band::note::KeyHash;
use std::collections::{HashMap, VecDeque};
use std::time::Duration;
use tokio::time::Instant;

/// Notes a key may lose in a week for each weak share's worth of work it
/// did in the last week.
pub const LOST_PER_SHARE: u64 = 2;

/// How long a lost note counts, and how long a false claim pauses a key.
pub const LEDGER_SPAN: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Lost notes this close together are kept as one count, which leaves the
/// ledger with the first of them.
const COUNT_SPAN: Duration = Duration::from_secs(60 * 60);

/// One key's record.
#[derive(Debug, Clone, Default)]
struct Record {
    /// How many notes were lost since each time, oldest first.
    lost: VecDeque<(Instant, u64)>,
    /// When a false claim stops counting.
    paused_until: Option<Instant>,
    /// Its notes being fetched or checked.
    in_flight: u64,
}

impl Record {
    fn forget_old(&mut self, now: Instant) {
        while self
            .lost
            .front()
            .is_some_and(|(since, _)| now.duration_since(*since) >= LEDGER_SPAN)
        {
            self.lost.pop_front();
        }
        if self.paused_until.is_some_and(|until| until <= now) {
            self.paused_until = None;
        }
    }

    fn lost(&self) -> u64 {
        self.lost.iter().map(|(_, count)| count).sum()
    }

    fn is_empty(&self) -> bool {
        self.lost.is_empty() && self.paused_until.is_none() && self.in_flight == 0
    }
}

/// What a key has left.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Allowance {
    /// Notes it may lose in a week, for its work in the last week.
    pub weekly: u64,
    /// Notes it lost in the last week.
    pub lost: u64,
    /// How long a false claim still pauses it.
    pub paused: Option<Duration>,
}

impl Allowance {
    /// Notes it may still lose.
    pub fn left(&self) -> u64 {
        if self.paused.is_some() {
            0
        } else {
            self.weekly.saturating_sub(self.lost)
        }
    }
}

/// Every key's record.
#[derive(Debug, Default)]
pub struct Ledger {
    records: HashMap<KeyHash, Record>,
}

impl Ledger {
    /// What `key`, whose work in the last week is `worth` weak shares, has
    /// left at `now`.
    pub fn allowance(&mut self, key: &KeyHash, worth: u64, now: Instant) -> Allowance {
        let weekly = worth.saturating_mul(LOST_PER_SHARE);
        let Some(record) = self.records.get_mut(key) else {
            return Allowance {
                weekly,
                lost: 0,
                paused: None,
            };
        };
        record.forget_old(now);
        Allowance {
            weekly,
            lost: record.lost(),
            paused: record.paused_until.map(|until| until.duration_since(now)),
        }
    }

    /// Start work on a note of `key`, whose work in the last week is
    /// `worth`. Refused when the notes under way could already use up what
    /// it has left, so a key cannot outrun its allowance.
    pub fn begin(&mut self, key: &KeyHash, worth: u64, now: Instant) -> bool {
        let left = self.allowance(key, worth, now).left();
        let record = self.records.entry(*key).or_default();
        if record.in_flight >= left {
            return false;
        }
        record.in_flight += 1;
        true
    }

    /// The work on a note of `key` has ended.
    pub fn end(&mut self, key: &KeyHash) {
        if let Some(record) = self.records.get_mut(key) {
            record.in_flight = record.in_flight.saturating_sub(1);
        }
    }

    /// A note of `key` made this node work for nothing: one of its
    /// allowance is used.
    pub fn lost(&mut self, key: &KeyHash, now: Instant) {
        let record = self.records.entry(*key).or_default();
        record.forget_old(now);
        match record.lost.back_mut() {
            Some((since, count)) if now.duration_since(*since) < COUNT_SPAN => *count += 1,
            _ => record.lost.push_back((now, 1)),
        }
    }

    /// `key` signed a false claim: it is paused for a week.
    pub fn false_claim(&mut self, key: &KeyHash, now: Instant) {
        self.records.entry(*key).or_default().paused_until = Some(now + LEDGER_SPAN);
    }

    /// Forget the records that no longer say anything.
    pub fn forget_old(&mut self, now: Instant) {
        self.records.retain(|_, record| {
            record.forget_old(now);
            !record.is_empty()
        });
    }

    /// How many keys have a record.
    pub fn len(&self) -> usize {
        self.records.len()
    }

    /// Whether no key has a record.
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }
}

#[cfg(test)]
mod tests;
