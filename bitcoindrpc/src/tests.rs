use super::*;
use bitcoin::CompactTarget;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{body_json, header, method, path},
};

#[tokio::test]
async fn test_bitcoin_client() {
    // Start mock server
    let mock_server = MockServer::start().await;

    let auth_header = format!(
        "Basic {}",
        STANDARD.encode(format!("{}:{}", "testuser", "testpass"))
    );

    // Define expected request and response (JSON-RPC 1.0)
    Mock::given(method("POST"))
        .and(path("/"))
        .and(header("Authorization", auth_header))
        .and(body_json(serde_json::json!({
            "method": "test",
            "params": [],
            "id": 0
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "result": "test response",
            "error": null,
            "id": 0
        })))
        .mount(&mock_server)
        .await;

    let client = BitcoindRpcClient::new(&mock_server.uri(), "testuser", "testpass").unwrap();

    let params: Vec<serde_json::Value> = vec![];
    let result: String = client.request("test", params).await.unwrap();

    assert_eq!(result, "test response");
}

/// A request the node stops answering fails after the read timeout instead
/// of holding its caller for good, as a template request on a connection
/// that stopped carrying data held the template task on chipnet.
#[tokio::test]
async fn a_request_the_node_does_not_answer_fails_after_the_read_timeout() {
    let mock_server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({
                    "result": "too late",
                    "error": null,
                    "id": 0
                }))
                .set_delay(std::time::Duration::from_secs(3)),
        )
        .mount(&mock_server)
        .await;
    let client = BitcoindRpcClient::with_read_timeout(
        &mock_server.uri(),
        "user",
        "pass",
        std::time::Duration::from_millis(200),
    )
    .unwrap();

    let started = std::time::Instant::now();
    let result: Result<String, BitcoindRpcError> =
        client.request("getblocktemplate", Vec::new()).await;

    assert!(
        matches!(&result, Err(BitcoindRpcError::Transport { message }) if message.contains("timed out")),
        "the late answer was taken, or the error does not say it timed out: {result:?}"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "the request waited {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn test_bitcoin_client_with_invalid_credentials() {
    let mock_server = MockServer::start().await;

    let client = BitcoindRpcClient::new(&mock_server.uri(), "invaliduser", "invalidpass").unwrap();
    let params: Vec<serde_json::Value> = vec![];
    let result: Result<String, BitcoindRpcError> = client.request("test", params).await;
    assert!(result.is_err());
}

#[tokio::test]
#[ignore] // Ignore by default since we only use it to test the connection to a locally running bitcoind
async fn test_bitcoin_client_real_connection() {
    let client = BitcoindRpcClient::new("http://localhost:38332", "p2pool", "p2pool").unwrap();

    let params: Vec<serde_json::Value> = vec![];
    let result: serde_json::Value = client.request("getblockchaininfo", params).await.unwrap();

    assert!(result.is_object());
    assert!(result.get("chain").is_some());
}

#[tokio::test]
async fn test_get_difficulty() {
    let mock_server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/"))
        .and(header("Authorization", "Basic cDJwb29sOnAycG9vbA=="))
        .and(body_json(serde_json::json!({
            "method": "getdifficulty",
            "params": [],
            "id": 0
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "result": 1234.56,
            "error": null,
            "id": 0
        })))
        .mount(&mock_server)
        .await;

    let client = BitcoindRpcClient::new(&mock_server.uri(), "p2pool", "p2pool").unwrap();
    let difficulty = client.get_difficulty().await.unwrap();

    assert_eq!(difficulty, 1234.56);
}

#[tokio::test]
async fn test_get_difficulty_rejects_null_result() {
    let mock_server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/"))
        .and(header("Authorization", "Basic cDJwb29sOnAycG9vbA=="))
        .and(body_json(serde_json::json!({
            "method": "getdifficulty",
            "params": [],
            "id": 0
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "result": null,
            "error": null,
            "id": 0
        })))
        .mount(&mock_server)
        .await;

    let client = BitcoindRpcClient::new(&mock_server.uri(), "p2pool", "p2pool").unwrap();
    let result = client.get_difficulty().await;

    assert!(matches!(
        result,
        Err(BitcoindRpcError::ParseError { message })
            if message == "getdifficulty returned a non-numeric result: null"
    ));
}

#[tokio::test]
async fn test_getblockchaininfo() {
    let mock_server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/"))
        .and(header("Authorization", "Basic cDJwb29sOnAycG9vbA=="))
        .and(body_json(serde_json::json!({
            "method": "getblockchaininfo",
            "params": [],
            "id": 0
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "result": {
                "initialblockdownload": true,
            },
            "error": null,
            "id": 0
        })))
        .mount(&mock_server)
        .await;

    let client = BitcoindRpcClient::new(&mock_server.uri(), "p2pool", "p2pool").unwrap();
    let info = client.getblockchaininfo().await.unwrap();

    assert_eq!(
        info,
        GetBlockchainInfo {
            initial_block_download: Some(true),
            ..GetBlockchainInfo::default()
        }
    );
}

#[tokio::test]
async fn getblockchaininfo_reads_the_chain_name() {
    let mock_server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "result": {"chain": "chip", "initialblockdownload": false},
            "error": null,
            "id": 0
        })))
        .mount(&mock_server)
        .await;
    let client = BitcoindRpcClient::new(&mock_server.uri(), "p2pool", "p2pool").unwrap();

    let info = client.getblockchaininfo().await.unwrap();

    assert_eq!(info.chain.as_deref(), Some("chip"));
}

/// BCHN 29.2.1's answer on chipnet while it was synced, without the fields
/// that are not read.
#[tokio::test]
async fn getblockchaininfo_reads_how_far_bchn_has_synced() {
    let (mock_server, _) = test_utils::setup_mock_bitcoin_rpc().await;
    test_utils::mock_method(
        &mock_server,
        "getblockchaininfo",
        serde_json::json!([]),
        r#"{
            "chain": "chip",
            "blocks": 395782,
            "headers": 395782,
            "verificationprogress": 1,
            "initialblockdownload": false,
            "warnings": ""
        }"#
        .to_string(),
    )
    .await;
    let client = BitcoindRpcClient::new(&mock_server.uri(), "testuser", "testpass").unwrap();

    assert_eq!(
        client.getblockchaininfo().await.unwrap(),
        GetBlockchainInfo {
            initial_block_download: Some(false),
            chain: Some("chip".to_string()),
            blocks: Some(395_782),
            headers: Some(395_782),
            verification_progress: Some(1.0),
            warnings: Vec::new(),
        }
    );
}

#[test]
fn warnings_are_read_as_one_text_or_as_a_list() {
    let one: GetNetworkInfo =
        serde_json::from_str(r#"{"warnings": "Unknown new rules activated"}"#).unwrap();
    assert_eq!(one.warnings, ["Unknown new rules activated"]);
    let many: GetNetworkInfo =
        serde_json::from_str(r#"{"warnings": ["Low disk space", ""]}"#).unwrap();
    assert_eq!(many.warnings, ["Low disk space"]);
    let null: GetNetworkInfo = serde_json::from_str(r#"{"warnings": null}"#).unwrap();
    assert!(null.warnings.is_empty());
}

#[tokio::test]
async fn getnettotals_reads_the_clock_of_the_node() {
    let (mock_server, _) = test_utils::setup_mock_bitcoin_rpc().await;
    test_utils::mock_method(
        &mock_server,
        "getnettotals",
        serde_json::json!([]),
        r#"{"totalbytesrecv": 22065846, "totalbytessent": 9704858, "timemillis": 1798533664873}"#
            .to_string(),
    )
    .await;
    let client = BitcoindRpcClient::new(&mock_server.uri(), "testuser", "testpass").unwrap();

    let totals = client.getnettotals().await.unwrap();

    assert_eq!(totals.time_millis, Some(1_798_533_664_873));
}

#[tokio::test]
async fn getnetworkinfo_reads_the_subversion() {
    let mock_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_json(serde_json::json!({
            "method": "getnetworkinfo",
            "params": [],
            "id": 0
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "result": {"version": 29020100, "subversion": "/Bitcoin Cash Node:29.2.1(EB32.0)/"},
            "error": null,
            "id": 0
        })))
        .mount(&mock_server)
        .await;
    let client = BitcoindRpcClient::new(&mock_server.uri(), "p2pool", "p2pool").unwrap();

    let info = client.getnetworkinfo().await.unwrap();

    assert_eq!(
        info.subversion.as_deref(),
        Some("/Bitcoin Cash Node:29.2.1(EB32.0)/")
    );
}

#[tokio::test]
async fn getnetworkinfo_without_a_subversion_reads_none() {
    let mock_server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "result": {"version": 1},
            "error": null,
            "id": 0
        })))
        .mount(&mock_server)
        .await;
    let client = BitcoindRpcClient::new(&mock_server.uri(), "p2pool", "p2pool").unwrap();

    assert_eq!(
        client.getnetworkinfo().await.unwrap(),
        GetNetworkInfo::default()
    );
}

#[tokio::test]
async fn a_node_without_getnetworkinfo_answers_method_not_found() {
    let mock_server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "result": null,
            "error": {"code": -32601, "message": "Method not found"},
            "id": 0
        })))
        .mount(&mock_server)
        .await;
    let client = BitcoindRpcClient::new(&mock_server.uri(), "p2pool", "p2pool").unwrap();

    assert!(
        client
            .getnetworkinfo()
            .await
            .unwrap_err()
            .is_method_not_found()
    );
}

#[tokio::test]
async fn getblockhash_reads_the_block_at_a_height() {
    let mock_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_json(serde_json::json!({
            "method": "getblockhash",
            "params": [115252],
            "id": 0
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "result": "00000000040ba9641ba98a37b2e5ceead38e4e2930ac8f145c8094f94c708727",
            "error": null,
            "id": 0
        })))
        .mount(&mock_server)
        .await;
    let client = BitcoindRpcClient::new(&mock_server.uri(), "p2pool", "p2pool").unwrap();

    let hash = client.get_block_hash(115_252).await.unwrap();

    assert_eq!(
        hash,
        "00000000040ba9641ba98a37b2e5ceead38e4e2930ac8f145c8094f94c708727"
    );
}

/// BCHN's verbose header carries the ABLA state; the next block's size limit
/// is read from it, beyond 32 bits.
#[tokio::test]
async fn next_block_size_limit_comes_from_the_abla_state() {
    let mock_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_json(serde_json::json!({
            "method": "getblockheader",
            "params": ["00000000000000000000000000000000000000000000000000000000000000aa", true],
            "id": 0,
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "result": {
                "hash": "aa",
                "height": 900_000,
                "ablastate": {
                    "epsilon": 2_500_000_000_u64,
                    "beta": 2_500_000_000_u64,
                    "blocksize": 1_000,
                    "blocksizelimit": 5_000_000_000_u64,
                    "nextblocksizelimit": 5_000_000_123_u64,
                },
            },
            "error": null,
            "id": 0,
        })))
        .expect(1)
        .mount(&mock_server)
        .await;
    let client = BitcoindRpcClient::new(&mock_server.uri(), "p2pool", "p2pool").unwrap();
    let summary = client
        .get_block_header_summary(
            "00000000000000000000000000000000000000000000000000000000000000aa",
        )
        .await
        .unwrap();
    assert_eq!(
        summary,
        BlockHeaderSummary {
            height: 900_000,
            next_block_size_limit: Some(5_000_000_123),
            ticks: None,
            target_time: None,
            next_target_time: None,
        }
    );
}

/// A header without ABLA state still gives its height, and no limit.
#[tokio::test]
async fn block_height_comes_from_the_verbose_block_header() {
    let mock_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_json(serde_json::json!({
            "method": "getblockheader",
            "params": ["00000000000000000000000000000000000000000000000000000000000000aa", true],
            "id": 0,
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "result": {"hash": "aa", "height": 1234, "confirmations": 1},
            "error": null,
            "id": 0,
        })))
        .expect(1)
        .mount(&mock_server)
        .await;
    let client = BitcoindRpcClient::new(&mock_server.uri(), "p2pool", "p2pool").unwrap();
    let summary = client
        .get_block_header_summary(
            "00000000000000000000000000000000000000000000000000000000000000aa",
        )
        .await
        .unwrap();
    assert_eq!(
        summary,
        BlockHeaderSummary {
            height: 1234,
            next_block_size_limit: None,
            ticks: None,
            target_time: None,
            next_target_time: None,
        }
    );
}

/// Every block adds 1 to 600 ticks, and the chain's first block has none.
#[test]
fn block_ticks_are_taken_only_where_a_block_at_that_height_can_have_them() {
    assert_eq!(possible_block_ticks("aa", 332_451, 332_450), None);
    assert_eq!(possible_block_ticks("aa", 332_451, 332_451), Some(332_451));
    assert_eq!(
        possible_block_ticks("aa", 332_451, 199_470_600),
        Some(199_470_600)
    );
    assert_eq!(possible_block_ticks("aa", 332_451, 199_470_601), None);
    assert_eq!(possible_block_ticks("aa", 0, -1), None);
    assert_eq!(possible_block_ticks("aa", 0, 0), Some(0));
    assert_eq!(possible_block_ticks("aa", 0, 1), None);
    assert_eq!(
        possible_block_ticks("aa", u32::MAX, 2_576_980_377_000),
        Some(2_576_980_377_000)
    );
    assert_eq!(
        possible_block_ticks("aa", u32::MAX, 2_576_980_377_001),
        None
    );
}

#[tokio::test]
async fn a_block_header_at_the_largest_height_and_ticks_is_read() {
    let mock_server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "result": {
                "height": 4_294_967_295_u64,
                "ticks": 2_576_980_377_000_i64,
                "target_time": 600,
                "next_target_time": 60,
            },
            "error": null,
            "id": 0,
        })))
        .mount(&mock_server)
        .await;
    let client = BitcoindRpcClient::new(&mock_server.uri(), "p2pool", "p2pool").unwrap();
    let summary = client
        .get_block_header_summary(
            "00000000000000000000000000000000000000000000000000000000000000aa",
        )
        .await
        .unwrap();
    assert_eq!(
        summary,
        BlockHeaderSummary {
            height: u32::MAX,
            next_block_size_limit: None,
            ticks: Some(2_576_980_377_000),
            target_time: Some(600),
            next_target_time: Some(60),
        }
    );
}

#[tokio::test]
async fn a_block_header_above_the_largest_height_is_an_error() {
    let mock_server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "result": {"height": 4_294_967_296_u64},
            "error": null,
            "id": 0,
        })))
        .mount(&mock_server)
        .await;
    let client = BitcoindRpcClient::new(&mock_server.uri(), "p2pool", "p2pool").unwrap();
    let result = client
        .get_block_header_summary(
            "00000000000000000000000000000000000000000000000000000000000000aa",
        )
        .await;
    assert!(matches!(result, Err(BitcoindRpcError::ParseError { .. })));
}

/// Such ticks are the node's fault, but its height is still good to work
/// with: the header is read as from a node that reports no ticks.
#[tokio::test]
async fn a_block_header_with_impossible_ticks_is_read_without_them() {
    let mock_server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "result": {"height": 332_451, "ticks": 199_470_601, "next_target_time": 60},
            "error": null,
            "id": 0,
        })))
        .mount(&mock_server)
        .await;
    let client = BitcoindRpcClient::new(&mock_server.uri(), "p2pool", "p2pool").unwrap();
    let summary = client
        .get_block_header_summary(
            "00000000000000000000000000000000000000000000000000000000000000aa",
        )
        .await
        .unwrap();
    assert_eq!(
        summary,
        BlockHeaderSummary {
            height: 332_451,
            next_block_size_limit: None,
            ticks: None,
            target_time: None,
            next_target_time: Some(60),
        }
    );
}

#[tokio::test]
async fn an_unknown_block_header_is_an_error() {
    let mock_server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "result": null,
            "error": {"code": -5, "message": "Block not found"},
            "id": 0,
        })))
        .mount(&mock_server)
        .await;
    let client = BitcoindRpcClient::new(&mock_server.uri(), "p2pool", "p2pool").unwrap();
    let result = client
        .get_block_header_summary(
            "00000000000000000000000000000000000000000000000000000000000000aa",
        )
        .await;
    assert!(matches!(
        result,
        Err(BitcoindRpcError::RpcError { code: -5, .. })
    ));
}

#[tokio::test]
async fn bch_template_request_has_no_segwit_rule() {
    let mock_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_json(serde_json::json!({
            "method": "getblocktemplate",
            "params": [{"capabilities": ["coinbasevalue", "coinbase/append", "workid"]}],
            "id": 0,
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "result": {"height": 326900, "transactions": []},
            "error": null,
            "id": 0,
        })))
        .expect(1)
        .mount(&mock_server)
        .await;
    let client = BitcoindRpcClient::new(&mock_server.uri(), "p2pool", "p2pool").unwrap();
    let template: serde_json::Value =
        serde_json::from_str(&client.get_bch_block_template().await.unwrap()).unwrap();
    assert_eq!(template["height"], 326900);
}

#[tokio::test]
async fn rpc_error_is_preserved_when_result_is_null() {
    let mock_server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "result": null,
            "error": {"code": -28, "message": "Loading block index"},
            "id": 0,
        })))
        .expect(1)
        .mount(&mock_server)
        .await;
    let client = BitcoindRpcClient::new(&mock_server.uri(), "p2pool", "p2pool").unwrap();
    assert!(matches!(
        client.getblockchaininfo().await,
        Err(BitcoindRpcError::RpcError { code: -28, message })
            if message == "Loading block index"
    ));
}

#[tokio::test]
async fn test_getblocktemplate_mainnet() {
    let mock_server = MockServer::start().await;

    Mock::given(method("POST"))
            .and(path("/"))
            .and(header("Authorization", "Basic cDJwb29sOnAycG9vbA=="))
            .and(body_json(serde_json::json!({
                "method": "getblocktemplate",
                "params": [{
                    "capabilities": ["coinbasetxn", "coinbase/append", "workid"],
                    "rules": ["segwit", "consensuscleanup"],
                }],
                "id": 0
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": {
                    "version": 536870912,
                    "previousblockhash": "0000000000000000000b4d0b2e8e7e4e6b8e8e8e8e8e8e8e8e8e8e8e8e8e8e",
                    "transactions": [],
                    "coinbaseaux": {},
                    "coinbasevalue": 625000000,
                    "longpollid": "mockid",
                    "target": "0000000000000000000b4d0b2e8e7e4e6b8e8e8e8e8e8e8e8e8e8e8e8e8e8e",
                    "mintime": 1610000000,
                    "mutable": ["time", "transactions", "prevblock"],
                    "noncerange": "00000000ffffffff",
                    "sigoplimit": 80000,
                    "sizelimit": 4000000,
                    "curtime": 1610000000,
                    "bits": "170d6d54",
                    "height": 1000000,
                    "default_witness_commitment": "6a24aa21a9ed"
                },
                "error": null,
                "id": 0
            })))
            .mount(&mock_server)
            .await;

    let client = BitcoindRpcClient::new(&mock_server.uri(), "p2pool", "p2pool").unwrap();
    let result = client.getblocktemplate(bitcoin::Network::Bitcoin).await;
    let result = result.unwrap();

    let result = serde_json::from_str::<serde_json::Value>(&result).unwrap();

    assert!(result.get("version").is_some());
    assert_eq!(result.get("height").unwrap(), 1000000);
}

#[tokio::test]
async fn test_getblocktemplate_signet() {
    let mock_server = MockServer::start().await;

    Mock::given(method("POST"))
            .and(path("/"))
            .and(header("Authorization", "Basic cDJwb29sOnAycG9vbA=="))
            .and(body_json(serde_json::json!({
                "method": "getblocktemplate",
                "params": [{
                    "capabilities": ["coinbasetxn", "coinbase/append", "workid"],
                    "rules": ["segwit", "signet", "consensuscleanup"],
                }],
                "id": 0
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": {
                    "version": 536870912,
                    "previousblockhash": "0000000000000000000b4d0b2e8e7e4e6b8e8e8e8e8e8e8e8e8e8e8e8e8e8e",
                    "transactions": [],
                    "coinbaseaux": {},
                    "coinbasevalue": 625000000,
                    "longpollid": "mockid",
                    "target": "0000000000000000000b4d0b2e8e7e4e6b8e8e8e8e8e8e8e8e8e8e8e8e8e8e",
                    "mintime": 1610000000,
                    "mutable": ["time", "transactions", "prevblock"],
                    "noncerange": "00000000ffffffff",
                    "sigoplimit": 80000,
                    "sizelimit": 4000000,
                    "curtime": 1610000000,
                    "bits": "170d6d54",
                    "height": 2000000,
                    "default_witness_commitment": "6a24aa21a9ed"
                },
                "error": null,
                "id": 0
            })))
            .mount(&mock_server)
            .await;

    let client = BitcoindRpcClient::new(&mock_server.uri(), "p2pool", "p2pool").unwrap();
    let result = client
        .getblocktemplate(bitcoin::Network::Signet)
        .await
        .unwrap();

    let result = serde_json::from_str::<serde_json::Value>(&result).unwrap();

    assert!(result.get("version").is_some());
    assert_eq!(result.get("height").unwrap(), 2000000);
}

#[tokio::test]
async fn test_decoderawtransaction() {
    let mock_server = MockServer::start().await;
    let tx_hex = "0100000001000000000000000000000000000000000000000000000000000000\
                  0000000000ffffffff1c02fa01010004bdaf326804554ce1370c0101010101\
                  01010101010101ffffffff0300e1f50500000000160014fd8b1a0b2a4c387d\
                  0a418969c62f2812c76ee45d0011102401000000160014ca81d03f2707c355\
                  502622c7db77fdf79546926e0000000000000000266a24aa21a9eddd9e37e4\
                  20b1b58781dada016dfa5812f62133a381e1a58e83389735b2330ef700000000";
    let tx = bitcoin::consensus::encode::deserialize::<bitcoin::Transaction>(
        hex::decode(tx_hex).unwrap().as_slice(),
    )
    .unwrap();

    // Setup mock for decoderawtransaction (JSON-RPC 1.0)
    Mock::given(method("POST"))
        .and(path("/"))
        .and(header("Authorization", "Basic cDJwb29sOnAycG9vbA=="))
        .and(body_json(serde_json::json!({
            "method": "decoderawtransaction",
            "params": [tx_hex],
            "id": 0
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "result": serde_json::to_value(tx.clone()).unwrap(),
            "error": null,
            "id": 0
        })))
        .mount(&mock_server)
        .await;

    let client = BitcoindRpcClient::new(&mock_server.uri(), "p2pool", "p2pool").unwrap();

    let decoded_tx = client.decoderawtransaction(&tx).await.unwrap();

    assert_eq!(decoded_tx, tx);
}

#[tokio::test]
async fn test_submit_block() {
    let mock_server = MockServer::start().await;

    // Create a simple block
    let block = bitcoin::Block {
        header: bitcoin::blockdata::block::Header {
            version: bitcoin::blockdata::block::Version::from_consensus(1),
            prev_blockhash: "5e9a183768460fbf56eab199a66057375b424bdca195e7ecc808374365a7ea67"
                .parse()
                .unwrap(),
            merkle_root: "277c298e9f1254a59411cfc29f1a88ec6ee12cf4c955044d8bb8a7242cfed919"
                .parse()
                .unwrap(),
            time: 1610000000,
            bits: CompactTarget::from_consensus(503543726),
            nonce: 12345,
        },
        txdata: vec![],
    };

    let block_hex = serialize_hex(&block);

    // Setup mock for submitblock (JSON-RPC 1.0)
    Mock::given(method("POST"))
        .and(path("/"))
        .and(header("Authorization", "Basic cDJwb29sOnAycG9vbA=="))
        .and(body_json(serde_json::json!({
            "method": "submitblock",
            "params": [block_hex],
            "id": 0
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "result": null,  // null indicates success in Bitcoin Core
            "error": null,
            "id": 0
        })))
        .mount(&mock_server)
        .await;

    let client = BitcoindRpcClient::new(&mock_server.uri(), "p2pool", "p2pool").unwrap();

    let result = client.submit_block(&block).await.unwrap();
    assert_eq!(result, SubmitBlockOutcome::Accepted);
}

#[test]
fn submitblock_null_is_accepted() {
    assert_eq!(
        SubmitBlockOutcome::from_result(&serde_json::Value::Null),
        SubmitBlockOutcome::Accepted
    );
}

#[test]
fn submitblock_duplicate_means_the_node_has_the_valid_block() {
    let outcome = SubmitBlockOutcome::from_result(&serde_json::json!("duplicate"));
    assert_eq!(outcome, SubmitBlockOutcome::Duplicate);
    assert!(outcome.node_has_block());
}

#[test]
fn submitblock_inconclusive_means_the_node_stored_the_block() {
    let outcome = SubmitBlockOutcome::from_result(&serde_json::json!("inconclusive"));
    assert_eq!(outcome, SubmitBlockOutcome::Inconclusive);
    assert!(outcome.node_has_block());
}

#[test]
fn submitblock_duplicate_inconclusive_is_inconclusive() {
    assert_eq!(
        SubmitBlockOutcome::from_result(&serde_json::json!("duplicate-inconclusive")),
        SubmitBlockOutcome::Inconclusive
    );
}

#[test]
fn submitblock_duplicate_invalid_is_a_rejection() {
    let outcome = SubmitBlockOutcome::from_result(&serde_json::json!("duplicate-invalid"));
    assert_eq!(
        outcome,
        SubmitBlockOutcome::Rejected("duplicate-invalid".to_string())
    );
    assert!(!outcome.node_has_block());
}

#[test]
fn submitblock_reject_reason_is_kept() {
    assert_eq!(
        SubmitBlockOutcome::from_result(&serde_json::json!("high-hash")),
        SubmitBlockOutcome::Rejected("high-hash".to_string())
    );
}

/// JSON-RPC 1.0 sends RPC errors with HTTP 500. The error in the body is
/// the node's answer, not a failure to reach it.
#[tokio::test]
async fn an_rpc_error_sent_with_http_500_is_an_rpc_error() {
    let mock_server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500).set_body_json(serde_json::json!({
            "result": null,
            "error": {"code": -22, "message": "Block decode failed"},
            "id": 0,
        })))
        .mount(&mock_server)
        .await;
    let client = BitcoindRpcClient::new(&mock_server.uri(), "p2pool", "p2pool").unwrap();
    let block = bitcoin::blockdata::constants::genesis_block(bitcoin::Network::Regtest);

    let result = client.submit_block(&block).await;

    assert!(matches!(
        result,
        Err(BitcoindRpcError::RpcError { code: -22, ref message }) if message == "Block decode failed"
    ));
    assert!(!result.unwrap_err().is_transient());
}

#[tokio::test]
async fn an_unreachable_node_is_a_transient_transport_error() {
    let client = BitcoindRpcClient::new("http://127.0.0.1:1", "p2pool", "p2pool").unwrap();
    let block = bitcoin::blockdata::constants::genesis_block(bitcoin::Network::Regtest);

    let result = client.submit_block(&block).await;

    assert!(matches!(result, Err(BitcoindRpcError::Transport { .. })));
    assert!(result.unwrap_err().is_transient());
}

/// A `url` without its `http://` gives no request to send.
#[tokio::test]
async fn a_url_that_is_none_is_not_transient() {
    let client = BitcoindRpcClient::new("127.0.0.1:8332", "p2pool", "p2pool").unwrap();

    let error = client.getblockchaininfo().await.unwrap_err();

    assert!(!error.is_transient(), "{error}");
}

/// Read one HTTP request from `stream`, or `None` when the client closes the
/// connection first.
async fn read_http_request(stream: &mut tokio::net::TcpStream) -> Option<()> {
    use tokio::io::AsyncReadExt;
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buffer[..end]).to_lowercase();
            let length = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .map_or(0, |value| value.trim().parse::<usize>().unwrap());
            if buffer.len() >= end + 4 + length {
                return Some(());
            }
        }
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
}

/// Answer a JSON-RPC call on `stream` with `result`, keeping it alive.
async fn write_http_result(stream: &mut tokio::net::TcpStream, result: &str) {
    use tokio::io::AsyncWriteExt;
    let body = format!(r#"{{"result":"{result}","error":null,"id":0}}"#);
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await.unwrap();
}

#[tokio::test]
async fn a_call_on_a_connection_the_node_closes_is_sent_again() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let connections = Arc::new(AtomicU64::new(0));
    let accepted = connections.clone();
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let number = accepted.fetch_add(1, Ordering::SeqCst) + 1;
            tokio::spawn(async move {
                // Each connection answers one call. The first is then closed
                // as the next call arrives, unanswered: BCHN closing a
                // kept-alive connection at its idle timeout just as a call
                // goes out on it.
                read_http_request(&mut stream).await.unwrap();
                write_http_result(&mut stream, &format!("connection {number}")).await;
                read_http_request(&mut stream).await;
            });
        }
    });
    let client = BitcoindRpcClient::new(&url, "p2pool", "p2pool").unwrap();

    let first: String = client.request("getbestblockhash", vec![]).await.unwrap();
    let second: Result<String, BitcoindRpcError> = client.request("getbestblockhash", vec![]).await;

    assert_eq!(first, "connection 1");
    assert_eq!(second.unwrap(), "connection 2");
    assert_eq!(connections.load(Ordering::SeqCst), 2);
}

/// A node that closes the connection without answering, on the call and
/// on the call sent again, fails it with the cause the connection gave.
#[tokio::test]
async fn a_call_the_node_closes_unanswered_names_the_close() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                read_http_request(&mut stream).await;
                drop(stream);
            });
        }
    });
    let client = BitcoindRpcClient::new(&url, "p2pool", "p2pool").unwrap();

    let error = client
        .request::<String>("getbestblockhash", vec![])
        .await
        .unwrap_err();

    let BitcoindRpcError::Transport { message } = error else {
        panic!("expected a transport error, got {error}");
    };
    assert!(
        message.starts_with("error sending request for url") && message.contains("): "),
        "{message}"
    );
}

#[test]
fn a_busy_node_is_transient() {
    let error = BitcoindRpcError::HttpError {
        status_code: 503,
        message: "Work queue depth exceeded".to_string(),
    };
    assert!(error.is_transient());
}

#[test]
fn a_refused_login_is_not_transient() {
    let error = BitcoindRpcError::HttpError {
        status_code: 401,
        message: String::new(),
    };
    assert!(!error.is_transient());
}

#[test]
fn a_node_still_starting_is_transient() {
    let error = BitcoindRpcError::RpcError {
        code: -28,
        message: "Loading block index".to_string(),
    };
    assert!(error.is_transient());
    assert!(error.is_warming_up());
}

/// Only an update or a restart changes its answer.
#[test]
fn a_node_out_of_date_is_told_by_its_code() {
    let is_out_of_date = |code| {
        let error = BitcoindRpcError::RpcError {
            code,
            message: "RPC is disabled.".to_string(),
        };
        assert!(!error.is_transient());
        error.is_out_of_date()
    };
    assert!(!is_out_of_date(-99));
    assert!(is_out_of_date(-100));
    assert!(!is_out_of_date(-101));
}

#[test]
fn a_cut_off_answer_is_transient() {
    let error = BitcoindRpcError::ParseError {
        message: "EOF".to_string(),
    };
    assert!(error.is_transient());
}

#[tokio::test]
async fn block_proposal_accepts_only_null_and_sends_proposal_mode() {
    let server = MockServer::start().await;
    let block = bitcoin::blockdata::constants::genesis_block(bitcoin::Network::Regtest);
    Mock::given(method("POST"))
            .and(body_json(serde_json::json!({"method": "getblocktemplate", "params": [{"mode": "proposal", "data": serialize_hex(&block)}], "id": 0})))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"result": null, "error": null, "id": 0})))
            .expect(1)
            .mount(&server).await;
    let client = BitcoindRpcClient::new(&server.uri(), "user", "pass").unwrap();
    client.validate_block_proposal(&block).await.unwrap();
}

#[tokio::test]
async fn block_proposal_preserves_node_rejection_reason() {
    let server = MockServer::start().await;
    let block = bitcoin::blockdata::constants::genesis_block(bitcoin::Network::Regtest);
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"result": "bad-cb-amount", "error": null, "id": 0}),
            ),
        )
        .expect(1)
        .mount(&server)
        .await;
    let client = BitcoindRpcClient::new(&server.uri(), "user", "pass").unwrap();
    assert!(
        client
            .validate_block_proposal(&block)
            .await
            .unwrap_err()
            .to_string()
            .contains("bad-cb-amount")
    );
}

/// A proposal on a parent the node has left is told apart from the node's
/// verdict on a block: BCHN and BCHD both answer
/// `inconclusive-not-best-prevblk` for it.
#[tokio::test]
async fn block_proposal_off_the_best_block_is_told_apart_from_a_verdict() {
    let block = bitcoin::blockdata::constants::genesis_block(bitcoin::Network::Regtest);
    let mut answers = Vec::with_capacity(2);
    for reason in ["inconclusive-not-best-prevblk", "bad-cb-amount"] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"result": reason, "error": null, "id": 0})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = BitcoindRpcClient::new(&server.uri(), "user", "pass").unwrap();
        answers.push(client.validate_block_proposal(&block).await.unwrap_err());
    }
    assert!(matches!(
        &answers[0],
        BitcoindRpcError::ProposalRejected { reason } if reason == "inconclusive-not-best-prevblk"
    ));
    assert!(answers[0].is_proposal_off_best_block());
    assert!(matches!(
        &answers[1],
        BitcoindRpcError::ProposalRejected { reason } if reason == "bad-cb-amount"
    ));
    assert!(!answers[1].is_proposal_off_best_block());
    assert!(answers.iter().all(|answer| !answer.is_transient()));
}

/// A node that checks no proposals says so with an RPC error: Knuth answers
/// every proposal `-32602` "only template mode is supported", and BCHN
/// answers a mode it does not know `-8` "Invalid mode". Neither is a verdict
/// on the block. A block the node cannot read (`-22`) is one.
#[tokio::test]
async fn a_node_without_proposal_mode_is_told_apart_from_a_verdict() {
    let block = bitcoin::blockdata::constants::genesis_block(bitcoin::Network::Regtest);
    let mut answers = Vec::with_capacity(3);
    for (code, message) in [
        (-32602, "only template mode is supported"),
        (-8, "Invalid mode"),
        (-22, "Block decode failed"),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500).set_body_json(serde_json::json!({
                "result": null,
                "error": {"code": code, "message": message},
                "id": 0,
            })))
            .expect(1)
            .mount(&server)
            .await;
        let client = BitcoindRpcClient::new(&server.uri(), "user", "pass").unwrap();
        answers.push(client.validate_block_proposal(&block).await.unwrap_err());
    }
    assert!(answers[0].is_proposal_unsupported());
    assert!(answers[1].is_proposal_unsupported());
    assert!(!answers[2].is_proposal_unsupported());
    assert!(answers.iter().all(|answer| !answer.is_transient()));
}

#[tokio::test]
async fn block_proposal_does_not_accept_false_as_success() {
    let server = MockServer::start().await;
    let block = bitcoin::blockdata::constants::genesis_block(bitcoin::Network::Regtest);
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"result": false, "error": null, "id": 0})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let client = BitcoindRpcClient::new(&server.uri(), "user", "pass").unwrap();
    assert!(client.validate_block_proposal(&block).await.is_err());
}

#[tokio::test]
async fn test_getblocktemplate_retry_logic() {
    let mock_server = MockServer::start().await;
    let auth_header = "Basic cDJwb29sOnAycG9vbA==";

    // Mock 3 failed responses followed by a successful one (JSON-RPC 1.0)
    // First 3 calls fail
    for i in 0..3 {
        Mock::given(method("POST"))
            .and(path("/"))
            .and(header("Authorization", auth_header))
            .and(body_json(serde_json::json!({
                "method": "getblocktemplate",
                "params": [{
                    "capabilities": ["coinbasetxn", "coinbase/append", "workid"],
                    "rules": ["segwit", "consensuscleanup"],
                }],
                "id": i
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": null,
                "error": {
                    "code": -1,
                    "message": format!("Failed attempt {}", i)
                },
                "id": i
            })))
            .expect(1) // Each mock should be called exactly once
            .mount(&mock_server)
            .await;
    }

    // Fourth call succeeds
    Mock::given(method("POST"))
            .and(path("/"))
            .and(header("Authorization", auth_header))
            .and(body_json(serde_json::json!({
                "method": "getblocktemplate",
                "params": [{
                    "capabilities": ["coinbasetxn", "coinbase/append", "workid"],
                    "rules": ["segwit", "consensuscleanup"],
                }],
                "id": 3
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": {
                    "version": 536870912,
                    "height": 1000000,
                    "previousblockhash": "0000000000000000000b4d0b2e8e7e4e6b8e8e8e8e8e8e8e8e8e8e8e8e8e8e",
                    "bits": "1a01f56e"
                },
                "error": null,
                "id": 3
            })))
            .expect(1)
            .mount(&mock_server)
            .await;

    let client = BitcoindRpcClient::new(&mock_server.uri(), "p2pool", "p2pool").unwrap();
    let result = client.getblocktemplate(bitcoin::Network::Bitcoin).await;

    assert!(result.is_ok());
    let result_value = serde_json::from_str::<serde_json::Value>(&result.unwrap()).unwrap();
    assert_eq!(result_value.get("height").unwrap(), 1000000);
}

#[tokio::test]
async fn test_request_with_4xx_http_error() {
    let mock_server = MockServer::start().await;

    // Mock a 401 Unauthorized response
    Mock::given(method("POST"))
        .and(path("/"))
        .and(header("Authorization", "Basic cDJwb29sOnAycG9vbA=="))
        .and(body_json(serde_json::json!({
            "method": "getdifficulty",
            "params": [],
            "id": 0
        })))
        .respond_with(ResponseTemplate::new(401).set_body_string("Unauthorized"))
        .mount(&mock_server)
        .await;

    let client = BitcoindRpcClient::new(&mock_server.uri(), "p2pool", "p2pool").unwrap();
    let result: Result<f64, BitcoindRpcError> = client.get_difficulty().await;

    assert!(result.is_err());
    if let Err(BitcoindRpcError::HttpError {
        status_code,
        message,
    }) = result
    {
        assert_eq!(status_code, 401);
        assert_eq!(message, "Unauthorized");
    } else {
        panic!("Expected BitcoindRpcError::HttpError, got {result:?}");
    }
}

/// Knuth 1.9.0 answers a wrong password with HTTP 401 and a JSON-RPC error.
/// The status is what tells a refused login from a call that failed.
#[tokio::test]
async fn a_refused_login_is_an_http_error_also_with_a_json_rpc_body() {
    let mock_server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({
            "result": null,
            "error": {"code": -1, "message": "unauthorized"},
            "id": null
        })))
        .mount(&mock_server)
        .await;

    let client = BitcoindRpcClient::new(&mock_server.uri(), "p2pool", "mistyped").unwrap();
    let error = client.get_difficulty().await.unwrap_err();

    assert_eq!(error.to_string(), "HTTP error 401: unauthorized");
}

/// Bitcoin Core answers a failed JSON-RPC 1.0 request with HTTP 500 and
/// the error object in the body. The client reports the node's code and
/// message rather than the raw body, even when `result` and `id` are omitted.
#[tokio::test]
async fn test_request_with_http_500_json_rpc_error_returns_rpc_error() {
    let mock_server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/"))
        .and(header("Authorization", "Basic cDJwb29sOnAycG9vbA=="))
        .respond_with(ResponseTemplate::new(500).set_body_json(serde_json::json!({
            "result": null,
            "error": {"code": -32601, "message": "Method not found"},
            "id": 0
        })))
        .mount(&mock_server)
        .await;

    let client = BitcoindRpcClient::new(&mock_server.uri(), "p2pool", "p2pool").unwrap();
    let result: Result<f64, BitcoindRpcError> = client.get_difficulty().await;

    if let Err(BitcoindRpcError::RpcError { code, message }) = result {
        assert_eq!(code, -32601);
        assert_eq!(message, "Method not found");
    } else {
        panic!("Expected BitcoindRpcError::RpcError, got {result:?}");
    }
}

/// A node refuses getblocktemplate with RPC_INVALID_PARAMETER when an active
/// deployment requires a rule we did not declare. The refusal is reported as
/// an invalid parameter and is not retried.
#[tokio::test]
async fn test_getblocktemplate_invalid_parameter_is_not_retried() {
    let mock_server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/"))
        .and(header("Authorization", "Basic cDJwb29sOnAycG9vbA=="))
        .respond_with(ResponseTemplate::new(500).set_body_json(serde_json::json!({
            "result": null,
            "error": {
                "code": -8,
                "message": "Support for 'futurerule' rule requires explicit client support"
            },
            "id": 0
        })))
        .expect(1)
        .mount(&mock_server)
        .await;

    let client = BitcoindRpcClient::new(&mock_server.uri(), "p2pool", "p2pool").unwrap();
    let error = client
        .getblocktemplate(bitcoin::Network::Bitcoin)
        .await
        .unwrap_err();

    assert!(error.is_invalid_parameter());
    assert_eq!(
        error.to_string(),
        "RPC error -8: Support for 'futurerule' rule requires explicit client support"
    );
    //* Dropping the server checks the single expected request
    drop(mock_server);
}

/// A node in initial block download refuses getblocktemplate with
/// RPC_CLIENT_IN_INITIAL_DOWNLOAD. That passes on its own and is not an
/// invalid parameter.
#[test]
fn test_is_invalid_parameter_false_for_initial_download() {
    let error = BitcoindRpcError::RpcError {
        code: -10,
        message: "Bitcoin Core is in initial sync and waiting for blocks...".to_string(),
    };

    assert!(!error.is_invalid_parameter());
}

#[tokio::test]
async fn test_get_raw_block_hex_requests_verbosity_zero() {
    let mock_server = MockServer::start().await;
    let block_hash = "00000000000005ffb96d629320b16dda2493995a180bd1f73d44747a35afeedd";
    let expected_hex = "01000000deadbeef";

    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_json(serde_json::json!({
            "method": "getblock",
            "params": [block_hash, 0],
            "id": 0
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "result": expected_hex,
            "error": null,
            "id": 0
        })))
        .expect(1)
        .mount(&mock_server)
        .await;

    let client = BitcoindRpcClient::new(&mock_server.uri(), "p2pool", "p2pool").unwrap();
    let result = client.get_raw_block_hex(block_hash).await.unwrap();

    assert_eq!(result, expected_hex);
}
