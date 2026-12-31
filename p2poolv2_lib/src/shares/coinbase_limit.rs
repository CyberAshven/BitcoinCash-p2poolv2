// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The coinbase limit a Bitcoin Cash share follows because its miner cannot
//! read a longer one.
//!
//! A Stratum V1 device takes the whole coinbase of a job and has little room
//! for it: an Avalon Nano 3 mines 6,144 bytes and silently skips a job of
//! 6,145, and older stock Antminer firmware stops near 750. P2Pool's coinbase
//! grows by 34 bytes with every miner it pays, so a pool of such devices
//! stands still once the payout list outgrows them.
//!
//! From share version 3 on ([`super::share_version::BCH_SHARE_VERSION_3`]) a
//! share says in its header, and in its commitment, how long its coinbase may
//! be. The hybrid payout then works as it does for a token share: the
//! smallest payees are paid directly while they fit, the others through the
//! payout tree (`accounting::payout::coinbase_budget`). Every node reads the
//! limit from the header and rebuilds the same coinbase.
//!
//! The limit shares the header's payout level byte: the level takes the low
//! three bits, the limit the five above. A share without a limit, the normal
//! case, therefore encodes as one of version 2 does, and a node that does not
//! know version 3 can still read it and tell its operator to upgrade.

use super::share_block::checked_payout_level;
use super::share_version::BCH_SHARE_VERSION_3;
use crate::accounting::payout::payout_levels::MAX_PAYOUT_LEVEL;
use bitcoin::consensus::encode::Error;
use serde::{Deserialize, Serialize};

/// Bits of the header's payout level byte the level itself takes.
const PAYOUT_LEVEL_BITS: u32 = 3;

//* Every payout level fits the bits below the limit, and fills them.
const _: () = assert!(MAX_PAYOUT_LEVEL == (1 << PAYOUT_LEVEL_BITS) - 1);

/// The highest limit code the five bits above the payout level hold.
const MAX_CODE: u8 = u8::MAX >> PAYOUT_LEVEL_BITS;

/// The unit of [`CoinbaseLimit::bytes`]: limits are 4 to 7 of them, doubled
/// up to seven times.
const UNIT_BYTES: usize = 125;

/// Limits between one doubling and the next.
const STEPS_PER_DOUBLING: u8 = 4;

/// How long a share's Bitcoin Cash coinbase may be, beside the limits every
/// share follows: a code from 0 to 31, where 0 sets no limit.
///
/// Code `c` above 0 is `(4 + (c - 1) % 4) * 125 * 2^((c - 1) / 4)` bytes:
/// 500, 625, 750, 875, 1,000, 1,250 and so on up to 96,000. Four sizes to a
/// doubling keep a limit within a fifth of what a device can read.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(try_from = "u8", into = "u8")]
pub struct CoinbaseLimit(u8);

impl CoinbaseLimit {
    /// No limit of its own: every payee has a direct output as far as the
    /// other rules allow.
    pub const NONE: Self = Self(0);

    /// How many codes there are, with the one for no limit.
    pub const CODES: usize = MAX_CODE as usize + 1;

    /// The smallest limit in bytes. A coinbase takes at most 367 bytes beside
    /// its payouts, so it still pays three P2PKH payees directly.
    pub const SMALLEST_BYTES: usize = 500;

    /// The limit of `code`, or `None` above 31.
    pub const fn from_code(code: u8) -> Option<Self> {
        if code > MAX_CODE {
            None
        } else {
            Some(Self(code))
        }
    }

    /// The code a header carries, 0 to 31.
    pub const fn code(self) -> u8 {
        self.0
    }

    /// The longest coinbase in bytes; `None` without a limit.
    pub const fn bytes(self) -> Option<usize> {
        if self.0 == 0 {
            return None;
        }
        let step = self.0 - 1;
        let units = (STEPS_PER_DOUBLING + step % STEPS_PER_DOUBLING) as usize;
        Some((units * UNIT_BYTES) << (step / STEPS_PER_DOUBLING))
    }

    /// The largest limit of at most `bytes`; `None` when even the smallest
    /// is longer.
    pub fn at_most(bytes: usize) -> Option<Self> {
        (1..=MAX_CODE)
            .rev()
            .map(Self)
            .find(|limit| limit.bytes().is_some_and(|limit| limit <= bytes))
    }

    /// Whether this is [`Self::NONE`].
    pub const fn is_none(&self) -> bool {
        self.0 == 0
    }
}

impl TryFrom<u8> for CoinbaseLimit {
    type Error = String;

    fn try_from(code: u8) -> Result<Self, Self::Error> {
        Self::from_code(code).ok_or_else(|| format!("coinbase limit code {code} above {MAX_CODE}"))
    }
}

impl From<CoinbaseLimit> for u8 {
    fn from(limit: CoinbaseLimit) -> Self {
        limit.code()
    }
}

/// The header's payout level byte: `payout_level` in the low three bits,
/// `coinbase_limit` in the five above. Without a limit it is the level.
///
/// The commitment and a job token carry the same byte.
pub(crate) fn payout_level_byte(payout_level: u8, coinbase_limit: CoinbaseLimit) -> u8 {
    payout_level | (coinbase_limit.code() << PAYOUT_LEVEL_BITS)
}

/// The payout level and the coinbase limit in `byte` of a share that follows
/// `share_version`.
///
/// Before version 3 the byte is the level alone, so a limit makes it a level
/// above 7, which no node accepts.
pub(crate) fn read_payout_level_byte(
    byte: u8,
    share_version: u32,
) -> Result<(u8, CoinbaseLimit), Error> {
    if share_version < BCH_SHARE_VERSION_3 {
        return checked_payout_level(byte).map(|level| (level, CoinbaseLimit::NONE));
    }
    let payout_level = checked_payout_level(byte & MAX_PAYOUT_LEVEL)?;
    Ok((payout_level, CoinbaseLimit(byte >> PAYOUT_LEVEL_BITS)))
}

#[cfg(test)]
mod tests;
