// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! One miner's shares and weight in the share chain PPLNS window.
//!
//! Answers "which shares and PPLNS weight does this address have" from the
//! node's own payout window, so a share chain explorer or miner software
//! need not index the whole chain. The window is anchored where this node
//! mines, and walked and weighted by the same `PplnsWindow` code that builds
//! and validates coinbases.
//!
//! That window is shared with the payout and validation code, which take its
//! write lock for every template and share. `/miner` takes it at most once
//! per anchor, on a blocking thread: one walk records every miner's credits
//! (`MinerWindowSource`), and every lookup until the anchor moves reads that
//! snapshot alone. A stream of requests, for any addresses, therefore cannot
//! hold up job creation. `/share_utxos` reads a snapshot of its own, of who
//! holds each share's payout right, made in one walk per tip the same way.

use crate::api::dashboard::pages::{PAGE_SIZE, Paging};
use crate::api::endpoints::{MAX_NUM_SHARES_IN_RESPONSE, given};
use crate::api::error::ApiError;
use crate::api::server::{AppConfig, AppState};
use axum::{
    Json,
    extract::{Query, State},
};
use bitcoin::CompactTarget;
use bitcoin::{BlockHash, Network};
use p2poolv2_lib::accounting::payout::payout_levels::{PplnsWeights, level_amount};
use p2poolv2_lib::accounting::payout::sharechain_pplns::PplnsWindow;
use p2poolv2_lib::accounting::payout::sharechain_pplns::pplns_window::{
    MinerCredits, PayingBlock, ShareRightsSnapshot, WindowCredit, WindowCredits, WindowError,
    bitcoin_block_difficulty,
};
use p2poolv2_lib::address::bch_share::{self, BchShareNetwork};
use p2poolv2_lib::address::share_owner::{ShareOwner, to_address_string};
use p2poolv2_lib::address_display::payout_address_string;
use p2poolv2_lib::config::PayoutAddress;
use p2poolv2_lib::config::{BitcoinCashNetwork, Chain, parse_payout_address, parse_share_address};
use p2poolv2_lib::shares::chain::chain_store_handle::ChainStoreHandle;
use p2poolv2_lib::store::writer::StoreError;
use p2poolv2_lib::stratum::work::band_policy::{
    MONTH_SECONDS, POOL_HASHRATE_SHARES, pool_blocks_per_second, recent_pool_hashrate,
};
use p2poolv2_lib::stratum::work::level_policy::expected_payments_a_month;
use serde::{Deserialize, Serialize};
use std::sync::{Arc, RwLock};
use tokio::sync::Mutex;

/// Query parameters for the /miner endpoint.
#[derive(Deserialize)]
pub struct MinerQuery {
    /// The miner's payout address or share chain address.
    pub address: Option<String>,
    /// Maximum number of shares listed. Defaults to the maximum.
    pub limit: Option<u32>,
}

/// Query parameters for the /payouts endpoint.
#[derive(Deserialize)]
pub(crate) struct PayoutsQuery {
    /// Page of the list, counted from 1. Defaults to the first.
    pub page: Option<usize>,
}

/// JSON response for the /payouts endpoint.
///
/// Every payout address the current PPLNS window credits, whether or not it
/// mines on this node, with what each would earn if a block were found now.
/// On Bitcoin Cash each share's donation and fee are already taken off its
/// weight, and those recipients are listed too.
#[derive(Serialize)]
pub(crate) struct PayoutsResponse {
    /// The share this node mines on. The next share's coinbase pays the
    /// window below it.
    pub anchor: String,
    /// Height of the anchor.
    pub anchor_height: u32,
    /// The window as a whole.
    pub window: WindowSummary,
    /// The current template's coinbase value in satoshis, or null without a
    /// template.
    pub coinbase_value: Option<u64>,
    /// Payees the window credits, on every page.
    pub total: usize,
    /// The page returned, counted from 1.
    pub page: usize,
    /// Pages there are.
    pub pages: usize,
    /// Most payees on a page.
    pub page_size: usize,
    /// This page's payees by weight, most first.
    pub payees: Vec<PayoutRow>,
}

/// One payout address the window credits, as the wire shows it.
#[derive(Serialize)]
pub(crate) struct PayoutRow {
    /// The payout address, rendered for this node's chain.
    pub address: String,
    /// Sum of this address's weight in the window, after each share's own
    /// donation and fee cuts on Bitcoin Cash.
    pub weight: String,
    /// `weight` over the window's weight: the fraction of the next block's
    /// PPLNS payout it would earn.
    pub payout_fraction: f64,
    /// Bitcoin Cash: the payout level `k` of this address's newest credited
    /// entry in the window. Null on Bitcoin and for a donation or fee
    /// recipient, which is never drawn.
    pub payout_level: Option<u8>,
    /// The smallest payment at `payout_level`, `546 * 2^k` satoshis.
    pub payout_level_satoshis: Option<u64>,
    /// Expected payout in satoshis if a block were found now:
    /// `payout_fraction` of the template's coinbase value. Null without a
    /// template.
    pub expected_payout_satoshis: Option<f64>,
    /// Expected satoshis a month, from the pool's recent block rate. Null
    /// without a template or a pool hashrate.
    pub expected_income_a_month: Option<f64>,
}

/// JSON response for the /miner endpoint.
///
/// Weights and difficulties are decimal strings: a window's total weight
/// exceeds the integers a JSON number carries exactly in most clients.
#[derive(Serialize)]
pub struct MinerResponse {
    /// The queried address as this node spells it.
    pub address: String,
    /// `payout` for a payout address, `share` for a share chain address.
    pub address_type: &'static str,
    /// The share this node mines on. The next share's coinbase pays the
    /// window below it.
    pub anchor: String,
    /// Height of the anchor.
    pub anchor_height: u32,
    /// The window as a whole.
    pub window: WindowSummary,
    /// Window shares this address mined.
    pub share_count: usize,
    /// Uncles this address mined that window shares include.
    pub uncle_count: usize,
    /// Weak shares this address mined that window shares carry.
    pub weak_share_count: usize,
    /// Sum of this address's weight in the window, after each share's own
    /// donation and fee cuts on Bitcoin Cash.
    pub weight: String,
    /// `share_count` over the window's share count: its share of the window.
    pub share_fraction: f64,
    /// `weight` over the window's weight: the fraction of the next block's
    /// PPLNS payout it would earn. On Bitcoin the payout is what is left of
    /// the coinbase after the finding share's donation and fee; on Bitcoin
    /// Cash each share's own donation and fee are already taken off its
    /// weight in the window.
    pub payout_fraction: f64,
    /// Bitcoin Cash: the payout level `k` of this address's newest credited
    /// entry in the window, the level its slice of the next block is drawn
    /// at when the slice is smaller. A share chain address has the level of
    /// the payout address its own newest credited entry pays. Null on
    /// Bitcoin, with nothing in the window, and when that payout address
    /// receives a donation or fee, which is never drawn.
    pub payout_level: Option<u8>,
    /// The smallest payment at `payout_level`, `546 * 2^k` satoshis.
    pub payout_level_satoshis: Option<u64>,
    /// An estimate of the payments a month this address can expect at
    /// `payout_level`: the pool's blocks a month, from its recent hashrate
    /// and the current template's target, times the share of a block's draw
    /// its slice of the template's coinbase value wins on average, at most
    /// one a block. The coinbase draws the whole slice of a payout address,
    /// so a share chain address has the payments of the payout address that
    /// gives its level, also when others mine to it. Null without a level, a
    /// template or a pool hashrate.
    pub expected_payments_a_month: Option<f64>,
    /// An estimate of the satoshis a month this address can expect: its
    /// slice of the template's coinbase value, `payout_fraction` of it, on
    /// each of the pool's blocks a month. Null without a template or a pool
    /// hashrate.
    pub expected_income_a_month: Option<f64>,
    /// The miner's hashrate from its accepted stratum submissions in the
    /// trailing ten minutes on this node, in hashes per second. Null before
    /// its first one or for a miner not mining here (rendered as a dash,
    /// like the miner page's), and on a node that predates the field.
    pub hashrate: Option<f64>,
    /// The window `hashrate` was taken from: how many submissions it holds,
    /// over how many seconds. Null with `hashrate`.
    pub recent_window: Option<(usize, u64)>,
    /// An estimate of how far a month's income strays from its mean, as a
    /// fraction of it: `sqrt(1 / credits a month + 1 / pool blocks a month)`,
    /// with `1 / payments a month` added under the root when the slice of a
    /// block that `expected_payments_a_month` goes by is below its payout
    /// level and the draw pays it. Its credits a month are its shares, uncles
    /// and weak shares in the window over the window's time span. Null without
    /// credits, a window span, a template or a pool hashrate.
    pub monthly_swing: Option<f64>,
    /// This address's shares and uncles, newest first, at most `limit`.
    pub shares: Vec<MinerShare>,
}

/// What the pool's next blocks look like, for a miner's expected payments:
/// the current template's coinbase value and the pool's blocks a second.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct PoolBlocks {
    pub coinbase_value: u64,
    pub blocks_per_second: f64,
}

/// The PPLNS window the miner is part of.
#[derive(Serialize)]
pub struct WindowSummary {
    /// Height of the newest share in the window, below the shares not yet
    /// mature for payout.
    pub newest_height: Option<u32>,
    /// Height of the oldest share in the window.
    pub oldest_height: Option<u32>,
    /// Number of shares in the window.
    pub share_count: usize,
    /// Sum of every weight in the window.
    pub weight: String,
    /// What to divide every weight in the response by to have it in the
    /// payout's own units: `10^8` once a share in the window sets a donation
    /// or fee, 1 otherwise. A share's `difficulty` is never scaled.
    pub weight_scale: u64,
}

impl WindowSummary {
    fn of(window_credits: &WindowCredits) -> Self {
        Self {
            newest_height: window_credits.newest_height,
            oldest_height: window_credits.oldest_height,
            share_count: window_credits.window_share_count,
            weight: window_credits.window_weight.to_string(),
            weight_scale: window_credits.weight_scale,
        }
    }
}

/// One share or uncle the miner earns weight from.
#[derive(Serialize)]
pub struct MinerShare {
    /// The share or uncle that earned the weight.
    pub blockhash: String,
    /// Height of the window share carrying the weight. An uncle is credited
    /// at the height of the share that includes it.
    pub height: u32,
    /// The window share that includes this uncle, or null for a share.
    pub nephew: Option<String>,
    /// Base weight before scaling: the share's difficulty on Bitcoin, its
    /// exact work on Bitcoin Cash.
    pub difficulty: String,
    /// Weight credited.
    pub weight: String,
    /// Payout address the weight is paid to, as named by the share.
    pub payout_address: String,
    /// Weak shares this row's share header says it carries
    /// (`ShareHeader::weak_count`): above 0 on a carrying share, 0 on an
    /// uncle and on a weak credit row.
    pub weak_count: u16,
    /// Weak shares credited by this row (its own weak work earned); 0 for a
    /// share or an uncle row. A weak row names the carrying share as its
    /// `blockhash` and `nephew`.
    pub weak_shares: u32,
}

/// The node's share chain PPLNS window, and the snapshots of it that
/// `/miner` and `/share_utxos` answer from.
pub(crate) struct MinerWindowSource {
    /// The window the payout and validation code share.
    window: Arc<RwLock<PplnsWindow>>,
    /// The window at the last anchor asked about. One entry is enough, since
    /// the anchor only moves with the chain, and a window's credits at one
    /// anchor never change. The task that builds a snapshot holds this async
    /// lock until it has stored it, so requests at a new anchor build it
    /// once, whether the one that started it still waits or has gone.
    snapshot: Arc<Mutex<Option<Arc<WindowSnapshot>>>>,
    /// The payout weights last asked for, built and stored the same way.
    preparation: Arc<Mutex<Option<PreparationSnapshot>>>,
    /// The payout rights at the last tip asked about, built and stored the
    /// same way.
    rights: Arc<Mutex<Option<Arc<ShareRightsSnapshot>>>>,
}

/// All `/miner` reads from the store at one anchor, read together on a
/// blocking thread.
struct WindowSnapshot {
    anchor: BlockHash,
    /// Every miner's credits in the window.
    credits: WindowCredits,
    /// Every payee in the window, in the order `/payouts` lists them.
    payees: Vec<Payee>,
    /// The pool's hashrate up to the confirmed tip ([`pool_hashrate`]).
    pool_hashrate: Option<f64>,
    /// The time the window spans ([`window_span_seconds`]).
    span_seconds: Option<u32>,
}

/// One payee of a snapshot, as `/payouts` lists it.
struct Payee {
    /// The payout address, rendered for this node's chain.
    address: String,
    weight: u128,
    payout_level: Option<u8>,
}

struct PreparationSnapshot {
    anchor: BlockHash,
    bits: u32,
    previous_hash: BlockHash,
    share_version: u32,
    weights: Option<Arc<PplnsWeights>>,
}

impl MinerWindowSource {
    pub(crate) fn new(window: Arc<RwLock<PplnsWindow>>) -> Self {
        Self {
            window,
            snapshot: Arc::new(Mutex::new(None)),
            preparation: Arc::new(Mutex::new(None)),
            rights: Arc::new(Mutex::new(None)),
        }
    }

    /// Who holds the payout right of each share from `anchor` down to the
    /// oldest one the window caches. Built once per anchor on a blocking
    /// thread, as `snapshot_at` builds its own.
    pub(crate) async fn share_rights_at(
        &self,
        anchor: BlockHash,
        chain_store_handle: &ChainStoreHandle,
    ) -> Result<Arc<ShareRightsSnapshot>, ApiError> {
        let mut newest = Arc::clone(&self.rights).lock_owned().await;
        if let Some(snapshot) = newest.as_ref()
            && snapshot.anchor == anchor
        {
            return Ok(Arc::clone(snapshot));
        }
        let window = Arc::clone(&self.window);
        let chain_store_handle = chain_store_handle.clone();
        tokio::task::spawn_blocking(move || {
            let snapshot = Arc::new(with_window_at(
                &window,
                anchor,
                &chain_store_handle,
                |window, paying_block| {
                    window.share_rights_snapshot(anchor, paying_block, &chain_store_handle)
                },
            )?);
            *newest = Some(Arc::clone(&snapshot));
            Ok(snapshot)
        })
        .await
        .map_err(|error| ApiError::ServerError(format!("Payout rights task failed: {error}")))?
    }

    /// Exact payout weights use the selected paying block's bits and
    /// previous block and the version of the share being prepared, never the
    /// dashboard's estimate from an older anchor header. Cache one snapshot;
    /// lock ordering is preparation-cache then window, only on a blocking
    /// task. Returns `Ok(None)` when the window paid no entry
    /// (`WindowError::PaysNoEntry`) so the caller pays the paying share
    /// alone.
    pub(crate) async fn preparation_weights(
        &self,
        anchor: BlockHash,
        bits: u32,
        previous_hash: BlockHash,
        share_version: u32,
        chain_store_handle: &ChainStoreHandle,
    ) -> Result<Option<Arc<PplnsWeights>>, ApiError> {
        let mut cache = Arc::clone(&self.preparation).lock_owned().await;
        if let Some(snapshot) = cache.as_ref()
            && (
                snapshot.anchor,
                snapshot.bits,
                snapshot.previous_hash,
                snapshot.share_version,
            ) == (anchor, bits, previous_hash, share_version)
        {
            return Ok(snapshot.weights.clone());
        }
        let window = Arc::clone(&self.window);
        let store = chain_store_handle.clone();
        tokio::task::spawn_blocking(move || {
            let mut window = window
                .write()
                .map_err(|_| ApiError::ServiceUnavailable("PPLNS window unavailable".into()))?;
            let difficulty =
                bitcoin_block_difficulty(CompactTarget::from_consensus(bits), window.network());
            let weights = match window.get_weights_from_start_hash(
                anchor,
                PayingBlock::new(difficulty, previous_hash, share_version),
                &store,
            ) {
                Ok(weights) => Some(Arc::new(weights)),
                Err(WindowError::PaysNoEntry { .. }) => None,
                Err(error) => return Err(window_error(error)),
            };
            *cache = Some(PreparationSnapshot {
                anchor,
                bits,
                previous_hash,
                share_version,
                weights: weights.clone(),
            });
            Ok(weights)
        })
        .await
        .map_err(|_| ApiError::ServiceUnavailable("PPLNS preparation task failed".into()))?
    }

    /// The window at `anchor`: the snapshot when it is for `anchor`,
    /// otherwise a new one built on a blocking thread, which replaces it. A
    /// build goes on when the request that started it is dropped, and the
    /// next request waits for it.
    async fn snapshot_at(
        &self,
        anchor: BlockHash,
        chain_store_handle: &ChainStoreHandle,
        cash_network: Option<BchShareNetwork>,
    ) -> Result<Arc<WindowSnapshot>, ApiError> {
        let mut newest = Arc::clone(&self.snapshot).lock_owned().await;
        if let Some(snapshot) = newest.as_ref()
            && snapshot.anchor == anchor
        {
            return Ok(Arc::clone(snapshot));
        }

        let window = Arc::clone(&self.window);
        let chain_store_handle = chain_store_handle.clone();
        tokio::task::spawn_blocking(move || {
            let snapshot = Arc::new(build_window_snapshot(
                &window,
                anchor,
                &chain_store_handle,
                cash_network,
            )?);
            *newest = Some(Arc::clone(&snapshot));
            Ok(snapshot)
        })
        .await
        .map_err(|error| ApiError::ServerError(format!("PPLNS window task failed: {error}")))?
    }
}

/// Read all of a snapshot at `anchor`, with its payees spelled for
/// `cash_network`. Blocks, so it runs on a blocking thread.
///
/// The two estimates end at the confirmed tip. The anchor may be above it,
/// and a snapshot is not read again once its anchor is confirmed.
fn build_window_snapshot(
    window: &RwLock<PplnsWindow>,
    anchor: BlockHash,
    chain_store_handle: &ChainStoreHandle,
    cash_network: Option<BchShareNetwork>,
) -> Result<WindowSnapshot, ApiError> {
    let credits = build_window_credits(window, anchor, chain_store_handle)?;
    let confirmed_tip = chain_store_handle.get_tip_height().map_err(|error| {
        ApiError::ServerError(format!("Failed to read the confirmed tip: {error}"))
    })?;
    Ok(WindowSnapshot {
        anchor,
        pool_hashrate: confirmed_tip
            .and_then(|tip_height| pool_hashrate(chain_store_handle, tip_height)),
        span_seconds: confirmed_tip
            .and_then(|tip_height| window_span_seconds(chain_store_handle, &credits, tip_height)),
        payees: payees_by_weight(&credits, cash_network),
        credits,
    })
}

/// Every payee `window_credits` lists, spelled for `cash_network`, most
/// weight first and then by address.
fn payees_by_weight(
    window_credits: &WindowCredits,
    cash_network: Option<BchShareNetwork>,
) -> Vec<Payee> {
    let mut payees: Vec<Payee> = window_credits
        .by_payout_address
        .iter()
        .map(|(address, credits)| Payee {
            address: payout_address_string(address, cash_network),
            weight: credits.weight,
            payout_level: credits.payout_level,
        })
        .collect();
    payees.sort_by(|left, right| {
        right
            .weight
            .cmp(&left.weight)
            .then_with(|| left.address.cmp(&right.address))
    });
    payees
}

/// Every miner's credits in the window at `anchor`.
fn build_window_credits(
    window: &RwLock<PplnsWindow>,
    anchor: BlockHash,
    chain_store_handle: &ChainStoreHandle,
) -> Result<WindowCredits, ApiError> {
    with_window_at(
        window,
        anchor,
        chain_store_handle,
        |window, paying_block| {
            window.get_window_credits_from_start_hash(
                anchor,
                paying_block,
                chain_store_handle,
                MAX_NUM_SHARES_IN_RESPONSE as usize,
            )
        },
    )
}

/// Walk the window once for `anchor`, under its write lock. Blocks, so it
/// runs on a blocking thread.
///
/// On Bitcoin Cash the window is sized by the paying block's difficulty and
/// pays the work on its BCH chain, and the next block has no header yet. The
/// anchor share's own bitcoin header carries the bits and the previous block
/// this node last mined on, which the next share carries too unless a new
/// bitcoin block arrives first, so `walk` is given the paying block they
/// make. The next share follows the anchor's share version too, except the
/// one share that switches the chain to the next version. The fixed Bitcoin
/// window does not read them.
fn with_window_at<T>(
    window: &RwLock<PplnsWindow>,
    anchor: BlockHash,
    chain_store_handle: &ChainStoreHandle,
    walk: impl FnOnce(&mut PplnsWindow, PayingBlock) -> Result<T, WindowError>,
) -> Result<T, ApiError> {
    let anchor_share = chain_store_handle
        .get_share_header(&anchor)
        .map_err(|error| {
            ApiError::ServerError(format!("Failed to read the anchor share: {error}"))
        })?;
    let anchor_header = anchor_share.bitcoin_header;
    let mut window = window
        .write()
        .map_err(|_| ApiError::ServerError("PPLNS window lock poisoned".to_string()))?;
    if window.is_empty() {
        return Err(ApiError::ServiceUnavailable(
            "PPLNS window is not loaded yet".to_string(),
        ));
    }
    let paying_block = PayingBlock::new(
        bitcoin_block_difficulty(anchor_header.bits, window.network()),
        anchor_header.prev_blockhash,
        anchor_share.share_version.version,
    );
    walk(&mut window, paying_block).map_err(window_error)
}

/// Which of a share header's two addresses a query names.
pub(super) enum MinerAddress {
    /// The payout address, `miner_bitcoin_address`.
    Payout(PayoutAddress),
    /// The share owner, `miner_address`: the share chain address.
    ShareOwner(ShareOwner),
}

/// Returns one miner's shares and weight in the PPLNS window the next share
/// this node mines would pay.
///
/// Accepts the payout address (a CashAddr with or without its prefix on
/// Bitcoin Cash, a Bitcoin address on Bitcoin) or the share chain address.
/// An address with nothing in the window gets zero counts and no shares.
pub(crate) async fn miner(
    State(state): State<Arc<AppState>>,
    Query(query): Query<MinerQuery>,
) -> Result<Json<MinerResponse>, ApiError> {
    let address = given(query.address.as_deref())
        .ok_or_else(|| ApiError::BadRequest("address is required".to_string()))?;
    let limit = query.limit.unwrap_or(MAX_NUM_SHARES_IN_RESPONSE);
    if !(1..=MAX_NUM_SHARES_IN_RESPONSE).contains(&limit) {
        return Err(ApiError::BadRequest(format!(
            "limit must be between 1 and {MAX_NUM_SHARES_IN_RESPONSE}, got {limit}"
        )));
    }
    Ok(Json(miner_report(&state, address, limit as usize).await?))
}

/// What `/miner` answers for `address`, listing at most `limit` shares.
/// Shared with the dashboard's miner page, so both read the same snapshot.
pub(crate) async fn miner_report(
    state: &AppState,
    address: &str,
    limit: usize,
) -> Result<MinerResponse, ApiError> {
    let miner = parse_miner(address, &state.app_config)?;

    let window_source = state.pplns_window.as_ref().ok_or_else(|| {
        ApiError::NotFound("This node does not pay from the share chain PPLNS window".to_string())
    })?;
    let anchor = state
        .chain_store_handle
        .get_mining_base()
        .map_err(|error| match error {
            StoreError::NotFound(_) => {
                ApiError::NotFound("No share chain tip to anchor the window on".to_string())
            }
            error => ApiError::ServerError(format!("Failed to get the mining base: {error}")),
        })?
        .blockhash;
    let snapshot = window_source
        .snapshot_at(
            anchor,
            &state.chain_store_handle,
            state.app_config.cash_network,
        )
        .await?;

    let mut response = build_response(
        &miner,
        anchor,
        &snapshot.credits,
        limit,
        &state.app_config,
        pool_blocks(state, snapshot.pool_hashrate),
        snapshot.span_seconds,
    );
    // The stratum-session window the dashboards' Hashrate figures read, so
    // this endpoint, the miner page and the miners page column all carry
    // the same number.
    let rate = state
        .metrics_handle
        .node_rates()
        .miners
        .get(&response.address)
        .copied();
    response.hashrate = rate.map(|stat| stat.hashrate);
    response.recent_window = rate.map(|stat| (stat.count, stat.span_secs));
    Ok(response)
}

/// Returns every payout address the current PPLNS window credits, with the
/// share of the next block's payout each would earn, paged.
///
/// Unlike `/miners`, which lists only the miners on this node, this lists
/// every payee in the window, including donation and fee recipients. The
/// expected payout is the payee's fraction of the current template's
/// coinbase value; without a template it is null and the rows still carry
/// their weights, fractions and payout levels.
pub(crate) async fn payouts(
    State(state): State<Arc<AppState>>,
    Query(query): Query<PayoutsQuery>,
) -> Result<Json<PayoutsResponse>, ApiError> {
    let window_source = state.pplns_window.as_ref().ok_or_else(|| {
        ApiError::NotFound("This node does not pay from the share chain PPLNS window".to_string())
    })?;
    let anchor = state
        .chain_store_handle
        .get_mining_base()
        .map_err(|error| match error {
            StoreError::NotFound(_) => {
                ApiError::NotFound("No share chain tip to anchor the window on".to_string())
            }
            error => ApiError::ServerError(format!("Failed to get the mining base: {error}")),
        })?
        .blockhash;
    let snapshot = window_source
        .snapshot_at(
            anchor,
            &state.chain_store_handle,
            state.app_config.cash_network,
        )
        .await?;
    let coinbase_value = template_coinbase_value(&state);
    let pool_blocks = pool_blocks(&state, snapshot.pool_hashrate);

    let paging = Paging::of(query.page, snapshot.payees.len());
    let rows = paging
        .slice(&snapshot.payees)
        .iter()
        .map(|payee| {
            let payout_fraction = fraction(payee.weight, snapshot.credits.window_weight);
            PayoutRow {
                address: payee.address.clone(),
                weight: payee.weight.to_string(),
                payout_fraction,
                payout_level: payee.payout_level,
                payout_level_satoshis: payee.payout_level.map(level_amount),
                expected_payout_satoshis: coinbase_value
                    .map(|coinbase_value| payout_fraction * coinbase_value as f64),
                expected_income_a_month: pool_blocks.map(|pool_blocks| {
                    expected_income_a_month(
                        payout_fraction * pool_blocks.coinbase_value as f64,
                        pool_blocks.blocks_per_second,
                    )
                }),
            }
        })
        .collect();

    Ok(Json(PayoutsResponse {
        anchor: anchor.to_string(),
        anchor_height: snapshot.credits.anchor_height,
        window: WindowSummary::of(&snapshot.credits),
        coinbase_value,
        total: snapshot.payees.len(),
        page: paging.page,
        pages: paging.pages,
        page_size: PAGE_SIZE,
        payees: rows,
    }))
}

/// The seconds between the oldest and the newest share of the window up to
/// `tip_height`, the confirmed tip's, from their header times on the
/// confirmed chain. `None` for a window of one such share, a newest share no
/// later than the oldest, or a height the confirmed chain does not have.
fn window_span_seconds(
    chain_store_handle: &ChainStoreHandle,
    window_credits: &WindowCredits,
    tip_height: u32,
) -> Option<u32> {
    let oldest_height = window_credits.oldest_height?;
    let newest_height = window_credits.newest_height?.min(tip_height);
    let header_time = |height: u32| {
        chain_store_handle
            .get_confirmed_headers_in_range(height, height)
            .ok()?
            .first()
            .map(|result| result.header.time)
    };
    let span = header_time(newest_height)?.checked_sub(header_time(oldest_height)?)?;
    (span > 0).then_some(span)
}

/// The pool's hashrate from the newest `POOL_HASHRATE_SHARES` confirmed
/// shares up to `tip_height`, as the job builder estimates it. `None` when
/// they give none.
fn pool_hashrate(chain_store_handle: &ChainStoreHandle, tip_height: u32) -> Option<f64> {
    let from_height = tip_height.saturating_sub(POOL_HASHRATE_SHARES - 1);
    let headers = chain_store_handle
        .get_confirmed_headers_in_range(from_height, tip_height)
        .ok()?;
    recent_pool_hashrate(&headers)
}

/// The coinbase value of the template this node mines, in satoshis. `None`
/// without a template.
fn template_coinbase_value(state: &AppState) -> Option<u64> {
    let job = state
        .tracker_handle
        .get_job(state.tracker_handle.get_latest_job_id())?;
    Some(job.blocktemplate.coinbasevalue)
}

/// The coinbase value of the template this node mines and the pool's blocks
/// a second: `pool_hashrate` against the template's target. `None` without a
/// template or a hashrate.
fn pool_blocks(state: &AppState, pool_hashrate: Option<f64>) -> Option<PoolBlocks> {
    let job = state
        .tracker_handle
        .get_job(state.tracker_handle.get_latest_job_id())?;
    let block_bits = CompactTarget::from_unprefixed_hex(&job.blocktemplate.bits).ok()?;
    Some(PoolBlocks {
        coinbase_value: job.blocktemplate.coinbasevalue,
        blocks_per_second: pool_blocks_per_second(pool_hashrate?, block_bits),
    })
}

/// Read `address` as either of the two addresses a share header carries,
/// for the chain this node mines. A share chain address is tried first: its
/// prefix and checksum keep it from also decoding as a payout.
fn parse_miner(address: &str, app_config: &AppConfig) -> Result<MinerAddress, ApiError> {
    match app_config.cash_network {
        Some(share_network) => parse_bitcoin_cash_miner(address, share_network),
        None => parse_bitcoin_miner(address, app_config.network),
    }
    .map_err(ApiError::BadRequest)
}

/// A `p2pool:`, `tp2pool:` or `rp2pool:` share address, or a CashAddr
/// payout. A payout's prefix (`bitcoincash:`, `bchtest:`, `bchreg:`) may be
/// left out, as in a stratum username; the network's prefix is then assumed
/// and the checksum still has to match it. The error says why it is neither.
pub(super) fn parse_bitcoin_cash_miner(
    address: &str,
    share_network: BchShareNetwork,
) -> Result<MinerAddress, String> {
    let share_error = match bch_share::parse(address, share_network) {
        Ok(share_address) => {
            return Ok(MinerAddress::ShareOwner(ShareOwner::CashP2pkh(
                share_address.hash,
            )));
        }
        Err(error) => error,
    };
    let cash_network = BitcoinCashNetwork::from_share_network(share_network);
    let prefixed_address = if address.contains(':') {
        address.to_string()
    } else {
        format!("{}:{address}", cash_network.cashaddr_prefix())
    };
    parse_payout_address(
        &prefixed_address,
        Chain::BitcoinCash,
        cash_network.legacy_network(),
        Some(cash_network),
    )
    .map(MinerAddress::Payout)
    .map_err(|payout_error| {
        format!(
            "Invalid address '{address}': not a share address ({share_error}) nor a payout address ({})",
            payout_error.message
        )
    })
}

/// A share chain address for `network`, or a Bitcoin payout address.
fn parse_bitcoin_miner(address: &str, network: Network) -> Result<MinerAddress, String> {
    let share_error = match parse_share_address(address, network) {
        Ok(share_address) => {
            return Ok(MinerAddress::ShareOwner(ShareOwner::from(
                share_address.witness_program(),
            )));
        }
        Err(error) => error,
    };
    parse_payout_address(address, Chain::Bitcoin, network, None)
        .map(MinerAddress::Payout)
        .map_err(|payout_error| {
            format!(
                "Invalid address '{address}': not a share address ({}) nor a payout address ({})",
                share_error.message, payout_error.message
            )
        })
}

/// Map a window failure to a response. A truncated window is this node's
/// cache falling short of the anchor, which the next anchor clears, and shares
/// or headers the window lacks may still arrive; a read failure is a server
/// error.
fn window_error(error: WindowError) -> ApiError {
    match error {
        WindowError::InsufficientEntries { .. }
        | WindowError::RightsHistoryTooShallow { .. }
        | WindowError::UnknownBchPrev { .. }
        | WindowError::MissingShares { .. }
        | WindowError::PaysNoEntry { .. } => ApiError::ServiceUnavailable(error.to_string()),
        WindowError::ReadFailure(_) => {
            ApiError::ServerError(format!("Failed to read the PPLNS window: {error}"))
        }
    }
}

/// Shape a miner's credits for the wire, listing at most `limit` shares and
/// rendering every address for this node's chain. A miner the window does
/// not credit gets zeros. With `pool_blocks` the miner's expected income and
/// payments a month at its payout level are estimated from its payout
/// fraction of the template's coinbase value, and with `window_span_seconds`
/// too, its monthly swing.
fn build_response(
    miner: &MinerAddress,
    anchor: BlockHash,
    window_credits: &WindowCredits,
    limit: usize,
    app_config: &AppConfig,
    pool_blocks: Option<PoolBlocks>,
    window_span_seconds: Option<u32>,
) -> MinerResponse {
    let (address, address_type, miner_credits) = match miner {
        MinerAddress::Payout(address) => (
            payout_address_string(address, app_config.cash_network),
            "payout",
            window_credits.of_payout_address(address),
        ),
        MinerAddress::ShareOwner(owner) => (
            to_address_string(owner, app_config.network, app_config.cash_network),
            "share",
            window_credits.by_share_owner.get(owner),
        ),
    };
    let no_credits = MinerCredits::default();
    let miner_credits = miner_credits.unwrap_or(&no_credits);
    let shares = miner_credits
        .credits
        .iter()
        .take(limit)
        .map(|credit| miner_share(credit, app_config.cash_network))
        .collect();
    let payout_fraction = fraction(miner_credits.weight, window_credits.window_weight);
    let drawn_fraction = fraction(miner_credits.drawn_weight, window_credits.window_weight);
    let expected_payments_a_month =
        miner_credits
            .payout_level
            .zip(pool_blocks)
            .map(|(level, pool_blocks)| {
                expected_payments_a_month(
                    drawn_fraction * pool_blocks.coinbase_value as f64,
                    level,
                    pool_blocks.blocks_per_second,
                )
            });
    let expected_income_a_month = pool_blocks.map(|pool_blocks| {
        expected_income_a_month(
            payout_fraction * pool_blocks.coinbase_value as f64,
            pool_blocks.blocks_per_second,
        )
    });
    let monthly_swing =
        pool_blocks
            .zip(window_span_seconds)
            .and_then(|(pool_blocks, span_seconds)| {
                miner_monthly_swing(miner_credits, drawn_fraction, pool_blocks, span_seconds)
            });

    MinerResponse {
        address,
        address_type,
        anchor: anchor.to_string(),
        anchor_height: window_credits.anchor_height,
        window: WindowSummary::of(window_credits),
        share_count: miner_credits.share_count,
        uncle_count: miner_credits.uncle_count,
        weak_share_count: miner_credits.weak_share_count,
        weight: miner_credits.weight.to_string(),
        share_fraction: fraction(
            miner_credits.share_count as u128,
            window_credits.window_share_count as u128,
        ),
        payout_fraction,
        payout_level: miner_credits.payout_level,
        payout_level_satoshis: miner_credits.payout_level.map(level_amount),
        expected_payments_a_month,
        expected_income_a_month,
        monthly_swing,
        hashrate: None,
        recent_window: None,
        shares,
    }
}

/// The monthly swing of a miner with `miner_credits` of a window spanning
/// `span_seconds`, on the pool's `pool_blocks`
/// ([`MinerResponse::monthly_swing`]). The draw adds its own swing only when
/// the slice of a block that is drawn, `drawn_fraction` of it, is below the
/// miner's payout level.
fn miner_monthly_swing(
    miner_credits: &MinerCredits,
    drawn_fraction: f64,
    pool_blocks: PoolBlocks,
    span_seconds: u32,
) -> Option<f64> {
    let credits =
        miner_credits.share_count + miner_credits.uncle_count + miner_credits.weak_share_count;
    let amount_per_block = drawn_fraction * pool_blocks.coinbase_value as f64;
    let draw_payments_a_month = miner_credits
        .payout_level
        .filter(|level| amount_per_block < level_amount(*level) as f64)
        .map(|level| {
            expected_payments_a_month(amount_per_block, level, pool_blocks.blocks_per_second)
        });
    monthly_swing(
        credits_a_month(credits, span_seconds)?,
        pool_blocks.blocks_per_second * MONTH_SECONDS,
        draw_payments_a_month,
    )
}

/// The satoshis a month a payee earning `amount_per_block` of each pool
/// block expects, when the pool finds `blocks_per_second` blocks a second.
fn expected_income_a_month(amount_per_block: f64, blocks_per_second: f64) -> f64 {
    amount_per_block * blocks_per_second * MONTH_SECONDS
}

/// `credits` in a window spanning `span_seconds`, scaled to a month. `None`
/// for a span of zero.
fn credits_a_month(credits: usize, span_seconds: u32) -> Option<f64> {
    (span_seconds > 0).then(|| credits as f64 * MONTH_SECONDS / f64::from(span_seconds))
}

/// How far a month's income strays from its mean, as a fraction of it:
/// `sqrt(1 / credits + 1 / blocks)` for a miner's credits and the pool's
/// blocks a month, plus `1 / payments` under the root for the payments a
/// month the draw pays it, when its slices are drawn. `None` when any of
/// them is not positive.
fn monthly_swing(
    credits_a_month: f64,
    blocks_a_month: f64,
    draw_payments_a_month: Option<f64>,
) -> Option<f64> {
    if credits_a_month <= 0.0 || blocks_a_month <= 0.0 {
        return None;
    }
    let draw_variance = match draw_payments_a_month {
        Some(payments) if payments > 0.0 => 1.0 / payments,
        Some(_) => return None,
        None => 0.0,
    };
    Some((1.0 / credits_a_month + 1.0 / blocks_a_month + draw_variance).sqrt())
}

/// One credit as the wire shows it.
fn miner_share(credit: &WindowCredit, cash_network: Option<BchShareNetwork>) -> MinerShare {
    MinerShare {
        blockhash: credit.blockhash.to_string(),
        height: credit.height,
        nephew: credit.nephew.map(|nephew| nephew.to_string()),
        difficulty: credit.difficulty.to_string(),
        weight: credit.weight.to_string(),
        payout_address: payout_address_string(&credit.payout_address, cash_network),
        weak_count: credit.weak_count,
        weak_shares: credit.weak_shares,
    }
}

/// `part / whole` as a float, or zero for an empty whole.
fn fraction(part: u128, whole: u128) -> f64 {
    if whole == 0 {
        0.0
    } else {
        part as f64 / whole as f64
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::server::{AppConfig, AppState};
    use crate::api::store_read::{MAX_CONCURRENT_STORE_READS, STORE_READ_WAIT, StoreReadLimit};
    use axum::extract::{Query, State};
    use p2poolv2_lib::accounting::payout::payout_levels::MIN_PAYOUT_LEVEL;
    use p2poolv2_lib::accounting::stats::metrics;
    use p2poolv2_lib::address::bch_share::BchShareAddress;
    use p2poolv2_lib::config::example_donation_cashaddr;
    use p2poolv2_lib::monitoring_events::create_monitoring_event_channel;
    use p2poolv2_lib::node::actor::NodeHandle;
    use p2poolv2_lib::shares::share_block::ShareBlock;
    use p2poolv2_lib::shares::share_version::BCH_SHARE_VERSION;
    use p2poolv2_lib::stratum::work::tracker::start_tracker_actor;
    use p2poolv2_lib::test_utils::{
        PUBKEY_G, TestShareBlockBuilder, genesis_for_tests, setup_test_chain_store_handle,
    };

    use axum::Json;
    use bitcoin::hashes::Hash;
    use bitcoin::script::Builder;
    use bitcoin::{Address, PubkeyHash};
    use p2poolv2_lib::address::share_owner::ShareOwner as WalletOwner;
    use p2poolv2_lib::shares::bch_coinbase::BchCoinbase;
    use p2poolv2_lib::shares::merge_mining::MergeMiningCommitment;
    use p2poolv2_lib::shares::share_commitment::ShareCommitment;
    use p2poolv2_lib::stratum::sv2::preparation::prepare_coinbase;
    use p2poolv2_lib::test_utils::{test_bch_job_token_and_template, test_share_chain_id};
    use std::collections::HashMap;
    use tokio::sync::oneshot;

    /// Hash of the Bitcoin Cash share owner the BCH test genesis names.
    const CASH_SHARE_HASH: [u8; 20] = [0x22; 20];

    async fn build_test_state(
        network: Network,
        cash_network: Option<BchShareNetwork>,
        pplns_window: Option<Arc<RwLock<PplnsWindow>>>,
    ) -> (Arc<AppState>, tempfile::TempDir) {
        let (chain_store_handle, temp_dir) = setup_test_chain_store_handle(true).await;
        let metrics_temp = tempfile::tempdir().unwrap();
        let metrics_handle =
            metrics::start_metrics(metrics_temp.path().to_str().unwrap().to_string())
                .await
                .unwrap();
        let state = Arc::new(AppState {
            app_config: AppConfig {
                network,
                cash_network,
                cors_allowed: false,
            },
            chain_store_handle,
            metrics_handle,
            tracker_handle: start_tracker_actor(),
            node_handle: NodeHandle::new_for_test(),
            monitoring_event_sender: create_monitoring_event_channel(),
            auth_user: None,
            auth_token: None,
            sv2_port: None,
            sv2_pubkey: None,
            node_fee_bp: 0,
            donation_bp: 0,
            pplns_window: pplns_window.map(|window| Arc::new(MinerWindowSource::new(window))),
            out_of_band: None,
            store_reads: StoreReadLimit::new(MAX_CONCURRENT_STORE_READS, STORE_READ_WAIT),
        });
        (state, temp_dir)
    }

    /// Confirm `share` on top of the chain, as the organise worker would.
    async fn confirm_share(state: &AppState, share: &ShareBlock) {
        state
            .chain_store_handle
            .add_share_block_and_organise_header(share.clone())
            .await
            .unwrap();
        state
            .chain_store_handle
            .mark_block_valid(share.block_hash())
            .await
            .unwrap();
        state.chain_store_handle.organise_block().await.unwrap();
    }

    /// Bring the shared window up to the confirmed tip, as the organise
    /// worker does after each promotion.
    fn update_window(state: &AppState) {
        state
            .pplns_window
            .as_ref()
            .unwrap()
            .window
            .write()
            .unwrap()
            .update(&state.chain_store_handle)
            .unwrap();
    }

    fn query(address: &str) -> Query<MinerQuery> {
        Query(MinerQuery {
            address: Some(address.to_string()),
            limit: None,
        })
    }

    /// A chipnet genesis paying the chipnet donation CashAddr, owned by
    /// `CASH_SHARE_HASH`, at the lowest payout level a Bitcoin Cash share may
    /// carry. It starts from a Bitcoin share, so the cash level is set here.
    fn bitcoin_cash_genesis() -> ShareBlock {
        let mut genesis = genesis_for_tests();
        genesis.header.miner_bitcoin_address = parse_payout_address(
            example_donation_cashaddr(BitcoinCashNetwork::Chipnet),
            Chain::BitcoinCash,
            BitcoinCashNetwork::Chipnet.legacy_network(),
            Some(BitcoinCashNetwork::Chipnet),
        )
        .unwrap();
        genesis.header.miner_address = ShareOwner::CashP2pkh(CASH_SHARE_HASH);
        genesis.header.asert_bits = genesis.header.bits;
        genesis.header.wanted_bits = genesis.header.bits;
        genesis.header.band_cap = p2poolv2_lib::shares::band::BAND_CAP_UNIT;
        genesis.header.payout_level =
            p2poolv2_lib::accounting::payout::payout_levels::MIN_PAYOUT_LEVEL;
        genesis
    }

    #[tokio::test]
    async fn bitcoin_payout_address_reports_its_shares_and_fractions() {
        let window = Arc::new(RwLock::new(PplnsWindow::new(Network::Signet)));
        let (state, _temp_dir) = build_test_state(Network::Signet, None, Some(window)).await;
        let genesis = genesis_for_tests();
        let genesis_payout = genesis.header.miner_bitcoin_address.to_string();
        state
            .chain_store_handle
            .init_or_setup_genesis(genesis.clone())
            .await
            .unwrap();
        let share = TestShareBlockBuilder::new()
            .prev_share_blockhash(genesis.block_hash().to_string())
            .miner_pubkey(PUBKEY_G)
            .build();
        confirm_share(&state, &share).await;
        update_window(&state);

        let response = miner(State(state), query(&genesis_payout)).await.unwrap().0;

        assert_eq!(response.address, genesis_payout);
        assert_eq!(response.address_type, "payout");
        assert_eq!(response.anchor, share.block_hash().to_string());
        assert_eq!(response.anchor_height, 1);
        assert_eq!(response.window.newest_height, Some(1));
        assert_eq!(response.window.oldest_height, Some(0));
        assert_eq!(response.window.share_count, 2);
        assert_eq!(response.share_count, 1);
        assert_eq!(response.uncle_count, 0);
        assert_eq!(response.share_fraction, 0.5);
        assert_eq!(response.payout_fraction, 0.5);
        assert_eq!(response.shares.len(), 1);
        assert_eq!(
            response.shares[0].blockhash,
            genesis.block_hash().to_string()
        );
        assert_eq!(response.shares[0].height, 0);
        assert_eq!(response.shares[0].nephew, None);
        assert_eq!(response.shares[0].weight, response.weight);
        assert_eq!(response.shares[0].payout_address, genesis_payout);
    }

    #[tokio::test]
    async fn bitcoin_share_address_matches_the_share_owner() {
        let window = Arc::new(RwLock::new(PplnsWindow::new(Network::Signet)));
        let (state, _temp_dir) = build_test_state(Network::Signet, None, Some(window)).await;
        let genesis = genesis_for_tests();
        state
            .chain_store_handle
            .init_or_setup_genesis(genesis.clone())
            .await
            .unwrap();
        let share = TestShareBlockBuilder::new()
            .prev_share_blockhash(genesis.block_hash().to_string())
            .miner_pubkey(PUBKEY_G)
            .build();
        confirm_share(&state, &share).await;
        update_window(&state);
        let share_address = to_address_string(&share.header.miner_address, Network::Signet, None);

        let response = miner(State(state), query(&share_address)).await.unwrap().0;

        assert!(
            share_address.starts_with("sp2pool1"),
            "expected a signet share address, got {share_address}"
        );
        assert_eq!(response.address, share_address);
        assert_eq!(response.address_type, "share");
        assert_eq!(response.share_count, 1);
        assert_eq!(response.shares.len(), 1);
        assert_eq!(response.shares[0].blockhash, share.block_hash().to_string());
        assert_eq!(response.shares[0].height, 1);
        assert_eq!(
            response.shares[0].payout_address,
            share.header.miner_bitcoin_address.to_string()
        );
    }

    #[tokio::test]
    async fn preparation_uses_exact_selected_bits_and_refuses_tip_or_identity_changes() {
        let window = Arc::new(RwLock::new(PplnsWindow::new(Network::Signet)));
        let (state, _temp_dir) = build_test_state(
            BitcoinCashNetwork::Chipnet.legacy_network(),
            Some(BchShareNetwork::Chipnet),
            Some(window),
        )
        .await;
        let genesis = bitcoin_cash_genesis();
        state
            .chain_store_handle
            .init_or_setup_genesis(genesis.clone())
            .await
            .unwrap();
        update_window(&state);
        state
            .tracker_handle
            .set_share_chain_id(test_share_chain_id());
        let (mut token, template) = test_bch_job_token_and_template();
        state.tracker_handle.insert_job(
            Arc::clone(&template),
            String::new(),
            String::new(),
            None,
            0,
            vec![],
            state.tracker_handle.get_latest_job_id(),
        );
        token[33..65].copy_from_slice(genesis.block_hash().as_byte_array());
        let payout = example_donation_cashaddr(BitcoinCashNetwork::Chipnet);
        let owner = BchShareAddress {
            network: BchShareNetwork::Chipnet,
            hash: CASH_SHARE_HASH,
        }
        .encode();
        let head = Builder::new()
            .push_int(i64::from(template.height))
            .into_bytes();
        // The node writes the tag after the head, with the chain line of its
        // share chain.
        let prefix = Builder::new()
            .push_int(i64::from(template.height))
            .push_slice(b"P2Poolv2\x0fminer\x0fKnuth 1.7.0\x0fzg690z")
            .into_bytes();
        let mut body = serde_json::json!({"version":2,"token":hex::encode(&token),"payout":payout,
            "share_owner":owner,"height":template.height,"nbits":u32::from_str_radix(&template.bits,16).unwrap(),
            "previous_hash":template.previousblockhash,"coinbase_value":template.coinbasevalue,"script_head":hex::encode(&head),
            "operator_name":"miner","node_subversion":"/Knuth:1.7.0/",
            "auxiliary":{"root":vec![0u8;32],"height":0,"salt":0}});
        let response = super::super::jd_prepare::prepare(
            State(Arc::clone(&state)),
            Json(serde_json::from_value(body.clone()).unwrap()),
        )
        .await
        .unwrap();
        let response = serde_json::to_value(response.0).unwrap();
        let bits = u32::from_str_radix(&template.bits, 16).unwrap();
        let weights = state
            .pplns_window
            .as_ref()
            .unwrap()
            .preparation_weights(
                genesis.block_hash(),
                bits,
                template.previousblockhash.parse().unwrap(),
                BCH_SHARE_VERSION,
                &state.chain_store_handle,
            )
            .await
            .unwrap()
            .unwrap();
        let commitment = ShareCommitment::from_mining_job_token(
            &token,
            genesis.header.miner_bitcoin_address.clone(),
            WalletOwner::CashP2pkh(CASH_SHARE_HASH),
        )
        .unwrap();
        let expected = prepare_coinbase(
            &token,
            commitment,
            &weights,
            template.coinbasevalue,
            template.height,
            BchCoinbase {
                prefix: prefix.clone(),
                merge_mining: MergeMiningCommitment::empty(),
            },
        )
        .unwrap();
        assert_eq!(response["version"], 2);
        assert_eq!(response["script_prefix"], hex::encode(&prefix));
        assert_eq!(response["coinbase_prefix"], hex::encode(expected.prefix));
        assert_eq!(response["coinbase_suffix"], hex::encode(expected.suffix));
        body["version"] = serde_json::json!(1);
        assert!(
            super::super::jd_prepare::prepare(
                State(Arc::clone(&state)),
                Json(serde_json::from_value(body.clone()).unwrap())
            )
            .await
            .is_err()
        );
        body["version"] = serde_json::json!(2);
        body["previous_hash"] = serde_json::json!("00".repeat(32));
        assert!(
            super::super::jd_prepare::prepare(
                State(Arc::clone(&state)),
                Json(serde_json::from_value(body.clone()).unwrap())
            )
            .await
            .is_err()
        );
        body["previous_hash"] = serde_json::json!(template.previousblockhash);
        body["nbits"] = serde_json::json!(bits ^ 1);
        assert!(
            super::super::jd_prepare::prepare(
                State(Arc::clone(&state)),
                Json(serde_json::from_value(body.clone()).unwrap())
            )
            .await
            .is_err()
        );
        body["nbits"] = serde_json::json!(bits);
        body["share_owner"] = serde_json::json!("p2pool:wrong-network");
        assert!(
            super::super::jd_prepare::prepare(
                State(state),
                Json(serde_json::from_value(body).unwrap())
            )
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn bitcoin_cash_payout_address_with_prefix() {
        let window = Arc::new(RwLock::new(PplnsWindow::new(Network::Signet)));
        let (state, _temp_dir) = build_test_state(
            BitcoinCashNetwork::Chipnet.legacy_network(),
            Some(BchShareNetwork::Chipnet),
            Some(window),
        )
        .await;
        let genesis = bitcoin_cash_genesis();
        state
            .chain_store_handle
            .init_or_setup_genesis(genesis.clone())
            .await
            .unwrap();
        update_window(&state);
        let cashaddr = example_donation_cashaddr(BitcoinCashNetwork::Chipnet);

        let response = miner(State(state), query(cashaddr)).await.unwrap().0;

        assert_eq!(response.address, cashaddr);
        assert_eq!(response.address_type, "payout");
        assert_eq!(response.window.share_count, 1);
        assert_eq!(response.share_count, 1);
        assert_eq!(response.payout_fraction, 1.0);
        assert_eq!(
            response.shares[0].blockhash,
            genesis.block_hash().to_string()
        );
        assert_eq!(response.shares[0].payout_address, cashaddr);
    }

    #[tokio::test]
    async fn bitcoin_cash_payout_address_without_prefix() {
        let window = Arc::new(RwLock::new(PplnsWindow::new(Network::Signet)));
        let (state, _temp_dir) = build_test_state(
            BitcoinCashNetwork::Chipnet.legacy_network(),
            Some(BchShareNetwork::Chipnet),
            Some(window),
        )
        .await;
        state
            .chain_store_handle
            .init_or_setup_genesis(bitcoin_cash_genesis())
            .await
            .unwrap();
        update_window(&state);
        let cashaddr = example_donation_cashaddr(BitcoinCashNetwork::Chipnet);
        let without_prefix = cashaddr.strip_prefix("bchtest:").unwrap();

        let response = miner(State(state), query(without_prefix)).await.unwrap().0;

        assert_eq!(response.address, cashaddr);
        assert_eq!(response.address_type, "payout");
        assert_eq!(response.share_count, 1);
    }

    #[tokio::test]
    async fn bitcoin_cash_share_address_matches_the_share_owner() {
        let window = Arc::new(RwLock::new(PplnsWindow::new(Network::Signet)));
        let (state, _temp_dir) = build_test_state(
            BitcoinCashNetwork::Chipnet.legacy_network(),
            Some(BchShareNetwork::Chipnet),
            Some(window),
        )
        .await;
        state
            .chain_store_handle
            .init_or_setup_genesis(bitcoin_cash_genesis())
            .await
            .unwrap();
        update_window(&state);
        let share_address =
            BchShareAddress::new(BchShareNetwork::Chipnet, CASH_SHARE_HASH).encode();

        let response = miner(State(state), query(&share_address)).await.unwrap().0;

        assert!(
            share_address.starts_with("tp2pool:"),
            "expected a chipnet share address, got {share_address}"
        );
        assert_eq!(response.address, share_address);
        assert_eq!(response.address_type, "share");
        assert_eq!(response.share_count, 1);
        assert_eq!(
            response.shares[0].payout_address,
            example_donation_cashaddr(BitcoinCashNetwork::Chipnet)
        );
    }

    #[tokio::test]
    async fn bitcoin_cash_share_address_for_another_network_is_rejected() {
        let window = Arc::new(RwLock::new(PplnsWindow::new(Network::Signet)));
        let (state, _temp_dir) = build_test_state(
            BitcoinCashNetwork::Chipnet.legacy_network(),
            Some(BchShareNetwork::Chipnet),
            Some(window),
        )
        .await;
        let mainnet_share_address =
            BchShareAddress::new(BchShareNetwork::Mainnet, CASH_SHARE_HASH).encode();

        let result = miner(State(state), query(&mainnet_share_address)).await;

        assert!(matches!(result, Err(ApiError::BadRequest(_))));
    }

    #[tokio::test]
    async fn bitcoin_cash_payout_for_another_network_is_rejected() {
        let window = Arc::new(RwLock::new(PplnsWindow::new(Network::Signet)));
        let (state, _temp_dir) = build_test_state(
            BitcoinCashNetwork::Chipnet.legacy_network(),
            Some(BchShareNetwork::Chipnet),
            Some(window),
        )
        .await;
        let mainnet_cashaddr = example_donation_cashaddr(BitcoinCashNetwork::Mainnet);

        let result = miner(State(state), query(mainnet_cashaddr)).await;

        assert!(matches!(result, Err(ApiError::BadRequest(_))));
    }

    #[tokio::test]
    async fn unknown_address_gets_an_empty_view_of_the_window() {
        let window = Arc::new(RwLock::new(PplnsWindow::new(Network::Signet)));
        let (state, _temp_dir) = build_test_state(Network::Signet, None, Some(window)).await;
        state
            .chain_store_handle
            .init_or_setup_genesis(genesis_for_tests())
            .await
            .unwrap();
        update_window(&state);

        let response = miner(
            State(state),
            query("tb1q3udk7r26qs32ltf9nmqrjaaa7tr55qmkk30q5d"),
        )
        .await
        .unwrap()
        .0;

        assert_eq!(response.address_type, "payout");
        assert_eq!(response.window.share_count, 1);
        assert_ne!(response.window.weight, "0");
        assert_eq!(response.share_count, 0);
        assert_eq!(response.uncle_count, 0);
        assert_eq!(response.weight, "0");
        assert_eq!(response.share_fraction, 0.0);
        assert_eq!(response.payout_fraction, 0.0);
        assert!(response.shares.is_empty());
    }

    #[tokio::test]
    async fn malformed_address_is_rejected() {
        let window = Arc::new(RwLock::new(PplnsWindow::new(Network::Signet)));
        let (state, _temp_dir) = build_test_state(Network::Signet, None, Some(window)).await;

        let result = miner(State(state), query("not-an-address")).await;

        assert!(matches!(result, Err(ApiError::BadRequest(_))));
    }

    #[tokio::test]
    async fn malformed_cashaddr_is_rejected() {
        let window = Arc::new(RwLock::new(PplnsWindow::new(Network::Signet)));
        let (state, _temp_dir) = build_test_state(
            BitcoinCashNetwork::Chipnet.legacy_network(),
            Some(BchShareNetwork::Chipnet),
            Some(window),
        )
        .await;

        // The chipnet donation CashAddr with its last checksum character changed.
        let result = miner(
            State(state),
            query("bchtest:qze95tc2dqrnltvxfa5yhunwx5952f34fv28vandn3"),
        )
        .await;

        assert!(matches!(result, Err(ApiError::BadRequest(_))));
    }

    #[tokio::test]
    async fn bitcoin_address_for_another_network_is_rejected() {
        let window = Arc::new(RwLock::new(PplnsWindow::new(Network::Signet)));
        let (state, _temp_dir) = build_test_state(Network::Signet, None, Some(window)).await;

        let result = miner(
            State(state),
            query("bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq"),
        )
        .await;

        assert!(matches!(result, Err(ApiError::BadRequest(_))));
    }

    #[tokio::test]
    async fn missing_address_is_rejected() {
        let window = Arc::new(RwLock::new(PplnsWindow::new(Network::Signet)));
        let (state, _temp_dir) = build_test_state(Network::Signet, None, Some(window)).await;

        let result = miner(
            State(state),
            Query(MinerQuery {
                address: None,
                limit: None,
            }),
        )
        .await;

        assert!(matches!(result, Err(ApiError::BadRequest(_))));
    }

    #[tokio::test]
    async fn limit_above_max_is_rejected() {
        let window = Arc::new(RwLock::new(PplnsWindow::new(Network::Signet)));
        let (state, _temp_dir) = build_test_state(Network::Signet, None, Some(window)).await;

        let result = miner(
            State(state),
            Query(MinerQuery {
                address: Some("tb1q3udk7r26qs32ltf9nmqrjaaa7tr55qmkk30q5d".to_string()),
                limit: Some(MAX_NUM_SHARES_IN_RESPONSE + 1),
            }),
        )
        .await;

        assert!(matches!(result, Err(ApiError::BadRequest(_))));
    }

    #[tokio::test]
    async fn limit_caps_the_listed_shares_but_not_the_counts() {
        let window = Arc::new(RwLock::new(PplnsWindow::new(Network::Signet)));
        let (state, _temp_dir) = build_test_state(Network::Signet, None, Some(window)).await;
        let genesis = genesis_for_tests();
        let genesis_payout = genesis.header.miner_bitcoin_address.to_string();
        state
            .chain_store_handle
            .init_or_setup_genesis(genesis.clone())
            .await
            .unwrap();
        // Same default miner as the genesis.
        let share = TestShareBlockBuilder::new()
            .prev_share_blockhash(genesis.block_hash().to_string())
            .build();
        confirm_share(&state, &share).await;
        update_window(&state);

        let response = miner(
            State(state),
            Query(MinerQuery {
                address: Some(genesis_payout),
                limit: Some(1),
            }),
        )
        .await
        .unwrap()
        .0;

        assert_eq!(response.share_count, 2);
        assert_eq!(response.payout_fraction, 1.0);
        assert_eq!(response.shares.len(), 1);
        assert_eq!(response.shares[0].blockhash, share.block_hash().to_string());
    }

    #[tokio::test]
    async fn node_without_share_chain_window_returns_not_found() {
        let (state, _temp_dir) = build_test_state(Network::Signet, None, None).await;
        state
            .chain_store_handle
            .init_or_setup_genesis(genesis_for_tests())
            .await
            .unwrap();

        let result = miner(
            State(state),
            query("tb1q3udk7r26qs32ltf9nmqrjaaa7tr55qmkk30q5d"),
        )
        .await;

        assert!(matches!(result, Err(ApiError::NotFound(_))));
    }

    #[tokio::test]
    async fn window_not_loaded_yet_returns_service_unavailable() {
        let window = Arc::new(RwLock::new(PplnsWindow::new(Network::Signet)));
        let (state, _temp_dir) = build_test_state(Network::Signet, None, Some(window)).await;
        state
            .chain_store_handle
            .init_or_setup_genesis(genesis_for_tests())
            .await
            .unwrap();

        let result = miner(
            State(state),
            query("tb1q3udk7r26qs32ltf9nmqrjaaa7tr55qmkk30q5d"),
        )
        .await;

        assert!(matches!(result, Err(ApiError::ServiceUnavailable(_))));
    }

    /// After the first request at an anchor the window is replaced by an
    /// empty one. Rebuilding would now answer 503, so a second request at the
    /// same anchor, for another address, can only succeed from the snapshot:
    /// it neither walks nor locks the window.
    #[tokio::test]
    async fn a_second_request_at_the_same_anchor_reuses_the_snapshot() {
        let window = Arc::new(RwLock::new(PplnsWindow::new(Network::Signet)));
        let (state, _temp_dir) =
            build_test_state(Network::Signet, None, Some(Arc::clone(&window))).await;
        let genesis = genesis_for_tests();
        let genesis_payout = genesis.header.miner_bitcoin_address.to_string();
        let genesis_share_address =
            to_address_string(&genesis.header.miner_address, Network::Signet, None);
        state
            .chain_store_handle
            .init_or_setup_genesis(genesis)
            .await
            .unwrap();
        update_window(&state);
        let first = miner(State(Arc::clone(&state)), query(&genesis_payout))
            .await
            .unwrap()
            .0;

        *window.write().unwrap() = PplnsWindow::new(Network::Signet);
        let second = miner(State(state), query(&genesis_share_address))
            .await
            .unwrap()
            .0;

        assert_eq!(second.anchor, first.anchor);
        assert_eq!(second.window.weight, first.window.weight);
        assert_eq!(second.address_type, "share");
        assert_eq!(second.share_count, 1);
    }

    #[tokio::test]
    async fn a_new_anchor_rebuilds_the_snapshot() {
        let window = Arc::new(RwLock::new(PplnsWindow::new(Network::Signet)));
        let (state, _temp_dir) = build_test_state(Network::Signet, None, Some(window)).await;
        let genesis = genesis_for_tests();
        let genesis_payout = genesis.header.miner_bitcoin_address.to_string();
        state
            .chain_store_handle
            .init_or_setup_genesis(genesis.clone())
            .await
            .unwrap();
        update_window(&state);
        let first = miner(State(Arc::clone(&state)), query(&genesis_payout))
            .await
            .unwrap()
            .0;
        let share = TestShareBlockBuilder::new()
            .prev_share_blockhash(genesis.block_hash().to_string())
            .miner_pubkey(PUBKEY_G)
            .build();
        confirm_share(&state, &share).await;
        update_window(&state);

        let second = miner(State(state), query(&genesis_payout)).await.unwrap().0;

        assert_eq!(first.anchor_height, 0);
        assert_eq!(first.window.share_count, 1);
        assert_eq!(second.anchor, share.block_hash().to_string());
        assert_eq!(second.anchor_height, 1);
        assert_eq!(second.window.share_count, 2);
        assert_eq!(second.payout_fraction, 0.5);
    }

    /// A walk holds the window's write lock, which every job needs. One whose
    /// client hangs up goes on, keeps the snapshot's lock until it has stored
    /// what it found, and so serves the next request instead of leaving it to
    /// start another walk.
    #[tokio::test]
    async fn a_walk_outlives_the_request_that_started_it() {
        let window = Arc::new(RwLock::new(PplnsWindow::new(Network::Signet)));
        let (state, _temp_dir) =
            build_test_state(Network::Signet, None, Some(Arc::clone(&window))).await;
        let genesis = genesis_for_tests();
        let anchor = genesis.block_hash();
        state
            .chain_store_handle
            .init_or_setup_genesis(genesis)
            .await
            .unwrap();
        update_window(&state);
        let source = Arc::clone(state.pplns_window.as_ref().unwrap());
        let (window_taken, taken) = oneshot::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let job = tokio::task::spawn_blocking(move || {
            let _window = window.write().unwrap();
            window_taken.send(()).unwrap();
            released.recv().unwrap();
        });
        taken.await.unwrap();

        let asked = Arc::clone(&source);
        let store = state.chain_store_handle.clone();
        let request =
            tokio::spawn(async move { asked.snapshot_at(anchor, &store, None).await.map(|_| ()) });
        while source.snapshot.try_lock().is_ok() {
            tokio::task::yield_now().await;
        }
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled());

        assert!(
            source.snapshot.try_lock().is_err(),
            "the walk goes on, so the next request must wait for it"
        );
        release.send(()).unwrap();
        job.await.unwrap();
        assert_eq!(
            source.snapshot.lock().await.as_ref().unwrap().anchor,
            anchor
        );
    }

    /// As with a snapshot, a preparation's walk is not lost with its client.
    #[tokio::test]
    async fn a_preparation_walk_outlives_the_request_that_started_it() {
        let window = Arc::new(RwLock::new(PplnsWindow::new(Network::Signet)));
        let (state, _temp_dir) =
            build_test_state(Network::Signet, None, Some(Arc::clone(&window))).await;
        let genesis = genesis_for_tests();
        let anchor = genesis.block_hash();
        let bits = genesis.header.bitcoin_header.bits.to_consensus();
        let previous_hash = genesis.header.bitcoin_header.prev_blockhash;
        let share_version = genesis.header.share_version.version;
        state
            .chain_store_handle
            .init_or_setup_genesis(genesis)
            .await
            .unwrap();
        update_window(&state);
        let source = Arc::clone(state.pplns_window.as_ref().unwrap());
        let (window_taken, taken) = oneshot::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let job = tokio::task::spawn_blocking(move || {
            let _window = window.write().unwrap();
            window_taken.send(()).unwrap();
            released.recv().unwrap();
        });
        taken.await.unwrap();

        let asked = Arc::clone(&source);
        let store = state.chain_store_handle.clone();
        let request = tokio::spawn(async move {
            asked
                .preparation_weights(anchor, bits, previous_hash, share_version, &store)
                .await
                .map(|_| ())
        });
        while source.preparation.try_lock().is_ok() {
            tokio::task::yield_now().await;
        }
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled());

        assert!(
            source.preparation.try_lock().is_err(),
            "the walk goes on, so the next request must wait for it"
        );
        release.send(()).unwrap();
        job.await.unwrap();
        assert_eq!(
            source.preparation.lock().await.as_ref().unwrap().anchor,
            anchor
        );
    }

    /// The share this node mines on can be above the confirmed tip. A
    /// snapshot taken there stays until the next share, so its hashrate is
    /// that of the newest `POOL_HASHRATE_SHARES` confirmed shares, here down
    /// to a genesis a thousand seconds older than the rest.
    #[tokio::test]
    async fn a_snapshot_above_the_confirmed_tip_has_the_hashrate_up_to_that_tip() {
        let window = Arc::new(RwLock::new(PplnsWindow::new(Network::Signet)));
        let (state, _temp_dir) = build_test_state(Network::Signet, None, Some(window)).await;
        let genesis = TestShareBlockBuilder::new().time(1_699_999_000).build();
        state
            .chain_store_handle
            .init_or_setup_genesis(genesis.clone())
            .await
            .unwrap();
        let mut tip = genesis.clone();
        for height in 1..POOL_HASHRATE_SHARES {
            tip = TestShareBlockBuilder::new()
                .prev_share_blockhash(tip.block_hash().to_string())
                .time(1_700_000_000 + height)
                .build();
            confirm_share(&state, &tip).await;
        }
        update_window(&state);
        let unconfirmed = TestShareBlockBuilder::new()
            .prev_share_blockhash(tip.block_hash().to_string())
            .time(tip.header.time + 1)
            .build();
        state
            .chain_store_handle
            .add_share_block_and_organise_header(unconfirmed.clone())
            .await
            .unwrap();
        state
            .chain_store_handle
            .mark_block_valid(unconfirmed.block_hash())
            .await
            .unwrap();
        let anchor = state
            .chain_store_handle
            .get_mining_base()
            .unwrap()
            .blockhash;
        assert_eq!(anchor, unconfirmed.block_hash());

        let snapshot = state
            .pplns_window
            .as_ref()
            .unwrap()
            .snapshot_at(anchor, &state.chain_store_handle, None)
            .await
            .unwrap();

        let newest_shares = state
            .chain_store_handle
            .get_confirmed_headers_in_range(0, POOL_HASHRATE_SHARES)
            .unwrap();
        assert_eq!(newest_shares.len(), POOL_HASHRATE_SHARES as usize);
        assert_eq!(snapshot.credits.anchor_height, POOL_HASHRATE_SHARES);
        assert_eq!(snapshot.pool_hashrate, recent_pool_hashrate(&newest_shares));
    }

    /// While a chain is too short for the maturity skip, its window reaches
    /// up to the share this node mines on. Above the confirmed tip, the
    /// confirmed chain has no time for that share, so the span ends at the
    /// tip instead of being unknown until the next share.
    #[tokio::test]
    async fn a_snapshot_above_the_confirmed_tip_has_a_span_up_to_that_tip() {
        let window = Arc::new(RwLock::new(PplnsWindow::new(Network::Signet)));
        let (state, _temp_dir) = build_test_state(Network::Signet, None, Some(window)).await;
        let genesis = TestShareBlockBuilder::new().time(1_700_000_000).build();
        state
            .chain_store_handle
            .init_or_setup_genesis(genesis.clone())
            .await
            .unwrap();
        let tip = TestShareBlockBuilder::new()
            .prev_share_blockhash(genesis.block_hash().to_string())
            .time(1_700_001_000)
            .build();
        confirm_share(&state, &tip).await;
        update_window(&state);
        let unconfirmed = TestShareBlockBuilder::new()
            .prev_share_blockhash(tip.block_hash().to_string())
            .time(1_700_001_500)
            .build();
        state
            .chain_store_handle
            .add_share_block_and_organise_header(unconfirmed.clone())
            .await
            .unwrap();
        state
            .chain_store_handle
            .mark_block_valid(unconfirmed.block_hash())
            .await
            .unwrap();

        let snapshot = state
            .pplns_window
            .as_ref()
            .unwrap()
            .snapshot_at(unconfirmed.block_hash(), &state.chain_store_handle, None)
            .await
            .unwrap();

        assert_eq!(snapshot.credits.oldest_height, Some(0));
        assert_eq!(snapshot.credits.newest_height, Some(2));
        assert_eq!(snapshot.span_seconds, Some(1_000));
    }

    /// A pool finding a block a day finds 30 a month.
    const ONE_BLOCK_A_DAY: f64 = 1.0 / 86_400.0;

    #[test]
    fn the_expected_income_is_the_slice_of_every_pool_block_in_a_month() {
        let income = expected_income_a_month(1_000.0, ONE_BLOCK_A_DAY);

        assert!((income - 30_000.0).abs() < 1e-6, "{income}");
    }

    #[test]
    fn credits_in_a_window_a_day_long_come_thirty_times_a_month() {
        let credits = credits_a_month(10, 86_400).unwrap();

        assert!((credits - 300.0).abs() < 1e-9, "{credits}");
    }

    #[test]
    fn credits_a_month_need_a_window_span() {
        assert_eq!(credits_a_month(10, 0), None);
    }

    /// 1/100 + 1/25 = 0.05.
    #[test]
    fn the_swing_of_a_miner_paid_every_block_counts_its_credits_and_the_pools_blocks() {
        let swing = monthly_swing(100.0, 25.0, None).unwrap();

        assert!((swing - 0.05_f64.sqrt()).abs() < 1e-12, "{swing}");
    }

    /// 1/100 + 1/25 + 1/4 = 0.3.
    #[test]
    fn the_draw_adds_its_payments_to_the_swing() {
        let swing = monthly_swing(100.0, 25.0, Some(4.0)).unwrap();

        assert!((swing - 0.3_f64.sqrt()).abs() < 1e-12, "{swing}");
    }

    #[test]
    fn a_miner_without_credits_has_no_swing() {
        assert_eq!(monthly_swing(0.0, 25.0, None), None);
    }

    /// A tenth of the window's weight of 1,000,000-satosh blocks, one a day:
    /// 100,000 satoshis a block, above level 5's 17,472, so every block pays
    /// it and the draw adds no swing. Its 10 credits in a day-long window
    /// are 300 a month.
    #[test]
    fn a_miner_above_its_level_is_paid_every_block_and_swings_with_its_credits_and_blocks() {
        let payout = PayoutAddress::from(Address::p2pkh(
            PubkeyHash::from_byte_array([0x55; 20]),
            Network::Regtest,
        ));
        let window_credits = WindowCredits {
            anchor_height: 200,
            newest_height: Some(100),
            oldest_height: Some(0),
            window_share_count: 101,
            window_weight: 10,
            by_payout_address: HashMap::from([(
                payout.clone(),
                MinerCredits {
                    share_count: 2,
                    uncle_count: 1,
                    weak_share_count: 7,
                    weight: 1,
                    credits: Vec::new(),
                    payout_level: Some(5),
                    drawn_weight: 1,
                },
            )]),
            weight_scale: 1,
            by_share_owner: HashMap::new(),
        };
        let app_config = AppConfig {
            network: Network::Regtest,
            cash_network: None,
            cors_allowed: false,
        };

        let response = build_response(
            &MinerAddress::Payout(payout),
            BlockHash::all_zeros(),
            &window_credits,
            10,
            &app_config,
            Some(PoolBlocks {
                coinbase_value: 1_000_000,
                blocks_per_second: ONE_BLOCK_A_DAY,
            }),
            Some(86_400),
        );

        let income = response.expected_income_a_month.unwrap();
        assert!((income - 3_000_000.0).abs() < 1e-3, "{income}");
        let payments = response.expected_payments_a_month.unwrap();
        assert!((payments - 30.0).abs() < 1e-9, "{payments}");
        let swing = response.monthly_swing.unwrap();
        let expected_swing = (1.0 / 300.0 + 1.0 / 30.0_f64).sqrt();
        assert!((swing - expected_swing).abs() < 1e-12, "{swing}");
    }

    /// A hundredth of the window's weight: 10,000 satoshis a block, below
    /// level 5's 17,472, so the draw pays it about 17.2 times a month and
    /// adds `1 / payments` to the swing.
    #[test]
    fn a_miner_below_its_level_swings_with_the_draw_too() {
        let payout = PayoutAddress::from(Address::p2pkh(
            PubkeyHash::from_byte_array([0x55; 20]),
            Network::Regtest,
        ));
        let window_credits = WindowCredits {
            anchor_height: 200,
            newest_height: Some(100),
            oldest_height: Some(0),
            window_share_count: 101,
            window_weight: 100,
            by_payout_address: HashMap::from([(
                payout.clone(),
                MinerCredits {
                    share_count: 2,
                    uncle_count: 1,
                    weak_share_count: 7,
                    weight: 1,
                    credits: Vec::new(),
                    payout_level: Some(5),
                    drawn_weight: 1,
                },
            )]),
            weight_scale: 1,
            by_share_owner: HashMap::new(),
        };
        let app_config = AppConfig {
            network: Network::Regtest,
            cash_network: None,
            cors_allowed: false,
        };

        let response = build_response(
            &MinerAddress::Payout(payout),
            BlockHash::all_zeros(),
            &window_credits,
            10,
            &app_config,
            Some(PoolBlocks {
                coinbase_value: 1_000_000,
                blocks_per_second: ONE_BLOCK_A_DAY,
            }),
            Some(86_400),
        );

        let income = response.expected_income_a_month.unwrap();
        assert!((income - 300_000.0).abs() < 1e-3, "{income}");
        let payments = response.expected_payments_a_month.unwrap();
        assert!((payments - 300_000.0 / 17_472.0).abs() < 1e-9, "{payments}");
        let swing = response.monthly_swing.unwrap();
        let expected_swing = (1.0 / 300.0 + 1.0 / 30.0 + 17_472.0 / 300_000.0_f64).sqrt();
        assert!((swing - expected_swing).abs() < 1e-12, "{swing}");
    }

    /// 5,000 satoshis a block of its own on a payout address that is drawn
    /// with 10,000: the income is the owner's, the draw's payments and swing
    /// are those of the payout address.
    #[test]
    fn a_share_address_has_the_payments_of_the_payout_address_it_shares() {
        let owner = ShareOwner::CashP2pkh([0x55; 20]);
        let window_credits = WindowCredits {
            anchor_height: 200,
            newest_height: Some(100),
            oldest_height: Some(0),
            window_share_count: 101,
            window_weight: 1_000_000,
            weight_scale: 1,
            by_payout_address: HashMap::new(),
            by_share_owner: HashMap::from([(
                owner,
                MinerCredits {
                    share_count: 2,
                    uncle_count: 1,
                    weak_share_count: 7,
                    weight: 5_000,
                    credits: Vec::new(),
                    payout_level: Some(5),
                    drawn_weight: 10_000,
                },
            )]),
        };
        let app_config = AppConfig {
            network: Network::Regtest,
            cash_network: Some(BchShareNetwork::Regtest),
            cors_allowed: false,
        };

        let response = build_response(
            &MinerAddress::ShareOwner(owner),
            BlockHash::all_zeros(),
            &window_credits,
            10,
            &app_config,
            Some(PoolBlocks {
                coinbase_value: 1_000_000,
                blocks_per_second: ONE_BLOCK_A_DAY,
            }),
            Some(86_400),
        );

        assert_eq!(response.payout_fraction, 0.005);
        let income = response.expected_income_a_month.unwrap();
        assert!((income - 150_000.0).abs() < 1e-3, "{income}");
        let payments = response.expected_payments_a_month.unwrap();
        assert!((payments - 300_000.0 / 17_472.0).abs() < 1e-9, "{payments}");
        let swing = response.monthly_swing.unwrap();
        let expected_swing = (1.0 / 300.0 + 1.0 / 30.0 + 17_472.0 / 300_000.0_f64).sqrt();
        assert!((swing - expected_swing).abs() < 1e-12, "{swing}");
    }

    #[test]
    fn a_shared_slice_one_satoshi_below_the_level_is_drawn() {
        let owner = ShareOwner::CashP2pkh([0x55; 20]);
        let window_credits = WindowCredits {
            anchor_height: 200,
            newest_height: Some(100),
            oldest_height: Some(0),
            window_share_count: 101,
            window_weight: 1_000_000,
            weight_scale: 1,
            by_payout_address: HashMap::new(),
            by_share_owner: HashMap::from([(
                owner,
                MinerCredits {
                    share_count: 2,
                    uncle_count: 1,
                    weak_share_count: 7,
                    weight: 5_000,
                    credits: Vec::new(),
                    payout_level: Some(5),
                    drawn_weight: 17_471,
                },
            )]),
        };
        let app_config = AppConfig {
            network: Network::Regtest,
            cash_network: Some(BchShareNetwork::Regtest),
            cors_allowed: false,
        };

        let response = build_response(
            &MinerAddress::ShareOwner(owner),
            BlockHash::all_zeros(),
            &window_credits,
            10,
            &app_config,
            Some(PoolBlocks {
                coinbase_value: 1_000_000,
                blocks_per_second: ONE_BLOCK_A_DAY,
            }),
            Some(86_400),
        );

        let payments = response.expected_payments_a_month.unwrap();
        assert!(
            (payments - 30.0 * 17_471.0 / 17_472.0).abs() < 1e-9,
            "{payments}"
        );
        let swing = response.monthly_swing.unwrap();
        let expected_swing = (1.0 / 300.0 + 1.0 / 30.0 + 17_472.0 / (30.0 * 17_471.0_f64)).sqrt();
        assert!((swing - expected_swing).abs() < 1e-12, "{swing}");
    }

    #[test]
    fn a_shared_slice_at_the_level_is_paid_every_block() {
        let owner = ShareOwner::CashP2pkh([0x55; 20]);
        let window_credits = WindowCredits {
            anchor_height: 200,
            newest_height: Some(100),
            oldest_height: Some(0),
            window_share_count: 101,
            window_weight: 1_000_000,
            weight_scale: 1,
            by_payout_address: HashMap::new(),
            by_share_owner: HashMap::from([(
                owner,
                MinerCredits {
                    share_count: 2,
                    uncle_count: 1,
                    weak_share_count: 7,
                    weight: 5_000,
                    credits: Vec::new(),
                    payout_level: Some(5),
                    drawn_weight: 17_472,
                },
            )]),
        };
        let app_config = AppConfig {
            network: Network::Regtest,
            cash_network: Some(BchShareNetwork::Regtest),
            cors_allowed: false,
        };

        let response = build_response(
            &MinerAddress::ShareOwner(owner),
            BlockHash::all_zeros(),
            &window_credits,
            10,
            &app_config,
            Some(PoolBlocks {
                coinbase_value: 1_000_000,
                blocks_per_second: ONE_BLOCK_A_DAY,
            }),
            Some(86_400),
        );

        let payments = response.expected_payments_a_month.unwrap();
        assert!((payments - 30.0).abs() < 1e-9, "{payments}");
        let swing = response.monthly_swing.unwrap();
        let expected_swing = (1.0 / 300.0 + 1.0 / 30.0_f64).sqrt();
        assert!((swing - expected_swing).abs() < 1e-12, "{swing}");
    }

    #[test]
    fn a_shared_slice_one_satoshi_above_the_level_is_paid_every_block() {
        let owner = ShareOwner::CashP2pkh([0x55; 20]);
        let window_credits = WindowCredits {
            anchor_height: 200,
            newest_height: Some(100),
            oldest_height: Some(0),
            window_share_count: 101,
            window_weight: 1_000_000,
            weight_scale: 1,
            by_payout_address: HashMap::new(),
            by_share_owner: HashMap::from([(
                owner,
                MinerCredits {
                    share_count: 2,
                    uncle_count: 1,
                    weak_share_count: 7,
                    weight: 5_000,
                    credits: Vec::new(),
                    payout_level: Some(5),
                    drawn_weight: 17_473,
                },
            )]),
        };
        let app_config = AppConfig {
            network: Network::Regtest,
            cash_network: Some(BchShareNetwork::Regtest),
            cors_allowed: false,
        };

        let response = build_response(
            &MinerAddress::ShareOwner(owner),
            BlockHash::all_zeros(),
            &window_credits,
            10,
            &app_config,
            Some(PoolBlocks {
                coinbase_value: 1_000_000,
                blocks_per_second: ONE_BLOCK_A_DAY,
            }),
            Some(86_400),
        );

        let payments = response.expected_payments_a_month.unwrap();
        assert!((payments - 30.0).abs() < 1e-9, "{payments}");
        let swing = response.monthly_swing.unwrap();
        let expected_swing = (1.0 / 300.0 + 1.0 / 30.0_f64).sqrt();
        assert!((swing - expected_swing).abs() < 1e-12, "{swing}");
    }

    #[test]
    fn a_miner_without_a_window_span_has_income_but_no_swing() {
        let payout = PayoutAddress::from(Address::p2pkh(
            PubkeyHash::from_byte_array([0x55; 20]),
            Network::Regtest,
        ));
        let window_credits = WindowCredits {
            anchor_height: 200,
            newest_height: Some(100),
            oldest_height: Some(100),
            window_share_count: 1,
            window_weight: 10,
            by_payout_address: HashMap::from([(
                payout.clone(),
                MinerCredits {
                    share_count: 1,
                    uncle_count: 0,
                    weak_share_count: 0,
                    weight: 1,
                    credits: Vec::new(),
                    payout_level: Some(5),
                    drawn_weight: 1,
                },
            )]),
            weight_scale: 1,
            by_share_owner: HashMap::new(),
        };
        let app_config = AppConfig {
            network: Network::Regtest,
            cash_network: None,
            cors_allowed: false,
        };

        let response = build_response(
            &MinerAddress::Payout(payout),
            BlockHash::all_zeros(),
            &window_credits,
            10,
            &app_config,
            Some(PoolBlocks {
                coinbase_value: 1_000_000,
                blocks_per_second: ONE_BLOCK_A_DAY,
            }),
            None,
        );

        assert!(response.expected_income_a_month.is_some());
        assert_eq!(response.monthly_swing, None);
    }

    /// A share the window reads may still arrive, so the client is told to come
    /// back. A failed read is this node's own fault.
    #[test]
    fn test_a_window_that_lacks_a_share_is_unavailable_for_now() {
        let missing = window_error(WindowError::MissingShares {
            shares: vec![BlockHash::all_zeros()],
        });
        let failed = window_error(WindowError::ReadFailure("cannot read".into()));

        assert!(matches!(missing, ApiError::ServiceUnavailable(_)));
        assert!(matches!(failed, ApiError::ServerError(_)));
    }

    #[tokio::test]
    async fn payouts_lists_every_payee_in_the_window() {
        let window = Arc::new(RwLock::new(PplnsWindow::new(Network::Signet)));
        let (state, _temp_dir) = build_test_state(Network::Signet, None, Some(window)).await;
        let genesis = genesis_for_tests();
        let genesis_payout = genesis.header.miner_bitcoin_address.to_string();
        state
            .chain_store_handle
            .init_or_setup_genesis(genesis.clone())
            .await
            .unwrap();
        let share = TestShareBlockBuilder::new()
            .prev_share_blockhash(genesis.block_hash().to_string())
            .miner_pubkey(PUBKEY_G)
            .bits(CompactTarget::from_consensus(0x1b00ffff))
            .build();
        let share_payout = share.header.miner_bitcoin_address.to_string();
        confirm_share(&state, &share).await;
        update_window(&state);

        let response = payouts(State(state), Query(PayoutsQuery { page: None }))
            .await
            .unwrap()
            .0;

        assert_eq!(response.anchor, share.block_hash().to_string());
        assert_eq!(response.anchor_height, 1);
        assert_eq!(response.window.share_count, 2);
        assert_eq!(response.coinbase_value, None);
        assert_eq!(response.total, 2);
        assert_eq!(response.page, 1);
        assert_eq!(response.pages, 1);
        assert_eq!(response.page_size, PAGE_SIZE);
        assert_eq!(response.payees.len(), 2);
        assert_eq!(response.payees[0].address, share_payout);
        assert_eq!(response.payees[1].address, genesis_payout);
        assert_eq!(response.payees[0].payout_level, None);
        assert_eq!(response.payees[0].payout_level_satoshis, None);
        assert_eq!(response.payees[0].expected_payout_satoshis, None);
        assert_eq!(response.payees[0].expected_income_a_month, None);
        assert_ne!(response.payees[0].weight, "0");
        assert_ne!(response.payees[1].weight, "0");
        assert!(response.payees[0].payout_fraction > response.payees[1].payout_fraction);
        assert!(
            (response.payees[0].payout_fraction + response.payees[1].payout_fraction - 1.0).abs()
                < 1e-12
        );
    }

    #[tokio::test]
    async fn payouts_reports_the_template_coinbase_and_expected_payout() {
        let window = Arc::new(RwLock::new(PplnsWindow::new(Network::Signet)));
        let (state, _temp_dir) = build_test_state(Network::Signet, None, Some(window)).await;
        let genesis = genesis_for_tests();
        state
            .chain_store_handle
            .init_or_setup_genesis(genesis.clone())
            .await
            .unwrap();
        update_window(&state);
        let (_token, template) = test_bch_job_token_and_template();
        state.tracker_handle.insert_job(
            Arc::clone(&template),
            String::new(),
            String::new(),
            None,
            0,
            vec![],
            state.tracker_handle.get_latest_job_id(),
        );

        let response = payouts(State(state), Query(PayoutsQuery { page: None }))
            .await
            .unwrap()
            .0;

        assert_eq!(response.coinbase_value, Some(template.coinbasevalue));
        assert_eq!(response.total, 1);
        assert_eq!(response.payees.len(), 1);
        assert_eq!(response.payees[0].payout_fraction, 1.0);
        let expected = response.payees[0].expected_payout_satoshis.unwrap();
        assert!((expected - template.coinbasevalue as f64).abs() < 1e-6);
    }

    #[tokio::test]
    async fn payouts_reports_each_payees_payout_level() {
        let genesis = bitcoin_cash_genesis();
        let window = Arc::new(RwLock::new(
            PplnsWindow::new(Network::Signet)
                .for_chain(Chain::BitcoinCash)
                .with_weak_ceiling(genesis.header.bits),
        ));
        let (state, _temp_dir) = build_test_state(
            BitcoinCashNetwork::Chipnet.legacy_network(),
            Some(BchShareNetwork::Chipnet),
            Some(window),
        )
        .await;
        state
            .chain_store_handle
            .init_or_setup_genesis(genesis.clone())
            .await
            .unwrap();
        let second_payout = PayoutAddress::from(Address::p2pkh(
            PubkeyHash::from_byte_array([0x55; 20]),
            Network::Bitcoin,
        ));
        let share = TestShareBlockBuilder::new()
            .prev_share_blockhash(genesis.block_hash().to_string())
            .share_owner(ShareOwner::CashP2pkh([0x33; 20]))
            .payout_address(second_payout.clone())
            .payout_level(5)
            .build();
        confirm_share(&state, &share).await;
        update_window(&state);

        let response = payouts(State(state), Query(PayoutsQuery { page: None }))
            .await
            .unwrap()
            .0;

        assert_eq!(response.total, 2);
        assert_eq!(response.payees.len(), 2);
        assert_eq!(response.payees[0].payout_level, Some(5));
        assert_eq!(
            response.payees[0].payout_level_satoshis,
            Some(level_amount(5))
        );
        assert_eq!(response.payees[1].payout_level, Some(MIN_PAYOUT_LEVEL));
        assert_eq!(
            response.payees[1].payout_level_satoshis,
            Some(level_amount(MIN_PAYOUT_LEVEL))
        );
    }

    #[tokio::test]
    async fn payouts_lists_donation_and_fee_recipients_with_their_cut_weights() {
        let genesis = bitcoin_cash_genesis();
        let window = Arc::new(RwLock::new(
            PplnsWindow::new(Network::Signet)
                .for_chain(Chain::BitcoinCash)
                .with_weak_ceiling(genesis.header.bits),
        ));
        let (state, _temp_dir) = build_test_state(
            BitcoinCashNetwork::Chipnet.legacy_network(),
            Some(BchShareNetwork::Chipnet),
            Some(window),
        )
        .await;
        state
            .chain_store_handle
            .init_or_setup_genesis(genesis.clone())
            .await
            .unwrap();
        let share_payout = PayoutAddress::from(Address::p2pkh(
            PubkeyHash::from_byte_array([0x55; 20]),
            Network::Bitcoin,
        ));
        let donation = PayoutAddress::from(Address::p2pkh(
            PubkeyHash::from_byte_array([0x66; 20]),
            Network::Bitcoin,
        ));
        let fee = PayoutAddress::from(Address::p2pkh(
            PubkeyHash::from_byte_array([0x77; 20]),
            Network::Bitcoin,
        ));
        let share = TestShareBlockBuilder::new()
            .prev_share_blockhash(genesis.block_hash().to_string())
            .share_owner(ShareOwner::CashP2pkh([0x33; 20]))
            .payout_address(share_payout.clone())
            .donation(donation.clone(), 1_000)
            .fee(fee.clone(), 500)
            .build();
        confirm_share(&state, &share).await;
        update_window(&state);
        let (_token, template) = test_bch_job_token_and_template();
        state.tracker_handle.insert_job(
            Arc::clone(&template),
            String::new(),
            String::new(),
            None,
            0,
            vec![],
            state.tracker_handle.get_latest_job_id(),
        );

        let response = payouts(State(state), Query(PayoutsQuery { page: None }))
            .await
            .unwrap()
            .0;

        let share_address = payout_address_string(&share_payout, Some(BchShareNetwork::Chipnet));
        let donation_address = payout_address_string(&donation, Some(BchShareNetwork::Chipnet));
        let fee_address = payout_address_string(&fee, Some(BchShareNetwork::Chipnet));
        assert_eq!(response.total, 4);
        assert_eq!(response.payees.len(), 4);
        let share_row = response
            .payees
            .iter()
            .find(|row| row.address == share_address)
            .unwrap();
        let donation_row = response
            .payees
            .iter()
            .find(|row| row.address == donation_address)
            .unwrap();
        let fee_row = response
            .payees
            .iter()
            .find(|row| row.address == fee_address)
            .unwrap();
        assert_eq!(share_row.payout_level, Some(MIN_PAYOUT_LEVEL));
        assert_eq!(donation_row.payout_level, None);
        assert_eq!(donation_row.payout_level_satoshis, None);
        assert_eq!(fee_row.payout_level, None);
        assert_eq!(fee_row.payout_level_satoshis, None);
        assert!(donation_row.payout_fraction > 0.0);
        assert!(fee_row.payout_fraction > 0.0);
        assert!(share_row.payout_fraction > donation_row.payout_fraction);
        let total_fraction: f64 = response.payees.iter().map(|row| row.payout_fraction).sum();
        assert!((total_fraction - 1.0).abs() < 1e-12);
        let share_expected = share_row.expected_payout_satoshis.unwrap();
        assert!(
            (share_expected - share_row.payout_fraction * template.coinbasevalue as f64).abs()
                < 1e-6
        );
        let donation_expected = donation_row.expected_payout_satoshis.unwrap();
        assert!(
            (donation_expected - donation_row.payout_fraction * template.coinbasevalue as f64)
                .abs()
                < 1e-6
        );
        let fee_expected = fee_row.expected_payout_satoshis.unwrap();
        assert!(
            (fee_expected - fee_row.payout_fraction * template.coinbasevalue as f64).abs() < 1e-6
        );
    }

    #[tokio::test]
    async fn payouts_lists_a_script_named_under_two_network_classes_once() {
        let genesis = bitcoin_cash_genesis();
        let window = Arc::new(RwLock::new(
            PplnsWindow::new(Network::Signet)
                .for_chain(Chain::BitcoinCash)
                .with_weak_ceiling(genesis.header.bits),
        ));
        let (state, _temp_dir) = build_test_state(
            BitcoinCashNetwork::Chipnet.legacy_network(),
            Some(BchShareNetwork::Chipnet),
            Some(window),
        )
        .await;
        state
            .chain_store_handle
            .init_or_setup_genesis(genesis.clone())
            .await
            .unwrap();
        let genesis_payout = genesis.header.miner_bitcoin_address.clone();
        let main_class =
            PayoutAddress::from_script(genesis_payout.as_script(), Network::Bitcoin).unwrap();
        assert_ne!(main_class, genesis_payout);
        let share = TestShareBlockBuilder::new()
            .prev_share_blockhash(genesis.block_hash().to_string())
            .share_owner(ShareOwner::CashP2pkh([0x33; 20]))
            .payout_address(main_class)
            .payout_level(5)
            .build();
        confirm_share(&state, &share).await;
        update_window(&state);

        let response = payouts(State(state), Query(PayoutsQuery { page: None }))
            .await
            .unwrap()
            .0;

        assert_eq!(response.window.share_count, 2);
        assert_eq!(response.total, 1);
        assert_eq!(response.payees.len(), 1);
        assert_eq!(
            response.payees[0].address,
            example_donation_cashaddr(BitcoinCashNetwork::Chipnet)
        );
        assert_eq!(response.payees[0].weight, response.window.weight);
        assert_eq!(response.payees[0].payout_fraction, 1.0);
        assert_eq!(response.payees[0].payout_level, Some(5));
    }

    #[tokio::test]
    async fn bitcoin_cash_payout_address_finds_shares_naming_another_network_class() {
        let genesis = bitcoin_cash_genesis();
        let window = Arc::new(RwLock::new(
            PplnsWindow::new(Network::Signet)
                .for_chain(Chain::BitcoinCash)
                .with_weak_ceiling(genesis.header.bits),
        ));
        let (state, _temp_dir) = build_test_state(
            BitcoinCashNetwork::Chipnet.legacy_network(),
            Some(BchShareNetwork::Chipnet),
            Some(window),
        )
        .await;
        state
            .chain_store_handle
            .init_or_setup_genesis(genesis.clone())
            .await
            .unwrap();
        let main_class = PayoutAddress::from(Address::p2pkh(
            PubkeyHash::from_byte_array([0x55; 20]),
            Network::Bitcoin,
        ));
        let share = TestShareBlockBuilder::new()
            .prev_share_blockhash(genesis.block_hash().to_string())
            .share_owner(ShareOwner::CashP2pkh([0x33; 20]))
            .payout_address(main_class.clone())
            .build();
        confirm_share(&state, &share).await;
        update_window(&state);
        let chipnet_address = payout_address_string(&main_class, Some(BchShareNetwork::Chipnet));

        let response = miner(State(state), query(&chipnet_address))
            .await
            .unwrap()
            .0;

        assert_eq!(response.address, chipnet_address);
        assert_eq!(response.share_count, 1);
        assert_eq!(response.shares.len(), 1);
        assert_eq!(response.shares[0].payout_address, chipnet_address);
        assert_ne!(response.weight, "0");
    }

    #[tokio::test]
    async fn bitcoin_cash_share_address_of_a_donation_recipient_has_no_payout_level() {
        let genesis = bitcoin_cash_genesis();
        let window = Arc::new(RwLock::new(
            PplnsWindow::new(Network::Signet)
                .for_chain(Chain::BitcoinCash)
                .with_weak_ceiling(genesis.header.bits),
        ));
        let (state, _temp_dir) = build_test_state(
            BitcoinCashNetwork::Chipnet.legacy_network(),
            Some(BchShareNetwork::Chipnet),
            Some(window),
        )
        .await;
        state
            .chain_store_handle
            .init_or_setup_genesis(genesis.clone())
            .await
            .unwrap();
        let share = TestShareBlockBuilder::new()
            .prev_share_blockhash(genesis.block_hash().to_string())
            .share_owner(ShareOwner::CashP2pkh([0x33; 20]))
            .payout_address(PayoutAddress::from(Address::p2pkh(
                PubkeyHash::from_byte_array([0x55; 20]),
                Network::Bitcoin,
            )))
            .donation(genesis.header.miner_bitcoin_address.clone(), 1_000)
            .build();
        confirm_share(&state, &share).await;
        update_window(&state);
        let share_address =
            BchShareAddress::new(BchShareNetwork::Chipnet, CASH_SHARE_HASH).encode();

        let by_share_address = miner(State(state.clone()), query(&share_address))
            .await
            .unwrap()
            .0;
        let by_payout_address = miner(
            State(state),
            query(example_donation_cashaddr(BitcoinCashNetwork::Chipnet)),
        )
        .await
        .unwrap()
        .0;

        assert_eq!(by_share_address.share_count, 1);
        assert_eq!(by_share_address.payout_level, None);
        assert_eq!(by_share_address.payout_level_satoshis, None);
        assert_eq!(by_share_address.expected_payments_a_month, None);
        assert_eq!(by_payout_address.payout_level, None);
    }

    #[tokio::test]
    async fn the_window_names_the_scale_of_its_weights_with_a_donation() {
        let genesis = bitcoin_cash_genesis();
        let window = Arc::new(RwLock::new(
            PplnsWindow::new(Network::Signet)
                .for_chain(Chain::BitcoinCash)
                .with_weak_ceiling(genesis.header.bits),
        ));
        let (state, _temp_dir) = build_test_state(
            BitcoinCashNetwork::Chipnet.legacy_network(),
            Some(BchShareNetwork::Chipnet),
            Some(window),
        )
        .await;
        state
            .chain_store_handle
            .init_or_setup_genesis(genesis.clone())
            .await
            .unwrap();
        let share = TestShareBlockBuilder::new()
            .prev_share_blockhash(genesis.block_hash().to_string())
            .share_owner(ShareOwner::CashP2pkh([0x33; 20]))
            .donation(genesis.header.miner_bitcoin_address.clone(), 1)
            .build();
        confirm_share(&state, &share).await;
        update_window(&state);

        let of_payouts = payouts(State(state.clone()), Query(PayoutsQuery { page: None }))
            .await
            .unwrap()
            .0;
        let of_miner = miner(
            State(state),
            query(example_donation_cashaddr(BitcoinCashNetwork::Chipnet)),
        )
        .await
        .unwrap()
        .0;

        assert_eq!(of_payouts.window.weight_scale, 100_000_000);
        assert_eq!(of_miner.window.weight_scale, 100_000_000);
    }

    #[tokio::test]
    async fn the_window_has_a_weight_scale_of_one_without_a_cut() {
        let genesis = bitcoin_cash_genesis();
        let window = Arc::new(RwLock::new(
            PplnsWindow::new(Network::Signet)
                .for_chain(Chain::BitcoinCash)
                .with_weak_ceiling(genesis.header.bits),
        ));
        let (state, _temp_dir) = build_test_state(
            BitcoinCashNetwork::Chipnet.legacy_network(),
            Some(BchShareNetwork::Chipnet),
            Some(window),
        )
        .await;
        state
            .chain_store_handle
            .init_or_setup_genesis(genesis.clone())
            .await
            .unwrap();
        update_window(&state);

        let of_payouts = payouts(State(state.clone()), Query(PayoutsQuery { page: None }))
            .await
            .unwrap()
            .0;
        let of_miner = miner(
            State(state),
            query(example_donation_cashaddr(BitcoinCashNetwork::Chipnet)),
        )
        .await
        .unwrap()
        .0;

        assert_eq!(of_payouts.window.weight_scale, 1);
        assert_eq!(of_miner.window.weight_scale, 1);
    }

    #[test]
    fn payees_of_one_weight_are_listed_by_address() {
        let payee_of_hash = |hash: u8, weight: u128| {
            (
                PayoutAddress::from(Address::p2pkh(
                    PubkeyHash::from_byte_array([hash; 20]),
                    Network::Testnet,
                )),
                MinerCredits {
                    weight,
                    ..MinerCredits::default()
                },
            )
        };
        let window_credits = WindowCredits {
            anchor_height: 1,
            newest_height: Some(1),
            oldest_height: Some(0),
            window_share_count: 2,
            window_weight: 25,
            weight_scale: 1,
            by_payout_address: HashMap::from([
                payee_of_hash(0x33, 10),
                payee_of_hash(0x11, 10),
                payee_of_hash(0x22, 5),
            ]),
            by_share_owner: HashMap::new(),
        };

        let payees = payees_by_weight(&window_credits, None);

        assert_eq!(payees.len(), 3);
        assert_eq!((payees[0].weight, payees[1].weight), (10, 10));
        assert!(payees[0].address < payees[1].address);
        assert_eq!(payees[2].weight, 5);
    }

    #[tokio::test]
    async fn payouts_clamps_a_page_past_the_end() {
        let window = Arc::new(RwLock::new(PplnsWindow::new(Network::Signet)));
        let (state, _temp_dir) = build_test_state(Network::Signet, None, Some(window)).await;
        state
            .chain_store_handle
            .init_or_setup_genesis(genesis_for_tests())
            .await
            .unwrap();
        update_window(&state);

        let response = payouts(State(state), Query(PayoutsQuery { page: Some(9) }))
            .await
            .unwrap()
            .0;

        assert_eq!(response.page, 1);
        assert_eq!(response.pages, 1);
        assert_eq!(response.payees.len(), 1);
    }

    #[tokio::test]
    async fn payouts_without_a_share_chain_window_returns_not_found() {
        let (state, _temp_dir) = build_test_state(Network::Signet, None, None).await;
        state
            .chain_store_handle
            .init_or_setup_genesis(genesis_for_tests())
            .await
            .unwrap();

        let result = payouts(State(state), Query(PayoutsQuery { page: None })).await;

        assert!(matches!(result, Err(ApiError::NotFound(_))));
    }
}
