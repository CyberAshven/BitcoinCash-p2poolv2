// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Stratum V2 Mining Protocol channels for a local miner.
//!
//! A channel reuses the SV1 machinery: its [`Session`] holds the extranonce
//! prefix, the miner identity and vardiff; each template becomes a tracker
//! job built by [`insert_miner_job`]; and a valid submission goes through the
//! same block submission and share-chain emission as an SV1 `mining.submit`.
//!
//! The coinbase this pool builds is `coinbase1 | enonce1 (4) | enonce2 (8) |
//! coinbase2`. An extended channel is given enonce1 as its extranonce prefix
//! and rolls the 8 enonce2 bytes itself; a standard channel is given all 12
//! bytes and mines the merkle root the pool computes from them.
//!
//! The channel's `user_identity` carries what an SV1 miner sends as username
//! and password: `<address>.<worker>`, then optionally a separator (comma,
//! space, tab or semicolon) and options in the SV1 password format. The
//! address is the miner's payout address. `p2p=<share address>` names the
//! owner of the channel's shares, with the SV1 rules: a share address the
//! node configures owns every share and a different `p2p=` is refused, and
//! without either a P2Poolv2 node refuses the channel. For example
//! `bchtest:qq...,p2p=tp2pool...` on chipnet.
//!
//! A connection that negotiated Worker-Specific Hashrate Tracking
//! (`0x0002`) may name the machine behind each share of an extended channel,
//! in a TLV field after `SubmitSharesExtended`. A proxy that aggregates many
//! devices into one channel then shows each of them in this node's metrics
//! and dashboard, as SV1 workers are. Only the worker label changes: the
//! channel's payout address and share owner still own the share. Like every
//! worker name, it stays on this node: `SimplePplnsShare` skips it when
//! serialized, and no share-chain message carries it. The miner's side
//! decides: the node grants the extension when asked and never requires it.

use super::custom_job::validate_custom_job;
use super::large_templates::{
    ChunkSequences, ConsensusBounds, MAX_CORE_FIELD, MAX_OPEN_COINBASE_SEQUENCES,
    NEW_EXTENDED_MINING_JOB_COINBASE_SUFFIX, NewExtendedMiningJobCoinbaseSuffix,
    SetCustomMiningJobCoinbaseOutputs, chunk_frames, coinbase_chunk_cap, large_templates_frame,
    rebuilt_field,
};
use super::longer_jobs::{ChannelLongerJobs, HoldDecision, LongerJobsTransition, TemplateMark};
use super::old_jobs::{BEHIND_AFTER, JobAnswer, JobAnswers, JobParents};
use super::payout_outputs::PayoutIdentity;
use super::printable::{check_printable, is_printable};
use super::session::DeclaredJob;
use super::session::{encode_extension_frame, encode_frame, string_field};
use crate::accounting::payout::simple_pplns::SimplePplnsShare;
use crate::accounting::stats::metrics::{HASHES_PER_DIFFICULTY, MetricsHandle};
use crate::config::{BitcoinCashNetwork, Chain, PoolMode};
use crate::shares::band::JobBand;
use crate::shares::coinbase_limit::CoinbaseLimit;
use crate::stratum::difficulty_adjuster::{
    DifficultyAdjuster, DifficultyAdjusterTrait, TARGET_DRR,
};
use crate::stratum::merge_disclosure::{
    JOB_LEAVES, MERGE_DISCLOSURE_EXTENSION, WIN_PROOF, job_leaves_payload, win_proof_payload,
};
use crate::stratum::parse_password::{
    donation_percent, extract_string_value, log_unknown_options, parse_password,
    resolve_miner_coinbase_limit, resolve_miner_donation, resolve_miner_payout_level,
    split_user_identity, takes_coinbase_limit,
};
use crate::stratum::pool_share::{
    PoolShare, emit_pool_share, get_true_difficulty, submit_found_block, submit_pushed_block,
};
use crate::stratum::server::StratumContext;
use crate::stratum::session::Session;
use crate::stratum::share_address::{resolve_cash_share, resolve_share_address};
use crate::stratum::validate_username;
use crate::stratum::work::band_policy::miner_job_band;
use crate::stratum::work::coinbase_tag::check_declared_coinbase_tag;
use crate::stratum::work::difficulty::validate::build_coinbase_from_components;
use crate::stratum::work::level_policy::session_payout_level;
use crate::stratum::work::merge_tokens::MinerTokenJob;
use crate::stratum::work::prepared_notify::{PreparedNotifyParams, insert_miner_job};
use crate::stratum::work::tracker::{HeldJob, JobDetails};
use binary_sv2::{B032, B064K, Deserialize, GetSize, Seq0255, Sv2Option, U256};
use bitcoin::block::{Header, Version};
use bitcoin::hashes::Hash;
use bitcoin::{Block, BlockHash, CompactTarget, Network, Target, TxMerkleNode};
use bitcoindrpc::BitcoindRpcError;
use mining_sv2::{
    CloseChannel, ERROR_CODE_OPEN_MINING_CHANNEL_CHANNEL_CAPACITY_EXHAUSTED,
    ERROR_CODE_OPEN_MINING_CHANNEL_MAX_TARGET_OUT_OF_RANGE,
    ERROR_CODE_SET_CUSTOM_MINING_JOB_STALE_CHAIN_TIP, ERROR_CODE_SUBMIT_SHARES_BAD_EXTRANONCE_SIZE,
    ERROR_CODE_SUBMIT_SHARES_INVALID_NON_ROLLABLE_VERSION_BIT,
    ERROR_CODE_SUBMIT_SHARES_INVALID_SHARE, ERROR_CODE_UPDATE_CHANNEL_MAX_TARGET_OUT_OF_RANGE,
    MESSAGE_TYPE_CLOSE_CHANNEL, MESSAGE_TYPE_MINING_SET_NEW_PREV_HASH,
    MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB, MESSAGE_TYPE_NEW_MINING_JOB,
    MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL, MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS,
    MESSAGE_TYPE_OPEN_MINING_CHANNEL_ERROR, MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL,
    MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL_SUCCESS, MESSAGE_TYPE_SET_CUSTOM_MINING_JOB_ERROR,
    MESSAGE_TYPE_SET_CUSTOM_MINING_JOB_SUCCESS, MESSAGE_TYPE_SET_TARGET,
    MESSAGE_TYPE_SUBMIT_SHARES_ERROR, MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED,
    MESSAGE_TYPE_SUBMIT_SHARES_STANDARD, MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS,
    MESSAGE_TYPE_UPDATE_CHANNEL, MESSAGE_TYPE_UPDATE_CHANNEL_ERROR, NewExtendedMiningJob,
    NewMiningJob, OpenExtendedMiningChannel, OpenExtendedMiningChannelSuccess,
    OpenMiningChannelError, OpenStandardMiningChannel, OpenStandardMiningChannelSuccess,
    SetCustomMiningJob, SetCustomMiningJobError, SetCustomMiningJobSuccess, SetNewPrevHash,
    SetTarget, SubmitSharesError, SubmitSharesExtended, SubmitSharesStandard, SubmitSharesSuccess,
    UpdateChannel, UpdateChannelError,
};
use p2poolv2_wallet::payout_address::PayoutAddress;
use p2poolv2_wallet::share_owner::ShareOwner;
use std::collections::{BTreeMap, BTreeSet};
use std::iter;
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tokio::time::{Instant, timeout};
use tracing::{debug, error, info, warn};

/// Bytes of extranonce a miner rolls on an extended channel (SV1 enonce2).
pub const EXTRANONCE_SIZE: u16 = 8;

/// The pool's own jobs a channel remembers; older ones are dropped. A
/// channel gets one at every share-chain move, not only at a new template,
/// so on a pool whose share chain moves every few seconds this many last
/// about two minutes. A dropped job leaves the tracker too ([`HeldJob`]).
const MAX_CHANNEL_JOBS: usize = 32;

/// Declared jobs (`SetCustomMiningJob`) a channel remembers, counted apart
/// from the pool's own: a channel that mines a declared job still gets the
/// pool's job at every share-chain move, and those must not push out the
/// job its miner works on. A declared job stays until eight newer declared
/// jobs, until its Bitcoin Cash parent is two blocks back
/// ([`Channel::move_to_tip`]), or until the tracker drops it.
const MAX_DECLARED_CHANNEL_JOBS: usize = 8;

/// The most bytes `NewExtendedMiningJob` carries in its coinbase prefix and
/// in its suffix: each is a `B0_64K` field in the SV2 specification. On a
/// connection that negotiated the large templates extension (`0x4C54`) a
/// longer suffix goes ahead of the job in `NewExtendedMiningJob.CoinbaseSuffix`
/// (`0x07`) chunks; the prefix has no chunk message.
const MAX_EXTENDED_JOB_COINBASE_PART: usize = MAX_CORE_FIELD;

/// Bytes of a declared coinbase around its `coinbase_prefix` and its
/// outputs: version (4), input count (1), outpoint (36), scriptSig length
/// (1), the extranonce ([`EXTRANONCE_SIZE`]), sequence (4) and lock time
/// (4). What is left of `max_coinbase_size` bounds the outputs that
/// `SetCustomMiningJob.CoinbaseOutputs` chunks rebuild.
const DECLARED_COINBASE_FRAME: u64 = 4 + 1 + 36 + 1 + EXTRANONCE_SIZE as u64 + 4 + 4;

/// The error code of an extended channel whose coinbase does not fit its
/// jobs: in `OpenMiningChannel.Error` when it opens, and as the
/// `reason_code` of the `CloseChannel` that closes it later.
const ERROR_CODE_COINBASE_TOO_LARGE: &str = "coinbase-too-large";

/// Refuse a job whose coinbase an extended channel cannot carry.
///
/// A Bitcoin Cash coinbase that pays every miner directly may reach BCH's
/// 1,000,000-byte transaction limit, but an extended job carries the bytes
/// after the extranonce in one `B0_64K` field, about 1,900 P2PKH payouts.
/// On a connection that negotiated the large templates extension
/// (`large_templates`) a longer suffix travels in `0x07` chunks, so only
/// the prefix is bounded. Without it such a job is refused for the channel
/// with this error rather than sent truncated or malformed, and the channel
/// is closed with [`ERROR_CODE_COINBASE_TOO_LARGE`]
/// ([`MiningChannels::on_template`]). Standard channels are header-only and
/// never carry the coinbase, so they keep working; a share-chain rule is
/// not involved.
fn check_extended_job_fits(
    prefix_length: usize,
    suffix_length: usize,
    large_templates: bool,
) -> Result<(), String> {
    if prefix_length > MAX_EXTENDED_JOB_COINBASE_PART
        || (suffix_length > MAX_EXTENDED_JOB_COINBASE_PART && !large_templates)
    {
        return Err(format!(
            "the coinbase does not fit an SV2 extended job: its prefix is {prefix_length} and its \
             suffix {suffix_length} bytes, at most {MAX_EXTENDED_JOB_COINBASE_PART} each without \
             the large templates extension (0x4C54); a standard channel can mine it"
        ));
    }
    Ok(())
}

/// Channels one connection may open. Every template builds a job per
/// channel, so an unbounded count would let one client make the node do
/// unbounded work; a proxy aggregating many devices uses extended channels.
pub const MAX_CHANNELS_PER_CONNECTION: usize = 32;

/// The Stratum V2 extension Worker-Specific Hashrate Tracking (`0x0002`): a
/// `SubmitSharesExtended` names the worker behind its share in a TLV field.
pub const WORKER_TRACKING_EXTENSION: u16 = 0x0002;

/// The extension's TLV field type of the share's `user_identity`.
const USER_IDENTITY_FIELD: u8 = 0x01;

/// The longest `user_identity` the extension allows, in bytes.
const MAX_USER_IDENTITY_FIELD_LENGTH: usize = 32;

/// A TLV field's header: its extension type (`U16`), field type (`U8`) and
/// value length (`U16`).
const TLV_HEADER_LENGTH: usize = 5;

/// Worker names one channel's shares may bring. Each one is a worker in this
/// node's metrics until the channel closes, so past this many a share with a
/// new name counts as the channel's own worker, and one client cannot grow
/// the metrics without bound. A proxy with more machines opens more channels.
const MAX_WORKER_NAMES_PER_CHANNEL: usize = 1024;

/// Message types this module handles.
pub fn is_mining_channel_message(message_type: u8) -> bool {
    matches!(
        message_type,
        MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL
            | MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL
            | MESSAGE_TYPE_SUBMIT_SHARES_STANDARD
            | MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED
            | MESSAGE_TYPE_UPDATE_CHANNEL
            | MESSAGE_TYPE_CLOSE_CHANNEL
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChannelKind {
    /// The pool fixes all 12 extranonce bytes and sends merkle roots.
    Standard,
    /// The miner rolls the 8 enonce2 bytes and builds the coinbase.
    Extended,
}

struct ChannelJob {
    /// The job in the tracker, which it leaves with this record.
    held: HeldJob,
    target: Target,
    difficulty: u64,
    /// Parent and nbits the job builds on.
    tip: (BlockHash, u32),
    /// The client declared the job (`SetCustomMiningJob`); the pool's own
    /// jobs are not declared. Each kind has its own limit.
    declared: bool,
    /// The merkle root a standard channel's device was given for this job,
    /// which every share it sends back is on. `None` on an extended channel,
    /// where the root moves with the miner's extranonce.
    merkle_root: Option<TxMerkleNode>,
}

struct Channel {
    kind: ChannelKind,
    session: Session<DifficultyAdjuster>,
    /// enonce2 for a standard channel; unused on an extended one.
    standard_enonce2: [u8; 8],
    /// Easiest target the device accepts, from its latest open/update request.
    max_target: Target,
    /// Active jobs retain the target and credit assigned before hashing
    /// started, until a hash at an easier one eases them (`Channel::credit`).
    jobs: BTreeMap<u32, ChannelJob>,
    next_job_id: u32,
    /// Parent and nbits of the channel's latest `SetNewPrevHash`. The jobs
    /// carry no nbits, so new bits on the same parent need a new one too.
    last_tip: Option<(BlockHash, u32)>,
    /// Worker names, other than the channel's own, that its accepted shares
    /// brought with Worker-Specific Hashrate Tracking. Each one is a worker
    /// of the channel's payout address in the node's metrics until the
    /// channel closes.
    worker_names: BTreeSet<String>,
    /// A declared job of the channel carried no coinbase tag of this share
    /// chain and the warning is logged; later ones are logged at debug.
    tag_warned: bool,
    /// Which of the channel's jobs its submissions belong to.
    answers: JobAnswers,
    /// Per-channel pause detection and longer-job holding state.
    longer_jobs: ChannelLongerJobs,
}

impl Channel {
    /// The worker a share on this channel counts under: `named`, the name
    /// its Worker-Specific Hashrate Tracking field gives, or the channel's
    /// own worker without one. A name the channel has not seen yet counts as
    /// its own worker once it has [`MAX_WORKER_NAMES_PER_CHANNEL`] names.
    fn share_worker_name(&self, named: Option<&str>) -> String {
        match named {
            Some(name)
                if self.worker_names.contains(name)
                    || self.worker_names.len() < MAX_WORKER_NAMES_PER_CHANNEL =>
            {
                name.to_string()
            }
            _ => self.session.workername.clone().unwrap_or_default(),
        }
    }

    /// Make `workername`, the worker of a share the channel accepted, a
    /// worker of the channel's payout address in `metrics` the first time a
    /// share brings it, as an SV1 worker becomes one on `mining.authorize`.
    /// The channel's own worker became one when the channel opened, and
    /// [`MiningChannels::close_channel`] marks them all inactive.
    async fn authorize_named_worker(&mut self, workername: &str, metrics: &MetricsHandle) {
        if self.session.workername.as_deref().unwrap_or_default() == workername
            || self.worker_names.contains(workername)
        {
            return;
        }
        if let Err(metrics_error) = metrics
            .increment_worker_count(
                self.session.btcaddress.clone().unwrap_or_default(),
                workername.to_string(),
            )
            .await
        {
            error!("Failed to record SV2 worker {workername}: {metrics_error}");
        }
        self.worker_names.insert(workername.to_string());
    }

    /// Move the channel to `tip`, and return whether it is new.
    ///
    /// On a new tip the jobs of the tip it leaves stay valid, and older ones
    /// go. A share on the previous BCH block is still paid on the share
    /// chain, which takes shares one block off the paying share's chain
    /// (`bch-prev-1off`), and the share that found the block that moved the
    /// tip arrives after it: a Job Declaration client's `PushSolution`, or
    /// BCHN's ZMQ notification, can bring the new template first.
    fn move_to_tip(&mut self, tip: (BlockHash, u32)) -> bool {
        if self.last_tip == Some(tip) {
            return false;
        }
        let previous = self.last_tip;
        self.jobs.retain(|_, job| Some(job.tip) == previous);
        self.last_tip = Some(tip);
        true
    }

    /// Why this channel is closed instead of being given a job for
    /// `prepared`: it is an extended channel, and its coinbase, with the
    /// donation the channel chose, does not fit an extended job.
    ///
    /// `None` when the job fits, on a standard channel, and on a channel
    /// whose miner mines a job it declared on the parent of the template:
    /// that miner hashes its own coinbase, so only the job the pool builds
    /// is skipped for it. A donation the params cannot carry fails the job
    /// itself, in [`MiningChannels::job_frames`].
    fn outgrown_by(
        &self,
        prepared: &PreparedNotifyParams,
        large_templates: bool,
    ) -> Option<String> {
        if self.kind != ChannelKind::Extended {
            return None;
        }
        let miner_prepared = prepared
            .for_login(
                self.session.donation,
                self.session.parsed_address.as_ref(),
                self.session.coinbase_limit,
            )
            .ok()?;
        let (prefix_length, suffix_length) = miner_prepared
            .as_deref()
            .unwrap_or(prepared)
            .coinbase_part_lengths();
        let reason =
            check_extended_job_fits(prefix_length, suffix_length, large_templates).err()?;
        let parent = BlockHash::from_str(&prepared.template().previousblockhash).ok();
        let mines_declared_job = self
            .jobs
            .values()
            .any(|job| job.declared && Some(job.tip.0) == parent);
        (!mines_declared_job).then_some(reason)
    }

    /// Hold the session at the difficulty from which `prepared` pays its
    /// miner (`PreparedNotifyParams::session_ceiling_difficulty`), and return
    /// the `SetTarget` for channel `channel_id`, which is this one, when that
    /// moved it. The next job inserted has the new target, so the caller
    /// sends the frame ahead of it.
    ///
    /// `job_band` is the band of the pool's own job. A channel with a
    /// declared job is held as if the pool's job were at the minimum too: a
    /// declared job always is, and it is the one its miner works on.
    fn hold_difficulty(
        &mut self,
        channel_id: u32,
        mode: PoolMode,
        prepared: &PreparedNotifyParams,
        job_band: Option<JobBand>,
        miner_hashrate: Option<f64>,
    ) -> Result<Option<Vec<u8>>, String> {
        let has_declared_job = self.jobs.values().any(|job| job.declared);
        let ceiling = job_share_difficulty_ceiling(
            mode,
            prepared.session_ceiling_difficulty(
                job_band.filter(|_| !has_declared_job),
                self.session
                    .settled_hashrate(miner_hashrate, SystemTime::now()),
            ),
        );
        self.session
            .hold_share_difficulty_ceiling(ceiling)
            .map(|_| self.set_target_frame(channel_id))
            .transpose()
    }

    /// The `SetTarget` that tells the client of channel `channel_id`, which
    /// is this one, the target its jobs have from now on.
    fn set_target_frame(&self, channel_id: u32) -> Result<Vec<u8>, String> {
        encode_frame(
            SetTarget {
                channel_id,
                target: u256(&self.current_target().to_le_bytes())?,
            },
            MESSAGE_TYPE_SET_TARGET,
        )
    }

    /// The target of a job given out now: the session's difficulty, never
    /// easier than the device accepts.
    fn current_target(&self) -> Target {
        target_for_difficulty(self.session.difficulty_adjuster.get_current_difficulty())
            .min(self.max_target)
    }

    /// The difficulty `block_hash`, handed in on job `job_id`, is credited at,
    /// or `None` when it is refused.
    ///
    /// That is the difficulty of the job. A hash that misses the job's target
    /// and meets the easier one the channel has now eases the job to it: a
    /// `SetTarget` is for the jobs after it, but some clients go by it at
    /// once, and end the connection when their shares are refused. Such a
    /// client hands in every hash that meets the easier target, so from then
    /// on all of them count at its difficulty. Counting some at the harder
    /// one as well would measure the miner at up to twice its hash rate.
    fn credit(&mut self, job_id: u32, block_hash: BlockHash) -> Option<u64> {
        let current_target = self.current_target();
        let job = self.jobs.get_mut(&job_id)?;
        if !job.target.is_met_by(block_hash) && current_target.is_met_by(block_hash) {
            job.target = current_target;
            job.difficulty = whole_difficulty(current_target);
        }
        job.target.is_met_by(block_hash).then_some(job.difficulty)
    }

    /// The size of `job`'s coinbase when this miner could get a shorter one
    /// with `max-coinbase=`. `takes_limit` says whether the node takes the
    /// option. A standard channel is not shown the coinbase, a login or a
    /// Job Declaration token with a limit has it already, and no limit is
    /// under 500 bytes.
    fn coinbase_to_shorten(&self, job: &JobDetails, takes_limit: bool) -> Option<u64> {
        let has_limit = !self.session.coinbase_limit.is_none()
            || job
                .share_commitment
                .as_ref()
                .is_some_and(|commitment| !commitment.coinbase_limit.is_none());
        let could_ask = takes_limit && self.kind == ChannelKind::Extended && !has_limit;
        let coinbase_size = job.coinbase_size();
        (could_ask && coinbase_size > CoinbaseLimit::SMALLEST_BYTES).then_some(coinbase_size as u64)
    }

    /// Note which job a submission belongs to. A miner that goes on with an
    /// old one is logged once and shown with its worker, until it answers a
    /// newer job or the channel closes.
    async fn watch_answers(&mut self, job_id: u32, metrics: &MetricsHandle) {
        if !self.issued(job_id) {
            return;
        }
        let Some(answer) = self.answers.answered(job_id) else {
            return;
        };
        let address = self.session.btcaddress.clone().unwrap_or_default();
        let worker = self.session.workername.clone().unwrap_or_default();
        let _ = match answer {
            JobAnswer::Behind(on_old_jobs) => {
                let hint = on_old_jobs
                    .coinbase_size
                    .map(|bytes| {
                        format!(
                            ". The newest job has a coinbase of {bytes} bytes: a device that \
                             cannot read that many needs max-coinbase= in its login \
                             (docs/miner-options.md)"
                        )
                    })
                    .unwrap_or_default();
                warn!(
                    "Worker '{worker}' of {address} still works on an old job {} seconds after the \
                     chain moved on: its shares no longer count, and soon none of its work \
                     will{hint}",
                    BEHIND_AFTER.as_secs()
                );
                metrics
                    .worker_fell_behind(address, worker, on_old_jobs)
                    .await
            }
            JobAnswer::CaughtUp(on_old_jobs) => {
                info!("Worker '{worker}' of {address} takes up new jobs again");
                metrics.worker_caught_up(address, worker, on_old_jobs).await
            }
        };
    }

    /// Whether this channel gave out `job_id`, now or before. Ids count up
    /// from 1 and wrap, so one issued less than half the id space ago is
    /// behind `next_job_id`.
    fn issued(&self, job_id: u32) -> bool {
        let age = self.next_job_id.wrapping_sub(job_id);
        age != 0 && age <= u32::MAX / 2
    }

    /// Remember a job and return its id. `declared` says whether the client
    /// declared it or it is the pool's own, and `merkle_root` is the one a
    /// standard channel is given.
    ///
    /// The pool's own jobs are kept up to [`MAX_CHANNEL_JOBS`] and declared
    /// ones up to [`MAX_DECLARED_CHANNEL_JOBS`]. Past its limit the oldest
    /// job of the same kind goes, so neither kind pushes out the other.
    fn insert_job(
        &mut self,
        held: HeldJob,
        tip: (BlockHash, u32),
        declared: bool,
        merkle_root: Option<TxMerkleNode>,
    ) -> u32 {
        let job_id = self.next_job_id;
        self.next_job_id = self.next_job_id.wrapping_add(1);
        let target = self.current_target();
        self.jobs.insert(
            job_id,
            ChannelJob {
                held,
                target,
                difficulty: whole_difficulty(target),
                tip,
                declared,
                merkle_root,
            },
        );
        let limit = if declared {
            MAX_DECLARED_CHANNEL_JOBS
        } else {
            MAX_CHANNEL_JOBS
        };
        let same_kind: Vec<u32> = self
            .jobs
            .iter()
            .filter(|(_, job)| job.declared == declared)
            .map(|(job_id, _)| *job_id)
            .collect();
        for oldest in same_kind.iter().take(same_kind.len().saturating_sub(limit)) {
            self.jobs.remove(oldest);
        }
        job_id
    }
}

/// The mining channels of one SV2 connection.
pub struct MiningChannels {
    ctx: StratumContext,
    version_mask: i32,
    channels: BTreeMap<u32, Channel>,
    next_channel_id: u32,
    /// The connection negotiated the merge-mining disclosure extension
    /// (`0x4D4D`): its channels get each job's token leaves and each win's
    /// proof (`stratum::merge_disclosure`).
    merge_disclosure: bool,
    /// The connection negotiated Worker-Specific Hashrate Tracking
    /// (`0x0002`): a `SubmitSharesExtended` may name the worker behind its
    /// share.
    worker_tracking: bool,
    /// A mining channel message has come. The extensions negotiation
    /// (`0x0001`) comes right after `SetupConnection.Success`, before any
    /// other protocol message, so `0x0002` is no longer granted.
    channel_message_seen: bool,
    /// The connection negotiated the large templates extension (`0x4C54`):
    /// its client may send `SetCustomMiningJob.CoinbaseOutputs` (`0x06`),
    /// and its extended channels get a coinbase suffix of more than 65,535
    /// bytes in `NewExtendedMiningJob.CoinbaseSuffix` (`0x07`) chunks.
    large_templates: bool,
    /// `0x06` chunks by `(channel_id, request_id)`, until the
    /// `SetCustomMiningJob` with the same key ends them.
    custom_outputs: ChunkSequences<(u32, u32)>,
}

impl MiningChannels {
    /// Validate and install a declared BCH job before acknowledging reward
    /// eligibility. Its token must carry the channel's own donation, and a
    /// nonempty token commitment must pass this network's ASERT header band.
    ///
    /// The declarator names itself in its own coinbase tag, and the share
    /// lands on this share chain. A job whose scriptSig prefix carries no
    /// tag with the `P2Poolv2` line and the chain line of this node
    /// (`check_declared_coinbase_tag`) is accepted all the same: the tag is
    /// not a share chain rule, only how explorers attribute the block. The
    /// reason is logged as a warning the first time on a channel and at
    /// debug after that.
    ///
    /// The node checks a Full-Template job's block as a proposal. Only its
    /// own answer about the block, a reject reason or an error for a block
    /// it cannot read, is `invalid-template`. A proposal
    /// on a parent the node has left gets `stale-chain-tip`, the code of a
    /// job whose parent or bits are not the pool template's, and a check that times
    /// out or whose request fails gets `template-unavailable`: neither says
    /// the template is bad, and the client declares again. So does a node
    /// that checks no proposals, such as Knuth: an operator error, logged as
    /// a warning, not a refusal of the template. Every refusal is logged
    /// with the reason from the node.
    ///
    /// `output_chunks` are the job's `0x06` chunks ([`Self::take_custom_outputs`]):
    /// its outputs are those chunks followed by `coinbase_tx_outputs`. Their
    /// rebuilt size is checked against what the declared template's
    /// `max_coinbase_size` leaves for outputs before anything is read, and a
    /// job past it closes the connection.
    ///
    /// A channel above the difficulty from which the job pays its miner gets
    /// a `SetTarget` down to it ahead of `SetCustomMiningJob.Success`
    /// ([`Channel::hold_difficulty`]).
    pub(crate) async fn install_custom_job(
        &mut self,
        request: &SetCustomMiningJob<'_>,
        output_chunks: Vec<u8>,
        declared: DeclaredJob,
        current: Option<Arc<PreparedNotifyParams>>,
    ) -> Result<Vec<Vec<u8>>, String> {
        let bounds = ConsensusBounds::of_template(declared.prepared.template());
        let outputs = if output_chunks.is_empty() {
            request.coinbase_tx_outputs.as_bytes().to_vec()
        } else {
            let room = bounds.max_coinbase_size.saturating_sub(
                DECLARED_COINBASE_FRAME + request.coinbase_prefix.as_bytes().len() as u64,
            );
            rebuilt_field(output_chunks, request.coinbase_tx_outputs.as_bytes(), room)?
        };
        if self.ctx.share_chain != Chain::BitcoinCash || self.ctx.mode != PoolMode::P2poolv2 {
            return custom_job_error(request, "unsupported-pool-mode");
        }
        let Some(channel) = self.channels.get_mut(&request.channel_id) else {
            return custom_job_error(request, "invalid-channel-id");
        };
        if channel.kind != ChannelKind::Extended {
            return custom_job_error(request, "invalid-channel-type");
        }
        let Some(current) = current else {
            return custom_job_error(request, "template-unavailable");
        };
        // Chipnet and testnet templates switch to minimum-difficulty bits
        // on the same parent, so a job is current only on the same bits too.
        if current.template().previousblockhash != declared.prepared.template().previousblockhash
            || current.template().bits != declared.prepared.template().bits
        {
            return custom_job_error(request, ERROR_CODE_SET_CUSTOM_MINING_JOB_STALE_CHAIN_TIP);
        }
        // The token's terms carry the donation of the identity that
        // allocated it; the job must pay what this channel's identity chose,
        // or the node's donation when it chose none.
        let chosen = channel.session.donation.or(current.donation()).unwrap_or(0);
        if declared.prepared.donation().unwrap_or(0) != chosen {
            debug!(
                "Rejected SV2 custom job: its token donates {} basis points, the channel {chosen}",
                declared.prepared.donation().unwrap_or(0)
            );
            return custom_job_error(request, "donation-mismatch");
        }
        let payout = channel
            .session
            .parsed_address
            .clone()
            .ok_or("authorized channel has no payout address")?;
        let owner = channel
            .session
            .share_owner
            .ok_or("authorized channel has no share owner")?;
        if let Err(reason) = current
            .share_chain_id()
            .ok_or_else(|| "this node names no share chain on its jobs".to_string())
            .and_then(|share_chain_id| {
                check_declared_coinbase_tag(request.coinbase_prefix.as_bytes(), share_chain_id)
            })
        {
            if channel.tag_warned {
                debug!("SV2 custom job accepted without the tag of this share chain: {reason}");
            } else {
                warn!(
                    "SV2 custom job on channel {} accepted, but explorers will not attribute its blocks to this share chain: {reason}",
                    request.channel_id
                );
                channel.tag_warned = true;
            }
        }
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_err(|error| error.to_string())?
            .as_secs();
        let max_time = self.ctx.max_block_time(declared.prepared.template(), now);
        let prepared = Arc::clone(&declared.prepared);
        let (job, proposal) = match validate_custom_job(
            request,
            &outputs,
            declared,
            payout,
            owner,
            self.version_mask,
            max_time,
        ) {
            Ok(validated) => validated,
            Err(reason) if reason == ERROR_CODE_COINBASE_TOO_LARGE => {
                debug!("Rejected SV2 custom job: its coinbase is past max_coinbase_size");
                return custom_job_error(request, ERROR_CODE_COINBASE_TOO_LARGE);
            }
            Err(reason) => {
                debug!("Rejected SV2 custom job: {reason}");
                return custom_job_error(request, "invalid-custom-job");
            }
        };
        if let Some(commitment) = &job.share_commitment
            && commitment
                .bch_coinbase
                .as_ref()
                .is_some_and(|coinbase| !coinbase.merge_mining.is_empty())
            && let Some(asert) = self.ctx.token_asert()
            && let Err(reason) = asert.check_token_share_bits(
                CompactTarget::from_consensus(request.nbits),
                request.ntime_start,
                u64::from(job.blocktemplate.height),
                job.blocktemplate
                    .previousblockhash
                    .parse::<BlockHash>()
                    .ok()
                    .and_then(|prev| self.ctx.bch_prev_tick_info(&prev)),
            )
        {
            debug!("Rejected SV2 token job outside the ASERT band: {reason}");
            return custom_job_error(request, "invalid-token-asert");
        }
        if let Some(proposal) = proposal {
            match timeout(
                Duration::from_secs(10),
                self.ctx
                    .bitcoindrpc_client
                    .validate_block_proposal(&proposal),
            )
            .await
            {
                Ok(Ok(())) => (),
                rejected => {
                    let code = match &rejected {
                        // The node has left the declared parent, so it has
                        // no verdict on the block: the client declares
                        // again on the new tip.
                        Ok(Err(error)) if error.is_proposal_off_best_block() => {
                            debug!(
                                "Declared BCH template is on a parent the node has left: {error}"
                            );
                            ERROR_CODE_SET_CUSTOM_MINING_JOB_STALE_CHAIN_TIP
                        }
                        // The node checks no proposals at all, so this pool
                        // cannot check any declared template: the
                        // operator to fix, not the client. The client
                        // declares again.
                        Ok(Err(error)) if error.is_proposal_unsupported() => {
                            warn!(
                                "Cannot check a declared BCH template: the node does not check block proposals ({error}). Job Declaration needs a node that does, such as BCHN"
                            );
                            "template-unavailable"
                        }
                        // The node's verdict on the block: its reject
                        // reason, or an RPC error for a block it cannot
                        // read (`Block decode failed`).
                        Ok(Err(error @ BitcoindRpcError::ProposalRejected { .. })) => {
                            warn!("Refused a declared BCH template: {error}");
                            "invalid-template"
                        }
                        Ok(Err(error @ BitcoindRpcError::RpcError { .. }))
                            if !error.is_transient() =>
                        {
                            warn!("Refused a declared BCH template: {error}");
                            "invalid-template"
                        }
                        // No answer about the block: the check timed out,
                        // the request failed, or the node is still
                        // starting. The client asks again.
                        _ => {
                            debug!("No answer checking a declared BCH template: {rejected:?}");
                            "template-unavailable"
                        }
                    };
                    return custom_job_error(request, code);
                }
            }
        }
        let prev_hash = BlockHash::from_str(&job.blocktemplate.previousblockhash)
            .map_err(|error| error.to_string())?;
        let tip = (prev_hash, request.nbits);
        channel.move_to_tip(tip);
        let mut frames = Vec::with_capacity(2);
        frames.extend(channel.hold_difficulty(
            request.channel_id,
            self.ctx.mode,
            &prepared,
            None,
            channel.session.miner_hashrate(&self.ctx.metrics),
        )?);
        let tracker_job_id = self.ctx.tracker_handle.get_next_declared_job_id();
        let parents = JobParents::of(&job);
        let takes_limit = takes_coinbase_limit(self.ctx.share_chain, self.ctx.mode);
        let coinbase_size = channel.coinbase_to_shorten(&job, takes_limit);
        self.ctx
            .tracker_handle
            .insert_job_details(tracker_job_id, job);
        let held = HeldJob::new(tracker_job_id, &self.ctx.tracker_handle);
        let job_id = channel.insert_job(held, tip, true, None);
        channel.answers.given(job_id, parents, coinbase_size);
        frames.push(encode_frame(
            SetCustomMiningJobSuccess {
                channel_id: request.channel_id,
                request_id: request.request_id,
                job_id,
            },
            MESSAGE_TYPE_SET_CUSTOM_MINING_JOB_SUCCESS,
        )?);
        Ok(frames)
    }

    /// Channels for one connection, sharing the SV1 stratum context.
    pub(crate) fn new(ctx: StratumContext, version_mask: i32) -> Self {
        Self {
            ctx,
            version_mask,
            channels: BTreeMap::new(),
            next_channel_id: 1,
            merge_disclosure: false,
            worker_tracking: false,
            channel_message_seen: false,
            large_templates: false,
            custom_outputs: ChunkSequences::new(MAX_OPEN_COINBASE_SEQUENCES),
        }
    }

    /// The connection negotiated the large templates extension (`0x4C54`):
    /// from now on its client may chunk a custom job's outputs (`0x06`),
    /// and its extended channels get a long coinbase suffix in `0x07`
    /// chunks.
    pub(crate) fn grant_large_templates(&mut self) {
        self.large_templates = true;
    }

    /// Take a `SetCustomMiningJob.CoinbaseOutputs` (`0x06`) chunk, which
    /// comes with the channel bit set, for the `SetCustomMiningJob` with
    /// the same channel and request id.
    ///
    /// `max_coinbase_size` bounds the chunks of one job. A chunk on a
    /// connection that did not negotiate `0x4C54`, without the channel bit,
    /// for a standard channel, for a job already set, past the open
    /// sequence or chunk caps, or past `max_coinbase_size`, is an error,
    /// which closes the connection. A chunk for a channel that is not open
    /// is kept: the channel may have closed while the chunks were on their
    /// way, and its `SetCustomMiningJob` gets `invalid-channel-id`.
    pub(crate) fn on_custom_outputs_chunk(
        &mut self,
        payload: &mut [u8],
        channel_message: bool,
        max_coinbase_size: u64,
    ) -> Result<(), String> {
        if !self.large_templates {
            return Err(
                "SetCustomMiningJob.CoinbaseOutputs without the large templates extension"
                    .to_string(),
            );
        }
        if !channel_message {
            return Err("SetCustomMiningJob.CoinbaseOutputs without the channel bit".to_string());
        }
        let chunk = SetCustomMiningJobCoinbaseOutputs::from_bytes(payload)
            .map_err(|error| format!("{error:?}"))?;
        if self
            .channels
            .get(&chunk.channel_id)
            .is_some_and(|channel| channel.kind == ChannelKind::Standard)
        {
            return Err(format!(
                "SetCustomMiningJob.CoinbaseOutputs for standard channel {}",
                chunk.channel_id
            ));
        }
        self.custom_outputs.add(
            (chunk.channel_id, chunk.request_id),
            chunk.coinbase_tx_outputs_chunk.as_bytes(),
            coinbase_chunk_cap(max_coinbase_size),
            max_coinbase_size,
            true,
        )
    }

    /// The `0x06` chunks of `request`, which its arrival ends: a chunk for
    /// the same key after it closes the connection.
    pub(crate) fn take_custom_outputs(&mut self, request: &SetCustomMiningJob<'_>) -> Vec<u8> {
        self.custom_outputs
            .take(&(request.channel_id, request.request_id))
    }

    /// The connection negotiated the merge-mining disclosure extension:
    /// from now on its channels get each job's leaves (`JobLeaves`) and
    /// each win's proof (`WinProof`).
    pub(crate) fn grant_merge_disclosure(&mut self) {
        self.merge_disclosure = true;
    }

    /// Grant Worker-Specific Hashrate Tracking (`0x0002`) to a Mining
    /// connection that asks before its first mining channel message, as the
    /// extensions negotiation (`0x0001`) orders: from then on the TLV fields
    /// after a `SubmitSharesExtended` may name the worker behind its share.
    /// Returns whether it was granted.
    pub(crate) fn grant_worker_tracking(&mut self) -> bool {
        if self.channel_message_seen {
            return false;
        }
        self.worker_tracking = true;
        true
    }

    /// What follows a job that commits a token root: its `JobLeaves` frame
    /// for a connection that negotiated the disclosure, and on a standard
    /// channel, whose device never sees its coinbase, a line in the node's
    /// leaf log.
    fn disclose_job(
        &self,
        channel_id: u32,
        kind: ChannelKind,
        job_id: u32,
        tokens: &MinerTokenJob,
    ) -> Result<Vec<Vec<u8>>, String> {
        if kind == ChannelKind::Standard
            && let Some(logs) = &self.ctx.merge_mining_logs
        {
            logs.log_standard_job(channel_id, job_id, tokens);
        }
        if !self.merge_disclosure {
            return Ok(Vec::new());
        }
        Ok(vec![encode_extension_frame(
            MERGE_DISCLOSURE_EXTENSION,
            JOB_LEAVES,
            true,
            &job_leaves_payload(channel_id, job_id, tokens),
        )?])
    }

    /// The proofs of the tokens a share on job `job_id` of `channel_id`
    /// wins: each logged with the node's wins, and sent as a `WinProof`
    /// frame to a connection that negotiated the disclosure. A share wins
    /// a token when its hash meets the token's target, whatever the
    /// channel's target.
    fn token_win_frames(
        &self,
        channel_id: u32,
        job_id: u32,
        job: &JobDetails,
        header: &Header,
        coinbase: &bitcoin::Transaction,
    ) -> Result<Vec<Vec<u8>>, String> {
        let Some(tokens) = &job.merge_tokens else {
            return Ok(Vec::new());
        };
        let wins = tokens.wins(
            header,
            coinbase,
            &job.template_merkle_branches,
            self.ctx.token_asert(),
            self.ctx.bch_prev_tick_info(&header.prev_blockhash),
        );
        let mut frames = Vec::with_capacity(wins.len());
        for win in &wins {
            info!(
                "Share {} on SV2 channel {channel_id} wins token {}",
                header.block_hash(),
                hex::encode(win.category)
            );
            if let Some(logs) = &self.ctx.merge_mining_logs {
                logs.log_sv2_win(channel_id, job_id, tokens, win);
            }
            if self.merge_disclosure {
                frames.push(encode_extension_frame(
                    MERGE_DISCLOSURE_EXTENSION,
                    WIN_PROOF,
                    true,
                    &win_proof_payload(channel_id, job_id, win),
                )?);
            }
        }
        Ok(frames)
    }

    /// Handle one mining channel message and return the response frames.
    ///
    /// `current` is the latest prepared template, used to send a newly
    /// opened channel its first job.
    ///
    /// On a connection that negotiated Worker-Specific Hashrate Tracking, the
    /// TLV fields after a `SubmitSharesExtended` may name the share's worker
    /// (`named_worker`). A named `user_identity` over 32 bytes refuses the
    /// share with `invalid-share`: sv2-spec 3.4.3 has a TLV field past its
    /// length limit reject the message, and names no code for it. One with a
    /// byte outside printable ASCII closes the connection, as any `STR0_255`
    /// does (CHIP-2026-12 Wire Encoding), and so does a channel's
    /// `user_identity` that is not printable ASCII.
    /// Every other TLV field, bytes after a message that are not a whole run
    /// of TLV fields, and anything after a `SubmitSharesStandard`, which the
    /// extension does not cover, are ignored, as they were before.
    pub async fn handle(
        &mut self,
        message_type: u8,
        payload: &mut [u8],
        current: Option<Arc<PreparedNotifyParams>>,
    ) -> Result<Vec<Vec<u8>>, String> {
        self.channel_message_seen = true;
        match message_type {
            MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL => {
                let request = OpenStandardMiningChannel::from_bytes(payload)
                    .map_err(|error| error.to_string())?;
                check_printable(
                    "OpenStandardMiningChannel.user_identity",
                    request.user_identity.as_bytes(),
                )?;
                self.open(
                    OpenRequest {
                        kind: ChannelKind::Standard,
                        request_id: request.request_id,
                        user_identity: request.user_identity.as_utf8_or_hex(),
                        nominal_hash_rate: request.nominal_hash_rate,
                        max_target: request.max_target.as_bytes(),
                        min_extranonce_size: 0,
                    },
                    current,
                )
                .await
            }
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL => {
                let request = OpenExtendedMiningChannel::from_bytes(payload)
                    .map_err(|error| error.to_string())?;
                check_printable(
                    "OpenExtendedMiningChannel.user_identity",
                    request.user_identity.as_bytes(),
                )?;
                self.open(
                    OpenRequest {
                        kind: ChannelKind::Extended,
                        request_id: request.request_id,
                        user_identity: request.user_identity.as_utf8_or_hex(),
                        nominal_hash_rate: request.nominal_hash_rate,
                        max_target: request.max_target.as_bytes(),
                        min_extranonce_size: request.min_extranonce_size,
                    },
                    current,
                )
                .await
            }
            MESSAGE_TYPE_SUBMIT_SHARES_STANDARD => {
                let request =
                    SubmitSharesStandard::from_bytes(payload).map_err(|error| error.to_string())?;
                let enonce2 = match self.channels.get(&request.channel_id) {
                    Some(channel) => channel.standard_enonce2,
                    None => [0u8; 8],
                };
                self.submit(Submission {
                    channel_id: request.channel_id,
                    sequence_number: request.sequence_number,
                    job_id: request.job_id,
                    nonce: request.nonce,
                    ntime: request.ntime,
                    version: request.version,
                    enonce2: enonce2.to_vec(),
                    worker_name: None,
                })
                .await
            }
            MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED => {
                let request =
                    SubmitSharesExtended::from_bytes(payload).map_err(|error| error.to_string())?;
                let fields_length = request.get_size();
                let mut submission = Submission {
                    channel_id: request.channel_id,
                    sequence_number: request.sequence_number,
                    job_id: request.job_id,
                    nonce: request.nonce,
                    ntime: request.ntime,
                    version: request.version,
                    enonce2: request.extranonce.as_bytes().to_vec(),
                    worker_name: None,
                };
                if self.worker_tracking {
                    match named_worker(payload.get(fields_length..).unwrap_or_default()) {
                        NamedWorker::Unnamed => (),
                        NamedWorker::Named(name) => submission.worker_name = Some(name.to_string()),
                        NamedWorker::NotPrintable => {
                            return Err(
                                "worker name (0x0002 user_identity) holds a byte outside printable ASCII (0x20 to 0x7E)"
                                    .to_string(),
                            );
                        }
                        NamedWorker::Invalid => {
                            debug!(
                                "Refused SV2 share on channel {}: its worker name is longer than \
                                 {MAX_USER_IDENTITY_FIELD_LENGTH} bytes or not UTF-8",
                                submission.channel_id
                            );
                            return refuse(
                                &self.ctx.metrics,
                                &submission,
                                ERROR_CODE_SUBMIT_SHARES_INVALID_SHARE,
                            )
                            .await;
                        }
                    }
                }
                self.submit(submission).await
            }
            MESSAGE_TYPE_UPDATE_CHANNEL => {
                let request =
                    UpdateChannel::from_bytes(payload).map_err(|error| error.to_string())?;
                self.update(request.channel_id, request.max_target.as_bytes())
            }
            MESSAGE_TYPE_CLOSE_CHANNEL => {
                let request =
                    CloseChannel::from_bytes(payload).map_err(|error| error.to_string())?;
                self.close_channel(request.channel_id).await;
                Ok(Vec::new())
            }
            _ => Err(format!("not a mining channel message: {message_type}")),
        }
    }

    /// Close `channel_id` and release its workers: its own, and each one its
    /// shares named with Worker-Specific Hashrate Tracking.
    async fn close_channel(&mut self, channel_id: u32) {
        let Some(channel) = self.channels.remove(&channel_id) else {
            return;
        };
        let own_worker = channel.session.workername.unwrap_or_default();
        if let Some(on_old_jobs) = channel.answers.behind() {
            let address = channel.session.btcaddress.clone().unwrap_or_default();
            let _ = self
                .ctx
                .metrics
                .worker_caught_up(address, own_worker.clone(), on_old_jobs)
                .await;
        }
        for workername in iter::once(own_worker).chain(channel.worker_names) {
            if let Err(metrics_error) = self
                .ctx
                .metrics
                .decrement_worker_count(channel.session.btcaddress.clone(), workername)
                .await
            {
                error!("Failed to record closed SV2 worker: {metrics_error}");
            }
        }
    }

    /// Submit a block this connection's Job Declaration client pushed
    /// (`Sv2Connection::push_solution`) to the node and the extra nodes.
    pub(crate) async fn submit_pushed_solution(&self, block: Block) {
        submit_pushed_block(&self.ctx, block).await;
    }

    /// Release every authorized worker when the connection ends.
    pub(crate) async fn close_all(&mut self) {
        while let Some(channel_id) = self.channels.keys().next().copied() {
            self.close_channel(channel_id).await;
        }
    }

    /// Apply a device's new `max_target` and answer with the channel's
    /// target, capped by it. Proxies such as the reference translator send
    /// `UpdateChannel` as their hashrate changes. The nominal hashrate is not
    /// used: vardiff sets the target from submitted shares, as on SV1.
    fn update(&mut self, channel_id: u32, maximum_target: &[u8]) -> Result<Vec<Vec<u8>>, String> {
        let Some(channel) = self.channels.get_mut(&channel_id) else {
            return Ok(vec![encode_frame(
                UpdateChannelError {
                    channel_id,
                    error_code: string_field("invalid-channel-id")?,
                },
                MESSAGE_TYPE_UPDATE_CHANNEL_ERROR,
            )?]);
        };
        let maximum_target = device_max_target(maximum_target);
        if maximum_target == Target::ZERO {
            return Ok(vec![encode_frame(
                UpdateChannelError {
                    channel_id,
                    error_code: string_field(ERROR_CODE_UPDATE_CHANNEL_MAX_TARGET_OUT_OF_RANGE)?,
                },
                MESSAGE_TYPE_UPDATE_CHANNEL_ERROR,
            )?]);
        }
        channel.max_target = maximum_target;
        Ok(vec![channel.set_target_frame(channel_id)?])
    }

    /// Send every open channel a job for `prepared`.
    ///
    /// An extended channel whose coinbase has outgrown its jobs
    /// ([`Channel::outgrown_by`]) is closed instead: it gets `CloseChannel`
    /// with reason `coinbase-too-large` (sv2-spec 5.3.9 lets the server send
    /// it), so its device stops hashing its last job and learns why. Its
    /// firmware can then open a standard channel, which is header-only and
    /// carries any coinbase, or an extended one again once a coinbase fits;
    /// until then that open is refused with the same code. Standard channels
    /// on the same connection still receive their header jobs. A channel
    /// whose miner mines a job it declared on the parent of the template
    /// keeps it, and the job the pool builds is logged and skipped for that
    /// channel.
    pub async fn on_template(&mut self, prepared: &PreparedNotifyParams) -> Vec<Vec<u8>> {
        let channel_ids: Vec<u32> = self.channels.keys().copied().collect();
        let mut frames = Vec::with_capacity(channel_ids.len() * 2);
        for channel_id in channel_ids {
            let outgrown = self
                .channels
                .get(&channel_id)
                .and_then(|channel| channel.outgrown_by(prepared, self.large_templates));
            match outgrown {
                Some(reason) => match self.close_outgrown_channel(channel_id, &reason).await {
                    Ok(close) => frames.push(close),
                    Err(close_error) => {
                        error!("Failed to close SV2 channel {channel_id}: {close_error}")
                    }
                },
                None => {
                    if !self.should_hold_template(channel_id, prepared) {
                        match self.job_frames(channel_id, prepared) {
                            Ok(job_frames) => frames.extend(job_frames),
                            Err(job_error) => {
                                error!(
                                    "Failed to build SV2 job for channel {channel_id}: {job_error}"
                                )
                            }
                        }
                    }
                }
            }
        }
        frames
    }

    /// Evaluate whether `channel_id` should hold `prepared` under per-channel
    /// longer jobs, logging any transition once.
    fn should_hold_template(&mut self, channel_id: u32, prepared: &PreparedNotifyParams) -> bool {
        let Ok(bch_prev) = BlockHash::from_str(&prepared.template().previousblockhash) else {
            return false;
        };
        let Ok(bch_bits) = u32::from_str_radix(&prepared.template().bits, 16) else {
            return false;
        };
        let mark = TemplateMark {
            bch_prev,
            bch_bits,
            share_parent: prepared.prev_share_blockhash(),
        };
        let Some(channel) = self.channels.get_mut(&channel_id) else {
            return false;
        };
        let eligible_reason =
            if self.ctx.share_chain != Chain::BitcoinCash || self.ctx.mode != PoolMode::P2poolv2 {
                Err("not bitcoin cash p2pool")
            } else if prepared.weak_target().is_none() {
                Err("weak shares disabled")
            } else if channel.jobs.values().any(|job| job.declared) {
                Err("declared job active")
            } else {
                let job_band =
                    miner_job_band(prepared, channel.session.miner_hashrate(&self.ctx.metrics));
                if job_band.is_some_and(|band| band.bits != prepared.bits()) {
                    Err("heavier share difficulty")
                } else {
                    Ok(())
                }
            };
        let (decision, transition) = channel.longer_jobs.evaluate_template(
            Instant::now(),
            mark,
            eligible_reason,
            prepared.pool_hashrate(),
            prepared.recent_uncle_rate(),
            &self.ctx.longer_jobs_budget,
        );
        if let Some(transition) = transition {
            let address = channel.session.btcaddress.as_deref().unwrap_or_default();
            let worker = channel.session.workername.as_deref().unwrap_or_default();
            match transition {
                LongerJobsTransition::Entered {
                    lost_secs,
                    z_score,
                    channel_hashrate,
                    pool_hashrate,
                } => info!(
                    "Worker '{worker}' of {address} (channel {channel_id}) switched to longer jobs: \
                     lost {lost_secs:.2} s per job (z={z_score:.2}, channel_hashrate={channel_hashrate:.0}, \
                     pool_hashrate={pool_hashrate:.0})"
                ),
                LongerJobsTransition::Left(reason) => info!(
                    "Worker '{worker}' of {address} (channel {channel_id}) left longer jobs: {reason}"
                ),
            }
        }
        matches!(decision, HoldDecision::Hold)
    }

    /// Close extended channel `channel_id`, whose coinbase has outgrown its
    /// jobs for `reason`, and return the `CloseChannel` that tells its
    /// client, with reason code `coinbase-too-large`. The frame is built
    /// before the channel closes, so the channel never closes unannounced.
    async fn close_outgrown_channel(
        &mut self,
        channel_id: u32,
        reason: &str,
    ) -> Result<Vec<u8>, String> {
        let close = encode_frame(
            CloseChannel {
                channel_id,
                reason_code: string_field(ERROR_CODE_COINBASE_TOO_LARGE)?,
            },
            MESSAGE_TYPE_CLOSE_CHANNEL,
        )?;
        let username = self
            .channels
            .get(&channel_id)
            .and_then(|channel| channel.session.username.clone())
            .unwrap_or_default();
        warn!("Closing SV2 extended channel {channel_id} for {username}: {reason}");
        self.close_channel(channel_id).await;
        Ok(close)
    }

    async fn open(
        &mut self,
        request: OpenRequest<'_>,
        current: Option<Arc<PreparedNotifyParams>>,
    ) -> Result<Vec<Vec<u8>>, String> {
        let OpenRequest {
            kind,
            request_id,
            user_identity,
            nominal_hash_rate,
            max_target,
            min_extranonce_size,
        } = request;
        if self.channels.len() >= MAX_CHANNELS_PER_CONNECTION {
            return open_error(
                request_id,
                ERROR_CODE_OPEN_MINING_CHANNEL_CHANNEL_CAPACITY_EXHAUSTED,
            );
        }
        if kind == ChannelKind::Extended && min_extranonce_size > EXTRANONCE_SIZE {
            return open_error(request_id, "min-extranonce-size-too-large");
        }
        let device_max_target = device_max_target(max_target);
        if device_max_target == Target::ZERO {
            return open_error(
                request_id,
                ERROR_CODE_OPEN_MINING_CHANNEL_MAX_TARGET_OUT_OF_RANGE,
            );
        }
        let mut session = Session::<DifficultyAdjuster>::new(
            initial_difficulty(
                nominal_hash_rate,
                self.ctx.start_difficulty,
                self.ctx.minimum_difficulty,
                self.ctx.maximum_difficulty,
            ),
            self.ctx.minimum_difficulty,
            self.ctx.maximum_difficulty,
            self.version_mask,
        );
        let (username, options) = split_user_identity(&user_identity);
        let validated = match validate_username::validate_for_chain(
            username,
            self.ctx.validate_addresses,
            self.ctx.network,
            self.ctx.share_chain,
            self.ctx
                .bch_share_network
                .map(BitcoinCashNetwork::from_share_network),
        ) {
            Ok(validated) => validated,
            Err(_) => return open_error(request_id, "invalid-user-identity"),
        };
        let share_owner = match self.resolve_share_owner(options, validated.parsed_address.as_ref())
        {
            Ok(share_owner) => share_owner,
            Err(reason) => {
                debug!("Refusing SV2 channel for {username}: {reason}");
                let code = if options
                    .and_then(|options| extract_string_value(options, "p2p="))
                    .is_some()
                {
                    "invalid-share-address"
                } else {
                    "share-address-required"
                };
                return open_error(request_id, code);
            }
        };
        if let Some(options) = options {
            log_unknown_options(options);
        }
        let donation = match resolve_miner_donation(options, self.ctx.share_chain, self.ctx.mode) {
            Ok(donation) => donation,
            Err(reason) => {
                debug!("Refusing SV2 channel for {username}: {reason}");
                return open_error(request_id, "invalid-donation");
            }
        };
        let payout_level =
            match resolve_miner_payout_level(options, self.ctx.share_chain, self.ctx.mode) {
                Ok(payout_level) => payout_level,
                Err(reason) => {
                    debug!("Refusing SV2 channel for {username}: {reason}");
                    return open_error(request_id, "invalid-payout-level");
                }
            };
        let coinbase_limit =
            match resolve_miner_coinbase_limit(options, self.ctx.share_chain, self.ctx.mode) {
                Ok(coinbase_limit) => coinbase_limit.unwrap_or_default(),
                Err(reason) => {
                    debug!("Refusing SV2 channel for {username}: {reason}");
                    return open_error(request_id, "invalid-max-coinbase");
                }
            };
        if kind == ChannelKind::Extended
            && let Some(prepared) = &current
        {
            // The coinbase this channel mines carries its own donation and
            // keeps its own limit.
            let miner_prepared = match prepared.for_login(
                donation,
                validated.parsed_address.as_ref(),
                coinbase_limit,
            ) {
                Ok(miner_prepared) => miner_prepared,
                Err(reason) => {
                    error!("Refusing SV2 extended channel for {username}: {reason}");
                    return open_error(request_id, "invalid-donation");
                }
            };
            let (prefix_length, suffix_length) = miner_prepared
                .as_deref()
                .unwrap_or(prepared)
                .coinbase_part_lengths();
            if let Err(reason) =
                check_extended_job_fits(prefix_length, suffix_length, self.large_templates)
            {
                error!("Refusing SV2 extended channel for {username}: {reason}");
                return open_error(request_id, ERROR_CODE_COINBASE_TOO_LARGE);
            }
        }
        let user_id = self
            .ctx
            .chain_store_handle
            .add_user(validated.user_key.to_string())
            .await
            .map_err(|error| format!("Failed to store user: {error}"))?;
        session.username = Some(username.to_string());
        session.btcaddress = Some(validated.user_key.to_string());
        session.workername = validated.worker_name.map(|name| name.to_string());
        session.parsed_address = validated.parsed_address;
        session.share_owner = share_owner;
        session.donation = donation;
        session.payout_level = payout_level;
        session.coinbase_limit = coinbase_limit;
        if let Some(basis_points) = donation {
            debug!(
                "SV2 channel for {username} mines with a {} P2Pool donation",
                donation_percent(basis_points)
            );
        }
        session.user_id = Some(user_id);
        session.subscribed = true;
        // Open at or below the share difficulty of the job about to be sent,
        // so the first job needs no `SetTarget` (see `job_frames`).
        //* The device behind a new channel is not known yet, so it is held
        //* at the share difficulty of a job at the minimum: a seed above it
        //* comes down and a seed below the operator's floor comes up, all
        //* inside this handshake before any job is sent.
        if let Some(prepared) = &current {
            let ceiling = job_share_difficulty_ceiling(
                self.ctx.mode,
                prepared.session_ceiling_difficulty(None, None),
            );
            session.hold_share_difficulty_ceiling(ceiling);
        }
        let channel_target =
            target_for_difficulty(session.difficulty_adjuster.get_current_difficulty())
                .min(device_max_target);
        let enonce1 = session.enonce1.to_le_bytes();
        let standard_enonce2 = standard_enonce2(self.next_channel_id);
        let channel_id = self.next_channel_id;
        self.next_channel_id = self.next_channel_id.wrapping_add(1);
        let mut frames = Vec::with_capacity(3);
        let target_bytes = channel_target.to_le_bytes();
        match kind {
            ChannelKind::Standard => {
                let mut prefix = Vec::with_capacity(12);
                prefix.extend_from_slice(&enonce1);
                prefix.extend_from_slice(&standard_enonce2);
                frames.push(encode_frame(
                    OpenStandardMiningChannelSuccess {
                        request_id,
                        channel_id,
                        target: u256(&target_bytes)?,
                        extranonce_prefix: b032(&prefix)?,
                        group_channel_id: 0,
                    },
                    MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL_SUCCESS,
                )?);
            }
            ChannelKind::Extended => {
                frames.push(encode_frame(
                    OpenExtendedMiningChannelSuccess {
                        request_id,
                        channel_id,
                        target: u256(&target_bytes)?,
                        extranonce_size: EXTRANONCE_SIZE,
                        extranonce_prefix: b032(&enonce1)?,
                        group_channel_id: 0,
                    },
                    MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS,
                )?);
            }
        }
        self.channels.insert(
            channel_id,
            Channel {
                kind,
                session,
                standard_enonce2,
                max_target: device_max_target,
                jobs: BTreeMap::new(),
                next_job_id: 1,
                last_tip: None,
                worker_names: BTreeSet::new(),
                tag_warned: false,
                answers: JobAnswers::default(),
                longer_jobs: ChannelLongerJobs::new(),
            },
        );
        if let Err(metrics_error) = self
            .ctx
            .metrics
            .increment_worker_count(
                validated.user_key.to_string(),
                validated.worker_name.unwrap_or_default().to_string(),
            )
            .await
        {
            error!("Failed to send increment worker count message: {metrics_error}");
        }
        if let Some(prepared) = current {
            frames.extend(self.job_frames(channel_id, &prepared)?);
        }
        Ok(frames)
    }

    /// The payout address and share owner a channel opened with
    /// `user_identity` mines for, by the rules [`Self::open`] applies: the
    /// payout address before the worker, and the owner from `p2p=` or the
    /// node's configured share address. `None` when either is missing or
    /// refused, as the channel would be. A Job Declaration token remembers
    /// it for the payout outputs it is asked for (`super::payout_outputs`).
    pub(crate) fn payout_identity(&self, user_identity: &str) -> Option<PayoutIdentity> {
        let (username, options) = split_user_identity(user_identity);
        let validated = validate_username::validate_for_chain(
            username,
            self.ctx.validate_addresses,
            self.ctx.network,
            self.ctx.share_chain,
            self.ctx
                .bch_share_network
                .map(BitcoinCashNetwork::from_share_network),
        )
        .ok()?;
        let owner = self
            .resolve_share_owner(options, validated.parsed_address.as_ref())
            .ok()
            .flatten()?;
        Some(PayoutIdentity {
            payout: validated.parsed_address?,
            owner,
        })
    }

    /// Owner of a channel's shares from the node's configured share address
    /// and the identity's `p2p=` option, by the SV1 authorize rules.
    ///
    /// `Ok(None)` only in Hydrapool mode, which builds no share commitment.
    fn resolve_share_owner(
        &self,
        options: Option<&str>,
        payout: Option<&PayoutAddress>,
    ) -> Result<Option<ShareOwner>, String> {
        match self.ctx.share_chain {
            Chain::Bitcoin => {
                let parsed = options.map(parse_password);
                resolve_share_address(
                    self.ctx.miner_address,
                    parsed
                        .as_ref()
                        .and_then(|parsed| parsed.miner_address.as_ref()),
                    self.ctx.network,
                    self.ctx.mode,
                )
                .map(|address| {
                    address.map(|address| ShareOwner::Taproot(address.witness_program()))
                })
            }
            Chain::BitcoinCash => {
                let network = self
                    .ctx
                    .bch_share_network
                    .ok_or("Bitcoin Cash share addresses need a network")?;
                resolve_cash_share(self.ctx.cash_share, options, payout, network, self.ctx.mode)
            }
        }
    }

    /// Insert a tracker job for `channel_id` and build its SV2 frames.
    ///
    /// When the channel's difficulty is above the one from which the job pays
    /// its miner, it comes down to it first and a `SetTarget` precedes the
    /// job ([`Channel::hold_difficulty`]), so the device throws away no hash
    /// that is a share-chain share or a weak share.
    /// Extended coinbase limits are checked before the channel or tracker
    /// changes; an unrepresentable job leaves the channel ready to retry.
    ///
    /// On Bitcoin Cash a miner whose hashrate would make too many shares at
    /// the minimum gets a heavier job inside the difficulty band
    /// (`band_policy::miner_job_band`), which pays from that job's own share
    /// difficulty. The job carries the channel's payout level: the one its
    /// identity chose, or the node's, lowered when the miner would expect
    /// fewer than 3 payments a month (`level_policy::session_payout_level`).
    fn job_frames(
        &mut self,
        channel_id: u32,
        prepared: &PreparedNotifyParams,
    ) -> Result<Vec<Vec<u8>>, String> {
        let is_hydrapool = self.ctx.mode == PoolMode::Hydrapool;
        let channel = self
            .channels
            .get_mut(&channel_id)
            .ok_or("job for an unknown channel")?;
        // The channel's own donation and coinbase limit, when its identity
        // chose them.
        let miner_prepared = channel
            .session
            .job_params(prepared)
            .map_err(|error| error.to_string())?;
        let prepared = miner_prepared.as_deref().unwrap_or(prepared);
        if channel.kind == ChannelKind::Extended {
            let (prefix_length, suffix_length) = prepared.coinbase_part_lengths();
            check_extended_job_fits(prefix_length, suffix_length, self.large_templates)?;
        }
        let miner_hashrate = channel.session.miner_hashrate(&self.ctx.metrics);
        let (job_band, payout_level) = if is_hydrapool {
            (None, None)
        } else {
            (
                miner_job_band(prepared, miner_hashrate),
                Some(session_payout_level(
                    &mut channel.session,
                    prepared,
                    miner_hashrate,
                )),
            )
        };
        let mut frames = Vec::with_capacity(3);
        // A session that moved (down to the job's share difficulty, or up to
        // the configured floor) hears `SetTarget` before this job.
        frames.extend(channel.hold_difficulty(
            channel_id,
            self.ctx.mode,
            prepared,
            job_band,
            miner_hashrate,
        )?);
        let (bitcoin_address, share_owner) = if is_hydrapool {
            (None, None)
        } else {
            (
                channel.session.parsed_address.as_ref(),
                channel.session.share_owner,
            )
        };
        let (tracker_job_id, _coinbase2) = insert_miner_job(
            prepared,
            bitcoin_address,
            share_owner,
            job_band,
            payout_level,
            &self.ctx.tracker_handle,
        );
        // Held from here on, so a failure below leaves no job behind.
        let held = HeldJob::new(tracker_job_id, &self.ctx.tracker_handle);
        let job = self
            .ctx
            .tracker_handle
            .get_job(tracker_job_id)
            .ok_or("tracker lost a job it just inserted")?;
        let template = &job.blocktemplate;
        let prev_hash =
            BlockHash::from_str(&template.previousblockhash).map_err(|error| error.to_string())?;
        let nbits = u32::from_str_radix(&template.bits, 16).map_err(|error| error.to_string())?;
        let version = template.version as u32;
        let merkle_root = match channel.kind {
            ChannelKind::Standard => Some(
                job.merkle_root(&channel.session.enonce1_hex, &channel.standard_enonce2)
                    .map_err(|error| error.to_string())?,
            ),
            ChannelKind::Extended => None,
        };
        let new_prev_hash = channel.move_to_tip((prev_hash, nbits));
        let channel_job_id = channel.insert_job(held, (prev_hash, nbits), false, merkle_root);
        let takes_limit = takes_coinbase_limit(self.ctx.share_chain, self.ctx.mode);
        let coinbase_size = channel.coinbase_to_shorten(&job, takes_limit);
        channel
            .answers
            .given(channel_job_id, JobParents::of(&job), coinbase_size);
        let min_ntime = if new_prev_hash {
            Sv2Option::new(None)
        } else {
            Sv2Option::new(Some(template.curtime))
        };

        match merkle_root {
            Some(merkle_root) => {
                frames.push(encode_frame(
                    NewMiningJob {
                        channel_id,
                        job_id: channel_job_id,
                        ntime_start: min_ntime,
                        version,
                        merkle_root: u256(merkle_root.as_byte_array())?,
                    },
                    MESSAGE_TYPE_NEW_MINING_JOB,
                )?);
            }
            None => {
                let prefix = hex::decode(&job.coinbase1).map_err(|error| error.to_string())?;
                let suffix = job
                    .coinbase2
                    .to_bytes()
                    .map_err(|error| error.to_string())?;
                let path = job
                    .template_merkle_branches
                    .iter()
                    .map(|branch| {
                        U256::new(branch.as_byte_array()).map_err(|error| error.to_string())
                    })
                    .collect::<Result<Vec<_>, String>>()?;
                // A suffix past the core field goes first in `0x07` chunks
                // (channel id and job id, 8 bytes, before each chunk); the
                // job carries the tail. A shorter one sends no chunk.
                if suffix.len() > MAX_EXTENDED_JOB_COINBASE_PART && !self.large_templates {
                    return Err(format!(
                        "a coinbase suffix of {} bytes needs the large templates extension (0x4C54)",
                        suffix.len()
                    ));
                }
                let (suffix_frames, suffix_tail) = chunk_frames(&suffix, 8, |chunk| {
                    large_templates_frame(
                        NEW_EXTENDED_MINING_JOB_COINBASE_SUFFIX,
                        true,
                        NewExtendedMiningJobCoinbaseSuffix {
                            channel_id,
                            job_id: channel_job_id,
                            coinbase_tx_suffix_chunk: chunk,
                        },
                    )
                })?;
                frames.extend(suffix_frames);
                frames.push(encode_frame(
                    NewExtendedMiningJob {
                        channel_id,
                        job_id: channel_job_id,
                        ntime_start: min_ntime,
                        version,
                        version_rolling_allowed: self.version_mask != 0,
                        merkle_path: Seq0255::new(path).map_err(|error| error.to_string())?,
                        coinbase_tx_prefix: B064K::new(&prefix)
                            .map_err(|error| error.to_string())?,
                        coinbase_tx_suffix: B064K::new(suffix_tail)
                            .map_err(|error| error.to_string())?,
                    },
                    MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB,
                )?);
            }
        }
        if new_prev_hash {
            frames.push(encode_frame(
                SetNewPrevHash {
                    channel_id,
                    job_id: channel_job_id,
                    prev_hash: u256(prev_hash.as_byte_array())?,
                    ntime_start: template.curtime,
                    nbits,
                },
                MESSAGE_TYPE_MINING_SET_NEW_PREV_HASH,
            )?);
        }
        let kind = channel.kind;
        let share_parent = prepared.prev_share_blockhash();
        if let Some(tokens) = &job.merge_tokens {
            frames.extend(self.disclose_job(channel_id, kind, channel_job_id, tokens)?);
        }
        if let Some(channel) = self.channels.get_mut(&channel_id) {
            channel.longer_jobs.on_job_sent(
                Instant::now(),
                TemplateMark {
                    bch_prev: prev_hash,
                    bch_bits: nbits,
                    share_parent,
                },
            );
        }
        Ok(frames)
    }

    async fn submit(&mut self, submission: Submission) -> Result<Vec<Vec<u8>>, String> {
        let metrics = &self.ctx.metrics;
        let Some(channel) = self.channels.get_mut(&submission.channel_id) else {
            return refuse(metrics, &submission, "invalid-channel-id").await;
        };
        channel.watch_answers(submission.job_id, metrics).await;
        let Some(channel_job) = channel.jobs.get(&submission.job_id) else {
            // A job this channel gave out and has since dropped, two BCH
            // blocks back, is stale; an id it never gave out is invalid.
            if channel.issued(submission.job_id) {
                return refuse(metrics, &submission, "stale-share").await;
            }
            return refuse(metrics, &submission, "invalid-job-id").await;
        };
        let tracker_job_id = channel_job.held.id();
        let Some(job) = self.ctx.tracker_handle.get_job(tracker_job_id) else {
            return refuse(metrics, &submission, "stale-share").await;
        };
        if submission.enonce2.len() != usize::from(EXTRANONCE_SIZE) {
            return refuse(
                metrics,
                &submission,
                ERROR_CODE_SUBMIT_SHARES_BAD_EXTRANONCE_SIZE,
            )
            .await;
        }
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_err(|error| error.to_string())?
            .as_secs();
        // The block's active future time limit bounds the time from above
        // (two hours ahead, twelve minutes under CHIP-2025-03), and a test
        // network's minimum-difficulty rule also bounds the times the job's
        // nBits allow (`BlockTemplate::allows_ntime`).
        if submission.ntime < job.blocktemplate.curtime
            || u64::from(submission.ntime) > self.ctx.max_block_time(&job.blocktemplate, now)
            || !job.blocktemplate.allows_ntime(submission.ntime)
        {
            return refuse(metrics, &submission, "invalid-ntime").await;
        }
        let template_version = job.blocktemplate.version;
        let rolled = submission.version as i32;
        if (rolled ^ template_version) & !self.version_mask != 0 {
            return refuse(
                metrics,
                &submission,
                ERROR_CODE_SUBMIT_SHARES_INVALID_NON_ROLLABLE_VERSION_BIT,
            )
            .await;
        }
        // A standard channel's device hashes the root it was given, so only a
        // miner that rolls its own extranonce needs the coinbase hashed again.
        let merkle_root = match channel_job.merkle_root {
            Some(merkle_root) if submission.enonce2 == channel.standard_enonce2 => merkle_root,
            _ => job
                .merkle_root(&channel.session.enonce1_hex, &submission.enonce2)
                .map_err(|error| error.to_string())?,
        };
        let header = Header {
            version: Version::from_consensus(rolled),
            prev_blockhash: BlockHash::from_str(&job.blocktemplate.previousblockhash)
                .map_err(|error| error.to_string())?,
            merkle_root,
            time: submission.ntime,
            bits: CompactTarget::from_unprefixed_hex(&job.blocktemplate.bits)
                .map_err(|error| error.to_string())?,
            nonce: submission.nonce,
        };
        let block_hash = header.block_hash();
        // The share is credited at the job's channel difficulty, so Hydrapool
        // stores it only when its hash meets the channel target, as SV1 does
        // with the session difficulty. `ignore_difficulty` never opens this.
        let job_difficulty = channel_job.difficulty;
        let credited_difficulty = channel.credit(submission.job_id, block_hash);
        let hash_meets_channel_target = credited_difficulty.is_some();
        let difficulty = credited_difficulty.unwrap_or(job_difficulty);
        let meets_channel_target = self.ctx.ignore_difficulty || hash_meets_channel_target;
        // Only a hash that can be credited is remembered, and it took its
        // work to find. One below every target takes none to make, so
        // remembering those would let one connection fill the node's memory.
        let meets_a_target = job.meets_a_target(header.bits, block_hash);
        if (meets_channel_target || meets_a_target)
            && !self
                .ctx
                .tracker_handle
                .add_share(tracker_job_id, block_hash)
        {
            return refuse(metrics, &submission, "duplicate-share").await;
        }
        let enonce2_hex = hex::encode(&submission.enonce2);
        // The coinbase itself is only needed for a hash worth something: a
        // block, a share, a weak share or a token's win.
        let coinbase = meets_a_target
            .then(|| {
                build_coinbase_from_components(
                    &job.coinbase1,
                    &channel.session.enonce1_hex,
                    &enonce2_hex,
                    &job.coinbase2,
                )
            })
            .transpose()
            .map_err(|error| error.to_string())?;
        // As for SV1, a header that meets the network target is submitted
        // whatever the channel target, and a share that meets the pool target
        // goes to the share chain. The channel target only decides the reply
        // and the accounting below.
        if let Some(coinbase) = &coinbase
            && Target::from_compact(header.bits).is_met_by(block_hash)
        {
            submit_found_block(&self.ctx, header, coinbase.clone(), &job)
                .await
                .map_err(|error| error.to_string())?;
        }
        // A worker named by the share labels it alone; the channel's payout
        // address still owns it.
        let share = SimplePplnsShare::new(
            channel.session.user_id.unwrap_or_default(),
            difficulty,
            channel.session.btcaddress.clone().unwrap_or_default(),
            channel.share_worker_name(submission.worker_name.as_deref()),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_secs())
                .unwrap_or_default(),
            format!("{:016x}", tracker_job_id.0),
            enonce2_hex.clone(),
            format!("{:08x}", submission.nonce),
        );
        emit_pool_share(
            &self.ctx,
            PoolShare {
                job_id: tracker_job_id,
                job: &job,
                header,
                block_hash,
                coinbase: coinbase.as_ref(),
                share: share.clone(),
                meets_credited_difficulty: hash_meets_channel_target,
            },
        )
        .await
        .map_err(|error| error.to_string())?;
        channel.session.last_share_time = Some(SystemTime::now());
        let truediff = get_true_difficulty(&block_hash);
        if meets_channel_target {
            channel
                .session
                .first_accepted_share
                .get_or_insert_with(SystemTime::now);
            channel
                .longer_jobs
                .record_accepted_share(Instant::now(), difficulty);
            channel
                .authorize_named_worker(
                    share.workername.as_deref().unwrap_or_default(),
                    &self.ctx.metrics,
                )
                .await;
            let _ = self
                .ctx
                .metrics
                .record_share_accepted(share, truediff as u64)
                .await;
        }
        let (new_difficulty, _is_first_share) = channel
            .session
            .difficulty_adjuster
            .record_share_submission(truediff, tracker_job_id.0, None, SystemTime::now());
        let mut frames = Vec::with_capacity(2);
        if meets_channel_target {
            frames.push(encode_frame(
                SubmitSharesSuccess {
                    channel_id: submission.channel_id,
                    last_sequence_number: submission.sequence_number,
                    new_submits_accepted_count: 1,
                    new_shares_sum: difficulty,
                },
                MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS,
            )?);
        } else {
            frames.extend(refuse(metrics, &submission, "difficulty-too-low").await?);
        }
        if new_difficulty.is_some() {
            frames.push(channel.set_target_frame(submission.channel_id)?);
        }
        debug!(
            "SV2 share on channel {}: meets channel target {meets_channel_target}",
            submission.channel_id
        );
        if let Some(coinbase) = &coinbase {
            frames.extend(self.token_win_frames(
                submission.channel_id,
                submission.job_id,
                &job,
                &header,
                coinbase,
            )?);
        }
        Ok(frames)
    }
}

pub(crate) fn custom_job_error(
    request: &SetCustomMiningJob<'_>,
    code: &'static str,
) -> Result<Vec<Vec<u8>>, String> {
    Ok(vec![encode_frame(
        SetCustomMiningJobError {
            channel_id: request.channel_id,
            request_id: request.request_id,
            error_code: string_field(code)?,
        },
        MESSAGE_TYPE_SET_CUSTOM_MINING_JOB_ERROR,
    )?])
}

struct Submission {
    channel_id: u32,
    sequence_number: u32,
    job_id: u32,
    nonce: u32,
    ntime: u32,
    version: u32,
    enonce2: Vec<u8>,
    /// The worker the share names with Worker-Specific Hashrate Tracking,
    /// on a connection that negotiated it. `None` counts the share as the
    /// channel's own worker.
    worker_name: Option<String>,
}

/// What the bytes after a `SubmitSharesExtended`'s own fields say about the
/// worker behind its share.
#[derive(Debug, PartialEq, Eq)]
enum NamedWorker<'a> {
    /// No Worker-Specific Hashrate Tracking field, an empty one, or bytes
    /// that are not a whole run of TLV fields.
    Unnamed,
    /// The share's `user_identity`.
    Named(&'a str),
    /// A `user_identity` over [`MAX_USER_IDENTITY_FIELD_LENGTH`] bytes, or
    /// not UTF-8.
    Invalid,
    /// A `user_identity` within its length with a byte outside printable
    /// ASCII (`0x20` to `0x7E`): a `STR0_255` protocol error (sv2-spec PR
    /// #252), which closes the connection.
    NotPrintable,
}

/// The worker a `SubmitSharesExtended` share names in its Worker-Specific
/// Hashrate Tracking field, read from `trailing`, the bytes after the
/// message's own fields. The first such field counts. An empty name names
/// no worker.
fn named_worker(trailing: &[u8]) -> NamedWorker<'_> {
    match tlv_value(trailing, WORKER_TRACKING_EXTENSION, USER_IDENTITY_FIELD) {
        None => NamedWorker::Unnamed,
        Some(value) if value.len() > MAX_USER_IDENTITY_FIELD_LENGTH => NamedWorker::Invalid,
        Some(value) if !is_printable(value) => NamedWorker::NotPrintable,
        Some(value) => match str::from_utf8(value) {
            Ok("") => NamedWorker::Unnamed,
            Ok(name) => NamedWorker::Named(name),
            Err(_) => NamedWorker::Invalid,
        },
    }
}

/// The value of the first TLV field of `extension_type` and `field_type` in
/// `trailing`, the bytes after a message's own fields (sv2-spec 3.4.3).
///
/// `None` without one, and whenever `trailing` is not a whole run of TLV
/// fields: a header cut short, or a length that runs past the end, means
/// the bytes are something else, and they are left alone. Fields of other
/// types are skipped.
///
/// The header's fields are little-endian, as sv2-spec 3.1 serializes every
/// multibyte field and the reference codec (`parsers_sv2`'s `Tlv`) reads
/// them. The `0x0002` extension's own example prints its header big-endian
/// (`00 02 01 00 0A`); the general rule wins, as it does in Knuth, which
/// sends this node named shares.
fn tlv_value(mut trailing: &[u8], extension_type: u16, field_type: u8) -> Option<&[u8]> {
    let mut found = None;
    while !trailing.is_empty() {
        let header = trailing.get(..TLV_HEADER_LENGTH)?;
        let end = TLV_HEADER_LENGTH + usize::from(u16::from_le_bytes([header[3], header[4]]));
        let value = trailing.get(TLV_HEADER_LENGTH..end)?;
        if found.is_none()
            && u16::from_le_bytes([header[0], header[1]]) == extension_type
            && header[2] == field_type
        {
            found = Some(value);
        }
        trailing = &trailing[end..];
    }
    found
}

/// Difficulty ceiling of a session whose job asks for `job_ceiling` in pool
/// `mode`: `None` in Hydrapool mode, which has no share chain, and the job's
/// own ceiling (`PreparedNotifyParams::session_ceiling_difficulty`)
/// otherwise.
fn job_share_difficulty_ceiling(mode: PoolMode, job_ceiling: Option<u64>) -> Option<u64> {
    match mode {
        PoolMode::Hydrapool => None,
        PoolMode::P2poolv2 => job_ceiling,
    }
}

/// Target for a stratum difficulty, as SV1 `mining.set_difficulty` means it:
/// difficulty 1 is the mainnet difficulty-1 target, and difficulty 0 is
/// treated as 1.
pub(crate) fn target_for_difficulty(difficulty: u64) -> Target {
    let divisor = u128::from(difficulty.max(1));
    let dividend = Target::MAX_ATTAINABLE_MAINNET.to_be_bytes();
    let mut quotient = [0u8; 32];
    let mut remainder: u128 = 0;
    for (index, byte) in dividend.iter().enumerate() {
        remainder = (remainder << 8) | u128::from(*byte);
        quotient[index] = (remainder / divisor) as u8;
        remainder %= divisor;
    }
    Target::from_be_bytes(quotient)
}

/// The difficulty of `target` rounded down, at which a hash that meets it is
/// credited.
fn whole_difficulty(target: Target) -> u64 {
    target
        .difficulty(Network::Bitcoin)
        .min(u128::from(u64::MAX)) as u64
}

/// The `max_target` of an open request: a little-endian U256. A malformed
/// one (not 32 bytes) leaves the channel uncapped.
fn device_max_target(max_target: &[u8]) -> Target {
    match <[u8; 32]>::try_from(max_target) {
        Ok(bytes) => Target::from_le_bytes(bytes),
        Err(_) => Target::MAX_ATTAINABLE_MAINNET,
    }
}

/// What an `OpenStandardMiningChannel` or `OpenExtendedMiningChannel`
/// asks for. A standard channel asks for no extranonce space.
struct OpenRequest<'a> {
    kind: ChannelKind,
    request_id: u32,
    user_identity: String,
    nominal_hash_rate: f32,
    max_target: &'a [u8],
    min_extranonce_size: u16,
}

/// The first difficulty of a channel whose client declares
/// `nominal_hash_rate` hashes a second: the difficulty the adjuster settles
/// on for that rate, within the node's minimum and maximum. The SV2 spec has
/// the pool set a channel's first target from this rate, so a small device
/// is not left at a difficulty it needs days to meet. A client that declares
/// nothing usable starts at the node's `start_difficulty`.
fn initial_difficulty(
    nominal_hash_rate: f32,
    start_difficulty: u64,
    minimum_difficulty: u64,
    maximum_difficulty: Option<u64>,
) -> u64 {
    if !nominal_hash_rate.is_finite() || nominal_hash_rate <= 0.0 {
        return start_difficulty;
    }
    let shares_per_second = f64::from(nominal_hash_rate) / HASHES_PER_DIFFICULTY;
    let settled = (shares_per_second / TARGET_DRR).round();
    let difficulty = if settled >= u64::MAX as f64 {
        u64::MAX
    } else {
        settled as u64
    };
    let difficulty = difficulty.max(minimum_difficulty);
    maximum_difficulty.map_or(difficulty, |maximum| difficulty.min(maximum))
}

/// enonce2 the pool fixes for a standard channel. Each channel of a
/// connection has its own random enonce1, so this only has to differ between
/// channels on one connection.
fn standard_enonce2(channel_id: u32) -> [u8; 8] {
    u64::from(channel_id).to_le_bytes()
}

fn u256(bytes: &[u8]) -> Result<U256<'_>, String> {
    U256::new(bytes).map_err(|error| error.to_string())
}

fn b032(bytes: &[u8]) -> Result<B032<'_>, String> {
    B032::new(bytes).map_err(|error| error.to_string())
}

fn open_error(request_id: u32, error_code: &'static str) -> Result<Vec<Vec<u8>>, String> {
    Ok(vec![encode_frame(
        OpenMiningChannelError {
            request_id,
            error_code: string_field(error_code)?,
        },
        MESSAGE_TYPE_OPEN_MINING_CHANNEL_ERROR,
    )?])
}

/// Refuse a submission and count it with the node's refused ones.
async fn refuse(
    metrics: &MetricsHandle,
    submission: &Submission,
    error_code: &'static str,
) -> Result<Vec<Vec<u8>>, String> {
    let _ = metrics.record_share_rejected().await;
    submit_error(submission, error_code)
}

fn submit_error(submission: &Submission, error_code: &'static str) -> Result<Vec<Vec<u8>>, String> {
    Ok(vec![encode_frame(
        SubmitSharesError {
            channel_id: submission.channel_id,
            sequence_number: submission.sequence_number,
            error_code: string_field(error_code)?,
        },
        MESSAGE_TYPE_SUBMIT_SHARES_ERROR,
    )?])
}

#[cfg(test)]
mod tests;
