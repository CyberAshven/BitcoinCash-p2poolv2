// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Trusted share checkpoint helpers: startup verification against an existing
//! store, selecting a recent confirmed share for operators to copy, and
//! warning when a syncing node only knows a checkpoint older than 14 days.

use crate::shares::bch_asert::U256;
#[cfg(not(test))]
use crate::shares::chain::chain_store_handle::ChainStoreHandle;
use crate::store::Store;
use crate::store::writer::StoreError;
use bitcoin::{BlockHash, Work};
use p2poolv2_config::TrustedShareSource;
use serde::Serialize;
use std::sync::RwLock;
#[cfg(not(test))]
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::warn;

/// Minimum confirmed shares stacked on top of the share recommended to copy
/// (about one day at 10 seconds per share).
pub const TRUSTED_SHARE_COPY_DEPTH: u32 = 8_640;

/// Age beyond which a trusted share checkpoint no longer protects against a
/// fork started just below the 14-day reorg limit.
pub const REORG_LIMIT_AGE_SECS: u64 = 14 * 24 * 60 * 60;

const SECONDS_PER_DAY: u64 = 24 * 60 * 60;

/// Confirmed share recommended for a new node operator to copy into
/// `[network] trusted_share`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ShareToCopy {
    /// Share chain height (at least `TRUSTED_SHARE_COPY_DEPTH` below the tip).
    pub height: u32,
    /// Share block hash in standard display hex order.
    pub hash: String,
    /// Share header timestamp in Unix seconds, if readable.
    pub time: Option<u64>,
    /// Confirmed shares currently stacked above `height`.
    pub depth_below_tip: u32,
    /// Ready-to-use `"HEIGHT:HASH"` value.
    pub value: String,
    /// Ready-to-paste config line for `[network]`.
    pub config_line: String,
}

/// One active trusted share checkpoint enforced by this node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ActiveTrustedShare {
    /// Share chain height.
    pub height: u32,
    /// Expected share block hash.
    pub hash: String,
    /// Whether this entry came from the release or `[network] trusted_share`.
    pub source: TrustedShareSource,
    /// Share header timestamp in Unix seconds, if known from the release or store.
    pub time: Option<u64>,
}

/// Severity of a deep share-chain split observed by this node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeepSplitStage {
    /// A running node kept its own chain and refused a heavier fork below the
    /// reorg floor. Mining continues.
    Refused,
    /// A node that is behind saw two branches splitting more than
    /// `max_reorg_depth` below the better tip, where the weaker branch has at
    /// least half of the work since the split. Mining work is paused until
    /// `[network] trusted_share` is configured.
    Stopped,
}

/// Summary of one tip involved in a deep share-chain split.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SplitBranchTip {
    /// Share block hash in standard display hex order.
    pub hash: String,
    /// Share chain height of this tip.
    pub height: u32,
    /// Cumulative chain work as an exact decimal integer.
    pub work: String,
    /// Chain work accumulated strictly after the split point, as decimal.
    pub work_since_split: String,
    /// Share header timestamp in Unix seconds, if readable.
    pub time: Option<u64>,
    /// Whether this tip is the branch currently held by this node.
    pub on_this_node: bool,
}

/// Deep share-chain split status exposed by `GET /trusted_share` and the
/// urgent dashboard banner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DeepSplitStatus {
    /// Whether mining is paused (`stopped`) or only a deep fork was refused (`refused`).
    pub stage: DeepSplitStage,
    /// Height of the common ancestor where the two branches diverged.
    pub split_height: u32,
    /// Hash of the common ancestor where the two branches diverged.
    pub split_hash: String,
    /// The two competing branch tips (this node's tip first, competing second).
    pub branches: [SplitBranchTip; 2],
    /// Plain-words operator explanation asking for `[network] trusted_share`.
    pub message: String,
}

/// Snapshot exposed by `GET /trusted_share`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct TrustedShareStatus {
    /// Recent confirmed share with at least `TRUSTED_SHARE_COPY_DEPTH` shares
    /// on top of it, once the chain is tall enough.
    pub share_to_copy: Option<ShareToCopy>,
    /// Trusted share checkpoints currently enforced, ascending by height.
    pub active: Vec<ActiveTrustedShare>,
    /// Whether the newest trusted share is older than 14 days while behind.
    pub stale_warning: bool,
    /// Plain-words operator warning when `stale_warning` is true.
    pub warning_message: Option<String>,
    /// Deep share-chain split status, if one has stopped mining or been refused.
    pub deep_split: Option<DeepSplitStatus>,
}

static STALE_WARNING: RwLock<Option<String>> = RwLock::new(None);
static DEEP_SPLIT: RwLock<Option<DeepSplitStatus>> = RwLock::new(None);

/// Convert cumulative `bitcoin::Work` to an exact unsigned 256-bit integer.
pub fn work_to_u256(work: Work) -> U256 {
    U256::from_big_endian(&work.to_be_bytes())
}

/// Return true when `weaker` has at least half of `better`'s work accumulated
/// strictly after `split`, using exact 256-bit arithmetic without overflow.
///
/// Checking `weaker_since >= better_since - weaker_since` is equivalent to
/// `2 * weaker_since >= better_since` for both even and odd integer values.
pub fn has_at_least_half_work_since_split(better: Work, weaker: Work, split: Work) -> bool {
    let better = work_to_u256(better);
    let weaker = work_to_u256(weaker);
    let split = work_to_u256(split);
    if better <= split || weaker <= split || weaker > better {
        return false;
    }
    let better_since = better - split;
    let weaker_since = weaker - split;
    weaker_since >= better_since - weaker_since
}

/// Format cumulative `bitcoin::Work` as an exact base-10 integer string.
pub fn format_work_decimal(work: Work) -> String {
    work_to_u256(work).to_string()
}

/// Format work accumulated after `split` as an exact base-10 integer string.
pub fn format_work_since_split(tip: Work, split: Work) -> String {
    let tip = work_to_u256(tip);
    let split = work_to_u256(split);
    tip.saturating_sub(split).to_string()
}

/// Build a plain-words operator message for a deep share-chain split.
pub fn build_deep_split_status(
    stage: DeepSplitStage,
    split_height: u32,
    split_hash: BlockHash,
    local_tip: SplitBranchTip,
    competing_tip: SplitBranchTip,
) -> DeepSplitStatus {
    let local_time = local_tip
        .time
        .map_or_else(|| "unknown time".to_string(), |ts| format!("unix {ts}"));
    let competing_time = competing_tip
        .time
        .map_or_else(|| "unknown time".to_string(), |ts| format!("unix {ts}"));
    let local_label = if local_tip.on_this_node {
        "This node"
    } else {
        "Branch 1"
    };
    let competing_label = if local_tip.on_this_node {
        "Competing branch"
    } else {
        "Branch 2"
    };
    let message = match stage {
        DeepSplitStage::Stopped => format!(
            "This node is behind and saw two share-chain branches that split at height \
             {split_height} (more than the reorg limit below the better tip), where the weaker \
             branch has at least half of the work since the split. Mining work is paused and this \
             node will not choose between them. {local_label}: height {}, work {} ({} since \
             split), {local_time}. {competing_label}: height {}, work {} ({} since split), \
             {competing_time}. Set trusted_share = \"HEIGHT:HASH\" under [network] using a share \
             from a node run by somebody you trust, then restart.",
            local_tip.height,
            local_tip.work,
            local_tip.work_since_split,
            competing_tip.height,
            competing_tip.work,
            competing_tip.work_since_split,
        ),
        DeepSplitStage::Refused => format!(
            "This node kept its own chain and refused a deeper fork that split at height \
             {split_height} (more than the reorg limit below the confirmed tip). {local_label}: \
             height {}, work {} ({} since split), {local_time}. {competing_label}: height {}, \
             work {} ({} since split), {competing_time}. If you know the other branch is the \
             right one, set trusted_share = \"HEIGHT:HASH\" under [network] using a share from a \
             node run by somebody you trust, then restart.",
            local_tip.height,
            local_tip.work,
            local_tip.work_since_split,
            competing_tip.height,
            competing_tip.work,
            competing_tip.work_since_split,
        ),
    };
    DeepSplitStatus {
        stage,
        split_height,
        split_hash: split_hash.to_string(),
        branches: [local_tip, competing_tip],
        message,
    }
}

/// Select the height of the share to recommend copying for a confirmed tip.
/// Returns `None` until at least `TRUSTED_SHARE_COPY_DEPTH` shares sit above
/// height 1 (height 0 is genesis).
pub fn share_to_copy_height(confirmed_tip_height: u32) -> Option<u32> {
    confirmed_tip_height
        .checked_sub(TRUSTED_SHARE_COPY_DEPTH)
        .filter(|height| *height >= 1)
}

/// Build the stale-checkpoint warning when the node is behind and the newest
/// known trusted share is older than [`REORG_LIMIT_AGE_SECS`].
///
/// When a higher operator-configured checkpoint is present whose header has
/// not arrived yet (`time: None`), this returns `None` until that header is
/// stored and its timestamp can be evaluated.
pub fn stale_warning_message(
    is_current: bool,
    newest_trusted: Option<&ActiveTrustedShare>,
    now_secs: u64,
) -> Option<String> {
    if is_current {
        return None;
    }
    let newest = newest_trusted?;
    let share_time = newest.time?;
    let age_secs = now_secs.saturating_sub(share_time);
    if age_secs <= REORG_LIMIT_AGE_SECS {
        return None;
    }
    let age_days = age_secs / SECONDS_PER_DAY;
    Some(format!(
        "This node is behind and its newest trusted share (height {}) is {age_days} days old, \
         older than the 14-day reorg limit. A hidden branch started just below that limit is not \
         stopped by it. Set trusted_share = \"HEIGHT:HASH\" under [network] using a share from a \
         node run by somebody you trust before syncing.",
        newest.height
    ))
}

/// Verify that an existing store does not disagree with any configured trusted
/// share checkpoint.
///
/// Checked at startup before opening P2P or Stratum. If either the confirmed
/// chain or the candidate chain already reached a trusted height with another
/// hash, startup refuses and tells the operator to remove the store and sync
/// again.
pub fn verify_store_trusted_shares(store: &Store) -> Result<(), String> {
    let trusted_shares = store.trusted_shares();
    if trusted_shares.is_empty() {
        return Ok(());
    }
    let confirmed_tip = match store.get_top_confirmed_height() {
        Ok(height) => Some(height),
        Err(StoreError::NotFound(_)) => None,
        Err(error) => {
            return Err(format!(
                "Cannot read confirmed tip height to check trusted shares: {error}"
            ));
        }
    };
    let candidate_tip = match store.get_top_candidate_height() {
        Ok(height) => Some(height),
        Err(StoreError::NotFound(_)) => None,
        Err(error) => {
            return Err(format!(
                "Cannot read candidate tip height to check trusted shares: {error}"
            ));
        }
    };
    for trusted in trusted_shares {
        let confirmed_checked = confirmed_tip.is_some_and(|tip| tip >= trusted.height);
        if confirmed_checked {
            let actual = store
                .get_confirmed_at_height(trusted.height)
                .map_err(|error| {
                    format!(
                        "Cannot read confirmed share at trusted height {}: {error}",
                        trusted.height
                    )
                })?;
            if actual != trusted.hash {
                return Err(format!(
                    "Store confirmed share at height {} is {actual}, expected trusted share {}. \
                     Remove the store directory (keeping payout_trees/) and sync again.",
                    trusted.height, trusted.hash
                ));
            }
        }
        if candidate_tip.is_some_and(|tip| tip >= trusted.height) {
            match store.get_candidate_at_height(trusted.height) {
                Ok(actual) if actual != trusted.hash => {
                    return Err(format!(
                        "Store candidate share at height {} is {actual}, expected trusted share {}. \
                         Remove the store directory (keeping payout_trees/) and sync again.",
                        trusted.height, trusted.hash
                    ));
                }
                Ok(_) => {}
                // Pruning deletes `:c` index entries below the confirmed tip, so a
                // missing candidate entry is only allowed when the confirmed chain
                // already verified this trusted height.
                Err(StoreError::NotFound(_)) if confirmed_checked => {}
                Err(error) => {
                    return Err(format!(
                        "Cannot read candidate share at trusted height {}: {error}",
                        trusted.height
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Compute the current trusted share status from `store`.
pub fn status_from_store(store: &Store, is_current: bool, now_secs: u64) -> TrustedShareStatus {
    let share_to_copy = store
        .get_top_confirmed_height()
        .ok()
        .and_then(|tip_height| {
            let copy_height = share_to_copy_height(tip_height)?;
            let hash = store.get_confirmed_at_height(copy_height).ok()?;
            let time = store
                .get_share_header(&hash)
                .ok()
                .flatten()
                .map(|header| u64::from(header.time));
            let hash_text = hash.to_string();
            let value = format!("{copy_height}:{hash_text}");
            let config_line = format!("trusted_share = \"{value}\"");
            Some(ShareToCopy {
                height: copy_height,
                hash: hash_text,
                time,
                depth_below_tip: tip_height.saturating_sub(copy_height),
                value,
                config_line,
            })
        });
    let configured = store.trusted_shares();
    let mut active = Vec::with_capacity(configured.len());
    for trusted in configured {
        let time = store
            .get_share_header(&trusted.hash)
            .ok()
            .flatten()
            .map(|header| u64::from(header.time))
            .or(trusted.time);
        active.push(ActiveTrustedShare {
            height: trusted.height,
            hash: trusted.hash.to_string(),
            source: trusted.source,
            time,
        });
    }
    let warning_message = stale_warning_message(is_current, active.last(), now_secs);
    let stale_warning = warning_message.is_some();
    TrustedShareStatus {
        share_to_copy,
        active,
        stale_warning,
        warning_message,
        deep_split: store.deep_split(),
    }
}

/// Publish the cached deep share-chain split status read by dashboard banners
/// and mining gates.
pub fn set_current_deep_split(status: Option<DeepSplitStatus>) {
    let mut stored = DEEP_SPLIT
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *stored = status;
}

/// Read the cached deep share-chain split status without touching RocksDB.
pub fn current_deep_split() -> Option<DeepSplitStatus> {
    DEEP_SPLIT
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

/// Return true when a deep share-chain split has paused mining on this node.
pub fn is_deep_split_stopped() -> bool {
    DEEP_SPLIT
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .as_ref()
        .is_some_and(|status| status.stage == DeepSplitStage::Stopped)
}

/// Publish the cached stale trusted share warning read by dashboard banners.
pub fn set_current_warning(warning: Option<String>) {
    if let Ok(mut stored) = STALE_WARNING.write() {
        *stored = warning;
    }
}

/// Read the cached stale trusted share warning without touching RocksDB.
pub fn current_warning() -> Option<String> {
    STALE_WARNING.read().ok().and_then(|stored| stored.clone())
}

/// Refresh the cached stale-checkpoint warning from `store`.
///
/// Clears any active warning once the node catches up or has no checkpoints.
/// While behind with checkpoints configured, recomputes status so a warning
/// that becomes evaluable after a header arrives is published and logged once.
pub fn refresh_warning_from_store(store: &Store, is_current: bool, now_secs: u64) {
    let has_warning = STALE_WARNING
        .read()
        .ok()
        .is_some_and(|stored| stored.is_some());
    if store.trusted_shares().is_empty() || is_current {
        if has_warning {
            set_current_warning(None);
        }
        return;
    }
    let status = status_from_store(store, false, now_secs);
    if !has_warning && let Some(warning) = &status.warning_message {
        warn!("Trusted share warning: {warning}");
    }
    set_current_warning(status.warning_message);
}

/// Refresh the cached stale-checkpoint warning as the confirmed chain advances.
#[cfg(not(test))]
pub(crate) fn refresh_warning(chain_store_handle: &ChainStoreHandle) {
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    refresh_warning_from_store(
        chain_store_handle.store_handle().store(),
        chain_store_handle.is_current(),
        now_secs,
    );
}

#[cfg(test)]
mod tests;
