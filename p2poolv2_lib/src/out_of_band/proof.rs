// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Double-spend proofs: the warning a merchant's node raises when a coin
//! its mempool sees spent is spent a second way.
//!
//! A node makes the proof itself when a second spend reaches it, but it
//! refuses a non-standard transaction before that path, so it never makes
//! one for a payload. The out-of-band service holds both spends, the
//! payload and the public payment, and builds the proof as BCHN does
//! (`DoubleSpendProof::create`, `src/dsproof/dsproof_create.cpp`): for each
//! spend, what its signature covers besides the coin (version, the input's
//! sequence, lock time, and the hashes of the outpoints, sequences and
//! outputs its sighash type commits to) and the signature itself. The
//! receiving node checks both signatures with the public key of the spend
//! in its mempool, so neither spend has to be standard.
//!
//! Proofs cover P2PKH coins only, and no proof can be made for a signature
//! that sets `SIGHASH_UTXOS`. A node scores every invalid proof against the
//! peer that sent it, so nothing is built that BCHN would refuse.

use crate::shares::bch_script::{p2pkh_hash, verify_signature};
use crate::shares::bch_sighash::{CommittedHashes, SighashError, SighashType};
use bitcoin::consensus::Encodable;
use bitcoin::consensus::encode::VarInt;
use bitcoin::hashes::{Hash, hash160, sha256d};
use bitcoin::script::Instruction;
use bitcoin::{OutPoint, Script, Transaction};
use std::cmp::Ordering;

/// The message a proof travels in: `dsproof-beta` in BCHN
/// (`NetMsgType::DSPROOF`, `src/protocol.cpp`), Knuth and Flowee. A
/// setting, since the name drops `-beta` once the proof is final.
pub const DEFAULT_PROOF_MESSAGE: &str = "dsproof-beta";

/// Why no proof can be made.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProofError {
    /// The two spends are one transaction.
    #[error("the two spends are the same transaction")]
    SameTransaction,
    /// A spend has no input spending the coin.
    #[error("spend {0} does not spend the coin")]
    NotSpending(usize),
    /// The coin is not P2PKH.
    #[error("the coin is not P2PKH")]
    NotP2pkh,
    /// A spend's unlocking script does not start with a signature push.
    #[error("spend {0} has no signature")]
    NoSignature(usize),
    /// A spend's signature has a sighash type no proof can carry.
    #[error("spend {spend}: {error}")]
    Sighash { spend: usize, error: SighashError },
    /// The two spends commit to the same things with the same signature.
    #[error("the two spends carry the same signature over the same data")]
    SameSpender,
    /// A spend's unlocking script or signature does not verify against the coin.
    #[error("spend does not verify against the coin: {0}")]
    InvalidSignature(String),
}

/// Check that `transaction` validly spends the P2PKH `coin` worth
/// `coin_value` satoshis locked by `coin_script`, so a proof built from it
/// cannot score the sender as a bad peer.
pub fn verify_p2pkh_spend(
    transaction: &Transaction,
    coin: OutPoint,
    coin_value: u64,
    coin_script: &Script,
) -> Result<(), ProofError> {
    let pubkey_hash = p2pkh_hash(coin_script.as_bytes()).ok_or(ProofError::NotP2pkh)?;
    let (input_index, input) = transaction
        .input
        .iter()
        .enumerate()
        .find(|(_, input)| input.previous_output == coin)
        .ok_or(ProofError::NotSpending(0))?;
    let mut instructions = input.script_sig.instructions();
    let signature = match instructions.next() {
        Some(Ok(Instruction::PushBytes(bytes))) if !bytes.is_empty() => bytes.as_bytes(),
        _ => return Err(ProofError::NoSignature(0)),
    };
    let public_key = match instructions.next() {
        Some(Ok(Instruction::PushBytes(bytes))) => bytes.as_bytes(),
        _ => {
            return Err(ProofError::InvalidSignature(
                "missing public key push".to_string(),
            ));
        }
    };
    if instructions.next().is_some() {
        return Err(ProofError::InvalidSignature(
            "unexpected extra script data".to_string(),
        ));
    }
    let key_ok = matches!(
        (public_key.len(), public_key.first()),
        (33, Some(0x02 | 0x03)) | (65, Some(0x04))
    );
    if !key_ok {
        return Err(ProofError::InvalidSignature(
            "invalid public key encoding".to_string(),
        ));
    }
    if hash160::Hash::hash(public_key).as_byte_array() != pubkey_hash {
        return Err(ProofError::InvalidSignature(
            "public key does not match coin hash".to_string(),
        ));
    }
    verify_signature(
        transaction,
        input_index,
        coin_script.as_bytes(),
        coin_value,
        signature,
        public_key,
    )
    .map_err(|error| ProofError::InvalidSignature(error.to_string()))
}

/// One spend of the coin, as a proof carries it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Spender {
    version: u32,
    sequence: u32,
    lock_time: u32,
    hashes: CommittedHashes,
    /// The signature, with its sighash type byte last.
    signature: Vec<u8>,
}

impl Spender {
    /// Spend `index` (0 or 1, for errors) of `coin`: `transaction`.
    fn of(transaction: &Transaction, coin: OutPoint, index: usize) -> Result<Self, ProofError> {
        let (input_index, input) = transaction
            .input
            .iter()
            .enumerate()
            .find(|(_, input)| input.previous_output == coin)
            .ok_or(ProofError::NotSpending(index))?;
        let signature = match input.script_sig.instructions().next() {
            Some(Ok(Instruction::PushBytes(bytes))) if !bytes.is_empty() => bytes.as_bytes(),
            _ => return Err(ProofError::NoSignature(index)),
        };
        let hash_type = signature[signature.len() - 1];
        let sighash_type =
            SighashType::from_byte(hash_type).map_err(|error| ProofError::Sighash {
                spend: index,
                error,
            })?;
        Ok(Self {
            version: transaction.version.0 as u32,
            sequence: input.sequence.to_consensus_u32(),
            lock_time: transaction.lock_time.to_consensus_u32(),
            hashes: sighash_type.committed_hashes(transaction, input_index),
            signature: signature.to_vec(),
        })
    }

    /// BCHN's order: by the outputs hash, then the outpoints hash, each
    /// compared as a 256-bit number (`base_blob::Compare`), so most
    /// significant byte, the last one hashed, first.
    fn cmp_canonical(&self, other: &Self) -> Ordering {
        let as_number = |hash: &[u8; 32]| {
            let mut reversed = *hash;
            reversed.reverse();
            reversed
        };
        as_number(&self.hashes.outputs)
            .cmp(&as_number(&other.hashes.outputs))
            .then_with(|| as_number(&self.hashes.prevouts).cmp(&as_number(&other.hashes.prevouts)))
    }

    fn encode(&self, bytes: &mut Vec<u8>) {
        bytes.extend_from_slice(&self.version.to_le_bytes());
        bytes.extend_from_slice(&self.sequence.to_le_bytes());
        bytes.extend_from_slice(&self.lock_time.to_le_bytes());
        bytes.extend_from_slice(&self.hashes.prevouts);
        bytes.extend_from_slice(&self.hashes.sequences);
        bytes.extend_from_slice(&self.hashes.outputs);
        // One push: the signature.
        encode_into(&VarInt(1), bytes);
        encode_into(&VarInt(self.signature.len() as u64), bytes);
        bytes.extend_from_slice(&self.signature);
    }
}

/// A proof that two signed transactions spend one P2PKH coin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoubleSpendProof {
    coin: OutPoint,
    first: Spender,
    second: Spender,
}

impl DoubleSpendProof {
    /// The proof that `one` and `other` both spend `coin`, locked by
    /// `coin_script`. The order of the two does not matter: the proof puts
    /// them in BCHN's order.
    ///
    /// Signatures are taken as they are: both spends have passed the
    /// node's script checks, the payload in a block proposal and the
    /// payment in its mempool.
    pub fn build(
        coin: OutPoint,
        coin_script: &Script,
        one: &Transaction,
        other: &Transaction,
    ) -> Result<Self, ProofError> {
        if !coin_script.is_p2pkh() {
            return Err(ProofError::NotP2pkh);
        }
        if one.compute_txid() == other.compute_txid() {
            return Err(ProofError::SameTransaction);
        }
        let mut first = Spender::of(one, coin, 0)?;
        let mut second = Spender::of(other, coin, 1)?;
        if first == second {
            return Err(ProofError::SameSpender);
        }
        if first.cmp_canonical(&second) == Ordering::Greater {
            std::mem::swap(&mut first, &mut second);
        }
        Ok(Self {
            coin,
            first,
            second,
        })
    }

    /// The coin both spends spend.
    pub fn coin(&self) -> OutPoint {
        self.coin
    }

    /// The proof as it goes on the wire: the coin, then each spend.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(36 + 2 * (12 + 96 + 2 + 74));
        encode_into(&self.coin, &mut bytes);
        self.first.encode(&mut bytes);
        self.second.encode(&mut bytes);
        bytes
    }

    /// Its id, as BCHN's `getdsproof` shows it: the double SHA256 of its
    /// bytes.
    pub fn id(&self) -> sha256d::Hash {
        sha256d::Hash::hash(&self.to_bytes())
    }
}

/// Proofs the service can queue for [`send_proofs`].
pub const PROOF_CHANNEL_CAPACITY: usize = 64;

/// Hand each proof from `proofs` to the node at `address` (its P2P port,
/// `HOST:PORT`, on the network with `magic`) in a `message`, as a peer.
/// The node checks it against its mempool and passes it on to its peers,
/// and wallets, as it does a proof of its own. Runs until the service
/// stops.
pub async fn send_proofs(
    mut proofs: tokio::sync::mpsc::Receiver<DoubleSpendProof>,
    address: String,
    magic: bitcoin::p2p::Magic,
    message: String,
) {
    while let Some(proof) = proofs.recv().await {
        match crate::stratum::node_p2p_listener::deliver(
            &address,
            magic,
            &message,
            proof.to_bytes(),
        )
        .await
        {
            Ok(()) => tracing::info!(
                "Sent double-spend proof {} for {} to the node at {address}",
                proof.id(),
                proof.coin()
            ),
            Err(error) => tracing::warn!(
                "Double-spend proof {} for {} not sent to the node at {address}: {}",
                proof.id(),
                proof.coin(),
                error.message
            ),
        }
    }
}

/// Consensus-encode into an in-memory buffer, which cannot fail.
fn encode_into<T: Encodable>(value: &T, bytes: &mut Vec<u8>) {
    value
        .consensus_encode(bytes)
        .expect("encoding into a Vec does not fail");
}

#[cfg(test)]
mod tests;
