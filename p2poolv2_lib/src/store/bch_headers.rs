// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The Bitcoin Cash headers this node knows, keyed by block hash, each with
//! its height, ticks and next interval (`KnownBchHeader`, CHIP-2025-03). A
//! header gets here from this node's own BCHN, or from a peer after
//! `BchHeaderRules::check`. Kept forever: 100 bytes each, 52,560 headers a
//! year on ten-minute blocks (5.3 MB), 525,600 on one-minute blocks (53 MB).
//!
//! Beside them, an index of the node's own BCHN best chain, height to hash,
//! with the tip height under its own key. A sender uses it to tell which
//! headers a peer surely has: those on the best chain at the time.

use super::{ColumnFamily, Store, writer::StoreError};
use crate::shares::bch_headers::KnownBchHeader;
use bitcoin::BlockHash;
use bitcoin::consensus::encode;
use std::ops::Range;

/// Key of the best-chain tip height. Heights are 4-byte keys, so this
/// 3-byte key never collides with one.
const BEST_TIP_KEY: &[u8] = b"tip";

fn height_key(height: u32) -> [u8; 4] {
    height.to_be_bytes()
}

impl Store {
    /// Add `known` to the known Bitcoin Cash headers in `batch`.
    pub fn add_bch_header(&self, known: &KnownBchHeader, batch: &mut rocksdb::WriteBatch) {
        let column_family = self.db.cf_handle(&ColumnFamily::BchHeaders).unwrap();
        batch.put_cf(
            &column_family,
            encode::serialize(&known.block_hash()),
            encode::serialize(known),
        );
    }

    /// Add every header in `headers` to the known Bitcoin Cash headers.
    pub fn add_bch_headers(&self, headers: &[KnownBchHeader]) -> Result<(), StoreError> {
        let mut batch = Self::get_write_batch();
        for known in headers {
            self.add_bch_header(known, &mut batch);
        }
        self.commit_batch(batch)?;
        Ok(())
    }

    /// Point each `(height, hash)` of `updates` into the best-chain index,
    /// set its tip to `tip_height`, and drop heights above the tip.
    pub fn set_bch_best_chain(
        &self,
        updates: &[(u32, BlockHash)],
        tip_height: u32,
    ) -> Result<(), StoreError> {
        let column_family = self.db.cf_handle(&ColumnFamily::BchBestChain).unwrap();
        let mut batch = Self::get_write_batch();
        if let Some(old_tip) = self.get_bch_best_tip()? {
            for height in tip_height.saturating_add(1)..=old_tip {
                batch.delete_cf(&column_family, height_key(height));
            }
        }
        for (height, hash) in updates {
            batch.put_cf(&column_family, height_key(*height), encode::serialize(hash));
        }
        batch.put_cf(&column_family, BEST_TIP_KEY, tip_height.to_be_bytes());
        self.commit_batch(batch)?;
        Ok(())
    }

    /// The hash at `height` on the node's BCHN best chain, as last indexed.
    pub fn get_bch_best_hash(&self, height: u32) -> Result<Option<BlockHash>, StoreError> {
        let column_family = self.db.cf_handle(&ColumnFamily::BchBestChain).unwrap();
        self.db
            .get_pinned_cf(&column_family, height_key(height))?
            .map(|bytes| {
                encode::deserialize(&bytes)
                    .map_err(|error| StoreError::Serialization(error.to_string()))
            })
            .transpose()
    }

    /// Height of the indexed best-chain tip, if any.
    pub fn get_bch_best_tip(&self) -> Result<Option<u32>, StoreError> {
        let column_family = self.db.cf_handle(&ColumnFamily::BchBestChain).unwrap();
        self.db
            .get_pinned_cf(&column_family, BEST_TIP_KEY)?
            .map(|bytes| {
                <[u8; 4]>::try_from(bytes.as_ref())
                    .map(u32::from_be_bytes)
                    .map_err(|_| StoreError::Serialization("best-chain tip height".into()))
            })
            .transpose()
    }

    /// The heights of the blocks on the best chain dated from `start` up to
    /// but not including `end`; an `end` of `u32::MAX` takes them up to the
    /// tip. `None` when the headers this store knows do not reach back to
    /// `start`.
    ///
    /// Block times follow their heights only roughly, so a block dated within
    /// hours of either end may fall on the wrong side of it.
    pub fn get_bch_heights_between(
        &self,
        start: u32,
        end: u32,
    ) -> Result<Option<Range<u32>>, StoreError> {
        let Some(tip) = self.get_bch_best_tip()? else {
            return Ok(None);
        };
        let first = self.first_bch_height_dated(start, tip)?;
        let end = self.first_bch_height_dated(end, tip)?;
        //* The block below the first is known to be older, or there is none below it.
        let reaches_back = match first.checked_sub(1) {
            Some(below) => self.bch_best_time(below)?.is_some(),
            None => true,
        };
        Ok(reaches_back.then_some(first..end))
    }

    /// The height of the first block dated `time` or later on the best chain
    /// up to `tip`, the height above `tip` when there is none. Heights with no
    /// known header count as older: they lie below the known ones.
    fn first_bch_height_dated(&self, time: u32, tip: u32) -> Result<u32, StoreError> {
        let mut lowest = 0;
        let mut end = tip.saturating_add(1);
        while lowest < end {
            let middle = lowest + (end - lowest) / 2;
            if self
                .bch_best_time(middle)?
                .is_some_and(|dated| dated >= time)
            {
                end = middle;
            } else {
                lowest = middle + 1;
            }
        }
        Ok(lowest)
    }

    /// The header time of the block at `height` on the best chain.
    fn bch_best_time(&self, height: u32) -> Result<Option<u32>, StoreError> {
        let Some(hash) = self.get_bch_best_hash(height)? else {
            return Ok(None);
        };
        Ok(self.get_bch_header(&hash)?.map(|known| known.header.time))
    }

    /// The known Bitcoin Cash header with hash `block_hash`, if any.
    pub fn get_bch_header(
        &self,
        block_hash: &BlockHash,
    ) -> Result<Option<KnownBchHeader>, StoreError> {
        let column_family = self.db.cf_handle(&ColumnFamily::BchHeaders).unwrap();
        self.db
            .get_pinned_cf(&column_family, encode::serialize(block_hash))?
            .map(|bytes| {
                encode::deserialize(&bytes)
                    .map_err(|error| StoreError::Serialization(error.to_string()))
            })
            .transpose()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shares::bch_asert::tests::{MAINNET_PAIRS, header};
    use crate::test_utils::store_test_bch_chain;
    use bitcoin::hashes::Hash;
    use tempfile::tempdir;

    /// A restart keeps each header's ticks and next interval as they were
    /// worked out, here a one-minute block's that its height alone would not
    /// give: nothing is learned again.
    #[test]
    fn a_known_header_is_found_by_its_hash_after_a_reopen() {
        let directory = tempdir().unwrap();
        let path = directory.path().to_str().unwrap().to_string();
        let known = KnownBchHeader {
            height: MAINNET_PAIRS[0].0,
            header: header(MAINNET_PAIRS[0].1),
            ticks: 199_470_060,
            next_interval: 60,
        };
        let store = Store::new(path.clone(), false).unwrap();
        assert_eq!(store.get_bch_header(&known.block_hash()).unwrap(), None);
        let mut batch = Store::get_write_batch();
        store.add_bch_header(&known, &mut batch);
        store.commit_batch(batch).unwrap();
        drop(store);

        let store = Store::new(path, false).unwrap();
        assert_eq!(
            store.get_bch_header(&known.block_hash()).unwrap(),
            Some(known)
        );
    }

    /// A reorg to a shorter chain drops the heights above the new tip.
    #[test]
    fn the_best_chain_index_follows_its_tip_up_and_down() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path().to_str().unwrap().to_string(), false).unwrap();
        let hash = |byte: u8| BlockHash::from_byte_array([byte; 32]);
        assert_eq!(store.get_bch_best_tip().unwrap(), None);

        store
            .set_bch_best_chain(&[(10, hash(1)), (11, hash(2)), (12, hash(3))], 12)
            .unwrap();
        assert_eq!(store.get_bch_best_tip().unwrap(), Some(12));
        assert_eq!(store.get_bch_best_hash(11).unwrap(), Some(hash(2)));

        store.set_bch_best_chain(&[(11, hash(9))], 11).unwrap();
        assert_eq!(store.get_bch_best_tip().unwrap(), Some(11));
        assert_eq!(store.get_bch_best_hash(10).unwrap(), Some(hash(1)));
        assert_eq!(store.get_bch_best_hash(11).unwrap(), Some(hash(9)));
        assert_eq!(store.get_bch_best_hash(12).unwrap(), None);
    }

    #[test]
    fn the_heights_between_two_times_take_the_first_and_leave_the_last() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path().to_str().unwrap().to_string(), false).unwrap();
        store_test_bch_chain(&store, 100, &[1_000, 2_000, 3_000, 4_000, 5_000]);
        assert_eq!(
            store.get_bch_heights_between(2_000, 4_000).unwrap(),
            Some(101..103)
        );
        assert_eq!(
            store.get_bch_heights_between(2_001, 4_001).unwrap(),
            Some(102..104)
        );
    }

    #[test]
    fn the_heights_up_to_no_end_reach_the_tip() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path().to_str().unwrap().to_string(), false).unwrap();
        store_test_bch_chain(&store, 100, &[1_000, 2_000, 3_000]);
        assert_eq!(
            store.get_bch_heights_between(1_500, u32::MAX).unwrap(),
            Some(101..103)
        );
    }

    #[test]
    fn a_time_after_the_tip_has_no_heights() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path().to_str().unwrap().to_string(), false).unwrap();
        store_test_bch_chain(&store, 100, &[1_000, 2_000, 3_000]);
        assert_eq!(
            store.get_bch_heights_between(3_001, u32::MAX).unwrap(),
            Some(103..103)
        );
    }

    /// The block at the lowest known height may not be the first since then.
    #[test]
    fn a_time_before_the_known_headers_is_not_answered() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path().to_str().unwrap().to_string(), false).unwrap();
        store_test_bch_chain(&store, 100, &[1_000, 2_000, 3_000]);
        assert_eq!(store.get_bch_heights_between(1_000, 3_000).unwrap(), None);
        assert_eq!(store.get_bch_heights_between(500, 3_000).unwrap(), None);
    }

    #[test]
    fn a_time_before_the_first_block_of_all_is_answered() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path().to_str().unwrap().to_string(), false).unwrap();
        store_test_bch_chain(&store, 0, &[1_000, 2_000, 3_000]);
        assert_eq!(store.get_bch_heights_between(0, 2_500).unwrap(), Some(0..2));
    }

    #[test]
    fn a_store_without_a_best_chain_knows_no_heights() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path().to_str().unwrap().to_string(), false).unwrap();
        assert_eq!(store.get_bch_heights_between(0, u32::MAX).unwrap(), None);
    }
}
