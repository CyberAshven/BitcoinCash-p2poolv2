// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Unknown pool block watch: warns the operator when the Bitcoin Cash best
//! chain contains pool blocks whose share this node does not hold.
//!
//! A pool block carries two mandatory coinbase outputs:
//!
//! - output 0 is a merge-mining v2 commitment (`MergeMiningCommitment::from_output`),
//! - the last output is the 34-byte share commitment (`OP_RETURN OP_PUSHBYTES_32 <hash>`).
//!
//! The coinbase text tag is optional and only groups unknown blocks: the chain
//! line of this node, another chain line, or no tag. A block already stored in
//! `FoundBlocks`, `AcceptedFoundBlocks`, or `OrphanedFoundBlocks` is known.
//!
//! A single unknown block within 14 days is listed without raising an alarm,
//! because an honest share can lose its place on the share chain. Two or more
//! unknown blocks within 14 days raise an alarm: another chain line tells the
//! operator to check the node version, and the same line or no tag warns that
//! somebody may be mining a share chain this node does not see.
//!
//! Nothing here changes share validity, P2P messages, or the store format.

use crate::config::coinbase_tag::tag_chain_line;
use crate::shares::bch_asert::BCH_POW_LIMIT_BITS;
#[cfg(test)]
#[mockall_double::double]
use crate::shares::chain::chain_store_handle::ChainStoreHandle;
#[cfg(not(test))]
use crate::shares::chain::chain_store_handle::ChainStoreHandle;
use crate::shares::merge_mining::MergeMiningCommitment;
use crate::stratum::work::coinbase::is_share_commitment_output;
use crate::stratum::work::coinbase_tag::ShareChainId;
use bitcoin::block::Header;
use bitcoin::consensus::Decodable;
use bitcoin::consensus::encode::VarInt;
use bitcoin::io::{Error as IoError, ErrorKind, Read};
use bitcoin::script::Instruction;
use bitcoin::{BlockHash, Script, Transaction};
use bitcoindrpc::{BitcoindRpcClient, BitcoindRpcError};
use serde::Serialize;
use std::collections::{BTreeSet, HashSet, VecDeque};
use std::sync::RwLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::time::{MissedTickBehavior, interval, timeout};
use tracing::{debug, error, info, warn};

/// How often the worker checks the Bitcoin Cash best chain for new blocks.
pub const SCAN_INTERVAL: Duration = Duration::from_secs(5);

/// How long one lightweight RPC check may wait for the node.
const SCAN_TIMEOUT: Duration = Duration::from_secs(5);

/// How long one raw block read (`getblock <hash> 0`) may wait for the node.
/// Large ABLA blocks (32 MB, or up to 256 MB on scalenet) serialize to 64 MB
/// to 512 MB of hex and can exceed [`SCAN_TIMEOUT`].
const RAW_BLOCK_TIMEOUT: Duration = Duration::from_secs(60);

/// Consecutive transient or timeout failures allowed on one raw block read
/// before skipping that height with a warning so later blocks keep advancing.
const MAX_RAW_BLOCK_RETRIES: u8 = 3;

/// Maximum number of Bitcoin Cash blocks inspected per round.
const BLOCKS_PER_ROUND: usize = 32;

/// Blocks left below the node's tip before inspection so normal share
/// propagation has time to confirm the share.
pub const SCAN_LAG_BLOCKS: u64 = 2;

/// Sliding window for grouping unknown pool blocks, measured against the
/// Bitcoin Cash chain's own header timestamps (14 days in seconds).
pub const WINDOW_SECS: u64 = 14 * 24 * 60 * 60;

/// Minimum unknown pool blocks inside [`WINDOW_SECS`] needed to raise an alarm.
pub const ALARM_THRESHOLD: usize = 2;

/// Maximum unknown pool blocks kept in memory.
const MAX_TRACKED_UNKNOWN_BLOCKS: usize = 4_096;

/// Maximum unknown pool blocks included in API responses.
const MAX_REPORTED_BLOCKS: usize = 100;

/// Maximum blocks rewound when the Bitcoin Cash best chain reorganizes.
const MAX_REORG_REWIND: u64 = 100;

/// Maximum backlog scanned after a long stall or outage.
const MAX_CATCHUP_BLOCKS: u64 = 25_000;

/// Upper bound on deduplicated unknown hashes retained across rounds.
const MAX_SEEN_UNKNOWN_HASHES: usize = 4_096;

/// Grouping of a pool block by its optional coinbase text tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PoolBlockGroup {
    /// Coinbase tag names this node's share chain line.
    SameLine,
    /// Coinbase tag names a different share chain line.
    OtherLine,
    /// Coinbase carries both mandatory outputs without a readable chain line tag.
    NoTag,
}

impl PoolBlockGroup {
    fn label(self) -> &'static str {
        match self {
            PoolBlockGroup::SameLine => "same_line",
            PoolBlockGroup::OtherLine => "other_line",
            PoolBlockGroup::NoTag => "no_tag",
        }
    }
}

/// Classification of a coinbase transaction as a pool block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolBlockClassification {
    /// Which group the optional text tag assigns this block to.
    pub group: PoolBlockGroup,
    /// Optional 6-character chain line parsed from the coinbase tag.
    pub chain_line: Option<String>,
}

/// One pool block on the Bitcoin Cash best chain whose share this node lacks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UnknownPoolBlock {
    /// Bitcoin Cash height of the block.
    pub bitcoin_height: u64,
    /// Bitcoin Cash block hash.
    pub bitcoin_blockhash: BlockHash,
    /// Block header timestamp in Unix seconds.
    pub bitcoin_time: u64,
    /// Group from the optional coinbase tag.
    pub group: PoolBlockGroup,
    /// Optional chain line parsed from the coinbase tag.
    pub chain_line: Option<String>,
}

/// Alarm stage derived from unknown pool blocks within [`WINDOW_SECS`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UnknownPoolBlockStage {
    /// No unknown pool blocks in the last 14 days.
    #[default]
    None,
    /// One unknown pool block in the last 14 days; listed without an alarm.
    Listed,
    /// Two or more unknown blocks, all carrying another share chain line.
    OtherChainLine,
    /// Two or more unknown blocks, with at least one on this line or untagged.
    UnseenShareChain,
}

/// Counts of unknown pool blocks currently inside [`WINDOW_SECS`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct UnknownPoolBlockCounts {
    /// Unknown blocks carrying this node's chain line.
    pub same_line: usize,
    /// Unknown blocks carrying another chain line.
    pub other_line: usize,
    /// Unknown blocks without a readable chain line tag.
    pub no_tag: usize,
}

impl UnknownPoolBlockCounts {
    /// Sum of all groups inside the 14-day window.
    pub fn total(&self) -> usize {
        self.same_line
            .saturating_add(self.other_line)
            .saturating_add(self.no_tag)
    }

    fn increment(&mut self, group: PoolBlockGroup) {
        match group {
            PoolBlockGroup::SameLine => self.same_line = self.same_line.saturating_add(1),
            PoolBlockGroup::OtherLine => self.other_line = self.other_line.saturating_add(1),
            PoolBlockGroup::NoTag => self.no_tag = self.no_tag.saturating_add(1),
        }
    }
}

/// Monotonic counts of distinct unknown pool blocks seen since start.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct UnknownPoolBlockTotals {
    /// Total unknown blocks detected on this node's chain line.
    pub same_line: u64,
    /// Total unknown blocks detected on another chain line.
    pub other_line: u64,
    /// Total unknown blocks detected without a readable chain line tag.
    pub no_tag: u64,
}

impl UnknownPoolBlockTotals {
    fn increment(&mut self, group: PoolBlockGroup) {
        match group {
            PoolBlockGroup::SameLine => self.same_line = self.same_line.saturating_add(1),
            PoolBlockGroup::OtherLine => self.other_line = self.other_line.saturating_add(1),
            PoolBlockGroup::NoTag => self.no_tag = self.no_tag.saturating_add(1),
        }
    }
}

/// Snapshot exposed by `/unknown_pool_blocks`, `/metrics`, and the dashboard.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct UnknownPoolBlockStatus {
    /// Current alarm stage.
    pub stage: UnknownPoolBlockStage,
    /// This node's share chain line, once the worker starts.
    pub chain_line: Option<String>,
    /// Counts within the trailing 14 days of latest observed chain header time.
    pub counts: UnknownPoolBlockCounts,
    /// Total unknown blocks detected since process start.
    pub total_detected: UnknownPoolBlockTotals,
    /// Distinct foreign chain lines seen within the trailing 14 days, sorted.
    pub other_chain_lines: Vec<String>,
    /// Recent unknown blocks, highest Bitcoin Cash height first.
    pub blocks: Vec<UnknownPoolBlock>,
    /// Latest Bitcoin Cash height inspected (can move back on a reorg).
    pub last_checked_height: Option<u64>,
    /// Unix time of the latest completed round.
    pub checked_at: Option<u64>,
    /// Operator message when an alarm stage is active; `None` for `none` and `listed`.
    pub message: Option<String>,
}

static STATUS: RwLock<Option<UnknownPoolBlockStatus>> = RwLock::new(None);

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// Return the latest published unknown pool block status.
pub fn current() -> UnknownPoolBlockStatus {
    STATUS
        .read()
        .ok()
        .and_then(|guard| guard.clone())
        .unwrap_or_default()
}

/// Classify a coinbase transaction as a pool block, returning `None` if either
/// mandatory commitment output is missing or malformed.
pub fn classify_pool_coinbase(
    coinbase: &Transaction,
    our_chain_line: ShareChainId,
) -> Option<PoolBlockClassification> {
    if coinbase.output.len() < 2 {
        return None;
    }
    let first_output = coinbase.output.first()?;
    if MergeMiningCommitment::from_output(first_output).is_err() {
        return None;
    }
    let last_output = coinbase.output.last()?;
    if !is_share_commitment_output(last_output) {
        return None;
    }
    let chain_line = coinbase
        .input
        .first()
        .and_then(|input| extract_chain_line(input.script_sig.as_bytes()));
    match chain_line {
        Some(line) if line.as_bytes() == our_chain_line.as_bytes() => {
            Some(PoolBlockClassification {
                group: PoolBlockGroup::SameLine,
                chain_line: Some(line),
            })
        }
        Some(line) => Some(PoolBlockClassification {
            group: PoolBlockGroup::OtherLine,
            chain_line: Some(line),
        }),
        None => Some(PoolBlockClassification {
            group: PoolBlockGroup::NoTag,
            chain_line: None,
        }),
    }
}

/// Return the first valid chain line push in a coinbase scriptSig after the
/// height push (instruction 0).
fn extract_chain_line(script_sig: &[u8]) -> Option<String> {
    Script::from_bytes(script_sig)
        .instructions()
        .skip(1)
        .find_map(|instruction| match instruction {
            Ok(Instruction::PushBytes(bytes)) => {
                tag_chain_line(bytes.as_bytes()).map(str::to_string)
            }
            _ => None,
        })
}

/// Streaming reader over an ASCII hex slice so large blocks only decode their
/// header, transaction count, and coinbase transaction.
struct HexReader<'a> {
    hex_bytes: &'a [u8],
    offset: usize,
}

impl<'a> HexReader<'a> {
    fn new(hex_text: &'a str) -> Result<Self, String> {
        let hex_bytes = hex_text.as_bytes();
        if hex_bytes.is_empty() {
            return Err("raw block hex is empty".to_string());
        }
        if !hex_bytes.len().is_multiple_of(2) {
            return Err("raw block hex has odd length".to_string());
        }
        Ok(Self {
            hex_bytes,
            offset: 0,
        })
    }

    fn decode_nibble(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            b'A'..=b'F' => Some(byte - b'A' + 10),
            _ => None,
        }
    }
}

impl Read for HexReader<'_> {
    fn read(&mut self, destination: &mut [u8]) -> Result<usize, IoError> {
        let remaining_pairs = (self.hex_bytes.len().saturating_sub(self.offset)) / 2;
        let to_read = destination.len().min(remaining_pairs);
        let mut written = 0;
        while written < to_read {
            let pair_start = self.offset.saturating_add(written.saturating_mul(2));
            let high = Self::decode_nibble(self.hex_bytes[pair_start])
                .ok_or_else(|| IoError::new(ErrorKind::InvalidData, "invalid hex digit"))?;
            let low = Self::decode_nibble(self.hex_bytes[pair_start + 1])
                .ok_or_else(|| IoError::new(ErrorKind::InvalidData, "invalid hex digit"))?;
            destination[written] = (high << 4) | low;
            written += 1;
        }
        self.offset = self.offset.saturating_add(to_read.saturating_mul(2));
        Ok(to_read)
    }
}

/// Decode only the 80-byte header and coinbase transaction from `raw_block_hex`,
/// checking that the decoded header hashes to `expected_hash`.
pub fn decode_block_header_and_coinbase(
    expected_hash: BlockHash,
    raw_block_hex: &str,
) -> Result<(Header, Transaction), String> {
    let mut reader = HexReader::new(raw_block_hex)?;
    let header = Header::consensus_decode(&mut reader)
        .map_err(|error| format!("block {expected_hash} header does not decode: {error}"))?;
    let actual_hash = header.block_hash();
    if actual_hash != expected_hash {
        return Err(format!(
            "block {expected_hash} decoded header hash {actual_hash}"
        ));
    }
    let transaction_count = VarInt::consensus_decode(&mut reader).map_err(|error| {
        format!("block {expected_hash} transaction count does not decode: {error}")
    })?;
    if transaction_count.0 == 0 {
        return Err(format!("block {expected_hash} carries no transactions"));
    }
    // `HexReader` is bounded by the in-memory raw block hex string, so
    // decoding from a finite reader avoids the `bitcoin` crate's 4 MB
    // `MAX_VEC_SIZE` cap (BCH consensus currently caps transactions at 1 MB
    // while ABLA blocks can exceed 32 MB).
    let coinbase = Transaction::consensus_decode_from_finite_reader(&mut reader)
        .map_err(|error| format!("block {expected_hash} coinbase does not decode: {error}"))?;
    Ok((header, coinbase))
}

/// Compute the alarm stage for unknown pool block counts inside the 14-day window.
pub fn stage_of(counts: UnknownPoolBlockCounts) -> UnknownPoolBlockStage {
    let total = counts.total();
    if total == 0 {
        UnknownPoolBlockStage::None
    } else if total < ALARM_THRESHOLD {
        UnknownPoolBlockStage::Listed
    } else if counts.same_line.saturating_add(counts.no_tag) > 0 {
        UnknownPoolBlockStage::UnseenShareChain
    } else {
        UnknownPoolBlockStage::OtherChainLine
    }
}

/// Plain-words operator message for `stage`, or `None` when no alarm is active.
pub fn message_of(
    stage: UnknownPoolBlockStage,
    counts: UnknownPoolBlockCounts,
    other_chain_lines: &[String],
) -> Option<String> {
    let total = counts.total();
    match stage {
        UnknownPoolBlockStage::None | UnknownPoolBlockStage::Listed => None,
        UnknownPoolBlockStage::OtherChainLine => {
            let lines_text = if other_chain_lines.is_empty() {
                "unknown".to_string()
            } else {
                other_chain_lines.join(", ")
            };
            Some(format!(
                "{total} pool blocks in the last 14 days carry another chain line ({lines_text}) \
                 and have no share on this node. Others are mining with other rules; check your \
                 node version."
            ))
        }
        UnknownPoolBlockStage::UnseenShareChain => {
            let mut parts = Vec::with_capacity(3);
            if counts.same_line > 0 {
                parts.push(format!("{} on this chain line", counts.same_line));
            }
            if counts.no_tag > 0 {
                parts.push(format!("{} with no chain line tag", counts.no_tag));
            }
            if counts.other_line > 0 {
                let lines_text = if other_chain_lines.is_empty() {
                    "unknown".to_string()
                } else {
                    other_chain_lines.join(", ")
                };
                parts.push(format!(
                    "{} on another chain line ({lines_text})",
                    counts.other_line
                ));
            }
            let breakdown = parts.join(", ");
            let other_rules_note = if counts.other_line > 0 {
                " Others are also mining with other rules; check your node version."
            } else {
                ""
            };
            Some(format!(
                "{total} pool blocks in the last 14 days have no share on this node ({breakdown}). \
                 Somebody may be mining a share chain this node does not see.{other_rules_note}"
            ))
        }
    }
}

/// Format Prometheus exposition lines for `status`.
pub fn format_exposition(status: &UnknownPoolBlockStatus) -> String {
    let mut output = String::with_capacity(768);
    output.push_str(
        "# HELP unknown_pool_blocks_recent Unknown pool blocks inside the last 14 days of chain time, by tag group\n",
    );
    output.push_str("# TYPE unknown_pool_blocks_recent gauge\n");
    output.push_str(&format!(
        "unknown_pool_blocks_recent{{group=\"{}\"}} {}\n",
        PoolBlockGroup::SameLine.label(),
        status.counts.same_line
    ));
    output.push_str(&format!(
        "unknown_pool_blocks_recent{{group=\"{}\"}} {}\n",
        PoolBlockGroup::OtherLine.label(),
        status.counts.other_line
    ));
    output.push_str(&format!(
        "unknown_pool_blocks_recent{{group=\"{}\"}} {}\n",
        PoolBlockGroup::NoTag.label(),
        status.counts.no_tag
    ));
    output.push_str(
        "# HELP unknown_pool_blocks_total Distinct unknown pool blocks detected since start, by tag group\n",
    );
    output.push_str("# TYPE unknown_pool_blocks_total counter\n");
    output.push_str(&format!(
        "unknown_pool_blocks_total{{group=\"{}\"}} {}\n",
        PoolBlockGroup::SameLine.label(),
        status.total_detected.same_line
    ));
    output.push_str(&format!(
        "unknown_pool_blocks_total{{group=\"{}\"}} {}\n",
        PoolBlockGroup::OtherLine.label(),
        status.total_detected.other_line
    ));
    output.push_str(&format!(
        "unknown_pool_blocks_total{{group=\"{}\"}} {}\n",
        PoolBlockGroup::NoTag.label(),
        status.total_detected.no_tag
    ));
    let alarm_active = u8::from(status.stage >= UnknownPoolBlockStage::OtherChainLine);
    output.push_str(
        "# HELP unknown_pool_blocks_alarm Whether two or more unknown pool blocks appeared within 14 days of chain time\n",
    );
    output.push_str("# TYPE unknown_pool_blocks_alarm gauge\n");
    output.push_str(&format!("unknown_pool_blocks_alarm {alarm_active}\n"));
    output
}

enum BlockFetchOutcome {
    Decoded(Header, Transaction),
    SkippedMinDifficulty,
    SkippedPruned,
    SkippedDecodeError,
    SkippedAfterRetries,
    RetryLater,
}

enum HeightFetchOutcome {
    Hash(BlockHash),
    RetryLater,
    StopRound,
}

/// Background worker that inspects recent Bitcoin Cash best-chain blocks for
/// pool blocks whose share this node does not have.
pub(crate) struct UnknownPoolBlockWatcher {
    client: BitcoindRpcClient,
    store: ChainStoreHandle,
    share_chain_id: ShareChainId,
    skip_min_difficulty: bool,
    publish_global: bool,
    check_timeout: Duration,
    raw_block_timeout: Duration,
    raw_block_failures: Option<(u64, BlockHash, u8)>,
    scan_lag: u64,
    node_silent: bool,
    rpc_error_warned: bool,
    pruned_warned: bool,
    last_tip_hash: Option<BlockHash>,
    last_safe_tip: Option<u64>,
    last_checked: Option<u64>,
    last_checked_hash: Option<BlockHash>,
    checked_history: VecDeque<(u64, BlockHash)>,
    latest_chain_time: u64,
    unknown_blocks: Vec<UnknownPoolBlock>,
    seen_unknown_hashes: HashSet<BlockHash>,
    seen_unknown_order: VecDeque<BlockHash>,
    total_detected: UnknownPoolBlockTotals,
    last_stage: UnknownPoolBlockStage,
    checked_at: Option<u64>,
}

impl UnknownPoolBlockWatcher {
    pub(crate) fn new(
        client: BitcoindRpcClient,
        store: ChainStoreHandle,
        share_chain_id: ShareChainId,
        skip_min_difficulty: bool,
    ) -> Self {
        Self {
            client,
            store,
            share_chain_id,
            skip_min_difficulty,
            publish_global: false,
            check_timeout: SCAN_TIMEOUT,
            raw_block_timeout: RAW_BLOCK_TIMEOUT,
            raw_block_failures: None,
            scan_lag: SCAN_LAG_BLOCKS,
            node_silent: false,
            rpc_error_warned: false,
            pruned_warned: false,
            last_tip_hash: None,
            last_safe_tip: None,
            last_checked: None,
            last_checked_hash: None,
            checked_history: VecDeque::with_capacity(MAX_REORG_REWIND as usize),
            latest_chain_time: 0,
            unknown_blocks: Vec::new(),
            seen_unknown_hashes: HashSet::new(),
            seen_unknown_order: VecDeque::new(),
            total_detected: UnknownPoolBlockTotals::default(),
            last_stage: UnknownPoolBlockStage::None,
            checked_at: None,
        }
    }

    /// Enable publishing snapshots into the process-global status read by the
    /// HTTP API, Prometheus exposition, and dashboard banner.
    pub(crate) fn with_publish_global(mut self, publish_global: bool) -> Self {
        self.publish_global = publish_global;
        self
    }

    #[cfg(test)]
    fn with_check_timeout(mut self, check_timeout: Duration) -> Self {
        self.check_timeout = check_timeout;
        self
    }

    #[cfg(test)]
    fn with_raw_block_timeout(mut self, raw_block_timeout: Duration) -> Self {
        self.raw_block_timeout = raw_block_timeout;
        self
    }

    #[cfg(test)]
    fn with_start_height(mut self, start_height: u64) -> Self {
        self.last_checked = Some(start_height);
        self
    }

    /// Run continuously every [`SCAN_INTERVAL`].
    pub(crate) async fn run(mut self) {
        let mut timer = interval(SCAN_INTERVAL);
        timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            timer.tick().await;
            self.scan_round().await;
        }
    }

    fn node_timed_out(&mut self, check: std::fmt::Arguments<'_>) {
        if self.node_silent {
            debug!("The node timed out {check}");
        } else {
            warn!(
                "The node timed out {check}; unknown pool block checks wait for it and retry \
                 every {SCAN_INTERVAL:?}"
            );
            self.node_silent = true;
        }
    }

    fn node_rpc_failed(&mut self, check: std::fmt::Arguments<'_>, error: &BitcoindRpcError) {
        if self.rpc_error_warned {
            debug!("The node returned an error {check}: {error}");
        } else {
            warn!(
                "The node returned an error {check} ({error}); unknown pool block checks keep \
                 retrying every {SCAN_INTERVAL:?} and log further errors at debug level"
            );
            self.rpc_error_warned = true;
        }
    }

    fn node_answered(&mut self) {
        if self.node_silent || self.rpc_error_warned {
            info!("The node answers unknown pool block checks again");
            self.node_silent = false;
            self.rpc_error_warned = false;
        }
    }

    fn record_checked_height(&mut self, height: u64, block_hash: BlockHash) {
        self.last_checked = Some(height);
        self.last_checked_hash = Some(block_hash);
        if self.checked_history.len() >= MAX_REORG_REWIND as usize {
            self.checked_history.pop_front();
        }
        self.checked_history.push_back((height, block_hash));
    }

    fn reconcile_late_shares(&mut self) -> bool {
        let mut kept = Vec::with_capacity(self.unknown_blocks.len());
        let mut existing = Vec::new();
        let mut changed = false;
        std::mem::swap(&mut existing, &mut self.unknown_blocks);
        for entry in existing {
            match self
                .store
                .has_found_block(entry.bitcoin_height, &entry.bitcoin_blockhash)
            {
                Ok(true) => {
                    changed = true;
                    info!(
                        "Unknown pool block {} at height {} is now known from a share",
                        entry.bitcoin_blockhash, entry.bitcoin_height
                    );
                }
                Ok(false) => kept.push(entry),
                Err(error) => {
                    warn!(
                        "Cannot check store for unknown pool block {} at height {}: {error}",
                        entry.bitcoin_blockhash, entry.bitcoin_height
                    );
                    kept.push(entry);
                }
            }
        }
        self.unknown_blocks = kept;
        changed
    }

    async fn fetch_best_block_hash(&mut self) -> Option<BlockHash> {
        match timeout(self.check_timeout, self.client.get_best_block_hash()).await {
            Ok(Ok(hash_text)) => {
                self.node_answered();
                match hash_text.parse::<BlockHash>() {
                    Ok(block_hash) => Some(block_hash),
                    Err(error) => {
                        debug!("The node reported an unreadable best block {hash_text}: {error}");
                        None
                    }
                }
            }
            Ok(Err(error)) => {
                self.node_rpc_failed(format_args!("reporting its best block"), &error);
                None
            }
            Err(_) => {
                self.node_timed_out(format_args!("reporting its best block"));
                None
            }
        }
    }

    async fn fetch_tip_height(&mut self) -> Option<u64> {
        match timeout(self.check_timeout, self.client.getblockchaininfo()).await {
            Ok(Ok(info)) => {
                self.node_answered();
                info.blocks
            }
            Ok(Err(error)) => {
                self.node_rpc_failed(format_args!("reporting its chain height"), &error);
                None
            }
            Err(_) => {
                self.node_timed_out(format_args!("reporting its chain height"));
                None
            }
        }
    }

    async fn fetch_block_hash(&mut self, height: u64) -> HeightFetchOutcome {
        match timeout(self.check_timeout, self.client.get_block_hash(height)).await {
            Ok(Ok(hash_text)) => {
                self.node_answered();
                match hash_text.parse::<BlockHash>() {
                    Ok(block_hash) => HeightFetchOutcome::Hash(block_hash),
                    Err(error) => {
                        debug!(
                            "The node reported an unreadable block hash {hash_text} at {height}: {error}"
                        );
                        HeightFetchOutcome::RetryLater
                    }
                }
            }
            Ok(Err(error)) if error.is_transient() => {
                debug!("Transient error reading block hash at height {height}: {error}");
                HeightFetchOutcome::RetryLater
            }
            Ok(Err(error)) => {
                debug!("Cannot read block hash at height {height}: {error}");
                HeightFetchOutcome::StopRound
            }
            Err(_) => {
                self.node_timed_out(format_args!("reading block hash at height {height}"));
                HeightFetchOutcome::RetryLater
            }
        }
    }

    async fn fetch_header(&mut self, block_hash: &BlockHash) -> Option<Header> {
        if let Ok(Some(known)) = self.store.get_bch_header(block_hash) {
            return Some(known.header);
        }
        let hash_text = block_hash.to_string();
        match timeout(self.check_timeout, self.client.get_block_header(&hash_text)).await {
            Ok(Ok(header)) => {
                self.node_answered();
                Some(header)
            }
            Ok(Err(error)) => {
                debug!("Cannot read header {block_hash} for pool block watch: {error}");
                None
            }
            Err(_) => {
                self.node_timed_out(format_args!("reading header {block_hash}"));
                None
            }
        }
    }

    fn record_raw_block_failure(
        &mut self,
        height: u64,
        block_hash: BlockHash,
        reason: &str,
    ) -> BlockFetchOutcome {
        let attempts = match self.raw_block_failures {
            Some((prev_height, prev_hash, count))
                if prev_height == height && prev_hash == block_hash =>
            {
                count.saturating_add(1)
            }
            _ => 1,
        };
        if attempts >= MAX_RAW_BLOCK_RETRIES {
            self.raw_block_failures = None;
            warn!(
                "Skipping block {block_hash} at height {height} after {attempts} failed \
                 raw block reads ({reason}); later blocks will still be checked"
            );
            BlockFetchOutcome::SkippedAfterRetries
        } else {
            self.raw_block_failures = Some((height, block_hash, attempts));
            BlockFetchOutcome::RetryLater
        }
    }

    async fn fetch_and_decode_block(
        &mut self,
        height: u64,
        block_hash: BlockHash,
    ) -> BlockFetchOutcome {
        if self.skip_min_difficulty {
            let Some(header) = self.fetch_header(&block_hash).await else {
                return BlockFetchOutcome::RetryLater;
            };
            self.latest_chain_time = self.latest_chain_time.max(u64::from(header.time));
            if header.bits.to_consensus() == BCH_POW_LIMIT_BITS {
                return BlockFetchOutcome::SkippedMinDifficulty;
            }
        }
        let hash_text = block_hash.to_string();
        let raw_hex = match timeout(
            self.raw_block_timeout,
            self.client.get_raw_block_hex(&hash_text),
        )
        .await
        {
            Ok(Ok(raw_hex)) => {
                self.raw_block_failures = None;
                self.node_answered();
                raw_hex
            }
            Ok(Err(error)) if error.is_transient() => {
                debug!("Transient error reading block {block_hash} at height {height}: {error}");
                return self.record_raw_block_failure(height, block_hash, &error.to_string());
            }
            Ok(Err(error)) => {
                self.raw_block_failures = None;
                self.warn_unavailable_block(height, block_hash, &error);
                return BlockFetchOutcome::SkippedPruned;
            }
            Err(_) => {
                self.node_timed_out(format_args!("reading block {block_hash}"));
                return self.record_raw_block_failure(height, block_hash, "timed out");
            }
        };
        match decode_block_header_and_coinbase(block_hash, &raw_hex) {
            Ok((header, coinbase)) => {
                self.latest_chain_time = self.latest_chain_time.max(u64::from(header.time));
                if self.skip_min_difficulty && header.bits.to_consensus() == BCH_POW_LIMIT_BITS {
                    BlockFetchOutcome::SkippedMinDifficulty
                } else {
                    BlockFetchOutcome::Decoded(header, coinbase)
                }
            }
            Err(error) => {
                warn!("Cannot decode block {block_hash} at height {height}: {error}");
                BlockFetchOutcome::SkippedDecodeError
            }
        }
    }

    fn warn_unavailable_block(
        &mut self,
        height: u64,
        block_hash: BlockHash,
        error: &BitcoindRpcError,
    ) {
        if self.pruned_warned {
            debug!("Skipping unavailable block {block_hash} at height {height}: {error}");
        } else {
            warn!(
                "Skipping unavailable block {block_hash} at height {height} ({error}); \
                 further unavailable blocks are logged at debug level"
            );
            self.pruned_warned = true;
        }
    }

    async fn verify_unknown_blocks_on_chain(&mut self, max_height: u64) -> bool {
        let mut candidates = Vec::with_capacity(self.unknown_blocks.len());
        for entry in &self.unknown_blocks {
            if entry.bitcoin_height <= max_height {
                candidates.push((entry.bitcoin_height, entry.bitcoin_blockhash));
            }
        }
        let mut verified = HashSet::with_capacity(candidates.len());
        for (height, block_hash) in candidates {
            match self.fetch_block_hash(height).await {
                HeightFetchOutcome::Hash(actual_hash) if actual_hash == block_hash => {
                    verified.insert((height, block_hash));
                }
                HeightFetchOutcome::Hash(_) => {}
                HeightFetchOutcome::RetryLater | HeightFetchOutcome::StopRound => {
                    return false;
                }
            }
        }
        self.unknown_blocks
            .retain(|entry| verified.contains(&(entry.bitcoin_height, entry.bitcoin_blockhash)));
        true
    }

    async fn rewind_if_reorged(&mut self, safe_tip: u64) -> bool {
        let Some(last_checked) = self.last_checked else {
            return true;
        };
        let check_height = last_checked.min(safe_tip);
        let expected_hash = if check_height == last_checked {
            self.last_checked_hash.or_else(|| {
                self.checked_history
                    .iter()
                    .rev()
                    .find(|(height, _)| *height == check_height)
                    .map(|(_, hash)| *hash)
            })
        } else {
            self.checked_history
                .iter()
                .rev()
                .find(|(height, _)| *height == check_height)
                .map(|(_, hash)| *hash)
        };
        let Some(expected_hash) = expected_hash else {
            if !self.unknown_blocks.is_empty()
                && !self.verify_unknown_blocks_on_chain(check_height).await
            {
                return false;
            }
            if check_height < last_checked {
                info!(
                    "Unknown pool block watch detected a shorter Bitcoin Cash chain; rewinding \
                     from height {last_checked} to {check_height}"
                );
                self.last_checked = Some(check_height);
                self.last_checked_hash = None;
                self.checked_history.clear();
                self.raw_block_failures = None;
            }
            return true;
        };
        let tip_check = match self.fetch_block_hash(check_height).await {
            HeightFetchOutcome::Hash(actual_hash) => actual_hash,
            HeightFetchOutcome::RetryLater | HeightFetchOutcome::StopRound => return false,
        };
        if tip_check == expected_hash {
            if check_height < last_checked {
                info!(
                    "Unknown pool block watch detected a shorter Bitcoin Cash chain; rewinding \
                     from height {last_checked} to {check_height}"
                );
                self.last_checked = Some(check_height);
                self.last_checked_hash = Some(expected_hash);
                self.checked_history
                    .retain(|(height, _)| *height <= check_height);
                self.unknown_blocks
                    .retain(|entry| entry.bitcoin_height <= check_height);
                self.raw_block_failures = None;
            } else {
                self.last_checked_hash = Some(expected_hash);
            }
            return true;
        }
        let mut candidate_height = check_height.saturating_sub(1);
        let mut matched_height = candidate_height;
        let mut new_last_hash = None;
        let mut steps = if check_height == 0 {
            MAX_REORG_REWIND
        } else {
            0u64
        };
        let mut matched = false;
        let mut failed = false;
        while steps < MAX_REORG_REWIND && !matched && !failed {
            let candidate = self
                .checked_history
                .iter()
                .rev()
                .find(|(height, _)| *height == candidate_height)
                .map(|(_, hash)| *hash);
            match candidate {
                None => {
                    steps = MAX_REORG_REWIND;
                }
                Some(saved_hash) => match self.fetch_block_hash(candidate_height).await {
                    HeightFetchOutcome::Hash(actual_hash) if actual_hash == saved_hash => {
                        matched_height = candidate_height;
                        new_last_hash = Some(saved_hash);
                        matched = true;
                    }
                    HeightFetchOutcome::Hash(_) => {
                        if candidate_height == 0 {
                            steps = MAX_REORG_REWIND;
                        } else {
                            candidate_height = candidate_height.saturating_sub(1);
                            steps = steps.saturating_add(1);
                        }
                    }
                    HeightFetchOutcome::RetryLater | HeightFetchOutcome::StopRound => {
                        failed = true;
                    }
                },
            }
        }
        if failed {
            return false;
        }
        if matched {
            info!(
                "Unknown pool block watch detected a Bitcoin Cash reorg; rewinding from height \
                 {last_checked} to {matched_height}"
            );
            self.last_checked = Some(matched_height);
            self.last_checked_hash = new_last_hash;
            self.checked_history
                .retain(|(height, _)| *height <= matched_height);
            self.unknown_blocks
                .retain(|entry| entry.bitcoin_height <= matched_height);
        } else {
            warn!(
                "Unknown pool block watch detected a Bitcoin Cash reorg past verified history; \
                 clearing unverified unknown blocks and rewinding from height {last_checked} to \
                 {candidate_height}"
            );
            self.last_checked = Some(candidate_height);
            self.last_checked_hash = None;
            self.checked_history.clear();
            self.unknown_blocks.clear();
        }
        self.raw_block_failures = None;
        true
    }

    fn insert_seen_unknown_hash(&mut self, block_hash: BlockHash, max_entries: usize) -> bool {
        if !self.seen_unknown_hashes.insert(block_hash) {
            return false;
        }
        self.seen_unknown_order.push_back(block_hash);
        while self.seen_unknown_order.len() > max_entries {
            if let Some(oldest) = self.seen_unknown_order.pop_front() {
                self.seen_unknown_hashes.remove(&oldest);
            }
        }
        true
    }

    fn record_unknown_block(
        &mut self,
        height: u64,
        block_hash: BlockHash,
        bitcoin_time: u64,
        classification: PoolBlockClassification,
    ) {
        let already_tracked = self
            .unknown_blocks
            .iter()
            .any(|entry| entry.bitcoin_height == height && entry.bitcoin_blockhash == block_hash);
        if !already_tracked {
            self.unknown_blocks.push(UnknownPoolBlock {
                bitcoin_height: height,
                bitcoin_blockhash: block_hash,
                bitcoin_time,
                group: classification.group,
                chain_line: classification.chain_line.clone(),
            });
        }
        if self.insert_seen_unknown_hash(block_hash, MAX_SEEN_UNKNOWN_HASHES) {
            self.total_detected.increment(classification.group);
            let line_note = classification.chain_line.as_deref().unwrap_or("none");
            warn!(
                "Unknown pool block {} at height {} (group: {}, chain line: {})",
                block_hash,
                height,
                classification.group.label(),
                line_note
            );
        }
    }

    fn prune_and_cap(&mut self) {
        let latest_time = self.latest_chain_time;
        if latest_time > 0 {
            self.unknown_blocks
                .retain(|entry| latest_time.saturating_sub(entry.bitcoin_time) <= WINDOW_SECS);
        }
        self.unknown_blocks.sort_by(|left, right| {
            right
                .bitcoin_height
                .cmp(&left.bitcoin_height)
                .then_with(|| left.bitcoin_blockhash.cmp(&right.bitcoin_blockhash))
        });
        if self.unknown_blocks.len() > MAX_TRACKED_UNKNOWN_BLOCKS {
            self.unknown_blocks.truncate(MAX_TRACKED_UNKNOWN_BLOCKS);
        }
    }

    /// Build the current status snapshot from this watcher's state.
    pub(crate) fn status(&self) -> UnknownPoolBlockStatus {
        let mut counts = UnknownPoolBlockCounts::default();
        let mut other_lines = BTreeSet::new();
        for entry in &self.unknown_blocks {
            counts.increment(entry.group);
            if entry.group == PoolBlockGroup::OtherLine
                && let Some(line) = &entry.chain_line
            {
                other_lines.insert(line.clone());
            }
        }
        let other_chain_lines: Vec<String> = other_lines.into_iter().collect();
        let stage = stage_of(counts);
        let message = message_of(stage, counts, &other_chain_lines);
        let reported_count = self.unknown_blocks.len().min(MAX_REPORTED_BLOCKS);
        let blocks = self.unknown_blocks[..reported_count].to_vec();
        UnknownPoolBlockStatus {
            stage,
            chain_line: Some(self.share_chain_id.to_string()),
            counts,
            total_detected: self.total_detected,
            other_chain_lines,
            blocks,
            last_checked_height: self.last_checked,
            checked_at: self.checked_at,
            message,
        }
    }

    fn log_stage_change(&mut self, status: &UnknownPoolBlockStatus) {
        if status.stage == self.last_stage {
            return;
        }
        let previous = std::mem::replace(&mut self.last_stage, status.stage);
        let message = status.message.as_deref().unwrap_or_default();
        match status.stage {
            UnknownPoolBlockStage::None | UnknownPoolBlockStage::Listed => {
                if previous >= UnknownPoolBlockStage::OtherChainLine {
                    info!(
                        "Unknown pool block alarm cleared (stage is now {:?}, was {:?})",
                        status.stage, previous
                    );
                }
            }
            UnknownPoolBlockStage::OtherChainLine => {
                warn!("Unknown pool block watch: {message}");
            }
            UnknownPoolBlockStage::UnseenShareChain => {
                error!("Unknown pool block watch: {message}");
            }
        }
    }

    fn publish_status(&mut self) {
        self.prune_and_cap();
        let status = self.status();
        if self.publish_global
            && let Ok(mut stored) = STATUS.write()
        {
            *stored = Some(status.clone());
        }
        self.log_stage_change(&status);
    }

    fn finish_round(&mut self) {
        self.checked_at = Some(now_secs());
        self.publish_status();
    }

    async fn scan_round(&mut self) {
        if !self.store.is_current() {
            return;
        }
        if self.reconcile_late_shares() {
            self.publish_status();
        }
        let Some(best_hash) = self.fetch_best_block_hash().await else {
            return;
        };
        if self.last_tip_hash == Some(best_hash)
            && self.last_checked.is_some()
            && self.last_checked == self.last_safe_tip
        {
            self.finish_round();
            return;
        }
        let Some(tip_height) = self.fetch_tip_height().await else {
            return;
        };
        let safe_tip = tip_height.saturating_sub(self.scan_lag);
        if self.last_tip_hash != Some(best_hash) {
            if let Some(tip_header) = self.fetch_header(&best_hash).await {
                self.latest_chain_time = self.latest_chain_time.max(u64::from(tip_header.time));
            } else if self.node_silent {
                return;
            }
        }
        if self.last_checked.is_none() {
            self.last_checked = Some(safe_tip);
            self.last_checked_hash = None;
            self.last_tip_hash = Some(best_hash);
            self.last_safe_tip = Some(safe_tip);
            self.finish_round();
            return;
        }
        if self.last_tip_hash != Some(best_hash) && !self.rewind_if_reorged(safe_tip).await {
            return;
        }
        if let Some(last_checked) = self.last_checked
            && safe_tip.saturating_sub(last_checked) > MAX_CATCHUP_BLOCKS
        {
            let clamped = safe_tip.saturating_sub(MAX_CATCHUP_BLOCKS);
            warn!(
                "Unknown pool block watch fell behind by {} blocks; resuming at height {clamped}",
                safe_tip.saturating_sub(last_checked)
            );
            self.last_checked = Some(clamped);
            self.last_checked_hash = None;
            self.checked_history.clear();
            self.unknown_blocks.clear();
            self.raw_block_failures = None;
        }
        let mut checked_this_round = 0usize;
        let mut stopped_early = false;
        while checked_this_round < BLOCKS_PER_ROUND && !stopped_early {
            let next_height = self.last_checked.unwrap_or(0).saturating_add(1);
            if next_height > safe_tip {
                checked_this_round = BLOCKS_PER_ROUND;
            } else {
                match self.fetch_block_hash(next_height).await {
                    HeightFetchOutcome::Hash(block_hash) => {
                        match self.store.has_found_block(next_height, &block_hash) {
                            Ok(true) => {
                                if let Ok(Some(known)) = self.store.get_bch_header(&block_hash) {
                                    self.latest_chain_time =
                                        self.latest_chain_time.max(u64::from(known.header.time));
                                }
                                self.record_checked_height(next_height, block_hash);
                            }
                            Ok(false) => {
                                match self.fetch_and_decode_block(next_height, block_hash).await {
                                    BlockFetchOutcome::Decoded(header, coinbase) => {
                                        if let Some(classification) =
                                            classify_pool_coinbase(&coinbase, self.share_chain_id)
                                        {
                                            self.record_unknown_block(
                                                next_height,
                                                block_hash,
                                                u64::from(header.time),
                                                classification,
                                            );
                                        }
                                        self.record_checked_height(next_height, block_hash);
                                    }
                                    BlockFetchOutcome::SkippedMinDifficulty
                                    | BlockFetchOutcome::SkippedPruned
                                    | BlockFetchOutcome::SkippedDecodeError
                                    | BlockFetchOutcome::SkippedAfterRetries => {
                                        self.record_checked_height(next_height, block_hash);
                                    }
                                    BlockFetchOutcome::RetryLater => {
                                        stopped_early = true;
                                    }
                                }
                            }
                            Err(error) => {
                                warn!(
                                    "Cannot check store for block {block_hash} at height {next_height}: {error}"
                                );
                                stopped_early = true;
                            }
                        }
                    }
                    HeightFetchOutcome::RetryLater | HeightFetchOutcome::StopRound => {
                        stopped_early = true;
                    }
                }
                checked_this_round = checked_this_round.saturating_add(1);
            }
        }
        if !stopped_early && self.last_checked == Some(safe_tip) {
            self.last_tip_hash = Some(best_hash);
            self.last_safe_tip = Some(safe_tip);
        }
        self.finish_round();
    }
}

/// Test wrapper for driving the unknown pool block watcher one round at a time
/// against a real regtest node.
#[cfg(feature = "test-utils")]
pub struct TestUnknownPoolBlockWatcher(UnknownPoolBlockWatcher);

#[cfg(feature = "test-utils")]
impl TestUnknownPoolBlockWatcher {
    /// Construct a watcher that keeps its status local to this instance.
    pub fn new(
        client: BitcoindRpcClient,
        store: ChainStoreHandle,
        share_chain_id: ShareChainId,
        skip_min_difficulty: bool,
    ) -> Self {
        Self(UnknownPoolBlockWatcher::new(
            client,
            store,
            share_chain_id,
            skip_min_difficulty,
        ))
    }

    /// Execute one scan round.
    pub async fn scan_round(&mut self) {
        self.0.scan_round().await;
    }

    /// Return this watcher's latest status snapshot.
    pub fn status(&self) -> UnknownPoolBlockStatus {
        self.0.status()
    }
}

#[cfg(test)]
mod tests;
