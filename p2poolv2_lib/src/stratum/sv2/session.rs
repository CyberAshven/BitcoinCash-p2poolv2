// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! One Stratum V2 connection and the job registry it shares with the others.
//!
//! A Job Declaration connection and a Mining connection are separate TCP
//! sessions. The registry is what lets a token allocated on the first be
//! presented on the second. A token belongs to the connection that
//! allocated it: it counts towards that connection's limit and leaves the
//! registry when the connection ends.

use super::custom_job::declared_leaves;
use super::large_templates::{
    ALLOCATE_MINING_JOB_TOKEN_COINBASE_OUTPUTS, AllocateMiningJobTokenCoinbaseOutputs,
    ChunkSequences, ConsensusBounds, DECLARE_MINING_JOB_COINBASE_SUFFIX,
    DECLARE_MINING_JOB_TRANSACTIONS, DeclareMiningJobCoinbaseSuffix, DeclareMiningJobTransactions,
    LARGE_TEMPLATES_EXTENSION, MAX_CORE_FIELD, MAX_IDS_PER_MESSAGE, MAX_OPEN_COINBASE_SEQUENCES,
    chunk_frames, coinbase_chunk_cap, large_templates_frame, page_cap, positions_frame,
    rebuilt_field,
};
use super::payout_outputs::{
    INVALID_MINING_JOB_TOKEN, PAYOUT_OUTPUTS_UNAVAILABLE, PayoutIdentity, REQUEST_PAYOUT_OUTPUTS,
    RequestPayoutOutputs, VERIFY_RATE_LIMITED, VerifyPayoutOutputs, answer_frame,
    check_request_strings, prepare_payout_outputs, stale_frame, verify_answer_frame,
    verify_payout_outputs,
};
use super::printable::check_printable;
use super::sort_ctor;
use crate::accounting::payout::AnchorWeights;
use crate::shares::auxpow::Disclosure;
use crate::shares::merge_mining::MergeMiningCommitment;
use crate::stratum::merge_disclosure::{
    EXTENSIONS_NEGOTIATION, ExtensionIds, REQUEST_EXTENSIONS_ERROR,
    extensions_required_error_payload,
};
use crate::stratum::parse_password::{
    log_unknown_options, parse_miner_coinbase_limit, parse_miner_donation,
    parse_miner_payout_level, split_user_identity,
};
use crate::stratum::work::coinbase::{EXTRANONCE_SEPARATOR, declared_reservation_outputs};
use crate::stratum::work::coinbase_tag::ShareChainId;
use crate::stratum::work::gbt::{compute_merkle_branches, compute_merkle_root_from_branches};
use crate::stratum::work::prepared_notify::PreparedNotifyParams;
use crate::utils::time_provider::{SystemTimeProvider, TimeProvider};
use binary_sv2::{B064K, B0255, Deserialize, Seq064K, Str0255};
use bitcoin::block::{Header, Version};
use bitcoin::consensus::{deserialize, serialize};
use bitcoin::hashes::Hash;
use bitcoin::secp256k1::rand::random;
use bitcoin::{Block, BlockHash, CompactTarget, Target, Transaction, TxMerkleNode, TxOut};
use codec_sv2::{Decoded, Decoder, Encoder};
use common_messages_sv2::{
    MESSAGE_TYPE_SETUP_CONNECTION, MESSAGE_TYPE_SETUP_CONNECTION_ERROR,
    MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS, Protocol, SetupConnection, SetupConnectionError,
    SetupConnectionSuccess, has_declare_tx_data, has_work_selection,
};
use framing_sv2::framing::MessageFrame;
#[cfg(test)]
use framing_sv2::framing::SerializedFrame;
use framing_sv2::header::Header as FrameHeader;
use job_declaration_sv2::{
    AllocateMiningJobToken, AllocateMiningJobTokenSuccess, DeclareMiningJob, DeclareMiningJobError,
    DeclareMiningJobSuccess, ERROR_CODE_DECLARE_MINING_JOB_INVALID_JOB,
    ERROR_CODE_DECLARE_MINING_JOB_INVALID_MINING_JOB_TOKEN, MESSAGE_TYPE_ALLOCATE_MINING_JOB_TOKEN,
    MESSAGE_TYPE_ALLOCATE_MINING_JOB_TOKEN_SUCCESS, MESSAGE_TYPE_DECLARE_MINING_JOB,
    MESSAGE_TYPE_DECLARE_MINING_JOB_ERROR, MESSAGE_TYPE_DECLARE_MINING_JOB_SUCCESS,
    MESSAGE_TYPE_PROVIDE_MISSING_TRANSACTIONS, MESSAGE_TYPE_PROVIDE_MISSING_TRANSACTIONS_SUCCESS,
    MESSAGE_TYPE_PUSH_SOLUTION, ProvideMissingTransactions, ProvideMissingTransactionsSuccess,
    PushSolution,
};
use mining_sv2::{
    MESSAGE_TYPE_CLOSE_CHANNEL, MESSAGE_TYPE_MINING_SET_NEW_PREV_HASH,
    MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB, MESSAGE_TYPE_NEW_MINING_JOB,
    MESSAGE_TYPE_SET_CUSTOM_MINING_JOB, MESSAGE_TYPE_SET_CUSTOM_MINING_JOB_ERROR,
    MESSAGE_TYPE_SET_CUSTOM_MINING_JOB_SUCCESS, MESSAGE_TYPE_SET_TARGET,
    MESSAGE_TYPE_SUBMIT_SHARES_ERROR, MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED,
    MESSAGE_TYPE_SUBMIT_SHARES_STANDARD, MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS,
    MESSAGE_TYPE_UPDATE_CHANNEL, MESSAGE_TYPE_UPDATE_CHANNEL_ERROR, SetCustomMiningJob,
    SetCustomMiningJobError,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::{Duration, Instant};
use tracing::{debug, warn};

const PROTOCOL_VERSION: u16 = 2;
/// The error a declaration whose coinbase the node refuses gets, as
/// Pickaxe's pool sends it: here, token leaves that are missing, not
/// canonical, or do not make output 0's root.
const INVALID_COINBASE_TX: &str = "invalid-coinbase-tx";
const WORK_SELECTION_FLAG: u32 = 0b10;
/// `SetupConnection` flag `DECLARE_TX_DATA` of the Job Declaration
/// Protocol: the client reveals its transactions (Full-Template mode).
const DECLARE_TX_DATA_FLAG: u32 = 0b1;
/// Job tokens one connection may hold. A client that allocates a token
/// ahead of each job leaves one unused whenever the share chain moves
/// first, and an unused token only ages out ([`TOKEN_LIFETIME`]). So at
/// this many the connection's oldest open token is dropped for the new
/// one, or its oldest of any state when none is open. The connection is
/// not closed.
const MAX_SESSION_JOB_TOKENS: usize = 64;
/// Job tokens the registry holds for all connections, a bound on its
/// memory: 64 connections' worth. An allocation past it takes the place of a
/// token of a connection that holds the most
/// (`JobRegistry::drop_token_for`). An open token holds an `Arc` to the
/// prepared template it was allocated on and an identity; declared
/// transactions are bounded separately (`JobRegistry::declared_byte_limit`).
const MAX_JOB_TOKENS: usize = 4096;
const TOKEN_LIFETIME: Duration = Duration::from_secs(120);
/// The least declared transaction memory a registry allows: twice the
/// 32 MB floor of a ten-minute Bitcoin Cash block's size limit, to the next
/// MiB power (twenty one-minute blocks at their 3.2 MB floor).
const DECLARED_TRANSACTION_BYTES_FLOOR: usize = 64 * 1024 * 1024;
/// Blocks' worth of declared transactions a registry may hold, at the
/// published template's size limit, when that is above the floor.
const DECLARED_TEMPLATES: usize = 2;
/// Declarations one connection remembers after their token left the registry
/// while they waited for transactions, as it may hold eight pending
/// declarations. The transactions of a remembered one get
/// `DeclareMiningJob.Error`; the connection stays up.
const MAX_DROPPED_DECLARATIONS: usize = 8;
/// Open tokens one connection may hold requested payout outputs for, as it
/// may hold eight pending declarations. A client asks once per job, just
/// before declaring it, so a ninth is not following the extension.
const MAX_PAYOUT_SETS: usize = 8;
/// `VerifyPayoutOutputs` answers one connection may compute in one second.
///
/// A client verifies a job once, and may retry a few `unknown-anchor`
/// answers while a share propagates, so four a second is a short burst
/// rather than a walk it can keep the node on. One more is answered
/// `verify-rate-limited` and the connection stays up. The handler does not
/// await, so a second verify cannot be in progress; one that re-entered
/// would get the same answer. Unlike [`MAX_PAYOUT_SETS`], this does not
/// close the connection.
const MAX_VERIFY_PAYOUTS_PER_SECOND: u32 = 4;
/// Full-Template declarations a connection keeps for `PushSolution`, all
/// on the latest template's previous block.
const MAX_SOLVABLE_JOBS: usize = 4;

/// Which Job Declaration mode a connection negotiated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobDeclarationMode {
    /// `DECLARE_TX_DATA` is clear. Only the declarator knows the transactions.
    CoinbaseOnly,
    /// `DECLARE_TX_DATA` is set. The client reveals every transaction.
    FullTemplate,
}

/// The latest prepared template, which Job Declaration tokens are allocated
/// against. The template's transactions stay in the template; nothing here
/// decodes them.
///
/// The lock is the only lock this cache takes.
#[derive(Clone)]
pub struct PoolTransactionCache {
    prepared: Arc<RwLock<Option<Arc<PreparedNotifyParams>>>>,
}

impl PoolTransactionCache {
    /// Empty cache. The notifier replaces it when a template arrives.
    pub fn new() -> Self {
        Self {
            prepared: Arc::new(RwLock::new(None)),
        }
    }

    /// Publish the immutable payout and template snapshot used by allocated tokens.
    pub(crate) fn set_prepared(&self, prepared: Arc<PreparedNotifyParams>) {
        *self.prepared.write().expect("pool prepared template lock") = Some(prepared);
    }

    /// Withdraw the template so new Job Declaration tokens cannot use stale work.
    pub(crate) fn clear_prepared(&self) {
        *self.prepared.write().expect("pool prepared template lock") = None;
    }

    /// The share new tokens are anchored on, while a template is published.
    fn anchor(&self) -> Option<BlockHash> {
        self.prepared
            .read()
            .expect("pool prepared template lock")
            .as_ref()
            .map(|prepared| prepared.prev_share_blockhash())
    }

    /// The size limit of the block the published template builds, in bytes.
    fn size_limit(&self) -> Option<u64> {
        self.prepared
            .read()
            .expect("pool prepared template lock")
            .as_ref()
            .map(|prepared| prepared.template().sizelimit)
    }

    /// The consensus bounds of the published template.
    fn bounds(&self) -> Option<ConsensusBounds> {
        self.prepared
            .read()
            .expect("pool prepared template lock")
            .as_ref()
            .map(|prepared| ConsensusBounds::of_template(prepared.template()))
    }

    /// What new tokens' payouts rest on, while a template is published
    /// (`payout_basis`).
    fn payout_basis(&self) -> Option<PayoutBasis> {
        self.prepared
            .read()
            .expect("pool prepared template lock")
            .as_deref()
            .map(payout_basis)
    }
}

/// The share and the BCH block a token's payouts rest on. A token allocated
/// on another pair answers `stale-payout-outputs`, so a change of either
/// sends `PayoutOutputsStale`.
type PayoutBasis = (BlockHash, String);

fn payout_basis(prepared: &PreparedNotifyParams) -> PayoutBasis {
    (
        prepared.prev_share_blockhash(),
        prepared.template().previousblockhash.clone(),
    )
}

impl Default for PoolTransactionCache {
    fn default() -> Self {
        Self::new()
    }
}

enum TokenState {
    /// Allocated, and not yet given its transactions.
    Open { mode: JobDeclarationMode },
    /// Full-template declaration waiting for the raw transactions.
    AwaitingTransactions {
        request_id: u32,
        wtxids: Vec<[u8; 32]>,
        declaration: Declaration,
        /// The transactions revealed so far, in declared order: the first
        /// `received.len()` of `wtxids`.
        received: Vec<Transaction>,
        /// How many transactions, from `received.len()`, the outstanding
        /// request asks for. There is one request at a time.
        requested: usize,
    },
    /// Transactions in CTOR, ready to mine.
    Ready {
        transactions: Arc<Vec<Transaction>>,
        declaration: Declaration,
    },
}

#[derive(Clone)]
pub(crate) struct Declaration {
    pub version: u32,
    pub prefix: Vec<u8>,
    pub suffix: Vec<u8>,
    /// The token leaves behind the declared coinbase's output 0, from
    /// `DeclareMiningJob.excess_data` (`declared_leaves`); none for the
    /// empty commitment.
    pub disclosure: Disclosure,
}

struct JobToken {
    allocated: Instant,
    /// The connection that allocated the token (`Sv2Connection::session_id`).
    /// The token counts towards that connection's
    /// [`MAX_SESSION_JOB_TOKENS`] and leaves the registry with it. A Mining
    /// connection claims a token by its bytes, whoever owns it.
    owner: u64,
    prepared: Option<Arc<PreparedNotifyParams>>,
    /// Whom the token's requested payout outputs pay; `None` when its
    /// `user_identifier` names no payout address and share owner.
    identity: Option<PayoutIdentity>,
    state: TokenState,
}

/// A claimed declaration, removed from the registry before asynchronous validation.
pub(crate) struct DeclaredJob {
    pub prepared: Arc<PreparedNotifyParams>,
    pub transactions: Option<Arc<Vec<Transaction>>>,
    pub declaration: Option<Declaration>,
}

/// A Full-Template declaration a connection made, kept after
/// `SetCustomMiningJob` takes its token, so the block a `PushSolution`
/// reports can be rebuilt from it.
struct SolvableJob {
    /// The previous block of the template the token was allocated against,
    /// which every declared job builds on.
    prev_hash: BlockHash,
    /// That template's target. A pushed header must meet it, so a client
    /// cannot make the node submit blocks without network-difficulty work.
    target: Target,
    prefix: Vec<u8>,
    suffix: Vec<u8>,
    /// The declared transactions, in CTOR.
    transactions: Arc<Vec<Transaction>>,
    /// The coinbase's merkle branch over `transactions`.
    merkle_branches: Vec<TxMerkleNode>,
    /// This job's share of the kept-declaration budget, given back when it is
    /// dropped.
    _reserved: SolvableBytes,
}

/// Bytes reserved from a registry's budget for declarations kept for
/// `PushSolution`, given back on drop. The budget is as large as the
/// tokens' own (`JobRegistry::declared_byte_limit`): a kept declaration
/// outlives its token.
struct SolvableBytes {
    budget: Arc<AtomicUsize>,
    bytes: usize,
}

impl SolvableBytes {
    /// Reserve `bytes` from `budget`, or `None` when they would take it past
    /// `limit`. Callers reserve under the registry lock; releases may run at
    /// any time, and only make room.
    fn reserve(budget: &Arc<AtomicUsize>, bytes: usize, limit: usize) -> Option<Self> {
        let used = budget.fetch_add(bytes, Ordering::SeqCst);
        if used.saturating_add(bytes) > limit {
            budget.fetch_sub(bytes, Ordering::SeqCst);
            return None;
        }
        Some(Self {
            budget: Arc::clone(budget),
            bytes,
        })
    }
}

impl Drop for SolvableBytes {
    fn drop(&mut self) {
        self.budget.fetch_sub(self.bytes, Ordering::SeqCst);
    }
}

impl SolvableJob {
    /// The job for `declaration` and `transactions` on `prepared`'s
    /// template, or `None` when the template's previous block or bits do
    /// not parse, or `budget` has no room for it within `limit` bytes.
    fn new(
        prepared: &PreparedNotifyParams,
        declaration: &Declaration,
        transactions: Arc<Vec<Transaction>>,
        budget: &Arc<AtomicUsize>,
        limit: usize,
    ) -> Option<Self> {
        let template = prepared.template();
        let prev_hash = template.previousblockhash.parse().ok()?;
        let bits = CompactTarget::from_unprefixed_hex(&template.bits).ok()?;
        let bytes = transactions
            .iter()
            .map(Transaction::total_size)
            .sum::<usize>()
            + declaration.prefix.len()
            + declaration.suffix.len();
        let reserved = SolvableBytes::reserve(budget, bytes, limit)?;
        let txids = transactions
            .iter()
            .map(|transaction| transaction.compute_txid().to_raw_hash())
            .collect();
        let merkle_branches = compute_merkle_branches(txids)
            .into_iter()
            .map(TxMerkleNode::from_raw_hash)
            .collect();
        Some(Self {
            prev_hash,
            target: Target::from_compact(bits),
            prefix: declaration.prefix.clone(),
            suffix: declaration.suffix.clone(),
            transactions,
            merkle_branches,
            _reserved: reserved,
        })
    }

    /// The block `push` reports for this job, when its coinbase decodes and
    /// its header meets the template's target.
    fn block(&self, push: &PushSolution) -> Option<Block> {
        let extranonce = push.extranonce.as_bytes();
        let mut raw = Vec::with_capacity(self.prefix.len() + extranonce.len() + self.suffix.len());
        raw.extend_from_slice(&self.prefix);
        raw.extend_from_slice(extranonce);
        raw.extend_from_slice(&self.suffix);
        let coinbase: Transaction = deserialize(&raw).ok()?;
        let header = Header {
            version: Version::from_consensus(push.version as i32),
            prev_blockhash: self.prev_hash,
            merkle_root: compute_merkle_root_from_branches(
                coinbase.compute_txid(),
                &self.merkle_branches,
            ),
            time: push.ntime,
            bits: CompactTarget::from_consensus(push.nbits),
            nonce: push.nonce,
        };
        if !self.target.is_met_by(header.block_hash()) {
            return None;
        }
        let mut txdata = Vec::with_capacity(self.transactions.len() + 1);
        txdata.push(coinbase);
        txdata.extend(self.transactions.iter().cloned());
        Some(Block { header, txdata })
    }
}

/// Tokens and the transaction set each one mines.
pub struct JobRegistry {
    cache: PoolTransactionCache,
    merge_mining: Option<MergeMiningCommitment>,
    tokens: HashMap<Vec<u8>, JobToken>,
    /// Whether Coinbase-Only declarations are taken, from every client.
    takes_coinbase_only: bool,
    /// Bytes of declarations the connections keep for `PushSolution`.
    solvable_bytes: Arc<AtomicUsize>,
    /// The id the next connection gets ([`Self::new_session_id`]).
    next_session_id: u64,
}

impl JobRegistry {
    /// Registry for `cache`. `merge_mining` is included in every allocated
    /// token's coinbase outputs. `None` leaves that field empty, which is
    /// what a Bitcoin node sends.
    pub fn new(cache: PoolTransactionCache, merge_mining: Option<MergeMiningCommitment>) -> Self {
        Self {
            cache,
            merge_mining,
            tokens: HashMap::with_capacity(8),
            takes_coinbase_only: true,
            solvable_bytes: Arc::new(AtomicUsize::new(0)),
            next_session_id: 0,
        }
    }

    /// Take Coinbase-Only declarations from every client, or from none.
    ///
    /// A Coinbase-Only declarator's shares are credited on transactions the
    /// node never sees. The Bitcoin Cash share chain pays nothing for a share
    /// whose found block never reaches the chain (`BCH_FOUND_BLOCK_RULE_TAG`),
    /// so a block withheld or made invalid earns its declarator nothing, and
    /// the node takes the mode from anyone. A node without that rule, or
    /// whose operator turned the mode off, takes it from no one.
    pub(crate) fn with_coinbase_only(mut self, takes: bool) -> Self {
        self.takes_coinbase_only = takes;
        self
    }

    /// Transactions a ready token will mine, in CTOR.
    pub fn transactions_for_token(&self, token: &[u8]) -> Option<Vec<Transaction>> {
        match self.tokens.get(token).map(|token| &token.state) {
            Some(TokenState::Ready { transactions, .. }) => Some(transactions.as_ref().clone()),
            _ => None,
        }
    }

    fn expire_tokens(&mut self) {
        self.tokens
            .retain(|_, token| token.allocated.elapsed() < TOKEN_LIFETIME);
    }

    /// The id of a new connection, which owns the tokens it allocates.
    fn new_session_id(&mut self) -> u64 {
        let session_id = self.next_session_id;
        self.next_session_id += 1;
        session_id
    }

    /// Tokens all connections hold, in any state.
    #[cfg(test)]
    pub(crate) fn token_count(&self) -> usize {
        self.tokens.len()
    }

    /// Tokens the connection `owner` holds, in any state.
    fn session_tokens(&self, owner: u64) -> usize {
        self.tokens
            .values()
            .filter(|token| token.owner == owner)
            .count()
    }

    /// Drop one token of the connections that `gives` names to make room for
    /// a new one, and return its bytes with it: the oldest open one, or the
    /// oldest of any state when none is open. The transactions a dropped token
    /// declared no longer count towards [`Self::declared_bytes`].
    fn drop_oldest_token(&mut self, gives: impl Fn(u64) -> bool) -> Option<(Vec<u8>, JobToken)> {
        let bytes = self
            .tokens
            .iter()
            .filter(|(_, token)| gives(token.owner))
            .min_by_key(|(_, token)| {
                let open = matches!(token.state, TokenState::Open { .. });
                (!open, token.allocated)
            })
            .map(|(bytes, _)| bytes.clone())?;
        let token = self.tokens.remove(&bytes)?;
        Some((bytes, token))
    }

    /// Make room for a new token of the connection `owner`, and return the
    /// dropped token with its bytes. `None` when there is room already.
    ///
    /// A connection at [`MAX_SESSION_JOB_TOKENS`] gives up one of its own. A
    /// registry at [`MAX_JOB_TOKENS`] drops one of the connection that holds
    /// the most, in any state. Where several hold the same number, the oldest
    /// token among all of theirs goes, so a connection that has just come
    /// keeps its new token.
    fn drop_token_for(&mut self, owner: u64) -> Option<(Vec<u8>, JobToken)> {
        if self.session_tokens(owner) >= MAX_SESSION_JOB_TOKENS {
            return self.drop_oldest_token(|giver| giver == owner);
        }
        if self.tokens.len() < MAX_JOB_TOKENS {
            return None;
        }
        let mut held: HashMap<u64, usize> = HashMap::new();
        for token in self.tokens.values() {
            *held.entry(token.owner).or_default() += 1;
        }
        let most = held.values().max().copied();
        self.drop_oldest_token(|giver| held.get(&giver).copied() == most)
    }

    /// Drop every token of the connection `owner`, which has ended.
    fn drop_session_tokens(&mut self, owner: u64) {
        self.tokens.retain(|_, token| token.owner != owner);
    }

    /// `token` while it is open: allocated, and neither declared nor used.
    fn open_token(&self, token: &[u8]) -> Option<&JobToken> {
        self.tokens
            .get(token)
            .filter(|token| matches!(token.state, TokenState::Open { .. }))
    }

    /// Claim a token exactly once; an invalid custom job needs a new allocation.
    pub(crate) fn take_job(&mut self, token: &[u8]) -> Result<DeclaredJob, String> {
        self.expire_tokens();
        let token = self
            .tokens
            .remove(token)
            .ok_or("invalid-mining-job-token")?;
        let prepared = token.prepared.ok_or("template-unavailable")?;
        match token.state {
            TokenState::Open {
                mode: JobDeclarationMode::CoinbaseOnly,
            } => Ok(DeclaredJob {
                prepared,
                transactions: None,
                declaration: None,
            }),
            TokenState::Ready {
                transactions,
                declaration,
            } => Ok(DeclaredJob {
                prepared,
                transactions: Some(transactions),
                declaration: Some(declaration),
            }),
            _ => Err("invalid-mining-job-token".into()),
        }
    }

    fn declared_bytes(&self) -> usize {
        self.tokens
            .values()
            .map(|token| match &token.state {
                TokenState::Ready {
                    transactions,
                    declaration,
                } => {
                    transactions
                        .iter()
                        .map(Transaction::total_size)
                        .sum::<usize>()
                        + declaration.prefix.len()
                        + declaration.suffix.len()
                }
                TokenState::AwaitingTransactions {
                    wtxids,
                    declaration,
                    received,
                    ..
                } => {
                    wtxids.len() * 32
                        + declaration.prefix.len()
                        + declaration.suffix.len()
                        + received.iter().map(Transaction::total_size).sum::<usize>()
                }
                _ => 0,
            })
            .sum()
    }

    /// The declared transaction memory this registry allows:
    /// `DECLARED_TEMPLATES` blocks at the published template's size limit,
    /// and at least `DECLARED_TRANSACTION_BYTES_FLOOR`. It follows the block
    /// size limit, as ABLA raises it.
    fn declared_byte_limit(&self) -> usize {
        let blocks = self
            .cache
            .size_limit()
            .and_then(|limit| usize::try_from(limit).ok())
            .map_or(0, |limit| limit.saturating_mul(DECLARED_TEMPLATES));
        blocks.max(DECLARED_TRANSACTION_BYTES_FLOOR)
    }
}

/// Bytes of one Stratum V2 connection.
pub struct Sv2Connection {
    registry: Arc<Mutex<JobRegistry>>,
    /// This connection's id in the registry, the owner of the tokens it
    /// allocates (`JobToken::owner`).
    session_id: u64,
    decoder: Decoder,
    inbox: Vec<u8>,
    mode: Option<JobDeclarationMode>,
    mining: bool,
    work_selection: bool,
    /// Full-Template declarations made on this connection that still wait
    /// for `ProvideMissingTransactionsSuccess`, by the client's request id.
    /// Request ids are chosen by each client, so two connections can use the
    /// same one; the token is looked up here, never across the registry.
    pending_declarations: HashMap<u32, Vec<u8>>,
    /// Request ids of declarations whose token left the registry while they
    /// waited for `ProvideMissingTransactionsSuccess`, oldest first, at most
    /// [`MAX_DROPPED_DECLARATIONS`].
    dropped_declarations: VecDeque<u32>,
    /// The connection negotiated the requested payout outputs extension
    /// (`0x5052`, `super::payout_outputs`).
    payout_outputs: bool,
    /// The share and BCH block new tokens rested on when this connection was
    /// last told, by the grant or by `PayoutOutputsStale`.
    payout_basis: Option<PayoutBasis>,
    /// Open tokens this connection was given payout outputs for since then,
    /// at most [`MAX_PAYOUT_SETS`].
    payout_sets: HashSet<Vec<u8>>,
    /// `VerifyPayoutOutputs` answers admitted since [`Self::verify_window`].
    verify_count: u32,
    /// Start of the one-second verify budget.
    verify_window: Instant,
    /// A verify is inside [`Self::handle_verify_payout_outputs`].
    verify_outstanding: bool,
    /// This connection's latest Full-Template declarations, newest last,
    /// for `PushSolution`.
    solvable_jobs: VecDeque<SolvableJob>,
    /// The connection negotiated the large templates extension (`0x4C54`,
    /// `super::large_templates`).
    large_templates: bool,
    /// Transaction ids paged with `DeclareMiningJob.Transactions` ahead of
    /// their `DeclareMiningJob`, by request id, with the pages counted.
    declared_pages: HashMap<u32, (Vec<[u8; 32]>, usize)>,
    /// Coinbase suffix chunks sent with `DeclareMiningJob.CoinbaseSuffix`
    /// ahead of their `DeclareMiningJob`, by request id. Their request ids
    /// count with [`Self::declared_pages`] towards
    /// [`MAX_OPEN_COINBASE_SEQUENCES`].
    declared_suffixes: ChunkSequences<u32>,
    /// The connection answered a `RequestExtensions`, granted or not.
    negotiated: bool,
    /// The last reply sent ends the connection: a `SetupConnection.Error`,
    /// or a refusal for want of the large templates extension. The listener
    /// closes the connection once it has written the reply.
    closing: bool,
    /// The client's address, which the warning a refusal for want of the
    /// large templates extension logs names ([`Self::with_peer`]).
    peer: Option<SocketAddr>,
}

impl Sv2Connection {
    /// Connection that shares `registry` with the node's other SV2 sessions.
    pub fn new(registry: Arc<Mutex<JobRegistry>>) -> Self {
        let session_id = registry.lock().expect("job registry lock").new_session_id();
        Self {
            registry,
            session_id,
            decoder: Decoder::new(),
            inbox: Vec::new(),
            mode: None,
            mining: false,
            work_selection: false,
            pending_declarations: HashMap::with_capacity(4),
            dropped_declarations: VecDeque::new(),
            payout_outputs: false,
            payout_basis: None,
            payout_sets: HashSet::with_capacity(MAX_PAYOUT_SETS),
            verify_count: 0,
            verify_window: Instant::now(),
            verify_outstanding: false,
            solvable_jobs: VecDeque::with_capacity(MAX_SOLVABLE_JOBS),
            large_templates: false,
            declared_pages: HashMap::new(),
            declared_suffixes: ChunkSequences::new(MAX_OPEN_COINBASE_SEQUENCES),
            negotiated: false,
            closing: false,
            peer: None,
        }
    }

    /// Name `peer`, the client's address, in the warning this connection
    /// logs if it is refused for want of the large templates extension.
    pub(crate) fn with_peer(mut self, peer: SocketAddr) -> Self {
        self.peer = Some(peer);
        self
    }

    /// Accept `incoming` and return the response frames it completed.
    ///
    /// Every message goes to [`Self::handle_message`]. The listener decodes
    /// with [`Self::decode`] instead, so it can route Mining Protocol channel
    /// messages to [`super::mining::MiningChannels`].
    pub fn accept(&mut self, incoming: &[u8]) -> Result<Vec<Vec<u8>>, String> {
        if self.closing {
            return Err("message after the reply that ends the connection".to_string());
        }
        let messages = self.decode(incoming)?;
        let mut responses = Vec::with_capacity(messages.len());
        for mut message in messages {
            if message.extension_type != 0 {
                return Err("unsupported Stratum V2 extension".to_string());
            }
            responses.extend(self.handle_message(message.message_type, &mut message.payload)?);
            if self.closing {
                break;
            }
        }
        Ok(responses)
    }

    /// Decode `incoming` into complete messages.
    pub fn decode(&mut self, incoming: &[u8]) -> Result<Vec<Sv2Message>, String> {
        decode_plain_frames(&mut self.decoder, &mut self.inbox, incoming)
    }

    /// Whether this connection has set up a protocol, as a request for
    /// extensions needs.
    pub fn is_set_up(&self) -> bool {
        self.mining || self.mode.is_some()
    }

    /// Whether this connection set up the Mining Protocol.
    pub fn is_mining(&self) -> bool {
        self.mining
    }

    pub(crate) fn can_select_work(&self) -> bool {
        self.mining && self.work_selection
    }

    /// Claim `token` for a custom job, by its bytes: the Job Declaration
    /// connection that owns it is another connection than this Mining one.
    /// A token that is unknown, used, expired or dropped is an error, which
    /// the listener answers with `invalid-mining-job-token`.
    pub(crate) fn take_declared_job(&self, token: &[u8]) -> Result<DeclaredJob, String> {
        self.registry
            .lock()
            .expect("job registry lock")
            .take_job(token)
    }

    /// Whether the last reply ends the connection: the listener closes it
    /// once that reply is written, and reads nothing more from it.
    pub(crate) fn is_closing(&self) -> bool {
        self.closing
    }

    /// Whether this connection is on a Bitcoin Cash node.
    fn bitcoin_cash(&self) -> bool {
        self.registry
            .lock()
            .expect("job registry lock")
            .merge_mining
            .is_some()
    }

    /// Whether this connection must negotiate the large templates extension
    /// before it is served, as CHIP-2026-12 Serving Bitcoin Cash asks: a Job
    /// Declaration connection in either mode, or a Mining connection that
    /// selects its own work, on a Bitcoin Cash node.
    ///
    /// A Full-Template declaration needs `0x4C54` for templates past the
    /// core limits. A P2Pool coinbase pays its miners directly and can reach
    /// `max_coinbase_size`, past the 65,535 bytes a core coinbase field
    /// carries, so a Coinbase-Only declarator and the Mining connection that
    /// installs its jobs need it too (Job Declaration Mode Granting Rules,
    /// rule 4).
    pub(crate) fn requires_large_templates(&self) -> bool {
        (self.mode.is_some() || self.can_select_work()) && self.bitcoin_cash()
    }

    /// Record that a `RequestExtensions` was answered with the extensions
    /// granted. A refusal for want of the large templates extension is
    /// recorded by [`Self::refuse_without_large_templates`] instead.
    pub(crate) fn negotiated(&mut self) {
        self.negotiated = true;
    }

    /// Refuse this connection for want of the large templates extension
    /// (`0x4C54`): `RequestExtensions.Error` for `request`, listing the
    /// `unsupported` extensions it asked for and requiring `0x4C54`
    /// (CHIP-2026-12 Serving Bitcoin Cash). The refusal is final, and the
    /// connection closes after the answer.
    ///
    /// Each refusal is logged as a warning that names the client's address
    /// and what it `sent` instead, so the operator of the client can see why
    /// its connection ended: its software has to ask for `0x4C54`.
    pub(crate) fn refuse_without_large_templates(
        &mut self,
        request: u16,
        unsupported: &[u16],
        sent: WithoutLargeTemplates<'_>,
    ) -> Result<Vec<u8>, String> {
        self.negotiated = true;
        self.closing = true;
        let peer = self
            .peer
            .map_or_else(|| "an unknown address".to_string(), |peer| peer.to_string());
        let role = match self.mode {
            Some(JobDeclarationMode::FullTemplate) => "Full-Template Job Declaration",
            Some(JobDeclarationMode::CoinbaseOnly) => "Coinbase-Only Job Declaration",
            None => "work-selection Mining",
        };
        warn!(
            "Refused the Stratum V2 {role} connection from {peer}: it {sent}. This node serves \
             Job Declaration and work-selection Mining connections only with the large \
             templates extension (0x4C54), which a client asks for with RequestExtensions after \
             SetupConnection (CHIP-2026-12 Serving Bitcoin Cash)"
        );
        large_templates_required_frame(request, unsupported)
    }

    /// The refusal a connection that must negotiate `0x4C54` gets when it
    /// sends `message`, asking for a token or installing a custom job, with
    /// no `RequestExtensions` before: `RequestExtensions.Error` with request
    /// id 0 and `0x4C54` required (`NEG-03`), logged as
    /// [`Self::refuse_without_large_templates`] logs it. The connection
    /// closes after it. `None` when the connection may go on.
    pub(crate) fn large_templates_refusal(
        &mut self,
        message: &'static str,
    ) -> Result<Option<Vec<u8>>, String> {
        if self.large_templates || self.negotiated || !self.requires_large_templates() {
            return Ok(None);
        }
        self.refuse_without_large_templates(0, &[], WithoutLargeTemplates::Message(message))
            .map(Some)
    }

    /// Grant the large templates extension (`0x4C54`) on a Bitcoin Cash node
    /// to a Job Declaration connection in either mode, or to a Mining
    /// connection. Returns whether it was granted.
    ///
    /// On Full-Template Job Declaration it enables `0x01`, `0x02`, `0x05`
    /// and `0x0A`, and chunked `0x5052` replies. On Coinbase-Only it enables
    /// only `0x0A` and chunked `0x5052` replies; `0x01`, `0x02` and `0x05`
    /// there close the connection. On Mining it enables `0x06` from the
    /// client and `0x07` to its extended channels.
    pub(crate) fn grant_large_templates(&mut self) -> bool {
        if !self.is_set_up() || !self.bitcoin_cash() {
            return false;
        }
        self.large_templates = true;
        true
    }

    /// Whether this connection negotiated the large templates extension.
    pub(crate) fn has_large_templates(&self) -> bool {
        self.large_templates
    }

    /// The consensus bounds of the node's latest published template, which
    /// bound chunks that arrive before the job they belong to names its
    /// template.
    pub(crate) fn template_bounds(&self) -> Option<ConsensusBounds> {
        self.registry
            .lock()
            .expect("job registry lock")
            .cache
            .bounds()
    }

    /// Take a large templates message on a connection that negotiated the
    /// extension. A Full-Template Job Declaration client sends
    /// `DeclareMiningJob.Transactions` and `DeclareMiningJob.CoinbaseSuffix`,
    /// neither of which has an answer. Any other message of the extension
    /// closes the connection, and so does either of those on a Coinbase-Only
    /// or Mining connection, or a page or chunk past the bounds.
    pub(crate) fn handle_large_templates(
        &mut self,
        message_type: u8,
        payload: &mut [u8],
    ) -> Result<Vec<Vec<u8>>, String> {
        if self.mode != Some(JobDeclarationMode::FullTemplate) {
            return Err(format!(
                "large templates message type {message_type} outside Full-Template Job Declaration"
            ));
        }
        match message_type {
            DECLARE_MINING_JOB_TRANSACTIONS => {
                let page = DeclareMiningJobTransactions::from_bytes(payload)
                    .map_err(|error| format!("{error:?}"))?;
                self.on_transactions_page(&page)?;
            }
            DECLARE_MINING_JOB_COINBASE_SUFFIX => {
                let chunk = DeclareMiningJobCoinbaseSuffix::from_bytes(payload)
                    .map_err(|error| format!("{error:?}"))?;
                self.on_suffix_chunk(&chunk)?;
            }
            _ => {
                return Err(format!(
                    "unsupported large templates message type {message_type}"
                ));
            }
        }
        Ok(Vec::new())
    }

    /// Request ids with pages or suffix chunks open, as
    /// [`MAX_OPEN_COINBASE_SEQUENCES`] counts them.
    fn open_declarations(&self) -> usize {
        self.declared_pages.len()
            + self
                .declared_suffixes
                .keys()
                .filter(|request_id| !self.declared_pages.contains_key(*request_id))
                .count()
    }

    /// Whether a page or chunk for `request_id` may open a sequence: it has
    /// one open already, or fewer than [`MAX_OPEN_COINBASE_SEQUENCES`]
    /// request ids do.
    fn may_open_declaration(&self, request_id: u32) -> bool {
        self.declared_pages.contains_key(&request_id)
            || self.declared_suffixes.contains(&request_id)
            || self.open_declarations() < MAX_OPEN_COINBASE_SEQUENCES
    }

    /// Buffer a page of declared transaction ids for the `DeclareMiningJob`
    /// with the same request id. An empty page, a page for a request id
    /// already declared, for a ninth request id, past the page cap, or that
    /// takes the list past the most transactions a block at the published
    /// template's size limit can hold, closes the connection.
    fn on_transactions_page(&mut self, page: &DeclareMiningJobTransactions) -> Result<(), String> {
        if page.txid_list.is_empty() {
            return Err("empty transaction page".to_string());
        }
        // `declared_suffixes` remembers every request id a
        // `DeclareMiningJob` ended, answered or not, so a page after it
        // closes the connection however the declaration went.
        if self.pending_declarations.contains_key(&page.request_id)
            || self.declared_suffixes.ended(&page.request_id)
        {
            return Err("transaction page after its DeclareMiningJob".to_string());
        }
        let bounds = self
            .registry
            .lock()
            .expect("job registry lock")
            .cache
            .bounds()
            .ok_or("transaction page with no template")?;
        if !self.may_open_declaration(page.request_id) {
            return Err("transaction page limit reached".to_string());
        }
        let (ids, pages) = self.declared_pages.entry(page.request_id).or_default();
        if *pages >= page_cap(bounds.block_size_limit, bounds.min_tx_size) {
            return Err("transaction pages past the page cap".to_string());
        }
        if ids.len() + page.txid_list.len() > bounds.max_transactions() {
            return Err("declared transactions past the block size limit".to_string());
        }
        *pages += 1;
        ids.extend(page.txid_list.iter().map(|txid| {
            let mut bytes = [0u8; 32];
            bytes.copy_from_slice(txid.as_bytes());
            bytes
        }));
        Ok(())
    }

    /// Buffer a chunk of the declared coinbase suffix for the
    /// `DeclareMiningJob` with the same request id. An empty chunk, a chunk
    /// for a request id already declared, for a ninth request id, past the
    /// chunk cap, or that takes the suffix past `max_coinbase_size`, closes
    /// the connection.
    fn on_suffix_chunk(&mut self, chunk: &DeclareMiningJobCoinbaseSuffix) -> Result<(), String> {
        if self.pending_declarations.contains_key(&chunk.request_id) {
            return Err("coinbase suffix chunk after its DeclareMiningJob".to_string());
        }
        let bounds = self
            .registry
            .lock()
            .expect("job registry lock")
            .cache
            .bounds()
            .ok_or("coinbase suffix chunk with no template")?;
        let may_open = self.may_open_declaration(chunk.request_id);
        self.declared_suffixes.add(
            chunk.request_id,
            chunk.coinbase_tx_suffix_chunk.as_bytes(),
            coinbase_chunk_cap(bounds.max_coinbase_size),
            bounds.max_coinbase_size,
            may_open,
        )
    }

    /// The request for the `count` declared transactions from `start` of
    /// the declaration `request_id`: the core `ProvideMissingTransactions`
    /// when every position fits a `u16`, else
    /// `ProvideMissingTransactions.Positions`.
    fn missing_transactions_request(
        &mut self,
        request_id: u32,
        start: usize,
        count: usize,
    ) -> Result<Vec<Vec<u8>>, String> {
        let end = start + count;
        if end <= usize::from(u16::MAX) + 1 {
            let positions = (start..end)
                .map(|position| u16::try_from(position).expect("checked above"))
                .collect::<Vec<_>>();
            return self.respond(
                ProvideMissingTransactions {
                    request_id,
                    unknown_tx_position_list: Seq064K::new(positions)
                        .map_err(|error| error.to_string())?,
                },
                MESSAGE_TYPE_PROVIDE_MISSING_TRANSACTIONS,
            );
        }
        Ok(vec![positions_frame(request_id, start, count)?])
    }

    /// Grant the requested payout outputs extension (`0x5052`) to a Job
    /// Declaration connection on a Bitcoin Cash node, the only one whose
    /// tokens carry P2Pool job terms. Returns whether it was granted.
    pub(crate) fn grant_payout_outputs(&mut self) -> bool {
        let registry = self.registry.lock().expect("job registry lock");
        if self.mode.is_none() || registry.merge_mining.is_none() {
            return false;
        }
        self.payout_basis = registry.cache.payout_basis();
        drop(registry);
        self.payout_outputs = true;
        true
    }

    /// Whether this connection negotiated the requested payout outputs.
    pub(crate) fn has_payout_outputs(&self) -> bool {
        self.payout_outputs
    }

    /// Answer a requested payout outputs message on a connection that
    /// negotiated the extension. A client sends `RequestPayoutOutputs`;
    /// `VerifyPayoutOutputs` is [`Self::handle_verify_payout_outputs`]. Any
    /// other message of the extension closes the connection, and so does
    /// a request for a token past [`MAX_PAYOUT_SETS`], as a declaration past
    /// its limit does. Every other refusal is a `RequestPayoutOutputs.Error`.
    pub(crate) fn handle_payout_outputs(
        &mut self,
        message_type: u8,
        payload: &mut [u8],
    ) -> Result<Vec<Vec<u8>>, String> {
        if message_type != REQUEST_PAYOUT_OUTPUTS {
            return Err(format!(
                "unsupported requested payout outputs message type {message_type}"
            ));
        }
        let request =
            RequestPayoutOutputs::from_bytes(payload).map_err(|error| error.to_string())?;
        check_request_strings(None, &request.operator_name, &request.node_subversion)?;
        let token = request.mining_job_token.as_bytes().to_vec();
        let mut registry = self.registry.lock().expect("job registry lock");
        registry.expire_tokens();
        self.payout_sets
            .retain(|token| registry.open_token(token).is_some());
        if self.payout_sets.len() >= MAX_PAYOUT_SETS && !self.payout_sets.contains(&token) {
            return Err("payout output request limit reached".into());
        }
        let terms = registry
            .open_token(&token)
            .map(|open| (open.prepared.clone(), open.identity.clone()));
        let anchor = registry.cache.anchor();
        drop(registry);
        // The build runs outside the registry lock: a large window's payouts
        // must not hold up other connections' tokens.
        let answer = match terms {
            None => Err(INVALID_MINING_JOB_TOKEN),
            Some((None, _)) => Err(PAYOUT_OUTPUTS_UNAVAILABLE),
            Some((Some(prepared), identity)) => {
                prepare_payout_outputs(&request, &prepared, identity.as_ref(), anchor)
            }
        };
        if answer.is_ok() {
            self.payout_sets.insert(token);
        }
        answer_frame(&request, answer, self.large_templates)
    }

    /// Answer `VerifyPayoutOutputs` (`0x04`).
    ///
    /// The token is another node's. Nothing is allocated and the job
    /// registry is not taken. `identity_of` resolves `user_identifier` the
    /// way `AllocateMiningJobToken` does. `weights` is this node's window;
    /// `None` (a node that does not pay from the share chain) is
    /// `payout-outputs-unavailable`, and so is no `share_chain_id`, the
    /// share chain the coinbase tag of this node names. A malformed payload
    /// still closes the connection. A verify past
    /// [`MAX_VERIFY_PAYOUTS_PER_SECOND`], or one started while another is in
    /// this function, is `verify-rate-limited` and does not close the
    /// connection.
    pub(crate) fn handle_verify_payout_outputs(
        &mut self,
        payload: &mut [u8],
        identity_of: impl Fn(&str) -> Option<PayoutIdentity>,
        weights: Option<&dyn AnchorWeights>,
        share_chain_id: Option<ShareChainId>,
    ) -> Result<Vec<Vec<u8>>, String> {
        let request =
            VerifyPayoutOutputs::from_bytes(payload).map_err(|error| error.to_string())?;
        check_request_strings(
            Some(&request.user_identifier),
            &request.operator_name,
            &request.node_subversion,
        )?;
        if !self.admit_verify() {
            return verify_answer_frame(
                request.request_id,
                request.height,
                Err(VERIFY_RATE_LIMITED),
                self.large_templates,
            );
        }
        let identity = identity_of(&request.user_identifier.as_utf8_or_hex());
        let answer = verify_payout_outputs(&request, identity.as_ref(), weights, share_chain_id);
        self.verify_outstanding = false;
        verify_answer_frame(
            request.request_id,
            request.height,
            answer,
            self.large_templates,
        )
    }

    /// Whether this connection may run a verify now.
    ///
    /// Admits at most one at a time and at most
    /// [`MAX_VERIFY_PAYOUTS_PER_SECOND`] in the current second. An admission
    /// sets [`Self::verify_outstanding`]; the caller clears it when the
    /// verify returns. A refusal spends nothing.
    fn admit_verify(&mut self) -> bool {
        if self.verify_outstanding {
            return false;
        }
        let now = Instant::now();
        if now.duration_since(self.verify_window) >= Duration::from_secs(1) {
            self.verify_window = now;
            self.verify_count = 0;
        }
        if self.verify_count >= MAX_VERIFY_PAYOUTS_PER_SECOND {
            return false;
        }
        self.verify_count += 1;
        self.verify_outstanding = true;
        true
    }

    /// What a newly published template sends on this connection:
    /// `PayoutOutputsStale` when it negotiated the requested payout outputs
    /// and new tokens now rest on another share or BCH block. The sets given
    /// for earlier tokens are stale from then on, and no longer count towards
    /// [`MAX_PAYOUT_SETS`].
    pub(crate) fn on_template(
        &mut self,
        prepared: &PreparedNotifyParams,
    ) -> Result<Vec<Vec<u8>>, String> {
        let basis = Some(payout_basis(prepared));
        if !self.payout_outputs || self.payout_basis == basis {
            return Ok(Vec::new());
        }
        self.payout_basis = basis;
        self.payout_sets.clear();
        Ok(vec![stale_frame()?])
    }

    /// Handle one setup, Job Declaration, or custom-job message.
    pub fn handle_message(
        &mut self,
        message_type: u8,
        payload: &mut [u8],
    ) -> Result<Vec<Vec<u8>>, String> {
        match message_type {
            MESSAGE_TYPE_SETUP_CONNECTION => {
                let setup =
                    SetupConnection::from_bytes(payload).map_err(|error| error.to_string())?;
                self.on_setup(&setup)
            }
            MESSAGE_TYPE_ALLOCATE_MINING_JOB_TOKEN => {
                let request = AllocateMiningJobToken::from_bytes(payload)
                    .map_err(|error| error.to_string())?;
                check_printable(
                    "AllocateMiningJobToken.user_identifier",
                    request.user_identifier.as_bytes(),
                )?;
                self.on_allocate(
                    request.request_id,
                    &request.user_identifier.as_utf8_or_hex(),
                    None,
                )
            }
            MESSAGE_TYPE_DECLARE_MINING_JOB => {
                let request =
                    DeclareMiningJob::from_bytes(payload).map_err(|error| error.to_string())?;
                self.on_declare(&request)
            }
            MESSAGE_TYPE_PROVIDE_MISSING_TRANSACTIONS_SUCCESS => {
                let request = ProvideMissingTransactionsSuccess::from_bytes(payload)
                    .map_err(|error| error.to_string())?;
                self.on_transactions(&request)
            }
            MESSAGE_TYPE_SET_CUSTOM_MINING_JOB => {
                let request =
                    SetCustomMiningJob::from_bytes(payload).map_err(|error| error.to_string())?;
                self.on_custom_job(&request)
            }
            // The listener submits the block (`server::handle_messages`);
            // here it is only rebuilt.
            MESSAGE_TYPE_PUSH_SOLUTION => self.push_solution(payload).map(|_| Vec::new()),
            _ => Err(format!(
                "unsupported Stratum V2 message type {message_type}"
            )),
        }
    }

    /// Answer `SetupConnection`. Every `SetupConnection.Error` ends the
    /// connection, as core Stratum V2 closes after it: a client refused one
    /// mode, such as Coinbase-Only, sets up the other on a new connection
    /// (CHIP-2026-12 Refusal and Fallback). A string field outside printable
    /// ASCII closes the connection with no answer.
    fn on_setup(&mut self, setup: &SetupConnection) -> Result<Vec<Vec<u8>>, String> {
        for (field, value) in [
            ("SetupConnection.endpoint_host", &setup.endpoint_host),
            ("SetupConnection.vendor", &setup.vendor),
            ("SetupConnection.hardware_version", &setup.hardware_version),
            ("SetupConnection.firmware", &setup.firmware),
            ("SetupConnection.device_id", &setup.device_id),
        ] {
            check_printable(field, value.as_bytes())?;
        }
        let version = setup.get_version(PROTOCOL_VERSION, PROTOCOL_VERSION);
        let Some(used_version) = version else {
            self.closing = true;
            return self.respond(
                SetupConnectionError {
                    flags: 0,
                    error_code: string_field("protocol-version-mismatch")?,
                },
                MESSAGE_TYPE_SETUP_CONNECTION_ERROR,
            );
        };
        match setup.protocol {
            Protocol::JobDeclarationProtocol => {
                let mode = if has_declare_tx_data(setup.flags) {
                    JobDeclarationMode::FullTemplate
                } else {
                    JobDeclarationMode::CoinbaseOnly
                };
                // Coinbase-Only unless this node refuses it; the error
                // names the flag the client must set (sv2-spec 3.x).
                if mode == JobDeclarationMode::CoinbaseOnly
                    && !self
                        .registry
                        .lock()
                        .expect("job registry lock")
                        .takes_coinbase_only
                {
                    self.mode = None;
                    self.mining = false;
                    self.closing = true;
                    return self.respond(
                        SetupConnectionError {
                            flags: DECLARE_TX_DATA_FLAG,
                            error_code: string_field("unsupported-feature-flags")?,
                        },
                        MESSAGE_TYPE_SETUP_CONNECTION_ERROR,
                    );
                }
                self.mode = Some(mode);
                self.mining = false;
                self.work_selection = false;
                self.respond(
                    SetupConnectionSuccess {
                        used_version,
                        flags: 0,
                    },
                    MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS,
                )
            }
            Protocol::MiningProtocol => {
                if has_work_selection(setup.flags)
                    && self
                        .registry
                        .lock()
                        .expect("job registry lock")
                        .merge_mining
                        .is_none()
                {
                    self.mining = false;
                    self.mode = None;
                    self.closing = true;
                    return self.respond(
                        SetupConnectionError {
                            flags: WORK_SELECTION_FLAG,
                            error_code: string_field("unsupported-feature-flags")?,
                        },
                        MESSAGE_TYPE_SETUP_CONNECTION_ERROR,
                    );
                }
                self.mining = true;
                self.work_selection = has_work_selection(setup.flags);
                self.mode = None;
                self.payout_outputs = false;
                self.respond(
                    SetupConnectionSuccess {
                        used_version,
                        flags: 0,
                    },
                    MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS,
                )
            }
            Protocol::TemplateDistributionProtocol => {
                self.closing = true;
                self.respond(
                    SetupConnectionError {
                        flags: 0,
                        error_code: string_field("unsupported-protocol")?,
                    },
                    MESSAGE_TYPE_SETUP_CONNECTION_ERROR,
                )
            }
        }
    }

    /// Allocate a token whose terms carry the donation `user_identifier`
    /// chooses with `donation=`, as a mining channel's identity does, or the
    /// node's own without one. The channel that later mines the job must
    /// choose the same donation (`MiningChannels::install_custom_job`).
    ///
    /// The token remembers `identity`, the payout address and share owner
    /// `user_identifier` names as a mining channel's identity, which its
    /// requested payout outputs pay (`super::payout_outputs`). Without one
    /// the token is allocated all the same, and a request for its outputs
    /// is answered `invalid-request`.
    ///
    /// The terms carry the payout level `user_identifier` chooses with
    /// `min-payout=` or `fee-tolerance=`, or the node's own without one. A
    /// declared job's level is not lowered by the node's level policy: the
    /// node knows the declarator's hashrate only once it mines.
    ///
    /// From share version 3 on they also carry the coinbase limit
    /// `user_identifier` asks for with `max-coinbase=`, which the declared
    /// coinbase must keep (`PreparedNotifyParams::for_declaration`).
    ///
    /// The Job Declaration Protocol has no error reply to this message, so a
    /// bad `donation=`, `min-payout=`, `fee-tolerance=` or `max-coinbase=`
    /// value, or one on a node without a Bitcoin Cash share chain, closes the
    /// connection with the reason in the node's log.
    ///
    /// A connection that already holds [`MAX_SESSION_JOB_TOKENS`] loses one
    /// for the new token and stays up. In a registry holding
    /// [`MAX_JOB_TOKENS`] for all connections, a connection with the most
    /// loses one (`JobRegistry::drop_token_for`).
    ///
    /// The outputs are built outside the registry lock, as the requested
    /// payout outputs are: a large window's payouts must not hold up other
    /// connections' tokens.
    ///
    /// A connection that must negotiate the large templates extension and
    /// did not is refused ([`Self::large_templates_refusal`]). On one that
    /// did, outputs past 65,535 bytes go out as
    /// `AllocateMiningJobToken.CoinbaseOutputs` chunks before the Success,
    /// which carries the tail; on one that did not, they close the
    /// connection, which has no other way to carry them.
    pub(crate) fn on_allocate(
        &mut self,
        request_id: u32,
        user_identifier: &str,
        identity: Option<PayoutIdentity>,
    ) -> Result<Vec<Vec<u8>>, String> {
        let mode = self.mode.ok_or("job token requested before setup")?;
        if let Some(refusal) = self.large_templates_refusal("AllocateMiningJobToken")? {
            return Ok(vec![refusal]);
        }
        let (_, options) = split_user_identity(user_identifier);
        if let Some(options) = options {
            log_unknown_options(options);
        }
        let donation = parse_miner_donation(options)?;
        let payout_level = parse_miner_payout_level(options)?;
        let coinbase_limit = parse_miner_coinbase_limit(options)?;
        let registry = self.registry.lock().expect("job registry lock");
        let bitcoin_cash = registry.merge_mining.is_some();
        let mut prepared = registry
            .cache
            .prepared
            .read()
            .expect("pool prepared template lock")
            .clone();
        drop(registry);
        if donation.is_some() && !bitcoin_cash {
            return Err("donation= is a Bitcoin Cash P2Pool option this node cannot honour".into());
        }
        if payout_level.is_some() && !bitcoin_cash {
            return Err(
                "min-payout= and fee-tolerance= are Bitcoin Cash P2Pool options this node \
                 cannot honour"
                    .into(),
            );
        }
        if coinbase_limit.is_some() && !bitcoin_cash {
            return Err(
                "max-coinbase= is a Bitcoin Cash P2Pool option this node cannot keep".into(),
            );
        }
        if let Some(template) = &prepared
            && let Some(miner_prepared) = template
                .for_declaration(
                    donation,
                    identity.as_ref().map(|identity| &identity.payout),
                    coinbase_limit.unwrap_or_default(),
                )
                .map_err(|error| error.to_string())?
        {
            prepared = Some(miner_prepared);
        }
        let (token, coinbase_outputs) = if bitcoin_cash {
            let prepared = prepared.as_ref().ok_or("template-unavailable")?;
            // The payout scripts of a declared job carrying the exact empty
            // commitment; a token commitment's job may pay more of them
            // through the payout tree.
            let payouts = prepared
                .declared_outputs(
                    prepared.template().coinbasevalue,
                    &MergeMiningCommitment::empty(),
                )
                .map_err(|error| error.to_string())?;
            let tree_script = payouts.tree_output().map(|output| output.script_pubkey);
            let mut outputs = payouts
                .outputs
                .iter()
                .map(|pair| pair.address.script_pubkey())
                .chain(tree_script)
                .map(|script_pubkey| TxOut {
                    value: bitcoin::Amount::ZERO,
                    script_pubkey,
                })
                .collect::<Vec<_>>();
            if self.payout_outputs {
                // The requested payout outputs answer the whole output list,
                // so its reservation holds output 0, the padding and the
                // commitment as well, each at its largest.
                let (output_zero, tail) = declared_reservation_outputs();
                outputs.insert(0, output_zero);
                outputs.extend(tail);
            }
            let level = payout_level.map_or(prepared.payout_level(), |choice| {
                choice.level(prepared.spend_cost())
            });
            let token = prepared
                .mining_job_token_at_level(
                    random(),
                    SystemTimeProvider.seconds_since_epoch() as u32,
                    level,
                )
                .map_err(|error| error.to_string())?;
            (token, serialize(&outputs))
        } else {
            (random::<[u8; 32]>().to_vec(), empty_output_list())
        };
        let mut registry = self.registry.lock().expect("job registry lock");
        registry.expire_tokens();
        // Another connection finds out that its token is gone when it names
        // it, as it does with an expired one.
        if let Some((dropped, dropped_token)) = registry.drop_token_for(self.session_id)
            && dropped_token.owner == self.session_id
        {
            self.payout_sets.remove(&dropped);
            // The declaration that waited on the token is over. Its
            // transactions may already be on their way, so the request id
            // is remembered for an ordinary answer (`on_transactions`).
            if let TokenState::AwaitingTransactions { request_id, .. } = dropped_token.state {
                self.pending_declarations.remove(&request_id);
                remember_dropped(&mut self.dropped_declarations, request_id);
            }
        }
        registry.tokens.insert(
            token.clone(),
            JobToken {
                allocated: Instant::now(),
                owner: self.session_id,
                prepared,
                identity,
                state: TokenState::Open { mode },
            },
        );
        drop(registry);
        if !self.large_templates && coinbase_outputs.len() > MAX_CORE_FIELD {
            return Err(format!(
                "job token outputs of {} bytes need the large templates extension (0x4C54)",
                coinbase_outputs.len()
            ));
        }
        let (mut frames, tail) = chunk_frames(&coinbase_outputs, 4, |chunk| {
            large_templates_frame(
                ALLOCATE_MINING_JOB_TOKEN_COINBASE_OUTPUTS,
                false,
                AllocateMiningJobTokenCoinbaseOutputs {
                    request_id,
                    coinbase_tx_outputs_chunk: chunk,
                },
            )
        })?;
        frames.extend(self.respond(
            AllocateMiningJobTokenSuccess {
                request_id,
                mining_job_token: bytes_255(&token)?,
                coinbase_outputs: bytes_field(tail)?,
            },
            MESSAGE_TYPE_ALLOCATE_MINING_JOB_TOKEN_SUCCESS,
        )?);
        Ok(frames)
    }

    /// Take a `DeclareMiningJob`, which ends the pages and suffix chunks
    /// sent for its request id, whatever the answer. A rebuilt coinbase past
    /// `max_coinbase_size` closes the connection before anything is kept.
    fn on_declare(&mut self, request: &DeclareMiningJob) -> Result<Vec<Vec<u8>>, String> {
        let paged = self
            .declared_pages
            .remove(&request.request_id)
            .map(|(ids, _)| ids)
            .unwrap_or_default();
        let suffix_chunks = self.declared_suffixes.take(&request.request_id);
        if self.mode != Some(JobDeclarationMode::FullTemplate) {
            return self.declare_error(
                request.request_id,
                ERROR_CODE_DECLARE_MINING_JOB_INVALID_JOB,
            );
        }
        let token = request.mining_job_token.as_bytes().to_vec();
        let mut registry = self.registry.lock().expect("job registry lock");
        registry.expire_tokens();
        self.pending_declarations.retain(|request_id, token| {
            let held = registry.tokens.contains_key(token);
            if !held {
                remember_dropped(&mut self.dropped_declarations, *request_id);
            }
            held
        });
        if self.pending_declarations.contains_key(&request.request_id) {
            drop(registry);
            return self.declare_error(
                request.request_id,
                ERROR_CODE_DECLARE_MINING_JOB_INVALID_JOB,
            );
        }
        let Some(job_token) = registry.tokens.get(&token).filter(|token| {
            matches!(
                token.state,
                TokenState::Open {
                    mode: JobDeclarationMode::FullTemplate
                }
            )
        }) else {
            drop(registry);
            return self.declare_error(
                request.request_id,
                ERROR_CODE_DECLARE_MINING_JOB_INVALID_MINING_JOB_TOKEN,
            );
        };
        let bounds = job_token
            .prepared
            .as_ref()
            .map(|prepared| ConsensusBounds::of_template(prepared.template()))
            .or_else(|| registry.cache.bounds());
        let max_coinbase_size = bounds.map_or(u64::MAX, |bounds| bounds.max_coinbase_size);
        let prefix = request.coinbase_tx_prefix.as_bytes();
        let suffix = rebuilt_field(
            suffix_chunks,
            request.coinbase_tx_suffix.as_bytes(),
            max_coinbase_size.saturating_sub((prefix.len() + EXTRANONCE_SEPARATOR.len()) as u64),
        )?;
        // A Bitcoin Cash declaration discloses the token leaves behind its
        // output 0 in excess_data, so the node can check, when the job is
        // installed, that they pay its fee and the miner's donation.
        let disclosure = if registry.merge_mining.is_some() {
            match declared_leaves(&suffix, request.excess_data.as_bytes()) {
                Ok(disclosure) => disclosure,
                Err(reason) => {
                    drop(registry);
                    return self.declare_error_with_details(
                        request.request_id,
                        INVALID_COINBASE_TX,
                        reason.as_bytes(),
                    );
                }
            }
        } else {
            Disclosure::default()
        };
        let mut wtxids = paged;
        wtxids.extend(request.wtxid_list.iter().map(|wtxid| {
            let mut bytes = [0u8; 32];
            bytes.copy_from_slice(wtxid.as_bytes());
            bytes
        }));
        if bounds.is_some_and(|bounds| wtxids.len() > bounds.max_transactions()) {
            return Err("declared transactions past the block size limit".into());
        }
        if self.pending_declarations.len() >= 8
            || registry.declared_bytes() + wtxids.len() * 32 + prefix.len() + suffix.len()
                > registry.declared_byte_limit()
        {
            return Err("job declaration limit reached".into());
        }
        // The node holds no transactions of its own, so it asks for all of
        // them, a batch at a time.
        let first = wtxids.len().min(MAX_IDS_PER_MESSAGE);
        registry
            .tokens
            .get_mut(&token)
            .expect("token checked above")
            .state = TokenState::AwaitingTransactions {
            request_id: request.request_id,
            wtxids,
            declaration: Declaration {
                version: request.version,
                prefix: prefix.to_vec(),
                suffix,
                disclosure,
            },
            received: Vec::new(),
            requested: first,
        };
        drop(registry);
        self.pending_declarations.insert(request.request_id, token);
        // The request id names this declaration from now on, not an earlier
        // one whose token was dropped.
        self.dropped_declarations
            .retain(|dropped| *dropped != request.request_id);
        self.missing_transactions_request(request.request_id, 0, first)
    }

    /// Take a `ProvideMissingTransactions.Success`.
    ///
    /// It must hold the transactions the outstanding request asked for, in
    /// order. On a connection that negotiated large templates it may hold
    /// only a prefix of them, the longest that fit one frame, but at least
    /// one; the node then asks for the rest. Once every declared
    /// transaction has arrived, they are sorted into CTOR and the token is
    /// ready.
    ///
    /// Transactions for a declaration whose token expired or was dropped for
    /// another meanwhile get `DeclareMiningJob.Error` with
    /// `invalid-mining-job-token`. Transactions for any other request id
    /// without a pending declaration close the connection.
    fn on_transactions(
        &mut self,
        request: &ProvideMissingTransactionsSuccess,
    ) -> Result<Vec<Vec<u8>>, String> {
        let Some(token) = self.pending_declarations.remove(&request.request_id) else {
            let dropped = self
                .dropped_declarations
                .iter()
                .position(|dropped| *dropped == request.request_id)
                .ok_or("transactions arrived with no open declaration")?;
            self.dropped_declarations.remove(dropped);
            return self.declare_error(
                request.request_id,
                ERROR_CODE_DECLARE_MINING_JOB_INVALID_MINING_JOB_TOKEN,
            );
        };
        let large_templates = self.large_templates;
        let mut registry = self.registry.lock().expect("job registry lock");
        registry.expire_tokens();
        let byte_limit = registry.declared_byte_limit();
        let declared_elsewhere = registry.declared_bytes();
        let Some(job_token) = registry.tokens.get_mut(&token) else {
            drop(registry);
            return self.declare_error(
                request.request_id,
                ERROR_CODE_DECLARE_MINING_JOB_INVALID_MINING_JOB_TOKEN,
            );
        };
        let size_limit = job_token
            .prepared
            .as_ref()
            .map(|prepared| ConsensusBounds::of_template(prepared.template()).block_size_limit);
        let TokenState::AwaitingTransactions {
            request_id,
            wtxids,
            received,
            requested,
            ..
        } = &mut job_token.state
        else {
            return Err("transactions arrived with no open declaration".to_string());
        };
        if *request_id != request.request_id {
            return Err("transactions arrived with no open declaration".to_string());
        }
        let count = request.transaction_list.len();
        let partial = count < *requested;
        if count > *requested || (partial && (!large_templates || count == 0)) {
            return Err("transaction list length does not match the request".to_string());
        }
        let mut revealed_bytes = 0usize;
        for raw in request.transaction_list.iter() {
            let transaction: Transaction =
                deserialize(raw.as_bytes()).map_err(|error| error.to_string())?;
            let wtxid = transaction.compute_wtxid().to_byte_array();
            if wtxid != wtxids[received.len()] {
                return Err("revealed transaction does not match its declared wtxid".to_string());
            }
            revealed_bytes += transaction.total_size();
            received.push(transaction);
        }
        let received_bytes = received.iter().map(Transaction::total_size).sum::<usize>();
        if declared_elsewhere + revealed_bytes > byte_limit
            || size_limit
                .and_then(|limit| usize::try_from(limit).ok())
                .is_some_and(|limit| received_bytes > limit)
        {
            return Err("declared transaction memory limit reached".into());
        }
        if received.len() < wtxids.len() {
            let start = received.len();
            let next = (wtxids.len() - start).min(MAX_IDS_PER_MESSAGE);
            *requested = next;
            let request_id = *request_id;
            drop(registry);
            self.pending_declarations.insert(request_id, token);
            return self.missing_transactions_request(request_id, start, next);
        }
        let mut job_token = registry
            .tokens
            .remove(&token)
            .ok_or("expired-mining-job-token")?;
        let TokenState::AwaitingTransactions {
            received: mut transactions,
            declaration,
            ..
        } = std::mem::replace(
            &mut job_token.state,
            TokenState::Open {
                mode: JobDeclarationMode::FullTemplate,
            },
        )
        else {
            unreachable!("the token was checked to await transactions above");
        };
        sort_ctor(&mut transactions);
        let mut new_token_bytes = token;
        if registry.merge_mining.is_some() {
            new_token_bytes[1..33].copy_from_slice(&random::<[u8; 32]>());
        } else {
            new_token_bytes = random::<[u8; 32]>().to_vec();
        }
        let transactions = Arc::new(transactions);
        let solvable_limit = registry.declared_byte_limit();
        let solvable = job_token.prepared.as_deref().and_then(|prepared| {
            SolvableJob::new(
                prepared,
                &declaration,
                Arc::clone(&transactions),
                &registry.solvable_bytes,
                solvable_limit,
            )
        });
        job_token.state = TokenState::Ready {
            transactions,
            declaration,
        };
        registry.tokens.insert(new_token_bytes.clone(), job_token);
        drop(registry);
        if let Some(job) = solvable {
            self.keep_solvable(job);
        }
        self.respond(
            DeclareMiningJobSuccess {
                request_id: request.request_id,
                new_mining_job_token: bytes_255(&new_token_bytes)?,
            },
            MESSAGE_TYPE_DECLARE_MINING_JOB_SUCCESS,
        )
    }

    /// Keep `job` for `PushSolution`: only jobs on its previous block, at
    /// most `MAX_SOLVABLE_JOBS`, the oldest dropped first.
    fn keep_solvable(&mut self, job: SolvableJob) {
        self.solvable_jobs
            .retain(|kept| kept.prev_hash == job.prev_hash);
        if self.solvable_jobs.len() == MAX_SOLVABLE_JOBS {
            self.solvable_jobs.pop_front();
        }
        self.solvable_jobs.push_back(job);
    }

    /// The block a `PushSolution` in `payload` reports (sv2-spec 6.4.9),
    /// rebuilt from the newest of this connection's Full-Template
    /// declarations it solves.
    ///
    /// `None`, with the connection kept, when none does: a Coinbase-Only
    /// declarator, whose transactions the node never saw, a job on another
    /// previous block, or a header short of the template's target. The
    /// message has no answer. A connection that never set up Job
    /// Declaration, or a payload that does not decode, is an error.
    pub(crate) fn push_solution(&mut self, payload: &mut [u8]) -> Result<Option<Block>, String> {
        if self.mode.is_none() {
            return Err("PushSolution requires a Job Declaration connection".to_string());
        }
        let push = PushSolution::from_bytes(payload).map_err(|error| error.to_string())?;
        let block = self
            .solvable_jobs
            .iter()
            .rev()
            .filter(|job| job.prev_hash.as_byte_array().as_slice() == push.prev_hash.as_bytes())
            .find_map(|job| job.block(&push));
        if block.is_none() {
            debug!("PushSolution solves none of this connection's Full-Template declarations");
        }
        Ok(block)
    }

    fn on_custom_job(&mut self, request: &SetCustomMiningJob) -> Result<Vec<Vec<u8>>, String> {
        if !self.mining {
            return Err("SetCustomMiningJob requires a mining connection".to_string());
        }
        let token = request.token.as_bytes().to_vec();
        let registry = self.registry.lock().expect("job registry lock");
        let ready = matches!(
            registry.tokens.get(&token).map(|token| &token.state),
            Some(TokenState::Ready { .. })
                | Some(TokenState::Open {
                    mode: JobDeclarationMode::CoinbaseOnly,
                })
        );
        if !ready {
            drop(registry);
            return self.respond(
                SetCustomMiningJobError {
                    channel_id: request.channel_id,
                    request_id: request.request_id,
                    error_code: string_field("invalid-mining-job-token")?,
                },
                MESSAGE_TYPE_SET_CUSTOM_MINING_JOB_ERROR,
            );
        }
        drop(registry);
        // A token is not a validated tracker job; never promise rewards for it.
        self.respond(
            SetCustomMiningJobError {
                channel_id: request.channel_id,
                request_id: request.request_id,
                error_code: string_field("job-not-yet-validated")?,
            },
            MESSAGE_TYPE_SET_CUSTOM_MINING_JOB_ERROR,
        )
    }

    fn declare_error(
        &mut self,
        request_id: u32,
        error_code: &'static str,
    ) -> Result<Vec<Vec<u8>>, String> {
        self.declare_error_with_details(request_id, error_code, &[])
    }

    /// A `DeclareMiningJob.Error` saying why in `details`.
    fn declare_error_with_details(
        &mut self,
        request_id: u32,
        error_code: &'static str,
        details: &[u8],
    ) -> Result<Vec<Vec<u8>>, String> {
        self.respond(
            DeclareMiningJobError {
                request_id,
                error_code: string_field(error_code)?,
                error_details: bytes_field(details)?,
            },
            MESSAGE_TYPE_DECLARE_MINING_JOB_ERROR,
        )
    }

    fn respond<T>(&mut self, message: T, message_type: u8) -> Result<Vec<Vec<u8>>, String>
    where
        T: binary_sv2::Serialize + binary_sv2::GetSize,
    {
        Ok(vec![encode_frame(message, message_type)?])
    }
}

impl Drop for Sv2Connection {
    /// A connection that ends takes its tokens out of the registry, so they
    /// stop counting towards [`MAX_JOB_TOKENS`]. A poisoned lock is taken
    /// all the same: this may run while a panic unwinds.
    fn drop(&mut self) {
        self.registry
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drop_session_tokens(self.session_id);
    }
}

/// One complete Stratum V2 message: its extension type with the channel bit
/// cleared (0 for the base protocol), its message type and its payload.
/// The extension type tells an extension's message from a base one of the
/// same type, such as `RequestExtensions` (`0x0001`, `0x00`) from
/// `SetupConnection` (`0x0000`, `0x00`). `channel_message` is the channel
/// bit the frame carried, which an extension message addressed to a channel
/// must set (`0x4C54` `0x06`, wire `0xCC54`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sv2Message {
    pub extension_type: u16,
    pub message_type: u8,
    pub payload: Vec<u8>,
    pub channel_message: bool,
}

impl Sv2Message {
    /// The message read from a frame's header and payload.
    pub(crate) fn from_frame(header: &FrameHeader, payload: &[u8]) -> Self {
        Self {
            extension_type: header.ext_type_without_channel_msg(),
            message_type: header.msg_type(),
            payload: payload.to_vec(),
            channel_message: header.channel_msg(),
        }
    }
}

/// Decode unencrypted `incoming` bytes into complete messages. `inbox`
/// keeps the bytes of a frame that is not complete yet, for the next call
/// with the same `decoder`.
pub(crate) fn decode_plain_frames(
    decoder: &mut Decoder,
    inbox: &mut Vec<u8>,
    incoming: &[u8],
) -> Result<Vec<Sv2Message>, String> {
    inbox.extend_from_slice(incoming);
    let mut messages = Vec::new();
    loop {
        match decoder.next_frame().map_err(|error| error.to_string())? {
            Decoded::Frame(mut frame) => {
                let header = frame.header();
                messages.push(Sv2Message::from_frame(&header, frame.payload()));
            }
            Decoded::Incomplete => {
                let room = decoder.read_len().min(inbox.len());
                if room == 0 {
                    return Ok(messages);
                }
                decoder.read_buf()[..room].copy_from_slice(&inbox[..room]);
                decoder.advance(room).map_err(|error| error.to_string())?;
                inbox.drain(..room);
            }
        }
    }
}

/// Encode one unencrypted frame of extension `extension_type`'s message
/// `message_type`, with the channel bit when the message is for one channel.
/// The header is the base protocol's: the extension type (`u16`, the
/// channel bit its top bit), the message type and the payload length
/// (`u24`), all little-endian.
pub(crate) fn encode_extension_frame(
    extension_type: u16,
    message_type: u8,
    channel_message: bool,
    payload: &[u8],
) -> Result<Vec<u8>, String> {
    let length = u32::try_from(payload.len())
        .ok()
        .filter(|length| *length < 1 << 24)
        .ok_or("Stratum V2 extension message exceeds the frame size")?;
    let extension_type = extension_type | if channel_message { 0x8000 } else { 0 };
    let mut frame = Vec::with_capacity(6 + payload.len());
    frame.extend_from_slice(&extension_type.to_le_bytes());
    frame.push(message_type);
    frame.extend_from_slice(&length.to_le_bytes()[..3]);
    frame.extend_from_slice(payload);
    Ok(frame)
}

/// What a client that must negotiate the large templates extension
/// (`0x4C54`) sent instead, as the warning its refusal logs words it
/// ([`Sv2Connection::refuse_without_large_templates`]).
#[derive(Debug, Clone, Copy)]
pub(crate) enum WithoutLargeTemplates<'a> {
    /// A `RequestExtensions` for these extensions, `0x4C54` not among them;
    /// empty when it asked for none.
    Requested(&'a [u16]),
    /// This message, with no `RequestExtensions` before it.
    Message(&'static str),
}

impl fmt::Display for WithoutLargeTemplates<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Requested([]) => write!(formatter, "requested no extension"),
            Self::Requested(extensions) => write!(
                formatter,
                "requested {} without 0x4C54",
                ExtensionIds(extensions)
            ),
            Self::Message(message) => write!(formatter, "sent {message} without RequestExtensions"),
        }
    }
}

/// `RequestExtensions.Error` for request `request`, listing the
/// `unsupported` extensions it asked for and requiring the large templates
/// extension (`0x4C54`), without which a Bitcoin Cash node does not serve a
/// Job Declaration or work-selection Mining connection (CHIP-2026-12 Serving
/// Bitcoin Cash).
fn large_templates_required_frame(request: u16, unsupported: &[u16]) -> Result<Vec<u8>, String> {
    encode_extension_frame(
        EXTENSIONS_NEGOTIATION,
        REQUEST_EXTENSIONS_ERROR,
        false,
        &extensions_required_error_payload(request, unsupported, &[LARGE_TEMPLATES_EXTENSION]),
    )
}

/// Whether the specification sets the channel bit on frames of this type.
///
/// Messages addressed to one channel carry the bit in their extension type;
/// a client that dispatches by it would misroute a frame without it.
fn is_channel_message(message_type: u8) -> bool {
    matches!(
        message_type,
        MESSAGE_TYPE_NEW_MINING_JOB
            | MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB
            | MESSAGE_TYPE_MINING_SET_NEW_PREV_HASH
            | MESSAGE_TYPE_SET_TARGET
            | MESSAGE_TYPE_SUBMIT_SHARES_STANDARD
            | MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED
            | MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS
            | MESSAGE_TYPE_SUBMIT_SHARES_ERROR
            | MESSAGE_TYPE_SET_CUSTOM_MINING_JOB
            | MESSAGE_TYPE_SET_CUSTOM_MINING_JOB_SUCCESS
            | MESSAGE_TYPE_SET_CUSTOM_MINING_JOB_ERROR
            | MESSAGE_TYPE_UPDATE_CHANNEL
            | MESSAGE_TYPE_UPDATE_CHANNEL_ERROR
            | MESSAGE_TYPE_CLOSE_CHANNEL
    )
}

/// Encode `message` as one unencrypted Stratum V2 frame, setting the channel
/// bit where the specification requires it.
pub(crate) fn encode_frame<T>(message: T, message_type: u8) -> Result<Vec<u8>, String>
where
    T: binary_sv2::Serialize + binary_sv2::GetSize,
{
    let frame =
        MessageFrame::from_message(message, message_type, 0, is_channel_message(message_type))
            .map_err(|error| error.to_string())?;
    Encoder::new()
        .encode(frame)
        .map_err(|error| error.to_string())
}

pub(crate) fn string_field(value: &'static str) -> Result<Str0255<'static>, String> {
    // Every `STR0_255` this node sends, error codes included, is printable
    // ASCII (CHIP-2026-12 Wire Encoding).
    check_printable("STR0_255", value.as_bytes())?;
    value
        .try_into()
        .map_err(|error: binary_sv2::Error| error.to_string())
}

fn bytes_field(value: &[u8]) -> Result<B064K<'_>, String> {
    B064K::new(value).map_err(|error| error.to_string())
}

/// Note in `dropped` that the token of the declaration `request_id` is gone.
/// The oldest note makes room for one past [`MAX_DROPPED_DECLARATIONS`].
fn remember_dropped(dropped: &mut VecDeque<u32>, request_id: u32) {
    if dropped.len() == MAX_DROPPED_DECLARATIONS {
        dropped.pop_front();
    }
    dropped.push_back(request_id);
}

fn bytes_255(value: &[u8]) -> Result<B0255<'_>, String> {
    B0255::new(value).map_err(|error| error.to_string())
}

/// A CompactSize-prefixed output list with no outputs: the single byte zero.
fn empty_output_list() -> Vec<u8> {
    serialize(&Vec::<TxOut>::with_capacity(0))
}

/// Encode `message` as one unencrypted Stratum V2 frame.
#[cfg(test)]
pub fn encode_message<T>(message: T, message_type: u8) -> Result<Vec<u8>, String>
where
    T: binary_sv2::Serialize + binary_sv2::GetSize,
{
    encode_frame(message, message_type)
}

#[cfg(test)]
mod tests;
