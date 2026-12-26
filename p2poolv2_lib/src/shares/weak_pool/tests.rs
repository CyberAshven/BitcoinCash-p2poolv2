// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use crate::shares::share_block::ShareHeader;
use crate::test_utils::{TestShareBlockBuilder, setup_test_chain_store_handle, test_weak_share_on};
use bitcoin::ScriptBuf;
use bitcoin::hashes::Hash;
use p2poolv2_wallet::share_owner::ShareOwner;
use std::sync::OnceLock;

/// A weak share known by the hash `nonce` gives it; the pool reads nothing
/// else of it. One header is built and each weak share is a copy of it with
/// its own nonce, so a test can fill the pool to its bounds, over a hundred
/// thousand weak shares, in a moment.
fn pool_weak_share(nonce: u32) -> WeakShare {
    static HEADER: OnceLock<ShareHeader> = OnceLock::new();
    let mut header = HEADER
        .get_or_init(|| {
            TestShareBlockBuilder::new()
                .share_owner(ShareOwner::CashP2pkh([0x33; 20]))
                .build()
                .header
        })
        .clone();
    header.bitcoin_header.nonce = nonce;
    WeakShare {
        header,
        coinbase_script_sig: ScriptBuf::new(),
        coinbase_value: 1,
        merkle_branch: Vec::new(),
    }
}

/// [`pool_weak_share`] mined on `parent`, a share this node may not have.
fn pool_weak_share_on(parent: BlockHash, nonce: u32) -> WeakShare {
    let mut weak_share = pool_weak_share(nonce);
    weak_share.header.prev_share_blockhash = parent;
    weak_share
}

#[tokio::test]
async fn a_weak_share_seen_once_is_not_admitted_again() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let (pool, _relay_rx) = WeakPool::new(chain_store_handle);
    let pow_hash = pool_weak_share(1).pow_hash();

    assert!(pool.admit(pow_hash, WeakShareSource::Local));
    pool.insert(pool_weak_share(1), 3, WeakShareSource::Local);
    assert!(!pool.admit(pow_hash, WeakShareSource::Peer(PeerId::random())));
}

/// Only a weak share that passed its checks is remembered: admitting one,
/// which may then fail its checks, keeps no other copy of its proof of work
/// out.
#[tokio::test]
async fn a_weak_share_admitted_but_not_pooled_is_admitted_again() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let (pool, _relay_rx) = WeakPool::new(chain_store_handle);
    let pow_hash = pool_weak_share(1).pow_hash();

    assert!(pool.admit(pow_hash, WeakShareSource::Peer(PeerId::random())));
    assert!(pool.admit(pow_hash, WeakShareSource::Peer(PeerId::random())));
}

/// A held copy whose proof of work passed while it waited is dropped as a
/// duplicate when its parent arrives, rather than checked again.
#[tokio::test]
async fn a_held_weak_share_already_pooled_is_released_as_a_duplicate() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let (pool, _relay_rx) = WeakPool::new(chain_store_handle);
    let parent = BlockHash::from_byte_array([1; 32]);
    pool.hold(test_weak_share_on(parent, 1), WeakShareSource::Local);
    pool.insert(test_weak_share_on(parent, 1), 10, WeakShareSource::Local);

    let released = pool.release_held(&HashMap::from([(parent, 10)]), 10);

    assert!(released.is_empty());
    assert_eq!(pool.held_len(), 0);
    assert_eq!(pool.counts().refused.duplicate, 1);
}

/// One held for a retry at a tip of 10 waits while the tip is 10 and is
/// released once the tip is 11.
#[tokio::test]
async fn a_weak_share_held_for_a_retry_waits_for_the_tip_to_move() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let (pool, _relay_rx) = WeakPool::new(chain_store_handle);
    let parent = BlockHash::from_byte_array([1; 32]);
    pool.hold_for_retry(
        test_weak_share_on(parent, 1),
        WeakShareSource::Local,
        now_millis(),
        Some(10),
    );

    let at_the_same_tip = pool.release_held(&HashMap::from([(parent, 10)]), 10);
    let at_the_next_tip = pool.release_held(&HashMap::from([(parent, 10)]), 11);

    assert!(at_the_same_tip.is_empty());
    assert_eq!(at_the_next_tip.len(), 1);
    assert_eq!(pool.held_len(), 0);
}

/// A retry keeps the time it was first held, so it expires with it.
#[tokio::test]
async fn a_weak_share_held_again_for_a_retry_keeps_its_first_hold_time() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let (pool, _relay_rx) = WeakPool::new(chain_store_handle);
    let parent = BlockHash::from_byte_array([1; 32]);
    pool.lock().hold(
        test_weak_share_on(parent, 2),
        WeakShareSource::Local,
        5_000,
        None,
    );
    pool.lock().hold(
        test_weak_share_on(parent, 1),
        WeakShareSource::Local,
        1_000,
        Some(10),
    );

    pool.lock().expire_held(1_000 + max_held_millis() + 1);

    assert_eq!(pool.held_len(), 1);
    assert_eq!(pool.counts().refused.unknown_parent, 1);
}

/// The pool looks for expired held weak shares only once the earliest could
/// have expired. After that one is dropped the next still expires at its own
/// time, not before and not later.
#[tokio::test]
async fn each_held_weak_share_expires_at_its_own_time() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let (pool, _relay_rx) = WeakPool::new(chain_store_handle);
    let parent = BlockHash::from_byte_array([1; 32]);
    pool.lock().hold(
        test_weak_share_on(parent, 1),
        WeakShareSource::Local,
        1_000,
        None,
    );
    pool.lock().hold(
        test_weak_share_on(parent, 2),
        WeakShareSource::Local,
        5_000,
        None,
    );

    pool.lock().expire_held(1_000 + max_held_millis());
    assert_eq!(pool.held_len(), 2, "neither has waited longer than allowed");
    pool.lock().expire_held(1_000 + max_held_millis() + 1);
    assert_eq!(pool.held_len(), 1, "the first held has expired");
    pool.lock().expire_held(5_000 + max_held_millis());
    assert_eq!(pool.held_len(), 1, "the second has not yet");
    pool.lock().expire_held(5_000 + max_held_millis() + 1);
    assert_eq!(pool.held_len(), 0, "the second has expired");
    assert_eq!(pool.counts().refused.unknown_parent, 2);
}

#[tokio::test]
async fn an_accepted_weak_share_is_queued_for_relay_but_not_back_to_its_peer() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let (pool, mut relay_rx) = WeakPool::new(chain_store_handle);
    let peer = PeerId::random();

    pool.insert(pool_weak_share(1), 3, WeakShareSource::Peer(peer));

    let relay = relay_rx.try_recv().unwrap();
    assert_eq!(relay.weak_share, pool_weak_share(1));
    assert_eq!(relay.source, Some(peer));
    assert_eq!(pool.counts().received, 1);
}

#[tokio::test]
async fn the_pool_offers_weak_shares_oldest_parent_first() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let mining_base = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .build();
    chain_store_handle
        .add_share_block(mining_base.clone())
        .await
        .unwrap();
    let (pool, _relay_rx) = WeakPool::new(chain_store_handle);
    pool.insert(pool_weak_share(1), 4, WeakShareSource::Local);
    pool.insert(pool_weak_share(2), 3, WeakShareSource::Local);

    let selected = pool.select_for_share(mining_base.block_hash(), 4);

    assert_eq!(selected, vec![pool_weak_share(2), pool_weak_share(1)]);
}

/// A share at height `WEAK_DEPTH + 2` may carry weak shares mined on parents
/// from height 2; one mined at height 1 can never be carried and leaves the
/// pool.
#[tokio::test]
async fn a_weak_share_whose_parent_falls_below_the_depth_expires() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let mining_base = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .build();
    chain_store_handle
        .add_share_block(mining_base.clone())
        .await
        .unwrap();
    let (pool, _relay_rx) = WeakPool::new(chain_store_handle);
    pool.insert(pool_weak_share(1), 1, WeakShareSource::Local);
    pool.insert(pool_weak_share(2), 2, WeakShareSource::Local);

    let selected = pool.select_for_share(mining_base.block_hash(), WEAK_DEPTH + 1);

    assert_eq!(selected, vec![pool_weak_share(2)]);
    assert_eq!(pool.counts().expired, 1);
    assert_eq!(pool.len(), 1);
}

/// A weak share the best chain carries is not offered again, but stays in
/// the pool in case its carrier becomes an uncle.
#[tokio::test]
async fn a_weak_share_the_best_chain_carries_is_not_offered_but_kept() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let mining_base = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .weak_shares(vec![pool_weak_share(1)])
        .build();
    chain_store_handle
        .add_share_block(mining_base.clone())
        .await
        .unwrap();
    let (pool, _relay_rx) = WeakPool::new(chain_store_handle);
    pool.insert(pool_weak_share(1), 3, WeakShareSource::Local);
    pool.insert(pool_weak_share(2), 3, WeakShareSource::Local);

    let selected = pool.select_for_share(mining_base.block_hash(), 4);

    assert_eq!(selected, vec![pool_weak_share(2)]);
    assert_eq!(pool.len(), 2);
    assert_eq!(pool.counts().carried, 0);
    assert!(
        pool.has_seen(&pool_weak_share(1).pow_hash()),
        "a carried weak share is remembered as seen"
    );
    assert_eq!(
        pool.pooled_weak_share(&pool_weak_share(1).pow_hash()),
        Some(pool_weak_share(1)),
        "a carried weak share is still returned from the pool"
    );
    assert_eq!(
        pool.pooled_weak_share(&pool_weak_share(2).pow_hash()),
        Some(pool_weak_share(2)),
        "a weak share the chain does not carry is still returned"
    );
}

#[tokio::test]
async fn a_weak_share_dropped_by_depth_is_not_returned() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let mining_base = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .build();
    chain_store_handle
        .add_share_block(mining_base.clone())
        .await
        .unwrap();
    let (pool, _relay_rx) = WeakPool::new(chain_store_handle);
    let expired = pool_weak_share(1);
    pool.insert(expired.clone(), 1, WeakShareSource::Local);

    pool.select_for_share(mining_base.block_hash(), WEAK_DEPTH + 1);

    assert!(
        pool.has_seen(&expired.pow_hash()),
        "a weak share dropped for depth stays seen"
    );
    assert_eq!(
        pool.pooled_weak_share(&expired.pow_hash()),
        None,
        "a weak share dropped by expire_below is not returned"
    );
}

#[tokio::test]
async fn a_held_weak_share_is_not_returned_as_pooled() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let (pool, _relay_rx) = WeakPool::new(chain_store_handle);
    let held = test_weak_share_on(BlockHash::from_byte_array([1; 32]), 1);
    pool.hold(held.clone(), WeakShareSource::Local);

    assert!(
        !pool.has_seen(&held.pow_hash()),
        "a held weak share has not passed its checks"
    );
    assert!(
        pool.holds(&held.pow_hash()),
        "a held weak share is still held"
    );
    assert_eq!(
        pool.pooled_weak_share(&held.pow_hash()),
        None,
        "a weak share that was only held is not returned"
    );
}

/// Share A carries weak share 1 and then becomes an uncle: the best chain
/// now ends at its sibling B, which carries none, so a share on B carries
/// weak share 1 again.
#[tokio::test]
async fn a_weak_share_whose_carrier_becomes_an_uncle_is_carried_again() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let uncle = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .weak_shares(vec![pool_weak_share(1)])
        .build();
    let sibling = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x44; 20]))
        .build();
    chain_store_handle
        .add_share_block(uncle.clone())
        .await
        .unwrap();
    chain_store_handle
        .add_share_block(sibling.clone())
        .await
        .unwrap();
    let (pool, _relay_rx) = WeakPool::new(chain_store_handle);
    pool.insert(pool_weak_share(1), 3, WeakShareSource::Local);
    pool.insert(pool_weak_share(2), 3, WeakShareSource::Local);
    let on_the_uncle = pool.select_for_share(uncle.block_hash(), 4);

    let on_the_sibling = pool.select_for_share(sibling.block_hash(), 4);

    assert_eq!(on_the_uncle, vec![pool_weak_share(2)]);
    assert_eq!(on_the_sibling, vec![pool_weak_share(1), pool_weak_share(2)]);
}

/// A weak share pooled while its parent was only header-checked is not
/// carried once this node finds that parent `Invalid`, and leaves the pool;
/// one on another parent is still carried.
#[tokio::test]
async fn a_pooled_weak_share_whose_parent_is_found_invalid_is_not_carried() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let mining_base = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .build();
    let invalid_parent = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x44; 20]))
        .prev_share_blockhash(mining_base.block_hash().to_string())
        .build();
    chain_store_handle
        .add_share_block(mining_base.clone())
        .await
        .unwrap();
    chain_store_handle
        .add_share_block(invalid_parent.clone())
        .await
        .unwrap();
    chain_store_handle
        .organise_header(invalid_parent.header.clone())
        .await
        .unwrap();
    let (pool, _relay_rx) = WeakPool::new(chain_store_handle.clone());
    let on_the_invalid_parent = pool_weak_share_on(invalid_parent.block_hash(), 1);
    pool.insert(on_the_invalid_parent.clone(), 3, WeakShareSource::Local);
    pool.insert(pool_weak_share(2), 3, WeakShareSource::Local);
    chain_store_handle
        .mark_invalid(invalid_parent.block_hash())
        .await
        .unwrap();

    let selected = pool.select_for_share(mining_base.block_hash(), 4);

    assert_eq!(selected, vec![pool_weak_share(2)]);
    assert_eq!(pool.len(), 1);
    assert_eq!(pool.counts().refused.invalid_parent, 1);
    assert_eq!(
        pool.pooled_weak_share(&on_the_invalid_parent.pow_hash()),
        None
    );
}

/// Once too deep, a weak share the best chain carried leaves the pool
/// counted as carried, and one it never carried as expired.
#[tokio::test]
async fn a_carried_weak_share_leaves_the_pool_by_depth_counted_as_carried() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let mining_base = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .weak_shares(vec![pool_weak_share(1)])
        .build();
    chain_store_handle
        .add_share_block(mining_base.clone())
        .await
        .unwrap();
    let (pool, _relay_rx) = WeakPool::new(chain_store_handle);
    pool.insert(pool_weak_share(1), 3, WeakShareSource::Local);
    pool.insert(pool_weak_share(2), 3, WeakShareSource::Local);
    pool.select_for_share(mining_base.block_hash(), 4);

    pool.select_for_share(mining_base.block_hash(), 3 + WEAK_DEPTH);

    let counts = pool.counts();
    assert_eq!(pool.len(), 0);
    assert_eq!(counts.carried, 1);
    assert_eq!(counts.expired, 1);
}

#[tokio::test]
async fn a_weak_share_seen_again_is_counted_as_a_duplicate() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let (pool, _relay_rx) = WeakPool::new(chain_store_handle);
    let pow_hash = pool_weak_share(1).pow_hash();
    pool.insert(pool_weak_share(1), 3, WeakShareSource::Local);

    pool.admit(pow_hash, WeakShareSource::Peer(PeerId::random()));

    let refused = pool.counts().refused;
    assert_eq!(refused.duplicate, 1);
    assert_eq!(refused.rate_limited, 0);
}

/// A peer's burst is `PEER_WEAK_SHARE_BURST` weak shares; the next one in the
/// same millisecond is over its rate. The clock is fixed: a slow build or a
/// loaded machine would otherwise refill a token every 50 ms of the loop.
#[tokio::test]
async fn a_peer_past_its_burst_is_counted_as_rate_limited() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let (pool, _relay_rx) = WeakPool::new(chain_store_handle);
    let peer = PeerId::random();
    let now = 1_000_000;
    for nonce in 0..PEER_WEAK_SHARE_BURST as u32 {
        pool.admit_at(
            pool_weak_share(nonce).pow_hash(),
            WeakShareSource::Peer(peer),
            now,
        );
    }

    let admitted = pool.admit_at(
        pool_weak_share(PEER_WEAK_SHARE_BURST as u32).pow_hash(),
        WeakShareSource::Peer(peer),
        now,
    );

    assert!(!admitted);
    let refused = pool.counts().refused;
    assert_eq!(refused.rate_limited, 1);
    assert_eq!(refused.duplicate, 0);
}

#[tokio::test]
async fn a_weak_share_queued_for_relay_is_counted_as_relayed() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let (pool, _relay_rx) = WeakPool::new(chain_store_handle);

    pool.insert(pool_weak_share(1), 3, WeakShareSource::Local);

    let counts = pool.counts();
    assert_eq!(counts.relayed, 1);
    assert_eq!(counts.found, 1);
    assert_eq!(counts.received, 0);
}

/// With no relay receiver the queue is closed: the weak share is pooled but
/// not relayed.
#[tokio::test]
async fn a_weak_share_the_relay_queue_refuses_is_not_counted_as_relayed() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let (pool, relay_rx) = WeakPool::new(chain_store_handle);
    drop(relay_rx);

    pool.insert(
        pool_weak_share(1),
        3,
        WeakShareSource::Peer(PeerId::random()),
    );

    let stats = pool.stats();
    assert_eq!(stats.counts.relayed, 0);
    assert_eq!(stats.counts.received, 1);
    assert_eq!(stats.pooled, 1);
}

/// A weak share a full pool refused for room is not remembered as seen, so
/// the same weak share is pooled when it comes again and the pool can take it.
#[tokio::test]
async fn a_weak_share_refused_by_a_full_pool_may_come_again() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let (pool, _relay_rx) = WeakPool::new(chain_store_handle);
    for nonce in 0..MAX_POOL_WEAK_SHARES as u32 {
        pool.insert(pool_weak_share(nonce), 3, WeakShareSource::Local);
    }
    let refused = pool_weak_share(MAX_POOL_WEAK_SHARES as u32);
    pool.insert(refused.clone(), 3, WeakShareSource::Local);
    assert!(
        !pool.has_seen(&refused.pow_hash()),
        "refused for room, so not seen"
    );

    //* On a newer parent it takes the place of the oldest pooled weak share.
    pool.insert(refused.clone(), 4, WeakShareSource::Local);

    let stats = pool.stats();
    assert_eq!(stats.counts.refused.pool_full, 1, "refused once");
    assert_eq!(stats.pooled, MAX_POOL_WEAK_SHARES, "the pool stays full");
    assert!(pool.has_seen(&refused.pow_hash()), "pooled the second time");
}

/// A full pool keeps a weak share only in place of one on an older parent;
/// one on a parent as old as the oldest pooled is refused.
#[tokio::test]
async fn a_full_pool_counts_a_weak_share_on_an_old_parent_as_pool_full() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let (pool, _relay_rx) = WeakPool::new(chain_store_handle);
    for nonce in 0..MAX_POOL_WEAK_SHARES as u32 {
        pool.insert(pool_weak_share(nonce), 3, WeakShareSource::Local);
    }

    pool.insert(
        pool_weak_share(MAX_POOL_WEAK_SHARES as u32),
        3,
        WeakShareSource::Local,
    );

    let stats = pool.stats();
    assert_eq!(stats.counts.refused.pool_full, 1);
    assert_eq!(stats.pooled, MAX_POOL_WEAK_SHARES);
}

/// A share relayed by hash is filled from pooled weak shares only, in the
/// order asked: one only held, unchecked, is left for the sender to send.
#[tokio::test]
async fn pooled_weak_shares_fill_in_order_and_leave_held_ones_out() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let (pool, _relay_rx) = WeakPool::new(chain_store_handle);
    let pooled = test_weak_share_on(BlockHash::from_byte_array([1; 32]), 1);
    let held = test_weak_share_on(BlockHash::from_byte_array([2; 32]), 2);
    pool.insert(pooled.clone(), 3, WeakShareSource::Local);
    pool.hold(held.clone(), WeakShareSource::Local);

    assert_eq!(
        pool.pooled_weak_shares(&[held.pow_hash(), pooled.pow_hash()]),
        vec![None, Some(pooled)]
    );
}

/// The pool remembers when it took each weak share, for a relay to tell the
/// young ones its peers may lack; one it only holds has no such time.
#[tokio::test]
async fn the_pool_remembers_when_it_took_each_weak_share() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let (pool, _relay_rx) = WeakPool::new(chain_store_handle);
    let pooled = test_weak_share_on(BlockHash::from_byte_array([1; 32]), 1);
    let held = test_weak_share_on(BlockHash::from_byte_array([2; 32]), 2);
    pool.insert_at(pooled.clone(), 3, WeakShareSource::Local, 12_345);
    pool.hold(held.clone(), WeakShareSource::Local);

    assert_eq!(
        pool.pooled_at_millis(&[held.pow_hash(), pooled.pow_hash()]),
        vec![None, Some(12_345)]
    );
}

#[test]
fn the_weak_pool_exposition_lists_each_series_and_every_refusal_reason() {
    let stats = WeakPoolStats {
        counts: WeakPoolCounts {
            found: 2,
            received: 3,
            relayed: 4,
            carried: 5,
            expired: 6,
            refused: WeakShareRefusals {
                duplicate: 7,
                rate_limited: 8,
                invalid: 9,
                unchecked: 10,
                pool_full: 11,
                too_deep: 13,
                unknown_parent: 14,
                invalid_parent: 21,
            },
            filled_from_pool: 16,
            fetched_for_shares: 17,
            fills_fetched_whole: 18,
            prefilled_for_shares: 19,
            prefilled_unused: 20,
        },
        pooled: 12,
        held: 15,
    };

    let exposition = stats.exposition();

    assert!(
        exposition.contains("# TYPE weak_shares_found_total counter\nweak_shares_found_total 2\n")
    );
    assert!(exposition.contains("weak_shares_received_total 3\n"));
    assert!(exposition.contains("weak_shares_relayed_total 4\n"));
    assert!(exposition.contains("weak_shares_expired_total 6\n"));
    assert!(exposition.contains("weak_shares_filled_from_pool_total 16\n"));
    assert!(exposition.contains("weak_shares_fetched_for_shares_total 17\n"));
    assert!(exposition.contains("weak_share_fills_fetched_whole_total 18\n"));
    assert!(exposition.contains("weak_shares_prefilled_total 19\n"));
    assert!(exposition.contains("weak_shares_prefilled_unused_total 20\n"));
    assert!(exposition.contains("# TYPE weak_pool_size gauge\nweak_pool_size 12\n"));
    assert!(
        exposition.contains(
            "# TYPE weak_pool_waiting_for_parent gauge\nweak_pool_waiting_for_parent 15\n"
        )
    );
    assert!(exposition.contains("# TYPE weak_shares_refused_total counter\n"));
    assert!(exposition.contains("weak_shares_refused_total{reason=\"duplicate\"} 7\n"));
    assert!(exposition.contains("weak_shares_refused_total{reason=\"rate_limited\"} 8\n"));
    assert!(exposition.contains("weak_shares_refused_total{reason=\"invalid\"} 9\n"));
    assert!(exposition.contains("weak_shares_refused_total{reason=\"unchecked\"} 10\n"));
    assert!(exposition.contains("weak_shares_refused_total{reason=\"pool_full\"} 11\n"));
    assert!(exposition.contains("weak_shares_refused_total{reason=\"too_deep\"} 13\n"));
    assert!(exposition.contains("weak_shares_refused_total{reason=\"unknown_parent\"} 14\n"));
    assert!(exposition.contains("weak_shares_refused_total{reason=\"invalid_parent\"} 21\n"));
}

#[tokio::test]
async fn a_held_weak_share_is_released_once_its_parent_has_a_height() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let (pool, _relay_rx) = WeakPool::new(chain_store_handle);
    let parent = BlockHash::from_byte_array([1; 32]);
    let outcome = pool.hold(test_weak_share_on(parent, 1), WeakShareSource::Local);

    let released = pool.release_held(&HashMap::from([(parent, 10)]), 10);

    assert_eq!(outcome, HoldOutcome::NewParent);
    assert_eq!(released.len(), 1);
    assert_eq!(released[0].weak_share, test_weak_share_on(parent, 1));
    assert_eq!(released[0].parent_height, 10);
    assert_eq!(pool.held_len(), 0);
    assert!(pool.held_parents().is_empty());
}

#[tokio::test]
async fn a_held_weak_share_waits_while_its_parent_has_no_height() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let (pool, _relay_rx) = WeakPool::new(chain_store_handle);
    let parent = BlockHash::from_byte_array([1; 32]);
    pool.hold(test_weak_share_on(parent, 1), WeakShareSource::Local);

    let released = pool.release_held(&HashMap::new(), 10);

    assert!(released.is_empty());
    assert_eq!(pool.held_len(), 1);
    assert_eq!(pool.held_parents(), vec![parent]);
}

/// A tip `WEAK_DEPTH` above height 4 takes a carrier one higher, which
/// carries weak shares on parents from 5: one on a parent at 4 can never be
/// carried.
#[tokio::test]
async fn a_held_weak_share_whose_parent_arrives_too_deep_is_dropped() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let (pool, _relay_rx) = WeakPool::new(chain_store_handle);
    let parent = BlockHash::from_byte_array([1; 32]);
    pool.hold(test_weak_share_on(parent, 1), WeakShareSource::Local);

    let released = pool.release_held(&HashMap::from([(parent, 4)]), 4 + WEAK_DEPTH);

    assert!(released.is_empty());
    assert_eq!(pool.held_len(), 0);
    assert_eq!(pool.counts().refused.too_deep, 1);
}

#[tokio::test]
async fn a_held_weak_share_on_a_parent_at_the_depth_limit_is_released() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let (pool, _relay_rx) = WeakPool::new(chain_store_handle);
    let parent = BlockHash::from_byte_array([1; 32]);
    pool.hold(test_weak_share_on(parent, 1), WeakShareSource::Local);

    let released = pool.release_held(&HashMap::from([(parent, 5)]), 10);

    assert_eq!(released.len(), 1);
    assert_eq!(pool.counts().refused.too_deep, 0);
}

#[tokio::test]
async fn a_weak_share_held_longer_than_the_depth_in_share_periods_is_dropped() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let (pool, _relay_rx) = WeakPool::new(chain_store_handle);
    let parent = BlockHash::from_byte_array([1; 32]);
    pool.lock().hold(
        test_weak_share_on(parent, 1),
        WeakShareSource::Local,
        1_000,
        None,
    );

    pool.lock().expire_held(1_000 + max_held_millis() + 1);

    assert_eq!(pool.held_len(), 0);
    assert!(pool.held_parents().is_empty());
    assert_eq!(pool.counts().refused.unknown_parent, 1);
}

#[tokio::test]
async fn the_same_weak_share_is_held_once() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let (pool, _relay_rx) = WeakPool::new(chain_store_handle);
    let parent = BlockHash::from_byte_array([1; 32]);
    pool.hold(test_weak_share_on(parent, 1), WeakShareSource::Local);

    let outcome = pool.hold(
        test_weak_share_on(parent, 1),
        WeakShareSource::Peer(PeerId::random()),
    );

    assert_eq!(outcome, HoldOutcome::NotHeld);
    assert_eq!(pool.held_len(), 1);
    assert_eq!(pool.counts().refused.duplicate, 1);
}

/// A flood of weak shares, each on a parent of its own this node does not
/// have, keeps at most `MAX_HELD_WEAK_SHARES` held within
/// `MAX_HELD_WEAK_SHARE_BYTES`, the oldest dropped first, and as many
/// parents waited for.
#[tokio::test]
async fn a_flood_of_weak_shares_on_unknown_parents_stays_within_the_bounds() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let (pool, _relay_rx) = WeakPool::new(chain_store_handle);
    let flood = MAX_HELD_WEAK_SHARES as u32 + 100;
    for nonce in 0..flood {
        let mut parent = [0; 32];
        parent[..4].copy_from_slice(&nonce.to_le_bytes());
        pool.hold(
            pool_weak_share_on(BlockHash::from_byte_array(parent), nonce),
            WeakShareSource::Peer(PeerId::random()),
        );
    }

    let state = pool.lock();
    assert_eq!(state.held.len(), MAX_HELD_WEAK_SHARES);
    assert_eq!(state.held_by_parent.len(), MAX_HELD_WEAK_SHARES);
    assert!(state.held_bytes <= MAX_HELD_WEAK_SHARE_BYTES);
    assert_eq!(
        state.held_bytes,
        state.held.values().map(|held| held.bytes).sum::<usize>()
    );
    assert_eq!(state.counts.refused.unknown_parent, 100);
    let oldest_kept = state.held.values().next().unwrap();
    assert_eq!(oldest_kept.weak_share.header.bitcoin_header.nonce, 100);
}

/// A peer that floods the held weak shares past their bounds pushes out
/// only its own: an honest peer's held weak shares, older than the flood,
/// stay held.
#[tokio::test]
async fn a_peer_flooding_the_held_weak_shares_pushes_out_only_its_own() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let (pool, _relay_rx) = WeakPool::new(chain_store_handle);
    let unknown_parent = |nonce: u32| {
        let mut parent = [0; 32];
        parent[..4].copy_from_slice(&nonce.to_le_bytes());
        BlockHash::from_byte_array(parent)
    };
    let honest = WeakShareSource::Peer(PeerId::random());
    let flooder = WeakShareSource::Peer(PeerId::random());
    let honest_count = 5;
    for nonce in 0..honest_count {
        pool.hold(pool_weak_share_on(unknown_parent(nonce), nonce), honest);
    }
    let flood = MAX_HELD_WEAK_SHARES as u32 + 50;
    for nonce in honest_count..honest_count + flood {
        pool.hold(pool_weak_share_on(unknown_parent(nonce), nonce), flooder);
    }

    let state = pool.lock();
    assert_eq!(state.held.len(), MAX_HELD_WEAK_SHARES);
    let honest_held: Vec<u32> = state
        .held
        .values()
        .filter(|held| held.source == honest)
        .map(|held| held.weak_share.header.bitcoin_header.nonce)
        .collect();
    assert_eq!(honest_held, (0..honest_count).collect::<Vec<_>>());
    assert_eq!(
        state.held_by_source[&flooder].keys.len(),
        MAX_HELD_WEAK_SHARES - honest_count as usize
    );
    assert_eq!(state.counts.refused.unknown_parent, 55);
    assert_eq!(
        state.held_bytes,
        state
            .held_by_source
            .values()
            .map(|from_source| from_source.bytes)
            .sum::<usize>()
    );
    assert_eq!(
        state.held.len(),
        state
            .held_by_source
            .values()
            .map(|from_source| from_source.keys.len())
            .sum::<usize>()
    );
}

/// More peers than `MAX_PEER_ALLOWANCES` sending weak shares at once leave
/// at most that many allowances remembered.
#[tokio::test]
async fn the_peer_allowances_stay_bounded_however_many_peers_send() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let (pool, _relay_rx) = WeakPool::new(chain_store_handle);
    let mut state = pool.lock();
    for _ in 0..MAX_PEER_ALLOWANCES + 10 {
        state.take_peer_token(PeerId::random(), 1_000);
    }

    assert_eq!(state.allowances.len(), MAX_PEER_ALLOWANCES);
}

/// Allowances that have refilled are forgotten first: a peer coming back
/// would get the same full burst.
#[tokio::test]
async fn refilled_peer_allowances_are_forgotten_first() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let (pool, _relay_rx) = WeakPool::new(chain_store_handle);
    let mut state = pool.lock();
    for _ in 0..MAX_PEER_ALLOWANCES {
        state.take_peer_token(PeerId::random(), 1_000);
    }
    let newcomer = PeerId::random();

    let admitted = state.take_peer_token(newcomer, 1_000 + 10_000);

    assert!(admitted);
    assert_eq!(state.allowances.len(), 1);
    assert!(state.allowances.contains_key(&newcomer));
}

/// Two distinct held weak shares sharing one proof-of-work hash keep the hash
/// held until both leave.
#[tokio::test]
async fn holds_counts_distinct_weak_shares_with_the_same_pow_hash() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let (pool, _relay_rx) = WeakPool::new(chain_store_handle);
    let parent = BlockHash::from_byte_array([1; 32]);
    let first = pool_weak_share_on(parent, 1);
    let mut second = first.clone();
    second.coinbase_value = first.coinbase_value + 1;
    let pow_hash = first.pow_hash();
    assert_eq!(second.pow_hash(), pow_hash);
    assert_ne!(first, second);

    let held_at = now_millis();
    pool.hold_for_retry(first, WeakShareSource::Local, held_at, Some(10));
    pool.hold_for_retry(second, WeakShareSource::Local, held_at, Some(11));
    assert_eq!(pool.held_len(), 2);
    assert!(pool.holds(&pow_hash));

    let released_one = pool.release_held(&HashMap::from([(parent, 10)]), 11);
    assert_eq!(released_one.len(), 1);
    assert_eq!(pool.held_len(), 1);
    assert!(
        pool.holds(&pow_hash),
        "hash must stay held while the second weak share with it is still held"
    );

    let released_two = pool.release_held(&HashMap::from([(parent, 10)]), 12);
    assert_eq!(released_two.len(), 1);
    assert_eq!(pool.held_len(), 0);
    assert!(
        !pool.holds(&pow_hash),
        "hash must stop being held after the last weak share with it leaves"
    );
    assert!(pool.lock().held_pow_counts.is_empty());
}

#[tokio::test]
async fn holds_clears_after_expiry_and_after_eviction() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let (pool, _relay_rx) = WeakPool::new(chain_store_handle);
    let expiring = pool_weak_share_on(BlockHash::from_byte_array([2; 32]), 1);
    let expiring_hash = expiring.pow_hash();
    pool.lock()
        .hold(expiring, WeakShareSource::Local, 1_000, None);
    assert!(pool.holds(&expiring_hash));

    pool.lock().expire_held(1_000 + max_held_millis() + 1);
    assert_eq!(pool.held_len(), 0);
    assert!(!pool.holds(&expiring_hash), "expired share leaves holds");

    let flooder = WeakShareSource::Peer(PeerId::random());
    let evicted = pool_weak_share_on(BlockHash::from_byte_array([3; 32]), 0);
    let evicted_hash = evicted.pow_hash();
    pool.hold(evicted, flooder);
    assert!(pool.holds(&evicted_hash));
    for nonce in 1..=MAX_HELD_WEAK_SHARES as u32 {
        let mut parent = [0u8; 32];
        parent[..4].copy_from_slice(&nonce.to_le_bytes());
        pool.hold(
            pool_weak_share_on(BlockHash::from_byte_array(parent), nonce),
            flooder,
        );
    }
    assert_eq!(pool.held_len(), MAX_HELD_WEAK_SHARES);
    assert!(!pool.holds(&evicted_hash), "evicted share leaves holds");
    let state = pool.lock();
    assert!(!state.held_pow_counts.contains_key(&evicted_hash));
    assert_eq!(state.held_pow_counts.len(), MAX_HELD_WEAK_SHARES);
}
