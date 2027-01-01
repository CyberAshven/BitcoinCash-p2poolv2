// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

pub mod block_fetcher;
pub mod peer_block_knowledge;

use self::block_fetcher::{BlockFetcherEvent, BlockFetcherHandle};
use self::peer_block_knowledge::PeerBlockKnowledge;
use crate::config::NetworkConfig;
use crate::node::SwarmSend;
use crate::node::behaviour::request_response::RequestResponseEvent;
use crate::node::messages::{GetData, InventoryMessage, Message, OUT_OF_BAND_MESSAGE_VERSION};
use crate::node::p2p_message_handlers::receivers::block_receiver::BlockReceiverHandle;
use crate::node::p2p_message_handlers::receivers::share_without_payouts::{
    CoinbaseRebuilder, RebuildCounts,
};
use crate::node::p2p_message_handlers::senders::share_block::ShareRelayBytes;
use crate::node::request_sender::RequestSender;
use crate::node::response_worker::{ResponseWorkerEvent, ResponseWorkerSender};
use crate::node::validation_worker::ValidationSender;
use crate::node::weak_share_fetch::WeakFetchEvent;
use crate::node::weak_share_worker::WeakShareEventSender;
use crate::out_of_band::notes::NotesHandle;
use crate::service::PeerHandle;
use crate::service::p2p_service::RequestContext;
use crate::service::spawn_peer_service;
#[cfg(test)]
#[mockall_double::double]
use crate::shares::chain::chain_store_handle::ChainStoreHandle;
#[cfg(not(test))]
use crate::shares::chain::chain_store_handle::ChainStoreHandle;
use crate::shares::transaction_pool::ShareTransactionPool;
use crate::shares::validation::ShareValidator;
use crate::shares::weak_pool::WeakPool;
use crate::utils::time_provider::SystemTimeProvider;
use libp2p::PeerId;
use libp2p::request_response::ResponseChannel;
use libp2p::swarm::ConnectionId;
use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tracing::{debug, error, warn};

/// Handles request-response events from the libp2p network.
///
/// Generic over the channel type `C` to allow testing with substitute
/// types.  In production, `C` is `ResponseChannel<Message>` from
/// libp2p. In tests, `C` can be any `Send + Sync` type such as
/// `oneshot::Sender<Message>`.
///
/// We need to do this as ResponseChannel is an opaque type and we
/// can't write tests for modules that directly use these types.
///
/// Each connected peer gets a dedicated service task with its own
/// rate limiter. Inbound requests are forwarded to the peer's task
/// via a bounded channel. Responses are handled directly without
/// the service layers since they are solicited by us and do not
/// need peer-protection middleware.
pub struct RequestResponseHandler<C: Send + Sync> {
    peer_handles: HashMap<PeerId, PeerHandle<C, SystemTimeProvider>>,
    /// The tasks behind `peer_handles`, and those of peers that left which
    /// still finish what they were sent.
    peer_services: JoinSet<()>,
    max_requests_per_second: u64,
    chain_store_handle: ChainStoreHandle,
    swarm_tx: mpsc::Sender<SwarmSend<C>>,
    block_fetcher_handle: BlockFetcherHandle,
    validation_tx: ValidationSender,
    block_receiver_handle: BlockReceiverHandle,
    peer_block_knowledge: PeerBlockKnowledge,
    share_validator: Arc<dyn ShareValidator + Send + Sync>,
    /// Inbound responses are handed to the response worker rather than processed
    /// on the swarm-driver task, keeping the node actor loop free for other events.
    response_worker_handle: ResponseWorkerSender,
    /// Requests sent by this node that failed, for P2P health metrics.
    outbound_failures_total: u64,
    /// Peer requests this node failed to answer, for P2P health metrics.
    inbound_failures_total: u64,
    /// Responses dropped on a full or closed worker queue, for P2P health metrics.
    responses_dropped_total: u64,
    /// Share messages this node relayed and their bytes, for P2P health
    /// metrics.
    share_relay: ShareRelayBytes,
    /// Bitcoin Cash: the pool relayed share transactions go to. `None` on
    /// Bitcoin, which ignores them.
    share_transaction_pool: Option<ShareTransactionPool>,
    /// Bitcoin Cash P2Pool: where relayed weak shares go to be checked
    /// (`node::weak_share_worker`). `None` on Bitcoin and in Hydrapool mode.
    weak_share_tx: Option<WeakShareEventSender>,
    /// Bitcoin Cash: what rebuilds the coinbase of a share relayed without
    /// its payouts. `None` on Bitcoin.
    coinbase_rebuilder: Option<CoinbaseRebuilder>,
    /// Peers that sent this node a handshake. Share-chain traffic goes only
    /// to these, so a peer that connected only to look up addresses, and
    /// so never sent one, gets none.
    handshaken: HashSet<PeerId>,
    /// Peers this node is connected to only through its own Kademlia
    /// lookups. It sends them no handshake and answers theirs without
    /// syncing, so nothing of the share chain is in flight when the lookup
    /// closes.
    lookup_only: HashSet<PeerId>,
    /// Bitcoin Cash P2Pool: the task that trades out-of-band payloads with
    /// the pool. `None` when the service is off.
    notes: Option<NotesHandle>,
    /// Peers whose handshake gave a message version with those messages.
    takes_notes: HashSet<PeerId>,
    /// Peers this node dialed, other than for a lookup.
    dialed: HashSet<PeerId>,
}

/// Implementation of ResponseChannel<Message>, used in production.
/// The only part left out of tests is the type based dispatching. The
/// dispatch.* functions are tested for the generic implementation.
impl RequestResponseHandler<ResponseChannel<Message>> {
    /// Create a new RequestResponseHandler with per-peer service support.
    #[allow(clippy::too_many_arguments)] // wiring constructor: each parameter is a distinct collaborator, a params struct would only move the list
    pub fn new(
        network_config: NetworkConfig,
        chain_store_handle: ChainStoreHandle,
        swarm_tx: mpsc::Sender<SwarmSend<ResponseChannel<Message>>>,
        block_fetcher_handle: BlockFetcherHandle,
        validation_tx: ValidationSender,
        block_receiver_handle: BlockReceiverHandle,
        share_validator: Arc<dyn ShareValidator + Send + Sync>,
        response_worker_handle: ResponseWorkerSender,
        share_transaction_pool: Option<ShareTransactionPool>,
    ) -> Self {
        Self {
            peer_handles: HashMap::new(),
            peer_services: JoinSet::new(),
            max_requests_per_second: network_config.max_requests_per_second,
            chain_store_handle,
            swarm_tx,
            block_fetcher_handle,
            validation_tx,
            block_receiver_handle,
            peer_block_knowledge: PeerBlockKnowledge::default(),
            share_validator,
            response_worker_handle,
            outbound_failures_total: 0,
            inbound_failures_total: 0,
            responses_dropped_total: 0,
            share_relay: ShareRelayBytes::default(),
            share_transaction_pool,
            weak_share_tx: None,
            coinbase_rebuilder: None,
            handshaken: HashSet::new(),
            lookup_only: HashSet::new(),
            notes: None,
            takes_notes: HashSet::new(),
            dialed: HashSet::new(),
        }
    }

    /// Rebuild the coinbases of shares peers relay without their payouts
    /// with `coinbase_rebuilder`. Without it such a share is asked for whole.
    pub fn set_coinbase_rebuilder(&mut self, coinbase_rebuilder: CoinbaseRebuilder) {
        self.coinbase_rebuilder = Some(coinbase_rebuilder);
    }

    /// Send the weak shares peers relay to `weak_share_tx`, the weak share
    /// worker's channel. Without it they are acknowledged and dropped.
    pub fn set_weak_share_sender(&mut self, weak_share_tx: WeakShareEventSender) {
        self.weak_share_tx = Some(weak_share_tx);
    }

    /// Trade out-of-band payloads with the peers through `notes`. Without it
    /// their messages are answered as by a node that has none.
    pub fn set_notes(&mut self, notes: NotesHandle) {
        self.notes = Some(notes);
    }

    /// Handle a request-response event from the libp2p network.
    ///
    /// Inbound requests are dispatched through the Tower service
    /// stack (rate limiting, inactivity tracking). If the service is
    /// not ready within 1 second, the peer is disconnected.
    ///
    /// Inbound responses are dispatched directly to handle_response
    /// without the service layers.
    pub fn handle_event(
        &mut self,
        event: RequestResponseEvent,
        request_sender: &mut impl RequestSender,
    ) -> Result<(), Box<dyn Error>> {
        match event {
            RequestResponseEvent::Message {
                peer,
                connection_id,
                message:
                    libp2p::request_response::Message::Request {
                        request_id: _,
                        request,
                        channel,
                    },
            } => self.dispatch_request(peer, connection_id, request, channel, request_sender),
            RequestResponseEvent::Message {
                peer,
                connection_id,
                message:
                    libp2p::request_response::Message::Response {
                        request_id,
                        response,
                    },
            } => {
                debug!(
                    "Received response {} for request {} from peer {} on connection {}",
                    response, request_id, peer, connection_id
                );
                self.dispatch_response(peer, connection_id, response)
            }
            RequestResponseEvent::OutboundFailure {
                peer,
                connection_id,
                request_id,
                error: failure_error,
            } => {
                self.outbound_failures_total += 1;
                warn!(
                    "Outbound failure from peer {} on connection {}, request_id: {}, error: {:?}",
                    peer, connection_id, request_id, failure_error
                );
                Ok(())
            }
            RequestResponseEvent::InboundFailure {
                peer,
                connection_id,
                request_id,
                error: failure_error,
            } => {
                self.inbound_failures_total += 1;
                warn!(
                    "Inbound failure from peer {} on connection {}, request_id: {}, error: {:?}",
                    peer, connection_id, request_id, failure_error
                );
                Ok(())
            }
            RequestResponseEvent::ResponseSent {
                peer,
                connection_id,
                request_id,
            } => {
                debug!(
                    "Response sent to peer {} on connection {}, request_id: {}",
                    peer, connection_id, request_id
                );
                Ok(())
            }
        }
    }
}

/// Generic implementation. The dispatch.* functions can be tested as
/// here we don't depend on the the tokio opaque types.
impl<C: Send + Sync + 'static> RequestResponseHandler<C> {
    /// Returns a reference to the peer block knowledge tracker.
    pub fn peer_block_knowledge(&self) -> &PeerBlockKnowledge {
        &self.peer_block_knowledge
    }

    /// Returns a mutable reference to the peer block knowledge tracker.
    ///
    /// Used by the actor to record outbound block broadcasts so that
    /// subsequent broadcast attempts for the same block are suppressed.
    pub fn peer_block_knowledge_mut(&mut self) -> &mut PeerBlockKnowledge {
        &mut self.peer_block_knowledge
    }

    /// Spawn a per-peer service task for a newly connected peer.
    ///
    /// If a handle already exists for this peer (e.g. duplicate
    /// ConnectionEstablished), the old one is replaced and its task
    /// will exit when the dropped sender closes the channel.
    pub fn add_peer(&mut self, peer_id: PeerId) {
        //* Take the services that ended out of the set, which keeps them until then
        while self.peer_services.try_join_next().is_some() {}
        let handle = spawn_peer_service(
            &mut self.peer_services,
            peer_id,
            self.max_requests_per_second,
            self.swarm_tx.clone(),
        );
        self.peer_handles.insert(peer_id, handle);
    }

    /// End the services of all peers, and return when none runs any more.
    /// Requests they had not answered stay unanswered.
    pub(crate) async fn stop_peer_services(&mut self) {
        self.peer_services.shutdown().await;
    }

    /// Mark a peer this node reached only through its own Kademlia lookup.
    pub fn set_lookup_only(&mut self, peer_id: PeerId) {
        self.lookup_only.insert(peer_id);
    }

    /// Mark a peer this node dialed, other than for a lookup.
    pub fn set_dialed(&mut self, peer_id: PeerId) {
        self.dialed.insert(peer_id);
    }

    /// The peer now has a connection that is not a lookup. Returns whether it
    /// was lookup only. A peer that already sent its handshake becomes a
    /// share-chain peer, so the block fetcher is told.
    pub fn clear_lookup_only(&mut self, peer_id: &PeerId) -> bool {
        let was_lookup_only = self.lookup_only.remove(peer_id);
        if was_lookup_only && self.handshaken.contains(peer_id) {
            self.update_block_fetcher_peers();
            self.tell_notes_peer_joined(peer_id);
        }
        was_lookup_only
    }

    /// Tell the notes task of `peer_id`, a new share-chain peer, if its
    /// handshake gave a message version with out-of-band messages.
    fn tell_notes_peer_joined(&self, peer_id: &PeerId) {
        if let Some(notes) = &self.notes
            && self.takes_notes.contains(peer_id)
        {
            notes.peer_joined(*peer_id, self.dialed.contains(peer_id));
        }
    }

    /// The notes service as `peer_id` sees it: none unless its handshake gave
    /// a message version with this node's out-of-band messages. An older peer
    /// may ask for notes too, but takes their signatures for bad ones and
    /// would stop listening to this node.
    fn notes_for(&self, peer_id: &PeerId) -> Option<NotesHandle> {
        self.notes
            .clone()
            .filter(|_| self.takes_notes.contains(peer_id))
    }

    /// Send the block fetcher the share-chain peers, so blocks with no
    /// preferred peer are fetched round robin over all of them, not only
    /// over the peers whose headers or shares led to a fetch.
    ///
    /// `try_send`, as in `remove_peer`: this runs on the node's event loop.
    /// A full or closed channel only delays the update to the next handshake.
    fn update_block_fetcher_peers(&self) {
        let mut peers = Vec::with_capacity(self.handshaken.len());
        peers.extend(
            self.handshaken
                .iter()
                .filter(|peer_id| !self.lookup_only.contains(peer_id))
                .copied(),
        );
        if let Err(send_error) = self
            .block_fetcher_handle
            .try_send(BlockFetcherEvent::PeersUpdated(peers))
        {
            warn!("Failed to send share-chain peers to the block fetcher: {send_error}");
        }
    }

    /// Whether share-chain traffic goes to the peer: it sent a handshake and
    /// is not connected only through this node's lookup.
    pub fn is_share_chain_peer(&self, peer_id: &PeerId) -> bool {
        self.handshaken.contains(peer_id) && !self.lookup_only.contains(peer_id)
    }

    /// Requests sent by this node that failed, since start.
    pub fn outbound_failures_total(&self) -> u64 {
        self.outbound_failures_total
    }

    /// Peer requests this node failed to answer, since start.
    pub fn inbound_failures_total(&self) -> u64 {
        self.inbound_failures_total
    }

    /// Responses dropped on a full or closed worker queue, since start.
    pub fn responses_dropped_total(&self) -> u64 {
        self.responses_dropped_total
    }

    /// Add what one share broadcast sent to the totals since start.
    pub fn record_share_relay(&mut self, sent: ShareRelayBytes) {
        self.share_relay += sent;
    }

    /// Share messages relayed and their bytes, since start.
    pub fn share_relay(&self) -> ShareRelayBytes {
        self.share_relay
    }

    /// How the rebuilds of shares relayed without their payouts went, since
    /// start; none on Bitcoin.
    pub fn share_rebuilds(&self) -> RebuildCounts {
        self.coinbase_rebuilder
            .as_ref()
            .map(CoinbaseRebuilder::counts)
            .unwrap_or_default()
    }

    /// The weak pool relayed weak shares go to, which a share about to be
    /// relayed asks how long it has held each weak share. `None` on Bitcoin
    /// and in Hydrapool mode.
    pub fn weak_pool(&self) -> Option<WeakPool> {
        self.weak_share_tx.as_ref().map(WeakShareEventSender::pool)
    }

    /// Responses waiting in the response worker queue.
    pub fn response_queue_depth(&self) -> u64 {
        (self.response_worker_handle.max_capacity() - self.response_worker_handle.capacity()) as u64
    }

    /// Whether the peer has a request service.
    #[cfg(test)]
    pub(crate) fn has_peer(&self, peer_id: &PeerId) -> bool {
        self.peer_handles.contains_key(peer_id)
    }

    /// Remove all state for a disconnected peer.
    ///
    /// Drops the peer handle, which closes the channel and causes
    /// the peer's service task to exit. Also removes peer block
    /// knowledge and notifies the block fetcher so it stops sending
    /// requests to this peer.
    pub fn remove_peer(&mut self, peer_id: &PeerId) {
        self.peer_handles.remove(peer_id);
        self.handshaken.remove(peer_id);
        self.lookup_only.remove(peer_id);
        self.dialed.remove(peer_id);
        if self.takes_notes.remove(peer_id)
            && let Some(notes) = &self.notes
        {
            notes.peer_left(*peer_id);
        }
        self.peer_block_knowledge.remove_peer(peer_id);
        // try_send, not an awaited send: this runs on the node's event loop, so
        // it must not block. A full or closed fetcher channel is tolerable --
        // its in-flight requests to the peer time out and are retried, and the
        // PeersUpdated snapshot re-syncs the selector.
        if let Err(send_error) = self
            .block_fetcher_handle
            .try_send(BlockFetcherEvent::PeerRemoved(*peer_id))
        {
            warn!("Failed to notify block fetcher of peer removal for {peer_id}: {send_error}");
        }
    }

    /// Records which blocks a peer knows about based on a message.
    ///
    /// Called before dispatching both requests and responses so that
    /// subsequent inv sends can avoid redundant announcements.
    fn record_peer_knowledge(&mut self, peer: &PeerId, message: &Message) {
        match message {
            Message::Inventory(InventoryMessage::BlockHashes(hashes)) => {
                for hash in hashes {
                    self.peer_block_knowledge.record_block_known(peer, *hash);
                }
            }
            Message::ShareBlock(block, _) => {
                self.peer_block_knowledge
                    .record_block_known(peer, block.block_hash());
            }
            Message::ShareWithWeakHashes(share, _) => {
                self.peer_block_knowledge
                    .record_block_known(peer, share.block_hash());
            }
            Message::ShareWithoutPayouts(share, _) => {
                self.peer_block_knowledge
                    .record_block_known(peer, share.block_hash());
            }
            _ => {}
        }
    }

    /// Dispatch an inbound request to the peer's service task.
    ///
    /// Records peer block knowledge, then forwards the request
    /// context to the peer's channel via try_send. A share-chain peer's
    /// first handshake also sends the block fetcher the share-chain peers.
    ///
    /// `connection_id` identifies the libp2p connection the request arrived on
    /// and is logged with each failure, so a peer with several concurrent
    /// connections can be told apart in the logs.
    ///
    /// - Full: peer is overwhelming us, disconnect.
    /// - Closed: task exited (rate limit or error), remove the stale
    ///   handle so the next request spawns a fresh one.
    /// - No handle: create one on the fly (defensive fallback).
    fn dispatch_request(
        &mut self,
        peer: PeerId,
        connection_id: ConnectionId,
        request: Message,
        channel: C,
        request_sender: &mut impl RequestSender,
    ) -> Result<(), Box<dyn Error>> {
        self.record_peer_knowledge(&peer, &request);

        if let Message::Handshake(handshake) = &request {
            let first_handshake = self.handshaken.insert(peer);
            if handshake
                .message_version
                .is_some_and(|version| version >= OUT_OF_BAND_MESSAGE_VERSION)
            {
                self.takes_notes.insert(peer);
            }
            // A peer this node reached only to look up addresses: answer its
            // handshake so its request completes, but start no sync, so no
            // share-chain request is in flight when the lookup closes.
            if self.lookup_only.contains(&peer) {
                debug!(
                    "Handshake from lookup-only peer {peer} on connection {connection_id}, not syncing"
                );
                if let Err(send_error) = self
                    .swarm_tx
                    .try_send(SwarmSend::Response(channel, Message::Ack))
                {
                    warn!("Failed to ack the handshake of lookup-only peer {peer}: {send_error}");
                }
                return Ok(());
            }
            if first_handshake {
                self.update_block_fetcher_peers();
                self.tell_notes_peer_joined(&peer);
            }
        }

        let ctx = RequestContext::<C, _> {
            peer,
            request,
            chain_store_handle: self.chain_store_handle.clone(),
            response_channel: channel,
            swarm_tx: self.swarm_tx.clone(),
            time_provider: SystemTimeProvider,
            block_fetcher_handle: self.block_fetcher_handle.clone(),
            validation_tx: self.validation_tx.clone(),
            block_receiver_handle: self.block_receiver_handle.clone(),
            share_validator: self.share_validator.clone(),
            share_transaction_pool: self.share_transaction_pool.clone(),
            weak_share_tx: self.weak_share_tx.clone(),
            coinbase_rebuilder: self.coinbase_rebuilder.clone(),
            notes: self.notes_for(&peer),
        };

        let peer_handle = match self.peer_handles.get(&peer) {
            Some(handle) => handle,
            None => {
                warn!(
                    "No service handle for peer {} on connection {}, creating one on the fly",
                    peer, connection_id
                );
                self.add_peer(peer);
                self.peer_handles.get(&peer).unwrap()
            }
        };

        match peer_handle.try_send(ctx) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                error!(
                    "Peer {} service channel full on connection {}, disconnecting",
                    peer, connection_id
                );
                request_sender.disconnect_peer(peer);
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                warn!(
                    "Peer {} service task exited on connection {}, removing stale handle",
                    peer, connection_id
                );
                self.peer_handles.remove(&peer);
            }
        }

        Ok(())
    }

    /// A weak-share body or a `NotFound` for one, or `response` when it is
    /// some other message. The body and the `NotFound` are what a fetch
    /// asked for, so they go to the weak-share worker instead of the
    /// response worker.
    #[allow(clippy::result_large_err)]
    fn weak_fetch_event(peer: PeerId, response: Message) -> Result<WeakFetchEvent, Message> {
        match response {
            Message::WeakShare(weak_share) => Ok(WeakFetchEvent::Body { peer, weak_share }),
            Message::NotFound(GetData::WeakShare(hash)) => Ok(WeakFetchEvent::NotFound { hash }),
            other => Err(other),
        }
    }

    /// Dispatch a response by calling handle_response directly.
    ///
    /// Records peer block knowledge before processing. Responses bypass
    /// the Tower service layers (rate limiting, inactivity tracking)
    /// because they are solicited by us and libp2p only delivers them
    /// for matching outstanding requests.
    ///
    /// `connection_id` identifies the libp2p connection the response arrived
    /// on and is logged on the error path.
    fn dispatch_response(
        &mut self,
        peer: PeerId,
        connection_id: ConnectionId,
        response: Message,
    ) -> Result<(), Box<dyn Error>> {
        self.record_peer_knowledge(&peer, &response);

        // The weak shares a share relayed by hash lacked go to the share
        // waiting for them, not to the response worker.
        let response = match (response, self.weak_share_tx.as_ref()) {
            (Message::CarriedWeakShares(share_hash, weak_shares), Some(sender)) => {
                if !sender.fill().answer(peer, share_hash, weak_shares) {
                    debug!("No share waits for weak shares of {share_hash} from {peer}");
                }
                return Ok(());
            }
            (response, _) => response,
        };

        // Out-of-band answers go to the task that asked.
        let response = match response {
            Message::OutOfBand(answer) => {
                if let Some(notes) = &self.notes {
                    notes.answered(peer, answer);
                }
                return Ok(());
            }
            other => other,
        };

        // A weak-share fetch is a queue send, not a header walk, so it does
        // not go to the response worker. A node with no weak pool leaves the
        // message on that path. `is_some` ends before the message is moved,
        // so the later send on the response worker can borrow `self`.
        let response = if self.weak_share_tx.is_some() {
            match Self::weak_fetch_event(peer, response) {
                Ok(event) => {
                    if let Some(sender) = self.weak_share_tx.as_ref()
                        && sender.try_send_fetch(event).is_err()
                    {
                        debug!("Weak fetch queue full, dropping response from {peer}");
                    }
                    return Ok(());
                }
                Err(response) => response,
            }
        } else {
            response
        };

        // Hand the response to the response worker rather than processing it
        // here: handle_response can be heavy (a ShareHeaders batch runs many
        // organise_header calls) and this runs on the swarm-driver task. A full
        // or closed channel drops the response; every response kind has a retry
        // path (header sync re-requests, the fetcher's request timeout).
        let message_type = response.message_type();
        match self
            .response_worker_handle
            .try_send(ResponseWorkerEvent { peer, response })
        {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.responses_dropped_total += 1;
                warn!(
                    "Response worker channel full on connection {}, dropping {} from peer {}",
                    connection_id, message_type, peer
                );
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.responses_dropped_total += 1;
                warn!(
                    "Response worker channel closed on connection {}, dropping {} from peer {}",
                    connection_id, message_type, peer
                );
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
