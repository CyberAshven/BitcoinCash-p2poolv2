// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;
use crate::accounting::payout::coinbase_budget::{
    P2PKH_OUTPUT_BYTES, PayoutSplit, direct_payee_count,
};
use crate::accounting::payout::payout_levels::{MAX_PAYOUT_LEVEL, MIN_PAYOUT_LEVEL};
use crate::config::Chain;
use crate::shares::share_version::{BCH_SHARE_VERSION, BCH_SHARE_VERSION_2, BCH_SHARE_VERSION_3};

/// Every limit in bytes, by code from 1 to 31.
const LIMITS: [usize; 31] = [
    500, 625, 750, 875, 1_000, 1_250, 1_500, 1_750, 2_000, 2_500, 3_000, 3_500, 4_000, 5_000,
    6_000, 7_000, 8_000, 10_000, 12_000, 14_000, 16_000, 20_000, 24_000, 28_000, 32_000, 40_000,
    48_000, 56_000, 64_000, 80_000, 96_000,
];

fn limit(code: u8) -> CoinbaseLimit {
    CoinbaseLimit::from_code(code).unwrap()
}

#[test]
fn each_code_is_its_limit_in_bytes() {
    for (index, bytes) in LIMITS.into_iter().enumerate() {
        assert_eq!(limit(index as u8 + 1).bytes(), Some(bytes));
    }
}

#[test]
fn code_zero_sets_no_limit() {
    assert_eq!(limit(0), CoinbaseLimit::NONE);
    assert_eq!(CoinbaseLimit::NONE.bytes(), None);
    assert_eq!(CoinbaseLimit::default(), CoinbaseLimit::NONE);
}

#[test]
fn a_code_above_thirty_one_is_no_limit_code() {
    assert!(CoinbaseLimit::from_code(31).is_some());
    assert_eq!(CoinbaseLimit::from_code(32), None);
    assert!(CoinbaseLimit::try_from(32).is_err());
}

#[test]
fn at_most_takes_the_largest_limit_that_is_not_longer() {
    for (index, bytes) in LIMITS.into_iter().enumerate() {
        let code = index as u8 + 1;
        assert_eq!(CoinbaseLimit::at_most(bytes), Some(limit(code)), "{bytes}");
        let below = (code > 1).then(|| limit(code - 1));
        assert_eq!(CoinbaseLimit::at_most(bytes - 1), below, "{}", bytes - 1);
    }
    assert_eq!(CoinbaseLimit::at_most(usize::MAX), Some(limit(31)));
}

#[test]
fn the_smallest_limit_is_code_one() {
    assert_eq!(limit(1).bytes(), Some(CoinbaseLimit::SMALLEST_BYTES));
}

#[test]
fn a_byte_without_a_limit_is_the_payout_level() {
    for level in MIN_PAYOUT_LEVEL..=MAX_PAYOUT_LEVEL {
        assert_eq!(payout_level_byte(level, CoinbaseLimit::NONE), level);
    }
}

#[test]
fn a_version_three_byte_reads_back_as_written() {
    for code in 0..=31 {
        for level in MIN_PAYOUT_LEVEL..=MAX_PAYOUT_LEVEL {
            let byte = payout_level_byte(level, limit(code));
            assert_eq!(
                read_payout_level_byte(byte, BCH_SHARE_VERSION_3).unwrap(),
                (level, limit(code)),
                "byte {byte:#04x}"
            );
        }
    }
}

#[test]
fn a_version_three_byte_needs_a_payout_level() {
    for code in 0..=31u8 {
        assert!(
            read_payout_level_byte(code << 3, BCH_SHARE_VERSION_3).is_err(),
            "code {code} at level 0"
        );
    }
}

#[test]
fn before_version_three_a_limit_does_not_read() {
    for version in [BCH_SHARE_VERSION, BCH_SHARE_VERSION_2] {
        //* Level 1 under limit code 1.
        let error = read_payout_level_byte(0b0000_1001, version).unwrap_err();
        assert!(
            error.to_string().contains("payout level above 7"),
            "{error}"
        );
        assert_eq!(
            read_payout_level_byte(MAX_PAYOUT_LEVEL, version).unwrap(),
            (MAX_PAYOUT_LEVEL, CoinbaseLimit::NONE)
        );
    }
}

/// The `bch_coinbase_limits` entry of `docs/porting/vectors/coinbase.json`.
fn porting_vector() -> serde_json::Value {
    let vectors: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../docs/porting/vectors/coinbase.json"
    ))
    .unwrap();
    vectors["bch_coinbase_limits"].clone()
}

fn vector_byte(case: &serde_json::Value) -> (u8, u32) {
    let byte = u8::from_str_radix(case["byte_hex"].as_str().unwrap(), 16).unwrap();
    (byte, case["share_version"].as_u64().unwrap() as u32)
}

#[test]
fn coinbase_limit_vector_bytes_by_code() {
    let by_code: Vec<Option<usize>> =
        serde_json::from_value(porting_vector()["limit_bytes_by_code"].clone()).unwrap();

    assert_eq!(by_code.len(), CoinbaseLimit::CODES);
    for (code, bytes) in by_code.into_iter().enumerate() {
        assert_eq!(limit(code as u8).bytes(), bytes, "code {code}");
    }
}

#[test]
fn coinbase_limit_vector_level_bytes() {
    for case in porting_vector()["level_bytes"].as_array().unwrap() {
        let (byte, share_version) = vector_byte(case);
        let level = case["payout_level"].as_u64().unwrap() as u8;
        let limit = limit(case["coinbase_limit"].as_u64().unwrap() as u8);

        assert_eq!(payout_level_byte(level, limit), byte, "{case}");
        assert_eq!(
            read_payout_level_byte(byte, share_version).unwrap(),
            (level, limit),
            "{case}"
        );
    }
}

#[test]
fn coinbase_limit_vector_refused_level_bytes() {
    for case in porting_vector()["refused_level_bytes"].as_array().unwrap() {
        let (byte, share_version) = vector_byte(case);

        assert!(
            read_payout_level_byte(byte, share_version).is_err(),
            "{case}"
        );
    }
}

#[test]
fn coinbase_limit_vector_splits() {
    for case in porting_vector()["splits"].as_array().unwrap() {
        let split =
            PayoutSplit::for_chain(Chain::BitcoinCash, case["token_share"].as_bool().unwrap())
                .within(limit(case["coinbase_limit"].as_u64().unwrap() as u8));
        let bytes = split.coinbase_limit().unwrap();
        let payees = case["p2pkh_payees"].as_u64().unwrap() as usize;

        assert_eq!(
            Some(bytes as u64),
            case["coinbase_limit_bytes"].as_u64(),
            "{case}"
        );
        assert_eq!(
            Some(direct_payee_count(&vec![P2PKH_OUTPUT_BYTES; payees], bytes) as u64),
            case["direct"].as_u64(),
            "{case}"
        );
    }
}
