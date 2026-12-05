// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Mining on the current chain: which window shares a Bitcoin Cash block
//! pays.
//!
//! A block pays a window share only for work on its own BCH chain, give or
//! take one block. The paying block's chain is the one ending at its BCH
//! prev, the block its header builds on. A share is paid when its own BCH
//! prev is on that chain, or is a child of a block on it: a block that lost
//! an orphan race, or the block after the paying block's prev when the paying
//! share's template lagged. A share on a fork two or more blocks off the chain
//! earns nothing, though it keeps its place and its work in the window, so
//! the window's size does not depend on which shares are paid (V16,
//! `docs/sharechain/current-chain.md`).
//!
//! Shares are placed with the BCH headers a node knows. A share's body is
//! stored only once its BCH prev is known, and the headers a share needs
//! travel with it (`shares::bch_carried_headers`), so every node that
//! validated a window knows the same places and pays the same shares.
//!
//! A share whose bitcoin header found a block is paid only by a block whose
//! chain holds that block (`BCH_FOUND_BLOCK_RULE_TAG`). The share found a
//! block when its hash meets the nBits Bitcoin Cash requires of a block on
//! its BCH prev ([`BchProof::found_block`]), whatever nBits its miner wrote.
//! A block withheld, invalid on Bitcoin Cash or orphaned never joins the
//! chain later blocks build on, so its share earns nothing in their payouts,
//! while an honest block's share is paid by every block built after it. The
//! share keeps its place and its work in the window, like a share off the
//! chain. This is what lets a node credit a Coinbase-Only declaration, whose
//! transactions it never sees: if they make the block invalid, the share
//! that found it earns nothing.

use crate::shares::bch_headers::{BchHeaderRules, KnownBchHeader};
use bitcoin::block::Header;
use bitcoin::{BlockHash, CompactTarget, Target};

/// Where a known BCH block sits: its height and its parent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct BchPlace {
    pub(super) height: u32,
    pub(super) parent: BlockHash,
}

/// The BCH chain a paying block builds on, from its BCH prev down to the
/// lowest height a window needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PayingChain {
    /// Height of the paying block's BCH prev, `hashes[0]`.
    top_height: u32,
    /// The lowest height the walk was asked to reach.
    walked_to: u32,
    /// One block per height, from the top down.
    hashes: Vec<BlockHash>,
    /// A block above `walked_to` whose place is not known, where the walk
    /// had to stop short.
    missing: Option<BlockHash>,
}

impl PayingChain {
    /// Walk down from `top`, the paying block's BCH prev at `top_place`, to
    /// `low_height`. `place` gives a known block's place, or `None` for a
    /// block not known. A block not known at `low_height` ends the walk
    /// there: its known child names it, so the chain still holds its hash.
    /// One above `low_height` leaves the chain short of the heights the
    /// window needs, and is reported by [`Self::missing`]. The walk also
    /// ends at the chain's first block.
    pub(super) fn walk<E>(
        top: BlockHash,
        top_place: BchPlace,
        low_height: u32,
        mut place: impl FnMut(&BlockHash) -> Result<Option<BchPlace>, E>,
    ) -> Result<Self, E> {
        let mut hashes = vec![top];
        let mut current = top_place;
        let mut missing = None;
        while current.height > low_height && current.height > 0 {
            hashes.push(current.parent);
            match place(&current.parent)? {
                Some(parent) => current = parent,
                None => {
                    if current.height - 1 > low_height {
                        missing = Some(current.parent);
                    }
                    break;
                }
            }
        }
        Ok(Self {
            top_height: top_place.height,
            walked_to: low_height,
            hashes,
            missing,
        })
    }

    /// The block not known that stopped the walk above the height it was
    /// asked to reach, or `None` when the chain reaches that height. Which
    /// window shares a short chain pays depends on the headers this node
    /// happens to have, so such a chain must not decide a payout: the
    /// window waits for the header.
    pub(super) fn missing(&self) -> Option<&BlockHash> {
        self.missing.as_ref()
    }

    /// Whether this chain, walked down to `low_height` or lower, is the one
    /// a block on `top` pays from.
    pub(super) fn serves(&self, top: &BlockHash, low_height: u32) -> bool {
        self.hashes[0] == *top && self.walked_to <= low_height
    }

    /// The block on this chain at `height`, if the chain reaches it.
    fn hash_at(&self, height: u32) -> Option<&BlockHash> {
        let depth = self.top_height.checked_sub(height)?;
        self.hashes.get(usize::try_from(depth).ok()?)
    }

    /// Whether this chain pays a share building on `prev`, which sits at
    /// `place`: `prev` is on the chain, or its parent is.
    pub(super) fn pays(&self, prev: &BlockHash, place: &BchPlace) -> bool {
        self.hash_at(place.height) == Some(prev)
            || place
                .height
                .checked_sub(1)
                .and_then(|height| self.hash_at(height))
                == Some(&place.parent)
    }

    /// Whether `block` is on this chain at `height`.
    pub(super) fn holds(&self, block: &BlockHash, height: u32) -> bool {
        self.hash_at(height) == Some(block)
    }

    /// The blocks on this chain, top first.
    pub(super) fn hashes(&self) -> &[BlockHash] {
        &self.hashes
    }
}

/// What a share's bitcoin header shows of the block it may have found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct BchProof {
    /// The header's hash: the block, if the share found one.
    pub(super) block: BlockHash,
    /// The header's time, which on a test network picks the nBits required.
    time: u32,
    /// The nBits the miner wrote, the target only where this node does not
    /// check nBits.
    bits: CompactTarget,
}

impl BchProof {
    /// The proof `header` shows.
    pub(super) fn of(header: &Header) -> Self {
        Self {
            block: header.block_hash(),
            time: header.time,
            bits: header.bits,
        }
    }

    /// Whether the header found a block on `parent`: its hash meets the
    /// nBits Bitcoin Cash requires of a block there at its time.
    ///
    /// The nBits the miner wrote counts only where `rules` do not check
    /// nBits (scalenet). Anywhere else a miner writing harder nBits would
    /// make the block invalid and still not count as having found it.
    pub(super) fn found_block(&self, rules: &BchHeaderRules, parent: &KnownBchHeader) -> bool {
        let bits = rules.required_bits(parent, self.time).unwrap_or(self.bits);
        Target::from_compact(bits).is_met_by(self.block)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitcoin::hashes::Hash;
    use std::collections::HashMap;

    fn hash(tag: u8) -> BlockHash {
        BlockHash::from_byte_array([tag; 32])
    }

    /// The paying chain 1 <- 2 <- 3 <- 4, heights 0 to 3, paid from 4, with
    /// blocks off it: 12 a sibling of 3, 13 a child of 12, 15 a child of 4
    /// and 16 a child of 15.
    fn tree() -> HashMap<BlockHash, BchPlace> {
        let place = |height, parent| BchPlace {
            height,
            parent: hash(parent),
        };
        HashMap::from([
            (hash(1), place(0, 0)),
            (hash(2), place(1, 1)),
            (hash(3), place(2, 2)),
            (hash(4), place(3, 3)),
            (hash(12), place(2, 2)),
            (hash(13), place(3, 12)),
            (hash(15), place(4, 4)),
            (hash(16), place(5, 15)),
        ])
    }

    fn walk(tree: &HashMap<BlockHash, BchPlace>, top: u8, low_height: u32) -> PayingChain {
        PayingChain::walk(hash(top), tree[&hash(top)], low_height, |block| {
            Ok::<_, ()>(tree.get(block).copied())
        })
        .unwrap()
    }

    #[test]
    fn a_block_pays_its_chain_and_one_block_off_it() {
        let tree = tree();
        let chain = walk(&tree, 4, 0);
        let pays = |tag| chain.pays(&hash(tag), &tree[&hash(tag)]);

        assert!(pays(1) && pays(2) && pays(3) && pays(4), "on the chain");
        assert!(pays(12), "a sibling of a block on the chain");
        assert!(pays(15), "the block after the paying prev");
        assert!(!pays(13), "two blocks off the chain");
        assert!(!pays(16), "two blocks past the paying prev");
    }

    #[test]
    fn the_walk_stops_at_the_lowest_height_asked_for() {
        let tree = tree();
        let chain = walk(&tree, 4, 2);

        assert_eq!(chain.hashes(), [hash(4), hash(3)]);
        assert!(chain.serves(&hash(4), 2));
        assert!(chain.serves(&hash(4), 3));
        assert!(!chain.serves(&hash(4), 1));
        assert!(!chain.serves(&hash(3), 2));
    }

    /// A block not known at the lowest height asked for still ends a
    /// complete chain: its known child names it.
    #[test]
    fn a_block_not_known_at_the_lowest_height_ends_a_complete_chain() {
        let mut tree = tree();
        tree.remove(&hash(2));
        let chain = walk(&tree, 4, 1);

        assert_eq!(chain.hashes(), [hash(4), hash(3), hash(2)]);
        assert_eq!(chain.missing(), None);
        assert!(chain.serves(&hash(4), 1));
        assert!(chain.pays(&hash(3), &tree[&hash(3)]));
        assert!(chain.pays(&hash(12), &tree[&hash(12)]));
    }

    /// A block not known above the lowest height asked for leaves the chain
    /// short, though blocks below it are known: the walk reports it instead
    /// of deciding with what it reached.
    #[test]
    fn a_block_not_known_above_the_lowest_height_is_reported() {
        let mut tree = tree();
        tree.remove(&hash(2));
        let chain = walk(&tree, 4, 0);

        assert_eq!(chain.hashes(), [hash(4), hash(3), hash(2)]);
        assert_eq!(chain.missing(), Some(&hash(2)));
    }

    #[test]
    fn the_walk_ends_at_the_first_block() {
        let tree = tree();
        let chain = walk(&tree, 2, 0);

        assert_eq!(chain.hashes(), [hash(2), hash(1)]);
    }

    #[test]
    fn a_failed_read_fails_the_walk() {
        let tree = tree();
        let failed = PayingChain::walk(hash(4), tree[&hash(4)], 0, |_| Err("read failed"));

        assert_eq!(failed, Err("read failed"));
    }
}
