// SPDX-FileCopyrightText: 2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The payout vault of `docs/payouts/owning-payouts-with-an-nft.md`, run in
//! the Bitcoin Cash script machine (`test_utils::bch_vm`) and libauth-rs's
//! BCH 2026 VM.
//!
//! A miner may be paid to a P2SH32 address, so the vault needs nothing from
//! the share chain and no node builds one. These tests hold the design's
//! script to what the page says of it.

use crate::shares::bch_htlc::p2sh32_script;
use crate::test_utils::bch_vm::{PREFIX_TOKEN, SpendMetrics, run_p2sh32_spend_with_both_vms};
use bitcoin::absolute::LockTime;
use bitcoin::hashes::{Hash, sha256d};
use bitcoin::script::PushBytesBuf;
use bitcoin::transaction::Version;
use bitcoin::{
    Amount, OutPoint, PubkeyHash, ScriptBuf, Sequence, Transaction, TxIn, TxOut, Txid, Witness,
};

const OWNER: [u8; 32] = [0xaa; 32];
const OTHER: [u8; 32] = [0xbb; 32];

const HAS_NFT: u8 = 0x20;
const HAS_AMOUNT: u8 = 0x10;
const IMMUTABLE: u8 = 0;
const MUTABLE: u8 = 1;

/// The vault's redeem script: input 0 spends, and output 0 receives, the
/// immutable NFT of `category`.
fn redeem_script(category: [u8; 32]) -> Vec<u8> {
    let mut script = Vec::with_capacity(40);
    script.push(0x20);
    script.extend_from_slice(&category);
    // OP_DUP OP_0 OP_UTXOTOKENCATEGORY OP_EQUALVERIFY
    script.extend_from_slice(&[0x76, 0x00, 0xce, 0x88]);
    // OP_0 OP_OUTPUTTOKENCATEGORY OP_EQUAL
    script.extend_from_slice(&[0x00, 0xd1, 0x87]);
    script
}

fn p2pkh(number: u8) -> ScriptBuf {
    ScriptBuf::new_p2pkh(&PubkeyHash::from_byte_array([number; 20]))
}

/// A P2PKH output holding the NFT of `category` with `capability`.
fn nft(category: [u8; 32], capability: u8, number: u8) -> TxOut {
    let mut field = vec![PREFIX_TOKEN];
    field.extend_from_slice(&category);
    field.push(HAS_NFT | capability);
    field.extend_from_slice(p2pkh(number).as_bytes());
    TxOut {
        value: Amount::from_sat(1_000),
        script_pubkey: ScriptBuf::from_bytes(field),
    }
}

/// A P2PKH output with no token.
fn coins(value: u64, number: u8) -> TxOut {
    TxOut {
        value: Amount::from_sat(value),
        script_pubkey: p2pkh(number),
    }
}

/// A payout of the pool to the vault of `OWNER`.
fn payout() -> TxOut {
    let hash = sha256d::Hash::hash(&redeem_script(OWNER)).to_byte_array();
    TxOut {
        value: Amount::from_sat(17_472),
        script_pubkey: p2sh32_script(&hash),
    }
}

/// Spend `first` at input 0 and a vault payout at input 1 into `outputs`,
/// and run the vault's input. Input 0's signature is the wallet's, and no
/// concern of the vault's.
fn sweep(first: TxOut, outputs: Vec<TxOut>) -> Result<SpendMetrics, String> {
    let unlocking = PushBytesBuf::try_from(redeem_script(OWNER)).unwrap();
    let input = |index: u8, script_sig: ScriptBuf| TxIn {
        previous_output: OutPoint::new(Txid::from_byte_array([index; 32]), 0),
        script_sig,
        sequence: Sequence::MAX,
        witness: Witness::new(),
    };
    let transaction = Transaction {
        version: Version::TWO,
        lock_time: LockTime::ZERO,
        input: vec![
            input(1, ScriptBuf::new()),
            input(2, ScriptBuf::builder().push_slice(unlocking).into_script()),
        ],
        output: outputs,
    };
    run_p2sh32_spend_with_both_vms(&transaction, 1, &[first, payout()])
}

#[test]
fn the_holder_of_the_nft_sweeps_a_payout_and_keeps_the_nft() {
    let outputs = vec![nft(OWNER, IMMUTABLE, 1), coins(17_000, 1)];
    let metrics = sweep(nft(OWNER, IMMUTABLE, 1), outputs).unwrap();
    assert!(metrics.operation_cost * 10 < metrics.operation_cost_limit);
}

#[test]
fn the_nft_may_move_to_a_new_owner_in_the_sweep() {
    let outputs = vec![nft(OWNER, IMMUTABLE, 2), coins(17_000, 1)];
    assert!(sweep(nft(OWNER, IMMUTABLE, 1), outputs).is_ok());
}

#[test]
fn a_spend_without_the_nft_is_refused() {
    let outputs = vec![coins(17_000, 1)];
    assert!(sweep(coins(1_000, 1), outputs).is_err());
}

#[test]
fn an_nft_of_another_category_is_refused() {
    let outputs = vec![nft(OTHER, IMMUTABLE, 1), coins(17_000, 1)];
    assert!(sweep(nft(OTHER, IMMUTABLE, 1), outputs).is_err());
}

#[test]
fn a_mutable_nft_of_the_category_is_refused() {
    let outputs = vec![nft(OWNER, MUTABLE, 1), coins(17_000, 1)];
    assert!(sweep(nft(OWNER, MUTABLE, 1), outputs).is_err());
}

/// Losing the NFT would lock every later payout for good.
#[test]
fn a_sweep_that_burns_the_nft_is_refused() {
    let outputs = vec![coins(17_000, 1)];
    assert!(sweep(nft(OWNER, IMMUTABLE, 1), outputs).is_err());
}

/// An immutable NFT and a fungible token of one category read the same to
/// `OP_UTXOTOKENCATEGORY`, so a category with fungible tokens would have as
/// many owners. The page has a buyer check the genesis transaction for this.
#[test]
fn a_fungible_token_of_the_category_opens_the_vault() {
    let mut field = vec![PREFIX_TOKEN];
    field.extend_from_slice(&OWNER);
    field.extend_from_slice(&[HAS_AMOUNT, 1]);
    field.extend_from_slice(p2pkh(1).as_bytes());
    let fungible = TxOut {
        value: Amount::from_sat(1_000),
        script_pubkey: ScriptBuf::from_bytes(field),
    };
    let outputs = vec![fungible.clone(), coins(17_000, 1)];
    assert!(sweep(fungible, outputs).is_ok());
}
