// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;

/// `BCH-04`: bytes `0x20` and `0x7E` are taken; `0x1F` and `0x7F`, one past
/// each end, are a protocol error.
#[test]
fn printable_ascii_is_taken_at_both_ends_and_refused_one_past_each() {
    assert!(check_printable("field", &[0x20]).is_ok());
    assert!(check_printable("field", &[0x7e]).is_ok());
    assert!(check_printable("field", b"stale-template-id").is_ok());
    assert!(check_printable("field", &[]).is_ok());
    assert!(check_printable("field", &[0x1f]).is_err());
    assert!(check_printable("field", &[0x7f]).is_err());
    assert!(check_printable("field", "caf\u{e9}".as_bytes()).is_err());
    assert!(check_printable("field", b"a\0b").is_err());
}

#[test]
fn text_this_node_sends_is_made_printable() {
    assert_eq!(printable_lossy("/Knuth:1.9.0/"), "/Knuth:1.9.0/");
    assert_eq!(printable_lossy("caf\u{e9}\n"), "caf???");
}
