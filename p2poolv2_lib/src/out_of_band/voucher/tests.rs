// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;
use bitcoin::secp256k1::{Message, PublicKey, SecretKey};

/// The genesis share hash used by these unit tests.
fn genesis() -> BlockHash {
    BlockHash::from_byte_array([0x11; 32])
}

/// The last height of that line.
const EXPIRY: u32 = 1_989;

const REGTEST: BitcoinCashNetwork = BitcoinCashNetwork::Regtest;

fn id() -> Txid {
    Txid::from_byte_array([0x22; 32])
}

fn public_key(seed: u8) -> PublicKey {
    let secret = SecretKey::from_slice(&[seed; 32]).unwrap();
    secret.public_key(&Secp256k1::new())
}

fn signature_for(seed: u8, compressed: bool) -> String {
    let digest = signed_msg_hash(&text(REGTEST, genesis(), &id(), EXPIRY));
    let message = Message::from_digest(digest.to_byte_array());
    let secret = SecretKey::from_slice(&[seed; 32]).unwrap();
    let signature = Secp256k1::new().sign_ecdsa_recoverable(&message, &secret);
    BASE64_STANDARD.encode(MessageSignature::new(signature, compressed).serialize())
}

/// What the wallet with the key of `seed` signs for the payload `id`, up to
/// the block at `expiry`.
pub(crate) fn voucher(
    seed: u8,
    network: BitcoinCashNetwork,
    genesis: BlockHash,
    id: &Txid,
    expiry: u32,
) -> Voucher {
    let digest = signed_msg_hash(&text(network, genesis, id, expiry));
    let message = Message::from_digest(digest.to_byte_array());
    let secret = SecretKey::from_slice(&[seed; 32]).unwrap();
    let signature = Secp256k1::new().sign_ecdsa_recoverable(&message, &secret);
    Voucher {
        expiry,
        signature: MessageSignature::new(signature, true),
    }
}

/// The key [`signature_for`] gives with its first byte changed to `first` and
/// cut or filled to `length` bytes.
fn read_with(first: u8, length: usize) -> Result<Voucher, String> {
    let mut bytes = BASE64_STANDARD.decode(signature_for(7, true)).unwrap();
    bytes[0] = first;
    bytes.resize(length, 0);
    Voucher::from_base64(&BASE64_STANDARD.encode(bytes), EXPIRY)
}

#[test]
fn the_line_a_miner_signs() {
    let tag = genesis_tag(genesis());
    assert_eq!(
        text(REGTEST, genesis(), &id(), EXPIRY),
        format!(
            "P2Pool BCH regtest ({tag}): my shares vouch for \
             2222222222222222222222222222222222222222222222222222222222222222 until block 1989"
        )
    );
}

#[test]
fn a_wallets_signature_gives_the_key_it_was_made_with() {
    let signed = Voucher::from_base64(&signature_for(7, true), EXPIRY).unwrap();
    let key = bitcoin::PublicKey::new(public_key(7));
    let key = key.pubkey_hash().to_byte_array();
    assert_eq!(signed.key_hash(REGTEST, genesis(), &id()), Some(key));
    let signed = voucher(7, REGTEST, genesis(), &id(), EXPIRY);
    assert_eq!(signed.key_hash(REGTEST, genesis(), &id()), Some(key));
}

/// It stands for another address, which may own shares as well.
#[test]
fn a_key_in_its_long_form_has_a_hash_of_its_own() {
    let signed = Voucher::from_base64(&signature_for(7, false), EXPIRY).unwrap();
    let key = bitcoin::PublicKey::new_uncompressed(public_key(7));
    let key = key.pubkey_hash().to_byte_array();
    assert_eq!(signed.key_hash(REGTEST, genesis(), &id()), Some(key));
}

#[test]
fn a_signature_is_good_for_one_line_only() {
    let signed = voucher(7, REGTEST, genesis(), &id(), EXPIRY);
    let key = signed.key_hash(REGTEST, genesis(), &id());
    let other_id = Txid::from_byte_array([0x23; 32]);
    assert_ne!(signed.key_hash(REGTEST, genesis(), &other_id), key);
    let scalenet = BitcoinCashNetwork::Scalenet;
    assert_ne!(signed.key_hash(scalenet, genesis(), &id()), key);
    let other_genesis = BlockHash::from_byte_array([0x99; 32]);
    assert_ne!(signed.key_hash(REGTEST, other_genesis, &id()), key);
    let later = Voucher::from_base64(&signature_for(7, true), EXPIRY + 1).unwrap();
    assert_ne!(later.key_hash(REGTEST, genesis(), &id()), key);
}

#[test]
fn a_signature_may_be_broken_into_lines() {
    let signature = signature_for(7, true);
    let (first, rest) = signature.split_at(40);
    let broken = format!(" {first}\r\n{rest}\n");
    assert_eq!(
        Voucher::from_base64(&broken, EXPIRY),
        Voucher::from_base64(&signature, EXPIRY)
    );
}

#[test]
fn what_is_no_base64_is_no_signature() {
    let error = Voucher::from_base64("not a signature!", EXPIRY).unwrap_err();
    assert!(error.contains("not base64"), "{error}");
    assert!(Voucher::from_base64("", EXPIRY).is_err());
}

#[test]
fn a_signature_begins_with_one_of_eight_bytes() {
    assert!(read_with(26, 65).is_err());
    assert!(read_with(27, 65).is_ok());
    assert!(read_with(34, 65).is_ok());
    assert!(read_with(35, 65).is_err());
}

#[test]
fn a_signature_has_65_bytes() {
    assert!(read_with(32, 64).is_err());
    assert!(read_with(32, 65).is_ok());
    assert!(read_with(32, 66).is_err());
}
