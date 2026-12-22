// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use crate::out_of_band::test_support::{
    coin, other_script, p2pkh_script, p2pkh_unlock, tx, tx_with,
};
use bitcoin::Transaction;

fn confirmed(value: u64, script_pubkey: ScriptBuf) -> Option<Coin> {
    Some(Coin {
        value,
        script_pubkey,
        confirmations: 1,
    })
}

fn payload(transactions: Vec<Transaction>) -> Payload {
    Payload::from_transactions(transactions).unwrap()
}

#[test]
fn the_fee_is_inputs_less_outputs() {
    let coins = HashMap::from([(coin(1, 0), confirmed(10_000, other_script()))]);
    let payload = payload(vec![tx(&[coin(1, 0)], &[7_000, 1_000])]);
    assert_eq!(judge(&payload, &coins, DEFAULT_MAX_INPUTS), Ok(2_000));
}

#[test]
fn a_package_fee_counts_every_transaction_once() {
    let parent = tx(&[coin(1, 0)], &[9_000]);
    let child = tx(&[OutPoint::new(parent.compute_txid(), 0)], &[6_000]);
    let coins = HashMap::from([(coin(1, 0), confirmed(10_000, other_script()))]);
    // 1,000 paid by the parent and 3,000 by the child.
    assert_eq!(
        judge(&payload(vec![parent, child]), &coins, DEFAULT_MAX_INPUTS),
        Ok(4_000)
    );
}

#[test]
fn outputs_worth_more_than_inputs_are_refused() {
    let coins = HashMap::from([(coin(1, 0), confirmed(10_000, other_script()))]);
    let over = payload(vec![tx(&[coin(1, 0)], &[10_001])]);
    assert_eq!(
        judge(&over, &coins, DEFAULT_MAX_INPUTS),
        Err(Refusal::OutputsOverInputs)
    );
    let exact = payload(vec![tx(&[coin(1, 0)], &[10_000])]);
    assert_eq!(judge(&exact, &coins, DEFAULT_MAX_INPUTS), Ok(0));
}

#[test]
fn a_spent_or_unknown_coin_is_a_lost_race() {
    let spent = HashMap::from([(coin(1, 0), None)]);
    let payload = payload(vec![tx(&[coin(1, 0)], &[1_000])]);
    let refusal = judge(&payload, &spent, DEFAULT_MAX_INPUTS).unwrap_err();
    assert_eq!(refusal, Refusal::MissingOrSpent(coin(1, 0)));
    assert!(matches!(refusal, Refusal::MissingOrSpent(_)));
    let refusal = judge(&payload, &HashMap::new(), DEFAULT_MAX_INPUTS).unwrap_err();
    assert_eq!(refusal, Refusal::MissingOrSpent(coin(1, 0)));
}

#[test]
fn a_mempool_coin_outside_the_package_is_refused() {
    let coins = HashMap::from([(
        coin(1, 0),
        Some(Coin {
            value: 10_000,
            script_pubkey: other_script(),
            confirmations: 0,
        }),
    )]);
    let refusal = judge(
        &payload(vec![tx(&[coin(1, 0)], &[1_000])]),
        &coins,
        DEFAULT_MAX_INPUTS,
    )
    .unwrap_err();
    assert_eq!(refusal, Refusal::Unconfirmed(coin(1, 0)));
    assert!(!matches!(refusal, Refusal::MissingOrSpent(_)));
}

#[test]
fn the_input_cap_takes_its_count_and_refuses_one_more() {
    let inputs: Vec<OutPoint> = (0..4).map(|vout| coin(1, vout)).collect();
    let coins: HashMap<OutPoint, Option<Coin>> = inputs
        .iter()
        .map(|&outpoint| (outpoint, confirmed(1_000, other_script())))
        .collect();
    let payload = payload(vec![tx(&inputs, &[1_000])]);
    assert_eq!(judge(&payload, &coins, 4), Ok(3_000));
    assert_eq!(
        judge(&payload, &coins, 3),
        Err(Refusal::TooManyInputs { count: 4, cap: 3 })
    );
}

#[test]
fn a_p2pkh_input_signed_with_sighash_utxos_is_refused() {
    let coins = HashMap::from([(coin(1, 0), confirmed(10_000, p2pkh_script()))]);
    // SIGHASH_ALL | SIGHASH_UTXOS | SIGHASH_FORKID.
    let utxos = payload(vec![tx_with(
        &[coin(1, 0)],
        &p2pkh_unlock(0x61),
        &[1_000],
        0,
    )]);
    assert_eq!(
        judge(&utxos, &coins, DEFAULT_MAX_INPUTS),
        Err(Refusal::SighashUtxos {
            transaction: 0,
            input: 0
        })
    );
    // SIGHASH_ALL | SIGHASH_FORKID.
    let plain = payload(vec![tx_with(
        &[coin(1, 0)],
        &p2pkh_unlock(0x41),
        &[1_000],
        0,
    )]);
    assert_eq!(judge(&plain, &coins, DEFAULT_MAX_INPUTS), Ok(9_000));
}

#[test]
fn sighash_utxos_on_a_coin_that_is_not_p2pkh_is_left_to_consensus() {
    let coins = HashMap::from([(coin(1, 0), confirmed(10_000, other_script()))]);
    let utxos = payload(vec![tx_with(
        &[coin(1, 0)],
        &p2pkh_unlock(0x61),
        &[1_000],
        0,
    )]);
    assert_eq!(judge(&utxos, &coins, DEFAULT_MAX_INPUTS), Ok(9_000));
}

#[test]
fn sighash_utxos_on_a_p2pkh_output_of_the_package_is_refused() {
    let parent = tx(&[coin(1, 0)], &[9_000]);
    let child = tx_with(
        &[OutPoint::new(parent.compute_txid(), 0)],
        &p2pkh_unlock(0x61),
        &[6_000],
        0,
    );
    let coins = HashMap::from([(coin(1, 0), confirmed(10_000, other_script()))]);
    assert_eq!(
        judge(&payload(vec![parent, child]), &coins, DEFAULT_MAX_INPUTS),
        Err(Refusal::SighashUtxos {
            transaction: 1,
            input: 0
        })
    );
}

#[test]
fn an_unlock_that_is_not_a_signature_push_is_left_to_consensus() {
    assert!(!signs_with_sighash_utxos(&ScriptBuf::new()));
    assert!(!signs_with_sighash_utxos(&ScriptBuf::from_bytes(vec![
        0x51
    ])));
    assert!(signs_with_sighash_utxos(&p2pkh_unlock(0xe1)));
    assert!(!signs_with_sighash_utxos(&p2pkh_unlock(0xc1)));
}
