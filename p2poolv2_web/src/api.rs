// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Client for the node's JSON API and its `/ws` feed.
//!
//! The types mirror only the fields the dashboard shows; serde ignores the
//! rest, so new fields on the node never break the app.

use crate::format::{fmt_bp, url_component};
use base64::Engine;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::collections::HashSet;

/// The largest batch of share hashes `/found_block_shares` accepts in one
/// query.
const FOUND_BLOCK_SHARE_BATCH: usize = 100;

/// A failed request: the node's HTTP status when it answered with an error
/// status, whether the body was a JSON API error, and the message to show.
#[derive(Clone, Debug, PartialEq)]
pub struct RequestError {
    /// The node's HTTP status, or `None` when the request failed or its body
    /// was not the endpoint's JSON.
    pub status: Option<u16>,
    /// True when the error body decoded as the node's JSON `{"error": ...}`.
    pub api_error: bool,
    /// The message to show, as the node's own pages would word it.
    pub message: String,
}

impl RequestError {
    /// Build a failed request from an HTTP error response.
    pub fn from_http_error(status: u16, body: &str, path: &str) -> Self {
        let api_error = serde_json::from_str::<ErrorBody>(body).is_ok();
        Self {
            status: Some(status),
            api_error,
            message: error_message(status, body, path),
        }
    }

    /// True when the node itself answered 404 with a JSON API error,
    /// distinguishing a missing record from an older node that does not
    /// serve the route at all.
    pub fn is_not_found(&self) -> bool {
        self.status == Some(404) && self.api_error
    }
}

/// Where the API is and how to authenticate to it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Connection {
    /// API base URL without a trailing slash, e.g. `http://127.0.0.1:46884`.
    pub base: String,
    pub user: String,
    pub password: String,
}

impl Connection {
    /// The connection to `base`, with the login of `saved` only when it was
    /// saved for that same address. Another address, one from a link for
    /// example, opens without a login.
    pub fn with_saved_login(base: &str, saved: Option<Connection>) -> Self {
        let base = base.trim_end_matches('/');
        saved
            .filter(|saved| saved.base == base && !saved.password.is_empty())
            .unwrap_or_else(|| Self {
                base: base.to_string(),
                ..Self::default()
            })
    }

    /// The text the browser keeps for this connection.
    pub fn to_storage(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    /// The connection a text from [Connection::to_storage] stands for, or
    /// `None` when it is something else.
    pub fn from_storage(text: &str) -> Option<Self> {
        serde_json::from_str(text).ok()
    }

    /// Base64 `user:password`, or `None` when either half is missing. A
    /// user entered under Settings without a password must not become a
    /// half-empty token the node would refuse.
    pub fn credentials(&self) -> Option<String> {
        if self.user.is_empty() || self.password.is_empty() {
            return None;
        }
        Some(
            base64::engine::general_purpose::STANDARD
                .encode(format!("{}:{}", self.user, self.password)),
        )
    }

    /// The `/ws` URL; credentials go in `?token=` because browsers cannot set
    /// headers on a WebSocket handshake.
    pub fn websocket_url(&self) -> String {
        let base = if let Some(rest) = self.base.strip_prefix("https://") {
            format!("wss://{rest}")
        } else if let Some(rest) = self.base.strip_prefix("http://") {
            format!("ws://{rest}")
        } else {
            self.base.clone()
        };
        match self.credentials() {
            Some(token) => format!("{base}/ws?token={}", url_component(&token)),
            None => format!("{base}/ws"),
        }
    }

    /// GET `path` (with query) and decode the JSON body. An error is the
    /// message to show, as the node's own pages would word it.
    pub async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T, String> {
        self.get_checked(path).await.map_err(|error| error.message)
    }

    /// GET `path` and decode the JSON body, keeping the node's HTTP status
    /// on an error answer so a caller can tell a missing record (404) from
    /// a failed request.
    pub async fn get_checked<T: DeserializeOwned>(&self, path: &str) -> Result<T, RequestError> {
        let mut request = gloo_net::http::Request::get(&format!("{}{path}", self.base));
        request = request.header("X-Requested-With", "XMLHttpRequest");
        if let Some(token) = self.credentials() {
            request = request.header("Authorization", &format!("Basic {token}"));
        }
        let response = request.send().await.map_err(|error| RequestError {
            status: None,
            api_error: false,
            message: error.to_string(),
        })?;
        let body = response.text().await.map_err(|error| RequestError {
            status: None,
            api_error: false,
            message: error.to_string(),
        })?;
        if !response.ok() {
            return Err(RequestError::from_http_error(
                response.status(),
                &body,
                path,
            ));
        }
        decode(&body, path).map_err(|message| RequestError {
            status: None,
            api_error: false,
            message,
        })
    }

    /// The subset of `hashes` whose shares carry a BCH block the node
    /// accepted, asked in batches of the largest query the node accepts.
    pub async fn found_block_shares(&self, hashes: &[String]) -> Result<HashSet<String>, String> {
        let mut accepted = HashSet::new();
        for batch in hashes.chunks(FOUND_BLOCK_SHARE_BATCH) {
            let path = format!(
                "/found_block_shares?hashes={}",
                batch
                    .iter()
                    .map(|hash| url_component(hash))
                    .collect::<Vec<_>>()
                    .join(",")
            );
            let found: Vec<String> = self.get(&path).await?;
            accepted.extend(found);
        }
        Ok(accepted)
    }

    /// GET `path` and decode the JSON body, keeping the node's 404 and 503
    /// answers (a resource the node does not have or has not loaded yet) as
    /// `Ok(Err(message))`, so the caller can show its empty state. Every
    /// other failure stays `Err(message)`.
    pub async fn get_soft<T: DeserializeOwned>(
        &self,
        path: &str,
    ) -> Result<Result<T, String>, String> {
        match self.get_checked(path).await {
            Ok(value) => Ok(Ok(value)),
            Err(error) if matches!(error.status, Some(404 | 503)) => Ok(Err(error.message)),
            Err(error) => Err(error.message),
        }
    }

    /// True when the node still answers 401 on `path` with these credentials:
    /// the login is wrong or missing, not the socket. The marker header keeps
    /// the challenge off this probe, so no browser login dialog opens over
    /// the feed's own `unauthorized` state.
    pub async fn refused(&self, path: &str) -> bool {
        if self.credentials().is_none() {
            return false;
        }
        let mut request = gloo_net::http::Request::get(&format!("{}{path}", self.base));
        request = request.header("X-Requested-With", "XMLHttpRequest");
        if let Some(token) = self.credentials() {
            request = request.header("Authorization", &format!("Basic {token}"));
        }
        match request.send().await {
            Ok(response) => response.status() == 401,
            Err(_) => false,
        }
    }
}

/// Decode a successful response. A node without the endpoint but with a
/// `web_root` answers with the frontend's HTML page instead of JSON.
pub fn decode<T: DeserializeOwned>(body: &str, path: &str) -> Result<T, String> {
    serde_json::from_str::<T>(body).map_err(|error| {
        if body.trim_start().starts_with('<') {
            not_served(path)
        } else {
            format!("{path} answered in an unexpected form: {error}")
        }
    })
}

/// What to say when the node has no such endpoint.
fn not_served(path: &str) -> String {
    let endpoint = path.split('?').next().unwrap_or(path);
    format!("{endpoint} is not served by this node; upgrade it to a release with this endpoint.")
}

/// The body of an API error: `{"error": "..."}`.
#[derive(Deserialize)]
struct ErrorBody {
    error: String,
}

/// What to show for a failed request: the node's own message when it sent
/// one, otherwise what the status means here.
pub fn error_message(status: u16, body: &str, path: &str) -> String {
    if let Ok(parsed) = serde_json::from_str::<ErrorBody>(body) {
        return parsed.error;
    }
    match status {
        401 => "Unauthorized: set the API user and password in Settings.".to_string(),
        404 if body.is_empty() => not_served(path),
        status => format!("HTTP {status}: {body}"),
    }
}

/// `/network`: the chain the node mines.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Site {
    /// In full, e.g. `Bitcoin Cash chipnet`.
    pub network: String,
    /// For the header badge, e.g. `chipnet`.
    pub badge: String,
    /// The port the node's stratum V2 endpoint listens on, or absent when
    /// the node runs without SV2; the help page then prints a placeholder.
    #[serde(default)]
    pub sv2_port: Option<u16>,
    /// The node's stratum V2 authority public key, or absent when it runs
    /// without Noise keys; the help page then prints `Not configured`.
    /// Defaults while `/network` has not answered yet or an older node does
    /// not send it.
    #[serde(default)]
    pub sv2_pubkey: Option<String>,
    /// The fee this node's config cuts on payouts, in basis points
    /// (100 bp = 1%), or absent when an older node does not send it. The
    /// dashboard omits an absent cut rather than printing 0%.
    #[serde(default)]
    pub node_fee_bp: Option<u16>,
    /// The donation this node's config cuts on payouts, in basis points,
    /// absent like `node_fee_bp`.
    #[serde(default)]
    pub donation_bp: Option<u16>,
}

impl Site {
    /// The one line the dashboard prints under Pool hashrate: both cuts
    /// labelled `Fee X%` and `Donation Y%`, fee first, joined by the
    /// codebase's middle dot - exactly what the node's own pages print.
    ///
    /// `None` when neither cut is present, so an older node's tile carries
    /// no note at all; a single present cut stands alone.
    pub fn cuts_line(&self) -> Option<String> {
        // The separator escapes as ASCII source; the view's text node
        // renders the dot.
        let separator = " \u{b7} ";
        let mut cuts: Vec<String> = Vec::with_capacity(2);
        if let Some(fee_bp) = self.node_fee_bp {
            cuts.push(format!("Fee {}", fmt_bp(fee_bp)));
        }
        if let Some(donation_bp) = self.donation_bp {
            cuts.push(format!("Donation {}", fmt_bp(donation_bp)));
        }
        if cuts.is_empty() {
            None
        } else {
            Some(cuts.join(separator))
        }
    }
}

/// `/chain_info`.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct ChainInfo {
    pub chain_tip_height: Option<u32>,
}

/// One sample of `/hashrate`'s history, in hashes per second.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct HashratePoint {
    pub time: u64,
    pub pool_hashrate: Option<f64>,
    pub local_hashrate: Option<f64>,
    pub network_hashrate: Option<f64>,
}

/// `/sharechain?window=`.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct SharechainSeries {
    pub height: Vec<SharechainPoint>,
    pub diff_min: Vec<SharechainPoint>,
    pub diff_max: Vec<SharechainPoint>,
    pub uncles: Vec<SharechainPoint>,
    pub weak: Vec<SharechainPoint>,
    /// The opt-in active-miner counts; a sample taken before the metric
    /// was available carries no point. Default empty, so the chart still
    /// loads from a node older than the counts.
    #[serde(default)]
    pub miners: Vec<SharechainPoint>,
    /// The opt-in active-worker counts, sampled the same way.
    #[serde(default)]
    pub workers: Vec<SharechainPoint>,
}

/// One point of a sharechain series.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct SharechainPoint {
    pub time: u64,
    pub value: f64,
}

/// `/hashrate?window=`.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Hashrate {
    pub pool_hashrate: Option<f64>,
    pub local_hashrate: Option<f64>,
    pub network_hashrate: Option<f64>,
    /// Current pool share difficulty (the newest prepared notify's ASERT
    /// target, in the share chain's units). None until the first notify.
    pub share_difficulty: Option<f64>,
    /// Work accumulated since the last accepted block find: the numerator
    /// of the block effort metric (divide by `network_difficulty`).
    /// Runtime-only node state.
    pub work_since_last_block: Option<f64>,
    /// Current network difficulty: the chain difficulty in force for the
    /// newest prepared template's parent when known, else the template's
    /// compact target. None until the first notify is built.
    pub network_difficulty: Option<f64>,
    /// Seconds between Bitcoin Cash blocks now: 600, or 60 after a
    /// network's switch to one-minute blocks. `None` from an older node,
    /// which estimated with ten minutes.
    #[serde(default)]
    pub block_interval_secs: Option<f64>,
    /// Oldest first.
    pub history: Vec<HashratePoint>,
}

/// `/kpi`: the overview's KPI tiles as fixed-size scalars.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Kpi {
    pub hashrate: HashrateKpi,
    pub miners: MinersKpi,
    pub chain: ChainKpi,
    pub blocks: BlocksKpi,
}

/// The hashrate tile values of `/kpi`.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct HashrateKpi {
    pub pool_hashrate: Option<f64>,
    pub local_hashrate: LocalHashrateKpi,
    pub network_hashrate: Option<f64>,
    pub share_difficulty: Option<f64>,
    pub work_since_last_block: Option<f64>,
    pub network_difficulty: Option<f64>,
    pub network_difficulty_from_hashrate: Option<f64>,
    /// Seconds between Bitcoin Cash blocks now.
    pub block_interval_secs: f64,
}

/// This node's hashrate and how the browser ages a sampled value.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct LocalHashrateKpi {
    pub value: Option<f64>,
    pub sample_time: Option<u64>,
    pub window_secs: u64,
}

/// The miner tile values of `/kpi`.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct MinersKpi {
    pub miners_online: usize,
    pub workers_online: usize,
    pub accepted_shares_total: u64,
    pub rejected_shares_total: u64,
}

/// The chain tile value of `/kpi`.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct ChainKpi {
    pub tip_height: Option<u32>,
}

/// The found-block tile values of `/kpi`.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct BlocksKpi {
    pub total: usize,
    pub last_bitcoin_time: Option<u32>,
}

/// An uncle a confirmed share includes.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Uncle {
    pub blockhash: String,
    pub miner_bitcoin_address: String,
    pub miner_address: String,
    pub timestamp: u64,
    #[serde(default)]
    pub height: Option<u32>,
}

/// A confirmed share, from `/shares` or a `/ws` share event.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Share {
    pub blockhash: String,
    pub height: u32,
    pub miner_bitcoin_address: String,
    pub miner_address: String,
    pub timestamp: u64,
    /// Compact share target.
    pub bits: u32,
    #[serde(default)]
    pub uncles: Vec<Uncle>,
    /// Weak shares this share's body carries, from its header. `0` when
    /// the sender (an older node) does not report it.
    #[serde(default)]
    pub weak_count: u16,
}

/// `/shares?to=&num=`.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Shares {
    pub shares: Vec<Share>,
}

/// One of `/found_blocks`, newest first.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct FoundBlock {
    pub bitcoin_height: u64,
    pub bitcoin_blockhash: String,
    pub share_blockhash: String,
    pub bitcoin_time: u64,
    pub miner_bitcoin_address: String,
    /// The work since the previous find over the network difficulty of the
    /// header that claimed this block. Blocks accepted before snapshots
    /// were kept arrive as `null`, and so do responses from a node that
    /// does not keep them yet.
    #[serde(default)]
    pub effort: Option<FoundBlockEffort>,
    /// The coinbase tag of this find's share, read by the node from its
    /// stored share body. `null` when that body was pruned or the
    /// coinbase carries no tag, and absent (defaulting to `null`) from
    /// a node that does not report it yet.
    #[serde(default)]
    pub coinbase_tag: Option<String>,
}

/// A found block's kept effort, as `/found_blocks` reports it.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct FoundBlockEffort {
    pub work: f64,
    pub network_difficulty: Option<f64>,
}

/// `/found_blocks/summary`: one page of `blocks` plus the averages and
/// optional window aggregates the dashboards show.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct FoundBlockSummary {
    /// Accepted found blocks in all, not just the page.
    pub total: usize,
    /// The requested page of rows, newest first.
    #[serde(default)]
    pub blocks: Vec<FoundBlock>,
    pub effort_averages: FoundBlockEffortAverages,
    /// Only present when the request named a window.
    #[serde(default)]
    pub window: Option<FoundBlockSummaryWindow>,
}

/// The effort averages over the newest 10, 50 and 100 finds and over every
/// find.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct FoundBlockEffortAverages {
    #[serde(default)]
    pub newest_10: Option<f64>,
    #[serde(default)]
    pub newest_50: Option<f64>,
    #[serde(default)]
    pub newest_100: Option<f64>,
    #[serde(default)]
    pub all: Option<f64>,
}

/// The window aggregates of a found-block summary.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct FoundBlockSummaryWindow {
    pub seconds: u64,
    /// Compact points of accepted blocks inside the window.
    #[serde(default)]
    pub chart_blocks: Vec<FoundBlockChartPoint>,
    /// Exact coinbase tag counts inside the window, newest find first.
    #[serde(default)]
    pub tag_counts: Vec<FoundBlockTagCount>,
}

/// One compact point of a summary window, the fields the chart diamonds
/// draw.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct FoundBlockChartPoint {
    pub bitcoin_height: u64,
    pub bitcoin_time: u64,
}

/// One exact coinbase tag's count of accepted blocks in a summary window.
/// `tag` is `None` for finds whose share coinbase carries no tag.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct FoundBlockTagCount {
    pub tag: Option<String>,
    pub count: usize,
}

/// `/out_of_band/mined`: what the pool earned with transactions that nodes
/// do not pass on.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct ExtraFees {
    /// How many of them, or packages of them, it mined.
    pub payloads: u64,
    /// What they paid, in satoshis.
    pub fees: u64,
}

/// The Bitcoin Cash header a share carries.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct BitcoinHeader {
    pub block_hash: String,
    pub version: i32,
    pub prev_blockhash: String,
    pub merkle_root: String,
    pub time: String,
    pub bits: String,
    pub nonce: u32,
}

/// One of `/share?hash=`.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct ShareDetail {
    pub blockhash: String,
    pub height: Option<u32>,
    pub validation_status: String,
    pub chain: String,
    pub parent: String,
    pub uncles: Vec<String>,
    pub miner_bitcoin_address: String,
    pub miner_address: String,
    pub bits: String,
    pub time: String,
    pub bitcoin_header: BitcoinHeader,
    /// How many weak shares this share carries, from its header.
    pub weak_count: u16,
    /// How many of the carried weak shares ask for an easier weak target,
    /// from its header.
    pub weak_asking: u16,
    /// This share's weak ratio `R`: its weak target over the minimum, in
    /// 1024 parts (`p2poolv2_lib::shares::weak::WEAK_RATIO_UNIT`).
    pub weak_ratio: u32,
    /// The root committing the carried weak shares, hex.
    pub weak_root: String,
    /// The carried weak shares' bodies: empty when the share carries none
    /// or they were pruned, then `weak_summary` sums them up while the body
    /// is kept and `weak_count` alone reports the count after.
    pub weak_shares: Vec<WeakShareDetail>,
    /// The summary of the carried weak shares, reported once their whole
    /// bodies were pruned one payout depth below the tip.
    #[serde(default)]
    pub weak_summary: Option<WeakSummaryDetail>,
    /// The coinbase tag of the bitcoin coinbase this share carries, when
    /// its body is stored and it has one.
    #[serde(default)]
    pub coinbase_tag: Option<String>,
}

/// The summary of a share's pruned weak shares, as `/share?hash=` reports
/// it: who their credit goes to.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct WeakSummaryDetail {
    pub groups: Vec<WeakCreditGroupDetail>,
}

/// Weak shares of one share that pay one payee alike.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct WeakCreditGroupDetail {
    /// The miner they pay out to.
    pub miner_bitcoin_address: String,
    /// Their payout level.
    pub payout_level: u8,
    /// How many of the carried weak shares the group holds.
    pub count: u32,
}

/// One weak share a share's body carries, as `/share?hash=` reports it.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct WeakShareDetail {
    /// Bitcoin header block hash of the weak share's proof of work.
    pub pow_hash: String,
    /// The miner the weak share pays out to.
    pub miner_bitcoin_address: String,
    /// Time of the weak share, as the lookup spells it.
    pub time: String,
    /// Compact target of the weak share's proof of work, hex.
    pub bits: String,
}

/// A share or uncle a miner earns weight from in the window.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct MinerShare {
    pub blockhash: String,
    pub height: u32,
    /// The window share including this uncle, `None` for a share.
    pub nephew: Option<String>,
    pub difficulty: String,
    pub weight: String,
    /// Weak shares this share's body carries; `0` when the sender (an
    /// older node) does not report it.
    #[serde(default)]
    pub weak_count: u16,
    /// The weak shares credited to this address here; on a carrying share
    /// this is 0 and `weak_count` above carries its own body's count.
    #[serde(default)]
    pub weak_shares: u32,
}

/// The PPLNS window as a whole.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Window {
    pub share_count: usize,
}

/// The PPLNS window summary `/payouts` carries. Only the share count is
/// read, for the footer; the heights and weight are ignored.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct WindowSummary {
    #[serde(default)]
    pub share_count: Option<usize>,
}

/// One payout address the current PPLNS window credits, from `/payouts`.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct PayoutRow {
    /// The payout address, rendered for this node's chain.
    pub address: String,
    /// The payee's fraction of the window's weight, after each share's own
    /// donation and fee cuts on Bitcoin Cash.
    #[serde(default)]
    pub payout_fraction: Option<f64>,
    /// Bitcoin Cash: the payout level `k` of the payee's newest credited
    /// entry in the window. `None` on Bitcoin and for a donation or fee
    /// recipient, which is never drawn.
    #[serde(default)]
    pub payout_level: Option<u8>,
    /// The smallest payment at `payout_level`, `546 * 2^k` satoshis.
    #[serde(default)]
    pub payout_level_satoshis: Option<u64>,
    /// Expected payout in satoshis if a block were found now: the fraction
    /// of the template's coinbase value. `None` without a template.
    #[serde(default)]
    pub expected_payout_satoshis: Option<f64>,
    /// Expected satoshis a month, if the payee keeps the hashrate it had in
    /// the window and the chain its difficulty. `None` without a template or a
    /// pool hashrate.
    #[serde(default)]
    pub expected_income_a_month: Option<f64>,
}

/// `/payouts?page=`: every payee the current PPLNS window credits, whether
/// or not it mines on this node, paged.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Payouts {
    /// The window as a whole.
    pub window: WindowSummary,
    /// The current template's coinbase value in satoshis, or null without a
    /// template.
    #[serde(default)]
    pub coinbase_value: Option<u64>,
    /// Payees the window credits, on every page.
    pub total: usize,
    /// The page returned, counted from 1.
    pub page: usize,
    /// Pages there are.
    pub pages: usize,
    /// This page's payees by weight, most first.
    pub payees: Vec<PayoutRow>,
}

/// `/miner?address=`.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Miner {
    pub address: String,
    pub address_type: String,
    pub anchor: String,
    pub anchor_height: u32,
    pub window: Window,
    pub share_count: usize,
    pub uncle_count: usize,
    /// Weak shares the window credits this address; `0` when the sender
    /// (an older node) does not report it.
    #[serde(default)]
    pub weak_share_count: usize,
    pub share_fraction: f64,
    pub payout_fraction: f64,
    /// The payout level `k` of this address's newest credited entry in the
    /// window, `None` with nothing in the window or on a node that predates
    /// it (rendered without the tile, as the node's page does).
    #[serde(default)]
    pub payout_level: Option<u8>,
    /// The smallest payment at `payout_level`, `546 * 2^k` satoshis.
    #[serde(default)]
    pub payout_level_satoshis: Option<u64>,
    /// Payments a month this address can expect at `payout_level`, `None`
    /// without a level, a template or a pool hashrate.
    #[serde(default)]
    pub expected_payments_a_month: Option<f64>,
    /// Satoshis a month this address can expect, `None` without a template
    /// or a pool hashrate.
    #[serde(default)]
    pub expected_income_a_month: Option<f64>,
    /// How far a month's income strays from its mean, as a fraction of it,
    /// `None` without credits, a window span, a template or a pool hashrate.
    #[serde(default)]
    pub monthly_swing: Option<f64>,
    /// The miner's hashrate from its accepted stratum submissions in the
    /// trailing ten minutes on this node, in hashes per second; `None` on a
    /// node that does not report it or a miner not mining here (rendered as
    /// a dash, as the node's page does).
    #[serde(default)]
    pub hashrate: Option<f64>,
    /// The window `hashrate` was taken from: how many submissions it holds,
    /// over how many seconds. `None` with `hashrate`.
    #[serde(default)]
    pub recent_window: Option<(usize, u64)>,
    pub shares: Vec<MinerShare>,
}

/// A worker of a miner on this node.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Worker {
    pub name: String,
    pub active: bool,
    pub accepted_work: u64,
    pub best_share: u64,
    pub last_share_at: u64,
    /// Its hashrate from its own accepted stratum submissions in the
    /// trailing ten minutes, in hashes per second; `None` on a node that
    /// does not report it or before its first one (rendered as a dash).
    #[serde(default)]
    pub hashrate: Option<f64>,
    /// Set while it goes on with an old job although the chain moved on;
    /// `None` on a node that does not report it.
    #[serde(default)]
    pub on_old_jobs: Option<OnOldJobs>,
}

/// Since when a worker has been on an old job.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
pub struct OnOldJobs {
    /// When the chain moved on without it.
    pub since: u64,
    /// Bytes of the newest job's coinbase, `None` for a miner that is not
    /// shown it.
    pub coinbase_size: Option<u64>,
}

/// A miner on this node.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct LocalMiner {
    pub address: String,
    pub workers: Vec<Worker>,
    pub accepted_work: u64,
    pub best_share: u64,
    pub last_share_at: u64,
    pub payout_fraction: Option<f64>,
    /// Its hashrate over the window behind the miners table's Hashrate
    /// column, in hashes per second, or `None` where it has no share in the
    /// window (rendered as a dash).
    #[serde(default)]
    pub hashrate: Option<f64>,
}

/// `/miners?page=` or `/miners?address=`.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(default)]
pub struct Miners {
    pub miners_online: usize,
    pub workers_online: usize,
    pub page: usize,
    pub pages: usize,
    pub page_size: usize,
    /// Shares the pool accepted since the node started, node-wide.
    pub accepted_shares_total: u64,
    /// Shares the pool rejected since the node started, node-wide.
    pub rejected_shares_total: u64,
    pub miners: Vec<LocalMiner>,
}

impl Default for Miners {
    fn default() -> Self {
        Self {
            miners_online: 0,
            workers_online: 0,
            page: 1,
            pages: 1,
            page_size: 0,
            accepted_shares_total: 0,
            rejected_shares_total: 0,
            miners: Vec::new(),
        }
    }
}

/// One entry of `/peers`: a connected libp2p peer.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Peer {
    pub ip: Option<String>,
    /// The peer's multiaddr, shown when `ip` is not known.
    pub address: String,
    /// "Inbound" or "Outbound", as the node labels the connection.
    pub direction: String,
    /// Seconds since the peer's first connection opened.
    pub connected_secs: u64,
    /// Identify's agent_version, e.g. "p2poolv2/0.0.1-alpha"; None until
    /// it arrives, or for a peer that never sends it.
    pub version: Option<String>,
    /// Latest ping round trip in milliseconds; None until the first ping,
    /// never a fabricated zero. Sub-millisecond round trips keep their
    /// fraction (e.g. 0.91 on loopback).
    pub latency_ms: Option<f64>,
}

/// A `/ws` frame: `{"topic":"Share","data":{...}}`.
#[derive(Deserialize)]
struct Event {
    topic: String,
    data: serde_json::Value,
}

/// Decode a `/ws` text frame into a share, ignoring other topics.
pub fn parse_share_event(text: &str) -> Option<Share> {
    let event: Event = serde_json::from_str(text).ok()?;
    if event.topic != "Share" {
        return None;
    }
    serde_json::from_value(event.data).ok()
}

/// The frame that subscribes to share events.
pub const SUBSCRIBE_SHARES: &str = r#"{"action":"subscribe","topic":"shares"}"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_websocket_url_without_credentials() {
        let connection = Connection {
            base: "http://127.0.0.1:46884".into(),
            user: String::new(),
            password: "pw".into(),
        };
        assert_eq!(connection.websocket_url(), "ws://127.0.0.1:46884/ws");
    }

    #[test]
    fn test_websocket_url_without_a_password_is_bare() {
        let connection = Connection {
            base: "http://127.0.0.1:46884".into(),
            user: "admin".into(),
            password: String::new(),
        };
        assert_eq!(connection.credentials(), None);
        assert_eq!(connection.websocket_url(), "ws://127.0.0.1:46884/ws");
    }

    #[test]
    fn test_websocket_url_carries_credentials() {
        let connection = Connection {
            base: "https://pool.example".into(),
            user: "u".into(),
            password: "pw".into(),
        };
        assert_eq!(
            connection.websocket_url(),
            "wss://pool.example/ws?token=dTpwdw%3D%3D"
        );
        assert_eq!(connection.credentials().as_deref(), Some("dTpwdw=="));
    }

    fn saved_login(base: &str) -> Connection {
        Connection {
            base: base.into(),
            user: "u".into(),
            password: "pw".into(),
        }
    }

    #[test]
    fn test_a_saved_login_is_used_for_its_own_address() {
        let saved = saved_login("https://pool.example");
        for base in ["https://pool.example", "https://pool.example/"] {
            let connection = Connection::with_saved_login(base, Some(saved.clone()));
            assert_eq!(connection, saved);
        }
    }

    #[test]
    fn test_a_saved_login_is_not_sent_to_another_address() {
        for base in [
            "https://other.example",
            "http://pool.example",
            "https://pool.example:8443",
            "https://pool.example.other.example",
            "https://pool.example@other.example",
            "https://pool.example/other",
            "",
        ] {
            let connection =
                Connection::with_saved_login(base, Some(saved_login("https://pool.example")));
            assert_eq!(connection.base, base);
            assert_eq!(connection.user, "");
            assert_eq!(connection.password, "");
            assert_eq!(connection.credentials(), None);
            assert!(!connection.websocket_url().contains("token="));
        }
    }

    #[test]
    fn test_a_stored_login_comes_back_with_its_address() {
        for base in ["https://pool.example", ""] {
            let login = Connection {
                user: "operator".into(),
                password: r#"p"w\ :@ü"#.into(),
                ..saved_login(base)
            };
            let stored = Connection::from_storage(&login.to_storage());
            assert_eq!(stored, Some(login.clone()));
            assert_eq!(Connection::with_saved_login(base, stored), login);
        }
        for text in ["", "pw", r#"{"user":"u","password":"pw"}"#] {
            assert_eq!(Connection::from_storage(text), None);
        }
    }

    #[test]
    fn test_a_connection_without_a_saved_password_has_no_user() {
        let no_password = Connection {
            password: String::new(),
            ..saved_login("https://pool.example")
        };
        for saved in [None, Some(no_password)] {
            let connection = Connection::with_saved_login("https://pool.example", saved);
            assert_eq!(connection.base, "https://pool.example");
            assert_eq!(connection.user, "");
            assert_eq!(connection.credentials(), None);
        }
    }

    #[test]
    fn test_error_message_prefers_the_nodes_own() {
        assert_eq!(
            error_message(400, r#"{"error":"Invalid address 'x'"}"#, "/miner"),
            "Invalid address 'x'"
        );
        assert!(error_message(401, "", "/miners").starts_with("Unauthorized"));
        assert!(error_message(404, "", "/miners").contains("not served by this node"));
        assert_eq!(error_message(500, "boom", "/x"), "HTTP 500: boom");
    }

    #[test]
    fn test_a_frontend_page_in_place_of_json_is_a_missing_endpoint() {
        let decoded = decode::<Site>("<!doctype html><p>frontend</p>", "/network?x=1");
        assert_eq!(
            decoded,
            Err(
                "/network is not served by this node; upgrade it to a release with this endpoint."
                    .to_string()
            )
        );
        assert!(
            decode::<Site>("{}", "/network")
                .unwrap_err()
                .contains("unexpected form")
        );
    }

    #[test]
    fn test_site_decodes_both_payout_cuts() {
        let decoded = decode::<Site>(
            r#"{"network":"Bitcoin Cash mainnet","badge":"mainnet","sv2_port":46887,
                "node_fee_bp":100,"donation_bp":250}"#,
            "/network",
        )
        .unwrap();
        assert_eq!(decoded.node_fee_bp, Some(100));
        assert_eq!(decoded.donation_bp, Some(250));
    }

    #[test]
    fn test_site_older_node_leaves_the_payout_cuts_absent() {
        let decoded = decode::<Site>(
            r#"{"network":"Bitcoin Cash mainnet","badge":"mainnet"}"#,
            "/network",
        )
        .unwrap();
        assert_eq!(decoded.node_fee_bp, None);
        assert_eq!(decoded.donation_bp, None);
    }

    #[test]
    fn test_cuts_line_prints_the_fee_before_the_donation() {
        let site = Site {
            network: "Bitcoin Cash mainnet".to_string(),
            badge: "mainnet".to_string(),
            sv2_port: None,
            sv2_pubkey: None,
            node_fee_bp: Some(125),
            donation_bp: Some(50),
        };
        assert_eq!(
            site.cuts_line(),
            Some("Fee 1.25% \u{b7} Donation 0.5%".to_string())
        );
    }

    #[test]
    fn test_cuts_line_keeps_a_fee_alone() {
        let site = Site {
            network: "Bitcoin Cash mainnet".to_string(),
            badge: "mainnet".to_string(),
            sv2_port: None,
            sv2_pubkey: None,
            node_fee_bp: Some(100),
            donation_bp: None,
        };
        assert_eq!(site.cuts_line(), Some("Fee 1%".to_string()));
    }

    #[test]
    fn test_cuts_line_keeps_a_donation_alone() {
        let site = Site {
            network: "Bitcoin Cash mainnet".to_string(),
            badge: "mainnet".to_string(),
            sv2_port: None,
            sv2_pubkey: None,
            node_fee_bp: None,
            donation_bp: Some(250),
        };
        assert_eq!(site.cuts_line(), Some("Donation 2.5%".to_string()));
    }

    #[test]
    fn test_cuts_line_is_absent_when_the_node_sends_neither_cut() {
        let site = Site {
            network: "Bitcoin Cash mainnet".to_string(),
            badge: "mainnet".to_string(),
            sv2_port: None,
            sv2_pubkey: None,
            node_fee_bp: None,
            donation_bp: None,
        };
        assert_eq!(site.cuts_line(), None);
    }

    #[test]
    fn test_parse_share_event() {
        let frame = r#"{"topic":"Share","data":{"blockhash":"ab","prev_blockhash":"cd","height":7,
            "miner_bitcoin_address":"bchtest:q","miner_address":"tp2pool:q","timestamp":5,
            "bits":486604799,"uncles":[{"blockhash":"ef","prev_blockhash":"aa",
            "miner_bitcoin_address":"bchtest:u","miner_address":"tp2pool:u","timestamp":4,
            "height":6}]}}"#;
        let share = parse_share_event(frame).unwrap();
        assert_eq!(share.height, 7);
        assert_eq!(share.bits, 0x1d00_ffff);
        assert_eq!(share.uncles[0].height, Some(6));
        assert!(parse_share_event(r#"{"topic":"Peer","data":{}}"#).is_none());
        assert!(parse_share_event("not json").is_none());
    }

    #[test]
    fn test_miners_page_parses() {
        let body = r#"{"miners_online":1,"workers_online":2,"total":1,"page":1,"pages":1,
            "page_size":25,"accepted_shares_total":3,"rejected_shares_total":1,
            "miners":[{"address":"bchtest:q","workers":[{"name":"rig",
            "active":true,"accepted_work":10,"best_share":5,"last_share_at":9}],
            "accepted_work":10,"best_share":5,"last_share_at":9,"payout_fraction":null,
            "hashrate":7590000}]}"#;
        let miners: Miners = serde_json::from_str(body).unwrap();
        assert_eq!(miners.accepted_shares_total, 3);
        assert_eq!(miners.rejected_shares_total, 1);
        assert_eq!(miners.miners[0].workers[0].name, "rig");
        assert_eq!(miners.miners[0].payout_fraction, None);
        assert_eq!(miners.miners[0].hashrate, Some(7.59e6));
    }

    #[test]
    fn a_worker_on_an_old_job_parses() {
        let body = r#"{"name":"rig","active":true,"accepted_work":10,"best_share":5,
            "last_share_at":9,"hashrate":null,
            "on_old_jobs":{"since":7,"coinbase_size":6255}}"#;
        let worker: Worker = serde_json::from_str(body).unwrap();
        assert_eq!(
            worker.on_old_jobs,
            Some(OnOldJobs {
                since: 7,
                coinbase_size: Some(6_255)
            })
        );
    }

    #[test]
    fn a_worker_of_a_node_that_does_not_report_old_jobs_parses() {
        let body = r#"{"name":"rig","active":true,"accepted_work":10,"best_share":5,
            "last_share_at":9}"#;
        let worker: Worker = serde_json::from_str(body).unwrap();
        assert_eq!(worker.on_old_jobs, None);
    }

    #[test]
    fn test_miners_page_parses_without_the_hashrate() {
        // A node that predates the Hashrate column still answers the WASM app.
        let body = r#"{"miners_online":1,"workers_online":2,"total":1,"page":1,"pages":1,
            "page_size":25,"miners":[{"address":"bchtest:q","workers":[],
            "accepted_work":10,"best_share":5,"last_share_at":9,"payout_fraction":null}]}"#;
        let miners: Miners = serde_json::from_str(body).unwrap();
        assert_eq!(miners.miners[0].hashrate, None);
    }

    #[test]
    fn test_miners_page_parses_without_the_share_totals() {
        // A node older than these fields still answers the WASM app.
        let body = r#"{"miners_online":1,"workers_online":2,"total":1,"page":1,"pages":1,
            "page_size":25,"miners":[]}"#;
        let miners: Miners = serde_json::from_str(body).unwrap();
        assert_eq!(miners.accepted_shares_total, 0);
        assert_eq!(miners.rejected_shares_total, 0);
    }

    #[test]
    fn test_miner_report_parses_its_income_tiles() {
        let body = r#"{"address":"bchtest:q","address_type":"payout","anchor":"aa",
            "anchor_height":30,"window":{"share_count":30},"share_count":7,
            "uncle_count":1,"share_fraction":0.1,"payout_fraction":0.01,
            "payout_level":5,"payout_level_satoshis":17472,
            "expected_payments_a_month":17.17,"expected_income_a_month":300000.0,
            "monthly_swing":0.308,"shares":[]}"#;
        let report: Miner = serde_json::from_str(body).unwrap();
        assert_eq!(report.payout_level, Some(5));
        assert_eq!(report.payout_level_satoshis, Some(17_472));
        assert_eq!(report.expected_payments_a_month, Some(17.17));
        assert_eq!(report.expected_income_a_month, Some(300_000.0));
        assert_eq!(report.monthly_swing, Some(0.308));
    }

    #[test]
    fn test_miner_report_parses_its_stratum_hashrate() {
        let body = r#"{"address":"bchtest:q","address_type":"payout","anchor":"aa",
            "anchor_height":30,"window":{"share_count":30},"share_count":7,
            "uncle_count":1,"share_fraction":0.1,"payout_fraction":0.01,
            "shares":[],"hashrate":8500000.0,"recent_window":[42,600]}"#;
        let report: Miner = serde_json::from_str(body).unwrap();
        assert_eq!(report.hashrate, Some(8.5e6));
        assert_eq!(report.recent_window, Some((42, 600)));
    }

    #[test]
    fn test_miner_report_parses_without_the_income_tiles() {
        // A node that predates them (or has nothing to estimate from)
        // still answers the WASM app.
        let body = r#"{"address":"bchtest:q","address_type":"payout","anchor":"aa",
            "anchor_height":30,"window":{"share_count":30},"share_count":0,
            "uncle_count":0,"share_fraction":0.0,"payout_fraction":0.0,
            "payout_level":null,"payout_level_satoshis":null,
            "expected_payments_a_month":null,"expected_income_a_month":null,
            "monthly_swing":null,"shares":[]}"#;
        let report: Miner = serde_json::from_str(body).unwrap();
        assert_eq!(report.payout_level, None);
        assert_eq!(report.expected_income_a_month, None);
        assert_eq!(report.monthly_swing, None);

        let older = r#"{"address":"bchtest:q","address_type":"payout","anchor":"aa",
            "anchor_height":30,"window":{"share_count":30},"share_count":0,
            "uncle_count":0,"share_fraction":0.0,"payout_fraction":0.0,
            "shares":[]}"#;
        let report: Miner = serde_json::from_str(older).unwrap();
        assert_eq!(report.payout_level, None);
        assert_eq!(report.payout_level_satoshis, None);
        assert_eq!(report.expected_payments_a_month, None);
        assert_eq!(report.expected_income_a_month, None);
        assert_eq!(report.monthly_swing, None);
    }

    #[test]
    fn test_kpi_parses_the_tile_scalars() {
        let body = r#"{"hashrate":{"pool_hashrate":1.0,"local_hashrate":
            {"value":2.0,"sample_time":1700000000,"window_secs":600},
            "network_hashrate":3.0,"share_difficulty":4.0,
            "work_since_last_block":5.0,"network_difficulty":6.0,
            "network_difficulty_from_hashrate":7.0,
            "block_interval_secs":600.0},
            "miners":{"miners_online":1,"workers_online":2,
            "accepted_shares_total":3,"rejected_shares_total":4},
            "chain":{"tip_height":5},
            "blocks":{"total":6,"last_bitcoin_time":1700000000}}"#;
        let kpi: Kpi = serde_json::from_str(body).unwrap();
        assert_eq!(kpi.hashrate.pool_hashrate, Some(1.0));
        assert_eq!(kpi.hashrate.local_hashrate.value, Some(2.0));
        assert_eq!(kpi.hashrate.local_hashrate.sample_time, Some(1_700_000_000));
        assert_eq!(kpi.hashrate.local_hashrate.window_secs, 600);
        assert_eq!(kpi.hashrate.network_hashrate, Some(3.0));
        assert_eq!(kpi.hashrate.share_difficulty, Some(4.0));
        assert_eq!(kpi.hashrate.work_since_last_block, Some(5.0));
        assert_eq!(kpi.hashrate.network_difficulty, Some(6.0));
        assert_eq!(kpi.hashrate.network_difficulty_from_hashrate, Some(7.0));
        assert_eq!(kpi.hashrate.block_interval_secs, 600.0);
        assert_eq!(kpi.miners.miners_online, 1);
        assert_eq!(kpi.miners.workers_online, 2);
        assert_eq!(kpi.miners.accepted_shares_total, 3);
        assert_eq!(kpi.miners.rejected_shares_total, 4);
        assert_eq!(kpi.chain.tip_height, Some(5));
        assert_eq!(kpi.blocks.total, 6);
        assert_eq!(kpi.blocks.last_bitcoin_time, Some(1_700_000_000));
    }

    #[test]
    fn test_payouts_parses_its_payees_and_template() {
        let body = r#"{"anchor":"aa","anchor_height":30,
            "window":{"newest_height":30,"oldest_height":1,"share_count":30,"weight":"1000"},
            "coinbase_value":312500000,"total":2,"page":1,"pages":1,"page_size":25,
            "payees":[
                {"address":"bchtest:qminer","weight":"600","payout_fraction":0.6,
                 "payout_level":5,"payout_level_satoshis":17472,
                 "expected_payout_satoshis":187500000.0,"expected_income_a_month":1000000.0},
                {"address":"bchtest:qdonate","weight":"400","payout_fraction":0.4,
                 "payout_level":null,"payout_level_satoshis":null,
                 "expected_payout_satoshis":125000000.0,"expected_income_a_month":null}
            ]}"#;
        let payouts: Payouts = decode(body, "/payouts").unwrap();
        assert_eq!(payouts.window.share_count, Some(30));
        assert_eq!(payouts.coinbase_value, Some(312_500_000));
        assert_eq!(payouts.total, 2);
        assert_eq!(payouts.page, 1);
        assert_eq!(payouts.pages, 1);
        assert_eq!(payouts.payees.len(), 2);
        assert_eq!(payouts.payees[0].address, "bchtest:qminer");
        assert_eq!(payouts.payees[0].payout_fraction, Some(0.6));
        assert_eq!(payouts.payees[0].payout_level, Some(5));
        assert_eq!(payouts.payees[0].payout_level_satoshis, Some(17_472));
        assert_eq!(
            payouts.payees[0].expected_payout_satoshis,
            Some(187_500_000.0)
        );
        assert_eq!(payouts.payees[0].expected_income_a_month, Some(1_000_000.0));
        assert_eq!(payouts.payees[1].payout_level, None);
        assert_eq!(payouts.payees[1].expected_income_a_month, None);
    }

    #[test]
    fn test_payouts_without_a_template_leaves_expected_payouts_absent() {
        let body = r#"{"window":{"share_count":30},"coinbase_value":null,
            "total":1,"page":1,"pages":1,
            "payees":[{"address":"bchtest:qminer","weight":"600",
            "payout_fraction":0.6,"payout_level":5,"payout_level_satoshis":17472,
            "expected_payout_satoshis":null,"expected_income_a_month":null}]}"#;
        let payouts: Payouts = decode(body, "/payouts").unwrap();
        assert_eq!(payouts.coinbase_value, None);
        assert_eq!(payouts.payees[0].payout_fraction, Some(0.6));
        assert_eq!(payouts.payees[0].payout_level, Some(5));
        assert_eq!(payouts.payees[0].expected_payout_satoshis, None);
        assert_eq!(payouts.payees[0].expected_income_a_month, None);
    }

    #[test]
    fn test_payouts_older_node_leaves_optional_fields_absent() {
        // A node that predates the template and per-row columns still
        // answers the WASM app.
        let body = r#"{"window":{},"total":1,"page":1,"pages":1,
            "payees":[{"address":"bchtest:qminer"}]}"#;
        let payouts: Payouts = decode(body, "/payouts").unwrap();
        assert_eq!(payouts.window.share_count, None);
        assert_eq!(payouts.coinbase_value, None);
        assert_eq!(payouts.payees[0].payout_fraction, None);
        assert_eq!(payouts.payees[0].payout_level, None);
        assert_eq!(payouts.payees[0].payout_level_satoshis, None);
        assert_eq!(payouts.payees[0].expected_payout_satoshis, None);
        assert_eq!(payouts.payees[0].expected_income_a_month, None);
    }

    #[test]
    fn test_found_block_parses_its_kept_effort() {
        let body = r#"{"bitcoin_height":100,"bitcoin_blockhash":"aa",
            "share_blockhash":"bb","bitcoin_time":1700000000,
            "miner_bitcoin_address":"miner",
            "effort":{"work":900000.0,"network_difficulty":600000.0}}"#;
        let block: FoundBlock = serde_json::from_str(body).unwrap();
        assert_eq!(
            block.effort,
            Some(FoundBlockEffort {
                work: 900_000.0,
                network_difficulty: Some(600_000.0),
            })
        );
    }

    #[test]
    fn test_found_block_summary_parses_its_window_and_averages() {
        let body = r#"{"total":7,
            "blocks":[{"bitcoin_height":100,"bitcoin_blockhash":"aa",
              "share_blockhash":"bb","bitcoin_time":1700000000,
              "miner_bitcoin_address":"miner","effort":null,"coinbase_tag":null}],
            "effort_averages":{"newest_10":1.25,"newest_50":null,
              "newest_100":0.91,"all":0.93},
            "window":{"seconds":3600,
              "chart_blocks":[{"bitcoin_height":100,"bitcoin_time":1700000000}],
              "tag_counts":[{"tag":"P2Poolv2","count":2},{"tag":null,"count":1}]}}"#;
        let summary: FoundBlockSummary = serde_json::from_str(body).unwrap();
        assert_eq!(summary.total, 7);
        assert_eq!(summary.blocks.len(), 1);
        assert_eq!(summary.effort_averages.newest_10, Some(1.25));
        assert_eq!(summary.effort_averages.newest_50, None);
        assert_eq!(summary.effort_averages.newest_100, Some(0.91));
        assert_eq!(summary.effort_averages.all, Some(0.93));
        let window = summary.window.unwrap();
        assert_eq!(window.seconds, 3_600);
        assert_eq!(
            window.chart_blocks,
            vec![FoundBlockChartPoint {
                bitcoin_height: 100,
                bitcoin_time: 1_700_000_000,
            }]
        );
        assert_eq!(
            window.tag_counts,
            vec![
                FoundBlockTagCount {
                    tag: Some("P2Poolv2".to_string()),
                    count: 2,
                },
                FoundBlockTagCount {
                    tag: None,
                    count: 1
                },
            ]
        );
    }

    #[test]
    fn test_found_block_summary_parses_without_a_window() {
        let body = r#"{"total":0,"blocks":[],
            "effort_averages":{"newest_10":null,"newest_50":null,
              "newest_100":null,"all":null}}"#;
        let summary: FoundBlockSummary = serde_json::from_str(body).unwrap();
        assert_eq!(summary.total, 0);
        assert!(summary.blocks.is_empty());
        assert_eq!(summary.effort_averages.all, None);
        assert_eq!(summary.window, None);
    }

    #[test]
    fn test_found_block_parses_without_a_snapshot() {
        // A block accepted before snapshots were kept arrives with no effort,
        // and a node that keeps them still sends null for such a block.
        let annotated_node = r#"{"bitcoin_height":99,"bitcoin_blockhash":"cc",
            "share_blockhash":"dd","bitcoin_time":1699999999,
            "miner_bitcoin_address":"miner","effort":null}"#;
        let null_effort: FoundBlock = serde_json::from_str(annotated_node).unwrap();
        assert_eq!(null_effort.effort, None);

        let older_node = r#"{"bitcoin_height":99,"bitcoin_blockhash":"cc",
            "share_blockhash":"dd","bitcoin_time":1699999999,
            "miner_bitcoin_address":"miner"}"#;
        let missing_field: FoundBlock = serde_json::from_str(older_node).unwrap();
        assert_eq!(missing_field.effort, None);
    }

    #[test]
    fn test_peers_page_parses_the_json_field_names() {
        // The names the node's /peers answers with, in one row that has
        // everything and one straight after its connection opened (no IP,
        // version or ping yet); peer_id is node bookkeeping, ignored here.
        let body = r#"[{"peer_id":"12D3KooWExample","ip":"127.0.0.1",
            "address":"/ip4/127.0.0.1/tcp/6884","direction":"Inbound",
            "connected_secs":1337,"version":"p2poolv2/0.0.1-alpha",
            "latency_ms":0.914},
            {"peer_id":"12D3KooWOther","ip":null,
            "address":"/ip6/2001:db8::1/tcp/6884","direction":"Outbound",
            "connected_secs":0,"version":null,"latency_ms":null}]"#;
        let peers: Vec<Peer> = serde_json::from_str(body).unwrap();
        assert_eq!(peers.len(), 2);
        assert_eq!(peers[0].ip.as_deref(), Some("127.0.0.1"));
        assert_eq!(peers[0].address, "/ip4/127.0.0.1/tcp/6884");
        assert_eq!(peers[0].direction, "Inbound");
        assert_eq!(peers[0].connected_secs, 1_337);
        assert_eq!(peers[0].version.as_deref(), Some("p2poolv2/0.0.1-alpha"));
        assert_eq!(peers[0].latency_ms, Some(0.914));
        assert_eq!(peers[1].ip, None);
        assert_eq!(peers[1].direction, "Outbound");
        assert_eq!(peers[1].connected_secs, 0);
        assert_eq!(peers[1].version, None);
        assert_eq!(peers[1].latency_ms, None);
    }

    #[test]
    fn test_share_detail_parses_the_coinbase_tag() {
        let body = r#"{"blockhash":"ab","height":7,"validation_status":"BlockValid",
            "chain":"Confirmed","parent":"cd","uncles":[],
            "miner_bitcoin_address":"bchtest:q","miner_address":"tp2pool:q",
            "bits":"0x1c01773c","time":"2026-12-07 10:45:51 UTC",
            "bitcoin_header":{"block_hash":"00","version":2,"prev_blockhash":"11",
            "merkle_root":"22","time":"2026-12-07 10:45:51 UTC",
            "bits":"0x1c01773c","nonce":0},
            "weak_count":0,"weak_asking":0,"weak_ratio":1024,"weak_root":"",
            "weak_shares":[],
            "coinbase_tag":"P2Poolv2 | CyberAshven | Knuth 1.7.0 | a0w7dk"}"#;
        let share: ShareDetail = serde_json::from_str(body).unwrap();
        assert_eq!(
            share.coinbase_tag.as_deref(),
            Some("P2Poolv2 | CyberAshven | Knuth 1.7.0 | a0w7dk")
        );
    }

    #[test]
    fn test_share_detail_parses_without_a_coinbase_tag() {
        // A share whose body carried no tag, or an older node's answer,
        // still parses: the field is optional.
        let body = r#"{"blockhash":"ab","height":7,"validation_status":"BlockValid",
            "chain":"Confirmed","parent":"cd","uncles":[],
            "miner_bitcoin_address":"bchtest:q","miner_address":"tp2pool:q",
            "bits":"0x1c01773c","time":"2026-12-07 10:45:51 UTC",
            "bitcoin_header":{"block_hash":"00","version":2,"prev_blockhash":"11",
            "merkle_root":"22","time":"2026-12-07 10:45:51 UTC",
            "bits":"0x1c01773c","nonce":0},
            "weak_count":0,"weak_asking":0,"weak_ratio":1024,"weak_root":"",
            "weak_shares":[]}"#;
        let share: ShareDetail = serde_json::from_str(body).unwrap();
        assert_eq!(share.coinbase_tag, None);
    }

    #[test]
    fn test_request_error_distinguishes_api_not_found_from_unserved_route() {
        let missing = RequestError::from_http_error(
            404,
            r#"{"error":"Found block not found"}"#,
            "/found_block?hash=aa",
        );
        assert!(missing.is_not_found());
        assert_eq!(missing.message, "Found block not found");

        let unserved = RequestError::from_http_error(404, "", "/found_block?hash=aa");
        assert!(!unserved.is_not_found());
        assert!(unserved.message.contains("is not served by this node"));

        let server_error =
            RequestError::from_http_error(500, r#"{"error":"boom"}"#, "/found_block?hash=aa");
        assert!(!server_error.is_not_found());
        assert_eq!(server_error.message, "boom");
    }
}
