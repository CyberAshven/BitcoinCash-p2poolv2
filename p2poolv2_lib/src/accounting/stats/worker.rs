// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Worker statistics management for P2Pool accounting
//!
//! This module provides functionality for tracking and managing worker statistics
//! in the P2Pool mining ecosystem. It handles:
//!
//! - Worker identification through unique IDs derived from usernames and worker names
//! - Hash rate tracking across multiple time windows
//! - Share submission statistics including valid and stale shares
//!
//! Worker records serve as the basis for tracking individual miner performance
//! and calculating rewards distribution using the accounting modules.

use serde::{Deserialize, Serialize};

/// Workers inactive for longer than this are removed from stats.
pub const WORKER_EXPIRY_SECS: u64 = 6 * 60 * 60;

/// A connection that still hands in hashes of an old job although the chain
/// moved on.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct OnOldJobs {
    /// When the first job on a new parent went out that it did not take up,
    /// in seconds since the epoch.
    pub since: u64,
    /// Bytes of the newest job's coinbase, `None` when the miner cannot get a
    /// shorter one with `max-coinbase=`.
    pub coinbase_size: Option<u64>,
}

/// Worker record, captures username, id, and hashrate stats
#[derive(Default, Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Worker {
    /// Timestamp of the last share submitted by the worker, time since epoch in ms
    pub last_share_at: u64,
    /// Valid share submissions
    pub shares_valid_total: u64,
    /// Active state
    pub active: bool,
    /// Best share in this instance of the server
    pub best_share: u64,
    /// Best ever share, loaded from disk on startup
    pub best_share_ever: u64,
    /// One entry for each connection of the worker that goes on with an old
    /// job: devices may share a worker name. Not saved, as no connection
    /// outlives the node.
    #[serde(skip)]
    pub on_old_jobs: Vec<OnOldJobs>,
}

impl Worker {
    /// Create a new worker record for a new signing up worker.
    pub fn new() -> Self {
        Self::default()
    }

    /// The connection of this worker that has been on an old job the longest,
    /// `None` when none is.
    pub fn longest_on_old_jobs(&self) -> Option<OnOldJobs> {
        self.on_old_jobs
            .iter()
            .min_by_key(|on_old_jobs| on_old_jobs.since)
            .copied()
    }

    /// Returns true if worker should be removed from stats.
    /// A worker is removed if it never submitted a share, or if its last share
    /// was more than 6 hours ago regardless of connection state.
    pub fn should_remove(&self, current_time: u64) -> bool {
        if self.last_share_at == 0 {
            return true;
        }
        current_time.saturating_sub(self.last_share_at) > WORKER_EXPIRY_SECS
    }

    /// Record a share submission for the worker, updating stats accordingly.
    pub fn record_share(&mut self, difficulty: u64, truediff: u64, unix_timestamp: u64) {
        self.last_share_at = unix_timestamp;
        self.shares_valid_total += difficulty;

        self.best_share = self.best_share.max(truediff);
        self.best_share_ever = self.best_share_ever.max(truediff);

        self.active = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_worker_creation() {
        let worker = Worker::default();

        // Verify default values
        assert_eq!(worker.last_share_at, 0);
        assert_eq!(worker.shares_valid_total, 0);
    }

    #[test]
    fn test_record_share_updates_stats() {
        let mut worker = Worker::default();
        let timestamp = 1_650_000_000_000;
        let difficulty = 1000;

        // Initial state
        assert_eq!(worker.last_share_at, 0);
        assert_eq!(worker.shares_valid_total, 0);
        assert_eq!(worker.best_share, 0);
        assert_eq!(worker.best_share_ever, 0);
        assert!(!worker.active);

        // First share
        worker.record_share(difficulty, 1100, timestamp);

        assert_eq!(worker.last_share_at, timestamp);
        assert_eq!(worker.shares_valid_total, 1000);
        assert_eq!(worker.best_share, 1100);
        assert_eq!(worker.best_share_ever, 1100);
        assert!(worker.active);

        // New best share
        worker.record_share(2000, 2200, timestamp + 1000);
        assert_eq!(worker.last_share_at, timestamp + 1000);
        assert_eq!(worker.shares_valid_total, 3000);
        assert_eq!(worker.best_share, 2200);
        assert_eq!(worker.best_share_ever, 2200);

        // Submit a lower difficulty share, best_share and best_share_ever should not change
        worker.record_share(500, 550, timestamp + 2000);
        assert_eq!(worker.last_share_at, timestamp + 2000);
        assert_eq!(worker.shares_valid_total, 3500);
        assert_eq!(worker.best_share, 2200);
        assert_eq!(worker.best_share_ever, 2200);
    }

    #[test]
    fn test_should_remove() {
        let base_time = 1_000_000u64;

        // Worker that never submitted a share should be removed
        let fresh_worker = Worker::default();
        assert!(fresh_worker.should_remove(base_time));

        // Worker with recent share should not be removed
        let mut recent_worker = Worker::default();
        recent_worker.record_share(1000, 1100, base_time);
        assert!(!recent_worker.should_remove(base_time + WORKER_EXPIRY_SECS - 1));

        // Worker past grace period should be removed even if still active
        assert!(recent_worker.should_remove(base_time + WORKER_EXPIRY_SECS + 1));

        // Inactive worker within grace period should not be removed
        let mut recent_inactive = Worker::default();
        recent_inactive.record_share(1000, 1100, base_time);
        recent_inactive.active = false;
        assert!(!recent_inactive.should_remove(base_time + WORKER_EXPIRY_SECS - 1));

        // Inactive worker past grace period should be removed
        assert!(recent_inactive.should_remove(base_time + WORKER_EXPIRY_SECS + 1));
    }
}
