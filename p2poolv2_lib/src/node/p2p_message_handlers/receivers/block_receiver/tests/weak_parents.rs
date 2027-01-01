//! What the receiver does to store the shares that the weak shares of a
//! stored share were mined on.

use super::*;
use crate::node::request_response_handler::block_fetcher::PARKED_RETRY_INTERVAL;
use crate::shares::share_block::MAX_POOL_TARGET;
use std::sync::Mutex;

/// A stored share carries a weak share mined on a side branch this node never
/// saw. The branch's last share arrives before its own parent, is kept, and
/// both are stored, the parent first, once that parent arrives too.
#[tokio::test]
async fn test_a_weak_parent_with_an_unknown_parent_is_stored_after_it() {
    let root_hash = BlockHash::from_byte_array([0xcc; 32]);
    let root_header = TestShareBlockBuilder::new().build().header;
    let mut fork_share = TestShareBlockBuilder::new()
        .prev_share_blockhash(root_hash.to_string())
        .nonce(1)
        .build();
    fork_share.header.bits = CompactTarget::from_consensus(MAX_POOL_TARGET);
    let fork_hash = fork_share.block_hash();
    let mut weak_parent = TestShareBlockBuilder::new()
        .prev_share_blockhash(fork_hash.to_string())
        .nonce(2)
        .build();
    weak_parent.header.bits = CompactTarget::from_consensus(MAX_POOL_TARGET);
    let weak_parent_hash = weak_parent.block_hash();
    let mut carrier = TestShareBlockBuilder::new()
        .prev_share_blockhash(root_hash.to_string())
        .nonce(3)
        .weak_shares(vec![test_weak_share_on(weak_parent_hash, 1)])
        .build();
    carrier.header.bits = CompactTarget::from_consensus(MAX_POOL_TARGET);
    let carrier_hash = carrier.block_hash();

    let stored = Arc::new(Mutex::new(vec![root_hash]));
    let mut mock_store = ChainStoreHandle::default();
    mock_store
        .expect_get_candidate_tip_height()
        .returning(|| Ok(Some(0)));
    mock_store
        .expect_get_block_metadata()
        .returning(|_| Err(StoreError::NotFound("not found".to_string())));
    let bodies = Arc::clone(&stored);
    mock_store
        .expect_all_block_and_uncle_data_available()
        .returning(move |hashes, _| {
            let bodies = bodies.lock().unwrap();
            if hashes.iter().all(|hash| bodies.contains(hash)) {
                Ok(true)
            } else {
                Err(StoreError::NotFound("not found".to_string()))
            }
        });
    mock_store
        .expect_get_asert_parent()
        .returning(move |_| Ok(AsertParent::from_header(&root_header, 0, root_header.time)));
    mock_store
        .expect_get_share_header()
        .returning(|_| Ok(TestShareBlockBuilder::new().build().header));
    let store = Arc::clone(&stored);
    mock_store
        .expect_add_share_block_and_organise_header()
        .returning(move |share_block| {
            store.lock().unwrap().push(share_block.block_hash());
            Ok(None)
        });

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
        .returning(|_| CompactTarget::from_consensus(MAX_POOL_TARGET));
    mock_validator
        .expect_pool_difficulty()
        .return_const(pool_difficulty);

    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, mut block_fetcher_rx) =
        block_fetcher::create_block_fetcher_channel();
    let (validation_tx, _validation_rx) = validation_worker::create_validation_channel();
    let mut receiver = BlockReceiver::new(
        event_rx,
        Arc::new(mock_validator),
        mock_store,
        block_fetcher_handle,
        validation_tx,
    );

    receiver.process_share_block(carrier).await.unwrap();
    assert!(matches!(
        block_fetcher_rx.try_recv(),
        Ok(BlockFetcherEvent::BlockRequestCompleted(hash)) if hash == carrier_hash
    ));
    assert!(matches!(
        block_fetcher_rx.try_recv(),
        Ok(BlockFetcherEvent::FetchFromAnyPeer(hashes)) if hashes == [weak_parent_hash]
    ));

    receiver.process_share_block(weak_parent).await.unwrap();
    assert!(matches!(
        block_fetcher_rx.try_recv(),
        Ok(BlockFetcherEvent::BlockRequestCompleted(hash)) if hash == weak_parent_hash
    ));
    assert!(
        matches!(
            block_fetcher_rx.try_recv(),
            Ok(BlockFetcherEvent::FetchFromAnyPeer(hashes)) if hashes == [fork_hash]
        ),
        "the parent the weak share's parent waits for is asked for"
    );

    receiver.process_share_block(fork_share).await.unwrap();
    assert_eq!(receiver.pending_count(), 0);
    assert_eq!(
        *stored.lock().unwrap(),
        [root_hash, carrier_hash, fork_hash, weak_parent_hash]
    );
}

/// A side branch longer than the buffer holds is stored in rounds. Its top is
/// evicted while the walk goes down, its bottom is stored, and the next check
/// that lacks the top has it asked for again.
#[tokio::test]
async fn test_a_branch_longer_than_the_buffer_is_stored_in_rounds() {
    let root_hash = BlockHash::from_byte_array([0xcc; 32]);
    let root_header = TestShareBlockBuilder::new().build().header;
    let mut bottom = TestShareBlockBuilder::new()
        .prev_share_blockhash(root_hash.to_string())
        .nonce(1)
        .build();
    bottom.header.bits = CompactTarget::from_consensus(MAX_POOL_TARGET);
    let bottom_hash = bottom.block_hash();
    let mut middle = TestShareBlockBuilder::new()
        .prev_share_blockhash(bottom_hash.to_string())
        .nonce(2)
        .build();
    middle.header.bits = CompactTarget::from_consensus(MAX_POOL_TARGET);
    let middle_hash = middle.block_hash();
    let mut top = TestShareBlockBuilder::new()
        .prev_share_blockhash(middle_hash.to_string())
        .nonce(3)
        .build();
    top.header.bits = CompactTarget::from_consensus(MAX_POOL_TARGET);
    let top_hash = top.block_hash();
    let start = Instant::now();

    let stored = Arc::new(Mutex::new(vec![root_hash]));
    let mut mock_store = ChainStoreHandle::default();
    mock_store
        .expect_get_candidate_tip_height()
        .returning(|| Ok(Some(0)));
    mock_store
        .expect_get_block_metadata()
        .returning(|_| Err(StoreError::NotFound("not found".to_string())));
    let bodies = Arc::clone(&stored);
    mock_store
        .expect_all_block_and_uncle_data_available()
        .returning(move |hashes, _| {
            let bodies = bodies.lock().unwrap();
            if hashes.iter().all(|hash| bodies.contains(hash)) {
                Ok(true)
            } else {
                Err(StoreError::NotFound("not found".to_string()))
            }
        });
    mock_store
        .expect_get_asert_parent()
        .returning(move |_| Ok(AsertParent::from_header(&root_header, 0, root_header.time)));
    mock_store
        .expect_get_share_header()
        .returning(|_| Ok(TestShareBlockBuilder::new().build().header));
    let store = Arc::clone(&stored);
    mock_store
        .expect_add_share_block_and_organise_header()
        .returning(move |share_block| {
            store.lock().unwrap().push(share_block.block_hash());
            Ok(None)
        });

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
        .returning(|_| CompactTarget::from_consensus(MAX_POOL_TARGET));
    mock_validator
        .expect_pool_difficulty()
        .return_const(pool_difficulty);

    let (_, event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, mut block_fetcher_rx) =
        block_fetcher::create_block_fetcher_channel();
    let (validation_tx, _validation_rx) = validation_worker::create_validation_channel();
    let mut receiver = BlockReceiver::new(
        event_rx,
        Arc::new(mock_validator),
        mock_store,
        block_fetcher_handle,
        validation_tx,
    )
    .with_pending_limits(PendingLimits {
        max_blocks: 1,
        ..PendingLimits::default()
    });
    receiver.needed_shares.record(top_hash, start);

    receiver
        .process_share_block_at(top.clone(), start)
        .await
        .unwrap();
    receiver
        .process_share_block_at(middle, start)
        .await
        .unwrap();
    receiver
        .process_share_block_at(bottom, start)
        .await
        .unwrap();
    assert_eq!(
        *stored.lock().unwrap(),
        [root_hash, bottom_hash, middle_hash]
    );
    assert!(matches!(
        block_fetcher_rx.try_recv(),
        Ok(BlockFetcherEvent::BlockRequestCompleted(hash)) if hash == top_hash
    ));
    assert!(matches!(
        block_fetcher_rx.try_recv(),
        Ok(BlockFetcherEvent::FetchFromAnyPeer(hashes)) if hashes == [middle_hash]
    ));
    assert!(matches!(
        block_fetcher_rx.try_recv(),
        Ok(BlockFetcherEvent::BlockRequestCompleted(hash)) if hash == middle_hash
    ));
    assert!(matches!(
        block_fetcher_rx.try_recv(),
        Ok(BlockFetcherEvent::FetchFromAnyPeer(hashes)) if hashes == [bottom_hash]
    ));
    assert!(matches!(
        block_fetcher_rx.try_recv(),
        Ok(BlockFetcherEvent::BlockRequestCompleted(hash)) if hash == bottom_hash
    ));

    let next_round = start + PARKED_RETRY_INTERVAL;
    receiver
        .request_missing_shares(&[top_hash], next_round)
        .await;
    assert!(matches!(
        block_fetcher_rx.try_recv(),
        Ok(BlockFetcherEvent::FetchFromAnyPeer(hashes)) if hashes == [top_hash]
    ));

    receiver
        .process_share_block_at(top, next_round)
        .await
        .unwrap();
    assert_eq!(
        *stored.lock().unwrap(),
        [root_hash, bottom_hash, middle_hash, top_hash]
    );
}

/// The payouts of a weak share are rebuilt from the bodies of the shares it is
/// mined on, so a waiting parent asks for the bodies of its own parent and
/// uncle, though header sync brought their headers.
#[tokio::test]
async fn test_a_weak_parent_asks_for_the_parent_and_uncle_it_has_only_headers_of() {
    let fork_hash = BlockHash::from_byte_array([0x96; 32]);
    let uncle_hash = BlockHash::from_byte_array([0x97; 32]);
    let weak_parent = TestShareBlockBuilder::new()
        .prev_share_blockhash(fork_hash.to_string())
        .uncles(vec![uncle_hash])
        .build();
    let weak_parent_hash = weak_parent.block_hash();
    let now = Instant::now();

    let mut mock_store = ChainStoreHandle::default();
    mock_store
        .expect_get_candidate_tip_height()
        .returning(|| Ok(Some(0)));
    mock_store.expect_get_block_metadata().returning(|_| {
        Ok(BlockMetadata {
            expected_height: Some(1),
            chain_work: bitcoin::Work::from_be_bytes([0u8; 32]),
            status: Status::HeaderValid,
            chain: ChainMembership::None,
        })
    });
    mock_store
        .expect_get_missing_blockhashes()
        .returning(|_| Vec::new());
    mock_store
        .expect_all_block_and_uncle_data_available()
        .returning(|_, _| Ok(false));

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
    receiver.needed_shares.record(weak_parent_hash, now);

    receiver
        .process_share_block_at(weak_parent, now)
        .await
        .unwrap();

    assert!(receiver.pending.contains_key(&weak_parent_hash));
    assert!(matches!(
        block_fetcher_rx.try_recv(),
        Ok(BlockFetcherEvent::BlockRequestCompleted(hash)) if hash == weak_parent_hash
    ));
    assert!(matches!(
        block_fetcher_rx.try_recv(),
        Ok(BlockFetcherEvent::FetchFromAnyPeer(hashes)) if hashes == [fork_hash, uncle_hash]
    ));
}

/// A stored share asks for the body of a weak share's parent this node knows
/// by its header only, unless it is below the prune height, where the store
/// needs no body.
#[tokio::test]
async fn test_a_stored_share_asks_for_a_weak_parent_it_has_only_the_header_of() {
    let weak_parent_hash = BlockHash::from_byte_array([0x96; 32]);
    let pruned_parent_hash = BlockHash::from_byte_array([0x97; 32]);
    let prune_height = 10;

    let mut mock_store = ChainStoreHandle::default();
    mock_store
        .expect_get_candidate_tip_height()
        .returning(move || Ok(Some(PRUNE_DEPTH as u32 + prune_height)));
    mock_store
        .expect_get_missing_blockhashes()
        .returning(|_| Vec::new());
    mock_store
        .expect_all_block_and_uncle_data_available()
        .with(
            mockall::predicate::eq(vec![weak_parent_hash]),
            mockall::predicate::eq(prune_height),
        )
        .returning(|_, _| Ok(false));
    mock_store
        .expect_all_block_and_uncle_data_available()
        .with(
            mockall::predicate::eq(vec![pruned_parent_hash]),
            mockall::predicate::eq(prune_height),
        )
        .returning(|_, _| Ok(true));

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

    receiver
        .request_missing_weak_parents(
            &BlockHash::from_byte_array([0x98; 32]),
            &[weak_parent_hash, pruned_parent_hash],
            Instant::now(),
        )
        .await;

    assert!(matches!(
        block_fetcher_rx.try_recv(),
        Ok(BlockFetcherEvent::FetchFromAnyPeer(hashes)) if hashes == [weak_parent_hash]
    ));
    assert!(receiver.needed_shares.contains(&weak_parent_hash));
}

/// Two shares a check lacks wait in the buffer for the same share: that one is
/// asked for, once, and not they.
#[tokio::test]
async fn test_missing_shares_that_wait_in_the_buffer_are_asked_for_by_what_they_lack() {
    let fork_hash = BlockHash::from_byte_array([0x96; 32]);
    let first_waiting = TestShareBlockBuilder::new()
        .prev_share_blockhash(fork_hash.to_string())
        .nonce(1)
        .build();
    let first_hash = first_waiting.block_hash();
    let second_waiting = TestShareBlockBuilder::new()
        .prev_share_blockhash(fork_hash.to_string())
        .nonce(2)
        .build();
    let second_hash = second_waiting.block_hash();
    let now = Instant::now();

    let mut mock_store = ChainStoreHandle::default();
    mock_store
        .expect_get_candidate_tip_height()
        .returning(|| Ok(Some(0)));
    mock_store
        .expect_all_block_and_uncle_data_available()
        .returning(|_, _| Ok(false));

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
    receiver.add_to_pending(first_hash, first_waiting, now);
    receiver.add_to_pending(second_hash, second_waiting, now);

    receiver
        .request_missing_shares(&[first_hash, second_hash], now)
        .await;

    assert!(matches!(
        block_fetcher_rx.try_recv(),
        Ok(BlockFetcherEvent::FetchFromAnyPeer(hashes)) if hashes == [fork_hash]
    ));
    assert!(block_fetcher_rx.try_recv().is_err());
}

/// A share that checks go on lacking is asked for again a retry interval later,
/// and not before. A report that comes sooner does not even read the store.
#[tokio::test]
async fn test_a_share_still_missing_is_asked_for_again_at_the_interval() {
    let missing_hash = BlockHash::from_byte_array([0x96; 32]);

    let mut mock_store = ChainStoreHandle::default();
    mock_store
        .expect_get_candidate_tip_height()
        .returning(|| Ok(Some(0)));
    mock_store
        .expect_all_block_and_uncle_data_available()
        .times(2)
        .returning(|_, _| Err(StoreError::NotFound("not found".to_string())));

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
    let start = Instant::now();

    receiver
        .request_missing_shares(&[missing_hash], start)
        .await;
    assert!(matches!(
        block_fetcher_rx.try_recv(),
        Ok(BlockFetcherEvent::FetchFromAnyPeer(hashes)) if hashes == [missing_hash]
    ));

    let last_early = start + PARKED_RETRY_INTERVAL - Duration::from_nanos(1);
    receiver
        .request_missing_shares(&[missing_hash], last_early)
        .await;
    assert!(block_fetcher_rx.try_recv().is_err());

    receiver
        .request_missing_shares(&[missing_hash], start + PARKED_RETRY_INTERVAL)
        .await;
    assert!(matches!(
        block_fetcher_rx.try_recv(),
        Ok(BlockFetcherEvent::FetchFromAnyPeer(hashes)) if hashes == [missing_hash]
    ));
}

/// A share stored since the check that lacked it is not asked for.
#[tokio::test]
async fn test_a_reported_share_that_is_stored_by_now_is_not_asked_for() {
    let mut mock_store = ChainStoreHandle::default();
    mock_store
        .expect_get_candidate_tip_height()
        .returning(|| Ok(Some(0)));
    mock_store
        .expect_all_block_and_uncle_data_available()
        .times(1)
        .returning(|_, _| Ok(true));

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

    receiver
        .request_missing_shares(&[BlockHash::from_byte_array([0x96; 32])], Instant::now())
        .await;

    assert!(block_fetcher_rx.try_recv().is_err());
}

/// A report can name more shares than may be asked for in one interval. No more
/// of them are looked up than that: the next report brings the others.
#[tokio::test]
async fn test_no_more_reported_shares_are_looked_up_than_may_be_asked_for() {
    let missing: Vec<BlockHash> = (0..=MAX_NEEDED_SHARES)
        .map(|number| BlockHash::hash(&number.to_le_bytes()))
        .collect();

    let mut mock_store = ChainStoreHandle::default();
    mock_store
        .expect_get_candidate_tip_height()
        .returning(|| Ok(Some(0)));
    mock_store
        .expect_all_block_and_uncle_data_available()
        .times(MAX_NEEDED_SHARES)
        .returning(|_, _| Err(StoreError::NotFound("not found".to_string())));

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

    receiver
        .request_missing_shares(&missing, Instant::now())
        .await;

    assert!(matches!(
        block_fetcher_rx.try_recv(),
        Ok(BlockFetcherEvent::FetchFromAnyPeer(hashes)) if hashes == missing[..MAX_NEEDED_SHARES]
    ));
}

/// What a worker reports reaches the receiver's loop, which asks for it. A
/// report naming no share sends nothing.
#[tokio::test]
async fn test_run_asks_for_the_shares_a_worker_reports_missing() {
    let missing_hash = BlockHash::from_byte_array([0x95; 32]);

    let mut mock_store = ChainStoreHandle::default();
    mock_store
        .expect_get_candidate_tip_height()
        .returning(|| Ok(Some(0)));
    mock_store
        .expect_all_block_and_uncle_data_available()
        .returning(|_, _| Err(StoreError::NotFound("not found".to_string())));

    let (event_tx, mut event_rx) = create_block_receiver_channel();
    let (block_fetcher_handle, mut block_fetcher_rx) =
        block_fetcher::create_block_fetcher_channel();
    let (validation_tx, _validation_rx) = validation_worker::create_validation_channel();

    report_missing_shares(Some(&event_tx), Vec::new());
    assert!(event_rx.try_recv().is_err());
    report_missing_shares(Some(&event_tx), vec![missing_hash]);
    drop(event_tx);
    BlockReceiver::new(
        event_rx,
        Arc::new(MockDefaultShareValidator::default()),
        mock_store,
        block_fetcher_handle,
        validation_tx,
    )
    .run()
    .await;

    assert!(matches!(
        block_fetcher_rx.try_recv(),
        Ok(BlockFetcherEvent::FetchFromAnyPeer(hashes)) if hashes == [missing_hash]
    ));
}
