// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What a load run measured.

use super::process_stats::ProcessStats;
use super::{LoadOptions, Seen};
use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

/// Jobs further apart than this belong to two rounds: the node sends every
/// miner a job at each new share or template, and miners get the jobs of one
/// round one after another.
const ROUND_GAP_MICROS: u64 = 500_000;

/// The measurements of one run.
#[derive(Clone, Debug, PartialEq)]
pub struct Report {
    connections: usize,
    failures: Vec<String>,
    measured_seconds: f64,
    submitted: u64,
    accepted: u64,
    refused: BTreeMap<String, u64>,
    cpu_seconds: f64,
    /// Median, 99th percentile and longest reply, in microseconds.
    reply_micros: (u32, u32, u32),
    jobs: usize,
    /// First to last job of each round every miner got, in microseconds.
    rounds: Vec<u64>,
    resident_before_kib: u64,
    resident_connected_kib: u64,
    resident_after_kib: u64,
    peak_kib: u64,
}

impl Report {
    pub(super) fn new(
        options: &LoadOptions,
        before: ProcessStats,
        connected: ProcessStats,
        after: ProcessStats,
        measured: Duration,
        seen: &[Seen],
        failures: Vec<String>,
    ) -> Self {
        let mut refused = BTreeMap::new();
        for (code, count) in seen.iter().flat_map(|one| &one.refused) {
            *refused.entry(code.clone()).or_default() += count;
        }
        let mut replies: Vec<u32> = seen
            .iter()
            .flat_map(|one| one.reply_micros.iter().copied())
            .collect();
        replies.sort_unstable();
        let jobs: Vec<u64> = seen
            .iter()
            .flat_map(|one| one.job_micros.iter().copied())
            .collect();
        Self {
            connections: seen.len(),
            failures,
            measured_seconds: measured.as_secs_f64(),
            submitted: seen.iter().map(|one| one.submitted).sum(),
            accepted: seen.iter().map(|one| one.accepted).sum(),
            refused,
            cpu_seconds: after.cpu_seconds - connected.cpu_seconds,
            reply_micros: (
                percentile(&replies, 50),
                percentile(&replies, 99),
                replies.last().copied().unwrap_or_default(),
            ),
            jobs: jobs.len(),
            rounds: rounds(jobs, options.connections as usize),
            resident_before_kib: before.resident_kib,
            resident_connected_kib: connected.resident_kib,
            resident_after_kib: after.resident_kib,
            peak_kib: after.peak_kib,
        }
    }
}

/// The value `percent` of the way through `sorted`, 0 when empty.
pub(super) fn percentile(sorted: &[u32], percent: usize) -> u32 {
    let last = sorted.len().saturating_sub(1);
    sorted
        .get(last * percent / 100)
        .copied()
        .unwrap_or_default()
}

/// First to last arrival of each round of jobs that reached every one of
/// `miners`.
pub(super) fn rounds(mut arrivals: Vec<u64>, miners: usize) -> Vec<u64> {
    arrivals.sort_unstable();
    arrivals
        .chunk_by(|one, next| next - one < ROUND_GAP_MICROS)
        .filter(|round| round.len() >= miners.max(1))
        .filter_map(|round| Some(round.last()? - round.first()?))
        .collect()
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let seconds = self.measured_seconds.max(f64::EPSILON);
        let answered = self.accepted + self.refused.values().sum::<u64>();
        writeln!(
            f,
            "connections           {} ({} failed)",
            self.connections,
            self.failures.len()
        )?;
        if let Some(first) = self.failures.first() {
            writeln!(f, "first failure         {first}")?;
        }
        writeln!(f, "measured              {seconds:.1} s")?;
        writeln!(
            f,
            "submissions answered  {answered} of {} ({:.0} a second)",
            self.submitted,
            answered as f64 / seconds
        )?;
        writeln!(f, "accepted              {}", self.accepted)?;
        for (code, count) in &self.refused {
            writeln!(f, "refused               {count} {code}")?;
        }
        writeln!(
            f,
            "node processor time   {:.2} s ({:.2} cores)",
            self.cpu_seconds,
            self.cpu_seconds / seconds
        )?;
        writeln!(
            f,
            "  per submission      {:.1} us, all of the node's work included",
            self.cpu_seconds * 1e6 / (answered.max(1)) as f64
        )?;
        let (median, late, longest) = self.reply_micros;
        writeln!(
            f,
            "reply time            median {:.2} ms, 99% {:.2} ms, longest {:.2} ms",
            f64::from(median) / 1e3,
            f64::from(late) / 1e3,
            f64::from(longest) / 1e3
        )?;
        writeln!(f, "jobs sent             {}", self.jobs)?;
        writeln!(
            f,
            "job rounds            {}, first to last miner {:.0} ms at most",
            self.rounds.len(),
            self.rounds.iter().max().copied().unwrap_or_default() as f64 / 1e3
        )?;
        write!(
            f,
            "node memory           {} MiB before, {} MiB connected, {} MiB after, {} MiB peak",
            self.resident_before_kib / 1024,
            self.resident_connected_kib / 1024,
            self.resident_after_kib / 1024,
            self.peak_kib / 1024
        )
    }
}
