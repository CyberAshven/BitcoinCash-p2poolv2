// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

mod needed_shares;

use crate::accounting::payout::sharechain_pplns::pplns_window::ChainDepths;
use crate::node::SwarmSend;
use crate::node::messages::Message;
use crate::node::p2p_message_handlers::senders::share_block::queue_share_block_broadcast;
use crate::node::request_response_handler::block_fetcher::{BlockFetcherEvent, BlockFetcherHandle};
use crate::node::trusted_share;
use crate::node::validation_worker::{ValidationEvent, ValidationSender};
use crate::shares::band::check_share_band;
#[cfg(test)]
#[mockall_double::double]
use crate::shares::chain::chain_store_handle::ChainStoreHandle;
#[cfg(not(test))]
use crate::shares::chain::chain_store_handle::ChainStoreHandle;
use crate::shares::share_block::{ShareBlock, is_terminal_blockhash};
use crate::shares::validation::{ShareValidator, stored_ancestor_times, stored_parent_band};
use crate::store::block_tx_metadata::Status;
use crate::store::prune_blocks::prune_height_for_tip;
use crate::store::writer::StoreError;
use bitcoin::BlockHash;
use libp2p::request_response::ResponseChannel;
use needed_shares::{MAX_NEEDED_SHARES, NeededShares};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::error::Error;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, error, info, warn};

/// Channel capacity for block receiver events.
const BLOCK_RECEIVER_CHANNEL_CAPACITY: usize = 8192;

/// Most blocks the pending buffer holds before it evicts the oldest.
///
/// Honest buffering is bounded by the block fetcher, 16 requests in flight
/// per peer, so the buffer holds a few hundred blocks at most during a sync.
pub const MAX_PENDING_BLOCKS: usize = 1_024;

/// Most bytes, by consensus encoding, the pending buffer holds before it
/// evicts the oldest: 32 MiB, at least 160 blocks of the largest Bitcoin
/// share (`BLOCK_TXS_SIZE_LIMIT`, 200 KiB, plus header and merkle branches),
/// more than one peer's 16 requests in flight, and at least 15 of the
/// largest Bitcoin Cash share (`BCH_SHARE_BODY_SIZE_LIMIT`, a 1,000,000-byte
/// coinbase and 200 KiB of share transactions, beside `WEAK_BYTES`, 960 KiB
/// of weak shares). Honest Bitcoin Cash shares are far smaller (about 35 KB
/// at 1,000 payees, and about 300 KB more carrying 320 weak shares), and a
/// block evicted early is fetched again.
pub const MAX_PENDING_BYTES: usize = 32 * 1024 * 1024;

/// How long a block may wait in the pending buffer for its ancestry. An
/// honest parent arrives within seconds; a block evicted while still on the
/// candidate chain is fetched again by the block fetcher's missing-data scan.
pub const PENDING_BLOCK_TTL: Duration = Duration::from_secs(600);

/// Initial capacity of the pending maps: a block fetcher round from a few
/// peers. They grow towards `MAX_PENDING_BLOCKS` only under load.
const INITIAL_PENDING_CAPACITY: usize = 64;

/// Bounds on the pending buffer: block count, bytes and age.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingLimits {
    /// Most blocks held.
    pub max_blocks: usize,
    /// Most bytes held, by consensus encoding.
    pub max_bytes: usize,
    /// Longest a block is held.
    pub max_age: Duration,
}

impl Default for PendingLimits {
    fn default() -> Self {
        Self {
            max_blocks: MAX_PENDING_BLOCKS,
            max_bytes: MAX_PENDING_BYTES,
            max_age: PENDING_BLOCK_TTL,
        }
    }
}

/// What the BlockReceiver did with a copy of a share block that passed the
/// arrival gates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceiveOutcome {
    /// Stored, buffered, already known, or dropped for a reason any copy of
    /// the block would be: its fetch is over.
    Settled,
    /// Dropped because this copy came with its weak shares pruned, which only
    /// a block below the payout depth may: a whole copy is still wanted.
    WeakSharesPruned,
}

/// Events sent to the BlockReceiver actor.
#[allow(clippy::large_enum_variant)]
pub enum BlockReceiverEvent {
    /// A new share block arrived from a peer, after passing DoS
    /// validation (validate_header_on_arrival) in handle_share_block.
    ShareBlockReceived {
        share_block: ShareBlock,
        result_tx: oneshot::Sender<Result<ReceiveOutcome, Box<dyn Error + Send + Sync>>>,
    },
    /// A check of a stored share, or the payout window, could not read these
    /// shares because this node has not stored them: ask peers for them.
    SharesMissing(Vec<BlockHash>),
}

pub type BlockReceiverHandle = mpsc::Sender<BlockReceiverEvent>;
pub type BlockReceiverReceiver = mpsc::Receiver<BlockReceiverEvent>;

/// Create a block receiver channel with bounded capacity.
pub fn create_block_receiver_channel() -> (BlockReceiverHandle, BlockReceiverReceiver) {
    mpsc::channel(BLOCK_RECEIVER_CHANNEL_CAPACITY)
}

/// Tell the block receiver, when there is one, which `shares` a check could not
/// read because this node has not stored them, if it names any.
///
/// Never waits for room in its channel. The block receiver waits for room in
/// the validation worker's, and that worker for room in the organise worker's,
/// so waiting here could stop all three. A report that finds no room is
/// dropped, and the next check that lacks the shares names them again.
pub(crate) fn report_missing_shares(
    block_receiver: Option<&BlockReceiverHandle>,
    shares: Vec<BlockHash>,
) {
    if !shares.is_empty()
        && let Some(block_receiver) = block_receiver
        && let Err(error) = block_receiver.try_send(BlockReceiverEvent::SharesMissing(shares))
    {
        debug!("Dropping a report of missing shares: {error}");
    }
}

/// A share block waiting in the pending set for its ancestors to reach
/// HeaderValid in the store.
struct PendingBlock {
    share_block: ShareBlock,
    /// Arrival order, the block's key in `BlockReceiver::arrival_order`.
    sequence: u64,
    /// When the block entered the buffer.
    received_at: Instant,
    /// The block's consensus-encoded size, counted in `pending_bytes`.
    size: usize,
}

/// Buffers incoming ShareBlocks until their direct parent and uncles are
/// at status HeaderValid (or better) in the store, then validates ASERT
/// difficulty, persists the block, relays it to peers and queues it for full
/// validation.
///
/// The relay comes before the body is validated, as BIP152's high-bandwidth
/// compact blocks are relayed before full validation: once the header check
/// passes (`validate_header_before_storing`, after the admission gate in
/// `handle_share_block`), the proof of work, the header fields and the body
/// bound to them are what every peer checks on receipt too. Each relayed
/// share costs a share's proof of work at the share chain's minimum
/// difficulty or more, so the relay is bounded as a share's is. Mining,
/// uncle selection and confirmation still wait for full validation
/// (`BlockValid`). See `should_relay` for which shares are relayed.
///
/// Each block is processed in isolation against its parent's metadata
/// from the store. When a block becomes ready and is committed, any
/// previously-buffered descendants whose ancestry is now complete are
/// driven to commit via an iterative descendant worklist.
///
/// The buffer is bounded (`PendingLimits`): at most `max_blocks` blocks and
/// `max_bytes` bytes, the oldest evicted first, and a block older than
/// `max_age` is dropped on the next event. Only a block whose parent and
/// uncles the node knows, by header or in the buffer, is buffered, and one
/// this node asked for because a stored block needs it
/// (`process_needed_share`); any other is dropped. A block naming a known
/// parent whose body never arrives costs a share's proof of work (the
/// admission gate checks the coinbase proof), but the mini chain's share
/// difficulty is low, so without the bounds a peer could grow the buffer
/// without limit. The bound is global rather than per peer: peer identities
/// are free, so a per-peer quota bounds one connection, not an attacker.
pub struct BlockReceiver {
    event_rx: BlockReceiverReceiver,
    /// Pending blocks indexed by their block hash.
    pending: HashMap<BlockHash, PendingBlock>,
    /// Pending blocks by arrival order, oldest first, for eviction and
    /// expiry.
    arrival_order: BTreeMap<u64, BlockHash>,
    /// Sequence number the next pending block gets.
    next_sequence: u64,
    /// Sum of the sizes of the pending blocks.
    pending_bytes: usize,
    /// Bounds on the pending buffer.
    limits: PendingLimits,
    /// Reverse index: ancestor_hash -> pending blocks that declared it
    /// as parent or uncle. Used to drive descendants when an ancestor
    /// reaches HeaderValid.
    descendants: HashMap<BlockHash, Vec<BlockHash>>,
    /// The shares asked for by hash because a stored block needs them.
    needed_shares: NeededShares,
    share_validator: Arc<dyn ShareValidator + Send + Sync>,
    chain_store_handle: ChainStoreHandle,
    block_fetcher_handle: BlockFetcherHandle,
    validation_tx: ValidationSender,
    /// Prune height from the last successful candidate tip read, used when
    /// the tip cannot be read.
    last_prune_height: u32,
    /// The chain's depths, which size the prune height.
    depths: ChainDepths,
    /// The node actor's swarm channel, which relays shares that pass the
    /// header check to peers. `None` relays nothing.
    relay_tx: Option<mpsc::Sender<SwarmSend<ResponseChannel<Message>>>>,
}

/// Size of a share block as the pending buffer counts it: its consensus
/// encoding (`ShareBlock::encoded_size`).
fn buffered_size(share_block: &ShareBlock) -> usize {
    share_block.encoded_size()
}

/// The ancestors a block names: its parent, unless it is the genesis
/// share, and its uncles.
fn named_ancestors(share_block: &ShareBlock) -> Vec<BlockHash> {
    let header = &share_block.header;
    let mut ancestors = Vec::with_capacity(1 + header.uncles.len());
    if !is_terminal_blockhash(&header.prev_share_blockhash) {
        ancestors.push(header.prev_share_blockhash);
    }
    ancestors.extend_from_slice(&header.uncles);
    ancestors
}

/// The parents of the weak shares a block carries whole, each once.
fn carried_weak_parents(share_block: &ShareBlock) -> Vec<BlockHash> {
    let mut parents: Vec<BlockHash> = share_block
        .weak_shares
        .iter()
        .map(|weak_share| weak_share.header.prev_share_blockhash)
        .collect();
    parents.sort_unstable();
    parents.dedup();
    parents
}

impl BlockReceiver {
    /// Create a new BlockReceiver actor.
    pub fn new(
        event_rx: BlockReceiverReceiver,
        share_validator: Arc<dyn ShareValidator + Send + Sync>,
        chain_store_handle: ChainStoreHandle,
        block_fetcher_handle: BlockFetcherHandle,
        validation_tx: ValidationSender,
    ) -> Self {
        Self {
            event_rx,
            pending: HashMap::with_capacity(INITIAL_PENDING_CAPACITY),
            arrival_order: BTreeMap::new(),
            next_sequence: 0,
            pending_bytes: 0,
            limits: PendingLimits::default(),
            descendants: HashMap::with_capacity(INITIAL_PENDING_CAPACITY),
            needed_shares: NeededShares::default(),
            share_validator,
            chain_store_handle,
            block_fetcher_handle,
            validation_tx,
            last_prune_height: 0,
            depths: ChainDepths::BITCOIN,
            relay_tx: None,
        }
    }

    /// Relay each share that passes the header check to peers through the
    /// node actor's `swarm_tx`, before its body is validated
    /// (`should_relay`). Without it the receiver relays nothing.
    pub fn with_relay(
        mut self,
        swarm_tx: mpsc::Sender<SwarmSend<ResponseChannel<Message>>>,
    ) -> Self {
        self.relay_tx = Some(swarm_tx);
        self
    }

    /// Size the prune height by `depths` (`ChainDepths::for_chain`);
    /// Bitcoin's until set.
    pub fn with_depths(mut self, depths: ChainDepths) -> Self {
        self.depths = depths;
        self
    }

    /// Use other bounds on the pending buffer than `PendingLimits::default`.
    pub fn with_pending_limits(mut self, limits: PendingLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Number of blocks currently in the pending set.
    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    /// Bytes the pending set holds, by consensus encoding.
    pub fn pending_bytes(&self) -> usize {
        self.pending_bytes
    }

    /// Add a block to the pending set, received at `received_at`.
    /// Updates the descendants index for parent and uncles, then evicts the
    /// oldest blocks while the set is over its bounds. A block larger than
    /// the whole byte bound is not buffered.
    fn add_to_pending(
        &mut self,
        block_hash: BlockHash,
        share_block: ShareBlock,
        received_at: Instant,
    ) {
        if self.pending.contains_key(&block_hash) {
            return;
        }
        let size = buffered_size(&share_block);
        if size > self.limits.max_bytes {
            debug!("Not buffering block {block_hash}: {size} bytes exceeds the pending buffer");
            return;
        }

        let parent_hash = share_block.header.prev_share_blockhash;
        if !is_terminal_blockhash(&parent_hash) {
            self.descendants
                .entry(parent_hash)
                .or_insert_with(|| Vec::with_capacity(2))
                .push(block_hash);
        }
        for uncle_hash in &share_block.header.uncles {
            self.descendants
                .entry(*uncle_hash)
                .or_insert_with(|| Vec::with_capacity(2))
                .push(block_hash);
        }

        let sequence = self.next_sequence;
        self.next_sequence += 1;
        self.arrival_order.insert(sequence, block_hash);
        self.pending_bytes += size;
        self.pending.insert(
            block_hash,
            PendingBlock {
                share_block,
                sequence,
                received_at,
                size,
            },
        );
        self.evict_overflow();
    }

    /// Evict the oldest pending blocks while the set holds more than
    /// `max_blocks` blocks or `max_bytes` bytes.
    ///
    /// Each pass pops one arrival entry, so the loop ends even if the two
    /// indexes ever disagreed.
    fn evict_overflow(&mut self) {
        while self.is_pending_over_limits()
            && let Some((_, oldest_hash)) = self.arrival_order.pop_first()
        {
            debug!("Evicting pending block {oldest_hash}: the pending buffer is full");
            self.remove_from_pending(&oldest_hash);
        }
    }

    /// Whether the pending set holds more than its block or byte bound.
    fn is_pending_over_limits(&self) -> bool {
        self.pending.len() > self.limits.max_blocks || self.pending_bytes > self.limits.max_bytes
    }

    /// Drop pending blocks that have waited longer than `max_age` at `now`.
    ///
    /// Blocks are checked oldest first, so the walk stops at the first block
    /// still within its age. Each pass pops one arrival entry, so the loop
    /// ends even if the two indexes ever disagreed.
    fn expire_pending(&mut self, now: Instant) {
        while let Some(expired_hash) = self.oldest_pending_expired_at(now) {
            debug!("Dropping pending block {expired_hash}: its ancestry did not arrive in time");
            self.arrival_order.pop_first();
            self.remove_from_pending(&expired_hash);
        }
    }

    /// The oldest arrival entry, if its block has waited longer than
    /// `max_age` at `now` or is no longer pending.
    fn oldest_pending_expired_at(&self, now: Instant) -> Option<BlockHash> {
        let (_, oldest_hash) = self.arrival_order.first_key_value()?;
        let expired = self.pending.get(oldest_hash).is_none_or(|oldest| {
            now.saturating_duration_since(oldest.received_at) > self.limits.max_age
        });
        expired.then_some(*oldest_hash)
    }

    /// Remove a block from the pending set and clean up its entries
    /// in the descendants index.
    fn remove_from_pending(&mut self, block_hash: &BlockHash) -> Option<ShareBlock> {
        let pending_block = self.pending.remove(block_hash)?;
        self.arrival_order.remove(&pending_block.sequence);
        self.pending_bytes -= pending_block.size;

        let parent_hash = pending_block.share_block.header.prev_share_blockhash;
        if !is_terminal_blockhash(&parent_hash)
            && let Some(descendants_list) = self.descendants.get_mut(&parent_hash)
        {
            descendants_list.retain(|hash| hash != block_hash);
            if descendants_list.is_empty() {
                self.descendants.remove(&parent_hash);
            }
        }
        for uncle_hash in &pending_block.share_block.header.uncles {
            if let Some(descendants_list) = self.descendants.get_mut(uncle_hash) {
                descendants_list.retain(|hash| hash != block_hash);
                if descendants_list.is_empty() {
                    self.descendants.remove(uncle_hash);
                }
            }
        }

        Some(pending_block.share_block)
    }

    /// Height below which block bodies are never fetched, so ancestry checks
    /// must not require them.
    ///
    /// Is 0 -- bodies required everywhere -- before there is a candidate
    /// chain. When the candidate tip cannot be read, falls back to the last
    /// height read successfully rather than 0: once bodies are pruned, 0
    /// would demand bodies that no longer exist.
    fn current_prune_height(&mut self) -> u32 {
        match self.chain_store_handle.get_candidate_tip_height() {
            Ok(Some(tip_height)) => {
                self.last_prune_height = prune_height_for_tip(self.depths, tip_height);
                self.last_prune_height
            }
            Ok(None) => 0,
            Err(error) => {
                warn!(
                    "Could not read candidate tip height for prune boundary, using last known {}: {error}",
                    self.last_prune_height
                );
                self.last_prune_height
            }
        }
    }

    /// Whether a share at `known_height` sits at least one payout depth below
    /// the candidate tip, below the zone where shares are fully validated:
    /// the only place a body whose weak shares were pruned is stored. Those
    /// bodies come from peers that pruned them one payout depth and an hour
    /// below their confirmed tip, so a node whose headers are synced always
    /// finds them below its zone; a node whose tip lags further drops them,
    /// and goes on asking for a whole copy (`ReceiveOutcome::WeakSharesPruned`).
    /// False when the height or the tip is not known.
    fn below_payout_depth(&self, known_height: Option<u32>) -> bool {
        let Some(height) = known_height else {
            return false;
        };
        match self.chain_store_handle.get_candidate_tip_height() {
            Ok(Some(tip_height)) => !self.depths.is_within_payout_depth(height, tip_height),
            Ok(None) | Err(_) => false,
        }
    }

    /// Whether the block's parent and uncles have the data validation needs.
    ///
    /// Each must have its block body stored, not merely its header.
    ///
    /// Blocks below `prune_height` are exempt because their bodies are never
    /// fetched; requiring one would stall the chain at the prune boundary.
    ///
    /// An ancestor with no metadata has not arrived: the store reports that
    /// as an error, read here as not ready. `ancestors_known` then decides
    /// whether the block is buffered or dropped.
    fn ancestry_ready(&self, share_block: &ShareBlock, prune_height: u32) -> bool {
        let ancestors = named_ancestors(share_block);
        match self
            .chain_store_handle
            .all_block_and_uncle_data_available(&ancestors, prune_height)
        {
            Ok(ready) => ready,
            Err(error) => {
                debug!(
                    "Ancestry of block {} not ready: {error}",
                    share_block.block_hash()
                );
                false
            }
        }
    }

    /// Whether the node knows every ancestor the block names: each has a
    /// header in the store or waits in `pending` itself.
    ///
    /// A block naming any other ancestor is dropped, not buffered: it may
    /// name a parent that does not exist, and buffering it would let cheap
    /// shares crowd honest blocks out of the bounded buffer. The node asks
    /// the sender for headers when a share names an ancestor it lacks
    /// (`request_headers_for_missing_blocks`), so an honest share comes back
    /// through header sync and the block fetcher. A share this node asked for
    /// because a stored block needs it is not held to this
    /// (`process_needed_share`).
    fn ancestors_known(&self, share_block: &ShareBlock) -> bool {
        let mut ancestors = named_ancestors(share_block);
        ancestors.retain(|hash| !self.pending.contains_key(hash));
        ancestors.is_empty()
            || self
                .chain_store_handle
                .get_missing_blockhashes(&ancestors)
                .is_empty()
    }

    /// The shares whose bodies `wanted` wait for: each of `wanted` neither
    /// stored nor in the buffer and, for each in the buffer, the same of its
    /// parent and uncles, and so on down. None is below the prune height,
    /// where bodies are never fetched.
    ///
    /// A body is stored only after those of the block's parent and uncles, so
    /// no body is missing below a stored one. The parents of the weak shares a
    /// stored block carries may be: they were asked for when it was stored.
    fn missing_bodies(&mut self, wanted: &[BlockHash]) -> Vec<BlockHash> {
        let prune_height = self.current_prune_height();
        let mut missing = Vec::with_capacity(wanted.len());
        let mut visited = HashSet::with_capacity(wanted.len());
        let mut queue = VecDeque::from(wanted.to_vec());
        while let Some(block_hash) = queue.pop_front() {
            if visited.insert(block_hash) {
                if let Some(pending_block) = self.pending.get(&block_hash) {
                    queue.extend(named_ancestors(&pending_block.share_block));
                } else if !matches!(
                    self.chain_store_handle
                        .all_block_and_uncle_data_available(&[block_hash], prune_height),
                    Ok(true)
                ) {
                    missing.push(block_hash);
                }
            }
        }
        missing
    }

    /// ASERT difficulty check against the parent as stored.
    ///
    /// On Bitcoin Cash the ASERT target is the share's minimum, its
    /// `asert_bits`, and the share must also pass the difficulty band
    /// against its stored parent (`shares::band::check_share_band`).
    fn validate_asert(&self, share_block: &ShareBlock) -> Result<(), Box<dyn Error + Send + Sync>> {
        let parent_hash = share_block.header.prev_share_blockhash;
        let parent = self.chain_store_handle.get_asert_parent(&parent_hash)?;
        let expected_bits = self
            .share_validator
            .pool_difficulty()
            .calculate_target_clamped(parent);
        if share_block.header.minimum_bits() != expected_bits {
            let block_hash = share_block.block_hash();
            return Err(format!(
                "ASERT mismatch for {block_hash}: declared bits {:#010x}, expected {:#010x}",
                share_block.header.minimum_bits().to_consensus(),
                expected_bits.to_consensus()
            )
            .into());
        }
        if share_block.header.carries_band() {
            let parent_band = stored_parent_band(&parent_hash, &self.chain_store_handle)?;
            check_share_band(&share_block.header, &parent_band).map_err(
                |error| -> Box<dyn Error + Send + Sync> {
                    format!(
                        "Share block {} is outside the difficulty band: {error}",
                        share_block.block_hash()
                    )
                    .into()
                },
            )?;
        }
        Ok(())
    }

    /// The header checks a block passes before it is stored, organised and
    /// relayed: ASERT difficulty, the timestamp rules, then the uncle rules. A
    /// failure drops the block. Storing organises the header, which on Bitcoin
    /// credits its uncles' work to chain work and on either chain may make it
    /// a candidate, so uncles are checked here rather than only during full
    /// validation.
    ///
    /// On Bitcoin Cash the block's BCH prev must be known too (mining on the
    /// current chain): a body is stored only once every node storing it can
    /// place its work on the BCH chain. An unknown prev drops the body with
    /// no verdict; a copy carrying the header, or a later fetch, brings it
    /// back. Share headers never wait on it, so every node holds the same
    /// share header chain.
    ///
    /// Last, for a Bitcoin Cash share of version 2 or newer, the share-version
    /// vote (`ShareValidator::validate_share_version`): peers on an older version
    /// disconnect a node that relays them a share of a newer one, so a share
    /// the vote does not allow is dropped before it is relayed.
    fn validate_header_before_storing(
        &self,
        share_block: &ShareBlock,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        self.validate_asert(share_block)?;
        self.validate_timestamp(share_block)?;
        self.share_validator
            .validate_uncles(&share_block.header, &self.chain_store_handle)?;
        self.validate_bch_prev_known(share_block)?;
        if share_block.header.share_version.follows_a_voted_version() {
            self.share_validator
                .validate_share_version(&share_block.header, &self.chain_store_handle)?;
        }
        Ok(())
    }

    /// The BCH prev of a Bitcoin Cash share block is a known header. The
    /// all-zero hash names no block and is never known, so a share on it is
    /// dropped too; only the chain's first share, which is built locally and
    /// never received, builds on it.
    fn validate_bch_prev_known(
        &self,
        share_block: &ShareBlock,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        if self.share_validator.bch_header_rules().is_none() {
            return Ok(());
        }
        let prev = share_block.header.bitcoin_header.prev_blockhash;
        if prev != <BlockHash as bitcoin::hashes::Hash>::all_zeros()
            && self.chain_store_handle.get_bch_header(&prev)?.is_some()
        {
            return Ok(());
        }
        Err(format!(
            "Bitcoin Cash block {prev} that share {} builds on is not known yet",
            share_block.block_hash()
        )
        .into())
    }

    /// Timestamp rules against the stored ancestry, as header sync applies
    /// them (`ShareValidator::validate_header_timestamp`). Ancestry is ready,
    /// so the ancestor headers are stored. Run before the header is
    /// organised, so a block that never went through header sync, such as a
    /// broadcast one below the full-validation zone, has its time checked
    /// too.
    fn validate_timestamp(
        &self,
        share_block: &ShareBlock,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let ancestor_times = stored_ancestor_times(
            share_block.header.prev_share_blockhash,
            &self.chain_store_handle,
        )?;
        self.share_validator
            .validate_header_timestamp(&share_block.header, &ancestor_times)?;
        Ok(())
    }

    /// Whether a block that passed the header check is relayed to peers once
    /// it is stored, before its body is validated.
    ///
    /// It is relayed when the receiver has a relay channel, its body is not
    /// stored yet (a stored body was relayed, or not, when it was stored, so
    /// a later copy is never relayed again), its parent is not `Invalid` (a
    /// child of an invalid share is invalid by descent), and the chain is
    /// current, so a node catching up does not relay history. A share already
    /// found `Invalid` never gets here (`process_share_block_at`).
    fn should_relay(&self, block_hash: &BlockHash, share_block: &ShareBlock) -> bool {
        self.relay_tx.is_some()
            && !self.chain_store_handle.share_block_exists(block_hash)
            && !self.parent_is_invalid(share_block)
            && self.chain_store_handle.is_current()
    }

    /// Whether this node has marked the block's parent `Invalid`.
    fn parent_is_invalid(&self, share_block: &ShareBlock) -> bool {
        self.chain_store_handle
            .get_block_metadata(&share_block.header.prev_share_blockhash)
            .is_ok_and(|metadata| metadata.status == Status::Invalid)
    }

    /// Ask the block fetcher for those of `weak_parents`, the parents of the
    /// weak shares a stored block carries, whose bodies this node lacks, or
    /// for what such a parent waiting in the buffer lacks (`missing_bodies`).
    ///
    /// The block's checks read each parent's header, and rebuild the payouts
    /// of each weak share from the bodies of the shares it is mined on, down
    /// to the confirmed chain. A parent may be on any branch, so nothing else
    /// is sure to bring it: header sync never serves a share its peers found
    /// `Invalid`, though a weak share mined on it may have passed before its
    /// body was checked. Peers still serve its body by hash.
    async fn request_missing_weak_parents(
        &mut self,
        block_hash: &BlockHash,
        weak_parents: &[BlockHash],
        now: Instant,
    ) {
        if weak_parents.is_empty() {
            return;
        }
        let missing = self.missing_bodies(weak_parents);
        if missing.is_empty() {
            return;
        }
        debug!(
            "Fetching {} weak share parents that block {block_hash} needs",
            missing.len()
        );
        for needed_hash in &missing {
            self.needed_shares.record(*needed_hash, now);
        }
        self.ask_for_needed(missing).await;
    }

    /// Ask for the `shares` that a check of a stored share, or the payout
    /// window, could not read, or for what those of them waiting in the buffer
    /// lack (`missing_bodies`).
    ///
    /// The block receiver asks for the parents of a block's weak shares once,
    /// when it stores the block (`request_missing_weak_parents`). This covers
    /// what comes after it: an answer that was lost or could not be used, a
    /// waiting share that left the buffer, and a restart.
    ///
    /// A peer has a stored block checked again by sending it again, at no cost
    /// to itself. So only shares that are due are looked up and asked for
    /// (`NeededShares::is_due`), and of a longer report only as many as may be
    /// asked for in one interval. The next check names the others again.
    async fn request_missing_shares(&mut self, shares: &[BlockHash], now: Instant) {
        let due: Vec<BlockHash> = shares
            .iter()
            .take(MAX_NEEDED_SHARES)
            .filter(|share| self.needed_shares.is_due(share, now))
            .copied()
            .collect();
        let mut missing = self.missing_bodies(&due);
        missing.retain(|needed_hash| self.needed_shares.record_if_due(*needed_hash, now));
        if !missing.is_empty() {
            info!(
                "Asking for {} shares that checks of stored shares lack",
                missing.len()
            );
            self.ask_for_needed(missing).await;
        }
    }

    /// Ask any peer by hash for blocks that stored blocks need.
    async fn ask_for_needed(&self, needed: Vec<BlockHash>) {
        if needed.is_empty() {
            return;
        }
        if let Err(error) = self
            .block_fetcher_handle
            .send(BlockFetcherEvent::FetchFromAnyPeer(needed))
            .await
        {
            warn!("Failed to ask for blocks that stored blocks need: {error}");
        }
    }

    /// Buffer a block this node asked for because a stored block needs it, until
    /// its parent and uncles are stored, and ask for those of them it lacks.
    ///
    /// Unlike any other block it waits even for a parent or uncle with no
    /// known header. Each one asked for is needed in turn, so the node walks
    /// down a side branch it never saw until it meets a share it has the body
    /// of, and stores the branch from there up. A branch longer than the
    /// buffer holds takes several rounds: its top is evicted, its bottom is
    /// stored, and the next check that lacks the top has it asked for again.
    ///
    /// The walk needs no limit on its depth. It asks only for shares that are
    /// due (`NeededShares::is_due`), far fewer a minute than one peer may send
    /// this node unasked.
    async fn process_needed_share(
        &mut self,
        block_hash: BlockHash,
        share_block: ShareBlock,
        now: Instant,
    ) {
        let ancestors = named_ancestors(&share_block);
        self.add_to_pending(block_hash, share_block, now);
        let mut missing = self.missing_bodies(&ancestors);
        missing.retain(|needed_hash| self.needed_shares.record_if_due(*needed_hash, now));
        debug!(
            "Block {block_hash}, which a stored block needs, has unready ancestors, buffering; {} to fetch",
            missing.len()
        );
        self.ask_for_needed(missing).await;
    }

    /// Persist a committed block, organise its header, relay it to peers
    /// when `should_relay` says so, ask for the parents of its weak shares
    /// this node lacks, and queue it for full validation by the validation
    /// worker.
    ///
    /// The persist + organise step is performed in a single RocksDB
    /// write batch so a crash cannot leave the share stored but not
    /// organised on the candidate chain. The relay follows the store, so a
    /// peer asking for the share or its carried weak shares finds them here.
    async fn store_and_emit_validation(
        &mut self,
        block_hash: &BlockHash,
        share_block: ShareBlock,
        now: Instant,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let weak_parents = carried_weak_parents(&share_block);
        let relay_copy = self
            .should_relay(block_hash, &share_block)
            .then(|| share_block.clone());
        match self
            .chain_store_handle
            .add_share_block_and_organise_header(share_block)
            .await
        {
            Ok(_) => {}
            Err(StoreError::BelowPruneHeight(_)) => {
                debug!("Not storing block {block_hash}: below the prune target");
                return Ok(());
            }
            Err(error) => {
                error!("Failed to store and organise block {block_hash}: {error}");
                return Err(error.into());
            }
        }

        if trusted_share::is_deep_split_stopped() {
            if let Some(relay_tx) = &self.relay_tx {
                let _ = relay_tx.send(SwarmSend::DeepSplitStopped).await;
            }
            debug!("Skipping relay and validation for {block_hash}: deep share-chain split");
            return Ok(());
        }

        if let (Some(share_block), Some(relay_tx)) = (relay_copy, &self.relay_tx) {
            debug!(
                "Relaying block {block_hash} after its header check, before validating its body"
            );
            queue_share_block_broadcast(share_block, &self.chain_store_handle, relay_tx).await;
        }
        self.request_missing_weak_parents(block_hash, &weak_parents, now)
            .await;

        if let Err(error) = self
            .validation_tx
            .send(ValidationEvent::ValidateBlockHash(*block_hash))
            .await
        {
            error!("Failed to send ValidateBlockHash for {block_hash}: {error}");
            return Err(error.into());
        }

        debug!("Committed and queued validation for block {block_hash}");
        Ok(())
    }

    /// Process an incoming share block.
    ///
    /// Fast path: if the block is already known to the store, drop or
    /// re-emit validation as appropriate.
    ///
    /// A block whose known height is below the prune height is dropped
    /// without storing: its body is never needed and would be pruned.
    ///
    /// A copy whose weak shares were pruned is dropped inside the payout
    /// depth, where they are needed whole. That says nothing about the block,
    /// only about this copy, so its fetch goes on and a whole copy waiting in
    /// pending stays there.
    ///
    /// Otherwise, if the block's direct parent and all uncles are at
    /// HeaderValid+, validate ASERT, persist, then drive any
    /// descendants buffered in pending. If the parent or uncles are
    /// not yet ready, buffer in pending, unless one of them is unknown
    /// even as a header (`ancestors_known`): then drop the block. The
    /// headers-first pipeline will supply ancestors via header sync and
    /// block fetch. A block asked for because a stored block needs it is
    /// buffered either way, and what it lacks is asked for
    /// (`process_needed_share`).
    async fn process_share_block(
        &mut self,
        share_block: ShareBlock,
    ) -> Result<ReceiveOutcome, Box<dyn Error + Send + Sync>> {
        self.process_share_block_at(share_block, Instant::now())
            .await
    }

    /// `process_share_block` with the arrival time given, so the pending
    /// buffer's expiry can be tested. Every arrival first drops the pending
    /// blocks that have waited longer than `max_age`.
    async fn process_share_block_at(
        &mut self,
        share_block: ShareBlock,
        now: Instant,
    ) -> Result<ReceiveOutcome, Box<dyn Error + Send + Sync>> {
        self.expire_pending(now);
        let block_hash = share_block.block_hash();

        // Already-known fast path: only skip work for terminal states.
        // For HeaderValid / Candidate / Confirmed, the header may have
        // been organised during header sync but the block body was not
        // stored, so we still need to call add_share_block via the
        // normal flow below.
        let known_height = match self.chain_store_handle.get_block_metadata(&block_hash) {
            Ok(metadata) => match metadata.status {
                Status::BlockValid => {
                    debug!("Block {block_hash} already BlockValid, ignoring");
                    return Ok(ReceiveOutcome::Settled);
                }
                Status::Invalid => {
                    debug!("Block {block_hash} already marked Invalid, dropping");
                    return Ok(ReceiveOutcome::Settled);
                }
                _ => metadata.expected_height,
            },
            Err(_) => None,
        };

        let prune_height = self.current_prune_height();
        let below_prune_height = known_height.is_some_and(|height| height < prune_height);
        if share_block.pruned_weak_shares.is_some()
            && !below_prune_height
            && !self.below_payout_depth(known_height)
        {
            debug!(
                "Dropping block {block_hash}: its weak shares were pruned, and within the payout depth a body is stored only with them whole"
            );
            return Ok(ReceiveOutcome::WeakSharesPruned);
        }

        // Notify block fetcher that we received this block so it can
        // clear any in-flight request.
        let _ = self
            .block_fetcher_handle
            .send(BlockFetcherEvent::BlockRequestCompleted(block_hash))
            .await;

        if below_prune_height {
            debug!("Dropping block {block_hash}: below prune height {prune_height}");
            self.remove_from_pending(&block_hash);
            return Ok(ReceiveOutcome::Settled);
        }
        if !self.ancestry_ready(&share_block, prune_height) {
            if self.needed_shares.contains(&block_hash) {
                self.process_needed_share(block_hash, share_block, now)
                    .await;
                return Ok(ReceiveOutcome::Settled);
            }
            if !self.ancestors_known(&share_block) {
                debug!(
                    "Dropping block {block_hash}: it names a parent or uncle with no known header"
                );
                return Ok(ReceiveOutcome::Settled);
            }
            debug!("Block {block_hash} has unready ancestors, buffering");
            self.add_to_pending(block_hash, share_block, now);
            return Ok(ReceiveOutcome::Settled);
        }

        self.remove_from_pending(&block_hash);

        // Ancestry is ready: check ASERT and the timestamp, then persist.
        if let Err(error) = self.validate_header_before_storing(&share_block) {
            warn!("Dropping block {block_hash}: {error}");
            return Ok(ReceiveOutcome::Settled);
        }
        self.store_and_emit_validation(&block_hash, share_block, now)
            .await?;

        // Drive any pending descendants now unblocked by this commit.
        self.drive_descendants(block_hash, now).await?;
        Ok(ReceiveOutcome::Settled)
    }

    /// Iteratively re-process pending descendants of `just_committed`,
    /// then descendants of those that successfully commit, etc. Each
    /// descendant is re-checked against the full ancestry-ready
    /// predicate; if it is still waiting on a different parent or
    /// uncle, it remains in pending untouched.
    async fn drive_descendants(
        &mut self,
        just_committed: BlockHash,
        now: Instant,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let mut queue: VecDeque<BlockHash> = VecDeque::with_capacity(4);
        if let Some(descendants_list) = self.descendants.get(&just_committed) {
            queue.extend(descendants_list.iter().copied());
        }
        let prune_height = self.current_prune_height();

        while let Some(descendant_hash) = queue.pop_front() {
            let Some(pending_block) = self.pending.get(&descendant_hash) else {
                continue;
            };
            let share_block = pending_block.share_block.clone();

            if !self.ancestry_ready(&share_block, prune_height) {
                // Still waiting on a different ancestor; leave in pending.
                continue;
            }

            if let Err(error) = self.validate_header_before_storing(&share_block) {
                warn!("Dropping cascaded block {descendant_hash}: {error}");
                self.remove_from_pending(&descendant_hash);
                continue;
            }

            // remove_from_pending before storing so we don't keep a
            // duplicate copy in memory while the store write runs.
            self.remove_from_pending(&descendant_hash);
            self.store_and_emit_validation(&descendant_hash, share_block, now)
                .await?;

            if let Some(next_descendants) = self.descendants.get(&descendant_hash) {
                queue.extend(next_descendants.iter().copied());
            }
        }

        Ok(())
    }

    /// Run the BlockReceiver event loop.
    ///
    /// Processes incoming share blocks. Runs until the event channel
    /// is closed.
    pub async fn run(mut self) {
        loop {
            match self.event_rx.recv().await {
                Some(BlockReceiverEvent::ShareBlockReceived {
                    share_block,
                    result_tx,
                }) => {
                    let result = self.process_share_block(share_block).await;
                    let _ = result_tx.send(result);
                }
                Some(BlockReceiverEvent::SharesMissing(shares)) => {
                    self.request_missing_shares(&shares, Instant::now()).await;
                }
                None => {
                    info!("BlockReceiver channel closed, shutting down");
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
