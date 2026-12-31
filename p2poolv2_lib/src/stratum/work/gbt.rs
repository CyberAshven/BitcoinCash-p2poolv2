// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::config::Chain;
use crate::stratum::work::block_template::{BlockTemplate, LightJob};
use crate::stratum::work::error::WorkError;
use crate::stratum::work::notify::{NotifyCmd, NotifySender};
use bitcoin::TxMerkleNode;
use bitcoin::hashes::{Hash, sha256d};
use bitcoindrpc::{BitcoinRpcConfig, BitcoindRpcClient, BitcoindRpcError};
use serde_json::json;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{debug, error, info, instrument, warn};

/// How long the node may give no template before mining work is withdrawn
/// ([`NotifyCmd::Withdraw`]): the 60 seconds P2Pool v1 waits before it
/// answers miners "lost contact with bitcoind". Past it, the latest template
/// may no longer build on the node's tip. Polls come every 10 seconds, so
/// this is six failed fetches in a row.
pub(crate) const LOST_CONTACT_AFTER: Duration = Duration::from_secs(60);

/// First wait before asking the node for a block template again after a
/// failed fetch. Doubles on each consecutive failure (`500 ms`, `1 s`, `2 s`,
/// `4 s`) within [`FAST_RETRY_WINDOW`], then falls back to the regular poll
/// interval so a busy or unreachable node is not flooded.
const FAST_RETRY_INITIAL_DELAY: Duration = Duration::from_millis(500);

/// How long after the first failed fetch in a burst `start_gbt` schedules
/// faster retries before returning to the regular poll interval.
const FAST_RETRY_WINDOW: Duration = Duration::from_secs(10);

/// Timing bounds for retrying a failed block template fetch faster than the
/// regular poll interval.
#[derive(Debug, Clone, Copy)]
struct FastRetryPolicy {
    initial_delay: Duration,
    window: Duration,
}

impl FastRetryPolicy {
    const DEFAULT: Self = Self {
        initial_delay: FAST_RETRY_INITIAL_DELAY,
        window: FAST_RETRY_WINDOW,
    };
}

/// Tracks a burst of failed template fetches so `start_gbt` asks again
/// quickly when a node briefly refuses `getblocktemplate` (for example while
/// its connected chain catches up with a newly received block) without
/// flooding a node that stays busy or down.
#[derive(Debug)]
struct TemplateRetry {
    policy: FastRetryPolicy,
    burst_start: Option<Instant>,
    next_delay: Duration,
}

impl TemplateRetry {
    fn new(policy: FastRetryPolicy) -> Self {
        Self {
            policy,
            burst_start: None,
            next_delay: policy.initial_delay,
        }
    }

    /// Record a successful template fetch and reset the backoff state.
    /// Returns whether this ended an active fast-retry burst.
    fn received(&mut self) -> bool {
        self.next_delay = self.policy.initial_delay;
        self.burst_start.take().is_some()
    }

    /// Record a failed fetch at `now` and return the shorter wait to use
    /// before the next attempt, or `None` to stay on `poll_interval`.
    fn failed(&mut self, now: Instant, poll_interval: Duration) -> Option<Duration> {
        let start = *self.burst_start.get_or_insert(now);
        let delay = self.next_delay;
        if delay >= poll_interval
            || now.duration_since(start).saturating_add(delay) > self.policy.window
        {
            return None;
        }
        self.next_delay = delay.saturating_mul(2);
        Some(delay)
    }

    /// What is left at `now` of the regular poll interval, counted from the
    /// start of the burst, so that a burst does not put the poll off.
    fn rest_of_poll(&self, now: Instant, poll_interval: Duration) -> Duration {
        self.burst_start.map_or(poll_interval, |start| {
            poll_interval.saturating_sub(now.duration_since(start))
        })
    }
}

/// When the node last gave a template, and whether mining work is withdrawn
/// for want of one.
#[derive(Debug)]
struct TemplateContact {
    last_template: Instant,
    withdrawn: bool,
}

impl TemplateContact {
    /// Contact as of `now`: the task starts right after the node answered at
    /// startup.
    fn new(now: Instant) -> Self {
        Self {
            last_template: now,
            withdrawn: false,
        }
    }

    /// A template arrived at `now`. Returns whether work was withdrawn until
    /// now.
    fn received(&mut self, now: Instant) -> bool {
        self.last_template = now;
        std::mem::take(&mut self.withdrawn)
    }

    /// A fetch failed at `now`. Returns whether to withdraw work: once, when
    /// the node has given no template for [`LOST_CONTACT_AFTER`].
    fn failed(&mut self, now: Instant) -> bool {
        if self.withdrawn || now.duration_since(self.last_template) < LOST_CONTACT_AFTER {
            return false;
        }
        self.withdrawn = true;
        true
    }
}

/// Whether the node's templates have reached the block that woke the template
/// task. A node announces a block on its P2P port before it has connected it
/// (Knuth), and until then answers `getblocktemplate` with a template on the
/// old parent.
#[derive(Debug, Default)]
struct AnnouncedBlock {
    /// Parent and bits of the latest template. New bits on the same parent
    /// are news too: a test network's minimum-difficulty rule brings them.
    latest: Option<(String, String)>,
    waiting: bool,
    /// The old template was sent once since the announcement.
    repeated: bool,
}

/// What came of one question for a template.
#[derive(Debug, PartialEq, Eq)]
enum Fetched {
    /// A current template was sent.
    Current,
    /// The template is behind the announced block.
    Behind,
    /// The node gave no usable template.
    Nothing,
}

/// What to do with a template, by [`AnnouncedBlock::received`].
#[derive(Debug, PartialEq, Eq)]
enum Arrival {
    /// Send it; the next one is due at the regular poll.
    Current,
    /// Send it, and ask again soon: it is still on the old parent.
    Behind,
    /// Ask again soon and send nothing: the miners have this work.
    StillBehind,
}

impl AnnouncedBlock {
    /// A block was announced, or something else asked for a new template.
    fn announced(&mut self) {
        self.waiting = true;
        self.repeated = false;
    }

    /// Stop waiting: the fast retries are used up and the poll goes on. A
    /// wake-up without a new block, such as a second announcement of the
    /// same one, ends here.
    fn give_up(&mut self) {
        self.waiting = false;
    }

    fn received(&mut self, template: &BlockTemplate) -> Arrival {
        let on = (template.previousblockhash.clone(), template.bits.clone());
        if self.latest.as_ref() != Some(&on) {
            self.latest = Some(on);
            self.waiting = false;
        }
        if !self.waiting {
            Arrival::Current
        } else if std::mem::replace(&mut self.repeated, true) {
            Arrival::StillBehind
        } else {
            Arrival::Behind
        }
    }
}

/// Withdraw mining work if `contact` says the node has given no template for
/// too long.
async fn withdraw_if_lost(contact: &mut TemplateContact, result_tx: &NotifySender) {
    if contact.failed(Instant::now()) && result_tx.send(NotifyCmd::Withdraw).await.is_err() {
        error!("Failed to send the work withdrawal to channel");
    }
}

/// Note a template's arrival in `contact`, logging the end of a withdrawal.
fn note_template(contact: &mut TemplateContact) {
    if contact.received(Instant::now()) {
        info!("The node gives templates again; mining work is published");
    }
}

#[cfg(test)]
const GBT_NO_TRANSACTIONS_FIXTURE: &str =
    include_str!("../../../../p2poolv2_tests/test_data/gbt/signet/gbt-no-transactions.json");

/// Why a fetch with `template_source = "rpc_light"` took the node's full
/// template. Each is warned about once ([`LightTemplateLog`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LightFallback {
    /// The node has no `getblocktemplatelight` (method not found), as BCHD.
    NoLightTemplateRpc,
    /// `getblocktemplatelight` failed.
    LightTemplateFailed,
    /// The light template has no `job_id` or no `merkle`, or it is malformed.
    LightTemplateUnusable,
    /// `getmininginfo` failed or reports no `miningblocksizelimit`, without
    /// which a block on a light template has no size bound (BCHD, Knuth).
    NoMiningSizeLimit,
}

/// A light template the node could not give, and why.
#[derive(Debug)]
struct LightTemplateUnavailable {
    reason: LightFallback,
    detail: String,
}

/// What a `template_source = "rpc_light"` template task remembers between
/// fetches, so that each fallback reason, and a node with no template at
/// all, is logged once rather than at every poll.
#[derive(Debug, Default)]
struct LightTemplateLog {
    /// The fallback reasons warned about so far.
    warned: Vec<LightFallback>,
    /// Whether the node was reported to give no template at all. Cleared when
    /// it gives one again.
    reported_no_template: bool,
}

/// Compute merkle branches for the transactions in the block template
/// Return an error for invalid transaction IDs instead of panicking on node data.
/// A light template's branch is the one the node gave ([`LightJob`]).
#[allow(dead_code)]
pub fn build_merkle_branches_for_template(
    template: &BlockTemplate,
) -> Result<Vec<sha256d::Hash>, WorkError> {
    if let Some(light) = &template.light {
        return Ok(light
            .merkle_branch
            .iter()
            .map(|node| node.to_raw_hash())
            .collect());
    }
    let txids = template
        .transactions
        .iter()
        .map(|transaction| {
            transaction.txid.parse().map_err(|error| WorkError {
                message: format!("Invalid template transaction ID: {error}"),
            })
        })
        .collect::<Result<_, _>>()?;
    Ok(compute_merkle_branches(txids))
}

/// Fetch and validate a BCHN template before exposing it to the mining pipeline.
pub async fn get_bch_block_template(
    bitcoind: &BitcoindRpcClient,
) -> Result<BlockTemplate, WorkError> {
    let json = bitcoind
        .get_bch_block_template()
        .await
        .map_err(|error| WorkError {
            message: error.to_string(),
        })?;
    parse_bch_block_template(&json)
}

/// Parse and validate a full BCH template.
fn parse_bch_block_template(json: &str) -> Result<BlockTemplate, WorkError> {
    let template: BlockTemplate = serde_json::from_str(json).map_err(|error| WorkError {
        message: format!("Invalid BCH template JSON: {error}"),
    })?;
    template.validate_bch()?;
    Ok(template)
}

/// Template fetch outcome: a ready template, or no usable template this cycle.
enum TemplateOutcome {
    Ready(Arc<BlockTemplate>),
    Unavailable,
}

/// Template fetch failure classified by whether polling may recover.
#[derive(Debug)]
enum FetchError {
    /// Node rejected the request parameters (`-8`) or required an unknown
    /// `!rule`. Retrying gets the same refusal, so `start_gbt` must exit.
    Fatal(WorkError),
    /// Transient node, parse, or BCH template validation error that leaves the
    /// node running to retry on the next tick or trigger.
    Transient(WorkError),
}

impl FetchError {
    fn into_work_error(self) -> WorkError {
        match self {
            FetchError::Fatal(error) | FetchError::Transient(error) => error,
        }
    }
}

/// Validate a full BCH `getblocktemplate` result, separating fatal required-rule
/// or `-8` parameter refusals from transient failures and mismatched Bitcoin rules.
fn finish_bch_full_template(
    rpc_result: Result<String, BitcoindRpcError>,
    mut light_log: Option<&mut LightTemplateLog>,
    unavailable_detail: Option<&str>,
) -> Result<Option<BlockTemplate>, FetchError> {
    let json = match rpc_result {
        Ok(json) => json,
        Err(error) if error.is_method_not_found() => {
            if let Some(log) = light_log.as_deref_mut()
                && !log.reported_no_template
            {
                let detail = unavailable_detail.unwrap_or("none usable");
                error!(
                    "The node offers neither a usable light template ({detail}) nor getblocktemplate; \
                     no mining work until it gives a template"
                );
                log.reported_no_template = true;
            }
            return Ok(None);
        }
        Err(error) if error.is_invalid_parameter() => {
            return Err(FetchError::Fatal(WorkError {
                message: format!("bitcoind rejected getblocktemplate request: {error}"),
            }));
        }
        Err(error) => {
            return Err(FetchError::Transient(WorkError {
                message: error.to_string(),
            }));
        }
    };
    if let Some(log) = light_log {
        log.reported_no_template = false;
    }
    let template = parse_bch_block_template(&json).map_err(FetchError::Transient)?;
    template.check_required_rules().map_err(FetchError::Fatal)?;
    Ok(Some(template))
}

/// Fetch a light template for `template_source = "rpc_light"`, or the
/// node's full template when it gives no usable light one: per template,
/// so a node that gains or loses light templates is followed. BCHN gives
/// light templates. BCHD has none, and Knuth's cannot be used while its
/// `getmininginfo` has no `miningblocksizelimit`.
///
/// Each fallback reason is warned about the first time only. `Ok(None)`
/// when the node has no `getblocktemplate` either, which is logged once
/// until the node gives a template again.
#[cfg_attr(not(test), allow(dead_code))]
async fn get_bch_light_or_full_template(
    bitcoind: &BitcoindRpcClient,
    log: &mut LightTemplateLog,
) -> Result<Option<BlockTemplate>, WorkError> {
    get_bch_light_or_full_template_checked(bitcoind, log)
        .await
        .map_err(FetchError::into_work_error)
}

/// Same as [`get_bch_light_or_full_template`], keeping fatal required-rule or
/// parameter refusals distinct from transient fallbacks.
async fn get_bch_light_or_full_template_checked(
    bitcoind: &BitcoindRpcClient,
    log: &mut LightTemplateLog,
) -> Result<Option<BlockTemplate>, FetchError> {
    let unavailable = match get_bch_light_block_template(bitcoind).await {
        Ok(template) => {
            log.reported_no_template = false;
            template.check_required_rules().map_err(FetchError::Fatal)?;
            return Ok(Some(template));
        }
        Err(unavailable) => unavailable,
    };
    if log.warned.contains(&unavailable.reason) {
        debug!("Taking the node's full template: {}", unavailable.detail);
    } else {
        warn!(
            "No usable light template from the node ({}); taking its full template \
             (getblocktemplate) instead. Logged once for this reason",
            unavailable.detail
        );
        log.warned.push(unavailable.reason);
    }
    finish_bch_full_template(
        bitcoind.get_bch_block_template().await,
        Some(log),
        Some(&unavailable.detail),
    )
}

/// Fetch a light template: `getblocktemplatelight`, then `getmininginfo`
/// for the node's mining size limit, which bounds the size of a block on it.
async fn get_bch_light_block_template(
    bitcoind: &BitcoindRpcClient,
) -> Result<BlockTemplate, LightTemplateUnavailable> {
    let json = bitcoind
        .get_bch_block_template_light()
        .await
        .map_err(|error| {
            if error.is_method_not_found() {
                LightTemplateUnavailable {
                    reason: LightFallback::NoLightTemplateRpc,
                    detail: "the node has no getblocktemplatelight".to_string(),
                }
            } else {
                LightTemplateUnavailable {
                    reason: LightFallback::LightTemplateFailed,
                    detail: format!("getblocktemplatelight failed: {error}"),
                }
            }
        })?;
    let (mut template, job_id, merkle_branch) = parse_bch_light_block_template(&json)?;
    let no_mining_size_limit = |detail: String| LightTemplateUnavailable {
        reason: LightFallback::NoMiningSizeLimit,
        detail,
    };
    let mining_block_size_limit = bitcoind
        .getmininginfo()
        .await
        .map_err(|error| no_mining_size_limit(format!("getmininginfo failed: {error}")))?
        .mining_block_size_limit
        .ok_or_else(|| {
            no_mining_size_limit("getmininginfo reports no miningblocksizelimit".to_string())
        })?;
    template.light = Some(LightJob {
        job_id,
        merkle_branch,
        mining_block_size_limit,
    });
    template
        .validate_bch()
        .map_err(|error| LightTemplateUnavailable {
            reason: LightFallback::LightTemplateUnusable,
            detail: error.message,
        })?;
    Ok(template)
}

/// Read a `getblocktemplatelight` result: a template without `transactions`,
/// with the node's `job_id` and the coinbase's merkle branch `merkle`, whose
/// hashes are shown like transaction IDs. Returns the template, the job id
/// and the branch.
///
/// A light template may lack `coinbaseaux` and `sigoplimit` (Knuth's sends
/// the same limit as `sigchecklimit`). They are filled in here, for light
/// templates only; a full template must carry them. Any template may lack
/// `longpollid` ([`BlockTemplate::longpollid`]).
fn parse_bch_light_block_template(
    json: &str,
) -> Result<(BlockTemplate, String, Vec<TxMerkleNode>), LightTemplateUnavailable> {
    let unusable = |detail: String| LightTemplateUnavailable {
        reason: LightFallback::LightTemplateUnusable,
        detail,
    };
    let mut value: serde_json::Value = serde_json::from_str(json)
        .map_err(|error| unusable(format!("invalid light template JSON: {error}")))?;
    let fields = value
        .as_object_mut()
        .ok_or_else(|| unusable("the light template is not a JSON object".to_string()))?;
    let job_id = match fields.remove("job_id") {
        Some(serde_json::Value::String(job_id)) if !job_id.is_empty() => job_id,
        _ => return Err(unusable("the light template has no job_id".to_string())),
    };
    let merkle: Vec<String> = fields
        .remove("merkle")
        .map(serde_json::from_value)
        .transpose()
        .map_err(|error| unusable(format!("invalid light template merkle: {error}")))?
        .ok_or_else(|| unusable("the light template has no merkle".to_string()))?;
    let merkle_branch = merkle
        .iter()
        .map(|hash| {
            hash.parse::<sha256d::Hash>()
                .map(TxMerkleNode::from_raw_hash)
        })
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| unusable(format!("invalid light template merkle hash: {error}")))?;
    fields.entry("transactions").or_insert_with(|| json!([]));
    fields.entry("coinbaseaux").or_insert_with(|| json!({}));
    if !fields.contains_key("sigoplimit")
        && let Some(sigchecklimit) = fields.get("sigchecklimit").cloned()
    {
        fields.insert("sigoplimit".to_string(), sigchecklimit);
    }
    let template: BlockTemplate = serde_json::from_value(value)
        .map_err(|error| unusable(format!("invalid light template: {error}")))?;
    Ok((template, job_id, merkle_branch))
}

/// Compute the bitcoin merkle root by walking the merkle branches from the
/// coinbase txid upward. Each branch is the right sibling at that tree level.
///
/// This is different from rust-bitcoin's calculate_root, which treats the
/// vector as leaves of tree
///
/// Returns the coinbase txid directly when branches is empty (coinbase-only block).
pub fn compute_merkle_root_from_branches(
    coinbase_txid: bitcoin::Txid,
    branches: &[bitcoin::TxMerkleNode],
) -> bitcoin::TxMerkleNode {
    let mut current = bitcoin::TxMerkleNode::from_raw_hash(coinbase_txid.into());
    for branch in branches {
        let mut combined = Vec::with_capacity(64);
        combined.extend_from_slice(current.as_raw_hash().as_byte_array());
        combined.extend_from_slice(branch.as_raw_hash().as_byte_array());
        current = bitcoin::TxMerkleNode::from_raw_hash(sha256d::Hash::hash(&combined));
    }
    current
}

/// Compute merkle branch from coinbase transaction and BlockTemplate's transactions
pub(crate) fn compute_merkle_branches(input_txids: Vec<sha256d::Hash>) -> Vec<sha256d::Hash> {
    let mut txids = input_txids.clone();
    let mut merkle_branches = Vec::new();
    while !txids.is_empty() {
        merkle_branches.push(txids[0]);
        let mut new_txids = Vec::new();
        for i in (1..txids.len()).step_by(2) {
            let left = txids[i];
            let right = if i + 1 < txids.len() {
                txids[i + 1]
            } else {
                left
            };
            let hash = sha256d::Hash::hash(&[left, right].concat());
            new_txids.push(hash);
        }
        txids = new_txids;
    }
    merkle_branches
}

/// Fetch the template for the configured chain.
///
/// Returns `Ok(TemplateOutcome::Ready)` when a template was fetched and
/// validated, and `Ok(TemplateOutcome::Unavailable)` when a transient failure
/// occurred or the node has no usable template yet.
///
/// Returns an error when the node requires a consensus rule P2Poolv2 does not
/// implement (`RPC_INVALID_PARAMETER` on a non-fallback full template request
/// or an unknown `!`-prefixed rule in the served template), because retrying
/// gets the same answer.
async fn fetch_template(
    bitcoind: &BitcoindRpcClient,
    network: bitcoin::Network,
    chain: Chain,
    light_log: Option<&mut LightTemplateLog>,
) -> Result<TemplateOutcome, WorkError> {
    match (chain, light_log) {
        (Chain::Bitcoin, _) => match get_block_template(bitcoind, network).await {
            Ok(template) => {
                template.check_required_rules()?;
                Ok(TemplateOutcome::Ready(Arc::new(template)))
            }
            Err(error) if error.is_invalid_parameter() => Err(WorkError {
                message: format!("bitcoind rejected getblocktemplate request: {error}"),
            }),
            Err(error) => {
                error!("Error polling block template: {error}");
                Ok(TemplateOutcome::Unavailable)
            }
        },
        (Chain::BitcoinCash, None) => {
            match finish_bch_full_template(bitcoind.get_bch_block_template().await, None, None) {
                Ok(Some(template)) => Ok(TemplateOutcome::Ready(Arc::new(template))),
                Ok(None) => Ok(TemplateOutcome::Unavailable),
                Err(FetchError::Fatal(error)) => Err(error),
                Err(FetchError::Transient(error)) => {
                    error!("Error polling block template: {error}");
                    Ok(TemplateOutcome::Unavailable)
                }
            }
        }
        (Chain::BitcoinCash, Some(log)) => {
            match get_bch_light_or_full_template_checked(bitcoind, log).await {
                Ok(Some(template)) => Ok(TemplateOutcome::Ready(Arc::new(template))),
                Ok(None) => Ok(TemplateOutcome::Unavailable),
                Err(FetchError::Fatal(error)) => Err(error),
                Err(FetchError::Transient(error)) => {
                    error!("Error polling block template: {error}");
                    Ok(TemplateOutcome::Unavailable)
                }
            }
        }
    }
}

/// Fetch a block template for `chain` and forward it to the notifier.
///
/// Withdraws work if no usable template arrived for `LOST_CONTACT_AFTER`.
/// Returns `Err` on a fatal rule refusal.
async fn fetch_and_send_template(
    bitcoind: &BitcoindRpcClient,
    network: bitcoin::Network,
    chain: Chain,
    light_log: Option<&mut LightTemplateLog>,
    result_tx: &NotifySender,
    contact: &mut TemplateContact,
    announced: &mut AnnouncedBlock,
) -> Result<Fetched, WorkError> {
    match fetch_template(bitcoind, network, chain, light_log).await? {
        TemplateOutcome::Ready(template) => {
            note_template(contact);
            let arrival = announced.received(&template);
            if arrival != Arrival::StillBehind
                && result_tx
                    .send(NotifyCmd::SendToAll { template })
                    .await
                    .is_err()
            {
                error!("Failed to send block template to channel");
            }
            Ok(match arrival {
                Arrival::Current => Fetched::Current,
                Arrival::Behind | Arrival::StillBehind => Fetched::Behind,
            })
        }
        TemplateOutcome::Unavailable => {
            withdraw_if_lost(contact, result_tx).await;
            Ok(Fetched::Nothing)
        }
    }
}

/// Get a new blocktemplate from the bitcoind server
/// Parse the received JSON into a BlockTemplate struct and return it.
///
/// Keeps bitcoind's error as is, so the caller can tell rejected request
/// parameters apart from a passing failure. A template that does not parse is
/// returned as `BitcoindRpcError::ParseError`.
#[instrument(level = "debug", skip(bitcoind))]
async fn get_block_template(
    bitcoind: &BitcoindRpcClient,
    network: bitcoin::Network,
) -> Result<BlockTemplate, BitcoindRpcError> {
    let blocktemplate_json = bitcoind.getblocktemplate(network).await?;
    serde_json::from_str::<BlockTemplate>(blocktemplate_json.as_str()).map_err(|error| {
        BitcoindRpcError::ParseError {
            message: format!("Failed to parse block template: {error}"),
        }
    })
}

/// Fetch block templates from the node and send them to the notifier.
///
/// Listen to zmqpubhashblock from the node.
/// Otherwise, poll for new block templates every poll_interval seconds.
/// When a fetch fails transiently, retry with doubling waits starting at
/// [`FAST_RETRY_INITIAL_DELAY`] within [`FAST_RETRY_WINDOW`] before returning
/// to `poll_interval`, so a node catching up on a new block delivers a
/// template promptly without flooding a node that stays busy or down. A
/// template that is still on the old parent after a block was announced is
/// asked for again the same way, in a burst of its own: every announcement
/// starts that one anew, but none restarts the burst of an outage.
/// With `light_templates` (`template_source = "rpc_light"`, Bitcoin Cash)
/// each fetch asks for a light template first, falling back to full templates
/// when a node offers no usable light one.
///
/// Runs until the ZMQ/trigger channel closes, then returns Ok. Returns an
/// error when the RPC client cannot be built or when the node requires a rule
/// P2Poolv2 does not implement; the node shuts down on either error.
pub async fn start_gbt(
    bitcoin_config: BitcoinRpcConfig,
    result_tx: NotifySender,
    poll_interval: u64,
    network: bitcoin::Network,
    chain: Chain,
    light_templates: bool,
    zmq_trigger_rx: tokio::sync::mpsc::Receiver<()>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    start_gbt_with_retry(
        bitcoin_config,
        result_tx,
        poll_interval,
        network,
        chain,
        light_templates,
        zmq_trigger_rx,
        FastRetryPolicy::DEFAULT,
    )
    .await
}

#[allow(clippy::too_many_arguments)] // mirrors start_gbt with an explicit retry policy for tests
async fn start_gbt_with_retry(
    bitcoin_config: BitcoinRpcConfig,
    result_tx: NotifySender,
    poll_interval: u64,
    network: bitcoin::Network,
    chain: Chain,
    light_templates: bool,
    mut zmq_trigger_rx: tokio::sync::mpsc::Receiver<()>,
    retry_policy: FastRetryPolicy,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    // Create the RPC client once and reuse it for all requests
    let bitcoind = match BitcoindRpcClient::new(
        &bitcoin_config.url,
        &bitcoin_config.username,
        &bitcoin_config.password,
    ) {
        Ok(client) => client,
        Err(e) => {
            error!("Failed to connect to bitcoind: {}", e);
            return Err(Box::new(WorkError {
                message: format!("Failed to connect to bitcoind: {e}"),
            }));
        }
    };

    // Print network difficulty at startup
    if let Ok(difficulty) = bitcoind.get_difficulty().await {
        debug!("Bitcoin network difficulty: {}", difficulty);
    }

    let poll_duration = Duration::from_secs(poll_interval);
    // first tick will happen instantly
    let mut interval = tokio::time::interval(poll_duration);
    // avoid spamming if it is taking longer than [poll_internal]
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut light_log = light_templates.then(LightTemplateLog::default);
    let mut contact = TemplateContact::new(Instant::now());
    let mut outage = TemplateRetry::new(retry_policy);
    let mut behind = TemplateRetry::new(retry_policy);
    let mut announced = AnnouncedBlock::default();

    loop {
        let woken = tokio::select! {
            _ = interval.tick() => false,
            result = zmq_trigger_rx.recv() => {
                if result.is_none() {
                    debug!("ZMQ channel closed, stopping GBT task");
                    return Ok(());
                }
                debug!("Received ZMQ block notification");
                announced.announced();
                behind = TemplateRetry::new(retry_policy);
                true
            }
        };
        let fetched = fetch_and_send_template(
            &bitcoind,
            network,
            chain,
            light_log.as_mut(),
            &result_tx,
            &mut contact,
            &mut announced,
        )
        .await?;
        let now = Instant::now();
        match fetched {
            Fetched::Current => {
                let outage_ended = outage.received();
                let wait_ended = behind.received();
                if woken || outage_ended || wait_ended {
                    interval.reset();
                }
            }
            Fetched::Behind => {
                outage.received();
                let delay = behind.failed(now, poll_duration).unwrap_or_else(|| {
                    announced.give_up();
                    behind.rest_of_poll(now, poll_duration)
                });
                interval.reset_after(delay);
            }
            Fetched::Nothing => {
                if let Some(delay) = outage.failed(now, poll_duration) {
                    interval.reset_after(delay);
                } else if woken {
                    interval.reset();
                }
            }
        }
    }
}

#[cfg(test)]
mod gbt_load_tests {
    use super::*;
    use crate::test_utils::bch_template_transaction;
    use bitcoin::hex::FromHex;
    use bitcoindrpc::test_utils::{mock_method, setup_mock_bitcoin_rpc};
    use wiremock::matchers::{body_partial_json, method};
    use wiremock::{Mock, ResponseTemplate};

    /// BCHN 29.2.0's regtest `getblocktemplatelight` for a mempool of three
    /// transactions, whose IDs its `getblocktemplate` listed as 05c5afd4...,
    /// e3ae391a... and edb88f2c... .
    const BCHN_LIGHT_TEMPLATE: &str = r#"{
        "capabilities": ["proposal"],
        "version": 536870912,
        "previousblockhash": "21806fe2b8639db291436084f7663fccb43eb9bfcfb4adb3fa3c74495b17a2b3",
        "job_id": "ec631dfd0a785808f1341c9c6596d8bd25c3e13a",
        "merkle": [
            "05c5afd435dd1721f47af7256f88de898f20fdc0c2291c354cb1fef66a6e0be4",
            "3a08f3692fe21e4e24a4cdbea262370850ae531ac130c8373ca43f7b79e453a5"
        ],
        "coinbaseaux": {"flags": ""},
        "coinbasevalue": 5000000657,
        "longpollid": "21806fe2b8639db291436084f7663fccb43eb9bfcfb4adb3fa3c74495b17a2b3727",
        "target": "7fffff0000000000000000000000000000000000000000000000000000000000",
        "mintime": 1793475699,
        "mutable": ["time", "job_id", "merkle", "prevblock"],
        "noncerange": "00000000ffffffff",
        "sigoplimit": 226950,
        "sizelimit": 32000000,
        "curtime": 1793476401,
        "bits": "207fffff",
        "height": 122
    }"#;

    /// A light template with the fields that Knuth 1.11.0's
    /// `getblocktemplatelight` sends (no `coinbaseaux`, `longpollid` or
    /// `sigoplimit`; `sigchecklimit` instead), with regtest values.
    const KNUTH_SHAPED_LIGHT_TEMPLATE: &str = r#"{
        "version": 536870912,
        "previousblockhash": "21806fe2b8639db291436084f7663fccb43eb9bfcfb4adb3fa3c74495b17a2b3",
        "height": 122,
        "ticks": 73200,
        "target_time": 600,
        "coinbasevalue": 5000000000,
        "target": "7fffff0000000000000000000000000000000000000000000000000000000000",
        "bits": "207fffff",
        "mintime": 1793475699,
        "curtime": 1793476401,
        "sizelimit": 32000000,
        "sigchecklimit": 226950,
        "noncerange": "00000000ffffffff",
        "mutable": ["time", "transactions", "prevblock"],
        "job_id": "136546dc0ebd4818c47a09b3a92e8495c97b97d987a64db6e9940577e9a36416",
        "merkle": [
            "05c5afd435dd1721f47af7256f88de898f20fdc0c2291c354cb1fef66a6e0be4",
            "3a08f3692fe21e4e24a4cdbea262370850ae531ac130c8373ca43f7b79e453a5"
        ]
    }"#;

    /// The same without `merkle`, as Knuth sent it before its 1.6.0.
    fn light_template_without_merkle() -> String {
        let mut json: serde_json::Value =
            serde_json::from_str(KNUTH_SHAPED_LIGHT_TEMPLATE).unwrap();
        json.as_object_mut().unwrap().remove("merkle").unwrap();
        json.to_string()
    }

    /// The node's `merkle` reads as the branch the full path computes from
    /// the same transactions' IDs, in the same order and byte order.
    #[test]
    fn bchn_light_template_branch_matches_the_full_template_branch() {
        let (template, job_id, merkle_branch) =
            parse_bch_light_block_template(BCHN_LIGHT_TEMPLATE).unwrap();
        let txids: Vec<sha256d::Hash> = vec![
            "05c5afd435dd1721f47af7256f88de898f20fdc0c2291c354cb1fef66a6e0be4"
                .parse()
                .unwrap(),
            "e3ae391ab48ac099d13ee81eb0c7f84d206e7d4e8c4ab36b00d58bb731e06bc4"
                .parse()
                .unwrap(),
            "edb88f2cd502c5ed4d432f3d4383c674d17bcf9847eb1cd063ed93038257348f"
                .parse()
                .unwrap(),
        ];
        let expected: Vec<TxMerkleNode> = compute_merkle_branches(txids)
            .into_iter()
            .map(TxMerkleNode::from_raw_hash)
            .collect();
        assert_eq!(merkle_branch, expected);
        assert_eq!(job_id, "ec631dfd0a785808f1341c9c6596d8bd25c3e13a");
        assert!(template.transactions.is_empty());
        assert_eq!(template.height, 122);
    }

    #[tokio::test]
    async fn bchn_light_template_flows_through_rpc_and_validation() {
        let (server, config) = setup_mock_bitcoin_rpc().await;
        mock_method(
            &server,
            "getblocktemplatelight",
            serde_json::json!([{"capabilities": ["coinbasevalue", "coinbase/append", "workid"]}]),
            BCHN_LIGHT_TEMPLATE.to_string(),
        )
        .await;
        mock_method(
            &server,
            "getmininginfo",
            serde_json::json!([]),
            r#"{"blocks": 121, "miningblocksizelimit": 16000000, "chain": "regtest"}"#.into(),
        )
        .await;
        let client =
            BitcoindRpcClient::new(&config.url, &config.username, &config.password).unwrap();
        let template = get_bch_light_block_template(&client).await.unwrap();
        let light = template.light.as_ref().unwrap();
        assert_eq!(light.job_id, "ec631dfd0a785808f1341c9c6596d8bd25c3e13a");
        assert_eq!(light.mining_block_size_limit, 16_000_000);
        let branches = build_merkle_branches_for_template(&template).unwrap();
        assert_eq!(branches.len(), 2);
        assert_eq!(
            branches[0].to_string(),
            "05c5afd435dd1721f47af7256f88de898f20fdc0c2291c354cb1fef66a6e0be4"
        );
    }

    #[test]
    fn a_light_template_without_coinbaseaux_longpollid_or_sigoplimit_parses() {
        let (template, _, merkle_branch) =
            parse_bch_light_block_template(KNUTH_SHAPED_LIGHT_TEMPLATE).unwrap();
        assert_eq!(merkle_branch.len(), 2);
        assert_eq!(template.sigoplimit, 226_950);
        assert!(template.coinbaseaux.is_empty());
        template.validate_bch().unwrap();
    }

    #[tokio::test]
    async fn a_light_template_without_merkle_takes_the_full_template() {
        let (server, config) = setup_mock_bitcoin_rpc().await;
        mock_method(
            &server,
            "getblocktemplatelight",
            serde_json::json!([{"capabilities": ["coinbasevalue", "coinbase/append", "workid"]}]),
            light_template_without_merkle(),
        )
        .await;
        mock_method(
            &server,
            "getblocktemplate",
            serde_json::json!([{"capabilities": ["coinbasevalue", "coinbase/append", "workid"]}]),
            include_str!("../../../../bitcoindrpc/test_data/bchn-regtest-template.json").into(),
        )
        .await;
        let client =
            BitcoindRpcClient::new(&config.url, &config.username, &config.password).unwrap();
        let mut log = LightTemplateLog::default();
        let template = get_bch_light_or_full_template(&client, &mut log)
            .await
            .unwrap()
            .unwrap();
        assert!(template.light.is_none());
        assert_eq!(template.height, 102);
        assert_eq!(log.warned, vec![LightFallback::LightTemplateUnusable]);
    }

    #[tokio::test]
    async fn a_node_without_getblocktemplatelight_gives_the_full_template() {
        let (server, config) = setup_mock_bitcoin_rpc().await;
        Mock::given(method("POST"))
            .and(body_partial_json(
                serde_json::json!({ "method": "getblocktemplatelight" }),
            ))
            .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({
                "result": null,
                "error": { "code": -32601, "message": "Method not found" },
                "id": 0
            })))
            .mount(&server)
            .await;
        mock_method(
            &server,
            "getblocktemplate",
            serde_json::json!([{"capabilities": ["coinbasevalue", "coinbase/append", "workid"]}]),
            include_str!("../../../../bitcoindrpc/test_data/bchn-regtest-template.json").into(),
        )
        .await;
        let client =
            BitcoindRpcClient::new(&config.url, &config.username, &config.password).unwrap();
        let mut log = LightTemplateLog::default();
        let template = get_bch_light_or_full_template(&client, &mut log)
            .await
            .unwrap()
            .unwrap();
        assert!(template.light.is_none());
        assert_eq!(log.warned, vec![LightFallback::NoLightTemplateRpc]);
    }

    /// Knuth 1.11.0: a whole light template, but no `miningblocksizelimit`.
    #[tokio::test]
    async fn a_node_without_a_mining_size_limit_gives_the_full_template() {
        let (server, config) = setup_mock_bitcoin_rpc().await;
        mock_method(
            &server,
            "getblocktemplatelight",
            serde_json::json!([{"capabilities": ["coinbasevalue", "coinbase/append", "workid"]}]),
            KNUTH_SHAPED_LIGHT_TEMPLATE.to_string(),
        )
        .await;
        mock_method(
            &server,
            "getmininginfo",
            serde_json::json!([]),
            r#"{"blocks": 121, "difficulty": 0, "ticks": 72600, "target_time": 600,
                "next_target_time": 600, "pooledtx": 2, "chain": "regtest",
                "transitioninprogress": false, "caughtup": true, "fresh": true,
                "warnings": ""}"#
                .into(),
        )
        .await;
        mock_method(
            &server,
            "getblocktemplate",
            serde_json::json!([{"capabilities": ["coinbasevalue", "coinbase/append", "workid"]}]),
            include_str!("../../../../bitcoindrpc/test_data/bchn-regtest-template.json").into(),
        )
        .await;
        let client =
            BitcoindRpcClient::new(&config.url, &config.username, &config.password).unwrap();
        let mut log = LightTemplateLog::default();
        let template = get_bch_light_or_full_template(&client, &mut log)
            .await
            .unwrap()
            .unwrap();
        assert!(template.light.is_none());
        assert_eq!(log.warned, vec![LightFallback::NoMiningSizeLimit]);
    }

    /// Knuth before its 1.6.0: a light template without `merkle` and no
    /// `getblocktemplate`. No template, reported once, not an error each poll.
    #[tokio::test]
    async fn a_node_with_neither_usable_template_gives_none() {
        let (server, config) = setup_mock_bitcoin_rpc().await;
        mock_method(
            &server,
            "getblocktemplatelight",
            serde_json::json!([{"capabilities": ["coinbasevalue", "coinbase/append", "workid"]}]),
            light_template_without_merkle(),
        )
        .await;
        Mock::given(method("POST"))
            .and(body_partial_json(
                serde_json::json!({ "method": "getblocktemplate" }),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": null,
                "error": { "code": -32601, "message": "Method not found" },
                "id": 0
            })))
            .mount(&server)
            .await;
        let client =
            BitcoindRpcClient::new(&config.url, &config.username, &config.password).unwrap();
        let mut log = LightTemplateLog::default();
        let fetched = get_bch_light_or_full_template(&client, &mut log)
            .await
            .unwrap();
        assert!(fetched.is_none());
        assert!(log.reported_no_template);
    }

    #[tokio::test]
    async fn bch_template_flows_through_rpc_and_validation() {
        let (server, config) = setup_mock_bitcoin_rpc().await;
        mock_method(
            &server,
            "getblocktemplate",
            serde_json::json!([{"capabilities": ["coinbasevalue", "coinbase/append", "workid"]}]),
            include_str!("../../../../bitcoindrpc/test_data/bchn-regtest-template.json").into(),
        )
        .await;
        let client =
            BitcoindRpcClient::new(&config.url, &config.username, &config.password).unwrap();
        let template = get_bch_block_template(&client).await.unwrap();
        assert_eq!(template.height, 102);
        assert!(
            build_merkle_branches_for_template(&template)
                .unwrap()
                .is_empty()
        );
    }

    /// A chipnet template from BCHN 29.2.0 with 65 transactions. BCHN lists
    /// no `depends` for its transactions; requiring the field made every
    /// chipnet template with a transaction fail to parse.
    #[tokio::test]
    async fn bch_chipnet_template_with_transactions_flows_through_rpc_and_validation() {
        let (server, config) = setup_mock_bitcoin_rpc().await;
        mock_method(
            &server,
            "getblocktemplate",
            serde_json::json!([{"capabilities": ["coinbasevalue", "coinbase/append", "workid"]}]),
            include_str!("../../../../bitcoindrpc/test_data/bchn-chipnet-template.json").into(),
        )
        .await;
        let client =
            BitcoindRpcClient::new(&config.url, &config.username, &config.password).unwrap();
        let template = get_bch_block_template(&client).await.unwrap();
        assert_eq!(template.height, 327_985);
        assert_eq!(template.transactions.len(), 65);
        assert!(template.transactions[0].depends.is_empty());
        assert!(
            !build_merkle_branches_for_template(&template)
                .unwrap()
                .is_empty()
        );
    }

    /// A full template with the fields that Knuth's `getblocktemplate` sent
    /// before its 1.8.0 (k-nuth/kth 5b230a17, `render_block_template`): no
    /// `longpollid`, since it served no long polling then, with regtest values.
    const KNUTH_SHAPED_FULL_TEMPLATE: &str = r#"{
        "capabilities": [],
        "version": 536870912,
        "previousblockhash": "21806fe2b8639db291436084f7663fccb43eb9bfcfb4adb3fa3c74495b17a2b3",
        "transactions": [],
        "coinbaseaux": {"flags": ""},
        "coinbasevalue": 5000000000,
        "target": "7fffff0000000000000000000000000000000000000000000000000000000000",
        "mintime": 1793475699,
        "mutable": ["time", "transactions", "prevblock"],
        "noncerange": "00000000ffffffff",
        "sigoplimit": 226950,
        "sizelimit": 32000000,
        "curtime": 1793476401,
        "bits": "207fffff",
        "height": 122
    }"#;

    /// A node without long polling sends no `longpollid`. Requiring it made
    /// every template of that Knuth fail to parse, so miners got no work.
    #[tokio::test]
    async fn a_full_template_without_longpollid_flows_through_rpc_and_validation() {
        let (server, config) = setup_mock_bitcoin_rpc().await;
        mock_method(
            &server,
            "getblocktemplate",
            serde_json::json!([{"capabilities": ["coinbasevalue", "coinbase/append", "workid"]}]),
            KNUTH_SHAPED_FULL_TEMPLATE.to_string(),
        )
        .await;
        let client =
            BitcoindRpcClient::new(&config.url, &config.username, &config.password).unwrap();
        let template = get_bch_block_template(&client).await.unwrap();
        assert_eq!(template.height, 122);
        assert!(template.longpollid.is_empty());
    }

    /// The same for a template with transactions: BCHN's chipnet template
    /// with its `longpollid` taken out.
    #[test]
    fn a_template_with_transactions_and_no_longpollid_parses() {
        let mut json: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../bitcoindrpc/test_data/bchn-chipnet-template.json"
        ))
        .unwrap();
        json.as_object_mut().unwrap().remove("longpollid").unwrap();
        let template = parse_bch_block_template(&json.to_string()).unwrap();
        assert_eq!(template.transactions.len(), 65);
        assert!(template.longpollid.is_empty());
    }

    #[test]
    fn malformed_transaction_id_returns_an_error() {
        let mut template: BlockTemplate =
            serde_json::from_str(GBT_NO_TRANSACTIONS_FIXTURE).unwrap();
        let mut transaction = bch_template_transaction(1);
        transaction.txid = "invalid".into();
        template.transactions.push(transaction);
        assert!(build_merkle_branches_for_template(&template).is_err());
    }

    #[tokio::test]
    async fn test_get_block_template() {
        let template = GBT_NO_TRANSACTIONS_FIXTURE;

        let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        let params = serde_json::json!([{
            "capabilities": ["coinbasetxn", "coinbase/append", "workid"],
            "rules": ["segwit", "signet", "consensuscleanup"],
        }]);
        mock_method(
            &mock_server,
            "getblocktemplate",
            params,
            template.to_string(),
        )
        .await;

        let bitcoind = BitcoindRpcClient::new(
            &bitcoinrpc_config.url,
            &bitcoinrpc_config.username,
            &bitcoinrpc_config.password,
        )
        .unwrap();
        let result = get_block_template(&bitcoind, bitcoin::Network::Signet).await;

        assert!(result.is_ok());
        let template = result.unwrap();
        assert_eq!(template.version, 536870912);
        assert_eq!(template.rules.len(), 4);
        assert_eq!(template.rules[1], "!segwit");
        assert_eq!(
            template.previousblockhash,
            "000000006648c58af2ea07d976804c4cbd40377e566af5694f14ecac2b0065c1"
        );
        assert_eq!(
            template.default_witness_commitment,
            Some(
                "6a24aa21a9ede2f61c3f71d1defd3fa999dfa36953755c690689799962b48bebd836974e8cf9"
                    .to_string()
            )
        )
    }

    // The test data comes from tests/test_data/gbt/regtest/ckpool/one-txn dir
    #[test_log::test]
    fn test_compute_merkle_branches_single_txid() {
        // Only one txid, branch should be just that txid
        let txid: sha256d::Hash =
            "2305d23e3d6a9f55189723e0dfc653908455a9162b263a0b7b584711cff8cdfe"
                .parse()
                .unwrap();
        let branches = compute_merkle_branches(vec![txid]);
        assert_eq!(branches, vec![txid]);
    }

    // The test data comes from tests/test_data/gbt/regtest/ckpool/two-txns dir
    #[test]
    fn test_compute_merkle_branches_two_txids() {
        let txid1: sha256d::Hash =
            "9a1644beab4dfaccc9bb3cbd5008b0581dd314102fcd79b69a2c724a8010d706"
                .parse()
                .unwrap();
        let txid2: sha256d::Hash =
            "3bca24fa1c1bc8cfcf77dfd974bb5c80ea865caa828c2e43f86cea862d5d6e40"
                .parse()
                .unwrap();

        let expected_hash = sha256d::Hash::hash(&[txid2, txid2].concat());
        let branches = compute_merkle_branches(vec![txid1, txid2]);
        assert_eq!(branches.len(), 2);
        assert_eq!(branches[0], txid1);
        assert_eq!(branches[1], expected_hash);

        // The expected merkle branches from ckpool's notify messages
        let v1 = Vec::from_hex("06d710804a722c9ab679cd2f1014d31d58b00850bd3cbbc9ccfa4dabbe44169a")
            .unwrap();
        let v2 = Vec::from_hex("dfa3f22130ce2941d79b5f6c35d15f15688910e49b4d7e460f07cb44c925ca49")
            .unwrap();
        let expected: Vec<sha256d::Hash> = vec![
            sha256d::Hash::from_slice(&v1).unwrap(),
            sha256d::Hash::from_slice(&v2).unwrap(),
        ];
        assert_eq!(branches, expected);
    }

    // The test data comes from tests/test_data/gbt/regtest/ckpool/three-txns dir
    #[test]
    fn test_compute_merkle_branches_three_txids() {
        let txid1: sha256d::Hash =
            "4193df037a4d8ffb9815f2fdae19abab69821f06625004a1e84d8df73cc0c044"
                .parse()
                .unwrap();
        let txid2: sha256d::Hash =
            "082af095391dbb4d8918765f41524e010ee3838adf3b3b13f280a6c83cad7776"
                .parse()
                .unwrap();
        let txid3: sha256d::Hash =
            "58dd52c691e92e6e9da0be3146dfdc87c2c7c1ab6e64476f26427c6d771de6a5"
                .parse()
                .unwrap();

        let h23 = sha256d::Hash::hash(&[txid2, txid3].concat());
        let branches = compute_merkle_branches(vec![txid1, txid2, txid3]);

        assert_eq!(branches[0], txid1);
        assert_eq!(branches[1], h23);
        assert_eq!(branches.len(), 2);

        // The expected merkle branches from ckpool's notify messages
        let v1 = Vec::from_hex("44c0c03cf78d4de8a1045062061f8269abab19aefdf21598fb8f4d7a03df9341")
            .unwrap();
        let v2 = Vec::from_hex("0dce56f68943df6531358e75bcad1e49e2456413cfd03244beaabc8cc9b69ee3")
            .unwrap();
        let expected: Vec<sha256d::Hash> = vec![
            sha256d::Hash::from_slice(&v1).unwrap(),
            sha256d::Hash::from_slice(&v2).unwrap(),
        ];
        assert_eq!(branches, expected);
    }

    // The test data comes from tests/test_data/gbt/regtest/ckpool/three-txns dir
    #[test]
    fn test_compute_merkle_branches_four_txids() {
        let txid1: sha256d::Hash =
            "19d9fe2c24a7b88b4d0455c9f42ce16eec881a9fc2cf1194a554129f8e297c27"
                .parse()
                .unwrap();
        let txid2: sha256d::Hash =
            "c3e8a4a3405cafc0ac48a1c602cf6962c74f180dccbd7a423a9216497dcb474e"
                .parse()
                .unwrap();
        let txid3: sha256d::Hash =
            "1b991d93da9c481637d7285ec378d4b1fd6b1ccb06fed594951f3705b3869ddb"
                .parse()
                .unwrap();
        let txid4: sha256d::Hash =
            "13a0ba57fdd05ce8b89950f792d8849ee636831a77d9f1eb1fda38e68991a2f0"
                .parse()
                .unwrap();

        let h23 = sha256d::Hash::hash(&[txid2, txid3].concat());
        let h44 = sha256d::Hash::hash(&[txid4, txid4].concat());
        let h4444 = sha256d::Hash::hash(&[h44, h44].concat());

        let branches = compute_merkle_branches(vec![txid1, txid2, txid3, txid4]);
        assert_eq!(branches[0], txid1);
        assert_eq!(branches[1], h23);
        assert_eq!(branches[2], h4444);
        assert_eq!(branches.len(), 3);

        // The expected merkle branches from ckpool's notify messages
        let v1 = Vec::from_hex("277c298e9f1254a59411cfc29f1a88ec6ee12cf4c955044d8bb8a7242cfed919")
            .unwrap();
        let v2 = Vec::from_hex("20838512651774fd1482b92f7d55e14103e773b92721873a29bb06846f297683")
            .unwrap();
        let v3 = Vec::from_hex("50c833466187becdc8e2f069352e7be34da07d653793093861c913eef295285c")
            .unwrap();
        let expected: Vec<sha256d::Hash> = vec![
            sha256d::Hash::from_slice(&v1).unwrap(),
            sha256d::Hash::from_slice(&v2).unwrap(),
            sha256d::Hash::from_slice(&v3).unwrap(),
        ];
        assert_eq!(branches, expected);
    }

    #[test]
    fn test_merkle_branches_round_trip_with_four_txns() {
        let data = include_str!(
            "../../../../p2poolv2_tests/test_data/gbt/regtest/ckpool/four-txns/gbt.json"
        );
        let template: BlockTemplate = serde_json::from_str(data).expect("Invalid JSON");

        let coinbase_txid: bitcoin::Txid =
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                .parse()
                .unwrap();

        let branches = build_merkle_branches_for_template(&template).unwrap();
        assert_eq!(branches.len(), 3);

        let branch_nodes: Vec<bitcoin::TxMerkleNode> = branches
            .iter()
            .map(|hash| bitcoin::TxMerkleNode::from_raw_hash(*hash))
            .collect();

        let root_from_branches = compute_merkle_root_from_branches(coinbase_txid, &branch_nodes);

        // Compute expected root by building the full tree with all txids
        let mut all_txids: Vec<bitcoin::Txid> = vec![coinbase_txid];
        all_txids.extend(
            template
                .transactions
                .iter()
                .map(|tx| tx.txid.parse::<bitcoin::Txid>().unwrap()),
        );
        let expected_root: bitcoin::TxMerkleNode =
            bitcoin::merkle_tree::calculate_root(all_txids.into_iter())
                .unwrap()
                .into();

        assert_eq!(root_from_branches, expected_root);
    }
}

#[cfg(test)]
mod gbt_server_tests {
    use super::*;
    use bitcoindrpc::test_utils::{mock_method, setup_mock_bitcoin_rpc};
    use tokio::sync::mpsc;
    use wiremock::matchers::{body_partial_json, method, path};
    use wiremock::{Mock, ResponseTemplate};

    /// Failed fetches within a minute of the last template keep the work;
    /// the first failure a minute after it withdraws the work, once.
    #[test]
    fn work_is_withdrawn_once_a_minute_after_the_last_template() {
        let start = Instant::now();
        let mut contact = TemplateContact::new(start);

        assert!(!contact.failed(start + Duration::from_secs(10)));
        assert!(!contact.failed(start + LOST_CONTACT_AFTER - Duration::from_millis(1)));
        assert!(contact.failed(start + LOST_CONTACT_AFTER));
        assert!(!contact.failed(start + LOST_CONTACT_AFTER + Duration::from_secs(10)));
        assert!(!contact.failed(start + Duration::from_secs(3_600)));
    }

    /// A template ends a withdrawal, reported once, and restarts the minute.
    #[test]
    fn a_template_ends_the_withdrawal_and_restarts_the_minute() {
        let start = Instant::now();
        let mut contact = TemplateContact::new(start);
        assert!(contact.failed(start + LOST_CONTACT_AFTER));

        let back = start + Duration::from_secs(600);
        assert!(contact.received(back));
        assert!(!contact.received(back + Duration::from_secs(10)));
        assert!(!contact.failed(back + Duration::from_secs(30)));
        assert!(contact.failed(back + Duration::from_secs(10) + LOST_CONTACT_AFTER));
    }

    /// A template within the minute keeps work without a withdrawal to end.
    #[test]
    fn a_template_within_the_minute_reports_no_withdrawal() {
        let start = Instant::now();
        let mut contact = TemplateContact::new(start);
        assert!(!contact.failed(start + Duration::from_secs(50)));

        assert!(!contact.received(start + Duration::from_secs(55)));
        assert!(!contact.failed(start + Duration::from_secs(70)));
    }

    #[tokio::test]
    async fn test_start_gbt_trigger_from_timeout() {
        // Mock bitcoind RPC
        let template = GBT_NO_TRANSACTIONS_FIXTURE;

        let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        let params = serde_json::json!([{
            "capabilities": ["coinbasetxn", "coinbase/append", "workid"],
            "rules": ["segwit", "signet", "consensuscleanup"],
        }]);
        mock_method(
            &mock_server,
            "getblocktemplate",
            params,
            template.to_string(),
        )
        .await;
        mock_method(
            &mock_server,
            "getdifficulty",
            serde_json::json!([]),
            "1".into(),
        )
        .await;

        let (_zmq_trigger_tx, zmq_trigger_rx) = mpsc::channel(1);

        // Setup channel for receiving templates
        let (template_tx, mut template_rx) = mpsc::channel(10);

        // Start GBT server
        let _handle = tokio::spawn(start_gbt(
            bitcoinrpc_config,
            template_tx,
            1,
            bitcoin::Network::Signet,
            Chain::Bitcoin,
            false,
            zmq_trigger_rx,
        ));

        // We should receive a template after a second, but we wait for 2 seconds to ensure it is received
        let timeout =
            tokio::time::timeout(std::time::Duration::from_secs(2), template_rx.recv()).await;

        assert!(timeout.is_ok());
        let cmd = timeout.unwrap().unwrap();
        let NotifyCmd::SendToAll { template } = cmd else {
            panic!("Expected SendToAll");
        };
        assert_eq!(template.height, 108);
    }

    #[tokio::test]
    async fn test_start_gbt_trigger_from_zmq_event() {
        // Mock bitcoind RPC
        let template = GBT_NO_TRANSACTIONS_FIXTURE;

        let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        let params = serde_json::json!([{
            "capabilities": ["coinbasetxn", "coinbase/append", "workid"],
            "rules": ["segwit", "signet", "consensuscleanup"],
        }]);
        mock_method(
            &mock_server,
            "getblocktemplate",
            params,
            template.to_string(),
        )
        .await;
        mock_method(
            &mock_server,
            "getdifficulty",
            serde_json::json!([]),
            "1".into(),
        )
        .await;

        let (zmq_trigger_tx, zmq_trigger_rx) = mpsc::channel(1);

        // Setup channel for receiving templates
        let (template_tx, mut template_rx) = mpsc::channel(10);

        // Start GBT server
        let _handle = tokio::spawn(start_gbt(
            bitcoinrpc_config,
            template_tx,
            60,
            bitcoin::Network::Signet,
            Chain::Bitcoin,
            false,
            zmq_trigger_rx,
        ));

        // send message from ZMQ server
        zmq_trigger_tx.send(()).await.unwrap();

        // We should receive a template
        let timeout =
            tokio::time::timeout(std::time::Duration::from_secs(1), template_rx.recv()).await;

        assert!(timeout.is_ok());
        let cmd = timeout.unwrap().unwrap();
        let NotifyCmd::SendToAll { template } = cmd else {
            panic!("Expected SendToAll");
        };
        assert_eq!(template.height, 108);
    }

    #[tokio::test]
    async fn bitcoin_cash_startup_forwards_a_validated_template() {
        let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        mock_method(
            &mock_server,
            "getblocktemplate",
            serde_json::json!([{
                "capabilities": ["coinbasevalue", "coinbase/append", "workid"],
            }]),
            include_str!("../../../../bitcoindrpc/test_data/bchn-regtest-template.json")
                .to_string(),
        )
        .await;
        mock_method(
            &mock_server,
            "getdifficulty",
            serde_json::json!([]),
            "1".into(),
        )
        .await;

        let (_zmq_trigger_tx, zmq_trigger_rx) = mpsc::channel(1);
        let (template_tx, mut template_rx) = mpsc::channel(10);
        let _handle = tokio::spawn(start_gbt(
            bitcoinrpc_config,
            template_tx,
            60,
            bitcoin::Network::Regtest,
            Chain::BitcoinCash,
            false,
            zmq_trigger_rx,
        ));

        let timeout =
            tokio::time::timeout(std::time::Duration::from_secs(2), template_rx.recv()).await;
        assert!(timeout.is_ok());
        let cmd = timeout.unwrap().unwrap();
        let NotifyCmd::SendToAll { template } = cmd else {
            panic!("Expected SendToAll");
        };
        assert_eq!(template.height, 102);
        assert!(template.default_witness_commitment.is_none());
    }

    #[tokio::test]
    async fn bitcoin_cash_startup_drops_a_template_with_bitcoin_rules() {
        let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        mock_method(
            &mock_server,
            "getblocktemplate",
            serde_json::json!([{
                "capabilities": ["coinbasevalue", "coinbase/append", "workid"],
            }]),
            GBT_NO_TRANSACTIONS_FIXTURE.to_string(),
        )
        .await;
        mock_method(
            &mock_server,
            "getdifficulty",
            serde_json::json!([]),
            "1".into(),
        )
        .await;

        let (_zmq_trigger_tx, zmq_trigger_rx) = mpsc::channel(1);
        let (template_tx, mut template_rx) = mpsc::channel(10);
        let _handle = tokio::spawn(start_gbt(
            bitcoinrpc_config,
            template_tx,
            60,
            bitcoin::Network::Signet,
            Chain::BitcoinCash,
            false,
            zmq_trigger_rx,
        ));

        let received =
            tokio::time::timeout(std::time::Duration::from_secs(1), template_rx.recv()).await;
        assert!(
            received.is_err(),
            "a Bitcoin template must not be forwarded on the Bitcoin Cash path"
        );
    }

    /// A template that requires a rule P2Poolv2 does not implement stops the
    /// fetcher with an error, which the node turns into a shutdown, instead of
    /// leaving miners on the last template that passed the check.
    #[tokio::test]
    async fn test_start_gbt_returns_error_on_unsupported_required_rule() {
        //* bitcoind serves the signet fixture with a required rule we do not know
        let mut template: serde_json::Value =
            serde_json::from_str(GBT_NO_TRANSACTIONS_FIXTURE).unwrap();
        template["rules"] =
            serde_json::json!(["csv", "!segwit", "!signet", "taproot", "!futurerule"]);

        let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        let params = serde_json::json!([{
            "capabilities": ["coinbasetxn", "coinbase/append", "workid"],
            "rules": ["segwit", "signet", "consensuscleanup"],
        }]);
        mock_method(
            &mock_server,
            "getblocktemplate",
            params,
            template.to_string(),
        )
        .await;
        mock_method(
            &mock_server,
            "getdifficulty",
            serde_json::json!([]),
            "1".into(),
        )
        .await;

        let (_zmq_trigger_tx, zmq_trigger_rx) = mpsc::channel(1);
        let (template_tx, mut template_rx) = mpsc::channel(10);

        //* The first poll tick fires at once, so start_gbt returns on the first template
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            start_gbt(
                bitcoinrpc_config,
                template_tx,
                1,
                bitcoin::Network::Signet,
                Chain::Bitcoin,
                false,
                zmq_trigger_rx,
            ),
        )
        .await
        .expect("start_gbt should return instead of running on");

        let error = result.unwrap_err();
        assert_eq!(
            error.to_string(),
            "Block template requires unsupported rules: futurerule"
        );

        //* The rejected template never reached the notifier
        assert!(template_rx.try_recv().is_err());
    }

    /// Bitcoin Core refuses getblocktemplate, rather than serving a template,
    /// when an active deployment requires a rule we did not declare. That
    /// refusal stops the fetcher with an error, like an unsupported rule in a
    /// served template, instead of being treated as a passing failure.
    #[tokio::test]
    async fn test_start_gbt_returns_error_when_bitcoind_refuses_unsupported_rule() {
        //* bitcoind answers getblocktemplate the way Core's JSON-RPC 1.0 handler does
        let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        Mock::given(method("POST"))
            .and(path("/"))
            .and(body_partial_json(
                serde_json::json!({"method": "getblocktemplate"}),
            ))
            .respond_with(ResponseTemplate::new(500).set_body_json(serde_json::json!({
                "result": null,
                "error": {
                    "code": -8,
                    "message": "Support for 'futurerule' rule requires explicit client support"
                },
                "id": 0
            })))
            .mount(&mock_server)
            .await;
        mock_method(
            &mock_server,
            "getdifficulty",
            serde_json::json!([]),
            "1".into(),
        )
        .await;

        let (_zmq_trigger_tx, zmq_trigger_rx) = mpsc::channel(1);
        let (template_tx, mut template_rx) = mpsc::channel(10);

        //* The first poll tick fires at once, so start_gbt returns on the first refusal
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            start_gbt(
                bitcoinrpc_config,
                template_tx,
                1,
                bitcoin::Network::Signet,
                Chain::Bitcoin,
                false,
                zmq_trigger_rx,
            ),
        )
        .await
        .expect("start_gbt should return instead of running on");

        let error = result.unwrap_err();
        assert_eq!(
            error.to_string(),
            "bitcoind rejected getblocktemplate request: RPC error -8: Support for 'futurerule' rule requires explicit client support"
        );

        //* No template reached the notifier
        assert!(template_rx.try_recv().is_err());
    }

    /// A Bitcoin Cash node without getblocktemplatelight (such as BCHD,
    /// answering -32601 Method not found) falls back to getblocktemplate and
    /// keeps the GBT task alive rather than exiting.
    #[tokio::test]
    async fn bitcoin_cash_light_fallback_does_not_stop_gbt() {
        let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        Mock::given(method("POST"))
            .and(path("/"))
            .and(body_partial_json(
                serde_json::json!({"method": "getblocktemplatelight"}),
            ))
            .respond_with(ResponseTemplate::new(500).set_body_json(serde_json::json!({
                "result": null,
                "error": {"code": -32601, "message": "Method not found"},
                "id": 0
            })))
            .mount(&mock_server)
            .await;
        mock_method(
            &mock_server,
            "getblocktemplate",
            serde_json::json!([{
                "capabilities": ["coinbasevalue", "coinbase/append", "workid"],
            }]),
            include_str!("../../../../bitcoindrpc/test_data/bchn-regtest-template.json")
                .to_string(),
        )
        .await;
        mock_method(
            &mock_server,
            "getdifficulty",
            serde_json::json!([]),
            "1".into(),
        )
        .await;

        let (zmq_trigger_tx, zmq_trigger_rx) = mpsc::channel(1);
        let (template_tx, mut template_rx) = mpsc::channel(10);
        let handle = tokio::spawn(start_gbt(
            bitcoinrpc_config,
            template_tx,
            60,
            bitcoin::Network::Regtest,
            Chain::BitcoinCash,
            true,
            zmq_trigger_rx,
        ));

        let cmd = tokio::time::timeout(std::time::Duration::from_secs(2), template_rx.recv())
            .await
            .expect("fallback template must arrive")
            .expect("channel open");
        assert!(matches!(cmd, NotifyCmd::SendToAll { .. }));

        drop(zmq_trigger_tx);
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(2), handle)
                .await
                .expect("start_gbt closes cleanly with ZMQ channel")
                .unwrap()
                .is_ok()
        );
    }

    /// When a new-block trigger arrives while the node briefly refuses
    /// `getblocktemplate` (for example Knuth returning `-32603` while its
    /// connected chain catches up with headers), `start_gbt` must retry
    /// quickly and deliver the new template within two seconds instead of
    /// waiting for the full 10-second poll interval.
    #[tokio::test]
    async fn start_gbt_retries_quickly_after_a_refused_template() {
        let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        let first_template =
            include_str!("../../../../bitcoindrpc/test_data/bchn-regtest-template.json");
        let mut next_json: serde_json::Value = serde_json::from_str(first_template).unwrap();
        next_json["height"] = serde_json::json!(103);
        let next_template = next_json.to_string();
        let params = serde_json::json!([{
            "capabilities": ["coinbasevalue", "coinbase/append", "workid"],
        }]);
        mock_method(
            &mock_server,
            "getblocktemplate",
            params.clone(),
            first_template.to_string(),
        )
        .await;
        mock_method(
            &mock_server,
            "getdifficulty",
            serde_json::json!([]),
            "1".into(),
        )
        .await;

        let (zmq_trigger_tx, zmq_trigger_rx) = mpsc::channel(4);
        let (template_tx, mut template_rx) = mpsc::channel(10);
        let handle = tokio::spawn(start_gbt(
            bitcoinrpc_config,
            template_tx,
            10,
            bitcoin::Network::Regtest,
            Chain::BitcoinCash,
            false,
            zmq_trigger_rx,
        ));

        let initial = tokio::time::timeout(Duration::from_secs(2), template_rx.recv())
            .await
            .expect("initial template must arrive")
            .expect("channel open");
        let NotifyCmd::SendToAll { template } = initial else {
            panic!("expected SendToAll");
        };
        assert_eq!(template.height, 102);

        // Simulate a new block where the node refuses getblocktemplate past
        // BitcoindRpcClient's 6-attempt (310 ms) burst so the first
        // fetch_and_send_template call fails, then answers the next fetch.
        mock_server.reset().await;
        Mock::given(method("POST"))
            .and(path("/"))
            .and(body_partial_json(
                serde_json::json!({"method": "getblocktemplate"}),
            ))
            .respond_with(ResponseTemplate::new(500).set_body_json(serde_json::json!({
                "result": null,
                "error": {
                    "code": -32603,
                    "message": "the connected chain has not caught up with its headers"
                },
                "id": 0
            })))
            .up_to_n_times(6)
            .with_priority(1)
            .mount(&mock_server)
            .await;
        mock_method(&mock_server, "getblocktemplate", params, next_template).await;

        zmq_trigger_tx.send(()).await.unwrap();

        let refreshed = tokio::time::timeout(Duration::from_secs(2), template_rx.recv())
            .await
            .expect("new template must arrive within two seconds after a single refusal")
            .expect("channel open");
        let NotifyCmd::SendToAll { template } = refreshed else {
            panic!("expected SendToAll");
        };
        assert_eq!(template.height, 103);

        drop(zmq_trigger_tx);
        assert!(
            tokio::time::timeout(Duration::from_secs(2), handle)
                .await
                .expect("start_gbt closes cleanly with ZMQ channel")
                .unwrap()
                .is_ok()
        );
    }

    /// A node can announce a block before its templates build on it. Its
    /// answer then still names the old parent, and `start_gbt` must ask again
    /// quickly instead of keeping every miner on that parent until the
    /// 10-second poll. The repeated old template is not sent again.
    #[tokio::test]
    async fn start_gbt_asks_again_when_a_template_is_behind_the_announced_block() {
        let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        let old_template =
            include_str!("../../../../bitcoindrpc/test_data/bchn-regtest-template.json");
        let mut next_json: serde_json::Value = serde_json::from_str(old_template).unwrap();
        next_json["height"] = serde_json::json!(103);
        next_json["previousblockhash"] = serde_json::json!("11".repeat(32));
        let params = serde_json::json!([{
            "capabilities": ["coinbasevalue", "coinbase/append", "workid"],
        }]);
        // The first poll, the answer to the announcement and one retry.
        Mock::given(method("POST"))
            .and(path("/"))
            .and(body_partial_json(
                serde_json::json!({"method": "getblocktemplate"}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": serde_json::from_str::<serde_json::Value>(old_template).unwrap(),
                "error": null,
                "id": 0
            })))
            .up_to_n_times(3)
            .with_priority(1)
            .mount(&mock_server)
            .await;
        mock_method(
            &mock_server,
            "getblocktemplate",
            params,
            next_json.to_string(),
        )
        .await;
        mock_method(
            &mock_server,
            "getdifficulty",
            serde_json::json!([]),
            "1".into(),
        )
        .await;

        let (zmq_trigger_tx, zmq_trigger_rx) = mpsc::channel(4);
        let (template_tx, mut template_rx) = mpsc::channel(10);
        let _handle = tokio::spawn(start_gbt(
            bitcoinrpc_config,
            template_tx,
            10,
            bitcoin::Network::Regtest,
            Chain::BitcoinCash,
            false,
            zmq_trigger_rx,
        ));
        let mut heights = Vec::new();
        for _ in 0..3 {
            let received = tokio::time::timeout(Duration::from_secs(3), template_rx.recv())
                .await
                .expect("a template within three seconds")
                .expect("channel open");
            let NotifyCmd::SendToAll { template } = received else {
                panic!("expected SendToAll");
            };
            heights.push(template.height);
            if heights.len() == 1 {
                zmq_trigger_tx.send(()).await.unwrap();
            }
        }
        assert_eq!(heights, [102, 102, 103]);
    }

    /// When the node stays on the old parent, as after a second announcement
    /// of the same block, the fast retries end and the next regular poll sends
    /// its template again. It comes when it is due, one interval after the
    /// announcement, and not one interval after the last retry.
    #[tokio::test]
    async fn start_gbt_polls_on_time_after_the_fast_retries() {
        let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        mock_method(
            &mock_server,
            "getblocktemplate",
            serde_json::json!([{
                "capabilities": ["coinbasevalue", "coinbase/append", "workid"],
            }]),
            include_str!("../../../../bitcoindrpc/test_data/bchn-regtest-template.json").into(),
        )
        .await;
        mock_method(
            &mock_server,
            "getdifficulty",
            serde_json::json!([]),
            "1".into(),
        )
        .await;
        let (zmq_trigger_tx, zmq_trigger_rx) = mpsc::channel(4);
        let (template_tx, mut template_rx) = mpsc::channel(10);
        let _handle = tokio::spawn(start_gbt_with_retry(
            bitcoinrpc_config,
            template_tx,
            3,
            bitcoin::Network::Regtest,
            Chain::BitcoinCash,
            false,
            zmq_trigger_rx,
            FastRetryPolicy {
                initial_delay: Duration::from_millis(600),
                window: Duration::from_millis(2_500),
            },
        ));
        let mut next = async |limit| {
            tokio::time::timeout(limit, template_rx.recv())
                .await
                .expect("a template in time")
                .expect("channel open")
        };
        next(Duration::from_secs(2)).await;
        zmq_trigger_tx.send(()).await.unwrap();
        next(Duration::from_secs(2)).await;
        // Retries after 0.6 and 1.8 s send nothing. The poll is due after 3 s;
        // counted from the last retry it would come after 4.8 s.
        let answered = Instant::now();
        next(Duration::from_secs(4)).await;
        assert!(answered.elapsed() > Duration::from_millis(2_500));
    }

    #[test]
    fn the_rest_of_the_poll_is_counted_from_the_start_of_the_burst() {
        let start = Instant::now();
        let poll_interval = Duration::from_secs(10);
        let mut retry = TemplateRetry::new(FastRetryPolicy::DEFAULT);
        assert_eq!(retry.rest_of_poll(start, poll_interval), poll_interval);
        retry.failed(start, poll_interval);

        for (elapsed, rest) in [(7_500, 2_500), (9_999, 1), (10_000, 0), (10_001, 0)] {
            assert_eq!(
                retry.rest_of_poll(start + Duration::from_millis(elapsed), poll_interval),
                Duration::from_millis(rest),
                "after {elapsed} ms"
            );
        }
    }

    fn template_on(parent: &str, bits: &str) -> BlockTemplate {
        let mut template: BlockTemplate = serde_json::from_str(include_str!(
            "../../../../bitcoindrpc/test_data/bchn-regtest-template.json"
        ))
        .unwrap();
        template.previousblockhash = parent.into();
        template.bits = bits.into();
        template
    }

    #[test]
    fn a_poll_without_an_announcement_is_always_current() {
        let mut announced = AnnouncedBlock::default();
        for _ in 0..3 {
            assert_eq!(
                announced.received(&template_on("a", "1d00ffff")),
                Arrival::Current
            );
        }
    }

    #[test]
    fn the_old_parent_after_an_announcement_is_sent_once_and_asked_again() {
        let mut announced = AnnouncedBlock::default();
        announced.received(&template_on("a", "1d00ffff"));
        announced.announced();
        assert_eq!(
            announced.received(&template_on("a", "1d00ffff")),
            Arrival::Behind
        );
        assert_eq!(
            announced.received(&template_on("a", "1d00ffff")),
            Arrival::StillBehind
        );
        assert_eq!(
            announced.received(&template_on("b", "1d00ffff")),
            Arrival::Current
        );
        assert_eq!(
            announced.received(&template_on("b", "1d00ffff")),
            Arrival::Current
        );
    }

    #[test]
    fn new_bits_on_the_same_parent_answer_an_announcement() {
        let mut announced = AnnouncedBlock::default();
        announced.received(&template_on("a", "1a152686"));
        announced.announced();
        assert_eq!(
            announced.received(&template_on("a", "1d00ffff")),
            Arrival::Current
        );
    }

    #[test]
    fn after_the_fast_retries_the_poll_sends_the_same_parent_again() {
        let mut announced = AnnouncedBlock::default();
        announced.received(&template_on("a", "1d00ffff"));
        announced.announced();
        announced.received(&template_on("a", "1d00ffff"));
        announced.give_up();
        assert_eq!(
            announced.received(&template_on("a", "1d00ffff")),
            Arrival::Current
        );
    }

    /// Over a one-minute refusal outage with a 10-second poll interval,
    /// `TemplateRetry` backs off through 500 ms, 1 s, 2 s, and 4 s inside the
    /// 10-second window and then returns `None` for the rest of the minute so
    /// the node is polled only at the regular 10-second interval.
    #[test]
    fn fast_retry_backs_off_within_the_window_and_stops_for_a_minute_outage() {
        let start = Instant::now();
        let poll_interval = Duration::from_secs(10);
        let mut retry = TemplateRetry::new(FastRetryPolicy::DEFAULT);

        assert_eq!(
            retry.failed(start, poll_interval),
            Some(Duration::from_millis(500))
        );
        assert_eq!(
            retry.failed(start + Duration::from_millis(500), poll_interval),
            Some(Duration::from_secs(1))
        );
        assert_eq!(
            retry.failed(start + Duration::from_millis(1_500), poll_interval),
            Some(Duration::from_secs(2))
        );
        assert_eq!(
            retry.failed(start + Duration::from_millis(3_500), poll_interval),
            Some(Duration::from_secs(4))
        );
        assert_eq!(
            retry.failed(start + Duration::from_millis(7_500), poll_interval),
            None
        );
        assert_eq!(
            retry.failed(start + Duration::from_millis(17_500), poll_interval),
            None
        );
        assert_eq!(
            retry.failed(start + Duration::from_millis(27_500), poll_interval),
            None
        );
        assert_eq!(
            retry.failed(start + Duration::from_millis(37_500), poll_interval),
            None
        );
        assert_eq!(
            retry.failed(start + Duration::from_millis(47_500), poll_interval),
            None
        );
        assert_eq!(
            retry.failed(start + Duration::from_secs(60), poll_interval),
            None
        );
    }

    /// Both sides of `FAST_RETRY_WINDOW`: a retry that lands on the window
    /// edge is scheduled, while one 1 ms past it falls back to `poll_interval`.
    #[test]
    fn fast_retry_window_boundary_is_exact_to_the_millisecond() {
        let start = Instant::now();
        let poll_interval = Duration::from_secs(10);

        let mut at_edge = TemplateRetry::new(FastRetryPolicy::DEFAULT);
        assert_eq!(
            at_edge.failed(start, poll_interval),
            Some(Duration::from_millis(500))
        );
        // Next delay is 1 s; at elapsed = 9,000 ms it lands exactly on 10,000 ms.
        assert_eq!(
            at_edge.failed(
                start + FAST_RETRY_WINDOW - Duration::from_secs(1),
                poll_interval
            ),
            Some(Duration::from_secs(1))
        );

        let mut past_edge = TemplateRetry::new(FastRetryPolicy::DEFAULT);
        assert_eq!(
            past_edge.failed(start, poll_interval),
            Some(Duration::from_millis(500))
        );
        // 1 ms later, elapsed + 1 s = 10,001 ms > 10,000 ms, so fast retry stops.
        assert_eq!(
            past_edge.failed(
                start + FAST_RETRY_WINDOW - Duration::from_secs(1) + Duration::from_millis(1),
                poll_interval
            ),
            None
        );
    }

    /// Both sides of `delay < poll_interval`: a fast retry is scheduled only
    /// when strictly shorter than `poll_interval`.
    #[test]
    fn fast_retry_poll_interval_boundary_is_exact_to_the_millisecond() {
        let start = Instant::now();

        let mut at_initial = TemplateRetry::new(FastRetryPolicy::DEFAULT);
        assert_eq!(at_initial.failed(start, FAST_RETRY_INITIAL_DELAY), None);

        let mut above_initial = TemplateRetry::new(FastRetryPolicy::DEFAULT);
        assert_eq!(
            above_initial.failed(start, FAST_RETRY_INITIAL_DELAY + Duration::from_millis(1)),
            Some(FAST_RETRY_INITIAL_DELAY)
        );

        // Doubling to 1,000 ms stops when poll_interval is 1,000 ms, and runs at 1,001 ms.
        let mut at_doubled = TemplateRetry::new(FastRetryPolicy::DEFAULT);
        assert_eq!(
            at_doubled.failed(start, Duration::from_secs(1)),
            Some(Duration::from_millis(500))
        );
        assert_eq!(
            at_doubled.failed(start + Duration::from_millis(500), Duration::from_secs(1)),
            None
        );

        let mut above_doubled = TemplateRetry::new(FastRetryPolicy::DEFAULT);
        assert_eq!(
            above_doubled.failed(start, Duration::from_millis(1_001)),
            Some(Duration::from_millis(500))
        );
        assert_eq!(
            above_doubled.failed(
                start + Duration::from_millis(500),
                Duration::from_millis(1_001)
            ),
            Some(Duration::from_secs(1))
        );
    }

    /// Receiving a template ends an active retry burst and restores the
    /// initial 500 ms retry for the next refusal.
    #[test]
    fn fast_retry_resets_after_a_template_arrives() {
        let start = Instant::now();
        let poll_interval = Duration::from_secs(10);
        let mut retry = TemplateRetry::new(FastRetryPolicy::DEFAULT);

        assert!(!retry.received());
        assert_eq!(
            retry.failed(start, poll_interval),
            Some(Duration::from_millis(500))
        );
        assert_eq!(
            retry.failed(start + Duration::from_secs(10), poll_interval),
            None
        );

        assert!(retry.received());
        assert!(!retry.received());

        let later = start + Duration::from_secs(60);
        assert_eq!(
            retry.failed(later, poll_interval),
            Some(Duration::from_millis(500))
        );
    }

    /// Against a node that refuses `getblocktemplate` continuously,
    /// `start_gbt_with_retry` stops fast retries once the retry window ends
    /// and does not restart fast retries when another trigger arrives during
    /// the same outage.
    #[tokio::test]
    async fn start_gbt_stops_fast_retrying_after_window_on_sustained_refusal() {
        let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        Mock::given(method("POST"))
            .and(path("/"))
            .and(body_partial_json(
                serde_json::json!({"method": "getblocktemplate"}),
            ))
            .respond_with(ResponseTemplate::new(500).set_body_json(serde_json::json!({
                "result": null,
                "error": {
                    "code": -32603,
                    "message": "the connected chain has not caught up with its headers"
                },
                "id": 0
            })))
            .mount(&mock_server)
            .await;
        mock_method(
            &mock_server,
            "getdifficulty",
            serde_json::json!([]),
            "1".into(),
        )
        .await;

        let (zmq_trigger_tx, zmq_trigger_rx) = mpsc::channel(4);
        let (template_tx, mut template_rx) = mpsc::channel(10);
        let handle = tokio::spawn(start_gbt_with_retry(
            bitcoinrpc_config,
            template_tx,
            5,
            bitcoin::Network::Regtest,
            Chain::BitcoinCash,
            false,
            zmq_trigger_rx,
            FastRetryPolicy {
                initial_delay: Duration::from_millis(100),
                window: Duration::from_millis(600),
            },
        ));

        // Fetch 1 (~0..310 ms) fails -> schedules 100 ms retry.
        // Fetch 2 (~410..720 ms) fails -> elapsed (~410 ms) + next_delay (200 ms) > 600 ms
        // so fast retries stop and regular 5-second polling resumes.
        tokio::time::sleep(Duration::from_millis(1_300)).await;
        let requests_before_trigger = mock_server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|request| String::from_utf8_lossy(&request.body).contains("getblocktemplate"))
            .count();
        assert_eq!(
            requests_before_trigger, 12,
            "only two 6-attempt fetches should run before the fast-retry window ends"
        );

        // A trigger arriving during the ongoing outage tries once and does not
        // restart the fast-retry window.
        zmq_trigger_tx.send(()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(900)).await;
        let requests_after_trigger = mock_server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|request| String::from_utf8_lossy(&request.body).contains("getblocktemplate"))
            .count();
        assert_eq!(
            requests_after_trigger, 18,
            "an extra trigger during an ongoing outage must run one 6-attempt fetch and not restart fast retries"
        );
        assert!(template_rx.try_recv().is_err());

        drop(zmq_trigger_tx);
        assert!(
            tokio::time::timeout(Duration::from_secs(2), handle)
                .await
                .expect("start_gbt closes cleanly with ZMQ channel")
                .unwrap()
                .is_ok()
        );
    }
}
