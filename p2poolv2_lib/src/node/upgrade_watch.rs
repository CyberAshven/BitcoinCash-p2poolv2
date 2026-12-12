// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The upgrade watch: tells a Bitcoin Cash node's operator, in plain words,
//! when the share chain is moving to a share version this build does not
//! implement.
//!
//! Operators never signal by hand. A node's vote is the newest share version
//! its binary implements (`desired_version`, [`crate::shares::share_version`]),
//! so upgrading the binary is the vote and not upgrading is a no. What an
//! operator needs is to hear, early and once, that the rest of the pool has
//! upgraded. P2Pool v1 did this with a warning when most shares voted for an
//! unknown version (lessons doc, V17); this watch does it in stages:
//!
//! | Stage | When | Means |
//! |---|---|---|
//! | `available` | some of the newest shares' work desires a newer version | upgrade when convenient |
//! | `expected` | at least 60% of the newest shares' work desires it | the switch can come in about three days |
//! | `imminent` | at least 60% of the vote span's work desires it | the switch can come at any share |
//! | `behind` | a share with a newer version arrived in the last hour | this node no longer follows the pool |
//!
//! The newest shares are the newest [`SHARE_VERSION_VOTE_SPAN`] (2,592, about
//! seven hours) below the confirmed tip; the vote span is the one the next
//! share's switch is decided on, 23,328 to 25,920 shares below the tip.
//!
//! The worker recomputes the tallies every [`UPGRADE_CHECK_INTERVAL`] and
//! logs a stage change once; the API (`/share_version`) and the dashboard
//! banner read [`current`]. Nothing here changes what the node validates or
//! mines: the watch only reads the store.

#[cfg(test)]
#[mockall_double::double]
use crate::shares::chain::chain_store_handle::ChainStoreHandle;
#[cfg(not(test))]
use crate::shares::chain::chain_store_handle::ChainStoreHandle;
use crate::shares::share_version::{
    MAX_SUPPORTED_SHARE_VERSION, SHARE_VERSION_ACTIVATION_PERCENT, SHARE_VERSION_VOTE_DEPTH,
    SHARE_VERSION_VOTE_SPAN,
};
use crate::shares::validation::tally_share_version_votes_between;
use serde::Serialize;
use std::sync::RwLock;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::time::{MissedTickBehavior, interval};
use tracing::{error, info, warn};

/// How often the worker recounts the votes. A switch needs about three days
/// of support, so a minute is ample; each count reads about 28,000 headers.
pub const UPGRADE_CHECK_INTERVAL: Duration = Duration::from_secs(60);

/// How long one share with a newer version keeps the node `behind`.
pub const BEHIND_WINDOW_SECS: u64 = 60 * 60;

/// How far along the pool is toward a share version this build does not
/// implement.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UpgradeStage {
    /// Nothing to do: no recent work desires a newer version.
    #[default]
    None,
    /// Some of the newest shares' work desires a newer version.
    Available,
    /// Most of the newest shares' work desires it: the switch can come once
    /// that support reaches the vote span, in about three days.
    Expected,
    /// The vote span already supports it: the switch can come at any share.
    Imminent,
    /// Shares with the newer version arrive and this node refuses them.
    Behind,
}

/// The upgrade watch's view, for the API and the dashboard.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct UpgradeStatus {
    pub stage: UpgradeStage,
    /// The newest share version this build implements, which its shares
    /// desire.
    pub running_version: u32,
    /// The share version the confirmed tip follows, once counted.
    pub chain_version: Option<u32>,
    /// The newer version the pool is moving to, if any.
    pub newer_version: Option<u32>,
    /// Percent of the newest shares' work desiring `newer_version`.
    pub recent_support_percent: u32,
    /// Percent of the vote span's work desiring `newer_version`.
    pub vote_span_support_percent: u32,
    /// Unix time a share with a version newer than this build arrived last.
    pub newer_share_seen_at: Option<u64>,
    /// Unix time of the last count.
    pub checked_at: Option<u64>,
    /// What to do, in plain words; `None` at stage `none`.
    pub message: Option<String>,
}

/// The counts of the last check, without the stage, which [`current`] works
/// out with the latest newer-share sighting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Counts {
    chain_version: u32,
    newer_version: Option<u32>,
    recent_support_percent: u32,
    vote_span_support_percent: u32,
    checked_at: u64,
}

static COUNTS: RwLock<Option<Counts>> = RwLock::new(None);
static NEWER_SHARE_SEEN_AT: AtomicU64 = AtomicU64::new(0);
static NEWER_SHARE_VERSION: AtomicU32 = AtomicU32::new(0);

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// Note a share, past its proof-of-work check, that follows `version`, newer
/// than this build implements. Called by validation; the node refuses the
/// share all the same. The worker logs the stage change at its next check.
pub(crate) fn note_unsupported_version(version: u32) {
    NEWER_SHARE_SEEN_AT.store(now_secs(), Ordering::Relaxed);
    NEWER_SHARE_VERSION.fetch_max(version, Ordering::Relaxed);
}

/// The stage for these counts. Pure, so the boundaries are tested without a
/// store or a clock.
pub fn stage_of(
    recent_support_percent: u32,
    vote_span_support_percent: u32,
    newer_share_seen_recently: bool,
) -> UpgradeStage {
    if newer_share_seen_recently {
        UpgradeStage::Behind
    } else if vote_span_support_percent >= SHARE_VERSION_ACTIVATION_PERCENT {
        UpgradeStage::Imminent
    } else if recent_support_percent >= SHARE_VERSION_ACTIVATION_PERCENT {
        UpgradeStage::Expected
    } else if recent_support_percent > 0 {
        UpgradeStage::Available
    } else {
        UpgradeStage::None
    }
}

fn behind_message(version: u32) -> String {
    format!(
        "Peers send share version {version} shares, which this node (version \
         {MAX_SUPPORTED_SHARE_VERSION}) does not implement. It refuses them and no longer \
         follows the pool. Upgrade the node now."
    )
}

/// The plain-words message for a stage.
pub fn message_of(
    stage: UpgradeStage,
    newer_version: u32,
    recent_support_percent: u32,
) -> Option<String> {
    match stage {
        UpgradeStage::None => None,
        UpgradeStage::Available => Some(format!(
            "A newer share version ({newer_version}) is out: {recent_support_percent}% of the \
             pool's recent work runs it. Upgrade the node when convenient."
        )),
        UpgradeStage::Expected => Some(format!(
            "Most of the pool ({recent_support_percent}% of recent work) runs share version \
             {newer_version}. Upgrade the node within about three days, before the share chain \
             switches."
        )),
        UpgradeStage::Imminent => Some(format!(
            "The share chain can switch to share version {newer_version} at any share. Upgrade \
             the node now, or it stops following the pool."
        )),
        UpgradeStage::Behind => Some(behind_message(newer_version)),
    }
}

/// The watch's current view. Before the first count, and on Bitcoin, the
/// stage is `none` unless a newer share arrived.
pub fn current() -> UpgradeStatus {
    let counts = COUNTS.read().ok().and_then(|counts| *counts);
    let seen_at = NEWER_SHARE_SEEN_AT.load(Ordering::Relaxed);
    let seen_version = NEWER_SHARE_VERSION.load(Ordering::Relaxed);
    let seen_recently = seen_at != 0 && now_secs().saturating_sub(seen_at) < BEHIND_WINDOW_SECS;
    let (recent, span) = counts.map_or((0, 0), |counts| {
        (
            counts.recent_support_percent,
            counts.vote_span_support_percent,
        )
    });
    let stage = stage_of(recent, span, seen_recently);
    let seen = (seen_recently && seen_version != 0).then_some(seen_version);
    let newer_version = counts
        .and_then(|counts| counts.newer_version)
        .into_iter()
        .chain(seen)
        .max();
    UpgradeStatus {
        stage,
        running_version: MAX_SUPPORTED_SHARE_VERSION,
        chain_version: counts.map(|counts| counts.chain_version),
        newer_version,
        recent_support_percent: recent,
        vote_span_support_percent: span,
        newer_share_seen_at: (seen_at != 0).then_some(seen_at),
        checked_at: counts.map(|counts| counts.checked_at),
        message: newer_version.and_then(|version| message_of(stage, version, recent)),
    }
}

/// Count the votes below the confirmed tip: the newest shares and the vote
/// span.
fn count(chain_store_handle: &ChainStoreHandle) -> Result<Counts, String> {
    let tip = chain_store_handle
        .get_chain_tip()
        .map_err(|error| format!("cannot read the confirmed tip: {error}"))?;
    let tip_header = chain_store_handle
        .get_share_header(&tip)
        .map_err(|error| format!("cannot read the confirmed tip's header: {error}"))?;
    let read = |hash: &bitcoin::BlockHash| chain_store_handle.get_share_header(hash);
    let recent = tally_share_version_votes_between(tip, 0, SHARE_VERSION_VOTE_SPAN, read)
        .map_err(|error| format!("cannot count the newest shares' votes: {error}"))?;
    let span = tally_share_version_votes_between(
        tip,
        SHARE_VERSION_VOTE_DEPTH - SHARE_VERSION_VOTE_SPAN,
        SHARE_VERSION_VOTE_SPAN,
        read,
    )
    .map_err(|error| format!("cannot count the vote span's votes: {error}"))?;
    let newer = MAX_SUPPORTED_SHARE_VERSION.saturating_add(1);
    let newer_version = recent
        .newest_desired()
        .into_iter()
        .chain(span.newest_desired())
        .max()
        .filter(|desired| *desired >= newer);
    Ok(Counts {
        chain_version: tip_header.share_version.version,
        newer_version,
        recent_support_percent: recent.percent_desiring(newer),
        vote_span_support_percent: span.percent_desiring(newer),
        checked_at: now_secs(),
    })
}

/// Recounts the votes every [`UPGRADE_CHECK_INTERVAL`] and logs each stage
/// change once. Bitcoin Cash only.
pub(crate) struct UpgradeWatcher {
    chain_store_handle: ChainStoreHandle,
    last_stage: UpgradeStage,
}

impl UpgradeWatcher {
    pub(crate) fn new(chain_store_handle: ChainStoreHandle) -> Self {
        Self {
            chain_store_handle,
            last_stage: UpgradeStage::None,
        }
    }

    pub(crate) async fn run(mut self) {
        let mut timer = interval(UPGRADE_CHECK_INTERVAL);
        timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            timer.tick().await;
            let handle = self.chain_store_handle.clone();
            match tokio::task::spawn_blocking(move || count(&handle)).await {
                Ok(Ok(counts)) => {
                    if let Ok(mut stored) = COUNTS.write() {
                        *stored = Some(counts);
                    }
                }
                //* An empty store before the first share is not a fault.
                Ok(Err(reason)) => tracing::debug!("Upgrade watch skipped a count: {reason}"),
                Err(join_error) => warn!("Upgrade watch count failed: {join_error}"),
            }
            self.log_change(&current());
        }
    }

    fn log_change(&mut self, status: &UpgradeStatus) {
        if status.stage == self.last_stage {
            return;
        }
        let previous = std::mem::replace(&mut self.last_stage, status.stage);
        let message = status.message.as_deref().unwrap_or_default();
        match status.stage {
            UpgradeStage::None => {
                info!("Upgrade watch: no newer share version is in use any more (was {previous:?})")
            }
            UpgradeStage::Available => info!("Upgrade watch: {message}"),
            UpgradeStage::Expected | UpgradeStage::Imminent => {
                warn!("Upgrade watch: {message}")
            }
            UpgradeStage::Behind => error!("Upgrade watch: {message}"),
        }
    }
}

#[cfg(test)]
mod tests;
