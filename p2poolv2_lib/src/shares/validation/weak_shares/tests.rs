// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use crate::accounting::payout::payout_levels::PplnsWeights;
use crate::accounting::payout::sharechain_pplns::pplns_window::MockPplnsWindow;
use crate::config::BitcoinCashNetwork;
use crate::node::messages::carried_header_room;
use crate::pool_difficulty::{AsertParent, MockPoolDifficulty};
use crate::shares::bch_carried_headers::accept_carried;
use crate::shares::bch_headers::KnownBchHeader;
use crate::shares::chain::chain_store_handle::MockChainStoreHandle;
use crate::shares::coinbase_proof::CoinbaseProof;
use crate::shares::share_version::ShareVersion;
use crate::shares::validation::{FailureKind, ShareValidator};
use crate::shares::weak::{
    GENESIS_WEAK_RATIO, WEAK_DEPTH, WEAK_RATIO_MAX, WEAK_RATIO_UNIT, WeakSummary, next_weak_ratio,
};
use crate::store::block_tx_metadata::{BlockMetadata, ChainMembership, Status};
use crate::test_utils::{
    NEWEST_SHARE_VERSION, SHARE_VERSION_BEFORE_NEWEST, TestShareBlockBuilder, TestWeakShare,
    build_test_share_paying, build_test_weak_share, build_test_weak_share_paying,
    build_test_weak_share_wanting, confirm_test_block, setup_test_chain_store_handle,
    token_share_header_after_mainnet_switch,
};
use crate::utils::time_provider::TestTimeProvider;
use bitcoin::block::{self, Header};
use bitcoin::consensus::{deserialize, serialize};
use bitcoin::hashes::{Hash, sha256d};
use bitcoin::{Address, CompactTarget, Network, PubkeyHash, TxMerkleNode, Work};
use mockall::predicate::eq;
use p2poolv2_wallet::payout_address::PayoutAddress;
use p2poolv2_wallet::share_owner::ShareOwner;
use std::time::{Duration, UNIX_EPOCH};

//* Validity tests. A weak share is mined at `HARD`, a target its hash
//* misses, on a parent whose minimum is `EASY`, the validator's ceiling and
//* a target nearly every hash meets: its parent's weak target is then
//* `EASY`, which its hash meets, so it is a weak share and not a full one.

/// A target almost no hash meets: about one in 2^32.
const HARD: u32 = 0x1d00_ffff;
/// A target almost every hash meets: all but one in 2^16.
const EASY: u32 = 0x2100_ffff;
/// A share time after the parent's and before the clock's limit.
const WEAK_TIME: u32 = 1_700_000_100;

/// A weak share for the body checks: only its header's proof-of-work hash
/// matters there, which `nonce` varies.
fn body_weak_share(nonce: u32) -> WeakShare {
    WeakShare {
        header: TestShareBlockBuilder::new()
            .share_owner(ShareOwner::CashP2pkh([0x11; 20]))
            .nonce(nonce)
            .build()
            .header,
        coinbase_script_sig: bitcoin::ScriptBuf::new(),
        coinbase_value: 1,
        merkle_branch: Vec::new(),
    }
}

#[test]
fn a_body_carrying_the_committed_weak_shares_matches_its_header() {
    let share = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .weak_shares(vec![body_weak_share(1), body_weak_share(2)])
        .build();

    assert!(check_weak_shares_match_header(&share).is_ok());
}

#[test]
fn a_body_dropping_a_committed_weak_share_is_a_bad_copy() {
    let mut share = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .weak_shares(vec![body_weak_share(1), body_weak_share(2)])
        .build();
    share.weak_shares.pop();

    let error = check_weak_shares_match_header(&share).unwrap_err();
    assert_eq!(error.kind, FailureKind::Consensus);
    assert!(error.message.contains("commits 2"), "{error}");
}

#[test]
fn a_body_swapping_a_committed_weak_share_does_not_match_the_root() {
    let mut share = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .weak_shares(vec![body_weak_share(1), body_weak_share(2)])
        .build();
    share.weak_shares[1] = body_weak_share(3);

    let error = check_weak_shares_match_header(&share).unwrap_err();
    assert!(error.message.contains("root"), "{error}");
}

/// A repeated last weak share keeps the merkle root, so the repeat itself
/// is refused.
#[test]
fn a_body_repeating_a_weak_share_is_refused_before_the_root() {
    let mut share = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .weak_shares(vec![
            body_weak_share(1),
            body_weak_share(2),
            body_weak_share(3),
        ])
        .build();
    share.header.weak_count = 4;
    share.weak_shares.push(body_weak_share(3));

    let error = check_weak_shares_match_header(&share).unwrap_err();
    assert!(error.message.contains("more than once"), "{error}");
}

/// One proof of work carried twice under two encodings, the second with
/// another coinbase value: the leaves differ, and the header commits the
/// root over both, but the repeat check compares proof-of-work hashes and
/// refuses it.
#[test]
fn a_body_carrying_one_proof_of_work_under_two_encodings_is_a_repeat() {
    let first = body_weak_share(1);
    let mut second = body_weak_share(1);
    second.coinbase_value += 1;
    assert_ne!(first.committed_hash(), second.committed_hash());
    let share = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .weak_shares(vec![first, second])
        .build();

    let error = check_weak_shares_match_header(&share).unwrap_err();
    assert_eq!(error.kind, FailureKind::Consensus);
    assert!(error.message.contains("more than once"), "{error}");
}

/// A share whose two weak shares pay two payees, with them pruned: their
/// leaf root and summary in place of the whole weak shares.
fn pruned_share() -> ShareBlock {
    let mut first = body_weak_share(1);
    first.header.miner_bitcoin_address =
        Address::p2pkh(PubkeyHash::from_byte_array([0x31; 20]), Network::Regtest).into();
    let mut share = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .weak_shares(vec![first, body_weak_share(2)])
        .build();
    share.pruned_weak_shares = Some(PrunedWeakShares::of(&share.weak_shares));
    share.weak_shares.clear();
    share
}

/// A body served with its weak shares pruned matches its header by their
/// leaf root and summary: the header's weak root commits both.
#[test]
fn a_body_with_its_weak_shares_pruned_matches_its_header_by_the_summary() {
    assert!(check_weak_shares_match_header(&pruned_share()).is_ok());
}

/// A summary changed by a peer under the same leaf root, here one weak
/// share's credit moved to the other payee, fails the root: a bad copy.
#[test]
fn a_pruned_body_with_a_tampered_summary_is_a_bad_copy() {
    let mut share = pruned_share();
    let summary = &mut share.pruned_weak_shares.as_mut().unwrap().summary;
    summary.groups[0].count += 1;
    summary.groups[1].count -= 1;

    let error = check_weak_shares_match_header(&share).unwrap_err();
    assert_eq!(error.kind, FailureKind::Consensus);
    assert!(error.message.contains("root"), "{error}");
}

/// A summary whose groups count fewer weak shares than its proof-of-work
/// hashes is refused before the root is computed.
#[test]
fn a_pruned_body_whose_groups_miscount_is_a_bad_copy() {
    let mut share = pruned_share();
    share.pruned_weak_shares.as_mut().unwrap().summary.groups[0].count += 1;

    let error = check_weak_shares_match_header(&share).unwrap_err();
    assert!(error.message.contains("group 3"), "{error}");
}

/// A changed leaf root, which binds the weak shares' other fields, fails the
/// root too.
#[test]
fn a_pruned_body_with_another_leaf_root_is_a_bad_copy() {
    let mut share = pruned_share();
    share.pruned_weak_shares.as_mut().unwrap().leaf_root = sha256d::Hash::all_zeros();

    let error = check_weak_shares_match_header(&share).unwrap_err();
    assert!(error.message.contains("root"), "{error}");
}

/// The pruned form round-trips through the share block encoding, where a
/// zero weak share count is followed by its form byte.
#[test]
fn a_pruned_body_round_trips_through_the_share_block_encoding() {
    let share = pruned_share();
    let decoded: ShareBlock = deserialize(&serialize(&share)).unwrap();

    assert_eq!(decoded, share);
    assert!(check_weak_shares_match_header(&decoded).is_ok());
}

/// Weak shares under the cap in count but past `WEAK_BYTES` in size are
/// refused. A branch longer than a decoded one may be makes each large.
#[test]
fn weak_shares_past_the_byte_limit_are_refused() {
    let mut large = body_weak_share(1);
    large.merkle_branch = vec![bitcoin::TxMerkleNode::all_zeros(); 100];
    let count = WEAK_BYTES / large.encoded_size() + 1;
    assert!(count <= WEAK_CAP);
    let weak_shares = vec![large; count];

    let error = check_weak_shares_size(&weak_shares).unwrap_err();
    assert!(error.message.contains("bytes"), "{error}");
}

#[test]
fn more_weak_shares_than_the_cap_are_refused() {
    let weak_shares = vec![body_weak_share(1); WEAK_CAP + 1];

    let error = check_weak_shares_size(&weak_shares).unwrap_err();
    assert!(error.message.contains("more than 640"), "{error}");
}

#[test]
fn as_many_weak_shares_as_the_cap_in_its_bytes_are_within_the_size() {
    let weak_shares = vec![body_weak_share(1); WEAK_CAP];

    assert!(check_weak_shares_size(&weak_shares).is_ok());
}

/// A weak share that asks, one that does not, both passing the header rules
/// on one parent, the store that answers for that parent as the carrier's
/// parent too, and the difficulty their validator needs.
///
/// The parent's weak ratio is one, so its weak target is its minimum, a step
/// below the validator's ceiling `EASY`: nearly every hash meets it, and
/// `EASY` is easier than it. The asking weak share wants `EASY`.
fn asking_fixture() -> (
    WeakShare,
    WeakShare,
    MockChainStoreHandle,
    MockPoolDifficulty,
) {
    let parent = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x11; 20]))
        .bits(CompactTarget::from_consensus(0x2100_fffe))
        .weak_ratio(WEAK_RATIO_UNIT)
        .build()
        .header;
    let parent_hash = parent.block_hash();
    let distribution = HashMap::from([(
        PayoutAddress::from(Address::p2pkh(
            PubkeyHash::from_byte_array([0x55; 20]),
            Network::Regtest,
        )),
        1u128,
    )]);
    let asking = build_test_weak_share_wanting(
        TestWeakShare {
            parent_hash,
            bits: CompactTarget::from_consensus(HARD),
            minimum: CompactTarget::from_consensus(HARD),
            weak_ratio: next_weak_ratio(WEAK_RATIO_UNIT, 0, 0),
            distribution: &distribution,
            time: WEAK_TIME,
            nonce: 1,
        },
        CompactTarget::from_consensus(EASY),
    );
    let silent = build_test_weak_share(TestWeakShare {
        parent_hash,
        bits: CompactTarget::from_consensus(HARD),
        minimum: CompactTarget::from_consensus(HARD),
        weak_ratio: next_weak_ratio(WEAK_RATIO_UNIT, 0, 0),
        distribution: &distribution,
        time: WEAK_TIME,
        nonce: 2,
    });
    let mut pool_difficulty = MockPoolDifficulty::default();
    pool_difficulty
        .expect_calculate_target_clamped()
        .returning(|_| CompactTarget::from_consensus(HARD));
    let mut store = MockChainStoreHandle::default();
    let asert_parent = AsertParent::from_header(&parent, 0, 0);
    store
        .expect_get_asert_parent()
        .returning(move |_| Ok(asert_parent));
    store
        .expect_get_share_header()
        .returning(move |_| Ok(parent.clone()));
    store.expect_get_block_metadata().returning(|_| {
        Ok(BlockMetadata {
            expected_height: Some(0),
            chain_work: Work::from_le_bytes([0u8; 32]),
            status: Status::BlockValid,
            chain: ChainMembership::Confirmed,
        })
    });
    store.expect_get_block_metadata_batch().returning(move |_| {
        Ok(vec![(
            parent_hash,
            BlockMetadata {
                expected_height: Some(0),
                chain_work: Work::from_le_bytes([0u8; 32]),
                status: Status::BlockValid,
                chain: ChainMembership::Confirmed,
            },
        )])
    });
    (asking, silent, store, pool_difficulty)
}

/// A share committing as many asking weak shares as its body carries is
/// valid: one of its two wants a target easier than the weak target it met.
#[test]
fn a_share_counting_the_weak_shares_that_ask_passes() {
    let (asking, silent, store, pool_difficulty) = asking_fixture();
    let carrier = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .prev_share_blockhash(asking.header.prev_share_blockhash.to_string())
        .weak_shares(vec![asking, silent])
        .weak_asking(1)
        .build();
    let validator = DefaultShareValidator::new(pool_difficulty)
        .for_chain(Chain::BitcoinCash)
        .with_target_ceiling(CompactTarget::from_consensus(EASY));

    let result = validator.validate_carried_weak_headers(&carrier, &store);

    assert!(result.is_ok(), "{}", result.unwrap_err());
}

/// A share cannot claim asks its weak shares do not make: that would lift
/// the weak ratio for a pool whose miners did not ask.
#[test]
fn a_share_counting_more_asking_weak_shares_than_ask_is_refused() {
    let (asking, silent, store, pool_difficulty) = asking_fixture();
    let carrier = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .prev_share_blockhash(asking.header.prev_share_blockhash.to_string())
        .weak_shares(vec![asking, silent])
        .weak_asking(2)
        .build();
    let validator = DefaultShareValidator::new(pool_difficulty)
        .for_chain(Chain::BitcoinCash)
        .with_target_ceiling(CompactTarget::from_consensus(EASY));

    let error = validator
        .validate_carried_weak_headers(&carrier, &store)
        .unwrap_err();

    assert_eq!(error.kind, FailureKind::Consensus);
    assert!(
        error
            .message
            .contains("commits 2 asking weak shares, its body carries 1"),
        "{error}"
    );
}

/// Nor can a share hide the asks of the weak shares it carries: that would
/// hold the weak ratio down while small miners ask.
#[test]
fn a_share_counting_fewer_asking_weak_shares_than_ask_is_refused() {
    let (asking, silent, store, pool_difficulty) = asking_fixture();
    let carrier = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .prev_share_blockhash(asking.header.prev_share_blockhash.to_string())
        .weak_shares(vec![asking, silent])
        .build();
    let validator = DefaultShareValidator::new(pool_difficulty)
        .for_chain(Chain::BitcoinCash)
        .with_target_ceiling(CompactTarget::from_consensus(EASY));

    let error = validator
        .validate_carried_weak_headers(&carrier, &store)
        .unwrap_err();

    assert_eq!(error.kind, FailureKind::Consensus);
    assert!(
        error
            .message
            .contains("commits 0 asking weak shares, its body carries 1"),
        "{error}"
    );
}

/// A weak share that passes the header rules, the store that answers for its
/// parent, and the difficulty its validator needs.
fn header_rule_fixture() -> (WeakShare, MockChainStoreHandle, MockPoolDifficulty) {
    let parent = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x11; 20]))
        .bits(CompactTarget::from_consensus(EASY))
        .build()
        .header;
    let weak_share = build_test_weak_share(TestWeakShare {
        parent_hash: parent.block_hash(),
        bits: CompactTarget::from_consensus(HARD),
        minimum: CompactTarget::from_consensus(HARD),
        weak_ratio: next_weak_ratio(WEAK_RATIO_MAX, 0, 0),
        distribution: &HashMap::from([(
            PayoutAddress::from(Address::p2pkh(
                PubkeyHash::from_byte_array([0x55; 20]),
                Network::Regtest,
            )),
            1u128,
        )]),
        time: WEAK_TIME,
        nonce: 1,
    });
    let mut pool_difficulty = MockPoolDifficulty::default();
    pool_difficulty
        .expect_calculate_target_clamped()
        .returning(|_| CompactTarget::from_consensus(HARD));
    let mut store = MockChainStoreHandle::default();
    let asert_parent = AsertParent::from_header(&parent, 0, 0);
    store
        .expect_get_asert_parent()
        .returning(move |_| Ok(asert_parent));
    store
        .expect_get_share_header()
        .returning(move |_| Ok(parent.clone()));
    store.expect_get_block_metadata().returning(|_| {
        Ok(BlockMetadata {
            expected_height: Some(0),
            chain_work: Work::from_le_bytes([0u8; 32]),
            status: Status::BlockValid,
            chain: ChainMembership::Confirmed,
        })
    });
    (weak_share, store, pool_difficulty)
}

/// A clock a day behind [`WEAK_TIME`]: the fixture's weak share is far past
/// the future limit of a node that reads it.
fn a_day_behind() -> Arc<TestTimeProvider> {
    let now = UNIX_EPOCH + Duration::from_secs(u64::from(WEAK_TIME) - 86_400);
    Arc::new(TestTimeProvider::new(now))
}

#[test]
fn a_weak_share_on_a_job_at_the_minimum_passes_the_header_rules() {
    let (weak_share, store, pool_difficulty) = header_rule_fixture();
    let validator = DefaultShareValidator::new(pool_difficulty)
        .for_chain(Chain::BitcoinCash)
        .with_target_ceiling(CompactTarget::from_consensus(EASY));

    let result = validator.validate_weak_share_header(&weak_share, &store);

    assert!(result.is_ok(), "{}", result.unwrap_err());
}

/// The header rules do not read the clock, so a carried weak share gets the
/// same verdict on every node: a validator a day behind the weak share's
/// time still passes it.
#[test]
fn the_header_rules_of_a_weak_share_do_not_depend_on_the_clock() {
    let (weak_share, store, pool_difficulty) = header_rule_fixture();
    let validator = DefaultShareValidator::with_time_provider(pool_difficulty, a_day_behind())
        .for_chain(Chain::BitcoinCash)
        .with_target_ceiling(CompactTarget::from_consensus(EASY));

    let result = validator.validate_weak_share_header(&weak_share, &store);

    assert!(result.is_ok(), "{}", result.unwrap_err());
}

/// A relayed weak share ahead of this node's clock is early, not invalid: the
/// failure is `Recoverable`, so the worker holds it and checks it again.
#[test]
fn a_relayed_weak_share_ahead_of_the_clock_is_held_not_refused() {
    let (weak_share, store, pool_difficulty) = header_rule_fixture();
    let validator = DefaultShareValidator::with_time_provider(pool_difficulty, a_day_behind())
        .for_chain(Chain::BitcoinCash)
        .with_target_ceiling(CompactTarget::from_consensus(EASY));

    let error = validator
        .validate_relayed_weak_share(
            &weak_share,
            &store,
            &RwLock::new(MockPplnsWindow::default()),
            &mut WeakPayoutCache::new(),
        )
        .unwrap_err();

    assert_eq!(error.kind(), FailureKind::Recoverable, "{error}");
}

/// A carried weak share is held to its carrier's time: two numbers every
/// node reads the same. Two minutes after the carrier is the limit.
#[test]
fn a_carried_weak_share_may_be_two_minutes_after_its_carrier() {
    let carrier_time = WEAK_TIME;

    assert!(
        check_carried_weak_time(carrier_time + 120, carrier_time).is_ok(),
        "120 seconds after its carrier"
    );
    assert!(
        check_carried_weak_time(carrier_time - 600, carrier_time).is_ok(),
        "ten minutes before its carrier"
    );
    let error = check_carried_weak_time(carrier_time + 121, carrier_time).unwrap_err();
    assert_eq!(
        error.kind(),
        FailureKind::Consensus,
        "121 seconds after its carrier: {error}"
    );
}

/// The clock's limit for a relayed weak share is the same two minutes, and
/// passing it is never a verdict.
#[test]
fn a_relayed_weak_share_may_be_two_minutes_ahead_of_the_clock() {
    let now = u64::from(WEAK_TIME);

    assert!(
        check_relayed_weak_time(WEAK_TIME + 120, now).is_ok(),
        "120 seconds ahead of the clock"
    );
    let error = check_relayed_weak_time(WEAK_TIME + 121, now).unwrap_err();
    assert_eq!(
        error.kind(),
        FailureKind::Recoverable,
        "121 seconds ahead of the clock: {error}"
    );
}

/// A hash that meets its own share target is a full share and must travel
/// as one, or one proof of work would be credited twice.
/// Proof-of-work checks are off under the `sim` feature.
#[cfg(not(feature = "sim"))]
#[test]
fn a_weak_share_meeting_its_own_bits_is_refused() {
    let parent = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x11; 20]))
        .bits(CompactTarget::from_consensus(EASY))
        .build()
        .header;
    let weak_share = build_test_weak_share(TestWeakShare {
        parent_hash: parent.block_hash(),
        bits: CompactTarget::from_consensus(EASY),
        minimum: CompactTarget::from_consensus(EASY),
        weak_ratio: next_weak_ratio(WEAK_RATIO_MAX, 0, 0),
        distribution: &HashMap::from([(
            PayoutAddress::from(Address::p2pkh(
                PubkeyHash::from_byte_array([0x55; 20]),
                Network::Regtest,
            )),
            1u128,
        )]),
        time: WEAK_TIME,
        nonce: 1,
    });
    let mut pool_difficulty = MockPoolDifficulty::default();
    pool_difficulty
        .expect_calculate_target_clamped()
        .returning(|_| CompactTarget::from_consensus(EASY));
    let mut store = MockChainStoreHandle::default();
    let asert_parent = AsertParent::from_header(&parent, 0, 0);
    store
        .expect_get_asert_parent()
        .returning(move |_| Ok(asert_parent));
    store
        .expect_get_share_header()
        .returning(move |_| Ok(parent.clone()));
    let validator = DefaultShareValidator::new(pool_difficulty)
        .for_chain(Chain::BitcoinCash)
        .with_target_ceiling(CompactTarget::from_consensus(EASY));

    let error = validator
        .validate_weak_share_header(&weak_share, &store)
        .unwrap_err();

    assert_eq!(error.kind, FailureKind::Consensus);
    assert!(error.message.contains("it is a full share"), "{error}");
}

/// With a weak ratio of one the parent's weak target is its minimum, `HARD`,
/// which the weak share's hash misses.
/// Proof-of-work checks are off under the `sim` feature.
#[cfg(not(feature = "sim"))]
#[test]
fn a_weak_share_missing_its_parents_weak_target_is_refused() {
    let parent = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x11; 20]))
        .bits(CompactTarget::from_consensus(HARD))
        .weak_ratio(WEAK_RATIO_UNIT)
        .build()
        .header;
    let weak_share = build_test_weak_share(TestWeakShare {
        parent_hash: parent.block_hash(),
        bits: CompactTarget::from_consensus(HARD),
        minimum: CompactTarget::from_consensus(HARD),
        weak_ratio: next_weak_ratio(WEAK_RATIO_UNIT, 0, 0),
        distribution: &HashMap::from([(
            PayoutAddress::from(Address::p2pkh(
                PubkeyHash::from_byte_array([0x55; 20]),
                Network::Regtest,
            )),
            1u128,
        )]),
        time: WEAK_TIME,
        nonce: 1,
    });
    let mut pool_difficulty = MockPoolDifficulty::default();
    pool_difficulty
        .expect_calculate_target_clamped()
        .returning(|_| CompactTarget::from_consensus(HARD));
    let mut store = MockChainStoreHandle::default();
    let asert_parent = AsertParent::from_header(&parent, 0, 0);
    store
        .expect_get_asert_parent()
        .returning(move |_| Ok(asert_parent));
    store
        .expect_get_share_header()
        .returning(move |_| Ok(parent.clone()));
    let validator = DefaultShareValidator::new(pool_difficulty)
        .for_chain(Chain::BitcoinCash)
        .with_target_ceiling(CompactTarget::from_consensus(EASY));

    let error = validator
        .validate_weak_share_header(&weak_share, &store)
        .unwrap_err();

    assert_eq!(error.kind, FailureKind::Consensus);
    assert!(
        error.message.contains("misses its parent's weak target"),
        "{error}"
    );
}

/// A miner on a heavier job inside the band gets no credit for near misses:
/// a weak share's bits must be its minimum.
#[test]
fn a_weak_share_from_a_job_above_the_minimum_is_refused() {
    let parent = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x11; 20]))
        .bits(CompactTarget::from_consensus(EASY))
        .build()
        .header;
    let weak_share = build_test_weak_share(TestWeakShare {
        parent_hash: parent.block_hash(),
        bits: CompactTarget::from_consensus(0x1c00_ffff),
        minimum: CompactTarget::from_consensus(HARD),
        weak_ratio: next_weak_ratio(WEAK_RATIO_MAX, 0, 0),
        distribution: &HashMap::from([(
            PayoutAddress::from(Address::p2pkh(
                PubkeyHash::from_byte_array([0x55; 20]),
                Network::Regtest,
            )),
            1u128,
        )]),
        time: WEAK_TIME,
        nonce: 1,
    });
    let mut pool_difficulty = MockPoolDifficulty::default();
    pool_difficulty
        .expect_calculate_target_clamped()
        .returning(|_| CompactTarget::from_consensus(HARD));
    let mut store = MockChainStoreHandle::default();
    let asert_parent = AsertParent::from_header(&parent, 0, 0);
    store
        .expect_get_asert_parent()
        .returning(move |_| Ok(asert_parent));
    let validator = DefaultShareValidator::new(pool_difficulty)
        .for_chain(Chain::BitcoinCash)
        .with_target_ceiling(CompactTarget::from_consensus(EASY));

    let error = validator
        .validate_weak_share_header(&weak_share, &store)
        .unwrap_err();

    assert_eq!(error.kind, FailureKind::Consensus);
    assert!(error.message.contains("jobs at the minimum"), "{error}");
}

/// A weak share that switched version before the vote allowed it gets no
/// credit: no node accepts a full share of that job either.
#[test]
fn a_weak_share_the_version_vote_refuses_is_invalid() {
    let parent = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x11; 20]))
        .share_version(ShareVersion {
            version: SHARE_VERSION_BEFORE_NEWEST,
            ..NEWEST_SHARE_VERSION
        })
        .bits(CompactTarget::from_consensus(EASY))
        .build()
        .header;
    let parent_hash = parent.block_hash();
    let weak_share = build_test_weak_share(TestWeakShare {
        parent_hash,
        bits: CompactTarget::from_consensus(HARD),
        minimum: CompactTarget::from_consensus(HARD),
        weak_ratio: next_weak_ratio(WEAK_RATIO_MAX, 0, 0),
        distribution: &HashMap::from([(
            PayoutAddress::from(Address::p2pkh(
                PubkeyHash::from_byte_array([0x55; 20]),
                Network::Regtest,
            )),
            1u128,
        )]),
        time: WEAK_TIME,
        nonce: 1,
    });
    let mut pool_difficulty = MockPoolDifficulty::default();
    pool_difficulty
        .expect_calculate_target_clamped()
        .returning(|_| CompactTarget::from_consensus(HARD));
    let mut store = MockChainStoreHandle::default();
    let asert_parent = AsertParent::from_header(&parent, 0, 0);
    store
        .expect_get_asert_parent()
        .with(eq(parent_hash))
        .returning(move |_| Ok(asert_parent));
    store
        .expect_get_share_header()
        .with(eq(parent_hash))
        .returning(move |_| Ok(parent.clone()));
    store
        .expect_get_block_metadata()
        .with(eq(parent_hash))
        .returning(|_| {
            Ok(BlockMetadata {
                expected_height: Some(0),
                chain_work: Work::from_le_bytes([0u8; 32]),
                status: Status::BlockValid,
                chain: ChainMembership::Confirmed,
            })
        });
    let validator = DefaultShareValidator::new(pool_difficulty)
        .for_chain(Chain::BitcoinCash)
        .with_target_ceiling(CompactTarget::from_consensus(EASY));

    let error = validator
        .validate_weak_share_header(&weak_share, &store)
        .unwrap_err();

    assert_eq!(error.kind(), FailureKind::Consensus);
    assert!(error.to_string().contains("vote depth"), "{error}");
}

/// A weak share with tokens is held to the band after its own BCH prev, as a
/// full share is: it passes on a prev whose next block is a one-minute one,
/// and is refused where the next block is a ten-minute one.
#[test]
fn a_weak_share_outside_its_token_band_is_invalid() {
    let (token_header, one_minute) = token_share_header_after_mainnet_switch();
    let parent = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x11; 20]))
        .bits(CompactTarget::from_consensus(EASY))
        .build()
        .header;
    let parent_hash = parent.block_hash();
    let distribution = HashMap::from([(
        PayoutAddress::from(Address::p2pkh(
            PubkeyHash::from_byte_array([0x55; 20]),
            Network::Regtest,
        )),
        1u128,
    )]);
    let without_tokens = build_test_weak_share(TestWeakShare {
        parent_hash,
        bits: CompactTarget::from_consensus(HARD),
        minimum: CompactTarget::from_consensus(HARD),
        weak_ratio: next_weak_ratio(WEAK_RATIO_MAX, 0, 0),
        distribution: &distribution,
        time: WEAK_TIME,
        nonce: 1,
    });
    let mut base = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x33; 20]))
        .build();
    base.header = without_tokens.header;
    base.header.bitcoin_header = token_header.bitcoin_header;
    base.header.bitcoin_height = token_header.bitcoin_height;
    let built = build_test_share_paying(
        base,
        &PplnsWeights::without_levels(distribution),
        5_000_000_000,
        Some(token_header.merge_mining_commitment()),
    );
    let weak_share = WeakShare {
        header: built.header,
        coinbase_script_sig: built.bitcoin_coinbase.input[0].script_sig.clone(),
        coinbase_value: 5_000_000_000,
        merkle_branch: Vec::new(),
    };

    let verdict_before_a_block_after = |next_interval: i64| {
        let known_prev = KnownBchHeader {
            height: weak_share.header.bitcoin_height as u32 - 1,
            header: weak_share.header.bitcoin_header,
            ticks: one_minute.ticks,
            next_interval,
        };
        let mut pool_difficulty = MockPoolDifficulty::default();
        pool_difficulty
            .expect_calculate_target_clamped()
            .returning(|_| CompactTarget::from_consensus(HARD));
        let asert_parent = AsertParent::from_header(&parent, 0, 0);
        let stored_parent = parent.clone();
        let mut store = MockChainStoreHandle::default();
        store
            .expect_get_asert_parent()
            .with(eq(parent_hash))
            .returning(move |_| Ok(asert_parent));
        store
            .expect_get_share_header()
            .with(eq(parent_hash))
            .returning(move |_| Ok(stored_parent.clone()));
        store
            .expect_get_block_metadata()
            .with(eq(parent_hash))
            .returning(|_| {
                Ok(BlockMetadata {
                    expected_height: Some(0),
                    chain_work: Work::from_le_bytes([0u8; 32]),
                    status: Status::BlockValid,
                    chain: ChainMembership::Confirmed,
                })
            });
        store
            .expect_get_bch_header()
            .with(eq(token_header.bitcoin_header.prev_blockhash))
            .returning(move |_| Ok(Some(known_prev)));
        DefaultShareValidator::new(pool_difficulty)
            .for_chain(Chain::BitcoinCash)
            .with_target_ceiling(CompactTarget::from_consensus(EASY))
            .with_bitcoin_cash_network(Some(BitcoinCashNetwork::Mainnet))
            .validate_weak_share_header(&weak_share, &store)
    };

    verdict_before_a_block_after(one_minute.next_interval).unwrap();
    let error = verdict_before_a_block_after(600).unwrap_err();
    assert_eq!(error.kind(), FailureKind::Consensus);
    assert!(error.to_string().contains("easier"), "{error}");
}

#[test]
fn a_weak_share_whose_coinbase_pays_its_window_passes_the_coinbase_rule() {
    let payee = PayoutAddress::from(Address::p2pkh(
        PubkeyHash::from_byte_array([0x55; 20]),
        Network::Regtest,
    ));
    let distribution = HashMap::from([(payee, 1_000u128)]);
    let weak_share = build_test_weak_share(TestWeakShare {
        parent_hash: BlockHash::from_byte_array([0x66; 32]),
        bits: CompactTarget::from_consensus(HARD),
        minimum: CompactTarget::from_consensus(HARD),
        weak_ratio: GENESIS_WEAK_RATIO,
        distribution: &distribution,
        time: WEAK_TIME,
        nonce: 1,
    });
    let mut window = MockPplnsWindow::default();
    window.expect_network().return_const(Network::Regtest);
    window
        .expect_get_weights_from_start_hash()
        .returning(move |_, _, _| Ok(PplnsWeights::without_levels(distribution.clone())));
    let validator =
        DefaultShareValidator::new(MockPoolDifficulty::default()).for_chain(Chain::BitcoinCash);

    let result = validator.validate_weak_share_coinbase(
        &weak_share,
        &MockChainStoreHandle::default(),
        &mut window,
        &mut WeakPayoutCache::new(),
    );

    assert!(result.is_ok(), "{}", result.unwrap_err());
}

/// The window's payouts are built once for the weak shares of one parent
/// and template; each weak share then costs one coinbase hash.
#[test]
fn weak_shares_on_one_template_share_one_window_walk() {
    let payee = PayoutAddress::from(Address::p2pkh(
        PubkeyHash::from_byte_array([0x55; 20]),
        Network::Regtest,
    ));
    let distribution = HashMap::from([(payee, 1_000u128)]);
    let first = build_test_weak_share(TestWeakShare {
        parent_hash: BlockHash::from_byte_array([0x66; 32]),
        bits: CompactTarget::from_consensus(HARD),
        minimum: CompactTarget::from_consensus(HARD),
        weak_ratio: GENESIS_WEAK_RATIO,
        distribution: &distribution,
        time: WEAK_TIME,
        nonce: 1,
    });
    let second = build_test_weak_share(TestWeakShare {
        parent_hash: BlockHash::from_byte_array([0x66; 32]),
        bits: CompactTarget::from_consensus(HARD),
        minimum: CompactTarget::from_consensus(HARD),
        weak_ratio: GENESIS_WEAK_RATIO,
        distribution: &distribution,
        time: WEAK_TIME + 1,
        nonce: 2,
    });
    let mut window = MockPplnsWindow::default();
    window.expect_network().return_const(Network::Regtest);
    window
        .expect_get_weights_from_start_hash()
        .times(1)
        .returning(move |_, _, _| Ok(PplnsWeights::without_levels(distribution.clone())));
    let validator =
        DefaultShareValidator::new(MockPoolDifficulty::default()).for_chain(Chain::BitcoinCash);
    let mut cache = WeakPayoutCache::new();

    let first_result = validator.validate_weak_share_coinbase(
        &first,
        &MockChainStoreHandle::default(),
        &mut window,
        &mut cache,
    );
    let second_result = validator.validate_weak_share_coinbase(
        &second,
        &MockChainStoreHandle::default(),
        &mut window,
        &mut cache,
    );

    assert!(first_result.is_ok(), "{}", first_result.unwrap_err());
    assert!(second_result.is_ok(), "{}", second_result.unwrap_err());
}

/// 64 weak shares on 64 templates of one Bitcoin Cash block, each paying
/// another coinbase value, share one walk of the window: the weights depend
/// on the parent and the block, not on the value. Each one's payouts are
/// still built for its own value, so its rebuilt coinbase matches the one it
/// was mined on and every one passes.
#[test]
fn weak_shares_on_many_templates_of_one_block_share_one_window_walk() {
    let payee = PayoutAddress::from(Address::p2pkh(
        PubkeyHash::from_byte_array([0x55; 20]),
        Network::Regtest,
    ));
    let distribution = HashMap::from([(payee, 1_000u128)]);
    let mut window = MockPplnsWindow::default();
    window.expect_network().return_const(Network::Regtest);
    let walked = distribution.clone();
    window
        .expect_get_weights_from_start_hash()
        .times(1)
        .returning(move |_, _, _| Ok(PplnsWeights::without_levels(walked.clone())));
    let validator =
        DefaultShareValidator::new(MockPoolDifficulty::default()).for_chain(Chain::BitcoinCash);
    let mut cache = WeakPayoutCache::new();

    let passed = (0..64u32)
        .filter(|template| {
            let weak_share = build_test_weak_share_paying(
                TestWeakShare {
                    parent_hash: BlockHash::from_byte_array([0x66; 32]),
                    bits: CompactTarget::from_consensus(HARD),
                    minimum: CompactTarget::from_consensus(HARD),
                    weak_ratio: GENESIS_WEAK_RATIO,
                    distribution: &distribution,
                    time: WEAK_TIME,
                    nonce: *template,
                },
                5_000_000_000 + u64::from(*template),
            );
            validator
                .validate_weak_share_coinbase(
                    &weak_share,
                    &MockChainStoreHandle::default(),
                    &mut window,
                    &mut cache,
                )
                .is_ok()
        })
        .count();

    assert_eq!(passed, 64);
}

/// The cached weights are those of the weak share's own block: one paying
/// another Bitcoin Cash block walks the window again.
#[test]
fn a_weak_share_paying_another_block_walks_the_window_again() {
    let payee = PayoutAddress::from(Address::p2pkh(
        PubkeyHash::from_byte_array([0x55; 20]),
        Network::Regtest,
    ));
    let distribution = HashMap::from([(payee, 1_000u128)]);
    let first = build_test_weak_share(TestWeakShare {
        parent_hash: BlockHash::from_byte_array([0x66; 32]),
        bits: CompactTarget::from_consensus(HARD),
        minimum: CompactTarget::from_consensus(HARD),
        weak_ratio: GENESIS_WEAK_RATIO,
        distribution: &distribution,
        time: WEAK_TIME,
        nonce: 1,
    });
    let mut second = first.clone();
    second.header.bitcoin_header.prev_blockhash = BlockHash::from_byte_array([0x77; 32]);
    let mut window = MockPplnsWindow::default();
    window.expect_network().return_const(Network::Regtest);
    let walked = distribution.clone();
    window
        .expect_get_weights_from_start_hash()
        .times(2)
        .returning(move |_, _, _| Ok(PplnsWeights::without_levels(walked.clone())));
    let validator =
        DefaultShareValidator::new(MockPoolDifficulty::default()).for_chain(Chain::BitcoinCash);
    let mut cache = WeakPayoutCache::new();

    let first_result = validator.validate_weak_share_coinbase(
        &first,
        &MockChainStoreHandle::default(),
        &mut window,
        &mut cache,
    );
    let _ = validator.validate_weak_share_coinbase(
        &second,
        &MockChainStoreHandle::default(),
        &mut window,
        &mut cache,
    );

    assert!(first_result.is_ok(), "{}", first_result.unwrap_err());
}

/// A coinbase paying someone other than the window anchored at the weak
/// share's parent rebuilds to another txid and another merkle root.
#[test]
fn a_weak_share_whose_coinbase_does_not_pay_its_window_is_refused() {
    let miner = PayoutAddress::from(Address::p2pkh(
        PubkeyHash::from_byte_array([0x55; 20]),
        Network::Regtest,
    ));
    let window_payee = PayoutAddress::from(Address::p2pkh(
        PubkeyHash::from_byte_array([0x77; 20]),
        Network::Regtest,
    ));
    let weak_share = build_test_weak_share(TestWeakShare {
        parent_hash: BlockHash::from_byte_array([0x66; 32]),
        bits: CompactTarget::from_consensus(HARD),
        minimum: CompactTarget::from_consensus(HARD),
        weak_ratio: GENESIS_WEAK_RATIO,
        distribution: &HashMap::from([(miner, 1_000u128)]),
        time: WEAK_TIME,
        nonce: 1,
    });
    let mut window = MockPplnsWindow::default();
    window.expect_network().return_const(Network::Regtest);
    window
        .expect_get_weights_from_start_hash()
        .returning(move |_, _, _| {
            Ok(PplnsWeights::without_levels(HashMap::from([(
                window_payee.clone(),
                1_000u128,
            )])))
        });
    let validator =
        DefaultShareValidator::new(MockPoolDifficulty::default()).for_chain(Chain::BitcoinCash);

    let error = validator
        .validate_weak_share_coinbase(
            &weak_share,
            &MockChainStoreHandle::default(),
            &mut window,
            &mut WeakPayoutCache::new(),
        )
        .unwrap_err();

    assert_eq!(error.kind, FailureKind::Consensus);
    assert!(
        error.message.contains("does not pay its PPLNS window"),
        "{error}"
    );
}

/// A branch that does not lead from the coinbase to the header's merkle root
/// is refused, though the coinbase itself pays the window.
#[test]
fn a_weak_share_whose_branch_does_not_reach_its_merkle_root_is_refused() {
    let payee = PayoutAddress::from(Address::p2pkh(
        PubkeyHash::from_byte_array([0x55; 20]),
        Network::Regtest,
    ));
    let distribution = HashMap::from([(payee, 1_000u128)]);
    let mut weak_share = build_test_weak_share(TestWeakShare {
        parent_hash: BlockHash::from_byte_array([0x66; 32]),
        bits: CompactTarget::from_consensus(HARD),
        minimum: CompactTarget::from_consensus(HARD),
        weak_ratio: GENESIS_WEAK_RATIO,
        distribution: &distribution,
        time: WEAK_TIME,
        nonce: 1,
    });
    weak_share.merkle_branch = vec![bitcoin::TxMerkleNode::from_byte_array([0x88; 32])];
    let mut window = MockPplnsWindow::default();
    window.expect_network().return_const(Network::Regtest);
    window
        .expect_get_weights_from_start_hash()
        .returning(move |_, _, _| Ok(PplnsWeights::without_levels(distribution.clone())));
    let validator =
        DefaultShareValidator::new(MockPoolDifficulty::default()).for_chain(Chain::BitcoinCash);

    let error = validator
        .validate_weak_share_coinbase(
            &weak_share,
            &MockChainStoreHandle::default(),
            &mut window,
            &mut WeakPayoutCache::new(),
        )
        .unwrap_err();

    assert!(error.message.contains("merkle root"), "{error}");
}

/// A full cache drops its oldest walk and keeps the rest. Starting over
/// instead let a peer cycle one key more than the cache holds and make every
/// weak share it sent again walk the window again.
#[test]
fn a_full_cache_drops_only_its_oldest_walk() {
    let key = |bits: u32| WeakWeightsKey {
        parent: BlockHash::from_byte_array([1; 32]),
        bitcoin_bits: bits,
        bch_prev: BlockHash::all_zeros(),
    };
    let walks = std::cell::Cell::new(0usize);
    let walk = || -> Result<PplnsWeights, ValidationError> {
        walks.set(walks.get() + 1);
        Ok(PplnsWeights::without_levels(HashMap::new()))
    };
    let mut cache = WeakPayoutCache::new();
    for bits in 0..=WEAK_WEIGHTS_CACHE_CAPACITY as u32 {
        cache.weights_or_walk(key(bits), walk).unwrap();
    }
    assert_eq!(
        walks.get(),
        WEAK_WEIGHTS_CACHE_CAPACITY + 1,
        "one walk a key"
    );

    cache.weights_or_walk(key(1), walk).unwrap();
    assert_eq!(
        walks.get(),
        WEAK_WEIGHTS_CACHE_CAPACITY + 1,
        "the second oldest walk is still cached"
    );
    cache.weights_or_walk(key(0), walk).unwrap();
    assert_eq!(
        walks.get(),
        WEAK_WEIGHTS_CACHE_CAPACITY + 2,
        "the oldest walk was dropped"
    );
}

/// The carrier is at height 101, the weak share's parent at 53: exactly
/// `WEAK_DEPTH` shares below, the deepest a carried weak share may be.
#[test]
fn a_weak_share_carried_once_within_its_depth_is_placed() {
    let carrier_parent = BlockHash::from_byte_array([0x01; 32]);
    let weak_parent = BlockHash::from_byte_array([0x02; 32]);
    let weak_share = build_test_weak_share(TestWeakShare {
        parent_hash: weak_parent,
        bits: CompactTarget::from_consensus(HARD),
        minimum: CompactTarget::from_consensus(HARD),
        weak_ratio: GENESIS_WEAK_RATIO,
        distribution: &HashMap::from([(
            PayoutAddress::from(Address::p2pkh(
                PubkeyHash::from_byte_array([0x55; 20]),
                Network::Regtest,
            )),
            1u128,
        )]),
        time: WEAK_TIME,
        nonce: 1,
    });
    let carrier = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .prev_share_blockhash(carrier_parent.to_string())
        .weak_shares(vec![weak_share])
        .build();
    let ancestor = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .build()
        .header;
    let mut store = MockChainStoreHandle::default();
    store.expect_get_block_metadata_batch().returning(move |_| {
        let metadata = |height| BlockMetadata {
            expected_height: Some(height),
            chain_work: Work::from_le_bytes([0u8; 32]),
            status: Status::BlockValid,
            chain: ChainMembership::Confirmed,
        };
        Ok(vec![
            (carrier_parent, metadata(100)),
            (weak_parent, metadata(101 - WEAK_DEPTH)),
        ])
    });
    store
        .expect_get_share_header()
        .returning(move |_| Ok(ancestor.clone()));
    let validator =
        DefaultShareValidator::new(MockPoolDifficulty::default()).for_chain(Chain::BitcoinCash);

    let result = validator.validate_carried_weak_positions(&carrier, &store);

    assert!(result.is_ok(), "{}", result.unwrap_err());
}

/// The carrier is at height 101, the weak share's parent at 52: one more
/// than `WEAK_DEPTH` shares below.
#[test]
fn a_weak_share_whose_parent_is_too_deep_is_refused() {
    let carrier_parent = BlockHash::from_byte_array([0x01; 32]);
    let weak_parent = BlockHash::from_byte_array([0x02; 32]);
    let weak_share = build_test_weak_share(TestWeakShare {
        parent_hash: weak_parent,
        bits: CompactTarget::from_consensus(HARD),
        minimum: CompactTarget::from_consensus(HARD),
        weak_ratio: GENESIS_WEAK_RATIO,
        distribution: &HashMap::from([(
            PayoutAddress::from(Address::p2pkh(
                PubkeyHash::from_byte_array([0x55; 20]),
                Network::Regtest,
            )),
            1u128,
        )]),
        time: WEAK_TIME,
        nonce: 1,
    });
    let carrier = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .prev_share_blockhash(carrier_parent.to_string())
        .weak_shares(vec![weak_share])
        .build();
    let mut store = MockChainStoreHandle::default();
    store.expect_get_block_metadata_batch().returning(move |_| {
        let metadata = |height| BlockMetadata {
            expected_height: Some(height),
            chain_work: Work::from_le_bytes([0u8; 32]),
            status: Status::BlockValid,
            chain: ChainMembership::Confirmed,
        };
        Ok(vec![
            (carrier_parent, metadata(100)),
            (weak_parent, metadata(100 - WEAK_DEPTH)),
        ])
    });
    let validator =
        DefaultShareValidator::new(MockPoolDifficulty::default()).for_chain(Chain::BitcoinCash);

    let error = validator
        .validate_carried_weak_positions(&carrier, &store)
        .unwrap_err();

    assert_eq!(error.kind, FailureKind::Consensus);
    assert!(
        error
            .message
            .contains(&format!("{} shares below its carrier", WEAK_DEPTH + 1)),
        "{error}"
    );
}

/// The carrier's parent already carries the weak share, so carrying it
/// again would credit one proof of work twice on one chain.
#[test]
fn a_weak_share_an_ancestor_already_carries_is_refused() {
    let carrier_parent = BlockHash::from_byte_array([0x01; 32]);
    let weak_parent = BlockHash::from_byte_array([0x02; 32]);
    let weak_share = build_test_weak_share(TestWeakShare {
        parent_hash: weak_parent,
        bits: CompactTarget::from_consensus(HARD),
        minimum: CompactTarget::from_consensus(HARD),
        weak_ratio: GENESIS_WEAK_RATIO,
        distribution: &HashMap::from([(
            PayoutAddress::from(Address::p2pkh(
                PubkeyHash::from_byte_array([0x55; 20]),
                Network::Regtest,
            )),
            1u128,
        )]),
        time: WEAK_TIME,
        nonce: 1,
    });
    let earlier_carrier = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .weak_shares(vec![weak_share.clone()])
        .build();
    let summary = WeakSummary::of(&earlier_carrier.weak_shares);
    let earlier_header = earlier_carrier.header;
    let carrier = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .prev_share_blockhash(carrier_parent.to_string())
        .weak_shares(vec![weak_share])
        .build();
    let mut store = MockChainStoreHandle::default();
    store.expect_get_block_metadata_batch().returning(move |_| {
        let metadata = |height| BlockMetadata {
            expected_height: Some(height),
            chain_work: Work::from_le_bytes([0u8; 32]),
            status: Status::BlockValid,
            chain: ChainMembership::Confirmed,
        };
        Ok(vec![
            (carrier_parent, metadata(10)),
            (weak_parent, metadata(9)),
        ])
    });
    store
        .expect_get_share_header()
        .returning(move |_| Ok(earlier_header.clone()));
    store
        .expect_get_weak_summaries()
        .returning(move |_| Ok(HashMap::from([(carrier_parent, summary.clone())])));
    let validator =
        DefaultShareValidator::new(MockPoolDifficulty::default()).for_chain(Chain::BitcoinCash);

    let error = validator
        .validate_carried_weak_positions(&carrier, &store)
        .unwrap_err();

    assert_eq!(error.kind, FailureKind::Consensus);
    assert!(
        error.message.contains("already carried by an ancestor"),
        "{error}"
    );
}

/// The carrier's parent carries a weak share, and the carrier carries the
/// same proof of work with another coinbase value: another leaf of the weak
/// root, but the carried-once rule compares proof-of-work hashes, so it is
/// still one proof of work credited twice and refused.
#[test]
fn a_weak_share_an_ancestor_carries_is_refused_under_another_encoding() {
    let carrier_parent = BlockHash::from_byte_array([0x01; 32]);
    let weak_parent = BlockHash::from_byte_array([0x02; 32]);
    let weak_share = build_test_weak_share(TestWeakShare {
        parent_hash: weak_parent,
        bits: CompactTarget::from_consensus(HARD),
        minimum: CompactTarget::from_consensus(HARD),
        weak_ratio: GENESIS_WEAK_RATIO,
        distribution: &HashMap::from([(
            PayoutAddress::from(Address::p2pkh(
                PubkeyHash::from_byte_array([0x55; 20]),
                Network::Regtest,
            )),
            1u128,
        )]),
        time: WEAK_TIME,
        nonce: 1,
    });
    let mut reencoded = weak_share.clone();
    reencoded.coinbase_value += 1;
    assert_ne!(reencoded.committed_hash(), weak_share.committed_hash());
    let earlier_carrier = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .weak_shares(vec![weak_share])
        .build();
    let summary = WeakSummary::of(&earlier_carrier.weak_shares);
    let earlier_header = earlier_carrier.header;
    let carrier = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .prev_share_blockhash(carrier_parent.to_string())
        .weak_shares(vec![reencoded])
        .build();
    let mut store = MockChainStoreHandle::default();
    store.expect_get_block_metadata_batch().returning(move |_| {
        let metadata = |height| BlockMetadata {
            expected_height: Some(height),
            chain_work: Work::from_le_bytes([0u8; 32]),
            status: Status::BlockValid,
            chain: ChainMembership::Confirmed,
        };
        Ok(vec![
            (carrier_parent, metadata(10)),
            (weak_parent, metadata(9)),
        ])
    });
    store
        .expect_get_share_header()
        .returning(move |_| Ok(earlier_header.clone()));
    store
        .expect_get_weak_summaries()
        .returning(move |_| Ok(HashMap::from([(carrier_parent, summary.clone())])));
    let validator =
        DefaultShareValidator::new(MockPoolDifficulty::default()).for_chain(Chain::BitcoinCash);

    let error = validator
        .validate_carried_weak_positions(&carrier, &store)
        .unwrap_err();

    assert_eq!(error.kind, FailureKind::Consensus);
    assert!(
        error.message.contains("already carried by an ancestor"),
        "{error}"
    );
}

//* Remembered check tests. A weak share is checked when it arrives and the
//* share that carries it is checked with it, so a pass is remembered. The
//* second check then reads neither the store nor the window for it, and
//* what depends on the carrier is checked all the same.

/// The clock at [`WEAK_TIME`], where a relayed weak share is not early.
fn at_weak_time() -> Arc<TestTimeProvider> {
    let now = UNIX_EPOCH + Duration::from_secs(u64::from(WEAK_TIME));
    Arc::new(TestTimeProvider::new(now))
}

/// The weights the fixtures' weak shares pay: all of them to one payee.
fn fixture_weights() -> PplnsWeights {
    PplnsWeights::without_levels(HashMap::from([(
        PayoutAddress::from(Address::p2pkh(
            PubkeyHash::from_byte_array([0x55; 20]),
            Network::Regtest,
        )),
        1u128,
    )]))
}

/// Weights the fixtures' weak shares do not pay: all of them to another
/// payee.
fn other_weights() -> PplnsWeights {
    PplnsWeights::without_levels(HashMap::from([(
        PayoutAddress::from(Address::p2pkh(
            PubkeyHash::from_byte_array([0x56; 20]),
            Network::Regtest,
        )),
        1u128,
    )]))
}

/// The window is walked for a weak share when it arrives, and not again
/// inside the share that carries it.
#[test]
fn a_weak_share_checked_on_arrival_walks_no_window_when_carried() {
    let (weak_share, store, pool_difficulty) = header_rule_fixture();
    let carrier = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .weak_shares(vec![weak_share.clone()])
        .build();
    let mut window = MockPplnsWindow::default();
    window.expect_network().return_const(Network::Regtest);
    window
        .expect_get_weights_from_start_hash()
        .times(1)
        .returning(|_, _, _| Ok(fixture_weights()));
    let window = Arc::new(RwLock::new(window));
    let validator = DefaultShareValidator::with_time_provider(pool_difficulty, at_weak_time())
        .for_chain(Chain::BitcoinCash)
        .with_target_ceiling(CompactTarget::from_consensus(EASY));

    let relayed = validator.validate_relayed_weak_share(
        &weak_share,
        &store,
        &window,
        &mut WeakPayoutCache::new(),
    );
    let carried = validator.validate_carried_weak_coinbases(&carrier, &store, &window);

    assert!(relayed.is_ok(), "{}", relayed.unwrap_err());
    assert!(carried.is_ok(), "{}", carried.unwrap_err());
}

/// The header rules of a weak share read its parent's ancestry when it
/// arrives, and not again inside the share that carries it: the store the
/// carried check reads answers only for where the weak share is carried.
#[test]
fn a_weak_share_checked_on_arrival_reads_no_ancestry_when_carried() {
    let (weak_share, store, pool_difficulty) = header_rule_fixture();
    let parent_hash = weak_share.header.prev_share_blockhash;
    let parent = store.get_share_header(&parent_hash).unwrap();
    let carrier = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .prev_share_blockhash(parent_hash.to_string())
        .time(WEAK_TIME)
        .weak_shares(vec![weak_share.clone()])
        .build();
    let mut window = MockPplnsWindow::default();
    window.expect_network().return_const(Network::Regtest);
    window
        .expect_get_weights_from_start_hash()
        .returning(|_, _, _| Ok(fixture_weights()));
    let mut placing_store = MockChainStoreHandle::default();
    placing_store
        .expect_get_share_header()
        .times(1)
        .returning(move |_| Ok(parent.clone()));
    placing_store
        .expect_get_block_metadata_batch()
        .times(1)
        .returning(move |_| {
            Ok(vec![(
                parent_hash,
                BlockMetadata {
                    expected_height: Some(0),
                    chain_work: Work::from_le_bytes([0u8; 32]),
                    status: Status::BlockValid,
                    chain: ChainMembership::Confirmed,
                },
            )])
        });
    let validator = DefaultShareValidator::with_time_provider(pool_difficulty, at_weak_time())
        .for_chain(Chain::BitcoinCash)
        .with_target_ceiling(CompactTarget::from_consensus(EASY));

    let relayed = validator.validate_relayed_weak_share(
        &weak_share,
        &store,
        &RwLock::new(window),
        &mut WeakPayoutCache::new(),
    );
    let carried = validator.validate_carried_weak_headers(&carrier, &placing_store);

    assert!(relayed.is_ok(), "{}", relayed.unwrap_err());
    assert!(carried.is_ok(), "{}", carried.unwrap_err());
}

/// Two shares of a fork often carry the same weak shares. The second share
/// walks no window for one the first already checked.
#[test]
fn two_shares_carrying_one_weak_share_walk_its_window_once() {
    let (weak_share, store, pool_difficulty) = header_rule_fixture();
    let first = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .weak_shares(vec![weak_share.clone()])
        .build();
    let second = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x33; 20]))
        .weak_shares(vec![weak_share])
        .build();
    let mut window = MockPplnsWindow::default();
    window.expect_network().return_const(Network::Regtest);
    window
        .expect_get_weights_from_start_hash()
        .times(1)
        .returning(|_, _, _| Ok(fixture_weights()));
    let window = Arc::new(RwLock::new(window));
    let validator = DefaultShareValidator::new(pool_difficulty)
        .for_chain(Chain::BitcoinCash)
        .with_target_ceiling(CompactTarget::from_consensus(EASY));

    let first_result = validator.validate_carried_weak_coinbases(&first, &store, &window);
    let second_result = validator.validate_carried_weak_coinbases(&second, &store, &window);

    assert!(first_result.is_ok(), "{}", first_result.unwrap_err());
    assert!(second_result.is_ok(), "{}", second_result.unwrap_err());
}

/// The time limit of a carried weak share is measured from its carrier, so
/// a weak share that passed on arrival is still refused inside a share more
/// than two minutes older.
#[test]
fn a_weak_share_checked_on_arrival_is_still_held_to_its_carriers_time() {
    let (weak_share, store, pool_difficulty) = header_rule_fixture();
    let carrier = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .prev_share_blockhash(weak_share.header.prev_share_blockhash.to_string())
        .time(WEAK_TIME - 121)
        .weak_shares(vec![weak_share.clone()])
        .build();
    let mut window = MockPplnsWindow::default();
    window.expect_network().return_const(Network::Regtest);
    window
        .expect_get_weights_from_start_hash()
        .returning(|_, _, _| Ok(fixture_weights()));
    let validator = DefaultShareValidator::with_time_provider(pool_difficulty, at_weak_time())
        .for_chain(Chain::BitcoinCash)
        .with_target_ceiling(CompactTarget::from_consensus(EASY));

    let relayed = validator.validate_relayed_weak_share(
        &weak_share,
        &store,
        &RwLock::new(window),
        &mut WeakPayoutCache::new(),
    );
    let error = validator
        .validate_carried_weak_headers(&carrier, &store)
        .unwrap_err();

    assert!(relayed.is_ok(), "{}", relayed.unwrap_err());
    assert_eq!(error.kind, FailureKind::Consensus);
    assert!(error.message.contains("after its carrier's"), "{error}");
}

/// Whether a weak share asks is remembered with its pass, so the second
/// share that carries it is held to its count of asking weak shares too.
#[test]
fn a_share_miscounting_the_asks_of_checked_weak_shares_is_refused() {
    let (asking, silent, store, pool_difficulty) = asking_fixture();
    let parent_hash = asking.header.prev_share_blockhash.to_string();
    let counting = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .prev_share_blockhash(parent_hash.clone())
        .weak_shares(vec![asking.clone(), silent.clone()])
        .weak_asking(1)
        .build();
    let miscounting = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x33; 20]))
        .prev_share_blockhash(parent_hash)
        .weak_shares(vec![asking, silent])
        .weak_asking(0)
        .build();
    let validator = DefaultShareValidator::new(pool_difficulty)
        .for_chain(Chain::BitcoinCash)
        .with_target_ceiling(CompactTarget::from_consensus(EASY));

    let first = validator.validate_carried_weak_headers(&counting, &store);
    let recounted = validator.validate_carried_weak_headers(&counting, &store);
    let error = validator
        .validate_carried_weak_headers(&miscounting, &store)
        .unwrap_err();

    assert!(first.is_ok(), "{}", first.unwrap_err());
    assert!(recounted.is_ok(), "{}", recounted.unwrap_err());
    assert_eq!(error.kind, FailureKind::Consensus);
}

/// A pass covers the bytes that were checked. The same proof of work with
/// another coinbase value is checked, and does not pay its window.
#[test]
fn another_encoding_of_a_checked_weak_share_is_checked() {
    let (weak_share, store, pool_difficulty) = header_rule_fixture();
    let mut altered = weak_share.clone();
    altered.coinbase_value += 1;
    let first = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .weak_shares(vec![weak_share.clone()])
        .build();
    let second = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x33; 20]))
        .weak_shares(vec![altered.clone()])
        .build();
    let mut window = MockPplnsWindow::default();
    window.expect_network().return_const(Network::Regtest);
    window
        .expect_get_weights_from_start_hash()
        .returning(|_, _, _| Ok(fixture_weights()));
    let window = Arc::new(RwLock::new(window));
    let validator = DefaultShareValidator::new(pool_difficulty)
        .for_chain(Chain::BitcoinCash)
        .with_target_ceiling(CompactTarget::from_consensus(EASY));

    let first_result = validator.validate_carried_weak_coinbases(&first, &store, &window);
    let error = validator
        .validate_carried_weak_coinbases(&second, &store, &window)
        .unwrap_err();

    assert_eq!(altered.pow_hash(), weak_share.pow_hash());
    assert!(first_result.is_ok(), "{}", first_result.unwrap_err());
    assert_eq!(error.kind, FailureKind::Consensus);
}

/// A weak share that does not pay its window is refused every time.
#[test]
fn a_weak_share_that_failed_is_refused_again() {
    let (weak_share, store, pool_difficulty) = header_rule_fixture();
    let carrier = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .weak_shares(vec![weak_share])
        .build();
    let mut window = MockPplnsWindow::default();
    window.expect_network().return_const(Network::Regtest);
    window
        .expect_get_weights_from_start_hash()
        .times(2)
        .returning(|_, _, _| Ok(other_weights()));
    let window = Arc::new(RwLock::new(window));
    let validator = DefaultShareValidator::new(pool_difficulty)
        .for_chain(Chain::BitcoinCash)
        .with_target_ceiling(CompactTarget::from_consensus(EASY));

    let first = validator
        .validate_carried_weak_coinbases(&carrier, &store, &window)
        .unwrap_err();
    let second = validator
        .validate_carried_weak_coinbases(&carrier, &store, &window)
        .unwrap_err();

    assert_eq!(first.kind, FailureKind::Consensus);
    assert_eq!(second.kind, FailureKind::Consensus);
}

/// The two halves of the check run in two workers, and one half passing
/// says nothing about the other: a weak share whose header rules passed is
/// still refused when its coinbase does not pay its window.
#[test]
fn a_weak_share_that_passed_its_header_rules_still_has_its_coinbase_checked() {
    let (asking, silent, store, pool_difficulty) = asking_fixture();
    let carrier = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .prev_share_blockhash(asking.header.prev_share_blockhash.to_string())
        .weak_shares(vec![asking, silent])
        .weak_asking(1)
        .build();
    let mut window = MockPplnsWindow::default();
    window.expect_network().return_const(Network::Regtest);
    window
        .expect_get_weights_from_start_hash()
        .returning(|_, _, _| Ok(other_weights()));
    let window = Arc::new(RwLock::new(window));
    let validator = DefaultShareValidator::new(pool_difficulty)
        .for_chain(Chain::BitcoinCash)
        .with_target_ceiling(CompactTarget::from_consensus(EASY));

    let headers = validator.validate_carried_weak_headers(&carrier, &store);
    let error = validator
        .validate_carried_weak_coinbases(&carrier, &store, &window)
        .unwrap_err();

    assert!(headers.is_ok(), "{}", headers.unwrap_err());
    assert_eq!(error.kind, FailureKind::Consensus);
}

//* Parallel check tests. A share's weak shares are checked on several
//* threads, and the verdict must be the one checking them one by one gives:
//* the first failing weak share's, in carried order.

/// 32 carried weak shares: the 2nd is on a parent not stored yet, found
/// after its other header rules, and the 3rd is more than two minutes after
/// its carrier, found at once. One by one, the check stops at the 2nd,
/// `Recoverable`, and never reaches the 3rd's `Consensus`; on several
/// threads the 3rd fails first, and the verdict is still the 2nd's.
#[test]
fn carried_weak_headers_give_the_first_failure_in_carried_order() {
    let parent = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x11; 20]))
        .bits(CompactTarget::from_consensus(EASY))
        .build()
        .header;
    let parent_hash = parent.block_hash();
    let missing_parent = BlockHash::from_byte_array([0x99; 32]);
    let distribution = HashMap::from([(
        PayoutAddress::from(Address::p2pkh(
            PubkeyHash::from_byte_array([0x55; 20]),
            Network::Regtest,
        )),
        1u128,
    )]);
    let weak_share_on = |parent_hash, time, nonce| {
        build_test_weak_share(TestWeakShare {
            parent_hash,
            bits: CompactTarget::from_consensus(HARD),
            minimum: CompactTarget::from_consensus(HARD),
            weak_ratio: next_weak_ratio(WEAK_RATIO_MAX, 0, 0),
            distribution: &distribution,
            time,
            nonce,
        })
    };
    let mut weak_shares: Vec<WeakShare> = (0..32)
        .map(|nonce| weak_share_on(parent_hash, WEAK_TIME, nonce))
        .collect();
    weak_shares[1] = weak_share_on(missing_parent, WEAK_TIME, 1);
    weak_shares[2] = weak_share_on(parent_hash, WEAK_TIME + 121, 2);
    let carrier = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .time(WEAK_TIME)
        .weak_shares(weak_shares)
        .build();
    let mut pool_difficulty = MockPoolDifficulty::default();
    pool_difficulty
        .expect_calculate_target_clamped()
        .returning(|_| CompactTarget::from_consensus(HARD));
    let mut store = MockChainStoreHandle::default();
    let asert_parent = AsertParent::from_header(&parent, 0, 0);
    store.expect_get_asert_parent().returning(move |hash| {
        if *hash == missing_parent {
            Err(StoreError::NotFound(format!("share {hash}")))
        } else {
            Ok(asert_parent)
        }
    });
    store
        .expect_get_share_header()
        .returning(move |_| Ok(parent.clone()));
    store.expect_get_block_metadata().returning(|_| {
        Ok(BlockMetadata {
            expected_height: Some(0),
            chain_work: Work::from_le_bytes([0u8; 32]),
            status: Status::BlockValid,
            chain: ChainMembership::Confirmed,
        })
    });
    let validator = DefaultShareValidator::new(pool_difficulty)
        .for_chain(Chain::BitcoinCash)
        .with_target_ceiling(CompactTarget::from_consensus(EASY));

    let error = validator
        .validate_carried_weak_headers(&carrier, &store)
        .unwrap_err();

    assert_eq!(error.kind, FailureKind::Recoverable, "{error}");
    assert!(error.message.contains("parent"), "{error}");
    assert_eq!(error.into_missing_shares(), [missing_parent]);
}

/// Bitcoin Cash block X lost an orphan race. Node A learned X while it was
/// its BCHN's tip, and carries a weak share mined on X, though no share was
/// mined on X. Node B's BCHN never had X as its tip, so B cannot decide the
/// carrier, and nothing but the carrier's message could tell it X. The
/// message node A sends with the carrier (a `GetData` answer or a relay)
/// now carries X, and once B learns the carried headers it validates the
/// carrier. Block 1, X's parent, is on both nodes' best chain; X carries
/// real regtest proof of work, since node B checks it. Node B's validator
/// reads its real store through the mock.
#[tokio::test]
async fn a_carrier_of_a_weak_share_on_an_unseen_bch_block_validates_once_its_headers_arrive() {
    let easy = CompactTarget::from_consensus(EASY);
    let regtest_bits = CompactTarget::from_consensus(0x207f_ffff);
    let genesis = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x11; 20]))
        .bits(easy)
        .time(1_700_000_000)
        .nonce(0x0f20_0000)
        .build();
    let main = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x11; 20]))
        .prev_share_blockhash(genesis.block_hash().to_string())
        .bits(easy)
        .time(1_700_000_040)
        .nonce(0x0f20_0001)
        .build();
    let best_block = KnownBchHeader {
        height: 1,
        header: Header {
            version: block::Version::from_consensus(0x2000_0000),
            prev_blockhash: BlockHash::from_byte_array([0x42; 32]),
            merkle_root: TxMerkleNode::from_byte_array([0x43; 32]),
            time: 1_700_000_000,
            bits: regtest_bits,
            nonce: 0,
        },
        ticks: 600,
        next_interval: 600,
    };
    let stale_header = Header {
        version: block::Version::from_consensus(0x2000_0000),
        prev_blockhash: best_block.block_hash(),
        merkle_root: TxMerkleNode::from_byte_array([0x44; 32]),
        time: 1_700_000_600,
        bits: regtest_bits,
        nonce: 0,
    };
    assert!(Target::from_compact(regtest_bits).is_met_by(stale_header.block_hash()));
    let stale_block = KnownBchHeader {
        height: 2,
        header: stale_header,
        ticks: 1_200,
        next_interval: 600,
    };
    let mut weak_share = build_test_weak_share(TestWeakShare {
        parent_hash: main.block_hash(),
        bits: CompactTarget::from_consensus(HARD),
        minimum: CompactTarget::from_consensus(HARD),
        weak_ratio: next_weak_ratio(WEAK_RATIO_MAX, 0, 0),
        distribution: &HashMap::from([(
            PayoutAddress::from(Address::p2pkh(
                PubkeyHash::from_byte_array([0x55; 20]),
                Network::Regtest,
            )),
            1u128,
        )]),
        time: WEAK_TIME,
        nonce: 1,
    });
    weak_share.header.bitcoin_header.prev_blockhash = stale_block.block_hash();
    let carrier = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .prev_share_blockhash(main.block_hash().to_string())
        .time(WEAK_TIME)
        .weak_shares(vec![weak_share])
        .build();

    let (node_a, _directory_a) = setup_test_chain_store_handle(true).await;
    node_a.init_or_setup_genesis(genesis.clone()).await.unwrap();
    confirm_test_block(&node_a, &main).await;
    node_a
        .add_bch_headers(vec![best_block, stale_block])
        .await
        .unwrap();
    node_a
        .set_bch_best_chain(vec![(best_block.height, best_block.block_hash())], 1)
        .await
        .unwrap();
    let (node_b, _directory_b) = setup_test_chain_store_handle(true).await;
    node_b.init_or_setup_genesis(genesis.clone()).await.unwrap();
    confirm_test_block(&node_b, &main).await;
    node_b.add_bch_headers(vec![best_block]).await.unwrap();

    let mut pool_difficulty = MockPoolDifficulty::default();
    pool_difficulty
        .expect_calculate_target_clamped()
        .returning(|_| CompactTarget::from_consensus(HARD));
    let validator = DefaultShareValidator::new(pool_difficulty)
        .for_chain(Chain::BitcoinCash)
        .with_target_ceiling(easy)
        .with_bitcoin_cash_network(Some(BitcoinCashNetwork::Regtest));
    let mut node_b_reads = MockChainStoreHandle::default();
    let handle = node_b.clone();
    node_b_reads
        .expect_get_asert_parent()
        .returning(move |hash| handle.get_asert_parent(hash));
    let handle = node_b.clone();
    node_b_reads
        .expect_get_share_header()
        .returning(move |hash| handle.get_share_header(hash));
    let handle = node_b.clone();
    node_b_reads
        .expect_get_block_metadata()
        .returning(move |hash| handle.get_block_metadata(hash));
    let handle = node_b.clone();
    node_b_reads
        .expect_get_block_metadata_batch()
        .returning(move |hashes| handle.get_block_metadata_batch(hashes));
    let handle = node_b.clone();
    node_b_reads
        .expect_get_weak_summaries()
        .returning(move |hashes| handle.get_weak_summaries(hashes));
    let handle = node_b.clone();
    node_b_reads
        .expect_get_bch_header()
        .returning(move |hash| handle.get_bch_header(hash));

    let before = validator.validate_carried_weak_headers(&carrier, &node_b_reads);
    let carried = node_a.carried_bch_headers(
        std::slice::from_ref(&carrier.header),
        &carrier.weak_shares,
        carried_header_room(&carrier),
    );
    let learned = accept_carried(
        &carried,
        |hash| node_b.get_bch_header(hash).ok().flatten(),
        &validator.bch_header_rules().unwrap(),
        stale_header.time,
    );
    node_b
        .add_bch_headers(learned.accepted.clone())
        .await
        .unwrap();
    let after = validator.validate_carried_weak_headers(&carrier, &node_b_reads);

    assert_eq!(before.unwrap_err().kind, FailureKind::Recoverable);
    assert_eq!(carried, vec![stale_header]);
    assert_eq!(learned.failure, None);
    assert_eq!(learned.accepted.len(), 1);
    assert!(after.is_ok(), "{}", after.unwrap_err());
}

fn weak_share_paying_weights(
    owner_hash: [u8; 20],
    parent_hash: BlockHash,
    weights: &PplnsWeights,
    nonce: u32,
) -> WeakShare {
    weak_share_within_limit(owner_hash, parent_hash, weights, nonce, CoinbaseLimit::NONE)
}

/// [`weak_share_paying_weights`] whose header sets `limit` on its coinbase.
fn weak_share_within_limit(
    owner_hash: [u8; 20],
    parent_hash: BlockHash,
    weights: &PplnsWeights,
    nonce: u32,
    limit: CoinbaseLimit,
) -> WeakShare {
    let payout = PayoutAddress::from(Address::p2pkh(
        PubkeyHash::from_byte_array(owner_hash),
        Network::Regtest,
    ));
    let mut base = TestShareBlockBuilder::new()
        .prev_share_blockhash(parent_hash.to_string())
        .share_owner(ShareOwner::CashP2pkh(owner_hash))
        .nonce(nonce)
        .coinbase_limit(limit)
        .build();
    base.header.miner_bitcoin_address = payout;
    base.header.bits = CompactTarget::from_consensus(HARD);
    base.header.asert_bits = CompactTarget::from_consensus(HARD);
    base.header.wanted_bits = CompactTarget::from_consensus(HARD);
    base.header.weak_ratio = GENESIS_WEAK_RATIO;
    base.header.time = WEAK_TIME;
    base.header.bitcoin_height = 1;
    base.header.coinbase_proof = CoinbaseProof::default();
    let built = build_test_share_paying(base, weights, 5_000_000_000, None);
    WeakShare {
        header: built.header,
        coinbase_script_sig: built.bitcoin_coinbase.input[0].script_sig.clone(),
        coinbase_value: 5_000_000_000,
        merkle_branch: Vec::new(),
    }
}

#[test]
fn two_miners_weak_shares_at_height_one_do_not_poison_payout_cache() {
    let parent_hash = BlockHash::from_byte_array([0x66; 32]);
    let owner_a = [0x41; 20];
    let owner_b = [0x42; 20];
    let payout_a = PayoutAddress::from(Address::p2pkh(
        PubkeyHash::from_byte_array(owner_a),
        Network::Regtest,
    ));
    let payout_b = PayoutAddress::from(Address::p2pkh(
        PubkeyHash::from_byte_array(owner_b),
        Network::Regtest,
    ));
    let weights_a = PplnsWeights::without_levels(HashMap::from([(payout_a.clone(), 10u128)]));
    let weights_b = PplnsWeights::without_levels(HashMap::from([(payout_b, 10u128)]));

    let weak_a = weak_share_paying_weights(owner_a, parent_hash, &weights_a, 1);
    let weak_b = weak_share_paying_weights(owner_b, parent_hash, &weights_b, 2);
    let weak_b_paying_a = weak_share_paying_weights(owner_b, parent_hash, &weights_a, 3);

    let mut window = MockPplnsWindow::default();
    window.expect_network().return_const(Network::Regtest);
    window
        .expect_get_weights_from_start_hash()
        .times(1)
        .returning(move |anchor, paying_block, _| {
            Err(WindowError::PaysNoEntry {
                anchor,
                bch_prev: paying_block.bch_prev.unwrap_or_else(BlockHash::all_zeros),
            })
        });
    let validator =
        DefaultShareValidator::new(MockPoolDifficulty::default()).for_chain(Chain::BitcoinCash);
    let mut cache = WeakPayoutCache::new();

    let first = validator.validate_weak_share_coinbase(
        &weak_a,
        &MockChainStoreHandle::default(),
        &mut window,
        &mut cache,
    );
    let second = validator.validate_weak_share_coinbase(
        &weak_b,
        &MockChainStoreHandle::default(),
        &mut window,
        &mut cache,
    );
    let third = validator.validate_weak_share_coinbase(
        &weak_b_paying_a,
        &MockChainStoreHandle::default(),
        &mut window,
        &mut cache,
    );

    assert!(first.is_ok(), "{}", first.unwrap_err());
    assert!(second.is_ok(), "{}", second.unwrap_err());
    assert_eq!(third.unwrap_err().kind, FailureKind::Consensus);
}

/// Two weak shares on one template, one of them within a coinbase limit of
/// its own, have different coinbases: each is checked against the payouts of
/// its own limit, whichever a node saw first.
#[test]
fn weak_shares_of_two_coinbase_limits_on_one_template_are_paid_by_their_own() {
    let parent_hash = BlockHash::from_byte_array([0x68; 32]);
    let weights = PplnsWeights::without_levels(
        (1..=120u8)
            .map(|byte| {
                (
                    PayoutAddress::from(Address::p2pkh(
                        PubkeyHash::from_byte_array([byte; 20]),
                        Network::Regtest,
                    )),
                    u128::from(byte) * 1_000,
                )
            })
            .collect(),
    );
    let whole = weak_share_paying_weights([0x41; 20], parent_hash, &weights, 1);
    let limited = weak_share_within_limit(
        [0x42; 20],
        parent_hash,
        &weights,
        2,
        CoinbaseLimit::at_most(2_000).unwrap(),
    );
    let mut window = MockPplnsWindow::default();
    window.expect_network().return_const(Network::Regtest);
    window
        .expect_get_weights_from_start_hash()
        .returning(move |_, _, _| Ok(weights.clone()));
    let validator =
        DefaultShareValidator::new(MockPoolDifficulty::default()).for_chain(Chain::BitcoinCash);
    let mut cache = WeakPayoutCache::new();

    let first = validator.validate_weak_share_coinbase(
        &whole,
        &MockChainStoreHandle::default(),
        &mut window,
        &mut cache,
    );
    let second = validator.validate_weak_share_coinbase(
        &limited,
        &MockChainStoreHandle::default(),
        &mut window,
        &mut cache,
    );

    assert!(first.is_ok(), "{}", first.unwrap_err());
    assert!(second.is_ok(), "{}", second.unwrap_err());
}
