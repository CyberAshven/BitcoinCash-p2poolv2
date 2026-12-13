use super::*;
use crate::stratum::sv2::custom_job::validate_custom_job;
use crate::stratum::sv2::preparation::prepare_coinbase;
use crate::stratum::sv2::session::DeclaredJob;
use crate::stratum::work::coinbase_tag::{MAX_COINBASE_TAG_BYTES, MAX_SCRIPT_HEAD_BYTES};
use crate::test_utils::{
    TEST_DECLARED_COINBASE_TAG, test_bch_custom_job_with_aux, test_bch_prepared,
    test_bch_prepared_with_cuts, test_bch_prepared_with_payee_count,
    test_custom_job_from_payout_outputs, test_declared_script_head, test_declared_script_prefix,
    test_payout_outputs_request, test_share_chain_id,
};
use bitcoin::consensus::{deserialize, serialize};
use bitcoin::script::{Builder, PushBytesBuf};
use bitcoin::{Address, Amount, Network, PubkeyHash, TxOut};
use mining_sv2::SetCustomMiningJob;
use p2poolv2_config::DEFAULT_VERSION_MASK;
use std::sync::Arc;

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

    let requested = answer_frame(&request, Ok(build())).unwrap();
    let verified = verify_answer_frame(request.request_id, request.height, Ok(build())).unwrap();
    assert_eq!(requested[2], REQUEST_PAYOUT_OUTPUTS_SUCCESS);
    assert_eq!(verified[2], VERIFY_PAYOUT_OUTPUTS_SUCCESS);
    assert_eq!(&requested[6..], &verified[6..]);

    let mut zero = request.clone();
    zero.height = 0;
    let requested = answer_frame(&zero, Ok(build())).unwrap();
    let verified = verify_answer_frame(zero.request_id, 0, Ok(build())).unwrap();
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
    use crate::config::{BitcoinCashNetwork, bitcoin_cash_donation_address};
    use crate::stratum::work::difficulty::validate::build_coinbase_from_components;
    use crate::stratum::work::prepared_notify::insert_miner_job;
    use crate::stratum::work::tracker::start_tracker_actor;
    use crate::test_utils::test_bch_prepared_with_weights_and_cuts;
    use std::collections::HashMap;

    let donation_key = bitcoin_cash_donation_address(BitcoinCashNetwork::Regtest);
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

    let frame = answer_frame(&request, answered).unwrap();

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
    assert!(validate_custom_job(&custom, declared, payout, owner, DEFAULT_VERSION_MASK).is_ok());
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
    let mut payload = answer_frame(&request, answered).unwrap()[6..].to_vec();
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
        validate_custom_job(&custom, declared, payout, owner, DEFAULT_VERSION_MASK).unwrap_err(),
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
    let mut payload = answer_frame(&request, answered).unwrap()[6..].to_vec();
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
        validate_custom_job(&custom, declared, payout, owner, DEFAULT_VERSION_MASK).unwrap_err(),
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
/// carries a declared coinbase's outputs.
#[test]
fn outputs_past_a_declared_field_are_too_large() {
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

    let answered = prepare_payout_outputs(
        &request,
        &prepared,
        Some(&identity),
        Some(prepared.prev_share_blockhash()),
    );

    assert_eq!(answered.unwrap_err(), PAYOUT_OUTPUTS_TOO_LARGE);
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

    let frame = answer_frame(&request, Err(PAYOUT_OUTPUTS_UNAVAILABLE)).unwrap();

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
