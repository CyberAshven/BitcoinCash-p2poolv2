// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::{SERVED_COINBASE_LIMITS, parse_miner_coinbase_limit, resolve_miner_coinbase_limit};
use crate::config::{Chain, PoolMode};
use crate::shares::coinbase_limit::CoinbaseLimit;

/// The limit in bytes that `options` ask for.
fn served(options: &str) -> Result<Option<usize>, String> {
    parse_miner_coinbase_limit(Some(options)).map(|limit| limit.and_then(CoinbaseLimit::bytes))
}

#[test]
fn no_options_ask_for_no_limit() {
    assert_eq!(parse_miner_coinbase_limit(None), Ok(None));
}

#[test]
fn options_without_a_limit_ask_for_none() {
    assert_eq!(served("d=1000,p2p=tp2pool:qq,donation=1"), Ok(None));
}

#[test]
fn every_served_limit_is_one_a_header_can_carry() {
    for bytes in SERVED_COINBASE_LIMITS {
        assert_eq!(
            CoinbaseLimit::at_most(bytes).and_then(CoinbaseLimit::bytes),
            Some(bytes)
        );
    }
}

#[test]
fn a_miner_gets_a_served_limit_it_names() {
    assert_eq!(served("max-coinbase=6000"), Ok(Some(6_000)));
}

#[test]
fn a_miner_one_byte_short_of_a_served_limit_gets_the_one_below() {
    assert_eq!(served("max-coinbase=5999"), Ok(Some(2_000)));
}

#[test]
fn each_served_limit_starts_at_its_own_number() {
    for (index, bytes) in SERVED_COINBASE_LIMITS.into_iter().enumerate().skip(1) {
        assert_eq!(served(&format!("max-coinbase={bytes}")), Ok(Some(bytes)));
        assert_eq!(
            served(&format!("max-coinbase={}", bytes - 1)),
            Ok(Some(SERVED_COINBASE_LIMITS[index - 1]))
        );
    }
}

#[test]
fn an_avalon_nano_3_gets_six_thousand_bytes() {
    assert_eq!(served("max-coinbase=6144"), Ok(Some(6_000)));
}

#[test]
fn the_smallest_served_limit_is_accepted() {
    assert_eq!(served("max-coinbase=500"), Ok(Some(500)));
}

#[test]
fn a_limit_below_the_smallest_served_is_refused() {
    let error = served("max-coinbase=499").unwrap_err();

    assert!(error.contains("at least 500"), "{error}");
}

#[test]
fn a_miner_one_byte_short_of_every_coinbase_gets_the_largest_served() {
    assert_eq!(served("max-coinbase=999999"), Ok(Some(64_000)));
}

#[test]
fn a_miner_that_reads_every_coinbase_asks_for_no_limit() {
    assert_eq!(served("max-coinbase=1000000"), Ok(None));
}

#[test]
fn a_limit_past_64_bits_is_refused() {
    let error = served("max-coinbase=99999999999999999999999").unwrap_err();

    assert!(error.contains("whole number of bytes"), "{error}");
}

#[test]
fn an_empty_limit_is_refused() {
    let error = served("max-coinbase=").unwrap_err();

    assert!(error.contains("max-coinbase="), "{error}");
}

#[test]
fn a_limit_with_a_unit_is_refused() {
    let error = served("max-coinbase=6kB").unwrap_err();

    assert!(error.contains("whole number of bytes"), "{error}");
}

#[test]
fn a_signed_limit_is_refused() {
    let error = served("max-coinbase=+6000").unwrap_err();

    assert!(error.contains("whole number of bytes"), "{error}");
}

#[test]
fn the_key_is_case_insensitive() {
    assert_eq!(served("MAX-COINBASE=2250"), Ok(Some(2_000)));
}

#[test]
fn the_same_limit_twice_is_accepted() {
    assert_eq!(served("max-coinbase=750,max-coinbase=750"), Ok(Some(750)));
}

#[test]
fn two_different_limits_are_refused() {
    let error = served("max-coinbase=750,max-coinbase=6000").unwrap_err();

    assert!(error.contains("given twice"), "{error}");
}

#[test]
fn a_bitcoin_cash_p2pool_node_keeps_a_limit() {
    assert_eq!(
        resolve_miner_coinbase_limit(
            Some("max-coinbase=6144"),
            Chain::BitcoinCash,
            PoolMode::P2poolv2
        ),
        Ok(CoinbaseLimit::at_most(6_000))
    );
}

#[test]
fn a_bitcoin_node_refuses_a_limit() {
    let error = resolve_miner_coinbase_limit(
        Some("max-coinbase=6144"),
        Chain::Bitcoin,
        PoolMode::P2poolv2,
    )
    .unwrap_err();

    assert!(error.contains("Bitcoin Cash P2Pool node"), "{error}");
}

#[test]
fn a_hydrapool_node_refuses_a_limit() {
    let error = resolve_miner_coinbase_limit(
        Some("max-coinbase=6144"),
        Chain::BitcoinCash,
        PoolMode::Hydrapool,
    )
    .unwrap_err();

    assert!(error.contains("Bitcoin Cash P2Pool node"), "{error}");
}

#[test]
fn a_bitcoin_node_refuses_even_a_limit_no_coinbase_reaches() {
    assert!(
        resolve_miner_coinbase_limit(
            Some("max-coinbase=1000000"),
            Chain::Bitcoin,
            PoolMode::P2poolv2
        )
        .is_err()
    );
}

#[test]
fn a_bitcoin_node_without_a_limit_is_fine() {
    assert_eq!(
        resolve_miner_coinbase_limit(Some("d=1000"), Chain::Bitcoin, PoolMode::P2poolv2),
        Ok(None)
    );
}
