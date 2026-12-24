// SPDX-FileCopyrightText: 2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What a week of shares lets a miner announce for free: the numbers behind
//! the share-key ticket of `docs/out-of-band/design.md`.
//!
//! A share key may announce transactions that relay refuses while it found a
//! weak share in the last week, counted up to 100 shares below the tip. Any
//! number of its notes may be mined. A note whose coin is spent elsewhere
//! first is lost, and a key may lose so many a week for each weak share's
//! worth of its work; then it waits.
//!
//! How often a Bitaxe finds one comes from the payout model with the weak
//! shares that follow the asks (`crate::ask_study`), and its finds and its
//! notes are then Poisson processes.

use crate::ask_study::{WeakRule, ruled_scenario};
use crate::asks::WeakAsks;
use crate::constants::{
    HASHES_PER_DIFFICULTY, MATURITY_SKIP_SHARES, MINI_CEILING_DIFFICULTY, MONTH_SECONDS,
    SHARE_INTERVAL_SECONDS,
};
use crate::report::{hours, markdown_table, percent, pool_percent, rounded};
use crate::sampling::poisson_times;
use crate::scenario::{Report, Scenario};
use crate::tables::{parallel_map, run_scenarios};
use p2poolv2_netsim::random::SimulationRandom;
use std::collections::VecDeque;

/// Seconds a share counts for its key and a lost note against it:
/// `WORK_SPAN` share periods in `p2poolv2_lib/src/out_of_band/work.rs`, and
/// `LEDGER_SPAN` in `ledger.rs` beside it.
const WEEK_SECONDS: f64 = 7.0 * 86_400.0;

/// Seconds until a share is deep enough to count: `WORK_DEPTH` share periods
/// in `work.rs`.
const COUNTED_AFTER_SECONDS: f64 = MATURITY_SKIP_SHARES * SHARE_INTERVAL_SECONDS;

/// Notes a key may lose a week for each weak share's worth of its work:
/// `LOST_PER_SHARE` in `ledger.rs`.
const LOST_PER_SHARE: u64 = 2;

/// The same, with half and twice as many, for the table.
const LOST_PER_SHARE_SWEPT: [u64; 3] = [1, LOST_PER_SHARE, 4];

/// Bitcoin Cash's hashrate over today's, and the pool's part of it.
const TICKET_POOLS: [(f64, f64); 7] = [
    (1.0, 0.01),
    (1.0, 0.10),
    (1.0, 0.30),
    (10.0, 0.10),
    (10.0, 0.30),
    (100.0, 0.10),
    (270.0, 0.10),
];

/// Notes a week of the table's two senders.
const NOTES_PER_WEEK: [f64; 2] = [10.0, 100.0];

/// Part of their notes that lose their coin to a spend elsewhere: far more
/// than an honest sender sees, whose coins are his own.
const LOST_FRACTION: f64 = 0.10;

/// Weeks each sender is simulated for.
const SENDER_WEEKS: usize = 20_000;

/// The pools of the load table: 10% of Bitcoin Cash today, and 30% of ten
/// times its hashrate, where the asks reach their ceiling.
const LOAD_POOLS: [(f64, f64); 2] = [(1.0, 0.10), (10.0, 0.30)];

/// The attacker's part of the pool's hashrate.
const LOAD_PARTS: [f64; 4] = [0.001, 0.01, 0.10, 0.30];

/// Seconds a node checks a payload for (`docs/out-of-band/lab.md`, "Cost of
/// a slow transaction"): 100 kB and 1 MB of hash-heavy inputs, and a slower
/// one. The slowest megabyte in its table takes 3.7.
const CHECK_SECONDS: [f64; 3] = [0.013, 0.13, 1.0];

/// The largest transaction Bitcoin Cash allows, bytes.
const LARGEST_TRANSACTION_BYTES: f64 = 1.0e6;

/// A sender and the miner whose key he signs with.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Sender {
    /// Weak shares, and shares at the minimum, the miner finds a week.
    pub finds_per_week: f64,
    /// Notes he wants to send a week.
    pub notes_per_week: f64,
    /// Part of them that are lost.
    pub lost_fraction: f64,
    /// Notes he may lose a week for each find that counts.
    pub lost_per_share: u64,
}

/// How a sender fares.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SenderOutcome {
    /// Part of the time in which nothing he found counts.
    pub time_without: f64,
    /// Part of his notes that could not go out: nothing he found counted, or
    /// he had lost all it allows.
    pub held_back: f64,
}

/// Part of the time from `start` to `end` in which none of `finds` (in
/// order) counts.
fn time_without(finds: &[f64], start: f64, end: f64) -> f64 {
    let mut covered_until = start;
    let mut without = 0.0;
    finds.iter().for_each(|find| {
        let from = (find + COUNTED_AFTER_SECONDS).clamp(start, end);
        let until = (find + COUNTED_AFTER_SECONDS + WEEK_SECONDS).clamp(start, end);
        without += (from - covered_until).max(0.0);
        covered_until = covered_until.max(until);
    });
    (without + end - covered_until) / (end - start)
}

/// How many of `notes` could not go out, for a key that found shares at
/// `finds` and may lose `lost_per_share` notes a week for each that counts.
/// Both are in order, and `is_lost` says of each note that does go out
/// whether its coin goes elsewhere.
fn count_held_back(
    finds: &[f64],
    notes: &[f64],
    lost_per_share: u64,
    mut is_lost: impl FnMut() -> bool,
) -> usize {
    let mut lost: VecDeque<f64> = VecDeque::new();
    // The finds that count at a note are those from `oldest` up to `newest`.
    let mut oldest = 0;
    let mut newest = 0;
    let mut held_back = 0;
    notes.iter().for_each(|note| {
        let counted_to = note - COUNTED_AFTER_SECONDS;
        while finds.get(newest).is_some_and(|find| *find <= counted_to) {
            newest += 1;
        }
        while oldest < newest && finds[oldest] <= counted_to - WEEK_SECONDS {
            oldest += 1;
        }
        while lost
            .front()
            .is_some_and(|time| *time <= note - WEEK_SECONDS)
        {
            lost.pop_front();
        }
        if lost.len() as u64 >= (newest - oldest) as u64 * lost_per_share {
            held_back += 1;
        } else if is_lost() {
            lost.push_back(*note);
        }
    });
    held_back
}

/// Run `sender` for `weeks`, after the two it takes his shares to settle.
pub fn simulate_sender(
    sender: &Sender,
    weeks: usize,
    random: &mut SimulationRandom,
) -> SenderOutcome {
    let start = 2.0 * WEEK_SECONDS;
    let end = start + weeks as f64 * WEEK_SECONDS;
    let finds = poisson_times(random, sender.finds_per_week / WEEK_SECONDS, 0.0, end);
    let notes = poisson_times(random, sender.notes_per_week / WEEK_SECONDS, start, end);
    let held_back = count_held_back(&finds, &notes, sender.lost_per_share, || {
        random.next_bool(sender.lost_fraction)
    });
    SenderOutcome {
        time_without: time_without(&finds, start, end),
        held_back: held_back as f64 / notes.len().max(1) as f64,
    }
}

/// Seconds a new miner waits until its first find counts, in `part` of all
/// cases: the finds are a Poisson process, so the wait for one is exponential.
fn first_wait_seconds(finds_per_week: f64, part: f64) -> f64 {
    WEEK_SECONDS / finds_per_week * -(1.0 - part).ln() + COUNTED_AFTER_SECONDS
}

/// What the Bitaxe of `report` finds a week: weak shares and shares, uncles
/// among them.
fn bitaxe_finds_per_week(report: &Report) -> f64 {
    let bitaxe = &report.miners[0];
    (bitaxe.weak_shares_per_month + bitaxe.shares_per_month) * WEEK_SECONDS / MONTH_SECONDS
}

/// The weak shares' worth of work that `hashrate` finds a week on the chain
/// of `report`.
fn worth_per_week(report: &Report, hashrate: f64) -> f64 {
    let chain = report.home_chain();
    let ratio = chain.weak.unwrap_or_default().mean_ratio;
    let weak_difficulty = (chain.asert_difficulty / ratio).max(MINI_CEILING_DIFFICULTY);
    hashrate * WEEK_SECONDS / (weak_difficulty * HASHES_PER_DIFFICULTY)
}

/// The rules as they are, weak shares that follow the asks included, in each
/// of `pools`.
fn run_pools(base: &Scenario, pools: &[(f64, f64)]) -> Vec<Report> {
    let scenarios: Vec<Scenario> = pools
        .iter()
        .map(|(multiple, fraction)| {
            ruled_scenario(
                base,
                *multiple,
                *fraction,
                WeakRule::Asks(WeakAsks::default()),
            )
        })
        .collect();
    run_scenarios(&scenarios)
}

/// How long a new Bitaxe waits for its first share that counts, how often an
/// old one has none, and how many notes a sender with a tenth of them lost
/// cannot send, at one, two and four lost notes a weak share.
pub fn ticket(base: &Scenario) -> String {
    let reports = run_pools(base, &TICKET_POOLS);
    let senders: Vec<Sender> = reports
        .iter()
        .flat_map(|report| {
            let finds_per_week = bitaxe_finds_per_week(report);
            NOTES_PER_WEEK.into_iter().flat_map(move |notes_per_week| {
                LOST_PER_SHARE_SWEPT
                    .into_iter()
                    .map(move |lost_per_share| Sender {
                        finds_per_week,
                        notes_per_week,
                        lost_fraction: LOST_FRACTION,
                        lost_per_share,
                    })
            })
        })
        .collect();
    let outcomes = parallel_map(&senders, |sender| {
        simulate_sender(
            sender,
            SENDER_WEEKS,
            &mut SimulationRandom::from_seed(base.seed),
        )
    });
    let cases = NOTES_PER_WEEK.len() * LOST_PER_SHARE_SWEPT.len();
    let rows: Vec<Vec<String>> = TICKET_POOLS
        .iter()
        .zip(&reports)
        .zip(outcomes.chunks(cases))
        .map(|(((multiple, fraction), report), outcomes)| {
            let finds = bitaxe_finds_per_week(report);
            let mut cells = vec![
                format!("x{multiple}"),
                pool_percent(*fraction),
                rounded(
                    report
                        .home_chain()
                        .weak
                        .unwrap_or_default()
                        .carried_per_share,
                ),
                rounded(finds),
                hours(first_wait_seconds(finds, 0.5)),
                hours(WEEK_SECONDS / finds + COUNTED_AFTER_SECONDS),
                hours(first_wait_seconds(finds, 0.95)),
                percent(outcomes[0].time_without),
            ];
            cells.extend(outcomes.iter().map(|outcome| percent(outcome.held_back)));
            cells
        })
        .collect();
    let mut headers: Vec<String> = [
        "BCH hashrate",
        "Pool",
        "Weak a share",
        "Bitaxe finds a week",
        "First counts, half within",
        "on average after",
        "19 of 20 within",
        "Time with none",
    ]
    .iter()
    .map(|cell| cell.to_string())
    .collect();
    headers.extend(NOTES_PER_WEEK.into_iter().flat_map(|notes| {
        LOST_PER_SHARE_SWEPT
            .into_iter()
            .map(move |lost| format!("{notes} notes a week, {lost} a share: held back"))
    }));
    let headers: Vec<&str> = headers.iter().map(String::as_str).collect();
    markdown_table(&headers, &rows)
}

/// The most that the lost notes of one miner cost every node: how many an
/// hour its part of the pool allows, the part of the time they keep a node's
/// check busy, and what a node downloads for them at a megabyte each.
pub fn ticket_load(base: &Scenario) -> String {
    let rows: Vec<Vec<String>> = LOAD_POOLS
        .iter()
        .zip(&run_pools(base, &LOAD_POOLS))
        .flat_map(|((multiple, fraction), report)| {
            LOAD_PARTS.into_iter().map(move |part| {
                let hashrate = report.scenario.network_hashrate() * fraction * part;
                let lost_per_second =
                    worth_per_week(report, hashrate) * LOST_PER_SHARE as f64 / WEEK_SECONDS;
                let mut cells = vec![
                    format!("x{multiple}"),
                    pool_percent(*fraction),
                    pool_percent(part),
                    rounded(hashrate / 1.0e15),
                    rounded(lost_per_second * 3_600.0),
                ];
                cells.extend(
                    CHECK_SECONDS
                        .iter()
                        .map(|seconds| percent(lost_per_second * seconds)),
                );
                cells.push(rounded(lost_per_second * LARGEST_TRANSACTION_BYTES / 1.0e6));
                cells
            })
        })
        .collect();
    markdown_table(
        &[
            "BCH hashrate",
            "Pool",
            "Part of the pool",
            "PH/s",
            "Lost notes an hour",
            "Check busy, 13 ms each",
            "0.13 s each",
            "1 s each",
            "MB/s at 1 MB each",
        ],
        &rows,
    )
}

#[cfg(test)]
mod tests;
