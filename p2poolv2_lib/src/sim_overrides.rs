// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Compile-time bridge for sim vs production behavior.
//!
//! Every function in this module has two implementations selected by
//! `cfg(feature = "sim")`. In production builds the functions inline to
//! constants or no-ops -- identical codegen to hard-coded values.
//!
//! Sim-specific state is held in OnceLocks behind cfg and initialized
//! once at startup by the sim binary via `init_*()` functions. These
//! init functions do not exist in production builds.

/// Production ideal block time constant (seconds).
const IDEAL_BLOCK_TIME: u32 = 10;

/// Production ASERT half-life constant (seconds).
const HALFLIFE: u32 = 600;

use crate::shares::bch_genesis::MINI_ANCHOR_TARGET;
use crate::shares::genesis::GenesisData;
use bitcoin::CompactTarget;
use bitcoin::{BlockHash, Target};

#[cfg(feature = "sim")]
use crate::node::SwarmSend;
#[cfg(feature = "sim")]
use crate::node::messages::Message;
#[cfg(feature = "sim")]
use crate::pool_difficulty;
#[cfg(feature = "sim")]
use crate::shares::share_block::ShareBlock;
#[cfg(feature = "sim")]
use libp2p::request_response::ResponseChannel;
#[cfg(feature = "sim")]
use std::sync::atomic::{AtomicU64, Ordering};

// ---------------------------------------------------------------------------
// OnceLock state (sim-only, does not exist in production builds)
// ---------------------------------------------------------------------------

#[cfg(feature = "sim")]
static SIM_IDEAL_BLOCK_TIME: std::sync::OnceLock<u32> = std::sync::OnceLock::new();

#[cfg(feature = "sim")]
static SIM_ASERT_ANCHOR_TIME: std::sync::OnceLock<u64> = std::sync::OnceLock::new();

#[cfg(feature = "sim")]
static SIM_NETWORK_HASHRATE: std::sync::OnceLock<u64> = std::sync::OnceLock::new();

#[cfg(feature = "sim")]
static SIM_PROPAGATION_DELAY_MS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();

#[cfg(feature = "sim")]
static SIM_ALTER_WEAK_COPY_EVERY: std::sync::OnceLock<u64> = std::sync::OnceLock::new();

/// The node's own share owner, when it carries only its own weak shares
/// ([`carries_weak_share`]).
#[cfg(feature = "sim")]
static SIM_CARRY_ONLY_OWN_WEAK_SHARES: std::sync::OnceLock<
    p2poolv2_wallet::share_owner::ShareOwner,
> = std::sync::OnceLock::new();

/// Broadcasts carrying weak shares so far, for [`alter_weak_copy`].
#[cfg(feature = "sim")]
static SIM_WEAK_CARRIER_BROADCASTS: AtomicU64 = AtomicU64::new(0);

/// Set the sim ideal block time. Called once at startup by the sim binary.
/// Does not exist in production builds.
#[cfg(feature = "sim")]
pub fn init_ideal_block_time(secs: u32) {
    SIM_IDEAL_BLOCK_TIME.set(secs).ok();
}

/// Effective ideal block time for the share chain.
///
/// Production: returns the constant 10.
/// Sim: returns the value set by `init_ideal_block_time`, falling back
/// to the production constant if unset.
#[inline(always)]
pub fn ideal_block_time() -> u32 {
    #[cfg(feature = "sim")]
    {
        *SIM_IDEAL_BLOCK_TIME.get().unwrap_or(&IDEAL_BLOCK_TIME)
    }
    #[cfg(not(feature = "sim"))]
    {
        IDEAL_BLOCK_TIME
    }
}

/// Effective ASERT half-life.
///
/// Production: returns the constant 600.
/// Sim: scales proportionally with `ideal_block_time` so that the ratio
/// HALFLIFE / IDEAL_BLOCK_TIME stays constant -- ASERT per-block dynamics
/// are identical under time compression.
#[inline(always)]
pub fn half_life() -> u32 {
    #[cfg(feature = "sim")]
    {
        (HALFLIFE as u64 * ideal_block_time() as u64 / IDEAL_BLOCK_TIME as u64) as u32
    }
    #[cfg(not(feature = "sim"))]
    {
        HALFLIFE
    }
}

// ---------------------------------------------------------------------------
// genesis overrides
// ---------------------------------------------------------------------------

/// Set the sim genesis overrides. Called once at startup by the sim binary.
/// Does not exist in production builds.
#[cfg(feature = "sim")]
pub fn init_genesis_overrides(asert_anchor_time: u64, network_hashrate: u64) {
    SIM_ASERT_ANCHOR_TIME.set(asert_anchor_time).ok();
    SIM_NETWORK_HASHRATE.set(network_hashrate).ok();
}

/// Return the genesis timestamp.
///
/// Production: returns `genesis_data.timestamp`.
/// Sim: returns the configured ASERT anchor time, falling back to
/// `genesis_data.timestamp` if unset or zero.
#[inline(always)]
pub fn genesis_timestamp(genesis_data: &GenesisData) -> u32 {
    #[cfg(feature = "sim")]
    {
        let anchor = *SIM_ASERT_ANCHOR_TIME.get().unwrap_or(&0);
        if anchor == 0 {
            genesis_data.timestamp
        } else {
            anchor as u32
        }
    }
    #[cfg(not(feature = "sim"))]
    {
        genesis_data.timestamp
    }
}

/// Return the genesis target (bits).
///
/// Production: returns the fixed regtest maximum target.
/// Sim: computes the steady-state target for the configured network
/// hashrate so the chain starts already regulated. Falls back to the
/// fixed target if network hashrate is unset or zero.
/// Runs once at startup so `#[inline]` (not always) is sufficient.
#[inline]
pub fn anchor_target() -> CompactTarget {
    #[cfg(feature = "sim")]
    {
        let hps = *SIM_NETWORK_HASHRATE.get().unwrap_or(&0);
        if hps == 0 {
            CompactTarget::from_consensus(0x1b4188f5)
        } else {
            pool_difficulty::anchor_target_for_network_hashrate(hps as f64)
        }
    }
    #[cfg(not(feature = "sim"))]
    {
        CompactTarget::from_consensus(0x1b4188f5)
    }
}

/// Return the Bitcoin Cash genesis target (bits).
///
/// Production: the one Bitcoin Cash share chain's anchor and ceiling,
/// [`MINI_ANCHOR_TARGET`].
/// Sim: the steady-state target of the configured network hashrate, as
/// [`anchor_target`] computes it, so the chain starts already regulated, as
/// the sim always has. Its ceiling is then
/// [`crate::shares::share_block::MAX_POOL_TARGET`]
/// ([`crate::shares::bch_genesis::target_ceiling`]), which a regulated sim
/// chain does not reach. Falls back to [`MINI_ANCHOR_TARGET`] if network
/// hashrate is unset or zero.
#[inline]
pub fn bch_anchor_target() -> CompactTarget {
    #[cfg(feature = "sim")]
    {
        let hps = *SIM_NETWORK_HASHRATE.get().unwrap_or(&0);
        if hps == 0 {
            CompactTarget::from_consensus(MINI_ANCHOR_TARGET)
        } else {
            pool_difficulty::anchor_target_for_network_hashrate(hps as f64)
        }
    }
    #[cfg(not(feature = "sim"))]
    {
        CompactTarget::from_consensus(MINI_ANCHOR_TARGET)
    }
}

// ---------------------------------------------------------------------------
// pow_meets
// ---------------------------------------------------------------------------

/// Proof-of-work gate: does `hash` meet `target`?
///
/// Production: real PoW check via `target.is_met_by(hash)`.
/// Sim: always returns `true` -- the no-PoW load test emits structurally
/// valid shares whose nonce satisfies no target. The sim feature must
/// never be enabled in a release build.
#[inline(always)]
pub fn pow_meets(target: Target, hash: BlockHash) -> bool {
    #[cfg(feature = "sim")]
    {
        let _ = (target, hash);
        true
    }
    #[cfg(not(feature = "sim"))]
    {
        target.is_met_by(hash)
    }
}

/// Weak-share gate: does `hash` miss `target`? A weak share's hash must miss
/// its own share target, or it is a full share (`shares::weak`).
///
/// Production: `!target.is_met_by(hash)`.
/// Sim: always returns `true`, as [`pow_meets`] always meets: the sim's
/// emitter decides which of its synthetic proofs are weak shares.
#[inline(always)]
pub fn pow_misses(target: Target, hash: BlockHash) -> bool {
    #[cfg(feature = "sim")]
    {
        let _ = (target, hash);
        true
    }
    #[cfg(not(feature = "sim"))]
    {
        !target.is_met_by(hash)
    }
}

// ---------------------------------------------------------------------------
// propagation delay
// ---------------------------------------------------------------------------

/// Set the sim propagation delay base value (milliseconds).
/// Called once at startup by the sim binary. Does not exist in production builds.
#[cfg(feature = "sim")]
pub fn init_propagation_delay(ms: u64) {
    SIM_PROPAGATION_DELAY_MS.set(ms).ok();
}

/// Spawn a delayed broadcast of a share block to peers, with `bch_headers`,
/// the Bitcoin Cash headers it carries, as a production node sends them.
///
/// Computes a jittered delay from the configured base propagation delay,
/// then spawns a task that sleeps and sends. All delay/jitter complexity
/// lives here. With `alter_weak_copy_every` set, some copies carrying weak
/// shares go out altered ([`alter_weak_copy`]). Does not exist in production
/// builds.
#[cfg(feature = "sim")]
pub fn spawn_delayed_broadcast(
    swarm_tx: tokio::sync::mpsc::Sender<SwarmSend<ResponseChannel<Message>>>,
    share_block: ShareBlock,
    bch_headers: Vec<bitcoin::block::Header>,
) {
    let mut share_block = share_block;
    alter_weak_copy(&mut share_block);
    let base = *SIM_PROPAGATION_DELAY_MS.get().unwrap_or(&0);
    let delay = if base == 0 {
        std::time::Duration::ZERO
    } else {
        let jitter = (base as f64 * 0.5 * (2.0 * rand::random::<f64>() - 1.0)) as i64;
        std::time::Duration::from_millis((base as i64 + jitter).max(0) as u64)
    };
    tokio::spawn(async move {
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        if swarm_tx
            .send(SwarmSend::BroadcastBlock(share_block, bch_headers))
            .await
            .is_err()
        {
            tracing::error!("Failed to broadcast share block");
        }
    });
}

// ---------------------------------------------------------------------------
// altered weak share copies
// ---------------------------------------------------------------------------

/// Set how often a broadcast carrying weak shares goes out altered
/// ([`alter_weak_copy`]); zero never alters. Called once at startup by the
/// sim binary. Does not exist in production builds.
#[cfg(feature = "sim")]
pub fn init_alter_weak_copy_every(every: u64) {
    if every > 0 {
        SIM_ALTER_WEAK_COPY_EVERY.set(every).ok();
    }
}

/// Alter the copy of a share block about to be broadcast as a peer serving
/// an altered copy of an honest share would: of the broadcasts that carry
/// weak shares, every `alter_weak_copy_every`-th has its first weak share's
/// coinbase value raised by one satoshi. Only this copy changes; the store
/// and the answers to block requests keep the share as it was validated.
/// Does not exist in production builds.
#[cfg(feature = "sim")]
fn alter_weak_copy(share_block: &mut ShareBlock) {
    if let Some(every) = SIM_ALTER_WEAK_COPY_EVERY.get()
        && !share_block.weak_shares.is_empty()
    {
        let carriers = SIM_WEAK_CARRIER_BROADCASTS.fetch_add(1, Ordering::Relaxed) + 1;
        if carriers.is_multiple_of(*every) {
            let block_hash = share_block.block_hash();
            let weak_share = &mut share_block.weak_shares[0];
            weak_share.coinbase_value = weak_share.coinbase_value.wrapping_add(1);
            tracing::info!(
                "Sim: broadcasting share {block_hash} with weak share {} altered: coinbase value one satoshi higher",
                weak_share.pow_hash()
            );
        }
    }
}

/// Whether a new Bitcoin Cash share relayed to peers lists its carried weak
/// shares by proof-of-work hash (`ShareWithWeakHashes`), and leaves out large
/// coinbase outputs (`ShareWithoutPayouts`).
///
/// Production: always.
/// Sim: unless this copy was altered ([`alter_weak_copy`]): an altered weak
/// share keeps its proof-of-work hash, so listing the hashes would relay the
/// honest share, and the altered copy goes whole instead.
#[inline(always)]
pub fn relays_weak_shares_by_hash(share_block: &crate::shares::share_block::ShareBlock) -> bool {
    #[cfg(feature = "sim")]
    {
        crate::shares::weak::weak_root(&share_block.weak_shares) == share_block.header.weak_root
    }
    #[cfg(not(feature = "sim"))]
    {
        let _ = share_block;
        true
    }
}

// ---------------------------------------------------------------------------
// refusing to carry others' weak shares
// ---------------------------------------------------------------------------

/// Make this node carry only weak shares paying `own`, its emitter's share
/// owner, as a node in a coalition refusing to carry others' weak shares
/// would. Called once at startup by the sim binary. Does not exist in
/// production builds.
#[cfg(feature = "sim")]
pub fn init_carry_only_own_weak_shares(own: p2poolv2_wallet::share_owner::ShareOwner) {
    SIM_CARRY_ONLY_OWN_WEAK_SHARES.set(own).ok();
}

/// Whether a share this node builds may carry `weak_share`.
///
/// Production: always.
/// Sim: unless the node carries only its own weak shares
/// ([`init_carry_only_own_weak_shares`]) and `weak_share` pays another
/// miner.
#[inline(always)]
pub fn carries_weak_share(weak_share: &crate::shares::weak::WeakShare) -> bool {
    #[cfg(feature = "sim")]
    {
        SIM_CARRY_ONLY_OWN_WEAK_SHARES
            .get()
            .is_none_or(|own| weak_share.header.miner_address == *own)
    }
    #[cfg(not(feature = "sim"))]
    {
        let _ = weak_share;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitcoin::hashes::Hash;

    #[test]
    fn test_ideal_block_time_returns_production_default() {
        assert_eq!(ideal_block_time(), 10);
    }

    #[test]
    fn test_half_life_returns_production_default() {
        assert_eq!(half_life(), 600);
    }

    #[test]
    #[cfg(not(feature = "sim"))]
    fn test_pow_meets_rejects_hash_above_target() {
        let hard_target = Target::from_compact(CompactTarget::from_consensus(0x01010000));
        let high_hash = BlockHash::from_byte_array([0xff; 32]);
        assert!(!pow_meets(hard_target, high_hash));
    }

    #[test]
    #[cfg(feature = "sim")]
    fn test_pow_meets_always_passes_in_sim() {
        let hard_target = Target::from_compact(CompactTarget::from_consensus(0x01010000));
        let high_hash = BlockHash::from_byte_array([0xff; 32]);
        assert!(pow_meets(hard_target, high_hash));
    }

    #[test]
    fn test_pow_meets_accepts_hash_below_target() {
        use bitcoin::hashes::Hash;
        let easy_target = Target::MAX;
        let hash = BlockHash::all_zeros();
        assert!(pow_meets(easy_target, hash));
    }
}
