// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use serde_json::json;

#[test]
fn gettxout_null_is_a_spent_or_unknown_coin() {
    assert_eq!(coin_from_gettxout(&serde_json::Value::Null), Ok(None));
}

#[test]
fn gettxout_gives_the_value_in_satoshis_the_script_and_confirmations() {
    let answer = json!({
        "bestblock": "00",
        "confirmations": 3,
        "value": 12.34567891,
        "scriptPubKey": {"hex": "76a914070707070707070707070707070707070707070788ac"},
        "coinbase": false,
    });
    let coin = coin_from_gettxout(&answer).unwrap().unwrap();
    assert_eq!(coin.value, 1_234_567_891);
    assert_eq!(coin.confirmations, 3);
    assert!(coin.script_pubkey.is_p2pkh());
}

#[test]
fn every_satoshi_amount_survives_the_bch_float() {
    for satoshis_in in [0u64, 1, 546, 99_999_999, 100_000_001, 2_099_999_997_690_000] {
        let answer = json!({
            "confirmations": 1,
            "value": satoshis_in as f64 / 100_000_000.0,
            "scriptPubKey": {"hex": "51"},
        });
        assert_eq!(
            coin_from_gettxout(&answer).unwrap().unwrap().value,
            satoshis_in
        );
    }
}

#[test]
fn gettxout_without_a_field_is_an_error() {
    assert!(
        coin_from_gettxout(&json!({"confirmations": 1, "scriptPubKey": {"hex": "51"}})).is_err()
    );
    assert!(coin_from_gettxout(&json!({"confirmations": 1, "value": 1.0})).is_err());
    assert!(coin_from_gettxout(&json!({"value": 1.0, "scriptPubKey": {"hex": "51"}})).is_err());
    assert!(
        coin_from_gettxout(
            &json!({"confirmations": 1, "value": -1.0, "scriptPubKey": {"hex": "51"}})
        )
        .is_err()
    );
}

fn hash(byte: u8) -> BlockHash {
    BlockHash::from_str(&format!("{byte:02x}").repeat(32)).unwrap()
}

#[test]
fn getblock_gives_the_txids_previous_block_height_and_whether_it_is_active() {
    let txid = "03".repeat(32);
    let answer = json!({
        "tx": [txid],
        "previousblockhash": "01".repeat(32),
        "height": 103,
        "confirmations": 1,
        "mediantime": 1_810_382_400,
    });
    let block = chain_block_from_answer(hash(2), &answer, true).unwrap();
    assert_eq!(block.txids, vec![Txid::from_str(&txid).unwrap()]);
    assert_eq!(block.previous, Some(hash(1)));
    assert_eq!(block.height, 103);
    assert!(block.active);
    assert_eq!(block.median_time_past, Some(1_810_382_400));
    // BCHN 29.2.0 gives no ticks.
    assert_eq!(block.ticks, None);
}

#[test]
fn a_node_with_one_minute_blocks_gives_the_block_ticks() {
    // BCHN with CHIP-2025-03 and Knuth; Knuth gives no median time past.
    let answer = json!({
        "previousblockhash": "01".repeat(32),
        "height": 332_451,
        "confirmations": 1,
        "ticks": 199_470_060,
    });
    let block = chain_block_from_answer(hash(2), &answer, false).unwrap();
    assert_eq!(block.ticks, Some(199_470_060));
    assert_eq!(block.median_time_past, None);
}

#[test]
fn a_header_has_no_txids_and_needs_none() {
    let answer = json!({
        "previousblockhash": "01".repeat(32),
        "height": 7,
        "confirmations": 1,
    });
    assert!(
        chain_block_from_answer(hash(2), &answer, false)
            .unwrap()
            .txids
            .is_empty()
    );
    assert!(chain_block_from_answer(hash(2), &answer, true).is_err());
}

#[test]
fn a_block_off_the_active_chain_has_confirmations_minus_one() {
    for (confirmations, active) in [(-1, false), (0, true), (1, true)] {
        let answer = json!({
            "tx": [],
            "previousblockhash": "01".repeat(32),
            "height": 7,
            "confirmations": confirmations,
        });
        assert_eq!(
            chain_block_from_answer(hash(2), &answer, true)
                .unwrap()
                .active,
            active,
            "{confirmations}"
        );
    }
}

#[test]
fn the_genesis_block_has_no_previous_block() {
    let answer = json!({"tx": [], "height": 0, "confirmations": 9});
    assert_eq!(
        chain_block_from_answer(hash(2), &answer, true)
            .unwrap()
            .previous,
        None
    );
}

#[test]
fn getblock_without_a_field_or_with_a_bad_one_is_an_error() {
    let good = json!({
        "tx": [],
        "previousblockhash": "01".repeat(32),
        "height": 7,
        "confirmations": 1,
    });
    for field in ["tx", "height", "confirmations"] {
        let mut answer = good.clone();
        answer.as_object_mut().unwrap().remove(field);
        assert!(
            chain_block_from_answer(hash(2), &answer, true).is_err(),
            "{field}"
        );
    }
    let mut answer = good.clone();
    answer["previousblockhash"] = json!("zz");
    assert!(chain_block_from_answer(hash(2), &answer, true).is_err());
    let mut answer = good.clone();
    answer["tx"] = json!(["zz"]);
    assert!(chain_block_from_answer(hash(2), &answer, true).is_err());
    for field in ["ticks", "mediantime"] {
        let mut answer = good.clone();
        answer[field] = json!("soon");
        assert!(
            chain_block_from_answer(hash(2), &answer, true).is_err(),
            "{field}"
        );
    }
}

#[test]
fn getblock_at_verbosity_zero_gives_the_block_transactions() {
    use crate::out_of_band::proposal::proposal_block;
    use crate::out_of_band::test_support::{coin, template, tx};
    use bitcoin::hashes::Hash;
    let payload = tx(&[coin(1, 0)], &[1_000]);
    let block = proposal_block(&template(&[]), vec![payload.clone()], 1_000).unwrap();
    let hash = block.block_hash();
    let answer = json!(hex::encode(bitcoin::consensus::serialize(&block)));
    let transactions = transactions_from_raw_block(hash, &answer).unwrap();
    assert_eq!(transactions.len(), 2);
    assert!(transactions[0].is_coinbase());
    assert_eq!(transactions[1], payload);

    // Another block's bytes, bytes that are no block, and no bytes.
    assert!(transactions_from_raw_block(BlockHash::all_zeros(), &answer).is_err());
    assert!(transactions_from_raw_block(hash, &json!("00")).is_err());
    assert!(transactions_from_raw_block(hash, &json!("zz")).is_err());
    assert!(transactions_from_raw_block(hash, &json!({"hex": "00"})).is_err());
}
