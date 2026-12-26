// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Store writer for serialized database writes.
//!
//! This module provides a dedicated thread for processing all Store write
//! operations sequentially. Reads are direct via Arc<Store>, while writes
//! go through a channel to ensure serialization.
//!
//! The StoreWriter runs on a dedicated OS thread (via `spawn_blocking`) to
//! ensure RocksDB write stalls don't block tokio's async worker threads.

mod handle;

pub use handle::StoreHandle;

use crate::accounting::payout::simple_pplns::SimplePplnsShare;
use crate::shares::bch_headers::KnownBchHeader;
use crate::shares::share_block::{ShareBlock, ShareHeader};
use crate::store::Store;
use crate::store::found_block::{EffortSnapshot, FoundBlock};
use crate::store::hashrate_samples::HashrateSample;
use crate::store::mined_payload::MinedPayload;
use crate::store::payout_tree::StoredPayoutTree;
use crate::store::prune_blocks::PruneStats;
use bitcoin::{BlockHash, TxMerkleNode, Txid};
use std::error::Error;
use std::fmt;
use std::sync::Arc;
use std::sync::mpsc;
use tokio::sync::oneshot;
use tracing::{debug, info};

/// Error type for store operations
#[derive(Debug, Clone)]
pub enum StoreError {
    /// Database error
    Database(String),
    /// Bitcoin encoding/decoding serialization error error when handling data
    Serialization(String),
    /// Channel closed
    ChannelClosed,
    /// Item not found
    NotFound(String),
    /// A block metadata state transition was requested that violates an
    /// invariant (for example marking a Pending or Invalid block BlockValid).
    InvalidStatusTransition(String),
    /// The store was built on a different share chain than this node is
    /// compiled for. Raised at startup so a stale store is never mixed
    /// with a new chain.
    GenesisMismatch(String),
    /// A block body below the prune target was offered for storage. Its
    /// body would be deleted again, so it is refused.
    BelowPruneHeight(BlockHash),
    /// The store was written in another format than this build's
    /// (`STORE_FORMAT_VERSION`). Raised at startup; the operator must
    /// delete the store and resync.
    OutdatedStore(String),
    /// The column families of a store on disk differ from the ones this
    /// build uses. Raised by a read-only open, which opens exactly the
    /// column families this build uses and so cannot leave one out.
    ColumnFamilyMismatch(String),
    /// A transaction after index 0 is coinbase-shaped. Storing it would
    /// overwrite the outputs of a coinbase with the same txid, so the
    /// transactions are refused.
    CoinbaseAfterIndexZero { txid: Txid, position: usize },
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StoreError::Database(msg) => write!(f, "Database error: {msg}"),
            StoreError::ChannelClosed => write!(f, "Channel closed"),
            StoreError::NotFound(msg) => write!(f, "Not found: {msg}"),
            StoreError::Serialization(msg) => write!(f, "Bitcoin en/decoding error: {msg}"),
            StoreError::InvalidStatusTransition(msg) => {
                write!(f, "Invalid status transition: {msg}")
            }
            StoreError::GenesisMismatch(msg) => write!(f, "Genesis mismatch: {msg}"),
            StoreError::BelowPruneHeight(blockhash) => {
                write!(f, "Block {blockhash} is below the prune target")
            }
            StoreError::OutdatedStore(msg) => write!(f, "Outdated store: {msg}"),
            StoreError::ColumnFamilyMismatch(msg) => write!(f, "Column family mismatch: {msg}"),
            StoreError::CoinbaseAfterIndexZero { txid, position } => write!(
                f,
                "Transaction {txid} at index {position} is a coinbase; only index 0 may be"
            ),
        }
    }
}

impl Error for StoreError {}

impl From<rocksdb::Error> for StoreError {
    fn from(e: rocksdb::Error) -> Self {
        StoreError::Database(format!("{e:?}"))
    }
}

impl From<bitcoin::io::Error> for StoreError {
    fn from(e: bitcoin::io::Error) -> Self {
        StoreError::Serialization(format!("{e:?}"))
    }
}

impl From<bitcoin::consensus::encode::Error> for StoreError {
    fn from(e: bitcoin::consensus::encode::Error) -> Self {
        StoreError::Serialization(format!("{e:?}"))
    }
}

/// Commands for write operations on the Store.
///
/// Each command that needs a response includes a oneshot sender.
/// Fire-and-forget commands don't need responses.
#[derive(Debug)]
pub enum WriteCommand {
    /// Add a share to the store
    AddShareBlock {
        share: ShareBlock,
        reply: oneshot::Sender<Result<(), StoreError>>,
    },

    /// Atomically add a share block and organise its header into the
    /// candidate chain in a single RocksDB write batch. Used by the
    /// block receiver so a crash cannot leave the share persisted but
    /// not organised.
    AddShareBlockAndOrganiseHeader {
        share: ShareBlock,
        reply: oneshot::Sender<Result<Option<u32>, StoreError>>,
    },

    /// Setup genesis block
    SetupGenesis {
        genesis: ShareBlock,
        reply: oneshot::Sender<Result<(), StoreError>>,
    },

    /// Initialise chain state from store
    InitChainStateFromStore {
        genesis_hash: BlockHash,
        reply: oneshot::Sender<Result<(), StoreError>>,
    },

    /// Add a user
    AddUser {
        btcaddress: String,
        reply: oneshot::Sender<Result<u64, StoreError>>,
    },

    /// Add a PPLNS share
    AddPplnsShare {
        pplns_share: SimplePplnsShare,
        reply: oneshot::Sender<Result<(), StoreError>>,
    },

    /// Add Bitcoin Cash headers this node now knows.
    AddBchHeaders {
        headers: Vec<KnownBchHeader>,
        reply: oneshot::Sender<Result<(), StoreError>>,
    },
    /// Point heights of the BCH best-chain index at new blocks and set its
    /// tip, dropping heights above the tip.
    SetBchBestChain {
        updates: Vec<(u32, BlockHash)>,
        tip_height: u32,
        reply: oneshot::Sender<Result<(), StoreError>>,
    },
    /// Record a block whose BCHN acceptance the caller has verified.
    RecordAcceptedFoundBlock {
        found_block: FoundBlock,
        reply: oneshot::Sender<Result<bool, StoreError>>,
    },

    /// Move an accepted block BCHN's best chain no longer holds to the
    /// orphaned blocks.
    RecordOrphanedFoundBlock {
        found_block: FoundBlock,
        reply: oneshot::Sender<Result<bool, StoreError>>,
    },

    /// Move an orphaned block BCHN's best chain holds again back to the
    /// accepted blocks.
    RestoreOrphanedFoundBlock {
        found_block: FoundBlock,
        reply: oneshot::Sender<Result<bool, StoreError>>,
    },

    /// Record a candidate whose height BCHN has finalized under another
    /// block, so it is no longer a candidate.
    RecordLostFoundBlock {
        found_block: FoundBlock,
        reply: oneshot::Sender<Result<bool, StoreError>>,
    },

    /// Keep the effort snapshot a find took when it reset the block effort
    /// metric, written after the accepted block it annotates.
    SetAcceptedFoundBlockEffort {
        bitcoin_blockhash: BlockHash,
        snapshot: EffortSnapshot,
        reply: oneshot::Sender<Result<(), StoreError>>,
    },

    /// Keep that a block on the active chain mined an out-of-band payload.
    RecordMinedPayload {
        mined: MinedPayload,
        reply: oneshot::Sender<Result<(), StoreError>>,
    },

    /// Keep a found block's payout tree (idempotent).
    PutPayoutTree {
        tree: Box<StoredPayoutTree>,
        reply: oneshot::Sender<Result<(), StoreError>>,
    },

    /// Mark a kept payout tree executed.
    MarkPayoutTreeExecuted {
        coinbase_txid: Txid,
        reply: oneshot::Sender<Result<(), StoreError>>,
    },

    /// Count an unknown block on a new BCH tip, expiring its payout record.
    RecordUnknownPayoutTreeTip {
        coinbase_txid: Txid,
        bitcoin_tip: BlockHash,
        reply: oneshot::Sender<Result<bool, StoreError>>,
    },

    /// Set genesis block hash (fire-and-forget)
    SetGenesisBlockHash { hash: BlockHash },

    /// Record one hashrate sample (fire-and-forget; the sampler never waits).
    AddHashrateSample { sample: HashrateSample },

    /// Delete hashrate samples with timestamps before `before_secs`
    /// (fire-and-forget).
    EvictHashrateSamplesBefore { before_secs: u64 },

    /// Organise a header into the candidate chain.
    /// Returns the new candidate height.
    OrganiseHeader {
        header: ShareHeader,
        reply: oneshot::Sender<Result<Option<u32>, StoreError>>,
    },

    /// Promote candidates to confirmed.
    /// Returns the confirmed chain height after organising, if changed.
    /// Prefers the candidate chain order. Falls back to any child of
    /// the confirmed tip with full block and uncle data when no
    /// candidate blocks can be promoted.
    OrganiseBlock {
        reply: oneshot::Sender<Result<Option<u32>, StoreError>>,
    },

    /// Mark a block Invalid so it is never promoted to confirmed. Used
    /// when chain-context validation fails.
    MarkInvalid {
        blockhash: BlockHash,
        reply: oneshot::Sender<Result<(), StoreError>>,
    },

    /// Mark a block BlockValid after it passes chain-context validation.
    MarkBlockValid {
        blockhash: BlockHash,
        reply: oneshot::Sender<Result<(), StoreError>>,
    },

    /// Store the coinbase merkle branches of a batch of synced headers, so
    /// headers held without their bodies can be served on with their proofs.
    AddHeaderTemplateMerkleBranches {
        entries: Vec<(BlockHash, Vec<TxMerkleNode>)>,
        reply: oneshot::Sender<Result<(), StoreError>>,
    },

    /// Delete the block bodies at heights `[from, to)` in one batch.
    PruneBlockBodiesChunk {
        from: u32,
        to: u32,
        reply: oneshot::Sender<Result<PruneStats, StoreError>>,
    },

    /// Delete the whole weak shares at heights `[from, to)` in one batch,
    /// keeping their leaf root and summary.
    PruneWeakSharesChunk {
        from: u32,
        to: u32,
        reply: oneshot::Sender<Result<usize, StoreError>>,
    },
}

/// Sender type for write commands (std::sync::mpsc for sync StoreWriter)
pub type WriteSender = mpsc::Sender<WriteCommand>;

/// Receiver type for write commands (std::sync::mpsc for sync StoreWriter)
pub type WriteReceiver = mpsc::Receiver<WriteCommand>;

/// Create a new write channel (unbounded std::sync::mpsc)
pub fn write_channel() -> (WriteSender, WriteReceiver) {
    mpsc::channel()
}

/// Store writer that processes write commands sequentially.
///
/// This ensures all writes to RocksDB are serialized, avoiding
/// concurrent write conflicts while allowing direct reads.
///
/// Runs on a dedicated OS thread via `tokio::task::spawn_blocking`
/// to prevent RocksDB write stalls from blocking tokio workers.
pub struct StoreWriter {
    store: Arc<Store>,
    command_rx: WriteReceiver,
}

impl StoreWriter {
    /// Create a new store writer
    pub fn new(store: Arc<Store>, command_rx: WriteReceiver) -> Self {
        Self { store, command_rx }
    }

    /// Run the writer event loop until the channel is closed.
    ///
    /// This is a blocking function - spawn with `tokio::task::spawn_blocking`.
    pub fn run(self) {
        info!("Store writer started on dedicated thread");

        while let Ok(cmd) = self.command_rx.recv() {
            self.handle_command(cmd);
        }

        info!("Store writer stopped - channel closed");
    }

    /// Handle a single write command
    fn handle_command(&self, cmd: WriteCommand) {
        match cmd {
            WriteCommand::AddShareBlock { share, reply } => {
                debug!("Writing share: {:?}", share.block_hash());
                let mut batch = Store::get_write_batch();
                let result = self
                    .store
                    .add_share_block(&share, &mut batch)
                    .and_then(|_| self.store.commit_batch(batch).map_err(StoreError::from));
                let _ = reply.send(result);
            }

            WriteCommand::AddShareBlockAndOrganiseHeader { share, reply } => {
                debug!(
                    "Writing share and organising header atomically: {:?}",
                    share.block_hash()
                );
                let mut batch = Store::get_write_batch();
                let result = self
                    .store
                    .add_share_block(&share, &mut batch)
                    .and_then(|_| self.store.organise_header(&share.header, &mut batch))
                    .and_then(|organise_result| {
                        self.store.commit_batch(batch).map_err(StoreError::from)?;
                        Ok(organise_result)
                    });
                let _ = reply.send(result);
            }

            WriteCommand::SetupGenesis { genesis, reply } => {
                debug!("Setting up genesis: {:?}", genesis.block_hash());
                let mut batch = Store::get_write_batch();
                let result = self
                    .store
                    .setup_genesis(&genesis, &mut batch)
                    .and_then(|_| self.store.commit_batch(batch).map_err(StoreError::from));
                let _ = reply.send(result);
            }

            WriteCommand::InitChainStateFromStore {
                genesis_hash,
                reply,
            } => {
                debug!("Initializing chain state from store");
                let result = self.store.init_chain_state_from_store(genesis_hash);
                let _ = reply.send(result);
            }

            WriteCommand::AddUser { btcaddress, reply } => {
                debug!("Adding user: {}", btcaddress);
                let result = self.store.add_user(btcaddress);
                let _ = reply.send(result);
            }

            WriteCommand::AddPplnsShare { pplns_share, reply } => {
                debug!("Adding PPLNS share for user: {}", pplns_share.user_id);
                let result = self.store.add_pplns_share(pplns_share);
                let _ = reply.send(result);
            }

            WriteCommand::PutPayoutTree { tree, reply } => {
                debug!("Keeping the payout tree of coinbase {}", tree.coinbase_txid);
                let result = self.store.put_payout_tree(&tree);
                let _ = reply.send(result);
            }

            WriteCommand::AddBchHeaders { headers, reply } => {
                let result = self.store.add_bch_headers(&headers);
                let _ = reply.send(result);
            }
            WriteCommand::SetBchBestChain {
                updates,
                tip_height,
                reply,
            } => {
                let result = self.store.set_bch_best_chain(&updates, tip_height);
                let _ = reply.send(result);
            }
            WriteCommand::RecordAcceptedFoundBlock { found_block, reply } => {
                let result = self.store.record_accepted_found_block(&found_block);
                let _ = reply.send(result);
            }
            WriteCommand::RecordOrphanedFoundBlock { found_block, reply } => {
                let result = self.store.record_orphaned_found_block(&found_block);
                let _ = reply.send(result);
            }
            WriteCommand::RestoreOrphanedFoundBlock { found_block, reply } => {
                let result = self.store.restore_orphaned_found_block(&found_block);
                let _ = reply.send(result);
            }
            WriteCommand::RecordLostFoundBlock { found_block, reply } => {
                let result = self.store.record_lost_found_block(&found_block);
                let _ = reply.send(result);
            }

            WriteCommand::SetAcceptedFoundBlockEffort {
                bitcoin_blockhash,
                snapshot,
                reply,
            } => {
                let result = self
                    .store
                    .set_accepted_found_block_effort(&bitcoin_blockhash, snapshot);
                let _ = reply.send(result);
            }

            WriteCommand::RecordMinedPayload { mined, reply } => {
                let result = self.store.record_mined_payload(&mined);
                let _ = reply.send(result);
            }

            WriteCommand::MarkPayoutTreeExecuted {
                coinbase_txid,
                reply,
            } => {
                let result = self.store.mark_payout_tree_executed(&coinbase_txid);
                let _ = reply.send(result);
            }

            WriteCommand::RecordUnknownPayoutTreeTip {
                coinbase_txid,
                bitcoin_tip,
                reply,
            } => {
                let result = self
                    .store
                    .record_unknown_payout_tree_tip(&coinbase_txid, bitcoin_tip);
                let _ = reply.send(result);
            }

            // Fire-and-forget commands (in-memory state updates)
            WriteCommand::SetGenesisBlockHash { hash } => {
                self.store.set_genesis_blockhash(hash);
            }

            WriteCommand::AddHashrateSample { sample } => {
                if let Err(error) = self.store.add_hashrate_sample(&sample) {
                    debug!(
                        "Failed to record hashrate sample at {}: {error}",
                        sample.time
                    );
                }
            }

            WriteCommand::EvictHashrateSamplesBefore { before_secs } => {
                if let Err(error) = self.store.evict_hashrate_samples_before(before_secs) {
                    debug!("Failed to evict hashrate samples before {before_secs}: {error}");
                }
            }

            WriteCommand::OrganiseHeader { header, reply } => {
                let mut batch = Store::get_write_batch();
                let result = self
                    .store
                    .organise_header(&header, &mut batch)
                    .and_then(|result| {
                        self.store.commit_batch(batch).map_err(StoreError::from)?;
                        Ok(result)
                    });
                let _ = reply.send(result);
            }

            WriteCommand::OrganiseBlock { reply } => {
                let mut batch = Store::get_write_batch();
                let result = self.store.organise_block(&mut batch).and_then(|height| {
                    self.store.commit_batch(batch).map_err(StoreError::from)?;
                    Ok(height)
                });
                let _ = reply.send(result);
            }
            WriteCommand::MarkInvalid { blockhash, reply } => {
                let mut batch = Store::get_write_batch();
                let result = self
                    .store
                    .mark_invalid(&blockhash, None, &mut batch)
                    .and_then(|_| self.store.commit_batch(batch).map_err(StoreError::from));
                let _ = reply.send(result);
            }
            WriteCommand::MarkBlockValid { blockhash, reply } => {
                let mut batch = Store::get_write_batch();
                let result = self
                    .store
                    .mark_block_valid(&blockhash, &mut batch)
                    .and_then(|upgraded| {
                        self.store.commit_batch(batch).map_err(StoreError::from)?;
                        Ok(upgraded)
                    });
                let _ = reply.send(result);
            }
            WriteCommand::AddHeaderTemplateMerkleBranches { entries, reply } => {
                let mut batch = Store::get_write_batch();
                let result = self
                    .store
                    .add_header_template_merkle_branches(&entries, &mut batch)
                    .and_then(|()| self.store.commit_batch(batch).map_err(StoreError::from));
                let _ = reply.send(result);
            }
            WriteCommand::PruneBlockBodiesChunk { from, to, reply } => {
                let mut batch = Store::get_write_batch();
                let result = self
                    .store
                    .prune_block_bodies_chunk(from, to, &mut batch)
                    .and_then(|stats| {
                        self.store.commit_batch(batch).map_err(StoreError::from)?;
                        Ok(stats)
                    });
                let _ = reply.send(result);
            }
            WriteCommand::PruneWeakSharesChunk { from, to, reply } => {
                let mut batch = Store::get_write_batch();
                let result = self
                    .store
                    .prune_weak_shares_chunk(from, to, &mut batch)
                    .and_then(|pruned| {
                        self.store.commit_batch(batch).map_err(StoreError::from)?;
                        Ok(pruned)
                    });
                let _ = reply.send(result);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_store_error_display() {
        let err = StoreError::Database("test error".to_string());
        assert_eq!(format!("{err}"), "Database error: test error");

        let err = StoreError::ChannelClosed;
        assert_eq!(format!("{err}"), "Channel closed");

        let err = StoreError::NotFound("block".to_string());
        assert_eq!(format!("{err}"), "Not found: block");

        let err = StoreError::Serialization("bad data".to_string());
        assert_eq!(format!("{err}"), "Bitcoin en/decoding error: bad data");
    }
}
