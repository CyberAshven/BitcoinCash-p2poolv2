// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Longer jobs for single Stratum V2 channels whose miner pauses on every
//! new job (issue #461, way 3).
//!
//! A channel stays on one job for every share by default. When a minimum
//! difficulty Bitcoin Cash P2Pool channel shows a statistically clear deficit
//! of accepted shares in the first [`EARLY_WINDOW`] after each job, it claims
//! a slice of [`LongerJobsBudget`] and receives a new share-parent job only
//! every [`EVERY_SHARES`] share tips. A new Bitcoin Cash block, a job older
//! than [`MAX_JOB_AGE`], or a transaction refresh on the same share parent
//! always goes out at once.

use crate::accounting::stats::metrics::HASHES_PER_DIFFICULTY;
use bitcoin::BlockHash;
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::Instant;

/// Number of share-tip moves between jobs while a channel uses longer jobs.
pub(super) const EVERY_SHARES: u32 = 3;

/// Early window after a job is sent in which accepted shares are compared
/// against the job's steady rate.
pub(super) const EARLY_WINDOW: Duration = Duration::from_secs(2);

/// Shortest completed job duration included in the pause sample window.
pub(super) const MIN_JOB_DURATION: Duration = Duration::from_secs(3);

/// Longest completed job duration included in the pause sample window.
pub(super) const MAX_SAMPLE_DURATION: Duration = Duration::from_secs(120);

/// Oldest job a channel on longer jobs keeps before sending a fresh job.
pub(super) const MAX_JOB_AGE: Duration = Duration::from_secs(60);

/// Maximum number of completed jobs retained per channel.
pub(super) const MAX_WINDOW_JOBS: usize = 128;

/// Minimum expected early share count required before entering or leaving
/// longer jobs from the measured estimate.
pub(super) const MIN_EXPECTED_EARLY: f64 = 15.0;

/// Minimum estimated seconds lost per job required to enter longer jobs.
pub(super) const ENTER_LOST_SECS: f64 = 0.25;

/// Minimum z-score required to enter longer jobs.
pub(super) const ENTER_Z_SCORE: f64 = 2.5;

/// Estimated seconds lost per job below which an active channel exits.
pub(super) const EXIT_LOST_SECS: f64 = 0.12;

/// z-score below which an active channel exits.
pub(super) const EXIT_Z_SCORE: f64 = 1.0;

/// Maximum share of the pool's hashrate allowed on longer jobs at once.
pub(super) const MAX_LONGER_JOBS_HASHRATE_SHARE: f64 = 0.20;

/// Recent pool uncle rate above which no new channel may enter longer jobs.
pub(super) const ENTER_MAX_UNCLE_RATE: f64 = 0.22;

/// Recent pool uncle rate above which active channels leave longer jobs.
pub(super) const EXIT_MAX_UNCLE_RATE: f64 = 0.35;

/// Tracks how much of the pool's hashrate currently uses longer jobs.
#[derive(Debug, Default)]
pub(crate) struct LongerJobsBudget {
    next_claim_id: u64,
    claims: BTreeMap<u64, f64>,
}

impl LongerJobsBudget {
    /// Attempt to claim or update `channel_hashrate` against `pool_hashrate`
    /// and `recent_uncle_rate`.
    ///
    /// Returns the claim id when accepted. If `existing` is denied, it is
    /// removed from the budget so its share is freed at once.
    pub(super) fn try_claim(
        &mut self,
        existing: Option<u64>,
        channel_hashrate: f64,
        pool_hashrate: f64,
        recent_uncle_rate: Option<f64>,
    ) -> Option<u64> {
        let valid_rates = channel_hashrate.is_finite()
            && channel_hashrate > 0.0
            && pool_hashrate.is_finite()
            && pool_hashrate > 0.0;
        if !valid_rates {
            if let Some(claim_id) = existing {
                self.claims.remove(&claim_id);
            }
            return None;
        }
        if existing.is_none() && recent_uncle_rate.is_some_and(|rate| rate > ENTER_MAX_UNCLE_RATE) {
            return None;
        }
        if let Some(claim_id) = existing
            && recent_uncle_rate.is_some_and(|rate| rate > EXIT_MAX_UNCLE_RATE)
        {
            self.claims.remove(&claim_id);
            return None;
        }
        let other_hashrate: f64 = self
            .claims
            .iter()
            .filter(|(claim_id, _)| Some(**claim_id) != existing)
            .map(|(_, hashrate)| *hashrate)
            .sum();
        let total_hashrate = other_hashrate + channel_hashrate;
        let limit = pool_hashrate * MAX_LONGER_JOBS_HASHRATE_SHARE;
        if !total_hashrate.is_finite() || total_hashrate > limit {
            if let Some(claim_id) = existing {
                self.claims.remove(&claim_id);
            }
            return None;
        }
        let claim_id = match existing {
            Some(claim_id) => claim_id,
            None => {
                let claim_id = self.next_claim_id;
                self.next_claim_id = self.next_claim_id.wrapping_add(1);
                claim_id
            }
        };
        self.claims.insert(claim_id, channel_hashrate);
        Some(claim_id)
    }

    /// Release `claim_id` from the budget.
    pub(super) fn release(&mut self, claim_id: u64) {
        self.claims.remove(&claim_id);
    }

    /// Number of active claims currently held in the budget.
    #[cfg(test)]
    pub(super) fn active_claims(&self) -> usize {
        self.claims.len()
    }
}

/// RAII guard that releases a channel's budget claim when dropped.
#[derive(Debug)]
pub(super) struct LongerJobsClaim {
    claim_id: u64,
    budget: Arc<Mutex<LongerJobsBudget>>,
}

impl Drop for LongerJobsClaim {
    fn drop(&mut self) {
        let mut budget = self
            .budget
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        budget.release(self.claim_id);
    }
}

/// Identifies the Bitcoin Cash block and share parent of a template.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct TemplateMark {
    pub(super) bch_prev: BlockHash,
    pub(super) bch_bits: u32,
    pub(super) share_parent: BlockHash,
}

/// Stratified estimate of seconds lost at the start of each job.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct PauseEstimate {
    pub(super) lost_secs: f64,
    pub(super) z_score: f64,
    pub(super) expected_early: f64,
    pub(super) channel_hashrate: Option<f64>,
}

/// Whether a template update is sent now or held for this channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HoldDecision {
    Send,
    Hold,
}

/// State transition emitted once when a channel enters or leaves longer jobs.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum LongerJobsTransition {
    Entered {
        lost_secs: f64,
        z_score: f64,
        channel_hashrate: f64,
        pool_hashrate: f64,
    },
    Left(&'static str),
}

#[derive(Debug, Clone, Copy)]
struct OpenJob {
    started_at: Instant,
    early_shares: u32,
    steady_shares: u32,
    accepted_difficulty: u128,
}

#[derive(Debug, Clone, Copy)]
struct JobSample {
    duration_secs: f64,
    early_shares: u32,
    steady_shares: u32,
    accepted_difficulty: u128,
}

/// Per-channel pause detector and job-holding state.
#[derive(Debug)]
pub(super) struct ChannelLongerJobs {
    samples: VecDeque<JobSample>,
    current_job: Option<OpenJob>,
    last_sent: Option<(Instant, TemplateMark)>,
    last_seen_share_parent: Option<BlockHash>,
    skipped_shares: u32,
    claim: Option<LongerJobsClaim>,
}

impl ChannelLongerJobs {
    /// Create a fresh tracker with no history and no active budget claim.
    pub(super) fn new() -> Self {
        Self {
            samples: VecDeque::with_capacity(MAX_WINDOW_JOBS),
            current_job: None,
            last_sent: None,
            last_seen_share_parent: None,
            skipped_shares: 0,
            claim: None,
        }
    }

    /// Record an accepted share for the currently open job.
    pub(super) fn record_accepted_share(&mut self, now: Instant, difficulty: u64) {
        let Some(open_job) = self.current_job.as_mut() else {
            return;
        };
        if now.saturating_duration_since(open_job.started_at) < EARLY_WINDOW {
            open_job.early_shares = open_job.early_shares.saturating_add(1);
        } else {
            open_job.steady_shares = open_job.steady_shares.saturating_add(1);
        }
        open_job.accepted_difficulty = open_job
            .accepted_difficulty
            .saturating_add(u128::from(difficulty));
    }

    /// Estimate the channel's pause per job using a stratified Mantel-Haenszel
    /// comparison across completed jobs in the window.
    pub(super) fn estimate(&self) -> Option<PauseEstimate> {
        let early_window_secs = EARLY_WINDOW.as_secs_f64();
        let mut observed_early = 0.0;
        let mut expected_early = 0.0;
        let mut variance = 0.0;
        let mut steady_weight = 0.0;
        let mut total_duration = 0.0;
        let mut total_difficulty: u128 = 0;

        for sample in &self.samples {
            if sample.duration_secs >= early_window_secs {
                let early_ratio = early_window_secs / sample.duration_secs;
                let total_shares = f64::from(sample.early_shares) + f64::from(sample.steady_shares);
                observed_early += f64::from(sample.early_shares);
                expected_early += total_shares * early_ratio;
                variance += total_shares * early_ratio * (1.0 - early_ratio);
                steady_weight += f64::from(sample.steady_shares) / sample.duration_secs;
                total_duration += sample.duration_secs;
                total_difficulty = total_difficulty.saturating_add(sample.accepted_difficulty);
            }
        }
        if steady_weight <= 0.0 || variance <= 0.0 {
            return None;
        }
        let deficit = expected_early - observed_early;
        let lost_secs = deficit / steady_weight;
        let z_score = deficit / variance.sqrt();
        let channel_hashrate = (total_duration > 0.0 && total_difficulty > 0)
            .then(|| (total_difficulty as f64) * HASHES_PER_DIFFICULTY / total_duration)
            .filter(|rate| rate.is_finite() && *rate > 0.0);
        Some(PauseEstimate {
            lost_secs,
            z_score,
            expected_early,
            channel_hashrate,
        })
    }

    /// Update the channel's longer-jobs claim and decide whether `mark` should
    /// be sent now or held.
    pub(super) fn evaluate_template(
        &mut self,
        now: Instant,
        mark: TemplateMark,
        eligible_reason: Result<(), &'static str>,
        pool_hashrate: Option<f64>,
        recent_uncle_rate: Option<f64>,
        budget: &Arc<Mutex<LongerJobsBudget>>,
    ) -> (HoldDecision, Option<LongerJobsTransition>) {
        let transition =
            self.update_claim(eligible_reason, pool_hashrate, recent_uncle_rate, budget);
        let decision = self.decide_hold(now, mark);
        (decision, transition)
    }

    /// Finalize the previous open job into the sample window and start a new
    /// job at `now` for `mark`.
    pub(super) fn on_job_sent(&mut self, now: Instant, mark: TemplateMark) {
        if let Some(previous_job) = self.current_job.take() {
            let duration = now.saturating_duration_since(previous_job.started_at);
            if duration >= MIN_JOB_DURATION && duration <= MAX_SAMPLE_DURATION {
                if self.samples.len() >= MAX_WINDOW_JOBS {
                    self.samples.pop_front();
                }
                self.samples.push_back(JobSample {
                    duration_secs: duration.as_secs_f64(),
                    early_shares: previous_job.early_shares,
                    steady_shares: previous_job.steady_shares,
                    accepted_difficulty: previous_job.accepted_difficulty,
                });
            }
        }
        self.current_job = Some(OpenJob {
            started_at: now,
            early_shares: 0,
            steady_shares: 0,
            accepted_difficulty: 0,
        });
        self.last_sent = Some((now, mark));
        self.last_seen_share_parent = Some(mark.share_parent);
        self.skipped_shares = 0;
    }

    /// Whether this channel currently holds an active longer-jobs claim.
    #[cfg(test)]
    pub(super) fn is_active(&self) -> bool {
        self.claim.is_some()
    }

    /// Number of completed job samples currently retained.
    #[cfg(test)]
    pub(super) fn sample_count(&self) -> usize {
        self.samples.len()
    }

    fn update_claim(
        &mut self,
        eligible_reason: Result<(), &'static str>,
        pool_hashrate: Option<f64>,
        recent_uncle_rate: Option<f64>,
        budget: &Arc<Mutex<LongerJobsBudget>>,
    ) -> Option<LongerJobsTransition> {
        if let Err(reason) = eligible_reason {
            return self
                .claim
                .take()
                .map(|_| LongerJobsTransition::Left(reason));
        }
        let estimate = self.estimate();
        let wants_longer = match (&self.claim, &estimate) {
            (None, Some(pause)) => {
                pause.expected_early >= MIN_EXPECTED_EARLY
                    && pause.lost_secs >= ENTER_LOST_SECS
                    && pause.z_score >= ENTER_Z_SCORE
            }
            (None, None) => false,
            (Some(_), Some(pause))
                if pause.expected_early >= MIN_EXPECTED_EARLY
                    && (pause.lost_secs < EXIT_LOST_SECS || pause.z_score < EXIT_Z_SCORE) =>
            {
                false
            }
            (Some(_), _) => true,
        };
        if !wants_longer {
            return self
                .claim
                .take()
                .map(|_| LongerJobsTransition::Left("measured pause dropped"));
        }
        let pause = estimate?;
        let Some(channel_hashrate) = pause.channel_hashrate else {
            return self
                .claim
                .take()
                .map(|_| LongerJobsTransition::Left("channel hashrate unavailable"));
        };
        let Some(pool_hashrate) = pool_hashrate else {
            return self
                .claim
                .take()
                .map(|_| LongerJobsTransition::Left("pool hashrate unavailable"));
        };
        let existing_id = self.claim.as_ref().map(|claim| claim.claim_id);
        let claimed = {
            let mut guard = budget
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.try_claim(
                existing_id,
                channel_hashrate,
                pool_hashrate,
                recent_uncle_rate,
            )
        };
        match claimed {
            Some(claim_id) => {
                if self.claim.is_none() {
                    self.claim = Some(LongerJobsClaim {
                        claim_id,
                        budget: Arc::clone(budget),
                    });
                    Some(LongerJobsTransition::Entered {
                        lost_secs: pause.lost_secs,
                        z_score: pause.z_score,
                        channel_hashrate,
                        pool_hashrate,
                    })
                } else {
                    None
                }
            }
            None => self
                .claim
                .take()
                .map(|_| LongerJobsTransition::Left("pool longer-jobs limit reached")),
        }
    }

    fn decide_hold(&mut self, now: Instant, mark: TemplateMark) -> HoldDecision {
        if self.claim.is_none() {
            return HoldDecision::Send;
        }
        let Some((sent_at, sent_mark)) = self.last_sent else {
            return HoldDecision::Send;
        };
        if mark.bch_prev != sent_mark.bch_prev || mark.bch_bits != sent_mark.bch_bits {
            return HoldDecision::Send;
        }
        if now.saturating_duration_since(sent_at) >= MAX_JOB_AGE {
            return HoldDecision::Send;
        }
        if mark.share_parent == sent_mark.share_parent {
            return HoldDecision::Send;
        }
        if self.last_seen_share_parent != Some(mark.share_parent) {
            self.last_seen_share_parent = Some(mark.share_parent);
            self.skipped_shares = self.skipped_shares.saturating_add(1);
        }
        if self.skipped_shares >= EVERY_SHARES {
            HoldDecision::Send
        } else {
            HoldDecision::Hold
        }
    }
}

#[cfg(test)]
mod tests;
