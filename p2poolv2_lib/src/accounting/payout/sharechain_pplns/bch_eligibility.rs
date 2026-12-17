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
use bitcoin::hashes::Hash;
use bitcoin::{BlockHash, CompactTarget, Target};
use std::collections::HashMap;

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

/// The tip of a window's main chain: of the chains ending at a block in
/// `work`, each walked down to `low_height`, the one with the most work on
/// it. On a tie the higher tip wins, then the tip whose hash is smaller in
/// internal byte order. `None` when `work` is empty.
///
/// `work` gives the work of the window entries building on each block, and
/// a chain holds that work when it pays the block ([`PayingChain::pays`]):
/// the block is on it, or its parent is. `place` gives the place of a block
/// above `low_height` and fails for a block not known. A block at
/// `low_height` is named by its child and need not be known, as in
/// [`PayingChain::walk`].
///
/// One walk of the block tree. For a block `c` with work `w(c)`, let `s(c)`
/// be `w(c)` plus the work of its children. The work on the chain ending at
/// `c` is `s(c)` at the lowest height, and `A(parent(c)) + s(c) - w(c)`
/// above it: every block on the chain adds its children's work, and the
/// child the chain goes through is already counted as a block on it.
pub(super) fn main_chain_tip<E>(
    work: &HashMap<BlockHash, u128>,
    low_height: u32,
    mut place: impl FnMut(&BlockHash) -> Result<BchPlace, E>,
) -> Result<Option<BlockHash>, E> {
    //* The tree under the blocks in `work`: each block's height, and its
    //* parent while above `low_height`, where a chain ends.
    let mut tree: HashMap<BlockHash, (u32, Option<BlockHash>)> = HashMap::new();
    for top in work.keys() {
        if tree.contains_key(top) {
            continue;
        }
        let mut hash = *top;
        let mut current = place(&hash)?;
        loop {
            if current.height <= low_height || current.height == 0 {
                tree.insert(hash, (current.height, None));
                break;
            }
            tree.insert(hash, (current.height, Some(current.parent)));
            let parent_height = current.height - 1;
            hash = current.parent;
            if tree.contains_key(&hash) {
                break;
            }
            if parent_height <= low_height {
                tree.insert(hash, (parent_height, None));
                break;
            }
            current = place(&hash)?;
        }
    }

    let work_on = |hash: &BlockHash| work.get(hash).copied().unwrap_or(0);
    let mut spread: HashMap<BlockHash, u128> = HashMap::with_capacity(tree.len());
    for (hash, (_, parent)) in &tree {
        let own = work_on(hash);
        let entry = spread.entry(*hash).or_default();
        *entry = entry.saturating_add(own);
        if let Some(parent) = parent {
            let entry = spread.entry(*parent).or_default();
            *entry = entry.saturating_add(own);
        }
    }

    let mut by_height: Vec<(u32, BlockHash)> = tree
        .iter()
        .map(|(hash, (height, _))| (*height, *hash))
        .collect();
    by_height.sort_unstable();
    let mut on_chain: HashMap<BlockHash, u128> = HashMap::with_capacity(tree.len());
    for (_, hash) in &by_height {
        let spread_here = spread.get(hash).copied().unwrap_or(0);
        let chain_work = match tree[hash].1 {
            Some(parent) => {
                on_chain[&parent].saturating_add(spread_here.saturating_sub(work_on(hash)))
            }
            None => spread_here,
        };
        on_chain.insert(*hash, chain_work);
    }

    Ok(work.keys().copied().max_by(|first, second| {
        on_chain[first]
            .cmp(&on_chain[second])
            .then(tree[first].0.cmp(&tree[second].0))
            .then(second.to_byte_array().cmp(&first.to_byte_array()))
    }))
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

    fn main_tip(
        tree: &HashMap<BlockHash, BchPlace>,
        work: &[(u8, u128)],
        low_height: u32,
    ) -> Result<Option<BlockHash>, &'static str> {
        let work: HashMap<BlockHash, u128> = work
            .iter()
            .map(|(tag, amount)| (hash(*tag), *amount))
            .collect();
        main_chain_tip(&work, low_height, |block| {
            tree.get(block).copied().ok_or("not known")
        })
    }

    /// The fork 12 <- 13 holds 5 against 4 on the chain's top: 13 is the
    /// main chain's tip. One unit more on 4 than on 13 makes 4 the tip.
    #[test]
    fn the_main_chain_holds_the_most_work() {
        let tree = tree();

        assert_eq!(main_tip(&tree, &[(13, 5), (4, 4)], 1), Ok(Some(hash(13))));
        assert_eq!(main_tip(&tree, &[(13, 5), (4, 6)], 1), Ok(Some(hash(4))));
    }

    /// Equal work at one height: the tip whose hash is smaller in internal
    /// byte order wins, here 4 against 13.
    #[test]
    fn equal_work_at_one_height_goes_to_the_smaller_hash() {
        let tree = tree();

        assert_eq!(main_tip(&tree, &[(13, 5), (4, 5)], 1), Ok(Some(hash(4))));
    }

    /// Two tips with equal work at one height, whose first and last bytes
    /// sort opposite ways: the tip smaller in internal byte order wins,
    /// though it is the larger one as displayed (bytes reversed).
    #[test]
    fn the_hash_tie_break_reads_internal_byte_order() {
        let mut low_first = [0x80; 32];
        low_first[0] = 0x01;
        low_first[31] = 0xff;
        let mut high_first = [0x80; 32];
        high_first[0] = 0xff;
        high_first[31] = 0x01;
        let low_first = BlockHash::from_byte_array(low_first);
        let high_first = BlockHash::from_byte_array(high_first);
        let tree = HashMap::from([
            (
                low_first,
                BchPlace {
                    height: 1,
                    parent: hash(1),
                },
            ),
            (
                high_first,
                BchPlace {
                    height: 1,
                    parent: hash(1),
                },
            ),
        ]);
        let work = HashMap::from([(low_first, 5), (high_first, 5)]);

        let tip = main_chain_tip(&work, 0, |block| {
            tree.get(block).copied().ok_or("not known")
        });

        assert!(high_first.to_string() < low_first.to_string());
        assert_eq!(tip, Ok(Some(low_first)));
    }

    /// Work one block off a chain counts towards it: the chain ending at 16
    /// holds 16, 15 on it and 12 beside 3, 7 in all, as does the chain
    /// ending at 15, which holds 16 as its child; the higher tip, 16, wins.
    /// The chain ending at 12 holds only its own 2.
    #[test]
    fn work_one_block_off_a_chain_counts_and_a_tie_goes_to_the_higher_tip() {
        let tree = tree();

        assert_eq!(
            main_tip(&tree, &[(15, 2), (12, 2), (16, 3)], 1),
            Ok(Some(hash(16)))
        );
    }

    #[test]
    fn no_work_has_no_main_chain() {
        let tree = tree();

        assert_eq!(main_tip(&tree, &[], 0), Ok(None));
    }

    /// A block not known above the lowest height fails the search, as it
    /// leaves the paying chain short; one at the lowest height is named by
    /// its child and ends the chain.
    #[test]
    fn a_block_not_known_fails_the_search_only_above_the_lowest_height() {
        let mut tree = tree();
        tree.remove(&hash(12));

        assert_eq!(main_tip(&tree, &[(13, 5), (4, 4)], 1), Err("not known"));
        assert_eq!(main_tip(&tree, &[(13, 5), (4, 4)], 2), Ok(Some(hash(13))));
    }

    #[test]
    fn a_failed_read_fails_the_walk() {
        let tree = tree();
        let failed = PayingChain::walk(hash(4), tree[&hash(4)], 0, |_| Err("read failed"));

        assert_eq!(failed, Err("read failed"));
    }
}
