// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What the HTTP tests cannot show. A test chain has room for a second page
//! of shares only without the `sim` feature, where a share expires 183 shares
//! after its height.

use super::*;
use crate::api::dashboard::pages::give_shares::tests::share_output;
use bitcoin::{TxIn, TxOut, absolute, transaction};

/// This many shares, the newest mined at height 1,000.
fn newest_first(count: usize) -> Vec<ShareOutput> {
    (0..count as u32)
        .map(|index| share_output(1_000 - index))
        .collect()
}

#[test]
fn the_next_page_starts_at_the_first_share_that_does_not_fit() {
    let (shares, older) = first_page(newest_first(SHARES_A_PAGE + 1));
    assert_eq!(shares.len(), SHARES_A_PAGE);
    assert_eq!(shares[SHARES_A_PAGE - 1].height, 901);
    assert_eq!(older, Some(900));
}

#[test]
fn a_page_that_is_just_full_is_the_last() {
    let (shares, older) = first_page(newest_first(SHARES_A_PAGE));
    assert_eq!(shares.len(), SHARES_A_PAGE);
    assert_eq!(older, None);
}

/// A share that was received sits on an output of a later share. The list goes
/// by the height of the share that the payout is for.
#[test]
fn the_next_page_goes_on_by_the_share_and_not_by_its_output() {
    let received = newest_first(SHARES_A_PAGE + 1)
        .into_iter()
        .map(|output| ShareOutput {
            height: 2_000,
            coinbase_root_height: Some(1),
            ..output
        })
        .collect();
    let (_, older) = first_page(received);
    assert_eq!(older, Some(900));
}

/// Most share transactions are signed as transactions, a sale for example.
#[test]
fn only_a_signed_line_says_whose_the_shares_are_now() {
    let signed_as_a_transaction = Transaction {
        version: transaction::Version::TWO,
        lock_time: absolute::LockTime::ZERO,
        input: vec![TxIn::default()],
        output: vec![TxOut {
            value: Amount::from_sat(100_000_000),
            script_pubkey: ShareOwner::CashP2pkh([0x22; 20]).script_pubkey(),
        }],
    };
    assert_eq!(moved_by(&signed_as_a_transaction), None);
}
