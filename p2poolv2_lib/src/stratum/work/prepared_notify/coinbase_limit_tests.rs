// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Jobs for miners that cannot read a long coinbase, chosen with
//! `max-coinbase=` at login (`shares::coinbase_limit`).

use super::*;
use crate::config::{BitcoinCashNetwork, Chain, example_donation_address};
use crate::shares::share_version::{BCH_SHARE_VERSION_2, BCH_SHARE_VERSION_3};
use crate::stratum::work::coinbase::parse_bitcoin_coinbase_fields;
use crate::stratum::work::difficulty::validate::build_coinbase_from_components;
use crate::stratum::work::tracker::start_tracker_actor;
use crate::test_utils::{
    test_bch_payee_weights, test_bch_prepared, test_bch_prepared_builder, test_merge_token_set,
};
use bitcoin::{Address, Amount, Network, PubkeyHash, Transaction};
use p2poolv2_wallet::share_owner::ShareOwner;

/// Payees that a coinbase of 6,000 bytes pays directly.
const PAYEES_IN_6_000_BYTES: u32 = 166;

fn limit(bytes: usize) -> CoinbaseLimit {
    let limit = CoinbaseLimit::at_most(bytes).unwrap();
    assert_eq!(limit.bytes(), Some(bytes));
    limit
}

fn payout(byte: u8) -> PayoutAddress {
    Address::p2pkh(PubkeyHash::from_byte_array([byte; 20]), Network::Regtest).into()
}

/// The builder of a node's params whose window pays `payees` miners, on a
/// share chain at `version`.
fn node_builder(
    payees: u32,
    version: u32,
    merge_tokens: Option<Arc<TokenSet>>,
) -> PreparedNotifyParamsBuilder {
    test_bch_prepared_builder(
        BlockHash::from_byte_array([0x33; 32]),
        test_bch_prepared().template().as_ref().clone(),
        PplnsWeights::without_levels(test_bch_payee_weights(payees)),
        (None, None),
        (None, None),
        merge_tokens,
    )
    .share_version(ShareVersion {
        version,
        desired_version: BCH_SHARE_VERSION_3,
    })
}

fn node(payees: u32) -> Arc<PreparedNotifyParams> {
    Arc::new(
        node_builder(payees, BCH_SHARE_VERSION_3, None)
            .build()
            .unwrap(),
    )
}

/// Insert one miner's job on `prepared` and return its commitment and the
/// coinbase the miner hashes.
fn mine(prepared: &PreparedNotifyParams) -> (ShareCommitment, Transaction) {
    let tracker = start_tracker_actor();
    let (job_id, _) = insert_miner_job(
        prepared,
        Some(&payout(1)),
        Some(ShareOwner::CashP2pkh([0x22; 20])),
        None,
        None,
        &tracker,
    );
    let job = tracker.get_job(job_id).unwrap();
    let coinbase = build_coinbase_from_components(
        &job.coinbase1,
        "00000000",
        "0000000000000000",
        &job.coinbase2,
    )
    .unwrap();
    (job.share_commitment.unwrap(), coinbase)
}

/// The coinbase a validating peer rebuilds from the limit, donation and
/// merge-mining root the share commits to and the window's weights.
fn rebuilt_by_a_peer(
    prepared: &PreparedNotifyParams,
    commitment: &ShareCommitment,
    coinbase: &Transaction,
) -> Transaction {
    let merge_mining = commitment
        .pool_merge_mining
        .unwrap_or_else(MergeMiningCommitment::empty);
    let expected = build_pplns_outputs(
        coinbase
            .output
            .iter()
            .map(|output| output.value)
            .sum::<Amount>()
            .to_sat(),
        prepared.pplns_weights.as_ref().unwrap(),
        &commitment.donation_address,
        commitment.donation,
        &commitment.fee_address,
        commitment.fee,
        bch_split_for_commitment(&merge_mining).within(commitment.coinbase_limit),
    )
    .unwrap();
    let fields = parse_bitcoin_coinbase_fields(coinbase).unwrap();
    build_coinbase(
        Version::TWO,
        &expected.outputs,
        prepared.template.height as i64,
        fields.aux_flags,
        fields.witness_commitment.as_ref(),
        &fields.pool_signature,
        Some(commitment.hash()),
        fields.nsecs,
        Some(&fields.extranonce),
        Some(merge_mining),
        expected.tree_output().as_ref(),
    )
    .unwrap()
}

#[tokio::test]
async fn the_coinbase_size_is_the_one_the_miner_hashes() {
    let prepared = node(200);
    let (_, coinbase) = mine(&prepared);

    assert_eq!(prepared.coinbase_size(), coinbase.total_size());
}

/// The normal case: while the payout list is short, a miner with a limit
/// mines the job everybody mines, and its share sets no limit.
#[tokio::test]
async fn a_coinbase_the_miner_can_read_is_left_as_it_is() {
    let prepared = node(PAYEES_IN_6_000_BYTES);
    assert!(prepared.coinbase_size() <= 6_000);

    assert!(
        prepared
            .for_login(None, Some(&payout(1)), limit(6_000))
            .unwrap()
            .is_none()
    );
    assert!(mine(&prepared).0.coinbase_limit.is_none());
}

/// Past its limit a miner gets a coinbase within it, its share commits to the
/// limit, and a peer rebuilds the same coinbase from what the share commits.
#[tokio::test]
async fn a_longer_coinbase_is_rebuilt_within_the_miners_limit() {
    for (payees, bytes) in [(200, 6_000), (200, 2_000), (200, 500), (2_000, 6_000)] {
        let prepared = node(payees);
        assert!(prepared.coinbase_size() > bytes);

        let limited = prepared
            .for_login(None, Some(&payout(1)), limit(bytes))
            .unwrap()
            .expect("a job within the limit");
        let (commitment, coinbase) = mine(&limited);

        assert!(coinbase.total_size() <= bytes, "{payees} payees, {bytes}");
        assert_eq!(commitment.coinbase_limit, limit(bytes));
        assert_eq!(
            rebuilt_by_a_peer(&prepared, &commitment, &coinbase),
            coinbase
        );
    }
}

/// A coinbase one payee past what the miner can read is the first to be
/// rebuilt.
#[test]
fn the_first_coinbase_past_the_limit_is_rebuilt() {
    let last = (PAYEES_IN_6_000_BYTES..200)
        .rfind(|payees| node(*payees).coinbase_size() <= 6_000)
        .unwrap();

    assert!(
        node(last)
            .for_login(None, None, limit(6_000))
            .unwrap()
            .is_none()
    );
    assert!(
        node(last + 1)
            .for_login(None, None, limit(6_000))
            .unwrap()
            .is_some()
    );
}

#[test]
fn a_miner_without_a_limit_mines_the_whole_coinbase() {
    assert!(
        node(2_000)
            .for_login(None, Some(&payout(1)), CoinbaseLimit::NONE)
            .unwrap()
            .is_none()
    );
}

/// Until the share-version vote has passed, no share may set a limit: the
/// miner gets the whole coinbase, as today.
#[test]
fn before_share_version_three_the_coinbase_stays_whole() {
    let prepared = node_builder(200, BCH_SHARE_VERSION_2, None)
        .build()
        .unwrap();

    assert!(
        prepared
            .for_login(None, None, limit(2_000))
            .unwrap()
            .is_none()
    );
    assert!(
        prepared
            .for_declaration(None, None, limit(2_000))
            .unwrap()
            .is_none()
    );
}

#[test]
fn params_with_a_limit_need_share_version_three() {
    let error = node_builder(200, BCH_SHARE_VERSION_2, None)
        .coinbase_limit(limit(2_000))
        .build()
        .err()
        .expect("a limit before share version 3");

    assert!(
        error.message.contains("share version 3"),
        "{}",
        error.message
    );
}

/// However many miners ask for one limit, a template is rebuilt once for it.
#[test]
fn miners_with_one_limit_share_one_rebuild() {
    let prepared = node(200);
    let first = prepared
        .for_login(None, Some(&payout(1)), limit(2_000))
        .unwrap()
        .unwrap();
    let second = prepared
        .for_login(None, Some(&payout(2)), limit(2_000))
        .unwrap()
        .unwrap();
    let other = prepared
        .for_login(None, Some(&payout(1)), limit(500))
        .unwrap()
        .unwrap();

    assert!(Arc::ptr_eq(&first, &second));
    assert!(!Arc::ptr_eq(&first, &other));
    assert!(Arc::ptr_eq(&first.template, &prepared.template));
}

/// A miner may choose both its donation and its limit.
#[tokio::test]
async fn a_limit_keeps_the_miners_own_donation() {
    let prepared = node(200);

    let limited = prepared
        .for_login(Some(200), Some(&payout(1)), limit(2_000))
        .unwrap()
        .unwrap();
    let (commitment, coinbase) = mine(&limited);

    assert_eq!(commitment.donation, Some(200));
    assert_eq!(commitment.coinbase_limit, limit(2_000));
    assert!(coinbase.total_size() <= 2_000);
    assert_eq!(
        rebuilt_by_a_peer(&prepared, &commitment, &coinbase),
        coinbase
    );
}

/// A token share keeps to 3,072 bytes already, so a higher limit changes
/// nothing and a lower one lowers it.
#[tokio::test]
async fn a_token_job_follows_the_lower_of_both_limits() {
    let prepared = node_builder(200, BCH_SHARE_VERSION_3, Some(test_merge_token_set()))
        .build()
        .unwrap();
    assert!(
        prepared
            .for_login(None, None, limit(6_000))
            .unwrap()
            .is_none()
    );

    let limited = prepared
        .for_login(None, None, limit(2_000))
        .unwrap()
        .unwrap();
    let (commitment, coinbase) = mine(&limited);

    assert!(commitment.pool_merge_mining.is_some());
    assert!(coinbase.total_size() <= 2_000);
    assert_eq!(
        rebuilt_by_a_peer(&prepared, &commitment, &coinbase),
        coinbase
    );
}

/// The job token of a miner that declares its own jobs carries its limit even
/// while the node's list is short: the list follows the revenue of the block
/// the miner declares.
#[test]
fn a_declared_job_always_carries_the_miners_limit() {
    let limited = node(2)
        .for_declaration(None, Some(&payout(1)), limit(6_000))
        .unwrap()
        .expect("params within the limit");
    let token = limited.mining_job_token([0x11; 32], 1_700_000_000).unwrap();

    let commitment = ShareCommitment::from_mining_job_token(
        &token,
        payout(1),
        ShareOwner::CashP2pkh([0x22; 20]),
    )
    .unwrap();

    assert_eq!(commitment.coinbase_limit, limit(6_000));
}

/// The outputs a declared job must carry follow the limit of its token.
#[test]
fn a_declared_jobs_outputs_follow_the_miners_limit() {
    let limited = node(200)
        .for_declaration(None, Some(&payout(1)), limit(2_000))
        .unwrap()
        .unwrap();

    let payouts = limited
        .declared_outputs(312_500_000, &MergeMiningCommitment::empty())
        .unwrap();

    assert_eq!(payouts.outputs.len(), 48);
    assert_eq!(payouts.tree.as_ref().unwrap().payees().len(), 152);
}

#[test]
fn a_miner_declaring_jobs_without_a_limit_gets_the_nodes_params() {
    assert!(
        node(2)
            .for_declaration(None, Some(&payout(1)), CoinbaseLimit::NONE)
            .unwrap()
            .is_none()
    );
}

/// A window that pays no entry pays each miner its own coinbase, three payees
/// at most, which the smallest limit holds.
#[test]
fn a_coinbase_paying_the_share_alone_fits_the_smallest_limit() {
    let donation = example_donation_address(BitcoinCashNetwork::Regtest);
    let weights = paying_share_alone_weights(
        &payout(1),
        Some(&donation),
        Some(1_000),
        Some(&payout(0x55)),
        Some(1_000),
    )
    .unwrap();
    let payouts = build_pplns_outputs(
        test_bch_prepared().template().coinbasevalue,
        &weights,
        &None,
        None,
        &None,
        None,
        PayoutSplit::for_chain(Chain::BitcoinCash, false),
    )
    .unwrap();

    assert_eq!(payouts.outputs.len(), 3);
    const {
        assert!(
            crate::accounting::payout::coinbase_budget::BCH_COINBASE_BYTES_BESIDE_PAYOUTS + 3 * 44
                <= CoinbaseLimit::SMALLEST_BYTES
        );
    }
}
