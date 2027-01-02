// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! `STR0_255` holds printable ASCII only: bytes `0x20` to `0x7E`.
//!
//! Core Stratum V2 treats any other byte as a protocol error (sv2-spec
//! PR #252), and so does CHIP-2026-12 for every `STR0_255` it defines. A
//! node checks each `STR0_255` it receives with [`check_printable`] and
//! closes the connection on a violation, and writes only printable ASCII in
//! the ones it sends. The value of the `0x0002` TLV (`user_identity`)
//! follows the same rule.

/// Whether every byte of `bytes` is printable ASCII (`0x20` to `0x7E`).
pub(crate) fn is_printable(bytes: &[u8]) -> bool {
    bytes.iter().all(|byte| (0x20..=0x7e).contains(byte))
}

/// `Ok` when `bytes`, the `STR0_255` field `field`, is printable ASCII; an
/// error that closes the connection otherwise.
pub(crate) fn check_printable(field: &str, bytes: &[u8]) -> Result<(), String> {
    if is_printable(bytes) {
        return Ok(());
    }
    Err(format!(
        "{field} holds a byte outside printable ASCII (0x20 to 0x7E)"
    ))
}

/// `text` with every byte outside printable ASCII replaced by `?`, for a
/// `STR0_255` this node sends from text it did not choose, and for a text it
/// shows that another program wrote.
pub(crate) fn printable_lossy(text: impl AsRef<[u8]>) -> String {
    text.as_ref()
        .iter()
        .map(|&byte| {
            if is_printable(&[byte]) {
                char::from(byte)
            } else {
                '?'
            }
        })
        .collect()
}

#[cfg(test)]
mod tests;
