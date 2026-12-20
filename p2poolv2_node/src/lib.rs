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
pub mod preflight;
pub mod signal;

use bitcoindrpc::BitcoindRpcClient;
use p2poolv2_api::start_api_server;
use p2poolv2_electrum::start_electrum_server;
use p2poolv2_lib::accounting::payout::simple_pplns::share_worker::PplnsShareWorker;
use p2poolv2_lib::accounting::payout::{
    AnchorWeights, ShareChainWeights, build_payout_for_mode, payout_pplns_window,
};
use p2poolv2_lib::accounting::stats::metrics;
use p2poolv2_lib::address::bch_share::BchShareNetwork;
use p2poolv2_lib::config::{
    BitcoinCashNetwork, Chain, Config, PoolMode, RETIRED_SV2_BACKWARD_COMPATIBLE_KEY,
    TemplateProvider, TemplateSource,
};
use p2poolv2_lib::monitoring_events::create_monitoring_event_channel;
use p2poolv2_lib::node::actor::NodeHandle;
use p2poolv2_lib::node::bch_header_feeder::relay_templates_learning_prevs;
use p2poolv2_lib::node::operator_name::operator_signature;
use p2poolv2_lib::node::weak_share_worker::{WeakShareEventSender, WeakShareNetwork};
use p2poolv2_lib::out_of_band::bar::BarSettings;
use p2poolv2_lib::out_of_band::envelope::EnvelopeSettings;
use p2poolv2_lib::out_of_band::mempool_feed::start_mempool_feed;
use p2poolv2_lib::out_of_band::node::RpcOutOfBandNode;
use p2poolv2_lib::out_of_band::proof::{PROOF_CHANNEL_CAPACITY, send_proofs};
use p2poolv2_lib::out_of_band::service::{OutOfBandHandle, OutOfBandSettings, run_out_of_band};
use p2poolv2_lib::out_of_band::template::Room;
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
use signal::{ShutdownReason, setup_signal_handler};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch};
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
        let api_shutdown_tx = self.api_shutdown_tx;
        let electrum_shutdown = self.electrum_shutdown;
        let electrum_task = self.electrum_task;
        let metrics_handle = self.metrics_handle;
        let stats_dir = self.stats_dir;

        let stop_all = async move |reason: ShutdownReason| -> ShutdownReason {
            info!("Node shutting down...");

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

            let _ = stratum_shutdown_tx.send(());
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
            return if early_reason == ShutdownReason::Signal {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            };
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

        if shutdown_reason == ShutdownReason::Signal {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        }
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
/// The Electrum server starts after the API server when
/// `config.electrum.enabled`; it runs under its own supervisor, so its
/// failures never shut the node down.
///
/// The caller can wire extra producers (e.g. a sim emitter) into
/// `NodeHandles::emissions_tx` and `NodeHandles::template_rx` before
/// calling `NodeRunner::run()`.
pub async fn build_node(config: Config) -> Result<(NodeHandles, NodeRunner), ExitCode> {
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
    if config.ignored_sv2_backward_compatible {
        warn!(
            "[stratum] {RETIRED_SV2_BACKWARD_COMPATIBLE_KEY} is ignored: it is no longer a setting. A Bitcoin Cash node always requires the large templates extension (0x4C54) of its Job Declaration and work-selection Mining clients and of its Template Provider, and logs a warning naming each one it refuses. Remove {RETIRED_SV2_BACKWARD_COMPATIBLE_KEY} from the config."
        );
    }
    let exit_sender = watch::Sender::new(ShutdownReason::None);
    let sig_handle = setup_signal_handler(exit_sender.clone());

    let genesis = p2poolv2_lib::shares::bch_genesis::genesis_for_stratum(&config.stratum)
        .expect("share genesis data is fixed");
    // The script history index is an address index, kept only while this
    // node serves Electrum, the one service that reads it.
    let store = Arc::new(
        Store::new(config.store.path.clone(), false)
            .unwrap()
            .with_chain(config.stratum.chain)
            .with_whole_weak_shares_kept(config.store.keep_whole_weak_shares)
            .with_script_history(config.electrum.enabled)
            .unwrap(),
    );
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

    let bitcoin_cash_network = match config.stratum.chain {
        Chain::BitcoinCash => config.stratum.bitcoin_cash_network,
        Chain::Bitcoin => None,
    };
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

    let Ok(tip) = chain_store_handle.get_chain_tip() else {
        error!("No chain tip found. Exiting.");
        return Err(ExitCode::FAILURE);
    };
    let Ok(Some(height)) = chain_store_handle.get_tip_height() else {
        error!("No chain tip found. Exiting.");
        return Err(ExitCode::FAILURE);
    };
    info!("Latest tip {} at height {}", tip, height);

    // A Bitcoin Cash node mines only for a Bitcoin Cash node on the
    // configured network: the chain name is checked before waiting for the
    // node to sync, and a block only Bitcoin Cash has once it has synced.
    if let Some(network) = bitcoin_cash_network
        && let Err(error) =
            preflight::verify_bitcoin_cash_chain_name(&config.bitcoinrpc, network).await
    {
        error!("Refusing to start: {error}");
        return Err(ExitCode::FAILURE);
    }

    if let Err(error) = preflight::wait_for_bitcoin_node_synced(
        &config.bitcoinrpc,
        Duration::from_secs(300),
        exit_sender.subscribe(),
    )
    .await
    {
        match error {
            preflight::PreflightError::ShutdownRequested => {
                info!("Shutdown requested while waiting for Bitcoin node to sync, exiting.");
                return Err(ExitCode::SUCCESS);
            }
            _ => {
                error!("Failed to verify Bitcoin node is ready: {error}");
                return Err(ExitCode::FAILURE);
            }
        }
    }

    if let Some(network) = bitcoin_cash_network
        && let Err(error) = preflight::verify_bitcoin_cash_block(&config.bitcoinrpc, network).await
    {
        error!("Refusing to start: {error}");
        return Err(ExitCode::FAILURE);
    }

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
    let out_of_band = match start_out_of_band(
        &config,
        &stratum_config,
        bitcoin_cash_network,
        notify_tx.clone(),
    ) {
        Ok(out_of_band) => out_of_band,
        Err(error) => {
            error!("Failed to start the out-of-band service: {error}");
            return Err(ExitCode::FAILURE);
        }
    };
    let out_of_band_handle = out_of_band.as_ref().map(|(_, handle)| handle.clone());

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
        let relay_output = match &out_of_band {
            Some((out_of_band_input, _)) => out_of_band_input.clone(),
            None => notify_tx.clone(),
        };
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

    let (template_tx, template_rx) = watch::channel(None);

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
    let effort_seed = match metrics::work_since_last_block_from_chain(&chain_store_handle) {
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
    tokio::spawn(async move {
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
        let result = stratum_server
            .start(
                None,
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

    let api_shutdown_tx = match start_api_server(
        config.api.clone(),
        chain_store_handle.clone(),
        metrics_handle.clone(),
        tracker_handle,
        node_handle.clone(),
        monitoring_event_sender.clone(),
        stratum_config.network,
        bch_share_network,
        api_pplns_window,
        stratum_config.sv2_port,
        stratum_config.sv2_authority_public_key,
        // The effective operator fee the parse resolved: the configured
        // `fee` (a `fee_address` alone defaults to DEFAULT_BITCOIN_CASH_FEE),
        // or 0 when the node charges none. The payout cuts this same value,
        // so `/network` can never disagree with what is actually paid out.
        stratum_config.fee.unwrap_or(0),
        // The effective donation the parse resolved: an unset `donation`
        // becomes DEFAULT_BITCOIN_CASH_DONATION, 0 opts out (`None`), so
        // `unwrap_or(0)` reads the cut the payout actually sends before the
        // fee. `/network` serves it beside the fee for the same reason.
        stratum_config.donation.unwrap_or(0),
        out_of_band_handle,
    )
    .await
    {
        Ok((shutdown_tx, port)) => {
            info!("API server started on port {port}");
            shutdown_tx
        }
        Err(e) => {
            error!("Error starting API server: {e}");
            return Err(ExitCode::FAILURE);
        }
    };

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

/// Start the out-of-band service (`[out_of_band]`) on a Bitcoin Cash P2Pool
/// node whose templates hold their transactions, sending to the notifier
/// on `notify_tx`. Returns the sender the template relay sends to instead,
/// and the handle the API hands transactions to; `None` when it is off.
///
/// Proposals are checked on the first `[[submit_nodes]]` node when there is
/// one and `check_on_submit_node` is set: a proposal holds BCHN's main lock
/// while it runs.
fn start_out_of_band(
    config: &Config,
    stratum_config: &p2poolv2_lib::config::StratumConfig<p2poolv2_lib::config::Parsed>,
    bitcoin_cash_network: Option<BitcoinCashNetwork>,
    notify_tx: mpsc::Sender<p2poolv2_lib::stratum::work::notify::NotifyCmd>,
) -> Result<
    Option<(
        mpsc::Sender<p2poolv2_lib::stratum::work::notify::NotifyCmd>,
        OutOfBandHandle,
    )>,
    String,
> {
    let settings = &config.out_of_band;
    let Some(network) = bitcoin_cash_network else {
        return Ok(None);
    };
    if !settings.enabled
        || stratum_config.chain != Chain::BitcoinCash
        || stratum_config.mode != PoolMode::P2poolv2
    {
        return Ok(None);
    }
    if stratum_config.template_source == TemplateSource::RpcLight {
        info!(
            "The out-of-band service is off: with template_source = \"rpc_light\" the node keeps the template's transactions, so a block with held ones cannot be checked"
        );
        return Ok(None);
    }
    let checks = match config.submit_nodes.first() {
        Some(submit_node) if settings.check_on_submit_node => submit_node,
        _ => &config.bitcoinrpc,
    };
    let node = RpcOutOfBandNode::new(&config.bitcoinrpc, checks)
        .map_err(|error| format!("cannot create its RPC clients: {error}"))?;
    let out_of_band_settings = OutOfBandSettings {
        bar: BarSettings {
            ordinary_fee_per_kb: settings.ordinary_fee_per_kb,
            round_trip: Duration::from_millis(settings.round_trip_ms),
            bandwidth_bits_per_second: settings.bandwidth_mbit.saturating_mul(1_000_000),
            hops: settings.hops,
            margin: settings.margin,
            envelope_surcharge_percent: settings.envelope_surcharge_percent,
        },
        room: Room {
            max_payloads: settings.max_payloads,
            max_check_time: Duration::from_millis(settings.max_check_ms),
        },
        max_inputs: settings.max_inputs,
        max_held_bytes: settings.max_held_bytes,
        max_waiting_bytes: settings.max_waiting_bytes,
        max_unchecked_bytes: settings.max_unchecked_bytes,
        network,
        envelope: EnvelopeSettings {
            price_per_kb: settings.envelope_price_per_kb,
            max_claimed_bytes_per_block: settings.envelope_max_claimed_bytes_per_block,
        },
    };
    let (handle, commands) = OutOfBandHandle::new();
    if let Some(address) = settings.zmqpubrawtx.as_deref() {
        start_mempool_feed(address, handle.clone())?;
    } else {
        info!(
            "The out-of-band service has no zmqpubrawtx: a public spend of a held transaction's coin is found on the next template"
        );
    }
    let proofs = match stratum_config.node_p2p_address.as_deref() {
        Some(address) => {
            let (proofs_tx, proofs_rx) = mpsc::channel(PROOF_CHANNEL_CAPACITY);
            tokio::spawn(send_proofs(
                proofs_rx,
                address.to_string(),
                network_magic(bitcoin_cash_network, stratum_config.network),
                settings.double_spend_proof_message.clone(),
            ));
            Some(proofs_tx)
        }
        None => {
            info!(
                "The out-of-band service has no node_p2p_address: no double-spend proof is sent when a public payment spends a held transaction's P2PKH coin"
            );
            None
        }
    };
    let (input_tx, input_rx) = mpsc::channel(NOTIFY_CHANNEL_CAPACITY);
    tokio::spawn(run_out_of_band(
        Arc::new(node),
        out_of_band_settings,
        input_rx,
        notify_tx,
        commands,
        proofs,
    ));
    info!(
        "Out-of-band service on: proposals checked on {}",
        if std::ptr::eq(checks, &config.bitcoinrpc) {
            "[bitcoinrpc]"
        } else {
            "the first [[submit_nodes]] node"
        }
    );
    Ok(Some((input_tx, handle)))
}
