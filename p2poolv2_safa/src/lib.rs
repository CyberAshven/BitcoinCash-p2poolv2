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

/// Per-output satoshi cap on each share output and default relay value used
/// by current builders (covenant permits 0 to 800 satoshis per share output
/// and no hardcoded floor on the surviving vault).
pub const OUTPUT_SATS: u64 = 800;
/// The retired market covenant (2026-10-29 chipnet): a claim paid this
/// fraction of its vault's tokens, rounded down.
pub const MARKET_REWARD_DIVISOR: u64 = 420_000;
/// The retired market covenant: a split share worth less than this at the
/// vault's AMM price stayed with the miner.
pub const MARKET_MIN_SHARE_SATS: u64 = 1_000;
/// The fewest whole satoshis a top-up adds to a vault: strict `>` keeps the
/// vault gaining value even under TXv5 truncation, while the live relay fee
/// on the top-up transaction (which pushes the full redeem script) scales
/// spam cost with the network's minimum relay fee.
pub const TOP_UP_MIN_SATS: u64 = 1;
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
/// Vault state commitment length for this covenant:
/// `thread (4) | height (4) | target_bits (4) | switch_height (4)`.
pub const STATE_BYTES: usize = 16;
/// Vault state commitment length for the retired 2026-10-29 market covenant:
/// `thread (4) | height (4) | target_bits (4) | ref_bits (4)`.
pub const LEGACY_STATE_BYTES: usize = 16;
/// Time-domain confirmation window added to `switch_activation_time` in
/// `activate_switch`: 14,400 seconds (4 hours), so `CLTV(T + 14,400)` prevents
/// activating a switch before `MTP` passes `T + 14,400`.
pub const SWITCH_CONFIRM_SECONDS: u32 = 14_400;
/// Maximum seconds past `switch_activation_time` permitted for any header
/// timestamp in Function 25's 12-header proof (`H_i.time <= T + 86,400`).
pub const SWITCH_MAX_FUTURE_SECONDS: u32 = 86_400;
/// Number of consecutive pre-switch headers required to prove `MTP(S-1) < T <= MTP(S)`.
pub const SWITCH_PROOF_HEADERS: usize = 12;
/// Serialized byte length of [`SWITCH_PROOF_HEADERS`] 80-byte block headers.
pub const SWITCH_PROOF_BYTES: usize = SWITCH_PROOF_HEADERS * 80;
/// Retired market covenant only: the fallback band applied from this many
/// ticks after the state's block (4,032 ten-minute blocks, four weeks).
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
/// for this covenant (16-byte state commitment, 4-byte `leaf_bits` push and
/// its length).
pub const CLAIM_FIXED_BYTES: usize = 582;
/// Maximum transaction bytes besides the proof, redeem script, and its push
/// for the retired market covenant (2026-10-29 chipnet, 3-argument unlock).
pub const LEGACY_CLAIM_FIXED_BYTES: usize = 577;
