// SPDX-FileCopyrightText: 2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! SAFA AuxPoW deployment, proof, and transaction tools for Bitcoin Cash.
//!
//! The covenant is compiled directly from `safa.cash` by libauth-rs and
//! verified by its BCH 2026 virtual machine. No keys are read or generated.
#![forbid(unsafe_code)]

mod codec;
mod covenant;
mod targets;
mod transaction;

pub mod claimer;
pub mod cli;

pub use codec::*;
pub use covenant::*;
pub use libauth::runtime::bigint::BigInt;
pub use libauth::{Input, Nft, NonFungibleTokenCapability, Output, Token, TransactionCommon};
pub use targets::*;
pub use transaction::*;

/// Satoshis on each token payout and the minimum surviving vault.
pub const OUTPUT_SATS: u64 = 800;
/// The retired market covenant (2026-10-29 chipnet): a claim paid this
/// fraction of its vault's tokens, rounded down.
pub const MARKET_REWARD_DIVISOR: u64 = 420_000;
/// The retired market covenant: a split share worth less than this at the
/// vault's AMM price stayed with the miner.
pub const MARKET_MIN_SHARE_SATS: u64 = 1_000;
/// The fewest satoshis a top-up adds to a vault, as the PHOTON oracle path
/// asks: the only spend besides a claim, so nobody can take a vault's
/// satoshis and moving its outpoint costs 8,000 that stay in it.
pub const TOP_UP_MIN_SATS: u64 = 8_000;
/// The retired market covenant's target-easing cap in ticks: 288 ten-minute
/// blocks, two days (CHIP-2025-03 counts block time in ticks, 600 a ten-minute
/// block and 60 a one-minute one).
pub const EASE_CAP_TICKS: u64 = 288 * 600;
/// SplitCap-ASERT's half-life in ticks: six hours.
pub const TOKEN_ASERT_HALF_LIFE_TICKS: u64 = 21_600;
/// SplitCap-ASERT's next-state tick cap: one day. A claim's own target uses
/// the uncapped ticks since the state; the target written to the next state
/// caps those ticks here.
pub const TOKEN_STATE_CAP_TICKS: u64 = 86_400;
/// The fewest threads a deployment may have.
pub const MIN_THREADS: u32 = 2;
pub const MAX_THREADS: u32 = 63;
/// The fallback band applies from this many ticks after the state's block:
/// 4,032 ten-minute blocks, four weeks.
pub const FALLBACK_TICKS: u64 = 4_032 * 600;
pub const MAX_PAYOUT_SCRIPT_BYTES: usize = 35;
pub const MAX_TREE_HEIGHT: u8 = 16;
pub const MAX_COINBASE_BRANCH: usize = 25;
pub const MAX_SPLIT_BPS: u16 = 10_000;
pub const MAX_UNLOCKING_BYTES: usize = 10_000;
pub const MIN_FEE_RATE: u32 = 1;
pub const MAX_FEE_RATE: u32 = 3;
pub const LOCKTIME_THRESHOLD: u32 = 500_000_000;
/// Maximum transaction bytes besides the proof, redeem script, and its push
/// for this covenant (includes the 4-byte `leaf_bits` push and its length).
pub const CLAIM_FIXED_BYTES: usize = 582;
/// Maximum transaction bytes besides the proof, redeem script, and its push
/// for the retired market covenant (2026-10-29 chipnet, 3-argument unlock).
pub const LEGACY_CLAIM_FIXED_BYTES: usize = 577;
