// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;
use crate::test_utils::TestShareBlockBuilder;
use p2poolv2_config::TrustedShare;
use tempfile::tempdir;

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
