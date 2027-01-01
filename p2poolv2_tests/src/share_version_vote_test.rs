// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! A Bitcoin Cash share chain switches from share version 1 to version 2 by
//! the work that voted for it: the validator, the store and the count of the
//! votes together, on a chain as high as the vote is deep.

use bitcoin::CompactTarget;
use p2poolv2_lib::address::share_owner::ShareOwner;
use p2poolv2_lib::config::Chain;
use p2poolv2_lib::pool_difficulty::PoolDifficulty;
use p2poolv2_lib::shares::chain::chain_store_handle::ChainStoreHandle;
use p2poolv2_lib::shares::share_block::{MAX_POOL_TARGET, ShareHeader};
use p2poolv2_lib::shares::share_version::{
    MAX_SUPPORTED_SHARE_VERSION, SHARE_VERSION_VOTE_DEPTH, SHARE_VERSION_VOTE_SPAN, ShareVersion,
    next_share_version,
};
use p2poolv2_lib::shares::validation::{
    DefaultShareValidator, FailureKind, ShareValidator, ValidationError,
};
use p2poolv2_lib::test_utils::{
    TestShareBlockBuilder, confirm_test_headers, setup_test_chain_store_handle,
    store_test_header_chain,
};
use tempfile::TempDir;

/// A version 1 chain whose tip is a full vote depth up, holding the shares a
/// switch at the tip reads: the vote span at heights 1 to 2,592, whose newest
/// `votes_for_two` shares desire version 2 and the rest version 1, and the
/// tip. Every share has the same work. Gives the tip's header, for a child.
async fn chain_with_votes_for_two(votes_for_two: u32) -> (ChainStoreHandle, TempDir, ShareHeader) {
    let (store, store_dir) = setup_test_chain_store_handle(false).await;
    let template = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .bits(CompactTarget::from_consensus(MAX_POOL_TARGET))
        .build()
        .header;
    let mut span = store_test_header_chain(
        &store,
        &template,
        SHARE_VERSION_VOTE_SPAN,
        |depth, header| {
            header.share_version = ShareVersion {
                version: 1,
                desired_version: if depth < votes_for_two { 2 } else { 1 },
            };
        },
    );
    span.reverse();
    confirm_test_headers(&store, 1, &span);
    let tip = store_test_header_chain(&store, &template, 1, |_, _| {});
    confirm_test_headers(&store, SHARE_VERSION_VOTE_DEPTH, &tip);
    let tip = store.get_share_header(&tip[0]).unwrap();
    assert_eq!(tip.share_version.version, 1);
    (store, store_dir, tip)
}

/// The validator's verdict on a share of `share_version` on `parent`.
fn verdict_on_a_child(
    store: &ChainStoreHandle,
    parent: &ShareHeader,
    share_version: ShareVersion,
) -> Result<(), ValidationError> {
    let child = TestShareBlockBuilder::new()
        .prev_share_blockhash(parent.block_hash().to_string())
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .share_version(share_version)
        .build()
        .header;
    DefaultShareValidator::new(PoolDifficulty::new(parent.bits, parent.time, 0))
        .for_chain(Chain::BitcoinCash)
        .validate_share_version(&child, store)
}

const FOLLOWS_TWO: ShareVersion = ShareVersion {
    version: 2,
    desired_version: 2,
};

/// 60% of 2,592 votes is 1,555.2, so 1,556 are enough.
#[tokio::test]
async fn a_share_switches_to_version_two_with_sixty_percent_of_the_vote() {
    let (store, _store_dir, tip) = chain_with_votes_for_two(1_556).await;
    verdict_on_a_child(&store, &tip, FOLLOWS_TWO).unwrap();
}

#[tokio::test]
async fn a_share_that_switches_one_vote_short_of_sixty_percent_is_invalid() {
    let (store, _store_dir, tip) = chain_with_votes_for_two(1_555).await;
    let error = verdict_on_a_child(&store, &tip, FOLLOWS_TWO).unwrap_err();
    assert_eq!(error.kind(), FailureKind::Consensus);
    assert!(error.to_string().contains("without 60%"), "{error}");
}

/// The rule allows the switch from 60%, and does not ask for it: a share may
/// stay at version 1 even with every vote for version 2.
#[tokio::test]
async fn a_share_may_stay_at_version_one_with_every_vote_for_version_two() {
    let (store, _store_dir, tip) = chain_with_votes_for_two(SHARE_VERSION_VOTE_SPAN).await;
    verdict_on_a_child(&store, &tip, ShareVersion::CURRENT).unwrap();
}

/// This build makes version 2 shares from 95% of the vote, 2,462.4 of 2,592.
#[tokio::test]
async fn a_node_makes_version_two_shares_from_ninety_five_percent_of_the_vote() {
    let (store, _store_dir, tip) = chain_with_votes_for_two(2_463).await;
    let next = next_share_version(tip.share_version.version, SHARE_VERSION_VOTE_DEPTH, || {
        store.tally_share_version_votes(&tip.block_hash(), SHARE_VERSION_VOTE_DEPTH)
    })
    .unwrap();
    assert_eq!(
        next,
        ShareVersion {
            version: 2,
            desired_version: MAX_SUPPORTED_SHARE_VERSION,
        }
    );
}

#[tokio::test]
async fn a_node_stays_at_version_one_one_vote_short_of_ninety_five_percent() {
    let (store, _store_dir, tip) = chain_with_votes_for_two(2_462).await;
    let next = next_share_version(tip.share_version.version, SHARE_VERSION_VOTE_DEPTH, || {
        store.tally_share_version_votes(&tip.block_hash(), SHARE_VERSION_VOTE_DEPTH)
    })
    .unwrap();
    assert_eq!(next, ShareVersion::CURRENT);
}

/// Once a share follows version 2 its children do too, whatever the votes
/// below them, and none goes back to version 1.
#[tokio::test]
async fn a_chain_at_version_two_stays_there_without_another_vote() {
    let (store, _store_dir, tip) = chain_with_votes_for_two(1_556).await;
    let switched = store_test_header_chain(&store, &tip, 1, |_, header| {
        header.share_version = FOLLOWS_TWO;
    });
    confirm_test_headers(&store, SHARE_VERSION_VOTE_DEPTH + 1, &switched);
    let switched = store.get_share_header(&switched[0]).unwrap();

    verdict_on_a_child(&store, &switched, FOLLOWS_TWO).unwrap();
    let error = verdict_on_a_child(&store, &switched, ShareVersion::CURRENT).unwrap_err();
    assert_eq!(error.kind(), FailureKind::Consensus);
    assert!(error.to_string().contains("cannot follow"), "{error}");
}
