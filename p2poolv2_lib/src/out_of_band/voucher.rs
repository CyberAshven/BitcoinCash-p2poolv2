// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What a miner signs in a wallet to have a payload announced, and what a
//! relayer checks: the line a public node's page asks a visitor to sign, and
//! the wallet-signed ticket a miner's own node passes to the pool.
//!
//! A share address is a receiving address of the miner's own wallet
//! (`docs/architecture/address-format.md`), so that wallet has the key the
//! shares belong to. No wallet signs a note, which is a Schnorr signature of
//! bytes only this pool knows ([`crate::out_of_band::note`]). But wallets sign
//! a line of text, in the way Bitcoin's first wallet did. [`Voucher`] is such
//! a signature of [`text`], for the one public node it is handed to, which
//! then announces the payload with a note of its own, as it does for a peer's
//! swap request ([`crate::out_of_band::notes`]). A ticket for a miner's own
//! node is a claim whose signature is a message signature of [`ticket_text`],
//! with the fee and size in the line so the signer answers for the whole
//! claim.

use crate::config::BitcoinCashNetwork;
use crate::node::behaviour::request_response::genesis_tag;
use crate::out_of_band::note::{Claim, KeyHash, Purpose};
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use bitcoin::hashes::Hash;
use bitcoin::secp256k1::Secp256k1;
use bitcoin::sign_message::{MessageSignature, signed_msg_hash};
use bitcoin::{BlockHash, Txid};

/// The first byte of a signature by a key in its long form and by one in its
/// short form, each with four ways to read the rest. Higher ones stand for
/// addresses that Bitcoin Cash does not have.
const FIRST_BYTES: std::ops::RangeInclusive<u8> = 27..=34;

/// The line a miner signs to vouch for the payload `id` on `network` and share
/// chain `genesis`, up to the block at `expiry`: one that the wallet shows and
/// a person can read.
pub fn text(network: BitcoinCashNetwork, genesis: BlockHash, id: &Txid, expiry: u32) -> String {
    let network = network.name();
    let tag = genesis_tag(genesis);
    format!("P2Pool BCH {network} ({tag}): my shares vouch for {id} until block {expiry}")
}

/// The line a miner signs as a ticket for the claim, on `network` and share
/// chain `genesis`: a note when the purpose is [`Purpose::Note`], or a request
/// to another miner to announce it when [`Purpose::Swap`]. The whole claim is
/// on the line, so the wallet answers for the fee and the size as well.
pub fn ticket_text(
    network: BitcoinCashNetwork,
    genesis: BlockHash,
    purpose: Purpose,
    claim: &Claim,
) -> String {
    let network = network.name();
    let tag = genesis_tag(genesis);
    let action = match purpose {
        Purpose::Note => "vouch for",
        Purpose::Swap => "ask another miner to announce",
    };
    format!(
        "P2Pool BCH {network} ({tag}): my shares {action} {}, fee {} sat, size {} bytes, until block {}",
        claim.id, claim.fee, claim.size, claim.expiry
    )
}

/// A wallet's signature from text, in base64, perhaps copied with its lines
/// broken. Its first byte says which kind of address made it; addresses that
/// begin with another prefix than `q` are not Bitcoin Cash addresses.
pub(crate) fn signature_from_base64(signature: &str) -> Result<MessageSignature, String> {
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
    MessageSignature::from_slice(&bytes).map_err(|error| error.to_string())
}

/// The hash of the key that signed `text` with this `signature`, if any key
/// made it. A signature of another text gives a key that is nobody's.
pub(crate) fn key_hash_of(signature: &MessageSignature, text: &str) -> Option<KeyHash> {
    let digest = signed_msg_hash(text);
    let key = signature
        .recover_pubkey(&Secp256k1::verification_only(), digest)
        .ok()?;
    Some(key.pubkey_hash().to_byte_array())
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
        let signature = signature_from_base64(signature)?;
        Ok(Self { expiry, signature })
    }

    /// The hash of the key that vouches for the payload `id` on `network` and
    /// share chain `genesis`. The signature of another text gives a key that
    /// is nobody's.
    pub fn key_hash(
        &self,
        network: BitcoinCashNetwork,
        genesis: BlockHash,
        id: &Txid,
    ) -> Option<KeyHash> {
        key_hash_of(&self.signature, &text(network, genesis, id, self.expiry))
    }
}

#[cfg(test)]
pub(crate) mod tests;
