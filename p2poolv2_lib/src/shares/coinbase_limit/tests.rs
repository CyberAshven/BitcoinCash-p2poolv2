// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;
use crate::accounting::payout::payout_levels::{MAX_PAYOUT_LEVEL, MIN_PAYOUT_LEVEL};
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
