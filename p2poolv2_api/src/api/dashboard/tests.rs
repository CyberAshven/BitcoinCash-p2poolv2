use super::history::Sample;
use super::*;
use crate::api::endpoints::miner::MinerWindowSource;
use crate::api::error::RETRY_AFTER_SECONDS;
use crate::api::node_status::NodeWatch;
use crate::api::server::{AppConfig, MinerTerms, WebOptions, build_router_with_history};
use crate::api::store_read::{MAX_CONCURRENT_STORE_READS, STORE_READ_WAIT, StoreReadLimit};
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use bitcoin::block::{Header, Version};
use bitcoin::constants::genesis_block;
use bitcoin::hashes::Hash;
use bitcoin::{
    Address, Amount, CompactTarget, Network, PubkeyHash, ScriptBuf, TxMerkleNode, TxOut,
};
use p2poolv2_lib::accounting::payout::sharechain_pplns::PplnsWindow;
use p2poolv2_lib::accounting::payout::simple_pplns::SimplePplnsShare;
use p2poolv2_lib::accounting::stats::metrics;
use p2poolv2_lib::accounting::stats::user::User;
use p2poolv2_lib::accounting::stats::worker::{OnOldJobs, Worker};
use p2poolv2_lib::address::bch_share::{BchShareAddress, CashAddrType, encode_cashaddr};
use p2poolv2_lib::address::share_owner::to_address_string;
use p2poolv2_lib::config::BitcoinCashNetwork;
use p2poolv2_lib::monitoring_events::create_monitoring_event_channel;
use p2poolv2_lib::node::actor::NodeHandle;
use p2poolv2_lib::shares::bch_headers::KnownBchHeader;
use p2poolv2_lib::sim_overrides::ideal_block_time;
use p2poolv2_lib::store::found_block::EffortSnapshot;
use p2poolv2_lib::store::hashrate_samples::RETENTION_SECS;
use p2poolv2_lib::stratum::work::tracker::start_tracker_actor;
use p2poolv2_lib::test_utils::{
    PUBKEY_2G, PUBKEY_G, TestShareBlockBuilder, build_confirmed_test_chain, genesis_for_tests,
    seed_confirmed_test_chain, setup_test_bitcoin_cash_chain_store_handle,
    setup_test_chain_store_handle, store_test_bch_chain, store_test_header_chain,
    test_bch_prepared,
};
use std::collections::HashSet;
use std::sync::RwLock;
use std::time::Duration;
use tokio::sync::watch;
use tower::ServiceExt;

async fn build_state(
    auth: Option<(&str, &str)>,
    cash_network: Option<BchShareNetwork>,
) -> (Arc<AppState>, tempfile::TempDir, tempfile::TempDir) {
    let (chain_store_handle, store_dir) = setup_test_chain_store_handle(true).await;
    let metrics_dir = tempfile::tempdir().unwrap();
    let metrics_handle = metrics::start_metrics(metrics_dir.path().to_str().unwrap().to_string())
        .await
        .unwrap();
    // The middleware expects the stored token in the salt$hmac form that
    // config.toml carries; the tests hand over the login password itself.
    let (auth_user, auth_token) = match auth {
        Some((user, password)) => {
            let salt = "dash-test-salt";
            let hmac =
                p2poolv2_lib::auth::password_to_hmac(salt, password).expect("hmac to compute");
            (Some(user.to_string()), Some(format!("{salt}${hmac}")))
        }
        None => (None, None),
    };
    let state = Arc::new(AppState {
        app_config: AppConfig {
            network: bitcoin::Network::Signet,
            cash_network,
            cors_allowed: false,
        },
        chain_store_handle,
        metrics_handle,
        tracker_handle: start_tracker_actor(),
        node_handle: NodeHandle::new_for_test(),
        monitoring_event_sender: create_monitoring_event_channel(),
        auth_user,
        auth_token,
        sv2_port: Some(3336),
        sv2_pubkey: Some("9aw8BnEG8fTJXoBuDtEyV5wBjNGk3Ta95BFa2DJtCn9SYya6XD8".to_string()),
        node_fee_bp: 0,
        donation_bp: 0,
        miner_terms: MinerTerms::default(),
        pplns_window: None,
        out_of_band: None,
        store_reads: StoreReadLimit::new(MAX_CONCURRENT_STORE_READS, STORE_READ_WAIT),
        node_watch: NodeWatch::default(),
    });
    (state, store_dir, metrics_dir)
}

async fn get(state: &Arc<AppState>, uri: &str) -> (StatusCode, String, HeaderMap) {
    get_with(state, uri, WebOptions::default()).await
}

/// Confirm `share` on top of the chain, as the organise worker would.
async fn confirm_share(state: &AppState, share: &p2poolv2_lib::shares::share_block::ShareBlock) {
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

fn recent_share_row_heights(body: &str) -> Vec<u32> {
    let table = body
        .split_once("<h2>Shares")
        .and_then(|(_, rest)| rest.split_once("</table>"))
        .map(|(table, _)| table)
        .expect("overview has a Shares table");
    table
        .split("<tr")
        .skip(1)
        .filter_map(|row| {
            let cell = row.split_once("<td>").map(|(_, cell)| cell)?;
            let height = cell.split_once("</td>").map(|(height, _)| height)?;
            height.parse::<u32>().ok()
        })
        .collect()
}

/// For each row of the Shares table, whether it renders as an uncle, in
/// the same order as `recent_share_row_heights`.
fn recent_share_row_is_uncle(body: &str) -> Vec<bool> {
    let table = body
        .split_once("<h2>Shares")
        .and_then(|(_, rest)| rest.split_once("</table>"))
        .map(|(table, _)| table)
        .expect("overview has a Shares table");
    table
        .split("<tr")
        .skip(1)
        .filter(|row| row.contains("<td"))
        .map(|row| row.contains("class=\"uncle-row\""))
        .collect()
}

async fn get_with(
    state: &Arc<AppState>,
    uri: &str,
    web: WebOptions,
) -> (StatusCode, String, HeaderMap) {
    get_with_headers(state, uri, web, &[]).await
}

async fn get_with_headers(
    state: &Arc<AppState>,
    uri: &str,
    web: WebOptions,
    headers: &[(&str, &str)],
) -> (StatusCode, String, HeaderMap) {
    get_with_history(
        state,
        uri,
        web,
        Arc::new(HashrateHistory::default()),
        headers,
    )
    .await
}

/// `get_with_headers` over `history` instead of an empty ring, so a test
/// can seed the samples the overview's KPI fallbacks read.
async fn get_with_history(
    state: &Arc<AppState>,
    uri: &str,
    web: WebOptions,
    history: Arc<HashrateHistory>,
    headers: &[(&str, &str)],
) -> (StatusCode, String, HeaderMap) {
    let app = build_router_with_history(Arc::clone(state), state.app_config.clone(), history, web);
    let mut builder = Request::builder().uri(uri);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let response = app
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        String::from_utf8_lossy(&bytes).into_owned(),
        headers,
    )
}

/// A page that reads the store takes one of the API's read slots, so with
/// none free it answers 503 instead of adding to the load, and says when to
/// ask again.
#[tokio::test]
async fn a_page_answers_503_when_no_read_slot_is_free() {
    let (state, _store_dir, _metrics_dir) = build_state(None, None).await;
    let mut saturated_state = (*state).clone();
    saturated_state.store_reads = StoreReadLimit::new(1, Duration::from_millis(10));
    let _held = saturated_state
        .store_reads
        .permits()
        .acquire_owned()
        .await
        .unwrap();

    let (status, body, headers) = get(&Arc::new(saturated_state), "/dashboard/blocks?page=2").await;

    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        headers.get(header::RETRY_AFTER).unwrap(),
        RETRY_AFTER_SECONDS
    );
    assert!(body.contains("API is busy, retry shortly"));
    assert!(!body.contains("http-equiv=\"refresh\""));
}

/// The overview and the lists reload themselves, so their error page does too:
/// one busy moment must not end the refresh of a dashboard left open on a
/// screen.
#[tokio::test]
async fn a_page_keeps_its_refresh_when_no_read_slot_is_free() {
    let (state, _store_dir, _metrics_dir) = build_state(None, None).await;
    let mut saturated_state = (*state).clone();
    saturated_state.store_reads = StoreReadLimit::new(1, Duration::from_millis(10));
    let _held = saturated_state
        .store_reads
        .permits()
        .acquire_owned()
        .await
        .unwrap();
    let saturated_state = Arc::new(saturated_state);

    let (status, body, _) = get(&saturated_state, "/dashboard").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(body.contains("<meta http-equiv=\"refresh\" content=\"10; url=/dashboard\">"));

    let (status, body, _) = get(&saturated_state, "/dashboard?auto=off").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(!body.contains("http-equiv=\"refresh\""));

    let (status, body, _) = get(&saturated_state, "/dashboard/shares").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(body.contains("content=\"10; url=/dashboard/shares\""));
    assert!(body.contains("href=\"/dashboard/shares?auto=off\" title=\"Turn off"));
}

/// What is new comes on the first page of a list, so that one reloads, and
/// the others stay as their reader found them.
#[tokio::test]
async fn the_first_page_of_a_list_reloads() {
    let (state, _store_dir, _metrics_dir) = build_state(None, None).await;
    let (_, shares, _) = get(&state, "/dashboard/shares").await;
    assert!(shares.contains("content=\"10; url=/dashboard/shares\""));
    assert!(shares.contains("href=\"/dashboard/shares?auto=off\" title=\"Turn off"));

    let (_, blocks, _) = get(&state, "/dashboard/blocks?page=1").await;
    assert!(blocks.contains("content=\"10; url=/dashboard/blocks?page=1\""));

    let (_, peers, _) = get(&state, "/dashboard/peers?auto=off").await;
    assert!(!peers.contains("http-equiv=\"refresh\""));
    assert!(peers.contains("href=\"/dashboard/peers\" title=\"Turn on"));

    let (_, older_shares, _) = get(&state, "/dashboard/shares?page=2").await;
    assert!(!older_shares.contains("http-equiv=\"refresh\""));
    assert!(older_shares.contains("class=\"auto-slot\""));
}

/// Firefox and the others are each told in their own way to leave the visitor
/// where they are on the page ([`Reload::in_place`]).
#[tokio::test]
async fn the_overview_reloads_in_place_in_every_browser() {
    let (state, _store_dir, _metrics_dir) = build_state(None, None).await;
    let address = "/dashboard?range=1w&chart=blocks";
    let firefox = "Mozilla/5.0 (X11; Linux x86_64; rv:150.0) Gecko/20100101 Firefox/150.0";
    let (_, body, _) = get_with_headers(
        &state,
        address,
        WebOptions::default(),
        &[("user-agent", firefox)],
    )
    .await;
    assert!(body.contains("<meta http-equiv=\"refresh\" content=\"10\">"));

    let (_, body, _) = get(&state, address).await;
    assert!(body.contains(
        "<meta http-equiv=\"refresh\" content=\"10; url=/dashboard?range=1w&amp;chart=blocks\">"
    ));
}

/// A click on the chart leads to its place on the page, and Chromium shows
/// the top until then unless it waits for the end ([`Loading::at_a_place`]).
#[tokio::test]
async fn chromium_paints_the_overview_once_it_is_whole() {
    let (state, _store_dir, _metrics_dir) = build_state(None, None).await;
    let waits = "<link rel=\"expect\" href=\"#page-end\" blocking=\"render\">";
    let chromium = [("user-agent", "Mozilla/5.0 Chrome/148.0.0.0 Safari/537.36")];
    let address = "/dashboard?auto=off&chart=sharechain";
    let (_, body, _) = get_with_headers(&state, address, WebOptions::default(), &chromium).await;
    let (head, rest) = body.split_once("</head>").unwrap();
    assert!(head.contains(waits));
    let (before, after) = rest.split_once("id=\"page-end\"").unwrap();
    assert!(before.contains("</main>"));
    assert!(!after.contains("id=\"page-end\""));

    let (_, body, _) = get(&state, address).await;
    assert!(!body.contains(waits));
}

/// What is typed into a page is lost when it reloads, so the overview has
/// nothing to type into: its search box leads to a page that stays.
#[tokio::test]
async fn a_page_that_reloads_has_no_field_to_type_into() {
    let (state, _store_dir, _metrics_dir) = build_state(None, None).await;
    let (status, body, _) = get(&state, "/dashboard").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("http-equiv=\"refresh\""));
    assert_eq!(body.matches("<input").count(), 1);
    assert!(body.contains("role=\"search\" inert><input"));
    assert!(body.contains("<a href=\"/dashboard/search\" aria-label=\"Search\">"));
    assert!(body.contains("This page is out of date."));

    let (status, body, _) = get(&state, "/dashboard?auto=off").await;
    assert_eq!(status, StatusCode::OK);
    assert!(!body.contains("http-equiv=\"refresh\""));
    assert!(body.contains("role=\"search\"><input"));
    assert!(!body.contains("This page is out of date."));

    let (status, body, _) = get(&state, "/dashboard/search").await;
    assert_eq!(status, StatusCode::OK);
    assert!(!body.contains("http-equiv=\"refresh\""));
    assert!(body.contains("name=\"q\" required autofocus"));
}

/// The chart's links keep the stretch of time it shows, until Now. The past
/// does not change, so the page does not reload either.
#[tokio::test]
async fn a_past_window_stays_in_the_overviews_links() {
    let (state, _store_dir, _metrics_dir) = build_state(None, None).await;
    let (status, body, _) = get(&state, "/dashboard?range=1h&until=1700003600").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("This node has no data from then. It keeps the last 30 days"));
    assert!(body.contains("Nov 14 22:13 to Nov 14 23:13 UTC"));
    assert!(body.contains("href=\"/dashboard?range=1h&amp;until=1700003600&amp;pool=0#chart\""));
    assert!(
        body.contains(
            "href=\"/dashboard?range=1h&amp;until=1700003600&amp;chart=sharechain#chart\""
        )
    );
    assert!(body.contains("href=\"/dashboard?range=1h#chart\">Now</a>"));
    assert!(!body.contains("http-equiv=\"refresh\""));
    assert!(!body.contains("auto="));
    assert!(body.contains("role=\"search\"><input"));
}

/// Without a header or a find from then, a ring would show the network's usual
/// number of blocks, all by others.
#[tokio::test]
async fn a_past_window_from_before_the_nodes_headers_has_no_ring() {
    let (state, _store_dir, _metrics_dir) = build_state(None, None).await;

    let (_, past, _) = get(&state, "/dashboard?chart=blocks&until=1700003600").await;
    let (_, present, _) = get(&state, "/dashboard?chart=blocks").await;

    assert!(past.contains("<p class=\"empty\">This node has no data from then.</p>"));
    assert!(!past.contains("donut-row"));
    assert!(present.contains("donut-row"));
}

#[tokio::test]
async fn the_auto_button_keeps_the_chart_tab() {
    let (state, _store_dir, _metrics_dir) = build_state(None, None).await;
    let (_, body, _) = get(&state, "/dashboard?chart=blocks&range=1w").await;
    assert!(body.contains("href=\"/dashboard?chart=blocks&amp;range=1w&amp;auto=off\""));
    let (_, body, _) = get(&state, "/dashboard?chart=sharechain&weak=0&auto=off").await;
    assert!(body.contains("href=\"/dashboard?chart=sharechain&amp;weak=0\" title=\"Turn on"));
}

/// A chart of the past ends with its last sample, whatever came after.
#[test]
fn a_past_window_leaves_out_the_shares_after_its_last_sample() {
    let share = |time: u32| ShareSeriesItem {
        time,
        height: time,
        difficulty: 1.0,
        uncle_times: Vec::new(),
        weak_count: 0,
    };
    let shares = [share(10), share(20), share(30)];
    assert_eq!(shares_until(&shares, 20).last().unwrap().height, 20);
    assert!(shares_until(&shares, 9).is_empty());
}

/// The sharechain series waits for its cache's own lock, so it takes no read
/// slot, and it answers while the others are all in use.
#[tokio::test]
async fn the_sharechain_series_answers_when_no_read_slot_is_free() {
    let (state, _store_dir, _metrics_dir) = build_state(None, None).await;
    let mut saturated_state = (*state).clone();
    saturated_state.store_reads = StoreReadLimit::new(1, Duration::from_millis(10));
    let _held = saturated_state
        .store_reads
        .permits()
        .acquire_owned()
        .await
        .unwrap();

    let (status, _, _) = get(&Arc::new(saturated_state), "/sharechain").await;

    assert_eq!(status, StatusCode::OK);
}

fn public() -> WebOptions {
    WebOptions {
        public: true,
        web_root: None,
    }
}

/// A frontend build: an index page and a WebAssembly module.
fn frontend() -> tempfile::TempDir {
    let web_root = tempfile::tempdir().unwrap();
    std::fs::write(web_root.path().join("index.html"), "<p>frontend</p>").unwrap();
    std::fs::write(web_root.path().join("app.wasm"), b"\0asm").unwrap();
    web_root
}

#[tokio::test]
async fn the_overview_is_html_without_script() {
    let (state, _store, _metrics) = build_state(None, Some(BchShareNetwork::Chipnet)).await;
    let (status, body, _) = get(&state, "/dashboard").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.starts_with("<!DOCTYPE html>"));
    assert!(body.contains("Bitcoin Cash chipnet"));
    assert!(body.contains("Share chain height"));
    // The Blocks found tile carries the effort note (a dash here: no
    // template has been built yet, so there is no difficulty to divide by).
    assert!(body.contains("Effort —"));
    assert!(!body.contains("<script"));
}

#[tokio::test]
async fn the_overview_lists_the_recent_shares_newest_first() {
    let (state, _store, _metrics) = build_state(None, None).await;
    let genesis_block = genesis_for_tests();
    state
        .chain_store_handle
        .init_or_setup_genesis(genesis_block.clone())
        .await
        .unwrap();
    let share = TestShareBlockBuilder::new()
        .prev_share_blockhash(genesis_block.block_hash().to_string())
        .miner_pubkey(PUBKEY_G)
        .build();
    confirm_share(&state, &share).await;
    let (status, body, _) = get(&state, "/dashboard").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(recent_share_row_heights(&body), vec![1, 0]);
}

#[tokio::test]
async fn a_known_share_has_a_page() {
    let (state, _store, _metrics) = build_state(None, None).await;
    let genesis_block = genesis_for_tests();
    let genesis = genesis_block.block_hash();
    state
        .chain_store_handle
        .init_or_setup_genesis(genesis_block)
        .await
        .unwrap();
    let (status, body, _) = get(&state, &format!("/dashboard/share/{genesis}")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains(&genesis.to_string()));
    assert!(body.contains("Bitcoin Cash header"));
}

#[tokio::test]
async fn a_bad_share_hash_is_a_400_page() {
    let (state, _store, _metrics) = build_state(None, None).await;
    let (status, body, _) = get(&state, "/dashboard/share/not-a-hash").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.contains("Not a share hash"));
}

#[tokio::test]
async fn an_unknown_share_is_a_404_page() {
    let (state, _store, _metrics) = build_state(None, None).await;
    let missing = "00".repeat(32);
    let (status, _, _) = get(&state, &format!("/dashboard/share/{missing}")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_miner_page_needs_an_address() {
    let (state, _store, _metrics) = build_state(None, None).await;
    let (status, body, _) = get(&state, "/dashboard/miner?address=").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.contains("Enter a payout or share chain address."));
}

/// The page a miner keeps open. It has no field to type into while it reloads.
#[tokio::test]
async fn a_miners_page_reloads() {
    let (state, _store_dir, _metrics_dir) = build_state(None, None).await;
    build_confirmed_test_chain(&state.chain_store_handle, 3).await;
    let (_, overview, _) = get(&state, "/dashboard").await;
    let (_, link) = overview.split_once("href=\"/dashboard/miner?").unwrap();
    let (query, _) = link.split_once('"').unwrap();

    let (_, page, _) = get(&state, &format!("/dashboard/miner?{query}")).await;
    assert!(page.contains(&format!("content=\"10; url=/dashboard/miner?{query}\"")));
    assert!(!page.contains("name=\"address\""));

    let (_, page, _) = get(&state, &format!("/dashboard/miner?{query}&auto=off")).await;
    assert!(!page.contains("http-equiv=\"refresh\""));
    assert!(page.contains("name=\"address\""));
}

/// The address is typed without its prefix. It has no share in the window, and
/// block 5 paid it all the same.
#[tokio::test]
async fn a_miners_page_lists_what_the_newest_blocks_paid_it() {
    let (mut state, _store, _metrics) = build_state(None, Some(BchShareNetwork::Chipnet)).await;
    let chain = state.chain_store_handle.clone();
    chain
        .init_or_setup_genesis(genesis_for_tests())
        .await
        .unwrap();
    let mut window = PplnsWindow::new(Network::Signet);
    window.update(&chain).unwrap();
    Arc::get_mut(&mut state).unwrap().pplns_window = Some(Arc::new(MinerWindowSource::new(
        Arc::new(RwLock::new(window)),
    )));
    let mut share = TestShareBlockBuilder::new().nonce(5).build();
    share.bitcoin_coinbase.output = vec![TxOut {
        value: Amount::from_sat(17_472),
        script_pubkey: ScriptBuf::new_p2pkh(&PubkeyHash::from_byte_array([0x55; 20])),
    }];
    chain.add_share_block(share.clone()).await.unwrap();
    chain
        .record_accepted_found_block(FoundBlock {
            bitcoin_height: 5,
            bitcoin_blockhash: BlockHash::from_byte_array([0xaa; 32]),
            share_blockhash: share.block_hash(),
            bitcoin_time: 1_700_000_000,
            miner_bitcoin_address: "miner".to_string(),
            effort: None,
        })
        .await
        .unwrap();
    let payee = Address::p2pkh(PubkeyHash::from_byte_array([0x55; 20]), Network::Signet);
    let payee = payout_address_string(&PayoutAddress::from(payee), Some(BchShareNetwork::Chipnet));
    let user = format!("{}.rig1", payee.trim_start_matches("bchtest:"));

    let (status, page, _) = get(&state, &format!("/dashboard/miner?address={user}")).await;

    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("17,472 sats from the pool's last block"));
    assert!(page.contains("<td class=\"mono\" data-label=\"Paid\">17,472 sats</td>"));
}

#[tokio::test]
async fn a_share_chain_address_leads_to_the_address_its_shares_are_paid_to() {
    let (mut state, _store, _metrics) = build_state(None, None).await;
    let chain = state.chain_store_handle.clone();
    let genesis = genesis_for_tests();
    chain.init_or_setup_genesis(genesis.clone()).await.unwrap();
    let mut window = PplnsWindow::new(Network::Signet);
    window.update(&chain).unwrap();
    Arc::get_mut(&mut state).unwrap().pplns_window = Some(Arc::new(MinerWindowSource::new(
        Arc::new(RwLock::new(window)),
    )));
    let owner = to_address_string(&genesis.header.miner_address, Network::Signet, None);
    let paid_to = pages::miner_href(&genesis.header.miner_bitcoin_address.to_string());

    let (status, page, _) = get(&state, &pages::miner_href(&owner)).await;

    assert_eq!(status, StatusCode::OK);
    assert!(page.contains(&format!(
        "<div class=\"k\">Paid to</div><div class=\"v\"><a class=\"addr\" href=\"{paid_to}\""
    )));
    assert!(!page.contains("<h2>Payments"));
}

/// The page, the overview's card and `/payouts` are one answer.
#[tokio::test]
async fn the_payouts_page_and_card_say_what_get_payouts_answers() {
    let (mut state, _store, _metrics) = build_state(None, None).await;
    let chain = state.chain_store_handle.clone();
    chain
        .init_or_setup_genesis(genesis_for_tests())
        .await
        .unwrap();
    let mut window = PplnsWindow::new(Network::Signet);
    window.update(&chain).unwrap();
    let node = Arc::get_mut(&mut state).unwrap();
    node.pplns_window = Some(Arc::new(MinerWindowSource::new(Arc::new(RwLock::new(
        window,
    )))));
    node.node_watch.work = watch::channel(Some(test_bch_prepared())).1;
    let answer = payouts_report(&state, None).await.unwrap();
    let paid = pages::fmt_sats(answer.coinbase_value.unwrap());
    let payee = pages::miner_href(&answer.payees[0].address);

    let (status, page, _) = get(&state, "/dashboard/payouts").await;
    let (_, overview, _) = get(&state, "/dashboard").await;

    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("content=\"10; url=/dashboard/payouts\""));
    let amount = format!("data-label=\"Payout\">{paid}</td>");
    assert!(page.contains(&amount) && page.contains(&payee));
    assert!(overview.contains(&amount) && overview.contains(&payee));
    assert!(overview.contains("href=\"/dashboard/payouts\""));
}

/// The test chain has its genesis share only, which is years old.
#[tokio::test]
async fn the_pages_with_amounts_say_when_the_newest_share_is_old() {
    let (mut state, _store, _metrics) = build_state(None, None).await;
    let chain = state.chain_store_handle.clone();
    let genesis = genesis_for_tests();
    chain.init_or_setup_genesis(genesis.clone()).await.unwrap();
    let mut window = PplnsWindow::new(Network::Signet);
    window.update(&chain).unwrap();
    Arc::get_mut(&mut state).unwrap().pplns_window = Some(Arc::new(MinerWindowSource::new(
        Arc::new(RwLock::new(window)),
    )));
    let payee = genesis.header.miner_bitcoin_address.to_string();

    let (_, payouts, _) = get(&state, "/dashboard/payouts").await;
    let (_, miner, _) = get(&state, &pages::miner_href(&payee)).await;

    assert!(payouts.contains("These figures are old"));
    assert!(miner.contains("These figures are old"));
}

/// Without a window the page has the reason that `/payouts` gives.
#[tokio::test]
async fn the_payouts_page_says_why_it_has_none() {
    let (state, _store, _metrics) = build_state(None, None).await;

    let (status, page, _) = get(&state, "/dashboard/payouts").await;

    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(page.contains("This node does not pay from the share chain PPLNS window"));
}

/// The stratum-session rates the dashboards read: recorded through the
/// handle, published on the actor's tick, and the miner detail figure and
/// the column read one snapshot, so the two can never disagree.
#[tokio::test]
async fn the_miner_page_hashrate_matches_the_miners_page_column() {
    let (state, _store, _metrics) = build_state(None, None).await;
    for rig in ["rig1", "rig2"] {
        state
            .metrics_handle
            .increment_worker_count("bchtest:q".to_string(), rig.to_string())
            .await
            .expect("authorize worker");
    }
    for rig in ["rig1", "rig1", "rig2"] {
        let share = SimplePplnsShare {
            user_id: 1,
            difficulty: 10,
            btcaddress: Some("bchtest:q".to_string()),
            workername: Some(rig.to_string()),
            n_time: 1_000,
            job_id: "job".to_string(),
            extranonce2: "extra".to_string(),
            nonce: "nonce".to_string(),
        };
        state
            .metrics_handle
            .record_share_accepted(share, 110)
            .await
            .expect("record share");
    }
    // Wait out the actor's publish tick: its interval fires every five
    // seconds, so six seconds guarantee a tick at least a second after the
    // last submission, and the window has a span to divide by.
    tokio::time::sleep(std::time::Duration::from_secs(6)).await;

    let rates = state.metrics_handle.node_rates();
    let stat = rates
        .miners
        .get("bchtest:q")
        .copied()
        .expect("the window holds the miner's submissions");
    assert_eq!(stat.count, 3, "all three submissions are in the window");
    assert!(stat.hashrate > 0.0, "{}", stat.hashrate);
    let hashrate = stat.hashrate;
    let listed = miners_page(&state, local_miners(&state).await, None)
        .await
        .0
        .into_iter()
        .find(|miner| miner.address == "bchtest:q")
        .expect("the miner is listed");
    assert_eq!(
        listed.hashrate.expect("the column shows a figure"),
        hashrate,
        "the miner page and the miners page column read one snapshot"
    );
    // Each worker carries its own figure from the same snapshot.
    for rig in ["rig1", "rig2"] {
        let worker = listed
            .workers
            .iter()
            .find(|worker| worker.name == rig)
            .expect("the worker is listed");
        assert!(
            worker.hashrate.is_some_and(|rate| rate > 0.0),
            "{rig} has its own window"
        );
    }
}

/// A miner that never submitted on this node has no rate anywhere: the
/// detail page renders a dash and the column dashes the same miner.
#[tokio::test]
async fn a_miner_without_submissions_has_no_hashrate() {
    let (state, _store, _metrics) = build_state(None, None).await;
    let stranger = "bchtest:qstrangerwithnosubmissiononthisnode";
    let rates = state.metrics_handle.node_rates();
    assert!(
        !rates.miners.contains_key(stranger),
        "the miner page renders a dash, not 0.00 H/s"
    );
    let listed = miners_page(&state, local_miners(&state).await, None)
        .await
        .0
        .into_iter()
        .find(|miner| miner.address == stranger);
    if let Some(miner) = listed {
        assert_eq!(miner.hashrate, None, "the column dashes the same miner");
    }
    assert!(
        rates.stat.is_none(),
        "the metrics window has no span before the first submission"
    );
}

/// The tiles of the app's overview are these numbers, by these names.
#[tokio::test]
async fn the_kpi_route_gives_each_number_under_its_own_name() {
    let (state, _store, _metrics) = build_state(None, Some(BchShareNetwork::Chipnet)).await;
    build_confirmed_test_chain(&state.chain_store_handle, 2).await;
    let metrics = &state.metrics_handle;
    metrics
        .increment_worker_count("bchtest:qminer".to_string(), "rig1".to_string())
        .await
        .unwrap();
    metrics
        .increment_worker_count("bchtest:qminer".to_string(), "rig2".to_string())
        .await
        .unwrap();
    metrics.record_share_rejected().await.unwrap();
    let history = Arc::new(HashrateHistory::default());
    history.load(vec![Sample {
        time: unix_now(),
        pool: Some(1.0e12),
        network: Some(5.0e13),
        ..Sample::default()
    }]);

    let (status, body, _) =
        get_with_history(&state, "/kpi", WebOptions::default(), history, &[]).await;

    assert_eq!(status, StatusCode::OK);
    let kpi: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(kpi["miners"]["miners_online"], 1);
    assert_eq!(kpi["miners"]["workers_online"], 2);
    assert_eq!(kpi["miners"]["accepted_shares_total"], 0);
    assert_eq!(kpi["miners"]["rejected_shares_total"], 1);
    assert_eq!(kpi["hashrate"]["network_hashrate"], 5.0e13);
    assert_eq!(kpi["chain"]["tip_height"], 2);
}

#[tokio::test]
async fn a_script_without_the_login_gets_a_bare_401() {
    let (state, _store, _metrics) = build_state(Some(("operator", "secret-token")), None).await;
    let (status, body, headers) = get(&state, "/dashboard").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(!headers.contains_key(header::WWW_AUTHENTICATE));
    assert_eq!(body, "");
}

/// Open `uri` in a browser that holds no login, on a node with one.
async fn open_in_a_browser(uri: &str, web: WebOptions) -> (StatusCode, String, HeaderMap) {
    let (state, _store, _metrics) = build_state(Some(("operator", "secret-token")), None).await;
    get_with_headers(&state, uri, web, &[BROWSER]).await
}

/// What a browser asks for when a person opens an address.
const BROWSER: (&str, &str) = (
    "accept",
    "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
);

/// Both the status and the challenge, without which a browser asks nothing.
fn asks_for_the_login(status: StatusCode, headers: &HeaderMap) -> bool {
    status == StatusCode::UNAUTHORIZED
        && headers
            .get(header::WWW_AUTHENTICATE)
            .is_some_and(|challenge| challenge.to_str().unwrap().starts_with("Basic realm="))
}

#[tokio::test]
async fn the_admin_button_asks_for_the_login() {
    let (status, body, headers) = open_in_a_browser("/signin", public()).await;
    assert!(asks_for_the_login(status, &headers));
    assert!(
        body.contains("Reload the page"),
        "for who closes the prompt"
    );
}

#[tokio::test]
async fn the_old_dashboard_signin_path_redirects_to_signin() {
    let (state, _store, _metrics) = build_state(Some(("operator", "secret-token")), None).await;
    let (status, _, headers) = get_with(&state, "/dashboard/signin", public()).await;
    assert!(status.is_redirection());
    assert_eq!(headers.get(header::LOCATION).unwrap(), "/signin");
}

#[tokio::test]
async fn a_first_visit_to_a_private_node_asks_for_the_login() {
    let (status, _, headers) = open_in_a_browser("/dashboard", WebOptions::default()).await;
    assert!(asks_for_the_login(status, &headers));
}

/// The root leads to the dashboard, but to who may read it only.
#[tokio::test]
async fn the_root_of_a_private_node_asks_for_the_login() {
    let (status, _, headers) = open_in_a_browser("/", WebOptions::default()).await;
    assert!(asks_for_the_login(status, &headers));
}

/// The page behind the Admin button names it.
#[tokio::test]
async fn the_metrics_opened_in_a_browser_ask_for_the_login() {
    let (status, _, headers) = open_in_a_browser("/metrics", public()).await;
    assert!(asks_for_the_login(status, &headers));
}

#[tokio::test]
async fn the_public_pages_of_a_node_ask_for_no_login() {
    let (status, _, headers) = open_in_a_browser("/dashboard", public()).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!headers.contains_key(header::WWW_AUTHENTICATE));
}

#[tokio::test]
async fn the_wasm_app_gets_no_prompt_whatever_it_accepts() {
    let (state, _store, _metrics) = build_state(Some(("operator", "secret-token")), None).await;
    let headers = [BROWSER, ("x-requested-with", "XMLHttpRequest")];
    let (status, _, headers) = get_with_headers(&state, "/metrics", public(), &headers).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(!headers.contains_key(header::WWW_AUTHENTICATE));
}

/// What a public node without a login answers to `method` on `uri`, whoever
/// asks.
async fn public_node_without_a_login(method: &str, uri: &str) -> (StatusCode, String) {
    let (state, _store, _metrics) = build_state(None, None).await;
    let history = Arc::new(HashrateHistory::default());
    let app = build_router_with_history(
        Arc::clone(&state),
        state.app_config.clone(),
        history,
        public(),
    );
    let request = Request::builder().method(method).uri(uri);
    let request = request.header(header::CONTENT_TYPE, "application/json");
    let body = Body::from(r#"{"ip": "203.0.113.7"}"#);
    let response = app.oneshot(request.body(body).unwrap()).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

#[tokio::test]
async fn a_public_node_without_a_login_keeps_its_metrics() {
    let (status, answer) = public_node_without_a_login("GET", "/metrics").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(answer.contains("This public node has no login"));
}

#[tokio::test]
async fn a_public_node_without_a_login_keeps_its_blocklist() {
    let (status, _) = public_node_without_a_login("GET", "/blocked_ips").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn nobody_blocks_a_peer_of_a_public_node_without_a_login() {
    let (status, _) = public_node_without_a_login("POST", "/blocked_ips").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn nobody_unblocks_a_peer_of_a_public_node_without_a_login() {
    let (status, _) = public_node_without_a_login("DELETE", "/blocked_ips").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn nobody_prepares_a_job_on_a_public_node_without_a_login() {
    let (status, _) = public_node_without_a_login("POST", "/jd_prepare").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn nobody_sends_shares_on_from_a_public_node_without_a_login() {
    let (status, _) = public_node_without_a_login("POST", "/share_transaction").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn nobody_signs_in_to_a_public_node_without_a_login() {
    let (status, _) = public_node_without_a_login("GET", "/signin").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn a_public_node_without_a_login_opens_its_pages() {
    let (status, _) = public_node_without_a_login("GET", "/dashboard").await;
    assert_eq!(status, StatusCode::OK);
}

/// An owner whose node only they reach needs no login.
#[tokio::test]
async fn a_node_that_is_not_public_opens_its_metrics_without_a_login() {
    let (state, _store, _metrics) = build_state(None, None).await;
    let (status, _, _) = get(&state, "/metrics").await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn a_node_that_is_not_public_opens_its_blocklist_without_a_login() {
    let (state, _store, _metrics) = build_state(None, None).await;
    let (status, body, _) = get(&state, "/blocked_ips").await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn a_wrong_login_gets_a_basic_challenge() {
    let (state, _store, _metrics) = build_state(Some(("operator", "secret-token")), None).await;
    let (status, _, headers) = get_with_headers(
        &state,
        "/dashboard",
        WebOptions::default(),
        &[("authorization", "Basic b3BlcmF0b3I6d3JvbmctcGFzc3dvcmQ=")],
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let challenge = headers.get(header::WWW_AUTHENTICATE).unwrap();
    assert!(challenge.to_str().unwrap().starts_with("Basic"));
}

#[tokio::test]
async fn the_wasm_apps_marked_probe_gets_no_challenge() {
    let (state, _store, _metrics) = build_state(Some(("operator", "secret-token")), None).await;
    let (status, _, headers) = get_with_headers(
        &state,
        "/metrics",
        WebOptions::default(),
        &[
            ("authorization", "Basic b3BlcmF0b3I6d3JvbmctcGFzc3dvcmQ="),
            ("x-requested-with", "XMLHttpRequest"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(!headers.contains_key(header::WWW_AUTHENTICATE));
}

#[tokio::test]
async fn a_public_node_opens_its_share_chain_but_not_its_own_routes() {
    let (state, _store, _metrics) = build_state(Some(("operator", "secret-token")), None).await;
    let (status, body, _) = get_with(&state, "/dashboard", public()).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Share chain height"));
    // A bad address is the handler's 400, not the login's 401.
    let (status, _, _) = get_with(&state, "/miner?address=not-an-address", public()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // The peer list opens beside the share chain, not with the node's own routes.
    let (status, _, _) = get_with(&state, "/peers", public()).await;
    assert_eq!(status, StatusCode::OK);
    for own_route in ["/metrics", "/blocked_ips", "/jd_prepare", "/signin"] {
        let (status, _, headers) = get_with(&state, own_route, public()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{own_route}");
        assert!(
            !headers.contains_key(header::WWW_AUTHENTICATE),
            "{own_route}"
        );
    }
}

#[tokio::test]
async fn the_admin_signin_page_answers_the_api_login() {
    use base64::Engine;
    let (state, _store, _metrics) = build_state(Some(("operator", "secret-token")), None).await;
    let (status, _, headers) = get_with(&state, "/signin", public()).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(!headers.contains_key(header::WWW_AUTHENTICATE));
    let credentials = base64::engine::general_purpose::STANDARD.encode("operator:secret-token");
    let (status, body, _) = get_with_headers(
        &state,
        "/signin",
        public(),
        &[("authorization", &format!("Basic {credentials}"))],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Signed in"));
    assert!(body.contains("/metrics"));
    assert!(!body.contains("<script"));
}

#[tokio::test]
async fn the_admin_button_is_hidden_when_only_auth_user_is_set() {
    let (state, _store, _metrics) = build_state(None, None).await;
    let mut half = (*state).clone();
    half.auth_user = Some("operator".to_string());
    assert!(!site(&half).auth);
}

#[tokio::test]
async fn the_root_opens_the_dashboard_without_a_frontend() {
    let (state, _store, _metrics) = build_state(None, None).await;
    let (status, _, headers) = get(&state, "/").await;
    assert!(status.is_redirection());
    assert_eq!(headers.get(header::LOCATION).unwrap(), "/dashboard");
}

#[tokio::test]
async fn a_web_root_serves_its_frontend_beside_the_api() {
    let (state, _store, _metrics) = build_state(None, None).await;
    let web_root = frontend();
    let web = || WebOptions {
        public: false,
        web_root: Some(web_root.path().to_path_buf()),
    };
    let (status, body, _) = get_with(&state, "/", web()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, "<p>frontend</p>");
    let (status, _, headers) = get_with(&state, "/app.wasm", web()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CONTENT_TYPE).unwrap(),
        "application/wasm"
    );
    // A path of the frontend's own routing gets its index page.
    let (status, body, _) = get_with(&state, "/miners/someone", web()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, "<p>frontend</p>");
    // The API and the built-in dashboard keep their paths.
    let (_, body, _) = get_with(&state, "/health", web()).await;
    assert_eq!(body, "OK");
    let (_, body, _) = get_with(&state, "/dashboard", web()).await;
    assert!(body.contains("Share chain height"));
}

#[tokio::test]
async fn a_web_root_follows_the_login() {
    let (state, _store, _metrics) = build_state(Some(("operator", "secret-token")), None).await;
    let web_root = frontend();
    let web = |public| WebOptions {
        public,
        web_root: Some(web_root.path().to_path_buf()),
    };
    let (status, _, headers) = get_with(&state, "/", web(false)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(!headers.contains_key(header::WWW_AUTHENTICATE));
    let (status, body, _) = get_with(&state, "/", web(true)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, "<p>frontend</p>");
}

#[tokio::test]
async fn the_old_static_files_are_gone() {
    let (state, _store, _metrics) = build_state(None, None).await;
    let (status, _, _) = get(&state, "/static/dashboard.js").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn every_page_has_the_menu_and_no_script() {
    let (state, _store, _metrics) = build_state(None, Some(BchShareNetwork::Chipnet)).await;
    for path in [
        "/dashboard",
        "/dashboard/blocks",
        "/dashboard/miners",
        "/dashboard/help",
    ] {
        let (status, body, _) = get(&state, path).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert!(body.contains("class=\"site-header\""), "{path}");
        assert!(body.contains("=\"/dashboard/search\""), "{path}");
        assert!(body.contains("aria-current=\"page\""), "{path}");
        assert!(!body.contains("<script"), "{path}");
    }
}

/// Every link of a page to this node leads to something.
#[tokio::test]
async fn no_page_names_an_address_this_node_does_not_have() {
    let (mut state, _store, _metrics) = build_state(None, Some(BchShareNetwork::Chipnet)).await;
    let chain = state.chain_store_handle.clone();
    chain
        .init_or_setup_genesis(genesis_for_tests())
        .await
        .unwrap();
    let mut window = PplnsWindow::new(Network::Signet);
    window.update(&chain).unwrap();
    Arc::get_mut(&mut state).unwrap().pplns_window = Some(Arc::new(MinerWindowSource::new(
        Arc::new(RwLock::new(window)),
    )));
    let mut seen = HashSet::new();
    for path in [
        "/dashboard",
        "/dashboard/shares",
        "/dashboard/blocks",
        "/dashboard/miners",
        "/dashboard/payouts",
        "/dashboard/peers",
        "/dashboard/search",
        "/dashboard/help",
        "/dashboard/give",
        "/dashboard/transaction",
    ] {
        let (status, page, _) = get(&state, path).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        for link in page.split(" href=\"/").skip(1) {
            let (link, _) = link.split_once('"').unwrap();
            let address = link.split('#').next().unwrap().replace("&amp;", "&");
            if seen.insert(address.clone()) {
                let (status, _, _) = get(&state, &format!("/{address}")).await;
                assert_ne!(status, StatusCode::NOT_FOUND, "/{address} on {path}");
            }
        }
    }
}

#[tokio::test]
async fn the_help_page_builds_the_stratum_v2_host_from_the_hosts_header() {
    let (state, _store, _metrics) = build_state(None, Some(BchShareNetwork::Chipnet)).await;
    let (status, body, _) = get_with_headers(
        &state,
        "/dashboard/help",
        WebOptions::default(),
        &[("host", "pool.example.org")],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Host: <code>pool.example.org:3336</code>"));
    // Without a Host header the page keeps its placeholder.
    let (status, body, _) =
        get_with_headers(&state, "/dashboard/help", WebOptions::default(), &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Host: <code>&lt;this node&gt;:3336</code>"));
}

/// The page's commands are there to be copied into a shell, and a cache shared
/// by all visitors would show them the host that one of them named.
#[tokio::test]
async fn the_help_page_repeats_no_host_that_a_shell_acts_on() {
    let (state, _store, _metrics) = build_state(None, Some(BchShareNetwork::Chipnet)).await;

    let (_, body, headers) = get_with_headers(
        &state,
        "/dashboard/help",
        WebOptions::default(),
        &[("host", "pool$(id).example.org")],
    )
    .await;

    assert!(body.contains("Host: <code>&lt;this node&gt;:3336</code>"));
    assert!(!body.contains("$(id)"));
    assert_eq!(headers[header::CACHE_CONTROL], "private");
}

/// A link elsewhere could name addresses of its own, and the settings for them
/// would look like this node's word.
#[tokio::test]
async fn no_link_fills_in_the_settings_builder() {
    let (state, _store, _metrics) = build_state(None, Some(BchShareNetwork::Chipnet)).await;
    let owner = encode_cashaddr("bchtest", CashAddrType::PayToPublicKeyHash, &[0x22; 20]);

    let (status, body, _) = get(
        &state,
        &format!("/dashboard/help?share_owner={owner}&owner={owner}&payout={owner}"),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert!(!body.contains(&owner));
    assert!(!body.contains("settings-answer"));
}

#[tokio::test]
async fn the_assets_are_served_from_the_binary() {
    let (state, _store, _metrics) = build_state(None, None).await;
    let (status, body, headers) = get(&state, "/dashboard/assets/dashboard.css").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        headers
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("text/css")
    );
    assert!(body.contains(".kpi-card"));
    let (status, _, _) = get(&state, "/dashboard/assets/pico.min.css").await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = get(&state, "/dashboard/assets/dashboard.js").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// WebKit asks for the stylesheets again at every reload of a page.
#[tokio::test]
async fn a_browser_keeps_the_stylesheet_it_has() {
    let (state, _store, _metrics) = build_state(None, None).await;
    let address = assets::href("dashboard.css");
    let (_, _, first) = get(&state, &address).await;
    let tag = first[header::ETAG].to_str().unwrap();
    assert!(tag.starts_with("W/"), "{tag} also travels compressed");
    assert_eq!(first[header::CACHE_CONTROL], "public, max-age=86400");
    assert_eq!(first[header::VARY], "accept-encoding");

    let (status, body, again) = get_with_headers(
        &state,
        &address,
        WebOptions::default(),
        &[("if-none-match", tag)],
    )
    .await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert_eq!(body, "");
    assert_eq!(again[header::ETAG], first[header::ETAG]);
    assert_eq!(again[header::CACHE_CONTROL], first[header::CACHE_CONTROL]);
    assert_eq!(again[header::VARY], first[header::VARY]);

    let (status, body, _) = get_with_headers(
        &state,
        &address,
        WebOptions::default(),
        &[("if-none-match", "W/\"an older copy\"")],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains(".kpi-card"));
}

#[tokio::test]
async fn search_opens_a_share_or_a_miner() {
    let (state, _store, _metrics) = build_state(None, None).await;
    let genesis_block = genesis_for_tests();
    let genesis = genesis_block.block_hash();
    state
        .chain_store_handle
        .init_or_setup_genesis(genesis_block)
        .await
        .unwrap();
    let (status, _, headers) = get(&state, &format!("/dashboard/search?q={genesis}")).await;
    assert!(status.is_redirection());
    assert_eq!(
        headers.get(header::LOCATION).unwrap(),
        &format!("/dashboard/share/{genesis}")
    );
    let (status, _, headers) = get(&state, "/dashboard/search?q=+tb1qexample+").await;
    assert!(status.is_redirection());
    assert_eq!(
        headers.get(header::LOCATION).unwrap(),
        "/dashboard/miner?address=tb1qexample"
    );
    let (status, body, _) = get(&state, "/dashboard/search?q=").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("required autofocus"));
    let missing = "11".repeat(32);
    let (status, _, _) = get(&state, &format!("/dashboard/search?q={missing}")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[test]
fn an_address_is_read_out_of_what_people_paste() {
    let address = "bchtest:qr7fzmep8g7h7ymfxy74lgc0v950j3r295pdnvy3hr";
    let broken_by_a_message = "bchtest:qr7fzmep8g7h7ymfxy74\n lgc0v950j3r295pdnvy3hr";
    let miner_user = format!("{address}.rig1,p2p=tp2pool:qq");
    let payment_link = format!("{address}?amount=0.1");

    assert_eq!(typed_address(address), address);
    assert_eq!(typed_address(broken_by_a_message), address);
    assert_eq!(typed_address(&miner_user), address);
    assert_eq!(typed_address(&payment_link), address);
    assert_eq!(typed_address(&address.to_ascii_uppercase()), address);
}

/// An address in the old format says something else in lowercase.
#[test]
fn capitals_among_lowercase_letters_stay() {
    let address = "mipcBbFg9gMiCh81Kj8tqqdgoZub1ZJRfn";

    assert_eq!(typed_address(address), address);
}

#[tokio::test]
async fn a_search_for_neither_an_address_nor_a_hash_says_so() {
    let (state, _store, _metrics) = build_state(None, Some(BchShareNetwork::Chipnet)).await;

    let (status, body, _) = get(&state, "/dashboard/miner?address=hello").await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.contains("That is neither a hash nor an address on Bitcoin Cash chipnet"));
}

/// Anybody can make a link to this node, so its error pages never say the words
/// that are in one.
#[tokio::test]
async fn an_error_page_repeats_no_words_of_the_link() {
    let (state, _store, _metrics) = build_state(None, Some(BchShareNetwork::Chipnet)).await;

    for link in [
        "/dashboard/miner?address=send+coins+to+example.org",
        "/dashboard/block/send%20coins%20to%20example.org",
        "/dashboard/share/send%20coins%20to%20example.org",
        "/dashboard/send%20coins%20to%20example.org",
    ] {
        let (status, body, _) = get(&state, link).await;
        assert!(status.is_client_error(), "{link}: {status}");
        assert!(!body.contains("example.org"), "{link}: {body}");
    }
}

#[tokio::test]
async fn an_address_without_a_page_gets_a_page_that_says_so() {
    let (state, _store, _metrics) = build_state(None, None).await;

    let (status, body, _) = get(&state, "/dashboard/nope/1").await;

    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(body.contains("There is no page at this address."));
    assert!(body.contains("site-header"));
}

#[tokio::test]
async fn a_slash_at_the_end_leads_to_the_page() {
    let (state, _store, _metrics) = build_state(None, None).await;

    let (overview, _, to_overview) = get(&state, "/dashboard/").await;
    let (blocks, _, to_blocks) = get(&state, "/dashboard/blocks/?page=2").await;

    assert!(overview.is_redirection());
    assert_eq!(to_overview.get(header::LOCATION).unwrap(), "/dashboard");
    assert!(blocks.is_redirection());
    assert_eq!(
        to_blocks.get(header::LOCATION).unwrap(),
        "/dashboard/blocks?page=2"
    );
}

#[tokio::test]
async fn a_slash_after_letters_no_header_can_hold_is_an_address_without_a_page() {
    let (state, _store, _metrics) = build_state(None, None).await;

    let (status, body, _) = get(&state, "/dashboard/\u{e9}/").await;

    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(body.contains("There is no page at this address."));
}

#[tokio::test]
async fn a_share_page_leads_back_to_its_miner() {
    let (state, _store, _metrics) = build_state(None, None).await;
    let genesis_block = genesis_for_tests();
    let genesis = genesis_block.block_hash();
    state
        .chain_store_handle
        .init_or_setup_genesis(genesis_block)
        .await
        .unwrap();
    let (_, body, _) = get(&state, &format!("/dashboard/share/{genesis}")).await;
    assert!(body.contains("aria-label=\"breadcrumb\""));
    assert!(body.contains("href=\"/dashboard/miner?address="));
    assert!(body.contains("href=\"/dashboard/miners\""));
}

/// The pages and `/found_blocks` answer the same effort for the same block.
/// The find is a chipnet minimum-difficulty one: against its own nBits, a
/// difficulty of 1, its effort would read 21,282,877%.
#[tokio::test]
async fn the_block_pages_measure_a_minimum_difficulty_find_against_the_chain() {
    let (state, _store, _metrics) = build_state(None, Some(BchShareNetwork::Chipnet)).await;
    let (chain_store_handle, _chipnet_store) =
        setup_test_bitcoin_cash_chain_store_handle(BitcoinCashNetwork::Chipnet).await;
    let mut chipnet_state = (*state).clone();
    chipnet_state.chain_store_handle = chain_store_handle.clone();
    let chipnet_state = Arc::new(chipnet_state);
    //* A known Bitcoin Cash header a thousand blocks after chipnet's ASERT
    //* anchor and on schedule, and a share mined on it whose own nBits are
    //* the proof-of-work limit.
    let prev = KnownBchHeader {
        height: 20_000,
        header: Header {
            version: Version::TWO,
            prev_blockhash: BlockHash::all_zeros(),
            merkle_root: TxMerkleNode::all_zeros(),
            time: 1_605_451_779 + 1_893_600,
            bits: CompactTarget::from_consensus(0x1d00ffff),
            nonce: 0,
        },
        ticks: 12_000_000,
        next_interval: 600,
    };
    chain_store_handle
        .add_bch_headers(vec![prev])
        .await
        .unwrap();
    let mut share = TestShareBlockBuilder::new().build().header;
    share.bitcoin_header.prev_blockhash = prev.block_hash();
    share.bitcoin_header.bits = CompactTarget::from_consensus(0x1d00ffff);
    let share_hash = store_test_header_chain(&chain_store_handle, &share, 1, |_, _| {})[0];
    let found = FoundBlock {
        bitcoin_height: 20_001,
        bitcoin_blockhash: BlockHash::from_byte_array([0xee; 32]),
        share_blockhash: share_hash,
        bitcoin_time: prev.header.time,
        miner_bitcoin_address: "miner".to_string(),
        effort: None,
    };
    chain_store_handle
        .record_accepted_found_block(found.clone())
        .await
        .unwrap();
    chain_store_handle
        .set_accepted_found_block_effort(
            found.bitcoin_blockhash,
            EffortSnapshot {
                work: 212_828.77,
                network_difficulty: Some(1.0),
            },
        )
        .await
        .unwrap();

    let (_, found_blocks, _) = get(&chipnet_state, "/found_blocks").await;
    let found_blocks: serde_json::Value = serde_json::from_str(&found_blocks).unwrap();
    let chain_difficulty = found_blocks[0]["effort"]["network_difficulty"]
        .as_f64()
        .unwrap();
    assert!(chain_difficulty > 1.0);
    let effort = pages::fmt_effort(Some(212_828.77), Some(chain_difficulty));

    let (_, overview, _) = get(&chipnet_state, "/dashboard").await;
    assert!(overview.contains(&format!("<td data-label=\"Effort\">{effort}</td>")));
    let (_, blocks, _) = get(&chipnet_state, "/dashboard/blocks").await;
    assert!(blocks.contains(&format!("<td data-label=\"Effort\">{effort}</td>")));
    assert!(blocks.contains(&format!("{effort} over all 1")));
    let block_page = pages::block_href(&found.bitcoin_blockhash.to_string());
    let (_, block, _) = get(&chipnet_state, &block_page).await;
    assert!(block.contains(&format!("{effort}</div>")));
}

/// Every page of the blocks is a read of its own; it must carry on where the
/// page before it stopped.
#[tokio::test]
async fn a_page_of_the_blocks_carries_on_where_the_last_one_stopped() {
    let (state, _store, _metrics) = build_state(None, None).await;
    for bitcoin_height in 1_001..=1_102 {
        let mut block_hash = [0; 32];
        block_hash[..8].copy_from_slice(&u64::to_le_bytes(bitcoin_height));
        let found = FoundBlock {
            bitcoin_height,
            bitcoin_blockhash: BlockHash::from_byte_array(block_hash),
            share_blockhash: BlockHash::all_zeros(),
            bitcoin_time: 1_700_000_000,
            miner_bitcoin_address: "miner".to_string(),
            effort: None,
        };
        state
            .chain_store_handle
            .record_accepted_found_block(found)
            .await
            .unwrap();
    }

    let (_, first, _) = get(&state, "/dashboard/blocks").await;
    assert!(first.contains("102 in all"));
    assert!(first.contains(">1102</a>"));
    assert!(first.contains(">1078</a>"));
    assert!(!first.contains(">1077</a>"));
    let (_, fourth, _) = get(&state, "/dashboard/blocks?page=4").await;
    assert!(fourth.contains(">1027</a>"));
    assert!(fourth.contains(">1003</a>"));
    assert!(!fourth.contains(">1002</a>"));
    let (_, fifth, _) = get(&state, "/dashboard/blocks?page=5").await;
    assert!(fifth.contains(">1002</a>"));
    assert!(fifth.contains(">1001</a>"));
    assert!(!fifth.contains(">1003</a>"));
}

/// The overview lists the newest blocks, and says how many there are in all.
#[tokio::test]
async fn the_overview_counts_the_blocks_it_does_not_list() {
    let (state, _store, _metrics) = build_state(None, None).await;
    for bitcoin_height in 1_001..=1_007 {
        let mut block_hash = [0; 32];
        block_hash[..8].copy_from_slice(&u64::to_le_bytes(bitcoin_height));
        let found = FoundBlock {
            bitcoin_height,
            bitcoin_blockhash: BlockHash::from_byte_array(block_hash),
            share_blockhash: BlockHash::all_zeros(),
            bitcoin_time: 1_700_000_000,
            miner_bitcoin_address: "miner".to_string(),
            effort: None,
        };
        state
            .chain_store_handle
            .record_accepted_found_block(found)
            .await
            .unwrap();
    }

    let (_, overview, _) = get(&state, "/dashboard").await;

    assert!(overview.contains("7 in all"));
    assert!(overview.contains(">1007</a>"));
    assert!(!overview.contains(">1001</a>"));
}

/// The store keeps the finder's payout address as Bitcoin spells it. A page of
/// a Bitcoin Cash node that showed it so would link to a miner nobody finds.
#[tokio::test]
async fn a_found_block_links_to_its_share_and_to_its_finders_cashaddr() {
    let (state, _store, _metrics) = build_state(None, Some(BchShareNetwork::Chipnet)).await;
    let share_blockhash = BlockHash::from_byte_array([0xdd; 32]);
    let found = FoundBlock {
        bitcoin_height: 1_001,
        bitcoin_blockhash: BlockHash::from_byte_array([0xee; 32]),
        share_blockhash,
        bitcoin_time: 1_700_000_000,
        miner_bitcoin_address: "n4YQoLK25P4RsJ2wJEpKnT6q2WGxt149rs".to_string(),
        effort: None,
    };
    state
        .chain_store_handle
        .record_accepted_found_block(found)
        .await
        .unwrap();
    let finder = pages::miner_href("bchtest:qr7fzmep8g7h7ymfxy74lgc0v950j3r295pdnvy3hr");
    let share = pages::share_href(&share_blockhash.to_string());

    let (_, overview, _) = get(&state, "/dashboard").await;
    let (_, blocks, _) = get(&state, "/dashboard/blocks").await;

    assert!(overview.contains(&finder) && overview.contains(&share));
    assert!(blocks.contains(&finder) && blocks.contains(&share));
}

/// Three blocks lie in the hour asked for, one of them the pool's. The
/// headers name the heights, so the pool's block just past the hour is left
/// out although nothing but its height says so.
#[tokio::test]
async fn the_blocks_tab_counts_the_heights_of_its_window() {
    let (state, _store, _metrics) = build_state(None, None).await;
    let chain = &state.chain_store_handle;
    let shares = build_confirmed_test_chain(chain, 2).await;
    store_test_bch_chain(
        chain.store_handle().store(),
        100,
        &[
            1_699_999_999,
            1_700_000_000,
            1_700_001_000,
            1_700_003_599,
            1_700_003_600,
        ],
    );
    let found_at = |bitcoin_height: u64| FoundBlock {
        bitcoin_height,
        bitcoin_blockhash: BlockHash::from_byte_array([bitcoin_height as u8; 32]),
        share_blockhash: shares[1].block_hash(),
        bitcoin_time: 1_700_001_000,
        miner_bitcoin_address: "miner".to_string(),
        effort: None,
    };
    chain
        .record_accepted_found_block(found_at(102))
        .await
        .unwrap();
    chain
        .record_accepted_found_block(found_at(104))
        .await
        .unwrap();

    let page = "/dashboard?chart=blocks&range=1h&until=1700003600";
    let (status, body, _) = get(&state, page).await;

    assert_eq!(status, StatusCode::OK);
    assert!(body.contains(
        "3 blocks from Nov 14 22:13 to Nov 14 23:13 UTC \u{b7} 1 found by the pool \u{b7} \
         2 by others"
    ));
    assert!(body.contains("P2Poolv2: 1 block (33.3%)"));
    assert!(body.contains("Rest of network: 2 blocks (66.7%)"));
    //* This node has no Bitcoin Cash node to ask whether these are all.
    assert!(body.contains("2 by others \u{b7} may be incomplete"));
    assert!(!body.contains("click the chart to look closer"));
    assert!(body.contains("href=\"/dashboard?range=1h&amp;chart=blocks#chart\">Now</a>"));
}

/// A node that knows no headers from then says that its total is a guess.
#[tokio::test]
async fn the_blocks_tab_estimates_where_no_headers_are_known() {
    let (state, _store, _metrics) = build_state(None, None).await;
    let found_at = |bitcoin_time: u32| FoundBlock {
        bitcoin_height: u64::from(bitcoin_time),
        bitcoin_blockhash: BlockHash::all_zeros(),
        share_blockhash: BlockHash::all_zeros(),
        bitcoin_time,
        miner_bitcoin_address: "miner".to_string(),
        effort: None,
    };
    let chain = &state.chain_store_handle;
    chain
        .record_accepted_found_block(found_at(1_700_003_599))
        .await
        .unwrap();
    chain
        .record_accepted_found_block(found_at(1_700_003_600))
        .await
        .unwrap();

    let page = "/dashboard?chart=blocks&range=1h&until=1700003600";
    let (status, body, _) = get(&state, page).await;

    assert_eq!(status, StatusCode::OK);
    assert!(body.contains(
        "About 6 blocks from Nov 14 22:13 to Nov 14 23:13 UTC, one every 600 seconds \u{b7} \
         1 found by the pool \u{b7} 5 by others"
    ));
    assert!(body.contains("their coinbase names no operator, or is no longer stored"));
}

/// A search for a found block's hash opens its page, which carries the tag
/// of the coinbase in its share's stored body.
#[tokio::test]
async fn a_search_for_a_found_block_opens_its_page() {
    let (state, _store, _metrics) = build_state(None, None).await;
    let shares = build_confirmed_test_chain(&state.chain_store_handle, 2).await;
    let block_hash = BlockHash::from_byte_array([0xaa; 32]);
    state
        .chain_store_handle
        .record_accepted_found_block(FoundBlock {
            bitcoin_height: 4,
            bitcoin_blockhash: block_hash,
            share_blockhash: shares[1].block_hash(),
            bitcoin_time: 1_700_000_000,
            miner_bitcoin_address: "miner".to_string(),
            effort: None,
        })
        .await
        .unwrap();

    let (status, _, headers) = get(&state, &format!("/dashboard/search?q={block_hash}")).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let block_page = pages::block_href(&block_hash.to_string());
    assert_eq!(headers.get(header::LOCATION).unwrap(), block_page.as_str());
    let (status, body, _) = get(&state, &block_page).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Coinbase tag"));
    assert!(body.contains("P2Poolv2</div>"));
}

/// The lists name a block and a share by its height. A height that both have
/// leads to the block.
#[tokio::test]
async fn a_search_for_a_height_opens_the_block_or_the_share_there() {
    let (state, _store, _metrics) = build_state(None, None).await;
    let shares = build_confirmed_test_chain(&state.chain_store_handle, 3).await;
    let block_hash = BlockHash::from_byte_array([0xaa; 32]);
    state
        .chain_store_handle
        .record_accepted_found_block(FoundBlock {
            bitcoin_height: 2,
            bitcoin_blockhash: block_hash,
            share_blockhash: shares[1].block_hash(),
            bitcoin_time: 1_700_000_000,
            miner_bitcoin_address: "miner".to_string(),
            effort: None,
        })
        .await
        .unwrap();

    let (_, _, at_block) = get(&state, "/dashboard/search?q=2").await;
    let (_, _, at_share) = get(&state, "/dashboard/search?q=1").await;
    let (status, body, _) = get(&state, "/dashboard/search?q=4294967295").await;

    let block_page = pages::block_href(&block_hash.to_string());
    assert_eq!(at_block.get(header::LOCATION).unwrap(), block_page.as_str());
    let share_at_1 = state.chain_store_handle.get_confirmed_at_height(1).unwrap();
    let share_page = pages::share_href(&share_at_1.to_string());
    assert_eq!(at_share.get(header::LOCATION).unwrap(), share_page.as_str());
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(body.contains("in the chain has height 4294967295."));
}

#[tokio::test]
async fn a_block_page_lists_whom_the_block_paid() {
    let (state, _store, _metrics) = build_state(None, Some(BchShareNetwork::Chipnet)).await;
    let mut share = TestShareBlockBuilder::new().build();
    share.bitcoin_coinbase.output = (1..=26)
        .map(|miner| TxOut {
            value: Amount::from_sat(u64::from(miner) * 1_000),
            script_pubkey: ScriptBuf::new_p2pkh(&PubkeyHash::from_byte_array([miner; 20])),
        })
        .collect();
    let chain = &state.chain_store_handle;
    chain.add_share_block(share.clone()).await.unwrap();
    let block_hash = BlockHash::from_byte_array([0xaa; 32]);
    chain
        .record_accepted_found_block(FoundBlock {
            bitcoin_height: 4,
            bitcoin_blockhash: block_hash,
            share_blockhash: share.block_hash(),
            bitcoin_time: 1_700_000_000,
            miner_bitcoin_address: "miner".to_string(),
            effort: None,
        })
        .await
        .unwrap();
    let block_page = pages::block_href(&block_hash.to_string());

    let (_, first, _) = get(&state, &block_page).await;
    assert!(first.contains("351,000 sats to 26 addresses"));
    assert!(first.contains("<td class=\"mono\" data-label=\"Amount\">26,000 sats</td>"));
    assert!(first.contains("<td class=\"mono\" data-label=\"Part\">7.41%</td>"));
    assert!(first.contains(&share.bitcoin_coinbase.compute_txid().to_string()));
    assert!(!first.contains(">1,000 sats</td>"));
    let (_, second, _) = get(&state, &format!("{block_page}?page=2")).await;
    assert!(second.contains(">1,000 sats</td>"));
}

#[tokio::test]
async fn a_block_page_says_when_the_node_cannot_know_whom_the_block_paid() {
    let (state, _store, _metrics) = build_state(None, Some(BchShareNetwork::Chipnet)).await;
    let block_hash = BlockHash::from_byte_array([0xaa; 32]);
    state
        .chain_store_handle
        .record_accepted_found_block(FoundBlock {
            bitcoin_height: 4,
            bitcoin_blockhash: block_hash,
            share_blockhash: BlockHash::from_byte_array([0xbb; 32]),
            bitcoin_time: 1_700_000_000,
            miner_bitcoin_address: "miner".to_string(),
            effort: None,
        })
        .await
        .unwrap();

    let (status, page, _) = get(&state, &pages::block_href(&block_hash.to_string())).await;

    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("no longer has the share that carries the block"));
    assert!(!page.contains("Coinbase transaction"));
}

#[tokio::test]
async fn a_block_that_lost_its_race_has_a_page_that_says_so() {
    let (state, _store, _metrics) = build_state(None, Some(BchShareNetwork::Chipnet)).await;
    let share = TestShareBlockBuilder::new().build();
    let chain = &state.chain_store_handle;
    chain.add_share_block(share.clone()).await.unwrap();
    let block = FoundBlock {
        bitcoin_height: 4,
        bitcoin_blockhash: BlockHash::from_byte_array([0xaa; 32]),
        share_blockhash: share.block_hash(),
        bitcoin_time: 1_700_000_000,
        miner_bitcoin_address: "miner".to_string(),
        effort: None,
    };
    chain
        .record_accepted_found_block(block.clone())
        .await
        .unwrap();
    chain
        .record_orphaned_found_block(block.clone())
        .await
        .unwrap();
    let block_page = pages::block_href(&block.bitcoin_blockhash.to_string());

    let search = format!("/dashboard/search?q={}", block.bitcoin_blockhash);
    let (_, _, headers) = get(&state, &search).await;
    assert_eq!(headers.get(header::LOCATION).unwrap(), block_page.as_str());

    let (status, page, _) = get(&state, &block_page).await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("the network went on with another block"));
    assert!(!page.contains("Coinbase transaction"));
}

#[tokio::test]
async fn an_unknown_block_is_a_404_page() {
    let (state, _store, _metrics) = build_state(None, None).await;
    let (status, body, _) = get(&state, &format!("/dashboard/block/{}", "22".repeat(32))).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(body.contains("No block of the pool in the chain has hash"));
    let (status, _, _) = get(&state, "/dashboard/block/nope").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn the_network_is_named_as_the_header_names_it() {
    let (state, _store, _metrics) = build_state(None, Some(BchShareNetwork::Chipnet)).await;
    let (status, body, _) = get(&state, "/network").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        r#"{"network":"Bitcoin Cash chipnet","badge":"chipnet","auth":false,"sv2_port":3336,"sv2_pubkey":"9aw8BnEG8fTJXoBuDtEyV5wBjNGk3Ta95BFa2DJtCn9SYya6XD8","node_fee_bp":0,"donation_bp":0}"#
    );
}

/// A messenger shows a link to a page with the page's title and this sentence.
#[tokio::test]
async fn a_page_says_what_the_pool_is_to_a_messenger() {
    let (state, _store, _metrics) = build_state(None, Some(BchShareNetwork::Chipnet)).await;

    let (_, body, _) = get(&state, "/dashboard/help").await;

    assert!(
        body.contains(
            "<meta name=\"description\" content=\"P2Pool v2 is a mining pool run by its \
             miners, on Bitcoin Cash chipnet. "
        ),
        "{body}"
    );
}

#[tokio::test]
async fn the_network_carries_the_node_fee_in_basis_points() {
    let (state, _store, _metrics) = build_state(None, Some(BchShareNetwork::Chipnet)).await;
    let state = Arc::new(AppState {
        node_fee_bp: 125,
        ..AppState::clone(&state)
    });
    let (status, body, _) = get(&state, "/network").await;
    assert_eq!(status, StatusCode::OK);
    let badge: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(badge["node_fee_bp"], 125);
    assert_eq!(badge["donation_bp"], 0);
}

#[tokio::test]
async fn the_network_carries_the_donation_in_basis_points() {
    let (state, _store, _metrics) = build_state(None, Some(BchShareNetwork::Chipnet)).await;
    let state = Arc::new(AppState {
        donation_bp: 150,
        ..AppState::clone(&state)
    });
    let (status, body, _) = get(&state, "/network").await;
    assert_eq!(status, StatusCode::OK);
    let badge: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(badge["donation_bp"], 150);
    assert_eq!(badge["node_fee_bp"], 0);
}

#[tokio::test]
async fn the_miners_page_is_served_as_json() {
    let (state, _store, _metrics) = build_state(None, None).await;
    let (status, body, _) = get(&state, "/miners?page=3").await;
    assert_eq!(status, StatusCode::OK);
    let miners: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(miners["miners_online"], 0);
    assert_eq!(miners["workers_online"], 0);
    assert_eq!(miners["total"], 0);
    assert_eq!(miners["page"], 1);
    assert_eq!(miners["pages"], 1);
    assert_eq!(miners["page_size"], PAGE_SIZE);
    assert_eq!(miners["accepted_shares_total"], 0);
    assert_eq!(miners["rejected_shares_total"], 0);
    assert_eq!(miners["miners"], serde_json::json!([]));
}

#[tokio::test]
async fn the_miners_json_carries_the_pools_share_totals() {
    let (state, _store, _metrics) = build_state(None, None).await;
    state
        .metrics_handle
        .increment_worker_count("bchtest:qrt".to_string(), "rig".to_string())
        .await
        .expect("authorize worker");
    let share = SimplePplnsShare {
        user_id: 1,
        difficulty: 100,
        btcaddress: Some("bchtest:qrt".to_string()),
        workername: Some("rig".to_string()),
        n_time: 1_000,
        job_id: "job".to_string(),
        extranonce2: "extra".to_string(),
        nonce: "nonce".to_string(),
    };
    state
        .metrics_handle
        .record_share_accepted(share, 110)
        .await
        .expect("record share");
    state
        .metrics_handle
        .record_share_rejected()
        .await
        .expect("record rejection");
    let (status, body, _) = get(&state, "/miners").await;
    assert_eq!(status, StatusCode::OK);
    let miners: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(miners["accepted_shares_total"], 1);
    assert_eq!(miners["rejected_shares_total"], 1);
}

#[tokio::test]
async fn a_public_node_opens_the_miners_and_the_network() {
    let (state, _store, _metrics) = build_state(Some(("operator", "secret-token")), None).await;
    let (status, _, _) = get_with(&state, "/miners", public()).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = get_with(&state, "/network", public()).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = get(&state, "/miners").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[test]
fn a_miner_row_serializes_as_the_wasm_app_reads_it() {
    // p2poolv2_web's `LocalMiner` and `Worker` decode these names.
    let row = MinerRow {
        address: "bchtest:q".to_string(),
        workers: vec![WorkerRow {
            name: "rig".to_string(),
            active: true,
            accepted_work: 10,
            best_share: 5,
            last_share_at: 9,
            hashrate: Some(2.0),
            on_old_jobs: Some(OnOldJobs {
                since: 7,
                coinbase_size: Some(6_255),
            }),
        }],
        accepted_work: 10,
        best_share: 5,
        last_share_at: 9,
        payout_fraction: None,
        hashrate: None,
    };
    assert_eq!(
        serde_json::to_value(&row).unwrap(),
        serde_json::json!({
            "address": "bchtest:q",
            "workers": [{
                "name": "rig",
                "active": true,
                "accepted_work": 10,
                "best_share": 5,
                "last_share_at": 9,
                "hashrate": 2.0,
                "on_old_jobs": { "since": 7, "coinbase_size": 6_255 }
            }],
            "accepted_work": 10,
            "best_share": 5,
            "last_share_at": 9,
            "payout_fraction": null,
            "hashrate": null
        })
    );
}

#[test]
fn online_counts_count_active_workers() {
    let miner = |active: &[bool]| MinerRow {
        address: "bchtest:q".to_string(),
        workers: active
            .iter()
            .map(|active| WorkerRow {
                name: "rig".to_string(),
                active: *active,
                accepted_work: 1,
                best_share: 1,
                last_share_at: 1,
                hashrate: None,
                on_old_jobs: None,
            })
            .collect(),
        accepted_work: 1,
        best_share: 1,
        last_share_at: 1,
        payout_fraction: None,
        hashrate: None,
    };
    let miners = [miner(&[true, false, true]), miner(&[false]), miner(&[])];
    assert_eq!(online_counts(&miners), (1, 2));
}

#[test]
fn online_counts_from_metrics_counts_the_same_way_as_online_counts() {
    // One miner with two workers, one of them active, and one miner whose
    // only worker is idle: the metrics-side counts must read (1, 1) as
    // the row-based counts do.
    let active_worker = Worker {
        active: true,
        ..Worker::default()
    };
    let idle_worker = Worker {
        active: false,
        ..Worker::default()
    };
    let mut busy_user = User::default();
    busy_user.workers.insert("rig-a".to_string(), active_worker);
    busy_user.workers.insert("rig-b".to_string(), idle_worker);
    let mut quiet_user = User::default();
    quiet_user
        .workers
        .insert("rig-c".to_string(), Worker::default());
    let mut metrics = metrics::PoolMetrics::default();
    metrics.users.insert("miner1".to_string(), busy_user);
    metrics.users.insert("miner2".to_string(), quiet_user);

    // The same two miners as rows: the first with an active and an idle
    // worker, the second with only an idle one.
    let miner = |active: &[bool]| MinerRow {
        address: "bchtest:q".to_string(),
        workers: active
            .iter()
            .enumerate()
            .map(|(index, active)| WorkerRow {
                name: format!("rig-{index}"),
                active: *active,
                accepted_work: 1,
                best_share: 1,
                last_share_at: 1,
                hashrate: None,
                on_old_jobs: None,
            })
            .collect(),
        accepted_work: 1,
        best_share: 1,
        last_share_at: 1,
        payout_fraction: None,
        hashrate: None,
    };
    let rows = [miner(&[true, false]), miner(&[false])];
    assert_eq!(online_counts(&rows), (1, 1));
    assert_eq!(online_counts_from_metrics(&metrics), online_counts(&rows));
}

#[test]
fn a_looked_up_miner_matches_either_spelling() {
    let miner = MinerRow {
        address: "qpayout".to_string(),
        workers: Vec::new(),
        accepted_work: 0,
        best_share: 0,
        last_share_at: 0,
        payout_fraction: None,
        hashrate: None,
    };
    assert!(is_looked_up_miner(&miner, "qpayout", None));
    assert!(is_looked_up_miner(
        &miner,
        "bchtest:qpayout",
        Some("qpayout")
    ));
    assert!(!is_looked_up_miner(
        &miner,
        "bchtest:qpayout",
        Some("bchtest:qpayout")
    ));
}

#[tokio::test]
async fn the_overview_recent_shares_stop_at_five_heights() {
    let (state, _store, _metrics) = build_state(None, None).await;
    build_confirmed_test_chain(&state.chain_store_handle, 30).await;
    let (status, body, _) = get(&state, "/dashboard").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        recent_share_row_heights(&body),
        vec![30, 29, 28, 27, 26],
        "the overview lists the five newest heights, newest first"
    );
}

/// A share whose header meets the target it claims is not yet a block: BCHN
/// may ask for another target, or have taken the block of another share. The
/// header of regtest's genesis block meets its own.
#[tokio::test]
async fn only_a_share_whose_block_bchn_accepted_is_marked_as_a_block() {
    let (state, _store, _metrics) = build_state(None, None).await;
    let genesis_share = genesis_for_tests();
    state
        .chain_store_handle
        .init_or_setup_genesis(genesis_share.clone())
        .await
        .unwrap();
    let mut not_accepted = TestShareBlockBuilder::new()
        .prev_share_blockhash(genesis_share.block_hash().to_string())
        .build();
    not_accepted.header.bitcoin_header = genesis_block(bitcoin::Network::Regtest).header;
    confirm_share(&state, &not_accepted).await;
    let accepted = TestShareBlockBuilder::new()
        .prev_share_blockhash(not_accepted.block_hash().to_string())
        .build();
    confirm_share(&state, &accepted).await;
    state
        .chain_store_handle
        .record_accepted_found_block(FoundBlock {
            bitcoin_height: accepted.header.bitcoin_height,
            bitcoin_blockhash: accepted.header.bitcoin_header.block_hash(),
            share_blockhash: accepted.block_hash(),
            bitcoin_time: accepted.header.bitcoin_header.time,
            miner_bitcoin_address: "miner".to_string(),
            effort: None,
        })
        .await
        .unwrap();

    let (_, shares, _) = get(&state, "/dashboard/shares").await;
    assert_eq!(shares.matches("class=\"badge-block\"").count(), 1);
    let (_, overview, _) = get(&state, "/dashboard").await;
    assert_eq!(overview.matches("class=\"badge-block\"").count(), 1);
    let share_page = pages::share_href(&not_accepted.block_hash().to_string());
    let (_, share, _) = get(&state, &share_page).await;
    assert!(!share.contains("found a block"));
    let share_page = pages::share_href(&accepted.block_hash().to_string());
    let (_, share, _) = get(&state, &share_page).await;
    let block = accepted.header.bitcoin_header.block_hash().to_string();
    let block_page = pages::block_href(&block);
    assert!(share.contains(&format!("href=\"{block_page}\">found a block</a>")));
}

/// The block of an uncle pays the pool like any other, so its row has the
/// mark too. Its first address is where the uncle is paid.
#[tokio::test]
async fn an_uncles_row_has_its_own_block_and_payout_address() {
    let (state, _store, _metrics) = build_state(None, None).await;
    let genesis_share = genesis_for_tests();
    state
        .chain_store_handle
        .init_or_setup_genesis(genesis_share.clone())
        .await
        .unwrap();
    let share1 = TestShareBlockBuilder::new()
        .prev_share_blockhash(genesis_share.block_hash().to_string())
        .build();
    confirm_share(&state, &share1).await;
    let uncle = TestShareBlockBuilder::new()
        .prev_share_blockhash(genesis_share.block_hash().to_string())
        .miner_pubkey(PUBKEY_2G)
        .nonce(0xe9695799)
        .build();
    confirm_share(&state, &uncle).await;
    let share2 = TestShareBlockBuilder::new()
        .prev_share_blockhash(share1.block_hash().to_string())
        .uncles(vec![uncle.block_hash()])
        .build();
    confirm_share(&state, &share2).await;
    state
        .chain_store_handle
        .record_accepted_found_block(FoundBlock {
            bitcoin_height: uncle.header.bitcoin_height,
            bitcoin_blockhash: uncle.header.bitcoin_header.block_hash(),
            share_blockhash: uncle.block_hash(),
            bitcoin_time: uncle.header.bitcoin_header.time,
            miner_bitcoin_address: "miner".to_string(),
            effort: None,
        })
        .await
        .unwrap();

    let (_, shares, _) = get(&state, "/dashboard/shares").await;

    assert_eq!(shares.matches("class=\"badge-block\"").count(), 1);
    let (_, row) = shares.split_once("class=\"uncle-row\"").unwrap();
    let (row, _) = row.split_once("</tr>").unwrap();
    assert!(row.contains("class=\"badge-block\""));
    let (_, addresses) = row.split_once("/dashboard/miner?address=").unwrap();
    let payout_address = uncle.header.miner_bitcoin_address.to_string();
    assert!(addresses.starts_with(&payout_address));
}

/// An uncle is on no chain itself, so its page leads to the share that is.
#[tokio::test]
async fn an_uncles_page_leads_to_the_share_that_includes_it() {
    let (state, _store, _metrics) = build_state(None, None).await;
    let genesis_share = genesis_for_tests();
    state
        .chain_store_handle
        .init_or_setup_genesis(genesis_share.clone())
        .await
        .unwrap();
    let share1 = TestShareBlockBuilder::new()
        .prev_share_blockhash(genesis_share.block_hash().to_string())
        .build();
    confirm_share(&state, &share1).await;
    let uncle = TestShareBlockBuilder::new()
        .prev_share_blockhash(genesis_share.block_hash().to_string())
        .nonce(0xe9695799)
        .build();
    confirm_share(&state, &uncle).await;
    let share2 = TestShareBlockBuilder::new()
        .prev_share_blockhash(share1.block_hash().to_string())
        .uncles(vec![uncle.block_hash()])
        .build();
    let uncle_page = pages::share_href(&uncle.block_hash().to_string());
    let share2_page = pages::share_href(&share2.block_hash().to_string());

    let (_, before, _) = get(&state, &uncle_page).await;
    confirm_share(&state, &share2).await;
    let (_, after, _) = get(&state, &uncle_page).await;
    let (_, nephew, _) = get(&state, &share2_page).await;

    assert!(before.contains("<span class=\"panel-note\">valid, not on the share chain</span>"));
    assert!(after.contains("<span class=\"panel-note\">uncle</span>"));
    assert!(after.contains("Uncle of") && after.contains(&share2_page));
    assert!(nephew.contains("<span class=\"panel-note\">confirmed</span>"));
    assert!(!nephew.contains("Uncle of") && nephew.contains(&uncle_page));
}

#[tokio::test]
async fn the_overview_recent_shares_hold_five_rows_when_a_share_carries_an_uncle() {
    let (state, _store, _metrics) = build_state(None, None).await;
    let genesis_block = genesis_for_tests();
    state
        .chain_store_handle
        .init_or_setup_genesis(genesis_block.clone())
        .await
        .unwrap();
    let share1 = TestShareBlockBuilder::new()
        .prev_share_blockhash(genesis_block.block_hash().to_string())
        .build();
    confirm_share(&state, &share1).await;
    let share2 = TestShareBlockBuilder::new()
        .prev_share_blockhash(share1.block_hash().to_string())
        .build();
    confirm_share(&state, &share2).await;
    let share3 = TestShareBlockBuilder::new()
        .prev_share_blockhash(share2.block_hash().to_string())
        .build();
    confirm_share(&state, &share3).await;
    // An off-chain sibling of share3: share4 names it as an uncle, the
    // shape a race between two miners leaves behind. Its nonce differs so
    // it does not hash to the same block as share3, its sibling.
    let uncle = TestShareBlockBuilder::new()
        .prev_share_blockhash(share2.block_hash().to_string())
        .nonce(0xe9695799)
        .build();
    confirm_share(&state, &uncle).await;
    let share4 = TestShareBlockBuilder::new()
        .prev_share_blockhash(share3.block_hash().to_string())
        .uncles(vec![uncle.block_hash()])
        .build();
    confirm_share(&state, &share4).await;
    let share5 = TestShareBlockBuilder::new()
        .prev_share_blockhash(share4.block_hash().to_string())
        .build();
    confirm_share(&state, &share5).await;
    let share6 = TestShareBlockBuilder::new()
        .prev_share_blockhash(share5.block_hash().to_string())
        .build();
    confirm_share(&state, &share6).await;
    let share7 = TestShareBlockBuilder::new()
        .prev_share_blockhash(share6.block_hash().to_string())
        .build();
    confirm_share(&state, &share7).await;

    let (status, body, _) = get(&state, "/dashboard").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        recent_share_row_heights(&body),
        vec![7, 6, 5, 4, 3],
        "the overview holds five rows, dropping share3's row to keep the uncle under share4"
    );
    assert_eq!(
        recent_share_row_is_uncle(&body),
        vec![false, false, false, false, true],
        "the kept fifth row is the uncle, directly under the share that includes it"
    );
    assert_eq!(
        body.matches("class=\"uncle-row\"").count(),
        1,
        "the overview renders the uncle once"
    );

    let (status, body, _) = get(&state, "/dashboard/shares").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        recent_share_row_heights(&body),
        vec![7, 6, 5, 4, 3, 3, 2, 1, 0],
        "the shares page lists every height, the uncle under the share that includes it"
    );
    assert_eq!(
        recent_share_row_is_uncle(&body),
        vec![false, false, false, false, true, false, false, false, false],
        "the shares page keeps the uncle between share4 and share3"
    );
}

#[tokio::test]
async fn the_peers_page_is_served() {
    let (state, _store, _metrics) = build_state(None, None).await;
    let (status, body, _) = get(&state, "/dashboard/peers").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.starts_with("<!DOCTYPE html>"));
    assert!(body.contains("<h2>Peers"));
    assert!(!body.contains("<script"));
}

#[tokio::test]
async fn a_public_node_leaves_peer_addresses_out_of_peers_for_a_stranger() {
    let (state, _store, _metrics) = build_state(Some(("operator", "secret-token")), None).await;
    let (node_handle, peer_ids) = NodeHandle::new_for_test_with_peer_count(1);
    let state = Arc::new(AppState {
        node_handle,
        ..AppState::clone(&state)
    });
    let (status, body, _) = get_with(&state, "/peers", public()).await;
    assert_eq!(status, StatusCode::OK);
    let peers: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(peers[0]["peer_id"], peer_ids[0].as_str());
    assert_eq!(peers[0]["direction"], "Outbound");
    assert_eq!(peers[0]["ip"], serde_json::Value::Null);
    assert_eq!(peers[0]["address"], "");
}

#[tokio::test]
async fn a_public_node_shows_peer_addresses_in_peers_with_the_login() {
    let (state, _store, _metrics) = build_state(Some(("operator", "secret-token")), None).await;
    let (node_handle, _peer_ids) = NodeHandle::new_for_test_with_peer_count(1);
    let state = Arc::new(AppState {
        node_handle,
        ..AppState::clone(&state)
    });
    // b3BlcmF0b3I6c2VjcmV0LXRva2Vu is base64 for operator:secret-token.
    let (status, body, _) = get_with_headers(
        &state,
        "/peers",
        public(),
        &[("authorization", "Basic b3BlcmF0b3I6c2VjcmV0LXRva2Vu")],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let peers: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(peers[0]["ip"], "127.0.0.1");
    assert_eq!(peers[0]["address"], "/ip4/127.0.0.1/tcp/46884");
}

#[tokio::test]
async fn a_public_node_without_a_login_leaves_peer_addresses_out_of_peers() {
    let (state, _store, _metrics) = build_state(None, None).await;
    let (node_handle, _peer_ids) = NodeHandle::new_for_test_with_peer_count(1);
    let state = Arc::new(AppState {
        node_handle,
        ..AppState::clone(&state)
    });
    let (status, body, _) = get_with(&state, "/peers", public()).await;
    assert_eq!(status, StatusCode::OK);
    let peers: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(peers[0]["ip"], serde_json::Value::Null);
    assert_eq!(peers[0]["address"], "");
}

#[tokio::test]
async fn a_node_that_is_not_public_shows_peer_addresses_in_peers_without_a_login() {
    let (state, _store, _metrics) = build_state(None, None).await;
    let (node_handle, _peer_ids) = NodeHandle::new_for_test_with_peer_count(1);
    let state = Arc::new(AppState {
        node_handle,
        ..AppState::clone(&state)
    });
    let (status, body, _) = get(&state, "/peers").await;
    assert_eq!(status, StatusCode::OK);
    let peers: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(peers[0]["direction"], "Outbound");
    assert_eq!(peers[0]["ip"], "127.0.0.1");
    assert_eq!(peers[0]["address"], "/ip4/127.0.0.1/tcp/46884");
}

#[tokio::test]
async fn a_public_peers_page_leaves_peer_addresses_out_for_a_stranger() {
    let (state, _store, _metrics) = build_state(Some(("operator", "secret-token")), None).await;
    let (node_handle, _peer_ids) = NodeHandle::new_for_test_with_peer_count(1);
    let state = Arc::new(AppState {
        node_handle,
        ..AppState::clone(&state)
    });
    let (status, body, _) = get_with(&state, "/dashboard/peers", public()).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("1 connected"));
    assert!(body.contains("Outbound"));
    assert!(!body.contains("127.0.0.1"));
}

#[tokio::test]
async fn a_public_peers_page_shows_peer_addresses_with_the_login() {
    let (state, _store, _metrics) = build_state(Some(("operator", "secret-token")), None).await;
    let (node_handle, _peer_ids) = NodeHandle::new_for_test_with_peer_count(1);
    let state = Arc::new(AppState {
        node_handle,
        ..AppState::clone(&state)
    });
    // b3BlcmF0b3I6c2VjcmV0LXRva2Vu is base64 for operator:secret-token.
    let (status, body, _) = get_with_headers(
        &state,
        "/dashboard/peers",
        public(),
        &[("authorization", "Basic b3BlcmF0b3I6c2VjcmV0LXRva2Vu")],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("127.0.0.1:46884"));
}

#[tokio::test]
async fn a_public_overview_leaves_peer_addresses_out_for_a_stranger() {
    let (state, _store, _metrics) = build_state(Some(("operator", "secret-token")), None).await;
    let (node_handle, _peer_ids) = NodeHandle::new_for_test_with_peer_count(1);
    let state = Arc::new(AppState {
        node_handle,
        ..AppState::clone(&state)
    });
    let (status, body, _) = get_with(&state, "/dashboard", public()).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("1 connected"));
    assert!(!body.contains("127.0.0.1"));
}

#[tokio::test]
async fn the_overview_links_to_the_shares_page_instead_of_a_pager() {
    let (state, _store, _metrics) = build_state(None, None).await;
    build_confirmed_test_chain(&state.chain_store_handle, 8).await;
    let (status, body, _) = get(&state, "/dashboard").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("href=\"/dashboard/shares\""));
    assert!(body.contains("More found shares"));
    assert!(!body.contains("<tr class=\"\" id="));
    assert!(!body.contains("page="));
    assert!(!body.contains("rel=\"prev\""));
}

#[tokio::test]
async fn the_overview_ignores_its_page_parameter() {
    let (state, _store, _metrics) = build_state(None, None).await;
    build_confirmed_test_chain(&state.chain_store_handle, 8).await;
    let (_, plain, _) = get(&state, "/dashboard").await;
    let (status, paged, _) = get(&state, "/dashboard?page=999").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        recent_share_row_heights(&paged),
        recent_share_row_heights(&plain),
        "the overview shows the same recent shares on every request"
    );
    assert_eq!(recent_share_row_heights(&paged), vec![8, 7, 6, 5, 4]);
}

/// One stored hashrate sample stamped `time`, with this node's rate on it.
fn local_sample(time: u64, local: f64) -> Sample {
    Sample {
        time,
        pool: None,
        local: Some(local),
        network: None,
        miners: None,
        workers: None,
    }
}

/// The Node hashrate card's value: it sits after the card's label, before
/// the next card opens.
fn node_hashrate_value(body: &str) -> &str {
    let card = body
        .split(r#"class="kpi-label">Node hashrate"#)
        .nth(1)
        .expect("overview has a Node hashrate card");
    let (_, value) = card
        .split_once(r#"class="kpi-value kpi-value-local">"#)
        .expect("the card carries its value");
    value
        .split_once('<')
        .map(|(value, _)| value)
        .expect("the value closes")
}

#[tokio::test]
async fn the_node_hashrate_card_drops_a_sample_older_than_the_window() {
    let (state, _store, _metrics) = build_state(None, None).await;
    // A miner stopped and the sample froze on its last decay value; the
    // card must drop it rather than carry it past the window it measures
    // (the live rate is None with no submissions at all) and show zero.
    let history = Arc::new(HashrateHistory::default());
    history.load(vec![local_sample(unix_now() - 1200, 37.3e9)]);
    let (status, body, _) =
        get_with_history(&state, "/dashboard", WebOptions::default(), history, &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        node_hashrate_value(&body),
        "0.00 H/s",
        "a sample outside the submission window cannot stand in for the live rate"
    );
}

#[tokio::test]
async fn the_node_hashrate_card_shows_zero_when_no_rate_is_known() {
    let (state, _store, _metrics) = build_state(None, None).await;
    // No submissions and an empty history: the live rate is None, and the
    // card prints zero instead of the dash.
    let (status, body, _) = get(&state, "/dashboard").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(node_hashrate_value(&body), "0.00 H/s");
}

#[tokio::test]
async fn the_node_hashrate_card_still_falls_back_inside_the_window() {
    let (state, _store, _metrics) = build_state(None, None).await;
    // Before the first sample lands the ring is empty and the card reads
    // the live rate; this is the gap the sample fallback bridges, for a
    // sample young enough to still describe the window.
    let history = Arc::new(HashrateHistory::default());
    history.load(vec![local_sample(unix_now() - 120, 37.3e9)]);
    let (status, body, _) =
        get_with_history(&state, "/dashboard", WebOptions::default(), history, &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        node_hashrate_value(&body),
        "37.3 GH/s",
        "a sample inside the submission window keeps the card alive"
    );
}

#[tokio::test]
async fn the_shares_page_paces_the_whole_chain() {
    let (state, _store, _metrics) = build_state(None, None).await;
    build_confirmed_test_chain(&state.chain_store_handle, 30).await;
    let (status, body, _) = get(&state, "/dashboard/shares").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        recent_share_row_heights(&body),
        (6..=30).rev().collect::<Vec<u32>>(),
        "the first page holds twenty-five heights, newest first"
    );
    assert!(body.contains("Page 1 of 2"));
    assert!(body.contains("/dashboard/shares?page=2"));
    let (_, second, _) = get(&state, "/dashboard/shares?page=2").await;
    assert_eq!(
        recent_share_row_heights(&second),
        vec![5, 4, 3, 2, 1, 0],
        "the second page carries the rest down to genesis"
    );
    assert!(second.contains("Page 2 of 2"));
}

/// The height at the top of the overview and the first row of its shares.
#[tokio::test]
async fn a_new_share_lights_up() {
    let (state, _store, _metrics) = build_state(None, None).await;
    build_confirmed_test_chain(&state.chain_store_handle, 3).await;
    let (_, body, _) = get(&state, "/dashboard").await;
    assert!(body.contains("<p class=\"kpi-value just-in\">3</p>"));
    assert!(body.contains("<div class=\"panel just-in\"><h2>Shares"));
}

/// The Sharechain tab's day-long series must reach the window's oldest end
/// on a live chain: one share every ideal second means a day plus the
/// trailing hour is 9_000 shares, well past any count the walk may cap at.
#[tokio::test]
async fn the_sharechain_tab_reads_a_full_day_at_the_ideal_share_interval() {
    let (state, _store, _metrics) = build_state(None, None).await;
    let window_secs = 86_400u64;
    let interval = ideal_block_time();
    let length = ((window_secs + 3600) / u64::from(interval)) as u32;
    seed_confirmed_test_chain(
        &state.chain_store_handle,
        length,
        unix_now() as u32,
        interval,
    )
    .await;
    // A minute-spaced ring across the whole window, as the history holds.
    let newest = unix_now();
    let mut samples: Vec<Sample> = Vec::with_capacity((window_secs / 60) as usize + 1);
    let mut stamp = newest - window_secs;
    while stamp <= newest {
        samples.push(local_sample(stamp, 1.0e9));
        stamp += 60;
    }
    let history = Arc::new(HashrateHistory::default());
    history.load(samples);
    let (status, body, _) = get_with_history(
        &state,
        "/sharechain?window=86400",
        WebOptions::default(),
        history,
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let series: serde_json::Value = serde_json::from_str(&body).unwrap();
    let height = series["height"].as_array().expect("height series");
    assert!(
        height.len() > 1400,
        "the day-long series holds about a point per minute, got {}",
        height.len()
    );
    let first_time = height[0]["time"].as_u64().expect("point time");
    assert!(
        newest - first_time >= window_secs - 120,
        "the series starts at the window's oldest end: first point {first_time}, now {newest}"
    );
}

/// The walk stops at the window plus the trailing hour rather than reading
/// back through every share: an hour's tab collects about 720 ideal-interval
/// shares plus one batch of slack, never the count ceiling.
#[tokio::test]
async fn the_sharechain_walk_stops_at_the_window_plus_the_trailing_hour() {
    let (state, _store, _metrics) = build_state(None, None).await;
    let interval = ideal_block_time();
    let length = ((86_400 + 3600) / u64::from(interval)) as u32;
    seed_confirmed_test_chain(
        &state.chain_store_handle,
        length,
        unix_now() as u32,
        interval,
    )
    .await;
    let tip = state.tip_height().expect("the seeded chain has a tip");
    let (series, end) = share_series(state.as_ref(), tip, 3600);
    assert_eq!(end, WalkEnd::Window);
    assert!(
        series.len() >= 700,
        "an hour plus its trailing hour reaches about 720 ideal-interval shares, got {}",
        series.len()
    );
    assert!(
        series.len() <= 1000,
        "the walk stops at the window plus the trailing hour plus one page of slack, got {}",
        series.len()
    );
}

/// The count ceiling is sized from the chain itself: full retention at the
/// ideal share interval, so the time stop always decides on a real chain.
#[test]
fn the_share_series_ceiling_covers_full_retention_at_the_ideal_interval() {
    let shares_over_retention = RETENTION_SECS / u64::from(ideal_block_time());
    let ceiling = u64::from(SHARE_SERIES_MAX);
    assert!(
        ceiling > shares_over_retention,
        "ceiling {ceiling} must cover the {shares_over_retention} shares of full retention"
    );
    assert!(
        ceiling < shares_over_retention * 2,
        "ceiling {ceiling} stays within a factor of two of the retention count"
    );
}

#[tokio::test]
async fn the_shares_page_without_a_chain_says_so() {
    let (state, _store, _metrics) = build_state(None, None).await;
    let (status, body, _) = get(&state, "/dashboard/shares").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("No confirmed shares yet."));
    assert!(!body.contains("rel=\"prev\""));
}

/// A node that still reads the share chain has not come to the pool's blocks.
#[tokio::test]
async fn the_blocks_page_without_a_block_speaks_for_this_node_alone() {
    let (state, _store, _metrics) = build_state(None, None).await;
    let (status, body, _) = get(&state, "/dashboard/blocks").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("This node knows of no block found by the pool yet."));
}

#[tokio::test]
async fn the_series_toggles_read_their_query_parameters() {
    let (state, _store, _metrics) = build_state(None, None).await;
    let (status, body, _) = get(&state, "/dashboard?pool=0").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("class=\"legend-chip off\""));
    assert!(body.contains("aria-pressed=\"false\""));
    // The pool chip is off: its link turns it back on by omitting the
    // parameter, the node chip still flips node.
    assert!(body.contains("/dashboard?range=24h#chart\">"));
    assert!(body.contains("/dashboard?range=24h&amp;pool=0&amp;node=0#chart\""));
}

/// The genesis share has no parent, so its page links to none: the all-zero
/// hash a genesis header carries is no share, and a link to it is a dead one.
#[tokio::test]
async fn the_genesis_share_page_links_to_no_parent() {
    let (state, _store, _metrics) = build_state(None, None).await;
    let genesis_block = genesis_for_tests();
    state
        .chain_store_handle
        .init_or_setup_genesis(genesis_block.clone())
        .await
        .unwrap();

    let (status, body, _) = get(
        &state,
        &format!("/dashboard/share/{}", genesis_block.block_hash()),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert!(
        !body.contains(&format!("/dashboard/share/{}", "0".repeat(64))),
        "the genesis share page links to no parent: {body}"
    );
}

mod browser;
mod give_shares;
mod login;
pub(super) mod out_of_band;
mod visitors;

/// Every page, the operator's too, tells the browser to run no script and
/// to load nothing from elsewhere; the JSON routes say nothing of the kind.
#[tokio::test]
async fn the_pages_forbid_the_browser_what_they_do_not_need() {
    let (state, _store, _metrics) = build_state(None, None).await;

    let (_, _, overview) = get(&state, "/dashboard").await;
    let policy = overview[header::CONTENT_SECURITY_POLICY].to_str().unwrap();
    assert!(policy.starts_with("default-src 'none'; style-src 'self';"));
    assert!(policy.contains(" frame-src wc: wiz: bch-cc-v1:;"));
    assert!(policy.ends_with("frame-ancestors 'none'"));
    assert!(!policy.contains("unsafe"));
    assert!(policy.contains("; form-action 'self';"));
    assert_eq!(overview[header::REFERRER_POLICY], "same-origin");
    assert_eq!(overview[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    assert_eq!(overview[header::X_FRAME_OPTIONS], "DENY");

    let (_, _, not_found) = get(&state, "/dashboard/share/nothing").await;
    assert!(not_found.contains_key(header::CONTENT_SECURITY_POLICY));
    let (_, _, signin) = get(&state, "/signin").await;
    assert!(signin.contains_key(header::CONTENT_SECURITY_POLICY));
    //* The logo has its colours from its own <style>.
    let (_, _, logo) = get(&state, "/dashboard/assets/logo-circle.svg").await;
    assert!(!logo.contains_key(header::CONTENT_SECURITY_POLICY));
    let (_, _, health) = get(&state, "/health").await;
    assert!(!health.contains_key(header::CONTENT_SECURITY_POLICY));
}

/// A crawler that keeps to the rules is told so in plain text, and everything
/// they do not name is closed to it.
#[tokio::test]
async fn search_engines_are_told_what_they_may_read() {
    let (state, _store, _metrics) = build_state(None, None).await;

    let (status, robots, headers) = get(&state, "/robots.txt").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_TYPE], "text/plain; charset=utf-8");
    assert!(robots.starts_with("User-agent: *\n"), "{robots}");
    assert!(robots.ends_with("\nDisallow: /\n"), "{robots}");
}

/// A status that is not good leads the overview, and is the one
/// `/node_status` gives.
#[tokio::test]
async fn the_overview_opens_with_the_nodes_status() {
    let (state, _store, _metrics) = build_state(None, Some(BchShareNetwork::Chipnet)).await;
    state
        .chain_store_handle
        .init_or_setup_genesis(genesis_for_tests())
        .await
        .unwrap();

    let (_, page, _) = get(&state, "/dashboard").await;
    let (status, answer, _) = get(&state, "/node_status").await;

    assert_eq!(status, StatusCode::OK);
    let answer: serde_json::Value = serde_json::from_str(&answer).unwrap();
    assert_eq!(answer["share_chain"]["height"], 0);
    assert_eq!(answer["checks"][1]["label"], "Share chain");
    assert_eq!(answer["checks"][1]["value"], "No shares yet");
    let panel = page.find("Node status").expect("the panel");
    assert!(panel < page.find("Pool hashrate").expect("the first card"));
    assert!(page.contains("No shares yet"));
}

/// Send `body` as the settings builder's form, with `headers`.
async fn post_settings(
    state: &Arc<AppState>,
    body: &'static str,
    headers: &[(&str, &str)],
) -> (StatusCode, String) {
    let app = build_router_with_history(
        Arc::clone(state),
        state.app_config.clone(),
        Arc::new(HashrateHistory::default()),
        WebOptions::default(),
    );
    let mut builder = Request::builder()
        .method("POST")
        .uri("/dashboard/help")
        .header(header::HOST, "pool.example.org:46884")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let response = app
        .oneshot(builder.body(Body::from(body)).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

/// The form comes back as it was sent, with the settings under it.
#[tokio::test]
async fn the_help_page_builds_a_miners_settings() {
    let (state, _store, _metrics) = build_state(None, Some(BchShareNetwork::Chipnet)).await;

    let (status, _, _) = get(&state, "/dashboard/help").await;
    let (_, first_visit, _) = get(&state, "/dashboard/help").await;
    let (sent, answer) = post_settings(
        &state,
        "device=sv1&templates=other_node&jd_mode=full_template&worker=rig7\
         &payout=bchtest%3Aqr7fzmep8g7h7ymfxy74lgc0v950j3r295pdnvy3hr",
        &[("sec-fetch-site", "same-origin")],
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert!(first_visit.contains(r#"action="/dashboard/help#your-settings""#));
    assert!(!first_visit.contains("settings-answer"));
    assert_eq!(sent, StatusCode::OK);
    assert!(answer.contains(r#"id="your-settings"><h3>Your settings</h3>"#));
    assert!(answer.contains(r#"value="sv1" checked"#));
    assert!(answer.contains(r#"value="other_node" checked"#));
    assert!(answer.contains(r#"value="full_template" checked"#));
    assert!(answer.contains("--upstream pool.example.org:"));
    assert!(answer.contains(
        "--upstream-user bchtest:qr7fzmep8g7h7ymfxy74lgc0v950j3r295pdnvy3hr.rig7,p2p=&lt;share address&gt; \
         --job-declaration full"
    ));
    assert!(answer.contains(
        "/dashboard/miner?address=bchtest:qr7fzmep8g7h7ymfxy74lgc0v950j3r295pdnvy3hr\">Your miner's page</a>"
    ));
}

/// What is wrong stands with the settings, below the form.
#[tokio::test]
async fn the_settings_builder_marks_the_field_that_is_wrong() {
    let (state, _store, _metrics) = build_state(None, Some(BchShareNetwork::Chipnet)).await;

    let (_, answer) = post_settings(
        &state,
        "worker=rig%201&payout=bchtest%3Aqr7fzmep8g7h7ymfxy74lgc0v950j3r295pdnvy3hr",
        &[("sec-fetch-site", "same-origin")],
    )
    .await;

    assert!(answer.contains(
        r#"value="rig 1" placeholder="rig1" maxlength="50" autocomplete="off" autocapitalize="off" spellcheck="false" aria-invalid="true" aria-describedby="worker-problem""#
    ));
    assert_eq!(answer.matches("aria-invalid").count(), 1);
    assert!(answer.contains(r#"role="alert" id="worker-problem">A worker name has only"#));
}

#[tokio::test]
async fn the_settings_builder_escapes_what_was_typed() {
    let (state, _store, _metrics) = build_state(None, Some(BchShareNetwork::Chipnet)).await;

    let (_, answer) = post_settings(&state, "share_owner=%22%3E%3Ci%3E", &[]).await;

    assert!(answer.contains("value=\"&quot;&gt;&lt;i&gt;\""));
    assert!(!answer.contains("<i>"));
}

/// A Bitcoin miner's share address is a script of its own, not another
/// spelling of a wallet's key.
#[tokio::test]
async fn a_bitcoin_node_has_no_settings_builder() {
    let (state, _store, _metrics) = build_state(None, None).await;

    let (status, body, _) = get(&state, "/dashboard/help").await;

    assert_eq!(status, StatusCode::OK);
    assert!(!body.contains("name=\"share_owner\""));
    assert!(!body.contains("name=\"payout\""));
}

/// A page elsewhere could send the form with an address of its own, and the
/// answer would look like this node's word.
#[tokio::test]
async fn the_settings_builder_refuses_a_form_from_another_site() {
    let (state, _store, _metrics) = build_state(None, Some(BchShareNetwork::Chipnet)).await;
    let form = "payout=bchtest%3Aqr7fzmep8g7h7ymfxy74lgc0v950j3r295pdnvy3hr";

    //* A browser from before Sec-Fetch-Site names only where the form is from,
    //* and none sends that header to an address without HTTPS.
    for headers in [
        &[("sec-fetch-site", "cross-site")][..],
        &[("origin", "https://elsewhere.example")],
        &[("origin", "http://pool.example.org:80")],
        &[("origin", "null")],
    ] {
        let (status, answer) = post_settings(&state, form, headers).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{headers:?}");
        assert!(!answer.contains("qr7fzmep8g7h7ymfxy74lgc0v950j3r295pdnvy3hr"));
    }
    let own = [("origin", "http://pool.example.org:46884")];
    let (status, _) = post_settings(&state, form, &own).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn the_settings_builder_names_a_form_it_cannot_read() {
    let (state, _store, _metrics) = build_state(None, Some(BchShareNetwork::Chipnet)).await;

    let (status, answer) = post_settings(&state, "device=sv3", &[]).await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(answer.contains("site-header"));
}
