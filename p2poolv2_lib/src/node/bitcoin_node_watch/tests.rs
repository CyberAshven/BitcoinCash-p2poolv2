// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;
use crate::test_utils::TestLog;
use bitcoindrpc::test_utils::{mock_method, setup_mock_bitcoin_rpc};
use serde_json::json;
use wiremock::matchers::{body_partial_json, method};
use wiremock::{Mock, ResponseTemplate};

/// The answers of BCHN 29.2.1 on chipnet, synced and with eight peers,
/// without the fields that are not read.
#[tokio::test]
async fn a_synced_bchn_is_read_in_full() {
    let (mock_server, config) = setup_mock_bitcoin_rpc().await;
    mock_method(
        &mock_server,
        "getblockchaininfo",
        json!([]),
        r#"{"chain": "chip", "blocks": 395782, "headers": 395782, "verificationprogress": 1,
            "initialblockdownload": false, "warnings": "Low disk space"}"#
            .to_string(),
    )
    .await;
    mock_method(
        &mock_server,
        "getnetworkinfo",
        json!([]),
        r#"{"subversion": "/Bitcoin Cash Node:29.2.1/", "timeoffset": -40, "connections": 8,
            "warnings": "Low disk space"}"#
            .to_string(),
    )
    .await;
    mock_method(
        &mock_server,
        "getnettotals",
        json!([]),
        json!({ "timemillis": unix_millis().unwrap() }).to_string(),
    )
    .await;
    Mock::given(method("POST"))
        .and(body_partial_json(json!({ "method": "getinfo" })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": null,
            "error": {"code": -32601, "message": "Method not found"},
            "id": 0
        })))
        .mount(&mock_server)
        .await;

    let mut state = start(&config).unwrap();
    let report = state
        .wait_for(|state| state.report.is_some())
        .await
        .unwrap()
        .report
        .clone()
        .unwrap();

    //* The node runs on this computer and its peers are 40 s behind it, so
    //* this computer's clock is 40 s ahead, give or take the mock's delay.
    let clock_ahead_secs = report.clock_ahead_secs.unwrap();
    assert!((40..=42).contains(&clock_ahead_secs), "{clock_ahead_secs}");
    assert_eq!(
        report,
        BitcoinNodeReport {
            software: Some("BCHN 29.2.1".to_string()),
            initial_block_download: Some(false),
            blocks: Some(395_782),
            headers: Some(395_782),
            verification_progress: Some(1.0),
            connections: Some(8),
            warnings: vec!["Low disk space".to_string()],
            clock_ahead_secs: Some(clock_ahead_secs),
        }
    );
    assert_eq!(report.blocks_behind(), Some(0));
}

/// The answers of BCHD 0.22.4 with peers whose clock is its own. The
/// `timeoffset` of its `getnetworkinfo` is the age of its newest block while
/// it syncs.
#[tokio::test]
async fn the_age_of_a_bchds_newest_block_is_not_taken_for_a_wrong_clock() {
    let (mock_server, config) = setup_mock_bitcoin_rpc().await;
    mock_method(
        &mock_server,
        "getblockchaininfo",
        json!([]),
        r#"{"chain": "mainnet", "blocks": 7, "headers": 7}"#.to_string(),
    )
    .await;
    mock_method(
        &mock_server,
        "getnetworkinfo",
        json!([]),
        r#"{"subversion": "/bchd:0.22.4(EB32.0)/", "timeoffset": 1900, "connections": 8,
            "warnings": ""}"#
            .to_string(),
    )
    .await;
    mock_method(
        &mock_server,
        "getinfo",
        json!([]),
        r#"{"version": 220400, "timeoffset": 0, "connections": 8, "errors": ""}"#.to_string(),
    )
    .await;
    mock_method(
        &mock_server,
        "getnettotals",
        json!([]),
        json!({ "timemillis": unix_millis().unwrap() }).to_string(),
    )
    .await;

    let mut state = start(&config).unwrap();
    let report = state
        .wait_for(|state| state.report.is_some())
        .await
        .unwrap()
        .report
        .clone()
        .unwrap();

    assert_eq!(report.software.as_deref(), Some("BCHD 0.22.4"));
    let clock_ahead_secs = report.clock_ahead_secs.unwrap();
    assert!((0..=2).contains(&clock_ahead_secs), "{clock_ahead_secs}");
}

/// A node that only knows `getblockchaininfo` still answers.
#[tokio::test]
async fn a_node_with_one_of_the_calls_is_read_as_far_as_it_goes() {
    let (mock_server, config) = setup_mock_bitcoin_rpc().await;
    mock_method(
        &mock_server,
        "getblockchaininfo",
        json!([]),
        r#"{"blocks": 7}"#.to_string(),
    )
    .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": null,
            "error": {"code": -32601, "message": "Method not found"},
            "id": 0
        })))
        .mount(&mock_server)
        .await;

    let mut state = start(&config).unwrap();
    let report = state
        .wait_for(|state| state.report.is_some())
        .await
        .unwrap()
        .report
        .clone()
        .unwrap();

    assert_eq!(
        report,
        BitcoinNodeReport {
            blocks: Some(7),
            ..BitcoinNodeReport::default()
        }
    );
    assert_eq!(report.blocks_behind(), None);
}

/// With fewer than five peers BCHN's `timeoffset` is a 0 nobody measured.
#[tokio::test]
async fn the_clock_is_not_judged_by_a_node_with_few_peers() {
    let (mock_server, config) = setup_mock_bitcoin_rpc().await;
    mock_method(
        &mock_server,
        "getblockchaininfo",
        json!([]),
        r#"{"blocks": 7}"#.to_string(),
    )
    .await;
    mock_method(
        &mock_server,
        "getnetworkinfo",
        json!([]),
        r#"{"timeoffset": 0, "connections": 4}"#.to_string(),
    )
    .await;
    mock_method(
        &mock_server,
        "getnettotals",
        json!([]),
        json!({ "timemillis": unix_millis().unwrap() }).to_string(),
    )
    .await;

    let mut state = start(&config).unwrap();
    let report = state
        .wait_for(|state| state.report.is_some())
        .await
        .unwrap()
        .report
        .clone()
        .unwrap();

    assert_eq!(report.clock_ahead_secs, None);
}

/// The answer of BCHN 29.2.1 between `bitcoin-cli stop` and its end.
#[test]
fn a_web_page_is_not_part_of_the_reason() {
    let shutting_down = BitcoindRpcError::HttpError {
        status_code: 503,
        message: "<HTML><HEAD>\n<TITLE>503 Service Unavailable</TITLE>\n</HEAD></HTML>\n"
            .to_string(),
    };
    let too_busy = BitcoindRpcError::HttpError {
        status_code: 503,
        message: "Work queue depth exceeded".to_string(),
    };

    assert_eq!(reason_of(&shutting_down), "HTTP error 503");
    assert_eq!(
        reason_of(&too_busy),
        "HTTP error 503: Work queue depth exceeded"
    );
}

#[tokio::test]
async fn a_refused_login_is_told_apart_from_a_silent_node() {
    let (mock_server, config) = setup_mock_bitcoin_rpc().await;
    Mock::given(method("POST"))
        .and(body_partial_json(json!({ "method": "getblockchaininfo" })))
        .respond_with(ResponseTemplate::new(401))
        .mount(&mock_server)
        .await;

    let mut state = start(&config).unwrap();
    let failure = state
        .wait_for(|state| state.failure.is_some())
        .await
        .unwrap()
        .failure
        .clone()
        .unwrap();

    assert_eq!(failure.kind, FailureKind::LoginRefused);
    assert_eq!(failure.reason, "HTTP error 401");
}

#[test]
fn an_error_is_told_apart_by_what_the_operator_can_do() {
    let address_refused = BitcoindRpcError::HttpError {
        status_code: 403,
        message: String::new(),
    };
    let loading_its_blocks = BitcoindRpcError::RpcError {
        code: -28,
        message: "Loading block index...".to_string(),
    };
    let too_old = BitcoindRpcError::RpcError {
        code: -100,
        message: "RPC is disabled.".to_string(),
    };
    let another_program = BitcoindRpcError::HttpError {
        status_code: 404,
        message: "<html>Not Found</html>".to_string(),
    };
    let no_url = BitcoindRpcError::Other("relative URL without a base".to_string());

    assert_eq!(
        FailureKind::from(&address_refused),
        FailureKind::AddressRefused
    );
    assert_eq!(
        FailureKind::from(&loading_its_blocks),
        FailureKind::Starting
    );
    assert_eq!(FailureKind::from(&too_old), FailureKind::OutOfDate);
    assert_eq!(
        FailureKind::from(&another_program),
        FailureKind::NotUnderstood
    );
    assert_eq!(FailureKind::from(&no_url), FailureKind::NotUnderstood);
}

#[test]
fn a_silent_node_has_a_minute_before_it_needs_somebody() {
    let silent = BitcoinNodeFailure {
        since: 1_000,
        reason: "connection refused".to_string(),
        kind: FailureKind::Silent,
    };
    let starting = BitcoinNodeFailure {
        kind: FailureKind::Starting,
        ..silent.clone()
    };
    let refused = BitcoinNodeFailure {
        kind: FailureKind::LoginRefused,
        ..silent.clone()
    };
    let out_of_date = BitcoinNodeFailure {
        kind: FailureKind::OutOfDate,
        ..silent.clone()
    };

    assert!(!silent.needs_somebody(1_059));
    assert!(silent.needs_somebody(1_060));
    assert!(!starting.needs_somebody(9_000));
    assert!(refused.needs_somebody(1_000));
    assert!(out_of_date.needs_somebody(1_000));
}

/// Nothing listens at port 1. Ten minutes pass at once here, so a connection
/// may also time out before it is refused, which makes a round longer.
#[tokio::test(start_paused = true)]
async fn the_log_says_every_minute_that_there_is_no_answer() {
    let (log, _guard) = TestLog::capture();
    let config = BitcoinRpcConfig {
        url: "http://127.0.0.1:1".to_string(),
        username: "p2pool".to_string(),
        password: "p2pool".to_string(),
    };

    let _state = start(&config).unwrap();
    tokio::time::sleep(Duration::from_secs(600)).await;

    let said = log.text().matches("gives P2Pool no answer").count();
    assert!((7..=11).contains(&said), "{}", log.text());
}

/// An outage is dated from its first unanswered question, keeps the last
/// report, and is over with the next answer.
#[test]
fn an_outage_keeps_its_start_and_the_last_report() {
    let refused = BitcoindRpcError::Transport {
        message: "connection refused".to_string(),
    };
    let report = BitcoinNodeReport {
        blocks: Some(100),
        ..BitcoinNodeReport::default()
    };
    let up = BitcoinNodeState::default().answered(report.clone(), 1_000);

    let down = up.clone().failed(&refused, 1_010).failed(&refused, 1_020);

    let failure = down.failure.clone().unwrap();
    assert_eq!(failure.since, 1_010);
    assert_eq!(failure.kind, FailureKind::Silent);
    assert_eq!(down.report, Some(report.clone()));
    assert_eq!(down.answered(report, 1_030), up);
}

/// The height's age runs from the first answer that gave it.
#[test]
fn a_height_is_dated_from_when_it_was_first_seen() {
    let at_height = |blocks| BitcoinNodeReport {
        blocks: Some(blocks),
        ..BitcoinNodeReport::default()
    };
    let first = BitcoinNodeState::default().answered(at_height(100), 1_000);
    assert_eq!(first.height_seen_at, Some(1_000));
    let same = first.answered(at_height(100), 1_600);
    assert_eq!(same.height_seen_at, Some(1_000));
    let next = same.answered(at_height(101), 1_610);
    assert_eq!(next.height_seen_at, Some(1_610));
}

/// Being alone is dated from the first answer without peers, and over with
/// the first peer.
#[test]
fn a_node_without_peers_is_dated_from_its_first_answer_without_them() {
    let with_peers = |connections| BitcoinNodeReport {
        connections: Some(connections),
        ..BitcoinNodeReport::default()
    };
    let alone = BitcoinNodeState::default()
        .answered(with_peers(0), 1_000)
        .answered(with_peers(0), 1_010);
    assert_eq!(alone.alone_since, Some(1_000));
    let connected = alone.answered(with_peers(1), 1_020);
    assert_eq!(connected.alone_since, None);
    let alone_again = connected.answered(with_peers(0), 1_030);
    assert_eq!(alone_again.alone_since, Some(1_030));
}

#[test]
fn the_network_clock_is_the_nodes_corrected_by_its_peers() {
    //* Ours is 90 s ahead of the node's, whose peers are 30 s ahead of it.
    assert_eq!(seconds_ahead_of_network(90_000, 30), 60);
    //* Ours is the node's, and the peers are 45 s ahead of both.
    assert_eq!(seconds_ahead_of_network(0, 45), -45);
    assert_eq!(seconds_ahead_of_network(-1_499, 0), -1);
}
