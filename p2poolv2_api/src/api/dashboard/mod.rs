// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The node's web dashboard, rendered in Rust.
//!
//! Pages are HTML built on the server from the same store, PPLNS window and
//! metrics the JSON API reads, so the dashboard and the API cannot disagree.
//! The design is CashDragon0's (PR #8); its stylesheets, font and logo are
//! compiled into the binary ([`assets`]). The browser runs no script: pages
//! link to each other, search is a plain form, and long tables have pages.
//! The routes sit behind the API's authentication unless
//! `[api] public_dashboard` opens them: a node with `auth_user` set answers
//! a 401 that already carried credentials with a Basic challenge, which
//! browsers turn into their own login prompt. The operator's form of
//! [`out_of_band`] always sits behind it, and gets the challenge on a first
//! visit too; the visitors of a public node have one of their own there.

pub(crate) mod assets;
pub(crate) mod chart;
mod donut;
pub(crate) mod give_shares;
pub(crate) mod history;
pub(crate) mod miner_settings;
pub(crate) mod out_of_band;
pub(crate) mod page_headers;
pub(crate) mod pages;
mod payments;
pub(crate) mod reload;
pub(crate) mod share_series_cache;
#[cfg(test)]
mod style_guard;

use crate::api::auth::is_operator;
use crate::api::block_effort::{EffortAverages, shown_effort};
use crate::api::endpoints::MAX_NUM_SHARES_IN_RESPONSE;
use crate::api::endpoints::found_blocks::count_tags;
use crate::api::endpoints::miner::{miner_report, payouts_report};
use crate::api::endpoints::share::build_share_output;
use crate::api::error::ApiError;
use crate::api::found_block_cache::{CoinbaseTagCache, FoundBlockCache};
use crate::api::node_status::{ShareChainFacts, running_status};
use crate::api::server::{AppConfig, AppState, WebOptions, hide_peer_addresses};
use crate::api::store_read::run_store_read;
use axum::extract::rejection::FormRejection;
use axum::extract::{DefaultBodyLimit, Form, Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, Uri, header};
use axum::middleware::map_response;
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::get;
use axum::{Extension, Router};
use bitcoin::{BlockHash, Target};
use chart::ChartBlock;
use history::{HashrateHistory, Sample, pool_hashrate};
use maud::Html as MaudHtml;
use miner_settings::Choices;
use out_of_band::refuse_other_site;
use p2poolv2_chart::{Distribution, NetworkBlocks, block_distribution};
use p2poolv2_lib::accounting::stats::metrics::{NodeRates, PoolMetrics, SUBMISSION_WINDOW_SECS};
use p2poolv2_lib::accounting::stats::user::User;
use p2poolv2_lib::address::bch_share::BchShareNetwork;
use p2poolv2_lib::address_display::ShareInfoDisplay;
use p2poolv2_lib::address_display::payout_address_string;
use p2poolv2_lib::config::PayoutAddress;
use p2poolv2_lib::node::trusted_share::{ShareToCopy, set_current_warning, status_from_store};
use p2poolv2_lib::shares::chain::chain_store_handle::ChainStoreHandle;
use p2poolv2_lib::store::found_block::FoundBlock;
use p2poolv2_lib::store::writer::StoreError;
use page_headers::add_page_headers;
use pages::{
    BlockView, BlocksView, ChartWindow, FoundBlockRow, HELP, MinerRow, MinerView, MinersView,
    Overview, PAGE_SIZE, Paging, PeersView, ShareRow, ShareView, SharesView, Site, WorkerRow,
};
use payments::{BlockPayments, newest_payments};
use reload::Loading;
use serde::Deserialize;
use share_series_cache::ShareSeriesCache;
use std::str::FromStr;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tower_http::csrf::CsrfLayer;

/// Found blocks the overview lists; the blocks page has them all.
const RECENT_BLOCKS: usize = 5;

/// Confirmed share heights the overview's Recent shares panel lists; the
/// shares page has them all, [`pages::PAGE_SIZE`] per page.
const OVERVIEW_SHARES: usize = 5;

/// Rows the overview's Recent shares table always renders: the page is
/// truncated to this count so the panel keeps the same size on every
/// refresh, whatever uncles the window carries.
const OVERVIEW_ROWS: usize = 5;

/// Peers the overview's Peers panel lists; the peers page has them all.
const OVERVIEW_PEERS: usize = 5;

/// What search engines may read of a public node: its front page and its help.
/// Not the miners' pages, which put an address, its income and the names of its
/// machines side by side, and not the chart, whose links never end.
const ROBOTS: &str = "User-agent: *
Allow: /$
Allow: /dashboard$
Allow: /dashboard/help$
Allow: /dashboard/assets/
Disallow: /
";

/// Largest form of the settings builder: its five text fields, filled to the
/// brim and percent-encoded, take under 2,000 bytes.
const MAX_SETTINGS_FORM_BYTES: usize = 4096;

/// What the dashboard handlers share: the API's state, the history its
/// sampler fills, the sharechain tab's cached shares and what is kept of the
/// pool's blocks between requests.
pub(crate) struct DashboardState {
    pub(crate) app: Arc<AppState>,
    pub(crate) history: Arc<HashrateHistory>,
    pub(crate) share_series: Arc<ShareSeriesCache>,
    pub(crate) found_blocks: Arc<FoundBlockCache>,
}

/// The dashboard's routes, ready to merge into the API's share chain
/// routes. The pages that open with the node's login are not among them:
/// [`login_routes`] carries those to the authenticated side instead.
pub(crate) fn router(
    app: Arc<AppState>,
    history: Arc<HashrateHistory>,
    share_series: Arc<ShareSeriesCache>,
    found_blocks: Arc<FoundBlockCache>,
) -> Router<Arc<AppState>> {
    Router::new()
        .route("/robots.txt", get(|| async { ROBOTS }))
        .route("/dashboard", get(overview))
        .route("/dashboard/shares", get(shares))
        .route("/dashboard/peers", get(peers))
        .route("/dashboard/blocks", get(blocks))
        .route("/dashboard/block/{hash}", get(block))
        .route("/dashboard/miners", get(miners))
        .route("/dashboard/miner", get(miner))
        .route("/dashboard/payouts", get(payouts))
        .route("/dashboard/share/{hash}", get(share))
        .route("/dashboard/search", get(search))
        .route("/dashboard/assets/{name}", get(assets::serve))
        .route("/dashboard/", get(no_page))
        .route("/dashboard/{*rest}", get(no_page))
        .route(
            "/dashboard/signin",
            get(|| async { Redirect::to("/signin") }),
        )
        .merge(help_route())
        .merge(out_of_band::visit::page_route())
        .merge(out_of_band::login::connect_route())
        .merge(give_shares::page_route())
        .layer(map_response(add_page_headers))
        .with_state(Arc::new(DashboardState {
            app,
            history,
            share_series,
            found_blocks,
        }))
}

/// The Help page and the form of its settings builder. The form changes
/// nothing on this node, but its answer is a page of this node with a payout
/// address in it. Another site could fill the form in with its own address, so
/// only a form sent from this node's page is answered.
fn help_route() -> Router<Arc<DashboardState>> {
    Router::new()
        .route(HELP, get(help).post(help_with_settings))
        .layer(DefaultBodyLimit::max(MAX_SETTINGS_FORM_BYTES))
        .layer(CsrfLayer::new().with_rejection_response(refuse_other_site))
}

/// The pages the API joins to its authenticated routes, so that they open
/// with the node's login: the Admin button's `/signin` landing page (at `/`
/// so browsers scope cached Basic credentials to the whole site, including
/// `/dashboard` and `/metrics`) and the form of [`out_of_band`].
pub(crate) fn login_routes(
    app: Arc<AppState>,
    history: Arc<HashrateHistory>,
    share_series: Arc<ShareSeriesCache>,
    found_blocks: Arc<FoundBlockCache>,
) -> Router<Arc<AppState>> {
    Router::new()
        .route("/signin", get(signin))
        .merge(out_of_band::form_route())
        .layer(map_response(add_page_headers))
        .with_state(Arc::new(DashboardState {
            app,
            history,
            share_series,
            found_blocks,
        }))
}

/// How the dashboard names the chain this node mines, in full and in the
/// header badge. `/network` serves the same value as JSON.
pub(crate) fn site(state: &AppState) -> Site {
    Site {
        auth: state.auth_user.is_some() && state.auth_token.is_some(),
        sv2_port: state.sv2_port,
        sv2_pubkey: state.sv2_pubkey.clone(),
        node_fee_bp: state.node_fee_bp,
        donation_bp: state.donation_bp,
        miner_terms: state.miner_terms.clone(),
        connects_wallets: state.out_of_band.is_some(),
        ..starting_site(&state.app_config)
    }
}

/// [`site`] for a node that is still starting: the chain, and nothing yet of
/// what the pool offers.
pub(crate) fn starting_site(app_config: &AppConfig) -> Site {
    let (network, badge) = match app_config.cash_network {
        Some(BchShareNetwork::Mainnet) => ("Bitcoin Cash mainnet".to_string(), "mainnet"),
        Some(BchShareNetwork::Chipnet) => ("Bitcoin Cash chipnet".to_string(), "chipnet"),
        Some(BchShareNetwork::Regtest) => ("Bitcoin Cash regtest".to_string(), "regtest"),
        Some(BchShareNetwork::Scalenet) => ("Bitcoin Cash scalenet".to_string(), "scalenet"),
        None => (format!("Bitcoin {}", app_config.network), "bitcoin"),
    };
    Site {
        network,
        badge: badge.to_string(),
        ..Site::default()
    }
}

pub(crate) fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default()
}

fn html(markup: MaudHtml) -> Response {
    Html(markup.into_string()).into_response()
}

/// Send the browser to the status page of the WizardConnect session `token`.
fn wizard_redirect(token: &str) -> Response {
    Redirect::to(&format!("/dashboard/transaction/wizard/{token}")).into_response()
}

/// Send the browser to a connector status page path.
fn connector_redirect(path: &str) -> Response {
    Redirect::to(path).into_response()
}

/// Run a synchronous store read on a blocking thread, in one of the read
/// slots the dashboard shares with the REST API ([`run_store_read`]).
async fn read_store<T: Send + 'static>(
    state: &Arc<AppState>,
    read: impl FnOnce(&AppState) -> T + Send + 'static,
) -> Result<T, ApiError> {
    let reader = Arc::clone(state);
    run_store_read(&state.store_reads, move || Ok(read(&reader))).await
}

/// Whether the newest share this node has is old, and with it what the pages
/// work out from the share chain.
async fn is_share_chain_old(state: &Arc<AppState>) -> bool {
    read_store(state, |state| !state.chain_store_handle.is_current())
        .await
        .inspect_err(|error| tracing::warn!("Cannot read the age of the share chain: {error:?}"))
        .unwrap_or_default()
}

/// Any address among the dashboard's that has no page. One that ends in a slash
/// leads to the page without it, unless it has letters no header can hold.
async fn no_page(State(dashboard): State<Arc<DashboardState>>, uri: Uri) -> Response {
    let path = uri.path();
    let page = path.trim_end_matches('/');
    let query = uri.query().map(|query| format!("?{query}"));
    let address = format!("{page}{}", query.unwrap_or_default());
    if page.len() < path.len() && HeaderValue::from_str(&address).is_ok() {
        return Redirect::to(&address).into_response();
    }
    error_page(
        &dashboard.app,
        ApiError::NotFound("There is no page at this address.".to_string()),
    )
}

/// An error as a dashboard page with the matching status. A 503 says when
/// to ask again, as the REST API's does.
///
/// The words of `error` repeat nothing that came with the request but a hash or
/// a number: anybody can make a link, and its text would stand here as if this
/// node said it.
fn error_page(state: &AppState, error: ApiError) -> Response {
    reloading_error_page(state, error, &Loading::default())
}

/// [`error_page`] in place of a page that reloads itself: it reloads as that
/// one does, so one busy moment does not end the reloading.
fn reloading_error_page(state: &AppState, error: ApiError, loading: &Loading) -> Response {
    error.answer(|message| html(pages::error(&site(state), message, loading)))
}

/// A `?page=` query, counted from 1, and the `?auto=` toggle of a page that
/// shows what is new, plus the overview's `?range=` chart window, `?chart=`
/// chart tab and the series toggles
/// (`?pool=`/`?node=`/`?network`/`?blocks` for the hashrate tab,
/// `?height=`/`?dmin=`/`?dmax=`/`?uncles=`/`?weak=` for the sharechain,
/// `?miners=`/`?workers=` for the sharechain's opt-in count lines)
/// (a series is hidden when its parameter is `0`; the network series is
/// opt-in and shows only for `network=1`, as are miners and workers).
#[derive(Deserialize)]
struct PageQuery {
    page: Option<usize>,
    auto: Option<String>,
    range: Option<String>,
    until: Option<String>,
    chart: Option<String>,
    pool: Option<String>,
    node: Option<String>,
    network: Option<String>,
    blocks: Option<String>,
    height: Option<String>,
    dmin: Option<String>,
    dmax: Option<String>,
    uncles: Option<String>,
    weak: Option<String>,
    miners: Option<String>,
    workers: Option<String>,
}

/// One page of the confirmed share chain, newest first, each share followed
/// by the uncles it includes, with the tip height. `window` is how many
/// heights a page spans: [`OVERVIEW_SHARES`] for the overview's Recent
/// shares, `pages::PAGE_SIZE` for the shares page. `row_limit` caps the
/// rows the page may render: the overview passes [`OVERVIEW_ROWS`] so its
/// table keeps the same size on every refresh, the shares page passes
/// `None` for the window's full detail. Truncation drops oldest content
/// only, so a share row still sits directly above its uncles.
fn share_page(
    state: &AppState,
    page: Option<usize>,
    window: usize,
    row_limit: Option<usize>,
) -> (Option<u32>, Paging, Vec<ShareRow>) {
    let Ok(Some(tip)) = state.chain_store_handle.get_tip_height() else {
        return (None, Paging::of(None, 0), Vec::new());
    };
    let paging = Paging::of(page, tip as usize + 1);
    let skipped = u32::try_from((paging.page - 1) * window).unwrap_or(u32::MAX);
    let newest = tip.saturating_sub(skipped);
    let span = u32::try_from(window.saturating_sub(1)).unwrap_or(u32::MAX);
    let oldest = newest.saturating_sub(span);
    let shares = state
        .chain_store_handle
        .store_handle()
        .store()
        .query_shares(oldest, newest)
        .unwrap_or_default();
    let mut hashes = Vec::with_capacity(shares.len());
    for share in &shares {
        hashes.push(share.blockhash);
        hashes.extend(share.uncles.iter().map(|uncle| uncle.blockhash));
    }
    let found_blocks = state
        .chain_store_handle
        .get_accepted_found_block_share_hashes(&hashes)
        .unwrap_or_default();
    let mut rows = Vec::with_capacity(hashes.len());
    for share in shares.iter() {
        let display = ShareInfoDisplay::from_share_info(
            share,
            Some(state.app_config.network),
            state.app_config.cash_network,
        );
        rows.push(ShareRow {
            height: Some(share.height),
            blockhash: share.blockhash.to_string(),
            time: share.timestamp,
            payout_address: display.miner_bitcoin_address,
            share_address: display.miner_address,
            difficulty: Some(Target::from_compact(share.bits).difficulty_float()),
            is_uncle: false,
            is_block: found_blocks.contains(&share.blockhash),
            weak_count: display.weak_count,
        });
        for uncle in display.uncles {
            rows.push(ShareRow {
                height: uncle.height,
                blockhash: uncle.blockhash.to_string(),
                time: uncle.timestamp,
                payout_address: uncle.miner_bitcoin_address,
                share_address: uncle.miner_address,
                difficulty: None,
                is_uncle: true,
                is_block: found_blocks.contains(&uncle.blockhash),
                // An uncle never carries weak shares.
                weak_count: 0,
            });
        }
    }
    if let Some(limit) = row_limit {
        rows.truncate(limit);
    }
    (Some(tip), paging, rows)
}

/// Max shares the sharechain tab loads from the store: a safety ceiling,
/// sized from the chain itself rather than a fixture. Full retention (30
/// days) at the ideal 10 s share interval is ~260,000 shares, so 300,000
/// covers every window the API allows with margin, while the time stop
/// below ends the walk at window + trailing hour on any chain at or above
/// the ideal interval.
const SHARE_SERIES_MAX: u32 = 300_000;

/// What ended a [`share_series`] walk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WalkEnd {
    /// The oldest share read reaches back past the window and its trailing
    /// hour.
    Window,
    /// The walk read the whole chain, down to genesis.
    Genesis,
    /// The walk filled [`SHARE_SERIES_MAX`].
    Ceiling,
    /// A store read failed or missed a height; the shares stop where it
    /// did.
    Failed,
}

/// One share as the sharechain tab needs it: time, height, difficulty,
/// the timestamps of its uncles (for counting uncle lines) and its weak
/// count. Sorted oldest first.
#[derive(Clone)]
pub(crate) struct ShareSeriesItem {
    pub(crate) time: u32,
    pub(crate) height: u32,
    pub(crate) difficulty: f64,
    pub(crate) uncle_times: Vec<u32>,
    pub(crate) weak_count: u16,
}

/// Shares behind the Sharechain tab, oldest first: pages backwards from
/// `tip` through the source's pages until the oldest share reaches back past
/// the given window plus the trailing hour the difficulty / uncle / weak
/// windows need (or the chain runs out / the max count fills / a read
/// fails). Also says which of those ended the walk. The dashboard reads
/// shares through [`ShareSeriesCache`], which calls this only to build or
/// widen its copy.
pub(crate) fn share_series(
    source: &dyn SeriesSource,
    tip: u32,
    window_secs: u64,
) -> (Vec<ShareSeriesItem>, WalkEnd) {
    let mut end = WalkEnd::Window;
    let mut collected: Vec<ShareSeriesItem> = Vec::with_capacity(200);
    // Page backwards: each loop steps down by up to PAGE_HEIGHT_STEP
    // heights, requesting shares through query_shares.
    const PAGE_HEIGHT_STEP: u32 = 100;
    // The newest share the walk has seen so far: the tip's time, frozen at
    // the first batch. The stop below measures every batch against this
    // tip, not against its own newest share -- a single batch spans only
    // PAGE_HEIGHT_STEP heights (~1,000 s at the ideal 10 s interval), so a
    // batch-relative comparison would never reach window + 3600 s and the
    // walk would run to the count ceiling instead.
    let mut newest_seen: Option<u64> = None;
    let mut hi = tip;
    loop {
        let lo = hi.saturating_sub(PAGE_HEIGHT_STEP - 1);
        // The confirmed chain has a share at every height up to the tip,
        // so a page short of one is a failed read: the store's range scan
        // stops quietly at an iterator error.
        let shares = match source.page(lo, hi) {
            Some(shares) if shares.len() == (hi - lo + 1) as usize => shares,
            _ => {
                end = WalkEnd::Failed;
                break;
            }
        };
        let newest_time = *newest_seen
            .get_or_insert_with(|| u64::from(shares.iter().map(|s| s.time).max().unwrap_or(0)));
        collected.extend(shares.iter().cloned());
        // Stop when the oldest collected share is at least window+3600s
        // before the newest one we have seen so far, or the count fills.
        if collected.len() as u32 >= SHARE_SERIES_MAX {
            end = WalkEnd::Ceiling;
            break;
        }
        let oldest_in_batch = shares.iter().map(|s| s.time).min().unwrap_or(0);
        if newest_time.saturating_sub(u64::from(oldest_in_batch)) > window_secs + 3600 {
            break;
        }
        // Step down from lo - 1 rather than the lowest height, since
        // query_shares includes both ends and we want the next slice.
        let lowest_height = shares.iter().map(|s| s.height).min().unwrap_or(0);
        if lowest_height == 0 {
            end = WalkEnd::Genesis;
            break;
        }
        hi = lowest_height.saturating_sub(1);
    }
    // Sort oldest first (by time, then height as tiebreaker).
    collected.sort_by_key(|s| (s.time, s.height));
    (collected, end)
}

/// Where the sharechain tab's shares come from: the confirmed chain. A
/// trait so [`ShareSeriesCache`] can be tested against a chain that
/// reorganises on demand and counts its page reads.
pub(crate) trait SeriesSource {
    /// The confirmed tip height, `None` before the chain has one.
    fn tip_height(&self) -> Option<u32>;
    /// The confirmed share at `height`, `None` when there is none or the
    /// read fails.
    fn confirmed_at(&self, height: u32) -> Option<BlockHash>;
    /// The confirmed shares from `lowest` to `highest`, both included, in
    /// any order; `None` when the read fails. Callers count a page that
    /// misses a height as a failed read.
    fn page(&self, lowest: u32, highest: u32) -> Option<Vec<ShareSeriesItem>>;
}

impl SeriesSource for AppState {
    fn tip_height(&self) -> Option<u32> {
        self.chain_store_handle.get_tip_height().ok().flatten()
    }

    fn confirmed_at(&self, height: u32) -> Option<BlockHash> {
        self.chain_store_handle.get_confirmed_at_height(height).ok()
    }

    fn page(&self, lowest: u32, highest: u32) -> Option<Vec<ShareSeriesItem>> {
        let shares = self
            .chain_store_handle
            .store_handle()
            .store()
            .query_shares(lowest, highest)
            .ok()?;
        let mut items = Vec::with_capacity(shares.len());
        for share in &shares {
            items.push(ShareSeriesItem {
                time: share.timestamp,
                height: share.height,
                difficulty: Target::from_compact(share.bits).difficulty_float(),
                uncle_times: share.uncles.iter().map(|uncle| uncle.timestamp).collect(),
                weak_count: share.weak_count,
            });
        }
        Some(items)
    }
}

/// A block the pool found, as the block tables list it. Its effort is the one
/// `/found_blocks` answers, which reads the store: rows are built only for
/// the blocks a page shows.
fn found_block_row(state: &AppState, block: &FoundBlock) -> FoundBlockRow {
    FoundBlockRow {
        height: block.bitcoin_height,
        block_hash: block.bitcoin_blockhash,
        share_hash: block.share_blockhash,
        time: block.bitcoin_time,
        payout_address: payout_address_display(
            state.app_config.cash_network,
            &block.miner_bitcoin_address,
        ),
        effort: shown_effort(block, &state.chain_store_handle),
    }
}

/// The pool's block with `block_hash`, and whether it lost its race: the
/// network has since gone on with another block at its height.
fn pool_block(
    chain: &ChainStoreHandle,
    block_hash: &BlockHash,
) -> Result<Option<(FoundBlock, bool)>, StoreError> {
    if let Some(block) = chain.get_accepted_found_block_by_blockhash(block_hash)? {
        return Ok(Some((block, false)));
    }
    let mut orphaned = chain.get_orphaned_found_blocks()?.into_iter();
    let block = orphaned.find(|block| block.bitcoin_blockhash == *block_hash);
    Ok(block.map(|block| (block, true)))
}

/// A failed read of the found blocks, as the API answers it.
fn found_blocks_error(error: StoreError) -> ApiError {
    ApiError::ServerError(format!("Failed to read found blocks: {error}"))
}

/// What the overview shows of the pool's found blocks.
#[derive(Default)]
struct OverviewBlocks {
    /// Blocks the pool found in all.
    found: usize,
    /// Their average efforts.
    effort_averages: EffortAverages,
    /// The newest [`RECENT_BLOCKS`] of them, newest first.
    newest: Vec<FoundBlockRow>,
    /// Those in the chart's window, oldest first, for its diamonds.
    chart: Vec<ChartBlock>,
    /// Who found the blocks of the chart's window, for the Blocks chart.
    finders: Option<Distribution>,
}

/// The overview's found blocks, and of those in the chart's window what the
/// tab `chart_key` draws. The rest of the list is counted, not read.
fn overview_blocks(
    state: &AppState,
    cache: &FoundBlockCache,
    chart_key: &str,
    window: ChartWindow,
    now: u64,
) -> Result<OverviewBlocks, StoreError> {
    let latest = state
        .chain_store_handle
        .get_latest_found_blocks(RECENT_BLOCKS, usize::MAX)?;
    let mut blocks = OverviewBlocks {
        found: latest.counted,
        effort_averages: cache
            .effort_averages
            .averages(&state.chain_store_handle, &latest)?,
        newest: latest
            .found_blocks
            .iter()
            .map(|block| found_block_row(state, block))
            .collect(),
        ..OverviewBlocks::default()
    };
    let (found_blocks, network) = window_blocks(state, window, now)?;
    if chart_key == "blocks" {
        let tags = &cache.coinbase_tags;
        blocks.finders = Some(block_finders(state, tags, &found_blocks, network));
    } else {
        blocks.chart = found_blocks
            .iter()
            .rev()
            .map(|block| ChartBlock {
                height: block.bitcoin_height,
                time: block.bitcoin_time,
            })
            .collect();
    }
    Ok(blocks)
}

/// The pool's blocks of `window`, highest first, and how many the whole
/// network found in it.
///
/// The node's own headers name the heights of the window, and each of those is
/// a block of the pool or of somebody else. Where they do not reach back that
/// far the pool's blocks are taken by their time, beside as many as the
/// network is expected to find.
fn window_blocks(
    state: &AppState,
    window: ChartWindow,
    now: u64,
) -> Result<(Vec<FoundBlock>, NetworkBlocks), StoreError> {
    let store = state.chain_store_handle.store_handle().store();
    let start = header_time(window.start(now));
    let end = window.until().map_or(u32::MAX, header_time);
    if let Some(heights) = store.get_bch_heights_between(start, end)? {
        let network = NetworkBlocks::Counted(heights.len());
        return Ok((store.get_found_blocks_at(heights)?, network));
    }
    let mut found_blocks = store.get_found_blocks_since(start)?;
    found_blocks.retain(|block| block.bitcoin_time < end);
    let interval = history::block_interval_seconds(state);
    let network = NetworkBlocks::expected(window.length_secs(), Some(interval));
    Ok((found_blocks, network))
}

/// Who found the `network` blocks of a window: `found_blocks` by the operator
/// each coinbase tag claims, the others by the rest of the network.
fn block_finders(
    state: &AppState,
    coinbase_tags: &CoinbaseTagCache,
    found_blocks: &[FoundBlock],
    network: NetworkBlocks,
) -> Distribution {
    let tag_counts = count_tags(found_blocks, &state.chain_store_handle, coinbase_tags);
    let tags = tag_counts
        .iter()
        .map(|counted| (counted.tag.as_deref(), counted.count));
    block_distribution(tags, network)
}

/// `time` as a block header carries it.
fn header_time(time: u64) -> u32 {
    u32::try_from(time).unwrap_or(u32::MAX)
}

/// One page of the pool's found blocks, newest first.
struct FoundBlocksPage {
    /// Blocks the pool found in all.
    found: usize,
    paging: Paging,
    rows: Vec<FoundBlockRow>,
    /// The average efforts of all of them, whatever the page.
    effort_averages: EffortAverages,
}

fn found_blocks_page(
    state: &AppState,
    cache: &FoundBlockCache,
    page: Option<usize>,
) -> Result<FoundBlocksPage, StoreError> {
    let chain = &state.chain_store_handle;
    let latest = chain.get_latest_found_blocks(1, usize::MAX)?;
    let paging = Paging::of(page, latest.counted);
    let rows = chain
        .get_found_blocks_page(paging.rows_before(), PAGE_SIZE)?
        .iter()
        .map(|block| found_block_row(state, block))
        .collect();
    Ok(FoundBlocksPage {
        found: latest.counted,
        paging,
        rows,
        effort_averages: cache.effort_averages.averages(chain, &latest)?,
    })
}

/// A payout address the store keeps in Bitcoin's spelling, spelled for the
/// chain this node mines. One that does not parse is shown as it is.
pub(crate) fn payout_address_display(
    cash_network: Option<BchShareNetwork>,
    stored: &str,
) -> String {
    match stored.parse::<PayoutAddress>() {
        Ok(address) => payout_address_string(&address, cash_network),
        Err(_) => stored.to_string(),
    }
}

/// The miners on this node with their workers, by accepted work, most first.
pub(crate) async fn local_miners(state: &AppState) -> Vec<MinerRow> {
    let metrics = state.metrics_handle.get_metrics().await;
    // The stratum-session rates the actor last published: each worker's own
    // figure fills its cell beside the accepted-work columns.
    let rates = state.metrics_handle.node_rates();
    let mut miners: Vec<MinerRow> = metrics
        .users
        .iter()
        .map(|(address, user)| MinerRow {
            address: address.clone(),
            workers: worker_rows(address, user, &rates),
            accepted_work: user.shares_valid_total,
            best_share: user.best_share,
            last_share_at: user.last_share_at,
            payout_fraction: None,
            hashrate: None,
        })
        .collect();
    miners.sort_by(|left, right| {
        right
            .accepted_work
            .cmp(&left.accepted_work)
            .then_with(|| left.address.cmp(&right.address))
    });
    miners
}

/// The workers of `user`, who mines to `address`, by name, each with its
/// hashrate from `rates`.
fn worker_rows(address: &str, user: &User, rates: &NodeRates) -> Vec<WorkerRow> {
    let mut workers: Vec<WorkerRow> = user
        .workers
        .iter()
        .map(|(name, worker)| WorkerRow {
            name: name.clone(),
            active: worker.active,
            accepted_work: worker.shares_valid_total,
            best_share: worker.best_share,
            last_share_at: worker.last_share_at,
            hashrate: rates
                .workers
                .get(&(address.to_string(), name.clone()))
                .map(|stat| stat.hashrate),
            on_old_jobs: worker.longest_on_old_jobs(),
        })
        .collect();
    workers.sort_by(|left, right| left.name.cmp(&right.name));
    workers
}

/// The workers on this node of the miner looked up as `typed`, which the
/// window lookup spells `canonical`. Asks for this one miner: a copy of all of
/// them, for every open page, would keep the others waiting on a big node.
async fn local_workers(state: &AppState, typed: &str, canonical: &str) -> Vec<WorkerRow> {
    for address in [typed, canonical] {
        if let Some(user) = state.metrics_handle.get_user(address.to_string()).await {
            return worker_rows(address, &user, &state.metrics_handle.node_rates());
        }
    }
    Vec::new()
}

/// How many of `miners` have a worker online, and how many workers are
/// online in all.
pub(crate) fn online_counts(miners: &[MinerRow]) -> (usize, usize) {
    let miners_online = miners
        .iter()
        .filter(|miner| miner.workers.iter().any(|worker| worker.active))
        .count();
    let workers_online = miners
        .iter()
        .map(|miner| miner.workers.iter().filter(|worker| worker.active).count())
        .sum();
    (miners_online, workers_online)
}

/// The same two counts straight off the metrics actor's snapshot, for the
/// hashrate sampler, which fetched it for other fields too: a miner is one
/// with any worker `active`, a worker is one `active`, exactly as
/// [`online_counts`] counts them off the miner rows.
pub(crate) fn online_counts_from_metrics(metrics: &PoolMetrics) -> (usize, usize) {
    let miners_online = metrics
        .users
        .values()
        .filter(|user| user.workers.values().any(|worker| worker.active))
        .count();
    let workers_online = metrics
        .users
        .values()
        .map(|user| user.workers.values().filter(|worker| worker.active).count())
        .sum();
    (miners_online, workers_online)
}

/// Whether a miner on this node is the one looked up as `typed`, which the
/// window lookup spells `canonical` (a payout address may be typed without
/// its prefix).
pub(crate) fn is_looked_up_miner(miner: &MinerRow, typed: &str, canonical: Option<&str>) -> bool {
    miner.address == typed || canonical.is_some_and(|canonical| miner.address == canonical)
}

/// Page `page` of `miners`, each with its fraction of the next block's
/// payout. Only this page's miners are looked up, in the PPLNS window.
pub(crate) async fn miners_page(
    state: &Arc<AppState>,
    miners: Vec<MinerRow>,
    page: Option<usize>,
) -> (Vec<MinerRow>, Paging) {
    let paging = Paging::of(page, miners.len());
    let mut shown: Vec<MinerRow> = miners
        .into_iter()
        .skip(paging.rows_before())
        .take(PAGE_SIZE)
        .collect();
    // The Hashrate column: each miner's own stratum-session figure, as
    // last published by the metrics actor. The read is synchronous, so it
    // comes before the payout lookups.
    let rates = state.metrics_handle.node_rates();
    for miner in &mut shown {
        miner.hashrate = rates.miners.get(&miner.address).map(|stat| stat.hashrate);
    }
    for miner in &mut shown {
        miner.payout_fraction = miner_report(state, &miner.address, 1)
            .await
            .ok()
            .map(|report| report.payout_fraction);
    }
    (shown, paging)
}

/// The network's hashrate for blocks `interval` seconds apart: from the
/// newest template's `difficulty`, else the newest sample that has one.
fn network_hashrate_or_sample(
    difficulty: Option<f64>,
    samples: &[Sample],
    interval: f64,
) -> Option<f64> {
    let current = difficulty.map(|difficulty| history::network_hashrate(difficulty, interval));
    hashrate_or_sample(current, samples, |sample| sample.network)
}

/// `current` when known, else the newest sample that has a value from `pick`.
pub(crate) fn hashrate_or_sample(
    current: Option<f64>,
    samples: &[Sample],
    pick: impl Fn(&Sample) -> Option<f64>,
) -> Option<f64> {
    current.or_else(|| samples.iter().rev().find_map(pick))
}

/// The pool's hashrate now, else the newest sample that has one.
pub(crate) fn pool_hashrate_or_sample(now: Option<f64>, samples: &[Sample]) -> Option<f64> {
    hashrate_or_sample(now, samples, |sample| sample.pool)
}

/// The shares, oldest first, that are no newer than `newest`: the chart draws
/// nothing past its last sample.
fn shares_until(shares: &[ShareSeriesItem], newest: u64) -> Vec<ShareSeriesItem> {
    let end = shares.partition_point(|share| u64::from(share.time) <= newest);
    shares[..end].to_vec()
}

async fn overview(
    State(dashboard): State<Arc<DashboardState>>,
    Extension(web): Extension<WebOptions>,
    uri: Uri,
    headers: HeaderMap,
    Query(query): Query<PageQuery>,
) -> Response {
    let state = &dashboard.app;
    let auto = pages::Auto::from_query(query.auto.as_deref());
    let now = unix_now();
    let window = ChartWindow::from_query(query.range.as_deref(), query.until.as_deref(), now);
    //* A chart of the past does not change, so its page stays as it is.
    let loading = if window.until().is_none() {
        Loading::renewing(auto == pages::Auto::On, &uri, &headers)
    } else {
        Loading::at_a_place(None, &headers)
    };
    let chart_key = pages::normalize_chart(query.chart.as_deref());
    let pool_on = pages::series_on(query.pool.as_deref());
    let node_on = pages::series_on(query.node.as_deref());
    let network_on = pages::network_on(query.network.as_deref());
    let blocks_on = pages::series_on(query.blocks.as_deref());
    let height_on = pages::series_on(query.height.as_deref());
    let dmin_on = pages::series_on(query.dmin.as_deref());
    let dmax_on = pages::series_on(query.dmax.as_deref());
    let uncles_on = pages::series_on(query.uncles.as_deref());
    let weak_on = pages::series_on(query.weak.as_deref());
    let miners_on = pages::series_opt_in_on(query.miners.as_deref());
    let workers_on = pages::series_opt_in_on(query.workers.as_deref());
    let is_operator = is_operator(state, &web, &headers);
    let extra_fees = out_of_band::extra_fees(state, is_operator).await;
    let found_blocks = Arc::clone(&dashboard.found_blocks);
    let chain = read_store(state, move |state| {
        let trusted = status_from_store(
            state.chain_store_handle.store_handle().store(),
            state.chain_store_handle.is_current(),
            now,
        );
        set_current_warning(trusted.warning_message);
        (
            share_page(state, None, OVERVIEW_SHARES, Some(OVERVIEW_ROWS)),
            pool_hashrate(state, now),
            // The chart's diamonds: found blocks inside the requested range, oldest
            // first. A block outside the sample history (a restart gap, or a page
            // opened right after one) is skipped by the chart rather than drawn
            // left of the axis.
            overview_blocks(state, &found_blocks, chart_key, window, now)
                .inspect_err(|error| {
                    tracing::warn!("Dashboard could not read found blocks: {error}");
                })
                .ok(),
            trusted.share_to_copy,
            ShareChainFacts::read(
                &state.chain_store_handle,
                &state.node_watch.share_chain_progress,
            ),
        )
    })
    .await;
    let ((tip_height, _, shares), pool_hashrate, blocks, share_to_copy, share_chain) = match chain {
        Ok(chain) => chain,
        Err(error) => return reloading_error_page(state, error, &loading),
    };
    let blocks_found = blocks.as_ref().map(|blocks| blocks.found);
    let blocks = blocks.unwrap_or_default();
    let node_status = running_status(state, share_chain, is_operator).await;
    let samples = dashboard.history.samples();
    let live_network_difficulty = state.tracker_handle.get_network_difficulty();
    // Mirror the wasm dashboard: when the live template feed has not
    // produced a difficulty yet, fall back to the newest sampled network
    // hashrate and invert it back to a difficulty, so the card never goes
    // blank while samples still carry a value.
    let interval = history::block_interval_seconds(state);
    let network_hashrate = network_hashrate_or_sample(live_network_difficulty, &samples, interval);
    let network_difficulty = live_network_difficulty.or_else(|| {
        network_hashrate.map(|rate| history::difficulty_from_network_hashrate(rate, interval))
    });
    // The metrics read comes before both local and pool, so the two cards
    // take theirs the same way: live first, then the newest non-null sample
    // (local only while that sample is inside the window it measures).
    let totals = state.metrics_handle.get_totals().await;
    // The local rate from the metrics actor's sliding window of accepted
    // submissions. The sample fallback keeps the card alive through the gap
    // before the first sample, but only for samples inside the same
    // submission window they measure: an older sample cannot say what the
    // rate is now, so a card whose miner stopped shows zero instead of
    // freezing on the last value it saw.
    let local_hashrate = totals.local_hashrate.or_else(|| {
        samples
            .iter()
            .rev()
            .filter(|sample| now.saturating_sub(sample.time) <= SUBMISSION_WINDOW_SECS)
            .find_map(|sample| sample.local)
    });
    // Harmonize with the pool KPI: fall back to the newest non-null sample
    // when the live recompute has too few shares to form a span, so both
    // cards read the same history. The node card then prints zero for a
    // rate still unknown; the pool card keeps the dash.
    let pool_hashrate = pool_hashrate_or_sample(pool_hashrate, &samples);
    // The sharechain tab's shares: oldest first, carrying time, height,
    // difficulty, uncle timestamps and weak count for the trailing-hour
    // envelope and counts. Only fetched when the sharechain tab is active.
    let share_series: Vec<ShareSeriesItem> = if chart_key == "sharechain" {
        let cache = Arc::clone(&dashboard.share_series);
        // The chart draws the newest samples by count, so after a gap its
        // first sample can be older than the window.
        let chart_samples = window.moments(now);
        let oldest_sample = chart_samples.first().map(|sample| sample.time);
        let newest_sample = chart_samples.last().map_or(0, |sample| sample.time);
        let reader = Arc::clone(state);
        cache
            .read_in_turn(reader, window.length_secs(), oldest_sample, move |shares| {
                shares_until(shares, newest_sample)
            })
            .await
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    // The connected peers, longest uptime first (get_peer_infos sorts).
    // The panel falls back to its empty state when the node actor cannot
    // answer, rather than failing the whole page.
    let mut peers = match state.node_handle.get_peer_infos().await {
        Ok(peers) => peers,
        Err(error) => {
            tracing::warn!("Dashboard could not read connected peers: {error}");
            Vec::new()
        }
    };
    if !is_operator {
        hide_peer_addresses(&mut peers);
    }
    //* The page the card links to says why there are none.
    let payouts = payouts_report(state, None).await.ok();
    html(pages::overview(&Overview {
        site: site(state),
        now,
        node_status,
        extra_fees,
        tip_height,
        pool_hashrate,
        local_hashrate,
        network_hashrate,
        network_difficulty,
        share_difficulty: state.tracker_handle.get_pool_difficulty(),
        work_since_last_block: Some(totals.work_since_last_block),
        miners_online: totals.miners_online,
        workers_online: totals.workers_online,
        accepted_shares_total: totals.accepted_total,
        rejected_shares_total: totals.rejected_total,
        samples,
        blocks_found,
        effort_averages: blocks.effort_averages,
        blocks: blocks.newest,
        shares,
        payouts,
        peers,
        auto,
        loading,
        window,
        pool_on,
        node_on,
        network_on,
        blocks_on,
        chart_blocks: blocks.chart,
        block_finders: blocks.finders,
        chart_key,
        height_on,
        dmin_on,
        dmax_on,
        uncles_on,
        weak_on,
        miners_on,
        workers_on,
        share_series,
        share_to_copy,
    }))
}

/// How a page of a list loads that `uri` and `headers` asked for. What is new
/// comes on the first one, so that one loads again by itself unless `auto`
/// turns it off; the others stay as they are.
fn list_loading(
    page: Option<usize>,
    auto: Option<&str>,
    uri: &Uri,
    headers: &HeaderMap,
) -> Loading {
    if page.unwrap_or(1) > 1 {
        Loading::default()
    } else {
        let is_on = pages::Auto::from_query(auto) == pages::Auto::On;
        Loading::renewing(is_on, uri, headers)
    }
}

async fn blocks(
    State(dashboard): State<Arc<DashboardState>>,
    uri: Uri,
    headers: HeaderMap,
    Query(query): Query<PageQuery>,
) -> Response {
    let state = &dashboard.app;
    let loading = list_loading(query.page, query.auto.as_deref(), &uri, &headers);
    let found_blocks = Arc::clone(&dashboard.found_blocks);
    let page = read_store(state, move |state| {
        found_blocks_page(state, &found_blocks, query.page)
    })
    .await
    .and_then(|page| page.map_err(found_blocks_error));
    match page {
        Ok(page) => html(pages::blocks(&BlocksView {
            site: site(state),
            now: unix_now(),
            blocks_found: page.found,
            blocks: page.rows,
            effort_averages: page.effort_averages,
            paging: page.paging,
            loading,
        })),
        Err(error) => reloading_error_page(state, error, &loading),
    }
}

async fn shares(
    State(dashboard): State<Arc<DashboardState>>,
    uri: Uri,
    headers: HeaderMap,
    Query(query): Query<PageQuery>,
) -> Response {
    let state = &dashboard.app;
    let loading = list_loading(query.page, query.auto.as_deref(), &uri, &headers);
    let (tip_height, paging, shares) = match read_store(state, move |state| {
        share_page(state, query.page, PAGE_SIZE, None)
    })
    .await
    {
        Ok(page) => page,
        Err(error) => return reloading_error_page(state, error, &loading),
    };
    html(pages::shares(&SharesView {
        site: site(state),
        now: unix_now(),
        tip_height,
        shares,
        paging,
        loading,
    }))
}

async fn peers(
    State(dashboard): State<Arc<DashboardState>>,
    Extension(web): Extension<WebOptions>,
    uri: Uri,
    headers: HeaderMap,
    Query(query): Query<PageQuery>,
) -> Response {
    let state = &dashboard.app;
    let mut peers = match state.node_handle.get_peer_infos().await {
        Ok(peers) => peers,
        Err(error) => {
            tracing::warn!("Dashboard could not read connected peers: {error}");
            Vec::new()
        }
    };
    if !is_operator(state, &web, &headers) {
        hide_peer_addresses(&mut peers);
    }
    html(pages::peers(&PeersView {
        site: site(state),
        peers,
        loading: list_loading(query.page, query.auto.as_deref(), &uri, &headers),
    }))
}

async fn block(
    State(dashboard): State<Arc<DashboardState>>,
    Path(hash): Path<String>,
    Query(query): Query<PageQuery>,
) -> Response {
    let state = &dashboard.app;
    let Ok(block_hash) = BlockHash::from_str(&hash) else {
        return error_page(
            state,
            ApiError::BadRequest("The address of this page has no block hash.".to_string()),
        );
    };
    let view = read_store(state, move |state| {
        let chain = &state.chain_store_handle;
        let Some((block, lost_race)) = pool_block(chain, &block_hash)? else {
            return Ok(None);
        };
        let payments = if lost_race {
            None
        } else {
            BlockPayments::read(chain, &block.share_blockhash)?
        };
        Ok(Some(BlockView {
            site: site(state),
            now: unix_now(),
            block: found_block_row(state, &block),
            lost_race,
            coinbase_tag: chain.get_share_coinbase_tag(&block.share_blockhash)?,
            paid: payments.map(|payments| payments.view(query.page, &state.app_config)),
        }))
    })
    .await
    .and_then(|view| view.map_err(found_blocks_error));
    match view {
        Ok(Some(view)) => html(pages::block(&view)),
        Ok(None) => error_page(
            state,
            ApiError::NotFound(format!(
                "No block of the pool in the chain has hash {hash}."
            )),
        ),
        Err(error) => error_page(state, error),
    }
}

async fn miners(
    State(dashboard): State<Arc<DashboardState>>,
    Query(query): Query<PageQuery>,
) -> Response {
    let state = &dashboard.app;
    let (miners, paging) = miners_page(state, local_miners(state).await, query.page).await;
    html(pages::miners(&MinersView {
        site: site(state),
        now: unix_now(),
        miners,
        paging,
    }))
}

#[derive(Deserialize)]
struct MinerPageQuery {
    address: Option<String>,
    page: Option<usize>,
    auto: Option<String>,
}

/// What the pool's newest blocks paid to `address`, `None` where this node
/// lacks the payout tree that may have paid it. Empty for a share chain
/// address: its shares name the address that is paid.
async fn received_payments(
    state: &Arc<AppState>,
    address: &str,
) -> Result<Vec<(FoundBlock, Option<u64>)>, ApiError> {
    let Ok(payee) = address.parse::<PayoutAddress>() else {
        return Ok(Vec::new());
    };
    read_store(state, move |state| {
        newest_payments(&state.chain_store_handle, payee.as_script())
    })
    .await?
    .map_err(found_blocks_error)
}

/// The address in what was `typed` or pasted: without the spaces and line
/// breaks a message puts into it, and without what follows it in a miner's
/// user (`.rig1,p2p=...`) or in a payment link (`?amount=...`), characters
/// that no address has. One all in capitals, as in a QR code, says the same
/// in lowercase.
fn typed_address(typed: &str) -> String {
    let joined: String = typed.split_whitespace().collect();
    let address = joined.split(['.', ',', '?']).next().unwrap_or_default();
    if address.bytes().any(|byte| byte.is_ascii_lowercase()) {
        address.to_string()
    } else {
        address.to_ascii_lowercase()
    }
}

async fn miner(
    State(dashboard): State<Arc<DashboardState>>,
    uri: Uri,
    headers: HeaderMap,
    Query(query): Query<MinerPageQuery>,
) -> Response {
    let state = &dashboard.app;
    let Some(typed) = query
        .address
        .as_deref()
        .map(str::trim)
        .filter(|typed| !typed.is_empty())
    else {
        return error_page(
            state,
            ApiError::BadRequest("Enter a payout or share chain address.".to_string()),
        );
    };
    let address = &typed_address(typed);
    let loading = list_loading(query.page, query.auto.as_deref(), &uri, &headers);
    let report = match miner_report(state, address, MAX_NUM_SHARES_IN_RESPONSE as usize).await {
        Ok(report) => report,
        Err(ApiError::BadRequest(_)) => {
            let network = site(state).network;
            return error_page(
                state,
                ApiError::BadRequest(format!(
                    "That is neither a hash nor an address on {network}: check it for a mistyped \
                     character."
                )),
            );
        }
        Err(error) => return reloading_error_page(state, error, &loading),
    };
    // The rate the report already carries is the same stratum-session
    // snapshot the miners page's column reads: one source, one number.
    let rate = (report.hashrate, report.recent_window);
    let workers = local_workers(state, address, &report.address).await;
    let received = match received_payments(state, &report.address).await {
        Ok(received) => received,
        Err(error) => return reloading_error_page(state, error, &loading),
    };
    let paging = Paging::of(query.page, report.shares.len());
    html(pages::miner(&MinerView {
        site: site(state),
        now: unix_now(),
        report,
        is_old: is_share_chain_old(state).await,
        hashrate: rate.0,
        recent_window: rate.1,
        workers,
        received,
        paging,
        loading,
    }))
}

async fn payouts(
    State(dashboard): State<Arc<DashboardState>>,
    uri: Uri,
    headers: HeaderMap,
    Query(query): Query<PageQuery>,
) -> Response {
    let state = &dashboard.app;
    let loading = list_loading(query.page, query.auto.as_deref(), &uri, &headers);
    match payouts_report(state, query.page).await {
        Ok(report) => html(pages::payouts::payouts(
            &site(state),
            &report,
            is_share_chain_old(state).await,
            &loading,
        )),
        Err(error) => reloading_error_page(state, error, &loading),
    }
}

async fn share(State(dashboard): State<Arc<DashboardState>>, Path(hash): Path<String>) -> Response {
    let state = &dashboard.app;
    let blockhash = match BlockHash::from_str(&hash) {
        Ok(blockhash) => blockhash,
        Err(error) => {
            return error_page(
                state,
                ApiError::BadRequest(format!("Not a share hash: {error}")),
            );
        }
    };
    let found = read_store(state, move |state| {
        // The page shows the header only, never the body, so a pruned share
        // renders like any other and the prune height is not needed.
        let output = build_share_output(
            &state.chain_store_handle,
            &blockhash,
            false,
            state.app_config.network,
            state.app_config.cash_network,
            0,
        )?;
        let is_block = state
            .chain_store_handle
            .get_accepted_found_block_share_hashes(&[blockhash])
            .is_ok_and(|accepted| !accepted.is_empty());
        //* An uncle is not on the chain itself, but the share that has it paid is.
        let nephew = state
            .chain_store_handle
            .get_nephews(&blockhash)
            .into_iter()
            .flatten()
            .find(|nephew| state.chain_store_handle.is_block_confirmed(nephew))
            .map(|nephew| nephew.to_string());
        Ok::<_, ApiError>((output, is_block, nephew))
    })
    .await
    .and_then(|found| found);
    match found {
        Ok((share, is_block, nephew)) => html(pages::share(&ShareView {
            site: site(state),
            share,
            is_block,
            nephew,
        })),
        Err(error) => error_page(state, error),
    }
}

async fn help(State(dashboard): State<Arc<DashboardState>>, headers: HeaderMap) -> Response {
    let state = &dashboard.app;
    let share_to_copy = share_to_copy(state).await;
    let page = html(pages::help(
        &site(state),
        &request_host(&headers),
        share_to_copy.as_ref(),
    ));
    //* It names the host its visitor asked by. Kept in a shared cache, it
    //* would send the next miner there.
    ([(header::CACHE_CONTROL, "private")], page).into_response()
}

/// The Help page's answer to the form of its settings builder.
async fn help_with_settings(
    State(dashboard): State<Arc<DashboardState>>,
    headers: HeaderMap,
    choices: Result<Form<Choices>, FormRejection>,
) -> Response {
    let state = &dashboard.app;
    match choices {
        Ok(Form(choices)) => settings_page(state, &headers, &choices).await,
        Err(rejection) => error_page(state, ApiError::BadRequest(rejection.body_text())),
    }
}

/// The Help page with the form of its settings builder filled in with
/// `choices`, and the settings for them.
async fn settings_page(state: &Arc<AppState>, headers: &HeaderMap, choices: &Choices) -> Response {
    let share_to_copy = share_to_copy(state).await;
    html(pages::help_with_settings(
        &site(state),
        &Loading::at_a_place(None, headers),
        &request_host(headers),
        share_to_copy.as_ref(),
        choices,
    ))
}

/// The confirmed share the Help page offers to a new node, if there is one.
async fn share_to_copy(state: &Arc<AppState>) -> Option<ShareToCopy> {
    let now = unix_now();
    read_store(state, move |state| {
        let trusted = status_from_store(
            state.chain_store_handle.store_handle().store(),
            state.chain_store_handle.is_current(),
            now,
        );
        set_current_warning(trusted.warning_message);
        trusted.share_to_copy
    })
    .await
    .ok()
    .flatten()
}

/// The hostname the request's `Host` header names, without its port: the
/// host the operator browsed the dashboard with is the host a miner on the
/// same network reaches this node at. Empty when the header is absent
/// (HTTP/1.0) or names no host, so the help page falls back to its
/// placeholder. An IPv6 literal keeps the brackets its URL needs.
///
/// The help page puts it into command lines to copy. A browser lets a host
/// have letters that a shell acts on, such as `$(`; no name of a computer has.
fn request_host(headers: &HeaderMap) -> String {
    let named = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    let host = match named.find(']') {
        Some(close) => &named[..=close],
        None => named.split(':').next().unwrap_or_default(),
    };
    let is_in_a_host =
        |character: char| character.is_ascii_alphanumeric() || "-_.:[]".contains(character);
    if host.chars().all(is_in_a_host) {
        host.to_string()
    } else {
        String::new()
    }
}

pub(crate) async fn signin(State(dashboard): State<Arc<DashboardState>>) -> Response {
    html(pages::signin(&site(&dashboard.app)))
}

#[derive(Deserialize)]
struct SearchQuery {
    q: Option<String>,
}

/// Where a search goes: the hash or the height of a share or a found block to
/// its page, anything else to the miner page, which says when it is not an
/// address. Without a search, the page to type one on.
async fn search(
    State(dashboard): State<Arc<DashboardState>>,
    Query(query): Query<SearchQuery>,
) -> Response {
    let state = &dashboard.app;
    let text = query.q.as_deref().map(str::trim).unwrap_or_default();
    if text.is_empty() {
        return html(pages::search(&site(state)));
    }
    let looks_like_hash = text.len() == 64 && text.bytes().all(|byte| byte.is_ascii_hexdigit());
    let (target, kind) = if let Ok(height) = text.parse() {
        let find = move |state: &AppState| page_at_height(&state.chain_store_handle, height);
        (read_store(state, find).await, "height")
    } else if !looks_like_hash {
        return Redirect::to(&pages::miner_href(text)).into_response();
    } else if let Ok(hash) = BlockHash::from_str(text) {
        let find = move |state: &AppState| page_of_hash(&state.chain_store_handle, &hash);
        (read_store(state, find).await, "hash")
    } else {
        return error_page(state, ApiError::BadRequest(format!("Not a hash: {text}")));
    };
    match target.and_then(|target| target.map_err(found_blocks_error)) {
        Ok(Some(href)) => Redirect::to(&href).into_response(),
        Ok(None) => error_page(
            state,
            ApiError::NotFound(format!(
                "No share and no block of the pool in the chain has {kind} {text}."
            )),
        ),
        Err(error) => error_page(state, error),
    }
}

/// The page of the share or the pool's block with `hash`.
fn page_of_hash(chain: &ChainStoreHandle, hash: &BlockHash) -> Result<Option<String>, StoreError> {
    let share = chain.store_handle().store().get_share_header(hash);
    if share.ok().flatten().is_some() {
        return Ok(Some(pages::share_href(&hash.to_string())));
    }
    let block = pool_block(chain, hash)?;
    Ok(block.map(|_| pages::block_href(&hash.to_string())))
}

/// The page of the pool's block at `height`, or of the share with that height
/// on the share chain. The lists name both by it.
fn page_at_height(chain: &ChainStoreHandle, height: u32) -> Result<Option<String>, StoreError> {
    let store = chain.store_handle().store();
    let blocks = store.get_found_blocks_at(height..height.saturating_add(1))?;
    if let Some(block) = blocks.first() {
        return Ok(Some(pages::block_href(
            &block.bitcoin_blockhash.to_string(),
        )));
    }
    match chain.get_confirmed_at_height(height) {
        Ok(share) => Ok(Some(pages::share_href(&share.to_string()))),
        Err(StoreError::NotFound(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests;
