// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Guards that keep the dashboard's styling in one place.
//!
//! `assets/` holds the only stylesheets in the repository: Pico,
//! CashDragon0's `dashboard.css` and `pages.css`. The node serves them for
//! the pages it renders here, and the Rust/WASM dashboard (`p2poolv2_web`)
//! has trunk bundle the very same files, so both dashboards look the same.
//! These tests fail as soon as the two could drift apart:
//!
//! - a `.css` file appears anywhere else in the repository;
//! - a class the node's pages render, or the WASM app's views name, has no
//!   selector in the three stylesheets and is not in [`UNSTYLED_CLASSES`];
//! - `dashboard.css` or `pages.css` has a selector for a class that no page of
//!   the node, no view of the app and no line of the landing page names any more;
//! - the WASM views style an element some other way: a computed `class=`,
//!   a `style` attribute or raw HTML;
//! - the WASM `index.html` links anything outside `assets/`, or carries a
//!   script or style of its own, or a stylesheet's `url()` would not
//!   resolve in the bundle;
//! - the WASM app formats a number, time or hash differently from the
//!   pages;
//! - the landing page (`website/index.html`) carries a script or style of
//!   its own, names a class with no selector, or links a local file that is
//!   neither one of the shared assets nor an SVG beside it (the donation QR
//!   codes), which the Pages workflow could not publish with it;
//! - the Pages workflow (`.github/workflows/docs.yml`) stops copying the
//!   assets, the SVGs and the book to where the landing page links them.
//!
//! The WASM views spell every class as a literal, `class="..."` or a
//! `class:name=` toggle, so a scan of their source finds them all; the
//! computed-class check keeps it that way.

use super::assets;
use super::chart::ChartBlock;
use super::history::Sample;
use super::miner_settings::Choices;
use super::pages::give_shares::tests::give_share_pages;
use super::pages::out_of_band::tests::{extra_fees, transaction_pages};
use super::pages::payments::PaidView;
use super::pages::{
    self, BlockView, BlocksView, FoundBlockRow, MinerRow, MinerView, MinersView, Overview, Paging,
    PeersView, ShareRow, ShareView, SharesView, Site, WorkerRow,
};
use super::reload::{Loading, Reload};
use crate::api::block_effort::EffortAverages;
use crate::api::endpoints::miner::{
    MinerResponse, MinerShare, PayoutRow, PayoutsResponse, WindowSummary,
};
use crate::api::endpoints::share::{BitcoinHeaderOutput, ShareLookupOutput, WeakShareOutput};
use crate::api::node_status::{Check, Finding, Level, NodeStatus, NodeWatch};
use crate::api::server::{AppConfig, MinerTerms};
use axum::http::{HeaderMap, Uri};
use bitcoin::hashes::Hash;
use bitcoin::{BlockHash, Txid};
use p2poolv2_chart::{NetworkBlocks, block_distribution};
use p2poolv2_lib::accounting::payout::payout_levels::level_amount;
use p2poolv2_lib::accounting::stats::worker::OnOldJobs;
use p2poolv2_lib::address::bch_share::BchShareNetwork;
use p2poolv2_lib::node::connection_tracker::{ConnectionDirection, PeerInfoResponse};
use p2poolv2_lib::node::trusted_share::{
    DeepSplitStage, DeepSplitStatus, ShareToCopy, SplitBranchTip,
};
use p2poolv2_lib::store::block_tx_metadata::{ChainMembership, Status};
use p2poolv2_lib::store::found_block::{EffortSnapshot, FoundBlock};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

/// The WASM app's formatting, compiled here to compare with the pages'.
#[allow(dead_code)]
#[path = "../../../../p2poolv2_web/src/format.rs"]
mod web_format;

/// The stylesheets, in the order both dashboards load them.
const STYLESHEETS: [&str; 3] = ["pico.min.css", "dashboard.css", "pages.css"];

/// Where the WASM app's `index.html` and the landing page find the shared
/// assets. The Pages workflow rewrites this prefix to `assets/` when it
/// copies the assets beside the landing page.
const WEB_ASSETS_HREF: &str = "../p2poolv2_api/src/api/dashboard/assets/";

/// Where the published site serves the mdBook documentation, relative to the
/// landing page.
const LANDING_DOCS_HREF: &str = "docs/";

/// Classes used without a selector of their own, and why that is fine.
const UNSTYLED_CLASSES: [(&str, &str); 1] = [(
    "chart",
    "names the hashrate chart's <figure>; pages.css styles it as `.chart-wrap figure`",
)];

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("p2poolv2_api sits in the workspace")
        .to_path_buf()
}

fn assets_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src")
        .join("api")
        .join("dashboard")
        .join("assets")
}

fn web_dir() -> PathBuf {
    workspace_root().join("p2poolv2_web")
}

fn website_dir() -> PathBuf {
    workspace_root().join("website")
}

/// The landing page's HTML.
fn landing_page() -> String {
    read(&website_dir().join("index.html"))
}

/// The `rel="stylesheet"` links of `html`, by file name, in order.
fn stylesheet_links(html: &str) -> Vec<&str> {
    html.split("<link")
        .skip(1)
        .filter(|tag| tag.contains("rel=\"stylesheet\""))
        .filter_map(|tag| attribute_values(tag, "href").into_iter().next())
        .map(|href| href.rsplit('/').next().unwrap_or(href))
        .collect()
}

/// The `on...="` event handler attributes in `html`, each a script.
fn event_handlers(html: &str) -> Vec<&str> {
    html.match_indices(" on")
        .map(|(index, _)| &html[index + 1..])
        .filter_map(|rest| {
            let name = identifier(rest);
            (name.len() > 2 && rest[name.len()..].starts_with("=\"")).then_some(name)
        })
        .collect()
}

/// Where a wallet link on the landing page points: a Bitcoin Cash mainnet
/// payment URI, which a wallet opens, not a file.
const LANDING_WALLET_SCHEME: &str = "bitcoincash:";

/// Whether the landing page may link `link`: an anchor on the page, an
/// `https` URL, a Bitcoin Cash wallet link, the published docs, a shared
/// asset that exists, or an SVG beside the page (the donation QR codes),
/// which the Pages workflow copies with it.
fn is_publishable_landing_link(link: &str, ids: &BTreeSet<&str>) -> bool {
    if let Some(id) = link.strip_prefix('#') {
        return ids.contains(id);
    }
    if link.starts_with("https://")
        || link.starts_with(LANDING_WALLET_SCHEME)
        || link == LANDING_DOCS_HREF
    {
        return true;
    }
    if let Some(name) = link.strip_prefix(WEB_ASSETS_HREF) {
        return assets_dir().join(name).is_file();
    }
    link.ends_with(".svg") && !link.contains(['/', '\\', ':']) && website_dir().join(link).is_file()
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

/// `css` without its comments.
fn without_comments(css: &str) -> String {
    let mut kept = String::with_capacity(css.len());
    let mut rest = css;
    while let Some(start) = rest.find("/*") {
        kept.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        rest = after.find("*/").map_or("", |end| &after[end + 2..]);
    }
    kept.push_str(rest);
    kept
}

/// The leading `[A-Za-z0-9_-]` run of `text`.
fn identifier(text: &str) -> &str {
    let end = text
        .find(|character: char| {
            !(character.is_ascii_alphanumeric() || character == '-' || character == '_')
        })
        .unwrap_or(text.len());
    &text[..end]
}

/// The `.name` parts of a selector. A part starting with a digit is a
/// number in a media query, not a class.
fn classes_in_selector(selector: &str) -> impl Iterator<Item = String> + '_ {
    selector
        .split('.')
        .skip(1)
        .map(identifier)
        .filter(|name| {
            name.chars()
                .next()
                .is_some_and(|first| first.is_ascii_alphabetic() || first == '-' || first == '_')
        })
        .map(str::to_string)
}

/// Every class a selector in `css` names. Selectors are the text before a
/// `{`; declarations end at `;` or `}`, so values such as `0.5rem` or
/// `url(ubuntu-400.woff2)` are never read as classes.
fn selector_classes(css: &str) -> BTreeSet<String> {
    let mut classes = BTreeSet::new();
    let mut prelude = String::new();
    for character in without_comments(css).chars() {
        match character {
            '{' => {
                classes.extend(classes_in_selector(&prelude));
                prelude.clear();
            }
            ';' | '}' => prelude.clear(),
            other => prelude.push(other),
        }
    }
    classes
}

/// Every class the three stylesheets have a selector for.
fn styled_classes() -> BTreeSet<String> {
    STYLESHEETS
        .iter()
        .flat_map(|name| selector_classes(&read(&assets_dir().join(name))))
        .collect()
}

/// The values of every `attribute="..."` in `text`.
fn attribute_values<'a>(text: &'a str, attribute: &str) -> Vec<&'a str> {
    let opening = format!("{attribute}=\"");
    text.split(opening.as_str())
        .skip(1)
        .filter_map(|rest| rest.find('"').map(|end| &rest[..end]))
        .collect()
}

/// Every class in the `class` attributes of rendered HTML. Also finds the
/// literal `class="..."` of a Leptos `view!`.
fn class_attribute_names(html: &str) -> BTreeSet<String> {
    attribute_values(html, "class")
        .into_iter()
        .flat_map(str::split_whitespace)
        .map(str::to_string)
        .collect()
}

/// The classes of every Leptos `class:name=` toggle in `source`.
fn class_toggles(source: &str) -> BTreeSet<String> {
    source
        .split("class:")
        .skip(1)
        .filter_map(|rest| {
            let name = identifier(rest);
            (!name.is_empty() && rest[name.len()..].starts_with('=')).then(|| name.to_string())
        })
        .collect()
}

/// Every `.rs` file under `directory`, with its text.
fn rust_sources(directory: &Path) -> Vec<(PathBuf, String)> {
    let mut sources = Vec::with_capacity(16);
    let entries =
        fs::read_dir(directory).unwrap_or_else(|error| panic!("{}: {error}", directory.display()));
    for entry in entries.map(|entry| entry.expect("a readable directory entry")) {
        let path = entry.path();
        if path.is_dir() {
            sources.extend(rust_sources(&path));
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            let text = read(&path);
            sources.push((path, text));
        }
    }
    sources
}

/// The WASM app's sources.
fn web_sources() -> Vec<(PathBuf, String)> {
    rust_sources(&web_dir().join("src"))
}

/// Every class the WASM app's views name.
fn web_classes() -> BTreeSet<String> {
    web_sources()
        .iter()
        .flat_map(|(_, source)| {
            class_attribute_names(source)
                .into_iter()
                .chain(class_toggles(source))
        })
        .collect()
}

/// Whether a directory is outside the repository's own files: version
/// control and tool state, build output (`target`, trunk's `dist`, which
/// holds the bundled copies of `assets/`), vendored crates and the npm
/// packages of `tools/`.
fn is_outside_the_sources(directory: &Path, root: &Path) -> bool {
    let name = directory
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    name.starts_with('.')
        || name == "target"
        || name == "vendor"
        || (name == "node_modules" && directory.starts_with(root.join("tools")))
        || directory == root.join("p2poolv2_web").join("dist")
        || directory == root.join("p2poolv2_web").join("dist-dev")
}

/// Every `.css` file under `directory` that is not one of the shared assets.
fn stray_stylesheets(directory: &Path, root: &Path) -> Vec<PathBuf> {
    let mut stray = Vec::new();
    let entries =
        fs::read_dir(directory).unwrap_or_else(|error| panic!("{}: {error}", directory.display()));
    for entry in entries.map(|entry| entry.expect("a readable directory entry")) {
        let path = entry.path();
        let file_type = entry.file_type().expect("a file type");
        if file_type.is_dir() && !is_outside_the_sources(&path, root) {
            stray.extend(stray_stylesheets(&path, root));
        } else if file_type.is_file()
            && path.extension().is_some_and(|extension| extension == "css")
            && path.parent() != Some(assets_dir().as_path())
        {
            stray.push(path);
        }
    }
    stray
}

/// Snippets of `source` where a `class=` takes something other than a
/// literal, which the class scan could not see.
fn computed_classes(source: &str) -> Vec<String> {
    source
        .match_indices("class=")
        .filter(|(index, _)| !source[index + "class=".len()..].starts_with('"'))
        .map(|(index, _)| source[index..].chars().take(40).collect())
        .collect()
}

/// The files the WASM `index.html` links, as written there.
fn index_links(index: &str) -> Vec<&str> {
    attribute_values(index, "href")
        .into_iter()
        .chain(attribute_values(index, "src"))
        .collect()
}

/// The `data-trunk` links of `index.html` with `rel`, by file name, in order.
fn trunk_links<'a>(index: &'a str, rel: &str) -> Vec<&'a str> {
    let marker = format!("rel=\"{rel}\"");
    index
        .split("<link")
        .skip(1)
        .filter(|tag| tag.contains("data-trunk") && tag.contains(&marker))
        .filter_map(|tag| attribute_values(tag, "href").into_iter().next())
        .map(|href| href.rsplit('/').next().unwrap_or(href))
        .collect()
}

/// The relative files the stylesheets' `url()`s load; `data:` URLs need no
/// file.
fn stylesheet_urls() -> BTreeSet<String> {
    STYLESHEETS
        .iter()
        .flat_map(|name| {
            without_comments(&read(&assets_dir().join(name)))
                .split("url(")
                .skip(1)
                .filter_map(|rest| rest.find(')').map(|end| rest[..end].to_string()))
                .collect::<Vec<_>>()
        })
        .map(|url| {
            url.trim()
                .trim_matches(|quote| quote == '"' || quote == '\'')
                .to_string()
        })
        .filter(|url| !url.starts_with("data:"))
        .collect()
}

fn site() -> Site {
    Site {
        network: "Bitcoin Cash chipnet".to_string(),
        badge: "chipnet".to_string(),
        auth: true,
        sv2_port: Some(3336),
        connects_wallets: true,
        ..Site::default()
    }
}

/// The site of a node whose operator set who owns the shares mined there.
fn site_with_share_owner() -> Site {
    Site {
        miner_terms: MinerTerms {
            share_owner: Some("tp2pool:qowner".to_string()),
            ..MinerTerms::default()
        },
        ..site()
    }
}

/// Found in the last minute, as `now` is 1,000 on the pages: a new one lights up.
fn found_block() -> FoundBlockRow {
    FoundBlockRow {
        height: 100,
        block_hash: BlockHash::all_zeros(),
        share_hash: BlockHash::all_zeros(),
        time: 950,
        payout_address: "bchtest:qpayout".to_string(),
        effort: Some(EffortSnapshot {
            work: 900_000.0,
            network_difficulty: Some(600_000.0),
        }),
    }
}

/// A block as the page of a miner lists it, with what it paid.
fn paying_block() -> FoundBlock {
    FoundBlock {
        bitcoin_height: 100,
        bitcoin_blockhash: BlockHash::all_zeros(),
        share_blockhash: BlockHash::all_zeros(),
        bitcoin_time: 900,
        miner_bitcoin_address: "miner".to_string(),
        effort: None,
    }
}

fn effort_averages() -> EffortAverages {
    EffortAverages {
        newest_10: Some(1.5),
        newest_50: None,
        newest_100: Some(1.2),
        all: Some(1.1),
    }
}

fn worker(active: bool) -> WorkerRow {
    WorkerRow {
        name: "<worker>".to_string(),
        active,
        accepted_work: 10,
        best_share: 5,
        last_share_at: 900,
        hashrate: None,
        on_old_jobs: (!active).then_some(OnOldJobs {
            since: 700,
            coinbase_size: Some(6_255),
        }),
    }
}

fn share_row(is_uncle: bool) -> ShareRow {
    ShareRow {
        height: Some(1),
        blockhash: "ab".repeat(32),
        time: 900,
        payout_address: "bchtest:qpayout".to_string(),
        share_address: "tp2pool:qowner".to_string(),
        difficulty: (!is_uncle).then_some(4.0),
        is_uncle,
        is_block: true,
        // One weak share on the share row, none on the uncle: an uncle
        // never carries weak shares, and the badge must show only on the
        // carrier the guard renders.
        weak_count: if is_uncle { 0 } else { 1 },
    }
}

fn peers() -> Vec<PeerInfoResponse> {
    // Two peers: one with every observation in, one straight after its
    // connection opened (no IP, version or ping yet).
    vec![
        PeerInfoResponse {
            peer_id: "12D3KooWExample".to_string(),
            ip: Some("127.0.0.1".to_string()),
            address: "/ip4/127.0.0.1/tcp/6884".to_string(),
            direction: ConnectionDirection::Inbound,
            connected_secs: 1_337,
            version: Some("p2poolv2/<version>".to_string()),
            latency_ms: Some(0.914),
        },
        PeerInfoResponse {
            peer_id: "12D3KooWOther".to_string(),
            ip: None,
            address: "/ip6/2001:db8::1/tcp/6884".to_string(),
            direction: ConnectionDirection::Outbound,
            connected_secs: 0,
            version: None,
            latency_ms: None,
        },
    ]
}

fn overview(
    samples: Vec<Sample>,
    shares: Vec<ShareRow>,
    blocks: Vec<FoundBlockRow>,
    chart_key: &'static str,
) -> String {
    let chart_blocks: Vec<ChartBlock> = blocks
        .iter()
        .map(|block| ChartBlock {
            height: block.height,
            time: block.time,
        })
        .collect();
    pages::overview(&Overview {
        site: site(),
        now: 1_000,
        node_status: node_status(),
        extra_fees: Some(extra_fees()),
        tip_height: (!shares.is_empty()).then_some(30),
        pool_hashrate: Some(1e12),
        local_hashrate: Some(1e9),
        network_hashrate: Some(1e15),
        network_difficulty: Some(1e5),
        share_difficulty: Some(73.0),
        work_since_last_block: Some(8.3e4),
        miners_online: 1,
        workers_online: 1,
        accepted_shares_total: 10,
        rejected_shares_total: 3,
        samples,
        blocks_found: Some(blocks.len()),
        effort_averages: effort_averages(),
        shares,
        payouts: Some(payouts(None)),
        peers: peers(),
        auto: pages::Auto::from_query((chart_key == "blocks").then_some("off")),
        loading: Loading::renewing(
            chart_key != "blocks",
            &Uri::from_static("/dashboard"),
            &HeaderMap::new(),
        ),
        window: pages::ChartWindow::from_query(None, None, 0),
        pool_on: true,
        node_on: false,
        network_on: false,
        blocks_on: true,
        chart_blocks,
        block_finders: (!blocks.is_empty()).then(|| {
            block_distribution(
                [(Some("P2Poolv2 | <finder> | BCHN 29.0.0"), 1)],
                NetworkBlocks::Counted(6),
            )
        }),
        chart_key,
        height_on: true,
        dmin_on: true,
        dmax_on: true,
        uncles_on: true,
        weak_on: true,
        miners_on: false,
        workers_on: false,
        share_series: Vec::new(),
        blocks,
        share_to_copy: Some(ShareToCopy {
            height: 73_044,
            hash: "5129d1c56ca9a3364d829a6f6dc9596beef894c0b79ae4077ece6b09cdd704ff".to_string(),
            time: Some(1_798_284_596),
            depth_below_tip: 8_640,
            value: "73044:5129d1c56ca9a3364d829a6f6dc9596beef894c0b79ae4077ece6b09cdd704ff"
                .to_string(),
            config_line:
                "trusted_share = \"73044:5129d1c56ca9a3364d829a6f6dc9596beef894c0b79ae4077ece6b09cdd704ff\""
                    .to_string(),
        }),
    })
    .into_string()
}

/// One page of three with two payees, one of them never drawn.
fn payouts(coinbase_value: Option<u64>) -> PayoutsResponse {
    let payee = |payout_level: Option<u8>| PayoutRow {
        address: "bchtest:qpayout".to_string(),
        weight: "7200".to_string(),
        payout_fraction: 0.5,
        payout_level,
        payout_level_satoshis: payout_level.map(level_amount),
        expected_payout_satoshis: coinbase_value.map(|value| value as f64 / 2.0),
        expected_income_a_month: coinbase_value.map(|value| value as f64 * 7.0),
    };
    PayoutsResponse {
        anchor: "00".repeat(32),
        anchor_height: 200,
        window: WindowSummary {
            newest_height: Some(100),
            oldest_height: Some(1),
            share_count: 100,
            weight: "14400".to_string(),
            weight_scale: 1,
        },
        coinbase_value,
        total: 60,
        page: 2,
        pages: 3,
        page_size: 25,
        payees: vec![payee(Some(5)), payee(None)],
    }
}

/// How a page is told to load again after `seconds`.
fn look_again(seconds: u32) -> Reload {
    Reload::in_place(seconds, &Uri::from_static("/dashboard"), &HeaderMap::new())
}

/// A status with a check at each level, one of them syncing.
fn node_status() -> NodeStatus {
    let app_config = AppConfig {
        network: bitcoin::Network::Testnet4,
        cash_network: Some(BchShareNetwork::Chipnet),
        cors_allowed: false,
    };
    let mut status = NodeWatch::default().status(&app_config, true, None);
    status.checks = vec![
        Check {
            name: "bitcoin_node",
            label: "BCH node",
            finding: Finding {
                level: Level::Notice,
                value: "Syncing, 25.0%".to_string(),
                detail: "block 1 of 4".to_string(),
                message: Some("Miners wait.".to_string()),
                progress: Some(0.25),
            },
        },
        Check {
            name: "peers",
            label: "P2Pool peers",
            finding: Finding {
                level: Level::Urgent,
                value: "None".to_string(),
                detail: String::new(),
                message: Some("Nobody is connected.".to_string()),
                progress: None,
            },
        },
        Check {
            name: "mining",
            label: "Mining",
            finding: Finding {
                level: Level::Good,
                value: "Ready".to_string(),
                detail: "for block 5".to_string(),
                message: None,
                progress: None,
            },
        },
    ];
    status
}

fn miner_report(shares: Vec<MinerShare>) -> MinerResponse {
    MinerResponse {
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
        share_count: shares.len(),
        uncle_count: 1,
        weak_share_count: 0,
        weight: "20".to_string(),
        share_fraction: 0.1,
        payout_fraction: 0.2,
        coinbase_value: Some(312_500_000),
        payout_level: Some(5),
        payout_level_satoshis: Some(17_472),
        paid_by_draw: false,
        expected_payments_a_month: Some(4.5),
        expected_income_a_month: Some(78_624.0),
        monthly_swing: Some(0.25),
        hashrate: None,
        recent_window: None,
        shares,
    }
}

fn miner_share(nephew: Option<String>) -> MinerShare {
    // Only the share row can carry weak shares; an uncle never does.
    let carries_weak = nephew.is_none();
    MinerShare {
        blockhash: "ef".repeat(32),
        height: 3,
        nephew,
        difficulty: "4".to_string(),
        weight: "10".to_string(),
        payout_fraction: 0.01,
        payout_address: "bchtest:qpayout".to_string(),
        weak_count: u16::from(carries_weak),
        weak_shares: 0,
    }
}

fn share_output(uncles: Vec<String>) -> ShareLookupOutput {
    ShareLookupOutput {
        blockhash: "ab".repeat(32),
        height: Some(1),
        validation_status: Status::BlockValid.to_string(),
        chain: ChainMembership::Confirmed.to_string(),
        parent: "00".repeat(32),
        uncles,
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
        weak_count: 0,
        weak_asking: 0,
        weak_ratio: 1024,
        weak_root: "00".repeat(32),
        weak_shares: Vec::new(),
        weak_summary: None,
    }
}

/// A share that carries one weak share whose body the store still holds.
fn carrying_share_output() -> ShareLookupOutput {
    ShareLookupOutput {
        weak_count: 1,
        weak_ratio: 262_144,
        weak_shares: vec![WeakShareOutput {
            pow_hash: "0000000004e6a35194dc99afa9fd7bdc1c89ff823a3fe98ac2bc3af046e65ca4"
                .to_string(),
            miner_bitcoin_address: "bchtest:qpayout".to_string(),
            miner_address: "tp2pool:qowner".to_string(),
            time: "2026-10-22 00:00:00 UTC".to_string(),
            bits: "0x1c0448d7".to_string(),
        }],
        ..share_output(Vec::new())
    }
}

/// A share that carried weak shares whose bodies pruning has removed: only
/// the count is left to show.
fn pruned_share_output() -> ShareLookupOutput {
    ShareLookupOutput {
        weak_count: 2,
        weak_ratio: 262_144,
        ..share_output(Vec::new())
    }
}

/// Every page the node renders, each in its full and its empty state.
fn every_page() -> String {
    let samples = vec![
        Sample {
            time: 60,
            pool: Some(1e12),
            local: Some(1e9),
            network: Some(1e15),
            miners: Some(1),
            workers: Some(1),
        },
        Sample {
            time: 120,
            pool: Some(2e12),
            local: Some(2e9),
            network: Some(1e15),
            miners: Some(1),
            workers: Some(1),
        },
    ];
    let miners = vec![
        MinerRow {
            address: "<miner>".to_string(),
            workers: vec![worker(true), worker(false)],
            accepted_work: 10,
            best_share: 5,
            last_share_at: 900,
            payout_fraction: Some(0.2),
            hashrate: Some(7.59e6),
        },
        MinerRow {
            address: "bchtest:qother".to_string(),
            workers: Vec::new(),
            accepted_work: 0,
            best_share: 0,
            last_share_at: 0,
            payout_fraction: None,
            hashrate: None,
        },
    ];
    [
        overview(
            samples,
            vec![share_row(false), share_row(true)],
            vec![found_block()],
            "hashrate",
        ),
        overview(Vec::new(), Vec::new(), Vec::new(), "hashrate"),
        overview(Vec::new(), Vec::new(), Vec::new(), "sharechain"),
        overview(Vec::new(), Vec::new(), vec![found_block()], "blocks"),
        overview(Vec::new(), Vec::new(), Vec::new(), "blocks"),
        pages::shares(&SharesView {
            site: site(),
            now: 1_000,
            tip_height: Some(30),
            shares: vec![share_row(false), share_row(true)],
            paging: Paging { page: 2, pages: 3 },
            loading: Loading::default(),
        })
        .into_string(),
        pages::shares(&SharesView {
            site: site(),
            now: 1_000,
            tip_height: None,
            shares: Vec::new(),
            paging: Paging { page: 1, pages: 1 },
            loading: Loading::default(),
        })
        .into_string(),
        pages::blocks(&BlocksView {
            site: site(),
            now: 1_000,
            blocks_found: 30,
            blocks: vec![found_block()],
            effort_averages: effort_averages(),
            paging: Paging { page: 2, pages: 3 },
            loading: Loading::default(),
        })
        .into_string(),
        pages::blocks(&BlocksView {
            site: site(),
            now: 1_000,
            blocks_found: 0,
            blocks: Vec::new(),
            effort_averages: EffortAverages::default(),
            paging: Paging { page: 1, pages: 1 },
            loading: Loading::default(),
        })
        .into_string(),
        pages::block(&BlockView {
            site: site(),
            now: 1_000,
            block: found_block(),
            lost_race: false,
            coinbase_tag: Some("<tag>".to_string()),
            paid: Some(PaidView {
                coinbase_txid: Txid::all_zeros(),
                total: 312_500_000,
                payees: 26,
                through_tree: 1,
                lacks_tree: true,
                rows: vec![("bchtest:qpayout".to_string(), 312_000_000)],
                paging: Paging { page: 1, pages: 2 },
            }),
        })
        .into_string(),
        pages::block(&BlockView {
            site: site(),
            now: 1_000,
            block: found_block(),
            lost_race: false,
            coinbase_tag: None,
            paid: None,
        })
        .into_string(),
        pages::miners(&MinersView {
            site: site(),
            now: 1_000,
            miners,
            paging: Paging { page: 1, pages: 2 },
        })
        .into_string(),
        pages::miners(&MinersView {
            site: site(),
            now: 1_000,
            miners: Vec::new(),
            paging: Paging { page: 1, pages: 1 },
        })
        .into_string(),
        pages::miner(&MinerView {
            site: site(),
            now: 1_000,
            report: miner_report(vec![miner_share(None), miner_share(Some("aa".repeat(32)))]),
            is_old: false,
            hashrate: Some(1e9),
            recent_window: Some((500, 600)),
            workers: vec![worker(true)],
            received: vec![
                (paying_block(), Some(312_000_000)),
                (paying_block(), Some(0)),
                (paying_block(), None),
            ],
            paging: Paging { page: 1, pages: 1 },
            loading: Loading::default(),
        })
        .into_string(),
        pages::miner(&MinerView {
            site: site(),
            now: 1_000,
            report: miner_report(Vec::new()),
            is_old: false,
            hashrate: None,
            recent_window: None,
            workers: Vec::new(),
            received: Vec::new(),
            paging: Paging { page: 1, pages: 1 },
            loading: Loading::default(),
        })
        .into_string(),
        pages::payouts::payouts(
            &site(),
            &payouts(Some(312_500_000)),
            true,
            &Loading::default(),
        )
        .into_string(),
        pages::share(&ShareView {
            site: site(),
            share: share_output(vec!["aa".repeat(32)]),
            is_block: true,
            nephew: None,
        })
        .into_string(),
        pages::share(&ShareView {
            site: site(),
            share: share_output(Vec::new()),
            is_block: false,
            nephew: Some("cd".repeat(32)),
        })
        .into_string(),
        pages::share(&ShareView {
            site: site(),
            share: carrying_share_output(),
            is_block: false,
            nephew: None,
        })
        .into_string(),
        pages::share(&ShareView {
            site: site(),
            share: pruned_share_output(),
            is_block: false,
            nephew: None,
        })
        .into_string(),
        transaction_pages().concat(),
        give_share_pages().concat(),
        pages::help(&site(), "pool.example.org", None).into_string(),
        pages::help(&site_with_share_owner(), "pool.example.org", None).into_string(),
        pages::help_with_settings(
            &site(),
            &Loading::default(),
            "pool.example.org",
            None,
            &Choices {
                share_owner: "bchtest:qr7fzmep8g7h7ymfxy74lgc0v950j3r295pdnvy3hr".to_string(),
                payout: "mistyped".to_string(),
                ..Choices::default()
            },
        )
        .into_string(),
        pages::trusted_share_banner(
            None,
            Some(&DeepSplitStatus {
                stage: DeepSplitStage::Stopped,
                split_height: 100,
                split_hash: "aa".repeat(32),
                branches: [
                    SplitBranchTip {
                        hash: "bb".repeat(32),
                        height: 200,
                        work: "1000".to_string(),
                        work_since_split: "600".to_string(),
                        time: Some(1_798_284_596),
                        on_this_node: true,
                    },
                    SplitBranchTip {
                        hash: "cc".repeat(32),
                        height: 195,
                        work: "900".to_string(),
                        work_since_split: "500".to_string(),
                        time: Some(1_798_284_500),
                        on_this_node: false,
                    },
                ],
                message: "Deep split stopped mining.".to_string(),
            }),
        )
        .unwrap()
        .into_string(),
        pages::trusted_share_banner(
            None,
            Some(&DeepSplitStatus {
                stage: DeepSplitStage::Refused,
                split_height: 100,
                split_hash: "aa".repeat(32),
                branches: [
                    SplitBranchTip {
                        hash: "bb".repeat(32),
                        height: 200,
                        work: "1000".to_string(),
                        work_since_split: "600".to_string(),
                        time: Some(1_798_284_596),
                        on_this_node: true,
                    },
                    SplitBranchTip {
                        hash: "cc".repeat(32),
                        height: 210,
                        work: "1100".to_string(),
                        work_since_split: "700".to_string(),
                        time: Some(1_798_284_650),
                        on_this_node: false,
                    },
                ],
                message: "Deep fork refused.".to_string(),
            }),
        )
        .unwrap()
        .into_string(),
        pages::peers(&PeersView {
            site: site(),
            peers: peers(),
            loading: Loading::default(),
        })
        .into_string(),
        pages::search(&site()).into_string(),
        pages::signin(&site()).into_string(),
        pages::error(&site(), "<message>", &Loading::default()).into_string(),
        pages::node_status::starting(&site(), &node_status(), look_again(5)).into_string(),
    ]
    .concat()
}

/// The classes of `used` that have no selector and are not allowed to.
fn unstyled(used: &BTreeSet<String>) -> Vec<String> {
    let styled = styled_classes();
    used.iter()
        .filter(|class| !styled.contains(*class))
        .filter(|class| !UNSTYLED_CLASSES.iter().any(|(name, _)| name == class))
        .cloned()
        .collect()
}

#[test]
fn no_stylesheet_lives_outside_the_shared_assets() {
    let root = workspace_root();
    let stray = stray_stylesheets(&root, &root);
    assert!(
        stray.is_empty(),
        "stylesheets outside {}: {stray:?}; put the rules in pages.css",
        assets_dir().display()
    );
}

#[test]
fn the_shared_stylesheets_exist() {
    let styled = styled_classes();
    assert!(styled.contains("kpi-card"));
    assert!(styled.contains("header-search"));
    assert!(styled.contains("container"));
}

#[test]
fn the_blocks_donut_centres_whether_or_not_the_nest_ring_draws() {
    let css = without_comments(&read(&assets_dir().join("pages.css")));
    assert!(
        css.contains(
            ".chart-wrap.donut-row > .chart:first-child {\n  \
             width: calc(100cqw - 120px);\n  margin-inline: auto;\n}"
        ),
        "pages.css must centre the Blocks donut, so a window with no find puts the \
         plain donut where the nested one was"
    );
}

/// The chart's strips are the children 2 to 81 of its figure, as the zone
/// numbers of its marks count them, and the stylesheet places them by that.
#[test]
fn the_stylesheet_places_every_strip_of_the_chart() {
    let css = read(&assets_dir().join("pages.css"));
    assert_eq!(css.matches("{ --strip: ").count(), 80);
    assert!(css.contains(".chart-hit:nth-child(2) { --strip: 0; }"));
    assert!(css.contains(".chart-hit:nth-child(81) { --strip: 79; }"));
    let page = every_page();
    assert!(page.contains("data-zone=\"2\"") && page.contains("data-zone=\"81\""));
    assert!(!page.contains("data-zone=\"1\"") && !page.contains("data-zone=\"82\""));
}

/// A strip lights up its marks with a rule that looks forward, so they come
/// after it, in both dashboards. A rule for each strip that looks back through
/// `:has()` makes Firefox stand still for seconds when it paints a page it is
/// still reading.
#[test]
fn a_strip_of_the_chart_reaches_its_marks_without_looking_back() {
    let web_chart = read(&web_dir().join("src/chart.rs"));
    let strips_and_marks: Vec<&str> = attribute_values(&web_chart, "class")
        .into_iter()
        .filter(|class| matches!(*class, "chart-hit" | "chart-marks"))
        .collect();
    assert_eq!(
        strips_and_marks,
        ["chart-hit", "chart-marks", "chart-hit", "chart-marks"]
    );
    let css = read(&assets_dir().join("pages.css"));
    assert_eq!(css.matches(":hover ~ svg .tracer[data-zone=").count(), 80);
    assert_eq!(css.matches(":hover ~ svg .cube[data-zone~=").count(), 80);
    assert!(!css.contains(":has(.chart-hit"));
}

/// An address may break anywhere, so that a long one fits its box. One that a
/// table shortens is shortened to fit, and stays on its line.
#[test]
fn a_shortened_address_in_a_table_never_breaks() {
    let css = read(&assets_dir().join("pages.css"));
    assert!(css.contains(
        ".stacked :is(.addr, .ago, .badge-block, .badge-weak, .short-hash) {\n  white-space: nowrap;\n}"
    ));
}

/// A list without its narrow form hides its last columns on a phone. Two are
/// narrow as they are: the uncles of a share and the least fees.
#[test]
fn every_list_has_a_narrow_form() {
    let html = every_page();
    let first_columns: BTreeSet<&str> = html
        .split("<table class=\"table\">")
        .skip(1)
        .filter_map(|table| table.split("<th>").nth(1)?.split('<').next())
        .collect();
    assert_eq!(first_columns, BTreeSet::from(["Size", "Uncle"]));
    let miners_grids: BTreeSet<&str> = attribute_values(&html, "class")
        .into_iter()
        .filter(|classes| classes.contains("miners-grid"))
        .collect();
    assert_eq!(
        miners_grids,
        BTreeSet::from([
            "grid-table miners-grid hashrate-col stacked",
            "grid-table miners-grid stacked"
        ])
    );
}

/// In the narrow form the heads of the columns are out of sight.
#[test]
fn a_miner_and_a_worker_name_their_figures() {
    let html = every_page();
    assert!(html.contains(concat!(
        "<span data-label=\"Workers\">1 / 2 ",
        "<span class=\"badge-warn\">old job</span></span>",
        "<span data-label=\"Hashrate\">7.59 MH/s</span>",
        "<span data-label=\"Work\">10.0</span>",
        "<span data-label=\"Window\">20.00%</span>",
        "<span data-label=\"Best\">5.00</span>",
        "<span data-label=\"Seen\""
    )));
    assert!(html.contains(concat!(
        "<span>online</span>",
        "<span data-label=\"Work\">10.0</span>",
        "<span></span>",
        "<span data-label=\"Best\">5.00</span>",
        "<span data-label=\"Seen\""
    )));
}

/// A screen reader reads a heading and the note in it as one text.
#[test]
fn every_heading_stands_apart_from_its_note() {
    let page = every_page();
    assert!(page.contains("Blocks <span class=\"panel-note\">"));
    assert_eq!(
        page.matches("<span class=\"panel-note\">").count(),
        page.matches(" <span class=\"panel-note\">").count()
    );
}

/// A screen reader's user goes from heading to heading, and takes a level left
/// out for a part of the page they missed.
#[test]
fn no_page_leaves_out_a_level_of_headings() {
    let page = every_page();
    let levels: Vec<u32> = page
        .split("<h")
        .filter_map(|heading| heading.chars().next()?.to_digit(10))
        .collect();
    assert_eq!(levels.first(), Some(&1));
    assert!(levels.windows(2).all(|pair| pair[1] <= pair[0] + 1));
}

#[test]
fn the_chart_empty_note_holds_the_svg_figure_height() {
    let css = without_comments(&read(&assets_dir().join("pages.css")));
    assert!(
        css.contains(
            ".chart-wrap p.empty {\n  color: var(--pico-muted-color);\n  \
             text-align: center;\n  display: grid;\n  place-items: center;\n  \
             aspect-ratio: 3 / 1;\n  padding: 0 1rem;\n  font-size: 0.85rem;\n  \
             margin: 0;\n}"
        ),
        "pages.css must give an empty chart note the SVG figure's 3:1 height, \
         so collecting and hidden-series states keep the card size"
    );
}

/// On a phone the chart's time range buttons go to a line of their own
/// instead of running off the card.
#[test]
fn the_chart_heading_wraps_on_a_narrow_screen() {
    let css = without_comments(&read(&assets_dir().join("pages.css")));
    assert!(
        css.contains(
            ".panel h2.hashrate-head {\n  display: flex;\n  align-items: center;\n  \
             flex-wrap: wrap;"
        ),
        "pages.css must let the chart heading wrap where its buttons do not fit"
    );
    assert!(
        css.contains(".panel h2.hashrate-head .range-group {\n  margin-left: auto;\n}"),
        "pages.css must not hold the range buttons at a width a phone does not have"
    );
}

#[test]
fn the_blocks_note_holds_its_height_before_data_arrives() {
    let css = without_comments(&read(&assets_dir().join("pages.css")));
    assert!(
        css.contains(".donut-note:empty {\n  height: 40px;\n  padding-top: 0;\n}"),
        "pages.css must reserve the Blocks method note's 40px while it is empty, \
         so the collecting state matches the other tabs' card height"
    );
    assert!(
        css.contains("  min-height: 40px;\n  box-sizing: border-box;\n  display: flex;\n  align-items: flex-end;"),
        "pages.css must hold the Blocks method note at 40px for one or two lines, \
         so the chart card keeps its height, and let it grow on a phone instead \
         of cutting the text off"
    );
}

#[test]
fn the_empty_toggle_row_holds_the_series_chip_height() {
    let css = without_comments(&read(&assets_dir().join("pages.css")));
    assert!(
        css.contains("box-sizing: border-box;\n  min-height: calc(1.348rem + 2px);"),
        "pages.css must hold the empty Blocks toggle row to the chip row's height, \
         so switching to the Blocks tab never shrinks the chart card"
    );
}

#[test]
fn every_class_the_pages_render_has_a_selector() {
    let used = class_attribute_names(&every_page());
    assert!(used.contains("kpi-card") && used.contains("grid-row") && used.contains("line"));
    assert_eq!(unstyled(&used), Vec::<String>::new());
}

#[test]
fn the_pages_style_only_through_the_stylesheets() {
    let html = every_page();
    assert!(!html.contains("<style"));
    assert!(!html.contains(" style="));
    assert!(!html.contains("<script"));
}

/// Whether each `element` of `html` has its closing tag.
fn closes_every(html: &str, element: &str) -> bool {
    let opened = html.matches(&format!("<{element} ")).count();
    let closed = html.matches(&format!("</{element}>")).count();
    opened == closed
}

/// Browsers put whatever follows an open SVG shape inside it, where nothing
/// is drawn. maud leaves `path;` open; `path {}` closes it.
#[test]
fn the_pages_close_every_svg_shape() {
    let html = every_page();
    assert!(closes_every(&html, "path"));
    assert!(closes_every(&html, "polyline"));
    assert!(closes_every(&html, "line"));
    assert!(closes_every(&html, "rect"));
    assert!(closes_every(&html, "circle"));
    assert!(closes_every(&html, "text"));
}

/// The elements at which a browser ends an open paragraph, as far as the
/// pages use them.
const BLOCKS: [&str; 19] = [
    "details", "div", "dl", "fieldset", "figure", "footer", "form", "h1", "h2", "h3", "header",
    "main", "nav", "ol", "p", "pre", "section", "table", "ul",
];

/// The blocks that begin inside a paragraph of `html`.
fn blocks_in_paragraphs(html: &str) -> Vec<&str> {
    let mut is_in_paragraph = false;
    html.split('<')
        .filter_map(|tag| {
            let name = identifier(tag);
            let is_block = BLOCKS.contains(&name);
            let is_misplaced = is_in_paragraph && is_block;
            is_in_paragraph =
                name == "p" || (is_in_paragraph && !is_block && !tag.starts_with("/p>"));
            is_misplaced.then_some(name)
        })
        .collect()
}

/// What was to follow such a block inside the paragraph falls out of its
/// place.
#[test]
fn no_paragraph_of_the_pages_holds_a_block() {
    assert_eq!(blocks_in_paragraphs(&every_page()), Vec::<&str>::new());
}

#[test]
fn a_block_in_a_paragraph_is_found() {
    assert_eq!(
        blocks_in_paragraphs("<p>Sign <p>this</p></p><div></div>"),
        ["p"]
    );
    assert_eq!(
        blocks_in_paragraphs("<p class=\"note\">Sign <b>this</b></p><div><p>Then</p></div>"),
        Vec::<&str>::new()
    );
}

/// The places on its own page that the links of `page` name (`#content`) and
/// that are not there.
fn missing_places(page: &str) -> Vec<&str> {
    let ids: BTreeSet<&str> = attribute_values(page, "id").into_iter().collect();
    attribute_values(page, "href")
        .into_iter()
        .filter_map(|link| link.strip_prefix('#'))
        .filter(|place| !ids.contains(place))
        .collect()
}

#[test]
fn a_link_within_a_page_leads_to_a_place_on_it() {
    let html = every_page();
    let missing: Vec<&str> = html
        .split("<!DOCTYPE html>")
        .flat_map(missing_places)
        .collect();
    assert_eq!(missing, Vec::<&str>::new());
}

#[test]
fn a_link_to_a_missing_place_is_found() {
    let page = "<p id=\"here\"><a href=\"#here\"></a><a href=\"#gone\"></a><a href=\"/\"></a></p>";
    assert_eq!(missing_places(page), ["gone"]);
}

/// A miner names its workers, a peer its version and an operator its blocks,
/// and an error repeats what a visitor typed.
#[test]
fn what_strangers_write_is_escaped() {
    let html = every_page();
    assert!(html.contains("&lt;worker&gt;") && !html.contains("<worker>"));
    assert!(html.contains("&lt;miner&gt;") && !html.contains("<miner>"));
    assert!(html.contains("&lt;version&gt;") && !html.contains("<version>"));
    assert!(html.contains("&lt;tag&gt;") && !html.contains("<tag>"));
    assert!(html.contains("&lt;finder&gt;") && !html.contains("<finder>"));
    assert!(html.contains("&lt;message&gt;") && !html.contains("<message>"));
}

/// The pages' own Content-Security-Policy (`page_headers`) would refuse
/// anything else.
#[test]
fn the_pages_load_only_the_shared_assets() {
    let html = every_page();
    let sources = attribute_values(&html, "src");
    let stylesheets = html.matches("<link rel=\"stylesheet\"").count();
    let shared_stylesheets = html
        .matches("<link rel=\"stylesheet\" href=\"/dashboard/assets/")
        .count();

    assert!(!sources.is_empty());
    assert!(
        sources
            .iter()
            .all(|source| source.starts_with("/dashboard/assets/")),
        "{sources:?}"
    );
    assert_eq!(stylesheets, shared_stylesheets);
}

#[test]
fn every_class_the_wasm_views_name_has_a_selector() {
    let used = web_classes();
    assert!(used.contains("site-header") && used.contains("chart-tip"));
    assert_eq!(unstyled(&used), Vec::<String>::new());
}

#[test]
fn the_wasm_views_spell_every_class_as_a_literal() {
    let computed: Vec<String> = web_sources()
        .iter()
        .flat_map(|(path, source)| {
            computed_classes(source)
                .into_iter()
                .map(move |snippet| format!("{}: {snippet}", path.display()))
        })
        .collect();
    assert_eq!(computed, Vec::<String>::new());
}

#[test]
fn the_wasm_views_style_only_through_the_stylesheets() {
    let inline: Vec<String> = web_sources()
        .iter()
        .filter(|(_, source)| {
            source.contains(" style=")
                || source.contains(" style:")
                || source.contains("inner_html")
                || source.contains("<style")
        })
        .map(|(path, _)| path.display().to_string())
        .collect();
    assert_eq!(inline, Vec::<String>::new());
}

#[test]
fn every_unstyled_class_is_still_used() {
    let used: BTreeSet<String> = class_attribute_names(&every_page())
        .into_iter()
        .chain(web_classes())
        .collect();
    let stale: Vec<&str> = UNSTYLED_CLASSES
        .iter()
        .map(|(name, _)| *name)
        .filter(|name| !used.contains(*name))
        .collect();
    assert_eq!(stale, Vec::<&str>::new());
}

/// A rule leaves the stylesheets with the last page that names its class.
#[test]
fn every_styled_class_is_still_used() {
    let used: BTreeSet<String> = class_attribute_names(&every_page())
        .into_iter()
        .chain(web_classes())
        .chain(class_attribute_names(&landing_page()))
        .collect();
    let styled: BTreeSet<String> = STYLESHEETS[1..]
        .iter()
        .flat_map(|name| selector_classes(&read(&assets_dir().join(name))))
        .collect();
    let unused: Vec<&String> = styled.difference(&used).collect();
    assert_eq!(unused, Vec::<&String>::new());
}

#[test]
fn the_wasm_index_links_only_the_shared_assets() {
    let index = read(&web_dir().join("index.html"));
    let outside: Vec<&str> = index_links(&index)
        .into_iter()
        .filter(|link| !link.starts_with(WEB_ASSETS_HREF))
        .collect();
    assert_eq!(outside, Vec::<&str>::new());
    let missing: Vec<&str> = index_links(&index)
        .into_iter()
        .filter(|link| !web_dir().join(link).is_file())
        .collect();
    assert_eq!(missing, Vec::<&str>::new());
}

#[test]
fn the_wasm_index_loads_the_stylesheets_in_the_nodes_order() {
    let index = read(&web_dir().join("index.html"));
    assert_eq!(trunk_links(&index, "css"), STYLESHEETS.to_vec());
}

#[test]
fn the_wasm_index_has_no_script_or_style_of_its_own() {
    let index = read(&web_dir().join("index.html"));
    assert!(index.contains("<html lang=\"en\" data-theme=\"dark\">"));
    assert!(!index.contains("<script"));
    assert!(!index.contains("<style"));
    assert!(!index.contains(" style="));
}

#[test]
fn the_stylesheets_urls_resolve_in_the_wasm_bundle() {
    let index = read(&web_dir().join("index.html"));
    let copied: BTreeSet<String> = trunk_links(&index, "copy-file")
        .into_iter()
        .map(str::to_string)
        .collect();
    let urls = stylesheet_urls();
    assert!(urls.contains("ubuntu-400.woff2"));
    let unresolved: Vec<&String> = urls.iter().filter(|url| !copied.contains(*url)).collect();
    assert_eq!(unresolved, Vec::<&String>::new());
}

#[test]
fn the_wasm_views_load_only_bundled_images() {
    let index = read(&web_dir().join("index.html"));
    let copied = trunk_links(&index, "copy-file");
    let images: Vec<String> = web_sources()
        .iter()
        .flat_map(|(_, source)| {
            attribute_values(source, "src")
                .into_iter()
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .collect();
    assert!(images.contains(&"logo-horizontal-wt.svg".to_string()));
    let unbundled: Vec<&String> = images
        .iter()
        .filter(|image| !copied.contains(&image.as_str()))
        .collect();
    assert_eq!(unbundled, Vec::<&String>::new());
}

#[test]
fn the_node_links_the_same_stylesheets() {
    let page = pages::help(&site(), "", None).into_string();
    assert!(page.contains(&assets::href("pico.min.css")));
    assert!(page.contains(&assets::href("dashboard.css")));
}

#[test]
fn the_landing_page_loads_the_stylesheets_in_the_nodes_order() {
    assert_eq!(stylesheet_links(&landing_page()), STYLESHEETS.to_vec());
}

#[test]
fn the_landing_page_has_no_script_or_style_of_its_own() {
    let page = landing_page();
    assert!(page.contains("<html lang=\"en\" data-theme=\"dark\">"));
    assert!(!page.contains("<script"));
    assert!(!page.contains("<style"));
    assert!(!page.contains(" style="));
    assert!(!page.contains("javascript:"));
    assert_eq!(event_handlers(&page), Vec::<&str>::new());
}

#[test]
fn event_handlers_are_found_but_prose_is_not() {
    assert_eq!(
        event_handlers("<body onload=\"run()\"><p>one only on</p>"),
        vec!["onload"]
    );
}

#[test]
fn every_class_the_landing_page_names_has_a_selector() {
    let used = class_attribute_names(&landing_page());
    assert!(used.contains("landing") && used.contains("chain-share") && used.contains("kpi-card"));
    assert_eq!(unstyled(&used), Vec::<String>::new());
}

#[test]
fn the_landing_page_links_only_what_the_site_publishes() {
    let page = landing_page();
    let ids: BTreeSet<&str> = attribute_values(&page, "id").into_iter().collect();
    let links = index_links(&page);
    assert!(links.contains(&"../p2poolv2_api/src/api/dashboard/assets/logo-horizontal-wt.svg"));
    assert!(links.contains(&"#run") && links.contains(&LANDING_DOCS_HREF));
    assert!(links.contains(&"#donate") && links.contains(&"donate-bch.svg"));
    let unpublished: Vec<&str> = links
        .into_iter()
        .filter(|link| !is_publishable_landing_link(link, &ids))
        .collect();
    assert_eq!(unpublished, Vec::<&str>::new());
}

#[test]
fn landing_links_are_checked_against_the_page_and_the_assets() {
    let ids = BTreeSet::from(["top"]);
    assert!(is_publishable_landing_link("#top", &ids));
    assert!(!is_publishable_landing_link("#missing", &ids));
    assert!(is_publishable_landing_link("https://example.org/", &ids));
    assert!(!is_publishable_landing_link("http://example.org/", &ids));
    assert!(is_publishable_landing_link("docs/", &ids));
    assert!(is_publishable_landing_link(
        "../p2poolv2_api/src/api/dashboard/assets/pages.css",
        &ids
    ));
    assert!(!is_publishable_landing_link(
        "../p2poolv2_api/src/api/dashboard/assets/missing.css",
        &ids
    ));
    assert!(!is_publishable_landing_link("styles.css", &ids));
    assert!(is_publishable_landing_link(
        "bitcoincash:qq7zv4hntp8rfx55eryvtwu2znhn8j33c5arwcggwq",
        &ids
    ));
    assert!(!is_publishable_landing_link("bchtest:qq", &ids));
    assert!(is_publishable_landing_link("donate-bch.svg", &ids));
    assert!(!is_publishable_landing_link("missing.svg", &ids));
    assert!(!is_publishable_landing_link(
        "../website/donate-bch.svg",
        &ids
    ));
}

#[test]
fn the_pages_workflow_serves_the_assets_where_the_landing_page_looks() {
    let workflow = read(
        &workspace_root()
            .join(".github")
            .join("workflows")
            .join("docs.yml"),
    );
    let assets = WEB_ASSETS_HREF
        .strip_prefix("../")
        .and_then(|path| path.strip_suffix('/'))
        .expect("a relative directory");
    assert!(workflow.contains(&format!("assets={assets}")));
    assert!(workflow.contains(r#"sed "s#\.\./$assets/#assets/#g" website/index.html"#));
    let docs = LANDING_DOCS_HREF.trim_end_matches('/');
    assert!(workflow.contains(&format!("cp -R target/book \"$site/{docs}\"")));
    assert!(workflow.contains(r#"cp website/LICENSE-MIT website/*.svg "$site/""#));
    assert!(workflow.contains("- \"website/**\""));
    assert!(workflow.contains("vars.DOCS_PAGES == 'true'"));
}

#[test]
fn selectors_are_read_without_declarations_or_comments() {
    let classes = selector_classes(
        "/* .commented { } */ header .brand li > a, .a.b:not(.c) { margin: 0.5rem; \
         src: url(x.woff2) } @media (min-width: 1.5em) { .d { } }",
    );
    assert_eq!(
        classes.into_iter().collect::<Vec<_>>(),
        vec!["a", "b", "brand", "c", "d"]
    );
}

#[test]
fn class_toggles_and_literals_are_found_in_view_source() {
    let source = r#"<p class="kpi-value one" class:kpi-value-green=green class:x>"#;
    assert_eq!(
        class_attribute_names(source)
            .into_iter()
            .collect::<Vec<_>>(),
        vec!["kpi-value", "one"]
    );
    assert_eq!(
        class_toggles(source).into_iter().collect::<Vec<_>>(),
        vec!["kpi-value-green"]
    );
    assert_eq!(computed_classes("<a class=name>"), vec!["class=name>"]);
}

#[test]
fn the_wasm_app_formats_amounts_as_the_pages_do() {
    assert_eq!(web_format::fmt_count(0), pages::fmt_count(0));
    assert_eq!(web_format::fmt_count(999), pages::fmt_count(999));
    assert_eq!(
        web_format::fmt_count(1_234_567),
        pages::fmt_count(1_234_567)
    );
    assert_eq!(web_format::fmt_sats(1), pages::fmt_sats(1));
    assert_eq!(web_format::fmt_sats(999_999), pages::fmt_sats(999_999));
    assert_eq!(web_format::fmt_sats(1_000_000), pages::fmt_sats(1_000_000));
    assert_eq!(web_format::fmt_sats(1_250_001), pages::fmt_sats(1_250_001));
    assert_eq!(
        web_format::fmt_sats(200_000_000),
        pages::fmt_sats(200_000_000)
    );
}

#[test]
fn the_wasm_app_formats_the_cuts_as_the_pages_do() {
    assert_eq!(web_format::fmt_bp(0), pages::fmt_bp(0));
    assert_eq!(web_format::fmt_bp(7), pages::fmt_bp(7));
    assert_eq!(web_format::fmt_bp(50), pages::fmt_bp(50));
    assert_eq!(web_format::fmt_bp(100), pages::fmt_bp(100));
    assert_eq!(web_format::fmt_bp(125), pages::fmt_bp(125));
    assert_eq!(web_format::fmt_bp(10_000), pages::fmt_bp(10_000));
}

#[test]
fn the_wasm_app_formats_hashrates_as_the_pages_do() {
    assert_eq!(web_format::fmt_hashrate(0.0), pages::fmt_hashrate(0.0));
    assert_eq!(
        web_format::fmt_hashrate(665_000.0),
        pages::fmt_hashrate(665_000.0)
    );
    assert_eq!(
        web_format::fmt_hashrate(38_790_000_000_000.0),
        pages::fmt_hashrate(38_790_000_000_000.0)
    );
    assert_eq!(web_format::fmt_hashrate(5e21), pages::fmt_hashrate(5e21));
}

#[test]
fn the_wasm_app_formats_difficulties_as_the_pages_do() {
    assert_eq!(web_format::fmt_difficulty(4.5), pages::fmt_difficulty(4.5));
    assert_eq!(
        web_format::fmt_difficulty(665_151.95),
        pages::fmt_difficulty(665_151.95)
    );
    assert_eq!(
        web_format::fmt_difficulty(12_345_678_901.0),
        pages::fmt_difficulty(12_345_678_901.0)
    );
}

#[test]
fn the_wasm_app_formats_weak_ratios_as_the_pages_do() {
    assert_eq!(
        web_format::fmt_weak_ratio(262_144),
        pages::fmt_weak_ratio(262_144)
    );
    assert_eq!(
        web_format::fmt_weak_ratio(1024),
        pages::fmt_weak_ratio(1024)
    );
    assert_eq!(
        web_format::fmt_weak_ratio(u32::MAX),
        pages::fmt_weak_ratio(u32::MAX)
    );
}

#[test]
fn the_wasm_app_formats_weak_share_difficulties_as_the_pages_do() {
    let pow_hash = "0000000004e6a35194dc99afa9fd7bdc1c89ff823a3fe98ac2bc3af046e65ca4";
    assert_eq!(
        web_format::weak_difficulty(pow_hash),
        pages::weak_difficulty(pow_hash)
    );
    assert_eq!(
        web_format::weak_difficulty("not hex"),
        pages::weak_difficulty("not hex")
    );
}

#[test]
fn the_wasm_app_formats_effort_as_the_pages_do() {
    assert_eq!(
        web_format::fmt_effort(Some(0.0), Some(1_000.0)),
        pages::fmt_effort(Some(0.0), Some(1_000.0))
    );
    assert_eq!(
        web_format::fmt_effort(Some(830.0), Some(1_000.0)),
        pages::fmt_effort(Some(830.0), Some(1_000.0))
    );
    assert_eq!(
        web_format::fmt_effort(Some(1_500.0), Some(1_000.0)),
        pages::fmt_effort(Some(1_500.0), Some(1_000.0))
    );
    assert_eq!(
        web_format::fmt_effort(Some(830.0), None),
        pages::fmt_effort(Some(830.0), None)
    );
    assert_eq!(
        web_format::fmt_effort(None, Some(1_000.0)),
        pages::fmt_effort(None, Some(1_000.0))
    );
    assert_eq!(
        web_format::fmt_effort(Some(830.0), Some(0.0)),
        pages::fmt_effort(Some(830.0), Some(0.0))
    );
}

#[test]
fn the_wasm_app_formats_times_as_the_pages_do() {
    assert_eq!(web_format::fmt_utc(0), pages::fmt_utc(0));
    assert_eq!(
        web_format::fmt_utc(951_782_400),
        pages::fmt_utc(951_782_400)
    );
    assert_eq!(
        web_format::fmt_utc(1_792_675_942),
        pages::fmt_utc(1_792_675_942)
    );
    assert_eq!(
        web_format::fmt_utc(4_102_444_800),
        pages::fmt_utc(4_102_444_800)
    );
    assert_eq!(
        web_format::fmt_day_time(1_792_000_000),
        pages::fmt_day_time(1_792_000_000)
    );
    assert_eq!(
        web_format::fmt_day_time(1_772_323_200),
        pages::fmt_day_time(1_772_323_200)
    );
}

#[test]
fn the_wasm_app_formats_ages_as_the_pages_do() {
    assert_eq!(web_format::fmt_ago(100, 58), pages::fmt_ago(100, 58));
    assert_eq!(web_format::fmt_ago(1_000, 100), pages::fmt_ago(1_000, 100));
    assert_eq!(web_format::fmt_ago(20_000, 0), pages::fmt_ago(20_000, 0));
    assert_eq!(web_format::fmt_ago(200_000, 0), pages::fmt_ago(200_000, 0));
    assert_eq!(web_format::fmt_ago(0, 100), pages::fmt_ago(0, 100));
}

#[test]
fn the_wasm_app_shortens_and_links_as_the_pages_do() {
    let hash = "00000000000cb752459c2b08e1955e5f33252b0207b1c7b5b2f069d5254b9025";
    assert_eq!(web_format::short(hash), pages::short(hash));
    assert_eq!(web_format::short("abc"), pages::short("abc"));
    let address = "bitcoincash:qr95sy3j9xwd2ap32xkykttr4cvcu7as4y0qverfuy";
    assert_eq!(web_format::short(address), pages::short(address));
    assert_eq!(
        web_format::url_component("bchtest:q r&x"),
        pages::url_component("bchtest:q r&x")
    );
    assert_eq!(web_format::percent(0.123_45), pages::percent(0.123_45));
    assert_eq!(
        web_format::optional(None, web_format::fmt_hashrate),
        pages::optional(None, pages::fmt_hashrate)
    );
}

#[test]
fn the_wasm_app_formats_peer_details_as_the_pages_do() {
    assert_eq!(web_format::fmt_duration(0), pages::fmt_duration(0));
    assert_eq!(web_format::fmt_duration(42), pages::fmt_duration(42));
    assert_eq!(web_format::fmt_duration(1_800), pages::fmt_duration(1_800));
    assert_eq!(web_format::fmt_duration(8_280), pages::fmt_duration(8_280));
    assert_eq!(
        web_format::fmt_duration(90_000),
        pages::fmt_duration(90_000)
    );
    assert_eq!(web_format::fmt_latency(0.914), pages::fmt_latency(0.914));
    assert_eq!(web_format::fmt_latency(5.44), pages::fmt_latency(5.44));
    assert_eq!(web_format::fmt_latency(42.6), pages::fmt_latency(42.6));
    assert_eq!(
        web_format::agent_version(Some("p2poolv2/0.0.1-alpha")),
        pages::agent_version(Some("p2poolv2/0.0.1-alpha"))
    );
    assert_eq!(
        web_format::agent_version(Some("custom-agent")),
        pages::agent_version(Some("custom-agent"))
    );
    assert_eq!(
        web_format::agent_version(Some("p2poolv2/")),
        pages::agent_version(Some("p2poolv2/"))
    );
    assert_eq!(web_format::agent_version(None), pages::agent_version(None));
}
