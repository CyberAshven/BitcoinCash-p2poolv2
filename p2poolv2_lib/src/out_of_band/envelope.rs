// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Envelope commits: the way in for anyone, always paid.
//!
//! A commit is an ordinary standard transaction whose output 0 is a data
//! output naming a payload: the lab's commit without its chunk count
//! (`docs/out-of-band/lab.md`, "The envelope"). Its script is `OP_RETURN`
//! and four pushes:
//!
//! | Push | Bytes | What |
//! |---|---|---|
//! | tag | 4 | `P194` |
//! | id | 32 | the payload's id ([`Payload::id`]) in internal byte order |
//! | size | 4 | the payload's size in bytes, little endian |
//! | expiry | 4 | the last height the payload may be mined at, little endian |
//!
//! 44 bytes of data, 49 bytes of script. The value of output 0 is the
//! price, burned: nobody can spend it. Once the commit confirms, the
//! sender hands in the payload's bytes, which must arrive before the next
//! block; after that the commit is void.
//!
//! Each block's commits are taken in order of the amount burned, highest
//! first, up to a cap on the bytes they claim; a commit that burns less
//! than the node's price for the size it claims is ignored.
//!
//! A commit names its payload by id and size together. Those of one block
//! that name the same are taken as one, with the most any of them burned and
//! the latest expiry; one that gives the id another size stands beside them.
//! So nobody voids an envelope by burning more for its id under a false size
//! or a short expiry.
//!
//! [`Payload::id`]: crate::out_of_band::payload::Payload::id

use crate::out_of_band::payload::MIN_TRANSACTION_SIZE;
use bitcoin::hashes::{Hash, sha256d};
use bitcoin::opcodes::all::OP_RETURN;
use bitcoin::{BlockHash, ScriptBuf, Transaction, Txid};
use std::collections::HashMap;

/// The tag that starts a commit's data, as in the lab.
pub const ENVELOPE_TAG: [u8; 4] = *b"P194";

/// The furthest ahead of its block a commit's expiry may be, as in the
/// lab: a commit naming a later height is ignored.
pub const MAX_EXPIRY_AHEAD: u32 = 1_000;

/// The least a commit burns, in satoshis per 1,000 bytes it claims: the
/// ordinary fee, so the bytes are paid for once more, as the lab's chunks
/// paid to carry them.
pub const DEFAULT_ENVELOPE_PRICE_PER_KB: u64 = 1_000;

/// The bytes the commits of one block may claim in all: the store for
/// payloads without a verdict, which is where their bytes go first.
pub const DEFAULT_MAX_CLAIMED_BYTES_PER_BLOCK: u64 = 8_000_000;

/// The length of a commit's script: `OP_RETURN`, then 1 + 4, 1 + 32, 1 + 4
/// and 1 + 4 bytes of pushes.
const COMMIT_SCRIPT_LEN: usize = 49;

/// What a node asks of envelopes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EnvelopeSettings {
    /// The least a commit burns, in satoshis per 1,000 bytes it claims.
    pub price_per_kb: u64,
    /// The bytes the commits of one block may claim in all.
    pub max_claimed_bytes_per_block: u64,
}

impl Default for EnvelopeSettings {
    fn default() -> Self {
        Self {
            price_per_kb: DEFAULT_ENVELOPE_PRICE_PER_KB,
            max_claimed_bytes_per_block: DEFAULT_MAX_CLAIMED_BYTES_PER_BLOCK,
        }
    }
}

impl EnvelopeSettings {
    /// The least a commit claiming `size` bytes burns. Rounded up.
    pub fn price(&self, size: u64) -> u64 {
        let price = u128::from(size) * u128::from(self.price_per_kb);
        u64::try_from(price.div_ceil(1_000)).unwrap_or(u64::MAX)
    }
}

/// A commit's data, as read from its output 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Note {
    /// The payload's id.
    pub id: Txid,
    /// The payload's size in bytes.
    pub size: u32,
    /// The last height the payload may be mined at.
    pub expiry: u32,
}

impl Note {
    /// The data output script that carries this note.
    pub fn script(&self) -> ScriptBuf {
        let mut bytes = Vec::with_capacity(COMMIT_SCRIPT_LEN);
        bytes.push(OP_RETURN.to_u8());
        bytes.push(4);
        bytes.extend_from_slice(&ENVELOPE_TAG);
        bytes.push(32);
        bytes.extend_from_slice(self.id.as_byte_array());
        bytes.push(4);
        bytes.extend_from_slice(&self.size.to_le_bytes());
        bytes.push(4);
        bytes.extend_from_slice(&self.expiry.to_le_bytes());
        ScriptBuf::from_bytes(bytes)
    }

    /// The note in `script`, if it is exactly a commit's data output.
    pub fn read(script: &ScriptBuf) -> Option<Self> {
        let bytes = script.as_bytes();
        if bytes.len() != COMMIT_SCRIPT_LEN
            || bytes[0] != OP_RETURN.to_u8()
            || bytes[1] != 4
            || bytes[2..6] != ENVELOPE_TAG
            || bytes[6] != 32
            || bytes[39] != 4
            || bytes[44] != 4
        {
            return None;
        }
        let id = Txid::from_byte_array(bytes[7..39].try_into().ok()?);
        let size = u32::from_le_bytes(bytes[40..44].try_into().ok()?);
        let expiry = u32::from_le_bytes(bytes[45..49].try_into().ok()?);
        Some(Self { id, size, expiry })
    }
}

/// The key that settles two envelope payloads committed in the same block
/// that spend the same coin: double SHA-256 of the confirming block hash and
/// the payload id ([`Payload::id`]), both in internal byte order. Compared
/// byte by byte, the lower key wins.
///
/// [`Payload::id`]: crate::out_of_band::payload::Payload::id
pub fn draw_key(block: BlockHash, id: Txid) -> [u8; 32] {
    let mut bytes = [0u8; 64];
    bytes[..32].copy_from_slice(block.as_byte_array());
    bytes[32..].copy_from_slice(id.as_byte_array());
    sha256d::Hash::hash(&bytes).to_byte_array()
}

/// A commit a block confirmed, open for its payload's bytes until the next
/// block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Commit {
    /// What it names.
    pub note: Note,
    /// What it burned, in satoshis.
    pub burned: u64,
    /// The block that confirmed it.
    pub block: BlockHash,
    /// That block's height.
    pub height: u32,
}

impl Commit {
    /// What names its payload: the id and the size together.
    pub fn named(&self) -> (Txid, u32) {
        (self.note.id, self.note.size)
    }

    /// This commit's same-block draw key ([`draw_key`]).
    pub fn draw_key(&self) -> [u8; 32] {
        draw_key(self.block, self.note.id)
    }

    /// Whether this commit beats `other` on a shared coin or transaction:
    /// an earlier block beats a later one, and within the same block the
    /// lower draw key wins. Different blocks at the same height leave the
    /// existing payload standing.
    pub fn beats(&self, other: &Self) -> bool {
        if self.block == other.block {
            self.draw_key() < other.draw_key()
        } else {
            self.height < other.height
        }
    }
}

/// The commits of `transactions`, the block `block` at `height`, that this
/// node takes: those whose expiry is after `height` and at most
/// [`MAX_EXPIRY_AHEAD`] blocks ahead, that claim at least
/// [`MIN_TRANSACTION_SIZE`] bytes and burn at least the price of what they
/// claim. They are taken in order of the amount burned, highest first, the
/// earlier in the block at the same amount, skipping any that would take the
/// bytes claimed past the cap. Those that name the same id and size count
/// once, with the latest expiry among them.
pub fn read_commits(
    transactions: &[Transaction],
    block: BlockHash,
    height: u32,
    settings: &EnvelopeSettings,
) -> Vec<Commit> {
    let mut commits: Vec<Commit> = transactions
        .iter()
        .filter(|transaction| !transaction.is_coinbase())
        .filter_map(|transaction| {
            let output = transaction.output.first()?;
            let note = Note::read(&output.script_pubkey)?;
            Some(Commit {
                note,
                burned: output.value.to_sat(),
                block,
                height,
            })
        })
        .filter(|commit| {
            let size = u64::from(commit.note.size);
            commit.note.expiry > height
                && commit.note.expiry - height <= MAX_EXPIRY_AHEAD
                && size >= MIN_TRANSACTION_SIZE as u64
                && commit.burned >= settings.price(size)
        })
        .collect();
    // A stable sort keeps block order at the same amount.
    commits.sort_by_key(|commit| std::cmp::Reverse(commit.burned));
    let mut taken: Vec<Commit> = Vec::new();
    let mut named: HashMap<(Txid, u32), usize> = HashMap::new();
    let mut claimed = 0u64;
    for commit in commits {
        if let Some(first) = named.get(&commit.named()) {
            let expiry = &mut taken[*first].note.expiry;
            *expiry = (*expiry).max(commit.note.expiry);
            continue;
        }
        let size = u64::from(commit.note.size);
        if claimed.saturating_add(size) > settings.max_claimed_bytes_per_block {
            continue;
        }
        claimed += size;
        named.insert(commit.named(), taken.len());
        taken.push(commit);
    }
    taken
}

#[cfg(test)]
mod tests;
