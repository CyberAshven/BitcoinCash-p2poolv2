// SPDX-FileCopyrightText: 2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Compact targets and BCHN's integer ASERT calculation.

use libauth::big_int_to_vm_number;

use crate::{
    BCH_BLOCK_SPACING, BigInt, EASE_CAP_TICKS, FALLBACK_TICKS, MAX_THREADS, NetworkParameters,
    TOKEN_ASERT_HALF_LIFE_TICKS, TOKEN_STATE_CAP_TICKS, network_parameters,
};

pub const POW_LIMIT_BITS: u32 = 0x1d00ffff;

/// BCH's proof-of-work limit, 2^224 - 1.
pub fn pow_limit() -> BigInt {
    BigInt::from_u64(1).shl(224).sub(&BigInt::from_u64(1))
}

/// The easiest canonical token target (compact bits 0x207fffff).
pub fn max_token_target() -> BigInt {
    BigInt::from_u64(0x7fffff).shl(232)
}

/// Expand a token target with exponent 3..=32 and positive 23-bit mantissa.
pub fn expand_token_target(bits: u32) -> Result<BigInt, String> {
    let exponent = bits >> 24;
    let mantissa = bits & 0xffffff;
    if !(3..=32).contains(&exponent) || mantissa == 0 || mantissa >= 0x800000 {
        return Err("target bits are not a canonical token target".into());
    }
    Ok(BigInt::from_u64(u64::from(mantissa)).shl(u64::from(8 * (exponent - 3))))
}

/// Round a positive target down to the covenant's compact precision.
pub fn encode_token_target(target: &BigInt) -> Result<u32, String> {
    if target.is_negative() || target.is_zero() || target.cmp(&max_token_target()).is_gt() {
        return Err("token target must be from 1 to 0x7fffff << 232".into());
    }
    let size = big_int_to_vm_number(target).len().max(3);
    let mantissa = target
        .shr((8 * (size - 3)) as u64)
        .to_u64()
        .ok_or("target mantissa overflow")?;
    Ok(((size as u32) << 24) | mantissa as u32)
}

/// BCHN's SetCompact, rejecting negative, zero, and overflowing values.
pub fn set_compact(bits: u32) -> Option<BigInt> {
    let size = bits >> 24;
    let word = bits & 0x7fffff;
    let value = if size <= 3 {
        BigInt::from_u64(u64::from(word >> (8 * (3 - size))))
    } else {
        if word != 0 && (size > 34 || (word > 0xff && size > 33) || (word > 0xffff && size > 32)) {
            return None;
        }
        BigInt::from_u64(u64::from(word)).shl(u64::from(8 * (size - 3)))
    };
    if word != 0 && bits & 0x800000 != 0 || value.is_zero() {
        None
    } else {
        Some(value)
    }
}

/// BCHN's GetCompact for an unsigned target.
pub fn get_compact(value: &BigInt) -> u32 {
    let mut size = value.bit_length().div_ceil(8);
    let mut compact = if size <= 3 {
        value.shl((8 * (3 - size)) as u64)
    } else {
        value.shr((8 * (size - 3)) as u64)
    }
    .to_u64()
    .expect("compact mantissa fits u64") as u32;
    if compact & 0x800000 != 0 {
        compact >>= 8;
        size += 1;
    }
    compact | ((size as u32) << 24)
}

/// Expand header nBits and enforce BCH's proof-of-work limit.
pub fn decode_header_bits(bits: u32) -> Option<BigInt> {
    decode_header_bits_with_limit(bits, &pow_limit())
}

/// Expand header nBits and enforce an explicit proof-of-work limit.
pub fn decode_header_bits_with_limit(bits: u32, limit: &BigInt) -> Option<BigInt> {
    set_compact(bits).filter(|target| !target.cmp(limit).is_gt())
}

/// BCHN aserti3-2d's fixed-point exponential scaling, matching Function 23 of
/// `safa.cash`: `reference * 2^(delta / half_life)` with truncating division
/// for the 16-bit fixed-point exponent, flooring shift for its integer part,
/// and the cubic polynomial for the fraction. Shifts are clamped to 256 bits;
/// callers clamp the result to their target range.
pub fn asert_scale(reference: &BigInt, delta: i128, half_life: i64) -> BigInt {
    assert!(half_life > 0, "ASERT half-life must be positive");
    let exponent = (delta * 65_536) / i128::from(half_life);
    let shifts = exponent >> 16;
    let fraction = (exponent - shifts * 65_536) as u128;
    let factor = 65_536
        + ((195_766_423_245_049 * fraction
            + 971_821_376 * fraction * fraction
            + 5_127 * fraction * fraction * fraction
            + (1u128 << 47))
            >> 48);
    let next = reference.mul(&BigInt::from_u64(factor as u64));
    let shift = shifts - 16;
    if shift <= 0 {
        next.shr((-shift).min(256) as u64)
    } else {
        next.shl(shift.min(256) as u64)
    }
}

/// BCHN CalculateASERT with CHIP-2025-03's ticks, including truncating
/// division and flooring shifts: `reference * 2^((time_diff - (tick_delta +
/// anchor_interval)) / half_life) * anchor_interval / next_interval`, clamped
/// to the proof-of-work limit and to at least 1.
///
/// `tick_delta` is the parent's ticks less the anchor's, `600 * height_diff`
/// while every block is ten minutes. `anchor_interval` is the anchor block's
/// interval in ticks and `next_interval` the new block's. These numbers do
/// not wrap at 256 bits, so a product past 2^256 is clamped to the limit,
/// which is what the CHIP's reference returns there.
///
/// `half_life` must be positive and `next_interval` must divide
/// `anchor_interval`. Deployment parameters enforce these invariants.
pub fn calculate_asert(
    reference: &BigInt,
    time_diff: i64,
    tick_delta: i64,
    anchor_interval: i64,
    next_interval: i64,
    half_life: i64,
) -> BigInt {
    calculate_asert_with_limit(
        reference,
        time_diff,
        tick_delta,
        anchor_interval,
        next_interval,
        half_life,
        &pow_limit(),
    )
}

/// [`calculate_asert`] clamping to an explicit proof-of-work limit.
pub fn calculate_asert_with_limit(
    reference: &BigInt,
    time_diff: i64,
    tick_delta: i64,
    anchor_interval: i64,
    next_interval: i64,
    half_life: i64,
    limit: &BigInt,
) -> BigInt {
    assert!(
        next_interval > 0 && anchor_interval % next_interval == 0,
        "the new block's interval must divide the anchor block's"
    );
    let delta = i128::from(time_diff) - i128::from(tick_delta) - i128::from(anchor_interval);
    let next = asert_scale(reference, delta, half_life)
        .mul(&BigInt::from_u64((anchor_interval / next_interval) as u64));
    if next.is_zero() {
        BigInt::from_u64(1)
    } else if next.cmp(limit).is_gt() {
        limit.clone()
    } else {
        next
    }
}

/// The ticks of the block at `parent_height`, counted from the ASERT
/// anchor's, and the interval of a block built on it, under `switch_height`
/// (0 = unpinned 600 ticks/block; > 0 = `parameters.switch_interval` after it).
pub fn tick_delta_and_interval_with_switch(
    parameters: &NetworkParameters,
    parent_height: i64,
    switch_height: u32,
) -> (i64, i64) {
    let spacing = i64::from(BCH_BLOCK_SPACING);
    if switch_height == 0 {
        return (
            spacing * (parent_height - i64::from(parameters.anchor_height)),
            spacing,
        );
    }
    let switch = i64::from(switch_height);
    let before_switch = parent_height.min(switch);
    let tick_delta = spacing * (before_switch - i64::from(parameters.anchor_height))
        + i64::from(parameters.switch_interval) * (parent_height - before_switch);
    let next_interval = if before_switch == switch {
        i64::from(parameters.switch_interval)
    } else {
        spacing
    };
    (tick_delta, next_interval)
}

/// The ticks of the block at `parent_height`, counted from the ASERT
/// anchor's, and the interval of a block built on it, by the deployment's
/// default pinned switch.
pub fn tick_delta_and_interval(parameters: &NetworkParameters, parent_height: i64) -> (i64, i64) {
    tick_delta_and_interval_with_switch(
        parameters,
        parent_height,
        parameters.default_switch_height(),
    )
}

/// Compute the deployment's ASERT target for the claimed height and time.
pub fn asert_target(network: &str, height: u32, time: u32) -> Result<Option<BigInt>, String> {
    asert_target_for(&network_parameters(network)?, height, time)
}

/// [`asert_target`] for `parameters` under `switch_height`.
pub fn asert_target_with_switch(
    parameters: &NetworkParameters,
    height: u32,
    time: u32,
    switch_height: u32,
) -> Result<Option<BigInt>, String> {
    let (tick_delta, next_interval) =
        tick_delta_and_interval_with_switch(parameters, i64::from(height) - 1, switch_height);
    if tick_delta < 0 {
        return Ok(None);
    }
    let reference = set_compact(parameters.anchor_bits).ok_or("invalid ASERT anchor")?;
    Ok(Some(calculate_asert_with_limit(
        &reference,
        i64::from(time) - i64::from(parameters.anchor_parent_time),
        tick_delta,
        i64::from(BCH_BLOCK_SPACING),
        next_interval,
        i64::from(parameters.half_life),
        &parameters.pow_limit(),
    )))
}

/// [`asert_target`] for `parameters`, such as a network's with another
/// pinned switch. `None` at or below the anchor, where ASERT does not govern.
pub fn asert_target_for(
    parameters: &NetworkParameters,
    height: u32,
    time: u32,
) -> Result<Option<BigInt>, String> {
    asert_target_with_switch(parameters, height, time, parameters.default_switch_height())
}

/// Check the agreed mainnet /2..x1.05 or chipnet /8..x8 ASERT band.
pub fn asert_band_ok(network: &str, bits: u32, time: u32, height: u32) -> Result<bool, String> {
    asert_band_ok_for(&network_parameters(network)?, bits, time, height)
}

/// [`asert_band_ok`] for `parameters` under an explicit `switch_height`.
pub fn asert_band_ok_with_switch(
    parameters: &NetworkParameters,
    bits: u32,
    time: u32,
    height: u32,
    switch_height: u32,
) -> Result<bool, String> {
    let Some(target) = decode_header_bits_with_limit(bits, &parameters.pow_limit()) else {
        return Ok(false);
    };
    if parameters.allow_pow_limit && bits == POW_LIMIT_BITS {
        return Ok(true);
    }
    let Some(computed) = asert_target_with_switch(parameters, height, time, switch_height)? else {
        return Ok(false);
    };
    Ok(!target
        .cmp(
            &computed
                .div_mod(&BigInt::from_u64(u64::from(parameters.hard_divisor)))
                .0,
        )
        .is_lt()
        && !target
            .mul(&BigInt::from_u64(u64::from(parameters.easy_denominator)))
            .cmp(&computed.mul(&BigInt::from_u64(u64::from(parameters.easy_numerator))))
            .is_gt())
}

/// [`asert_band_ok`] for `parameters`, such as a network's with another
/// pinned switch.
pub fn asert_band_ok_for(
    parameters: &NetworkParameters,
    bits: u32,
    time: u32,
    height: u32,
) -> Result<bool, String> {
    asert_band_ok_with_switch(
        parameters,
        bits,
        time,
        height,
        parameters.default_switch_height(),
    )
}

/// Check the fallback band once a claim is at least [`FALLBACK_TICKS`] (4,032
/// ten-minute blocks' worth) after the state's block, `tick_delta` being the
/// ticks between them ([`NetworkParameters::tick_delta`]).
pub fn fallback_band_ok(bits: u32, reference_bits: u32, tick_delta: u64) -> bool {
    match (decode_header_bits(bits), decode_header_bits(reference_bits)) {
        (Some(target), Some(reference)) if tick_delta >= FALLBACK_TICKS => {
            !target.cmp(&reference.shr(4)).is_lt()
                && !target
                    .mul(&BigInt::from_u64(10))
                    .cmp(&reference.mul(&BigInt::from_u64(11)))
                    .is_gt()
        }
        _ => false,
    }
}

fn clamp_token_target(target: BigInt) -> BigInt {
    if target.is_zero() {
        BigInt::from_u64(1)
    } else if target.cmp(&max_token_target()).is_gt() {
        max_token_target()
    } else {
        target
    }
}

/// SplitCap-ASERT claim target (Function 24): scales the state's target by
/// `2^((tick_delta - threads * 600) / TOKEN_ASERT_HALF_LIFE_TICKS)` with
/// uncapped `tick_delta`, clamped to `[1, max_token_target()]` and encoded as
/// canonical 4-byte token bits.
pub fn claim_target_bits(state_bits: u32, tick_delta: u64, threads: u32) -> Result<u32, String> {
    if !(1..=MAX_THREADS).contains(&threads) {
        return Err(format!(
            "threads must be an integer from 1 to {MAX_THREADS}"
        ));
    }
    let ideal = u64::from(threads) * u64::from(BCH_BLOCK_SPACING);
    let delta = i128::from(tick_delta) - i128::from(ideal);
    let target = asert_scale(
        &expand_token_target(state_bits)?,
        delta,
        TOKEN_ASERT_HALF_LIFE_TICKS as i64,
    );
    encode_token_target(&clamp_token_target(target))
}

/// SplitCap-ASERT target written into the thread's next state: the same rule
/// as [`claim_target_bits`], with `tick_delta` capped at
/// [`TOKEN_STATE_CAP_TICKS`] (1 day). Equal to [`claim_target_bits`] when
/// `tick_delta <= TOKEN_STATE_CAP_TICKS`.
pub fn next_state_target_bits(
    state_bits: u32,
    tick_delta: u64,
    threads: u32,
) -> Result<u32, String> {
    claim_target_bits(state_bits, tick_delta.min(TOKEN_STATE_CAP_TICKS), threads)
}

/// Retired market covenant (2026-10-29 chipnet) linear easing rule, kept
/// only to replay its recorded wins:
/// `target * (min(tick_delta, 288 * 600) * 5000 / (threads * 600) + 5000) / 10000`.
pub fn legacy_claim_target_bits(
    state_bits: u32,
    tick_delta: u64,
    threads: u32,
) -> Result<u32, String> {
    if !(1..=MAX_THREADS).contains(&threads) {
        return Err(format!(
            "threads must be an integer from 1 to {MAX_THREADS}"
        ));
    }
    let factor = tick_delta.min(EASE_CAP_TICKS) * 5_000
        / (u64::from(threads) * u64::from(BCH_BLOCK_SPACING))
        + 5_000;
    let target = expand_token_target(state_bits)?
        .mul(&BigInt::from_u64(factor))
        .div_mod(&BigInt::from_u64(10_000))
        .0;
    encode_token_target(&clamp_token_target(target))
}
