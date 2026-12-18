use super::*;
use crate::config::Sv2Authority;
use crate::stratum::sv2::large_templates::{MAX_CORE_FIELD, MAX_IDS_PER_MESSAGE};
use crate::stratum::sv2::sort_ctor;
use crate::test_utils::{
    TestSocksProxy, TestSv2Server, bch_template_transaction, test_coinbase_transaction,
    test_sv2_authority, test_tdp_new_template, test_tdp_set_new_prev_hash,
    test_tdp_transaction_data, test_tdp_transactions_page, test_template_with_transactions,
};
use binary_sv2::to_bytes;
use bitcoin::block::{Header, Version};
use bitcoin::secp256k1::{Keypair, Secp256k1};
use bitcoin::{CompactTarget, ScriptBuf, TxMerkleNode, TxOut};
use common_messages_sv2::SetupConnectionSuccess;
use std::str::FromStr;
// Found blocks are not submitted under the `sim` feature, so the tests
// that follow a block to its provider are left out of that build.
#[cfg(not(feature = "sim"))]
use crate::config::DEFAULT_VERSION_MASK;
#[cfg(not(feature = "sim"))]
use crate::shares::bch_asert::BCH_POW_LIMIT_BITS;
#[cfg(not(feature = "sim"))]
use crate::shares::bch_headers::MinDifficultyMark;
#[cfg(not(feature = "sim"))]
use crate::stratum::pool_share::submit_found_block;
#[cfg(not(feature = "sim"))]
use crate::stratum::sv2::mining::MiningChannels;
#[cfg(not(feature = "sim"))]
use crate::stratum::work::tracker::JobDetails;
#[cfg(not(feature = "sim"))]
use crate::test_utils::{test_bch_prepared_for_template, test_bch_stratum_context};
#[cfg(not(feature = "sim"))]
use binary_sv2::{B032, U256};
#[cfg(not(feature = "sim"))]
use mining_sv2::{
    MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL, MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED,
    NewExtendedMiningJob, OpenExtendedMiningChannel, OpenExtendedMiningChannelSuccess,
    SetNewPrevHash as MiningSetNewPrevHash, SubmitSharesExtended,
};
#[cfg(not(feature = "sim"))]
use p2poolv2_wallet::bch_share::{BchShareNetwork, encode_payout_address};
use template_distribution_sv2::RequestTransactionDataSuccessOwned;
use tokio::net::TcpListener;
use wiremock::matchers::{body_partial_json, method};
use wiremock::{Mock, MockServer, ResponseTemplate};

const REGTEST_TEMPLATE: &str =
    include_str!("../../../../../bitcoindrpc/test_data/bchn-regtest-template.json");
const CHIPNET_TEMPLATE: &str =
    include_str!("../../../../../bitcoindrpc/test_data/bchn-chipnet-template.json");

#[test]
fn a_future_template_waits_for_its_set_new_prev_hash() {
    let template: BlockTemplate = serde_json::from_str(REGTEST_TEMPLATE).unwrap();
    let mut session = ProviderSession::default();
    let announced = session
        .on_message(
            MESSAGE_TYPE_NEW_TEMPLATE,
            &mut to_bytes(test_tdp_new_template(5, true, &template)).unwrap(),
        )
        .unwrap();
    assert!(announced.is_empty());
    let activated = session
        .on_message(
            MESSAGE_TYPE_SET_NEW_PREV_HASH,
            &mut to_bytes(test_tdp_set_new_prev_hash(5, &template)).unwrap(),
        )
        .unwrap();
    assert!(matches!(
        activated.as_slice(),
        [SessionAction::Ready(ready)] if ready.announced.template_id == 5
    ));
}

#[test]
fn a_new_template_with_transactions_asks_for_them() {
    let template: BlockTemplate = serde_json::from_str(CHIPNET_TEMPLATE).unwrap();
    let mut session = ProviderSession::default();
    let actions = session
        .on_message(
            MESSAGE_TYPE_NEW_TEMPLATE,
            &mut to_bytes(test_tdp_new_template(9, true, &template)).unwrap(),
        )
        .unwrap();
    let request = encode_frame(
        RequestTransactionData { template_id: 9 },
        MESSAGE_TYPE_REQUEST_TRANSACTION_DATA,
    )
    .unwrap();
    assert_eq!(actions, vec![SessionAction::Send(request)]);
}

#[test]
fn a_template_is_ready_once_its_transactions_follow_its_set_new_prev_hash() {
    let template: BlockTemplate = serde_json::from_str(CHIPNET_TEMPLATE).unwrap();
    let mut session = ProviderSession::default();
    session
        .on_message(
            MESSAGE_TYPE_NEW_TEMPLATE,
            &mut to_bytes(test_tdp_new_template(9, true, &template)).unwrap(),
        )
        .unwrap();
    let activated = session
        .on_message(
            MESSAGE_TYPE_SET_NEW_PREV_HASH,
            &mut to_bytes(test_tdp_set_new_prev_hash(9, &template)).unwrap(),
        )
        .unwrap();
    assert!(activated.is_empty());
    let ready = session
        .on_message(
            MESSAGE_TYPE_REQUEST_TRANSACTION_DATA_SUCCESS,
            &mut to_bytes(test_tdp_transaction_data(9, &template)).unwrap(),
        )
        .unwrap();
    assert!(matches!(
        ready.as_slice(),
        [SessionAction::Ready(ready)]
            if ready.announced.transactions.as_ref().map(Vec::len) == Some(65)
    ));
}

#[test]
fn transactions_that_arrive_before_set_new_prev_hash_wait_for_it() {
    let template: BlockTemplate = serde_json::from_str(CHIPNET_TEMPLATE).unwrap();
    let mut session = ProviderSession::default();
    session
        .on_message(
            MESSAGE_TYPE_NEW_TEMPLATE,
            &mut to_bytes(test_tdp_new_template(9, true, &template)).unwrap(),
        )
        .unwrap();
    let early = session
        .on_message(
            MESSAGE_TYPE_REQUEST_TRANSACTION_DATA_SUCCESS,
            &mut to_bytes(test_tdp_transaction_data(9, &template)).unwrap(),
        )
        .unwrap();
    assert!(early.is_empty());
    let activated = session
        .on_message(
            MESSAGE_TYPE_SET_NEW_PREV_HASH,
            &mut to_bytes(test_tdp_set_new_prev_hash(9, &template)).unwrap(),
        )
        .unwrap();
    assert!(matches!(
        activated.as_slice(),
        [SessionAction::Ready(ready)] if ready.announced.template_id == 9
    ));
}

#[test]
fn a_current_template_is_ready_when_its_transactions_arrive() {
    let regtest: BlockTemplate = serde_json::from_str(REGTEST_TEMPLATE).unwrap();
    let chipnet: BlockTemplate = serde_json::from_str(CHIPNET_TEMPLATE).unwrap();
    let mut session = ProviderSession::default();
    session
        .on_message(
            MESSAGE_TYPE_NEW_TEMPLATE,
            &mut to_bytes(test_tdp_new_template(5, true, &regtest)).unwrap(),
        )
        .unwrap();
    session
        .on_message(
            MESSAGE_TYPE_SET_NEW_PREV_HASH,
            &mut to_bytes(test_tdp_set_new_prev_hash(5, &regtest)).unwrap(),
        )
        .unwrap();
    session
        .on_message(
            MESSAGE_TYPE_NEW_TEMPLATE,
            &mut to_bytes(test_tdp_new_template(6, false, &chipnet)).unwrap(),
        )
        .unwrap();
    let ready = session
        .on_message(
            MESSAGE_TYPE_REQUEST_TRANSACTION_DATA_SUCCESS,
            &mut to_bytes(test_tdp_transaction_data(6, &chipnet)).unwrap(),
        )
        .unwrap();
    assert!(matches!(
        ready.as_slice(),
        [SessionAction::Ready(ready)]
            if ready.announced.template_id == 6 && ready.tip.template_id == 5
    ));
}

#[test]
fn a_current_template_before_any_set_new_prev_hash_is_ignored() {
    let template: BlockTemplate = serde_json::from_str(REGTEST_TEMPLATE).unwrap();
    let mut session = ProviderSession::default();
    let actions = session
        .on_message(
            MESSAGE_TYPE_NEW_TEMPLATE,
            &mut to_bytes(test_tdp_new_template(5, false, &template)).unwrap(),
        )
        .unwrap();
    assert!(actions.is_empty());
    assert!(session.pending.is_empty());
}

#[test]
fn a_new_parent_drops_templates_for_the_old_one() {
    let regtest: BlockTemplate = serde_json::from_str(REGTEST_TEMPLATE).unwrap();
    let chipnet: BlockTemplate = serde_json::from_str(CHIPNET_TEMPLATE).unwrap();
    let mut session = ProviderSession::default();
    session
        .on_message(
            MESSAGE_TYPE_NEW_TEMPLATE,
            &mut to_bytes(test_tdp_new_template(5, true, &regtest)).unwrap(),
        )
        .unwrap();
    session
        .on_message(
            MESSAGE_TYPE_SET_NEW_PREV_HASH,
            &mut to_bytes(test_tdp_set_new_prev_hash(5, &regtest)).unwrap(),
        )
        .unwrap();
    session
        .on_message(
            MESSAGE_TYPE_NEW_TEMPLATE,
            &mut to_bytes(test_tdp_new_template(6, false, &chipnet)).unwrap(),
        )
        .unwrap();
    session
        .on_message(
            MESSAGE_TYPE_NEW_TEMPLATE,
            &mut to_bytes(test_tdp_new_template(7, true, &regtest)).unwrap(),
        )
        .unwrap();
    session
        .on_message(
            MESSAGE_TYPE_SET_NEW_PREV_HASH,
            &mut to_bytes(test_tdp_set_new_prev_hash(7, &regtest)).unwrap(),
        )
        .unwrap();
    let stale = session
        .on_message(
            MESSAGE_TYPE_REQUEST_TRANSACTION_DATA_SUCCESS,
            &mut to_bytes(test_tdp_transaction_data(6, &chipnet)).unwrap(),
        )
        .unwrap();
    assert!(stale.is_empty());
}

#[test]
fn a_published_template_drops_older_pending_templates() {
    let regtest: BlockTemplate = serde_json::from_str(REGTEST_TEMPLATE).unwrap();
    let chipnet: BlockTemplate = serde_json::from_str(CHIPNET_TEMPLATE).unwrap();
    let mut session = ProviderSession::default();
    session
        .on_message(
            MESSAGE_TYPE_NEW_TEMPLATE,
            &mut to_bytes(test_tdp_new_template(5, true, &regtest)).unwrap(),
        )
        .unwrap();
    session
        .on_message(
            MESSAGE_TYPE_SET_NEW_PREV_HASH,
            &mut to_bytes(test_tdp_set_new_prev_hash(5, &regtest)).unwrap(),
        )
        .unwrap();
    session
        .on_message(
            MESSAGE_TYPE_NEW_TEMPLATE,
            &mut to_bytes(test_tdp_new_template(6, false, &chipnet)).unwrap(),
        )
        .unwrap();
    let newer = session
        .on_message(
            MESSAGE_TYPE_NEW_TEMPLATE,
            &mut to_bytes(test_tdp_new_template(7, false, &regtest)).unwrap(),
        )
        .unwrap();
    assert!(matches!(
        newer.as_slice(),
        [SessionAction::Ready(ready)] if ready.announced.template_id == 7
    ));
    let older = session
        .on_message(
            MESSAGE_TYPE_REQUEST_TRANSACTION_DATA_SUCCESS,
            &mut to_bytes(test_tdp_transaction_data(6, &chipnet)).unwrap(),
        )
        .unwrap();
    assert!(older.is_empty());
}

#[test]
fn a_transaction_data_error_drops_the_template() {
    let template: BlockTemplate = serde_json::from_str(CHIPNET_TEMPLATE).unwrap();
    let mut session = ProviderSession::default();
    session
        .on_message(
            MESSAGE_TYPE_NEW_TEMPLATE,
            &mut to_bytes(test_tdp_new_template(9, true, &template)).unwrap(),
        )
        .unwrap();
    session
        .on_message(
            MESSAGE_TYPE_REQUEST_TRANSACTION_DATA_ERROR,
            &mut to_bytes(RequestTransactionDataError {
                template_id: 9,
                error_code: "template-id-not-found".try_into().unwrap(),
            })
            .unwrap(),
        )
        .unwrap();
    let activated = session
        .on_message(
            MESSAGE_TYPE_SET_NEW_PREV_HASH,
            &mut to_bytes(test_tdp_set_new_prev_hash(9, &template)).unwrap(),
        )
        .unwrap();
    assert!(activated.is_empty());
}

#[test]
fn a_malformed_transaction_drops_the_template() {
    let template: BlockTemplate = serde_json::from_str(CHIPNET_TEMPLATE).unwrap();
    let mut session = ProviderSession::default();
    session
        .on_message(
            MESSAGE_TYPE_NEW_TEMPLATE,
            &mut to_bytes(test_tdp_new_template(9, true, &template)).unwrap(),
        )
        .unwrap();
    session
        .on_message(
            MESSAGE_TYPE_SET_NEW_PREV_HASH,
            &mut to_bytes(test_tdp_set_new_prev_hash(9, &template)).unwrap(),
        )
        .unwrap();
    let malformed = session
        .on_message(
            MESSAGE_TYPE_REQUEST_TRANSACTION_DATA_SUCCESS,
            &mut to_bytes(RequestTransactionDataSuccessOwned {
                template_id: 9,
                excess_data: Vec::new().try_into().unwrap(),
                transaction_list: vec![vec![0xff, 0x00].try_into().unwrap()]
                    .try_into()
                    .unwrap(),
            })
            .unwrap(),
        )
        .unwrap();
    assert!(malformed.is_empty());
    let retried = session
        .on_message(
            MESSAGE_TYPE_REQUEST_TRANSACTION_DATA_SUCCESS,
            &mut to_bytes(test_tdp_transaction_data(9, &template)).unwrap(),
        )
        .unwrap();
    assert!(retried.is_empty());
}

#[test]
fn an_unknown_message_is_ignored() {
    let mut session = ProviderSession::default();
    assert!(session.on_message(0x99, &mut []).unwrap().is_empty());
}

#[test]
fn a_malformed_new_template_is_an_error() {
    let mut session = ProviderSession::default();
    assert!(
        session
            .on_message(MESSAGE_TYPE_NEW_TEMPLATE, &mut [1, 2, 3])
            .is_err()
    );
}

#[test]
fn a_chipnet_template_round_trips_through_template_distribution() {
    let fixture: BlockTemplate = serde_json::from_str(CHIPNET_TEMPLATE).unwrap();
    let mut session = ProviderSession::default();
    session
        .on_message(
            MESSAGE_TYPE_NEW_TEMPLATE,
            &mut to_bytes(test_tdp_new_template(1, true, &fixture)).unwrap(),
        )
        .unwrap();
    session
        .on_message(
            MESSAGE_TYPE_SET_NEW_PREV_HASH,
            &mut to_bytes(test_tdp_set_new_prev_hash(1, &fixture)).unwrap(),
        )
        .unwrap();
    let mut actions = session
        .on_message(
            MESSAGE_TYPE_REQUEST_TRANSACTION_DATA_SUCCESS,
            &mut to_bytes(test_tdp_transaction_data(1, &fixture)).unwrap(),
        )
        .unwrap();
    let Some(SessionAction::Ready(ready)) = actions.pop() else {
        panic!("template was not ready");
    };
    let (solutions, _queue) = mpsc::channel(1);
    let template = provided_block_template(
        *ready,
        u64::from(fixture.height),
        block_size_floor(
            BitcoinCashNetwork::Chipnet,
            block_interval(BitcoinCashNetwork::Chipnet, u64::from(fixture.height), None),
        ),
        fixture.curtime,
        solutions,
    )
    .unwrap();
    assert_eq!(template.previousblockhash, fixture.previousblockhash);
    assert_eq!(template.version, fixture.version);
    assert_eq!(template.bits, fixture.bits);
    assert_eq!(template.target, fixture.target);
    assert_eq!(template.coinbasevalue, fixture.coinbasevalue);
    assert_eq!(template.height, fixture.height);
    assert_eq!(template.curtime, fixture.curtime);
    assert_eq!(template.sizelimit, fixture.sizelimit);
    assert_eq!(template.sigoplimit, fixture.sigoplimit);
    assert_eq!(
        template
            .transactions
            .iter()
            .map(|transaction| (&transaction.txid, &transaction.data))
            .collect::<Vec<_>>(),
        fixture
            .transactions
            .iter()
            .map(|transaction| (&transaction.txid, &transaction.data))
            .collect::<Vec<_>>()
    );
}

#[test]
fn a_regtest_template_is_checked_against_the_regtest_block_size() {
    let fixture: BlockTemplate = serde_json::from_str(REGTEST_TEMPLATE).unwrap();
    let mut session = ProviderSession::default();
    session
        .on_message(
            MESSAGE_TYPE_NEW_TEMPLATE,
            &mut to_bytes(test_tdp_new_template(5, true, &fixture)).unwrap(),
        )
        .unwrap();
    let mut actions = session
        .on_message(
            MESSAGE_TYPE_SET_NEW_PREV_HASH,
            &mut to_bytes(test_tdp_set_new_prev_hash(5, &fixture)).unwrap(),
        )
        .unwrap();
    let Some(SessionAction::Ready(ready)) = actions.pop() else {
        panic!("template was not ready");
    };
    let (solutions, _queue) = mpsc::channel(1);
    let template = provided_block_template(
        *ready,
        u64::from(fixture.height),
        block_size_floor(BitcoinCashNetwork::Regtest, BCH_BLOCK_SPACING),
        fixture.curtime,
        solutions,
    )
    .unwrap();
    assert_eq!(template.sizelimit, fixture.sizelimit);
    assert_eq!(template.sigoplimit, fixture.sigoplimit);
}

/// BCHN manages the block size: whatever limit it reports is used, past
/// the floor and past 32 bits. Only with no limit reported does the
/// network's floor stand in.
#[test]
fn the_size_limit_is_the_one_bchn_reports_and_the_floor_only_without_one() {
    assert_eq!(
        template_size_limit(
            Some(5_000_000_000),
            BitcoinCashNetwork::Mainnet,
            950_000,
            None
        ),
        5_000_000_000
    );
    assert_eq!(
        template_size_limit(Some(3_000_000), BitcoinCashNetwork::Chipnet, 340_000, None),
        3_000_000
    );
    assert_eq!(
        template_size_limit(None, BitcoinCashNetwork::Mainnet, 950_000, None),
        32_000_000
    );
    assert_eq!(
        template_size_limit(None, BitcoinCashNetwork::Chipnet, 332_450, None),
        2_000_000
    );
    // After chipnet's one-minute activation the floor is a tenth.
    assert_eq!(
        template_size_limit(None, BitcoinCashNetwork::Chipnet, 332_451, None),
        200_000
    );
}

/// Scalenet's floor is BCHN's 256 MB `nDefaultConsensusBlockSize`.
#[test]
fn the_scalenet_floor_is_256_mb() {
    assert_eq!(
        template_size_limit(None, BitcoinCashNetwork::Scalenet, 10_000, None),
        256_000_000
    );
}

/// Without a reported size limit the floor follows the new block's
/// interval as the node reports it with the parent (`next_target_time`),
/// over the pins: a tenth after mainnet's switch, which has no pin, and the
/// whole floor on a chipnet branch whose next block past the pinned block is
/// still ten minutes.
#[test]
fn the_floor_follows_the_interval_the_node_reports_for_the_new_block() {
    assert_eq!(
        template_size_limit(None, BitcoinCashNetwork::Mainnet, 1_000_100, Some(60)),
        3_200_000
    );
    assert_eq!(
        template_size_limit(None, BitcoinCashNetwork::Mainnet, 1_000_100, None),
        32_000_000
    );
    assert_eq!(
        template_size_limit(None, BitcoinCashNetwork::Chipnet, 332_451, Some(600)),
        2_000_000
    );
    assert_eq!(
        template_size_limit(None, BitcoinCashNetwork::Chipnet, 332_451, Some(60)),
        200_000
    );
}

/// The chipnet fixture's template, ready on its parent.
fn ready_chipnet_template(fixture: &BlockTemplate) -> ReadyTemplate {
    let mut session = ProviderSession::default();
    session
        .on_message(
            MESSAGE_TYPE_NEW_TEMPLATE,
            &mut to_bytes(test_tdp_new_template(1, true, fixture)).unwrap(),
        )
        .unwrap();
    session
        .on_message(
            MESSAGE_TYPE_SET_NEW_PREV_HASH,
            &mut to_bytes(test_tdp_set_new_prev_hash(1, fixture)).unwrap(),
        )
        .unwrap();
    let mut actions = session
        .on_message(
            MESSAGE_TYPE_REQUEST_TRANSACTION_DATA_SUCCESS,
            &mut to_bytes(test_tdp_transaction_data(1, fixture)).unwrap(),
        )
        .unwrap();
    let Some(SessionAction::Ready(ready)) = actions.pop() else {
        panic!("template was not ready");
    };
    *ready
}

/// A provided template takes the size limit it is given, and its SigChecks
/// limit from it. Its transactions must leave room for the largest coinbase
/// `SubmitSolution` carries, and one byte less refuses it.
#[test]
fn a_provided_template_is_checked_against_the_size_limit_it_is_given() {
    let fixture: BlockTemplate = serde_json::from_str(CHIPNET_TEMPLATE).unwrap();
    let transaction_bytes = fixture
        .decode_transactions()
        .unwrap()
        .iter()
        .map(|transaction| transaction.total_size() as u64)
        .sum::<u64>();
    let exact =
        transaction_bytes + u64::from(HEADER_AND_COUNT_SIZE) + u64::from(MAX_SUBMITTED_COINBASE);
    let (solutions, _queue) = mpsc::channel(1);

    let template = provided_block_template(
        ready_chipnet_template(&fixture),
        u64::from(fixture.height),
        exact,
        fixture.curtime,
        solutions.clone(),
    )
    .unwrap();
    assert_eq!(template.sizelimit, exact);
    assert_eq!(template.sigoplimit, exact / u64::from(BYTES_PER_SIGCHECK));

    let refused = provided_block_template(
        ready_chipnet_template(&fixture),
        u64::from(fixture.height),
        exact - 1,
        fixture.curtime,
        solutions,
    )
    .unwrap_err();
    assert!(refused.message.contains("no room for the coinbase"));
}

#[test]
fn a_provided_template_sends_its_solution_back_to_its_connection() {
    let fixture: BlockTemplate = serde_json::from_str(REGTEST_TEMPLATE).unwrap();
    let mut session = ProviderSession::default();
    session
        .on_message(
            MESSAGE_TYPE_NEW_TEMPLATE,
            &mut to_bytes(test_tdp_new_template(5, true, &fixture)).unwrap(),
        )
        .unwrap();
    let mut actions = session
        .on_message(
            MESSAGE_TYPE_SET_NEW_PREV_HASH,
            &mut to_bytes(test_tdp_set_new_prev_hash(5, &fixture)).unwrap(),
        )
        .unwrap();
    let Some(SessionAction::Ready(ready)) = actions.pop() else {
        panic!("template was not ready");
    };
    let (solutions, mut queue) = mpsc::channel(1);
    let template = provided_block_template(
        *ready,
        u64::from(fixture.height),
        block_size_floor(BitcoinCashNetwork::Regtest, BCH_BLOCK_SPACING),
        fixture.curtime,
        solutions,
    )
    .unwrap();
    let block = Block {
        header: Header {
            version: Version::from_consensus(0x2000_0000),
            prev_blockhash: BlockHash::all_zeros(),
            merkle_root: TxMerkleNode::all_zeros(),
            time: fixture.curtime,
            bits: CompactTarget::from_consensus(0x207f_ffff),
            nonce: 7,
        },
        txdata: vec![test_coinbase_transaction(1)],
    };
    template.provided.unwrap().submit(block.clone()).unwrap();
    let solution = queue.try_recv().unwrap();
    assert_eq!(solution.template_id, 5);
    assert_eq!(solution.block, block);
}

#[test]
fn a_bridge_form_coinbase_prefix_is_accepted() {
    let fixture: BlockTemplate = serde_json::from_str(REGTEST_TEMPLATE).unwrap();
    let mut announced = test_tdp_new_template(5, true, &fixture);
    // bchn-sv2-bridge sends the pushed height bytes without the push
    // opcode; height 102 is pushed as 01 66.
    announced.coinbase_prefix = vec![0x66].try_into().unwrap();
    let mut session = ProviderSession::default();
    session
        .on_message(MESSAGE_TYPE_NEW_TEMPLATE, &mut to_bytes(announced).unwrap())
        .unwrap();
    let mut actions = session
        .on_message(
            MESSAGE_TYPE_SET_NEW_PREV_HASH,
            &mut to_bytes(test_tdp_set_new_prev_hash(5, &fixture)).unwrap(),
        )
        .unwrap();
    let Some(SessionAction::Ready(ready)) = actions.pop() else {
        panic!("template was not ready");
    };
    let (solutions, _queue) = mpsc::channel(1);
    assert!(
        provided_block_template(
            *ready,
            u64::from(fixture.height),
            block_size_floor(BitcoinCashNetwork::Regtest, BCH_BLOCK_SPACING),
            fixture.curtime,
            solutions,
        )
        .is_ok()
    );
}

#[test]
fn a_coinbase_prefix_for_another_height_is_refused() {
    let fixture: BlockTemplate = serde_json::from_str(REGTEST_TEMPLATE).unwrap();
    let mut announced = test_tdp_new_template(5, true, &fixture);
    announced.coinbase_prefix = vec![0x01, 0x67].try_into().unwrap();
    let mut session = ProviderSession::default();
    session
        .on_message(MESSAGE_TYPE_NEW_TEMPLATE, &mut to_bytes(announced).unwrap())
        .unwrap();
    let mut actions = session
        .on_message(
            MESSAGE_TYPE_SET_NEW_PREV_HASH,
            &mut to_bytes(test_tdp_set_new_prev_hash(5, &fixture)).unwrap(),
        )
        .unwrap();
    let Some(SessionAction::Ready(ready)) = actions.pop() else {
        panic!("template was not ready");
    };
    let (solutions, _queue) = mpsc::channel(1);
    let refused = provided_block_template(
        *ready,
        u64::from(fixture.height),
        block_size_floor(BitcoinCashNetwork::Regtest, BCH_BLOCK_SPACING),
        fixture.curtime,
        solutions,
    )
    .unwrap_err();
    assert!(
        refused.message.contains("height push"),
        "{}",
        refused.message
    );
}

#[test]
fn a_coinbase_prefix_with_more_than_the_height_push_is_refused() {
    let fixture: BlockTemplate = serde_json::from_str(REGTEST_TEMPLATE).unwrap();
    let mut announced = test_tdp_new_template(5, true, &fixture);
    announced.coinbase_prefix = vec![0x01, 0x66, 0x00].try_into().unwrap();
    let mut session = ProviderSession::default();
    session
        .on_message(MESSAGE_TYPE_NEW_TEMPLATE, &mut to_bytes(announced).unwrap())
        .unwrap();
    let mut actions = session
        .on_message(
            MESSAGE_TYPE_SET_NEW_PREV_HASH,
            &mut to_bytes(test_tdp_set_new_prev_hash(5, &fixture)).unwrap(),
        )
        .unwrap();
    let Some(SessionAction::Ready(ready)) = actions.pop() else {
        panic!("template was not ready");
    };
    let (solutions, _queue) = mpsc::channel(1);
    assert!(
        provided_block_template(
            *ready,
            u64::from(fixture.height),
            block_size_floor(BitcoinCashNetwork::Regtest, BCH_BLOCK_SPACING),
            fixture.curtime,
            solutions,
        )
        .is_err()
    );
}

#[test]
fn required_coinbase_outputs_are_refused() {
    let fixture: BlockTemplate = serde_json::from_str(REGTEST_TEMPLATE).unwrap();
    let mut announced = test_tdp_new_template(5, true, &fixture);
    // A Bitcoin provider's segwit commitment output.
    announced.coinbase_tx_outputs_count = 1;
    announced.coinbase_tx_outputs = serialize(&TxOut {
        value: bitcoin::Amount::ZERO,
        script_pubkey: ScriptBuf::from_bytes(vec![0x6a, 0x24, 0xaa, 0x21, 0xa9, 0xed]),
    })
    .try_into()
    .unwrap();
    let mut session = ProviderSession::default();
    session
        .on_message(MESSAGE_TYPE_NEW_TEMPLATE, &mut to_bytes(announced).unwrap())
        .unwrap();
    let mut actions = session
        .on_message(
            MESSAGE_TYPE_SET_NEW_PREV_HASH,
            &mut to_bytes(test_tdp_set_new_prev_hash(5, &fixture)).unwrap(),
        )
        .unwrap();
    let Some(SessionAction::Ready(ready)) = actions.pop() else {
        panic!("template was not ready");
    };
    let (solutions, _queue) = mpsc::channel(1);
    let refused = provided_block_template(
        *ready,
        u64::from(fixture.height),
        block_size_floor(BitcoinCashNetwork::Regtest, BCH_BLOCK_SPACING),
        fixture.curtime,
        solutions,
    )
    .unwrap_err();
    assert!(
        refused.message.contains("coinbase outputs"),
        "{}",
        refused.message
    );
}

#[test]
fn a_merkle_path_that_does_not_match_the_transactions_is_refused() {
    let fixture: BlockTemplate = serde_json::from_str(CHIPNET_TEMPLATE).unwrap();
    let mut session = ProviderSession::default();
    session
        .on_message(
            MESSAGE_TYPE_NEW_TEMPLATE,
            &mut to_bytes(test_tdp_new_template(1, true, &fixture)).unwrap(),
        )
        .unwrap();
    session
        .on_message(
            MESSAGE_TYPE_SET_NEW_PREV_HASH,
            &mut to_bytes(test_tdp_set_new_prev_hash(1, &fixture)).unwrap(),
        )
        .unwrap();
    let mut actions = session
        .on_message(
            MESSAGE_TYPE_REQUEST_TRANSACTION_DATA_SUCCESS,
            &mut to_bytes(test_tdp_transaction_data(1, &fixture)).unwrap(),
        )
        .unwrap();
    let Some(SessionAction::Ready(mut ready)) = actions.pop() else {
        panic!("template was not ready");
    };
    ready.announced.merkle_path[0] = [0u8; 32];
    let (solutions, _queue) = mpsc::channel(1);
    let refused = provided_block_template(
        *ready,
        u64::from(fixture.height),
        block_size_floor(BitcoinCashNetwork::Chipnet, BCH_BLOCK_SPACING),
        fixture.curtime,
        solutions,
    )
    .unwrap_err();
    assert!(
        refused.message.contains("merkle path"),
        "{}",
        refused.message
    );
}

#[test]
fn transactions_out_of_ctor_order_are_refused() {
    let fixture: BlockTemplate = serde_json::from_str(CHIPNET_TEMPLATE).unwrap();
    let mut session = ProviderSession::default();
    session
        .on_message(
            MESSAGE_TYPE_NEW_TEMPLATE,
            &mut to_bytes(test_tdp_new_template(1, true, &fixture)).unwrap(),
        )
        .unwrap();
    session
        .on_message(
            MESSAGE_TYPE_SET_NEW_PREV_HASH,
            &mut to_bytes(test_tdp_set_new_prev_hash(1, &fixture)).unwrap(),
        )
        .unwrap();
    let mut actions = session
        .on_message(
            MESSAGE_TYPE_REQUEST_TRANSACTION_DATA_SUCCESS,
            &mut to_bytes(test_tdp_transaction_data(1, &fixture)).unwrap(),
        )
        .unwrap();
    let Some(SessionAction::Ready(mut ready)) = actions.pop() else {
        panic!("template was not ready");
    };
    ready.announced.transactions.as_mut().unwrap().swap(0, 1);
    let (solutions, _queue) = mpsc::channel(1);
    let refused = provided_block_template(
        *ready,
        u64::from(fixture.height),
        block_size_floor(BitcoinCashNetwork::Chipnet, BCH_BLOCK_SPACING),
        fixture.curtime,
        solutions,
    )
    .unwrap_err();
    assert!(refused.message.contains("CTOR"), "{}", refused.message);
}

#[test]
fn a_target_that_disagrees_with_the_bits_is_refused() {
    let fixture: BlockTemplate = serde_json::from_str(REGTEST_TEMPLATE).unwrap();
    let mut session = ProviderSession::default();
    session
        .on_message(
            MESSAGE_TYPE_NEW_TEMPLATE,
            &mut to_bytes(test_tdp_new_template(5, true, &fixture)).unwrap(),
        )
        .unwrap();
    let mut actions = session
        .on_message(
            MESSAGE_TYPE_SET_NEW_PREV_HASH,
            &mut to_bytes(test_tdp_set_new_prev_hash(5, &fixture)).unwrap(),
        )
        .unwrap();
    let Some(SessionAction::Ready(mut ready)) = actions.pop() else {
        panic!("template was not ready");
    };
    ready.tip.target = [0x01; 32];
    let (solutions, _queue) = mpsc::channel(1);
    let refused = provided_block_template(
        *ready,
        u64::from(fixture.height),
        block_size_floor(BitcoinCashNetwork::Regtest, BCH_BLOCK_SPACING),
        fixture.curtime,
        solutions,
    )
    .unwrap_err();
    assert!(refused.message.contains("target"), "{}", refused.message);
}

#[test]
fn a_template_after_its_set_new_prev_hash_takes_the_current_time() {
    let fixture: BlockTemplate = serde_json::from_str(REGTEST_TEMPLATE).unwrap();
    let mut session = ProviderSession::default();
    session
        .on_message(
            MESSAGE_TYPE_NEW_TEMPLATE,
            &mut to_bytes(test_tdp_new_template(5, true, &fixture)).unwrap(),
        )
        .unwrap();
    let mut actions = session
        .on_message(
            MESSAGE_TYPE_SET_NEW_PREV_HASH,
            &mut to_bytes(test_tdp_set_new_prev_hash(5, &fixture)).unwrap(),
        )
        .unwrap();
    let Some(SessionAction::Ready(ready)) = actions.pop() else {
        panic!("template was not ready");
    };
    let (solutions, _queue) = mpsc::channel(1);
    let template = provided_block_template(
        *ready,
        u64::from(fixture.height),
        block_size_floor(BitcoinCashNetwork::Regtest, BCH_BLOCK_SPACING),
        fixture.curtime + 30,
        solutions,
    )
    .unwrap();
    assert_eq!(template.curtime, fixture.curtime + 30);
    assert_eq!(template.mintime, fixture.curtime);
}

#[test]
fn coinbase_output_constraints_reserve_the_largest_coinbase_submit_solution_carries() {
    let frame = coinbase_output_constraints_frame().unwrap();
    let mut messages = decode_plain_frames(&mut Decoder::new(), &mut Vec::new(), &frame).unwrap();
    let Sv2Message {
        message_type,
        mut payload,
        ..
    } = messages.remove(0);
    assert_eq!(message_type, MESSAGE_TYPE_COINBASE_OUTPUT_CONSTRAINTS);
    let constraints = CoinbaseOutputConstraints::from_bytes(&mut payload).unwrap();
    assert_eq!(constraints.coinbase_output_max_additional_size, 65_382);
    assert_eq!(
        COINBASE_WITHOUT_OUTPUTS + OUTPUT_COUNT_SIZE + COINBASE_OUTPUT_RESERVE,
        u32::from(u16::MAX)
    );
}

#[test]
fn coinbase_output_constraints_reserve_zero_bch_sigchecks() {
    let frame = coinbase_output_constraints_frame().unwrap();
    let mut messages = decode_plain_frames(&mut Decoder::new(), &mut Vec::new(), &frame).unwrap();
    let Sv2Message {
        message_type,
        mut payload,
        ..
    } = messages.remove(0);
    assert_eq!(message_type, MESSAGE_TYPE_COINBASE_OUTPUT_CONSTRAINTS);
    // The wire payload keeps the existing u32 byte reserve and u16 field.
    assert_eq!(payload.len(), 6);
    let constraints = CoinbaseOutputConstraints::from_bytes(&mut payload).unwrap();
    assert_eq!(constraints.coinbase_output_max_additional_sigops, 0);
}

#[test]
fn setup_connection_asks_for_template_distribution_version_two() {
    let provider = TemplateProvider {
        address: "127.0.0.1:8442".to_string(),
        authority_public_key: None,
        network: BitcoinCashNetwork::Regtest,
        proxy: None,
    };
    let frame = setup_connection_frame(&provider).unwrap();
    let mut messages = decode_plain_frames(&mut Decoder::new(), &mut Vec::new(), &frame).unwrap();
    let Sv2Message {
        message_type,
        mut payload,
        ..
    } = messages.remove(0);
    assert_eq!(message_type, MESSAGE_TYPE_SETUP_CONNECTION);
    let setup = SetupConnection::from_bytes(&mut payload).unwrap();
    assert_eq!(setup.protocol, Protocol::TemplateDistributionProtocol);
    assert_eq!(
        (setup.min_version, setup.max_version, setup.flags),
        (2, 2, 0)
    );
    assert_eq!(setup.endpoint_host.as_utf8_or_hex(), "127.0.0.1");
    assert_eq!(setup.endpoint_port, 8442);
}

#[test]
fn submit_solution_carries_the_header_fields_and_the_coinbase() {
    let block = Block {
        header: Header {
            version: Version::from_consensus(0x2000_0004),
            prev_blockhash: BlockHash::all_zeros(),
            merkle_root: TxMerkleNode::all_zeros(),
            time: 1_791_754_400,
            bits: CompactTarget::from_consensus(0x207f_ffff),
            nonce: 99,
        },
        txdata: vec![test_coinbase_transaction(1)],
    };
    let frames = submit_solution_frames(
        &Solution {
            template_id: 77,
            height: 102,
            max_coinbase_size: CHAIN_MAX_TX_SIZE,
            block: block.clone(),
        },
        true,
    )
    .unwrap();
    // A coinbase that fits the core field sends no chunk.
    assert_eq!(frames.len(), 1);
    let mut messages =
        decode_plain_frames(&mut Decoder::new(), &mut Vec::new(), &frames[0]).unwrap();
    let Sv2Message {
        message_type,
        mut payload,
        ..
    } = messages.remove(0);
    assert_eq!(message_type, MESSAGE_TYPE_SUBMIT_SOLUTION);
    let solution = SubmitSolution::from_bytes(&mut payload).unwrap();
    assert_eq!(solution.template_id, 77);
    assert_eq!(solution.version, 0x2000_0004);
    assert_eq!(solution.ntime, 1_791_754_400);
    assert_eq!(solution.nonce, 99);
    assert_eq!(
        solution.coinbase_tx.as_bytes(),
        serialize(&block.txdata[0]).as_slice()
    );
}

/// A block whose coinbase serializes to exactly `size` bytes.
fn block_with_coinbase_of(size: usize) -> Block {
    let mut coinbase = test_coinbase_transaction(1);
    let base = serialize(&coinbase).len();
    // One output of value 8 bytes, a script length and the script: the
    // length prefix grows from one to three bytes past 252 and to five past
    // 65,535.
    let mut script = size - base - 8 - 3;
    coinbase.output.push(TxOut {
        value: bitcoin::Amount::ZERO,
        script_pubkey: ScriptBuf::from_bytes(vec![0x6a; script]),
    });
    if serialize(&coinbase).len() != size {
        script = size - base - 8 - 5;
        coinbase.output.last_mut().unwrap().script_pubkey =
            ScriptBuf::from_bytes(vec![0x6a; script]);
    }
    assert_eq!(serialize(&coinbase).len(), size);
    Block {
        header: Header {
            version: Version::from_consensus(0x2000_0000),
            prev_blockhash: BlockHash::all_zeros(),
            merkle_root: TxMerkleNode::all_zeros(),
            time: 1,
            bits: CompactTarget::from_consensus(0x207f_ffff),
            nonce: 0,
        },
        txdata: vec![coinbase],
    }
}

/// The coinbase `frames` send: the `0x08` chunks in order, then the tail in
/// `SubmitSolution`, which must come last.
fn coinbase_of_solution_frames(frames: &[Vec<u8>], template_id: u64) -> Vec<u8> {
    let mut coinbase = Vec::new();
    let (last, chunks) = frames.split_last().unwrap();
    for frame in chunks {
        let mut message = decode_plain_frames(&mut Decoder::new(), &mut Vec::new(), frame)
            .unwrap()
            .remove(0);
        assert_eq!(message.extension_type, LARGE_TEMPLATES_EXTENSION);
        assert!(!message.channel_message);
        assert_eq!(message.message_type, SUBMIT_SOLUTION_COINBASE_TX);
        let chunk = SubmitSolutionCoinbaseTx::from_bytes(&mut message.payload).unwrap();
        assert_eq!(chunk.template_id, template_id);
        // Every chunk but the last carries at least 65,535 bytes.
        assert!(chunk.coinbase_tx_chunk.as_bytes().len() >= MAX_CORE_FIELD);
        coinbase.extend_from_slice(chunk.coinbase_tx_chunk.as_bytes());
    }
    let mut message = decode_plain_frames(&mut Decoder::new(), &mut Vec::new(), last)
        .unwrap()
        .remove(0);
    assert_eq!(message.message_type, MESSAGE_TYPE_SUBMIT_SOLUTION);
    let solution = SubmitSolution::from_bytes(&mut message.payload).unwrap();
    assert_eq!(solution.template_id, template_id);
    coinbase.extend_from_slice(solution.coinbase_tx.as_bytes());
    coinbase
}

/// A coinbase of 65,535 bytes fits `SubmitSolution` alone, with or without
/// the large templates extension; one byte more needs `0x08` chunks, which
/// only a connection that negotiated the extension sends.
#[test]
fn a_coinbase_past_65_535_bytes_goes_in_chunks_only_with_large_templates() {
    let fits = block_with_coinbase_of(MAX_CORE_FIELD);
    for large_templates in [false, true] {
        let frames = submit_solution_frames(
            &Solution {
                template_id: 1,
                height: 102,
                max_coinbase_size: CHAIN_MAX_TX_SIZE,
                block: fits.clone(),
            },
            large_templates,
        )
        .unwrap();
        assert_eq!(frames.len(), 1);
    }
    let past = block_with_coinbase_of(MAX_CORE_FIELD + 1);
    let solution = Solution {
        template_id: 1,
        height: 102,
        max_coinbase_size: CHAIN_MAX_TX_SIZE,
        block: past.clone(),
    };
    assert!(submit_solution_frames(&solution, false).is_none());
    let frames = submit_solution_frames(&solution, true).unwrap();
    assert_eq!(frames.len(), 2);
    assert_eq!(
        coinbase_of_solution_frames(&frames, 1),
        serialize(&past.txdata[0])
    );
}

/// A chunked coinbase is bounded by the template's `max_coinbase_size`: one
/// of exactly that size goes to the provider, one byte more goes over RPC.
#[test]
fn a_chunked_coinbase_is_bounded_by_the_templates_max_coinbase_size() {
    let size = 200_000;
    let block = block_with_coinbase_of(size);
    let at_limit = Solution {
        template_id: 5,
        height: 102,
        max_coinbase_size: size as u64,
        block: block.clone(),
    };
    let frames = submit_solution_frames(&at_limit, true).unwrap();
    assert_eq!(
        coinbase_of_solution_frames(&frames, 5),
        serialize(&block.txdata[0])
    );
    let below = Solution {
        max_coinbase_size: size as u64 - 1,
        ..at_limit
    };
    assert!(submit_solution_frames(&below, true).is_none());
}

/// A coinbase of Bitcoin Cash's largest transaction size goes in one chunk
/// and a tail: every chunk is filled close to the frame limit.
#[test]
fn a_coinbase_of_the_chain_limit_goes_in_one_chunk() {
    let block = block_with_coinbase_of(CHAIN_MAX_TX_SIZE as usize);
    let frames = submit_solution_frames(
        &Solution {
            template_id: 9,
            height: 102,
            max_coinbase_size: CHAIN_MAX_TX_SIZE,
            block: block.clone(),
        },
        true,
    )
    .unwrap();
    assert_eq!(frames.len(), 2);
    assert_eq!(
        coinbase_of_solution_frames(&frames, 9),
        serialize(&block.txdata[0])
    );
}

#[tokio::test]
async fn templates_flow_from_an_unencrypted_provider_and_solutions_flow_back() {
    let fixture: BlockTemplate = serde_json::from_str(CHIPNET_TEMPLATE).unwrap();
    let rpc = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_partial_json(serde_json::json!({
            "method": "getblockheader",
            "params": [fixture.previousblockhash, true],
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "result": {"height": fixture.height - 1},
            "error": null,
            "id": 0,
        })))
        .expect(1)
        .mount(&rpc)
        .await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let provider = TemplateProvider {
        address: listener.local_addr().unwrap().to_string(),
        authority_public_key: None,
        network: BitcoinCashNetwork::Chipnet,
        proxy: None,
    };
    let (notify_tx, mut notify_rx) = mpsc::channel(4);
    start_template_provider(
        provider,
        BitcoinRpcConfig {
            url: rpc.uri(),
            username: "user".to_string(),
            password: "pass".to_string(),
        },
        notify_tx,
        true,
    )
    .await
    .unwrap();
    let mut server = TestSv2Server::accept(&listener, None).await;
    let mut setup_payload = server.receive(MESSAGE_TYPE_SETUP_CONNECTION).await;
    let setup = SetupConnection::from_bytes(&mut setup_payload).unwrap();
    assert_eq!(setup.protocol, Protocol::TemplateDistributionProtocol);
    server
        .send_message(
            MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS,
            SetupConnectionSuccess {
                used_version: 2,
                flags: 0,
            },
        )
        .await;
    server.answer_extensions(&[]).await;
    let mut constraints_payload = server
        .receive(MESSAGE_TYPE_COINBASE_OUTPUT_CONSTRAINTS)
        .await;
    let constraints = CoinbaseOutputConstraints::from_bytes(&mut constraints_payload).unwrap();
    assert_eq!(
        constraints.coinbase_output_max_additional_size,
        COINBASE_OUTPUT_RESERVE
    );
    server
        .send_message(
            MESSAGE_TYPE_NEW_TEMPLATE,
            test_tdp_new_template(41, true, &fixture),
        )
        .await;
    server
        .send_message(
            MESSAGE_TYPE_SET_NEW_PREV_HASH,
            test_tdp_set_new_prev_hash(41, &fixture),
        )
        .await;
    let mut request_payload = server.receive(MESSAGE_TYPE_REQUEST_TRANSACTION_DATA).await;
    let request = RequestTransactionData::from_bytes(&mut request_payload).unwrap();
    assert_eq!(request.template_id, 41);
    server
        .send_message(
            MESSAGE_TYPE_REQUEST_TRANSACTION_DATA_SUCCESS,
            test_tdp_transaction_data(41, &fixture),
        )
        .await;
    let Some(NotifyCmd::SendToAll { template }) = timeout(Duration::from_secs(5), notify_rx.recv())
        .await
        .unwrap()
    else {
        panic!("expected a template for the notifier");
    };
    assert_eq!(template.height, fixture.height);
    assert_eq!(template.previousblockhash, fixture.previousblockhash);
    assert_eq!(template.transactions.len(), fixture.transactions.len());
    // The node reported no ABLA state, so chipnet's floor stands in.
    assert_eq!(template.sizelimit, 2_000_000);
    let block = Block {
        header: Header {
            version: Version::from_consensus(fixture.version),
            prev_blockhash: BlockHash::from_str(&fixture.previousblockhash).unwrap(),
            merkle_root: TxMerkleNode::all_zeros(),
            time: fixture.curtime,
            bits: CompactTarget::from_unprefixed_hex(&fixture.bits).unwrap(),
            nonce: 1234,
        },
        txdata: vec![test_coinbase_transaction(1)],
    };
    template
        .provided
        .as_ref()
        .unwrap()
        .submit(block.clone())
        .unwrap();
    let mut solution_payload = server.receive(MESSAGE_TYPE_SUBMIT_SOLUTION).await;
    let solution = SubmitSolution::from_bytes(&mut solution_payload).unwrap();
    assert_eq!(solution.template_id, 41);
    assert_eq!(solution.nonce, 1234);
    assert_eq!(
        solution.coinbase_tx.as_bytes(),
        serialize(&block.txdata[0]).as_slice()
    );
}

/// A node RPC that answers the template's parent lookup, as often as asked.
async fn parent_lookup_rpc(fixture: &BlockTemplate) -> MockServer {
    let rpc = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_partial_json(serde_json::json!({
            "method": "getblockheader",
            "params": [fixture.previousblockhash, true],
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "result": {"height": fixture.height - 1},
            "error": null,
            "id": 0,
        })))
        .mount(&rpc)
        .await;
    rpc
}

/// Accept one unencrypted provider connection on `listener`, set it up and
/// give it `fixture` as template `template_id`. Returns the open connection.
async fn serve_one_template(
    listener: &TcpListener,
    fixture: &BlockTemplate,
    template_id: u64,
) -> TestSv2Server {
    let mut server = TestSv2Server::accept(listener, None).await;
    server.receive(MESSAGE_TYPE_SETUP_CONNECTION).await;
    server
        .send_message(
            MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS,
            SetupConnectionSuccess {
                used_version: 2,
                flags: 0,
            },
        )
        .await;
    server.answer_extensions(&[]).await;
    server
        .receive(MESSAGE_TYPE_COINBASE_OUTPUT_CONSTRAINTS)
        .await;
    server
        .send_message(
            MESSAGE_TYPE_NEW_TEMPLATE,
            test_tdp_new_template(template_id, true, fixture),
        )
        .await;
    server
        .send_message(
            MESSAGE_TYPE_SET_NEW_PREV_HASH,
            test_tdp_set_new_prev_hash(template_id, fixture),
        )
        .await;
    server.receive(MESSAGE_TYPE_REQUEST_TRANSACTION_DATA).await;
    server
        .send_message(
            MESSAGE_TYPE_REQUEST_TRANSACTION_DATA_SUCCESS,
            test_tdp_transaction_data(template_id, fixture),
        )
        .await;
    server
}

/// Start the provider client on `listener`'s address with `lost_contact_after`.
fn start_keep_connected(
    listener: &TcpListener,
    rpc: &MockServer,
    lost_contact_after: Duration,
) -> mpsc::Receiver<NotifyCmd> {
    let provider = TemplateProvider {
        address: listener.local_addr().unwrap().to_string(),
        authority_public_key: None,
        network: BitcoinCashNetwork::Chipnet,
        proxy: None,
    };
    let bitcoind = BitcoindRpcClient::new(&rpc.uri(), "user", "pass").unwrap();
    let (notify_tx, notify_rx) = mpsc::channel(8);
    tokio::spawn(async move {
        keep_connected(&provider, &bitcoind, &notify_tx, lost_contact_after, true).await;
    });
    notify_rx
}

/// A provider that published a template and then went away: once no
/// connection has published for the limit, mining work is withdrawn, once.
/// Reconnection attempts in between do not keep the work.
#[tokio::test]
async fn work_is_withdrawn_once_the_provider_is_gone_past_the_limit() {
    let fixture: BlockTemplate = serde_json::from_str(CHIPNET_TEMPLATE).unwrap();
    let rpc = parent_lookup_rpc(&fixture).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let limit = Duration::from_secs(2);
    let mut notify_rx = start_keep_connected(&listener, &rpc, limit);

    let server = serve_one_template(&listener, &fixture, 41).await;
    let Some(NotifyCmd::SendToAll { .. }) = timeout(Duration::from_secs(5), notify_rx.recv())
        .await
        .unwrap()
    else {
        panic!("expected the provider's template");
    };
    drop(server);
    drop(listener);
    let gone = Instant::now();

    let Some(NotifyCmd::Withdraw) = timeout(Duration::from_secs(10), notify_rx.recv())
        .await
        .expect("work must be withdrawn once the provider is gone past the limit")
    else {
        panic!("expected a withdrawal");
    };
    assert!(gone.elapsed() >= limit - Duration::from_millis(100));
    assert!(
        timeout(Duration::from_secs(4), notify_rx.recv())
            .await
            .is_err(),
        "the work is withdrawn once"
    );
}

/// A provider that comes back and publishes within the limit keeps the work.
#[tokio::test]
async fn a_provider_back_within_the_limit_keeps_the_work() {
    let fixture: BlockTemplate = serde_json::from_str(CHIPNET_TEMPLATE).unwrap();
    let rpc = parent_lookup_rpc(&fixture).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut notify_rx = start_keep_connected(&listener, &rpc, Duration::from_secs(4));

    let first = serve_one_template(&listener, &fixture, 41).await;
    let Some(NotifyCmd::SendToAll { .. }) = timeout(Duration::from_secs(5), notify_rx.recv())
        .await
        .unwrap()
    else {
        panic!("expected the provider's template");
    };
    drop(first);

    let _second = serve_one_template(&listener, &fixture, 42).await;
    let Some(NotifyCmd::SendToAll { .. }) = timeout(Duration::from_secs(5), notify_rx.recv())
        .await
        .unwrap()
    else {
        panic!("expected the provider's template after reconnecting");
    };
    assert!(
        timeout(Duration::from_secs(6), notify_rx.recv())
            .await
            .is_err(),
        "an open connection keeps the work however quiet it is"
    );
}

#[tokio::test]
async fn a_noise_provider_signed_by_the_pinned_key_sends_templates() {
    let fixture: BlockTemplate = serde_json::from_str(REGTEST_TEMPLATE).unwrap();
    let rpc = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_partial_json(
            serde_json::json!({"method": "getblockheader"}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "result": {"height": fixture.height - 1},
            "error": null,
            "id": 0,
        })))
        .mount(&rpc)
        .await;
    let authority = test_sv2_authority();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let provider = TemplateProvider {
        address: listener.local_addr().unwrap().to_string(),
        authority_public_key: Some(authority.public_key),
        network: BitcoinCashNetwork::Regtest,
        proxy: None,
    };
    let (notify_tx, mut notify_rx) = mpsc::channel(4);
    start_template_provider(
        provider,
        BitcoinRpcConfig {
            url: rpc.uri(),
            username: "user".to_string(),
            password: "pass".to_string(),
        },
        notify_tx,
        true,
    )
    .await
    .unwrap();
    let mut server = TestSv2Server::accept(&listener, Some(&authority)).await;
    server.receive(MESSAGE_TYPE_SETUP_CONNECTION).await;
    server
        .send_message(
            MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS,
            SetupConnectionSuccess {
                used_version: 2,
                flags: 0,
            },
        )
        .await;
    server.answer_extensions(&[]).await;
    server
        .receive(MESSAGE_TYPE_COINBASE_OUTPUT_CONSTRAINTS)
        .await;
    server
        .send_message(
            MESSAGE_TYPE_NEW_TEMPLATE,
            test_tdp_new_template(3, true, &fixture),
        )
        .await;
    server
        .send_message(
            MESSAGE_TYPE_SET_NEW_PREV_HASH,
            test_tdp_set_new_prev_hash(3, &fixture),
        )
        .await;
    let Some(NotifyCmd::SendToAll { template }) = timeout(Duration::from_secs(5), notify_rx.recv())
        .await
        .unwrap()
    else {
        panic!("expected a template for the notifier");
    };
    assert_eq!(template.height, fixture.height);
}

#[tokio::test]
async fn a_provider_signed_by_another_authority_is_refused() {
    let authority = test_sv2_authority();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    // The x-only key of secret 0x01..01: a valid key, but not the
    // provider's authority.
    let other_key = Keypair::from_seckey_slice(&Secp256k1::new(), &[1u8; 32])
        .unwrap()
        .x_only_public_key()
        .0
        .serialize();
    let provider = TemplateProvider {
        address: listener.local_addr().unwrap().to_string(),
        authority_public_key: Some(other_key),
        network: BitcoinCashNetwork::Regtest,
        proxy: None,
    };
    let mut silent_providers = HashSet::with_capacity(1);
    let (_server, opened) = tokio::join!(
        TestSv2Server::accept(&listener, Some(&authority)),
        open_connection(&provider, &mut silent_providers, true)
    );
    let Err(refused) = opened else {
        panic!("a provider with another authority was accepted");
    };
    assert!(refused.contains("pinned authority"), "{refused}");
}

#[tokio::test]
async fn a_refused_setup_connection_ends_the_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let provider = TemplateProvider {
        address: listener.local_addr().unwrap().to_string(),
        authority_public_key: None,
        network: BitcoinCashNetwork::Regtest,
        proxy: None,
    };
    let refuse = async {
        let mut server = TestSv2Server::accept(&listener, None).await;
        server.receive(MESSAGE_TYPE_SETUP_CONNECTION).await;
        server
            .send_message(
                MESSAGE_TYPE_SETUP_CONNECTION_ERROR,
                SetupConnectionError {
                    flags: 0,
                    error_code: "unsupported-protocol".try_into().unwrap(),
                },
            )
            .await;
        server
    };
    let mut silent_providers = HashSet::with_capacity(1);
    let (_server, opened) = tokio::join!(
        refuse,
        open_connection(&provider, &mut silent_providers, true)
    );
    let Err(refused) = opened else {
        panic!("a refused setup opened the connection");
    };
    assert!(refused.contains("unsupported-protocol"), "{refused}");
}

/// The node waits for the answer to `RequestExtensions` twice as long as
/// `SetupConnection` took, but at least 250 ms and at most the setup
/// timeout.
#[test]
fn the_extensions_wait_is_twice_the_setup_round_trip_within_its_bounds() {
    assert_eq!(
        extensions_wait(Duration::from_millis(400), SETUP_TIMEOUT),
        Duration::from_millis(800)
    );
    assert_eq!(
        extensions_wait(Duration::from_millis(10), SETUP_TIMEOUT),
        MIN_EXTENSIONS_WAIT
    );
    assert_eq!(
        extensions_wait(Duration::from_secs(8), SETUP_TIMEOUT),
        SETUP_TIMEOUT
    );
    // An answer over I2P may take longer than a direct provider's limit.
    assert_eq!(
        extensions_wait(Duration::from_secs(8), Route::I2p.reply_timeout()),
        Duration::from_secs(16)
    );
}

/// A provider that took 500 ms to answer `SetupConnection` has 1 s to answer
/// `RequestExtensions`: its grant after 600 ms, past the 250 ms floor, is
/// still taken.
#[tokio::test]
async fn a_slow_setup_gets_a_longer_wait_for_the_extensions_answer() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let provider = TemplateProvider {
        address: listener.local_addr().unwrap().to_string(),
        authority_public_key: None,
        network: BitcoinCashNetwork::Regtest,
        proxy: None,
    };
    let slow = async {
        let mut server = TestSv2Server::accept(&listener, None).await;
        server.receive(MESSAGE_TYPE_SETUP_CONNECTION).await;
        sleep(Duration::from_millis(500)).await;
        server
            .send_message(
                MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS,
                SetupConnectionSuccess {
                    used_version: 2,
                    flags: 0,
                },
            )
            .await;
        server
            .receive_extension(EXTENSIONS_NEGOTIATION, REQUEST_EXTENSIONS)
            .await;
        sleep(Duration::from_millis(600)).await;
        server
            .send_frame(
                encode_extension_frame(
                    EXTENSIONS_NEGOTIATION,
                    REQUEST_EXTENSIONS_SUCCESS,
                    false,
                    &extensions_payload(1, &[LARGE_TEMPLATES_EXTENSION]),
                )
                .unwrap(),
            )
            .await;
        server
            .receive(MESSAGE_TYPE_COINBASE_OUTPUT_CONSTRAINTS)
            .await;
        server
    };
    let mut silent_providers = HashSet::with_capacity(1);
    let (_server, opened) = tokio::join!(
        slow,
        open_connection(&provider, &mut silent_providers, true)
    );
    let Ok((_, _, session, _)) = opened else {
        panic!("the slow provider's connection did not open");
    };
    assert!(session.push.is_some());
    assert!(silent_providers.is_empty());
}

/// A provider that does not answer `RequestExtensions` costs its first
/// connection the wait, at least 250 ms, and is not asked again: the next
/// connection declares its coinbase output constraints right after
/// `SetupConnection.Success`.
#[tokio::test]
async fn a_silent_provider_is_not_asked_for_extensions_again() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let provider = TemplateProvider {
        address: listener.local_addr().unwrap().to_string(),
        authority_public_key: None,
        network: BitcoinCashNetwork::Regtest,
        proxy: None,
    };
    let mut silent_providers = HashSet::with_capacity(1);
    let ignore = async {
        let mut server = TestSv2Server::accept(&listener, None).await;
        server.receive(MESSAGE_TYPE_SETUP_CONNECTION).await;
        server
            .send_message(
                MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS,
                SetupConnectionSuccess {
                    used_version: 2,
                    flags: 0,
                },
            )
            .await;
        let answered = Instant::now();
        server
            .receive_extension(EXTENSIONS_NEGOTIATION, REQUEST_EXTENSIONS)
            .await;
        server
            .receive(MESSAGE_TYPE_COINBASE_OUTPUT_CONSTRAINTS)
            .await;
        assert!(answered.elapsed() >= MIN_EXTENSIONS_WAIT);
        server
    };
    let (_first, opened) = tokio::join!(
        ignore,
        open_connection(&provider, &mut silent_providers, true)
    );
    let Ok((_, _, session, _)) = opened else {
        panic!("the silent provider's first connection did not open");
    };
    assert!(session.push.is_none());
    assert!(silent_providers.contains(&provider.address));

    let standard = async {
        let mut server = TestSv2Server::accept(&listener, None).await;
        server.receive(MESSAGE_TYPE_SETUP_CONNECTION).await;
        server
            .send_message(
                MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS,
                SetupConnectionSuccess {
                    used_version: 2,
                    flags: 0,
                },
            )
            .await;
        server
            .receive(MESSAGE_TYPE_COINBASE_OUTPUT_CONSTRAINTS)
            .await;
        server
    };
    let (_second, opened) = tokio::join!(
        standard,
        open_connection(&provider, &mut silent_providers, true)
    );
    let Ok((_, _, session, _)) = opened else {
        panic!("the silent provider's second connection did not open");
    };
    assert!(session.push.is_none());
}

/// A provider that answers `RequestExtensions`, even with a refusal, is
/// asked again on its next connection.
#[tokio::test]
async fn an_answering_provider_is_asked_for_extensions_on_every_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let provider = TemplateProvider {
        address: listener.local_addr().unwrap().to_string(),
        authority_public_key: None,
        network: BitcoinCashNetwork::Regtest,
        proxy: None,
    };
    let mut silent_providers = HashSet::with_capacity(1);
    let refuse = async {
        let mut server = TestSv2Server::accept(&listener, None).await;
        server.receive(MESSAGE_TYPE_SETUP_CONNECTION).await;
        server
            .send_message(
                MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS,
                SetupConnectionSuccess {
                    used_version: 2,
                    flags: 0,
                },
            )
            .await;
        server.answer_extensions(&[]).await;
        server
            .receive(MESSAGE_TYPE_COINBASE_OUTPUT_CONSTRAINTS)
            .await;
        server
    };
    let (_first, opened) = tokio::join!(
        refuse,
        open_connection(&provider, &mut silent_providers, true)
    );
    assert!(opened.is_ok());
    assert!(silent_providers.is_empty());

    let grant = async {
        let mut server = TestSv2Server::accept(&listener, None).await;
        server.receive(MESSAGE_TYPE_SETUP_CONNECTION).await;
        server
            .send_message(
                MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS,
                SetupConnectionSuccess {
                    used_version: 2,
                    flags: 0,
                },
            )
            .await;
        server.answer_extensions(&[LARGE_TEMPLATES_EXTENSION]).await;
        server
            .receive(MESSAGE_TYPE_COINBASE_OUTPUT_CONSTRAINTS)
            .await;
        server
    };
    let (_second, opened) = tokio::join!(
        grant,
        open_connection(&provider, &mut silent_providers, true)
    );
    let Ok((_, _, session, _)) = opened else {
        panic!("the answering provider's second connection did not open");
    };
    assert!(session.push.is_some());
}

/// A provider that sets up a connection and answers `RequestExtensions`
/// granting `granted`.
async fn set_up_granting(listener: &TcpListener, granted: &[u16]) -> TestSv2Server {
    let mut server = TestSv2Server::accept(listener, None).await;
    server.receive(MESSAGE_TYPE_SETUP_CONNECTION).await;
    server
        .send_message(
            MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS,
            SetupConnectionSuccess {
                used_version: 2,
                flags: 0,
            },
        )
        .await;
    server.answer_extensions(granted).await;
    server
}

/// Without `sv2_backward_compatible`, a provider that does not grant the
/// large templates extension fails the connection with an error that names
/// it (CHIP-2026-12 Serving Bitcoin Cash, rule 4); one that grants it opens.
#[tokio::test]
async fn a_provider_that_refuses_large_templates_fails_the_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let provider = TemplateProvider {
        address: listener.local_addr().unwrap().to_string(),
        authority_public_key: None,
        network: BitcoinCashNetwork::Regtest,
        proxy: None,
    };
    let mut silent_providers = HashSet::with_capacity(1);
    let (_server, opened) = tokio::join!(
        set_up_granting(&listener, &[]),
        open_connection(&provider, &mut silent_providers, false)
    );
    let Err(refused) = opened else {
        panic!("a provider without 0x4C54 was served");
    };
    assert!(refused.contains("0x4C54"), "{refused}");
    assert!(refused.contains("did not grant"), "{refused}");

    let grant = async {
        let mut server = set_up_granting(&listener, &[LARGE_TEMPLATES_EXTENSION]).await;
        server
            .receive(MESSAGE_TYPE_COINBASE_OUTPUT_CONSTRAINTS)
            .await;
        server
    };
    let (_server, opened) = tokio::join!(
        grant,
        open_connection(&provider, &mut silent_providers, false)
    );
    let Ok((_, _, session, _)) = opened else {
        panic!("a provider that grants 0x4C54 was refused");
    };
    assert!(session.push.is_some());
}

/// Without `sv2_backward_compatible`, a provider that does not answer
/// `RequestExtensions` within the wait fails the connection with an error
/// that names `0x4C54`, and is asked again on the next connection.
#[tokio::test]
async fn a_provider_that_does_not_answer_fails_the_connection_and_is_asked_again() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let provider = TemplateProvider {
        address: listener.local_addr().unwrap().to_string(),
        authority_public_key: None,
        network: BitcoinCashNetwork::Regtest,
        proxy: None,
    };
    let mut silent_providers = HashSet::with_capacity(1);
    let ignore = async {
        let mut server = TestSv2Server::accept(&listener, None).await;
        server.receive(MESSAGE_TYPE_SETUP_CONNECTION).await;
        server
            .send_message(
                MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS,
                SetupConnectionSuccess {
                    used_version: 2,
                    flags: 0,
                },
            )
            .await;
        server
            .receive_extension(EXTENSIONS_NEGOTIATION, REQUEST_EXTENSIONS)
            .await;
        server
    };
    let (_server, opened) = tokio::join!(
        ignore,
        open_connection(&provider, &mut silent_providers, false)
    );
    let Err(refused) = opened else {
        panic!("a provider that did not answer was served");
    };
    assert!(refused.contains("0x4C54"), "{refused}");
    assert!(refused.contains("did not answer"), "{refused}");
    assert!(silent_providers.is_empty());

    let grant = async {
        let mut server = set_up_granting(&listener, &[LARGE_TEMPLATES_EXTENSION]).await;
        server
            .receive(MESSAGE_TYPE_COINBASE_OUTPUT_CONSTRAINTS)
            .await;
        server
    };
    let (_server, opened) = tokio::join!(
        grant,
        open_connection(&provider, &mut silent_providers, false)
    );
    assert!(opened.is_ok());
}

/// An answer to `RequestExtensions` that comes after the wait is ignored:
/// the connection stays standard and still asks for each template's
/// transactions.
#[test]
fn a_late_answer_to_request_extensions_is_ignored() {
    let fixture: BlockTemplate = serde_json::from_str(CHIPNET_TEMPLATE).unwrap();
    let mut session = ProviderSession::with_unanswered_extensions();
    let late = session
        .dispatch(Sv2Message {
            channel_message: false,
            extension_type: EXTENSIONS_NEGOTIATION,
            message_type: REQUEST_EXTENSIONS_SUCCESS,
            payload: extensions_payload(1, &[LARGE_TEMPLATES_EXTENSION]),
        })
        .unwrap();
    assert!(late.is_empty());
    assert!(session.push.is_none());
    assert!(!session.extensions_unanswered);
    let announced = session
        .on_message(
            MESSAGE_TYPE_NEW_TEMPLATE,
            &mut to_bytes(test_tdp_new_template(9, true, &fixture)).unwrap(),
        )
        .unwrap();
    assert!(matches!(announced.as_slice(), [SessionAction::Send(_)]));
}

/// A provider that lists `0x4C54` in its `RequestExtensions.Success` grants
/// the extension. The node asks for it alone.
#[tokio::test]
async fn a_provider_that_lists_large_templates_grants_them() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut stream = TcpStream::connect(listener.local_addr().unwrap())
        .await
        .unwrap();
    let mut server = TestSv2Server::accept(&listener, None).await;
    let mut transport = Transport::Plain {
        decoder: Decoder::new(),
        inbox: Vec::new(),
    };
    let mut early_messages = Vec::new();
    let (asked, answer) = tokio::join!(
        server.answer_extensions(&[LARGE_TEMPLATES_EXTENSION]),
        negotiate_large_templates(
            &mut stream,
            &mut transport,
            &mut early_messages,
            SETUP_TIMEOUT
        )
    );
    assert_eq!(asked, vec![LARGE_TEMPLATES_EXTENSION]);
    assert_eq!(answer.unwrap(), ExtensionAnswer::Granted);
    assert!(early_messages.is_empty());
}

/// A `RequestExtensions.Success` without `0x4C54` leaves the connection
/// standard.
#[tokio::test]
async fn a_success_without_large_templates_refuses_them() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut stream = TcpStream::connect(listener.local_addr().unwrap())
        .await
        .unwrap();
    let mut server = TestSv2Server::accept(&listener, None).await;
    let mut transport = Transport::Plain {
        decoder: Decoder::new(),
        inbox: Vec::new(),
    };
    let mut early_messages = Vec::new();
    let (asked, answer) = tokio::join!(
        server.answer_extensions(&[]),
        negotiate_large_templates(
            &mut stream,
            &mut transport,
            &mut early_messages,
            SETUP_TIMEOUT
        )
    );
    assert_eq!(asked, vec![LARGE_TEMPLATES_EXTENSION]);
    assert_eq!(answer.unwrap(), ExtensionAnswer::Refused);
}

/// A `RequestExtensions.Error` leaves the connection standard.
#[tokio::test]
async fn a_request_extensions_error_refuses_large_templates() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut stream = TcpStream::connect(listener.local_addr().unwrap())
        .await
        .unwrap();
    let mut server = TestSv2Server::accept(&listener, None).await;
    let mut transport = Transport::Plain {
        decoder: Decoder::new(),
        inbox: Vec::new(),
    };
    let mut early_messages = Vec::new();
    let refuse = async {
        server
            .receive_extension(EXTENSIONS_NEGOTIATION, REQUEST_EXTENSIONS)
            .await;
        // Request 1: 0x4C54 is unsupported, and nothing is required.
        let mut error = extensions_payload(1, &[LARGE_TEMPLATES_EXTENSION]);
        error.extend_from_slice(&0u16.to_le_bytes());
        server
            .send_frame(
                encode_extension_frame(
                    EXTENSIONS_NEGOTIATION,
                    REQUEST_EXTENSIONS_ERROR,
                    false,
                    &error,
                )
                .unwrap(),
            )
            .await;
    };
    let (_, answer) = tokio::join!(
        refuse,
        negotiate_large_templates(
            &mut stream,
            &mut transport,
            &mut early_messages,
            SETUP_TIMEOUT
        )
    );
    assert_eq!(answer.unwrap(), ExtensionAnswer::Refused);
}

/// A provider may ignore `RequestExtensions`. The node waits its bounded
/// time, then carries on standard, keeping what the provider sent meanwhile.
#[tokio::test]
async fn a_provider_that_does_not_answer_leaves_the_connection_standard() {
    let fixture: BlockTemplate = serde_json::from_str(REGTEST_TEMPLATE).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut stream = TcpStream::connect(listener.local_addr().unwrap())
        .await
        .unwrap();
    let mut server = TestSv2Server::accept(&listener, None).await;
    let mut transport = Transport::Plain {
        decoder: Decoder::new(),
        inbox: Vec::new(),
    };
    let mut early_messages = Vec::new();
    let ignore = async {
        server
            .receive_extension(EXTENSIONS_NEGOTIATION, REQUEST_EXTENSIONS)
            .await;
        server
            .send_message(
                MESSAGE_TYPE_NEW_TEMPLATE,
                test_tdp_new_template(5, true, &fixture),
            )
            .await;
    };
    let (_, answer) = tokio::join!(
        ignore,
        negotiate_large_templates(
            &mut stream,
            &mut transport,
            &mut early_messages,
            Duration::from_millis(500),
        )
    );
    assert_eq!(answer.unwrap(), ExtensionAnswer::Unanswered);
    assert_eq!(early_messages.len(), 1);
    assert_eq!(early_messages[0].message_type, MESSAGE_TYPE_NEW_TEMPLATE);
}

/// Without the large templates extension a `0x4C54` frame ends the
/// connection, and so does a frame of `0x5052` or `0x4D4D`, which Template
/// Distribution never grants (CHIP-2026-12 Handshake Rules, rule 5).
#[test]
fn a_frame_of_an_extension_not_granted_ends_the_connection() {
    let fixture: BlockTemplate = serde_json::from_str(CHIPNET_TEMPLATE).unwrap();
    let page = to_bytes(test_tdp_transactions_page(
        9,
        &fixture.decode_transactions().unwrap(),
    ))
    .unwrap();
    for extension_type in [
        LARGE_TEMPLATES_EXTENSION,
        PAYOUT_OUTPUTS_EXTENSION,
        MERGE_DISCLOSURE_EXTENSION,
    ] {
        let mut session = ProviderSession::default();
        let refused = session
            .dispatch(Sv2Message {
                channel_message: false,
                extension_type,
                message_type: REQUEST_TRANSACTION_DATA_TRANSACTIONS,
                payload: page.clone(),
            })
            .unwrap_err();
        assert!(refused.contains("not granted"), "{refused}");
    }
    // Another extension is still ignored.
    let mut session = ProviderSession::default();
    assert!(
        session
            .dispatch(Sv2Message {
                channel_message: false,
                extension_type: 0x1234,
                message_type: 0x01,
                payload: page,
            })
            .unwrap()
            .is_empty()
    );
}

/// Every Template Distribution message of `0x4C54` has the channel bit
/// clear: one with it set ends the connection.
#[test]
fn a_large_templates_frame_with_the_channel_bit_ends_the_connection() {
    let fixture: BlockTemplate = serde_json::from_str(CHIPNET_TEMPLATE).unwrap();
    let mut session = announced_session(&fixture);
    let refused = session
        .dispatch(Sv2Message {
            channel_message: true,
            extension_type: LARGE_TEMPLATES_EXTENSION,
            message_type: TEMPLATE_LIMITS,
            payload: to_bytes(limits_for(1, 2_000_000)).unwrap(),
        })
        .unwrap_err();
    assert!(refused.contains("channel bit"), "{refused}");
}

/// A session that negotiated large templates, with template 1 announced on
/// its parent and nothing of its push yet.
fn announced_session(fixture: &BlockTemplate) -> ProviderSession {
    let mut session = ProviderSession::with_large_templates();
    session
        .on_message(
            MESSAGE_TYPE_NEW_TEMPLATE,
            &mut to_bytes(test_tdp_new_template(1, true, fixture)).unwrap(),
        )
        .unwrap();
    session
        .on_message(
            MESSAGE_TYPE_SET_NEW_PREV_HASH,
            &mut to_bytes(test_tdp_set_new_prev_hash(1, fixture)).unwrap(),
        )
        .unwrap();
    session
}

/// `TemplateLimits` for `template_id` with block size limit `block` and
/// today's transaction bounds within it.
fn limits_for(template_id: u64, block: u64) -> TemplateLimits {
    TemplateLimits {
        template_id,
        block_size_limit: block,
        max_tx_size: CHAIN_MAX_TX_SIZE.min(block),
        max_coinbase_size: CHAIN_MAX_TX_SIZE.min(block),
        min_tx_size: 65,
    }
}

/// Send `limits` to `session` as a `TemplateLimits` frame.
fn send_limits(session: &mut ProviderSession, limits: TemplateLimits) -> Result<(), String> {
    session.on_large_templates(TEMPLATE_LIMITS, &mut to_bytes(limits).unwrap())
}

/// The template the push of all of `fixture`'s transactions in one Success
/// makes ready.
fn pushed_template(session: &mut ProviderSession, fixture: &BlockTemplate) -> ReadyTemplate {
    let mut actions = session
        .on_message(
            MESSAGE_TYPE_REQUEST_TRANSACTION_DATA_SUCCESS,
            &mut to_bytes(test_tdp_transaction_data(1, fixture)).unwrap(),
        )
        .unwrap();
    let Some(SessionAction::Ready(ready)) = actions.pop() else {
        panic!("template was not ready");
    };
    *ready
}

/// The block size limit of a template's `TemplateLimits` is the one its
/// block is checked against, in place of the node's: a limit that leaves
/// room for the largest coinbase `SubmitSolution` carries alone is taken,
/// one byte less refuses the template, whatever limit the node reports.
#[test]
fn template_limits_set_the_block_size_limit_of_their_template() {
    let fixture: BlockTemplate = serde_json::from_str(CHIPNET_TEMPLATE).unwrap();
    let transaction_bytes = fixture
        .decode_transactions()
        .unwrap()
        .iter()
        .map(|transaction| transaction.total_size() as u64)
        .sum::<u64>();
    let exact =
        transaction_bytes + u64::from(HEADER_AND_COUNT_SIZE) + u64::from(MAX_SUBMITTED_COINBASE);
    let (solutions, _queue) = mpsc::channel(1);
    for (block, fits) in [(exact, true), (exact - 1, false)] {
        let mut session = announced_session(&fixture);
        send_limits(&mut session, limits_for(1, block)).unwrap();
        let ready = pushed_template(&mut session, &fixture);
        assert_eq!(
            ready.announced.bounds.map(|bounds| bounds.block_size_limit),
            Some(block)
        );
        let built = provided_block_template(
            ready,
            u64::from(fixture.height),
            u64::MAX,
            fixture.curtime,
            solutions.clone(),
        );
        match built {
            Ok(template) => {
                assert!(fits);
                assert_eq!(template.sizelimit, exact);
                assert_eq!(
                    template.provided.as_ref().unwrap().bounds().unwrap(),
                    ConsensusBounds::from_template_limits(&limits_for(1, exact)).unwrap()
                );
            }
            Err(refused) => {
                assert!(!fits);
                assert!(refused.message.contains("no room for the coinbase"));
            }
        }
    }
}

/// A template whose transaction is larger than its `TemplateLimits` allow
/// is refused: the largest transaction at `max_tx_size` is taken, one byte
/// over it is not.
#[test]
fn template_limits_bound_the_largest_transaction() {
    let fixture: BlockTemplate = serde_json::from_str(CHIPNET_TEMPLATE).unwrap();
    let largest = fixture
        .decode_transactions()
        .unwrap()
        .iter()
        .map(|transaction| transaction.total_size() as u64)
        .max()
        .unwrap();
    let (solutions, _queue) = mpsc::channel(1);
    for (max_tx_size, fits) in [(largest, true), (largest - 1, false)] {
        let mut session = announced_session(&fixture);
        send_limits(
            &mut session,
            TemplateLimits {
                max_tx_size,
                ..limits_for(1, 2_000_000)
            },
        )
        .unwrap();
        let built = provided_block_template(
            pushed_template(&mut session, &fixture),
            u64::from(fixture.height),
            2_000_000,
            fixture.curtime,
            solutions.clone(),
        );
        assert_eq!(built.is_ok(), fits, "{built:?}");
        if let Err(refused) = built {
            assert!(refused.message.contains("transaction limit"), "{refused:?}");
        }
    }
}

/// A `TemplateLimits` with a zero bound ends the connection; each bound at 1
/// passes that check.
#[test]
fn template_limits_with_a_zero_bound_end_the_connection() {
    let fixture: BlockTemplate = serde_json::from_str(CHIPNET_TEMPLATE).unwrap();
    let valid = limits_for(1, 2_000_000);
    let zeros = [
        TemplateLimits {
            block_size_limit: 0,
            ..valid
        },
        TemplateLimits {
            max_tx_size: 0,
            ..valid
        },
        TemplateLimits {
            max_coinbase_size: 0,
            ..valid
        },
        TemplateLimits {
            min_tx_size: 0,
            ..valid
        },
    ];
    for zero in zeros {
        let refused = send_limits(&mut announced_session(&fixture), zero).unwrap_err();
        assert!(refused.contains("zero bound"), "{refused}");
    }
    let smallest = TemplateLimits {
        template_id: 1,
        block_size_limit: 1,
        max_tx_size: 1,
        max_coinbase_size: 1,
        min_tx_size: 1,
    };
    send_limits(&mut announced_session(&fixture), smallest).unwrap();
}

/// The bounds of a `TemplateLimits` must agree: neither the largest
/// transaction nor the largest coinbase above the block size limit, and the
/// smallest transaction above neither. Each at its bound passes and one
/// past it ends the connection.
#[test]
fn template_limits_whose_bounds_disagree_end_the_connection() {
    let fixture: BlockTemplate = serde_json::from_str(CHIPNET_TEMPLATE).unwrap();
    let block = 2_000_000;
    let base = TemplateLimits {
        template_id: 1,
        block_size_limit: block,
        max_tx_size: 1_000,
        max_coinbase_size: 1_000,
        min_tx_size: 65,
    };
    let cases = [
        (
            TemplateLimits {
                max_tx_size: block,
                ..base
            },
            TemplateLimits {
                max_tx_size: block + 1,
                ..base
            },
        ),
        (
            TemplateLimits {
                max_coinbase_size: block,
                ..base
            },
            TemplateLimits {
                max_coinbase_size: block + 1,
                ..base
            },
        ),
        (
            TemplateLimits {
                max_coinbase_size: 2_000,
                min_tx_size: 1_000,
                ..base
            },
            TemplateLimits {
                max_coinbase_size: 2_000,
                min_tx_size: 1_001,
                ..base
            },
        ),
        (
            TemplateLimits {
                max_tx_size: 2_000,
                min_tx_size: 1_000,
                ..base
            },
            TemplateLimits {
                max_tx_size: 2_000,
                min_tx_size: 1_001,
                ..base
            },
        ),
    ];
    for (at_bound, past_bound) in cases {
        send_limits(&mut announced_session(&fixture), at_bound).unwrap();
        assert!(send_limits(&mut announced_session(&fixture), past_bound).is_err());
    }
}

/// A `TemplateLimits` must name the latest `NewTemplate`: one for an earlier
/// template ends the connection.
#[test]
fn template_limits_for_a_template_other_than_the_latest_end_the_connection() {
    let fixture: BlockTemplate = serde_json::from_str(CHIPNET_TEMPLATE).unwrap();
    let mut session = announced_session(&fixture);
    session
        .on_message(
            MESSAGE_TYPE_NEW_TEMPLATE,
            &mut to_bytes(test_tdp_new_template(2, false, &fixture)).unwrap(),
        )
        .unwrap();
    let refused = send_limits(&mut session, limits_for(1, 2_000_000)).unwrap_err();
    assert!(refused.contains("not the latest announced"), "{refused}");
    send_limits(&mut session, limits_for(2, 2_000_000)).unwrap();
    let mut unannounced = announced_session(&fixture);
    assert!(send_limits(&mut unannounced, limits_for(3, 2_000_000)).is_err());
}

/// A `TemplateLimits` after its template's pages started ends the
/// connection.
#[test]
fn template_limits_after_the_push_started_end_the_connection() {
    let fixture: BlockTemplate = serde_json::from_str(CHIPNET_TEMPLATE).unwrap();
    let transactions = fixture.decode_transactions().unwrap();
    let mut session = announced_session(&fixture);
    session
        .on_large_templates(
            REQUEST_TRANSACTION_DATA_TRANSACTIONS,
            &mut to_bytes(test_tdp_transactions_page(1, &transactions[..1])).unwrap(),
        )
        .unwrap();
    let refused = send_limits(&mut session, limits_for(1, 2_000_000)).unwrap_err();
    assert!(
        refused.contains("after its transactions started"),
        "{refused}"
    );
}

/// `TemplateLimits` is a fixed 36-byte payload: 35 or 37 bytes end the
/// connection.
#[test]
fn a_template_limits_payload_of_other_than_36_bytes_ends_the_connection() {
    let fixture: BlockTemplate = serde_json::from_str(CHIPNET_TEMPLATE).unwrap();
    let payload = to_bytes(limits_for(1, 2_000_000)).unwrap();
    assert_eq!(payload.len(), TEMPLATE_LIMITS_SIZE);
    let mut short = payload[..TEMPLATE_LIMITS_SIZE - 1].to_vec();
    assert!(
        announced_session(&fixture)
            .on_large_templates(TEMPLATE_LIMITS, &mut short)
            .is_err()
    );
    let mut long = payload.clone();
    long.push(0);
    assert!(
        announced_session(&fixture)
            .on_large_templates(TEMPLATE_LIMITS, &mut long)
            .is_err()
    );
    let mut exact = payload;
    announced_session(&fixture)
        .on_large_templates(TEMPLATE_LIMITS, &mut exact)
        .unwrap();
}

/// A page must carry at least one transaction: an empty one ends the
/// connection, and a page of one is taken.
#[test]
fn an_empty_transaction_page_ends_the_connection() {
    let fixture: BlockTemplate = serde_json::from_str(CHIPNET_TEMPLATE).unwrap();
    let transactions = fixture.decode_transactions().unwrap();
    let mut session = announced_session(&fixture);
    let refused = session
        .on_large_templates(
            REQUEST_TRANSACTION_DATA_TRANSACTIONS,
            &mut to_bytes(test_tdp_transactions_page(1, &[])).unwrap(),
        )
        .unwrap_err();
    assert!(refused.contains("empty transaction page"), "{refused}");
    session
        .on_large_templates(
            REQUEST_TRANSACTION_DATA_TRANSACTIONS,
            &mut to_bytes(test_tdp_transactions_page(1, &transactions[..1])).unwrap(),
        )
        .unwrap();
}

/// A full push of more than 65,535 transactions, past what one standard
/// `RequestTransactionData.Success` carries: a page of 65,535, then the rest
/// in the core Success. Nothing is asked for, and the list is rebuilt in
/// order.
#[test]
fn a_full_push_of_more_than_65_535_transactions_rebuilds_the_template() {
    let fixture: BlockTemplate = serde_json::from_str(REGTEST_TEMPLATE).unwrap();
    let model = Transaction::try_from(&bch_template_transaction(0)).unwrap();
    let count = MAX_IDS_PER_MESSAGE + 4_465;
    let mut transactions = (0..count as u32)
        .map(|index| {
            let mut transaction = model.clone();
            transaction.input[0].previous_output.vout = index;
            transaction
        })
        .collect::<Vec<_>>();
    sort_ctor(&mut transactions);
    let large = test_template_with_transactions(&fixture, &transactions);
    let mut session = ProviderSession::with_large_templates();
    let announced = session
        .on_message(
            MESSAGE_TYPE_NEW_TEMPLATE,
            &mut to_bytes(test_tdp_new_template(1, true, &large)).unwrap(),
        )
        .unwrap();
    assert!(announced.is_empty());
    session
        .on_message(
            MESSAGE_TYPE_SET_NEW_PREV_HASH,
            &mut to_bytes(test_tdp_set_new_prev_hash(1, &large)).unwrap(),
        )
        .unwrap();
    session
        .on_large_templates(
            REQUEST_TRANSACTION_DATA_TRANSACTIONS,
            &mut to_bytes(test_tdp_transactions_page(
                1,
                &transactions[..MAX_IDS_PER_MESSAGE],
            ))
            .unwrap(),
        )
        .unwrap();
    let rest = test_template_with_transactions(&fixture, &transactions[MAX_IDS_PER_MESSAGE..]);
    let mut actions = session
        .on_message(
            MESSAGE_TYPE_REQUEST_TRANSACTION_DATA_SUCCESS,
            &mut to_bytes(test_tdp_transaction_data(1, &rest)).unwrap(),
        )
        .unwrap();
    let Some(SessionAction::Ready(ready)) = actions.pop() else {
        panic!("template was not ready");
    };
    let pushed = ready.announced.transactions.unwrap();
    assert_eq!(pushed.len(), count);
    assert!(pushed.iter().map(Arc::as_ref).eq(transactions.iter()));
}

/// A delta on the same tip: a `Kept` bitmap over the base, then the added
/// transactions, in any order. The kept and the added ones in CTOR give the
/// template's merkle path, and the template is ready.
#[test]
fn a_delta_on_the_same_tip_rebuilds_the_template_from_the_base() {
    let fixture: BlockTemplate = serde_json::from_str(CHIPNET_TEMPLATE).unwrap();
    let base = fixture.decode_transactions().unwrap();
    let mut session = ProviderSession::with_large_templates();
    session
        .on_message(
            MESSAGE_TYPE_NEW_TEMPLATE,
            &mut to_bytes(test_tdp_new_template(1, true, &fixture)).unwrap(),
        )
        .unwrap();
    session
        .on_message(
            MESSAGE_TYPE_SET_NEW_PREV_HASH,
            &mut to_bytes(test_tdp_set_new_prev_hash(1, &fixture)).unwrap(),
        )
        .unwrap();
    session
        .on_message(
            MESSAGE_TYPE_REQUEST_TRANSACTION_DATA_SUCCESS,
            &mut to_bytes(test_tdp_transaction_data(1, &fixture)).unwrap(),
        )
        .unwrap();
    // Template 2 drops the base's first and eighth transactions and adds two.
    let added = [
        Transaction::try_from(&bch_template_transaction(2)).unwrap(),
        Transaction::try_from(&bch_template_transaction(1)).unwrap(),
    ];
    let mut expected = base[1..7]
        .iter()
        .chain(&base[8..])
        .chain(&added)
        .cloned()
        .collect::<Vec<_>>();
    sort_ctor(&mut expected);
    let delta = test_template_with_transactions(&fixture, &expected);
    let announced = session
        .on_message(
            MESSAGE_TYPE_NEW_TEMPLATE,
            &mut to_bytes(test_tdp_new_template(2, false, &delta)).unwrap(),
        )
        .unwrap();
    assert!(announced.is_empty());
    // 65 base transactions take 9 bytes, the last one using one bit.
    let kept = [0b0111_1110, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01];
    session
        .on_large_templates(
            REQUEST_TRANSACTION_DATA_KEPT,
            &mut to_bytes(RequestTransactionDataKept {
                template_id: 2,
                base_template_id: 1,
                kept: B016M::new(&kept).unwrap(),
            })
            .unwrap(),
        )
        .unwrap();
    let mut actions = session
        .on_message(
            MESSAGE_TYPE_REQUEST_TRANSACTION_DATA_SUCCESS,
            &mut to_bytes(test_tdp_transaction_data(
                2,
                &test_template_with_transactions(&fixture, &added),
            ))
            .unwrap(),
        )
        .unwrap();
    let Some(SessionAction::Ready(ready)) = actions.pop() else {
        panic!("the delta was not ready");
    };
    assert_eq!(ready.announced.template_id, 2);
    assert_eq!(
        ready.announced.transactions,
        Some(expected.into_iter().map(Arc::new).collect::<Vec<_>>())
    );
}

/// A delta on a new tip builds on the last template whose transactions
/// arrived complete, whatever its parent, and a delta's own list is the base
/// of the next one.
#[test]
fn a_delta_on_a_new_tip_builds_on_the_last_complete_template() {
    let fixture: BlockTemplate = serde_json::from_str(CHIPNET_TEMPLATE).unwrap();
    let base = fixture.decode_transactions().unwrap();
    let mut next_tip = fixture.clone();
    next_tip.previousblockhash = BlockHash::from_byte_array([7; 32]).to_string();
    let mut session = ProviderSession::with_large_templates();
    session
        .on_message(
            MESSAGE_TYPE_NEW_TEMPLATE,
            &mut to_bytes(test_tdp_new_template(1, true, &fixture)).unwrap(),
        )
        .unwrap();
    session
        .on_message(
            MESSAGE_TYPE_SET_NEW_PREV_HASH,
            &mut to_bytes(test_tdp_set_new_prev_hash(1, &fixture)).unwrap(),
        )
        .unwrap();
    session
        .on_message(
            MESSAGE_TYPE_REQUEST_TRANSACTION_DATA_SUCCESS,
            &mut to_bytes(test_tdp_transaction_data(1, &fixture)).unwrap(),
        )
        .unwrap();
    // On the new tip, template 2 keeps the base's last 33 transactions and
    // adds one.
    let added = Transaction::try_from(&bch_template_transaction(1)).unwrap();
    let mut second = base[32..]
        .iter()
        .chain([&added])
        .cloned()
        .collect::<Vec<_>>();
    sort_ctor(&mut second);
    let delta = test_template_with_transactions(&next_tip, &second);
    session
        .on_message(
            MESSAGE_TYPE_NEW_TEMPLATE,
            &mut to_bytes(test_tdp_new_template(2, true, &delta)).unwrap(),
        )
        .unwrap();
    session
        .on_message(
            MESSAGE_TYPE_SET_NEW_PREV_HASH,
            &mut to_bytes(test_tdp_set_new_prev_hash(2, &delta)).unwrap(),
        )
        .unwrap();
    let kept = [0, 0, 0, 0, 0xff, 0xff, 0xff, 0xff, 0x01];
    session
        .on_large_templates(
            REQUEST_TRANSACTION_DATA_KEPT,
            &mut to_bytes(RequestTransactionDataKept {
                template_id: 2,
                base_template_id: 1,
                kept: B016M::new(&kept).unwrap(),
            })
            .unwrap(),
        )
        .unwrap();
    let mut actions = session
        .on_message(
            MESSAGE_TYPE_REQUEST_TRANSACTION_DATA_SUCCESS,
            &mut to_bytes(test_tdp_transaction_data(
                2,
                &test_template_with_transactions(&next_tip, &[added]),
            ))
            .unwrap(),
        )
        .unwrap();
    let Some(SessionAction::Ready(ready)) = actions.pop() else {
        panic!("the delta on the new tip was not ready");
    };
    assert_eq!(ready.tip.prev_hash, BlockHash::from_byte_array([7; 32]));
    assert_eq!(
        ready.announced.transactions,
        Some(second.iter().cloned().map(Arc::new).collect::<Vec<_>>())
    );
    // Template 3 drops template 2's first transaction and adds none. Its 34
    // transactions take 5 bytes, the last one using two bits.
    let third = second[1..].to_vec();
    session
        .on_message(
            MESSAGE_TYPE_NEW_TEMPLATE,
            &mut to_bytes(test_tdp_new_template(
                3,
                false,
                &test_template_with_transactions(&next_tip, &third),
            ))
            .unwrap(),
        )
        .unwrap();
    let kept = [0xfe, 0xff, 0xff, 0xff, 0x03];
    session
        .on_large_templates(
            REQUEST_TRANSACTION_DATA_KEPT,
            &mut to_bytes(RequestTransactionDataKept {
                template_id: 3,
                base_template_id: 2,
                kept: B016M::new(&kept).unwrap(),
            })
            .unwrap(),
        )
        .unwrap();
    let mut actions = session
        .on_message(
            MESSAGE_TYPE_REQUEST_TRANSACTION_DATA_SUCCESS,
            &mut to_bytes(test_tdp_transaction_data(
                3,
                &test_template_with_transactions(&next_tip, &[]),
            ))
            .unwrap(),
        )
        .unwrap();
    let Some(SessionAction::Ready(ready)) = actions.pop() else {
        panic!("the delta on the delta was not ready");
    };
    assert_eq!(
        ready.announced.transactions,
        Some(third.into_iter().map(Arc::new).collect::<Vec<_>>())
    );
}

/// A `Kept` bitmap that keeps a transaction the template dropped gives a
/// list without the template's merkle path: the push fails, which ends the
/// connection.
#[test]
fn a_delta_with_a_wrong_kept_bitmap_fails_verification() {
    let fixture: BlockTemplate = serde_json::from_str(CHIPNET_TEMPLATE).unwrap();
    let base = fixture.decode_transactions().unwrap();
    let mut session = ProviderSession::with_large_templates();
    session
        .on_message(
            MESSAGE_TYPE_NEW_TEMPLATE,
            &mut to_bytes(test_tdp_new_template(1, true, &fixture)).unwrap(),
        )
        .unwrap();
    session
        .on_message(
            MESSAGE_TYPE_SET_NEW_PREV_HASH,
            &mut to_bytes(test_tdp_set_new_prev_hash(1, &fixture)).unwrap(),
        )
        .unwrap();
    session
        .on_message(
            MESSAGE_TYPE_REQUEST_TRANSACTION_DATA_SUCCESS,
            &mut to_bytes(test_tdp_transaction_data(1, &fixture)).unwrap(),
        )
        .unwrap();
    // Template 2 drops the base's first transaction, but the bitmap keeps
    // every one.
    let delta = test_template_with_transactions(&fixture, &base[1..]);
    session
        .on_message(
            MESSAGE_TYPE_NEW_TEMPLATE,
            &mut to_bytes(test_tdp_new_template(2, false, &delta)).unwrap(),
        )
        .unwrap();
    let kept = [0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01];
    session
        .on_large_templates(
            REQUEST_TRANSACTION_DATA_KEPT,
            &mut to_bytes(RequestTransactionDataKept {
                template_id: 2,
                base_template_id: 1,
                kept: B016M::new(&kept).unwrap(),
            })
            .unwrap(),
        )
        .unwrap();
    let refused = session
        .on_message(
            MESSAGE_TYPE_REQUEST_TRANSACTION_DATA_SUCCESS,
            &mut to_bytes(test_tdp_transaction_data(
                2,
                &test_template_with_transactions(&fixture, &[]),
            ))
            .unwrap(),
        )
        .unwrap_err();
    assert!(refused.contains("merkle path"), "{refused}");
}

/// Added transactions other than the template's give a list without its
/// merkle path: the push fails, which ends the connection.
#[test]
fn a_delta_with_wrong_added_transactions_fails_verification() {
    let fixture: BlockTemplate = serde_json::from_str(CHIPNET_TEMPLATE).unwrap();
    let base = fixture.decode_transactions().unwrap();
    let mut session = ProviderSession::with_large_templates();
    session
        .on_message(
            MESSAGE_TYPE_NEW_TEMPLATE,
            &mut to_bytes(test_tdp_new_template(1, true, &fixture)).unwrap(),
        )
        .unwrap();
    session
        .on_message(
            MESSAGE_TYPE_SET_NEW_PREV_HASH,
            &mut to_bytes(test_tdp_set_new_prev_hash(1, &fixture)).unwrap(),
        )
        .unwrap();
    session
        .on_message(
            MESSAGE_TYPE_REQUEST_TRANSACTION_DATA_SUCCESS,
            &mut to_bytes(test_tdp_transaction_data(1, &fixture)).unwrap(),
        )
        .unwrap();
    // Template 2 keeps every base transaction and adds one; the push adds
    // another.
    let added = Transaction::try_from(&bch_template_transaction(1)).unwrap();
    let mut expected = base.iter().chain([&added]).cloned().collect::<Vec<_>>();
    sort_ctor(&mut expected);
    let delta = test_template_with_transactions(&fixture, &expected);
    session
        .on_message(
            MESSAGE_TYPE_NEW_TEMPLATE,
            &mut to_bytes(test_tdp_new_template(2, false, &delta)).unwrap(),
        )
        .unwrap();
    let kept = [0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01];
    session
        .on_large_templates(
            REQUEST_TRANSACTION_DATA_KEPT,
            &mut to_bytes(RequestTransactionDataKept {
                template_id: 2,
                base_template_id: 1,
                kept: B016M::new(&kept).unwrap(),
            })
            .unwrap(),
        )
        .unwrap();
    let other = Transaction::try_from(&bch_template_transaction(2)).unwrap();
    let refused = session
        .on_message(
            MESSAGE_TYPE_REQUEST_TRANSACTION_DATA_SUCCESS,
            &mut to_bytes(test_tdp_transaction_data(
                2,
                &test_template_with_transactions(&fixture, &[other]),
            ))
            .unwrap(),
        )
        .unwrap_err();
    assert!(refused.contains("merkle path"), "{refused}");
}

/// A `Kept` bitmap holds one bit per base transaction, rounded up to whole
/// bytes, with the unused bits clear. Any other ends the connection.
#[test]
fn a_kept_bitmap_that_does_not_fit_the_base_breaks_the_connection() {
    let fixture: BlockTemplate = serde_json::from_str(CHIPNET_TEMPLATE).unwrap();
    let mut session = ProviderSession::with_large_templates();
    session
        .on_message(
            MESSAGE_TYPE_NEW_TEMPLATE,
            &mut to_bytes(test_tdp_new_template(1, true, &fixture)).unwrap(),
        )
        .unwrap();
    session
        .on_message(
            MESSAGE_TYPE_SET_NEW_PREV_HASH,
            &mut to_bytes(test_tdp_set_new_prev_hash(1, &fixture)).unwrap(),
        )
        .unwrap();
    session
        .on_message(
            MESSAGE_TYPE_REQUEST_TRANSACTION_DATA_SUCCESS,
            &mut to_bytes(test_tdp_transaction_data(1, &fixture)).unwrap(),
        )
        .unwrap();
    session
        .on_message(
            MESSAGE_TYPE_NEW_TEMPLATE,
            &mut to_bytes(test_tdp_new_template(2, false, &fixture)).unwrap(),
        )
        .unwrap();
    // 65 base transactions need 9 bytes.
    let short = session
        .on_large_templates(
            REQUEST_TRANSACTION_DATA_KEPT,
            &mut to_bytes(RequestTransactionDataKept {
                template_id: 2,
                base_template_id: 1,
                kept: B016M::new(&[0xff; 8]).unwrap(),
            })
            .unwrap(),
        )
        .unwrap_err();
    assert!(short.contains("kept bitmap of 8 bytes"), "{short}");
    // The ninth byte may use only its lowest bit.
    let past = session
        .on_large_templates(
            REQUEST_TRANSACTION_DATA_KEPT,
            &mut to_bytes(RequestTransactionDataKept {
                template_id: 2,
                base_template_id: 1,
                kept: B016M::new(&[0xff; 9]).unwrap(),
            })
            .unwrap(),
        )
        .unwrap_err();
    assert!(past.contains("past the base"), "{past}");
}

/// A `NewTemplate` before the previous template's Success means the
/// provider gave that push up. Its partial transactions are dropped, and
/// the next push, in full, rebuilds the next template alone.
#[test]
fn a_new_template_before_the_success_drops_the_partial_push() {
    let fixture: BlockTemplate = serde_json::from_str(CHIPNET_TEMPLATE).unwrap();
    let base = fixture.decode_transactions().unwrap();
    let mut session = ProviderSession::with_large_templates();
    session
        .on_message(
            MESSAGE_TYPE_NEW_TEMPLATE,
            &mut to_bytes(test_tdp_new_template(1, true, &fixture)).unwrap(),
        )
        .unwrap();
    session
        .on_message(
            MESSAGE_TYPE_SET_NEW_PREV_HASH,
            &mut to_bytes(test_tdp_set_new_prev_hash(1, &fixture)).unwrap(),
        )
        .unwrap();
    session
        .on_message(
            MESSAGE_TYPE_REQUEST_TRANSACTION_DATA_SUCCESS,
            &mut to_bytes(test_tdp_transaction_data(1, &fixture)).unwrap(),
        )
        .unwrap();
    // Template 2's delta stops after its first page.
    let added = [
        Transaction::try_from(&bch_template_transaction(1)).unwrap(),
        Transaction::try_from(&bch_template_transaction(2)).unwrap(),
    ];
    let mut second = base.iter().chain(&added).cloned().collect::<Vec<_>>();
    sort_ctor(&mut second);
    session
        .on_message(
            MESSAGE_TYPE_NEW_TEMPLATE,
            &mut to_bytes(test_tdp_new_template(
                2,
                false,
                &test_template_with_transactions(&fixture, &second),
            ))
            .unwrap(),
        )
        .unwrap();
    let kept = [0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01];
    session
        .on_large_templates(
            REQUEST_TRANSACTION_DATA_KEPT,
            &mut to_bytes(RequestTransactionDataKept {
                template_id: 2,
                base_template_id: 1,
                kept: B016M::new(&kept).unwrap(),
            })
            .unwrap(),
        )
        .unwrap();
    session
        .on_large_templates(
            REQUEST_TRANSACTION_DATA_TRANSACTIONS,
            &mut to_bytes(test_tdp_transactions_page(2, &added[..1])).unwrap(),
        )
        .unwrap();
    // Template 3 comes in full: a page, then the Success.
    let third = base[..40].to_vec();
    let announced = session
        .on_message(
            MESSAGE_TYPE_NEW_TEMPLATE,
            &mut to_bytes(test_tdp_new_template(
                3,
                false,
                &test_template_with_transactions(&fixture, &third),
            ))
            .unwrap(),
        )
        .unwrap();
    assert!(announced.is_empty());
    session
        .on_large_templates(
            REQUEST_TRANSACTION_DATA_TRANSACTIONS,
            &mut to_bytes(test_tdp_transactions_page(3, &third[..10])).unwrap(),
        )
        .unwrap();
    let actions = session
        .on_message(
            MESSAGE_TYPE_REQUEST_TRANSACTION_DATA_SUCCESS,
            &mut to_bytes(test_tdp_transaction_data(
                3,
                &test_template_with_transactions(&fixture, &third[10..]),
            ))
            .unwrap(),
        )
        .unwrap();
    let [SessionAction::Ready(ready)] = actions.as_slice() else {
        panic!("template 3 alone was not ready");
    };
    assert_eq!(ready.announced.template_id, 3);
    assert_eq!(
        ready.announced.transactions,
        Some(third.into_iter().map(Arc::new).collect::<Vec<_>>())
    );
}

/// After a push is given up the next one is full: a `Kept` then has no
/// base, which ends the connection.
#[test]
fn a_delta_after_a_dropped_push_breaks_the_connection() {
    let fixture: BlockTemplate = serde_json::from_str(CHIPNET_TEMPLATE).unwrap();
    let base = fixture.decode_transactions().unwrap();
    let mut session = ProviderSession::with_large_templates();
    session
        .on_message(
            MESSAGE_TYPE_NEW_TEMPLATE,
            &mut to_bytes(test_tdp_new_template(1, true, &fixture)).unwrap(),
        )
        .unwrap();
    session
        .on_message(
            MESSAGE_TYPE_SET_NEW_PREV_HASH,
            &mut to_bytes(test_tdp_set_new_prev_hash(1, &fixture)).unwrap(),
        )
        .unwrap();
    session
        .on_message(
            MESSAGE_TYPE_REQUEST_TRANSACTION_DATA_SUCCESS,
            &mut to_bytes(test_tdp_transaction_data(1, &fixture)).unwrap(),
        )
        .unwrap();
    session
        .on_message(
            MESSAGE_TYPE_NEW_TEMPLATE,
            &mut to_bytes(test_tdp_new_template(2, false, &fixture)).unwrap(),
        )
        .unwrap();
    session
        .on_large_templates(
            REQUEST_TRANSACTION_DATA_TRANSACTIONS,
            &mut to_bytes(test_tdp_transactions_page(2, &base[..10])).unwrap(),
        )
        .unwrap();
    session
        .on_message(
            MESSAGE_TYPE_NEW_TEMPLATE,
            &mut to_bytes(test_tdp_new_template(3, false, &fixture)).unwrap(),
        )
        .unwrap();
    let kept = [0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01];
    let refused = session
        .on_large_templates(
            REQUEST_TRANSACTION_DATA_KEPT,
            &mut to_bytes(RequestTransactionDataKept {
                template_id: 3,
                base_template_id: 1,
                kept: B016M::new(&kept).unwrap(),
            })
            .unwrap(),
        )
        .unwrap_err();
    assert!(refused.contains("not the base"), "{refused}");
}

#[cfg(not(feature = "sim"))]
#[tokio::test]
async fn a_block_on_a_provided_template_goes_to_its_provider_and_not_over_rpc() {
    let rpc = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_partial_json(
            serde_json::json!({"method": "submitblock"}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "result": null,
            "error": null,
            "id": 0,
        })))
        .expect(0)
        .mount(&rpc)
        .await;
    let (ctx, _emissions, _dirs) = test_bch_stratum_context(&rpc.uri()).await;
    let (solutions, mut queue) = mpsc::channel(1);
    let mut template: BlockTemplate = serde_json::from_str(REGTEST_TEMPLATE).unwrap();
    template.provided = Some(ProvidedTemplate {
        template_id: 12,
        height: 102,
        solutions,
        bounds: None,
    });
    let job = JobDetails {
        block_available: true,
        blocktemplate: Arc::new(template),
        coinbase1: String::new(),
        coinbase2: String::new(),
        generation_timestamp: 0,
        share_commitment: None,
        coinbase_nsecs: 0,
        template_merkle_branches: Vec::new(),
        share_transactions: Arc::from([]),
        merge_tokens: None,
        payout_tree: None,
        weak_shares: Arc::from([]),
        weak_target: None,
    };
    let header = Header {
        version: Version::from_consensus(0x2000_0000),
        prev_blockhash: BlockHash::all_zeros(),
        merkle_root: TxMerkleNode::all_zeros(),
        time: 1,
        bits: CompactTarget::from_consensus(0x207f_ffff),
        nonce: 5,
    };
    submit_found_block(&ctx, header, test_coinbase_transaction(1), &job)
        .await
        .unwrap();
    let solution = queue.try_recv().unwrap();
    assert_eq!(solution.template_id, 12);
    assert_eq!(solution.block.header, header);
}

#[cfg(not(feature = "sim"))]
#[tokio::test]
async fn a_block_whose_provider_connection_is_gone_goes_over_rpc() {
    let rpc = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_partial_json(
            serde_json::json!({"method": "submitblock"}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "result": null,
            "error": null,
            "id": 0,
        })))
        .expect(1)
        .mount(&rpc)
        .await;
    let (ctx, _emissions, _dirs) = test_bch_stratum_context(&rpc.uri()).await;
    let (solutions, queue) = mpsc::channel(1);
    drop(queue);
    let mut template: BlockTemplate = serde_json::from_str(REGTEST_TEMPLATE).unwrap();
    template.provided = Some(ProvidedTemplate {
        template_id: 12,
        height: 102,
        solutions,
        bounds: None,
    });
    let job = JobDetails {
        block_available: true,
        blocktemplate: Arc::new(template),
        coinbase1: String::new(),
        coinbase2: String::new(),
        generation_timestamp: 0,
        share_commitment: None,
        coinbase_nsecs: 0,
        template_merkle_branches: Vec::new(),
        share_transactions: Arc::from([]),
        merge_tokens: None,
        payout_tree: None,
        weak_shares: Arc::from([]),
        weak_target: None,
    };
    let header = Header {
        version: Version::from_consensus(0x2000_0000),
        prev_blockhash: BlockHash::all_zeros(),
        merkle_root: TxMerkleNode::all_zeros(),
        time: 1,
        bits: CompactTarget::from_consensus(0x207f_ffff),
        nonce: 5,
    };
    submit_found_block(&ctx, header, test_coinbase_transaction(1), &job)
        .await
        .unwrap();
}

/// A provided template switched past its minimum-difficulty mark carries
/// the limit's nBits, which `SubmitSolution` cannot carry: the provider
/// would rebuild the block with ASERT's. A block on it goes to the node
/// over RPC, and nothing goes back to the provider.
#[cfg(not(feature = "sim"))]
#[tokio::test]
async fn a_block_on_a_provided_template_switched_past_its_mark_goes_over_rpc() {
    let rpc = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_partial_json(
            serde_json::json!({"method": "submitblock"}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "result": null,
            "error": null,
            "id": 0,
        })))
        .expect(1)
        .mount(&rpc)
        .await;
    let (ctx, _emissions, _dirs) = test_bch_stratum_context(&rpc.uri()).await;
    let (solutions, mut queue) = mpsc::channel(1);
    let mut template: BlockTemplate = serde_json::from_str(REGTEST_TEMPLATE).unwrap();
    template.provided = Some(ProvidedTemplate {
        template_id: 12,
        height: 102,
        solutions,
        bounds: None,
    });
    let mark = template.curtime;
    template.bound_by_min_difficulty_mark(MinDifficultyMark::Until(mark));
    let switched = template
        .past_min_difficulty_mark(CompactTarget::from_consensus(BCH_POW_LIMIT_BITS))
        .unwrap();
    assert!(switched.provided.is_none());
    let job = JobDetails {
        block_available: true,
        blocktemplate: Arc::new(switched),
        coinbase1: String::new(),
        coinbase2: String::new(),
        generation_timestamp: 0,
        share_commitment: None,
        coinbase_nsecs: 0,
        template_merkle_branches: Vec::new(),
        share_transactions: Arc::from([]),
        merge_tokens: None,
        payout_tree: None,
        weak_shares: Arc::from([]),
        weak_target: None,
    };
    let header = Header {
        version: Version::from_consensus(0x2000_0000),
        prev_blockhash: BlockHash::all_zeros(),
        merkle_root: TxMerkleNode::all_zeros(),
        time: mark + 1,
        bits: CompactTarget::from_consensus(BCH_POW_LIMIT_BITS),
        nonce: 5,
    };
    submit_found_block(&ctx, header, test_coinbase_transaction(1), &job)
        .await
        .unwrap();
    assert!(queue.try_recv().is_err(), "nothing goes to the provider");
}

#[cfg(not(feature = "sim"))]
#[tokio::test]
async fn an_extended_channel_block_on_a_provided_template_returns_as_submit_solution() {
    let fixture: BlockTemplate = serde_json::from_str(REGTEST_TEMPLATE).unwrap();
    let rpc = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_partial_json(
            serde_json::json!({"method": "getblockheader"}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "result": {"height": fixture.height - 1},
            "error": null,
            "id": 0,
        })))
        .mount(&rpc)
        .await;
    Mock::given(method("POST"))
        .and(body_partial_json(
            serde_json::json!({"method": "submitblock"}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "result": null,
            "error": null,
            "id": 0,
        })))
        .expect(0)
        .mount(&rpc)
        .await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let provider = TemplateProvider {
        address: listener.local_addr().unwrap().to_string(),
        authority_public_key: None,
        network: BitcoinCashNetwork::Regtest,
        proxy: None,
    };
    let (notify_tx, mut notify_rx) = mpsc::channel(4);
    start_template_provider(
        provider,
        BitcoinRpcConfig {
            url: rpc.uri(),
            username: "user".to_string(),
            password: "pass".to_string(),
        },
        notify_tx,
        true,
    )
    .await
    .unwrap();
    let mut server = TestSv2Server::accept(&listener, None).await;
    server.receive(MESSAGE_TYPE_SETUP_CONNECTION).await;
    server
        .send_message(
            MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS,
            SetupConnectionSuccess {
                used_version: 2,
                flags: 0,
            },
        )
        .await;
    server.answer_extensions(&[]).await;
    server
        .receive(MESSAGE_TYPE_COINBASE_OUTPUT_CONSTRAINTS)
        .await;
    server
        .send_message(
            MESSAGE_TYPE_NEW_TEMPLATE,
            test_tdp_new_template(21, true, &fixture),
        )
        .await;
    server
        .send_message(
            MESSAGE_TYPE_SET_NEW_PREV_HASH,
            test_tdp_set_new_prev_hash(21, &fixture),
        )
        .await;
    let Some(NotifyCmd::SendToAll { template }) = timeout(Duration::from_secs(5), notify_rx.recv())
        .await
        .unwrap()
    else {
        panic!("expected a template for the notifier");
    };
    let prepared = test_bch_prepared_for_template(template.as_ref().clone());
    let (ctx, mut emissions, _dirs) = test_bch_stratum_context(&rpc.uri()).await;
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let payout = bitcoin::Address::p2pkh(
        bitcoin::PubkeyHash::from_byte_array([0x22; 20]),
        bitcoin::Network::Regtest,
    );
    let identity = encode_payout_address(&payout, BchShareNetwork::Regtest).unwrap();
    let mut open = to_bytes(OpenExtendedMiningChannel {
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
            Some(Arc::clone(&prepared)),
        )
        .await
        .unwrap();
    let mut opened_messages =
        decode_plain_frames(&mut Decoder::new(), &mut Vec::new(), &opened.concat()).unwrap();
    let mut success_payload = opened_messages.remove(0).payload;
    let success = OpenExtendedMiningChannelSuccess::from_bytes(&mut success_payload).unwrap();
    let mut job_payload = opened_messages.remove(0).payload;
    let job = NewExtendedMiningJob::from_bytes(&mut job_payload).unwrap();
    let mut prev_hash_payload = opened_messages.remove(0).payload;
    let prev_hash = MiningSetNewPrevHash::from_bytes(&mut prev_hash_payload).unwrap();
    let extranonce = [0x11u8; 8];
    let mut coinbase_bytes = job.coinbase_tx_prefix.as_bytes().to_vec();
    coinbase_bytes.extend_from_slice(success.extranonce_prefix.as_bytes());
    coinbase_bytes.extend_from_slice(&extranonce);
    coinbase_bytes.extend_from_slice(job.coinbase_tx_suffix.as_bytes());
    let coinbase: Transaction = deserialize(&coinbase_bytes).unwrap();
    let unsolved = Header {
        version: Version::from_consensus(job.version as i32),
        prev_blockhash: BlockHash::from_byte_array(*prev_hash.prev_hash.as_array()),
        merkle_root: TxMerkleNode::from_byte_array(coinbase.compute_txid().to_byte_array()),
        time: prev_hash.ntime_start,
        bits: CompactTarget::from_consensus(prev_hash.nbits),
        nonce: 0,
    };
    // Regtest bits: about every second nonce meets the network target.
    let nonce = (0..u32::MAX)
        .find(|nonce| {
            let header = Header {
                nonce: *nonce,
                ..unsolved
            };
            Target::from_compact(header.bits).is_met_by(header.block_hash())
        })
        .unwrap();
    let mut submit = to_bytes(SubmitSharesExtended {
        channel_id: success.channel_id,
        sequence_number: 1,
        job_id: job.job_id,
        nonce,
        ntime: prev_hash.ntime_start,
        version: job.version,
        extranonce: B032::new(&extranonce).unwrap(),
    })
    .unwrap();
    channels
        .handle(MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED, &mut submit, None)
        .await
        .unwrap();
    let mut solution_payload = server.receive(MESSAGE_TYPE_SUBMIT_SOLUTION).await;
    let solution = SubmitSolution::from_bytes(&mut solution_payload).unwrap();
    assert_eq!(solution.template_id, 21);
    assert_eq!(solution.version, job.version);
    assert_eq!(solution.ntime, prev_hash.ntime_start);
    assert_eq!(solution.nonce, nonce);
    assert_eq!(solution.coinbase_tx.as_bytes(), coinbase_bytes.as_slice());
    assert_eq!(emissions.try_recv().unwrap().header.nonce, nonce);
}

#[test]
fn a_reconnect_asks_for_a_connection_to_the_named_provider() {
    let mut session = ProviderSession::default();
    let actions = session
        .on_message(
            MESSAGE_TYPE_RECONNECT,
            &mut to_bytes(Reconnect {
                new_host: "127.0.0.1".try_into().unwrap(),
                new_port: 8443,
            })
            .unwrap(),
        )
        .unwrap();
    assert_eq!(
        actions,
        vec![SessionAction::Reconnect {
            host: "127.0.0.1".to_string(),
            port: 8443,
        }]
    );
}

#[tokio::test]
async fn a_reconnect_moves_the_client_to_the_provider_it_names() {
    let rpc = MockServer::start().await;
    let first = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let second = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let provider = TemplateProvider {
        address: first.local_addr().unwrap().to_string(),
        authority_public_key: None,
        network: BitcoinCashNetwork::Regtest,
        proxy: None,
    };
    let (notify_tx, _notify_rx) = mpsc::channel(4);
    start_template_provider(
        provider,
        BitcoinRpcConfig {
            url: rpc.uri(),
            username: "user".to_string(),
            password: "pass".to_string(),
        },
        notify_tx,
        true,
    )
    .await
    .unwrap();
    let mut redirecting = TestSv2Server::accept(&first, None).await;
    redirecting.receive(MESSAGE_TYPE_SETUP_CONNECTION).await;
    redirecting
        .send_message(
            MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS,
            SetupConnectionSuccess {
                used_version: 2,
                flags: 0,
            },
        )
        .await;
    redirecting.answer_extensions(&[]).await;
    redirecting
        .receive(MESSAGE_TYPE_COINBASE_OUTPUT_CONSTRAINTS)
        .await;
    redirecting
        .send_message(
            MESSAGE_TYPE_RECONNECT,
            Reconnect {
                new_host: "".try_into().unwrap(),
                new_port: second.local_addr().unwrap().port(),
            },
        )
        .await;
    let mut redirected = TestSv2Server::accept(&second, None).await;
    let mut setup_payload = redirected.receive(MESSAGE_TYPE_SETUP_CONNECTION).await;
    let setup = SetupConnection::from_bytes(&mut setup_payload).unwrap();
    assert_eq!(setup.protocol, Protocol::TemplateDistributionProtocol);
    assert_eq!(setup.endpoint_port, second.local_addr().unwrap().port());
}

#[tokio::test]
async fn the_successor_of_a_block_this_node_found_is_published_without_a_parent_lookup() {
    let fixture: BlockTemplate = serde_json::from_str(REGTEST_TEMPLATE).unwrap();
    let rpc = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_partial_json(
            serde_json::json!({"method": "getblockheader"}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "result": {
                "height": fixture.height - 1,
                "ablastate": {"nextblocksizelimit": 40_000_000},
            },
            "error": null,
            "id": 0,
        })))
        .expect(1)
        .mount(&rpc)
        .await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let provider = TemplateProvider {
        address: listener.local_addr().unwrap().to_string(),
        authority_public_key: None,
        network: BitcoinCashNetwork::Regtest,
        proxy: None,
    };
    let (notify_tx, mut notify_rx) = mpsc::channel(4);
    start_template_provider(
        provider,
        BitcoinRpcConfig {
            url: rpc.uri(),
            username: "user".to_string(),
            password: "pass".to_string(),
        },
        notify_tx,
        true,
    )
    .await
    .unwrap();
    let mut server = TestSv2Server::accept(&listener, None).await;
    server.receive(MESSAGE_TYPE_SETUP_CONNECTION).await;
    server
        .send_message(
            MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS,
            SetupConnectionSuccess {
                used_version: 2,
                flags: 0,
            },
        )
        .await;
    server.answer_extensions(&[]).await;
    server
        .receive(MESSAGE_TYPE_COINBASE_OUTPUT_CONSTRAINTS)
        .await;
    server
        .send_message(
            MESSAGE_TYPE_NEW_TEMPLATE,
            test_tdp_new_template(1, true, &fixture),
        )
        .await;
    server
        .send_message(
            MESSAGE_TYPE_SET_NEW_PREV_HASH,
            test_tdp_set_new_prev_hash(1, &fixture),
        )
        .await;
    let Some(NotifyCmd::SendToAll { template }) = timeout(Duration::from_secs(5), notify_rx.recv())
        .await
        .unwrap()
    else {
        panic!("expected a template for the notifier");
    };
    // The node's limit, above regtest's 32 MB floor.
    assert_eq!(template.sizelimit, 40_000_000);
    let found = Block {
        header: Header {
            version: Version::from_consensus(fixture.version),
            prev_blockhash: BlockHash::from_str(&fixture.previousblockhash).unwrap(),
            merkle_root: TxMerkleNode::all_zeros(),
            time: fixture.curtime,
            bits: CompactTarget::from_unprefixed_hex(&fixture.bits).unwrap(),
            nonce: 3,
        },
        txdata: vec![test_coinbase_transaction(1)],
    };
    template
        .provided
        .as_ref()
        .unwrap()
        .submit(found.clone())
        .unwrap();
    server.receive(MESSAGE_TYPE_SUBMIT_SOLUTION).await;
    let mut constraints_payload = server
        .receive(MESSAGE_TYPE_COINBASE_OUTPUT_CONSTRAINTS)
        .await;
    let constraints = CoinbaseOutputConstraints::from_bytes(&mut constraints_payload).unwrap();
    assert_eq!(
        constraints.coinbase_output_max_additional_size,
        COINBASE_OUTPUT_RESERVE
    );
    let mut successor = fixture.clone();
    successor.previousblockhash = found.block_hash().to_string();
    successor.height = fixture.height + 1;
    server
        .send_message(
            MESSAGE_TYPE_NEW_TEMPLATE,
            test_tdp_new_template(2, true, &successor),
        )
        .await;
    server
        .send_message(
            MESSAGE_TYPE_SET_NEW_PREV_HASH,
            test_tdp_set_new_prev_hash(2, &successor),
        )
        .await;
    let Some(NotifyCmd::SendToAll { template }) = timeout(Duration::from_secs(5), notify_rx.recv())
        .await
        .unwrap()
    else {
        panic!("expected the successor template for the notifier");
    };
    assert_eq!(template.height, fixture.height + 1);
    assert_eq!(template.previousblockhash, found.block_hash().to_string());
    // Not asked about the found block, the node's last limit stands.
    assert_eq!(template.sizelimit, 40_000_000);
}

/// A provider that grants large templates pushes each template's
/// transactions: the node publishes the template without asking for them,
/// and the next message it sends is the block found on it.
#[tokio::test]
async fn a_provider_that_grants_large_templates_pushes_each_template() {
    let fixture: BlockTemplate = serde_json::from_str(CHIPNET_TEMPLATE).unwrap();
    let transactions = fixture.decode_transactions().unwrap();
    let rpc = parent_lookup_rpc(&fixture).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let provider = TemplateProvider {
        address: listener.local_addr().unwrap().to_string(),
        authority_public_key: None,
        network: BitcoinCashNetwork::Chipnet,
        proxy: None,
    };
    let (notify_tx, mut notify_rx) = mpsc::channel(4);
    start_template_provider(
        provider,
        BitcoinRpcConfig {
            url: rpc.uri(),
            username: "user".to_string(),
            password: "pass".to_string(),
        },
        notify_tx,
        false,
    )
    .await
    .unwrap();
    let mut server = TestSv2Server::accept(&listener, None).await;
    server.receive(MESSAGE_TYPE_SETUP_CONNECTION).await;
    server
        .send_message(
            MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS,
            SetupConnectionSuccess {
                used_version: 2,
                flags: 0,
            },
        )
        .await;
    assert_eq!(
        server.answer_extensions(&[LARGE_TEMPLATES_EXTENSION]).await,
        vec![LARGE_TEMPLATES_EXTENSION]
    );
    server
        .receive(MESSAGE_TYPE_COINBASE_OUTPUT_CONSTRAINTS)
        .await;
    server
        .send_message(
            MESSAGE_TYPE_NEW_TEMPLATE,
            test_tdp_new_template(41, true, &fixture),
        )
        .await;
    server
        .send_message(
            MESSAGE_TYPE_SET_NEW_PREV_HASH,
            test_tdp_set_new_prev_hash(41, &fixture),
        )
        .await;
    server
        .send_frame(
            encode_extension_frame(
                LARGE_TEMPLATES_EXTENSION,
                REQUEST_TRANSACTION_DATA_TRANSACTIONS,
                false,
                &to_bytes(test_tdp_transactions_page(41, &transactions[..40])).unwrap(),
            )
            .unwrap(),
        )
        .await;
    server
        .send_message(
            MESSAGE_TYPE_REQUEST_TRANSACTION_DATA_SUCCESS,
            test_tdp_transaction_data(
                41,
                &test_template_with_transactions(&fixture, &transactions[40..]),
            ),
        )
        .await;
    let Some(NotifyCmd::SendToAll { template }) = timeout(Duration::from_secs(5), notify_rx.recv())
        .await
        .unwrap()
    else {
        panic!("expected a template for the notifier");
    };
    assert_eq!(template.transactions.len(), fixture.transactions.len());
    let block = Block {
        header: Header {
            version: Version::from_consensus(fixture.version),
            prev_blockhash: BlockHash::from_str(&fixture.previousblockhash).unwrap(),
            merkle_root: TxMerkleNode::all_zeros(),
            time: fixture.curtime,
            bits: CompactTarget::from_unprefixed_hex(&fixture.bits).unwrap(),
            nonce: 1234,
        },
        txdata: vec![test_coinbase_transaction(1)],
    };
    template.provided.as_ref().unwrap().submit(block).unwrap();
    // The node asked for no transactions before it sent the block.
    let mut solution_payload = server.receive(MESSAGE_TYPE_SUBMIT_SOLUTION).await;
    let solution = SubmitSolution::from_bytes(&mut solution_payload).unwrap();
    assert_eq!(solution.template_id, 41);
}

/// A push whose transactions do not give the template's merkle path breaks
/// the connection: nothing is published, and the node connects again.
#[tokio::test]
async fn a_push_that_fails_verification_ends_the_connection() {
    let fixture: BlockTemplate = serde_json::from_str(CHIPNET_TEMPLATE).unwrap();
    let transactions = fixture.decode_transactions().unwrap();
    let rpc = parent_lookup_rpc(&fixture).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut notify_rx = start_keep_connected(&listener, &rpc, LOST_CONTACT_AFTER);
    let mut server = TestSv2Server::accept(&listener, None).await;
    server.receive(MESSAGE_TYPE_SETUP_CONNECTION).await;
    server
        .send_message(
            MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS,
            SetupConnectionSuccess {
                used_version: 2,
                flags: 0,
            },
        )
        .await;
    server.answer_extensions(&[LARGE_TEMPLATES_EXTENSION]).await;
    server
        .receive(MESSAGE_TYPE_COINBASE_OUTPUT_CONSTRAINTS)
        .await;
    server
        .send_message(
            MESSAGE_TYPE_NEW_TEMPLATE,
            test_tdp_new_template(41, true, &fixture),
        )
        .await;
    server
        .send_message(
            MESSAGE_TYPE_SET_NEW_PREV_HASH,
            test_tdp_set_new_prev_hash(41, &fixture),
        )
        .await;
    // The push leaves out the template's last transaction.
    server
        .send_message(
            MESSAGE_TYPE_REQUEST_TRANSACTION_DATA_SUCCESS,
            test_tdp_transaction_data(
                41,
                &test_template_with_transactions(&fixture, &transactions[..64]),
            ),
        )
        .await;
    let mut reconnected = TestSv2Server::accept(&listener, None).await;
    reconnected.receive(MESSAGE_TYPE_SETUP_CONNECTION).await;
    assert!(notify_rx.try_recv().is_err());
}

/// An onion name of the length Tor's version 3 services have.
const ONION_PROVIDER: &str = "abcdefghijklmnopqrstuvwxyz234567abcdefghijklmnopqrstuvwx.onion:3335";

/// The provider's answers to a connection that opens: `SetupConnection`,
/// `RequestExtensions` and the coinbase output constraints.
async fn accept_and_set_up(listener: &TcpListener, authority: &Sv2Authority) -> TestSv2Server {
    let mut server = TestSv2Server::accept(listener, Some(authority)).await;
    server.receive(MESSAGE_TYPE_SETUP_CONNECTION).await;
    server
        .send_message(
            MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS,
            SetupConnectionSuccess {
                used_version: 2,
                flags: 0,
            },
        )
        .await;
    server.answer_extensions(&[]).await;
    server
        .receive(MESSAGE_TYPE_COINBASE_OUTPUT_CONSTRAINTS)
        .await;
    server
}

/// A provider behind a proxy is reached through it, over Noise: the proxy
/// is asked for the onion name itself, so the name is never resolved here,
/// and each connection brings its own username, which puts it on its own
/// Tor circuit.
#[tokio::test]
async fn a_provider_behind_a_proxy_is_reached_by_its_name_through_the_proxy() {
    let authority = test_sv2_authority();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut proxy = TestSocksProxy::start(Some(listener.local_addr().unwrap()), true).await;
    let provider = TemplateProvider {
        address: ONION_PROVIDER.to_string(),
        authority_public_key: Some(authority.public_key),
        network: BitcoinCashNetwork::Regtest,
        proxy: Some(proxy.address.clone()),
    };
    let mut silent_providers = HashSet::with_capacity(1);
    let mut usernames = Vec::with_capacity(2);
    for _ in 0..2 {
        let (_server, opened) = tokio::join!(
            accept_and_set_up(&listener, &authority),
            open_connection(&provider, &mut silent_providers, true)
        );
        assert!(opened.is_ok(), "{:?}", opened.err());
        let request = proxy.next_request().await;
        assert_eq!(request.address_type, 3, "the proxy was not given a name");
        assert_eq!(
            request.host,
            ONION_PROVIDER.trim_end_matches(":3335").as_bytes()
        );
        assert_eq!(request.port, 3335);
        usernames.push(request.username.unwrap());
    }
    assert_ne!(usernames[0], usernames[1]);
}

/// When the proxy cannot reach the provider the connection fails. The node
/// does not then connect to the provider's address itself, which would show
/// the provider this computer's address.
#[tokio::test]
async fn a_proxy_that_cannot_reach_the_provider_is_not_bypassed() {
    let authority = test_sv2_authority();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut proxy = TestSocksProxy::start(None, false).await;
    let provider = TemplateProvider {
        address: listener.local_addr().unwrap().to_string(),
        authority_public_key: Some(authority.public_key),
        network: BitcoinCashNetwork::Regtest,
        proxy: Some(proxy.address.clone()),
    };
    let mut silent_providers = HashSet::with_capacity(1);
    let Err(refused) = open_connection(&provider, &mut silent_providers, true).await else {
        panic!("a connection opened although the proxy refused it");
    };
    assert!(refused.contains("connection refused"), "{refused}");
    assert_eq!(proxy.next_request().await.address_type, 1);
    assert!(
        timeout(Duration::from_millis(300), listener.accept())
            .await
            .is_err(),
        "the node connected to the provider directly"
    );
}

/// A provider behind a proxy gets longer to accept the connection and to
/// answer than one the node connects to directly, and an I2P name longer
/// still.
#[test]
fn a_provider_behind_a_proxy_gets_longer_to_answer() {
    let provider = |address: &str, proxy: Option<&str>| TemplateProvider {
        address: address.to_string(),
        authority_public_key: Some([7; 32]),
        network: BitcoinCashNetwork::Regtest,
        proxy: proxy.map(str::to_string),
    };
    let direct = Route::of(&provider("node.example:3335", None));
    let tor = Route::of(&provider(ONION_PROVIDER, Some("127.0.0.1:9050")));
    let i2p = Route::of(&provider("abcdefgh.b32.i2p:3335", Some("127.0.0.1:4447")));
    assert_eq!(
        (direct, tor, i2p),
        (Route::Direct, Route::Proxy, Route::I2p)
    );
    assert_eq!(direct.dial_timeout(), SETUP_TIMEOUT);
    assert!(direct.dial_timeout() < tor.dial_timeout());
    assert!(tor.dial_timeout() < i2p.dial_timeout());
    assert_eq!(direct.reply_timeout(), SETUP_TIMEOUT);
    assert!(direct.reply_timeout() < tor.reply_timeout());
    assert!(tor.reply_timeout() < i2p.reply_timeout());
}
