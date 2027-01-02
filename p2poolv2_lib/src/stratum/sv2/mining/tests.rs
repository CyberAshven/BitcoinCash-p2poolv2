use super::*;
use crate::accounting::OutputPair;
use crate::accounting::payout::sharechain_pplns::pplns_window::MockPplnsWindow;
use crate::accounting::stats::metrics::{
    self, stopped_test_metrics_handle, test_metrics_handle_measuring,
};
use crate::accounting::stats::worker::{OnOldJobs, Worker};
use crate::node::weak_share_worker::WeakShareNetwork;
use crate::pool_difficulty::{AsertParent, MockPoolDifficulty};
use crate::shares::auxpow::{AuxProof, Disclosure};
use crate::shares::band::BAND_CAP_UNIT;
use crate::shares::bch_asert::{BCH_POW_LIMIT_BITS, BchAsert};
use crate::shares::bch_headers::MinDifficultyMark;
use crate::shares::chain::chain_store_handle::MockChainStoreHandle;
use crate::shares::coinbase_limit::CoinbaseLimit;
use crate::shares::coinbase_proof::CoinbaseProof;
use crate::shares::merge_mining::MergeMiningCommitment;
use crate::shares::validation::{DefaultShareValidator, WeakPayoutCache};
use crate::shares::weak_pool::WeakPool;
use crate::store::block_tx_metadata::{BlockMetadata, ChainMembership, Status};
use crate::stratum::block_submit::FoundBlockSubmitter;
use crate::stratum::difficulty_adjuster::share_difficulty_ceiling;
use crate::stratum::emission::EmissionReceiver;
use crate::stratum::merge_disclosure::{LineLog, MergeMiningLogs};
use crate::stratum::sv2::LongerJobsBudget;
use crate::stratum::sv2::session::encode_message;
use crate::stratum::work::block_template::BlockTemplate;
use crate::stratum::work::gbt::compute_merkle_root_from_branches;
use crate::stratum::work::prepared_notify::PreparedNotifyParamsBuilder;
#[cfg(feature = "stratum-v1")]
use crate::stratum::work::prepared_notify::build_notify_from_prepared;
use crate::stratum::work::tracker::start_tracker_actor;
#[cfg(not(feature = "sim"))]
use crate::test_utils::test_bch_prepared_with_tree_payees;
use crate::test_utils::{
    TestShareBlockBuilder, solve_job, test_bch_custom_job, test_bch_custom_job_with_prefix,
    test_bch_prepared, test_bch_prepared_builder, test_bch_prepared_for_template,
    test_bch_prepared_with_payee_count, test_bch_prepared_with_targets,
    test_bch_prepared_with_tokens, test_bch_solve_custom_job, test_bch_stratum_context,
    test_merge_token_set,
};
use crate::test_utils::{make_test_share_address, setup_test_chain_store_handle};
use bitcoin::blockdata::constants::genesis_block;
use bitcoin::consensus::{deserialize, serialize};
use bitcoin::hashes::sha256d;
use bitcoin::script::Builder;
use bitcoin::{Address, Amount, CompressedPublicKey, Network, Transaction};
use bitcoindrpc::BitcoindRpcClient;
use bitcoindrpc::test_utils::{mock_submit_block_with_any_body, setup_mock_bitcoin_rpc};
use p2poolv2_config::DEFAULT_VERSION_MASK;
use p2poolv2_wallet::bch_share::{
    BchShareAddress, BchShareNetwork, CashAddrType, encode_cashaddr, encode_payout_address,
};
use p2poolv2_wallet::payout_address::PayoutAddress;
use std::sync::{Mutex, RwLock};
use tempfile::TempDir;
use tokio::sync::mpsc;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

const USERNAME: &str = "tb1q3udk7r26qs32ltf9nmqrjaaa7tr55qmkk30q5d.rig1";
/// Easier than almost every hash, so the test share meets the pool target.
const EASY_POOL_BITS: u32 = 0x2100ffff;

#[cfg(not(feature = "sim"))]
#[tokio::test]
async fn sv2_standard_keeps_a_found_tree_before_share_pipeline_failure() {
    let (server, _) = setup_mock_bitcoin_rpc().await;
    mock_submit_block_with_any_body(&server).await;
    let (ctx, emissions, _directories) = test_bch_stratum_context(&server.uri()).await;
    drop(emissions);
    let store = ctx.chain_store_handle.clone();
    let tracker = Arc::clone(&ctx.tracker_handle);
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let identity = bch_identity();
    let mut open = binary_sv2::to_bytes(OpenStandardMiningChannel {
        request_id: 1,
        user_identity: identity.as_str().try_into().unwrap(),
        nominal_hash_rate: 1.0,
        max_target: U256::new(&[0xff; 32]).unwrap(),
    })
    .unwrap();
    let opened = channels
        .handle(
            MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL,
            &mut open,
            Some(test_bch_prepared_with_tree_payees(100)),
        )
        .await
        .unwrap();
    let mut success_payload = payload(&opened[0]);
    let success = OpenStandardMiningChannelSuccess::from_bytes(&mut success_payload).unwrap();
    let mut job_payload = payload(&opened[1]);
    let wire_job = NewMiningJob::from_bytes(&mut job_payload).unwrap();
    let channel = &channels.channels[&success.channel_id];
    let tracked_id = channel.jobs[&wire_job.job_id].held.id();
    let job = tracker.get_job(tracked_id).unwrap();
    let found = solve_job(
        &job,
        &channel.session.enonce1_hex,
        &hex::encode(channel.standard_enonce2),
    );
    let mut submit = binary_sv2::to_bytes(SubmitSharesStandard {
        channel_id: success.channel_id,
        sequence_number: 1,
        job_id: wire_job.job_id,
        nonce: found.header.nonce,
        ntime: found.header.time,
        version: wire_job.version,
    })
    .unwrap();
    let error = channels
        .handle(MESSAGE_TYPE_SUBMIT_SHARES_STANDARD, &mut submit, None)
        .await
        .unwrap_err();
    assert!(error.contains("Failed to send share to store"));
    let stored = store
        .get_payout_tree(&found.coinbase.compute_txid())
        .unwrap()
        .unwrap();
    assert_eq!(stored.payees, job.payout_tree.unwrap().payees());
    assert_eq!(stored.bitcoin_blockhash, found.header.block_hash());
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

/// A standard-channel share that meets the network target, dated at its
/// job's `curtime`, on a job whose template is bounded by `mark`. Returns
/// the reply's error code, `None` for a success, and how many requests the
/// node got: one `submitblock` for a block that went out, none otherwise.
#[cfg(not(feature = "sim"))]
async fn sv2_block_on_a_marked_job(
    mark: impl FnOnce(u32) -> MinDifficultyMark,
) -> (Option<String>, usize) {
    let (server, _) = setup_mock_bitcoin_rpc().await;
    mock_submit_block_with_any_body(&server).await;
    let (ctx, _emissions, _directories) = test_bch_stratum_context(&server.uri()).await;
    let tracker = Arc::clone(&ctx.tracker_handle);
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let mut template: BlockTemplate = serde_json::from_str(include_str!(
        "../../../../../bitcoindrpc/test_data/bchn-regtest-template.json"
    ))
    .unwrap();
    template.min_difficulty_mark = Some(mark(template.curtime));
    let identity = bch_identity();
    let mut open = binary_sv2::to_bytes(OpenStandardMiningChannel {
        request_id: 1,
        user_identity: identity.as_str().try_into().unwrap(),
        nominal_hash_rate: 1.0,
        max_target: U256::new(&[0xff; 32]).unwrap(),
    })
    .unwrap();
    let opened = channels
        .handle(
            MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL,
            &mut open,
            Some(test_bch_prepared_for_template(template)),
        )
        .await
        .unwrap();
    let mut success_payload = payload(&opened[0]);
    let success = OpenStandardMiningChannelSuccess::from_bytes(&mut success_payload).unwrap();
    let mut job_payload = payload(&opened[1]);
    let wire_job = NewMiningJob::from_bytes(&mut job_payload).unwrap();
    let channel = &channels.channels[&success.channel_id];
    let tracked_id = channel.jobs[&wire_job.job_id].held.id();
    let job = tracker.get_job(tracked_id).unwrap();
    let found = solve_job(
        &job,
        &channel.session.enonce1_hex,
        &hex::encode(channel.standard_enonce2),
    );
    let mut submit = binary_sv2::to_bytes(SubmitSharesStandard {
        channel_id: success.channel_id,
        sequence_number: 1,
        job_id: wire_job.job_id,
        nonce: found.header.nonce,
        ntime: found.header.time,
        version: wire_job.version,
    })
    .unwrap();
    let reply = channels
        .handle(MESSAGE_TYPE_SUBMIT_SHARES_STANDARD, &mut submit, None)
        .await
        .unwrap();
    let requests = server.received_requests().await.unwrap().len();
    let error_code = (frame_type(&reply[0]) == MESSAGE_TYPE_SUBMIT_SHARES_ERROR).then(|| {
        let mut error_payload = payload(&reply[0]);
        SubmitSharesError::from_bytes(&mut error_payload)
            .unwrap()
            .error_code
            .as_utf8_or_hex()
    });
    (error_code, requests)
}

/// At the minimum-difficulty mark ASERT's bits are valid: the SV2 share's
/// time is taken and the block submitted.
#[cfg(not(feature = "sim"))]
#[tokio::test]
async fn an_sv2_block_at_the_mark_with_asert_bits_is_submitted() {
    let (error_code, requests) = sv2_block_on_a_marked_job(MinDifficultyMark::Until).await;
    assert_ne!(error_code.as_deref(), Some("invalid-ntime"));
    assert_eq!(requests, 1);
}

/// A declared job dated a second past its template's minimum-difficulty
/// mark, with ASERT's bits, is refused; one dated at the mark is installed.
#[tokio::test]
async fn a_declared_job_past_the_minimum_difficulty_mark_is_refused() {
    let (ctx, _emissions, _directories) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let mut open = open_extended_request(&bch_identity());
    channels
        .handle(MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL, &mut open, None)
        .await
        .unwrap();
    let mut past_mark = test_bch_prepared().template().as_ref().clone();
    past_mark.min_difficulty_mark = Some(MinDifficultyMark::Until(past_mark.curtime - 1));
    let prepared = test_bch_prepared_for_template(past_mark);
    let token = prepared
        .mining_job_token([1; 32], prepared.template().curtime)
        .unwrap();
    let (mut request_bytes, declared) = test_bch_custom_job(
        Arc::clone(&prepared),
        token,
        vec![],
        false,
        prepared.template().coinbasevalue,
    );
    let request = SetCustomMiningJob::from_bytes(&mut request_bytes).unwrap();
    let frames = channels
        .install_custom_job(&request, Vec::new(), declared, Some(Arc::clone(&prepared)))
        .await
        .unwrap();
    let mut response_payload = payload(&frames[0]);
    let error = SetCustomMiningJobError::from_bytes(&mut response_payload).unwrap();
    assert_eq!(error.error_code.as_utf8_or_hex(), "invalid-custom-job");
    assert!(channels.channels[&1].jobs.is_empty());

    let mut at_mark = test_bch_prepared().template().as_ref().clone();
    at_mark.min_difficulty_mark = Some(MinDifficultyMark::Until(at_mark.curtime));
    let prepared = test_bch_prepared_for_template(at_mark);
    let token = prepared
        .mining_job_token([2; 32], prepared.template().curtime)
        .unwrap();
    let (mut request_bytes, declared) = test_bch_custom_job(
        Arc::clone(&prepared),
        token,
        vec![],
        false,
        prepared.template().coinbasevalue,
    );
    let request = SetCustomMiningJob::from_bytes(&mut request_bytes).unwrap();
    let frames = channels
        .install_custom_job(&request, Vec::new(), declared, Some(prepared))
        .await
        .unwrap();
    // The channel comes down to the difficulty of the job first.
    assert_eq!(frame_type(&frames[0]), MESSAGE_TYPE_SET_TARGET);
    assert_eq!(
        frame_type(&frames[1]),
        MESSAGE_TYPE_SET_CUSTOM_MINING_JOB_SUCCESS
    );
    assert_eq!(channels.channels[&1].jobs.len(), 1);
}

/// On chipnet the template can switch to minimum-difficulty bits (`1d00ffff`)
/// while the parent hash stays the same. Declares a job prepared before that
/// switch, asks for it with `nbits` (its own when `None`) after the switch,
/// checks that no job is installed and returns the error code.
async fn error_for_a_declared_job_after_the_bits_switch(nbits: Option<u32>) -> String {
    let (ctx, _emissions, _directories) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let mut open = open_extended_request(&bch_identity());
    channels
        .handle(MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL, &mut open, None)
        .await
        .unwrap();
    let prepared = test_bch_prepared();
    let mut switched_template = prepared.template().as_ref().clone();
    switched_template.bits = "1d00ffff".into();
    assert_ne!(switched_template.bits, prepared.template().bits);
    let current = test_bch_prepared_for_template(switched_template);
    let token = prepared
        .mining_job_token([1; 32], prepared.template().curtime)
        .unwrap();
    let (mut request_bytes, declared) = test_bch_custom_job(
        Arc::clone(&prepared),
        token,
        vec![],
        false,
        prepared.template().coinbasevalue,
    );
    let mut request = SetCustomMiningJob::from_bytes(&mut request_bytes).unwrap();
    request.nbits = nbits.unwrap_or(request.nbits);
    let frames = channels
        .install_custom_job(&request, Vec::new(), declared, Some(current))
        .await
        .unwrap();
    assert!(channels.channels[&1].jobs.is_empty());
    let mut response_payload = payload(&frames[0]);
    let error = SetCustomMiningJobError::from_bytes(&mut response_payload).unwrap();
    error.error_code.as_utf8_or_hex()
}

/// A job that keeps the bits from before the switch was installed before this
/// check and took the channel back to the old bits.
#[tokio::test]
async fn a_declared_job_with_its_own_old_bits_after_the_bits_switch_is_a_stale_chain_tip() {
    assert_eq!(
        error_for_a_declared_job_after_the_bits_switch(None).await,
        ERROR_CODE_SET_CUSTOM_MINING_JOB_STALE_CHAIN_TIP
    );
}

/// A job that carries the new bits on a token from before the switch got
/// `invalid-custom-job` before this check.
#[tokio::test]
async fn a_declared_job_with_the_new_bits_on_an_old_token_is_a_stale_chain_tip() {
    assert_eq!(
        error_for_a_declared_job_after_the_bits_switch(Some(0x1d00_ffff)).await,
        ERROR_CODE_SET_CUSTOM_MINING_JOB_STALE_CHAIN_TIP
    );
}

/// On an unchanged template (same parent hash and same bits), a declared job
/// whose `nbits` disagrees with the template is still `invalid-custom-job`.
#[tokio::test]
async fn a_declared_job_with_wrong_nbits_on_unchanged_template_is_still_invalid_custom_job() {
    let (ctx, _emissions, _directories) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let mut open = open_extended_request(&bch_identity());
    channels
        .handle(MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL, &mut open, None)
        .await
        .unwrap();
    let prepared = test_bch_prepared();
    let token = prepared
        .mining_job_token([3; 32], prepared.template().curtime)
        .unwrap();
    let (mut request_bytes, declared) = test_bch_custom_job(
        Arc::clone(&prepared),
        token,
        vec![],
        false,
        prepared.template().coinbasevalue,
    );
    let mut request = SetCustomMiningJob::from_bytes(&mut request_bytes).unwrap();
    request.nbits ^= 1;
    let frames = channels
        .install_custom_job(&request, Vec::new(), declared, Some(prepared))
        .await
        .unwrap();
    let mut response_payload = payload(&frames[0]);
    let error = SetCustomMiningJobError::from_bytes(&mut response_payload).unwrap();
    assert_eq!(error.error_code.as_utf8_or_hex(), "invalid-custom-job");
    assert!(channels.channels[&1].jobs.is_empty());
}

/// A declared job is installed whatever its coinbase tag: none, the tag of
/// another share chain, or the tag of this one. The tag is not a share
/// chain rule; the channel notes that it warned once.
#[tokio::test]
async fn a_declared_job_is_installed_whatever_its_coinbase_tag() {
    let (ctx, _emissions, _directories) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let mut open = open_extended_request(&bch_identity());
    channels
        .handle(MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL, &mut open, None)
        .await
        .unwrap();
    let prepared = test_bch_prepared();
    let height = i64::from(prepared.template().height);
    let untagged = Builder::new()
        .push_int(height)
        .push_slice(b"miner")
        .into_bytes();
    let other_chain = Builder::new()
        .push_int(height)
        .push_slice(b"P2Poolv2\x0fminer\x0f\x0fqqqqqq")
        .into_bytes();

    let token = prepared
        .mining_job_token([1; 32], prepared.template().curtime)
        .unwrap();
    let (mut request_bytes, declared) =
        test_bch_custom_job_with_prefix(Arc::clone(&prepared), token, untagged);
    let request = SetCustomMiningJob::from_bytes(&mut request_bytes).unwrap();
    let frames = channels
        .install_custom_job(&request, Vec::new(), declared, Some(Arc::clone(&prepared)))
        .await
        .unwrap();
    // The channel comes down to the difficulty of the job first.
    assert_eq!(frame_type(&frames[0]), MESSAGE_TYPE_SET_TARGET);
    assert_eq!(
        frame_type(&frames[1]),
        MESSAGE_TYPE_SET_CUSTOM_MINING_JOB_SUCCESS
    );
    assert_eq!(channels.channels[&1].jobs.len(), 1);
    assert!(channels.channels[&1].tag_warned);

    let token = prepared
        .mining_job_token([2; 32], prepared.template().curtime)
        .unwrap();
    let (mut request_bytes, declared) =
        test_bch_custom_job_with_prefix(Arc::clone(&prepared), token, other_chain);
    let request = SetCustomMiningJob::from_bytes(&mut request_bytes).unwrap();
    let frames = channels
        .install_custom_job(&request, Vec::new(), declared, Some(Arc::clone(&prepared)))
        .await
        .unwrap();
    assert_eq!(
        frame_type(&frames[0]),
        MESSAGE_TYPE_SET_CUSTOM_MINING_JOB_SUCCESS
    );
    assert_eq!(channels.channels[&1].jobs.len(), 2);

    let token = prepared
        .mining_job_token([3; 32], prepared.template().curtime)
        .unwrap();
    let (mut request_bytes, declared) = test_bch_custom_job(
        Arc::clone(&prepared),
        token,
        vec![],
        false,
        prepared.template().coinbasevalue,
    );
    let request = SetCustomMiningJob::from_bytes(&mut request_bytes).unwrap();
    let frames = channels
        .install_custom_job(&request, Vec::new(), declared, Some(prepared))
        .await
        .unwrap();
    assert_eq!(
        frame_type(&frames[0]),
        MESSAGE_TYPE_SET_CUSTOM_MINING_JOB_SUCCESS
    );
    assert_eq!(channels.channels[&1].jobs.len(), 3);
}

/// A second past the mark ASERT's bits are `bad-diffbits`: the SV2 share is
/// refused as `invalid-ntime` and no block goes to the node.
#[cfg(not(feature = "sim"))]
#[tokio::test]
async fn an_sv2_block_a_second_past_the_mark_with_asert_bits_is_refused_and_not_submitted() {
    let (error_code, requests) =
        sv2_block_on_a_marked_job(|curtime| MinDifficultyMark::Until(curtime - 1)).await;
    assert_eq!(error_code.as_deref(), Some("invalid-ntime"));
    assert_eq!(requests, 0);
}

#[cfg(not(feature = "sim"))]
#[tokio::test]
async fn sv2_extended_keeps_a_found_tree_before_share_pipeline_failure() {
    let (log, _guard) = crate::test_utils::TestLog::capture();
    let (server, _) = setup_mock_bitcoin_rpc().await;
    mock_submit_block_with_any_body(&server).await;
    let (ctx, emissions, _directories) = test_bch_stratum_context(&server.uri()).await;
    drop(emissions);
    let store = ctx.chain_store_handle.clone();
    let tracker = Arc::clone(&ctx.tracker_handle);
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let mut open = open_extended_request(&bch_identity());
    let opened = channels
        .handle(
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
            &mut open,
            Some(test_bch_prepared_with_tree_payees(100)),
        )
        .await
        .unwrap();
    let mut success_payload = payload(&opened[0]);
    let success = OpenExtendedMiningChannelSuccess::from_bytes(&mut success_payload).unwrap();
    let mut job_payload = payload(&opened[1]);
    let wire_job = NewExtendedMiningJob::from_bytes(&mut job_payload).unwrap();
    let channel = &channels.channels[&success.channel_id];
    let tracked_id = channel.jobs[&wire_job.job_id].held.id();
    let job = tracker.get_job(tracked_id).unwrap();
    let found = solve_job(&job, &channel.session.enonce1_hex, "0000000000000001");
    let mut submit = binary_sv2::to_bytes(SubmitSharesExtended {
        channel_id: success.channel_id,
        sequence_number: 1,
        job_id: wire_job.job_id,
        nonce: found.header.nonce,
        ntime: found.header.time,
        version: wire_job.version,
        extranonce: B032::new(&[0, 0, 0, 0, 0, 0, 0, 1]).unwrap(),
    })
    .unwrap();
    let error = channels
        .handle(MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED, &mut submit, None)
        .await
        .unwrap_err();
    assert!(error.contains("Failed to send share to store"));
    let lost = format!(
        "is lost, this node stores no more: {}",
        found.header.block_hash()
    );
    assert!(log.text().contains(&lost), "{}", log.text());
    let stored = store
        .get_payout_tree(&found.coinbase.compute_txid())
        .unwrap()
        .unwrap();
    assert_eq!(stored.payees, job.payout_tree.unwrap().payees());
    assert_eq!(stored.bitcoin_blockhash, found.header.block_hash());
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn zero_maximum_target_is_refused_at_channel_opening() {
    let (ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let mut request = binary_sv2::to_bytes(OpenExtendedMiningChannel {
        request_id: 1,
        user_identity: "unused".try_into().unwrap(),
        nominal_hash_rate: 1.0,
        max_target: U256::new(&[0; 32]).unwrap(),
        min_extranonce_size: 8,
    })
    .unwrap();
    let rejected = channels
        .handle(
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
            &mut request,
            None,
        )
        .await
        .unwrap();
    let mut rejected_payload = payload(&rejected[0]);
    let error = OpenMiningChannelError::from_bytes(&mut rejected_payload).unwrap();
    assert_eq!(
        error.error_code.as_utf8_or_hex(),
        ERROR_CODE_OPEN_MINING_CHANNEL_MAX_TARGET_OUT_OF_RANGE
    );
    assert!(channels.channels.is_empty());
}

#[tokio::test]
async fn declared_token_jobs_refuse_template_bits_outside_the_asert_band() {
    let (ctx, _emissions, _directories) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let mut open = open_extended_request(&bch_identity());
    channels
        .handle(MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL, &mut open, None)
        .await
        .unwrap();
    // Keep the regtest payout fixture, but apply chipnet's token header band.
    // At this height and time ASERT clamps to 1; target 9 is just beyond
    // the easy edge of 8, while still being a valid BCH compact target.
    channels.ctx.bch_share_network = Some(BchShareNetwork::Chipnet);
    let mut template = test_bch_prepared().template().as_ref().clone();
    template.height = BchAsert::CHIPNET.anchor_height + 10_001;
    template.curtime = (BchAsert::CHIPNET.anchor_parent_time + 600) as u32;
    template.mintime = template.curtime;
    template.bits = "01090000".into();
    template.target =
        hex::encode(Target::from_compact(CompactTarget::from_consensus(0x0109_0000)).to_be_bytes());
    let prepared = test_bch_prepared_for_template(template);
    let token = prepared
        .mining_job_token([1; 32], prepared.template().curtime)
        .unwrap();
    let (mut request_bytes, declared) = test_bch_custom_job(
        Arc::clone(&prepared),
        token,
        vec![],
        true,
        prepared.template().coinbasevalue,
    );
    let request = SetCustomMiningJob::from_bytes(&mut request_bytes).unwrap();
    let frames = channels
        .install_custom_job(&request, Vec::new(), declared, Some(Arc::clone(&prepared)))
        .await
        .unwrap();
    let mut response_payload = payload(&frames[0]);
    let error = SetCustomMiningJobError::from_bytes(&mut response_payload).unwrap();
    assert_eq!(error.error_code.as_utf8_or_hex(), "invalid-token-asert");
    assert!(channels.channels[&1].jobs.is_empty());

    // The exact empty commitment remains BCHN's decision and gets a job.
    let token = prepared
        .mining_job_token([2; 32], prepared.template().curtime)
        .unwrap();
    let (mut request_bytes, declared) = test_bch_custom_job(
        Arc::clone(&prepared),
        token,
        vec![],
        false,
        prepared.template().coinbasevalue,
    );
    let request = SetCustomMiningJob::from_bytes(&mut request_bytes).unwrap();
    let frames = channels
        .install_custom_job(&request, Vec::new(), declared, Some(prepared))
        .await
        .unwrap();
    // The channel comes down to the difficulty of the job first.
    assert_eq!(frame_type(&frames[0]), MESSAGE_TYPE_SET_TARGET);
    assert_eq!(
        frame_type(&frames[1]),
        MESSAGE_TYPE_SET_CUSTOM_MINING_JOB_SUCCESS
    );
    assert_eq!(channels.channels[&1].jobs.len(), 1);
}

#[tokio::test]
async fn active_custom_job_keeps_its_share_credit_after_difficulty_changes() {
    let (mut ctx, mut emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    ctx.start_difficulty = 5;
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let payout = PayoutAddress::from(Address::p2pkh(
        bitcoin::PubkeyHash::from_byte_array([0x22; 20]),
        Network::Regtest,
    ));
    let identity = encode_payout_address(&payout, BchShareNetwork::Regtest).unwrap();
    let mut open = binary_sv2::to_bytes(OpenExtendedMiningChannel {
        request_id: 1,
        user_identity: identity.as_str().try_into().unwrap(),
        // No declared rate, so the channel starts at the node's
        // start difficulty.
        nominal_hash_rate: 0.0,
        max_target: U256::new(&[0xff; 32]).unwrap(),
        min_extranonce_size: 8,
    })
    .unwrap();
    let opened = channels
        .handle(MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL, &mut open, None)
        .await
        .unwrap();
    let mut open_payload = payload(&opened[0]);
    let opened = OpenExtendedMiningChannelSuccess::from_bytes(&mut open_payload).unwrap();
    let prepared = test_bch_prepared();
    let token = prepared
        .mining_job_token([1; 32], prepared.template().curtime)
        .unwrap();
    let (mut bytes, declared) = test_bch_custom_job(
        Arc::clone(&prepared),
        token,
        vec![],
        false,
        prepared.template().coinbasevalue,
    );
    let request = SetCustomMiningJob::from_bytes(&mut bytes).unwrap();
    let installed = channels
        .install_custom_job(&request, Vec::new(), declared, Some(prepared))
        .await
        .unwrap();
    // The channel came down from 5 to the share difficulty of the job, 1,
    // before the job was confirmed.
    assert_eq!(frame_type(&installed[0]), MESSAGE_TYPE_SET_TARGET);
    let mut install_payload = payload(&installed[1]);
    let installed = SetCustomMiningJobSuccess::from_bytes(&mut install_payload).unwrap();
    channels
        .channels
        .get_mut(&1)
        .unwrap()
        .session
        .difficulty_adjuster
        .current_difficulty = 99;
    let next_target = target_for_difficulty(1000);
    channels.update(1, &next_target.to_le_bytes()).unwrap();
    assert_eq!(
        channels.channels[&1].jobs[&installed.job_id].target,
        target_for_difficulty(1)
    );
    let header = test_bch_solve_custom_job(&request, opened.extranonce_prefix.as_bytes());
    let mut submit = binary_sv2::to_bytes(SubmitSharesExtended {
        channel_id: 1,
        sequence_number: 1,
        job_id: installed.job_id,
        nonce: header.nonce,
        ntime: header.time,
        version: request.version,
        extranonce: B032::new(&[0; 8]).unwrap(),
    })
    .unwrap();
    let accepted = channels
        .handle(MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED, &mut submit, None)
        .await
        .unwrap();
    let mut accepted_payload = payload(&accepted[0]);
    let accepted = SubmitSharesSuccess::from_bytes(&mut accepted_payload).unwrap();
    assert_eq!(accepted.new_shares_sum, 1);
    // The share chain share carries no PPLNS credit; the reply above is
    // where the job's difficulty shows.
    assert_eq!(emissions.try_recv().unwrap().header, header);
    channels.on_template(&test_bch_prepared()).await;
    let next_job = channels.channels[&1].jobs.values().next_back().unwrap();
    assert_eq!(next_job.target, next_target);
    assert_eq!(next_job.difficulty, 1000);
}

/// A hash on a declared job that misses the share target and meets its
/// parent's weak target is a weak share, as on the pool's own jobs at the
/// minimum: a declared share is at the minimum too and credited at the weak
/// work alone, so without its weak shares its miner is paid for a fraction
/// of its work. A peer that knows only the parent rebuilds the declared
/// coinbase from it and takes it.
#[tokio::test]
async fn a_near_miss_on_a_declared_job_is_a_weak_share_a_peer_takes() {
    let (mut ctx, mut emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let (pool_store, _pool_dir) = setup_test_chain_store_handle(false).await;
    let (weak_pool, relay_rx) = WeakPool::new(pool_store);
    let mut weak_shares = WeakShareNetwork::new(weak_pool, relay_rx);
    ctx.weak_share_tx = Some(weak_shares.events_tx.clone());
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let mut open = open_extended_request(&bch_identity());
    let opened = channels
        .handle(MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL, &mut open, None)
        .await
        .unwrap();
    let mut open_payload = payload(&opened[0]);
    let opened = OpenExtendedMiningChannelSuccess::from_bytes(&mut open_payload).unwrap();
    // The solved regtest header misses a share target of difficulty 1 and
    // meets the weak one, as almost every hash does.
    let share_bits = CompactTarget::from_consensus(0x1d00_ffff);
    let weak_bits = CompactTarget::from_consensus(EASY_POOL_BITS);
    let prepared = Arc::new(
        test_bch_prepared_with_targets(share_bits, weak_bits)
            .build()
            .unwrap(),
    );
    let token = prepared
        .mining_job_token([1; 32], prepared.template().curtime)
        .unwrap();
    let (mut bytes, declared) = test_bch_custom_job(
        Arc::clone(&prepared),
        token,
        vec![],
        false,
        prepared.template().coinbasevalue,
    );
    let request = SetCustomMiningJob::from_bytes(&mut bytes).unwrap();
    channels
        .install_custom_job(&request, Vec::new(), declared, Some(Arc::clone(&prepared)))
        .await
        .unwrap();
    let job_id = *channels.channels[&1].jobs.keys().next().unwrap();
    let header = test_bch_solve_custom_job(&request, opened.extranonce_prefix.as_bytes());
    let mut submit = binary_sv2::to_bytes(SubmitSharesExtended {
        channel_id: 1,
        sequence_number: 1,
        job_id,
        nonce: header.nonce,
        ntime: header.time,
        version: request.version,
        extranonce: B032::new(&[0; 8]).unwrap(),
    })
    .unwrap();

    channels
        .handle(MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED, &mut submit, None)
        .await
        .unwrap();

    assert!(emissions.try_recv().is_err(), "it is no full share");
    let weak_share = weak_shares.events_rx.try_recv().unwrap().weak_share;
    assert_eq!(weak_share.header.bitcoin_header, header);
    assert!(weak_share.header.bch_coinbase.is_some());

    let parent = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x11; 20]))
        .bits(weak_bits)
        .build()
        .header;
    let asert_parent = AsertParent::from_header(&parent, 0, 0);
    let mut peer_store = MockChainStoreHandle::default();
    peer_store
        .expect_get_asert_parent()
        .returning(move |_| Ok(asert_parent));
    peer_store
        .expect_get_share_header()
        .returning(move |_| Ok(parent.clone()));
    peer_store.expect_get_block_metadata().returning(|_| {
        Ok(BlockMetadata {
            expected_height: Some(0),
            chain_work: bitcoin::Work::from_le_bytes([0u8; 32]),
            status: Status::BlockValid,
            chain: ChainMembership::Confirmed,
        })
    });
    let mut peer_difficulty = MockPoolDifficulty::default();
    peer_difficulty
        .expect_calculate_target_clamped()
        .returning(move |_| share_bits);
    let mut peer_window = MockPplnsWindow::default();
    peer_window.expect_network().return_const(Network::Regtest);
    let weights = prepared.pplns_weights().unwrap().clone();
    peer_window
        .expect_get_weights_from_start_hash()
        .returning(move |_, _, _| Ok(weights.clone()));
    let taken = DefaultShareValidator::new(peer_difficulty)
        .for_chain(Chain::BitcoinCash)
        .with_target_ceiling(weak_bits)
        .validate_relayed_weak_share(
            &weak_share,
            &peer_store,
            &RwLock::new(peer_window),
            &mut WeakPayoutCache::new(),
        );
    assert!(taken.is_ok(), "{}", taken.unwrap_err());
}

/// The node's answer to a block proposal: `null` for a block it accepts,
/// else its reason.
fn proposal_answer(result: serde_json::Value) -> ResponseTemplate {
    ResponseTemplate::new(200)
        .set_body_json(serde_json::json!({"result": result, "error": null, "id": 0}))
}

/// The `SetCustomMiningJob.Error` code a Full-Template job gets when the
/// node answers its block proposal with `answer`. The job is not installed.
async fn custom_job_error_for_proposal_answer(answer: ResponseTemplate) -> String {
    let rpc = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(answer)
        .expect(1)
        .mount(&rpc)
        .await;
    let (ctx, _emissions, _dirs) = test_bch_stratum_context(&rpc.uri()).await;
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let payout = PayoutAddress::from(Address::p2pkh(
        bitcoin::PubkeyHash::from_byte_array([0x22; 20]),
        Network::Regtest,
    ));
    let identity = encode_payout_address(&payout, BchShareNetwork::Regtest).unwrap();
    let mut open = binary_sv2::to_bytes(OpenExtendedMiningChannel {
        request_id: 1,
        user_identity: identity.as_str().try_into().unwrap(),
        nominal_hash_rate: 1.0,
        max_target: U256::new(&[0xff; 32]).unwrap(),
        min_extranonce_size: 8,
    })
    .unwrap();
    channels
        .handle(MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL, &mut open, None)
        .await
        .unwrap();
    let prepared = test_bch_prepared();
    let token = prepared
        .mining_job_token([1; 32], prepared.template().curtime)
        .unwrap();
    let (mut bytes, declared) = test_bch_custom_job(
        Arc::clone(&prepared),
        token,
        vec![],
        true,
        prepared.template().coinbasevalue,
    );
    let request = SetCustomMiningJob::from_bytes(&mut bytes).unwrap();
    let rejected = channels
        .install_custom_job(&request, Vec::new(), declared, Some(prepared))
        .await
        .unwrap();
    let mut error_payload = payload(&rejected[0]);
    let error = SetCustomMiningJobError::from_bytes(&mut error_payload).unwrap();
    assert!(channels.channels[&1].jobs.is_empty());
    error.error_code.as_utf8_or_hex()
}

#[tokio::test]
async fn node_rejection_does_not_install_a_custom_job() {
    assert_eq!(
        custom_job_error_for_proposal_answer(proposal_answer("bad-cb-amount".into())).await,
        "invalid-template"
    );
}

/// At a Bitcoin Cash tip change the node may already have left the parent
/// a job was declared on, while the pool's template still names it. The
/// node then has no verdict on the block (`inconclusive-not-best-prevblk`,
/// from BCHN and BCHD alike), and the job gets the stale-tip code, not
/// `invalid-template`.
#[tokio::test]
async fn a_proposal_on_a_parent_the_node_left_is_a_stale_chain_tip() {
    assert_eq!(
        custom_job_error_for_proposal_answer(proposal_answer(
            "inconclusive-not-best-prevblk".into()
        ))
        .await,
        ERROR_CODE_SET_CUSTOM_MINING_JOB_STALE_CHAIN_TIP
    );
}

/// A proposal check that gets no answer about the block, here a node too
/// busy to take the request, says the pool cannot check now. It is not the
/// node's verdict on the template.
#[tokio::test]
async fn a_proposal_check_without_an_answer_is_template_unavailable() {
    assert_eq!(
        custom_job_error_for_proposal_answer(ResponseTemplate::new(503)).await,
        "template-unavailable"
    );
}

/// A block the node cannot read comes back as an RPC error, not as a reject
/// reason. It is still the node's answer about the template, and asking
/// again gets the same one.
#[tokio::test]
async fn a_block_the_node_cannot_decode_is_an_invalid_template() {
    let decode_failed = ResponseTemplate::new(500).set_body_json(serde_json::json!({
        "result": null,
        "error": { "code": -22, "message": "Block decode failed" },
        "id": 0,
    }));
    assert_eq!(
        custom_job_error_for_proposal_answer(decode_failed).await,
        "invalid-template"
    );
}

/// Knuth answers every block proposal `-32602` "only template mode is
/// supported". That says the node behind the pool checks no proposals, not
/// that the template of the client is bad, so the job is not refused as
/// `invalid-template`: it gets `template-unavailable`, and the client
/// declares again.
#[tokio::test]
async fn a_node_without_proposal_mode_is_template_unavailable() {
    let no_proposals = ResponseTemplate::new(500).set_body_json(serde_json::json!({
        "result": null,
        "error": { "code": -32602, "message": "only template mode is supported" },
        "id": 0,
    }));
    assert_eq!(
        custom_job_error_for_proposal_answer(no_proposals).await,
        "template-unavailable"
    );
}

#[tokio::test]
async fn new_bits_on_the_same_parent_send_a_new_prev_hash() {
    let (ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let payout = PayoutAddress::from(Address::p2pkh(
        bitcoin::PubkeyHash::from_byte_array([0x22; 20]),
        Network::Regtest,
    ));
    let identity = encode_payout_address(&payout, BchShareNetwork::Regtest).unwrap();
    let mut open = binary_sv2::to_bytes(OpenExtendedMiningChannel {
        request_id: 1,
        user_identity: identity.as_str().try_into().unwrap(),
        nominal_hash_rate: 1.0,
        max_target: U256::new(&[0xff; 32]).unwrap(),
        min_extranonce_size: 8,
    })
    .unwrap();
    channels
        .handle(
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
            &mut open,
            Some(test_bch_prepared()),
        )
        .await
        .unwrap();
    // Chipnet switches to the minimum difficulty 20 minutes after the
    // parent: same parent, other bits.
    let mut easier: BlockTemplate = serde_json::from_str(include_str!(
        "../../../../../bitcoindrpc/test_data/bchn-regtest-template.json"
    ))
    .unwrap();
    easier.bits = "1e0ffff0".to_string();
    let frames = channels
        .on_template(&test_bch_prepared_for_template(easier))
        .await;
    assert_eq!(frames.len(), 2);
    assert_eq!(frame_type(&frames[0]), MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB);
    let mut job_payload = payload(&frames[0]);
    let job = NewExtendedMiningJob::from_bytes(&mut job_payload).unwrap();
    assert!(job.ntime_start.into_inner().is_none());
    assert_eq!(
        frame_type(&frames[1]),
        MESSAGE_TYPE_MINING_SET_NEW_PREV_HASH
    );
    let mut prev_hash_payload = payload(&frames[1]);
    let prev_hash = SetNewPrevHash::from_bytes(&mut prev_hash_payload).unwrap();
    assert_eq!(prev_hash.nbits, 0x1e0f_fff0);
}

/// A second after the minimum-difficulty mark the template relay switches a
/// template with ASERT's bits to the limit's itself
/// (`BlockTemplate::past_min_difficulty_mark`). An SV2 channel mining the
/// ASERT job gets the switched job with a `SetNewPrevHash` on the same
/// parent that carries the limit's nbits and a `min_ntime` past the mark.
#[tokio::test]
async fn a_template_switched_past_its_mark_sends_a_new_prev_hash_with_the_limits_bits() {
    let (ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let asert_bits = CompactTarget::from_consensus(0x1a21_8c7e);
    let mut asert: BlockTemplate = serde_json::from_str(include_str!(
        "../../../../../bitcoindrpc/test_data/bchn-regtest-template.json"
    ))
    .unwrap();
    asert.bits = format!("{:08x}", asert_bits.to_consensus());
    asert.target = hex::encode(Target::from_compact(asert_bits).to_be_bytes());
    let mark = asert.curtime + 30;
    asert.bound_by_min_difficulty_mark(MinDifficultyMark::Until(mark));
    let switched = asert
        .past_min_difficulty_mark(CompactTarget::from_consensus(BCH_POW_LIMIT_BITS))
        .unwrap();
    let mut open = open_extended_request(&bch_identity());
    let opened = channels
        .handle(
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
            &mut open,
            Some(test_bch_prepared_for_template(asert)),
        )
        .await
        .unwrap();
    assert_eq!(
        frame_type(&opened[2]),
        MESSAGE_TYPE_MINING_SET_NEW_PREV_HASH
    );
    let mut opened_tip_payload = payload(&opened[2]);
    let opened_tip = SetNewPrevHash::from_bytes(&mut opened_tip_payload).unwrap();
    assert_eq!(opened_tip.nbits, asert_bits.to_consensus());

    let frames = channels
        .on_template(&test_bch_prepared_for_template(switched))
        .await;

    assert_eq!(frames.len(), 2);
    assert_eq!(frame_type(&frames[0]), MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB);
    assert_eq!(
        frame_type(&frames[1]),
        MESSAGE_TYPE_MINING_SET_NEW_PREV_HASH
    );
    let mut prev_hash_payload = payload(&frames[1]);
    let prev_hash = SetNewPrevHash::from_bytes(&mut prev_hash_payload).unwrap();
    assert_eq!(prev_hash.nbits, BCH_POW_LIMIT_BITS);
    assert_eq!(prev_hash.ntime_start, mark + 1);
    assert_eq!(
        prev_hash.prev_hash.as_array(),
        opened_tip.prev_hash.as_array()
    );
}

#[tokio::test]
async fn a_zero_version_mask_does_not_allow_version_rolling() {
    let (ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let mut channels = MiningChannels::new(ctx, 0);
    let payout = PayoutAddress::from(Address::p2pkh(
        bitcoin::PubkeyHash::from_byte_array([0x22; 20]),
        Network::Regtest,
    ));
    let identity = encode_payout_address(&payout, BchShareNetwork::Regtest).unwrap();
    let mut open = binary_sv2::to_bytes(OpenExtendedMiningChannel {
        request_id: 1,
        user_identity: identity.as_str().try_into().unwrap(),
        nominal_hash_rate: 1.0,
        max_target: U256::new(&[0xff; 32]).unwrap(),
        min_extranonce_size: 8,
    })
    .unwrap();
    let opened = channels
        .handle(
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
            &mut open,
            Some(test_bch_prepared()),
        )
        .await
        .unwrap();
    assert_eq!(frame_type(&opened[1]), MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB);
    let mut job_payload = payload(&opened[1]);
    let job = NewExtendedMiningJob::from_bytes(&mut job_payload).unwrap();
    assert!(!job.version_rolling_allowed);
}

fn frame_type(frame: &[u8]) -> u8 {
    frame[2]
}

fn frame_has_channel_bit(frame: &[u8]) -> bool {
    u16::from_le_bytes([frame[0], frame[1]]) & 0x8000 != 0
}

fn payload(frame: &[u8]) -> Vec<u8> {
    frame[6..].to_vec()
}

#[test]
fn difficulty_one_is_the_mainnet_difficulty_one_target() {
    assert_eq!(target_for_difficulty(1), Target::MAX_ATTAINABLE_MAINNET);
    assert_eq!(target_for_difficulty(0), Target::MAX_ATTAINABLE_MAINNET);
}

#[test]
fn difficulty_two_halves_the_target() {
    let half = target_for_difficulty(2).to_be_bytes();
    let full = Target::MAX_ATTAINABLE_MAINNET.to_be_bytes();
    assert_eq!(half[4], full[4] >> 1);
    assert_eq!(half[5], (full[4] << 7) | (full[5] >> 1));
}

/// The target of the share difficulty ceiling is never harder than the
/// share target, so a channel at the ceiling loses no share-chain share.
#[test]
fn the_mini_chain_ceiling_target_is_no_harder_than_its_share_target() {
    let share_bits = CompactTarget::from_consensus(0x1c38_4bd7);
    let ceiling = share_difficulty_ceiling(share_bits).unwrap();

    assert!(target_for_difficulty(ceiling) >= Target::from_compact(share_bits));
    assert!(target_for_difficulty(ceiling + 1) < Target::from_compact(share_bits));
}

#[test]
fn the_main_chain_ceiling_target_is_no_harder_than_its_share_target() {
    let share_bits = CompactTarget::from_consensus(0x1b38_4bd7);
    let ceiling = share_difficulty_ceiling(share_bits).unwrap();

    assert!(target_for_difficulty(ceiling) >= Target::from_compact(share_bits));
    assert!(target_for_difficulty(ceiling + 1) < Target::from_compact(share_bits));
}

/// A device declaring 1 PH/s would settle near difficulty 776,000, far
/// above the share difficulty of the job it is about to get (1 here), so
/// the channel opens at the share difficulty and needs no `SetTarget`.
#[tokio::test]
async fn a_fast_channel_opens_at_the_share_difficulty_of_its_first_job() {
    let (ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let payout = PayoutAddress::from(Address::p2pkh(
        bitcoin::PubkeyHash::from_byte_array([0x22; 20]),
        Network::Regtest,
    ));
    let identity = encode_payout_address(&payout, BchShareNetwork::Regtest).unwrap();
    let mut open = binary_sv2::to_bytes(OpenExtendedMiningChannel {
        request_id: 1,
        user_identity: identity.as_str().try_into().unwrap(),
        nominal_hash_rate: 1.0e15,
        max_target: U256::new(&[0xff; 32]).unwrap(),
        min_extranonce_size: 8,
    })
    .unwrap();

    let opened = channels
        .handle(
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
            &mut open,
            Some(test_bch_prepared()),
        )
        .await
        .unwrap();

    let mut open_payload = payload(&opened[0]);
    let success = OpenExtendedMiningChannelSuccess::from_bytes(&mut open_payload).unwrap();
    assert_eq!(
        success.target.as_bytes(),
        &Target::MAX_ATTAINABLE_MAINNET.to_le_bytes()
    );
    assert_eq!(frame_type(&opened[1]), MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB);
    assert_eq!(
        channels.channels[&1]
            .session
            .difficulty_adjuster
            .get_current_difficulty(),
        1
    );
}

/// A channel above the share difficulty of a new job comes down to it, and
/// the `SetTarget` saying so goes before the job.
#[tokio::test]
async fn a_channel_above_the_share_difficulty_gets_set_target_before_the_job() {
    let (ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let payout = PayoutAddress::from(Address::p2pkh(
        bitcoin::PubkeyHash::from_byte_array([0x22; 20]),
        Network::Regtest,
    ));
    let identity = encode_payout_address(&payout, BchShareNetwork::Regtest).unwrap();
    let mut open = binary_sv2::to_bytes(OpenExtendedMiningChannel {
        request_id: 1,
        user_identity: identity.as_str().try_into().unwrap(),
        nominal_hash_rate: 1.0e15,
        max_target: U256::new(&[0xff; 32]).unwrap(),
        min_extranonce_size: 8,
    })
    .unwrap();
    channels
        .handle(MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL, &mut open, None)
        .await
        .unwrap();
    assert!(
        channels.channels[&1]
            .session
            .difficulty_adjuster
            .get_current_difficulty()
            > 1
    );

    let frames = channels.on_template(&test_bch_prepared()).await;

    assert_eq!(frame_type(&frames[0]), MESSAGE_TYPE_SET_TARGET);
    let mut target_payload = payload(&frames[0]);
    let set_target = SetTarget::from_bytes(&mut target_payload).unwrap();
    assert_eq!(
        set_target.target.as_bytes(),
        &Target::MAX_ATTAINABLE_MAINNET.to_le_bytes()
    );
    assert_eq!(frame_type(&frames[1]), MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB);
    let channel = &channels.channels[&1];
    assert_eq!(
        channel.session.difficulty_adjuster.get_current_difficulty(),
        1
    );
    let job = channel.jobs.values().next().unwrap();
    assert_eq!(job.target, Target::MAX_ATTAINABLE_MAINNET);
}

/// A miner the node has measured, on a job at the minimum, comes down to the
/// weak difficulty, 4 here, not only to the share difficulty, 1164: its
/// device keeps every hash between the two to itself, and each of those is a
/// weak share it is not paid for. The node's `minimum_difficulty` of 500
/// holds no miner above the weak difficulty.
#[tokio::test]
async fn a_measured_channel_comes_down_to_the_weak_difficulty() {
    let (mut ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    ctx.minimum_difficulty = 500;
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let prepared = Arc::new(
        test_bch_prepared_with_targets(
            CompactTarget::from_consensus(0x1b38_4bd7),
            CompactTarget::from_consensus(0x1c38_4bd7),
        )
        .build()
        .unwrap(),
    );
    let mut open = open_extended_request(&bch_identity());
    channels
        .handle(
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
            &mut open,
            Some(Arc::clone(&prepared)),
        )
        .await
        .unwrap();
    let channel = channels.channels.get_mut(&1).unwrap();
    channel.session.first_accepted_share = Some(SystemTime::now() - Duration::from_secs(60));
    let address = channel.session.btcaddress.clone().unwrap();
    channels.ctx.metrics = test_metrics_handle_measuring(&address, 1.0e11);

    let frames = channels.on_template(&prepared).await;

    assert_eq!(frame_type(&frames[0]), MESSAGE_TYPE_SET_TARGET);
    let mut target_payload = payload(&frames[0]);
    let set_target = SetTarget::from_bytes(&mut target_payload).unwrap();
    assert_eq!(
        set_target.target.as_bytes(),
        &target_for_difficulty(4).to_le_bytes()
    );
    assert_eq!(frame_type(&frames[1]), MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB);
}

/// A new device opens at the share difficulty, 1164 here, although the node
/// measures its address, by other devices, as slow enough for the weak
/// difficulty: a big device there would flood the node.
#[tokio::test]
async fn a_new_device_of_a_slow_miner_opens_at_the_share_difficulty() {
    let (mut ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let payout = PayoutAddress::from(Address::p2pkh(
        bitcoin::PubkeyHash::from_byte_array([0x22; 20]),
        Network::Regtest,
    ));
    ctx.metrics = test_metrics_handle_measuring(
        &encode_payout_address(&payout, BchShareNetwork::Regtest).unwrap(),
        1.0e11,
    );
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let prepared = Arc::new(
        test_bch_prepared_with_targets(
            CompactTarget::from_consensus(0x1b38_4bd7),
            CompactTarget::from_consensus(0x1c38_4bd7),
        )
        .build()
        .unwrap(),
    );
    let mut open = open_extended_request(&bch_identity());

    let opened = channels
        .handle(
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
            &mut open,
            Some(prepared),
        )
        .await
        .unwrap();

    let channel = &channels.channels[&1];
    assert_eq!(
        channel.session.miner_hashrate(&channels.ctx.metrics),
        Some(1.0e11)
    );
    let mut open_payload = payload(&opened[0]);
    let success = OpenExtendedMiningChannelSuccess::from_bytes(&mut open_payload).unwrap();
    assert_eq!(
        success.target.as_bytes(),
        &target_for_difficulty(1164).to_le_bytes()
    );
    assert_eq!(frame_type(&opened[1]), MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB);
}

/// A miner too slow to meet the difficulty its channel opened at never hands
/// in anything the node could measure it by. Its channel comes down to the
/// weak difficulty all the same, a little over two minutes after it opened.
#[tokio::test]
async fn a_silent_channel_comes_down_to_the_weak_difficulty() {
    let (ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let prepared = Arc::new(
        test_bch_prepared_with_targets(
            CompactTarget::from_consensus(0x1b38_4bd7),
            CompactTarget::from_consensus(0x1c38_4bd7),
        )
        .build()
        .unwrap(),
    );
    let mut open = open_extended_request(&bch_identity());
    channels
        .handle(
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
            &mut open,
            Some(Arc::clone(&prepared)),
        )
        .await
        .unwrap();
    channels.channels.get_mut(&1).unwrap().session.connected_at =
        SystemTime::now() - Duration::from_secs(130);

    let frames = channels.on_template(&prepared).await;

    assert_eq!(frame_type(&frames[0]), MESSAGE_TYPE_SET_TARGET);
    assert_eq!(
        channels.channels[&1]
            .session
            .difficulty_adjuster
            .get_current_difficulty(),
        4
    );
}

/// A standard channel eased to `channel_difficulty` after it got a job of
/// difficulty `job_difficulty`. The genesis blocks of Bitcoin and of its test
/// network are both hashes on that job: they differ in time and nonce only.
/// Returns with it what has to live as long: the node, the emissions and the
/// directories.
async fn channels_on_a_genesis_job(
    job_difficulty: u64,
    channel_difficulty: u64,
) -> (MiningChannels, (MockServer, EmissionReceiver, [TempDir; 2])) {
    let (server, _) = setup_mock_bitcoin_rpc().await;
    mock_submit_block_with_any_body(&server).await;
    let (mut ctx, emissions, directories) = test_bch_stratum_context(&server.uri()).await;
    ctx.ignore_difficulty = false;
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let genesis = genesis_block(Network::Bitcoin).header;
    let mut template: BlockTemplate = serde_json::from_str(include_str!(
        "../../../../../bitcoindrpc/test_data/bchn-regtest-template.json"
    ))
    .unwrap();
    template.version = genesis.version.to_consensus();
    template.previousblockhash = genesis.prev_blockhash.to_string();
    template.curtime = genesis.time;
    template.bits = format!("{:08x}", genesis.bits.to_consensus());
    let identity = bch_identity();
    let mut open = binary_sv2::to_bytes(OpenStandardMiningChannel {
        request_id: 1,
        user_identity: identity.as_str().try_into().unwrap(),
        nominal_hash_rate: 1.0,
        max_target: U256::new(&[0xff; 32]).unwrap(),
    })
    .unwrap();
    channels
        .handle(
            MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL,
            &mut open,
            Some(test_bch_prepared_for_template(template)),
        )
        .await
        .unwrap();
    let channel = channels.channels.get_mut(&1).unwrap();
    channel.session.difficulty_adjuster.current_difficulty = channel_difficulty;
    let (_, job) = channel.jobs.iter_mut().next().unwrap();
    job.target = target_for_difficulty(job_difficulty);
    job.difficulty = job_difficulty;
    job.merkle_root = Some(genesis.merkle_root);
    (channels, (server, emissions, directories))
}

/// Hand in the genesis block of `network` on the job of
/// `channels_on_a_genesis_job`: difficulty 2,536 for Bitcoin and 27 for its
/// test network. Returns the difficulty it is credited at, `None` when it is
/// refused.
async fn hand_in_genesis(channels: &mut MiningChannels, network: Network) -> Option<u64> {
    let genesis = genesis_block(network).header;
    let job_id = *channels.channels[&1].jobs.keys().next().unwrap();
    let mut submit = binary_sv2::to_bytes(SubmitSharesStandard {
        channel_id: 1,
        sequence_number: 1,
        job_id,
        nonce: genesis.nonce,
        ntime: genesis.time,
        version: genesis.version.to_consensus() as u32,
    })
    .unwrap();

    let reply = channels
        .handle(MESSAGE_TYPE_SUBMIT_SHARES_STANDARD, &mut submit, None)
        .await
        .unwrap();

    (frame_type(&reply[0]) == MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS).then(|| {
        let mut success_payload = payload(&reply[0]);
        SubmitSharesSuccess::from_bytes(&mut success_payload)
            .unwrap()
            .new_shares_sum
    })
}

/// A `SetTarget` that eases the channel is for later jobs, but a client may
/// go by it at once on the job it has, and a declared job stays after it. A
/// hash that meets the new target alone counts on that job, at the new
/// difficulty.
#[tokio::test]
async fn a_hash_at_the_eased_target_counts_on_the_job_before_it() {
    let (mut channels, _kept) = channels_on_a_genesis_job(5000, 2536).await;

    let credited = hand_in_genesis(&mut channels, Network::Bitcoin).await;

    assert_eq!(credited, Some(2536));
}

/// A client that goes by an eased target hands in every hash that meets it.
/// So from the first such hash on the whole job counts at that difficulty,
/// also a hash that meets the target the job was given out at: at 1,000 it
/// would count the work of the other hashes a second time, and the node would
/// measure the miner too high.
#[tokio::test]
async fn a_hash_at_the_eased_target_eases_its_job_for_the_hashes_after_it() {
    let (mut channels, _kept) = channels_on_a_genesis_job(1000, 20).await;

    let eased = hand_in_genesis(&mut channels, Network::Testnet).await;
    let after_it = hand_in_genesis(&mut channels, Network::Bitcoin).await;

    assert_eq!(eased, Some(20));
    assert_eq!(after_it, Some(20));
}

/// A hash that misses the target of its job and the one the channel has now
/// is refused.
#[tokio::test]
async fn a_hash_that_misses_the_eased_target_too_is_refused() {
    let (mut channels, _kept) = channels_on_a_genesis_job(5000, 2537).await;

    let credited = hand_in_genesis(&mut channels, Network::Bitcoin).await;

    assert_eq!(credited, None);
}

/// A hash that meets the target of its job is credited at the difficulty of
/// that job, whatever the channel was eased to since.
#[tokio::test]
async fn a_hash_at_the_target_of_its_job_counts_at_that_difficulty() {
    let (mut channels, _kept) = channels_on_a_genesis_job(2536, 100).await;

    let credited = hand_in_genesis(&mut channels, Network::Bitcoin).await;

    assert_eq!(credited, Some(2536));
}

/// A job keeps its target when the channel gets a harder one.
#[tokio::test]
async fn a_harder_target_does_not_reach_the_job_before_it() {
    let (mut channels, _kept) = channels_on_a_genesis_job(2536, 5000).await;

    let credited = hand_in_genesis(&mut channels, Network::Bitcoin).await;

    assert_eq!(credited, Some(2536));
}

/// The node knows the miner of a channel from an accepted share on.
#[tokio::test]
async fn an_accepted_hash_is_remembered_as_the_first_of_its_session() {
    let (mut channels, _kept) = channels_on_a_genesis_job(2536, 2536).await;

    hand_in_genesis(&mut channels, Network::Bitcoin).await;

    assert!(channels.channels[&1].session.first_accepted_share.is_some());
}

/// A refused hash proves nothing about the miner.
#[tokio::test]
async fn a_refused_hash_is_not_the_first_accepted_of_its_session() {
    let (mut channels, _kept) = channels_on_a_genesis_job(5000, 5000).await;

    hand_in_genesis(&mut channels, Network::Bitcoin).await;

    assert!(channels.channels[&1].session.first_accepted_share.is_none());
}

/// A miner big enough for a heavier job, of four times the work of the
/// minimum here, is held at the share difficulty of that job.
#[tokio::test]
async fn a_channel_on_a_heavier_job_is_held_at_its_share_difficulty() {
    let (ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    open_declaring_channel(&mut channels).await;
    let channel = channels.channels.get_mut(&1).unwrap();
    channel.session.first_accepted_share = Some(SystemTime::now() - Duration::from_secs(60));
    let address = channel.session.btcaddress.clone().unwrap();
    channels.ctx.metrics = test_metrics_handle_measuring(&address, 1.0e14);
    let prepared = test_bch_prepared_with_targets(
        CompactTarget::from_consensus(0x1b38_4bd7),
        CompactTarget::from_consensus(0x1c38_4bd7),
    )
    .band_cap(4 * BAND_CAP_UNIT)
    .share_rate_limit(Some(1.0))
    .build()
    .unwrap();

    channels.on_template(&prepared).await;

    assert_eq!(
        channels.channels[&1]
            .session
            .difficulty_adjuster
            .share_difficulty_ceiling,
        Some(4656)
    );
}

/// A declared job is at the minimum however big its miner is. The channel
/// comes down to where that job makes weak shares before the job is
/// confirmed, 728 for 100 TH/s, and the pool's own job after it, four times
/// heavier, does not let it go up again.
#[tokio::test]
async fn a_channel_with_a_declared_job_is_held_where_a_job_at_the_minimum_holds_it() {
    let (ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    open_declaring_channel(&mut channels).await;
    let channel = channels.channels.get_mut(&1).unwrap();
    channel.session.first_accepted_share = Some(SystemTime::now() - Duration::from_secs(60));
    let address = channel.session.btcaddress.clone().unwrap();
    channels.ctx.metrics = test_metrics_handle_measuring(&address, 1.0e14);
    let prepared = Arc::new(
        test_bch_prepared_with_targets(
            CompactTarget::from_consensus(0x1b38_4bd7),
            CompactTarget::from_consensus(0x1c38_4bd7),
        )
        .band_cap(4 * BAND_CAP_UNIT)
        .share_rate_limit(Some(1.0))
        .build()
        .unwrap(),
    );
    let token = prepared
        .mining_job_token([1; 32], prepared.template().curtime)
        .unwrap();
    let (mut bytes, declared) = test_bch_custom_job(
        Arc::clone(&prepared),
        token,
        vec![],
        false,
        prepared.template().coinbasevalue,
    );
    let request = SetCustomMiningJob::from_bytes(&mut bytes).unwrap();

    let installed = channels
        .install_custom_job(&request, Vec::new(), declared, Some(Arc::clone(&prepared)))
        .await
        .unwrap();

    assert_eq!(frame_type(&installed[0]), MESSAGE_TYPE_SET_TARGET);
    let mut target_payload = payload(&installed[0]);
    let set_target = SetTarget::from_bytes(&mut target_payload).unwrap();
    assert_eq!(
        set_target.target.as_bytes(),
        &target_for_difficulty(728).to_le_bytes()
    );
    assert_eq!(
        frame_type(&installed[1]),
        MESSAGE_TYPE_SET_CUSTOM_MINING_JOB_SUCCESS
    );
    let declared_job = channels.channels[&1].jobs.values().next().unwrap();
    assert_eq!(declared_job.difficulty, 728);

    channels.on_template(&prepared).await;

    let channel = &channels.channels[&1];
    let own_job = channel.jobs.values().next_back().unwrap();
    let own_bits = channels
        .ctx
        .tracker_handle
        .get_job(own_job.held.id())
        .unwrap()
        .share_commitment
        .as_ref()
        .unwrap()
        .bits;
    assert_eq!(share_difficulty_ceiling(own_bits), Some(4656));
    assert_eq!(
        channel.session.difficulty_adjuster.share_difficulty_ceiling,
        Some(728)
    );
}

#[tokio::test]
async fn extended_channel_mines_the_job_it_is_sent_and_its_share_is_emitted() {
    let template: BlockTemplate = serde_json::from_str(include_str!(
        "../../../../../p2poolv2_tests/test_data/gbt/regtest/ckpool/one-txn/gbt.json"
    ))
    .unwrap();
    let payout_key: CompressedPublicKey =
        "020202020202020202020202020202020202020202020202020202020202020202"
            .parse()
            .unwrap();
    let prepared = Arc::new(
        PreparedNotifyParamsBuilder::new(
            Arc::new(template.clone()),
            vec![OutputPair {
                address: Address::p2wpkh(&payout_key, Network::Signet).into(),
                amount: Amount::from_sat(template.coinbasevalue),
            }],
            b"P2Poolv2",
            true,
        )
        .bits(CompactTarget::from_consensus(EASY_POOL_BITS))
        .build()
        .unwrap(),
    );
    let (emissions_tx, mut emissions_rx) = mpsc::channel(10);
    let stats_dir = tempfile::tempdir().unwrap();
    let metrics_handle = metrics::start_metrics(stats_dir.path().to_str().unwrap().to_string())
        .await
        .unwrap();
    let (chain_store_handle, _store_dir) = setup_test_chain_store_handle(true).await;
    let ctx = StratumContext {
        found_block_submitter: FoundBlockSubmitter::single_attempt(),
        tracker_handle: start_tracker_actor(),
        bitcoindrpc_client: BitcoindRpcClient::new("http://127.0.0.1:1", "user", "pass").unwrap(),
        start_difficulty: 1,
        minimum_difficulty: 1,
        maximum_difficulty: None,
        ignore_difficulty: true,
        validate_addresses: true,
        emissions_tx,
        // P2Poolv2 mode never queues a Hydrapool PPLNS share.
        pplns_shares_tx: mpsc::channel(10).0,
        network: Network::Signet,
        metrics: metrics_handle,
        chain_store_handle,
        mode: PoolMode::P2poolv2,
        miner_address: Some(make_test_share_address(1, Network::Signet)),
        share_chain: Chain::Bitcoin,
        bch_share_network: None,
        cash_share: None,
        template_refresh_tx: None,
        merge_mining_logs: None,
        weak_share_tx: None,
        longer_jobs_budget: Arc::new(Mutex::new(LongerJobsBudget::default())),
    };
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);

    let mut open = payload(
        &encode_message(
            OpenExtendedMiningChannel {
                request_id: 5,
                user_identity: USERNAME.try_into().unwrap(),
                nominal_hash_rate: 1.0,
                max_target: U256::new(&[0xff; 32]).unwrap(),
                min_extranonce_size: 8,
            },
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
        )
        .unwrap(),
    );
    let opened = channels
        .handle(
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
            &mut open,
            Some(Arc::clone(&prepared)),
        )
        .await
        .unwrap();
    assert_eq!(opened.len(), 3);
    assert_eq!(
        frame_type(&opened[0]),
        MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS
    );
    assert_eq!(frame_type(&opened[1]), MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB);
    assert_eq!(
        frame_type(&opened[2]),
        MESSAGE_TYPE_MINING_SET_NEW_PREV_HASH
    );
    assert!(!frame_has_channel_bit(&opened[0]));
    assert!(frame_has_channel_bit(&opened[1]));
    assert!(frame_has_channel_bit(&opened[2]));

    let mut success_payload = payload(&opened[0]);
    let success = OpenExtendedMiningChannelSuccess::from_bytes(&mut success_payload).unwrap();
    assert_eq!(success.request_id, 5);
    assert_eq!(success.extranonce_size, EXTRANONCE_SIZE);
    let channel_id = success.channel_id;
    let extranonce_prefix = success.extranonce_prefix.as_bytes().to_vec();
    let mut job_payload = payload(&opened[1]);
    let job = NewExtendedMiningJob::from_bytes(&mut job_payload).unwrap();
    assert!(job.ntime_start.clone().into_inner().is_none());
    let mut prev_hash_payload = payload(&opened[2]);
    let prev_hash = SetNewPrevHash::from_bytes(&mut prev_hash_payload).unwrap();
    assert_eq!(prev_hash.job_id, job.job_id);

    // Rebuild the header the way an SV2 miner does.
    let extranonce = [0x11u8; 8];
    let mut coinbase_bytes = job.coinbase_tx_prefix.as_bytes().to_vec();
    coinbase_bytes.extend_from_slice(&extranonce_prefix);
    coinbase_bytes.extend_from_slice(&extranonce);
    coinbase_bytes.extend_from_slice(job.coinbase_tx_suffix.as_bytes());
    let coinbase: Transaction = deserialize(&coinbase_bytes).unwrap();
    let path = job.merkle_path.clone().into_inner();
    let mut root = coinbase.compute_txid().to_byte_array();
    assert!(path.len() <= 1);
    if let Some(branch) = path.first() {
        let mut combined = Vec::with_capacity(64);
        combined.extend_from_slice(&root);
        combined.extend_from_slice(branch.as_bytes());
        root = sha256d::Hash::hash(&combined).to_byte_array();
    }
    let header = Header {
        version: Version::from_consensus(job.version as i32),
        prev_blockhash: BlockHash::from_byte_array(*prev_hash.prev_hash.as_array()),
        merkle_root: TxMerkleNode::from_byte_array(root),
        time: prev_hash.ntime_start,
        bits: CompactTarget::from_consensus(prev_hash.nbits),
        nonce: 7,
    };

    let mut submit = payload(
        &encode_message(
            SubmitSharesExtended {
                channel_id,
                sequence_number: 1,
                job_id: job.job_id,
                nonce: 7,
                ntime: prev_hash.ntime_start,
                version: job.version,
                extranonce: B032::new(&extranonce).unwrap(),
            },
            MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED,
        )
        .unwrap(),
    );
    let mut duplicate = submit.clone();
    channels
        .channels
        .get_mut(&channel_id)
        .unwrap()
        .session
        .difficulty_adjuster
        .current_difficulty = 77;
    let accepted = channels
        .handle(MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED, &mut submit, None)
        .await
        .unwrap();
    assert_eq!(frame_type(&accepted[0]), MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS);
    let emission = emissions_rx.try_recv().unwrap();
    assert_eq!(emission.header, header);
    let mut accepted_payload = payload(&accepted[0]);
    assert_eq!(
        SubmitSharesSuccess::from_bytes(&mut accepted_payload)
            .unwrap()
            .new_shares_sum,
        1
    );
    assert_eq!(
        emission.share_commitment.miner_bitcoin_address.to_string(),
        "tb1q3udk7r26qs32ltf9nmqrjaaa7tr55qmkk30q5d"
    );
    let expected_proof = CoinbaseProof::from_coinbase(
        &emission.bitcoin_coinbase,
        emission.share_commitment.share_witness_root,
    )
    .unwrap();
    assert_eq!(emission.coinbase_proof, expected_proof);

    let repeated = channels
        .handle(MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED, &mut duplicate, None)
        .await
        .unwrap();
    let mut repeated_payload = payload(&repeated[0]);
    let repeated_error = SubmitSharesError::from_bytes(&mut repeated_payload).unwrap();
    assert_eq!(
        repeated_error.error_code.as_utf8_or_hex(),
        "duplicate-share"
    );

    let mut unknown = payload(
        &encode_message(
            SubmitSharesExtended {
                channel_id,
                sequence_number: 2,
                job_id: 99,
                nonce: 1,
                ntime: prev_hash.ntime_start,
                version: job.version,
                extranonce: B032::new(&extranonce).unwrap(),
            },
            MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED,
        )
        .unwrap(),
    );
    let unknown_response = channels
        .handle(MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED, &mut unknown, None)
        .await
        .unwrap();
    let mut unknown_payload = payload(&unknown_response[0]);
    let unknown_error = SubmitSharesError::from_bytes(&mut unknown_payload).unwrap();
    assert_eq!(unknown_error.error_code.as_utf8_or_hex(), "invalid-job-id");

    let mut rolled_outside_mask = payload(
        &encode_message(
            SubmitSharesExtended {
                channel_id,
                sequence_number: 3,
                job_id: job.job_id,
                nonce: 2,
                ntime: prev_hash.ntime_start,
                version: job.version ^ 0x0000_0001,
                extranonce: B032::new(&extranonce).unwrap(),
            },
            MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED,
        )
        .unwrap(),
    );
    let rolled_response = channels
        .handle(
            MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED,
            &mut rolled_outside_mask,
            None,
        )
        .await
        .unwrap();
    let mut rolled_payload = payload(&rolled_response[0]);
    let rolled_error = SubmitSharesError::from_bytes(&mut rolled_payload).unwrap();
    assert_eq!(
        rolled_error.error_code.as_utf8_or_hex(),
        ERROR_CODE_SUBMIT_SHARES_INVALID_NON_ROLLABLE_VERSION_BIT
    );

    // Same tip: the next template is an active job with no new prev hash.
    // The channel was set to difficulty 77 above, over this job's share
    // difficulty (1), so a `SetTarget` bringing it down comes first.
    let refreshed = channels.on_template(&prepared).await;
    assert_eq!(refreshed.len(), 2);
    assert_eq!(frame_type(&refreshed[0]), MESSAGE_TYPE_SET_TARGET);
    assert_eq!(
        frame_type(&refreshed[1]),
        MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB
    );
    let mut refreshed_payload = payload(&refreshed[1]);
    let refreshed_job = NewExtendedMiningJob::from_bytes(&mut refreshed_payload).unwrap();
    assert_eq!(
        refreshed_job.ntime_start.into_inner(),
        Some(template.curtime)
    );
}

#[tokio::test]
async fn standard_channel_mines_the_merkle_root_it_is_sent() {
    let template: BlockTemplate = serde_json::from_str(include_str!(
        "../../../../../p2poolv2_tests/test_data/gbt/regtest/ckpool/one-txn/gbt.json"
    ))
    .unwrap();
    let payout_key: CompressedPublicKey =
        "020202020202020202020202020202020202020202020202020202020202020202"
            .parse()
            .unwrap();
    let prepared = Arc::new(
        PreparedNotifyParamsBuilder::new(
            Arc::new(template.clone()),
            vec![OutputPair {
                address: Address::p2wpkh(&payout_key, Network::Signet).into(),
                amount: Amount::from_sat(template.coinbasevalue),
            }],
            b"P2Poolv2",
            true,
        )
        .bits(CompactTarget::from_consensus(EASY_POOL_BITS))
        .build()
        .unwrap(),
    );
    let (emissions_tx, mut emissions_rx) = mpsc::channel(10);
    let stats_dir = tempfile::tempdir().unwrap();
    let metrics_handle = metrics::start_metrics(stats_dir.path().to_str().unwrap().to_string())
        .await
        .unwrap();
    let (chain_store_handle, _store_dir) = setup_test_chain_store_handle(true).await;
    let ctx = StratumContext {
        found_block_submitter: FoundBlockSubmitter::single_attempt(),
        tracker_handle: start_tracker_actor(),
        bitcoindrpc_client: BitcoindRpcClient::new("http://127.0.0.1:1", "user", "pass").unwrap(),
        start_difficulty: 1,
        minimum_difficulty: 1,
        maximum_difficulty: None,
        ignore_difficulty: true,
        validate_addresses: true,
        emissions_tx,
        // P2Poolv2 mode never queues a Hydrapool PPLNS share.
        pplns_shares_tx: mpsc::channel(10).0,
        network: Network::Signet,
        metrics: metrics_handle,
        chain_store_handle,
        mode: PoolMode::P2poolv2,
        miner_address: Some(make_test_share_address(1, Network::Signet)),
        share_chain: Chain::Bitcoin,
        bch_share_network: None,
        cash_share: None,
        template_refresh_tx: None,
        merge_mining_logs: None,
        weak_share_tx: None,
        longer_jobs_budget: Arc::new(Mutex::new(LongerJobsBudget::default())),
    };
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);

    let mut open = payload(
        &encode_message(
            OpenStandardMiningChannel {
                request_id: 1,
                user_identity: USERNAME.try_into().unwrap(),
                nominal_hash_rate: 1.0,
                max_target: U256::new(&[0xff; 32]).unwrap(),
            },
            MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL,
        )
        .unwrap(),
    );
    let opened = channels
        .handle(
            MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL,
            &mut open,
            Some(Arc::clone(&prepared)),
        )
        .await
        .unwrap();
    assert_eq!(
        frame_type(&opened[0]),
        MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL_SUCCESS
    );
    let mut success_payload = payload(&opened[0]);
    let success = OpenStandardMiningChannelSuccess::from_bytes(&mut success_payload).unwrap();
    assert_eq!(success.extranonce_prefix.as_bytes().len(), 12);
    let channel_id = success.channel_id;
    assert_eq!(frame_type(&opened[1]), MESSAGE_TYPE_NEW_MINING_JOB);
    let mut job_payload = payload(&opened[1]);
    let job = NewMiningJob::from_bytes(&mut job_payload).unwrap();
    let mut prev_hash_payload = payload(&opened[2]);
    let prev_hash = SetNewPrevHash::from_bytes(&mut prev_hash_payload).unwrap();
    let header = Header {
        version: Version::from_consensus(job.version as i32),
        prev_blockhash: BlockHash::from_byte_array(*prev_hash.prev_hash.as_array()),
        merkle_root: TxMerkleNode::from_byte_array(*job.merkle_root.as_array()),
        time: prev_hash.ntime_start,
        bits: CompactTarget::from_consensus(prev_hash.nbits),
        nonce: 3,
    };

    let mut submit = payload(
        &encode_message(
            SubmitSharesStandard {
                channel_id,
                sequence_number: 1,
                job_id: job.job_id,
                nonce: 3,
                ntime: prev_hash.ntime_start,
                version: job.version,
            },
            MESSAGE_TYPE_SUBMIT_SHARES_STANDARD,
        )
        .unwrap(),
    );
    let accepted = channels
        .handle(MESSAGE_TYPE_SUBMIT_SHARES_STANDARD, &mut submit, None)
        .await
        .unwrap();
    assert_eq!(frame_type(&accepted[0]), MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS);
    let emission = emissions_rx.try_recv().unwrap();
    assert_eq!(emission.header, header);
    // The root the device was given is the one the share's own coinbase has.
    assert_eq!(
        compute_merkle_root_from_branches(
            emission.bitcoin_coinbase.compute_txid(),
            &emission.template_merkle_branches,
        ),
        header.merkle_root
    );
}

#[tokio::test]
async fn a_share_below_the_channel_target_keeps_the_block_submission_policy() {
    let mut template: BlockTemplate = serde_json::from_str(include_str!(
        "../../../../../p2poolv2_tests/test_data/gbt/regtest/ckpool/one-txn/gbt.json"
    ))
    .unwrap();
    // A network target easier than almost every hash, so the share is a block.
    template.bits = "2100ffff".to_string();
    let payout_key: CompressedPublicKey =
        "020202020202020202020202020202020202020202020202020202020202020202"
            .parse()
            .unwrap();
    let prepared = Arc::new(
        PreparedNotifyParamsBuilder::new(
            Arc::new(template.clone()),
            vec![OutputPair {
                address: Address::p2wpkh(&payout_key, Network::Signet).into(),
                amount: Amount::from_sat(template.coinbasevalue),
            }],
            b"P2Poolv2",
            true,
        )
        .bits(CompactTarget::from_consensus(EASY_POOL_BITS))
        .build()
        .unwrap(),
    );
    let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
    mock_submit_block_with_any_body(&mock_server).await;
    let (emissions_tx, mut emissions_rx) = mpsc::channel(10);
    let stats_dir = tempfile::tempdir().unwrap();
    let metrics_handle = metrics::start_metrics(stats_dir.path().to_str().unwrap().to_string())
        .await
        .unwrap();
    let (chain_store_handle, _store_dir) = setup_test_chain_store_handle(true).await;
    let ctx = StratumContext {
        found_block_submitter: FoundBlockSubmitter::single_attempt(),
        tracker_handle: start_tracker_actor(),
        bitcoindrpc_client: BitcoindRpcClient::new(
            &bitcoinrpc_config.url,
            &bitcoinrpc_config.username,
            &bitcoinrpc_config.password,
        )
        .unwrap(),
        // A channel target far harder than the test share.
        start_difficulty: 1_000_000_000_000,
        minimum_difficulty: 1,
        maximum_difficulty: None,
        ignore_difficulty: false,
        validate_addresses: true,
        emissions_tx,
        // P2Poolv2 mode never queues a Hydrapool PPLNS share.
        pplns_shares_tx: mpsc::channel(10).0,
        network: Network::Signet,
        metrics: metrics_handle,
        chain_store_handle,
        mode: PoolMode::P2poolv2,
        miner_address: Some(make_test_share_address(1, Network::Signet)),
        share_chain: Chain::Bitcoin,
        bch_share_network: None,
        cash_share: None,
        template_refresh_tx: None,
        merge_mining_logs: None,
        weak_share_tx: None,
        longer_jobs_budget: Arc::new(Mutex::new(LongerJobsBudget::default())),
    };
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let mut open = payload(
        &encode_message(
            OpenStandardMiningChannel {
                request_id: 1,
                user_identity: USERNAME.try_into().unwrap(),
                nominal_hash_rate: 1.0,
                max_target: U256::new(&[0xff; 32]).unwrap(),
            },
            MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL,
        )
        .unwrap(),
    );
    let opened = channels
        .handle(
            MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL,
            &mut open,
            Some(Arc::clone(&prepared)),
        )
        .await
        .unwrap();
    let mut success_payload = payload(&opened[0]);
    let channel_id = OpenStandardMiningChannelSuccess::from_bytes(&mut success_payload)
        .unwrap()
        .channel_id;
    let mut job_payload = payload(&opened[1]);
    let job = NewMiningJob::from_bytes(&mut job_payload).unwrap();
    let mut prev_hash_payload = payload(&opened[2]);
    let prev_hash = SetNewPrevHash::from_bytes(&mut prev_hash_payload).unwrap();

    let mut submit = payload(
        &encode_message(
            SubmitSharesStandard {
                channel_id,
                sequence_number: 1,
                job_id: job.job_id,
                nonce: 0,
                ntime: prev_hash.ntime_start,
                version: job.version,
            },
            MESSAGE_TYPE_SUBMIT_SHARES_STANDARD,
        )
        .unwrap(),
    );
    let mut repeat = submit.clone();
    let response = channels
        .handle(MESSAGE_TYPE_SUBMIT_SHARES_STANDARD, &mut submit, None)
        .await
        .unwrap();
    let mut error_payload = payload(&response[0]);
    let error = SubmitSharesError::from_bytes(&mut error_payload).unwrap();
    assert_eq!(error.error_code.as_utf8_or_hex(), "difficulty-too-low");
    let requests = mock_server.received_requests().await.unwrap();
    assert_eq!(requests.len(), usize::from(!cfg!(feature = "sim")));
    if let Some(request) = requests.first() {
        assert!(String::from_utf8_lossy(&request.body).contains("submitblock"));
    }
    assert!(emissions_rx.try_recv().is_ok());

    // It was worth a share, so it is remembered and refused the second time.
    let repeated = channels
        .handle(MESSAGE_TYPE_SUBMIT_SHARES_STANDARD, &mut repeat, None)
        .await
        .unwrap();
    let mut repeated_payload = payload(&repeated[0]);
    let repeated_error = SubmitSharesError::from_bytes(&mut repeated_payload).unwrap();
    assert_eq!(
        repeated_error.error_code.as_utf8_or_hex(),
        "duplicate-share"
    );
    assert!(emissions_rx.try_recv().is_err());
}

/// Hydrapool stores an SV2 share for PPLNS at the job's channel
/// difficulty when its hash meets the channel target, as SV1 does with
/// the session difficulty, and never emits it to the share chain.
#[tokio::test]
async fn a_hydrapool_share_meeting_the_channel_target_is_queued_at_the_job_difficulty() {
    let template: BlockTemplate = serde_json::from_str(include_str!(
        "../../../../../p2poolv2_tests/test_data/gbt/regtest/ckpool/one-txn/gbt.json"
    ))
    .unwrap();
    let payout_key: CompressedPublicKey =
        "020202020202020202020202020202020202020202020202020202020202020202"
            .parse()
            .unwrap();
    let prepared = Arc::new(
        PreparedNotifyParamsBuilder::new(
            Arc::new(template.clone()),
            vec![OutputPair {
                address: Address::p2wpkh(&payout_key, Network::Signet).into(),
                amount: Amount::from_sat(template.coinbasevalue),
            }],
            b"P2Poolv2",
            true,
        )
        .build()
        .unwrap(),
    );
    let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
    mock_submit_block_with_any_body(&mock_server).await;
    let (emissions_tx, mut emissions_rx) = mpsc::channel(10);
    let (pplns_shares_tx, mut pplns_shares_rx) = mpsc::channel(10);
    let stats_dir = tempfile::tempdir().unwrap();
    let metrics_handle = metrics::start_metrics(stats_dir.path().to_str().unwrap().to_string())
        .await
        .unwrap();
    let (chain_store_handle, _store_dir) = setup_test_chain_store_handle(true).await;
    let ctx = StratumContext {
        found_block_submitter: FoundBlockSubmitter::single_attempt(),
        tracker_handle: start_tracker_actor(),
        bitcoindrpc_client: BitcoindRpcClient::new(
            &bitcoinrpc_config.url,
            &bitcoinrpc_config.username,
            &bitcoinrpc_config.password,
        )
        .unwrap(),
        start_difficulty: 7,
        minimum_difficulty: 1,
        maximum_difficulty: None,
        ignore_difficulty: false,
        validate_addresses: true,
        emissions_tx,
        pplns_shares_tx,
        network: Network::Signet,
        metrics: metrics_handle,
        chain_store_handle,
        mode: PoolMode::Hydrapool,
        miner_address: None,
        share_chain: Chain::Bitcoin,
        bch_share_network: None,
        cash_share: None,
        template_refresh_tx: None,
        merge_mining_logs: None,
        weak_share_tx: None,
        longer_jobs_budget: Arc::new(Mutex::new(LongerJobsBudget::default())),
    };
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let mut open = payload(
        &encode_message(
            OpenStandardMiningChannel {
                request_id: 1,
                user_identity: USERNAME.try_into().unwrap(),
                // No declared rate, so the channel starts at the node's
                // start difficulty.
                nominal_hash_rate: 0.0,
                max_target: U256::new(&[0xff; 32]).unwrap(),
            },
            MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL,
        )
        .unwrap(),
    );
    let opened = channels
        .handle(
            MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL,
            &mut open,
            Some(Arc::clone(&prepared)),
        )
        .await
        .unwrap();
    let mut success_payload = payload(&opened[0]);
    let channel_id = OpenStandardMiningChannelSuccess::from_bytes(&mut success_payload)
        .unwrap()
        .channel_id;
    let mut job_payload = payload(&opened[1]);
    let job = NewMiningJob::from_bytes(&mut job_payload).unwrap();
    let mut prev_hash_payload = payload(&opened[2]);
    let prev_hash = SetNewPrevHash::from_bytes(&mut prev_hash_payload).unwrap();
    // Any hash meets the job's target (all ones, easier than
    // `Target::MAX`, which is difficulty 1); its credit stays difficulty 7.
    channels
        .channels
        .get_mut(&channel_id)
        .unwrap()
        .jobs
        .get_mut(&job.job_id)
        .unwrap()
        .target = Target::from_le_bytes([0xff; 32]);

    let mut submit = payload(
        &encode_message(
            SubmitSharesStandard {
                channel_id,
                sequence_number: 1,
                job_id: job.job_id,
                nonce: 0,
                ntime: prev_hash.ntime_start,
                version: job.version,
            },
            MESSAGE_TYPE_SUBMIT_SHARES_STANDARD,
        )
        .unwrap(),
    );
    let response = channels
        .handle(MESSAGE_TYPE_SUBMIT_SHARES_STANDARD, &mut submit, None)
        .await
        .unwrap();
    assert_eq!(frame_type(&response[0]), MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS);
    let share = pplns_shares_rx.try_recv().unwrap();
    assert_eq!(share.difficulty, 7);
    assert_eq!(
        share.btcaddress.as_deref(),
        Some("tb1q3udk7r26qs32ltf9nmqrjaaa7tr55qmkk30q5d")
    );
    assert!(emissions_rx.try_recv().is_err());
}

/// A Hydrapool SV2 share whose hash misses the channel target is not
/// stored, even though it would be credited at the channel difficulty.
#[tokio::test]
async fn a_hydrapool_share_below_the_channel_target_is_not_queued() {
    let mut template: BlockTemplate = serde_json::from_str(include_str!(
        "../../../../../p2poolv2_tests/test_data/gbt/regtest/ckpool/one-txn/gbt.json"
    ))
    .unwrap();
    // A network target no test hash meets: on regtest's own, every second
    // submission is a block.
    template.bits = "1d00ffff".to_string();
    let payout_key: CompressedPublicKey =
        "020202020202020202020202020202020202020202020202020202020202020202"
            .parse()
            .unwrap();
    let prepared = Arc::new(
        PreparedNotifyParamsBuilder::new(
            Arc::new(template.clone()),
            vec![OutputPair {
                address: Address::p2wpkh(&payout_key, Network::Signet).into(),
                amount: Amount::from_sat(template.coinbasevalue),
            }],
            b"P2Poolv2",
            true,
        )
        .build()
        .unwrap(),
    );
    let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
    mock_submit_block_with_any_body(&mock_server).await;
    let (emissions_tx, mut emissions_rx) = mpsc::channel(10);
    let (pplns_shares_tx, mut pplns_shares_rx) = mpsc::channel(10);
    let stats_dir = tempfile::tempdir().unwrap();
    let metrics_handle = metrics::start_metrics(stats_dir.path().to_str().unwrap().to_string())
        .await
        .unwrap();
    let (chain_store_handle, _store_dir) = setup_test_chain_store_handle(true).await;
    let ctx = StratumContext {
        found_block_submitter: FoundBlockSubmitter::single_attempt(),
        tracker_handle: start_tracker_actor(),
        bitcoindrpc_client: BitcoindRpcClient::new(
            &bitcoinrpc_config.url,
            &bitcoinrpc_config.username,
            &bitcoinrpc_config.password,
        )
        .unwrap(),
        // A channel target far harder than the test share.
        start_difficulty: 1_000_000_000_000,
        minimum_difficulty: 1,
        maximum_difficulty: None,
        ignore_difficulty: false,
        validate_addresses: true,
        emissions_tx,
        pplns_shares_tx,
        network: Network::Signet,
        metrics: metrics_handle,
        chain_store_handle,
        mode: PoolMode::Hydrapool,
        miner_address: None,
        share_chain: Chain::Bitcoin,
        bch_share_network: None,
        cash_share: None,
        template_refresh_tx: None,
        merge_mining_logs: None,
        weak_share_tx: None,
        longer_jobs_budget: Arc::new(Mutex::new(LongerJobsBudget::default())),
    };
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let mut open = payload(
        &encode_message(
            OpenStandardMiningChannel {
                request_id: 1,
                user_identity: USERNAME.try_into().unwrap(),
                nominal_hash_rate: 1.0,
                max_target: U256::new(&[0xff; 32]).unwrap(),
            },
            MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL,
        )
        .unwrap(),
    );
    let opened = channels
        .handle(
            MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL,
            &mut open,
            Some(Arc::clone(&prepared)),
        )
        .await
        .unwrap();
    let mut success_payload = payload(&opened[0]);
    let channel_id = OpenStandardMiningChannelSuccess::from_bytes(&mut success_payload)
        .unwrap()
        .channel_id;
    let mut job_payload = payload(&opened[1]);
    let job = NewMiningJob::from_bytes(&mut job_payload).unwrap();
    let mut prev_hash_payload = payload(&opened[2]);
    let prev_hash = SetNewPrevHash::from_bytes(&mut prev_hash_payload).unwrap();

    let mut submit = payload(
        &encode_message(
            SubmitSharesStandard {
                channel_id,
                sequence_number: 1,
                job_id: job.job_id,
                nonce: 0,
                ntime: prev_hash.ntime_start,
                version: job.version,
            },
            MESSAGE_TYPE_SUBMIT_SHARES_STANDARD,
        )
        .unwrap(),
    );
    let response = channels
        .handle(MESSAGE_TYPE_SUBMIT_SHARES_STANDARD, &mut submit, None)
        .await
        .unwrap();
    let mut error_payload = payload(&response[0]);
    let error = SubmitSharesError::from_bytes(&mut error_payload).unwrap();
    assert_eq!(error.error_code.as_utf8_or_hex(), "difficulty-too-low");
    assert!(pplns_shares_rx.try_recv().is_err());
    assert!(emissions_rx.try_recv().is_err());
    // Worth nothing, so not kept for the duplicate check either.
    assert_eq!(channels.ctx.tracker_handle.remembered_hashes(), 0);
}

#[tokio::test]
async fn a_connection_cannot_open_more_than_the_channel_cap() {
    let (emissions_tx, _emissions_rx) = mpsc::channel(10);
    let stats_dir = tempfile::tempdir().unwrap();
    let metrics_handle = metrics::start_metrics(stats_dir.path().to_str().unwrap().to_string())
        .await
        .unwrap();
    let (chain_store_handle, _store_dir) = setup_test_chain_store_handle(true).await;
    let ctx = StratumContext {
        found_block_submitter: FoundBlockSubmitter::single_attempt(),
        tracker_handle: start_tracker_actor(),
        bitcoindrpc_client: BitcoindRpcClient::new("http://127.0.0.1:1", "user", "pass").unwrap(),
        start_difficulty: 1,
        minimum_difficulty: 1,
        maximum_difficulty: None,
        ignore_difficulty: true,
        validate_addresses: true,
        emissions_tx,
        // P2Poolv2 mode never queues a Hydrapool PPLNS share.
        pplns_shares_tx: mpsc::channel(10).0,
        network: Network::Signet,
        metrics: metrics_handle,
        chain_store_handle,
        mode: PoolMode::P2poolv2,
        miner_address: Some(make_test_share_address(1, Network::Signet)),
        share_chain: Chain::Bitcoin,
        bch_share_network: None,
        cash_share: None,
        template_refresh_tx: None,
        merge_mining_logs: None,
        weak_share_tx: None,
        longer_jobs_budget: Arc::new(Mutex::new(LongerJobsBudget::default())),
    };
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let open = encode_message(
        OpenExtendedMiningChannel {
            request_id: 1,
            user_identity: USERNAME.try_into().unwrap(),
            nominal_hash_rate: 1.0,
            max_target: U256::new(&[0xff; 32]).unwrap(),
            min_extranonce_size: 8,
        },
        MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
    )
    .unwrap();
    for _ in 0..MAX_CHANNELS_PER_CONNECTION {
        let mut request = payload(&open);
        let opened = channels
            .handle(
                MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
                &mut request,
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            frame_type(&opened[0]),
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS
        );
    }
    let mut one_more = payload(&open);
    let refused = channels
        .handle(
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
            &mut one_more,
            None,
        )
        .await
        .unwrap();
    let mut refused_payload = payload(&refused[0]);
    let refusal = OpenMiningChannelError::from_bytes(&mut refused_payload).unwrap();
    assert_eq!(
        refusal.error_code.as_utf8_or_hex(),
        ERROR_CODE_OPEN_MINING_CHANNEL_CHANNEL_CAPACITY_EXHAUSTED
    );
}

#[tokio::test]
async fn channels_are_refused_without_a_share_address_or_a_valid_identity() {
    let (emissions_tx, _emissions_rx) = mpsc::channel(10);
    let stats_dir = tempfile::tempdir().unwrap();
    let metrics_handle = metrics::start_metrics(stats_dir.path().to_str().unwrap().to_string())
        .await
        .unwrap();
    let (chain_store_handle, _store_dir) = setup_test_chain_store_handle(true).await;
    let ctx = StratumContext {
        found_block_submitter: FoundBlockSubmitter::single_attempt(),
        tracker_handle: start_tracker_actor(),
        bitcoindrpc_client: BitcoindRpcClient::new("http://127.0.0.1:1", "user", "pass").unwrap(),
        start_difficulty: 1,
        minimum_difficulty: 1,
        maximum_difficulty: None,
        ignore_difficulty: true,
        validate_addresses: true,
        emissions_tx,
        // P2Poolv2 mode never queues a Hydrapool PPLNS share.
        pplns_shares_tx: mpsc::channel(10).0,
        network: Network::Signet,
        metrics: metrics_handle,
        chain_store_handle,
        mode: PoolMode::P2poolv2,
        miner_address: None,
        share_chain: Chain::Bitcoin,
        bch_share_network: None,
        cash_share: None,
        template_refresh_tx: None,
        merge_mining_logs: None,
        weak_share_tx: None,
        longer_jobs_budget: Arc::new(Mutex::new(LongerJobsBudget::default())),
    };
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);

    let mut without_owner = payload(
        &encode_message(
            OpenExtendedMiningChannel {
                request_id: 1,
                user_identity: USERNAME.try_into().unwrap(),
                nominal_hash_rate: 1.0,
                max_target: U256::new(&[0xff; 32]).unwrap(),
                min_extranonce_size: 8,
            },
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
        )
        .unwrap(),
    );
    let refused = channels
        .handle(
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
            &mut without_owner,
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        frame_type(&refused[0]),
        MESSAGE_TYPE_OPEN_MINING_CHANNEL_ERROR
    );
    let mut refused_payload = payload(&refused[0]);
    let refusal = OpenMiningChannelError::from_bytes(&mut refused_payload).unwrap();
    assert_eq!(
        refusal.error_code.as_utf8_or_hex(),
        "share-address-required"
    );

    let mut bad_identity = payload(
        &encode_message(
            OpenExtendedMiningChannel {
                request_id: 2,
                user_identity: "not-an-address".try_into().unwrap(),
                nominal_hash_rate: 1.0,
                max_target: U256::new(&[0xff; 32]).unwrap(),
                min_extranonce_size: 8,
            },
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
        )
        .unwrap(),
    );
    let refused_identity = channels
        .handle(
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
            &mut bad_identity,
            None,
        )
        .await
        .unwrap();
    let mut identity_payload = payload(&refused_identity[0]);
    let identity_refusal = OpenMiningChannelError::from_bytes(&mut identity_payload).unwrap();
    assert_eq!(
        identity_refusal.error_code.as_utf8_or_hex(),
        "invalid-user-identity"
    );

    let mut too_much_extranonce = payload(
        &encode_message(
            OpenExtendedMiningChannel {
                request_id: 3,
                user_identity: USERNAME.try_into().unwrap(),
                nominal_hash_rate: 1.0,
                max_target: U256::new(&[0xff; 32]).unwrap(),
                min_extranonce_size: 16,
            },
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
        )
        .unwrap(),
    );
    let refused_size = channels
        .handle(
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
            &mut too_much_extranonce,
            None,
        )
        .await
        .unwrap();
    let mut size_payload = payload(&refused_size[0]);
    let size_refusal = OpenMiningChannelError::from_bytes(&mut size_payload).unwrap();
    assert_eq!(
        size_refusal.error_code.as_utf8_or_hex(),
        "min-extranonce-size-too-large"
    );
}

#[test]
fn user_identity_splits_into_username_and_sv1_options() {
    assert_eq!(split_user_identity(USERNAME), (USERNAME, None));
    assert_eq!(
        split_user_identity("address.rig1,p2p=share"),
        ("address.rig1", Some("p2p=share"))
    );
    assert_eq!(
        split_user_identity("address.rig1 p2p=share;d=5"),
        ("address.rig1", Some("p2p=share;d=5"))
    );
}

#[test]
fn a_channel_starts_at_the_difficulty_its_declared_rate_settles_on() {
    // Nothing usable declared: the node's start difficulty.
    assert_eq!(initial_difficulty(0.0, 1_000, 1, None), 1_000);
    assert_eq!(initial_difficulty(f32::NAN, 1_000, 1, None), 1_000);
    assert_eq!(initial_difficulty(-5.0, 1_000, 1, None), 1_000);
    // A 4 TH/s ASIC settles near 3,104.
    assert_eq!(initial_difficulty(4.0e12, 1_000, 1, None), 3_104);
    // A 20 MH/s CPU miner is held at the node's minimum.
    assert_eq!(initial_difficulty(2.0e7, 1_000, 1, None), 1);
    // And the node's maximum caps a huge declaration.
    assert_eq!(initial_difficulty(1.0e18, 1_000, 1, Some(50_000)), 50_000);
}

#[test]
fn a_worker_name_with_a_space_stays_in_the_username() {
    assert_eq!(
        split_user_identity("address.my rig"),
        ("address.my rig", None)
    );
    assert_eq!(
        split_user_identity("address.my rig,p2p=share"),
        ("address.my rig", Some("p2p=share"))
    );
}

#[tokio::test]
async fn a_bitcoin_channel_takes_its_share_address_from_p2p() {
    let (emissions_tx, _emissions_rx) = mpsc::channel(10);
    let stats_dir = tempfile::tempdir().unwrap();
    let metrics_handle = metrics::start_metrics(stats_dir.path().to_str().unwrap().to_string())
        .await
        .unwrap();
    let (chain_store_handle, _store_dir) = setup_test_chain_store_handle(true).await;
    let ctx = StratumContext {
        found_block_submitter: FoundBlockSubmitter::single_attempt(),
        tracker_handle: start_tracker_actor(),
        bitcoindrpc_client: BitcoindRpcClient::new("http://127.0.0.1:1", "user", "pass").unwrap(),
        start_difficulty: 1,
        minimum_difficulty: 1,
        maximum_difficulty: None,
        ignore_difficulty: true,
        validate_addresses: true,
        emissions_tx,
        // P2Poolv2 mode never queues a Hydrapool PPLNS share.
        pplns_shares_tx: mpsc::channel(10).0,
        network: Network::Signet,
        metrics: metrics_handle,
        chain_store_handle,
        mode: PoolMode::P2poolv2,
        miner_address: None,
        share_chain: Chain::Bitcoin,
        bch_share_network: None,
        cash_share: None,
        template_refresh_tx: None,
        merge_mining_logs: None,
        weak_share_tx: None,
        longer_jobs_budget: Arc::new(Mutex::new(LongerJobsBudget::default())),
    };
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let share_address = make_test_share_address(2, Network::Signet);
    let identity = format!("{USERNAME},p2p={share_address}");

    let mut open = payload(
        &encode_message(
            OpenExtendedMiningChannel {
                request_id: 1,
                user_identity: identity.as_str().try_into().unwrap(),
                nominal_hash_rate: 1.0,
                max_target: U256::new(&[0xff; 32]).unwrap(),
                min_extranonce_size: 8,
            },
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
        )
        .unwrap(),
    );
    let opened = channels
        .handle(MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL, &mut open, None)
        .await
        .unwrap();

    assert_eq!(
        frame_type(&opened[0]),
        MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS
    );
    let session = &channels.channels[&1].session;
    assert_eq!(
        session.share_owner,
        Some(ShareOwner::Taproot(share_address.witness_program()))
    );
    assert_eq!(session.username.as_deref(), Some(USERNAME));
}

#[tokio::test]
async fn a_channel_naming_another_share_address_than_the_node_is_refused() {
    let (emissions_tx, _emissions_rx) = mpsc::channel(10);
    let stats_dir = tempfile::tempdir().unwrap();
    let metrics_handle = metrics::start_metrics(stats_dir.path().to_str().unwrap().to_string())
        .await
        .unwrap();
    let (chain_store_handle, _store_dir) = setup_test_chain_store_handle(true).await;
    let ctx = StratumContext {
        found_block_submitter: FoundBlockSubmitter::single_attempt(),
        tracker_handle: start_tracker_actor(),
        bitcoindrpc_client: BitcoindRpcClient::new("http://127.0.0.1:1", "user", "pass").unwrap(),
        start_difficulty: 1,
        minimum_difficulty: 1,
        maximum_difficulty: None,
        ignore_difficulty: true,
        validate_addresses: true,
        emissions_tx,
        // P2Poolv2 mode never queues a Hydrapool PPLNS share.
        pplns_shares_tx: mpsc::channel(10).0,
        network: Network::Signet,
        metrics: metrics_handle,
        chain_store_handle,
        mode: PoolMode::P2poolv2,
        miner_address: Some(make_test_share_address(1, Network::Signet)),
        share_chain: Chain::Bitcoin,
        bch_share_network: None,
        cash_share: None,
        template_refresh_tx: None,
        merge_mining_logs: None,
        weak_share_tx: None,
        longer_jobs_budget: Arc::new(Mutex::new(LongerJobsBudget::default())),
    };
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let identity = format!(
        "{USERNAME},p2p={}",
        make_test_share_address(2, Network::Signet)
    );

    let mut open = payload(
        &encode_message(
            OpenExtendedMiningChannel {
                request_id: 1,
                user_identity: identity.as_str().try_into().unwrap(),
                nominal_hash_rate: 1.0,
                max_target: U256::new(&[0xff; 32]).unwrap(),
                min_extranonce_size: 8,
            },
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
        )
        .unwrap(),
    );
    let refused = channels
        .handle(MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL, &mut open, None)
        .await
        .unwrap();

    let mut refused_payload = payload(&refused[0]);
    let refusal = OpenMiningChannelError::from_bytes(&mut refused_payload).unwrap();
    assert_eq!(refusal.error_code.as_utf8_or_hex(), "invalid-share-address");
    assert!(channels.channels.is_empty());
}

#[tokio::test]
async fn a_bitcoin_cash_channel_takes_its_share_hash_from_p2p() {
    let (emissions_tx, _emissions_rx) = mpsc::channel(10);
    let stats_dir = tempfile::tempdir().unwrap();
    let metrics_handle = metrics::start_metrics(stats_dir.path().to_str().unwrap().to_string())
        .await
        .unwrap();
    let (chain_store_handle, _store_dir) = setup_test_chain_store_handle(true).await;
    let ctx = StratumContext {
        found_block_submitter: FoundBlockSubmitter::single_attempt(),
        tracker_handle: start_tracker_actor(),
        bitcoindrpc_client: BitcoindRpcClient::new("http://127.0.0.1:1", "user", "pass").unwrap(),
        start_difficulty: 1,
        minimum_difficulty: 1,
        maximum_difficulty: None,
        ignore_difficulty: true,
        validate_addresses: true,
        emissions_tx,
        // P2Poolv2 mode never queues a Hydrapool PPLNS share.
        pplns_shares_tx: mpsc::channel(10).0,
        network: Network::Regtest,
        metrics: metrics_handle,
        chain_store_handle,
        mode: PoolMode::P2poolv2,
        miner_address: None,
        share_chain: Chain::BitcoinCash,
        bch_share_network: Some(BchShareNetwork::Regtest),
        cash_share: None,
        template_refresh_tx: None,
        merge_mining_logs: None,
        weak_share_tx: None,
        longer_jobs_budget: Arc::new(Mutex::new(LongerJobsBudget::default())),
    };
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let share_address = BchShareAddress::new(BchShareNetwork::Regtest, [0x22; 20]).encode();
    let identity =
        format!("bchreg:qzh5k63rhy4jg6jtyssmzddju5kkng4jzu8ktcypfm.rig1,p2p={share_address}");

    let mut open = payload(
        &encode_message(
            OpenStandardMiningChannel {
                request_id: 1,
                user_identity: identity.as_str().try_into().unwrap(),
                nominal_hash_rate: 1.0,
                max_target: U256::new(&[0xff; 32]).unwrap(),
            },
            MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL,
        )
        .unwrap(),
    );
    let opened = channels
        .handle(MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL, &mut open, None)
        .await
        .unwrap();

    assert_eq!(
        frame_type(&opened[0]),
        MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL_SUCCESS
    );
    assert_eq!(
        channels.channels[&1].session.share_owner,
        Some(ShareOwner::CashP2pkh([0x22; 20]))
    );
}

#[tokio::test]
async fn a_bitcoin_cash_channel_opens_through_a_translator_worker_suffix() {
    let (emissions_tx, _emissions_rx) = mpsc::channel(10);
    let stats_dir = tempfile::tempdir().unwrap();
    let metrics_handle = metrics::start_metrics(stats_dir.path().to_str().unwrap().to_string())
        .await
        .unwrap();
    let (chain_store_handle, _store_dir) = setup_test_chain_store_handle(true).await;
    let ctx = StratumContext {
        found_block_submitter: FoundBlockSubmitter::single_attempt(),
        tracker_handle: start_tracker_actor(),
        bitcoindrpc_client: BitcoindRpcClient::new("http://127.0.0.1:1", "user", "pass").unwrap(),
        start_difficulty: 1,
        minimum_difficulty: 1,
        maximum_difficulty: None,
        ignore_difficulty: true,
        validate_addresses: true,
        emissions_tx,
        // P2Poolv2 mode never queues a Hydrapool PPLNS share.
        pplns_shares_tx: mpsc::channel(10).0,
        network: Network::Regtest,
        metrics: metrics_handle,
        chain_store_handle,
        mode: PoolMode::P2poolv2,
        miner_address: None,
        share_chain: Chain::BitcoinCash,
        bch_share_network: Some(BchShareNetwork::Regtest),
        cash_share: None,
        template_refresh_tx: None,
        merge_mining_logs: None,
        weak_share_tx: None,
        longer_jobs_budget: Arc::new(Mutex::new(LongerJobsBudget::default())),
    };
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let share_address = BchShareAddress::new(BchShareNetwork::Regtest, [0x22; 20]).encode();
    // What the Stratum V2 reference translator sends for an SV1 device:
    // the configured identity with `.<downstream worker>` appended.
    let identity = format!(
        "bchreg:qzh5k63rhy4jg6jtyssmzddju5kkng4jzu8ktcypfm.rig1,p2p={share_address}.miner1"
    );

    let mut open = payload(
        &encode_message(
            OpenStandardMiningChannel {
                request_id: 1,
                user_identity: identity.as_str().try_into().unwrap(),
                nominal_hash_rate: 1.0,
                max_target: U256::new(&[0xff; 32]).unwrap(),
            },
            MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL,
        )
        .unwrap(),
    );
    let opened = channels
        .handle(MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL, &mut open, None)
        .await
        .unwrap();

    assert_eq!(
        frame_type(&opened[0]),
        MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL_SUCCESS
    );
    assert_eq!(
        channels.channels[&1].session.share_owner,
        Some(ShareOwner::CashP2pkh([0x22; 20]))
    );
}

#[tokio::test]
async fn a_bitcoin_cash_channel_with_a_taproot_share_address_is_refused() {
    let (emissions_tx, _emissions_rx) = mpsc::channel(10);
    let stats_dir = tempfile::tempdir().unwrap();
    let metrics_handle = metrics::start_metrics(stats_dir.path().to_str().unwrap().to_string())
        .await
        .unwrap();
    let (chain_store_handle, _store_dir) = setup_test_chain_store_handle(true).await;
    let ctx = StratumContext {
        found_block_submitter: FoundBlockSubmitter::single_attempt(),
        tracker_handle: start_tracker_actor(),
        bitcoindrpc_client: BitcoindRpcClient::new("http://127.0.0.1:1", "user", "pass").unwrap(),
        start_difficulty: 1,
        minimum_difficulty: 1,
        maximum_difficulty: None,
        ignore_difficulty: true,
        validate_addresses: true,
        emissions_tx,
        // P2Poolv2 mode never queues a Hydrapool PPLNS share.
        pplns_shares_tx: mpsc::channel(10).0,
        network: Network::Regtest,
        metrics: metrics_handle,
        chain_store_handle,
        mode: PoolMode::P2poolv2,
        miner_address: None,
        share_chain: Chain::BitcoinCash,
        bch_share_network: Some(BchShareNetwork::Regtest),
        cash_share: None,
        template_refresh_tx: None,
        merge_mining_logs: None,
        weak_share_tx: None,
        longer_jobs_budget: Arc::new(Mutex::new(LongerJobsBudget::default())),
    };
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let identity = format!(
        "bchreg:qzh5k63rhy4jg6jtyssmzddju5kkng4jzu8ktcypfm.rig1,p2p={}",
        make_test_share_address(2, Network::Regtest)
    );

    let mut open = payload(
        &encode_message(
            OpenStandardMiningChannel {
                request_id: 1,
                user_identity: identity.as_str().try_into().unwrap(),
                nominal_hash_rate: 1.0,
                max_target: U256::new(&[0xff; 32]).unwrap(),
            },
            MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL,
        )
        .unwrap(),
    );
    let refused = channels
        .handle(MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL, &mut open, None)
        .await
        .unwrap();

    let mut refused_payload = payload(&refused[0]);
    let refusal = OpenMiningChannelError::from_bytes(&mut refused_payload).unwrap();
    assert_eq!(refusal.error_code.as_utf8_or_hex(), "invalid-share-address");
}

/// With `p2p=self` the key that the payout address pays owns the channel's
/// shares. A payout address without a key is refused.
#[tokio::test]
async fn a_bitcoin_cash_channel_takes_its_share_hash_from_the_payout_address_on_request() {
    let (mut ctx, _emissions, _directories) = test_bch_stratum_context("http://127.0.0.1:1").await;
    ctx.cash_share = None;
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let script_hash = encode_cashaddr("bchreg", CashAddrType::PayToScriptHash, &[0x55; 20]);
    let mut open_with_key = open_extended_request(&format!("{}.rig1,p2p=self", bch_identity()));
    let mut open_without_key = open_extended_request(&format!("{script_hash}.rig1,p2p=self"));

    let opened = channels
        .handle(
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
            &mut open_with_key,
            None,
        )
        .await
        .unwrap();
    let refused = channels
        .handle(
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
            &mut open_without_key,
            None,
        )
        .await
        .unwrap();

    assert_eq!(
        frame_type(&opened[0]),
        MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS
    );
    assert_eq!(
        channels.channels[&1].session.share_owner,
        Some(ShareOwner::CashP2pkh([0x22; 20]))
    );
    let mut refused_payload = payload(&refused[0]);
    let refusal = OpenMiningChannelError::from_bytes(&mut refused_payload).unwrap();
    assert_eq!(refusal.error_code.as_utf8_or_hex(), "invalid-share-address");
}

#[tokio::test]
async fn update_channel_answers_with_a_target_capped_by_the_new_maximum() {
    let (emissions_tx, _emissions_rx) = mpsc::channel(10);
    let stats_dir = tempfile::tempdir().unwrap();
    let metrics_handle = metrics::start_metrics(stats_dir.path().to_str().unwrap().to_string())
        .await
        .unwrap();
    let (chain_store_handle, _store_dir) = setup_test_chain_store_handle(true).await;
    let ctx = StratumContext {
        found_block_submitter: FoundBlockSubmitter::single_attempt(),
        tracker_handle: start_tracker_actor(),
        bitcoindrpc_client: BitcoindRpcClient::new("http://127.0.0.1:1", "user", "pass").unwrap(),
        start_difficulty: 1,
        minimum_difficulty: 1,
        maximum_difficulty: None,
        ignore_difficulty: true,
        validate_addresses: true,
        emissions_tx,
        // P2Poolv2 mode never queues a Hydrapool PPLNS share.
        pplns_shares_tx: mpsc::channel(10).0,
        network: Network::Signet,
        metrics: metrics_handle,
        chain_store_handle,
        mode: PoolMode::P2poolv2,
        miner_address: Some(make_test_share_address(1, Network::Signet)),
        share_chain: Chain::Bitcoin,
        bch_share_network: None,
        cash_share: None,
        template_refresh_tx: None,
        merge_mining_logs: None,
        weak_share_tx: None,
        longer_jobs_budget: Arc::new(Mutex::new(LongerJobsBudget::default())),
    };
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let mut open = payload(
        &encode_message(
            OpenExtendedMiningChannel {
                request_id: 1,
                user_identity: USERNAME.try_into().unwrap(),
                nominal_hash_rate: 1.0,
                max_target: U256::new(&[0xff; 32]).unwrap(),
                min_extranonce_size: 8,
            },
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
        )
        .unwrap(),
    );
    channels
        .handle(MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL, &mut open, None)
        .await
        .unwrap();
    let mut lower_maximum = [0u8; 32];
    lower_maximum[..16].copy_from_slice(&[0xff; 16]);
    let mut update = payload(
        &encode_message(
            UpdateChannel {
                channel_id: 1,
                nominal_hash_rate: 1.0,
                max_target: U256::new(&lower_maximum).unwrap(),
            },
            MESSAGE_TYPE_UPDATE_CHANNEL,
        )
        .unwrap(),
    );
    let answered = channels
        .handle(MESSAGE_TYPE_UPDATE_CHANNEL, &mut update, None)
        .await
        .unwrap();

    assert_eq!(answered.len(), 1);
    assert_eq!(frame_type(&answered[0]), MESSAGE_TYPE_SET_TARGET);
    assert!(frame_has_channel_bit(&answered[0]));
    let mut set_target_payload = payload(&answered[0]);
    let set_target = SetTarget::from_bytes(&mut set_target_payload).unwrap();
    assert_eq!(set_target.channel_id, 1);
    assert_eq!(set_target.target.as_bytes(), &lower_maximum);
    let rejected = channels.update(1, &[0; 32]).unwrap();
    let mut rejected_payload = payload(&rejected[0]);
    let error = UpdateChannelError::from_bytes(&mut rejected_payload).unwrap();
    assert_eq!(
        error.error_code.as_utf8_or_hex(),
        ERROR_CODE_OPEN_MINING_CHANNEL_MAX_TARGET_OUT_OF_RANGE
    );
    assert_eq!(
        channels.channels[&1].max_target.to_le_bytes(),
        lower_maximum
    );
}

#[tokio::test]
async fn update_channel_for_an_unknown_channel_gets_an_error_reply() {
    let (emissions_tx, _emissions_rx) = mpsc::channel(10);
    let stats_dir = tempfile::tempdir().unwrap();
    let metrics_handle = metrics::start_metrics(stats_dir.path().to_str().unwrap().to_string())
        .await
        .unwrap();
    let (chain_store_handle, _store_dir) = setup_test_chain_store_handle(true).await;
    let ctx = StratumContext {
        found_block_submitter: FoundBlockSubmitter::single_attempt(),
        tracker_handle: start_tracker_actor(),
        bitcoindrpc_client: BitcoindRpcClient::new("http://127.0.0.1:1", "user", "pass").unwrap(),
        start_difficulty: 1,
        minimum_difficulty: 1,
        maximum_difficulty: None,
        ignore_difficulty: true,
        validate_addresses: true,
        emissions_tx,
        // P2Poolv2 mode never queues a Hydrapool PPLNS share.
        pplns_shares_tx: mpsc::channel(10).0,
        network: Network::Signet,
        metrics: metrics_handle,
        chain_store_handle,
        mode: PoolMode::P2poolv2,
        miner_address: Some(make_test_share_address(1, Network::Signet)),
        share_chain: Chain::Bitcoin,
        bch_share_network: None,
        cash_share: None,
        template_refresh_tx: None,
        merge_mining_logs: None,
        weak_share_tx: None,
        longer_jobs_budget: Arc::new(Mutex::new(LongerJobsBudget::default())),
    };
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let mut update = payload(
        &encode_message(
            UpdateChannel {
                channel_id: 7,
                nominal_hash_rate: 1.0,
                max_target: U256::new(&[0xff; 32]).unwrap(),
            },
            MESSAGE_TYPE_UPDATE_CHANNEL,
        )
        .unwrap(),
    );
    let answered = channels
        .handle(MESSAGE_TYPE_UPDATE_CHANNEL, &mut update, None)
        .await
        .unwrap();

    assert_eq!(frame_type(&answered[0]), MESSAGE_TYPE_UPDATE_CHANNEL_ERROR);
    let mut error_payload = payload(&answered[0]);
    let update_error = UpdateChannelError::from_bytes(&mut error_payload).unwrap();
    assert_eq!(
        update_error.error_code.as_utf8_or_hex(),
        "invalid-channel-id"
    );
}

#[tokio::test]
async fn close_channel_removes_the_channel() {
    let (emissions_tx, _emissions_rx) = mpsc::channel(10);
    let stats_dir = tempfile::tempdir().unwrap();
    let metrics_handle = metrics::start_metrics(stats_dir.path().to_str().unwrap().to_string())
        .await
        .unwrap();
    let (chain_store_handle, _store_dir) = setup_test_chain_store_handle(true).await;
    let ctx = StratumContext {
        found_block_submitter: FoundBlockSubmitter::single_attempt(),
        tracker_handle: start_tracker_actor(),
        bitcoindrpc_client: BitcoindRpcClient::new("http://127.0.0.1:1", "user", "pass").unwrap(),
        start_difficulty: 1,
        minimum_difficulty: 1,
        maximum_difficulty: None,
        ignore_difficulty: true,
        validate_addresses: true,
        emissions_tx,
        // P2Poolv2 mode never queues a Hydrapool PPLNS share.
        pplns_shares_tx: mpsc::channel(10).0,
        network: Network::Signet,
        metrics: metrics_handle,
        chain_store_handle,
        mode: PoolMode::P2poolv2,
        miner_address: Some(make_test_share_address(1, Network::Signet)),
        share_chain: Chain::Bitcoin,
        bch_share_network: None,
        cash_share: None,
        template_refresh_tx: None,
        merge_mining_logs: None,
        weak_share_tx: None,
        longer_jobs_budget: Arc::new(Mutex::new(LongerJobsBudget::default())),
    };
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let mut open = payload(
        &encode_message(
            OpenExtendedMiningChannel {
                request_id: 1,
                user_identity: USERNAME.try_into().unwrap(),
                nominal_hash_rate: 1.0,
                max_target: U256::new(&[0xff; 32]).unwrap(),
                min_extranonce_size: 8,
            },
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
        )
        .unwrap(),
    );
    channels
        .handle(MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL, &mut open, None)
        .await
        .unwrap();
    assert_eq!(channels.channels.len(), 1);
    channels
        .handle(MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL, &mut open, None)
        .await
        .unwrap();
    assert_eq!(channels.channels.len(), 2);
    let mut close = payload(
        &encode_message(
            CloseChannel {
                channel_id: 1,
                reason_code: "done".try_into().unwrap(),
            },
            MESSAGE_TYPE_CLOSE_CHANNEL,
        )
        .unwrap(),
    );
    let answered = channels
        .handle(MESSAGE_TYPE_CLOSE_CHANNEL, &mut close, None)
        .await
        .unwrap();

    assert!(answered.is_empty());
    assert_eq!(channels.channels.len(), 1);
    let (address, _) = USERNAME.split_once('.').unwrap();
    assert!(channels.ctx.metrics.get_metrics().await.users[address].workers["rig1"].active);
    channels.close_all().await;
    assert!(channels.channels.is_empty());
    assert!(!channels.ctx.metrics.get_metrics().await.users[address].workers["rig1"].active);
    channels.close_all().await;
}

/// An extended job carries at most 65,535 bytes of coinbase on each side of
/// the extranonce.
#[test]
fn an_extended_job_carries_a_coinbase_up_to_its_field_limit() {
    assert!(check_extended_job_fits(100, 65_535, false).is_ok());
    assert!(check_extended_job_fits(65_535, 100, false).is_ok());
}

/// A coinbase past the extended job's field limit is refused for the
/// channel with an error that names the limit, instead of being truncated.
#[test]
fn a_coinbase_past_the_extended_job_field_limit_is_refused() {
    let error = check_extended_job_fits(100, 65_536, false).unwrap_err();
    assert!(error.contains("65535"), "{error}");
    assert!(error.contains("standard channel"), "{error}");
    assert!(check_extended_job_fits(65_536, 100, false).is_err());
}

/// The identity of a Bitcoin Cash miner paid at a P2PKH address.
fn bch_identity() -> String {
    let payout = PayoutAddress::from(Address::p2pkh(
        bitcoin::PubkeyHash::from_byte_array([0x22; 20]),
        Network::Regtest,
    ));
    encode_payout_address(&payout, BchShareNetwork::Regtest).unwrap()
}

fn open_extended_request(identity: &str) -> Vec<u8> {
    binary_sv2::to_bytes(OpenExtendedMiningChannel {
        request_id: 1,
        user_identity: identity.try_into().unwrap(),
        nominal_hash_rate: 1.0e15,
        max_target: U256::new(&[0xff; 32]).unwrap(),
        min_extranonce_size: 8,
    })
    .unwrap()
}

/// 2,000 payees paid directly make a coinbase of about 68 KB, past the
/// 65,535 bytes an extended job carries after the extranonce: the extended
/// channel is refused with a clear error instead of a truncated job.
#[tokio::test]
async fn an_extended_channel_is_refused_when_the_coinbase_does_not_fit_its_job() {
    let (ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let prepared = test_bch_prepared_with_payee_count(2_000);
    let (_, suffix_length) = prepared.coinbase_part_lengths();
    let mut open = open_extended_request(&bch_identity());
    let next_channel_before = channels.next_channel_id;
    let tracker_job_before = channels.ctx.tracker_handle.get_latest_job_id();

    let refused = channels
        .handle(
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
            &mut open,
            Some(prepared),
        )
        .await
        .unwrap();

    assert!(suffix_length > 65_535);
    assert_eq!(refused.len(), 1);
    assert_eq!(
        frame_type(&refused[0]),
        MESSAGE_TYPE_OPEN_MINING_CHANNEL_ERROR
    );
    let mut refused_payload = payload(&refused[0]);
    let error = OpenMiningChannelError::from_bytes(&mut refused_payload).unwrap();
    assert_eq!(error.error_code.as_utf8_or_hex(), "coinbase-too-large");
    assert!(channels.channels.is_empty());
    assert_eq!(channels.next_channel_id, next_channel_before);
    assert_eq!(
        channels.ctx.tracker_handle.get_latest_job_id(),
        tracker_job_before
    );
}

/// A standard channel is header-only, so it mines the same coinbase.
#[tokio::test]
async fn a_standard_channel_mines_a_coinbase_an_extended_job_cannot_carry() {
    let (ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let identity = bch_identity();
    let mut open = binary_sv2::to_bytes(OpenStandardMiningChannel {
        request_id: 1,
        user_identity: identity.as_str().try_into().unwrap(),
        nominal_hash_rate: 1.0e15,
        max_target: U256::new(&[0xff; 32]).unwrap(),
    })
    .unwrap();

    let opened = channels
        .handle(
            MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL,
            &mut open,
            Some(test_bch_prepared_with_payee_count(2_000)),
        )
        .await
        .unwrap();

    assert_eq!(
        frame_type(&opened[0]),
        MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL_SUCCESS
    );
    assert!(
        opened
            .iter()
            .any(|frame| frame_type(frame) == MESSAGE_TYPE_NEW_MINING_JOB)
    );
}

/// An open extended channel gets no job for a template whose coinbase it
/// cannot carry: it is closed with `CloseChannel` and reason
/// `coinbase-too-large` instead of being left hashing its last job, and its
/// device can open an extended channel again once a coinbase fits.
#[tokio::test]
async fn an_open_extended_channel_is_closed_when_its_coinbase_outgrows_its_jobs() {
    let (ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let mut open = open_extended_request(&bch_identity());
    channels
        .handle(
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
            &mut open,
            Some(test_bch_prepared()),
        )
        .await
        .unwrap();
    let tracker_job_before = channels.ctx.tracker_handle.get_latest_job_id();

    let too_large = channels
        .on_template(&test_bch_prepared_with_payee_count(2_000))
        .await;

    assert_eq!(too_large.len(), 1);
    assert_eq!(frame_type(&too_large[0]), MESSAGE_TYPE_CLOSE_CHANNEL);
    let mut close_payload = payload(&too_large[0]);
    let close = CloseChannel::from_bytes(&mut close_payload).unwrap();
    assert_eq!(close.channel_id, 1);
    assert_eq!(close.reason_code.as_utf8_or_hex(), "coinbase-too-large");
    assert!(channels.channels.is_empty());
    assert_eq!(
        channels.ctx.tracker_handle.get_latest_job_id(),
        tracker_job_before
    );

    let mut reopen = open_extended_request(&bch_identity());
    let reopened = channels
        .handle(
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
            &mut reopen,
            Some(test_bch_prepared()),
        )
        .await
        .unwrap();
    assert_eq!(
        frame_type(&reopened[0]),
        MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS
    );
    assert!(
        reopened
            .iter()
            .any(|frame| frame_type(frame) == MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB)
    );
}

/// A miner that mines a job it declared on the parent of the template hashes
/// its own coinbase, so its channel stays open when the coinbase of the pool
/// outgrows an extended job: only the job the pool builds is skipped for it.
#[tokio::test]
async fn an_extended_channel_mining_a_declared_job_on_the_parent_stays_open() {
    let (ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let mut open = open_extended_request(&bch_identity());
    channels
        .handle(
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
            &mut open,
            Some(test_bch_prepared()),
        )
        .await
        .unwrap();
    let too_large = test_bch_prepared_with_payee_count(2_000);
    let parent = BlockHash::from_str(&too_large.template().previousblockhash).unwrap();
    let tracker = Arc::clone(&channels.ctx.tracker_handle);
    let declared_job = HeldJob::new(tracker.get_next_declared_job_id(), &tracker);
    channels.channels.get_mut(&1).unwrap().insert_job(
        declared_job,
        (parent, 0x207f_ffff),
        true,
        None,
    );

    let frames = channels.on_template(&too_large).await;

    assert!(frames.is_empty());
    assert!(channels.channels.contains_key(&1));
}

/// Closing an extended channel whose coinbase outgrew its jobs leaves a
/// standard channel on the same connection open, with a complete header job.
#[tokio::test]
async fn a_standard_channel_gets_templates_an_open_extended_channel_cannot_carry() {
    let (ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let identity = bch_identity();
    let mut extended_open = open_extended_request(&identity);
    channels
        .handle(
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
            &mut extended_open,
            Some(test_bch_prepared()),
        )
        .await
        .unwrap();
    let mut standard_open = binary_sv2::to_bytes(OpenStandardMiningChannel {
        request_id: 2,
        user_identity: identity.as_str().try_into().unwrap(),
        nominal_hash_rate: 1.0e15,
        max_target: U256::new(&[0xff; 32]).unwrap(),
    })
    .unwrap();
    channels
        .handle(
            MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL,
            &mut standard_open,
            Some(test_bch_prepared()),
        )
        .await
        .unwrap();
    let standard_next_job = channels.channels[&2].next_job_id;

    let frames = channels
        .on_template(&test_bch_prepared_with_payee_count(2_000))
        .await;

    assert_eq!(frames.len(), 2);
    assert_eq!(frame_type(&frames[0]), MESSAGE_TYPE_CLOSE_CHANNEL);
    let mut close_payload = payload(&frames[0]);
    assert_eq!(
        CloseChannel::from_bytes(&mut close_payload)
            .unwrap()
            .channel_id,
        1
    );
    assert_eq!(frame_type(&frames[1]), MESSAGE_TYPE_NEW_MINING_JOB);
    let mut job_payload = payload(&frames[1]);
    let job = NewMiningJob::from_bytes(&mut job_payload).unwrap();
    assert_eq!(job.channel_id, 2);
    assert_eq!(job.job_id, standard_next_job);
    assert!(!channels.channels.contains_key(&1));
    let channel = &channels.channels[&2];
    let tracker_job = channels
        .ctx
        .tracker_handle
        .get_job(channel.jobs[&job.job_id].held.id())
        .unwrap();
    let coinbase = build_coinbase_from_components(
        &tracker_job.coinbase1,
        &channel.session.enonce1_hex,
        &hex::encode(channel.standard_enonce2),
        &tracker_job.coinbase2,
    )
    .unwrap();
    let merkle_root = compute_merkle_root_from_branches(
        coinbase.compute_txid(),
        &tracker_job.template_merkle_branches,
    );
    assert_eq!(job.merkle_root.as_bytes(), merkle_root.as_byte_array());
}

/// A `SubmitSharesExtended` on a standard channel names its own extranonce,
/// not the one behind the merkle root the channel was given: the share that
/// comes of it is hashed on the coinbase it carries.
#[tokio::test]
async fn an_extranonce_named_on_a_standard_channel_is_the_one_hashed() {
    let (ctx, mut emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let mut open = binary_sv2::to_bytes(OpenStandardMiningChannel {
        request_id: 1,
        user_identity: bch_identity().as_str().try_into().unwrap(),
        nominal_hash_rate: 1.0e15,
        max_target: U256::new(&[0xff; 32]).unwrap(),
    })
    .unwrap();
    channels
        .handle(
            MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL,
            &mut open,
            Some(test_bch_prepared()),
        )
        .await
        .unwrap();
    let channel = &channels.channels[&1];
    let (job_id, channel_job) = channel.jobs.first_key_value().unwrap();
    let given_root = channel_job.merkle_root.unwrap();
    let tracker_job = channels
        .ctx
        .tracker_handle
        .get_job(channel_job.held.id())
        .unwrap();
    let solved = solve_job(
        &tracker_job,
        &channel.session.enonce1_hex,
        "0909090909090909",
    );
    let mut submit = binary_sv2::to_bytes(SubmitSharesExtended {
        channel_id: 1,
        sequence_number: 1,
        job_id: *job_id,
        nonce: solved.header.nonce,
        ntime: solved.header.time,
        version: solved.header.version.to_consensus() as u32,
        extranonce: B032::new(&[9u8; 8]).unwrap(),
    })
    .unwrap();

    let reply = channels
        .handle(MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED, &mut submit, None)
        .await
        .unwrap();

    assert_eq!(frame_type(&reply[0]), MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS);
    let emission = emissions.try_recv().unwrap();
    assert_eq!(emission.header, solved.header);
    assert_eq!(emission.bitcoin_coinbase, solved.coinbase);
    assert_ne!(emission.header.merkle_root, given_root);
}

/// Stratum V1 has no 64 KiB field limit: both coinbase parts match the
/// tracked job byte for byte and decode with all 2,000 direct payouts.
#[cfg(feature = "stratum-v1")]
#[tokio::test]
async fn an_sv1_notify_carries_a_coinbase_an_extended_job_cannot() {
    let prepared = test_bch_prepared_with_payee_count(2_000);
    let payout = PayoutAddress::from(Address::p2pkh(
        bitcoin::PubkeyHash::from_byte_array([0x22; 20]),
        Network::Regtest,
    ));
    let tracker = start_tracker_actor();

    let notify = build_notify_from_prepared(
        &prepared,
        Some(&payout),
        Some(ShareOwner::CashP2pkh([0x22; 20])),
        &tracker,
    )
    .unwrap();

    let parsed: serde_json::Value = serde_json::from_str(&notify).unwrap();
    let params = parsed["params"].as_array().unwrap();
    let job_id = crate::stratum::work::tracker::JobId(
        u64::from_str_radix(params[0].as_str().unwrap(), 16).unwrap(),
    );
    let job = tracker.get_job(job_id).unwrap();
    let prefix = params[2].as_str().unwrap();
    let suffix = params[3].as_str().unwrap();
    assert_eq!(prefix, job.coinbase1);
    assert_eq!(suffix, job.coinbase2.to_hex());
    assert!(suffix.len() / 2 > MAX_EXTENDED_JOB_COINBASE_PART);
    let coinbase_bytes = hex::decode(format!("{prefix}000000000000000000000000{suffix}")).unwrap();
    let coinbase: Transaction = deserialize(&coinbase_bytes).unwrap();
    assert_eq!(
        coinbase
            .output
            .iter()
            .filter(|output| output.script_pubkey.is_p2pkh())
            .count(),
        2_000
    );
    assert_eq!(
        coinbase
            .output
            .iter()
            .map(|output| output.value.to_sat())
            .sum::<u64>(),
        job.blocktemplate.coinbasevalue
    );
}

/// Open a regtest extended channel for `identity_options` after the payout
/// address, with `current` as its first job's params.
async fn open_with_donation(
    identity_options: &str,
    current: Option<Arc<PreparedNotifyParams>>,
) -> (MiningChannels, Vec<Vec<u8>>, [tempfile::TempDir; 2]) {
    let (ctx, _emissions, dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let payout = PayoutAddress::from(Address::p2pkh(
        bitcoin::PubkeyHash::from_byte_array([0x22; 20]),
        Network::Regtest,
    ));
    let identity = format!(
        "{}.rig1{identity_options}",
        encode_payout_address(&payout, BchShareNetwork::Regtest).unwrap()
    );
    let mut open = binary_sv2::to_bytes(OpenExtendedMiningChannel {
        request_id: 1,
        user_identity: identity.as_str().try_into().unwrap(),
        nominal_hash_rate: 1.0,
        max_target: U256::new(&[0xff; 32]).unwrap(),
        min_extranonce_size: 8,
    })
    .unwrap();
    let frames = channels
        .handle(
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
            &mut open,
            current,
        )
        .await
        .unwrap();
    (channels, frames, dirs)
}

/// The donation committed by the newest job of channel 1.
fn newest_job_donation(channels: &MiningChannels) -> Option<u16> {
    let job = channels.channels[&1].jobs.values().next_back().unwrap();
    channels
        .ctx
        .tracker_handle
        .get_job(job.held.id())
        .unwrap()
        .share_commitment
        .unwrap()
        .donation
}

/// The identity's `donation=` is the channel's, on its first job and on every
/// template after; Pickaxe's own key beside it is ignored.
#[tokio::test]
async fn an_identity_donation_is_the_channels_on_every_job() {
    let node = crate::test_utils::test_bch_prepared_with_cuts(Some(100), None, None);
    let (mut channels, frames, _dirs) =
        open_with_donation(",pickaxe-donation=0,donation=0.5", Some(Arc::clone(&node))).await;

    assert_eq!(
        frame_type(&frames[0]),
        MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS
    );
    assert_eq!(channels.channels[&1].session.donation, Some(50));
    assert_eq!(
        channels.channels[&1].session.username.as_deref(),
        Some(
            format!(
                "{}.rig1",
                encode_payout_address(
                    Address::p2pkh(
                        bitcoin::PubkeyHash::from_byte_array([0x22; 20]),
                        Network::Regtest
                    ),
                    BchShareNetwork::Regtest
                )
                .unwrap()
            )
            .as_str()
        )
    );
    assert_eq!(newest_job_donation(&channels), Some(50));
    channels.on_template(&node).await;
    assert_eq!(newest_job_donation(&channels), Some(50));
}

/// Without `donation=` the channel mines the node's own donation.
#[tokio::test]
async fn an_identity_without_donation_mines_the_nodes() {
    let node = crate::test_utils::test_bch_prepared_with_cuts(Some(100), None, None);
    let (channels, _frames, _dirs) =
        open_with_donation(",pickaxe-donation=0", Some(Arc::clone(&node))).await;
    assert_eq!(channels.channels[&1].session.donation, None);
    assert_eq!(newest_job_donation(&channels), Some(100));
}

#[tokio::test]
async fn a_bad_identity_donation_refuses_the_channel() {
    for options in [
        ",donation=0.25",
        ",donation=10.5",
        ",donation=",
        ",donation=1,donation=2",
    ] {
        let (channels, frames, _dirs) = open_with_donation(options, None).await;
        let mut response_payload = payload(&frames[0]);
        let error = OpenMiningChannelError::from_bytes(&mut response_payload).unwrap();
        assert_eq!(
            error.error_code.as_utf8_or_hex(),
            "invalid-donation",
            "{options}"
        );
        assert!(channels.channels.is_empty());
    }
}

/// The newest job of channel 1: the limit its share sets on its coinbase, and
/// the bytes of the coinbase its miner hashes.
fn newest_job_coinbase(channels: &MiningChannels) -> (CoinbaseLimit, usize) {
    let job = channels.channels[&1].jobs.values().next_back().unwrap();
    let details = channels.ctx.tracker_handle.get_job(job.held.id()).unwrap();
    let coinbase = crate::stratum::work::difficulty::validate::build_coinbase_from_components(
        &details.coinbase1,
        "00000000",
        "0000000000000000",
        &details.coinbase2,
    )
    .unwrap();
    (
        details.share_commitment.unwrap().coinbase_limit,
        coinbase.total_size(),
    )
}

/// The identity's `max-coinbase=` holds on the channel's first job and on
/// every template after, once the payout list is longer than that.
#[tokio::test]
async fn an_identity_coinbase_limit_is_kept_on_every_job() {
    let node = test_bch_prepared_with_payee_count(400);
    assert!(node.coinbase_size() > 6_144);
    let (mut channels, frames, _dirs) =
        open_with_donation(",max-coinbase=6144", Some(Arc::clone(&node))).await;

    assert_eq!(
        frame_type(&frames[0]),
        MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS
    );
    let (limit, size) = newest_job_coinbase(&channels);
    assert_eq!(limit.bytes(), Some(6_000));
    assert!(size <= 6_000, "{size}");
    channels.on_template(&node).await;
    let (limit, size) = newest_job_coinbase(&channels);
    assert_eq!(limit.bytes(), Some(6_000));
    assert!(size <= 6_000, "{size}");
}

#[tokio::test]
async fn an_identity_without_a_coinbase_limit_mines_the_whole_coinbase() {
    let node = test_bch_prepared_with_payee_count(400);
    let (channels, _frames, _dirs) = open_with_donation("", Some(Arc::clone(&node))).await;

    let (limit, size) = newest_job_coinbase(&channels);

    assert!(limit.is_none());
    assert_eq!(size, node.coinbase_size());
}

/// An extended job carries at most 65,535 bytes on each side of the
/// extranonce, about 1,900 payees; a channel with a coinbase limit mines past
/// that.
#[tokio::test]
async fn a_coinbase_limit_opens_an_extended_channel_past_its_longest_job() {
    let node = test_bch_prepared_with_payee_count(2_500);
    let (without, _frames, _dirs) = open_with_donation("", Some(Arc::clone(&node))).await;
    assert!(without.channels.is_empty());

    let (mut channels, _frames, _dirs) =
        open_with_donation(",max-coinbase=64000", Some(Arc::clone(&node))).await;

    assert_eq!(newest_job_coinbase(&channels).0.bytes(), Some(64_000));
    channels.on_template(&node).await;
    assert!(channels.channels.contains_key(&1), "the channel stays open");
}

#[tokio::test]
async fn a_bad_identity_coinbase_limit_refuses_the_channel() {
    for options in [
        ",max-coinbase=499",
        ",max-coinbase=",
        ",max-coinbase=6kB",
        ",max-coinbase=500,max-coinbase=750",
    ] {
        let (channels, frames, _dirs) = open_with_donation(options, None).await;
        let mut response_payload = payload(&frames[0]);
        let error = OpenMiningChannelError::from_bytes(&mut response_payload).unwrap();
        assert_eq!(
            error.error_code.as_utf8_or_hex(),
            "invalid-max-coinbase",
            "{options}"
        );
        assert!(channels.channels.is_empty());
    }
}

/// A declared job's token carries the donation of the identity that
/// allocated it; a channel that chose another donation cannot mine it, so a
/// job declarator cannot raise a miner's choice.
#[tokio::test]
async fn a_custom_job_must_carry_the_channels_donation() {
    let node = crate::test_utils::test_bch_prepared_with_cuts(Some(100), None, None);
    let (mut channels, _frames, _dirs) = open_with_donation(",donation=0", None).await;

    let token = node
        .mining_job_token([1; 32], node.template().curtime)
        .unwrap();
    let (mut request_bytes, declared) = test_bch_custom_job(
        Arc::clone(&node),
        token,
        vec![],
        false,
        node.template().coinbasevalue,
    );
    let request = SetCustomMiningJob::from_bytes(&mut request_bytes).unwrap();
    let frames = channels
        .install_custom_job(&request, Vec::new(), declared, Some(Arc::clone(&node)))
        .await
        .unwrap();
    let mut response_payload = payload(&frames[0]);
    let error = SetCustomMiningJobError::from_bytes(&mut response_payload).unwrap();
    assert_eq!(error.error_code.as_utf8_or_hex(), "donation-mismatch");
    assert!(channels.channels[&1].jobs.is_empty());

    let opted_out = node.for_miner(Some(0), None).unwrap().unwrap();
    let token = opted_out
        .mining_job_token([2; 32], opted_out.template().curtime)
        .unwrap();
    let (mut request_bytes, declared) = test_bch_custom_job(
        Arc::clone(&opted_out),
        token,
        vec![],
        false,
        opted_out.template().coinbasevalue,
    );
    let request = SetCustomMiningJob::from_bytes(&mut request_bytes).unwrap();
    let frames = channels
        .install_custom_job(&request, Vec::new(), declared, Some(node))
        .await
        .unwrap();
    assert_eq!(
        frame_type(&frames[0]),
        MESSAGE_TYPE_SET_CUSTOM_MINING_JOB_SUCCESS
    );
    assert_eq!(newest_job_donation(&channels), None);
}

/// The extension type in a frame's header, with its channel bit.
fn frame_extension_type(frame: &[u8]) -> u16 {
    u16::from_le_bytes([frame[0], frame[1]])
}

/// The coinbase an extended channel's miner hashes for `job`, with the
/// channel's extranonce prefix and eight zero extranonce bytes.
fn extended_job_coinbase(job: &NewExtendedMiningJob<'_>, extranonce_prefix: &[u8]) -> Transaction {
    let mut coinbase_bytes = job.coinbase_tx_prefix.as_bytes().to_vec();
    coinbase_bytes.extend_from_slice(extranonce_prefix);
    coinbase_bytes.extend_from_slice(&[0u8; 8]);
    coinbase_bytes.extend_from_slice(job.coinbase_tx_suffix.as_bytes());
    deserialize(&coinbase_bytes).unwrap()
}

/// An extended channel on a connection that negotiated the merge-mining
/// disclosure gets, after each job, its `JobLeaves` on the channel bit: the
/// channel and job, output 0 as the job's coinbase carries it, and the
/// `CTMD` disclosure, which rebuilds that root.
#[tokio::test]
async fn an_extended_channel_that_asked_gets_each_job_s_leaves() {
    let (ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    channels.grant_merge_disclosure();
    let prepared = test_bch_prepared_with_tokens(test_merge_token_set(), Some(100), None, None);
    let mut open = open_extended_request(&bch_identity());

    let opened = channels
        .handle(
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
            &mut open,
            Some(prepared),
        )
        .await
        .unwrap();

    assert_eq!(opened.len(), 4);
    let mut success_payload = payload(&opened[0]);
    let success = OpenExtendedMiningChannelSuccess::from_bytes(&mut success_payload).unwrap();
    let mut job_payload = payload(&opened[1]);
    let job = NewExtendedMiningJob::from_bytes(&mut job_payload).unwrap();
    assert_eq!(frame_extension_type(&opened[3]), 0x8000 | 0x4D4D);
    assert_eq!(frame_type(&opened[3]), 0x00);
    let leaves = payload(&opened[3]);
    assert_eq!(leaves[..4], success.channel_id.to_le_bytes());
    assert_eq!(leaves[4..8], job.job_id.to_le_bytes());
    let coinbase = extended_job_coinbase(&job, success.extranonce_prefix.as_bytes());
    assert_eq!(
        leaves[8..61],
        bitcoin::consensus::serialize(&coinbase.output[0])
    );
    let commitment = MergeMiningCommitment::from_output(&coinbase.output[0]).unwrap();
    let length = usize::from(u16::from_le_bytes([leaves[61], leaves[62]]));
    let disclosure = Disclosure::decode(&leaves[63..63 + length]).unwrap();
    assert_eq!(disclosure.check_root(&commitment), Ok(()));
    assert_eq!(
        disclosure.leaves[0].leaf.payout_hash,
        sha256d::Hash::hash(
            Address::p2pkh(
                bitcoin::PubkeyHash::from_byte_array([0x22; 20]),
                Network::Regtest
            )
            .script_pubkey()
            .as_bytes()
        )
        .to_byte_array()
    );
}

/// A connection that did not negotiate the disclosure gets its jobs alone.
#[tokio::test]
async fn an_extended_channel_that_did_not_ask_gets_no_leaves() {
    let (ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let prepared = test_bch_prepared_with_tokens(test_merge_token_set(), Some(100), None, None);
    let mut open = open_extended_request(&bch_identity());

    let opened = channels
        .handle(
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
            &mut open,
            Some(prepared),
        )
        .await
        .unwrap();

    assert_eq!(opened.len(), 3);
}

/// A standard channel's device never sees its coinbase, so each of its
/// token jobs goes to the node's leaf log: the channel, the job, output 0
/// and the disclosure.
#[tokio::test]
async fn a_standard_channel_s_token_jobs_are_logged() {
    let (mut ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let log_directory = tempfile::tempdir().unwrap();
    let (leaves, leaves_writer) = LineLog::start(
        log_directory.path().join("leaves.jsonl"),
        crate::stratum::merge_disclosure::MAX_LOG_BYTES,
    );
    let (wins, wins_writer) = LineLog::start(
        log_directory.path().join("wins.jsonl"),
        crate::stratum::merge_disclosure::MAX_LOG_BYTES,
    );
    ctx.merge_mining_logs = Some(MergeMiningLogs::from_logs(leaves, wins));
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let prepared = test_bch_prepared_with_tokens(test_merge_token_set(), Some(100), None, None);
    let mut open = binary_sv2::to_bytes(OpenStandardMiningChannel {
        request_id: 1,
        user_identity: bch_identity().as_str().try_into().unwrap(),
        nominal_hash_rate: 1.0,
        max_target: U256::new(&[0xff; 32]).unwrap(),
    })
    .unwrap();

    let opened = channels
        .handle(
            MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL,
            &mut open,
            Some(prepared),
        )
        .await
        .unwrap();
    drop(channels);
    leaves_writer.join().unwrap();
    wins_writer.join().unwrap();

    let mut success_payload = payload(&opened[0]);
    let success = OpenStandardMiningChannelSuccess::from_bytes(&mut success_payload).unwrap();
    let mut job_payload = payload(&opened[1]);
    let job = NewMiningJob::from_bytes(&mut job_payload).unwrap();
    let logged = std::fs::read_to_string(log_directory.path().join("leaves.jsonl")).unwrap();
    let line: serde_json::Value = serde_json::from_str(logged.trim_end()).unwrap();
    assert_eq!(line["channel"], success.channel_id);
    assert_eq!(line["job"], job.job_id);
    let output: bitcoin::TxOut =
        deserialize(&hex::decode(line["output0"].as_str().unwrap()).unwrap()).unwrap();
    let commitment = MergeMiningCommitment::from_output(&output).unwrap();
    let disclosure =
        Disclosure::decode(&hex::decode(line["leaves"].as_str().unwrap()).unwrap()).unwrap();
    assert_eq!(disclosure.check_root(&commitment), Ok(()));
}

/// A share on an extended channel that meets token A's target wins it: the
/// connection that negotiated the disclosure gets a `WinProof` after the
/// acknowledgement, whose proof verifies against the miner's leaf as a
/// covenant would, with the split the claim reveals.
#[tokio::test]
async fn a_winning_share_on_an_extended_channel_gets_its_win_proof() {
    let (ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let tracker = Arc::clone(&ctx.tracker_handle);
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    channels.grant_merge_disclosure();
    let prepared = test_bch_prepared_with_tokens(test_merge_token_set(), Some(100), None, None);
    let mut open = open_extended_request(&bch_identity());
    let opened = channels
        .handle(
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
            &mut open,
            Some(prepared),
        )
        .await
        .unwrap();
    let mut success_payload = payload(&opened[0]);
    let success = OpenExtendedMiningChannelSuccess::from_bytes(&mut success_payload).unwrap();
    let mut job_payload = payload(&opened[1]);
    let job = NewExtendedMiningJob::from_bytes(&mut job_payload).unwrap();
    let mut prev_hash_payload = payload(&opened[2]);
    let prev_hash = SetNewPrevHash::from_bytes(&mut prev_hash_payload).unwrap();
    let coinbase = extended_job_coinbase(&job, success.extranonce_prefix.as_bytes());
    let tracker_job = tracker
        .get_job(
            channels.channels[&success.channel_id].jobs[&job.job_id]
                .held
                .id(),
        )
        .unwrap();
    let tokens = tracker_job.merge_tokens.clone().unwrap();
    let merkle_root = crate::stratum::work::gbt::compute_merkle_root_from_branches(
        coinbase.compute_txid(),
        &tracker_job.template_merkle_branches,
    );
    let header = (0u32..)
        .map(|nonce| Header {
            version: Version::from_consensus(job.version as i32),
            prev_blockhash: BlockHash::from_byte_array(*prev_hash.prev_hash.as_array()),
            merkle_root,
            time: prev_hash.ntime_start,
            bits: CompactTarget::from_consensus(prev_hash.nbits),
            nonce,
        })
        .find(|header| {
            !tokens
                .wins(
                    header,
                    &coinbase,
                    &tracker_job.template_merkle_branches,
                    None,
                    None,
                )
                .is_empty()
        })
        .unwrap();
    let mut submit = binary_sv2::to_bytes(SubmitSharesExtended {
        channel_id: success.channel_id,
        sequence_number: 1,
        job_id: job.job_id,
        nonce: header.nonce,
        ntime: header.time,
        version: job.version,
        extranonce: B032::new(&[0u8; 8]).unwrap(),
    })
    .unwrap();

    let frames = channels
        .handle(MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED, &mut submit, None)
        .await
        .unwrap();

    assert_eq!(frame_type(&frames[0]), MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS);
    let win = frames.last().unwrap();
    assert_eq!(frame_extension_type(win), 0x8000 | 0x4D4D);
    assert_eq!(frame_type(win), 0x01);
    let win = payload(win);
    assert_eq!(win[..4], success.channel_id.to_le_bytes());
    assert_eq!(win[4..8], job.job_id.to_le_bytes());
    assert_eq!(win[8..40], [0x11; 32]);
    let length = usize::from(u16::from_le_bytes([win[40], win[41]]));
    let proof = AuxProof::from_bytes(&win[42..42 + length]).unwrap();
    assert_eq!(
        proof.verify(&tokens.entries[0].leaf, 16, None, None),
        Ok(())
    );
    assert_eq!(win[42 + length], 69);
    assert_eq!(win[43 + length..], tokens.entries[0].split.preimage());
}

/// The test template on another parent block.
fn prepared_on_parent(parent: u8) -> Arc<PreparedNotifyParams> {
    let mut template = test_bch_prepared().template().as_ref().clone();
    template.previousblockhash = BlockHash::from_byte_array([parent; 32]).to_string();
    test_bch_prepared_for_template(template)
}

/// The job id of the `NewExtendedMiningJob` among `frames`.
fn extended_job_id(frames: &[Vec<u8>]) -> u32 {
    let frame = frames
        .iter()
        .find(|frame| frame_type(frame) == MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB)
        .unwrap();
    let mut job_payload = payload(frame);
    NewExtendedMiningJob::from_bytes(&mut job_payload)
        .unwrap()
        .job_id
}

/// The `SubmitShares.Error` code a share for `job_id` with a 4-byte
/// extranonce gets. The extranonce size is checked only once the job is
/// found, so `bad-extranonce-size` means the channel still holds the job.
async fn short_extranonce_reply(
    channels: &mut MiningChannels,
    channel_id: u32,
    job_id: u32,
) -> String {
    let mut submit = payload(
        &encode_message(
            SubmitSharesExtended {
                channel_id,
                sequence_number: 1,
                job_id,
                nonce: 1,
                ntime: test_bch_prepared().template().curtime,
                version: 0x2000_0000,
                extranonce: B032::new(&[0u8; 4]).unwrap(),
            },
            MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED,
        )
        .unwrap(),
    );
    let reply = channels
        .handle(MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED, &mut submit, None)
        .await
        .unwrap();
    let mut reply_payload = payload(&reply[0]);
    SubmitSharesError::from_bytes(&mut reply_payload)
        .unwrap()
        .error_code
        .as_utf8_or_hex()
}

/// On a new BCH tip a channel keeps the jobs of the tip it leaves: the share
/// that found the block that moved the tip can arrive after the new
/// template. Jobs two tips back are stale, and an id the channel never gave
/// out stays invalid.
#[tokio::test]
async fn a_new_tip_keeps_the_previous_tips_jobs_and_older_ones_are_stale() {
    let (ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let mut open = open_extended_request(&bch_identity());
    let opened = channels
        .handle(
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
            &mut open,
            Some(prepared_on_parent(0x31)),
        )
        .await
        .unwrap();
    let mut success_payload = payload(&opened[0]);
    let channel_id = OpenExtendedMiningChannelSuccess::from_bytes(&mut success_payload)
        .unwrap()
        .channel_id;
    let first = extended_job_id(&opened);

    let second = extended_job_id(&channels.on_template(&prepared_on_parent(0x32)).await);

    assert_eq!(
        short_extranonce_reply(&mut channels, channel_id, first).await,
        ERROR_CODE_SUBMIT_SHARES_BAD_EXTRANONCE_SIZE
    );

    channels.on_template(&prepared_on_parent(0x33)).await;

    assert_eq!(
        short_extranonce_reply(&mut channels, channel_id, second).await,
        ERROR_CODE_SUBMIT_SHARES_BAD_EXTRANONCE_SIZE
    );
    assert_eq!(
        short_extranonce_reply(&mut channels, channel_id, first).await,
        "stale-share"
    );
    assert_eq!(
        short_extranonce_reply(&mut channels, channel_id, first + 1_000).await,
        "invalid-job-id"
    );
}

/// The worker of the channel [`on_a_job_that_was_replaced`] opens, as the
/// node's figures show it.
async fn the_only_worker(metrics: &MetricsHandle) -> Worker {
    let metrics = metrics.get_metrics().await;
    let user = metrics.users.values().next().unwrap();
    user.workers.values().next().unwrap().clone()
}

/// Install a job that the client of channel 1 declared on `prepared`.
async fn declare_a_job(channels: &mut MiningChannels, prepared: Arc<PreparedNotifyParams>) {
    let token = prepared
        .mining_job_token([1; 32], prepared.template().curtime)
        .unwrap();
    let (mut bytes, declared) = test_bch_custom_job(
        Arc::clone(&prepared),
        token,
        vec![],
        false,
        prepared.template().coinbasevalue,
    );
    let request = SetCustomMiningJob::from_bytes(&mut bytes).unwrap();
    let installed = channels
        .install_custom_job(&request, Vec::new(), declared, Some(prepared))
        .await
        .unwrap();
    assert_eq!(
        frame_type(installed.last().unwrap()),
        MESSAGE_TYPE_SET_CUSTOM_MINING_JOB_SUCCESS
    );
}

/// An extended channel whose miner answered its first job and then got one
/// of `newer`, with the ids of both.
async fn on_a_job_that_was_replaced(
    ctx: StratumContext,
    newer: Arc<PreparedNotifyParams>,
) -> (MiningChannels, u32, [u32; 2]) {
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let mut open = open_extended_request(&bch_identity());
    let opened = channels
        .handle(
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
            &mut open,
            Some(prepared_on_parent(0x31)),
        )
        .await
        .unwrap();
    let mut success_payload = payload(&opened[0]);
    let channel_id = OpenExtendedMiningChannelSuccess::from_bytes(&mut success_payload)
        .unwrap()
        .channel_id;
    let first = extended_job_id(&opened);
    short_extranonce_reply(&mut channels, channel_id, first).await;
    let second = extended_job_id(&channels.on_template(&newer).await);
    (channels, channel_id, [first, second])
}

/// What the node's figures say of a miner with `identity_options` in its
/// login that stays on its first job two minutes after `newer` came.
async fn staying_on_the_first_job(
    identity_options: &str,
    newer: Arc<PreparedNotifyParams>,
) -> OnOldJobs {
    let (mut channels, opened, _dirs) =
        open_with_donation(identity_options, Some(prepared_on_parent(0x31))).await;
    let first = extended_job_id(&opened);
    short_extranonce_reply(&mut channels, 1, first).await;
    channels.on_template(&newer).await;
    tokio::time::pause();
    tokio::time::advance(BEHIND_AFTER).await;
    short_extranonce_reply(&mut channels, 1, first).await;
    the_only_worker(&channels.ctx.metrics)
        .await
        .longest_on_old_jobs()
        .unwrap()
}

/// The device that cannot read a job goes on with the last one it could
/// read (#428). The node's figures say so, with the size of the coinbase
/// it was given.
#[tokio::test]
async fn a_miner_that_stays_on_an_old_job_is_shown_with_its_worker() {
    let newer = test_bch_prepared_with_payee_count(400);
    let coinbase_size = newer.coinbase_size() as u64;

    let on_old_jobs = staying_on_the_first_job("", newer).await;

    assert_eq!(on_old_jobs.coinbase_size, Some(coinbase_size));
}

/// Nor while its jobs are short enough to need no limit.
#[tokio::test]
async fn a_miner_with_a_coinbase_limit_is_not_told_to_set_one() {
    let newer = test_bch_prepared_with_payee_count(100);
    assert!((501..=6_000).contains(&newer.coinbase_size()));

    let on_old_jobs = staying_on_the_first_job(",max-coinbase=6144", newer).await;

    assert_eq!(on_old_jobs.coinbase_size, None);
}

/// The newest job of channel 1 with a coinbase of `size` bytes and no limit.
fn job_with_a_coinbase_of(channels: &MiningChannels, size: usize) -> JobDetails {
    let held = channels.channels[&1].jobs.values().next_back().unwrap();
    let mut job = channels.ctx.tracker_handle.get_job(held.held.id()).unwrap();
    let head = size - job.coinbase_size() + job.coinbase1.len() / 2;
    job.coinbase1 = "00".repeat(head);
    assert_eq!(job.coinbase_size(), size);
    job
}

/// 500 bytes are the shortest a login can ask for.
#[tokio::test]
async fn only_a_coinbase_over_the_shortest_limit_can_be_shortened() {
    let (channels, _frames, _dirs) = open_with_donation("", Some(prepared_on_parent(0x31))).await;
    let channel = &channels.channels[&1];
    let at_the_limit = job_with_a_coinbase_of(&channels, 500);
    let over_it = job_with_a_coinbase_of(&channels, 501);
    assert_eq!(channel.coinbase_to_shorten(&at_the_limit, true), None);
    assert_eq!(channel.coinbase_to_shorten(&over_it, true), Some(501));
}

#[tokio::test]
async fn a_standard_channel_has_no_coinbase_to_shorten() {
    let (mut channels, _frames, _dirs) =
        open_with_donation("", Some(prepared_on_parent(0x31))).await;
    let job = job_with_a_coinbase_of(&channels, 9_000);
    let channel = channels.channels.get_mut(&1).unwrap();
    assert_eq!(channel.coinbase_to_shorten(&job, true), Some(9_000));
    channel.kind = ChannelKind::Standard;
    assert_eq!(channel.coinbase_to_shorten(&job, true), None);
}

/// The token of a declared job carries the limit of its own login, which may
/// not be that of the mining channel.
#[tokio::test]
async fn a_job_within_a_limit_has_no_coinbase_to_shorten() {
    let (channels, _frames, _dirs) = open_with_donation("", Some(prepared_on_parent(0x31))).await;
    let mut job = job_with_a_coinbase_of(&channels, 5_900);
    job.share_commitment.as_mut().unwrap().coinbase_limit = CoinbaseLimit::at_most(6_000).unwrap();
    assert_eq!(channels.channels[&1].coinbase_to_shorten(&job, true), None);
}

/// A node without a Bitcoin Cash share chain refuses `max-coinbase=`, so it
/// must not advise it.
#[tokio::test]
async fn a_node_that_takes_no_coinbase_limit_does_not_advise_one() {
    let (mut ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    ctx.mode = PoolMode::Hydrapool;
    let metrics = ctx.metrics.clone();
    let newer = test_bch_prepared_with_payee_count(400);
    let (mut channels, channel_id, [first, _]) = on_a_job_that_was_replaced(ctx, newer).await;
    tokio::time::pause();
    tokio::time::advance(BEHIND_AFTER).await;

    short_extranonce_reply(&mut channels, channel_id, first).await;

    let worker = the_only_worker(&metrics).await;
    assert_eq!(worker.longest_on_old_jobs().unwrap().coinbase_size, None);
}

/// The pool gives a declared job its payouts within the limit of its token,
/// so the option helps there as well.
#[tokio::test]
async fn a_miner_behind_on_a_declared_job_is_told_the_size_of_its_coinbase() {
    let (mut channels, opened, _dirs) =
        open_with_donation("", Some(prepared_on_parent(0x31))).await;
    let first = extended_job_id(&opened);
    short_extranonce_reply(&mut channels, 1, first).await;
    let newer = test_bch_prepared_with_payee_count(400);
    channels.on_template(&newer).await;
    declare_a_job(&mut channels, test_bch_prepared_with_payee_count(300)).await;
    let (_, declared_size) = newest_job_coinbase(&channels);
    assert_ne!(declared_size, newer.coinbase_size());
    tokio::time::pause();
    tokio::time::advance(BEHIND_AFTER).await;

    short_extranonce_reply(&mut channels, 1, first).await;

    let on_old_jobs = the_only_worker(&channels.ctx.metrics)
        .await
        .longest_on_old_jobs()
        .unwrap();
    assert_eq!(on_old_jobs.coinbase_size, Some(declared_size as u64));
}

/// A device that lost its connection comes back before the node notices.
/// Its old connection then closes behind, and the new one never was.
#[tokio::test]
async fn a_connection_that_closes_behind_leaves_no_mark_on_the_next_one() {
    let (ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let metrics = ctx.metrics.clone();
    let (mut old, channel_id, [first, _]) =
        on_a_job_that_was_replaced(ctx.clone(), prepared_on_parent(0x32)).await;
    let (_new, _, _) = on_a_job_that_was_replaced(ctx, prepared_on_parent(0x32)).await;
    tokio::time::pause();
    tokio::time::advance(BEHIND_AFTER).await;
    short_extranonce_reply(&mut old, channel_id, first).await;
    assert!(
        the_only_worker(&metrics)
            .await
            .longest_on_old_jobs()
            .is_some()
    );

    old.close_all().await;

    let worker = the_only_worker(&metrics).await;
    assert!(worker.active);
    assert_eq!(worker.longest_on_old_jobs(), None);
}

/// Two devices with one worker name are behind and one of them takes up the
/// new job. The other is still behind, and the node says it only once.
#[tokio::test]
async fn a_worker_is_shown_until_every_channel_of_its_name_caught_up() {
    let (ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let metrics = ctx.metrics.clone();
    let (mut one, one_id, [one_first, one_second]) =
        on_a_job_that_was_replaced(ctx.clone(), prepared_on_parent(0x32)).await;
    let (mut two, two_id, [two_first, two_second]) =
        on_a_job_that_was_replaced(ctx, prepared_on_parent(0x32)).await;
    tokio::time::pause();
    tokio::time::advance(BEHIND_AFTER).await;
    short_extranonce_reply(&mut one, one_id, one_first).await;
    short_extranonce_reply(&mut two, two_id, two_first).await;

    short_extranonce_reply(&mut one, one_id, one_second).await;
    let after_one = the_only_worker(&metrics).await.longest_on_old_jobs();
    short_extranonce_reply(&mut two, two_id, two_second).await;
    let after_both = the_only_worker(&metrics).await.longest_on_old_jobs();

    assert!(after_one.is_some());
    assert_eq!(after_both, None);
}

#[tokio::test]
async fn a_miner_that_takes_up_the_new_job_is_no_longer_shown() {
    let (ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let metrics = ctx.metrics.clone();
    let (mut channels, channel_id, [first, second]) =
        on_a_job_that_was_replaced(ctx, prepared_on_parent(0x32)).await;
    tokio::time::pause();
    tokio::time::advance(BEHIND_AFTER).await;
    short_extranonce_reply(&mut channels, channel_id, first).await;

    short_extranonce_reply(&mut channels, channel_id, second).await;

    assert_eq!(the_only_worker(&metrics).await.longest_on_old_jobs(), None);
}

#[tokio::test]
async fn a_miner_that_disconnects_is_no_longer_shown_on_an_old_job() {
    let (ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let metrics = ctx.metrics.clone();
    let (mut channels, channel_id, [first, _]) =
        on_a_job_that_was_replaced(ctx, prepared_on_parent(0x32)).await;
    tokio::time::pause();
    tokio::time::advance(BEHIND_AFTER).await;
    short_extranonce_reply(&mut channels, channel_id, first).await;

    channels.close_channel(channel_id).await;

    assert_eq!(the_only_worker(&metrics).await.longest_on_old_jobs(), None);
}

/// An id the channel never gave out says nothing about the miner's job, and
/// must not hide that it is on an old one.
#[tokio::test]
async fn an_unknown_job_id_is_no_answer_to_a_newer_job() {
    let (ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let metrics = ctx.metrics.clone();
    let (mut channels, channel_id, [first, second]) =
        on_a_job_that_was_replaced(ctx, prepared_on_parent(0x32)).await;
    tokio::time::pause();
    tokio::time::advance(BEHIND_AFTER).await;
    short_extranonce_reply(&mut channels, channel_id, second + 1_000).await;

    short_extranonce_reply(&mut channels, channel_id, first).await;

    assert!(
        the_only_worker(&metrics)
            .await
            .longest_on_old_jobs()
            .is_some()
    );
}

/// Every refusal counts, not only a hash below the channel's target: a
/// miner whose work was all refused as stale left the figure at 0.
#[tokio::test]
async fn a_stale_submission_counts_as_refused() {
    let (ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let metrics = ctx.metrics.clone();
    let (mut channels, channel_id, [first, _]) =
        on_a_job_that_was_replaced(ctx, prepared_on_parent(0x32)).await;
    channels.on_template(&prepared_on_parent(0x33)).await;
    let before = metrics.get_metrics().await.rejected_total;

    let reply = short_extranonce_reply(&mut channels, channel_id, first).await;

    assert_eq!(reply, "stale-share");
    assert_eq!(metrics.get_metrics().await.rejected_total, before + 1);
}

/// Open extended channel 1 for the miner the declared job fixture pays.
async fn open_declaring_channel(channels: &mut MiningChannels) {
    let mut open = open_extended_request(&bch_identity());
    channels
        .handle(MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL, &mut open, None)
        .await
        .unwrap();
}

/// Install a declared job on channel 1, built on `prepared` with a token of
/// `nonce`, and return its job id. The first one also lowers the channel's
/// difficulty, before the job is confirmed.
async fn install_declared_job(
    channels: &mut MiningChannels,
    prepared: &Arc<PreparedNotifyParams>,
    nonce: u8,
) -> u32 {
    let token = prepared
        .mining_job_token([nonce; 32], prepared.template().curtime)
        .unwrap();
    let (mut bytes, declared) = test_bch_custom_job(
        Arc::clone(prepared),
        token,
        vec![],
        false,
        prepared.template().coinbasevalue,
    );
    let request = SetCustomMiningJob::from_bytes(&mut bytes).unwrap();
    let installed = channels
        .install_custom_job(&request, Vec::new(), declared, Some(Arc::clone(prepared)))
        .await
        .unwrap();
    let success = installed.last().unwrap();
    assert_eq!(
        frame_type(success),
        MESSAGE_TYPE_SET_CUSTOM_MINING_JOB_SUCCESS
    );
    let mut installed_payload = payload(success);
    SetCustomMiningJobSuccess::from_bytes(&mut installed_payload)
        .unwrap()
        .job_id
}

/// The pool sends a channel its own job at every share-chain move. A
/// declared job stays through more of them than the channel remembers of
/// its own: a share on it still finds the job, where it got `stale-share`.
#[tokio::test]
async fn a_declared_job_outlasts_the_pool_s_own_jobs() {
    let (ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    open_declaring_channel(&mut channels).await;
    let prepared = test_bch_prepared();
    let declared = install_declared_job(&mut channels, &prepared, 1).await;

    for _ in 0..=MAX_CHANNEL_JOBS {
        extended_job_id(&channels.on_template(&prepared).await);
    }

    assert_eq!(
        short_extranonce_reply(&mut channels, 1, declared).await,
        ERROR_CODE_SUBMIT_SHARES_BAD_EXTRANONCE_SIZE
    );
}

/// A channel remembers eight declared jobs: the ninth drops the first, and
/// the second is still there.
#[tokio::test]
async fn a_ninth_declared_job_drops_the_first() {
    let (ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    open_declaring_channel(&mut channels).await;
    let prepared = test_bch_prepared();
    let mut declared = Vec::with_capacity(MAX_DECLARED_CHANNEL_JOBS + 1);
    for nonce in 0..=MAX_DECLARED_CHANNEL_JOBS as u8 {
        declared.push(install_declared_job(&mut channels, &prepared, nonce + 1).await);
    }

    assert_eq!(channels.channels[&1].jobs.len(), MAX_DECLARED_CHANNEL_JOBS);
    assert_eq!(
        short_extranonce_reply(&mut channels, 1, declared[0]).await,
        "stale-share"
    );
    assert_eq!(
        short_extranonce_reply(&mut channels, 1, declared[1]).await,
        ERROR_CODE_SUBMIT_SHARES_BAD_EXTRANONCE_SIZE
    );
}

/// Declared jobs do not count towards the pool's own: beside one, a channel
/// still remembers `MAX_CHANNEL_JOBS` of the pool's jobs and drops the
/// oldest of those.
#[tokio::test]
async fn the_pool_s_own_jobs_keep_their_limit_beside_declared_ones() {
    let (ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    open_declaring_channel(&mut channels).await;
    let prepared = test_bch_prepared();
    install_declared_job(&mut channels, &prepared, 1).await;

    let first = extended_job_id(&channels.on_template(&prepared).await);
    let second = extended_job_id(&channels.on_template(&prepared).await);
    for _ in 1..MAX_CHANNEL_JOBS {
        channels.on_template(&prepared).await;
    }

    let jobs = &channels.channels[&1].jobs;
    assert_eq!(
        jobs.values().filter(|job| !job.declared).count(),
        MAX_CHANNEL_JOBS
    );
    assert_eq!(jobs.values().filter(|job| job.declared).count(), 1);
    assert_eq!(
        short_extranonce_reply(&mut channels, 1, first).await,
        "stale-share"
    );
    assert_eq!(
        short_extranonce_reply(&mut channels, 1, second).await,
        ERROR_CODE_SUBMIT_SHARES_BAD_EXTRANONCE_SIZE
    );
}

/// A job a channel drops leaves the tracker with it, on a channel that has
/// been sent more jobs than it remembers.
#[tokio::test]
async fn the_tracker_holds_only_the_jobs_channels_remember() {
    let (ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let tracker = Arc::clone(&ctx.tracker_handle);
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    open_declaring_channel(&mut channels).await;
    let prepared = test_bch_prepared();

    for _ in 0..=MAX_CHANNEL_JOBS {
        channels.on_template(&prepared).await;
    }

    assert_eq!(channels.channels[&1].jobs.len(), MAX_CHANNEL_JOBS);
    assert_eq!(tracker.job_count(), MAX_CHANNEL_JOBS);
}

/// Closing its channels leaves only the node's latest job, which the
/// coinbase metrics read.
#[tokio::test]
async fn closed_channels_leave_only_the_latest_job() {
    let (ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let tracker = Arc::clone(&ctx.tracker_handle);
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    open_declaring_channel(&mut channels).await;
    let prepared = test_bch_prepared();
    install_declared_job(&mut channels, &prepared, 1).await;
    channels.on_template(&prepared).await;
    channels.on_template(&prepared).await;
    assert!(tracker.job_count() > 1);

    channels.close_all().await;

    assert_eq!(tracker.job_count(), 1);
    assert!(tracker.get_job(tracker.get_latest_job_id()).is_some());
}

/// A node that stops drops its metrics actor while miners are connected; each
/// connection still closes in order.
#[tokio::test]
async fn a_miner_still_connected_when_the_node_stops_leaves_in_order() {
    let (ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    open_declaring_channel(&mut channels).await;
    channels.ctx.metrics = stopped_test_metrics_handle();

    channels.close_all().await;

    assert!(channels.channels.is_empty());
}

/// A connection that ends without closing its channels takes their jobs too.
#[tokio::test]
async fn a_dropped_connection_leaves_only_the_latest_job() {
    let (ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let tracker = Arc::clone(&ctx.tracker_handle);
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    open_declaring_channel(&mut channels).await;
    let prepared = test_bch_prepared();
    channels.on_template(&prepared).await;
    channels.on_template(&prepared).await;

    drop(channels);

    assert_eq!(tracker.job_count(), 1);
}

/// A TLV field (sv2-spec 3.4.3), its header little-endian as sv2-spec 3.1
/// serializes every multibyte field.
fn tlv_field(extension_type: u16, field_type: u8, value: &[u8]) -> Vec<u8> {
    let mut field = Vec::with_capacity(TLV_HEADER_LENGTH + value.len());
    field.extend_from_slice(&extension_type.to_le_bytes());
    field.push(field_type);
    field.extend_from_slice(&u16::try_from(value.len()).unwrap().to_le_bytes());
    field.extend_from_slice(value);
    field
}

/// The Worker-Specific Hashrate Tracking field naming `name`.
fn worker_name_field(name: &[u8]) -> Vec<u8> {
    tlv_field(WORKER_TRACKING_EXTENSION, USER_IDENTITY_FIELD, name)
}

/// The `SubmitSharesExtended` payload of a share with `nonce` on the first
/// job of the channel `opened` opened, followed by `trailing`.
fn extended_share(opened: &[Vec<u8>], nonce: u32, trailing: &[u8]) -> Vec<u8> {
    let mut success_payload = payload(&opened[0]);
    let channel_id = OpenExtendedMiningChannelSuccess::from_bytes(&mut success_payload)
        .unwrap()
        .channel_id;
    let job_frame = opened
        .iter()
        .find(|frame| frame_type(frame) == MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB)
        .unwrap();
    let mut job_payload = payload(job_frame);
    let job = NewExtendedMiningJob::from_bytes(&mut job_payload).unwrap();
    let mut share = binary_sv2::to_bytes(SubmitSharesExtended {
        channel_id,
        sequence_number: nonce,
        job_id: job.job_id,
        nonce,
        ntime: test_bch_prepared().template().curtime,
        version: job.version,
        extranonce: B032::new(&[0u8; 8]).unwrap(),
    })
    .unwrap();
    share.extend_from_slice(trailing);
    share
}

/// The TLV header is little-endian, as sv2-spec 3.1 serializes every
/// multibyte field, the reference codec reads it and Knuth sends it. The
/// `0x0002` extension's example prints it big-endian, `00 02 01 00 0A`; read
/// little-endian those bytes are extension `0x0200` with a length past the
/// end, so they name no worker.
#[test]
fn the_worker_name_field_is_read_little_endian() {
    let field = worker_name_field(b"Worker_001");
    let mut big_endian = vec![0x00, 0x02, 0x01, 0x00, 0x0a];
    big_endian.extend_from_slice(b"Worker_001");

    assert_eq!(field[..TLV_HEADER_LENGTH], [0x02, 0x00, 0x01, 0x0a, 0x00]);
    assert_eq!(named_worker(&field), NamedWorker::Named("Worker_001"));
    assert_eq!(named_worker(&big_endian), NamedWorker::Unnamed);
}

/// A proxy that aggregates two machines into one extended channel names
/// each machine's shares with Worker-Specific Hashrate Tracking (`0x0002`):
/// the node's metrics count two workers, both under the channel's payout
/// address, and the channel's own worker is credited nothing.
#[tokio::test]
async fn named_shares_count_as_separate_workers_of_the_channel_s_address() {
    let (ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    assert!(channels.grant_worker_tracking());
    let mut open = open_extended_request(&format!("{}.rig", bch_identity()));
    let opened = channels
        .handle(
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
            &mut open,
            Some(test_bch_prepared()),
        )
        .await
        .unwrap();
    let mut first = extended_share(&opened, 1, &worker_name_field(b"Worker_001"));
    let mut second = extended_share(&opened, 2, &worker_name_field(b"Worker_002"));

    let first_reply = channels
        .handle(MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED, &mut first, None)
        .await
        .unwrap();
    let second_reply = channels
        .handle(MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED, &mut second, None)
        .await
        .unwrap();

    assert_eq!(
        frame_type(&first_reply[0]),
        MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS
    );
    assert_eq!(
        frame_type(&second_reply[0]),
        MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS
    );
    let payout = channels.channels[&1].session.btcaddress.clone().unwrap();
    let metrics = channels.ctx.metrics.get_metrics().await;
    assert_eq!(metrics.users.len(), 1);
    let workers = &metrics.users[&payout].workers;
    assert!(workers["Worker_001"].active);
    assert!(workers["Worker_001"].shares_valid_total > 0);
    assert!(workers["Worker_002"].active);
    assert!(workers["Worker_002"].shares_valid_total > 0);
    assert_eq!(workers["rig"].shares_valid_total, 0);
}

/// A share without a worker name, on a connection that negotiated
/// `0x0002`, counts as the channel's own worker, as before.
#[tokio::test]
async fn an_unnamed_share_counts_as_the_channel_s_own_worker() {
    let (ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    assert!(channels.grant_worker_tracking());
    let mut open = open_extended_request(&format!("{}.rig", bch_identity()));
    let opened = channels
        .handle(
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
            &mut open,
            Some(test_bch_prepared()),
        )
        .await
        .unwrap();
    let mut share = extended_share(&opened, 1, &[]);

    let reply = channels
        .handle(MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED, &mut share, None)
        .await
        .unwrap();

    assert_eq!(frame_type(&reply[0]), MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS);
    let payout = channels.channels[&1].session.btcaddress.clone().unwrap();
    let metrics = channels.ctx.metrics.get_metrics().await;
    let workers = &metrics.users[&payout].workers;
    assert_eq!(workers.len(), 1);
    assert!(workers["rig"].shares_valid_total > 0);
}

/// A worker name of 32 bytes, the most `0x0002` allows, names its share.
/// One byte more refuses the share with `invalid-share`: a TLV field past
/// its length limit rejects the message (sv2-spec 3.4.3).
#[tokio::test]
async fn a_worker_name_over_32_bytes_refuses_the_share() {
    let (ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    assert!(channels.grant_worker_tracking());
    let mut open = open_extended_request(&format!("{}.rig", bch_identity()));
    let opened = channels
        .handle(
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
            &mut open,
            Some(test_bch_prepared()),
        )
        .await
        .unwrap();
    let longest = "w".repeat(32);
    let too_long = "w".repeat(33);
    let mut fits = extended_share(&opened, 1, &worker_name_field(longest.as_bytes()));
    let mut refused = extended_share(&opened, 2, &worker_name_field(too_long.as_bytes()));

    let fits_reply = channels
        .handle(MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED, &mut fits, None)
        .await
        .unwrap();
    let refused_reply = channels
        .handle(MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED, &mut refused, None)
        .await
        .unwrap();

    assert_eq!(
        frame_type(&fits_reply[0]),
        MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS
    );
    let mut refused_payload = payload(&refused_reply[0]);
    assert_eq!(
        SubmitSharesError::from_bytes(&mut refused_payload)
            .unwrap()
            .error_code
            .as_utf8_or_hex(),
        ERROR_CODE_SUBMIT_SHARES_INVALID_SHARE
    );
    let payout = channels.channels[&1].session.btcaddress.clone().unwrap();
    let metrics = channels.ctx.metrics.get_metrics().await;
    let workers = &metrics.users[&payout].workers;
    assert!(workers[longest.as_str()].shares_valid_total > 0);
    assert!(!workers.contains_key(too_long.as_str()));
    assert_eq!(workers["rig"].shares_valid_total, 0);
}

/// A worker name is a `STR0_255`, so a byte outside printable ASCII closes
/// the connection (CHIP-2026-12 Wire Encoding, `BCH-04`): `0x1F` and `0x7F`,
/// one past each end, and bytes that are not UTF-8 close it; `0x20` and
/// `0x7E`, the ends themselves, name the worker.
#[tokio::test]
async fn a_worker_name_outside_printable_ascii_closes_the_connection() {
    for (name, closes) in [
        (&[0xff, 0xfe][..], true),
        (&b"rig\x1f"[..], true),
        (&b"rig\x7f"[..], true),
        (&b"rig\x20"[..], false),
        (&b"rig\x7e"[..], false),
    ] {
        let (ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
        let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
        assert!(channels.grant_worker_tracking());
        let mut open = open_extended_request(&format!("{}.rig", bch_identity()));
        let opened = channels
            .handle(
                MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
                &mut open,
                Some(test_bch_prepared()),
            )
            .await
            .unwrap();
        let mut share = extended_share(&opened, 1, &worker_name_field(name));

        let reply = channels
            .handle(MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED, &mut share, None)
            .await;

        assert_eq!(reply.is_err(), closes, "worker name {name:?}");
    }
}

/// TLV fields the node does not use are skipped: a later field type of
/// `0x0002` and another extension's field after the worker name leave the
/// share named and accepted.
#[tokio::test]
async fn unexpected_tlv_fields_beside_the_worker_name_are_ignored() {
    let (ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    assert!(channels.grant_worker_tracking());
    let mut open = open_extended_request(&format!("{}.rig", bch_identity()));
    let opened = channels
        .handle(
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
            &mut open,
            Some(test_bch_prepared()),
        )
        .await
        .unwrap();
    let trailing = [
        worker_name_field(b"Worker_001"),
        tlv_field(WORKER_TRACKING_EXTENSION, 0x02, b"a later field"),
        tlv_field(0x0003, 0x01, b"another extension"),
    ]
    .concat();
    let mut share = extended_share(&opened, 1, &trailing);

    let reply = channels
        .handle(MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED, &mut share, None)
        .await
        .unwrap();

    assert_eq!(frame_type(&reply[0]), MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS);
    let payout = channels.channels[&1].session.btcaddress.clone().unwrap();
    let metrics = channels.ctx.metrics.get_metrics().await;
    assert!(metrics.users[&payout].workers["Worker_001"].shares_valid_total > 0);
}

/// Without `0x0002` negotiated, the node ignores TLV fields after a
/// `SubmitSharesExtended`, as the extension requires: a worker name, even
/// one too long, neither names nor refuses the share.
#[tokio::test]
async fn worker_names_are_ignored_on_a_connection_that_did_not_negotiate_them() {
    let (ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let mut open = open_extended_request(&format!("{}.rig", bch_identity()));
    let opened = channels
        .handle(
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
            &mut open,
            Some(test_bch_prepared()),
        )
        .await
        .unwrap();
    let too_long = "w".repeat(40);
    let mut named = extended_share(&opened, 1, &worker_name_field(b"Worker_001"));
    let mut overlong = extended_share(&opened, 2, &worker_name_field(too_long.as_bytes()));

    let named_reply = channels
        .handle(MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED, &mut named, None)
        .await
        .unwrap();
    let overlong_reply = channels
        .handle(MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED, &mut overlong, None)
        .await
        .unwrap();

    assert_eq!(
        frame_type(&named_reply[0]),
        MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS
    );
    assert_eq!(
        frame_type(&overlong_reply[0]),
        MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS
    );
    let payout = channels.channels[&1].session.btcaddress.clone().unwrap();
    let metrics = channels.ctx.metrics.get_metrics().await;
    let workers = &metrics.users[&payout].workers;
    assert_eq!(workers.len(), 1);
    assert!(workers["rig"].shares_valid_total > 0);
}

/// Bytes after a `SubmitSharesExtended` that are not a whole run of TLV
/// fields are ignored, as before: a field whose length runs past the end, a
/// header cut short, and a whole field followed by stray bytes all leave
/// the share accepted as the channel's own worker.
#[tokio::test]
async fn trailing_bytes_that_are_not_tlv_fields_keep_the_channel_s_worker() {
    let (ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    assert!(channels.grant_worker_tracking());
    let mut open = open_extended_request(&format!("{}.rig", bch_identity()));
    let opened = channels
        .handle(
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
            &mut open,
            Some(test_bch_prepared()),
        )
        .await
        .unwrap();
    let field = worker_name_field(b"Worker_001");
    let mut stray_bytes = field.clone();
    stray_bytes.extend_from_slice(&[0x00, 0x01]);
    let mut overrun = extended_share(&opened, 1, &field[..field.len() - 1]);
    let mut cut_short = extended_share(&opened, 2, &field[..3]);
    let mut stray = extended_share(&opened, 3, &stray_bytes);

    let overrun_reply = channels
        .handle(MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED, &mut overrun, None)
        .await
        .unwrap();
    let cut_short_reply = channels
        .handle(MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED, &mut cut_short, None)
        .await
        .unwrap();
    let stray_reply = channels
        .handle(MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED, &mut stray, None)
        .await
        .unwrap();

    assert_eq!(
        frame_type(&overrun_reply[0]),
        MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS
    );
    assert_eq!(
        frame_type(&cut_short_reply[0]),
        MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS
    );
    assert_eq!(
        frame_type(&stray_reply[0]),
        MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS
    );
    let payout = channels.channels[&1].session.btcaddress.clone().unwrap();
    let metrics = channels.ctx.metrics.get_metrics().await;
    let workers = &metrics.users[&payout].workers;
    assert_eq!(workers.len(), 1);
    assert!(workers["rig"].shares_valid_total > 0);
}

/// `0x0002` covers `SubmitSharesExtended` only: a worker name after a
/// `SubmitSharesStandard` is ignored, and the share counts as the channel's
/// own worker.
#[tokio::test]
async fn a_standard_share_reads_no_worker_name() {
    let (ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    assert!(channels.grant_worker_tracking());
    let identity = format!("{}.rig", bch_identity());
    let mut open = binary_sv2::to_bytes(OpenStandardMiningChannel {
        request_id: 1,
        user_identity: identity.as_str().try_into().unwrap(),
        nominal_hash_rate: 1.0e15,
        max_target: U256::new(&[0xff; 32]).unwrap(),
    })
    .unwrap();
    let opened = channels
        .handle(
            MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL,
            &mut open,
            Some(test_bch_prepared()),
        )
        .await
        .unwrap();
    let job_frame = opened
        .iter()
        .find(|frame| frame_type(frame) == MESSAGE_TYPE_NEW_MINING_JOB)
        .unwrap();
    let mut job_payload = payload(job_frame);
    let job = NewMiningJob::from_bytes(&mut job_payload).unwrap();
    let mut share = binary_sv2::to_bytes(SubmitSharesStandard {
        channel_id: 1,
        sequence_number: 1,
        job_id: job.job_id,
        nonce: 1,
        ntime: test_bch_prepared().template().curtime,
        version: job.version,
    })
    .unwrap();
    share.extend_from_slice(&worker_name_field(b"Worker_001"));

    let reply = channels
        .handle(MESSAGE_TYPE_SUBMIT_SHARES_STANDARD, &mut share, None)
        .await
        .unwrap();

    assert_eq!(frame_type(&reply[0]), MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS);
    let payout = channels.channels[&1].session.btcaddress.clone().unwrap();
    let metrics = channels.ctx.metrics.get_metrics().await;
    let workers = &metrics.users[&payout].workers;
    assert_eq!(workers.len(), 1);
    assert!(workers["rig"].shares_valid_total > 0);
}

/// Closing a channel marks every worker its shares named inactive, with its
/// own, as an SV1 worker becomes inactive when its connection ends.
#[tokio::test]
async fn closing_a_channel_marks_its_named_workers_inactive() {
    let (ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    assert!(channels.grant_worker_tracking());
    let mut open = open_extended_request(&format!("{}.rig", bch_identity()));
    let opened = channels
        .handle(
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
            &mut open,
            Some(test_bch_prepared()),
        )
        .await
        .unwrap();
    let mut first = extended_share(&opened, 1, &worker_name_field(b"Worker_001"));
    let mut second = extended_share(&opened, 2, &worker_name_field(b"Worker_002"));
    channels
        .handle(MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED, &mut first, None)
        .await
        .unwrap();
    channels
        .handle(MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED, &mut second, None)
        .await
        .unwrap();
    let payout = channels.channels[&1].session.btcaddress.clone().unwrap();

    channels.close_all().await;

    let metrics = channels.ctx.metrics.get_metrics().await;
    let workers = &metrics.users[&payout].workers;
    assert!(!workers["Worker_001"].active);
    assert!(!workers["Worker_002"].active);
    assert!(!workers["rig"].active);
}

/// A channel whose shares already named [`MAX_WORKER_NAMES_PER_CHANNEL`]
/// workers counts a share with a new name as its own worker, so one client
/// cannot grow the node's metrics without bound. A name it has seen still
/// counts as itself.
#[tokio::test]
async fn a_new_worker_name_past_the_channel_s_limit_counts_as_its_own_worker() {
    let (ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    assert!(channels.grant_worker_tracking());
    let mut open = open_extended_request(&format!("{}.rig", bch_identity()));
    let opened = channels
        .handle(
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
            &mut open,
            Some(test_bch_prepared()),
        )
        .await
        .unwrap();
    channels.channels.get_mut(&1).unwrap().worker_names = (0..MAX_WORKER_NAMES_PER_CHANNEL)
        .map(|index| format!("machine{index}"))
        .collect();
    let mut new_name = extended_share(&opened, 1, &worker_name_field(b"Worker_001"));
    let mut seen_name = extended_share(&opened, 2, &worker_name_field(b"machine7"));

    channels
        .handle(MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED, &mut new_name, None)
        .await
        .unwrap();
    channels
        .handle(MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED, &mut seen_name, None)
        .await
        .unwrap();

    let payout = channels.channels[&1].session.btcaddress.clone().unwrap();
    let metrics = channels.ctx.metrics.get_metrics().await;
    let workers = &metrics.users[&payout].workers;
    assert!(!workers.contains_key("Worker_001"));
    assert!(workers["rig"].shares_valid_total > 0);
    assert!(workers["machine7"].shares_valid_total > 0);
}

/// A worker name stays on this node. The share queued for Hydrapool's PPLNS
/// store carries it in memory, for the metrics, and neither of the share's
/// encodings, the store's or serde's, holds it. A share-chain emission has
/// no worker field at all.
#[tokio::test]
async fn a_worker_name_never_reaches_a_serialized_share() {
    let (mut ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let (pplns_shares_tx, mut pplns_shares_rx) = mpsc::channel(10);
    ctx.mode = PoolMode::Hydrapool;
    ctx.pplns_shares_tx = pplns_shares_tx;
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    assert!(channels.grant_worker_tracking());
    let mut open = open_extended_request(&format!("{}.rig", bch_identity()));
    let opened = channels
        .handle(
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
            &mut open,
            Some(test_bch_prepared()),
        )
        .await
        .unwrap();
    // Any hash meets the job's target, so Hydrapool queues the share.
    let job_id = extended_job_id(&opened);
    channels
        .channels
        .get_mut(&1)
        .unwrap()
        .jobs
        .get_mut(&job_id)
        .unwrap()
        .target = Target::from_le_bytes([0xff; 32]);
    let mut share = extended_share(&opened, 1, &worker_name_field(b"Worker_001"));

    let reply = channels
        .handle(MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED, &mut share, None)
        .await
        .unwrap();

    assert_eq!(frame_type(&reply[0]), MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS);
    let queued = pplns_shares_rx.try_recv().unwrap();
    assert_eq!(queued.workername.as_deref(), Some("Worker_001"));
    let stored = serialize(&queued);
    assert!(
        !stored
            .windows(b"Worker_001".len())
            .any(|window| window == b"Worker_001")
    );
    assert!(
        !serde_json::to_string(&queued)
            .unwrap()
            .contains("Worker_001")
    );
}

#[tokio::test]
async fn a_pausing_channel_holds_two_share_tips_takes_blocks_and_releases_on_close() {
    let (mut ctx, mut emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    ctx.metrics = metrics::spawn_test_metrics_handle();
    let budget = Arc::clone(&ctx.longer_jobs_budget);
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let base = test_bch_prepared();
    let mut base_template = base.template().as_ref().clone();
    base_template.bits = "1d00ffff".to_string();
    let weights = base.pplns_weights().unwrap().clone();
    let bits = CompactTarget::from_consensus(0x1c40_0000);
    let mut open = open_extended_request(&format!("{}.rig", bch_identity()));
    let opened = channels
        .handle(
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
            &mut open,
            Some(Arc::clone(&base)),
        )
        .await
        .unwrap();
    let mut nonce = 1u32;
    let mut last_job_id = extended_job_id(&opened);
    assert!(last_job_id > 0);
    tokio::time::pause();

    for round in 0u8..10 {
        let round_prepared = Arc::new(
            test_bch_prepared_builder(
                BlockHash::from_byte_array([10 + round; 32]),
                base_template.clone(),
                weights.clone(),
                (None, None),
                (None, None),
                None,
            )
            .bits(bits)
            .weak_shares(crate::shares::weak::WEAK_RATIO_MAX, Vec::new(), 0)
            .weak_target(Some(Target::from_compact(bits)))
            .recent_uncle_rate(Some(0.02))
            .build()
            .unwrap(),
        );
        let frames = channels.on_template(&round_prepared).await;
        assert!(!frames.is_empty());
        last_job_id = extended_job_id(&frames);
        tokio::time::advance(Duration::from_secs(2)).await;
        for _ in 0..10 {
            let mut share = binary_sv2::to_bytes(SubmitSharesExtended {
                channel_id: 1,
                sequence_number: nonce,
                job_id: last_job_id,
                nonce,
                ntime: base_template.curtime,
                version: base_template.version as u32,
                extranonce: B032::new(&[0u8; 8]).unwrap(),
            })
            .unwrap();
            nonce += 1;
            let reply = channels
                .handle(MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED, &mut share, None)
                .await
                .unwrap();
            assert_eq!(frame_type(&reply[0]), MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS);
            while emissions.try_recv().is_ok() {}
        }
        tokio::time::advance(Duration::from_secs(8)).await;
    }

    let pool_hashrate = channels.channels[&1]
        .longer_jobs
        .estimate()
        .unwrap()
        .channel_hashrate
        .unwrap()
        * 10.0;
    let first_skip = Arc::new(
        test_bch_prepared_builder(
            BlockHash::from_byte_array([31; 32]),
            base_template.clone(),
            weights.clone(),
            (None, None),
            (None, None),
            None,
        )
        .bits(bits)
        .weak_shares(crate::shares::weak::WEAK_RATIO_MAX, Vec::new(), 0)
        .weak_target(Some(Target::from_compact(bits)))
        .pool_hashrate(Some(pool_hashrate))
        .recent_uncle_rate(Some(0.02))
        .build()
        .unwrap(),
    );
    assert!(channels.on_template(&first_skip).await.is_empty());
    assert!(channels.channels[&1].longer_jobs.is_active());
    assert_eq!(budget.lock().unwrap().active_claims(), 1);
    let held_job_id = last_job_id;

    let second_skip = Arc::new(
        test_bch_prepared_builder(
            BlockHash::from_byte_array([32; 32]),
            base_template.clone(),
            weights.clone(),
            (None, None),
            (None, None),
            None,
        )
        .bits(bits)
        .weak_shares(crate::shares::weak::WEAK_RATIO_MAX, Vec::new(), 0)
        .weak_target(Some(Target::from_compact(bits)))
        .pool_hashrate(Some(pool_hashrate))
        .recent_uncle_rate(Some(0.02))
        .build()
        .unwrap(),
    );
    assert!(channels.on_template(&second_skip).await.is_empty());

    let mut held_share = binary_sv2::to_bytes(SubmitSharesExtended {
        channel_id: 1,
        sequence_number: nonce,
        job_id: held_job_id,
        nonce,
        ntime: base_template.curtime,
        version: base_template.version as u32,
        extranonce: B032::new(&[0u8; 8]).unwrap(),
    })
    .unwrap();
    let held_reply = channels
        .handle(MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED, &mut held_share, None)
        .await
        .unwrap();
    assert_eq!(
        frame_type(&held_reply[0]),
        MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS
    );
    assert!(channels.channels[&1].answers.behind().is_none());

    let third_share = Arc::new(
        test_bch_prepared_builder(
            BlockHash::from_byte_array([33; 32]),
            base_template.clone(),
            weights.clone(),
            (None, None),
            (None, None),
            None,
        )
        .bits(bits)
        .weak_shares(crate::shares::weak::WEAK_RATIO_MAX, Vec::new(), 0)
        .weak_target(Some(Target::from_compact(bits)))
        .pool_hashrate(Some(pool_hashrate))
        .recent_uncle_rate(Some(0.02))
        .build()
        .unwrap(),
    );
    let third_frames = channels.on_template(&third_share).await;
    assert!(
        third_frames
            .iter()
            .any(|frame| frame_type(frame) == MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB)
    );

    let mut new_block_template = base_template.clone();
    new_block_template.previousblockhash =
        "0000000000000000000000000000000000000000000000000000000000000099".to_string();
    let new_block = Arc::new(
        test_bch_prepared_builder(
            BlockHash::from_byte_array([34; 32]),
            new_block_template,
            weights,
            (None, None),
            (None, None),
            None,
        )
        .bits(bits)
        .weak_shares(crate::shares::weak::WEAK_RATIO_MAX, Vec::new(), 0)
        .weak_target(Some(Target::from_compact(bits)))
        .pool_hashrate(Some(pool_hashrate))
        .recent_uncle_rate(Some(0.02))
        .build()
        .unwrap(),
    );
    let block_frames = channels.on_template(&new_block).await;
    assert!(
        block_frames
            .iter()
            .any(|frame| frame_type(frame) == MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB)
    );
    assert!(
        block_frames
            .iter()
            .any(|frame| frame_type(frame) == MESSAGE_TYPE_MINING_SET_NEW_PREV_HASH)
    );

    channels.close_all().await;
    assert_eq!(budget.lock().unwrap().active_claims(), 0);
}

#[tokio::test]
async fn a_pausing_channel_leaves_longer_jobs_when_its_difficulty_band_gets_heavier() {
    let (mut ctx, mut emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    ctx.metrics = metrics::spawn_test_metrics_handle();
    let budget = Arc::clone(&ctx.longer_jobs_budget);
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let base = test_bch_prepared();
    let mut base_template = base.template().as_ref().clone();
    base_template.bits = "1d00ffff".to_string();
    let weights = base.pplns_weights().unwrap().clone();
    let bits = CompactTarget::from_consensus(0x1c40_0000);
    let mut open = open_extended_request(&format!("{}.rig", bch_identity()));
    let _opened = channels
        .handle(
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
            &mut open,
            Some(Arc::clone(&base)),
        )
        .await
        .unwrap();
    let payout = channels.channels[&1].session.btcaddress.clone().unwrap();
    let mut nonce = 1u32;
    tokio::time::pause();

    for round in 0u8..10 {
        let round_prepared = Arc::new(
            test_bch_prepared_builder(
                BlockHash::from_byte_array([40 + round; 32]),
                base_template.clone(),
                weights.clone(),
                (None, None),
                (None, None),
                None,
            )
            .bits(bits)
            .weak_shares(crate::shares::weak::WEAK_RATIO_MAX, Vec::new(), 0)
            .weak_target(Some(Target::from_compact(bits)))
            .recent_uncle_rate(Some(0.02))
            .build()
            .unwrap(),
        );
        let frames = channels.on_template(&round_prepared).await;
        let job_id = extended_job_id(&frames);
        tokio::time::advance(Duration::from_secs(2)).await;
        for _ in 0..10 {
            let mut share = binary_sv2::to_bytes(SubmitSharesExtended {
                channel_id: 1,
                sequence_number: nonce,
                job_id,
                nonce,
                ntime: base_template.curtime,
                version: base_template.version as u32,
                extranonce: B032::new(&[0u8; 8]).unwrap(),
            })
            .unwrap();
            nonce += 1;
            let reply = channels
                .handle(MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED, &mut share, None)
                .await
                .unwrap();
            assert_eq!(frame_type(&reply[0]), MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS);
            while emissions.try_recv().is_ok() {}
        }
        tokio::time::advance(Duration::from_secs(8)).await;
    }

    let pool_hashrate = channels.channels[&1]
        .longer_jobs
        .estimate()
        .unwrap()
        .channel_hashrate
        .unwrap()
        * 10.0;
    let entered_prepared = Arc::new(
        test_bch_prepared_builder(
            BlockHash::from_byte_array([60; 32]),
            base_template.clone(),
            weights.clone(),
            (None, None),
            (None, None),
            None,
        )
        .bits(bits)
        .weak_shares(crate::shares::weak::WEAK_RATIO_MAX, Vec::new(), 0)
        .weak_target(Some(Target::from_compact(bits)))
        .pool_hashrate(Some(pool_hashrate))
        .recent_uncle_rate(Some(0.02))
        .build()
        .unwrap(),
    );
    assert!(channels.on_template(&entered_prepared).await.is_empty());
    assert!(channels.channels[&1].longer_jobs.is_active());
    assert_eq!(budget.lock().unwrap().active_claims(), 1);

    channels.ctx.metrics = test_metrics_handle_measuring(&payout, 1.0e18);
    let heavier_prepared = Arc::new(
        test_bch_prepared_builder(
            BlockHash::from_byte_array([61; 32]),
            base_template,
            weights,
            (None, None),
            (None, None),
            None,
        )
        .bits(bits)
        .band_cap(4096)
        .share_rate_limit(Some(1.0))
        .target_ceiling(Some(CompactTarget::from_consensus(0x1d00_ffff)))
        .weak_shares(crate::shares::weak::WEAK_RATIO_MAX, Vec::new(), 0)
        .weak_target(Some(Target::from_compact(bits)))
        .pool_hashrate(Some(pool_hashrate))
        .recent_uncle_rate(Some(0.02))
        .build()
        .unwrap(),
    );
    let frames = channels.on_template(&heavier_prepared).await;
    assert!(!frames.is_empty());
    assert!(!channels.channels[&1].longer_jobs.is_active());
    assert_eq!(budget.lock().unwrap().active_claims(), 0);
}

#[tokio::test]
async fn a_pausing_channel_with_a_declared_job_does_not_hold_templates() {
    let (mut ctx, mut emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    ctx.metrics = metrics::spawn_test_metrics_handle();
    let budget = Arc::clone(&ctx.longer_jobs_budget);
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let base = test_bch_prepared();
    let mut base_template = base.template().as_ref().clone();
    base_template.bits = "1d00ffff".to_string();
    let weights = base.pplns_weights().unwrap().clone();
    let bits = CompactTarget::from_consensus(0x1c40_0000);
    let mut open = open_extended_request(&format!("{}.rig", bch_identity()));
    let _opened = channels
        .handle(
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
            &mut open,
            Some(Arc::clone(&base)),
        )
        .await
        .unwrap();
    let mut nonce = 1u32;
    tokio::time::pause();

    for round in 0u8..10 {
        let round_prepared = Arc::new(
            test_bch_prepared_builder(
                BlockHash::from_byte_array([70 + round; 32]),
                base_template.clone(),
                weights.clone(),
                (None, None),
                (None, None),
                None,
            )
            .bits(bits)
            .weak_shares(crate::shares::weak::WEAK_RATIO_MAX, Vec::new(), 0)
            .weak_target(Some(Target::from_compact(bits)))
            .recent_uncle_rate(Some(0.02))
            .build()
            .unwrap(),
        );
        let frames = channels.on_template(&round_prepared).await;
        let job_id = extended_job_id(&frames);
        tokio::time::advance(Duration::from_secs(2)).await;
        for _ in 0..10 {
            let mut share = binary_sv2::to_bytes(SubmitSharesExtended {
                channel_id: 1,
                sequence_number: nonce,
                job_id,
                nonce,
                ntime: base_template.curtime,
                version: base_template.version as u32,
                extranonce: B032::new(&[0u8; 8]).unwrap(),
            })
            .unwrap();
            nonce += 1;
            let reply = channels
                .handle(MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED, &mut share, None)
                .await
                .unwrap();
            assert_eq!(frame_type(&reply[0]), MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS);
            while emissions.try_recv().is_ok() {}
        }
        tokio::time::advance(Duration::from_secs(8)).await;
    }

    let pool_hashrate = channels.channels[&1]
        .longer_jobs
        .estimate()
        .unwrap()
        .channel_hashrate
        .unwrap()
        * 10.0;
    let entered_prepared = Arc::new(
        test_bch_prepared_builder(
            BlockHash::from_byte_array([90; 32]),
            base_template.clone(),
            weights.clone(),
            (None, None),
            (None, None),
            None,
        )
        .bits(bits)
        .weak_shares(crate::shares::weak::WEAK_RATIO_MAX, Vec::new(), 0)
        .weak_target(Some(Target::from_compact(bits)))
        .pool_hashrate(Some(pool_hashrate))
        .recent_uncle_rate(Some(0.02))
        .build()
        .unwrap(),
    );
    assert!(channels.on_template(&entered_prepared).await.is_empty());
    assert!(channels.channels[&1].longer_jobs.is_active());
    assert_eq!(budget.lock().unwrap().active_claims(), 1);

    let mut at_mark = base.template().as_ref().clone();
    at_mark.min_difficulty_mark = Some(MinDifficultyMark::Until(at_mark.curtime));
    let declared_prepared = test_bch_prepared_for_template(at_mark);
    let token = declared_prepared
        .mining_job_token([2; 32], declared_prepared.template().curtime)
        .unwrap();
    let (mut request_bytes, declared) = test_bch_custom_job(
        Arc::clone(&declared_prepared),
        token,
        vec![],
        false,
        declared_prepared.template().coinbasevalue,
    );
    let request = SetCustomMiningJob::from_bytes(&mut request_bytes).unwrap();
    let install_frames = channels
        .install_custom_job(&request, Vec::new(), declared, Some(declared_prepared))
        .await
        .unwrap();
    assert!(
        install_frames
            .iter()
            .any(|frame| frame_type(frame) == MESSAGE_TYPE_SET_CUSTOM_MINING_JOB_SUCCESS)
    );
    assert!(channels.channels[&1].jobs.values().any(|job| job.declared));

    let after_declared = Arc::new(
        test_bch_prepared_builder(
            BlockHash::from_byte_array([91; 32]),
            base_template,
            weights,
            (None, None),
            (None, None),
            None,
        )
        .bits(bits)
        .weak_shares(crate::shares::weak::WEAK_RATIO_MAX, Vec::new(), 0)
        .weak_target(Some(Target::from_compact(bits)))
        .pool_hashrate(Some(pool_hashrate))
        .recent_uncle_rate(Some(0.02))
        .build()
        .unwrap(),
    );
    let frames = channels.on_template(&after_declared).await;
    assert!(!frames.is_empty());
    assert!(!channels.channels[&1].longer_jobs.is_active());
    assert_eq!(budget.lock().unwrap().active_claims(), 0);
}
