use super::*;
use crate::stratum::work::prepared_notify::insert_miner_job;
#[cfg(not(feature = "sim"))]
use crate::test_utils::setup_test_chain_store_handle;
use crate::test_utils::{
    solve_job, test_bch_prepared_with_tree_payees, test_bch_stratum_context, test_weak_share_on,
};
use bitcoin::{Address, BlockHash, Network, PubkeyHash};
#[cfg(not(feature = "sim"))]
use bitcoindrpc::BitcoindRpcClient;
#[cfg(not(feature = "sim"))]
use bitcoindrpc::test_utils::{mock_submit_block_with_any_body, setup_mock_bitcoin_rpc};
use p2poolv2_wallet::payout_address::PayoutAddress;
use p2poolv2_wallet::share_owner::ShareOwner;
use std::sync::Arc;
#[tokio::test]
async fn a_found_tree_is_stored_with_the_submitted_coinbase_and_share() {
    let (ctx, _emissions, _directories) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let prepared = test_bch_prepared_with_tree_payees(100);
    let payout = PayoutAddress::from(Address::p2pkh(
        PubkeyHash::from_byte_array([0x22; 20]),
        Network::Regtest,
    ));
    let (job_id, _) = insert_miner_job(
        &prepared,
        Some(&payout),
        Some(ShareOwner::CashP2pkh([0x22; 20])),
        None,
        None,
        &ctx.tracker_handle,
    );
    let job = ctx.tracker_handle.get_job(job_id).unwrap();
    let found = solve_job(&job, "01010101", "0000000000000001");
    record_found_payout_tree(&ctx, found.header, &found.coinbase, &job).await;
    let stored = ctx.chain_store_handle.get_payout_trees().unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].coinbase_txid, found.coinbase.compute_txid());
    assert_eq!(stored[0].bitcoin_blockhash, found.header.block_hash());
    assert_eq!(
        stored[0].bitcoin_height,
        u64::from(job.blocktemplate.height)
    );
    assert_eq!(
        found.coinbase.output[stored[0].root_vout as usize],
        job.payout_tree.as_ref().unwrap().root_output()
    );
    let proof = CoinbaseProof::from_coinbase(
        &found.coinbase,
        job.share_commitment.as_ref().unwrap().share_witness_root,
    )
    .unwrap();
    let expected_share = ShareHeader::from_commitment_and_header(
        job.share_commitment.unwrap(),
        found.header,
        u64::from(job.blocktemplate.height),
        proof,
    );
    assert_eq!(stored[0].share_blockhash, expected_share.block_hash());
    assert_eq!(stored[0].payees, job.payout_tree.unwrap().payees());
}

/// A share this node's miner finds on a job carrying weak shares counts them
/// as carried by this node's shares, once the share goes to the share chain.
/// The job's share target is set to regtest's block target, so the share
/// the test solves meets it.
#[tokio::test]
async fn an_emitted_share_counts_its_jobs_weak_shares_as_carried_by_this_node() {
    let (ctx, _emissions, _directories) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let prepared = test_bch_prepared_with_tree_payees(100);
    let payout = PayoutAddress::from(Address::p2pkh(
        PubkeyHash::from_byte_array([0x22; 20]),
        Network::Regtest,
    ));
    let (job_id, _) = insert_miner_job(
        &prepared,
        Some(&payout),
        Some(ShareOwner::CashP2pkh([0x22; 20])),
        None,
        None,
        &ctx.tracker_handle,
    );
    let mut job = ctx.tracker_handle.get_job(job_id).unwrap();
    job.weak_shares = Arc::from(vec![
        test_weak_share_on(BlockHash::from_byte_array([1; 32]), 1),
        test_weak_share_on(BlockHash::from_byte_array([1; 32]), 2),
        test_weak_share_on(BlockHash::from_byte_array([1; 32]), 3),
    ]);
    job.share_commitment.as_mut().unwrap().bits =
        bitcoin::CompactTarget::from_consensus(0x207fffff);
    let found = solve_job(&job, "01010101", "0000000000000001");
    let pool_share = PoolShare {
        job_id,
        job: &job,
        header: found.header,
        block_hash: found.header.block_hash(),
        coinbase: Some(&found.coinbase),
        share: SimplePplnsShare::new(
            1,
            1,
            "payout".to_string(),
            "worker".to_string(),
            0,
            job_id.0.to_string(),
            "0000000000000001".to_string(),
            "00000000".to_string(),
        ),
        meets_credited_difficulty: true,
    };

    let emitted = emit_pool_share(&ctx, pool_share).await.unwrap();

    assert!(emitted);
    let metrics = ctx.metrics.get_metrics().await;
    assert_eq!(metrics.weak_shares_carried_by_node, 3);
    assert_eq!(metrics.weak_shares_carried_on_chain, 0);
}

/// A job without a share commitment (solo or Hydrapool mode) has no share to
/// name, and its tree is kept all the same.
#[tokio::test]
async fn a_tree_job_without_a_share_commitment_is_kept_without_a_share() {
    let (ctx, _emissions, _directories) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let prepared = test_bch_prepared_with_tree_payees(100);
    let payout = PayoutAddress::from(Address::p2pkh(
        PubkeyHash::from_byte_array([0x22; 20]),
        Network::Regtest,
    ));
    let (job_id, _) = insert_miner_job(
        &prepared,
        Some(&payout),
        Some(ShareOwner::CashP2pkh([0x22; 20])),
        None,
        None,
        &ctx.tracker_handle,
    );
    let mut job = ctx.tracker_handle.get_job(job_id).unwrap();
    let found = solve_job(&job, "01010101", "0000000000000001");
    job.share_commitment = None;
    record_found_payout_tree(&ctx, found.header, &found.coinbase, &job).await;
    let stored = ctx.chain_store_handle.get_payout_trees().unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].coinbase_txid, found.coinbase.compute_txid());
    assert_eq!(stored[0].share_blockhash, BlockHash::all_zeros());
}

#[cfg(not(feature = "sim"))]
#[tokio::test]
async fn a_bchn_accepted_submission_records_the_actual_share_and_resets_effort_once() {
    let (mock_server, _) = setup_mock_bitcoin_rpc().await;
    mock_submit_block_with_any_body(&mock_server).await;
    let (mut context, _emissions, _directories) =
        test_bch_stratum_context(&mock_server.uri()).await;
    // The mock answers only the credentials setup_mock_bitcoin_rpc configures.
    context.bitcoindrpc_client =
        BitcoindRpcClient::new(&mock_server.uri(), "testuser", "testpass").unwrap();
    let prepared = test_bch_prepared_with_tree_payees(100);
    let payout = PayoutAddress::from(Address::p2pkh(
        PubkeyHash::from_byte_array([0x22; 20]),
        Network::Regtest,
    ));
    let (job_id, _) = insert_miner_job(
        &prepared,
        Some(&payout),
        Some(ShareOwner::CashP2pkh([0x22; 20])),
        None,
        None,
        &context.tracker_handle,
    );
    let job = context.tracker_handle.get_job(job_id).unwrap();
    let found = solve_job(&job, "01010101", "0000000000000001");
    let commitment = job.share_commitment.clone().unwrap();
    let proof =
        CoinbaseProof::from_coinbase(&found.coinbase, commitment.share_witness_root).unwrap();
    let expected_share = ShareHeader::from_commitment_and_header(
        commitment,
        found.header,
        u64::from(job.blocktemplate.height),
        proof,
    );
    context.metrics.record_confirmed_share(17.0).await.unwrap();
    assert!(
        context
            .chain_store_handle
            .get_found_blocks()
            .unwrap()
            .is_empty()
    );

    submit_found_block(&context, found.header, found.coinbase.clone(), &job)
        .await
        .unwrap();

    let accepted = context.chain_store_handle.get_found_blocks().unwrap();
    assert_eq!(accepted.len(), 1);
    assert_eq!(accepted[0].bitcoin_blockhash, found.header.block_hash());
    assert_eq!(accepted[0].share_blockhash, expected_share.block_hash());
    assert_eq!(
        accepted[0].bitcoin_height,
        u64::from(job.blocktemplate.height)
    );
    assert_eq!(
        context.metrics.get_metrics().await.work_since_last_block,
        0.0
    );
    context.metrics.record_confirmed_share(3.0).await.unwrap();
    submit_found_block(&context, found.header, found.coinbase, &job)
        .await
        .unwrap();
    assert_eq!(
        context.chain_store_handle.get_found_blocks().unwrap(),
        accepted
    );
    assert_eq!(
        context.metrics.get_metrics().await.work_since_last_block,
        3.0
    );
}

/// A store that cannot keep the tree does not hold the block back: the
/// whole reward is at stake, and the tree is fixed in the block, where every
/// peer validating the share keeps its own copy.
#[cfg(not(feature = "sim"))]
#[tokio::test]
async fn a_failed_tree_write_still_hands_the_block_off() {
    let (mock_server, _) = setup_mock_bitcoin_rpc().await;
    mock_submit_block_with_any_body(&mock_server).await;
    let (mut ctx, _emissions, _directories) = test_bch_stratum_context(&mock_server.uri()).await;
    let (closed_store, _closed_directory) = setup_test_chain_store_handle(false).await;
    ctx.chain_store_handle = closed_store;
    let prepared = test_bch_prepared_with_tree_payees(100);
    let payout = PayoutAddress::from(Address::p2pkh(
        PubkeyHash::from_byte_array([0x22; 20]),
        Network::Regtest,
    ));
    let (job_id, _) = insert_miner_job(
        &prepared,
        Some(&payout),
        Some(ShareOwner::CashP2pkh([0x22; 20])),
        None,
        None,
        &ctx.tracker_handle,
    );
    let job = ctx.tracker_handle.get_job(job_id).unwrap();
    let found = solve_job(&job, "01010101", "0000000000000001");

    submit_found_block(&ctx, found.header, found.coinbase.clone(), &job)
        .await
        .unwrap();

    assert!(
        ctx.chain_store_handle
            .get_payout_trees()
            .unwrap()
            .is_empty()
    );
    assert_eq!(mock_server.received_requests().await.unwrap().len(), 1);
}

#[cfg(not(feature = "sim"))]
#[tokio::test]
async fn a_private_declarators_tree_is_kept_before_waiting_for_its_broadcast() {
    let (mock_server, _) = setup_mock_bitcoin_rpc().await;
    let (ctx, _emissions, _directories) = test_bch_stratum_context(&mock_server.uri()).await;
    let prepared = test_bch_prepared_with_tree_payees(100);
    let payout = PayoutAddress::from(Address::p2pkh(
        PubkeyHash::from_byte_array([0x22; 20]),
        Network::Regtest,
    ));
    let (job_id, _) = insert_miner_job(
        &prepared,
        Some(&payout),
        Some(ShareOwner::CashP2pkh([0x22; 20])),
        None,
        None,
        &ctx.tracker_handle,
    );
    let mut job = ctx.tracker_handle.get_job(job_id).unwrap();
    job.block_available = false;
    let found = solve_job(&job, "01010101", "0000000000000001");
    submit_found_block(&ctx, found.header, found.coinbase, &job)
        .await
        .unwrap();
    assert_eq!(ctx.chain_store_handle.get_payout_trees().unwrap().len(), 1);
    assert!(mock_server.received_requests().await.unwrap().is_empty());
}

#[test]
fn test_true_difficulty() {
    let hash = "000000000007f7453abd3f11338c165bf4876c086979630ed6f35ddbe59125a9"
        .parse::<BlockHash>()
        .unwrap();
    let difficulty = get_true_difficulty(&hash);
    assert_eq!(difficulty, 8226);
}
