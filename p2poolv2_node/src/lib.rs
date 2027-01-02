// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! P2Poolv2 node library.
//!
//! Provides [`build_node`] which constructs the full node pipeline (store,
//! stratum, P2P, API, Electrum) and returns [`NodeHandles`] for injecting extra
//! producers (e.g. a sim emitter) plus a [`NodeRunner`] that drives the
//! event loop.

pub mod background_tasks;
mod out_of_band;
pub mod preflight;
pub mod signal;

use bitcoindrpc::BitcoindRpcClient;
use p2poolv2_api::{
    ApiServer, MinerTerms, NodeStage, NodeWatch, RunningNode, ShareChainProgress, StartStage,
};
use p2poolv2_electrum::start_electrum_server;
use p2poolv2_lib::accounting::payout::simple_pplns::share_worker::PplnsShareWorker;
use p2poolv2_lib::accounting::payout::{
    AnchorWeights, ShareChainWeights, build_payout_for_mode, payout_pplns_window,
};
use p2poolv2_lib::accounting::stats::metrics;
use p2poolv2_lib::address::bch_share::{BchShareAddress, BchShareNetwork};
use p2poolv2_lib::config::{
    BitcoinCashNetwork, Chain, Config, Parsed, PoolMode, RETIRED_SV2_BACKWARD_COMPATIBLE_KEY,
    StratumConfig, TemplateProvider, TemplateSource,
};
use p2poolv2_lib::monitoring_events::create_monitoring_event_channel;
use p2poolv2_lib::node::actor::NodeHandle;
use p2poolv2_lib::node::bch_header_feeder::relay_templates_learning_prevs;
use p2poolv2_lib::node::bitcoin_node_watch;
use p2poolv2_lib::node::operator_name::operator_signature;
use p2poolv2_lib::node::trusted_share::{
    set_current_deep_split, set_current_warning, status_from_store, verify_store_trusted_shares,
};
use p2poolv2_lib::node::weak_share_worker::{WeakShareEventSender, WeakShareNetwork};
use p2poolv2_lib::pool_difficulty::PoolDifficulty;
use p2poolv2_lib::shares::chain::chain_store_handle::ChainStoreHandle;
use p2poolv2_lib::shares::merge_mining::MergeMiningCommitment;
use p2poolv2_lib::shares::transaction_pool::ShareTransactionPool;
use p2poolv2_lib::shares::weak_pool::WeakPool;
use p2poolv2_lib::store::Store;
use p2poolv2_lib::store::writer::{StoreHandle, StoreWriter, write_channel};
use p2poolv2_lib::stratum::emission::Emission;
use p2poolv2_lib::stratum::node_p2p_listener::{
    NodeP2pListener, NodeP2pListenerTrait, network_magic,
};
use p2poolv2_lib::stratum::server::{StratumServerBuilder, Sv2Listener};
use p2poolv2_lib::stratum::sv2::start_template_provider;
use p2poolv2_lib::stratum::work::coinbase_tag::{ShareChainId, coinbase_tag_for_node};
use p2poolv2_lib::stratum::work::gbt::start_gbt;
use p2poolv2_lib::stratum::work::notify::start_notify;
use p2poolv2_lib::stratum::work::prepared_notify::PreparedNotifyParams;
use p2poolv2_lib::stratum::work::template_trigger::merge_template_triggers;
use p2poolv2_lib::stratum::work::tracker::start_tracker_actor;
use p2poolv2_lib::stratum::zmq_listener::{ZmqListener, ZmqListenerTrait};
use signal::{ShutdownReason, setup_signal_handler, unless_stopped};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, trace, warn};

/// Interval in seconds to poll for new block templates since the last zmq event signal
const GBT_POLL_INTERVAL: u64 = 10;

/// Maximum number of pending shares from all clients connected to stratum server
const STRATUM_SHARES_BUFFER_SIZE: usize = 1000;

/// Maximum number of pending hydrapool PPLNS shares waiting to be stored
const PPLNS_SHARES_BUFFER_SIZE: usize = 1000;

/// 100% donation in bips, skip address validation
const FULL_DONATION_BIPS: u16 = 10_000;

/// Notify channel capacity for pending notifications from new clients.
const NOTIFY_CHANNEL_CAPACITY: usize = 1000;

/// Where the node's block templates come from.
enum TemplateFeed {
    /// `getblocktemplate`, polled and triggered by ZMQ block notifications
    /// and by blocks this node finds. With `template_source = "rpc_light"`,
    /// `getblocktemplatelight` first.
    Rpc {
        template_trigger_rx: mpsc::Receiver<()>,
    },
    /// A Stratum V2 Template Provider (`template_source = "sv2"`).
    Provider(TemplateProvider),
}

/// How long shutdown waits for the Electrum server to close its listener
/// and connections before moving on.
const ELECTRUM_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);

/// Handles exposed by [`build_node`] for wiring external producers (e.g. sim emitter).
pub struct NodeHandles {
    /// Sender for injecting share emissions into the node pipeline.
    pub emissions_tx: mpsc::Sender<Emission>,
    /// Watch receiver for template updates (subscribe to get new PreparedNotifyParams).
    pub template_rx: watch::Receiver<Option<Arc<PreparedNotifyParams>>>,
    /// Send a shutdown reason to trigger graceful node shutdown.
    pub shutdown_tx: watch::Sender<ShutdownReason>,
    /// Bitcoin Cash P2Pool: where weak shares found here go to be checked,
    /// pooled and relayed (`node::weak_share_worker`). `None` otherwise.
    pub weak_share_tx: Option<WeakShareEventSender>,
}

/// Opaque runner returned by [`build_node`]. Call [`NodeRunner::run`] to start
/// the event loop and block until shutdown.
///
/// `electrum_task` is `None` when the Electrum server is disabled. Shutdown
/// cancels `electrum_shutdown` and waits up to `ELECTRUM_SHUTDOWN_TIMEOUT`
/// for the task.
pub struct NodeRunner {
    exit_sender: watch::Sender<ShutdownReason>,
    sig_handle: JoinHandle<()>,
    stopping_rx: tokio::sync::oneshot::Receiver<()>,
    node_handle: NodeHandle,
    stratum_shutdown_tx: tokio::sync::oneshot::Sender<()>,
    stratum_task: JoinHandle<()>,
    api_shutdown_tx: tokio::sync::oneshot::Sender<()>,
    electrum_shutdown: CancellationToken,
    electrum_task: Option<JoinHandle<()>>,
    metrics_handle: metrics::MetricsHandle,
    stats_dir: String,
}

impl NodeRunner {
    /// Run the node event loop until shutdown. Returns an appropriate exit code.
    pub async fn run(self) -> ExitCode {
        let mut exit_receiver = self.exit_sender.subscribe();

        let exit_sender = self.exit_sender;
        let node_handle = self.node_handle;
        let stratum_shutdown_tx = self.stratum_shutdown_tx;
        let stratum_task = self.stratum_task;
        let api_shutdown_tx = self.api_shutdown_tx;
        let electrum_shutdown = self.electrum_shutdown;
        let electrum_task = self.electrum_task;
        let metrics_handle = self.metrics_handle;
        let stats_dir = self.stats_dir;

        let stop_all = async move |reason: ShutdownReason| -> ShutdownReason {
            info!("Node shutting down...");

            //* The miners go first. The node would lose every share they found
            //* after it has stopped.
            let _ = stratum_shutdown_tx.send(());
            if let Err(join_error) = stratum_task.await {
                error!("Stratum server task failed: {join_error}");
            }

            let metrics = metrics_handle.get_metrics().await;
            if let Err(e) = p2poolv2_lib::accounting::stats::pool_local_stats::save_pool_local_stats(
                &metrics, &stats_dir,
            ) {
                error!("Failed to save metrics on shutdown: {e}");
            } else {
                info!("Metrics saved on shutdown");
            }

            if let Err(e) = node_handle.shutdown().await {
                error!("Failed to shutdown node: {e}");
            }

            let _ = api_shutdown_tx.send(());
            electrum_shutdown.cancel();
            if let Some(electrum_task) = electrum_task {
                stop_electrum_server(electrum_task).await;
            }
            let _ = exit_sender.send(reason);
            reason
        };

        // Check if shutdown was already requested before we started waiting
        let early_reason = *exit_receiver.borrow();
        if early_reason != ShutdownReason::None {
            stop_all(early_reason).await;
            trace!("Waiting signal handlers");
            self.sig_handle.await.unwrap();
            return early_reason.exit_code();
        }

        let shutdown_reason = tokio::select! {
            _ = self.stopping_rx => {
                stop_all(ShutdownReason::Error).await
            },
            _ = exit_receiver.changed() => {
                let reason = *exit_receiver.borrow();
                stop_all(reason).await
            },
        };

        trace!("Waiting signal handlers");
        self.sig_handle.await.unwrap();

        shutdown_reason.exit_code()
    }
}

/// Wait for the cancelled Electrum server task to finish, logging a join
/// failure or a timeout. A stuck task is left behind rather than blocking
/// node shutdown.
async fn stop_electrum_server(electrum_task: JoinHandle<()>) {
    match tokio::time::timeout(ELECTRUM_SHUTDOWN_TIMEOUT, electrum_task).await {
        Ok(Ok(())) => {}
        Ok(Err(join_error)) => error!("Electrum server task failed: {join_error}"),
        Err(_) => warn!(
            "Electrum server did not stop within {ELECTRUM_SHUTDOWN_TIMEOUT:?}, continuing shutdown"
        ),
    }
}

/// Build the full node pipeline and return handles + a runner.
///
/// The API server listens first and answers with the node's status while
/// the store opens and the Bitcoin node syncs ([`ApiServer`]).
///
/// The Electrum server starts after the API server when
/// `config.electrum.enabled`; it runs under its own supervisor, so its
/// failures never shut the node down.
///
/// The caller can wire extra producers (e.g. a sim emitter) into
/// `NodeHandles::emissions_tx` and `NodeHandles::template_rx` before
/// calling `NodeRunner::run()`.
///
/// A node that is asked to stop before it has started ends at the next wait of
/// its start, with the exit code for that stop. Such a wait can be long: hours
/// until the Bitcoin node has synced, half a minute for a question which that
/// node leaves open, minutes for the headers a new store learns from it. Work
/// without a wait, such as opening the store, is done first.
pub async fn build_node(config: Config) -> Result<(NodeHandles, NodeRunner), ExitCode> {
    let exit_sender = watch::Sender::new(ShutdownReason::None);
    let exit_receiver = exit_sender.subscribe();
    let sig_handle = setup_signal_handler(exit_sender.clone());
    unless_stopped(exit_receiver, start_node(config, exit_sender, sig_handle)).await
}

/// The start of [`build_node`]. A stop drops it wherever it waits, so no step
/// may need a later one to leave the store whole. The store writer still
/// writes what it was sent.
async fn start_node(
    config: Config,
    exit_sender: watch::Sender<ShutdownReason>,
    sig_handle: JoinHandle<()>,
) -> Result<(NodeHandles, NodeRunner), ExitCode> {
    // A bad [stratum] setting, such as a pool signature outside the coinbase
    // name rules, stops the start here with its reason, before the store
    // opens or the node is asked anything.
    let mut stratum_config = match config.stratum.clone().parse() {
        Ok(stratum_config) => stratum_config,
        Err(error) => {
            error!("Refusing to start: [stratum] {error}");
            return Err(ExitCode::FAILURE);
        }
    };
    if let Err(error) = config.api.validate_server_auth() {
        error!("Refusing to start: {error}");
        return Err(ExitCode::FAILURE);
    }
    let trusted_shares = match config.trusted_shares() {
        Ok(trusted_shares) => trusted_shares,
        Err(error) => {
            error!("Refusing to start: [network] trusted_share: {error}");
            return Err(ExitCode::FAILURE);
        }
    };
    if config.ignored_sv2_backward_compatible {
        warn!(
            "[stratum] {RETIRED_SV2_BACKWARD_COMPATIBLE_KEY} is ignored: it is no longer a setting. A Bitcoin Cash node always requires the large templates extension (0x4C54) of its Job Declaration and work-selection Mining clients and of its Template Provider, and logs a warning naming each one it refuses. Remove {RETIRED_SV2_BACKWARD_COMPATIBLE_KEY} from the config."
        );
    }

    let bitcoin_cash_network = match config.stratum.chain {
        Chain::BitcoinCash => config.stratum.bitcoin_cash_network,
        Chain::Bitcoin => None,
    };

    let bitcoin_node = match bitcoin_node_watch::start(&config.bitcoinrpc) {
        Ok(bitcoin_node) => bitcoin_node,
        Err(error) => {
            error!("Failed to create the RPC client for the Bitcoin node: {error}");
            return Err(ExitCode::FAILURE);
        }
    };
    let opening_store = NodeStage::now(StartStage::OpeningStore);
    let started_at = opening_store.since;
    let (stage_tx, stage_rx) = watch::channel(opening_store);
    let (template_tx, template_rx) = watch::channel(None);
    let (mining_port_open_tx, mining_port_open_rx) = watch::channel(false);
    let api_server = match ApiServer::open(
        config.api.clone(),
        config.stratum.network,
        bitcoin_cash_network.map(bch_share_network),
        NodeWatch {
            started_at,
            stage: stage_rx,
            bitcoin_node: bitcoin_node.clone(),
            work: template_rx.clone(),
            mining_port_open: mining_port_open_rx,
            share_chain_progress: ShareChainProgress::default(),
        },
    )
    .await
    {
        Ok(api_server) => api_server,
        Err(error) => {
            error!("Error starting API server: {error}");
            return Err(ExitCode::FAILURE);
        }
    };
    info!("The dashboard is at {}/dashboard", config.api.local_url());

    let genesis = p2poolv2_lib::shares::bch_genesis::genesis_for_stratum(&config.stratum)
        .expect("share genesis data is fixed");
    // The script history index is an address index, kept only while this
    // node serves Electrum, the one service that reads it.
    let store = Store::new(config.store.path.clone(), false).and_then(|store| {
        store
            .with_chain(config.stratum.chain)
            .with_trusted_shares(trusted_shares)
            .with_publish_deep_split_global(true)
            .with_whole_weak_shares_kept(config.store.keep_whole_weak_shares)
            .with_script_history(config.electrum.enabled)
    });
    let store = match store {
        Ok(store) => Arc::new(store),
        Err(error) => {
            error!(
                "Refusing to start: cannot open the store at {}: {error}",
                config.store.path
            );
            return Err(ExitCode::FAILURE);
        }
    };
    match std::fs::canonicalize(&config.store.path) {
        Ok(store_directory) => info!("Using store directory {}", store_directory.display()),
        Err(error) => warn!(
            "Using store directory {}, could not resolve its full path: {error}",
            config.store.path
        ),
    }

    let (write_tx, write_rx) = write_channel();
    let store_writer = StoreWriter::new(store.clone(), write_rx);
    let exit_sender_store = exit_sender.clone();
    let exit_receiver_store = exit_sender.subscribe();
    tokio::task::spawn_blocking(move || {
        store_writer.run();
        if *exit_receiver_store.borrow() == ShutdownReason::None {
            tracing::error!("Store writer stopped unexpectedly");
            let _ = exit_sender_store.send(ShutdownReason::Error);
        }
    });

    let store_handle = StoreHandle::new(store.clone(), write_tx);
    let chain_store_handle = ChainStoreHandle::new(store_handle, config.stratum.network)
        .with_bitcoin_cash_network(bitcoin_cash_network);

    if let Err(e) = chain_store_handle
        .init_for_mode(genesis.clone(), config.stratum.mode)
        .await
    {
        error!("Failed to initialise chain at {}: {e}", config.store.path);
        return Err(ExitCode::FAILURE);
    }

    if let Err(reason) = verify_store_trusted_shares(&store) {
        error!("Refusing to start: {reason}");
        return Err(ExitCode::FAILURE);
    }
    for trusted in store.trusted_shares() {
        info!(
            "Enforcing trusted share at height {}: {} ({:?})",
            trusted.height, trusted.hash, trusted.source
        );
    }
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    let trusted_status = status_from_store(&store, chain_store_handle.is_current(), now_secs);
    if let Some(warning) = &trusted_status.warning_message {
        warn!("Trusted share warning: {warning}");
    }
    set_current_warning(trusted_status.warning_message);
    set_current_deep_split(None);

    let Ok(tip) = chain_store_handle.get_chain_tip() else {
        error!("No chain tip found. Exiting.");
        return Err(ExitCode::FAILURE);
    };
    let Ok(Some(height)) = chain_store_handle.get_tip_height() else {
        error!("No chain tip found. Exiting.");
        return Err(ExitCode::FAILURE);
    };
    info!("Latest tip {} at height {}", tip, height);

    stage_tx.send_replace(NodeStage::now(StartStage::WaitingForBitcoinNode));
    if let Err(error) = preflight::wait_for_usable_bitcoin_node(
        &config.bitcoinrpc,
        bitcoin_cash_network,
        bitcoin_node,
        preflight::SYNC_POLL,
        &stage_tx,
    )
    .await
    {
        error!("Refusing to start: {error}");
        return Err(ExitCode::FAILURE);
    }
    stage_tx.send_replace(NodeStage::now(StartStage::StartingServices));

    background_tasks::start_background_tasks(
        config.stratum.mode,
        store.clone(),
        chain_store_handle.clone(),
        Duration::from_secs(config.store.pplns_ttl_days * background_tasks::SECONDS_PER_DAY),
        exit_sender.clone(),
        exit_sender.subscribe(),
    );

    let share_chain_id = ShareChainId::new(
        config.stratum.network,
        config.stratum.chain,
        genesis.block_hash(),
    );
    // The operator line: on Bitcoin Cash, `pool_signature` when it names an
    // operator, `Unknown` when it says so, else the name generated on the
    // first start and kept beside the store, so the tag carries the same
    // operator across restarts until the config names one; on the Bitcoin
    // chain, `pool_signature` as configured
    // (`p2poolv2_lib::node::operator_name`).
    stratum_config.pool_signature = operator_signature(
        stratum_config.chain,
        stratum_config.pool_signature.as_deref(),
        &config.network.operator_name_file(&config.store.path),
    );
    let coinbase_tag =
        coinbase_tag_for_node(&stratum_config, &config.bitcoinrpc, share_chain_id).await;

    let bitcoinrpc_config = config.bitcoinrpc.clone();
    let extra_submit_nodes = config.submit_nodes.clone();

    let (stratum_shutdown_tx, stratum_shutdown_rx) = tokio::sync::oneshot::channel();
    let (notify_tx, notify_rx) = mpsc::channel(NOTIFY_CHANNEL_CAPACITY);
    let tracker_handle = start_tracker_actor();
    let tracker_handle_for_notify = tracker_handle.clone();

    let bitcoinrpc_config_cloned = bitcoinrpc_config.clone();
    // ZMQ block notifications only trigger getblocktemplate; a Template
    // Provider pushes its own templates, also after a block this node finds.
    let (template_feed, template_refresh_tx) = match stratum_config.template_provider() {
        Some(provider) => (TemplateFeed::Provider(provider.clone()), None),
        None => match ZmqListener.start(&stratum_config.zmqpubhashblock) {
            Ok(zmq_trigger_rx) => {
                // With node_p2p_address, blocks announced on the node's P2P
                // port also wake the template task: not every node has ZMQ.
                let node_p2p_magic = network_magic(bitcoin_cash_network, stratum_config.network);
                let node_p2p_trigger_rx = match stratum_config
                    .node_p2p_address
                    .as_deref()
                    .map(|address| NodeP2pListener.start(address, node_p2p_magic))
                    .transpose()
                {
                    Ok(node_p2p_trigger_rx) => node_p2p_trigger_rx,
                    Err(e) => {
                        error!("Failed to set up the node P2P listener: {e}");
                        return Err(ExitCode::FAILURE);
                    }
                };
                // A block this node finds also wakes the template task,
                // through the refresh sender the stratum servers hold.
                let (template_refresh_tx, template_trigger_rx) =
                    merge_template_triggers(zmq_trigger_rx, node_p2p_trigger_rx);
                (
                    TemplateFeed::Rpc {
                        template_trigger_rx,
                    },
                    Some(template_refresh_tx),
                )
            }
            Err(e) => {
                error!("Failed to set up ZMQ publisher: {e}");
                return Err(ExitCode::FAILURE);
            }
        },
    };

    // The out-of-band service, on a Bitcoin Cash P2Pool node whose templates
    // hold their transactions: between the template relay and the notifier.
    let (out_of_band_templates, out_of_band_handles, out_of_band_notes) = match out_of_band::start(
        &config,
        &stratum_config,
        bitcoin_cash_network,
        &genesis.header,
        tracker_handle.coinbase_size().clone(),
        notify_tx.clone(),
    ) {
        Ok(Some(started)) => (
            Some(started.templates),
            Some(started.handles),
            Some(started.notes),
        ),
        Ok(None) => (None, None, None),
        Err(error) => {
            error!("Failed to start the out-of-band service: {error}");
            return Err(ExitCode::FAILURE);
        }
    };

    // On Bitcoin Cash each new template's previous block is learned before
    // the notifier builds jobs on it (mining on the current chain), and on a
    // test network a template is asked for when the minimum-difficulty rule
    // changes its nBits.
    let notify_tx_for_gbt = if stratum_config.chain == Chain::BitcoinCash {
        let client = match BitcoindRpcClient::new(
            &bitcoinrpc_config.url,
            &bitcoinrpc_config.username,
            &bitcoinrpc_config.password,
        ) {
            Ok(client) => client,
            Err(e) => {
                error!("Failed to create the RPC client for the node's templates: {e}");
                return Err(ExitCode::FAILURE);
            }
        };
        let (learning_tx, learning_rx) = mpsc::channel(NOTIFY_CHANNEL_CAPACITY);
        // The out-of-band service sits after the relay, so it fills
        // templates whose parent is learned and whose times are bound.
        let relay_output = out_of_band_templates.unwrap_or_else(|| notify_tx.clone());
        tokio::spawn(relay_templates_learning_prevs(
            client,
            chain_store_handle.clone(),
            bitcoin_cash_network,
            learning_rx,
            relay_output,
            template_refresh_tx.clone(),
        ));
        learning_tx
    } else {
        notify_tx.clone()
    };

    if stratum_config.chain == Chain::BitcoinCash {
        info!(
            "Bitcoin Cash templates, share owners, and the share chain genesis are selected for {:?}.",
            stratum_config.bitcoin_cash_network
        );
        // Only a P2Pool node builds each miner's jobs with their own donation.
        let miner_choice = if stratum_config.mode == PoolMode::P2poolv2 {
            " A miner's login may choose its own with donation=<percent>."
        } else {
            ""
        };
        match (stratum_config.donation, &stratum_config.donation_address) {
            (Some(basis_points), Some(address)) => info!(
                "Donating {basis_points} basis points of each block this node finds to {address}. Set donation = 0 to opt out.{miner_choice}"
            ),
            (None, Some(address)) if stratum_config.mode == PoolMode::P2poolv2 => info!(
                "Bitcoin Cash donation is off (donation = 0). A miner's donation=<percent> pays {address}."
            ),
            (None, None) if stratum_config.mode == PoolMode::P2poolv2 => info!(
                "Bitcoin Cash donation is off: no donation_address is set, so a miner's donation= above 0 is refused."
            ),
            _ => info!("Bitcoin Cash donation is off."),
        }
        if let Some(basis_points) = stratum_config.ignored_donation {
            warn!(
                "donation = {basis_points} is ignored: no donation_address is set, so this node donates nothing. Set donation_address to donate, or remove donation."
            );
        }
    }

    let exit_sender_gbt = exit_sender.clone();
    let exit_receiver_gbt = exit_sender.subscribe();
    tokio::spawn(async move {
        let started = match template_feed {
            TemplateFeed::Rpc {
                template_trigger_rx,
            } => {
                start_gbt(
                    bitcoinrpc_config_cloned,
                    notify_tx_for_gbt,
                    GBT_POLL_INTERVAL,
                    stratum_config.network,
                    stratum_config.chain,
                    stratum_config.template_source == TemplateSource::RpcLight,
                    template_trigger_rx,
                )
                .await
            }
            TemplateFeed::Provider(provider) => {
                start_template_provider(provider, bitcoinrpc_config_cloned, notify_tx_for_gbt).await
            }
        };
        if let Err(e) = started
            && *exit_receiver_gbt.borrow() == ShutdownReason::None
        {
            error!("Block template fetcher failed. Shutting down. \n {e}");
            let _ = exit_sender_gbt.send(ShutdownReason::Error);
        }
    });

    let chain_store_handle_for_notify = chain_store_handle.clone();
    let pool_difficulty_for_notify =
        PoolDifficulty::build(&chain_store_handle, stratum_config.chain)
            .expect("Failed to build pool difficulty");

    let pool_transactions = p2poolv2_lib::stratum::sv2::PoolTransactionCache::new();
    let cloned_stratum_config = stratum_config.clone();
    let (payout, shared_pplns_window) = build_payout_for_mode(
        stratum_config.mode,
        cloned_stratum_config.network,
        stratum_config.chain,
        stratum_config.bitcoin_cash_network,
    );
    let api_pplns_window = payout_pplns_window(stratum_config.mode, &shared_pplns_window);
    // Bitcoin Cash share chain nodes take, relay and mine share transactions;
    // Bitcoin nodes and Hydrapool keep building shares with the coinbase alone.
    let share_transactions = (stratum_config.chain == Chain::BitcoinCash
        && stratum_config.mode == PoolMode::P2poolv2)
        .then(|| ShareTransactionPool::new(chain_store_handle.clone()));
    let notify_share_transaction_pool = share_transactions
        .as_ref()
        .map(|(share_transaction_pool, _)| share_transaction_pool.clone());
    // Bitcoin Cash share chain nodes find, check, relay and carry weak
    // shares; the pool and its worker's channel are shared by the notifier,
    // stratum and the node.
    let weak_shares = (stratum_config.chain == Chain::BitcoinCash
        && stratum_config.mode == PoolMode::P2poolv2)
        .then(|| {
            let (pool, relay_rx) = WeakPool::new(chain_store_handle.clone());
            WeakShareNetwork::new(pool, relay_rx)
        });
    let notify_weak_pool = weak_shares.as_ref().map(|network| network.pool.clone());
    let stratum_weak_share_tx = weak_shares
        .as_ref()
        .map(|network| network.events_tx.clone());
    let weak_share_tx_for_handles = stratum_weak_share_tx.clone();
    let exit_sender_notify = exit_sender.clone();
    let exit_receiver_notify = exit_sender.subscribe();
    let notify_transactions = pool_transactions.clone();
    tokio::spawn(async move {
        info!("Starting Stratum notifier...");
        start_notify(
            notify_rx,
            template_tx,
            chain_store_handle_for_notify,
            &cloned_stratum_config,
            coinbase_tag,
            payout,
            pool_difficulty_for_notify,
            notify_transactions,
            notify_share_transaction_pool,
            notify_weak_pool,
            tracker_handle_for_notify,
        )
        .await;
        if *exit_receiver_notify.borrow() == ShutdownReason::None {
            error!("Notifier stopped unexpectedly");
            let _ = exit_sender_notify.send(ShutdownReason::Error);
        }
    });

    let (emissions_tx, emissions_rx) = mpsc::channel::<Emission>(STRATUM_SHARES_BUFFER_SIZE);

    // Hydrapool PPLNS shares are stored by their own worker, so a stratum
    // connection only enqueues a share and returns to the miner. The worker
    // stops once the stratum server drops its senders on shutdown.
    let (pplns_shares_tx, pplns_shares_rx) = mpsc::channel(PPLNS_SHARES_BUFFER_SIZE);
    let pplns_share_worker = PplnsShareWorker::new(pplns_shares_rx, chain_store_handle.clone());
    let exit_sender_pplns = exit_sender.clone();
    let exit_receiver_pplns = exit_sender.subscribe();
    tokio::spawn(async move {
        pplns_share_worker.run().await;
        if *exit_receiver_pplns.borrow() == ShutdownReason::None {
            error!("PPLNS share worker stopped unexpectedly");
            let _ = exit_sender_pplns.send(ShutdownReason::Error);
        }
    });
    let emissions_tx_for_handles = emissions_tx.clone();
    let template_rx_for_handles = template_rx.clone();

    // Restore the block effort numerator from the confirmed chain before
    // serving: work the pool already did must survive this restart. A store
    // read failure must not block mining, so the effort starts at zero and
    // self-heals from the chain on the next restart; the warning makes the
    // stale value visible meanwhile.
    let effort_seed = match chain_store_handle.work_since_last_block() {
        Ok(work) => work,
        Err(error) => {
            warn!("Could not recompute work since last block, starting effort at zero: {error}");
            0.0
        }
    };
    let metrics_handle = match metrics::start_metrics_with_effort_seed(
        config.logging.stats_dir.clone(),
        effort_seed,
    )
    .await
    {
        Ok(handle) => handle,
        Err(e) => {
            error!("Failed to start metrics: {e}");
            return Err(ExitCode::FAILURE);
        }
    };
    let metrics_cloned = metrics_handle.clone();
    let chain_store_handle_for_stratum = chain_store_handle.clone();
    let tracker_handle_cloned = tracker_handle.clone();
    let notify_tx_for_node = notify_tx.clone();
    let exit_sender_stratum = exit_sender.clone();
    let exit_receiver_stratum = exit_sender.subscribe();
    let configured_miner_address = stratum_config.miner_address();
    let share_chain = stratum_config.chain;
    let bch_share_network = stratum_config.bitcoin_cash_network.map(bch_share_network);
    let cash_share = stratum_config
        .bch_miner_address()
        .map(|address| address.hash);
    // Stratum V2 is served by the stratum server beside SV1, sharing its job
    // tracker, templates and shares. A port that cannot be bound fails the
    // stratum server's start, which stops the node.
    // The verifier reads the same window the notifier snapshotted. Hydrapool's
    // window is a placeholder its payout never reads, so it verifies nothing.
    let anchor_weights =
        payout_pplns_window(stratum_config.mode, &shared_pplns_window).map(|window| {
            Arc::new(ShareChainWeights::new(window, chain_store_handle.clone()))
                as Arc<dyn AnchorWeights>
        });
    // Coinbase-Only credits shares on transactions this node never sees. The
    // Bitcoin Cash share chain pays a share whose found block never reaches
    // the chain nothing (`found-block-on-chain`), so there the mode is open
    // unless the operator turns it off. Without the rule, on Bitcoin or in
    // Hydrapool, it is refused.
    let takes_coinbase_only = stratum_config.sv2_coinbase_only
        && stratum_config.mode == PoolMode::P2poolv2
        && share_chain == Chain::BitcoinCash
        && stratum_config.bitcoin_cash_network.is_some();
    let miner_terms = miner_terms(&stratum_config, takes_coinbase_only);
    let sv2_listener = stratum_config.sv2_port.map(|port| Sv2Listener {
        port,
        pool_transactions: pool_transactions.clone(),
        merge_mining: match share_chain {
            Chain::BitcoinCash => Some(MergeMiningCommitment::empty()),
            Chain::Bitcoin => None,
        },
        authority: stratum_config.sv2_authority(),
        anchor_weights,
        takes_coinbase_only,
    });
    let stratum_task = tokio::spawn(async move {
        let stratum_server_builder = StratumServerBuilder::default()
            .shutdown_rx(stratum_shutdown_rx)
            .emissions_tx(emissions_tx)
            .pplns_shares_tx(pplns_shares_tx)
            .hostname(stratum_config.hostname)
            .start_difficulty(stratum_config.start_difficulty)
            .minimum_difficulty(stratum_config.minimum_difficulty)
            .maximum_difficulty(stratum_config.maximum_difficulty)
            .ignore_difficulty(stratum_config.ignore_difficulty)
            .validate_addresses(Some(
                stratum_config.donation.unwrap_or_default() != FULL_DONATION_BIPS,
            ))
            .network(stratum_config.network)
            .version_mask(stratum_config.version_mask)
            .max_connections(stratum_config.max_connections)
            .wait_for_chain_sync(stratum_config.wait_for_chain_sync)
            .chain_store_handle(chain_store_handle_for_stratum)
            .mode(stratum_config.mode)
            .miner_address(configured_miner_address)
            .share_chain(share_chain)
            .bch_share_network(bch_share_network)
            .cash_share(cash_share)
            .merge_mining_tokens(
                stratum_config
                    .merge_mining_tokens
                    .as_ref()
                    .map(PathBuf::from),
            )
            .sv2(sv2_listener)
            .extra_submit_nodes(extra_submit_nodes)
            .weak_share_tx(stratum_weak_share_tx);
        let mut stratum_server = match template_refresh_tx {
            Some(template_refresh_tx) => {
                stratum_server_builder.template_refresh_tx(template_refresh_tx)
            }
            None => stratum_server_builder,
        }
        .build()
        .await
        .unwrap();
        info!("Starting Stratum server...");
        let (ready_tx, ready_rx) = oneshot::channel();
        tokio::spawn(async move {
            if ready_rx.await.is_ok() {
                mining_port_open_tx.send_replace(true);
            }
        });
        let result = stratum_server
            .start(
                Some(ready_tx),
                tracker_handle_cloned,
                bitcoinrpc_config,
                metrics_cloned,
                template_rx.clone(),
            )
            .await;
        if let Err(error) = result
            && *exit_receiver_stratum.borrow() == ShutdownReason::None
        {
            error!("Failed to start Stratum server: {}", error);
            let _ = exit_sender_stratum.send(ShutdownReason::Error);
        }
        info!("Stratum server stopped");
    });

    let monitoring_event_sender = create_monitoring_event_channel();

    let (node_handle, stopping_rx) = match NodeHandle::new(
        config.clone(),
        chain_store_handle.clone(),
        emissions_rx,
        metrics_handle.clone(),
        monitoring_event_sender.clone(),
        notify_tx_for_node,
        shared_pplns_window,
        share_transactions,
        weak_shares,
        out_of_band_notes,
    )
    .await
    {
        Ok(result) => result,
        Err(e) => {
            error!("Failed to start node: {e}");
            return Err(ExitCode::FAILURE);
        }
    };

    info!("Node started");

    stage_tx.send_replace(NodeStage::now(StartStage::Running));
    let api_shutdown_tx = api_server
        .serve_node(RunningNode {
            chain_store_handle: chain_store_handle.clone(),
            metrics_handle: metrics_handle.clone(),
            tracker_handle,
            node_handle: node_handle.clone(),
            monitoring_event_sender: monitoring_event_sender.clone(),
            pplns_window: api_pplns_window,
            sv2_port: stratum_config.sv2_port,
            sv2_pubkey: stratum_config.sv2_authority_public_key,
            // The effective operator fee the parse resolved: the configured
            // `fee` (a `fee_address` alone defaults to DEFAULT_BITCOIN_CASH_FEE),
            // or 0 when the node charges none. The payout cuts this same value,
            // so `/network` can never disagree with what is actually paid out.
            node_fee_bp: stratum_config.fee.unwrap_or(0),
            // The effective donation the parse resolved: an unset `donation`
            // becomes DEFAULT_BITCOIN_CASH_DONATION, 0 opts out (`None`), so
            // `unwrap_or(0)` reads the cut the payout actually sends before the
            // fee. `/network` serves it beside the fee for the same reason.
            donation_bp: stratum_config.donation.unwrap_or(0),
            miner_terms,
            out_of_band: out_of_band_handles,
        })
        .await;

    let electrum_shutdown = CancellationToken::new();
    let electrum_task = if config.electrum.enabled {
        info!(
            "Starting Electrum server on host {} port {}",
            config.electrum.hostname, config.electrum.port
        );
        Some(start_electrum_server(
            config.electrum.clone(),
            chain_store_handle.clone(),
            monitoring_event_sender,
            electrum_shutdown.clone(),
        ))
    } else {
        info!("Electrum server disabled");
        None
    };

    let handles = NodeHandles {
        emissions_tx: emissions_tx_for_handles,
        template_rx: template_rx_for_handles,
        shutdown_tx: exit_sender.clone(),
        weak_share_tx: weak_share_tx_for_handles,
    };

    let runner = NodeRunner {
        exit_sender,
        sig_handle,
        stopping_rx,
        node_handle,
        stratum_shutdown_tx,
        stratum_task,
        api_shutdown_tx,
        electrum_shutdown,
        electrum_task,
        metrics_handle,
        stats_dir: config.logging.stats_dir.clone(),
    };

    Ok((handles, runner))
}

fn bch_share_network(network: BitcoinCashNetwork) -> BchShareNetwork {
    network.share_network()
}

/// What the Help page has to tell a miner of the operator's `[stratum]`
/// settings.
fn miner_terms(stratum_config: &StratumConfig<Parsed>, takes_coinbase_only: bool) -> MinerTerms {
    let share_owner = match stratum_config.chain {
        Chain::BitcoinCash => (stratum_config.bch_miner_address()).map(BchShareAddress::encode),
        Chain::Bitcoin => (stratum_config.miner_address()).map(|address| address.to_string()),
    };
    MinerTerms {
        share_owner,
        takes_coinbase_only,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use p2poolv2_lib::config::example_donation_cashaddr;
    use p2poolv2_lib::shares::bch_genesis::genesis_for_stratum;
    use p2poolv2_lib::test_utils::{TestLog, TestShareBlockBuilder, confirm_test_block};
    use tempfile::tempdir;
    #[cfg(unix)]
    use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::method};

    #[tokio::test]
    async fn build_node_refuses_to_start_when_store_disagrees_with_trusted_share() {
        let store_dir = tempdir().unwrap();
        let store_path = store_dir.path().to_str().unwrap().to_string();
        let regtest_address = example_donation_cashaddr(BitcoinCashNetwork::Regtest);
        let mut config = Config::load("../config.sample.toml").unwrap();
        config.stratum.chain = Chain::BitcoinCash;
        config.stratum.bitcoin_cash_network = Some(BitcoinCashNetwork::Regtest);
        config.stratum.bootstrap_address = regtest_address.to_string();
        config.stratum.donation_address = Some(regtest_address.to_string());
        config.store.path = store_path.clone();
        //* No port that a running node may have, and no node that may answer.
        config.api.port = 0;
        config.bitcoinrpc.url = "http://127.0.0.1:1".to_string();
        let config = config.with_bitcoin_cash_network_derived();

        let genesis = genesis_for_stratum(&config.stratum).unwrap();
        let share_1 = TestShareBlockBuilder::new()
            .prev_share_blockhash(genesis.block_hash().to_string())
            .nonce(0xe969_6801)
            .build();
        let other_hash = TestShareBlockBuilder::new()
            .prev_share_blockhash(genesis.block_hash().to_string())
            .nonce(0xe969_6802)
            .build()
            .block_hash();
        {
            let store = Arc::new(
                Store::new(store_path, false)
                    .unwrap()
                    .with_chain(config.stratum.chain),
            );
            let (write_tx, write_rx) = write_channel();
            let store_writer = StoreWriter::new(store.clone(), write_rx);
            let writer_task = tokio::task::spawn_blocking(move || store_writer.run());
            let store_handle = StoreHandle::new(store, write_tx);
            let chain_store_handle = ChainStoreHandle::new(store_handle, config.stratum.network)
                .with_bitcoin_cash_network(config.stratum.bitcoin_cash_network);
            chain_store_handle
                .init_for_mode(genesis, config.stratum.mode)
                .await
                .unwrap();
            confirm_test_block(&chain_store_handle, &share_1).await;
            drop(chain_store_handle);
            writer_task.await.unwrap();
        }

        let mut mismatch_config = config;
        mismatch_config.network.trusted_share = Some(format!("1:{other_hash}"));
        let (log, _guard) = TestLog::capture();
        let result = build_node(mismatch_config).await;
        assert!(matches!(result, Err(ExitCode::FAILURE)));
        let reason = format!(
            "Refusing to start: Store confirmed share at height 1 is {}, expected trusted share {other_hash}",
            share_1.block_hash()
        );
        assert!(log.text().contains(&reason), "{}", log.text());
    }

    /// The Bitcoin node takes the first question and does not answer. The
    /// signal comes then, long before the client gives the question up.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_signal_ends_a_start_that_waits_for_the_bitcoin_node() {
        let store_dir = tempdir().unwrap();
        let bitcoin_node = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(|_: &Request| {
                std::process::Command::new("kill")
                    .arg(std::process::id().to_string())
                    .status()
                    .unwrap();
                ResponseTemplate::new(200).set_delay(Duration::from_secs(60))
            })
            .mount(&bitcoin_node)
            .await;
        let mut config = Config::load("../config.sample.toml").unwrap();
        config.store.path = store_dir.path().to_str().unwrap().to_string();
        //* No port that a running node may have.
        config.api.port = 0;
        config.bitcoinrpc.url = bitcoin_node.uri();

        let built = tokio::time::timeout(Duration::from_secs(20), build_node(config))
            .await
            .unwrap();

        assert_eq!(built.err(), Some(ExitCode::SUCCESS));
    }

    /// The last connections of the miners still hand shares to the node, so it
    /// takes them until the Stratum server has ended.
    #[tokio::test]
    async fn the_node_stops_after_the_miners_have_left() {
        let stats_dir = tempdir().unwrap();
        let stats_dir = stats_dir.path().to_str().unwrap().to_string();
        let node_handle = NodeHandle::new_for_test();
        let (stratum_shutdown_tx, stratum_shutdown_rx) = tokio::sync::oneshot::channel();
        let (api_shutdown_tx, _api_shutdown_rx) = tokio::sync::oneshot::channel();
        let (_stopping_tx, stopping_rx) = tokio::sync::oneshot::channel();
        let (answered_tx, answered_rx) = tokio::sync::oneshot::channel();
        let node = node_handle.clone();
        let stratum_task = tokio::spawn(async move {
            stratum_shutdown_rx.await.unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
            answered_tx.send(node.get_peers().await.is_ok()).unwrap();
        });
        let runner = NodeRunner {
            exit_sender: watch::Sender::new(ShutdownReason::Signal),
            sig_handle: tokio::spawn(async {}),
            stopping_rx,
            node_handle: node_handle.clone(),
            stratum_shutdown_tx,
            stratum_task,
            api_shutdown_tx,
            electrum_shutdown: CancellationToken::new(),
            electrum_task: None,
            metrics_handle: metrics::start_metrics(stats_dir.clone()).await.unwrap(),
            stats_dir,
        };

        let exit_code = runner.run().await;

        assert_eq!(exit_code, ExitCode::SUCCESS);
        assert!(answered_rx.await.unwrap(), "the node stopped first");
        assert!(node_handle.get_peers().await.is_err(), "it has stopped now");
    }

    /// A file is where the store's directory should be.
    #[tokio::test]
    async fn build_node_refuses_to_start_when_the_store_cannot_be_opened() {
        let directory = tempdir().unwrap();
        let store_path = directory.path().join("store.db");
        std::fs::write(&store_path, "not a store").unwrap();
        let mut config = Config::load("../config.sample.toml").unwrap();
        config.store.path = store_path.to_str().unwrap().to_string();
        //* No port that a running node may have, and no node that may answer.
        config.api.port = 0;
        config.bitcoinrpc.url = "http://127.0.0.1:1".to_string();

        let result = build_node(config).await;

        assert!(matches!(result, Err(ExitCode::FAILURE)));
    }

    #[test]
    fn a_miner_names_the_owner_when_the_operator_set_none() {
        let config = Config::load("../config.sample.toml").unwrap();
        let stratum_config = config.stratum.parse().unwrap();

        let terms = miner_terms(&stratum_config, true);

        assert_eq!(terms.share_owner, None);
        assert!(terms.takes_coinbase_only);
    }

    #[test]
    fn a_miner_is_told_the_owner_the_operator_set() {
        let owner = "tp2pool:qr7fzmep8g7h7ymfxy74lgc0v950j3r295mz06fluu";
        let mut config = Config::load("../config.sample.toml").unwrap();
        config.stratum.miner_address = Some(owner.to_string());
        let stratum_config = config.stratum.parse().unwrap();

        let terms = miner_terms(&stratum_config, false);

        assert_eq!(terms.share_owner.as_deref(), Some(owner));
        assert!(!terms.takes_coinbase_only);
    }
}
