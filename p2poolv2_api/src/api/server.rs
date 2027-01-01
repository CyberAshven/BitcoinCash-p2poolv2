// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::api::auth::{
    ApiLogin, auth_middleware, is_operator, keep_from_shared_caches, operator_middleware,
};
use crate::api::block_effort::EffortAveragesCache;
use crate::api::connections::{connection_limit, serve};
use crate::api::dashboard;
use crate::api::dashboard::share_series_cache::ShareSeriesCache;
use crate::api::endpoints;
use crate::api::endpoints::miner::MinerWindowSource;
use crate::api::endpoints::out_of_band::OutOfBand;
use crate::api::error::ApiError;
use crate::api::node_status::{NodeWatch, node_status, read_status};
use crate::api::starting::{self, StartingNode};
use crate::api::store_read::{
    MAX_CONCURRENT_STORE_READS, STORE_READ_WAIT, StoreReadLimit, run_store_read,
    run_store_read_json,
};
use crate::api::websocket::websocket_handler;
use axum::{
    Extension, Json, Router,
    extract::{FromRef, Query, Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Redirect, Response},
    routing::{delete, get, post},
};
use p2poolv2_lib::accounting::payout::sharechain_pplns::PplnsWindow;
use p2poolv2_lib::accounting::stats::prom::escape_label_value;
use p2poolv2_lib::address::bch_share::BchShareNetwork;
use p2poolv2_lib::address::payout_address::PayoutAddress;
use p2poolv2_lib::monitoring_events::MonitoringEventSender;
use p2poolv2_lib::node::actor::NodeHandle;
use p2poolv2_lib::node::unknown_pool_blocks;
use p2poolv2_lib::out_of_band::OutOfBandHandles;
use p2poolv2_lib::shares::band::BAND_CAP_UNIT;
use p2poolv2_lib::shares::share_block::ShareHeader;
use p2poolv2_lib::shares::weak::WEAK_RATIO_UNIT;
use p2poolv2_lib::stratum::work::tracker::{JobTracker, parse_coinbase};
use p2poolv2_lib::utils::open_files::{OPEN_FILES, open_file_limit};
use p2poolv2_lib::utils::tcp_listener::TcpListenerSet;
use p2poolv2_lib::{
    accounting::stats::metrics::MetricsHandle, config::ApiConfig,
    shares::chain::chain_store_handle::ChainStoreHandle, store::found_block::FoundBlock,
};
use serde::Deserialize;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tokio::sync::{oneshot, watch};
use tower::ServiceExt;
use tower_http::compression::CompressionLayer;
use tower_http::cors::CorsLayer;
use tower_http::csrf::CsrfLayer;
use tower_http::services::{ServeDir, ServeFile};
use tracing::{debug, info, trace, warn};

#[derive(Clone)]
pub(crate) struct AppState {
    pub(crate) app_config: AppConfig,
    pub(crate) chain_store_handle: ChainStoreHandle,
    pub(crate) metrics_handle: MetricsHandle,
    pub(crate) tracker_handle: Arc<JobTracker>,
    pub(crate) node_handle: NodeHandle,
    pub(crate) monitoring_event_sender: MonitoringEventSender,
    pub(crate) auth_user: Option<String>,
    pub(crate) auth_token: Option<String>,
    /// The port the stratum V2 endpoint listens on, or `None` when the node
    /// runs without SV2.
    pub(crate) sv2_port: Option<u16>,
    /// The stratum V2 authority public key the node's SV2 endpoint pins, or
    /// `None` when the node runs without Noise keys; the help page then
    /// prints `Not configured`.
    pub(crate) sv2_pubkey: Option<String>,
    /// The pool operator's effective fee in basis points: the cut the payout
    /// takes after donation, `0` when the node charges none. `/network`
    /// serves it so a frontend can show the fee the pool actually charges.
    pub(crate) node_fee_bp: u16,
    /// The node's effective donation in basis points: the cut the payout
    /// sends to the node donation address before the fee, `0` when the
    /// node opts out. `/network` serves it beside the fee so a frontend can
    /// show both cuts the pool actually makes.
    pub(crate) donation_bp: u16,
    /// What else the operator set for every miner, for the Help page.
    pub(crate) miner_terms: MinerTerms,
    /// The node's share chain PPLNS window, shared with the payout and
    /// validation code, with the snapshot `/miner` answers from. `None` when
    /// the node does not pay from it (Hydrapool mode), which turns `/miner`
    /// off.
    pub(crate) pplns_window: Option<Arc<MinerWindowSource>>,
    /// The out-of-band service behind `/out_of_band`, or `None` when it is
    /// off.
    pub(crate) out_of_band: Option<OutOfBand>,
    /// Read slots that keep store reads off the node's tokio workers.
    pub(crate) store_reads: StoreReadLimit,
    /// What the node publishes about itself, for its status.
    pub(crate) node_watch: NodeWatch,
}

/// What the operator set for all who mine at the node, beside the fee and the
/// donation: the node refuses a miner whose settings contradict it.
#[derive(Clone, Debug, Default)]
pub struct MinerTerms {
    /// Where the donation goes, a miner's own `donation=` included. `None` on
    /// a node that refuses a `donation=` above 0.
    pub donation_address: Option<PayoutAddress>,
    /// The share address that owns every share mined here (`miner_address`).
    /// `None` when each miner names its own in `p2p=`.
    pub share_owner: Option<String>,
    /// Whether a miner's own node may keep the transactions of its blocks to
    /// itself (`sv2_coinbase_only`). A node that does not take that mode
    /// refuses the connection.
    pub takes_coinbase_only: bool,
}

/// Stores application config values that don't change across requests
/// Used with Extension axum framework
#[derive(Clone)]
pub struct AppConfig {
    pub network: bitcoin::Network,
    /// Bitcoin Cash share prefix. Independent of `network`, which stays the
    /// Bitcoin share-chain network used for taproot addresses and genesis.
    pub cash_network: Option<BchShareNetwork>,
    pub cors_allowed: bool,
}

/// Get AppConfig from AppState ref
impl FromRef<AppState> for AppConfig {
    fn from_ref(state: &AppState) -> Self {
        state.app_config.clone()
    }
}

/// What the API serves browsers besides the JSON routes.
#[derive(Clone, Debug, Default)]
pub(crate) struct WebOptions {
    /// Serve the dashboard, the `web_root` frontend, the read-only share
    /// chain routes (including `GET /peers`) and a tokenless `/ws`
    /// connection without a login. The node's own routes keep their
    /// authentication, and peers' IP addresses and ports show only to a
    /// request carrying the login ([`is_operator`]).
    pub(crate) public: bool,
    /// A folder holding a self-hosted frontend's build, served for every
    /// path no API route takes. Paths it lacks get its `index.html`, so a
    /// frontend's own routing works.
    pub(crate) web_root: Option<PathBuf>,
}

impl From<&ApiConfig> for WebOptions {
    fn from(config: &ApiConfig) -> Self {
        Self {
            public: config.public_dashboard,
            web_root: config.web_root.as_ref().map(PathBuf::from),
        }
    }
}

#[derive(Deserialize)]
pub struct PplnsQuery {
    limit: Option<u32>,
    start_time: Option<String>,
    end_time: Option<String>,
}

/// Build the axum router with REST routes (protected by auth middleware)
/// and the WebSocket route (which handles its own auth via query param,
/// or none on a public node).
///
/// The dashboard gets an empty history no sampler fills; the API server
/// uses [`build_router_with_history`] with a sampled one.
#[cfg_attr(not(test), allow(dead_code))]
fn build_router(app_state: Arc<AppState>, app_config: AppConfig) -> Router {
    build_router_with_history(
        app_state,
        app_config,
        Arc::new(dashboard::history::HashrateHistory::default()),
        WebOptions::default(),
    )
}

/// Ask for the login instead of a bare 401, so a browser shows its login
/// prompt: to a person who opens an address, whose browser wants a page
/// (`Accept: text/html`), and to a request with a wrong login, such as a
/// superseded one the browser resubmits. Any other request gets the bare 401,
/// as do the WASM app's, marked with `X-Requested-With`: a prompt there would
/// open over the app's own error state.
pub(crate) async fn add_basic_challenge(request: Request, next: Next) -> Response {
    let headers = request.headers();
    let opened_in_a_browser = headers
        .get(header::ACCEPT)
        .and_then(|accepted| accepted.to_str().ok())
        .is_some_and(|accepted| accepted.contains("text/html"));
    let asks_for_login = (opened_in_a_browser || headers.contains_key(header::AUTHORIZATION))
        && !headers.contains_key("x-requested-with");
    let response = next.run(request).await;
    if response.status() != StatusCode::UNAUTHORIZED || !asks_for_login {
        return response;
    }
    (
        StatusCode::UNAUTHORIZED,
        [(
            header::WWW_AUTHENTICATE,
            "Basic realm=\"P2Pool\", charset=\"UTF-8\"",
        )],
        // What a browser shows once its prompt is closed without a login.
        "Only this node's operator gets here. Reload the page to enter the API login.",
    )
        .into_response()
}

/// [`build_router`] with the dashboard reading `history` and the browser
/// side set by `web`.
pub(crate) fn build_router_with_history(
    app_state: Arc<AppState>,
    app_config: AppConfig,
    history: Arc<dashboard::history::HashrateHistory>,
    web: WebOptions,
) -> Router {
    async fn log_req(req: Request, next: Next) -> Result<Response, StatusCode> {
        let method = req.method().clone();
        let uri = req.uri().clone();

        // GET: /test
        trace!("{}: {}", method, uri);
        let dur = std::time::Instant::now();

        let res = next.run(req).await;

        // GET: /test 200 1ms
        trace!(
            "{}: {} {} {}ms",
            method,
            uri,
            res.status(),
            dur.elapsed().as_millis()
        );

        Ok(res)
    }

    // Share chain data, the peer list and the pages built on them: what a
    // public node opens.
    let share_series = Arc::new(ShareSeriesCache::default());
    let effort_averages = Arc::new(EffortAveragesCache::default());
    let share_chain_routes = Router::new()
        .route("/health", get(health_check))
        .route("/node_status", get(node_status))
        .route("/pplns_shares", get(pplns_shares))
        .route("/chain_info", get(endpoints::chain_info::chain_info))
        .route("/shares", get(endpoints::shares::shares))
        .route("/candidates", get(endpoints::candidates::candidates))
        .route("/share", get(endpoints::share::share))
        .route("/dag", get(endpoints::dag::dag))
        .route("/miner", get(endpoints::miner::miner))
        .route("/payouts", get(endpoints::miner::payouts))
        .route("/transaction", get(endpoints::transaction::transaction))
        .route(
            "/share_headers",
            get(endpoints::share_headers::share_headers),
        )
        .route("/found_blocks", get(endpoints::found_blocks::found_blocks))
        .route("/found_block", get(endpoints::found_blocks::found_block))
        .route(
            "/found_block_shares",
            get(endpoints::found_blocks::found_block_shares),
        )
        .route(
            "/orphaned_blocks",
            get(endpoints::found_blocks::orphaned_blocks),
        )
        .route("/out_of_band/mined", get(endpoints::out_of_band::mined))
        .route("/payout_trees", get(endpoints::payout_trees::payout_trees))
        .route("/payout_tree", get(endpoints::payout_trees::payout_tree))
        .route("/miners", get(endpoints::miners::miners))
        .route("/network", get(endpoints::network::network))
        .route(
            "/share_version",
            get(endpoints::share_version::share_version),
        )
        .route(
            "/trusted_share",
            get(endpoints::trusted_share::trusted_share),
        )
        .route(
            "/unknown_pool_blocks",
            get(endpoints::unknown_pool_blocks::unknown_pool_blocks),
        )
        .route("/peers", get(peers))
        .merge(endpoints::found_blocks::summary_router(
            app_state.clone(),
            effort_averages.clone(),
        ))
        .merge(endpoints::hashrate::router(
            app_state.clone(),
            history.clone(),
        ))
        .merge(endpoints::kpi::router(app_state.clone(), history.clone()))
        .merge(endpoints::sharechain::router(
            app_state.clone(),
            history.clone(),
            share_series.clone(),
        ))
        .merge(dashboard::router(
            app_state.clone(),
            history.clone(),
            share_series.clone(),
            effort_averages.clone(),
        ));
    let share_chain_routes = match web.web_root.clone() {
        Some(web_root) => {
            let index = ServeFile::new(web_root.join("index.html"));
            share_chain_routes.fallback_service(ServeDir::new(web_root).fallback(index))
        }
        None => share_chain_routes.route("/", get(|| async { Redirect::to("/dashboard") })),
    };
    // Gzip the public pages and the dist files behind them. The layer wraps
    // only these routes, so the WebSocket upgrade on /ws stays untouched.
    let share_chain_routes = share_chain_routes.layer(CompressionLayer::new());

    // The node's own state and controls, for its operator only
    // (`operator_middleware`). The pages that open with the login join them, so
    // a public dashboard does not hand them out anonymously.
    let mut authenticated_routes = Router::new()
        .route(
            "/jd_prepare",
            post(endpoints::jd_prepare::prepare).layer(axum::extract::DefaultBodyLimit::max(8192)),
        )
        .route(
            "/share_transaction",
            post(endpoints::share_transaction::submit).layer(axum::extract::DefaultBodyLimit::max(
                endpoints::share_transaction::MAX_SHARE_TRANSACTION_REQUEST_BYTES,
            )),
        )
        .merge(endpoints::out_of_band::operators_router())
        .route("/metrics", get(metrics))
        .route("/blocked_ips", get(get_blocked_ips))
        .route("/blocked_ips", post(block_ip))
        .route("/blocked_ips", delete(unblock_ip));
    // A browser adds the login it keeps to whatever a website makes it send
    // here, so what another site sends is refused, as by the dashboard's
    // form. With `cors_allowed` other sites may call these routes, which
    // take only JSON, and JSON a browser sends them without that login.
    if !app_config.cors_allowed {
        authenticated_routes = authenticated_routes.layer(CsrfLayer::new());
    }
    let mut authenticated_routes = authenticated_routes.merge(dashboard::login_routes(
        app_state.clone(),
        history.clone(),
        share_series,
        effort_averages,
    ));

    // Routes that handle their own auth: the WebSocket takes its credentials
    // from the query param in its handler, and on a public node accepts a
    // connection with no token. A public node's share chain routes join them.
    let mut unauthenticated_routes = Router::new().route("/ws", get(websocket_handler));
    if web.public {
        unauthenticated_routes = unauthenticated_routes.merge(share_chain_routes);
    } else {
        authenticated_routes = authenticated_routes.merge(share_chain_routes);
    }
    let authenticated_routes = authenticated_routes
        .layer(middleware::from_fn_with_state(
            app_state.clone(),
            operator_middleware,
        ))
        .layer(middleware::from_fn_with_state(
            app_state.clone(),
            auth_middleware,
        ))
        .layer(middleware::from_fn(add_basic_challenge));

    let mut router = authenticated_routes
        .merge(unauthenticated_routes)
        .layer(middleware::from_fn(log_req));

    if app_config.cors_allowed {
        router = router.layer(CorsLayer::permissive())
    }

    router
        .layer(Extension(app_config))
        .layer(Extension(web))
        .with_state(app_state)
}

/// The parts of a node that is up, which the whole API reads
/// ([`ApiServer::serve_node`]).
pub struct RunningNode {
    pub chain_store_handle: ChainStoreHandle,
    pub metrics_handle: MetricsHandle,
    pub tracker_handle: Arc<JobTracker>,
    pub node_handle: NodeHandle,
    pub monitoring_event_sender: MonitoringEventSender,
    /// The node's share chain PPLNS window, or `None` when the node does not
    /// pay from it; `/miner` reads it.
    pub pplns_window: Option<Arc<RwLock<PplnsWindow>>>,
    /// The port the node's Stratum V2 endpoint listens on, the only one
    /// miners connect to; the help page tells a miner to connect there.
    /// `None` for a node without SV2.
    pub sv2_port: Option<u16>,
    /// The authority public key the SV2 endpoint pins, or `None` without
    /// Noise keys; the help page prints `Not configured` then.
    pub sv2_pubkey: Option<String>,
    /// The pool operator's effective fee in basis points, `0` when the node
    /// charges none; `/network` serves it.
    pub node_fee_bp: u16,
    /// The node's effective donation in basis points (the parsed config's
    /// `donation`: unset becomes DEFAULT_BITCOIN_CASH_DONATION, 0 opts out
    /// and reads `0` here); `/network` serves it beside the fee.
    pub donation_bp: u16,
    /// What else the operator set for every miner; the Help page tells it.
    pub miner_terms: MinerTerms,
    pub out_of_band: Option<OutOfBandHandles>,
}

/// The API server, which listens from the node's first moment on.
///
/// [`Self::open`] binds the port and answers with the node's status alone
/// ([`starting`]), for as long as the node opens its store and waits for its
/// Bitcoin Cash node, which can take days. [`Self::serve_node`] then puts
/// the whole API in its place, on the same connections. Dropping the server
/// before that stops it.
pub struct ApiServer {
    config: ApiConfig,
    app_config: AppConfig,
    node_watch: NodeWatch,
    port: u16,
    /// What every listener answers with.
    routes: watch::Sender<Router>,
    /// Set, or dropped, to stop every listener.
    stop: watch::Sender<bool>,
}

impl ApiServer {
    /// Listen where `config` says and answer with the status of the node
    /// that `node_watch` tells of.
    ///
    /// `config.hostname` may be an IP literal or a hostname. A hostname is
    /// resolved and the server listens on every address it resolves to,
    /// all on the same port. Addresses that fail to bind are logged as
    /// warnings; opening fails only if no address could be bound.
    ///
    /// A listener that answers other computers with no login is logged as a
    /// warning off regtest (see `serves_other_hosts_without_login`); the
    /// server still starts.
    pub async fn open(
        config: ApiConfig,
        network: bitcoin::Network,
        cash_network: Option<BchShareNetwork>,
        node_watch: NodeWatch,
    ) -> Result<Self, io::Error> {
        config
            .validate_server_auth()
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        let app_config = AppConfig {
            network,
            cash_network,
            cors_allowed: config.cors_allowed,
        };
        let login = ApiLogin::new(config.auth_user.as_deref(), config.auth_token.as_deref());

        let listeners = TcpListenerSet::bind(&config.hostname, config.port, "API server").await?;
        let port = listeners.port();
        if !config.public_dashboard {
            warn_listeners_without_login(&listeners.local_addrs()?, login.is_set(), network);
        } else if !login.is_set() {
            info!(
                "This public node has no login, so its own routes, such as /metrics and /blocked_ips, \
                 answer nobody. To use them, set auth_user and auth_token in [api] (p2poolv2_cli \
                 gen-auth)"
            );
        }

        let routes = watch::Sender::new(starting::router(StartingNode {
            login,
            web: WebOptions::from(&config),
            app_config: app_config.clone(),
            node_watch: node_watch.clone(),
        }));
        let stop = watch::Sender::new(false);
        // Where the system sets no limit, as many as a node asks for elsewhere.
        let connection_limit = connection_limit(open_file_limit().unwrap_or(OPEN_FILES));
        info!("API server serves up to {connection_limit} connections at once");
        tokio::spawn(serve(
            listeners,
            newest_routes(routes.subscribe()),
            connection_limit,
            stop.subscribe(),
        ));
        Ok(Self {
            config,
            app_config,
            node_watch,
            port,
            routes,
            stop,
        })
    }

    /// The port every listener is on, also when the config asks for any
    /// (`port = 0`).
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Serve the whole API of `node`, which is up. Sending on (or dropping)
    /// the returned channel stops every listener.
    pub async fn serve_node(self, node: RunningNode) -> oneshot::Sender<()> {
        let app_state = Arc::new(AppState {
            app_config: self.app_config.clone(),
            chain_store_handle: node.chain_store_handle,
            metrics_handle: node.metrics_handle,
            tracker_handle: node.tracker_handle,
            node_handle: node.node_handle,
            monitoring_event_sender: node.monitoring_event_sender,
            auth_user: self.config.auth_user.clone(),
            auth_token: self.config.auth_token.clone(),
            sv2_port: node.sv2_port,
            sv2_pubkey: node.sv2_pubkey,
            node_fee_bp: node.node_fee_bp,
            donation_bp: node.donation_bp,
            miner_terms: node.miner_terms,
            pplns_window: node
                .pplns_window
                .map(|window| Arc::new(MinerWindowSource::new(window))),
            out_of_band: node.out_of_band.map(OutOfBand::from),
            store_reads: StoreReadLimit::new(MAX_CONCURRENT_STORE_READS, STORE_READ_WAIT),
            node_watch: self.node_watch,
        });

        // The dashboard's history, filled once a minute. The sampler holds it
        // weakly and is aborted when the server stops, so neither outlives it.
        let history = Arc::new(dashboard::history::HashrateHistory::default());
        // Load what the store kept across restarts before the sampler's first
        // tick: `interval` fires immediately, so anything queued after this
        // spawn could land behind the load and be overwritten. The load runs
        // off the async workers; a store failure only leaves the history empty,
        // which the sampler then fills as usual.
        let load_state = app_state.clone();
        let load_history = Arc::clone(&history);
        if let Err(error) = tokio::task::spawn_blocking(move || {
            dashboard::history::reload_persisted_blocking(&load_state, &load_history);
        })
        .await
        {
            warn!("Hashrate history load task failed: {error}");
        }
        let sampler = tokio::spawn(dashboard::history::run_sampler(
            app_state.clone(),
            Arc::downgrade(&history),
        ));
        let web = WebOptions::from(&self.config);
        if let Some(web_root) = &web.web_root {
            if web_root.join("index.html").is_file() {
                info!("Serving the frontend in {}", web_root.display());
            } else {
                warn!(
                    "web_root {} has no index.html; paths outside the API will be 404",
                    web_root.display()
                );
            }
        }
        let node_routes = build_router_with_history(app_state, self.app_config, history, web);
        self.routes.send_modify(|routes| *routes = node_routes);

        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let stop = self.stop;
        tokio::spawn(async move {
            let _ = shutdown_rx.await;
            info!("API server shutdown signal received");
            sampler.abort();
            stop.send_replace(true);
        });
        shutdown_tx
    }
}

/// A router that answers each request with the newest of `routes`, so the
/// listeners keep running while the node changes what they serve. What it
/// answers to a login stays out of shared caches.
fn newest_routes(routes: watch::Receiver<Router>) -> Router {
    Router::new()
        .fallback(move |request: Request| {
            let router = routes.borrow().clone();
            router.oneshot(request)
        })
        .layer(middleware::from_fn(keep_from_shared_caches))
}

/// Start the API server of a node that is up already, and return a shutdown
/// channel and the actual bound port: [`ApiServer::open`] and
/// [`ApiServer::serve_node`] in one, whose docs tell the parameters. The
/// node's status has only what these parts know.
#[allow(clippy::too_many_arguments)] // wiring constructor: each parameter is a distinct collaborator, a params struct would only move the list
pub async fn start_api_server(
    config: ApiConfig,
    chain_store_handle: ChainStoreHandle,
    metrics_handle: MetricsHandle,
    tracker_handle: Arc<JobTracker>,
    node_handle: NodeHandle,
    monitoring_event_sender: MonitoringEventSender,
    network: bitcoin::Network,
    cash_network: Option<BchShareNetwork>,
    pplns_window: Option<Arc<RwLock<PplnsWindow>>>,
    sv2_port: Option<u16>,
    sv2_pubkey: Option<String>,
    node_fee_bp: u16,
    donation_bp: u16,
    out_of_band: Option<OutOfBandHandles>,
) -> Result<(oneshot::Sender<()>, u16), std::io::Error> {
    let server = ApiServer::open(config, network, cash_network, NodeWatch::default()).await?;
    let port = server.port();
    let shutdown_tx = server
        .serve_node(RunningNode {
            chain_store_handle,
            metrics_handle,
            tracker_handle,
            node_handle,
            monitoring_event_sender,
            pplns_window,
            sv2_port,
            sv2_pubkey,
            node_fee_bp,
            donation_bp,
            miner_terms: MinerTerms::default(),
            out_of_band,
        })
        .await;
    Ok((shutdown_tx, port))
}

/// Whether the API of a node that is not public answers other computers on
/// `address` with no login, off regtest. `address` is not loopback (the
/// unspecified `0.0.0.0` and `::` listen on every interface), `has_login` is
/// false, and `network` is not regtest. With no login [`auth_middleware`] lets
/// every request through, so whoever reaches the port can use every route,
/// `/blocked_ips` (the node's P2P blocklist) included.
fn serves_other_hosts_without_login(
    address: IpAddr,
    has_login: bool,
    network: bitcoin::Network,
) -> bool {
    !address.is_loopback() && !has_login && network != bitcoin::Network::Regtest
}

/// Log a warning for each of the server's `local_addresses` that answers
/// other computers with no login (see [`serves_other_hosts_without_login`]).
/// `has_login` is whether both `auth_user` and `auth_token` are set, which is
/// what [`auth_middleware`] needs before it checks a request. The node still
/// starts: a firewall or a proxy with its own login may stand in front.
fn warn_listeners_without_login(
    local_addresses: &[SocketAddr],
    has_login: bool,
    network: bitcoin::Network,
) {
    for local_address in local_addresses {
        if serves_other_hosts_without_login(local_address.ip(), has_login, network) {
            warn!(
                "API server on {local_address} has no login: anyone who reaches it can use every \
                 route, including /blocked_ips, which puts the node's peers on its blocklist. Set \
                 auth_user and auth_token in [api] (p2poolv2_cli gen-auth), or set hostname = \
                 \"127.0.0.1\""
            );
        }
    }
}

async fn health_check() -> String {
    "OK".into()
}

/// Returns pool metrics in grafana exposition format
///
/// The exposition also includes parsed coinbase outputs for showing
/// the current coinbase payout distribution
/// How long `/metrics` waits for the node's P2P health snapshot. The node
/// answers from its event loop, which never blocks, so this only trips if the
/// node has stopped; the scrape then omits the P2P series rather than hang.
const P2P_HEALTH_TIMEOUT: Duration = Duration::from_secs(1);

/// Maximum number of individual blocks in a Prometheus scrape: the newest
/// found ones, and as many orphaned ones.
const MAX_FOUND_BLOCK_METRICS: usize = 100;

async fn metrics(State(state): State<Arc<AppState>>) -> String {
    //  Get base metrics
    let mut pool_metrics = state.metrics_handle.get_metrics().await;
    // The metrics actor never writes the pool difficulty; the live value is
    // the newest prepared notify's target, read here at scrape time so the
    // gauge is not stuck at 0. `None` until the first notify is built.
    if let Some(pool_difficulty) = state.tracker_handle.get_pool_difficulty() {
        pool_metrics.pool_difficulty = pool_difficulty;
    }
    let mut exposition = pool_metrics.get_exposition();

    if let Some(coinbase_distribution) = parse_coinbase::get_distribution(
        &state.tracker_handle,
        state.app_config.network,
        state.app_config.cash_network,
    ) {
        exposition.push_str("# HELP coinbase_rewards_distribution Current coinbase rewards distribution between users\n");
        exposition.push_str(&coinbase_distribution);
    }

    if let Some(network_difficulty) = state.tracker_handle.get_network_difficulty() {
        exposition.push_str(
            "# HELP network_difficulty Current difficulty of the chain being mined, from the node\n",
        );
        exposition.push_str("# TYPE network_difficulty gauge\n");
        exposition.push_str(&format!("network_difficulty {network_difficulty}\n"));
    }

    //* Every store-backed series comes from one gated read on a blocking
    //* thread. When the API is at its read limit the scrape still answers,
    //* without these series, like the P2P health timeout below.
    //* Count every key for the lifetime counter, but decode only the
    //* most recent blocks for the individual gauges.
    let chain_store_handle = state.chain_store_handle.clone();
    let network = state.app_config.network;
    let cash_network = state.app_config.cash_network;
    let store_series = run_store_read(&state.store_reads, move || {
        let total_work = chain_store_handle
            .is_current()
            .then(|| chain_store_handle.get_total_work());
        let found_blocks = chain_store_handle
            .get_latest_found_blocks(MAX_FOUND_BLOCK_METRICS, usize::MAX)
            .map(|blocks| {
                let found_blocks = spell_finders(blocks.found_blocks, cash_network);
                found_blocks_exposition(&found_blocks, blocks.counted, network)
            });
        let orphaned_blocks =
            chain_store_handle
                .get_orphaned_found_blocks()
                .map(|orphaned_blocks| {
                    orphaned_blocks_exposition(
                        &spell_finders(orphaned_blocks, cash_network),
                        network,
                    )
                });
        let tip = chain_store_handle.get_chain_tip_header();
        Ok((total_work, found_blocks, orphaned_blocks, tip))
    })
    .await;

    match store_series {
        Ok((total_work, found_blocks, orphaned_blocks, tip)) => {
            // Cumulative confirmed sharechain work at the tip. Read live from the store
            // so it is reorg- and restart-safe (it always reflects the canonical
            // confirmed chain). Pool hashrate on Grafana is rate(sharechain_work_total),
            // since chain work is measured in expected hashes.
            //
            // Only emitted while the chain is current. During sync the confirmed tip
            // advances by the whole backlog in a short wall-clock window, which would
            // make rate() report replay speed as an inflated hashrate. Suppressing the
            // sample during sync leaves a gap instead; Prometheus staleness then keeps
            // rate() from bridging the sync jump when work resumes.
            match total_work {
                Some(Ok(total_work)) => {
                    exposition.push_str(
                        "# HELP sharechain_work_total Cumulative confirmed sharechain work in expected hashes; pool hashrate is rate() of this\n",
                    );
                    exposition.push_str("# TYPE sharechain_work_total counter\n");
                    exposition.push_str(&format!(
                        "sharechain_work_total {}\n",
                        work_to_f64(total_work)
                    ));
                }
                Some(Err(error)) => warn!("Failed to read total work for /metrics: {error}"),
                None => {}
            }

            // Found bitcoin blocks are read live from the store, where they are
            // recorded on confirmation. Not gated on is_current: the list is derived
            // from the share chain and timestamped with bitcoin header times, so it is
            // correct during sync and the same on every node.
            match found_blocks {
                Ok(found_blocks_series) => exposition.push_str(&found_blocks_series),
                Err(error) => warn!("Failed to read found blocks for /metrics: {error}"),
            }
            match orphaned_blocks {
                Ok(orphaned_blocks_series) => exposition.push_str(&orphaned_blocks_series),
                Err(error) => warn!("Failed to read orphaned blocks for /metrics: {error}"),
            }
            match tip {
                Ok(tip) => exposition.push_str(&tip_weak_ratio_and_band_cap_exposition(&tip)),
                Err(error) => {
                    debug!("No share chain tip for the weak ratio and band cap: {error}")
                }
            }
        }
        Err(error) => warn!("Skipped store-backed series for /metrics: {error}"),
    }

    match tokio::time::timeout(P2P_HEALTH_TIMEOUT, state.node_handle.get_p2p_health()).await {
        Ok(Ok(p2p_health)) => exposition.push_str(&p2p_health.exposition()),
        Ok(Err(error)) => warn!("Failed to read P2P health for /metrics: {error}"),
        Err(_) => warn!("Timed out reading P2P health for /metrics"),
    }

    match read_status(&state, false).await {
        Ok(status) => exposition.push_str(&status.exposition()),
        Err(error) => warn!("Skipped the node's checks for /metrics: {error}"),
    }

    if let Some(weak_pool_stats) = state.node_handle.weak_pool_stats() {
        exposition.push_str(&weak_pool_stats.exposition());
    }

    if state.app_config.cash_network.is_some() {
        exposition.push_str(&unknown_pool_blocks::format_exposition(
            &unknown_pool_blocks::current(),
        ));
    }

    exposition
}

/// Exposition for the weak ratio `R` and the band cap `C` of the confirmed
/// tip share, each as a multiple of the share chain's minimum: the weak
/// target is the minimum times `R`, and a share may be up to `C` times harder
/// than the minimum. Empty for a tip without the band, a Bitcoin share.
fn tip_weak_ratio_and_band_cap_exposition(tip: &ShareHeader) -> String {
    if !tip.carries_band() {
        return String::new();
    }
    let mut output = String::with_capacity(512);
    output.push_str(
        "# HELP sharechain_weak_ratio Weak ratio R of the confirmed tip share: its weak target over its minimum\n",
    );
    output.push_str("# TYPE sharechain_weak_ratio gauge\n");
    output.push_str(&format!(
        "sharechain_weak_ratio {}\n",
        f64::from(tip.weak_ratio) / f64::from(WEAK_RATIO_UNIT)
    ));
    output.push_str(
        "# HELP sharechain_band_cap Band cap C of the confirmed tip share: how many times harder than the minimum a share may be\n",
    );
    output.push_str("# TYPE sharechain_band_cap gauge\n");
    output.push_str(&format!(
        "sharechain_band_cap {}\n",
        f64::from(tip.band_cap) / f64::from(BAND_CAP_UNIT)
    ));
    output
}

/// `blocks` with the payout address of each one's finder spelled for the chain
/// this node mines, as the workers' series and the pages spell it. The store
/// keeps it in Bitcoin's spelling.
fn spell_finders(
    mut blocks: Vec<FoundBlock>,
    cash_network: Option<BchShareNetwork>,
) -> Vec<FoundBlock> {
    for block in &mut blocks {
        block.miner_bitcoin_address =
            dashboard::payout_address_display(cash_network, &block.miner_bitcoin_address);
    }
    blocks
}

/// Exposition for the bitcoin blocks found by the pool. The store
/// returns the newest blocks first. Emit them in ascending height order.
///
/// Emits a counter of all found blocks and one gauge per supplied block, set to
/// its bitcoin header time and labeled with blockhash, height, miner and the
/// bitcoin network so Grafana can list the blocks and link each to the block
/// explorer for that network. The network label uses bitcoin core's names
/// (main, testnet4, signet, regtest). The counter only falls when a block
/// leaves BCHN's best chain: it then moves to [`orphaned_blocks_exposition`].
///
/// A supplied block with an effort also gets a
/// `found_block_effort` line: the work since the previous find over the
/// difficulty of the header that claimed it, a ratio of about 1.0 at the
/// expected effort so Grafana multiplies by 100 for a percent. A block
/// without one emits no line at all rather than a
/// zero that would read as no effort spent.
fn found_blocks_exposition(
    found_blocks: &[FoundBlock],
    total: usize,
    network: bitcoin::Network,
) -> String {
    let mut output = String::with_capacity(256 + found_blocks.len() * 256);
    output.push_str("# HELP found_blocks_total Total number of blocks found by the pool\n");
    output.push_str("# TYPE found_blocks_total counter\n");
    output.push_str(&format!("found_blocks_total {total}\n"));
    output.push_str(
        "# HELP found_block_time_seconds Header time of a block found by the pool, labeled with blockhash, height, miner (payout address) and network\n",
    );
    output.push_str("# TYPE found_block_time_seconds gauge\n");
    output.push_str(
        "# HELP found_block_effort Pool work since the previous found block over the network difficulty of the header that claimed it, labeled like found_block_time_seconds; a block without a known effort emits no line\n",
    );
    output.push_str("# TYPE found_block_effort gauge\n");
    let network_name = network.to_core_arg();
    for found_block in found_blocks.iter().rev() {
        output.push_str(&format!(
            "found_block_time_seconds{{blockhash=\"{}\",height=\"{}\",miner=\"{}\",network=\"{}\"}} {}\n",
            found_block.bitcoin_blockhash,
            found_block.bitcoin_height,
            escape_label_value(&found_block.miner_bitcoin_address),
            network_name,
            found_block.bitcoin_time
        ));
        if let Some(snapshot) = found_block.effort
            && let Some(difficulty) = snapshot.network_difficulty
            && difficulty > 0.0
        {
            output.push_str(&format!(
                "found_block_effort{{blockhash=\"{}\",height=\"{}\",miner=\"{}\",network=\"{}\"}} {}\n",
                found_block.bitcoin_blockhash,
                found_block.bitcoin_height,
                escape_label_value(&found_block.miner_bitcoin_address),
                network_name,
                snapshot.work / difficulty
            ));
        }
    }
    output
}

/// Exposition for the pool blocks BCHN accepted that a Bitcoin Cash
/// reorganisation later took out of its best chain, lowest height first: a
/// count of them all, and for the [`MAX_FOUND_BLOCK_METRICS`] highest one
/// gauge line each, set to its header time and labeled like
/// `found_block_time_seconds`. The count over the count plus
/// `found_blocks_total` is the pool's orphan rate. A block BCHN reorganises
/// back to leaves this list and is found again.
fn orphaned_blocks_exposition(orphaned_blocks: &[FoundBlock], network: bitcoin::Network) -> String {
    let oldest_listed = orphaned_blocks
        .len()
        .saturating_sub(MAX_FOUND_BLOCK_METRICS);
    let listed_blocks = &orphaned_blocks[oldest_listed..];
    let mut output = String::with_capacity(256 + listed_blocks.len() * 192);
    output.push_str(
        "# HELP orphaned_blocks_total Blocks found by the pool that BCHN accepted and a reorganisation took out of its best chain\n",
    );
    output.push_str("# TYPE orphaned_blocks_total counter\n");
    output.push_str(&format!(
        "orphaned_blocks_total {}\n",
        orphaned_blocks.len()
    ));
    output.push_str(
        "# HELP orphaned_block_time_seconds Header time of an orphaned pool block, labeled with blockhash, height, miner (payout address) and network\n",
    );
    output.push_str("# TYPE orphaned_block_time_seconds gauge\n");
    let network_name = network.to_core_arg();
    for orphaned_block in listed_blocks {
        output.push_str(&format!(
            "orphaned_block_time_seconds{{blockhash=\"{}\",height=\"{}\",miner=\"{}\",network=\"{}\"}} {}\n",
            orphaned_block.bitcoin_blockhash,
            orphaned_block.bitcoin_height,
            escape_label_value(&orphaned_block.miner_bitcoin_address),
            network_name,
            orphaned_block.bitcoin_time
        ));
    }
    output
}

/// Convert 256-bit chain work to an f64 for Prometheus exposition. Lossy in the
/// low bits but monotonic, which is all rate() needs for a hashrate.
fn work_to_f64(work: bitcoin::Work) -> f64 {
    work.to_le_bytes()
        .iter()
        .rev()
        .fold(0.0_f64, |acc, &byte| acc * 256.0 + byte as f64)
}

/// Response type for the /peers endpoint.
///
use p2poolv2_lib::node::connection_tracker::PeerInfoResponse;

/// Returns enriched info for all connected peers including IP, direction,
/// connection duration, the p2pool version Identify reported and the latest
/// ping round trip. Anyone but the operator ([`is_operator`]) gets each
/// peer without its IP and multiaddr ([`hide_peer_addresses`]).
async fn peers(
    State(state): State<Arc<AppState>>,
    Extension(web): Extension<WebOptions>,
    headers: HeaderMap,
) -> Result<Json<Vec<PeerInfoResponse>>, ApiError> {
    let mut peer_infos = state
        .node_handle
        .get_peer_infos()
        .await
        .map_err(|error| ApiError::ServerError(format!("Failed to get peer infos: {error}")))?;
    if !is_operator(&state, &web, &headers) {
        hide_peer_addresses(&mut peer_infos);
    }
    Ok(Json(peer_infos))
}

/// Blank each peer's IP address and multiaddr, which carries its port,
/// keeping its peer ID, direction, connection age, version and latency.
/// `ip` becomes `None` and `address` empty, the shape a client already reads
/// for a peer whose address is unknown, so `/peers` keeps its schema and the
/// dashboards print their dash.
pub(crate) fn hide_peer_addresses(peers: &mut [PeerInfoResponse]) {
    for peer in peers {
        peer.ip = None;
        peer.address.clear();
    }
}

/// Request body for block/unblock IP endpoints.
#[derive(Deserialize)]
struct BlockIpRequest {
    ip: String,
}

/// List all blocked IPs.
async fn get_blocked_ips(
    State(state): State<Arc<AppState>>,
) -> Result<Json<Vec<String>>, ApiError> {
    let ips =
        state.node_handle.get_blocked_ips().await.map_err(|error| {
            ApiError::ServerError(format!("Failed to get blocked IPs: {error}"))
        })?;
    let ip_strings: Vec<String> = ips.iter().map(|ip| ip.to_string()).collect();
    Ok(Json(ip_strings))
}

/// Add an IP to the runtime blocklist.
async fn block_ip(
    State(state): State<Arc<AppState>>,
    Json(body): Json<BlockIpRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let ip: std::net::IpAddr = body
        .ip
        .parse()
        .map_err(|error| ApiError::BadRequest(format!("Invalid IP address: {error}")))?;
    state
        .node_handle
        .block_ip(ip)
        .await
        .map_err(|error| ApiError::ServerError(format!("Failed to block IP: {error}")))?;
    Ok(Json(serde_json::json!({"blocked": body.ip})))
}

/// Remove an IP from the runtime blocklist.
async fn unblock_ip(
    State(state): State<Arc<AppState>>,
    Json(body): Json<BlockIpRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let ip: std::net::IpAddr = body
        .ip
        .parse()
        .map_err(|error| ApiError::BadRequest(format!("Invalid IP address: {error}")))?;
    state
        .node_handle
        .unblock_ip(ip)
        .await
        .map_err(|error| ApiError::ServerError(format!("Failed to unblock IP: {error}")))?;
    Ok(Json(serde_json::json!({"unblocked": body.ip})))
}

/// The Unix seconds of the RFC 3339 `time` given for the query parameter
/// `name`. A time before 1970 is refused: it has no unsigned seconds.
fn query_seconds(name: &str, time: &str) -> Result<u64, ApiError> {
    let time = OffsetDateTime::parse(time, &Rfc3339)
        .map_err(|_| ApiError::BadRequest(format!("Invalid {name} format, expected RFC 3339")))?;
    u64::try_from(time.unix_timestamp())
        .map_err(|_| ApiError::BadRequest(format!("{name} must not be before 1970")))
}

/// Returns PPLNS shares with optional time filtering and limit.
///
/// Reads the store on a blocking thread and answers 503 when the API
/// is at its store read limit.
async fn pplns_shares(
    State(state): State<Arc<AppState>>,
    Query(query): Query<PplnsQuery>,
) -> Result<Response, ApiError> {
    let limit = query.limit.unwrap_or(100);

    if !(1..=endpoints::MAX_NUM_SHARES_IN_RESPONSE).contains(&limit) {
        return Err(ApiError::BadRequest(format!(
            "limit must be between 1 and {}, got {limit}",
            endpoints::MAX_NUM_SHARES_IN_RESPONSE
        )));
    }

    // Convert ISO 8601 strings to Unix timestamps
    let start_time = match query.start_time.as_ref() {
        Some(time) => query_seconds("start_time", time)?,
        None => 0,
    };

    let end_time = match query.end_time.as_ref() {
        Some(time) => query_seconds("end_time", time)?,
        None => {
            // Default to current time
            let now = OffsetDateTime::now_utc();
            now.unix_timestamp() as u64
        }
    };

    if end_time < start_time {
        return Err(ApiError::BadRequest(
            "end_time must not be before start_time".into(),
        ));
    }

    let chain_store_handle = state.chain_store_handle.clone();
    run_store_read_json(&state.store_reads, move || {
        Ok(chain_store_handle.get_pplns_shares_filtered(
            Some(limit as usize),
            Some(start_time),
            Some(end_time),
        ))
    })
    .await
}

#[cfg(test)]
mod tests;
