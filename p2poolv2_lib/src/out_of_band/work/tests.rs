// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use crate::shares::chain::chain_store_handle::{ConfirmedHeaderResult, MockChainStoreHandle};
use crate::shares::weak::WeakSummary;
use crate::test_utils::{TestShareBlockBuilder, test_weak_share_on};
use bitcoin::hashes::Hash;
use std::sync::{Arc, Mutex};

const KEY: KeyHash = [1; 20];
const OTHER: KeyHash = [2; 20];
const UNCLE_KEY: KeyHash = [3; 20];

/// The minimum every test share is mined at.
fn minimum() -> CompactTarget {
    CompactTarget::from_consensus(0x1b00_ffff)
}

fn ceiling() -> CompactTarget {
    CompactTarget::from_consensus(0x1d00_ffff)
}

/// A share chain the mock store reads: the confirmed header at each height,
/// and the uncles and weak summaries by hash.
#[derive(Default)]
struct Chain {
    confirmed: Vec<(BlockHash, ShareHeader)>,
    uncles: HashMap<BlockHash, ShareHeader>,
    summaries: HashMap<BlockHash, WeakSummary>,
    /// Heights read, in all.
    read: u32,
}

fn header(owner: KeyHash, previous: BlockHash) -> ShareHeader {
    TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh(owner))
        .bits(minimum())
        .prev_share_blockhash(previous.to_string())
        .build()
        .header
}

/// A hash made up from a height and a branch, so that building a header per
/// height is not needed.
fn hash(height: u32, branch: u8) -> BlockHash {
    let mut bytes = [branch; 32];
    bytes[..4].copy_from_slice(&height.to_le_bytes());
    BlockHash::from_byte_array(bytes)
}

impl Chain {
    /// `length` shares of `owner` on top, on `branch`.
    fn grow(&mut self, owner: KeyHash, length: u32, branch: u8) {
        let mut template = header(owner, BlockHash::all_zeros());
        for _ in 0..length {
            let height = self.confirmed.len() as u32;
            template.prev_share_blockhash = self
                .confirmed
                .last()
                .map_or(BlockHash::all_zeros(), |(hash, _)| *hash);
            self.confirmed
                .push((hash(height, branch), template.clone()));
        }
    }
}

/// A store answering from `chain`.
fn store(chain: &Arc<Mutex<Chain>>) -> MockChainStoreHandle {
    let mut store = MockChainStoreHandle::default();
    let at = Arc::clone(chain);
    store
        .expect_get_tip_height()
        .returning(move || Ok((at.lock().unwrap().confirmed.len() as u32).checked_sub(1)));
    let at = Arc::clone(chain);
    store
        .expect_get_confirmed_at_height()
        .returning(move |height| {
            at.lock()
                .unwrap()
                .confirmed
                .get(height as usize)
                .map(|(hash, _)| *hash)
                .ok_or_else(|| StoreError::NotFound(height.to_string()))
        });
    let at = Arc::clone(chain);
    store
        .expect_get_confirmed_headers_in_range()
        .returning(move |from, to| {
            let mut chain = at.lock().unwrap();
            chain.read += to - from + 1;
            Ok((from..=to)
                .map(|height| {
                    let (blockhash, header) = &chain.confirmed[height as usize];
                    ConfirmedHeaderResult {
                        height,
                        blockhash: *blockhash,
                        header: header.clone(),
                    }
                })
                .collect())
        });
    let at = Arc::clone(chain);
    store.expect_get_share_headers().returning(move |hashes| {
        let chain = at.lock().unwrap();
        Ok(hashes
            .iter()
            .filter_map(|hash| {
                chain
                    .uncles
                    .get(hash)
                    .or_else(|| {
                        chain
                            .confirmed
                            .iter()
                            .find(|(confirmed, _)| confirmed == hash)
                            .map(|(_, header)| header)
                    })
                    .map(|header| (*hash, header.clone()))
            })
            .collect())
    });
    let at = Arc::clone(chain);
    store.expect_get_weak_summaries().returning(move |hashes| {
        let chain = at.lock().unwrap();
        Ok(hashes
            .iter()
            .filter_map(|hash| {
                chain
                    .summaries
                    .get(hash)
                    .map(|summary| (*hash, summary.clone()))
            })
            .collect())
    });
    store
}

fn counted(chain: &Arc<Mutex<Chain>>) -> ShareWork {
    let mut work = ShareWork::new(ceiling());
    work.refresh(&store(chain)).unwrap();
    work
}

/// Shares count once they are [`WORK_DEPTH`] below the tip.
#[test]
fn a_share_counts_at_the_fixed_depth() {
    let chain = Arc::new(Mutex::new(Chain::default()));
    chain.lock().unwrap().grow(OTHER, 1, 0);
    chain.lock().unwrap().grow(KEY, 1, 0);
    // The share at height 1, one short of the depth.
    chain.lock().unwrap().grow(OTHER, WORK_DEPTH - 1, 0);
    let work = counted(&chain);
    assert!(!work.is_ready());
    assert_eq!(work.worth(&KEY), 0);
    chain.lock().unwrap().grow(OTHER, 1, 0);
    let work = counted(&chain);
    assert!(work.is_ready());
    assert_eq!(work.worth(&KEY), 1);
    // The genesis share, below it, is nobody's work.
    assert_eq!(work.worth(&OTHER), 0);
    assert_eq!(work.keys().collect::<Vec<_>>(), vec![(&KEY, 1)]);
}

/// A share leaves the week [`WORK_SPAN`] shares after it came in, counted
/// up share by share or at once.
#[test]
fn a_share_counts_for_the_whole_week_and_no_longer() {
    let chain = Arc::new(Mutex::new(Chain::default()));
    chain.lock().unwrap().grow(OTHER, 1, 0);
    chain.lock().unwrap().grow(KEY, 1, 0);
    chain
        .lock()
        .unwrap()
        .grow(OTHER, WORK_SPAN - 1 + WORK_DEPTH, 0);
    let mut work = counted(&chain);
    assert_eq!(work.worth(&KEY), 1);
    assert_eq!(work.worth(&OTHER), u64::from(WORK_SPAN) - 1);
    chain.lock().unwrap().read = 0;
    chain.lock().unwrap().grow(OTHER, 1, 0);
    work.refresh(&store(&chain)).unwrap();
    assert_eq!(work.worth(&KEY), 0);
    assert_eq!(work.worth(&OTHER), u64::from(WORK_SPAN));
    // Only the share that came in, the one that left, and their parents.
    assert_eq!(chain.lock().unwrap().read, 4);
    let at_once = counted(&chain);
    assert_eq!(at_once.worth(&KEY), 0);
    assert_eq!(at_once.worth(&OTHER), u64::from(WORK_SPAN));
}

#[test]
fn a_reorg_counts_the_new_shares_alone() {
    let chain = Arc::new(Mutex::new(Chain::default()));
    chain.lock().unwrap().grow(OTHER, 11, 0);
    chain.lock().unwrap().grow(KEY, 5 + WORK_DEPTH, 0);
    let mut work = counted(&chain);
    assert_eq!((work.worth(&OTHER), work.worth(&KEY)), (10, 5));
    // The last three shares counted, and every one above, are replaced.
    {
        let mut chain = chain.lock().unwrap();
        chain.confirmed.truncate(13);
        chain.grow(OTHER, 4 + WORK_DEPTH, 1);
    }
    work.refresh(&store(&chain)).unwrap();
    assert_eq!((work.worth(&OTHER), work.worth(&KEY)), (14, 2));
}

/// A chain that gets shorter than the depth again counts nothing.
#[test]
fn a_chain_too_short_counts_nothing() {
    let chain = Arc::new(Mutex::new(Chain::default()));
    chain.lock().unwrap().grow(KEY, 5 + WORK_DEPTH, 0);
    let mut work = counted(&chain);
    assert_eq!(work.worth(&KEY), 4);
    chain.lock().unwrap().confirmed.truncate(3);
    work.refresh(&store(&chain)).unwrap();
    assert!(!work.is_ready());
    assert_eq!(work.worth(&KEY), 0);
    chain.lock().unwrap().confirmed.clear();
    work.refresh(&store(&chain)).unwrap();
    assert!(!work.is_ready());
}

/// An uncle and the weak shares a share carries count to the keys that
/// found them.
#[test]
fn uncles_and_weak_shares_count_to_their_finders() {
    let chain = Arc::new(Mutex::new(Chain::default()));
    chain.lock().unwrap().grow(OTHER, 4 + WORK_DEPTH, 0);
    {
        let mut chain = chain.lock().unwrap();
        let uncle_hash = hash(1_000_000, 9);
        let uncle = header(UNCLE_KEY, chain.confirmed[1].0);
        chain.uncles.insert(uncle_hash, uncle);
        let carrier = chain.confirmed[3].0;
        chain.confirmed[3].1.uncles = vec![uncle_hash];
        chain.confirmed[3].1.weak_count = 7;
        let weak = |owner: KeyHash, nonce: u32| {
            let mut weak = test_weak_share_on(BlockHash::all_zeros(), nonce);
            weak.header.miner_address = ShareOwner::CashP2pkh(owner);
            weak
        };
        let carried: Vec<_> = [KEY, KEY, OTHER, KEY, KEY, OTHER, KEY]
            .into_iter()
            .zip(0..)
            .map(|(owner, nonce)| weak(owner, nonce))
            .collect();
        chain.summaries.insert(carrier, WeakSummary::of(&carried));
    }
    let mut work = counted(&chain);
    assert_eq!(work.worth(&UNCLE_KEY), 1);
    assert_eq!(work.worth(&KEY), 5);
    assert_eq!(work.worth(&OTHER), 3 + 2);
    // They leave the week as they came.
    work.count(&store(&chain), 1, 3, Change::Remove).unwrap();
    assert_eq!(work.worth(&UNCLE_KEY), 0);
    assert_eq!(work.worth(&KEY), 0);
    assert_eq!(work.worth(&OTHER), 0);
}

/// A share mined above its minimum is worth the weak shares its own work
/// holds.
#[test]
fn a_heavier_share_is_worth_more() {
    let chain = Arc::new(Mutex::new(Chain::default()));
    chain.lock().unwrap().grow(OTHER, 1, 0);
    chain.lock().unwrap().grow(KEY, 1 + WORK_DEPTH, 0);
    // 256 times the work of the minimum.
    let heavy = CompactTarget::from_consensus(0x1a00_ffff);
    let expected = {
        let mut chain = chain.lock().unwrap();
        chain.confirmed[1].1.bits = heavy;
        let parent = chain.confirmed[0].1.clone();
        target_work(Target::from_compact(heavy)) / weak_work(&parent, ceiling())
    };
    assert!(expected >= 256, "{expected}");
    assert_eq!(u128::from(counted(&chain).worth(&KEY)), expected);
}

/// A share of a chain with no share keys earns no ticket.
#[test]
fn a_bitcoin_share_has_no_key() {
    let chain = Arc::new(Mutex::new(Chain::default()));
    chain.lock().unwrap().grow(KEY, 3 + WORK_DEPTH, 0);
    let bitcoin = TestShareBlockBuilder::new().build().header.miner_address;
    chain.lock().unwrap().confirmed[1].1.miner_address = bitcoin;
    let work = counted(&chain);
    assert_eq!(work.worth(&KEY), 1);
    assert_eq!(work.keys().count(), 1);
}

#[test]
fn an_error_leaves_the_count_as_it_was() {
    let chain = Arc::new(Mutex::new(Chain::default()));
    chain.lock().unwrap().grow(KEY, 5 + WORK_DEPTH, 0);
    let mut work = counted(&chain);
    let mut broken = MockChainStoreHandle::default();
    broken
        .expect_get_tip_height()
        .returning(|| Ok(Some(50 + WORK_DEPTH)));
    broken
        .expect_get_confirmed_at_height()
        .returning(|_| Err(StoreError::NotFound("gone".to_string())));
    assert!(work.refresh(&broken).is_err());
    assert!(work.is_ready());
    assert_eq!(work.worth(&KEY), 4);
}
