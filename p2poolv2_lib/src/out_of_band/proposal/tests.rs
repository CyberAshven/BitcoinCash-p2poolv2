// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;
use crate::out_of_band::test_support::{coin, template, tx};
use bitcoin::consensus::serialize;

#[test]
fn the_coinbase_starts_with_the_height_and_is_over_65_bytes() {
    let coinbase = proposal_coinbase(200, 4_000);
    assert!(coinbase.is_coinbase());
    assert!(serialize(&coinbase).len() >= 65);
    let height = Builder::new().push_int(200).into_script();
    assert!(
        coinbase.input[0]
            .script_sig
            .as_bytes()
            .starts_with(height.as_bytes())
    );
    assert_eq!(coinbase.output[0].value, Amount::from_sat(4_000));
    // A height of 16 or less is a small-integer opcode, as BIP 34 reads it.
    assert_eq!(
        proposal_coinbase(1, 0).input[0].script_sig.as_bytes()[0],
        0x51
    );
}

#[test]
fn the_block_builds_on_the_template_in_canonical_order() {
    let template = template(&[]);
    let transactions: Vec<Transaction> =
        (1..=5).map(|seed| tx(&[coin(seed, 0)], &[1_000])).collect();
    let block = proposal_block(&template, transactions, 9_000).unwrap();

    assert_eq!(
        block.header.prev_blockhash.to_string(),
        template.previousblockhash
    );
    assert_eq!(block.header.time, template.curtime);
    assert_eq!(
        format!("{:08x}", block.header.bits.to_consensus()),
        template.bits
    );
    assert_eq!(block.header.version.to_consensus(), template.version);
    assert!(block.check_merkle_root());
    assert!(block.txdata[0].is_coinbase());
    assert_eq!(block.txdata[0].output[0].value, Amount::from_sat(9_000));
    let keys: Vec<[u8; 32]> = block.txdata[1..]
        .iter()
        .map(|transaction| ctor_key(&transaction.compute_txid()))
        .collect();
    let mut sorted = keys.clone();
    sorted.sort();
    assert_eq!(keys, sorted);
    assert_eq!(keys.len(), 5);
}

#[test]
fn canonical_order_is_the_displayed_txid_order() {
    let mut transactions: Vec<Transaction> =
        (1..=8).map(|seed| tx(&[coin(seed, 0)], &[1_000])).collect();
    canonical_order(&mut transactions);
    let displayed: Vec<String> = transactions
        .iter()
        .map(|transaction| transaction.compute_txid().to_string())
        .collect();
    let mut sorted = displayed.clone();
    sorted.sort();
    assert_eq!(displayed, sorted);
}

#[test]
fn a_template_with_a_bad_parent_is_an_error() {
    let mut template = template(&[]);
    template.previousblockhash = "zz".to_string();
    assert!(proposal_block(&template, Vec::new(), 0).is_err());
}
