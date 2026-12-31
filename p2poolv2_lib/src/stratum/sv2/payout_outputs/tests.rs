use super::*;
use crate::shares::bch_htlc::P2SH32_SCRIPT_LENGTH;
use crate::shares::coinbase_limit::CoinbaseLimit;
use crate::shares::share_version::BCH_SHARE_VERSION_3;
use crate::stratum::sv2::custom_job::validate_custom_job;
use crate::stratum::sv2::preparation::prepare_coinbase;
use crate::stratum::sv2::session::DeclaredJob;
use crate::stratum::work::coinbase::EXTRANONCE_SEPARATOR;
use crate::stratum::work::coinbase_tag::{MAX_COINBASE_TAG_BYTES, MAX_SCRIPT_HEAD_BYTES};
use crate::test_utils::{
    TEST_DECLARED_COINBASE_TAG, test_bch_custom_job_with_aux, test_bch_prepared,
    test_bch_prepared_at_version, test_bch_prepared_with_cuts, test_bch_prepared_with_payee_count,
    test_custom_job_from_payout_outputs, test_declared_script_head, test_declared_script_prefix,
    test_payout_outputs_request, test_share_chain_id,
};
use bitcoin::consensus::{deserialize, serialize};
use bitcoin::script::{Builder, PushBytesBuf};
use bitcoin::{Address, Amount, Network, PubkeyHash, TxOut};
use mining_sv2::SetCustomMiningJob;
use p2poolv2_config::DEFAULT_VERSION_MASK;
use std::sync::Arc;

/// The one frame a reply of at most 65,535 bytes of outputs is.
fn one(frames: Result<Vec<Vec<u8>>, String>) -> Vec<u8> {
    let mut frames = frames.unwrap();
    assert_eq!(frames.len(), 1);
    frames.pop().unwrap()
}

#[test]
fn request_payout_outputs_encodes_its_fields_in_order_little_endian() {
    let token = [0xaa; 3];
    let prev_hash = [0x11; 32];
    let head = [0x51, 0x52];
    let request = RequestPayoutOutputs {
        request_id: 0x0102_0304,
        mining_job_token: B0255::new(&token).unwrap(),
        available_payout_value: 0x0506_0708_090a_0b0c,
        height: 0x0d0e_0f10,
        prev_hash: U256::new(&prev_hash).unwrap(),
        nbits: 0x1112_1314,
        coinbase_script_head: B0255::new(&head).unwrap(),
        operator_name: "op".try_into().unwrap(),
        node_subversion: "/n:1/".try_into().unwrap(),
    };

    let mut bytes = binary_sv2::to_bytes(request.clone()).unwrap();

    assert_eq!(
        bytes,
        [
            &[0x04, 0x03, 0x02, 0x01][..],
            &[3, 0xaa, 0xaa, 0xaa],
            &[0x0c, 0x0b, 0x0a, 0x09, 0x08, 0x07, 0x06, 0x05],
            &[0x10, 0x0f, 0x0e, 0x0d],
            &[0x11; 32],
            &[0x14, 0x13, 0x12, 0x11],
            &[2, 0x51, 0x52],
            &[2],
            b"op",
            &[5],
            b"/n:1/",
        ]
        .concat()
    );
    assert_eq!(
        RequestPayoutOutputs::from_bytes(&mut bytes).unwrap(),
        request
    );
}

#[test]
fn verify_payout_outputs_encodes_its_fields_in_order_little_endian() {
    let token = [0xaa; 3];
    let prev_hash = [0x11; 32];
    let head = [0x51, 0x52];
    let request = VerifyPayoutOutputs {
        request_id: 0x0102_0304,
        mining_job_token: B0255::new(&token).unwrap(),
        user_identifier: "miner".try_into().unwrap(),
        available_payout_value: 0x0506_0708_090a_0b0c,
        height: 0x0d0e_0f10,
        prev_hash: U256::new(&prev_hash).unwrap(),
        nbits: 0x1112_1314,
        coinbase_script_head: B0255::new(&head).unwrap(),
        operator_name: "op".try_into().unwrap(),
        node_subversion: "/n:1/".try_into().unwrap(),
    };

    let mut bytes = binary_sv2::to_bytes(request.clone()).unwrap();

    assert_eq!(
        bytes,
        [
            &[0x04, 0x03, 0x02, 0x01][..],
            &[3, 0xaa, 0xaa, 0xaa],
            &[5],
            b"miner",
            &[0x0c, 0x0b, 0x0a, 0x09, 0x08, 0x07, 0x06, 0x05],
            &[0x10, 0x0f, 0x0e, 0x0d],
            &[0x11; 32],
            &[0x14, 0x13, 0x12, 0x11],
            &[2, 0x51, 0x52],
            &[2],
            b"op",
            &[5],
            b"/n:1/",
        ]
        .concat()
    );
    assert_eq!(
        VerifyPayoutOutputs::from_bytes(&mut bytes).unwrap(),
        request
    );
}

#[test]
fn success_and_error_replies_round_trip() {
    let outputs = [0x00];
    let prefix = [0x51];
    let success = RequestPayoutOutputsSuccess {
        request_id: 7,
        flags: EXACT_OUTPUTS,
        coinbase_tx_version: 2,
        coinbase_tx_input_n_sequence: 0xffff_fffe,
        coinbase_tx_locktime: 99,
        coinbase_tx_outputs: B064K::new(&outputs).unwrap(),
        coinbase_prefix: B0255::new(&prefix).unwrap(),
    };
    let error = RequestPayoutOutputsError {
        request_id: 7,
        error_code: STALE_PAYOUT_OUTPUTS.try_into().unwrap(),
    };

    let mut success_bytes = binary_sv2::to_bytes(success.clone()).unwrap();
    let mut error_bytes = binary_sv2::to_bytes(error.clone()).unwrap();

    assert_eq!(
        success_bytes,
        [
            7, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0, 0xfe, 0xff, 0xff, 0xff, 99, 0, 0, 0, 1, 0, 0x00, 1,
            0x51
        ]
    );
    assert_eq!(
        RequestPayoutOutputsSuccess::from_bytes(&mut success_bytes).unwrap(),
        success
    );
    assert_eq!(
        error_bytes,
        [&[7, 0, 0, 0, 20][..], b"stale-payout-outputs"].concat()
    );
    assert_eq!(
        RequestPayoutOutputsError::from_bytes(&mut error_bytes).unwrap(),
        error
    );
}

/// `PayoutOutputsStale` is a header alone: extension `0x5052` with the
/// channel bit clear, message type `0x03`, and an empty payload.
#[test]
fn the_stale_notice_is_an_empty_extension_frame() {
    assert_eq!(stale_frame().unwrap(), [0x52, 0x50, 0x03, 0, 0, 0]);
}

/// A verify reply is the request reply with the message type changed.
/// Success payloads match, and so do error payloads. A height of zero has
/// no lock time of height minus one, so both framers answer `invalid-request`.
#[test]
fn verify_replies_match_request_replies_except_the_message_type() {
    let prepared = test_bch_prepared();
    let template = prepared.template();
    let token = prepared
        .mining_job_token([0x11; 32], template.curtime)
        .unwrap();
    let head = test_declared_script_head(template.height);
    let identity = PayoutIdentity {
        payout: PayoutAddress::from(Address::p2pkh(
            PubkeyHash::from_byte_array([0x22; 20]),
            Network::Regtest,
        )),
        owner: ShareOwner::CashP2pkh([0x22; 20]),
    };
    let mut request_bytes =
        test_payout_outputs_request(7, &token, template, template.coinbasevalue, &head);
    let request = RequestPayoutOutputs::from_bytes(&mut request_bytes).unwrap();
    let build = || {
        prepare_payout_outputs(
            &request,
            &prepared,
            Some(&identity),
            Some(prepared.prev_share_blockhash()),
        )
        .unwrap()
    };

    let requested = one(answer_frame(&request, Ok(build()), false));
    let verified = one(verify_answer_frame(
        request.request_id,
        request.height,
        Ok(build()),
        false,
    ));
    assert_eq!(requested[2], REQUEST_PAYOUT_OUTPUTS_SUCCESS);
    assert_eq!(verified[2], VERIFY_PAYOUT_OUTPUTS_SUCCESS);
    assert_eq!(&requested[6..], &verified[6..]);

    let mut zero = request.clone();
    zero.height = 0;
    let requested = one(answer_frame(&zero, Ok(build()), false));
    let verified = one(verify_answer_frame(zero.request_id, 0, Ok(build()), false));
    assert_eq!(requested[2], REQUEST_PAYOUT_OUTPUTS_ERROR);
    assert_eq!(verified[2], VERIFY_PAYOUT_OUTPUTS_ERROR);
    assert_eq!(&requested[6..], &verified[6..]);
    let mut payload = requested[6..].to_vec();
    let error = RequestPayoutOutputsError::from_bytes(&mut payload).unwrap();
    assert_eq!(error.error_code.as_utf8_or_hex(), INVALID_REQUEST);
}

/// The outputs a request gets are the ones `/jd_prepare`'s builder makes for
/// the same token, identity, weights, revenue, height and prefix, and the
/// ones the custom-job validator rebuilds from the token's snapshot. The
/// prefix is the request's head, then the push of the tag the node writes.
#[test]
fn requested_outputs_are_the_bytes_jd_prepare_builds() {
    let fee_address = Address::p2pkh(PubkeyHash::from_byte_array([0xfe; 20]), Network::Regtest);
    let prepared = test_bch_prepared_with_cuts(Some(100), Some(fee_address.into()), Some(100));
    let template = prepared.template();
    let token = prepared
        .mining_job_token([0x11; 32], template.curtime)
        .unwrap();
    let value = template.coinbasevalue + 219;
    let head = test_declared_script_head(template.height);
    let prefix = test_declared_script_prefix(template.height);
    let payout = PayoutAddress::from(Address::p2pkh(
        PubkeyHash::from_byte_array([0x22; 20]),
        Network::Regtest,
    ));
    let owner = ShareOwner::CashP2pkh([0x22; 20]);
    let mut request_bytes = test_payout_outputs_request(1, &token, template, value, &head);
    let request = RequestPayoutOutputs::from_bytes(&mut request_bytes).unwrap();
    let identity = PayoutIdentity {
        payout: payout.clone(),
        owner,
    };

    let answered = prepare_payout_outputs(
        &request,
        &prepared,
        Some(&identity),
        Some(prepared.prev_share_blockhash()),
    )
    .unwrap();

    let jd_prepare = prepare_coinbase(
        &token,
        ShareCommitment::from_mining_job_token(&token, payout, owner).unwrap(),
        prepared.pplns_weights().unwrap(),
        value,
        template.height,
        BchCoinbase {
            prefix: prefix.clone(),
            merge_mining: MergeMiningCommitment::empty(),
        },
    )
    .unwrap();
    assert_eq!(answered.script_prefix(), prefix);
    assert_eq!(answered.prefix, jd_prepare.prefix);
    assert_eq!(answered.suffix, jd_prepare.suffix);
    let (mut custom_bytes, _) = test_bch_custom_job_with_aux(
        Arc::clone(&prepared),
        token,
        vec![],
        false,
        value,
        MergeMiningCommitment::empty(),
    );
    let custom = SetCustomMiningJob::from_bytes(&mut custom_bytes).unwrap();
    assert_eq!(answered.outputs(), custom.coinbase_tx_outputs.as_bytes());
    let outputs: Vec<TxOut> = deserialize(answered.outputs()).unwrap();
    assert_eq!(
        MergeMiningCommitment::from_output(&outputs[0]).unwrap(),
        MergeMiningCommitment::empty()
    );
    assert_eq!(
        outputs
            .iter()
            .map(|output| output.value.to_sat())
            .sum::<u64>(),
        value
    );
}

/// With per-share cuts the donation key is a payee in the window's weights
/// (`BCH_PER_SHARE_CUTS_RULE_TAG`). The outputs a Job Declaration client
/// requests split those same weights, so they pay the key, and every other
/// payee, exactly what the node's own job on the same window pays, though
/// the node passes its own 1% donation and fee as the notifier does.
#[tokio::test]
async fn requested_outputs_pay_the_per_share_donation_the_nodes_own_job_pays() {
    use crate::config::{BitcoinCashNetwork, example_donation_address};
    use crate::stratum::work::difficulty::validate::build_coinbase_from_components;
    use crate::stratum::work::prepared_notify::insert_miner_job;
    use crate::stratum::work::tracker::start_tracker_actor;
    use crate::test_utils::test_bch_prepared_with_weights_and_cuts;
    use std::collections::HashMap;

    let donation_key = example_donation_address(BitcoinCashNetwork::Regtest);
    let payee = |seed: u8| {
        PayoutAddress::from(Address::p2pkh(
            PubkeyHash::from_byte_array([seed; 20]),
            Network::Regtest,
        ))
    };
    // Two equal shares committing 1% each and genesis committing none, in
    // the window's units of 1 / 10^8 of a weight.
    let weights = HashMap::from([
        (payee(1), 9_900 * 10_000),
        (payee(2), 9_900 * 10_000),
        (payee(3), 100_000_000),
        (donation_key.clone(), 2 * 100 * 10_000),
    ]);
    let fee_address = PayoutAddress::from(Address::p2pkh(
        PubkeyHash::from_byte_array([0xfe; 20]),
        Network::Regtest,
    ));
    let prepared = test_bch_prepared_with_weights_and_cuts(
        test_bch_prepared().template().as_ref().clone(),
        weights,
        (Some(donation_key.clone()), Some(100)),
        (Some(fee_address.clone()), Some(100)),
        None,
    );
    let template = prepared.template();
    let value = template.coinbasevalue;

    let tracker = start_tracker_actor();
    let (job_id, _) = insert_miner_job(
        &prepared,
        Some(&payee(1)),
        Some(ShareOwner::CashP2pkh([1; 20])),
        None,
        None,
        &tracker,
    );
    let job = tracker.get_job(job_id).unwrap();
    let own = build_coinbase_from_components(
        &job.coinbase1,
        "00000000",
        "0000000000000000",
        &job.coinbase2,
    )
    .unwrap()
    .output;

    let token = prepared
        .mining_job_token([0x11; 32], template.curtime)
        .unwrap();
    let head = Builder::new()
        .push_int(i64::from(template.height))
        .push_slice(b"miner")
        .into_bytes();
    let mut request_bytes = test_payout_outputs_request(1, &token, template, value, &head);
    let request = RequestPayoutOutputs::from_bytes(&mut request_bytes).unwrap();
    let identity = PayoutIdentity {
        payout: payee(2),
        owner: ShareOwner::CashP2pkh([2; 20]),
    };
    let answered = prepare_payout_outputs(
        &request,
        &prepared,
        Some(&identity),
        Some(prepared.prev_share_blockhash()),
    )
    .unwrap();
    let requested: Vec<TxOut> = deserialize(answered.outputs()).unwrap();

    let payouts = |outputs: &[TxOut]| -> HashMap<bitcoin::ScriptBuf, u64> {
        outputs
            .iter()
            .filter(|output| !output.script_pubkey.is_op_return())
            .map(|output| (output.script_pubkey.clone(), output.value.to_sat()))
            .collect()
    };
    let own_payouts = payouts(&own);
    assert_eq!(payouts(&requested), own_payouts);
    assert_eq!(own_payouts[&donation_key.script_pubkey()], value / 150);
    assert_eq!(own_payouts.len(), 4);
    assert!(!own_payouts.contains_key(&fee_address.script_pubkey()));
}

/// A client that builds its custom job from the reply alone gets it
/// validated; the reply says exact outputs, version 2, sequence `0xfffffffe`,
/// the height less one, and the prefix: the head the client sent, then the
/// push of the tag the node writes.
#[test]
fn a_custom_job_built_from_the_reply_alone_is_valid() {
    let prepared = test_bch_prepared();
    let template = prepared.template();
    let token = prepared
        .mining_job_token([0x11; 32], template.curtime)
        .unwrap();
    let head = Builder::new()
        .push_int(i64::from(template.height))
        .push_slice(b"kth")
        .into_bytes();
    let payout = PayoutAddress::from(Address::p2pkh(
        PubkeyHash::from_byte_array([0x22; 20]),
        Network::Regtest,
    ));
    let owner = ShareOwner::CashP2pkh([0x22; 20]);
    let mut request_bytes =
        test_payout_outputs_request(1, &token, template, template.coinbasevalue, &head);
    let request = RequestPayoutOutputs::from_bytes(&mut request_bytes).unwrap();
    let answered = prepare_payout_outputs(
        &request,
        &prepared,
        Some(&PayoutIdentity {
            payout: payout.clone(),
            owner,
        }),
        Some(prepared.prev_share_blockhash()),
    );

    let frame = one(answer_frame(&request, answered, false));

    assert_eq!(frame[..3], [0x52, 0x50, REQUEST_PAYOUT_OUTPUTS_SUCCESS]);
    let mut payload = frame[6..].to_vec();
    let success = RequestPayoutOutputsSuccess::from_bytes(&mut payload).unwrap();
    assert_eq!(success.request_id, 1);
    assert_eq!(success.flags, EXACT_OUTPUTS);
    assert_eq!(success.coinbase_tx_version, 2);
    assert_eq!(success.coinbase_tx_input_n_sequence, 0xffff_fffe);
    assert_eq!(success.coinbase_tx_locktime, template.height - 1);
    assert_eq!(
        success.coinbase_prefix.as_bytes(),
        [head, tag_push(TEST_DECLARED_COINBASE_TAG)].concat()
    );
    let mut custom_bytes = test_custom_job_from_payout_outputs(&success, &token, template, &[]);
    let custom = SetCustomMiningJob::from_bytes(&mut custom_bytes).unwrap();
    let declared = DeclaredJob {
        prepared: Arc::clone(&prepared),
        transactions: None,
        declaration: None,
    };
    assert!(
        validate_custom_job(
            &custom,
            custom.coinbase_tx_outputs.as_bytes(),
            declared,
            payout,
            owner,
            DEFAULT_VERSION_MASK,
            u64::MAX
        )
        .is_ok()
    );
}

/// The outputs a miner with `max-coinbase=6000` requests while the window pays
/// `payees` miners, declared as a job the node checks: how many payees it pays
/// directly, whether it carries the payout tree, and its coinbase's bytes.
fn declared_within_six_thousand_bytes(payees: u32) -> (usize, bool, usize) {
    let payout = PayoutAddress::from(Address::p2pkh(
        PubkeyHash::from_byte_array([0x22; 20]),
        Network::Regtest,
    ));
    let owner = ShareOwner::CashP2pkh([0x22; 20]);
    let prepared = test_bch_prepared_at_version(payees, BCH_SHARE_VERSION_3)
        .for_declaration(None, Some(&payout), CoinbaseLimit::at_most(6_000).unwrap())
        .unwrap()
        .unwrap();
    let template = prepared.template();
    let token = prepared
        .mining_job_token([0x11; 32], template.curtime)
        .unwrap();
    let head = test_declared_script_head(template.height);
    let mut request_bytes =
        test_payout_outputs_request(1, &token, template, template.coinbasevalue, &head);
    let request = RequestPayoutOutputs::from_bytes(&mut request_bytes).unwrap();
    let answered = prepare_payout_outputs(
        &request,
        &prepared,
        Some(&PayoutIdentity {
            payout: payout.clone(),
            owner,
        }),
        Some(prepared.prev_share_blockhash()),
    );
    let coinbase_bytes = answered
        .as_ref()
        .map(|answered| answered.prefix.len() + EXTRANONCE_SEPARATOR.len() + answered.suffix.len())
        .unwrap();

    let frame = one(answer_frame(&request, answered, false));
    let mut payload = frame[6..].to_vec();
    let success = RequestPayoutOutputsSuccess::from_bytes(&mut payload).unwrap();
    let mut custom_bytes = test_custom_job_from_payout_outputs(&success, &token, template, &[]);
    let custom = SetCustomMiningJob::from_bytes(&mut custom_bytes).unwrap();
    validate_custom_job(
        &custom,
        custom.coinbase_tx_outputs.as_bytes(),
        DeclaredJob {
            prepared: Arc::clone(&prepared),
            transactions: None,
            declaration: None,
        },
        payout,
        owner,
        DEFAULT_VERSION_MASK,
        u64::MAX,
    )
    .unwrap();

    let outputs: Vec<TxOut> = deserialize(custom.coinbase_tx_outputs.as_bytes()).unwrap();
    let direct = outputs
        .iter()
        .filter(|output| output.script_pubkey.is_p2pkh())
        .count();
    let has_tree = outputs
        .iter()
        .any(|output| output.script_pubkey.len() == P2SH32_SCRIPT_LENGTH);
    (direct, has_tree, coinbase_bytes)
}

/// The last payout list that a coinbase of 6,000 bytes pays directly.
#[test]
fn requested_outputs_within_the_tokens_limit_pay_everybody_directly() {
    let (direct, has_tree, coinbase_bytes) = declared_within_six_thousand_bytes(166);

    assert_eq!((direct, has_tree), (166, false));
    assert!(coinbase_bytes <= 6_000);
}

/// One payee more, and the largest two go to the payout tree.
#[test]
fn requested_outputs_past_the_tokens_limit_pay_the_rest_through_the_tree() {
    let (direct, has_tree, coinbase_bytes) = declared_within_six_thousand_bytes(167);

    assert_eq!((direct, has_tree), (165, true));
    assert!(coinbase_bytes <= 6_000);
}

/// The share commitment binds the scriptSig prefix, so outputs answered for
/// one prefix do not validate under another: a job that writes another tag
/// after the same head is refused.
#[test]
fn a_custom_job_with_another_prefix_than_answered_is_refused() {
    let prepared = test_bch_prepared();
    let template = prepared.template();
    let token = prepared
        .mining_job_token([0x11; 32], template.curtime)
        .unwrap();
    let head = test_declared_script_head(template.height);
    let other_prefix = [
        head.clone(),
        tag_push(b"P2Poolv2\x0fother\x0fKnuth 1.7.0\x0fzg690z"),
    ]
    .concat();
    let payout = PayoutAddress::from(Address::p2pkh(
        PubkeyHash::from_byte_array([0x22; 20]),
        Network::Regtest,
    ));
    let owner = ShareOwner::CashP2pkh([0x22; 20]);
    let mut request_bytes =
        test_payout_outputs_request(1, &token, template, template.coinbasevalue, &head);
    let request = RequestPayoutOutputs::from_bytes(&mut request_bytes).unwrap();
    let answered = prepare_payout_outputs(
        &request,
        &prepared,
        Some(&PayoutIdentity {
            payout: payout.clone(),
            owner,
        }),
        Some(prepared.prev_share_blockhash()),
    );
    let mut payload = one(answer_frame(&request, answered, false))[6..].to_vec();
    let success = RequestPayoutOutputsSuccess::from_bytes(&mut payload).unwrap();
    let other = RequestPayoutOutputsSuccess {
        coinbase_prefix: B0255::new(&other_prefix).unwrap(),
        ..success
    };

    let mut custom_bytes = test_custom_job_from_payout_outputs(&other, &token, template, &[]);

    let custom = SetCustomMiningJob::from_bytes(&mut custom_bytes).unwrap();
    let declared = DeclaredJob {
        prepared: Arc::clone(&prepared),
        transactions: None,
        declaration: None,
    };
    assert_eq!(
        validate_custom_job(
            &custom,
            custom.coinbase_tx_outputs.as_bytes(),
            declared,
            payout,
            owner,
            DEFAULT_VERSION_MASK,
            u64::MAX
        )
        .unwrap_err(),
        "invalid-pplns-outputs"
    );
}

/// A client whose template pays 1,000 satoshis more than it asked outputs
/// for, and adds them to an output, declares another value: the validator
/// splits that value again and refuses the job.
#[test]
fn a_custom_job_paying_another_value_than_requested_is_refused() {
    let prepared = test_bch_prepared();
    let template = prepared.template();
    let token = prepared
        .mining_job_token([0x11; 32], template.curtime)
        .unwrap();
    let head = test_declared_script_head(template.height);
    let payout = PayoutAddress::from(Address::p2pkh(
        PubkeyHash::from_byte_array([0x22; 20]),
        Network::Regtest,
    ));
    let owner = ShareOwner::CashP2pkh([0x22; 20]);
    let mut request_bytes =
        test_payout_outputs_request(1, &token, template, template.coinbasevalue, &head);
    let request = RequestPayoutOutputs::from_bytes(&mut request_bytes).unwrap();
    let answered = prepare_payout_outputs(
        &request,
        &prepared,
        Some(&PayoutIdentity {
            payout: payout.clone(),
            owner,
        }),
        Some(prepared.prev_share_blockhash()),
    );
    let mut payload = one(answer_frame(&request, answered, false))[6..].to_vec();
    let success = RequestPayoutOutputsSuccess::from_bytes(&mut payload).unwrap();
    let mut outputs: Vec<TxOut> = deserialize(success.coinbase_tx_outputs.as_bytes()).unwrap();
    outputs[1].value += Amount::from_sat(1_000);
    let outputs = serialize(&outputs);
    let more = RequestPayoutOutputsSuccess {
        coinbase_tx_outputs: B064K::new(&outputs).unwrap(),
        ..success
    };

    let mut custom_bytes = test_custom_job_from_payout_outputs(&more, &token, template, &[]);

    let custom = SetCustomMiningJob::from_bytes(&mut custom_bytes).unwrap();
    let declared = DeclaredJob {
        prepared: Arc::clone(&prepared),
        transactions: None,
        declaration: None,
    };
    assert_eq!(
        validate_custom_job(
            &custom,
            custom.coinbase_tx_outputs.as_bytes(),
            declared,
            payout,
            owner,
            DEFAULT_VERSION_MASK,
            u64::MAX
        )
        .unwrap_err(),
        "invalid-pplns-outputs"
    );
}

#[test]
fn a_token_on_an_earlier_anchor_is_stale() {
    let prepared = test_bch_prepared();
    let template = prepared.template();
    let token = prepared
        .mining_job_token([0x11; 32], template.curtime)
        .unwrap();
    let head = test_declared_script_head(template.height);
    let mut request_bytes =
        test_payout_outputs_request(1, &token, template, template.coinbasevalue, &head);
    let request = RequestPayoutOutputs::from_bytes(&mut request_bytes).unwrap();
    let identity = PayoutIdentity {
        payout: PayoutAddress::from(Address::p2pkh(
            PubkeyHash::from_byte_array([0x22; 20]),
            Network::Regtest,
        )),
        owner: ShareOwner::CashP2pkh([0x22; 20]),
    };

    let answered = prepare_payout_outputs(
        &request,
        &prepared,
        Some(&identity),
        Some(BlockHash::from_byte_array([0x44; 32])),
    );

    assert_eq!(answered.unwrap_err(), STALE_PAYOUT_OUTPUTS);
}

#[test]
fn a_request_for_another_height_than_the_tokens_template_is_stale() {
    let prepared = test_bch_prepared();
    let template = prepared.template();
    let token = prepared
        .mining_job_token([0x11; 32], template.curtime)
        .unwrap();
    let head = test_declared_script_head(template.height + 1);
    let mut request_bytes =
        test_payout_outputs_request(1, &token, template, template.coinbasevalue, &head);
    let mut request = RequestPayoutOutputs::from_bytes(&mut request_bytes).unwrap();
    request.height += 1;
    let identity = PayoutIdentity {
        payout: PayoutAddress::from(Address::p2pkh(
            PubkeyHash::from_byte_array([0x22; 20]),
            Network::Regtest,
        )),
        owner: ShareOwner::CashP2pkh([0x22; 20]),
    };

    let answered = prepare_payout_outputs(
        &request,
        &prepared,
        Some(&identity),
        Some(prepared.prev_share_blockhash()),
    );

    assert_eq!(answered.unwrap_err(), STALE_PAYOUT_OUTPUTS);
}

/// A token allocated for an identity that names no payout address and share
/// owner has no outputs to give.
#[test]
fn a_token_without_an_identity_is_an_invalid_request() {
    let prepared = test_bch_prepared();
    let template = prepared.template();
    let token = prepared
        .mining_job_token([0x11; 32], template.curtime)
        .unwrap();
    let head = test_declared_script_head(template.height);
    let mut request_bytes =
        test_payout_outputs_request(1, &token, template, template.coinbasevalue, &head);
    let request = RequestPayoutOutputs::from_bytes(&mut request_bytes).unwrap();

    let answered = prepare_payout_outputs(
        &request,
        &prepared,
        None,
        Some(prepared.prev_share_blockhash()),
    );

    assert_eq!(answered.unwrap_err(), INVALID_REQUEST);
}

/// The head must begin with the template's height push, as `/jd_prepare`
/// requires.
#[test]
fn a_head_without_the_height_push_is_an_invalid_request() {
    let prepared = test_bch_prepared();
    let template = prepared.template();
    let token = prepared
        .mining_job_token([0x11; 32], template.curtime)
        .unwrap();
    let mut request_bytes = test_payout_outputs_request(
        1,
        &token,
        template,
        template.coinbasevalue,
        b"no height push",
    );
    let request = RequestPayoutOutputs::from_bytes(&mut request_bytes).unwrap();
    let identity = PayoutIdentity {
        payout: PayoutAddress::from(Address::p2pkh(
            PubkeyHash::from_byte_array([0x22; 20]),
            Network::Regtest,
        )),
        owner: ShareOwner::CashP2pkh([0x22; 20]),
    };

    let answered = prepare_payout_outputs(
        &request,
        &prepared,
        Some(&identity),
        Some(prepared.prev_share_blockhash()),
    );

    assert_eq!(answered.unwrap_err(), INVALID_REQUEST);
}

#[test]
fn a_value_above_the_monetary_range_is_an_invalid_request() {
    let prepared = test_bch_prepared();
    let template = prepared.template();
    let token = prepared
        .mining_job_token([0x11; 32], template.curtime)
        .unwrap();
    let head = test_declared_script_head(template.height);
    let mut request_bytes =
        test_payout_outputs_request(1, &token, template, Amount::MAX_MONEY.to_sat() + 1, &head);
    let request = RequestPayoutOutputs::from_bytes(&mut request_bytes).unwrap();
    let identity = PayoutIdentity {
        payout: PayoutAddress::from(Address::p2pkh(
            PubkeyHash::from_byte_array([0x22; 20]),
            Network::Regtest,
        )),
        owner: ShareOwner::CashP2pkh([0x22; 20]),
    };

    let answered = prepare_payout_outputs(
        &request,
        &prepared,
        Some(&identity),
        Some(prepared.prev_share_blockhash()),
    );

    assert_eq!(answered.unwrap_err(), INVALID_REQUEST);
}

/// 2,000 P2PKH payees fit BCH's coinbase but not the 65,535-byte field that
/// carries a declared coinbase's outputs: they are prepared, and the reply
/// is `payout-outputs-too-large` without the large templates extension
/// (`CB-06`), or `PayoutOutputs.Chunk` frames and a Success whose rebuilt
/// outputs are the prepared ones byte for byte with it (`CB-07`).
#[test]
fn outputs_past_a_declared_field_need_the_large_templates_extension() {
    let prepared = test_bch_prepared_with_payee_count(2_000);
    let template = prepared.template();
    let token = prepared
        .mining_job_token([0x11; 32], template.curtime)
        .unwrap();
    let head = test_declared_script_head(template.height);
    let mut request_bytes =
        test_payout_outputs_request(1, &token, template, template.coinbasevalue, &head);
    let request = RequestPayoutOutputs::from_bytes(&mut request_bytes).unwrap();
    let identity = PayoutIdentity {
        payout: PayoutAddress::from(Address::p2pkh(
            PubkeyHash::from_byte_array([0x22; 20]),
            Network::Regtest,
        )),
        owner: ShareOwner::CashP2pkh([0x22; 20]),
    };
    let build = || {
        prepare_payout_outputs(
            &request,
            &prepared,
            Some(&identity),
            Some(prepared.prev_share_blockhash()),
        )
        .unwrap()
    };
    let outputs = build().outputs().to_vec();
    assert!(outputs.len() > MAX_CORE_FIELD);

    let refused = one(answer_frame(&request, Ok(build()), false));
    assert_eq!(refused[..3], [0x52, 0x50, REQUEST_PAYOUT_OUTPUTS_ERROR]);
    let mut payload = refused[6..].to_vec();
    let error = RequestPayoutOutputsError::from_bytes(&mut payload).unwrap();
    assert_eq!(error.error_code.as_utf8_or_hex(), PAYOUT_OUTPUTS_TOO_LARGE);

    let frames = answer_frame(&request, Ok(build()), true).unwrap();
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0][..3], [0x52, 0x50, PAYOUT_OUTPUTS_CHUNK]);
    let mut chunk_payload = frames[0][6..].to_vec();
    let chunk = PayoutOutputsChunk::from_bytes(&mut chunk_payload).unwrap();
    assert_eq!(chunk.request_id, 1);
    assert_eq!(frames[1][..3], [0x52, 0x50, REQUEST_PAYOUT_OUTPUTS_SUCCESS]);
    let mut success_payload = frames[1][6..].to_vec();
    let success = RequestPayoutOutputsSuccess::from_bytes(&mut success_payload).unwrap();
    let mut rebuilt = chunk.coinbase_tx_outputs_chunk.as_bytes().to_vec();
    rebuilt.extend_from_slice(success.coinbase_tx_outputs.as_bytes());
    assert_eq!(rebuilt, outputs);

    let verified = verify_answer_frame(1, request.height, Ok(build()), true).unwrap();
    assert_eq!(verified.len(), 2);
    assert_eq!(verified[0], frames[0]);
    assert_eq!(verified[1][2], VERIFY_PAYOUT_OUTPUTS_SUCCESS);
    assert_eq!(verified[1][6..], frames[1][6..]);
}

/// The `0x5052` `0x07` frame of CHIP-2026-12's conformance vectors.
#[test]
fn a_payout_outputs_chunk_encodes_as_the_chip_vector() {
    let outputs =
        hex::decode("01a0860100000000001976a914aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa88ac")
            .unwrap();
    let payload = binary_sv2::to_bytes(PayoutOutputsChunk {
        request_id: 12,
        coinbase_tx_outputs_chunk: B016M::new(outputs.as_slice()).unwrap(),
    })
    .unwrap();
    let frame = encode_extension_frame(
        PAYOUT_OUTPUTS_EXTENSION,
        PAYOUT_OUTPUTS_CHUNK,
        false,
        &payload,
    )
    .unwrap();
    assert_eq!(
        hex::encode(frame),
        "5250072a00000c00000023000001a0860100000000001976a914aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa88ac"
    );
}

/// An operator name or node subversion outside printable ASCII is a
/// protocol error (`BCH-04`).
#[test]
fn request_strings_outside_printable_ascii_are_refused() {
    fn name(bytes: &[u8]) -> Str0255<'_> {
        Str0255::new(bytes).unwrap()
    }
    assert!(check_request_strings(None, &name(b" ~"), &name(b"/n:1/")).is_ok());
    assert!(check_request_strings(None, &name(&[0x1f]), &name(b"")).is_err());
    assert!(check_request_strings(None, &name(b""), &name(&[0x7f])).is_err());
    assert!(check_request_strings(Some(&name(&[0x80])), &name(b""), &name(b"")).is_err());
}

#[test]
fn an_error_reply_carries_its_code() {
    let prepared = test_bch_prepared();
    let template = prepared.template();
    let token = prepared
        .mining_job_token([0x11; 32], template.curtime)
        .unwrap();
    let mut request_bytes =
        test_payout_outputs_request(5, &token, template, template.coinbasevalue, &[]);
    let request = RequestPayoutOutputs::from_bytes(&mut request_bytes).unwrap();

    let frame = one(answer_frame(
        &request,
        Err(PAYOUT_OUTPUTS_UNAVAILABLE),
        false,
    ));

    assert_eq!(frame[..3], [0x52, 0x50, REQUEST_PAYOUT_OUTPUTS_ERROR]);
    let mut payload = frame[6..].to_vec();
    let error = RequestPayoutOutputsError::from_bytes(&mut payload).unwrap();
    assert_eq!(error.request_id, 5);
    assert_eq!(
        error.error_code.as_utf8_or_hex(),
        PAYOUT_OUTPUTS_UNAVAILABLE
    );
}

/// An anchor deeper than the verify limit is refused from its metadata
/// alone: the window, whose walk from an uncached anchor has no step cap,
/// is never taken.
#[test]
fn a_verify_for_an_anchor_past_the_depth_limit_is_unknown_without_the_window() {
    struct DeepAnchor;
    impl AnchorWeights for DeepAnchor {
        fn weights_at(
            &self,
            _anchor: BlockHash,
            _nbits: u32,
            _prev_hash: BlockHash,
            _share_version: u32,
        ) -> Result<PplnsWeights, WindowError> {
            panic!("a too deep anchor must not reach the window");
        }
        fn anchor_depth(&self, _anchor: BlockHash) -> Option<u32> {
            Some(MAX_VERIFY_ANCHOR_DEPTH + 1)
        }
    }
    let prepared = test_bch_prepared();
    let template = prepared.template();
    let token = prepared
        .mining_job_token([0x11; 32], template.curtime)
        .unwrap();
    let head = test_declared_script_head(template.height);
    let prev_hash = BlockHash::from_str(&template.previousblockhash).unwrap();
    let request = VerifyPayoutOutputs {
        request_id: 1,
        mining_job_token: B0255::new(&token).unwrap(),
        user_identifier: "miner".try_into().unwrap(),
        available_payout_value: template.coinbasevalue,
        height: template.height,
        prev_hash: U256::new(prev_hash.as_byte_array()).unwrap(),
        nbits: CompactTarget::from_unprefixed_hex(&template.bits)
            .unwrap()
            .to_consensus(),
        coinbase_script_head: B0255::new(&head).unwrap(),
        operator_name: "miner".try_into().unwrap(),
        node_subversion: "/Knuth:1.7.0/".try_into().unwrap(),
    };
    let identity = PayoutIdentity {
        payout: PayoutAddress::from(Address::p2pkh(
            PubkeyHash::from_byte_array([0x22; 20]),
            Network::Regtest,
        )),
        owner: ShareOwner::CashP2pkh([0x22; 20]),
    };

    let answer = verify_payout_outputs(
        &request,
        Some(&identity),
        Some(&DeepAnchor),
        Some(test_share_chain_id()),
    );

    assert_eq!(answer.err(), Some(UNKNOWN_ANCHOR));
}

/// A head of [`MAX_SCRIPT_HEAD_BYTES`] leaves room for the longest tag: the
/// node answers a prefix that fills the scriptSig before the extranonce. A
/// head one byte longer is `invalid-request`.
#[test]
fn a_head_past_its_room_is_an_invalid_request() {
    let prepared = test_bch_prepared();
    let template = prepared.template();
    let token = prepared
        .mining_job_token([0x11; 32], template.curtime)
        .unwrap();
    let identity = PayoutIdentity {
        payout: PayoutAddress::from(Address::p2pkh(
            PubkeyHash::from_byte_array([0x22; 20]),
            Network::Regtest,
        )),
        owner: ShareOwner::CashP2pkh([0x22; 20]),
    };
    // Longer than the 36 characters the Knuth node line and the chain line
    // leave the operator line, so the tag is cut to its 64 bytes.
    let operator = "Long-Pool-Name-".repeat(3);
    let head_of = |length: usize| {
        let height = test_declared_script_head(template.height);
        let filler = vec![0x61; length - height.len() - 1];
        [height, tag_push(&filler)].concat()
    };
    let answer = |head: &[u8]| {
        let mut request_bytes =
            test_payout_outputs_request(1, &token, template, template.coinbasevalue, head);
        let mut request = RequestPayoutOutputs::from_bytes(&mut request_bytes).unwrap();
        request.operator_name = operator.as_str().try_into().unwrap();
        prepare_payout_outputs(
            &request,
            &prepared,
            Some(&identity),
            Some(prepared.prev_share_blockhash()),
        )
    };

    let head = head_of(MAX_SCRIPT_HEAD_BYTES);
    let answered = answer(&head).unwrap();
    assert!(answered.script_prefix().starts_with(&head));
    assert_eq!(
        answered.script_prefix().len(),
        MAX_SCRIPT_HEAD_BYTES + 1 + MAX_COINBASE_TAG_BYTES
    );

    let longer = answer(&head_of(MAX_SCRIPT_HEAD_BYTES + 1));
    assert_eq!(longer.unwrap_err(), INVALID_REQUEST);
}

/// A name the name rules refuse is left out of the tag, never refused: an
/// operator name with `@` is written as `Unknown`, and so is a subversion
/// whose bytes are not UTF-8.
#[test]
fn a_name_the_rules_refuse_is_left_out_of_the_tag() {
    let prepared = test_bch_prepared();
    let template = prepared.template();
    let token = prepared
        .mining_job_token([0x11; 32], template.curtime)
        .unwrap();
    let identity = PayoutIdentity {
        payout: PayoutAddress::from(Address::p2pkh(
            PubkeyHash::from_byte_array([0x22; 20]),
            Network::Regtest,
        )),
        owner: ShareOwner::CashP2pkh([0x22; 20]),
    };
    let head = test_declared_script_head(template.height);
    let subversion = b"/\xffKnuth:1.7.0/".to_vec();
    let answer = |operator: Option<&str>, subversion: Option<&[u8]>| {
        let mut request_bytes =
            test_payout_outputs_request(1, &token, template, template.coinbasevalue, &head);
        let mut request = RequestPayoutOutputs::from_bytes(&mut request_bytes).unwrap();
        if let Some(operator) = operator {
            request.operator_name = operator.try_into().unwrap();
        }
        if let Some(subversion) = subversion {
            request.node_subversion = B0255::new(subversion).unwrap();
        }
        prepare_payout_outputs(
            &request,
            &prepared,
            Some(&identity),
            Some(prepared.prev_share_blockhash()),
        )
        .unwrap()
        .script_prefix()
        .to_vec()
    };

    assert_eq!(
        answer(Some("pool@example.com"), None),
        [
            head.clone(),
            tag_push(b"P2Poolv2\x0fUnknown\x0fKnuth 1.7.0\x0fzg690z")
        ]
        .concat()
    );
    assert_eq!(
        answer(None, Some(&subversion)),
        [
            head.clone(),
            tag_push(b"P2Poolv2\x0fminer\x0fUnknown\x0fzg690z")
        ]
        .concat()
    );
}

/// The push of `data` in a scriptSig.
fn tag_push(data: &[u8]) -> Vec<u8> {
    Builder::new()
        .push_slice(PushBytesBuf::try_from(data.to_vec()).unwrap())
        .into_bytes()
}

#[test]
fn verify_payout_outputs_pays_paying_share_alone_on_pays_no_entry() {
    struct PaysNoEntryAnchor;
    impl AnchorWeights for PaysNoEntryAnchor {
        fn weights_at(
            &self,
            anchor: BlockHash,
            _nbits: u32,
            prev_hash: BlockHash,
            _share_version: u32,
        ) -> Result<PplnsWeights, WindowError> {
            Err(WindowError::PaysNoEntry {
                anchor,
                bch_prev: prev_hash,
            })
        }

        fn anchor_depth(&self, _anchor: BlockHash) -> Option<u32> {
            Some(0)
        }
    }

    let fee_address = Address::p2pkh(PubkeyHash::from_byte_array([0xfe; 20]), Network::Regtest);
    let prepared = test_bch_prepared_with_cuts(Some(100), Some(fee_address.into()), Some(100));
    let template = prepared.template();
    let token = prepared
        .mining_job_token([0x11; 32], template.curtime)
        .unwrap();
    let head = test_declared_script_head(template.height);
    let prev_hash = BlockHash::from_str(&template.previousblockhash).unwrap();
    let payout = PayoutAddress::from(Address::p2pkh(
        PubkeyHash::from_byte_array([0x22; 20]),
        Network::Regtest,
    ));
    let owner = ShareOwner::CashP2pkh([0x22; 20]);
    let identity = PayoutIdentity {
        payout: payout.clone(),
        owner,
    };
    let request = VerifyPayoutOutputs {
        request_id: 1,
        mining_job_token: B0255::new(&token).unwrap(),
        user_identifier: "miner".try_into().unwrap(),
        available_payout_value: template.coinbasevalue,
        height: template.height,
        prev_hash: U256::new(prev_hash.as_byte_array()).unwrap(),
        nbits: CompactTarget::from_unprefixed_hex(&template.bits)
            .unwrap()
            .to_consensus(),
        coinbase_script_head: B0255::new(&head).unwrap(),
        operator_name: "miner".try_into().unwrap(),
        node_subversion: "/Knuth:1.7.0/".try_into().unwrap(),
    };

    let verified = verify_payout_outputs(
        &request,
        Some(&identity),
        Some(&PaysNoEntryAnchor),
        Some(test_share_chain_id()),
    )
    .unwrap();
    let commitment = ShareCommitment::from_mining_job_token(&token, payout, owner).unwrap();
    let expected_weights = paying_share_alone_weights(
        &commitment.miner_bitcoin_address,
        commitment.donation_address.as_ref(),
        commitment.donation,
        commitment.fee_address.as_ref(),
        commitment.fee,
    )
    .unwrap();
    let expected = prepare_coinbase(
        &token,
        commitment,
        &expected_weights,
        template.coinbasevalue,
        template.height,
        BchCoinbase {
            prefix: [head, tag_push(TEST_DECLARED_COINBASE_TAG)].concat(),
            merge_mining: MergeMiningCommitment::empty(),
        },
    )
    .unwrap();
    assert_eq!(verified.outputs(), expected.outputs());
    assert_eq!(verified.prefix, expected.prefix);
}

/// Decode the payload of the CHIP vector `$hex` as `$ty`, run `$check` on
/// it, encode it again and check the whole frame comes back byte for byte
/// under extension `0x5052` and message type `$message_type`.
macro_rules! round_trips {
    ($ty:ty, $hex:expr, $message_type:expr, $check:expr) => {{
        let frame = hex::decode($hex).unwrap();
        assert_eq!(frame[2], $message_type);
        let mut payload = frame[6..].to_vec();
        let message = <$ty>::from_bytes(&mut payload).unwrap();
        let check: &dyn Fn(&$ty) = &$check;
        check(&message);
        let payload = binary_sv2::to_bytes(message).unwrap();
        assert_eq!(
            encode_extension_frame(PAYOUT_OUTPUTS_EXTENSION, $message_type, false, &payload)
                .unwrap(),
            frame
        );
    }};
}

/// The CHIP-2026-12 conformance frames of `0x5052` `0x00` to `0x06` decode
/// to their vector fields and encode back byte for byte; `0x03` is the
/// frame this node sends.
#[test]
fn the_payout_messages_round_trip_the_chip_vectors() {
    const SUCCESS_TAIL: &str = "0100000002000000feffffff83a30e00230001a0860100000000001976a914aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa88ac0e0384a30e095032506f6f6c424348";
    let request = "5250005700000c000000080102030405060708205fa0120000000084a30e003333333333333333333333333333333333333333333333333333333333333333ffff001d040384a30e06506f6f6c4f700d2f4b6e7574683a312e392e302f";
    round_trips!(
        RequestPayoutOutputs,
        request,
        REQUEST_PAYOUT_OUTPUTS,
        |request: &RequestPayoutOutputs| {
            assert_eq!(request.request_id, 12);
            assert_eq!(
                request.mining_job_token.as_bytes(),
                &[1, 2, 3, 4, 5, 6, 7, 8]
            );
            assert_eq!(request.available_payout_value, 312_500_000);
            assert_eq!(request.height, 959_364);
            assert_eq!(request.prev_hash.as_bytes(), &[0x33; 32]);
            assert_eq!(request.nbits, 0x1d00_ffff);
            assert_eq!(
                request.coinbase_script_head.as_bytes(),
                &[0x03, 0x84, 0xa3, 0x0e]
            );
            assert_eq!(request.operator_name.as_utf8_or_hex(), "PoolOp");
            assert_eq!(request.node_subversion.as_utf8_or_hex(), "/Knuth:1.9.0/");
            assert!(
                check_request_strings(None, &request.operator_name, &request.node_subversion)
                    .is_ok()
            );
        }
    );
    for (prefix, message_type, request_id) in [
        ("5250014800000c000000", REQUEST_PAYOUT_OUTPUTS_SUCCESS, 12),
        ("5250054800000d000000", VERIFY_PAYOUT_OUTPUTS_SUCCESS, 13),
    ] {
        round_trips!(
            RequestPayoutOutputsSuccess,
            format!("{prefix}{SUCCESS_TAIL}").as_str(),
            message_type,
            |success: &RequestPayoutOutputsSuccess| {
                assert_eq!(success.request_id, request_id);
                assert_eq!(success.flags, EXACT_OUTPUTS);
                assert_eq!(success.coinbase_tx_version, DECLARED_COINBASE_VERSION);
                assert_eq!(
                    success.coinbase_tx_input_n_sequence,
                    DECLARED_COINBASE_SEQUENCE
                );
                assert_eq!(success.coinbase_tx_locktime, 959_363);
                assert_eq!(
                    hex::encode(success.coinbase_tx_outputs.as_bytes()),
                    "01a0860100000000001976a914aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa88ac"
                );
                assert_eq!(
                    hex::encode(success.coinbase_prefix.as_bytes()),
                    "0384a30e095032506f6f6c424348"
                );
            }
        );
    }
    for (hex, message_type, request_id, code) in [
        (
            "5250021900000c000000147374616c652d7061796f75742d6f757470757473",
            REQUEST_PAYOUT_OUTPUTS_ERROR,
            12,
            STALE_PAYOUT_OUTPUTS,
        ),
        (
            "5250061300000d0000000e756e6b6e6f776e2d616e63686f72",
            VERIFY_PAYOUT_OUTPUTS_ERROR,
            13,
            UNKNOWN_ANCHOR,
        ),
    ] {
        round_trips!(
            RequestPayoutOutputsError,
            hex,
            message_type,
            |error: &RequestPayoutOutputsError| {
                assert_eq!(error.request_id, request_id);
                assert_eq!(error.error_code.as_utf8_or_hex(), code);
            }
        );
    }
    assert_eq!(hex::encode(stale_frame().unwrap()), "525003000000");
    let verify = "5250048e00000d00000008010203040506070836626974636f696e636173683a71706d3271737a6e686b7332337a373632396d6d73367334637765663734766377767932326764783661205fa0120000000084a30e003333333333333333333333333333333333333333333333333333333333333333ffff001d040384a30e06506f6f6c4f700d2f4b6e7574683a312e392e302f";
    round_trips!(
        VerifyPayoutOutputs,
        verify,
        VERIFY_PAYOUT_OUTPUTS,
        |verify: &VerifyPayoutOutputs| {
            assert_eq!(verify.request_id, 13);
            assert_eq!(
                verify.user_identifier.as_utf8_or_hex(),
                "bitcoincash:qpm2qsznhks23z7629mms6s4cwef74vcwvy22gdx6a"
            );
            assert_eq!(verify.available_payout_value, 312_500_000);
            assert_eq!(verify.node_subversion.as_utf8_or_hex(), "/Knuth:1.9.0/");
        }
    );
}

/// Another node may have stored the shares this one lacks, so a client told
/// that the anchor is unknown here can ask it.
#[test]
fn shares_missing_from_the_window_make_the_anchor_unknown() {
    let error = WindowError::MissingShares {
        shares: vec![BlockHash::all_zeros()],
    };

    assert_eq!(anchor_error_code(&error), UNKNOWN_ANCHOR);
}
