// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Canonical compact targets in a Bitcoin Cash share header
//! (`docs/porting/spec/04-difficulty.md`, section 1.5).
//!
//! rust-bitcoin's `Target::from_compact` decodes forms BCHN's
//! `arith_uint256::SetCompact` flags: a set sign bit decodes to target 0, a
//! mantissa with bit `0x800000` under an exponent of 3 or less decodes to a
//! small target, and an exponent above 34 wraps. It also decodes one target
//! from several byte forms (`0x1d004000` and `0x1c400000` are both `2^222`).
//! A share's `bits` and `wanted_bits` must each be the one form
//! `Target::to_compact_lossy` (BCHN's `GetCompact`) writes for a target
//! above zero ([`is_canonical_compact`]). `asert_bits` needs no check: it
//! must equal the ASERT result, which is always canonical.
//!
//! Before the rule a `wanted_bits` with the sign bit set decoded to target
//! 0, whose work is the largest there is, so it counted as wanting `C_MAX`
//! and moved the next band cap up by the largest step; and a `bits` equal to
//! its minimum by value but not by form passed the band yet was not "at the
//! minimum" for weak shares and weak work, which compare forms (issue #261).
//!
//! These are share-chain rules (`BCH_CANONICAL_COMPACT_RULE_TAG`). A Bitcoin
//! Cash node never sees them: the nBits of a block P2Pool finds is the
//! node's own, and BCHN checks it.

use bitcoin::{CompactTarget, Target};

/// Name of the canonical compact rule in Bitcoin Cash protocol strings: a
/// share's `bits` and `wanted_bits` are the canonical compact form of a
/// target above zero. A node without it accepts a share whose `wanted_bits`
/// has the sign bit set and moves the next band cap by the largest step, so
/// it computes other band caps and the two must not peer.
pub const BCH_CANONICAL_COMPACT_RULE_TAG: &str = "compact-canonical";

/// Whether `compact` is the canonical compact form of a target above zero:
/// it decodes to a nonzero target (`Target::from_compact`) and that target
/// encodes back to the same 32 bits (`Target::to_compact_lossy`).
///
/// A form that passes is one BCHN's `SetCompact` reads without its negative
/// or overflow flag: the encoder never writes the sign bit, and a target
/// re-encodes with an exponent of at most 32. A zero target passes neither
/// BCHN's proof-of-work check nor this one.
pub fn is_canonical_compact(compact: CompactTarget) -> bool {
    let target = Target::from_compact(compact);
    target != Target::ZERO && target.to_compact_lossy() == compact
}

#[cfg(test)]
mod tests {
    use super::*;

    fn canonical(consensus: u32) -> bool {
        is_canonical_compact(CompactTarget::from_consensus(consensus))
    }

    /// The share chain ceiling, as the encoder writes it, is canonical.
    #[test]
    fn the_ceiling_is_canonical() {
        assert!(canonical(0x1c38_4bd7));
    }

    /// `2^222` written as the encoder writes it is canonical; the same
    /// target written one byte off, with the exponent one higher and the
    /// mantissa one byte shorter, is not.
    #[test]
    fn a_target_one_byte_form_off_is_not_canonical() {
        assert!(canonical(0x1c40_0000));
        assert!(!canonical(0x1d00_4000));
        assert_eq!(
            Target::from_compact(CompactTarget::from_consensus(0x1c40_0000)),
            Target::from_compact(CompactTarget::from_consensus(0x1d00_4000))
        );
    }

    /// `2^223` needs a leading zero byte in its mantissa, as the sign bit
    /// would otherwise be set: `0x1d008000` is canonical, and `0x1e000080`,
    /// the same target one byte off, is not.
    #[test]
    fn a_mantissa_with_a_leading_zero_byte_is_canonical_only_when_needed() {
        assert!(canonical(0x1d00_8000));
        assert!(!canonical(0x1e00_0080));
        assert_eq!(
            Target::from_compact(CompactTarget::from_consensus(0x1d00_8000)),
            Target::from_compact(CompactTarget::from_consensus(0x1e00_0080))
        );
    }

    /// The largest mantissa without the sign bit is canonical; one more,
    /// the sign bit alone, decodes to target 0 and is not.
    #[test]
    fn the_sign_bit_is_not_canonical() {
        assert!(canonical(0x1c7f_ffff));
        assert!(!canonical(0x1c80_0000));
        assert_eq!(
            Target::from_compact(CompactTarget::from_consensus(0x1c80_0000)),
            Target::ZERO
        );
    }

    /// `0x01800000` decodes to `0x80` because the sign test runs after the
    /// shift, where BCHN flags it negative; the encoder writes `0x80` as
    /// `0x02008000`.
    #[test]
    fn a_sign_bit_shifted_out_by_a_small_exponent_is_not_canonical() {
        assert!(!canonical(0x0180_0000));
        assert!(canonical(0x0200_8000));
    }

    /// Exponent 32 holds a 32-byte target; exponent 35, which BCHN flags as
    /// overflowing, wraps in the decoder and is not canonical.
    #[test]
    fn an_exponent_above_the_target_size_is_not_canonical() {
        assert!(canonical(0x2000_ffff));
        assert!(!canonical(0x2300_ffff));
    }

    /// The zero target re-encodes to itself, but no hash meets it and BCHN
    /// refuses it: it is not canonical. Target 1 is.
    #[test]
    fn the_zero_target_is_not_canonical() {
        assert!(!canonical(0x0000_0000));
        assert!(!canonical(0x0300_0000));
        assert!(canonical(0x0101_0000));
    }
}
