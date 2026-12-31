// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! One ASIC that mines for many miners.
//!
//! What a share chain does with many small miners shows only when they mine:
//! a CPU finds nothing at a real share target, and many ASICs of mixed sizes
//! are hard to gather. This tool stands between one Stratum V1 ASIC and one
//! or more nodes. Each miner of its list has a connection, a payout address
//! and a share address of its own, as a public pool's miners have, and the
//! ASIC mines their jobs in turn. A miner's part of the turns is its part of
//! the hashrate, so every share and weak share the nodes get was mined, by a
//! miner of a known size.
//!
//! The ASIC starts anew at every turn, which costs it some hashrate. That
//! slows all miners alike. How much depends on the ASIC: an Avalon Nano 3S
//! needs a little over a second until it finds anything on a new job, with
//! `clean_jobs` or without, so it finds nothing in turns of half a second and
//! about 1.2 TH/s in turns of three seconds.

mod channel;
mod device;
mod miners;
#[cfg(test)]
mod tests;

use crate::wall_clock;
use crate::{ToolError, ToolResult};
use channel::{CurrentJob, Seat, Solution};
use device::Device;
pub use miners::MinerGroup;
use miners::{Turns, miners};
use p2poolv2_wallet::bch_share::BchShareNetwork;
use serde_json::{Value, json};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::tcp::OwnedWriteHalf;
use tokio::net::{TcpListener, TcpStream};
use tokio::time::MissedTickBehavior;

/// Hashes one unit of difficulty takes on average.
const HASHES_PER_DIFFICULTY: f64 = 4_294_967_296.0;

/// A node to mine on.
#[derive(Clone, Debug)]
pub struct Pool {
    /// Its Stratum V2 address, `host:port`.
    pub address: String,
    /// Its authority public key; `None` connects in plain text.
    pub authority_public_key: Option<[u8; 32]>,
}

/// How the ASIC's hashrate is split.
#[derive(Clone, Debug)]
pub struct SplitOptions {
    /// Where the ASIC connects, `address:port`.
    pub listen: String,
    /// The nodes, to which the miners are dealt in turn.
    pub pools: Vec<Pool>,
    pub groups: Vec<MinerGroup>,
    /// The network of the miners' addresses.
    pub network: BchShareNetwork,
    /// The key hash that can spend what the miners are paid. Without one
    /// nobody can.
    pub payout_key_hash: Option<[u8; 20]>,
    /// Hashes a second the ASIC makes; the nodes are told each miner's part.
    pub hashrate: f64,
    /// The difficulty of what the ASIC sends.
    pub device_difficulty: f64,
    /// How long the ASIC mines for one miner at a time.
    pub turn: Duration,
    /// A file for the miners, the turns and what was found, as JSON lines.
    pub log: Option<PathBuf>,
    /// Time between progress lines.
    pub report_interval: Duration,
}

/// What the ASIC did, for the progress lines.
#[derive(Debug, Default)]
struct Progress {
    /// Solutions from the ASIC.
    solutions: u64,
    /// Lines the tool refused, as a solution that misses the ASIC's
    /// difficulty.
    refused: u64,
    /// Solutions sent on to a node.
    submitted: u64,
}

/// The run's record: one JSON object a line.
struct Record {
    file: Option<BufWriter<File>>,
}

impl Record {
    fn create(path: Option<&Path>) -> ToolResult<Self> {
        let file = path
            .map(|path| {
                File::create(path)
                    .map(BufWriter::new)
                    .map_err(|source| ToolError::Io {
                        context: format!("cannot create {}", path.display()),
                        source,
                    })
            })
            .transpose()?;
        Ok(Self { file })
    }

    fn write(&mut self, line: &Value) -> ToolResult<()> {
        match &mut self.file {
            Some(file) => writeln!(file, "{line}").map_err(cannot_record),
            None => Ok(()),
        }
    }

    fn flush(&mut self) -> ToolResult<()> {
        match &mut self.file {
            Some(file) => file.flush().map_err(cannot_record),
            None => Ok(()),
        }
    }
}

fn cannot_record(source: std::io::Error) -> ToolError {
    ToolError::Io {
        context: "cannot write the record".to_string(),
        source,
    }
}

/// Split the ASIC's hashrate until the caller drops the future.
pub async fn run(options: &SplitOptions) -> ToolResult<()> {
    let listener = TcpListener::bind(&options.listen)
        .await
        .map_err(|source| ToolError::Io {
            context: format!("cannot listen on {}", options.listen),
            source,
        })?;
    split(options, listener).await
}

/// [`run`] for the ASIC that connects to `listener`.
async fn split(options: &SplitOptions, listener: TcpListener) -> ToolResult<()> {
    let miners = miners(options)?;
    let mut run = Run {
        options,
        turns: Turns::new(miners.iter().map(|miner| miner.part).collect()),
        record: Record::create(options.log.as_deref())?,
        progress: Progress::default(),
        seats: Vec::with_capacity(miners.len()),
    };
    let widest_target = target_of_difficulty(options.device_difficulty);
    for miner in miners {
        run.record.write(&json!({
            "miner": miner.number,
            "part": miner.part,
            "payout_address": miner.payout_address,
            "share_address": miner.share_address,
            "pool": miner.pool.address,
        }))?;
        let hashrate = (options.hashrate * miner.part) as f32;
        run.seats.push(Seat::open(miner, hashrate, widest_target));
    }
    println!(
        "asic_split: {} miners on {} nodes, waiting for the ASIC on {}",
        run.seats.len(),
        options.pools.len(),
        options.listen
    );
    let mut stream = accept(&listener).await?;
    loop {
        // A device that lost its connection connects again while the old one
        // still looks alive, so a new connection always wins.
        stream = tokio::select! {
            ended = run.serve(stream) => {
                match ended {
                    Ok(()) => println!("asic_split: the ASIC left"),
                    Err(error) => println!("asic_split: {error}"),
                }
                accept(&listener).await?
            }
            next = accept(&listener) => next?,
        };
    }
}

async fn accept(listener: &TcpListener) -> ToolResult<TcpStream> {
    let (stream, address) = listener.accept().await.map_err(|source| ToolError::Io {
        context: "cannot accept the ASIC".to_string(),
        source,
    })?;
    println!("asic_split: {address} connected");
    Ok(stream)
}

/// The little-endian target that takes `difficulty` times 2^32 hashes.
fn target_of_difficulty(difficulty: f64) -> [u8; 32] {
    let mut bytes = [0; 32];
    // 65535 * 2^208 is difficulty 1. Its quotient has 53 good bits, which go
    // where the first of them belongs.
    let quotient = 65_535.0 / difficulty.max(f64::MIN_POSITIVE);
    let exponent = quotient.log2().floor() as i32 - 52;
    let mantissa = (quotient / 2f64.powi(exponent)) as u64;
    let lowest_bit = 208 + exponent;
    for bit in (0..64).filter(|bit| mantissa >> bit & 1 == 1) {
        let position = lowest_bit + bit;
        if (0..256).contains(&position) {
            bytes[position as usize / 8] |= 1 << (position % 8);
        }
        if position >= 256 {
            return [0xff; 32];
        }
    }
    bytes
}

/// One run: the miners, whose turn it is, and what was done.
struct Run<'a> {
    options: &'a SplitOptions,
    seats: Vec<Seat>,
    turns: Turns,
    record: Record,
    progress: Progress,
}

impl Run<'_> {
    /// Mine with the ASIC on `stream` until it leaves.
    async fn serve(&mut self, stream: TcpStream) -> ToolResult<()> {
        stream.set_nodelay(true).ok();
        let (read_half, mut writer) = stream.into_split();
        let mut lines = BufReader::new(read_half).lines();
        let mut device = Device::new(self.options.device_difficulty);
        let mut turn_ends = tokio::time::interval(self.options.turn);
        turn_ends.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut reports = tokio::time::interval(self.options.report_interval);
        reports.tick().await;
        let mut reported = Instant::now();
        let mut mining_for: Option<usize> = None;
        loop {
            tokio::select! {
                line = lines.next_line() => {
                    let Some(line) = line.map_err(device_failed)? else { return Ok(()) };
                    self.answer(&mut device, &line, &mut writer).await?;
                }
                _ = turn_ends.tick(), if device.is_ready() => {
                    mining_for = self.turns.next(|miner| self.seats[miner].has_job());
                    self.give_job(&mut device, mining_for, &mut writer).await?;
                }
                () = new_job(&mut self.seats, mining_for), if device.is_ready() => {
                    self.give_job(&mut device, mining_for, &mut writer).await?;
                }
                _ = reports.tick() => {
                    self.report(reported.elapsed())?;
                    reported = Instant::now();
                }
            }
        }
    }

    /// Answer one line from the device, and send on what it found.
    async fn answer(
        &mut self,
        device: &mut Device,
        line: &str,
        writer: &mut OwnedWriteHalf,
    ) -> ToolResult<()> {
        let answer = device.answer(line);
        for message in &answer.messages {
            if !message["error"].is_null() {
                self.progress.refused += 1;
                println!("asic_split: refused {line}: {}", message["error"]);
            }
            send(writer, message).await?;
        }
        match answer.found {
            Some((miner, solution)) => self.found(miner, solution),
            None => Ok(()),
        }
    }

    /// Record what the ASIC found for `miner`, and send it to the node if it
    /// is worth it.
    fn found(&mut self, miner: usize, solution: Solution) -> ToolResult<()> {
        self.progress.solutions += 1;
        self.record.write(&json!({
            "time": wall_clock::unix_seconds(),
            "found_by": miner,
            "hash": solution.hash.to_string(),
            "difficulty": solution.difficulty,
            "submitted": solution.worth_submitting,
        }))?;
        if solution.worth_submitting {
            self.progress.submitted += 1;
            self.seats[miner].submit(solution)?;
        }
        Ok(())
    }

    /// Give the device the job of `miner`, if there is one.
    async fn give_job(
        &mut self,
        device: &mut Device,
        miner: Option<usize>,
        writer: &mut OwnedWriteHalf,
    ) -> ToolResult<()> {
        let Some(miner) = miner else { return Ok(()) };
        let job: Option<CurrentJob> = self.seats[miner].job.borrow_and_update().clone();
        let Some(job) = job else { return Ok(()) };
        send(writer, &device.notify(miner, job)).await?;
        self.record.write(&json!({
            "time": wall_clock::unix_seconds(),
            "turn_of": miner,
        }))
    }

    /// Print what was done since the last report, and in all.
    fn report(&mut self, elapsed: Duration) -> ToolResult<()> {
        let hashes =
            self.progress.solutions as f64 * self.options.device_difficulty * HASHES_PER_DIFFICULTY;
        let (accepted, refused) = self.seats.iter().map(Seat::replies).fold(
            (0, 0),
            |(all_accepted, all_refused), (accepted, refused)| {
                (all_accepted + accepted, all_refused + refused)
            },
        );
        println!(
            "asic_split: {} {:.2} TH/s, {} solutions, {} not taken, {} submitted; in all {} accepted and {} refused by the nodes, {} of {} miners have a job",
            wall_clock::time_of_day(),
            hashes / elapsed.as_secs_f64().max(f64::EPSILON) / 1e12,
            self.progress.solutions,
            self.progress.refused,
            self.progress.submitted,
            accepted,
            refused,
            self.seats.iter().filter(|seat| seat.has_job()).count(),
            self.seats.len(),
        );
        self.progress = Progress::default();
        self.record.flush()
    }
}

/// Wait until the job of `miner` changes; for ever without a miner.
async fn new_job(seats: &mut [Seat], miner: Option<usize>) {
    match miner {
        Some(miner) if seats[miner].job.changed().await.is_ok() => {}
        _ => std::future::pending().await,
    }
}

/// Send `message` to the device as one line.
async fn send(writer: &mut OwnedWriteHalf, message: &Value) -> ToolResult<()> {
    writer
        .write_all(format!("{message}\n").as_bytes())
        .await
        .map_err(device_failed)
}

fn device_failed(source: std::io::Error) -> ToolError {
    ToolError::Io {
        context: "the ASIC's connection failed".to_string(),
        source,
    }
}
