// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The consensus check: a block proposal (BIP 22/23) the node checks
//! without proof of work.
//!
//! A proposal of a coinbase plus a payload, whose coinbase claims the
//! subsidy plus the payload's fee, passes only if every transaction is
//! valid on the template's parent and the fee is at least what was
//! counted: a coinbase may claim less than the block allows, never more.
//! So one call proves the payload valid and its fee real. The subsidy is
//! the template's coinbase value less the fees it lists
//! ([`BlockTemplate::subsidy`]). A Template Provider lists none, so on its
//! template the coinbase claims the payload's fee alone, which shows nothing
//! about that fee. A proposal of a whole template with every held payload,
//! its coinbase claiming the template's whole coinbase value, checks that
//! they also hold together, and then every fee is proved.

use crate::stratum::work::block_template::BlockTemplate;
use crate::stratum::work::error::WorkError;
use bitcoin::absolute::LockTime;
use bitcoin::block::{Header, Version};
use bitcoin::blockdata::opcodes::OP_TRUE;
use bitcoin::hashes::Hash;
use bitcoin::script::Builder;
use bitcoin::transaction::Version as TransactionVersion;
use bitcoin::{
    Amount, Block, BlockHash, CompactTarget, OutPoint, ScriptBuf, Sequence, Transaction, TxIn,
    TxMerkleNode, TxOut, Txid, Witness,
};
use std::str::FromStr;

/// Bytes the proposal coinbase pads its unlocking script with, so the
/// coinbase is over the 65 bytes Bitcoin Cash consensus requires of every
/// transaction.
const COINBASE_PADDING: [u8; 8] = *b"p2pooloo";

/// Sort `transactions` into canonical transaction order, as every Bitcoin
/// Cash block lists them after the coinbase: ascending by txid as it is
/// displayed (`BlockTemplate::validate_bch` checks the same order).
pub fn canonical_order(transactions: &mut [Transaction]) {
    transactions.sort_by_cached_key(|transaction| ctor_key(&transaction.compute_txid()));
}

/// The key canonical order sorts by: the txid's bytes as displayed.
pub fn ctor_key(txid: &Txid) -> [u8; 32] {
    let mut key = *txid.as_byte_array();
    key.reverse();
    key
}

/// A coinbase for a proposal on `template` that pays `value` satoshis to a
/// script anyone can spend. It never leaves this node: the node checks the
/// block and keeps nothing.
pub fn proposal_coinbase(height: u32, value: u64) -> Transaction {
    let script_sig = Builder::new()
        .push_int(i64::from(height))
        .push_slice(COINBASE_PADDING)
        .into_script();
    Transaction {
        version: TransactionVersion::ONE,
        lock_time: LockTime::ZERO,
        input: vec![TxIn {
            previous_output: OutPoint::null(),
            script_sig,
            sequence: Sequence::MAX,
            witness: Witness::new(),
        }],
        output: vec![TxOut {
            value: Amount::from_sat(value),
            script_pubkey: ScriptBuf::from_bytes(vec![OP_TRUE.to_u8()]),
        }],
    }
}

/// A block on `template`'s parent holding a coinbase that claims
/// `coinbase_value` and `transactions`, which this sorts into canonical
/// order. Its header carries the template's version, nBits and current
/// time, and no proof of work: only a proposal may carry it.
pub fn proposal_block(
    template: &BlockTemplate,
    mut transactions: Vec<Transaction>,
    coinbase_value: u64,
) -> Result<Block, WorkError> {
    let invalid = |message: String| WorkError { message };
    let prev_blockhash = BlockHash::from_str(&template.previousblockhash)
        .map_err(|error| invalid(format!("Invalid template parent: {error}")))?;
    let bits = u32::from_str_radix(&template.bits, 16)
        .map(CompactTarget::from_consensus)
        .map_err(|error| invalid(format!("Invalid template bits: {error}")))?;
    canonical_order(&mut transactions);
    let mut txdata = Vec::with_capacity(transactions.len() + 1);
    txdata.push(proposal_coinbase(template.height, coinbase_value));
    txdata.extend(transactions);
    let mut block = Block {
        header: Header {
            version: Version::from_consensus(template.version),
            prev_blockhash,
            merkle_root: TxMerkleNode::all_zeros(),
            time: template.curtime,
            bits,
            nonce: 0,
        },
        txdata,
    };
    block.header.merkle_root = block
        .compute_merkle_root()
        .ok_or_else(|| invalid("A proposal block has no transactions".to_string()))?;
    Ok(block)
}

#[cfg(test)]
mod tests;
