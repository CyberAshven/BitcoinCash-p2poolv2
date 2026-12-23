// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! A Stratum V2 load driver: many miners on one node, and what they cost it.
//!
//! It opens `connections` connections of one standard channel, each with a
//! payout address and a share address of its own, as a public pool's miners
//! have, so the node builds every miner its own jobs. Each connection then
//! submits headers on its current job, at a set rate or as fast as the node
//! answers, and the driver reads the node's processor time and memory from
//! `/proc` around the run.
//!
//! No hash is ground to a target. A submission that misses its channel
//! target takes the same path through the node as one that meets it, up to
//! the reply: the node rebuilds the coinbase, hashes the header, looks for a
//! duplicate, and counts the submission for its difficulty adjustment. It
//! ends in `difficulty-too-low` instead of a credit, and it never becomes a
//! weak share, whose checks run in a task of their own. A header that meets
//! the network target is skipped, so a regtest node gets no blocks from the
//! driver.

mod process_stats;
mod report;

use crate::sv2_cpu_miner::work::{Candidate, JobBook, Work};
use crate::sv2_cpu_miner::{Event, MinerOptions, handle, open_channel, submission, wire};
use crate::{ToolError, ToolResult};
use bitcoin::hashes::{Hash, hash160};
use bitcoin::{Address, Network, PubkeyHash};
use p2poolv2_wallet::bch_share::{BchShareAddress, BchShareNetwork, encode_payout_address};
use process_stats::ProcessStats;
pub use report::Report;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::MissedTickBehavior;

/// How a load run is shaped.
#[derive(Clone, Debug)]
pub struct LoadOptions {
    /// The node's Stratum V2 address, `host:port`.
    pub pool: String,
    /// The node's process, read from `/proc`.
    pub pool_pid: u32,
    /// The node's authority public key; `None` connects in plain text.
    pub authority_public_key: Option<[u8; 32]>,
    /// Connections, of one standard channel each.
    pub connections: u32,
    /// Connections opened in a second.
    pub connects_per_second: u32,
    /// Submissions a minute on each connection, `None` for as many as the
    /// node answers with `window` unanswered.
    pub submits_per_minute: Option<f64>,
    /// Unanswered submissions a connection keeps with no rate set.
    pub window: usize,
    /// Wait between the last connection and the measurement.
    pub settle: Duration,
    /// Length of the measurement.
    pub duration: Duration,
}

/// What every connection does now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// Hold the connection and follow the node's jobs.
    Connect,
    /// Submit, and record.
    Measure,
    Stop,
}

/// What one connection saw during the measurement.
#[derive(Debug, Default)]
pub(crate) struct Seen {
    submitted: u64,
    accepted: u64,
    /// Refused submissions by error code.
    refused: HashMap<String, u64>,
    /// Time from a submission to its reply, in microseconds.
    reply_micros: Vec<u32>,
    /// When jobs arrived, in microseconds from the start of the run.
    job_micros: Vec<u64>,
}

/// Run the load and measure the node.
pub async fn run(options: LoadOptions) -> ToolResult<Report> {
    let options = Arc::new(options);
    let started = Instant::now();
    let before = ProcessStats::read(options.pool_pid)?;
    let (phase_tx, phase_rx) = watch::channel(Phase::Connect);
    let mut miners = JoinSet::new();
    let mut connects =
        tokio::time::interval(Duration::from_secs(1) / options.connects_per_second.max(1));
    for index in 0..options.connections {
        connects.tick().await;
        let options = Arc::clone(&options);
        let phase = phase_rx.clone();
        miners.spawn(async move { mine(index, &options, phase, started).await });
    }
    drop(phase_rx);
    tokio::time::sleep(options.settle).await;
    let connected = ProcessStats::read(options.pool_pid)?;
    phase_tx.send_replace(Phase::Measure);
    let measured_from = Instant::now();
    tokio::time::sleep(options.duration).await;
    let after = ProcessStats::read(options.pool_pid)?;
    let measured = measured_from.elapsed();
    phase_tx.send_replace(Phase::Stop);
    let mut seen = Vec::with_capacity(options.connections as usize);
    let mut failures = Vec::new();
    while let Some(joined) = miners.join_next().await {
        match joined {
            Ok(Ok(one)) => seen.push(one),
            Ok(Err(error)) => failures.push(error.to_string()),
            Err(error) => failures.push(error.to_string()),
        }
    }
    Ok(Report::new(
        &options, before, connected, after, measured, &seen, failures,
    ))
}

/// The `user_identity` of miner `index`: a regtest payout address and share
/// address from a hash of its number. No key is made, so nothing they are
/// paid can be spent.
fn user_identity(index: u32) -> ToolResult<String> {
    let key_hash = hash160::Hash::hash(format!("p2poolv2 stratum_load miner {index}").as_bytes())
        .to_byte_array();
    let payout = encode_payout_address(
        Address::p2pkh(PubkeyHash::from_byte_array(key_hash), Network::Regtest),
        BchShareNetwork::Regtest,
    )
    .map_err(|error| ToolError::message(error.to_string()))?;
    let share = BchShareAddress::new(BchShareNetwork::Regtest, key_hash).encode();
    Ok(format!("{payout}.load{index},p2p={share}"))
}

/// The next header of `work` to submit from `nonce` on: the first that is no
/// block.
fn next_candidate(work: &Work, nonce: &mut u32) -> Candidate {
    let mut header = work.header(work.ntime, *nonce);
    loop {
        header.nonce = *nonce;
        *nonce = nonce.wrapping_add(1);
        let verdict = work.judge(&header);
        if !verdict.block {
            return Candidate {
                channel_id: work.channel_id,
                job_id: work.job_id,
                version: work.version,
                ntime: header.time,
                nonce: header.nonce,
                verdict,
            };
        }
    }
}

/// One miner: open a channel, follow its jobs, and submit while the run
/// measures.
async fn mine(
    index: u32,
    options: &LoadOptions,
    mut phase: watch::Receiver<Phase>,
    started: Instant,
) -> ToolResult<Seen> {
    let miner = MinerOptions {
        pool: options.pool.clone(),
        user_identity: user_identity(index)?,
        authority_public_key: options.authority_public_key,
        threads: 0,
        nominal_hashrate: 1.0e12,
        max_submits_per_minute: 0,
        connect_timeout: Duration::from_secs(60),
        report_interval: Duration::from_secs(3600),
    };
    let (mut reader, mut writer) = wire::connect(
        &miner.pool,
        miner.authority_public_key,
        miner.connect_timeout,
    )
    .await?;
    let (channel_id, target) = open_channel(&miner, &mut reader, &mut writer).await?;
    let mut book = JobBook::new(channel_id, target);
    let mut seen = Seen::default();
    let mut work: Option<Work> = None;
    let mut unanswered: VecDeque<Instant> = VecDeque::with_capacity(options.window);
    let mut nonce = index;
    let mut sequence_number = 0u32;
    let pause = options
        .submits_per_minute
        .map(|rate| Duration::from_secs_f64(60.0 / rate.max(0.001)));
    // Spread the miners over one pause, so they do not submit together.
    let spread = pause
        .unwrap_or_default()
        .mul_f64(f64::from(index % 1000) / 1000.0);
    let mut ticks = tokio::time::interval_at(
        tokio::time::Instant::now() + spread,
        pause.unwrap_or(Duration::from_secs(3600)),
    );
    ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        let measuring = *phase.borrow() == Phase::Measure;
        let paced = pause.is_some();
        let mut due = 0;
        tokio::select! {
            changed = phase.changed() => {
                if changed.is_err() || *phase.borrow() == Phase::Stop {
                    return Ok(seen);
                }
            }
            frame = reader.next() => match handle(frame?, &mut book)? {
                Event::Work(next) => {
                    if measuring && next.map(|next| next.job_id) != work.map(|work| work.job_id) {
                        seen.job_micros.push(started.elapsed().as_micros() as u64);
                    }
                    work = next;
                }
                Event::Accepted(count) => {
                    seen.accepted += u64::from(count);
                    answered(&mut unanswered, &mut seen);
                }
                Event::Rejected(code) => {
                    *seen.refused.entry(code).or_default() += 1;
                    answered(&mut unanswered, &mut seen);
                }
                Event::None => {}
            },
            _ = ticks.tick(), if paced => due = 1,
        }
        if *phase.borrow() != Phase::Measure {
            continue;
        }
        let Some(work) = work else { continue };
        if !paced {
            due = options.window.saturating_sub(unanswered.len());
        }
        for _ in 0..due {
            let candidate = next_candidate(&work, &mut nonce);
            sequence_number = sequence_number.wrapping_add(1);
            unanswered.push_back(Instant::now());
            writer
                .send(submission(&candidate, sequence_number)?)
                .await?;
            seen.submitted += 1;
        }
    }
}

/// The node answers a connection's submissions in order, one reply each.
fn answered(unanswered: &mut VecDeque<Instant>, seen: &mut Seen) {
    if let Some(sent) = unanswered.pop_front() {
        seen.reply_micros
            .push(u32::try_from(sent.elapsed().as_micros()).unwrap_or(u32::MAX));
    }
}

#[cfg(test)]
mod tests;
