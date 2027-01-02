// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;
use crate::store::STORE_FORMAT_VERSION;
use crate::test_utils::TestShareBlockBuilder;
use p2poolv2_config::{
    BUILTIN_TRUSTED_SHARE_CHIPNET, BUILTIN_TRUSTED_SHARE_MAINNET, BUILTIN_TRUSTED_SHARE_SCALENET,
    BuiltInTrustedShare, TrustedShare,
};
use tempfile::tempdir;

/// A share built into the release lies on the chain this build validates. A
/// rule change that starts the chain anew raises the store format, and the
/// share of the old chain has to leave the release with it: the new chain has
/// another share at its height, and every node would stop there.
#[test]
fn a_built_in_trusted_share_lies_on_the_chain_of_this_store_format() {
    let of_this_format = |share: BuiltInTrustedShare| share.store_format == STORE_FORMAT_VERSION;
    assert!(BUILTIN_TRUSTED_SHARE_MAINNET.is_none_or(of_this_format));
    assert!(BUILTIN_TRUSTED_SHARE_CHIPNET.is_none_or(of_this_format));
    assert!(BUILTIN_TRUSTED_SHARE_SCALENET.is_none_or(of_this_format));
}

#[test]
fn share_to_copy_height_requires_depth_above_genesis() {
    assert_eq!(share_to_copy_height(0), None);
    assert_eq!(share_to_copy_height(TRUSTED_SHARE_COPY_DEPTH), None);
    assert_eq!(share_to_copy_height(TRUSTED_SHARE_COPY_DEPTH + 1), Some(1));
    assert_eq!(share_to_copy_height(10_000), Some(1_360));
}

#[test]
fn stale_warning_respects_current_flag_and_14_day_boundary() {
    let now = 1_800_000_000u64;
    let at_limit = ActiveTrustedShare {
        height: 100,
        hash: "aa".repeat(32),
        source: TrustedShareSource::BuiltIn,
        time: Some(now - REORG_LIMIT_AGE_SECS),
    };
    let past_limit = ActiveTrustedShare {
        time: Some(now - REORG_LIMIT_AGE_SECS - 1),
        ..at_limit.clone()
    };
    let unknown_time = ActiveTrustedShare {
        source: TrustedShareSource::Config,
        time: None,
        ..at_limit.clone()
    };

    assert_eq!(stale_warning_message(true, Some(&past_limit), now), None);
    assert_eq!(stale_warning_message(false, None, now), None);
    assert_eq!(stale_warning_message(false, Some(&at_limit), now), None);
    assert_eq!(stale_warning_message(false, Some(&unknown_time), now), None);

    let warning = stale_warning_message(false, Some(&past_limit), now).unwrap();
    assert!(warning.contains("height 100"));
    assert!(warning.contains("14 days old"));
    assert!(warning.contains("trusted_share"));
}

#[test]
fn verify_store_trusted_shares_checks_confirmed_and_candidate_chains() {
    let temp_dir = tempdir().unwrap();
    let genesis = TestShareBlockBuilder::new().nonce(0xe969_5791).build();
    let share_1 = TestShareBlockBuilder::new()
        .prev_share_blockhash(genesis.block_hash().to_string())
        .nonce(0xe969_5792)
        .build();
    let other_hash = TestShareBlockBuilder::new()
        .prev_share_blockhash(genesis.block_hash().to_string())
        .nonce(0xe969_5793)
        .build()
        .block_hash();

    let matching_share = TrustedShare {
        height: 1,
        hash: share_1.block_hash(),
        source: TrustedShareSource::Config,
        time: None,
    };
    let store = Store::new(temp_dir.path().to_str().unwrap().to_string(), false)
        .unwrap()
        .with_trusted_shares(vec![matching_share]);
    let mut batch = Store::get_write_batch();
    store.setup_genesis(&genesis, &mut batch).unwrap();
    store.commit_batch(batch).unwrap();

    assert!(verify_store_trusted_shares(&store).is_ok());

    store.push_to_candidate_chain(&share_1).unwrap();
    assert!(verify_store_trusted_shares(&store).is_ok());

    // Build an existing store before configuring the conflicting trusted share.
    let mismatch_dir = tempdir().unwrap();
    let mismatch_path = mismatch_dir.path().to_str().unwrap().to_string();
    {
        let existing_store = Store::new(mismatch_path.clone(), false).unwrap();
        let mut batch = Store::get_write_batch();
        existing_store.setup_genesis(&genesis, &mut batch).unwrap();
        existing_store.commit_batch(batch).unwrap();
        existing_store.push_to_candidate_chain(&share_1).unwrap();
    }
    let candidate_mismatch_store = Store::new(mismatch_path.clone(), false)
        .unwrap()
        .with_trusted_shares(vec![TrustedShare {
            height: 1,
            hash: other_hash,
            source: TrustedShareSource::Config,
            time: None,
        }]);
    let candidate_error = verify_store_trusted_shares(&candidate_mismatch_store).unwrap_err();
    assert!(candidate_error.contains("candidate share at height 1"));
    assert!(candidate_error.contains("sync again"));
    drop(candidate_mismatch_store);

    let confirmed_dir = tempdir().unwrap();
    let confirmed_path = confirmed_dir.path().to_str().unwrap().to_string();
    {
        let existing_store = Store::new(confirmed_path.clone(), false).unwrap();
        let mut batch = Store::get_write_batch();
        existing_store.setup_genesis(&genesis, &mut batch).unwrap();
        existing_store.commit_batch(batch).unwrap();
        existing_store.push_to_confirmed_chain(&share_1).unwrap();
    }
    let confirmed_mismatch_store = Store::new(confirmed_path, false)
        .unwrap()
        .with_trusted_shares(vec![TrustedShare {
            height: 1,
            hash: other_hash,
            source: TrustedShareSource::Config,
            time: None,
        }]);
    let confirmed_error = verify_store_trusted_shares(&confirmed_mismatch_store).unwrap_err();
    assert!(confirmed_error.contains("confirmed share at height 1"));
    assert!(confirmed_error.contains("sync again"));
}

#[test]
fn status_from_store_reports_active_entry_and_stale_warning() {
    let temp_dir = tempdir().unwrap();
    let genesis = TestShareBlockBuilder::new().nonce(0xe969_5791).build();
    let share_1 = TestShareBlockBuilder::new()
        .prev_share_blockhash(genesis.block_hash().to_string())
        .time(1_790_000_000)
        .nonce(0xe969_5792)
        .build();
    let trusted = TrustedShare {
        height: 1,
        hash: share_1.block_hash(),
        source: TrustedShareSource::BuiltIn,
        time: Some(1_790_000_000),
    };
    let store = Store::new(temp_dir.path().to_str().unwrap().to_string(), false)
        .unwrap()
        .with_trusted_shares(vec![trusted]);
    let mut batch = Store::get_write_batch();
    store.setup_genesis(&genesis, &mut batch).unwrap();
    store.commit_batch(batch).unwrap();
    store.push_to_candidate_chain(&share_1).unwrap();

    let status = status_from_store(&store, false, 1_790_000_000 + REORG_LIMIT_AGE_SECS + 1);
    assert_eq!(status.share_to_copy, None);
    assert_eq!(status.active.len(), 1);
    assert_eq!(status.active[0].height, 1);
    assert_eq!(status.active[0].time, Some(1_790_000_000));
    assert!(status.stale_warning);
    assert!(status.warning_message.is_some());
}

#[test]
fn verify_store_trusted_shares_allows_pruned_confirmed_and_refuses_missing_unconfirmed_candidate() {
    let genesis = TestShareBlockBuilder::new().nonce(0xe969_5791).build();
    let share_1 = TestShareBlockBuilder::new()
        .prev_share_blockhash(genesis.block_hash().to_string())
        .nonce(0xe969_7301)
        .build();
    let trusted = TrustedShare {
        height: 1,
        hash: share_1.block_hash(),
        source: TrustedShareSource::Config,
        time: None,
    };

    // Confirmed height 1 matches, so a pruned `:c` index entry is accepted.
    let confirmed_dir = tempdir().unwrap();
    let confirmed_store = Store::new(confirmed_dir.path().to_str().unwrap().to_string(), false)
        .unwrap()
        .with_trusted_shares(vec![trusted]);
    let mut batch = Store::get_write_batch();
    confirmed_store.setup_genesis(&genesis, &mut batch).unwrap();
    confirmed_store.commit_batch(batch).unwrap();
    confirmed_store.push_to_confirmed_chain(&share_1).unwrap();
    let mut batch = Store::get_write_batch();
    confirmed_store.delete_candidate_entry(1, &mut batch);
    confirmed_store.commit_batch(batch).unwrap();
    assert!(verify_store_trusted_shares(&confirmed_store).is_ok());

    // Unconfirmed candidate height 1 missing its `:c` entry refuses startup.
    let candidate_dir = tempdir().unwrap();
    let candidate_store = Store::new(candidate_dir.path().to_str().unwrap().to_string(), false)
        .unwrap()
        .with_trusted_shares(vec![trusted]);
    let mut batch = Store::get_write_batch();
    candidate_store.setup_genesis(&genesis, &mut batch).unwrap();
    candidate_store.commit_batch(batch).unwrap();
    candidate_store.push_to_candidate_chain(&share_1).unwrap();
    let mut batch = Store::get_write_batch();
    candidate_store.delete_candidate_entry(1, &mut batch);
    candidate_store.commit_batch(batch).unwrap();
    let error = verify_store_trusted_shares(&candidate_store).unwrap_err();
    assert!(error.contains("candidate share at trusted height 1"));
}

#[test]
fn status_from_store_suppresses_stale_builtin_until_higher_config_header_arrives() {
    let now = 1_800_000_000u64;
    let temp_dir = tempdir().unwrap();
    let genesis = TestShareBlockBuilder::new().nonce(0xe969_5791).build();
    let share_1 = TestShareBlockBuilder::new()
        .prev_share_blockhash(genesis.block_hash().to_string())
        .time((now - 20 * SECONDS_PER_DAY) as u32)
        .nonce(0xe969_7401)
        .build();
    let share_2 = TestShareBlockBuilder::new()
        .prev_share_blockhash(share_1.block_hash().to_string())
        .time((now - 15 * SECONDS_PER_DAY) as u32)
        .nonce(0xe969_7402)
        .build();
    let store = Store::new(temp_dir.path().to_str().unwrap().to_string(), false)
        .unwrap()
        .with_trusted_shares(vec![
            TrustedShare {
                height: 1,
                hash: share_1.block_hash(),
                source: TrustedShareSource::BuiltIn,
                time: Some(now - 20 * SECONDS_PER_DAY),
            },
            TrustedShare {
                height: 2,
                hash: share_2.block_hash(),
                source: TrustedShareSource::Config,
                time: None,
            },
        ]);
    let mut batch = Store::get_write_batch();
    store.setup_genesis(&genesis, &mut batch).unwrap();
    store.commit_batch(batch).unwrap();
    store.push_to_candidate_chain(&share_1).unwrap();

    // Higher operator checkpoint lacks a header timestamp, so warning waits.
    let before_header = status_from_store(&store, false, now);
    assert!(!before_header.stale_warning);
    assert_eq!(before_header.warning_message, None);

    // Once its header arrives and is still over 14 days old, warning turns on.
    store.push_to_candidate_chain(&share_2).unwrap();
    let after_header = status_from_store(&store, false, now);
    assert!(after_header.stale_warning);
    assert!(
        after_header
            .warning_message
            .as_deref()
            .is_some_and(|message| message.contains("height 2"))
    );

    // Refresh clears the cached warning once the node catches up.
    refresh_warning_from_store(&store, false, now);
    assert!(current_warning().is_some());
    refresh_warning_from_store(&store, true, now);
    assert_eq!(current_warning(), None);
}

#[test]
fn has_at_least_half_work_since_split_boundaries() {
    let w = |val: u128| {
        Work::from_be_bytes(
            [0u8; 16]
                .into_iter()
                .chain(val.to_be_bytes())
                .collect::<Vec<u8>>()
                .try_into()
                .unwrap(),
        )
    };

    // Even split work: 50/100 is half, 49/100 is strictly below.
    assert!(has_at_least_half_work_since_split(w(100), w(50), w(0)));
    assert!(!has_at_least_half_work_since_split(w(100), w(49), w(0)));

    // Odd split work: 51/101 >= half, 50/101 < half.
    assert!(has_at_least_half_work_since_split(w(101), w(51), w(0)));
    assert!(!has_at_least_half_work_since_split(w(101), w(50), w(0)));

    // Subtracting split work: total 600/900 >= 50%, but since split 200/500 < 50%.
    assert!(!has_at_least_half_work_since_split(w(900), w(600), w(400)));
    assert!(has_at_least_half_work_since_split(w(900), w(650), w(400)));
    assert!(!has_at_least_half_work_since_split(w(900), w(649), w(400)));

    // Equal tips at least above split pass; weaker <= split or better <= split fail.
    assert!(has_at_least_half_work_since_split(w(10), w(10), w(5)));
    assert!(!has_at_least_half_work_since_split(w(10), w(5), w(5)));
    assert!(!has_at_least_half_work_since_split(w(5), w(5), w(5)));
    assert!(!has_at_least_half_work_since_split(w(10), w(11), w(5)));

    // Near U256::MAX without overflow.
    let split = Work::from_be_bytes({
        let mut bytes = [0u8; 32];
        bytes[0] = 0x80;
        bytes
    });
    let better = Work::from_be_bytes([0xff; 32]);
    let exact_half = Work::from_be_bytes({
        let mut bytes = [0u8; 32];
        bytes[0] = 0xc0;
        bytes
    });
    assert!(has_at_least_half_work_since_split(
        better, exact_half, split
    ));
    let one_below = Work::from_be_bytes({
        let mut bytes = [0xff; 32];
        bytes[0] = 0xbf;
        bytes
    });
    assert!(!has_at_least_half_work_since_split(
        better, one_below, split
    ));
}
