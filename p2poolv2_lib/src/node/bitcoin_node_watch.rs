// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The Bitcoin Cash node as this pool node sees it: whether it answers, how
//! far it has synced, how it stands with its peers, what it warns of, and
//! whether this computer's clock agrees with its network's.
//!
//! One task ([`start`]) asks the node in `[bitcoinrpc]` every
//! [`POLL_INTERVAL`] and publishes what it learned on a watch channel, from
//! before the node has synced until the pool node stops. The start-up checks
//! wait on that channel and the API's node status reads it, so a page opened
//! by a visitor never asks the node anything.
//!
//! BCHD and Knuth report less than BCHN does, so whatever a node may leave
//! out is an `Option` here.

use crate::config::coinbase_tag::{MAX_NODE_LINE_LENGTH, node_software_line};
use crate::stratum::work::gbt::LOST_CONTACT_AFTER;
use crate::utils::time_provider::{SystemTimeProvider, TimeProvider};
use bitcoindrpc::{BitcoinRpcConfig, BitcoindRpcClient, BitcoindRpcError, GetNetworkInfo};
use std::time::{Duration, UNIX_EPOCH};
use tokio::sync::watch;
use tokio::time::{Instant, MissedTickBehavior, interval};
use tracing::{error, info, warn};

/// How often the node is asked.
pub const POLL_INTERVAL: Duration = Duration::from_secs(10);

/// How often the log repeats what keeps the pool node from its work, so that
/// it is among the last lines whenever somebody looks.
pub const LOG_AGAIN_INTERVAL: Duration = Duration::from_secs(60);

/// The fewest peers a node judges the network's clock by. BCHN reports a
/// `timeoffset` of 0 until it has heard this many, which says nothing.
const MIN_PEERS_FOR_NETWORK_CLOCK: u64 = 5;

/// The longest a node may take to tell its time and still be compared with.
/// When it told it within that span is not known, so half of it is the most
/// the comparison can be wrong by.
const MAX_CLOCK_ROUND_TRIP: Duration = Duration::from_secs(4);

/// What the node said about itself in one round of questions.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BitcoinNodeReport {
    /// The node software and its version, such as `BCHN 29.2.1`.
    pub software: Option<String>,
    /// Whether the node says it is in its initial block download.
    pub initial_block_download: Option<bool>,
    /// Height of its best block.
    pub blocks: Option<u64>,
    /// Height of the best header it knows.
    pub headers: Option<u64>,
    /// Its own estimate of how much of the chain it has checked, 0 to 1.
    pub verification_progress: Option<f64>,
    /// How many Bitcoin Cash peers it is connected to.
    pub connections: Option<u64>,
    /// What it warns its operator of, each text once.
    pub warnings: Vec<String>,
    /// How many seconds this computer's clock is ahead of the network's,
    /// below 0 when it is behind. The network's clock is the node's own,
    /// corrected by what its peers told it. `None` when the node does not
    /// tell its time or has too few peers to judge by.
    pub clock_ahead_secs: Option<i64>,
}

impl BitcoinNodeReport {
    /// How many blocks the node knows of and has not checked yet.
    pub fn blocks_behind(&self) -> Option<u64> {
        Some(self.headers?.saturating_sub(self.blocks?))
    }
}

/// What stands between P2Pool and an answer, told apart by what an operator can
/// do about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    /// The node is not reached, or is too busy to answer.
    Silent,
    /// It says that it is still starting.
    Starting,
    /// It refuses the username or the password.
    LoginRefused,
    /// It takes no calls from this computer's address.
    AddressRefused,
    /// It takes no calls any more, because its release is too old.
    OutOfDate,
    /// Something answers, but not as a full node does.
    NotUnderstood,
}

impl From<&BitcoindRpcError> for FailureKind {
    fn from(error: &BitcoindRpcError) -> Self {
        match error {
            BitcoindRpcError::HttpError {
                status_code: 401, ..
            } => Self::LoginRefused,
            BitcoindRpcError::HttpError {
                status_code: 403, ..
            } => Self::AddressRefused,
            error if error.is_warming_up() => Self::Starting,
            error if error.is_out_of_date() => Self::OutOfDate,
            error if error.is_transient() => Self::Silent,
            _ => Self::NotUnderstood,
        }
    }
}

impl FailureKind {
    /// What the node does and what to do about it, to follow its name. It names
    /// no address, so anybody may read it.
    pub fn advice(self) -> &'static str {
        match self {
            Self::Silent => {
                "gives P2Pool no answer. Check that it runs, and that url under [bitcoinrpc] is \
                 right."
            }
            Self::Starting => "is still starting.",
            Self::LoginRefused => {
                "refuses P2Pool's login. Check username and password under [bitcoinrpc], and \
                 restart P2Pool after changing them."
            }
            Self::AddressRefused => {
                "takes no calls from this computer. Allow its address there (BCHN: rpcallowip in \
                 bitcoin.conf) and restart that node."
            }
            Self::OutOfDate => {
                "has switched its RPC off, because its release is too old for the rules of its \
                 network. Update it."
            }
            Self::NotUnderstood => {
                "does not answer as a full node does. Check that url under [bitcoinrpc] is its RPC \
                 address, such as http://127.0.0.1:8332."
            }
        }
    }
}

/// Why the node gives no answer, and since when.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BitcoinNodeFailure {
    /// Unix seconds of the first question that went unanswered.
    pub since: u64,
    /// The newest error. It can name the node's address, so it is for the
    /// operator only.
    pub reason: String,
    pub kind: FailureKind,
}

impl BitcoinNodeFailure {
    /// Whether it lasts, as of `now`, until somebody does something about it.
    /// A node that is starting gets there alone, and one that is silent has
    /// [`LOST_CONTACT_AFTER`] to come back.
    pub fn needs_somebody(&self, now: u64) -> bool {
        match self.kind {
            FailureKind::Starting => false,
            FailureKind::Silent => now.saturating_sub(self.since) >= LOST_CONTACT_AFTER.as_secs(),
            FailureKind::LoginRefused
            | FailureKind::AddressRefused
            | FailureKind::OutOfDate
            | FailureKind::NotUnderstood => true,
        }
    }
}

/// What is known about the node. Empty until the first question is settled.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BitcoinNodeState {
    /// Its newest answer, kept while it gives none.
    pub report: Option<BitcoinNodeReport>,
    /// Unix seconds at which its best block's height was first seen as it is
    /// in `report`: a node that has lost its network keeps the same one.
    pub height_seen_at: Option<u64>,
    /// Unix seconds since which it has reported no peers, `None` while it
    /// has some or does not say. A node that just started has none yet.
    pub alone_since: Option<u64>,
    /// Set while the node gives no answer.
    pub failure: Option<BitcoinNodeFailure>,
}

impl BitcoinNodeState {
    /// The state once the node answered with `report` at `now`.
    fn answered(self, report: BitcoinNodeReport, now: u64) -> Self {
        let is_same_height = self
            .report
            .is_some_and(|previous| previous.blocks == report.blocks);
        Self {
            height_seen_at: self.height_seen_at.filter(|_| is_same_height).or(Some(now)),
            alone_since: (report.connections == Some(0)).then(|| self.alone_since.unwrap_or(now)),
            report: Some(report),
            failure: None,
        }
    }

    /// The state once a question failed with `error` at `now`.
    fn failed(self, error: &BitcoindRpcError, now: u64) -> Self {
        let since = self.failure.map_or(now, |failure| failure.since);
        Self {
            failure: Some(BitcoinNodeFailure {
                since,
                reason: reason_of(error),
                kind: FailureKind::from(error),
            }),
            ..self
        }
    }
}

/// Start asking the node in `config`. The task ends once every receiver of
/// its channel is gone.
///
/// An error means no client could be made from `config`, not that the node
/// gave no answer.
pub fn start(
    config: &BitcoinRpcConfig,
) -> Result<watch::Receiver<BitcoinNodeState>, BitcoindRpcError> {
    let client = BitcoindRpcClient::new(&config.url, &config.username, &config.password)?
        .without_failure_logs();
    let (sender, receiver) = watch::channel(BitcoinNodeState::default());
    tokio::spawn(run(client, sender));
    Ok(receiver)
}

async fn run(client: BitcoindRpcClient, state: watch::Sender<BitcoinNodeState>) {
    let mut rounds = interval(POLL_INTERVAL);
    rounds.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut next_log = Instant::now();
    while !state.is_closed() {
        let round = rounds.tick().await;
        let answer = ask(&client).await;
        let now = SystemTimeProvider.seconds_since_epoch();
        let before = state.borrow().clone();
        let failure_before = before.failure.clone();
        let after = match answer {
            Ok(report) => before.answered(report, now),
            Err(error) => before.failed(&error, now),
        };
        let is_news = failure_before.as_ref().map(|failure| failure.kind)
            != after.failure.as_ref().map(|failure| failure.kind);
        if is_news || round >= next_log {
            log_failure(failure_before.as_ref(), after.failure.as_ref(), now);
            next_log = round + LOG_AGAIN_INTERVAL;
        }
        state.send_replace(after);
    }
}

/// `error` in one line of text. BCHN answers with a web page while it shuts
/// down, and with nothing at all when it refuses a login or an address.
fn reason_of(error: &BitcoindRpcError) -> String {
    match error {
        BitcoindRpcError::HttpError {
            status_code,
            message,
        } if message.is_empty() || message.trim_start().starts_with('<') => {
            format!("HTTP error {status_code}")
        }
        _ => error.to_string(),
    }
}

/// Log why the node gives no answer and what to do about it, or that its
/// answers are back. Nothing is logged of a node that goes on answering.
fn log_failure(before: Option<&BitcoinNodeFailure>, after: Option<&BitcoinNodeFailure>, now: u64) {
    match (before, after) {
        (_, Some(failure)) => {
            let what_to_do = format!(
                "The node in [bitcoinrpc] {} Asking again every {} s, last error: {}",
                failure.kind.advice(),
                POLL_INTERVAL.as_secs(),
                failure.reason
            );
            if failure.needs_somebody(now) {
                error!("{what_to_do}");
            } else {
                warn!("{what_to_do}");
            }
        }
        (Some(failure), None) => info!(
            "The node in [bitcoinrpc] answers again, after {} s",
            now.saturating_sub(failure.since)
        ),
        (None, None) => {}
    }
}

/// One round of questions. The first one decides whether the node answers;
/// the others add what a node may not offer, so their errors only leave
/// their fields out.
async fn ask(client: &BitcoindRpcClient) -> Result<BitcoinNodeReport, BitcoindRpcError> {
    let chain = client.getblockchaininfo().await?;
    let network = client.getnetworkinfo().await.unwrap_or_default();
    let clock_ahead_secs = clock_ahead_of_network_secs(client, &network).await;
    //* BCHN puts the same text in both answers.
    let mut warnings = chain.warnings;
    for warning in network.warnings {
        if !warnings.contains(&warning) {
            warnings.push(warning);
        }
    }
    Ok(BitcoinNodeReport {
        software: network
            .subversion
            .and_then(|subversion| node_software_line(&subversion, MAX_NODE_LINE_LENGTH).ok()),
        initial_block_download: chain.initial_block_download,
        blocks: chain.blocks,
        headers: chain.headers,
        verification_progress: chain.verification_progress,
        connections: network.connections,
        warnings,
        clock_ahead_secs,
    })
}

/// See [`BitcoinNodeReport::clock_ahead_secs`].
async fn clock_ahead_of_network_secs(
    client: &BitcoindRpcClient,
    network: &GetNetworkInfo,
) -> Option<i64> {
    if network.connections? < MIN_PEERS_FOR_NETWORK_CLOCK {
        return None;
    }
    //* BCHD 0.22.4 gives its peers' offset in getinfo, which other nodes no
    //* longer have. The timeoffset of its getnetworkinfo is the age of its
    //* newest block while it syncs, and 0 from then on.
    let peers_ahead_secs = match client.getinfo().await {
        Ok(info) => info.time_offset_secs,
        Err(error) if error.is_method_not_found() => network.time_offset_secs,
        Err(_) => None,
    }?;
    let ahead_of_node_millis = clock_ahead_of_node_millis(client).await?;
    Some(seconds_ahead_of_network(
        ahead_of_node_millis,
        peers_ahead_secs,
    ))
}

/// How many milliseconds this computer's clock is ahead of the node's, which
/// are two clocks only when the node runs on another computer. `None` when
/// the node does not tell its time, or not soon enough.
async fn clock_ahead_of_node_millis(client: &BitcoindRpcClient) -> Option<i64> {
    let asked_at = unix_millis()?;
    let node_time = i64::try_from(client.getnettotals().await.ok()?.time_millis?).ok()?;
    let round_trip = unix_millis()?.checked_sub(asked_at)?;
    let is_prompt = u128::try_from(round_trip).ok()? <= MAX_CLOCK_ROUND_TRIP.as_millis();
    is_prompt.then_some((asked_at + round_trip / 2).saturating_sub(node_time))
}

fn unix_millis() -> Option<i64> {
    let since_epoch = SystemTimeProvider.now().duration_since(UNIX_EPOCH).ok()?;
    i64::try_from(since_epoch.as_millis()).ok()
}

/// How many seconds this computer's clock is ahead of the network's, when it
/// is `ahead_of_node_millis` ahead of the node's and the node's peers are
/// `peers_ahead_secs` ahead of the node.
fn seconds_ahead_of_network(ahead_of_node_millis: i64, peers_ahead_secs: i64) -> i64 {
    let ahead_of_node_secs = (ahead_of_node_millis as f64 / 1_000.0).round() as i64;
    ahead_of_node_secs.saturating_sub(peers_ahead_secs)
}

#[cfg(test)]
mod tests;
