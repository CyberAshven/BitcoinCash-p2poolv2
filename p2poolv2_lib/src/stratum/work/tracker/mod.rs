// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::block_template::BlockTemplate;
use super::coinbase_tag::ShareChainId;
use super::merge_tokens::MinerTokenJob;
use crate::accounting::payout::payout_tree::PayoutTree;
use crate::shares::share_block::ShareTransaction;
use crate::shares::share_commitment::ShareCommitment;
use crate::shares::weak::WeakShare;
use crate::stratum::work::coinbase::EXTRANONCE_SEPARATOR;
use crate::stratum::work::gbt::compute_merkle_root_from_branches;
use crate::stratum::work::tracker::coinbase2::Coinbase2;
use bitcoin::BlockHash;
use bitcoin::Target;
use bitcoin::hashes::{Hash, HashEngine};
use bitcoin::pow::CompactTarget;
use bitcoin::{TxMerkleNode, Txid};
use dashmap::DashMap;
use hex::FromHexError;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use tracing::debug;
pub mod coinbase2;
pub mod parse_coinbase;

/// How long a job nobody releases stays, at least: the cleanup runs once in
/// this time. A Stratum V2 channel releases its jobs itself ([`HeldJob`]).
const MAX_JOB_AGE_SECS: u64 = 15 * 60; // 15 minutes
/// First id a declared job gets ([`JobTracker::get_next_declared_job_id`]):
/// above every id this node's own jobs take, which start from the
/// nanoseconds since 1970 (below 2^63 until the year 2262).
const DECLARED_JOB_ID_BASE: u64 = 1 << 63;

/// The job id sent to miners.
/// A job id matches a block template.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct JobId(pub u64);

/// Delegate to u64's lower hex
impl std::fmt::LowerHex for JobId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::LowerHex::fmt(&self.0, f)
    }
}

/// Implement Add for JobId
impl std::ops::Add<u64> for JobId {
    type Output = Self;

    fn add(self, rhs: u64) -> Self::Output {
        Self(self.0 + rhs)
    }
}

/// Capture job details to be used when reconstructing the block from a submitted job.
#[derive(Debug, Clone)]
pub struct JobDetails {
    /// False for private Coinbase-only jobs: only the declarator can broadcast.
    pub block_available: bool,
    pub blocktemplate: Arc<BlockTemplate>,
    pub coinbase1: String,
    pub coinbase2: Coinbase2,
    pub generation_timestamp: u64,
    pub share_commitment: Option<ShareCommitment>,
    /// Nanosecond timestamp embedded in the coinbase scriptSig for this job.
    pub coinbase_nsecs: u64,
    /// Merkle branches for the template transactions (excluding coinbase).
    pub template_merkle_branches: Vec<bitcoin::TxMerkleNode>,
    /// Share transactions after the share coinbase, in order. The share
    /// commitment's `share_witness_root` covers exactly these, so a share
    /// found on this job is built with them. Shared by every job on one
    /// notify; empty for declared jobs.
    pub share_transactions: Arc<[ShareTransaction]>,
    /// The miner's token leaves behind output 0, when the node merge-mines
    /// tokens for them: for their disclosure and the proofs of their wins.
    /// `None` for the empty commitment and for declared jobs, whose
    /// declarator holds its own leaves.
    pub merge_tokens: Option<Arc<MinerTokenJob>>,
    /// The exact payout tree committed by this job's coinbase, retained so
    /// a found block's funds can be recovered before share validation.
    pub payout_tree: Option<Arc<PayoutTree>>,
    /// The weak shares a share found on this job carries, which its
    /// commitment's weak root covers. Shared by every job on one notify;
    /// empty on Bitcoin and for declared jobs.
    pub weak_shares: Arc<[WeakShare]>,
    /// The weak target of a Bitcoin Cash job at the minimum
    /// (`shares::weak::parent_weak_target`), as every declared job is: a
    /// submission meeting it but not the share target becomes a weak share.
    /// `None` for heavier jobs and on Bitcoin.
    pub weak_target: Option<Target>,
}

impl JobDetails {
    /// Bytes of the coinbase a miner puts together from this job.
    pub(crate) fn coinbase_size(&self) -> usize {
        self.coinbase1.len() / 2 + EXTRANONCE_SEPARATOR.len() + self.coinbase2.size()
    }

    /// The merkle root a miner hashes on this job with its extranonce.
    ///
    /// The coinbase is hashed as its parts lie in the job, without putting it
    /// together or reading it as a transaction. A pool pays thousands of
    /// miners in it, and every job of every channel needs this, as does every
    /// share of an extended channel.
    pub(crate) fn merkle_root(
        &self,
        enonce1_hex: &str,
        enonce2: &[u8],
    ) -> Result<TxMerkleNode, FromHexError> {
        let mut coinbase = Txid::engine();
        coinbase.input(&hex::decode(&self.coinbase1)?);
        coinbase.input(&hex::decode(enonce1_hex)?);
        coinbase.input(enonce2);
        let [own_head, payouts, own_tail] = self.coinbase2.parts()?;
        coinbase.input(&own_head);
        coinbase.input(&payouts);
        coinbase.input(&own_tail);
        Ok(compute_merkle_root_from_branches(
            Txid::from_engine(coinbase),
            &self.template_merkle_branches,
        ))
    }

    /// Whether a header hash found on this job is worth anything whatever
    /// the miner's own difficulty: it meets the network target `bits`, the
    /// share target or the weak target, or wins one of the job's tokens.
    pub(crate) fn meets_a_target(&self, bits: CompactTarget, block_hash: BlockHash) -> bool {
        let share_target = self
            .share_commitment
            .as_ref()
            .map(|commitment| Target::from_compact(commitment.bits));
        [
            Some(Target::from_compact(bits)),
            share_target,
            self.weak_target,
        ]
        .into_iter()
        .flatten()
        .any(|target| target.is_met_by(block_hash))
            || self
                .merge_tokens
                .as_ref()
                .is_some_and(|tokens| tokens.is_won_by(&block_hash))
    }
}

/// A job its holder still accepts work on, released from the tracker when
/// this is dropped.
///
/// A Stratum V2 channel gets a job at every share-chain move and remembers
/// the newest few. Held this way, a job leaves the tracker when its channel
/// drops it, closes, or goes with its connection, instead of staying until
/// the cleanup: on a pool with thousands of miners those left behind were
/// most of the node's memory.
#[derive(Debug)]
pub(crate) struct HeldJob {
    id: JobId,
    tracker: Arc<JobTracker>,
}

impl HeldJob {
    pub(crate) fn new(id: JobId, tracker: &Arc<JobTracker>) -> Self {
        Self {
            id,
            tracker: Arc::clone(tracker),
        }
    }

    pub(crate) fn id(&self) -> JobId {
        self.id
    }
}

impl Drop for HeldJob {
    fn drop(&mut self) {
        self.tracker.release_job(self.id);
    }
}

/// The size of the pool's coinbase, which the notifier learns for each
/// template and whoever fills the next one leaves room for. Clones share it.
#[derive(Debug, Clone, Default)]
pub struct CoinbaseSize(Arc<AtomicU64>);

impl CoinbaseSize {
    /// Bytes of the largest coinbase in the newest jobs, 0 before the first.
    pub fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }

    /// It takes `bytes` now.
    pub fn set(&self, bytes: u64) {
        self.0.store(bytes, Ordering::Relaxed);
    }
}

/// A template's `bits` and the chain difficulty in force for its parent,
/// recorded together so a template whose chain difficulty cannot be resolved
/// never keeps the previous template's corrected value.
#[derive(Clone, Copy, Debug)]
struct NetworkDifficultySnapshot {
    template_bits: CompactTarget,
    chain_difficulty: Option<f64>,
}

/// Lock-free job tracker using DashMap for concurrent access.
#[derive(Debug)]
pub struct JobTracker {
    job_details: DashMap<JobId, JobDetails>,
    /// The hashes submitted on each job, for duplicate detection (internal
    /// only). A set, since a job can collect many: a miner whose session
    /// difficulty is held down to a small share chain's submits thousands a
    /// second, and searching a list for each cost the square of their number.
    job_shares: DashMap<JobId, HashSet<BlockHash>>,
    latest_job_id: AtomicU64,
    /// The latest job, once its holder released it
    /// ([`Self::release_job`]).
    released_latest: Mutex<Option<JobId>>,
    /// The newest block template's `bits` and, when resolvable, the chain
    /// difficulty in force for its parent. Kept beside the jobs rather than
    /// read off the newest job id: jobs are inserted per miner notify and
    /// expire after [`MAX_JOB_AGE_SECS`], so a tracker without recent miners
    /// would otherwise lose the network difficulty even while templates keep
    /// arriving. Read on every `/hashrate` and `/metrics` request, hence a
    /// lock the readers share.
    latest_network_difficulty: RwLock<Option<NetworkDifficultySnapshot>>,
    /// The share target the newest prepared notify asks miners to meet
    /// (`PoolDifficulty::calculate_target_clamped`, refreshed on every
    /// notify build). Kept like `latest_network_difficulty` rather than derived
    /// from jobs so the current pool difficulty survives job expiry and
    /// reads the same live feed. `None` until the first notify is built.
    pool_target: RwLock<Option<CompactTarget>>,
    /// The share chain the coinbase tag of this node names, whose chain line
    /// `/jd_prepare` writes into the tag of a declared job. `None` until the
    /// notifier starts.
    share_chain_id: RwLock<Option<ShareChainId>>,
    /// Ids for jobs miners declare, apart from `latest_job_id`.
    declared_job_id: AtomicU64,
    /// Refreshed on every notify build of a Bitcoin Cash template, also when
    /// the coinbase is too large for it.
    coinbase_size: CoinbaseSize,
}

impl JobTracker {
    /// Create a new Tracker with timestamp-based initial job ID
    pub fn new() -> Self {
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as u64;
        Self {
            job_details: DashMap::new(),
            job_shares: DashMap::new(),
            latest_job_id: AtomicU64::new(timestamp),
            released_latest: Mutex::new(None),
            latest_network_difficulty: RwLock::new(None),
            pool_target: RwLock::new(None),
            share_chain_id: RwLock::new(None),
            declared_job_id: AtomicU64::new(DECLARED_JOB_ID_BASE),
            coinbase_size: CoinbaseSize::default(),
        }
    }

    /// Insert a block template with the specified job id
    #[allow(clippy::too_many_arguments)] // wiring constructor: each parameter is a distinct collaborator, a params struct would only move the list
    pub fn insert_job(
        &self,
        block_template: Arc<BlockTemplate>,
        coinbase1: String,
        coinbase2: String,
        share_commitment: Option<ShareCommitment>,
        coinbase_nsecs: u64,
        template_merkle_branches: Vec<bitcoin::TxMerkleNode>,
        job_id: JobId,
    ) -> JobId {
        self.insert_job_details(
            job_id,
            JobDetails {
                block_available: true,
                blocktemplate: block_template,
                coinbase1,
                coinbase2: coinbase2.into(),
                generation_timestamp: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs(),
                share_commitment,
                coinbase_nsecs,
                template_merkle_branches,
                share_transactions: Arc::from([]),
                merge_tokens: None,
                payout_tree: None,
                weak_shares: Arc::from([]),
                weak_target: None,
            },
        );
        job_id
    }

    /// Install a fully validated job and initialize its duplicate tracking.
    pub(crate) fn insert_job_details(&self, job_id: JobId, details: JobDetails) {
        self.job_details.insert(job_id, details);
        self.job_shares.insert(job_id, HashSet::new());
    }

    /// Get the next job id, incrementing it atomically
    pub fn get_next_job_id(&self) -> JobId {
        JobId(self.latest_job_id.fetch_add(1, Ordering::SeqCst) + 1)
    }

    /// Get the latest job id without incrementing
    pub fn get_latest_job_id(&self) -> JobId {
        JobId(self.latest_job_id.load(Ordering::SeqCst))
    }

    /// The next id for a job a miner declared (an SV2 custom job). Declared
    /// ids come from their own range, so a declared job never becomes
    /// [`Self::get_latest_job_id`]: the latest job stays the latest one this
    /// node built, which its coinbase metrics, network difficulty and
    /// `/jd_prepare` read with this node's coinbase layout.
    pub fn get_next_declared_job_id(&self) -> JobId {
        JobId(self.declared_job_id.fetch_add(1, Ordering::SeqCst))
    }

    /// Get job details by job id
    pub fn get_job(&self, job_id: JobId) -> Option<JobDetails> {
        self.job_details.get(&job_id).map(|r| r.clone())
    }

    /// The size of the coinbase in the newest jobs.
    pub fn coinbase_size(&self) -> &CoinbaseSize {
        &self.coinbase_size
    }

    /// Record the newest block template's `bits` and, when known, the chain
    /// difficulty in force for its parent.
    ///
    /// Called for every template this node prepares, so the network
    /// difficulty tracks the template feed even when no miner is connected
    /// to receive a job and the job map has been cleaned out. Inserting a
    /// job does not call it: a job a miner declares over SV2 carries the
    /// miner's `bits`, which can be a block behind the node's newest
    /// template, and must not replace them.
    pub fn set_network_difficulty(&self, bits: CompactTarget, chain_difficulty: Option<f64>) {
        let mut slot = self
            .latest_network_difficulty
            .write()
            .expect("network difficulty lock poisoned");
        *slot = Some(NetworkDifficultySnapshot {
            template_bits: bits,
            chain_difficulty,
        });
    }

    /// Record the share chain the coinbase tag of this node names.
    ///
    /// Called when the notifier starts, with the chain line every coinbase
    /// it builds carries, so `/jd_prepare` writes the same one.
    pub fn set_share_chain_id(&self, share_chain_id: ShareChainId) {
        let mut slot = self
            .share_chain_id
            .write()
            .expect("share chain id lock poisoned");
        *slot = Some(share_chain_id);
    }

    /// The share chain the coinbase tag of this node names
    /// ([`Self::set_share_chain_id`]). Returns None until the notifier
    /// starts.
    pub fn share_chain_id(&self) -> Option<ShareChainId> {
        *self
            .share_chain_id
            .read()
            .expect("share chain id lock poisoned")
    }

    /// Record the share target of the newest prepared notify.
    ///
    /// Called once per notify build with the ASERT-clamped target miners
    /// must meet, so the current pool difficulty is readable while no
    /// miner is connected and after the job map has been cleaned out.
    pub fn set_pool_target(&self, target: CompactTarget) {
        let mut slot = self.pool_target.write().expect("pool target lock poisoned");
        *slot = Some(target);
    }

    /// Current pool share difficulty in the share chain's units, from the
    /// newest prepared notify's target ([`Self::set_pool_target`]). Returns
    /// None until the first notify is built. Uses `difficulty_float`, the
    /// same mainnet-relative conversion as
    /// [`Self::get_network_difficulty`], so both gauges share units.
    pub fn get_pool_difficulty(&self) -> Option<f64> {
        let target_bits = *self.pool_target.read().expect("pool target lock poisoned");
        let target = bitcoin::Target::from_compact(target_bits?);
        Some(target.difficulty_float())
    }

    /// Current bitcoin network difficulty: the chain difficulty in force for
    /// the newest prepared template's parent when known, else the difficulty
    /// of its `bits` ([`Self::set_network_difficulty`], refreshed on every
    /// prepared template). Returns None until the first template arrives.
    /// Uses the mainnet-relative difficulty (`difficulty_float`) so it shares
    /// units with the pool's truediffone share difficulties. This lets
    /// Grafana divide work by this value.
    ///
    /// The chain difficulty leaves out the test networks'
    /// minimum-difficulty allowance, so a minimum-difficulty template on
    /// chipnet does not read as difficulty 1.
    ///
    /// Independent of the job map: jobs are per-miner and expire after
    /// [`MAX_JOB_AGE_SECS`], while the template feed is what sets the
    /// network difficulty.
    pub fn get_network_difficulty(&self) -> Option<f64> {
        let snapshot = self
            .latest_network_difficulty
            .read()
            .expect("network difficulty lock poisoned");
        let snapshot = (*snapshot)?;
        if let Some(chain_difficulty) = snapshot.chain_difficulty {
            return Some(chain_difficulty);
        }
        let target = bitcoin::Target::from_compact(snapshot.template_bits);
        Some(target.difficulty_float())
    }

    /// Drop `job_id`, whose holder takes no more work on it.
    ///
    /// The latest job this node built stays, since its coinbase metrics,
    /// `/miner` and `/jd_prepare` read it, until the next time a latest job
    /// is released: one released job is kept at most.
    fn release_job(&self, job_id: JobId) {
        let released = if job_id == self.get_latest_job_id() {
            self.released_latest
                .lock()
                .expect("released job lock poisoned")
                .replace(job_id)
        } else {
            Some(job_id)
        };
        if let Some(released) = released {
            self.job_details.remove(&released);
            self.job_shares.remove(&released);
        }
    }

    /// Jobs held, for tests.
    #[cfg(test)]
    pub(crate) fn job_count(&self) -> usize {
        self.job_details.len()
    }

    /// Hashes remembered over all jobs, for tests.
    #[cfg(test)]
    pub(crate) fn remembered_hashes(&self) -> usize {
        self.job_shares.iter().map(|shares| shares.len()).sum()
    }

    /// Remove job details that are older than the specified duration in seconds
    /// Returns the number of jobs that were removed
    pub fn cleanup_old_jobs(&self, max_age_secs: u64) -> usize {
        let current_time = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        // Counted here and not from the length of the map: other jobs arrive
        // while the old ones go.
        let mut removed = 0;
        self.job_details.retain(|job_id, details| {
            let keep = current_time.saturating_sub(details.generation_timestamp) < max_age_secs;
            if !keep {
                // Also remove shares for this job
                self.job_shares.remove(job_id);
                removed += 1;
            }
            keep
        });

        removed
    }

    /// Forget every job whose template holds one of `txids`, and return how
    /// many were forgotten. The service drops a held out-of-band
    /// transaction once a coin it spends is spent in public; clean jobs
    /// replace the work, but a rig that ignores them could still find a
    /// block on an old job, and a block found on any job this tracker
    /// still holds is submitted. A share for a forgotten job is refused as
    /// stale.
    pub fn forget_jobs_holding(&self, txids: &[bitcoin::Txid]) -> usize {
        if txids.is_empty() {
            return 0;
        }
        let wanted: HashSet<String> = txids.iter().map(|txid| txid.to_string()).collect();
        // Every miner's job on a template shares it, so each is read once.
        let mut templates: HashMap<*const BlockTemplate, (Arc<BlockTemplate>, bool)> =
            HashMap::new();
        // Counted here and not from the length of the map, as above.
        let mut forgotten = 0;
        self.job_details.retain(|job_id, details| {
            let template = &details.blocktemplate;
            let (_, holds_one) = templates.entry(Arc::as_ptr(template)).or_insert_with(|| {
                let mut transactions = template.transactions.iter();
                let holds_one = transactions.any(|held| wanted.contains(&held.txid));
                (Arc::clone(template), holds_one)
            });
            if *holds_one {
                self.job_shares.remove(job_id);
                forgotten += 1;
            }
            !*holds_one
        });
        forgotten
    }

    /// Add a share to shares tracker for duplicate detection.
    /// Returns true if share is newly inserted, false if job not found or share already exists.
    pub fn add_share(&self, job_id: JobId, blockhash: BlockHash) -> bool {
        self.job_shares
            .get_mut(&job_id)
            .is_some_and(|mut shares| shares.insert(blockhash))
    }
}

impl Default for JobTracker {
    fn default() -> Self {
        Self::new()
    }
}

/// Start a new JobTracker and return an Arc to it.
///
/// Also spawns a background cleanup task that periodically removes old jobs.
pub fn start_tracker_actor() -> Arc<JobTracker> {
    let tracker = Arc::new(JobTracker::new());

    // Spawn a task for periodic cleanup
    let cleanup_tracker = tracker.clone();
    tokio::spawn(async move {
        let cleanup_interval = tokio::time::Duration::from_secs(MAX_JOB_AGE_SECS);
        loop {
            tokio::time::sleep(cleanup_interval).await;
            let count = cleanup_tracker.cleanup_old_jobs(MAX_JOB_AGE_SECS);
            if count > 0 {
                debug!("Cleaned up {} old job IDs", count);
            }
        }
    });

    tracker
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shares::auxpow::TokenSplit;
    use crate::shares::merge_mining::MAX_MERGE_MINING_TREE_HEIGHT;
    use crate::stratum::work::merge_tokens::{MergeMinedToken, TokenSet};
    use crate::test_utils::{TEST_COINBASE_NSECS, create_test_commitment};
    use bitcoin::hashes::Hash;

    #[test]
    fn test_declared_job_ids_do_not_move_the_latest_job() {
        let tracker = JobTracker::new();
        let own = tracker.get_next_job_id();

        let declared = tracker.get_next_declared_job_id();
        let declared2 = tracker.get_next_declared_job_id();

        assert_eq!(tracker.get_latest_job_id(), own);
        assert_eq!(declared.0, DECLARED_JOB_ID_BASE);
        assert_eq!(declared2.0, DECLARED_JOB_ID_BASE + 1);
        assert!(own.0 < DECLARED_JOB_ID_BASE);
    }

    #[test]
    fn test_job_id_generation() {
        let tracker = JobTracker::new();
        let initial_job_id = tracker.get_latest_job_id();

        // Get next job id should increment
        let next_job_id = tracker.get_next_job_id();
        assert_eq!(next_job_id.0, initial_job_id.0 + 1);

        // Latest job id should reflect the increment
        let latest_job_id = tracker.get_latest_job_id();
        assert_eq!(latest_job_id.0, next_job_id.0);

        // Multiple calls should continue incrementing
        let next_job_id2 = tracker.get_next_job_id();
        assert_eq!(next_job_id2.0, next_job_id.0 + 1);
    }

    #[tokio::test]
    async fn test_job_id_generation_tracker() {
        let tracker = start_tracker_actor();

        // Get the initial latest job id
        let initial_job_id = tracker.get_latest_job_id();

        // Get next job id should increment
        let next_job_id = tracker.get_next_job_id();
        assert_eq!(next_job_id.0, initial_job_id.0 + 1);

        // Latest job id should reflect the increment
        let latest_job_id = tracker.get_latest_job_id();
        assert_eq!(latest_job_id.0, next_job_id.0);

        // Multiple calls should continue incrementing
        let next_job_id2 = tracker.get_next_job_id();
        assert_eq!(next_job_id2.0, next_job_id.0 + 1);
    }

    #[tokio::test]
    async fn test_get_network_difficulty() {
        let tracker = start_tracker_actor();

        // No template prepared yet -> no difficulty available
        assert!(tracker.get_network_difficulty().is_none());

        let template_str = include_str!(
            "../../../../../p2poolv2_tests/test_data/gbt/signet/gbt-no-transactions.json"
        );
        let template: BlockTemplate = serde_json::from_str(template_str).unwrap();
        let bits = bitcoin::pow::CompactTarget::from_unprefixed_hex(&template.bits).unwrap();
        let expected = bitcoin::Target::from_compact(bits).difficulty_float();

        tracker.set_network_difficulty(bits, None);

        let difficulty = tracker.get_network_difficulty().unwrap();
        assert_eq!(difficulty, expected);
        assert!(difficulty > 0.0);
    }

    #[tokio::test]
    async fn a_declared_job_does_not_move_the_network_difficulty() {
        let tracker = start_tracker_actor();

        let template_str = include_str!(
            "../../../../../p2poolv2_tests/test_data/gbt/signet/gbt-no-transactions.json"
        );
        let template: BlockTemplate = serde_json::from_str(template_str).unwrap();
        let own_bits = bitcoin::pow::CompactTarget::from_unprefixed_hex(&template.bits).unwrap();
        tracker.set_network_difficulty(own_bits, None);
        let expected = bitcoin::Target::from_compact(own_bits).difficulty_float();

        // A miner declares a job on the block before, with other bits.
        let mut declared_template = template.clone();
        declared_template.bits = format!("{:08x}", own_bits.to_consensus() + 1);
        let declared_id = tracker.get_next_declared_job_id();
        tracker.insert_job(
            Arc::new(declared_template),
            "cb1".to_string(),
            "cb2".to_string(),
            Some(create_test_commitment()),
            TEST_COINBASE_NSECS,
            vec![],
            declared_id,
        );

        assert!(tracker.get_job(declared_id).is_some());
        assert_eq!(tracker.get_network_difficulty(), Some(expected));
    }

    #[tokio::test]
    async fn network_difficulty_survives_job_cleanup() {
        let tracker = start_tracker_actor();

        let template_str = include_str!(
            "../../../../../p2poolv2_tests/test_data/gbt/signet/gbt-no-transactions.json"
        );
        let template: BlockTemplate = serde_json::from_str(template_str).unwrap();
        let bits = bitcoin::pow::CompactTarget::from_unprefixed_hex(&template.bits).unwrap();
        let expected = bitcoin::Target::from_compact(bits).difficulty_float();

        tracker.set_network_difficulty(bits, None);
        let job_id = tracker.get_next_job_id();
        tracker.insert_job(
            Arc::new(template),
            "cb1".to_string(),
            "cb2".to_string(),
            Some(create_test_commitment()),
            TEST_COINBASE_NSECS,
            vec![],
            job_id,
        );

        assert_eq!(tracker.cleanup_old_jobs(0), 1);
        assert!(
            tracker.get_job(job_id).is_none(),
            "the job map must actually be empty"
        );
        assert_eq!(tracker.get_network_difficulty(), Some(expected));
    }

    #[tokio::test]
    async fn network_difficulty_follows_the_newest_template_bits() {
        let tracker = start_tracker_actor();

        let old_bits = CompactTarget::from_consensus(0x1b4188f5);
        let new_bits = CompactTarget::from_consensus(0x1b4188f6);
        let old_difficulty = bitcoin::Target::from_compact(old_bits).difficulty_float();
        let new_difficulty = bitcoin::Target::from_compact(new_bits).difficulty_float();

        tracker.set_network_difficulty(old_bits, None);
        assert_eq!(tracker.get_network_difficulty(), Some(old_difficulty));

        tracker.set_network_difficulty(new_bits, None);
        assert_eq!(tracker.get_network_difficulty(), Some(new_difficulty));
    }

    #[tokio::test]
    async fn chain_difficulty_overrides_minimum_difficulty_template_bits() {
        let tracker = start_tracker_actor();
        let minimum_difficulty_bits = CompactTarget::from_consensus(0x1d00_ffff);
        assert!(
            (bitcoin::Target::from_compact(minimum_difficulty_bits).difficulty_float() - 1.0).abs()
                < 1e-12
        );
        let chain_difficulty = 776_294.1;

        tracker.set_network_difficulty(minimum_difficulty_bits, Some(chain_difficulty));

        assert_eq!(
            tracker.get_network_difficulty(),
            Some(chain_difficulty),
            "a minimum-difficulty template must not read as difficulty 1"
        );
    }

    #[tokio::test]
    async fn missing_chain_difficulty_falls_back_to_template_bits() {
        let tracker = start_tracker_actor();
        let bits = CompactTarget::from_consensus(0x1b4188f5);
        let expected = bitcoin::Target::from_compact(bits).difficulty_float();

        tracker.set_network_difficulty(bits, None);

        assert_eq!(tracker.get_network_difficulty(), Some(expected));
    }

    #[tokio::test]
    async fn new_template_without_chain_difficulty_clears_previous_value() {
        let tracker = start_tracker_actor();
        let old_bits = CompactTarget::from_consensus(0x1b4188f5);
        let new_bits = CompactTarget::from_consensus(0x1b4188f6);
        let new_difficulty = bitcoin::Target::from_compact(new_bits).difficulty_float();

        tracker.set_network_difficulty(old_bits, Some(776_294.1));
        tracker.set_network_difficulty(new_bits, None);

        assert_eq!(tracker.get_network_difficulty(), Some(new_difficulty));
    }

    #[tokio::test]
    async fn pool_difficulty_is_none_before_the_first_notify() {
        let tracker = start_tracker_actor();

        assert!(tracker.get_pool_difficulty().is_none());
    }

    #[tokio::test]
    async fn pool_difficulty_follows_the_newest_notify_target() {
        let tracker = start_tracker_actor();

        let old_target = CompactTarget::from_consensus(0x1a4188f5);
        let new_target = CompactTarget::from_consensus(0x1a4188f6);
        let old_difficulty = bitcoin::Target::from_compact(old_target).difficulty_float();
        let new_difficulty = bitcoin::Target::from_compact(new_target).difficulty_float();

        tracker.set_pool_target(old_target);
        assert_eq!(tracker.get_pool_difficulty(), Some(old_difficulty));

        tracker.set_pool_target(new_target);
        assert_eq!(tracker.get_pool_difficulty(), Some(new_difficulty));
    }

    #[tokio::test]
    async fn test_block_template_operations() {
        let template_str = include_str!(
            "../../../../../p2poolv2_tests/test_data/gbt/signet/gbt-no-transactions.json"
        );

        let template: BlockTemplate = serde_json::from_str(template_str).unwrap();
        let cloned_template = template.clone();

        let tracker = start_tracker_actor();

        let job_id = tracker.insert_job(
            Arc::new(template),
            "cb1".to_string(),
            "cb2".to_string(),
            Some(create_test_commitment()),
            TEST_COINBASE_NSECS,
            vec![],
            JobId(1),
        );

        // Test inserting a block template
        assert_eq!(job_id, JobId(1));

        // Test finding the job
        let retrieved_job = tracker.get_job(job_id).unwrap();
        assert_eq!(
            cloned_template.previousblockhash,
            retrieved_job.blocktemplate.previousblockhash
        );
        assert_eq!(retrieved_job.coinbase1, "cb1".to_string());
        assert_eq!(retrieved_job.coinbase2.to_hex(), "cb2");
        let current_timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        assert!(current_timestamp >= retrieved_job.generation_timestamp);
        assert!(current_timestamp - retrieved_job.generation_timestamp <= 5);

        // Test with non-existent job id
        let retrieved_job = tracker.get_job(JobId(9997));
        assert!(retrieved_job.is_none());
    }

    #[tokio::test]
    async fn test_job_cleanup() {
        let template_str = include_str!(
            "../../../../../p2poolv2_tests/test_data/gbt/signet/gbt-no-transactions.json"
        );

        let template: BlockTemplate = serde_json::from_str(template_str).unwrap();

        // Create tracker directly
        let tracker = JobTracker::new();

        // Insert jobs with different timestamps
        let old_job_id = JobId(1);
        tracker.insert_job(
            Arc::new(template.clone()),
            "old_cb1".to_string(),
            "old_cb2".to_string(),
            Some(create_test_commitment()),
            TEST_COINBASE_NSECS,
            vec![],
            old_job_id,
        );

        // Manually set an old timestamp (20 minutes ago)
        let current_time = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        if let Some(mut job) = tracker.job_details.get_mut(&old_job_id) {
            job.generation_timestamp = current_time - (20 * 60);
        }

        // Insert a new job
        let new_job_id = JobId(2);
        tracker.insert_job(
            Arc::new(template.clone()),
            "new_cb1".to_string(),
            "new_cb2".to_string(),
            None,
            TEST_COINBASE_NSECS,
            vec![],
            new_job_id,
        );

        // Verify both jobs exist
        assert!(tracker.job_details.contains_key(&old_job_id));
        assert!(tracker.job_details.contains_key(&new_job_id));

        // Run cleanup (15 minutes max age)
        let removed = tracker.cleanup_old_jobs(15 * 60);
        assert_eq!(removed, 1);

        // Verify only the new job remains
        assert!(!tracker.job_details.contains_key(&old_job_id));
        assert!(tracker.job_details.contains_key(&new_job_id));

        // Test with tracker
        let tracker = start_tracker_actor();

        // Insert a job
        let job_id = tracker.insert_job(
            Arc::new(template.clone()),
            "actor_cb1".to_string(),
            "actor_cb2".to_string(),
            None,
            TEST_COINBASE_NSECS,
            vec![],
            JobId(3),
        );

        // Cleanup with 0 max age should remove all jobs
        let removed = tracker.cleanup_old_jobs(0);
        assert_eq!(removed, 1);

        // Verify job was removed
        let result = tracker.get_job(job_id);
        assert!(result.is_none());
    }

    /// Jobs arrive on other connections while the old ones go. Each job that
    /// goes counts once, whatever arrives meanwhile.
    #[test]
    fn jobs_that_arrive_during_a_cleanup_do_not_change_its_count() {
        let template: BlockTemplate = serde_json::from_str(include_str!(
            "../../../../../p2poolv2_tests/test_data/gbt/signet/gbt-no-transactions.json"
        ))
        .unwrap();
        let template = Arc::new(template);
        let tracker = JobTracker::new();
        let mut removed = 0;
        std::thread::scope(|scope| {
            let arrivals = scope.spawn(|| {
                for job_id in 0..5_000 {
                    tracker.insert_job(
                        Arc::clone(&template),
                        String::new(),
                        String::new(),
                        None,
                        TEST_COINBASE_NSECS,
                        vec![],
                        JobId(job_id),
                    );
                }
            });
            while !arrivals.is_finished() {
                removed += tracker.cleanup_old_jobs(0);
            }
        });
        removed += tracker.cleanup_old_jobs(0);

        assert_eq!(removed, 5_000);
        assert_eq!(tracker.job_count(), 0);
        assert_eq!(tracker.cleanup_old_jobs(0), 0);
    }

    #[test]
    fn jobs_that_arrive_while_others_are_forgotten_do_not_change_the_count() {
        let held = crate::test_utils::bch_template_transaction(1);
        let mut template: BlockTemplate = serde_json::from_str(include_str!(
            "../../../../../p2poolv2_tests/test_data/gbt/signet/gbt-no-transactions.json"
        ))
        .unwrap();
        template.transactions.push(held.clone());
        let template = Arc::new(template);
        let txids: [bitcoin::Txid; 1] = [held.txid.parse().unwrap()];
        let tracker = JobTracker::new();
        let mut forgotten = 0;
        std::thread::scope(|scope| {
            let arrivals = scope.spawn(|| {
                for job_id in 0..5_000 {
                    tracker.insert_job(
                        Arc::clone(&template),
                        String::new(),
                        String::new(),
                        None,
                        TEST_COINBASE_NSECS,
                        vec![],
                        JobId(job_id),
                    );
                }
            });
            while !arrivals.is_finished() {
                forgotten += tracker.forget_jobs_holding(&txids);
            }
        });
        forgotten += tracker.forget_jobs_holding(&txids);

        assert_eq!(forgotten, 5_000);
        assert_eq!(tracker.job_count(), 0);
        assert_eq!(tracker.forget_jobs_holding(&txids), 0);
    }

    #[test]
    fn forgetting_a_txid_forgets_only_the_jobs_holding_it() {
        use bitcoin::hashes::Hash as _;
        let template_str = include_str!(
            "../../../../../p2poolv2_tests/test_data/gbt/signet/gbt-no-transactions.json"
        );
        let plain: BlockTemplate = serde_json::from_str(template_str).unwrap();
        let dropped: bitcoin::Txid =
            "0101010101010101010101010101010101010101010101010101010101010101"
                .parse()
                .unwrap();
        let kept: bitcoin::Txid =
            "0202020202020202020202020202020202020202020202020202020202020202"
                .parse()
                .unwrap();
        let holding = |txid: bitcoin::Txid| {
            let mut template = plain.clone();
            template
                .transactions
                .push(crate::stratum::work::block_template::TemplateTransaction {
                    data: String::new(),
                    txid: txid.to_string(),
                    hash: txid.to_string(),
                    depends: Vec::new(),
                    fee: 0,
                    sigops: 0,
                    weight: 0,
                });
            Arc::new(template)
        };
        let tracker = JobTracker::new();
        for (job_id, template) in [
            (JobId(1), holding(dropped)),
            (JobId(2), holding(kept)),
            (JobId(3), Arc::new(plain.clone())),
            (JobId(4), holding(dropped)),
        ] {
            tracker.insert_job(
                template,
                String::new(),
                String::new(),
                None,
                TEST_COINBASE_NSECS,
                vec![],
                job_id,
            );
        }
        assert_eq!(tracker.forget_jobs_holding(&[]), 0);
        assert_eq!(tracker.forget_jobs_holding(&[dropped]), 2);
        assert!(tracker.get_job(JobId(1)).is_none());
        assert!(tracker.get_job(JobId(4)).is_none());
        assert!(!tracker.add_share(JobId(1), bitcoin::BlockHash::all_zeros()));
        assert!(tracker.get_job(JobId(2)).is_some());
        assert!(tracker.get_job(JobId(3)).is_some());
        assert_eq!(tracker.forget_jobs_holding(&[dropped]), 0);
    }

    #[test]
    fn a_clone_of_the_coinbase_size_follows_it() {
        let tracker = JobTracker::new();
        let clone = tracker.coinbase_size().clone();
        assert_eq!(clone.get(), 0);
        tracker.coinbase_size().set(2_370);
        assert_eq!(clone.get(), 2_370);
    }

    /// Miners' jobs on one template go or stay together, whatever other
    /// template the jobs between them are on.
    #[test]
    fn jobs_that_share_a_template_are_forgotten_together() {
        let plain: BlockTemplate = serde_json::from_str(include_str!(
            "../../../../../p2poolv2_tests/test_data/gbt/signet/gbt-no-transactions.json"
        ))
        .unwrap();
        let held = crate::test_utils::bch_template_transaction(1);
        let mut holding = plain.clone();
        holding.transactions.push(held.clone());
        // The first two hold it, each a template of its own.
        let templates = [holding.clone(), holding, plain].map(Arc::new);
        let tracker = JobTracker::new();
        for job_id in 0..30 {
            tracker.insert_job(
                Arc::clone(&templates[job_id % 3]),
                String::new(),
                String::new(),
                None,
                TEST_COINBASE_NSECS,
                vec![],
                JobId(job_id as u64),
            );
        }
        assert_eq!(
            tracker.forget_jobs_holding(&[held.txid.parse().unwrap()]),
            20
        );
        for job_id in 0..30 {
            let is_kept = tracker.get_job(JobId(job_id)).is_some();
            assert_eq!(is_kept, job_id % 3 == 2, "{job_id}");
        }
        assert_eq!(
            templates.map(|template| Arc::strong_count(&template)),
            [1, 1, 11]
        );
    }

    #[test]
    fn test_add_share_rejects_duplicates() {
        let template_str = include_str!(
            "../../../../../p2poolv2_tests/test_data/gbt/signet/gbt-no-transactions.json"
        );
        let template: BlockTemplate = serde_json::from_str(template_str).unwrap();

        let tracker = JobTracker::new();
        let job_id = JobId(1);

        // Insert a job
        tracker.insert_job(
            Arc::new(template),
            "cb1".to_string(),
            "cb2".to_string(),
            None,
            TEST_COINBASE_NSECS,
            vec![],
            job_id,
        );

        // Create a test blockhash
        let blockhash: BlockHash =
            "0000000000000000000000000000000000000000000000000000000000000001"
                .parse()
                .unwrap();

        // First add should succeed (returns true for newly inserted)
        assert!(tracker.add_share(job_id, blockhash));

        // Second add of same blockhash should fail (returns false for duplicate)
        assert!(!tracker.add_share(job_id, blockhash));

        // Third add should still fail
        assert!(!tracker.add_share(job_id, blockhash));

        // Adding a different blockhash should succeed
        let blockhash2: BlockHash =
            "0000000000000000000000000000000000000000000000000000000000000002"
                .parse()
                .unwrap();
        assert!(tracker.add_share(job_id, blockhash2));

        // But adding blockhash2 again should fail
        assert!(!tracker.add_share(job_id, blockhash2));

        // Adding to non-existent job should return false
        let non_existent_job = JobId(999);
        assert!(!tracker.add_share(non_existent_job, blockhash));
    }

    #[test]
    fn test_concurrent_access() {
        use std::thread;

        let tracker = Arc::new(JobTracker::new());

        // Get the initial job ID before spawning threads
        let initial_id = tracker.get_latest_job_id();

        // Spawn multiple threads doing concurrent operations
        let mut trackers = vec![];

        for _ in 0..10 {
            let tracker_clone = tracker.clone();
            let tracker = thread::spawn(move || {
                // Each thread gets job IDs
                for _ in 0..100 {
                    let _job_id = tracker_clone.get_next_job_id();
                }
            });
            trackers.push(tracker);
        }

        // Wait for all threads
        for tracker in trackers {
            tracker.join().unwrap();
        }

        // Should have incremented 1000 times total (10 threads * 100 iterations)
        let final_id = tracker.get_latest_job_id();
        assert_eq!(final_id.0, initial_id.0 + 1000);
    }

    /// A job on `tracker` under its next id.
    fn insert_next_job(tracker: &JobTracker) -> JobId {
        let template: BlockTemplate = serde_json::from_str(include_str!(
            "../../../../../p2poolv2_tests/test_data/gbt/signet/gbt-no-transactions.json"
        ))
        .unwrap();
        tracker.insert_job(
            Arc::new(template),
            "cb1".to_string(),
            "cb2".to_string(),
            Some(create_test_commitment()),
            TEST_COINBASE_NSECS,
            vec![],
            tracker.get_next_job_id(),
        )
    }

    #[test]
    fn a_job_leaves_the_tracker_with_its_holder() {
        let tracker = Arc::new(JobTracker::new());
        let first = insert_next_job(&tracker);
        let second = insert_next_job(&tracker);
        let held = HeldJob::new(first, &tracker);
        assert!(tracker.get_job(first).is_some());

        drop(held);

        assert!(tracker.get_job(first).is_none());
        assert!(!tracker.add_share(first, BlockHash::all_zeros()));
        assert!(tracker.get_job(second).is_some());
    }

    #[test]
    fn the_latest_job_outlives_its_holder() {
        let tracker = Arc::new(JobTracker::new());
        let latest = insert_next_job(&tracker);

        drop(HeldJob::new(latest, &tracker));

        assert!(tracker.get_job(latest).is_some());
    }

    #[test]
    fn only_one_released_latest_job_is_kept() {
        let tracker = Arc::new(JobTracker::new());
        let first = insert_next_job(&tracker);
        drop(HeldJob::new(first, &tracker));
        let second = insert_next_job(&tracker);

        drop(HeldJob::new(second, &tracker));

        assert!(tracker.get_job(first).is_none());
        assert!(tracker.get_job(second).is_some());
        assert_eq!(tracker.job_count(), 1);
    }

    /// Network, share and weak targets for [`job_with_targets`], hardest
    /// first.
    const NETWORK_BITS: u32 = 0x1a00ffff;
    const SHARE_BITS: u32 = 0x1b00ffff;
    const WEAK_BITS: u32 = 0x1c00ffff;
    const TOKEN_BITS: u32 = 0x1d00ffff;

    /// A job at the share and weak target above.
    fn job_with_targets() -> JobDetails {
        let tracker = JobTracker::new();
        let job_id = insert_next_job(&tracker);
        let mut job = tracker.get_job(job_id).unwrap();
        job.share_commitment.as_mut().unwrap().bits = CompactTarget::from_consensus(SHARE_BITS);
        job.weak_target = Some(Target::from_compact(CompactTarget::from_consensus(
            WEAK_BITS,
        )));
        job
    }

    /// The hash whose number is the target of `bits`.
    fn hash_at(bits: u32) -> BlockHash {
        let target = Target::from_compact(CompactTarget::from_consensus(bits));
        BlockHash::from_byte_array(target.to_le_bytes())
    }

    /// The hash one above the target of `bits`, whose lowest byte is zero.
    fn hash_just_above(bits: u32) -> BlockHash {
        let target = Target::from_compact(CompactTarget::from_consensus(bits));
        let mut bytes = target.to_le_bytes();
        bytes[0] += 1;
        BlockHash::from_byte_array(bytes)
    }

    #[test]
    fn a_hash_at_the_weak_target_meets_one() {
        let network_bits = CompactTarget::from_consensus(NETWORK_BITS);

        assert!(job_with_targets().meets_a_target(network_bits, hash_at(WEAK_BITS)));
    }

    #[test]
    fn a_hash_just_above_the_weak_target_meets_none() {
        let network_bits = CompactTarget::from_consensus(NETWORK_BITS);

        assert!(!job_with_targets().meets_a_target(network_bits, hash_just_above(WEAK_BITS)));
    }

    #[test]
    fn without_a_weak_target_the_share_target_decides() {
        let network_bits = CompactTarget::from_consensus(NETWORK_BITS);
        let mut job = job_with_targets();
        job.weak_target = None;

        assert!(job.meets_a_target(network_bits, hash_at(SHARE_BITS)));
        assert!(!job.meets_a_target(network_bits, hash_just_above(SHARE_BITS)));
    }

    #[test]
    fn without_a_share_the_network_target_decides() {
        let network_bits = CompactTarget::from_consensus(NETWORK_BITS);
        let mut job = job_with_targets();
        job.weak_target = None;
        job.share_commitment = None;

        assert!(job.meets_a_target(network_bits, hash_at(NETWORK_BITS)));
        assert!(!job.meets_a_target(network_bits, hash_just_above(NETWORK_BITS)));
    }

    /// A win is logged, so a hash below every target of the job's that wins
    /// a token counts too.
    #[test]
    fn a_hash_that_wins_a_token_counts() {
        let network_bits = CompactTarget::from_consensus(NETWORK_BITS);
        let tokens = TokenSet::new(vec![MergeMinedToken {
            category: [0x11; 32],
            lock_hash: [0x22; 32],
            state_hash: [0xaa; 32],
            target_bits: TOKEN_BITS,
            max_height: MAX_MERGE_MINING_TREE_HEIGHT,
        }])
        .unwrap();
        let mut job = job_with_targets();
        job.merge_tokens = Some(Arc::new(tokens.miner_job(&[0x51], TokenSplit::default())));

        assert!(job.meets_a_target(network_bits, hash_at(TOKEN_BITS)));
        assert!(!job.meets_a_target(network_bits, hash_just_above(TOKEN_BITS)));
    }
}
