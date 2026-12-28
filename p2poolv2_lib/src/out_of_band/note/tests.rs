// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;
use crate::out_of_band::test_support::signing_key;
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use bitcoin::secp256k1::{Message, PublicKey, SecretKey};
use bitcoin::sign_message::{MessageSignature, signed_msg_hash};
use bitcoin::{NetworkKind, PrivateKey};

fn genesis() -> BlockHash {
    BlockHash::from_byte_array([0x11; 32])
}

fn claim() -> Claim {
    let mut id = [0u8; 32];
    for (index, byte) in id.iter_mut().enumerate() {
        *byte = index as u8;
    }
    Claim {
        id: Txid::from_byte_array(id),
        fee: 0x0102_0304_0506_0708,
        size: 0x1112_1314,
        expiry: 0x2122_2324,
    }
}

const REGTEST: BitcoinCashNetwork = BitcoinCashNetwork::Regtest;

/// The key with an uncompressed public key.
fn uncompressed_key() -> TradeKey {
    let mut key = PrivateKey::from_slice(&[0x5e; 32], NetworkKind::Test).unwrap();
    key.compressed = false;
    TradeKey::new(key)
}

/// The bytes another implementation must sign, field by field.
#[test]
fn the_signed_bytes_are_the_documented_layout() {
    let bytes = claim().signed_bytes(Purpose::Note);
    assert_eq!(
        hex::encode(bytes),
        concat!(
            "01",
            "00",
            "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f",
            "0807060504030201",
            "14131211",
            "24232221",
        )
    );
}

/// A request differs from a note in one signed byte, so neither passes for
/// the other. Sent without a key the claim has neither that byte nor the
/// version.
#[test]
fn a_request_is_no_note() {
    let note = claim().signed_bytes(Purpose::Note);
    let request = claim().signed_bytes(Purpose::Swap);
    assert_eq!((note[1], request[1]), (0, 1));
    assert_eq!((note[0], &note[2..]), (request[0], &request[2..]));
    assert_eq!(encode::serialize(&claim()), note[2..]);
    assert_eq!(encode::deserialize::<Claim>(&note[2..]).unwrap(), claim());

    let signed = claim().sign(Purpose::Swap, &signing_key(), genesis());
    let signed = signed.unwrap();
    assert!(signed.is_signed(REGTEST, genesis()));
    let posed = SignedClaim {
        purpose: Purpose::Note,
        ..signed
    };
    assert!(!posed.is_signed(REGTEST, genesis()));
}

/// The digest is the one the module describes, built here by hand.
#[test]
fn the_digest_is_the_documented_one() {
    let tag = sha256::Hash::hash(b"p2poolv2/out-of-band/claim");
    let mut preimage = Vec::new();
    preimage.extend_from_slice(tag.as_byte_array());
    preimage.extend_from_slice(tag.as_byte_array());
    preimage.extend_from_slice(&[0x11; 32]);
    preimage.extend_from_slice(&claim().signed_bytes(Purpose::Note));
    assert_eq!(preimage.len(), 146);
    assert_eq!(
        claim().digest(Purpose::Note, genesis()),
        sha256::Hash::hash(&preimage).to_byte_array()
    );
}

#[test]
fn a_signed_claim_survives_its_encoding() {
    for (key, length) in [(signing_key(), 147), (uncompressed_key(), 179)] {
        let signed = claim().sign(Purpose::Note, &key, genesis()).unwrap();
        assert!(signed.is_signed(REGTEST, genesis()));
        assert_eq!(signed.key_hash(), key.pubkey_hash());
        let hex = signed.to_hex();
        assert_eq!(hex.len(), 2 * length);
        let read = SignedClaim::from_hex(&hex).unwrap();
        assert_eq!(read, signed);
        assert!(read.is_signed(REGTEST, genesis()));
    }
}

/// Every bit of the claim, the key and the signature counts.
#[test]
fn a_change_to_any_byte_breaks_the_claim() {
    let signed = claim()
        .sign(Purpose::Note, &signing_key(), genesis())
        .unwrap();
    let bytes = encode::serialize(&signed);
    for index in 0..bytes.len() {
        let mut changed = bytes.clone();
        changed[index] ^= 1;
        let still_good = encode::deserialize::<SignedClaim>(&changed).is_ok_and(|read| {
            read.is_signed(REGTEST, genesis()) && read.key_hash() == signed.key_hash()
        });
        assert!(!still_good, "byte {index} does not count");
    }
}

#[test]
fn a_claim_is_for_one_share_chain() {
    let signed = claim()
        .sign(Purpose::Note, &signing_key(), genesis())
        .unwrap();
    assert!(!signed.is_signed(REGTEST, BlockHash::from_byte_array([0x12; 32])));
}

#[test]
fn only_one_encoding_is_read() {
    let signed = claim()
        .sign(Purpose::Note, &signing_key(), genesis())
        .unwrap();
    let bytes = encode::serialize(&signed);
    // The version, one below and one above.
    for version in [0, 2] {
        let mut changed = bytes.clone();
        changed[0] = version;
        assert!(encode::deserialize::<SignedClaim>(&changed).is_err());
    }
    // A purpose nobody has given a meaning.
    let mut changed = bytes.clone();
    changed[1] = 0xff;
    assert!(encode::deserialize::<SignedClaim>(&changed).is_err());
    // Public key prefixes other than 02, 03 and 04.
    for prefix in [0x00, 0x01, 0x05, 0x06, 0x07] {
        let mut changed = bytes.clone();
        changed[CLAIM_BYTES] = prefix;
        assert!(encode::deserialize::<SignedClaim>(&changed).is_err());
    }
    // One byte short, one byte long.
    assert!(encode::deserialize::<SignedClaim>(&bytes[..bytes.len() - 1]).is_err());
    let mut longer = bytes.clone();
    longer.push(0);
    assert!(encode::deserialize::<SignedClaim>(&longer).is_err());
    assert!(SignedClaim::from_hex("zz").is_err());
    assert!(SignedClaim::from_hex(&format!(" {}\n", hex::encode(&bytes))).is_ok());
}

/// The claim vectors published for porters, described in
/// `docs/porting/spec/02-wire-messages.md`. Each `claim_vector_` test signs
/// the claim from the file's fields and checks every value on the way; each
/// `claim_vector_must_fail_` test reads the file's bytes and checks the
/// refusal.
const CLAIM_VECTORS: &str = include_str!("../../../../docs/porting/vectors/out_of_band.json");
const GENESIS_VECTORS: &str = include_str!("../../../../docs/porting/vectors/genesis.json");

fn claim_vectors() -> serde_json::Value {
    serde_json::from_str(CLAIM_VECTORS).unwrap()
}

fn text(vector: &serde_json::Value) -> &str {
    vector.as_str().unwrap()
}

/// Sign the claim `name` with its key, whose public key is written
/// `compressed` or not, and compare each step with the file.
fn check_claim(name: &str, compressed: bool) {
    let vectors = claim_vectors();
    let vector = &vectors["claims"][name];
    let genesis_vectors: serde_json::Value = serde_json::from_str(GENESIS_VECTORS).unwrap();
    let genesis: BlockHash =
        text(&genesis_vectors["networks"][text(&vector["network"])]["share_hash"])
            .parse()
            .unwrap();
    let secret = hex::decode(text(&vector["secret_key"])).unwrap();
    let mut key = PrivateKey::from_slice(&secret, NetworkKind::Test).unwrap();
    key.compressed = compressed;
    let key = TradeKey::new(key);
    let claim = Claim {
        id: text(&vector["id"]).parse().unwrap(),
        fee: vector["fee"].as_u64().unwrap(),
        size: u32::try_from(vector["size"].as_u64().unwrap()).unwrap(),
        expiry: u32::try_from(vector["expiry"].as_u64().unwrap()).unwrap(),
    };

    let purpose = match vector["purpose"].as_u64().unwrap() {
        0 => Purpose::Note,
        1 => Purpose::Swap,
        other => panic!("purpose {other}"),
    };

    assert_eq!(
        hex::encode(claim.signed_bytes(purpose)),
        text(&vector["signed_bytes"])
    );
    assert_eq!(
        hex::encode(claim.digest(purpose, genesis)),
        text(&vector["digest"])
    );
    let network = match text(&vector["network"]) {
        "chipnet" => BitcoinCashNetwork::Chipnet,
        "mainnet" => BitcoinCashNetwork::Mainnet,
        "regtest" => BitcoinCashNetwork::Regtest,
        "scalenet" => BitcoinCashNetwork::Scalenet,
        other => panic!("network {other}"),
    };
    let signed = claim.sign(purpose, &key, genesis).unwrap();
    let ClaimTicket::Share(ticket) = &signed.ticket else {
        panic!("a share key signed this claim");
    };
    assert_eq!(hex::encode(&ticket.public_key), text(&vector["public_key"]));
    assert_eq!(hex::encode(signed.key_hash()), text(&vector["key_hash"]));
    assert_eq!(hex::encode(ticket.signature), text(&vector["signature"]));
    assert_eq!(signed.to_hex(), text(&vector["encoded"]));

    let read = SignedClaim::from_hex(text(&vector["encoded"])).unwrap();
    assert_eq!(read, signed);
    assert!(read.is_signed(network, genesis));
}

fn check_refused_claim(name: &str, refusal: &str) {
    let vectors = claim_vectors();
    let error = SignedClaim::from_hex(text(&vectors["must_fail"][name]["encoded"])).unwrap_err();
    assert!(error.contains(refusal), "{name}: {error}");
}

#[test]
fn claim_vector_chipnet_note_compressed_key() {
    check_claim("chipnet_note_compressed_key", true);
}

#[test]
fn claim_vector_mainnet_note_uncompressed_key() {
    check_claim("mainnet_note_uncompressed_key", false);
}

#[test]
fn claim_vector_chipnet_request_compressed_key() {
    check_claim("chipnet_request_compressed_key", true);
}

#[test]
fn claim_vector_must_fail_unknown_version() {
    check_refused_claim("unknown_version", "Unknown claim version");
}

#[test]
fn claim_vector_must_fail_unknown_purpose() {
    check_refused_claim("unknown_purpose", "Unknown claim purpose");
}

#[test]
fn claim_vector_must_fail_public_key_prefix_05() {
    check_refused_claim("public_key_prefix_05", "Not a SEC1 public key");
}

#[test]
fn claim_vector_must_fail_one_byte_short() {
    check_refused_claim("one_byte_short", "not a signed claim");
}

#[test]
fn claim_vector_must_fail_one_byte_long() {
    check_refused_claim("one_byte_long", "not a signed claim");
}

/// A wallet signs the claim's text with the key that owns its shares, and
/// the ticket recovers that key without the node ever holding a wallet key.
#[test]
fn a_wallet_signed_ticket_names_its_claim_and_key() {
    for (compressed, expected_length) in [(true, 135), (false, 135)] {
        let secret = SecretKey::from_slice(&[0x5e; 32]).unwrap();
        let text = ticket_text(REGTEST, Purpose::Note, &claim());
        let digest = signed_msg_hash(&text);
        let message = Message::from_digest(digest.to_byte_array());
        let signature =
            bitcoin::secp256k1::Secp256k1::new().sign_ecdsa_recoverable(&message, &secret);
        let signature =
            BASE64_STANDARD.encode(MessageSignature::new(signature, compressed).serialize());
        let signed = SignedClaim::wallet(claim(), Purpose::Note, &signature, REGTEST).unwrap();
        assert!(signed.is_wallet_signed());
        assert!(signed.is_signed(REGTEST, genesis()));
        let public = PublicKey::from_secret_key(&bitcoin::secp256k1::Secp256k1::new(), &secret);
        let public = if compressed {
            bitcoin::PublicKey::new(public)
        } else {
            bitcoin::PublicKey::new_uncompressed(public)
        };
        assert_eq!(signed.key_hash(), public.pubkey_hash().to_byte_array());
        assert_eq!(
            encode::serialize(&signed).len(),
            expected_length,
            "compressed: {compressed}"
        );
        let hex = signed.to_hex();
        assert_eq!(SignedClaim::from_hex(&hex).unwrap(), signed);
        // The signature is for one network only.
        assert!(!signed.is_signed(BitcoinCashNetwork::Chipnet, genesis()));
    }
}

/// A wallet's note is no request, even though both carry the same signature
/// format.
#[test]
fn a_wallet_ticket_keeps_its_purpose() {
    let secret = SecretKey::from_slice(&[0x5e; 32]).unwrap();
    let text = ticket_text(REGTEST, Purpose::Note, &claim());
    let digest = signed_msg_hash(&text);
    let message = Message::from_digest(digest.to_byte_array());
    let signature = BASE64_STANDARD.encode(
        MessageSignature::new(
            bitcoin::secp256k1::Secp256k1::new().sign_ecdsa_recoverable(&message, &secret),
            true,
        )
        .serialize(),
    );
    let signed = SignedClaim::wallet(claim(), Purpose::Note, &signature, REGTEST).unwrap();
    let key_hash = signed.key_hash();
    let posed = SignedClaim {
        purpose: Purpose::Swap,
        ..signed.clone()
    };
    assert!(!posed.is_signed(REGTEST, genesis()));
    // Nor can the same signature be used for another claim.
    let other = SignedClaim::wallet(
        Claim {
            fee: claim().fee + 1,
            ..claim()
        },
        Purpose::Note,
        &signature,
        REGTEST,
    )
    .unwrap();
    assert_ne!(other.key_hash(), key_hash);
    // A wallet-signed ticket with a changed key hash does not verify.
    let mut bytes = encode::serialize(&signed);
    *bytes.last_mut().unwrap() ^= 1;
    let changed = encode::deserialize::<SignedClaim>(&bytes).unwrap();
    assert!(!changed.is_signed(REGTEST, genesis()));
}

#[test]
fn a_signature_of_another_line_recovers_another_key() {
    let secret = SecretKey::from_slice(&[0x5e; 32]).unwrap();
    let signer = PublicKey::from_secret_key(&bitcoin::secp256k1::Secp256k1::new(), &secret);
    let signer = bitcoin::PublicKey::new(signer)
        .pubkey_hash()
        .to_byte_array();
    let text = signed_msg_hash("not the claim");
    let message = Message::from_digest(text.to_byte_array());
    let signature = BASE64_STANDARD.encode(
        MessageSignature::new(
            bitcoin::secp256k1::Secp256k1::new().sign_ecdsa_recoverable(&message, &secret),
            true,
        )
        .serialize(),
    );
    let signed = SignedClaim::wallet(claim(), Purpose::Note, &signature, REGTEST).unwrap();
    assert!(signed.is_signed(REGTEST, genesis()));
    assert_ne!(signed.key_hash(), signer);
    assert!(SignedClaim::wallet(claim(), Purpose::Note, "not base64", REGTEST).is_err());
}

#[test]
fn a_wallet_ticket_of_another_version_or_bad_header_does_not_decode() {
    let signed = claim()
        .sign(Purpose::Note, &signing_key(), genesis())
        .unwrap();
    let bytes = encode::serialize(&signed);
    // Version 3 is unknown.
    let mut changed = bytes.clone();
    changed[0] = 3;
    assert!(encode::deserialize::<SignedClaim>(&changed).is_err());
    // A version 2 claim with a signature header that stands for no Bitcoin
    // Cash address.
    let secret = SecretKey::from_slice(&[0x5e; 32]).unwrap();
    let text = signed_msg_hash(&ticket_text(REGTEST, Purpose::Note, &claim()));
    let message = Message::from_digest(text.to_byte_array());
    let signature = BASE64_STANDARD.encode(
        MessageSignature::new(
            bitcoin::secp256k1::Secp256k1::new().sign_ecdsa_recoverable(&message, &secret),
            true,
        )
        .serialize(),
    );
    let signed = SignedClaim::wallet(claim(), Purpose::Note, &signature, REGTEST).unwrap();
    let mut changed = encode::serialize(&signed);
    changed[CLAIM_BYTES] = 35;
    assert!(encode::deserialize::<SignedClaim>(&changed).is_err());
}

/// A wallet ticket from the published vectors: the line, the signature and
/// the key hash recover, and the encoded bytes carry version 2.
fn check_wallet_ticket(name: &str, network: BitcoinCashNetwork) {
    let vectors = claim_vectors();
    let vector = &vectors["wallet_claims"][name];
    let claim = Claim {
        id: text(&vector["id"]).parse().unwrap(),
        fee: vector["fee"].as_u64().unwrap(),
        size: u32::try_from(vector["size"].as_u64().unwrap()).unwrap(),
        expiry: u32::try_from(vector["expiry"].as_u64().unwrap()).unwrap(),
    };
    let purpose = match vector["purpose"].as_u64().unwrap() {
        0 => Purpose::Note,
        1 => Purpose::Swap,
        other => panic!("purpose {other}"),
    };
    assert_eq!(ticket_text(network, purpose, &claim), text(&vector["text"]));
    let signature = text(&vector["signature_base64"]);
    let signed = SignedClaim::wallet(claim, purpose, signature, network).unwrap();
    assert!(signed.is_wallet_signed());
    assert!(signed.is_signed(network, genesis()));
    assert_eq!(hex::encode(signed.key_hash()), text(&vector["key_hash"]));
    assert_eq!(signed.to_hex(), text(&vector["encoded"]));
    let read = SignedClaim::from_hex(text(&vector["encoded"])).unwrap();
    assert_eq!(read, signed);
    // The raw signature bytes are what the vectors call `signature`.
    let decoded = BASE64_STANDARD.decode(signature).unwrap();
    assert_eq!(hex::encode(decoded), text(&vector["signature"]));
}

#[test]
fn wallet_ticket_vector_chipnet_wallet_note() {
    check_wallet_ticket("chipnet_wallet_note", BitcoinCashNetwork::Chipnet);
}

#[test]
fn wallet_ticket_vector_chipnet_wallet_request() {
    check_wallet_ticket("chipnet_wallet_request", BitcoinCashNetwork::Chipnet);
}
