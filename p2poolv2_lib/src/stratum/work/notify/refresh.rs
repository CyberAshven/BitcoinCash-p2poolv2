// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! When a job that only brings new transactions goes out.
//!
//! A new job is not free for every device. An Avalon Nano 3 hands in nothing
//! for a full second after each one. The share chain gives miners a new job
//! every ten seconds or so, and each carries the newest template, so a job
//! that brings nothing else than transactions costs such a device more than
//! the fees in it are worth. [`Refresh`] lets it wait.
//!
//! What came to the share chain since the last job, a late uncle or a weak
//! share, waits with it: every job takes the newest, and the next share brings
//! one. Both have more time than that, an uncle 3 shares and a weak share 48.

use std::future::pending;
use tokio::time::{Duration, Instant, sleep_until};

/// The longest a job goes without the newest transactions.
pub(super) const REFRESH_INTERVAL: Duration = Duration::from_secs(60);

/// A template worth this part more than the job at hand does not wait: one
/// hundredth.
const WORTH_A_JOB: u64 = 100;

/// The work the miners have, and whether a newer template waits for its
/// turn.
#[derive(Debug, Default)]
pub(super) struct Refresh {
    given: Option<Given>,
    waiting: bool,
}

#[derive(Debug)]
struct Given {
    at: Instant,
    /// What the block pays, in satoshis.
    value: u64,
}

impl Refresh {
    /// Jobs of a block that pays `value` went out.
    pub(super) fn given(&mut self, value: u64) {
        self.given = Some(Given {
            at: Instant::now(),
            value,
        });
        self.waiting = false;
    }

    /// The miners' work was withdrawn, and nothing waits any more.
    pub(super) fn withdrawn(&mut self) {
        *self = Self::default();
    }

    /// Whether a template that brings only new transactions, for a block
    /// that pays `value`, waits. [`Self::due`] then says when it goes out.
    pub(super) fn holds(&mut self, value: u64) -> bool {
        self.waiting = self.given.as_ref().is_some_and(|given| {
            given.at.elapsed() < REFRESH_INTERVAL
                && value.saturating_sub(given.value) < given.value / WORTH_A_JOB
        });
        self.waiting
    }

    /// Returns when the template that waits is to go out, and never while
    /// none does.
    pub(super) async fn due(&self) {
        match &self.given {
            Some(given) if self.waiting => sleep_until(given.at + REFRESH_INTERVAL).await,
            _ => pending().await,
        }
    }
}

#[cfg(test)]
mod tests;
