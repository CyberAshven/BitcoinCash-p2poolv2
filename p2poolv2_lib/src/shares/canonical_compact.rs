// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Canonical compact targets in a Bitcoin Cash share header
//! (`docs/porting/spec/04-difficulty.md`, section 1.5).
//!
//! rust-bitcoin's `Target::from_compact` decodes forms BCHN's
//! `arith_uint256::SetCompact` flags: a set sign bit decodes to target 0, a
//! mantissa with bit `0x800000` under an exponent of 3 or less decodes to a
//! small target, and an exponent above 34 wraps. It also decodes one target
//! from several byte forms (`0x1d004000` and `0x1c400000` are both `2^222`).
//! The `bits` and `wanted_bits` of a share must each be the one form
//! `Target::to_compact_lossy` (BCHN's `GetCompact`) writes for a target
//! above zero ([`is_canonical_compact`]).
//!
//! Without the rule a `wanted_bits` with the sign bit set, which decodes to
//! target 0 and so to the largest work there is, would count as wanting
//! `C_MAX` and move the next band cap up by the largest step; and `bits`
//! equal to the share's minimum by value but not by form would pass the band,
//! yet not be "at the minimum" for weak shares and weak work, which compare
//! forms.
//!
//! This is a share-chain rule. A Bitcoin Cash node never sees it: the nBits
//! of a block P2Pool finds is the node's own, and BCHN checks it.

use bitcoin::{CompactTarget, Target};

/// Protocol tag segment for the rule that a Bitcoin Cash share writes its
/// `bits` and `wanted_bits` in the canonical compact form. A node that takes
/// any form that decodes accepts shares the others refuse, so the two must
/// not peer.
pub const BCH_CANONICAL_TARGETS_RULE_TAG: &str = "canonical-targets";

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

    /// The share chain's ceiling, as the encoder writes it, is canonical.
    #[test]
    fn the_ceiling_is_canonical() {
        assert!(is_canonical_compact(CompactTarget::from_consensus(
            0x1c38_4bd7
        )));
    }

    /// `2^222` written as the encoder writes it is canonical; the same
    /// target written one byte off, with the exponent one higher and the
    /// mantissa one byte shorter, is not.
    #[test]
    fn a_target_one_byte_form_off_is_not_canonical() {
        let canonical = CompactTarget::from_consensus(0x1c40_0000);
        let one_byte_off = CompactTarget::from_consensus(0x1d00_4000);
        assert!(is_canonical_compact(canonical));
        assert!(!is_canonical_compact(one_byte_off));
        assert_eq!(
            Target::from_compact(canonical),
            Target::from_compact(one_byte_off)
        );
    }

    /// `2^223` needs a leading zero byte in its mantissa, as the sign bit
    /// would otherwise be set: `0x1d008000` is canonical, and `0x1e000080`,
    /// the same target one byte off, is not.
    #[test]
    fn a_mantissa_with_a_leading_zero_byte_is_canonical_only_when_needed() {
        let needed = CompactTarget::from_consensus(0x1d00_8000);
        let one_byte_off = CompactTarget::from_consensus(0x1e00_0080);
        assert!(is_canonical_compact(needed));
        assert!(!is_canonical_compact(one_byte_off));
        assert_eq!(
            Target::from_compact(needed),
            Target::from_compact(one_byte_off)
        );
    }

    /// The largest mantissa without the sign bit is canonical; one more,
    /// the sign bit alone, decodes to target 0 and is not.
    #[test]
    fn the_sign_bit_is_not_canonical() {
        let largest_mantissa = CompactTarget::from_consensus(0x1c7f_ffff);
        let sign_bit = CompactTarget::from_consensus(0x1c80_0000);
        assert!(is_canonical_compact(largest_mantissa));
        assert!(!is_canonical_compact(sign_bit));
        assert_eq!(Target::from_compact(sign_bit), Target::ZERO);
    }

    /// `0x01800000` decodes to `0x80` because the sign test runs after the
    /// shift, where BCHN flags it negative; the encoder writes `0x80` as
    /// `0x02008000`.
    #[test]
    fn a_sign_bit_shifted_out_by_a_small_exponent_is_not_canonical() {
        assert!(!is_canonical_compact(CompactTarget::from_consensus(
            0x0180_0000
        )));
        assert!(is_canonical_compact(CompactTarget::from_consensus(
            0x0200_8000
        )));
    }

    /// Exponent 32 holds a 32-byte target; exponent 35, which BCHN flags as
    /// overflowing, wraps in the decoder and is not canonical.
    #[test]
    fn an_exponent_above_the_target_size_is_not_canonical() {
        assert!(is_canonical_compact(CompactTarget::from_consensus(
            0x2000_ffff
        )));
        assert!(!is_canonical_compact(CompactTarget::from_consensus(
            0x2300_ffff
        )));
    }

    /// The zero target re-encodes to itself, but no hash meets it and BCHN
    /// refuses it: it is not canonical. Target 1 is.
    #[test]
    fn the_zero_target_is_not_canonical() {
        assert!(!is_canonical_compact(CompactTarget::from_consensus(0)));
        assert!(!is_canonical_compact(CompactTarget::from_consensus(
            0x0300_0000
        )));
        assert!(is_canonical_compact(CompactTarget::from_consensus(
            0x0101_0000
        )));
    }
}
