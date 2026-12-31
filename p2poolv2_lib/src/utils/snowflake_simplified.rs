// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static SEQ: AtomicU32 = AtomicU32::new(0);

const CUSTOM_EPOCH: u64 = 1735689600000; // 2025-01-01 in ms

/// A simplified snowflake inspired ID generator where we drop the
/// machine and node id as we always run on a single machine/process.
///
/// We retain the benefits of sorted ids and avoid any conflicts in
/// the same millisecond by using the atomic u32 sequence.
///
/// Generates an 8 byte id, with ms timestamp and ~4M sequence per ms
/// Depends on global atomic, so if we use it in a lot of places, we
/// can stripe it into key type
pub fn get_next_id() -> u64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;

    // increment sequence, wrap every ~4M
    let seq = SEQ.fetch_add(1, Ordering::SeqCst) & ((1 << 22) - 1);

    id_at(now, seq)
}

/// 42 bits for the timestamp, 22 bits for the sequence.
///
/// A clock before 2025, as on a board without a battery until it has the
/// time from the network, wraps around to the highest ids. They are still
/// different from each other, and a miner can log in.
fn id_at(now: u64, seq: u32) -> u64 {
    (now.wrapping_sub(CUSTOM_EPOCH) << 22) | u64::from(seq)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_next_id() {
        let id1 = get_next_id();
        let id2 = get_next_id();

        // IDs should be different
        assert_ne!(id1, id2);

        // IDs should be increasing (since sequence increments)
        assert!(id2 > id1);

        // IDs should be non-zero
        assert!(id1 > 0);
        assert!(id2 > 0);
    }

    #[test]
    fn ids_go_on_with_a_clock_before_2025() {
        assert_eq!(id_at(CUSTOM_EPOCH + 1, 7), (1 << 22) | 7);
        assert_eq!(id_at(CUSTOM_EPOCH, 7), 7);
        assert_eq!(id_at(CUSTOM_EPOCH - 1, 7), (u64::MAX << 22) | 7);
        assert_eq!(id_at(0, 7), (CUSTOM_EPOCH.wrapping_neg() << 22) | 7);
    }
}
