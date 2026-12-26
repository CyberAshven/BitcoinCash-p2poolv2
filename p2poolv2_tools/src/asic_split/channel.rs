// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! One miner's connection to its node: one Stratum V2 extended channel.
//!
//! An extended channel gives the coinbase around the extranonce and the
//! merkle path, which is what a Stratum V1 device mines from. A standard
//! channel gives only the merkle root, which such a device cannot use.

use super::miners::Miner;
use crate::sv2_cpu_miner::wire::{self, Frame};
use crate::sv2_cpu_miner::work::{Job, JobBook, Work};
use crate::sv2_cpu_miner::{
    Event, bad, handle_on_any_channel, refused_channel, set_up_connection, string_field,
};
use crate::{ToolError, ToolResult};
use binary_sv2::{B032, Deserialize, U256};
use bitcoin::block::{Header, Version};
use bitcoin::hashes::{Hash, HashEngine, sha256d};
use bitcoin::{BlockHash, CompactTarget, Target, TxMerkleNode};
use mining_sv2::{
    MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB, MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
    MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS, MESSAGE_TYPE_OPEN_MINING_CHANNEL_ERROR,
    MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED, NewExtendedMiningJob, OpenExtendedMiningChannel,
    OpenExtendedMiningChannelSuccess, SubmitSharesExtended,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};

/// Bytes of the coinbase the tool and the device choose together.
pub(crate) const EXTRANONCE_SIZE: usize = 8;

/// Seconds to wait before connecting again.
const RECONNECT_DELAY: Duration = Duration::from_secs(5);

/// Pause between the first connections of two miners, so that a node does not
/// get all of them at once.
const CONNECT_SPACING: Duration = Duration::from_millis(20);

/// Limit on connecting and on the handshake.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// What gives an extended job's header its merkle root: the coinbase on both
/// sides of the extranonce, and the path from the coinbase to the root.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Coinbase {
    /// The job's coinbase prefix, then the channel's extranonce prefix.
    pub(crate) before_extranonce: Vec<u8>,
    pub(crate) after_extranonce: Vec<u8>,
    pub(crate) merkle_path: Vec<[u8; 32]>,
    pub(crate) version_rolling: bool,
}

impl Coinbase {
    /// The merkle root of the block whose coinbase carries `extranonce`.
    pub(crate) fn merkle_root(&self, extranonce: &[u8; EXTRANONCE_SIZE]) -> TxMerkleNode {
        let mut engine = sha256d::Hash::engine();
        engine.input(&self.before_extranonce);
        engine.input(extranonce);
        engine.input(&self.after_extranonce);
        let coinbase = sha256d::Hash::from_engine(engine);
        let root = self.merkle_path.iter().fold(coinbase, |left, right| {
            let mut engine = sha256d::Hash::engine();
            engine.input(left.as_byte_array());
            engine.input(right);
            sha256d::Hash::from_engine(engine)
        });
        TxMerkleNode::from_raw_hash(root)
    }
}

/// The job a miner has now, and where a solution of it goes.
#[derive(Clone, Debug)]
pub(crate) struct CurrentJob {
    pub(crate) work: Work<Arc<Coinbase>>,
    /// The miner's connections before this one. A job id means nothing on
    /// another connection.
    pub(crate) connection: u64,
    pub(crate) received: Instant,
}

impl CurrentJob {
    /// The header time to mine at now: the job's, and the seconds since.
    pub(crate) fn ntime(&self) -> u32 {
        let since = u32::try_from(self.received.elapsed().as_secs()).unwrap_or(u32::MAX);
        self.work.ntime.saturating_add(since)
    }

    /// The solution the device found on this job, if its header meets the
    /// channel's target or the network's.
    pub(crate) fn solution(
        &self,
        extranonce: [u8; EXTRANONCE_SIZE],
        version: u32,
        ntime: u32,
        nonce: u32,
    ) -> Solution {
        let header = Header {
            version: Version::from_consensus(version as i32),
            prev_blockhash: BlockHash::from_byte_array(self.work.prev_hash),
            merkle_root: self.work.merkle_root.merkle_root(&extranonce),
            time: ntime,
            bits: CompactTarget::from_consensus(self.work.nbits),
            nonce,
        };
        let hash = header.block_hash();
        Solution {
            connection: self.connection,
            channel_id: self.work.channel_id,
            job_id: self.work.job_id,
            extranonce,
            version,
            ntime,
            nonce,
            hash,
            difficulty: Target::from_le_bytes(hash.to_byte_array()).difficulty_float(),
            worth_submitting: self.work.judge(&header).worth_submitting(),
        }
    }
}

/// What the device found on one job.
#[derive(Clone, Debug)]
pub(crate) struct Solution {
    connection: u64,
    channel_id: u32,
    job_id: u32,
    extranonce: [u8; EXTRANONCE_SIZE],
    version: u32,
    ntime: u32,
    nonce: u32,
    pub(crate) hash: BlockHash,
    /// The difficulty the hash meets.
    pub(crate) difficulty: f64,
    /// The hash meets the channel's target or the network's.
    pub(crate) worth_submitting: bool,
}

/// A miner's place at the ASIC: the job it has now, and the way back to its
/// channel.
pub(crate) struct Seat {
    pub(crate) job: watch::Receiver<Option<CurrentJob>>,
    solutions: mpsc::UnboundedSender<Solution>,
    replies: Arc<Replies>,
}

/// What the node answered to a miner's solutions.
#[derive(Debug, Default)]
struct Replies {
    accepted: AtomicU64,
    refused: AtomicU64,
}

impl Seat {
    /// Keep a connection open for `miner` in a task of its own. The node
    /// learns that the miner makes `hashrate` hashes a second and submits
    /// nothing easier than `widest_target`, little-endian.
    pub(crate) fn open(miner: Miner, hashrate: f32, widest_target: [u8; 32]) -> Self {
        let (job_sender, job) = watch::channel(None);
        let (solutions, found) = mpsc::unbounded_channel();
        let replies = Arc::new(Replies::default());
        let channel = Channel {
            miner,
            hashrate,
            widest_target,
            job: job_sender,
            found,
            replies: Arc::clone(&replies),
        };
        tokio::spawn(channel.keep_open());
        Self {
            job,
            solutions,
            replies,
        }
    }

    pub(crate) fn has_job(&self) -> bool {
        self.job.borrow().is_some()
    }

    /// Send `solution` to the node.
    pub(crate) fn submit(&self, solution: Solution) -> ToolResult<()> {
        self.solutions
            .send(solution)
            .map_err(|_| ToolError::message("a miner's connection task ended"))
    }

    /// The solutions the node accepted and refused.
    pub(crate) fn replies(&self) -> (u64, u64) {
        (
            self.replies.accepted.load(Ordering::Relaxed),
            self.replies.refused.load(Ordering::Relaxed),
        )
    }
}

/// One miner's side of its connection.
struct Channel {
    miner: Miner,
    hashrate: f32,
    widest_target: [u8; 32],
    job: watch::Sender<Option<CurrentJob>>,
    found: mpsc::UnboundedReceiver<Solution>,
    replies: Arc<Replies>,
}

impl Channel {
    /// Connect again whenever the connection ends, until the seat is gone.
    async fn keep_open(mut self) {
        tokio::time::sleep(CONNECT_SPACING * self.miner.number).await;
        let mut connection = 0;
        while !self.job.is_closed() {
            if let Err(error) = self.mine(connection).await {
                eprintln!(
                    "asic_split: miner {} at {}: {error}; connecting again in {} s",
                    self.miner.number,
                    self.miner.pool.address,
                    RECONNECT_DELAY.as_secs()
                );
            }
            self.job.send_replace(None);
            connection += 1;
            tokio::time::sleep(RECONNECT_DELAY).await;
        }
    }

    /// Follow the node's jobs and send it the solutions of `connection` until
    /// the connection ends.
    async fn mine(&mut self, connection: u64) -> ToolResult<()> {
        let pool = &self.miner.pool;
        let (mut reader, mut writer) =
            wire::connect(&pool.address, pool.authority_public_key, CONNECT_TIMEOUT).await?;
        set_up_connection(&pool.address, "asic_split", &mut reader, &mut writer).await?;
        let channel = self.open_extended(&mut reader, &mut writer).await?;
        let mut book = JobBook::new(channel.channel_id, channel.target);
        let mut sequence_number = 0u32;
        loop {
            tokio::select! {
                frame = reader.next() => match channel.handle(frame?, &mut book)? {
                    Event::Work(work) => {
                        self.job.send_replace(work.map(|work| CurrentJob {
                            work,
                            connection,
                            received: Instant::now(),
                        }));
                    }
                    Event::Accepted(count) => {
                        self.replies.accepted.fetch_add(u64::from(count), Ordering::Relaxed);
                    }
                    Event::Rejected(code) => {
                        self.replies.refused.fetch_add(1, Ordering::Relaxed);
                        println!("asic_split: miner {} refused: {code}", self.miner.number);
                    }
                    Event::None => {}
                },
                solution = self.found.recv() => {
                    let Some(solution) = solution else { return Ok(()) };
                    if solution.connection == connection {
                        sequence_number = sequence_number.wrapping_add(1);
                        writer.send(submission(&solution, sequence_number)?).await?;
                    }
                }
            }
        }
    }

    /// Open the miner's extended channel.
    async fn open_extended(
        &self,
        reader: &mut wire::Reader,
        writer: &mut wire::Writer,
    ) -> ToolResult<ExtendedChannel> {
        writer
            .send(wire::encode(
                OpenExtendedMiningChannel {
                    request_id: 1,
                    user_identity: string_field(&self.miner.user_identity())?,
                    nominal_hash_rate: self.hashrate,
                    max_target: U256::new(&self.widest_target).map_err(bad)?,
                    min_extranonce_size: EXTRANONCE_SIZE as u16,
                },
                MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
                false,
            )?)
            .await?;
        loop {
            let mut frame = reader.next().await?;
            match (frame.extension_type, frame.message_type) {
                (0, MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS) => {
                    let success = OpenExtendedMiningChannelSuccess::from_bytes(&mut frame.payload)
                        .map_err(bad)?;
                    if usize::from(success.extranonce_size) != EXTRANONCE_SIZE {
                        return Err(ToolError::message(format!(
                            "the pool leaves {} bytes of extranonce, not {EXTRANONCE_SIZE}",
                            success.extranonce_size
                        )));
                    }
                    return Ok(ExtendedChannel {
                        channel_id: success.channel_id,
                        target: success.target.to_array(),
                        extranonce_prefix: success.extranonce_prefix.as_bytes().to_vec(),
                    });
                }
                (0, MESSAGE_TYPE_OPEN_MINING_CHANNEL_ERROR) => {
                    return Err(refused_channel(&mut frame.payload)?);
                }
                _ => {}
            }
        }
    }
}

/// An open extended channel, as the pool answered.
struct ExtendedChannel {
    channel_id: u32,
    target: [u8; 32],
    extranonce_prefix: Vec<u8>,
}

impl ExtendedChannel {
    /// Apply one message from the pool to `book`.
    fn handle(
        &self,
        mut frame: Frame,
        book: &mut JobBook<Arc<Coinbase>>,
    ) -> ToolResult<Event<Arc<Coinbase>>> {
        if (frame.extension_type, frame.message_type) != (0, MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB) {
            return handle_on_any_channel(frame, book);
        }
        let job = NewExtendedMiningJob::from_bytes(&mut frame.payload).map_err(bad)?;
        let prefix = job.coinbase_tx_prefix.as_bytes();
        let mut before_extranonce = Vec::with_capacity(prefix.len() + self.extranonce_prefix.len());
        before_extranonce.extend_from_slice(prefix);
        before_extranonce.extend_from_slice(&self.extranonce_prefix);
        Ok(Event::from_new_work(
            book.new_job(Job {
                job_id: job.job_id,
                version: job.version,
                merkle_root: Arc::new(Coinbase {
                    before_extranonce,
                    after_extranonce: job.coinbase_tx_suffix.as_bytes().to_vec(),
                    merkle_path: job
                        .merkle_path
                        .into_inner()
                        .into_iter()
                        .map(U256::to_array)
                        .collect(),
                    version_rolling: job.version_rolling_allowed,
                }),
                ntime_start: job.ntime_start.into_inner(),
            }),
        ))
    }
}

/// The `SubmitSharesExtended` frame for `solution`.
fn submission(solution: &Solution, sequence_number: u32) -> ToolResult<Vec<u8>> {
    wire::encode(
        SubmitSharesExtended {
            channel_id: solution.channel_id,
            sequence_number,
            job_id: solution.job_id,
            nonce: solution.nonce,
            ntime: solution.ntime,
            version: solution.version,
            extranonce: B032::new(&solution.extranonce).map_err(bad)?,
        },
        MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED,
        true,
    )
}
