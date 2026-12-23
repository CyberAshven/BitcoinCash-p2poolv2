// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The bytes a share key signs to announce a payload to the pool, or to ask
//! another miner to.
//!
//! A claim says: this payload, paying this fee, of this size, until this
//! height. The signature is the ticket: a listener takes the claim only if
//! the key found shares in the last week of the share chain
//! ([`crate::out_of_band::work`]).
//!
//! Two implementations must sign and check the same bytes, so the layout is
//! fixed ([`SignedClaim`]), little endian throughout:
//!
//! | Bytes | Field |
//! |---|---|
//! | 1 | version, 1 |
//! | 1 | purpose, 0 for a note, 1 for a swap request |
//! | 32 | the payload's id, internal byte order |
//! | 8 | the claimed fee, in satoshis |
//! | 4 | the claimed size, in bytes |
//! | 4 | the expiry: the last height the payload may be mined at |
//! | 33 or 65 | the share key's public key, SEC1, the length its first byte gives |
//! | 64 | the signature, Bitcoin Cash Schnorr (2019-05-15) |
//!
//! The key signs the SHA-256 of: SHA-256 of [`CLAIM_TAG`] twice, the share
//! chain's genesis hash in internal byte order, and the first 50 bytes
//! above. A Bitcoin Cash signature digest is a double SHA-256 of a
//! transaction's parts, so no claim can be replayed as a spend of the key's
//! share coins, nor a spend as a claim. The genesis hash keeps a chipnet
//! claim from costing the same key its allowance on mainnet, and the purpose
//! keeps the miner who was asked from passing the request on as a note of
//! the key that asked.
//!
//! The last 48 of those 50 bytes, the claim without its version and purpose,
//! are also what a payer sends unsigned ([`Claim`]'s encoding).

use crate::shares::bch_htlc::pubkey_hash;
use crate::shares::bch_schnorr::SCHNORR_SIGNATURE_LENGTH;
use crate::shares::bch_script::verify_schnorr;
use crate::shares::bch_trade::{TradeError, TradeKey};
use bitcoin::consensus::encode::{self, Decodable, Encodable};
use bitcoin::hashes::{Hash, HashEngine, sha256};
use bitcoin::io::{Read, Write};
use bitcoin::{BlockHash, Txid};
use std::fmt;

/// The version of the signed bytes.
pub const CLAIM_VERSION: u8 = 1;

/// What the digest of every claim is tagged with.
pub const CLAIM_TAG: &[u8] = b"p2poolv2/out-of-band/claim";

/// The length of the bytes a key signs: everything before its public key.
pub const CLAIM_BYTES: usize = 50;

/// The hash a share key is known by: HASH160 of its public key, the
/// `miner_address` of the shares it found.
pub type KeyHash = [u8; 20];

/// SHA-256 of: SHA-256 of `tag` twice, then `parts`, so what is signed under
/// one tag never means anything under another.
pub(crate) fn tagged_digest(tag: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    let tag = sha256::Hash::hash(tag);
    let mut engine = sha256::Hash::engine();
    engine.input(tag.as_byte_array());
    engine.input(tag.as_byte_array());
    for part in parts {
        engine.input(part);
    }
    sha256::Hash::from_engine(engine).to_byte_array()
}

/// A share key's public key and its signature of one digest.
///
/// Encoded as the SEC1 public key, which takes the length its first byte
/// gives (33 bytes for `02` and `03`, 65 for `04`, and no other), and the 64
/// bytes of the signature.
#[derive(Clone, PartialEq, Eq)]
pub struct Ticket {
    public_key: Vec<u8>,
    signature: [u8; SCHNORR_SIGNATURE_LENGTH],
}

impl fmt::Debug for Ticket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Ticket")
            .field("public_key", &hex::encode(&self.public_key))
            .finish_non_exhaustive()
    }
}

impl Ticket {
    /// `key`'s signature of `digest`.
    pub(crate) fn sign(key: &TradeKey, digest: &[u8; 32]) -> Result<Self, TradeError> {
        Ok(Self {
            public_key: key.public_key().to_vec(),
            signature: key.sign_digest(digest)?,
        })
    }

    /// The key hash the signer's shares are found under.
    pub(crate) fn key_hash(&self) -> KeyHash {
        pubkey_hash(&self.public_key)
    }

    /// Whether the key signed `digest`.
    pub(crate) fn signs(&self, digest: &[u8; 32]) -> bool {
        verify_schnorr(&self.signature, &self.public_key, digest, 0).is_ok()
    }
}

/// How many bytes a SEC1 public key has, from its first byte.
fn public_key_length(first: u8) -> Option<usize> {
    match first {
        0x02 | 0x03 => Some(33),
        0x04 => Some(65),
        _ => None,
    }
}

impl Encodable for Ticket {
    fn consensus_encode<W: Write + ?Sized>(&self, w: &mut W) -> Result<usize, bitcoin::io::Error> {
        w.write_all(&self.public_key)?;
        w.write_all(&self.signature)?;
        Ok(self.public_key.len() + self.signature.len())
    }
}

impl Decodable for Ticket {
    fn consensus_decode<R: Read + ?Sized>(r: &mut R) -> Result<Self, encode::Error> {
        let first = u8::consensus_decode(r)?;
        let length =
            public_key_length(first).ok_or(encode::Error::ParseFailed("Not a SEC1 public key"))?;
        let mut public_key = vec![first; length];
        r.read_exact(&mut public_key[1..])?;
        let mut signature = [0u8; SCHNORR_SIGNATURE_LENGTH];
        r.read_exact(&mut signature)?;
        Ok(Self {
            public_key,
            signature,
        })
    }
}

/// What a signed claim is for. The signature covers it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Purpose {
    /// A note: the signer has the payload's bytes and checked them, and the
    /// peer that passes the note on serves them.
    Note = 0,
    /// A swap request: the signer asks the miner it sends this to alone to
    /// announce the payload with a note of its own.
    Swap = 1,
}

impl Purpose {
    fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            0 => Some(Self::Note),
            1 => Some(Self::Swap),
            _ => None,
        }
    }
}

/// What a key says of a payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Claim {
    /// The payload's id ([`Payload::id`]).
    ///
    /// [`Payload::id`]: crate::out_of_band::payload::Payload::id
    pub id: Txid,
    /// The fee it pays, in satoshis. One that pays less is a false claim;
    /// one that pays more is not.
    pub fee: u64,
    /// Its size in bytes, exactly.
    pub size: u32,
    /// The last height it may be mined at.
    pub expiry: u32,
}

impl Claim {
    /// The bytes a key signs for `purpose`, before the tag and the genesis
    /// hash.
    pub fn signed_bytes(&self, purpose: Purpose) -> [u8; CLAIM_BYTES] {
        let mut bytes = [0u8; CLAIM_BYTES];
        bytes[0] = CLAIM_VERSION;
        bytes[1] = purpose as u8;
        bytes[2..34].copy_from_slice(self.id.as_byte_array());
        bytes[34..42].copy_from_slice(&self.fee.to_le_bytes());
        bytes[42..46].copy_from_slice(&self.size.to_le_bytes());
        bytes[46..50].copy_from_slice(&self.expiry.to_le_bytes());
        bytes
    }

    /// The digest a key of the share chain with this `genesis` signs.
    pub fn digest(&self, purpose: Purpose, genesis: BlockHash) -> [u8; 32] {
        tagged_digest(
            CLAIM_TAG,
            &[genesis.as_byte_array(), &self.signed_bytes(purpose)],
        )
    }

    /// This claim signed with `key` for `purpose`, on the share chain with
    /// this `genesis`.
    pub fn sign(
        self,
        purpose: Purpose,
        key: &TradeKey,
        genesis: BlockHash,
    ) -> Result<SignedClaim, TradeError> {
        Ok(SignedClaim {
            purpose,
            claim: self,
            ticket: Ticket::sign(key, &self.digest(purpose, genesis))?,
        })
    }
}

impl Encodable for Claim {
    fn consensus_encode<W: Write + ?Sized>(&self, w: &mut W) -> Result<usize, bitcoin::io::Error> {
        Ok(self.id.consensus_encode(w)?
            + self.fee.consensus_encode(w)?
            + self.size.consensus_encode(w)?
            + self.expiry.consensus_encode(w)?)
    }
}

impl Decodable for Claim {
    fn consensus_decode<R: Read + ?Sized>(r: &mut R) -> Result<Self, encode::Error> {
        Ok(Self {
            id: Txid::consensus_decode(r)?,
            fee: u64::consensus_decode(r)?,
            size: u32::consensus_decode(r)?,
            expiry: u32::consensus_decode(r)?,
        })
    }
}

/// A claim and the ticket behind it: the share key and its signature.
///
/// Its encoding is the table above. Another version, an unknown purpose or a
/// public key of another kind does not decode, so each claim has one
/// encoding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedClaim {
    /// What the claim is for.
    pub purpose: Purpose,
    /// What it says.
    pub claim: Claim,
    ticket: Ticket,
}

impl SignedClaim {
    /// The key hash the signer's shares are found under.
    pub fn key_hash(&self) -> KeyHash {
        self.ticket.key_hash()
    }

    /// Whether the signature is the key's, on the share chain with this
    /// `genesis`. Whether the key has work is a separate question.
    pub fn is_signed(&self, genesis: BlockHash) -> bool {
        self.ticket.signs(&self.claim.digest(self.purpose, genesis))
    }

    /// The claim in hex, as the API and the CLI pass it.
    pub fn to_hex(&self) -> String {
        encode::serialize_hex(self)
    }

    /// Read a claim from hex.
    pub fn from_hex(hex: &str) -> Result<Self, String> {
        let bytes = hex::decode(hex.trim()).map_err(|error| format!("not hex: {error}"))?;
        encode::deserialize(&bytes).map_err(|error| format!("not a signed claim: {error}"))
    }
}

impl Encodable for SignedClaim {
    fn consensus_encode<W: Write + ?Sized>(&self, w: &mut W) -> Result<usize, bitcoin::io::Error> {
        w.write_all(&self.claim.signed_bytes(self.purpose))?;
        Ok(CLAIM_BYTES + self.ticket.consensus_encode(w)?)
    }
}

impl Decodable for SignedClaim {
    fn consensus_decode<R: Read + ?Sized>(r: &mut R) -> Result<Self, encode::Error> {
        let version = u8::consensus_decode(r)?;
        if version != CLAIM_VERSION {
            return Err(encode::Error::ParseFailed("Unknown claim version"));
        }
        let purpose = Purpose::from_byte(u8::consensus_decode(r)?)
            .ok_or(encode::Error::ParseFailed("Unknown claim purpose"))?;
        Ok(Self {
            purpose,
            claim: Claim::consensus_decode(r)?,
            ticket: Ticket::consensus_decode(r)?,
        })
    }
}

#[cfg(test)]
mod tests;
