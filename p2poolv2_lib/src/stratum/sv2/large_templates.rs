// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The Bitcoin Cash large templates extension (`0x4C54`, "LT").
//!
//! Standard Job Declaration was sized for Bitcoin. `DeclareMiningJob` lists
//! at most 65,535 transactions, `ProvideMissingTransactions` names them by
//! `u16` position, and one `ProvideMissingTransactions.Success` must fit one
//! frame (`2^24 - 1` bytes). A Bitcoin Cash template under ABLA can pass
//! all three: its limit has a floor of 32 MB per ten-minute block (3.2 MB
//! per one-minute block after CHIP-2025-03) and grows with no fixed
//! maximum. The extension lets a Full-Template
//! declaration carry any template the block size limit allows, without
//! changing a standard message:
//!
//! - `DeclareMiningJob.Transactions` (`0x01`, client to node) sends the
//!   declared transaction ids in pages before the `DeclareMiningJob` with the
//!   same request id; the declared list is every page in order, then the core
//!   message's list.
//! - `ProvideMissingTransactions.Positions` (`0x02`, node to client) asks for
//!   transactions by `u32` position in the whole list, at most 65,535 at a
//!   time.
//! - On a connection that negotiated the extension, a client answers either
//!   request with the longest prefix of the asked transactions that fits one
//!   frame, and the node asks again for the rest.
//!
//! Template Distribution has the same limits: one
//! `RequestTransactionData.Success` lists at most 65,535 transactions and
//! must fit one frame. A Template Provider that grants the extension pushes
//! every template's transactions after its `NewTemplate`, so the client never
//! asks:
//!
//! - `RequestTransactionData.Transactions` (`0x03`, provider to client) is one
//!   page of a template's transactions, in order; the core
//!   `RequestTransactionData.Success` carries the rest and ends the push.
//! - `RequestTransactionData.Kept` (`0x04`, provider to client) starts a
//!   delta: a bitmap of the base template's transactions this template keeps
//!   ([`kept_entries`]). The pages and the Success then carry the added
//!   transactions, and the list is the kept and the added ones in CTOR.
//!
//! A coinbase may reach Bitcoin Cash's `max_coinbase_size` (1,000,000 bytes
//! today), while every core coinbase field is a `B0_64K`. The extension
//! carries a larger one in chunks ([`split_chunks`]), each before the core
//! message that ends its sequence and carries the tail:
//!
//! - `DeclareMiningJob.CoinbaseSuffix` (`0x05`, client to node) before
//!   `DeclareMiningJob`;
//! - `SetCustomMiningJob.CoinbaseOutputs` (`0x06`, client to node, channel
//!   bit set) before `SetCustomMiningJob`;
//! - `NewExtendedMiningJob.CoinbaseSuffix` (`0x07`, node to client, channel
//!   bit set) before `NewExtendedMiningJob`;
//! - `SubmitSolution.CoinbaseTx` (`0x08`, client to Template Provider) before
//!   `SubmitSolution`;
//! - `AllocateMiningJobToken.CoinbaseOutputs` (`0x0A`, node to client)
//!   before `AllocateMiningJobToken.Success`.
//!
//! `TemplateLimits` (`0x09`, Template Provider to client) carries the
//! consensus bounds of one template. A receiver buffers chunks in
//! [`ChunkSequences`], which enforces the chunking rules of
//! CHIP-2026-12: no empty chunk, at most [`coinbase_chunk_cap`] chunks per
//! sequence, at most a set number of open sequences, and a rebuilt size
//! checked against `max_coinbase_size` before it is buffered.
//!
//! The design is shared with Knuth's client and Template Provider
//! (`docs/architecture/sv2-large-templates-extension.md`).

use super::session::encode_extension_frame;
use super::template_distribution::ProvidedTemplate;
use crate::stratum::work::block_template::BlockTemplate;
use binary_sv2::{B016M, Deserialize, GetSize, Seq064K, Serialize, U256};
use std::collections::{HashMap, VecDeque};
use std::hash::Hash;

/// The extension's `extension_type`.
pub const LARGE_TEMPLATES_EXTENSION: u16 = 0x4C54;
/// `DeclareMiningJob.Transactions`: a page of declared transaction ids.
pub const DECLARE_MINING_JOB_TRANSACTIONS: u8 = 0x01;
/// `ProvideMissingTransactions.Positions`: a request by `u32` position.
pub const PROVIDE_MISSING_TRANSACTIONS_POSITIONS: u8 = 0x02;
/// `RequestTransactionData.Transactions`: a page of a template's
/// transactions, pushed by a Template Provider.
pub const REQUEST_TRANSACTION_DATA_TRANSACTIONS: u8 = 0x03;
/// `RequestTransactionData.Kept`: the base template's transactions a pushed
/// delta keeps.
pub const REQUEST_TRANSACTION_DATA_KEPT: u8 = 0x04;

/// `DeclareMiningJob.CoinbaseSuffix`: a chunk of a declared coinbase suffix.
pub const DECLARE_MINING_JOB_COINBASE_SUFFIX: u8 = 0x05;
/// `SetCustomMiningJob.CoinbaseOutputs`: a chunk of a custom job's outputs.
pub const SET_CUSTOM_MINING_JOB_COINBASE_OUTPUTS: u8 = 0x06;
/// `NewExtendedMiningJob.CoinbaseSuffix`: a chunk of an extended job's suffix.
pub const NEW_EXTENDED_MINING_JOB_COINBASE_SUFFIX: u8 = 0x07;
/// `SubmitSolution.CoinbaseTx`: a chunk of a winning coinbase.
pub const SUBMIT_SOLUTION_COINBASE_TX: u8 = 0x08;
/// `TemplateLimits`: the consensus bounds of one template.
pub const TEMPLATE_LIMITS: u8 = 0x09;
/// `AllocateMiningJobToken.CoinbaseOutputs`: a chunk of a token's outputs.
pub const ALLOCATE_MINING_JOB_TOKEN_COINBASE_OUTPUTS: u8 = 0x0A;

/// Most transaction ids in one page, and most positions in one request:
/// what a `SEQ0_64K` holds.
pub const MAX_IDS_PER_MESSAGE: usize = 65_535;

/// Most bytes a core coinbase field carries: a `B0_64K`. A field this size
/// or smaller travels with no chunk, byte for byte core Stratum V2.
pub const MAX_CORE_FIELD: usize = 65_535;

/// Largest frame payload: a `U24` length.
pub const MAX_FRAME_PAYLOAD: usize = (1 << 24) - 1;

/// Bytes of a `B0_16M` length prefix.
const B016M_PREFIX: usize = 3;

/// The fewest pages or chunks a sequence may always hold, whatever the
/// bounds, so a small bound never refuses a short sequence.
const MIN_SEQUENCE_CAP: u64 = 16;

/// Open coinbase sequences one connection may hold for `0x05` (counted with
/// `0x01` pages), `0x06`, `0x0A` and `0x5052` `0x07`.
pub const MAX_OPEN_COINBASE_SEQUENCES: usize = 8;

/// Open `0x08` sequences a Template Provider holds per connection: the
/// active template and the ones competing for the tip.
pub const MAX_OPEN_SOLUTION_SEQUENCES: usize = 4;

/// Bitcoin Cash's largest transaction, and its largest coinbase, since the
/// 2018 upgrade: 1,000,000 bytes. A bound of today's consensus, used only
/// where no Template Provider sent `TemplateLimits` for a template and the
/// Node API reports none.
pub const CHAIN_MAX_TX_SIZE: u64 = 1_000_000;

/// The most `0x01` pages one declaration may send:
/// `max(16, ceil(floor(size_limit / min_tx_size) / 65535) + 1)`.
pub fn page_cap(size_limit: u64, min_tx_size: u64) -> usize {
    let transactions = size_limit / min_tx_size.max(1);
    let cap = transactions
        .div_ceil(MAX_IDS_PER_MESSAGE as u64)
        .saturating_add(1)
        .max(MIN_SEQUENCE_CAP);
    usize::try_from(cap).unwrap_or(usize::MAX)
}

/// The most chunks one coinbase sequence may send:
/// `max(16, ceil(max_coinbase_size / 65535) + 1)`.
pub fn coinbase_chunk_cap(max_coinbase_size: u64) -> usize {
    let cap = max_coinbase_size
        .div_ceil(MAX_CORE_FIELD as u64)
        .saturating_add(1)
        .max(MIN_SEQUENCE_CAP);
    usize::try_from(cap).unwrap_or(usize::MAX)
}

/// The chunks and the tail that `field` travels as, for a chunk message
/// whose fields before the `B0_16M` chunk take `key_bytes`.
///
/// A field of at most 65,535 bytes sends no chunk: it is all tail. A larger
/// one sends chunks as large as one frame takes until at most 65,535 bytes
/// are left, and those are the tail the core message carries. Every chunk is
/// therefore more than 65,535 bytes, and a sequence never passes
/// [`coinbase_chunk_cap`] of its own size.
pub fn split_chunks(field: &[u8], key_bytes: usize) -> (Vec<&[u8]>, &[u8]) {
    if field.len() <= MAX_CORE_FIELD {
        return (Vec::new(), field);
    }
    let max_chunk = MAX_FRAME_PAYLOAD - key_bytes - B016M_PREFIX;
    let mut chunks = Vec::with_capacity(field.len() / max_chunk + 1);
    let mut rest = field;
    while rest.len() > MAX_CORE_FIELD {
        let (chunk, tail) = rest.split_at(rest.len().min(max_chunk));
        chunks.push(chunk);
        rest = tail;
    }
    (chunks, rest)
}

/// The consensus bounds of one template, from `TemplateLimits` (`0x09`),
/// the Node API, or today's chain constants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConsensusBounds {
    /// The block size limit of the template (`size_limit`).
    pub block_size_limit: u64,
    /// The largest transaction (`max_tx_size`).
    pub max_tx_size: u64,
    /// The largest coinbase (`max_coinbase_size`).
    pub max_coinbase_size: u64,
    /// The smallest transaction (`min_tx_size`).
    pub min_tx_size: u64,
}

impl ConsensusBounds {
    /// The bounds of a template whose only reported bound is its block size
    /// limit: today's transaction limits, which no node reports over
    /// `getblocktemplate`.
    pub fn with_size_limit(block_size_limit: u64) -> Self {
        Self {
            block_size_limit,
            max_tx_size: CHAIN_MAX_TX_SIZE.min(block_size_limit),
            max_coinbase_size: CHAIN_MAX_TX_SIZE.min(block_size_limit),
            min_tx_size: MIN_TRANSACTION_SIZE,
        }
    }

    /// The bounds of `template`: those its Template Provider sent in
    /// `TemplateLimits`, or else its size limit with today's transaction
    /// limits ([`Self::with_size_limit`]).
    pub fn of_template(template: &BlockTemplate) -> Self {
        template
            .provided
            .as_ref()
            .and_then(ProvidedTemplate::bounds)
            .unwrap_or_else(|| Self::with_size_limit(template.sizelimit))
    }

    /// The most transactions a block within these bounds can hold, and so
    /// the most a declaration may list: `floor(size_limit / min_tx_size)`.
    pub fn max_transactions(&self) -> usize {
        usize::try_from(self.block_size_limit / self.min_tx_size.max(1)).unwrap_or(usize::MAX)
    }

    /// The bounds `limits` carries, when they are valid (CHIP-2026-12,
    /// `0x09` rule 3): no bound is zero, neither the largest transaction nor
    /// the largest coinbase is above the block size limit, and the smallest
    /// transaction is neither above the largest transaction nor above the
    /// largest coinbase.
    pub fn from_template_limits(limits: &TemplateLimits) -> Result<Self, String> {
        let bounds = Self {
            block_size_limit: limits.block_size_limit,
            max_tx_size: limits.max_tx_size,
            max_coinbase_size: limits.max_coinbase_size,
            min_tx_size: u64::from(limits.min_tx_size),
        };
        if bounds.block_size_limit == 0
            || bounds.max_tx_size == 0
            || bounds.max_coinbase_size == 0
            || bounds.min_tx_size == 0
        {
            return Err(format!(
                "TemplateLimits for template {} has a zero bound",
                limits.template_id
            ));
        }
        if bounds.max_tx_size > bounds.block_size_limit
            || bounds.max_coinbase_size > bounds.block_size_limit
        {
            return Err(format!(
                "TemplateLimits for template {} allows a transaction or coinbase above its block size limit",
                limits.template_id
            ));
        }
        if bounds.min_tx_size > bounds.max_tx_size || bounds.min_tx_size > bounds.max_coinbase_size
        {
            return Err(format!(
                "TemplateLimits for template {} has a smallest transaction above its largest",
                limits.template_id
            ));
        }
        Ok(bounds)
    }
}

/// Bitcoin Cash's smallest transaction since Upgrade 9, in bytes (BCHN's
/// `MIN_TX_SIZE_UPGRADE9`): `min_tx_size` where no Template Provider sent
/// `TemplateLimits`.
pub const MIN_TRANSACTION_SIZE: u64 = 65;

/// `DeclareMiningJob.Transactions` (`0x01`).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct DeclareMiningJobTransactions<'decoder> {
    /// The request id of the `DeclareMiningJob` the page belongs to.
    pub request_id: u32,
    /// Transaction ids, in the template's order (CTOR on Bitcoin Cash).
    pub txid_list: Seq064K<'decoder, U256<'decoder>>,
}

/// `ProvideMissingTransactions.Positions` (`0x02`).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct ProvideMissingTransactionsPositions<'decoder> {
    /// The declaration's request id.
    pub request_id: u32,
    /// 0-based positions in the whole declared list, pages first, the
    /// coinbase not counted.
    pub unknown_tx_position_list: Seq064K<'decoder, u32>,
}

/// `RequestTransactionData.Transactions` (`0x03`).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct RequestTransactionDataTransactions<'decoder> {
    /// The template the page belongs to.
    pub template_id: u64,
    /// Serialized transactions, in the order the push gives them.
    pub transaction_list: Seq064K<'decoder, B016M<'decoder>>,
}

/// `RequestTransactionData.Kept` (`0x04`).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct RequestTransactionDataKept<'decoder> {
    /// The template the delta builds.
    pub template_id: u64,
    /// The last template whose transactions were pushed complete on the
    /// connection.
    pub base_template_id: u64,
    /// One bit per base transaction, in block order without the coinbase
    /// ([`kept_entries`]).
    pub kept: B016M<'decoder>,
}

/// `DeclareMiningJob.CoinbaseSuffix` (`0x05`).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct DeclareMiningJobCoinbaseSuffix<'decoder> {
    /// The request id of the `DeclareMiningJob` the chunk belongs to.
    pub request_id: u32,
    /// Bytes of the declared coinbase suffix, in order.
    pub coinbase_tx_suffix_chunk: B016M<'decoder>,
}

/// `SetCustomMiningJob.CoinbaseOutputs` (`0x06`, channel bit set).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct SetCustomMiningJobCoinbaseOutputs<'decoder> {
    /// The extended channel of the `SetCustomMiningJob`.
    pub channel_id: u32,
    /// The request id of the `SetCustomMiningJob`.
    pub request_id: u32,
    /// Bytes of the serialized outputs, the `CompactSize` count first.
    pub coinbase_tx_outputs_chunk: B016M<'decoder>,
}

/// `NewExtendedMiningJob.CoinbaseSuffix` (`0x07`, channel bit set).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct NewExtendedMiningJobCoinbaseSuffix<'decoder> {
    /// The extended channel of the `NewExtendedMiningJob`.
    pub channel_id: u32,
    /// The job id of the `NewExtendedMiningJob`.
    pub job_id: u32,
    /// Bytes of the job's coinbase suffix, in order.
    pub coinbase_tx_suffix_chunk: B016M<'decoder>,
}

/// `SubmitSolution.CoinbaseTx` (`0x08`).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct SubmitSolutionCoinbaseTx<'decoder> {
    /// The template of the `SubmitSolution`.
    pub template_id: u64,
    /// Bytes of the serialized winning coinbase, in order.
    pub coinbase_tx_chunk: B016M<'decoder>,
}

/// Bytes of a `TemplateLimits` payload: four `U64` and one `U32`.
pub const TEMPLATE_LIMITS_SIZE: usize = 36;

/// `TemplateLimits` (`0x09`): a fixed 36-byte payload.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct TemplateLimits {
    /// The template the bounds are for.
    pub template_id: u64,
    /// Its block size limit (`size_limit`).
    pub block_size_limit: u64,
    /// The largest transaction it may hold.
    pub max_tx_size: u64,
    /// The largest coinbase it may hold.
    pub max_coinbase_size: u64,
    /// The smallest transaction it may hold.
    pub min_tx_size: u32,
}

/// `AllocateMiningJobToken.CoinbaseOutputs` (`0x0A`).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct AllocateMiningJobTokenCoinbaseOutputs<'decoder> {
    /// The request id of the `AllocateMiningJobToken.Success`.
    pub request_id: u32,
    /// Bytes of the serialized outputs, the `CompactSize` count first.
    pub coinbase_tx_outputs_chunk: B016M<'decoder>,
}

/// One frame of extension `0x4C54` for `message`.
pub(crate) fn large_templates_frame<T: Serialize + GetSize>(
    message_type: u8,
    channel_message: bool,
    message: T,
) -> Result<Vec<u8>, String> {
    let payload = binary_sv2::to_bytes(message).map_err(|error| format!("{error:?}"))?;
    encode_extension_frame(
        LARGE_TEMPLATES_EXTENSION,
        message_type,
        channel_message,
        &payload,
    )
}

/// The chunk frames `field` sends ahead of its core message, and the tail
/// that message carries. `key_bytes` are the bytes of the chunk message's
/// fields before its chunk; `frame` builds one chunk's frame.
pub(crate) fn chunk_frames<'field>(
    field: &'field [u8],
    key_bytes: usize,
    mut frame: impl FnMut(B016M<'field>) -> Result<Vec<u8>, String>,
) -> Result<(Vec<Vec<u8>>, &'field [u8]), String> {
    let (chunks, tail) = split_chunks(field, key_bytes);
    let frames = chunks
        .into_iter()
        .map(|chunk| frame(B016M::new(chunk).map_err(|error| format!("{error:?}"))?))
        .collect::<Result<Vec<_>, String>>()?;
    Ok((frames, tail))
}

/// One open sequence of chunks.
#[derive(Debug, Default)]
struct OpenSequence {
    bytes: Vec<u8>,
    chunks: usize,
}

/// Keys whose ending message a [`ChunkSequences`] remembers, so a chunk sent
/// after it closes the connection (Chunking Rules, rule 7). Keys are request
/// or job ids that a peer does not reuse while they are this recent.
const ENDED_KEYS: usize = 64;

/// Chunks received for the open sequences of one chunk message, by key,
/// until the message that ends each one takes them ([`Self::take`]).
///
/// [`Self::add`] enforces the receiver's chunking rules; an error closes the
/// connection.
#[derive(Debug)]
pub(crate) struct ChunkSequences<K> {
    open: HashMap<K, OpenSequence>,
    max_open: usize,
    /// The latest [`ENDED_KEYS`] keys whose ending message came, oldest
    /// first.
    ended: VecDeque<K>,
}

impl<K: Eq + Hash + Copy + std::fmt::Debug> ChunkSequences<K> {
    /// No open sequence; at most `max_open` at once.
    pub(crate) fn new(max_open: usize) -> Self {
        Self {
            open: HashMap::new(),
            max_open,
            ended: VecDeque::with_capacity(ENDED_KEYS),
        }
    }

    /// Whether the ending message of `key` came recently, so a chunk for it
    /// is out of order.
    pub(crate) fn ended(&self, key: &K) -> bool {
        self.ended.contains(key)
    }

    /// Whether a sequence for `key` is open.
    pub(crate) fn contains(&self, key: &K) -> bool {
        self.open.contains_key(key)
    }

    /// The keys of the open sequences.
    pub(crate) fn keys(&self) -> impl Iterator<Item = &K> {
        self.open.keys()
    }

    /// Add `chunk` to the sequence for `key`.
    ///
    /// An empty chunk is an error, and so is a chunk for a key whose ending
    /// message came ([`Self::ended`]), a new key past `max_open` open
    /// sequences (`may_open` is false when other chunk messages counted with
    /// these already use the room), a sequence past `cap` chunks, or bytes
    /// past `max_bytes`, which is checked before the chunk is kept.
    pub(crate) fn add(
        &mut self,
        key: K,
        chunk: &[u8],
        cap: usize,
        max_bytes: u64,
        may_open: bool,
    ) -> Result<(), String> {
        if chunk.is_empty() {
            return Err(format!("empty chunk for {key:?}"));
        }
        if self.ended(&key) {
            return Err(format!("chunk for {key:?} after its ending message"));
        }
        if !self.open.contains_key(&key) && (!may_open || self.open.len() >= self.max_open) {
            return Err(format!("chunk for {key:?} past the open sequence limit"));
        }
        let sequence = self.open.entry(key).or_default();
        if sequence.chunks >= cap {
            return Err(format!("chunk for {key:?} past the {cap}-chunk limit"));
        }
        let size = (sequence.bytes.len() + chunk.len()) as u64;
        if size > max_bytes {
            return Err(format!(
                "chunks for {key:?} reach {size} bytes, past the {max_bytes}-byte limit"
            ));
        }
        sequence.bytes.extend_from_slice(chunk);
        sequence.chunks += 1;
        Ok(())
    }

    /// The bytes of the sequence for `key`, which its ending message ends:
    /// empty when none was sent. From then on a chunk for `key` is an error
    /// ([`Self::ended`]).
    pub(crate) fn take(&mut self, key: &K) -> Vec<u8> {
        if !self.ended(key) {
            if self.ended.len() == ENDED_KEYS {
                self.ended.pop_front();
            }
            self.ended.push_back(*key);
        }
        self.open
            .remove(key)
            .map(|sequence| sequence.bytes)
            .unwrap_or_default()
    }
}

/// `chunks` followed by `tail`, the field a chunked message rebuilds,
/// refused past `max_bytes`.
pub(crate) fn rebuilt_field(
    mut chunks: Vec<u8>,
    tail: &[u8],
    max_bytes: u64,
) -> Result<Vec<u8>, String> {
    let size = (chunks.len() + tail.len()) as u64;
    if size > max_bytes {
        return Err(format!(
            "rebuilt coinbase field of {size} bytes is past the {max_bytes}-byte limit"
        ));
    }
    chunks.extend_from_slice(tail);
    Ok(chunks)
}

/// The entries of `base` that a `RequestTransactionData.Kept` bitmap keeps,
/// in order.
///
/// Bit `i`, `(kept[i / 8] >> (i % 8)) & 1`, keeps `base[i]`. The bitmap is
/// exactly `ceil(base.len() / 8)` bytes, and the unused high bits of its last
/// byte are clear; any other bitmap is an error.
pub fn kept_entries<T: Clone>(base: &[T], kept: &[u8]) -> Result<Vec<T>, String> {
    if kept.len() != base.len().div_ceil(8) {
        return Err(format!(
            "kept bitmap of {} bytes for a base of {} transactions",
            kept.len(),
            base.len()
        ));
    }
    let used_bits = base.len() % 8;
    if used_bits != 0 && kept.last().is_some_and(|last| *last >> used_bits != 0) {
        return Err("kept bitmap sets bits past the base".to_string());
    }
    let count = kept
        .iter()
        .map(|byte| byte.count_ones() as usize)
        .sum::<usize>();
    let mut entries = Vec::with_capacity(count);
    entries.extend(
        base.iter()
            .enumerate()
            .filter(|(index, _)| (kept[index / 8] >> (index % 8)) & 1 == 1)
            .map(|(_, entry)| entry.clone()),
    );
    Ok(entries)
}

/// A `ProvideMissingTransactions.Positions` frame asking for the
/// `count` transactions from `start`.
pub(crate) fn positions_frame(
    request_id: u32,
    start: usize,
    count: usize,
) -> Result<Vec<u8>, String> {
    let positions = (start..start + count)
        .map(|position| {
            u32::try_from(position).map_err(|_| "declared position past u32".to_string())
        })
        .collect::<Result<Vec<_>, String>>()?;
    let payload = binary_sv2::to_bytes(ProvideMissingTransactionsPositions {
        request_id,
        unknown_tx_position_list: Seq064K::new(positions).map_err(|error| format!("{error:?}"))?,
    })
    .map_err(|error| format!("{error:?}"))?;
    encode_extension_frame(
        LARGE_TEMPLATES_EXTENSION,
        PROVIDE_MISSING_TRANSACTIONS_POSITIONS,
        false,
        &payload,
    )
}

#[cfg(test)]
mod tests;
