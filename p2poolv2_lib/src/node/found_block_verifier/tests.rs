// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use crate::accounting::stats::metrics::spawn_test_metrics_handle;
use crate::shares::bch_headers::KnownBchHeader;
use crate::test_utils::TestShareBlockBuilder;
use bitcoin::hashes::Hash;
use mockall::Sequence;
use wiremock::matchers::{body_partial_json, method};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// A store mock without accepted or orphaned pool blocks: a round then
/// rechecks nothing and sends BCHN no `getbestblockhash`.
fn store_without_pool_blocks() -> ChainStoreHandle {
    let mut store = ChainStoreHandle::default();
    store
        .expect_get_latest_accepted_and_orphaned_found_blocks()
        .returning(|_| Ok(Vec::new()));
    store
}

/// A pool block at `height` whose hash is `byte` repeated.
fn pool_block(height: u64, byte: u8) -> FoundBlock {
    FoundBlock {
        bitcoin_height: height,
        bitcoin_blockhash: BlockHash::from_byte_array([byte; 32]),
        share_blockhash: BlockHash::from_byte_array([0x22; 32]),
        bitcoin_time: 1_700_000_000,
        miner_bitcoin_address: "miner".to_string(),
        effort: None,
    }
}

/// Answer requests matching `request` with `result`, `expected` times.
async fn answer(
    server: &MockServer,
    request: serde_json::Value,
    result: serde_json::Value,
    expected: u64,
) {
    Mock::given(method("POST"))
        .and(body_partial_json(request))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "result": result, "error": null, "id": 0
        })))
        .expect(expected)
        .mount(server)
        .await;
}

/// A store mock with no candidates, the given accepted and orphaned pool
/// blocks, and no known Bitcoin Cash headers, so depths count by the pins:
/// 600 ticks a block.
fn store_with_pool_blocks(blocks: Vec<(FoundBlock, FoundBlockStatus)>) -> ChainStoreHandle {
    let mut store = ChainStoreHandle::default();
    store
        .expect_get_candidate_found_blocks()
        .returning(|| Ok(Vec::new()));
    store
        .expect_get_latest_accepted_and_orphaned_found_blocks()
        .withf(|limit| *limit == RECHECK_SCAN_LIMIT)
        .returning(move |_| Ok(blocks.clone()));
    store.expect_is_current().return_const(true);
    store.expect_get_bch_best_hash().returning(|_| Ok(None));
    store.expect_get_bch_header().returning(|_| Ok(None));
    store.expect_record_accepted_found_block().never();
    store
}

/// An accepted pool block whose height BCHN's best chain now gives to
/// another block is recorded as orphaned, once, without touching the
/// effort counter; while BCHN's best block stays the same it is not asked
/// about again.
#[tokio::test]
async fn an_accepted_block_bchn_no_longer_holds_is_recorded_as_orphaned() {
    let server = MockServer::start().await;
    let best = BlockHash::from_byte_array([0x55; 32]);
    answer(
        &server,
        serde_json::json!({ "method": "getbestblockhash" }),
        serde_json::json!(best.to_string()),
        2,
    )
    .await;
    answer(
        &server,
        serde_json::json!({ "method": "getblockchaininfo" }),
        serde_json::json!({ "initialblockdownload": false, "chain": "main", "blocks": 900_002 }),
        1,
    )
    .await;
    answer(
        &server,
        serde_json::json!({ "method": "getblockhash", "params": [900_000] }),
        serde_json::json!(BlockHash::from_byte_array([0x33; 32]).to_string()),
        1,
    )
    .await;
    let block = pool_block(900_000, 0x11);
    let mut store = store_with_pool_blocks(vec![(block.clone(), FoundBlockStatus::Accepted)]);
    store
        .expect_record_orphaned_found_block()
        .withf(move |orphaned| *orphaned == block)
        .times(1)
        .returning(|_| Ok(true));
    store.expect_restore_orphaned_found_block().never();
    let metrics = spawn_test_metrics_handle();
    metrics.record_confirmed_share(77.0).await.unwrap();
    let client = BitcoindRpcClient::new(&server.uri(), "user", "pass").unwrap();
    let mut verifier = FoundBlockVerifier::new(client, store, metrics.clone());

    verifier.verify_round().await;
    verifier.verify_round().await;

    assert_eq!(metrics.get_metrics().await.work_since_last_block, 77.0);
}

/// An orphaned pool block BCHN reorganises back to is restored, and its
/// find is not counted again: the effort counter keeps its work.
#[tokio::test]
async fn an_orphaned_block_back_in_bchns_chain_is_restored_without_resetting_effort() {
    let server = MockServer::start().await;
    let block = pool_block(900_000, 0x11);
    answer(
        &server,
        serde_json::json!({ "method": "getbestblockhash" }),
        serde_json::json!(BlockHash::from_byte_array([0x55; 32]).to_string()),
        1,
    )
    .await;
    answer(
        &server,
        serde_json::json!({ "method": "getblockchaininfo" }),
        serde_json::json!({ "initialblockdownload": false, "chain": "main", "blocks": 900_001 }),
        1,
    )
    .await;
    answer(
        &server,
        serde_json::json!({ "method": "getblockhash", "params": [900_000] }),
        serde_json::json!(block.bitcoin_blockhash.to_string()),
        1,
    )
    .await;
    let mut store = store_with_pool_blocks(vec![(block.clone(), FoundBlockStatus::Orphaned)]);
    store
        .expect_restore_orphaned_found_block()
        .withf(move |restored| *restored == block)
        .times(1)
        .returning(|_| Ok(true));
    store.expect_record_orphaned_found_block().never();
    let metrics = spawn_test_metrics_handle();
    metrics.record_confirmed_share(77.0).await.unwrap();
    let client = BitcoindRpcClient::new(&server.uri(), "user", "pass").unwrap();
    let mut verifier = FoundBlockVerifier::new(client, store, metrics.clone());

    verifier.verify_round().await;

    assert_eq!(metrics.get_metrics().await.work_since_last_block, 77.0);
}

/// Blocks are checked highest first down to the first one BCHN has
/// finalized: a block ten ten-minute blocks below the tip, 6,000 ticks,
/// can no longer be reorganised, so BCHN is not asked about it or any
/// block below it. A block still in BCHN's chain is left as it is.
#[tokio::test]
async fn a_pool_block_bchn_has_finalized_is_not_rechecked() {
    let server = MockServer::start().await;
    let recent = pool_block(900_009, 0x12);
    let finalized = pool_block(900_000, 0x11);
    answer(
        &server,
        serde_json::json!({ "method": "getbestblockhash" }),
        serde_json::json!(BlockHash::from_byte_array([0x55; 32]).to_string()),
        1,
    )
    .await;
    answer(
        &server,
        serde_json::json!({ "method": "getblockchaininfo" }),
        serde_json::json!({ "initialblockdownload": false, "chain": "main", "blocks": 900_010 }),
        1,
    )
    .await;
    answer(
        &server,
        serde_json::json!({ "method": "getblockhash", "params": [900_009] }),
        serde_json::json!(recent.bitcoin_blockhash.to_string()),
        1,
    )
    .await;
    answer(
        &server,
        serde_json::json!({ "method": "getblockhash", "params": [900_000] }),
        serde_json::json!(BlockHash::from_byte_array([0x33; 32]).to_string()),
        0,
    )
    .await;
    let mut store = store_with_pool_blocks(vec![
        (recent, FoundBlockStatus::Accepted),
        (finalized, FoundBlockStatus::Orphaned),
    ]);
    store.expect_record_orphaned_found_block().never();
    store.expect_restore_orphaned_found_block().never();
    let client = BitcoindRpcClient::new(&server.uri(), "user", "pass").unwrap();
    let mut verifier = FoundBlockVerifier::new(client, store, spawn_test_metrics_handle());

    verifier.verify_round().await;
}

/// A recheck BCHN cannot answer never marks a block: it is asked again
/// the next round, though BCHN's best block has not changed.
#[tokio::test]
async fn a_failed_recheck_never_marks_a_block_and_is_retried() {
    let server = MockServer::start().await;
    answer(
        &server,
        serde_json::json!({ "method": "getbestblockhash" }),
        serde_json::json!(BlockHash::from_byte_array([0x55; 32]).to_string()),
        2,
    )
    .await;
    answer(
        &server,
        serde_json::json!({ "method": "getblockchaininfo" }),
        serde_json::json!({ "initialblockdownload": false, "chain": "main", "blocks": 900_001 }),
        2,
    )
    .await;
    Mock::given(method("POST"))
        .and(body_partial_json(
            serde_json::json!({ "method": "getblockhash" }),
        ))
        .respond_with(ResponseTemplate::new(503))
        .expect(2)
        .mount(&server)
        .await;
    let mut store = store_with_pool_blocks(vec![(
        pool_block(900_000, 0x11),
        FoundBlockStatus::Accepted,
    )]);
    store.expect_record_orphaned_found_block().never();
    store.expect_restore_orphaned_found_block().never();
    let client = BitcoindRpcClient::new(&server.uri(), "user", "pass").unwrap();
    let mut verifier = FoundBlockVerifier::new(client, store, spawn_test_metrics_handle());

    verifier.verify_round().await;
    verifier.verify_round().await;
}

#[tokio::test]
async fn a_claimed_target_candidate_absent_from_bchn_does_not_reset_effort() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_partial_json(serde_json::json!({
            "method": "getblockhash", "params": [900000]
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "result": BlockHash::from_byte_array([0x33; 32]).to_string(),
            "error": null, "id": 0
        })))
        .expect(1)
        .mount(&server)
        .await;
    let candidate = FoundBlock {
        bitcoin_height: 900_000,
        bitcoin_blockhash: BlockHash::from_byte_array([0x11; 32]),
        share_blockhash: BlockHash::from_byte_array([0x22; 32]),
        bitcoin_time: 1_700_000_000,
        miner_bitcoin_address: "miner".to_string(),
        effort: None,
    };
    let mut store = store_without_pool_blocks();
    store
        .expect_get_candidate_found_blocks()
        .times(1)
        .return_once(move || Ok(vec![candidate]));
    store.expect_is_current().return_const(true);
    store.expect_record_accepted_found_block().never();
    let metrics = spawn_test_metrics_handle();
    metrics.record_confirmed_share(77.0).await.unwrap();
    let client = BitcoindRpcClient::new(&server.uri(), "user", "pass").unwrap();
    let mut verifier = FoundBlockVerifier::new(client, store, metrics.clone());

    verifier.verify_round().await;

    assert_eq!(metrics.get_metrics().await.work_since_last_block, 77.0);
}

/// A candidate that lost its height to a block BCHN has finalized can never
/// be accepted, so the verifier stops asking BCHN about it.
#[tokio::test]
async fn a_candidate_below_bchn_finalization_is_no_longer_checked() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_partial_json(
            serde_json::json!({ "method": "getblockchaininfo" }),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "result": { "initialblockdownload": false, "chain": "main", "blocks": 900_010 },
            "error": null, "id": 0
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(body_partial_json(serde_json::json!({
            "method": "getblockhash", "params": [900000]
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "result": BlockHash::from_byte_array([0x33; 32]).to_string(),
            "error": null, "id": 0
        })))
        .expect(1)
        .mount(&server)
        .await;
    let candidate = FoundBlock {
        bitcoin_height: 900_000,
        bitcoin_blockhash: BlockHash::from_byte_array([0x11; 32]),
        share_blockhash: BlockHash::from_byte_array([0x22; 32]),
        bitcoin_time: 1_700_000_000,
        miner_bitcoin_address: "miner".to_string(),
        effort: None,
    };
    let mut store = store_without_pool_blocks();
    store
        .expect_get_candidate_found_blocks()
        .times(2)
        .returning(move || Ok(vec![candidate.clone()]));
    store.expect_is_current().return_const(true);
    store.expect_record_accepted_found_block().never();
    // No known headers: ten blocks by height are 6,000 ticks.
    store.expect_get_bch_best_hash().returning(|_| Ok(None));
    store.expect_get_bch_header().returning(|_| Ok(None));
    let metrics = spawn_test_metrics_handle();
    let client = BitcoindRpcClient::new(&server.uri(), "user", "pass").unwrap();
    let mut verifier = FoundBlockVerifier::new(client, store, metrics);

    verifier.verify_round().await;
    verifier.verify_round().await;
}

/// BCHN's finalization depth counts ticks (CHIP-2025-03): on one-minute
/// blocks, read from the known headers of BCHN's tip and of the block that
/// took the candidate's height, ten blocks are 600 ticks and not final, so
/// the candidate is asked about again; at a tip 6,000 ticks past that block
/// it is settled.
#[tokio::test]
async fn bchn_finalization_counts_ticks_on_one_minute_blocks() {
    for (tip_height, tip_ticks, asked) in [(332_010, 600, 2), (332_100, 6_000, 1)] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(body_partial_json(
                serde_json::json!({ "method": "getblockchaininfo" }),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": { "initialblockdownload": false, "chain": "chip", "blocks": tip_height },
                "error": null, "id": 0
            })))
            .mount(&server)
            .await;
        let at_height = BlockHash::from_byte_array([0x33; 32]);
        Mock::given(method("POST"))
            .and(body_partial_json(serde_json::json!({
                "method": "getblockhash", "params": [332_000]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": at_height.to_string(),
                "error": null, "id": 0
            })))
            .expect(asked)
            .mount(&server)
            .await;
        let candidate = FoundBlock {
            bitcoin_height: 332_000,
            bitcoin_blockhash: BlockHash::from_byte_array([0x11; 32]),
            share_blockhash: BlockHash::from_byte_array([0x22; 32]),
            bitcoin_time: 1_700_000_000,
            miner_bitcoin_address: "miner".to_string(),
            effort: None,
        };
        let tip_hash = BlockHash::from_byte_array([0x44; 32]);
        let block = |height: u32, ticks: i64| KnownBchHeader {
            height,
            header: TestShareBlockBuilder::new().build().header.bitcoin_header,
            ticks: 1_000_000 + ticks,
            next_interval: 60,
        };
        let mut store = store_without_pool_blocks();
        store
            .expect_get_candidate_found_blocks()
            .times(2)
            .returning(move || Ok(vec![candidate.clone()]));
        store.expect_is_current().return_const(true);
        store.expect_record_accepted_found_block().never();
        store
            .expect_get_bch_best_hash()
            .returning(move |height| Ok((height == tip_height).then_some(tip_hash)));
        store.expect_get_bch_header().returning(move |hash| {
            Ok(if *hash == tip_hash {
                Some(block(tip_height, tip_ticks))
            } else if *hash == at_height {
                Some(block(332_000, 0))
            } else {
                None
            })
        });
        let metrics = spawn_test_metrics_handle();
        let client = BitcoindRpcClient::new(&server.uri(), "user", "pass").unwrap();
        // The pins would count every one of these blocks as ten minutes.
        let mut verifier = FoundBlockVerifier::new(client, store, metrics)
            .with_tick_schedule(TickSchedule::TEN_MINUTES);

        verifier.verify_round().await;
        verifier.verify_round().await;
    }
}

#[tokio::test]
async fn bchn_acceptance_resets_effort_only_for_the_first_persisted_find() {
    let server = MockServer::start().await;
    let bitcoin_blockhash = BlockHash::from_byte_array([0x11; 32]);
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "result": bitcoin_blockhash.to_string(), "error": null, "id": 0
        })))
        .expect(2)
        .mount(&server)
        .await;
    let candidate = FoundBlock {
        bitcoin_height: 900_000,
        bitcoin_blockhash,
        share_blockhash: BlockHash::from_byte_array([0x22; 32]),
        bitcoin_time: 1_700_000_000,
        miner_bitcoin_address: "miner".to_string(),
        effort: None,
    };
    let mut store = store_without_pool_blocks();
    let mut reads = Sequence::new();
    store
        .expect_get_candidate_found_blocks()
        .times(1)
        .in_sequence(&mut reads)
        .return_once(|| Ok(Vec::new()));
    store
        .expect_get_candidate_found_blocks()
        .times(2)
        .in_sequence(&mut reads)
        .returning(move || Ok(vec![candidate.clone()]));
    store.expect_is_current().return_const(true);
    let mut writes = Sequence::new();
    store
        .expect_record_accepted_found_block()
        .withf(move |found| found.bitcoin_blockhash == bitcoin_blockhash)
        .times(1)
        .in_sequence(&mut writes)
        .returning(|_| Ok(true));
    store
        .expect_record_accepted_found_block()
        .withf(move |found| found.bitcoin_blockhash == bitcoin_blockhash)
        .times(1)
        .in_sequence(&mut writes)
        .returning(|_| Ok(false));
    let share_header = TestShareBlockBuilder::new()
        .nonce(0xe9695792)
        .build()
        .header;
    let expected_difficulty = share_header.bitcoin_network_difficulty();
    store
        .expect_get_share_header()
        .times(1)
        .return_once(move |_| Ok(share_header));
    store
        .expect_set_accepted_found_block_effort()
        .times(1)
        .withf(move |hash, snapshot| {
            *hash == bitcoin_blockhash
                && snapshot.work == 77.0
                && snapshot.network_difficulty == Some(expected_difficulty)
        })
        .returning(|_, _| Ok(()));
    let metrics = spawn_test_metrics_handle();
    let client = BitcoindRpcClient::new(&server.uri(), "user", "pass").unwrap();
    let mut verifier = FoundBlockVerifier::new(client, store, metrics.clone());
    verifier.verify_round().await;
    metrics.record_confirmed_share(77.0).await.unwrap();

    verifier.verify_round().await;
    assert_eq!(metrics.get_metrics().await.work_since_last_block, 0.0);
    metrics.record_confirmed_share(9.0).await.unwrap();
    verifier.verify_round().await;

    assert_eq!(metrics.get_metrics().await.work_since_last_block, 9.0);
}

#[tokio::test]
async fn a_candidate_is_retried_after_an_rpc_failure_and_counted_after_acceptance() {
    let server = MockServer::start().await;
    let bitcoin_blockhash = BlockHash::from_byte_array([0x11; 32]);
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(503))
        .expect(1)
        .mount(&server)
        .await;
    let candidate = FoundBlock {
        bitcoin_height: 900_000,
        bitcoin_blockhash,
        share_blockhash: BlockHash::from_byte_array([0x22; 32]),
        bitcoin_time: 1_700_000_000,
        miner_bitcoin_address: "miner".to_string(),
        effort: None,
    };
    let mut store = store_without_pool_blocks();
    let mut reads = Sequence::new();
    store
        .expect_get_candidate_found_blocks()
        .times(1)
        .in_sequence(&mut reads)
        .return_once(|| Ok(Vec::new()));
    store
        .expect_get_candidate_found_blocks()
        .times(2)
        .in_sequence(&mut reads)
        .returning(move || Ok(vec![candidate.clone()]));
    store.expect_is_current().return_const(true);
    store
        .expect_record_accepted_found_block()
        .times(1)
        .returning(|_| Ok(true));
    let share_header = TestShareBlockBuilder::new()
        .nonce(0xe9695792)
        .build()
        .header;
    let expected_difficulty = share_header.bitcoin_network_difficulty();
    store
        .expect_get_share_header()
        .times(1)
        .return_once(move |_| Ok(share_header));
    store
        .expect_set_accepted_found_block_effort()
        .times(1)
        .withf(move |hash, snapshot| {
            *hash == bitcoin_blockhash
                && snapshot.work == 77.0
                && snapshot.network_difficulty == Some(expected_difficulty)
        })
        .returning(|_, _| Ok(()));
    let metrics = spawn_test_metrics_handle();
    let client = BitcoindRpcClient::new(&server.uri(), "user", "pass").unwrap();
    let mut verifier = FoundBlockVerifier::new(client, store, metrics.clone());
    verifier.verify_round().await;
    metrics.record_confirmed_share(77.0).await.unwrap();

    verifier.verify_round().await;
    assert_eq!(metrics.get_metrics().await.work_since_last_block, 77.0);
    server.verify().await;
    server.reset().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "result": bitcoin_blockhash.to_string(), "error": null, "id": 0
        })))
        .expect(1)
        .mount(&server)
        .await;
    verifier.verify_round().await;

    assert_eq!(metrics.get_metrics().await.work_since_last_block, 0.0);
}

#[tokio::test]
async fn an_accepted_historical_candidate_is_recorded_without_resetting_runtime_effort() {
    let server = MockServer::start().await;
    let bitcoin_blockhash = BlockHash::from_byte_array([0x11; 32]);
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "result": bitcoin_blockhash.to_string(), "error": null, "id": 0
        })))
        .expect(1)
        .mount(&server)
        .await;
    let candidate = FoundBlock {
        bitcoin_height: 900_000,
        bitcoin_blockhash,
        share_blockhash: BlockHash::from_byte_array([0x22; 32]),
        bitcoin_time: 1_700_000_000,
        miner_bitcoin_address: "miner".to_string(),
        effort: None,
    };
    let mut store = store_without_pool_blocks();
    store
        .expect_get_candidate_found_blocks()
        .times(1)
        .return_once(move || Ok(vec![candidate]));
    store
        .expect_record_accepted_found_block()
        .times(1)
        .returning(|_| Ok(true));
    let metrics = spawn_test_metrics_handle();
    metrics.record_confirmed_share(77.0).await.unwrap();
    let client = BitcoindRpcClient::new(&server.uri(), "user", "pass").unwrap();
    let mut verifier = FoundBlockVerifier::new(client, store, metrics.clone());

    verifier.verify_round().await;

    assert_eq!(metrics.get_metrics().await.work_since_last_block, 77.0);
}
