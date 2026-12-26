// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;
use crate::out_of_band::test_support::{coin, p2pkh_script, signing_key, tx_with};
use bitcoin::consensus::encode::deserialize;
use bitcoin::hashes::sha256;
use bitcoin::opcodes::all::{OP_EQUAL, OP_HASH256};
use bitcoin::script::Builder;
use bitcoin::{Amount, NetworkKind, PrivateKey, TxOut};
use libp2p::identity::Keypair;

fn genesis() -> BlockHash {
    BlockHash::from_byte_array([0x11; 32])
}

/// The peer id of a node whose libp2p key comes from `seed`.
fn node(seed: u8) -> PeerId {
    let key = Keypair::ed25519_from_bytes([seed; 32]).unwrap();
    key.public().to_peer_id()
}

fn p2sh32_script() -> ScriptBuf {
    Builder::new()
        .push_opcode(OP_HASH256)
        .push_slice([0x32; 32])
        .push_opcode(OP_EQUAL)
        .into_script()
}

fn paid(sats: u64, script: ScriptBuf) -> Offer {
    Offer {
        swaps: false,
        price: Some(Price { sats, script }),
    }
}

fn swaps() -> Offer {
    Offer {
        swaps: true,
        price: None,
    }
}

/// The bytes another implementation must sign, field by field.
#[test]
fn an_offer_has_the_documented_layout() {
    assert_eq!(hex::encode(serialize(&swaps())), "0101");
    assert_eq!(hex::encode(serialize(&Offer::default())), "0100");
    let script = p2pkh_script();
    let both = Offer {
        swaps: true,
        ..paid(0x0102_0304_0506_0708, script.clone())
    };
    assert_eq!(
        hex::encode(serialize(&both)),
        format!("0103080706050403020119{}", hex::encode(script.as_bytes()))
    );
}

/// The digest is the one the module describes, built here by hand.
#[test]
fn the_digest_is_the_documented_one() {
    let offer = paid(20_000, p2pkh_script());
    let tag = sha256::Hash::hash(b"p2poolv2/out-of-band/offer");
    let mut preimage = Vec::new();
    preimage.extend_from_slice(tag.as_byte_array());
    preimage.extend_from_slice(tag.as_byte_array());
    preimage.extend_from_slice(&[0x11; 32]);
    preimage.extend_from_slice(&serialize(&offer));
    preimage.extend_from_slice(&node(1).to_bytes());
    assert_eq!(
        offer.digest(genesis(), &node(1)),
        sha256::Hash::hash(&preimage).to_byte_array()
    );
}

#[test]
fn a_signed_offer_survives_its_encoding() {
    let key = signing_key();
    for offer in [
        swaps(),
        paid(1, p2pkh_script()),
        paid(u64::MAX, ScriptBuf::new_p2sh(&p2pkh_script().script_hash())),
        Offer {
            swaps: true,
            ..paid(20_000, p2sh32_script())
        },
        Offer::default(),
    ] {
        let signed = offer.clone().sign(&key, genesis(), &node(1)).unwrap();
        assert_eq!(signed.key_hash(), key.pubkey_hash());
        let bytes = serialize(&signed);
        let read: SignedOffer = deserialize(&bytes).unwrap();
        assert_eq!(read, signed);
        assert_eq!(read.offer, offer);
        assert!(read.is_of(genesis(), &node(1)));
    }
}

/// An offer counts for the node, the share chain and the words it was signed
/// for alone.
#[test]
fn an_offer_cannot_be_passed_on_or_changed() {
    let offer = paid(20_000, p2pkh_script());
    let signed = offer.sign(&signing_key(), genesis(), &node(1)).unwrap();
    assert!(!signed.is_of(genesis(), &node(2)));
    assert!(!signed.is_of(BlockHash::from_byte_array([0x12; 32]), &node(1)));
    for offer in [
        paid(19_999, p2pkh_script()),
        paid(20_000, p2sh32_script()),
        Offer {
            swaps: true,
            ..paid(20_000, p2pkh_script())
        },
    ] {
        let changed = SignedOffer {
            offer,
            ..signed.clone()
        };
        assert!(!changed.is_of(genesis(), &node(1)));
    }
}

#[test]
fn bytes_that_are_no_offer_are_refused() {
    let price = |sats: u64, script: &[u8]| {
        let mut bytes = vec![1, PAID];
        bytes.extend_from_slice(&sats.to_le_bytes());
        bytes.push(script.len() as u8);
        bytes.extend_from_slice(script);
        bytes
    };
    let script = p2sh32_script();
    assert!(deserialize::<Offer>(&price(1, script.as_bytes())).is_ok());
    // No price is zero.
    assert!(deserialize::<Offer>(&price(0, script.as_bytes())).is_err());
    // A script no address stands for, and one longer than any that does.
    assert!(deserialize::<Offer>(&price(1, &[0x6a])).is_err());
    assert!(deserialize::<Offer>(&price(1, &[])).is_err());
    let mut longer = script.to_bytes();
    longer.push(0x51);
    assert!(deserialize::<Offer>(&price(1, &longer)).is_err());
    // Another version, an unknown flag, and bytes after the end.
    assert!(deserialize::<Offer>(&[OFFER_VERSION, SWAPS]).is_ok());
    assert!(deserialize::<Offer>(&[OFFER_VERSION + 1, SWAPS]).is_err());
    assert!(deserialize::<Offer>(&[0, SWAPS]).is_err());
    assert!(deserialize::<Offer>(&[OFFER_VERSION, 4]).is_err());
    assert!(deserialize::<Offer>(&[OFFER_VERSION, SWAPS, 0]).is_err());
}

/// A price is met by all the outputs to its script together, in every
/// transaction of the payload, and by no others.
#[test]
fn a_price_is_met_to_the_satoshi() {
    let price = Price {
        sats: 3_000,
        script: p2pkh_script(),
    };
    let pay = |values: [u64; 2]| {
        let mut parent = tx_with(&[coin(1, 0)], &ScriptBuf::new(), &[1_000], 0);
        parent.output.push(TxOut {
            value: Amount::from_sat(values[0]),
            script_pubkey: p2pkh_script(),
        });
        parent.output[0].script_pubkey = p2sh32_script();
        let spent = bitcoin::OutPoint::new(parent.compute_txid(), 0);
        let mut child = tx_with(&[spent], &ScriptBuf::new(), &[500], 0);
        child.output[0].script_pubkey = p2sh32_script();
        child.output.push(TxOut {
            value: Amount::from_sat(values[1]),
            script_pubkey: p2pkh_script(),
        });
        Payload::from_transactions(vec![parent, child]).unwrap()
    };
    assert_eq!(price.paid_by(&pay([1_000, 2_000])), 3_000);
    assert!(price.is_met_by(&pay([1_000, 2_000])));
    assert!(price.is_met_by(&pay([1_000, 2_001])));
    assert!(!price.is_met_by(&pay([1_000, 1_999])));
}

#[test]
fn an_offer_of_nothing_is_empty() {
    assert!(Offer::default().is_empty());
    assert!(!swaps().is_empty());
    assert!(!paid(1, p2pkh_script()).is_empty());
}

/// The offer vectors published for porters, described in
/// `docs/porting/spec/02-wire-messages.md`. Each `offer_vector_` test signs
/// the offer from the file's fields and checks every value on the way; each
/// `offer_vector_must_fail_` test reads the file's bytes and checks the
/// refusal.
const OFFER_VECTORS: &str = include_str!("../../../../docs/porting/vectors/out_of_band.json");
const GENESIS_VECTORS: &str = include_str!("../../../../docs/porting/vectors/genesis.json");

fn vectors(file: &str) -> serde_json::Value {
    serde_json::from_str(file).unwrap()
}

fn text(vector: &serde_json::Value) -> &str {
    vector.as_str().unwrap()
}

fn bytes(vector: &serde_json::Value) -> Vec<u8> {
    hex::decode(text(vector)).unwrap()
}

/// Sign the offer `name` with its key, whose public key is written
/// `compressed` or not, and compare each step with the file.
fn check_offer(name: &str, compressed: bool) {
    let vectors_file = vectors(OFFER_VECTORS);
    let vector = &vectors_file["offers"][name];
    let networks = &vectors(GENESIS_VECTORS)["networks"];
    let genesis = text(&networks[text(&vector["network"])]["share_hash"])
        .parse()
        .unwrap();
    let mut key = PrivateKey::from_slice(&bytes(&vector["secret_key"]), NetworkKind::Test).unwrap();
    key.compressed = compressed;
    let peer = PeerId::from_bytes(&bytes(&vector["peer_id"])).unwrap();
    let sats = vector["price"].as_u64().unwrap();
    let offer = Offer {
        swaps: vector["swaps"].as_bool().unwrap(),
        price: (sats > 0).then(|| Price {
            sats,
            script: ScriptBuf::from_bytes(bytes(&vector["script"])),
        }),
    };

    assert_eq!(serialize(&offer), bytes(&vector["offer_bytes"]));
    assert_eq!(
        hex::encode(offer.digest(genesis, &peer)),
        text(&vector["digest"])
    );
    let signed = offer.sign(&TradeKey::new(key), genesis, &peer).unwrap();
    assert_eq!(hex::encode(signed.key_hash()), text(&vector["key_hash"]));
    assert_eq!(hex::encode(serialize(&signed)), text(&vector["encoded"]));
    let expected = [
        text(&vector["offer_bytes"]),
        text(&vector["public_key"]),
        text(&vector["signature"]),
    ];
    assert_eq!(expected.concat(), text(&vector["encoded"]));

    let read: SignedOffer = deserialize(&bytes(&vector["encoded"])).unwrap();
    assert_eq!(read, signed);
    assert!(read.is_of(genesis, &peer));
}

fn check_refused_offer(name: &str, refusal: &str) {
    let vector = &vectors(OFFER_VECTORS)["offers_must_fail"][name];
    let error = deserialize::<SignedOffer>(&bytes(&vector["encoded"])).unwrap_err();
    assert!(error.to_string().contains(refusal), "{name}: {error}");
}

#[test]
fn offer_vector_chipnet_offer_for_miners() {
    check_offer("chipnet_offer_for_miners", true);
}

#[test]
fn offer_vector_mainnet_offer_for_miners_and_for_pay() {
    check_offer("mainnet_offer_for_miners_and_for_pay", false);
}

#[test]
fn offer_vector_must_fail_unknown_version() {
    check_refused_offer("unknown_version", "Unknown offer version");
}

#[test]
fn offer_vector_must_fail_unknown_flag() {
    check_refused_offer("unknown_flag", "Unknown offer flags");
}

#[test]
fn offer_vector_must_fail_price_zero() {
    check_refused_offer("price_zero", "Not a price");
}

#[test]
fn offer_vector_must_fail_not_an_address() {
    check_refused_offer("not_an_address", "Not the script of an address");
}
