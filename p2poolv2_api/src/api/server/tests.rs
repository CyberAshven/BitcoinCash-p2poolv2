use super::*;
use crate::api::dashboard::unix_now;
use axum::extract::State;

#[test]
fn test_work_to_f64() {
    // Little-endian bytes for 256 (0x0100).
    let mut le = [0u8; 32];
    le[1] = 1;
    assert_eq!(work_to_f64(bitcoin::Work::from_le_bytes(le)), 256.0);

    // 65536 (0x010000) is larger.
    let mut le_larger = [0u8; 32];
    le_larger[2] = 1;
    let larger = bitcoin::Work::from_le_bytes(le_larger);
    assert_eq!(work_to_f64(larger), 65536.0);
    assert!(work_to_f64(larger) > work_to_f64(bitcoin::Work::from_le_bytes(le)));
}

use base64::Engine;
use bitcoin::blockdata::constants::genesis_block;
use bitcoin::hashes::Hash;
use bitcoin::{Amount, Network, TxOut};
use p2poolv2_lib::accounting::payout::simple_pplns::SimplePplnsShare;
use p2poolv2_lib::accounting::stats::metrics;
use p2poolv2_lib::address::share_owner::ShareOwner;
use p2poolv2_lib::config::BitcoinCashNetwork;
use p2poolv2_lib::monitoring_events::create_monitoring_event_channel;
use p2poolv2_lib::shares::bch_asert::BchAsert;
use p2poolv2_lib::shares::bch_headers::KnownBchHeader;
use p2poolv2_lib::shares::share_block::ShareBlock;
use p2poolv2_lib::shares::weak_pool::{WeakPool, WeakShareSource};
use p2poolv2_lib::store::found_block::EffortSnapshot;
use p2poolv2_lib::stratum::work::block_template::BlockTemplate;
use p2poolv2_lib::stratum::work::coinbase::parse_address;
use p2poolv2_lib::stratum::work::tracker::start_tracker_actor;
use p2poolv2_lib::test_utils::{
    TestShareBlockBuilder, build_confirmed_test_chain, setup_test_bitcoin_cash_chain_store_handle,
    setup_test_chain_store_handle, store_test_header_chain, test_weak_share_on,
};
use std::collections::HashMap;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::str::FromStr;
use std::sync::Arc;
use tokio::net::TcpListener;

/// Helper to build an AppState with the given NodeHandle for endpoint tests.
async fn build_test_state(node_handle: NodeHandle) -> (Arc<AppState>, tempfile::TempDir) {
    let (chain_store_handle, temp_dir) = setup_test_chain_store_handle(true).await;
    let state = build_test_state_on(node_handle, chain_store_handle).await;
    (state, temp_dir)
}

/// The same state on an already-built `chain_store_handle`, for tests that
/// need a specific network's store. The caller keeps the handle's temp dir
/// alive for as long as the state lives.
async fn build_test_state_on(
    node_handle: NodeHandle,
    chain_store_handle: ChainStoreHandle,
) -> Arc<AppState> {
    let metrics_temp = tempfile::tempdir().unwrap();
    let metrics_handle = metrics::start_metrics(metrics_temp.path().to_str().unwrap().to_string())
        .await
        .unwrap();
    let tracker_handle = start_tracker_actor();
    Arc::new(AppState {
        app_config: AppConfig {
            network: bitcoin::Network::Signet,
            cash_network: None,
            cors_allowed: false,
        },
        chain_store_handle,
        metrics_handle,
        tracker_handle,
        node_handle,
        monitoring_event_sender: create_monitoring_event_channel(),
        auth_user: None,
        auth_token: None,
        sv2_port: None,
        sv2_pubkey: None,
        node_fee_bp: 0,
        donation_bp: 0,
        miner_terms: MinerTerms::default(),
        pplns_window: None,
        out_of_band: None,
        store_reads: StoreReadLimit::new(MAX_CONCURRENT_STORE_READS, STORE_READ_WAIT),
        node_watch: NodeWatch::default(),
    })
}

#[tokio::test]
async fn test_metrics_endpoint_includes_p2p_health() {
    let node_handle = NodeHandle::new_for_test();
    let (state, _temp_dir) = build_test_state(node_handle).await;

    let exposition = metrics(State(state)).await;

    assert!(exposition.contains("# TYPE p2p_connected_peers gauge\np2p_connected_peers 0\n"));
    assert!(exposition.contains("p2p_connections_closed_unresponsive_total 0\n"));
}

#[tokio::test]
async fn test_metrics_endpoint_includes_the_weak_pool() {
    let (pool_store, _pool_dir) = setup_test_chain_store_handle(true).await;
    let (weak_pool, _relay_rx) = WeakPool::new(pool_store);
    let weak_share = test_weak_share_on(bitcoin::BlockHash::from_byte_array([7; 32]), 1);
    weak_pool.insert(weak_share.clone(), 3, WeakShareSource::Local);
    weak_pool.admit(weak_share.pow_hash(), WeakShareSource::Local);
    let (state, _temp_dir) =
        build_test_state(NodeHandle::new_for_test_with_weak_pool(weak_pool)).await;

    let exposition = metrics(State(state)).await;

    assert!(exposition.contains("# TYPE weak_pool_size gauge\nweak_pool_size 1\n"));
    assert!(exposition.contains("weak_shares_found_total 1\n"));
    assert!(exposition.contains("weak_shares_refused_total{reason=\"duplicate\"} 1\n"));
    assert!(exposition.contains("weak_shares_carried_by_node_total 0\n"));
    assert!(exposition.contains("weak_shares_carried_on_chain_total 0\n"));
}

#[tokio::test]
async fn test_metrics_endpoint_without_a_weak_pool_omits_its_series() {
    let (state, _temp_dir) = build_test_state(NodeHandle::new_for_test()).await;

    let exposition = metrics(State(state)).await;

    assert!(!exposition.contains("weak_pool_size"));
    assert!(!exposition.contains("weak_shares_refused_total"));
}

#[tokio::test]
async fn test_metrics_omits_store_series_when_store_reads_saturated() {
    let node_handle = NodeHandle::new_for_test();
    let (state, _temp_dir) = build_test_state(node_handle).await;
    state
        .chain_store_handle
        .init_or_setup_genesis(TestShareBlockBuilder::new().nonce(0xe9695791).build())
        .await
        .unwrap();

    //* One read slot with a short wait, held by the test, as when the
    //* API is already serving its limit of reads.
    let mut saturated_state = (*state).clone();
    saturated_state.store_reads = StoreReadLimit::new(1, Duration::from_millis(10));
    let _held = saturated_state
        .store_reads
        .permits()
        .acquire_owned()
        .await
        .unwrap();

    let exposition = metrics(State(Arc::new(saturated_state))).await;

    //* The scrape still answers with the series that need no store
    //* read, and leaves out the found blocks series it could not read.
    assert!(exposition.contains("p2p_connected_peers 0\n"));
    assert!(!exposition.contains("found_blocks_total"));
}

/// R is carried in units of 1/1024 and C likewise: 2048 is a ratio of 2,
/// 3072 a cap of 3.
#[test]
fn test_tip_weak_ratio_and_band_cap_exposition_reads_the_tip() {
    let mut tip = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .weak_ratio(2048)
        .build()
        .header;
    tip.band_cap = 3072;

    let exposition = tip_weak_ratio_and_band_cap_exposition(&tip);

    assert!(exposition.contains("# TYPE sharechain_weak_ratio gauge\nsharechain_weak_ratio 2\n"));
    assert!(exposition.contains("# TYPE sharechain_band_cap gauge\nsharechain_band_cap 3\n"));
}

#[test]
fn test_tip_weak_ratio_and_band_cap_exposition_is_empty_for_a_bitcoin_tip() {
    let tip = TestShareBlockBuilder::new().build().header;

    assert_eq!(tip_weak_ratio_and_band_cap_exposition(&tip), "");
}

#[test]
fn test_found_blocks_exposition_keeps_total_independent_of_rows() {
    let found_blocks = vec![FoundBlock {
        bitcoin_height: 840000,
        bitcoin_blockhash: bitcoin::BlockHash::from_str(
            "0000000000000000000320283a032748cef8227873ff4872689bf23f1cda83a5",
        )
        .unwrap(),
        share_blockhash: bitcoin::BlockHash::from_str(
            "00000000000000000001b4e3a8b6c1d2e3f405162738495a6b7c8d9e0f1a2b3c",
        )
        .unwrap(),
        bitcoin_time: 1713571767,
        miner_bitcoin_address: "bc1qxy2kgdygjrsqtzq2n0yrf2493p83kkfjhx0wlh".to_string(),
        effort: None,
    }];

    let exposition = found_blocks_exposition(&found_blocks, 101, Network::Bitcoin);

    assert!(exposition.contains("# TYPE found_blocks_total counter\nfound_blocks_total 101\n"));
    assert!(exposition.contains("# TYPE found_block_time_seconds gauge\n"));
    assert!(exposition.contains(
            "found_block_time_seconds{blockhash=\"0000000000000000000320283a032748cef8227873ff4872689bf23f1cda83a5\",height=\"840000\",miner=\"bc1qxy2kgdygjrsqtzq2n0yrf2493p83kkfjhx0wlh\",network=\"main\"} 1713571767\n"
        ));
    // A block accepted without a snapshot gets no effort line, so no query
    // reads its missing annotation as zero effort.
    assert!(exposition.contains("# TYPE found_block_effort gauge\n"));
    assert!(!exposition.contains("found_block_effort{"));
}

#[test]
fn test_found_blocks_exposition_labels_effort_of_annotated_blocks() {
    let found_blocks = vec![FoundBlock {
        bitcoin_height: 840000,
        bitcoin_blockhash: bitcoin::BlockHash::from_str(
            "0000000000000000000320283a032748cef8227873ff4872689bf23f1cda83a5",
        )
        .unwrap(),
        share_blockhash: bitcoin::BlockHash::from_str(
            "00000000000000000001b4e3a8b6c1d2e3f405162738495a6b7c8d9e0f1a2b3c",
        )
        .unwrap(),
        bitcoin_time: 1713571767,
        miner_bitcoin_address: "bc1qxy2kgdygjrsqtzq2n0yrf2493p83kkfjhx0wlh".to_string(),
        effort: Some(EffortSnapshot {
            work: 900_000.0,
            network_difficulty: Some(600_000.0),
        }),
    }];

    let exposition = found_blocks_exposition(&found_blocks, 1, Network::Bitcoin);

    assert!(exposition.contains(
            "found_block_effort{blockhash=\"0000000000000000000320283a032748cef8227873ff4872689bf23f1cda83a5\",height=\"840000\",miner=\"bc1qxy2kgdygjrsqtzq2n0yrf2493p83kkfjhx0wlh\",network=\"main\"} 1.5\n"
        ));
}

#[test]
fn test_found_blocks_exposition_with_no_blocks() {
    let exposition = found_blocks_exposition(&[], 0, Network::Testnet4);

    assert!(exposition.contains("found_blocks_total 0\n"));
    assert!(!exposition.contains("found_block_time_seconds{"));
    assert!(!exposition.contains("found_block_effort{"));
}

/// A pool block at `height`, with a hash and a time of its own.
fn found_block_at(height: u8) -> FoundBlock {
    FoundBlock {
        bitcoin_height: u64::from(height),
        bitcoin_blockhash: bitcoin::BlockHash::from_byte_array([height; 32]),
        share_blockhash: bitcoin::BlockHash::from_byte_array([0xee; 32]),
        bitcoin_time: 1_713_571_767 + u32::from(height),
        miner_bitcoin_address: "miner".to_string(),
        effort: None,
    }
}

/// The workers' series and the pages name this miner `bchtest:qr7f...`, and
/// the pages find it by no other spelling.
#[tokio::test]
async fn metrics_spell_the_finder_of_a_block_as_the_pages_do() {
    let (mut state, _temp_dir) = build_test_state(NodeHandle::new_for_test()).await;
    Arc::get_mut(&mut state).unwrap().app_config.cash_network = Some(BchShareNetwork::Chipnet);
    let mut found = found_block_at(1);
    found.miner_bitcoin_address = "n4YQoLK25P4RsJ2wJEpKnT6q2WGxt149rs".to_string();
    state
        .chain_store_handle
        .record_accepted_found_block(found)
        .await
        .unwrap();

    let exposition = metrics(State(state)).await;

    assert!(
        exposition.contains("miner=\"bchtest:qr7fzmep8g7h7ymfxy74lgc0v950j3r295pdnvy3hr\""),
        "{exposition}"
    );
}

#[tokio::test]
async fn test_metrics_limits_found_blocks_to_latest_100() {
    let (state, _temp_dir) = build_test_state(NodeHandle::new_for_test()).await;
    for height in 1..=101 {
        state
            .chain_store_handle
            .record_accepted_found_block(found_block_at(height))
            .await
            .unwrap();
    }

    let exposition = metrics(State(state)).await;

    assert!(exposition.contains("found_blocks_total 101\n"));
    assert_eq!(exposition.matches("found_block_time_seconds{").count(), 100);
    assert!(!exposition.contains("height=\"1\""));
    let lowest = exposition.find("height=\"2\"").unwrap();
    let highest = exposition.find("height=\"101\"").unwrap();
    assert!(lowest < highest);
}

#[test]
fn test_orphaned_blocks_exposition_lists_the_latest_100_and_counts_all() {
    let orphaned_blocks: Vec<FoundBlock> = (1..=101).map(found_block_at).collect();

    let exposition = orphaned_blocks_exposition(&orphaned_blocks, Network::Bitcoin);

    assert!(exposition.contains("orphaned_blocks_total 101\n"));
    assert_eq!(
        exposition.matches("orphaned_block_time_seconds{").count(),
        100
    );
    assert!(!exposition.contains("height=\"1\""));
    let lowest = exposition.find("height=\"2\"").unwrap();
    let highest = exposition.find("height=\"101\"").unwrap();
    assert!(lowest < highest);
}

#[test]
fn test_orphaned_blocks_exposition_lists_all_of_100() {
    let orphaned_blocks: Vec<FoundBlock> = (1..=100).map(found_block_at).collect();

    let exposition = orphaned_blocks_exposition(&orphaned_blocks, Network::Bitcoin);

    assert!(exposition.contains("orphaned_blocks_total 100\n"));
    assert_eq!(
        exposition.matches("orphaned_block_time_seconds{").count(),
        100
    );
    assert!(exposition.contains("height=\"1\""));
}

#[tokio::test]
async fn test_metrics_endpoint_exposes_found_blocks() {
    let node_handle = NodeHandle::new_for_test();
    let (state, _temp_dir) = build_test_state(node_handle).await;
    let genesis = TestShareBlockBuilder::new().nonce(0xe9695791).build();
    state
        .chain_store_handle
        .init_or_setup_genesis(genesis.clone())
        .await
        .unwrap();

    // A header meeting its claimed target is only a candidate until BCHN
    // acceptance has been recorded.
    let mut share = TestShareBlockBuilder::new()
        .prev_share_blockhash(genesis.block_hash().to_string())
        .nonce(0xe9695792)
        .build();
    share.header.bitcoin_header = genesis_block(Network::Regtest).header;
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

    let unverified = metrics(State(state.clone())).await;
    assert!(unverified.contains("found_blocks_total 0\n"));
    assert!(
        state
            .chain_store_handle
            .get_found_blocks()
            .unwrap()
            .is_empty()
    );
    let candidate = state
        .chain_store_handle
        .get_candidate_found_blocks()
        .unwrap();
    assert_eq!(candidate.len(), 1);
    state
        .chain_store_handle
        .record_accepted_found_block(candidate[0].clone())
        .await
        .unwrap();
    let exposition = metrics(State(state.clone())).await;

    assert!(exposition.contains("found_blocks_total 1\n"));
    assert!(exposition.contains("orphaned_blocks_total 0\n"));
    assert!(exposition.contains(&format!(
            "found_block_time_seconds{{blockhash=\"{}\",height=\"{}\",miner=\"{}\",network=\"signet\"}} {}\n",
            share.header.bitcoin_header.block_hash(),
            share.header.bitcoin_height,
            share.header.miner_bitcoin_address,
            share.header.bitcoin_header.time
        )));

    // A Bitcoin Cash reorganisation takes the block out of BCHN's best
    // chain: it leaves the found blocks and is counted as orphaned.
    assert!(
        state
            .chain_store_handle
            .record_orphaned_found_block(candidate[0].clone())
            .await
            .unwrap()
    );
    let orphaned = metrics(State(state)).await;

    assert!(orphaned.contains("found_blocks_total 0\n"));
    assert!(!orphaned.contains("found_block_time_seconds{"));
    assert!(orphaned.contains("# TYPE orphaned_blocks_total counter\norphaned_blocks_total 1\n"));
    assert!(orphaned.contains(&format!(
            "orphaned_block_time_seconds{{blockhash=\"{}\",height=\"{}\",miner=\"{}\",network=\"signet\"}} {}\n",
            share.header.bitcoin_header.block_hash(),
            share.header.bitcoin_height,
            share.header.miner_bitcoin_address,
            share.header.bitcoin_header.time
        )));
}

#[tokio::test]
async fn test_peers_endpoint_returns_empty_list() {
    let node_handle = NodeHandle::new_for_test();
    let (state, _temp_dir) = build_test_state(node_handle).await;

    let response = peers(
        State(state),
        Extension(WebOptions::default()),
        HeaderMap::new(),
    )
    .await
    .unwrap();
    assert!(response.0.is_empty());
}

#[tokio::test]
async fn test_peers_endpoint_returns_peer_list() {
    let (node_handle, expected_peer_ids) = NodeHandle::new_for_test_with_peer_count(3);
    let (state, _temp_dir) = build_test_state(node_handle).await;

    let response = peers(
        State(state),
        Extension(WebOptions::default()),
        HeaderMap::new(),
    )
    .await
    .unwrap();
    let peer_responses = &response.0;

    assert_eq!(peer_responses.len(), 3);

    let returned_ids: Vec<&str> = peer_responses
        .iter()
        .map(|peer| peer.peer_id.as_str())
        .collect();
    for expected_id in &expected_peer_ids {
        assert!(
            returned_ids.contains(&expected_id.as_str()),
            "Expected peer ID {expected_id} not found in response"
        );
    }
}

#[tokio::test]
async fn test_metrics_endpoint_exposes_coinbase_split() {
    let tracker_handle = start_tracker_actor();

    let temp_dir = tempfile::tempdir().unwrap();
    let metrics_handle = metrics::start_metrics(temp_dir.path().to_str().unwrap().to_string())
        .await
        .unwrap();

    //  Use Signet Addresses
    let address = parse_address(
        "tb1q3udk7r26qs32ltf9nmqrjaaa7tr55qmkk30q5d",
        Network::Signet,
    )
    .unwrap();

    let donation_address = parse_address(
        "tb1q0afww6y0kgl4tyjjyv6xlttvfwdfqxvrfzz35f",
        Network::Signet,
    )
    .unwrap();

    let template = BlockTemplate {
        default_witness_commitment: Some(
            "6a24aa21a9ed0100000000000000000000000000000000000000000000000000000000000000"
                .to_string(),
        ),
        height: 100,
        version: 0x20000000,
        previousblockhash: "0000000000000000000000000000000000000000000000000000000000000000"
            .to_string(),
        bits: "1d00ffff".to_string(),
        curtime: 1234567890,
        transactions: vec![],
        coinbasevalue: 50_0000_0000,
        coinbaseaux: HashMap::new(),
        rules: vec![],
        vbavailable: HashMap::new(),
        vbrequired: 0,
        longpollid: "".to_string(),
        target: "".to_string(),
        mintime: 0,
        mutable: vec![],
        noncerange: "".to_string(),
        sigoplimit: 0,
        sizelimit: 0,
        weightlimit: 0,
        provided: None,
        light: None,
        min_difficulty_mark: None,
    };

    let pool_signature = b"P2Poolv2\x0fCyberAshven\x0fBCHN 29.2.1 node1\x0fzg690z";

    // Build outputs
    let outputs = vec![
        TxOut {
            value: Amount::from_str("49 BTC").unwrap(),
            script_pubkey: address.script_pubkey(),
        },
        TxOut {
            value: Amount::from_str("1 BTC").unwrap(),
            script_pubkey: donation_address.script_pubkey(),
        },
    ];

    // Manually construct coinbase2 hex matching the new scriptSig layout:
    // [nsecs_push][pool_sig_push][sequence][outputs][locktime]
    // No commitment hash push since share_commitment is None.
    let mut coinbase2_bytes = Vec::new();
    coinbase2_bytes.push(0x08); // push 8 bytes for nsecs
    coinbase2_bytes.extend_from_slice(&[0u8; 8]); // dummy nsecs
    coinbase2_bytes.push(pool_signature.len() as u8);
    coinbase2_bytes.extend_from_slice(pool_signature);
    coinbase2_bytes.extend_from_slice(&[0xff, 0xff, 0xff, 0xff]); // Sequence
    coinbase2_bytes.extend_from_slice(&bitcoin::consensus::serialize(&outputs)); // Outputs
    coinbase2_bytes.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]); // LockTime

    let coinbase2_hex = hex::encode(coinbase2_bytes);

    //  Insert Job into Tracker
    let job_id = tracker_handle.get_next_job_id();
    tracker_handle.insert_job(
        Arc::new(template),
        "".to_string(),
        coinbase2_hex,
        None,
        p2poolv2_lib::test_utils::TEST_COINBASE_NSECS,
        vec![],
        job_id,
    );

    //  Mock ChainStore
    let _genesis = ShareBlock::build_genesis_for_network(Network::Signet);
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;

    //  Prepare AppState
    let node_handle = NodeHandle::new_for_test();
    let state = Arc::new(AppState {
        app_config: AppConfig {
            network: bitcoin::Network::Signet,
            cash_network: None,
            cors_allowed: false,
        },
        chain_store_handle,
        metrics_handle,
        tracker_handle,
        node_handle,
        monitoring_event_sender: create_monitoring_event_channel(),
        auth_user: None,
        auth_token: None,
        sv2_port: None,
        sv2_pubkey: None,
        node_fee_bp: 0,
        donation_bp: 0,
        miner_terms: MinerTerms::default(),
        pplns_window: None,
        out_of_band: None,
        store_reads: StoreReadLimit::new(MAX_CONCURRENT_STORE_READS, STORE_READ_WAIT),
        node_watch: NodeWatch::default(),
    });

    let response_body = metrics(State(state)).await;

    println!("{response_body}");

    //  Verify Output
    assert!(response_body.contains(
            "coinbase_output{index=\"0\",address=\"tb1q3udk7r26qs32ltf9nmqrjaaa7tr55qmkk30q5d\"} 4900000000"
        ));
    assert!(response_body.contains(
            "coinbase_output{index=\"1\",address=\"tb1q0afww6y0kgl4tyjjyv6xlttvfwdfqxvrfzz35f\"} 100000000"
        ));
}

#[tokio::test]
async fn test_pplns_shares_rejects_limit_zero() {
    let node_handle = NodeHandle::new_for_test();
    let (state, _temp_dir) = build_test_state(node_handle).await;

    let query = Query(PplnsQuery {
        limit: Some(0),
        start_time: None,
        end_time: None,
    });

    let result = pplns_shares(State(state), query).await;
    assert!(result.is_err());
}

#[tokio::test]
async fn test_pplns_shares_rejects_limit_above_max() {
    let node_handle = NodeHandle::new_for_test();
    let (state, _temp_dir) = build_test_state(node_handle).await;

    let query = Query(PplnsQuery {
        limit: Some(1001),
        start_time: None,
        end_time: None,
    });

    let result = pplns_shares(State(state), query).await;
    assert!(result.is_err());
}

#[tokio::test]
async fn test_pplns_shares_rejects_end_before_start() {
    let node_handle = NodeHandle::new_for_test();
    let (state, _temp_dir) = build_test_state(node_handle).await;

    let query = Query(PplnsQuery {
        limit: None,
        start_time: Some("2025-01-02T00:00:00Z".to_string()),
        end_time: Some("2025-01-01T00:00:00Z".to_string()),
    });

    let result = pplns_shares(State(state), query).await;
    assert!(result.is_err());
}

/// The message `/pplns_shares` refuses a time range with.
async fn pplns_shares_refusal(start_time: Option<&str>, end_time: Option<&str>) -> String {
    let (state, _temp_dir) = build_test_state(NodeHandle::new_for_test()).await;
    let query = Query(PplnsQuery {
        limit: None,
        start_time: start_time.map(str::to_string),
        end_time: end_time.map(str::to_string),
    });
    match pplns_shares(State(state), query).await {
        Err(ApiError::BadRequest(message)) => message,
        Err(error) => panic!("expected a bad request, got {error:?}"),
        Ok(_) => panic!("expected a bad request, got an answer"),
    }
}

#[tokio::test]
async fn test_pplns_shares_rejects_end_one_second_before_1970() {
    let message = pplns_shares_refusal(None, Some("1969-12-31T23:59:59Z")).await;
    assert_eq!(message, "end_time must not be before 1970");
}

#[tokio::test]
async fn test_pplns_shares_rejects_start_one_second_before_1970() {
    let message = pplns_shares_refusal(Some("1969-12-31T23:59:59Z"), None).await;
    assert_eq!(message, "start_time must not be before 1970");
}

#[tokio::test]
async fn test_pplns_shares_takes_the_first_and_last_second_it_can_be_asked_for() {
    let (state, _temp_dir) = build_test_state(NodeHandle::new_for_test()).await;
    let query = Query(PplnsQuery {
        limit: None,
        start_time: Some("1970-01-01T00:00:00Z".to_string()),
        end_time: Some("9999-12-31T23:59:59Z".to_string()),
    });
    assert!(pplns_shares(State(state), query).await.is_ok());
}

#[tokio::test]
async fn test_pplns_shares_defaults_limit() {
    let node_handle = NodeHandle::new_for_test();
    let (state, _temp_dir) = build_test_state(node_handle).await;

    let query = Query(PplnsQuery {
        limit: None,
        start_time: None,
        end_time: None,
    });

    let result = pplns_shares(State(state), query).await;
    assert!(result.is_ok());
}

/// Build an AppState with auth credentials configured.
async fn build_auth_test_state() -> (Arc<AppState>, tempfile::TempDir, String) {
    let (chain_store_handle, temp_dir) = setup_test_chain_store_handle(true).await;
    let metrics_temp = tempfile::tempdir().unwrap();
    let metrics_handle = metrics::start_metrics(metrics_temp.path().to_str().unwrap().to_string())
        .await
        .unwrap();
    let tracker_handle = start_tracker_actor();
    let node_handle = NodeHandle::new_for_test();

    let username = "testuser";
    let password = "testpassword";
    let salt = "testsalt";
    let hmac = p2poolv2_lib::auth::password_to_hmac(salt, password).unwrap();
    let token = format!("{salt}${hmac}");

    let base64_credentials =
        base64::engine::general_purpose::STANDARD.encode(format!("{username}:{password}"));

    let state = Arc::new(AppState {
        app_config: AppConfig {
            network: bitcoin::Network::Signet,
            cash_network: None,
            cors_allowed: false,
        },
        chain_store_handle,
        metrics_handle,
        tracker_handle,
        node_handle,
        monitoring_event_sender: create_monitoring_event_channel(),
        auth_user: Some(username.to_string()),
        auth_token: Some(token),
        sv2_port: None,
        sv2_pubkey: None,
        node_fee_bp: 0,
        donation_bp: 0,
        miner_terms: MinerTerms::default(),
        pplns_window: None,
        out_of_band: None,
        store_reads: StoreReadLimit::new(MAX_CONCURRENT_STORE_READS, STORE_READ_WAIT),
        node_watch: NodeWatch::default(),
    });
    (state, temp_dir, base64_credentials)
}

#[tokio::test]
async fn test_rest_with_valid_auth_header_succeeds() {
    use tower::ServiceExt;

    let (state, _temp_dir, base64_credentials) = build_auth_test_state().await;
    let app = build_router(state.clone(), state.app_config.clone());

    let request = http::Request::builder()
        .uri("/health")
        .header("Authorization", format!("Basic {base64_credentials}"))
        .body(http_body_util::Empty::<bytes::Bytes>::new())
        .unwrap();

    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), http::StatusCode::OK);
}

#[tokio::test]
async fn test_rest_without_auth_header_returns_401() {
    use tower::ServiceExt;

    let (state, _temp_dir, _base64_credentials) = build_auth_test_state().await;
    let app = build_router(state.clone(), state.app_config.clone());

    let request = http::Request::builder()
        .uri("/health")
        .body(http_body_util::Empty::<bytes::Bytes>::new())
        .unwrap();

    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), http::StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_rest_with_token_param_returns_401() {
    use tower::ServiceExt;

    let (state, _temp_dir, base64_credentials) = build_auth_test_state().await;
    let app = build_router(state.clone(), state.app_config.clone());

    // Token query param should NOT authenticate REST routes
    let request = http::Request::builder()
        .uri(format!("/health?token={base64_credentials}"))
        .body(http_body_util::Empty::<bytes::Bytes>::new())
        .unwrap();

    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), http::StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_miner_route_without_auth_header_returns_401() {
    use tower::ServiceExt;

    let (state, _temp_dir, _base64_credentials) = build_auth_test_state().await;
    let app = build_router(state.clone(), state.app_config.clone());

    let request = http::Request::builder()
        .uri("/miner?address=tb1q3udk7r26qs32ltf9nmqrjaaa7tr55qmkk30q5d")
        .body(http_body_util::Empty::<bytes::Bytes>::new())
        .unwrap();

    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), http::StatusCode::UNAUTHORIZED);
}

/// A malformed address is a 400 from the handler, which tells a routed
/// request apart from the 404 an unknown path gets.
#[tokio::test]
async fn test_miner_route_with_auth_reaches_the_handler() {
    use tower::ServiceExt;

    let (state, _temp_dir, base64_credentials) = build_auth_test_state().await;
    let app = build_router(state.clone(), state.app_config.clone());

    let request = http::Request::builder()
        .uri("/miner?address=not-an-address")
        .header("Authorization", format!("Basic {base64_credentials}"))
        .body(http_body_util::Empty::<bytes::Bytes>::new())
        .unwrap();

    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), http::StatusCode::BAD_REQUEST);
}

/// The Admin landing page sits with the node's own routes: a script's visit is
/// a bare 401, the styled page comes with the login.
#[tokio::test]
async fn test_signin_route_is_behind_the_api_login() {
    use tower::ServiceExt;

    let (state, _temp_dir, base64_credentials) = build_auth_test_state().await;
    let app = build_router(state.clone(), state.app_config.clone());

    let request = http::Request::builder()
        .uri("/signin")
        .body(http_body_util::Empty::<bytes::Bytes>::new())
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), http::StatusCode::UNAUTHORIZED);
    assert!(!response.headers().contains_key("www-authenticate"));

    let request = http::Request::builder()
        .uri("/signin")
        .header("Authorization", format!("Basic {base64_credentials}"))
        .body(http_body_util::Empty::<bytes::Bytes>::new())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), http::StatusCode::OK);
}

/// A 401 for a login the browser resubmitted carries the Basic challenge,
/// so the dialog can open again with corrected credentials.
#[tokio::test]
async fn test_wrong_credentials_get_a_basic_challenge() {
    use tower::ServiceExt;

    let (state, _temp_dir, _base64_credentials) = build_auth_test_state().await;
    let app = build_router(state.clone(), state.app_config.clone());

    let request = http::Request::builder()
        .uri("/health")
        .header("Authorization", "Basic dGVzdHVzZXI6d3JvbmctcGFzc3dvcmQ=")
        .body(http_body_util::Empty::<bytes::Bytes>::new())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), http::StatusCode::UNAUTHORIZED);
    assert!(response.headers().contains_key("www-authenticate"));
}

/// The WASM app's probe marks its requests; they get the bare 401, so no
/// login dialog opens over the app's own `unauthorized` indicator.
#[tokio::test]
async fn test_marked_script_credentials_get_no_challenge() {
    use tower::ServiceExt;

    let (state, _temp_dir, _base64_credentials) = build_auth_test_state().await;
    let app = build_router(state.clone(), state.app_config.clone());

    let request = http::Request::builder()
        .uri("/metrics")
        .header("Authorization", "Basic dGVzdHVzZXI6d3JvbmctcGFzc3dvcmQ=")
        .header("X-Requested-With", "XMLHttpRequest")
        .body(http_body_util::Empty::<bytes::Bytes>::new())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), http::StatusCode::UNAUTHORIZED);
    assert!(!response.headers().contains_key("www-authenticate"));
}

/// Start a real HTTP server on a random port and return (base_url, stop_sender).
///
/// WebSocket upgrade tests need a real TCP connection because axum's
/// WebSocketUpgrade extractor rejects non-upgradeable requests with 426.
async fn start_test_server(state: Arc<AppState>) -> (String, watch::Sender<bool>) {
    start_test_server_with_web(state, WebOptions::default()).await
}

async fn start_test_server_with_web(
    state: Arc<AppState>,
    web: WebOptions,
) -> (String, watch::Sender<bool>) {
    let app = build_router_with_history(
        state.clone(),
        state.app_config.clone(),
        Arc::new(dashboard::history::HashrateHistory::default()),
        web,
    );
    let listeners = TcpListenerSet::bind("127.0.0.1", 0, "Test server")
        .await
        .unwrap();
    let base_url = format!("http://{}", listeners.first_local_addr().unwrap());
    let (stop_sender, stop_receiver) = watch::channel(false);
    tokio::spawn(serve(listeners, app, 10, stop_receiver));

    (base_url, stop_sender)
}

#[tokio::test]
async fn test_ws_without_token_returns_401() {
    let (state, _temp_dir, _base64_credentials) = build_auth_test_state().await;
    let (base_url, _shutdown_tx) = start_test_server(state).await;

    let response = reqwest::Client::new()
        .get(format!("{base_url}/ws"))
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), 401);
}

#[tokio::test]
async fn test_ws_without_token_on_public_node_upgrades() {
    let (state, _temp_dir, _base64_credentials) = build_auth_test_state().await;
    let (base_url, _shutdown_tx) = start_test_server_with_web(
        state,
        WebOptions {
            public: true,
            web_root: None,
        },
    )
    .await;

    let response = reqwest::Client::new()
        .get(format!("{base_url}/ws"))
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), 101);
}

#[tokio::test]
async fn test_ws_with_bad_token_on_public_node_returns_401() {
    let (state, _temp_dir, _base64_credentials) = build_auth_test_state().await;
    let (base_url, _shutdown_tx) = start_test_server_with_web(
        state,
        WebOptions {
            public: true,
            web_root: None,
        },
    )
    .await;

    let bad_token = base64::engine::general_purpose::STANDARD.encode("testuser:wrong-password");
    let response = reqwest::Client::new()
        .get(format!("{base_url}/ws?token={bad_token}"))
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), 401);
}

#[tokio::test]
async fn test_ws_with_valid_token_param_upgrades() {
    let (state, _temp_dir, base64_credentials) = build_auth_test_state().await;
    let (base_url, _shutdown_tx) = start_test_server(state).await;

    let response = reqwest::Client::new()
        .get(format!("{base_url}/ws?token={base64_credentials}"))
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
        .send()
        .await
        .unwrap();

    // 101 Switching Protocols means the upgrade succeeded
    assert_eq!(response.status(), 101);
}

#[tokio::test]
async fn test_ws_with_auth_header_only_does_not_upgrade() {
    let (state, _temp_dir, base64_credentials) = build_auth_test_state().await;
    let (base_url, _shutdown_tx) = start_test_server(state).await;

    // Auth header alone should NOT authenticate the WebSocket route
    let response = reqwest::Client::new()
        .get(format!("{base_url}/ws"))
        .header("Authorization", format!("Basic {base64_credentials}"))
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
        .send()
        .await
        .unwrap();

    assert_ne!(
        response.status(),
        101,
        "WebSocket upgrade should not succeed with only an Authorization header"
    );
}

#[tokio::test]
async fn test_cors_headers_present_when_enabled() {
    use tower::ServiceExt;

    let node_handle = NodeHandle::new_for_test();
    let (chain_store_handle, _temp_dir) =
        p2poolv2_lib::test_utils::setup_test_chain_store_handle(true).await;
    let metrics_temp = tempfile::tempdir().unwrap();
    let metrics_handle = metrics::start_metrics(metrics_temp.path().to_str().unwrap().to_string())
        .await
        .unwrap();
    let tracker_handle = start_tracker_actor();

    let state = Arc::new(AppState {
        app_config: AppConfig {
            network: bitcoin::Network::Signet,
            cash_network: None,
            cors_allowed: true,
        },
        chain_store_handle,
        metrics_handle,
        tracker_handle,
        node_handle,
        monitoring_event_sender: create_monitoring_event_channel(),
        auth_user: None,
        auth_token: None,
        sv2_port: None,
        sv2_pubkey: None,
        node_fee_bp: 0,
        donation_bp: 0,
        miner_terms: MinerTerms::default(),
        pplns_window: None,
        out_of_band: None,
        store_reads: StoreReadLimit::new(MAX_CONCURRENT_STORE_READS, STORE_READ_WAIT),
        node_watch: NodeWatch::default(),
    });

    let app = build_router(state.clone(), state.app_config.clone());

    let request = http::Request::builder()
        .uri("/health")
        .body(http_body_util::Empty::<bytes::Bytes>::new())
        .unwrap();

    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), http::StatusCode::OK);

    let headers = response.headers();
    assert_eq!(
        headers.get("access-control-allow-origin"),
        Some(&"*".parse().unwrap()),
        "access-control-allow-origin header should be present"
    );
}

/// The routes that change something on the node, each with its method.
const CHANGING_ROUTES: [(&str, &str); 6] = [
    ("POST", "/jd_prepare"),
    ("POST", "/share_transaction"),
    ("POST", "/out_of_band"),
    ("POST", "/out_of_band/quote"),
    ("POST", "/blocked_ips"),
    ("DELETE", "/blocked_ips"),
];

/// What each of [`CHANGING_ROUTES`] answers to an empty request with the
/// operator's login, which the browser says comes from `site`.
async fn answers_to_site(
    cors_allowed: bool,
    site: Option<&str>,
) -> Vec<(&'static str, http::StatusCode)> {
    use tower::ServiceExt;

    let (state, _temp_dir, login) = build_auth_test_state().await;
    let mut app_config = state.app_config.clone();
    app_config.cors_allowed = cors_allowed;
    let app = build_router(state, app_config);
    let mut answers = Vec::with_capacity(CHANGING_ROUTES.len());
    for (method, uri) in CHANGING_ROUTES {
        let mut request = http::Request::builder()
            .method(method)
            .uri(uri)
            .header("Authorization", format!("Basic {login}"))
            .header("Content-Type", "text/plain");
        if let Some(site) = site {
            request = request.header("Sec-Fetch-Site", site);
        }
        let request = request
            .body(http_body_util::Empty::<bytes::Bytes>::new())
            .unwrap();
        answers.push((uri, app.clone().oneshot(request).await.unwrap().status()));
    }
    answers
}

/// A website cannot use the login that the operator's browser keeps.
#[tokio::test]
async fn another_site_cannot_change_anything_with_the_operators_login() {
    for site in ["cross-site", "same-site"] {
        for (uri, status) in answers_to_site(false, Some(site)).await {
            assert_eq!(status, http::StatusCode::FORBIDDEN, "{site} {uri}");
        }
    }
}

/// The node's own pages, and scripts, which say no site, reach the routes:
/// each then asks for JSON.
#[tokio::test]
async fn own_pages_and_scripts_reach_the_operators_routes() {
    for site in [Some("same-origin"), None] {
        for (uri, status) in answers_to_site(false, site).await {
            assert_eq!(
                status,
                http::StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "{site:?} {uri}"
            );
        }
    }
}

/// With `cors_allowed` another site reaches the routes, but what a browser
/// sends there with the login it keeps is never JSON, which they ask for.
#[tokio::test]
async fn with_cors_another_site_still_cannot_use_the_operators_login() {
    for (uri, status) in answers_to_site(true, Some("cross-site")).await {
        assert_eq!(status, http::StatusCode::UNSUPPORTED_MEDIA_TYPE, "{uri}");
    }
}

async fn get_json(app: Router, uri: &str) -> (http::StatusCode, serde_json::Value) {
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    let request = http::Request::builder()
        .uri(uri)
        .body(http_body_util::Empty::<bytes::Bytes>::new())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or_default())
}

/// Post `body` to `uri`, with the operator's `login` if given.
async fn post_json(
    state: &Arc<AppState>,
    uri: &str,
    login: Option<&str>,
    body: String,
) -> (http::StatusCode, serde_json::Value) {
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    let mut request = http::Request::builder()
        .method("POST")
        .uri(uri)
        .header("Content-Type", "application/json");
    if let Some(login) = login {
        request = request.header("Authorization", format!("Basic {login}"));
    }
    let request = request.body(http_body_util::Full::from(body)).unwrap();
    let app = build_router(state.clone(), state.app_config.clone());
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or_default())
}

/// The quote call hands the operator's transactions to the service and
/// answers with its figures or its refusal.
#[tokio::test]
async fn test_out_of_band_quote() {
    use p2poolv2_lib::out_of_band::bar::BarSettings;
    use p2poolv2_lib::out_of_band::envelope::EnvelopeSettings;
    use p2poolv2_lib::out_of_band::notes::NotesNetwork;
    use p2poolv2_lib::out_of_band::notes::book::NotesSettings;
    use p2poolv2_lib::out_of_band::offer::Offer;
    use p2poolv2_lib::out_of_band::service::{OutOfBandCmd, OutOfBandHandle, Quote, Refused};

    let transaction = bitcoin::Transaction {
        version: bitcoin::transaction::Version::TWO,
        lock_time: bitcoin::absolute::LockTime::ZERO,
        input: vec![bitcoin::TxIn {
            previous_output: bitcoin::OutPoint::new(bitcoin::Txid::from_byte_array([1; 32]), 0),
            ..Default::default()
        }],
        output: vec![TxOut {
            value: Amount::from_sat(1_000),
            script_pubkey: bitcoin::ScriptBuf::from_bytes(vec![0x51; 25]),
        }],
    };
    let hex = bitcoin::consensus::encode::serialize_hex(&transaction);
    let body = format!(r#"{{"transactions": ["{hex}"]}}"#);
    let uri = "/out_of_band/quote";

    let (mut state, _temp_dir, login) = build_auth_test_state().await;
    let (status, _) = post_json(&state, uri, None, body.clone()).await;
    assert_eq!(status, http::StatusCode::UNAUTHORIZED);
    let (status, answer) = post_json(&state, uri, Some(&login), body.clone()).await;
    assert_eq!(status, http::StatusCode::SERVICE_UNAVAILABLE);
    assert!(answer["error"].as_str().unwrap().contains("is off"));

    let (service, mut commands) = OutOfBandHandle::new();
    let settings = NotesSettings {
        genesis: genesis_block(Network::Regtest).block_hash(),
        bar: BarSettings::default(),
        envelope: EnvelopeSettings::default(),
        max_payload_bytes: 1_000_000,
        offer: Offer::default(),
        network: BitcoinCashNetwork::Regtest,
    };
    let ceiling = bitcoin::CompactTarget::from_consensus(0x207f_ffff);
    let (notes, _news) = NotesNetwork::new(service.clone(), settings, ceiling, None);
    let handles = OutOfBandHandles {
        max_inputs: 500,
        service,
        notes: notes.handle,
        wallet_relay_proxy: None,
    };
    Arc::get_mut(&mut state).unwrap().out_of_band = Some(handles.into());
    let quote = Quote {
        id: transaction.compute_txid(),
        txids: vec![transaction.compute_txid()],
        size: 85,
        fee: 7,
        check_ms: 3,
        bar: 90,
        envelope_bar: 180,
        envelope_burn: 85,
    };
    let refused = Refused::Invalid("bad-txns".to_string());
    let undecided = Refused::NoVerdict {
        reason: "no template yet".to_string(),
        kept: false,
    };
    let answers = [Ok(quote), Err(refused), Err(undecided)];
    tokio::spawn(async move {
        for answer in answers {
            let Some(OutOfBandCmd::Quote { reply, .. }) = commands.recv().await else {
                panic!("the quote call asked the service for something else");
            };
            reply.send(answer).unwrap();
        }
    });

    let (status, answer) = post_json(&state, uri, Some(&login), body.clone()).await;
    assert_eq!(status, http::StatusCode::OK);
    let id = transaction.compute_txid().to_string();
    assert_eq!(answer["id"], id);
    assert_eq!(answer["txids"], serde_json::json!([id]));
    assert_eq!((&answer["fee"], &answer["bar"]), (&7.into(), &90.into()));
    let (status, answer) = post_json(&state, uri, Some(&login), body.clone()).await;
    assert_eq!(status, http::StatusCode::BAD_REQUEST);
    assert!(answer["error"].as_str().unwrap().contains("bad-txns"));
    let (status, _) = post_json(&state, uri, Some(&login), body).await;
    assert_eq!(status, http::StatusCode::SERVICE_UNAVAILABLE);

    // What is no transaction never reaches the service.
    let body = r#"{"transactions": ["00"]}"#.to_string();
    let (status, answer) = post_json(&state, uri, Some(&login), body).await;
    assert_eq!(status, http::StatusCode::BAD_REQUEST);
    assert!(answer["error"].as_str().unwrap().contains("not a payload"));
}

#[tokio::test]
async fn test_peers_route_opens_on_public_node_without_auth() {
    let (state, _temp_dir, _base64_credentials) = build_auth_test_state().await;
    let app = build_router_with_history(
        state.clone(),
        state.app_config.clone(),
        Arc::new(dashboard::history::HashrateHistory::default()),
        WebOptions {
            public: true,
            web_root: None,
        },
    );

    let (status, _) = get_json(app, "/peers").await;
    assert_eq!(status, http::StatusCode::OK);
}

#[tokio::test]
async fn test_peers_route_without_auth_returns_401_on_private_node() {
    let (state, _temp_dir, _base64_credentials) = build_auth_test_state().await;
    let app = build_router(state.clone(), state.app_config.clone());

    let (status, _) = get_json(app, "/peers").await;
    assert_eq!(status, http::StatusCode::UNAUTHORIZED);
}

/// A cache that everybody shares, such as a reverse proxy's, must not keep
/// what the operator sees and a visitor does not. A stylesheet says itself how
/// long it may be kept.
#[tokio::test]
async fn answers_to_a_login_are_kept_from_shared_caches() {
    let (state, _temp_dir, login) = build_auth_test_state().await;
    let routes = watch::Sender::new(build_router_with_history(
        state.clone(),
        state.app_config.clone(),
        Arc::new(dashboard::history::HashrateHistory::default()),
        WebOptions {
            public: true,
            web_root: None,
        },
    ));
    let app = newest_routes(routes.subscribe());

    let visitors = http::Request::builder()
        .uri("/peers")
        .body(http_body_util::Empty::<bytes::Bytes>::new())
        .unwrap();
    let response = app.clone().oneshot(visitors).await.unwrap();
    assert_eq!(response.headers().get("cache-control"), None);

    let operators = http::Request::builder()
        .uri("/peers")
        .header("Authorization", format!("Basic {login}"))
        .body(http_body_util::Empty::<bytes::Bytes>::new())
        .unwrap();
    let response = app.clone().oneshot(operators).await.unwrap();
    assert_eq!(response.headers()["cache-control"], "private");

    let stylesheet = http::Request::builder()
        .uri("/dashboard/assets/dashboard.css")
        .header("Authorization", format!("Basic {login}"))
        .body(http_body_util::Empty::<bytes::Bytes>::new())
        .unwrap();
    let response = app.oneshot(stylesheet).await.unwrap();
    assert_eq!(response.headers()["cache-control"], "public, max-age=86400");
}

/// Both answer from public data, so a public node serves them to everybody.
/// This one is on Bitcoin, which has neither.
#[tokio::test]
async fn test_share_ownership_routes_need_a_login_on_a_private_node_only() {
    let (state, _temp_dir, _base64_credentials) = build_auth_test_state().await;
    let private_app = build_router(state.clone(), state.app_config.clone());
    let public_app = build_router_with_history(
        state.clone(),
        state.app_config.clone(),
        Arc::new(dashboard::history::HashrateHistory::default()),
        WebOptions {
            public: true,
            web_root: None,
        },
    );

    let (private_address, _) = get_json(private_app.clone(), "/share_address?owner=q").await;
    let (private_outputs, _) = get_json(private_app, "/share_utxos?address=q").await;
    let (public_address, _) = get_json(public_app.clone(), "/share_address?owner=q").await;
    let (public_outputs, _) = get_json(public_app, "/share_utxos?address=q").await;

    assert_eq!(private_address, http::StatusCode::UNAUTHORIZED);
    assert_eq!(private_outputs, http::StatusCode::UNAUTHORIZED);
    assert_eq!(public_address, http::StatusCode::NOT_FOUND);
    assert_eq!(public_outputs, http::StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_hashrate_route_serves_history() {
    let (state, _temp_dir) = build_test_state(NodeHandle::new_for_test()).await;
    let history = Arc::new(dashboard::history::HashrateHistory::default());
    history.push_sample(dashboard::history::Sample {
        time: 1000,
        pool: Some(5.0),
        local: None,
        network: Some(7.0),
        miners: Some(1),
        workers: Some(1),
    });
    let app = build_router_with_history(
        state.clone(),
        state.app_config.clone(),
        history,
        WebOptions::default(),
    );

    let (status, body) = get_json(app, "/hashrate?window=600").await;
    assert_eq!(status, http::StatusCode::OK);
    assert_eq!(body["pool_hashrate"], 5.0);
    assert!(body["local_hashrate"].is_null());
    // Fresh node: no work accumulated since a find (none happened), and no
    // template has been built yet, so the denominator is null.
    assert_eq!(body["work_since_last_block"], 0.0);
    assert!(body["network_difficulty"].is_null());
    assert_eq!(body["history"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn test_hashrate_route_serves_accumulated_effort_work() {
    let (state, _temp_dir) = build_test_state(NodeHandle::new_for_test()).await;
    let app = build_router(state.clone(), state.app_config.clone());
    state
        .metrics_handle
        .record_confirmed_share(1500.0)
        .await
        .unwrap();
    state
        .metrics_handle
        .record_confirmed_share(2500.0)
        .await
        .unwrap();

    let (status, body) = get_json(app, "/hashrate?window=600").await;
    assert_eq!(status, http::StatusCode::OK);
    assert_eq!(body["work_since_last_block"], 4000.0);
    assert!(body["network_difficulty"].is_null());
}

#[tokio::test]
async fn test_hashrate_route_computes_network_hashrate_from_chain_difficulty_over_one_minute_interval()
 {
    let (chain_store_handle, _store_temp_dir) =
        setup_test_bitcoin_cash_chain_store_handle(BitcoinCashNetwork::Chipnet).await;
    let tip = KnownBchHeader {
        height: 340_000,
        header: bitcoin::block::Header {
            version: bitcoin::block::Version::TWO,
            prev_blockhash: bitcoin::BlockHash::all_zeros(),
            merkle_root: bitcoin::TxMerkleNode::all_zeros(),
            time: 1_795_250_379,
            bits: bitcoin::pow::CompactTarget::from_consensus(0x1d00_ffff),
            nonce: 0,
        },
        ticks: 332_450 * 600 + (340_000 - 332_450) * 60,
        next_interval: 60,
    };
    let tip_hash = tip.block_hash();
    chain_store_handle.add_bch_headers(vec![tip]).await.unwrap();
    chain_store_handle
        .set_bch_best_chain(vec![(tip.height, tip_hash)], tip.height)
        .await
        .unwrap();
    let state = build_test_state_on(NodeHandle::new_for_test(), chain_store_handle).await;
    let expected_chain_difficulty = 114.927_215_558_402_24;
    let expected_network_hashrate = expected_chain_difficulty * 4_294_967_296.0 / 60.0;
    state.tracker_handle.set_network_difficulty(
        bitcoin::pow::CompactTarget::from_consensus(0x1d00_ffff),
        Some(expected_chain_difficulty),
    );
    let app = build_router(state.clone(), state.app_config.clone());

    let (status, body) = get_json(app, "/hashrate?window=600").await;
    assert_eq!(status, http::StatusCode::OK);
    let reported_difficulty = body["network_difficulty"]
        .as_f64()
        .expect("network_difficulty must be present");
    assert!((reported_difficulty - expected_chain_difficulty).abs() < 1e-6);
    assert_eq!(body["block_interval_secs"].as_f64(), Some(60.0));
    let reported_hashrate = body["network_hashrate"]
        .as_f64()
        .expect("network_hashrate must be present");
    assert!(
        (reported_hashrate - expected_network_hashrate).abs() / expected_network_hashrate < 1e-6,
        "expected network hashrate {expected_network_hashrate}, got {reported_hashrate}"
    );
}

#[tokio::test]
async fn test_hashrate_route_rejects_out_of_range_window() {
    let (state, _temp_dir) = build_test_state(NodeHandle::new_for_test()).await;
    let app = build_router(state.clone(), state.app_config.clone());

    let (status, _) = get_json(app, "/hashrate?window=10").await;
    assert_eq!(status, http::StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_kpi_route_serves_scalars_with_history_fallbacks() {
    let (state, _temp_dir) = build_test_state(NodeHandle::new_for_test()).await;
    let history = Arc::new(dashboard::history::HashrateHistory::default());
    history.push_sample(dashboard::history::Sample {
        time: 1000,
        pool: Some(5.0),
        local: Some(2.0),
        network: None,
        miners: Some(1),
        workers: Some(1),
    });
    history.push_sample(dashboard::history::Sample {
        time: 1060,
        pool: None,
        local: None,
        network: Some(7.0),
        miners: Some(2),
        workers: Some(3),
    });
    let oldest = FoundBlock {
        bitcoin_height: 100,
        bitcoin_blockhash: bitcoin::BlockHash::from_str(&"aa".repeat(32)).unwrap(),
        share_blockhash: bitcoin::BlockHash::from_str(&"bb".repeat(32)).unwrap(),
        bitcoin_time: 1_700_000_000,
        miner_bitcoin_address: "miner".to_string(),
        effort: None,
    };
    let newest = FoundBlock {
        bitcoin_height: 101,
        bitcoin_blockhash: bitcoin::BlockHash::from_str(&"cc".repeat(32)).unwrap(),
        share_blockhash: bitcoin::BlockHash::from_str(&"dd".repeat(32)).unwrap(),
        bitcoin_time: 1_700_000_600,
        miner_bitcoin_address: "miner".to_string(),
        effort: None,
    };
    state
        .chain_store_handle
        .record_accepted_found_block(oldest)
        .await
        .unwrap();
    state
        .chain_store_handle
        .record_accepted_found_block(newest)
        .await
        .unwrap();
    state
        .metrics_handle
        .increment_worker_count("bchtest:q".to_string(), "rig".to_string())
        .await
        .unwrap();
    state
        .metrics_handle
        .record_share_accepted(
            SimplePplnsShare {
                user_id: 1,
                difficulty: 10,
                btcaddress: Some("bchtest:q".to_string()),
                workername: Some("rig".to_string()),
                n_time: 1_000,
                job_id: "job".to_string(),
                extranonce2: "extra".to_string(),
                nonce: "nonce".to_string(),
            },
            110,
        )
        .await
        .unwrap();
    state.metrics_handle.record_share_rejected().await.unwrap();
    state
        .metrics_handle
        .record_confirmed_share(1500.0)
        .await
        .unwrap();
    state
        .metrics_handle
        .record_confirmed_share(2500.0)
        .await
        .unwrap();
    let pool_target = bitcoin::pow::CompactTarget::from_consensus(0x1d00_ffff);
    state.tracker_handle.set_pool_target(pool_target);
    state.tracker_handle.set_network_difficulty(
        bitcoin::pow::CompactTarget::from_consensus(0x1d00_ffff),
        Some(600.0),
    );
    let app = build_router_with_history(
        state.clone(),
        state.app_config.clone(),
        history,
        WebOptions::default(),
    );

    let (status, body) = get_json(app, "/kpi").await;
    assert_eq!(status, http::StatusCode::OK);
    assert_eq!(body["hashrate"]["pool_hashrate"], 5.0);
    assert_eq!(body["hashrate"]["local_hashrate"]["value"], 2.0);
    assert_eq!(body["hashrate"]["local_hashrate"]["sample_time"], 1000);
    assert_eq!(body["hashrate"]["local_hashrate"]["window_secs"], 600);
    assert_eq!(body["hashrate"]["network_hashrate"], 7.0);
    assert_eq!(body["hashrate"]["network_difficulty"], 600.0);
    let expected_implied = 7.0 * 600.0 / 4_294_967_296.0;
    let implied = body["hashrate"]["network_difficulty_from_hashrate"]
        .as_f64()
        .expect("network_difficulty_from_hashrate must be present");
    assert!((implied - expected_implied).abs() < 1e-15);
    let expected_share_difficulty = bitcoin::Target::from_compact(pool_target).difficulty_float();
    let share_difficulty = body["hashrate"]["share_difficulty"]
        .as_f64()
        .expect("share_difficulty must be present");
    assert!((share_difficulty - expected_share_difficulty).abs() < 1e-9);
    assert_eq!(body["hashrate"]["work_since_last_block"], 4000.0);
    assert_eq!(body["hashrate"]["block_interval_secs"], 600.0);
    assert_eq!(body["miners"]["miners_online"], 1);
    assert_eq!(body["miners"]["workers_online"], 1);
    assert_eq!(body["miners"]["accepted_shares_total"], 1);
    assert_eq!(body["miners"]["rejected_shares_total"], 1);
    assert!(body["chain"]["tip_height"].is_null());
    assert_eq!(body["blocks"]["total"], 2);
    assert_eq!(body["blocks"]["last_bitcoin_time"], 1_700_000_600);
}

#[tokio::test]
async fn test_kpi_route_uses_hashrate_implied_difficulty_without_a_tracker_value() {
    let (state, _temp_dir) = build_test_state(NodeHandle::new_for_test()).await;
    let history = Arc::new(dashboard::history::HashrateHistory::default());
    history.push_sample(dashboard::history::Sample {
        time: 1000,
        pool: Some(5.0),
        local: None,
        network: Some(7.0),
        miners: Some(1),
        workers: Some(1),
    });
    let app = build_router_with_history(
        state.clone(),
        state.app_config.clone(),
        history,
        WebOptions::default(),
    );

    let (status, body) = get_json(app, "/kpi").await;
    assert_eq!(status, http::StatusCode::OK);
    let expected_implied = 7.0 * 600.0 / 4_294_967_296.0;
    let implied = body["hashrate"]["network_difficulty_from_hashrate"]
        .as_f64()
        .expect("network_difficulty_from_hashrate must be present");
    assert!((implied - expected_implied).abs() < 1e-15);
    assert_eq!(
        body["hashrate"]["network_difficulty"],
        body["hashrate"]["network_difficulty_from_hashrate"]
    );
}

#[tokio::test]
async fn test_kpi_route_reports_chain_tip_and_live_local_before_the_first_sample() {
    let (state, _temp_dir) = build_test_state(NodeHandle::new_for_test()).await;
    state
        .chain_store_handle
        .init_or_setup_genesis(TestShareBlockBuilder::new().nonce(0xe9695791).build())
        .await
        .unwrap();
    let app = build_router(state.clone(), state.app_config.clone());

    let (status, body) = get_json(app, "/kpi").await;
    assert_eq!(status, http::StatusCode::OK);
    assert_eq!(body["chain"]["tip_height"], 0);
    assert_eq!(body["blocks"]["total"], 0);
    assert!(body["blocks"]["last_bitcoin_time"].is_null());
    assert!(body["hashrate"]["local_hashrate"]["value"].is_null());
    assert!(body["hashrate"]["local_hashrate"]["sample_time"].is_null());
    assert_eq!(body["hashrate"]["local_hashrate"]["window_secs"], 600);
}

#[tokio::test]
async fn test_kpi_route_opens_on_public_node_without_auth() {
    let (state, _temp_dir, _base64_credentials) = build_auth_test_state().await;
    let app = build_router_with_history(
        state.clone(),
        state.app_config.clone(),
        Arc::new(dashboard::history::HashrateHistory::default()),
        WebOptions {
            public: true,
            web_root: None,
        },
    );

    let (status, _) = get_json(app, "/kpi").await;
    assert_eq!(status, http::StatusCode::OK);
}

#[tokio::test]
async fn test_kpi_route_without_auth_returns_401_on_private_node() {
    let (state, _temp_dir, _base64_credentials) = build_auth_test_state().await;
    let app = build_router(state.clone(), state.app_config.clone());

    let (status, _) = get_json(app, "/kpi").await;
    assert_eq!(status, http::StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_found_blocks_route_returns_json_list() {
    let (state, _temp_dir) = build_test_state(NodeHandle::new_for_test()).await;
    let app = build_router(state.clone(), state.app_config.clone());

    let (status, body) = get_json(app, "/found_blocks").await;
    assert_eq!(status, http::StatusCode::OK);
    assert!(body.as_array().unwrap().is_empty());
}

#[tokio::test]
async fn test_found_blocks_route_reports_effort_snapshots() {
    let (state, _temp_dir) = build_test_state(NodeHandle::new_for_test()).await;
    let annotated = FoundBlock {
        bitcoin_height: 100,
        bitcoin_blockhash: bitcoin::BlockHash::from_str(&"aa".repeat(32)).unwrap(),
        share_blockhash: bitcoin::BlockHash::from_str(&"bb".repeat(32)).unwrap(),
        bitcoin_time: 1_700_000_000,
        miner_bitcoin_address: "miner".to_string(),
        effort: None,
    };
    let unannotated = FoundBlock {
        bitcoin_height: 99,
        bitcoin_blockhash: bitcoin::BlockHash::from_str(&"cc".repeat(32)).unwrap(),
        share_blockhash: bitcoin::BlockHash::from_str(&"dd".repeat(32)).unwrap(),
        bitcoin_time: 1_699_999_999,
        miner_bitcoin_address: "miner".to_string(),
        effort: None,
    };
    state
        .chain_store_handle
        .record_accepted_found_block(annotated.clone())
        .await
        .unwrap();
    state
        .chain_store_handle
        .set_accepted_found_block_effort(
            annotated.bitcoin_blockhash,
            EffortSnapshot {
                work: 900_000.0,
                network_difficulty: Some(600_000.0),
            },
        )
        .await
        .unwrap();
    state
        .chain_store_handle
        .record_accepted_found_block(unannotated)
        .await
        .unwrap();

    let (status, body) = get_json(
        build_router(state.clone(), state.app_config.clone()),
        "/found_blocks",
    )
    .await;
    assert_eq!(status, http::StatusCode::OK);
    let blocks = body.as_array().unwrap();
    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[0]["bitcoin_height"], 100);
    assert_eq!(blocks[0]["effort"]["work"], serde_json::json!(900_000.0));
    // This store cannot say what the chain required at that height (a
    // Bitcoin node's store, no known bitcoin prev), so the denominator
    // falls back to the block's own nBits as it did before.
    assert_eq!(
        blocks[0]["effort"]["network_difficulty"],
        serde_json::json!(600_000.0)
    );
    assert_eq!(blocks[1]["bitcoin_height"], 99);
    assert!(blocks[1]["effort"].is_null());
}

/// On a Bitcoin Cash store that knows the found block's bitcoin prev,
/// the effort denominator is the chain difficulty in force at that height,
/// not the block's own nBits. The fixture reproduces a chipnet
/// minimum-difficulty find: own nBits at the proof-of-work limit
/// (difficulty 1), chain requiring far more.
#[tokio::test]
async fn test_found_blocks_route_reports_chain_effort_when_the_chain_is_known() {
    let (chain_store_handle, _store_temp_dir) =
        setup_test_bitcoin_cash_chain_store_handle(BitcoinCashNetwork::Chipnet).await;
    let state = build_test_state_on(NodeHandle::new_for_test(), chain_store_handle.clone()).await;
    let prev = KnownBchHeader {
        height: 20_000,
        header: bitcoin::block::Header {
            version: bitcoin::block::Version::TWO,
            prev_blockhash: bitcoin::BlockHash::all_zeros(),
            merkle_root: bitcoin::TxMerkleNode::all_zeros(),
            // On schedule after the chipnet anchor: a hundred days in,
            // a thousand ten-minute blocks (tick delta 1,893,600).
            time: 1_605_451_779 + 1_893_600,
            bits: bitcoin::pow::CompactTarget::from_consensus(0x1d00ffff),
            nonce: 0,
        },
        ticks: 12_000_000,
        next_interval: 600,
    };
    state
        .chain_store_handle
        .add_bch_headers(vec![prev])
        .await
        .unwrap();
    let mut share = TestShareBlockBuilder::new().build().header;
    share.bitcoin_header.prev_blockhash = prev.block_hash();
    share.bitcoin_header.bits = bitcoin::pow::CompactTarget::from_consensus(0x1d00ffff);
    let share_hash = store_test_header_chain(&state.chain_store_handle, &share, 1, |_, _| {})[0];
    let found = FoundBlock {
        bitcoin_height: 20_001,
        bitcoin_blockhash: bitcoin::BlockHash::from_str(&"ee".repeat(32)).unwrap(),
        share_blockhash: share_hash,
        bitcoin_time: prev.header.time,
        miner_bitcoin_address: "miner".to_string(),
        effort: None,
    };
    state
        .chain_store_handle
        .record_accepted_found_block(found.clone())
        .await
        .unwrap();
    state
        .chain_store_handle
        .set_accepted_found_block_effort(
            found.bitcoin_blockhash,
            EffortSnapshot {
                work: 212_828.77,
                network_difficulty: Some(1.0),
            },
        )
        .await
        .unwrap();

    let (status, body) = get_json(
        build_router(state.clone(), state.app_config.clone()),
        "/found_blocks",
    )
    .await;
    assert_eq!(status, http::StatusCode::OK);
    let blocks = body.as_array().unwrap();
    assert_eq!(blocks.len(), 1);

    let required = BchAsert::CHIPNET
        .next_bits(prev.tick_info(), prev.header.time)
        .expect("ASERT governs chipnet above its anchor");
    let chain_difficulty = bitcoin::Target::from_compact(required).difficulty_float();
    assert!(chain_difficulty > 1.0, "fixture must exceed difficulty 1");
    // The effort denominator is the chain's requirement, not the
    // minimum-difficulty block's own pow-limit nBits.
    assert_eq!(
        blocks[0]["effort"]["network_difficulty"],
        serde_json::json!(chain_difficulty)
    );
    assert_eq!(blocks[0]["effort"]["work"], serde_json::json!(212_828.77));
    // No luck field: effort is the whole story.
    assert!(blocks[0].get("luck").is_none());
}

/// A pool block a Bitcoin Cash reorganisation orphaned moves from
/// `/found_blocks` to `/orphaned_blocks`, keeping its effort snapshot.
#[tokio::test]
async fn test_orphaned_blocks_route_lists_orphaned_blocks() {
    let (state, _temp_dir) = build_test_state(NodeHandle::new_for_test()).await;
    let kept = FoundBlock {
        bitcoin_height: 100,
        bitcoin_blockhash: bitcoin::BlockHash::from_str(&"aa".repeat(32)).unwrap(),
        share_blockhash: bitcoin::BlockHash::from_str(&"bb".repeat(32)).unwrap(),
        bitcoin_time: 1_700_000_000,
        miner_bitcoin_address: "miner".to_string(),
        effort: None,
    };
    let orphaned = FoundBlock {
        bitcoin_height: 99,
        bitcoin_blockhash: bitcoin::BlockHash::from_str(&"cc".repeat(32)).unwrap(),
        share_blockhash: bitcoin::BlockHash::from_str(&"dd".repeat(32)).unwrap(),
        bitcoin_time: 1_699_999_999,
        miner_bitcoin_address: "miner".to_string(),
        effort: None,
    };
    for block in [&kept, &orphaned] {
        state
            .chain_store_handle
            .record_accepted_found_block(block.clone())
            .await
            .unwrap();
    }
    state
        .chain_store_handle
        .set_accepted_found_block_effort(
            orphaned.bitcoin_blockhash,
            EffortSnapshot {
                work: 900_000.0,
                network_difficulty: Some(600_000.0),
            },
        )
        .await
        .unwrap();
    state
        .chain_store_handle
        .record_orphaned_found_block(orphaned.clone())
        .await
        .unwrap();

    let (status, found) = get_json(
        build_router(state.clone(), state.app_config.clone()),
        "/found_blocks",
    )
    .await;
    assert_eq!(status, http::StatusCode::OK);
    let found = found.as_array().unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0]["bitcoin_height"], 100);
    let (status, body) = get_json(
        build_router(state.clone(), state.app_config.clone()),
        "/orphaned_blocks",
    )
    .await;
    assert_eq!(status, http::StatusCode::OK);
    let orphans = body.as_array().unwrap();
    assert_eq!(orphans.len(), 1);
    assert_eq!(orphans[0]["bitcoin_height"], 99);
    assert_eq!(
        orphans[0]["bitcoin_blockhash"],
        orphaned.bitcoin_blockhash.to_string()
    );
    assert_eq!(orphans[0]["effort"]["work"], serde_json::json!(900_000.0));
}

#[tokio::test]
async fn test_found_blocks_rejects_num_zero() {
    let (state, _temp_dir) = build_test_state(NodeHandle::new_for_test()).await;
    let app = build_router(state.clone(), state.app_config.clone());

    let (status, _) = get_json(app, "/found_blocks?num=0").await;
    assert_eq!(status, http::StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_found_blocks_rejects_num_above_max() {
    let (state, _temp_dir) = build_test_state(NodeHandle::new_for_test()).await;
    let app = build_router(state.clone(), state.app_config.clone());

    let (status, _) = get_json(app, "/found_blocks?num=101").await;
    assert_eq!(status, http::StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_found_blocks_empty_store_returns_no_blocks() {
    let (state, _temp_dir) = build_test_state(NodeHandle::new_for_test()).await;
    let app = build_router(state.clone(), state.app_config.clone());

    let (status, body) = get_json(app, "/found_blocks?num=10").await;
    assert_eq!(status, http::StatusCode::OK);
    assert!(body.as_array().unwrap().is_empty());
}

/// Without `num` a caller gets the newest 100, however old the pool is.
#[tokio::test]
async fn test_found_blocks_without_num_returns_the_newest_100() {
    let (state, _temp_dir) = build_test_state(NodeHandle::new_for_test()).await;
    for height in 1..=101 {
        state
            .chain_store_handle
            .record_accepted_found_block(found_block_at(height))
            .await
            .unwrap();
    }

    let (status, body) = get_json(
        build_router(state.clone(), state.app_config.clone()),
        "/found_blocks",
    )
    .await;

    assert_eq!(status, http::StatusCode::OK);
    let blocks = body.as_array().unwrap();
    assert_eq!(blocks.len(), 100);
    assert_eq!(blocks[0]["bitcoin_height"], 101);
    assert_eq!(blocks[99]["bitcoin_height"], 2);
}

/// `num` cuts the array to the `num` most recent blocks, newest first, each
/// with the effort kept for it.
#[tokio::test]
async fn test_found_blocks_returns_newest_first_limited_by_num() {
    let (state, _temp_dir) = build_test_state(NodeHandle::new_for_test()).await;
    let older = FoundBlock {
        bitcoin_height: 100,
        bitcoin_blockhash: bitcoin::BlockHash::from_str(&"aa".repeat(32)).unwrap(),
        share_blockhash: bitcoin::BlockHash::from_str(&"bb".repeat(32)).unwrap(),
        bitcoin_time: 1_700_000_000,
        miner_bitcoin_address: "miner".to_string(),
        effort: None,
    };
    let newest = FoundBlock {
        bitcoin_height: 101,
        bitcoin_blockhash: bitcoin::BlockHash::from_str(&"cc".repeat(32)).unwrap(),
        share_blockhash: bitcoin::BlockHash::from_str(&"dd".repeat(32)).unwrap(),
        bitcoin_time: 1_700_000_600,
        miner_bitcoin_address: "miner".to_string(),
        effort: None,
    };
    for found_block in [older, newest.clone()] {
        state
            .chain_store_handle
            .record_accepted_found_block(found_block)
            .await
            .unwrap();
    }
    state
        .chain_store_handle
        .set_accepted_found_block_effort(
            newest.bitcoin_blockhash,
            EffortSnapshot {
                work: 900_000.0,
                network_difficulty: Some(600_000.0),
            },
        )
        .await
        .unwrap();

    let (status, body) = get_json(
        build_router(state.clone(), state.app_config.clone()),
        "/found_blocks?num=1",
    )
    .await;
    assert_eq!(status, http::StatusCode::OK);
    let blocks = body.as_array().unwrap();
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0]["bitcoin_height"], 101);
    assert_eq!(
        blocks[0]["bitcoin_blockhash"],
        newest.bitcoin_blockhash.to_string()
    );
    assert_eq!(
        blocks[0]["share_blockhash"],
        newest.share_blockhash.to_string()
    );
    assert_eq!(blocks[0]["bitcoin_time"], newest.bitcoin_time);
    assert_eq!(blocks[0]["miner_bitcoin_address"], "miner");
    assert_eq!(blocks[0]["effort"]["work"], serde_json::json!(900_000.0));

    //* Without `num` both come back.
    let (status, body) = get_json(
        build_router(state.clone(), state.app_config.clone()),
        "/found_blocks",
    )
    .await;
    assert_eq!(status, http::StatusCode::OK);
    let blocks = body.as_array().unwrap();
    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[0]["bitcoin_height"], 101);
    assert_eq!(blocks[1]["bitcoin_height"], 100);
}

#[tokio::test]
async fn test_found_blocks_summary_route_defaults_to_empty_summary() {
    let (state, _temp_dir) = build_test_state(NodeHandle::new_for_test()).await;
    let app = build_router(state.clone(), state.app_config.clone());

    let (status, body) = get_json(app, "/found_blocks/summary").await;

    assert_eq!(status, http::StatusCode::OK);
    assert_eq!(body["total"], 0);
    assert!(body["blocks"].as_array().unwrap().is_empty());
    assert_eq!(
        body["effort_averages"],
        serde_json::json!({
            "newest_10": null,
            "newest_50": null,
            "newest_100": null,
            "all": null,
        })
    );
    assert!(body.get("window").is_none());
}

#[tokio::test]
async fn test_found_blocks_summary_route_pages_newest_first_with_total() {
    let (state, _temp_dir) = build_test_state(NodeHandle::new_for_test()).await;
    let oldest = FoundBlock {
        bitcoin_height: 100,
        bitcoin_blockhash: bitcoin::BlockHash::from_str(&"aa".repeat(32)).unwrap(),
        share_blockhash: bitcoin::BlockHash::from_str(&"bb".repeat(32)).unwrap(),
        bitcoin_time: 1_700_000_000,
        miner_bitcoin_address: "miner".to_string(),
        effort: None,
    };
    let middle = FoundBlock {
        bitcoin_height: 101,
        bitcoin_blockhash: bitcoin::BlockHash::from_str(&"cc".repeat(32)).unwrap(),
        share_blockhash: bitcoin::BlockHash::from_str(&"dd".repeat(32)).unwrap(),
        bitcoin_time: 1_700_000_600,
        miner_bitcoin_address: "miner".to_string(),
        effort: None,
    };
    let newest = FoundBlock {
        bitcoin_height: 102,
        bitcoin_blockhash: bitcoin::BlockHash::from_str(&"ee".repeat(32)).unwrap(),
        share_blockhash: bitcoin::BlockHash::from_str(&"ff".repeat(32)).unwrap(),
        bitcoin_time: 1_700_001_200,
        miner_bitcoin_address: "miner".to_string(),
        effort: None,
    };
    state
        .chain_store_handle
        .record_accepted_found_block(oldest)
        .await
        .unwrap();
    state
        .chain_store_handle
        .record_accepted_found_block(middle)
        .await
        .unwrap();
    state
        .chain_store_handle
        .record_accepted_found_block(newest)
        .await
        .unwrap();

    let (status, body) = get_json(
        build_router(state.clone(), state.app_config.clone()),
        "/found_blocks/summary",
    )
    .await;
    assert_eq!(status, http::StatusCode::OK);
    assert_eq!(body["total"], 3);
    let blocks = body["blocks"].as_array().unwrap();
    assert_eq!(blocks.len(), 3);
    assert_eq!(blocks[0]["bitcoin_height"], 102);
    assert_eq!(blocks[1]["bitcoin_height"], 101);
    assert_eq!(blocks[2]["bitcoin_height"], 100);

    let (status, body) = get_json(
        build_router(state.clone(), state.app_config.clone()),
        "/found_blocks/summary?num=2",
    )
    .await;
    assert_eq!(status, http::StatusCode::OK);
    assert_eq!(body["total"], 3);
    let blocks = body["blocks"].as_array().unwrap();
    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[0]["bitcoin_height"], 102);
    assert_eq!(blocks[1]["bitcoin_height"], 101);

    let (status, body) = get_json(
        build_router(state.clone(), state.app_config.clone()),
        "/found_blocks/summary?num=1&offset=1",
    )
    .await;
    assert_eq!(status, http::StatusCode::OK);
    assert_eq!(body["total"], 3);
    let blocks = body["blocks"].as_array().unwrap();
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0]["bitcoin_height"], 101);

    let (status, body) = get_json(
        build_router(state.clone(), state.app_config.clone()),
        "/found_blocks/summary?offset=3",
    )
    .await;
    assert_eq!(status, http::StatusCode::OK);
    assert_eq!(body["total"], 3);
    assert!(body["blocks"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn test_found_blocks_summary_route_reports_effort_averages_skipping_missing_snapshots() {
    let (state, _temp_dir) = build_test_state(NodeHandle::new_for_test()).await;
    let oldest = FoundBlock {
        bitcoin_height: 100,
        bitcoin_blockhash: bitcoin::BlockHash::from_str(&"aa".repeat(32)).unwrap(),
        share_blockhash: bitcoin::BlockHash::from_str(&"bb".repeat(32)).unwrap(),
        bitcoin_time: 1_700_000_000,
        miner_bitcoin_address: "miner".to_string(),
        effort: None,
    };
    let middle = FoundBlock {
        bitcoin_height: 101,
        bitcoin_blockhash: bitcoin::BlockHash::from_str(&"cc".repeat(32)).unwrap(),
        share_blockhash: bitcoin::BlockHash::from_str(&"dd".repeat(32)).unwrap(),
        bitcoin_time: 1_700_000_600,
        miner_bitcoin_address: "miner".to_string(),
        effort: None,
    };
    let newest = FoundBlock {
        bitcoin_height: 102,
        bitcoin_blockhash: bitcoin::BlockHash::from_str(&"ee".repeat(32)).unwrap(),
        share_blockhash: bitcoin::BlockHash::from_str(&"ff".repeat(32)).unwrap(),
        bitcoin_time: 1_700_001_200,
        miner_bitcoin_address: "miner".to_string(),
        effort: None,
    };
    state
        .chain_store_handle
        .record_accepted_found_block(oldest)
        .await
        .unwrap();
    state
        .chain_store_handle
        .record_accepted_found_block(middle.clone())
        .await
        .unwrap();
    state
        .chain_store_handle
        .record_accepted_found_block(newest.clone())
        .await
        .unwrap();
    state
        .chain_store_handle
        .set_accepted_found_block_effort(
            middle.bitcoin_blockhash,
            EffortSnapshot {
                work: 200.0,
                network_difficulty: Some(10.0),
            },
        )
        .await
        .unwrap();
    state
        .chain_store_handle
        .set_accepted_found_block_effort(
            newest.bitcoin_blockhash,
            EffortSnapshot {
                work: 100.0,
                network_difficulty: Some(10.0),
            },
        )
        .await
        .unwrap();

    let (status, body) = get_json(
        build_router(state.clone(), state.app_config.clone()),
        "/found_blocks/summary",
    )
    .await;

    assert_eq!(status, http::StatusCode::OK);
    assert_eq!(
        body["effort_averages"],
        serde_json::json!({
            "newest_10": 15.0,
            "newest_50": 15.0,
            "newest_100": 15.0,
            "all": 15.0,
        })
    );
    assert_eq!(body["blocks"][0]["effort"]["work"], 100.0);
}

#[tokio::test]
async fn test_found_blocks_summary_route_rejects_invalid_num_and_window() {
    let (state, _temp_dir) = build_test_state(NodeHandle::new_for_test()).await;

    let (status, body) = get_json(
        build_router(state.clone(), state.app_config.clone()),
        "/found_blocks/summary?num=0",
    )
    .await;
    assert_eq!(status, http::StatusCode::BAD_REQUEST);
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("num must be between 1 and 100")
    );

    let (status, body) = get_json(
        build_router(state.clone(), state.app_config.clone()),
        "/found_blocks/summary?num=101",
    )
    .await;
    assert_eq!(status, http::StatusCode::BAD_REQUEST);
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("num must be between 1 and 100")
    );

    let (status, body) = get_json(
        build_router(state.clone(), state.app_config.clone()),
        "/found_blocks/summary?window=0",
    )
    .await;
    assert_eq!(status, http::StatusCode::BAD_REQUEST);
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("window must be between 1 and")
    );

    let (status, body) = get_json(
        build_router(state.clone(), state.app_config.clone()),
        "/found_blocks/summary?window=31536001",
    )
    .await;
    assert_eq!(status, http::StatusCode::BAD_REQUEST);
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("window must be between 1 and")
    );
}

#[tokio::test]
async fn test_found_blocks_summary_route_builds_window_chart_points_and_tag_counts() {
    let (state, _temp_dir) = build_test_state(NodeHandle::new_for_test()).await;
    let blocks = build_confirmed_test_chain(&state.chain_store_handle, 4).await;
    let now = unix_now();
    let recent_time = (now - 10) as u32;
    let older_time = (now - 1000) as u32;
    let recent = FoundBlock {
        bitcoin_height: 101,
        bitcoin_blockhash: bitcoin::BlockHash::from_str(&"aa".repeat(32)).unwrap(),
        share_blockhash: blocks[1].block_hash(),
        bitcoin_time: recent_time,
        miner_bitcoin_address: "miner".to_string(),
        effort: None,
    };
    let older = FoundBlock {
        bitcoin_height: 100,
        bitcoin_blockhash: bitcoin::BlockHash::from_str(&"bb".repeat(32)).unwrap(),
        share_blockhash: bitcoin::BlockHash::from_str(&"cc".repeat(32)).unwrap(),
        bitcoin_time: older_time,
        miner_bitcoin_address: "miner".to_string(),
        effort: None,
    };
    state
        .chain_store_handle
        .record_accepted_found_block(older)
        .await
        .unwrap();
    state
        .chain_store_handle
        .record_accepted_found_block(recent)
        .await
        .unwrap();

    let (status, body) = get_json(
        build_router(state.clone(), state.app_config.clone()),
        "/found_blocks/summary?window=100",
    )
    .await;
    assert_eq!(status, http::StatusCode::OK);
    assert_eq!(
        body["window"],
        serde_json::json!({
            "seconds": 100,
            "chart_blocks": [{
                "bitcoin_height": 101,
                "bitcoin_time": recent_time,
            }],
            "tag_counts": [{
                "tag": "P2Poolv2",
                "count": 1,
            }],
        })
    );

    let (status, body) = get_json(
        build_router(state.clone(), state.app_config.clone()),
        "/found_blocks/summary?window=2000",
    )
    .await;
    assert_eq!(status, http::StatusCode::OK);
    assert_eq!(body["window"]["seconds"], 2000);
    assert_eq!(
        body["window"]["chart_blocks"],
        serde_json::json!([
            {
                "bitcoin_height": 101,
                "bitcoin_time": recent_time,
            },
            {
                "bitcoin_height": 100,
                "bitcoin_time": older_time,
            },
        ])
    );
    assert_eq!(
        body["window"]["tag_counts"],
        serde_json::json!([
            {
                "tag": "P2Poolv2",
                "count": 1,
            },
            {
                "tag": null,
                "count": 1,
            },
        ])
    );
}

#[tokio::test]
async fn test_found_block_route_returns_an_accepted_block_with_its_tag() {
    let (state, _temp_dir) = build_test_state(NodeHandle::new_for_test()).await;
    let blocks = build_confirmed_test_chain(&state.chain_store_handle, 4).await;
    let blockhash = bitcoin::BlockHash::from_str(&"aa".repeat(32)).unwrap();
    let found = FoundBlock {
        bitcoin_height: 101,
        bitcoin_blockhash: blockhash,
        share_blockhash: blocks[1].block_hash(),
        bitcoin_time: 1_700_000_000,
        miner_bitcoin_address: "miner".to_string(),
        effort: None,
    };
    state
        .chain_store_handle
        .record_accepted_found_block(found)
        .await
        .unwrap();

    let (status, body) = get_json(
        build_router(state.clone(), state.app_config.clone()),
        &format!("/found_block?hash={blockhash}"),
    )
    .await;

    assert_eq!(status, http::StatusCode::OK);
    assert_eq!(body["bitcoin_height"], 101);
    assert_eq!(body["bitcoin_blockhash"], blockhash.to_string());
    assert_eq!(body["share_blockhash"], blocks[1].block_hash().to_string());
    assert_eq!(body["coinbase_tag"], "P2Poolv2");
}

#[tokio::test]
async fn test_found_block_route_rejects_missing_and_malformed_hashes() {
    let (state, _temp_dir) = build_test_state(NodeHandle::new_for_test()).await;

    let (status, body) = get_json(
        build_router(state.clone(), state.app_config.clone()),
        "/found_block",
    )
    .await;
    assert_eq!(status, http::StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "hash is required");

    let (status, body) = get_json(
        build_router(state.clone(), state.app_config.clone()),
        "/found_block?hash=nothex",
    )
    .await;
    assert_eq!(status, http::StatusCode::BAD_REQUEST);
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("Invalid blockhash 'nothex'")
    );
}

#[tokio::test]
async fn test_found_block_route_answers_404_for_unknown_and_orphaned_blocks() {
    let (state, _temp_dir) = build_test_state(NodeHandle::new_for_test()).await;
    let unknown_hash = bitcoin::BlockHash::from_str(&"aa".repeat(32)).unwrap();
    let (status, body) = get_json(
        build_router(state.clone(), state.app_config.clone()),
        &format!("/found_block?hash={unknown_hash}"),
    )
    .await;
    assert_eq!(status, http::StatusCode::NOT_FOUND);
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains(&unknown_hash.to_string())
    );

    let orphaned_hash = bitcoin::BlockHash::from_str(&"cc".repeat(32)).unwrap();
    let orphaned = FoundBlock {
        bitcoin_height: 100,
        bitcoin_blockhash: orphaned_hash,
        share_blockhash: bitcoin::BlockHash::from_str(&"dd".repeat(32)).unwrap(),
        bitcoin_time: 1_700_000_000,
        miner_bitcoin_address: "miner".to_string(),
        effort: None,
    };
    state
        .chain_store_handle
        .record_accepted_found_block(orphaned.clone())
        .await
        .unwrap();
    state
        .chain_store_handle
        .record_orphaned_found_block(orphaned)
        .await
        .unwrap();

    let (status, _) = get_json(
        build_router(state.clone(), state.app_config.clone()),
        &format!("/found_block?hash={orphaned_hash}"),
    )
    .await;
    assert_eq!(status, http::StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_found_block_shares_route_returns_empty_for_missing_and_blank_hashes() {
    let (state, _temp_dir) = build_test_state(NodeHandle::new_for_test()).await;

    let (status, body) = get_json(
        build_router(state.clone(), state.app_config.clone()),
        "/found_block_shares",
    )
    .await;
    assert_eq!(status, http::StatusCode::OK);
    assert_eq!(body, serde_json::json!([]));

    let (status, body) = get_json(
        build_router(state.clone(), state.app_config.clone()),
        "/found_block_shares?hashes=%20%20",
    )
    .await;
    assert_eq!(status, http::StatusCode::OK);
    assert_eq!(body, serde_json::json!([]));
}

#[tokio::test]
async fn test_found_block_shares_route_keeps_accepted_shares_in_input_order() {
    let (state, _temp_dir) = build_test_state(NodeHandle::new_for_test()).await;
    let template = TestShareBlockBuilder::new().build().header;
    let hashes =
        store_test_header_chain(&state.chain_store_handle, &template, 3, |depth, header| {
            header.bitcoin_height = 100 + u64::from(depth);
            header.bitcoin_header.time = 1_700_000_000 + depth;
            header.bitcoin_header.nonce = depth;
        });
    let accepted_header = state
        .chain_store_handle
        .get_share_header(&hashes[1])
        .unwrap();
    let orphaned_header = state
        .chain_store_handle
        .get_share_header(&hashes[2])
        .unwrap();
    let accepted_found = FoundBlock {
        bitcoin_height: accepted_header.bitcoin_height,
        bitcoin_blockhash: accepted_header.bitcoin_header.block_hash(),
        share_blockhash: hashes[1],
        bitcoin_time: accepted_header.bitcoin_header.time,
        miner_bitcoin_address: accepted_header.miner_bitcoin_address.to_string(),
        effort: None,
    };
    let orphaned_found = FoundBlock {
        bitcoin_height: orphaned_header.bitcoin_height,
        bitcoin_blockhash: orphaned_header.bitcoin_header.block_hash(),
        share_blockhash: hashes[2],
        bitcoin_time: orphaned_header.bitcoin_header.time,
        miner_bitcoin_address: orphaned_header.miner_bitcoin_address.to_string(),
        effort: None,
    };
    state
        .chain_store_handle
        .record_accepted_found_block(accepted_found)
        .await
        .unwrap();
    state
        .chain_store_handle
        .record_accepted_found_block(orphaned_found.clone())
        .await
        .unwrap();
    state
        .chain_store_handle
        .record_orphaned_found_block(orphaned_found)
        .await
        .unwrap();
    let missing = bitcoin::BlockHash::from_str(&"77".repeat(32)).unwrap();

    let (status, body) = get_json(
        build_router(state.clone(), state.app_config.clone()),
        &format!(
            "/found_block_shares?hashes={},{},{},{}",
            hashes[0], hashes[2], missing, hashes[1]
        ),
    )
    .await;

    assert_eq!(status, http::StatusCode::OK);
    assert_eq!(body, serde_json::json!([hashes[1].to_string()]));
}

#[tokio::test]
async fn test_found_block_shares_route_rejects_malformed_empty_and_oversized_batches() {
    let (state, _temp_dir) = build_test_state(NodeHandle::new_for_test()).await;

    let (status, body) = get_json(
        build_router(state.clone(), state.app_config.clone()),
        "/found_block_shares?hashes=nothex",
    )
    .await;
    assert_eq!(status, http::StatusCode::BAD_REQUEST);
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("Invalid blockhash 'nothex'")
    );

    let (status, body) = get_json(
        build_router(state.clone(), state.app_config.clone()),
        "/found_block_shares?hashes=,",
    )
    .await;
    assert_eq!(status, http::StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "Invalid empty blockhash in hashes");

    let hash = "aa".repeat(32);
    let many_hashes = format!("{hash}{}", format!(",{hash}").repeat(100));
    let (status, body) = get_json(
        build_router(state.clone(), state.app_config.clone()),
        &format!("/found_block_shares?hashes={many_hashes}"),
    )
    .await;
    assert_eq!(status, http::StatusCode::BAD_REQUEST);
    assert!(body["error"].as_str().unwrap().contains("at most 100"));
}

#[tokio::test]
async fn test_payout_trees_route_returns_json_list() {
    let (state, _temp_dir) = build_test_state(NodeHandle::new_for_test()).await;
    let app = build_router(state.clone(), state.app_config.clone());

    let (status, body) = get_json(app, "/payout_trees").await;
    assert_eq!(status, http::StatusCode::OK);
    assert!(body.as_array().unwrap().is_empty());
}

#[tokio::test]
async fn test_payout_tree_route_rejects_a_bad_txid_and_misses_an_unknown_one() {
    let (state, _temp_dir) = build_test_state(NodeHandle::new_for_test()).await;

    let (status, _) = get_json(
        build_router(state.clone(), state.app_config.clone()),
        "/payout_tree?coinbase_txid=nothex",
    )
    .await;
    assert_eq!(status, http::StatusCode::BAD_REQUEST);
    let (status, _) = get_json(
        build_router(state.clone(), state.app_config.clone()),
        &format!("/payout_tree?coinbase_txid={}", "11".repeat(32)),
    )
    .await;
    assert_eq!(status, http::StatusCode::NOT_FOUND);
}

#[test]
fn test_api_on_ipv4_loopback_without_login_serves_no_other_host() {
    assert!(!serves_other_hosts_without_login(
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        false,
        Network::Bitcoin
    ));
}

#[test]
fn test_api_on_ipv6_loopback_without_login_serves_no_other_host() {
    assert!(!serves_other_hosts_without_login(
        IpAddr::V6(Ipv6Addr::LOCALHOST),
        false,
        Network::Bitcoin
    ));
}

#[test]
fn test_api_on_every_ipv4_interface_without_login_serves_other_hosts() {
    assert!(serves_other_hosts_without_login(
        IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        false,
        Network::Bitcoin
    ));
}

#[test]
fn test_api_on_every_ipv6_interface_without_login_serves_other_hosts() {
    assert!(serves_other_hosts_without_login(
        IpAddr::V6(Ipv6Addr::UNSPECIFIED),
        false,
        Network::Bitcoin
    ));
}

#[test]
fn test_api_on_a_public_address_without_login_serves_other_hosts() {
    //* 203.0.113.7 is TEST-NET-3, standing in for a server's public address.
    assert!(serves_other_hosts_without_login(
        IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7)),
        false,
        Network::Bitcoin
    ));
}

#[test]
fn test_api_on_every_interface_on_chipnet_without_login_serves_other_hosts() {
    //* Chipnet's legacy network is testnet.
    assert!(serves_other_hosts_without_login(
        IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        false,
        Network::Testnet
    ));
}

#[test]
fn test_api_on_every_interface_with_login_is_not_flagged() {
    assert!(!serves_other_hosts_without_login(
        IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        true,
        Network::Bitcoin
    ));
}

#[test]
fn test_api_on_every_interface_on_regtest_without_login_is_not_flagged() {
    assert!(!serves_other_hosts_without_login(
        IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        false,
        Network::Regtest
    ));
}

#[tokio::test]
async fn test_start_api_server_refuses_user_with_password_but_no_token() {
    let (state, _temp_dir) = build_test_state(NodeHandle::new_for_test()).await;
    let config = ApiConfig {
        hostname: "127.0.0.1".to_string(),
        port: 0,
        auth_user: Some("operator".to_string()),
        auth_token: None,
        auth_password: Some("pw".to_string()),
        cors_allowed: false,
        public_dashboard: false,
        web_root: None,
    };
    let error = start_api_server(
        config,
        state.chain_store_handle.clone(),
        state.metrics_handle.clone(),
        state.tracker_handle.clone(),
        state.node_handle.clone(),
        state.monitoring_event_sender.clone(),
        Network::Regtest,
        None,
        None,
        None,
        None,
        0,
        0,
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    assert!(error.to_string().contains("auth_token"), "{error}");
}

#[tokio::test]
async fn test_start_api_server_refuses_token_without_user() {
    let (state, _temp_dir) = build_test_state(NodeHandle::new_for_test()).await;
    let config = ApiConfig {
        hostname: "127.0.0.1".to_string(),
        port: 0,
        auth_user: None,
        auth_token: Some("salt$hmac".to_string()),
        auth_password: None,
        cors_allowed: false,
        public_dashboard: false,
        web_root: None,
    };
    let error = start_api_server(
        config,
        state.chain_store_handle.clone(),
        state.metrics_handle.clone(),
        state.tracker_handle.clone(),
        state.node_handle.clone(),
        state.monitoring_event_sender.clone(),
        Network::Regtest,
        None,
        None,
        None,
        None,
        0,
        0,
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    assert!(error.to_string().contains("auth_user"), "{error}");
}

/// The API answers from the start: with how far the start is, then, on the
/// same port and connection, with everything.
#[tokio::test]
async fn the_api_serves_the_start_and_then_the_node_on_one_connection() {
    let (state, _temp_dir) = build_test_state(NodeHandle::new_for_test()).await;
    let config = ApiConfig {
        hostname: "127.0.0.1".to_string(),
        port: 0,
        auth_user: None,
        auth_token: None,
        auth_password: None,
        cors_allowed: false,
        public_dashboard: false,
        web_root: None,
    };
    let server = ApiServer::open(config, Network::Regtest, None, NodeWatch::default())
        .await
        .unwrap();
    let address = format!("http://127.0.0.1:{}", server.port());
    let client = reqwest::Client::new();

    let health = client
        .get(format!("{address}/health"))
        .send()
        .await
        .unwrap();
    assert_eq!(health.status(), StatusCode::SERVICE_UNAVAILABLE);
    let page = client
        .get(format!("{address}/dashboard"))
        .send()
        .await
        .unwrap();
    assert!(page.text().await.unwrap().contains("This node is starting"));

    let shutdown_tx = server
        .serve_node(RunningNode {
            chain_store_handle: state.chain_store_handle.clone(),
            metrics_handle: state.metrics_handle.clone(),
            tracker_handle: state.tracker_handle.clone(),
            node_handle: state.node_handle.clone(),
            monitoring_event_sender: state.monitoring_event_sender.clone(),
            pplns_window: None,
            sv2_port: None,
            sv2_pubkey: None,
            node_fee_bp: 0,
            donation_bp: 0,
            miner_terms: MinerTerms::default(),
            out_of_band: None,
        })
        .await;

    let health = client
        .get(format!("{address}/health"))
        .send()
        .await
        .unwrap();
    assert_eq!(health.status(), StatusCode::OK);
    assert_eq!(health.text().await.unwrap(), "OK");
    let status: serde_json::Value = client
        .get(format!("{address}/node_status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["stage"], "running");
    assert!(status["mining"]["work_height"].is_null());

    shutdown_tx.send(()).unwrap();
    let refused = async {
        while client.get(format!("{address}/health")).send().await.is_ok() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), refused)
        .await
        .expect("the server to stop listening");
}

/// A start that fails drops the server, which frees its port.
#[tokio::test]
async fn an_api_server_dropped_during_the_start_stops_listening() {
    let config = ApiConfig {
        hostname: "127.0.0.1".to_string(),
        port: 0,
        auth_user: None,
        auth_token: None,
        auth_password: None,
        cors_allowed: false,
        public_dashboard: false,
        web_root: None,
    };
    let server = ApiServer::open(config, Network::Regtest, None, NodeWatch::default())
        .await
        .unwrap();
    let port = server.port();

    drop(server);

    let freed = async {
        while TcpListener::bind(("127.0.0.1", port)).await.is_err() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), freed)
        .await
        .expect("the port to be free");
}
