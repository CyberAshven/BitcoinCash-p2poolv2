// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What a miner signs in a wallet to have a node that is not its own announce
//! a payload: the free way in on a public node's page.
//!
//! A share address is a receiving address of the miner's own wallet
//! (`docs/architecture/address-format.md`), so that wallet has the key the
//! shares belong to. No wallet signs a note, which is a Schnorr signature of
//! bytes only this pool knows ([`crate::out_of_band::note`]). But wallets sign
//! a line of text, in the way Bitcoin's first wallet did, and a voucher is such
//! a signature of [`text`]. It is for the one node it is handed to, which then
//! announces the payload with a note of its own, as it does for a peer's swap
//! request ([`crate::out_of_band::notes`]).

use crate::config::BitcoinCashNetwork;
use crate::out_of_band::note::KeyHash;
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use bitcoin::Txid;
use bitcoin::hashes::Hash;
use bitcoin::secp256k1::Secp256k1;
use bitcoin::sign_message::{MessageSignature, signed_msg_hash};

/// The first byte of a signature by a key in its long form and by one in its
/// short form, each with four ways to read the rest. Higher ones stand for
/// addresses that Bitcoin Cash does not have.
const FIRST_BYTES: std::ops::RangeInclusive<u8> = 27..=34;

/// The line a miner signs to vouch for the payload `id` on `network`, up to
/// the block at `expiry`: one that the wallet shows and a person can read.
pub fn text(network: BitcoinCashNetwork, id: &Txid, expiry: u32) -> String {
    let network = network.name();
    format!("P2Pool {network}: my shares vouch for {id} until block {expiry}")
}

/// A wallet's signature of [`text`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Voucher {
    /// The last height the payload may be mined at, as the text says.
    pub expiry: u32,
    signature: MessageSignature,
}

impl Voucher {
    /// The `signature` a wallet gave, in base64, of a text that ends at
    /// `expiry`.
    pub fn from_base64(signature: &str, expiry: u32) -> Result<Self, String> {
        // It may have been copied with its line broken.
        let signature: String = signature.split_whitespace().collect();
        let bytes = BASE64_STANDARD
            .decode(signature)
            .map_err(|error| format!("not base64: {error}"))?;
        if !bytes
            .first()
            .is_some_and(|first| FIRST_BYTES.contains(first))
        {
            return Err("not a signature of an address that begins with q".to_string());
        }
        let signature = MessageSignature::from_slice(&bytes).map_err(|error| error.to_string())?;
        Ok(Self { expiry, signature })
    }

    /// The hash of the key that vouches for the payload `id` on `network`.
    /// The signature of another text gives a key that is nobody's.
    pub fn key_hash(&self, network: BitcoinCashNetwork, id: &Txid) -> Option<KeyHash> {
        let digest = signed_msg_hash(&text(network, id, self.expiry));
        let key = self
            .signature
            .recover_pubkey(&Secp256k1::verification_only(), digest)
            .ok()?;
        Some(key.pubkey_hash().to_byte_array())
    }
}

#[cfg(test)]
pub(crate) mod tests;
