// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! A Stratum V2 CPU miner for regtest and test networks.
//!
//! P2Pool takes miners over Stratum V2 only, so the miner that drives the
//! Docker regtest stack and its CI speaks Stratum V2 too. It opens one
//! standard channel, grinds the nonce of each job on the CPU and sends
//! `SubmitSharesStandard`. It talks plain text to a pool on the same
//! computer, and runs the Noise handshake when given the pool's authority
//! public key (`sv2_authority_public_key` in the pool's config).
//!
//! It submits every header whose hash meets the channel target (a share) or
//! the network target (a block): the pool sends a block to the node whatever
//! the channel target. On regtest almost every hash meets the network
//! target, so `max_submits_per_minute` paces submissions and with them the
//! chain, instead of one block per hash. A CPU on any public network finds
//! nothing in practice; this is a test tool, not a way to earn.

pub(crate) mod wire;
pub(crate) mod work;

use crate::{ToolError, ToolResult};
use binary_sv2::{Deserialize, Str0255, U256};
use common_messages_sv2::{
    MESSAGE_TYPE_SETUP_CONNECTION, MESSAGE_TYPE_SETUP_CONNECTION_ERROR,
    MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS, Protocol, SetupConnection, SetupConnectionError,
};
use mining_sv2::{
    CloseChannel, MESSAGE_TYPE_CLOSE_CHANNEL, MESSAGE_TYPE_MINING_SET_NEW_PREV_HASH,
    MESSAGE_TYPE_NEW_MINING_JOB, MESSAGE_TYPE_OPEN_MINING_CHANNEL_ERROR,
    MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL, MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL_SUCCESS,
    MESSAGE_TYPE_SET_TARGET, MESSAGE_TYPE_SUBMIT_SHARES_ERROR, MESSAGE_TYPE_SUBMIT_SHARES_STANDARD,
    MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS, NewMiningJob, OpenMiningChannelError,
    OpenStandardMiningChannel, OpenStandardMiningChannelSuccess, SetNewPrevHash, SetTarget,
    SubmitSharesError, SubmitSharesStandard, SubmitSharesSuccess,
};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use wire::{Frame, Reader, Writer};
use work::{Candidate, Job, JobBook, Tip, Work, grind};

/// Nonces a hashing thread tries between checks for new work.
const BATCH: u64 = 1 << 16;

/// One past the largest nonce.
const NONCE_SPACE: u64 = 1 << 32;

/// The widest target a miner may ask for: the pool chooses within it.
const MAXIMUM_TARGET: [u8; 32] = [0xff; 32];

/// How the miner connects and mines.
#[derive(Clone, Debug)]
pub struct MinerOptions {
    /// The pool's Stratum V2 address, `host:port`.
    pub pool: String,
    /// The channel's `user_identity`: `<payout address>.<worker>`, then the
    /// pool's options, such as `,p2p=<share chain address>`.
    pub user_identity: String,
    /// The pool's authority public key. `None` connects in plain text,
    /// which the pool allows only on loopback or a trusted network.
    pub authority_public_key: Option<[u8; 32]>,
    /// Hashing threads.
    pub threads: usize,
    /// Hashes per second announced when the channel opens; the pool sets
    /// the first channel target from it.
    pub nominal_hashrate: f32,
    /// Most submissions a minute, 0 for no limit.
    pub max_submits_per_minute: u32,
    /// Limit on connecting and on the handshake.
    pub connect_timeout: Duration,
    /// Time between hashrate lines.
    pub report_interval: Duration,
}

/// Mine until the connection ends; the caller reconnects.
pub async fn mine(options: &MinerOptions) -> ToolResult<()> {
    let (mut reader, mut writer) = wire::connect(
        &options.pool,
        options.authority_public_key,
        options.connect_timeout,
    )
    .await?;
    let (channel_id, target) = open_channel(options, &mut reader, &mut writer).await?;
    println!(
        "sv2_cpu_miner: channel {channel_id} open at {} ({})",
        options.pool,
        if options.authority_public_key.is_some() {
            "Noise"
        } else {
            "plain text"
        }
    );
    let (hashers, mut found) = Hashers::start(
        options.threads,
        submit_interval(options.max_submits_per_minute),
    );
    let result = run_channel(
        options,
        &mut reader,
        &mut writer,
        &hashers,
        &mut found,
        JobBook::new(channel_id, target),
    )
    .await;
    hashers.stop();
    result
}

/// The pause between submissions `max_submits_per_minute` allows.
pub(crate) fn submit_interval(max_submits_per_minute: u32) -> Option<Duration> {
    (max_submits_per_minute > 0).then(|| Duration::from_secs(60) / max_submits_per_minute)
}

/// Set up a connection to `pool` for the mining protocol, as `device_id`.
pub(crate) async fn set_up_connection(
    pool: &str,
    device_id: &str,
    reader: &mut Reader,
    writer: &mut Writer,
) -> ToolResult<()> {
    let (host, port) = split_host_port(pool);
    writer
        .send(wire::encode(
            SetupConnection {
                protocol: Protocol::MiningProtocol,
                min_version: 2,
                max_version: 2,
                flags: 0,
                endpoint_host: string_field(host)?,
                endpoint_port: port,
                vendor: string_field("p2poolv2")?,
                hardware_version: string_field("cpu")?,
                firmware: string_field(env!("CARGO_PKG_VERSION"))?,
                device_id: string_field(device_id)?,
            },
            MESSAGE_TYPE_SETUP_CONNECTION,
            false,
        )?)
        .await?;
    loop {
        let mut frame = reader.next().await?;
        match (frame.extension_type, frame.message_type) {
            (0, MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS) => return Ok(()),
            (0, MESSAGE_TYPE_SETUP_CONNECTION_ERROR) => {
                let error = SetupConnectionError::from_bytes(&mut frame.payload).map_err(bad)?;
                return Err(ToolError::message(format!(
                    "the pool refused the connection: {}",
                    error.error_code.as_utf8_or_hex()
                )));
            }
            _ => {}
        }
    }
}

/// `SetupConnection` for the mining protocol, then one standard channel.
/// Returns the channel id and its first target.
pub(crate) async fn open_channel(
    options: &MinerOptions,
    reader: &mut Reader,
    writer: &mut Writer,
) -> ToolResult<(u32, [u8; 32])> {
    set_up_connection(&options.pool, "sv2_cpu_miner", reader, writer).await?;
    writer
        .send(wire::encode(
            OpenStandardMiningChannel {
                request_id: 1,
                user_identity: string_field(&options.user_identity)?,
                nominal_hash_rate: options.nominal_hashrate,
                max_target: U256::new(&MAXIMUM_TARGET).map_err(bad)?,
            },
            MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL,
            false,
        )?)
        .await?;
    loop {
        let mut frame = reader.next().await?;
        match (frame.extension_type, frame.message_type) {
            (0, MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL_SUCCESS) => {
                let success = OpenStandardMiningChannelSuccess::from_bytes(&mut frame.payload)
                    .map_err(bad)?;
                return Ok((success.channel_id, success.target.to_array()));
            }
            (0, MESSAGE_TYPE_OPEN_MINING_CHANNEL_ERROR) => {
                return Err(refused_channel(&mut frame.payload)?);
            }
            _ => {}
        }
    }
}

/// The error an `OpenMiningChannel.Error` in `payload` tells.
pub(crate) fn refused_channel(payload: &mut [u8]) -> ToolResult<ToolError> {
    let error = OpenMiningChannelError::from_bytes(payload).map_err(bad)?;
    Ok(ToolError::message(format!(
        "the pool refused the channel: {}",
        error.error_code.as_utf8_or_hex()
    )))
}

/// Take the pool's messages and send the hashers' candidates until the
/// connection ends.
async fn run_channel(
    options: &MinerOptions,
    reader: &mut Reader,
    writer: &mut Writer,
    hashers: &Hashers,
    found: &mut mpsc::UnboundedReceiver<Candidate>,
    mut book: JobBook,
) -> ToolResult<()> {
    let mut report = tokio::time::interval(options.report_interval.max(Duration::from_secs(1)));
    report.tick().await;
    let mut last_report = (Instant::now(), 0u64);
    let mut sequence_number = 0u32;
    let mut accepted = 0u64;
    let mut rejected = 0u64;
    loop {
        tokio::select! {
            frame = reader.next() => {
                match handle(frame?, &mut book)? {
                    Event::Work(work) => hashers.publish(work),
                    Event::Accepted(count) => accepted += u64::from(count),
                    Event::Rejected(code) => {
                        rejected += 1;
                        println!("sv2_cpu_miner: share rejected: {code}");
                    }
                    Event::None => {}
                }
            }
            Some(candidate) = found.recv() => {
                sequence_number = sequence_number.wrapping_add(1);
                writer.send(submission(&candidate, sequence_number)?).await?;
                println!(
                    "sv2_cpu_miner: submitted job {} nonce {:#010x} ntime {}{}",
                    candidate.job_id,
                    candidate.nonce,
                    candidate.ntime,
                    match (candidate.verdict.share, candidate.verdict.block) {
                        (_, true) => " (meets the network target: a block)",
                        (true, false) => " (a share)",
                        (false, false) => "",
                    }
                );
            }
            _ = report.tick() => {
                let now = Instant::now();
                let hashes = hashers.shared.hashes.load(Ordering::Relaxed);
                let seconds = now.duration_since(last_report.0).as_secs_f64();
                println!(
                    "sv2_cpu_miner: {:.0} H/s, {accepted} accepted, {rejected} rejected",
                    (hashes - last_report.1) as f64 / seconds.max(f64::EPSILON)
                );
                last_report = (now, hashes);
            }
        }
    }
}

/// What one message from the pool changes.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Event<Root = [u8; 32]> {
    /// The work to grind changed; `None` idles the hashers.
    Work(Option<Work<Root>>),
    Accepted(u32),
    Rejected(String),
    None,
}

impl<Root> Event<Root> {
    /// What a message that made `work`, if any, changes. One that made none
    /// leaves the hashers at the work they have.
    pub(crate) fn from_new_work(work: Option<Work<Root>>) -> Self {
        match work {
            Some(work) => Event::Work(Some(work)),
            None => Event::None,
        }
    }
}

/// Apply one message from the pool to the `book` of a standard channel.
pub(crate) fn handle(mut frame: Frame, book: &mut JobBook) -> ToolResult<Event> {
    if (frame.extension_type, frame.message_type) != (0, MESSAGE_TYPE_NEW_MINING_JOB) {
        return handle_on_any_channel(frame, book);
    }
    let job = NewMiningJob::from_bytes(&mut frame.payload).map_err(bad)?;
    Ok(Event::from_new_work(book.new_job(Job {
        job_id: job.job_id,
        version: job.version,
        merkle_root: job.merkle_root.to_array(),
        ntime_start: job.ntime_start.into_inner(),
    })))
}

/// Apply one message from the pool that standard and extended channels get
/// alike: every one but a job.
pub(crate) fn handle_on_any_channel<Root: Clone>(
    mut frame: Frame,
    book: &mut JobBook<Root>,
) -> ToolResult<Event<Root>> {
    if frame.extension_type != 0 {
        return Ok(Event::None);
    }
    let payload = &mut frame.payload;
    Ok(match frame.message_type {
        MESSAGE_TYPE_MINING_SET_NEW_PREV_HASH => {
            let tip = SetNewPrevHash::from_bytes(payload).map_err(bad)?;
            Event::Work(book.new_tip(Tip {
                job_id: tip.job_id,
                prev_hash: tip.prev_hash.to_array(),
                ntime_start: tip.ntime_start,
                nbits: tip.nbits,
            }))
        }
        MESSAGE_TYPE_SET_TARGET => {
            let target = SetTarget::from_bytes(payload).map_err(bad)?;
            Event::from_new_work(book.set_target(target.target.to_array()))
        }
        MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS => {
            let success = SubmitSharesSuccess::from_bytes(payload).map_err(bad)?;
            Event::Accepted(success.new_submits_accepted_count)
        }
        MESSAGE_TYPE_SUBMIT_SHARES_ERROR => {
            let error = SubmitSharesError::from_bytes(payload).map_err(bad)?;
            Event::Rejected(error.error_code.as_utf8_or_hex())
        }
        MESSAGE_TYPE_CLOSE_CHANNEL => {
            let close = CloseChannel::from_bytes(payload).map_err(bad)?;
            return Err(ToolError::message(format!(
                "the pool closed channel {}: {}",
                close.channel_id,
                close.reason_code.as_utf8_or_hex()
            )));
        }
        _ => Event::None,
    })
}

/// The `SubmitSharesStandard` frame for `candidate`.
pub(crate) fn submission(candidate: &Candidate, sequence_number: u32) -> ToolResult<Vec<u8>> {
    wire::encode(
        SubmitSharesStandard {
            channel_id: candidate.channel_id,
            sequence_number,
            job_id: candidate.job_id,
            nonce: candidate.nonce,
            ntime: candidate.ntime,
            version: candidate.version,
        },
        MESSAGE_TYPE_SUBMIT_SHARES_STANDARD,
        true,
    )
}

fn split_host_port(address: &str) -> (&str, u16) {
    match address.rsplit_once(':') {
        Some((host, port)) => (
            host.trim_start_matches('[').trim_end_matches(']'),
            port.parse().unwrap_or(0),
        ),
        None => (address, 0),
    }
}

pub(crate) fn string_field(text: &str) -> ToolResult<Str0255<'_>> {
    Str0255::try_from(text).map_err(|error| {
        ToolError::message(format!("'{text}' does not fit in 255 bytes: {error:?}"))
    })
}

pub(crate) fn bad(error: binary_sv2::Error) -> ToolError {
    ToolError::message(format!("bad message from the pool: {error:?}"))
}

/// The hashing threads and what they share.
struct Hashers {
    shared: Arc<Shared>,
}

struct Shared {
    /// The generation and the work of that generation.
    work: Mutex<(u64, Option<Work>)>,
    changed: Condvar,
    generation: AtomicU64,
    stopped: AtomicBool,
    hashes: AtomicU64,
    /// When the next submission may go, with a pause between submissions.
    next_submit: Mutex<Instant>,
    submit_interval: Option<Duration>,
}

impl Hashers {
    /// Start `threads` hashing threads, idle until the first work. The
    /// receiver gets their candidates.
    fn start(
        threads: usize,
        submit_interval: Option<Duration>,
    ) -> (Self, mpsc::UnboundedReceiver<Candidate>) {
        let shared = Arc::new(Shared {
            work: Mutex::new((0, None)),
            changed: Condvar::new(),
            generation: AtomicU64::new(0),
            stopped: AtomicBool::new(false),
            hashes: AtomicU64::new(0),
            next_submit: Mutex::new(Instant::now()),
            submit_interval,
        });
        let (sender, receiver) = mpsc::unbounded_channel();
        let threads = threads.max(1) as u64;
        for index in 0..threads {
            let shared = Arc::clone(&shared);
            let sender = sender.clone();
            std::thread::spawn(move || hash_thread(&shared, index, threads, &sender));
        }
        (Self { shared }, receiver)
    }

    /// Hand every thread `work`, or idle them with `None`.
    fn publish(&self, work: Option<Work>) {
        let mut slot = self
            .shared
            .work
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        slot.0 += 1;
        slot.1 = work;
        self.shared.generation.store(slot.0, Ordering::Release);
        self.shared.changed.notify_all();
    }

    fn stop(&self) {
        let _slot = self
            .shared
            .work
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.shared.stopped.store(true, Ordering::Release);
        self.shared.changed.notify_all();
    }
}

impl Shared {
    fn current(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    /// Block until there is work newer than `seen`. `None` once stopped.
    fn wait_for_work(&self, seen: u64) -> Option<(u64, Work)> {
        let mut slot = self.work.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if self.stopped() {
                return None;
            }
            if let (generation, Some(work)) = *slot
                && generation != seen
            {
                return Some((generation, work));
            }
            slot = self
                .changed
                .wait(slot)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Wait for the next submission slot. False when the work of
    /// `generation` was replaced, or the miner stopped, before it came.
    fn wait_for_submit_slot(&self, generation: u64) -> bool {
        let Some(interval) = self.submit_interval else {
            return true;
        };
        loop {
            let wait = {
                let mut next = self
                    .next_submit
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let now = Instant::now();
                if now >= *next {
                    *next = now + interval;
                    return true;
                }
                (*next - now).min(Duration::from_millis(50))
            };
            std::thread::sleep(wait);
            if self.stopped() || self.current() != generation {
                return false;
            }
        }
    }
}

/// Thread `index` of `step` tries nonces `index`, `index + step`, ... of
/// the current work, rolling ntime forward one second when they run out.
fn hash_thread(shared: &Shared, index: u64, step: u64, found: &mpsc::UnboundedSender<Candidate>) {
    let mut seen = 0;
    while let Some((generation, work)) = shared.wait_for_work(seen) {
        seen = generation;
        let mut ntime = work.ntime;
        let mut nonce = index;
        while shared.current() == generation && !shared.stopped() {
            let end = nonce.saturating_add(BATCH * step).min(NONCE_SPACE);
            let (tried, candidate) = grind(&work, ntime, nonce, step, end);
            shared.hashes.fetch_add(tried, Ordering::Relaxed);
            nonce += tried * step;
            if let Some(candidate) = candidate {
                if !shared.wait_for_submit_slot(generation) {
                    break;
                }
                if found.send(candidate).is_err() {
                    return;
                }
            }
            if nonce >= NONCE_SPACE {
                ntime = ntime.wrapping_add(1);
                nonce = index;
            }
        }
    }
}

#[cfg(test)]
mod tests;
