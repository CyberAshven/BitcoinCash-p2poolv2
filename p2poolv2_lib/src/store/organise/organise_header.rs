// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::config::Chain;
use crate::store::block_tx_metadata::{ChainMembership, Status};
use crate::{
    shares::share_block::ShareHeader,
    store::{block_tx_metadata::BlockMetadata, writer::StoreError},
};
use bitcoin::{BlockHash, Work};
use tracing::{debug, info};

use super::{Height, Store, TopResult};

/// Protocol tag for the Bitcoin Cash chain work rule: a share adds only its
/// own work to its chain's work, not the work of the uncles it names
/// ([`ChainWorkRule::OwnWork`]). Uncles are still paid. A node without the
/// rule picks another candidate tip whenever a branch names more uncles, so
/// the two must not peer.
pub const BCH_OWN_WORK_RULE_TAG: &str = "own-work";

/// What a share adds to its parent's chain work, the work the candidate
/// chain is chosen by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChainWorkRule {
    /// Its own work and the own work of each uncle it names, each uncle
    /// counted once: upstream P2Poolv2's rule since its commit 604fe3ce,
    /// kept on Bitcoin.
    WithUncles,
    /// Its own work only, on Bitcoin Cash. Counting uncle work let a fork
    /// mined in private name the public chain's shares as uncles and gain
    /// their whole work at every height, while the share chain's ASERT made
    /// the fork's own shares as light as its hashrate was small: a fraction
    /// of a percent of all hashrate outgrew the public chain within the
    /// reorg limit. With own work only a fork needs about half. Uncles are
    /// still paid 9/10 (`UNCLE_WEIGHT_FACTOR`).
    OwnWork,
}

impl ChainWorkRule {
    /// The rule `chain`'s share chain uses.
    pub const fn for_chain(chain: Chain) -> Self {
        match chain {
            Chain::Bitcoin => Self::WithUncles,
            Chain::BitcoinCash => Self::OwnWork,
        }
    }
}

impl Store {
    /// Organise a share header into the candidate chain.
    ///
    /// Reads block metadata, top candidate, and top confirmed from the store,
    /// then extends or reorgs the candidate chain as needed. Also records the
    /// header as the nephew of each uncle it references in the uncles index.
    ///
    /// Returns the new candidate height and chain if the candidate chain
    /// changed, or None if unchanged.
    pub(crate) fn organise_header(
        &self,
        header: &ShareHeader,
        batch: &mut rocksdb::WriteBatch,
    ) -> Result<Option<Height>, StoreError> {
        let blockhash = header.block_hash();
        debug!(
            "organise_header called for {blockhash} with prev blockhash {}",
            header.prev_share_blockhash
        );

        if self.is_deep_split_stopped() {
            debug!("Skipping organise_header for {blockhash}: paused on deep share-chain split");
            return Ok(None);
        }

        let mut metadata = match self.get_block_metadata(&blockhash) {
            Ok(existing) => {
                debug!("Block {blockhash} already has metadata, skipping header setup");
                self.repair_height_index_if_needed(header, &blockhash, &existing, batch)?;
                existing
            }
            Err(_) => {
                let metadata = self.initialise_new_header(header, &blockhash, batch)?;
                // Commit the header and metadata now so that subsequent
                // reads in reorg_candidate -> get_branch_to_chain can
                // find this header in the database. Without this commit
                // the header only exists in the uncommitted WriteBatch
                // and the reorg walk fails with "branch point not found".
                self.commit_batch(std::mem::take(batch))
                    .map_err(|error| StoreError::Database(error.to_string()))?;
                *batch = Store::get_write_batch();
                metadata
            }
        };

        // A Confirmed or Invalid block must not be re-organised into the candidate
        // chain.
        if metadata.chain == ChainMembership::Confirmed || metadata.status == Status::Invalid {
            return Ok(None);
        }

        let top_candidate = self.get_top_candidate().ok();
        let Some(top_confirmed) = self.get_top_confirmed().ok() else {
            return Err(StoreError::Database(
                "organise_header called without a genesis block".into(),
            ));
        };

        debug!("top candidate {:?}", top_candidate);
        debug!("top confirmed {:?}", top_confirmed);

        if self.block_conflicts_with_trusted_shares_fast(
            &blockhash,
            &header.prev_share_blockhash,
            &metadata,
        )? {
            info!(
                "Refusing candidate update to {blockhash}: branch does not match a trusted share"
            );
            return Ok(None);
        }

        if let Some(extended_height) =
            self.should_extend_candidates(header, &metadata, top_candidate.as_ref())?
        {
            if top_candidate
                .as_ref()
                .is_none_or(|top| top_confirmed.height > top.height)
                && self.branch_conflicts_with_trusted_shares(
                    &blockhash,
                    &header.prev_share_blockhash,
                    &metadata,
                    top_candidate.as_ref(),
                    &top_confirmed,
                )?
            {
                info!(
                    "Refusing candidate update to {blockhash}: branch does not match a trusted share"
                );
                return Ok(None);
            }
            if self.detect_deep_split_before_candidate_extension(
                &blockhash,
                extended_height,
                metadata.chain_work,
                u64::from(header.time),
                top_candidate.as_ref(),
                &top_confirmed,
            )? {
                return Ok(None);
            }
            return self.extend_candidate_chain(&blockhash, extended_height, &mut metadata, batch);
        }

        // Check both arrival orders (heavier-second and weaker-second) when
        // behind, skipping blocks already on the candidate chain.
        if metadata.chain != ChainMembership::Candidate
            && self.detect_and_stop_deep_split(
                &blockhash,
                &header.prev_share_blockhash,
                &metadata,
                top_candidate.as_ref(),
                &top_confirmed,
            )?
        {
            return Ok(None);
        }

        if self.should_reorg_candidate(&blockhash, &metadata, top_candidate.as_ref()) {
            let incoming_outmatches_confirmed = metadata.expected_height.is_some_and(|height| {
                self.matched_trusted_share_count(height)
                    > self.matched_trusted_share_count(top_confirmed.height)
            });
            // Refuse, without walking the branch again, a reorg refused before
            // for forking below the reorg floor, or one to a child of such a
            // refused block. A branch reaching more trusted shares than the
            // confirmed chain is never blocked by the reorg floor.
            if !incoming_outmatches_confirmed
                && let Some((split_hash, split_height)) =
                    self.reorg_refused_before_details(&blockhash, &header.prev_share_blockhash)?
            {
                self.record_refused_reorg_split(
                    &blockhash,
                    &metadata,
                    top_candidate.as_ref(),
                    &top_confirmed,
                    split_hash,
                    split_height,
                );
                debug!("Refusing candidate reorg to {blockhash}: its branch was refused before");
                return Ok(None);
            }
            if self.branch_conflicts_with_trusted_shares(
                &blockhash,
                &header.prev_share_blockhash,
                &metadata,
                top_candidate.as_ref(),
                &top_confirmed,
            )? {
                info!(
                    "Refusing candidate update to {blockhash}: branch does not match a trusted share"
                );
                return Ok(None);
            }
            // Refuse a reorg whose branch descends through an Invalid block.
            if self.reorg_branch_has_invalid(&blockhash)? {
                self.remember_invalid_ancestor_block(blockhash);
                debug!(
                    "Refusing candidate reorg to {blockhash}: branch passes through an Invalid block"
                );
                return Ok(None);
            }
            // Refuse a reorg forking more than MAX_REORG_DEPTH below the
            // confirmed tip: its blocks may spend outputs this node never
            // fetched or stamped with an unknown coinbase root.
            if !incoming_outmatches_confirmed
                && let Some((split_hash, split_height)) =
                    self.reorg_branch_below_reorg_floor(&blockhash)?
            {
                self.record_refused_reorg_split(
                    &blockhash,
                    &metadata,
                    top_candidate.as_ref(),
                    &top_confirmed,
                    split_hash,
                    split_height,
                );
                info!(
                    "Refusing candidate reorg to {blockhash}: branch forks more than MAX_REORG_DEPTH below the confirmed tip"
                );
                return Ok(None);
            }
            return self.reorg_candidate_chain(&blockhash, top_candidate.as_ref(), batch);
        }

        Ok(None)
    }

    /// Extend the candidate chain with a new block and walk forward
    /// to include any children that were waiting for this block.
    fn extend_candidate_chain(
        &self,
        blockhash: &BlockHash,
        extended_height: Height,
        metadata: &mut BlockMetadata,
        batch: &mut rocksdb::WriteBatch,
    ) -> Result<Option<Height>, StoreError> {
        debug!("Extending candidate");
        self.append_to_candidates(blockhash, extended_height, metadata, batch)?;

        let mut new_entries = vec![(extended_height, *blockhash)];
        let final_height = self.extend_candidates_with_children(
            extended_height,
            blockhash,
            &mut new_entries,
            batch,
            None,
        )?;
        if let Some((tip_height, tip_hash)) = new_entries.last().copied() {
            let tip_work = if tip_hash == *blockhash {
                Some(metadata.chain_work)
            } else {
                self.get_block_metadata(&tip_hash)
                    .ok()
                    .map(|meta| meta.chain_work)
            };
            if let Some(work) = tip_work {
                self.refresh_refused_deep_split_local_tip(
                    &tip_hash,
                    tip_height,
                    work,
                    self.tip_time(&tip_hash),
                );
            }
        }
        debug!("new candidate height after extending candidates {final_height}");
        Ok(Some(final_height))
    }

    /// Reorg the candidate chain to a fork with more work, then walk
    /// forward to include any children beyond the new tip.
    fn reorg_candidate_chain(
        &self,
        blockhash: &BlockHash,
        top_candidate: Option<&TopResult>,
        batch: &mut rocksdb::WriteBatch,
    ) -> Result<Option<Height>, StoreError> {
        let (new_height, reorg_chain) = self.reorg_candidate(blockhash, top_candidate, batch)?;
        debug!("new candidate height after reorging candidates {new_height}");

        let reorg_tip_hash = reorg_chain.last().expect("reorg chain is non-empty").1;
        let mut new_entries = Vec::new();
        let final_height = self.extend_candidates_with_children(
            new_height,
            &reorg_tip_hash,
            &mut new_entries,
            batch,
            None,
        )?;
        debug!("new candidate height after reorg + forward walk {final_height}");
        Ok(Some(final_height))
    }

    /// Ensure the height-to-blockhash index contains this block.
    ///
    /// When a block's metadata already exists (e.g. from a previous
    /// gossip or partial sync), `initialise_new_header` is skipped.
    /// This means `set_height_to_blockhash` was never called for this
    /// height, leaving the block invisible to height-based scans such
    /// as `get_candidate_blocks_missing_data`. This function checks
    /// whether the block appears in the height index at its expected
    /// height and adds it if missing.
    fn repair_height_index_if_needed(
        &self,
        header: &ShareHeader,
        blockhash: &BlockHash,
        metadata: &BlockMetadata,
        batch: &mut rocksdb::WriteBatch,
    ) -> Result<(), StoreError> {
        let expected_height = match metadata.expected_height {
            Some(height) => height,
            None => return Ok(()),
        };

        let existing_hashes = self.get_blockhashes_for_height(expected_height);
        if existing_hashes.contains(blockhash) {
            return Ok(());
        }

        debug!("Repairing missing height index entry for {blockhash} at height {expected_height}");
        self.add_share_header(header, batch)?;
        self.set_height_to_blockhash(blockhash, expected_height, batch)?;
        Ok(())
    }

    /// Persist a new header and initialise its metadata.
    ///
    /// Stores the header, computes height and chain work from the
    /// parent, records uncle references in the block and uncles
    /// indexes, and writes initial metadata with HeaderValid status.
    ///
    /// Chain work is the parent's chain work plus the header's own work, and
    /// on Bitcoin the own work of each uncle it lists too
    /// ([`ChainWorkRule`]). Errors if the parent is not in the store, or on
    /// Bitcoin an uncle header.
    fn initialise_new_header(
        &self,
        header: &ShareHeader,
        blockhash: &BlockHash,
        batch: &mut rocksdb::WriteBatch,
    ) -> Result<BlockMetadata, StoreError> {
        self.add_share_header(header, batch)?;

        let share_work = header.get_work();

        let prev_metadata = self
            .get_block_metadata(&header.prev_share_blockhash)
            .map_err(|_| {
                StoreError::NotFound(format!(
                    "Parent {} not found for block {}",
                    header.prev_share_blockhash, blockhash
                ))
            })?;
        let prev_height = prev_metadata.expected_height.ok_or_else(|| {
            StoreError::Database(format!(
                "Parent {} has no expected height for block {}",
                header.prev_share_blockhash, blockhash
            ))
        })?;
        let new_height = prev_height + 1;
        let uncles_work = self.uncle_chain_work(header, blockhash)?;
        let new_chain_work = prev_metadata.chain_work + share_work + uncles_work;

        for uncle_blockhash in &header.uncles {
            self.update_block_index(uncle_blockhash, blockhash, batch)?;
            self.add_to_uncles_index(uncle_blockhash, blockhash, batch)?;
        }

        self.set_height_to_blockhash(blockhash, new_height, batch)?;
        let metadata = BlockMetadata {
            expected_height: Some(new_height),
            chain_work: new_chain_work,
            status: Status::HeaderValid,
            chain: ChainMembership::None,
        };
        self.update_block_metadata(blockhash, &metadata, batch)?;

        Ok(metadata)
    }

    /// The uncle work `header` adds to its chain work under this store's
    /// [`ChainWorkRule`]: the own work of each uncle it lists on Bitcoin
    /// ([`Self::sum_uncles_work`]), none on Bitcoin Cash.
    pub(crate) fn uncle_chain_work(
        &self,
        header: &ShareHeader,
        blockhash: &BlockHash,
    ) -> Result<Work, StoreError> {
        match self.chain_work_rule {
            ChainWorkRule::WithUncles => self.sum_uncles_work(header, blockhash),
            ChainWorkRule::OwnWork => Ok(Work::from_be_bytes([0u8; 32])),
        }
    }

    /// Sum the own work of the uncles listed by `header`, reading their
    /// headers in one batch. Only each uncle's own work counts, not the work
    /// of its uncles, so every uncle is counted once per chain.
    ///
    /// Errors if any uncle header is not in the store. Ported from
    /// pool2win's upstream P2Poolv2 commit 604fe3ce (MIT OR Apache-2.0).
    pub(crate) fn sum_uncles_work(
        &self,
        header: &ShareHeader,
        blockhash: &BlockHash,
    ) -> Result<Work, StoreError> {
        let uncle_headers = self.get_share_headers(&header.uncles)?;
        if uncle_headers.len() != header.uncles.len() {
            return Err(StoreError::NotFound(format!(
                "Uncle header not found for block {blockhash}"
            )));
        }
        Ok(uncle_headers.iter().fold(
            Work::from_be_bytes([0u8; 32]),
            |total, (_, uncle_header)| total + uncle_header.get_work(),
        ))
    }
}

#[cfg(test)]
mod tests;
