// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The coinbase after the extranonce, as a job keeps it.

use hex::FromHexError;
use std::borrow::Cow;
use std::fmt;
use std::sync::Arc;

/// A job's coinbase2: the bytes after the miner's extranonce.
///
/// Nearly all of it is the payouts, the same for every miner of one notify:
/// 34 bytes per P2PKH payee, so about 34 KB with a thousand of them. The
/// jobs of a notify share that part and own only what differs between miners
/// at each end, or a pool with thousands of miners would hold the same
/// payouts once per job. The shared part is kept as bytes, as every job's
/// merkle root hashes it; written as text the whole is hex.
#[derive(Debug, Clone)]
pub struct Coinbase2 {
    /// The miner's own hex before the shared part.
    head: String,
    /// The shared bytes, used from `shared_start` on.
    shared: Arc<[u8]>,
    shared_start: usize,
    /// The miner's own hex after the shared part.
    tail: String,
}

impl Coinbase2 {
    /// `head`, then `shared` from `shared_start` on, then `tail`.
    ///
    /// `shared_start` is at most the length of `shared`: an offset the caller
    /// has already sliced it at.
    pub(crate) fn new(head: String, shared: Arc<[u8]>, shared_start: usize, tail: String) -> Self {
        debug_assert!(shared_start <= shared.len());
        Self {
            head,
            shared,
            shared_start,
            tail,
        }
    }

    /// How many bytes it has.
    pub(crate) fn size(&self) -> usize {
        self.head.len() / 2 + (self.shared.len() - self.shared_start) + self.tail.len() / 2
    }

    /// The bytes in order: the miner's own, the shared ones, the miner's own.
    pub(crate) fn parts(&self) -> Result<[Cow<'_, [u8]>; 3], FromHexError> {
        Ok([
            hex::decode(&self.head)?.into(),
            self.shared[self.shared_start..].into(),
            hex::decode(&self.tail)?.into(),
        ])
    }

    /// The whole of it in one buffer.
    pub(crate) fn to_bytes(&self) -> Result<Vec<u8>, FromHexError> {
        Ok(self.parts()?.concat())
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
impl From<&[u8]> for Coinbase2 {
    fn from(bytes: &[u8]) -> Self {
        Self::new(String::new(), Arc::from(bytes), 0, String::new())
    }
}

/// A coinbase2 of its own from its hex text, sharing nothing.
impl From<String> for Coinbase2 {
    fn from(hex: String) -> Self {
        Self::new(hex, Arc::from([]), 0, String::new())
    }
}

impl fmt::Display for Coinbase2 {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.head)?;
        formatter.write_str(&hex::encode(&self.shared[self.shared_start..]))?;
        formatter.write_str(&self.tail)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hex_is_the_head_the_shared_part_and_the_tail() {
        let shared = Arc::from([0xff, 0xee, 0x00]);
        let coinbase2 = Coinbase2::new("08aa".into(), shared, 0, "bb".into());

        assert_eq!(coinbase2.to_hex(), "08aaffee00bb");
    }

    #[test]
    fn the_shared_part_starts_where_the_miners_own_head_ends() {
        let shared = Arc::from([0xff, 0xee, 0x00]);
        let coinbase2 = Coinbase2::new("08aa".into(), shared, 2, "bb".into());

        assert_eq!(coinbase2.to_hex(), "08aa00bb");
    }

    #[test]
    fn a_shared_part_can_be_skipped_whole() {
        let shared = Arc::from([0xff, 0xee, 0x00]);
        let coinbase2 = Coinbase2::new("08aa".into(), shared, 3, "bb".into());

        assert_eq!(coinbase2.to_hex(), "08aabb");
    }

    #[test]
    fn the_bytes_are_those_the_hex_spells() {
        let shared = Arc::from([0xff, 0xee, 0x00]);
        let coinbase2 = Coinbase2::new("08aa".into(), shared, 2, "bb".into());

        assert_eq!(coinbase2.to_bytes(), Ok(vec![0x08, 0xaa, 0x00, 0xbb]));
    }

    #[test]
    fn the_size_is_the_number_of_bytes() {
        let shared = Arc::from([0xff, 0xee, 0x00]);
        let coinbase2 = Coinbase2::new("08aa".into(), shared, 2, "bb".into());

        assert_eq!(coinbase2.size(), 4);
    }

    #[test]
    fn a_coinbase2_of_its_own_keeps_its_hex() {
        assert_eq!(Coinbase2::from("08aabb".to_string()).to_hex(), "08aabb");
    }

    #[test]
    fn a_coinbase2_of_its_own_keeps_its_bytes() {
        let coinbase2 = Coinbase2::from([0x08, 0xaa, 0xbb].as_slice());

        assert_eq!(coinbase2.to_bytes(), Ok(vec![0x08, 0xaa, 0xbb]));
        assert_eq!(coinbase2.to_hex(), "08aabb");
    }

    #[test]
    fn text_that_is_not_hex_has_no_bytes() {
        assert!(Coinbase2::from("cb2".to_string()).to_bytes().is_err());
    }
}
