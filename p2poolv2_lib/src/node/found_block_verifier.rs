// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Verify candidate Bitcoin Cash finds against BCHN without blocking share
//! confirmation. A header meeting its claimed target is only a candidate.
//!
//! An accepted pool block is checked again each time BCHN's best block
//! changes, until BCHN has finalized its height: a block a Bitcoin Cash
//! reorganisation takes out of BCHN's best chain is recorded as orphaned,
//! and restored if BCHN reorganises back to it.

use crate::accounting::stats::metrics::MetricsHandle;
use crate::shares::bch_asert::TickSchedule;
#[cfg(test)]
#[mockall_double::double]
use crate::shares::chain::chain_store_handle::ChainStoreHandle;
#[cfg(not(test))]
use crate::shares::chain::chain_store_handle::ChainStoreHandle;
use crate::store::found_block::{EffortSnapshot, FoundBlock, FoundBlockStatus};
use bitcoin::BlockHash;
use bitcoindrpc::BitcoindRpcClient;
use std::collections::HashSet;
use std::time::Duration;
use tokio::time::{MissedTickBehavior, interval, timeout};
use tracing::{debug, info, warn};

/// Bound work per round so unavailable and forged candidates cannot monopolize
/// BCHN. A rotating cursor lets later candidates progress on subsequent rounds.
const CANDIDATES_PER_ROUND: usize = 32;
const VERIFICATION_INTERVAL: Duration = Duration::from_secs(5);
const VERIFICATION_TIMEOUT: Duration = Duration::from_secs(5);

/// BCHN finalizes blocks this many ticks deep and will not reorganise below
/// them (`-maxreorgticks`, CHIP-2025-03): 10 ten-minute blocks or 100
/// one-minute blocks. A candidate at least this far below BCHN's tip, with
/// another block at its height, can never be accepted.
const BCHN_FINALIZATION_TICKS: i64 = 6_000;

/// Accepted and orphaned pool blocks read for a recheck, highest first.
/// BCHN holds fewer blocks than this within [`BCHN_FINALIZATION_TICKS`] of
/// its tip at any block interval down to six seconds, so every pool block
/// it could still reorganise is among them.
const RECHECK_SCAN_LIMIT: usize = 1_024;

pub(crate) struct FoundBlockVerifier {
    client: BitcoindRpcClient,
    store: ChainStoreHandle,
    metrics: MetricsHandle,
    next_candidate: usize,
    initialized: bool,
    /// Existing records and candidates seen while syncing must not reset the
    /// runtime effort counter when a historical block is finally verified.
    historical_candidates: HashSet<BlockHash>,
    /// Candidates BCHN can no longer accept, skipped until a restart. A
    /// share can claim a target its BCH header does not meet on BCH, so
    /// without this such candidates would be queried forever.
    settled: HashSet<BlockHash>,
    /// BCHN's tip height for this round, read at most once and only when a
    /// candidate's height holds another block.
    round_tip: Option<Option<u64>>,
    /// The network's pins, which count a candidate's depth in ticks by
    /// height while the known headers cannot.
    tick_schedule: TickSchedule,
    /// BCHN's best block when every accepted and orphaned pool block it
    /// had not finalized was last checked against it. Until BCHN's best
    /// block changes, no reorganisation can have moved any of them.
    rechecked_tip: Option<BlockHash>,
    /// Pool blocks still to check against `recheck_queue_tip`, at most
    /// [`CANDIDATES_PER_ROUND`] a round.
    recheck_queue: Vec<(FoundBlock, FoundBlockStatus)>,
    /// BCHN's best block when `recheck_queue` was read.
    recheck_queue_tip: Option<BlockHash>,
    /// Whether a block in `recheck_queue` could not be checked, so the
    /// queue is read again rather than its tip counted as rechecked.
    recheck_deferred: bool,
}

impl FoundBlockVerifier {
    pub(crate) fn new(
        client: BitcoindRpcClient,
        store: ChainStoreHandle,
        metrics: MetricsHandle,
    ) -> Self {
        Self {
            client,
            store,
            metrics,
            next_candidate: 0,
            initialized: false,
            historical_candidates: HashSet::with_capacity(CANDIDATES_PER_ROUND),
            settled: HashSet::with_capacity(CANDIDATES_PER_ROUND),
            round_tip: None,
            tick_schedule: TickSchedule::TEN_MINUTES,
            rechecked_tip: None,
            recheck_queue: Vec::new(),
            recheck_queue_tip: None,
            recheck_deferred: false,
        }
    }

    /// The verifier for a network whose pins are `tick_schedule`, for when
    /// the known headers cannot count a candidate's depth. Without it, that
    /// count takes every block as a ten-minute block.
    pub(crate) fn with_tick_schedule(mut self, tick_schedule: TickSchedule) -> Self {
        self.tick_schedule = tick_schedule;
        self
    }

    /// How many ticks the block at `height` on BCHN's best chain, `at_height`,
    /// is below BCHN's tip at `tip_height`: from the two blocks' known
    /// headers, or by the network's pins while either is not known.
    fn ticks_below_tip(&self, at_height: BlockHash, height: u32, tip_height: u32) -> i64 {
        let known = |hash: &BlockHash| self.store.get_bch_header(hash).ok().flatten();
        let tip = self
            .store
            .get_bch_best_hash(tip_height)
            .ok()
            .flatten()
            .and_then(|tip| known(&tip))
            .filter(|tip| tip.height == tip_height);
        match (tip, known(&at_height)) {
            (Some(tip), Some(block)) => tip.ticks - block.ticks,
            _ => self.tick_schedule.ticks(tip_height) - self.tick_schedule.ticks(height),
        }
    }

    /// Retry unverified candidates until BCHN reports them in its best chain.
    /// RPC and local store failures defer accounting; neither changes share
    /// validity nor stops the mining or organisation workers.
    pub(crate) async fn run(mut self) {
        let mut timer = interval(VERIFICATION_INTERVAL);
        timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            timer.tick().await;
            self.verify_round().await;
        }
    }

    async fn verify_round(&mut self) {
        self.round_tip = None;
        self.verify_candidates().await;
        self.recheck_round().await;
    }

    async fn verify_candidates(&mut self) {
        let candidates: Vec<FoundBlock> = match self.store.get_candidate_found_blocks() {
            Ok(candidates) => candidates
                .into_iter()
                .filter(|candidate| !self.settled.contains(&candidate.bitcoin_blockhash))
                .collect(),
            Err(error) => {
                warn!("Cannot read candidate Bitcoin Cash finds: {error}");
                return;
            }
        };
        if !self.initialized || !self.store.is_current() {
            self.historical_candidates.extend(
                candidates
                    .iter()
                    .map(|candidate| candidate.bitcoin_blockhash),
            );
        }
        self.initialized = true;
        if candidates.is_empty() {
            self.next_candidate = 0;
            return;
        }
        let start = self.next_candidate % candidates.len();
        let count = candidates.len().min(CANDIDATES_PER_ROUND);
        for offset in 0..count {
            let candidate = &candidates[(start + offset) % candidates.len()];
            self.verify_candidate(candidate).await;
        }
        self.next_candidate = (start + count) % candidates.len();
    }

    /// Check accepted and orphaned pool blocks against BCHN's best chain
    /// once each time its best block changes, at most
    /// [`CANDIDATES_PER_ROUND`] a round, until BCHN has finalized their
    /// heights. While BCHN's best block stays the same, a round costs one
    /// `getbestblockhash` when there are pool blocks, and nothing without.
    async fn recheck_round(&mut self) {
        if self.recheck_queue.is_empty() && !self.read_recheck_queue().await {
            return;
        }
        for _ in 0..CANDIDATES_PER_ROUND {
            let Some((found_block, status)) = self.recheck_queue.pop() else {
                break;
            };
            if !self.recheck(&found_block, status).await {
                self.recheck_deferred = true;
            }
        }
        if self.recheck_queue.is_empty() {
            if !self.recheck_deferred {
                self.rechecked_tip = self.recheck_queue_tip;
            }
            self.recheck_deferred = false;
        }
    }

    /// Read the pool blocks BCHN has not finalized into `recheck_queue`
    /// when its best block has changed since the last full recheck.
    /// Returns whether there is anything to check. The blocks are read
    /// highest first and the walk stops at the first one BCHN has
    /// finalized, since every lower block is deeper still.
    async fn read_recheck_queue(&mut self) -> bool {
        let latest = match self
            .store
            .get_latest_accepted_and_orphaned_found_blocks(RECHECK_SCAN_LIMIT)
        {
            Ok(latest) => latest,
            Err(error) => {
                warn!("Cannot read accepted pool blocks to recheck: {error}");
                return false;
            }
        };
        if latest.is_empty() {
            return false;
        }
        let best = match timeout(VERIFICATION_TIMEOUT, self.client.get_best_block_hash()).await {
            Ok(Ok(best)) => match best.parse::<BlockHash>() {
                Ok(best) => best,
                Err(error) => {
                    debug!("The node reported an unreadable best block {best}: {error}");
                    return false;
                }
            },
            Ok(Err(error)) => {
                debug!("The node cannot report its best block yet: {error}");
                return false;
            }
            Err(_) => {
                warn!("The node timed out reporting its best block");
                return false;
            }
        };
        if self.rechecked_tip == Some(best) {
            return false;
        }
        let Some(tip) = self
            .tip_height()
            .await
            .and_then(|tip| u32::try_from(tip).ok())
        else {
            return false;
        };
        let mut queue: Vec<(FoundBlock, FoundBlockStatus)> = latest
            .into_iter()
            .take_while(|(found_block, _)| !self.is_final(found_block, tip))
            .collect();
        // Checked from the back: the highest, likeliest to move, first.
        queue.reverse();
        if queue.is_empty() {
            self.rechecked_tip = Some(best);
            return false;
        }
        self.recheck_queue = queue;
        self.recheck_queue_tip = Some(best);
        true
    }

    /// Whether BCHN has finalized the height of `found_block`, with its tip
    /// at `tip`: a reorganisation can no longer move a block there.
    fn is_final(&self, found_block: &FoundBlock, tip: u32) -> bool {
        match u32::try_from(found_block.bitcoin_height) {
            Ok(height) if tip >= height => {
                self.ticks_below_tip(found_block.bitcoin_blockhash, height, tip)
                    >= BCHN_FINALIZATION_TICKS
            }
            _ => false,
        }
    }

    /// Check one accepted or orphaned pool block against the block BCHN's
    /// best chain holds at its height, and move it when that has changed.
    /// Returns false when the check could not be made, so it is made again:
    /// an RPC error, a time-out or a store error never marks a block.
    async fn recheck(&self, found_block: &FoundBlock, status: FoundBlockStatus) -> bool {
        let block_hash = found_block.bitcoin_blockhash;
        let height = found_block.bitcoin_height;
        let reported = timeout(VERIFICATION_TIMEOUT, self.client.get_block_hash(height)).await;
        let in_best_chain = match reported {
            Ok(Ok(reported)) => match reported.parse::<BlockHash>() {
                Ok(reported) => reported == block_hash,
                Err(error) => {
                    debug!("The node reported an unreadable block {reported} at {height}: {error}");
                    return false;
                }
            },
            Ok(Err(error)) => {
                debug!("The node cannot recheck pool block {block_hash} yet: {error}");
                return false;
            }
            Err(_) => {
                warn!("The node timed out rechecking pool block {block_hash}");
                return false;
            }
        };
        let moved = match (status, in_best_chain) {
            (FoundBlockStatus::Accepted, false) => {
                self.store
                    .record_orphaned_found_block(found_block.clone())
                    .await
            }
            (FoundBlockStatus::Orphaned, true) => {
                self.store
                    .restore_orphaned_found_block(found_block.clone())
                    .await
            }
            _ => return true,
        };
        match moved {
            Ok(true) if in_best_chain => {
                info!("Orphaned pool block {block_hash} at {height} is back in the node's chain");
                true
            }
            Ok(true) => {
                warn!(
                    "Pool block {block_hash} at {height} left the node's chain; \
                     recorded as orphaned"
                );
                true
            }
            Ok(false) => true,
            Err(error) => {
                warn!("Cannot record the node's chain on pool block {block_hash}: {error}");
                false
            }
        }
    }

    /// BCHN's best chain height, or `None` when BCHN cannot say. Without it
    /// no candidate is settled this round.
    async fn tip_height(&mut self) -> Option<u64> {
        if let Some(tip) = self.round_tip {
            return tip;
        }
        let tip = match timeout(VERIFICATION_TIMEOUT, self.client.getblockchaininfo()).await {
            Ok(Ok(info)) => info.blocks,
            _ => None,
        };
        self.round_tip = Some(tip);
        tip
    }

    /// Trust the node's chain hash at the declared height, never the header's
    /// own nBits, and persist acceptance before changing any found metrics.
    async fn verify_candidate(&mut self, candidate: &FoundBlock) {
        let block_hash = candidate.bitcoin_blockhash;
        let reported = timeout(
            VERIFICATION_TIMEOUT,
            self.client.get_block_hash(candidate.bitcoin_height),
        )
        .await;
        match reported {
            Ok(Ok(reported))
                if reported
                    .parse::<BlockHash>()
                    .is_ok_and(|reported| reported == block_hash) =>
            {
                match self
                    .store
                    .record_accepted_found_block(candidate.clone())
                    .await
                {
                    Ok(true) => {
                        info!("The node confirmed pool block {block_hash} in its chain");
                        let historical = self.historical_candidates.remove(&block_hash);
                        if !historical && self.store.is_current() {
                            self.record_effort_snapshot(candidate).await;
                        }
                    }
                    Ok(false) => {}
                    Err(error) => {
                        warn!(
                            "Cannot record the node's acceptance of pool block {block_hash}: {error}"
                        )
                    }
                }
            }
            Ok(Ok(reported)) => {
                let height = u32::try_from(candidate.bitcoin_height).ok();
                let at_height = reported.parse::<BlockHash>().ok();
                let tip = self
                    .tip_height()
                    .await
                    .and_then(|tip| u32::try_from(tip).ok());
                let finalized = match (height, at_height, tip) {
                    (Some(height), Some(at_height), Some(tip)) if tip >= height => {
                        self.ticks_below_tip(at_height, height, tip) >= BCHN_FINALIZATION_TICKS
                    }
                    _ => false,
                };
                if finalized {
                    info!(
                        "Candidate pool block {block_hash} lost its height to a final BCHN block; \
                         no longer checking it"
                    );
                    self.settled.insert(block_hash);
                } else {
                    debug!("Candidate pool block {block_hash} is not in the node's chain");
                }
            }
            Ok(Err(error)) => {
                debug!("The node cannot confirm candidate pool block {block_hash} yet: {error}");
            }
            Err(_) => warn!("The node timed out checking candidate pool block {block_hash}"),
        }
    }

    /// Take the pre-reset work from the metrics actor and keep it against
    /// the candidate BCHN just confirmed. The network difficulty comes from
    /// the candidate's share header: BCHN confirmed the block hash, so
    /// those bits are the network difficulty at that height. A header that
    /// cannot be read leaves the difficulty off the snapshot rather than
    /// dropping the work, and a snapshot that cannot be written only costs
    /// the annotation: the accepted record already stands.
    async fn record_effort_snapshot(&self, candidate: &FoundBlock) {
        let network_difficulty = match self.store.get_share_header(&candidate.share_blockhash) {
            Ok(share_header) => Some(share_header.bitcoin_network_difficulty()),
            Err(error) => {
                warn!(
                    "Cannot read the share header of block {} for its effort: {error}",
                    candidate.bitcoin_blockhash
                );
                None
            }
        };
        let work = match self.metrics.reset_block_effort().await {
            Ok(work) => work,
            Err(error) => {
                warn!(
                    "Metrics actor stopped, effort not reset for block {}: {error}",
                    candidate.bitcoin_blockhash
                );
                return;
            }
        };
        let snapshot = EffortSnapshot {
            work,
            network_difficulty,
        };
        if let Err(error) = self
            .store
            .set_accepted_found_block_effort(candidate.bitcoin_blockhash, snapshot)
            .await
        {
            warn!(
                "Cannot keep the effort snapshot for block {}: {error}",
                candidate.bitcoin_blockhash
            );
        }
    }
}

#[cfg(test)]
mod tests;
