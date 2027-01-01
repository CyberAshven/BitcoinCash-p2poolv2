// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The dashboard's pages, rendered to HTML in Rust.
//!
//! The layout and stylesheet are CashDragon0's design from PR #8, rebuilt
//! here without a script: every page has the same menu bar, a search box and
//! a trail back to the overview, its pop-ups are pages of their own, long
//! tables are split into pages with links, and a miner's workers open with
//! an HTML `<details>`. The overview reloads every 30 seconds unless `?auto=off`
//! pauses it, and chart tooltips are hit zones with styled tips plus SVG titles.
//! Every value is escaped by maud.

pub(crate) mod give_shares;
pub(crate) mod out_of_band;

use super::ShareSeriesItem;
use super::assets;
use super::chart::{ChartBlock, Series, line_chart, line_chart_with};
use super::history::Sample;
use crate::api::endpoints::miner::{MinerResponse, MinerShare};
use crate::api::endpoints::share::ShareLookupOutput;
use crate::api::endpoints::share_address::ShareAddressResponse;
use bitcoin::{Amount, BlockHash, CompactTarget, Denomination, Target};
use maud::{DOCTYPE, Html, html};
use out_of_band::ExtraFees;
use p2poolv2_lib::accounting::stats::worker::OnOldJobs;
use p2poolv2_lib::address::bch_share::BchShareNetwork;
use p2poolv2_lib::node::connection_tracker::{ConnectionDirection, PeerInfoResponse};
use p2poolv2_lib::node::trusted_share::{self, DeepSplitStage, DeepSplitStatus, ShareToCopy};
use p2poolv2_lib::node::unknown_pool_blocks::{UnknownPoolBlockStage, UnknownPoolBlockStatus};
use p2poolv2_lib::node::upgrade_watch::{UpgradeStage, UpgradeStatus};
use p2poolv2_lib::shares::weak::WEAK_RATIO_UNIT;
use p2poolv2_lib::store::found_block::EffortSnapshot;
use serde::Serialize;
use time::OffsetDateTime;
use time::macros::format_description;

/// Seconds between refreshes of the overview page while auto is on.
pub(crate) const OVERVIEW_REFRESH_SECONDS: u32 = 30;

/// Hashrate chart time ranges, keyed by the `?range=` query value.
/// `(query key, button label, newest samples kept, period word for titles)`.
/// The node reads its full 30-day ring and count-slices it, so no window
/// seconds are needed here (unlike the replica, which fetches `/hashrate`).
const RANGES: [(&str, &str, usize, u64, &str); 4] = [
    ("1h", "Hour", 60, 3600, "hour"),
    ("24h", "Day", 1440, 86400, "day"),
    ("1w", "Week", 10080, 604800, "week"),
    ("1m", "Month", 43200, 2592000, "month"),
];

/// The `?range=` key's window in seconds: found blocks at least this old
/// fall outside the chart's window and are not drawn on it.
pub(crate) fn range_window_secs(range_key: &str) -> u64 {
    RANGES
        .iter()
        .find(|(key, ..)| *key == range_key)
        .map_or_else(|| RANGES[1].3, |(_, _, _, window_secs, _)| *window_secs)
}

/// The `?range=` key's sample count: the chart draws this many of the
/// newest samples.
pub(crate) fn range_sample_count(range_key: &str) -> usize {
    RANGES
        .iter()
        .find(|(key, ..)| *key == range_key)
        .map_or_else(|| RANGES[1].2, |(_, _, max_samples, ..)| *max_samples)
}

/// The range shown when `?range=` is missing or names no known range.
const DEFAULT_RANGE: &str = "24h";

/// `value` if it names a range in [`RANGES`], otherwise [`DEFAULT_RANGE`].
/// Returns a key from the static table, so the lifetime is `'static`.
pub(crate) fn normalize_range(value: Option<&str>) -> &'static str {
    RANGES
        .iter()
        .find(|(key, ..)| Some(*key) == value)
        .map(|(key, ..)| *key)
        .unwrap_or(DEFAULT_RANGE)
}

/// The overview's stateless auto-refresh toggle, read from `?auto=`:
/// `?auto=on` (the default) or `?auto=off`. On page 1 with `Auto::On` the
/// overview's head carries a 30 second meta refresh; the header shows the
/// matching button, or a hidden same-width slot when this page is not the
/// overview.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Auto {
    On,
    Off,
}

impl Auto {
    /// A missing `?auto=` parameter or any value other than `off` selects
    /// `Auto::On`; only `?auto=off` selects `Auto::Off`.
    pub(crate) fn from_query(auto: Option<&str>) -> Auto {
        match auto {
            Some("off") => Auto::Off,
            _ => Auto::On,
        }
    }

    /// Seconds until the overview reloads itself, or the error page shown in
    /// its place; none while auto is off.
    pub(crate) fn refresh_seconds(self) -> Option<u32> {
        match self {
            Auto::On => Some(OVERVIEW_REFRESH_SECONDS),
            Auto::Off => None,
        }
    }
}

/// Rows on one page of a long table.
pub(crate) const PAGE_SIZE: usize = 25;

/// A chart series toggle from its query parameter: only `?pool=0`/`?node=0`
/// hides the series, anything else (including a missing parameter) shows it.
pub(crate) fn series_on(value: Option<&str>) -> bool {
    value != Some("0")
}

/// The network series toggle: unlike Pool and Node, the network line is
/// opt-in, so it shows only for `?network=1` and a missing (or any other)
/// parameter keeps the default URL clean.
pub(crate) fn network_on(value: Option<&str>) -> bool {
    value == Some("1")
}

/// The opt-in toggle the Sharechain tab's miners/workers count lines use,
/// the same rule as [`network_on`]: only `?miners=1`/`?workers=1` shows
/// them, so the default Sharechain URL stays clean of both.
pub(crate) fn series_opt_in_on(value: Option<&str>) -> bool {
    value == Some("1")
}

/// The query fragment carrying the chart series toggles: pool, node
/// and the found-block diamonds carry their turns off, network carries its
/// turn on (it is opt-in), so `""` is the default state. The Sharechain
/// tab's height/dmin/dmax/uncles/weak toggles are emitted only when
/// `chart_key` is `"sharechain"`, so the hashrate tab's URLs never change;
/// its miners/workers count lines are opt-in too, so they carry their
/// turns on there (both off by default, like network).
#[allow(clippy::too_many_arguments)] // one bool per toggle series: a state struct would only move the list
pub(crate) fn series_q(
    pool_on: bool,
    node_on: bool,
    network_on: bool,
    blocks_on: bool,
    height_on: bool,
    dmin_on: bool,
    dmax_on: bool,
    uncles_on: bool,
    weak_on: bool,
    miners_on: bool,
    workers_on: bool,
    chart_key: &str,
) -> String {
    let mut query = String::new();
    if !pool_on {
        query.push_str("&pool=0");
    }
    if !node_on {
        query.push_str("&node=0");
    }
    if network_on {
        query.push_str("&network=1");
    }
    if !blocks_on {
        query.push_str("&blocks=0");
    }
    if chart_key == "sharechain" {
        if !height_on {
            query.push_str("&height=0");
        }
        if !dmin_on {
            query.push_str("&dmin=0");
        }
        if !dmax_on {
            query.push_str("&dmax=0");
        }
        if !uncles_on {
            query.push_str("&uncles=0");
        }
        if !weak_on {
            query.push_str("&weak=0");
        }
        if miners_on {
            query.push_str("&miners=1");
        }
        if workers_on {
            query.push_str("&workers=1");
        }
    }
    query
}

/// The two chart tabs a dashboard card can show.
const CHART_TABS: [(&str, &str); 2] = [("hashrate", "Hashrate"), ("sharechain", "Sharechain")];

/// `value` if it names a chart tab; `"hashrate"` otherwise.
pub(crate) fn normalize_chart(value: Option<&str>) -> &'static str {
    for (key, _label) in CHART_TABS {
        if value == Some(key) {
            return key;
        }
    }
    "hashrate"
}

/// The extra query fragment a Sharechain-state URL needs; the hashrate
/// tab is the default, so its URLs stay clean.
pub(crate) fn chart_arg(chart_key: &str) -> &'static str {
    if chart_key == "sharechain" {
        "&chart=sharechain"
    } else {
        ""
    }
}

/// What every page shows about the node it is served by. `/network` serves
/// it as JSON for frontends such as `p2poolv2_web`.
#[derive(Serialize)]
pub(crate) struct Site {
    /// The chain this node mines, for example "Bitcoin Cash chipnet".
    pub(crate) network: String,
    /// The short name in the header badge, for example "chipnet".
    pub(crate) badge: String,
    /// Whether the node has an API login, so the header offers the Admin
    /// button that leads to `/signin`.
    pub(crate) auth: bool,
    /// The port the stratum V2 endpoint listens on, or `None` when the node
    /// runs without SV2; the help page then prints a placeholder.
    pub(crate) sv2_port: Option<u16>,
    /// The stratum V2 authority public key the node pins, or `None` when it
    /// runs without Noise keys; the help page then prints `Not configured`.
    pub(crate) sv2_pubkey: Option<String>,
}

/// The menu bar's pages.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tab {
    Dashboard,
    Blocks,
    Miners,
    Help,
    /// A page that belongs to no tab, such as an error.
    None,
}

const TABS: [(Tab, &str, &str); 4] = [
    (Tab::Dashboard, "Dashboard", "/dashboard"),
    (Tab::Blocks, "Blocks", "/dashboard/blocks"),
    (Tab::Miners, "Miners", "/dashboard/miners"),
    (Tab::Help, "Help", "/dashboard/help"),
];

/// One step of the trail at the top of a page. The last step is the page
/// itself and has no link.
pub(crate) struct Crumb {
    pub(crate) label: String,
    pub(crate) href: Option<String>,
}

impl Crumb {
    fn link(label: impl Into<String>, href: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            href: Some(href.into()),
        }
    }

    fn here(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            href: None,
        }
    }
}

/// Which page of a long table is shown, counted from 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Paging {
    pub(crate) page: usize,
    pub(crate) pages: usize,
}

impl Paging {
    /// The page `requested` of `rows` rows, clamped to the pages there are.
    pub(crate) fn of(requested: Option<usize>, rows: usize) -> Self {
        let pages = rows.div_ceil(PAGE_SIZE).max(1);
        let page = requested.unwrap_or(1).clamp(1, pages);
        Self { page, pages }
    }

    /// The rows of `all` on this page.
    pub(crate) fn slice<'a, T>(&self, all: &'a [T]) -> &'a [T] {
        let start = ((self.page - 1) * PAGE_SIZE).min(all.len());
        let end = (start + PAGE_SIZE).min(all.len());
        &all[start..end]
    }
}

/// A confirmed share or one of its uncles, as the overview lists it.
pub(crate) struct ShareRow {
    pub(crate) height: Option<u32>,
    pub(crate) blockhash: String,
    pub(crate) time: u32,
    pub(crate) payout_address: String,
    pub(crate) share_address: String,
    /// `None` for an uncle, whose bits the list does not carry.
    pub(crate) difficulty: Option<f64>,
    pub(crate) is_uncle: bool,
    pub(crate) is_block: bool,
    /// Weak shares this share's body carries; always 0 for an uncle.
    pub(crate) weak_count: u16,
}

/// A block the pool found.
pub(crate) struct FoundBlockRow {
    /// Bitcoin Cash height.
    pub(crate) height: u64,
    pub(crate) block_hash: BlockHash,
    /// The share whose header carries the block.
    pub(crate) share_hash: BlockHash,
    /// Unix seconds of the block header.
    pub(crate) time: u32,
    /// Payout address of the miner that found it.
    pub(crate) payout_address: String,
    /// The work since the previous find over the difficulty of the header
    /// that claimed it, kept when the block was accepted.
    pub(crate) effort: Option<EffortSnapshot>,
}

/// Everything the overview shows.
pub(crate) struct Overview {
    pub(crate) site: Site,
    pub(crate) now: u64,
    /// What out-of-band transactions bring in; none when the service is off.
    pub(crate) extra_fees: Option<ExtraFees>,
    pub(crate) tip_height: Option<u32>,
    pub(crate) pool_hashrate: Option<f64>,
    pub(crate) local_hashrate: Option<f64>,
    pub(crate) network_hashrate: Option<f64>,
    pub(crate) network_difficulty: Option<f64>,
    /// Current pool share difficulty (the newest prepared notify's ASERT
    /// target, in the share chain's units), read live from the job tracker.
    pub(crate) share_difficulty: Option<f64>,
    /// Work accumulated since the last accepted block find: the numerator
    /// of the block effort metric, from the metrics actor. Runtime-only.
    pub(crate) work_since_last_block: Option<f64>,
    pub(crate) miners_online: usize,
    pub(crate) workers_online: usize,
    /// Shares the pool accepted since the node started, node-wide.
    pub(crate) accepted_shares_total: u64,
    /// Shares the pool rejected since the node started, node-wide.
    pub(crate) rejected_shares_total: u64,
    pub(crate) samples: Vec<Sample>,
    /// Blocks the pool found in all.
    pub(crate) blocks_found: usize,
    /// The newest of them, newest first.
    pub(crate) blocks: Vec<FoundBlockRow>,
    /// The newest confirmed shares, newest first, uncles under the share that
    /// includes them, at most `super::OVERVIEW_SHARES` heights and at most
    /// `super::OVERVIEW_ROWS` rows, so the panel keeps the same size on
    /// every refresh.
    pub(crate) shares: Vec<ShareRow>,
    /// Connected libp2p peers, longest uptime first, as `/peers` answers.
    pub(crate) peers: Vec<PeerInfoResponse>,
    /// The overview's stateless auto-refresh toggle, from `?auto=`.
    pub(crate) auto: Auto,
    /// The normalized `?range=` key selecting the chart window, from
    /// [`normalize_range`].
    pub(crate) range_key: &'static str,
    /// Whether the pool line shows, from `?pool=0`.
    pub(crate) pool_on: bool,
    /// Whether this node's line shows, from `?node=0`.
    pub(crate) node_on: bool,
    /// Whether the network line shows, from `?network=1` (opt-in).
    pub(crate) network_on: bool,
    /// Whether the found-block diamonds show, from `?blocks=0`.
    pub(crate) blocks_on: bool,
    /// The pool's found blocks inside the chart's window, for the chart's
    /// diamonds and Block tooltip rows.
    pub(crate) chart_blocks: Vec<ChartBlock>,
    /// Which chart tab is active: `"hashrate"` or `"sharechain"`.
    pub(crate) chart_key: &'static str,
    /// The sharechain lines: whether the height line shows (true by default).
    pub(crate) height_on: bool,
    /// Whether the min diff line shows (true by default).
    pub(crate) dmin_on: bool,
    /// Whether the max diff line shows (true by default).
    pub(crate) dmax_on: bool,
    /// Whether the uncle count line shows (true by default).
    pub(crate) uncles_on: bool,
    /// Whether the weak count line shows (true by default).
    pub(crate) weak_on: bool,
    /// Whether the active-miners count line shows (opt-in, from `?miners=1`).
    pub(crate) miners_on: bool,
    /// Whether the active-workers count line shows (opt-in, from `?workers=1`).
    pub(crate) workers_on: bool,
    /// Shares fetched for the sharechain tab: time, height, difficulty,
    /// uncle timestamps and weak count, oldest first.
    pub(crate) share_series: Vec<ShareSeriesItem>,
    /// Confirmed share at least 8,640 shares below tip to copy for a new node.
    pub(crate) share_to_copy: Option<ShareToCopy>,
}

/// The found blocks page.
pub(crate) struct BlocksView {
    pub(crate) site: Site,
    pub(crate) now: u64,
    pub(crate) blocks_found: usize,
    pub(crate) blocks: Vec<FoundBlockRow>,
    pub(crate) paging: Paging,
}

/// The shares page: one page of the whole confirmed share chain.
pub(crate) struct SharesView {
    pub(crate) site: Site,
    pub(crate) now: u64,
    pub(crate) tip_height: Option<u32>,
    /// This page of the share chain, newest first.
    pub(crate) shares: Vec<ShareRow>,
    pub(crate) paging: Paging,
}

/// The peers page: every connected peer, longest uptime first. The
/// overview's Peers panel shows at most `super::OVERVIEW_PEERS` of them;
/// this page carries the whole list the node reports.
pub(crate) struct PeersView {
    pub(crate) site: Site,
    pub(crate) peers: Vec<PeerInfoResponse>,
}

/// One found block's page.
pub(crate) struct BlockView {
    pub(crate) site: Site,
    pub(crate) now: u64,
    pub(crate) block: FoundBlockRow,
}

/// A worker of a miner on this node. `/miners` serves the same rows as JSON.
#[derive(Serialize)]
pub(crate) struct WorkerRow {
    pub(crate) name: String,
    pub(crate) active: bool,
    /// Sum of the difficulty of its accepted shares.
    pub(crate) accepted_work: u64,
    pub(crate) best_share: u64,
    pub(crate) last_share_at: u64,
    /// Its hashrate from its own accepted stratum submissions in the
    /// trailing ten minutes, in hashes per second, or `None` before its
    /// first one (rendered as a dash).
    pub(crate) hashrate: Option<f64>,
    /// Set while it goes on with an old job although the chain moved on.
    pub(crate) on_old_jobs: Option<OnOldJobs>,
}

/// A miner on this node, for the miners page. `/miners` serves the same rows
/// as JSON.
#[derive(Serialize)]
pub(crate) struct MinerRow {
    pub(crate) address: String,
    pub(crate) workers: Vec<WorkerRow>,
    pub(crate) accepted_work: u64,
    pub(crate) best_share: u64,
    pub(crate) last_share_at: u64,
    /// Its fraction of the next block's PPLNS payout, when the window could
    /// be read for it.
    pub(crate) payout_fraction: Option<f64>,
    /// Its hashrate from its accepted stratum submissions in the trailing
    /// ten minutes, in hashes per second, or `None` before its first one
    /// (rendered as a dash).
    pub(crate) hashrate: Option<f64>,
}

/// The miners page.
pub(crate) struct MinersView {
    pub(crate) site: Site,
    pub(crate) now: u64,
    pub(crate) miners: Vec<MinerRow>,
    pub(crate) paging: Paging,
}

/// Everything a miner's page shows.
pub(crate) struct MinerView {
    pub(crate) site: Site,
    pub(crate) now: u64,
    pub(crate) report: MinerResponse,
    /// The miner's hashrate from its accepted stratum submissions in the
    /// trailing ten minutes, if it has any on this node.
    pub(crate) hashrate: Option<f64>,
    /// The window `hashrate` was taken from: how many submissions it holds,
    /// over how many seconds.
    pub(crate) recent_window: Option<(usize, u64)>,
    /// Its workers, when it mines on this node.
    pub(crate) workers: Vec<WorkerRow>,
    pub(crate) paging: Paging,
}

/// Everything a share's page shows.
pub(crate) struct ShareView {
    pub(crate) site: Site,
    pub(crate) share: ShareLookupOutput,
    pub(crate) is_block: bool,
}

const UNITS: [&str; 7] = ["", "k", "M", "G", "T", "P", "E"];

/// `value` scaled to a unit prefix, three significant digits.
fn with_prefix(value: f64) -> (f64, &'static str) {
    let mut scaled = if value == 0.0 { 0.0 } else { value };
    let mut unit = 0;
    while scaled.abs() >= 1000.0 && unit + 1 < UNITS.len() {
        scaled /= 1000.0;
        unit += 1;
    }
    (scaled, UNITS[unit])
}

/// Three significant digits, never printing a negative zero.
fn three_digits(value: f64) -> String {
    let value = if value < 0.0 && value.abs() < 0.005 {
        0.0
    } else {
        value
    };
    if value.abs() >= 100.0 {
        format!("{value:.0}")
    } else if value.abs() >= 10.0 {
        format!("{value:.1}")
    } else {
        format!("{value:.2}")
    }
}

pub(crate) fn fmt_hashrate(hashes_per_second: f64) -> String {
    let (value, unit) = with_prefix(hashes_per_second);
    format!("{} {unit}H/s", three_digits(value))
}

pub(crate) fn fmt_difficulty(difficulty: f64) -> String {
    let (value, unit) = with_prefix(difficulty);
    format!("{}{unit}", three_digits(value))
        .trim_end()
        .to_string()
}

/// A share's weak ratio `R` as the dashboard spells it: `R` itself, then
/// how many times the share chain's minimum target its weak target is.
/// `R` counts minimum targets in `WEAK_RATIO_UNIT` (1024) parts, so the
/// multiple is `R / WEAK_RATIO_UNIT` with three significant digits.
pub(crate) fn fmt_weak_ratio(weak_ratio: u32) -> String {
    format!(
        "R = {weak_ratio} ({}x the minimum target)",
        three_digits(f64::from(weak_ratio) / f64::from(WEAK_RATIO_UNIT))
    )
}

/// The current block effort: the work accumulated since the last accepted
/// find as a percent of the network difficulty (whole percents, over 100%
/// meaning a block is overdue). The formula lives here, as it does in
/// Grafana. No difficulty yet is the dash, not a zero.
pub(crate) fn fmt_effort(
    work_since_last_block: Option<f64>,
    network_difficulty: Option<f64>,
) -> String {
    match (work_since_last_block, network_difficulty) {
        (Some(work), Some(difficulty)) if difficulty > 0.0 => {
            format!("{:.0}%", work / difficulty * 100.0)
        }
        _ => "—".to_string(),
    }
}

/// A found block's kept effort, as percent of the difficulty of the header
/// that claimed it. A block accepted before snapshots were kept is the
/// dash, not a zero.
pub(crate) fn fmt_block_effort(effort: Option<EffortSnapshot>) -> String {
    match effort {
        Some(snapshot) => fmt_effort(Some(snapshot.work), snapshot.network_difficulty),
        None => "—".to_string(),
    }
}

pub(crate) fn fmt_utc(unix: u64) -> String {
    i64::try_from(unix)
        .ok()
        .and_then(|seconds| OffsetDateTime::from_unix_timestamp(seconds).ok())
        .and_then(|date_time| {
            date_time
                .format(format_description!(
                    "[year]-[month]-[day] [hour]:[minute] UTC"
                ))
                .ok()
        })
        .unwrap_or_else(|| unix.to_string())
}

/// Day and time, short enough for a chart axis that spans a day.
pub(crate) fn fmt_day_time(unix: u64) -> String {
    i64::try_from(unix)
        .ok()
        .and_then(|seconds| OffsetDateTime::from_unix_timestamp(seconds).ok())
        .and_then(|date_time| {
            date_time
                .format(format_description!(
                    "[month repr:short] [day padding:none] [hour]:[minute] UTC"
                ))
                .ok()
        })
        .unwrap_or_else(|| unix.to_string())
}

/// Time only, no date: the x-axis edge labels of a range-sliced chart.
pub(crate) fn fmt_hour_edge(unix: u64) -> String {
    i64::try_from(unix)
        .ok()
        .and_then(|seconds| OffsetDateTime::from_unix_timestamp(seconds).ok())
        .and_then(|date_time| {
            date_time
                .format(format_description!("[hour]:[minute]"))
                .ok()
        })
        .unwrap_or_else(|| unix.to_string())
}

/// Intermediate x-axis labels: hour of day, with minutes when the tick step
/// is finer than an hour (the 1h view uses 10-15 min ticks).
pub(crate) fn fmt_hour_tick(unix: u64) -> String {
    fmt_hour_edge(unix)
}

pub(crate) fn fmt_ago(now: u64, then: u64) -> String {
    let seconds = now.saturating_sub(then);
    match seconds {
        0..=59 => format!("{seconds} s ago"),
        60..=3_599 => format!("{} min ago", seconds / 60),
        3_600..=86_399 => format!("{} h ago", seconds / 3_600),
        _ => format!("{} d ago", seconds / 86_400),
    }
}

/// A peer's uptime, compact: 42 s, 13 min, 4h 12m, 2d 03h.
pub(crate) fn fmt_duration(secs: u64) -> String {
    match secs {
        0..=59 => format!("{secs} s"),
        60..=3_599 => format!("{} min", secs / 60),
        3_600..=86_399 => format!("{}h {:02}m", secs / 3_600, secs % 3_600 / 60),
        _ => format!("{}d {:02}h", secs / 86_400, secs % 86_400 / 3_600),
    }
}

/// A whole number with a comma between thousands: 1,234,567.
pub(crate) fn fmt_count(count: u64) -> String {
    let digits = count.to_string();
    let mut text = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.char_indices() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            text.push(',');
        }
        text.push(digit);
    }
    text
}

/// From this many satoshis on an amount reads better in coins.
const LEAST_SHOWN_IN_COINS: u64 = 1_000_000;

/// An amount of satoshis, exact: "12,345 sats", "0.0125 BCH".
pub(crate) fn fmt_sats(sats: u64) -> String {
    match sats {
        1 => "1 sat".to_string(),
        _ if sats < LEAST_SHOWN_IN_COINS => format!("{} sats", fmt_count(sats)),
        _ => format!(
            "{} BCH",
            Amount::from_sat(sats).display_in(Denomination::Bitcoin)
        ),
    }
}

/// A ping round trip in milliseconds: sub-millisecond values keep their
/// fraction, so a loopback peer reads 0.91 ms instead of a fabricated 0.
pub(crate) fn fmt_latency(latency_ms: f64) -> String {
    if latency_ms < 1.0 {
        format!("{latency_ms:.2} ms")
    } else if latency_ms < 10.0 {
        format!("{latency_ms:.1} ms")
    } else {
        format!("{latency_ms:.0} ms")
    }
}

/// A peer's version cell: Identify's agent_version arrives as
/// "p2poolv2/<semver>", so the cell shows just the version, or the dash
/// when the peer sent none (or an empty one).
pub(crate) fn agent_version(agent: Option<&str>) -> String {
    let version = agent.map(|agent| agent.split_once('/').map_or(agent, |(_, suffix)| suffix));
    match version {
        Some(version) if !version.is_empty() => version.to_string(),
        _ => "—".to_string(),
    }
}

/// A long hash or address cut to its ends.
pub(crate) fn short(hash: &str) -> String {
    let length = hash.chars().count();
    if length <= 20 {
        return hash.to_string();
    }
    let head: String = hash.chars().take(10).collect();
    let tail: String = hash.chars().skip(length - 6).collect();
    format!("{head}…{tail}")
}

pub(crate) fn optional(value: Option<f64>, format: fn(f64) -> String) -> String {
    value.map(format).unwrap_or_else(|| "—".to_string())
}

pub(crate) fn percent(fraction: f64) -> String {
    format!("{:.2}%", fraction * 100.0)
}

/// Percent-encode anything outside the unreserved set, for a query or path
/// component. Addresses and hashes are ASCII, but the escape keeps a
/// strange value from changing the URL's structure.
pub(crate) fn url_component(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~' | b':') {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

pub(crate) fn miner_href(address: &str) -> String {
    format!("/dashboard/miner?address={}", url_component(address))
}

pub(crate) fn share_href(blockhash: &str) -> String {
    format!("/dashboard/share/{}", url_component(blockhash))
}

pub(crate) fn block_href(block_hash: &str) -> String {
    format!("/dashboard/block/{}", url_component(block_hash))
}

fn miner_link(address: &str) -> Html {
    html! { a.addr href=(miner_href(address)) title=(address) { (short(address)) } }
}

fn share_link(blockhash: &str) -> Html {
    html! { a.addr href=(share_href(blockhash)) title=(blockhash) { (short(blockhash)) } }
}

/// A share's parent, linked to its page. The genesis share has none: its
/// all-zero parent hash names no share, so it is not a link.
fn parent_link(blockhash: &str) -> Html {
    if blockhash.bytes().all(|byte| byte == b'0') {
        return html! { span { "none" } };
    }
    share_link(blockhash)
}

/// When a miner or worker last sent a share; one that has not sent any
/// yet was never seen.
fn last_seen(now: u64, then: u64) -> Html {
    if then == 0 {
        return html! { span { "never" } };
    }
    html! { span title=(fmt_utc(then)) { (fmt_ago(now, then)) } }
}

fn ago_cell(now: u64, then: u64) -> Html {
    html! { td title=(fmt_utc(then)) { (fmt_ago(now, then)) } }
}

/// A weak share's difficulty from its compact target, hex the way the
/// share lookup spells it (`0x1c0448d7`). Bits that do not parse render
/// as the dash, as a list row with no difficulty does.
pub(crate) fn weak_difficulty(bits: &str) -> String {
    let difficulty = u32::from_str_radix(bits.trim_start_matches("0x"), 16)
        .ok()
        .map(|compact| {
            Target::from_compact(CompactTarget::from_consensus(compact)).difficulty_float()
        });
    optional(difficulty, fmt_difficulty)
}

/// A KPI card: a label, a value and notes under it.
fn kpi_card(
    label: &str,
    value: String,
    value_class: &str,
    href: Option<&str>,
    notes: &[String],
) -> Html {
    let value = html! { p class=(format!("kpi-value {value_class}")) { (value) } };
    html! {
        div.kpi-card {
            p.kpi-label { (label) }
            @if let Some(href) = href { a href=(href) { (value) } } @else { (value) }
            @for note in notes { p.kpi-sub { (note) } }
        }
    }
}

/// One item of a details list.
fn stat(key: &str, value: Html) -> Html {
    html! { div.stat-item { div.k { (key) } div.v { (value) } } }
}

/// The carried and credited weak-share totals for the Uncles credited
/// tile, or nothing when both are 0 so the tile stays what `stat()`
/// emits. The carried side sums the whole report, not the paged slice.
fn weak_summary(report: &MinerResponse) -> Option<(usize, usize)> {
    let carried = report
        .shares
        .iter()
        .map(|share| usize::from(share.weak_count))
        .sum();
    let credited = report.weak_share_count;
    (carried > 0 || credited > 0).then_some((carried, credited))
}

/// A window row crediting a weak share: an uncle whose nephew is itself,
/// which is how the weak credit marks the credited row.
fn is_weak_share(share: &MinerShare) -> bool {
    share.nephew.as_deref() == Some(share.blockhash.as_str())
}

/// The hashrate chart's Hour/Day/Week/Month buttons, plain links with no
/// script. The active range carries `active-nav` and `aria-current`. When
/// auto-refresh is off the links keep `?auto=off`, and `series_arg` keeps the
/// chart series toggles.
fn range_buttons(range_key: &str, auto: Auto, series_arg: &str, chart_key: &str) -> Html {
    let auto_query = if matches!(auto, Auto::Off) {
        "&auto=off"
    } else {
        ""
    };
    let chart_query = if chart_key == "sharechain" {
        "chart=sharechain&"
    } else {
        ""
    };
    html! {
        span.range-group aria-label="Chart time range" {
            @for (key, label, _, _, _) in RANGES {
                a.outline.header-btn.active-nav[key == range_key] role="button"
                    href=(format!("/dashboard?{chart_query}range={key}{auto_query}{series_arg}"))
                    aria-current=[(key == range_key).then_some("true")] { (label) }
            }
        }
    }
}

/// The Pool/Node/Network/Blocks chart series toggles: their own row under
/// the hashrate heading, stateless links that flip `?pool=0`/`?node=0`/
/// `?network=1`/`?blocks=0` while keeping the range and auto-refresh
/// parameters. A hidden series shows `off`; the dot carries the line's
/// colour (the blocks dot wears the marker's diamond shape).
fn series_toggles(
    pool_on: bool,
    node_on: bool,
    network_on: bool,
    blocks_on: bool,
    range_key: &str,
    auto: Auto,
    chart_key: &str,
) -> Html {
    let auto_query = if matches!(auto, Auto::Off) {
        "&auto=off"
    } else {
        ""
    };
    let chart_query = chart_arg(chart_key);
    html! {
        span.series-toggles role="group" aria-label="Chart series" {
            a.legend-chip.off[!pool_on] role="button" aria-pressed=(pool_on.to_string())
                href=(format!("/dashboard?range={range_key}{auto_query}{chart_query}{}",
                    series_q(!pool_on, node_on, network_on, blocks_on, true, true, true, true, true, false, false, chart_key))) {
                span.legend-dot.pool {} "Pool"
            }
            a.legend-chip.off[!node_on] role="button" aria-pressed=(node_on.to_string())
                href=(format!("/dashboard?range={range_key}{auto_query}{chart_query}{}",
                    series_q(pool_on, !node_on, network_on, blocks_on, true, true, true, true, true, false, false, chart_key))) {
                span.legend-dot.local {} "Node"
            }
            a.legend-chip.off[!network_on] role="button" aria-pressed=(network_on.to_string())
                href=(format!("/dashboard?range={range_key}{auto_query}{chart_query}{}",
                    series_q(pool_on, node_on, !network_on, blocks_on, true, true, true, true, true, false, false, chart_key))) {
                span.legend-dot.network {} "Network"
            }
            a.legend-chip.off[!blocks_on] role="button" aria-pressed=(blocks_on.to_string())
                href=(format!("/dashboard?range={range_key}{auto_query}{chart_query}{}",
                    series_q(pool_on, node_on, network_on, !blocks_on, true, true, true, true, true, false, false, chart_key))) {
                span.legend-dot.blocks {} "Blocks"
            }
        }
    }
}

/// The Sharechain tab's chips, in the series' own order: Height,
/// Uncle, Weak, Min diff, Max diff, Miners, Workers and the found-block
/// diamonds, same stateless-link pattern as the hashrate tab's chips.
/// The height chip's dot is white, the colour of its line. Miners and
/// Workers are opt-in (like the hashrate tab's Network), so their chips
/// start off and carry their turns on.
#[allow(clippy::too_many_arguments)] // one bool per chip: each chip links its own flip
fn sharechain_toggles(
    height_on: bool,
    dmin_on: bool,
    dmax_on: bool,
    uncles_on: bool,
    weak_on: bool,
    miners_on: bool,
    workers_on: bool,
    blocks_on: bool,
    range_key: &str,
    auto: Auto,
) -> Html {
    let auto_query = if matches!(auto, Auto::Off) {
        "&auto=off"
    } else {
        ""
    };
    html! {
        span.series-toggles role="group" aria-label="Chart series" {
            a.legend-chip.off[!height_on] role="button" aria-pressed=(height_on.to_string())
                href=(format!("/dashboard?chart=sharechain&range={range_key}{auto_query}{}",
                    series_q(true, true, false, true, !height_on, dmin_on, dmax_on, uncles_on, weak_on, miners_on, workers_on, "sharechain"))) {
                span.legend-dot style="background:#ffffff;border-radius:50%" {} "Height"
            }
            a.legend-chip.off[!uncles_on] role="button" aria-pressed=(uncles_on.to_string())
                href=(format!("/dashboard?chart=sharechain&range={range_key}{auto_query}{}",
                    series_q(true, true, false, true, height_on, dmin_on, dmax_on, !uncles_on, weak_on, miners_on, workers_on, "sharechain"))) {
                span.legend-dot style="background:#facc15;border-radius:50%" {} "Uncle"
            }
            a.legend-chip.off[!weak_on] role="button" aria-pressed=(weak_on.to_string())
                href=(format!("/dashboard?chart=sharechain&range={range_key}{auto_query}{}",
                    series_q(true, true, false, true, height_on, dmin_on, dmax_on, uncles_on, !weak_on, miners_on, workers_on, "sharechain"))) {
                span.legend-dot style="background:#f59e0b;border-radius:50%" {} "Weak"
            }
            a.legend-chip.off[!dmin_on] role="button" aria-pressed=(dmin_on.to_string())
                href=(format!("/dashboard?chart=sharechain&range={range_key}{auto_query}{}",
                    series_q(true, true, false, true, height_on, !dmin_on, dmax_on, uncles_on, weak_on, miners_on, workers_on, "sharechain"))) {
                span.legend-dot style="background:#3b82f6;border-radius:50%" {} "Min diff"
            }
            a.legend-chip.off[!dmax_on] role="button" aria-pressed=(dmax_on.to_string())
                href=(format!("/dashboard?chart=sharechain&range={range_key}{auto_query}{}",
                    series_q(true, true, false, true, height_on, dmin_on, !dmax_on, uncles_on, weak_on, miners_on, workers_on, "sharechain"))) {
                span.legend-dot style="background:#67e8f9;border-radius:50%" {} "Max diff"
            }
            a.legend-chip.off[!miners_on] role="button" aria-pressed=(miners_on.to_string())
                href=(format!("/dashboard?chart=sharechain&range={range_key}{auto_query}{}",
                    series_q(true, true, false, true, height_on, dmin_on, dmax_on, uncles_on, weak_on, !miners_on, workers_on, "sharechain"))) {
                span.legend-dot style="background:#7a4f2d;border-radius:50%" {} "Miners"
            }
            a.legend-chip.off[!workers_on] role="button" aria-pressed=(workers_on.to_string())
                href=(format!("/dashboard?chart=sharechain&range={range_key}{auto_query}{}",
                    series_q(true, true, false, true, height_on, dmin_on, dmax_on, uncles_on, weak_on, miners_on, !workers_on, "sharechain"))) {
                span.legend-dot style="background:#D2A679;border-radius:50%" {} "Workers"
            }
            a.legend-chip.off[!blocks_on] role="button" aria-pressed=(blocks_on.to_string())
                href=(format!("/dashboard?chart=sharechain&range={range_key}{auto_query}{}",
                    series_q(true, true, false, !blocks_on, height_on, dmin_on, dmax_on, uncles_on, weak_on, miners_on, workers_on, "sharechain"))) {
                span.legend-dot style="background:var(--ms-green);border-radius:1px;transform:rotate(45deg)" {} "Blocks"
            }
        }
    }
}

/// The card heading: both chart names side by side -- the current chart's
/// word underlined in full colour (aria-current), the other's word plain
/// and dimmed as the switch link. Each link carries the range, auto and
/// its own chart's series flips, so hidden lines round-trip through a
/// switch. Hashrate is the default, so its URLs stay clean of a chart=
/// parameter.
#[allow(clippy::too_many_arguments)] // carries the range, auto and every series flag to both links
fn chart_switch(
    chart_key: &str,
    range_key: &str,
    auto: Auto,
    pool_on: bool,
    node_on: bool,
    network_on: bool,
    blocks_on: bool,
    height_on: bool,
    dmin_on: bool,
    dmax_on: bool,
    uncles_on: bool,
    weak_on: bool,
    miners_on: bool,
    workers_on: bool,
) -> Html {
    let auto_query = if matches!(auto, Auto::Off) {
        "&auto=off"
    } else {
        ""
    };
    html! {
        @for (key, label) in CHART_TABS {
            @let is_active = *key == *chart_key;
            @let query_prefix = if *key == *"hashrate" { "" } else { "chart=sharechain&" };
            @let series_arg = series_q(pool_on, node_on, network_on, blocks_on,
                height_on, dmin_on, dmax_on, uncles_on, weak_on, miners_on, workers_on, key);
            a.head-switch.dim[!is_active] aria-current=[is_active.then_some("true")]
                title=[(!is_active).then(|| format!("Switch to the {label} chart"))]
                href=(format!("/dashboard?{query_prefix}range={range_key}{auto_query}{series_arg}")) {
                (label)
            }
        }
    }
}

/// The Sharechain tab's series, built at the hashrate sample times.
///
/// Height: the share-chain tip at each sample time (a step line -- it only
/// rises when a share lands). Min/Max diff: the difficulty envelope of the
/// shares in the trailing hour before each sample, step-held when that
/// window holds no share. Uncle and weak shares are also trailing-hour
/// count step-lines: Uncle counts the uncle timestamps inside (t-3600, t];
/// Weak sums the parent shares' `weak_count` over the same window. Both
/// step-hold; line_chart's floor=1.0 draws their zero minutes at the floor
/// line rather than clamping them onto the difficulty band.
#[allow(clippy::type_complexity)] // five (time, value) series in the replica's order: height, dmin, dmax, uncles, weak
pub(crate) fn sharechain_series(
    shares: &[ShareSeriesItem],
    samples: &[Sample],
) -> (
    Vec<(u64, f64)>,
    Vec<(u64, f64)>,
    Vec<(u64, f64)>,
    Vec<(u64, f64)>,
    Vec<(u64, f64)>,
) {
    let times: Vec<u64> = samples.iter().map(|s| s.time).collect();
    if times.is_empty() || shares.is_empty() {
        return (vec![], vec![], vec![], vec![], vec![]);
    }
    let mut height_points = Vec::with_capacity(times.len());
    let mut diff_min = Vec::with_capacity(times.len());
    let mut diff_max = Vec::with_capacity(times.len());
    let mut uncle_points = Vec::with_capacity(times.len());
    let mut weak_points = Vec::with_capacity(times.len());
    let mut idx = 0usize;
    let mut last_height: Option<f64> = None;
    let mut last_min: Option<f64> = None;
    let mut last_max: Option<f64> = None;
    for &t in &times {
        while idx < shares.len() && u64::from(shares[idx].time) <= t {
            last_height = Some(f64::from(shares[idx].height));
            idx += 1;
        }
        if let Some(h) = last_height {
            height_points.push((t, h));
        }
        // Trailing hour: shares in (t - 3600, t].
        let lo_t = t.saturating_sub(3600);
        // Find the range of shares whose time is in (lo_t, t].
        let start_win = shares.partition_point(|s| u64::from(s.time) <= lo_t);
        let end_win = shares.partition_point(|s| u64::from(s.time) <= t);
        let window = &shares[start_win..end_win];
        let (any_difficulty, window_min, window_max) = window
            .iter()
            .map(|share| share.difficulty)
            .filter(|&difficulty| difficulty > 0.0)
            .fold(
                (false, f64::INFINITY, f64::NEG_INFINITY),
                |(_, lowest, highest), difficulty| {
                    (true, lowest.min(difficulty), highest.max(difficulty))
                },
            );
        if any_difficulty {
            last_min = Some(window_min);
            last_max = Some(window_max);
            // Uncle count and weak sum over the same trailing-hour window.
            let uncle_sum: u64 = window
                .iter()
                .flat_map(|s| &s.uncle_times)
                .filter(|&&ut| u64::from(ut) > lo_t && u64::from(ut) <= t)
                .count() as u64;
            uncle_points.push((t, uncle_sum as f64));
            let weak_sum: u64 = window.iter().map(|s| u64::from(s.weak_count)).sum();
            weak_points.push((t, weak_sum as f64));
        }
        if let Some(mn) = last_min {
            diff_min.push((t, mn));
        }
        if let Some(mx) = last_max {
            diff_max.push((t, mx));
        }
    }
    (height_points, diff_min, diff_max, uncle_points, weak_points)
}

/// Previous and next links for a long table. `base` is the page's URL
/// without its `page` parameter.
pub(crate) fn pager(base: &str, paging: Paging) -> Html {
    if paging.pages <= 1 {
        return html! {};
    }
    let separator = if base.contains('?') { '&' } else { '?' };
    let href = |page: usize| format!("{base}{separator}page={page}");
    let has_previous = paging.page > 1;
    let has_next = paging.page < paging.pages;
    html! {
        nav.more-row aria-label="Pages" {
            a.outline.more-btn role="button" href=(href(paging.page.saturating_sub(1).max(1)))
                aria-disabled=[(!has_previous).then_some("true")] rel="prev" { "Previous" }
            span.page-of { "Page " (paging.page) " of " (paging.pages) }
            a.outline.more-btn role="button" href=(href((paging.page + 1).min(paging.pages)))
                aria-disabled=[(!has_next).then_some("true")] rel="next" { "Next" }
        }
    }
}

/// The page frame: head, menu bar, search, trail and footer around `body`.
/// `series_arg` is [`series_q`] for the overview, so the auto-refresh links
/// keep the chart series toggles; empty elsewhere.
#[allow(clippy::too_many_arguments)]
pub(crate) fn layout(
    site: &Site,
    title: &str,
    tab: Tab,
    trail: &[Crumb],
    refresh: Option<u32>,
    auto: Option<Auto>,
    range_key: Option<&str>,
    series_arg: &str,
    body: Html,
) -> Html {
    let range_query = range_key.map_or(String::new(), |key| format!("&range={key}"));
    html! {
        (DOCTYPE)
        html lang="en" data-theme="dark" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                @if let Some(seconds) = refresh {
                    meta http-equiv="refresh" content=(seconds);
                }
                title { (title) " · P2Pool v2 · " (site.badge) }
                link rel="icon" type="image/svg+xml" href=(assets::href("logo-circle.svg"));
                link rel="stylesheet" href=(assets::href("pico.min.css"));
                link rel="stylesheet" href=(assets::href("dashboard.css"));
            }
            body {
                header.site-header {
                    nav {
                        ul.brand {
                            li {
                                a href="/dashboard" {
                                    img src=(assets::href("logo-horizontal-wt.svg")) alt="Bitcoin Cash";
                                }
                                span.brand-meta {
                                    a.wordmark-link href="/dashboard" {
                                        span.wordmark { "P2Pool" span.accent { "v2" } }
                                    }
                                    span.chain-badge title=(site.network) { (site.badge) }
                                }
                            }
                        }
                        ul.tabs {
                            @for (this, label, href) in TABS {
                                li {
                                    a.outline.header-btn.active-nav[this == tab] role="button" href=(href)
                                        aria-current=[(this == tab).then_some("page")] { (label) }
                                }
                            }
                        }
                        ul.header-right {
                            @match auto {
                                Some(Auto::On) => {
                                    li {
                                        a.outline.header-btn.refresh-main.auto-on role="button"
                                            href=(format!("/dashboard?auto=off{range_query}{series_arg}"))
                                            title="Turn off 30s auto-refresh" { "Auto on" }
                                    }
                                }
                                Some(Auto::Off) => {
                                    li {
                                        a.outline.header-btn.refresh-main.auto-paused role="button"
                                            href=(format!("/dashboard?auto=on{range_query}{series_arg}"))
                                            title="Turn on 30s auto-refresh" { "Auto off" }
                                    }
                                }
                                None => {
                                    li.auto-slot aria-hidden="true" {}
                                }
                            }
                            li {
                                form.header-search action="/dashboard/search" method="get" role="search" {
                                    input type="search" name="q" placeholder="Miner address or share hash"
                                        aria-label="Miner address or share hash" required;
                                    button.outline.header-btn type="submit" { "Search" }
                                }
                            }
                            @if site.auth {
                                li {
                                    a.outline.header-btn role="button" href="/signin"
                                        title="Sign in to the node's own routes" { "Admin" }
                                }
                            }
                        }
                    }
                }
                main.container {
                    @if let Some(banner) = upgrade_banner(&p2poolv2_lib::node::upgrade_watch::current()) {
                        (banner)
                    }
                    @if let Some(banner) = unknown_pool_blocks_banner(&p2poolv2_lib::node::unknown_pool_blocks::current()) {
                        (banner)
                    }
                    @if let Some(banner) = trusted_share_banner(
                        trusted_share::current_warning().as_deref(),
                        trusted_share::current_deep_split().as_ref(),
                    ) {
                        (banner)
                    }
                    @if !trail.is_empty() {
                        nav aria-label="breadcrumb" {
                            ul {
                                @for crumb in trail {
                                    li {
                                        @if let Some(href) = &crumb.href {
                                            a href=(href) { (crumb.label) }
                                        } @else {
                                            span aria-current="page" { (crumb.label) }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    (body)
                }
                footer.site-footer {
                    div.inner {
                        span { "P2Pool v2 · " (site.network) }
                        span { "Rendered by this node in Rust. No scripts, no tracking." }
                    }
                }
            }
        }
    }
}

/// The upgrade notice at the top of every page, when the pool is moving to
/// a share version this node does not implement
/// (`p2poolv2_lib::node::upgrade_watch`); `None` while there is nothing to
/// do. `available` is a quiet notice, the later stages an urgent one.
pub(crate) fn upgrade_banner(status: &UpgradeStatus) -> Option<Html> {
    let message = status.message.as_deref()?;
    let urgent = status.stage >= UpgradeStage::Expected;
    Some(html! {
        div.upgrade-banner.urgent[urgent].notice[!urgent] role=(if urgent { "alert" } else { "status" }) {
            strong { (if urgent { "Upgrade needed. " } else { "Upgrade available. " }) }
            (message)
            " "
            a href="/share_version" { "Details" }
        }
    })
}

/// The unknown pool blocks notice at the top of every page when two or more
/// pool blocks within 14 days lack a share on this node
/// (`p2poolv2_lib::node::unknown_pool_blocks`); `None` for `none` and `listed`.
pub(crate) fn unknown_pool_blocks_banner(status: &UnknownPoolBlockStatus) -> Option<Html> {
    let message = status.message.as_deref()?;
    let urgent = status.stage >= UnknownPoolBlockStage::UnseenShareChain;
    let heading = if urgent {
        "Unknown pool blocks detected. "
    } else {
        "Other pool rules detected. "
    };
    Some(html! {
        div.upgrade-banner.urgent[urgent].notice[!urgent] role=(if urgent { "alert" } else { "status" }) {
            strong { (heading) }
            (message)
            " "
            a href="/unknown_pool_blocks" { "Details" }
        }
    })
}

/// The trusted share banner at the top of every page.
///
/// A deep share-chain split (paused while behind, or refused on a running
/// node) takes precedence and renders as an urgent alert with height, work,
/// work since the split, and time of both tips. Otherwise, a stale trusted
/// share while behind renders as a quiet notice.
pub(crate) fn trusted_share_banner(
    warning: Option<&str>,
    deep_split: Option<&DeepSplitStatus>,
) -> Option<Html> {
    if let Some(split) = deep_split {
        let heading = match split.stage {
            DeepSplitStage::Stopped => "Share-chain split: mining paused. ",
            DeepSplitStage::Refused => "Deep share-chain fork refused. ",
        };
        let action = match split.stage {
            DeepSplitStage::Stopped => {
                "Mining work is paused until you set trusted_share = \"HEIGHT:HASH\" under \
                 [network] using a share from a node run by somebody you trust, then restart."
            }
            DeepSplitStage::Refused => {
                "This node kept its own chain. If you know the other branch is right, set \
                 trusted_share = \"HEIGHT:HASH\" under [network] using a share from a node run \
                 by somebody you trust, then restart."
            }
        };
        return Some(html! {
            div.upgrade-banner.urgent role="alert" {
                strong { (heading) }
                "Split at height " (fmt_count(u64::from(split.split_height))) " ("
                code { (split.split_hash) } "). "
                (action)
                @for (index, branch) in split.branches.iter().enumerate() {
                    br;
                    strong {
                        (if branch.on_this_node {
                            "This node: "
                        } else if index == 1 && split.branches[0].on_this_node {
                            "Competing branch: "
                        } else if index == 0 {
                            "Branch 1: "
                        } else {
                            "Branch 2: "
                        })
                    }
                    "height " (fmt_count(u64::from(branch.height)))
                    ", work " (branch.work)
                    " (" (branch.work_since_split) " since split), "
                    (branch.time.map(fmt_utc).unwrap_or_else(|| "unknown time".to_string()))
                    ", "
                    code { (branch.hash) }
                }
                " "
                a href="/trusted_share" { "Details" }
            }
        });
    }
    let message = warning?;
    Some(html! {
        div.upgrade-banner.notice role="status" {
            strong { "Trusted share is older than 14 days. " }
            (message)
            " "
            a href="/trusted_share" { "Details" }
        }
    })
}

fn dashboard_crumb() -> Crumb {
    Crumb::link("Dashboard", "/dashboard")
}

/// A plain form that opens a miner's page, for the miner page and errors.
fn lookup_form(value: &str) -> Html {
    html! {
        form.search-row action="/dashboard/miner" method="get" {
            div.grow {
                label for="miner-address" { "Payout or share chain address" }
                input #miner-address type="text" name="address" value=(value)
                    placeholder="bchtest:… or tp2pool:…" required;
            }
            button.btn-primary type="submit" { "Look up" }
        }
    }
}

fn series(samples: &[Sample], pick: fn(&Sample) -> Option<f64>) -> Vec<(u64, f64)> {
    samples
        .iter()
        .filter_map(|sample| pick(sample).map(|value| (sample.time, value)))
        .collect()
}

fn blocks_table(now: u64, blocks: &[FoundBlockRow]) -> Html {
    html! {
        div.table-x {
            table.table {
                thead { tr { th { "Height" } th { "Block hash" } th { "Share" } th { "Found by" } th { "Effort" } th { "Found" } } }
                tbody {
                    @for block in blocks {
                        @let block_hash = block.block_hash.to_string();
                        tr {
                            td { a href=(block_href(&block_hash)) { (block.height) } }
                            td { a.addr href=(block_href(&block_hash)) title=(block_hash) { (short(&block_hash)) } }
                            td { (share_link(&block.share_hash.to_string())) }
                            td { (miner_link(&block.payout_address)) }
                            td { (fmt_block_effort(block.effort)) }
                            (ago_cell(now, u64::from(block.time)))
                        }
                    }
                }
            }
        }
    }
}

/// A peer's address cell: its IP with the connection's port, or the full
/// multiaddr when the IP is not known (its own `/tcp/` component already
/// carries the port), or the dash when neither is there.
fn peer_address(peer: &PeerInfoResponse) -> String {
    let ip = peer.ip.as_deref().filter(|ip| !ip.is_empty());
    if let Some(ip) = ip {
        return match peer_port(&peer.address) {
            Some(port) => format!("{ip}:{port}"),
            None => ip.to_string(),
        };
    }
    if peer.address.is_empty() {
        "—".to_string()
    } else {
        peer.address.clone()
    }
}

/// The TCP port in a peer's multiaddr: the digits after `/tcp/` up to the
/// next component, or none when the address carries no transport port.
fn peer_port(address: &str) -> Option<&str> {
    let (_, tail) = address.split_once("/tcp/")?;
    let port = tail.split('/').next().unwrap_or("");
    (!port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit())).then_some(port)
}

/// The direction cell's label, as the JSON API serializes it.
fn direction_label(direction: &ConnectionDirection) -> &'static str {
    match direction {
        ConnectionDirection::Inbound => "Inbound",
        ConnectionDirection::Outbound => "Outbound",
    }
}

pub(crate) fn overview(view: &Overview) -> Html {
    let (_, _, max_samples, _, period) = *RANGES
        .iter()
        .find(|(key, ..)| *key == view.range_key)
        .unwrap_or(&RANGES[1]);
    let samples: Vec<Sample> = view
        .samples
        .iter()
        .rev()
        .take(max_samples)
        .rev()
        .copied()
        .collect();
    let mut shown = Vec::with_capacity(3);
    if view.pool_on {
        shown.push(Series {
            label: "Pool",
            class: "pool",
            points: series(&samples, |sample| sample.pool),
        });
    }
    if view.node_on {
        shown.push(Series {
            label: "This node",
            class: "local",
            // A null local sample draws as zero, the figure the KPI card
            // shows for an unknown rate, so the line never gaps on it.
            points: series(&samples, |sample| Some(sample.local.unwrap_or(0.0))),
        });
    }
    if view.network_on {
        shown.push(Series {
            label: "Network",
            class: "network",
            points: series(&samples, |sample| sample.network),
        });
    }
    // All toggles off: a note about the toggles, not the "first points"
    // note the chart shows before any sample arrives.
    let hashrate_chart = if shown.is_empty() {
        html! {
            p.empty { "All series hidden. Click a legend chip to show one." }
        }
    } else {
        // The chip's turn-off reaches the chart as an empty list: no
        // diamonds and no Block rows, as the replica does for `?blocks=0`.
        let chart_blocks: &[ChartBlock] = if view.blocks_on {
            &view.chart_blocks
        } else {
            &[]
        };
        line_chart(
            &format!("Hashrate over the last {period}"),
            &shown,
            chart_blocks,
            fmt_hashrate,
            fmt_day_time,
            fmt_hour_tick,
            fmt_hour_edge,
        )
    };
    // The sharechain tab's chart: rendering is conditional on toggles.
    // The miners/workers count lines are sampled straight off the hashrate
    // samples (same round-trip as their KPI cards), so no share read is
    // needed for them beyond the samples the page already holds.
    let sharechain_chart = if view.chart_key == "sharechain" {
        let (height_pts, dmin_pts, dmax_pts, uncle_pts, weak_pts) =
            sharechain_series(&view.share_series, &samples);
        let miners_pts = series(&samples, |sample| sample.miners.map(|count| count as f64));
        let workers_pts = series(&samples, |sample| sample.workers.map(|count| count as f64));
        let mut share_series_list = Vec::with_capacity(7);
        let any_on = view.height_on
            || view.dmin_on
            || view.dmax_on
            || view.uncles_on
            || view.weak_on
            || view.miners_on
            || view.workers_on;
        if view.height_on {
            share_series_list.push(Series {
                label: "Height",
                class: "height",
                points: height_pts,
            });
        }
        if view.dmin_on {
            share_series_list.push(Series {
                label: "Min diff",
                class: "dmin",
                points: dmin_pts,
            });
        }
        if view.dmax_on {
            share_series_list.push(Series {
                label: "Max diff",
                class: "dmax",
                points: dmax_pts,
            });
        }
        if view.uncles_on {
            share_series_list.push(Series {
                label: "Uncle (trailing hour)",
                class: "uncles",
                points: uncle_pts,
            });
        }
        if view.weak_on {
            share_series_list.push(Series {
                label: "Weak shares (trailing hour)",
                class: "weak",
                points: weak_pts,
            });
        }
        if view.miners_on {
            share_series_list.push(Series {
                label: "Active miners",
                class: "miners",
                points: miners_pts,
            });
        }
        if view.workers_on {
            share_series_list.push(Series {
                label: "Active workers",
                class: "workers",
                points: workers_pts,
            });
        }
        if !any_on {
            html! {
                p.empty { "All series hidden. Click a legend chip to show one." }
            }
        } else {
            let chart_blocks: &[ChartBlock] = if view.blocks_on {
                &view.chart_blocks
            } else {
                &[]
            };
            line_chart_with(
                &format!("Share chain height and difficulty over the last {period}"),
                &share_series_list,
                chart_blocks,
                fmt_difficulty,
                fmt_day_time,
                fmt_hour_tick,
                fmt_hour_edge,
                Some(1.0),
                &["uncles", "weak", "miners", "workers"],
                &[
                    ("height", "Height"),
                    ("dmin", "Min"),
                    ("dmax", "Max"),
                    ("uncles", "Uncle"),
                    ("weak", "Weak"),
                    ("miners", "Miners"),
                    ("workers", "Workers"),
                ],
                "tight",
            )
        }
    } else {
        html! {}
    };
    let series_arg = series_q(
        view.pool_on,
        view.node_on,
        view.network_on,
        view.blocks_on,
        view.height_on,
        view.dmin_on,
        view.dmax_on,
        view.uncles_on,
        view.weak_on,
        view.miners_on,
        view.workers_on,
        view.chart_key,
    );
    let last_block = view.blocks.first().map(|block| block.time);
    let body = html! {
        div.kpi-grid {
            (kpi_card("Pool hashrate", optional(view.pool_hashrate, fmt_hashrate), "kpi-value-green", None,
                &["Confirmed shares, last hour".to_string()]))
            (kpi_card("Node hashrate",
                view.local_hashrate.map_or_else(|| fmt_hashrate(0.0), fmt_hashrate),
                "kpi-value-local", Some("/dashboard/miners"),
                &[format!("{} miners, {} workers online", view.miners_online, view.workers_online),
                  format!("{} rejected of {} shares", view.rejected_shares_total, view.accepted_shares_total)]))
            (kpi_card("network hashrate", optional(view.network_hashrate, fmt_hashrate), "kpi-value-net", None,
                &[format!("Difficulty {}", optional(view.network_difficulty, fmt_difficulty)),
                  "Est. from diff. and block time".to_string()]))
            (kpi_card("Share chain height",
                view.tip_height.map(|height| height.to_string()).unwrap_or_else(|| "—".to_string()), "", None,
                &[format!("Min. Difficulty {}", optional(view.share_difficulty, fmt_difficulty))]))
            (kpi_card("Blocks found", view.blocks_found.to_string(), "kpi-value-green", Some("/dashboard/blocks"),
                &[last_block
                    .map(|time| format!("Last {}", fmt_ago(view.now, u64::from(time))))
                    .unwrap_or_else(|| "None yet".to_string()),
                  format!("Effort {}", fmt_effort(view.work_since_last_block, view.network_difficulty))]))
        }
        div.panel {
            h2.hashrate-head {
                (chart_switch(view.chart_key, view.range_key, view.auto,
                    view.pool_on, view.node_on, view.network_on, view.blocks_on,
                    view.height_on, view.dmin_on, view.dmax_on, view.uncles_on, view.weak_on,
                    view.miners_on, view.workers_on))
                (range_buttons(view.range_key, view.auto, &series_arg, view.chart_key))
            }
            @if view.chart_key == "hashrate" {
                (series_toggles(view.pool_on, view.node_on, view.network_on, view.blocks_on, view.range_key, view.auto, view.chart_key))
                div.chart-wrap { (hashrate_chart) }
            } @else {
                (sharechain_toggles(view.height_on, view.dmin_on, view.dmax_on, view.uncles_on, view.weak_on, view.miners_on, view.workers_on, view.blocks_on, view.range_key, view.auto))
                div.chart-wrap { (sharechain_chart) }
            }
        }
        div.panel {
            h2 { "Blocks" span.panel-note { (view.blocks_found) " in all" } }
            @if view.blocks.is_empty() {
                p.empty-state { "The pool has not found a Bitcoin Cash block yet. Keep mining." }
            } @else {
                (blocks_table(view.now, &view.blocks))
                div.panel-more { a href="/dashboard/blocks" { "All found blocks →" } }
            }
        }
        @if let Some(extra_fees) = &view.extra_fees { (out_of_band::overview_panel(extra_fees)) }
        @if let Some(share) = &view.share_to_copy {
            div.panel {
                h2 {
                    "Trusted share"
                    span.panel-note {
                        "height " (share.height) ", " (share.depth_below_tip) " shares below tip"
                    }
                }
                p {
                    "For a new node, add "
                    code { (share.config_line) }
                    " under "
                    code { "[network]" }
                    ". Take this from a node run by somebody you trust, not from the node you sync from."
                }
                div.panel-more { a href="/trusted_share" { "Trusted share JSON" } }
            }
        }
        div.panel {
            h2 {
                "Shares"
                span.panel-note {
                    "newest first, uncles under the share that includes them"
                    @if let Some(tip) = view.tip_height { " · tip " (tip) }
                }
            }
            @if view.shares.is_empty() {
                p.empty-state {
                    @if view.tip_height.is_none() { "No confirmed shares yet. Point a miner at this node's stratum port to get started." }
                    @else { "No shares on this page." }
                }
            } @else {
                div.table-wrap {
                    table.table {
                        thead { tr { th { "Height" } th { "Share hash" } th { "Type" } th { "Miner (payout)" } th { "Share owner" } th { "Time" } th { "Difficulty" } } }
                        tbody {
                            @for row in &view.shares {
                                tr.uncle-row[row.is_uncle] {
                                    td { (row.height.map(|height| height.to_string()).unwrap_or_else(|| "—".to_string())) }
                                    td { (share_link(&row.blockhash)) }
                                    td {
                                        @if row.is_uncle { "uncle" } @else { "share" }
                                        @if row.is_block { " " span.badge-block { "block" } }
                                        @if row.weak_count > 0 { " " span.badge-weak { (row.weak_count) " weak" } }
                                    }
                                    td { (miner_link(&row.payout_address)) }
                                    td { (miner_link(&row.share_address)) }
                                    (ago_cell(view.now, u64::from(row.time)))
                                    td.mono { (optional(row.difficulty, fmt_difficulty)) }
                                }
                            }
                        }
                    }
                }
                div.panel-more { a href="/dashboard/shares" { "More found shares →" } }
            }
        }
        div.panel {
            h2 {
                "Peers"
                span.panel-note {
                    @if view.peers.is_empty() { "libp2p" }
                    @else { (view.peers.len()) " connected" }
                }
            }
            @if view.peers.is_empty() {
                p.empty-state { "No p2pool peers connected right now. They appear here once the node dials or accepts a peer." }
            } @else {
                div.table-wrap {
                    table.table {
                        thead { tr { th { "Address:port" } th { "Version" } th { "Direction" } th { "Uptime" } th { "Latency" } } }
                        tbody {
                            @for peer in view.peers.iter().take(super::OVERVIEW_PEERS) {
                                tr {
                                    td.mono.peer-addr { (peer_address(peer)) }
                                    td { (agent_version(peer.version.as_deref())) }
                                    td { (direction_label(&peer.direction)) }
                                    td { (fmt_duration(peer.connected_secs)) }
                                    td.mono { (optional(peer.latency_ms, fmt_latency)) }
                                }
                            }
                        }
                    }
                }
                div.panel-more { a href="/dashboard/peers" { "All connected peers →" } }
            }
        }
    };
    layout(
        &view.site,
        "Dashboard",
        Tab::Dashboard,
        &[],
        view.auto.refresh_seconds(),
        Some(view.auto),
        Some(view.range_key),
        &series_arg,
        body,
    )
}

pub(crate) fn blocks(view: &BlocksView) -> Html {
    let body = html! {
        div.panel {
            h2 { "Blocks" span.panel-note { (view.blocks_found) " in all, newest first" } }
            @if view.blocks.is_empty() {
                p.empty-state { "The pool has not found a Bitcoin Cash block yet. Keep mining." }
            } @else {
                (blocks_table(view.now, &view.blocks))
                (pager("/dashboard/blocks", view.paging))
            }
        }
    };
    layout(
        &view.site,
        "Blocks",
        Tab::Blocks,
        &[dashboard_crumb(), Crumb::here("Blocks")],
        None,
        None,
        None,
        "",
        body,
    )
}

pub(crate) fn shares(view: &SharesView) -> Html {
    let body = html! {
        div.panel {
            h2 {
                "Shares"
                span.panel-note {
                    "newest first, uncles under the share that includes them"
                    @if let Some(tip) = view.tip_height { " · tip " (tip) }
                }
            }
            @if view.shares.is_empty() {
                p.empty-state {
                    @if view.tip_height.is_none() { "No confirmed shares yet. Point a miner at this node's stratum port to get started." }
                    @else { "No shares on this page." }
                }
            } @else {
                div.table-wrap {
                    table.table {
                        thead { tr { th { "Height" } th { "Share hash" } th { "Type" } th { "Miner (payout)" } th { "Share owner" } th { "Time" } th { "Difficulty" } } }
                        tbody {
                            @for row in &view.shares {
                                tr.uncle-row[row.is_uncle] {
                                    td { (row.height.map(|height| height.to_string()).unwrap_or_else(|| "—".to_string())) }
                                    td { (share_link(&row.blockhash)) }
                                    td {
                                        @if row.is_uncle { "uncle" } @else { "share" }
                                        @if row.is_block { " " span.badge-block { "block" } }
                                        @if row.weak_count > 0 { " " span.badge-weak { (row.weak_count) " weak" } }
                                    }
                                    td { (miner_link(&row.payout_address)) }
                                    td { (miner_link(&row.share_address)) }
                                    (ago_cell(view.now, u64::from(row.time)))
                                    td.mono { (optional(row.difficulty, fmt_difficulty)) }
                                }
                            }
                        }
                    }
                }
                (pager("/dashboard/shares", view.paging))
            }
        }
    };
    layout(
        &view.site,
        "Shares",
        Tab::None,
        &[dashboard_crumb(), Crumb::here("Shares")],
        None,
        None,
        None,
        "",
        body,
    )
}

/// The peers page: the whole connected list the overview's panel caps, in
/// the panel's own columns. The list is never long enough to page, so the
/// page renders every peer the node reports.
pub(crate) fn peers(view: &PeersView) -> Html {
    let body = html! {
        div.panel {
            h2 {
                "Peers"
                span.panel-note {
                    "longest uptime first"
                    @if view.peers.is_empty() { " · none connected" }
                    @else { " · " (view.peers.len()) " connected" }
                }
            }
            @if view.peers.is_empty() {
                p.empty-state { "No p2pool peers connected right now. They appear here once the node dials or accepts a peer." }
            } @else {
                div.table-wrap {
                    table.table {
                        thead { tr { th { "Address:port" } th { "Version" } th { "Direction" } th { "Uptime" } th { "Latency" } } }
                        tbody {
                            @for peer in &view.peers {
                                tr {
                                    td.mono.peer-addr { (peer_address(peer)) }
                                    td { (agent_version(peer.version.as_deref())) }
                                    td { (direction_label(&peer.direction)) }
                                    td { (fmt_duration(peer.connected_secs)) }
                                    td.mono { (optional(peer.latency_ms, fmt_latency)) }
                                }
                            }
                        }
                    }
                }
            }
        }
    };
    layout(
        &view.site,
        "Peers",
        Tab::None,
        &[dashboard_crumb(), Crumb::here("Peers")],
        None,
        None,
        None,
        "",
        body,
    )
}

pub(crate) fn block(view: &BlockView) -> Html {
    let block = &view.block;
    let block_hash = block.block_hash.to_string();
    let share_hash = block.share_hash.to_string();
    let body = html! {
        a.back-link href="/dashboard/blocks" { "← All found blocks" }
        div.panel {
            h2 { "Block " (block.height) span.panel-note { "found by the pool" } }
            div.stat-list {
                (stat("Height", html! { (block.height) }))
                (stat("Found", html! { (fmt_ago(view.now, u64::from(block.time))) }))
                (stat("Time", html! { (fmt_utc(u64::from(block.time))) }))
                (stat("Found by", miner_link(&block.payout_address)))
            }
        }
        div.panel {
            h2 { "Hashes" }
            div.stat-list {
                (stat("Block hash", html! { span.mono { (block_hash) } }))
                (stat("Share carrying it", html! { a.addr href=(share_href(&share_hash)) { (share_hash) } }))
            }
        }
    };
    layout(
        &view.site,
        &format!("Block {}", block.height),
        Tab::Blocks,
        &[
            dashboard_crumb(),
            Crumb::link("Blocks", "/dashboard/blocks"),
            Crumb::here(format!("Block {}", block.height)),
        ],
        None,
        None,
        None,
        "",
        body,
    )
}

/// A miner's worker rows. `hashrate` adds the worker's own stratum-session
/// figure beside State, as the miners page's table has; the miner page's
/// table has no such column.
fn worker_rows(now: u64, workers: &[WorkerRow], hashrate: bool) -> Html {
    html! {
        @for worker in workers {
            div.grid-row.worker {
                span {}
                span.mono { (worker.name) }
                span { @if worker.active { "online" } @else { "idle" } }
                @if hashrate { span { (optional(worker.hashrate, fmt_hashrate)) } }
                span { (fmt_difficulty(worker.accepted_work as f64)) }
                span {}
                span { "best " (fmt_difficulty(worker.best_share as f64)) }
                (last_seen(now, worker.last_share_at))
                span {}
            }
            @if let Some(on_old_jobs) = &worker.on_old_jobs {
                p.worker-note { (on_old_jobs_note(now, on_old_jobs)) }
            }
        }
    }
}

/// What the owner of a worker that goes on with an old job should know.
fn on_old_jobs_note(now: u64, on_old_jobs: &OnOldJobs) -> String {
    let mut note = format!(
        "Works on an old job. The chain moved on {} and it did not follow: its shares no longer count, and soon none of its work will.",
        fmt_ago(now, on_old_jobs.since)
    );
    if let Some(bytes) = on_old_jobs.coinbase_size {
        note.push_str(&format!(
            " The newest job has a coinbase of {bytes} bytes; a device that cannot read that many needs max-coinbase= in its login, which works from share version 3 on."
        ));
    }
    note
}

pub(crate) fn miners(view: &MinersView) -> Html {
    let first_rank = (view.paging.page - 1) * PAGE_SIZE;
    let body = html! {
        div.panel {
            h2 {
                "Miners"
                span.panel-note { "mining on this node; window share is across the whole pool. Open a row for its workers." }
            }
            @if view.miners.is_empty() {
                p.empty-state { "No miners have submitted shares to this node yet." }
            } @else {
                div.grid-table.miners-grid.hashrate-col {
                    div.grid-head {
                        span { "#" } span { "Payout address" } span { "Workers" } span { "Hashrate" }
                        span { "Work" } span { "Window" } span { "Best" } span { "Seen" } span {}
                    }
                    @for (index, miner) in view.miners.iter().enumerate() {
                        details {
                            summary.grid-row {
                                span { (first_rank + index + 1) }
                                a.addr href=(miner_href(&miner.address)) title=(miner.address) { (miner.address) }
                                span {
                                    (miner.workers.iter().filter(|worker| worker.active).count()) " / " (miner.workers.len())
                                    @if miner.workers.iter().any(|worker| worker.on_old_jobs.is_some()) {
                                        " " span.badge-warn { "old job" }
                                    }
                                }
                                span { (optional(miner.hashrate, fmt_hashrate)) }
                                span { (fmt_difficulty(miner.accepted_work as f64)) }
                                span { (miner.payout_fraction.map(percent).unwrap_or_else(|| "—".to_string())) }
                                span { (fmt_difficulty(miner.best_share as f64)) }
                                (last_seen(view.now, miner.last_share_at))
                                span.toggle aria-label="Workers" {}
                            }
                            div.worker-list {
                                @if miner.workers.is_empty() {
                                    p.worker-empty { "No worker-level stats for this address." }
                                } @else {
                                    (worker_rows(view.now, &miner.workers, true))
                                }
                            }
                        }
                    }
                }
                (pager("/dashboard/miners", view.paging))
            }
        }
    };
    layout(
        &view.site,
        "Miners",
        Tab::Miners,
        &[dashboard_crumb(), Crumb::here("Miners")],
        None,
        None,
        None,
        "",
        body,
    )
}

pub(crate) fn miner(view: &MinerView) -> Html {
    let report = &view.report;
    let base = miner_href(&report.address);
    let shares = view.paging.slice(&report.shares);
    let owns_shares = report.address_type == "share" && badge_network(&view.site.badge).is_some();
    let body = html! {
        div.panel { (lookup_form(&report.address)) }
        div.panel {
            h2 {
                "Miner"
                span.panel-note { (if report.address_type == "share" { "share chain address" } else { "payout address" }) }
            }
            div.stat-list {
                (stat("Address", html! { span.mono { (report.address) } }))
                (stat("Share of the next block's payout", html! { (percent(report.payout_fraction)) }))
                (stat("Shares in the window", html! {
                    (report.share_count) " of " (report.window.share_count) " (" (percent(report.share_fraction)) ")"
                }))
                @if let Some(weak) = weak_summary(report) {
                    div.stat-item {
                        div.k { "Uncles credited" }
                        div.v { (report.uncle_count) }
                        div.k { "Weak shares" }
                        small { (weak.0) " carried, " (weak.1) " credited" }
                    }
                } @else {
                    (stat("Uncles credited", html! { (report.uncle_count) }))
                }
                @if let (Some(level), Some(satoshis)) = (report.payout_level, report.payout_level_satoshis) {
                    (stat("Payout level", html! {
                        (level) " (" (satoshis) " satoshis)"
                        br; small { "smaller slices are paid by a draw" }
                    }))
                }
                @if let Some(income) = report.expected_income_a_month {
                    (stat("Expected income a month", html! {
                        (format!("{income:.0}")) " satoshis"
                        br; small { "from the pool's recent block rate" }
                    }))
                }
                @if let Some(payments) = report.expected_payments_a_month {
                    (stat("Expected payments a month", html! { (format!("{payments:.1}")) }))
                }
                @if let Some(swing) = report.monthly_swing {
                    (stat("Monthly swing", html! {
                        (percent(swing))
                        br; small { "how far a month's income typically strays from the expected" }
                    }))
                }
                (stat("Hashrate", html! {
                    (optional(view.hashrate, fmt_hashrate))
                    @if let Some((shares, seconds)) = view.recent_window {
                        br; small { "over the last " (shares) " shares, " (seconds / 60) " min" }
                    }
                }))
                (stat("Mining on", html! {
                    a href=(share_href(&report.anchor)) { "share " (report.anchor_height) }
                }))
            }
        }
        @if !view.workers.is_empty() {
            div.panel {
                h2 { "Workers" }
                div.grid-table.miners-grid {
                    div.grid-head {
                        span {} span { "Worker" } span { "State" } span { "Accepted work" }
                        span {} span { "Best share" } span { "Last seen" } span {}
                    }
                    (worker_rows(view.now, &view.workers, false))
                }
            }
        }
        div.panel {
            h2 { "Shares" span.panel-note { "newest first" } }
            @if shares.is_empty() {
                p.empty-state { "This address has no shares in the current window." }
            } @else {
                div.table-x {
                    table.table {
                        thead { tr { th { "Height" } th { "Share" } th { "Kind" } th { "Difficulty" } th { "Weight" } } }
                        tbody {
                            @for share in shares {
                                tr.uncle-row[share.nephew.is_some()] {
                                    td { (share.height) }
                                    td { (share_link(&share.blockhash)) }
                                    td {
                                        @if is_weak_share(share) { "weak" }
                                        @else if share.nephew.is_some() { "uncle" }
                                        @else { "share" }
                                        @if share.weak_count > 0 { " " span.badge-weak { (share.weak_count) " weak" } }
                                    }
                                    td.mono { (share.difficulty) }
                                    td.mono { (share.weight) }
                                }
                            }
                        }
                    }
                }
                (pager(&base, view.paging))
            }
            @if owns_shares {
                div.panel-more { a href=(give_shares::give_href(&report.address)) { (give_shares::TITLE) " →" } }
            }
        }
    };
    layout(
        &view.site,
        &format!("Miner {}", short(&report.address)),
        Tab::Miners,
        &[
            dashboard_crumb(),
            Crumb::link("Miners", "/dashboard/miners"),
            Crumb::here(short(&report.address)),
        ],
        None,
        None,
        None,
        "",
        body,
    )
}

pub(crate) fn share(view: &ShareView) -> Html {
    let share = &view.share;
    let header = &share.bitcoin_header;
    let owner = &share.miner_bitcoin_address;
    let body = html! {
        a.back-link href=(miner_href(owner)) { "← Miner " (short(owner)) }
        div.panel {
            h2 {
                "Share"
                @if view.is_block { " " span.badge-block { "found a block" } }
                @if share.weak_count > 0 { " " span.badge-weak { (share.weak_count) " weak" } }
                span.panel-note { (share.validation_status) " · " (share.chain) }
            }
            div.stat-list {
                (stat("Hash", html! { span.mono { (share.blockhash) } }))
                (stat("Height", html! { (share.height.map(|height| height.to_string()).unwrap_or_else(|| "—".to_string())) }))
                (stat("Parent", parent_link(&share.parent)))
                (stat("Payout address", miner_link(owner)))
                (stat("Share chain address", miner_link(&share.miner_address)))
                (stat("Share bits", html! { span.mono { (share.bits) } }))
                (stat("Time", html! { (share.time) }))
                @if share.weak_count > 0 {
                    (stat("Weak shares", html! { (share.weak_count) }))
                    (stat("Weak shares asking", html! { (share.weak_asking) }))
                    (stat("Weak ratio", html! { (fmt_weak_ratio(share.weak_ratio)) }))
                    (stat("Weak root", html! { span.mono { (share.weak_root) } }))
                }
            }
        }
        @if share.weak_count > 0 {
            div.panel {
                h2 { "Weak shares" span.panel-note { (share.weak_count) " carried" } }
                @if let Some(summary) = share.weak_summary.as_ref().filter(|_| share.weak_shares.is_empty()) {
                    p.empty-state { "The whole weak shares were pruned one payout depth below the tip. Their summary, which the payouts read, is kept:" }
                    div.table-x {
                        table.table {
                            thead { tr { th { "Miner" } th { "Weak shares" } th { "Level" } } }
                            tbody {
                                @for group in &summary.groups {
                                    tr {
                                        td { (miner_link(&group.miner_bitcoin_address)) }
                                        td { (group.count) }
                                        td { (group.payout_level) }
                                    }
                                }
                            }
                        }
                    }
                } @else if share.weak_shares.is_empty() {
                    p.empty-state { "The carried weak share bodies were pruned. Only the count of " (share.weak_count) " is kept." }
                } @else {
                    div.table-x {
                        table.table {
                            thead { tr { th { "PoW hash" } th { "Miner" } th { "Time" } th { "Difficulty" } } }
                            tbody {
                                @for weak in &share.weak_shares {
                                    tr {
                                        td.mono { (weak.pow_hash) }
                                        td { (miner_link(&weak.miner_bitcoin_address)) }
                                        td { (weak.time) }
                                        td.mono { (weak_difficulty(&weak.bits)) }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        div.panel {
            h2 { "Uncles" span.panel-note { (share.uncles.len()) " included" } }
            @if share.uncles.is_empty() {
                p.empty-state { "This share includes no uncles." }
            } @else {
                div.table-x {
                    table.table {
                        thead { tr { th { "Uncle" } } }
                        tbody { @for uncle in &share.uncles { tr { td { (share_link(uncle)) } } } }
                    }
                }
            }
        }
        div.panel {
            h2 { "Bitcoin Cash header" }
            div.stat-list {
                (stat("Block hash", html! { span.mono { (header.block_hash) } }))
                (stat("Previous block", html! { span.mono { (header.prev_blockhash) } }))
                (stat("Merkle root", html! { span.mono { (header.merkle_root) } }))
                (stat("Time", html! { (header.time) }))
                (stat("Bits", html! { span.mono { (header.bits) } }))
                (stat("Nonce", html! { span.mono { (header.nonce) } }))
                (stat("Version", html! { span.mono { (format!("{:#x}", header.version)) } }))
            }
        }
    };
    layout(
        &view.site,
        &format!("Share {}", short(&share.blockhash)),
        Tab::Miners,
        &[
            dashboard_crumb(),
            Crumb::link("Miners", "/dashboard/miners"),
            Crumb::link(short(owner), miner_href(owner)),
            Crumb::here(format!("Share {}", short(&share.blockhash))),
        ],
        None,
        None,
        None,
        "",
        body,
    )
}

/// The network this node's badge names, or `None` when the badge is not one
/// of the four Bitcoin Cash networks, so the help page never prints a prefix
/// or a CLI network name from the wrong network.
fn badge_network(badge: &str) -> Option<BchShareNetwork> {
    match badge {
        "mainnet" => Some(BchShareNetwork::Mainnet),
        "chipnet" => Some(BchShareNetwork::Chipnet),
        "regtest" => Some(BchShareNetwork::Regtest),
        "scalenet" => Some(BchShareNetwork::Scalenet),
        _ => None,
    }
}

/// The share address prefix `p2p=` expects on this node's network, with its
/// trailing colon, or an empty string when the badge names no known network,
/// so the page renders the bare placeholder rather than a prefix that might
/// not be this node's.
fn share_prefix(badge: &str) -> String {
    badge_network(badge).map_or_else(String::new, |network| format!("{}:", network.prefix()))
}

/// The CashAddr prefix of a payout address on this node's network, with its
/// trailing colon, or an empty string when the badge names no known network,
/// so the example renders bare rather than with a prefix from the wrong
/// network.
fn payout_prefix(badge: &str) -> String {
    badge_network(badge).map_or_else(String::new, |network| {
        format!("{}:", network.payout_prefix())
    })
}

/// The badge as the CLI's `--network` name, or the placeholder when it is
/// not one of the four Bitcoin Cash networks.
fn network_name(badge: &str) -> &str {
    badge_network(badge).map_or("<network>", |_| badge)
}

/// The form on `/dashboard/help` that makes a share address and a miner's
/// login, as it was sent.
#[derive(Default)]
pub(crate) struct ShareAddressForm {
    pub(crate) owner: String,
    pub(crate) payout: String,
    pub(crate) worker: String,
    /// Whether this node can read the addresses from a connected wallet.
    pub(crate) connects_wallets: bool,
    /// The answer, or what to change. `None` while no owner is given.
    pub(crate) answer: Option<Result<ShareAddressResponse, String>>,
}

/// `form` with its answer below it. `payout_example` is the CashAddr prefix
/// of this node's network.
fn share_address_form(form: &ShareAddressForm, payout_example: &str) -> Html {
    html! {
        p {
            "Or let this node make it, with the settings for your miner. The form sends the "
            "addresses to this node."
        }
        form.transaction-form method="get" action="/dashboard/help" {
            label for="help-owner" { "Address that will own your shares" }
            input #help-owner type="text" name="owner" required autocomplete="off"
                autocapitalize="off" spellcheck="false"
                placeholder={ (payout_example) "qq..." } value=(form.owner);
            label for="help-payout" { "Payout address (optional)" }
            input #help-payout type="text" name="payout" autocomplete="off"
                autocapitalize="off" spellcheck="false"
                placeholder={ (payout_example) "qz..." } value=(form.payout);
            label for="help-worker" { "Worker name (optional)" }
            input #help-worker type="text" name="worker" autocomplete="off"
                autocapitalize="off" spellcheck="false"
                placeholder="bitaxe" value=(form.worker);
            button.btn-primary type="submit" { "Show share chain address" }
        }
        @match &form.answer {
            Some(Ok(answer)) => {
                ul {
                    li { "Share chain address: " code { (answer.share_address) } }
                    li { "The same key in your wallet: " code { (answer.wallet_address) } }
                    @if let Some(login) = &answer.login {
                        li { "User: " code { (login.user) } }
                        li {
                            "Password: " code { (login.password) }
                            @if let Some(short_password) = login.short_password {
                                br;
                                "Short form, for firmware that cuts a password: "
                                code { (short_password) }
                            }
                        }
                        li {
                            "If miner config has no password field: "
                            code { (login.user_identity) }
                        }
                    }
                }
                @for note in &answer.notes {
                    p.form-note { (note) }
                }
            }
            Some(Err(reason)) => {
                div.banner-warn role="alert" { (reason) }
            }
            None => {}
        }
        @if form.connects_wallets {
            (connect_wallet_form())
        }
    }
}

/// The buttons that fill [`share_address_form`] in from a wallet
/// ([`super::out_of_band::login`]).
fn connect_wallet_form() -> Html {
    html! {
        p {
            "Or fill it in from your wallet. This node reads the wallet's addresses once, picks "
            "one to own the shares and one for the payouts, and ends the connection. If it finds "
            "shares of yours in the pool, the address that has them stays the owner. Check in "
            "your wallet that both addresses are yours."
        }
        form.transaction-form method="post" {
            p.form-note {
                "With WizardConnect this node learns every address of the wallet, later ones too. "
                "With WalletConnect it learns the ones the wallet names. If it should know only "
                "two, type them in."
            }
            button.outline type="submit" formaction="/dashboard/help/connect/wizard" {
                "Fill in with WizardConnect"
            }
            button.outline type="submit" formaction="/dashboard/help/connect/walletconnect" {
                "Fill in with WalletConnect"
            }
        }
    }
}

/// The help page. `share_address` is the form that makes a share address,
/// which only a Bitcoin Cash node has.
pub(crate) fn help(
    site: &Site,
    host: &str,
    share_to_copy: Option<&ShareToCopy>,
    share_address: Option<&ShareAddressForm>,
) -> Html {
    // The host the operator browsed the dashboard with: a miner on the
    // same network reaches this node at it. Absent (HTTP/1.0, or a client
    // that sent no Host header) falls back to the placeholder.
    let stratum_host = if host.is_empty() { "<this node>" } else { host };
    // Stratum V2 leads inside the section: the same discovered host on
    // the SV2 port, the identity packed into SV2's user_identity field,
    // and the authority public key pinned for the Noise handshake (SV2 has
    // no password itself: p2p= and the options ride after a comma in the
    // identity, and the page labels them Password: and Options: as a
    // miner's settings screen does; the pin matters only when the
    // node runs Noise keys, whose handshake encrypts every frame).
    let sv2_port = site
        .sv2_port
        .map_or_else(|| "<sv2 port>".to_string(), |port| port.to_string());
    let sv2_host = format!("{stratum_host}:{sv2_port}");
    let sv2_pubkey = site.sv2_pubkey.as_deref().unwrap_or("Not configured");
    // The Pickaxe example must stay runnable-looking: with no key on the
    // node it carries a placeholder, never the bullet's "Not configured"
    // status word.
    let upstream_key = site
        .sv2_pubkey
        .as_deref()
        .unwrap_or("<SV2 authority pubkey>");
    let p2p_prefix = share_prefix(&site.badge);
    let payout_example = payout_prefix(&site.badge);
    let network = network_name(&site.badge);
    let body = html! {
        div.panel {
            div.banner-warn role="status" {
                "P2Poolv2 is alpha software, mine at your own risk!"
            }
            div.help-section {
                h3 { "Derive your share chain address" }
                p {
                    "A share chain address owns the shares your miner produces on this pool."
                    br;
                    "It is a separate address from your payout address: a found block pays "
                    "the payout address, while the shares the address owns can be sold."
                }
                p {
                    "Make it from a fresh P2PKH receiving address of a wallet you control, on "
                    "this node's network, not from your payout address. The command takes an "
                    "address, never a private key."
                }
                ul {
                    li {
                        "Command: "
                        code { "p2poolv2_cli bch-share-address --network <network> <P2PKH address>" }
                        br;
                        // The receiving address carries the CashAddr prefix of
                        // the network, as a payout address does; its `qq...`
                        // stem is the one the share address keeps.
                        "Example: "
                        code { "p2poolv2_cli bch-share-address --network " (network) " " (payout_example) "qq..." }
                    }
                }
                p {
                    "p2poolv2_cli available at "
                    a href="https://github.com/CyberAshven/BitcoinCash-p2poolv2" {
                        "https://github.com/CyberAshven/BitcoinCash-p2poolv2"
                    }
                }
                @if let Some(form) = share_address {
                    (share_address_form(form, &payout_example))
                }
            }
            div.help-section {
                h3 { "Connect a miner" }
                p { "Stratum V2: point the miner at this node's SV2 port and pin its authority key." }
                ul {
                    li { "Host: " code { (sv2_host) } }
                    li {
                        "User: " code { "<payout address>.<worker>" }
                        ", e.g. " code { (payout_example) "qz....bitaxe" }
                    }
                    li {
                        "Password: " code { "p2p=<share chain address>" }
                        ", e.g. " code { "p2p=" (p2p_prefix) "qq..." }
                        br;
                        "Options: " code { "min-payout=<sats>" }
                        " and " code { "fee-tolerance=<%>" } " after a comma in the password."
                        br;
                        "Example: " code { "p2p=" (p2p_prefix) "qq...,min-payout=10000" }
                    }
                    li {
                        "If miner config has no password field: "
                        code { "<payout address>.<worker>,p2p=<share chain address>" }
                        br;
                        "Example: "
                        code { (payout_example) "qz....bitaxe,p2p=" (p2p_prefix) "qq..." }
                    }
                    li { "SV2 Authority Pubkey: " code { (sv2_pubkey) } }
                }
                p {
                    "Stratum V1: SV1 devices can mine through an SV2 translator such as "
                    a href="https://github.com/CyberAshven/pickaxe-miner" { "Pickaxe" } "."
                }
                p { "Launch Pickaxe:" }
                code {
                    "pickaxe stratum-v2 serve \\"
                    br;
                    "--sv1-listen <your IP>:<port> \\"
                    br;
                    "--upstream " (sv2_host) " \\"
                    br;
                    "--upstream-key " (upstream_key) " \\"
                    br;
                    "--upstream-user <payout address>.<worker>,p2p=<share chain address>"
                }
                p {
                    "A source build is the same command with "
                    code { "pickaxe_miner" }
                    " in place of "
                    code { "pickaxe" }
                    "."
                }
                p { "Point your SV1 miner at " code { "sv1-listen IP:port" } }
            }
            div.help-section {
                h3 { "Pages" }
                ul {
                    li { a href="/dashboard" { "Dashboard" } ": hashrate, found blocks and the newest shares." }
                    li { a href="/dashboard/shares" { "Shares" } ": the confirmed share chain, newest first." }
                    li { a href="/dashboard/blocks" { "Blocks" } ": every block the pool found." }
                    li { a href="/dashboard/miners" { "Miners" } ": the miners on this node and their workers." }
                    li { a href="/dashboard/peers" { "Peers" } ": the peers connected to this node, longest uptime first." }
                    li { a href=(super::out_of_band::PAGE) { (out_of_band::TITLE) } ": send a transaction that nodes do not pass on to the miners of the pool." }
                    @if share_address.is_some() {
                        li { a href=(super::give_shares::PAGE) { (give_shares::TITLE) } ": move shares to another address with a signature from your wallet." }
                    }
                    li { "Search: a payout or share chain address opens the miner, a share hash opens the share." }
                }
            }
            div.help-section {
                h3 { "Trusted share for a new node" }
                @if let Some(share) = share_to_copy {
                    p {
                        "Copy this confirmed share ("
                        (share.depth_below_tip)
                        " shares below this node's tip) into "
                        code { "[network]" }
                        " before syncing a new node:"
                    }
                    p { code { (share.config_line) } }
                } @else {
                    p {
                        "This node shows a confirmed share to copy once its confirmed chain has \
                         at least 8,641 shares (one share with 8,640 confirmed shares on top of it)."
                    }
                }
                p {
                    "Take this from a node run by somebody you trust, not from the node you sync from. "
                    a href="/trusted_share" { "JSON endpoint" }
                }
            }
            div.help-section {
                h3 { "API endpoints" }
                p { "The same data as JSON, for explorers and your own frontend:" }
                ul {
                    li { code { "/chain_info" } ", " code { "/shares" } ", " code { "/share?hash=" } ", " code { "/share_headers" } }
                    li { code { "/miner?address=" } ": a miner's shares and its part of the next payout" }
                    li { code { "/share_utxos?address=" } ": the share outputs that carry an address's payout rights" }
                    li { code { "/share_address?owner=" } ": the share chain address of a wallet's address" }
                    li { code { "/pplns_shares" } ", " code { "/candidates" } ", " code { "/dag" } ", " code { "/transaction" } }
                    li { code { "/hashrate" } ", " code { "/found_blocks" } ", " code { "/miners" } ", " code { "/network" }
                        ", " code { "/peers" } }
                    li { code { "/metrics" } " (Prometheus), " code { "/blocked_ips" }
                        ", " code { "/jd_prepare" } ", " code { "/share_transaction" }
                        " and " code { "/out_of_band" } ": always behind the API login" }
                }
            }
            div.help-section {
                h3 { "About this dashboard" }
                p {
                    "This node renders these pages in Rust, from the same store and PPLNS window the API reads. "
                    "They load no scripts."
                }
            }
            div.help-section {
                h3 { "Admin sign in and out" }
                p {
                    "The Admin button in the header opens " code { "/signin" }
                    ". Your browser asks for the API login; the page then lists what that login unlocks."
                }
                p {
                    "To sign out, submit any wrong password once at that prompt: the browser replaces the "
                    "saved login, and the dashboard keeps serving the public pages."
                }
            }
        }
    };
    layout(
        site,
        "Help",
        Tab::Help,
        &[dashboard_crumb(), Crumb::here("Help")],
        None,
        None,
        None,
        "",
        body,
    )
}

/// The landing page behind the API login: what the Admin button opens.
pub(crate) fn signin(site: &Site) -> Html {
    let body = html! {
        div.panel {
            div.help-section {
                h3 { "Signed in" }
                p {
                    "Your browser holds the node's API login, so the operator routes below answer "
                    "without another prompt."
                }
                ul {
                    li { code { "/metrics" } ": the Prometheus exposition." }
                    li { code { "/blocked_ips" } ": read, block and unblock peer IPs." }
                    li { code { "/jd_prepare" } " and " code { "/share_transaction" }
                        ": the node's own controls, by POST." }
                    li { a href=(super::out_of_band::FORM) { (out_of_band::TITLE) }
                        ": send a transaction that nodes do not pass on." }
                }
                p {
                    "With the login, the " a href="/dashboard/peers" { "Peers" } " page also shows "
                    "each peer's IP address and port, which visitors without it do not see."
                }
            }
            div.help-section {
                h3 { "Sign out" }
                p {
                    "Submit any wrong password at the next prompt: the browser replaces the saved "
                    "login, and every visitor is back to the public pages only."
                }
            }
            p { a class="back-link" href="/dashboard" { "Back to the dashboard" } }
        }
    };
    layout(
        site,
        "Admin",
        Tab::None,
        &[dashboard_crumb(), Crumb::here("Admin")],
        None,
        None,
        None,
        "",
        body,
    )
}

/// A page for a request the dashboard could not answer, which reloads
/// itself after `refresh` seconds if it stands in for a page that does.
pub(crate) fn error(site: &Site, message: &str, refresh: Option<u32>) -> Html {
    let body = html! {
        div.toast role="alert" { (message) }
        div.panel {
            h2 { "Find a miner" }
            (lookup_form(""))
        }
        p { a href="/dashboard" { "← Back to the dashboard" } }
    };
    layout(
        site,
        "Not available",
        Tab::None,
        &[dashboard_crumb(), Crumb::here("Not available")],
        refresh,
        None,
        None,
        "",
        body,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::endpoints::miner::WindowSummary;
    use crate::api::endpoints::share::{
        BitcoinHeaderOutput, WeakCreditGroupOutput, WeakShareOutput, WeakSummaryOutput,
    };

    pub(super) fn site() -> Site {
        Site {
            network: "Bitcoin Cash chipnet".to_string(),
            badge: "chipnet".to_string(),
            auth: true,
            sv2_port: Some(3336),
            sv2_pubkey: Some("9aw8BnEG8fTJXoBuDtEyV5wBjNGk3Ta95BFa2DJtCn9SYya6XD8".to_string()),
        }
    }

    /// A share's page with the weak-share fields as the lookup reports
    /// them: `weak_count` carried, of which as many as carried ask,
    /// `weak_ratio` over the minimum in `WEAK_RATIO_UNIT` parts, and
    /// `weak_shares` the bodies still held.
    fn share_view(
        weak_count: u16,
        weak_ratio: u32,
        weak_shares: Vec<WeakShareOutput>,
    ) -> ShareView {
        ShareView {
            site: site(),
            share: ShareLookupOutput {
                blockhash: "ab".repeat(32),
                height: Some(1),
                validation_status: "valid".to_string(),
                chain: "confirmed".to_string(),
                parent: "00".repeat(32),
                uncles: Vec::new(),
                miner_bitcoin_address: "bchtest:qpayout".to_string(),
                miner_address: "tp2pool:qowner".to_string(),
                share_witness_root: "00".repeat(32),
                bits: "1d00ffff".to_string(),
                time: "2026-10-22 00:00:00 UTC".to_string(),
                bitcoin_header: BitcoinHeaderOutput {
                    block_hash: "00".repeat(32),
                    version: 0x2000_0000,
                    prev_blockhash: "00".repeat(32),
                    merkle_root: "00".repeat(32),
                    time: "2026-10-22 00:00:00 UTC".to_string(),
                    bits: "1d00ffff".to_string(),
                    nonce: 7,
                },
                template_merkle_branches_count: 0,
                transactions: None,
                coinbase_tag: None,
                pruned: false,
                weak_count,
                weak_asking: weak_count,
                weak_ratio,
                weak_root: "f61d3df0eef9c5d70dbc861965b0905d037e774e6a43ea3f4a8518fa41913343"
                    .to_string(),
                weak_shares,
                weak_summary: None,
            },
            is_block: false,
        }
    }

    /// A connected peer row, as the panel and the peers page list them:
    /// inbound, a version, a latency, longest uptime first.
    fn connected_peer(peer_id: &str, ip: &str) -> PeerInfoResponse {
        PeerInfoResponse {
            peer_id: peer_id.to_string(),
            ip: Some(ip.to_string()),
            address: format!("/ip4/{ip}/tcp/6884"),
            direction: ConnectionDirection::Inbound,
            connected_secs: 1_337,
            version: Some("p2poolv2/0.0.1-alpha".to_string()),
            latency_ms: Some(0.914),
        }
    }

    fn empty_overview() -> Overview {
        Overview {
            site: site(),
            now: 1_000,
            extra_fees: None,
            tip_height: None,
            pool_hashrate: None,
            local_hashrate: None,
            network_hashrate: None,
            network_difficulty: None,
            share_difficulty: None,
            work_since_last_block: None,
            miners_online: 0,
            workers_online: 0,
            accepted_shares_total: 0,
            rejected_shares_total: 0,
            samples: Vec::new(),
            blocks_found: 0,
            blocks: Vec::new(),
            shares: Vec::new(),
            peers: Vec::new(),
            auto: Auto::On,
            range_key: normalize_range(None),
            pool_on: true,
            node_on: true,
            network_on: false,
            blocks_on: true,
            chart_blocks: Vec::new(),
            chart_key: "hashrate",
            height_on: true,
            dmin_on: true,
            dmax_on: true,
            uncles_on: true,
            weak_on: true,
            miners_on: false,
            workers_on: false,
            share_series: Vec::new(),
            share_to_copy: None,
        }
    }

    #[test]
    fn hashrates_use_unit_prefixes() {
        assert_eq!(fmt_hashrate(0.0), "0.00 H/s");
        assert_eq!(fmt_hashrate(2_400_000_000_000.0), "2.40 TH/s");
        assert_eq!(fmt_hashrate(38_790_000_000_000.0), "38.8 TH/s");
        assert_eq!(fmt_hashrate(665_000.0), "665 kH/s");
    }

    #[test]
    fn auto_defaults_to_on_without_a_query_parameter() {
        assert_eq!(Auto::from_query(None), Auto::On);
        assert_eq!(Auto::from_query(Some("on")), Auto::On);
        assert_eq!(Auto::from_query(Some("off")), Auto::Off);
        assert_eq!(Auto::from_query(Some("bogus")), Auto::On);
    }

    #[test]
    fn hashrates_print_negative_zero_as_zero() {
        assert_eq!(fmt_hashrate(-0.0), "0.00 H/s");
        assert_eq!(fmt_hashrate(-0.001), "0.00 H/s");
    }

    #[test]
    fn difficulties_use_unit_prefixes() {
        assert_eq!(fmt_difficulty(665_151.95), "665k");
        assert_eq!(fmt_difficulty(4.5), "4.50");
    }

    #[test]
    fn difficulties_print_negative_zero_as_zero() {
        assert_eq!(fmt_difficulty(-0.0), "0.00");
        assert_eq!(fmt_difficulty(-0.001), "0.00");
    }

    #[test]
    fn ranges_normalize_to_their_table_or_the_default() {
        assert_eq!(normalize_range(None), "24h");
        assert_eq!(normalize_range(Some("1h")), "1h");
        assert_eq!(normalize_range(Some("bogus")), "24h");
    }

    #[test]
    fn the_range_buttons_mark_the_active_range_without_script() {
        let markup = range_buttons("1h", Auto::On, "", "hashrate").into_string();
        assert!(markup.contains("aria-label=\"Chart time range\""));
        assert!(markup.contains(
            "class=\"outline header-btn active-nav\" role=\"button\" href=\"/dashboard?range=1h\" aria-current=\"true\">Hour</a>"
        ));
        assert!(markup.contains("href=\"/dashboard?range=24h\">Day</a>"));
        assert!(!markup.contains("auto="));
        let paused = range_buttons("24h", Auto::Off, "", "hashrate").into_string();
        assert!(paused.contains("href=\"/dashboard?range=1h&amp;auto=off\""));
        let toggled = range_buttons("24h", Auto::On, "&pool=0", "hashrate").into_string();
        assert!(toggled.contains("href=\"/dashboard?range=1h&amp;pool=0\""));
    }

    #[test]
    fn a_series_is_off_only_when_its_parameter_says_so() {
        assert!(series_on(None));
        assert!(series_on(Some("1")));
        assert!(series_on(Some("bogus")));
        assert!(!series_on(Some("0")));
    }

    #[test]
    fn the_network_series_shows_only_when_its_parameter_asks_for_it() {
        assert!(!network_on(None));
        assert!(!network_on(Some("0")));
        assert!(!network_on(Some("bogus")));
        assert!(network_on(Some("1")));
    }

    #[test]
    fn the_series_query_lists_only_the_hidden_series() {
        assert_eq!(
            series_q(
                true, true, false, true, true, true, true, true, true, false, false, "hashrate"
            ),
            ""
        );
        assert_eq!(
            series_q(
                false, true, false, true, true, true, true, true, true, false, false, "hashrate"
            ),
            "&pool=0"
        );
        assert_eq!(
            series_q(
                true, false, false, true, true, true, true, true, true, false, false, "hashrate"
            ),
            "&node=0"
        );
        assert_eq!(
            series_q(
                false, false, false, true, true, true, true, true, true, false, false, "hashrate"
            ),
            "&pool=0&node=0"
        );
    }

    #[test]
    fn the_series_query_carries_the_network_turn_on() {
        assert_eq!(
            series_q(
                true, true, true, true, true, true, true, true, true, false, false, "hashrate"
            ),
            "&network=1"
        );
        assert_eq!(
            series_q(
                false, false, true, true, true, true, true, true, true, false, false, "hashrate"
            ),
            "&pool=0&node=0&network=1"
        );
    }

    #[test]
    fn the_series_query_carries_the_miners_and_workers_turn_on() {
        assert_eq!(
            series_q(
                true,
                true,
                false,
                true,
                true,
                true,
                true,
                true,
                true,
                true,
                false,
                "sharechain"
            ),
            "&miners=1"
        );
        assert_eq!(
            series_q(
                true,
                true,
                false,
                true,
                true,
                true,
                true,
                true,
                true,
                false,
                true,
                "sharechain"
            ),
            "&workers=1"
        );
        assert_eq!(
            series_q(
                true,
                true,
                false,
                true,
                true,
                true,
                true,
                true,
                true,
                true,
                true,
                "sharechain"
            ),
            "&miners=1&workers=1"
        );
    }

    #[test]
    fn the_series_query_stays_clean_of_miners_and_workers_on_hashrate() {
        assert_eq!(
            series_q(
                true, true, false, true, true, true, true, true, true, true, true, "hashrate"
            ),
            ""
        );
    }

    #[test]
    fn the_series_toggles_link_both_states_without_script() {
        let both_on =
            series_toggles(true, true, false, true, "24h", Auto::On, "hashrate").into_string();
        assert!(both_on.contains("aria-label=\"Chart series\""));
        assert!(both_on.contains("class=\"legend-chip\" role=\"button\" aria-pressed=\"true\""));
        assert!(both_on.contains("span class=\"legend-dot pool\""));
        assert!(both_on.contains("span class=\"legend-dot local\""));
        assert!(both_on.contains("/dashboard?range=24h&amp;pool=0"));
        assert!(both_on.contains("/dashboard?range=24h&amp;node=0"));
        // Each chip flips only its own series, keeping the other's state.
        let pool_hidden =
            series_toggles(false, true, false, true, "1h", Auto::Off, "hashrate").into_string();
        assert!(
            pool_hidden
                .contains("class=\"legend-chip off\" role=\"button\" aria-pressed=\"false\"")
        );
        assert!(pool_hidden.contains("/dashboard?range=1h&amp;auto=off\""));
        assert!(pool_hidden.contains("/dashboard?range=1h&amp;auto=off&amp;pool=0&amp;node=0"));
        assert!(!pool_hidden.contains("pool=0\""));
        let both_hidden =
            series_toggles(false, false, false, true, "24h", Auto::On, "hashrate").into_string();
        assert!(both_hidden.contains("legend-chip off"));
        assert!(both_hidden.contains("aria-pressed=\"false\""));
    }

    #[test]
    fn the_network_toggle_links_both_states_without_script() {
        let hidden =
            series_toggles(true, true, false, true, "24h", Auto::On, "hashrate").into_string();
        assert!(hidden.contains("span class=\"legend-dot network\""));
        assert!(
            hidden.contains("aria-pressed=\"false\" href=\"/dashboard?range=24h&amp;network=1\"")
        );
        // Shown: the network chip drops its own turn-on, while the other
        // chips keep it so the flip does not lose it.
        let shown =
            series_toggles(true, true, true, true, "24h", Auto::On, "hashrate").into_string();
        assert!(shown.contains("span class=\"legend-dot network\""));
        assert!(shown.contains("aria-pressed=\"true\" href=\"/dashboard?range=24h\""));
        assert!(shown.contains("href=\"/dashboard?range=24h&amp;pool=0&amp;network=1\""));
    }

    #[test]
    fn the_series_query_carries_the_blocks_turn_off() {
        assert_eq!(
            series_q(
                true, true, false, false, true, true, true, true, true, false, false, "hashrate"
            ),
            "&blocks=0"
        );
        assert_eq!(
            series_q(
                false, true, false, false, true, true, true, true, true, false, false, "hashrate"
            ),
            "&pool=0&blocks=0"
        );
    }

    #[test]
    fn the_blocks_toggle_links_both_states_without_script() {
        let shown =
            series_toggles(true, true, false, true, "24h", Auto::On, "hashrate").into_string();
        assert!(shown.contains("span class=\"legend-dot blocks\""));
        assert!(shown.contains(">Blocks</a>"));
        // Shown: the chip links its own turn-off, keeping the other series
        // as they are.
        assert!(shown.contains("aria-pressed=\"true\" href=\"/dashboard?range=24h&amp;blocks=0\""));
        // Hidden: the chip links back to the clean URL and marks itself off.
        let hidden =
            series_toggles(true, true, false, false, "24h", Auto::On, "hashrate").into_string();
        assert!(hidden.contains("class=\"legend-chip off\""));
        assert!(hidden.contains("aria-pressed=\"false\" href=\"/dashboard?range=24h\""));
    }

    #[test]
    fn range_windows_match_the_range_buttons() {
        assert_eq!(range_window_secs("1h"), 3600);
        assert_eq!(range_window_secs("24h"), 86400);
        assert_eq!(range_window_secs("1w"), 604800);
        assert_eq!(range_window_secs("1m"), 2592000);
        // An unknown range falls back with the normalized key itself, so
        // the window always matches the chart the page draws.
        assert_eq!(range_window_secs(DEFAULT_RANGE), 86400);
    }

    #[test]
    fn chart_times_carry_the_day() {
        assert_eq!(fmt_day_time(1_792_000_000), "Oct 14 17:46 UTC");
        // A day below ten is not padded.
        assert_eq!(fmt_day_time(1_699_142_400), "Nov 5 00:00 UTC");
        assert_eq!(fmt_utc(1_700_000_000), "2023-11-14 22:13 UTC");
        assert_eq!(fmt_hour_edge(1_700_000_000), "22:13");
        // Past the year 9999 the number itself is shown.
        assert_eq!(fmt_utc(u64::MAX), u64::MAX.to_string());
    }

    #[test]
    fn ages_pick_a_readable_unit() {
        assert_eq!(fmt_ago(100, 58), "42 s ago");
        assert_eq!(fmt_ago(1_000, 100), "15 min ago");
        assert_eq!(fmt_ago(20_000, 0), "5 h ago");
        assert_eq!(fmt_ago(200_000, 0), "2 d ago");
        assert_eq!(fmt_ago(0, 100), "0 s ago");
    }

    #[test]
    fn counts_have_a_comma_between_thousands() {
        assert_eq!(fmt_count(0), "0");
        assert_eq!(fmt_count(999), "999");
        assert_eq!(fmt_count(1_000), "1,000");
        assert_eq!(fmt_count(1_234_567), "1,234,567");
    }

    #[test]
    fn amounts_are_exact_in_sats_and_from_a_million_on_in_coins() {
        assert_eq!(fmt_sats(0), "0 sats");
        assert_eq!(fmt_sats(1), "1 sat");
        assert_eq!(fmt_sats(999_999), "999,999 sats");
        assert_eq!(fmt_sats(1_000_000), "0.01 BCH");
        assert_eq!(fmt_sats(1_000_001), "0.01000001 BCH");
    }

    #[test]
    fn long_hashes_are_shortened() {
        assert_eq!(short("abc"), "abc");
        let hash = "00000000000cb752459c2b08e1955e5f33252b0207b1c7b5b2f069d5254b9025";
        assert_eq!(short(hash), "0000000000…4b9025");
        // Cut on characters, never inside one.
        assert_eq!(
            short(&"é".repeat(30)),
            format!("{}…{}", "é".repeat(10), "é".repeat(6))
        );
    }

    #[test]
    fn a_worker_without_shares_was_never_seen() {
        assert_eq!(last_seen(1_000, 0).into_string(), "<span>never</span>");
        assert!(last_seen(1_000, 940).into_string().contains("1 min ago"));
    }

    #[test]
    fn url_components_escape_structure() {
        assert_eq!(url_component("bchtest:qr3rryn6"), "bchtest:qr3rryn6");
        assert_eq!(url_component("a&b=c d"), "a%26b%3Dc%20d");
    }

    #[test]
    fn paging_clamps_and_slices() {
        let rows: Vec<usize> = (0..60).collect();
        let first = Paging::of(None, rows.len());
        assert_eq!(first, Paging { page: 1, pages: 3 });
        assert_eq!(first.slice(&rows), &rows[..25]);
        let last = Paging::of(Some(9), rows.len());
        assert_eq!(last, Paging { page: 3, pages: 3 });
        assert_eq!(last.slice(&rows), &rows[50..]);
        assert_eq!(Paging::of(Some(0), 0), Paging { page: 1, pages: 1 });
    }

    #[test]
    fn the_pager_links_neighbouring_pages() {
        let markup =
            pager("/dashboard/miner?address=x", Paging { page: 2, pages: 3 }).into_string();
        assert!(markup.contains("/dashboard/miner?address=x&amp;page=1"));
        assert!(markup.contains("/dashboard/miner?address=x&amp;page=3"));
        assert!(markup.contains("Page 2 of 3"));
        assert!(
            pager("/dashboard", Paging { page: 1, pages: 1 })
                .into_string()
                .is_empty()
        );
        let first = pager("/dashboard", Paging { page: 1, pages: 2 }).into_string();
        assert!(first.contains("aria-disabled=\"true\" rel=\"prev\""));
    }

    #[test]
    fn a_worker_on_an_old_job_is_told_the_size_of_the_coinbase() {
        let note = on_old_jobs_note(
            900,
            &OnOldJobs {
                since: 600,
                coinbase_size: Some(6_255),
            },
        );
        assert!(note.contains("moved on 5 min ago"));
        assert!(note.contains("6255 bytes"));
        assert!(note.contains("max-coinbase="));
    }

    #[test]
    fn a_worker_that_is_not_shown_the_coinbase_is_told_nothing_of_it() {
        let note = on_old_jobs_note(
            900,
            &OnOldJobs {
                since: 600,
                coinbase_size: None,
            },
        );
        assert!(note.contains("moved on 5 min ago"));
        assert!(!note.contains("coinbase"));
    }

    #[test]
    fn the_layout_marks_the_tab_and_the_trail_without_script() {
        let page = layout(
            &site(),
            "<b>x</b>",
            Tab::Blocks,
            &[dashboard_crumb(), Crumb::here("Blocks")],
            None,
            None,
            None,
            "",
            html! { p { "hi" } },
        )
        .into_string();
        assert!(!page.contains("<script"));
        assert!(!page.contains("http-equiv"));
        assert!(page.contains("&lt;b&gt;x&lt;/b&gt;"));
        assert!(page.contains(
            "class=\"outline header-btn active-nav\" role=\"button\" href=\"/dashboard/blocks\" aria-current=\"page\""
        ));
        assert!(page.contains("aria-label=\"breadcrumb\""));
        assert!(page.contains("action=\"/dashboard/search\""));
        assert!(page.contains("href=\"/signin\""));
        assert!(page.contains(">Admin</a>"));
        assert!(page.contains(&assets::href("dashboard.css")));
    }

    #[test]
    fn the_admin_button_is_absent_without_an_api_login() {
        let page = layout(
            &Site {
                network: "Bitcoin Cash chipnet".to_string(),
                badge: "chipnet".to_string(),
                auth: false,
                sv2_port: None,
                sv2_pubkey: None,
            },
            "Dashboard",
            Tab::Dashboard,
            &[],
            None,
            None,
            None,
            "",
            html! { p { "hi" } },
        )
        .into_string();
        assert!(!page.contains("/signin"));
        assert!(!page.contains(">Admin</a>"));
    }

    #[test]
    fn the_signin_page_lists_the_protected_routes_without_script() {
        let page = signin(&site()).into_string();
        assert!(!page.contains("<script"));
        assert!(page.contains("Sign in"));
        assert!(page.contains("/metrics"));
        assert!(page.contains("/jd_prepare"));
        assert!(page.contains("wrong password"));
        assert!(page.contains("Back to the dashboard"));
    }

    #[test]
    fn the_help_page_explains_signing_in_and_out() {
        let page = help(&site(), "pool.example.org", None, None).into_string();
        assert!(!page.contains("<script"));
        assert!(page.contains("/signin"));
        assert!(page.contains("wrong password"));
    }

    #[test]
    fn an_empty_overview_renders() {
        let page = overview(&empty_overview()).into_string();
        assert!(page.contains("No confirmed shares yet."));
        assert!(page.contains("Collecting data"));
        assert!(page.contains("has not found a Bitcoin Cash block yet"));
        assert!(!page.contains("<script"));
    }

    #[test]
    fn the_node_hashrate_card_shows_zero_when_the_rate_is_unknown() {
        // No rate and no samples: the Node card prints zero, not the dash
        // the pool and network cards keep for an unknown value.
        let page = overview(&empty_overview()).into_string();
        let card = page.split("kpi-label\">Node hashrate").nth(1).unwrap();
        assert!(card.contains("0.00 H/s"));
    }

    #[test]
    fn a_null_local_sample_still_draws_the_node_line() {
        // A sample with no local rate draws the node line at zero rather
        // than dropping the point and gapping the series.
        let mut view = empty_overview();
        view.samples = vec![Sample {
            time: 1_000,
            pool: Some(100.0),
            local: None,
            network: None,
            miners: None,
            workers: None,
        }];
        let page = overview(&view).into_string();
        assert!(page.contains("polyline class=\"line local\""));
    }

    #[test]
    fn the_overview_lists_all_three_series_toggles_by_default() {
        let page = overview(&empty_overview()).into_string();
        assert!(page.contains("series-toggles"));
        assert!(page.contains("legend-dot pool"));
        assert!(page.contains("legend-dot local"));
        assert!(page.contains("legend-dot network"));
        // Pool and Node show; the network line is opt-in, so only its chip is off.
        assert!(page.contains("class=\"legend-chip\" role=\"button\" aria-pressed=\"true\""));
        assert!(page.contains("class=\"legend-chip off\" role=\"button\" aria-pressed=\"false\""));
        assert!(page.contains("href=\"/dashboard?range=24h&amp;pool=0\""));
        assert!(page.contains("href=\"/dashboard?range=24h&amp;node=0\""));
        assert!(page.contains("href=\"/dashboard?range=24h&amp;network=1\""));
    }

    #[test]
    fn showing_the_network_series_draws_its_line_and_chips() {
        let mut view = empty_overview();
        view.samples = vec![
            Sample {
                time: 1_000,
                pool: Some(100.0),
                local: Some(50.0),
                network: Some(4.0e6),
                miners: Some(2),
                workers: Some(3),
            },
            Sample {
                time: 1_060,
                pool: Some(200.0),
                local: Some(60.0),
                network: Some(5.0e6),
                miners: Some(2),
                workers: Some(4),
            },
        ];
        view.network_on = true;
        let page = overview(&view).into_string();
        assert!(page.contains("polyline class=\"line network\""));
        assert!(page.contains("class=\"area network\""));
        assert!(page.contains("tracer network"));
        // The network chip drops its own turn-on; the others keep it.
        assert!(page.contains("href=\"/dashboard?range=24h\""));
        assert!(page.contains("href=\"/dashboard?range=24h&amp;network=1\""));
    }

    #[test]
    fn hiding_a_series_drops_it_from_the_chart() {
        let mut view = empty_overview();
        view.samples = vec![
            Sample {
                time: 1_000,
                pool: Some(100.0),
                local: Some(50.0),
                network: None,
                miners: None,
                workers: None,
            },
            Sample {
                time: 1_060,
                pool: Some(200.0),
                local: Some(60.0),
                network: None,
                miners: None,
                workers: None,
            },
        ];
        view.pool_on = false;
        let page = overview(&view).into_string();
        assert!(page.contains("polyline class=\"line local\""));
        assert!(!page.contains("polyline class=\"line pool\""));
        assert!(!page.contains("class=\"area pool\""));
        assert!(!page.contains("tracer pool"));
        assert!(page.contains("class=\"legend-chip off\""));
        assert!(page.contains("href=\"/dashboard?range=24h\""));
        assert!(!page.contains("Collecting data"));
    }

    #[test]
    fn hiding_all_series_shows_the_legend_note() {
        let mut view = empty_overview();
        view.pool_on = false;
        view.node_on = false;
        view.network_on = false;
        let page = overview(&view).into_string();
        assert!(page.contains("All series hidden. Click a legend chip to show one."));
        assert!(!page.contains("<svg"));
        assert!(!page.contains("Collecting data"));
    }

    #[test]
    fn the_blocks_turn_off_drops_the_diamonds_from_the_chart() {
        let mut view = empty_overview();
        view.samples = vec![
            Sample {
                time: 940,
                pool: Some(100.0),
                local: Some(50.0),
                network: None,
                miners: None,
                workers: None,
            },
            Sample {
                time: 1_060,
                pool: Some(200.0),
                local: Some(60.0),
                network: None,
                miners: None,
                workers: None,
            },
        ];
        view.chart_blocks = vec![ChartBlock {
            height: 42,
            time: 1_000,
        }];
        view.blocks_on = true;
        let shown = overview(&view).into_string();
        assert!(shown.contains("class=\"cube\""));
        assert!(shown.contains("Block 42 \u{b7}"));
        // The chip's turn-off empties the chart's block list: no marker
        // and no tooltip row survive it, as in the replica.
        view.blocks_on = false;
        let hidden = overview(&view).into_string();
        assert!(!hidden.contains("class=\"cube\""));
        assert!(!hidden.contains("Block 42"));
    }

    #[test]
    fn a_hostile_payout_address_is_escaped_in_the_overview() {
        let mut view = empty_overview();
        view.tip_height = Some(1);
        view.shares = vec![ShareRow {
            height: Some(1),
            blockhash: "ab".to_string(),
            time: 900,
            payout_address: "<img src=x onerror=alert(1)>".to_string(),
            share_address: "tp2pool:x".to_string(),
            difficulty: Some(4.0),
            is_uncle: false,
            is_block: true,
            weak_count: 0,
        }];
        let page = overview(&view).into_string();
        assert!(!page.contains("<img src=x"));
        assert!(page.contains("&lt;img src=x"));
        assert!(page.contains("class=\"badge-block\""));
    }

    #[test]
    fn the_help_page_explains_the_share_address() {
        let page = help(&site(), "", None, None).into_string();
        assert!(page.contains("p2p=&lt;share chain address&gt;"));
        assert!(page.contains("renders these pages in Rust"));
    }

    #[test]
    fn the_help_page_points_a_miner_at_the_real_ports() {
        let page = help(&site(), "pool.example.org", None, None).into_string();
        assert!(
            !page.contains("stratum+tcp://"),
            "the node takes no Stratum V1"
        );
        assert!(page.contains("Host: <code>pool.example.org:3336</code>"));
        assert!(
            page.contains("&lt;payout address&gt;.&lt;worker&gt;,p2p=&lt;share chain address&gt;")
        );
        assert!(page.contains(
            "SV2 Authority Pubkey: <code>9aw8BnEG8fTJXoBuDtEyV5wBjNGk3Ta95BFa2DJtCn9SYya6XD8</code>"
        ));
        assert!(page.contains("SV1 devices can mine through an SV2 translator such as"));
        assert!(!page.contains("&lt;stratum port&gt;"));
        assert!(!page.contains("&lt;sv2 port&gt;"));
    }

    #[test]
    fn the_help_page_writes_the_generic_share_address_command() {
        let page = help(&site(), "", None, None).into_string();
        assert!(page.contains(
            "Command: <code>p2poolv2_cli bch-share-address --network &lt;network&gt; &lt;P2PKH address&gt;</code>"
        ));
        assert!(page.contains(
            "Example: <code>p2poolv2_cli bch-share-address --network chipnet bchtest:qq...</code>"
        ));
        assert!(page.contains("not from your payout address"));
    }

    /// The share address is never derived from the payout address: the
    /// command must not take one.
    #[test]
    fn the_share_address_command_never_takes_the_payout_address() {
        let page = help(&site(), "", None, None).into_string();
        assert!(
            !page.contains("bch-share-address --network &lt;network&gt; &lt;payout address&gt;")
        );
    }

    #[test]
    fn the_password_bullet_lists_the_options_after_the_p2p_identity() {
        let page = help(&site(), "", None, None).into_string();
        assert!(page.contains(
            "Options: <code>min-payout=&lt;sats&gt;</code> and <code>fee-tolerance=&lt;%&gt;</code> after a comma in the password."
        ));
        assert!(page.contains("Example: <code>p2p=tp2pool:qq...,min-payout=10000</code>"));
    }

    #[test]
    fn the_no_password_bullet_joins_the_user_identity_and_the_p2p_identity() {
        let page = help(&site(), "", None, None).into_string();
        assert!(page.contains(
            "If miner config has no password field: <code>&lt;payout address&gt;.&lt;worker&gt;,p2p=&lt;share chain address&gt;</code>"
        ));
        assert!(page.contains("Example: <code>bchtest:qz....bitaxe,p2p=tp2pool:qq...</code>"));
    }

    #[test]
    fn the_pubkey_bullet_pins_the_configured_key() {
        let page = help(&site(), "", None, None).into_string();
        assert!(page.contains(
            "SV2 Authority Pubkey: <code>9aw8BnEG8fTJXoBuDtEyV5wBjNGk3Ta95BFa2DJtCn9SYya6XD8</code>"
        ));
        assert!(
            page.contains("--upstream-key 9aw8BnEG8fTJXoBuDtEyV5wBjNGk3Ta95BFa2DJtCn9SYya6XD8 \\")
        );
    }

    #[test]
    fn the_pubkey_bullet_says_not_configured_without_noise_keys() {
        let mut site = site();
        site.sv2_pubkey = None;
        let page = help(&site, "", None, None).into_string();
        assert!(page.contains("SV2 Authority Pubkey: <code>Not configured</code>"));
    }

    #[test]
    fn the_pickaxe_command_carries_a_placeholder_without_noise_keys() {
        let mut site = site();
        site.sv2_pubkey = None;
        let page = help(&site, "", None, None).into_string();
        assert!(page.contains("--upstream-key &lt;SV2 authority pubkey&gt; \\"));
        // The status word never lands inside the runnable command.
        assert!(!page.contains("--upstream-key Not configured"));
    }

    #[test]
    fn the_pickaxe_upstream_user_carries_the_share_address() {
        let page = help(&site(), "", None, None).into_string();
        // Pickaxe sends --upstream-user as both SV1 username and password,
        // so p2p= must ride in it after a comma.
        assert!(page.contains(
            "--upstream-user &lt;payout address&gt;.&lt;worker&gt;,p2p=&lt;share chain address&gt;"
        ));
        // The bare form, without the share address, is gone.
        assert!(!page.contains("--upstream-user &lt;payout address&gt;.&lt;worker&gt;</code>"));
    }

    #[test]
    fn the_help_page_does_not_mention_donation() {
        let page = help(&site(), "", None, None).into_string();
        assert!(!page.contains("donation"));
    }

    #[test]
    fn the_pickaxe_launch_block_runs_the_release_binary_name() {
        let page = help(&site(), "", None, None).into_string();
        // Releases ship the binary as `pickaxe`. A source build is
        // `pickaxe_miner` with the same flags, so the page names both and
        // the copy-paste command starts with the release name.
        assert!(page.contains("<code>pickaxe stratum-v2 serve \\<br>"));
        assert!(page.contains("<code>pickaxe_miner</code>"));
        assert!(!page.contains("pickaxe_miner stratum-v2"));
    }

    #[test]
    fn the_pickaxe_launch_block_has_no_bullet() {
        let page = help(&site(), "", None, None).into_string();
        // The command sits in a bare code element, not a list item.
        assert!(page.contains("<p>Launch Pickaxe:</p><code>"));
        assert!(!page.contains("Launch Pickaxe:</p><ul><li><code>"));
    }

    #[test]
    fn the_password_line_ends_after_the_share_address() {
        let page = help(&site(), "", None, None).into_string();
        assert!(page.contains("Password: <code>p2p=&lt;share chain address&gt;</code>, e.g."));
        assert!(!page.contains("which names who owns your shares"));
    }

    #[test]
    fn the_chipnet_badge_uses_the_testnet_prefixes() {
        let page = help(&site(), "", None, None).into_string();
        assert!(page.contains("<code>p2p=tp2pool:qq...</code>"));
        assert!(page.contains("<code>bchtest:qz....bitaxe</code>"));
    }

    #[test]
    fn the_mainnet_badge_uses_the_mainnet_prefixes() {
        let mut site = site();
        site.badge = "mainnet".to_string();
        let page = help(&site, "", None, None).into_string();
        assert!(page.contains("<code>p2p=p2pool:qq...</code>"));
        assert!(page.contains("<code>bitcoincash:qz....bitaxe</code>"));
        assert!(page.contains("--network mainnet bitcoincash:qq...</code>"));
    }

    #[test]
    fn the_regtest_badge_uses_the_regtest_prefixes() {
        let mut site = site();
        site.badge = "regtest".to_string();
        let page = help(&site, "", None, None).into_string();
        assert!(page.contains("<code>p2p=rp2pool:qq...</code>"));
        assert!(page.contains("<code>bchreg:qz....bitaxe</code>"));
        assert!(page.contains("--network regtest bchreg:qq...</code>"));
    }

    #[test]
    fn the_scalenet_badge_uses_the_scalenet_prefixes() {
        let mut site = site();
        site.badge = "scalenet".to_string();
        let page = help(&site, "", None, None).into_string();
        assert!(page.contains("<code>p2p=sp2pool:qq...</code>"));
        assert!(page.contains("<code>bchtest:qz....bitaxe</code>"));
        assert!(page.contains("--network scalenet bchtest:qq...</code>"));
    }

    #[test]
    fn an_unknown_badge_renders_bare_prefixes_and_the_network_placeholder() {
        let mut site = site();
        site.badge = "bitcoin".to_string();
        let page = help(&site, "", None, None).into_string();
        assert!(page.contains(", e.g. <code>p2p=qq...</code>"));
        assert!(page.contains("Example: <code>p2p=qq...,min-payout=10000</code>"));
        assert!(page.contains("Example: <code>qz....bitaxe,p2p=qq...</code>"));
        assert!(page.contains("--network &lt;network&gt; qq...</code>"));
        // No prefix from any of the four networks leaks in.
        assert!(!page.contains("p2pool:"));
        assert!(!page.contains("rp2pool:"));
        assert!(!page.contains("sp2pool:"));
        assert!(!page.contains("bitcoincash:"));
        assert!(!page.contains("bchtest:"));
        assert!(!page.contains("bchreg:"));
    }

    #[test]
    fn the_help_page_keeps_its_placeholders_without_a_host_or_an_sv2_port() {
        let mut site = site();
        site.sv2_port = None;
        let page = help(&site, "", None, None).into_string();
        assert!(page.contains("&lt;this node&gt;:&lt;sv2 port&gt;"));
    }

    /// The node takes miners over Stratum V2 only: the page offers Stratum
    /// V2 and, for a Stratum V1 device, the translator.
    #[test]
    fn the_help_page_offers_stratum_v2_and_the_translator_only() {
        let page = help(&site(), "pool.example", None, None).into_string();
        assert!(!page.contains("stratum+tcp://"));
        assert!(!page.contains("this node's SV1 port"));
        assert!(page.contains("Host: <code>pool.example:3336</code>"));
        assert!(page.contains("pickaxe stratum-v2 serve"));
    }

    #[test]
    fn the_help_page_brackets_an_ipv6_host() {
        let page = help(&site(), "[::1]", None, None).into_string();
        assert!(page.contains("Host: <code>[::1]:3336</code>"));
    }

    fn upgrade_status(stage: UpgradeStage) -> UpgradeStatus {
        UpgradeStatus {
            stage,
            newer_version: Some(2),
            recent_support_percent: 72,
            message: p2poolv2_lib::node::upgrade_watch::message_of(stage, 2, 72),
            ..UpgradeStatus::default()
        }
    }

    #[test]
    fn no_upgrade_banner_while_there_is_nothing_to_do() {
        assert!(upgrade_banner(&UpgradeStatus::default()).is_none());
    }

    #[test]
    fn an_available_upgrade_is_a_quiet_notice() {
        let banner = upgrade_banner(&upgrade_status(UpgradeStage::Available))
            .unwrap()
            .into_string();
        assert!(banner.contains("upgrade-banner notice"));
        assert!(banner.contains(r#"role="status""#));
        assert!(banner.contains("Upgrade available."));
        assert!(banner.contains("72%"));
        assert!(banner.contains(r#"href="/share_version""#));
    }

    #[test]
    fn an_expected_switch_and_later_stages_are_urgent() {
        for stage in [
            UpgradeStage::Expected,
            UpgradeStage::Imminent,
            UpgradeStage::Behind,
        ] {
            let banner = upgrade_banner(&upgrade_status(stage))
                .unwrap()
                .into_string();
            assert!(banner.contains("upgrade-banner urgent"), "{stage:?}");
            assert!(banner.contains(r#"role="alert""#), "{stage:?}");
            assert!(banner.contains("Upgrade needed."), "{stage:?}");
        }
    }

    #[test]
    fn no_unknown_pool_blocks_banner_when_none_or_listed() {
        assert!(unknown_pool_blocks_banner(&UnknownPoolBlockStatus::default()).is_none());
        let listed = UnknownPoolBlockStatus {
            stage: UnknownPoolBlockStage::Listed,
            message: None,
            ..UnknownPoolBlockStatus::default()
        };
        assert!(unknown_pool_blocks_banner(&listed).is_none());
    }

    #[test]
    fn other_chain_line_alarm_renders_notice_banner() {
        let status = UnknownPoolBlockStatus {
            stage: UnknownPoolBlockStage::OtherChainLine,
            message: Some(
                "2 pool blocks in the last 14 days carry another chain line (a0w7dk) and have no \
                 share on this node. Others are mining with other rules; check your node version."
                    .to_string(),
            ),
            ..UnknownPoolBlockStatus::default()
        };
        let banner = unknown_pool_blocks_banner(&status).unwrap().into_string();
        assert!(banner.contains("upgrade-banner notice"));
        assert!(banner.contains(r#"role="status""#));
        assert!(banner.contains("Other pool rules detected."));
        assert!(banner.contains("a0w7dk"));
        assert!(banner.contains(r#"href="/unknown_pool_blocks""#));
    }

    #[test]
    fn unseen_share_chain_alarm_renders_urgent_banner() {
        let status = UnknownPoolBlockStatus {
            stage: UnknownPoolBlockStage::UnseenShareChain,
            message: Some(
                "2 pool blocks in the last 14 days have no share on this node (2 on this chain \
                 line). Somebody may be mining a share chain this node does not see."
                    .to_string(),
            ),
            ..UnknownPoolBlockStatus::default()
        };
        let banner = unknown_pool_blocks_banner(&status).unwrap().into_string();
        assert!(banner.contains("upgrade-banner urgent"));
        assert!(banner.contains(r#"role="alert""#));
        assert!(banner.contains("Unknown pool blocks detected."));
        assert!(banner.contains("share chain this node does not see"));
        assert!(banner.contains(r#"href="/unknown_pool_blocks""#));
    }

    #[test]
    fn trusted_share_banner_renders_notice_only_when_warning_present() {
        assert!(trusted_share_banner(None, None).is_none());
        let banner = trusted_share_banner(
            Some("This node is behind and its newest trusted share (height 100) is 20 days old."),
            None,
        )
        .unwrap()
        .into_string();
        assert!(banner.contains("upgrade-banner notice"));
        assert!(banner.contains(r#"role="status""#));
        assert!(banner.contains("Trusted share is older than 14 days."));
        assert!(banner.contains("height 100"));
        assert!(banner.contains(r#"href="/trusted_share""#));
    }

    #[test]
    fn trusted_share_banner_renders_urgent_deep_split_variants() {
        let stopped = DeepSplitStatus {
            stage: DeepSplitStage::Stopped,
            split_height: 100,
            split_hash: "aa".repeat(32),
            branches: [
                p2poolv2_lib::node::trusted_share::SplitBranchTip {
                    hash: "bb".repeat(32),
                    height: 200,
                    work: "1000".to_string(),
                    work_since_split: "600".to_string(),
                    time: Some(1_798_284_596),
                    on_this_node: true,
                },
                p2poolv2_lib::node::trusted_share::SplitBranchTip {
                    hash: "cc".repeat(32),
                    height: 195,
                    work: "900".to_string(),
                    work_since_split: "500".to_string(),
                    time: Some(1_798_284_500),
                    on_this_node: false,
                },
            ],
            message: "Deep split paused mining.".to_string(),
        };
        let stopped_html = trusted_share_banner(Some("stale"), Some(&stopped))
            .unwrap()
            .into_string();
        assert!(stopped_html.contains("upgrade-banner urgent"));
        assert!(stopped_html.contains(r#"role="alert""#));
        assert!(stopped_html.contains("Share-chain split: mining paused."));
        assert!(stopped_html.contains("This node:"));
        assert!(stopped_html.contains("Competing branch:"));
        assert!(stopped_html.contains("200"));
        assert!(stopped_html.contains("1,000") || stopped_html.contains("1000"));
        assert!(stopped_html.contains("600"));
        assert!(stopped_html.contains("195"));
        assert!(stopped_html.contains("900"));
        assert!(stopped_html.contains("500"));
        assert!(stopped_html.contains("trusted_share"));
        assert!(stopped_html.contains(r#"href="/trusted_share""#));

        let refused = DeepSplitStatus {
            stage: DeepSplitStage::Refused,
            ..stopped
        };
        let refused_html = trusted_share_banner(None, Some(&refused))
            .unwrap()
            .into_string();
        assert!(refused_html.contains("upgrade-banner urgent"));
        assert!(refused_html.contains(r#"role="alert""#));
        assert!(refused_html.contains("Deep share-chain fork refused."));
        assert!(refused_html.contains("trusted_share"));
        assert!(refused_html.contains(r#"href="/trusted_share""#));

        let uncommitted = DeepSplitStatus {
            stage: DeepSplitStage::Stopped,
            split_height: 100,
            split_hash: "aa".repeat(32),
            branches: [
                p2poolv2_lib::node::trusted_share::SplitBranchTip {
                    hash: "bb".repeat(32),
                    height: 201,
                    work: "1100".to_string(),
                    work_since_split: "700".to_string(),
                    time: Some(1_798_284_600),
                    on_this_node: false,
                },
                p2poolv2_lib::node::trusted_share::SplitBranchTip {
                    hash: "cc".repeat(32),
                    height: 200,
                    work: "1000".to_string(),
                    work_since_split: "600".to_string(),
                    time: Some(1_798_284_500),
                    on_this_node: false,
                },
            ],
            message: "Deep split paused mining.".to_string(),
        };
        let uncommitted_html = trusted_share_banner(None, Some(&uncommitted))
            .unwrap()
            .into_string();
        assert!(uncommitted_html.contains("Branch 1:"));
        assert!(uncommitted_html.contains("Branch 2:"));
        assert!(!uncommitted_html.contains("This node:"));
    }

    #[test]
    fn overview_and_help_render_trusted_share_to_copy_and_trust_warning() {
        let share = ShareToCopy {
            height: 73_044,
            hash: "5129d1c56ca9a3364d829a6f6dc9596beef894c0b79ae4077ece6b09cdd704ff".to_string(),
            time: Some(1_798_284_596),
            depth_below_tip: 8_640,
            value: "73044:5129d1c56ca9a3364d829a6f6dc9596beef894c0b79ae4077ece6b09cdd704ff"
                .to_string(),
            config_line:
                "trusted_share = \"73044:5129d1c56ca9a3364d829a6f6dc9596beef894c0b79ae4077ece6b09cdd704ff\""
                    .to_string(),
        };
        let mut view = empty_overview();
        view.share_to_copy = Some(share.clone());
        let overview_html = overview(&view).into_string();
        assert!(overview_html.contains("Trusted share"));
        assert!(
            overview_html
                .contains("73044:5129d1c56ca9a3364d829a6f6dc9596beef894c0b79ae4077ece6b09cdd704ff")
        );
        assert!(overview_html.contains("somebody you trust"));
        assert!(overview_html.contains(r#"href="/trusted_share""#));

        let help_html = help(&site(), "pool.example.org", Some(&share), None).into_string();
        assert!(help_html.contains("Trusted share for a new node"));
        assert!(
            help_html
                .contains("73044:5129d1c56ca9a3364d829a6f6dc9596beef894c0b79ae4077ece6b09cdd704ff")
        );
        assert!(help_html.contains("somebody you trust"));

        let help_empty = help(&site(), "pool.example.org", None, None).into_string();
        assert!(help_empty.contains("8,641 shares"));
        assert!(help_empty.contains("somebody you trust"));
    }

    #[test]
    fn the_help_page_carries_the_alpha_warning() {
        let page = help(&site(), "", None, None).into_string();
        assert!(page.contains(r#"class="banner-warn""#));
        assert!(page.contains("mine at your own risk"));
        // The banner opens the panel, before the first section.
        let panel = page.split(r#"class="panel""#).nth(1).unwrap();
        let panel = panel.split("help-section").next().unwrap();
        assert!(panel.contains("banner-warn"));
    }

    #[test]
    fn the_this_node_card_notes_the_rejected_shares() {
        let mut view = empty_overview();
        view.accepted_shares_total = 10;
        view.rejected_shares_total = 3;
        let page = overview(&view).into_string();
        let pool_card = page.split("kpi-label\">Pool hashrate").nth(1).unwrap();
        let pool_card = pool_card.split("kpi-card").next().unwrap();
        assert!(!pool_card.contains("rejected of"));
        assert!(pool_card.contains("Confirmed shares, last hour"));
        let node_card = page.split("kpi-label\">Node hashrate").nth(1).unwrap();
        let node_card = node_card.split("kpi-card").next().unwrap();
        assert!(node_card.contains("3 rejected of 10 shares"));
    }

    #[test]
    fn the_share_chain_height_card_notes_the_share_difficulty() {
        let mut view = empty_overview();
        view.tip_height = Some(30);
        view.share_difficulty = Some(73.0);
        let page = overview(&view).into_string();
        let card = page.split("kpi-label\">Share chain height").nth(1).unwrap();
        let card = card.split("kpi-card").next().unwrap();
        assert!(card.contains("Min. Difficulty 73"));
    }

    #[test]
    fn the_share_chain_height_card_shows_a_dash_before_the_first_notify() {
        let mut view = empty_overview();
        view.tip_height = Some(30);
        view.share_difficulty = None;
        let page = overview(&view).into_string();
        let card = page.split("kpi-label\">Share chain height").nth(1).unwrap();
        let card = card.split("kpi-card").next().unwrap();
        assert!(card.contains("Min. Difficulty —"));
    }

    #[test]
    fn the_blocks_found_card_values_it_green() {
        let page = overview(&empty_overview()).into_string();
        let card = page.split("kpi-label\">Blocks found").nth(1).unwrap();
        let card = card.split("kpi-card").next().unwrap();
        assert!(card.contains("kpi-value kpi-value-green"));
    }

    #[test]
    fn the_blocks_found_card_notes_the_effort_percent() {
        let mut view = empty_overview();
        view.work_since_last_block = Some(83_000.0);
        view.network_difficulty = Some(100_000.0);
        let page = overview(&view).into_string();
        let card = page.split("kpi-label\">Blocks found").nth(1).unwrap();
        let card = card.split("kpi-card").next().unwrap();
        assert!(card.contains("Effort 83%"));
    }

    #[test]
    fn the_blocks_found_card_notes_an_overdue_effort_above_100_percent() {
        let mut view = empty_overview();
        view.work_since_last_block = Some(150_000.0);
        view.network_difficulty = Some(100_000.0);
        let page = overview(&view).into_string();
        let card = page.split("kpi-label\">Blocks found").nth(1).unwrap();
        let card = card.split("kpi-card").next().unwrap();
        assert!(card.contains("Effort 150%"));
    }

    #[test]
    fn the_blocks_found_card_notes_a_dash_effort_before_the_first_notify() {
        let mut view = empty_overview();
        view.work_since_last_block = Some(500.0);
        view.network_difficulty = None;
        let page = overview(&view).into_string();
        let card = page.split("kpi-label\">Blocks found").nth(1).unwrap();
        let card = card.split("kpi-card").next().unwrap();
        assert!(card.contains("Effort —"));
    }

    #[test]
    fn fmt_effort_is_a_whole_percent_or_a_dash() {
        assert_eq!(fmt_effort(Some(0.0), Some(1_000.0)), "0%");
        assert_eq!(fmt_effort(Some(830.0), Some(1_000.0)), "83%");
        assert_eq!(fmt_effort(Some(1_500.0), Some(1_000.0)), "150%");
        assert_eq!(fmt_effort(Some(830.0), None), "—");
        assert_eq!(fmt_effort(None, Some(1_000.0)), "—");
        assert_eq!(fmt_effort(Some(830.0), Some(0.0)), "—");
    }

    #[test]
    fn fmt_block_effort_is_the_snapshot_percent_or_a_dash() {
        assert_eq!(
            fmt_block_effort(Some(EffortSnapshot {
                work: 1_500.0,
                network_difficulty: Some(1_000.0),
            })),
            "150%"
        );
        assert_eq!(
            fmt_block_effort(Some(EffortSnapshot {
                work: 830.0,
                network_difficulty: None,
            })),
            "—"
        );
        assert_eq!(fmt_block_effort(None), "—");
    }

    #[test]
    fn the_blocks_table_shows_a_snapshot_effort_percent_and_a_dash_without_one() {
        let annotated = FoundBlockRow {
            height: 100,
            block_hash: "aa".repeat(32).parse::<BlockHash>().unwrap(),
            share_hash: "bb".repeat(32).parse::<BlockHash>().unwrap(),
            time: 1_700_000_000,
            payout_address: "bchtest:qpayout".to_string(),
            effort: Some(EffortSnapshot {
                work: 1_500.0,
                network_difficulty: Some(1_000.0),
            }),
        };
        let unannotated = FoundBlockRow {
            height: 99,
            block_hash: "cc".repeat(32).parse::<BlockHash>().unwrap(),
            share_hash: "dd".repeat(32).parse::<BlockHash>().unwrap(),
            time: 1_699_999_999,
            payout_address: "bchtest:qpayout".to_string(),
            effort: None,
        };
        let table = blocks_table(1_700_000_000, &[annotated, unannotated]).into_string();

        assert!(table.contains("<th>Effort</th>"));
        assert!(table.contains("<td>150%</td>"));
        assert!(table.contains("<td>—</td>"));
    }

    #[test]
    fn the_overview_recent_shares_link_to_the_shares_page_instead_of_a_pager() {
        let mut view = empty_overview();
        view.tip_height = Some(30);
        view.shares = vec![ShareRow {
            height: Some(30),
            blockhash: "ab".to_string(),
            time: 900,
            payout_address: "bchtest:qpayout".to_string(),
            share_address: "tp2pool:qowner".to_string(),
            difficulty: Some(4.0),
            is_uncle: false,
            is_block: false,
            weak_count: 0,
        }];
        let page = overview(&view).into_string();
        assert!(page.contains("href=\"/dashboard/shares\""));
        assert!(page.contains("More found shares"));
        assert!(!page.contains("page="));
        assert!(!page.contains("Previous"));
    }

    #[test]
    fn the_overview_peers_panel_lists_each_connected_peer() {
        let mut view = empty_overview();
        view.peers = vec![PeerInfoResponse {
            peer_id: "12D3KooWExample".to_string(),
            ip: Some("127.0.0.1".to_string()),
            address: "/ip4/127.0.0.1/tcp/6884".to_string(),
            direction: ConnectionDirection::Inbound,
            connected_secs: 1_337,
            version: Some("p2poolv2/0.0.1-alpha".to_string()),
            latency_ms: Some(0.914),
        }];
        let page = overview(&view).into_string();

        assert!(page.contains("<h2>Peers"));
        assert!(page.contains("1 connected"));
        assert!(page.contains("<th>Address:port</th>"));
        assert!(page.contains("<th>Version</th>"));
        assert!(page.contains("<th>Direction</th>"));
        assert!(page.contains("<th>Uptime</th>"));
        assert!(page.contains("<th>Latency</th>"));
        assert!(page.contains("<td class=\"mono peer-addr\">127.0.0.1:6884</td>"));
        assert!(page.contains("<td>0.0.1-alpha</td>"));
        assert!(!page.contains("p2poolv2/"));
        assert!(page.contains("<td>Inbound</td>"));
        assert!(page.contains("<td>22 min</td>"));
        assert!(page.contains("<td class=\"mono\">0.91 ms</td>"));
    }

    #[test]
    fn the_overview_peers_panel_falls_back_to_the_multiaddr_and_dashes_missing_values() {
        let mut view = empty_overview();
        view.peers = vec![PeerInfoResponse {
            peer_id: "12D3KooWOther".to_string(),
            ip: None,
            address: "/ip6/2001:db8::1/tcp/6884".to_string(),
            direction: ConnectionDirection::Outbound,
            connected_secs: 0,
            version: None,
            latency_ms: None,
        }];
        let page = overview(&view).into_string();

        assert!(page.contains("<td class=\"mono peer-addr\">/ip6/2001:db8::1/tcp/6884</td>"));
        assert!(page.contains("<td>Outbound</td>"));
        assert!(page.contains("<td>0 s</td>"));
        assert!(page.contains("<td>—</td>"));
        assert!(page.contains("<td class=\"mono\">—</td>"));
    }

    #[test]
    fn the_overview_peers_panel_keeps_an_ip_whose_address_has_no_port() {
        let mut view = empty_overview();
        view.peers = vec![PeerInfoResponse {
            peer_id: "12D3KooWNoPort".to_string(),
            ip: Some("10.0.0.1".to_string()),
            address: "/dns4/seed.example".to_string(),
            direction: ConnectionDirection::Outbound,
            connected_secs: 7,
            version: None,
            latency_ms: None,
        }];
        let page = overview(&view).into_string();

        assert!(
            page.contains("<td class=\"mono peer-addr\">10.0.0.1</td>"),
            "an address without a /tcp/ component leaves the IP alone"
        );
    }

    #[test]
    fn the_overview_peers_panel_shows_a_dash_for_a_peer_of_nothing() {
        let mut view = empty_overview();
        view.peers = vec![PeerInfoResponse {
            peer_id: "12D3KooWNothing".to_string(),
            ip: None,
            address: String::new(),
            direction: ConnectionDirection::Inbound,
            connected_secs: 7,
            version: None,
            latency_ms: None,
        }];
        let page = overview(&view).into_string();

        assert!(page.contains("<td class=\"mono peer-addr\">—</td>"));
    }

    #[test]
    fn the_overview_peers_panel_says_so_without_peers() {
        let page = overview(&empty_overview()).into_string();

        assert!(page.contains("libp2p"));
        assert!(page.contains("No p2pool peers connected right now."));
    }

    #[test]
    fn the_overview_peers_panel_lists_five_of_six_peers_and_counts_six() {
        let mut view = empty_overview();
        view.peers = vec![
            connected_peer("12D3KooWFirst", "10.0.0.1"),
            connected_peer("12D3KooWSecond", "10.0.0.2"),
            connected_peer("12D3KooWThird", "10.0.0.3"),
            connected_peer("12D3KooWFourth", "10.0.0.4"),
            connected_peer("12D3KooWFifth", "10.0.0.5"),
            connected_peer("12D3KooWSixth", "10.0.0.6"),
        ];
        let page = overview(&view).into_string();

        assert!(page.contains("6 connected"), "the header counts every peer");
        assert!(page.contains("10.0.0.1"));
        assert!(page.contains("10.0.0.5"), "the fifth peer stays listed");
        assert!(
            !page.contains("10.0.0.6"),
            "the sixth peer falls off the capped panel"
        );
        assert!(page.contains("href=\"/dashboard/peers\""));
        assert!(page.contains("All connected peers"));
    }

    #[test]
    fn the_peers_page_lists_every_connected_peer() {
        let view = PeersView {
            site: site(),
            peers: vec![
                connected_peer("12D3KooWFirst", "10.0.0.1"),
                connected_peer("12D3KooWSecond", "10.0.0.2"),
                connected_peer("12D3KooWThird", "10.0.0.3"),
                connected_peer("12D3KooWFourth", "10.0.0.4"),
                connected_peer("12D3KooWFifth", "10.0.0.5"),
                connected_peer("12D3KooWSixth", "10.0.0.6"),
            ],
        };
        let page = peers(&view).into_string();

        assert!(page.contains("<h2>Peers"));
        assert!(page.contains("longest uptime first"));
        assert!(page.contains("6 connected"));
        assert!(page.contains("10.0.0.1"));
        assert!(page.contains("10.0.0.4"));
        assert!(
            page.contains("10.0.0.6"),
            "no peer is dropped without a cap"
        );
        assert!(!page.contains("page="));
        assert!(!page.contains("<script"));
    }

    #[test]
    fn the_peers_page_without_peers_says_so() {
        let view = PeersView {
            site: site(),
            peers: Vec::new(),
        };
        let page = peers(&view).into_string();

        assert!(page.contains("none connected"));
        assert!(page.contains("No p2pool peers connected right now."));
        assert!(!page.contains("href=\"/dashboard/peers\""));
    }

    #[test]
    fn uptimes_pick_a_compact_unit() {
        assert_eq!(fmt_duration(0), "0 s");
        assert_eq!(fmt_duration(42), "42 s");
        assert_eq!(fmt_duration(1_800), "30 min");
        assert_eq!(fmt_duration(8_280), "2h 18m");
        assert_eq!(fmt_duration(90_000), "1d 01h");
    }

    #[test]
    fn latencies_keep_sub_millisecond_precision() {
        assert_eq!(fmt_latency(0.0), "0.00 ms");
        assert_eq!(fmt_latency(0.914), "0.91 ms");
        assert_eq!(fmt_latency(5.44), "5.4 ms");
        assert_eq!(fmt_latency(42.6), "43 ms");
    }

    #[test]
    fn peer_versions_drop_the_agent_prefix() {
        assert_eq!(agent_version(Some("p2poolv2/0.0.1-alpha")), "0.0.1-alpha");
        assert_eq!(agent_version(Some("custom-agent")), "custom-agent");
        assert_eq!(agent_version(Some("p2poolv2/")), "—");
        assert_eq!(agent_version(Some("")), "—");
        assert_eq!(agent_version(None), "—");
    }

    #[test]
    fn the_shares_page_lists_the_chain_with_a_pager() {
        let view = SharesView {
            site: site(),
            now: 1_000,
            tip_height: Some(30),
            shares: vec![ShareRow {
                height: Some(30),
                blockhash: "ab".to_string(),
                time: 900,
                payout_address: "bchtest:qpayout".to_string(),
                share_address: "tp2pool:qowner".to_string(),
                difficulty: Some(4.0),
                is_uncle: false,
                is_block: false,
                weak_count: 0,
            }],
            paging: Paging { page: 2, pages: 3 },
        };
        let page = shares(&view).into_string();
        assert!(page.contains("<td>30</td>"));
        assert!(page.contains("Page 2 of 3"));
        assert!(page.contains("/dashboard/shares?page=1"));
        assert!(page.contains("/dashboard/shares?page=3"));
        assert!(page.contains("tip 30"));
        assert!(!page.contains("<script"));
    }

    #[test]
    fn the_shares_page_without_a_chain_says_so() {
        let view = SharesView {
            site: site(),
            now: 1_000,
            tip_height: None,
            shares: Vec::new(),
            paging: Paging { page: 1, pages: 1 },
        };
        let page = shares(&view).into_string();
        assert!(page.contains("No confirmed shares yet."));
        assert!(!page.contains("Previous"));
    }

    #[test]
    fn the_shares_list_marks_a_share_that_carries_weak_shares() {
        let view = SharesView {
            site: site(),
            now: 1_000,
            tip_height: Some(30),
            shares: vec![ShareRow {
                height: Some(30),
                blockhash: "ab".to_string(),
                time: 900,
                payout_address: "bchtest:qpayout".to_string(),
                share_address: "tp2pool:qowner".to_string(),
                difficulty: Some(4.0),
                is_uncle: false,
                is_block: false,
                weak_count: 1,
            }],
            paging: Paging { page: 1, pages: 1 },
        };
        let page = shares(&view).into_string();
        assert!(page.contains("<span class=\"badge-weak\">1 weak</span>"));
    }

    #[test]
    fn the_share_page_omits_every_weak_markup_without_weak_shares() {
        let page = share(&share_view(0, 1024, Vec::new())).into_string();
        assert!(!page.contains("badge-weak"));
        assert!(!page.contains("Weak shares"));
        assert!(!page.contains("Weak ratio"));
        assert!(!page.contains("Weak root"));
    }

    #[test]
    fn the_share_page_shows_the_weak_badge_stats_and_panel_for_a_carrier() {
        let weak = WeakShareOutput {
            pow_hash: "0000000004e6a35194dc99afa9fd7bdc1c89ff823a3fe98ac2bc3af046e65ca4"
                .to_string(),
            miner_bitcoin_address: "bchtest:qpayout".to_string(),
            miner_address: "tp2pool:qowner".to_string(),
            time: "2026-10-22 00:00:00 UTC".to_string(),
            bits: "0x1c0448d7".to_string(),
        };
        let page = share(&share_view(1, 262_144, vec![weak])).into_string();
        assert!(page.contains("<span class=\"badge-weak\">1 weak</span>"));
        assert!(page.contains("Weak shares"));
        assert!(page.contains("Weak shares asking"));
        assert!(page.contains("R = 262144 (256x the minimum target)"));
        assert!(page.contains("Weak root"));
        assert!(page.contains("1 carried"));
        assert!(page.contains("<th>PoW hash</th>"));
        assert!(page.contains("<td class=\"mono\">59.7</td>"));
        assert!(!page.contains("were pruned"));
    }

    #[test]
    fn the_share_page_says_the_weak_bodies_were_pruned() {
        let page = share(&share_view(2, 262_144, Vec::new())).into_string();
        assert!(
            page.contains(
                "The carried weak share bodies were pruned. Only the count of 2 is kept."
            )
        );
        assert!(!page.contains("<th>PoW hash</th>"));
        assert!(page.contains("<span class=\"badge-weak\">2 weak</span>"));
    }

    /// One payout depth below the tip the whole weak shares are pruned and
    /// their summary is kept: the page shows who their credit goes to.
    #[test]
    fn the_share_page_shows_the_summary_of_pruned_weak_shares() {
        let mut view = share_view(2, 262_144, Vec::new());
        view.share.weak_summary = Some(WeakSummaryOutput {
            pow_hashes: vec!["11".repeat(32), "22".repeat(32)],
            groups: vec![WeakCreditGroupOutput {
                parent: "00".repeat(32),
                miner_bitcoin_address: "bchtest:qweakpayee".to_string(),
                miner_address: "tp2pool:qweakowner".to_string(),
                payout_level: 5,
                count: 2,
            }],
        });
        let page = share(&view).into_string();
        assert!(page.contains("Their summary, which the payouts read, is kept"));
        assert!(page.contains("bchtest:qweakpayee"));
        assert!(page.contains("<th>Weak shares</th>"));
        assert!(!page.contains("Only the count of 2 is kept"));
    }

    #[test]
    fn the_miner_page_shows_the_expected_income_payments_and_swing() {
        let view = MinerView {
            site: site(),
            now: 1_000,
            report: MinerResponse {
                address: "bchtest:qpayout".to_string(),
                address_type: "payout",
                anchor: "cd".repeat(32),
                anchor_height: 30,
                window: WindowSummary {
                    newest_height: Some(29),
                    oldest_height: Some(0),
                    share_count: 30,
                    weight: "300".to_string(),
                    weight_scale: 1,
                },
                share_count: 2,
                uncle_count: 1,
                weak_share_count: 7,
                weight: "3".to_string(),
                share_fraction: 0.1,
                payout_fraction: 0.01,
                payout_level: Some(5),
                payout_level_satoshis: Some(17_472),
                expected_payments_a_month: Some(17.17),
                expected_income_a_month: Some(300_000.0),
                monthly_swing: Some(0.308),
                hashrate: None,
                recent_window: None,
                shares: Vec::new(),
            },
            hashrate: None,
            recent_window: None,
            workers: Vec::new(),
            paging: Paging { page: 1, pages: 1 },
        };

        let page = miner(&view).into_string();

        assert!(page.contains("Expected income a month"));
        assert!(page.contains("300000 satoshis"));
        assert!(page.contains("Expected payments a month"));
        assert!(page.contains("17.2"));
        assert!(page.contains("Monthly swing"));
        assert!(page.contains("30.80%"));
        assert!(!page.contains("<script"));
    }

    #[test]
    fn the_miner_page_leaves_out_figures_it_cannot_estimate() {
        let view = MinerView {
            site: site(),
            now: 1_000,
            report: MinerResponse {
                address: "bchtest:qpayout".to_string(),
                address_type: "payout",
                anchor: "cd".repeat(32),
                anchor_height: 30,
                window: WindowSummary {
                    newest_height: Some(29),
                    oldest_height: Some(0),
                    share_count: 30,
                    weight: "300".to_string(),
                    weight_scale: 1,
                },
                share_count: 0,
                uncle_count: 0,
                weak_share_count: 0,
                weight: "0".to_string(),
                share_fraction: 0.0,
                payout_fraction: 0.0,
                payout_level: None,
                payout_level_satoshis: None,
                expected_payments_a_month: None,
                expected_income_a_month: None,
                monthly_swing: None,
                hashrate: None,
                recent_window: None,
                shares: Vec::new(),
            },
            hashrate: None,
            recent_window: None,
            workers: Vec::new(),
            paging: Paging { page: 1, pages: 1 },
        };

        let page = miner(&view).into_string();

        assert!(!page.contains("Expected income a month"));
        assert!(!page.contains("Monthly swing"));
        assert!(!page.contains("Weak shares"));
        assert!(!page.contains("badge-weak"));
    }

    /// A miner view with a carrying share, a weak credit row and an uncle,
    /// the rows the weak markup distinguishes.
    fn weak_miner_view() -> MinerView {
        let carrying = MinerShare {
            blockhash: "ab".repeat(32),
            height: 10,
            nephew: None,
            difficulty: "4".to_string(),
            weight: "10".to_string(),
            payout_address: "bchtest:qpayout".to_string(),
            weak_count: 2,
            weak_shares: 0,
        };
        // A weak credit names the carrying share as both its blockhash and
        // its nephew, which is how the row is told apart.
        let weak = MinerShare {
            blockhash: "ab".repeat(32),
            height: 10,
            nephew: Some("ab".repeat(32)),
            difficulty: "1".to_string(),
            weight: "3".to_string(),
            payout_address: "bchtest:qpayout".to_string(),
            weak_count: 0,
            weak_shares: 4,
        };
        let uncle = MinerShare {
            blockhash: "cd".repeat(32),
            height: 9,
            nephew: Some("ab".repeat(32)),
            difficulty: "4".to_string(),
            weight: "5".to_string(),
            payout_address: "bchtest:qpayout".to_string(),
            weak_count: 0,
            weak_shares: 0,
        };
        // A plain share with no weak fields: it must render as before.
        let plain = MinerShare {
            blockhash: "ef".repeat(32),
            height: 8,
            nephew: None,
            difficulty: "4".to_string(),
            weight: "7".to_string(),
            payout_address: "bchtest:qpayout".to_string(),
            weak_count: 0,
            weak_shares: 0,
        };
        MinerView {
            site: site(),
            now: 1_000,
            report: MinerResponse {
                address: "bchtest:qpayout".to_string(),
                address_type: "payout",
                anchor: "cd".repeat(32),
                anchor_height: 30,
                window: WindowSummary {
                    newest_height: Some(29),
                    oldest_height: Some(0),
                    share_count: 30,
                    weight: "300".to_string(),
                    weight_scale: 1,
                },
                share_count: 4,
                uncle_count: 1,
                weak_share_count: 4,
                weight: "25".to_string(),
                share_fraction: 0.1,
                payout_fraction: 0.2,
                payout_level: None,
                payout_level_satoshis: None,
                expected_payments_a_month: None,
                expected_income_a_month: None,
                monthly_swing: None,
                hashrate: None,
                recent_window: None,
                shares: vec![carrying, weak, uncle, plain],
            },
            hashrate: None,
            recent_window: None,
            workers: Vec::new(),
            paging: Paging { page: 1, pages: 1 },
        }
    }

    #[test]
    fn the_miner_page_reports_weak_shares_under_the_uncles_tile() {
        let page = miner(&weak_miner_view()).into_string();

        // The heading sits beside the values, not inside .v, so it keeps
        // the same .k style as "Uncles credited".
        assert!(page.contains(
            "<div class=\"k\">Uncles credited</div><div class=\"v\">1</div>\
             <div class=\"k\">Weak shares</div><small>2 carried, 4 credited</small>"
        ));
        assert!(page.contains("<span class=\"badge-weak\">2 weak</span>"));
    }

    #[test]
    fn the_miner_page_labels_weak_rows_and_keeps_uncle_rows() {
        let page = miner(&weak_miner_view()).into_string();

        // The weak credit relabels its Kind to "weak" and keeps the uncle
        // row class; a plain uncle stays "uncle".
        assert!(page.contains(">weak</td>"));
        assert!(page.contains(">uncle</td>"));
        assert!(page.contains(">share</td>"));
        assert_eq!(page.matches("class=\"uncle-row\"").count(), 2);
    }

    #[test]
    fn the_miner_page_leaves_the_uncles_tile_alone_without_weak_shares() {
        let mut view = weak_miner_view();
        view.report.weak_share_count = 0;
        for share in &mut view.report.shares {
            share.weak_count = 0;
            share.weak_shares = 0;
        }
        view.report.shares.truncate(1);
        let page = miner(&view).into_string();

        assert!(!page.contains("Weak shares"));
        assert!(!page.contains("carried"));
        assert!(page.contains("<div class=\"k\">Uncles credited</div><div class=\"v\">1</div>"));
    }
}
