// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use crate::out_of_band::test_support::{
    coin, other_script, p2pkh_unlock, signing_key, tx, tx_with,
};
use crate::shares::bch_sighash::signature_hash;
use crate::shares::bch_trade::TradeKey;
use crate::test_utils::TRADE_SELLER_SECRET_KEY;
use bitcoin::script::{Builder, PushBytesBuf};
use bitcoin::secp256k1::{Message, Secp256k1, SecretKey};
use bitcoin::{ScriptBuf, Sequence};

const VALUE: u64 = 50_000;

fn key() -> TradeKey {
    signing_key()
}

/// `transaction` with input `index` signed by [`key`] for a P2PKH coin
/// worth [`VALUE`].
fn signed(transaction: Transaction, index: usize) -> Transaction {
    crate::out_of_band::test_support::signed(transaction, index, VALUE)
}

/// What BCHN's `DSPSignatureChecker` hashes for `spender`: the digest its
/// signature must sign, from the proof's fields alone.
fn digest_from_proof(proof: &DoubleSpendProof, spender: &Spender, script_code: &[u8]) -> [u8; 32] {
    let mut preimage = Vec::new();
    preimage.extend_from_slice(&spender.version.to_le_bytes());
    preimage.extend_from_slice(&spender.hashes.prevouts);
    preimage.extend_from_slice(&spender.hashes.sequences);
    encode_into(&proof.coin, &mut preimage);
    encode_into(&VarInt(script_code.len() as u64), &mut preimage);
    preimage.extend_from_slice(script_code);
    preimage.extend_from_slice(&VALUE.to_le_bytes());
    preimage.extend_from_slice(&spender.sequence.to_le_bytes());
    preimage.extend_from_slice(&spender.hashes.outputs);
    preimage.extend_from_slice(&spender.lock_time.to_le_bytes());
    let hash_type = *spender.signature.last().unwrap();
    preimage.extend_from_slice(&u32::from(hash_type).to_le_bytes());
    sha256d::Hash::hash(&preimage).to_byte_array()
}

/// The spender of `proof` that came from `transaction`.
fn spender_of<'a>(proof: &'a DoubleSpendProof, transaction: &Transaction) -> &'a Spender {
    let wanted = Spender::of(transaction, proof.coin, 0).unwrap();
    if proof.first == wanted {
        &proof.first
    } else {
        assert_eq!(proof.second, wanted);
        &proof.second
    }
}

/// Each spend's signed digest, rebuilt from what the proof carries, is the
/// digest the spend's signature signs: the node can check both.
fn assert_digests_match(proof: &DoubleSpendProof, spends: [(&Transaction, usize); 2]) {
    let script = key().p2pkh_script();
    for (transaction, index) in spends {
        let spender = spender_of(proof, transaction);
        let hash_type = SighashType::from_byte(*spender.signature.last().unwrap()).unwrap();
        let expected =
            signature_hash(transaction, index, script.as_bytes(), VALUE, hash_type).unwrap();
        assert_eq!(
            digest_from_proof(proof, spender, script.as_bytes()),
            expected
        );
    }
}

#[test]
fn a_proof_carries_what_each_signature_signs() {
    let spent = coin(1, 0);
    let payload = signed(
        tx_with(&[coin(2, 3), spent], &p2pkh_unlock(0x41), &[1_000], 300),
        1,
    );
    let payment = signed(tx(&[spent], &[40_000]), 0);
    let proof = DoubleSpendProof::build(spent, &key().p2pkh_script(), &payload, &payment).unwrap();

    assert_eq!(proof.coin(), spent);
    assert_digests_match(&proof, [(&payload, 1), (&payment, 0)]);
}

#[test]
fn the_order_of_the_two_spends_does_not_change_the_proof() {
    let spent = coin(1, 0);
    let script = key().p2pkh_script();
    let payload = signed(tx(&[spent], &[1_000]), 0);
    let payment = signed(tx(&[spent], &[2_000]), 0);

    let one = DoubleSpendProof::build(spent, &script, &payload, &payment).unwrap();
    let other = DoubleSpendProof::build(spent, &script, &payment, &payload).unwrap();

    assert_eq!(one, other);
    assert_eq!(one.to_bytes(), other.to_bytes());
    assert_eq!(one.id(), other.id());
}

#[test]
fn spends_are_ordered_by_outputs_hash_as_a_number() {
    let spent = coin(1, 0);
    let script = key().p2pkh_script();
    // Many pairs, so both orders of the arguments and of the hashes occur.
    for value in 1_000..1_040 {
        let payload = signed(tx(&[spent], &[value]), 0);
        let payment = signed(tx(&[spent], &[value + 1]), 0);
        let proof = DoubleSpendProof::build(spent, &script, &payload, &payment).unwrap();
        let mut first = proof.first.hashes.outputs;
        let mut second = proof.second.hashes.outputs;
        first.reverse();
        second.reverse();
        assert!(first < second, "value {value}");
    }
}

#[test]
fn equal_outputs_are_ordered_by_the_outpoints_hash_as_a_number() {
    let spent = coin(1, 0);
    let script = key().p2pkh_script();
    for seed in 10..30 {
        // Same outputs, another second input: only the outpoints differ.
        let payload = signed(tx(&[spent, coin(seed, 0)], &[1_000]), 0);
        let payment = signed(tx(&[spent, coin(seed + 100, 0)], &[1_000]), 0);
        let proof = DoubleSpendProof::build(spent, &script, &payload, &payment).unwrap();
        assert_eq!(proof.first.hashes.outputs, proof.second.hashes.outputs);
        let mut first = proof.first.hashes.prevouts;
        let mut second = proof.second.hashes.prevouts;
        first.reverse();
        second.reverse();
        assert!(first < second, "seed {seed}");
    }
}

#[test]
fn the_bytes_are_the_coin_then_each_spend() {
    let spent = coin(1, 7);
    let payload = signed(tx(&[spent], &[1_000]), 0);
    let payment = signed(tx(&[spent], &[2_000]), 0);
    let proof = DoubleSpendProof::build(spent, &key().p2pkh_script(), &payload, &payment).unwrap();
    let bytes = proof.to_bytes();

    // A Schnorr signature is 64 bytes plus its type: each spend is 12 bytes
    // of numbers, three hashes, a push count, a length and 65 bytes.
    let spend_bytes = 12 + 96 + 1 + 1 + 65;
    assert_eq!(bytes.len(), 36 + 2 * spend_bytes);
    assert_eq!(bytes[..32], spent.txid.to_byte_array());
    assert_eq!(bytes[32..36], 7u32.to_le_bytes());
    let first = &bytes[36..36 + spend_bytes];
    assert_eq!(first[..4], 2u32.to_le_bytes());
    assert_eq!(first[4..8], Sequence::MAX.to_consensus_u32().to_le_bytes());
    assert_eq!(first[8..12], 0u32.to_le_bytes());
    assert_eq!(first[12..44], proof.first.hashes.prevouts);
    assert_eq!(first[44..76], proof.first.hashes.sequences);
    assert_eq!(first[76..108], proof.first.hashes.outputs);
    assert_eq!(first[108..110], [1, 65]);
    assert_eq!(first[110..], proof.first.signature[..]);
    assert_eq!(proof.id(), sha256d::Hash::hash(&bytes));
}

#[test]
fn anyone_can_pay_leaves_out_the_outpoints_and_sequences() {
    let spent = coin(1, 0);
    // SIGHASH_ALL | FORKID | ANYONECANPAY.
    let payload = tx_with(&[spent], &p2pkh_unlock(0xc1), &[1_000], 0);
    let payment = tx(&[spent], &[2_000]);
    let proof = DoubleSpendProof::build(spent, &key().p2pkh_script(), &payload, &payment).unwrap();
    let spender = spender_of(&proof, &payload);

    assert_eq!(spender.hashes.prevouts, [0; 32]);
    assert_eq!(spender.hashes.sequences, [0; 32]);
    assert_ne!(spender.hashes.outputs, [0; 32]);
    assert_digests_match_unsigned(&proof, &payload, 0);
}

#[test]
fn single_commits_to_its_own_output_only() {
    let spent = coin(1, 0);
    // SIGHASH_SINGLE | FORKID, input 1 of 2: output 1 of 2.
    let payload = tx_with(
        &[coin(2, 0), spent],
        &p2pkh_unlock(0x43),
        &[1_000, 2_000],
        0,
    );
    let payment = tx(&[spent], &[2_000]);
    let proof = DoubleSpendProof::build(spent, &key().p2pkh_script(), &payload, &payment).unwrap();
    let spender = spender_of(&proof, &payload);

    assert_ne!(spender.hashes.prevouts, [0; 32]);
    assert_eq!(spender.hashes.sequences, [0; 32]);
    let mut own_output = Vec::new();
    encode_into(&payload.output[1], &mut own_output);
    assert_eq!(
        spender.hashes.outputs,
        sha256d::Hash::hash(&own_output).to_byte_array()
    );
    assert_digests_match_unsigned(&proof, &payload, 1);
}

#[test]
fn single_past_the_last_output_and_none_commit_to_no_output() {
    let spent = coin(1, 0);
    let payment = tx(&[spent], &[2_000]);
    // SIGHASH_SINGLE | FORKID on input 1 of a one-output spend.
    let single = tx_with(&[coin(2, 0), spent], &p2pkh_unlock(0x43), &[1_000], 0);
    // SIGHASH_NONE | FORKID.
    let none = tx_with(&[spent], &p2pkh_unlock(0x42), &[1_000], 0);
    for (payload, index) in [(single, 1), (none, 0)] {
        let proof =
            DoubleSpendProof::build(spent, &key().p2pkh_script(), &payload, &payment).unwrap();
        let spender = spender_of(&proof, &payload);
        assert_eq!(spender.hashes.sequences, [0; 32]);
        assert_eq!(spender.hashes.outputs, [0; 32]);
        assert_digests_match_unsigned(&proof, &payload, index);
    }
}

/// As [`assert_digests_match`], for a spend whose signature is not real:
/// the digest its type selects.
fn assert_digests_match_unsigned(
    proof: &DoubleSpendProof,
    transaction: &Transaction,
    index: usize,
) {
    let script = key().p2pkh_script();
    let spender = spender_of(proof, transaction);
    let hash_type = SighashType::from_byte(*spender.signature.last().unwrap()).unwrap();
    let expected = signature_hash(transaction, index, script.as_bytes(), VALUE, hash_type).unwrap();
    assert_eq!(
        digest_from_proof(proof, spender, script.as_bytes()),
        expected
    );
}

#[test]
fn a_coin_that_is_not_p2pkh_gets_no_proof() {
    let spent = coin(1, 0);
    let payload = signed(tx(&[spent], &[1_000]), 0);
    let payment = signed(tx(&[spent], &[2_000]), 0);
    let p2sh = ScriptBuf::new_p2sh(&bitcoin::ScriptHash::from_byte_array([3; 20]));

    for script in [other_script(), p2sh] {
        assert_eq!(
            DoubleSpendProof::build(spent, &script, &payload, &payment),
            Err(ProofError::NotP2pkh)
        );
    }
}

#[test]
fn one_transaction_twice_is_no_double_spend() {
    let spent = coin(1, 0);
    let payment = signed(tx(&[spent], &[2_000]), 0);
    assert_eq!(
        DoubleSpendProof::build(spent, &key().p2pkh_script(), &payment, &payment),
        Err(ProofError::SameTransaction)
    );
}

#[test]
fn two_transactions_signing_the_same_spend_are_no_double_spend() {
    let spent = coin(1, 0);
    // The same signed spend of the coin; the two differ only in another
    // input's unlocking script, which no signature covers.
    let payment = signed(tx(&[spent, coin(2, 0)], &[2_000]), 0);
    let mut copy = payment.clone();
    copy.input[1].script_sig = p2pkh_unlock(0x42);
    assert_ne!(payment.compute_txid(), copy.compute_txid());

    assert_eq!(
        DoubleSpendProof::build(spent, &key().p2pkh_script(), &payment, &copy),
        Err(ProofError::SameSpender)
    );
}

#[test]
fn both_spends_must_spend_the_coin() {
    let spent = coin(1, 0);
    let script = key().p2pkh_script();
    let payment = signed(tx(&[spent], &[2_000]), 0);
    let elsewhere = signed(tx(&[coin(1, 1)], &[2_000]), 0);
    assert_eq!(
        DoubleSpendProof::build(spent, &script, &elsewhere, &payment),
        Err(ProofError::NotSpending(0))
    );
    assert_eq!(
        DoubleSpendProof::build(spent, &script, &payment, &elsewhere),
        Err(ProofError::NotSpending(1))
    );
}

#[test]
fn a_signature_no_node_takes_in_a_proof_gets_none() {
    let spent = coin(1, 0);
    let script = key().p2pkh_script();
    let payment = signed(tx(&[spent], &[2_000]), 0);
    // SIGHASH_UTXOS, no FORKID, and an undefined base type.
    for hash_type in [0x61, 0x01, 0x44] {
        let payload = tx_with(&[spent], &p2pkh_unlock(hash_type), &[1_000], 0);
        let error = DoubleSpendProof::build(spent, &script, &payload, &payment).unwrap_err();
        assert!(
            matches!(error, ProofError::Sighash { spend: 0, .. }),
            "{hash_type:#04x}: {error}"
        );
    }
    let mut no_signature = tx(&[spent], &[1_000]);
    no_signature.input[0].script_sig = ScriptBuf::new();
    assert_eq!(
        DoubleSpendProof::build(spent, &script, &payment, &no_signature),
        Err(ProofError::NoSignature(1))
    );
}

#[test]
fn verify_p2pkh_spend_accepts_a_valid_schnorr_and_ecdsa_spend() {
    let spent = coin(1, 0);
    let script = key().p2pkh_script();
    let schnorr = signed(tx(&[spent], &[1_000]), 0);
    assert_eq!(verify_p2pkh_spend(&schnorr, spent, VALUE, &script), Ok(()));

    let mut ecdsa = tx(&[spent], &[2_000]);
    let sighash_type = SighashType::from_byte(0x41).unwrap();
    let digest = signature_hash(&ecdsa, 0, script.as_bytes(), VALUE, sighash_type).unwrap();
    let secp = Secp256k1::signing_only();
    let secret = SecretKey::from_slice(&TRADE_SELLER_SECRET_KEY).unwrap();
    let mut signature = secp.sign_ecdsa(&Message::from_digest(digest), &secret);
    signature.normalize_s();
    let mut encoded = signature.serialize_der().to_vec();
    encoded.push(0x41);
    ecdsa.input[0].script_sig = Builder::new()
        .push_slice(PushBytesBuf::try_from(encoded).unwrap())
        .push_slice(PushBytesBuf::try_from(key().public_key().to_vec()).unwrap())
        .into_script();
    assert_eq!(verify_p2pkh_spend(&ecdsa, spent, VALUE, &script), Ok(()));
}

#[test]
fn verify_p2pkh_spend_refuses_bad_signature_wrong_value_wrong_key_and_extra_push() {
    let spent = coin(1, 0);
    let script = key().p2pkh_script();
    let valid = signed(tx(&[spent], &[1_000]), 0);

    // Wrong coin value invalidates the sighash digest.
    assert!(matches!(
        verify_p2pkh_spend(&valid, spent, VALUE + 1, &script),
        Err(ProofError::InvalidSignature(_))
    ));

    // Tampered signature byte fails verification.
    let mut tampered = valid.clone();
    let mut sig_bytes = tampered.input[0].script_sig.to_bytes();
    sig_bytes[1] ^= 0x01;
    tampered.input[0].script_sig = ScriptBuf::from_bytes(sig_bytes);
    assert!(matches!(
        verify_p2pkh_spend(&tampered, spent, VALUE, &script),
        Err(ProofError::InvalidSignature(_))
    ));

    // Wrong public key hash does not match the coin.
    let other_script_p2pkh =
        ScriptBuf::new_p2pkh(&bitcoin::PubkeyHash::from_byte_array([0x42; 20]));
    assert!(matches!(
        verify_p2pkh_spend(&valid, spent, VALUE, &other_script_p2pkh),
        Err(ProofError::InvalidSignature(_))
    ));

    // Extra trailing push in scriptSig is rejected.
    let mut extra = valid;
    let mut extra_bytes = extra.input[0].script_sig.to_bytes();
    extra_bytes.push(0x51);
    extra.input[0].script_sig = ScriptBuf::from_bytes(extra_bytes);
    assert!(matches!(
        verify_p2pkh_spend(&extra, spent, VALUE, &script),
        Err(ProofError::InvalidSignature(_))
    ));

    // Non-P2PKH locking script is refused.
    assert_eq!(
        verify_p2pkh_spend(
            &signed(tx(&[spent], &[1_000]), 0),
            spent,
            VALUE,
            &other_script()
        ),
        Err(ProofError::NotP2pkh)
    );
}
