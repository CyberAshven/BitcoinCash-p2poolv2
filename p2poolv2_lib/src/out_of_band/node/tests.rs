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
