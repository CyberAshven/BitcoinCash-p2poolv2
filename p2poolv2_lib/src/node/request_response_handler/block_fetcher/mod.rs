// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Concurrent block fetcher for downloading blocks from peers.
//!
//! After header sync builds the candidate chain, the BlockFetcher
//! distributes `GetData::Block` requests across connected peers and
//! tracks in-flight requests with timeouts. When a block is received,
//! the corresponding in-flight entry is removed.

mod peer_selector;

use crate::node::SwarmSend;
use crate::node::messages::{GetData, Message};
use bitcoin::BlockHash;
use libp2p::PeerId;
use libp2p::request_response::ResponseChannel;
use peer_selector::PeerSelector;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tracing::{debug, error, info, warn};

/// Maximum number of in-flight block requests per peer.
const MAX_IN_FLIGHT_PER_PEER: usize = 16;

/// Initial in flight tracker capacity
const INITIAL_IN_FLIGHT_CAPACITY: usize = 64;

/// Default timeout for a single block request before retrying.
/// Should remain same as libp2p request timeout.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// How often the fetcher checks for timed-out requests.
const TICK_INTERVAL: Duration = Duration::from_secs(5);

/// Channel capacity for block fetcher events.
const BLOCK_FETCHER_CHANNEL_CAPACITY: usize = 8192;

/// Number of blockhashes moved from the backlog into the pending
/// queue at a time. The next batch is loaded only after the current
/// batch is fully dispatched and all responses have been received,
/// bounding memory in the downstream block receiver.
pub(crate) const FETCH_BATCH_SIZE: usize = 1000;

/// How long a block every peer failed waits before each peer is asked for it
/// once more. A peer fails a block by answering `NotFound` or with a copy
/// this node cannot use, or by disconnecting while the request is in flight
/// to it. Checked on each `TICK_INTERVAL`, so a parked block is asked again
/// within 65 s.
pub(crate) const PARKED_RETRY_INTERVAL: Duration = Duration::from_secs(60);

/// Most blocks parked at once. A block every peer failed while this many are
/// parked is dropped instead, and fetched again by the next missing-body
/// scan. Bounds the requests the timed retry sends each peer to one batch a
/// minute.
const MAX_PARKED_BLOCKS: usize = FETCH_BATCH_SIZE;

/// A blockhash queued for fetching, with an optional preferred peer
/// that is known to have the block body (the inv/headers source).
/// When preferred_peer is Some, dispatch targets that peer first.
/// When None, round-robin is used for load distribution.
struct PendingBlock {
    blockhash: BlockHash,
    preferred_peer: Option<PeerId>,
}

/// Events sent to the block fetcher from p2p message handlers.
pub enum BlockFetcherEvent {
    /// Blocks identified by handle_share_headers.
    /// The peer_id is always added to the peer selector.
    /// When use_peer is true, blocks are fetched from this peer
    /// (steady-state: peer announced the block and has the body).
    /// When false, round-robin distributes across peers (initial sync).
    FetchBlocks {
        blockhashes: Vec<BlockHash>,
        peer_id: PeerId,
        use_peer: bool,
    },
    /// Blocks a stored share needs that no header names, such as the parent
    /// of a weak share it carries, which header sync never serves when it is
    /// `Invalid`, and the shares that parent is mined on, as far as this node
    /// lacks their bodies. Fetched round robin from the peers already in the
    /// selector.
    FetchFromAnyPeer(Vec<BlockHash>),
    /// A block request completed (the body arrived by any path) and can be
    /// removed from in-flight.
    BlockRequestCompleted(BlockHash),
    /// A peer sent no usable block: a `NotFound`, or a copy that failed the
    /// arrival gates or came with its weak shares pruned where this node
    /// needs them whole. If the request is in flight to that peer, the block
    /// is asked of a peer that has not failed it, or parked when every peer
    /// has. From any other peer it changes nothing.
    BlockNotDelivered {
        blockhash: BlockHash,
        peer_id: PeerId,
    },
    /// The share-chain peers, sent when one completes its handshake. Replaces
    /// the peers used for round-robin distribution.
    PeersUpdated(Vec<PeerId>),
    /// A peer disconnected and should be removed from the selector.
    PeerRemoved(PeerId),
    /// A peer sent a header batch whose branch was refused (trusted share or
    /// reorg floor). Remove it from block fetching until it disconnects.
    PeerRefused(PeerId),
    /// A deep share-chain split stopped this node: cancel pending and
    /// in-flight block fetches until restart.
    DeepSplitStopped,
}

impl fmt::Display for BlockFetcherEvent {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BlockFetcherEvent::FetchBlocks {
                blockhashes,
                peer_id,
                use_peer,
            } => write!(
                formatter,
                "FetchBlocks({} hashes, peer={}, use_peer={})",
                blockhashes.len(),
                peer_id,
                use_peer
            ),
            BlockFetcherEvent::FetchFromAnyPeer(blockhashes) => {
                write!(formatter, "FetchFromAnyPeer({} hashes)", blockhashes.len())
            }
            BlockFetcherEvent::BlockRequestCompleted(hash) => {
                write!(formatter, "BlockRequestCompleted({hash})")
            }
            BlockFetcherEvent::BlockNotDelivered { blockhash, peer_id } => {
                write!(formatter, "BlockNotDelivered({blockhash}, peer={peer_id})")
            }
            BlockFetcherEvent::PeersUpdated(peers) => {
                write!(formatter, "PeersUpdated({} peers)", peers.len())
            }
            BlockFetcherEvent::PeerRemoved(peer_id) => {
                write!(formatter, "PeerRemoved({peer_id})")
            }
            BlockFetcherEvent::PeerRefused(peer_id) => {
                write!(formatter, "PeerRefused({peer_id})")
            }
            BlockFetcherEvent::DeepSplitStopped => {
                write!(formatter, "DeepSplitStopped")
            }
        }
    }
}

/// Sender half of the block fetcher channel.
pub type BlockFetcherHandle = mpsc::Sender<BlockFetcherEvent>;

/// Receiver half of the block fetcher channel.
pub type BlockFetcherReceiver = mpsc::Receiver<BlockFetcherEvent>;

/// Create a block fetcher channel with bounded capacity.
pub fn create_block_fetcher_channel() -> (BlockFetcherHandle, BlockFetcherReceiver) {
    mpsc::channel(BLOCK_FETCHER_CHANNEL_CAPACITY)
}

/// Tracks a single in-flight block request.
struct InFlightRequest {
    peer_id: PeerId,
    requested_at: Instant,
}

/// Error raised by block fetcher.
#[derive(Debug)]
pub struct BlockFetcherError {
    message: String,
}

impl fmt::Display for BlockFetcherError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "BlockFetcherError: {}", self.message)
    }
}

impl std::error::Error for BlockFetcherError {}

/// Concurrent block fetcher that distributes requests across peers.
///
/// Receives `BlockFetcherEvent` values and sends `GetData::Block`
/// requests to peers via `swarm_tx`. Tracks in-flight requests and
/// retries timed-out requests from different peers. A request answered
/// `NotFound` or with a copy this node cannot use, or lost when its peer
/// disconnects, is asked of each other peer once. When every known peer has
/// failed it the block is parked, and asked of every peer again after
/// `PARKED_RETRY_INTERVAL`, so a node that hears no new headers, and so runs
/// no missing-body scan, still fetches it.
pub struct BlockFetcher {
    event_rx: BlockFetcherReceiver,
    swarm_tx: mpsc::Sender<SwarmSend<ResponseChannel<Message>>>,
    /// Blockhashes that have been requested -- inflight
    in_flight: HashMap<BlockHash, InFlightRequest>,
    /// Blocks waiting to be requested (not yet in-flight).
    /// Holds at most one batch of FETCH_BATCH_SIZE entries.
    pending: VecDeque<PendingBlock>,
    /// Blocks that have not yet been moved into `pending`.
    /// Batches of FETCH_BATCH_SIZE are promoted when the current
    /// batch is fully processed (pending and in_flight both empty).
    backlog: VecDeque<PendingBlock>,
    /// Membership index over `backlog` + `pending` + `in_flight`: a blockhash
    /// we still want to fetch. Kept so `is_known` and completion are O(1)
    /// instead of scanning the queues (an initial sync enqueues ~100k hashes;
    /// a linear scan per hash is quadratic). The `VecDeque`s remain the ordered
    /// source of truth; this set never dictates order. An entry may leave this
    /// set while a stale copy is still sitting in a queue -- such an entry is
    /// skipped when it reaches the front of `pending` (lazy deletion), so
    /// removal is O(1) too.
    queued: HashSet<BlockHash>,
    /// Peers that answered `NotFound` for a queued blockhash, or with a copy
    /// this node cannot use, or disconnected with it in flight. A retry never
    /// goes to them. An entry lives only while its blockhash is in `queued`.
    failed_peers: HashMap<BlockHash, Vec<PeerId>>,
    /// Blocks every peer failed, each with when it was parked. A parked
    /// block is not in `queued`, so a `FetchBlocks` or `FetchFromAnyPeer`
    /// naming it queues it again at once; otherwise
    /// `requeue_parked_blocks` queues it after `PARKED_RETRY_INTERVAL`. At
    /// most `MAX_PARKED_BLOCKS`.
    parked: HashMap<BlockHash, Instant>,
    /// Peer selection with round-robin distribution and capacity tracking.
    peer_selector: PeerSelector,
    /// Peers whose branch was refused, excluded from block fetching until
    /// disconnect (`PeerRemoved`).
    refused_peers: HashSet<PeerId>,
    /// True once a deep share-chain split has stopped this node.
    stopped: bool,
}

impl BlockFetcher {
    /// Creates a new block fetcher.
    pub fn new(
        event_rx: BlockFetcherReceiver,
        swarm_tx: mpsc::Sender<SwarmSend<ResponseChannel<Message>>>,
    ) -> Self {
        Self {
            event_rx,
            swarm_tx,
            in_flight: HashMap::with_capacity(INITIAL_IN_FLIGHT_CAPACITY),
            pending: VecDeque::new(),
            backlog: VecDeque::new(),
            queued: HashSet::new(),
            failed_peers: HashMap::new(),
            parked: HashMap::new(),
            peer_selector: PeerSelector::new(),
            refused_peers: HashSet::with_capacity(16),
            stopped: false,
        }
    }

    /// Runs the block fetcher until the channel closes or a fatal error is encountered.
    pub async fn run(mut self) -> Result<(), BlockFetcherError> {
        info!("Block fetcher started");
        let mut tick_interval = tokio::time::interval(TICK_INTERVAL);

        loop {
            tokio::select! {
                event = self.event_rx.recv() => {
                    match event {
                        Some(BlockFetcherEvent::FetchBlocks { blockhashes, peer_id, use_peer }) => {
                            self.handle_fetch_blocks(blockhashes, peer_id, use_peer).await;
                        }
                        Some(BlockFetcherEvent::FetchFromAnyPeer(blockhashes)) => {
                            self.queue_blocks(blockhashes, None).await;
                        }
                        Some(BlockFetcherEvent::BlockRequestCompleted(blockhash)) => {
                            self.handle_block_request_completed(blockhash);
                            self.dispatch_pending_requests().await;
                            self.refill_pending_from_backlog().await;
                        }
                        Some(BlockFetcherEvent::BlockNotDelivered { blockhash, peer_id }) => {
                            self.handle_block_not_delivered(blockhash, peer_id);
                            self.dispatch_pending_requests().await;
                            self.refill_pending_from_backlog().await;
                        }
                        Some(BlockFetcherEvent::PeersUpdated(peers)) => {
                            self.handle_peers_updated(peers).await;
                        }
                        Some(BlockFetcherEvent::PeerRemoved(peer_id)) => {
                            self.refused_peers.remove(&peer_id);
                            self.remove_peer_and_retry_its_blocks(peer_id);
                            self.dispatch_pending_requests().await;
                            self.refill_pending_from_backlog().await;
                        }
                        Some(BlockFetcherEvent::PeerRefused(peer_id)) => {
                            self.handle_peer_refused(peer_id);
                            self.dispatch_pending_requests().await;
                            self.refill_pending_from_backlog().await;
                        }
                        Some(BlockFetcherEvent::DeepSplitStopped) => {
                            self.handle_deep_split_stopped();
                        }
                        None => {
                            info!("Block fetcher stopped -- channel closed");
                            return Ok(());
                        }
                    }
                }
                _ = tick_interval.tick() => {
                    if !self.stopped {
                        self.retry_timed_out_requests().await;
                        self.requeue_parked_blocks(Instant::now());
                        self.dispatch_pending_requests().await;
                        self.refill_pending_from_backlog().await;
                    }
                }
            }
        }
    }

    /// Check whether a blockhash is already tracked (backlog, pending, or
    /// in-flight). O(1) via the `queued` index. `FetchBlocks` re-sends the full
    /// missing set on every header-sync completion, so without this dedup the
    /// same hashes would be re-queued and re-requested repeatedly.
    fn is_known(&self, blockhash: &BlockHash) -> bool {
        self.queued.contains(blockhash)
    }

    /// Replace the peers used for round robin with `peers`, the share-chain
    /// peers, excluding refused peers, and send them the blocks that were
    /// waiting for a peer.
    async fn handle_peers_updated(&mut self, peers: Vec<PeerId>) {
        let mut eligible = Vec::with_capacity(peers.len());
        eligible.extend(
            peers
                .into_iter()
                .filter(|peer| !self.refused_peers.contains(peer)),
        );
        debug!(
            "Peers list updated in block fetcher: {} peers",
            eligible.len()
        );
        self.peer_selector.update_peers(eligible);
        self.dispatch_pending_requests().await;
        self.refill_pending_from_backlog().await;
    }

    /// Exclude a peer whose branch was refused from block fetching until it
    /// disconnects, retrying any in-flight blocks it held on other peers.
    fn handle_peer_refused(&mut self, peer_id: PeerId) {
        self.refused_peers.insert(peer_id);
        self.remove_peer_and_retry_its_blocks(peer_id);
    }

    /// Stop block fetching after a deep share-chain split, clearing queued and
    /// in-flight work.
    fn handle_deep_split_stopped(&mut self) {
        self.stopped = true;
        let in_flight_peers: Vec<PeerId> = self
            .in_flight
            .drain()
            .map(|(_, request)| request.peer_id)
            .collect();
        for peer_id in in_flight_peers {
            self.peer_selector.record_completion(peer_id);
        }
        self.pending.clear();
        self.backlog.clear();
        self.queued.clear();
        self.parked.clear();
        self.failed_peers.clear();
    }

    /// Handle a FetchBlocks event by adding new blockhashes to the
    /// backlog and refilling pending if the current batch is done.
    async fn handle_fetch_blocks(
        &mut self,
        blockhashes: Vec<BlockHash>,
        peer_id: PeerId,
        use_peer: bool,
    ) {
        if self.stopped {
            return;
        }
        debug!(
            "Block fetcher received {} blockhashes to fetch from peer {}, use_peer: {}",
            blockhashes.len(),
            peer_id,
            use_peer
        );

        let refused = self.refused_peers.contains(&peer_id);
        if !refused {
            self.peer_selector.add_peer(peer_id);
        }

        let preferred_peer = if use_peer && !refused {
            Some(peer_id)
        } else {
            None
        };
        self.queue_blocks(blockhashes, preferred_peer).await;
    }

    /// Add the blockhashes not already tracked to the backlog, each to be
    /// asked of `preferred_peer` or, with none, round robin, and refill
    /// pending if the current batch is done. A parked blockhash is queued
    /// again at once: whoever named it may have its body now.
    async fn queue_blocks(&mut self, blockhashes: Vec<BlockHash>, preferred_peer: Option<PeerId>) {
        if self.stopped {
            return;
        }
        for blockhash in blockhashes {
            if !self.is_known(&blockhash) {
                self.parked.remove(&blockhash);
                self.backlog.push_back(PendingBlock {
                    blockhash,
                    preferred_peer,
                });
                self.queued.insert(blockhash);
            }
        }

        self.refill_pending_from_backlog().await;
    }

    /// Remove a blockhash from tracking when its request completes (received,
    /// or arrived out of band via broadcast).
    ///
    /// Dropping it from `queued` is enough: any stale copy still sitting in
    /// `pending`/`backlog` is skipped when it reaches the front (see
    /// `dispatch_pending_requests`), so this stays O(1) rather than scanning
    /// the queues.
    fn handle_block_request_completed(&mut self, blockhash: BlockHash) {
        if let Some(request) = self.in_flight.remove(&blockhash) {
            debug!("Block request completed, removed from in-flight: {blockhash}");
            self.peer_selector.record_completion(request.peer_id);
        }
        self.queued.remove(&blockhash);
        self.failed_peers.remove(&blockhash);
        self.parked.remove(&blockhash);
    }

    /// Handle an answer from `peer_id` that brought no usable block for
    /// `blockhash`: a `NotFound`, or a copy this node cannot use. Only the
    /// peer the request is in flight to counts: its slot is freed and the
    /// block is asked of another peer (`retry_from_other_peers`). A late
    /// answer from a peer whose request already timed out, or a copy pushed
    /// by a peer that was never asked, changes nothing, so no peer can cancel
    /// a fetch from another.
    fn handle_block_not_delivered(&mut self, blockhash: BlockHash, peer_id: PeerId) {
        let asked_this_peer = self
            .in_flight
            .get(&blockhash)
            .is_some_and(|request| request.peer_id == peer_id);
        if !asked_this_peer {
            debug!("Nothing usable for {blockhash} from {peer_id}, and not in flight to it");
            return;
        }
        self.in_flight.remove(&blockhash);
        self.peer_selector.record_completion(peer_id);
        debug!("Peer {peer_id} did not deliver {blockhash}");
        self.retry_from_other_peers(blockhash, peer_id);
    }

    /// Ask the other peers for a block `failed_peer` did not deliver
    /// (`handle_block_not_delivered`), or had in flight when it disconnected.
    ///
    /// The block goes to the front of `pending` with no preferred peer, and
    /// `dispatch_pending_requests` never sends it to a peer that failed it,
    /// so each peer is asked at most once a round. With no other peer left
    /// the block is parked (`park`): a peer that sent headers it has no
    /// bodies for costs each other peer one `GetData` and one `NotFound` per
    /// hash a round, and a round a minute, not a stream of retries.
    /// Where the copies themselves fail, a round costs one body from each.
    fn retry_from_other_peers(&mut self, blockhash: BlockHash, failed_peer: PeerId) {
        let failed = self.failed_peers.entry(blockhash).or_default();
        failed.push(failed_peer);
        if self.peer_selector.has_peer_outside(failed) {
            self.queued.insert(blockhash);
            self.requeue_for_retry(blockhash);
        } else {
            self.park(blockhash, Instant::now());
        }
    }

    /// Stop fetching a block every known peer failed, and keep it to be
    /// asked of every peer again after `PARKED_RETRY_INTERVAL`. With
    /// `MAX_PARKED_BLOCKS` already parked it is dropped instead, until the
    /// next missing-body scan queues it again.
    fn park(&mut self, blockhash: BlockHash, now: Instant) {
        self.queued.remove(&blockhash);
        self.failed_peers.remove(&blockhash);
        if self.parked.len() < MAX_PARKED_BLOCKS {
            debug!(
                "Every known peer failed {blockhash}, asking again in {PARKED_RETRY_INTERVAL:?}"
            );
            self.parked.insert(blockhash, now);
        } else {
            debug!(
                "Every known peer failed {blockhash} and {MAX_PARKED_BLOCKS} blocks are parked, dropping it until the next scan"
            );
        }
    }

    /// Queue again every parked block that has waited
    /// `PARKED_RETRY_INTERVAL` by `now`, at the front of `pending` with no
    /// preferred peer and no failed peers, so each peer is asked for it once
    /// more.
    fn requeue_parked_blocks(&mut self, now: Instant) {
        let due: Vec<BlockHash> = self
            .parked
            .iter()
            .filter(|(_, parked_at)| now.duration_since(**parked_at) >= PARKED_RETRY_INTERVAL)
            .map(|(blockhash, _)| *blockhash)
            .collect();
        for blockhash in due {
            self.parked.remove(&blockhash);
            self.queued.insert(blockhash);
            self.requeue_for_retry(blockhash);
        }
    }

    /// Remove a disconnected peer (`handle_peer_removed`) and ask the other
    /// peers for each block it had in flight (`retry_from_other_peers`).
    fn remove_peer_and_retry_its_blocks(&mut self, peer_id: PeerId) {
        for blockhash in self.handle_peer_removed(peer_id) {
            self.retry_from_other_peers(blockhash, peer_id);
        }
    }

    /// Remove a disconnected peer from the selector and drop any
    /// in-flight requests that were assigned to it. Returns the dropped
    /// blockhashes.
    ///
    /// The caller asks other peers for each dropped block
    /// (`retry_from_other_peers`), skipping peers that already failed it.
    /// A peer may have sent cheap headers and then disconnected, so the
    /// retry is bounded: one `GetData` per other peer a round, and a round a
    /// minute, never a stream.
    fn handle_peer_removed(&mut self, peer_id: PeerId) -> Vec<BlockHash> {
        debug!("Removing peer {peer_id} from block fetcher");
        self.peer_selector.remove_peer(&peer_id);

        let dropped: Vec<BlockHash> = self
            .in_flight
            .iter()
            .filter(|(_, request)| request.peer_id == peer_id)
            .map(|(blockhash, _)| *blockhash)
            .collect();

        for blockhash in &dropped {
            self.in_flight.remove(blockhash);
            // Drop from the membership index too, otherwise the block is
            // neither queued nor in-flight yet still counts as known, so a
            // later FetchBlocks could never re-request it. Not re-queued here
            // by design (see the doc comment above).
            self.queued.remove(blockhash);
        }

        if !dropped.is_empty() {
            debug!(
                "Dropped {} in-flight requests from removed peer {peer_id}",
                dropped.len()
            );
        }

        for entry in &mut self.pending {
            if entry.preferred_peer == Some(peer_id) {
                entry.preferred_peer = None;
            }
        }
        for entry in &mut self.backlog {
            if entry.preferred_peer == Some(peer_id) {
                entry.preferred_peer = None;
            }
        }
        dropped
    }

    /// Move the next batch of blockhashes from the backlog into
    /// pending when the current batch is fully processed.
    async fn refill_pending_from_backlog(&mut self) {
        if !self.pending.is_empty() || !self.in_flight.is_empty() {
            return;
        }
        if self.backlog.is_empty() {
            return;
        }

        let batch_size = FETCH_BATCH_SIZE.min(self.backlog.len());
        self.pending.extend(self.backlog.drain(..batch_size));

        debug!(
            "Loaded batch of {} blocks from backlog ({} remaining)",
            self.pending.len(),
            self.backlog.len()
        );

        self.dispatch_pending_requests().await;
    }

    /// Send GetData::Block requests for pending blockhashes,
    /// respecting per-peer in-flight limits.  Send GetData::Block
    /// requests for pending blocks, respecting per-peer in-flight
    /// limits. When a pending block has a preferred peer
    /// (steady-state inv handling), dispatch to that peer.  Otherwise
    /// use round-robin (initial sync / retry).
    async fn dispatch_pending_requests(&mut self) {
        if self.stopped || !self.peer_selector.has_peers() || self.pending.is_empty() {
            return;
        }

        let mut dispatch_count = 0usize;

        while let Some(pending_block) = self.pending.front() {
            let blockhash = pending_block.blockhash;
            let preferred_peer = pending_block.preferred_peer;

            // Lazy deletion: skip an entry whose block already completed (no
            // longer in `queued`) or is already being fetched under another
            // entry (in `in_flight`). Popping it here is how completion stays
            // O(1) without scanning the queues.
            if !self.queued.contains(&blockhash) || self.in_flight.contains_key(&blockhash) {
                self.pending.pop_front();
                continue;
            }

            let failed = self
                .failed_peers
                .get(&blockhash)
                .map_or(&[][..], Vec::as_slice);
            if !self.peer_selector.has_peer_outside(failed) {
                self.pending.pop_front();
                self.park(blockhash, Instant::now());
                continue;
            }

            let peer_id = match self
                .peer_selector
                .select_peer_for_block(preferred_peer, failed)
            {
                Some(peer_id) => peer_id,
                None => return,
            };

            let message = Message::GetData(GetData::Block(blockhash));
            debug!("Sending GetData for {blockhash}");
            if let Err(send_error) = self
                .swarm_tx
                .send(SwarmSend::Request(peer_id, message))
                .await
            {
                error!("Failed to send GetData::Block request: {send_error}");
                return;
            }

            self.pending.pop_front();
            self.in_flight.insert(
                blockhash,
                InFlightRequest {
                    peer_id,
                    requested_at: Instant::now(),
                },
            );
            self.peer_selector.record_dispatch(peer_id);
            dispatch_count += 1;
        }

        if dispatch_count > 0 {
            debug!(
                "Dispatched {} block requests, {} remaining pending",
                dispatch_count,
                self.pending.len()
            );
        }
    }

    /// Check for timed-out in-flight requests and enqueue to pending
    /// so that this is retried using a different peer. Dispatch is
    /// called immediately after calling this in the event loop.
    async fn retry_timed_out_requests(&mut self) {
        if self.in_flight.is_empty() {
            return;
        }

        let timed_out = self.collect_timed_out_requests();

        for blockhash in timed_out {
            let old_request = self.in_flight.remove(&blockhash).unwrap();
            warn!(
                "Block request timed out for {blockhash}, was sent to peer {}",
                old_request.peer_id
            );
            self.peer_selector.record_completion(old_request.peer_id);
            self.requeue_for_retry(blockhash);
        }
    }

    /// Return blockhashes of in-flight requests that have exceeded
    /// the request timeout.
    fn collect_timed_out_requests(&self) -> Vec<BlockHash> {
        let now = Instant::now();
        self.in_flight
            .iter()
            .filter(|(_, request)| now.duration_since(request.requested_at) > REQUEST_TIMEOUT)
            .map(|(blockhash, _)| *blockhash)
            .collect()
    }

    /// Re-add a block to the front of the pending queue for retry
    /// with round-robin peer selection (no preferred peer).
    fn requeue_for_retry(&mut self, blockhash: BlockHash) {
        let already_pending = self
            .pending
            .iter()
            .any(|entry| entry.blockhash == blockhash);
        if !already_pending {
            self.pending.push_front(PendingBlock {
                blockhash,
                preferred_peer: None,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitcoin::hashes::Hash;
    use tokio::sync::mpsc;

    fn random_blockhash() -> BlockHash {
        BlockHash::from_byte_array(rand::random())
    }

    #[tokio::test]
    async fn test_block_fetcher_stops_on_channel_close() {
        let (block_fetcher_tx, block_fetcher_rx) = create_block_fetcher_channel();
        let (swarm_tx, _swarm_rx) = mpsc::channel(32);
        let fetcher = BlockFetcher::new(block_fetcher_rx, swarm_tx);

        drop(block_fetcher_tx);

        let result = fetcher.run().await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_block_fetcher_dispatches_to_peer() {
        let (block_fetcher_tx, block_fetcher_rx) = create_block_fetcher_channel();
        let (swarm_tx, mut swarm_rx) = mpsc::channel(32);
        let fetcher = BlockFetcher::new(block_fetcher_rx, swarm_tx);

        let peer_id = PeerId::random();
        let blockhash = random_blockhash();

        block_fetcher_tx
            .send(BlockFetcherEvent::FetchBlocks {
                blockhashes: vec![blockhash],
                peer_id,
                use_peer: true,
            })
            .await
            .unwrap();
        drop(block_fetcher_tx);

        let fetcher_handle = tokio::spawn(fetcher.run());

        // Check that a GetData::Block request was sent
        let message = swarm_rx.recv().await.unwrap();
        match message {
            SwarmSend::Request(
                sent_peer,
                Message::GetData(GetData::Block(requested_blockhash)),
            ) => {
                assert_eq!(sent_peer, peer_id);
                assert_eq!(requested_blockhash, blockhash);
            }
            other => panic!("Expected SwarmSend::Request with GetData::Block, got: {other:?}"),
        }

        let result = fetcher_handle.await.unwrap();
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_block_fetcher_removes_received_block() {
        let (block_fetcher_tx, block_fetcher_rx) = create_block_fetcher_channel();
        let (swarm_tx, mut swarm_rx) = mpsc::channel(32);
        let fetcher = BlockFetcher::new(block_fetcher_rx, swarm_tx);

        let peer_id = PeerId::random();
        let blockhash = random_blockhash();

        // Send fetch request, then immediately mark as received
        block_fetcher_tx
            .send(BlockFetcherEvent::FetchBlocks {
                blockhashes: vec![blockhash],
                peer_id,
                use_peer: true,
            })
            .await
            .unwrap();

        block_fetcher_tx
            .send(BlockFetcherEvent::BlockRequestCompleted(blockhash))
            .await
            .unwrap();
        drop(block_fetcher_tx);

        let fetcher_handle = tokio::spawn(fetcher.run());

        // Drain the GetData request
        let _request = swarm_rx.recv().await.unwrap();

        let result = fetcher_handle.await.unwrap();
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_block_fetcher_round_robin_across_peers() {
        let (block_fetcher_tx, block_fetcher_rx) = create_block_fetcher_channel();
        let (swarm_tx, mut swarm_rx) = mpsc::channel(64);
        let fetcher = BlockFetcher::new(block_fetcher_rx, swarm_tx);

        let peer_a = PeerId::random();
        let peer_b = PeerId::random();

        // Update peers list first
        block_fetcher_tx
            .send(BlockFetcherEvent::PeersUpdated(vec![peer_a, peer_b]))
            .await
            .unwrap();

        let blockhash_one = random_blockhash();
        let blockhash_two = random_blockhash();

        // No preferred peer -- round-robin should distribute across peers
        block_fetcher_tx
            .send(BlockFetcherEvent::FetchBlocks {
                blockhashes: vec![blockhash_one, blockhash_two],
                peer_id: peer_a,
                use_peer: false,
            })
            .await
            .unwrap();
        drop(block_fetcher_tx);

        let fetcher_handle = tokio::spawn(fetcher.run());

        // Collect the two requests
        let message_one = swarm_rx.recv().await.unwrap();
        let message_two = swarm_rx.recv().await.unwrap();

        // Requests should use the two different peers
        let mut peers_used = Vec::with_capacity(2);
        for message in [message_one, message_two] {
            match message {
                SwarmSend::Request(peer, Message::GetData(GetData::Block(_))) => {
                    peers_used.push(peer);
                }
                other => panic!("Expected GetData::Block request, got: {other:?}"),
            }
        }

        // Both peers should have been used (round-robin)
        assert!(
            peers_used.contains(&peer_a) && peers_used.contains(&peer_b),
            "Expected requests to both peers, got: {peers_used:?}"
        );

        let result = fetcher_handle.await.unwrap();
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_block_fetcher_uses_preferred_peer_when_use_peer_true() {
        let (block_fetcher_tx, block_fetcher_rx) = create_block_fetcher_channel();
        let (swarm_tx, mut swarm_rx) = mpsc::channel(64);
        let fetcher = BlockFetcher::new(block_fetcher_rx, swarm_tx);

        let peer_a = PeerId::random();
        let peer_b = PeerId::random();

        // Register both peers so round-robin has two options
        block_fetcher_tx
            .send(BlockFetcherEvent::PeersUpdated(vec![peer_a, peer_b]))
            .await
            .unwrap();

        let blockhash_one = random_blockhash();
        let blockhash_two = random_blockhash();

        // use_peer=true: both blocks should go to peer_a
        block_fetcher_tx
            .send(BlockFetcherEvent::FetchBlocks {
                blockhashes: vec![blockhash_one, blockhash_two],
                peer_id: peer_a,
                use_peer: true,
            })
            .await
            .unwrap();
        drop(block_fetcher_tx);

        let fetcher_handle = tokio::spawn(fetcher.run());

        let message_one = swarm_rx.recv().await.unwrap();
        let message_two = swarm_rx.recv().await.unwrap();

        for message in [message_one, message_two] {
            match message {
                SwarmSend::Request(peer, Message::GetData(GetData::Block(_))) => {
                    assert_eq!(peer, peer_a, "Expected preferred peer_a, got {peer}");
                }
                other => panic!("Expected GetData::Block request, got: {other:?}"),
            }
        }

        let result = fetcher_handle.await.unwrap();
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_block_fetcher_falls_back_to_round_robin_when_preferred_at_capacity() {
        let (block_fetcher_tx, block_fetcher_rx) = create_block_fetcher_channel();
        let (swarm_tx, mut swarm_rx) = mpsc::channel(64);
        let fetcher = BlockFetcher::new(block_fetcher_rx, swarm_tx);

        let peer_a = PeerId::random();
        let peer_b = PeerId::random();

        block_fetcher_tx
            .send(BlockFetcherEvent::PeersUpdated(vec![peer_a, peer_b]))
            .await
            .unwrap();

        // Fill peer_a to capacity + 1 overflow block, all preferring peer_a
        let all_hashes: Vec<BlockHash> = (0..MAX_IN_FLIGHT_PER_PEER + 1)
            .map(|_| random_blockhash())
            .collect();
        let overflow_hash = all_hashes[MAX_IN_FLIGHT_PER_PEER];

        block_fetcher_tx
            .send(BlockFetcherEvent::FetchBlocks {
                blockhashes: all_hashes.clone(),
                peer_id: peer_a,
                use_peer: true,
            })
            .await
            .unwrap();
        drop(block_fetcher_tx);

        let fetcher_handle = tokio::spawn(fetcher.run());

        // First MAX_IN_FLIGHT_PER_PEER requests go to peer_a
        for _ in 0..MAX_IN_FLIGHT_PER_PEER {
            let message = swarm_rx.recv().await.unwrap();
            match message {
                SwarmSend::Request(peer, Message::GetData(GetData::Block(_))) => {
                    assert_eq!(
                        peer, peer_a,
                        "Capacity requests should go to preferred peer_a"
                    );
                }
                other => panic!("Expected GetData::Block request, got: {other:?}"),
            }
        }

        // The overflow request should fall back to peer_b
        let message = swarm_rx.recv().await.unwrap();
        match message {
            SwarmSend::Request(peer, Message::GetData(GetData::Block(hash))) => {
                assert_eq!(hash, overflow_hash);
                assert_eq!(
                    peer, peer_b,
                    "Expected fallback to peer_b when peer_a is at capacity"
                );
            }
            other => panic!("Expected GetData::Block request, got: {other:?}"),
        }

        let result = fetcher_handle.await.unwrap();
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_block_fetcher_skips_duplicate_blockhashes() {
        let (block_fetcher_tx, block_fetcher_rx) = create_block_fetcher_channel();
        let (swarm_tx, mut swarm_rx) = mpsc::channel(32);
        let fetcher = BlockFetcher::new(block_fetcher_rx, swarm_tx);

        let peer_id = PeerId::random();
        let blockhash = random_blockhash();

        // Send the same blockhash twice
        block_fetcher_tx
            .send(BlockFetcherEvent::FetchBlocks {
                blockhashes: vec![blockhash],
                peer_id,
                use_peer: true,
            })
            .await
            .unwrap();

        block_fetcher_tx
            .send(BlockFetcherEvent::FetchBlocks {
                blockhashes: vec![blockhash],
                peer_id,
                use_peer: true,
            })
            .await
            .unwrap();
        drop(block_fetcher_tx);

        let fetcher_handle = tokio::spawn(fetcher.run());

        // Should only get one GetData request
        let _request = swarm_rx.recv().await.unwrap();

        // No more requests should follow
        let result = fetcher_handle.await.unwrap();
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_block_fetcher_fetch_blocks_adds_unknown_peer() {
        let (block_fetcher_tx, block_fetcher_rx) = create_block_fetcher_channel();
        let (swarm_tx, mut swarm_rx) = mpsc::channel(32);
        let fetcher = BlockFetcher::new(block_fetcher_rx, swarm_tx);

        let peer_id = PeerId::random();
        let blockhash = random_blockhash();

        // No PeersUpdated sent -- the peer comes only from FetchBlocks
        block_fetcher_tx
            .send(BlockFetcherEvent::FetchBlocks {
                blockhashes: vec![blockhash],
                peer_id,
                use_peer: true,
            })
            .await
            .unwrap();
        drop(block_fetcher_tx);

        let fetcher_handle = tokio::spawn(fetcher.run());

        // The block should be dispatched because FetchBlocks adds the peer
        let request = swarm_rx.recv().await.unwrap();
        match request {
            SwarmSend::Request(sent_peer, Message::GetData(GetData::Block(hash))) => {
                assert_eq!(sent_peer, peer_id);
                assert_eq!(hash, blockhash);
            }
            other => panic!("Expected GetData::Block, got: {other:?}"),
        }

        let result = fetcher_handle.await.unwrap();
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_block_fetcher_batches_from_backlog() {
        let (block_fetcher_tx, block_fetcher_rx) = create_block_fetcher_channel();
        let (swarm_tx, mut swarm_rx) = mpsc::channel(2048);
        let fetcher = BlockFetcher::new(block_fetcher_rx, swarm_tx);

        let peer_id = PeerId::random();
        let total_blocks = FETCH_BATCH_SIZE + 500;
        let blockhashes: Vec<BlockHash> = (0..total_blocks).map(|_| random_blockhash()).collect();

        block_fetcher_tx
            .send(BlockFetcherEvent::FetchBlocks {
                blockhashes: blockhashes.clone(),
                peer_id,
                use_peer: true,
            })
            .await
            .unwrap();

        let fetcher_handle = tokio::spawn(fetcher.run());

        // Yield to let the fetcher process the FetchBlocks event
        tokio::task::yield_now().await;

        // With 1 peer and MAX_IN_FLIGHT_PER_PEER=16, only 16 blocks
        // are dispatched at a time. Drain and complete them all,
        // counting the total dispatched across all batches.
        let mut total_dispatched = 0usize;
        loop {
            match swarm_rx.try_recv() {
                Ok(SwarmSend::Request(_, Message::GetData(GetData::Block(hash)))) => {
                    total_dispatched += 1;
                    block_fetcher_tx
                        .send(BlockFetcherEvent::BlockRequestCompleted(hash))
                        .await
                        .unwrap();
                    // Yield so the fetcher processes the completion
                    tokio::task::yield_now().await;
                }
                _ => {
                    // Yield and try once more in case the fetcher
                    // needs a cycle to refill from backlog
                    tokio::task::yield_now().await;
                    match swarm_rx.try_recv() {
                        Ok(SwarmSend::Request(_, Message::GetData(GetData::Block(hash)))) => {
                            total_dispatched += 1;
                            block_fetcher_tx
                                .send(BlockFetcherEvent::BlockRequestCompleted(hash))
                                .await
                                .unwrap();
                            tokio::task::yield_now().await;
                        }
                        _ => {
                            // Truly done
                            break;
                        }
                    }
                }
            }
        }

        assert_eq!(
            total_dispatched, total_blocks,
            "All blocks should be dispatched across batches"
        );

        drop(block_fetcher_tx);
        let result = fetcher_handle.await.unwrap();
        assert!(result.is_ok());
    }

    /// A block in flight to a peer that disconnects is asked of another
    /// peer at once, not left for the next missing-body scan.
    #[tokio::test]
    async fn test_block_fetcher_peer_removed_retries_in_flight_from_another_peer() {
        let (block_fetcher_tx, block_fetcher_rx) = create_block_fetcher_channel();
        let (swarm_tx, mut swarm_rx) = mpsc::channel(64);
        let fetcher = BlockFetcher::new(block_fetcher_rx, swarm_tx);

        let peer_a = PeerId::random();
        let peer_b = PeerId::random();

        // Register both peers
        block_fetcher_tx
            .send(BlockFetcherEvent::PeersUpdated(vec![peer_a, peer_b]))
            .await
            .unwrap();

        let blockhash = random_blockhash();

        block_fetcher_tx
            .send(BlockFetcherEvent::FetchBlocks {
                blockhashes: vec![blockhash],
                peer_id: peer_a,
                use_peer: true,
            })
            .await
            .unwrap();

        let fetcher_handle = tokio::spawn(fetcher.run());

        // Drain the initial request
        match swarm_rx.recv().await.unwrap() {
            SwarmSend::Request(peer, Message::GetData(GetData::Block(hash))) => {
                assert_eq!(peer, peer_a);
                assert_eq!(hash, blockhash);
            }
            other => panic!("Expected GetData::Block, got: {other:?}"),
        }

        block_fetcher_tx
            .send(BlockFetcherEvent::PeerRemoved(peer_a))
            .await
            .unwrap();
        drop(block_fetcher_tx);

        match swarm_rx.recv().await {
            Some(SwarmSend::Request(peer, Message::GetData(GetData::Block(hash)))) => {
                assert_eq!(peer, peer_b, "the retry goes to the peer still connected");
                assert_eq!(hash, blockhash);
            }
            other => panic!("Expected a retry to peer_b, got: {other:?}"),
        }

        let result = fetcher_handle.await.unwrap();
        assert!(result.is_ok());
    }

    /// A block in flight to the only peer, which disconnects, is parked for
    /// the timed retry: there is no one else to ask.
    #[tokio::test]
    async fn test_block_fetcher_peer_removed_parks_in_flight_with_no_other_peer() {
        let (_block_fetcher_tx, block_fetcher_rx) = create_block_fetcher_channel();
        let (swarm_tx, mut swarm_rx) = mpsc::channel(64);
        let mut fetcher = BlockFetcher::new(block_fetcher_rx, swarm_tx);
        let peer_id = PeerId::random();
        let blockhash = random_blockhash();
        fetcher
            .handle_fetch_blocks(vec![blockhash], peer_id, true)
            .await;
        assert!(matches!(
            swarm_rx.try_recv(),
            Ok(SwarmSend::Request(_, Message::GetData(GetData::Block(_))))
        ));

        fetcher.remove_peer_and_retry_its_blocks(peer_id);
        fetcher.dispatch_pending_requests().await;

        assert!(swarm_rx.try_recv().is_err(), "no peer is left to ask");
        assert!(fetcher.parked.contains_key(&blockhash));
        assert!(!fetcher.is_known(&blockhash), "a later scan can queue it");
        assert!(fetcher.failed_peers.is_empty());
        assert!(fetcher.in_flight.is_empty());
    }

    /// A block a peer answers `NotFound` for is asked of another peer, not
    /// dropped until the next missing-body scan.
    #[tokio::test]
    async fn test_block_fetcher_not_found_retries_from_another_peer() {
        let (block_fetcher_tx, block_fetcher_rx) = create_block_fetcher_channel();
        let (swarm_tx, mut swarm_rx) = mpsc::channel(64);
        let fetcher = BlockFetcher::new(block_fetcher_rx, swarm_tx);
        let peer_a = PeerId::random();
        let peer_b = PeerId::random();
        let blockhash = random_blockhash();
        block_fetcher_tx
            .send(BlockFetcherEvent::PeersUpdated(vec![peer_a, peer_b]))
            .await
            .unwrap();
        block_fetcher_tx
            .send(BlockFetcherEvent::FetchBlocks {
                blockhashes: vec![blockhash],
                peer_id: peer_a,
                use_peer: true,
            })
            .await
            .unwrap();
        let fetcher_handle = tokio::spawn(fetcher.run());
        assert!(matches!(
            swarm_rx.recv().await,
            Some(SwarmSend::Request(peer, Message::GetData(GetData::Block(_)))) if peer == peer_a
        ));

        block_fetcher_tx
            .send(BlockFetcherEvent::BlockNotDelivered {
                blockhash,
                peer_id: peer_a,
            })
            .await
            .unwrap();
        drop(block_fetcher_tx);

        match swarm_rx.recv().await {
            Some(SwarmSend::Request(peer, Message::GetData(GetData::Block(hash)))) => {
                assert_eq!(peer, peer_b, "the retry skips the peer that had no body");
                assert_eq!(hash, blockhash);
            }
            other => panic!("Expected a retry to peer_b, got: {other:?}"),
        }
        assert!(fetcher_handle.await.unwrap().is_ok());
    }

    /// With one peer left that has not failed the block it is asked; when
    /// the last peer fails it too, the block is parked rather than asked of
    /// one of them again.
    #[tokio::test]
    async fn test_block_fetcher_not_found_from_every_peer_parks_the_block() {
        let (_block_fetcher_tx, block_fetcher_rx) = create_block_fetcher_channel();
        let (swarm_tx, mut swarm_rx) = mpsc::channel(64);
        let mut fetcher = BlockFetcher::new(block_fetcher_rx, swarm_tx);
        let peer_a = PeerId::random();
        let peer_b = PeerId::random();
        let blockhash = random_blockhash();
        fetcher.peer_selector.update_peers(vec![peer_a, peer_b]);
        fetcher
            .handle_fetch_blocks(vec![blockhash], peer_a, true)
            .await;
        assert!(matches!(
            swarm_rx.try_recv(),
            Ok(SwarmSend::Request(peer, _)) if peer == peer_a
        ));

        fetcher.handle_block_not_delivered(blockhash, peer_a);
        fetcher.dispatch_pending_requests().await;
        assert!(matches!(
            swarm_rx.try_recv(),
            Ok(SwarmSend::Request(peer, _)) if peer == peer_b
        ));
        assert!(fetcher.parked.is_empty(), "one peer was left to ask");

        fetcher.handle_block_not_delivered(blockhash, peer_b);
        fetcher.dispatch_pending_requests().await;

        assert!(swarm_rx.try_recv().is_err(), "no peer is asked twice");
        assert!(fetcher.parked.contains_key(&blockhash));
        assert!(!fetcher.is_known(&blockhash), "a later scan can queue it");
        assert!(fetcher.failed_peers.is_empty());
        assert!(fetcher.in_flight.is_empty());
    }

    /// A `NotFound` from a peer the request is not in flight to, such as a
    /// late answer after a timeout moved it, leaves the request alone.
    #[tokio::test]
    async fn test_block_fetcher_ignores_not_found_from_a_peer_not_asked() {
        let (_block_fetcher_tx, block_fetcher_rx) = create_block_fetcher_channel();
        let (swarm_tx, mut swarm_rx) = mpsc::channel(64);
        let mut fetcher = BlockFetcher::new(block_fetcher_rx, swarm_tx);
        let peer_a = PeerId::random();
        let peer_b = PeerId::random();
        let blockhash = random_blockhash();
        fetcher.peer_selector.update_peers(vec![peer_a, peer_b]);
        fetcher
            .handle_fetch_blocks(vec![blockhash], peer_a, true)
            .await;
        assert!(swarm_rx.try_recv().is_ok());

        fetcher.handle_block_not_delivered(blockhash, peer_b);
        fetcher.dispatch_pending_requests().await;

        assert!(swarm_rx.try_recv().is_err(), "nothing is re-sent");
        assert_eq!(
            fetcher
                .in_flight
                .get(&blockhash)
                .map(|request| request.peer_id),
            Some(peer_a)
        );
        assert!(fetcher.failed_peers.is_empty());
    }

    /// A `NotFound` for a block this node is not fetching changes nothing.
    #[tokio::test]
    async fn test_block_fetcher_ignores_not_found_for_a_block_not_in_flight() {
        let (_block_fetcher_tx, block_fetcher_rx) = create_block_fetcher_channel();
        let (swarm_tx, mut swarm_rx) = mpsc::channel(64);
        let mut fetcher = BlockFetcher::new(block_fetcher_rx, swarm_tx);
        let peer_id = PeerId::random();
        let blockhash = random_blockhash();
        fetcher.peer_selector.add_peer(peer_id);

        fetcher.handle_block_not_delivered(blockhash, peer_id);
        fetcher.dispatch_pending_requests().await;

        assert!(swarm_rx.try_recv().is_err());
        assert!(!fetcher.is_known(&blockhash));
        assert!(fetcher.parked.is_empty());
        assert!(fetcher.failed_peers.is_empty());
    }

    /// A block the only peer failed waits in `parked` until a full
    /// `PARKED_RETRY_INTERVAL` has passed: one millisecond short, nothing is
    /// asked.
    #[tokio::test]
    async fn test_block_fetcher_parked_block_waits_for_the_retry_interval() {
        let (_block_fetcher_tx, block_fetcher_rx) = create_block_fetcher_channel();
        let (swarm_tx, mut swarm_rx) = mpsc::channel(64);
        let mut fetcher = BlockFetcher::new(block_fetcher_rx, swarm_tx);
        let peer_id = PeerId::random();
        let blockhash = random_blockhash();
        fetcher
            .handle_fetch_blocks(vec![blockhash], peer_id, true)
            .await;
        assert!(swarm_rx.try_recv().is_ok());
        fetcher.handle_block_not_delivered(blockhash, peer_id);
        let parked_at = fetcher.parked[&blockhash];

        fetcher.requeue_parked_blocks(parked_at + PARKED_RETRY_INTERVAL - Duration::from_millis(1));
        fetcher.dispatch_pending_requests().await;

        assert!(swarm_rx.try_recv().is_err());
        assert!(fetcher.parked.contains_key(&blockhash));
        assert!(!fetcher.is_known(&blockhash));
    }

    /// Once `PARKED_RETRY_INTERVAL` has passed, a parked block is asked
    /// again, even of the peer that failed it before: a node that hears no
    /// new headers runs no missing-body scan, so this is what fetches it.
    #[tokio::test]
    async fn test_block_fetcher_parked_block_is_asked_again_after_the_retry_interval() {
        let (_block_fetcher_tx, block_fetcher_rx) = create_block_fetcher_channel();
        let (swarm_tx, mut swarm_rx) = mpsc::channel(64);
        let mut fetcher = BlockFetcher::new(block_fetcher_rx, swarm_tx);
        let peer_id = PeerId::random();
        let blockhash = random_blockhash();
        fetcher
            .handle_fetch_blocks(vec![blockhash], peer_id, true)
            .await;
        assert!(swarm_rx.try_recv().is_ok());
        fetcher.handle_block_not_delivered(blockhash, peer_id);
        let parked_at = fetcher.parked[&blockhash];

        fetcher.requeue_parked_blocks(parked_at + PARKED_RETRY_INTERVAL);
        fetcher.dispatch_pending_requests().await;

        match swarm_rx.try_recv() {
            Ok(SwarmSend::Request(peer, Message::GetData(GetData::Block(hash)))) => {
                assert_eq!(peer, peer_id);
                assert_eq!(hash, blockhash);
            }
            other => panic!("Expected GetData::Block again, got: {other:?}"),
        }
        assert!(fetcher.parked.is_empty());
        assert!(fetcher.is_known(&blockhash));
    }

    /// With one parking slot left a block every peer failed is parked,
    /// filling `parked` to `MAX_PARKED_BLOCKS`.
    #[tokio::test]
    async fn test_block_fetcher_parks_a_failed_block_in_the_last_slot() {
        let (_block_fetcher_tx, block_fetcher_rx) = create_block_fetcher_channel();
        let (swarm_tx, mut swarm_rx) = mpsc::channel(64);
        let mut fetcher = BlockFetcher::new(block_fetcher_rx, swarm_tx);
        let peer_id = PeerId::random();
        let blockhash = random_blockhash();
        let now = Instant::now();
        fetcher
            .parked
            .extend((0..MAX_PARKED_BLOCKS - 1).map(|_| (random_blockhash(), now)));
        fetcher
            .handle_fetch_blocks(vec![blockhash], peer_id, true)
            .await;
        assert!(swarm_rx.try_recv().is_ok());

        fetcher.handle_block_not_delivered(blockhash, peer_id);

        assert_eq!(fetcher.parked.len(), MAX_PARKED_BLOCKS);
        assert!(fetcher.parked.contains_key(&blockhash));
    }

    /// With `MAX_PARKED_BLOCKS` already parked a block every peer failed is
    /// dropped, to be queued again by the next missing-body scan.
    #[tokio::test]
    async fn test_block_fetcher_drops_a_failed_block_when_parked_is_full() {
        let (_block_fetcher_tx, block_fetcher_rx) = create_block_fetcher_channel();
        let (swarm_tx, mut swarm_rx) = mpsc::channel(64);
        let mut fetcher = BlockFetcher::new(block_fetcher_rx, swarm_tx);
        let peer_id = PeerId::random();
        let blockhash = random_blockhash();
        let now = Instant::now();
        fetcher
            .parked
            .extend((0..MAX_PARKED_BLOCKS).map(|_| (random_blockhash(), now)));
        fetcher
            .handle_fetch_blocks(vec![blockhash], peer_id, true)
            .await;
        assert!(swarm_rx.try_recv().is_ok());

        fetcher.handle_block_not_delivered(blockhash, peer_id);

        assert_eq!(fetcher.parked.len(), MAX_PARKED_BLOCKS);
        assert!(!fetcher.parked.contains_key(&blockhash));
        assert!(!fetcher.is_known(&blockhash), "a later scan can queue it");
        assert!(fetcher.failed_peers.is_empty());
    }

    /// A `FetchBlocks` naming a parked block queues it at once, without
    /// waiting for the timed retry: the peer that named it may have it.
    #[tokio::test]
    async fn test_block_fetcher_fetch_blocks_queues_a_parked_block_at_once() {
        let (_block_fetcher_tx, block_fetcher_rx) = create_block_fetcher_channel();
        let (swarm_tx, mut swarm_rx) = mpsc::channel(64);
        let mut fetcher = BlockFetcher::new(block_fetcher_rx, swarm_tx);
        let peer_a = PeerId::random();
        let peer_b = PeerId::random();
        let blockhash = random_blockhash();
        fetcher
            .handle_fetch_blocks(vec![blockhash], peer_a, true)
            .await;
        assert!(swarm_rx.try_recv().is_ok());
        fetcher.handle_block_not_delivered(blockhash, peer_a);
        assert!(fetcher.parked.contains_key(&blockhash));

        fetcher
            .handle_fetch_blocks(vec![blockhash], peer_b, true)
            .await;

        match swarm_rx.try_recv() {
            Ok(SwarmSend::Request(peer, Message::GetData(GetData::Block(hash)))) => {
                assert_eq!(peer, peer_b);
                assert_eq!(hash, blockhash);
            }
            other => panic!("Expected GetData::Block to peer_b, got: {other:?}"),
        }
        assert!(fetcher.parked.is_empty());
    }

    /// A parked block whose body arrives by another path, such as a push, is
    /// no longer parked.
    #[tokio::test]
    async fn test_block_fetcher_completed_block_leaves_parked() {
        let (_block_fetcher_tx, block_fetcher_rx) = create_block_fetcher_channel();
        let (swarm_tx, mut swarm_rx) = mpsc::channel(64);
        let mut fetcher = BlockFetcher::new(block_fetcher_rx, swarm_tx);
        let peer_id = PeerId::random();
        let blockhash = random_blockhash();
        fetcher
            .handle_fetch_blocks(vec![blockhash], peer_id, true)
            .await;
        assert!(swarm_rx.try_recv().is_ok());
        fetcher.handle_block_not_delivered(blockhash, peer_id);
        assert!(fetcher.parked.contains_key(&blockhash));

        fetcher.handle_block_request_completed(blockhash);

        assert!(fetcher.parked.is_empty());
        assert!(!fetcher.is_known(&blockhash));
    }

    /// A block queued for retry whose only peer that had not failed it
    /// disconnects before dispatch is parked at dispatch, not sent to a peer
    /// that failed it.
    #[tokio::test]
    async fn test_block_fetcher_dispatch_parks_a_block_every_remaining_peer_failed() {
        let (_block_fetcher_tx, block_fetcher_rx) = create_block_fetcher_channel();
        let (swarm_tx, mut swarm_rx) = mpsc::channel(64);
        let mut fetcher = BlockFetcher::new(block_fetcher_rx, swarm_tx);
        let peer_a = PeerId::random();
        let peer_b = PeerId::random();
        let blockhash = random_blockhash();
        fetcher.peer_selector.update_peers(vec![peer_a, peer_b]);
        fetcher
            .handle_fetch_blocks(vec![blockhash], peer_a, true)
            .await;
        assert!(swarm_rx.try_recv().is_ok());
        fetcher.handle_block_not_delivered(blockhash, peer_a);
        assert!(fetcher.is_known(&blockhash), "queued for peer_b");

        fetcher.remove_peer_and_retry_its_blocks(peer_b);
        fetcher.dispatch_pending_requests().await;

        assert!(swarm_rx.try_recv().is_err(), "peer_a is not asked again");
        assert!(fetcher.parked.contains_key(&blockhash));
        assert!(!fetcher.is_known(&blockhash));
        assert!(fetcher.pending.is_empty());
        assert!(fetcher.failed_peers.is_empty());
    }

    /// A share-chain peer the fetcher learns from `PeersUpdated` gets the
    /// blocks waiting for a peer, without waiting for the next tick.
    #[tokio::test]
    async fn test_block_fetcher_peers_updated_dispatches_waiting_blocks() {
        let (_block_fetcher_tx, block_fetcher_rx) = create_block_fetcher_channel();
        let (swarm_tx, mut swarm_rx) = mpsc::channel(64);
        let mut fetcher = BlockFetcher::new(block_fetcher_rx, swarm_tx);
        let blockhash = random_blockhash();
        fetcher.queue_blocks(vec![blockhash], None).await;
        assert!(swarm_rx.try_recv().is_err(), "no peer to ask yet");

        let peer_id = PeerId::random();
        fetcher.handle_peers_updated(vec![peer_id]).await;

        match swarm_rx.try_recv() {
            Ok(SwarmSend::Request(peer, Message::GetData(GetData::Block(hash)))) => {
                assert_eq!(peer, peer_id);
                assert_eq!(hash, blockhash);
            }
            other => panic!("Expected GetData::Block to the new peer, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_block_fetcher_peer_removed_no_in_flight_is_noop() {
        let (block_fetcher_tx, block_fetcher_rx) = create_block_fetcher_channel();
        let (swarm_tx, mut swarm_rx) = mpsc::channel(32);
        let fetcher = BlockFetcher::new(block_fetcher_rx, swarm_tx);

        let peer_a = PeerId::random();
        let peer_b = PeerId::random();

        block_fetcher_tx
            .send(BlockFetcherEvent::PeersUpdated(vec![peer_a, peer_b]))
            .await
            .unwrap();

        // Remove a peer with nothing in-flight
        block_fetcher_tx
            .send(BlockFetcherEvent::PeerRemoved(peer_a))
            .await
            .unwrap();

        drop(block_fetcher_tx);

        let fetcher_handle = tokio::spawn(fetcher.run());

        // No requests should be sent
        assert!(
            swarm_rx.try_recv().is_err(),
            "no requests should be sent when removed peer has no in-flight"
        );

        let result = fetcher_handle.await.unwrap();
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_block_fetcher_dedups_across_overlapping_fetch_batches() {
        // FetchBlocks re-sends the full missing set each time, so consecutive
        // batches overlap heavily. Each block must be tracked exactly once
        // across backlog + pending + in_flight, and the `queued` index must
        // match -- no duplicate requests, no quadratic scan.
        let (_block_fetcher_tx, block_fetcher_rx) = create_block_fetcher_channel();
        let (swarm_tx, _swarm_rx) = mpsc::channel(1024);
        let mut fetcher = BlockFetcher::new(block_fetcher_rx, swarm_tx);

        let peer_id = PeerId::random();
        let hashes: Vec<BlockHash> = (0..4).map(|_| random_blockhash()).collect();

        fetcher
            .handle_fetch_blocks(hashes[0..3].to_vec(), peer_id, false)
            .await;
        fetcher
            .handle_fetch_blocks(hashes[1..4].to_vec(), peer_id, false)
            .await;

        assert_eq!(
            fetcher.queued.len(),
            4,
            "queued should hold the 4 distinct hashes"
        );
        let tracked = fetcher.backlog.len() + fetcher.pending.len() + fetcher.in_flight.len();
        assert_eq!(tracked, 4, "no block should be tracked twice");
    }

    #[tokio::test]
    async fn test_block_fetcher_lazy_skips_completed_block() {
        // A block that completed (e.g. arrived via broadcast) may still have a
        // stale entry sitting in a queue. Dispatch must skip it rather than
        // re-request it.
        let (_block_fetcher_tx, block_fetcher_rx) = create_block_fetcher_channel();
        let (swarm_tx, mut swarm_rx) = mpsc::channel(32);
        let mut fetcher = BlockFetcher::new(block_fetcher_rx, swarm_tx);

        let peer_id = PeerId::random();
        let blockhash = random_blockhash();
        fetcher.peer_selector.add_peer(peer_id);

        // Complete the block first, then leave a stale pending entry behind.
        fetcher.handle_block_request_completed(blockhash);
        fetcher.pending.push_back(PendingBlock {
            blockhash,
            preferred_peer: None,
        });

        fetcher.dispatch_pending_requests().await;

        assert!(
            swarm_rx.try_recv().is_err(),
            "a completed block must not be requested"
        );
        assert!(
            fetcher.pending.is_empty(),
            "the stale entry should be drained"
        );
    }

    /// A block no peer named, such as a weak share's parent, is asked of a
    /// peer the fetcher already knows.
    #[tokio::test]
    async fn test_block_fetcher_fetches_a_block_from_any_known_peer() {
        let (block_fetcher_tx, block_fetcher_rx) = create_block_fetcher_channel();
        let (swarm_tx, mut swarm_rx) = mpsc::channel(32);
        let fetcher = BlockFetcher::new(block_fetcher_rx, swarm_tx);
        let peer_id = PeerId::random();
        let blockhash = random_blockhash();
        block_fetcher_tx
            .send(BlockFetcherEvent::PeersUpdated(vec![peer_id]))
            .await
            .unwrap();

        block_fetcher_tx
            .send(BlockFetcherEvent::FetchFromAnyPeer(vec![blockhash]))
            .await
            .unwrap();
        drop(block_fetcher_tx);
        let fetcher_handle = tokio::spawn(fetcher.run());

        match swarm_rx.recv().await.unwrap() {
            SwarmSend::Request(sent_peer, Message::GetData(GetData::Block(requested))) => {
                assert_eq!(sent_peer, peer_id);
                assert_eq!(requested, blockhash);
            }
            other => panic!("Expected SwarmSend::Request with GetData::Block, got: {other:?}"),
        }
        assert!(fetcher_handle.await.unwrap().is_ok());
    }

    #[tokio::test]
    async fn test_block_fetcher_refused_peer_is_excluded_until_disconnect() {
        let (block_fetcher_tx, block_fetcher_rx) = create_block_fetcher_channel();
        let (swarm_tx, mut swarm_rx) = mpsc::channel(32);
        let fetcher = BlockFetcher::new(block_fetcher_rx, swarm_tx);
        let peer_a = PeerId::random();
        let peer_b = PeerId::random();
        let block_1 = random_blockhash();
        let block_2 = random_blockhash();

        let fetcher_handle = tokio::spawn(fetcher.run());
        block_fetcher_tx
            .send(BlockFetcherEvent::PeersUpdated(vec![peer_a, peer_b]))
            .await
            .unwrap();
        block_fetcher_tx
            .send(BlockFetcherEvent::FetchBlocks {
                blockhashes: vec![block_1],
                peer_id: peer_a,
                use_peer: true,
            })
            .await
            .unwrap();
        match swarm_rx.recv().await.unwrap() {
            SwarmSend::Request(sent_peer, Message::GetData(GetData::Block(hash))) => {
                assert_eq!(sent_peer, peer_a);
                assert_eq!(hash, block_1);
            }
            other => panic!("expected request to peer_a, got: {other:?}"),
        }

        // Refuse peer_a: in-flight block_1 must retry on peer_b.
        block_fetcher_tx
            .send(BlockFetcherEvent::PeerRefused(peer_a))
            .await
            .unwrap();
        match swarm_rx.recv().await.unwrap() {
            SwarmSend::Request(sent_peer, Message::GetData(GetData::Block(hash))) => {
                assert_eq!(sent_peer, peer_b);
                assert_eq!(hash, block_1);
            }
            other => panic!("expected retry on peer_b, got: {other:?}"),
        }

        // Complete block_1 so the next backlog batch can dispatch.
        block_fetcher_tx
            .send(BlockFetcherEvent::BlockRequestCompleted(block_1))
            .await
            .unwrap();

        // PeersUpdated and FetchBlocks naming peer_a keep it excluded.
        block_fetcher_tx
            .send(BlockFetcherEvent::PeersUpdated(vec![peer_a, peer_b]))
            .await
            .unwrap();
        block_fetcher_tx
            .send(BlockFetcherEvent::FetchBlocks {
                blockhashes: vec![block_2],
                peer_id: peer_a,
                use_peer: true,
            })
            .await
            .unwrap();
        match swarm_rx.recv().await.unwrap() {
            SwarmSend::Request(sent_peer, Message::GetData(GetData::Block(hash))) => {
                assert_eq!(sent_peer, peer_b);
                assert_eq!(hash, block_2);
            }
            other => panic!("expected peer_b while peer_a refused, got: {other:?}"),
        }
        block_fetcher_tx
            .send(BlockFetcherEvent::BlockRequestCompleted(block_2))
            .await
            .unwrap();

        // Disconnect clears refusal, restoring eligibility when peer_a rejoins.
        block_fetcher_tx
            .send(BlockFetcherEvent::PeerRemoved(peer_a))
            .await
            .unwrap();
        block_fetcher_tx
            .send(BlockFetcherEvent::PeersUpdated(vec![peer_a]))
            .await
            .unwrap();
        let block_3 = random_blockhash();
        block_fetcher_tx
            .send(BlockFetcherEvent::FetchBlocks {
                blockhashes: vec![block_3],
                peer_id: peer_a,
                use_peer: true,
            })
            .await
            .unwrap();
        match swarm_rx.recv().await.unwrap() {
            SwarmSend::Request(sent_peer, Message::GetData(GetData::Block(hash))) => {
                assert_eq!(sent_peer, peer_a);
                assert_eq!(hash, block_3);
            }
            other => panic!("expected peer_a after disconnect reset, got: {other:?}"),
        }

        drop(block_fetcher_tx);
        assert!(fetcher_handle.await.unwrap().is_ok());
    }

    #[tokio::test]
    async fn test_block_fetcher_deep_split_stopped_clears_and_stops_dispatch() {
        let (block_fetcher_tx, block_fetcher_rx) = create_block_fetcher_channel();
        let (swarm_tx, mut swarm_rx) = mpsc::channel(32);
        let fetcher = BlockFetcher::new(block_fetcher_rx, swarm_tx);
        let peer_a = PeerId::random();
        let block_1 = random_blockhash();

        let fetcher_handle = tokio::spawn(fetcher.run());
        block_fetcher_tx
            .send(BlockFetcherEvent::PeersUpdated(vec![peer_a]))
            .await
            .unwrap();
        block_fetcher_tx
            .send(BlockFetcherEvent::DeepSplitStopped)
            .await
            .unwrap();
        block_fetcher_tx
            .send(BlockFetcherEvent::FetchBlocks {
                blockhashes: vec![block_1],
                peer_id: peer_a,
                use_peer: true,
            })
            .await
            .unwrap();
        drop(block_fetcher_tx);
        assert!(fetcher_handle.await.unwrap().is_ok());
        assert!(swarm_rx.try_recv().is_err());
    }
}
