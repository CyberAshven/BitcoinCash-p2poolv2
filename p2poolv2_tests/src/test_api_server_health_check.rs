// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use base64::Engine;
use bitcoin::block::Header;
use bitcoin::hashes::Hash;
use bitcoin::pow::CompactTarget;
use bitcoin::{BlockHash, Network, Target, TxMerkleNode};
use p2poolv2_api::api::error::ApiError;
use p2poolv2_api::start_api_server;
use p2poolv2_lib::accounting::{
    payout::build_payout_for_mode, payout::simple_pplns::SimplePplnsShare,
    stats::metrics::start_metrics,
};
use p2poolv2_lib::address::bch_share::BchShareNetwork;
use p2poolv2_lib::config::{ApiConfig, BitcoinCashNetwork, Chain, PoolMode, StratumConfig};
use p2poolv2_lib::monitoring_events::create_monitoring_event_channel;
use p2poolv2_lib::node::actor::NodeHandle;
use p2poolv2_lib::pool_difficulty::PoolDifficulty;
use p2poolv2_lib::shares::bch_asert::BchAsert;
use p2poolv2_lib::shares::bch_genesis;
use p2poolv2_lib::shares::bch_headers::KnownBchHeader;
use p2poolv2_lib::stratum::sv2::PoolTransactionCache;
use p2poolv2_lib::stratum::work::block_template::BlockTemplate;
use p2poolv2_lib::stratum::work::coinbase_tag::{NodeCoinbaseTag, ShareChainId};
use p2poolv2_lib::stratum::work::notify::{NotifyCmd, start_notify};
use p2poolv2_lib::stratum::work::tracker::start_tracker_actor;
use p2poolv2_lib::test_utils::{
    setup_test_bitcoin_cash_chain_store_handle, setup_test_chain_store_handle,
};
use reqwest::{Client, header};
use std::sync::Arc;
use time::macros::datetime;
use tokio::sync::{mpsc, watch};
use tokio::time::{Duration, sleep, timeout};

#[tokio::test]
async fn test_api_server_without_authentication() -> Result<(), ApiError> {
    let (chain_store_handle, temp_dir) = setup_test_chain_store_handle(true).await;

    let tracker_handle = start_tracker_actor();
    // Start metrics actor
    let metrics_handle = start_metrics(temp_dir.path().to_str().unwrap().to_string())
        .await
        .map_err(|e| ApiError::ServerError(e.to_string()))?;

    let api_config = ApiConfig {
        hostname: "127.0.0.1".into(),
        port: 0,
        auth_user: None,
        auth_token: None,
        auth_password: None,
        cors_allowed: false,
        public_dashboard: false,
        web_root: None,
    };

    // Start API server with the new signature
    let node_handle = NodeHandle::new_for_test();
    let (shutdown_tx, actual_port) = start_api_server(
        api_config.clone(),
        chain_store_handle,
        metrics_handle,
        tracker_handle,
        node_handle,
        create_monitoring_event_channel(),
        bitcoin::Network::Signet,
        None,
        None,
        None,
        None,
        0,
        0,
        None,
    )
    .await
    .map_err(|e| ApiError::ServerError(e.to_string()))?;

    // Give server a moment to start
    sleep(Duration::from_millis(500)).await;

    let client = Client::new();

    // Check /health endpoint
    let response = client
        .get(format!("http://127.0.0.1:{actual_port}/health"))
        .send()
        .await
        .map_err(|e| ApiError::ServerError(e.to_string()))?;

    assert!(
        response.status().is_success(),
        "Health endpoint did not return 200 OK"
    );
    let body = response
        .text()
        .await
        .map_err(|e| ApiError::ServerError(e.to_string()))?;
    assert_eq!(body, "OK", "Health endpoint returned unexpected body");

    // Send shutdown signal
    let _ = shutdown_tx.send(());

    // Give server a moment to shut down
    sleep(Duration::from_millis(200)).await;

    let result = client
        .get(format!("http://127.0.0.1:{actual_port}/health"))
        .send()
        .await;

    assert!(
        result.is_err(),
        "API server should not respond after shutdown"
    );

    Ok(())
}

#[tokio::test]
async fn test_api_server_accepts_hostname() -> Result<(), ApiError> {
    let (chain_store_handle, temp_dir) = setup_test_chain_store_handle(true).await;
    let tracker_handle = start_tracker_actor();
    let metrics_handle = start_metrics(temp_dir.path().to_str().unwrap().to_string())
        .await
        .map_err(|error| ApiError::ServerError(error.to_string()))?;
    let api_config = ApiConfig {
        hostname: "localhost".into(),
        port: 0,
        auth_user: None,
        auth_token: None,
        auth_password: None,
        cors_allowed: false,
        public_dashboard: false,
        web_root: None,
    };
    let node_handle = NodeHandle::new_for_test();

    let (shutdown_tx, actual_port) = start_api_server(
        api_config,
        chain_store_handle,
        metrics_handle,
        tracker_handle,
        node_handle,
        create_monitoring_event_channel(),
        bitcoin::Network::Signet,
        None,
        None,
        None,
        None,
        0,
        0,
        None,
    )
    .await
    .map_err(|error| ApiError::ServerError(error.to_string()))?;

    // Connect over IPv4 explicitly: where localhost resolves to ::1 first,
    // this fails unless the server listens on every resolved address.
    let response = Client::new()
        .get(format!("http://127.0.0.1:{actual_port}/health"))
        .send()
        .await
        .map_err(|error| ApiError::ServerError(error.to_string()))?;

    assert!(
        response.status().is_success(),
        "Health endpoint did not return 200 OK"
    );
    let body = response
        .text()
        .await
        .map_err(|error| ApiError::ServerError(error.to_string()))?;
    assert_eq!(body, "OK", "Health endpoint returned unexpected body");

    let _ = shutdown_tx.send(());
    Ok(())
}

#[tokio::test]
async fn test_api_server_with_authentication() -> Result<(), ApiError> {
    let (chain_store_handle, temp_dir) = setup_test_chain_store_handle(true).await;
    let tracker_handle = start_tracker_actor();
    // Start metrics actor
    let metrics_handle = start_metrics(temp_dir.path().to_str().unwrap().to_string())
        .await
        .map_err(|e| ApiError::ServerError(e.to_string()))?;

    // Known test credentials from gen_auth with fixed salt
    // Generated with: gen_auth testuser testpassword
    // This is a test token with salt=0123456789abcdef0123456789abcdef
    let test_salt = "0123456789abcdef0123456789abcdef";
    let test_password = "testpassword";

    // Pre-computed HMAC-SHA256 for salt=0123456789abcdef0123456789abcdef, password=testpassword
    let test_hmac = "ae9b643bfa9f224a9c11accafec1ab89c3851c54ac036af2ac7f5b7a7d064fcb";
    let test_token = format!("{test_salt}${test_hmac}");

    let api_config = ApiConfig {
        hostname: "127.0.0.1".into(),
        port: 0,
        auth_user: Some("testuser".to_string()),
        auth_token: Some(test_token),
        auth_password: None,
        cors_allowed: false,
        public_dashboard: false,
        web_root: None,
    };

    // Start API server with authentication
    let node_handle = NodeHandle::new_for_test();
    let (shutdown_tx, actual_port) = start_api_server(
        api_config.clone(),
        chain_store_handle,
        metrics_handle,
        tracker_handle,
        node_handle,
        create_monitoring_event_channel(),
        bitcoin::Network::Signet,
        None,
        None,
        None,
        None,
        0,
        0,
        None,
    )
    .await
    .map_err(|e| ApiError::ServerError(e.to_string()))?;

    // Give server a moment to start
    sleep(Duration::from_millis(500)).await;

    let client = Client::new();

    // Test 1: Request without auth should fail
    let response = client
        .get(format!("http://127.0.0.1:{actual_port}/health"))
        .send()
        .await
        .map_err(|e| ApiError::ServerError(e.to_string()))?;

    assert_eq!(
        response.status(),
        reqwest::StatusCode::UNAUTHORIZED,
        "Request without auth should return 401"
    );

    // Test 2: Request with invalid credentials should fail
    let invalid_auth = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode("testuser:wrongpassword")
    );
    let response = client
        .get(format!("http://127.0.0.1:{actual_port}/health"))
        .header(header::AUTHORIZATION, invalid_auth)
        .send()
        .await
        .map_err(|e| ApiError::ServerError(e.to_string()))?;

    assert_eq!(
        response.status(),
        reqwest::StatusCode::UNAUTHORIZED,
        "Request with invalid password should return 401"
    );

    // Test 3: Request with valid credentials should succeed
    let valid_auth = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("testuser:{test_password}"))
    );
    let response = client
        .get(format!("http://127.0.0.1:{actual_port}/health"))
        .header(header::AUTHORIZATION, valid_auth.clone())
        .send()
        .await
        .map_err(|e| ApiError::ServerError(e.to_string()))?;

    assert!(
        response.status().is_success(),
        "Request with valid auth should return 200 OK"
    );
    let body = response
        .text()
        .await
        .map_err(|e| ApiError::ServerError(e.to_string()))?;
    assert_eq!(body, "OK", "Health endpoint returned unexpected body");

    // Test 4: Metrics endpoint should also require auth
    let response = client
        .get(format!("http://127.0.0.1:{actual_port}/metrics"))
        .header(header::AUTHORIZATION, valid_auth)
        .send()
        .await
        .map_err(|e| ApiError::ServerError(e.to_string()))?;

    assert!(
        response.status().is_success(),
        "Metrics endpoint with valid auth should return 200 OK"
    );

    // Send shutdown signal
    let _ = shutdown_tx.send(());

    // Give server a moment to shut down
    sleep(Duration::from_millis(200)).await;

    Ok(())
}

#[tokio::test]
async fn test_pplns_shares_endpoint_get_all() -> Result<(), ApiError> {
    let (chain_store_handle, temp_dir) = setup_test_chain_store_handle(true).await;

    // Start tracker actor
    let tracker_handle = start_tracker_actor();
    // Start metrics actor
    let metrics_handle = p2poolv2_lib::accounting::stats::metrics::start_metrics(
        temp_dir.path().to_str().unwrap().to_string(),
    )
    .await
    .map_err(|e| ApiError::ServerError(e.to_string()))?;

    // API config without auth - port 0 lets OS assign a free port
    let api_config = p2poolv2_lib::config::ApiConfig {
        hostname: "127.0.0.1".into(),
        port: 0,
        auth_user: None,
        auth_token: None,
        auth_password: None,
        cors_allowed: false,
        public_dashboard: false,
        web_root: None,
    };

    // Start API server
    let node_handle = NodeHandle::new_for_test();
    let (shutdown_tx, actual_port) = p2poolv2_api::start_api_server(
        api_config.clone(),
        chain_store_handle.clone(),
        metrics_handle,
        tracker_handle,
        node_handle,
        create_monitoring_event_channel(),
        bitcoin::Network::Signet,
        None,
        None,
        None,
        None,
        0,
        0,
        None,
    )
    .await
    .map_err(|e| ApiError::ServerError(e.to_string()))?;

    sleep(Duration::from_millis(500)).await;

    // Insert test shares
    let user_id = chain_store_handle
        .add_user("tb1qtestaddress".to_string())
        .await
        .map_err(|e| ApiError::ServerError(e.to_string()))?;

    let share1_timestamp = datetime!(2025-10-17 19:40:00 UTC).unix_timestamp() as u64;
    let share2_timestamp = datetime!(2025-10-17 19:50:00 UTC).unix_timestamp() as u64;

    let shares = vec![
        SimplePplnsShare::new(
            user_id,
            100,
            "tb1qtestaddress".to_string(),
            "worker1".to_string(),
            share1_timestamp,
            "job1".to_string(),
            "extra".to_string(),
            "nonce1".to_string(),
        ),
        SimplePplnsShare::new(
            user_id,
            101,
            "tb1qtestaddress".to_string(),
            "worker2".to_string(),
            share2_timestamp,
            "job2".to_string(),
            "extra".to_string(),
            "nonce2".to_string(),
        ),
    ];

    for share in &shares {
        chain_store_handle
            .add_pplns_share(share.clone())
            .await
            .map_err(|e| ApiError::ServerError(e.to_string()))?;
    }

    let client = Client::new();

    let start_iso = "2025-10-17T19:39:59Z";
    let end_iso = "2025-10-17T19:55:00Z";

    // Test: Get all shares
    let response = client
        .get(format!(
            "http://127.0.0.1:{actual_port}/pplns_shares?start_time={start_iso}&end_time={end_iso}&limit=10",
        ))
        .send()
        .await
        .map_err(|e| ApiError::ServerError(e.to_string()))?;
    assert!(response.status().is_success(), "Expected 200 OK");
    let body: Vec<SimplePplnsShare> = response
        .json()
        .await
        .map_err(|e| ApiError::ServerError(e.to_string()))?;
    assert_eq!(body.len(), 2, "Should return 2 shares");

    // Shutdown server
    let _ = shutdown_tx.send(());
    sleep(Duration::from_millis(200)).await;

    Ok(())
}

#[tokio::test]
async fn test_pplns_shares_endpoint_limit() -> Result<(), ApiError> {
    let (chain_store_handle, temp_dir) = setup_test_chain_store_handle(true).await;

    // Start tracker actor
    let tracker_handle = start_tracker_actor();
    // Start metrics actor
    let metrics_handle = p2poolv2_lib::accounting::stats::metrics::start_metrics(
        temp_dir.path().to_str().unwrap().to_string(),
    )
    .await
    .map_err(|e| ApiError::ServerError(e.to_string()))?;

    // API config without auth - port 0 lets OS assign a free port
    let api_config = p2poolv2_lib::config::ApiConfig {
        hostname: "127.0.0.1".into(),
        port: 0,
        auth_user: None,
        auth_token: None,
        auth_password: None,
        cors_allowed: false,
        public_dashboard: false,
        web_root: None,
    };

    // Start API server
    let node_handle = NodeHandle::new_for_test();
    let (shutdown_tx, actual_port) = p2poolv2_api::start_api_server(
        api_config.clone(),
        chain_store_handle.clone(),
        metrics_handle,
        tracker_handle,
        node_handle,
        create_monitoring_event_channel(),
        bitcoin::Network::Signet,
        None,
        None,
        None,
        None,
        0,
        0,
        None,
    )
    .await
    .map_err(|e| ApiError::ServerError(e.to_string()))?;

    sleep(Duration::from_millis(500)).await;

    // Insert test shares
    let user_id = chain_store_handle
        .add_user("tb1qtestaddress".to_string())
        .await
        .map_err(|e| ApiError::ServerError(e.to_string()))?;

    let t1 = datetime!(2025-10-17 19:40:00 UTC).unix_timestamp() as u64;
    let t2 = datetime!(2025-10-17 19:50:00 UTC).unix_timestamp() as u64;

    let shares = vec![
        SimplePplnsShare::new(
            user_id,
            100,
            "tb1qtestaddress".to_string(),
            "worker1".to_string(),
            t1,
            "job1".to_string(),
            "extra".to_string(),
            "nonce1".to_string(),
        ),
        SimplePplnsShare::new(
            user_id,
            101,
            "tb1qtestaddress".to_string(),
            "worker2".to_string(),
            t2,
            "job2".to_string(),
            "extra".to_string(),
            "nonce2".to_string(),
        ),
    ];

    for share in &shares {
        chain_store_handle
            .add_pplns_share(share.clone())
            .await
            .map_err(|e| ApiError::ServerError(e.to_string()))?;
    }

    let client = Client::new();

    // Test: Limit filtering
    let response = client
        .get(format!(
            "http://127.0.0.1:{actual_port}/pplns_shares?limit=1",
        ))
        .send()
        .await
        .map_err(|e| ApiError::ServerError(e.to_string()))?;
    let limited: Vec<SimplePplnsShare> = response
        .json()
        .await
        .map_err(|e| ApiError::ServerError(e.to_string()))?;
    assert_eq!(limited.len(), 1, "Limit=1 should return 1 share");

    // Shutdown server
    let _ = shutdown_tx.send(());
    sleep(Duration::from_millis(200)).await;

    Ok(())
}

#[tokio::test]
async fn test_pplns_shares_endpoint_time_filter() -> Result<(), ApiError> {
    let (chain_store_handle, temp_dir) = setup_test_chain_store_handle(true).await;

    let tracker_handle = start_tracker_actor();
    // Start metrics actor
    let metrics_handle = p2poolv2_lib::accounting::stats::metrics::start_metrics(
        temp_dir.path().to_str().unwrap().to_string(),
    )
    .await
    .map_err(|e| ApiError::ServerError(e.to_string()))?;

    // API config without auth - port 0 lets OS assign a free port
    let api_config = p2poolv2_lib::config::ApiConfig {
        hostname: "127.0.0.1".into(),
        port: 0,
        auth_user: None,
        auth_token: None,
        auth_password: None,
        cors_allowed: false,
        public_dashboard: false,
        web_root: None,
    };

    // Start API server
    let node_handle = NodeHandle::new_for_test();
    let (shutdown_tx, actual_port) = p2poolv2_api::start_api_server(
        api_config.clone(),
        chain_store_handle.clone(),
        metrics_handle,
        tracker_handle,
        node_handle,
        create_monitoring_event_channel(),
        bitcoin::Network::Signet,
        None,
        None,
        None,
        None,
        0,
        0,
        None,
    )
    .await
    .map_err(|e| ApiError::ServerError(e.to_string()))?;

    sleep(Duration::from_millis(500)).await;

    // Insert test shares
    let user_id = chain_store_handle
        .add_user("tb1qtestaddress".to_string())
        .await
        .map_err(|e| ApiError::ServerError(e.to_string()))?;

    let share1_timestamp = datetime!(2025-10-17 19:40:00 UTC).unix_timestamp() as u64;
    let share2_timestamp = datetime!(2025-10-17 19:50:00 UTC).unix_timestamp() as u64;

    let shares = vec![
        SimplePplnsShare::new(
            user_id,
            100,
            "tb1qtestaddress".to_string(),
            "worker1".to_string(),
            share1_timestamp,
            "job1".to_string(),
            "extra".to_string(),
            "nonce1".to_string(),
        ),
        SimplePplnsShare::new(
            user_id,
            101,
            "tb1qtestaddress".to_string(),
            "worker2".to_string(),
            share2_timestamp,
            "job2".to_string(),
            "extra".to_string(),
            "nonce2".to_string(),
        ),
    ];

    for share in &shares {
        chain_store_handle
            .add_pplns_share(share.clone())
            .await
            .map_err(|e| ApiError::ServerError(e.to_string()))?;
    }

    let client = Client::new();

    // Test: Time filtering
    let response = client
        .get(format!(
            "http://127.0.0.1:{actual_port}/pplns_shares?start_time=2025-10-17T19:40:01Z&end_time=2025-10-17T19:50:00Z",
        ))
        .send()
        .await
        .map_err(|e| ApiError::ServerError(e.to_string()))?;
    let filtered: Vec<SimplePplnsShare> = response
        .json()
        .await
        .map_err(|e| ApiError::ServerError(e.to_string()))?;
    assert_eq!(filtered.len(), 1, "Time filter should return 1 share");
    assert_eq!(
        filtered[0].n_time, share2_timestamp,
        "Returned share should have correct timestamp"
    );

    // Shutdown server
    let _ = shutdown_tx.send(());
    sleep(Duration::from_millis(200)).await;

    Ok(())
}

#[tokio::test]
async fn test_live_effort_and_hashrate_use_chain_difficulty_on_min_diff_chipnet_template() {
    let (chain_store_handle, temp_dir) =
        setup_test_bitcoin_cash_chain_store_handle(BitcoinCashNetwork::Chipnet).await;
    let genesis = bch_genesis::build(BchShareNetwork::Chipnet).unwrap();
    let genesis_hash = genesis.block_hash();
    chain_store_handle
        .init_or_setup_genesis(genesis)
        .await
        .unwrap();

    let parent_height = 340_000;
    let parent_ticks = 332_450 * 600 + (i64::from(parent_height) - 332_450) * 60;
    let tick_delta = parent_ticks - i64::from(BchAsert::CHIPNET.anchor_height) * 600;
    let parent_time = u32::try_from(BchAsert::CHIPNET.anchor_parent_time + tick_delta - 36_000)
        .expect("chipnet parent time fits u32");
    let parent = KnownBchHeader {
        height: parent_height,
        header: Header {
            version: bitcoin::block::Version::TWO,
            prev_blockhash: BlockHash::all_zeros(),
            merkle_root: TxMerkleNode::all_zeros(),
            time: parent_time,
            bits: CompactTarget::from_consensus(0x1d00_ffff),
            nonce: 0,
        },
        ticks: parent_ticks,
        next_interval: 60,
    };
    let parent_hash = parent.block_hash();
    chain_store_handle
        .add_bch_headers(vec![parent])
        .await
        .unwrap();
    chain_store_handle
        .set_bch_best_chain(vec![(parent_height, parent_hash)], parent_height)
        .await
        .unwrap();

    let required_bits = BchAsert::CHIPNET
        .next_bits(parent.tick_info(), parent.header.time)
        .expect("ASERT governs chipnet above its anchor");
    let expected_chain_difficulty = Target::from_compact(required_bits).difficulty_float();
    assert!(
        expected_chain_difficulty > 10.0,
        "fixture must exceed difficulty 10 to distinguish chain difficulty from 1.0, got {expected_chain_difficulty}"
    );

    let mut raw_stratum_config = StratumConfig::new_for_test_default();
    raw_stratum_config.network = Network::Testnet;
    raw_stratum_config.chain = Chain::BitcoinCash;
    raw_stratum_config.bitcoin_cash_network = Some(BitcoinCashNetwork::Chipnet);
    raw_stratum_config.mode = PoolMode::P2poolv2;
    raw_stratum_config.bootstrap_address =
        "bchtest:qr3rryn6ugv8qpk82ccaqzk4ras92vpluvr2yclquu".to_string();
    let stratum_config = raw_stratum_config.parse().unwrap();

    let tracker_handle = start_tracker_actor();
    let metrics_handle = start_metrics(temp_dir.path().to_str().unwrap().to_string())
        .await
        .unwrap();
    metrics_handle
        .record_confirmed_share(expected_chain_difficulty * 0.5)
        .await
        .unwrap();

    let (payout, _pplns_window) = build_payout_for_mode(
        stratum_config.mode,
        stratum_config.network,
        stratum_config.chain,
        stratum_config.bitcoin_cash_network,
    );
    let pool_difficulty = PoolDifficulty::build(&chain_store_handle, stratum_config.chain).unwrap();
    let (notify_tx, notify_rx) = mpsc::channel(4);
    let (template_tx, mut template_rx) = watch::channel(None);
    let share_chain_id =
        ShareChainId::new(stratum_config.network, stratum_config.chain, genesis_hash);
    let notify_store = chain_store_handle.clone();
    let notify_tracker = Arc::clone(&tracker_handle);
    let notify_config = stratum_config.clone();
    let notify_task = tokio::spawn(async move {
        start_notify(
            notify_rx,
            template_tx,
            notify_store,
            &notify_config,
            NodeCoinbaseTag::new("", "", share_chain_id),
            payout,
            pool_difficulty,
            PoolTransactionCache::new(),
            None,
            None,
            notify_tracker,
        )
        .await;
    });

    let api_config = ApiConfig {
        hostname: "127.0.0.1".into(),
        port: 0,
        auth_user: None,
        auth_token: None,
        auth_password: None,
        cors_allowed: false,
        public_dashboard: false,
        web_root: None,
    };
    let (shutdown_tx, actual_port) = start_api_server(
        api_config,
        chain_store_handle,
        metrics_handle,
        tracker_handle,
        NodeHandle::new_for_test(),
        create_monitoring_event_channel(),
        Network::Testnet,
        Some(BchShareNetwork::Chipnet),
        None,
        None,
        None,
        0,
        0,
        None,
    )
    .await
    .unwrap();

    let client = Client::new();
    let hashrate_before: serde_json::Value = client
        .get(format!(
            "http://127.0.0.1:{actual_port}/hashrate?window=600"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(hashrate_before["network_difficulty"].is_null());

    let mut template: BlockTemplate = serde_json::from_str(include_str!(
        "../../bitcoindrpc/test_data/bchn-regtest-template.json"
    ))
    .unwrap();
    template.previousblockhash = parent_hash.to_string();
    template.bits = "1d00ffff".to_string();
    template.target =
        "00000000ffff0000000000000000000000000000000000000000000000000000".to_string();
    template.height = parent_height + 1;
    template.curtime = parent_time + 121;
    template.validate_bch().unwrap();

    notify_tx
        .send(NotifyCmd::SendToAll {
            template: Arc::new(template),
        })
        .await
        .unwrap();
    timeout(Duration::from_secs(5), template_rx.changed())
        .await
        .unwrap()
        .unwrap();
    assert!(template_rx.borrow_and_update().is_some());

    let hashrate_after: serde_json::Value = client
        .get(format!(
            "http://127.0.0.1:{actual_port}/hashrate?window=600"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let reported_difficulty = hashrate_after["network_difficulty"]
        .as_f64()
        .expect("network_difficulty must be present after template");
    assert!(
        (reported_difficulty - expected_chain_difficulty).abs() < 1e-6,
        "expected chain difficulty {expected_chain_difficulty}, got {reported_difficulty}"
    );
    assert_eq!(hashrate_after["block_interval_secs"].as_f64(), Some(60.0));

    let metrics_body = client
        .get(format!("http://127.0.0.1:{actual_port}/metrics"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        metrics_body.contains(&format!("network_difficulty {expected_chain_difficulty}\n")),
        "missing expected network_difficulty gauge in /metrics"
    );

    let dashboard_body = client
        .get(format!("http://127.0.0.1:{actual_port}/dashboard"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        dashboard_body.contains("Effort 50%"),
        "expected Effort 50% on /dashboard"
    );
    assert!(
        dashboard_body.contains("8.23 GH/s"),
        "expected live network hashrate 8.23 GH/s on /dashboard"
    );
    assert!(
        !dashboard_body.contains("71.6 MH/s"),
        "dashboard must not show difficulty-1 network hashrate 71.6 MH/s"
    );

    let _ = shutdown_tx.send(());
    drop(notify_tx);
    notify_task.await.unwrap();
}

#[tokio::test]
async fn test_live_difficulty_stays_unset_before_header_is_known_and_falls_back_below_anchor() {
    let (chain_store_handle, temp_dir) =
        setup_test_bitcoin_cash_chain_store_handle(BitcoinCashNetwork::Chipnet).await;
    let genesis = bch_genesis::build(BchShareNetwork::Chipnet).unwrap();
    let genesis_hash = genesis.block_hash();
    chain_store_handle
        .init_or_setup_genesis(genesis)
        .await
        .unwrap();

    let below_anchor = KnownBchHeader {
        height: 100,
        header: Header {
            version: bitcoin::block::Version::TWO,
            prev_blockhash: BlockHash::all_zeros(),
            merkle_root: TxMerkleNode::all_zeros(),
            time: 1_231_006_505,
            bits: CompactTarget::from_consensus(0x1d00_ffff),
            nonce: 0,
        },
        ticks: 60_000,
        next_interval: 600,
    };
    let below_anchor_hash = below_anchor.block_hash();

    let parent_height = 340_000;
    let parent_ticks = 332_450 * 600 + (i64::from(parent_height) - 332_450) * 60;
    let tick_delta = parent_ticks - i64::from(BchAsert::CHIPNET.anchor_height) * 600;
    let parent_time = u32::try_from(BchAsert::CHIPNET.anchor_parent_time + tick_delta - 36_000)
        .expect("chipnet parent time fits u32");
    let parent = KnownBchHeader {
        height: parent_height,
        header: Header {
            version: bitcoin::block::Version::TWO,
            prev_blockhash: BlockHash::all_zeros(),
            merkle_root: TxMerkleNode::all_zeros(),
            time: parent_time,
            bits: CompactTarget::from_consensus(0x1d00_ffff),
            nonce: 0,
        },
        ticks: parent_ticks,
        next_interval: 60,
    };
    let parent_hash = parent.block_hash();
    let required_bits = BchAsert::CHIPNET
        .next_bits(parent.tick_info(), parent.header.time)
        .expect("ASERT governs chipnet above its anchor");
    let expected_chain_difficulty = Target::from_compact(required_bits).difficulty_float();
    let template_bits = CompactTarget::from_consensus(0x1d00_ffff);
    let expected_fallback_difficulty = Target::from_compact(template_bits).difficulty_float();
    assert!(
        expected_chain_difficulty > expected_fallback_difficulty * 10.0,
        "fixture must separate chain difficulty from template fallback"
    );

    let mut raw_stratum_config = StratumConfig::new_for_test_default();
    raw_stratum_config.network = Network::Testnet;
    raw_stratum_config.chain = Chain::BitcoinCash;
    raw_stratum_config.bitcoin_cash_network = Some(BitcoinCashNetwork::Chipnet);
    raw_stratum_config.mode = PoolMode::P2poolv2;
    raw_stratum_config.bootstrap_address =
        "bchtest:qr3rryn6ugv8qpk82ccaqzk4ras92vpluvr2yclquu".to_string();
    let stratum_config = raw_stratum_config.parse().unwrap();

    let tracker_handle = start_tracker_actor();
    let metrics_handle = start_metrics(temp_dir.path().to_str().unwrap().to_string())
        .await
        .unwrap();
    let (payout, _pplns_window) = build_payout_for_mode(
        stratum_config.mode,
        stratum_config.network,
        stratum_config.chain,
        stratum_config.bitcoin_cash_network,
    );
    let pool_difficulty = PoolDifficulty::build(&chain_store_handle, stratum_config.chain).unwrap();
    let (notify_tx, notify_rx) = mpsc::channel(4);
    let (template_tx, mut template_rx) = watch::channel(None);
    let share_chain_id =
        ShareChainId::new(stratum_config.network, stratum_config.chain, genesis_hash);
    let notify_store = chain_store_handle.clone();
    let notify_tracker = Arc::clone(&tracker_handle);
    let notify_config = stratum_config.clone();
    let notify_task = tokio::spawn(async move {
        start_notify(
            notify_rx,
            template_tx,
            notify_store,
            &notify_config,
            NodeCoinbaseTag::new("", "", share_chain_id),
            payout,
            pool_difficulty,
            PoolTransactionCache::new(),
            None,
            None,
            notify_tracker,
        )
        .await;
    });

    let api_config = ApiConfig {
        hostname: "127.0.0.1".into(),
        port: 0,
        auth_user: None,
        auth_token: None,
        auth_password: None,
        cors_allowed: false,
        public_dashboard: false,
        web_root: None,
    };
    let (shutdown_tx, actual_port) = start_api_server(
        api_config,
        chain_store_handle.clone(),
        metrics_handle,
        tracker_handle,
        NodeHandle::new_for_test(),
        create_monitoring_event_channel(),
        Network::Testnet,
        Some(BchShareNetwork::Chipnet),
        None,
        None,
        None,
        0,
        0,
        None,
    )
    .await
    .unwrap();

    let base_template: BlockTemplate = serde_json::from_str(include_str!(
        "../../bitcoindrpc/test_data/bchn-regtest-template.json"
    ))
    .unwrap();
    let mut above_anchor_template = base_template.clone();
    above_anchor_template.previousblockhash = parent_hash.to_string();
    above_anchor_template.bits = "1d00ffff".to_string();
    above_anchor_template.target =
        "00000000ffff0000000000000000000000000000000000000000000000000000".to_string();
    above_anchor_template.height = parent_height + 1;
    above_anchor_template.curtime = parent_time + 121;
    above_anchor_template.validate_bch().unwrap();
    let above_anchor_template = Arc::new(above_anchor_template);

    notify_tx
        .send(NotifyCmd::SendToAll {
            template: Arc::clone(&above_anchor_template),
        })
        .await
        .unwrap();
    timeout(Duration::from_secs(5), template_rx.changed())
        .await
        .unwrap()
        .unwrap();
    assert!(template_rx.borrow_and_update().is_none());

    let client = Client::new();
    let hashrate_unknown: serde_json::Value = client
        .get(format!(
            "http://127.0.0.1:{actual_port}/hashrate?window=600"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(hashrate_unknown["network_difficulty"].is_null());

    chain_store_handle
        .add_bch_headers(vec![below_anchor])
        .await
        .unwrap();
    let mut below_anchor_template = base_template;
    below_anchor_template.previousblockhash = below_anchor_hash.to_string();
    below_anchor_template.bits = "1d00ffff".to_string();
    below_anchor_template.target =
        "00000000ffff0000000000000000000000000000000000000000000000000000".to_string();
    below_anchor_template.height = below_anchor.height + 1;
    below_anchor_template.mintime = below_anchor.header.time;
    below_anchor_template.curtime = below_anchor.header.time + 60;
    below_anchor_template.validate_bch().unwrap();
    notify_tx
        .send(NotifyCmd::SendToAll {
            template: Arc::new(below_anchor_template),
        })
        .await
        .unwrap();
    timeout(Duration::from_secs(5), template_rx.changed())
        .await
        .unwrap()
        .unwrap();
    assert!(template_rx.borrow_and_update().is_some());

    let hashrate_below_anchor: serde_json::Value = client
        .get(format!(
            "http://127.0.0.1:{actual_port}/hashrate?window=600"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        hashrate_below_anchor["network_difficulty"].as_f64(),
        Some(expected_fallback_difficulty)
    );

    chain_store_handle
        .add_bch_headers(vec![parent])
        .await
        .unwrap();
    notify_tx
        .send(NotifyCmd::SendToAll {
            template: above_anchor_template,
        })
        .await
        .unwrap();
    timeout(Duration::from_secs(5), template_rx.changed())
        .await
        .unwrap()
        .unwrap();
    assert!(template_rx.borrow_and_update().is_some());

    let hashrate_known: serde_json::Value = client
        .get(format!(
            "http://127.0.0.1:{actual_port}/hashrate?window=600"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let reported_difficulty = hashrate_known["network_difficulty"]
        .as_f64()
        .expect("network_difficulty must be present after header is known");
    assert!(
        (reported_difficulty - expected_chain_difficulty).abs() < 1e-6,
        "expected chain difficulty {expected_chain_difficulty}, got {reported_difficulty}"
    );

    let _ = shutdown_tx.send(());
    drop(notify_tx);
    notify_task.await.unwrap();
}
