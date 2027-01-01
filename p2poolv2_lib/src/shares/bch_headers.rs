// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The Bitcoin Cash block headers a node knows, and the check a header from
//! a peer passes before it becomes known.
//!
//! This is the first part of mining on the current chain (V16,
//! `docs/sharechain/current-chain.md`): a share will be paid only for work on
//! the BCH chain its paying share extends, give or take one block, and nodes
//! place shares on that chain with headers they all know. A known header
//! either came from this node's own BCHN or passed [`BchHeaderRules::check`]:
//!
//! - it links to a known header, its parent;
//! - its hash meets its own nBits;
//! - its nBits is exactly what BCHN requires after that parent
//!   (`GetNextWorkRequired` in BCHN's `src/pow.cpp`): aserti3-2d from the
//!   network's anchor ([`BchAsert::next_bits`]), the proof-of-work limit for
//!   a test network block dated more than twice its interval after its
//!   parent, or the parent's nBits on regtest, which never retargets;
//! - it is dated at most two hours ahead of this node's clock, BCHN's
//!   `MAX_FUTURE_BLOCK_TIME`. Under aserti3-2d every block's nBits depends on
//!   timestamps, so without the limit a made-up branch could date its blocks
//!   to ease its nBits.
//!
//! A header that passes cost a full block of real proof of work. It does not
//! prove a valid body exists, which the payout rule does not need. Unlike
//! [`BchAsert::check_header_bits`], which has only a header and its height
//! and so allows a band, this check has the parent and requires the exact
//! nBits.
//!
//! Each known header carries its place in CHIP-2025-03's ticks, as BCHN keeps
//! it in its block index: its ticks, its parent's ticks plus its parent's
//! next interval, and the interval of a block built on it, which its own
//! median time past (it and its ten ancestors) decides against the network's
//! timed switches ([`TickSchedule::next_interval`]). A header gets them when
//! it becomes known, from its parent and ancestors, so every node that knows
//! a branch gives its blocks the same ticks and the same required nBits, and
//! a reorg onto a branch that switched at another block follows that branch.
//! Where fewer than ten ancestors are known, as for the oldest headers of a
//! new store, the network's pinned switches answer by height.
//!
//! Scalenet has no ASERT anchor here (see [`BchAsert::for_network`]), so its
//! headers are checked for linkage, proof of work and time, not exact nBits.

use super::bch_asert::{
    BCH_BLOCK_SPACING, BCH_MAX_FUTURE_BLOCK_TIME, BCH_POW_LIMIT_BITS, BchAsert, MEDIAN_TIME_SPAN,
    TickInfo, TickSchedule, U256, bch_pow_limit, divides_600, max_block_time, median_time_past,
    regtest_pow_limit, set_compact,
};
use crate::config::BitcoinCashNetwork;
use bitcoin::block::Header;
use bitcoin::consensus::{Decodable, Encodable};
use bitcoin::{BlockHash, CompactTarget, Target};

/// Protocol tag segment for mining on the current chain: Bitcoin Cash
/// headers travel with shares, and a share is paid only for work on the
/// paying share's BCH chain or one block off it.
///
/// `-ticks`: each known header carries its CHIP-2025-03 ticks and next
/// interval, worked out from its own branch's median time past as BCHN
/// does, and the nBits a header from a peer must carry and the nBits that
/// size a payout window follow them. `docs/sharechain/rule-history.md` lists
/// the earlier segment.
pub const BCH_CURRENT_CHAIN_RULE_TAG: &str = "bch-prev-1off-ticks";

/// BCHN's `MAX_FUTURE_BLOCK_TIME` before CHIP-2025-03: a block may be
/// dated at most two hours ahead of the node's clock. Once a block's parent
/// has a one-minute next interval the limit is twelve minutes, with a
/// transition floor ([`max_block_time`]).
pub const MAX_FUTURE_BLOCK_TIME: u32 = BCH_MAX_FUTURE_BLOCK_TIME as u32;

/// A Bitcoin Cash block header this node knows, with its height and its
/// place in CHIP-2025-03's ticks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KnownBchHeader {
    /// Height of the block in its chain.
    pub height: u32,
    /// The 80-byte header.
    pub header: Header,
    /// The block's ticks: its parent's ticks plus its parent's next
    /// interval, 0 for the chain's first block.
    pub ticks: i64,
    /// The target interval, in ticks, of a block built on this one.
    pub next_interval: i64,
}

impl KnownBchHeader {
    /// The block's hash.
    pub fn block_hash(&self) -> BlockHash {
        self.header.block_hash()
    }

    /// The block's ticks and the interval of a block built on it.
    pub fn tick_info(&self) -> TickInfo {
        TickInfo {
            ticks: self.ticks,
            next_interval: self.next_interval,
        }
    }
}

impl Encodable for KnownBchHeader {
    fn consensus_encode<W: bitcoin::io::Write + ?Sized>(
        &self,
        writer: &mut W,
    ) -> Result<usize, bitcoin::io::Error> {
        Ok(self.height.consensus_encode(writer)?
            + self.header.consensus_encode(writer)?
            + self.ticks.consensus_encode(writer)?
            + self.next_interval.consensus_encode(writer)?)
    }
}

impl Decodable for KnownBchHeader {
    fn consensus_decode<R: bitcoin::io::Read + ?Sized>(
        reader: &mut R,
    ) -> Result<Self, bitcoin::consensus::encode::Error> {
        let known = Self {
            height: u32::consensus_decode(reader)?,
            header: Header::consensus_decode(reader)?,
            ticks: i64::consensus_decode(reader)?,
            next_interval: i64::consensus_decode(reader)?,
        };
        if known.ticks < 0 || !divides_600(known.next_interval) {
            return Err(bitcoin::consensus::encode::Error::ParseFailed(
                "known header ticks or interval outside CHIP-2025-03's range",
            ));
        }
        Ok(known)
    }
}

/// The times a median time past of a block dated `time` on `parent` reads:
/// `time`, then `parent`'s and those of its ancestors that `known` finds,
/// newest first, at most [`MEDIAN_TIME_SPAN`].
pub fn median_times_on(
    time: u32,
    parent: &KnownBchHeader,
    known: impl Fn(&BlockHash) -> Option<KnownBchHeader>,
) -> Vec<u32> {
    let mut times = Vec::with_capacity(MEDIAN_TIME_SPAN);
    times.push(time);
    let mut current = Some(*parent);
    while let Some(header) = current {
        times.push(header.header.time);
        if times.len() == MEDIAN_TIME_SPAN || header.height == 0 {
            break;
        }
        current = known(&header.header.prev_blockhash);
    }
    times
}

/// Why a header from a peer is not known.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BchHeaderError {
    /// The header does not name `parent` as its previous block.
    #[error("header {header} does not build on {parent}")]
    NotChild {
        header: BlockHash,
        parent: BlockHash,
    },
    /// The header's hash does not meet its own nBits.
    #[error("header {0} does not meet its own nBits")]
    ProofOfWork(BlockHash),
    /// The header's nBits is not the one Bitcoin Cash requires.
    #[error("header {header} has nBits {declared:#010x}, Bitcoin Cash requires {required:#010x}")]
    Bits {
        header: BlockHash,
        declared: u32,
        required: u32,
    },
    /// The header is dated too far ahead of this node's clock: after
    /// `max_time`, the latest time a block on its parent may carry at `now`.
    #[error(
        "header {header} is dated {time}, after {max_time}, the latest a block on its parent may carry at {now}"
    )]
    TooFarAhead {
        header: BlockHash,
        time: u32,
        max_time: i64,
        now: u32,
    },
    /// The parent is at the highest height a `u32` holds.
    #[error("header {0} is above the highest height")]
    Height(BlockHash),
}

/// Which times a block on a known parent may carry its nBits under a test
/// network's minimum-difficulty rule (`fPowAllowMinDifficultyBlocks` in
/// BCHN). The mark is the parent's time plus twice its next interval
/// ([`TickInfo::min_difficulty_gap`]): a block dated up to it must carry the
/// nBits ASERT requires, and one dated after it the proof-of-work limit's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MinDifficultyMark {
    /// ASERT's nBits: valid in a block dated up to and including the mark.
    Until(u32),
    /// The proof-of-work limit's nBits: valid only in a block dated after
    /// the mark.
    After(u32),
}

impl MinDifficultyMark {
    /// Whether a block dated `time` may carry these nBits.
    pub fn allows(&self, time: u32) -> bool {
        match *self {
            Self::Until(mark) => time <= mark,
            Self::After(mark) => time > mark,
        }
    }

    /// The time nearest to `time` that these nBits allow: `time` itself, the
    /// mark, or the second after it.
    pub fn nearest_allowed(&self, time: u32) -> u32 {
        match *self {
            Self::Until(mark) => time.min(mark),
            Self::After(mark) => time.max(mark.saturating_add(1)),
        }
    }
}

/// How a network sets each block's nBits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BitsRule {
    /// aserti3-2d from the network's anchor.
    Asert(BchAsert),
    /// Regtest never retargets: every block repeats its parent's nBits.
    Parent,
    /// No anchor is known here (scalenet): nBits is not checked.
    Unchecked,
}

/// The header rules of one Bitcoin Cash network.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BchHeaderRules {
    bits: BitsRule,
    /// The easiest target a block's nBits may give (BCHN's `powLimit`).
    pow_limit: U256,
    /// The network's block intervals (CHIP-2025-03).
    tick_schedule: TickSchedule,
}

impl BchHeaderRules {
    /// The rules of `network`.
    pub fn for_network(network: BitcoinCashNetwork) -> Self {
        let bits = match (network, BchAsert::for_network(network)) {
            (_, Some(asert)) => BitsRule::Asert(asert),
            (BitcoinCashNetwork::Regtest, None) => BitsRule::Parent,
            (_, None) => BitsRule::Unchecked,
        };
        let pow_limit = match network {
            BitcoinCashNetwork::Regtest => regtest_pow_limit(),
            _ => bch_pow_limit(),
        };
        Self {
            bits,
            pow_limit,
            tick_schedule: TickSchedule::for_network(network),
        }
    }

    /// The network's block intervals.
    pub fn tick_schedule(&self) -> TickSchedule {
        self.tick_schedule
    }

    /// `header` as a known header at `height` on `parent`: its ticks follow
    /// the parent's, and its next interval is the one its median time past
    /// reaches. `known` finds the parent's ancestors; with fewer than ten of
    /// them known the pins decide the next interval by height.
    pub fn known_on(
        &self,
        header: Header,
        parent: &KnownBchHeader,
        known: impl Fn(&BlockHash) -> Option<KnownBchHeader>,
    ) -> Option<KnownBchHeader> {
        let height = parent.height.checked_add(1)?;
        let times = median_times_on(header.time, parent, known);
        let tick_info = self
            .tick_schedule
            .tick_info_on(parent.tick_info(), height, &times);
        Some(KnownBchHeader {
            height,
            header,
            ticks: tick_info.ticks,
            next_interval: tick_info.next_interval,
        })
    }

    /// Whether a block at `height` can have `ticks`: each block adds 1 to
    /// 600, and every block up to the ASERT anchor 600. Above the anchor
    /// [`Self::required_bits`] gives no nBits for ticks below the anchor's,
    /// so it cannot refute them.
    pub fn possible_ticks(&self, height: u32, ticks: i64) -> bool {
        let blocks = i64::from(height);
        let least = match self.bits {
            BitsRule::Asert(asert) if height >= asert.anchor_height => {
                asert.anchor_ticks() + blocks - i64::from(asert.anchor_height)
            }
            BitsRule::Asert(_) | BitsRule::Parent | BitsRule::Unchecked => blocks,
        };
        (least..=blocks * BCH_BLOCK_SPACING).contains(&ticks)
    }

    /// The nBits Bitcoin Cash requires of a block on `parent` dated
    /// `header_time`, or `None` where this node does not check it.
    ///
    /// The tick difference from the anchor and the new block's interval are
    /// the parent's own, and a test network block may take the proof-of-work
    /// limit when dated more than twice that interval after the parent.
    pub fn required_bits(
        &self,
        parent: &KnownBchHeader,
        header_time: u32,
    ) -> Option<CompactTarget> {
        match self.bits {
            BitsRule::Asert(asert) => {
                if asert.allow_pow_limit
                    && header_time
                        > parent
                            .header
                            .time
                            .saturating_add(parent.tick_info().min_difficulty_gap())
                {
                    return Some(CompactTarget::from_consensus(BCH_POW_LIMIT_BITS));
                }
                asert.next_bits(parent.tick_info(), parent.header.time)
            }
            BitsRule::Parent => Some(parent.header.bits),
            BitsRule::Unchecked => None,
        }
    }

    /// Which side of the minimum-difficulty mark nBits `bits` on `parent`
    /// belong to ([`MinDifficultyMark`]), by [`Self::required_bits`] at the
    /// mark and a second after it. `None` where the two are the same nBits,
    /// so the time does not matter: mainnet, regtest, which never retargets,
    /// and a parent whose ASERT target is already the limit; also where this
    /// node does not check nBits (scalenet) and for nBits that are neither.
    pub fn min_difficulty_mark(
        &self,
        parent: &KnownBchHeader,
        bits: CompactTarget,
    ) -> Option<MinDifficultyMark> {
        let mark = parent
            .header
            .time
            .saturating_add(parent.tick_info().min_difficulty_gap());
        let until = self.required_bits(parent, mark)?;
        let after = self.required_bits(parent, mark.saturating_add(1))?;
        if until == after {
            None
        } else if bits == until {
            Some(MinDifficultyMark::Until(mark))
        } else if bits == after {
            Some(MinDifficultyMark::After(mark))
        } else {
            None
        }
    }

    /// The nBits that sizes a payout window paid by a block on `parent`: the
    /// nBits Bitcoin Cash requires of `parent`'s next block, or `None` where
    /// this node does not check nBits (scalenet).
    ///
    /// Unlike [`Self::required_bits`] it leaves out the test networks'
    /// minimum-difficulty rule, which depends on the paying block's own time:
    /// a block dated late may take the proof-of-work limit, and a window
    /// sized by that would fall back to its share cap. Every node computes
    /// the same nBits from the same known parent, so no miner can choose it.
    pub fn sizing_bits(&self, parent: &KnownBchHeader) -> Option<CompactTarget> {
        match self.bits {
            BitsRule::Asert(asert) => asert.next_bits(parent.tick_info(), parent.header.time),
            BitsRule::Parent => Some(parent.header.bits),
            BitsRule::Unchecked => None,
        }
    }

    /// The latest time a block on `parent` may carry at `now` (seconds since
    /// the epoch), as BCHN's `MaxTime` decides it: two hours ahead before
    /// CHIP-2025-03, and once `parent` has a one-minute next interval twelve
    /// minutes ahead, or up to two hours ahead and one second past the
    /// parent's median time past while that is more than twelve minutes
    /// ahead ([`max_block_time`]). `known` finds the parent's ancestors, for
    /// its median time past.
    pub fn max_time_on(
        &self,
        parent: &KnownBchHeader,
        known: impl Fn(&BlockHash) -> Option<KnownBchHeader>,
        now: u32,
    ) -> i64 {
        let faster_blocks = parent.next_interval < BCH_BLOCK_SPACING;
        let mut times = Vec::with_capacity(MEDIAN_TIME_SPAN);
        let mut current = Some(*parent);
        while let Some(header) = current {
            times.push(header.header.time);
            if times.len() == MEDIAN_TIME_SPAN || header.height == 0 {
                break;
            }
            current = known(&header.header.prev_blockhash);
        }
        let parent_median_time_past =
            median_time_past(&times).unwrap_or_else(|| i64::from(parent.header.time));
        max_block_time(faster_blocks, parent_median_time_past, i64::from(now))
    }

    /// Check `header` from a peer against its known `parent`, at `now`
    /// (seconds since the epoch), and return it as known. `known` finds the
    /// parent's ancestors, for the header's median time past and for the
    /// latest time it may carry ([`Self::max_time_on`]).
    pub fn check(
        &self,
        header: &Header,
        parent: &KnownBchHeader,
        known: impl Fn(&BlockHash) -> Option<KnownBchHeader>,
        now: u32,
    ) -> Result<KnownBchHeader, BchHeaderError> {
        let hash = header.block_hash();
        if header.prev_blockhash != parent.block_hash() {
            return Err(BchHeaderError::NotChild {
                header: hash,
                parent: parent.block_hash(),
            });
        }
        let max_time = self.max_time_on(parent, &known, now);
        if i64::from(header.time) > max_time {
            return Err(BchHeaderError::TooFarAhead {
                header: hash,
                time: header.time,
                max_time,
                now,
            });
        }
        if let Some(required) = self.required_bits(parent, header.time)
            && header.bits != required
        {
            return Err(BchHeaderError::Bits {
                header: hash,
                declared: header.bits.to_consensus(),
                required: required.to_consensus(),
            });
        }
        if !meets_own_bits(header, self.pow_limit) {
            return Err(BchHeaderError::ProofOfWork(hash));
        }
        self.known_on(*header, parent, known)
            .ok_or(BchHeaderError::Height(hash))
    }
}

/// True when the header's hash meets its nBits, and the nBits is a valid
/// target no easier than the network's proof-of-work limit, `pow_limit`.
fn meets_own_bits(header: &Header, pow_limit: U256) -> bool {
    let Some(target) = set_compact(header.bits.to_consensus()) else {
        return false;
    };
    if target > pow_limit {
        return false;
    }
    Target::from_compact(header.bits).is_met_by(header.block_hash())
}

#[cfg(test)]
pub(crate) mod tests;
