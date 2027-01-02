// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

#[cfg(test)]
#[mockall_double::double]
use crate::accounting::payout::sharechain_pplns::PplnsWindow;
#[cfg(not(test))]
use crate::accounting::payout::sharechain_pplns::PplnsWindow;
use crate::accounting::payout::sharechain_pplns::pplns_window::ChainDepths;
use crate::accounting::payout::simple_pplns::SimplePplnsShare;
use crate::accounting::stats::metrics::MetricsHandle;
use crate::command::Command;
use crate::config::{BitcoinCashNetwork, Chain, Config, PoolMode};
use crate::monitoring_events::MonitoringEventSender;
use crate::node::Node;
use crate::node::SwarmSend;
use crate::node::bch_header_feeder::{BchHeaderFeeder, FIRST_SYNC_LIMIT};
use crate::node::dns_seeds;
use crate::node::emission_worker::EmissionWorker;
use crate::node::fixed_seeds;
use crate::node::found_block_verifier::FoundBlockVerifier;
use crate::node::messages::{InventoryMessage, Message};
use crate::node::nostr_seeds;
use crate::node::organise_worker::{
    OrganiseWorker, create_candidate_changed_signal, create_organise_channel,
};
use crate::node::p2p_health::P2pHealth;
use crate::node::p2p_message_handlers::receivers::block_receiver::{
    BlockReceiver, create_block_receiver_channel,
};
use crate::node::p2p_message_handlers::receivers::share_without_payouts::CoinbaseRebuilder;
use crate::node::p2p_message_handlers::senders::build_getheaders_message;
use crate::node::p2p_message_handlers::senders::send_share_block_broadcast;
use crate::node::p2p_message_handlers::senders::share_block::weak_shares_to_prefill;
use crate::node::payout_tree_executor::{
    PayoutTreeExecutor, PayoutTreeSender, payout_tree_channel,
};
use crate::node::payout_tree_folder::PayoutTreeFolder;
use crate::node::peer_book;
use crate::node::request_response_handler::block_fetcher::{
    BlockFetcher, BlockFetcherEvent, BlockFetcherHandle, create_block_fetcher_channel,
};
use crate::node::request_sender::RequestSender;
use crate::node::response_worker::{ResponseWorker, create_response_worker_channel};
use crate::node::unknown_pool_blocks::UnknownPoolBlockWatcher;
use crate::node::upgrade_watch::UpgradeWatcher;
use crate::node::validation_worker::{ValidationWorker, create_validation_channel};
use crate::node::weak_share_worker::{WeakShareNetwork, WeakShareWorker};
use crate::out_of_band::notes::NotesNetwork;
#[cfg(test)]
#[mockall_double::double]
use crate::pool_difficulty::PoolDifficulty;
#[cfg(not(test))]
use crate::pool_difficulty::PoolDifficulty;
use crate::shares::bch_asert::TickSchedule;
#[cfg(test)]
#[mockall_double::double]
use crate::shares::chain::chain_store_handle::ChainStoreHandle;
#[cfg(not(test))]
use crate::shares::chain::chain_store_handle::ChainStoreHandle;
use crate::shares::transaction_pool::{
    PoolRejection, RelayReceiver, RelayTransaction, ShareTransactionPool, SubmitOutcome,
    TransactionSource,
};
use crate::shares::validation::{DefaultShareValidator, ShareValidator};
use crate::shares::weak::{WEAK_CAP, WeakShare};
use crate::shares::weak_pool::{
    MAX_POOL_WEAK_SHARES, RelayWeakShare, WeakPool, WeakPoolStats, WeakRelayReceiver, now_millis,
};
use crate::stratum::emission::EmissionReceiver;
use crate::stratum::work::coinbase_tag::ShareChainId;
use crate::stratum::work::notify::{NotifyCmd, NotifySender};
use bitcoin::BlockHash;
use bitcoindrpc::BitcoindRpcClient;
use libp2p::PeerId;
use libp2p::futures::StreamExt;
use libp2p::request_response::ResponseChannel;
use libp2p::swarm::SwarmEvent;
use std::collections::{HashMap, HashSet, VecDeque};
use std::error::Error;
use std::ops::ControlFlow;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::task::{AbortHandle, JoinSet};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

/// How long a stop waits for the shares that miners found before it to be
/// stored. Each takes some milliseconds. A store that is gone takes none.
const LAST_SHARES_WAIT: Duration = Duration::from_secs(5);

/// NodeHandle provides an interface to interact with a Node running in a separate task
#[derive(Clone)]
#[allow(dead_code)]
pub struct NodeHandle {
    // The channel to send commands to the Node Actor
    command_tx: mpsc::Sender<Command>,
    /// Bitcoin Cash: the share transaction pool the node relays and mines
    /// from. `None` on Bitcoin.
    share_transaction_pool: Option<ShareTransactionPool>,
    /// Bitcoin Cash P2Pool: the weak pool the node checks, relays and carries
    /// weak shares from, read for `/metrics`. `None` on Bitcoin and in
    /// Hydrapool mode.
    weak_pool: Option<WeakPool>,
}

/// Why `NodeHandle::submit_share_transaction` did not take a transaction.
#[derive(Debug, thiserror::Error)]
pub enum ShareTransactionSubmitError {
    /// This node keeps no share transaction pool: it is on Bitcoin.
    #[error("this node does not take share transactions")]
    NoPool,
    /// The pool checked the transaction and refused it.
    #[error(transparent)]
    Rejected(#[from] PoolRejection),
}

#[allow(dead_code)]
impl NodeHandle {
    /// Create a new Node and return a handle to interact with it
    ///
    /// On Bitcoin Cash `share_transactions` is the share transaction pool and
    /// the receiver of the transactions it accepts, which the node relays to
    /// its peers; Bitcoin passes `None`. `notes` trades out-of-band payloads
    /// with the peers; a node without the service passes `None`.
    #[allow(clippy::too_many_arguments)] // wiring constructor: each parameter is a distinct collaborator, a params struct would only move the list
    pub async fn new(
        config: Config,
        chain_store_handle: ChainStoreHandle,
        emissions_rx: EmissionReceiver,
        metrics: MetricsHandle,
        monitoring_event_sender: MonitoringEventSender,
        notify_tx: NotifySender,
        pplns_window: Arc<RwLock<PplnsWindow>>,
        share_transactions: Option<(ShareTransactionPool, RelayReceiver)>,
        weak_shares: Option<WeakShareNetwork>,
        notes: Option<NotesNetwork>,
    ) -> Result<(Self, oneshot::Receiver<()>), Box<dyn Error + Send + Sync>> {
        let (command_tx, command_rx) = mpsc::channel::<Command>(32);
        let (share_transaction_pool, relay_rx) = match share_transactions {
            Some((pool, relay_rx)) => (Some(pool), Some(relay_rx)),
            None => (None, None),
        };
        let weak_pool = weak_shares.as_ref().map(|network| network.pool.clone());
        // Mining on the current chain: learn BCHN's headers before dialing
        // peers, so the share bodies they send find their BCH prevs known.
        if config.stratum.chain == Chain::BitcoinCash {
            let client = BitcoindRpcClient::new(
                &config.bitcoinrpc.url,
                &config.bitcoinrpc.username,
                &config.bitcoinrpc.password,
            )?;
            BchHeaderFeeder::new(
                client,
                chain_store_handle.clone(),
                config.stratum.bitcoin_cash_network,
            )
            .first_sync(FIRST_SYNC_LIMIT)
            .await;
        }
        let (node_actor, stopping_rx) = NodeActor::new(
            config,
            chain_store_handle,
            command_rx,
            emissions_rx,
            metrics,
            monitoring_event_sender,
            notify_tx,
            pplns_window,
            share_transaction_pool.clone(),
            relay_rx,
            weak_shares,
            notes,
        )
        // Returned, not unwrapped as upstream does: a node that may not start
        // (another node on its key or peer book, a file that holds no key)
        // says why and exits, where it panicked.
        .map_err(|error| -> Box<dyn Error + Send + Sync> { error.to_string().into() })?;

        tokio::spawn(async move {
            node_actor.run().await;
        });

        Ok((
            Self {
                command_tx,
                share_transaction_pool,
                weak_pool,
            },
            stopping_rx,
        ))
    }

    /// Bitcoin Cash P2Pool: what the weak pool has done since the node
    /// started and how many weak shares it holds. Read under the pool's own
    /// lock, never through the node actor. `None` on Bitcoin and in Hydrapool
    /// mode, which keep no weak pool.
    pub fn weak_pool_stats(&self) -> Option<WeakPoolStats> {
        self.weak_pool.as_ref().map(WeakPool::stats)
    }

    /// Hand a signed share transaction from `source` to this node's pool,
    /// which checks it against the confirmed share chain, relays it to peers
    /// and mines it.
    pub fn submit_share_transaction(
        &self,
        transaction: bitcoin::Transaction,
        source: TransactionSource,
    ) -> Result<SubmitOutcome, ShareTransactionSubmitError> {
        let pool = self
            .share_transaction_pool
            .as_ref()
            .ok_or(ShareTransactionSubmitError::NoPool)?;
        Ok(pool.submit(transaction, source)?)
    }

    /// Whether the share transaction `txid` waits in this node's pool for a
    /// share to carry it.
    pub fn holds_share_transaction(&self, txid: &bitcoin::Txid) -> bool {
        self.share_transaction_pool
            .as_ref()
            .is_some_and(|pool| pool.contains(txid))
    }

    /// Get a list of connected peers
    pub async fn get_peers(&self) -> Result<Vec<libp2p::PeerId>, Box<dyn Error + Send + Sync>> {
        let (tx, rx) = oneshot::channel();
        self.command_tx.send(Command::GetPeers(tx)).await?;
        match rx.await {
            Ok(peers) => Ok(peers),
            Err(e) => Err(e.into()),
        }
    }

    /// Get the connected peers share-chain traffic goes to: each sent a
    /// handshake and is not reached only through this node's lookup.
    pub async fn get_share_chain_peers(
        &self,
    ) -> Result<Vec<libp2p::PeerId>, Box<dyn Error + Send + Sync>> {
        let (tx, rx) = oneshot::channel();
        self.command_tx
            .send(Command::GetShareChainPeers(tx))
            .await?;
        Ok(rx.await?)
    }

    /// Shutdown the node
    pub async fn shutdown(&self) -> Result<(), Box<dyn Error + Send + Sync>> {
        let (tx, rx) = oneshot::channel();
        self.command_tx.send(Command::Shutdown(tx)).await?;
        match rx.await {
            Ok(_) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    /// Get PPLNS shares with filtering
    pub async fn get_pplns_shares(
        &self,
        query: crate::command::GetPplnsShareQuery,
    ) -> Vec<SimplePplnsShare> {
        let (tx, rx) = oneshot::channel();
        let _ = self
            .command_tx
            .send(Command::GetPplnsShares(query, tx))
            .await;
        rx.await.unwrap_or_default()
    }

    /// Get enriched info for all connected peers.
    pub async fn get_peer_infos(
        &self,
    ) -> Result<Vec<crate::node::connection_tracker::PeerInfoResponse>, Box<dyn Error + Send + Sync>>
    {
        let (tx, rx) = oneshot::channel();
        self.command_tx.send(Command::GetPeerInfos(tx)).await?;
        Ok(rx.await?)
    }

    /// Add an IP to the runtime blocklist.
    pub async fn block_ip(&self, ip: std::net::IpAddr) -> Result<(), Box<dyn Error + Send + Sync>> {
        let (tx, rx) = oneshot::channel();
        self.command_tx.send(Command::BlockIp(ip, tx)).await?;
        Ok(rx.await?)
    }

    /// Remove an IP from the runtime blocklist.
    pub async fn unblock_ip(
        &self,
        ip: std::net::IpAddr,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let (tx, rx) = oneshot::channel();
        self.command_tx.send(Command::UnblockIp(ip, tx)).await?;
        Ok(rx.await?)
    }

    /// Snapshot of P2P health counters.
    pub async fn get_p2p_health(&self) -> Result<P2pHealth, Box<dyn Error + Send + Sync>> {
        let (tx, rx) = oneshot::channel();
        self.command_tx.send(Command::GetP2pHealth(tx)).await?;
        Ok(rx.await?)
    }

    /// List all blocked IPs.
    pub async fn get_blocked_ips(
        &self,
    ) -> Result<Vec<std::net::IpAddr>, Box<dyn Error + Send + Sync>> {
        let (tx, rx) = oneshot::channel();
        self.command_tx.send(Command::GetBlockedIps(tx)).await?;
        Ok(rx.await?)
    }
}

#[cfg(any(test, feature = "test-utils"))]
impl NodeHandle {
    /// Create a stub NodeHandle for tests that responds to commands with defaults.
    pub fn new_for_test() -> Self {
        let (command_tx, mut command_rx) = mpsc::channel::<Command>(32);
        tokio::spawn(async move {
            while let Some(command) = command_rx.recv().await {
                match command {
                    Command::GetPeers(reply) | Command::GetShareChainPeers(reply) => {
                        let _ = reply.send(Vec::new());
                    }
                    Command::Shutdown(reply) => {
                        let _ = reply.send(());
                        return;
                    }
                    Command::GetPplnsShares(_, reply) => {
                        let _ = reply.send(Vec::new());
                    }
                    Command::SendToPeer(_, _, reply) => {
                        let _ = reply.send(Ok(()));
                    }
                    Command::GetPeerInfos(reply) => {
                        let _ = reply.send(Vec::new());
                    }
                    Command::BlockIp(_, reply) => {
                        let _ = reply.send(());
                    }
                    Command::UnblockIp(_, reply) => {
                        let _ = reply.send(());
                    }
                    Command::GetBlockedIps(reply) => {
                        let _ = reply.send(Vec::new());
                    }
                    Command::GetP2pHealth(reply) => {
                        let _ = reply.send(P2pHealth::default());
                    }
                }
            }
        });
        Self {
            command_tx,
            share_transaction_pool: None,
            weak_pool: None,
        }
    }

    /// A stub NodeHandle, as `new_for_test`, whose share transactions go to
    /// `share_transaction_pool`.
    pub fn new_for_test_with_share_transaction_pool(
        share_transaction_pool: ShareTransactionPool,
    ) -> Self {
        Self {
            share_transaction_pool: Some(share_transaction_pool),
            ..Self::new_for_test()
        }
    }

    /// A stub NodeHandle, as `new_for_test`, whose weak pool is `weak_pool`.
    pub fn new_for_test_with_weak_pool(weak_pool: WeakPool) -> Self {
        Self {
            weak_pool: Some(weak_pool),
            ..Self::new_for_test()
        }
    }

    /// Create a stub NodeHandle for tests pre-loaded with a set of generated peers.
    ///
    /// Returns the handle and the string representations of the generated peer IDs
    /// so callers can assert on expected values without depending on libp2p directly.
    pub fn new_for_test_with_peer_count(count: usize) -> (Self, Vec<String>) {
        use crate::node::connection_tracker::{ConnectionDirection, PeerInfoResponse};

        let peer_ids: Vec<libp2p::PeerId> = (0..count)
            .map(|_| {
                libp2p::identity::Keypair::generate_ed25519()
                    .public()
                    .to_peer_id()
            })
            .collect();
        let peer_id_strings: Vec<String> = peer_ids.iter().map(|id| id.to_string()).collect();
        let peer_infos: Vec<PeerInfoResponse> = peer_ids
            .iter()
            .map(|peer_id| PeerInfoResponse {
                peer_id: peer_id.to_string(),
                ip: Some("127.0.0.1".to_string()),
                address: "/ip4/127.0.0.1/tcp/46884".to_string(),
                direction: ConnectionDirection::Outbound,
                connected_secs: 0,
                version: None,
                latency_ms: None,
            })
            .collect();
        let (command_tx, mut command_rx) = mpsc::channel::<Command>(32);
        tokio::spawn(async move {
            while let Some(command) = command_rx.recv().await {
                match command {
                    Command::GetPeers(reply) | Command::GetShareChainPeers(reply) => {
                        let _ = reply.send(peer_ids.clone());
                    }
                    Command::Shutdown(reply) => {
                        let _ = reply.send(());
                        return;
                    }
                    Command::GetPplnsShares(_, reply) => {
                        let _ = reply.send(Vec::new());
                    }
                    Command::SendToPeer(_, _, reply) => {
                        let _ = reply.send(Ok(()));
                    }
                    Command::GetPeerInfos(reply) => {
                        let _ = reply.send(peer_infos.clone());
                    }
                    Command::BlockIp(_, reply) => {
                        let _ = reply.send(());
                    }
                    Command::UnblockIp(_, reply) => {
                        let _ = reply.send(());
                    }
                    Command::GetBlockedIps(reply) => {
                        let _ = reply.send(Vec::new());
                    }
                    Command::GetP2pHealth(reply) => {
                        let _ = reply.send(P2pHealth::default());
                    }
                }
            }
        });
        (
            Self {
                command_tx,
                share_transaction_pool: None,
                weak_pool: None,
            },
            peer_id_strings,
        )
    }
}

#[cfg(test)]
use mockall::mock;

#[cfg(test)]
mock! {
    pub NodeHandle {
        pub async fn new(config: Config, chain_store_handle: ChainStoreHandle) -> Result<(Self, oneshot::Receiver<()>), Box<dyn Error>>;
        pub async fn get_peers(&self) -> Result<Vec<libp2p::PeerId>, Box<dyn Error>>;
        pub async fn get_share_chain_peers(&self) -> Result<Vec<libp2p::PeerId>, Box<dyn Error>>;
        pub async fn shutdown(&self) -> Result<(), Box<dyn Error>>;
        pub async fn send_to_peer(&self, peer_id: libp2p::PeerId, message: Message) -> Result<(), Box<dyn Error>>;
    }

    // Provide a clone implementation for NodeHandle mock double
    impl Clone for NodeHandle {
        fn clone(&self) -> Self {
            Self { command_tx: self.command_tx.clone() }
        }
    }
}

/// Peer-sourced weak-share hashes waiting to be announced.
///
/// The pool holds at most [`MAX_POOL_WEAK_SHARES`]. Announcing more than
/// that cannot be served for long, so the oldest hash is dropped. One hash
/// is queued once.
const MAX_PENDING_WEAK_ANNOUNCEMENTS: usize = MAX_POOL_WEAK_SHARES;

/// How often pending weak-share hashes are announced.
///
/// One inventory carries [`WEAK_CAP`] hashes. At 200ms that is 3,200 hashes
/// a second per peer, enough for a chain finding weak shares 4,096 times as
/// fast as shares, the most the asks allow (`R_ASK_MAX`).
pub(crate) const WEAK_ANNOUNCE_INTERVAL: Duration = Duration::from_millis(200);

struct PendingWeakAnnouncement {
    hash: BlockHash,
    source: PeerId,
}

struct PendingWeakAnnouncements {
    order: VecDeque<PendingWeakAnnouncement>,
    queued: HashSet<BlockHash>,
}

/// What to do with a weak share the pool accepted.
#[allow(clippy::large_enum_variant)]
enum WeakShareRelayPlan {
    /// This node found it. Send the body to every connected peer.
    Push(WeakShare),
    /// A peer sent it. The hash is queued for the next inventory.
    Announce,
}

impl PendingWeakAnnouncements {
    fn new() -> Self {
        Self {
            order: VecDeque::new(),
            queued: HashSet::new(),
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.order.len()
    }

    #[cfg(test)]
    fn contains(&self, hash: &BlockHash) -> bool {
        self.queued.contains(hash)
    }

    /// Queue `hash` from `source`. A hash already queued is left where it is.
    /// Past [`MAX_PENDING_WEAK_ANNOUNCEMENTS`], the oldest hash is dropped.
    /// The share stays in the pool either way.
    fn enqueue(&mut self, hash: BlockHash, source: PeerId) {
        if self.queued.contains(&hash) {
            return;
        }
        while self.order.len() >= MAX_PENDING_WEAK_ANNOUNCEMENTS {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.queued.remove(&oldest.hash);
        }
        self.queued.insert(hash);
        self.order
            .push_back(PendingWeakAnnouncement { hash, source });
    }

    /// Drain at most [`WEAK_CAP`] hashes. For each peer, the hashes that peer
    /// did not send. An empty list is omitted: that peer already has every
    /// hash in this batch. Drained hashes are not announced again.
    fn flush(&mut self, peers: &[PeerId]) -> Vec<(PeerId, Vec<BlockHash>)> {
        // Nobody is connected, so keep the hashes for a later tick. Draining
        // them here would drop announcements that a peer joining this
        // interval could still receive.
        if peers.is_empty() {
            return Vec::new();
        }
        let mut batch = Vec::new();
        while batch.len() < WEAK_CAP {
            let Some(announcement) = self.order.pop_front() else {
                break;
            };
            self.queued.remove(&announcement.hash);
            batch.push(announcement);
        }
        peers
            .iter()
            .filter_map(|peer| {
                let hashes: Vec<BlockHash> = batch
                    .iter()
                    .filter(|announcement| announcement.source != *peer)
                    .map(|announcement| announcement.hash)
                    .collect();
                if hashes.is_empty() {
                    None
                } else {
                    Some((*peer, hashes))
                }
            })
            .collect()
    }
}

/// A weak share this node found is pushed whole. One a peer sent is queued
/// by its proof-of-work hash, so the body is not sent again.
fn plan_weak_share_relay(
    pending: &mut PendingWeakAnnouncements,
    relay: RelayWeakShare,
) -> WeakShareRelayPlan {
    match relay.source {
        Some(peer) => {
            pending.enqueue(relay.weak_share.pow_hash(), peer);
            WeakShareRelayPlan::Announce
        }
        None => WeakShareRelayPlan::Push(relay.weak_share),
    }
}

/// Why the node actor loop stopped.
enum StopReason {
    /// A `Command::Shutdown`; acknowledged on its reply channel after teardown.
    Requested(oneshot::Sender<()>),
    /// The actor stopped on its own: a worker failed or a channel closed.
    Fatal,
}

/// How a worker ended: with its own result, or by a panic or an abort.
type WorkerExit = Result<(tokio::task::Id, Result<(), String>), tokio::task::JoinError>;

/// End all workers. Returns when none runs any more, with the exits of those
/// that came to an end of their own meanwhile, such as a failure.
///
/// A worker that is aborted while it runs goes on to its next pause, and a
/// send to a worker that is gone fails without one. So the ones of
/// `stop_first` end one after the other, each before those it sends to. The
/// others end together after them.
async fn stop_workers(
    workers: &mut JoinSet<Result<(), String>>,
    stop_first: &[AbortHandle],
) -> Vec<WorkerExit> {
    let mut exits = Vec::with_capacity(workers.len());
    for worker in stop_first {
        worker.abort();
        wait_for(worker, workers, &mut exits).await;
    }
    workers.abort_all();
    while let Some(exit) = workers.join_next_with_id().await {
        exits.push(exit);
    }
    exits.retain(|exit| !matches!(exit, Err(error) if error.is_cancelled()));
    exits
}

/// Wait until `worker` has ended. The exits of all workers that end meanwhile
/// go to `exits`.
async fn wait_for(
    worker: &AbortHandle,
    workers: &mut JoinSet<Result<(), String>>,
    exits: &mut Vec<WorkerExit>,
) {
    while !worker.is_finished()
        && let Some(exit) = workers.join_next_with_id().await
    {
        exits.push(exit);
    }
}

/// Let the emission worker store the shares that miners found before the stop,
/// for up to [`LAST_SHARES_WAIT`]. The next start checks those of them that are
/// on the candidate chain. Returns the exits of all workers that end meanwhile.
async fn store_last_shares(
    workers: &mut JoinSet<Result<(), String>>,
    emission_task: &AbortHandle,
    finish_emissions: &CancellationToken,
) -> Vec<WorkerExit> {
    let mut exits = Vec::new();
    finish_emissions.cancel();
    let stored = timeout(
        LAST_SHARES_WAIT,
        wait_for(emission_task, workers, &mut exits),
    );
    if stored.await.is_err() {
        warn!("The last shares that miners found are not stored after {LAST_SHARES_WAIT:?}");
    }
    exits
}

/// NodeActor runs the Node in a separate task and handles all its events
struct NodeActor {
    node: Node,
    command_rx: mpsc::Receiver<Command>,
    /// Signalled only when the actor stops on its own (a fatal worker exit or a
    /// closed channel), telling the node binary to shut down with an error. A
    /// requested `Command::Shutdown` is acknowledged on its own reply channel.
    stopping_tx: oneshot::Sender<()>,
    chain_store_handle: ChainStoreHandle,
    #[allow(dead_code)]
    metrics: MetricsHandle,
    /// All node workers, supervised as one set. Each task maps its own result to
    /// `Result<(), String>` so they share a type; the id->name map recovers a
    /// worker's name for logging, including on a panic (which yields no value).
    workers: JoinSet<Result<(), String>>,
    worker_names: HashMap<tokio::task::Id, &'static str>,
    /// Workers that send to other workers, each before those it sends to: the
    /// order in which a stop ends them (`stop_workers`). The validation worker
    /// is not among them. It and the organise worker send to each other, so
    /// one has to find the other gone (`hand_to_organise_worker`).
    stop_first: [AbortHandle; 4],
    /// The worker that stores the shares miners find, and the signal to end
    /// with the last of them (`store_last_shares`).
    emission_task: AbortHandle,
    finish_emissions: CancellationToken,
    /// Confirmed tip seen at the last sync-retry tick (seeded when the loop
    /// starts). The retry is skipped while the confirmed tip keeps moving.
    last_retry_confirmed_tip: Option<BlockHash>,
    /// Bitcoin Cash: share transactions the pool accepted, to send to peers.
    /// `None` on Bitcoin, or once the pool is gone.
    share_transaction_relay: Option<RelayReceiver>,
    /// Bitcoin Cash P2Pool: weak shares the weak pool accepted, to send to
    /// peers. `None` on Bitcoin, in Hydrapool mode, or once the pool is gone.
    weak_share_relay: Option<WeakRelayReceiver>,
    /// Peer-sourced weak-share hashes waiting for the next announce.
    pending_weak_announcements: PendingWeakAnnouncements,
    /// Peer asked at the previous stale-tip retry, so the next retry asks a
    /// different peer. Starts at the local peer id, so nodes sharing the same
    /// peers begin their rotation at different peers.
    last_sync_retry_peer: PeerId,
    /// Notifier channel used to withdraw mining work at once when a deep
    /// share-chain split stops this node.
    notify_tx: NotifySender,
    /// Peers whose header batch was refused (trusted share or reorg floor),
    /// cleared when the peer disconnects.
    refused_branch_peers: HashSet<PeerId>,
    /// Whether `NotifyCmd::Withdraw` has already been sent for a deep split.
    deep_split_withdrawn: bool,
    /// Block fetcher handle used to exclude refused peers and stop fetches on
    /// deep share-chain splits.
    block_fetcher_handle: BlockFetcherHandle,
}

/// The next weak share to relay, or never when there is no relay.
async fn next_relay_weak_share(relay: &mut Option<WeakRelayReceiver>) -> Option<RelayWeakShare> {
    match relay {
        Some(receiver) => receiver.recv().await,
        None => std::future::pending().await,
    }
}

/// Start the payout tree executor of a Bitcoin Cash share-chain node and
/// return the sink the validator hands found trees to (see
/// `node::payout_tree_executor`). `None` on Bitcoin and in Hydrapool mode,
/// which build no payout trees, and when no BCHN client can be made.
fn start_payout_tree_executor(
    config: &Config,
    chain_store_handle: &ChainStoreHandle,
) -> Option<PayoutTreeSender> {
    if config.stratum.chain != Chain::BitcoinCash || config.stratum.mode != PoolMode::P2poolv2 {
        return None;
    }
    let client = match BitcoindRpcClient::new(
        &config.bitcoinrpc.url,
        &config.bitcoinrpc.username,
        &config.bitcoinrpc.password,
    ) {
        Ok(client) => client,
        Err(error) => {
            error!("No payout tree executor: cannot make an RPC client for the node: {error}");
            return None;
        }
    };
    let (sink, found) = payout_tree_channel();
    let executor = PayoutTreeExecutor::new(client, chain_store_handle.clone(), found)
        .with_tick_schedule(bitcoin_cash_tick_schedule(config))
        .with_folder(PayoutTreeFolder::new(config.store.payout_tree_folder()));
    tokio::spawn(executor.run());
    Some(sink)
}

/// The next share transaction to relay, or never when there is no relay.
async fn next_relay_transaction(relay: &mut Option<RelayReceiver>) -> Option<RelayTransaction> {
    match relay {
        Some(receiver) => receiver.recv().await,
        None => std::future::pending().await,
    }
}

impl NodeActor {
    #[allow(clippy::too_many_arguments)] // wiring constructor: each parameter is a distinct collaborator, a params struct would only move the list
    fn new(
        config: Config,
        chain_store_handle: ChainStoreHandle,
        command_rx: mpsc::Receiver<Command>,
        emissions_rx: EmissionReceiver,
        metrics: MetricsHandle,
        monitoring_event_sender: MonitoringEventSender,
        notify_tx: NotifySender,
        pplns_window: Arc<RwLock<PplnsWindow>>,
        share_transaction_pool: Option<ShareTransactionPool>,
        share_transaction_relay: Option<RelayReceiver>,
        weak_shares: Option<WeakShareNetwork>,
        notes: Option<NotesNetwork>,
    ) -> Result<(Self, oneshot::Receiver<()>), Box<dyn Error>> {
        // Create organise channel and candidate-changed wakeup signal
        let (organise_tx, organise_rx) = create_organise_channel();
        let candidate_changed_signal = create_candidate_changed_signal();

        // Create validation channel
        let (validation_tx, validation_rx) = create_validation_channel();

        // Create block fetcher channel
        let (block_fetcher_tx, block_fetcher_rx) = create_block_fetcher_channel();

        // Create block receiver channel
        let (block_receiver_tx, block_receiver_rx) = create_block_receiver_channel();

        // Create response worker channel
        let (response_worker_tx, response_worker_rx) = create_response_worker_channel();

        // Clone handles for workers before moving them into Node::new
        let validation_tx_for_worker = validation_tx.clone();
        let validation_tx_for_emission = validation_tx.clone();
        let validation_tx_for_organise = validation_tx.clone();
        let validation_tx_for_response = validation_tx.clone();
        let block_fetcher_tx_for_receiver = block_fetcher_tx.clone();
        let block_fetcher_tx_for_response = block_fetcher_tx.clone();
        let block_fetcher_tx_for_actor = block_fetcher_tx.clone();
        let block_receiver_tx_for_response = block_receiver_tx.clone();
        let block_receiver_tx_for_validation = block_receiver_tx.clone();
        let block_receiver_tx_for_organise = block_receiver_tx.clone();
        let chain = config.stratum.chain;
        let bitcoin_cash_network = config.stratum.bitcoin_cash_network;
        let genesis = crate::shares::bch_genesis::genesis_for_stratum(&config.stratum)
            .map_err(|error| -> Box<dyn Error> { error })?;
        let target_ceiling = crate::shares::bch_genesis::target_ceiling(genesis.header.bits);
        let share_chain_id = ShareChainId::new(config.stratum.network, chain, genesis.block_hash());

        let pool_difficulty = PoolDifficulty::build(&chain_store_handle, chain)
            .map_err(|error| -> Box<dyn Error> { Box::new(error) })?;

        // The clone is redundant for the real PoolDifficulty, which is Copy, but
        // mockall_double swaps in the non-Copy MockPoolDifficulty under cfg(test)
        // and pool_difficulty is used again below.
        #[allow(clippy::clone_on_copy)]
        let mut validator = DefaultShareValidator::new(pool_difficulty.clone())
            .for_chain(chain)
            .with_target_ceiling(target_ceiling)
            .with_bitcoin_cash_network(bitcoin_cash_network);
        if let Some(sink) = start_payout_tree_executor(&config, &chain_store_handle) {
            validator = validator.with_payout_tree_sink(sink);
        }
        let share_validator: Arc<dyn ShareValidator + Send + Sync> = Arc::new(validator);

        // Accounting verification is separate from share validation and the
        // serial organisation path. A slow BCHN never holds up either one.
        let (found_block_verifier, bch_header_feeder, unknown_pool_block_watcher) =
            if chain == Chain::BitcoinCash {
                let client = BitcoindRpcClient::new(
                    &config.bitcoinrpc.url,
                    &config.bitcoinrpc.username,
                    &config.bitcoinrpc.password,
                )?;
                let skip_min_difficulty = matches!(
                    bitcoin_cash_network,
                    Some(BitcoinCashNetwork::Chipnet | BitcoinCashNetwork::Scalenet)
                );
                (
                    Some(
                        FoundBlockVerifier::new(
                            client.clone(),
                            chain_store_handle.clone(),
                            metrics.clone(),
                        )
                        .with_tick_schedule(bitcoin_cash_tick_schedule(&config)),
                    ),
                    // Follows BCHN's headers for mining on the current chain.
                    Some(BchHeaderFeeder::new(
                        client.clone(),
                        chain_store_handle.clone(),
                        config.stratum.bitcoin_cash_network,
                    )),
                    //* Watches the best chain for pool blocks whose share this node lacks.
                    Some(
                        UnknownPoolBlockWatcher::new(
                            client,
                            chain_store_handle.clone(),
                            share_chain_id,
                            skip_min_difficulty,
                        )
                        .with_publish_global(true),
                    ),
                )
            } else {
                (None, None, None)
            };

        let node = Node::new(
            config,
            chain_store_handle.clone(),
            block_fetcher_tx,
            validation_tx,
            block_receiver_tx,
            monitoring_event_sender.clone(),
            share_validator.clone(),
            response_worker_tx,
            share_transaction_pool,
        )?;

        // Spawn organise worker
        let organise_worker = OrganiseWorker::new(
            organise_rx,
            validation_tx_for_organise,
            chain_store_handle.clone(),
            monitoring_event_sender,
            notify_tx.clone(),
            metrics.clone(),
            pplns_window.clone(),
            share_validator.clone(),
            candidate_changed_signal.clone(),
        )
        .with_depths(ChainDepths::for_chain(chain))
        .with_block_receiver(block_receiver_tx_for_organise);
        let mut workers: JoinSet<Result<(), String>> = JoinSet::new();
        let mut worker_names: HashMap<tokio::task::Id, &'static str> = HashMap::with_capacity(7);

        if let Some(verifier) = found_block_verifier {
            let verifier_id = workers
                .spawn(async move {
                    verifier.run().await;
                    Ok(())
                })
                .id();
            worker_names.insert(verifier_id, "Found block verifier");
        }

        if let Some(feeder) = bch_header_feeder {
            let feeder_id = workers
                .spawn(async move {
                    feeder.run().await;
                    Ok(())
                })
                .id();
            worker_names.insert(feeder_id, "BCH header feeder");
        }

        if let Some(watcher) = unknown_pool_block_watcher {
            let watcher_id = workers
                .spawn(async move {
                    watcher.run().await;
                    Ok(())
                })
                .id();
            worker_names.insert(watcher_id, "Unknown pool block watch");
        }

        //* The upgrade watch tells the operator when the pool moves to a
        //* share version this build does not implement (`upgrade_watch`).
        if chain == Chain::BitcoinCash {
            let watcher = UpgradeWatcher::new(chain_store_handle.clone());
            let watcher_id = workers
                .spawn(async move {
                    watcher.run().await;
                    Ok(())
                })
                .id();
            worker_names.insert(watcher_id, "Upgrade watch");
        }

        let organise_task = workers.spawn(async move {
            organise_worker
                .run()
                .await
                .map_err(|error| error.to_string())
        });
        worker_names.insert(organise_task.id(), "Organise worker");

        // Spawn validation worker
        let validation_worker = ValidationWorker::new(
            validation_rx,
            chain_store_handle.clone(),
            organise_tx.clone(),
            node.swarm_tx.clone(),
            pool_difficulty,
        )
        .for_chain(chain)
        .with_share_validator(share_validator.clone())
        .with_block_receiver(block_receiver_tx_for_validation);
        let validation_worker_id = workers
            .spawn(async move {
                validation_worker
                    .run()
                    .await
                    .map_err(|error| error.to_string())
            })
            .id();
        worker_names.insert(validation_worker_id, "Validation worker");

        // Spawn block fetcher
        let block_fetcher = BlockFetcher::new(block_fetcher_rx, node.swarm_tx.clone());
        let block_fetcher_id = workers
            .spawn(async move { block_fetcher.run().await.map_err(|error| error.to_string()) })
            .id();
        worker_names.insert(block_fetcher_id, "Block fetcher");

        // Spawn block receiver
        let block_receiver = BlockReceiver::new(
            block_receiver_rx,
            share_validator.clone(),
            chain_store_handle.clone(),
            block_fetcher_tx_for_receiver,
            validation_tx_for_worker.clone(),
        )
        .with_depths(ChainDepths::for_chain(chain))
        .with_relay(node.swarm_tx.clone());
        let block_receiver_task = workers.spawn(async move {
            block_receiver.run().await;
            Ok(())
        });
        worker_names.insert(block_receiver_task.id(), "Block receiver");

        // Spawn response worker
        let response_worker = ResponseWorker::new(
            response_worker_rx,
            chain_store_handle.clone(),
            node.swarm_tx.clone(),
            block_fetcher_tx_for_response,
            validation_tx_for_response,
            candidate_changed_signal,
            block_receiver_tx_for_response,
            share_validator.clone(),
        );
        let response_task = workers.spawn(async move {
            response_worker
                .run()
                .await
                .map_err(|error| error.to_string())
        });
        worker_names.insert(response_task.id(), "Response worker");

        // Spawn emission worker - turns stratum shares into share blocks
        let emission_worker = EmissionWorker::new(
            emissions_rx,
            chain_store_handle.clone(),
            validation_tx_for_emission,
            metrics.clone(),
        );
        let finish_emissions = emission_worker.finish();
        let emission_task = workers.spawn(async move {
            emission_worker.run().await;
            Ok(())
        });
        worker_names.insert(emission_task.id(), "Emission worker");

        // Bitcoin Cash: rebuild the coinbases of the shares peers relay
        // without their payouts from the window validation reads.
        let mut node = node;
        if chain == Chain::BitcoinCash {
            node.request_response_handler
                .set_coinbase_rebuilder(CoinbaseRebuilder::new(pplns_window.clone()));
        }

        // Bitcoin Cash P2Pool: check weak shares from stratum and peers, pool
        // the ones that pass and relay them (`node::weak_share_worker`).
        let weak_share_relay = weak_shares.map(|network| {
            node.request_response_handler
                .set_weak_share_sender(network.events_tx);
            let weak_share_worker = WeakShareWorker::new(
                network.events_rx,
                network.fetch_rx,
                network.pool,
                chain_store_handle.clone(),
                share_validator.clone(),
                pplns_window.clone(),
                node.swarm_tx.clone(),
            );
            let weak_share_worker_id = workers.spawn(weak_share_worker.run()).id();
            worker_names.insert(weak_share_worker_id, "Weak share worker");
            network.relay_rx
        });

        // Bitcoin Cash P2Pool: trade out-of-band payloads with the peers
        // (`out_of_band::notes`). Not one of the supervised workers: the
        // share chain goes on without it.
        if let Some(notes) = notes {
            node.request_response_handler.set_notes(notes.handle);
            tokio::spawn(notes.task.run(
                node.swarm_tx.clone(),
                chain_store_handle.clone(),
                *node.swarm.local_peer_id(),
            ));
        }

        let (stopping_tx, stopping_rx) = oneshot::channel();
        let local_peer_id = *node.swarm.local_peer_id();
        Ok((
            Self {
                node,
                command_rx,
                stopping_tx,
                chain_store_handle,
                metrics,
                workers,
                worker_names,
                stop_first: [
                    response_task,
                    emission_task.clone(),
                    organise_task,
                    block_receiver_task,
                ],
                emission_task,
                finish_emissions,
                last_retry_confirmed_tip: None,
                share_transaction_relay,
                weak_share_relay,
                pending_weak_announcements: PendingWeakAnnouncements::new(),
                last_sync_retry_peer: local_peer_id,
                notify_tx,
                refused_branch_peers: HashSet::with_capacity(16),
                deep_split_withdrawn: false,
                block_fetcher_handle: block_fetcher_tx_for_actor,
            },
            stopping_rx,
        ))
    }

    async fn run(mut self) {
        let mut reconnect_interval =
            tokio::time::interval(crate::node::peer_reconnector::PeerReconnector::check_interval());
        reconnect_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Skip the immediate first tick so we don't reconnect while initial dials are in progress
        reconnect_interval.tick().await;

        let mut outgoing_target_interval = tokio::time::interval(
            crate::node::outgoing_peer_target::OutgoingPeerTarget::check_interval(),
        );
        outgoing_target_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        const SYNC_RETRY_INTERVAL: u64 = 60;
        let mut sync_retry_interval =
            tokio::time::interval(std::time::Duration::from_secs(SYNC_RETRY_INTERVAL));
        sync_retry_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        sync_retry_interval.tick().await;
        self.last_retry_confirmed_tip = self.chain_store_handle.get_chain_tip().ok();

        let mut weak_announce_interval = tokio::time::interval(WEAK_ANNOUNCE_INTERVAL);
        weak_announce_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // The first tick is ready immediately. Consume it so the first
        // announce waits one interval and a burst can share one inventory.
        weak_announce_interval.tick().await;

        const KADEMLIA_BOOTSTRAP_INTERVAL_SECS: u64 = 300;
        let mut kademlia_bootstrap_interval = tokio::time::interval(
            std::time::Duration::from_secs(KADEMLIA_BOOTSTRAP_INTERVAL_SECS),
        );
        kademlia_bootstrap_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        kademlia_bootstrap_interval.tick().await;

        // DNS seeds, and seed nodes by address after them: asked while the
        // node has no peer, at the start and whenever it loses them all.
        let mut dns_seed_interval = tokio::time::interval_at(
            tokio::time::Instant::now()
                + dns_seeds::dns_seed_delay(self.node.peer_reconnector.has_peers()),
            dns_seeds::ASK_SEEDS_EVERY,
        );
        dns_seed_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut fixed_seed_interval = tokio::time::interval_at(
            tokio::time::Instant::now() + fixed_seeds::FIXED_SEED_DELAY,
            dns_seeds::ASK_SEEDS_EVERY,
        );
        fixed_seed_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        // Tor: ask the control port to make this node an onion service.
        self.node.start_onion_service();
        self.node.start_i2p_session();

        // Nostr: announce this node, and look peers up while short of them,
        // first when DNS seeds would be asked, then every few minutes.
        self.node.start_nostr_announcer();
        let mut nostr_lookup_interval = tokio::time::interval_at(
            tokio::time::Instant::now()
                + dns_seeds::dns_seed_delay(self.node.peer_reconnector.has_peers()),
            nostr_seeds::LOOKUP_EVERY,
        );
        nostr_lookup_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let nostr_lookups = self.node.nostr_seeds.is_some();

        // Save the book of known peers now and then, so a crash loses little.
        let mut peer_book_interval = tokio::time::interval_at(
            tokio::time::Instant::now() + peer_book::SAVE_EVERY,
            peer_book::SAVE_EVERY,
        );
        peer_book_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        let stop_reason = loop {
            tokio::select! {
                buf = self.node.swarm_rx.recv() => {
                    match buf {
                        Some(SwarmSend::PeerBranchRefused(peer_id)) => {
                            self.refused_branch_peers.insert(peer_id);
                            let _ = self
                                .block_fetcher_handle
                                .try_send(BlockFetcherEvent::PeerRefused(peer_id));
                            if !self.chain_store_handle.is_current()
                                && !self.chain_store_handle.is_deep_split_stopped()
                            {
                                self.request_headers_from_next_peer(&mut sync_retry_interval);
                            }
                        }
                        Some(SwarmSend::DeepSplitStopped) => {
                            let _ = self
                                .block_fetcher_handle
                                .try_send(BlockFetcherEvent::DeepSplitStopped);
                            if !self.deep_split_withdrawn {
                                self.deep_split_withdrawn = true;
                                let _ = self.notify_tx.send(NotifyCmd::Withdraw).await;
                            }
                        }
                        Some(
                            SwarmSend::Request(peer_id, Message::GetShareHeaders(_))
                            | SwarmSend::RequestConnected(peer_id, Message::GetShareHeaders(_)),
                        ) if should_drop_getheaders_request(
                            &peer_id,
                            &self.refused_branch_peers,
                            self.chain_store_handle.is_deep_split_stopped(),
                        ) =>
                        {
                            debug!(
                                "Skipping getheaders to peer {peer_id}: branch refused or deep split stopped"
                            );
                        }
                        Some(msg) => {
                            // The sync-retry interval lives in this scope, so the
                            // reset stays here rather than in the handler.
                            if matches!(msg, SwarmSend::Request(_, Message::GetShareHeaders(_))) {
                                sync_retry_interval.reset();
                            }
                            self.on_swarm_send(msg);
                        }
                        None => {
                            info!("Stopping node actor on swarm channel close");
                            break StopReason::Fatal;
                        }
                    }
                },
                event = self.node.swarm.select_next_some() => {
                    if let SwarmEvent::ConnectionClosed {
                        peer_id,
                        num_established: 0,
                        ..
                    } = &event
                    {
                        self.refused_branch_peers.remove(peer_id);
                    }
                    if let Err(e) = self.node.handle_swarm_event(event) {
                        error!("Error handling swarm event: {e}");
                    }
                },
                command = self.command_rx.recv() => {
                    match command {
                        Some(command) => {
                            if let ControlFlow::Break(reason) = self.on_command(command) {
                                break reason;
                            }
                        }
                        None => {
                            info!("Stopping node actor on channel close");
                            break StopReason::Fatal;
                        }
                    }
                },
                Some(joined) = self.workers.join_next_with_id() => {
                    if let ControlFlow::Break(reason) = self.on_worker_exit(joined) {
                        break reason;
                    }
                }
                _ = reconnect_interval.tick(), if self.node.peer_reconnector.has_peers() => {
                    self.node.attempt_reconnections();
                }
                _ = outgoing_target_interval.tick(), if self.node.outgoing_peer_target.has_target() => {
                    self.node.close_finished_lookups();
                    self.node.dial_toward_outgoing_target();
                }
                _ = sync_retry_interval.tick(),
                    if !self.chain_store_handle.is_current()
                        && !self.chain_store_handle.is_deep_split_stopped() => {
                    self.on_sync_retry_tick();
                }
                _ = kademlia_bootstrap_interval.tick() => {
                    self.node.attempt_kademlia_bootstrap();
                }
                _ = dns_seed_interval.tick(), if self.node.dns_seeds.is_some() => {
                    self.node.query_dns_seeds_if_isolated();
                }
                _ = fixed_seed_interval.tick(), if self.node.fixed_seeds.is_some() => {
                    self.node.dial_fixed_seeds_if_isolated();
                }
                _ = nostr_lookup_interval.tick(), if nostr_lookups => {
                    self.node.look_up_nostr_peers_if_short();
                }
                _ = peer_book_interval.tick() => {
                    self.node.save_peer_book();
                }
                relay = next_relay_transaction(&mut self.share_transaction_relay),
                    if self.share_transaction_relay.is_some() => {
                    match relay {
                        Some(relay) => self.on_relay_transaction(relay),
                        None => self.share_transaction_relay = None,
                    }
                }
                relay = next_relay_weak_share(&mut self.weak_share_relay),
                    if self.weak_share_relay.is_some() => {
                    match relay {
                        Some(relay) => self.on_relay_weak_share(relay),
                        None => self.weak_share_relay = None,
                    }
                }
                _ = weak_announce_interval.tick() => {
                    self.flush_weak_announcements();
                }
            }
        };

        self.shut_down(stop_reason).await;
    }

    /// The single teardown path for every way the loop can end.
    ///
    /// Stops all workers and waits for them to finish before reporting, so the
    /// caller never sees the node as stopped while a worker is still running.
    /// The emission worker ends with the last share it was sent. The others
    /// are aborted at their current await point; their durable effects
    /// go through the store writer's atomic batches, so nothing is left half
    /// written, and in-memory state is rebuilt on the next start.
    ///
    /// The services of the peers send to the workers and end before them. Two
    /// kinds of tasks are aborted and waited for by nobody. The checks of
    /// shares only read, and nobody takes their results any more
    /// (`hand_to_organise_worker`). The wait for the weak shares of a relayed
    /// share (`share_with_weak_hashes`) still logs an error when it ends in
    /// the middle of the stop and finds the block receiver or the block
    /// fetcher gone.
    async fn shut_down(mut self, reason: StopReason) {
        // Keep the peers this node knows, and the ones it holds now as
        // anchors, for its next start.
        self.node.save_peer_book();
        self.node
            .request_response_handler
            .stop_peer_services()
            .await;
        let mut exits = store_last_shares(
            &mut self.workers,
            &self.emission_task,
            &self.finish_emissions,
        )
        .await;
        exits.extend(stop_workers(&mut self.workers, &self.stop_first).await);
        for exit in exits {
            let _ = self.on_worker_exit(exit);
        }
        match reason {
            StopReason::Requested(reply) => {
                if reply.send(()).is_err() {
                    error!("Failed to send Shutdown response - receiver dropped");
                }
            }
            StopReason::Fatal => {
                if self.stopping_tx.send(()).is_err() {
                    error!("Failed to send stopping signal - receiver dropped");
                }
            }
        }
    }

    /// Send a share transaction the pool accepted to every connected peer but
    /// the one it came from, as a `Transaction` request each answers with
    /// `Ack`. A synchronous enqueue per peer, like a block broadcast.
    fn on_relay_transaction(&mut self, relay: RelayTransaction) {
        let txid = relay.transaction.compute_txid();
        let peers = self.node.share_chain_peers();
        let mut relayed = 0;
        for peer in peers.iter().filter(|peer| Some(**peer) != relay.source) {
            self.node
                .swarm
                .behaviour_mut()
                .request_response
                .send_request(peer, Message::Transaction(relay.transaction.clone()));
            relayed += 1;
        }
        debug!("Relayed share transaction {txid} to {relayed} peers");
    }

    /// Send a weak share this node found to every connected peer, as a
    /// `WeakShare` request each answers with `Ack`. A weak share a peer sent
    /// is queued by hash and announced on the next interval.
    fn on_relay_weak_share(&mut self, relay: RelayWeakShare) {
        match plan_weak_share_relay(&mut self.pending_weak_announcements, relay) {
            WeakShareRelayPlan::Push(weak_share) => self.send_local_weak_share(weak_share),
            WeakShareRelayPlan::Announce => {}
        }
    }

    /// Push a weak share this node found. `source` is absent, so every
    /// connected peer is told. Same send as a share transaction.
    fn send_local_weak_share(&mut self, weak_share: WeakShare) {
        let pow_hash = weak_share.pow_hash();
        let peers = self.node.share_chain_peers();
        let mut relayed = 0;
        for peer in &peers {
            self.node
                .swarm
                .behaviour_mut()
                .request_response
                .send_request(peer, Message::WeakShare(weak_share.clone()));
            relayed += 1;
        }
        debug!("Relayed weak share {pow_hash} to {relayed} peers");
    }

    /// One inventory per connected peer, of at most [`WEAK_CAP`] hashes, each
    /// omitting the hash that peer sent. `send_request` is the same call
    /// `on_relay_transaction` makes.
    fn flush_weak_announcements(&mut self) {
        let peers = self.node.share_chain_peers();
        let inventories = self.pending_weak_announcements.flush(&peers);
        for (peer, hashes) in inventories {
            self.node
                .swarm
                .behaviour_mut()
                .request_response
                .send_request(
                    &peer,
                    Message::Inventory(InventoryMessage::WeakShareHashes(hashes)),
                );
        }
    }

    /// Execute one outbound swarm operation. All calls are synchronous swarm
    /// enqueues; the driver owns the swarm, so nothing here blocks.
    fn on_swarm_send(&mut self, msg: SwarmSend<ResponseChannel<Message>>) {
        match msg {
            SwarmSend::Request(peer_id, msg) => {
                let msg_type = msg.message_type();
                let request_id = self
                    .node
                    .swarm
                    .behaviour_mut()
                    .request_response
                    .send_request(&peer_id, msg);
                debug!("Sent {msg_type} to peer: {peer_id}, request_id: {request_id}");
            }
            SwarmSend::RequestConnected(peer_id, msg) => {
                if self.node.swarm.is_connected(&peer_id)
                    && self
                        .node
                        .request_response_handler
                        .is_share_chain_peer(&peer_id)
                {
                    self.on_swarm_send(SwarmSend::Request(peer_id, msg));
                } else {
                    debug!(
                        "Not sending {} to {peer_id}: it is not connected",
                        msg.message_type()
                    );
                }
            }
            SwarmSend::Response(response_channel, msg) => {
                let request_id = self
                    .node
                    .swarm
                    .behaviour_mut()
                    .request_response
                    .send_response(response_channel, msg);
                debug!("Sent message to response channel: {request_id:?}");
            }
            SwarmSend::BroadcastBlock(share_block, bch_headers) => {
                let connected_peers = self.node.share_chain_peers();
                let prefill = weak_shares_to_prefill(
                    &share_block,
                    self.node.request_response_handler.weak_pool().as_ref(),
                    now_millis(),
                );
                let peer_knowledge = self
                    .node
                    .request_response_handler
                    .peer_block_knowledge_mut();
                let sent = send_share_block_broadcast(
                    share_block,
                    bch_headers,
                    &prefill,
                    &connected_peers,
                    peer_knowledge,
                    &mut self.node.swarm,
                );
                self.node.request_response_handler.record_share_relay(sent);
            }
            SwarmSend::Disconnect(peer_id) => {
                if self.node.swarm.disconnect_peer_id(peer_id).is_err() {
                    error!("Error disconnecting peer {peer_id}");
                } else {
                    debug!("Disconnected peer: {peer_id}");
                }
            }
            // Event sent from dns seed resolution
            SwarmSend::Dial(address) => self.node.dial_seed(address),
            SwarmSend::DialPeer(peer_id, addresses) => self.node.dial_seed_peer(peer_id, addresses),
            SwarmSend::OnionServiceUp(address) => self.node.onion_service_up(address),
            SwarmSend::OnionServiceDown(address) => self.node.onion_service_down(&address),
            SwarmSend::I2pServiceUp(address) => self.node.i2p_service_up(address),
            SwarmSend::I2pServiceDown(address) => self.node.i2p_service_down(&address),
            SwarmSend::PeerBranchRefused(_) | SwarmSend::DeepSplitStopped => {}
        }
    }

    /// Handle one control-plane command. Returns `Break` when the command stops
    /// the actor (`Shutdown`).
    fn on_command(&mut self, command: Command) -> ControlFlow<StopReason> {
        match command {
            Command::GetPeers(tx) => {
                let peers = self
                    .node
                    .swarm
                    .connected_peers()
                    .cloned()
                    .collect::<Vec<_>>();
                if tx.send(peers).is_err() {
                    error!("Failed to send GetPeers response - receiver dropped");
                }
            }
            Command::GetShareChainPeers(tx) => {
                if tx.send(self.node.share_chain_peers()).is_err() {
                    error!("Failed to send GetShareChainPeers response - receiver dropped");
                }
            }
            Command::SendToPeer(peer_id, message, tx) => {
                match self.node.send_to_peer(&peer_id, message) {
                    Ok(_) => {
                        if tx.send(Ok(())).is_err() {
                            error!("Failed to send SendToPeer response - receiver dropped");
                        }
                    }
                    Err(e) => {
                        error!("Error sending message to peer: {e}");
                        if tx
                            .send(Err("Error sending message to peer".into()))
                            .is_err()
                        {
                            error!("Failed to send SendToPeer error response - receiver dropped");
                        }
                    }
                }
            }
            Command::Shutdown(reply) => {
                self.node.shutdown().unwrap();
                return ControlFlow::Break(StopReason::Requested(reply));
            }
            Command::GetPplnsShares(query, tx) => {
                debug!(
                    "Received GetPplnsShares command with limit: {}",
                    query.limit
                );
                let result = self.node.handle_get_pplns_shares(query);
                if tx.send(result).is_err() {
                    error!("Failed to send GetPplnsShares response - receiver dropped");
                }
            }
            Command::GetPeerInfos(tx) => {
                let infos = self.node.connection_tracker.get_peer_infos();
                if tx.send(infos).is_err() {
                    error!("Failed to send GetPeerInfos response - receiver dropped");
                }
            }
            Command::BlockIp(ip, tx) => {
                info!("Blocking IP {ip} via runtime command");
                self.node.connection_tracker.block_ip(ip);
                let _ = tx.send(());
            }
            Command::UnblockIp(ip, tx) => {
                info!("Unblocking IP {ip} via runtime command");
                self.node.connection_tracker.unblock_ip(ip);
                let _ = tx.send(());
            }
            Command::GetP2pHealth(tx) => {
                if tx.send(self.node.p2p_health()).is_err() {
                    error!("Failed to send GetP2pHealth response - receiver dropped");
                }
            }
            Command::GetBlockedIps(tx) => {
                let ips = self.node.connection_tracker.get_blocked_ips();
                if tx.send(ips).is_err() {
                    error!("Failed to send GetBlockedIps response - receiver dropped");
                }
            }
        }
        ControlFlow::Continue(())
    }

    /// Handle a worker task exiting. A clean exit is logged and the loop
    /// continues on the remaining workers; a fatal error or a panic signals the
    /// stop.
    fn on_worker_exit(&mut self, exit: WorkerExit) -> ControlFlow<StopReason> {
        match exit {
            Ok((id, Ok(()))) => {
                info!("{} stopped cleanly", self.worker_name(id));
                ControlFlow::Continue(())
            }
            Ok((id, Err(message))) => {
                error!("{} fatal error: {message}", self.worker_name(id));
                ControlFlow::Break(StopReason::Fatal)
            }
            Err(join_error) => {
                error!(
                    "{} panicked: {join_error}",
                    self.worker_name(join_error.id())
                );
                ControlFlow::Break(StopReason::Fatal)
            }
        }
    }

    /// The registered name of a worker task, for logging.
    fn worker_name(&self, id: tokio::task::Id) -> &'static str {
        self.worker_names.get(&id).copied().unwrap_or("Worker")
    }

    /// The chain tip is stale: ask a connected peer for more headers, unless the
    /// confirmed tip moved since the last tick. Builds the request from the store
    /// and sends it on the swarm directly (synchronous, so the loop never awaits a
    /// send on `swarm_tx`).
    fn on_sync_retry_tick(&mut self) {
        let current_tip = self.chain_store_handle.get_chain_tip().ok();
        let progressed = current_tip
            .is_some_and(|tip| confirmed_tip_progressed(self.last_retry_confirmed_tip, tip));
        if current_tip.is_some() {
            self.last_retry_confirmed_tip = current_tip;
        }
        if progressed {
            debug!("Confirmed tip advanced since last sync retry tick, skipping sync retry");
            return;
        }

        let peers = self.node.share_chain_peers();
        if let Some(peer_id) = next_sync_retry_peer_excluding(
            &peers,
            &self.refused_branch_peers,
            self.last_sync_retry_peer,
        ) {
            info!("Chain tip stale, sending getheaders to peer {peer_id}");
            match build_getheaders_message(&self.chain_store_handle, 0) {
                Ok(getheaders_request) => {
                    self.node.swarm.send_request(&peer_id, getheaders_request);
                    self.last_sync_retry_peer = peer_id;
                }
                Err(error) => error!("Sync retry: failed to build getheaders: {error}"),
            }
        }
    }

    /// Ask the next non-refused peer for headers immediately after another
    /// peer's branch was refused, resetting the retry timer when sent.
    fn request_headers_from_next_peer(&mut self, sync_retry_interval: &mut tokio::time::Interval) {
        let peers = self.node.share_chain_peers();
        let Some(peer_id) = next_sync_retry_peer_excluding(
            &peers,
            &self.refused_branch_peers,
            self.last_sync_retry_peer,
        ) else {
            return;
        };
        match build_getheaders_message(&self.chain_store_handle, 0) {
            Ok(getheaders_request) => {
                info!("Peer branch refused, sending getheaders to peer {peer_id}");
                self.node.swarm.send_request(&peer_id, getheaders_request);
                self.last_sync_retry_peer = peer_id;
                sync_retry_interval.reset();
            }
            Err(error) => error!("Peer switch after refusal: failed to build getheaders: {error}"),
        }
    }
}

/// True when the confirmed tip changed since `last_seen`. A reorg changes the tip
/// hash, so it counts as progress. Without a baseline (`None`) there is nothing
/// to compare against, so it is not progress and the sync retry still fires.
fn confirmed_tip_progressed(last_seen: Option<BlockHash>, current: BlockHash) -> bool {
    last_seen.is_some_and(|seen| seen != current)
}

/// The configured Bitcoin Cash network's block intervals (its timed
/// switches and pins), or ten-minute blocks when the node runs no Bitcoin
/// Cash network.
pub(crate) fn bitcoin_cash_tick_schedule(config: &Config) -> TickSchedule {
    config
        .stratum
        .bitcoin_cash_network
        .map_or(TickSchedule::TEN_MINUTES, TickSchedule::for_network)
}

/// Select the next connected peer for stale-tip recovery.
///
/// Peers are ordered by id and selection moves to the first peer after the
/// previous one, wrapping around. This keeps rotation stable as peers connect
/// and disconnect. `last` need not be connected: the local peer id seeds the
/// first retry, so each node starts at the peer after its own id.
fn next_sync_retry_peer(peers: &[PeerId], last: PeerId) -> Option<PeerId> {
    peers
        .iter()
        .filter(|peer| **peer > last)
        .min()
        .or_else(|| peers.iter().min())
        .copied()
}

/// Return true when an outbound `GetShareHeaders` request to `peer_id` must
/// be dropped because the peer's branch was refused or this node paused on a
/// deep share-chain split.
fn should_drop_getheaders_request(
    peer_id: &PeerId,
    refused_branch_peers: &HashSet<PeerId>,
    deep_split_stopped: bool,
) -> bool {
    deep_split_stopped || refused_branch_peers.contains(peer_id)
}

/// Select the next connected peer for header sync while skipping peers whose
/// branch was refused.
fn next_sync_retry_peer_excluding(
    peers: &[PeerId],
    refused: &HashSet<PeerId>,
    last: PeerId,
) -> Option<PeerId> {
    let mut eligible = Vec::with_capacity(peers.len());
    eligible.extend(
        peers
            .iter()
            .filter(|peer| !refused.contains(*peer))
            .copied(),
    );
    next_sync_retry_peer(&eligible, last)
}

#[cfg(test)]
mod tests;
