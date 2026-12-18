// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The checks that need no script, run before a payload costs the node a
//! block proposal.

use crate::out_of_band::payload::Payload;
use bitcoin::script::Instruction;
use bitcoin::{OutPoint, ScriptBuf};
use std::collections::HashMap;
use std::fmt;

/// The most inputs a payload may have in all, as in the lab. Each is a coin
/// the node looks up before any script runs.
pub const DEFAULT_MAX_INPUTS: usize = 500;

/// `SIGHASH_UTXOS` (May 2023): the signature also covers every input's
/// coin. As BCHN reads its double-spend proofs, no proof can be made for a
/// P2PKH spend signed this way, so a merchant would get no warning.
pub const SIGHASH_UTXOS: u8 = 0x20;

/// A coin as the node reports it: unspent, counting its mempool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Coin {
    /// The coin's value in satoshis.
    pub value: u64,
    /// The script it is locked by.
    pub script_pubkey: ScriptBuf,
    /// Its confirmations: 0 for a coin of a mempool transaction.
    pub confirmations: u32,
}

/// Why a payload is refused before its proposal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// More inputs than the cap.
    TooManyInputs { count: usize, cap: usize },
    /// A coin it spends is spent already, counting the mempool, or never
    /// existed: the node's `bad-txns-inputs-missingorspent`. For a note
    /// this is the one honest failure, a lost race.
    MissingOrSpent(OutPoint),
    /// A coin it spends is only in the mempool. A payload spends confirmed
    /// coins or its own package's.
    Unconfirmed(OutPoint),
    /// Its outputs are worth more than its inputs, or a sum overflows.
    OutputsOverInputs,
    /// A P2PKH input of this transaction (index in the package) is signed
    /// with [`SIGHASH_UTXOS`].
    SighashUtxos { transaction: usize, input: usize },
}

impl Refusal {
    /// Whether this is a lost race: a coin spent first. Every other refusal
    /// shows the payload was never going to be valid.
    pub fn is_lost_race(&self) -> bool {
        matches!(self, Self::MissingOrSpent(_))
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooManyInputs { count, cap } => {
                write!(f, "{count} inputs, more than the {cap} allowed")
            }
            Self::MissingOrSpent(outpoint) => {
                write!(f, "{outpoint} is spent or does not exist")
            }
            Self::Unconfirmed(outpoint) => {
                write!(f, "{outpoint} is not confirmed and not in the package")
            }
            Self::OutputsOverInputs => write!(f, "outputs are worth more than inputs"),
            Self::SighashUtxos { transaction, input } => write!(
                f,
                "transaction {transaction} input {input} is a P2PKH spend signed with SIGHASH_UTXOS, for which no double-spend proof can be made"
            ),
        }
    }
}

impl std::error::Error for Refusal {}

/// Check `payload` against `coins`, the node's answer for each of its
/// external inputs (`None`: spent or unknown), and return its fee: every
/// input's value less every output's, over the whole package.
///
/// The inputs are checked in order, so the refusal names the first coin
/// that fails.
pub fn judge(
    payload: &Payload,
    coins: &HashMap<OutPoint, Option<Coin>>,
    max_inputs: usize,
) -> Result<u64, Refusal> {
    let count = payload.input_count();
    if count > max_inputs {
        return Err(Refusal::TooManyInputs {
            count,
            cap: max_inputs,
        });
    }
    let package_outputs: HashMap<OutPoint, (u64, &ScriptBuf)> = payload
        .transactions()
        .iter()
        .zip(payload.txids())
        .flat_map(|(transaction, txid)| {
            transaction
                .output
                .iter()
                .enumerate()
                .map(move |(vout, output)| {
                    (
                        OutPoint::new(*txid, vout as u32),
                        (output.value.to_sat(), &output.script_pubkey),
                    )
                })
        })
        .collect();
    let mut inputs: u64 = 0;
    let mut outputs: u64 = 0;
    for (index, transaction) in payload.transactions().iter().enumerate() {
        for (input_index, input) in transaction.input.iter().enumerate() {
            let outpoint = input.previous_output;
            let (value, script_pubkey) = match package_outputs.get(&outpoint) {
                Some(&(value, script_pubkey)) => (value, script_pubkey),
                None => match coins.get(&outpoint) {
                    Some(Some(coin)) if coin.confirmations == 0 => {
                        return Err(Refusal::Unconfirmed(outpoint));
                    }
                    Some(Some(coin)) => (coin.value, &coin.script_pubkey),
                    _ => return Err(Refusal::MissingOrSpent(outpoint)),
                },
            };
            if script_pubkey.is_p2pkh() && signs_with_sighash_utxos(&input.script_sig) {
                return Err(Refusal::SighashUtxos {
                    transaction: index,
                    input: input_index,
                });
            }
            inputs = inputs
                .checked_add(value)
                .ok_or(Refusal::OutputsOverInputs)?;
        }
        for output in &transaction.output {
            outputs = outputs
                .checked_add(output.value.to_sat())
                .ok_or(Refusal::OutputsOverInputs)?;
        }
    }
    inputs
        .checked_sub(outputs)
        .ok_or(Refusal::OutputsOverInputs)
}

/// Whether a P2PKH unlocking script, `<signature> <public key>`, carries a
/// signature whose hash type sets [`SIGHASH_UTXOS`]. A script of any other
/// shape is left to the consensus check, which refuses it.
pub fn signs_with_sighash_utxos(script_sig: &ScriptBuf) -> bool {
    let mut instructions = script_sig.instructions();
    match instructions.next() {
        Some(Ok(Instruction::PushBytes(signature))) => signature
            .as_bytes()
            .last()
            .is_some_and(|hash_type| hash_type & SIGHASH_UTXOS != 0),
        _ => false,
    }
}

#[cfg(test)]
mod tests;
