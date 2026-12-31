use super::*;
use crate::accounting::OutputPair;
use crate::shares::band::heavier_job_band;
use crate::shares::validation::MAX_UNCLES;
use crate::stratum::work::block_template::BlockTemplate;
use crate::stratum::work::difficulty::validate::build_coinbase_from_components;
use crate::stratum::work::gbt::compute_merkle_root_from_branches;
#[cfg(feature = "stratum-v1")]
use crate::stratum::work::tracker::JobId;
use crate::stratum::work::tracker::start_tracker_actor;
use crate::test_utils::make_test_share_address;
use crate::test_utils::make_test_share_program;
use crate::test_utils::test_bch_prepared;
use crate::test_utils::test_bch_prepared_with_targets;
use crate::test_utils::test_bch_prepared_with_tokens;
use crate::test_utils::test_coinbase_transaction;
use crate::test_utils::test_merge_token_set;
use bitcoin::Address;
use bitcoin::{
    Amount, CompressedPublicKey, Network, OutPoint, ScriptBuf, Sequence, Transaction, TxIn, TxOut,
    Txid, Witness, absolute,
};
use p2poolv2_wallet::payout_address::PayoutAddress;
use p2poolv2_wallet::share_owner::ShareOwner;

#[test]
fn bch_job_token_roundtrips_all_terms_within_the_wire_budget() {
    let mut prepared = Arc::try_unwrap(test_bch_prepared()).ok().unwrap();
    prepared.uncles = vec![BlockHash::from_byte_array([0x44; 32]); MAX_UNCLES];
    prepared.commitment_prefix = build_commitment_prefix(
        prepared.prev_share_blockhash,
        &prepared.uncles,
        prepared.bits,
    );
    let payout = PayoutAddress::from(Address::p2pkh(
        bitcoin::PubkeyHash::from_byte_array([0x22; 20]),
        Network::Regtest,
    ));
    prepared.donation_address = Some(payout.clone());
    prepared.donation = Some(150);
    prepared.fee_address = Some(payout.clone());
    prepared.fee = Some(50);
    prepared.share_version = crate::shares::share_version::ShareVersion {
        version: 1,
        desired_version: 3,
    };
    prepared.band_cap = 4096;
    prepared.weak_ratio = 256_000;
    let token = prepared
        .mining_job_token_at_level([9; 32], 1234, 6)
        .unwrap();
    assert!(token.len() <= 255);
    assert_eq!(
        token[0], 5,
        "token layout 5 carries the band cap, the payout level and the weak ratio"
    );
    let mut old_layout = token.clone();
    old_layout[0] = 4;
    assert!(
        ShareCommitment::from_mining_job_token(
            &old_layout,
            payout.clone(),
            ShareOwner::CashP2pkh([0x22; 20])
        )
        .is_err()
    );
    let commitment = ShareCommitment::from_mining_job_token(
        &token,
        payout.clone(),
        ShareOwner::CashP2pkh([0x22; 20]),
    )
    .unwrap();
    assert_eq!(
        commitment.prev_share_blockhash,
        prepared.prev_share_blockhash
    );
    assert_eq!(commitment.uncles, prepared.uncles);
    assert_eq!(commitment.time, 1234);
    assert_eq!(commitment.bits, prepared.bits);
    assert_eq!(commitment.donation_address, Some(payout.clone()));
    assert_eq!(commitment.fee_address, Some(payout.clone()));
    assert_eq!(commitment.donation, Some(150));
    assert_eq!(commitment.fee, Some(50));
    assert_eq!(commitment.share_version, prepared.share_version);
    assert_eq!(commitment.band_cap, 4096);
    assert_eq!(commitment.payout_level, 6);
    assert_eq!(commitment.asert_bits, prepared.bits);
    assert_eq!(commitment.wanted_bits, prepared.bits);
    assert_eq!(commitment.weak_ratio, 256_000);
    assert_eq!(commitment.weak_count, 0);
    let mut trailing = token.clone();
    trailing.push(0);
    assert!(
        ShareCommitment::from_mining_job_token(
            &trailing,
            payout.clone(),
            ShareOwner::CashP2pkh([0x22; 20])
        )
        .is_err()
    );
    let mut excess_uncles = token;
    excess_uncles[65] = (MAX_UNCLES + 1) as u8;
    assert!(
        ShareCommitment::from_mining_job_token(
            &excess_uncles,
            payout,
            ShareOwner::CashP2pkh([0x22; 20])
        )
        .is_err()
    );
}

fn test_template() -> BlockTemplate {
    let data =
        include_str!("../../../../../p2poolv2_tests/test_data/gbt/regtest/ckpool/one-txn/gbt.json");
    serde_json::from_str(data).expect("Failed to parse BlockTemplate")
}

fn test_address() -> PayoutAddress {
    let miner_pubkey: CompressedPublicKey =
        "020202020202020202020202020202020202020202020202020202020202020202"
            .parse()
            .unwrap();
    Address::p2wpkh(&miner_pubkey, Network::Signet).into()
}

fn test_output_distribution(template: &BlockTemplate) -> Vec<OutputPair> {
    vec![OutputPair {
        address: test_address(),
        amount: bitcoin::Amount::from_sat(template.coinbasevalue),
    }]
}

fn test_notify_params_builder(
    template: Arc<BlockTemplate>,
    clean_jobs: bool,
) -> PreparedNotifyParamsBuilder {
    let output_distribution = test_output_distribution(&template);
    PreparedNotifyParamsBuilder::new(template, output_distribution, b"test_pool", clean_jobs)
        .bits(CompactTarget::from_consensus(0x1d00ffff))
}

/// A share transaction of `size` bytes or slightly more, distinct for
/// each `byte`.
fn share_transaction_of_size(byte: u8, size: usize) -> ShareTransaction {
    ShareTransaction(Transaction {
        version: Version::TWO,
        lock_time: absolute::LockTime::ZERO,
        input: vec![TxIn {
            previous_output: OutPoint::new(Txid::from_byte_array([byte; 32]), 0),
            script_sig: ScriptBuf::new(),
            sequence: Sequence::MAX,
            witness: Witness::new(),
        }],
        output: vec![TxOut {
            value: Amount::from_sat(1_000),
            script_pubkey: ScriptBuf::from_bytes(vec![byte; size]),
        }],
    })
}

#[test]
fn share_transactions_past_the_block_size_limit_are_dropped_from_the_end() {
    let first = share_transaction_of_size(1, 90_000);
    let second = share_transaction_of_size(2, 90_000);
    let third = share_transaction_of_size(3, 90_000);

    let kept = fit_share_transactions(
        vec![first.clone(), second.clone(), third],
        &test_coinbase_transaction(1),
        true,
    );

    assert_eq!(kept, vec![first, second]);
}

/// On Bitcoin Cash a large bitcoin coinbase does not take the share
/// transactions' room: it has its own limit.
#[test]
fn a_bitcoin_cash_coinbase_leaves_the_share_transactions_their_room() {
    let first = share_transaction_of_size(1, 90_000);
    let second = share_transaction_of_size(2, 90_000);
    let large_coinbase = Transaction {
        version: bitcoin::transaction::Version::TWO,
        lock_time: bitcoin::absolute::LockTime::ZERO,
        input: Vec::new(),
        output: vec![TxOut {
            value: Amount::ZERO,
            script_pubkey: ScriptBuf::from_bytes(vec![0; 500_000]),
        }],
    };

    let bitcoin_cash =
        fit_share_transactions(vec![first.clone(), second.clone()], &large_coinbase, false);
    let bitcoin = fit_share_transactions(vec![first.clone(), second], &large_coinbase, true);

    assert_eq!(bitcoin_cash.len(), 2);
    assert!(bitcoin.is_empty());
}

#[test]
fn share_transactions_within_the_block_size_limit_are_all_kept() {
    let first = share_transaction_of_size(1, 1_000);
    let second = share_transaction_of_size(2, 1_000);

    let kept = fit_share_transactions(
        vec![first.clone(), second.clone()],
        &test_coinbase_transaction(1),
        true,
    );

    assert_eq!(kept, vec![first, second]);
}

#[tokio::test]
async fn a_job_without_share_transactions_commits_to_the_empty_root() {
    let prepared = test_bch_prepared();
    let tracker = start_tracker_actor();
    let payout = PayoutAddress::from(Address::p2pkh(
        bitcoin::PubkeyHash::from_byte_array([1; 20]),
        Network::Regtest,
    ));

    let (job_id, _) = insert_miner_job(
        &prepared,
        Some(&payout),
        Some(ShareOwner::CashP2pkh([9; 20])),
        None,
        None,
        &tracker,
    );

    let job = tracker.get_job(job_id).unwrap();
    assert!(job.share_transactions.is_empty());
    assert_eq!(
        job.share_commitment.unwrap().share_witness_root,
        compute_witness_root(&[])
    );
}

/// A heavier miner's job commits to its own bits and band, and the digest
/// its coinbase carries is the hash of the commitment it stores, as a peer
/// rebuilds it from the share header.
#[tokio::test]
async fn a_heavier_job_commits_to_its_own_bits_and_band() {
    let prepared = test_bch_prepared();
    let tracker = start_tracker_actor();
    let payout = PayoutAddress::from(Address::p2pkh(
        bitcoin::PubkeyHash::from_byte_array([1; 20]),
        Network::Regtest,
    ));
    let job_band = heavier_job_band(prepared.bits(), 4096, 2 * u64::from(BAND_CAP_UNIT));

    let (job_id, coinbase2) = insert_miner_job(
        &prepared,
        Some(&payout),
        Some(ShareOwner::CashP2pkh([9; 20])),
        Some(job_band),
        None,
        &tracker,
    );

    let commitment = tracker.get_job(job_id).unwrap().share_commitment.unwrap();
    assert_ne!(job_band.bits, prepared.bits());
    assert_eq!(commitment.bits, job_band.bits);
    assert_eq!(commitment.wanted_bits, job_band.wanted_bits);
    assert_eq!(commitment.asert_bits, prepared.bits());
    assert_eq!(commitment.band_cap, prepared.band_cap());
    assert!(
        coinbase2
            .to_hex()
            .contains(&hex::encode(commitment.hash().as_byte_array()))
    );
}

/// A job at the minimum digests the same bytes as its stored commitment
/// too, with the template's band.
#[tokio::test]
async fn a_job_at_the_minimum_commits_to_the_templates_band() {
    let prepared = test_bch_prepared();
    let tracker = start_tracker_actor();
    let payout = PayoutAddress::from(Address::p2pkh(
        bitcoin::PubkeyHash::from_byte_array([1; 20]),
        Network::Regtest,
    ));

    let (job_id, coinbase2) = insert_miner_job(
        &prepared,
        Some(&payout),
        Some(ShareOwner::CashP2pkh([9; 20])),
        None,
        None,
        &tracker,
    );

    let commitment = tracker.get_job(job_id).unwrap().share_commitment.unwrap();
    assert_eq!(commitment.bits, prepared.bits());
    assert_eq!(commitment.wanted_bits, prepared.bits());
    assert_eq!(commitment.asert_bits, prepared.bits());
    assert_eq!(commitment.payout_level, prepared.payout_level());
    assert!(
        coinbase2
            .to_hex()
            .contains(&hex::encode(commitment.hash().as_byte_array()))
    );
}

/// A miner's own payout level replaces the node's in its job's commitment,
/// and the digest its coinbase carries is the hash of the commitment it
/// stores, as a peer rebuilds it from the share header.
#[tokio::test]
async fn a_job_commits_to_its_miners_own_payout_level() {
    let prepared = test_bch_prepared();
    let tracker = start_tracker_actor();
    let payout = PayoutAddress::from(Address::p2pkh(
        bitcoin::PubkeyHash::from_byte_array([1; 20]),
        Network::Regtest,
    ));

    let (job_id, coinbase2) = insert_miner_job(
        &prepared,
        Some(&payout),
        Some(ShareOwner::CashP2pkh([9; 20])),
        None,
        Some(2),
        &tracker,
    );

    let commitment = tracker.get_job(job_id).unwrap().share_commitment.unwrap();
    assert_ne!(prepared.payout_level(), 2);
    assert_eq!(commitment.payout_level, 2);
    assert_eq!(commitment.bits, prepared.bits());
    assert!(
        coinbase2
            .to_hex()
            .contains(&hex::encode(commitment.hash().as_byte_array()))
    );
}

/// A heavier job at a miner's own level carries both.
#[tokio::test]
async fn a_heavier_job_commits_to_its_band_and_its_miners_payout_level() {
    let prepared = test_bch_prepared();
    let tracker = start_tracker_actor();
    let payout = PayoutAddress::from(Address::p2pkh(
        bitcoin::PubkeyHash::from_byte_array([1; 20]),
        Network::Regtest,
    ));
    let job_band = heavier_job_band(prepared.bits(), 4096, 2 * u64::from(BAND_CAP_UNIT));

    let (job_id, coinbase2) = insert_miner_job(
        &prepared,
        Some(&payout),
        Some(ShareOwner::CashP2pkh([9; 20])),
        Some(job_band),
        Some(7),
        &tracker,
    );

    let commitment = tracker.get_job(job_id).unwrap().share_commitment.unwrap();
    assert_eq!(commitment.bits, job_band.bits);
    assert_eq!(commitment.payout_level, 7);
    assert!(
        coinbase2
            .to_hex()
            .contains(&hex::encode(commitment.hash().as_byte_array()))
    );
}

/// A job carrying the template's weak shares commits to their count, how
/// many of them ask, their root and the template's weak ratio, and the digest
/// its coinbase carries is the hash of the commitment it stores, on a heavier
/// job too, whose band replaces the template's in the suffix.
#[tokio::test]
async fn jobs_commit_to_the_weak_shares_the_template_carries() {
    let weak_share = WeakShare {
        header: crate::test_utils::TestShareBlockBuilder::new()
            .share_owner(ShareOwner::CashP2pkh([0x33; 20]))
            .build()
            .header,
        coinbase_script_sig: bitcoin::ScriptBuf::new(),
        coinbase_value: 1,
        merkle_branch: Vec::new(),
    };
    let base = test_bch_prepared();
    let prepared = PreparedNotifyParamsBuilder::new(
        Arc::clone(base.template()),
        build_pplns_outputs(
            base.template().coinbasevalue,
            base.pplns_weights().unwrap(),
            &None,
            None,
            &None,
            None,
            base.payout_split,
        )
        .unwrap(),
        b"P2Poolv2",
        true,
    )
    .payout_split(base.payout_split)
    .bits(base.bits())
    .include_merge_mining(true)
    .weak_shares(256_000, vec![weak_share.clone()], 1)
    .build()
    .unwrap();
    let tracker = start_tracker_actor();
    let payout = PayoutAddress::from(Address::p2pkh(
        bitcoin::PubkeyHash::from_byte_array([1; 20]),
        Network::Regtest,
    ));
    let job_band = heavier_job_band(prepared.bits(), 4096, 2 * u64::from(BAND_CAP_UNIT));

    let (minimum_job, minimum_coinbase2) = insert_miner_job(
        &prepared,
        Some(&payout),
        Some(ShareOwner::CashP2pkh([9; 20])),
        None,
        None,
        &tracker,
    );
    let (heavier_job, heavier_coinbase2) = insert_miner_job(
        &prepared,
        Some(&payout),
        Some(ShareOwner::CashP2pkh([9; 20])),
        Some(job_band),
        None,
        &tracker,
    );

    let minimum = tracker.get_job(minimum_job).unwrap();
    let minimum_commitment = minimum.share_commitment.clone().unwrap();
    assert_eq!(minimum_commitment.weak_ratio, 256_000);
    assert_eq!(minimum_commitment.weak_count, 1);
    assert_eq!(minimum_commitment.weak_asking, 1);
    assert_eq!(
        minimum_commitment.weak_root,
        weak_root(std::slice::from_ref(&weak_share))
    );
    assert_eq!(minimum.weak_shares.as_ref(), &[weak_share]);
    assert!(
        minimum_coinbase2
            .to_hex()
            .contains(&hex::encode(minimum_commitment.hash().as_byte_array()))
    );
    let heavier_commitment = tracker
        .get_job(heavier_job)
        .unwrap()
        .share_commitment
        .unwrap();
    assert_eq!(heavier_commitment.weak_count, 1);
    assert_eq!(heavier_commitment.weak_asking, 1);
    assert!(
        heavier_coinbase2
            .to_hex()
            .contains(&hex::encode(heavier_commitment.hash().as_byte_array()))
    );
}

/// The number asking counts the weak shares a share carries: the builder
/// refuses more asking than carried, and a list it would have to cut to fit
/// one share, of which it could not tell how many still ask.
#[test]
fn the_builder_refuses_weak_shares_whose_number_asking_it_cannot_keep() {
    let weak_share = WeakShare {
        header: crate::test_utils::TestShareBlockBuilder::new()
            .share_owner(ShareOwner::CashP2pkh([0x33; 20]))
            .build()
            .header,
        coinbase_script_sig: bitcoin::ScriptBuf::new(),
        coinbase_value: 1,
        merkle_branch: Vec::new(),
    };

    let more_asking_than_carried = checked_weak_shares(vec![weak_share.clone()], 2);
    let more_than_fit = checked_weak_shares(vec![weak_share.clone(); WEAK_CAP + 1], 0);
    let more_than_the_asks_allow = checked_weak_shares(vec![weak_share.clone(); 65], 1);
    let a_full_share = checked_weak_shares(vec![weak_share; WEAK_CAP], WEAK_CAP as u16);

    assert!(more_asking_than_carried.is_err());
    assert!(more_than_fit.is_err());
    let error = more_than_the_asks_allow.unwrap_err();
    assert!(
        error.message.contains("more than the 64 they allow"),
        "{}",
        error.message
    );
    assert_eq!(a_full_share.unwrap().len(), WEAK_CAP);
}

/// A job at the minimum that asks for an easier weak target commits the
/// minimum with its easier wanted bits, still makes weak shares, and its
/// coinbase carries the hash of the commitment it stores.
#[tokio::test]
async fn a_job_that_asks_commits_its_easier_wanted_bits_at_the_minimum() {
    let mut prepared = Arc::try_unwrap(test_bch_prepared()).ok().unwrap();
    let weak_target = Target::from_compact(CompactTarget::from_consensus(0x1d00_ffff));
    prepared.weak_target = Some(weak_target);
    let tracker = start_tracker_actor();
    let payout = PayoutAddress::from(Address::p2pkh(
        bitcoin::PubkeyHash::from_byte_array([1; 20]),
        Network::Regtest,
    ));
    let asking_band = JobBand {
        bits: prepared.bits(),
        wanted_bits: CompactTarget::from_consensus(0x1e00_ffff),
    };

    let (job_id, coinbase2) = insert_miner_job(
        &prepared,
        Some(&payout),
        Some(ShareOwner::CashP2pkh([9; 20])),
        Some(asking_band),
        None,
        &tracker,
    );

    let job = tracker.get_job(job_id).unwrap();
    let commitment = job.share_commitment.clone().unwrap();
    assert_eq!(commitment.bits, prepared.bits());
    assert_eq!(commitment.asert_bits, prepared.bits());
    assert_eq!(
        commitment.wanted_bits,
        CompactTarget::from_consensus(0x1e00_ffff)
    );
    assert_eq!(job.weak_target, Some(weak_target));
    assert!(
        coinbase2
            .to_hex()
            .contains(&hex::encode(commitment.hash().as_byte_array()))
    );
}

/// Only a job at the minimum makes weak shares: it keeps the template's
/// weak target, a heavier job none.
#[tokio::test]
async fn only_a_job_at_the_minimum_has_a_weak_target() {
    let mut prepared = Arc::try_unwrap(test_bch_prepared()).ok().unwrap();
    let weak_target = Target::from_compact(CompactTarget::from_consensus(0x1d00_ffff));
    prepared.weak_target = Some(weak_target);
    let tracker = start_tracker_actor();
    let payout = PayoutAddress::from(Address::p2pkh(
        bitcoin::PubkeyHash::from_byte_array([1; 20]),
        Network::Regtest,
    ));
    let job_band = heavier_job_band(prepared.bits(), 4096, 2 * u64::from(BAND_CAP_UNIT));

    let (minimum_job, _) = insert_miner_job(
        &prepared,
        Some(&payout),
        Some(ShareOwner::CashP2pkh([9; 20])),
        None,
        None,
        &tracker,
    );
    let (heavier_job, _) = insert_miner_job(
        &prepared,
        Some(&payout),
        Some(ShareOwner::CashP2pkh([9; 20])),
        Some(job_band),
        None,
        &tracker,
    );

    assert_eq!(
        tracker.get_job(minimum_job).unwrap().weak_target,
        Some(weak_target)
    );
    assert_eq!(tracker.get_job(heavier_job).unwrap().weak_target, None);
}

/// A heavier miner the band cap holds at the minimum mines at the minimum,
/// and its shares are credited at the weak work, so its job makes weak
/// shares too.
#[tokio::test]
async fn a_heavier_job_held_at_the_minimum_has_the_weak_target() {
    let mut prepared = Arc::try_unwrap(test_bch_prepared()).ok().unwrap();
    let weak_target = Target::from_compact(CompactTarget::from_consensus(0x1d00_ffff));
    prepared.weak_target = Some(weak_target);
    let tracker = start_tracker_actor();
    let payout = PayoutAddress::from(Address::p2pkh(
        bitcoin::PubkeyHash::from_byte_array([1; 20]),
        Network::Regtest,
    ));
    let held_band = heavier_job_band(prepared.bits(), BAND_CAP_UNIT, 2 * u64::from(BAND_CAP_UNIT));

    let (job_id, _) = insert_miner_job(
        &prepared,
        Some(&payout),
        Some(ShareOwner::CashP2pkh([9; 20])),
        Some(held_band),
        None,
        &tracker,
    );

    assert_eq!(held_band.bits, prepared.bits());
    assert_ne!(held_band.wanted_bits, prepared.bits());
    assert_eq!(
        tracker.get_job(job_id).unwrap().weak_target,
        Some(weak_target)
    );
}

/// On a job at the minimum a miner is held at the weak difficulty, 4 here,
/// and not at the share difficulty, 1164: every hash between the two is a
/// weak share it is credited for, and its device keeps back what misses the
/// difficulty it was given.
#[test]
fn a_miner_at_the_minimum_is_held_at_the_weak_difficulty() {
    let prepared = test_bch_prepared_with_targets(
        CompactTarget::from_consensus(0x1b38_4bd7),
        CompactTarget::from_consensus(0x1c38_4bd7),
    )
    .build()
    .unwrap();

    assert_eq!(
        prepared.session_ceiling_difficulty(None, Some(1.0e11)),
        Some(4)
    );
}

/// A miner that would hand in more than 32 hashes a second at the weak
/// difficulty, 4 here, is held where it hands in 32: no more than that many
/// weak shares a second fit the shares of the whole pool.
#[test]
fn a_fast_miner_at_the_minimum_is_held_at_32_submissions_a_second() {
    let prepared = test_bch_prepared_with_targets(
        CompactTarget::from_consensus(0x1b38_4bd7),
        CompactTarget::from_consensus(0x1c38_4bd7),
    )
    .build()
    .unwrap();
    let one_difficulty = 32.0 * 4_294_967_296.0;

    assert_eq!(
        prepared.session_ceiling_difficulty(None, Some(4.0 * one_difficulty)),
        Some(4)
    );
    assert_eq!(
        prepared.session_ceiling_difficulty(None, Some(5.0 * one_difficulty)),
        Some(5)
    );
}

/// Difficulties are whole numbers. A miner between two of them is held at the
/// upper one, since it would hand in more than 32 hashes a second at the
/// lower.
#[test]
fn a_miner_between_two_difficulties_is_held_at_the_upper_one() {
    let prepared = test_bch_prepared_with_targets(
        CompactTarget::from_consensus(0x1b38_4bd7),
        CompactTarget::from_consensus(0x1c38_4bd7),
    )
    .build()
    .unwrap();
    let one_difficulty = 32.0 * 4_294_967_296.0;

    assert_eq!(
        prepared.session_ceiling_difficulty(None, Some(4.01 * one_difficulty)),
        Some(5)
    );
}

/// However fast a miner is, it is never held above the share difficulty,
/// 1164 here, so it hands in every share.
#[test]
fn no_miner_is_held_above_the_share_difficulty() {
    let prepared = test_bch_prepared_with_targets(
        CompactTarget::from_consensus(0x1b38_4bd7),
        CompactTarget::from_consensus(0x1c38_4bd7),
    )
    .build()
    .unwrap();
    let one_difficulty = 32.0 * 4_294_967_296.0;

    assert_eq!(
        prepared.session_ceiling_difficulty(None, Some(1163.0 * one_difficulty)),
        Some(1163)
    );
    assert_eq!(
        prepared.session_ceiling_difficulty(None, Some(1164.0 * one_difficulty)),
        Some(1164)
    );
    assert_eq!(
        prepared.session_ceiling_difficulty(None, Some(1165.0 * one_difficulty)),
        Some(1164)
    );
}

/// While the hashrate of a miner is not known it is held at the share
/// difficulty: at the weak difficulty a big device would send thousands of
/// submissions a second until the node has measured it.
#[test]
fn a_miner_of_unknown_hashrate_is_held_at_the_share_difficulty() {
    let prepared = test_bch_prepared_with_targets(
        CompactTarget::from_consensus(0x1b38_4bd7),
        CompactTarget::from_consensus(0x1c38_4bd7),
    )
    .build()
    .unwrap();

    assert_eq!(prepared.session_ceiling_difficulty(None, None), Some(1164));
}

/// A heavier job, of twice the work of the minimum here, is credited only
/// for shares that meet its own bits, so its miner is held at its own share
/// difficulty, whatever its hashrate.
#[test]
fn a_miner_on_a_heavier_job_is_held_at_that_jobs_share_difficulty() {
    let prepared = test_bch_prepared_with_targets(
        CompactTarget::from_consensus(0x1b38_4bd7),
        CompactTarget::from_consensus(0x1c38_4bd7),
    )
    .build()
    .unwrap();
    let job_band = heavier_job_band(prepared.bits(), 4096, 2 * u64::from(BAND_CAP_UNIT));

    assert_eq!(
        prepared.session_ceiling_difficulty(Some(job_band), Some(1.0e11)),
        Some(2328)
    );
    assert_eq!(
        prepared.session_ceiling_difficulty(Some(job_band), None),
        Some(2328)
    );
}

/// A job at the minimum that asks for an easier weak target makes weak
/// shares as any other job there, and holds its miner where they do.
#[test]
fn a_miner_whose_job_asks_is_held_at_the_weak_difficulty() {
    let prepared = test_bch_prepared_with_targets(
        CompactTarget::from_consensus(0x1b38_4bd7),
        CompactTarget::from_consensus(0x1c38_4bd7),
    )
    .build()
    .unwrap();
    let asking_band = JobBand {
        bits: prepared.bits(),
        wanted_bits: CompactTarget::from_consensus(0x1d00_ffff),
    };

    assert_eq!(
        prepared.session_ceiling_difficulty(Some(asking_band), Some(1.0e11)),
        Some(4)
    );
}

/// Without a weak target, as on Bitcoin, only full shares are credited, so
/// every miner is held at the share difficulty.
#[test]
fn without_a_weak_target_a_miner_is_held_at_the_share_difficulty() {
    let mut prepared = Arc::try_unwrap(test_bch_prepared()).ok().unwrap();
    prepared.bits = CompactTarget::from_consensus(0x1b38_4bd7);

    assert!(prepared.weak_target().is_none());
    assert_eq!(
        prepared.session_ceiling_difficulty(None, Some(1.0e11)),
        Some(1164)
    );
}

/// The lengths a channel checks before it builds a job are the lengths of
/// every miner's job: only the timestamp and commitment differ, not in size.
#[tokio::test]
async fn coinbase_part_lengths_are_the_lengths_of_each_miners_job() {
    let prepared = test_bch_prepared();
    let tracker = start_tracker_actor();

    let jobs: Vec<JobDetails> = (1..=3u8)
        .map(|byte| {
            let payout = PayoutAddress::from(Address::p2pkh(
                bitcoin::PubkeyHash::from_byte_array([byte; 20]),
                Network::Regtest,
            ));
            let (job_id, _) = insert_miner_job(
                &prepared,
                Some(&payout),
                Some(ShareOwner::CashP2pkh([byte; 20])),
                None,
                None,
                &tracker,
            );
            tracker.get_job(job_id).unwrap()
        })
        .collect();

    let (prefix_length, suffix_length) = prepared.coinbase_part_lengths();
    for job in jobs {
        assert_eq!(job.coinbase1.len() / 2, prefix_length);
        assert_eq!(job.coinbase2.to_hex().len() / 2, suffix_length);
    }
}

#[cfg(feature = "stratum-v1")]
#[test]
fn test_prepare_notify_params_produces_valid_json() {
    let template = Arc::new(test_template());
    let prepared = test_notify_params_builder(template, false)
        .build()
        .expect("build should succeed");

    // Verify the JSON is parseable
    let parsed: serde_json::Value =
        serde_json::from_str(&prepared.json_template).expect("JSON should be valid");
    assert_eq!(parsed["method"], "mining.notify");
    let params = parsed["params"].as_array().expect("params should be array");
    assert_eq!(params.len(), 9);

    // Verify offsets are within bounds
    assert!(prepared.job_id_offset + 16 <= prepared.json_template.len());
    assert!(
        prepared.coinbase2_offset + prepared.coinbase2_placeholder_len
            <= prepared.json_template.len()
    );
}

#[test]
fn bch_job_rejects_a_coinbase_that_exceeds_the_block_limit() {
    let mut template: BlockTemplate = serde_json::from_str(include_str!(
        "../../../../../bitcoindrpc/test_data/bchn-regtest-template.json"
    ))
    .unwrap();
    template.sizelimit = 81;
    template.validate_bch().unwrap();
    let distribution = vec![OutputPair {
        address: Address::p2pkh(bitcoin::PubkeyHash::all_zeros(), Network::Regtest).into(),
        amount: bitcoin::Amount::from_sat(template.coinbasevalue),
    }];
    let result =
        PreparedNotifyParamsBuilder::new(Arc::new(template), distribution, b"test_pool", true)
            .include_merge_mining(true)
            .build();
    assert!(result.err().unwrap().message.contains("block size limit"));
}

#[cfg(feature = "stratum-v1")]
#[tokio::test]
async fn test_build_notify_from_prepared_produces_valid_notify() {
    let template = Arc::new(test_template());
    let address = test_address();
    let tracker_handle = start_tracker_actor();

    let prepared = test_notify_params_builder(template, false)
        .build()
        .expect("build should succeed");

    let notify_json = build_notify_from_prepared(
        &prepared,
        Some(&address),
        Some(p2poolv2_wallet::share_owner::ShareOwner::Taproot(
            make_test_share_address(1, bitcoin::Network::Signet).witness_program(),
        )),
        &tracker_handle,
    )
    .expect("build_notify_from_prepared should succeed");

    // Verify the result is valid JSON
    let parsed: serde_json::Value =
        serde_json::from_str(&notify_json).expect("notify JSON should be valid");
    assert_eq!(parsed["method"], "mining.notify");

    // Verify job_id was filled in (not zeros)
    let params = parsed["params"].as_array().unwrap();
    let job_id_str = params[0].as_str().unwrap();
    assert_ne!(job_id_str, "0000000000000000");

    // Verify job was inserted in tracker by parsing the job_id from JSON
    let job_id = JobId(u64::from_str_radix(job_id_str, 16).unwrap());
    let job_details = tracker_handle.get_job(job_id);
    assert!(job_details.is_some());

    // Verify commitment was stored with correct miner address
    let details = job_details.unwrap();
    let commitment = details.share_commitment.as_ref().unwrap();
    assert_eq!(commitment.miner_bitcoin_address, address);
    assert_eq!(commitment.prev_share_blockhash, BlockHash::all_zeros());

    // Verify merkle branches were stored in job details (1 branch for 1-txn template)
    assert_eq!(
        details.template_merkle_branches.len(),
        1,
        "Expected 1 merkle branch for 1-txn template"
    );
}

#[tokio::test]
async fn test_commitment_hash_matches_struct_hash() {
    let template = Arc::new(test_template());
    let address = test_address();
    let bits = CompactTarget::from_consensus(0x1d00ffff);
    let tracker_handle = start_tracker_actor();

    let prepared = test_notify_params_builder(template, false)
        .build()
        .expect("build should succeed");

    let (job_id, _coinbase2) = insert_miner_job(
        &prepared,
        Some(&address),
        Some(p2poolv2_wallet::share_owner::ShareOwner::Taproot(
            make_test_share_address(1, bitcoin::Network::Signet).witness_program(),
        )),
        None,
        None,
        &tracker_handle,
    );
    let details = tracker_handle.get_job(job_id).unwrap();
    let commitment = details.share_commitment.as_ref().unwrap();

    // Build the same commitment directly using the fresh time that
    // insert_miner_job stored in the tracker.
    let direct_commitment = ShareCommitment {
        bch_coinbase: None,
        pool_merge_mining: None,
        share_version: crate::shares::share_version::ShareVersion::CURRENT,
        asert_bits: CompactTarget::default(),
        wanted_bits: CompactTarget::default(),
        band_cap: 0,
        payout_level: 0,
        coinbase_limit: CoinbaseLimit::NONE,
        weak_ratio: 0,
        weak_count: 0,
        weak_asking: 0,
        weak_root: crate::shares::weak::empty_weak_root(),
        prev_share_blockhash: BlockHash::all_zeros(),
        uncles: Vec::new(),
        miner_bitcoin_address: address,
        miner_address: make_test_share_program(1).into(),
        share_witness_root: compute_witness_root(&[]),
        bits,
        time: commitment.time,
        donation_address: None,
        donation: None,
        fee_address: None,
        fee: None,
    };

    assert_eq!(commitment.hash(), direct_commitment.hash());
}

#[test]
fn test_different_addresses_produce_different_hashes() {
    let template = Arc::new(test_template());
    let prepared = test_notify_params_builder(template, false)
        .build()
        .expect("build should succeed");

    let address1 = test_address();
    let other_pubkey: CompressedPublicKey =
        "02ac493f2130ca56cb5c3a559860cef9a84f90b5a85dfe4ec6e6067eeee17f4d2d"
            .parse()
            .unwrap();
    let address2 = PayoutAddress::from(Address::p2wpkh(&other_pubkey, Network::Signet));
    let share_address = make_test_share_program(1);

    let time = 1_700_000_000;
    let hash1 = get_commitment_hex(
        &prepared.commitment_prefix,
        time,
        &prepared.commitment_suffix,
        Some(&address1),
        Some(share_address.into()),
    );
    let hash2 = get_commitment_hex(
        &prepared.commitment_prefix,
        time,
        &prepared.commitment_suffix,
        Some(&address2),
        Some(share_address.into()),
    );

    assert_ne!(
        hash1, hash2,
        "the bitcoin address must reach the commitment hash"
    );
}

/// Mirror of `test_different_addresses_produce_different_hashes`: hold the
/// bitcoin address fixed and vary the share address instead.
///
/// Both assert on the commitment hash rather than the notify JSON, because
/// the JSON carries a fresh job id and timestamp per call and so always
/// differs -- which would make either test pass even if the address were
/// ignored entirely.
/// The two callers of `commitment_digest` must agree: the notify path uses
/// a prefix and suffix pre-built per template, while `ShareCommitment::hash`
/// serializes its own fields per share. A miner mines the first and every
/// validator reconstructs the second, so a divergence means no share is
/// ever accepted.
#[test]
fn notify_hash_matches_share_commitment_hash() {
    let template = Arc::new(test_template());
    let prepared = test_notify_params_builder(template, false)
        .build()
        .expect("build should succeed");

    let bitcoin_address = test_address();
    let share_address = make_test_share_program(1);
    let share_witness_root = compute_witness_root(&[]);
    let time = 1_700_000_000;

    let from_notify = get_commitment_hex(
        &prepared.commitment_prefix,
        time,
        &prepared.commitment_suffix,
        Some(&bitcoin_address),
        Some(share_address.into()),
    );

    let commitment = ShareCommitment {
        bch_coinbase: None,
        pool_merge_mining: None,
        share_version: crate::shares::share_version::ShareVersion::CURRENT,
        asert_bits: CompactTarget::default(),
        wanted_bits: CompactTarget::default(),
        band_cap: 0,
        payout_level: 0,
        coinbase_limit: CoinbaseLimit::NONE,
        weak_ratio: 0,
        weak_count: 0,
        weak_asking: 0,
        weak_root: crate::shares::weak::empty_weak_root(),
        prev_share_blockhash: prepared.prev_share_blockhash,
        uncles: prepared.uncles.clone(),
        miner_bitcoin_address: bitcoin_address,
        miner_address: share_address.into(),
        share_witness_root,
        bits: prepared.bits,
        time,
        donation_address: prepared.donation_address.clone(),
        donation: prepared.donation,
        fee_address: prepared.fee_address.clone(),
        fee: prepared.fee,
    };
    let from_struct = hex::encode(commitment.hash().as_byte_array());

    assert_eq!(from_notify, from_struct);
}

#[test]
fn test_different_share_addresses_produce_different_hashes() {
    let template = Arc::new(test_template());
    let prepared = test_notify_params_builder(template, false)
        .build()
        .expect("build should succeed");

    let bitcoin_address = test_address();
    let share_address1 = make_test_share_program(1);
    let share_address2 = make_test_share_program(2);
    assert_ne!(share_address1, share_address2);

    let time = 1_700_000_000;
    let hash1 = get_commitment_hex(
        &prepared.commitment_prefix,
        time,
        &prepared.commitment_suffix,
        Some(&bitcoin_address),
        Some(share_address1.into()),
    );
    let hash2 = get_commitment_hex(
        &prepared.commitment_prefix,
        time,
        &prepared.commitment_suffix,
        Some(&bitcoin_address),
        Some(share_address2.into()),
    );

    assert_ne!(
        hash1, hash2,
        "the share address must reach the commitment hash"
    );
}

#[cfg(feature = "stratum-v1")]
#[test]
fn test_placeholder_offsets_produce_correct_overwrite() {
    let template = Arc::new(test_template());
    let prepared = test_notify_params_builder(template, true)
        .build()
        .expect("build should succeed");

    // Manually overwrite placeholders and verify JSON remains valid
    let mut json = prepared.json_template.clone();
    let test_job_id = "abcdef0123456789";
    // Build a test coinbase2 of the correct length
    let test_coinbase2 = "f".repeat(prepared.coinbase2_placeholder_len);
    json.replace_range(
        prepared.job_id_offset..prepared.job_id_offset + 16,
        test_job_id,
    );
    json.replace_range(
        prepared.coinbase2_offset..prepared.coinbase2_offset + prepared.coinbase2_placeholder_len,
        &test_coinbase2,
    );

    let parsed: serde_json::Value =
        serde_json::from_str(&json).expect("Overwritten JSON should still be valid");
    let params = parsed["params"].as_array().unwrap();
    assert_eq!(params[0].as_str().unwrap(), test_job_id);
    // coinbase2 should be the test value
    let coinbase2 = params[3].as_str().unwrap();
    assert_eq!(coinbase2, test_coinbase2);
    // clean_jobs should be true
    assert!(params[8].as_bool().unwrap());
}

#[tokio::test]
async fn test_insert_miner_job_with_none_address() {
    let template = Arc::new(test_template());
    let tracker_handle = start_tracker_actor();

    let prepared = test_notify_params_builder(template, false)
        .build()
        .expect("build should succeed");

    let (job_id, coinbase2) = insert_miner_job(&prepared, None, None, None, None, &tracker_handle);
    let coinbase2 = coinbase2.to_hex();

    // Verify nsecs and the commitment output were placed in coinbase2.
    // Format: "08" + 16 hex nsecs + middle + "6a20" + 64 hex hash + 8 hex locktime
    assert!(
        coinbase2.starts_with("08"),
        "coinbase2 should start with the nsecs push opcode"
    );
    let commitment_script_start = coinbase2.len() - 8 - 64 - 4;
    assert_eq!(
        &coinbase2[commitment_script_start..commitment_script_start + 4],
        "6a20",
        "coinbase2 should end with the OP_RETURN commitment output and locktime"
    );

    // Verify job was inserted in tracker with no share_commitment
    let details = tracker_handle
        .get_job(job_id)
        .expect("Job should be in tracker");
    assert!(
        details.share_commitment.is_none(),
        "share_commitment should be None for solo mode"
    );
}

#[test]
fn test_split_coinbase2_separates_middle_and_locktime() {
    let dummy_commitment_hash = hashes::sha256::Hash::from_byte_array([0xab_u8; 32]);
    let coinbase = build_bitcoin_coinbase_transaction(
        Version::TWO,
        &[OutputPair {
            address: test_address(),
            amount: bitcoin::Amount::from_sat(5_000_000_000),
        }],
        100,
        bitcoin::script::PushBytesBuf::from(&[0u8]),
        None,
        b"P2Poolv2",
        Some(dummy_commitment_hash),
        0,
        None,
    )
    .unwrap();
    let (_coinbase1, coinbase2) = split_coinbase(&coinbase).unwrap();
    let dummy_commitment_hex = hex::encode(dummy_commitment_hash.as_byte_array());

    let (middle, locktime) = split_coinbase2(&coinbase2, &dummy_commitment_hex).unwrap();

    assert_eq!(
        format!(
            "{}{}{dummy_commitment_hex}{locktime}",
            &coinbase2[..18],
            hex::encode(&middle)
        ),
        coinbase2
    );
    assert_eq!(locktime, hex::encode(99u32.to_le_bytes()));
    assert!(middle.ends_with(&[0x6a, 0x20]));
}

/// A coinbase without the commitment output cannot carry a per-miner
/// commitment, so the split refuses it rather than slicing payout bytes.
#[test]
fn test_split_coinbase2_rejects_coinbase_without_commitment_output() {
    let coinbase = build_bitcoin_coinbase_transaction(
        Version::TWO,
        &[OutputPair {
            address: test_address(),
            amount: bitcoin::Amount::from_sat(5_000_000_000),
        }],
        100,
        bitcoin::script::PushBytesBuf::from(&[0u8]),
        None,
        b"P2Poolv2",
        None,
        0,
        None,
    )
    .unwrap();
    let (_coinbase1, coinbase2) = split_coinbase(&coinbase).unwrap();

    let result = split_coinbase2(&coinbase2, &hex::encode([0xab_u8; 32]));

    assert!(result.is_err());
}

#[test]
fn test_split_coinbase2_rejects_short_coinbase2() {
    let result = split_coinbase2("08", &hex::encode([0xab_u8; 32]));
    assert!(result.unwrap_err().message.contains("too short"));
}

/// A P2PKH regtest payout to twenty `byte` bytes.
fn regtest_payout(byte: u8) -> PayoutAddress {
    Address::p2pkh(
        bitcoin::PubkeyHash::from_byte_array([byte; 20]),
        Network::Regtest,
    )
    .into()
}

/// The coinbase a miner hashes for a job, with zero extranonce bytes.
fn job_coinbase(job: &JobDetails) -> Transaction {
    crate::stratum::work::difficulty::validate::build_coinbase_from_components(
        &job.coinbase1,
        "00000000",
        "0000000000000000",
        &job.coinbase2,
    )
    .unwrap()
}

/// A job's merkle root is hashed over the parts it keeps, and is the one its
/// whole coinbase gives: here with the miner's own token root ahead of the
/// payouts every job shares, and an extranonce of twelve different bytes.
#[tokio::test]
async fn a_jobs_merkle_root_is_the_one_its_whole_coinbase_gives() {
    let prepared = test_bch_prepared_with_tokens(test_merge_token_set(), Some(100), None, None);
    let tracker_handle = start_tracker_actor();
    let (job_id, _) = insert_miner_job(
        &prepared,
        Some(&regtest_payout(0x12)),
        Some(ShareOwner::CashP2pkh([0x22; 20])),
        None,
        None,
        &tracker_handle,
    );
    let mut job = tracker_handle.get_job(job_id).unwrap();
    job.template_merkle_branches = vec![
        bitcoin::TxMerkleNode::from_byte_array([0x55; 32]),
        bitcoin::TxMerkleNode::from_byte_array([0x66; 32]),
    ];
    let coinbase = build_coinbase_from_components(
        &job.coinbase1,
        "01020304",
        "05060708090a0b0c",
        &job.coinbase2,
    )
    .unwrap();

    let merkle_root = job
        .merkle_root("01020304", &[5, 6, 7, 8, 9, 10, 11, 12])
        .unwrap();

    assert_eq!(
        merkle_root,
        compute_merkle_root_from_branches(coinbase.compute_txid(), &job.template_merkle_branches)
    );
}

/// Two miners on a node that merge-mines tokens hash coinbases that differ
/// in output 0: each carries the root of the miner's own leaves. The job's
/// share commitment names that root and its hash is the one the coinbase
/// commits to; the job keeps the leaves, which pay the miner, with the
/// node's donation and fee as the split's slots.
#[tokio::test]
async fn each_miner_s_job_carries_the_root_of_their_own_leaves() {
    let fee_address = regtest_payout(0xfe);
    let prepared = crate::test_utils::test_bch_prepared_with_tokens(
        crate::test_utils::test_merge_token_set(),
        Some(100),
        Some(fee_address.clone()),
        Some(100),
    );
    let tracker_handle = start_tracker_actor();
    let owner = ShareOwner::CashP2pkh([0x22; 20]);
    let first = regtest_payout(0x12);
    let second = regtest_payout(0x34);
    let (first_id, _) = insert_miner_job(
        &prepared,
        Some(&first),
        Some(owner),
        None,
        None,
        &tracker_handle,
    );
    let (second_id, _) = insert_miner_job(
        &prepared,
        Some(&second),
        Some(owner),
        None,
        None,
        &tracker_handle,
    );
    let first_job = tracker_handle.get_job(first_id).unwrap();
    let second_job = tracker_handle.get_job(second_id).unwrap();
    // Each has its own token root in output 0, and one copy of the payouts.
    assert!(
        first_job
            .coinbase2
            .shares_payouts_with(&second_job.coinbase2)
    );

    let first_tokens = first_job.merge_tokens.as_ref().unwrap();
    let first_coinbase = job_coinbase(&first_job);
    assert_eq!(
        MergeMiningCommitment::from_output(&first_coinbase.output[0]),
        Ok(first_tokens.commitment)
    );
    let commitment = first_job.share_commitment.as_ref().unwrap();
    assert_eq!(commitment.pool_merge_mining, Some(first_tokens.commitment));
    assert_eq!(
        first_coinbase
            .output
            .last()
            .unwrap()
            .script_pubkey
            .as_bytes()[2..],
        commitment.hash().to_byte_array()
    );
    assert_eq!(
        first_tokens.entries[0].leaf.payout_hash,
        hashes::sha256d::Hash::hash(first.script_pubkey().as_bytes()).to_byte_array()
    );
    let donation_script =
        crate::config::example_donation_address(crate::config::BitcoinCashNetwork::Regtest)
            .script_pubkey();
    assert_eq!(
        first_tokens.entries[0].split,
        TokenSplit {
            donation: SplitSlot::new(100, donation_script.as_bytes()).unwrap(),
            fee: SplitSlot::new(100, fee_address.script_pubkey().as_bytes()).unwrap(),
        }
    );

    let second_coinbase = job_coinbase(&second_job);
    let second_root = MergeMiningCommitment::from_output(&second_coinbase.output[0]).unwrap();
    assert_ne!(second_root.root, first_tokens.commitment.root);
    assert_eq!(
        (second_root.height, second_root.salt),
        (first_tokens.commitment.height, first_tokens.commitment.salt)
    );
    assert_eq!(first_coinbase.total_size(), second_coinbase.total_size());
}

/// The coinbase a miner hashes is the one a validator rebuilds from the
/// share's header: output 0 from its root, the payouts at the token share's
/// limit, and the rest from the coinbase's own fields.
#[tokio::test]
async fn a_miner_s_token_coinbase_is_the_one_a_validator_rebuilds() {
    let prepared = crate::test_utils::test_bch_prepared_with_tokens(
        crate::test_utils::test_merge_token_set(),
        Some(100),
        None,
        None,
    );
    let tracker_handle = start_tracker_actor();
    let payout = regtest_payout(0x12);
    let (job_id, _) = insert_miner_job(
        &prepared,
        Some(&payout),
        Some(ShareOwner::CashP2pkh([0x22; 20])),
        None,
        None,
        &tracker_handle,
    );
    let job = tracker_handle.get_job(job_id).unwrap();
    let coinbase = job_coinbase(&job);
    let commitment = job.share_commitment.as_ref().unwrap();
    let root = commitment.pool_merge_mining.unwrap();
    let payouts = prepared
        .declared_outputs(prepared.template().coinbasevalue, &root)
        .unwrap();
    let fields = crate::stratum::work::coinbase::parse_bitcoin_coinbase_fields(&coinbase).unwrap();

    let rebuilt = build_coinbase(
        Version::TWO,
        &payouts.outputs,
        prepared.template().height as i64,
        fields.aux_flags,
        None,
        b"P2Poolv2",
        Some(commitment.hash()),
        fields.nsecs,
        Some(&fields.extranonce),
        Some(root),
        payouts.tree_output().as_ref(),
    )
    .unwrap();

    assert_eq!(rebuilt, coinbase);
    check_bch_coinbase_limit(&coinbase, bch_split_for_commitment(&root)).unwrap();
}

/// A miner who chose no donation still mines the node's tokens: the rebuilt
/// params keep them, and the miner's leaves carry the fee alone.
#[tokio::test]
async fn a_miner_s_own_donation_changes_their_split() {
    let fee_address = regtest_payout(0xfe);
    let prepared = crate::test_utils::test_bch_prepared_with_tokens(
        crate::test_utils::test_merge_token_set(),
        Some(100),
        Some(fee_address.clone()),
        Some(100),
    );
    let opted_out = prepared.for_miner(Some(0), None).unwrap().unwrap();
    let job = opted_out
        .miner_token_job(Some(&regtest_payout(0x12)))
        .unwrap();
    assert_eq!(job.entries[0].split.donation, SplitSlot::EMPTY);
    assert_eq!(
        job.entries[0].split.fee,
        SplitSlot::new(100, fee_address.script_pubkey().as_bytes()).unwrap()
    );
    let node_default = prepared
        .miner_token_job(Some(&regtest_payout(0x12)))
        .unwrap();
    assert_ne!(job.commitment.root, node_default.commitment.root);
}

/// Without a payout to bind leaves to, a job on token params carries the
/// empty commitment and no leaves.
#[tokio::test]
async fn a_job_without_a_payout_carries_the_empty_commitment() {
    let prepared = crate::test_utils::test_bch_prepared_with_tokens(
        crate::test_utils::test_merge_token_set(),
        None,
        None,
        None,
    );
    let tracker_handle = start_tracker_actor();
    let (job_id, _) = insert_miner_job(&prepared, None, None, None, None, &tracker_handle);
    let job = tracker_handle.get_job(job_id).unwrap();
    assert!(job.merge_tokens.is_none());
    assert_eq!(
        MergeMiningCommitment::from_output(&job_coinbase(&job).output[0]),
        Ok(MergeMiningCommitment::EMPTY)
    );
}

/// Jobs that merge-mine tokens make token shares, so their payouts must
/// follow the token share's limit; params split for a no-token share are
/// refused.
#[test]
fn token_jobs_need_the_token_share_split() {
    let template: BlockTemplate = serde_json::from_str(include_str!(
        "../../../../../bitcoindrpc/test_data/bchn-regtest-template.json"
    ))
    .unwrap();
    let distribution = vec![OutputPair {
        address: regtest_payout(0x01),
        amount: bitcoin::Amount::from_sat(template.coinbasevalue),
    }];
    let result =
        PreparedNotifyParamsBuilder::new(Arc::new(template), distribution, b"P2Poolv2", true)
            .payout_split(PayoutSplit::for_chain(
                crate::config::Chain::BitcoinCash,
                false,
            ))
            .include_merge_mining(true)
            .merge_tokens(Some(crate::test_utils::test_merge_token_set()))
            .build();
    assert!(
        result
            .err()
            .unwrap()
            .message
            .contains("token share's limit")
    );
}
