// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::MAX_PENDING_BLOCKS;
use crate::node::request_response_handler::block_fetcher::PARKED_RETRY_INTERVAL;
use crate::shares::weak::WEAK_CAP;
use bitcoin::BlockHash;
use std::collections::HashMap;
use std::time::Instant;

/// Places for shares: as many as the pending buffer holds, so every share
/// waiting there can be one this node asked for.
pub(super) const MAX_NEEDED_SHARES: usize = MAX_PENDING_BLOCKS;

const _: () = assert!(
    MAX_NEEDED_SHARES >= WEAK_CAP,
    "the weak shares of one share name more parents than there are places"
);

/// The shares this node asked its peers for by hash, because a stored share
/// needs them, each with the time it last did.
///
/// Holds `MAX_NEEDED_SHARES` places, one for each share.
#[derive(Default)]
pub(super) struct NeededShares {
    recorded_at: HashMap<BlockHash, Instant>,
}

impl NeededShares {
    /// Whether the share has a place.
    pub(super) fn contains(&self, block_hash: &BlockHash) -> bool {
        self.recorded_at.contains_key(block_hash)
    }

    /// Whether the share may be asked for again at `now`: unless the place it
    /// would take was recorded less than `PARKED_RETRY_INTERVAL` ago, its own,
    /// or with no place left that of the share recorded longest ago.
    pub(super) fn is_due(&self, block_hash: &BlockHash, now: Instant) -> bool {
        let place_recorded_at = match self.recorded_at.get(block_hash) {
            Some(recorded_at) => Some(*recorded_at),
            None if self.recorded_at.len() < MAX_NEEDED_SHARES => None,
            None => self.recorded_at.values().min().copied(),
        };
        place_recorded_at.is_none_or(|recorded_at| {
            now.saturating_duration_since(recorded_at) >= PARKED_RETRY_INTERVAL
        })
    }

    /// Record that the share is asked for at `now`. With no place left it takes
    /// that of the share recorded longest ago.
    pub(super) fn record(&mut self, block_hash: BlockHash, now: Instant) {
        if !self.contains(&block_hash)
            && self.recorded_at.len() >= MAX_NEEDED_SHARES
            && let Some(oldest) = self.recorded_longest_ago()
        {
            self.recorded_at.remove(&oldest);
        }
        self.recorded_at.insert(block_hash, now);
    }

    /// Record that the share is asked for at `now` if it is due (`is_due`), and
    /// return whether it was.
    ///
    /// So whatever peers send, a share is recorded here once an interval at
    /// most, and all shares together `MAX_NEEDED_SHARES` times.
    pub(super) fn record_if_due(&mut self, block_hash: BlockHash, now: Instant) -> bool {
        let is_due = self.is_due(&block_hash, now);
        if is_due {
            self.record(block_hash, now);
        }
        is_due
    }

    /// The share recorded longest ago.
    fn recorded_longest_ago(&self) -> Option<BlockHash> {
        self.recorded_at
            .iter()
            .min_by_key(|(_, recorded_at)| **recorded_at)
            .map(|(block_hash, _)| *block_hash)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitcoin::hashes::Hash;
    use std::time::Duration;

    #[test]
    fn test_a_share_never_recorded_is_due() {
        let mut needed_shares = NeededShares::default();
        let block_hash = BlockHash::from_byte_array([1; 32]);

        assert!(needed_shares.is_due(&block_hash, Instant::now()));
        assert!(!needed_shares.contains(&block_hash));
        assert!(needed_shares.record_if_due(block_hash, Instant::now()));
        assert!(needed_shares.contains(&block_hash));
    }

    #[test]
    fn test_a_share_is_due_again_at_the_retry_interval_and_not_before() {
        let mut needed_shares = NeededShares::default();
        let block_hash = BlockHash::from_byte_array([1; 32]);
        let start = Instant::now();
        needed_shares.record(block_hash, start);

        assert!(!needed_shares.record_if_due(block_hash, start));
        let last_early = start + PARKED_RETRY_INTERVAL - Duration::from_nanos(1);
        assert!(!needed_shares.record_if_due(block_hash, last_early));
        let first_due = start + PARKED_RETRY_INTERVAL;
        assert!(needed_shares.record_if_due(block_hash, first_due));
        assert!(!needed_shares.record_if_due(block_hash, first_due));
    }

    /// Once every place is taken, a new share waits for the one recorded
    /// longest ago to be due, and takes its place.
    #[test]
    fn test_with_no_place_left_a_new_share_is_due_when_the_oldest_is() {
        let mut needed_shares = NeededShares::default();
        let start = Instant::now();
        let oldest = BlockHash::from_byte_array([1; 32]);
        let first_new = BlockHash::from_byte_array([2; 32]);
        let second_new = BlockHash::from_byte_array([3; 32]);
        needed_shares.record(oldest, start);
        let a_second_later = start + Duration::from_secs(1);
        (1..MAX_NEEDED_SHARES).for_each(|number| {
            needed_shares.record(BlockHash::hash(&number.to_le_bytes()), a_second_later);
        });

        let last_early = start + PARKED_RETRY_INTERVAL - Duration::from_nanos(1);
        assert!(!needed_shares.record_if_due(first_new, last_early));
        assert!(!needed_shares.contains(&first_new));
        assert!(needed_shares.contains(&oldest));

        let first_due = start + PARKED_RETRY_INTERVAL;
        assert!(needed_shares.record_if_due(first_new, first_due));
        assert!(needed_shares.contains(&first_new));
        assert!(!needed_shares.contains(&oldest));
        assert!(!needed_shares.record_if_due(second_new, first_due));
    }

    /// `record` finds room at once, however recent the share it forgets.
    /// Recording a share again renews it and takes no second place.
    #[test]
    fn test_with_no_place_left_recording_forgets_the_share_recorded_longest_ago() {
        let mut needed_shares = NeededShares::default();
        let start = Instant::now();
        let renewed = BlockHash::from_byte_array([1; 32]);
        let oldest = BlockHash::from_byte_array([2; 32]);
        let new = BlockHash::from_byte_array([3; 32]);
        needed_shares.record(renewed, start);
        needed_shares.record(oldest, start + Duration::from_secs(1));
        (2..MAX_NEEDED_SHARES).for_each(|number| {
            needed_shares.record(
                BlockHash::hash(&number.to_le_bytes()),
                start + Duration::from_secs(2),
            );
        });
        needed_shares.record(renewed, start + Duration::from_secs(3));
        assert!(needed_shares.contains(&oldest));

        needed_shares.record(new, start + Duration::from_secs(3));

        assert!(needed_shares.contains(&new));
        assert!(needed_shares.contains(&renewed));
        assert!(!needed_shares.contains(&oldest));
    }
}
