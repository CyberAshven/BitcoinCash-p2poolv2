// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use crate::node::messages::Message;
use crate::shares::chain::chain_store_handle::MockChainStoreHandle;
use crate::shares::validation::{MockDefaultShareValidator, ValidationError};
use crate::shares::weak::WEAK_DEPTH;
use crate::store::block_tx_metadata::{BlockMetadata, ChainMembership, Status};
use crate::test_utils::{setup_test_chain_store_handle, test_weak_share_on};
use bitcoin::hashes::Hash;
use libp2p::PeerId;
use std::sync::atomic::{AtomicUsize, Ordering};

#[tokio::test]
async fn a_weak_share_breaking_a_rule_is_counted_as_invalid() {
    let (pool_store, _temp_dir) = setup_test_chain_store_handle(true).await;
    let (pool, _relay_rx) = WeakPool::new(pool_store);
    let mut validator = MockDefaultShareValidator::new();
    validator
        .expect_validate_weak_share()
        .returning(|_, _, _, _| Err(ValidationError::consensus("misses its weak target")));
    let mut chain_store_handle = MockChainStoreHandle::new();
    chain_store_handle
        .expect_get_block_metadata()
        .returning(|_| {
            Ok(BlockMetadata {
                expected_height: Some(5),
                chain_work: bitcoin::Work::from_be_bytes([0u8; 32]),
                status: Status::BlockValid,
                chain: ChainMembership::Confirmed,
            })
        });
    chain_store_handle
        .expect_get_tip_height()
        .returning(|| Ok(Some(5)));
    let (_events_tx, events_rx) = mpsc::channel(1);
    let (swarm_tx, mut swarm_rx) = mpsc::channel::<SwarmSend<()>>(1);
    let (_fetch_tx, fetch_rx) = mpsc::channel(1);
    let mut worker = WeakShareWorker::new(
        events_rx,
        fetch_rx,
        pool.clone(),
        chain_store_handle,
        Arc::new(validator),
        Arc::new(RwLock::new(PplnsWindow::default())),
        swarm_tx,
    );

    let peer = PeerId::random();
    worker
        .handle(WeakShareEvent {
            weak_share: test_weak_share_on(BlockHash::from_byte_array([1; 32]), 1),
            source: WeakShareSource::Peer(peer),
        })
        .await;

    let stats = pool.stats();
    assert_eq!(stats.counts.refused.invalid, 1);
    assert_eq!(stats.counts.refused.unchecked, 0);
    assert_eq!(stats.pooled, 0);
    assert!(
        matches!(swarm_rx.try_recv(), Ok(SwarmSend::Disconnect(dropped)) if dropped == peer),
        "the peer that sent an invalid weak share is disconnected"
    );
}

#[tokio::test]
async fn a_weak_share_that_cannot_be_checked_is_counted_as_unchecked() {
    let (pool_store, _temp_dir) = setup_test_chain_store_handle(true).await;
    let (pool, _relay_rx) = WeakPool::new(pool_store);
    let mut validator = MockDefaultShareValidator::new();
    validator
        .expect_validate_weak_share()
        .returning(|_, _, _, _| Err(ValidationError::store_access("read failed")));
    let mut chain_store_handle = MockChainStoreHandle::new();
    chain_store_handle
        .expect_get_block_metadata()
        .returning(|_| {
            Ok(BlockMetadata {
                expected_height: Some(5),
                chain_work: bitcoin::Work::from_be_bytes([0u8; 32]),
                status: Status::BlockValid,
                chain: ChainMembership::Confirmed,
            })
        });
    chain_store_handle
        .expect_get_tip_height()
        .returning(|| Ok(Some(5)));
    let (_events_tx, events_rx) = mpsc::channel(1);
    let (swarm_tx, _swarm_rx) = mpsc::channel::<SwarmSend<()>>(1);
    let (_fetch_tx, fetch_rx) = mpsc::channel(1);
    let mut worker = WeakShareWorker::new(
        events_rx,
        fetch_rx,
        pool.clone(),
        chain_store_handle,
        Arc::new(validator),
        Arc::new(RwLock::new(PplnsWindow::default())),
        swarm_tx,
    );

    worker
        .handle(WeakShareEvent {
            weak_share: test_weak_share_on(BlockHash::from_byte_array([1; 32]), 1),
            source: WeakShareSource::Peer(PeerId::random()),
        })
        .await;

    let stats = pool.stats();
    assert_eq!(stats.counts.refused.unchecked, 1);
    assert_eq!(stats.counts.refused.invalid, 0);
    assert_eq!(stats.pooled, 0);
}

#[tokio::test]
async fn a_weak_share_this_nodes_miner_found_is_counted_as_found() {
    let (pool_store, _temp_dir) = setup_test_chain_store_handle(true).await;
    let (pool, _relay_rx) = WeakPool::new(pool_store);
    let mut validator = MockDefaultShareValidator::new();
    validator
        .expect_validate_weak_share()
        .returning(|_, _, _, _| Ok(()));
    let mut chain_store_handle = MockChainStoreHandle::new();
    chain_store_handle
        .expect_get_block_metadata()
        .returning(|_| {
            Ok(BlockMetadata {
                expected_height: Some(5),
                chain_work: bitcoin::Work::from_be_bytes([0u8; 32]),
                status: Status::BlockValid,
                chain: ChainMembership::Confirmed,
            })
        });
    chain_store_handle
        .expect_get_tip_height()
        .returning(|| Ok(Some(5)));
    let (_events_tx, events_rx) = mpsc::channel(1);
    let (swarm_tx, _swarm_rx) = mpsc::channel::<SwarmSend<()>>(1);
    let (_fetch_tx, fetch_rx) = mpsc::channel(1);
    let mut worker = WeakShareWorker::new(
        events_rx,
        fetch_rx,
        pool.clone(),
        chain_store_handle,
        Arc::new(validator),
        Arc::new(RwLock::new(PplnsWindow::default())),
        swarm_tx,
    );

    worker
        .handle(WeakShareEvent {
            weak_share: test_weak_share_on(BlockHash::from_byte_array([1; 32]), 1),
            source: WeakShareSource::Local,
        })
        .await;

    let stats = pool.stats();
    assert_eq!(stats.counts.found, 1);
    assert_eq!(stats.counts.received, 0);
    assert_eq!(stats.pooled, 1);
}

#[tokio::test]
async fn a_weak_share_from_a_peer_is_counted_as_received() {
    let (pool_store, _temp_dir) = setup_test_chain_store_handle(true).await;
    let (pool, _relay_rx) = WeakPool::new(pool_store);
    let mut validator = MockDefaultShareValidator::new();
    validator
        .expect_validate_weak_share()
        .returning(|_, _, _, _| Ok(()));
    let mut chain_store_handle = MockChainStoreHandle::new();
    chain_store_handle
        .expect_get_block_metadata()
        .returning(|_| {
            Ok(BlockMetadata {
                expected_height: Some(5),
                chain_work: bitcoin::Work::from_be_bytes([0u8; 32]),
                status: Status::BlockValid,
                chain: ChainMembership::Confirmed,
            })
        });
    chain_store_handle
        .expect_get_tip_height()
        .returning(|| Ok(Some(5)));
    let (_events_tx, events_rx) = mpsc::channel(1);
    let (swarm_tx, _swarm_rx) = mpsc::channel::<SwarmSend<()>>(1);
    let (_fetch_tx, fetch_rx) = mpsc::channel(1);
    let mut worker = WeakShareWorker::new(
        events_rx,
        fetch_rx,
        pool.clone(),
        chain_store_handle,
        Arc::new(validator),
        Arc::new(RwLock::new(PplnsWindow::default())),
        swarm_tx,
    );

    worker
        .handle(WeakShareEvent {
            weak_share: test_weak_share_on(BlockHash::from_byte_array([1; 32]), 1),
            source: WeakShareSource::Peer(PeerId::random()),
        })
        .await;

    let stats = pool.stats();
    assert_eq!(stats.counts.received, 1);
    assert_eq!(stats.counts.found, 0);
    assert_eq!(stats.pooled, 1);
}

/// The parent is not stored, so the weak share is held unchecked and its
/// peer is asked for the parent's headers, as for a share block's parent.
#[tokio::test]
async fn a_weak_share_on_an_unknown_parent_is_held_and_its_peer_asked_for_the_parent() {
    let (pool_store, _temp_dir) = setup_test_chain_store_handle(true).await;
    let (pool, _relay_rx) = WeakPool::new(pool_store);
    let mut validator = MockDefaultShareValidator::new();
    validator.expect_validate_weak_share().never();
    let parent = BlockHash::from_byte_array([1; 32]);
    let mut chain_store_handle = MockChainStoreHandle::new();
    chain_store_handle
        .expect_get_block_metadata()
        .returning(|hash| Err(StoreError::NotFound(hash.to_string())));
    chain_store_handle.expect_clone().returning(|| {
        let mut clone = MockChainStoreHandle::new();
        clone.expect_is_current().returning(|| true);
        clone
            .expect_get_missing_blockhashes()
            .returning(|hashes| hashes.to_vec());
        clone
            .expect_build_locator()
            .returning(|_| Ok(vec![BlockHash::all_zeros()]));
        clone
    });
    let (_events_tx, events_rx) = mpsc::channel(1);
    let (swarm_tx, mut swarm_rx) = mpsc::channel::<SwarmSend<()>>(4);
    let (_fetch_tx, fetch_rx) = mpsc::channel(1);
    let mut worker = WeakShareWorker::new(
        events_rx,
        fetch_rx,
        pool.clone(),
        chain_store_handle,
        Arc::new(validator),
        Arc::new(RwLock::new(PplnsWindow::default())),
        swarm_tx,
    );
    let peer = PeerId::random();

    worker
        .handle(WeakShareEvent {
            weak_share: test_weak_share_on(parent, 1),
            source: WeakShareSource::Peer(peer),
        })
        .await;

    assert_eq!(pool.held_len(), 1);
    assert_eq!(pool.len(), 0);
    match swarm_rx.try_recv() {
        Ok(SwarmSend::Request(asked, Message::GetShareHeaders(_))) => assert_eq!(asked, peer),
        _ => panic!("expected a GetShareHeaders request to the weak share's peer"),
    }
}

/// A second weak share waiting for the same parent does not ask again.
#[tokio::test]
async fn a_second_weak_share_on_the_same_unknown_parent_does_not_ask_again() {
    let (pool_store, _temp_dir) = setup_test_chain_store_handle(true).await;
    let (pool, _relay_rx) = WeakPool::new(pool_store);
    let mut validator = MockDefaultShareValidator::new();
    validator.expect_validate_weak_share().never();
    let parent = BlockHash::from_byte_array([1; 32]);
    let mut chain_store_handle = MockChainStoreHandle::new();
    chain_store_handle
        .expect_get_block_metadata()
        .returning(|hash| Err(StoreError::NotFound(hash.to_string())));
    chain_store_handle.expect_clone().times(1).returning(|| {
        let mut clone = MockChainStoreHandle::new();
        clone.expect_is_current().returning(|| true);
        clone
            .expect_get_missing_blockhashes()
            .returning(|hashes| hashes.to_vec());
        clone
            .expect_build_locator()
            .returning(|_| Ok(vec![BlockHash::all_zeros()]));
        clone
    });
    let (_events_tx, events_rx) = mpsc::channel(1);
    let (swarm_tx, mut swarm_rx) = mpsc::channel::<SwarmSend<()>>(4);
    let (_fetch_tx, fetch_rx) = mpsc::channel(1);
    let mut worker = WeakShareWorker::new(
        events_rx,
        fetch_rx,
        pool.clone(),
        chain_store_handle,
        Arc::new(validator),
        Arc::new(RwLock::new(PplnsWindow::default())),
        swarm_tx,
    );
    let peer = PeerId::random();
    worker
        .handle(WeakShareEvent {
            weak_share: test_weak_share_on(parent, 1),
            source: WeakShareSource::Peer(peer),
        })
        .await;

    worker
        .handle(WeakShareEvent {
            weak_share: test_weak_share_on(parent, 2),
            source: WeakShareSource::Peer(peer),
        })
        .await;

    assert_eq!(pool.held_len(), 2);
    assert!(swarm_rx.try_recv().is_ok());
    assert!(swarm_rx.try_recv().is_err());
}

/// Weak shares on many unknown parents from one peer ask that peer for
/// headers once an interval: the request is the same whatever the parent.
/// After the release tick the peer can be asked again.
#[tokio::test]
async fn a_peer_is_asked_for_unknown_parents_once_an_interval() {
    let (pool_store, _temp_dir) = setup_test_chain_store_handle(true).await;
    let (pool, _relay_rx) = WeakPool::new(pool_store);
    let mut validator = MockDefaultShareValidator::new();
    validator.expect_validate_weak_share().never();
    let mut chain_store_handle = MockChainStoreHandle::new();
    chain_store_handle
        .expect_get_block_metadata()
        .returning(|hash| Err(StoreError::NotFound(hash.to_string())));
    chain_store_handle.expect_clone().times(2).returning(|| {
        let mut clone = MockChainStoreHandle::new();
        clone.expect_is_current().returning(|| true);
        clone
            .expect_get_missing_blockhashes()
            .returning(|hashes| hashes.to_vec());
        clone
            .expect_build_locator()
            .returning(|_| Ok(vec![BlockHash::all_zeros()]));
        clone
    });
    let (_events_tx, events_rx) = mpsc::channel(1);
    let (swarm_tx, mut swarm_rx) = mpsc::channel::<SwarmSend<()>>(8);
    let (_fetch_tx, fetch_rx) = mpsc::channel(1);
    let mut worker = WeakShareWorker::new(
        events_rx,
        fetch_rx,
        pool.clone(),
        chain_store_handle,
        Arc::new(validator),
        Arc::new(RwLock::new(PplnsWindow::default())),
        swarm_tx,
    );
    let peer = PeerId::random();
    for parent in 1..=3u8 {
        worker
            .handle(WeakShareEvent {
                weak_share: test_weak_share_on(
                    BlockHash::from_byte_array([parent; 32]),
                    u32::from(parent),
                ),
                source: WeakShareSource::Peer(peer),
            })
            .await;
    }

    assert_eq!(pool.held_len(), 3);
    assert!(matches!(
        swarm_rx.try_recv(),
        Ok(SwarmSend::Request(asked, Message::GetShareHeaders(_))) if asked == peer
    ));
    assert!(swarm_rx.try_recv().is_err());

    // What the release tick does first.
    worker.parents_asked.clear();
    worker
        .handle(WeakShareEvent {
            weak_share: test_weak_share_on(BlockHash::from_byte_array([4; 32]), 4),
            source: WeakShareSource::Peer(peer),
        })
        .await;

    assert!(matches!(
        swarm_rx.try_recv(),
        Ok(SwarmSend::Request(asked, Message::GetShareHeaders(_))) if asked == peer
    ));
    assert!(swarm_rx.try_recv().is_err());
}

/// Held while its parent is unknown, then checked and pooled as new once the
/// parent is stored at a height a share on the tip can still carry it from.
#[tokio::test]
async fn a_held_weak_share_is_checked_and_pooled_once_its_parent_arrives() {
    let (pool_store, _temp_dir) = setup_test_chain_store_handle(true).await;
    let (pool, mut relay_rx) = WeakPool::new(pool_store);
    let mut validator = MockDefaultShareValidator::new();
    validator
        .expect_validate_weak_share()
        .times(1)
        .returning(|_, _, _, _| Ok(()));
    let parent = BlockHash::from_byte_array([1; 32]);
    let mut chain_store_handle = MockChainStoreHandle::new();
    chain_store_handle
        .expect_get_block_metadata()
        .returning(|hash| Err(StoreError::NotFound(hash.to_string())));
    chain_store_handle
        .expect_get_block_metadata_batch()
        .returning(move |_| {
            Ok(vec![(
                parent,
                BlockMetadata {
                    expected_height: Some(10),
                    chain_work: bitcoin::Work::from_be_bytes([0u8; 32]),
                    status: Status::BlockValid,
                    chain: ChainMembership::Confirmed,
                },
            )])
        });
    chain_store_handle
        .expect_get_tip_height()
        .returning(|| Ok(Some(10)));
    let (_events_tx, events_rx) = mpsc::channel(1);
    let (swarm_tx, _swarm_rx) = mpsc::channel::<SwarmSend<()>>(4);
    let (_fetch_tx, fetch_rx) = mpsc::channel(1);
    let mut worker = WeakShareWorker::new(
        events_rx,
        fetch_rx,
        pool.clone(),
        chain_store_handle,
        Arc::new(validator),
        Arc::new(RwLock::new(PplnsWindow::default())),
        swarm_tx,
    );
    worker
        .handle(WeakShareEvent {
            weak_share: test_weak_share_on(parent, 1),
            source: WeakShareSource::Local,
        })
        .await;
    assert_eq!(pool.held_len(), 1);

    worker.release_held();

    let stats = pool.stats();
    assert_eq!(stats.held, 0);
    assert_eq!(stats.pooled, 1);
    assert_eq!(stats.counts.found, 1);
    assert_eq!(
        relay_rx.try_recv().unwrap().weak_share,
        test_weak_share_on(parent, 1)
    );
}

/// The parent arrives at height 3 while the confirmed tip is `WEAK_DEPTH`
/// above it: no share on the tip may carry a weak share mined on it, so it
/// is dropped unchecked.
#[tokio::test]
async fn a_held_weak_share_whose_parent_arrives_too_deep_is_dropped_unchecked() {
    let (pool_store, _temp_dir) = setup_test_chain_store_handle(true).await;
    let (pool, _relay_rx) = WeakPool::new(pool_store);
    let mut validator = MockDefaultShareValidator::new();
    validator.expect_validate_weak_share().never();
    let parent = BlockHash::from_byte_array([1; 32]);
    let mut chain_store_handle = MockChainStoreHandle::new();
    chain_store_handle
        .expect_get_block_metadata()
        .returning(|hash| Err(StoreError::NotFound(hash.to_string())));
    chain_store_handle
        .expect_get_block_metadata_batch()
        .returning(move |_| {
            Ok(vec![(
                parent,
                BlockMetadata {
                    expected_height: Some(3),
                    chain_work: bitcoin::Work::from_be_bytes([0u8; 32]),
                    status: Status::BlockValid,
                    chain: ChainMembership::Confirmed,
                },
            )])
        });
    chain_store_handle
        .expect_get_tip_height()
        .returning(|| Ok(Some(3 + WEAK_DEPTH)));
    let (_events_tx, events_rx) = mpsc::channel(1);
    let (swarm_tx, _swarm_rx) = mpsc::channel::<SwarmSend<()>>(4);
    let (_fetch_tx, fetch_rx) = mpsc::channel(1);
    let mut worker = WeakShareWorker::new(
        events_rx,
        fetch_rx,
        pool.clone(),
        chain_store_handle,
        Arc::new(validator),
        Arc::new(RwLock::new(PplnsWindow::default())),
        swarm_tx,
    );
    worker
        .handle(WeakShareEvent {
            weak_share: test_weak_share_on(parent, 1),
            source: WeakShareSource::Local,
        })
        .await;

    worker.release_held();

    let stats = pool.stats();
    assert_eq!(stats.held, 0);
    assert_eq!(stats.pooled, 0);
    assert_eq!(stats.counts.refused.too_deep, 1);
}

/// A peer relays a copy of a weak share with its coinbase value altered,
/// which fails its checks, before the real one: the real one is still
/// checked and pooled.
#[tokio::test]
async fn an_altered_copy_relayed_first_does_not_keep_the_real_weak_share_out() {
    let (pool_store, _temp_dir) = setup_test_chain_store_handle(true).await;
    let (pool, _relay_rx) = WeakPool::new(pool_store);
    let mut validator = MockDefaultShareValidator::new();
    validator
        .expect_validate_weak_share()
        .times(2)
        .returning(|weak_share, _, _, _| {
            if weak_share.coinbase_value == 2 {
                Err(ValidationError::consensus("does not pay its PPLNS window"))
            } else {
                Ok(())
            }
        });
    let mut chain_store_handle = MockChainStoreHandle::new();
    chain_store_handle
        .expect_get_block_metadata()
        .returning(|_| {
            Ok(BlockMetadata {
                expected_height: Some(5),
                chain_work: bitcoin::Work::from_be_bytes([0u8; 32]),
                status: Status::BlockValid,
                chain: ChainMembership::Confirmed,
            })
        });
    chain_store_handle
        .expect_get_tip_height()
        .returning(|| Ok(Some(5)));
    let (_events_tx, events_rx) = mpsc::channel(1);
    let (swarm_tx, _swarm_rx) = mpsc::channel::<SwarmSend<()>>(1);
    let (_fetch_tx, fetch_rx) = mpsc::channel(1);
    let mut worker = WeakShareWorker::new(
        events_rx,
        fetch_rx,
        pool.clone(),
        chain_store_handle,
        Arc::new(validator),
        Arc::new(RwLock::new(PplnsWindow::default())),
        swarm_tx,
    );
    let real = test_weak_share_on(BlockHash::from_byte_array([1; 32]), 1);
    let mut altered = real.clone();
    altered.coinbase_value = 2;
    worker
        .handle(WeakShareEvent {
            weak_share: altered,
            source: WeakShareSource::Peer(PeerId::random()),
        })
        .await;

    worker
        .handle(WeakShareEvent {
            weak_share: real.clone(),
            source: WeakShareSource::Peer(PeerId::random()),
        })
        .await;

    let stats = pool.stats();
    assert_eq!(stats.counts.refused.invalid, 1);
    assert_eq!(stats.counts.received, 1);
    assert_eq!(stats.pooled, 1);
}

/// The first check cannot finish (a `Recoverable` failure, as when the Bitcoin
/// Cash block it builds on is not known yet) at a confirmed tip of 10: the
/// weak share is held, waits while the tip stays at 10, and is checked again
/// and pooled once the tip is 11.
#[tokio::test]
async fn a_weak_share_that_cannot_be_checked_yet_is_checked_again_once_the_tip_moves() {
    let (pool_store, _temp_dir) = setup_test_chain_store_handle(true).await;
    let (pool, _relay_rx) = WeakPool::new(pool_store);
    let checks = Arc::new(AtomicUsize::new(0));
    let checks_seen = Arc::clone(&checks);
    let mut validator = MockDefaultShareValidator::new();
    validator
        .expect_validate_weak_share()
        .returning(move |_, _, _, _| {
            if checks_seen.fetch_add(1, Ordering::SeqCst) == 0 {
                Err(ValidationError::recoverable(
                    "Bitcoin Cash prev not known yet",
                ))
            } else {
                Ok(())
            }
        });
    let parent = BlockHash::from_byte_array([1; 32]);
    let tip_reads = Arc::new(AtomicUsize::new(0));
    let mut chain_store_handle = MockChainStoreHandle::new();
    chain_store_handle
        .expect_get_block_metadata()
        .returning(|_| {
            Ok(BlockMetadata {
                expected_height: Some(10),
                chain_work: bitcoin::Work::from_be_bytes([0u8; 32]),
                status: Status::BlockValid,
                chain: ChainMembership::Confirmed,
            })
        });
    chain_store_handle
        .expect_get_block_metadata_batch()
        .returning(move |_| {
            Ok(vec![(
                parent,
                BlockMetadata {
                    expected_height: Some(10),
                    chain_work: bitcoin::Work::from_be_bytes([0u8; 32]),
                    status: Status::BlockValid,
                    chain: ChainMembership::Confirmed,
                },
            )])
        });
    chain_store_handle
        .expect_get_tip_height()
        .returning(move || {
            let read = tip_reads.fetch_add(1, Ordering::SeqCst);
            Ok(Some(if read < 3 { 10 } else { 11 }))
        });
    let (_events_tx, events_rx) = mpsc::channel(1);
    let (swarm_tx, _swarm_rx) = mpsc::channel::<SwarmSend<()>>(1);
    let (_fetch_tx, fetch_rx) = mpsc::channel(1);
    let mut worker = WeakShareWorker::new(
        events_rx,
        fetch_rx,
        pool.clone(),
        chain_store_handle,
        Arc::new(validator),
        Arc::new(RwLock::new(PplnsWindow::default())),
        swarm_tx,
    );
    worker
        .handle(WeakShareEvent {
            weak_share: test_weak_share_on(parent, 1),
            source: WeakShareSource::Local,
        })
        .await;
    assert_eq!(pool.held_len(), 1);

    worker.release_held();
    let held_at_the_same_tip = pool.held_len();
    worker.release_held();

    assert_eq!(held_at_the_same_tip, 1);
    let stats = pool.stats();
    assert_eq!(stats.held, 0);
    assert_eq!(stats.pooled, 1);
    assert_eq!(checks.load(Ordering::SeqCst), 2);
}

/// A peer replays an old weak share on a parent at height 3 while the
/// confirmed tip is `WEAK_DEPTH` above it: no share on the tip may carry
/// it, so it is dropped before any of its checks, without a walk of the
/// window.
#[tokio::test]
async fn a_replayed_weak_share_too_deep_to_carry_is_dropped_before_its_checks() {
    let (pool_store, _temp_dir) = setup_test_chain_store_handle(true).await;
    let (pool, _relay_rx) = WeakPool::new(pool_store);
    let mut validator = MockDefaultShareValidator::new();
    validator.expect_validate_weak_share().never();
    let mut chain_store_handle = MockChainStoreHandle::new();
    chain_store_handle
        .expect_get_block_metadata()
        .returning(|_| {
            Ok(BlockMetadata {
                expected_height: Some(3),
                chain_work: bitcoin::Work::from_be_bytes([0u8; 32]),
                status: Status::BlockValid,
                chain: ChainMembership::Confirmed,
            })
        });
    chain_store_handle
        .expect_get_tip_height()
        .returning(|| Ok(Some(3 + WEAK_DEPTH)));
    let (_events_tx, events_rx) = mpsc::channel(1);
    let (swarm_tx, _swarm_rx) = mpsc::channel::<SwarmSend<()>>(1);
    let (_fetch_tx, fetch_rx) = mpsc::channel(1);
    let mut worker = WeakShareWorker::new(
        events_rx,
        fetch_rx,
        pool.clone(),
        chain_store_handle,
        Arc::new(validator),
        Arc::new(RwLock::new(PplnsWindow::default())),
        swarm_tx,
    );

    worker
        .handle(WeakShareEvent {
            weak_share: test_weak_share_on(BlockHash::from_byte_array([1; 32]), 1),
            source: WeakShareSource::Peer(PeerId::random()),
        })
        .await;

    let stats = pool.stats();
    assert_eq!(stats.counts.refused.too_deep, 1);
    assert_eq!(stats.pooled, 0);
    assert_eq!(stats.held, 0);
}

/// A peer relays two weak shares: one mined on a share this node holds as
/// `Invalid`, one on a valid share. The first is refused without its checks
/// and its peer stays connected; the second is checked and pooled.
#[tokio::test]
async fn a_weak_share_on_an_invalid_parent_is_refused_and_one_on_a_valid_parent_is_pooled() {
    let (pool_store, _temp_dir) = setup_test_chain_store_handle(true).await;
    let (pool, _relay_rx) = WeakPool::new(pool_store);
    let mut validator = MockDefaultShareValidator::new();
    validator
        .expect_validate_weak_share()
        .times(1)
        .returning(|_, _, _, _| Ok(()));
    let invalid_parent = BlockHash::from_byte_array([2; 32]);
    let valid_parent = BlockHash::from_byte_array([1; 32]);
    let mut chain_store_handle = MockChainStoreHandle::new();
    chain_store_handle
        .expect_get_block_metadata()
        .returning(move |hash| {
            if *hash == invalid_parent {
                Ok(BlockMetadata {
                    expected_height: Some(5),
                    chain_work: bitcoin::Work::from_be_bytes([0u8; 32]),
                    status: Status::Invalid,
                    chain: ChainMembership::None,
                })
            } else {
                Ok(BlockMetadata {
                    expected_height: Some(5),
                    chain_work: bitcoin::Work::from_be_bytes([0u8; 32]),
                    status: Status::BlockValid,
                    chain: ChainMembership::Confirmed,
                })
            }
        });
    chain_store_handle
        .expect_get_tip_height()
        .returning(|| Ok(Some(5)));
    let (_events_tx, events_rx) = mpsc::channel(1);
    let (swarm_tx, mut swarm_rx) = mpsc::channel::<SwarmSend<()>>(1);
    let (_fetch_tx, fetch_rx) = mpsc::channel(1);
    let mut worker = WeakShareWorker::new(
        events_rx,
        fetch_rx,
        pool.clone(),
        chain_store_handle,
        Arc::new(validator),
        Arc::new(RwLock::new(PplnsWindow::default())),
        swarm_tx,
    );
    let peer = PeerId::random();
    let on_the_invalid_parent = test_weak_share_on(invalid_parent, 1);
    let on_the_valid_parent = test_weak_share_on(valid_parent, 2);

    worker
        .handle(WeakShareEvent {
            weak_share: on_the_invalid_parent.clone(),
            source: WeakShareSource::Peer(peer),
        })
        .await;
    worker
        .handle(WeakShareEvent {
            weak_share: on_the_valid_parent.clone(),
            source: WeakShareSource::Peer(peer),
        })
        .await;

    let stats = pool.stats();
    assert_eq!(stats.counts.refused.invalid_parent, 1);
    assert_eq!(stats.counts.refused.invalid, 0);
    assert_eq!(stats.pooled, 1);
    assert_eq!(
        pool.pooled_weak_share(&on_the_invalid_parent.pow_hash()),
        None
    );
    assert_eq!(
        pool.pooled_weak_share(&on_the_valid_parent.pow_hash()),
        Some(on_the_valid_parent)
    );
    assert!(
        !pool.has_seen(&on_the_invalid_parent.pow_hash()),
        "a weak share refused for its parent is not remembered"
    );
    assert!(
        swarm_rx.try_recv().is_err(),
        "the peer of a weak share on an invalid parent stays connected"
    );
}

/// A weak share held for its unknown parent is refused without its checks
/// when the parent arrives and this node finds it `Invalid`.
#[tokio::test]
async fn a_held_weak_share_whose_parent_is_found_invalid_is_refused_unchecked() {
    let (pool_store, _temp_dir) = setup_test_chain_store_handle(true).await;
    let (pool, _relay_rx) = WeakPool::new(pool_store);
    let mut validator = MockDefaultShareValidator::new();
    validator.expect_validate_weak_share().never();
    let parent = BlockHash::from_byte_array([1; 32]);
    let mut chain_store_handle = MockChainStoreHandle::new();
    chain_store_handle
        .expect_get_block_metadata()
        .returning(|hash| Err(StoreError::NotFound(hash.to_string())));
    chain_store_handle
        .expect_get_block_metadata_batch()
        .returning(move |_| {
            Ok(vec![(
                parent,
                BlockMetadata {
                    expected_height: Some(10),
                    chain_work: bitcoin::Work::from_be_bytes([0u8; 32]),
                    status: Status::Invalid,
                    chain: ChainMembership::None,
                },
            )])
        });
    chain_store_handle
        .expect_get_tip_height()
        .returning(|| Ok(Some(10)));
    let (_events_tx, events_rx) = mpsc::channel(1);
    let (swarm_tx, _swarm_rx) = mpsc::channel::<SwarmSend<()>>(4);
    let (_fetch_tx, fetch_rx) = mpsc::channel(1);
    let mut worker = WeakShareWorker::new(
        events_rx,
        fetch_rx,
        pool.clone(),
        chain_store_handle,
        Arc::new(validator),
        Arc::new(RwLock::new(PplnsWindow::default())),
        swarm_tx,
    );
    worker
        .handle(WeakShareEvent {
            weak_share: test_weak_share_on(parent, 1),
            source: WeakShareSource::Local,
        })
        .await;
    assert_eq!(pool.held_len(), 1);

    worker.release_held();

    let stats = pool.stats();
    assert_eq!(stats.held, 0);
    assert_eq!(stats.pooled, 0);
    assert_eq!(stats.counts.refused.invalid_parent, 1);
}

#[tokio::test]
async fn dispatch_fetches_forgets_expired_and_evicted_holds_and_keeps_live_ones() {
    let (pool_store, _temp_dir) = setup_test_chain_store_handle(true).await;
    let (pool, _relay_rx) = WeakPool::new(pool_store);
    let validator = MockDefaultShareValidator::new();
    let chain_store_handle = MockChainStoreHandle::new();
    let (_events_tx, events_rx) = mpsc::channel(1);
    let (swarm_tx, mut swarm_rx) = mpsc::channel::<SwarmSend<()>>(16);
    let (_fetch_tx, fetch_rx) = mpsc::channel(1);
    let mut worker = WeakShareWorker::new(
        events_rx,
        fetch_rx,
        pool.clone(),
        chain_store_handle,
        Arc::new(validator),
        Arc::new(RwLock::new(PplnsWindow::default())),
        swarm_tx,
    );

    let kept = test_weak_share_on(BlockHash::from_byte_array([1; 32]), 1);
    let kept_hash = kept.pow_hash();
    let expired = test_weak_share_on(BlockHash::from_byte_array([2; 32]), 2);
    let expired_hash = expired.pow_hash();
    pool.hold(kept, WeakShareSource::Local);
    pool.hold_for_retry(expired, WeakShareSource::Local, 1_000, None);
    worker.fetch.held(kept_hash);
    worker.fetch.held(expired_hash);

    // Expire the old hold (held_parents runs expire_held).
    let _ = pool.held_parents();
    assert!(pool.holds(&kept_hash));
    assert!(!pool.holds(&expired_hash));
    worker.dispatch_fetches(Vec::new()).await;

    let peer = PeerId::random();
    worker
        .on_fetch(WeakFetchEvent::Announced {
            peer,
            hashes: vec![kept_hash, expired_hash],
        })
        .await;
    match swarm_rx.try_recv() {
        Ok(SwarmSend::Request(target, Message::GetData(GetData::WeakShare(hash)))) => {
            assert_eq!(target, peer);
            assert_eq!(hash, expired_hash, "expired hold must be fetched again");
        }
        other => panic!("expected GetData for expired weak share, got {other:?}"),
    }
    assert!(
        swarm_rx.try_recv().is_err(),
        "live hold must not be fetched again"
    );

    // Evict a flooder's hold while keeping `kept` (owned by Local).
    let flooder = WeakShareSource::Peer(PeerId::random());
    let evicted = test_weak_share_on(BlockHash::from_byte_array([3; 32]), 0);
    let evicted_hash = evicted.pow_hash();
    let template = evicted.clone();
    pool.hold(evicted, flooder);
    worker.fetch.held(evicted_hash);
    for nonce in 1..=crate::shares::weak_pool::MAX_HELD_WEAK_SHARES as u32 {
        let mut parent = [0u8; 32];
        parent[..4].copy_from_slice(&nonce.to_le_bytes());
        let mut weak_share = template.clone();
        weak_share.header.prev_share_blockhash = BlockHash::from_byte_array(parent);
        weak_share.header.bitcoin_header.nonce = nonce;
        pool.hold(weak_share, flooder);
    }
    assert!(pool.holds(&kept_hash));
    assert!(!pool.holds(&evicted_hash));
    worker.dispatch_fetches(Vec::new()).await;

    worker
        .on_fetch(WeakFetchEvent::Announced {
            peer,
            hashes: vec![kept_hash, evicted_hash],
        })
        .await;
    match swarm_rx.try_recv() {
        Ok(SwarmSend::Request(target, Message::GetData(GetData::WeakShare(hash)))) => {
            assert_eq!(target, peer);
            assert_eq!(hash, evicted_hash, "evicted hold must be fetched again");
        }
        other => panic!("expected GetData for evicted weak share, got {other:?}"),
    }
    assert!(
        swarm_rx.try_recv().is_err(),
        "live hold must still not be fetched again"
    );
}
