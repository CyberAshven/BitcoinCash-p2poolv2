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
#[cfg(all(feature = "stratum-v1", not(test)))]
use crate::stratum::client_connections::ClientConnectionsHandle;
#[cfg(all(feature = "stratum-v1", test))]
#[mockall_double::double]
use crate::stratum::client_connections::ClientConnectionsHandle;
use crate::stratum::emission::EmissionSender;
use crate::stratum::merge_disclosure::MergeMiningLogs;
use crate::stratum::sv2::{self, LongerJobsBudget, PoolTransactionCache, Sv2Mining};
#[cfg(feature = "stratum-v1")]
use crate::stratum::tls::StratumTlsConfig;
use crate::stratum::work::prepared_notify::PreparedNotifyParams;
use crate::stratum::work::tracker::JobTracker;
use crate::utils::open_files::open_file_limit;
use bitcoindrpc::{BitcoinRpcConfig, BitcoindRpcClient};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::{Semaphore, mpsc, oneshot, watch};
use tracing::{debug, error, info};

// A struct to represent a Stratum server configuration
// This struct contains the port and address of the Stratum server
pub struct StratumServer {
    pub hostname: String,
    #[cfg(feature = "stratum-v1")]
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
    #[cfg(feature = "stratum-v1")]
    pub tls: Option<StratumTlsConfig>,
    shutdown_rx: oneshot::Receiver<()>,
    #[cfg(feature = "stratum-v1")]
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
    #[cfg(feature = "stratum-v1")]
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
    #[cfg(feature = "stratum-v1")]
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
    #[cfg(feature = "stratum-v1")]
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

    #[cfg(feature = "stratum-v1")]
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

    #[cfg(feature = "stratum-v1")]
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
    #[cfg(feature = "stratum-v1")]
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
        #[cfg(feature = "stratum-v1")]
        if self.port.is_none() && self.sv2.is_none() {
            return Err("port or sv2 is required".into());
        }
        #[cfg(not(feature = "stratum-v1"))]
        if self.sv2.is_none() {
            return Err("sv2 is required".into());
        }
        Ok(StratumServer {
            hostname: self.hostname.ok_or("hostname is required")?,
            #[cfg(feature = "stratum-v1")]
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
            #[cfg(feature = "stratum-v1")]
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
            #[cfg(feature = "stratum-v1")]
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

#[cfg(feature = "stratum-v1")]
mod sv1;

impl StratumServer {
    /// Start the Stratum server, accepting connections and spawning handlers.
    /// Returns after a stop, once the miners' connections have ended.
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

        #[cfg(feature = "stratum-v1")]
        let stratum_v1 = self.bind_stratum_v1().await?;

        // Every Stratum connection counts against one limit: the SV2 port's,
        // and in a stratum-v1 test build the SV1 ports' too, so opening more
        // ports never raises the sockets and jobs a node may carry.
        let max_connections = self.max_connections.unwrap_or_else(default_max_connections);
        info!("Stratum server max connections: {}", max_connections);
        let connection_semaphore = Arc::new(Semaphore::new(max_connections as usize));
        let longer_jobs_budget = Arc::new(Mutex::new(LongerJobsBudget::default()));

        // The SV2 listener stops when this sender sends or is dropped, which
        // happens when the accept loop below ends for any reason.
        let (sv2_stop_sender, sv2_stop_receiver) = watch::channel(());
        let mut sv2_server = None;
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
                    Arc::clone(&longer_jobs_budget),
                ),
                version_mask: self.version_mask,
                template_rx: template_rx.clone(),
            };
            sv2_server = Some(tokio::spawn(sv2::serve(
                sv2_listener,
                Arc::clone(&connection_semaphore),
                sv2.pool_transactions,
                sv2.merge_mining,
                Some(mining),
                sv2.authority,
                sv2.anchor_weights,
                sv2.takes_coinbase_only,
                sv2_stop_receiver,
            )));
        }

        if let Some(ready_tx) = ready_tx {
            info!(
                "Stratum server is ready to accept connections on {}",
                self.hostname
            );
            ready_tx.send(()).ok();
        }
        #[cfg(feature = "stratum-v1")]
        self.serve_stratum_v1(
            stratum_v1,
            &connection_semaphore,
            max_connections,
            &tracker_handle,
            &bitcoindrpc_client,
            &found_block_submitter,
            &metrics,
            &template_rx,
            &longer_jobs_budget,
        )
        .await;
        #[cfg(not(feature = "stratum-v1"))]
        {
            let _ = (&mut self.shutdown_rx).await;
            info!("Shutdown signal received");
        }
        let _ = sv2_stop_sender.send(());
        if let Some(sv2_server) = sv2_server
            && let Err(failure) = sv2_server.await
        {
            error!("The Stratum V2 server failed: {failure}");
        }
        Ok(())
    }

    /// Context shared by every SV1 connection and the SV2 listener.
    fn context(
        &self,
        tracker_handle: &Arc<JobTracker>,
        bitcoindrpc_client: &BitcoindRpcClient,
        found_block_submitter: &FoundBlockSubmitter,
        metrics: &metrics::MetricsHandle,
        longer_jobs_budget: Arc<Mutex<LongerJobsBudget>>,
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
            longer_jobs_budget,
        }
    }
}

/// Returns a default max connections value based on the OS soft file descriptor limit.
///
/// Computes 90% of the soft NOFILE limit. Falls back to 1024 if the limit
/// cannot be queried, including platforms without POSIX resource limits.
fn default_max_connections() -> u32 {
    match open_file_limit() {
        Some(soft_limit) => {
            let limit = (soft_limit as f64 * 0.9) as u32;
            info!(
                "Default max_connections: {} (90% of OS fd limit {})",
                limit, soft_limit
            );
            limit
        }
        None => {
            let fallback = 1024;
            info!(
                "Could not query OS fd limit, default max_connections: {}",
                fallback
            );
            fallback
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
    /// Shared pool-wide hashrate budget for SV2 channels using longer jobs.
    pub longer_jobs_budget: Arc<Mutex<LongerJobsBudget>>,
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

    /// The latest `ntime` a share on `template` may carry at `now` (seconds
    /// since the epoch): the active `future_time_limit` of the block.
    ///
    /// On Bitcoin Cash that is CHIP-2025-03's `MaxTime`
    /// ([`crate::shares::bch_asert::max_block_time`]): two hours ahead before
    /// one-minute blocks, twelve minutes after, with the transition floor.
    /// Whether the block is a one-minute block comes from its parent's known
    /// header, or else from the network's timed switch at the parent's
    /// median time past, which the template's `mintime` (one past it) gives.
    /// On Bitcoin it is two hours.
    pub(crate) fn max_block_time(
        &self,
        template: &crate::stratum::work::block_template::BlockTemplate,
        now: u64,
    ) -> u64 {
        use crate::shares::bch_asert::{
            BCH_BLOCK_SPACING, BCH_MAX_FUTURE_BLOCK_TIME, TickSchedule, max_block_time,
        };
        let now = i64::try_from(now).unwrap_or(i64::MAX);
        let Some(network) = self
            .bch_share_network
            .map(crate::config::BitcoinCashNetwork::from_share_network)
        else {
            return now.saturating_add(BCH_MAX_FUTURE_BLOCK_TIME) as u64;
        };
        let parent_median_time_past = i64::from(template.mintime) - 1;
        let next_interval = template
            .previousblockhash
            .parse::<bitcoin::BlockHash>()
            .ok()
            .and_then(|prev| self.bch_prev_tick_info(&prev))
            .map(|parent| parent.next_interval)
            .unwrap_or_else(|| {
                TickSchedule::for_network(network).interval_reached(parent_median_time_past)
            });
        max_block_time(
            next_interval < BCH_BLOCK_SPACING,
            parent_median_time_past,
            now,
        )
        .max(0) as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounting::stats::metrics::spawn_test_metrics_handle;
    use crate::stratum::work::tracker::start_tracker_actor;
    use crate::test_utils::{setup_test_chain_store_handle, test_sv2_authority};
    use std::io::Read;
    use std::time::Duration;

    /// The node stops after this, and takes no more shares then.
    #[tokio::test]
    async fn the_server_ends_after_its_last_connection() {
        let (chain_store_handle, _store_dir) = setup_test_chain_store_handle(true).await;
        //* Right before the server takes it: another test may get a port that stays free.
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = free.local_addr().unwrap();
        drop(free);
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let builder = StratumServerBuilder::default()
            .hostname("127.0.0.1".to_string())
            .start_difficulty(1)
            .minimum_difficulty(1)
            .maximum_difficulty(None)
            .network(bitcoin::Network::Regtest)
            .version_mask(0)
            .wait_for_chain_sync(false)
            .shutdown_rx(shutdown_rx)
            .emissions_tx(mpsc::channel(1).0)
            .pplns_shares_tx(mpsc::channel(1).0)
            .chain_store_handle(chain_store_handle)
            .sv2(Some(Sv2Listener {
                port: address.port(),
                pool_transactions: PoolTransactionCache::new(),
                merge_mining: None,
                authority: Some(test_sv2_authority()),
                anchor_weights: None,
                takes_coinbase_only: true,
            }));
        #[cfg(feature = "stratum-v1")]
        let builder = builder.connections_handle(ClientConnectionsHandle::default());
        let mut server = builder.build().await.unwrap();
        let bitcoin_node = BitcoinRpcConfig {
            url: "http://127.0.0.1:1".to_string(),
            username: String::new(),
            password: String::new(),
        };
        let (ready_tx, ready_rx) = oneshot::channel();
        let (_template_tx, template_rx) = watch::channel(None);
        let serving = server.start(
            Some(ready_tx),
            start_tracker_actor(),
            bitcoin_node,
            spawn_test_metrics_handle(),
            template_rx,
        );
        tokio::pin!(serving);
        let connects = async {
            ready_rx.await.unwrap();
            let miner = std::net::TcpStream::connect(address).unwrap();
            miner.set_nonblocking(true).unwrap();
            //* The server takes the connection meanwhile.
            tokio::time::sleep(Duration::from_millis(50)).await;
            miner
        };
        let mut miner = tokio::select! {
            miner = connects => miner,
            ended = &mut serving => panic!("nobody has stopped the server: {ended:?}"),
        };

        shutdown_tx.send(()).unwrap();
        assert!(serving.await.is_ok());

        let end = miner.read(&mut [0; 1]);
        assert_eq!(end.expect("the connection is still open"), 0);
    }
}
