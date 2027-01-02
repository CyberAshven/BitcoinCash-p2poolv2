// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Whether this node is in order, and what to do when it is not.
//!
//! [`NodeStatus`] judges what the node depends on: the Bitcoin Cash node,
//! this computer's clock, the share chain, the P2Pool peers and the work for
//! miners. The dashboard shows it on top of the overview and `/node_status`
//! serves it as JSON, so the two cannot disagree. While the node is still
//! starting, it is all the API has to say ([`crate::api::starting`]).
//!
//! The judging ([`Facts::judge`]) reads no clock, store or network: whatever
//! it needs is in the [`Facts`]. It says something in words only when there
//! is something to do or to know, and names one cause once: miners without
//! work are not explained again when the Bitcoin Cash node is down.

use crate::api::auth::is_operator;
use crate::api::dashboard::pages::{fmt_ago, fmt_duration};
use crate::api::dashboard::unix_now;
use crate::api::error::ApiError;
use crate::api::server::{AppConfig, AppState, WebOptions};
use crate::api::store_read::run_store_read;
use axum::{Extension, Json, extract::State, http::HeaderMap};
use bitcoin::Network;
use p2poolv2_lib::VERSION;
use p2poolv2_lib::node::bitcoin_node_watch::{
    BitcoinNodeFailure, BitcoinNodeReport, BitcoinNodeState, FailureKind,
};
use p2poolv2_lib::node::upgrade_watch::{self, UpgradeStage};
use p2poolv2_lib::shares::chain::chain_store_handle::ChainStoreHandle;
use p2poolv2_lib::shares::validation::MAX_FUTURE_TIME_SECS;
use p2poolv2_lib::store::writer::StoreError;
use p2poolv2_lib::stratum::work::gbt::LOST_CONTACT_AFTER;
use p2poolv2_lib::stratum::work::prepared_notify::PreparedNotifyParams;
use serde::Serialize;
use std::cmp::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::timeout;
use tracing::warn;

/// How long a status waits for the P2P part of the node to count its peers.
const PEER_COUNT_TIMEOUT: Duration = Duration::from_secs(1);

/// Blocks a node may lack without being called syncing: it hears of a new
/// block's header a moment before it has the block.
const BLOCKS_BEHIND_ALLOWED: u64 = 1;

/// How long the node may go without a new block before that is worth a
/// look. A chain with a block every ten minutes on average has such a gap
/// about once in three years.
const QUIET_BLOCKS_SECS: u64 = 2 * 60 * 60;

/// How long a node of either network may take to find its first peer.
const FIRST_PEER_SECS: u64 = 5 * 60;

/// How long the next template may take after a new block. A node without
/// block notifications is only asked every few seconds.
const NEXT_WORK_SECS: u64 = 60;

/// How long the share chain may stay at one height while it syncs before the
/// sync counts as stuck. One that works adds many shares a second.
const STUCK_SYNC_SECS: u64 = 10 * 60;

/// Seconds between this computer's clock and the network's that are worth a
/// look, well before [`MAX_FUTURE_TIME_SECS`], from which shares are lost.
const CLOCK_NOTICE_SECS: u64 = 30;

/// Where the node is between its start and its normal running, in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StartStage {
    /// Opening the store and checking the share chain in it.
    OpeningStore,
    /// Waiting for the Bitcoin Cash node to answer and to have its chain.
    WaitingForBitcoinNode,
    /// Starting the pool's own parts.
    StartingServices,
    /// Up, with the whole API.
    Running,
}

/// A [`StartStage`] and the Unix seconds at which the node reached it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct NodeStage {
    pub stage: StartStage,
    #[serde(rename = "stage_since")]
    pub since: u64,
    /// Why the start does not go on from this stage and what to do about it,
    /// while it waits beside a node of another chain. The check of the
    /// Bitcoin Cash node tells it.
    #[serde(skip)]
    pub obstacle: Option<String>,
}

impl NodeStage {
    /// `stage`, reached now.
    pub fn now(stage: StartStage) -> Self {
        Self {
            stage,
            since: unix_now(),
            obstacle: None,
        }
    }
}

/// When the share chain last grew: the store has no answer to that, and only
/// it tells a sync that goes on from one that stopped. The dashboard's sampler
/// looks once a minute, and every status looks too.
#[derive(Clone, Debug)]
pub struct ShareChainProgress(watch::Sender<Option<CountSeen>>);

/// A [`sync_count`] and the Unix seconds at which it was first seen.
#[derive(Clone, Copy, Debug)]
struct CountSeen {
    count: u64,
    since: u64,
}

/// A number that every step of a sync changes: each share the chain grows by
/// and, until the headers reach the present, each header. From then on a new
/// header only tells that others go on mining.
fn sync_count(height: u32, header_height: u32, are_headers_current: bool) -> u64 {
    if are_headers_current {
        u64::from(height)
    } else {
        u64::from(height) + u64::from(header_height)
    }
}

impl Default for ShareChainProgress {
    fn default() -> Self {
        Self(watch::Sender::new(None))
    }
}

impl ShareChainProgress {
    /// Take note of `count` at `now`, and return when it was first seen.
    pub(crate) fn observe(&self, count: u64, now: u64) -> u64 {
        let mut since = now;
        self.0.send_if_modified(|seen| match seen {
            Some(seen) if seen.count == count => {
                since = seen.since;
                false
            }
            _ => {
                *seen = Some(CountSeen { count, since });
                true
            }
        });
        since
    }
}

/// What the node publishes about itself from its first moment on, for its
/// status.
#[derive(Clone)]
pub struct NodeWatch {
    /// Unix seconds at which the node started.
    pub started_at: u64,
    pub stage: watch::Receiver<NodeStage>,
    pub bitcoin_node: watch::Receiver<BitcoinNodeState>,
    /// The work miners get, `None` while there is none.
    pub work: watch::Receiver<Option<Arc<PreparedNotifyParams>>>,
    pub mining_port_open: watch::Receiver<bool>,
    /// Starts empty; the API fills it in.
    pub share_chain_progress: ShareChainProgress,
}

impl Default for NodeWatch {
    /// The watch of a node that is up and publishes nothing.
    fn default() -> Self {
        let stage = NodeStage::now(StartStage::Running);
        Self {
            started_at: stage.since,
            stage: watch::channel(stage).1,
            bitcoin_node: watch::channel(BitcoinNodeState::default()).1,
            work: watch::channel(None).1,
            mining_port_open: watch::channel(false).1,
            share_chain_progress: ShareChainProgress::default(),
        }
    }
}

/// How a check came out, best first: 0 to 2 in `node_check_level`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Level {
    /// Nothing to do.
    Good,
    /// Not right yet, or worth a look.
    Notice,
    /// The node does not do its job until somebody acts.
    Urgent,
}

/// One thing the node depends on, and how it stands.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct Check {
    /// The name in the JSON answer, which does not change.
    pub(crate) name: &'static str,
    /// The name on the page.
    pub(crate) label: &'static str,
    #[serde(flatten)]
    pub(crate) finding: Finding,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct Finding {
    pub(crate) level: Level,
    /// The answer in a word or two, such as `Synced`.
    pub(crate) value: String,
    /// The numbers behind it, empty when there are none.
    pub(crate) detail: String,
    /// What is wrong and what to do, when the value alone does not say so.
    pub(crate) message: Option<String>,
    /// How much of a sync is done, from 0 to 1.
    pub(crate) progress: Option<f64>,
}

impl Finding {
    fn new(level: Level, value: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            level,
            value: value.into(),
            detail: detail.into(),
            message: None,
            progress: None,
        }
    }

    fn with_message(self, message: impl Into<String>) -> Self {
        Self {
            message: Some(message.into()),
            ..self
        }
    }

    /// A sync that is `progress` done, from 0 to 1. The percentage is cut,
    /// not rounded, so 100% never stands for a sync that goes on.
    fn syncing(progress: f64, detail: String) -> Self {
        let percent = (progress * 1_000.0).floor() / 10.0;
        Self {
            progress: Some(progress),
            ..Self::new(Level::Notice, format!("Syncing, {percent:.1}%"), detail)
        }
    }
}

/// The share chain as the store has it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct ShareChainFacts {
    /// Height of the newest confirmed share, 0 for the genesis share.
    height: u32,
    /// Unix seconds at which the chain last grew ([`sync_count`]), as far as
    /// this run of the node saw.
    grew_at: u64,
    /// Unix seconds at which that share was mined.
    newest_share_time: u32,
    /// Height of the best share header known, at or past `height`.
    header_height: u32,
    /// Whether the newest share is recent enough to mine on.
    current: bool,
    /// Whether a deep split stopped the node from choosing a chain.
    stopped_by_split: bool,
}

impl ShareChainFacts {
    /// `None`, with a line in the log, when the store cannot be read. The
    /// height is noted in `progress`.
    pub(crate) fn read(
        chain_store_handle: &ChainStoreHandle,
        progress: &ShareChainProgress,
    ) -> Option<Self> {
        Self::try_read(chain_store_handle, progress)
            .inspect_err(|error| warn!("Cannot read the share chain for the node status: {error}"))
            .ok()
    }

    /// Whether the node knows of newer shares than it has, on a chain it is
    /// too far behind on to mine.
    fn is_syncing(&self) -> bool {
        !self.current && self.header_height > self.height
    }

    fn try_read(
        chain_store_handle: &ChainStoreHandle,
        progress: &ShareChainProgress,
    ) -> Result<Self, StoreError> {
        let height = chain_store_handle.get_tip_height()?.unwrap_or_default();
        let header_height = chain_store_handle
            .get_candidate_tip_height()?
            .unwrap_or_default();
        let current = chain_store_handle.is_current();
        let are_headers_current = current || chain_store_handle.are_headers_current()?;
        let count = sync_count(height, header_height, are_headers_current);
        Ok(Self {
            height,
            grew_at: progress.observe(count, unix_now()),
            newest_share_time: chain_store_handle.get_chain_tip_header()?.time,
            header_height: header_height.max(height),
            current,
            stopped_by_split: chain_store_handle.is_deep_split_stopped(),
        })
    }
}

/// How many P2Pool nodes this one is connected to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct PeerCounts {
    connected: u64,
    /// Those this node connected to itself.
    outgoing: u64,
    /// Those that only connected to it.
    incoming: u64,
}

/// The work for miners.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct MiningFacts {
    port_open: bool,
    /// Height of the block the newest job can find, `None` without a job.
    work_height: Option<u32>,
}

/// What a node that is up knows about itself. `None` stands for what could
/// not be read.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct RunningFacts {
    share_chain: Option<ShareChainFacts>,
    peers: Option<PeerCounts>,
    mining: MiningFacts,
}

/// The Bitcoin Cash node's own numbers, as far as it gives them. What it
/// warns of and why it does not answer is in the check's message, which
/// only the operator gets in full.
#[derive(Clone, Debug, PartialEq, Serialize)]
struct BitcoinNodeFacts {
    software: Option<String>,
    blocks: Option<u64>,
    headers: Option<u64>,
    initial_block_download: Option<bool>,
    verification_progress: Option<f64>,
    connections: Option<u64>,
    clock_ahead_secs: Option<i64>,
    /// Unix seconds since which it has not answered; `null` while it does.
    unanswered_since: Option<u64>,
}

impl From<&BitcoinNodeState> for BitcoinNodeFacts {
    fn from(state: &BitcoinNodeState) -> Self {
        let report = state.report.clone().unwrap_or_default();
        Self {
            software: report.software,
            blocks: report.blocks,
            headers: report.headers,
            initial_block_download: report.initial_block_download,
            verification_progress: report.verification_progress,
            connections: report.connections,
            clock_ahead_secs: report.clock_ahead_secs,
            unanswered_since: state.failure.as_ref().map(|failure| failure.since),
        }
    }
}

/// Everything a status is judged by.
struct Facts {
    now: u64,
    started_at: u64,
    stage: NodeStage,
    is_bitcoin_cash: bool,
    /// Regtest stands still and alone without anything being wrong.
    is_regtest: bool,
    /// Whether the status is for the operator, who also sees what the
    /// Bitcoin Cash node says in its own words.
    for_operator: bool,
    bitcoin_node: BitcoinNodeState,
    /// Whether peers sent shares of a version this node does not implement.
    refuses_newer_shares: bool,
    /// `None` while the node is starting.
    running: Option<RunningFacts>,
}

/// The node's status, as `/node_status` serves it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct NodeStatus {
    /// The worst level of the checks.
    pub(crate) level: Level,
    pub(crate) version: &'static str,
    /// When this was put together, in unix seconds.
    pub(crate) as_of: u64,
    pub(crate) uptime_secs: u64,
    #[serde(flatten)]
    pub(crate) stage: NodeStage,
    pub(crate) checks: Vec<Check>,
    /// Whether the node knows both chains up to now, as far as it can tell:
    /// the share chain and the one it mines.
    #[serde(skip)]
    pub(crate) is_in_sync: bool,
    bitcoin_node: BitcoinNodeFacts,
    /// The numbers of a node that is up: `share_chain`, `peers` and
    /// `mining`.
    #[serde(flatten)]
    running: Option<RunningFacts>,
}

impl NodeStatus {
    /// Whether the share chain grew in the last `seconds`, as far as this run
    /// of the node saw.
    pub(crate) fn has_new_share(&self, seconds: u32) -> bool {
        self.running
            .as_ref()
            .and_then(|running| running.share_chain.as_ref())
            .is_some_and(|chain| self.as_of.saturating_sub(chain.grew_at) < u64::from(seconds))
    }

    /// The level of every check, for `/metrics`. The clock has a check only
    /// while it is wrong.
    pub(crate) fn exposition(&self) -> String {
        let mut exposition = String::with_capacity(512);
        exposition.push_str(
            "# HELP node_check_level How each check of /node_status stands: 0 good, 1 notice, 2 urgent\n",
        );
        exposition.push_str("# TYPE node_check_level gauge\n");
        for check in &self.checks {
            exposition.push_str(&format!(
                "node_check_level{{check=\"{}\"}} {}\n",
                check.name, check.finding.level as u8
            ));
        }
        exposition
    }
}

impl Facts {
    fn judge(self) -> NodeStatus {
        let mut checks = Vec::with_capacity(5);
        checks.push(Check {
            name: "bitcoin_node",
            label: self.bitcoin_node_name(),
            finding: self.bitcoin_node(),
        });
        if let Some(running) = &self.running {
            checks.push(Check {
                name: "share_chain",
                label: "Share chain",
                finding: self.share_chain(running),
            });
            checks.push(Check {
                name: "peers",
                label: "P2Pool peers",
                finding: self.peers(running.peers),
            });
            checks.push(Check {
                name: "mining",
                label: "Mining",
                finding: self.mining(running),
            });
        }
        if let Some(finding) = self.clock() {
            checks.push(Check {
                name: "clock",
                label: "Clock",
                finding,
            });
        }
        NodeStatus {
            level: checks
                .iter()
                .map(|check| check.finding.level)
                .max()
                .unwrap_or(Level::Good),
            version: VERSION,
            as_of: self.now,
            uptime_secs: self.now.saturating_sub(self.started_at),
            is_in_sync: self.is_bitcoin_node_ready() && self.is_share_chain_current(),
            stage: self.stage,
            checks,
            bitcoin_node: BitcoinNodeFacts::from(&self.bitcoin_node),
            running: self.running,
        }
    }

    fn bitcoin_node_name(&self) -> &'static str {
        if self.is_bitcoin_cash {
            "BCH node"
        } else {
            "Bitcoin node"
        }
    }

    fn bitcoin_node(&self) -> Finding {
        match (&self.bitcoin_node.failure, &self.bitcoin_node.report) {
            (Some(failure), _) => self.no_answer(failure),
            (None, None) => Finding::new(Level::Notice, "Checking", ""),
            (None, Some(report)) => match &self.stage.obstacle {
                Some(obstacle) => Finding {
                    level: Level::Urgent,
                    value: "Wrong chain".to_string(),
                    ..self.bitcoin_node_in_sync(report)
                }
                .with_message(if self.for_operator {
                    obstacle.as_str()
                } else {
                    "It is on another chain than this pool."
                }),
                None => self
                    .bitcoin_node_not_ready(report)
                    .unwrap_or_else(|| self.bitcoin_node_in_sync(report)),
            },
        }
    }

    /// `None` when the node that gave `report` can be mined on.
    fn bitcoin_node_not_ready(&self, report: &BitcoinNodeReport) -> Option<Finding> {
        self.bitcoin_node_alone()
            .or_else(|| self.bitcoin_node_sync(report))
    }

    /// `None` when the node has peers, does not say, or needs none.
    fn bitcoin_node_alone(&self) -> Option<Finding> {
        let alone_secs = self.now.saturating_sub(self.bitcoin_node.alone_since?);
        if self.is_regtest {
            return None;
        }
        if alone_secs < FIRST_PEER_SECS {
            return Some(Finding::new(
                Level::Notice,
                "Connecting",
                "looking for peers",
            ));
        }
        Some(
            Finding::new(
                Level::Urgent,
                "Alone",
                format!("no peers for {}", fmt_duration(alone_secs)),
            )
            .with_message(
                "It has no peers, so it hears of no new block and a block found here reaches \
                 nobody. Check its internet connection.",
            ),
        )
    }

    fn no_answer(&self, failure: &BitcoinNodeFailure) -> Finding {
        let silent_secs = self.now.saturating_sub(failure.since);
        let level = if failure.needs_somebody(self.now) {
            Level::Urgent
        } else {
            Level::Notice
        };
        let value = match failure.kind {
            FailureKind::Silent => "No answer",
            FailureKind::Starting => "Starting",
            FailureKind::LoginRefused => "Login refused",
            FailureKind::AddressRefused => "Access refused",
            FailureKind::OutOfDate => "Out of date",
            FailureKind::NotUnderstood => "No usable answer",
        };
        let mut message = format!("It {}", failure.kind.advice());
        if self.running.is_some() && silent_secs >= LOST_CONTACT_AFTER.as_secs() {
            message.push_str(" Miners get no work until it answers.");
        }
        if self.for_operator {
            message.push_str(&format!(" Its last error: {}", failure.reason));
        }
        Finding::new(level, value, format!("for {}", fmt_duration(silent_secs)))
            .with_message(message)
    }

    /// `None` when the node has its chain, or does not say.
    fn bitcoin_node_sync(&self, report: &BitcoinNodeReport) -> Option<Finding> {
        let blocks_behind = report.blocks_behind().unwrap_or_default();
        //* BCHD does not say that it syncs, and counts only the headers of
        //* blocks it has. A start that still waits for it has found out.
        let is_downloading = report
            .initial_block_download
            .unwrap_or(self.stage.stage == StartStage::WaitingForBitcoinNode);
        if !is_downloading && blocks_behind <= BLOCKS_BEHIND_ALLOWED {
            return None;
        }
        let blocks = report.blocks.unwrap_or_default();
        let headers = report.headers.unwrap_or(blocks);
        let progress = report
            .verification_progress
            .filter(|_| is_downloading)
            .unwrap_or(blocks as f64 / headers.max(1) as f64);
        let finding = if blocks_behind == 0 || progress >= 1.0 {
            //* It has checked all it knows of, and knows that is too old.
            Finding::new(Level::Notice, "Syncing", format!("block {blocks}"))
        } else {
            Finding::syncing(progress, format!("block {blocks} of {headers}"))
        };
        Some(if self.running.is_some() {
            finding
                .with_message("Miners get work on an old block, or none, until it has caught up.")
        } else {
            finding
        })
    }

    fn bitcoin_node_in_sync(&self, report: &BitcoinNodeReport) -> Finding {
        let quiet_secs = self.height_age_secs();
        if quiet_secs >= QUIET_BLOCKS_SECS && !self.is_regtest {
            let quiet_for = fmt_duration(quiet_secs);
            return Finding::new(Level::Notice, "Quiet", format!("no block for {quiet_for}"))
                .with_message(format!(
                    "It has had no new block for {quiet_for}. It may have lost touch with the \
                     network: compare its height with a block explorer's."
                ));
        }
        let detail = [
            report.software.clone(),
            report.blocks.map(|blocks| format!("block {blocks}")),
            report.connections.map(|count| count_of(count, "peer")),
        ];
        let detail = detail.into_iter().flatten().collect::<Vec<_>>().join(", ");
        if report.warnings.is_empty() {
            return Finding::new(Level::Good, "Synced", detail);
        }
        Finding::new(Level::Notice, "Synced", detail).with_message(if self.for_operator {
            format!("It warns: {}", report.warnings.join(" "))
        } else {
            "It has a warning for its operator.".to_string()
        })
    }

    fn share_chain(&self, running: &RunningFacts) -> Finding {
        let Some(chain) = &running.share_chain else {
            return Finding::new(Level::Urgent, "Cannot be read", "")
                .with_message("The store gave an error, which is in P2Pool's log.");
        };
        let newest = fmt_ago(self.now, u64::from(chain.newest_share_time));
        let has_peers = running.peers.is_some_and(|peers| peers.connected > 0);
        if chain.current {
            return Finding::new(
                Level::Good,
                "Current",
                format!("height {}, {newest}", chain.height),
            );
        }
        if chain.stopped_by_split {
            //* What to do about it is in the check of the mining.
            return Finding::new(
                Level::Urgent,
                "Split",
                format!("stopped at height {}", chain.height),
            );
        }
        if chain.is_syncing() {
            return self.share_chain_sync(chain, has_peers);
        }
        if chain.height == 0 {
            return Finding::new(Level::Notice, "No shares yet", "");
        }
        if self.refuses_newer_shares {
            //* What to do about it is in the banner of every page.
            return Finding::new(
                Level::Urgent,
                "Left behind",
                format!("stopped at height {}, {newest}", chain.height),
            );
        }
        let finding = Finding::new(
            Level::Notice,
            "Quiet",
            format!("height {}, {newest}", chain.height),
        );
        //* A wrong clock makes a new share look old, which its own check tells.
        if has_peers && !self.is_regtest && self.clock().is_none() {
            //* Nor can the peers' shares be stored on a full disk.
            finding.with_message(
                "Shares come every few seconds while anybody mines on this share chain. If \
                 somebody does, P2Pool's log may say why this node adds none.",
            )
        } else {
            finding
        }
    }

    fn share_chain_sync(&self, chain: &ShareChainFacts, has_peers: bool) -> Finding {
        let finding = Finding::syncing(
            f64::from(chain.height) / f64::from(chain.header_height),
            format!("height {} of {}", chain.height, chain.header_height),
        );
        let still_secs = self.now.saturating_sub(chain.grew_at);
        if still_secs < STUCK_SYNC_SECS {
            return if has_peers {
                self.explain_unless_told(finding, "This node catches up by itself.")
            } else {
                finding
            };
        }
        self.explain_unless_told(
            Finding {
                level: Level::Urgent,
                value: "Stuck".to_string(),
                ..finding
            },
            &format!(
                "This node knows of newer shares but has added none for {}. P2Pool's log may say \
                 why. If it stops again after a restart, remove the store directory (keeping \
                 payout_trees/) and sync again.",
                fmt_duration(still_secs)
            ),
        )
    }

    fn peers(&self, peers: Option<PeerCounts>) -> Finding {
        let Some(peers) = peers else {
            return Finding::new(Level::Notice, "Unknown", "").with_message(
                "The part of the node that talks to its peers did not answer in time.",
            );
        };
        if peers.connected > 0 {
            return Finding::new(
                Level::Good,
                format!("{} connected", peers.connected),
                format!("{} out, {} in", peers.outgoing, peers.incoming),
            );
        }
        if self.is_regtest {
            return Finding::new(Level::Good, "None", "");
        }
        let up_secs = self.now.saturating_sub(self.stage.since);
        if up_secs < FIRST_PEER_SECS {
            return Finding::new(Level::Notice, "None yet", "looking for some");
        }
        Finding::new(Level::Urgent, "None", "").with_message(
            "This node hears of no other miner's shares, and nobody hears of its own. Check its \
             internet connection and dial_peers under [network]. If they are in order, look for a \
             newer P2Pool: after a change of the pool's rules, old and new nodes do not connect.",
        )
    }

    fn mining(&self, running: &RunningFacts) -> Finding {
        let chain = running.share_chain.as_ref();
        if chain.is_some_and(|chain| chain.stopped_by_split) {
            return Finding::new(Level::Urgent, "Stopped", "by a share chain split").with_message(
                "Two long branches of the share chain compete, and miners get no work until you \
                 choose one with trusted_share under [network].",
            );
        }
        if !running.mining.port_open {
            return self.closed_mining_port(running);
        }
        let Some(work_height) = running.mining.work_height else {
            return self.no_work();
        };
        let detail = format!("for block {work_height}");
        match self.old_work_level(work_height) {
            Some(Level::Urgent) => {
                return self.explain_unless_told(
                    Finding::new(Level::Urgent, "Old work", detail),
                    "Miners still work on a block that is already found, so their work is lost. \
                     P2Pool's log says why no newer template arrives.",
                );
            }
            Some(level) => return Finding::new(level, "Old work", detail),
            None => {}
        }
        if chain.is_some_and(ShareChainFacts::is_syncing) {
            return Finding::new(Level::Notice, "Too early", detail).with_message(
                "Miners get work while the share chain is syncing, but their shares build on old \
                 ones and do not count. wait_for_chain_sync = true under [stratum] keeps the \
                 mining port closed until then.",
            );
        }
        Finding::new(Level::Good, "Ready", detail)
    }

    /// `wait_for_chain_sync` keeps the port closed until the share chain is
    /// current. It never is while nobody mines on it, so after a while without
    /// a sync this says how one node begins.
    fn closed_mining_port(&self, running: &RunningFacts) -> Finding {
        let finding = Finding::new(Level::Notice, "Waiting", "for the share chain");
        let Some(chain) = &running.share_chain else {
            return finding;
        };
        if chain.current {
            return Finding::new(Level::Notice, "Waiting", "");
        }
        let up_secs = self.now.saturating_sub(self.stage.since);
        let has_peers = running.peers.is_some_and(|peers| peers.connected > 0);
        if chain.is_syncing() || up_secs < FIRST_PEER_SECS || (chain.height > 0 && !has_peers) {
            return finding;
        }
        finding.with_message(
            "The mining port opens once the share chain has a share of the last five minutes. If \
             nobody mines on it yet, one node has to begin: set wait_for_chain_sync = false under \
             [stratum] there and restart it.",
        )
    }

    fn no_work(&self) -> Finding {
        let up_secs = self.now.saturating_sub(self.stage.since);
        if up_secs < LOST_CONTACT_AFTER.as_secs() {
            return Finding::new(Level::Notice, "Preparing", "the first work");
        }
        self.explain_unless_told(
            Finding::new(Level::Urgent, "No work", ""),
            "P2Pool has no work for miners. Its log says why. If the disk was full, make room and \
             restart P2Pool.",
        )
    }

    /// Whether the Bitcoin Cash node answers and has its chain. A warning it
    /// has for its operator does not count against it.
    fn is_bitcoin_node_ready(&self) -> bool {
        let node = &self.bitcoin_node;
        node.failure.is_none()
            && (node.report.as_ref())
                .is_some_and(|report| self.bitcoin_node_not_ready(report).is_none())
    }

    fn is_share_chain_current(&self) -> bool {
        (self.running.as_ref())
            .and_then(|running| running.share_chain.as_ref())
            .is_some_and(|chain| chain.current)
    }

    /// `finding` with `message`, unless the check of the Bitcoin Cash node
    /// already tells of the trouble behind it.
    fn explain_unless_told(&self, finding: Finding, message: &str) -> Finding {
        if self.is_bitcoin_node_ready() {
            finding.with_message(message)
        } else {
            finding
        }
    }

    /// How bad it is that miners work on the block at `work_height`, `None`
    /// when it is not. After each block of the node the next template has
    /// [`NEXT_WORK_SECS`] to arrive; work that is more than that one block
    /// behind is worth a look all the same, or a chain with quick blocks would
    /// hide that no template arrives at all.
    fn old_work_level(&self, work_height: u32) -> Option<Level> {
        let height = self.bitcoin_node.report.as_ref()?.blocks?;
        let is_waiting_over = self.height_age_secs() > NEXT_WORK_SECS;
        match height.cmp(&u64::from(work_height)) {
            Ordering::Less => None,
            Ordering::Equal | Ordering::Greater if is_waiting_over => Some(Level::Urgent),
            Ordering::Equal => None,
            Ordering::Greater => Some(Level::Notice),
        }
    }

    /// For how long the Bitcoin Cash node has been at its height.
    fn height_age_secs(&self) -> u64 {
        self.bitcoin_node
            .height_seen_at
            .map_or(0, |seen_at| self.now.saturating_sub(seen_at))
    }

    /// `None` unless the clock is known to be wrong. It is never said to be
    /// right: BCHN compares its clock with a peer's once, when the two connect,
    /// so it does not hear of a clock that went wrong later.
    fn clock(&self) -> Option<Finding> {
        if self.bitcoin_node.failure.is_some() {
            return None;
        }
        let ahead_secs = self.bitcoin_node.report.as_ref()?.clock_ahead_secs?;
        let off_secs = ahead_secs.unsigned_abs();
        if off_secs < CLOCK_NOTICE_SECS {
            return None;
        }
        let is_ahead = ahead_secs > 0;
        let direction = if is_ahead { "ahead" } else { "behind" };
        let off = format!("{} {direction}", fmt_duration(off_secs));
        let level = if off_secs < MAX_FUTURE_TIME_SECS {
            Level::Notice
        } else {
            Level::Urgent
        };
        let consequence = if is_ahead {
            "other nodes refuse this node's shares"
        } else {
            "this node refuses other nodes' shares"
        };
        let bitcoin_node = self.bitcoin_node_name();
        Some(
            Finding::new(level, off, "by the network's time").with_message(format!(
                "At {} or more, {consequence}. Turn on time synchronisation (NTP) here and on \
                 the {bitcoin_node}'s computer. If both clocks are right, restart the \
                 {bitcoin_node}: it compares clocks only when it connects to a peer.",
                fmt_duration(MAX_FUTURE_TIME_SECS)
            )),
        )
    }
}

impl NodeWatch {
    /// The status of the node behind this watch, which mines on
    /// `app_config`'s chain. `running` is `None` while it is starting.
    pub(crate) fn status(
        &self,
        app_config: &AppConfig,
        for_operator: bool,
        running: Option<RunningFacts>,
    ) -> NodeStatus {
        Facts {
            now: unix_now(),
            started_at: self.started_at,
            stage: self.stage.borrow().clone(),
            is_bitcoin_cash: app_config.cash_network.is_some(),
            is_regtest: app_config.network == Network::Regtest,
            for_operator,
            bitcoin_node: self.bitcoin_node.borrow().clone(),
            refuses_newer_shares: upgrade_watch::current().stage == UpgradeStage::Behind,
            running,
        }
        .judge()
    }

    fn mining(&self) -> MiningFacts {
        MiningFacts {
            port_open: *self.mining_port_open.borrow(),
            work_height: self
                .work
                .borrow()
                .as_ref()
                .map(|work| work.bitcoin_height()),
        }
    }
}

/// The status of a node that is up, whose store has `share_chain`.
pub(crate) async fn running_status(
    state: &AppState,
    share_chain: Option<ShareChainFacts>,
    for_operator: bool,
) -> NodeStatus {
    let running = RunningFacts {
        share_chain,
        peers: count_peers(state).await,
        mining: state.node_watch.mining(),
    };
    state
        .node_watch
        .status(&state.app_config, for_operator, Some(running))
}

/// `None`, with a line in the log, when the P2P part of the node does not
/// answer.
async fn count_peers(state: &AppState) -> Option<PeerCounts> {
    match timeout(PEER_COUNT_TIMEOUT, state.node_handle.get_p2p_health()).await {
        Ok(Ok(health)) => Some(PeerCounts {
            connected: health.connected_peers,
            outgoing: health.outgoing_peers,
            incoming: health.incoming_peers,
        }),
        Ok(Err(error)) => {
            warn!("Cannot count the peers for the node status: {error}");
            None
        }
        Err(_) => {
            warn!("Timed out counting the peers for the node status");
            None
        }
    }
}

/// The status of a node that is up, with the share chain read from its store.
pub(crate) async fn read_status(
    state: &AppState,
    for_operator: bool,
) -> Result<NodeStatus, ApiError> {
    let chain_store_handle = state.chain_store_handle.clone();
    let progress = state.node_watch.share_chain_progress.clone();
    let share_chain = run_store_read(&state.store_reads, move || {
        Ok(ShareChainFacts::read(&chain_store_handle, &progress))
    })
    .await?;
    Ok(running_status(state, share_chain, for_operator).await)
}

/// `GET /node_status`: whether the node is in order, as [`NodeStatus`]. It
/// answers 200 whatever the status is; `/health` is the one that fails.
pub(crate) async fn node_status(
    State(state): State<Arc<AppState>>,
    Extension(web): Extension<WebOptions>,
    headers: HeaderMap,
) -> Result<Json<NodeStatus>, ApiError> {
    let for_operator = is_operator(&state, &web, &headers);
    Ok(Json(read_status(&state, for_operator).await?))
}

/// `1 peer`, `2 peers`.
fn count_of(count: u64, noun: &str) -> String {
    let plural = if count == 1 { "" } else { "s" };
    format!("{count} {noun}{plural}")
}

#[cfg(test)]
mod tests;
