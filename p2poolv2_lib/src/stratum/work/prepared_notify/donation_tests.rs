// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! A Bitcoin Cash miner's own donation, chosen with `donation=` at login.

use super::*;
use crate::accounting::OutputPair;
use crate::config::{BitcoinCashNetwork, Chain, example_donation_address};
use crate::stratum::work::coinbase::{EXTRANONCE_SEPARATOR, parse_bitcoin_coinbase_fields};
use crate::stratum::work::difficulty::validate::build_coinbase_from_components;
use crate::stratum::work::tracker::start_tracker_actor;
use crate::test_utils::{
    bch_template_transaction, test_bch_prepared, test_bch_prepared_for_template,
    test_bch_prepared_with_cuts, test_share_chain_id, test_weak_share_on,
};
use bitcoin::Address;
use bitcoin::block::Header;
use bitcoin::{Amount, Network, PubkeyHash, Transaction};
use p2poolv2_wallet::payout_address::PayoutAddress;
use p2poolv2_wallet::share_owner::ShareOwner;

fn fee_address() -> PayoutAddress {
    Address::p2pkh(PubkeyHash::from_byte_array([0x55; 20]), Network::Regtest).into()
}

fn donation_script() -> bitcoin::ScriptBuf {
    example_donation_address(BitcoinCashNetwork::Regtest).script_pubkey()
}

/// A node donating 1% and taking a 1% fee, the defaults.
fn node_at_the_defaults() -> Arc<PreparedNotifyParams> {
    test_bch_prepared_with_cuts(Some(100), Some(fee_address()), Some(100))
}

/// Insert one miner's job on `prepared` and return its commitment and the
/// coinbase the miner hashes.
fn mine(prepared: &PreparedNotifyParams) -> (ShareCommitment, Transaction) {
    mine_as(
        prepared,
        &PayoutAddress::from(Address::p2pkh(
            PubkeyHash::from_byte_array([1; 20]),
            Network::Regtest,
        )),
    )
}

/// [`mine`] for the miner paid to `payout`, as a session with that payout
/// address inserts its job.
fn mine_as(
    prepared: &PreparedNotifyParams,
    payout: &PayoutAddress,
) -> (ShareCommitment, Transaction) {
    let tracker = start_tracker_actor();
    let (job_id, _) = insert_miner_job(
        prepared,
        Some(payout),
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

/// The coinbase a validating peer rebuilds from the share's committed
/// donation and fee and the window's weights, as
/// `DefaultShareValidator::validate_bitcoin_payout` does.
fn rebuilt_by_a_peer(
    prepared: &PreparedNotifyParams,
    commitment: &ShareCommitment,
    coinbase: &Transaction,
) -> Transaction {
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
        prepared.payout_split,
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
        Some(MergeMiningCommitment::empty()),
        expected.tree_output().as_ref(),
    )
    .unwrap()
}

#[test]
fn no_choice_and_the_nodes_own_donation_use_the_nodes_params() {
    let prepared = node_at_the_defaults();
    assert!(prepared.for_miner(None, None).unwrap().is_none());
    assert!(prepared.for_miner(Some(100), None).unwrap().is_none());
}

/// A coinbase's outputs but the last, the share commitment, which commits to
/// each miner's own terms.
fn payouts(coinbase: &Transaction) -> &[bitcoin::TxOut] {
    &coinbase.output[..coinbase.output.len() - 1]
}

/// Whether `coinbase` has an output to the donation key or the node's fee
/// address. On Bitcoin Cash it never does for a share's own cuts: they come
/// off that share's own weight in the windows that pay it.
fn pays_a_cut_output(coinbase: &Transaction) -> bool {
    coinbase.output.iter().any(|output| {
        output.script_pubkey == donation_script()
            || output.script_pubkey == fee_address().script_pubkey()
    })
}

/// A miner who opts out commits no donation in its share and keeps the
/// operator's 1% fee. The coinbase it mines is the node's own: the choice is
/// a term of the miner's share, not a cut of this coinbase.
#[tokio::test]
async fn opting_out_commits_no_donation_and_keeps_the_fee() {
    let prepared = node_at_the_defaults();
    let opted_out = prepared.for_miner(Some(0), None).unwrap().unwrap();
    let (commitment, coinbase) = mine(&opted_out);
    let (_, node_coinbase) = mine(&prepared);

    assert_eq!(commitment.donation, None);
    assert_eq!(commitment.donation_address, None);
    assert_eq!(commitment.fee, Some(100));
    assert_eq!(commitment.fee_address, Some(fee_address()));
    assert_eq!(payouts(&coinbase), payouts(&node_coinbase));
    assert!(!pays_a_cut_output(&coinbase));
    assert_eq!(
        coinbase
            .output
            .iter()
            .map(|output| output.value)
            .sum::<Amount>(),
        Amount::from_sat(prepared.template.coinbasevalue)
    );
    assert_eq!(
        rebuilt_by_a_peer(&prepared, &commitment, &coinbase),
        coinbase
    );
    assert_eq!(
        prepared.donation,
        Some(100),
        "the node's own params are untouched"
    );
}

/// Half a percent is committed to the node's donation address in the
/// miner's share, and the coinbase stays the node's.
#[tokio::test]
async fn a_half_percent_donation_is_committed_in_the_share() {
    let prepared = node_at_the_defaults();
    let chosen = prepared.for_miner(Some(50), None).unwrap().unwrap();
    let (commitment, coinbase) = mine(&chosen);
    let (_, node_coinbase) = mine(&prepared);

    assert_eq!(commitment.donation, Some(50));
    assert_eq!(
        commitment
            .donation_address
            .as_ref()
            .map(PayoutAddress::script_pubkey),
        Some(donation_script())
    );
    assert_eq!(payouts(&coinbase), payouts(&node_coinbase));
    assert!(!pays_a_cut_output(&coinbase));
    assert_eq!(
        rebuilt_by_a_peer(&prepared, &commitment, &coinbase),
        coinbase
    );
}

/// The node's donation is only a default: a node donating 10% cannot raise
/// a miner who chose 0, and a node donating nothing honours a miner who
/// chose more.
#[tokio::test]
async fn the_node_cannot_override_the_miners_choice() {
    let generous_node = test_bch_prepared_with_cuts(Some(1_000), None, None);
    let opted_out = generous_node.for_miner(Some(0), None).unwrap().unwrap();
    let (commitment, coinbase) = mine(&opted_out);
    assert_eq!(commitment.donation, None);
    assert_eq!(
        rebuilt_by_a_peer(&generous_node, &commitment, &coinbase),
        coinbase
    );

    let node_without_donation = test_bch_prepared();
    let chosen = node_without_donation
        .for_miner(Some(200), None)
        .unwrap()
        .unwrap();
    let (commitment, coinbase) = mine(&chosen);
    assert_eq!(commitment.donation, Some(200));
    assert!(!pays_a_cut_output(&coinbase));
    assert_eq!(
        rebuilt_by_a_peer(&node_without_donation, &commitment, &coinbase),
        coinbase
    );
}

/// The donation and the fee have independent 10% caps: a miner may commit
/// a 10% donation on a node taking a 10% fee.
#[tokio::test]
async fn a_ten_percent_donation_beside_a_ten_percent_fee() {
    let prepared = test_bch_prepared_with_cuts(Some(100), Some(fee_address()), Some(1_000));
    let chosen = prepared.for_miner(Some(1_000), None).unwrap().unwrap();
    let (commitment, coinbase) = mine(&chosen);

    assert_eq!(commitment.donation, Some(1_000));
    assert_eq!(commitment.fee, Some(1_000));
    assert!(!pays_a_cut_output(&coinbase));
    assert_eq!(
        rebuilt_by_a_peer(&prepared, &commitment, &coinbase),
        coinbase
    );
}

#[test]
fn choices_off_the_half_percent_steps_or_above_the_cap_are_refused() {
    let prepared = node_at_the_defaults();
    for basis_points in [25, 101, 1_050, u16::MAX] {
        assert!(
            prepared.for_miner(Some(basis_points), None).is_err(),
            "{basis_points}"
        );
    }
}

/// Every miner choosing one donation on a template shares one rebuild of it,
/// which keeps the template, anchor, weights and share transactions.
#[test]
fn one_rebuild_per_choice_is_shared() {
    let prepared = node_at_the_defaults();
    let first = prepared.for_miner(Some(0), None).unwrap().unwrap();
    let second = prepared.for_miner(Some(0), None).unwrap().unwrap();
    let other = prepared.for_miner(Some(50), None).unwrap().unwrap();

    assert!(Arc::ptr_eq(&first, &second));
    assert!(!Arc::ptr_eq(&first, &other));
    assert!(Arc::ptr_eq(&first.template, &prepared.template));
    assert!(Arc::ptr_eq(
        first.pplns_weights.as_ref().unwrap(),
        prepared.pplns_weights.as_ref().unwrap()
    ));
    assert_eq!(first.prev_share_blockhash, prepared.prev_share_blockhash);
    assert_eq!(first.bits, prepared.bits);
    assert_eq!(first.share_witness_root, prepared.share_witness_root);
    assert_eq!(first.coinbase1, prepared.coinbase1);
    assert_eq!(first.merkle_branches, prepared.merkle_branches);
}

/// A rebuild answers for its own donation and refuses to be rebuilt again;
/// the miner's choice is always taken from the node's own params.
#[test]
fn a_rebuild_is_not_rebuilt() {
    let prepared = node_at_the_defaults();
    let opted_out = prepared.for_miner(Some(0), None).unwrap().unwrap();
    assert!(opted_out.for_miner(Some(0), None).unwrap().is_none());
    assert!(opted_out.for_miner(Some(50), None).is_err());
}

/// Params built without `miner_donations`, as on Bitcoin, in Hydrapool mode
/// or on a Bitcoin Cash node with no `donation_address`, refuse a miner's own
/// donation above 0 rather than ignore it; `donation=0` is the node's own
/// params.
#[test]
fn params_without_miner_donations_refuse_a_choice() {
    let template: BlockTemplate = serde_json::from_str(include_str!(
        "../../../../../bitcoindrpc/test_data/bchn-regtest-template.json"
    ))
    .unwrap();
    let payout = PayoutAddress::from(Address::p2pkh(
        PubkeyHash::from_byte_array([1; 20]),
        Network::Regtest,
    ));
    let prepared = PreparedNotifyParamsBuilder::new(
        Arc::new(template.clone()),
        vec![crate::accounting::OutputPair {
            address: payout,
            amount: Amount::from_sat(template.coinbasevalue),
        }],
        b"P2Poolv2",
        true,
    )
    .bits(CompactTarget::from_consensus(0x2100ffff))
    .include_merge_mining(true)
    .build()
    .unwrap();

    assert!(prepared.for_miner(None, None).unwrap().is_none());
    assert!(prepared.for_miner(Some(0), None).unwrap().is_none());
    let Err(error) = prepared.for_miner(Some(50), None) else {
        panic!("a choice was accepted without miner donations");
    };
    assert!(
        error.message.contains("donation_address set"),
        "{}",
        error.message
    );
}

/// A node whose window paid no entry, on a template of two transactions, with
/// one weak share, which asks, to carry.
fn node_paying_share_alone(base_payout: &PayoutAddress) -> Arc<PreparedNotifyParams> {
    let mut template: BlockTemplate = serde_json::from_str(include_str!(
        "../../../../../bitcoindrpc/test_data/bchn-regtest-template.json"
    ))
    .unwrap();
    template.transactions = vec![bch_template_transaction(1), bch_template_transaction(2)];
    let donation_address = example_donation_address(BitcoinCashNetwork::Regtest);
    let fee = fee_address();
    let weights = paying_share_alone_weights(
        base_payout,
        Some(&donation_address),
        Some(100),
        Some(&fee),
        Some(100),
    )
    .unwrap();
    let payout_split = PayoutSplit::for_chain(Chain::BitcoinCash, false);
    let payouts = build_pplns_outputs(
        template.coinbasevalue,
        &weights,
        &Some(donation_address.clone()),
        Some(100),
        &Some(fee.clone()),
        Some(100),
        payout_split,
    )
    .unwrap();
    Arc::new(
        PreparedNotifyParamsBuilder::new(Arc::new(template), payouts, b"P2Poolv2", true)
            .share_chain_id(Some(test_share_chain_id()))
            .pplns_weights(Some(weights))
            .payout_split(payout_split)
            .bits(CompactTarget::from_consensus(0x2100_ffff))
            .donation_address(Some(donation_address.clone()))
            .donation(Some(100))
            .fee_address(Some(fee))
            .fee(Some(100))
            .include_merge_mining(true)
            .miner_donations(Some(donation_address))
            .paying_share_alone(Some(base_payout.clone()))
            .weak_shares(
                256_000,
                vec![test_weak_share_on(BlockHash::all_zeros(), 7)],
                1,
            )
            .build()
            .unwrap(),
    )
}

/// A miner paid alone mines the job a node paying them from the start would
/// give them, though its rebuild takes over the merkle branches and the weak
/// shares of the node's own params in place of computing them again.
#[test]
fn a_rebuild_is_the_job_a_fresh_build_gives() {
    let node_payout = PayoutAddress::from(Address::p2pkh(
        PubkeyHash::from_byte_array([0x10; 20]),
        Network::Regtest,
    ));
    let miner = PayoutAddress::from(Address::p2pkh(
        PubkeyHash::from_byte_array([0x21; 20]),
        Network::Regtest,
    ));
    let prepared = node_paying_share_alone(&node_payout);
    let fresh = node_paying_share_alone(&miner);

    let rebuilt = prepared.for_miner(None, Some(&miner)).unwrap().unwrap();

    assert!(Arc::ptr_eq(&rebuilt.weak_shares, &prepared.weak_shares));
    assert_eq!(rebuilt.merkle_branches.len(), 2);
    assert_eq!(rebuilt.merkle_branches, fresh.merkle_branches);
    assert_eq!(rebuilt.weak_shares, fresh.weak_shares);
    assert_eq!(rebuilt.weak_ratio, 256_000);
    assert_eq!(rebuilt.weak_asking, 1);
    assert_eq!(rebuilt.weak_root, fresh.weak_root);
    assert_eq!(rebuilt.commitment_prefix, fresh.commitment_prefix);
    assert_eq!(rebuilt.commitment_suffix, fresh.commitment_suffix);
    assert_eq!(rebuilt.coinbase1, fresh.coinbase1);
    assert_eq!(rebuilt.coinbase2_middle, fresh.coinbase2_middle);
    assert_ne!(rebuilt.coinbase2_middle, prepared.coinbase2_middle);
}

#[tokio::test]
async fn paying_share_alone_rebuilds_per_miner_payout_and_caches() {
    let node_payout = PayoutAddress::from(Address::p2pkh(
        PubkeyHash::from_byte_array([0x10; 20]),
        Network::Regtest,
    ));
    let miner_a = PayoutAddress::from(Address::p2pkh(
        PubkeyHash::from_byte_array([0x21; 20]),
        Network::Regtest,
    ));
    let miner_b = PayoutAddress::from(Address::p2pkh(
        PubkeyHash::from_byte_array([0x22; 20]),
        Network::Regtest,
    ));
    let prepared = node_paying_share_alone(&node_payout);

    assert!(prepared.pays_paying_share_alone());
    assert!(prepared.for_miner(None, None).unwrap().is_none());
    assert!(
        prepared
            .for_miner(None, Some(&node_payout))
            .unwrap()
            .is_none()
    );

    let for_a = prepared.for_miner(None, Some(&miner_a)).unwrap().unwrap();
    let for_a_again = prepared.for_miner(None, Some(&miner_a)).unwrap().unwrap();
    let for_b = prepared.for_miner(None, Some(&miner_b)).unwrap().unwrap();
    assert!(Arc::ptr_eq(&for_a, &for_a_again));
    assert!(!Arc::ptr_eq(&for_a, &for_b));
    assert!(for_a.pays_paying_share_alone());
    assert!(for_b.pays_paying_share_alone());

    let (commitment_a, coinbase_a) = mine_as(&for_a, &miner_a);
    let (commitment_b, coinbase_b) = mine_as(&for_b, &miner_b);
    assert_eq!(commitment_a.miner_bitcoin_address, miner_a);
    assert_eq!(commitment_b.miner_bitcoin_address, miner_b);
    // A peer pays the share alone from its committed payout and cuts.
    let weights_a = paying_share_alone_weights(
        &commitment_a.miner_bitcoin_address,
        commitment_a.donation_address.as_ref(),
        commitment_a.donation,
        commitment_a.fee_address.as_ref(),
        commitment_a.fee,
    )
    .unwrap();
    assert_eq!(for_a.pplns_weights.as_deref(), Some(&weights_a));
    assert_eq!(
        rebuilt_by_a_peer(&for_a, &commitment_a, &coinbase_a),
        coinbase_a
    );
    assert_eq!(
        rebuilt_by_a_peer(&for_b, &commitment_b, &coinbase_b),
        coinbase_b
    );
    assert!(
        coinbase_a
            .output
            .iter()
            .any(|output| output.script_pubkey == miner_a.script_pubkey())
    );
    assert!(
        !coinbase_a
            .output
            .iter()
            .any(|output| output.script_pubkey == miner_b.script_pubkey())
    );
    assert!(
        coinbase_b
            .output
            .iter()
            .any(|output| output.script_pubkey == miner_b.script_pubkey())
    );

    let custom_donation_a = prepared
        .for_miner(Some(50), Some(&miner_a))
        .unwrap()
        .unwrap();
    let (commitment_custom, coinbase_custom) = mine_as(&custom_donation_a, &miner_a);
    assert_eq!(commitment_custom.donation, Some(50));
    assert_eq!(
        rebuilt_by_a_peer(&custom_donation_a, &commitment_custom, &coinbase_custom),
        coinbase_custom
    );
    assert!(
        coinbase_custom
            .output
            .iter()
            .any(|output| output.script_pubkey == miner_a.script_pubkey())
    );

    let declared_b = prepared
        .declared_outputs_for_miner(
            prepared.template.coinbasevalue,
            &MergeMiningCommitment::empty(),
            &miner_b,
        )
        .unwrap();
    assert!(
        declared_b
            .outputs
            .iter()
            .any(|pair| pair.address.script_pubkey() == miner_b.script_pubkey())
    );
    assert!(
        !declared_b
            .outputs
            .iter()
            .any(|pair| pair.address.script_pubkey() == node_payout.script_pubkey())
    );
}

/// Below the cap, a new miner's params are kept for the next miner with the
/// same payout: the template then holds exactly the cap.
#[test]
fn paying_share_alone_keeps_a_new_variant_below_the_cap() {
    let node_payout = PayoutAddress::from(Address::p2pkh(
        PubkeyHash::from_byte_array([0x10; 20]),
        Network::Regtest,
    ));
    let miner = PayoutAddress::from(Address::p2pkh(
        PubkeyHash::from_byte_array([0x21; 20]),
        Network::Regtest,
    ));
    let prepared = node_paying_share_alone(&node_payout);
    let alone = prepared.paying_share_alone.as_deref().unwrap();
    alone
        .variants
        .lock()
        .unwrap()
        .extend((0..MAX_PAYING_SHARE_ALONE_VARIANTS - 1).map(|index| {
            (
                (ScriptBuf::from_bytes(vec![index as u8]), None),
                Arc::clone(&prepared),
            )
        }));

    let first = prepared.for_miner(None, Some(&miner)).unwrap().unwrap();
    let again = prepared.for_miner(None, Some(&miner)).unwrap().unwrap();

    assert_eq!(
        alone.variants.lock().unwrap().len(),
        MAX_PAYING_SHARE_ALONE_VARIANTS
    );
    assert!(Arc::ptr_eq(&first, &again));
    assert!(
        first
            .pplns_weights
            .as_deref()
            .is_some_and(|weights| weights.weights.contains_key(&miner))
    );
}

/// At the cap, a new miner still gets params paying it alone, rebuilt for
/// each call and not kept, so the template holds no more.
#[test]
fn paying_share_alone_keeps_no_variant_at_the_cap() {
    let node_payout = PayoutAddress::from(Address::p2pkh(
        PubkeyHash::from_byte_array([0x10; 20]),
        Network::Regtest,
    ));
    let miner = PayoutAddress::from(Address::p2pkh(
        PubkeyHash::from_byte_array([0x21; 20]),
        Network::Regtest,
    ));
    let prepared = node_paying_share_alone(&node_payout);
    let alone = prepared.paying_share_alone.as_deref().unwrap();
    alone
        .variants
        .lock()
        .unwrap()
        .extend((0..MAX_PAYING_SHARE_ALONE_VARIANTS).map(|index| {
            (
                (ScriptBuf::from_bytes(vec![index as u8]), None),
                Arc::clone(&prepared),
            )
        }));

    let first = prepared.for_miner(None, Some(&miner)).unwrap().unwrap();
    let again = prepared.for_miner(None, Some(&miner)).unwrap().unwrap();

    assert_eq!(
        alone.variants.lock().unwrap().len(),
        MAX_PAYING_SHARE_ALONE_VARIANTS
    );
    assert!(!Arc::ptr_eq(&first, &again));
    assert!(
        first
            .pplns_weights
            .as_deref()
            .is_some_and(|weights| weights.weights.contains_key(&miner))
    );
}

/// When the window paid no entry, a template needs room for the largest
/// coinbase a miner paid alone can have, 128 bytes past the node's own: it
/// is not over with exactly that much room, and is one byte over with one
/// byte less.
#[test]
fn a_window_paying_no_entry_needs_128_bytes_past_the_nodes_coinbase() {
    let template: BlockTemplate = serde_json::from_str(include_str!(
        "../../../../../bitcoindrpc/test_data/bchn-regtest-template.json"
    ))
    .unwrap();
    let payouts = vec![OutputPair {
        address: fee_address(),
        amount: Amount::from_sat(template.coinbasevalue),
    }];
    let mut builder =
        PreparedNotifyParamsBuilder::new(Arc::new(template), payouts, b"P2Poolv2", true)
            .include_merge_mining(true)
            .paying_share_alone(Some(fee_address()));
    let (coinbase, _) = builder.placeholder_coinbase().unwrap();
    // The header, the count of the one transaction and the coinbase.
    let node_block_bytes = (Header::SIZE + 1 + coinbase.total_size()) as u64;

    let size = coinbase.total_size() as u64 + 128;
    for (sizelimit, excess) in [
        (node_block_bytes + 128, None),
        (node_block_bytes + 127, Some(1)),
    ] {
        Arc::make_mut(&mut builder.template).sizelimit = sizelimit;
        let fit = builder.bch_coinbase_fit().unwrap();
        assert_eq!(fit, Some(CoinbaseFit { size, excess }));
    }
}

/// In a window that pays entries every miner's coinbase is the size of the
/// node's own, so a template needs room for that one and not a byte more.
#[test]
fn a_window_paying_entries_needs_no_room_past_the_nodes_coinbase() {
    let template: BlockTemplate = serde_json::from_str(include_str!(
        "../../../../../bitcoindrpc/test_data/bchn-regtest-template.json"
    ))
    .unwrap();
    let payouts = vec![OutputPair {
        address: fee_address(),
        amount: Amount::from_sat(template.coinbasevalue),
    }];
    let mut builder =
        PreparedNotifyParamsBuilder::new(Arc::new(template), payouts, b"P2Poolv2", true)
            .include_merge_mining(true);
    let (coinbase, _) = builder.placeholder_coinbase().unwrap();
    // The header, the count of the one transaction and the coinbase.
    let node_block_bytes = (Header::SIZE + 1 + coinbase.total_size()) as u64;

    let size = coinbase.total_size() as u64;
    for (sizelimit, excess) in [(node_block_bytes, None), (node_block_bytes - 1, Some(1))] {
        Arc::make_mut(&mut builder.template).sizelimit = sizelimit;
        let fit = builder.bch_coinbase_fit().unwrap();
        assert_eq!(fit, Some(CoinbaseFit { size, excess }));
    }
}

/// A template the node's coinbase fills to the byte still carries the job of
/// a miner donating 10%: the donation is a term of their share, and the
/// coinbase stays the node's.
#[test]
fn a_miners_donation_needs_no_room_in_a_full_template() {
    let mut template: BlockTemplate = serde_json::from_str(include_str!(
        "../../../../../bitcoindrpc/test_data/bchn-regtest-template.json"
    ))
    .unwrap();
    let (prefix_length, suffix_length) = test_bch_prepared().coinbase_part_lengths();
    // The header, the count of the one transaction and the coinbase.
    template.sizelimit =
        (Header::SIZE + 1 + prefix_length + EXTRANONCE_SEPARATOR.len() + suffix_length) as u64;
    let prepared = test_bch_prepared_for_template(template);

    let chosen = prepared.for_miner(Some(1_000), None).unwrap().unwrap();

    assert_eq!(
        chosen.coinbase_part_lengths(),
        (prefix_length, suffix_length)
    );
}
