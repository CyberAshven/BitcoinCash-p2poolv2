// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::accounting::payout::AnchorWeights;
use crate::accounting::payout::simple_pplns::share_worker::PplnsShareSender;
use crate::accounting::stats::metrics;
use crate::address::Address as P2PoolAddress;
pub use crate::config::PoolMode;
use crate::config::{Chain, Sv2Authority};
use crate::node::weak_share_worker::WeakShareEventSender;
use crate::shares::chain::chain_store_handle::ChainStoreHandle;
use crate::shares::merge_mining::MergeMiningCommitment;
use crate::stratum::block_submit::FoundBlockSubmitter;
#[cfg(not(test))]
use crate::stratum::client_connections::ClientConnectionsHandle;
#[cfg(test)]
#[mockall_double::double]
use crate::stratum::client_connections::ClientConnectionsHandle;
use crate::stratum::difficulty_adjuster::{DifficultyAdjuster, DifficultyAdjusterTrait};
use crate::stratum::emission::EmissionSender;
use crate::stratum::error::Error;
use crate::stratum::error::StratumErrorCode;
use crate::stratum::merge_disclosure::{
    MergeMiningLogs, SV1_MERGE_LEAVES, sv1_merge_leaves_params,
};
use crate::stratum::message_handlers::handle_message;
use crate::stratum::messages::{
    ExtensionNotification, Message, Request, Response, SetDifficultyNotification,
};
use crate::stratum::session::Session;
use crate::stratum::session_timeout::{self, check_session_timeouts};
use crate::stratum::sv2::{self, PoolTransactionCache, Sv2Mining};
use crate::stratum::tls::{
    CERTIFICATE_RELOAD_INTERVAL, StratumTlsConfig, TLS_HANDSHAKE_TIMEOUT, build_tls_acceptor,
    complete_handshake, spawn_certificate_reloader,
};
use crate::stratum::work::band_policy::miner_job_band;
use crate::stratum::work::error::WorkError;
use crate::stratum::work::level_policy::session_payout_level;
use crate::stratum::work::prepared_notify::{
    PreparedNotifyParams, build_notify_with_job_id, set_clean_jobs,
};
use crate::stratum::work::tracker::JobTracker;
use crate::utils::tcp_listener::TcpListenerSet;
use crate::utils::time_provider::{SystemTimeProvider, TimeProvider};
use bitcoindrpc::{BitcoinRpcConfig, BitcoindRpcClient};
use std::error;
use std::future::pending;
use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, split};
use tokio::net::TcpStream;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch};
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;
use tokio_stream::StreamExt;
use tokio_util::codec::{FramedRead, LinesCodec};
use tracing::{debug, error, info, warn};

// A struct to represent a Stratum server configuration
// This struct contains the port and address of the Stratum server
pub struct StratumServer {
    pub hostname: String,
    /// The Stratum V1 port; `None` serves no Stratum V1, only the SV2
    /// listener.
    pub port: Option<u16>,
    pub start_difficulty: u64,
    pub minimum_difficulty: u64,
    pub maximum_difficulty: Option<u64>,
    pub ignore_difficulty: bool,
    pub validate_addresses: bool,
    pub network: bitcoin::Network,
    pub version_mask: i32,
    pub max_connections: Option<u32>,
    pub wait_for_chain_sync: bool,
    pub mode: PoolMode,
    /// Pool wide share chain address from `[stratum] miner_address`, if set.
    pub miner_address: Option<P2PoolAddress>,
    /// Bitcoin keeps taproot share addresses. Bitcoin Cash parses CashAddr.
    pub share_chain: Chain,
    /// Prefix a Bitcoin Cash share address must use. None on Bitcoin.
    pub bch_share_network: Option<p2poolv2_wallet::bch_share::BchShareNetwork>,
    /// Pool wide Bitcoin Cash share hash, when the operator configured one.
    pub cash_share: Option<[u8; 20]>,
    /// Optional TLS listener settings from `[stratum] tls_port` and friends.
    pub tls: Option<StratumTlsConfig>,
    shutdown_rx: oneshot::Receiver<()>,
    connections_handle: ClientConnectionsHandle,
    emissions_tx: EmissionSender,
    pplns_shares_tx: PplnsShareSender,
    chain_store_handle: ChainStoreHandle,
    sv2: Option<Sv2Listener>,
    /// Asks the template task for a new template after a found block.
    template_refresh_tx: Option<mpsc::Sender<()>>,
    /// Extra BCHN nodes from `[[submit_nodes]]` that found blocks also go to.
    extra_submit_nodes: Vec<BitcoinRpcConfig>,
    /// The logs of the tokens this node merge-mines for its miners, beside
    /// its token file; `None` when it merge-mines none.
    merge_mining_logs: Option<MergeMiningLogs>,
    /// Bitcoin Cash P2Pool: where the weak shares miners find go to be
    /// checked, pooled and relayed (`node::weak_share_worker`).
    weak_share_tx: Option<WeakShareEventSender>,
}

/// Local Stratum V2 listener, on the same host name as Stratum V1 when the
/// node serves that too.
///
/// It shares the SV1 job tracker, templates, share pipeline and shutdown, so
/// a Stratum V2 miner earns shares exactly as an SV1 miner does.
pub struct Sv2Listener {
    /// TCP port for unencrypted Stratum V2 frames.
    pub port: u16,
    /// Latest template transactions in CTOR, for Job Declaration.
    pub pool_transactions: PoolTransactionCache,
    /// AuxPoW output each job token carries: `Some` on Bitcoin Cash.
    pub merge_mining: Option<MergeMiningCommitment>,
    /// Authority keys for the Noise handshake. `None` serves unencrypted
    /// frames, which the specification allows only between local roles.
    pub authority: Option<Sv2Authority>,
    /// PPLNS weights at another node's anchor, for `VerifyPayoutOutputs`.
    /// `None` when this node does not pay from the share-chain window.
    pub anchor_weights: Option<Arc<dyn AnchorWeights>>,
    /// Whether a Job Declaration connection may use Coinbase-Only mode
    /// (`sv2_coinbase_only`, on a share chain with the found-block rule).
    pub takes_coinbase_only: bool,
}

/// Builder for StratumServer to avoid dependency on StratumConfig
#[derive(Default)]
pub struct StratumServerBuilder {
    hostname: Option<String>,
    port: Option<u16>,
    start_difficulty: Option<u64>,
    minimum_difficulty: Option<u64>,
    maximum_difficulty: Option<Option<u64>>,
    ignore_difficulty: Option<bool>,
    validate_addresses: Option<bool>,
    network: Option<bitcoin::Network>,
    version_mask: Option<i32>,
    max_connections: Option<Option<u32>>,
    wait_for_chain_sync: Option<bool>,
    shutdown_rx: Option<oneshot::Receiver<()>>,
    connections_handle: Option<ClientConnectionsHandle>,
    emissions_tx: Option<EmissionSender>,
    pplns_shares_tx: Option<PplnsShareSender>,
    zmqpubhashblock: Option<String>,
    chain_store_handle: Option<ChainStoreHandle>,
    mode: Option<PoolMode>,
    miner_address: Option<P2PoolAddress>,
    share_chain: Chain,
    bch_share_network: Option<p2poolv2_wallet::bch_share::BchShareNetwork>,
    cash_share: Option<[u8; 20]>,
    sv2: Option<Sv2Listener>,
    template_refresh_tx: Option<mpsc::Sender<()>>,
    extra_submit_nodes: Vec<BitcoinRpcConfig>,
    merge_mining_tokens: Option<PathBuf>,
    weak_share_tx: Option<WeakShareEventSender>,
    tls: Option<StratumTlsConfig>,
}

impl StratumServerBuilder {
    /// Where the weak shares miners find go (`node::weak_share_worker`): a
    /// Bitcoin Cash P2Pool node's weak share worker. `None`, the default,
    /// makes no weak shares.
    pub fn weak_share_tx(mut self, weak_share_tx: Option<WeakShareEventSender>) -> Self {
        self.weak_share_tx = weak_share_tx;
        self
    }

    /// The token file of a node that merge-mines tokens for its miners
    /// (`[stratum] merge_mining_tokens`): miners may then ask for their
    /// leaves and wins, and the node logs them beside the file.
    pub fn merge_mining_tokens(mut self, merge_mining_tokens: Option<PathBuf>) -> Self {
        self.merge_mining_tokens = merge_mining_tokens;
        self
    }

    pub fn hostname(mut self, hostname: String) -> Self {
        self.hostname = Some(hostname);
        self
    }

    pub fn port(mut self, port: u16) -> Self {
        self.port = Some(port);
        self
    }

    pub fn start_difficulty(mut self, start_difficulty: u64) -> Self {
        self.start_difficulty = Some(start_difficulty);
        self
    }

    pub fn minimum_difficulty(mut self, minimum_difficulty: u64) -> Self {
        self.minimum_difficulty = Some(minimum_difficulty);
        self
    }

    pub fn maximum_difficulty(mut self, maximum_difficulty: Option<u64>) -> Self {
        self.maximum_difficulty = Some(maximum_difficulty);
        self
    }

    pub fn ignore_difficulty(mut self, ignore_difficulty: Option<bool>) -> Self {
        self.ignore_difficulty = ignore_difficulty;
        self
    }

    pub fn validate_addresses(mut self, validate_addresses: Option<bool>) -> Self {
        self.validate_addresses = validate_addresses;
        self
    }

    pub fn network(mut self, network: bitcoin::Network) -> Self {
        self.network = Some(network);
        self
    }

    pub fn version_mask(mut self, version_mask: i32) -> Self {
        self.version_mask = Some(version_mask);
        self
    }

    pub fn max_connections(mut self, max_connections: Option<u32>) -> Self {
        self.max_connections = Some(max_connections);
        self
    }

    pub fn wait_for_chain_sync(mut self, wait_for_chain_sync: bool) -> Self {
        self.wait_for_chain_sync = Some(wait_for_chain_sync);
        self
    }

    pub fn shutdown_rx(mut self, shutdown_rx: oneshot::Receiver<()>) -> Self {
        self.shutdown_rx = Some(shutdown_rx);
        self
    }

    pub fn connections_handle(mut self, connections_handle: ClientConnectionsHandle) -> Self {
        self.connections_handle = Some(connections_handle);
        self
    }

    pub fn emissions_tx(mut self, emissions_tx: EmissionSender) -> Self {
        self.emissions_tx = Some(emissions_tx);
        self
    }

    pub fn pplns_shares_tx(mut self, pplns_shares_tx: PplnsShareSender) -> Self {
        self.pplns_shares_tx = Some(pplns_shares_tx);
        self
    }

    pub fn zmqpubhashblock(mut self, zmqpubhashblock: String) -> Self {
        self.zmqpubhashblock = Some(zmqpubhashblock);
        self
    }

    pub fn chain_store_handle(mut self, handle: ChainStoreHandle) -> Self {
        self.chain_store_handle = Some(handle);
        self
    }

    pub fn mode(mut self, mode: PoolMode) -> Self {
        self.mode = Some(mode);
        self
    }

    pub fn miner_address(mut self, miner_address: Option<P2PoolAddress>) -> Self {
        self.miner_address = miner_address;
        self
    }

    /// Configure the optional TLS listener.
    pub fn tls(mut self, tls: Option<StratumTlsConfig>) -> Self {
        self.tls = tls;
        self
    }

    pub fn share_chain(mut self, share_chain: Chain) -> Self {
        self.share_chain = share_chain;
        self
    }

    pub fn bch_share_network(
        mut self,
        bch_share_network: Option<p2poolv2_wallet::bch_share::BchShareNetwork>,
    ) -> Self {
        self.bch_share_network = bch_share_network;
        self
    }

    pub fn cash_share(mut self, cash_share: Option<[u8; 20]>) -> Self {
        self.cash_share = cash_share;
        self
    }

    /// Serve Stratum V2 beside SV1. `None`, the default, opens no SV2 socket.
    pub fn sv2(mut self, sv2: Option<Sv2Listener>) -> Self {
        self.sv2 = sv2;
        self
    }

    /// Channel the template task listens on for an immediate refresh, from
    /// [`merge_template_triggers`](crate::stratum::work::template_trigger::merge_template_triggers).
    /// The server signals it after submitting a block it found, so miners
    /// stop working on that block's parent before the next ZMQ event or poll.
    pub fn template_refresh_tx(mut self, template_refresh_tx: mpsc::Sender<()>) -> Self {
        self.template_refresh_tx = Some(template_refresh_tx);
        self
    }

    /// Extra BCHN nodes from `[[submit_nodes]]` that every found block also
    /// goes to, beside the node in `[bitcoinrpc]`. Empty by default.
    pub fn extra_submit_nodes(mut self, extra_submit_nodes: Vec<BitcoinRpcConfig>) -> Self {
        self.extra_submit_nodes = extra_submit_nodes;
        self
    }

    pub async fn build(self) -> Result<StratumServer, Box<dyn std::error::Error + Send + Sync>> {
        if self.port.is_none() && self.sv2.is_none() {
            return Err("port or sv2 is required".into());
        }
        Ok(StratumServer {
            hostname: self.hostname.ok_or("hostname is required")?,
            port: self.port,
            start_difficulty: self
                .start_difficulty
                .ok_or("start_difficulty is required")?,
            minimum_difficulty: self
                .minimum_difficulty
                .ok_or("minimum_difficulty is required")?,
            maximum_difficulty: self
                .maximum_difficulty
                .ok_or("maximum_difficulty is required")?,
            ignore_difficulty: self.ignore_difficulty.unwrap_or(false),
            validate_addresses: self.validate_addresses.unwrap_or(true),
            network: self.network.ok_or("network is required")?,
            version_mask: self.version_mask.ok_or("version_mask is required")?,
            shutdown_rx: self.shutdown_rx.ok_or("shutdown_rx is required")?,
            connections_handle: self
                .connections_handle
                .ok_or("connections_handle is required")?,
            emissions_tx: self.emissions_tx.ok_or("shares_tx is required")?,
            pplns_shares_tx: self.pplns_shares_tx.ok_or("pplns_shares_tx is required")?,
            max_connections: self.max_connections.unwrap_or(None),
            wait_for_chain_sync: self.wait_for_chain_sync.unwrap_or(true),
            mode: self.mode.unwrap_or_default(),
            miner_address: self.miner_address,
            share_chain: self.share_chain,
            bch_share_network: self.bch_share_network,
            cash_share: self.cash_share,
            tls: self.tls,
            chain_store_handle: self
                .chain_store_handle
                .ok_or("chain store handle is required")?,
            sv2: self.sv2,
            template_refresh_tx: self.template_refresh_tx,
            extra_submit_nodes: self.extra_submit_nodes,
            merge_mining_logs: self
                .merge_mining_tokens
                .as_deref()
                .map(MergeMiningLogs::start),
            weak_share_tx: self.weak_share_tx,
        })
    }
}

/// RPC clients for the extra BCHN nodes in `[[submit_nodes]]`.
fn extra_submit_clients(
    extra_submit_nodes: &[BitcoinRpcConfig],
) -> Result<Arc<[BitcoindRpcClient]>, Box<dyn std::error::Error + Send>> {
    extra_submit_nodes
        .iter()
        .map(|node| {
            BitcoindRpcClient::new(&node.url, &node.username, &node.password).map_err(
                |error| -> Box<dyn std::error::Error + Send> {
                    Box::new(std::io::Error::other(format!(
                        "Failed to create the RPC client for a [[submit_nodes]] entry: {error}"
                    )))
                },
            )
        })
        .collect()
}

/// The next Stratum V1 connection, or never when the node serves no Stratum
/// V1, so the accept loop then waits for shutdown alone.
async fn accept_stratum_v1(
    listener: Option<&mut TcpListenerSet>,
) -> std::io::Result<(tokio::net::TcpStream, std::net::SocketAddr)> {
    match listener {
        Some(listener) => listener.accept().await,
        None => std::future::pending().await,
    }
}

/// Wait for the share chain to become current before accepting miners.
///
/// Returns true when the chain is current, false if shutdown was
/// received while waiting.
async fn wait_for_chain_sync(
    chain_store_handle: &ChainStoreHandle,
    shutdown_rx: &mut oneshot::Receiver<()>,
    enabled: bool,
) -> bool {
    const CHAIN_CURRENT_TIMEOUT: u64 = 1; // seconds
    if !enabled {
        info!("Do not wait for chain sync, accepting stratum connections immediately");
        return true;
    }
    if chain_store_handle.is_current() {
        return true;
    }
    info!("Share chain is not current, waiting before accepting stratum connections...");
    loop {
        tokio::select! {
            _ = &mut *shutdown_rx => {
                info!("Shutdown signal received while waiting for chain sync");
                return false;
            }
            _ = tokio::time::sleep(std::time::Duration::from_secs(CHAIN_CURRENT_TIMEOUT)) => {
                if chain_store_handle.is_current() {
                    info!("Share chain is current, accepting stratum connections");
                    return true;
                }
                debug!("Share chain still syncing, continuing to wait...");
            }
        }
    }
}

impl StratumServer {
    /// Start the Stratum server, accepting connections and spawning handlers.
    pub async fn start(
        &mut self,
        ready_tx: Option<oneshot::Sender<()>>,
        tracker_handle: Arc<JobTracker>,
        bitcoinrpc_config: BitcoinRpcConfig,
        metrics: metrics::MetricsHandle,
        template_rx: watch::Receiver<Option<Arc<PreparedNotifyParams>>>,
    ) -> Result<(), Box<dyn std::error::Error + Send>> {
        info!("Starting Stratum server at {}", self.hostname);

        let bitcoindrpc_client = BitcoindRpcClient::new(
            &bitcoinrpc_config.url,
            &bitcoinrpc_config.username,
            &bitcoinrpc_config.password,
        )
        .map_err(|e| -> Box<dyn std::error::Error + Send> {
            Box::new(std::io::Error::other(format!(
                "Failed to create BitcoindRpcClient: {e}"
            )))
        })?;
        let found_block_submitter =
            FoundBlockSubmitter::new(extra_submit_clients(&self.extra_submit_nodes)?);

        if !wait_for_chain_sync(
            &self.chain_store_handle,
            &mut self.shutdown_rx,
            self.wait_for_chain_sync,
        )
        .await
        {
            return Ok(());
        }

        // Stratum V1 is optional: without a port the node serves Stratum V2
        // alone, and the accept loop below only waits for shutdown.
        let mut listener = match self.port {
            Some(port) => {
                let bind_address = format!("{}:{}", self.hostname, port);
                match bind_plain_listener(&self.hostname, port).await {
                    Ok(listener) => {
                        // Config refuses Stratum V1 on Bitcoin Cash mainnet,
                        // so this is a test network.
                        if self.share_chain == Chain::BitcoinCash {
                            warn!(
                                "Stratum V1 is on at {bind_address}. It is legacy, plain text \
                                 and kept for test networks only, where some test miners speak \
                                 nothing else: keep it on the miners' own network. Mainnet \
                                 serves Stratum V2 alone"
                            );
                        }
                        Some(listener)
                    }
                    Err(e) => {
                        error!("Failed to bind to {}: {}", bind_address, e);
                        return Err(Box::new(e));
                    }
                }
            }
            None => None,
        };

        let mut tls_listener = match &self.tls {
            Some(tls_settings) => Some(start_tls_listener(tls_settings, &self.hostname).await?),
            None => None,
        };

        // SV1 and SV2 connections share one limit, so opening the SV2 port
        // does not raise the number of sockets and jobs a node may carry.
        let max_connections = self.max_connections.unwrap_or_else(default_max_connections);
        info!("Stratum server max connections: {}", max_connections);
        let connection_semaphore = Arc::new(Semaphore::new(max_connections as usize));

        // The SV2 listener stops when this sender sends or is dropped, which
        // happens when the accept loop below ends for any reason.
        let (sv2_stop_sender, sv2_stop_receiver) = watch::channel(());
        if let Some(sv2) = self.sv2.take() {
            let sv2_listener = sv2::bind(&self.hostname, sv2.port).await.map_err(
                |bind_error| -> Box<dyn std::error::Error + Send> {
                    error!(
                        "Failed to bind Stratum V2 on {}:{}: {bind_error}",
                        self.hostname, sv2.port
                    );
                    Box::new(bind_error)
                },
            )?;
            let mining = Sv2Mining {
                ctx: self.context(
                    &tracker_handle,
                    &bitcoindrpc_client,
                    &found_block_submitter,
                    &metrics,
                ),
                version_mask: self.version_mask,
                template_rx: template_rx.clone(),
            };
            tokio::spawn(sv2::serve(
                sv2_listener,
                Arc::clone(&connection_semaphore),
                sv2.pool_transactions,
                sv2.merge_mining,
                Some(mining),
                sv2.authority,
                sv2.anchor_weights,
                sv2.takes_coinbase_only,
                sv2_stop_receiver,
            ));
        }

        let (tls_ready_tx, mut tls_ready_rx) = mpsc::channel(TLS_READY_CHANNEL_CAPACITY);

        if let Some(ready_tx) = ready_tx {
            info!(
                "Stratum server is ready to accept connections on {}",
                self.hostname
            );
            ready_tx.send(()).ok();
        }
        loop {
            tokio::select! {
                _ = &mut self.shutdown_rx => {
                    info!("Shutdown signal received");
                    break;
                }
                connection = accept_stratum_v1(listener.as_mut()) => {
                    match connection {
                        Ok((stream, addr)) => {
                            match connection_semaphore.clone().try_acquire_owned() {
                                Ok(permit) => {
                                    let ctx = self.context(
                                        &tracker_handle,
                                        &bitcoindrpc_client,
                                        &found_block_submitter,
                                        &metrics,
                                    );
                                    accept_connection(
                                        stream,
                                        addr,
                                        &self.connections_handle,
                                        ctx,
                                        self.version_mask,
                                        template_rx.clone(),
                                        permit,
                                    ).await;
                                }
                                Err(_) => {
                                    debug!("Max connections ({}) reached, rejecting {}", max_connections, addr);
                                    drop(stream);
                                }
                            }
                        }
                        Err(e) => {
                            error!("Connection failed: {}", e);
                        }
                    }
                }
                tls_connection = accept_tls_connection(&mut tls_listener) => {
                    match tls_connection {
                        Ok((stream, client_address, tls_acceptor)) => {
                            match connection_semaphore.clone().try_acquire_owned() {
                                Ok(permit) => {
                                    spawn_tls_handshake(
                                        stream,
                                        client_address,
                                        tls_acceptor,
                                        permit,
                                        tls_ready_tx.clone(),
                                    );
                                }
                                Err(_) => {
                                    debug!("Max connections reached, rejecting {}", client_address);
                                    drop(stream);
                                }
                            }
                        }
                        Err(error) => {
                            error!("TLS accept failed: {}", error);
                        }
                    }
                }
                Some(ready) = tls_ready_rx.recv() => {
                    let TlsReadyConnection { stream, client_address, permit } = ready;
                    let (reader, writer) = split(stream);
                    let ctx = self.context(
                        &tracker_handle,
                        &bitcoindrpc_client,
                        &found_block_submitter,
                        &metrics,
                    );
                    spawn_connection_handler(
                        reader,
                        writer,
                        client_address,
                        &self.connections_handle,
                        ctx,
                        self.version_mask,
                        template_rx.clone(),
                        permit,
                    ).await;
                }
            }
        }
        let _ = sv2_stop_sender.send(());
        Ok(())
    }

    /// Context shared by every SV1 connection and the SV2 listener.
    fn context(
        &self,
        tracker_handle: &Arc<JobTracker>,
        bitcoindrpc_client: &BitcoindRpcClient,
        found_block_submitter: &FoundBlockSubmitter,
        metrics: &metrics::MetricsHandle,
    ) -> StratumContext {
        StratumContext {
            found_block_submitter: found_block_submitter.clone(),
            tracker_handle: tracker_handle.clone(),
            bitcoindrpc_client: bitcoindrpc_client.clone(),
            start_difficulty: self.start_difficulty,
            minimum_difficulty: self.minimum_difficulty,
            maximum_difficulty: self.maximum_difficulty,
            ignore_difficulty: self.ignore_difficulty,
            validate_addresses: self.validate_addresses,
            emissions_tx: self.emissions_tx.clone(),
            pplns_shares_tx: self.pplns_shares_tx.clone(),
            network: self.network,
            metrics: metrics.clone(),
            chain_store_handle: self.chain_store_handle.clone(),
            mode: self.mode,
            miner_address: self.miner_address,
            share_chain: self.share_chain,
            bch_share_network: self.bch_share_network,
            cash_share: self.cash_share,
            template_refresh_tx: self.template_refresh_tx.clone(),
            merge_mining_logs: self.merge_mining_logs.clone(),
            weak_share_tx: self.weak_share_tx.clone(),
        }
    }
}

/// Returns a default max connections value based on the OS soft file descriptor limit.
///
/// Computes 90% of the soft NOFILE limit. Falls back to 1024 if the limit
/// cannot be queried, including platforms without POSIX resource limits.
#[cfg(unix)]
fn default_max_connections() -> u32 {
    match rlimit::getrlimit(rlimit::Resource::NOFILE) {
        Ok((soft_limit, _hard_limit)) => {
            let limit = (soft_limit as f64 * 0.9) as u32;
            info!(
                "Default max_connections: {} (90% of OS fd limit {})",
                limit, soft_limit
            );
            limit
        }
        Err(_) => {
            let fallback = 1024;
            info!(
                "Could not query OS fd limit, default max_connections: {}",
                fallback
            );
            fallback
        }
    }
}

#[cfg(not(unix))]
fn default_max_connections() -> u32 {
    1024
}

/// Capacity of the channel that carries handshaken TLS connections back to
/// the accept loop.
const TLS_READY_CHANNEL_CAPACITY: usize = 64;

/// A TLS connection that finished its handshake and is ready for stratum.
struct TlsReadyConnection {
    stream: TlsStream<TcpStream>,
    client_address: SocketAddr,
    permit: OwnedSemaphorePermit,
}

/// Start the reloader and bind the TLS listener.
///
/// The certificate was already loaded by [`StratumTlsConfig::load`] when the
/// node started, so a bad certificate never gets this far. Fails closed: a
/// listener that cannot be built or bound stops the server instead of
/// falling back to plain stratum.
async fn start_tls_listener(
    tls_settings: &StratumTlsConfig,
    hostname: &str,
) -> Result<(TcpListenerSet, TlsAcceptor), Box<dyn error::Error + Send>> {
    let current_key = spawn_certificate_reloader(
        tls_settings.cert_path.clone(),
        tls_settings.key_path.clone(),
        tls_settings.initial_digests.clone(),
        tls_settings.initial_key.clone(),
        CERTIFICATE_RELOAD_INTERVAL,
    );
    let tls_acceptor =
        build_tls_acceptor(current_key).map_err(|error| -> Box<dyn error::Error + Send> {
            Box::new(io::Error::other(format!(
                "Failed to build the TLS acceptor: {error}"
            )))
        })?;
    let tls_bind_address = format!("{}:{}", hostname, tls_settings.port);
    let listener = match bind_tls_listener(hostname, tls_settings.port).await {
        Ok(listener) => listener,
        Err(error) => {
            error!("Failed to bind the TLS listener: {error}");
            return Err(Box::new(error));
        }
    };
    info!("Stratum TLS listener bound to {}", tls_bind_address);
    Ok((listener, tls_acceptor))
}

/// Run the TLS handshake for one connection in its own task.
///
/// The handshake never runs in the accept loop: a client that connects and
/// sends nothing would otherwise stall every other miner. On success the
/// stream goes back to the accept loop, which registers it and spawns the
/// handler; on failure or timeout the connection and its permit are dropped.
/// TCP_NODELAY is set first, as on the plain path.
fn spawn_tls_handshake(
    stream: TcpStream,
    client_address: SocketAddr,
    tls_acceptor: TlsAcceptor,
    permit: OwnedSemaphorePermit,
    ready_tx: mpsc::Sender<TlsReadyConnection>,
) {
    if let Err(error) = stream.set_nodelay(true) {
        error!(
            "Failed to set TCP_NODELAY for {}: {}",
            client_address, error
        );
    }
    tokio::spawn(async move {
        match complete_handshake(tls_acceptor, stream, TLS_HANDSHAKE_TIMEOUT, client_address).await
        {
            Some(tls_stream) => {
                let ready = TlsReadyConnection {
                    stream: tls_stream,
                    client_address,
                    permit,
                };
                if ready_tx.send(ready).await.is_err() {
                    debug!(
                        "TLS connection from {} dropped, server is gone",
                        client_address
                    );
                }
            }
            None => {
                debug!("Dropping TLS connection from {}", client_address);
            }
        }
    });
}

/// Bind plain Stratum on every address resolved from the configured hostname,
/// so a hostname with both IPv4 and IPv6 addresses serves both.
async fn bind_plain_listener(hostname: &str, port: u16) -> io::Result<TcpListenerSet> {
    TcpListenerSet::bind(hostname, port, "Stratum server").await
}

/// Bind TLS Stratum on every address resolved from the configured hostname.
async fn bind_tls_listener(hostname: &str, port: u16) -> io::Result<TcpListenerSet> {
    TcpListenerSet::bind(hostname, port, "Stratum TLS listener").await
}

/// Wait for the next TLS connection, or forever when no TLS listener is bound.
async fn accept_tls_connection(
    listener: &mut Option<(TcpListenerSet, TlsAcceptor)>,
) -> io::Result<(TcpStream, SocketAddr, TlsAcceptor)> {
    match listener {
        Some((tcp_listener, tls_acceptor)) => {
            let (stream, client_address) = tcp_listener.accept().await?;
            Ok((stream, client_address, tls_acceptor.clone()))
        }
        None => pending().await,
    }
}

/// Accepts a new plain stratum connection, spawning a handler task.
///
/// Sets TCP_NODELAY, then hands the split halves to
/// [`spawn_connection_handler`], which both the plain and the TLS paths use.
async fn accept_connection(
    stream: TcpStream,
    addr: SocketAddr,
    connections_handle: &ClientConnectionsHandle,
    ctx: StratumContext,
    version_mask: i32,
    template_rx: watch::Receiver<Option<Arc<PreparedNotifyParams>>>,
    connection_permit: OwnedSemaphorePermit,
) {
    if let Err(e) = stream.set_nodelay(true) {
        error!("Failed to set TCP_NODELAY for {}: {}", addr, e);
    }
    let (reader, writer) = stream.into_split();
    spawn_connection_handler(
        reader,
        writer,
        addr,
        connections_handle,
        ctx,
        version_mask,
        template_rx,
        connection_permit,
    )
    .await;
}

/// Register a connection and spawn the task that handles it.
///
/// Shared by the plain and TLS paths: both hand over a reader and a writer.
/// Once `handle_connection` returns, the writer is shut down so a TLS client
/// receives close_notify. The semaphore permit is moved into the spawned task
/// so it is released when the connection closes.
#[allow(clippy::too_many_arguments)]
async fn spawn_connection_handler<R, W>(
    reader: R,
    writer: W,
    client_address: SocketAddr,
    connections_handle: &ClientConnectionsHandle,
    ctx: StratumContext,
    version_mask: i32,
    template_rx: watch::Receiver<Option<Arc<PreparedNotifyParams>>>,
    connection_permit: OwnedSemaphorePermit,
) where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    debug!("New connection from: {}", client_address);

    let (message_rx, shutdown_rx) = connections_handle.add(client_address).await;
    let buf_reader = BufReader::new(reader);

    tokio::spawn(async move {
        let _permit = connection_permit;
        let mut writer = writer;
        if handle_connection(
            buf_reader,
            &mut writer,
            client_address,
            message_rx,
            shutdown_rx,
            version_mask,
            ctx,
            &SystemTimeProvider {},
            template_rx,
        )
        .await
        .is_err()
        {
            error!("Error handling connection {client_address}, closing.");
        }
        close_writer(&mut writer, client_address).await;
    });
}

/// How long a closing connection has to send its last bytes, including the
/// TLS close_notify, before it is dropped anyway.
const CONNECTION_CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

/// Shut down the write half of a finished connection.
///
/// On TLS this sends close_notify, so the client sees a clean end of the
/// session rather than a truncation. On plain TCP it sends the FIN that
/// dropping the write half would send anyway. Bounded by
/// `CONNECTION_CLOSE_TIMEOUT`, so a client that stops reading cannot hold the
/// connection and its permit open.
async fn close_writer<W>(writer: &mut W, client_address: SocketAddr)
where
    W: AsyncWrite + Unpin,
{
    match timeout(CONNECTION_CLOSE_TIMEOUT, writer.shutdown()).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            debug!("Failed to close connection to {client_address}: {error}");
        }
        Err(_) => {
            debug!("Timed out closing connection to {client_address}");
        }
    }
}

/// A context for the Stratum server easing the number of parameters passed around.
#[derive(Clone)]
pub(crate) struct StratumContext {
    pub tracker_handle: Arc<JobTracker>,
    /// Only read to submit a found bitcoin block, a path the `sim` feature
    /// compiles out. See handle_submit in stratum/message_handlers/submit.rs.
    #[cfg_attr(feature = "sim", allow(dead_code))]
    pub bitcoindrpc_client: BitcoindRpcClient,
    /// Extra BCHN nodes from `[[submit_nodes]]` that every found block also
    /// goes to, and how unanswered blocks are sent again. Read only on the
    /// block submit path, which the `sim` feature compiles out.
    #[cfg_attr(feature = "sim", allow(dead_code))]
    pub found_block_submitter: FoundBlockSubmitter,
    pub start_difficulty: u64,
    pub minimum_difficulty: u64,
    pub maximum_difficulty: Option<u64>,
    pub ignore_difficulty: bool,
    pub validate_addresses: bool,
    pub emissions_tx: EmissionSender,
    /// Hydrapool PPLNS shares go here, never through `emissions_tx`.
    pub pplns_shares_tx: PplnsShareSender,
    pub network: bitcoin::network::Network,
    pub metrics: metrics::MetricsHandle,
    pub chain_store_handle: ChainStoreHandle,
    pub mode: PoolMode,
    /// Pool wide share chain address from `[stratum] miner_address`, when the
    /// operator configured one. Every share then carries it as its miner
    /// address, and a miner sending a different `p2p=` is rejected at authorize.
    pub miner_address: Option<P2PoolAddress>,
    /// Which share identity authorize and the work notify use.
    pub share_chain: Chain,
    /// Required when [`share_chain`](Self::share_chain) is Bitcoin Cash.
    pub bch_share_network: Option<p2poolv2_wallet::bch_share::BchShareNetwork>,
    /// Configured Bitcoin Cash share hash. None when each miner sends `p2p=`.
    pub cash_share: Option<[u8; 20]>,
    /// Asks the template task for a new template right after a found block
    /// is submitted. None where no template task runs, as in most tests.
    /// Only read on the block submit path, which the `sim` feature compiles out.
    #[cfg_attr(feature = "sim", allow(dead_code))]
    pub template_refresh_tx: Option<mpsc::Sender<()>>,
    /// Set when the node merge-mines tokens for its miners
    /// (`merge_mining_tokens`): SV1 and SV2 miners may then ask for their
    /// leaves and wins (`stratum::merge_disclosure`), and standard-channel
    /// jobs and every win are logged here.
    pub merge_mining_logs: Option<MergeMiningLogs>,
    /// Bitcoin Cash P2Pool: where a submission that meets its job's weak
    /// target but not its share target goes, as a weak share
    /// (`node::weak_share_worker`). `None` makes no weak shares.
    pub weak_share_tx: Option<WeakShareEventSender>,
}

impl StratumContext {
    /// The ASERT check a token win's proof passes before it is handed out:
    /// this node's Bitcoin Cash network's, none on regtest and scalenet,
    /// which have no anchor, or on Bitcoin.
    pub(crate) fn token_asert(&self) -> Option<crate::shares::bch_asert::BchAsert> {
        self.bch_share_network
            .map(crate::config::BitcoinCashNetwork::from_share_network)
            .and_then(crate::shares::bch_asert::BchAsert::for_network)
    }

    /// The tick info of the Bitcoin Cash block `prev`, for the ASERT check
    /// of a token share on it: `None` when its header is not known, and the
    /// network's pins answer by height.
    pub(crate) fn bch_prev_tick_info(
        &self,
        prev: &bitcoin::BlockHash,
    ) -> Option<crate::shares::bch_asert::TickInfo> {
        self.chain_store_handle
            .get_bch_header(prev)
            .ok()
            .flatten()
            .map(|known| known.tick_info())
    }
}

/// Handles a single connection to the Stratum server.  This function
/// reads lines from the connection, processes them, and sends
/// responses back to the client.
///
/// Handling new notify on new templates. Watches for new prepared
/// templates via the watch channel and builds per-miner notify
/// messages. A withdrawn template closes the connection so the miner stops
/// working on its previous job and reconnects to await fresh work.
#[allow(clippy::too_many_arguments)] // wiring constructor: each parameter is a distinct collaborator, a params struct would only move the list
async fn handle_connection<R, W, T: TimeProvider>(
    reader: R,
    mut writer: W,
    addr: SocketAddr,
    mut message_rx: mpsc::Receiver<Arc<String>>,
    mut shutdown_rx: oneshot::Receiver<()>,
    version_mask: i32,
    ctx: StratumContext,
    time_provider: &T,
    mut template_rx: watch::Receiver<Option<Arc<PreparedNotifyParams>>>,
) -> Result<(), Box<dyn std::error::Error + Send>>
where
    R: AsyncBufReadExt + Unpin,
    W: AsyncWriteExt + Unpin,
{
    // Create a LinesCodec with a maximum line length of 8KB
    // This prevents potential DoS attacks with extremely long lines
    const MAX_LINE_LENGTH: usize = 8 * 1024; // 8KB

    let mut framed = FramedRead::new(reader, LinesCodec::new_with_max_length(MAX_LINE_LENGTH));
    let session = &mut Session::<DifficultyAdjuster>::new(
        ctx.start_difficulty,
        ctx.minimum_difficulty,
        ctx.maximum_difficulty,
        version_mask,
    );

    let mut monitor = tokio::time::interval(tokio::time::Duration::from_secs(
        session_timeout::MONITOR_INTERVAL,
    ));
    monitor.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    monitor.tick().await;

    // In Hydrapool mode pass None as commitment address as we don't
    // need it.
    let is_hydrapool = ctx.mode == PoolMode::Hydrapool;

    // Process each line as it arrives
    loop {
        // After authorization, send the first notify from the current template
        if session.needs_first_notify {
            session.needs_first_notify = false;
            // Clone inside a block to ensure the watch Ref guard is dropped before await
            let prepared_template = { template_rx.borrow_and_update().clone() };
            if let Some(prepared) = prepared_template {
                let miner_hashrate = session_hashrate(session, &ctx);
                match job_lines(
                    session,
                    &prepared,
                    is_hydrapool,
                    miner_hashrate,
                    &ctx.tracker_handle,
                ) {
                    Ok(job_lines) => {
                        debug!("Tx {addr} first notify after authorize {job_lines:?}");
                        if let Err(e) = write_lines(&mut writer, &job_lines).await {
                            error!("Failed to write first notify to {addr}: {e}");
                            break;
                        }
                    }
                    Err(e) => {
                        error!("Failed to build first notify for {addr}: {e}");
                    }
                }
            }
        }

        tokio::select! {
            // Check for shutdown signal
            _ = &mut shutdown_rx => {
                info!("Shutdown signal received, closing connection from {}", addr);
                break;
            }
            // receive a message on the channel used by server to send_to_all
            Some(message) = message_rx.recv() => {
                if session.username.is_none() {
                    // Ignore messages until the user has authorized
                } else {
                    debug!("Tx {addr} {message:?}");
                    if let Err(e) = write_line(&mut writer, &message).await {
                        error!("Failed to write to {}: {}", addr, e);
                        break;
                    }
                }
            }
            // Watch for new prepared templates from the notifier
            Ok(()) = template_rx.changed() => {
                // Clone inside a block to ensure the watch Ref guard is dropped before await
                let prepared_template = { template_rx.borrow_and_update().clone() };
                if prepared_template.is_none() {
                    info!("Mining work withdrawn, closing connection from {addr}");
                    break;
                } else if session.username.is_none() {
                    // Not yet authorized, skip building notify
                } else if let Some(prepared) = prepared_template {
                    let miner_hashrate = session_hashrate(session, &ctx);
                    match job_lines(
                        session,
                        &prepared,
                        is_hydrapool,
                        miner_hashrate,
                        &ctx.tracker_handle,
                    ) {
                        Ok(job_lines) => {
                            debug!("Tx {addr} notify for new template {job_lines:?}");
                            if let Err(e) = write_lines(&mut writer, &job_lines).await {
                                error!("Failed to write notify to {addr}: {e}");
                                break;
                            }
                        }
                        Err(e) => {
                            error!("Failed to build notify for {addr}: {e}");
                        }
                    }
                }
            }
            // Read a line from the stream
            line = framed.next() => {
                debug!("Rx {} {:?}", addr, line);
                match line {
                    Some(Ok(line)) => {
                        if line.is_empty() {
                            // Ignore empty lines
                        } else if let Err(e) = process_incoming_message(
                            &line,
                            &mut writer,
                            session,
                            addr,
                            ctx.clone(),
                        )
                        .await
                        {
                            error!("Error processing message from {}: {}", addr, e);
                            return Err(e);
                        }
                    }
                    Some(Err(e)) => {
                        error!("Error reading line from {}: {}", addr, e);
                        return Err(Box::new(e));
                    }
                    None => {
                        debug!("Connection closed by client: {}", addr);
                        break; // End of stream
                    }
                }
            }
            _ = monitor.tick() => {
                match check_session_timeouts::<T>(session, time_provider, addr) {
                    Ok(()) => {}
                    Err(Error::TimeoutError) => {
                        debug!("{addr} inactive, disconnecting...");
                        break;
                    }
                    Err(err) => {
                        error!("Timeout monitor failed for {addr}: {err}");
                        break;
                    }
                }
            }
        }
    }
    let _ = ctx
        .metrics
        .decrement_worker_count(
            session.btcaddress.clone(),
            session.workername.clone().unwrap_or_default(),
        )
        .await;
    Ok(())
}

/// The hashrate of the miner behind `session`, by the payout address it
/// authorized with, as the metrics actor last published it: all of that
/// miner's connections together, so each gets the same heavier target.
fn session_hashrate<D: DifficultyAdjusterTrait>(
    session: &Session<D>,
    ctx: &StratumContext,
) -> Option<f64> {
    session
        .btcaddress
        .as_deref()
        .and_then(|address| ctx.metrics.miner_hashrate(address))
}

/// The lines that send `prepared` to an SV1 miner: its `mining.notify`,
/// preceded by a `mining.set_difficulty` when the session difficulty had to
/// move to this job's own share difficulty: down to it from above, or up to
/// the configured floor while the chain sits at or above that floor.
///
/// A miner submits only hashes that meet its session difficulty, so a session
/// above the share difficulty throws away hashes that are valid shares.
/// Hydrapool mode has no share chain and clears the ceiling.
///
/// A miner whose login chose their own `donation=` gets the job at that
/// donation (`PreparedNotifyParams::for_miner_donation`).
///
/// A miner who asked for `pickaxe-merge` in `mining.configure` gets each
/// job's token leaves after its notify (`pickaxe.merge_leaves`), when the
/// job commits a root.
///
/// On Bitcoin Cash a miner whose `miner_hashrate` would make too many shares
/// at the minimum gets a heavier job inside the difficulty band
/// (`band_policy::miner_job_band`); the ceiling then follows that job's own
/// share difficulty, held between the configured floor and the chain's. Its
/// job carries its payout level: the one its login chose, or the node's,
/// lowered when it would expect fewer than 3 payments a month
/// (`level_policy::session_payout_level`).
///
/// A job on another previous block or other nBits than the last one the
/// miner got is sent with `clean_jobs`, whatever the template says. The
/// notifier sets it only on the first template on a new previous block or
/// new nBits, and the watch channel keeps only the latest template, so a
/// second template there can replace the first before this session reads
/// it. nBits change on the same previous block only on a test network, at
/// its minimum-difficulty mark: on mainnet and regtest the previous block
/// alone decides them.
fn job_lines<D: DifficultyAdjusterTrait>(
    session: &mut Session<D>,
    prepared: &PreparedNotifyParams,
    is_hydrapool: bool,
    miner_hashrate: Option<f64>,
    tracker_handle: &JobTracker,
) -> Result<String, WorkError> {
    let miner_prepared = prepared.for_miner_donation(session.donation)?;
    let prepared = miner_prepared.as_deref().unwrap_or(prepared);
    let (job_band, payout_level) = if is_hydrapool {
        (None, None)
    } else {
        (
            miner_job_band(prepared, miner_hashrate),
            Some(session_payout_level(session, prepared, miner_hashrate)),
        )
    };
    //* Hold the session at this job's own share difficulty: at the floor
    //* while the chain is above it, never above the chain or the job
    //* (`PreparedNotifyParams::session_ceiling_difficulty`).
    let ceiling = if is_hydrapool {
        None
    } else {
        prepared.session_ceiling_difficulty(job_band, session.minimum_difficulty)
    };
    //* The lift to the floor happens inside the hold: only a session below
    //* the floor moves up, only a session above the ceiling moves down.
    let moved = session.hold_share_difficulty_ceiling(ceiling);
    let (commitment_address, share_address) = if is_hydrapool {
        (None, None)
    } else {
        (session.parsed_address.as_ref(), session.share_owner)
    };
    let (mut notify_json, job_id) = build_notify_with_job_id(
        prepared,
        commitment_address,
        share_address,
        job_band,
        payout_level,
        tracker_handle,
    )?;
    let template = prepared.template();
    let new_tip = session
        .last_job_tip
        .as_ref()
        .is_none_or(|(prevhash, bits)| {
            *prevhash != template.previousblockhash || *bits != template.bits
        });
    if new_tip {
        set_clean_jobs(&mut notify_json);
    }
    let mut lines = String::with_capacity(notify_json.len() + 1024);
    if let Some(difficulty) = moved {
        lines.push_str(&serialize_line(&Message::SetDifficulty(
            SetDifficultyNotification::new(difficulty),
        ))?);
    }
    lines.push_str(&notify_json);
    lines.push('\n');
    if session.merge_disclosure
        && let Some(tokens) = tracker_handle
            .get_job(job_id)
            .and_then(|job| job.merge_tokens)
    {
        lines.push_str(&serialize_line(&Message::Extension(
            ExtensionNotification::new(
                SV1_MERGE_LEAVES,
                sv1_merge_leaves_params(&format!("{job_id:016x}"), &tokens),
            ),
        ))?);
    }
    if new_tip {
        session.last_job_tip = Some((template.previousblockhash.clone(), template.bits.clone()));
    }
    Ok(lines)
}

/// One message as a line of JSON.
fn serialize_line(message: &Message<'_>) -> Result<String, WorkError> {
    serde_json::to_string(message)
        .map(|json| format!("{json}\n"))
        .map_err(|error| WorkError {
            message: format!("Failed to serialize a stratum message: {error}"),
        })
}

/// Write one newline terminated stratum message and flush it.
///
/// The flush is what puts a TLS message on the wire: tokio-rustls returns from
/// `write_all` with encrypted records still buffered in the session when the
/// socket would block, and nothing sends them until the next write. On plain
/// TCP the flush is a no-op.
async fn write_line<W>(writer: &mut W, message: &str) -> io::Result<()>
where
    W: AsyncWriteExt + Unpin,
{
    writer.write_all(format!("{message}\n").as_bytes()).await?;
    writer.flush().await
}

/// Write stratum lines that already end in newlines, as `job_lines` gives
/// them, and flush them, as [`write_line`] does.
async fn write_lines<W>(writer: &mut W, lines: &str) -> io::Result<()>
where
    W: AsyncWriteExt + Unpin,
{
    writer.write_all(lines.as_bytes()).await?;
    writer.flush().await
}

async fn process_incoming_message<W, D>(
    line: &str,
    writer: &mut W,
    session: &mut Session<D>,
    addr: SocketAddr,
    ctx: StratumContext,
) -> Result<(), Box<dyn std::error::Error + Send>>
where
    W: AsyncWriteExt + Unpin,
    D: DifficultyAdjusterTrait + Send + Sync,
{
    match serde_json::from_str::<Request>(line) {
        Ok(message) => {
            let responses = handle_message(message, session, ctx).await;

            if let Ok(responses) = responses {
                // Send the response back to the client
                for response in responses {
                    let response_json = match serde_json::to_string(&response) {
                        Ok(json) => json,
                        Err(e) => {
                            error!("Failed to serialize response for {}: {}", addr, e);
                            return Err(Box::new(e));
                        }
                    };

                    debug!("Tx {addr} {response_json:?}");
                    if let Err(e) = write_line(writer, &response_json).await {
                        return Err(Box::new(e));
                    }
                }
                debug!("Successfully sent response to {}", addr);
                Ok(())
            } else {
                error!(
                    "Error handling message from {}: {:?}. Closing connection.",
                    addr, responses
                );
                Err(Box::new(responses.unwrap_err()))
            }
        }
        Err(_) => {
            let error_response = Response::new_error(None, StratumErrorCode::ParseError);
            if let Ok(json) = serde_json::to_string(&error_response) {
                let _ = write_line(writer, &json).await;
            }
            Err(Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "Parse error",
            )))
        }
    }
}

#[cfg(test)]
mod stratum_server_tests {
    use super::*;
    use crate::accounting::OutputPair;
    use crate::shares::bch_asert::tests::{MAINNET_PAIRS, header};
    use crate::stratum::messages::SimpleRequest;
    use crate::stratum::server;
    use crate::stratum::work::prepared_notify::PreparedNotifyParamsBuilder;
    use crate::stratum::work::tracker::start_tracker_actor;
    use crate::test_utils::{
        TestShareBlockBuilder, free_dual_stack_port, setup_test_chain_store_handle,
    };
    use crate::test_utils::{make_test_share_address, test_bch_prepared, test_bch_stratum_context};
    use crate::utils::time_provider::TestTimeProvider;
    use bitcoin::block::Header;
    use bitcoin::hashes::Hash;
    use bitcoin::{CompactTarget, Target};
    use bitcoindrpc::test_utils::setup_mock_bitcoin_rpc;
    use p2poolv2_config::DEFAULT_VERSION_MASK;
    use rcgen::generate_simple_self_signed;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, BufWriter, duplex};
    use tokio::sync::mpsc;
    use tokio_rustls::TlsConnector;
    use tokio_rustls::rustls::crypto::aws_lc_rs;
    use tokio_rustls::rustls::pki_types::ServerName;
    use tokio_rustls::rustls::{ClientConfig, RootCertStore};

    #[tokio::test]
    async fn withdrawing_work_closes_the_sv1_connection() {
        let (context, _emissions, _directories) =
            test_bch_stratum_context("http://127.0.0.1:1").await;
        let (_client, stream) = tokio::io::duplex(1024);
        let (reader, writer) = tokio::io::split(stream);
        let (_message_sender, messages) = mpsc::channel(1);
        let (_shutdown_sender, shutdown) = oneshot::channel();
        let (templates, receiver) = watch::channel(Some(test_bch_prepared()));
        let address = SocketAddr::from(([127, 0, 0, 1], 1234));
        let connection = tokio::spawn(async move {
            handle_connection(
                BufReader::new(reader),
                writer,
                address,
                messages,
                shutdown,
                DEFAULT_VERSION_MASK,
                context,
                &SystemTimeProvider {},
                receiver,
            )
            .await
        });
        templates.send(None).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), connection)
            .await
            .expect("withdrawal must close a connection holding previous work")
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn test_create_and_start_server() {
        let (_shutdown_tx, shutdown_rx) = oneshot::channel();
        let connections_handle = ClientConnectionsHandle::default();
        let (_mock_rpc_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;

        let (shares_tx, _shares_rx) = mpsc::channel(10);
        let (pplns_shares_tx, _pplns_shares_rx) = mpsc::channel(10);
        let stats_dir = tempfile::tempdir().unwrap();
        let metrics_handle = metrics::start_metrics(stats_dir.path().to_str().unwrap().to_string())
            .await
            .unwrap();
        let tracker_handle = start_tracker_actor();
        let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as u32;
        let genesis = TestShareBlockBuilder::new().time(now).build();
        chain_store_handle
            .init_or_setup_genesis(genesis)
            .await
            .unwrap();

        let mut server = StratumServerBuilder::default()
            .hostname("127.0.0.1".to_string())
            .port(12345)
            .start_difficulty(1)
            .minimum_difficulty(1)
            .maximum_difficulty(Some(2))
            .network(bitcoin::network::Network::Regtest)
            .version_mask(DEFAULT_VERSION_MASK)
            .shutdown_rx(shutdown_rx)
            .connections_handle(connections_handle)
            .emissions_tx(shares_tx)
            .pplns_shares_tx(pplns_shares_tx)
            .chain_store_handle(chain_store_handle)
            .build()
            .await
            .unwrap();

        // Verify the server was created with the correct parameters
        assert_eq!(server.port, Some(12345));
        assert_eq!(server.hostname, "127.0.0.1");

        let (ready_tx, ready_rx) = oneshot::channel();
        let (_template_tx, template_rx) = watch::channel(None);

        // Start the server in a separate task so we can shut it down
        let server_handle = tokio::spawn(async move {
            // We'll ignore errors here since we'll forcibly shut down the server
            let _ = server
                .start(
                    Some(ready_tx),
                    tracker_handle.clone(),
                    bitcoinrpc_config,
                    metrics_handle,
                    template_rx,
                )
                .await;
        });

        ready_rx.await.expect("Server should signal readiness");

        // We can't easily assert much more without connecting to the server,
        // but we can at least verify the server task is still running
        assert!(!server_handle.is_finished());

        // Shut down the server task
        server_handle.abort();

        // Wait for the task to complete
        let _ = server_handle.await;
    }

    /// Accepts one IPv6 and one IPv4 connection on `port` through
    /// `listeners`, checking each lands on the matching loopback address.
    async fn assert_accepts_both_loopbacks(listeners: &mut TcpListenerSet, port: u16) {
        let ipv6_client = TcpStream::connect(SocketAddr::from((Ipv6Addr::LOCALHOST, port)))
            .await
            .unwrap();
        let (ipv6_server, ipv6_client_address) = listeners.accept().await.unwrap();
        assert_eq!(
            ipv6_server.local_addr().unwrap().ip(),
            IpAddr::V6(Ipv6Addr::LOCALHOST)
        );
        assert_eq!(ipv6_client_address, ipv6_client.local_addr().unwrap());

        let ipv4_client = TcpStream::connect(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
            .await
            .unwrap();
        let (ipv4_server, ipv4_client_address) = listeners.accept().await.unwrap();
        assert_eq!(
            ipv4_server.local_addr().unwrap().ip(),
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        );
        assert_eq!(ipv4_client_address, ipv4_client.local_addr().unwrap());
    }

    #[tokio::test]
    async fn test_plain_listener_accepts_dual_stack_hostname() {
        let port = free_dual_stack_port();
        let mut listeners = bind_plain_listener("localhost", port).await.unwrap();
        assert_accepts_both_loopbacks(&mut listeners, port).await;
    }

    #[tokio::test]
    async fn test_tls_listener_accepts_dual_stack_hostname() {
        let port = free_dual_stack_port();
        let mut listeners = bind_tls_listener("localhost", port).await.unwrap();
        assert_accepts_both_loopbacks(&mut listeners, port).await;
    }

    #[tokio::test]
    async fn test_handle_connection_with_new_subscription_check_response_is_valid() {
        // Mock data
        let request = SimpleRequest::new_subscribe(1, "agent".to_string(), "1.0".to_string(), None);
        let input_string = serde_json::to_string(&request).unwrap() + "\n";
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 8080);
        let (_mock_rpc_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;

        // Setup reader and writer
        let reader = input_string.as_bytes();

        let mut writer = Vec::new();
        let (_, message_rx) = mpsc::channel(10);
        let (_shutdown_tx, shutdown_rx) = oneshot::channel();
        let tracker_handle = start_tracker_actor();
        let (emissions_tx, _emissions_rx) = mpsc::channel(10);
        let (pplns_shares_tx, _pplns_shares_rx) = mpsc::channel(10);
        let stats_dir = tempfile::tempdir().unwrap();
        let metrics_handle = metrics::start_metrics(stats_dir.path().to_str().unwrap().to_string())
            .await
            .unwrap();

        let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;

        let ctx = StratumContext {
            found_block_submitter: FoundBlockSubmitter::single_attempt(),
            tracker_handle: tracker_handle.clone(),
            bitcoindrpc_client: BitcoindRpcClient::new(
                &bitcoinrpc_config.url,
                &bitcoinrpc_config.username,
                &bitcoinrpc_config.password,
            )
            .unwrap(),
            metrics: metrics_handle,
            start_difficulty: 10000,
            minimum_difficulty: 1,
            maximum_difficulty: Some(2),
            ignore_difficulty: false,
            validate_addresses: true,
            emissions_tx,
            pplns_shares_tx,
            network: bitcoin::network::Network::Regtest,
            chain_store_handle,
            mode: PoolMode::P2poolv2,
            miner_address: Some(make_test_share_address(1, bitcoin::Network::Testnet4)),
            share_chain: crate::config::Chain::Bitcoin,
            bch_share_network: None,
            cash_share: None,
            template_refresh_tx: None,
            merge_mining_logs: None,
            weak_share_tx: None,
        };

        // Run the handler
        let (_template_tx, template_rx) = watch::channel(None);
        let result = handle_connection(
            reader,
            &mut writer,
            addr,
            message_rx,
            shutdown_rx,
            DEFAULT_VERSION_MASK,
            ctx,
            &SystemTimeProvider {},
            template_rx,
        )
        .await;

        // Verify results
        assert!(
            result.is_ok(),
            "handle_connection should not return an error"
        );

        // Check that response was written
        let response = String::from_utf8_lossy(&writer);
        let responses: Vec<&str> = response.split('\n').filter(|s| !s.is_empty()).collect();
        let response_json: serde_json::Value =
            serde_json::from_str(responses[0]).expect("Response should be valid JSON");
        assert!(
            response_json.is_object(),
            "Response should be a JSON object"
        );

        // Check that the response has a 'result' field which is an array
        let result = response_json
            .get("result")
            .expect("Response should have a 'result' field");
        assert!(result.is_array(), "'result' should be an array");

        // For subscribe, result should be an array of length 3
        let result_array = result.as_array().unwrap();
        assert_eq!(result_array.len(), 3, "'result' array should have length 3");

        // The first element should be an array (subscriptions)
        assert!(result_array[0][0].is_array(),);

        assert_eq!(result_array[0][0][0], "mining.notify");
        assert_eq!(result_array[0][0][1].as_str().unwrap().len(), 9); // 8 bytes + 1 for the suffix

        // The second element should be an array (extranonce)
        assert!(result_array[0][1].is_array(),);
        assert_eq!(result_array[0][1][0], "mining.set_difficulty");
        assert_eq!(result_array[0][1][1].as_str().unwrap().len(), 9);

        // The third element can be a string or number (extranonce2_size), just check it exists
        assert!(result_array[1].is_string(),);
        assert_eq!(result_array[1].as_str().unwrap().len(), 8);

        // enonce2 size
        assert_eq!(result_array[2], 8);

        let set_difficulty_response = responses[1];
        let set_difficulty_json: serde_json::Value = serde_json::from_str(set_difficulty_response)
            .expect("Set difficulty response should be valid JSON");
        assert!(
            set_difficulty_json.is_object(),
            "Set difficulty response should be a JSON object"
        );
        assert_eq!(
            set_difficulty_json.get("method").unwrap(),
            "mining.set_difficulty",
            "Set difficulty response should have method 'mining.set_difficulty'"
        );
        assert_eq!(
            set_difficulty_json.get("params").unwrap(),
            &serde_json::json!([10000]),
            "Set difficulty response should have params [10000]"
        );

        assert!(response.ends_with("\n"),);
    }

    #[tokio::test]
    async fn test_handle_connection_flushes_response_while_connection_is_open() {
        let (_mock_rpc_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 8080);
        let (_, message_rx) = mpsc::channel(10);
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let tracker_handle = start_tracker_actor();
        let (emissions_tx, _emissions_rx) = mpsc::channel(10);
        let (pplns_shares_tx, _pplns_shares_rx) = mpsc::channel(10);
        let stats_dir = tempfile::tempdir().unwrap();
        let metrics_handle = metrics::start_metrics(stats_dir.path().to_str().unwrap().to_string())
            .await
            .unwrap();
        let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;

        let ctx = StratumContext {
            found_block_submitter: FoundBlockSubmitter::single_attempt(),
            tracker_handle: tracker_handle.clone(),
            bitcoindrpc_client: BitcoindRpcClient::new(
                &bitcoinrpc_config.url,
                &bitcoinrpc_config.username,
                &bitcoinrpc_config.password,
            )
            .unwrap(),
            metrics: metrics_handle,
            start_difficulty: 10000,
            minimum_difficulty: 1,
            maximum_difficulty: Some(2),
            ignore_difficulty: false,
            validate_addresses: true,
            emissions_tx,
            pplns_shares_tx,
            network: bitcoin::network::Network::Regtest,
            chain_store_handle,
            mode: PoolMode::P2poolv2,
            miner_address: Some(make_test_share_address(1, bitcoin::Network::Testnet4)),
            share_chain: crate::config::Chain::Bitcoin,
            bch_share_network: None,
            cash_share: None,
            template_refresh_tx: None,
            merge_mining_logs: None,
            weak_share_tx: None,
        };

        //* The server writes through a BufWriter, which like a TLS session
        //* accepts bytes it has not yet put on the wire.
        let (client_stream, server_stream) = duplex(64 * 1024);
        let (server_reader, server_writer) = split(server_stream);
        let (client_reader, mut client_writer) = split(client_stream);
        let (_template_tx, template_rx) = watch::channel(None);
        let handler = tokio::spawn(async move {
            handle_connection(
                BufReader::new(server_reader),
                BufWriter::new(server_writer),
                addr,
                message_rx,
                shutdown_rx,
                DEFAULT_VERSION_MASK,
                ctx,
                &SystemTimeProvider {},
                template_rx,
            )
            .await
        });

        let request = SimpleRequest::new_subscribe(1, "agent".to_string(), "1.0".to_string(), None);
        let request_line = serde_json::to_string(&request).unwrap() + "\n";
        client_writer
            .write_all(request_line.as_bytes())
            .await
            .unwrap();

        //* The connection stays open, so the response only arrives if the
        //* server flushed it after writing.
        let mut client_lines = BufReader::new(client_reader).lines();
        let response_line = timeout(Duration::from_secs(2), client_lines.next_line())
            .await
            .expect("subscribe response should reach the client while the connection is open")
            .unwrap()
            .expect("connection should still be open");
        let response_json: serde_json::Value = serde_json::from_str(&response_line).unwrap();
        assert_eq!(response_json["id"], 1);
        assert!(response_json["result"].is_array());

        shutdown_tx.send(()).unwrap();
        assert!(handler.await.unwrap().is_ok());
    }

    #[tokio::test]
    async fn test_handle_connection_invalid_json() {
        // Invalid JSON input
        let input = b"not valid json\n";
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 8080);

        // Setup reader and writer
        let reader = &input[..];
        let mut writer = Vec::new();
        let (_, message_rx) = mpsc::channel(10);
        let (_shutdown_tx, shutdown_rx) = oneshot::channel();
        let tracker_handle = start_tracker_actor();
        let (_mock_rpc_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        let (emissions_tx, _emissions_rx) = mpsc::channel(10);
        let (pplns_shares_tx, _pplns_shares_rx) = mpsc::channel(10);
        let stats_dir = tempfile::tempdir().unwrap();
        let metrics_handle = metrics::start_metrics(stats_dir.path().to_str().unwrap().to_string())
            .await
            .unwrap();

        let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;

        let ctx = StratumContext {
            found_block_submitter: FoundBlockSubmitter::single_attempt(),
            tracker_handle: tracker_handle.clone(),
            bitcoindrpc_client: BitcoindRpcClient::new(
                &bitcoinrpc_config.url,
                &bitcoinrpc_config.username,
                &bitcoinrpc_config.password,
            )
            .unwrap(),
            metrics: metrics_handle,
            start_difficulty: 10000,
            minimum_difficulty: 1,
            maximum_difficulty: Some(2),
            ignore_difficulty: false,
            validate_addresses: true,
            emissions_tx,
            pplns_shares_tx,
            network: bitcoin::network::Network::Regtest,
            chain_store_handle,
            mode: PoolMode::P2poolv2,
            miner_address: Some(make_test_share_address(1, bitcoin::Network::Testnet4)),
            share_chain: crate::config::Chain::Bitcoin,
            bch_share_network: None,
            cash_share: None,
            template_refresh_tx: None,
            merge_mining_logs: None,
            weak_share_tx: None,
        };

        // Run the handler
        let (_template_tx, template_rx) = watch::channel(None);
        let result = handle_connection(
            reader,
            &mut writer,
            addr,
            message_rx,
            shutdown_rx,
            DEFAULT_VERSION_MASK,
            ctx,
            &SystemTimeProvider {},
            template_rx,
        )
        .await;

        // Verify results - invalid JSON should return a parse error and close
        assert!(
            result.is_err(),
            "handle_connection should return error for invalid JSON"
        );

        // Check that a parse error response was written
        let response = String::from_utf8_lossy(&writer);
        assert!(
            !response.is_empty(),
            "Parse error response should be written"
        );
        let parsed: serde_json::Value =
            serde_json::from_str(response.trim()).expect("Response should be valid JSON");
        assert_eq!(parsed["result"], serde_json::Value::Null);
        assert!(parsed["error"].is_array(), "Error should be an array");
        assert_eq!(parsed["error"][0], -32700, "Error code should be -32700");
        assert_eq!(parsed["error"][1], "Parse error");
    }

    #[tokio::test]
    async fn test_handle_connection_line_too_long() {
        // Create a line that exceeds the max length (8KB)
        let mut long_input = String::with_capacity(10 * 1024);
        long_input.push_str("{\"id\":1,\"method\":\"mining.subscribe\",\"params\":[\"");
        while long_input.len() < 9 * 1024 {
            long_input.push_str("aaaaaaaaaa");
        }
        long_input.push_str("\"]}\n");

        let input = long_input.as_bytes();
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 8080);

        // Setup reader and writer
        let mut writer = Vec::new();
        let (_, message_rx) = mpsc::channel(10);
        let (_shutdown_tx, shutdown_rx) = oneshot::channel();
        let tracker_handle = start_tracker_actor();
        let (_mock_rpc_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        let (emissions_tx, _emissions_rx) = mpsc::channel(10);
        let (pplns_shares_tx, _pplns_shares_rx) = mpsc::channel(10);
        let stats_dir = tempfile::tempdir().unwrap();
        let metrics_handle = metrics::start_metrics(stats_dir.path().to_str().unwrap().to_string())
            .await
            .unwrap();

        let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;

        let ctx = StratumContext {
            found_block_submitter: FoundBlockSubmitter::single_attempt(),
            tracker_handle: tracker_handle.clone(),
            bitcoindrpc_client: BitcoindRpcClient::new(
                &bitcoinrpc_config.url,
                &bitcoinrpc_config.username,
                &bitcoinrpc_config.password,
            )
            .unwrap(),
            start_difficulty: 10000,
            minimum_difficulty: 1,
            maximum_difficulty: Some(2),
            ignore_difficulty: false,
            validate_addresses: true,
            emissions_tx,
            pplns_shares_tx,
            metrics: metrics_handle,
            network: bitcoin::network::Network::Regtest,
            chain_store_handle,
            mode: PoolMode::P2poolv2,
            miner_address: Some(make_test_share_address(1, bitcoin::Network::Testnet4)),
            share_chain: crate::config::Chain::Bitcoin,
            bch_share_network: None,
            cash_share: None,
            template_refresh_tx: None,
            merge_mining_logs: None,
            weak_share_tx: None,
        };

        // Run the handler
        let (_template_tx, template_rx) = watch::channel(None);
        let result = handle_connection(
            input,
            &mut writer,
            addr,
            message_rx,
            shutdown_rx,
            DEFAULT_VERSION_MASK,
            ctx,
            &SystemTimeProvider {},
            template_rx,
        )
        .await;

        // Returns an error, so we can close the connection gracefully.
        assert!(
            result.is_err(),
            "handle_connection should handle line-too-long gracefully"
        );

        // No response should be written for a line that's too long
        assert!(
            writer.is_empty(),
            "No response should be written for too-long lines"
        );
    }

    #[tokio::test]
    async fn test_handle_connection_double_subscribe_closes_connection() {
        // Prepare two subscribe requests in a row
        let request1 =
            SimpleRequest::new_subscribe(1, "agent".to_string(), "1.0".to_string(), None);
        let request2 =
            SimpleRequest::new_subscribe(2, "agent".to_string(), "1.0".to_string(), None);
        let input_string = format!(
            "{}\n{}\n",
            serde_json::to_string(&request1).unwrap(),
            serde_json::to_string(&request2).unwrap()
        );
        let addr = std::net::SocketAddr::new(
            std::net::IpAddr::V4(std::net::Ipv4Addr::new(127, 0, 0, 1)),
            8081,
        );

        // Setup reader and writer
        let reader = input_string.as_bytes();
        let mut writer = Vec::new();
        let (_, message_rx) = mpsc::channel(10);
        let (_shutdown_tx, shutdown_rx) = oneshot::channel();
        let tracker_handle = start_tracker_actor();
        let (_mock_rpc_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        let (emissions_tx, _emissions_rx) = mpsc::channel(10);
        let (pplns_shares_tx, _pplns_shares_rx) = mpsc::channel(10);
        let stats_dir = tempfile::tempdir().unwrap();
        let metrics_handle = metrics::start_metrics(stats_dir.path().to_str().unwrap().to_string())
            .await
            .unwrap();

        let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;

        let ctx = StratumContext {
            found_block_submitter: FoundBlockSubmitter::single_attempt(),
            tracker_handle: tracker_handle.clone(),
            bitcoindrpc_client: BitcoindRpcClient::new(
                &bitcoinrpc_config.url,
                &bitcoinrpc_config.username,
                &bitcoinrpc_config.password,
            )
            .unwrap(),
            start_difficulty: 10000,
            minimum_difficulty: 1,
            maximum_difficulty: Some(2),
            ignore_difficulty: false,
            validate_addresses: true,
            emissions_tx,
            pplns_shares_tx,
            network: bitcoin::network::Network::Regtest,
            metrics: metrics_handle,
            chain_store_handle,
            mode: PoolMode::P2poolv2,
            miner_address: Some(make_test_share_address(1, bitcoin::Network::Testnet4)),
            share_chain: crate::config::Chain::Bitcoin,
            bch_share_network: None,
            cash_share: None,
            template_refresh_tx: None,
            merge_mining_logs: None,
            weak_share_tx: None,
        };

        // Run the handler
        let (_template_tx, template_rx) = watch::channel(None);
        let result = server::handle_connection(
            reader,
            &mut writer,
            addr,
            message_rx,
            shutdown_rx,
            DEFAULT_VERSION_MASK,
            ctx,
            &SystemTimeProvider {},
            template_rx,
        )
        .await;

        // Should return error, so we can close the connection gracefully.
        assert!(
            result.is_err(),
            "handle_connection should close connection on double subscribe"
        );

        // Only one response should be written (for the first subscribe)
        let response = String::from_utf8_lossy(&writer);
        let responses: Vec<&str> = response.split('\n').filter(|s| !s.is_empty()).collect();
        assert_eq!(responses.len(), 2);

        // The response should be a valid subscribe response
        let response_json: serde_json::Value =
            serde_json::from_str(responses[0]).expect("Response should be valid JSON");
        assert!(
            response_json.is_object(),
            "Response should be a JSON object"
        );
        assert!(
            response_json.get("result").is_some(),
            "Subscribe response should have 'result'"
        );
    }

    #[tokio::test]
    async fn test_handle_connection_should_include_responses_after_authorization() {
        // Create message channel and shutdown channel
        let (message_tx, message_rx) = mpsc::channel(10);
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let (_mock_rpc_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;

        // Create a channel to get the writer result for verification
        let (writer_tx, writer_rx) = oneshot::channel::<Vec<u8>>();

        // Create input with subscribe and authorize messages
        let subscribe_message =
            SimpleRequest::new_subscribe(1, "agent".to_string(), "1.0".to_string(), None);
        let subscribe_str = serde_json::to_string(&subscribe_message).unwrap();

        let authorize_message = SimpleRequest::new_authorize(
            2,
            "tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx".to_string(),
            Some("test_password".to_string()),
        );
        let authorize_str = serde_json::to_string(&authorize_message).unwrap();

        // Create mock IO objects
        let mut mock_reader = tokio_test::io::Builder::new()
            .read(format!("{subscribe_str}\n").as_bytes())
            .read(format!("{authorize_str}\n").as_bytes())
            .wait(std::time::Duration::from_millis(10_000)) // Wait for 10 seconds before continuing
            .build();

        let mut writer = Vec::new();
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 8082);
        let tracker_handle = start_tracker_actor();
        let (emissions_tx, _emissions_rx) = mpsc::channel(10);
        let (pplns_shares_tx, _pplns_shares_rx) = mpsc::channel(10);
        let stats_dir = tempfile::tempdir().unwrap();
        let metrics_handle = metrics::start_metrics(stats_dir.path().to_str().unwrap().to_string())
            .await
            .unwrap();

        let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;

        let ctx = StratumContext {
            found_block_submitter: FoundBlockSubmitter::single_attempt(),
            tracker_handle: tracker_handle.clone(),
            bitcoindrpc_client: BitcoindRpcClient::new(
                &bitcoinrpc_config.url,
                &bitcoinrpc_config.username,
                &bitcoinrpc_config.password,
            )
            .unwrap(),
            start_difficulty: 10000,
            minimum_difficulty: 1,
            maximum_difficulty: Some(2),
            ignore_difficulty: false,
            validate_addresses: true,
            emissions_tx,
            pplns_shares_tx,
            network: bitcoin::network::Network::Testnet4,
            metrics: metrics_handle,
            chain_store_handle,
            mode: PoolMode::P2poolv2,
            miner_address: Some(make_test_share_address(1, bitcoin::Network::Testnet4)),
            share_chain: crate::config::Chain::Bitcoin,
            bch_share_network: None,
            cash_share: None,
            template_refresh_tx: None,
            merge_mining_logs: None,
            weak_share_tx: None,
        };

        // Spawn the handler in a separate task
        let (_template_tx, template_rx) = watch::channel(None);
        let handle = tokio::spawn(async move {
            // Wrap the mock reader with a BufReader to implement AsyncBufReadExt
            let buf_reader = tokio::io::BufReader::new(&mut mock_reader);
            let result = handle_connection(
                buf_reader,
                &mut writer,
                addr,
                message_rx,
                shutdown_rx,
                DEFAULT_VERSION_MASK,
                ctx,
                &SystemTimeProvider {},
                template_rx,
            )
            .await;

            assert!(
                result.is_ok(),
                "handle_connection should gracefully handle shutdown"
            );

            // Send the writer content for verification
            let _ = writer_tx.send(writer);
        });

        // Wait for processing to start
        tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;

        message_tx
            .send(Arc::new("test message".to_string()))
            .await
            .expect("Failed to send message");

        // Wait to allow message processing
        tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;

        // Send shutdown signal to end the test
        shutdown_tx
            .send(())
            .expect("Failed to send shutdown signal");

        // Wait for the task to complete
        let _ = handle.await;

        // Get the writer content and verify
        let writer_content = writer_rx.await.expect("Failed to get writer content");
        let response_str = String::from_utf8_lossy(&writer_content);

        // Verify responses were sent for subscribe and authorize
        let responses: Vec<&str> = response_str.split('\n').filter(|s| !s.is_empty()).collect();
        assert_eq!(
            responses.len(),
            5,
            "Should have responses for subscribe, authorize and the test message."
        );

        // Parse and verify each response
        let subscribe_response: serde_json::Value =
            serde_json::from_str(responses[0]).expect("Subscribe response should be valid JSON");
        assert!(
            subscribe_response.get("result").is_some(),
            "Subscribe response should have 'result' field"
        );
    }

    #[tokio::test]
    async fn test_handle_connection_should_not_include_responses_before_authorization() {
        // Create message channel and shutdown channel
        let (message_tx, message_rx) = mpsc::channel(10);
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let (_mock_rpc_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;

        // Create a channel to get the writer result for verification
        let (writer_tx, writer_rx) = oneshot::channel::<Vec<u8>>();

        // Create input with subscribe and authorize messages
        let subscribe_message =
            SimpleRequest::new_subscribe(1, "agent".to_string(), "1.0".to_string(), None);
        let subscribe_str = serde_json::to_string(&subscribe_message).unwrap();

        // Create mock IO objects
        let mut mock_reader = tokio_test::io::Builder::new()
            .read(format!("{subscribe_str}\n").as_bytes())
            .wait(std::time::Duration::from_millis(10_000)) // Wait for 10 seconds before continuing
            .build();

        let mut writer = Vec::new();
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 8082);
        let tracker_handle = start_tracker_actor();
        let (emissions_tx, _emissions_rx) = mpsc::channel(10);
        let (pplns_shares_tx, _pplns_shares_rx) = mpsc::channel(10);
        let stats_dir = tempfile::tempdir().unwrap();
        let metrics_handle = metrics::start_metrics(stats_dir.path().to_str().unwrap().to_string())
            .await
            .unwrap();

        let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;

        let ctx = StratumContext {
            found_block_submitter: FoundBlockSubmitter::single_attempt(),
            tracker_handle: tracker_handle.clone(),
            bitcoindrpc_client: BitcoindRpcClient::new(
                &bitcoinrpc_config.url,
                &bitcoinrpc_config.username,
                &bitcoinrpc_config.password,
            )
            .unwrap(),
            start_difficulty: 10000,
            minimum_difficulty: 1,
            maximum_difficulty: Some(2),
            ignore_difficulty: false,
            validate_addresses: true,
            emissions_tx,
            pplns_shares_tx,
            network: bitcoin::network::Network::Regtest,
            metrics: metrics_handle,
            chain_store_handle,
            mode: PoolMode::P2poolv2,
            miner_address: Some(make_test_share_address(1, bitcoin::Network::Testnet4)),
            share_chain: crate::config::Chain::Bitcoin,
            bch_share_network: None,
            cash_share: None,
            template_refresh_tx: None,
            merge_mining_logs: None,
            weak_share_tx: None,
        };

        // Spawn the handler in a separate task
        let (_template_tx, template_rx) = watch::channel(None);
        let handle = tokio::spawn(async move {
            // Wrap the mock reader with a BufReader to implement AsyncBufReadExt
            let buf_reader = tokio::io::BufReader::new(&mut mock_reader);
            let result = handle_connection(
                buf_reader,
                &mut writer,
                addr,
                message_rx,
                shutdown_rx,
                DEFAULT_VERSION_MASK,
                ctx,
                &SystemTimeProvider {},
                template_rx,
            )
            .await;

            assert!(
                result.is_ok(),
                "handle_connection should gracefully handle shutdown"
            );

            // Send the writer content for verification
            let _ = writer_tx.send(writer);
        });

        // Wait for processing to start
        tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;

        message_tx
            .send(Arc::new("test message".to_string()))
            .await
            .expect("Failed to send message");

        // Wait to allow message processing
        tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;

        // Send shutdown signal to end the test
        shutdown_tx
            .send(())
            .expect("Failed to send shutdown signal");

        // Wait for the task to complete
        let _ = handle.await;

        // Get the writer content and verify
        let writer_content = writer_rx.await.expect("Failed to get writer content");
        let response_str = String::from_utf8_lossy(&writer_content);

        // Verify responses were sent for subscribe and authorize
        let responses: Vec<&str> = response_str.split('\n').filter(|s| !s.is_empty()).collect();
        assert_eq!(responses.len(), 2, "Should have responses for subscribe");

        // Parse and verify each response
        let subscribe_response: serde_json::Value =
            serde_json::from_str(responses[0]).expect("Subscribe response should be valid JSON");
        assert!(
            subscribe_response.get("result").is_some(),
            "Subscribe response should have 'result' field"
        );
    }

    /// Test that connection times out when no subscribe/authorize is received.
    #[test]
    fn test_handle_connection_first_share_timeout_should_timeout() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        runtime.block_on(async {
            tokio::time::pause();

            let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 8083);
            let mut writer = Vec::new();
            let (_, message_rx) = mpsc::channel(10);
            let (_shutdown_tx, shutdown_rx) = oneshot::channel();
            let tracker_handle = start_tracker_actor();
            let (_mock_rpc_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
            let (emissions_tx, _emissions_rx) = mpsc::channel(10);
            let (pplns_shares_tx, _pplns_shares_rx) = mpsc::channel(10);
            let stats_dir = tempfile::tempdir().unwrap();
            let metrics_handle =
                metrics::start_metrics(stats_dir.path().to_str().unwrap().to_string())
                    .await
                    .unwrap();

            let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(false).await;

            let ctx = StratumContext {
                found_block_submitter: FoundBlockSubmitter::single_attempt(),
                tracker_handle: tracker_handle.clone(),
                bitcoindrpc_client: BitcoindRpcClient::new(
                    &bitcoinrpc_config.url,
                    &bitcoinrpc_config.username,
                    &bitcoinrpc_config.password,
                )
                .unwrap(),
                metrics: metrics_handle,
                start_difficulty: 10000,
                minimum_difficulty: 1,
                maximum_difficulty: Some(2),
                ignore_difficulty: false,
                validate_addresses: true,
                emissions_tx,
                pplns_shares_tx,
                network: bitcoin::network::Network::Regtest,
                chain_store_handle,
                mode: PoolMode::P2poolv2,
                miner_address: Some(make_test_share_address(1, bitcoin::Network::Testnet4)),
                share_chain: crate::config::Chain::Bitcoin,
                bch_share_network: None,
                cash_share: None,
                template_refresh_tx: None,
                merge_mining_logs: None,
                weak_share_tx: None,
            };

            // wait for subscribe/authorize messages
            let mut mock_reader = tokio_test::io::Builder::new()
                .wait(tokio::time::Duration::from_secs(100_000))
                .build();

            let time_provider = TestTimeProvider::new(std::time::SystemTime::now());
            let mut time_provider_cloned = time_provider.clone();

            let (_template_tx, template_rx) = watch::channel(None);
            let handle = tokio::spawn(async move {
                let buf_reader = tokio::io::BufReader::new(&mut mock_reader);
                handle_connection(
                    buf_reader,
                    &mut writer,
                    addr,
                    message_rx,
                    shutdown_rx,
                    DEFAULT_VERSION_MASK,
                    ctx,
                    &time_provider,
                    template_rx,
                )
                .await
            });

            // set time queried for timeout
            time_provider_cloned.set_since_epoch(time_provider_cloned.seconds_since_epoch() + 901);
            // push forward tokio time for triggering tick
            tokio::time::advance(tokio::time::Duration::from_secs(901)).await;

            let result = handle.await.unwrap();
            assert!(result.is_ok());
        });
    }

    /// Test that connection times out after inactivity (authorized but no shares).
    #[test_log::test]
    fn test_handle_connection_inactivity_timeout() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        runtime.block_on(async {
            tokio::time::pause();

            let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 8084);
            let mut writer = Vec::new();
            let (_, message_rx) = mpsc::channel(10);
            let (_shutdown_tx, shutdown_rx) = oneshot::channel();
            let tracker_handle = start_tracker_actor();
            let (_mock_rpc_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
            let (emissions_tx, _emissions_rx) = mpsc::channel(10);
            let (pplns_shares_tx, _pplns_shares_rx) = mpsc::channel(10);
            let stats_dir = tempfile::tempdir().unwrap();
            let metrics_handle =
                metrics::start_metrics(stats_dir.path().to_str().unwrap().to_string())
                    .await
                    .unwrap();

            let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(false).await;

            let ctx = StratumContext {
                found_block_submitter: FoundBlockSubmitter::single_attempt(),
                tracker_handle: tracker_handle.clone(),
                bitcoindrpc_client: BitcoindRpcClient::new(
                    &bitcoinrpc_config.url,
                    &bitcoinrpc_config.username,
                    &bitcoinrpc_config.password,
                )
                .unwrap(),
                metrics: metrics_handle,
                start_difficulty: 10000,
                minimum_difficulty: 1,
                maximum_difficulty: Some(2),
                ignore_difficulty: false,
                validate_addresses: true,
                emissions_tx,
                pplns_shares_tx,
                network: bitcoin::network::Network::Signet,
                chain_store_handle,
                mode: PoolMode::P2poolv2,
                miner_address: Some(make_test_share_address(1, bitcoin::Network::Testnet4)),
                share_chain: crate::config::Chain::Bitcoin,
                bch_share_network: None,
                cash_share: None,
                template_refresh_tx: None,
                merge_mining_logs: None,
                weak_share_tx: None,
            };

            let subscribe_message =
                SimpleRequest::new_subscribe(1, "agent".to_string(), "1.0".to_string(), None);
            let subscribe_str = serde_json::to_string(&subscribe_message).unwrap();

            let authorize_message = SimpleRequest::new_authorize(
                2,
                "tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx".to_string(),
                Some("test_password".to_string()),
            );
            let _authorize_str = serde_json::to_string(&authorize_message).unwrap();

            // Wait for a long while for new messages
            let mut mock_reader = tokio_test::io::Builder::new()
                .read(format!("{subscribe_str}\n").as_bytes())
                //.read(format!("{authorize_str}\n").as_bytes())
                .wait(tokio::time::Duration::from_secs(100_000))
                .build();

            let time_provider = TestTimeProvider::new(std::time::SystemTime::now());
            let mut time_provider_cloned = time_provider.clone();

            let (_template_tx, template_rx) = watch::channel(None);
            let handle = tokio::spawn(async move {
                let buf_reader = tokio::io::BufReader::new(&mut mock_reader);
                handle_connection(
                    buf_reader,
                    &mut writer,
                    addr,
                    message_rx,
                    shutdown_rx,
                    DEFAULT_VERSION_MASK,
                    ctx,
                    &time_provider,
                    template_rx,
                )
                .await
            });

            // set time queried for timeout
            time_provider_cloned.set_since_epoch(time_provider_cloned.seconds_since_epoch() + 901);
            // push forward tokio time for triggering tick
            tokio::time::advance(tokio::time::Duration::from_secs(901)).await;

            let result = handle.await.unwrap();
            assert!(result.is_ok());
        });
    }

    /// Helper to create a PreparedNotifyParams for testing.
    fn create_test_prepared_notify() -> Arc<PreparedNotifyParams> {
        use crate::accounting::OutputPair;
        use crate::stratum::work::block_template::BlockTemplate;
        use crate::stratum::work::prepared_notify::PreparedNotifyParamsBuilder;
        use bitcoin::{CompactTarget, CompressedPublicKey, Network};

        let data =
            include_str!("../../../p2poolv2_tests/test_data/gbt/regtest/ckpool/one-txn/gbt.json");
        let template: BlockTemplate =
            serde_json::from_str(data).expect("Failed to parse BlockTemplate");
        let template = Arc::new(template);

        let miner_pubkey: CompressedPublicKey =
            "020202020202020202020202020202020202020202020202020202020202020202"
                .parse()
                .unwrap();
        let address = bitcoin::Address::p2wpkh(&miner_pubkey, Network::Signet);
        let output_distribution = vec![OutputPair {
            address: address.into(),
            amount: bitcoin::Amount::from_sat(template.coinbasevalue),
        }];

        let prepared =
            PreparedNotifyParamsBuilder::new(template, output_distribution, b"test_pool", false)
                .bits(CompactTarget::from_consensus(0x1d00ffff))
                .build()
                .expect("PreparedNotifyParamsBuilder::build should succeed");

        Arc::new(prepared)
    }

    /// Test that the first notify is sent after authorization when a template
    /// is already available in the watch channel (needs_first_notify branch).
    #[tokio::test]
    async fn test_handle_connection_sends_first_notify_after_authorize() {
        let (_message_tx, message_rx) = mpsc::channel(10);
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let (_mock_rpc_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        let (writer_tx, writer_rx) = oneshot::channel::<Vec<u8>>();

        let subscribe_message =
            SimpleRequest::new_subscribe(1, "agent".to_string(), "1.0".to_string(), None);
        let subscribe_str = serde_json::to_string(&subscribe_message).unwrap();

        let authorize_message = SimpleRequest::new_authorize(
            2,
            "tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx".to_string(),
            Some("test_password".to_string()),
        );
        let authorize_str = serde_json::to_string(&authorize_message).unwrap();

        let mut mock_reader = tokio_test::io::Builder::new()
            .read(format!("{subscribe_str}\n").as_bytes())
            .read(format!("{authorize_str}\n").as_bytes())
            .wait(std::time::Duration::from_millis(10_000))
            .build();

        let mut writer = Vec::new();
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 8090);
        let tracker_handle = start_tracker_actor();
        let (emissions_tx, _emissions_rx) = mpsc::channel(10);
        let (pplns_shares_tx, _pplns_shares_rx) = mpsc::channel(10);
        let stats_dir = tempfile::tempdir().unwrap();
        let metrics_handle = metrics::start_metrics(stats_dir.path().to_str().unwrap().to_string())
            .await
            .unwrap();

        let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;

        let ctx = StratumContext {
            found_block_submitter: FoundBlockSubmitter::single_attempt(),
            tracker_handle: tracker_handle.clone(),
            bitcoindrpc_client: BitcoindRpcClient::new(
                &bitcoinrpc_config.url,
                &bitcoinrpc_config.username,
                &bitcoinrpc_config.password,
            )
            .unwrap(),
            metrics: metrics_handle,
            start_difficulty: 10000,
            minimum_difficulty: 1,
            maximum_difficulty: Some(2),
            ignore_difficulty: false,
            validate_addresses: true,
            emissions_tx,
            pplns_shares_tx,
            network: bitcoin::network::Network::Testnet4,
            chain_store_handle,
            mode: PoolMode::P2poolv2,
            miner_address: Some(make_test_share_address(1, bitcoin::Network::Testnet4)),
            share_chain: crate::config::Chain::Bitcoin,
            bch_share_network: None,
            cash_share: None,
            template_refresh_tx: None,
            merge_mining_logs: None,
            weak_share_tx: None,
        };

        // Pre-load a template before starting handle_connection
        let prepared = create_test_prepared_notify();
        let (_template_tx, template_rx) = watch::channel(Some(prepared));

        let handle = tokio::spawn(async move {
            let buf_reader = tokio::io::BufReader::new(&mut mock_reader);
            let result = handle_connection(
                buf_reader,
                &mut writer,
                addr,
                message_rx,
                shutdown_rx,
                DEFAULT_VERSION_MASK,
                ctx,
                &SystemTimeProvider {},
                template_rx,
            )
            .await;

            assert!(
                result.is_ok(),
                "handle_connection should gracefully handle shutdown"
            );
            let _ = writer_tx.send(writer);
        });

        // Wait for subscribe + authorize + first notify to be processed
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        shutdown_tx
            .send(())
            .expect("Failed to send shutdown signal");

        let _ = handle.await;

        let writer_content = writer_rx.await.expect("Failed to get writer content");
        let response_str = String::from_utf8_lossy(&writer_content);
        let responses: Vec<&str> = response_str.split('\n').filter(|s| !s.is_empty()).collect();

        // Expect: subscribe response, set_difficulty, authorize response,
        // version mask, and the first notify from the template
        assert!(
            responses.len() >= 5,
            "Should have at least 5 responses (subscribe, set_difficulty, authorize, version mask, first notify), got {}",
            responses.len()
        );

        // The last response should be a mining.notify message
        let last_response: serde_json::Value = serde_json::from_str(responses[responses.len() - 1])
            .expect("Last response should be valid JSON");
        assert_eq!(
            last_response.get("method").and_then(|m| m.as_str()),
            Some("mining.notify"),
            "Last response should be a mining.notify message"
        );

        // Verify notify params structure
        let params = last_response["params"]
            .as_array()
            .expect("notify params should be an array");
        assert_eq!(params.len(), 9, "mining.notify should have 9 params");

        // Job ID should not be the placeholder
        let job_id = params[0].as_str().unwrap();
        assert_ne!(
            job_id, "0000000000000000",
            "Job ID should be filled in, not placeholder"
        );
    }

    /// Test that a notify is sent when a new template arrives on
    /// template_rx after the session is authorized (template_rx.changed branch).
    #[tokio::test]
    async fn test_handle_connection_sends_notify_on_template_change() {
        let (_message_tx, message_rx) = mpsc::channel(10);
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let (_mock_rpc_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        let (writer_tx, writer_rx) = oneshot::channel::<Vec<u8>>();

        let subscribe_message =
            SimpleRequest::new_subscribe(1, "agent".to_string(), "1.0".to_string(), None);
        let subscribe_str = serde_json::to_string(&subscribe_message).unwrap();

        let authorize_message = SimpleRequest::new_authorize(
            2,
            "tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx".to_string(),
            Some("test_password".to_string()),
        );
        let authorize_str = serde_json::to_string(&authorize_message).unwrap();

        let mut mock_reader = tokio_test::io::Builder::new()
            .read(format!("{subscribe_str}\n").as_bytes())
            .read(format!("{authorize_str}\n").as_bytes())
            .wait(std::time::Duration::from_millis(10_000))
            .build();

        let mut writer = Vec::new();
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 8091);
        let tracker_handle = start_tracker_actor();
        let (emissions_tx, _emissions_rx) = mpsc::channel(10);
        let (pplns_shares_tx, _pplns_shares_rx) = mpsc::channel(10);
        let stats_dir = tempfile::tempdir().unwrap();
        let metrics_handle = metrics::start_metrics(stats_dir.path().to_str().unwrap().to_string())
            .await
            .unwrap();

        let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;

        let ctx = StratumContext {
            found_block_submitter: FoundBlockSubmitter::single_attempt(),
            tracker_handle: tracker_handle.clone(),
            bitcoindrpc_client: BitcoindRpcClient::new(
                &bitcoinrpc_config.url,
                &bitcoinrpc_config.username,
                &bitcoinrpc_config.password,
            )
            .unwrap(),
            metrics: metrics_handle,
            start_difficulty: 10000,
            minimum_difficulty: 1,
            maximum_difficulty: Some(2),
            ignore_difficulty: false,
            validate_addresses: true,
            emissions_tx,
            pplns_shares_tx,
            network: bitcoin::network::Network::Testnet4,
            chain_store_handle,
            mode: PoolMode::P2poolv2,
            miner_address: Some(make_test_share_address(1, bitcoin::Network::Testnet4)),
            share_chain: crate::config::Chain::Bitcoin,
            bch_share_network: None,
            cash_share: None,
            template_refresh_tx: None,
            merge_mining_logs: None,
            weak_share_tx: None,
        };

        // Start with no template - will send one after authorization
        let (template_tx, template_rx) = watch::channel(None);

        let handle = tokio::spawn(async move {
            let buf_reader = tokio::io::BufReader::new(&mut mock_reader);
            let result = handle_connection(
                buf_reader,
                &mut writer,
                addr,
                message_rx,
                shutdown_rx,
                DEFAULT_VERSION_MASK,
                ctx,
                &SystemTimeProvider {},
                template_rx,
            )
            .await;

            assert!(
                result.is_ok(),
                "handle_connection should gracefully handle shutdown"
            );
            let _ = writer_tx.send(writer);
        });

        // Wait for subscribe + authorize to be processed
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        // Now send a template update through the watch channel
        let prepared = create_test_prepared_notify();
        template_tx
            .send(Some(prepared))
            .expect("Failed to send template");

        // Wait for the notify to be processed
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        shutdown_tx
            .send(())
            .expect("Failed to send shutdown signal");

        let _ = handle.await;

        let writer_content = writer_rx.await.expect("Failed to get writer content");
        let response_str = String::from_utf8_lossy(&writer_content);
        let responses: Vec<&str> = response_str.split('\n').filter(|s| !s.is_empty()).collect();

        // Expect: subscribe response, set_difficulty, authorize response,
        // version mask, and the notify from the template change
        assert!(
            responses.len() >= 5,
            "Should have at least 5 responses (subscribe, set_difficulty, authorize, version mask, template notify), got {}",
            responses.len()
        );

        // Find the mining.notify response
        let notify_responses: Vec<&str> = responses
            .iter()
            .filter(|r| {
                serde_json::from_str::<serde_json::Value>(r)
                    .ok()
                    .and_then(|v| v.get("method").and_then(|m| m.as_str()).map(String::from))
                    == Some("mining.notify".to_string())
            })
            .copied()
            .collect();

        assert!(
            !notify_responses.is_empty(),
            "Should have at least one mining.notify response from template change"
        );

        // Verify the notify message structure
        let notify_json: serde_json::Value =
            serde_json::from_str(notify_responses[0]).expect("Notify should be valid JSON");
        let params = notify_json["params"]
            .as_array()
            .expect("notify params should be an array");
        assert_eq!(params.len(), 9, "mining.notify should have 9 params");

        let job_id = params[0].as_str().unwrap();
        assert_ne!(
            job_id, "0000000000000000",
            "Job ID should be filled in, not placeholder"
        );
    }

    /// Test that template_rx.changed() is ignored when the session
    /// is not yet authorized (no username set).
    #[tokio::test]
    async fn test_handle_connection_ignores_template_change_before_authorize() {
        let (_message_tx, message_rx) = mpsc::channel(10);
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let (_mock_rpc_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        let (writer_tx, writer_rx) = oneshot::channel::<Vec<u8>>();

        // Only subscribe, do not authorize
        let subscribe_message =
            SimpleRequest::new_subscribe(1, "agent".to_string(), "1.0".to_string(), None);
        let subscribe_str = serde_json::to_string(&subscribe_message).unwrap();

        let mut mock_reader = tokio_test::io::Builder::new()
            .read(format!("{subscribe_str}\n").as_bytes())
            .wait(std::time::Duration::from_millis(10_000))
            .build();

        let mut writer = Vec::new();
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 8092);
        let tracker_handle = start_tracker_actor();
        let (emissions_tx, _emissions_rx) = mpsc::channel(10);
        let (pplns_shares_tx, _pplns_shares_rx) = mpsc::channel(10);
        let stats_dir = tempfile::tempdir().unwrap();
        let metrics_handle = metrics::start_metrics(stats_dir.path().to_str().unwrap().to_string())
            .await
            .unwrap();

        let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;

        let ctx = StratumContext {
            found_block_submitter: FoundBlockSubmitter::single_attempt(),
            tracker_handle: tracker_handle.clone(),
            bitcoindrpc_client: BitcoindRpcClient::new(
                &bitcoinrpc_config.url,
                &bitcoinrpc_config.username,
                &bitcoinrpc_config.password,
            )
            .unwrap(),
            metrics: metrics_handle,
            start_difficulty: 10000,
            minimum_difficulty: 1,
            maximum_difficulty: Some(2),
            ignore_difficulty: false,
            validate_addresses: true,
            emissions_tx,
            pplns_shares_tx,
            network: bitcoin::network::Network::Regtest,
            chain_store_handle,
            mode: PoolMode::P2poolv2,
            miner_address: Some(make_test_share_address(1, bitcoin::Network::Testnet4)),
            share_chain: crate::config::Chain::Bitcoin,
            bch_share_network: None,
            cash_share: None,
            template_refresh_tx: None,
            merge_mining_logs: None,
            weak_share_tx: None,
        };

        let (template_tx, template_rx) = watch::channel(None);

        let handle = tokio::spawn(async move {
            let buf_reader = tokio::io::BufReader::new(&mut mock_reader);
            let result = handle_connection(
                buf_reader,
                &mut writer,
                addr,
                message_rx,
                shutdown_rx,
                DEFAULT_VERSION_MASK,
                ctx,
                &SystemTimeProvider {},
                template_rx,
            )
            .await;

            assert!(
                result.is_ok(),
                "handle_connection should gracefully handle shutdown"
            );
            let _ = writer_tx.send(writer);
        });

        // Wait for subscribe to be processed
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        // Send a template update while not authorized
        let prepared = create_test_prepared_notify();
        template_tx
            .send(Some(prepared))
            .expect("Failed to send template");

        // Wait for potential processing
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        shutdown_tx
            .send(())
            .expect("Failed to send shutdown signal");

        let _ = handle.await;

        let writer_content = writer_rx.await.expect("Failed to get writer content");
        let response_str = String::from_utf8_lossy(&writer_content);
        let responses: Vec<&str> = response_str.split('\n').filter(|s| !s.is_empty()).collect();

        // Should only have subscribe response and set_difficulty, no mining.notify
        let notify_count = responses
            .iter()
            .filter(|r| {
                serde_json::from_str::<serde_json::Value>(r)
                    .ok()
                    .and_then(|v| v.get("method").and_then(|m| m.as_str()).map(String::from))
                    == Some("mining.notify".to_string())
            })
            .count();

        assert_eq!(
            notify_count, 0,
            "Should not send mining.notify before authorization"
        );
    }

    #[tokio::test]
    async fn test_max_connections_rejects_when_at_capacity() {
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let (_mock_rpc_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;

        let (shares_tx, _shares_rx) = mpsc::channel(10);
        let (pplns_shares_tx, _pplns_shares_rx) = mpsc::channel(10);
        let stats_dir = tempfile::tempdir().unwrap();
        let metrics_handle = metrics::start_metrics(stats_dir.path().to_str().unwrap().to_string())
            .await
            .unwrap();
        let tracker_handle = start_tracker_actor();
        let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as u32;
        let genesis = TestShareBlockBuilder::new().time(now).build();
        chain_store_handle
            .init_or_setup_genesis(genesis)
            .await
            .unwrap();

        // Keep shutdown_tx alive so the connection task does not exit immediately
        let (keep_alive_tx, _keep_alive_rx) = mpsc::channel::<oneshot::Sender<()>>(10);
        let mut connections_handle = ClientConnectionsHandle::default();
        connections_handle
            .expect_add()
            .times(1)
            .returning(move |_addr| {
                let (_message_tx, message_rx) = mpsc::channel(10);
                let (shutdown_tx, shutdown_rx) = oneshot::channel();
                // Park the shutdown_tx so it stays alive, keeping the connection open
                let _ = keep_alive_tx.try_send(shutdown_tx);
                (message_rx, shutdown_rx)
            });

        let mut server = StratumServerBuilder::default()
            .hostname("127.0.0.1".to_string())
            .port(12399)
            .start_difficulty(1)
            .minimum_difficulty(1)
            .maximum_difficulty(Some(2))
            .network(bitcoin::network::Network::Regtest)
            .version_mask(DEFAULT_VERSION_MASK)
            .max_connections(Some(1))
            .shutdown_rx(shutdown_rx)
            .connections_handle(connections_handle)
            .emissions_tx(shares_tx)
            .pplns_shares_tx(pplns_shares_tx)
            .chain_store_handle(chain_store_handle)
            .build()
            .await
            .unwrap();

        assert_eq!(server.max_connections, Some(1));

        let (ready_tx, ready_rx) = oneshot::channel();
        let (_template_tx, template_rx) = watch::channel(None);

        let server_handle = tokio::spawn(async move {
            let _ = server
                .start(
                    Some(ready_tx),
                    tracker_handle.clone(),
                    bitcoinrpc_config,
                    metrics_handle,
                    template_rx,
                )
                .await;
        });

        ready_rx.await.expect("Server should signal readiness");

        // First connection should succeed (consumes the single permit)
        let first_connection = tokio::net::TcpStream::connect("127.0.0.1:12399").await;
        assert!(first_connection.is_ok(), "First connection should succeed");

        // Give the server time to accept and register the connection
        tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;

        // Second connection: the TCP handshake may succeed at the OS level,
        // but the server should drop it immediately. We detect this by trying
        // to read -- a dropped connection returns EOF or an error.
        let second_result = tokio::net::TcpStream::connect("127.0.0.1:12399").await;

        if let Ok(mut second_stream) = second_result {
            let mut buffer = [0u8; 1];
            let read_result = tokio::time::timeout(
                tokio::time::Duration::from_millis(500),
                tokio::io::AsyncReadExt::read(&mut second_stream, &mut buffer),
            )
            .await;

            match read_result {
                Ok(Ok(0)) | Ok(Err(_)) | Err(_) => {
                    // EOF, read error or timeout: the connection was not serviced
                }
                Ok(Ok(_)) => {
                    panic!("Second connection should not receive data when at max capacity");
                }
            }
        }
        // If connect itself failed, that also means rejection -- acceptable

        drop(first_connection);
        shutdown_tx.send(()).expect("Failed to send shutdown");
        let _ = server_handle.await;
    }

    /// A session above the job's share difficulty (difficulty 1 here) comes
    /// down to it, and the miner hears so before it gets the job.
    #[tokio::test]
    async fn job_lines_lower_a_session_above_the_share_difficulty_before_the_job() {
        let tracker_handle = start_tracker_actor();
        let prepared = create_test_prepared_notify();
        let mut session = Session::<DifficultyAdjuster>::new(1000, 1, None, DEFAULT_VERSION_MASK);

        let lines = job_lines(&mut session, &prepared, false, None, &tracker_handle).unwrap();

        let messages: Vec<serde_json::Value> = lines
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["method"], "mining.set_difficulty");
        assert_eq!(messages[0]["params"][0], 1);
        assert_eq!(messages[1]["method"], "mining.notify");
        assert_eq!(session.difficulty_adjuster.get_current_difficulty(), 1);
    }

    #[tokio::test]
    async fn job_lines_send_only_the_job_to_a_session_at_the_share_difficulty() {
        let tracker_handle = start_tracker_actor();
        let prepared = create_test_prepared_notify();
        let mut session = Session::<DifficultyAdjuster>::new(1, 1, None, DEFAULT_VERSION_MASK);

        let lines = job_lines(&mut session, &prepared, false, None, &tracker_handle).unwrap();

        assert_eq!(lines.lines().count(), 1);
        assert!(lines.contains("mining.notify"));
    }

    /// Hydrapool has no share chain, so its sessions are not capped.
    #[tokio::test]
    async fn job_lines_leave_a_hydrapool_session_difficulty_alone() {
        let tracker_handle = start_tracker_actor();
        let prepared = create_test_prepared_notify();
        let mut session = Session::<DifficultyAdjuster>::new(1000, 1, None, DEFAULT_VERSION_MASK);

        let lines = job_lines(&mut session, &prepared, true, None, &tracker_handle).unwrap();

        assert_eq!(lines.lines().count(), 1);
        assert_eq!(session.difficulty_adjuster.get_current_difficulty(), 1000);
    }

    /// A `mining.suggest_difficulty` after a job cannot lift the session
    /// above that job's share difficulty.
    #[tokio::test]
    async fn a_suggested_difficulty_after_a_job_stays_at_the_share_difficulty() {
        let tracker_handle = start_tracker_actor();
        let prepared = create_test_prepared_notify();
        let mut session = Session::<DifficultyAdjuster>::new(1, 1, None, DEFAULT_VERSION_MASK);
        job_lines(&mut session, &prepared, false, None, &tracker_handle).unwrap();

        let constrained = session
            .difficulty_adjuster
            .apply_difficulty_constraints(5000, Some(5000));

        assert_eq!(constrained, 1);
    }

    /// The job an SV1 session gets commits to the donation its login chose,
    /// and to the node's own without a choice.
    #[tokio::test]
    async fn job_lines_carry_the_sessions_own_donation() {
        let tracker_handle = start_tracker_actor();
        let prepared = crate::test_utils::test_bch_prepared_with_cuts(Some(100), None, None);
        let committed_donation = |donation: Option<u16>| {
            let mut session = Session::<DifficultyAdjuster>::new(1, 1, None, DEFAULT_VERSION_MASK);
            session.parsed_address = Some(
                bitcoin::Address::p2pkh(
                    bitcoin::PubkeyHash::from_byte_array([1; 20]),
                    bitcoin::Network::Regtest,
                )
                .into(),
            );
            session.share_owner = Some(p2poolv2_wallet::share_owner::ShareOwner::CashP2pkh(
                [0x22; 20],
            ));
            session.donation = donation;
            let lines = job_lines(&mut session, &prepared, false, None, &tracker_handle).unwrap();
            let notify: serde_json::Value = serde_json::from_str(lines.trim()).unwrap();
            let job_id = u64::from_str_radix(notify["params"][0].as_str().unwrap(), 16).unwrap();
            tracker_handle
                .get_job(crate::stratum::work::tracker::JobId(job_id))
                .unwrap()
                .share_commitment
                .unwrap()
                .donation
        };

        assert_eq!(committed_donation(None), Some(100));
        assert_eq!(committed_donation(Some(0)), None);
        assert_eq!(committed_donation(Some(50)), Some(50));
        assert_eq!(committed_donation(Some(1_000)), Some(1_000));
    }

    /// A miner who asked for `pickaxe-merge` gets each job's leaves after
    /// its notify: the job id, output 0 as their coinbase carries it, the
    /// `CTMD` disclosure, which rebuilds that root, and each leaf's branch.
    #[tokio::test]
    async fn job_lines_disclose_the_job_s_leaves_to_a_miner_who_asked() {
        let tracker_handle = start_tracker_actor();
        let prepared = crate::test_utils::test_bch_prepared_with_tokens(
            crate::test_utils::test_merge_token_set(),
            Some(100),
            None,
            None,
        );
        let mut session = Session::<DifficultyAdjuster>::new(1, 1, None, DEFAULT_VERSION_MASK);
        session.parsed_address = Some(
            bitcoin::Address::p2pkh(
                bitcoin::PubkeyHash::from_byte_array([0x12; 20]),
                bitcoin::Network::Regtest,
            )
            .into(),
        );
        session.share_owner = Some(p2poolv2_wallet::share_owner::ShareOwner::CashP2pkh(
            [0x22; 20],
        ));
        session.merge_disclosure = true;

        let lines = job_lines(&mut session, &prepared, false, None, &tracker_handle).unwrap();

        let messages: Vec<serde_json::Value> = lines
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["method"], "mining.notify");
        let leaves = &messages[1];
        assert_eq!(leaves["id"], serde_json::Value::Null);
        assert_eq!(leaves["method"], "pickaxe.merge_leaves");
        assert_eq!(leaves["params"][0], messages[0]["params"][0]);
        let job_id = u64::from_str_radix(messages[0]["params"][0].as_str().unwrap(), 16).unwrap();
        let tokens = tracker_handle
            .get_job(crate::stratum::work::tracker::JobId(job_id))
            .unwrap()
            .merge_tokens
            .unwrap();
        assert_eq!(leaves["params"][1], hex::encode(tokens.output()));
        let disclosure = crate::shares::auxpow::Disclosure::decode(
            &hex::decode(leaves["params"][2].as_str().unwrap()).unwrap(),
        )
        .unwrap();
        assert_eq!(disclosure.check_root(&tokens.commitment), Ok(()));
        assert_eq!(leaves["params"][3].as_array().unwrap().len(), 2);
    }

    /// A miner who did not ask gets the notify alone.
    #[tokio::test]
    async fn job_lines_send_no_leaves_to_a_miner_who_did_not_ask() {
        let tracker_handle = start_tracker_actor();
        let prepared = crate::test_utils::test_bch_prepared_with_tokens(
            crate::test_utils::test_merge_token_set(),
            Some(100),
            None,
            None,
        );
        let mut session = Session::<DifficultyAdjuster>::new(1, 1, None, DEFAULT_VERSION_MASK);
        session.parsed_address = Some(
            bitcoin::Address::p2pkh(
                bitcoin::PubkeyHash::from_byte_array([0x12; 20]),
                bitcoin::Network::Regtest,
            )
            .into(),
        );
        session.share_owner = Some(p2poolv2_wallet::share_owner::ShareOwner::CashP2pkh(
            [0x22; 20],
        ));

        let lines = job_lines(&mut session, &prepared, false, None, &tracker_handle).unwrap();

        assert_eq!(lines.lines().count(), 1);
    }

    /// The notifier publishes `clean_jobs` only on the first template on a
    /// new previous block. When a second template on that block replaces it
    /// in the watch channel before the connection reads it, the job the
    /// miner gets is still clean. The next job on the same block is not.
    #[tokio::test]
    async fn job_lines_send_a_new_previous_block_clean_after_its_clean_template_is_replaced() {
        let tracker_handle = start_tracker_actor();
        let first = create_test_prepared_notify();
        let base_template = Arc::clone(first.template());
        let prepared_on_new_block = |clean_jobs: bool| {
            let mut template = base_template.as_ref().clone();
            template.previousblockhash = "11".repeat(32);
            let payee = OutputPair {
                address: bitcoin::Address::p2pkh(
                    bitcoin::PubkeyHash::from_byte_array([1; 20]),
                    bitcoin::Network::Regtest,
                )
                .into(),
                amount: bitcoin::Amount::from_sat(template.coinbasevalue),
            };
            Arc::new(
                PreparedNotifyParamsBuilder::new(
                    Arc::new(template),
                    vec![payee],
                    b"test_pool",
                    clean_jobs,
                )
                .bits(bitcoin::CompactTarget::from_consensus(0x1d00ffff))
                .build()
                .unwrap(),
            )
        };
        let is_clean = |lines: String| {
            let notify: serde_json::Value = serde_json::from_str(lines.trim()).unwrap();
            notify["params"][8].as_bool().unwrap()
        };
        let mut session = Session::<DifficultyAdjuster>::new(1, 1, None, DEFAULT_VERSION_MASK);
        let (template_tx, mut template_rx) = watch::channel(Some(first));
        let job = template_rx.borrow_and_update().clone().unwrap();
        job_lines(&mut session, &job, false, None, &tracker_handle).unwrap();

        // Both templates on the new block land before the connection reads.
        template_tx.send(Some(prepared_on_new_block(true))).unwrap();
        template_tx
            .send(Some(prepared_on_new_block(false)))
            .unwrap();
        template_rx.changed().await.unwrap();
        let job = template_rx.borrow_and_update().clone().unwrap();
        let lines = job_lines(&mut session, &job, false, None, &tracker_handle).unwrap();
        assert!(
            is_clean(lines),
            "the miner's first job on a new previous block must be clean"
        );

        template_tx
            .send(Some(prepared_on_new_block(false)))
            .unwrap();
        template_rx.changed().await.unwrap();
        let job = template_rx.borrow_and_update().clone().unwrap();
        let lines = job_lines(&mut session, &job, false, None, &tracker_handle).unwrap();
        assert!(!is_clean(lines));
    }

    /// On a test network the minimum-difficulty switch brings new nBits on
    /// the same previous block. When the switched template, published with
    /// `clean_jobs`, is replaced in the watch channel by the node's own
    /// template with the same nBits before the connection reads it, the job
    /// the miner gets is still clean, so it drops ASERT's harder work. The
    /// next job with those nBits is not clean.
    #[tokio::test]
    async fn job_lines_send_new_bits_on_the_same_previous_block_clean_after_their_clean_template_is_replaced()
     {
        let tracker_handle = start_tracker_actor();
        let base_template = Arc::clone(create_test_prepared_notify().template());
        let prepared_with_bits = |bits: u32, clean_jobs: bool| {
            let mut template = base_template.as_ref().clone();
            template.previousblockhash = "11".repeat(32);
            template.bits = format!("{bits:08x}");
            template.target = hex::encode(
                Target::from_compact(CompactTarget::from_consensus(bits)).to_be_bytes(),
            );
            let payee = OutputPair {
                address: bitcoin::Address::p2pkh(
                    bitcoin::PubkeyHash::from_byte_array([1; 20]),
                    bitcoin::Network::Regtest,
                )
                .into(),
                amount: bitcoin::Amount::from_sat(template.coinbasevalue),
            };
            Arc::new(
                PreparedNotifyParamsBuilder::new(
                    Arc::new(template),
                    vec![payee],
                    b"test_pool",
                    clean_jobs,
                )
                .bits(CompactTarget::from_consensus(0x1d00ffff))
                .build()
                .unwrap(),
            )
        };
        let is_clean = |lines: String| {
            let notify: serde_json::Value = serde_json::from_str(lines.trim()).unwrap();
            notify["params"][8].as_bool().unwrap()
        };
        let mut session = Session::<DifficultyAdjuster>::new(1, 1, None, DEFAULT_VERSION_MASK);
        let asert = prepared_with_bits(0x1a21_8c7e, true);
        job_lines(&mut session, &asert, false, None, &tracker_handle).unwrap();

        // The switched template, clean, was replaced by the node's own.
        let nodes = prepared_with_bits(0x1d00_ffff, false);
        let lines = job_lines(&mut session, &nodes, false, None, &tracker_handle).unwrap();
        assert!(
            is_clean(lines),
            "the miner's first job with new nBits must be clean"
        );

        let lines = job_lines(&mut session, &nodes, false, None, &tracker_handle).unwrap();
        assert!(!is_clean(lines));
    }

    /// On mainnet a block's nBits follow from its previous block alone, so
    /// a session checking both sends the jobs it sent checking the previous
    /// block alone. Through a mainnet tip, a template update, a new previous
    /// block whose clean template was replaced before the connection read
    /// it, and an update there, every job line is the job builder's own line
    /// with `clean_jobs` set by the previous block alone, the check before
    /// nBits joined it, field for field apart from the stamps each build
    /// makes anew: the job id, and the coinbase's nanoseconds and commitment
    /// hash. The session is a Hydrapool one, whose jobs take no miner's own
    /// arguments, so the builder can be called alongside with the same ones.
    #[tokio::test]
    async fn mainnet_job_lines_are_the_ones_the_previous_block_check_sent() {
        let tracker_handle = start_tracker_actor();
        let base_template = Arc::clone(create_test_prepared_notify().template());
        // Mainnet blocks 661,647, 661,648 and 661,649.
        let first_parent = header(MAINNET_PAIRS[0].1);
        let second_parent = header(MAINNET_PAIRS[1].1);
        let third_block = header(MAINNET_PAIRS[1].2);
        let prepared_on = |parent: &Header, bits: CompactTarget, curtime: u32, clean_jobs: bool| {
            let mut template = base_template.as_ref().clone();
            template.previousblockhash = parent.block_hash().to_string();
            template.bits = format!("{:08x}", bits.to_consensus());
            template.target = hex::encode(Target::from_compact(bits).to_be_bytes());
            template.curtime = curtime;
            let payee = OutputPair {
                address: bitcoin::Address::p2pkh(
                    bitcoin::PubkeyHash::from_byte_array([1; 20]),
                    bitcoin::Network::Bitcoin,
                )
                .into(),
                amount: bitcoin::Amount::from_sat(template.coinbasevalue),
            };
            Arc::new(
                PreparedNotifyParamsBuilder::new(
                    Arc::new(template),
                    vec![payee],
                    b"test_pool",
                    clean_jobs,
                )
                .bits(CompactTarget::from_consensus(0x1d00ffff))
                .build()
                .unwrap(),
            )
        };
        // The job id, then the nanoseconds right after coinbase2's push
        // opcode and the commitment hash right before its lock time.
        let unstamped = |lines: &str| {
            assert_eq!(lines.lines().count(), 1);
            let mut notify: serde_json::Value = serde_json::from_str(lines.trim()).unwrap();
            notify["params"][0] = serde_json::Value::Null;
            let coinbase2 = notify["params"][3].as_str().unwrap().to_string();
            let locktime = coinbase2.len() - 8;
            notify["params"][3] = format!(
                "{}{}{}",
                &coinbase2[..2],
                &coinbase2[18..locktime - 64],
                &coinbase2[locktime..]
            )
            .into();
            notify
        };
        let mut previous_block_sent: Option<String> = None;
        let mut previous_block_check = |prepared: &PreparedNotifyParams| {
            let (mut notify_json, _) =
                build_notify_with_job_id(prepared, None, None, None, None, &tracker_handle)
                    .unwrap();
            let prevhash = &prepared.template().previousblockhash;
            if previous_block_sent.as_ref() != Some(prevhash) {
                set_clean_jobs(&mut notify_json);
                previous_block_sent = Some(prevhash.clone());
            }
            notify_json
        };
        let mut session = Session::<DifficultyAdjuster>::new(1, 1, None, DEFAULT_VERSION_MASK);
        let time = second_parent.time;

        let tip = prepared_on(&first_parent, second_parent.bits, time, true);
        let lines = job_lines(&mut session, &tip, true, None, &tracker_handle).unwrap();
        assert_eq!(unstamped(&lines), unstamped(&previous_block_check(&tip)));

        let update = prepared_on(&first_parent, second_parent.bits, time + 5, false);
        let lines = job_lines(&mut session, &update, true, None, &tracker_handle).unwrap();
        assert_eq!(unstamped(&lines), unstamped(&previous_block_check(&update)));

        // The clean template on the new previous block was replaced.
        let replaced = prepared_on(&second_parent, third_block.bits, time + 600, false);
        let lines = job_lines(&mut session, &replaced, true, None, &tracker_handle).unwrap();
        let sent = previous_block_check(&replaced);
        assert!(sent.ends_with(",true]}"));
        assert_eq!(unstamped(&lines), unstamped(&sent));

        let update = prepared_on(&second_parent, third_block.bits, time + 605, false);
        let lines = job_lines(&mut session, &update, true, None, &tracker_handle).unwrap();
        let sent = previous_block_check(&update);
        assert!(sent.ends_with(",false]}"));
        assert_eq!(unstamped(&lines), unstamped(&sent));
    }

    /// On regtest, which never retargets, every block carries its parent's
    /// nBits: a session checking both sends the jobs it sent checking the
    /// previous block alone, as on mainnet
    /// (`mainnet_job_lines_are_the_ones_the_previous_block_check_sent`).
    #[tokio::test]
    async fn regtest_job_lines_are_the_ones_the_previous_block_check_sent() {
        let tracker_handle = start_tracker_actor();
        let base_template = Arc::clone(create_test_prepared_notify().template());
        let regtest_bits = CompactTarget::from_consensus(0x207f_ffff);
        let prepared_on = |prevhash: &str, curtime: u32, clean_jobs: bool| {
            let mut template = base_template.as_ref().clone();
            template.previousblockhash = prevhash.to_string();
            template.bits = format!("{:08x}", regtest_bits.to_consensus());
            template.target = hex::encode(Target::from_compact(regtest_bits).to_be_bytes());
            template.curtime = curtime;
            let payee = OutputPair {
                address: bitcoin::Address::p2pkh(
                    bitcoin::PubkeyHash::from_byte_array([1; 20]),
                    bitcoin::Network::Regtest,
                )
                .into(),
                amount: bitcoin::Amount::from_sat(template.coinbasevalue),
            };
            Arc::new(
                PreparedNotifyParamsBuilder::new(
                    Arc::new(template),
                    vec![payee],
                    b"test_pool",
                    clean_jobs,
                )
                .bits(CompactTarget::from_consensus(0x1d00ffff))
                .build()
                .unwrap(),
            )
        };
        // The job id, then the nanoseconds right after coinbase2's push
        // opcode and the commitment hash right before its lock time.
        let unstamped = |lines: &str| {
            assert_eq!(lines.lines().count(), 1);
            let mut notify: serde_json::Value = serde_json::from_str(lines.trim()).unwrap();
            notify["params"][0] = serde_json::Value::Null;
            let coinbase2 = notify["params"][3].as_str().unwrap().to_string();
            let locktime = coinbase2.len() - 8;
            notify["params"][3] = format!(
                "{}{}{}",
                &coinbase2[..2],
                &coinbase2[18..locktime - 64],
                &coinbase2[locktime..]
            )
            .into();
            notify
        };
        let mut previous_block_sent: Option<String> = None;
        let mut previous_block_check = |prepared: &PreparedNotifyParams| {
            let (mut notify_json, _) =
                build_notify_with_job_id(prepared, None, None, None, None, &tracker_handle)
                    .unwrap();
            let prevhash = &prepared.template().previousblockhash;
            if previous_block_sent.as_ref() != Some(prevhash) {
                set_clean_jobs(&mut notify_json);
                previous_block_sent = Some(prevhash.clone());
            }
            notify_json
        };
        let mut session = Session::<DifficultyAdjuster>::new(1, 1, None, DEFAULT_VERSION_MASK);
        let first_parent = "11".repeat(32);
        let second_parent = "22".repeat(32);

        let tip = prepared_on(&first_parent, 1_791_754_322, true);
        let lines = job_lines(&mut session, &tip, true, None, &tracker_handle).unwrap();
        assert_eq!(unstamped(&lines), unstamped(&previous_block_check(&tip)));

        let update = prepared_on(&first_parent, 1_791_754_327, false);
        let lines = job_lines(&mut session, &update, true, None, &tracker_handle).unwrap();
        assert_eq!(unstamped(&lines), unstamped(&previous_block_check(&update)));

        // The clean template on the new previous block was replaced.
        let replaced = prepared_on(&second_parent, 1_791_754_922, false);
        let lines = job_lines(&mut session, &replaced, true, None, &tracker_handle).unwrap();
        let sent = previous_block_check(&replaced);
        assert!(sent.ends_with(",true]}"));
        assert_eq!(unstamped(&lines), unstamped(&sent));

        let update = prepared_on(&second_parent, 1_791_754_927, false);
        let lines = job_lines(&mut session, &update, true, None, &tracker_handle).unwrap();
        let sent = previous_block_check(&update);
        assert!(sent.ends_with(",false]}"));
        assert_eq!(unstamped(&lines), unstamped(&sent));
    }

    #[tokio::test]
    async fn test_tls_connection_closed_by_server_sends_close_notify() {
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let (_mock_rpc_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;

        let (shares_tx, _shares_rx) = mpsc::channel(10);
        let (pplns_shares_tx, _pplns_shares_rx) = mpsc::channel(10);
        let stats_dir = tempfile::tempdir().unwrap();
        let metrics_handle = metrics::start_metrics(stats_dir.path().to_str().unwrap().to_string())
            .await
            .unwrap();
        let tracker_handle = start_tracker_actor();
        let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as u32;
        let genesis = TestShareBlockBuilder::new().time(now).build();
        chain_store_handle
            .init_or_setup_genesis(genesis)
            .await
            .unwrap();

        //* Park the per-connection shutdown sender so only the server's own
        //* decision to close ends the connection.
        let (keep_alive_tx, _keep_alive_rx) = mpsc::channel::<oneshot::Sender<()>>(10);
        let mut connections_handle = ClientConnectionsHandle::default();
        connections_handle
            .expect_add()
            .times(1)
            .returning(move |_client_address| {
                let (_message_tx, message_rx) = mpsc::channel(10);
                let (connection_shutdown_tx, connection_shutdown_rx) = oneshot::channel();
                let _ = keep_alive_tx.try_send(connection_shutdown_tx);
                (message_rx, connection_shutdown_rx)
            });

        let certificate_directory = tempfile::tempdir().unwrap();
        let certified = generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let cert_path = certificate_directory.path().join("cert.pem");
        let key_path = certificate_directory.path().join("key.pem");
        std::fs::write(&cert_path, certified.cert.pem()).unwrap();
        std::fs::write(&key_path, certified.signing_key.serialize_pem()).unwrap();
        let tls_config = StratumTlsConfig::load(12402, cert_path, key_path).unwrap();

        let mut server = StratumServerBuilder::default()
            .hostname("127.0.0.1".to_string())
            .port(12401)
            .start_difficulty(1)
            .minimum_difficulty(1)
            .maximum_difficulty(Some(2))
            .network(bitcoin::network::Network::Regtest)
            .version_mask(DEFAULT_VERSION_MASK)
            .shutdown_rx(shutdown_rx)
            .connections_handle(connections_handle)
            .emissions_tx(shares_tx)
            .pplns_shares_tx(pplns_shares_tx)
            .chain_store_handle(chain_store_handle)
            .tls(Some(tls_config))
            .build()
            .await
            .unwrap();

        let (ready_tx, ready_rx) = oneshot::channel();
        let (_template_tx, template_rx) = watch::channel(None);
        let server_handle = tokio::spawn(async move {
            let _ = server
                .start(
                    Some(ready_tx),
                    tracker_handle.clone(),
                    bitcoinrpc_config,
                    metrics_handle,
                    template_rx,
                )
                .await;
        });
        ready_rx.await.expect("Server should signal readiness");

        let mut root_store = RootCertStore::empty();
        root_store.add(certified.cert.der().clone()).unwrap();
        let provider = Arc::new(aws_lc_rs::default_provider());
        let client_config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(root_store)
            .with_no_client_auth();
        let connector = TlsConnector::from(Arc::new(client_config));
        let tcp_stream = TcpStream::connect("127.0.0.1:12402").await.unwrap();
        let mut client_stream = connector
            .connect(ServerName::try_from("localhost").unwrap(), tcp_stream)
            .await
            .unwrap();

        //* A line that is not JSON makes the server answer with a parse error
        //* and close the connection.
        client_stream.write_all(b"not json\n").await.unwrap();

        //* A clean close reads to the end. Without close_notify the client's
        //* read fails with UnexpectedEof.
        let mut received = Vec::new();
        let read_result = timeout(
            Duration::from_secs(5),
            client_stream.read_to_end(&mut received),
        )
        .await
        .expect("server should close the connection");
        assert!(
            read_result.is_ok(),
            "server should end the TLS session with close_notify: {read_result:?}"
        );
        assert!(String::from_utf8_lossy(&received).contains("Parse error"));

        shutdown_tx.send(()).expect("Failed to send shutdown");
        let _ = server_handle.await;
    }
}
