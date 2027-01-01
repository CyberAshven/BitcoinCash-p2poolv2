// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use base64::{Engine, engine::general_purpose::STANDARD};
use bitcoin::consensus::encode::serialize_hex;
use serde::{Deserialize, Deserializer, Serialize};
use std::error::Error;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tracing::{debug, error};

#[cfg(any(test, feature = "test-utils"))]
pub mod test_utils;

/// The signet template rule. Declared only when requesting signet templates.
const SIGNET_RULE: &str = "signet";

/// Template rules P2Poolv2 declares in `getblocktemplate` and builds valid
/// blocks for. bitcoind marks a rule it requires the client to understand
/// with a `!` prefix, and a template requiring any rule outside this list is
/// refused.
///
/// - `segwit`: the coinbase carries the BIP141 witness commitment.
/// - `signet`: declared so signet bitcoind serves templates. The coinbase
///   carries no signet solution, so found blocks are valid only on a signet
///   whose challenge needs none (such as `OP_TRUE`).
/// - `consensuscleanup`: BIP54. The coinbase always sets nLockTime to
///   `height - 1` and a non-final nSequence, and can never serialize to 64
///   bytes.
pub const SUPPORTED_RULES: [&str; 3] = ["segwit", SIGNET_RULE, "consensuscleanup"];

/// The rules to declare in a `getblocktemplate` request for `network`: every
/// supported rule, with `signet` only on signet.
fn getblocktemplate_rules(network: bitcoin::Network) -> Vec<&'static str> {
    SUPPORTED_RULES
        .iter()
        .copied()
        .filter(|rule| *rule != SIGNET_RULE || network == bitcoin::Network::Signet)
        .collect()
}

/// JSON-RPC 1.0 request structure (Bitcoin Core format)
#[derive(Serialize)]
struct JsonRpcRequest {
    method: String,
    params: Vec<serde_json::Value>,
    id: u64,
}

/// JSON-RPC 1.0 response structure (Bitcoin Core format)
/// In JSON-RPC 1.0, both result and error are always present
/// One will be the actual value, the other will be null
#[derive(Deserialize, Debug)]
struct JsonRpcResponse {
    result: serde_json::Value,
    error: Option<JsonRpcError>,
}

/// JSON-RPC 1.0 error structure
#[derive(Deserialize, Debug)]
struct JsonRpcError {
    code: i32,
    message: String,
}

/// The error part of a JSON-RPC 1.0 response, read from the body of a
/// non-success HTTP reply. Bitcoin Core answers a failed 1.0 request with
/// HTTP 500 (400 or 404 for some codes) and the error object in the body.
#[derive(Deserialize, Debug)]
struct JsonRpcErrorResponse {
    error: JsonRpcError,
}

#[derive(Deserialize, Clone)]
#[allow(dead_code)]
pub struct BitcoinRpcConfig {
    pub url: String,
    pub username: String,
    pub password: String,
}

/// Custom Debug to redact passwords
impl std::fmt::Debug for BitcoinRpcConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("BitcoinRpcConfig")
            .field("url", &self.url)
            .field("username", &self.username)
            .field("password", &"[redacted]")
            .finish()
    }
}

/// `error`'s text followed by each cause under it, joined by ": ".
///
/// A request error's own text names only the URL. The causes under it say
/// what went wrong: the node refused the connection, closed it before
/// answering, or sent nothing within the read timeout.
fn with_causes(error: &dyn Error) -> String {
    let mut text = error.to_string();
    let mut cause = error.source();
    while let Some(error) = cause {
        text.push_str(": ");
        text.push_str(&error.to_string());
        cause = error.source();
    }
    text
}

/// Build the error for a non-success HTTP reply.
///
/// A body holding a JSON-RPC error object becomes `RpcError` with the node's
/// code and message, so callers can tell RPC failures apart. Any other body
/// becomes `HttpError`, and so does every refusal of the caller: a 401 for its
/// login or a 403 for its address says so by the status alone, and Knuth puts
/// a JSON-RPC error beside the 401.
fn error_from_failed_response(status_code: u16, body: String) -> BitcoindRpcError {
    match serde_json::from_str::<JsonRpcErrorResponse>(&body) {
        Ok(response) if matches!(status_code, 401 | 403) => BitcoindRpcError::HttpError {
            status_code,
            message: response.error.message,
        },
        Ok(response) => BitcoindRpcError::RpcError {
            code: response.error.code,
            message: response.error.message,
        },
        Err(_) => BitcoindRpcError::HttpError {
            status_code,
            message: body,
        },
    }
}

/// `RPC_IN_WARMUP`: the node is starting and does not answer yet.
const RPC_IN_WARMUP: i32 = -28;

/// `RPC_DISABLED`: BCHN has switched its RPC off, because the network's rules
/// have changed, or soon will, since its release (`src/software_outdated.cpp`).
const RPC_DISABLED: i32 = -100;

/// `RPC_METHOD_NOT_FOUND`: the node has no RPC of that name.
const RPC_METHOD_NOT_FOUND: i32 = -32601;

/// JSON-RPC invalid params: the Knuth answer to every `getblocktemplate`
/// proposal, "only template mode is supported" (`get_block_template` in
/// `src/node/src/rpc/methods.cpp`).
const RPC_INVALID_PARAMS: i32 = -32602;

/// `RPC_INVALID_PARAMETER`: the BCHN answer to a `getblocktemplate` mode it
/// does not know, "Invalid mode" (`src/rpc/mining.cpp`).
const RPC_INVALID_PARAMETER: i32 = -8;

/// What a node answers a block proposal whose parent is not its best block.
/// It has no verdict on such a block: it only checks one built on its tip.
/// BCHN (`getblocktemplatecommon` in `src/rpc/mining.cpp`), BCHD
/// (`handleGetBlockTemplateProposal` in `rpcserver.go`) and Bitcoin Core
/// all answer this string.
const PROPOSAL_NOT_BEST_PREVBLK: &str = "inconclusive-not-best-prevblk";

/// How long an idle connection to the node is kept for reuse. BCHN and
/// Bitcoin Core close an RPC connection idle for `-rpcservertimeout`, 30 s by
/// default. A connection kept that long can be reused just as the node
/// closes it, and the request sent on it then fails.
const POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(20);

/// How long the node may send nothing while a request waits for its answer:
/// before the first byte of the answer, and between two reads of its body.
/// A request on a connection that stopped carrying data, with no close or
/// reset reaching this side, fails after this instead of waiting for good;
/// the template task's next poll then opens a new connection. It counts
/// silence, not the whole answer, so a large template still downloads.
const READ_TIMEOUT: Duration = Duration::from_secs(30);

/// How long opening a connection to the node may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Error type for the BitcoindRpcClient
#[derive(Debug)]
pub enum BitcoindRpcError {
    /// The node answered with an HTTP error status and no JSON-RPC error, or it
    /// refused the caller's login (401) or address (403).
    HttpError {
        status_code: u16,
        message: String,
    },
    ParseError {
        message: String,
    },
    /// The node answered with a JSON-RPC error, with HTTP 200 or with the
    /// HTTP 500 that JSON-RPC 1.0 errors come with.
    RpcError {
        code: i32,
        message: String,
    },
    /// The request never got an answer: the connection was refused, reset or
    /// timed out.
    Transport {
        message: String,
    },
    /// The node answered a block proposal with a reason instead of `null`
    /// ([`BitcoindRpcClient::validate_block_proposal`]): its reject reason,
    /// such as `bad-cb-amount`.
    ProposalRejected {
        reason: String,
    },
    Other(String),
}

impl BitcoindRpcError {
    /// Whether sending the same request again may succeed: the node was not
    /// reached, its answer was cut off, it is busy (HTTP 5xx without an RPC
    /// error, such as BCHN's 503 when its work queue is full) or it is still
    /// starting (`RPC_IN_WARMUP`). An RPC error, or an HTTP 4xx such as a
    /// refused login, is the node's answer and comes back the same.
    pub fn is_transient(&self) -> bool {
        match self {
            BitcoindRpcError::Transport { .. } | BitcoindRpcError::ParseError { .. } => true,
            BitcoindRpcError::HttpError { status_code, .. } => *status_code >= 500,
            BitcoindRpcError::RpcError { .. } => self.is_warming_up(),
            BitcoindRpcError::ProposalRejected { .. } | BitcoindRpcError::Other(_) => false,
        }
    }

    /// Whether the node answered that it is still starting (`RPC_IN_WARMUP`),
    /// as one does while it loads its blocks.
    pub fn is_warming_up(&self) -> bool {
        matches!(self, BitcoindRpcError::RpcError { code, .. } if *code == RPC_IN_WARMUP)
    }

    /// Whether the node answered that it has switched its RPC off because its
    /// release is out of date, as BCHN does to every request (`RPC_DISABLED`).
    pub fn is_out_of_date(&self) -> bool {
        matches!(self, BitcoindRpcError::RpcError { code, .. } if *code == RPC_DISABLED)
    }

    /// Whether the node answered that it has no RPC of that name, as BCHD does
    /// for `getblocktemplatelight`.
    pub fn is_method_not_found(&self) -> bool {
        matches!(self, BitcoindRpcError::RpcError { code, .. } if *code == RPC_METHOD_NOT_FOUND)
    }

    /// Whether the node refused a block proposal only because the block does
    /// not build on the node's best block (`inconclusive-not-best-prevblk`).
    /// The proposal was on the tip the node has just left, or on one it has
    /// not reached yet; the node says nothing about the block itself.
    pub fn is_proposal_off_best_block(&self) -> bool {
        matches!(self, BitcoindRpcError::ProposalRejected { reason } if reason == PROPOSAL_NOT_BEST_PREVBLK)
    }

    /// Whether the node answered a block proposal that it checks no
    /// proposals at all: it has no `getblocktemplate`, or no `proposal`
    /// mode, as Knuth answers every proposal ("only template mode is
    /// supported"). The node says nothing about the block.
    pub fn is_proposal_unsupported(&self) -> bool {
        matches!(
            self,
            BitcoindRpcError::RpcError { code, .. }
                if [RPC_METHOD_NOT_FOUND, RPC_INVALID_PARAMS, RPC_INVALID_PARAMETER].contains(code)
        )
    }

    /// True when the node rejected the request parameters
    /// (`RPC_INVALID_PARAMETER`).
    ///
    /// Classified by code only: the node's messages are free text and may
    /// differ between implementations and versions. Sending the same request
    /// again gets the same answer. For `getblocktemplate` this is how a node
    /// refuses a client that does not declare a rule it requires, such as
    /// an active deployment the client does not support.
    pub fn is_invalid_parameter(&self) -> bool {
        matches!(
            self,
            BitcoindRpcError::RpcError { code, .. } if *code == RPC_INVALID_PARAMETER
        )
    }
}

impl Error for BitcoindRpcError {
    fn description(&self) -> &str {
        match self {
            BitcoindRpcError::HttpError { message, .. } => message,
            BitcoindRpcError::ParseError { message } => message,
            BitcoindRpcError::RpcError { message, .. } => message,
            BitcoindRpcError::Transport { message } => message,
            BitcoindRpcError::ProposalRejected { reason } => reason,
            BitcoindRpcError::Other(msg) => msg,
        }
    }
}
impl fmt::Display for BitcoindRpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BitcoindRpcError::HttpError {
                status_code,
                message,
            } => {
                write!(f, "HTTP error {status_code}: {message}")
            }
            BitcoindRpcError::ParseError { message } => {
                write!(f, "Parse error: {message}")
            }
            BitcoindRpcError::RpcError { code, message } => {
                write!(f, "RPC error {code}: {message}")
            }
            BitcoindRpcError::Transport { message } => {
                write!(f, "HTTP request failed: {message}")
            }
            BitcoindRpcError::ProposalRejected { reason } => {
                write!(f, "Block proposal rejected: {reason}")
            }
            BitcoindRpcError::Other(msg) => write!(f, "{msg}"),
        }
    }
}

/// What BCHN's `submitblock` said about a block.
///
/// BCHN answers `null` for a block it accepted, `"duplicate"` for one it
/// already has and has validated, `"inconclusive"` for one it stored without
/// a verdict (for example a block that does not become its best chain,
/// because another block at that height arrived first), and a reject reason
/// such as `"high-hash"` or `"duplicate-invalid"` otherwise
/// (`submitblockcommon` in BCHN's `src/rpc/mining.cpp`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubmitBlockOutcome {
    /// `null`: the node accepted the block.
    Accepted,
    /// `"duplicate"`: the node already has the block and found it valid, for
    /// example from an earlier attempt whose answer was lost.
    Duplicate,
    /// `"inconclusive"` or `"duplicate-inconclusive"`: the node stored the
    /// block but has no verdict on it yet. Sending it again does not help.
    Inconclusive,
    /// Any other answer: the node's reject reason.
    Rejected(String),
}

impl SubmitBlockOutcome {
    /// Read a `submitblock` result.
    pub fn from_result(result: &serde_json::Value) -> Self {
        match result {
            serde_json::Value::Null => SubmitBlockOutcome::Accepted,
            serde_json::Value::String(reason) => match reason.as_str() {
                "duplicate" => SubmitBlockOutcome::Duplicate,
                "inconclusive" | "duplicate-inconclusive" => SubmitBlockOutcome::Inconclusive,
                _ => SubmitBlockOutcome::Rejected(reason.clone()),
            },
            other => SubmitBlockOutcome::Rejected(other.to_string()),
        }
    }

    /// Whether the node now holds the block: accepted, a duplicate of a
    /// valid block, or stored without a verdict.
    pub fn node_has_block(&self) -> bool {
        !matches!(self, SubmitBlockOutcome::Rejected(_))
    }
}

/// Capabilities a Bitcoin Cash template request sends: see
/// [`BitcoindRpcClient::get_bch_block_template`].
const BCH_TEMPLATE_CAPABILITIES: [&str; 3] = ["coinbasevalue", "coinbase/append", "workid"];

/// `RPC_CLIENT_NOT_CONNECTED`: the node has no peers, so it gives no
/// template.
const RPC_CLIENT_NOT_CONNECTED: i32 = -9;

/// `RPC_CLIENT_IN_INITIAL_DOWNLOAD`: the node is still downloading the
/// chain, so it gives no template.
const RPC_CLIENT_IN_INITIAL_DOWNLOAD: i32 = -10;

#[derive(Debug, Default, Deserialize, PartialEq)]
pub struct GetBlockchainInfo {
    /// Whether the node is still in initial block download. `None` when the
    /// node does not report it, as BCHD does not.
    #[serde(rename = "initialblockdownload", default)]
    pub initial_block_download: Option<bool>,
    /// The node's chain name: `main`, `test`, `test4`, `chip`, `scale` or
    /// `regtest` on BCHN. `None` when the node does not report one.
    #[serde(default)]
    pub chain: Option<String>,
    /// Height of the node's best chain. `None` when the node does not
    /// report one.
    #[serde(default)]
    pub blocks: Option<u64>,
    /// Height of the best header the node knows, at or past `blocks`. `None`
    /// when the node does not report one.
    #[serde(default)]
    pub headers: Option<u64>,
    /// The node's estimate of how much of the chain it has checked, from 0
    /// to 1. `None` when the node does not report one.
    #[serde(rename = "verificationprogress", default)]
    pub verification_progress: Option<f64>,
    /// What the node warns its operator about, empty when it warns of
    /// nothing or does not report warnings.
    #[serde(default, deserialize_with = "warning_texts")]
    pub warnings: Vec<String>,
}

/// The `warnings` of a node's answer, without the empty ones. BCHN sends one
/// text, empty when there is nothing to warn of; Bitcoin Core sends a list
/// since version 28.
fn warning_texts<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Warnings {
        One(String),
        Many(Vec<String>),
    }
    let mut texts = match Option::<Warnings>::deserialize(deserializer)? {
        Some(Warnings::One(text)) => vec![text],
        Some(Warnings::Many(texts)) => texts,
        None => Vec::new(),
    };
    texts.retain(|text| !text.trim().is_empty());
    Ok(texts)
}

/// The field of `getmininginfo` that is read.
#[derive(Debug, Deserialize, PartialEq, Eq)]
pub struct GetMiningInfo {
    /// The most bytes the node fills a block it builds with, set by its
    /// `-blockmaxsize` or equivalent. `None` when the node does not report
    /// one, as BCHD and Knuth do not.
    #[serde(rename = "miningblocksizelimit", default)]
    pub mining_block_size_limit: Option<u64>,
}

/// The fields of `getnetworkinfo` that are read.
#[derive(Debug, Default, Deserialize, PartialEq, Eq)]
pub struct GetNetworkInfo {
    /// The user agent the node announces to its peers (BIP 14), such as
    /// `/Bitcoin Cash Node:29.2.1(EB32.0)/` on BCHN, `/bchd:0.22.4/` on BCHD
    /// or `/Knuth:1.7.0/`. `None` when the node does not report one.
    #[serde(default)]
    pub subversion: Option<String>,
    /// How many peers the node is connected to. `None` when the node does
    /// not report it.
    #[serde(default)]
    pub connections: Option<u64>,
    /// How many seconds the clocks of the node's peers are ahead of its own,
    /// their median. `None` when the node does not report it. BCHD gives the
    /// age of its newest block here while it syncs, then 0, and the median in
    /// [`GetInfo`].
    #[serde(rename = "timeoffset", default)]
    pub time_offset_secs: Option<i64>,
    /// What the node warns its operator about, as in
    /// [`GetBlockchainInfo::warnings`].
    #[serde(default, deserialize_with = "warning_texts")]
    pub warnings: Vec<String>,
}

/// The field of `getinfo` that is read.
#[derive(Debug, Default, Deserialize, PartialEq, Eq)]
pub struct GetInfo {
    /// How many seconds the clocks of the node's peers are ahead of its own.
    #[serde(rename = "timeoffset", default)]
    pub time_offset_secs: Option<i64>,
}

/// The field of `getnettotals` that is read.
#[derive(Debug, Default, Deserialize, PartialEq, Eq)]
pub struct GetNetTotals {
    /// The node's clock when it answered, in milliseconds since the epoch.
    /// `None` when the node does not report it.
    #[serde(rename = "timemillis", default)]
    pub time_millis: Option<u64>,
}

/// The longest target interval of CHIP-2025-03, in ticks: a ten-minute
/// block's. The shortest is 1.
const LONGEST_TARGET_INTERVAL: i64 = 600;

/// The `ticks` a node reports for the block `hash` at `height`, or `None`,
/// with an error in the log, when no block there can have them: each block up
/// to it adds its target interval, 1 to 600 ticks. Callers add to ticks and
/// take them from each other, and an overflow would stop P2Pool. A block
/// without reported ticks is an everyday case for every caller.
pub fn possible_block_ticks(hash: impl fmt::Display, height: u32, ticks: i64) -> Option<i64> {
    let least = i64::from(height);
    let most = least * LONGEST_TARGET_INTERVAL;
    if (least..=most).contains(&ticks) {
        return Some(ticks);
    }
    error!(
        "The node reports ticks {ticks} for block {hash} at height {height}, where a block has {least} to {most}. P2Pool takes them as not reported."
    );
    None
}

/// The fields of a verbose `getblockheader` result that are read.
#[derive(Debug, Deserialize)]
struct VerboseBlockHeader {
    height: u32,
    /// BCHN's adaptive block size limit (ABLA) state of the block. Absent
    /// from Bitcoin Core, and from BCHN for a block it keeps no state for.
    #[serde(default)]
    ablastate: Option<AblaState>,
    /// CHIP-2025-03's ticks of the block: the sum of the target intervals
    /// up to it. Absent from a node without the CHIP.
    #[serde(default)]
    ticks: Option<i64>,
    /// The block's own target interval, in ticks.
    #[serde(default)]
    target_time: Option<i64>,
    /// The target interval of a block built on this one.
    #[serde(default)]
    next_target_time: Option<i64>,
}

/// The field of BCHN's `ablastate` that is read.
#[derive(Debug, Deserialize)]
struct AblaState {
    nextblocksizelimit: u64,
}

/// What a verbose `getblockheader` says about a block a template builds on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockHeaderSummary {
    /// Height of the block.
    pub height: u32,
    /// Size limit, in bytes, of a block built on this one: BCHN's
    /// `ablastate.nextblocksizelimit`, the larger of the node's floor and its
    /// ABLA limit. `None` when the node reports no ABLA state for the block.
    pub next_block_size_limit: Option<u64>,
    /// CHIP-2025-03's `ticks` of the block, the sum of the target
    /// intervals up to it. `None` when the node does not report them, or
    /// reports what no block at this height has ([`possible_block_ticks`]).
    pub ticks: Option<i64>,
    /// The block's own target interval in ticks (`target_time`).
    pub target_time: Option<i64>,
    /// The target interval of a block built on this one
    /// (`next_target_time`).
    pub next_target_time: Option<i64>,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct BitcoindRpcClient {
    client: reqwest::Client,
    url: String,
    request_id: Arc<AtomicU64>,
    /// Whether a request that gets no usable answer is logged here as an
    /// error, besides being returned.
    logs_failures: bool,
}

impl BitcoindRpcClient {
    pub fn new(url: &str, username: &str, password: &str) -> Result<Self, BitcoindRpcError> {
        Self::with_read_timeout(url, username, password, READ_TIMEOUT)
    }

    /// [`Self::new`] with `read_timeout` in place of [`READ_TIMEOUT`].
    fn with_read_timeout(
        url: &str,
        username: &str,
        password: &str,
        read_timeout: Duration,
    ) -> Result<Self, BitcoindRpcError> {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::AUTHORIZATION,
            format!(
                "Basic {}",
                STANDARD.encode(format!("{username}:{password}"))
            )
            .parse()
            .map_err(|e| BitcoindRpcError::Other(format!("Invalid header: {e}")))?,
        );

        let client = reqwest::Client::builder()
            .default_headers(headers)
            .pool_idle_timeout(POOL_IDLE_TIMEOUT)
            .connect_timeout(CONNECT_TIMEOUT)
            .read_timeout(read_timeout)
            .build()
            .map_err(|e| BitcoindRpcError::Other(format!("Failed to create HTTP client: {e}")))?;

        Ok(Self {
            client,
            url: url.to_string(),
            request_id: Arc::new(AtomicU64::new(0)),
            logs_failures: true,
        })
    }

    /// Leave it to the caller to log a request that fails, for a caller that
    /// asks every few seconds and says once that the answers stopped.
    pub fn without_failure_logs(mut self) -> Self {
        self.logs_failures = false;
        self
    }

    /// Post `request`, and post it once more on a new connection when the
    /// connection broke after it went out and before any answer came back.
    ///
    /// That is how a kept-alive connection the node closes as idle at that
    /// moment fails. The node did not read a request sent on such a
    /// connection, so sending it again runs it once. A refused connection
    /// or a timeout is not sent again.
    async fn send(
        &self,
        method: &str,
        request: &JsonRpcRequest,
    ) -> Result<reqwest::Response, reqwest::Error> {
        match self.client.post(&self.url).json(request).send().await {
            Err(error) if error.is_request() && !error.is_connect() && !error.is_timeout() => {
                debug!("Sending {method} again, the connection broke before an answer: {error}");
                self.client.post(&self.url).json(request).send().await
            }
            sent => sent,
        }
    }

    pub async fn request<T: serde::de::DeserializeOwned>(
        &self,
        method: &str,
        params: Vec<serde_json::Value>,
    ) -> Result<T, BitcoindRpcError> {
        let id = self.request_id.fetch_add(1, Ordering::SeqCst);

        let request = JsonRpcRequest {
            method: method.to_string(),
            params,
            id,
        };

        let response = match self.send(method, &request).await {
            Ok(resp) => resp,
            Err(e) => {
                let status_code = e.status().map(|s| s.as_u16());
                let message = with_causes(&e);
                if self.logs_failures {
                    error!(
                        "HTTP request failed to bitcoin node: method={method}, status={:?}, error={message}",
                        status_code
                    );
                }
                //* A request that cannot be put together, as with a `url` that
                //* lacks its http://, fails the same way every time.
                return Err(if e.is_builder() {
                    BitcoindRpcError::Other(message)
                } else {
                    BitcoindRpcError::Transport { message }
                });
            }
        };

        let status = response.status();

        // Check for non-success HTTP status codes. JSON-RPC 1.0 sends an RPC
        // error with HTTP 500 and the error in the body, so read it from there
        // when it is one.
        if !status.is_success() {
            let status_code = status.as_u16();
            let error_body = response
                .text()
                .await
                .unwrap_or_else(|_| "Failed to read error body".to_string());
            let error = error_from_failed_response(status_code, error_body);
            if self.logs_failures
                && let BitcoindRpcError::HttpError { message, .. } = &error
            {
                error!(
                    "Error reaching bitcoin node with status={:?}. Message={:?}",
                    status_code, message
                );
            }
            return Err(error);
        }

        let rpc_response: JsonRpcResponse =
            response
                .json()
                .await
                .map_err(|e| BitcoindRpcError::ParseError {
                    message: format!("Failed to parse response: {e}"),
                })?;

        // JSON-RPC 1.0: check error first, then return result
        if let Some(error) = rpc_response.error {
            return Err(BitcoindRpcError::RpcError {
                code: error.code,
                message: error.message,
            });
        }

        // In JSON-RPC 1.0, result is always present (can be null for void methods like submitblock)
        serde_json::from_value(rpc_response.result).map_err(|error| BitcoindRpcError::ParseError {
            message: format!("Invalid result for {method}: {error}"),
        })
    }

    /// Get current bitcoin difficulty from bitcoind rpc
    /// Returns `BitcoindRpcError::ParseError` when the result is not a number.
    pub async fn get_difficulty(&self) -> Result<f64, BitcoindRpcError> {
        let params: Vec<serde_json::Value> = vec![];
        let result: serde_json::Value = self.request("getdifficulty", params).await?;
        result.as_f64().ok_or_else(|| BitcoindRpcError::ParseError {
            message: format!("getdifficulty returned a non-numeric result: {result}"),
        })
    }

    pub async fn getblockchaininfo(&self) -> Result<GetBlockchainInfo, BitcoindRpcError> {
        self.request("getblockchaininfo", vec![]).await
    }

    /// Whether the node is still downloading the chain, from
    /// `getblockchaininfo`'s `initialblockdownload`.
    ///
    /// A node that does not report it, as BCHD does not, is asked for a
    /// Bitcoin Cash template instead. Like BCHN, it refuses one with
    /// `RPC_CLIENT_IN_INITIAL_DOWNLOAD` while it downloads the chain and with
    /// `RPC_CLIENT_NOT_CONNECTED` while it has no peers; either counts as
    /// still downloading.
    pub async fn in_initial_block_download(&self) -> Result<bool, BitcoindRpcError> {
        if let Some(in_initial_block_download) =
            self.getblockchaininfo().await?.initial_block_download
        {
            return Ok(in_initial_block_download);
        }
        let template: Result<serde_json::Value, BitcoindRpcError> = self
            .request(
                "getblocktemplate",
                vec![serde_json::json!({
                    "capabilities": BCH_TEMPLATE_CAPABILITIES,
                })],
            )
            .await;
        match template {
            Ok(_) => Ok(false),
            Err(BitcoindRpcError::RpcError {
                code: RPC_CLIENT_IN_INITIAL_DOWNLOAD | RPC_CLIENT_NOT_CONNECTED,
                ..
            }) => Ok(true),
            Err(error) => Err(error),
        }
    }

    pub async fn getmininginfo(&self) -> Result<GetMiningInfo, BitcoindRpcError> {
        self.request("getmininginfo", vec![]).await
    }

    /// The node software and version, from the `subversion` of
    /// `getnetworkinfo`, and how the node stands with its peers.
    /// A node without the RPC answers `RPC_METHOD_NOT_FOUND`
    /// ([`BitcoindRpcError::is_method_not_found`]).
    pub async fn getnetworkinfo(&self) -> Result<GetNetworkInfo, BitcoindRpcError> {
        self.request("getnetworkinfo", vec![]).await
    }

    /// What the peers of a BCHD say about its clock. BCHN and Knuth have no
    /// such RPC and answer `RPC_METHOD_NOT_FOUND`
    /// ([`BitcoindRpcError::is_method_not_found`]): BCHN's
    /// [`GetNetworkInfo::time_offset_secs`] has it.
    pub async fn getinfo(&self) -> Result<GetInfo, BitcoindRpcError> {
        self.request("getinfo", vec![]).await
    }

    /// The node's own clock, from the `timemillis` of `getnettotals`.
    /// A node without the RPC answers `RPC_METHOD_NOT_FOUND`
    /// ([`BitcoindRpcError::is_method_not_found`]).
    pub async fn getnettotals(&self) -> Result<GetNetTotals, BitcoindRpcError> {
        self.request("getnettotals", vec![]).await
    }

    /// Hash, as hex, of the tip of the node's best chain.
    pub async fn get_best_block_hash(&self) -> Result<String, BitcoindRpcError> {
        self.request("getbestblockhash", vec![]).await
    }

    /// The 80-byte header of the block with `block_hash`, from a
    /// non-verbose `getblockheader`. An RPC error when the node does not
    /// know the block.
    pub async fn get_block_header(
        &self,
        block_hash: &str,
    ) -> Result<bitcoin::block::Header, BitcoindRpcError> {
        let text: String = self
            .request(
                "getblockheader",
                vec![serde_json::json!(block_hash), serde_json::json!(false)],
            )
            .await?;
        let bytes = hex::decode(&text).map_err(|error| BitcoindRpcError::ParseError {
            message: format!("block header {block_hash} is not hex: {error}"),
        })?;
        bitcoin::consensus::deserialize(&bytes).map_err(|error| BitcoindRpcError::ParseError {
            message: format!("block header {block_hash} does not decode: {error}"),
        })
    }

    /// Hash, as hex, of the block at `height` on the node's best chain. An
    /// RPC error when the node's chain is shorter.
    pub async fn get_block_hash(&self, height: u64) -> Result<String, BitcoindRpcError> {
        self.request("getblockhash", vec![serde_json::json!(height)])
            .await
    }

    /// The serialized block with `block_hash`, as hex, from `getblock` at
    /// verbosity `0`. Works on BCHN, BCHD, and Knuth (v1.9.0 and later).
    pub async fn get_raw_block_hex(&self, block_hash: &str) -> Result<String, BitcoindRpcError> {
        self.request(
            "getblock",
            vec![serde_json::json!(block_hash), serde_json::json!(0)],
        )
        .await
    }

    /// Height of the block with `block_hash`, and the size limit BCHN applies
    /// to a block built on it, from a verbose `getblockheader`.
    ///
    /// An error means the node does not know the block, so a template
    /// building on it is not on this node's chain, or reports a height that
    /// does not fit 32 bits.
    pub async fn get_block_header_summary(
        &self,
        block_hash: &str,
    ) -> Result<BlockHeaderSummary, BitcoindRpcError> {
        let header: VerboseBlockHeader = self
            .request(
                "getblockheader",
                vec![serde_json::json!(block_hash), serde_json::json!(true)],
            )
            .await?;
        let ticks = header
            .ticks
            .and_then(|ticks| possible_block_ticks(block_hash, header.height, ticks));
        Ok(BlockHeaderSummary {
            height: header.height,
            next_block_size_limit: header.ablastate.map(|state| state.nextblocksizelimit),
            ticks,
            target_time: header.target_time,
            next_target_time: header.next_target_time,
        })
    }

    /// Fetch a Bitcoin template, negotiating SegWit and Signet when required.
    ///
    /// Declares the rules from `getblocktemplate_rules`. Signet adds the
    /// signet rule. Every network declares the BIP 54 `consensuscleanup`
    /// rule: testnet5 marks it required (`!consensuscleanup`) and refuses
    /// templates to clients that do not declare it, and the coinbase we build
    /// already follows BIP 54. Nodes that do not know the rule ignore it.
    pub async fn getblocktemplate(
        &self,
        network: bitcoin::Network,
    ) -> Result<String, BitcoindRpcError> {
        let params = vec![serde_json::json!({
            "capabilities": ["coinbasetxn", "coinbase/append", "workid"],
            "rules": getblocktemplate_rules(network),
        })];
        self.request_block_template(params).await
    }

    /// Fetch a Bitcoin Cash template without requesting Bitcoin-only
    /// consensus rules.
    ///
    /// The pool builds its own coinbase, so it asks for `coinbasevalue`
    /// (BIP 22). A node that acts on the capabilities, as BCHD does, sends a
    /// ready-made `coinbasetxn` and no `coinbasevalue` to a client that asks
    /// for `coinbasetxn` alone. BCHN sends `coinbasevalue` either way.
    pub async fn get_bch_block_template(&self) -> Result<String, BitcoindRpcError> {
        self.request_block_template(vec![serde_json::json!({
            "capabilities": BCH_TEMPLATE_CAPABILITIES,
        })])
        .await
    }

    /// Fetch a light template with `getblocktemplatelight`, sent with the
    /// capabilities of [`Self::get_bch_block_template`]. The node keeps the
    /// template's transactions and returns a `job_id` and their merkle
    /// branch (`merkle`) instead. Sent once: a caller that gets an error
    /// takes the full template, which is sent again on errors.
    pub async fn get_bch_block_template_light(&self) -> Result<String, BitcoindRpcError> {
        let result: serde_json::Value = self
            .request(
                "getblocktemplatelight",
                vec![serde_json::json!({
                    "capabilities": BCH_TEMPLATE_CAPABILITIES,
                })],
            )
            .await?;
        Ok(result.to_string())
    }

    /// Retries failed requests with backoff, except a rejection of the request
    /// parameters (see `BitcoindRpcError::is_invalid_parameter`), such as a
    /// rule we do not declare, which is returned at once because a retry gets
    /// the same answer.
    async fn request_block_template(
        &self,
        params: Vec<serde_json::Value>,
    ) -> Result<String, BitcoindRpcError> {
        debug!("Requesting getblocktemplate with params: {:?}", params);

        // Configure retry parameters
        const MAX_RETRIES: u32 = 5;
        const INITIAL_BACKOFF_MS: u64 = 10;
        const MAX_BACKOFF_MS: u64 = 160;

        let mut attempt = 0;
        let mut backoff_ms = INITIAL_BACKOFF_MS;
        let mut last_error = None;

        while attempt <= MAX_RETRIES {
            match self
                .request::<serde_json::Value>("getblocktemplate", params.clone())
                .await
            {
                Ok(result) => {
                    return Ok(result.to_string());
                }
                Err(e) => {
                    //* Rejected parameters are rejected the same way on every retry
                    if e.is_invalid_parameter() {
                        return Err(e);
                    }
                    attempt += 1;
                    last_error = Some(e);

                    if attempt > MAX_RETRIES {
                        break;
                    }

                    debug!(
                        "getblocktemplate attempt {} failed, retrying in {}ms",
                        attempt, backoff_ms
                    );

                    // Sleep with exponential backoff
                    tokio::time::sleep(std::time::Duration::from_millis(backoff_ms)).await;

                    // Double the backoff for next attempt (capped at max)
                    backoff_ms = std::cmp::min(backoff_ms * 2, MAX_BACKOFF_MS);
                }
            }
        }

        Err(last_error.unwrap_or(BitcoindRpcError::Other(
            "Failed to get block template after all retries".to_string(),
        )))
    }

    /// Decode a raw transaction using bitcoind RPC
    ///
    /// Sends the transaction serialized as hex to the Bitcoin Core RPC,
    /// then receives and parses the decoded transaction information.
    pub async fn decoderawtransaction(
        &self,
        tx: &bitcoin::Transaction,
    ) -> Result<bitcoin::Transaction, BitcoindRpcError> {
        // Serialize the transaction to hex string
        let tx_hex = serialize_hex(tx);

        // Prepare params for the RPC call
        let params = vec![serde_json::Value::String(tx_hex)];

        // Make the RPC request
        match self
            .request::<serde_json::Value>("decoderawtransaction", params)
            .await
        {
            Ok(result) => {
                // Parse the response into a bitcoin::Transaction
                let tx: bitcoin::Transaction = match serde_json::from_value(result) {
                    Ok(tx) => tx,
                    Err(e) => {
                        return Err(BitcoindRpcError::Other(format!(
                            "Failed to decode raw transaction: {e}"
                        )));
                    }
                };
                Ok(tx)
            }
            Err(e) => Err(BitcoindRpcError::Other(format!(
                "Failed to decode raw transaction: {e}",
            ))),
        }
    }

    /// Validate a miner's complete template against the local node without PoW.
    ///
    /// `Ok` only for the node's `null`. Any other answer is the node's
    /// reason, in [`BitcoindRpcError::ProposalRejected`]; see
    /// [`BitcoindRpcError::is_proposal_off_best_block`] for the one that is
    /// no verdict on the block. Every other error means the node gave no
    /// answer about the block.
    pub async fn validate_block_proposal(
        &self,
        block: &bitcoin::Block,
    ) -> Result<(), BitcoindRpcError> {
        let result: serde_json::Value = self
            .request(
                "getblocktemplate",
                vec![serde_json::json!({
                    "mode": "proposal", "data": serialize_hex(block),
                })],
            )
            .await?;
        match result {
            serde_json::Value::Null => Ok(()),
            serde_json::Value::String(reason) => Err(BitcoindRpcError::ProposalRejected { reason }),
            other => Err(BitcoindRpcError::ProposalRejected {
                reason: other.to_string(),
            }),
        }
    }

    /// Send `block` with `submitblock` and read the node's answer. An error
    /// means the node gave no answer about the block (see
    /// [`BitcoindRpcError::is_transient`] for whether to send it again).
    pub async fn submit_block(
        &self,
        block: &bitcoin::Block,
    ) -> Result<SubmitBlockOutcome, BitcoindRpcError> {
        let params = vec![serde_json::Value::String(serialize_hex(block))];
        let result: serde_json::Value = self.request("submitblock", params).await?;
        Ok(SubmitBlockOutcome::from_result(&result))
    }

    /// Send `block`, found on the light template `job_id`, with
    /// `submitblocklight`: `block` holds the header and the coinbase only,
    /// and the node adds the transactions it kept for the job. The answer
    /// reads as [`Self::submit_block`]'s.
    ///
    /// The node must still hold the job. BCHN keeps one for an hour on disk
    /// (`-gbtstoretime`) and the last 10 in memory (`-gbtcachesize`), longer
    /// than the 15 minutes a pool job stays open.
    pub async fn submit_block_light(
        &self,
        block: &bitcoin::Block,
        job_id: &str,
    ) -> Result<SubmitBlockOutcome, BitcoindRpcError> {
        let params = vec![
            serde_json::Value::String(serialize_hex(block)),
            serde_json::Value::String(job_id.to_string()),
        ];
        let result: serde_json::Value = self.request("submitblocklight", params).await?;
        Ok(SubmitBlockOutcome::from_result(&result))
    }
}

#[cfg(test)]
mod tests;
