// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::VERSION_TALLIES_KEPT;
use crate::shares::share_version::{
    SHARE_VERSION_VOTE_DEPTH, SHARE_VERSION_VOTE_SPAN, VersionTally,
};
use crate::shares::validation::tally_share_version_votes_between;
use crate::store::writer::StoreError;
use crate::test_utils::{
    TestShareBlockBuilder, confirm_test_headers, setup_test_chain_store_handle,
    store_test_header_chain,
};
use bitcoin::hashes::Hash;
use bitcoin::{BlockHash, CompactTarget, Work};
use p2poolv2_wallet::share_owner::ShareOwner;

/// None of these shares is confirmed, as while headers sync, so the count
/// follows parent links. Only the span desires version 2; its immediate
/// neighbours desire 3.
#[tokio::test]
async fn share_version_tally_counts_exactly_the_stored_vote_span() {
    let (chain_store_handle, _store_dir) = setup_test_chain_store_handle(false).await;
    let template = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .build()
        .header;
    let first = SHARE_VERSION_VOTE_DEPTH - SHARE_VERSION_VOTE_SPAN;
    let hashes = store_test_header_chain(
        &chain_store_handle,
        &template,
        SHARE_VERSION_VOTE_DEPTH + 1,
        |depth, header| {
            header.bits = CompactTarget::from_consensus(0x207fffff);
            header.share_version.desired_version =
                if (first..SHARE_VERSION_VOTE_DEPTH).contains(&depth) {
                    2
                } else {
                    3
                };
        },
    );

    // Work is 2 per header: all 2,592 votes, including both span endpoints.
    assert_eq!(SHARE_VERSION_VOTE_SPAN, 2_592);
    let mut expected = VersionTally::default();
    expected.add(2, Work::from_hex("0x1440").unwrap());
    let tally = chain_store_handle
        .tally_share_version_votes(&hashes[0], SHARE_VERSION_VOTE_DEPTH)
        .unwrap();
    assert_eq!(tally, expected);
    assert!(!tally.supports(3, 1));

    // Moving the parent by one drops the first version-2 vote and admits the
    // version-3 header immediately after the previous span's last vote.
    let mut shifted_expected = VersionTally::default();
    shifted_expected.add(2, Work::from_hex("0x143e").unwrap());
    shifted_expected.add(3, Work::from_hex("0x02").unwrap());
    let shifted_tally = chain_store_handle
        .tally_share_version_votes(&hashes[1], SHARE_VERSION_VOTE_DEPTH - 1)
        .unwrap();
    assert_eq!(shifted_tally, shifted_expected);
}

#[tokio::test]
async fn share_version_tally_stops_at_stored_genesis_before_the_span() {
    let (chain_store_handle, _store_dir) = setup_test_chain_store_handle(false).await;
    let template = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .build()
        .header;
    let hashes = store_test_header_chain(&chain_store_handle, &template, 3, |_, header| {
        header.share_version.desired_version = 2;
    });
    assert_eq!(
        chain_store_handle
            .tally_share_version_votes(&hashes[0], 2)
            .unwrap(),
        VersionTally::default()
    );
}

#[tokio::test]
async fn share_version_tally_skips_stored_genesis_immediately_before_the_span() {
    let (chain_store_handle, _store_dir) = setup_test_chain_store_handle(false).await;
    let template = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .build()
        .header;
    let hashes = store_test_header_chain(
        &chain_store_handle,
        &template,
        SHARE_VERSION_VOTE_DEPTH - SHARE_VERSION_VOTE_SPAN,
        |_, header| {
            header.share_version.desired_version = 2;
        },
    );
    assert_eq!(
        chain_store_handle
            .tally_share_version_votes(
                &hashes[0],
                SHARE_VERSION_VOTE_DEPTH - SHARE_VERSION_VOTE_SPAN - 1
            )
            .unwrap(),
        VersionTally::default()
    );
}

#[tokio::test]
async fn share_version_tally_counts_stored_genesis_as_the_first_vote() {
    let (chain_store_handle, _store_dir) = setup_test_chain_store_handle(false).await;
    let template = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .build()
        .header;
    let hashes = store_test_header_chain(
        &chain_store_handle,
        &template,
        SHARE_VERSION_VOTE_DEPTH - SHARE_VERSION_VOTE_SPAN + 1,
        |_, header| {
            header.bits = CompactTarget::from_consensus(0x207fffff);
            header.share_version.desired_version = 2;
        },
    );
    let mut expected = VersionTally::default();
    expected.add(2, Work::from_hex("0x02").unwrap());
    assert_eq!(
        chain_store_handle
            .tally_share_version_votes(
                &hashes[0],
                SHARE_VERSION_VOTE_DEPTH - SHARE_VERSION_VOTE_SPAN
            )
            .unwrap(),
        expected
    );
}

#[tokio::test]
async fn share_version_tally_stops_at_stored_genesis_inside_the_span() {
    let (chain_store_handle, _store_dir) = setup_test_chain_store_handle(false).await;
    let template = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .build()
        .header;
    let hashes = store_test_header_chain(
        &chain_store_handle,
        &template,
        SHARE_VERSION_VOTE_DEPTH - SHARE_VERSION_VOTE_SPAN + 100,
        |_, header| {
            header.bits = CompactTarget::from_consensus(0x207fffff);
            header.share_version.desired_version = 2;
        },
    );
    // Genesis terminates the walk after exactly 100 shares of work 2.
    let mut expected = VersionTally::default();
    expected.add(2, Work::from_hex("0xc8").unwrap());
    assert_eq!(
        chain_store_handle
            .tally_share_version_votes(
                &hashes[0],
                SHARE_VERSION_VOTE_DEPTH - SHARE_VERSION_VOTE_SPAN + 99
            )
            .unwrap(),
        expected
    );
}

#[tokio::test]
async fn share_version_tally_counts_stored_genesis_as_the_last_vote() {
    let (chain_store_handle, _store_dir) = setup_test_chain_store_handle(false).await;
    let template = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .build()
        .header;
    let hashes = store_test_header_chain(
        &chain_store_handle,
        &template,
        SHARE_VERSION_VOTE_DEPTH,
        |_, header| {
            header.bits = CompactTarget::from_consensus(0x207fffff);
            header.share_version.desired_version = 2;
        },
    );
    let mut expected = VersionTally::default();
    expected.add(2, Work::from_hex("0x1440").unwrap());
    assert_eq!(
        chain_store_handle
            .tally_share_version_votes(&hashes[0], SHARE_VERSION_VOTE_DEPTH - 1)
            .unwrap(),
        expected
    );
}

#[tokio::test]
async fn share_version_tally_between_is_empty_at_the_terminal_hash() {
    let (chain_store_handle, _store_dir) = setup_test_chain_store_handle(false).await;
    assert_eq!(
        tally_share_version_votes_between(BlockHash::all_zeros(), 0, 3, |blockhash| {
            chain_store_handle.get_share_header(blockhash)
        })
        .unwrap(),
        VersionTally::default()
    );
}

#[tokio::test]
async fn share_version_tally_fails_on_a_missing_stored_header() {
    let (chain_store_handle, _store_dir) = setup_test_chain_store_handle(false).await;
    assert!(matches!(
        chain_store_handle.tally_share_version_votes(
            &BlockHash::from_byte_array([0x01; 32]),
            SHARE_VERSION_VOTE_DEPTH
        ),
        Err(StoreError::NotFound(_))
    ));
}

/// The upgrade watch counts the newest shares from the tip itself
/// (`skip = 0`): exactly `count` headers, the tip included.
#[tokio::test]
async fn share_version_tally_between_counts_from_the_start_share_itself() {
    let (chain_store_handle, _store_dir) = setup_test_chain_store_handle(false).await;
    let template = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .build()
        .header;
    let hashes = store_test_header_chain(&chain_store_handle, &template, 6, |depth, header| {
        header.bits = CompactTarget::from_consensus(0x207fffff);
        header.share_version.desired_version = if depth < 3 { 2 } else { 1 };
    });
    let read = |blockhash: &BlockHash| chain_store_handle.get_share_header(blockhash);

    // Three newest: all desire 2 (work 2 each).
    let mut expected = VersionTally::default();
    expected.add(2, Work::from_hex("0x06").unwrap());
    assert_eq!(
        tally_share_version_votes_between(hashes[0], 0, 3, read).unwrap(),
        expected
    );
    // Four newest: one more, desiring 1.
    expected.add(1, Work::from_hex("0x02").unwrap());
    assert_eq!(
        tally_share_version_votes_between(hashes[0], 0, 4, read).unwrap(),
        expected
    );
    // Skipping one starts at the tip's parent.
    let mut skipped = VersionTally::default();
    skipped.add(2, Work::from_hex("0x04").unwrap());
    skipped.add(1, Work::from_hex("0x02").unwrap());
    assert_eq!(
        tally_share_version_votes_between(hashes[0], 1, 3, read).unwrap(),
        skipped
    );
}

/// Near the confirmed tip the span is read by height, with no walk down to
/// it: this parent links to no stored share, so a walk would count nothing.
/// The span's neighbours, at heights 0 and 2,593, desire version 3 and are not
/// counted.
#[tokio::test]
async fn share_version_tally_reads_a_confirmed_span_by_height() {
    let (chain_store_handle, _store_dir) = setup_test_chain_store_handle(false).await;
    let template = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .build()
        .header;
    let mut span = store_test_header_chain(
        &chain_store_handle,
        &template,
        SHARE_VERSION_VOTE_SPAN + 2,
        |depth, header| {
            header.bits = CompactTarget::from_consensus(0x207fffff);
            header.share_version.desired_version = if (1..=SHARE_VERSION_VOTE_SPAN).contains(&depth)
            {
                2
            } else {
                3
            };
        },
    );
    span.reverse();
    confirm_test_headers(&chain_store_handle, 0, &span);
    let parent = store_test_header_chain(&chain_store_handle, &template, 1, |_, _| {});
    confirm_test_headers(&chain_store_handle, SHARE_VERSION_VOTE_DEPTH, &parent);

    let mut expected = VersionTally::default();
    expected.add(2, Work::from_hex("0x1440").unwrap());
    assert_eq!(
        chain_store_handle
            .tally_share_version_votes(&parent[0], SHARE_VERSION_VOTE_DEPTH)
            .unwrap(),
        expected
    );
}

/// A parent on a branch follows its links only down to the confirmed chain,
/// two shares below it here, and reads the span by height from there.
#[tokio::test]
async fn share_version_tally_of_a_branch_reads_the_confirmed_span_below_it() {
    let (chain_store_handle, _store_dir) = setup_test_chain_store_handle(false).await;
    let template = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .build()
        .header;
    let mut span = store_test_header_chain(
        &chain_store_handle,
        &template,
        SHARE_VERSION_VOTE_SPAN + 2,
        |depth, header| {
            header.bits = CompactTarget::from_consensus(0x207fffff);
            header.share_version.desired_version = if (1..=SHARE_VERSION_VOTE_SPAN).contains(&depth)
            {
                2
            } else {
                3
            };
        },
    );
    span.reverse();
    confirm_test_headers(&chain_store_handle, 0, &span);
    let branch = store_test_header_chain(&chain_store_handle, &template, 3, |_, _| {});
    confirm_test_headers(
        &chain_store_handle,
        SHARE_VERSION_VOTE_DEPTH - 2,
        &branch[2..],
    );

    let mut expected = VersionTally::default();
    expected.add(2, Work::from_hex("0x1440").unwrap());
    assert_eq!(
        chain_store_handle
            .tally_share_version_votes(&branch[0], SHARE_VERSION_VOTE_DEPTH)
            .unwrap(),
        expected
    );
}

/// A confirmed span with a share missing is an error, never a smaller count,
/// and is not kept: once the share is there the count is whole.
#[tokio::test]
async fn share_version_tally_refuses_a_confirmed_span_with_a_gap() {
    let (chain_store_handle, _store_dir) = setup_test_chain_store_handle(false).await;
    let template = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .build()
        .header;
    let mut span = store_test_header_chain(
        &chain_store_handle,
        &template,
        SHARE_VERSION_VOTE_SPAN + 2,
        |depth, header| {
            header.bits = CompactTarget::from_consensus(0x207fffff);
            header.share_version.desired_version = if (1..=SHARE_VERSION_VOTE_SPAN).contains(&depth)
            {
                2
            } else {
                3
            };
        },
    );
    span.reverse();
    confirm_test_headers(&chain_store_handle, 0, &span[..1_000]);
    confirm_test_headers(&chain_store_handle, 1_001, &span[1_001..]);
    let parent = store_test_header_chain(&chain_store_handle, &template, 1, |_, _| {});
    confirm_test_headers(&chain_store_handle, SHARE_VERSION_VOTE_DEPTH, &parent);

    let error = chain_store_handle
        .tally_share_version_votes(&parent[0], SHARE_VERSION_VOTE_DEPTH)
        .unwrap_err();
    assert!(
        matches!(&error, StoreError::NotFound(message) if message.contains("2591 of the 2592")),
        "{error}"
    );

    confirm_test_headers(&chain_store_handle, 1_000, &span[1_000..1_001]);
    let mut expected = VersionTally::default();
    expected.add(2, Work::from_hex("0x1440").unwrap());
    assert_eq!(
        chain_store_handle
            .tally_share_version_votes(&parent[0], SHARE_VERSION_VOTE_DEPTH)
            .unwrap(),
        expected
    );
}

/// Every clone of a handle shares the counts it keeps, one for each parent.
/// The parents here are below the vote depth, whose count reads no store.
#[tokio::test]
async fn share_version_tallies_are_kept_once_for_every_clone_of_a_handle() {
    let (chain_store_handle, _store_dir) = setup_test_chain_store_handle(false).await;
    let first = BlockHash::from_byte_array([0x01; 32]);
    let second = BlockHash::from_byte_array([0x02; 32]);
    let clone = chain_store_handle.clone();

    chain_store_handle
        .tally_share_version_votes(&first, 0)
        .unwrap();
    clone.tally_share_version_votes(&first, 0).unwrap();
    clone.tally_share_version_votes(&second, 0).unwrap();

    let kept = chain_store_handle.version_tallies.lock().unwrap();
    assert_eq!(kept.len(), 2);
    assert_eq!(kept[0].0, first);
    assert_eq!(kept[1].0, second);
}

/// One parent more than a handle keeps counts for drops the oldest count and
/// no other.
#[tokio::test]
async fn share_version_tallies_drop_the_oldest_past_the_limit() {
    let (chain_store_handle, _store_dir) = setup_test_chain_store_handle(false).await;
    let parents: Vec<BlockHash> = (0..=VERSION_TALLIES_KEPT as u8)
        .map(|byte| BlockHash::from_byte_array([byte; 32]))
        .collect();
    parents[..VERSION_TALLIES_KEPT].iter().for_each(|parent| {
        chain_store_handle
            .tally_share_version_votes(parent, 0)
            .unwrap();
    });
    assert_eq!(
        chain_store_handle.version_tallies.lock().unwrap()[0].0,
        parents[0]
    );

    chain_store_handle
        .tally_share_version_votes(&parents[VERSION_TALLIES_KEPT], 0)
        .unwrap();

    let kept = chain_store_handle.version_tallies.lock().unwrap();
    assert_eq!(kept.len(), VERSION_TALLIES_KEPT);
    assert_eq!(kept[0].0, parents[1]);
    assert_eq!(
        kept[VERSION_TALLIES_KEPT - 1].0,
        parents[VERSION_TALLIES_KEPT]
    );
}
