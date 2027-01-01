// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Chain store handle providing chain-level operations with serialized writes.
//!
//! `ChainStoreHandle` wraps `StoreHandle` and adds chain-level logic like
//! height calculation, chain work tracking, and reorg handling. Read operations
//! are synchronous and direct, while writes are serialized through the store writer.

use crate::accounting::payout::sharechain_pplns::pplns_window::PRUNE_INTERVAL;
use crate::accounting::payout::simple_pplns::SimplePplnsShare;
use crate::config::{BitcoinCashNetwork, PoolMode};
use crate::pool_difficulty::AsertParent;
use crate::shares::bch_carried_headers;
use crate::shares::bch_headers::{BchHeaderRules, KnownBchHeader};
use crate::shares::share_block::{
    ShareBlock, ShareHeader, ShareTransaction, coinbase_tag_of, is_terminal_blockhash,
};
use crate::shares::share_version::{
    SHARE_VERSION_VOTE_DEPTH, SHARE_VERSION_VOTE_SPAN, VersionTally,
};
use crate::shares::validation::tally_share_version_votes_between;
use crate::shares::weak::{WeakShare, WeakSummary};
use crate::store::HeaderSyncRefusal;
use crate::store::block_tx_metadata::{BlockMetadata, Status};
use crate::store::dag_store::{BlockValidSearch, MAX_UNCLES_DEPTH, ShareDag, UncleInfo};
use crate::store::found_block::{
    EffortInputs, EffortSnapshot, FoundBlock, FoundBlockStatus, LatestFoundBlocks,
};
use crate::store::mined_payload::{MinedPayload, PoolIncome};
use crate::store::payout_tree::StoredPayoutTree;
use crate::store::prune_blocks::{PruneStats, get_range_to_prune};
use crate::store::script_history::{ScriptHash, ScriptHistoryPage};
use crate::store::transaction_store::{OutputOrigin, PrevoutCheck};
use crate::store::writer::{StoreError, StoreHandle};
use bitcoin::{BlockHash, TxMerkleNode, Txid, Work};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::{debug, info, warn};

/// A confirmed header with its height, blockhash, and share header.
#[derive(Clone, Debug)]
pub struct ConfirmedHeaderResult {
    pub height: u32,
    pub blockhash: BlockHash,
    pub header: ShareHeader,
}

/// Common ancestor depth we look at when finding common ancestors
/// For now it is the same as PPLNS window
pub(crate) const COMMON_ANCESTOR_DEPTH: usize = 2160; // 6 shares per minute * 60 * 6 hours.

/// Maximum age in seconds for the confirmed chain tip to be considered
/// current. Used to suppress block fetching during initial header sync.
pub(crate) const MAX_TIP_AGE_SECS: u64 = 300;

/// Counts of the share version vote a handle keeps
/// ([`ChainStoreHandle::tally_share_version_votes`]): one for each parent the
/// weak shares of a share may have (`WEAK_DEPTH`, 48), and room for the
/// parents of other shares arriving meanwhile.
const VERSION_TALLIES_KEPT: usize = 128;

/// True when a tip stamped `tip_time` is recent enough relative to `now_secs`.
///
/// Split out of `is_current` so the boundary is decidable without reading a
/// clock: `is_current` fetches the tip and the time, this decides.
pub(crate) fn is_tip_current(tip_time: u32, now_secs: u64) -> bool {
    now_secs.saturating_sub(tip_time as u64) <= MAX_TIP_AGE_SECS
}

/// The block to mine the next share on, from `ChainStoreHandle::get_mining_base`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MiningBase {
    /// The mining base.
    pub blockhash: BlockHash,
    /// Stored blocks above the confirmed tip searched without finding a
    /// validated one. Non-zero only when the base fell back to the confirmed
    /// tip while blocks above it are stored but not validated yet: validation
    /// running behind block download. Header-only blocks are not counted.
    pub unvalidated_above: usize,
}

/// Handle for chain-level store operations.
///
/// Wraps `StoreHandle` to provide chain-level logic like height
/// calculation, chain work tracking, and reorg handling
///
/// Read operations are synchronous (may briefly block tokio threads),
/// while writes are serialized through the store writer.
#[derive(Clone)]
pub struct ChainStoreHandle {
    store_handle: StoreHandle,
    network: bitcoin::Network,
    /// The Bitcoin Cash network, which `network` cannot name: chipnet and
    /// scalenet are both `Testnet`. `None` on Bitcoin.
    bitcoin_cash_network: Option<BitcoinCashNetwork>,
    /// The newest counts of the share version vote, each with the share it
    /// was counted below, oldest first, for every clone of this handle. That
    /// share's ancestors fix its count, so none goes stale.
    ///
    /// The lock is held while votes are counted, so callers asking about one
    /// share together wait for one count. Counting only reads the store and
    /// takes no other lock.
    version_tallies: Arc<Mutex<VecDeque<(BlockHash, VersionTally)>>>,
}

impl ChainStoreHandle {
    /// Create a new chain store handle.
    pub fn new(store_handle: StoreHandle, network: bitcoin::Network) -> Self {
        Self {
            store_handle,
            network,
            bitcoin_cash_network: None,
            version_tallies: Arc::new(Mutex::new(VecDeque::with_capacity(VERSION_TALLIES_KEPT))),
        }
    }

    /// Name the Bitcoin Cash network this share chain belongs to; `None`
    /// on Bitcoin.
    pub fn with_bitcoin_cash_network(
        mut self,
        bitcoin_cash_network: Option<BitcoinCashNetwork>,
    ) -> Self {
        self.bitcoin_cash_network = bitcoin_cash_network;
        self
    }

    /// Initialise the chain from an existing store or set up genesis.
    ///
    /// If genesis is already in store, initialises chain state from existing data.
    /// If the store is empty, adds genesis block to create a new chain.
    ///
    /// Returns `StoreError::GenesisMismatch` when the store holds a share
    /// chain that started from a different genesis. The store must be
    /// deleted before the node can join the new chain: continuing would
    /// leave both chains in one database, and the old chain usually carries
    /// more work, so this node would serve it to peers on the new chain.
    pub async fn init_or_setup_genesis(&self, genesis_block: ShareBlock) -> Result<(), StoreError> {
        let genesis_block_hash = genesis_block.header.block_hash();

        // Read header as it is never pruned out
        if self
            .store_handle
            .get_share_header(&genesis_block_hash)?
            .is_some()
        {
            return self
                .store_handle
                .init_chain_state_from_store(genesis_block_hash)
                .await;
        }

        //* Our genesis is absent, so the store is either empty or built on
        //* another share chain. `setup_genesis` confirms genesis at height
        //* 0, so the confirmed block there is the store's own genesis and
        //* tells the two cases apart.
        match self.get_confirmed_at_height(0) {
            Ok(stored_genesis) => Err(StoreError::GenesisMismatch(format!(
                "store was built on share chain genesis {stored_genesis}, but this node \
                 is built for genesis {genesis_block_hash}. Delete the store directory \
                 to join this chain."
            ))),
            Err(StoreError::NotFound(_)) => self.add_share_block(genesis_block).await,
            Err(error) => Err(error),
        }
    }

    /// Initialise the chain for the node's pool mode.
    ///
    /// P2Poolv2 mode uses `init_or_setup_genesis`, failing with
    /// `StoreError::GenesisMismatch` on a store built on another share
    /// chain. Hydrapool mode keeps no share chain beyond genesis, so a
    /// genesis change between releases must not stop the pool from
    /// upgrading: it uses `init_or_replace_genesis` instead.
    pub async fn init_for_mode(
        &self,
        genesis_block: ShareBlock,
        mode: PoolMode,
    ) -> Result<(), StoreError> {
        match mode {
            PoolMode::Hydrapool => self.init_or_replace_genesis(genesis_block).await,
            PoolMode::P2poolv2 => self.init_or_setup_genesis(genesis_block).await,
        }
    }

    /// Initialise the chain like `init_or_setup_genesis`, but replace the
    /// genesis of a store built on another share chain instead of failing.
    ///
    /// The replacement genesis is confirmed at height 0; the old genesis
    /// stays in the store unreferenced by the confirmed chain.
    ///
    /// Replacement happens only when that old genesis is the whole
    /// confirmed chain. A confirmed share above height 0 means the store
    /// was used as a real share chain, so the original
    /// `StoreError::GenesisMismatch` is returned and nothing is written.
    /// The tip is read first: `setup_genesis` sets the in-memory genesis
    /// before its writes, and a failure after that would leave the node
    /// half-switched.
    async fn init_or_replace_genesis(&self, genesis_block: ShareBlock) -> Result<(), StoreError> {
        match self.init_or_setup_genesis(genesis_block.clone()).await {
            Err(StoreError::GenesisMismatch(reason)) => match self.get_tip_height()? {
                Some(0) => {
                    warn!(
                        "Using share chain genesis {}: {reason}",
                        genesis_block.block_hash()
                    );
                    self.store_handle.setup_genesis(genesis_block).await
                }
                _ => Err(StoreError::GenesisMismatch(reason)),
            },
            result => result,
        }
    }

    /// Get direct access to the underlying store handle.
    pub fn store_handle(&self) -> &StoreHandle {
        &self.store_handle
    }

    /// Get the network type.
    pub fn network(&self) -> bitcoin::Network {
        self.network
    }

    /// The Bitcoin Cash network, or `None` on Bitcoin.
    pub fn bitcoin_cash_network(&self) -> Option<BitcoinCashNetwork> {
        self.bitcoin_cash_network
    }

    // ========================================================================
    // DIRECT READS - These delegate to StoreHandle (may block briefly)
    // ========================================================================

    /// Retrieve all previous outputs spent by a transaction's inputs.
    pub fn get_all_prevouts(
        &self,
        transaction: &bitcoin::Transaction,
    ) -> Result<Vec<(usize, bitcoin::TxOut)>, StoreError> {
        self.store_handle.get_all_prevouts(transaction)
    }

    /// Batch-read all outpoints from the Outputs CF and check every rule that
    /// depends only on the spending block: the output exists, its coinbase root
    /// is within the payout window, and a coinbase output is mature relative to
    /// `spending_height`. A violation comes back as `PrevoutCheck::Rejected` so
    /// the caller can treat it as a consensus violation; `Err` means the read
    /// itself failed.
    pub fn check_prevouts(
        &self,
        outpoints: &[bitcoin::OutPoint],
        spending_height: u32,
        min_coinbase_root_height: u32,
        coinbase_maturity: usize,
    ) -> Result<PrevoutCheck, StoreError> {
        self.store_handle.check_prevouts(
            outpoints,
            spending_height,
            min_coinbase_root_height,
            coinbase_maturity,
        )
    }

    /// Return true when every listed block, and every uncle it references,
    /// either has its block body stored or sits below `prune_height`, where
    /// bodies are never fetched. Errors when a block has no metadata or no
    /// expected height.
    pub fn all_block_and_uncle_data_available(
        &self,
        blockhashes: &[BlockHash],
        prune_height: u32,
    ) -> Result<bool, StoreError> {
        self.store_handle
            .all_block_and_uncle_data_available(blockhashes, prune_height)
    }

    /// Retrieve a single transaction output by txid and output index.
    pub fn get_output(
        &self,
        txid: &bitcoin::Txid,
        vout: u32,
    ) -> Result<bitcoin::TxOut, StoreError> {
        self.store_handle.get_output(txid, vout)
    }

    /// Get one transaction output and its coinbase origin. See
    /// `Store::get_output_with_origin`.
    pub fn get_output_with_origin(
        &self,
        outpoint: &bitcoin::OutPoint,
    ) -> Result<(bitcoin::TxOut, OutputOrigin), StoreError> {
        self.store_handle.store().get_output_with_origin(outpoint)
    }

    /// Whether any outpoint is spent by a transaction on the confirmed chain.
    pub fn is_any_prevout_spent(
        &self,
        outpoints: &[bitcoin::OutPoint],
    ) -> Result<bool, StoreError> {
        self.store_handle.store().is_any_prevout_spent(outpoints)
    }

    /// Whether every txid is in at least one block on the confirmed chain.
    pub fn are_all_txids_confirmed(&self, txids: &[bitcoin::Txid]) -> Result<bool, StoreError> {
        self.store_handle.store().are_all_txids_confirmed(txids)
    }

    /// Get a transaction and each output's coinbase origin, in output
    /// order. See `Store::get_tx_with_output_origins`.
    pub fn get_tx_with_output_origins(
        &self,
        txid: &bitcoin::Txid,
    ) -> Result<(bitcoin::Transaction, Vec<OutputOrigin>), StoreError> {
        self.store_handle.store().get_tx_with_output_origins(txid)
    }

    /// The confirmed block containing `txid`, with its height, or `None`
    /// when no confirmed block contains it. See
    /// `Store::get_confirmed_block_for_txid`.
    pub fn get_confirmed_block_for_txid(
        &self,
        txid: &bitcoin::Txid,
    ) -> Result<Option<(BlockHash, u32)>, StoreError> {
        self.store_handle.store().get_confirmed_block_for_txid(txid)
    }

    /// One page of the confirmed history of `scripthash`, from
    /// `start_height` but never below the history window, ending at the
    /// first height boundary after `max_rows` entries. See
    /// `Store::get_script_history`.
    pub fn get_script_history(
        &self,
        scripthash: &ScriptHash,
        start_height: u32,
        max_rows: usize,
    ) -> Result<ScriptHistoryPage, StoreError> {
        self.store_handle
            .store()
            .get_script_history(scripthash, start_height, max_rows)
    }

    /// Check whether a share block exists without deserializing it.
    pub fn share_block_exists(&self, blockhash: &BlockHash) -> bool {
        self.store_handle.share_block_exists(blockhash)
    }

    /// Return the first blockhash from the slice that has a header in the store.
    ///
    /// Uses a bulk query for efficiency. Returns None if no header exists
    /// for any of the hashes.
    pub fn first_existing_share_header(&self, blockhashes: &[BlockHash]) -> Option<BlockHash> {
        self.store_handle.first_existing_share_header(blockhashes)
    }

    /// Get a share from the chain.
    pub fn get_share(&self, share_hash: &BlockHash) -> Option<ShareBlock> {
        self.store_handle.get_share(share_hash)
    }

    /// The coinbase tag of a stored share's bitcoin coinbase, read from the
    /// coinbase alone: unlike [`Self::get_share`] it does not load the
    /// share transactions, merkle branches or weak shares. `Ok(None)` when
    /// no coinbase is stored (a header synced without its body, or a pruned
    /// body) or the coinbase carries no tag.
    pub fn get_share_coinbase_tag(
        &self,
        share_hash: &BlockHash,
    ) -> Result<Option<String>, StoreError> {
        let coinbase = self.store_handle.store().get_bitcoin_coinbase(share_hash)?;
        Ok(coinbase.as_ref().and_then(coinbase_tag_of))
    }

    /// The share transactions of a stored share block, coinbase first.
    ///
    /// `NotFound` when the share's body is not stored: its header was synced
    /// without it, or the body was pruned. Every stored body has at least its
    /// coinbase, so an empty list never means a missing body.
    pub fn get_share_transactions(
        &self,
        share_hash: &BlockHash,
    ) -> Result<Vec<ShareTransaction>, StoreError> {
        let transactions = self
            .store_handle
            .store()
            .get_txs_by_blockhash_index(share_hash)?;
        if transactions.is_empty() {
            return Err(StoreError::NotFound(format!(
                "No stored body for share {share_hash}"
            )));
        }
        Ok(transactions)
    }

    /// The weak share summaries (`shares::weak::WeakSummary`) of the given
    /// shares, keyed by share. A share carrying no weak shares, or held
    /// without its body, has none.
    pub fn get_weak_summaries(
        &self,
        share_hashes: &[BlockHash],
    ) -> Result<HashMap<BlockHash, WeakSummary>, StoreError> {
        self.store_handle.store().get_weak_summaries(share_hashes)
    }

    /// Get shares at a specific height.
    pub fn get_shares_at_height(
        &self,
        height: u32,
    ) -> Result<HashMap<BlockHash, ShareBlock>, StoreError> {
        self.store_handle.get_shares_at_height(height)
    }

    /// Get share headers for multiple blockhashes.
    ///
    /// Returns (BlockHash, ShareHeader) pairs in the same order as input,
    /// skipping any hashes not found.
    pub fn get_share_headers(
        &self,
        share_hashes: &[BlockHash],
    ) -> Result<Vec<(BlockHash, ShareHeader)>, StoreError> {
        self.store_handle.get_share_headers(share_hashes)
    }

    /// Get a single share header by blockhash.
    ///
    /// Delegates to get_share_headers and returns the matching header,
    /// or a NotFound error if no header exists for the given hash.
    pub fn get_share_header(&self, share_hash: &BlockHash) -> Result<ShareHeader, StoreError> {
        let headers = self.get_share_headers(&[*share_hash])?;
        headers
            .into_iter()
            .next()
            .map(|(_, header)| header)
            .ok_or(StoreError::NotFound(share_hash.to_string()))
    }

    /// Get headers for a locator.
    pub fn get_headers_for_locator(
        &self,
        block_hashes: &[BlockHash],
        stop_block_hash: &BlockHash,
        limit: usize,
    ) -> Result<Vec<ShareHeader>, StoreError> {
        self.store_handle
            .store()
            .get_headers_for_locator(block_hashes, stop_block_hash, limit)
    }

    /// Get every servable header after `resume_after`, or after the locator
    /// when `resume_after` is absent or not servable, for a protocol 1.1.0
    /// header request.
    pub fn get_headers_after(
        &self,
        locator: &[BlockHash],
        resume_after: Option<BlockHash>,
        stop_block_hash: &BlockHash,
        limit: usize,
    ) -> Result<Vec<ShareHeader>, StoreError> {
        self.store_handle
            .store()
            .get_headers_after(locator, resume_after, stop_block_hash, limit)
    }

    /// Get blockhashes for a locator.
    pub fn get_blockhashes_for_locator(
        &self,
        locator: &[BlockHash],
        stop_block_hash: &BlockHash,
        max_blockhashes: usize,
    ) -> Result<Vec<BlockHash>, StoreError> {
        self.store_handle.store().get_blockhashes_for_locator(
            locator,
            stop_block_hash,
            max_blockhashes,
        )
    }

    /// Get the height of the chain tip from the confirmed chain.
    pub fn get_tip_height(&self) -> Result<Option<u32>, StoreError> {
        match self.store_handle.store().get_top_confirmed_height() {
            Ok(height) => {
                debug!("Confirmed chain tip height {}", height);
                Ok(Some(height))
            }
            Err(StoreError::NotFound(_)) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Get the height of the candidate chain tip.
    pub fn get_candidate_tip_height(&self) -> Result<Option<u32>, StoreError> {
        match self.store_handle.store().get_top_candidate_height() {
            Ok(height) => {
                debug!("Candidate chain tip height {}", height);
                Ok(Some(height))
            }
            Err(StoreError::NotFound(_)) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Get the chain tip blockhash from the confirmed chain.
    pub fn get_chain_tip(&self) -> Result<BlockHash, StoreError> {
        self.store_handle.get_chain_tip()
    }

    /// Get the ShareHeader at the confirmed tip.
    pub fn get_chain_tip_header(&self) -> Result<ShareHeader, StoreError> {
        let tip_blockhash = self.store_handle.get_chain_tip()?;
        let headers = self.get_share_headers(&[tip_blockhash])?;
        headers
            .into_iter()
            .next()
            .map(|(_, header)| header)
            .ok_or_else(|| StoreError::NotFound("No header found for chain tip".into()))
    }

    /// Get the ShareHeader at the candidate chain tip.
    ///
    /// Returns the header of the highest-work block on the candidate
    /// chain. Falls back to the confirmed tip if no candidate is found.
    pub fn get_candidate_tip_header(&self) -> Result<ShareHeader, StoreError> {
        let top_candidate = self.store_handle.store().get_top_candidate();
        match top_candidate {
            Ok(top) => self.get_share_header(&top.hash),
            Err(StoreError::NotFound(_)) => self.get_chain_tip_header(),
            Err(error) => Err(error),
        }
    }

    /// Check whether the confirmed chain tip is current.
    ///
    /// Returns true when the confirmed chain tip timestamp is within
    /// MAX_TIP_AGE_SECS seconds of the current system time. Returns
    /// false when the tip is stale or when any store lookup fails
    /// (e.g. no chain yet).
    ///
    /// Uses the confirmed tip (not candidate) so that during initial
    /// sync the chain is correctly identified as not-current, which
    /// suppresses per-inv getheaders and lets the bulk header-first
    /// pipeline run in batches.
    pub fn is_current(&self) -> bool {
        let tip_header = match self.get_chain_tip_header() {
            Ok(header) => header,
            Err(_) => return false,
        };
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        is_tip_current(tip_header.time, now_secs)
    }

    /// Whether the best share header known is recent, as [`Self::is_current`]
    /// tells it of the confirmed chain: the headers have reached the present,
    /// and what a sync still lacks are the shares themselves.
    pub fn are_headers_current(&self) -> Result<bool, StoreError> {
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        Ok(is_tip_current(
            self.get_candidate_tip_header()?.time,
            now_secs,
        ))
    }

    /// Return true when a deep share-chain split has stopped this node from
    /// choosing a chain or handing out mining work.
    pub fn is_deep_split_stopped(&self) -> bool {
        self.store_handle.store().is_deep_split_stopped()
    }

    /// Classify whether organising a header batch hit a refused branch or a
    /// deep share-chain split stop.
    pub fn header_sync_refusal(
        &self,
        blockhashes: &[BlockHash],
        candidate_changed: bool,
    ) -> HeaderSyncRefusal {
        self.store_handle
            .store()
            .header_sync_refusal(blockhashes, candidate_changed)
    }

    /// Read what ASERT needs from `share_hash` as the parent of the next
    /// share: its height, time and bits, and its own parent's time.
    ///
    /// Height comes from block metadata, time and bits from the share header,
    /// and the previous time from the header of the share's own parent, all
    /// keyed on the given `share_hash`. Genesis has no parent, so its previous
    /// time is its own. Callers building work pass the same hash they declare
    /// as `prev_share_blockhash`, so the target (`bits`) they compute is
    /// derived from that exact parent rather than a separately re-read live
    /// tip that may have advanced in between.
    pub fn get_asert_parent(&self, share_hash: &BlockHash) -> Result<AsertParent, StoreError> {
        let header = self.get_share_header(share_hash)?;
        let metadata = self.get_block_metadata(share_hash)?;
        let height = metadata.expected_height.ok_or_else(|| {
            StoreError::NotFound(format!("No height in metadata for {share_hash}"))
        })?;
        let previous_time = if is_terminal_blockhash(&header.prev_share_blockhash) {
            header.time
        } else {
            self.get_share_header(&header.prev_share_blockhash)?.time
        };
        Ok(AsertParent::from_header(&header, height, previous_time))
    }

    /// Get the genesis blockhash from the chain.
    pub fn get_genesis_blockhash(&self) -> Option<BlockHash> {
        self.store_handle.get_genesis_blockhash()
    }

    /// Get the ShareHeader at genesis.
    pub fn get_genesis_header(&self) -> Result<ShareHeader, StoreError> {
        let genesis_blockhash = self
            .store_handle
            .get_genesis_blockhash()
            .ok_or_else(|| StoreError::NotFound("No genesis blockhash found".into()))?;
        let headers = self.get_share_headers(&[genesis_blockhash])?;
        headers
            .into_iter()
            .next()
            .map(|(_, header)| header)
            .ok_or_else(|| StoreError::NotFound("No header found at genesis".into()))
    }

    /// Get total work from chain state
    pub fn get_total_work(&self) -> Result<Work, StoreError> {
        self.store_handle.get_total_work()
    }

    /// The confirmed sharechain work since the last pool block, in units of
    /// difficulty: the numerator of the live block effort
    /// (`PoolMetrics::work_since_last_block`).
    pub fn work_since_last_block(&self) -> Result<f64, StoreError> {
        self.store_handle.work_since_last_block()
    }

    /// Get BCHN-accepted pool blocks, ordered by Bitcoin Cash height.
    pub fn get_found_blocks(&self) -> Result<Vec<FoundBlock>, StoreError> {
        self.store_handle.get_found_blocks()
    }

    /// Get the `limit` most recent found bitcoin blocks, highest bitcoin
    /// height first, with a count of entries bounded by `scan_limit`.
    pub fn get_latest_found_blocks(
        &self,
        limit: usize,
        scan_limit: usize,
    ) -> Result<LatestFoundBlocks, StoreError> {
        self.store_handle.get_latest_found_blocks(limit, scan_limit)
    }

    /// Get the accepted found block with `bitcoin_blockhash`, if any.
    pub fn get_accepted_found_block_by_blockhash(
        &self,
        bitcoin_blockhash: &BlockHash,
    ) -> Result<Option<FoundBlock>, StoreError> {
        self.store_handle
            .get_accepted_found_block_by_blockhash(bitcoin_blockhash)
    }

    /// Get the input share hashes whose bitcoin blocks were accepted.
    pub fn get_accepted_found_block_share_hashes(
        &self,
        share_hashes: &[BlockHash],
    ) -> Result<Vec<BlockHash>, StoreError> {
        self.store_handle
            .get_accepted_found_block_share_hashes(share_hashes)
    }

    /// Get the `limit` found blocks below the `skip` highest, highest
    /// bitcoin height first: one page of the list.
    pub fn get_found_blocks_page(
        &self,
        skip: usize,
        limit: usize,
    ) -> Result<Vec<FoundBlock>, StoreError> {
        self.store_handle.get_found_blocks_page(skip, limit)
    }

    /// Get the found blocks whose header time is `oldest_time` or later,
    /// highest bitcoin height first, without effort snapshots.
    pub fn get_found_blocks_since(&self, oldest_time: u32) -> Result<Vec<FoundBlock>, StoreError> {
        self.store_handle.get_found_blocks_since(oldest_time)
    }

    /// Get claimed block candidates still awaiting BCHN verification.
    pub fn get_candidate_found_blocks(&self) -> Result<Vec<FoundBlock>, StoreError> {
        self.store_handle.get_candidate_found_blocks()
    }

    /// Get pool blocks BCHN accepted that have since left its best chain,
    /// ordered by Bitcoin Cash height.
    pub fn get_orphaned_found_blocks(&self) -> Result<Vec<FoundBlock>, StoreError> {
        self.store_handle.get_orphaned_found_blocks()
    }

    /// Get up to `limit` accepted and orphaned pool blocks, highest Bitcoin
    /// Cash height first, each with its status.
    pub fn get_latest_accepted_and_orphaned_found_blocks(
        &self,
        limit: usize,
    ) -> Result<Vec<(FoundBlock, FoundBlockStatus)>, StoreError> {
        self.store_handle
            .get_latest_accepted_and_orphaned_found_blocks(limit)
    }

    /// Whether a block at `bitcoin_height` is known to this store as a
    /// candidate, accepted, or orphaned pool block.
    pub fn has_found_block(
        &self,
        bitcoin_height: u64,
        bitcoin_blockhash: &BlockHash,
    ) -> Result<bool, StoreError> {
        self.store_handle
            .has_found_block(bitcoin_height, bitcoin_blockhash)
    }

    /// The known Bitcoin Cash header with hash `block_hash`, if any.
    pub fn get_bch_header(
        &self,
        block_hash: &BlockHash,
    ) -> Result<Option<KnownBchHeader>, StoreError> {
        self.store_handle.get_bch_header(block_hash)
    }

    /// A found block's effort inputs, derived from this store at read
    /// time rather than carried in the block record.
    ///
    /// `work` comes from the block's effort. `chain_difficulty`
    /// is the difficulty the chain required of a block at that height:
    /// the bitcoin prev's nBits under [`BchHeaderRules::sizing_bits`],
    /// which leaves out the test networks' minimum-difficulty allowance,
    /// so a minimum-difficulty find on chipnet does not read as a
    /// difficulty of 1 for the effort denominator.
    ///
    /// Each field degrades to `None` on its own: no effort, no header
    /// naming the bitcoin prev, no known prev header, a node that does
    /// not check nBits (scalenet), or a Bitcoin node, which has no
    /// Bitcoin Cash rules. The read never fails.
    pub fn effort_inputs(&self, block: &FoundBlock) -> EffortInputs {
        let work = block.effort.map(|snapshot| snapshot.work);
        let chain_difficulty = self.chain_difficulty(block);
        EffortInputs {
            work,
            chain_difficulty,
        }
    }

    /// The difficulty the chain required of a block whose bitcoin prev
    /// is `prev`, `None` when it cannot be determined: no known header
    /// with that hash, no Bitcoin Cash rules on this node (Bitcoin), or
    /// rules that do not check nBits (scalenet).
    ///
    /// Derived from the prev header's nBits under
    /// [`BchHeaderRules::sizing_bits`], which leaves out the test
    /// networks' minimum-difficulty allowance, so a minimum-difficulty
    /// template on chipnet does not read as difficulty 1.
    pub fn chain_difficulty_for_prev(&self, prev: &BlockHash) -> Option<f64> {
        let network = self.bitcoin_cash_network()?;
        let known_prev = self.get_bch_header(prev).ok()??;
        let required = BchHeaderRules::for_network(network).sizing_bits(&known_prev)?;
        Some(bitcoin::Target::from_compact(required).difficulty_float())
    }

    /// The difficulty the chain required of `block`'s height, `None`
    /// when it cannot be determined: no header to name the bitcoin
    /// prev, no known prev header, no Bitcoin Cash rules on this node
    /// (Bitcoin), or rules that do not check nBits (scalenet).
    fn chain_difficulty(&self, block: &FoundBlock) -> Option<f64> {
        let prev = self.effort_prev_blockhash(block)?;
        self.chain_difficulty_for_prev(&prev)
    }

    /// The bitcoin prev whose required nBits size `block`'s effort
    /// denominator: the share header's bitcoin prev when the share chain
    /// still holds the share, else the found block's own header's
    /// bitcoin prev. A find whose share never entered the share chain
    /// (a below-pool-difficulty share) has no share header, but the
    /// header feeder keeps near-tip headers independently of shares, so
    /// the block's own header still names its prev. The second read
    /// runs only when the first finds nothing.
    fn effort_prev_blockhash(&self, block: &FoundBlock) -> Option<BlockHash> {
        let share_prev = self
            .get_share_header(&block.share_blockhash)
            .ok()
            .map(|share_header| share_header.bitcoin_header.prev_blockhash);
        share_prev.or_else(|| {
            self.get_bch_header(&block.bitcoin_blockhash)
                .ok()
                .flatten()
                .map(|own_header| own_header.header.prev_blockhash)
        })
    }

    /// Add Bitcoin Cash headers this node now knows.
    pub async fn add_bch_headers(&self, headers: Vec<KnownBchHeader>) -> Result<(), StoreError> {
        self.store_handle.add_bch_headers(headers).await
    }

    /// The hash at `height` on the node's BCHN best chain, as last indexed.
    pub fn get_bch_best_hash(&self, height: u32) -> Result<Option<BlockHash>, StoreError> {
        self.store_handle.get_bch_best_hash(height)
    }

    /// Height of the tip of the BCH best-chain index, if any.
    pub fn get_bch_best_tip(&self) -> Result<Option<u32>, StoreError> {
        self.store_handle.get_bch_best_tip()
    }

    /// The Bitcoin Cash headers a message carrying `shares` attaches, at
    /// most `room` of them, so a receiver can place each share's BCH prev
    /// and the BCH prev of each of `weak_shares`, the weak shares the
    /// message's share bodies carry (`shares::bch_carried_headers`). A
    /// weak share's path takes only the room the shares' own paths leave.
    /// Weak shares on one parent and one BCH prev have one path, so each
    /// such pair is walked once. Empty on a Bitcoin node, whose store knows
    /// no BCH header.
    pub fn carried_bch_headers(
        &self,
        shares: &[ShareHeader],
        weak_shares: &[WeakShare],
        room: usize,
    ) -> Vec<bitcoin::block::Header> {
        let header = |hash: &BlockHash| self.get_bch_header(hash).ok().flatten();
        let best = |height: u32| self.get_bch_best_hash(height).ok().flatten();
        let path = |share: &ShareHeader| {
            let parent_prev = self
                .get_share_header(&share.prev_share_blockhash)
                .ok()
                .map(|parent| parent.bitcoin_header.prev_blockhash);
            bch_carried_headers::required_path(
                share.bitcoin_header.prev_blockhash,
                parent_prev,
                header,
                best,
            )
        };
        let mut walked = HashSet::with_capacity(weak_shares.len());
        let weak_paths: Vec<Vec<KnownBchHeader>> = weak_shares
            .iter()
            .map(|weak_share| &weak_share.header)
            .filter(|weak_header| {
                walked.insert((
                    weak_header.prev_share_blockhash,
                    weak_header.bitcoin_header.prev_blockhash,
                ))
            })
            .map(path)
            .collect();
        bch_carried_headers::merge_for_message(shares.iter().map(path), weak_paths, room)
    }

    /// Point heights of the BCH best-chain index at new blocks and set its tip.
    pub async fn set_bch_best_chain(
        &self,
        updates: Vec<(u32, BlockHash)>,
        tip_height: u32,
    ) -> Result<(), StoreError> {
        self.store_handle
            .set_bch_best_chain(updates, tip_height)
            .await
    }

    /// Record a block after verifying BCHN acceptance, returning whether new.
    /// The caller must verify a successful BCHN submission or membership in
    /// BCHN's chain before invoking this method.
    pub async fn record_accepted_found_block(
        &self,
        found_block: FoundBlock,
    ) -> Result<bool, StoreError> {
        self.store_handle
            .record_accepted_found_block(found_block)
            .await
    }

    /// Record that an accepted block has left BCHN's best chain, returning
    /// whether it was accepted. The caller must have read another block at
    /// its height from BCHN.
    pub async fn record_orphaned_found_block(
        &self,
        found_block: FoundBlock,
    ) -> Result<bool, StoreError> {
        self.store_handle
            .record_orphaned_found_block(found_block)
            .await
    }

    /// Record that an orphaned block is back in BCHN's best chain,
    /// returning whether it was orphaned. The caller must have read it at
    /// its height from BCHN.
    pub async fn restore_orphaned_found_block(
        &self,
        found_block: FoundBlock,
    ) -> Result<bool, StoreError> {
        self.store_handle
            .restore_orphaned_found_block(found_block)
            .await
    }

    /// Record that a candidate lost its height to a block BCHN has
    /// finalized, returning whether it was newly recorded. It is no longer
    /// a candidate. The caller must have read another block at its height
    /// from BCHN's best chain, finalized there.
    pub async fn record_lost_found_block(
        &self,
        found_block: FoundBlock,
    ) -> Result<bool, StoreError> {
        self.store_handle.record_lost_found_block(found_block).await
    }

    /// Keep the effort snapshot for a recorded acceptance, written only
    /// after [`Self::record_accepted_found_block`] inserted the block.
    pub async fn set_accepted_found_block_effort(
        &self,
        bitcoin_blockhash: BlockHash,
        snapshot: EffortSnapshot,
    ) -> Result<(), StoreError> {
        self.store_handle
            .set_accepted_found_block_effort(bitcoin_blockhash, snapshot)
            .await
    }

    /// Keep that a block on the active chain mined an out-of-band payload,
    /// whoever found the block.
    pub async fn record_mined_payload(&self, mined: MinedPayload) -> Result<(), StoreError> {
        self.store_handle.record_mined_payload(mined).await
    }

    /// Get what the pool earned with out-of-band payloads, as far as this
    /// node saw, with the `latest` newest of them.
    pub fn get_pool_income(&self, latest: usize) -> Result<PoolIncome, StoreError> {
        self.store_handle.get_pool_income(latest)
    }

    /// Get every kept Bitcoin Cash payout tree, ordered by coinbase txid.
    pub fn get_payout_trees(&self) -> Result<Vec<StoredPayoutTree>, StoreError> {
        self.store_handle.get_payout_trees()
    }

    /// Get the payout tree of a coinbase, if kept.
    pub fn get_payout_tree(
        &self,
        coinbase_txid: &Txid,
    ) -> Result<Option<StoredPayoutTree>, StoreError> {
        self.store_handle.get_payout_tree(coinbase_txid)
    }

    /// Keep a found block's payout tree.
    pub async fn put_payout_tree(&self, tree: StoredPayoutTree) -> Result<(), StoreError> {
        self.store_handle.put_payout_tree(tree).await
    }

    /// Count a new tip at which BCHN does not know a kept payout tree's
    /// block, removing it at the unknown-tip limit. Return whether removed.
    pub async fn record_unknown_payout_tree_tip(
        &self,
        coinbase_txid: Txid,
        bitcoin_tip: BlockHash,
    ) -> Result<bool, StoreError> {
        self.store_handle
            .record_unknown_payout_tree_tip(coinbase_txid, bitcoin_tip)
            .await
    }

    /// Mark a kept payout tree executed.
    pub async fn mark_payout_tree_executed(&self, coinbase_txid: Txid) -> Result<(), StoreError> {
        self.store_handle
            .mark_payout_tree_executed(coinbase_txid)
            .await
    }

    /// Get the confirmed blockhash at the height
    pub fn get_confirmed_at_height(&self, height: u32) -> Result<BlockHash, StoreError> {
        self.store_handle.get_confirmed_at_height(height)
    }

    /// Get the candidate-chain blockhash at the height.
    ///
    /// The candidate counterpart of `get_confirmed_at_height`. Note that
    /// genesis is registered on the confirmed chain only, so height 0 is
    /// `NotFound` here -- callers walking down to genesis must fall back to
    /// the confirmed index.
    pub fn get_candidate_at_height(&self, height: u32) -> Result<BlockHash, StoreError> {
        self.store_handle.store().get_candidate_at_height(height)
    }

    /// Get blockhashes for a specific height.
    pub fn get_blockhashes_for_height(&self, height: u32) -> Vec<BlockHash> {
        self.store_handle.get_blockhashes_for_height(height)
    }

    /// Get children blockhashes for a given block from the block index.
    pub fn get_children_blockhashes(
        &self,
        blockhash: &BlockHash,
    ) -> Result<Option<Vec<BlockHash>>, StoreError> {
        self.store_handle.get_children_blockhashes(blockhash)
    }

    /// Get nephew blockhashes for a given uncle from the uncles index.
    pub fn get_nephews(&self, uncle: &BlockHash) -> Option<Vec<BlockHash>> {
        self.store_handle.store().get_nephews(uncle)
    }

    /// Get confirmed share headers for a height range, returned newest-to-oldest.
    ///
    /// Performs two store calls: one range scan on the confirmed height index,
    /// then a batch fetch of share headers. This avoids per-height round trips.
    /// Returns (height, BlockHash, ShareHeader) triples so callers have the
    /// confirmed height without recomputing it.
    pub fn get_confirmed_headers_in_range(
        &self,
        from_height: u32,
        to_height: u32,
    ) -> Result<Vec<ConfirmedHeaderResult>, StoreError> {
        let chain = self
            .store_handle
            .store()
            .get_confirmed(from_height, to_height)?;
        // Collect blockhashes in reverse (newest-to-oldest) for the query
        let blockhashes: Vec<BlockHash> = chain.iter().rev().map(|(_, hash)| *hash).collect();
        // get_share_headers preserves input order, so result is newest-to-oldest
        let headers = self.get_share_headers(&blockhashes)?;

        // Build height lookup from chain (height -> blockhash)
        let height_by_hash: HashMap<BlockHash, u32> = chain
            .iter()
            .map(|(height, hash)| (*hash, *height))
            .collect();

        // Join headers with their heights
        let result = headers
            .into_iter()
            .map(|(blockhash, header)| {
                let height = height_by_hash[&blockhash];
                ConfirmedHeaderResult {
                    height,
                    blockhash,
                    header,
                }
            })
            .collect();

        Ok(result)
    }

    /// The votes that decide whether a share on `parent`, at `parent_height`,
    /// may switch to the next share version (`shares::share_version`): the
    /// `SHARE_VERSION_VOTE_SPAN` shares that end the
    /// `SHARE_VERSION_VOTE_DEPTH` shares down from `parent`, each counted by
    /// its work for the version it desires.
    ///
    /// The count of each of the newest `VERSION_TALLIES_KEPT` parents asked
    /// about is kept, since jobs, arriving shares and weak shares on one
    /// parent all ask for it.
    pub fn tally_share_version_votes(
        &self,
        parent: &BlockHash,
        parent_height: u32,
    ) -> Result<VersionTally, StoreError> {
        let mut tallies = self
            .version_tallies
            .lock()
            .expect("share version tallies lock poisoned");
        if let Some((_, tally)) = tallies.iter().find(|(counted, _)| counted == parent) {
            return Ok(tally.clone());
        }
        let tally = self.count_share_version_votes(parent, parent_height)?;
        if tallies.len() == VERSION_TALLIES_KEPT {
            tallies.pop_front();
        }
        tallies.push_back((*parent, tally.clone()));
        Ok(tally)
    }

    /// Count the votes [`Self::tally_share_version_votes`] gives.
    ///
    /// Follows parent links from `parent` down to the confirmed chain, whose
    /// height index then gives the whole span in one batch read: a share or
    /// two for a parent near the confirmed tip. A branch that has not met the
    /// confirmed chain by the span is followed through it, so the count holds
    /// on any fork. A chain that ends inside the span has only the votes down
    /// to its genesis share, and one that ends above it has none.
    fn count_share_version_votes(
        &self,
        parent: &BlockHash,
        parent_height: u32,
    ) -> Result<VersionTally, StoreError> {
        let span_depth = SHARE_VERSION_VOTE_DEPTH - SHARE_VERSION_VOTE_SPAN;
        let Some(newest_height) = parent_height.checked_sub(span_depth) else {
            return Ok(VersionTally::default());
        };
        let mut current = *parent;
        let mut height = parent_height;
        while height > newest_height && !self.is_block_confirmed(&current) {
            current = self.get_share_header(&current)?.prev_share_blockhash;
            height -= 1;
        }
        if !self.is_block_confirmed(&current) {
            return tally_share_version_votes_between(
                current,
                0,
                SHARE_VERSION_VOTE_SPAN,
                |blockhash| self.get_share_header(blockhash),
            );
        }
        let oldest_height = parent_height.saturating_sub(SHARE_VERSION_VOTE_DEPTH - 1);
        let span = self.get_confirmed_headers_in_range(oldest_height, newest_height)?;
        let expected = newest_height - oldest_height + 1;
        if span.len() != expected as usize {
            return Err(StoreError::NotFound(format!(
                "{} of the {expected} confirmed shares from height {oldest_height} to {newest_height} that vote on the share version below {parent}",
                span.len()
            )));
        }
        let mut tally = VersionTally::default();
        for voter in span {
            tally.add_share(voter.header.share_version, voter.header.bits);
        }
        Ok(tally)
    }

    /// Get a ShareDag for the given height range.
    ///
    /// Fetches confirmed headers in the range, extracts uncle references,
    /// and batch-fetches uncle headers. Returns a ShareDag containing all
    /// three pieces of data for payout computation.
    pub fn get_share_dag(&self, from_height: u32, to_height: u32) -> Result<ShareDag, StoreError> {
        let confirmed_headers = self.get_confirmed_headers_in_range(from_height, to_height)?;
        let (all_uncle_hashes, nephew_to_uncles) =
            ShareDag::collect_uncle_references(&confirmed_headers);

        let uncle_headers: HashMap<BlockHash, ShareHeader> = if all_uncle_hashes.is_empty() {
            HashMap::new()
        } else {
            self.get_share_headers(&all_uncle_hashes)?
                .into_iter()
                .collect()
        };

        Ok(ShareDag {
            confirmed_headers,
            nephew_to_uncles,
            uncle_headers,
        })
    }

    /// Build a locator for the chain from the candidate (header) chain.
    ///
    /// Returns blockhashes at exponentially spaced heights from the
    /// starting height back to genesis. The locator advertises what we
    /// already hold so the peer can serve only the gap, and headers are what
    /// getheaders fetches -- so it walks the candidate chain, which includes
    /// every header we have, rather than the confirmed chain, which lags it by
    /// however far bodies lag headers. Anchoring on the confirmed tip made a
    /// restart re-request every header above it.
    ///
    /// Each height falls back to the confirmed index when the candidate index
    /// has no entry. That is required, not merely defensive: genesis is
    /// registered on the confirmed chain only, and a candidate reorg can drop
    /// entries. Without the fallback the locator could lose its genesis anchor,
    /// match nothing at the peer, and be answered with genesis -- the very
    /// full refetch this avoids.
    ///
    /// Responders accept this: `first_known_for_locator` matches any block that
    /// is not Pending or Invalid, HeaderValid included.
    ///
    /// When depth is 0, starts from the candidate tip (normal behavior). When
    /// depth > 0, starts from candidate_tip - depth, providing a deeper locator
    /// to cover fork block parents that the receiver may not have.
    pub fn build_locator(&self, depth: u32) -> Result<Vec<BlockHash>, StoreError> {
        // Start from the highest block we hold. Normally that is the candidate
        // tip, which covers every header we have. Take the higher of the two so
        // the locator is never weaker than the confirmed chain alone would make
        // it: a genesis-only store has no candidate entry at all, and a
        // transient candidate/confirmed inconsistency must not lose the top.
        let tip_height = match (self.get_candidate_tip_height()?, self.get_tip_height()?) {
            (Some(candidate_height), Some(confirmed_height)) => {
                Some(candidate_height.max(confirmed_height))
            }
            (candidate_height, confirmed_height) => candidate_height.or(confirmed_height),
        };

        let Some(tip_height) = tip_height else {
            return Ok(vec![]);
        };
        if tip_height == 0 {
            let Some(genesis) = self.get_genesis_blockhash() else {
                return Err(StoreError::NotFound(
                    "No genesis found when building locator for empty chain".into(),
                ));
            };
            return Ok(vec![genesis]);
        }

        let start_height = tip_height.saturating_sub(depth);

        let mut indexes = Vec::new();
        let mut step = 1;

        let mut height = start_height;
        while height > 0 {
            if indexes.len() >= 10 {
                step *= 2;
            }
            indexes.push(height);
            height = height.saturating_sub(step);
        }

        indexes.push(0);

        let mut locator = Vec::with_capacity(indexes.len());
        for height in indexes {
            let blockhash = self
                .get_candidate_at_height(height)
                .or_else(|_| self.store_handle.get_confirmed_at_height(height));
            if let Ok(blockhash) = blockhash {
                locator.push(blockhash);
            }
        }

        Ok(locator)
    }

    /// The block to mine the next share on: the highest-work `BlockValid`
    /// descendant of the confirmed tip, ties broken by the lexicographically
    /// smallest hash, or the confirmed tip itself when nothing above it is
    /// validated.
    ///
    /// Mining on the highest-work validated block -- which may sit off the
    /// candidate chain -- keeps honest miners building on validated work even
    /// when an attacker's unvalidatable high-work chain stalls confirmation.
    /// Each share then adds work to the validated branch, so once that branch
    /// out-works the candidate tip, the candidate chain reorgs onto it and
    /// confirmation follows.
    ///
    /// Also reports how many blocks above the confirmed tip were searched
    /// without finding a validated one (`MiningBase::unvalidated_above`), for
    /// callers that warn about it. It does not log itself: it runs for every
    /// found share and organised block, where a warning would repeat on every
    /// call while validation runs behind block download.
    pub fn get_mining_base(&self) -> Result<MiningBase, StoreError> {
        let store = self.store_handle.store();
        let top_confirmed = store.get_top_confirmed()?;
        match store.find_best_block_valid_descendant(&top_confirmed.hash)? {
            BlockValidSearch::Found(blockhash) => Ok(MiningBase {
                blockhash,
                unvalidated_above: 0,
            }),
            // Nothing above the confirmed tip: the ordinary state when
            // confirmation is keeping up with what we have validated.
            BlockValidSearch::NotFound { visited: 0 } => Ok(MiningBase {
                blockhash: top_confirmed.hash,
                unvalidated_above: 0,
            }),
            BlockValidSearch::NotFound { visited } => Ok(MiningBase {
                blockhash: top_confirmed.hash,
                unvalidated_above: visited,
            }),
        }
    }

    /// Whether a share was mined recently: its header time is within the age
    /// `is_current` allows the confirmed tip. False when its header cannot be
    /// read.
    pub fn is_share_recent(&self, share_hash: &BlockHash) -> bool {
        let Ok(header) = self.get_share_header(share_hash) else {
            return false;
        };
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        is_tip_current(header.time, now_secs)
    }

    /// Whether a share built on `parent` can no longer be referenced as an
    /// uncle: `parent` is more than `MAX_UNCLES_DEPTH` below the mining base.
    ///
    /// A future block on the mining base B can reference a share as an uncle
    /// only if the share's parent is at most `MAX_UNCLES_DEPTH` below B
    /// (`validate_uncle_positions`; `find_uncles` selects from the same
    /// depth). Measured against this node's mining base rather than the
    /// candidate tip, so a share on the current base is never beyond, even
    /// when a body-withholding chain leads the candidate chain. A base that
    /// moved below `parent`, after a reorg, never makes it beyond.
    ///
    /// `Ok(false)` when either block has no height recorded.
    pub fn is_beyond_uncle_depth_of_mining_base(
        &self,
        parent: &BlockHash,
    ) -> Result<bool, StoreError> {
        let mining_base = self.get_mining_base()?.blockhash;
        let base_height = self.get_block_metadata(&mining_base)?.expected_height;
        let parent_height = self.get_block_metadata(parent)?.expected_height;
        Ok(match (base_height, parent_height) {
            (Some(base_height), Some(parent_height)) => {
                base_height > parent_height.saturating_add(u32::from(MAX_UNCLES_DEPTH))
            }
            _ => false,
        })
    }

    /// The mining base and the uncles to reference when building on it.
    ///
    /// Uncles come from `find_uncles`, excluding the mining base and its
    /// ancestry down to the confirmed chain, so a block we build on (or one
    /// of its ancestors) is never also listed as an uncle.
    ///
    /// Connectivity to the confirmed chain is not checked, because it holds by
    /// construction: `find_best_block_valid_descendant` seeds its walk from
    /// `children_blockhashes(confirmed_tip)`, only enqueues children of blocks
    /// it has visited, and filters every edge through `is_child_of`, so
    /// anything it returns retraces to the confirmed tip through parent
    /// pointers -- and each fallback returns the confirmed tip itself. A store
    /// inconsistent enough to break that surfaces one step later regardless:
    /// `get_distribution_from_start_hash` follows the same parent pointers to
    /// build the payout and errors on a missing header.
    pub fn get_mining_base_and_uncles(&self) -> Result<(BlockHash, Vec<BlockHash>), StoreError> {
        let MiningBase {
            blockhash: mining_base,
            unvalidated_above,
        } = self.get_mining_base()?;
        if unvalidated_above > 0 {
            warn!(
                "Mining on confirmed tip {mining_base}: none of the {unvalidated_above} blocks above it is BlockValid"
            );
        }
        let uncles = self.store_handle.store().find_uncles(&mining_base)?;
        Ok((mining_base, uncles))
    }

    /// Check which blockhashes are missing from the chain.
    pub fn get_missing_blockhashes(&self, blockhashes: &[BlockHash]) -> Vec<BlockHash> {
        self.store_handle.get_missing_blockhashes(blockhashes)
    }

    /// Find the height where a block's ancestry meets the confirmed chain.
    ///
    /// Walks backwards from `blockhash` following parent links until
    /// reaching a confirmed block. Returns that confirmed block's height.
    /// Returns None if the ancestry does not reach the confirmed chain
    /// (e.g. missing headers).
    pub fn find_fork_point_height(&self, blockhash: &BlockHash) -> Result<Option<u32>, StoreError> {
        let store = self.store_handle.store();
        let branch = store.get_branch_to_chain(blockhash, |hash| store.is_confirmed(hash))?;
        let Some(branch) = branch else {
            return Ok(None);
        };
        let Some(confirmed_ancestor) = branch.front() else {
            return Ok(None);
        };
        let metadata = store.get_block_metadata(confirmed_ancestor)?;
        Ok(metadata.expected_height)
    }

    /// Returns blockhashes on the candidate chain that do not yet have
    /// full block data (status is not BlockValid or Confirmed).
    ///
    /// When `fork_height` is provided, the scan extends down to
    /// that height so fork blocks at or below the confirmed tip are
    /// included.
    pub fn get_candidate_blocks_missing_data(
        &self,
        fork_height: Option<u32>,
    ) -> Result<Vec<BlockHash>, StoreError> {
        self.store_handle
            .store()
            .get_candidate_blocks_missing_data(fork_height)
    }

    /// Returns candidate-chain blocks from `from_height` upward whose body is
    /// stored but which are still only `HeaderValid` (stranded), at most
    /// `limit`, height-ascending. See `Store::get_candidate_blocks_needing_validation`.
    pub fn get_candidate_blocks_needing_validation(
        &self,
        from_height: u32,
        limit: usize,
    ) -> Result<Vec<BlockHash>, StoreError> {
        self.store_handle
            .store()
            .get_candidate_blocks_needing_validation(from_height, limit)
    }

    /// Check if a blockhash has Candidate status in its metadata.
    pub fn is_candidate(&self, blockhash: &BlockHash) -> bool {
        self.store_handle.store().is_candidate(blockhash)
    }

    /// Get metadata for blockhash.
    pub fn get_block_metadata(&self, hash: &BlockHash) -> Result<BlockMetadata, StoreError> {
        self.store_handle.store().get_block_metadata(hash)
    }

    /// Batch fetch metadata for multiple blockhashes in a single multi_get.
    ///
    /// Blockhashes with no metadata row are omitted; a failed read or an
    /// undecodable row is an `Err`. See `Store::get_block_metadata_batch`.
    pub fn get_block_metadata_batch(
        &self,
        blockhashes: &[BlockHash],
    ) -> Result<Vec<(BlockHash, BlockMetadata)>, StoreError> {
        self.store_handle
            .store()
            .get_block_metadata_batch(blockhashes)
    }

    /// Look up full uncle details for a list of uncle blockhashes.
    pub fn get_uncle_infos(&self, uncle_hashes: &[BlockHash]) -> Vec<UncleInfo> {
        self.store_handle.store().get_uncle_infos(uncle_hashes)
    }

    /// Check whether a block's metadata status matches the given status.
    /// Returns false if the block has no metadata in the store.
    pub fn has_status(&self, hash: &BlockHash, status: Status) -> bool {
        self.get_block_metadata(hash)
            .map(|metadata| metadata.status == status)
            .unwrap_or(false)
    }

    /// Check whether a block is on the confirmed chain (position, not status).
    /// Returns false if the block has no metadata in the store.
    pub fn is_block_confirmed(&self, hash: &BlockHash) -> bool {
        self.store_handle.store().is_confirmed(hash)
    }

    /// Get the depth of a blockhash from the confirmed chain tip.
    pub fn get_depth(&self, blockhash: &BlockHash) -> Option<usize> {
        let tip = self.get_chain_tip().ok()?;
        if tip == *blockhash {
            return Some(0);
        }

        let tip_metadata = self.store_handle.store().get_block_metadata(&tip).ok()?;
        let tip_height = tip_metadata.expected_height?;

        let block_metadata = self
            .store_handle
            .store()
            .get_block_metadata(blockhash)
            .ok()?;
        let block_height = block_metadata.expected_height?;

        if tip_height >= block_height {
            Some((tip_height - block_height) as usize)
        } else {
            None
        }
    }

    /// Get PPLNS shares with filtering.
    pub fn get_pplns_shares_filtered(
        &self,
        limit: Option<usize>,
        start_time: Option<u64>,
        end_time: Option<u64>,
    ) -> Vec<SimplePplnsShare> {
        self.store_handle
            .get_pplns_shares_filtered(limit, start_time, end_time)
    }

    /// Get the current target from the tip share block.
    pub fn get_current_target(&self) -> Result<u32, StoreError> {
        let tip = self.get_chain_tip()?;
        let headers = self.get_share_headers(&[tip])?;
        match headers.first() {
            None => Err(StoreError::NotFound("No tips found".into())),
            Some((_, header)) => Ok(header.bits.to_consensus()),
        }
    }

    // ========================================================================
    // ASYNC WRITES - These use StoreHandle's serialized write methods
    // ========================================================================

    /// Add a share to the chain.
    ///
    /// Calculates height and chain work and stores the share. Reorgs are handled by OrganiseWorker
    pub async fn add_share_block(&self, share: ShareBlock) -> Result<(), StoreError> {
        debug!("Adding share to chain: {:?}", share.block_hash());

        let share_work = share.header.get_work();
        debug!("Share work: {}", share_work);

        // Handle genesis case
        if self.store_handle.get_genesis_blockhash().is_none() {
            self.store_handle.setup_genesis(share.clone()).await?;
            return Ok(());
        }

        // Store the share
        self.store_handle.add_share_block(share).await
    }

    /// Atomically persist a share block and organise its header into
    /// the candidate chain in a single RocksDB write batch.
    ///
    /// Used by the block receiver so a crash cannot leave the share
    /// persisted but unorganised on the candidate chain.
    pub async fn add_share_block_and_organise_header(
        &self,
        share: ShareBlock,
    ) -> Result<Option<u32>, StoreError> {
        let blockhash = share.block_hash();
        debug!("Adding share and organising header atomically: {blockhash:?}");
        self.store_handle
            .add_share_block_and_organise_header(share)
            .await
    }

    /// Organise a header into the candidate chain.
    /// Returns the new candidate height if the candidate chain changed.
    pub async fn organise_header(&self, header: ShareHeader) -> Result<Option<u32>, StoreError> {
        let blockhash = header.block_hash();
        let result = self.store_handle.organise_header(header).await?;
        debug!("Organised header {blockhash} into candidate chain");
        Ok(result)
    }

    /// Promote candidates to confirmed.
    /// Returns the confirmed chain height after organising, if changed.
    /// Prefers the candidate chain order.
    pub async fn organise_block(&self) -> Result<Option<u32>, StoreError> {
        let height = self.store_handle.organise_block().await?;
        debug!("Organised block at confirmed height {height:?}");
        Ok(height)
    }

    /// Mark a block Invalid so it is never promoted to confirmed. Used
    /// when chain-context validation fails.
    pub async fn mark_invalid(&self, blockhash: BlockHash) -> Result<(), StoreError> {
        self.store_handle.mark_invalid(blockhash).await
    }

    /// Mark a block BlockValid after it passes chain-context validation.
    pub async fn mark_block_valid(&self, blockhash: BlockHash) -> Result<(), StoreError> {
        self.store_handle.mark_block_valid(blockhash).await
    }

    /// Lowest height from which block bodies may still need pruning, below
    /// `target`. See `Store::find_prune_start`.
    pub fn find_prune_start(&self, target: u32) -> Result<u32, StoreError> {
        self.store_handle.store().find_prune_start(target)
    }

    /// Delete the block bodies at heights `[from, target)`.
    ///
    /// Sends one writer command per `PRUNE_INTERVAL` heights, so other
    /// writes interleave between chunks. The caller must only prune below
    /// the confirmed tip, since the candidate index entries in the range are
    /// deleted too.
    pub async fn prune_block_bodies(
        &self,
        from: u32,
        target: u32,
    ) -> Result<PruneStats, StoreError> {
        let mut stats = PruneStats::default();
        let mut chunk_start = from;
        while chunk_start < target {
            let chunk_end = chunk_start
                .saturating_add(PRUNE_INTERVAL as u32)
                .min(target);
            let chunk_stats = self
                .store_handle
                .prune_block_bodies_chunk(chunk_start, chunk_end)
                .await?;
            stats.add(chunk_stats);
            chunk_start = chunk_end;
        }
        Ok(stats)
    }

    /// Prune block bodies below the prune target when due.
    ///
    /// `get_range_to_prune` decides whether a prunning run is due and
    /// over which heights. Range can be up to `Store::prune_target`,
    /// which follows the confirmed tip. Deletion never reaches
    /// heights the confirmed chain has not got to, which is required
    /// when deleting candidate index entries. Allowing runs only
    /// while the node is current stops a stale or withheld chain from
    /// pruning.
    ///
    /// While the node is current it also moves the script history
    /// compaction filter threshold up to the confirmed tip (see
    /// `Store::update_script_history_gc_threshold`), on every run whether or
    /// not bodies are due.
    ///
    /// `next_prune_start` holds where the previous run stopped. It starts empty
    /// and is derived from the store on the first run, so nothing is persisted.
    /// Space and tombstones are reclaimed by RocksDB's automatic compaction;
    /// a manual compaction would block it and rewrite every body column
    /// family, since their keys are hashes, not heights.
    pub async fn prune_block_bodies_if_due(
        &self,
        next_prune_start: &mut Option<u32>,
    ) -> Result<(), StoreError> {
        let is_current = self.is_current();
        // setting scripthistory gc threshold is independent of when
        // prune is succesful or not, so it can be set before pruning
        // happens
        if is_current {
            self.store_handle
                .store()
                .update_script_history_gc_threshold()?;
        }
        let Some(range) = get_range_to_prune(
            is_current,
            self.store_handle.store().prune_target()?,
            *next_prune_start,
            |prune_target| self.find_prune_start(prune_target),
        )?
        else {
            return Ok(());
        };

        let stats = self.prune_block_bodies(range.start, range.end).await?;
        *next_prune_start = Some(range.end);
        info!(
            "Pruned block bodies at heights {}..{}: {} blocks, {} transactions",
            range.start, range.end, stats.blocks, stats.transactions
        );

        Ok(())
    }

    /// Delete the whole weak shares at heights `[from, target)`, one writer
    /// command per `PRUNE_INTERVAL` heights as `prune_block_bodies` does.
    /// Returns how many blocks lost them.
    pub async fn prune_weak_shares(&self, from: u32, target: u32) -> Result<usize, StoreError> {
        let mut pruned = 0;
        let mut chunk_start = from;
        while chunk_start < target {
            let chunk_end = chunk_start
                .saturating_add(PRUNE_INTERVAL as u32)
                .min(target);
            pruned += self
                .store_handle
                .prune_weak_shares_chunk(chunk_start, chunk_end)
                .await?;
            chunk_start = chunk_end;
        }
        Ok(pruned)
    }

    /// Prune whole weak shares below the weak share prune target when due,
    /// one payout depth below the confirmed tip
    /// (`Store::weak_share_prune_target`), keeping their leaf root and
    /// summary with the body. Nothing to do on a store that keeps them
    /// (`store.keep_whole_weak_shares`).
    ///
    /// Gated like `prune_block_bodies_if_due`, while the node is current.
    /// `next_weak_prune_start` holds where the previous run stopped; on the
    /// first run it is the body prune target, below which no body is left.
    pub async fn prune_weak_shares_if_due(
        &self,
        next_weak_prune_start: &mut Option<u32>,
    ) -> Result<(), StoreError> {
        let store = self.store_handle.store();
        let Some(weak_share_prune_target) = store.weak_share_prune_target()? else {
            return Ok(());
        };
        let Some(range) = get_range_to_prune(
            self.is_current(),
            weak_share_prune_target,
            *next_weak_prune_start,
            |_| store.prune_target(),
        )?
        else {
            return Ok(());
        };

        let pruned = self.prune_weak_shares(range.start, range.end).await?;
        *next_weak_prune_start = Some(range.end);
        info!(
            "Pruned whole weak shares at heights {}..{}: {pruned} blocks keep only their summary",
            range.start, range.end
        );

        Ok(())
    }

    /// Store the coinbase merkle branches of a batch of synced headers, so
    /// headers held without their bodies can be served on with their proofs.
    pub async fn add_header_template_merkle_branches(
        &self,
        entries: Vec<(BlockHash, Vec<TxMerkleNode>)>,
    ) -> Result<(), StoreError> {
        self.store_handle
            .add_header_template_merkle_branches(entries)
            .await
    }

    /// The coinbase merkle branch stored for a share, empty when none is
    /// stored.
    pub fn get_template_merkle_branches(
        &self,
        blockhash: &BlockHash,
    ) -> Result<Vec<TxMerkleNode>, StoreError> {
        self.store_handle
            .store()
            .get_template_merkle_branches(blockhash)
    }

    /// Add a block to the candidate chain and promote candidates to confirmed.
    ///
    /// Combines organise_header (which places the block on the candidate
    /// chain) with organise_block (which promotes qualifying candidates to
    /// confirmed). The two steps run as separate write batches because
    /// organise_block reads the candidate state that organise_header just
    /// wrote, and a plain WriteBatch is opaque to reads against the DB.
    /// A crash between the two commits leaves a lingering candidate which
    /// the next promote_block call will pick up.
    ///
    /// Returns the new chain height, which can be higher than the
    /// height of the `header`
    pub async fn promote_block(&self, header: ShareHeader) -> Result<Option<u32>, StoreError> {
        if self.is_deep_split_stopped() {
            return Ok(None);
        }
        let blockhash = header.block_hash();
        let uncle_count = header.uncles.len();
        let difficulty = header.get_difficulty(self.network);
        self.organise_header(header).await?;
        let height = self.organise_block().await?;
        if let Some(confirmed_height) = height {
            info!(
                "Promoted block {blockhash} to confirmed height {confirmed_height}: diff={difficulty}"
            );
            if uncle_count > 0 {
                info!("Confirmed block {blockhash} references {uncle_count} uncle(s)");
            }
        }
        Ok(height)
    }

    /// Add a PPLNS share for accounting.
    pub async fn add_pplns_share(&self, pplns_share: SimplePplnsShare) -> Result<(), StoreError> {
        self.store_handle.add_pplns_share(pplns_share).await
    }

    /// Add a user.
    pub async fn add_user(&self, btcaddress: String) -> Result<u64, StoreError> {
        self.store_handle.add_user(btcaddress).await
    }

    /// Check if a block is on the confirmed chain or is an uncle of a confirmed block.
    ///
    /// Returns true when the block's metadata status is Confirmed, or when
    /// any nephew that references this block as an uncle is itself confirmed.
    pub fn is_confirmed_or_confirmed_uncle(&self, blockhash: &BlockHash) -> bool {
        if self.store_handle.store().is_confirmed(blockhash) {
            return true;
        }
        if let Some(nephews) = self.store_handle.store().get_nephews(blockhash) {
            return nephews
                .iter()
                .any(|nephew| self.store_handle.store().is_confirmed(nephew));
        }
        false
    }

    /// Get bitcoin addresses for user IDs
    pub fn get_btcaddresses_for_user_ids(
        &self,
        user_ids: &[u64],
    ) -> Result<Vec<(u64, String)>, StoreError> {
        self.store_handle.get_btcaddresses_for_user_ids(user_ids)
    }
}

// Mock for ChainStoreHandle using mockall
// This allows tests to create specific scenarios without real storage
// Use with #[mockall_double::double] to swap real type for mock in tests
#[cfg(test)]
mockall::mock! {
    pub ChainStoreHandle {
        pub fn is_candidate(&self, blockhash: &BlockHash) -> bool;
        pub fn get_block_metadata(&self, hash: &BlockHash) -> Result<BlockMetadata, StoreError>;
        pub fn get_block_metadata_batch(&self, blockhashes: &[BlockHash]) -> Result<Vec<(BlockHash, BlockMetadata)>, StoreError>;
        pub fn get_uncle_infos(&self, uncle_hashes: &[BlockHash]) -> Vec<UncleInfo>;
        pub fn has_status(&self, hash: &BlockHash, status: Status) -> bool;
        pub fn is_block_confirmed(&self, hash: &BlockHash) -> bool;
        pub fn get_blockhashes_for_height(&self, height: u32) -> Vec<BlockHash>;
        pub fn network(&self) -> bitcoin::Network;
        pub fn get_all_prevouts(&self, transaction: &bitcoin::Transaction) -> Result<Vec<(usize, bitcoin::TxOut)>, StoreError>;
        pub fn check_prevouts(&self, outpoints: &[bitcoin::OutPoint], spending_height: u32, min_coinbase_root_height: u32, coinbase_maturity: usize) -> Result<PrevoutCheck, StoreError>;
        pub fn all_block_and_uncle_data_available(&self, blockhashes: &[BlockHash], prune_height: u32) -> Result<bool, StoreError>;
        pub fn get_output(&self, txid: &bitcoin::Txid, vout: u32) -> Result<bitcoin::TxOut, StoreError>;
        pub fn get_output_with_origin(&self, outpoint: &bitcoin::OutPoint) -> Result<(bitcoin::TxOut, OutputOrigin), StoreError>;
        pub fn is_any_prevout_spent(&self, outpoints: &[bitcoin::OutPoint]) -> Result<bool, StoreError>;
        pub fn are_all_txids_confirmed(&self, txids: &[bitcoin::Txid]) -> Result<bool, StoreError>;
        pub fn get_share_transactions(&self, share_hash: &BlockHash) -> Result<Vec<ShareTransaction>, StoreError>;
        pub fn get_tx_with_output_origins(&self, txid: &bitcoin::Txid) -> Result<(bitcoin::Transaction, Vec<OutputOrigin>), StoreError>;
        pub fn get_confirmed_block_for_txid(&self, txid: &bitcoin::Txid) -> Result<Option<(BlockHash, u32)>, StoreError>;
        pub fn get_script_history(&self, scripthash: &ScriptHash, start_height: u32, max_rows: usize) -> Result<ScriptHistoryPage, StoreError>;
        pub fn share_block_exists(&self, blockhash: &BlockHash) -> bool;
        pub fn first_existing_share_header(&self, blockhashes: &[BlockHash]) -> Option<BlockHash>;
        pub fn get_share(&self, share_hash: &BlockHash) -> Option<ShareBlock>;
        pub fn get_share_coinbase_tag(&self, share_hash: &BlockHash) -> Result<Option<String>, StoreError>;
        pub fn get_shares_at_height(&self, height: u32) -> Result<HashMap<BlockHash, ShareBlock>, StoreError>;
        pub fn get_weak_summaries(&self, share_hashes: &[BlockHash]) -> Result<HashMap<BlockHash, WeakSummary>, StoreError>;
        pub fn get_share_headers(&self, share_hashes: &[BlockHash]) -> Result<Vec<(BlockHash, ShareHeader)>, StoreError>;
        pub fn get_share_header(&self, share_hash: &BlockHash) -> Result<ShareHeader, StoreError>;
        pub fn work_since_last_block(&self) -> Result<f64, StoreError>;
        pub fn get_found_blocks(&self) -> Result<Vec<FoundBlock>, StoreError>;
        pub fn get_latest_found_blocks(&self, limit: usize, scan_limit: usize) -> Result<LatestFoundBlocks, StoreError>;
        pub fn get_accepted_found_block_by_blockhash(&self, bitcoin_blockhash: &BlockHash) -> Result<Option<FoundBlock>, StoreError>;
        pub fn get_accepted_found_block_share_hashes(&self, share_hashes: &[BlockHash]) -> Result<Vec<BlockHash>, StoreError>;
        pub fn get_found_blocks_page(&self, skip: usize, limit: usize) -> Result<Vec<FoundBlock>, StoreError>;
        pub fn get_found_blocks_since(&self, oldest_time: u32) -> Result<Vec<FoundBlock>, StoreError>;
        pub fn get_candidate_found_blocks(&self) -> Result<Vec<FoundBlock>, StoreError>;
        pub fn get_orphaned_found_blocks(&self) -> Result<Vec<FoundBlock>, StoreError>;
        pub fn get_latest_accepted_and_orphaned_found_blocks(&self, limit: usize) -> Result<Vec<(FoundBlock, FoundBlockStatus)>, StoreError>;
        pub fn has_found_block(&self, bitcoin_height: u64, bitcoin_blockhash: &BlockHash) -> Result<bool, StoreError>;
        pub fn get_bch_header(&self, block_hash: &BlockHash) -> Result<Option<KnownBchHeader>, StoreError>;
        pub fn chain_difficulty_for_prev(&self, prev: &BlockHash) -> Option<f64>;
        pub async fn add_bch_headers(&self, headers: Vec<KnownBchHeader>) -> Result<(), StoreError>;
        pub fn get_bch_best_hash(&self, height: u32) -> Result<Option<BlockHash>, StoreError>;
        pub fn get_bch_best_tip(&self) -> Result<Option<u32>, StoreError>;
        pub fn carried_bch_headers(&self, shares: &[ShareHeader], weak_shares: &[WeakShare], room: usize) -> Vec<bitcoin::block::Header>;
        pub async fn set_bch_best_chain(&self, updates: Vec<(u32, BlockHash)>, tip_height: u32) -> Result<(), StoreError>;
        pub async fn record_accepted_found_block(&self, found_block: FoundBlock) -> Result<bool, StoreError>;
        pub async fn record_orphaned_found_block(&self, found_block: FoundBlock) -> Result<bool, StoreError>;
        pub async fn restore_orphaned_found_block(&self, found_block: FoundBlock) -> Result<bool, StoreError>;
        pub async fn record_lost_found_block(&self, found_block: FoundBlock) -> Result<bool, StoreError>;
        pub async fn set_accepted_found_block_effort(&self, bitcoin_blockhash: BlockHash, snapshot: EffortSnapshot) -> Result<(), StoreError>;
        pub async fn record_mined_payload(&self, mined: MinedPayload) -> Result<(), StoreError>;
        pub fn get_pool_income(&self, latest: usize) -> Result<PoolIncome, StoreError>;
        pub fn get_payout_trees(&self) -> Result<Vec<StoredPayoutTree>, StoreError>;
        pub fn get_payout_tree(&self, coinbase_txid: &Txid) -> Result<Option<StoredPayoutTree>, StoreError>;
        pub fn get_headers_for_locator(&self, block_hashes: &[BlockHash], stop_block_hash: &BlockHash, limit: usize) -> Result<Vec<ShareHeader>, StoreError>;
        pub fn get_headers_after(&self, locator: &[BlockHash], resume_after: Option<BlockHash>, stop_block_hash: &BlockHash, limit: usize) -> Result<Vec<ShareHeader>, StoreError>;
        pub fn get_blockhashes_for_locator(&self, locator: &[BlockHash], stop_block_hash: &BlockHash, max_blockhashes: usize) -> Result<Vec<BlockHash>, StoreError>;
        pub fn get_tip_height(&self) -> Result<Option<u32>, StoreError>;
        pub fn get_candidate_tip_height(&self) -> Result<Option<u32>, StoreError>;
        pub fn build_locator(&self, depth: u32) -> Result<Vec<BlockHash>, StoreError>;
        pub fn get_chain_tip(&self) -> Result<BlockHash, StoreError>;
        pub fn get_chain_tip_header(&self) -> Result<ShareHeader, StoreError>;
        pub fn get_candidate_tip_header(&self) -> Result<ShareHeader, StoreError>;
        pub fn is_current(&self) -> bool;
        pub fn are_headers_current(&self) -> Result<bool, StoreError>;
        pub fn is_deep_split_stopped(&self) -> bool;
        pub fn header_sync_refusal(&self, blockhashes: &[BlockHash], candidate_changed: bool) -> HeaderSyncRefusal;
        pub fn get_mining_base(&self) -> Result<MiningBase, StoreError>;
        pub fn is_share_recent(&self, share_hash: &BlockHash) -> bool;
        pub fn is_beyond_uncle_depth_of_mining_base(&self, parent: &BlockHash) -> Result<bool, StoreError>;
        pub fn get_mining_base_and_uncles(&self) -> Result<(BlockHash, Vec<BlockHash>), StoreError>;
        pub fn get_asert_parent(&self, share_hash: &BlockHash) -> Result<AsertParent, StoreError>;
        pub fn get_genesis_blockhash(&self) -> Option<BlockHash>;
        pub fn get_genesis_header(&self) -> Result<ShareHeader, StoreError>;
        pub fn get_children_blockhashes(&self, blockhash: &BlockHash) -> Result<Option<Vec<BlockHash>>, StoreError>;
        pub fn get_nephews(&self, uncle: &BlockHash) -> Option<Vec<BlockHash>>;
        pub fn get_confirmed_headers_in_range(&self, from_height: u32, to_height: u32) -> Result<Vec<ConfirmedHeaderResult>, StoreError>;
        pub fn tally_share_version_votes(&self, parent: &BlockHash, parent_height: u32) -> Result<VersionTally, StoreError>;
        pub fn get_share_dag(&self, from_height: u32, to_height: u32) -> Result<ShareDag, StoreError>;
        pub fn get_missing_blockhashes(&self, blockhashes: &[BlockHash]) -> Vec<BlockHash>;
        pub fn get_candidate_blocks_missing_data(&self, fork_height: Option<u32>) -> Result<Vec<BlockHash>, StoreError>;
        pub fn get_candidate_blocks_needing_validation(&self, from_height: u32, limit: usize) -> Result<Vec<BlockHash>, StoreError>;
        pub fn get_candidate_at_height(&self, height: u32) -> Result<BlockHash, StoreError>;
        pub fn find_fork_point_height(&self, blockhash: &BlockHash) -> Result<Option<u32>, StoreError>;
        pub fn get_depth(&self, blockhash: &BlockHash) -> Option<usize>;
        pub fn get_pplns_shares_filtered(&self, limit: Option<usize>, start_time: Option<u64>, end_time: Option<u64>) -> Vec<SimplePplnsShare>;
        pub fn get_confirmed_at_height(&self, height: u32) -> Result<BlockHash, StoreError>;
        pub fn get_current_target(&self) -> Result<u32, StoreError>;
        pub fn is_confirmed(&self, share: &ShareBlock) -> bool;
        pub fn is_confirmed_or_confirmed_uncle(&self, blockhash: &BlockHash) -> bool;
        pub fn get_btcaddresses_for_user_ids(&self, user_ids: &[u64]) -> Result<Vec<(u64, String)>, StoreError>;
        pub async fn init_or_setup_genesis(&self, genesis_block: ShareBlock) -> Result<(), StoreError>;
        pub async fn init_for_mode(&self, genesis_block: ShareBlock, mode: PoolMode) -> Result<(), StoreError>;
        pub async fn organise_header(&self, header: ShareHeader) -> Result<Option<u32>, StoreError>;
        pub async fn organise_block(&self) -> Result<Option<u32>, StoreError>;
        pub async fn mark_invalid(&self, blockhash: BlockHash) -> Result<(), StoreError>;
        pub async fn mark_block_valid(&self, blockhash: BlockHash) -> Result<(), StoreError>;
        pub fn find_prune_start(&self, target: u32) -> Result<u32, StoreError>;
        pub async fn prune_block_bodies(&self, from: u32, target: u32) -> Result<PruneStats, StoreError>;
        pub async fn prune_block_bodies_if_due(&self, next_prune_start: &mut Option<u32>) -> Result<(), StoreError>;
        pub async fn prune_weak_shares(&self, from: u32, target: u32) -> Result<usize, StoreError>;
        pub async fn prune_weak_shares_if_due(&self, next_weak_prune_start: &mut Option<u32>) -> Result<(), StoreError>;
        pub async fn add_header_template_merkle_branches(&self, entries: Vec<(BlockHash, Vec<TxMerkleNode>)>) -> Result<(), StoreError>;
        pub fn get_template_merkle_branches(&self, blockhash: &BlockHash) -> Result<Vec<TxMerkleNode>, StoreError>;
        pub async fn promote_block(&self, header: ShareHeader) -> Result<Option<u32>, StoreError>;
        pub async fn add_share_block(&self, share: ShareBlock) -> Result<(), StoreError>;
        pub async fn add_share_block_and_organise_header(&self, share: ShareBlock) -> Result<Option<u32>, StoreError>;
        pub async fn add_pplns_share(&self, pplns_share: SimplePplnsShare) -> Result<(), StoreError>;
        pub async fn put_payout_tree(&self, tree: StoredPayoutTree) -> Result<(), StoreError>;
        pub async fn mark_payout_tree_executed(&self, coinbase_txid: Txid) -> Result<(), StoreError>;
        pub async fn record_unknown_payout_tree_tip(&self, coinbase_txid: Txid, bitcoin_tip: BlockHash) -> Result<bool, StoreError>;
        pub async fn add_user(&self, btcaddress: String) -> Result<u64, StoreError>;
    }

    impl Clone for ChainStoreHandle {
        fn clone(&self) -> Self;
    }
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod version_vote_tests;
