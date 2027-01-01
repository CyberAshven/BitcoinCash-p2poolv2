// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Claimed Bitcoin Cash block candidates and BCHN-accepted pool blocks.
//!
//! Share confirmation records headers meeting their own claimed targets in
//! the FoundBlocks column family. These are unverified candidates: they are
//! never exposed as found blocks until a trusted caller verifies BCHN
//! acceptance and records them separately in AcceptedFoundBlocks. Neither record changes share
//! confirmation, payout eligibility or any share-chain rule.
//!
//! The effort of an accepted block, the pool's work since the previous find,
//! is read from the share chain together with the block, so every node tells
//! the same. The node that submitted the block also snapshots its block
//! effort metric into the AcceptedBlockEffort column family, keyed by the
//! accepted blockhash: the effort of a block that the share chain cannot tell,
//! as of one whose share never enters it. Beside it goes the height of the
//! confirmed share chain, where the work of the next round begins after such
//! a block.
//!
//! An accepted block that later leaves BCHN's best chain, orphaned by a
//! Bitcoin Cash reorganisation, moves to the OrphanedFoundBlocks column
//! family under the same key, and back if BCHN reorganises to it again
//! before finalizing its height. Its effort snapshot stays where it is.
//!
//! A candidate whose height BCHN has finalized under another block can
//! never be accepted. It is written to the LostFoundBlocks column family
//! under the same key and is no longer a candidate, so a restart does not
//! check it again.

use super::{ColumnFamily, Store, writer::StoreError};
use crate::shares::share_block::ShareHeader;
use bitcoin::consensus::encode::{self, Decodable, Encodable};
use bitcoin::{BlockHash, Work};
use serde::{Deserialize, Serialize};
use std::ops::Range;
use tracing::warn;

/// Size of the big endian bitcoin height prefix in a block record key.
const HEIGHT_KEY_PREFIX_LENGTH: usize = 8;

/// Follows the blockhash in the AcceptedBlockEffort key of the share chain's
/// height at the effort reset.
const RESET_HEIGHT_KEY_SUFFIX: u8 = b'h';

/// How far a block's header time may run behind that of a block below it, as
/// [`Store::get_found_blocks_since`] allows for it: records are ordered by
/// height, and header times follow that order only roughly. The Bitcoin Cash
/// header rules (at most two hours ahead of the clock, past the median of
/// the last eleven blocks) keep it to hours, so a day leaves nothing out.
const HEADER_TIME_DISORDER_SECS: u32 = 24 * 3600;

/// How many heights below an earlier find a later one can lie: as deep as
/// BCHN reorganises its chain, in one-minute blocks
/// (`BCHN_FINALIZATION_TICKS`).
const DEEPEST_REORG_BLOCKS: u64 = 100;

/// Where a pool block ended a round, as the work of the share chain up to
/// there.
#[derive(Debug, Clone, Copy)]
enum RoundEnd {
    /// At its own share.
    AtShare(Work),
    /// At the confirmed height kept when the block reset the running counter,
    /// as its own share is not in the share chain.
    AtReset(Work),
}

/// A Bitcoin Cash block candidate, accepted only after BCHN verification.
///
/// Candidate and accepted column families use the same key and value
/// encoding. The key is the big endian Bitcoin Cash height followed by the
/// blockhash, so iteration is ordered by height and two blocks at the same
/// height do not collide. The value carries the remaining fields.
#[derive(Debug, Clone, PartialEq)]
pub struct FoundBlock {
    /// Bitcoin height of the found block
    pub bitcoin_height: u64,
    /// Hash of the found bitcoin block
    pub bitcoin_blockhash: BlockHash,
    /// Hash of the share whose header carries the bitcoin block
    pub share_blockhash: BlockHash,
    /// Bitcoin header time in seconds since the epoch
    pub bitcoin_time: u32,
    /// Bitcoin address of the miner that found the block
    pub miner_bitcoin_address: String,
    /// The work the pool did for the block, from the share chain, or from
    /// AcceptedBlockEffort when the share chain cannot tell it. Always `None`
    /// for candidates, and for an accepted block with neither.
    pub effort: Option<EffortSnapshot>,
}

/// The most recent found blocks and a bounded count of all entries, as
/// returned by `Store::get_latest_found_blocks`.
#[derive(Debug, Clone, PartialEq)]
pub struct LatestFoundBlocks {
    /// The most recent found blocks, highest bitcoin height first
    pub found_blocks: Vec<FoundBlock>,
    /// Number of entries counted, at most the scan limit
    pub counted: usize,
    /// True when more entries exist beyond the scan limit, so `counted`
    /// is a lower bound rather than the total
    pub scan_limit_reached: bool,
}

/// Where BCHN's best chain stood on an accepted pool block when it was last
/// checked, as returned by
/// `Store::get_latest_accepted_and_orphaned_found_blocks`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FoundBlockStatus {
    /// In BCHN's best chain: an AcceptedFoundBlocks entry.
    Accepted,
    /// Accepted once and since left BCHN's best chain: an
    /// OrphanedFoundBlocks entry.
    Orphaned,
}

/// The effort behind a found block: the confirmed sharechain work since the
/// previous find (the numerator of the effort ratio) and the network
/// difficulty of the block's header. Read from the share chain; kept in
/// AcceptedBlockEffort for when that cannot tell it.
///
/// The `network_difficulty` is the found block's own nBits, which
/// can be the proof-of-work limit on a test network that allows
/// minimum-difficulty blocks. Dashboards therefore re-derive the effort
/// denominator from the chain at read time (`ChainStoreHandle::effort_inputs`)
/// rather than using this value as the denominator.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct EffortSnapshot {
    /// Confirmed sharechain pool difficulty from the previous find up to
    /// this one's own share, that share included.
    pub work: f64,
    /// Network difficulty from the found block header's own nBits, the same
    /// mainnet-relative units as the live `network_difficulty` gauge.
    /// `None` in a snapshot of a header that could not be read.
    pub network_difficulty: Option<f64>,
}

/// A found block's effort inputs, derived at read time from the store:
/// the round's work and the difficulty the chain required of a block at
/// that height (`ChainStoreHandle::effort_inputs`).
///
/// Every field is `Option` because each degrades on its own: a block whose
/// share is not in the share chain may have no work, and a node that cannot
/// determine the chain (Bitcoin, scalenet, a pruned header) no chain
/// difficulty. Callers compose the response from what is known rather than
/// failing the read.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EffortInputs {
    /// The round's work from the found block's effort, `None` when it has
    /// none.
    pub work: Option<f64>,
    /// The difficulty Bitcoin Cash required of a block at this height: the
    /// found block's bitcoin prev's nBits under the network's rules,
    /// excluding the minimum-difficulty allowance. `None` when the chain
    /// cannot be determined from this node's store.
    pub chain_difficulty: Option<f64>,
}

/// The value half of a FoundBlocks entry, encoded with bitcoin consensus
/// encoding.
struct FoundBlockValue {
    share_blockhash: BlockHash,
    bitcoin_time: u32,
    miner_bitcoin_address: String,
}

impl Encodable for FoundBlockValue {
    fn consensus_encode<W: bitcoin::io::Write + ?Sized>(
        &self,
        writer: &mut W,
    ) -> Result<usize, bitcoin::io::Error> {
        let mut length = 0;
        length += self.share_blockhash.consensus_encode(writer)?;
        length += self.bitcoin_time.consensus_encode(writer)?;
        length += self.miner_bitcoin_address.consensus_encode(writer)?;
        Ok(length)
    }
}

impl Decodable for FoundBlockValue {
    fn consensus_decode<R: bitcoin::io::Read + ?Sized>(
        reader: &mut R,
    ) -> Result<Self, encode::Error> {
        Ok(FoundBlockValue {
            share_blockhash: BlockHash::consensus_decode(reader)?,
            bitcoin_time: u32::consensus_decode(reader)?,
            miner_bitcoin_address: String::consensus_decode(reader)?,
        })
    }
}

/// Build the FoundBlocks key: big endian bitcoin height, then blockhash.
pub(super) fn found_block_key(bitcoin_height: u64, bitcoin_blockhash: &BlockHash) -> Vec<u8> {
    let mut key = Vec::with_capacity(HEIGHT_KEY_PREFIX_LENGTH + 32);
    key.extend_from_slice(&bitcoin_height.to_be_bytes());
    key.extend_from_slice(&encode::serialize(bitcoin_blockhash));
    key
}

/// The AcceptedBlockEffort key: the accepted blockhash alone, enough to
/// identify the block and still readable at the point lookups the join
/// makes.
fn effort_key(bitcoin_blockhash: &BlockHash) -> Vec<u8> {
    encode::serialize(bitcoin_blockhash)
}

/// The AcceptedBlockEffort key of the share chain's height at the reset. It is
/// an entry of its own and no field of the snapshot, so a node that returns to
/// a version without it still reads the snapshots.
fn effort_reset_height_key(bitcoin_blockhash: &BlockHash) -> Vec<u8> {
    let mut key = effort_key(bitcoin_blockhash);
    key.push(RESET_HEIGHT_KEY_SUFFIX);
    key
}

impl Encodable for EffortSnapshot {
    fn consensus_encode<W: bitcoin::io::Write + ?Sized>(
        &self,
        writer: &mut W,
    ) -> Result<usize, bitcoin::io::Error> {
        let mut length = self.work.to_bits().consensus_encode(writer)?;
        length += self.network_difficulty.is_some().consensus_encode(writer)?;
        if let Some(network_difficulty) = self.network_difficulty {
            length += network_difficulty.to_bits().consensus_encode(writer)?;
        }
        Ok(length)
    }
}

impl Decodable for EffortSnapshot {
    fn consensus_decode<R: bitcoin::io::Read + ?Sized>(
        reader: &mut R,
    ) -> Result<Self, encode::Error> {
        let work = u64::consensus_decode(reader)?;
        let has_difficulty = bool::consensus_decode(reader)?;
        let network_difficulty = if has_difficulty {
            Some(f64::from_bits(u64::consensus_decode(reader)?))
        } else {
            None
        };
        Ok(EffortSnapshot {
            work: f64::from_bits(work),
            network_difficulty,
        })
    }
}

impl Store {
    /// Record claimed Bitcoin Cash block candidates from a confirmed share.
    ///
    /// Checks the share's header and the headers of each of its uncles,
    /// and records every one meeting its header's claimed target. This does
    /// not establish BCHN acceptance or expose a found block. Only
    /// header data is read, so this works for blocks promoted header-only
    /// below the prune height.
    ///
    /// Headers are read from the committed store, so the share and its
    /// uncles must have been stored in an earlier batch. A missing header
    /// is an error because confirmation requires it.
    pub(crate) fn record_found_blocks(
        &self,
        blockhash: &BlockHash,
        batch: &mut rocksdb::WriteBatch,
    ) -> Result<(), StoreError> {
        let header = self.get_required_share_header(blockhash)?;
        for uncle_hash in &header.uncles {
            let uncle_header = self.get_required_share_header(uncle_hash)?;
            self.put_found_block_if_bitcoin_block(&uncle_header, batch);
        }
        self.put_found_block_if_bitcoin_block(&header, batch);
        Ok(())
    }

    /// Read a share header, returning NotFound if it is absent.
    fn get_required_share_header(&self, blockhash: &BlockHash) -> Result<ShareHeader, StoreError> {
        self.get_share_header(blockhash)?
            .ok_or_else(|| StoreError::NotFound(format!("Share header not found for {blockhash}")))
    }

    /// Add an unverified FoundBlocks candidate when `header` meets the
    /// target claimed by its Bitcoin Cash header.
    ///
    /// The entry is derived from the header alone, so writing it again
    /// when a share is re-confirmed after a reorg writes identical bytes.
    fn put_found_block_if_bitcoin_block(
        &self,
        header: &ShareHeader,
        batch: &mut rocksdb::WriteBatch,
    ) {
        if !header.meets_bitcoin_difficulty() {
            return;
        }
        let column_family = self.db.cf_handle(&ColumnFamily::FoundBlocks).unwrap();
        let key = found_block_key(header.bitcoin_height, &header.bitcoin_header.block_hash());
        let value = FoundBlockValue {
            share_blockhash: header.block_hash(),
            bitcoin_time: header.bitcoin_header.time,
            miner_bitcoin_address: header.miner_bitcoin_address.to_string(),
        };
        batch.put_cf(&column_family, key, encode::serialize(&value));
    }

    /// Record a BCHN-accepted block, returning whether it was newly inserted.
    ///
    /// The caller must verify a successful BCHN submission or membership in
    /// BCHN's chain before calling. StoreWriter serializes the existence
    /// check and write so duplicate submissions cannot count a find twice.
    /// The share need not be persisted yet when our own submission succeeds.
    /// A block already recorded as orphaned is not inserted: only
    /// [`Self::restore_orphaned_found_block`] brings it back, so its find is
    /// never counted twice.
    pub(crate) fn record_accepted_found_block(
        &self,
        found_block: &FoundBlock,
    ) -> Result<bool, StoreError> {
        let column_family = self
            .db
            .cf_handle(&ColumnFamily::AcceptedFoundBlocks)
            .unwrap();
        let orphaned = self
            .db
            .cf_handle(&ColumnFamily::OrphanedFoundBlocks)
            .unwrap();
        let key = found_block_key(found_block.bitcoin_height, &found_block.bitcoin_blockhash);
        if self.db.get_pinned_cf(&column_family, &key)?.is_some()
            || self.db.get_pinned_cf(&orphaned, &key)?.is_some()
        {
            return Ok(false);
        }
        let value = FoundBlockValue {
            share_blockhash: found_block.share_blockhash,
            bitcoin_time: found_block.bitcoin_time,
            miner_bitcoin_address: found_block.miner_bitcoin_address.clone(),
        };
        let mut batch = Self::get_write_batch();
        batch.put_cf(&column_family, key, encode::serialize(&value));
        self.commit_batch(batch)?;
        Ok(true)
    }

    /// Record that an accepted block has left BCHN's best chain: move its
    /// entry from AcceptedFoundBlocks to OrphanedFoundBlocks in one batch.
    /// Returns whether it was accepted, so a second call changes nothing.
    /// The caller must have read another block at its height from BCHN.
    pub(crate) fn record_orphaned_found_block(
        &self,
        found_block: &FoundBlock,
    ) -> Result<bool, StoreError> {
        self.move_found_block(
            found_block,
            ColumnFamily::AcceptedFoundBlocks,
            ColumnFamily::OrphanedFoundBlocks,
        )
    }

    /// Record that an orphaned block is back in BCHN's best chain: move its
    /// entry from OrphanedFoundBlocks back to AcceptedFoundBlocks. Returns
    /// whether it was orphaned. Its effort snapshot never moved, so the find
    /// is listed as it was before.
    pub(crate) fn restore_orphaned_found_block(
        &self,
        found_block: &FoundBlock,
    ) -> Result<bool, StoreError> {
        self.move_found_block(
            found_block,
            ColumnFamily::OrphanedFoundBlocks,
            ColumnFamily::AcceptedFoundBlocks,
        )
    }

    /// Record that a candidate lost its height to a block BCHN has
    /// finalized: BCHN can never accept it, so it is no longer a candidate,
    /// and a restart does not ask BCHN about it again. Its FoundBlocks entry
    /// stays. Returns whether it was newly recorded; an accepted or orphaned
    /// block is never recorded as lost. The caller must have read another
    /// block at its height from BCHN's best chain, finalized there.
    pub(crate) fn record_lost_found_block(
        &self,
        found_block: &FoundBlock,
    ) -> Result<bool, StoreError> {
        let lost = self.db.cf_handle(&ColumnFamily::LostFoundBlocks).unwrap();
        let accepted = self
            .db
            .cf_handle(&ColumnFamily::AcceptedFoundBlocks)
            .unwrap();
        let orphaned = self
            .db
            .cf_handle(&ColumnFamily::OrphanedFoundBlocks)
            .unwrap();
        let key = found_block_key(found_block.bitcoin_height, &found_block.bitcoin_blockhash);
        if self.db.get_pinned_cf(&lost, &key)?.is_some()
            || self.db.get_pinned_cf(&accepted, &key)?.is_some()
            || self.db.get_pinned_cf(&orphaned, &key)?.is_some()
        {
            return Ok(false);
        }
        let value = FoundBlockValue {
            share_blockhash: found_block.share_blockhash,
            bitcoin_time: found_block.bitcoin_time,
            miner_bitcoin_address: found_block.miner_bitcoin_address.clone(),
        };
        let mut batch = Self::get_write_batch();
        batch.put_cf(&lost, key, encode::serialize(&value));
        self.commit_batch(batch)?;
        Ok(true)
    }

    /// Add `found_block` as an unverified candidate, as confirming the share
    /// that carries it does, for tests that drive the found block verifier
    /// against a real node without building a share chain.
    #[cfg(feature = "test-utils")]
    pub fn add_candidate_found_block(&self, found_block: &FoundBlock) -> Result<(), StoreError> {
        let candidates = self.db.cf_handle(&ColumnFamily::FoundBlocks).unwrap();
        let key = found_block_key(found_block.bitcoin_height, &found_block.bitcoin_blockhash);
        let value = FoundBlockValue {
            share_blockhash: found_block.share_blockhash,
            bitcoin_time: found_block.bitcoin_time,
            miner_bitcoin_address: found_block.miner_bitcoin_address.clone(),
        };
        let mut batch = Self::get_write_batch();
        batch.put_cf(&candidates, key, encode::serialize(&value));
        self.commit_batch(batch)?;
        Ok(())
    }

    /// Move `found_block`'s entry from `from` to `to` in one batch, value
    /// unchanged, returning whether `from` held it.
    fn move_found_block(
        &self,
        found_block: &FoundBlock,
        from: ColumnFamily,
        to: ColumnFamily,
    ) -> Result<bool, StoreError> {
        let from_family = self.db.cf_handle(&from).unwrap();
        let to_family = self.db.cf_handle(&to).unwrap();
        let key = found_block_key(found_block.bitcoin_height, &found_block.bitcoin_blockhash);
        let Some(value) = self.db.get_cf(&from_family, &key)? else {
            return Ok(false);
        };
        let mut batch = Self::get_write_batch();
        batch.delete_cf(&from_family, &key);
        batch.put_cf(&to_family, &key, value);
        self.commit_batch(batch)?;
        Ok(true)
    }

    /// Keep the effort snapshot taken when this node's own find reset the
    /// block effort metric, and the height of the confirmed share chain,
    /// written right after [`Self::record_accepted_found_block`] inserts the
    /// accepted block. Both are read only while the share chain cannot tell
    /// the effort, and are annotations: if they cannot be written the accepted
    /// block still stands, without effort, and a height that cannot be read
    /// is logged and left out.
    ///
    /// The height is read here, just after the reset. An effort counted from
    /// it leaves out a share confirmed between the two, so it can be too low
    /// by that share and never too high.
    pub(crate) fn set_accepted_found_block_effort(
        &self,
        bitcoin_blockhash: &BlockHash,
        snapshot: EffortSnapshot,
    ) -> Result<(), StoreError> {
        let column_family = self
            .db
            .cf_handle(&ColumnFamily::AcceptedBlockEffort)
            .expect("accepted_block_effort CF registered on read-write open");
        let mut batch = Self::get_write_batch();
        batch.put_cf(
            &column_family,
            effort_key(bitcoin_blockhash),
            encode::serialize(&snapshot),
        );
        match self.get_top_confirmed_height() {
            Ok(height) => batch.put_cf(
                &column_family,
                effort_reset_height_key(bitcoin_blockhash),
                encode::serialize(&height),
            ),
            //* No share chain yet, so there is no height to keep.
            Err(StoreError::NotFound(_)) => {}
            Err(error) => warn!(
                "Cannot keep the share chain height for found block {bitcoin_blockhash}: {error}"
            ),
        }
        self.commit_batch(batch)?;
        Ok(())
    }

    /// The effort snapshot kept for an accepted block, `None` when another
    /// node submitted the block or its snapshot failed to write.
    pub fn get_accepted_found_block_effort(
        &self,
        bitcoin_blockhash: &BlockHash,
    ) -> Result<Option<EffortSnapshot>, StoreError> {
        self.get_effort_entry(effort_key(bitcoin_blockhash))
    }

    /// The height the confirmed share chain had just after an accepted block
    /// reset the block effort metric, `None` for a block without a snapshot,
    /// one accepted before this height was kept or one whose height could not
    /// be read then.
    pub fn get_effort_reset_height(
        &self,
        bitcoin_blockhash: &BlockHash,
    ) -> Result<Option<u32>, StoreError> {
        self.get_effort_entry(effort_reset_height_key(bitcoin_blockhash))
    }

    /// Decode the AcceptedBlockEffort entry at `key`. Read-write and read-only
    /// opens both open the column family; a store without one reads as having
    /// no entries.
    fn get_effort_entry<T: Decodable>(&self, key: Vec<u8>) -> Result<Option<T>, StoreError> {
        let Some(column_family) = self.db.cf_handle(&ColumnFamily::AcceptedBlockEffort) else {
            return Ok(None);
        };
        match self.db.get_pinned_cf(&column_family, key)? {
            Some(value) => Ok(Some(encode::deserialize(&value)?)),
            None => Ok(None),
        }
    }

    /// The effort behind `found_block`: the work the share chain gained from
    /// the pool block before it to this one's share.
    ///
    /// Read from the share chain, so a node that was off or syncing when the
    /// block was found tells the same as the others. Only after an orphaned
    /// block can they differ: a node that never saw that one accepted counts
    /// from the block before. When its share is not in the share chain, or the
    /// pool block before it does not say where its round ended, the snapshot
    /// kept at its acceptance stands, if any.
    fn found_block_effort(
        &self,
        found_block: &FoundBlock,
    ) -> Result<Option<EffortSnapshot>, StoreError> {
        if let Some(header) = self.get_share_header(&found_block.share_blockhash)?
            && let Some(chain_work) = self.share_chain_work(&found_block.share_blockhash)?
            && let Some(work_before) =
                self.chain_work_at_find(found_block.bitcoin_height, 0, |work| work < chain_work)?
        {
            Ok(Some(EffortSnapshot {
                work: difficulty_gained(work_before, chain_work),
                network_difficulty: Some(header.bitcoin_network_difficulty()),
            }))
        } else {
            self.get_accepted_found_block_effort(&found_block.bitcoin_blockhash)
        }
    }

    /// The work the share chain gained since the last pool block, or since the
    /// genesis share when there is none: the numerator of the live block
    /// effort. On Bitcoin the chain's work has its uncles' in it
    /// (`ChainWorkRule`).
    ///
    /// An error when the last pool block does not say where its round ended:
    /// the caller decides whether to start at zero or to go on with what it
    /// has counted.
    pub fn work_since_last_block(&self) -> Result<f64, StoreError> {
        let work_before = self
            .chain_work_at_find(u64::MAX, DEEPEST_REORG_BLOCKS, |_| true)?
            .ok_or_else(|| {
                StoreError::NotFound("end of the last pool block's round or genesis share".into())
            })?;
        Ok(difficulty_gained(work_before, self.get_total_work()?))
    }

    /// The share chain's work at the newest pool block up to `bitcoin_height`
    /// whose work `counts`, or at the genesis share when there is none.
    ///
    /// An orphaned block counts too: the pool found it, and its work for the
    /// next one began there. When the newest block does not say where its
    /// round ended ([`Self::work_at_round_end`]), `None`: counting from the one
    /// before it would overstate the work since. Two blocks at one height do
    /// not say which came first. One below a block that says it is passed
    /// over, as it was normally found earlier.
    ///
    /// A block whose work does not count was found later than the one asked
    /// about, as its share shows. The height of a reset shows no such thing: the
    /// share chain can have gone over to other shares since, or a share was
    /// confirmed between the reset and the reading of the height. Then it is as
    /// if the block said nothing.
    ///
    /// After a reorganisation of the Bitcoin Cash chain a later find can lie
    /// below an earlier one, so the greatest work among the blocks down to
    /// `reorg_blocks` heights below the first that counts is the newest. Each
    /// block on the way is a read, which a list of blocks spares with 0.
    fn chain_work_at_find(
        &self,
        bitcoin_height: u64,
        reorg_blocks: u64,
        counts: impl Fn(Work) -> bool,
    ) -> Result<Option<Work>, StoreError> {
        let families = [
            ColumnFamily::AcceptedFoundBlocks,
            ColumnFamily::OrphanedFoundBlocks,
        ];
        let mut iterators = Vec::with_capacity(families.len());
        for column_family in families.iter().filter_map(|name| self.db.cf_handle(name)) {
            let mut iterator = self.db.raw_iterator_cf(&column_family);
            //* A key is its height and more, so this lands on the last one at the height or below.
            iterator.seek_for_prev(bitcoin_height.saturating_add(1).to_be_bytes());
            iterators.push(iterator);
        }
        //* The height of the first block that counts, and the greatest work so far.
        let mut newest: Option<(u64, Work)> = None;
        while let Some(iterator) = iterators
            .iter_mut()
            .max_by(|left, right| left.key().cmp(&right.key()))
            && let (Some(key), Some(value)) = (iterator.key(), iterator.value())
            && newest.is_none_or(|(height, _)| {
                key >= height.saturating_sub(reorg_blocks).to_be_bytes().as_slice()
            })
        {
            let found_block = decode_found_block(key, value)?;
            match self.work_at_round_end(&found_block)? {
                Some(RoundEnd::AtShare(work) | RoundEnd::AtReset(work)) if counts(work) => {
                    newest = Some(
                        newest.map_or((found_block.bitcoin_height, work), |(height, greatest)| {
                            (height, greatest.max(work))
                        }),
                    );
                }
                Some(RoundEnd::AtShare(_)) => {}
                _ if newest.is_some_and(|(height, _)| found_block.bitcoin_height < height) => {}
                _ => return Ok(None),
            }
            iterator.prev();
        }
        for iterator in &iterators {
            iterator.status()?;
        }
        match (newest, self.get_genesis_blockhash()) {
            (None, Some(genesis)) => self.share_chain_work(&genesis),
            (newest, _) => Ok(newest.map(|(_, work)| work)),
        }
    }

    /// Where `found_block` ended a round: at its share, or for a block without
    /// one at the height of the confirmed chain kept when it reset the running
    /// counter. `None` when this node has neither, or has gone over to a
    /// confirmed chain that does not reach that height.
    ///
    /// A block has no share in the share chain when its hash met a
    /// minimum-difficulty target and was too weak for one.
    fn work_at_round_end(&self, found_block: &FoundBlock) -> Result<Option<RoundEnd>, StoreError> {
        if let Some(work) = self.share_chain_work(&found_block.share_blockhash)? {
            return Ok(Some(RoundEnd::AtShare(work)));
        }
        let Some(height) = self.get_effort_reset_height(&found_block.bitcoin_blockhash)? else {
            return Ok(None);
        };
        match self.get_confirmed_at_height(height) {
            Ok(share_blockhash) => Ok(self
                .share_chain_work(&share_blockhash)?
                .map(RoundEnd::AtReset)),
            Err(StoreError::NotFound(_)) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// The work of the share chain up to the share `share_blockhash`, `None`
    /// when this node does not have the share.
    fn share_chain_work(&self, share_blockhash: &BlockHash) -> Result<Option<Work>, StoreError> {
        match self.get_block_metadata(share_blockhash) {
            Ok(metadata) => Ok(Some(metadata.chain_work)),
            Err(StoreError::NotFound(_)) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Return BCHN-accepted pool blocks, ordered by Bitcoin Cash height.
    pub fn get_found_blocks(&self) -> Result<Vec<FoundBlock>, StoreError> {
        let column_family = self
            .db
            .cf_handle(&ColumnFamily::AcceptedFoundBlocks)
            .unwrap();
        let mut found_blocks = Vec::new();
        for item in self
            .db
            .iterator_cf(&column_family, rocksdb::IteratorMode::Start)
        {
            let (key, value) = item?;
            let mut found_block = decode_found_block(&key, &value)?;
            found_block.effort = self.found_block_effort(&found_block)?;
            found_blocks.push(found_block);
        }
        Ok(found_blocks)
    }

    /// Return the BCHN-accepted pool block with hash `bitcoin_blockhash` and
    /// its effort, `None` when the pool has no such block.
    ///
    /// A record's key starts with the block's height, which the caller does
    /// not know, so this walks the keys from the highest one. Only the value
    /// of the block found is read.
    pub fn get_accepted_found_block_by_blockhash(
        &self,
        bitcoin_blockhash: &BlockHash,
    ) -> Result<Option<FoundBlock>, StoreError> {
        let column_family = self
            .db
            .cf_handle(&ColumnFamily::AcceptedFoundBlocks)
            .unwrap();
        let wanted = encode::serialize(bitcoin_blockhash);
        let mut iterator = self.db.raw_iterator_cf(&column_family);
        iterator.seek_to_last();
        while let Some(key) = iterator.key()
            && !key.ends_with(&wanted)
        {
            iterator.prev();
        }
        let found_block = match (iterator.key(), iterator.value()) {
            (Some(key), Some(value)) => {
                let mut found_block = decode_found_block(key, value)?;
                found_block.effort = self.found_block_effort(&found_block)?;
                Some(found_block)
            }
            _ => None,
        };
        iterator.status()?;
        Ok(found_block)
    }

    /// Return the subset of `share_hashes`, in input order, whose share
    /// headers name a Bitcoin Cash block BCHN accepted and still has in its
    /// best chain. Missing share headers are skipped.
    pub fn get_accepted_found_block_share_hashes(
        &self,
        share_hashes: &[BlockHash],
    ) -> Result<Vec<BlockHash>, StoreError> {
        let headers = self.get_share_headers(share_hashes)?;
        let mut accepted = Vec::with_capacity(headers.len());
        for (share_hash, header) in headers {
            if self.is_accepted_found_block_share(
                header.bitcoin_height,
                &header.bitcoin_header.block_hash(),
                &share_hash,
            )? {
                accepted.push(share_hash);
            }
        }
        Ok(accepted)
    }

    /// Whether a block at `bitcoin_height` is a pool block BCHN accepted and
    /// still has in its best chain.
    pub(super) fn is_accepted_found_block(
        &self,
        bitcoin_height: u64,
        bitcoin_blockhash: &BlockHash,
    ) -> Result<bool, StoreError> {
        let column_family = self
            .db
            .cf_handle(&ColumnFamily::AcceptedFoundBlocks)
            .unwrap();
        let key = found_block_key(bitcoin_height, bitcoin_blockhash);
        Ok(self.db.get_pinned_cf(&column_family, key)?.is_some())
    }

    /// Whether `share_blockhash` is the exact share recorded for an accepted
    /// pool block at `bitcoin_height` with `bitcoin_blockhash`.
    fn is_accepted_found_block_share(
        &self,
        bitcoin_height: u64,
        bitcoin_blockhash: &BlockHash,
        share_blockhash: &BlockHash,
    ) -> Result<bool, StoreError> {
        let column_family = self
            .db
            .cf_handle(&ColumnFamily::AcceptedFoundBlocks)
            .unwrap();
        let key = found_block_key(bitcoin_height, bitcoin_blockhash);
        let Some(value) = self.db.get_pinned_cf(&column_family, key)? else {
            return Ok(false);
        };
        let decoded: FoundBlockValue = encode::deserialize(&value)?;
        Ok(decoded.share_blockhash == *share_blockhash)
    }

    /// Whether a block at `bitcoin_height` is known to this store as a
    /// confirmed-share candidate, an accepted pool block, or an orphaned pool
    /// block. A store opened without one of those column families treats it
    /// as absent.
    pub fn has_found_block(
        &self,
        bitcoin_height: u64,
        bitcoin_blockhash: &BlockHash,
    ) -> Result<bool, StoreError> {
        let key = found_block_key(bitcoin_height, bitcoin_blockhash);
        let column_families = [
            ColumnFamily::FoundBlocks,
            ColumnFamily::AcceptedFoundBlocks,
            ColumnFamily::OrphanedFoundBlocks,
        ];
        for column_family in column_families {
            if let Some(handle) = self.db.cf_handle(&column_family)
                && self.db.get_pinned_cf(&handle, &key)?.is_some()
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// How many BCHN-accepted pool blocks lie from height `first` to `last`,
    /// both counted. Only the keys in between are read.
    pub(super) fn count_accepted_found_blocks(
        &self,
        first: u64,
        last: u64,
    ) -> Result<u64, StoreError> {
        let column_family = self
            .db
            .cf_handle(&ColumnFamily::AcceptedFoundBlocks)
            .unwrap();
        let mut iterator = self.db.raw_iterator_cf(&column_family);
        let mut count = 0;
        iterator.seek(first.to_be_bytes());
        while let Some(key) = iterator.key()
            && key < last.saturating_add(1).to_be_bytes().as_slice()
        {
            count += 1;
            iterator.next();
        }
        iterator.status()?;
        Ok(count)
    }

    /// Return the `limit` most recent BCHN-accepted pool blocks, highest
    /// bitcoin height first, with a count of entries bounded by
    /// `scan_limit`.
    ///
    /// Walks the keys from the end so only the returned entries are
    /// decoded and joined to their effort; the rest are counted
    /// without reading their values. The walk stops after `scan_limit`
    /// keys, so the cost of a call is bounded however many blocks have
    /// been found.
    pub fn get_latest_found_blocks(
        &self,
        limit: usize,
        scan_limit: usize,
    ) -> Result<LatestFoundBlocks, StoreError> {
        let column_family = self
            .db
            .cf_handle(&ColumnFamily::AcceptedFoundBlocks)
            .unwrap();
        let mut iterator = self.db.raw_iterator_cf(&column_family);
        // Not pre-sized from `limit`, which comes from a request: the vector
        // grows only with the blocks actually read.
        let mut found_blocks = Vec::new();
        let mut counted = 0;
        iterator.seek_to_last();
        while counted < scan_limit
            && let Some(key) = iterator.key()
        {
            if found_blocks.len() < limit {
                let value = iterator.value().ok_or_else(|| {
                    StoreError::Serialization(format!("Found block value missing for {key:?}"))
                })?;
                let mut found_block = decode_found_block(key, value)?;
                found_block.effort = self.found_block_effort(&found_block)?;
                found_blocks.push(found_block);
            }
            counted += 1;
            iterator.prev();
        }
        iterator.status()?;
        Ok(LatestFoundBlocks {
            found_blocks,
            counted,
            scan_limit_reached: iterator.valid(),
        })
    }

    /// Return one page of the BCHN-accepted pool blocks, highest bitcoin
    /// height first: the `limit` blocks below the `skip` highest, with their
    /// effort.
    ///
    /// The skipped entries are stepped over without reading their values,
    /// so a page deep in the list costs little more than the first one.
    pub fn get_found_blocks_page(
        &self,
        skip: usize,
        limit: usize,
    ) -> Result<Vec<FoundBlock>, StoreError> {
        let column_family = self
            .db
            .cf_handle(&ColumnFamily::AcceptedFoundBlocks)
            .unwrap();
        let mut iterator = self.db.raw_iterator_cf(&column_family);
        // Not pre-sized from `limit`, for the reason given in
        // `get_latest_found_blocks`.
        let mut found_blocks = Vec::new();
        let mut stepped_over = 0;
        iterator.seek_to_last();
        while stepped_over < skip && iterator.valid() {
            stepped_over += 1;
            iterator.prev();
        }
        while found_blocks.len() < limit
            && let (Some(key), Some(value)) = (iterator.key(), iterator.value())
        {
            let mut found_block = decode_found_block(key, value)?;
            found_block.effort = self.found_block_effort(&found_block)?;
            found_blocks.push(found_block);
            iterator.prev();
        }
        iterator.status()?;
        Ok(found_blocks)
    }

    /// Return the BCHN-accepted pool blocks whose header time is
    /// `oldest_time` or later, highest bitcoin height first, without their
    /// effort.
    ///
    /// The walk starts at the highest block and ends at the first one more
    /// than [`HEADER_TIME_DISORDER_SECS`] older than `oldest_time`, so its
    /// cost follows the time asked for, not the number of blocks ever found.
    pub fn get_found_blocks_since(&self, oldest_time: u32) -> Result<Vec<FoundBlock>, StoreError> {
        let column_family = self
            .db
            .cf_handle(&ColumnFamily::AcceptedFoundBlocks)
            .unwrap();
        let stop_before = oldest_time.saturating_sub(HEADER_TIME_DISORDER_SECS);
        let mut iterator = self.db.raw_iterator_cf(&column_family);
        let mut found_blocks = Vec::new();
        let mut reached_older_blocks = false;
        iterator.seek_to_last();
        while !reached_older_blocks
            && let (Some(key), Some(value)) = (iterator.key(), iterator.value())
        {
            let found_block = decode_found_block(key, value)?;
            reached_older_blocks = found_block.bitcoin_time < stop_before;
            if found_block.bitcoin_time >= oldest_time {
                found_blocks.push(found_block);
            }
            iterator.prev();
        }
        iterator.status()?;
        Ok(found_blocks)
    }

    /// Return the BCHN-accepted pool blocks at the bitcoin `heights`, highest
    /// first, without their effort.
    pub fn get_found_blocks_at(&self, heights: Range<u32>) -> Result<Vec<FoundBlock>, StoreError> {
        let column_family = self
            .db
            .cf_handle(&ColumnFamily::AcceptedFoundBlocks)
            .unwrap();
        let first_key = u64::from(heights.start).to_be_bytes();
        let mut iterator = self.db.raw_iterator_cf(&column_family);
        let mut found_blocks = Vec::new();
        //* A key is its height and more, so it sorts above the bare height: this lands on
        //* the highest block below the end.
        iterator.seek_for_prev(u64::from(heights.end).to_be_bytes());
        while let (Some(key), Some(value)) = (iterator.key(), iterator.value())
            && key >= first_key.as_slice()
        {
            found_blocks.push(decode_found_block(key, value)?);
            iterator.prev();
        }
        iterator.status()?;
        Ok(found_blocks)
    }

    /// Return pool blocks BCHN accepted and that have since left its best
    /// chain, ordered by Bitcoin Cash height, with their effort.
    /// A store opened read-only from before orphans were kept has none.
    pub fn get_orphaned_found_blocks(&self) -> Result<Vec<FoundBlock>, StoreError> {
        let Some(column_family) = self.db.cf_handle(&ColumnFamily::OrphanedFoundBlocks) else {
            return Ok(Vec::new());
        };
        let mut orphaned_blocks = Vec::new();
        for item in self
            .db
            .iterator_cf(&column_family, rocksdb::IteratorMode::Start)
        {
            let (key, value) = item?;
            let mut orphaned_block = decode_found_block(&key, &value)?;
            orphaned_block.effort = self.found_block_effort(&orphaned_block)?;
            orphaned_blocks.push(orphaned_block);
        }
        Ok(orphaned_blocks)
    }

    /// Return up to `limit` accepted and up to `limit` orphaned pool blocks,
    /// the highest Bitcoin Cash heights of each, merged highest first and cut
    /// to `limit`, each with where BCHN's best chain stood on it when last
    /// checked. Only keys and values are read, no effort, so the
    /// cost is bounded by `limit` however many blocks have been found.
    pub fn get_latest_accepted_and_orphaned_found_blocks(
        &self,
        limit: usize,
    ) -> Result<Vec<(FoundBlock, FoundBlockStatus)>, StoreError> {
        let mut latest: Vec<(FoundBlock, FoundBlockStatus)> = self
            .latest_entries(ColumnFamily::AcceptedFoundBlocks, limit)?
            .into_iter()
            .map(|found_block| (found_block, FoundBlockStatus::Accepted))
            .chain(
                self.latest_entries(ColumnFamily::OrphanedFoundBlocks, limit)?
                    .into_iter()
                    .map(|found_block| (found_block, FoundBlockStatus::Orphaned)),
            )
            .collect();
        latest.sort_by_key(|(found_block, _)| std::cmp::Reverse(found_block.bitcoin_height));
        latest.truncate(limit);
        Ok(latest)
    }

    /// The `limit` entries of `column_family` with the highest Bitcoin Cash
    /// heights, highest first, without their effort. A column family the
    /// store does not have reads as empty.
    fn latest_entries(
        &self,
        column_family: ColumnFamily,
        limit: usize,
    ) -> Result<Vec<FoundBlock>, StoreError> {
        let Some(column_family) = self.db.cf_handle(&column_family) else {
            return Ok(Vec::new());
        };
        let mut iterator = self.db.raw_iterator_cf(&column_family);
        let mut entries = Vec::new();
        iterator.seek_to_last();
        while entries.len() < limit
            && let (Some(key), Some(value)) = (iterator.key(), iterator.value())
        {
            entries.push(decode_found_block(key, value)?);
            iterator.prev();
        }
        iterator.status()?;
        Ok(entries)
    }

    /// Return claimed block candidates still awaiting BCHN verification.
    ///
    /// A FoundBlocks entry never establishes BCHN acceptance. Accepted keys
    /// are skipped so periodic verification does not query them again,
    /// orphaned keys so a block BCHN reorganises back to is restored, never
    /// accepted a second time, and lost keys because BCHN can no longer
    /// accept them.
    pub fn get_candidate_found_blocks(&self) -> Result<Vec<FoundBlock>, StoreError> {
        let candidates = self.db.cf_handle(&ColumnFamily::FoundBlocks).unwrap();
        let accepted = self
            .db
            .cf_handle(&ColumnFamily::AcceptedFoundBlocks)
            .unwrap();
        let orphaned = self.db.cf_handle(&ColumnFamily::OrphanedFoundBlocks);
        let lost = self.db.cf_handle(&ColumnFamily::LostFoundBlocks);
        let mut found_blocks = Vec::new();
        for item in self
            .db
            .iterator_cf(&candidates, rocksdb::IteratorMode::Start)
        {
            let (key, value) = item?;
            let is_accepted = self.db.get_pinned_cf(&accepted, &key)?.is_some();
            let is_orphaned = match &orphaned {
                Some(orphaned) => self.db.get_pinned_cf(orphaned, &key)?.is_some(),
                None => false,
            };
            let is_lost = match &lost {
                Some(lost) => self.db.get_pinned_cf(lost, &key)?.is_some(),
                None => false,
            };
            if !is_accepted && !is_orphaned && !is_lost {
                found_blocks.push(decode_found_block(&key, &value)?);
            }
        }
        Ok(found_blocks)
    }
}

/// The work the share chain gained from `before` to `after`, in units of
/// difficulty; zero when it gained none.
fn difficulty_gained(before: Work, after: Work) -> f64 {
    if after > before {
        (after - before).to_target().difficulty_float()
    } else {
        0.0
    }
}

/// Decode a FoundBlocks entry from its key and value bytes.
fn decode_found_block(key: &[u8], value: &[u8]) -> Result<FoundBlock, StoreError> {
    let (height_bytes, blockhash_bytes) = key
        .split_at_checked(HEIGHT_KEY_PREFIX_LENGTH)
        .ok_or_else(|| StoreError::Serialization(format!("Found block key too short: {key:?}")))?;
    let bitcoin_height = u64::from_be_bytes(height_bytes.try_into().map_err(|_| {
        StoreError::Serialization(format!("Invalid found block height: {height_bytes:?}"))
    })?);
    let bitcoin_blockhash: BlockHash = encode::deserialize(blockhash_bytes)?;
    let decoded_value: FoundBlockValue = encode::deserialize(value)?;
    Ok(FoundBlock {
        bitcoin_height,
        bitcoin_blockhash,
        share_blockhash: decoded_value.share_blockhash,
        bitcoin_time: decoded_value.bitcoin_time,
        miner_bitcoin_address: decoded_value.miner_bitcoin_address,
        effort: None,
    })
}

#[cfg(test)]
mod tests;
