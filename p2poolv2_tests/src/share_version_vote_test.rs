// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! A Bitcoin Cash share chain switches to the newest share version by the
//! work that voted for it: the validator, the store and the count of the votes
//! together, on a chain as high as the vote is deep. The chain starts at the
//! version before the newest, whichever that is: version 0, which never
//! existed, while there is only version 1.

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
    NEWEST_SHARE_VERSION, SHARE_VERSION_BEFORE_NEWEST, TestShareBlockBuilder, confirm_test_headers,
    setup_test_chain_store_handle, store_test_header_chain,
};
use tempfile::TempDir;

/// What a share of a chain that has not switched yet carries when its node
/// votes for the newest version.
const VOTES_FOR_THE_NEWEST: ShareVersion = ShareVersion {
    version: SHARE_VERSION_BEFORE_NEWEST,
    desired_version: MAX_SUPPORTED_SHARE_VERSION,
};

/// A chain at the version before the newest, whose tip is a full vote depth
/// up, holding the shares a switch at the tip reads: the vote span at heights
/// 1 to 2,592, whose newest `votes` shares desire the newest version and the
/// rest their own, and the tip. Every share has the same work. Gives the tip's
/// header, for a child.
async fn chain_with_votes_for_the_newest(votes: u32) -> (ChainStoreHandle, TempDir, ShareHeader) {
    let (store, store_dir) = setup_test_chain_store_handle(false).await;
    let template = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .bits(CompactTarget::from_consensus(MAX_POOL_TARGET))
        .share_version(VOTES_FOR_THE_NEWEST)
        .build()
        .header;
    let mut span = store_test_header_chain(
        &store,
        &template,
        SHARE_VERSION_VOTE_SPAN,
        |depth, header| {
            if depth >= votes {
                header.share_version.desired_version = SHARE_VERSION_BEFORE_NEWEST;
            }
        },
    );
    span.reverse();
    confirm_test_headers(&store, 1, &span);
    let tip = store_test_header_chain(&store, &template, 1, |_, _| {});
    confirm_test_headers(&store, SHARE_VERSION_VOTE_DEPTH, &tip);
    let tip = store.get_share_header(&tip[0]).unwrap();
    assert_eq!(tip.share_version.version, SHARE_VERSION_BEFORE_NEWEST);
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

/// 60% of 2,592 votes is 1,555.2, so 1,556 are enough.
#[tokio::test]
async fn a_share_switches_to_the_next_version_with_sixty_percent_of_the_vote() {
    let (store, _store_dir, tip) = chain_with_votes_for_the_newest(1_556).await;
    verdict_on_a_child(&store, &tip, NEWEST_SHARE_VERSION).unwrap();
}

#[tokio::test]
async fn a_share_that_switches_one_vote_short_of_sixty_percent_is_invalid() {
    let (store, _store_dir, tip) = chain_with_votes_for_the_newest(1_555).await;
    let error = verdict_on_a_child(&store, &tip, NEWEST_SHARE_VERSION).unwrap_err();
    assert_eq!(error.kind(), FailureKind::Consensus);
    assert!(error.to_string().contains("without 60%"), "{error}");
}

/// The rule allows the switch from 60%, and does not ask for it: a share may
/// keep its parent's version even with every vote for the next.
#[tokio::test]
async fn a_share_may_keep_its_version_with_every_vote_for_the_next() {
    let (store, _store_dir, tip) = chain_with_votes_for_the_newest(SHARE_VERSION_VOTE_SPAN).await;
    verdict_on_a_child(&store, &tip, VOTES_FOR_THE_NEWEST).unwrap();
}

/// A node makes shares of the next version from 95% of the vote, 2,462.4 of
/// 2,592.
#[tokio::test]
async fn a_node_makes_shares_of_the_next_version_from_ninety_five_percent_of_the_vote() {
    let (store, _store_dir, tip) = chain_with_votes_for_the_newest(2_463).await;
    let next = next_share_version(tip.share_version.version, SHARE_VERSION_VOTE_DEPTH, || {
        store.tally_share_version_votes(&tip.block_hash(), SHARE_VERSION_VOTE_DEPTH)
    })
    .unwrap();
    assert_eq!(next, NEWEST_SHARE_VERSION);
}

#[tokio::test]
async fn a_node_keeps_its_version_one_vote_short_of_ninety_five_percent() {
    let (store, _store_dir, tip) = chain_with_votes_for_the_newest(2_462).await;
    let next = next_share_version(tip.share_version.version, SHARE_VERSION_VOTE_DEPTH, || {
        store.tally_share_version_votes(&tip.block_hash(), SHARE_VERSION_VOTE_DEPTH)
    })
    .unwrap();
    assert_eq!(next, VOTES_FOR_THE_NEWEST);
}

/// Once a share follows the next version its children do too, whatever the
/// votes below them, and none goes back.
#[tokio::test]
async fn a_chain_that_switched_stays_there_without_another_vote() {
    let (store, _store_dir, tip) = chain_with_votes_for_the_newest(1_556).await;
    let switched = store_test_header_chain(&store, &tip, 1, |_, header| {
        header.share_version = NEWEST_SHARE_VERSION;
    });
    confirm_test_headers(&store, SHARE_VERSION_VOTE_DEPTH + 1, &switched);
    let switched = store.get_share_header(&switched[0]).unwrap();

    verdict_on_a_child(&store, &switched, NEWEST_SHARE_VERSION).unwrap();
    let error = verdict_on_a_child(&store, &switched, VOTES_FOR_THE_NEWEST).unwrap_err();
    assert_eq!(error.kind(), FailureKind::Consensus);
    assert!(error.to_string().contains("cannot follow"), "{error}");
}
