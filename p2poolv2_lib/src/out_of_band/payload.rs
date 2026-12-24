// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! A payload: one refused transaction, or a package of them, parent first.

use bitcoin::consensus::{deserialize, deserialize_partial, serialize};
use bitcoin::hashes::Hash;
use bitcoin::{OutPoint, Transaction, Txid};
use std::collections::{HashMap, HashSet};
use std::fmt;

/// The most transactions one package may hold, as in the lab. A package is
/// all or nothing, so a longer one makes a failure cost more checks.
pub const MAX_PACKAGE_TRANSACTIONS: usize = 25;

/// The smallest transaction Bitcoin Cash consensus allows since Upgrade 9
/// (BCHN refuses 63 and 64 bytes). Knuth still takes them
/// (k-nuth/kth#1128), so a service on Knuth alone would otherwise mine a
/// block every BCHN node refuses; the check is the same on every node.
pub const MIN_TRANSACTION_SIZE: usize = 65;

/// The largest transaction Bitcoin Cash consensus allows.
pub const MAX_TRANSACTION_SIZE: usize = 1_000_000;

/// Why bytes handed in are not a payload. None of these needs the node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PayloadError {
    /// No transaction at all.
    Empty,
    /// More than [`MAX_PACKAGE_TRANSACTIONS`].
    TooManyTransactions(usize),
    /// The bytes at this index are not one Bitcoin Cash transaction: they
    /// do not decode, carry trailing bytes, or decode as a Bitcoin witness
    /// transaction, which Bitcoin Cash has none of.
    NotATransaction(usize),
    /// The transaction at this index is under [`MIN_TRANSACTION_SIZE`].
    TooSmall { index: usize, size: usize },
    /// The transaction at this index is over [`MAX_TRANSACTION_SIZE`].
    TooLarge { index: usize, size: usize },
    /// The transaction at this index is a coinbase.
    Coinbase(usize),
    /// The transaction at this index has no input or no output.
    NoInputsOrOutputs(usize),
    /// The same transaction twice.
    Duplicate(Txid),
    /// Two inputs of the package spend the same coin.
    SpendsTwice(OutPoint),
    /// The transaction at this index spends a package transaction that
    /// comes after it: a package lists parents first.
    ChildBeforeParent(usize),
    /// The transaction at this index spends an output its package parent
    /// does not have.
    NoSuchParentOutput(OutPoint),
}

impl fmt::Display for PayloadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => write!(f, "no transaction"),
            Self::TooManyTransactions(count) => write!(
                f,
                "{count} transactions, more than a package's {MAX_PACKAGE_TRANSACTIONS}"
            ),
            Self::NotATransaction(index) => {
                write!(f, "transaction {index} is not a Bitcoin Cash transaction")
            }
            Self::TooSmall { index, size } => write!(
                f,
                "transaction {index} is {size} bytes, under the {MIN_TRANSACTION_SIZE} consensus allows"
            ),
            Self::TooLarge { index, size } => write!(
                f,
                "transaction {index} is {size} bytes, over the {MAX_TRANSACTION_SIZE} consensus allows"
            ),
            Self::Coinbase(index) => write!(f, "transaction {index} is a coinbase"),
            Self::NoInputsOrOutputs(index) => {
                write!(f, "transaction {index} has no input or no output")
            }
            Self::Duplicate(txid) => write!(f, "transaction {txid} appears twice"),
            Self::SpendsTwice(outpoint) => write!(f, "two inputs spend {outpoint}"),
            Self::ChildBeforeParent(index) => write!(
                f,
                "transaction {index} spends a package transaction listed after it"
            ),
            Self::NoSuchParentOutput(outpoint) => {
                write!(f, "{outpoint} is not an output of its package parent")
            }
        }
    }
}

impl std::error::Error for PayloadError {}

/// Why bytes a peer sent for an id are not taken.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BytesError {
    /// They do not hash to the id: whoever sent them is at fault.
    WrongBytes,
    /// They hash to the id and are no payload: whoever named the id is at
    /// fault.
    NotAPayload(PayloadError),
}

/// One refused transaction, or a package of them in parent-to-child order.
/// A package is all or nothing: every check and every template takes the
/// whole of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Payload {
    transactions: Vec<Transaction>,
    txids: Vec<Txid>,
    sizes: Vec<usize>,
}

impl Payload {
    /// The payload of `raw`, one serialized transaction each, parent first.
    pub fn from_raw(raw: &[Vec<u8>]) -> Result<Self, PayloadError> {
        if raw.is_empty() {
            return Err(PayloadError::Empty);
        }
        if raw.len() > MAX_PACKAGE_TRANSACTIONS {
            return Err(PayloadError::TooManyTransactions(raw.len()));
        }
        let mut transactions = Vec::with_capacity(raw.len());
        for (index, bytes) in raw.iter().enumerate() {
            let transaction: Transaction =
                deserialize(bytes).map_err(|_| PayloadError::NotATransaction(index))?;
            // A Bitcoin witness encoding decodes too; re-encoding it gives
            // other bytes, as do trailing bytes the decoder refused above.
            if serialize(&transaction) != *bytes {
                return Err(PayloadError::NotATransaction(index));
            }
            transactions.push(transaction);
        }
        Self::from_transactions(transactions)
    }

    /// The payload of `transactions`, parent first.
    pub fn from_transactions(transactions: Vec<Transaction>) -> Result<Self, PayloadError> {
        if transactions.is_empty() {
            return Err(PayloadError::Empty);
        }
        if transactions.len() > MAX_PACKAGE_TRANSACTIONS {
            return Err(PayloadError::TooManyTransactions(transactions.len()));
        }
        let mut txids = Vec::with_capacity(transactions.len());
        let mut sizes = Vec::with_capacity(transactions.len());
        let mut position: HashMap<Txid, usize> = HashMap::new();
        for (index, transaction) in transactions.iter().enumerate() {
            if transaction
                .input
                .iter()
                .any(|input| !input.witness.is_empty())
            {
                return Err(PayloadError::NotATransaction(index));
            }
            let size = serialize(transaction).len();
            if size < MIN_TRANSACTION_SIZE {
                return Err(PayloadError::TooSmall { index, size });
            }
            if size > MAX_TRANSACTION_SIZE {
                return Err(PayloadError::TooLarge { index, size });
            }
            if transaction.is_coinbase() {
                return Err(PayloadError::Coinbase(index));
            }
            if transaction.input.is_empty() || transaction.output.is_empty() {
                return Err(PayloadError::NoInputsOrOutputs(index));
            }
            let txid = transaction.compute_txid();
            if position.insert(txid, index).is_some() {
                return Err(PayloadError::Duplicate(txid));
            }
            txids.push(txid);
            sizes.push(size);
        }
        let mut spent: HashSet<OutPoint> = HashSet::new();
        for (index, transaction) in transactions.iter().enumerate() {
            for input in &transaction.input {
                if !spent.insert(input.previous_output) {
                    return Err(PayloadError::SpendsTwice(input.previous_output));
                }
                if let Some(&parent) = position.get(&input.previous_output.txid) {
                    if parent >= index {
                        return Err(PayloadError::ChildBeforeParent(index));
                    }
                    if input.previous_output.vout as usize >= transactions[parent].output.len() {
                        return Err(PayloadError::NoSuchParentOutput(input.previous_output));
                    }
                }
            }
        }
        Ok(Self {
            transactions,
            txids,
            sizes,
        })
    }

    /// The payload whose transactions stand one after another in `bytes`,
    /// parent first, as someone pastes them.
    pub fn from_joined(bytes: &[u8]) -> Result<Self, PayloadError> {
        let (transactions, rest) = read_transactions(bytes);
        if !rest.is_empty() {
            return Err(PayloadError::NotATransaction(transactions.len()));
        }
        Self::from_transactions(transactions)
    }

    /// The payload named `id` in `bytes`, its transactions one after another
    /// as [`Self::bytes`] gives them.
    pub fn from_bytes(id: Txid, bytes: &[u8]) -> Result<Self, BytesError> {
        let (transactions, _) = read_transactions(bytes);
        // Encoding them again gives other bytes when something is left over.
        let is_exact = transactions
            .iter()
            .flat_map(serialize)
            .eq(bytes.iter().copied());
        // A lone transaction's id is the hash of its bytes, whatever they
        // are, so an id can name bytes that hold no transaction.
        if Txid::hash(bytes) == id {
            return if is_exact && transactions.len() == 1 {
                Self::from_transactions(transactions).map_err(BytesError::NotAPayload)
            } else {
                Err(BytesError::NotAPayload(PayloadError::NotATransaction(0)))
            };
        }
        let txids: Vec<Txid> = transactions.iter().map(Transaction::compute_txid).collect();
        // A Bitcoin witness is not in its transaction's txid, so whoever
        // sent the bytes may have put it there.
        let has_witness = transactions
            .iter()
            .flat_map(|transaction| &transaction.input)
            .any(|input| !input.witness.is_empty());
        if !is_exact || has_witness || txids.len() < 2 || id_of(&txids) != id {
            return Err(BytesError::WrongBytes);
        }
        Self::from_transactions(transactions).map_err(BytesError::NotAPayload)
    }

    /// The payload's transactions as one node sends them to another: each
    /// serialized, one after the other, parent first.
    pub fn bytes(&self) -> Vec<u8> {
        self.transactions.iter().flat_map(serialize).collect()
    }

    /// The transactions, parent first.
    pub fn transactions(&self) -> &[Transaction] {
        &self.transactions
    }

    /// The txids, parent first.
    pub fn txids(&self) -> &[Txid] {
        &self.txids
    }

    /// The serialized size of each transaction, parent first.
    pub fn sizes(&self) -> &[usize] {
        &self.sizes
    }

    /// The payload's size: every transaction's bytes.
    pub fn size(&self) -> u64 {
        self.sizes.iter().map(|&size| size as u64).sum()
    }

    /// The payload's id: its only txid, or for a package one hash over the
    /// txids in parent-to-child order (double SHA-256 of their internal
    /// bytes), which names the whole package as an envelope's commit does.
    pub fn id(&self) -> Txid {
        id_of(&self.txids)
    }

    /// Whether `txid` is one of the payload's transactions.
    pub fn contains(&self, txid: &Txid) -> bool {
        self.txids.contains(txid)
    }

    /// The coins the payload spends from outside itself, in input order.
    pub fn external_inputs(&self) -> Vec<OutPoint> {
        self.transactions
            .iter()
            .flat_map(|transaction| &transaction.input)
            .map(|input| input.previous_output)
            .filter(|outpoint| !self.contains(&outpoint.txid))
            .collect()
    }

    /// Every coin the payload spends, its own included.
    pub fn spends(&self) -> impl Iterator<Item = OutPoint> + '_ {
        self.transactions
            .iter()
            .flat_map(|transaction| &transaction.input)
            .map(|input| input.previous_output)
    }

    /// The payload's last transactions, by their place in it: those no other
    /// of it spends. Once they are public or mined so is the rest, which
    /// they stand on.
    pub fn leaves(&self) -> Vec<usize> {
        let spent: HashSet<Txid> = self.spends().map(|coin| coin.txid).collect();
        (0..self.txids.len())
            .filter(|&index| !spent.contains(&self.txids[index]))
            .collect()
    }

    /// Whether a block of `txids` completes the payload: it holds all of the
    /// last transactions. One that holds only what they stand on does not.
    pub fn is_completed_by(&self, txids: &HashSet<Txid>) -> bool {
        self.leaves()
            .iter()
            .all(|&leaf| txids.contains(&self.txids[leaf]))
    }

    /// How many inputs the payload has in all.
    pub fn input_count(&self) -> usize {
        self.transactions
            .iter()
            .map(|transaction| transaction.input.len())
            .sum()
    }
}

/// The transactions one after another in `bytes`, and the bytes from the
/// first that is none.
fn read_transactions(bytes: &[u8]) -> (Vec<Transaction>, &[u8]) {
    let mut transactions = Vec::new();
    let mut rest = bytes;
    while let Ok((transaction, read)) = deserialize_partial::<Transaction>(rest) {
        transactions.push(transaction);
        rest = &rest[read..];
    }
    (transactions, rest)
}

/// The id of a payload of `txids`, parent first ([`Payload::id`]).
fn id_of(txids: &[Txid]) -> Txid {
    match txids {
        [only] => *only,
        txids => {
            let mut bytes = Vec::with_capacity(32 * txids.len());
            for txid in txids {
                bytes.extend_from_slice(txid.as_byte_array());
            }
            Txid::hash(&bytes)
        }
    }
}

#[cfg(test)]
mod tests;
