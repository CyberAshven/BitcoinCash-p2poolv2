// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What the API and the dashboard keep of the pool's blocks between requests.
//! A page that loads again every few seconds asks for the same blocks each time.

use super::block_effort::EffortAveragesCache;
use bitcoin::BlockHash;
use p2poolv2_lib::shares::chain::chain_store_handle::ChainStoreHandle;
use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

/// Shared by every route that shows the pool's blocks.
#[derive(Default)]
pub(crate) struct FoundBlockCache {
    pub(crate) effort_averages: EffortAveragesCache,
    pub(crate) coinbase_tags: CoinbaseTagCache,
}

/// Tags kept at most: a month has about 4,300 blocks, whoever found them.
const MOST_TAGS: usize = 10_000;

/// The coinbase tags of the pool's blocks, by the share that carried each.
///
/// Reading one takes the block's whole coinbase, which grows with the miners it
/// pays, and the Blocks chart counts those of a month. A tag never changes.
#[derive(Default)]
pub(crate) struct CoinbaseTagCache {
    kept: Mutex<HashMap<BlockHash, String>>,
}

impl CoinbaseTagCache {
    /// The tag of the block that `share_hash` carried. `None` when it has none
    /// or its coinbase cannot be read. That is not kept: the share's body may
    /// still arrive.
    pub(crate) fn tag(
        &self,
        chain_store_handle: &ChainStoreHandle,
        share_hash: &BlockHash,
    ) -> Option<String> {
        if let Some(tag) = self.lock().get(share_hash) {
            return Some(tag.clone());
        }
        let tag = chain_store_handle
            .get_share_coinbase_tag(share_hash)
            .ok()
            .flatten()?;
        let mut kept = self.lock();
        if kept.len() >= MOST_TAGS {
            kept.clear();
        }
        kept.insert(*share_hash, tag.clone());
        Some(tag)
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<BlockHash, String>> {
        self.kept.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitcoin::hashes::Hash;
    use p2poolv2_lib::test_utils::{TestShareBlockBuilder, setup_test_chain_store_handle};

    #[tokio::test]
    async fn a_tag_is_kept_and_one_that_cannot_be_read_is_looked_for_again() {
        let (chain, _store) = setup_test_chain_store_handle(true).await;
        let share = TestShareBlockBuilder::new().build();
        let share_hash = share.block_hash();
        let tag = share.coinbase_tag().expect("a built share has a tag");
        let tags = CoinbaseTagCache::default();

        assert_eq!(tags.tag(&chain, &share_hash), None);
        assert!(tags.lock().is_empty());
        chain.add_share_block(share).await.unwrap();

        assert_eq!(tags.tag(&chain, &share_hash), Some(tag.clone()));
        let (other_chain, _other_store) = setup_test_chain_store_handle(true).await;
        assert_eq!(tags.tag(&other_chain, &share_hash), Some(tag));
    }

    #[tokio::test]
    async fn a_full_cache_starts_anew() {
        let (chain, _store) = setup_test_chain_store_handle(true).await;
        let share = TestShareBlockBuilder::new().build();
        let share_hash = share.block_hash();
        chain.add_share_block(share).await.unwrap();
        let other = |number: usize| {
            let mut bytes = [0xee; 32];
            bytes[..8].copy_from_slice(&number.to_le_bytes());
            (BlockHash::from_byte_array(bytes), "other".to_string())
        };
        let tags = CoinbaseTagCache::default();

        tags.lock().extend((0..MOST_TAGS - 1).map(other));
        tags.tag(&chain, &share_hash).unwrap();
        assert_eq!(tags.lock().len(), MOST_TAGS);

        tags.lock().remove(&share_hash);
        tags.lock().extend([other(MOST_TAGS)]);
        tags.tag(&chain, &share_hash).unwrap();
        assert_eq!(tags.lock().len(), 1);
    }
}
