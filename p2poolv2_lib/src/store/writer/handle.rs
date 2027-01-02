// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Store handle providing direct reads and serialized writes.
//!
//! `StoreHandle` combines an `Arc<Store>` for direct read access with a
//! write channel for serialized database writes. This allows fast reads
//! while ensuring all writes are processed sequentially.

use super::{StoreError, WriteCommand, WriteSender};
use crate::accounting::payout::simple_pplns::SimplePplnsShare;
use crate::shares::bch_headers::KnownBchHeader;
use crate::shares::share_block::{ShareBlock, ShareHeader};
use crate::store::Store;
use crate::store::found_block::{EffortSnapshot, FoundBlock, FoundBlockStatus, LatestFoundBlocks};
use crate::store::hashrate_samples::HashrateSample;
use crate::store::mined_payload::{MinedPayload, PoolIncome};
use crate::store::payout_tree::StoredPayoutTree;
use crate::store::prune_blocks::PruneStats;
use crate::store::stored_user::StoredUser;
use crate::store::transaction_store::PrevoutCheck;
use bitcoin::{BlockHash, TxMerkleNode, Txid, Work};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::oneshot;

/// Handle for interacting with the store.
///
/// Provides direct read access via `Arc<Store>` and serialized write
/// access through a channel to the `StoreWriter` task.
#[derive(Clone)]
pub struct StoreHandle {
    store: Arc<Store>,
    write_tx: WriteSender,
}

impl StoreHandle {
    /// Create a new store handle.
    pub fn new(store: Arc<Store>, write_tx: WriteSender) -> Self {
        Self { store, write_tx }
    }

    /// Get direct access to the underlying store for read operations.
    pub fn store(&self) -> &Arc<Store> {
        &self.store
    }

    // ========================================================================
    // DIRECT READS - These delegate directly to Store (may block briefly)
    // ========================================================================

    /// Retrieve all previous outputs spent by a transaction's inputs.
    pub fn get_all_prevouts(
        &self,
        transaction: &bitcoin::Transaction,
    ) -> Result<Vec<(usize, bitcoin::TxOut)>, StoreError> {
        self.store.get_all_prevouts(transaction)
    }

    /// Batch-read all outpoints from the Outputs CF and check the rules that
    /// depend only on the spending block: existence, coinbase root window, and
    /// coinbase maturity. A violation comes back as `PrevoutCheck::Rejected`;
    /// `Err` means the read itself failed.
    pub fn check_prevouts(
        &self,
        outpoints: &[bitcoin::OutPoint],
        spending_height: u32,
        min_coinbase_root_height: u32,
        coinbase_maturity: usize,
    ) -> Result<PrevoutCheck, StoreError> {
        self.store.check_prevouts(
            outpoints,
            spending_height,
            min_coinbase_root_height,
            coinbase_maturity,
        )
    }

    /// Return true when every listed block, and every uncle it references,
    /// either has its block body stored or sits below `prune_height`, where
    /// bodies are never fetched.
    pub fn all_block_and_uncle_data_available(
        &self,
        blockhashes: &[BlockHash],
        prune_height: u32,
    ) -> Result<bool, StoreError> {
        self.store
            .all_block_and_uncle_data_available(blockhashes, prune_height)
    }

    /// Retrieve a single transaction output by txid and output index.
    pub fn get_output(
        &self,
        txid: &bitcoin::Txid,
        vout: u32,
    ) -> Result<bitcoin::TxOut, StoreError> {
        self.store.get_output(txid, vout)
    }

    /// Check whether a share block exists without deserializing it.
    pub fn share_block_exists(&self, blockhash: &BlockHash) -> bool {
        self.store.share_block_exists(blockhash)
    }

    /// Return the first blockhash from the slice that has a header in the store.
    pub fn first_existing_share_header(&self, blockhashes: &[BlockHash]) -> Option<BlockHash> {
        self.store.first_existing_share_header(blockhashes)
    }

    /// Get a share from the store.
    pub fn get_share(&self, blockhash: &BlockHash) -> Option<ShareBlock> {
        self.store.get_share(blockhash)
    }

    /// Get the share at the current chain tip.
    pub fn get_share_at_tip(&self) -> Option<ShareBlock> {
        self.store.get_share_at_tip()
    }

    /// Get share headers for multiple blockhashes.
    pub fn get_share_headers(
        &self,
        blockhashes: &[BlockHash],
    ) -> Result<Vec<(BlockHash, ShareHeader)>, StoreError> {
        self.store.get_share_headers(blockhashes)
    }

    /// Get a share header from the store.
    pub fn get_share_header(
        &self,
        blockhash: &BlockHash,
    ) -> Result<Option<ShareHeader>, StoreError> {
        self.store.get_share_header(blockhash)
    }

    /// Get multiple shares from the store.
    pub fn get_shares(
        &self,
        blockhashes: &[BlockHash],
    ) -> Result<HashMap<BlockHash, ShareBlock>, StoreError> {
        self.store.get_shares(blockhashes)
    }

    /// Get shares at a specific height.
    pub fn get_shares_at_height(
        &self,
        height: u32,
    ) -> Result<HashMap<BlockHash, ShareBlock>, StoreError> {
        self.store.get_shares_at_height(height)
    }

    /// Get blockhashes for a specific height.
    pub fn get_blockhashes_for_height(&self, height: u32) -> Vec<BlockHash> {
        self.store.get_blockhashes_for_height(height)
    }

    /// Check which blockhashes are missing from the store.
    pub fn get_missing_blockhashes(&self, blockhashes: &[BlockHash]) -> Vec<BlockHash> {
        self.store.get_missing_blockhashes(blockhashes)
    }

    /// Get the genesis blockhash from the chain.
    pub fn get_genesis_blockhash(&self) -> Option<BlockHash> {
        self.store.get_genesis_blockhash()
    }

    /// Get the current chain tip from the confirmed chain.
    pub fn get_chain_tip(&self) -> Result<BlockHash, StoreError> {
        self.store.get_chain_tip()
    }

    /// Get the total work of the chain.
    pub fn get_total_work(&self) -> Result<Work, StoreError> {
        self.store.get_total_work()
    }

    /// The confirmed sharechain work since the last pool block, in units of
    /// difficulty.
    pub fn work_since_last_block(&self) -> Result<f64, StoreError> {
        self.store.work_since_last_block()
    }

    /// Get BCHN-accepted pool blocks, ordered by Bitcoin Cash height.
    pub fn get_found_blocks(&self) -> Result<Vec<FoundBlock>, StoreError> {
        self.store.get_found_blocks()
    }

    /// Get the `limit` most recent found bitcoin blocks, highest bitcoin
    /// height first, with a count of entries bounded by `scan_limit`.
    pub fn get_latest_found_blocks(
        &self,
        limit: usize,
        scan_limit: usize,
    ) -> Result<LatestFoundBlocks, StoreError> {
        self.store.get_latest_found_blocks(limit, scan_limit)
    }

    /// Get the accepted found block with `bitcoin_blockhash`, if any.
    pub fn get_accepted_found_block_by_blockhash(
        &self,
        bitcoin_blockhash: &BlockHash,
    ) -> Result<Option<FoundBlock>, StoreError> {
        self.store
            .get_accepted_found_block_by_blockhash(bitcoin_blockhash)
    }

    /// Get the input share hashes whose bitcoin blocks were accepted.
    pub fn get_accepted_found_block_share_hashes(
        &self,
        share_hashes: &[BlockHash],
    ) -> Result<Vec<BlockHash>, StoreError> {
        self.store
            .get_accepted_found_block_share_hashes(share_hashes)
    }

    /// Get the `limit` found blocks below the `skip` highest, highest
    /// bitcoin height first.
    pub fn get_found_blocks_page(
        &self,
        skip: usize,
        limit: usize,
    ) -> Result<Vec<FoundBlock>, StoreError> {
        self.store.get_found_blocks_page(skip, limit)
    }

    /// Get the found blocks whose header time is `oldest_time` or later,
    /// highest bitcoin height first, without effort snapshots.
    pub fn get_found_blocks_since(&self, oldest_time: u32) -> Result<Vec<FoundBlock>, StoreError> {
        self.store.get_found_blocks_since(oldest_time)
    }

    /// Get claimed block candidates still awaiting BCHN verification.
    pub fn get_candidate_found_blocks(&self) -> Result<Vec<FoundBlock>, StoreError> {
        self.store.get_candidate_found_blocks()
    }

    /// Get pool blocks BCHN accepted that have since left its best chain,
    /// ordered by Bitcoin Cash height.
    pub fn get_orphaned_found_blocks(&self) -> Result<Vec<FoundBlock>, StoreError> {
        self.store.get_orphaned_found_blocks()
    }

    /// Get up to `limit` accepted and orphaned pool blocks, highest Bitcoin
    /// Cash height first, each with its status.
    pub fn get_latest_accepted_and_orphaned_found_blocks(
        &self,
        limit: usize,
    ) -> Result<Vec<(FoundBlock, FoundBlockStatus)>, StoreError> {
        self.store
            .get_latest_accepted_and_orphaned_found_blocks(limit)
    }

    /// Whether a block at `bitcoin_height` is known to this store as a
    /// candidate, accepted, or orphaned pool block.
    pub fn has_found_block(
        &self,
        bitcoin_height: u64,
        bitcoin_blockhash: &BlockHash,
    ) -> Result<bool, StoreError> {
        self.store
            .has_found_block(bitcoin_height, bitcoin_blockhash)
    }

    /// The known Bitcoin Cash header with hash `block_hash`, if any.
    pub fn get_bch_header(
        &self,
        block_hash: &BlockHash,
    ) -> Result<Option<KnownBchHeader>, StoreError> {
        self.store.get_bch_header(block_hash)
    }

    /// The hash at `height` on the node's BCHN best chain, as last indexed.
    pub fn get_bch_best_hash(&self, height: u32) -> Result<Option<BlockHash>, StoreError> {
        self.store.get_bch_best_hash(height)
    }

    /// Height of the tip of the BCH best-chain index, if any.
    pub fn get_bch_best_tip(&self) -> Result<Option<u32>, StoreError> {
        self.store.get_bch_best_tip()
    }

    /// Point heights of the BCH best-chain index at new blocks and set its tip.
    pub async fn set_bch_best_chain(
        &self,
        updates: Vec<(u32, BlockHash)>,
        tip_height: u32,
    ) -> Result<(), StoreError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.write_tx
            .send(WriteCommand::SetBchBestChain {
                updates,
                tip_height,
                reply: reply_tx,
            })
            .map_err(|_| StoreError::ChannelClosed)?;
        reply_rx.await.map_err(|_| StoreError::ChannelClosed)?
    }

    /// Add Bitcoin Cash headers this node now knows.
    pub async fn add_bch_headers(&self, headers: Vec<KnownBchHeader>) -> Result<(), StoreError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.write_tx
            .send(WriteCommand::AddBchHeaders {
                headers,
                reply: reply_tx,
            })
            .map_err(|_| StoreError::ChannelClosed)?;
        reply_rx.await.map_err(|_| StoreError::ChannelClosed)?
    }

    /// Record verified BCHN acceptance through the serialized writer.
    /// Return whether the block was newly inserted; callers must verify
    /// BCHN acceptance before invoking this method.
    pub async fn record_accepted_found_block(
        &self,
        found_block: FoundBlock,
    ) -> Result<bool, StoreError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.write_tx
            .send(WriteCommand::RecordAcceptedFoundBlock {
                found_block,
                reply: reply_tx,
            })
            .map_err(|_| StoreError::ChannelClosed)?;
        reply_rx.await.map_err(|_| StoreError::ChannelClosed)?
    }

    /// Move an accepted block BCHN's best chain no longer holds to the
    /// orphaned blocks through the serialized writer. Return whether it was
    /// accepted.
    pub async fn record_orphaned_found_block(
        &self,
        found_block: FoundBlock,
    ) -> Result<bool, StoreError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.write_tx
            .send(WriteCommand::RecordOrphanedFoundBlock {
                found_block,
                reply: reply_tx,
            })
            .map_err(|_| StoreError::ChannelClosed)?;
        reply_rx.await.map_err(|_| StoreError::ChannelClosed)?
    }

    /// Move an orphaned block BCHN's best chain holds again back to the
    /// accepted blocks through the serialized writer. Return whether it was
    /// orphaned.
    pub async fn restore_orphaned_found_block(
        &self,
        found_block: FoundBlock,
    ) -> Result<bool, StoreError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.write_tx
            .send(WriteCommand::RestoreOrphanedFoundBlock {
                found_block,
                reply: reply_tx,
            })
            .map_err(|_| StoreError::ChannelClosed)?;
        reply_rx.await.map_err(|_| StoreError::ChannelClosed)?
    }

    /// Record a candidate whose height BCHN has finalized under another
    /// block through the serialized writer, so it is no longer a candidate.
    /// Return whether it was newly recorded.
    pub async fn record_lost_found_block(
        &self,
        found_block: FoundBlock,
    ) -> Result<bool, StoreError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.write_tx
            .send(WriteCommand::RecordLostFoundBlock {
                found_block,
                reply: reply_tx,
            })
            .map_err(|_| StoreError::ChannelClosed)?;
        reply_rx.await.map_err(|_| StoreError::ChannelClosed)?
    }

    /// Keep the effort snapshot for an accepted block through the
    /// serialized writer, after the acceptance itself is recorded.
    pub async fn set_accepted_found_block_effort(
        &self,
        bitcoin_blockhash: BlockHash,
        snapshot: EffortSnapshot,
    ) -> Result<(), StoreError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.write_tx
            .send(WriteCommand::SetAcceptedFoundBlockEffort {
                bitcoin_blockhash,
                snapshot,
                reply: reply_tx,
            })
            .map_err(|_| StoreError::ChannelClosed)?;
        reply_rx.await.map_err(|_| StoreError::ChannelClosed)?
    }

    /// Keep that a block on the active chain mined an out-of-band payload,
    /// through the serialized writer.
    pub async fn record_mined_payload(&self, mined: MinedPayload) -> Result<(), StoreError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.write_tx
            .send(WriteCommand::RecordMinedPayload {
                mined,
                reply: reply_tx,
            })
            .map_err(|_| StoreError::ChannelClosed)?;
        reply_rx.await.map_err(|_| StoreError::ChannelClosed)?
    }

    /// Get what the pool earned with out-of-band payloads, with the `latest`
    /// newest of them.
    pub fn get_pool_income(&self, latest: usize) -> Result<PoolIncome, StoreError> {
        self.store.get_pool_income(latest)
    }

    /// Get every kept Bitcoin Cash payout tree, ordered by coinbase txid.
    pub fn get_payout_trees(&self) -> Result<Vec<StoredPayoutTree>, StoreError> {
        self.store.get_payout_trees()
    }

    /// Get the payout tree of a coinbase, if kept.
    pub fn get_payout_tree(
        &self,
        coinbase_txid: &Txid,
    ) -> Result<Option<StoredPayoutTree>, StoreError> {
        self.store.get_payout_tree(coinbase_txid)
    }

    /// Keep a found block's payout tree through the writer thread.
    pub async fn put_payout_tree(&self, tree: StoredPayoutTree) -> Result<(), StoreError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.write_tx
            .send(WriteCommand::PutPayoutTree {
                tree: Box::new(tree),
                reply: reply_tx,
            })
            .map_err(|_| StoreError::ChannelClosed)?;
        reply_rx.await.map_err(|_| StoreError::ChannelClosed)?
    }

    /// Count a new tip at which BCHN does not know a kept payout tree's
    /// block, removing it at the unknown-tip limit. Return whether removed.
    pub async fn record_unknown_payout_tree_tip(
        &self,
        coinbase_txid: Txid,
        bitcoin_tip: BlockHash,
    ) -> Result<bool, StoreError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.write_tx
            .send(WriteCommand::RecordUnknownPayoutTreeTip {
                coinbase_txid,
                bitcoin_tip,
                reply: reply_tx,
            })
            .map_err(|_| StoreError::ChannelClosed)?;
        reply_rx.await.map_err(|_| StoreError::ChannelClosed)?
    }

    /// Mark a kept payout tree executed through the writer thread.
    pub async fn mark_payout_tree_executed(&self, coinbase_txid: Txid) -> Result<(), StoreError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.write_tx
            .send(WriteCommand::MarkPayoutTreeExecuted {
                coinbase_txid,
                reply: reply_tx,
            })
            .map_err(|_| StoreError::ChannelClosed)?;
        reply_rx.await.map_err(|_| StoreError::ChannelClosed)?
    }

    /// Get the confirmed blockhash at a specific height.
    pub fn get_confirmed_at_height(&self, height: u32) -> Result<BlockHash, StoreError> {
        self.store.get_confirmed_at_height(height)
    }

    /// Get all PPLNS shares.
    pub fn get_pplns_shares(&self) -> Vec<SimplePplnsShare> {
        self.store.get_pplns_shares()
    }

    /// Get PPLNS shares with filtering.
    pub fn get_pplns_shares_filtered(
        &self,
        limit: Option<usize>,
        start_time: Option<u64>,
        end_time: Option<u64>,
    ) -> Vec<SimplePplnsShare> {
        self.store
            .get_pplns_shares_filtered(limit, start_time, end_time)
    }

    /// Get user by user ID.
    pub fn get_user_by_id(&self, user_id: u64) -> Result<Option<StoredUser>, StoreError> {
        self.store.get_user_by_id(user_id)
    }

    /// Get user by btcaddress.
    pub fn get_user_by_btcaddress(
        &self,
        btcaddress: &str,
    ) -> Result<Option<StoredUser>, StoreError> {
        self.store.get_user_by_btcaddress(btcaddress)
    }

    /// Get bitcoin addresses for multiple user IDs.
    pub fn get_btcaddresses_for_user_ids(
        &self,
        user_ids: &[u64],
    ) -> Result<Vec<(u64, String)>, StoreError> {
        self.store.get_btcaddresses_for_user_ids(user_ids)
    }

    /// Get children blockhashes for a given blockhash.
    pub fn get_children_blockhashes(
        &self,
        blockhash: &BlockHash,
    ) -> Result<Option<Vec<BlockHash>>, StoreError> {
        self.store.get_children_blockhashes(blockhash)
    }

    // ========================================================================
    // SERIALIZED WRITES - These go through the channel to StoreWriter
    //
    // The reason to use serialized writes through a worker is to
    // avoid rocksdb write stalls to block all tokio threads. This
    // pattern comes highly recommended in the tokio/rocksdb
    // users community.
    // ========================================================================

    /// Add a share to the store.
    pub async fn add_share_block(&self, share: ShareBlock) -> Result<(), StoreError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.write_tx
            .send(WriteCommand::AddShareBlock {
                share,
                reply: reply_tx,
            })
            .map_err(|_| StoreError::ChannelClosed)?;
        reply_rx.await.map_err(|_| StoreError::ChannelClosed)?
    }

    /// Atomically persist a share block and organise its header into
    /// the candidate chain in a single RocksDB write batch.
    pub async fn add_share_block_and_organise_header(
        &self,
        share: ShareBlock,
    ) -> Result<Option<u32>, StoreError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.write_tx
            .send(WriteCommand::AddShareBlockAndOrganiseHeader {
                share,
                reply: reply_tx,
            })
            .map_err(|_| StoreError::ChannelClosed)?;
        reply_rx.await.map_err(|_| StoreError::ChannelClosed)?
    }

    /// Setup genesis block.
    pub async fn setup_genesis(&self, genesis: ShareBlock) -> Result<(), StoreError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.write_tx
            .send(WriteCommand::SetupGenesis {
                genesis,
                reply: reply_tx,
            })
            .map_err(|_| StoreError::ChannelClosed)?;
        reply_rx.await.map_err(|_| StoreError::ChannelClosed)?
    }

    /// Initialise chain state from store.
    pub async fn init_chain_state_from_store(
        &self,
        genesis_hash: BlockHash,
    ) -> Result<(), StoreError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.write_tx
            .send(WriteCommand::InitChainStateFromStore {
                genesis_hash,
                reply: reply_tx,
            })
            .map_err(|_| StoreError::ChannelClosed)?;
        reply_rx.await.map_err(|_| StoreError::ChannelClosed)?
    }

    /// Add a user to the store. Returns the user ID.
    pub async fn add_user(&self, btcaddress: String) -> Result<u64, StoreError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.write_tx
            .send(WriteCommand::AddUser {
                btcaddress,
                reply: reply_tx,
            })
            .map_err(|_| StoreError::ChannelClosed)?;
        reply_rx.await.map_err(|_| StoreError::ChannelClosed)?
    }

    /// Organise a header into the candidate chain.
    /// Returns the new candidate height if changed.
    pub async fn organise_header(&self, header: ShareHeader) -> Result<Option<u32>, StoreError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.write_tx
            .send(WriteCommand::OrganiseHeader {
                header,
                reply: reply_tx,
            })
            .map_err(|_| StoreError::ChannelClosed)?;
        reply_rx.await.map_err(|_| StoreError::ChannelClosed)?
    }

    /// Promote candidates to confirmed.
    /// Returns the confirmed chain height after organising, if changed.
    /// Prefers the candidate chain order. Falls back to any child of
    /// the confirmed tip with full block and uncle data when no
    /// candidate blocks can be promoted.
    pub async fn organise_block(&self) -> Result<Option<u32>, StoreError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.write_tx
            .send(WriteCommand::OrganiseBlock { reply: reply_tx })
            .map_err(|_| StoreError::ChannelClosed)?;
        reply_rx.await.map_err(|_| StoreError::ChannelClosed)?
    }

    /// Mark a block Invalid so it is never promoted to confirmed.
    pub async fn mark_invalid(&self, blockhash: BlockHash) -> Result<(), StoreError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.write_tx
            .send(WriteCommand::MarkInvalid {
                blockhash,
                reply: reply_tx,
            })
            .map_err(|_| StoreError::ChannelClosed)?;
        reply_rx.await.map_err(|_| StoreError::ChannelClosed)?
    }

    /// Store the coinbase merkle branches of a batch of synced headers.
    pub async fn add_header_template_merkle_branches(
        &self,
        entries: Vec<(BlockHash, Vec<TxMerkleNode>)>,
    ) -> Result<(), StoreError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.write_tx
            .send(WriteCommand::AddHeaderTemplateMerkleBranches {
                entries,
                reply: reply_tx,
            })
            .map_err(|_| StoreError::ChannelClosed)?;
        reply_rx.await.map_err(|_| StoreError::ChannelClosed)?
    }

    /// Mark a block BlockValid after it passes chain-context validation.
    pub async fn mark_block_valid(&self, blockhash: BlockHash) -> Result<(), StoreError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.write_tx
            .send(WriteCommand::MarkBlockValid {
                blockhash,
                reply: reply_tx,
            })
            .map_err(|_| StoreError::ChannelClosed)?;
        reply_rx.await.map_err(|_| StoreError::ChannelClosed)?
    }

    /// Delete the block bodies at heights `[from, to)` in one batch.
    pub async fn prune_block_bodies_chunk(
        &self,
        from: u32,
        to: u32,
    ) -> Result<PruneStats, StoreError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.write_tx
            .send(WriteCommand::PruneBlockBodiesChunk {
                from,
                to,
                reply: reply_tx,
            })
            .map_err(|_| StoreError::ChannelClosed)?;
        reply_rx.await.map_err(|_| StoreError::ChannelClosed)?
    }

    /// Delete the whole weak shares at heights `[from, to)` in one batch,
    /// keeping their leaf root and summary. Returns how many blocks lost them.
    pub async fn prune_weak_shares_chunk(&self, from: u32, to: u32) -> Result<usize, StoreError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.write_tx
            .send(WriteCommand::PruneWeakSharesChunk {
                from,
                to,
                reply: reply_tx,
            })
            .map_err(|_| StoreError::ChannelClosed)?;
        reply_rx.await.map_err(|_| StoreError::ChannelClosed)?
    }

    /// Add a PPLNS share for accounting.
    pub async fn add_pplns_share(&self, pplns_share: SimplePplnsShare) -> Result<(), StoreError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.write_tx
            .send(WriteCommand::AddPplnsShare {
                pplns_share,
                reply: reply_tx,
            })
            .map_err(|_| StoreError::ChannelClosed)?;
        reply_rx.await.map_err(|_| StoreError::ChannelClosed)?
    }

    // ========================================================================
    // FIRE-AND-FORGET WRITES - The sampler never waits; a full channel or a
    // closed writer drops the sample (warned by the caller) instead of
    // blocking the async worker it runs on.
    // ========================================================================

    /// Queue one hashrate sample for persistence, without waiting.
    pub fn add_hashrate_sample(&self, sample: HashrateSample) {
        if self
            .write_tx
            .send(WriteCommand::AddHashrateSample { sample })
            .is_err()
        {
            tracing::warn!("Store writer is gone; hashrate sample dropped");
        }
    }

    /// Queue deletion of hashrate samples before `before_secs`, without waiting.
    pub fn evict_hashrate_samples_before(&self, before_secs: u64) {
        if self
            .write_tx
            .send(WriteCommand::EvictHashrateSamplesBefore { before_secs })
            .is_err()
        {
            tracing::warn!("Store writer is gone; hashrate sample eviction dropped");
        }
    }

    // ========================================================================
    // SYNC CHAIN STATE UPDATES - Direct in-memory operations (no serialization needed)
    // ========================================================================

    /// Set the genesis block hash (sync, in-memory RwLock update).
    pub fn set_genesis_blockhash(&self, hash: BlockHash) {
        self.store.set_genesis_blockhash(hash);
    }
}

// Mock for StoreHandle using mockall
// This allows tests to create specific scenarios without real storage
#[cfg(test)]
mockall::mock! {
    pub StoreHandle {
        // Constructor
        pub fn new(store: Arc<Store>, write_tx: WriteSender) -> Self;

        // Direct reads
        pub fn share_block_exists(&self, blockhash: &BlockHash) -> bool;
        pub fn get_share(&self, blockhash: &BlockHash) -> Option<ShareBlock>;
        pub fn get_share_at_tip(&self) -> Option<ShareBlock>;
        pub fn get_share_headers(&self, blockhashes: &[BlockHash]) -> Result<Vec<(BlockHash, ShareHeader)>, StoreError>;
        pub fn get_share_header(&self, blockhash: &BlockHash) -> Result<Option<ShareHeader>, StoreError>;
        pub fn get_shares(&self, blockhashes: &[BlockHash]) -> Result<HashMap<BlockHash, ShareBlock>, StoreError>;
        pub fn get_shares_at_height(&self, height: u32) -> Result<HashMap<BlockHash, ShareBlock>, StoreError>;
        pub fn get_blockhashes_for_height(&self, height: u32) -> Vec<BlockHash>;
        pub fn get_missing_blockhashes(&self, blockhashes: &[BlockHash]) -> Vec<BlockHash>;
        pub fn get_genesis_blockhash(&self) -> Option<BlockHash>;
        pub fn get_chain_tip(&self) -> Result<BlockHash, StoreError>;
        pub fn get_total_work(&self) -> Result<Work, StoreError>;
        pub fn work_since_last_block(&self) -> Result<f64, StoreError>;
        pub fn get_found_blocks(&self) -> Result<Vec<FoundBlock>, StoreError>;
        pub fn get_latest_found_blocks(&self, limit: usize, scan_limit: usize) -> Result<LatestFoundBlocks, StoreError>;
        pub fn get_accepted_found_block_by_blockhash(&self, bitcoin_blockhash: &BlockHash) -> Result<Option<FoundBlock>, StoreError>;
        pub fn get_accepted_found_block_share_hashes(&self, share_hashes: &[BlockHash]) -> Result<Vec<BlockHash>, StoreError>;
        pub fn get_candidate_found_blocks(&self) -> Result<Vec<FoundBlock>, StoreError>;
        pub fn get_orphaned_found_blocks(&self) -> Result<Vec<FoundBlock>, StoreError>;
        pub fn get_latest_accepted_and_orphaned_found_blocks(&self, limit: usize) -> Result<Vec<(FoundBlock, FoundBlockStatus)>, StoreError>;
        pub fn has_found_block(&self, bitcoin_height: u64, bitcoin_blockhash: &BlockHash) -> Result<bool, StoreError>;
        pub fn get_bch_header(&self, block_hash: &BlockHash) -> Result<Option<KnownBchHeader>, StoreError>;
        pub async fn add_bch_headers(&self, headers: Vec<KnownBchHeader>) -> Result<(), StoreError>;
        pub fn get_bch_best_hash(&self, height: u32) -> Result<Option<BlockHash>, StoreError>;
        pub fn get_bch_best_tip(&self) -> Result<Option<u32>, StoreError>;
        pub async fn set_bch_best_chain(&self, updates: Vec<(u32, BlockHash)>, tip_height: u32) -> Result<(), StoreError>;
        pub fn get_payout_trees(&self) -> Result<Vec<StoredPayoutTree>, StoreError>;
        pub fn get_payout_tree(&self, coinbase_txid: &Txid) -> Result<Option<StoredPayoutTree>, StoreError>;
        pub fn get_confirmed_at_height(&self, height: u32) -> Result<BlockHash, StoreError>;
        pub fn get_pplns_shares(&self) -> Vec<SimplePplnsShare>;
        pub fn get_pplns_shares_filtered(&self, limit: Option<usize>, start_time: Option<u64>, end_time: Option<u64>) -> Vec<SimplePplnsShare>;
        pub fn get_user_by_id(&self, user_id: u64) -> Result<Option<StoredUser>, StoreError>;
        pub fn get_user_by_btcaddress(&self, btcaddress: &str) -> Result<Option<StoredUser>, StoreError>;
        pub fn get_btcaddresses_for_user_ids(&self, user_ids: &[u64]) -> Result<Vec<(u64, String)>, StoreError>;
        pub fn get_children_blockhashes(&self, blockhash: &BlockHash) -> Result<Option<Vec<BlockHash>>, StoreError>;

        // Serialized writes (async)
        pub async fn record_accepted_found_block(&self, found_block: FoundBlock) -> Result<bool, StoreError>;
        pub async fn record_orphaned_found_block(&self, found_block: FoundBlock) -> Result<bool, StoreError>;
        pub async fn restore_orphaned_found_block(&self, found_block: FoundBlock) -> Result<bool, StoreError>;
        pub async fn record_lost_found_block(&self, found_block: FoundBlock) -> Result<bool, StoreError>;
        pub async fn set_accepted_found_block_effort(&self, bitcoin_blockhash: BlockHash, snapshot: EffortSnapshot) -> Result<(), StoreError>;
        pub async fn record_mined_payload(&self, mined: MinedPayload) -> Result<(), StoreError>;
        pub fn get_pool_income(&self, latest: usize) -> Result<PoolIncome, StoreError>;
        pub async fn organise_header(&self, header: ShareHeader) -> Result<Option<u32>, StoreError>;
        pub async fn organise_block(&self) -> Result<Option<u32>, StoreError>;
        pub async fn mark_invalid(&self, blockhash: BlockHash) -> Result<(), StoreError>;
        pub async fn mark_block_valid(&self, blockhash: BlockHash) -> Result<(), StoreError>;
        pub async fn add_header_template_merkle_branches(&self, entries: Vec<(BlockHash, Vec<TxMerkleNode>)>) -> Result<(), StoreError>;
        pub async fn add_share_block(&self, share: ShareBlock) -> Result<(), StoreError>;
        pub async fn add_share_block_and_organise_header(&self, share: ShareBlock) -> Result<Option<u32>, StoreError>;
        pub async fn setup_genesis(&self, genesis: ShareBlock) -> Result<(), StoreError>;
        pub async fn init_chain_state_from_store(&self, genesis_hash: BlockHash) -> Result<(), StoreError>;
        pub async fn add_user(&self, btcaddress: String) -> Result<u64, StoreError>;
        pub async fn add_pplns_share(&self, pplns_share: SimplePplnsShare) -> Result<(), StoreError>;
        pub async fn put_payout_tree(&self, tree: StoredPayoutTree) -> Result<(), StoreError>;
        pub async fn mark_payout_tree_executed(&self, coinbase_txid: Txid) -> Result<(), StoreError>;
        pub async fn record_unknown_payout_tree_tip(&self, coinbase_txid: Txid, bitcoin_tip: BlockHash) -> Result<bool, StoreError>;
        pub async fn prune_block_bodies_chunk(&self, from: u32, to: u32) -> Result<PruneStats, StoreError>;
        pub async fn prune_weak_shares_chunk(&self, from: u32, to: u32) -> Result<usize, StoreError>;

        // Sync chain state updates
        pub fn set_genesis_blockhash(&self, hash: BlockHash);
    }

    impl Clone for StoreHandle {
        fn clone(&self) -> Self;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::writer::write_channel;
    use tempfile::tempdir;

    #[tokio::test]
    async fn test_store_handle_creation() {
        let temp_dir = tempdir().unwrap();
        let store =
            Arc::new(Store::new(temp_dir.path().to_str().unwrap().to_string(), false).unwrap());
        let (write_tx, _write_rx) = write_channel();

        let handle = StoreHandle::new(store.clone(), write_tx);

        // Verify we can access the store
        assert!(handle.get_genesis_blockhash().is_none());
    }

    #[tokio::test]
    async fn test_store_handle_direct_reads() {
        let temp_dir = tempdir().unwrap();
        let store =
            Arc::new(Store::new(temp_dir.path().to_str().unwrap().to_string(), false).unwrap());
        let (write_tx, _write_rx) = write_channel();

        let handle = StoreHandle::new(store, write_tx);

        // Test various read methods
        assert!(handle.get_genesis_blockhash().is_none());
        assert!(handle.get_pplns_shares().is_empty());
    }

    #[tokio::test]
    async fn test_store_handle_clone() {
        let temp_dir = tempdir().unwrap();
        let store =
            Arc::new(Store::new(temp_dir.path().to_str().unwrap().to_string(), false).unwrap());
        let (write_tx, _write_rx) = write_channel();

        let handle1 = StoreHandle::new(store, write_tx);
        let handle2 = handle1.clone();

        // Both handles should read the same data
        assert_eq!(
            handle1.get_genesis_blockhash(),
            handle2.get_genesis_blockhash()
        );
    }
}
