// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Notices a miner that goes on with an old job.
//!
//! A device that cannot read a job often gives no error: it keeps hashing
//! the last one it understood. The node still takes that work for a while,
//! so nothing looks wrong, but shares on a parent the chain has left earn
//! little or nothing. [`JobAnswers`] watches which of a channel's jobs its
//! submissions belong to and says when the miner has not followed the chain
//! to a new parent for [`BEHIND_AFTER`].
//!
//! A job that only brings new transactions is no such move. A miner may
//! stay on the job before it: a Job Declaration client does, and so does a
//! translator that spares its device the change.

use crate::accounting::stats::worker::OnOldJobs;
use crate::stratum::work::tracker::JobDetails;
use bitcoin::BlockHash;
use std::collections::VecDeque;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::time::Instant;

/// How long a miner may hand in hashes of a job on an old parent after one
/// on a new parent went out. A device changes jobs within seconds, and the
/// share chain is some twelve shares further by then.
pub(super) const BEHIND_AFTER: Duration = Duration::from_secs(120);

/// Moves a channel remembers while its miner answers none of them. The
/// first is the one that counts, so later ones past this are not kept.
const MAX_MOVES: usize = 32;

/// What a job builds on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct JobParents {
    /// The Bitcoin Cash block before the job's, as the template spells it.
    block: String,
    /// The share before the job's, `None` for a pool without a share chain.
    share: Option<BlockHash>,
}

impl JobParents {
    pub(super) fn of(job: &JobDetails) -> Self {
        Self {
            block: job.blocktemplate.previousblockhash.clone(),
            share: job
                .share_commitment
                .as_ref()
                .map(|commitment| commitment.prev_share_blockhash),
        }
    }
}

/// What a submission says about its channel.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum JobAnswer {
    /// The miner has been on an old job for [`BEHIND_AFTER`]. Said once.
    Behind(OnOldJobs),
    /// It answers newer jobs again.
    CaughtUp,
}

/// Which of a channel's jobs its miner answers.
#[derive(Debug, Default)]
pub(super) struct JobAnswers {
    /// What the newest job builds on.
    parents: Option<JobParents>,
    /// The first job on each new parent the miner has not answered yet, and
    /// when it went out. Oldest first.
    moves: VecDeque<(u32, Instant)>,
    /// Bytes of the newest job's coinbase, `None` when the miner is not
    /// shown it.
    coinbase_size: Option<u64>,
    behind: bool,
}

impl JobAnswers {
    /// Job `job_id` went out.
    pub(super) fn given(&mut self, job_id: u32, parents: JobParents, coinbase_size: Option<u64>) {
        self.coinbase_size = coinbase_size;
        if self.parents.as_ref() == Some(&parents) {
            return;
        }
        self.parents = Some(parents);
        if self.moves.len() < MAX_MOVES {
            self.moves.push_back((job_id, Instant::now()));
        }
    }

    /// The miner handed in a hash of `job_id`, a job the channel gave out.
    pub(super) fn answered(&mut self, job_id: u32) -> Option<JobAnswer> {
        let mut followed = false;
        while self
            .moves
            .front()
            .is_some_and(|(first, _)| !is_before(job_id, *first))
        {
            self.moves.pop_front();
            followed = true;
        }
        if followed {
            return std::mem::take(&mut self.behind).then_some(JobAnswer::CaughtUp);
        }
        let waited = self.moves.front()?.1.elapsed();
        if self.behind || waited < BEHIND_AFTER {
            return None;
        }
        self.behind = true;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        Some(JobAnswer::Behind(OnOldJobs {
            since: now.saturating_sub(waited).as_secs(),
            coinbase_size: self.coinbase_size,
        }))
    }
}

/// Whether job `job_id` went out before job `other`. A channel's ids count
/// up and wrap.
fn is_before(job_id: u32, other: u32) -> bool {
    job_id != other && other.wrapping_sub(job_id) <= u32::MAX / 2
}

#[cfg(test)]
mod tests;
