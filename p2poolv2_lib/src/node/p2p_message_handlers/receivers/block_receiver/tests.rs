mod weak_parents;

use super::*;
use crate::accounting::payout::sharechain_pplns::pplns_window::PRUNE_DEPTH;
use crate::node::request_response_handler::block_fetcher;
use crate::node::validation_worker;
use crate::pool_difficulty::AsertParent;
#[mockall_double::double]
use crate::pool_difficulty::PoolDifficulty;
use crate::shares::validation::{BLOCK_TXS_SIZE_LIMIT, MockDefaultShareValidator, ValidationError};
use crate::shares::weak::PrunedWeakShares;
use crate::store::block_tx_metadata::{BlockMetadata, ChainMembership};
use crate::store::writer::StoreError;
use crate::test_utils::{TestShareBlockBuilder, test_weak_share_on};
use bitcoin::CompactTarget;
use bitcoin::hashes::Hash;
use p2poolv2_wallet::share_owner::ShareOwner;
use std::sync::atomic::{AtomicUsize, Ordering};

#[test]
fn test_add_to_pending_inserts_block() {
    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, _) = block_fetcher::create_block_fetcher_channel();
    let (validation_tx, _) = validation_worker::create_validation_channel();
    let mut receiver = BlockReceiver::new(
        event_rx,
        Arc::new(MockDefaultShareValidator::default()),
        ChainStoreHandle::default(),
        block_fetcher_handle,
        validation_tx,
    );
    let share_block = TestShareBlockBuilder::new().build();
    let block_hash = share_block.block_hash();

    receiver.add_to_pending(block_hash, share_block, Instant::now());

    assert_eq!(receiver.pending_count(), 1);
    assert!(receiver.pending.contains_key(&block_hash));
}

#[test]
fn test_add_to_pending_updates_descendants_index() {
    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, _) = block_fetcher::create_block_fetcher_channel();
    let (validation_tx, _) = validation_worker::create_validation_channel();
    let mut receiver = BlockReceiver::new(
        event_rx,
        Arc::new(MockDefaultShareValidator::default()),
        ChainStoreHandle::default(),
        block_fetcher_handle,
        validation_tx,
    );

    let parent_block = TestShareBlockBuilder::new().nonce(0xe9695790).build();
    let parent_hash = parent_block.block_hash();

    let child_block = TestShareBlockBuilder::new()
        .prev_share_blockhash(parent_hash.to_string())
        .nonce(0xe9695791)
        .build();
    let child_hash = child_block.block_hash();

    receiver.add_to_pending(child_hash, child_block, Instant::now());

    assert_eq!(
        receiver.descendants.get(&parent_hash).unwrap(),
        &[child_hash]
    );
}

#[test]
fn test_add_to_pending_uncle_descendants() {
    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, _) = block_fetcher::create_block_fetcher_channel();
    let (validation_tx, _) = validation_worker::create_validation_channel();
    let mut receiver = BlockReceiver::new(
        event_rx,
        Arc::new(MockDefaultShareValidator::default()),
        ChainStoreHandle::default(),
        block_fetcher_handle,
        validation_tx,
    );

    let uncle_hash = BlockHash::from_byte_array([0xaa; 32]);
    let share_block = TestShareBlockBuilder::new()
        .uncles(vec![uncle_hash])
        .build();
    let block_hash = share_block.block_hash();

    receiver.add_to_pending(block_hash, share_block, Instant::now());

    assert_eq!(
        receiver.descendants.get(&uncle_hash).unwrap(),
        &[block_hash]
    );
}

#[test]
fn test_remove_from_pending_cleans_descendants() {
    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, _) = block_fetcher::create_block_fetcher_channel();
    let (validation_tx, _) = validation_worker::create_validation_channel();
    let mut receiver = BlockReceiver::new(
        event_rx,
        Arc::new(MockDefaultShareValidator::default()),
        ChainStoreHandle::default(),
        block_fetcher_handle,
        validation_tx,
    );

    let parent_block = TestShareBlockBuilder::new().nonce(0xe9695790).build();
    let parent_hash = parent_block.block_hash();

    let child_block = TestShareBlockBuilder::new()
        .prev_share_blockhash(parent_hash.to_string())
        .nonce(0xe9695791)
        .build();
    let child_hash = child_block.block_hash();

    receiver.add_to_pending(child_hash, child_block, Instant::now());
    assert!(receiver.descendants.contains_key(&parent_hash));

    let removed = receiver.remove_from_pending(&child_hash);
    assert!(removed.is_some());
    assert!(!receiver.descendants.contains_key(&parent_hash));
    assert_eq!(receiver.pending_count(), 0);
}

#[test]
fn test_genesis_parent_not_tracked_in_descendants_key() {
    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, _) = block_fetcher::create_block_fetcher_channel();
    let (validation_tx, _) = validation_worker::create_validation_channel();
    let mut receiver = BlockReceiver::new(
        event_rx,
        Arc::new(MockDefaultShareValidator::default()),
        ChainStoreHandle::default(),
        block_fetcher_handle,
        validation_tx,
    );

    // Default TestShareBlockBuilder has all-zeros parent (genesis)
    let share_block = TestShareBlockBuilder::new().build();
    let block_hash = share_block.block_hash();

    receiver.add_to_pending(block_hash, share_block, Instant::now());

    assert!(!receiver.descendants.contains_key(&BlockHash::all_zeros()));
}

/// The parent and every uncle are handed to the store together, so both
/// are held to the same body-or-below-prune rule.
#[test]
fn test_ancestry_ready_checks_parent_and_uncles() {
    let parent_hash = BlockHash::from_byte_array([0x66; 32]);
    let uncle_hash = BlockHash::from_byte_array([0x67; 32]);

    let mut mock_store = ChainStoreHandle::default();
    mock_store
        .expect_all_block_and_uncle_data_available()
        .withf(move |hashes, prune_height| {
            hashes == [parent_hash, uncle_hash] && *prune_height == 7
        })
        .times(1)
        .returning(|_, _| Ok(true));

    let child_block = TestShareBlockBuilder::new()
        .prev_share_blockhash(parent_hash.to_string())
        .uncles(vec![uncle_hash])
        .nonce(0xe9695791)
        .build();

    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, _) = block_fetcher::create_block_fetcher_channel();
    let (validation_tx, _) = validation_worker::create_validation_channel();
    let receiver = BlockReceiver::new(
        event_rx,
        Arc::new(MockDefaultShareValidator::default()),
        mock_store,
        block_fetcher_handle,
        validation_tx,
    );

    assert!(receiver.ancestry_ready(&child_block, 7));
}

/// A parent that has its header but not its body holds the block back.
/// Header sync marks a whole range HeaderValid before any body is fetched,
/// so header status alone would let a block validate while the Outputs CF
/// is still missing its parent's transactions.
#[test]
fn test_ancestry_not_ready_when_parent_body_missing() {
    let parent_hash = BlockHash::from_byte_array([0x55; 32]);

    let mut mock_store = ChainStoreHandle::default();
    mock_store
        .expect_all_block_and_uncle_data_available()
        .returning(|_, _| Ok(false));

    let child_block = TestShareBlockBuilder::new()
        .prev_share_blockhash(parent_hash.to_string())
        .nonce(0xe9695791)
        .build();

    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, _) = block_fetcher::create_block_fetcher_channel();
    let (validation_tx, _) = validation_worker::create_validation_channel();
    let receiver = BlockReceiver::new(
        event_rx,
        Arc::new(MockDefaultShareValidator::default()),
        mock_store,
        block_fetcher_handle,
        validation_tx,
    );

    assert!(!receiver.ancestry_ready(&child_block, 0));
}

/// An ancestor with no metadata has not arrived yet. The store reports that
/// as an error, which leaves the ancestry not ready; `ancestors_known` then
/// decides between buffering and dropping the block.
#[test]
fn test_ancestry_not_ready_when_ancestor_metadata_missing() {
    let mut mock_store = ChainStoreHandle::default();
    mock_store
        .expect_all_block_and_uncle_data_available()
        .returning(|_, _| Err(StoreError::NotFound("no metadata".to_string())));

    let child_block = TestShareBlockBuilder::new()
        .prev_share_blockhash(BlockHash::from_byte_array([0x55; 32]).to_string())
        .nonce(0xe9695791)
        .build();

    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, _) = block_fetcher::create_block_fetcher_channel();
    let (validation_tx, _) = validation_worker::create_validation_channel();
    let receiver = BlockReceiver::new(
        event_rx,
        Arc::new(MockDefaultShareValidator::default()),
        mock_store,
        block_fetcher_handle,
        validation_tx,
    );

    assert!(!receiver.ancestry_ready(&child_block, 0));
}

/// Genesis has no parent to wait for, so the terminal hash is not sent to
/// the store, which has no metadata for it.
#[test]
fn test_ancestry_ready_skips_terminal_parent() {
    let mut mock_store = ChainStoreHandle::default();
    mock_store
        .expect_all_block_and_uncle_data_available()
        .withf(|hashes, _| hashes.is_empty())
        .times(1)
        .returning(|_, _| Ok(true));

    let genesis_child = TestShareBlockBuilder::new().nonce(0xe9695791).build();

    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, _) = block_fetcher::create_block_fetcher_channel();
    let (validation_tx, _) = validation_worker::create_validation_channel();
    let receiver = BlockReceiver::new(
        event_rx,
        Arc::new(MockDefaultShareValidator::default()),
        mock_store,
        block_fetcher_handle,
        validation_tx,
    );

    assert!(receiver.ancestry_ready(&genesis_child, 0));
}

/// Bodies are only fetched within PRUNE_DEPTH of the candidate tip, so the
/// boundary the ancestry check exempts is the tip less that depth.
#[test]
fn test_prune_height_is_candidate_tip_less_prune_depth() {
    let mut mock_store = ChainStoreHandle::default();
    mock_store
        .expect_get_candidate_tip_height()
        .returning(|| Ok(Some(PRUNE_DEPTH as u32 + 5)));

    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, _) = block_fetcher::create_block_fetcher_channel();
    let (validation_tx, _) = validation_worker::create_validation_channel();
    let mut receiver = BlockReceiver::new(
        event_rx,
        Arc::new(MockDefaultShareValidator::default()),
        mock_store,
        block_fetcher_handle,
        validation_tx,
    );

    assert_eq!(receiver.current_prune_height(), 5);
}

/// With no candidate chain yet, nothing is exempt: every ancestor needs its
/// body. That can only delay a block, never admit an unverified one.
#[test]
fn test_prune_height_is_zero_without_candidate_tip() {
    let mut mock_store = ChainStoreHandle::default();
    mock_store
        .expect_get_candidate_tip_height()
        .returning(|| Ok(None));

    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, _) = block_fetcher::create_block_fetcher_channel();
    let (validation_tx, _) = validation_worker::create_validation_channel();
    let mut receiver = BlockReceiver::new(
        event_rx,
        Arc::new(MockDefaultShareValidator::default()),
        mock_store,
        block_fetcher_handle,
        validation_tx,
    );

    assert_eq!(receiver.current_prune_height(), 0);
}

/// A store failure reading the tip before any successful read falls
/// back to the strict end of the rule rather than exempting everything.
#[test]
fn test_prune_height_is_zero_when_first_tip_read_fails() {
    let mut mock_store = ChainStoreHandle::default();
    mock_store
        .expect_get_candidate_tip_height()
        .returning(|| Err(StoreError::Database("read failed".to_string())));

    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, _) = block_fetcher::create_block_fetcher_channel();
    let (validation_tx, _) = validation_worker::create_validation_channel();
    let mut receiver = BlockReceiver::new(
        event_rx,
        Arc::new(MockDefaultShareValidator::default()),
        mock_store,
        block_fetcher_handle,
        validation_tx,
    );

    assert_eq!(receiver.current_prune_height(), 0);
}

/// Once bodies below the prune height may have been pruned, a failed tip
/// read must not drop the boundary to 0, which would demand bodies that
/// no longer exist. It keeps the last height read successfully.
#[test]
fn test_prune_height_keeps_last_known_when_tip_read_fails() {
    let mut mock_store = ChainStoreHandle::default();
    let reads = Arc::new(AtomicUsize::new(0));
    mock_store
        .expect_get_candidate_tip_height()
        .returning(move || match reads.fetch_add(1, Ordering::SeqCst) {
            0 => Ok(Some(PRUNE_DEPTH as u32 + 5)),
            _ => Err(StoreError::Database("read failed".to_string())),
        });

    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, _) = block_fetcher::create_block_fetcher_channel();
    let (validation_tx, _) = validation_worker::create_validation_channel();
    let mut receiver = BlockReceiver::new(
        event_rx,
        Arc::new(MockDefaultShareValidator::default()),
        mock_store,
        block_fetcher_handle,
        validation_tx,
    );

    assert_eq!(receiver.current_prune_height(), 5);
    assert_eq!(receiver.current_prune_height(), 5);
}

#[tokio::test]
async fn test_process_share_block_with_ready_parent_commits() {
    let parent_hash = BlockHash::from_byte_array([0x88; 32]);
    let parent_header = TestShareBlockBuilder::new()
        .nonce(0xe9695790)
        .build()
        .header;
    let parent_header_clone = parent_header.clone();

    let mut mock_store = ChainStoreHandle::default();
    mock_store
        .expect_get_candidate_tip_height()
        .returning(|| Ok(Some(0)));
    mock_store
        .expect_all_block_and_uncle_data_available()
        .returning(|_, _| Ok(true));
    // The new block's own metadata lookup (fast path) returns NotFound.
    // The parent is at status Confirmed.
    mock_store
        .expect_get_block_metadata()
        .returning(move |hash| {
            if hash == &parent_hash {
                Ok(BlockMetadata {
                    expected_height: Some(0),
                    chain_work: bitcoin::Work::from_be_bytes([0u8; 32]),
                    status: Status::BlockValid,
                    chain: ChainMembership::Confirmed,
                })
            } else {
                Err(StoreError::NotFound("not found".to_string()))
            }
        });
    mock_store
        .expect_get_asert_parent()
        .with(mockall::predicate::eq(parent_hash))
        .returning(move |_| {
            Ok(AsertParent::from_header(
                &parent_header_clone,
                0,
                parent_header_clone.time,
            ))
        });
    mock_store
        .expect_add_share_block_and_organise_header()
        .returning(|_| Ok(None));

    let mut mock_validator = MockDefaultShareValidator::default();
    mock_validator.expect_bch_header_rules().return_const(None);

    mock_validator
        .expect_validate_uncles()
        .returning(|_, _| Ok(()));
    mock_validator
        .expect_validate_share_version()
        .returning(|_, _| Ok(()));
    mock_validator
        .expect_validate_header_timestamp()
        .returning(|_, _| Ok(()));
    mock_store
        .expect_get_share_header()
        .returning(|_| Ok(TestShareBlockBuilder::new().build().header));
    let mut pool_difficulty = PoolDifficulty::default();
    pool_difficulty
        .expect_calculate_target_clamped()
        .returning(|_| CompactTarget::from_consensus(crate::shares::share_block::MAX_POOL_TARGET));
    mock_validator
        .expect_pool_difficulty()
        .return_const(pool_difficulty);

    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, mut block_fetcher_rx) =
        block_fetcher::create_block_fetcher_channel();
    let (validation_tx, mut validation_rx) = validation_worker::create_validation_channel();
    let mut receiver = BlockReceiver::new(
        event_rx,
        Arc::new(mock_validator),
        mock_store,
        block_fetcher_handle,
        validation_tx,
    );

    let mut child_block = TestShareBlockBuilder::new()
        .prev_share_blockhash(parent_hash.to_string())
        .nonce(0xe9695791)
        .build();
    child_block.header.bits =
        CompactTarget::from_consensus(crate::shares::share_block::MAX_POOL_TARGET);
    let child_hash = child_block.block_hash();

    let result = receiver.process_share_block(child_block).await;
    assert!(result.is_ok(), "Expected Ok, got: {}", result.unwrap_err());

    assert_eq!(receiver.pending_count(), 0);

    let fetcher_event = block_fetcher_rx.try_recv().unwrap();
    match fetcher_event {
        BlockFetcherEvent::BlockRequestCompleted(hash) => assert_eq!(hash, child_hash),
        other => panic!("Expected BlockRequestCompleted, got: {other}"),
    }

    let validation_event = validation_rx.try_recv().unwrap();
    match validation_event {
        ValidationEvent::ValidateBlockHash(hash) => assert_eq!(hash, child_hash),
        ValidationEvent::ValidateShareBlock(_) => {
            panic!("Expected ValidateBlockHash, got ValidateShareBlock")
        }
    }
}

/// Storing a block organises its header, which credits its uncles' work to
/// chain work, so a block whose uncles break a share-chain rule is dropped
/// before it is stored. Adapted from pool2win's upstream P2Poolv2 commit
/// de1c1c73 (MIT OR Apache-2.0).
#[tokio::test]
async fn test_process_share_block_invalid_uncles_dropped() {
    let parent_hash = BlockHash::from_byte_array([0xab; 32]);
    let parent_header = TestShareBlockBuilder::new()
        .nonce(0xe9695790)
        .build()
        .header;
    let parent_header_clone = parent_header.clone();

    let mut mock_store = ChainStoreHandle::default();
    mock_store
        .expect_get_candidate_tip_height()
        .returning(|| Ok(Some(0)));
    mock_store
        .expect_all_block_and_uncle_data_available()
        .returning(|_, _| Ok(true));
    mock_store
        .expect_get_block_metadata()
        .returning(move |hash| {
            if hash == &parent_hash {
                Ok(BlockMetadata {
                    expected_height: Some(0),
                    chain_work: bitcoin::Work::from_be_bytes([0u8; 32]),
                    status: Status::BlockValid,
                    chain: ChainMembership::Confirmed,
                })
            } else {
                Err(StoreError::NotFound("not found".to_string()))
            }
        });
    mock_store
        .expect_get_asert_parent()
        .with(mockall::predicate::eq(parent_hash))
        .returning(move |_| {
            Ok(AsertParent::from_header(
                &parent_header_clone,
                0,
                parent_header_clone.time,
            ))
        });
    mock_store
        .expect_get_share_header()
        .returning(|_| Ok(TestShareBlockBuilder::new().build().header));
    mock_store
        .expect_add_share_block_and_organise_header()
        .times(0);

    let mut mock_validator = MockDefaultShareValidator::default();
    mock_validator.expect_bch_header_rules().return_const(None);
    mock_validator
        .expect_validate_header_timestamp()
        .returning(|_, _| Ok(()));
    mock_validator
        .expect_validate_uncles()
        .times(1)
        .returning(|_, _| {
            Err(ValidationError::consensus(
                "Uncle is already listed by an ancestor of the nephew",
            ))
        });
    let mut pool_difficulty = PoolDifficulty::default();
    pool_difficulty
        .expect_calculate_target_clamped()
        .returning(|_| CompactTarget::from_consensus(crate::shares::share_block::MAX_POOL_TARGET));
    mock_validator
        .expect_pool_difficulty()
        .return_const(pool_difficulty);

    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, _block_fetcher_rx) = block_fetcher::create_block_fetcher_channel();
    let (validation_tx, mut validation_rx) = validation_worker::create_validation_channel();
    let mut receiver = BlockReceiver::new(
        event_rx,
        Arc::new(mock_validator),
        mock_store,
        block_fetcher_handle,
        validation_tx,
    );

    let mut child_block = TestShareBlockBuilder::new()
        .prev_share_blockhash(parent_hash.to_string())
        .nonce(0xe9695791)
        .build();
    child_block.header.bits =
        CompactTarget::from_consensus(crate::shares::share_block::MAX_POOL_TARGET);

    let result = receiver.process_share_block(child_block).await;
    assert!(result.is_ok(), "Expected Ok, got: {}", result.unwrap_err());

    // The block is not stored and no validation is queued.
    assert!(validation_rx.try_recv().is_err());
    assert_eq!(receiver.pending_count(), 0);
}

/// A block whose timestamp breaks the rules header sync applies is
/// dropped before it is stored or organised, as an ASERT mismatch is. The
/// check reads the parent's stored header for median time past.
#[tokio::test]
async fn test_process_share_block_with_an_invalid_timestamp_is_dropped() {
    let parent_hash = BlockHash::from_byte_array([0x88; 32]);
    let parent_header = TestShareBlockBuilder::new()
        .nonce(0xe9695790)
        .time(1_700_000_000)
        .build()
        .header;
    let parent_header_for_asert = parent_header.clone();

    let mut mock_store = ChainStoreHandle::default();
    mock_store
        .expect_get_candidate_tip_height()
        .returning(|| Ok(Some(0)));
    mock_store
        .expect_all_block_and_uncle_data_available()
        .returning(|_, _| Ok(true));
    mock_store
        .expect_get_block_metadata()
        .returning(|_| Err(StoreError::NotFound("not found".to_string())));
    mock_store
        .expect_get_asert_parent()
        .with(mockall::predicate::eq(parent_hash))
        .returning(move |_| {
            Ok(AsertParent::from_header(
                &parent_header_for_asert,
                0,
                parent_header_for_asert.time,
            ))
        });
    mock_store
        .expect_get_share_header()
        .with(mockall::predicate::eq(parent_hash))
        .returning(move |_| Ok(parent_header.clone()));
    mock_store
        .expect_add_share_block_and_organise_header()
        .never();

    let mut mock_validator = MockDefaultShareValidator::default();
    mock_validator.expect_bch_header_rules().return_const(None);

    mock_validator
        .expect_validate_uncles()
        .returning(|_, _| Ok(()));
    mock_validator
        .expect_validate_share_version()
        .returning(|_, _| Ok(()));
    mock_validator
        .expect_validate_header_timestamp()
        .withf(|_, ancestor_times| ancestor_times == [1_700_000_000])
        .times(1)
        .returning(|_, _| {
            Err(crate::shares::validation::ValidationError::consensus(
                "Share timestamp is not greater than median time past",
            ))
        });
    let mut pool_difficulty = PoolDifficulty::default();
    pool_difficulty
        .expect_calculate_target_clamped()
        .returning(|_| CompactTarget::from_consensus(crate::shares::share_block::MAX_POOL_TARGET));
    mock_validator
        .expect_pool_difficulty()
        .return_const(pool_difficulty);

    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, _block_fetcher_rx) = block_fetcher::create_block_fetcher_channel();
    let (validation_tx, mut validation_rx) = validation_worker::create_validation_channel();
    let mut receiver = BlockReceiver::new(
        event_rx,
        Arc::new(mock_validator),
        mock_store,
        block_fetcher_handle,
        validation_tx,
    );
    let mut child_block = TestShareBlockBuilder::new()
        .prev_share_blockhash(parent_hash.to_string())
        .nonce(0xe9695791)
        .time(1_700_000_000)
        .build();
    child_block.header.bits =
        CompactTarget::from_consensus(crate::shares::share_block::MAX_POOL_TARGET);

    let result = receiver.process_share_block(child_block).await;

    assert!(result.is_ok(), "Expected Ok, got: {}", result.unwrap_err());
    assert_eq!(receiver.pending_count(), 0);
    assert!(validation_rx.try_recv().is_err());
}

/// A body for a block already known below the prune height is dropped
/// without being stored: it is never needed and would be pruned again.
#[tokio::test]
async fn test_process_share_block_below_prune_height_is_dropped() {
    let mut mock_store = ChainStoreHandle::default();
    mock_store
        .expect_get_candidate_tip_height()
        .returning(|| Ok(Some(PRUNE_DEPTH as u32 + 10)));
    mock_store.expect_get_block_metadata().returning(|_| {
        Ok(BlockMetadata {
            expected_height: Some(5),
            chain_work: bitcoin::Work::from_be_bytes([0u8; 32]),
            status: Status::HeaderValid,
            chain: ChainMembership::Confirmed,
        })
    });
    mock_store
        .expect_add_share_block_and_organise_header()
        .never();

    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, mut block_fetcher_rx) =
        block_fetcher::create_block_fetcher_channel();
    let (validation_tx, mut validation_rx) = validation_worker::create_validation_channel();
    let mut receiver = BlockReceiver::new(
        event_rx,
        Arc::new(MockDefaultShareValidator::default()),
        mock_store,
        block_fetcher_handle,
        validation_tx,
    );
    let block = TestShareBlockBuilder::new().nonce(0xe9695791).build();
    let block_hash = block.block_hash();

    let result = receiver.process_share_block(block).await;

    assert!(result.is_ok(), "Expected Ok, got: {}", result.unwrap_err());
    assert_eq!(receiver.pending_count(), 0);
    match block_fetcher_rx.try_recv().unwrap() {
        BlockFetcherEvent::BlockRequestCompleted(hash) => assert_eq!(hash, block_hash),
        other => panic!("Expected BlockRequestCompleted, got: {other}"),
    }
    assert!(validation_rx.try_recv().is_err());
}

/// A body served with its weak shares pruned is dropped without being
/// stored when the share is inside this node's payout depth: there it is
/// checked with its weak shares whole, and its fetch goes on, so the block
/// fetcher is not told the request is done.
#[tokio::test]
async fn test_process_share_block_with_pruned_weak_shares_inside_the_payout_depth_is_dropped() {
    let mut mock_store = ChainStoreHandle::default();
    mock_store
        .expect_get_candidate_tip_height()
        .returning(|| Ok(Some(100)));
    mock_store.expect_get_block_metadata().returning(|_| {
        Ok(BlockMetadata {
            expected_height: Some(90),
            chain_work: bitcoin::Work::from_be_bytes([0u8; 32]),
            status: Status::HeaderValid,
            chain: ChainMembership::Candidate,
        })
    });
    mock_store
        .expect_add_share_block_and_organise_header()
        .never();

    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, mut block_fetcher_rx) =
        block_fetcher::create_block_fetcher_channel();
    let (validation_tx, mut validation_rx) = validation_worker::create_validation_channel();
    let mut receiver = BlockReceiver::new(
        event_rx,
        Arc::new(MockDefaultShareValidator::default()),
        mock_store,
        block_fetcher_handle,
        validation_tx,
    );
    let mut block = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .weak_shares(vec![test_weak_share_on(BlockHash::all_zeros(), 1)])
        .build();
    block.pruned_weak_shares = Some(PrunedWeakShares::of(&block.weak_shares));
    block.weak_shares.clear();

    let result = receiver.process_share_block(block).await;

    assert_eq!(result.unwrap(), ReceiveOutcome::WeakSharesPruned);
    assert_eq!(receiver.pending_count(), 0);
    assert!(validation_rx.try_recv().is_err());
    assert!(
        block_fetcher_rx.try_recv().is_err(),
        "a whole copy is still wanted"
    );
}

/// A pruned copy inside the payout depth leaves a whole copy of the share,
/// buffered until its parent arrives, where it is.
#[tokio::test]
async fn test_process_share_block_with_pruned_weak_shares_keeps_a_buffered_whole_copy() {
    let mut mock_store = ChainStoreHandle::default();
    mock_store
        .expect_get_candidate_tip_height()
        .returning(|| Ok(Some(100)));
    mock_store.expect_get_block_metadata().returning(|_| {
        Ok(BlockMetadata {
            expected_height: Some(90),
            chain_work: bitcoin::Work::from_be_bytes([0u8; 32]),
            status: Status::HeaderValid,
            chain: ChainMembership::Candidate,
        })
    });

    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, mut block_fetcher_rx) =
        block_fetcher::create_block_fetcher_channel();
    let (validation_tx, _validation_rx) = validation_worker::create_validation_channel();
    let mut receiver = BlockReceiver::new(
        event_rx,
        Arc::new(MockDefaultShareValidator::default()),
        mock_store,
        block_fetcher_handle,
        validation_tx,
    );
    let whole = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .weak_shares(vec![test_weak_share_on(BlockHash::all_zeros(), 1)])
        .build();
    let block_hash = whole.block_hash();
    let mut pruned = whole.clone();
    pruned.pruned_weak_shares = Some(PrunedWeakShares::of(&pruned.weak_shares));
    pruned.weak_shares.clear();
    receiver.add_to_pending(block_hash, whole.clone(), Instant::now());

    let result = receiver.process_share_block(pruned).await;

    assert_eq!(result.unwrap(), ReceiveOutcome::WeakSharesPruned);
    assert_eq!(receiver.pending_count(), 1);
    assert_eq!(receiver.pending[&block_hash].share_block, whole);
    assert!(block_fetcher_rx.try_recv().is_err());
}

/// Below the prune height no body is wanted, so a pruned copy ends the fetch
/// there as a whole one does, though it is not stored either.
#[tokio::test]
async fn test_process_share_block_with_pruned_weak_shares_below_prune_height_ends_the_fetch() {
    let mut mock_store = ChainStoreHandle::default();
    mock_store
        .expect_get_candidate_tip_height()
        .returning(|| Ok(Some(PRUNE_DEPTH as u32 + 10)));
    mock_store.expect_get_block_metadata().returning(|_| {
        Ok(BlockMetadata {
            expected_height: Some(5),
            chain_work: bitcoin::Work::from_be_bytes([0u8; 32]),
            status: Status::HeaderValid,
            chain: ChainMembership::Confirmed,
        })
    });
    mock_store
        .expect_add_share_block_and_organise_header()
        .never();

    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, mut block_fetcher_rx) =
        block_fetcher::create_block_fetcher_channel();
    let (validation_tx, _validation_rx) = validation_worker::create_validation_channel();
    let mut receiver = BlockReceiver::new(
        event_rx,
        Arc::new(MockDefaultShareValidator::default()),
        mock_store,
        block_fetcher_handle,
        validation_tx,
    );
    let mut block = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .weak_shares(vec![test_weak_share_on(BlockHash::all_zeros(), 1)])
        .build();
    let block_hash = block.block_hash();
    block.pruned_weak_shares = Some(PrunedWeakShares::of(&block.weak_shares));
    block.weak_shares.clear();

    let result = receiver.process_share_block(block).await;

    assert_eq!(result.unwrap(), ReceiveOutcome::Settled);
    match block_fetcher_rx.try_recv().unwrap() {
        BlockFetcherEvent::BlockRequestCompleted(hash) => assert_eq!(hash, block_hash),
        other => panic!("Expected BlockRequestCompleted, got: {other}"),
    }
}

/// The store refusing a body below the prune target, after the
/// receiver's own check passed, is not an error and queues no validation.
#[tokio::test]
async fn test_process_share_block_refused_below_prune_target_is_ok() {
    let parent_hash = BlockHash::from_byte_array([0x88; 32]);
    let parent_header = TestShareBlockBuilder::new()
        .nonce(0xe9695790)
        .build()
        .header;

    let mut mock_store = ChainStoreHandle::default();
    mock_store
        .expect_get_candidate_tip_height()
        .returning(|| Ok(Some(0)));
    mock_store
        .expect_all_block_and_uncle_data_available()
        .returning(|_, _| Ok(true));
    mock_store
        .expect_get_block_metadata()
        .returning(move |hash| {
            if hash == &parent_hash {
                Ok(BlockMetadata {
                    expected_height: Some(0),
                    chain_work: bitcoin::Work::from_be_bytes([0u8; 32]),
                    status: Status::BlockValid,
                    chain: ChainMembership::Confirmed,
                })
            } else {
                Err(StoreError::NotFound("not found".to_string()))
            }
        });
    mock_store
        .expect_get_asert_parent()
        .with(mockall::predicate::eq(parent_hash))
        .returning(move |_| {
            Ok(AsertParent::from_header(
                &parent_header,
                0,
                parent_header.time,
            ))
        });
    mock_store
        .expect_add_share_block_and_organise_header()
        .returning(|share| Err(StoreError::BelowPruneHeight(share.block_hash())));

    let mut mock_validator = MockDefaultShareValidator::default();
    mock_validator.expect_bch_header_rules().return_const(None);

    mock_validator
        .expect_validate_uncles()
        .returning(|_, _| Ok(()));
    mock_validator
        .expect_validate_share_version()
        .returning(|_, _| Ok(()));
    mock_validator
        .expect_validate_header_timestamp()
        .returning(|_, _| Ok(()));
    mock_store
        .expect_get_share_header()
        .returning(|_| Ok(TestShareBlockBuilder::new().build().header));
    let mut pool_difficulty = PoolDifficulty::default();
    pool_difficulty
        .expect_calculate_target_clamped()
        .returning(|_| CompactTarget::from_consensus(crate::shares::share_block::MAX_POOL_TARGET));
    mock_validator
        .expect_pool_difficulty()
        .return_const(pool_difficulty);

    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, _block_fetcher_rx) = block_fetcher::create_block_fetcher_channel();
    let (validation_tx, mut validation_rx) = validation_worker::create_validation_channel();
    let mut receiver = BlockReceiver::new(
        event_rx,
        Arc::new(mock_validator),
        mock_store,
        block_fetcher_handle,
        validation_tx,
    );
    let mut child_block = TestShareBlockBuilder::new()
        .prev_share_blockhash(parent_hash.to_string())
        .nonce(0xe9695791)
        .build();
    child_block.header.bits =
        CompactTarget::from_consensus(crate::shares::share_block::MAX_POOL_TARGET);

    let result = receiver.process_share_block(child_block).await;

    assert!(result.is_ok(), "Expected Ok, got: {}", result.unwrap_err());
    assert!(validation_rx.try_recv().is_err());
}

/// A block naming a parent the node has no header for is dropped, not
/// buffered, and nothing is fetched for it: the node asks the sender for
/// headers instead (`request_headers_for_missing_blocks`), which brings an
/// honest block back through header sync and the block fetcher.
#[tokio::test]
async fn test_process_share_block_unknown_parent_is_dropped_without_fetching() {
    let missing_parent_hash = BlockHash::from_byte_array([0x99; 32]);

    let mut mock_store = ChainStoreHandle::default();
    mock_store
        .expect_get_candidate_tip_height()
        .returning(|| Ok(Some(0)));
    mock_store
        .expect_all_block_and_uncle_data_available()
        .returning(|_, _| Err(StoreError::NotFound("no metadata".to_string())));
    mock_store
        .expect_get_block_metadata()
        .returning(|_| Err(StoreError::NotFound("not found".to_string())));
    mock_store
        .expect_get_missing_blockhashes()
        .withf(move |hashes| hashes == [missing_parent_hash])
        .returning(|hashes| hashes.to_vec());

    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, mut block_fetcher_rx) =
        block_fetcher::create_block_fetcher_channel();
    let (validation_tx, _validation_rx) = validation_worker::create_validation_channel();
    let mut receiver = BlockReceiver::new(
        event_rx,
        Arc::new(MockDefaultShareValidator::default()),
        mock_store,
        block_fetcher_handle,
        validation_tx,
    );

    let child_block = TestShareBlockBuilder::new()
        .prev_share_blockhash(missing_parent_hash.to_string())
        .nonce(0xe9695791)
        .build();
    let child_hash = child_block.block_hash();

    let result = receiver.process_share_block(child_block).await;
    assert!(result.is_ok());

    assert_eq!(receiver.pending_count(), 0);
    assert!(receiver.descendants.is_empty());

    let fetcher_event = block_fetcher_rx.try_recv().unwrap();
    match fetcher_event {
        BlockFetcherEvent::BlockRequestCompleted(hash) => assert_eq!(hash, child_hash),
        other => panic!("Expected BlockRequestCompleted, got: {other}"),
    }

    assert!(
        block_fetcher_rx.try_recv().is_err(),
        "No FetchBlocks should be sent; headers-first pipeline supplies ancestors"
    );
}

/// An unknown uncle drops the block as an unknown parent does, even when
/// the parent's header is known.
#[tokio::test]
async fn test_process_share_block_unknown_uncle_is_dropped() {
    let parent_hash = BlockHash::from_byte_array([0x98; 32]);
    let uncle_hash = BlockHash::from_byte_array([0x97; 32]);

    let mut mock_store = ChainStoreHandle::default();
    mock_store
        .expect_get_candidate_tip_height()
        .returning(|| Ok(Some(0)));
    mock_store
        .expect_all_block_and_uncle_data_available()
        .returning(|_, _| Err(StoreError::NotFound("no metadata".to_string())));
    mock_store
        .expect_get_block_metadata()
        .returning(|_| Err(StoreError::NotFound("not found".to_string())));
    mock_store
        .expect_get_missing_blockhashes()
        .withf(move |hashes| hashes == [parent_hash, uncle_hash])
        .returning(move |_| vec![uncle_hash]);

    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, _block_fetcher_rx) = block_fetcher::create_block_fetcher_channel();
    let (validation_tx, _validation_rx) = validation_worker::create_validation_channel();
    let mut receiver = BlockReceiver::new(
        event_rx,
        Arc::new(MockDefaultShareValidator::default()),
        mock_store,
        block_fetcher_handle,
        validation_tx,
    );

    let child_block = TestShareBlockBuilder::new()
        .prev_share_blockhash(parent_hash.to_string())
        .uncles(vec![uncle_hash])
        .nonce(0xe9695791)
        .build();

    receiver.process_share_block(child_block).await.unwrap();

    assert_eq!(receiver.pending_count(), 0);
    assert!(receiver.descendants.is_empty());
}

/// A block whose parent header is known but whose parent body has not
/// arrived yet is buffered: header sync places headers before the block
/// fetcher brings their bodies, in any order.
#[tokio::test]
async fn test_process_share_block_parent_without_body_buffers_without_fetching() {
    let parent_hash = BlockHash::from_byte_array([0x96; 32]);

    let mut mock_store = ChainStoreHandle::default();
    mock_store
        .expect_get_candidate_tip_height()
        .returning(|| Ok(Some(0)));
    mock_store
        .expect_all_block_and_uncle_data_available()
        .returning(|_, _| Ok(false));
    mock_store
        .expect_get_block_metadata()
        .returning(|_| Err(StoreError::NotFound("not found".to_string())));
    mock_store
        .expect_get_missing_blockhashes()
        .withf(move |hashes| hashes == [parent_hash])
        .returning(|_| Vec::new());

    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, mut block_fetcher_rx) =
        block_fetcher::create_block_fetcher_channel();
    let (validation_tx, _validation_rx) = validation_worker::create_validation_channel();
    let mut receiver = BlockReceiver::new(
        event_rx,
        Arc::new(MockDefaultShareValidator::default()),
        mock_store,
        block_fetcher_handle,
        validation_tx,
    );

    let child_block = TestShareBlockBuilder::new()
        .prev_share_blockhash(parent_hash.to_string())
        .nonce(0xe9695791)
        .build();
    let child_hash = child_block.block_hash();

    receiver.process_share_block(child_block).await.unwrap();

    assert_eq!(receiver.pending_count(), 1);
    assert!(receiver.pending.contains_key(&child_hash));

    let fetcher_event = block_fetcher_rx.try_recv().unwrap();
    match fetcher_event {
        BlockFetcherEvent::BlockRequestCompleted(hash) => assert_eq!(hash, child_hash),
        other => panic!("Expected BlockRequestCompleted, got: {other}"),
    }
    assert!(
        block_fetcher_rx.try_recv().is_err(),
        "No FetchBlocks should be sent; headers-first pipeline supplies ancestors"
    );
}

/// A block whose parent waits in the buffer is buffered behind it without
/// asking the store, though the parent has no header there yet: a child
/// gossiped right after its parent still commits once the parent does.
#[tokio::test]
async fn test_process_share_block_child_of_a_pending_block_is_buffered() {
    let root_hash = BlockHash::from_byte_array([0x95; 32]);

    let parent_block = TestShareBlockBuilder::new()
        .prev_share_blockhash(root_hash.to_string())
        .nonce(0xe9695791)
        .build();
    let parent_hash = parent_block.block_hash();
    let child_block = TestShareBlockBuilder::new()
        .prev_share_blockhash(parent_hash.to_string())
        .nonce(0xe9695792)
        .build();
    let child_hash = child_block.block_hash();

    let mut mock_store = ChainStoreHandle::default();
    mock_store
        .expect_get_candidate_tip_height()
        .returning(|| Ok(Some(0)));
    mock_store
        .expect_all_block_and_uncle_data_available()
        .returning(|_, _| Ok(false));
    mock_store
        .expect_get_block_metadata()
        .returning(|_| Err(StoreError::NotFound("not found".to_string())));
    // Only the parent's ancestor reaches the store; the child's is pending.
    mock_store
        .expect_get_missing_blockhashes()
        .withf(move |hashes| hashes == [root_hash])
        .times(1)
        .returning(|_| Vec::new());

    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, _block_fetcher_rx) = block_fetcher::create_block_fetcher_channel();
    let (validation_tx, _validation_rx) = validation_worker::create_validation_channel();
    let mut receiver = BlockReceiver::new(
        event_rx,
        Arc::new(MockDefaultShareValidator::default()),
        mock_store,
        block_fetcher_handle,
        validation_tx,
    );

    receiver.process_share_block(parent_block).await.unwrap();
    receiver.process_share_block(child_block).await.unwrap();

    assert_eq!(receiver.pending_count(), 2);
    assert!(receiver.pending.contains_key(&parent_hash));
    assert!(receiver.pending.contains_key(&child_hash));
}

/// Shares replaying one bitcoin header under distinct made-up parents never
/// reach the buffer: none of their parents has a header, so each is dropped
/// and cannot crowd honest blocks out of it.
///
/// The admission gate in `handle_share_block` runs
/// `validate_coinbase_proof`, which binds the share fields --
/// `prev_share_blockhash` included -- to the bitcoin header's proof of
/// work, so each such block costs a share's worth of real work. A block
/// naming a known parent whose body never arrives is buffered, and the
/// buffer's own bounds (`PendingLimits`) cap what that work can hold; see
/// the eviction and expiry tests below. This test drives the receiver
/// directly, below that gate.
#[tokio::test]
async fn test_replayed_header_under_unknown_parents_is_not_buffered() {
    const REPLAYS: u8 = 32;

    let mut mock_store = ChainStoreHandle::default();
    mock_store
        .expect_get_candidate_tip_height()
        .returning(|| Ok(Some(0)));
    mock_store
        .expect_all_block_and_uncle_data_available()
        .returning(|_, _| Err(StoreError::NotFound("no metadata".to_string())));
    mock_store
        .expect_get_block_metadata()
        .returning(|_| Err(StoreError::NotFound("not found".to_string())));
    mock_store
        .expect_get_missing_blockhashes()
        .times(REPLAYS as usize)
        .returning(|hashes| hashes.to_vec());

    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, _block_fetcher_rx) = block_fetcher::create_block_fetcher_channel();
    let (validation_tx, _validation_rx) = validation_worker::create_validation_channel();
    let mut receiver = BlockReceiver::new(
        event_rx,
        Arc::new(MockDefaultShareValidator::default()),
        mock_store,
        block_fetcher_handle,
        validation_tx,
    );

    // Every block carries the same bitcoin header and the same declared
    // bits; only the parent hash differs. Starts at 1: an all-zeros parent
    // is the genesis sentinel, which add_to_pending does not index.
    let mut hashes = std::collections::HashSet::new();
    for replay in 1..=REPLAYS {
        let block = TestShareBlockBuilder::new()
            .prev_share_blockhash(BlockHash::from_byte_array([replay; 32]).to_string())
            .nonce(0xe9695791)
            .build();
        hashes.insert(block.block_hash());
        receiver.process_share_block(block).await.unwrap();
    }

    assert_eq!(
        hashes.len(),
        REPLAYS as usize,
        "each parent hash yields a distinct block hash, so dedupe never fires"
    );
    assert_eq!(receiver.pending_count(), 0, "no replay is buffered");
    assert!(
        receiver.descendants.is_empty(),
        "and none leaves a descendants entry"
    );
}

/// Over `max_blocks` the oldest pending block is evicted, with its
/// descendants-index entries and its bytes.
#[test]
fn test_pending_buffer_evicts_the_oldest_block_beyond_its_block_cap() {
    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, _) = block_fetcher::create_block_fetcher_channel();
    let (validation_tx, _) = validation_worker::create_validation_channel();
    let mut receiver = BlockReceiver::new(
        event_rx,
        Arc::new(MockDefaultShareValidator::default()),
        ChainStoreHandle::default(),
        block_fetcher_handle,
        validation_tx,
    )
    .with_pending_limits(PendingLimits {
        max_blocks: 2,
        ..PendingLimits::default()
    });
    let first = TestShareBlockBuilder::new()
        .prev_share_blockhash(BlockHash::from_byte_array([1; 32]).to_string())
        .build();
    let second = TestShareBlockBuilder::new()
        .prev_share_blockhash(BlockHash::from_byte_array([2; 32]).to_string())
        .build();
    let third = TestShareBlockBuilder::new()
        .prev_share_blockhash(BlockHash::from_byte_array([3; 32]).to_string())
        .build();
    let second_size = buffered_size(&second);
    let third_size = buffered_size(&third);
    let start = Instant::now();

    receiver.add_to_pending(first.block_hash(), first.clone(), start);
    receiver.add_to_pending(second.block_hash(), second.clone(), start);
    receiver.add_to_pending(third.block_hash(), third.clone(), start);

    assert_eq!(receiver.pending_count(), 2);
    assert!(!receiver.pending.contains_key(&first.block_hash()));
    assert!(receiver.pending.contains_key(&second.block_hash()));
    assert!(receiver.pending.contains_key(&third.block_hash()));
    assert!(
        !receiver
            .descendants
            .contains_key(&BlockHash::from_byte_array([1; 32]))
    );
    assert_eq!(receiver.pending_bytes(), second_size + third_size);
    assert_eq!(receiver.arrival_order.len(), 2);
}

/// Over `max_bytes` the oldest pending block is evicted too.
#[test]
fn test_pending_buffer_evicts_the_oldest_block_beyond_its_byte_cap() {
    let first = TestShareBlockBuilder::new()
        .prev_share_blockhash(BlockHash::from_byte_array([1; 32]).to_string())
        .build();
    let second = TestShareBlockBuilder::new()
        .prev_share_blockhash(BlockHash::from_byte_array([2; 32]).to_string())
        .build();
    let third = TestShareBlockBuilder::new()
        .prev_share_blockhash(BlockHash::from_byte_array([3; 32]).to_string())
        .build();
    let block_size = buffered_size(&first);
    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, _) = block_fetcher::create_block_fetcher_channel();
    let (validation_tx, _) = validation_worker::create_validation_channel();
    let mut receiver = BlockReceiver::new(
        event_rx,
        Arc::new(MockDefaultShareValidator::default()),
        ChainStoreHandle::default(),
        block_fetcher_handle,
        validation_tx,
    )
    .with_pending_limits(PendingLimits {
        max_bytes: 2 * block_size + block_size / 2,
        ..PendingLimits::default()
    });
    let start = Instant::now();

    receiver.add_to_pending(first.block_hash(), first.clone(), start);
    receiver.add_to_pending(second.block_hash(), second.clone(), start);
    receiver.add_to_pending(third.block_hash(), third.clone(), start);

    assert_eq!(receiver.pending_count(), 2);
    assert!(!receiver.pending.contains_key(&first.block_hash()));
    assert!(receiver.pending_bytes() <= 2 * block_size + block_size / 2);
}

/// A block larger than the whole byte bound is never buffered.
#[test]
fn test_pending_buffer_drops_a_block_larger_than_its_byte_cap() {
    let block = TestShareBlockBuilder::new()
        .prev_share_blockhash(BlockHash::from_byte_array([1; 32]).to_string())
        .build();
    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, _) = block_fetcher::create_block_fetcher_channel();
    let (validation_tx, _) = validation_worker::create_validation_channel();
    let mut receiver = BlockReceiver::new(
        event_rx,
        Arc::new(MockDefaultShareValidator::default()),
        ChainStoreHandle::default(),
        block_fetcher_handle,
        validation_tx,
    )
    .with_pending_limits(PendingLimits {
        max_bytes: buffered_size(&block) - 1,
        ..PendingLimits::default()
    });

    receiver.add_to_pending(block.block_hash(), block, Instant::now());

    assert_eq!(receiver.pending_count(), 0);
    assert_eq!(receiver.pending_bytes(), 0);
    assert!(receiver.descendants.is_empty());
}

/// A pending block expires once it has waited longer than `max_age`, and
/// not before.
#[test]
fn test_pending_block_expires_after_its_max_age() {
    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, _) = block_fetcher::create_block_fetcher_channel();
    let (validation_tx, _) = validation_worker::create_validation_channel();
    let mut receiver = BlockReceiver::new(
        event_rx,
        Arc::new(MockDefaultShareValidator::default()),
        ChainStoreHandle::default(),
        block_fetcher_handle,
        validation_tx,
    )
    .with_pending_limits(PendingLimits {
        max_age: Duration::from_secs(10),
        ..PendingLimits::default()
    });
    let block = TestShareBlockBuilder::new()
        .prev_share_blockhash(BlockHash::from_byte_array([1; 32]).to_string())
        .build();
    let received_at = Instant::now();
    receiver.add_to_pending(block.block_hash(), block.clone(), received_at);

    receiver.expire_pending(received_at + Duration::from_secs(10));
    assert_eq!(receiver.pending_count(), 1);

    receiver.expire_pending(received_at + Duration::from_secs(11));
    assert_eq!(receiver.pending_count(), 0);
    assert_eq!(receiver.pending_bytes(), 0);
    assert!(receiver.descendants.is_empty());
    assert!(receiver.arrival_order.is_empty());
}

/// Expiry runs on every arrival: a block that waited past
/// `PENDING_BLOCK_TTL` is gone once the next block comes in.
#[tokio::test]
async fn test_process_share_block_drops_pending_blocks_past_their_ttl() {
    let mut mock_store = ChainStoreHandle::default();
    mock_store
        .expect_get_candidate_tip_height()
        .returning(|| Ok(Some(0)));
    // Both parents have headers but no bodies, so both blocks are buffered.
    mock_store
        .expect_all_block_and_uncle_data_available()
        .returning(|_, _| Ok(false));
    mock_store
        .expect_get_missing_blockhashes()
        .returning(|_| Vec::new());
    mock_store
        .expect_get_block_metadata()
        .returning(|_| Err(StoreError::NotFound("not found".to_string())));

    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, _block_fetcher_rx) = block_fetcher::create_block_fetcher_channel();
    let (validation_tx, _validation_rx) = validation_worker::create_validation_channel();
    let mut receiver = BlockReceiver::new(
        event_rx,
        Arc::new(MockDefaultShareValidator::default()),
        mock_store,
        block_fetcher_handle,
        validation_tx,
    );
    let stale = TestShareBlockBuilder::new()
        .prev_share_blockhash(BlockHash::from_byte_array([0x91; 32]).to_string())
        .build();
    let fresh = TestShareBlockBuilder::new()
        .prev_share_blockhash(BlockHash::from_byte_array([0x92; 32]).to_string())
        .build();
    let start = Instant::now();

    receiver
        .process_share_block_at(stale.clone(), start)
        .await
        .unwrap();
    receiver
        .process_share_block_at(
            fresh.clone(),
            start + PENDING_BLOCK_TTL + Duration::from_secs(1),
        )
        .await
        .unwrap();

    assert_eq!(receiver.pending_count(), 1);
    assert!(!receiver.pending.contains_key(&stale.block_hash()));
    assert!(receiver.pending.contains_key(&fresh.block_hash()));
}

/// The default bounds hold at least 160 blocks of the largest size the
/// admission gate lets through, and at most 32 MiB.
#[test]
fn test_default_pending_limits_hold_enough_of_the_largest_blocks() {
    let limits = PendingLimits::default();

    assert_eq!(limits.max_bytes, 32 * 1024 * 1024);
    assert!(limits.max_bytes / BLOCK_TXS_SIZE_LIMIT as usize >= 160);
    assert!(limits.max_blocks >= 160);
    // A peer has at most 16 block requests in flight.
    assert!(limits.max_bytes / crate::shares::validation::BCH_SHARE_BODY_SIZE_LIMIT >= 16);
}

#[tokio::test]
async fn test_process_share_block_already_block_valid_is_noop() {
    let mut mock_store = ChainStoreHandle::default();
    mock_store.expect_get_block_metadata().returning(|_| {
        Ok(BlockMetadata {
            expected_height: Some(0),
            chain_work: bitcoin::Work::from_be_bytes([0u8; 32]),
            status: Status::BlockValid,
            chain: ChainMembership::None,
        })
    });

    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, mut block_fetcher_rx) =
        block_fetcher::create_block_fetcher_channel();
    let (validation_tx, mut validation_rx) = validation_worker::create_validation_channel();
    let mut receiver = BlockReceiver::new(
        event_rx,
        Arc::new(MockDefaultShareValidator::default()),
        mock_store,
        block_fetcher_handle,
        validation_tx,
    );

    let block = TestShareBlockBuilder::new().nonce(0xe9695791).build();
    let result = receiver.process_share_block(block).await;
    assert!(result.is_ok());

    assert!(block_fetcher_rx.try_recv().is_err());
    assert!(validation_rx.try_recv().is_err());
    assert_eq!(receiver.pending_count(), 0);
}

#[tokio::test]
async fn test_process_share_block_already_header_valid_still_stores_body() {
    // When the header was synced ahead of the body (organise_header
    // during share-header sync), the block's status is already
    // HeaderValid but add_share_block was never called. Receiving
    // the body must still persist it via add_share_block and emit
    // a validation event.
    let parent_hash = BlockHash::from_byte_array([0x71; 32]);
    let parent_header = TestShareBlockBuilder::new()
        .nonce(0xe9695790)
        .build()
        .header;
    let parent_header_clone = parent_header.clone();

    let mut mock_store = ChainStoreHandle::default();
    mock_store
        .expect_get_candidate_tip_height()
        .returning(|| Ok(Some(0)));
    mock_store
        .expect_all_block_and_uncle_data_available()
        .returning(|_, _| Ok(true));
    // Both the new block (already HeaderValid) and its parent are
    // HeaderValid in the store.
    mock_store.expect_get_block_metadata().returning(|_| {
        Ok(BlockMetadata {
            expected_height: Some(0),
            chain_work: bitcoin::Work::from_be_bytes([0u8; 32]),
            status: Status::HeaderValid,
            chain: ChainMembership::None,
        })
    });
    mock_store.expect_get_asert_parent().returning(move |_| {
        Ok(AsertParent::from_header(
            &parent_header_clone,
            0,
            parent_header_clone.time,
        ))
    });
    mock_store
        .expect_add_share_block_and_organise_header()
        .with(mockall::predicate::always())
        .times(1)
        .returning(|_| Ok(None));

    let mut mock_validator = MockDefaultShareValidator::default();
    mock_validator.expect_bch_header_rules().return_const(None);

    mock_validator
        .expect_validate_uncles()
        .returning(|_, _| Ok(()));
    mock_validator
        .expect_validate_share_version()
        .returning(|_, _| Ok(()));
    mock_validator
        .expect_validate_header_timestamp()
        .returning(|_, _| Ok(()));
    mock_store
        .expect_get_share_header()
        .returning(|_| Ok(TestShareBlockBuilder::new().build().header));
    let mut pool_difficulty = PoolDifficulty::default();
    pool_difficulty
        .expect_calculate_target_clamped()
        .returning(|_| CompactTarget::from_consensus(crate::shares::share_block::MAX_POOL_TARGET));
    mock_validator
        .expect_pool_difficulty()
        .return_const(pool_difficulty);

    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, _block_fetcher_rx) = block_fetcher::create_block_fetcher_channel();
    let (validation_tx, mut validation_rx) = validation_worker::create_validation_channel();
    let mut receiver = BlockReceiver::new(
        event_rx,
        Arc::new(mock_validator),
        mock_store,
        block_fetcher_handle,
        validation_tx,
    );

    let mut child_block = TestShareBlockBuilder::new()
        .prev_share_blockhash(parent_hash.to_string())
        .nonce(0xe9695791)
        .build();
    child_block.header.bits =
        CompactTarget::from_consensus(crate::shares::share_block::MAX_POOL_TARGET);
    let child_hash = child_block.block_hash();

    let result = receiver.process_share_block(child_block).await;
    assert!(result.is_ok(), "Expected Ok, got: {}", result.unwrap_err());

    let event = validation_rx.try_recv().unwrap();
    match event {
        ValidationEvent::ValidateBlockHash(hash) => assert_eq!(hash, child_hash),
        ValidationEvent::ValidateShareBlock(_) => {
            panic!("Expected ValidateBlockHash, got ValidateShareBlock")
        }
    }
}

#[tokio::test]
async fn test_process_share_block_asert_mismatch_dropped() {
    let parent_hash = BlockHash::from_byte_array([0xab; 32]);
    let parent_header = TestShareBlockBuilder::new()
        .nonce(0xe9695790)
        .build()
        .header;
    let parent_header_clone = parent_header.clone();

    let mut mock_store = ChainStoreHandle::default();
    mock_store
        .expect_get_candidate_tip_height()
        .returning(|| Ok(Some(0)));
    mock_store
        .expect_all_block_and_uncle_data_available()
        .returning(|_, _| Ok(true));
    mock_store
        .expect_get_block_metadata()
        .returning(move |hash| {
            if hash == &parent_hash {
                Ok(BlockMetadata {
                    expected_height: Some(0),
                    chain_work: bitcoin::Work::from_be_bytes([0u8; 32]),
                    status: Status::BlockValid,
                    chain: ChainMembership::Confirmed,
                })
            } else {
                Err(StoreError::NotFound("not found".to_string()))
            }
        });
    mock_store.expect_get_asert_parent().returning(move |_| {
        Ok(AsertParent::from_header(
            &parent_header_clone,
            0,
            parent_header_clone.time,
        ))
    });

    let mut mock_pool_difficulty = PoolDifficulty::default();
    mock_pool_difficulty
        .expect_calculate_target_clamped()
        .returning(|_| CompactTarget::from_consensus(0x1d00ffff));
    let mut mock_validator = MockDefaultShareValidator::default();
    mock_validator.expect_bch_header_rules().return_const(None);
    mock_validator
        .expect_validate_uncles()
        .returning(|_, _| Ok(()));
    mock_validator
        .expect_validate_share_version()
        .returning(|_, _| Ok(()));
    mock_validator
        .expect_pool_difficulty()
        .return_const(mock_pool_difficulty);

    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, _block_fetcher_rx) = block_fetcher::create_block_fetcher_channel();
    let (validation_tx, mut validation_rx) = validation_worker::create_validation_channel();
    let mut receiver = BlockReceiver::new(
        event_rx,
        Arc::new(mock_validator),
        mock_store,
        block_fetcher_handle,
        validation_tx,
    );

    let mut child_block = TestShareBlockBuilder::new()
        .prev_share_blockhash(parent_hash.to_string())
        .nonce(0xe9695791)
        .build();
    child_block.header.bits =
        CompactTarget::from_consensus(crate::shares::share_block::MAX_POOL_TARGET);

    let result = receiver.process_share_block(child_block).await;
    assert!(result.is_ok());

    // Block must NOT enter the store and validation must NOT be emitted.
    assert!(validation_rx.try_recv().is_err());
    assert_eq!(receiver.pending_count(), 0);
}

#[tokio::test]
async fn test_cascade_commits_child_when_parent_arrives() {
    let root_hash = BlockHash::from_byte_array([0xcc; 32]);
    let root_header = TestShareBlockBuilder::new()
        .nonce(0xe9695790)
        .build()
        .header;
    let root_header_clone = root_header.clone();

    // Build parent -> child chain
    let mut parent_block = TestShareBlockBuilder::new()
        .prev_share_blockhash(root_hash.to_string())
        .nonce(0xe9695791)
        .build();
    parent_block.header.bits =
        CompactTarget::from_consensus(crate::shares::share_block::MAX_POOL_TARGET);
    let parent_hash = parent_block.block_hash();

    let mut child_block = TestShareBlockBuilder::new()
        .prev_share_blockhash(parent_hash.to_string())
        .nonce(0xe9695792)
        .build();
    child_block.header.bits =
        CompactTarget::from_consensus(crate::shares::share_block::MAX_POOL_TARGET);
    let child_hash = child_block.block_hash();

    let mut mock_store = ChainStoreHandle::default();
    mock_store
        .expect_get_candidate_tip_height()
        .returning(|| Ok(Some(0)));
    // The child's ancestry: the parent has no body on the first check, and
    // has one once the parent itself commits. Its header is known, as
    // header sync would have placed it, so the child is buffered.
    mock_store
        .expect_all_block_and_uncle_data_available()
        .withf(move |hashes, _| hashes == [parent_hash])
        .times(1)
        .returning(|_, _| Ok(false));
    mock_store
        .expect_get_missing_blockhashes()
        .withf(move |hashes| hashes == [parent_hash])
        .times(1)
        .returning(|_| Vec::new());
    mock_store
        .expect_all_block_and_uncle_data_available()
        .withf(move |hashes, _| hashes == [parent_hash])
        .returning(|_, _| Ok(true));
    // The parent's ancestry: root is already in the store.
    mock_store
        .expect_all_block_and_uncle_data_available()
        .withf(move |hashes, _| hashes == [root_hash])
        .returning(|_, _| Ok(true));
    // root_hash always Confirmed (it is the anchor in the store).
    mock_store
        .expect_get_block_metadata()
        .with(mockall::predicate::eq(root_hash))
        .returning(|_| {
            Ok(BlockMetadata {
                expected_height: Some(0),
                chain_work: bitcoin::Work::from_be_bytes([0u8; 32]),
                status: Status::BlockValid,
                chain: ChainMembership::Confirmed,
            })
        });
    // child_hash: always NotFound (never reaches the store via the
    // fast path; the new design only persists via add_share_block,
    // which the mock here is a no-op for).
    mock_store
        .expect_get_block_metadata()
        .with(mockall::predicate::eq(child_hash))
        .returning(|_| Err(StoreError::NotFound("not found".to_string())));
    // parent_hash: NotFound for the parent's own fast-path lookup, then
    // Confirmed for the cascaded child's validate_asert lookup.
    mock_store
        .expect_get_block_metadata()
        .with(mockall::predicate::eq(parent_hash))
        .times(1)
        .returning(|_| Err(StoreError::NotFound("not found".to_string())));
    mock_store
        .expect_get_block_metadata()
        .with(mockall::predicate::eq(parent_hash))
        .returning(|_| {
            Ok(BlockMetadata {
                expected_height: Some(0),
                chain_work: bitcoin::Work::from_be_bytes([0u8; 32]),
                status: Status::BlockValid,
                chain: ChainMembership::Confirmed,
            })
        });
    mock_store.expect_get_asert_parent().returning(move |_| {
        Ok(AsertParent::from_header(
            &root_header_clone,
            0,
            root_header_clone.time,
        ))
    });
    mock_store
        .expect_add_share_block_and_organise_header()
        .returning(|_| Ok(None));

    let mut mock_validator = MockDefaultShareValidator::default();
    mock_validator.expect_bch_header_rules().return_const(None);

    mock_validator
        .expect_validate_uncles()
        .returning(|_, _| Ok(()));
    mock_validator
        .expect_validate_share_version()
        .returning(|_, _| Ok(()));
    mock_validator
        .expect_validate_header_timestamp()
        .returning(|_, _| Ok(()));
    mock_store
        .expect_get_share_header()
        .returning(|_| Ok(TestShareBlockBuilder::new().build().header));
    let mut pool_difficulty = PoolDifficulty::default();
    pool_difficulty
        .expect_calculate_target_clamped()
        .returning(|_| CompactTarget::from_consensus(crate::shares::share_block::MAX_POOL_TARGET));
    mock_validator
        .expect_pool_difficulty()
        .return_const(pool_difficulty);

    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, _block_fetcher_rx) = block_fetcher::create_block_fetcher_channel();
    let (validation_tx, mut validation_rx) = validation_worker::create_validation_channel();
    let mut receiver = BlockReceiver::new(
        event_rx,
        Arc::new(mock_validator),
        mock_store,
        block_fetcher_handle,
        validation_tx,
    );

    // Child arrives first -- parent is missing in store, so child
    // is buffered.
    let result = receiver.process_share_block(child_block).await;
    assert!(result.is_ok());
    assert_eq!(receiver.pending_count(), 1);

    // Parent arrives -- commits itself, then cascade commits the
    // buffered child.
    let result = receiver.process_share_block(parent_block).await;
    assert!(result.is_ok(), "Expected Ok, got: {}", result.unwrap_err());

    assert_eq!(receiver.pending_count(), 0);

    let event1 = validation_rx
        .try_recv()
        .expect("expected first validation event");
    match event1 {
        ValidationEvent::ValidateBlockHash(hash) => assert_eq!(hash, parent_hash),
        ValidationEvent::ValidateShareBlock(_) => {
            panic!("Expected ValidateBlockHash, got ValidateShareBlock")
        }
    }
    let event2 = validation_rx
        .try_recv()
        .expect("expected second validation event");
    match event2 {
        ValidationEvent::ValidateBlockHash(hash) => assert_eq!(hash, child_hash),
        ValidationEvent::ValidateShareBlock(_) => {
            panic!("Expected ValidateBlockHash, got ValidateShareBlock")
        }
    }
}

#[tokio::test]
async fn test_pending_block_re_received_with_ready_parent_is_processed() {
    let parent_hash = BlockHash::from_byte_array([0xdd; 32]);
    let parent_header = TestShareBlockBuilder::new()
        .nonce(0xe9695790)
        .build()
        .header;
    let parent_header_clone = parent_header.clone();

    let mut child_block = TestShareBlockBuilder::new()
        .prev_share_blockhash(parent_hash.to_string())
        .nonce(0xe9695791)
        .build();
    child_block.header.bits =
        CompactTarget::from_consensus(crate::shares::share_block::MAX_POOL_TARGET);
    let child_hash = child_block.block_hash();
    let child_block_clone = child_block.clone();

    let mut mock_store = ChainStoreHandle::default();
    mock_store
        .expect_get_candidate_tip_height()
        .returning(|| Ok(Some(0)));
    // First arrival: the parent's body is not stored yet, though its header
    // is. Second arrival: the body is, so the block is committed rather
    // than left in pending.
    mock_store
        .expect_all_block_and_uncle_data_available()
        .times(1)
        .returning(|_, _| Ok(false));
    mock_store
        .expect_all_block_and_uncle_data_available()
        .returning(|_, _| Ok(true));
    mock_store
        .expect_get_missing_blockhashes()
        .withf(move |hashes| hashes == [parent_hash])
        .times(1)
        .returning(|_| Vec::new());
    // The child's own metadata lookup (fast path) is NotFound on both
    // arrivals; only add_share_block would have stored it.
    mock_store
        .expect_get_block_metadata()
        .with(mockall::predicate::eq(child_hash))
        .returning(|_| Err(StoreError::NotFound("not found".to_string())));
    // The parent's metadata is read by validate_asert on the second
    // arrival. The ancestry gate reads bodies, not metadata, so it does
    // not consume this.
    mock_store
        .expect_get_block_metadata()
        .with(mockall::predicate::eq(parent_hash))
        .returning(|_| {
            Ok(BlockMetadata {
                expected_height: Some(0),
                chain_work: bitcoin::Work::from_be_bytes([0u8; 32]),
                status: Status::HeaderValid,
                chain: ChainMembership::None,
            })
        });
    mock_store
        .expect_get_asert_parent()
        .with(mockall::predicate::eq(parent_hash))
        .returning(move |_| {
            Ok(AsertParent::from_header(
                &parent_header_clone,
                0,
                parent_header_clone.time,
            ))
        });
    mock_store
        .expect_add_share_block_and_organise_header()
        .returning(|_| Ok(None));

    let mut mock_validator = MockDefaultShareValidator::default();
    mock_validator.expect_bch_header_rules().return_const(None);

    mock_validator
        .expect_validate_uncles()
        .returning(|_, _| Ok(()));
    mock_validator
        .expect_validate_share_version()
        .returning(|_, _| Ok(()));
    mock_validator
        .expect_validate_header_timestamp()
        .returning(|_, _| Ok(()));
    mock_store
        .expect_get_share_header()
        .returning(|_| Ok(TestShareBlockBuilder::new().build().header));
    let mut pool_difficulty = PoolDifficulty::default();
    pool_difficulty
        .expect_calculate_target_clamped()
        .returning(|_| CompactTarget::from_consensus(crate::shares::share_block::MAX_POOL_TARGET));
    mock_validator
        .expect_pool_difficulty()
        .return_const(pool_difficulty);

    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, mut block_fetcher_rx) =
        block_fetcher::create_block_fetcher_channel();
    let (validation_tx, mut validation_rx) = validation_worker::create_validation_channel();
    let mut receiver = BlockReceiver::new(
        event_rx,
        Arc::new(mock_validator),
        mock_store,
        block_fetcher_handle,
        validation_tx,
    );

    // First arrival: parent not ready, block is buffered
    let result = receiver.process_share_block(child_block).await;
    assert!(result.is_ok());
    assert_eq!(receiver.pending_count(), 1);

    // Drain the BlockRequestCompleted from first arrival
    let fetcher_event = block_fetcher_rx.try_recv().unwrap();
    match fetcher_event {
        BlockFetcherEvent::BlockRequestCompleted(hash) => assert_eq!(hash, child_hash),
        other => panic!("Expected BlockRequestCompleted, got: {other}"),
    }

    // Second arrival (via GetData response after headers synced parent).
    // Parent is now HeaderValid. Block should be processed, not dropped.
    let result = receiver.process_share_block(child_block_clone).await;
    assert!(result.is_ok(), "Expected Ok, got: {}", result.unwrap_err());

    // BlockRequestCompleted must be sent to clear the fetcher's in-flight state
    let fetcher_event = block_fetcher_rx.try_recv().unwrap();
    match fetcher_event {
        BlockFetcherEvent::BlockRequestCompleted(hash) => assert_eq!(hash, child_hash),
        other => panic!("Expected BlockRequestCompleted on re-receive, got: {other}"),
    }

    // Block should have been committed and sent to validation
    assert_eq!(receiver.pending_count(), 0);
    let validation_event = validation_rx.try_recv().unwrap();
    match validation_event {
        ValidationEvent::ValidateBlockHash(hash) => assert_eq!(hash, child_hash),
        ValidationEvent::ValidateShareBlock(_) => {
            panic!("Expected ValidateBlockHash, got ValidateShareBlock")
        }
    }
}

#[tokio::test]
async fn test_run_processes_event_and_shuts_down() {
    let missing_parent_hash = BlockHash::from_byte_array([0xbb; 32]);

    let mut mock_store = ChainStoreHandle::default();
    mock_store
        .expect_get_candidate_tip_height()
        .returning(|| Ok(Some(0)));
    mock_store
        .expect_all_block_and_uncle_data_available()
        .returning(|_, _| Err(StoreError::NotFound("no metadata".to_string())));
    mock_store
        .expect_get_block_metadata()
        .returning(|_| Err(StoreError::NotFound("not found".to_string())));
    mock_store
        .expect_get_missing_blockhashes()
        .returning(|hashes| hashes.to_vec());

    let (event_tx, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, _block_fetcher_rx) = block_fetcher::create_block_fetcher_channel();
    let (validation_tx, _validation_rx) = validation_worker::create_validation_channel();
    let receiver = BlockReceiver::new(
        event_rx,
        Arc::new(MockDefaultShareValidator::default()),
        mock_store,
        block_fetcher_handle,
        validation_tx,
    );

    let child_block = TestShareBlockBuilder::new()
        .prev_share_blockhash(missing_parent_hash.to_string())
        .nonce(0xe9695791)
        .build();

    let (result_tx, result_rx) = oneshot::channel();
    event_tx
        .send(BlockReceiverEvent::ShareBlockReceived {
            share_block: child_block,
            result_tx,
        })
        .await
        .unwrap();

    drop(event_tx);

    receiver.run().await;

    let result = result_rx.await.unwrap();
    assert!(result.is_ok());
}

/// A Bitcoin Cash block whose BCH prev is `prev_known` or not, run through
/// `process_share_block`; returns whether its body was stored.
async fn process_bch_block_with_prev(prev_known: bool) -> bool {
    use crate::config::BitcoinCashNetwork;
    use crate::shares::bch_headers::{BchHeaderRules, KnownBchHeader};
    let parent_hash = BlockHash::from_byte_array([0xab; 32]);
    let parent_header = TestShareBlockBuilder::new()
        .nonce(0xe9695790)
        .build()
        .header;
    let bch_prev = BlockHash::from_byte_array([0x77; 32]);
    let stored = Arc::new(AtomicUsize::new(0));
    let stored_count = Arc::clone(&stored);

    let mut mock_store = ChainStoreHandle::default();
    mock_store
        .expect_get_candidate_tip_height()
        .returning(|| Ok(Some(0)));
    mock_store
        .expect_all_block_and_uncle_data_available()
        .returning(|_, _| Ok(true));
    mock_store
        .expect_get_block_metadata()
        .returning(move |hash| {
            if hash == &parent_hash {
                Ok(BlockMetadata {
                    expected_height: Some(0),
                    chain_work: bitcoin::Work::from_be_bytes([0u8; 32]),
                    status: Status::BlockValid,
                    chain: ChainMembership::Confirmed,
                })
            } else {
                Err(StoreError::NotFound("not found".to_string()))
            }
        });
    mock_store.expect_get_asert_parent().returning(move |_| {
        Ok(AsertParent::from_header(
            &parent_header,
            0,
            parent_header.time,
        ))
    });
    mock_store
        .expect_get_share_header()
        .returning(|_| Ok(TestShareBlockBuilder::new().build().header));
    let known = KnownBchHeader {
        height: 10,
        header: TestShareBlockBuilder::new().build().header.bitcoin_header,
        ticks: 6_000,
        next_interval: 600,
    };
    mock_store
        .expect_get_bch_header()
        .returning(move |_| Ok(prev_known.then_some(known)));
    mock_store
        .expect_add_share_block_and_organise_header()
        .returning(move |_| {
            stored_count.fetch_add(1, Ordering::SeqCst);
            Ok(None)
        });

    let mut mock_validator = MockDefaultShareValidator::default();
    mock_validator
        .expect_bch_header_rules()
        .return_const(Some(BchHeaderRules::for_network(
            BitcoinCashNetwork::Mainnet,
        )));
    mock_validator
        .expect_validate_header_timestamp()
        .returning(|_, _| Ok(()));
    mock_validator
        .expect_validate_uncles()
        .returning(|_, _| Ok(()));
    mock_validator
        .expect_validate_share_version()
        .returning(|_, _| Ok(()));
    let mut pool_difficulty = PoolDifficulty::default();
    pool_difficulty
        .expect_calculate_target_clamped()
        .returning(|_| CompactTarget::from_consensus(crate::shares::share_block::MAX_POOL_TARGET));
    mock_validator
        .expect_pool_difficulty()
        .return_const(pool_difficulty);

    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, _block_fetcher_rx) = block_fetcher::create_block_fetcher_channel();
    let (validation_tx, _validation_rx) = validation_worker::create_validation_channel();
    let mut receiver = BlockReceiver::new(
        event_rx,
        Arc::new(mock_validator),
        mock_store,
        block_fetcher_handle,
        validation_tx,
    );

    let mut child_block = TestShareBlockBuilder::new()
        .prev_share_blockhash(parent_hash.to_string())
        .nonce(0xe9695791)
        .build();
    child_block.header.bits =
        CompactTarget::from_consensus(crate::shares::share_block::MAX_POOL_TARGET);
    child_block.header.bitcoin_header.prev_blockhash = bch_prev;

    let result = receiver.process_share_block(child_block).await;
    assert!(result.is_ok(), "Expected Ok, got: {}", result.unwrap_err());
    stored.load(Ordering::SeqCst) == 1
}

/// Mining on the current chain: a body whose BCH prev is unknown is not
/// stored, and gets no verdict; with the header known it is.
#[tokio::test]
async fn test_a_bch_block_is_stored_only_once_its_bch_prev_is_known() {
    assert!(!process_bch_block_with_prev(false).await);
    assert!(process_bch_block_with_prev(true).await);
}

/// Block receipt accepts a Bitcoin Cash share four times harder than its
/// minimum, in the band of four its stored parent gives it
/// (`shares::band`): the parent at its minimum with cap 4104 steps its child
/// down to 4096.
#[test]
fn test_validate_asert_accepts_a_heavier_share_inside_the_band() {
    let parent = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .bits(CompactTarget::from_consensus(0x1c40_0000))
        .band(
            CompactTarget::from_consensus(0x1c40_0000),
            CompactTarget::from_consensus(0x1c40_0000),
            4104,
        )
        .nonce(1)
        .build()
        .header;
    let child = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .prev_share_blockhash(parent.block_hash().to_string())
        .bits(CompactTarget::from_consensus(0x1c10_0000))
        .band(
            CompactTarget::from_consensus(0x1c40_0000),
            CompactTarget::from_consensus(0x1c08_0000),
            4096,
        )
        .nonce(2)
        .build();
    let mut chain_store_handle = ChainStoreHandle::default();
    let stored_parent = parent.clone();
    chain_store_handle
        .expect_get_share_header()
        .returning(move |_| Ok(stored_parent.clone()));
    let asert_parent = parent.clone();
    chain_store_handle
        .expect_get_asert_parent()
        .returning(move |_| {
            Ok(AsertParent::from_header(
                &asert_parent,
                0,
                asert_parent.time,
            ))
        });
    let mut pool_difficulty = PoolDifficulty::default();
    pool_difficulty
        .expect_calculate_target_clamped()
        .returning(|_| CompactTarget::from_consensus(0x1c40_0000));
    let mut mock_validator = MockDefaultShareValidator::default();
    mock_validator
        .expect_pool_difficulty()
        .return_const(pool_difficulty);
    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, _) = block_fetcher::create_block_fetcher_channel();
    let (validation_tx, _) = validation_worker::create_validation_channel();
    let receiver = BlockReceiver::new(
        event_rx,
        Arc::new(mock_validator),
        chain_store_handle,
        block_fetcher_handle,
        validation_tx,
    );

    let result = receiver.validate_asert(&child);

    assert!(result.is_ok(), "Expected Ok, got: {}", result.unwrap_err());
}

/// A share eight times harder than its minimum in a band of four is
/// refused at block receipt.
#[test]
fn test_validate_asert_refuses_a_share_past_the_band_cap() {
    let parent = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .bits(CompactTarget::from_consensus(0x1c40_0000))
        .band(
            CompactTarget::from_consensus(0x1c40_0000),
            CompactTarget::from_consensus(0x1c40_0000),
            4104,
        )
        .nonce(1)
        .build()
        .header;
    let child = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .prev_share_blockhash(parent.block_hash().to_string())
        .bits(CompactTarget::from_consensus(0x1c08_0000))
        .band(
            CompactTarget::from_consensus(0x1c40_0000),
            CompactTarget::from_consensus(0x1c08_0000),
            4096,
        )
        .nonce(2)
        .build();
    let mut chain_store_handle = ChainStoreHandle::default();
    let stored_parent = parent.clone();
    chain_store_handle
        .expect_get_share_header()
        .returning(move |_| Ok(stored_parent.clone()));
    let asert_parent = parent.clone();
    chain_store_handle
        .expect_get_asert_parent()
        .returning(move |_| {
            Ok(AsertParent::from_header(
                &asert_parent,
                0,
                asert_parent.time,
            ))
        });
    let mut pool_difficulty = PoolDifficulty::default();
    pool_difficulty
        .expect_calculate_target_clamped()
        .returning(|_| CompactTarget::from_consensus(0x1c40_0000));
    let mut mock_validator = MockDefaultShareValidator::default();
    mock_validator
        .expect_pool_difficulty()
        .return_const(pool_difficulty);
    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, _) = block_fetcher::create_block_fetcher_channel();
    let (validation_tx, _) = validation_worker::create_validation_channel();
    let receiver = BlockReceiver::new(
        event_rx,
        Arc::new(mock_validator),
        chain_store_handle,
        block_fetcher_handle,
        validation_tx,
    );

    let error = receiver.validate_asert(&child).unwrap_err().to_string();

    assert!(error.contains("outside the difficulty band"), "{error}");
    assert!(
        error.contains("more than 4096/1024 times harder than the minimum"),
        "{error}"
    );
}

/// A share easier than its minimum is refused at block receipt.
#[test]
fn test_validate_asert_refuses_a_share_easier_than_its_minimum() {
    let parent = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .bits(CompactTarget::from_consensus(0x1c40_0000))
        .band(
            CompactTarget::from_consensus(0x1c40_0000),
            CompactTarget::from_consensus(0x1c40_0000),
            4104,
        )
        .nonce(1)
        .build()
        .header;
    let child = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .prev_share_blockhash(parent.block_hash().to_string())
        .bits(CompactTarget::from_consensus(0x1c40_0001))
        .band(
            CompactTarget::from_consensus(0x1c40_0000),
            CompactTarget::from_consensus(0x1c40_0001),
            4096,
        )
        .nonce(2)
        .build();
    let mut chain_store_handle = ChainStoreHandle::default();
    let stored_parent = parent.clone();
    chain_store_handle
        .expect_get_share_header()
        .returning(move |_| Ok(stored_parent.clone()));
    let asert_parent = parent.clone();
    chain_store_handle
        .expect_get_asert_parent()
        .returning(move |_| {
            Ok(AsertParent::from_header(
                &asert_parent,
                0,
                asert_parent.time,
            ))
        });
    let mut pool_difficulty = PoolDifficulty::default();
    pool_difficulty
        .expect_calculate_target_clamped()
        .returning(|_| CompactTarget::from_consensus(0x1c40_0000));
    let mut mock_validator = MockDefaultShareValidator::default();
    mock_validator
        .expect_pool_difficulty()
        .return_const(pool_difficulty);
    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, _) = block_fetcher::create_block_fetcher_channel();
    let (validation_tx, _) = validation_worker::create_validation_channel();
    let receiver = BlockReceiver::new(
        event_rx,
        Arc::new(mock_validator),
        chain_store_handle,
        block_fetcher_handle,
        validation_tx,
    );

    let error = receiver.validate_asert(&child).unwrap_err().to_string();

    assert!(error.contains("easier than the minimum"), "{error}");
}

/// A share whose band cap is not one step from its parent's is refused at
/// block receipt.
#[test]
fn test_validate_asert_refuses_a_band_cap_off_its_step() {
    let parent = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .bits(CompactTarget::from_consensus(0x1c40_0000))
        .band(
            CompactTarget::from_consensus(0x1c40_0000),
            CompactTarget::from_consensus(0x1c40_0000),
            4104,
        )
        .nonce(1)
        .build()
        .header;
    let child = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .prev_share_blockhash(parent.block_hash().to_string())
        .bits(CompactTarget::from_consensus(0x1c40_0000))
        .band(
            CompactTarget::from_consensus(0x1c40_0000),
            CompactTarget::from_consensus(0x1c40_0000),
            4104,
        )
        .nonce(2)
        .build();
    let mut chain_store_handle = ChainStoreHandle::default();
    let stored_parent = parent.clone();
    chain_store_handle
        .expect_get_share_header()
        .returning(move |_| Ok(stored_parent.clone()));
    let asert_parent = parent.clone();
    chain_store_handle
        .expect_get_asert_parent()
        .returning(move |_| {
            Ok(AsertParent::from_header(
                &asert_parent,
                0,
                asert_parent.time,
            ))
        });
    let mut pool_difficulty = PoolDifficulty::default();
    pool_difficulty
        .expect_calculate_target_clamped()
        .returning(|_| CompactTarget::from_consensus(0x1c40_0000));
    let mut mock_validator = MockDefaultShareValidator::default();
    mock_validator
        .expect_pool_difficulty()
        .return_const(pool_difficulty);
    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, _) = block_fetcher::create_block_fetcher_channel();
    let (validation_tx, _) = validation_worker::create_validation_channel();
    let receiver = BlockReceiver::new(
        event_rx,
        Arc::new(mock_validator),
        chain_store_handle,
        block_fetcher_handle,
        validation_tx,
    );

    let error = receiver.validate_asert(&child).unwrap_err().to_string();

    assert!(
        error.contains("band cap 4104 is not one step from the parent's, which gives 4096"),
        "{error}"
    );
}

/// A share whose minimum is not the ASERT target from its parent is refused
/// at block receipt, as a share with the wrong bits was before the band.
#[test]
fn test_validate_asert_refuses_a_minimum_other_than_the_asert_target() {
    let parent = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .bits(CompactTarget::from_consensus(0x1c40_0000))
        .band(
            CompactTarget::from_consensus(0x1c40_0000),
            CompactTarget::from_consensus(0x1c40_0000),
            4104,
        )
        .nonce(1)
        .build()
        .header;
    let child = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .prev_share_blockhash(parent.block_hash().to_string())
        .bits(CompactTarget::from_consensus(0x1c3f_0000))
        .band(
            CompactTarget::from_consensus(0x1c3f_0000),
            CompactTarget::from_consensus(0x1c3f_0000),
            4096,
        )
        .nonce(2)
        .build();
    let mut chain_store_handle = ChainStoreHandle::default();
    let stored_parent = parent.clone();
    chain_store_handle
        .expect_get_share_header()
        .returning(move |_| Ok(stored_parent.clone()));
    let asert_parent = parent.clone();
    chain_store_handle
        .expect_get_asert_parent()
        .returning(move |_| {
            Ok(AsertParent::from_header(
                &asert_parent,
                0,
                asert_parent.time,
            ))
        });
    let mut pool_difficulty = PoolDifficulty::default();
    pool_difficulty
        .expect_calculate_target_clamped()
        .returning(|_| CompactTarget::from_consensus(0x1c40_0000));
    let mut mock_validator = MockDefaultShareValidator::default();
    mock_validator
        .expect_pool_difficulty()
        .return_const(pool_difficulty);
    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, _) = block_fetcher::create_block_fetcher_channel();
    let (validation_tx, _) = validation_worker::create_validation_channel();
    let receiver = BlockReceiver::new(
        event_rx,
        Arc::new(mock_validator),
        chain_store_handle,
        block_fetcher_handle,
        validation_tx,
    );

    let error = receiver.validate_asert(&child).unwrap_err().to_string();

    assert!(error.contains("ASERT mismatch"), "{error}");
    assert!(
        error.contains("declared bits 0x1c3f0000, expected 0x1c400000"),
        "{error}"
    );
}

/// A share whose node wanted a target easier than its own is accepted at
/// block receipt: `wanted_bits` is a signal only, and easier it asks for an
/// easier weak target (`shares::weak::weak_share_asks`).
#[test]
fn test_validate_asert_accepts_wanted_bits_easier_than_bits() {
    let parent = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .bits(CompactTarget::from_consensus(0x1c40_0000))
        .band(
            CompactTarget::from_consensus(0x1c40_0000),
            CompactTarget::from_consensus(0x1c40_0000),
            4104,
        )
        .nonce(1)
        .build()
        .header;
    let child = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .prev_share_blockhash(parent.block_hash().to_string())
        .bits(CompactTarget::from_consensus(0x1c10_0000))
        .band(
            CompactTarget::from_consensus(0x1c40_0000),
            CompactTarget::from_consensus(0x1c20_0000),
            4096,
        )
        .nonce(2)
        .build();
    let mut chain_store_handle = ChainStoreHandle::default();
    let stored_parent = parent.clone();
    chain_store_handle
        .expect_get_share_header()
        .returning(move |_| Ok(stored_parent.clone()));
    let asert_parent = parent.clone();
    chain_store_handle
        .expect_get_asert_parent()
        .returning(move |_| {
            Ok(AsertParent::from_header(
                &asert_parent,
                0,
                asert_parent.time,
            ))
        });
    let mut pool_difficulty = PoolDifficulty::default();
    pool_difficulty
        .expect_calculate_target_clamped()
        .returning(|_| CompactTarget::from_consensus(0x1c40_0000));
    let mut mock_validator = MockDefaultShareValidator::default();
    mock_validator
        .expect_pool_difficulty()
        .return_const(pool_difficulty);
    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, _) = block_fetcher::create_block_fetcher_channel();
    let (validation_tx, _) = validation_worker::create_validation_channel();
    let receiver = BlockReceiver::new(
        event_rx,
        Arc::new(mock_validator),
        chain_store_handle,
        block_fetcher_handle,
        validation_tx,
    );

    let result = receiver.validate_asert(&child);

    assert!(result.is_ok(), "{}", result.unwrap_err());
}

//* Header-check forwarding: a share a peer sent is relayed once it passes
//* the header check and is stored, before its body is validated. It is
//* never relayed when its header fails, twice, when it or its parent is
//* already Invalid, or while the chain is not current. Each test drops the
//* receiver before reading the relay channel, so an empty channel reads as
//* None rather than waiting.

/// A share whose header checks out is relayed once stored, before its body
/// is validated. Its parent is only `HeaderValid`: the parent's body need
/// not be validated either. The validator has no `validate_share_block`
/// expectation, so a body check here would panic.
#[tokio::test]
async fn test_a_share_passing_the_header_check_is_relayed_before_its_body_is_validated() {
    let parent_hash = BlockHash::from_byte_array([0x61; 32]);
    let parent_header = TestShareBlockBuilder::new()
        .nonce(0xe9695790)
        .build()
        .header;

    let mut mock_store = ChainStoreHandle::default();
    mock_store
        .expect_get_candidate_tip_height()
        .returning(|| Ok(Some(0)));
    mock_store
        .expect_all_block_and_uncle_data_available()
        .returning(|_, _| Ok(true));
    mock_store
        .expect_get_block_metadata()
        .returning(move |hash| {
            if hash == &parent_hash {
                Ok(BlockMetadata {
                    expected_height: Some(0),
                    chain_work: bitcoin::Work::from_be_bytes([0u8; 32]),
                    status: Status::HeaderValid,
                    chain: ChainMembership::Candidate,
                })
            } else {
                Err(StoreError::NotFound("not found".to_string()))
            }
        });
    mock_store
        .expect_get_asert_parent()
        .with(mockall::predicate::eq(parent_hash))
        .returning(move |_| {
            Ok(AsertParent::from_header(
                &parent_header,
                0,
                parent_header.time,
            ))
        });
    mock_store
        .expect_get_share_header()
        .returning(|_| Ok(TestShareBlockBuilder::new().build().header));
    mock_store.expect_share_block_exists().returning(|_| false);
    mock_store.expect_is_current().returning(|| true);
    mock_store
        .expect_carried_bch_headers()
        .returning(|_, _, _| Vec::new());
    mock_store
        .expect_add_share_block_and_organise_header()
        .times(1)
        .returning(|_| Ok(None));

    let mut mock_validator = MockDefaultShareValidator::default();
    mock_validator.expect_bch_header_rules().return_const(None);
    mock_validator
        .expect_validate_uncles()
        .returning(|_, _| Ok(()));
    mock_validator
        .expect_validate_share_version()
        .returning(|_, _| Ok(()));
    mock_validator
        .expect_validate_header_timestamp()
        .returning(|_, _| Ok(()));
    let mut pool_difficulty = PoolDifficulty::default();
    pool_difficulty
        .expect_calculate_target_clamped()
        .returning(|_| CompactTarget::from_consensus(crate::shares::share_block::MAX_POOL_TARGET));
    mock_validator
        .expect_pool_difficulty()
        .return_const(pool_difficulty);

    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, _block_fetcher_rx) = block_fetcher::create_block_fetcher_channel();
    let (validation_tx, mut validation_rx) = validation_worker::create_validation_channel();
    let (relay_tx, mut relay_rx) = mpsc::channel(8);
    let mut receiver = BlockReceiver::new(
        event_rx,
        Arc::new(mock_validator),
        mock_store,
        block_fetcher_handle,
        validation_tx,
    )
    .with_relay(relay_tx);

    let mut child_block = TestShareBlockBuilder::new()
        .prev_share_blockhash(parent_hash.to_string())
        .nonce(0xe9695791)
        .build();
    child_block.header.bits =
        CompactTarget::from_consensus(crate::shares::share_block::MAX_POOL_TARGET);
    let child_hash = child_block.block_hash();

    let result = receiver.process_share_block(child_block).await;
    assert!(result.is_ok(), "Expected Ok, got: {}", result.unwrap_err());
    drop(receiver);

    match relay_rx.recv().await {
        Some(SwarmSend::BroadcastBlock(relayed, _)) => assert_eq!(relayed.block_hash(), child_hash),
        _ => panic!("Expected the share relayed once its header checked out"),
    }
    assert!(
        relay_rx.recv().await.is_none(),
        "the share must be relayed once"
    );
    match validation_rx.try_recv() {
        Ok(ValidationEvent::ValidateBlockHash(hash)) => assert_eq!(hash, child_hash),
        _ => panic!("Expected the body queued for full validation"),
    }
}

/// A share whose header check fails is dropped before it is stored, so it
/// is never relayed: the minimum it declares is not the ASERT target its
/// parent gives. Nothing about relaying is asked of the store.
#[tokio::test]
async fn test_a_share_failing_the_header_check_is_not_relayed() {
    let parent_hash = BlockHash::from_byte_array([0x62; 32]);
    let parent_header = TestShareBlockBuilder::new()
        .nonce(0xe9695790)
        .build()
        .header;

    let mut mock_store = ChainStoreHandle::default();
    mock_store
        .expect_get_candidate_tip_height()
        .returning(|| Ok(Some(0)));
    mock_store
        .expect_all_block_and_uncle_data_available()
        .returning(|_, _| Ok(true));
    mock_store
        .expect_get_block_metadata()
        .returning(|_| Err(StoreError::NotFound("not found".to_string())));
    mock_store.expect_get_asert_parent().returning(move |_| {
        Ok(AsertParent::from_header(
            &parent_header,
            0,
            parent_header.time,
        ))
    });
    mock_store
        .expect_add_share_block_and_organise_header()
        .never();

    let mut pool_difficulty = PoolDifficulty::default();
    pool_difficulty
        .expect_calculate_target_clamped()
        .returning(|_| CompactTarget::from_consensus(0x1d00ffff));
    let mut mock_validator = MockDefaultShareValidator::default();
    mock_validator.expect_bch_header_rules().return_const(None);
    mock_validator
        .expect_pool_difficulty()
        .return_const(pool_difficulty);

    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, _block_fetcher_rx) = block_fetcher::create_block_fetcher_channel();
    let (validation_tx, mut validation_rx) = validation_worker::create_validation_channel();
    let (relay_tx, mut relay_rx) = mpsc::channel(8);
    let mut receiver = BlockReceiver::new(
        event_rx,
        Arc::new(mock_validator),
        mock_store,
        block_fetcher_handle,
        validation_tx,
    )
    .with_relay(relay_tx);

    let mut child_block = TestShareBlockBuilder::new()
        .prev_share_blockhash(parent_hash.to_string())
        .nonce(0xe9695791)
        .build();
    child_block.header.bits =
        CompactTarget::from_consensus(crate::shares::share_block::MAX_POOL_TARGET);

    let result = receiver.process_share_block(child_block).await;
    assert!(result.is_ok());
    drop(receiver);

    assert!(
        relay_rx.recv().await.is_none(),
        "a share whose header fails must never be relayed"
    );
    assert!(validation_rx.try_recv().is_err());
}

/// A share whose version the vote does not allow is dropped before it is
/// stored, so it is never relayed: a peer that does not implement that
/// version would disconnect this node for sending it.
#[tokio::test]
async fn test_a_share_the_version_vote_refuses_is_not_stored_or_relayed() {
    let parent_hash = BlockHash::from_byte_array([0x63; 32]);
    let parent_header = TestShareBlockBuilder::new()
        .nonce(0xe9695790)
        .build()
        .header;

    let mut mock_store = ChainStoreHandle::default();
    mock_store
        .expect_get_candidate_tip_height()
        .returning(|| Ok(Some(0)));
    mock_store
        .expect_all_block_and_uncle_data_available()
        .returning(|_, _| Ok(true));
    mock_store
        .expect_get_block_metadata()
        .returning(|_| Err(StoreError::NotFound("not found".to_string())));
    mock_store.expect_get_asert_parent().returning(move |_| {
        Ok(AsertParent::from_header(
            &parent_header,
            0,
            parent_header.time,
        ))
    });
    mock_store
        .expect_get_share_header()
        .returning(|_| Ok(TestShareBlockBuilder::new().build().header));
    mock_store
        .expect_add_share_block_and_organise_header()
        .never();

    let mut child_block = TestShareBlockBuilder::new()
        .prev_share_blockhash(parent_hash.to_string())
        .nonce(0xe9695791)
        .build();
    child_block.header.share_version.version = 2;
    child_block.header.bits =
        CompactTarget::from_consensus(crate::shares::share_block::MAX_POOL_TARGET);

    let expected_bits = child_block.header.minimum_bits();
    let mut pool_difficulty = PoolDifficulty::default();
    pool_difficulty
        .expect_calculate_target_clamped()
        .returning(move |_| expected_bits);
    let mut mock_validator = MockDefaultShareValidator::default();
    mock_validator.expect_bch_header_rules().return_const(None);
    mock_validator
        .expect_pool_difficulty()
        .return_const(pool_difficulty);
    mock_validator
        .expect_validate_header_timestamp()
        .returning(|_, _| Ok(()));
    mock_validator
        .expect_validate_uncles()
        .returning(|_, _| Ok(()));
    mock_validator
        .expect_validate_share_version()
        .times(1)
        .returning(|_, _| {
            Err(ValidationError::consensus(
                "Invalid share version: no support",
            ))
        });

    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, _block_fetcher_rx) = block_fetcher::create_block_fetcher_channel();
    let (validation_tx, mut validation_rx) = validation_worker::create_validation_channel();
    let (relay_tx, mut relay_rx) = mpsc::channel(8);
    let mut receiver = BlockReceiver::new(
        event_rx,
        Arc::new(mock_validator),
        mock_store,
        block_fetcher_handle,
        validation_tx,
    )
    .with_relay(relay_tx);

    let result = receiver.process_share_block(child_block).await;
    assert!(result.is_ok(), "a dropped share is no fault of its sender");
    drop(receiver);

    assert!(
        relay_rx.recv().await.is_none(),
        "a share the vote refuses must never be relayed"
    );
    assert!(validation_rx.try_recv().is_err());
}

/// A share claiming version 0 is stored and relayed as nodes that implement
/// version 1 alone do, without a look at the vote. Block validation refuses it
/// afterwards, on those nodes and on this one.
#[tokio::test]
async fn test_a_version_zero_share_is_stored_and_relayed_without_a_look_at_the_vote() {
    let parent_hash = BlockHash::from_byte_array([0x63; 32]);
    let parent_header = TestShareBlockBuilder::new()
        .nonce(0xe9695790)
        .build()
        .header;

    let mut mock_store = ChainStoreHandle::default();
    mock_store
        .expect_get_candidate_tip_height()
        .returning(|| Ok(Some(0)));
    mock_store
        .expect_all_block_and_uncle_data_available()
        .returning(|_, _| Ok(true));
    mock_store
        .expect_get_block_metadata()
        .returning(|_| Err(StoreError::NotFound("not found".to_string())));
    mock_store.expect_get_asert_parent().returning(move |_| {
        Ok(AsertParent::from_header(
            &parent_header,
            0,
            parent_header.time,
        ))
    });
    mock_store
        .expect_get_share_header()
        .returning(|_| Ok(TestShareBlockBuilder::new().build().header));
    mock_store.expect_share_block_exists().returning(|_| false);
    mock_store.expect_is_current().returning(|| true);
    mock_store
        .expect_carried_bch_headers()
        .returning(|_, _, _| Vec::new());
    mock_store
        .expect_add_share_block_and_organise_header()
        .times(1)
        .returning(|_| Ok(None));

    let mut child_block = TestShareBlockBuilder::new()
        .prev_share_blockhash(parent_hash.to_string())
        .nonce(0xe9695791)
        .build();
    child_block.header.share_version.version = 0;
    child_block.header.bits =
        CompactTarget::from_consensus(crate::shares::share_block::MAX_POOL_TARGET);

    let expected_bits = child_block.header.minimum_bits();
    let mut pool_difficulty = PoolDifficulty::default();
    pool_difficulty
        .expect_calculate_target_clamped()
        .returning(move |_| expected_bits);
    let mut mock_validator = MockDefaultShareValidator::default();
    mock_validator.expect_bch_header_rules().return_const(None);
    mock_validator
        .expect_pool_difficulty()
        .return_const(pool_difficulty);
    mock_validator
        .expect_validate_header_timestamp()
        .returning(|_, _| Ok(()));
    mock_validator
        .expect_validate_uncles()
        .returning(|_, _| Ok(()));
    mock_validator.expect_validate_share_version().never();

    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, _block_fetcher_rx) = block_fetcher::create_block_fetcher_channel();
    let (validation_tx, mut validation_rx) = validation_worker::create_validation_channel();
    let (relay_tx, mut relay_rx) = mpsc::channel(8);
    let mut receiver = BlockReceiver::new(
        event_rx,
        Arc::new(mock_validator),
        mock_store,
        block_fetcher_handle,
        validation_tx,
    )
    .with_relay(relay_tx);

    let child_hash = child_block.block_hash();
    let result = receiver.process_share_block(child_block).await;
    assert!(result.is_ok(), "Expected Ok, got: {}", result.unwrap_err());
    drop(receiver);

    match relay_rx.recv().await {
        Some(SwarmSend::BroadcastBlock(relayed, _)) => assert_eq!(relayed.block_hash(), child_hash),
        _ => panic!("Expected the share relayed once its header checked out"),
    }
    match validation_rx.try_recv() {
        Ok(ValidationEvent::ValidateBlockHash(hash)) => assert_eq!(hash, child_hash),
        _ => panic!("Expected the body queued for full validation"),
    }
}

/// A copy of a share whose body is already stored, here a second copy that
/// reached the receiver before the first was stored, is not relayed again:
/// the first copy's store decided its relay. It is stored and queued for
/// validation as before.
#[tokio::test]
async fn test_a_second_copy_of_a_stored_share_is_not_relayed_again() {
    let parent_hash = BlockHash::from_byte_array([0x63; 32]);
    let parent_header = TestShareBlockBuilder::new()
        .nonce(0xe9695790)
        .build()
        .header;

    let mut mock_store = ChainStoreHandle::default();
    mock_store
        .expect_get_candidate_tip_height()
        .returning(|| Ok(Some(0)));
    mock_store
        .expect_all_block_and_uncle_data_available()
        .returning(|_, _| Ok(true));
    mock_store.expect_get_block_metadata().returning(|_| {
        Ok(BlockMetadata {
            expected_height: Some(0),
            chain_work: bitcoin::Work::from_be_bytes([0u8; 32]),
            status: Status::HeaderValid,
            chain: ChainMembership::Candidate,
        })
    });
    mock_store.expect_get_asert_parent().returning(move |_| {
        Ok(AsertParent::from_header(
            &parent_header,
            0,
            parent_header.time,
        ))
    });
    mock_store
        .expect_get_share_header()
        .returning(|_| Ok(TestShareBlockBuilder::new().build().header));
    mock_store.expect_share_block_exists().returning(|_| true);
    mock_store.expect_is_current().returning(|| true);
    mock_store
        .expect_add_share_block_and_organise_header()
        .times(1)
        .returning(|_| Ok(None));

    let mut mock_validator = MockDefaultShareValidator::default();
    mock_validator.expect_bch_header_rules().return_const(None);
    mock_validator
        .expect_validate_uncles()
        .returning(|_, _| Ok(()));
    mock_validator
        .expect_validate_share_version()
        .returning(|_, _| Ok(()));
    mock_validator
        .expect_validate_header_timestamp()
        .returning(|_, _| Ok(()));
    let mut pool_difficulty = PoolDifficulty::default();
    pool_difficulty
        .expect_calculate_target_clamped()
        .returning(|_| CompactTarget::from_consensus(crate::shares::share_block::MAX_POOL_TARGET));
    mock_validator
        .expect_pool_difficulty()
        .return_const(pool_difficulty);

    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, _block_fetcher_rx) = block_fetcher::create_block_fetcher_channel();
    let (validation_tx, mut validation_rx) = validation_worker::create_validation_channel();
    let (relay_tx, mut relay_rx) = mpsc::channel(8);
    let mut receiver = BlockReceiver::new(
        event_rx,
        Arc::new(mock_validator),
        mock_store,
        block_fetcher_handle,
        validation_tx,
    )
    .with_relay(relay_tx);

    let mut child_block = TestShareBlockBuilder::new()
        .prev_share_blockhash(parent_hash.to_string())
        .nonce(0xe9695791)
        .build();
    child_block.header.bits =
        CompactTarget::from_consensus(crate::shares::share_block::MAX_POOL_TARGET);

    let result = receiver.process_share_block(child_block).await;
    assert!(result.is_ok(), "Expected Ok, got: {}", result.unwrap_err());
    drop(receiver);

    assert!(
        relay_rx.recv().await.is_none(),
        "a share must never be relayed twice"
    );
    assert!(validation_rx.try_recv().is_ok());
}

/// A share already marked `Invalid` is dropped on arrival, before any
/// header check, so it is never relayed.
#[tokio::test]
async fn test_a_share_already_found_invalid_is_not_relayed() {
    let share_block = TestShareBlockBuilder::new().nonce(0xe9695791).build();
    let block_hash = share_block.block_hash();

    let mut mock_store = ChainStoreHandle::default();
    mock_store
        .expect_get_block_metadata()
        .with(mockall::predicate::eq(block_hash))
        .returning(|_| {
            Ok(BlockMetadata {
                expected_height: Some(1),
                chain_work: bitcoin::Work::from_be_bytes([0u8; 32]),
                status: Status::Invalid,
                chain: ChainMembership::None,
            })
        });
    mock_store
        .expect_add_share_block_and_organise_header()
        .never();

    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, _block_fetcher_rx) = block_fetcher::create_block_fetcher_channel();
    let (validation_tx, mut validation_rx) = validation_worker::create_validation_channel();
    let (relay_tx, mut relay_rx) = mpsc::channel(8);
    let mut receiver = BlockReceiver::new(
        event_rx,
        Arc::new(MockDefaultShareValidator::default()),
        mock_store,
        block_fetcher_handle,
        validation_tx,
    )
    .with_relay(relay_tx);

    let result = receiver.process_share_block(share_block).await;
    assert!(result.is_ok());
    drop(receiver);

    assert!(
        relay_rx.recv().await.is_none(),
        "a share already found invalid must never be relayed"
    );
    assert!(validation_rx.try_recv().is_err());
}

/// A share whose parent this node marked `Invalid` is invalid by descent,
/// so it is not relayed, though its header checks out against the parent's
/// header. It is stored and queued as before; the organise worker drops it.
#[tokio::test]
async fn test_a_share_on_an_invalid_parent_is_not_relayed() {
    let parent_hash = BlockHash::from_byte_array([0x64; 32]);
    let parent_header = TestShareBlockBuilder::new()
        .nonce(0xe9695790)
        .build()
        .header;

    let mut mock_store = ChainStoreHandle::default();
    mock_store
        .expect_get_candidate_tip_height()
        .returning(|| Ok(Some(0)));
    mock_store
        .expect_all_block_and_uncle_data_available()
        .returning(|_, _| Ok(true));
    mock_store
        .expect_get_block_metadata()
        .returning(move |hash| {
            if hash == &parent_hash {
                Ok(BlockMetadata {
                    expected_height: Some(0),
                    chain_work: bitcoin::Work::from_be_bytes([0u8; 32]),
                    status: Status::Invalid,
                    chain: ChainMembership::None,
                })
            } else {
                Err(StoreError::NotFound("not found".to_string()))
            }
        });
    mock_store.expect_get_asert_parent().returning(move |_| {
        Ok(AsertParent::from_header(
            &parent_header,
            0,
            parent_header.time,
        ))
    });
    mock_store
        .expect_get_share_header()
        .returning(|_| Ok(TestShareBlockBuilder::new().build().header));
    mock_store.expect_share_block_exists().returning(|_| false);
    mock_store.expect_is_current().returning(|| true);
    mock_store
        .expect_add_share_block_and_organise_header()
        .times(1)
        .returning(|_| Ok(None));

    let mut mock_validator = MockDefaultShareValidator::default();
    mock_validator.expect_bch_header_rules().return_const(None);
    mock_validator
        .expect_validate_uncles()
        .returning(|_, _| Ok(()));
    mock_validator
        .expect_validate_share_version()
        .returning(|_, _| Ok(()));
    mock_validator
        .expect_validate_header_timestamp()
        .returning(|_, _| Ok(()));
    let mut pool_difficulty = PoolDifficulty::default();
    pool_difficulty
        .expect_calculate_target_clamped()
        .returning(|_| CompactTarget::from_consensus(crate::shares::share_block::MAX_POOL_TARGET));
    mock_validator
        .expect_pool_difficulty()
        .return_const(pool_difficulty);

    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, _block_fetcher_rx) = block_fetcher::create_block_fetcher_channel();
    let (validation_tx, _validation_rx) = validation_worker::create_validation_channel();
    let (relay_tx, mut relay_rx) = mpsc::channel(8);
    let mut receiver = BlockReceiver::new(
        event_rx,
        Arc::new(mock_validator),
        mock_store,
        block_fetcher_handle,
        validation_tx,
    )
    .with_relay(relay_tx);

    let mut child_block = TestShareBlockBuilder::new()
        .prev_share_blockhash(parent_hash.to_string())
        .nonce(0xe9695791)
        .build();
    child_block.header.bits =
        CompactTarget::from_consensus(crate::shares::share_block::MAX_POOL_TARGET);

    let result = receiver.process_share_block(child_block).await;
    assert!(result.is_ok(), "Expected Ok, got: {}", result.unwrap_err());
    drop(receiver);

    assert!(
        relay_rx.recv().await.is_none(),
        "a child of an invalid share must not be relayed"
    );
}

/// While the chain is not current, as during a sync, a share that passes
/// the header check is stored and queued for validation but not relayed,
/// so a node catching up does not relay history.
#[tokio::test]
async fn test_a_share_is_not_relayed_while_the_chain_is_not_current() {
    let parent_hash = BlockHash::from_byte_array([0x65; 32]);
    let parent_header = TestShareBlockBuilder::new()
        .nonce(0xe9695790)
        .build()
        .header;

    let mut mock_store = ChainStoreHandle::default();
    mock_store
        .expect_get_candidate_tip_height()
        .returning(|| Ok(Some(0)));
    mock_store
        .expect_all_block_and_uncle_data_available()
        .returning(|_, _| Ok(true));
    mock_store
        .expect_get_block_metadata()
        .returning(move |hash| {
            if hash == &parent_hash {
                Ok(BlockMetadata {
                    expected_height: Some(0),
                    chain_work: bitcoin::Work::from_be_bytes([0u8; 32]),
                    status: Status::BlockValid,
                    chain: ChainMembership::Confirmed,
                })
            } else {
                Err(StoreError::NotFound("not found".to_string()))
            }
        });
    mock_store.expect_get_asert_parent().returning(move |_| {
        Ok(AsertParent::from_header(
            &parent_header,
            0,
            parent_header.time,
        ))
    });
    mock_store
        .expect_get_share_header()
        .returning(|_| Ok(TestShareBlockBuilder::new().build().header));
    mock_store.expect_share_block_exists().returning(|_| false);
    mock_store.expect_is_current().returning(|| false);
    mock_store
        .expect_add_share_block_and_organise_header()
        .times(1)
        .returning(|_| Ok(None));

    let mut mock_validator = MockDefaultShareValidator::default();
    mock_validator.expect_bch_header_rules().return_const(None);
    mock_validator
        .expect_validate_uncles()
        .returning(|_, _| Ok(()));
    mock_validator
        .expect_validate_share_version()
        .returning(|_, _| Ok(()));
    mock_validator
        .expect_validate_header_timestamp()
        .returning(|_, _| Ok(()));
    let mut pool_difficulty = PoolDifficulty::default();
    pool_difficulty
        .expect_calculate_target_clamped()
        .returning(|_| CompactTarget::from_consensus(crate::shares::share_block::MAX_POOL_TARGET));
    mock_validator
        .expect_pool_difficulty()
        .return_const(pool_difficulty);

    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, _block_fetcher_rx) = block_fetcher::create_block_fetcher_channel();
    let (validation_tx, mut validation_rx) = validation_worker::create_validation_channel();
    let (relay_tx, mut relay_rx) = mpsc::channel(8);
    let mut receiver = BlockReceiver::new(
        event_rx,
        Arc::new(mock_validator),
        mock_store,
        block_fetcher_handle,
        validation_tx,
    )
    .with_relay(relay_tx);

    let mut child_block = TestShareBlockBuilder::new()
        .prev_share_blockhash(parent_hash.to_string())
        .nonce(0xe9695791)
        .build();
    child_block.header.bits =
        CompactTarget::from_consensus(crate::shares::share_block::MAX_POOL_TARGET);

    let result = receiver.process_share_block(child_block).await;
    assert!(result.is_ok(), "Expected Ok, got: {}", result.unwrap_err());
    drop(receiver);

    assert!(
        relay_rx.recv().await.is_none(),
        "a node that is not current must not relay"
    );
    assert!(validation_rx.try_recv().is_ok());
}

/// A stored share carries a weak share whose parent this node has no header
/// of, as when the parent was found `Invalid` and header sync never served
/// it: the parent is asked of any peer by hash, and the carrier still goes to
/// validation.
#[tokio::test]
async fn test_a_stored_share_asks_for_the_missing_parent_of_a_weak_share_it_carries() {
    let parent_hash = BlockHash::from_byte_array([0x88; 32]);
    let weak_parent_hash = BlockHash::from_byte_array([0x99; 32]);
    let parent_header = TestShareBlockBuilder::new()
        .nonce(0xe9695790)
        .build()
        .header;
    let parent_header_clone = parent_header.clone();

    let mut mock_store = ChainStoreHandle::default();
    mock_store
        .expect_get_candidate_tip_height()
        .returning(|| Ok(Some(0)));
    mock_store
        .expect_all_block_and_uncle_data_available()
        .with(
            mockall::predicate::eq(vec![parent_hash]),
            mockall::predicate::always(),
        )
        .returning(|_, _| Ok(true));
    mock_store
        .expect_all_block_and_uncle_data_available()
        .with(
            mockall::predicate::eq(vec![weak_parent_hash]),
            mockall::predicate::always(),
        )
        .times(1)
        .returning(|_, _| Err(StoreError::NotFound("not found".to_string())));
    mock_store
        .expect_get_block_metadata()
        .returning(move |hash| {
            if hash == &parent_hash {
                Ok(BlockMetadata {
                    expected_height: Some(0),
                    chain_work: bitcoin::Work::from_be_bytes([0u8; 32]),
                    status: Status::BlockValid,
                    chain: ChainMembership::Confirmed,
                })
            } else {
                Err(StoreError::NotFound("not found".to_string()))
            }
        });
    mock_store
        .expect_get_asert_parent()
        .with(mockall::predicate::eq(parent_hash))
        .returning(move |_| {
            Ok(AsertParent::from_header(
                &parent_header_clone,
                0,
                parent_header_clone.time,
            ))
        });
    mock_store
        .expect_add_share_block_and_organise_header()
        .returning(|_| Ok(None));
    mock_store
        .expect_get_share_header()
        .returning(|_| Ok(TestShareBlockBuilder::new().build().header));

    let mut mock_validator = MockDefaultShareValidator::default();
    mock_validator.expect_bch_header_rules().return_const(None);
    mock_validator
        .expect_validate_uncles()
        .returning(|_, _| Ok(()));
    mock_validator
        .expect_validate_share_version()
        .returning(|_, _| Ok(()));
    mock_validator
        .expect_validate_header_timestamp()
        .returning(|_, _| Ok(()));
    let mut pool_difficulty = PoolDifficulty::default();
    pool_difficulty
        .expect_calculate_target_clamped()
        .returning(|_| CompactTarget::from_consensus(crate::shares::share_block::MAX_POOL_TARGET));
    mock_validator
        .expect_pool_difficulty()
        .return_const(pool_difficulty);

    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, mut block_fetcher_rx) =
        block_fetcher::create_block_fetcher_channel();
    let (validation_tx, mut validation_rx) = validation_worker::create_validation_channel();
    let mut receiver = BlockReceiver::new(
        event_rx,
        Arc::new(mock_validator),
        mock_store,
        block_fetcher_handle,
        validation_tx,
    );

    let mut carrier = TestShareBlockBuilder::new()
        .prev_share_blockhash(parent_hash.to_string())
        .nonce(0xe9695791)
        .weak_shares(vec![
            test_weak_share_on(weak_parent_hash, 1),
            test_weak_share_on(weak_parent_hash, 2),
        ])
        .build();
    carrier.header.bits =
        CompactTarget::from_consensus(crate::shares::share_block::MAX_POOL_TARGET);
    let carrier_hash = carrier.block_hash();

    let result = receiver.process_share_block(carrier).await;
    assert!(result.is_ok(), "Expected Ok, got: {}", result.unwrap_err());

    match block_fetcher_rx.try_recv().unwrap() {
        BlockFetcherEvent::BlockRequestCompleted(hash) => assert_eq!(hash, carrier_hash),
        other => panic!("Expected BlockRequestCompleted, got: {other}"),
    }
    match block_fetcher_rx.try_recv().unwrap() {
        BlockFetcherEvent::FetchFromAnyPeer(hashes) => assert_eq!(hashes, vec![weak_parent_hash]),
        other => panic!("Expected FetchFromAnyPeer, got: {other}"),
    }
    match validation_rx.try_recv().unwrap() {
        ValidationEvent::ValidateBlockHash(hash) => assert_eq!(hash, carrier_hash),
        ValidationEvent::ValidateShareBlock(_) => {
            panic!("Expected ValidateBlockHash, got ValidateShareBlock")
        }
    }
}
