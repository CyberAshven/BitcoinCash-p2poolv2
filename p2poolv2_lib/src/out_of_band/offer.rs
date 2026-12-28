// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What a node offers to do for others with its dedicated relayer key: announce their
//! payloads with notes of its own ([`crate::out_of_band::notes`]).
//!
//! A node tells each peer its offer, signed, so that a peer with a payload
//! to send knows whose notes it would get and how much work stands behind
//! them. The signature covers the libp2p peer id of the node that offers,
//! so no other node can pass the offer on as its own.
//!
//! The layout is fixed ([`SignedOffer`]), little endian throughout:
//!
//! | Bytes | Field |
//! |---|---|
//! | 1 | version, 1 |
//! | 1 | flags: 1 for swaps, 2 for paid payloads, 3 for both |
//! | 8 | the price in satoshis, only with flag 2 |
//! | 1 | the length of the script it is paid to, only with flag 2 |
//! | 23, 25 or 35 | that locking script, only with flag 2: P2SH, P2PKH or P2SH32 |
//! | 33 or 65 | the share key's public key, SEC1 |
//! | 64 | Bitcoin Cash Schnorr signature (2019-05-15), over the digest below |
//!
//! The key signs the SHA-256 of: SHA-256 of [`OFFER_TAG`] twice, the share
//! chain's genesis hash in internal byte order, everything above before the
//! public key, and the bytes of the peer id.

use crate::out_of_band::note::{KeyHash, Ticket, tagged_digest};
use crate::out_of_band::payload::Payload;
use crate::shares::bch_script::is_bch_payout_script;
use crate::shares::bch_trade::{TradeError, TradeKey};
use bitcoin::consensus::encode::{self, Decodable, Encodable, serialize};
use bitcoin::hashes::Hash;
use bitcoin::io::{Read, Write};
use bitcoin::{BlockHash, ScriptBuf};
use libp2p::PeerId;

/// The version of the offer's bytes.
pub const OFFER_VERSION: u8 = 1;

/// What the digest of every offer is tagged with.
pub const OFFER_TAG: &[u8] = b"p2poolv2/out-of-band/offer";

/// The longest locking script an address stands for: P2SH32.
const MAX_SCRIPT_LENGTH: u8 = 35;

/// The flags of an offer.
const SWAPS: u8 = 1;
const PAID: u8 = 2;

/// What a relayer asks for a payload. The payload pays it in its own
/// outputs, so a relayer is paid only if the payload is mined.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Price {
    /// The least those outputs come to, in satoshis; never zero.
    pub sats: u64,
    /// The locking script they pay to, one an address stands for.
    pub script: ScriptBuf,
}

impl Price {
    /// What `payload` pays to this price's script, in satoshis.
    pub fn paid_by(&self, payload: &Payload) -> u64 {
        payload
            .transactions()
            .iter()
            .flat_map(|transaction| &transaction.output)
            .filter(|output| output.script_pubkey == self.script)
            .fold(0, |sum, output| sum.saturating_add(output.value.to_sat()))
    }

    /// Whether `payload` pays it.
    pub fn is_met_by(&self, payload: &Payload) -> bool {
        self.paid_by(payload) >= self.sats
    }
}

/// What a node does for others with its dedicated relayer key.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Offer {
    /// It announces another miner's payload for free, against a request
    /// signed with a share key that has work.
    pub swaps: bool,
    /// It announces anyone's payload that pays this price; none if it does
    /// not.
    pub price: Option<Price>,
}

impl Offer {
    /// Whether it does nothing for others.
    pub fn is_empty(&self) -> bool {
        !self.swaps && self.price.is_none()
    }

    /// The digest `peer` signs with its share key, on the share chain with
    /// this `genesis`.
    fn digest(&self, genesis: BlockHash, peer: &PeerId) -> [u8; 32] {
        tagged_digest(
            OFFER_TAG,
            &[genesis.as_byte_array(), &serialize(self), &peer.to_bytes()],
        )
    }

    /// This offer signed with `key` for the node `peer`, on the share chain
    /// with this `genesis`.
    pub fn sign(
        self,
        key: &TradeKey,
        genesis: BlockHash,
        peer: &PeerId,
    ) -> Result<SignedOffer, TradeError> {
        let ticket = Ticket::sign(key, &self.digest(genesis, peer))?;
        Ok(SignedOffer {
            offer: self,
            ticket,
        })
    }
}

impl Encodable for Offer {
    fn consensus_encode<W: Write + ?Sized>(&self, w: &mut W) -> Result<usize, bitcoin::io::Error> {
        let mut flags = 0;
        if self.swaps {
            flags |= SWAPS;
        }
        if self.price.is_some() {
            flags |= PAID;
        }
        let mut length = [OFFER_VERSION, flags].consensus_encode(w)?;
        if let Some(price) = &self.price {
            length += price.sats.consensus_encode(w)?;
            // At most `MAX_SCRIPT_LENGTH` bytes, so its length is one byte.
            length += price.script.consensus_encode(w)?;
        }
        Ok(length)
    }
}

impl Decodable for Offer {
    fn consensus_decode<R: Read + ?Sized>(r: &mut R) -> Result<Self, encode::Error> {
        let version = u8::consensus_decode(r)?;
        if version != OFFER_VERSION {
            return Err(encode::Error::ParseFailed("Unknown offer version"));
        }
        let flags = u8::consensus_decode(r)?;
        if flags & !(SWAPS | PAID) != 0 {
            return Err(encode::Error::ParseFailed("Unknown offer flags"));
        }
        let price = if flags & PAID == 0 {
            None
        } else {
            let sats = u64::consensus_decode(r)?;
            let length = u8::consensus_decode(r)?;
            if sats == 0 || length > MAX_SCRIPT_LENGTH {
                return Err(encode::Error::ParseFailed("Not a price"));
            }
            let mut script = vec![0u8; usize::from(length)];
            r.read_exact(&mut script)?;
            if !is_bch_payout_script(&script) {
                return Err(encode::Error::ParseFailed("Not the script of an address"));
            }
            Some(Price {
                sats,
                script: ScriptBuf::from_bytes(script),
            })
        };
        Ok(Self {
            swaps: flags & SWAPS != 0,
            price,
        })
    }
}

/// An offer and the share key behind it.
///
/// Its encoding is the table above; nothing else decodes, so each offer has
/// one encoding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedOffer {
    /// What the node does for others.
    pub offer: Offer,
    ticket: Ticket,
}

impl SignedOffer {
    /// The key its notes for others are signed with.
    pub fn key_hash(&self) -> KeyHash {
        self.ticket.key_hash()
    }

    /// Whether the node `peer` made this offer, on the share chain with this
    /// `genesis`. Whether its key has work is a separate question.
    pub fn is_of(&self, genesis: BlockHash, peer: &PeerId) -> bool {
        self.ticket.signs(&self.offer.digest(genesis, peer))
    }
}

impl Encodable for SignedOffer {
    fn consensus_encode<W: Write + ?Sized>(&self, w: &mut W) -> Result<usize, bitcoin::io::Error> {
        Ok(self.offer.consensus_encode(w)? + self.ticket.consensus_encode(w)?)
    }
}

impl Decodable for SignedOffer {
    fn consensus_decode<R: Read + ?Sized>(r: &mut R) -> Result<Self, encode::Error> {
        Ok(Self {
            offer: Offer::consensus_decode(r)?,
            ticket: Ticket::consensus_decode(r)?,
        })
    }
}

#[cfg(test)]
mod tests;
