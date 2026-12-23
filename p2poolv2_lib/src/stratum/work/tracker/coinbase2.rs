// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The coinbase after the extranonce, as a job keeps it.

use std::fmt;
use std::sync::Arc;

/// A job's coinbase2 as hex: the bytes after the miner's extranonce.
///
/// Nearly all of it is the payouts, the same for every miner of one notify:
/// 68 hex characters per P2PKH payee, so about 68 KB with a thousand of
/// them. The jobs of a notify share that part and own only what differs
/// between miners at each end, or a pool with thousands of miners would hold
/// the same payouts once per job.
#[derive(Debug, Clone)]
pub struct Coinbase2 {
    /// The miner's own hex before the shared part.
    head: String,
    /// The shared hex, used from `shared_start` on.
    shared: Arc<str>,
    shared_start: usize,
    /// The miner's own hex after the shared part.
    tail: String,
}

impl Coinbase2 {
    /// `head`, then `shared` from `shared_start` on, then `tail`.
    ///
    /// `shared_start` is a character boundary of `shared`, at most its
    /// length: an offset into hex the caller has already sliced.
    pub(crate) fn new(head: String, shared: Arc<str>, shared_start: usize, tail: String) -> Self {
        debug_assert!(shared.is_char_boundary(shared_start));
        Self {
            head,
            shared,
            shared_start,
            tail,
        }
    }

    /// The whole hex text in one string.
    pub fn to_hex(&self) -> String {
        self.to_string()
    }

    /// Whether both hold the same copy of the shared part, for tests.
    #[cfg(test)]
    pub(crate) fn shares_payouts_with(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.shared, &other.shared)
    }
}

/// A coinbase2 of its own, sharing nothing: a declared job's.
impl From<String> for Coinbase2 {
    fn from(hex: String) -> Self {
        Self::new(hex, Arc::from(""), 0, String::new())
    }
}

impl fmt::Display for Coinbase2 {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.head)?;
        formatter.write_str(&self.shared[self.shared_start..])?;
        formatter.write_str(&self.tail)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hex_is_the_head_the_shared_part_and_the_tail() {
        let coinbase2 = Coinbase2::new("08aa".into(), Arc::from("ffee00"), 0, "bb".into());

        assert_eq!(coinbase2.to_hex(), "08aaffee00bb");
    }

    #[test]
    fn the_shared_part_starts_where_the_miners_own_head_ends() {
        let coinbase2 = Coinbase2::new("08aa".into(), Arc::from("ffee00"), 4, "bb".into());

        assert_eq!(coinbase2.to_hex(), "08aa00bb");
    }

    #[test]
    fn a_shared_part_can_be_skipped_whole() {
        let coinbase2 = Coinbase2::new("08aa".into(), Arc::from("ffee00"), 6, "bb".into());

        assert_eq!(coinbase2.to_hex(), "08aabb");
    }

    #[test]
    fn a_coinbase2_of_its_own_keeps_its_hex() {
        assert_eq!(Coinbase2::from("08aabb".to_string()).to_hex(), "08aabb");
    }
}
