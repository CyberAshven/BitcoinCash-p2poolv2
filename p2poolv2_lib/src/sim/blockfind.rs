// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Statistical block-find submission.
//!
//! When the emitter's Bernoulli draw says a share is also a bitcoin block, we
//! submit a real block to the shared regtest bitcoind. The emitter has already
//! ground the share's nonce to agree with the draw
//! ([`grind_to_block_decision`]), so the block is the share's own header, as
//! a real share that found a block is (`found-block-on-chain`). The share's
//! bitcoin coinbase already carries the PPLNS payout distribution (built from
//! the window via the notify path), so we reuse it: assemble the full block,
//! and submit. The real path then runs for free — ZMQ `hashblock` → GBT refresh →
//! re-notify across all nodes → bitcoin confirmation → payout. This exercises
//! the block-submit + payout path and the re-template fanout under load.
//!
//! Only compiled under the `sim` feature. See docs/simulation/load-test-plan.md.

use crate::stratum::block_submit::submit_block;
use crate::stratum::message_handlers::submit::build_full_block;
use crate::stratum::work::block_template::BlockTemplate;
use bitcoin::BlockHash;
use bitcoin::block::Header;
use bitcoindrpc::BitcoindRpcClient;
use tracing::{info, warn};

/// Upper bound on grind iterations. Regtest meets target ~50% per nonce, so
/// this is about 2^128 likelihood, not 2^7, so fully absurd.
const MAX_GRIND: u64 = 1 << 7;

/// Grind the regtest nonce until the header meets its (trivial) target, then
/// assemble and submit the full block. Reuses `coinbase` (which carries the
/// PPLNS payout) and the template's transactions. A header from the emitter
/// already meets the target, so the grind takes no step and the block is the
/// share's own header.
///
/// `prev_share_blockhash` is the paying share's parent, the anchor its payout
/// was computed from. It is logged so the sim harness's maturity check
/// (`cargo sim maturity-check`) can map each bitcoin block to the paying
/// share's height.
pub async fn submit_sim_block(
    mut header: Header,
    coinbase: bitcoin::Transaction,
    template: &BlockTemplate,
    prev_share_blockhash: BlockHash,
    client: &BitcoindRpcClient,
) {
    let target = bitcoin::Target::from_compact(header.bits);

    let mut grinds = 0u64;
    while !target.is_met_by(header.block_hash()) {
        header.nonce = header.nonce.wrapping_add(1);
        grinds += 1;
        if grinds >= MAX_GRIND {
            warn!("sim block-find: gave up grinding after {grinds} nonces (target too hard?)");
            return;
        }
    }

    info!(
        "sim block-find: header meets regtest target after {grinds} grind(s), submitting block {} at height {} prev_share {}",
        header.block_hash(),
        template.height,
        prev_share_blockhash
    );

    match build_full_block(header, coinbase, template) {
        Ok(block) => {
            submit_block(&block, client).await;
        }
        Err(error) => warn!("sim block-find: invalid template: {error}"),
    }
}

/// Grind `header`'s nonce until it meets its own nBits exactly when
/// `is_block`, and report whether it got there.
///
/// A share whose bitcoin header meets the nBits found a block, and is paid
/// only when that block is on the chain (`found-block-on-chain`). So a share
/// the emitter draws as a block carries the header [`submit_sim_block`]
/// submits, and any other share misses the target, as a real miner's share
/// does. On regtest, whose target is about half the hash space, either takes
/// one or two nonces.
pub fn grind_to_block_decision(header: &mut Header, is_block: bool) -> bool {
    let target = bitcoin::Target::from_compact(header.bits);
    for _ in 0..MAX_GRIND {
        if target.is_met_by(header.block_hash()) == is_block {
            return true;
        }
        header.nonce = header.nonce.wrapping_add(1);
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitcoin::hashes::Hash;
    use bitcoin::{CompactTarget, TxMerkleNode};

    fn regtest_header(nonce: u32) -> Header {
        Header {
            version: bitcoin::block::Version::from_consensus(0x2000_0000),
            prev_blockhash: BlockHash::all_zeros(),
            merkle_root: TxMerkleNode::all_zeros(),
            time: 1_700_000_000,
            bits: CompactTarget::from_consensus(0x207f_ffff),
            nonce,
        }
    }

    #[test]
    fn a_header_is_ground_to_agree_with_the_block_draw() {
        for nonce in 0..32 {
            for is_block in [true, false] {
                let mut header = regtest_header(nonce);
                assert!(grind_to_block_decision(&mut header, is_block));
                let meets =
                    bitcoin::Target::from_compact(header.bits).is_met_by(header.block_hash());
                assert_eq!(meets, is_block, "nonce {nonce} drawn as block {is_block}");
            }
        }
    }
}
