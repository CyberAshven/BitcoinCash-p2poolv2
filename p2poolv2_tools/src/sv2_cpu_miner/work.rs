// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The jobs a standard channel receives and the header the miner grinds.
//!
//! A standard channel's job carries the block version and the merkle root;
//! `SetNewPrevHash` carries the previous block hash, nBits and the earliest
//! ntime. A job without an `ntime_start` is a future job: it waits for the
//! `SetNewPrevHash` that names it. A job with one mines on the current tip
//! at once.

use bitcoin::block::{Header, Version};
use bitcoin::hashes::Hash;
use bitcoin::{BlockHash, CompactTarget, Target, TxMerkleNode};
use std::collections::HashMap;

/// A job's own fields, as `NewMiningJob` gives them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Job {
    pub(crate) job_id: u32,
    pub(crate) version: u32,
    pub(crate) merkle_root: [u8; 32],
    /// `None` for a future job.
    pub(crate) ntime_start: Option<u32>,
}

/// The chain tip, as `SetNewPrevHash` gives it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Tip {
    pub(crate) job_id: u32,
    pub(crate) prev_hash: [u8; 32],
    pub(crate) ntime_start: u32,
    pub(crate) nbits: u32,
}

/// Everything needed to grind one job.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Work {
    pub(crate) channel_id: u32,
    pub(crate) job_id: u32,
    pub(crate) version: u32,
    pub(crate) prev_hash: [u8; 32],
    pub(crate) merkle_root: [u8; 32],
    pub(crate) ntime: u32,
    pub(crate) nbits: u32,
    /// The channel target, little-endian as SV2 sends it.
    pub(crate) target: [u8; 32],
}

impl Work {
    /// The block header at `ntime` and `nonce`.
    pub(crate) fn header(&self, ntime: u32, nonce: u32) -> Header {
        Header {
            version: Version::from_consensus(self.version as i32),
            prev_blockhash: BlockHash::from_byte_array(self.prev_hash),
            merkle_root: TxMerkleNode::from_byte_array(self.merkle_root),
            time: ntime,
            bits: CompactTarget::from_consensus(self.nbits),
            nonce,
        }
    }

    /// What a header's hash meets: the channel target (a share), the
    /// network target (a block), both or neither.
    pub(crate) fn judge(&self, header: &Header) -> Verdict {
        let hash = header.block_hash();
        Verdict {
            share: Target::from_le_bytes(self.target).is_met_by(hash),
            block: header.target().is_met_by(hash),
        }
    }
}

/// What one header's hash meets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Verdict {
    pub(crate) share: bool,
    pub(crate) block: bool,
}

impl Verdict {
    /// Worth submitting: the pool credits a share, or sends a block to the
    /// node whatever the channel target.
    pub(crate) fn worth_submitting(self) -> bool {
        self.share || self.block
    }
}

/// A header worth submitting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Candidate {
    pub(crate) channel_id: u32,
    pub(crate) job_id: u32,
    pub(crate) version: u32,
    pub(crate) ntime: u32,
    pub(crate) nonce: u32,
    pub(crate) verdict: Verdict,
}

/// Grind the nonces `first`, `first + step`, ... up to `end` (exclusive) of
/// `work` at `ntime`. Returns the hashes tried and the first candidate,
/// after which the next nonce to try is the candidate's plus `step`.
pub(crate) fn grind(
    work: &Work,
    ntime: u32,
    first: u64,
    step: u64,
    end: u64,
) -> (u64, Option<Candidate>) {
    let mut header = work.header(ntime, first as u32);
    let mut nonce = first;
    let mut tried = 0;
    while nonce < end {
        header.nonce = nonce as u32;
        tried += 1;
        let verdict = work.judge(&header);
        if verdict.worth_submitting() {
            return (
                tried,
                Some(Candidate {
                    channel_id: work.channel_id,
                    job_id: work.job_id,
                    version: work.version,
                    ntime,
                    nonce: header.nonce,
                    verdict,
                }),
            );
        }
        nonce += step;
    }
    (tried, None)
}

/// The jobs and tip of one standard channel, and the work they make.
#[derive(Debug)]
pub(crate) struct JobBook {
    channel_id: u32,
    target: [u8; 32],
    jobs: HashMap<u32, Job>,
    tip: Option<Tip>,
    current: Option<Work>,
}

impl JobBook {
    pub(crate) fn new(channel_id: u32, target: [u8; 32]) -> Self {
        Self {
            channel_id,
            target,
            jobs: HashMap::new(),
            tip: None,
            current: None,
        }
    }

    /// The work to grind now, if any.
    #[cfg(test)]
    pub(crate) fn current(&self) -> Option<Work> {
        self.current
    }

    /// Record `job`. A job with an `ntime_start` on a known tip becomes the
    /// work; a future job waits for its tip. Returns new work.
    pub(crate) fn new_job(&mut self, job: Job) -> Option<Work> {
        self.jobs.insert(job.job_id, job);
        let (Some(ntime), Some(tip)) = (job.ntime_start, self.tip) else {
            return None;
        };
        self.set_current(job, tip, ntime)
    }

    /// Move to `tip`. The job it names becomes the work, and every other
    /// job, built on the old tip, is dropped. Returns new work, or `None`
    /// when the job it names never came: the miner then idles until a job
    /// on this tip arrives.
    pub(crate) fn new_tip(&mut self, tip: Tip) -> Option<Work> {
        self.tip = Some(tip);
        self.jobs.retain(|job_id, _| *job_id == tip.job_id);
        match self.jobs.get(&tip.job_id).copied() {
            Some(job) => self.set_current(job, tip, tip.ntime_start),
            None => {
                self.current = None;
                None
            }
        }
    }

    /// Change the channel target. Returns the current work at the new
    /// target.
    pub(crate) fn set_target(&mut self, target: [u8; 32]) -> Option<Work> {
        self.target = target;
        let work = self.current.as_mut()?;
        work.target = target;
        Some(*work)
    }

    fn set_current(&mut self, job: Job, tip: Tip, ntime: u32) -> Option<Work> {
        let work = Work {
            channel_id: self.channel_id,
            job_id: job.job_id,
            version: job.version,
            prev_hash: tip.prev_hash,
            merkle_root: job.merkle_root,
            ntime,
            nbits: tip.nbits,
            target: self.target,
        };
        self.current = Some(work);
        Some(work)
    }
}
