// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The share-version vote: how a later share-chain rule change activates on
//! a live Bitcoin Cash share chain, without a flag day on a fresh chain.
//!
//! The idea is P2Pool v1's (lessons doc, V17), reimplemented here: every
//! share says which rule version it follows (`version`) and which version
//! its node would like to follow (`desired_version`, the newest it
//! implements). A share may move to the next version only once most of the
//! work, measured long enough ago, wanted it:
//!
//! - **The rule.** A share's version is its parent's, or one more than its
//!   parent's when at least [`SHARE_VERSION_ACTIVATION_PERCENT`] (60%) of the
//!   work in the vote span desires that version or a newer one. The vote span
//!   is the oldest tenth of the [`SHARE_VERSION_VOTE_DEPTH`] shares below the
//!   parent (the shares from 23,328 to 25,920 below it), so the support was
//!   there about three days earlier and a short burst of hashrate cannot
//!   switch the chain. A switch needs a parent at least that high. A version
//!   is never lowered, and a node refuses a version newer than it implements
//!   ([`MAX_SUPPORTED_SHARE_VERSION`]). A share cannot desire a version below
//!   its own.
//! - **The policy.** A node produces the next version only when
//!   [`SHARE_VERSION_SWITCH_PERCENT`] (95%) of the work in the same span
//!   desires it, so the switch comes after nearly every node has upgraded
//!   and well inside what the rule allows. Nodes still on the old version
//!   then reject the new shares and should upgrade.
//!
//! Work is each share's own (`2^256 / (target + 1)` of its share target), as
//! the PPLNS window weighs it. Uncles are not counted.
//!
//! Version 1 is the rule set a share chain starts at, and version 2
//! ([`BCH_SHARE_VERSION_2`]) the first the vote can switch to. A share, an
//! uncle and a weak share are each held to the rules of the version in their
//! own header, whenever they are checked, so a node that syncs the chain
//! after a switch agrees with one that was there before it.

use super::bch_asert::U256;
use bitcoin::consensus::{Decodable, Encodable};
use bitcoin::{Target, Work};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The share rule version every Bitcoin Cash share chain starts at, which its
/// shares follow until a vote moves the chain on: the 2026-10-24 rule batch
/// on its fresh share chain.
pub const BCH_SHARE_VERSION: u32 = 1;

/// Share rule version 2, the first a vote can switch to. A share of it, or of
/// a newer version, follows every rule of version 1 with three changes:
///
/// - **Canonical targets.** Its `bits` and `wanted_bits` are each the
///   canonical compact form of a target above zero
///   (`shares::canonical_compact`).
/// - **A majority main chain.** When its own Bitcoin Cash chain holds less
///   than half of the window's work, its coinbase also pays the window's main
///   chain only if that chain holds more than half
///   (`PplnsWindow::paid_bch_prevs`). Version 1 pays the chain with the most
///   work, which can be less than half.
/// - **Token shares by their own block.** The nBits of a token share's block
///   are checked with the ticks of the Bitcoin Cash block it builds on, once
///   that block is known, and never with the switch heights a release pins
///   (`DefaultShareValidator::validate_token_share_asert`).
pub const BCH_SHARE_VERSION_2: u32 = 2;

/// Share rule version 3. A share of it, or of a newer version, follows every
/// rule of version 2 with one addition: it may set a limit on the length of
/// its own coinbase, for a miner that cannot read a longer one
/// (`shares::coinbase_limit`). The payees that do not fit are paid through
/// the payout tree, as in a token share, and a token share takes the lower of
/// both limits. Without a limit the share is as one of version 2.
pub const BCH_SHARE_VERSION_3: u32 = 3;

/// The first share rule version whose shares may carry transactions signed as
/// a line of text (`shares::bch_message_spend`), beside every rule before it.
///
/// It is written and tested but not in force:
/// [`MAX_SUPPORTED_SHARE_VERSION`] is below it, so no share desires it, no
/// vote can switch a chain to it and a share that claims it is refused.
pub const BCH_SHARE_VERSION_4: u32 = 4;

/// The newest share rule version this build implements, which its shares
/// desire. A later rule change raises it and keeps the old rules for shares
/// of the old version.
pub const MAX_SUPPORTED_SHARE_VERSION: u32 = BCH_SHARE_VERSION_3;

/// Shares below a parent that a vote reaches: three days of 10-second
/// shares, the span P2Pool v1 on Bitcoin Cash used (its `CHAIN_LENGTH`).
pub const SHARE_VERSION_VOTE_DEPTH: u32 = 3 * 24 * 60 * 60 / 10;

/// Shares whose votes count: the oldest tenth of the vote depth, 2,592.
pub const SHARE_VERSION_VOTE_SPAN: u32 = SHARE_VERSION_VOTE_DEPTH / 10;

/// Percent of the span's work that must desire the next version for a share
/// to switch to it: a share-chain rule.
pub const SHARE_VERSION_ACTIVATION_PERCENT: u32 = 60;

/// Percent of the span's work that must desire the next version before a
/// node produces it: node policy, not a rule.
pub const SHARE_VERSION_SWITCH_PERCENT: u32 = 95;

/// Name of the share-version rule in Bitcoin Cash protocol strings.
pub const BCH_SHARE_VERSION_RULE_TAG: &str = "version-vote";

/// The rule version a share follows and the one its node desires.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ShareVersion {
    /// The share-chain rule version this share follows.
    pub version: u32,
    /// The newest version the share's node implements: its vote.
    pub desired_version: u32,
}

impl ShareVersion {
    /// What this build's shares carry until a vote moves the chain on.
    pub const CURRENT: Self = Self {
        version: BCH_SHARE_VERSION,
        desired_version: MAX_SUPPORTED_SHARE_VERSION,
    };

    /// What every Bitcoin Cash genesis share carries: version 1, desiring
    /// version 1. A genesis share's hash names its share chain, so this stays
    /// the same however many versions a build implements.
    pub const GENESIS: Self = Self {
        version: BCH_SHARE_VERSION,
        desired_version: BCH_SHARE_VERSION,
    };

    /// Whether a share follows a version only a vote can bring in.
    ///
    /// The vote on such a share is checked before the share is stored or
    /// relayed, and on every uncle beside it. A share of version 1 or older is
    /// checked only when its own block is validated, as nodes that implement
    /// version 1 alone do: they store one that claims version 0, and accept a
    /// nephew naming it, so refusing either any earlier would split the chain
    /// before a vote carries.
    pub fn follows_a_voted_version(&self) -> bool {
        self.version > BCH_SHARE_VERSION
    }

    /// Whether a share may carry transactions signed as a line of text.
    pub fn carries_signed_lines(&self) -> bool {
        self.version >= BCH_SHARE_VERSION_4
    }
}

impl Default for ShareVersion {
    fn default() -> Self {
        Self::CURRENT
    }
}

impl Encodable for ShareVersion {
    fn consensus_encode<W: bitcoin::io::Write + ?Sized>(
        &self,
        writer: &mut W,
    ) -> Result<usize, bitcoin::io::Error> {
        Ok(self.version.consensus_encode(writer)?
            + self.desired_version.consensus_encode(writer)?)
    }
}

impl Decodable for ShareVersion {
    fn consensus_decode<R: bitcoin::io::Read + ?Sized>(
        reader: &mut R,
    ) -> Result<Self, bitcoin::consensus::encode::Error> {
        Ok(Self {
            version: u32::consensus_decode(reader)?,
            desired_version: u32::consensus_decode(reader)?,
        })
    }
}

/// The work in a vote span, by the version each share desires.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VersionTally {
    by_desired_version: BTreeMap<u32, U256>,
    total: U256,
}

impl VersionTally {
    /// Count one share: its work for the version it desires. Sums saturate,
    /// which no real span reaches.
    pub fn add(&mut self, desired_version: u32, work: Work) {
        let work = U256::from_little_endian(&work.to_le_bytes());
        let entry = self.by_desired_version.entry(desired_version).or_default();
        *entry = entry.saturating_add(work);
        self.total = self.total.saturating_add(work);
    }

    /// Count a share by its share target.
    pub fn add_share(&mut self, share_version: ShareVersion, bits: bitcoin::CompactTarget) {
        self.add(
            share_version.desired_version,
            Target::from_compact(bits).to_work(),
        );
    }

    /// True when at least `percent` (at most 100) of the tallied work desires
    /// `version` or a newer one. An empty tally supports nothing.
    pub fn supports(&self, version: u32, percent: u32) -> bool {
        if self.total.is_zero() {
            return false;
        }
        let supporting = self
            .by_desired_version
            .range(version..)
            .fold(U256::zero(), |sum, (_, work)| sum.saturating_add(*work));
        // supporting * 100 >= total * percent, with both shifted right
        // enough that neither product can overflow 256 bits.
        let shift = self.total.bits().saturating_sub(248);
        (supporting >> shift) * U256::from(100u8)
            >= (self.total >> shift) * U256::from(percent.min(100))
    }

    /// The whole percent (rounded down, 0 to 100) of the tallied work that
    /// desires `version` or a newer one; 0 for an empty tally. For display
    /// only: the rule compares with [`Self::supports`].
    pub fn percent_desiring(&self, version: u32) -> u32 {
        (0..=100u32)
            .rev()
            .find(|percent| *percent == 0 || self.supports(version, *percent))
            .unwrap_or(0)
    }

    /// The newest version any tallied share desires, if the tally counted any
    /// share.
    pub fn newest_desired(&self) -> Option<u32> {
        self.by_desired_version.keys().next_back().copied()
    }
}

/// Why a share's version breaks the vote rule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShareVersionError {
    /// The share desires a version older than the one it follows.
    DesiresOlder { version: u32, desired_version: u32 },
    /// The share follows a version this build does not implement.
    Unsupported { version: u32 },
    /// The share's version is neither its parent's nor the next one.
    NotParentOrNext { version: u32, parent_version: u32 },
    /// The share switches before the chain has a full vote depth below it.
    SwitchWithoutHistory { parent_height: u32 },
    /// The share switches without the work in the vote span behind it.
    SwitchWithoutSupport { version: u32 },
}

impl std::fmt::Display for ShareVersionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DesiresOlder {
                version,
                desired_version,
            } => write!(
                formatter,
                "share follows version {version} but desires older version {desired_version}"
            ),
            Self::Unsupported { version } => write!(
                formatter,
                "share follows version {version}, newer than this node implements ({MAX_SUPPORTED_SHARE_VERSION}); upgrade the node"
            ),
            Self::NotParentOrNext {
                version,
                parent_version,
            } => write!(
                formatter,
                "share version {version} cannot follow parent version {parent_version}"
            ),
            Self::SwitchWithoutHistory { parent_height } => write!(
                formatter,
                "share switches version above parent height {parent_height}, below the {SHARE_VERSION_VOTE_DEPTH}-share vote depth"
            ),
            Self::SwitchWithoutSupport { version } => write!(
                formatter,
                "share switches to version {version} without {SHARE_VERSION_ACTIVATION_PERCENT}% of the vote span's work desiring it"
            ),
        }
    }
}

impl std::error::Error for ShareVersionError {}

/// Checks a share needs only its own header for: it implements a version
/// this build knows, and does not desire an older one.
pub fn check_share_version_alone(share_version: ShareVersion) -> Result<(), ShareVersionError> {
    if share_version.version > MAX_SUPPORTED_SHARE_VERSION {
        return Err(ShareVersionError::Unsupported {
            version: share_version.version,
        });
    }
    if share_version.desired_version < share_version.version {
        return Err(ShareVersionError::DesiresOlder {
            version: share_version.version,
            desired_version: share_version.desired_version,
        });
    }
    Ok(())
}

/// The vote rule for a share whose parent follows `parent_version` at
/// `parent_height`. `tally` counts the parent's vote span; it is asked for
/// only when the share switches, since the count reads thousands of headers.
pub fn check_share_version<E>(
    share_version: ShareVersion,
    parent_version: u32,
    parent_height: u32,
    tally: impl FnOnce() -> Result<VersionTally, E>,
) -> Result<Result<(), ShareVersionError>, E> {
    if let Err(error) = check_share_version_alone(share_version) {
        return Ok(Err(error));
    }
    let version = share_version.version;
    if version == parent_version {
        return Ok(Ok(()));
    }
    if parent_version.checked_add(1) != Some(version) {
        return Ok(Err(ShareVersionError::NotParentOrNext {
            version,
            parent_version,
        }));
    }
    if parent_height < SHARE_VERSION_VOTE_DEPTH {
        return Ok(Err(ShareVersionError::SwitchWithoutHistory {
            parent_height,
        }));
    }
    if !tally()?.supports(version, SHARE_VERSION_ACTIVATION_PERCENT) {
        return Ok(Err(ShareVersionError::SwitchWithoutSupport { version }));
    }
    Ok(Ok(()))
}

/// The version a node gives its next share on a parent following
/// `parent_version` at `parent_height`: the next version once
/// [`SHARE_VERSION_SWITCH_PERCENT`] of the vote span's work desires it and
/// this build implements it, else the parent's.
///
/// `tally` counts the parent's vote span. It is asked for on every parent
/// past the vote depth while this build implements a newer version than the
/// parent's, so for every new job parent until the chain switches: a caller
/// wants a count it keeps (`ChainStoreHandle::tally_share_version_votes`).
pub fn next_share_version<E>(
    parent_version: u32,
    parent_height: u32,
    tally: impl FnOnce() -> Result<VersionTally, E>,
) -> Result<ShareVersion, E> {
    let next = parent_version.saturating_add(1);
    let version = if next <= MAX_SUPPORTED_SHARE_VERSION
        && parent_height >= SHARE_VERSION_VOTE_DEPTH
        && tally()?.supports(next, SHARE_VERSION_SWITCH_PERCENT)
    {
        next
    } else {
        parent_version
    };
    Ok(ShareVersion {
        version,
        desired_version: MAX_SUPPORTED_SHARE_VERSION.max(version),
    })
}

#[cfg(test)]
mod tests;
