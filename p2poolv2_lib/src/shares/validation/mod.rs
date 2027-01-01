// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

mod bitcoin_block_validation;
mod weak_shares;

use crate::shares::weak::WeakShare;
pub use weak_shares::WeakPayoutCache;
pub(crate) use weak_shares::check_weak_shares_match_header;
use weak_shares::{PassedWeakShares, check_weak_shares_size};

use super::share_block::{MAX_POOL_TARGET, ShareHeader};
use crate::accounting::CoinbasePayouts;
#[cfg(test)]
use crate::accounting::payout::coinbase_budget::bch_split_for_commitment;
use crate::accounting::payout::coinbase_budget::{BCH_MAX_TX_SIZE, PayoutSplit, split_for_share};
use crate::accounting::payout::payout_distribution::build_pplns_outputs;
use crate::accounting::payout::payout_levels::PplnsWeights;
use crate::accounting::payout::payout_tree::PayoutTree;
#[cfg(test)]
#[mockall_double::double]
use crate::accounting::payout::sharechain_pplns::PplnsWindow;
#[cfg(not(test))]
use crate::accounting::payout::sharechain_pplns::PplnsWindow;
use crate::accounting::payout::sharechain_pplns::pplns_window::{
    ChainDepths, PayingBlock, WindowError, bitcoin_block_difficulty,
    paying_share_alone_weights_for_header,
};
use crate::config::{BitcoinCashNetwork, Chain, MAX_BASIS_POINTS, MAX_BITCOIN_CASH_CUT};
use crate::node::payout_tree_executor::PayoutTreeSender;
#[cfg(test)]
#[mockall_double::double]
use crate::pool_difficulty::PoolDifficulty;
#[cfg(not(test))]
use crate::pool_difficulty::PoolDifficulty;
use crate::shares::band::{ParentBand, check_share_band};
use crate::shares::bch_asert::{BchAsert, TickInfo};
use crate::shares::bch_headers::BchHeaderRules;
use crate::shares::bch_message_spend::{self, LineChain, LineSource};
use crate::shares::bch_script;
#[cfg(test)]
#[mockall_double::double]
use crate::shares::chain::chain_store_handle::ChainStoreHandle;
#[cfg(not(test))]
use crate::shares::chain::chain_store_handle::ChainStoreHandle;
use crate::shares::coinbase_proof::CoinbaseProof;
use crate::shares::share_block::{
    ShareBlock, ShareTransaction, SpendingPrevouts, extract_spending_prevouts,
    first_coinbase_after_index_zero, is_terminal_blockhash, share_has_token_commitment,
};
use crate::shares::share_commitment::ShareCommitment;
use crate::shares::share_version::{
    BCH_SHARE_VERSION_2, ShareVersionError, VersionTally, check_share_version,
    check_share_version_alone,
};
use crate::shares::transactions::coinbase::{
    build_sharechain_coinbase_for_witness_root, compute_witness_root,
};
use crate::shares::weak_pool::MAX_POOL_WEAK_SHARES;
use crate::sim_overrides;
use crate::store::block_tx_metadata::{BlockMetadata, Status};
use crate::store::dag_store::MAX_UNCLES_DEPTH;
use crate::store::payout_tree::StoredPayoutTree;
use crate::store::transaction_store::{PrevoutCheck, PrevoutRejection};
use crate::store::writer::StoreError;
#[cfg(test)]
use crate::stratum::work::coinbase::build_bitcoin_coinbase_transaction;
use crate::stratum::work::coinbase::{
    CoinbaseFields, build_coinbase, build_declared_coinbase, check_bch_coinbase_limit,
    parse_bitcoin_coinbase_fields,
};
use crate::stratum::work::gbt::compute_merkle_root_from_branches;
use crate::utils::time_provider::{SystemTimeProvider, TimeProvider};
use bitcoin::hashes::Hash as HashTrait;
use bitcoin::{
    Amount, BlockHash, CompactTarget, OutPoint, Target, Transaction, TxMerkleNode,
    transaction::Version,
};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, RwLock};

/// Why a validation check failed, so callers can react appropriately.
///
/// The distinction turns on *when* the check runs and what data it needs:
///
/// - `Consensus`: a rule was broken with all required data present. The block
///   is genuinely invalid and is marked `Invalid`.
/// - `StoreAccess`: a read against the store itself failed -- a RocksDB error
///   or an undecodable row -- or a chain-context check could not read data
///   whose absence can only mean corruption. Those checks run only once a
///   block's parent is validated (the organise worker gates on this), so the
///   organise worker treats this as fatal rather than wrongly marking a valid
///   block Invalid. It must never be used for a verdict a peer's block can
///   provoke, or any peer could shut the node down.
/// - `Recoverable`: a check could not be decided because data it needs is
///   unavailable but can still arrive -- an uncle, the parent, or an ancestor
///   header not yet synced. This is neither a rule violation nor corruption:
///   the block is left for a later retry (the block receiver buffers
///   pre-context dependencies), so it is never marked `Invalid` and never
///   fatal.
/// - `Unresolvable`: a check could not be decided and never will be on this
///   node, because what it needs is gone rather than late -- a PPLNS anchor
///   below the span of confirmed entries the window retains. Retrying cannot
///   help: the window's oldest entry only moves forward with the confirmed
///   tip, so the condition strictly worsens. The block is dropped without a
///   verdict. Never `Invalid`: another node retaining more, or sitting at an
///   earlier tip, may well judge the same block valid, and a permanent verdict
///   would bar its branch forever.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    /// A consensus rule was broken with all required data present.
    Consensus,
    /// A chain-context check could not read data that must exist.
    StoreAccess,
    /// A pre-context check is missing a dependency that can still arrive.
    Recoverable,
    /// A check needs data this node no longer retains, so no retry can decide
    /// it. The block is dropped without a verdict.
    Unresolvable,
}

/// Validation error: a descriptive message plus its failure kind.
#[derive(Debug)]
pub struct ValidationError {
    message: String,
    kind: FailureKind,
    /// The shares the check could not read because this node has not stored
    /// them, as far as it names them.
    missing_shares: Vec<BlockHash>,
}

impl ValidationError {
    /// Create a consensus-violation error. The block is genuinely invalid.
    pub fn consensus(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            kind: FailureKind::Consensus,
            missing_shares: Vec::new(),
        }
    }

    /// Create a store/data-access error: the read failed, or data whose
    /// absence can only mean corruption could not be read. Never use this for
    /// a verdict a peer-supplied block can provoke: the organise worker treats
    /// it as fatal.
    pub fn store_access(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            kind: FailureKind::StoreAccess,
            missing_shares: Vec::new(),
        }
    }

    /// Create a recoverable error: data the check needs (an uncle, the parent,
    /// an ancestor header, or a resolvable PPLNS anchor) is not available, so
    /// the block cannot be judged now. It is left for a later retry, never
    /// marked Invalid and never fatal.
    pub fn recoverable(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            kind: FailureKind::Recoverable,
            missing_shares: Vec::new(),
        }
    }

    /// Create an unresolvable error: the check needs data this node no longer
    /// retains, so no retry can decide it. The block is dropped without a
    /// verdict, never marked Invalid and never fatal.
    pub fn unresolvable(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            kind: FailureKind::Unresolvable,
            missing_shares: Vec::new(),
        }
    }

    /// The failure kind, used by the organise worker to decide between marking
    /// the block Invalid and treating the failure as fatal.
    pub fn kind(&self) -> FailureKind {
        self.kind
    }

    /// The same failure, naming the shares the check could not read because
    /// this node has not stored them, so that the node can ask for them.
    pub fn with_missing_shares(self, missing_shares: Vec<BlockHash>) -> Self {
        Self {
            missing_shares,
            ..self
        }
    }

    /// The shares the check could not read because this node has not stored
    /// them, as far as the failure names them.
    pub fn into_missing_shares(self) -> Vec<BlockHash> {
        self.missing_shares
    }

    /// The same failure, of the same kind, with `context` before its
    /// message: a share failing a check another share it names failed.
    pub fn with_context(self, context: impl fmt::Display) -> Self {
        Self {
            message: format!("{context}: {}", self.message),
            ..self
        }
    }
}

impl fmt::Display for ValidationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.message)
    }
}

impl std::error::Error for ValidationError {}

/// Maximum uncles in a share block header
pub const MAX_UNCLES: usize = 3;

/// Protocol tag for the share chain rules a Bitcoin Cash node added after
/// `payout-holder`: an uncle may have only one nephew on a chain
/// (`validate_uncle_positions`). A node without it accepts a share naming an
/// uncle its parent or grandparent already names, and pays that uncle twice,
/// so the two must not peer.
pub const BCH_UNCLE_ONCE_RULE_TAG: &str = "uncle-once";
/// Protocol tag segment for judging each uncle by the coinbase check it
/// faces as a share (`validate_uncle_coinbases`), never by stored status. A
/// node without it could split the chain or accept a lying unconfirmed uncle
/// whose payout check fails.
pub const BCH_UNCLE_COINBASE_RULE_TAG: &str = "uncle-coinbase";
/// Maximum number of seconds a share timestamp may be ahead of the local clock.
pub const MAX_FUTURE_TIME_SECS: u64 = 120;
/// Number of ancestor share headers used to compute median time past.
pub const MTP_WINDOW: usize = 11;
/// Maximum size of a share block's own transactions (its share coinbase and
/// share transactions), 200 KiB, a number from upstream.
///
/// On Bitcoin, upstream's rule, the bitcoin coinbase the share carries counts
/// towards it too. On Bitcoin Cash the bitcoin coinbase has its own limit,
/// `BCH_MAX_TX_SIZE`, so a coinbase that pays every miner directly fits
/// (`BCH_SHARE_BODY_SIZE_LIMIT`). The header and the coinbase merkle branch
/// are bounded by their decoders.
pub const BLOCK_TXS_SIZE_LIMIT: u32 = 200 * 1024;

/// Bitcoin Cash: the largest share body, a full 1,000,000-byte coinbase
/// (BCH's `MAX_TX_SIZE`; a coinbase is never relayed by BCHN on its own, so
/// the 100,000-byte relay limit never applies to it) plus 200 KiB of share
/// transactions: 1,204,800 bytes. A share-chain rule
/// (`bch-hybrid-payouts.md`, 8.1).
pub const BCH_SHARE_BODY_SIZE_LIMIT: usize = BCH_MAX_TX_SIZE + BLOCK_TXS_SIZE_LIMIT as usize;

/// Protocol tag segment for the Bitcoin Cash share body rule: the bitcoin
/// coinbase and the share transactions are limited apart, at BCH's
/// transaction limit and 200 KiB. A node on the combined 200 KiB rejects a
/// share this node accepts.
pub const BCH_SHARE_BODY_RULE_TAG: &str = "body-1000000-204800";

/// Protocol tag segment for the Bitcoin Cash payout script rule
/// (`validate_payout_scripts`): payee, donation and fee scripts are P2PKH,
/// P2SH20 or P2SH32.
pub const BCH_PAYOUT_SCRIPT_RULE_TAG: &str = "payee-p2pkh-p2sh20-p2sh32";

/// Protocol tag segment for a Bitcoin Cash donation paid to any address
/// (`validate_payout_cuts`): the donation address is a node setting, as on
/// upstream P2Poolv2, and peers check only the rate. Before it every node
/// required one built-in donation key, so a node with the older rules
/// refuses a share whose donation pays another address.
pub const BCH_DONATION_ANY_ADDRESS_RULE_TAG: &str = "donation-any-address";

const _: () = assert!(BCH_SHARE_BODY_SIZE_LIMIT == 1_204_800);
/// Maximum number of transactions allowed in a share block
pub const TXS_COUNT_LIMIT: u32 = 100;
/// Maximum total BIP141 sigop cost allowed in a Bitcoin share block (matches
/// Bitcoin consensus). Bitcoin Cash shares count SigChecks instead
/// ([`BCH_MAX_SHARE_SIGCHECKS`]).
pub const MAX_BLOCK_SIGOPS_COST: usize = 80_000;

/// Bytes of share transactions a Bitcoin Cash share's SigChecks budget is
/// sized for: the 200 KiB of the share body the owner set aside for share
/// transactions beside the coinbase (`docs/architecture/bch-hybrid-payouts.md`,
/// 8.1).
pub const BCH_SHARE_TRANSACTION_SIGCHECK_BYTES: usize = 200 * 1024;

/// Most SigChecks the share transactions of one Bitcoin Cash share may
/// execute: BCH's block density, one per `BYTES_PER_SIGCHECK` (141) bytes,
/// applied to [`BCH_SHARE_TRANSACTION_SIGCHECK_BYTES`]: 1,452. An accepted
/// input runs one SigCheck and takes at least 148 bytes (a P2PKH spend), so
/// the share's byte limit binds first; the budget keeps the share chain
/// within the density BCH allows a block, and replaces Bitcoin's BIP141
/// sigop cost, which charged P2PKH outputs and missed the contract's
/// signature check (audit A13).
pub const BCH_MAX_SHARE_SIGCHECKS: usize =
    BCH_SHARE_TRANSACTION_SIGCHECK_BYTES / bch_script::BYTES_PER_SIGCHECK;

/// Name of the Bitcoin Cash SigChecks budget in protocol strings,
/// `sigchecks3000-1452`: per transaction and per share.
pub fn bch_sig_checks_rule_tag() -> String {
    format!(
        "sigchecks{}-{BCH_MAX_SHARE_SIGCHECKS}",
        bch_script::MAX_TX_SIGCHECKS
    )
}

/// Name of the rule refusing a SegWit witness commitment in a Bitcoin Cash
/// coinbase, in protocol strings.
pub const BCH_NO_SEGWIT_RULE_TAG: &str = "no-segwit";

/// The SigChecks budget of a Bitcoin Cash share's transactions, given each
/// transaction's id and SigChecks: at most `MAX_TX_SIGCHECKS` (3,000, BCH
/// consensus) in one transaction, and at most [`BCH_MAX_SHARE_SIGCHECKS`] in
/// all.
pub(crate) fn check_bch_sig_checks(
    per_transaction: &[(bitcoin::Txid, usize)],
) -> Result<(), ValidationError> {
    let mut total: usize = 0;
    for (txid, sig_checks) in per_transaction {
        if *sig_checks > bch_script::MAX_TX_SIGCHECKS {
            return Err(ValidationError::consensus(format!(
                "Transaction {txid} executes {sig_checks} SigChecks, over the {} a transaction may",
                bch_script::MAX_TX_SIGCHECKS
            )));
        }
        total = total.saturating_add(*sig_checks);
    }
    if total > BCH_MAX_SHARE_SIGCHECKS {
        return Err(ValidationError::consensus(format!(
            "Share transactions execute {total} SigChecks, over the {BCH_MAX_SHARE_SIGCHECKS} a share may"
        )));
    }
    Ok(())
}

/// A nephew's recent ancestry, as uncle validation reads it.
struct RecentAncestry {
    /// The nephew's ancestors within `MAX_UNCLES_DEPTH`.
    ancestors: HashSet<BlockHash>,
    /// Every uncle those ancestors name.
    uncles_of_ancestors: HashSet<BlockHash>,
}

/// The future limit of a weak share a share carries: at most
/// `MAX_FUTURE_TIME_SECS` after the carrying share's own time. Both times are
/// chain data, so every node reaches the same verdict. A carrier whose own
/// time is too far ahead of a node's clock is not stored there yet, so the
/// carrier's time is the one the clock has already held to its limit.
fn check_carried_weak_time(weak_time: u32, carrier_time: u32) -> Result<(), ValidationError> {
    let weak_timestamp = u64::from(weak_time);
    let carrier_timestamp = u64::from(carrier_time);
    if weak_timestamp > carrier_timestamp.saturating_add(MAX_FUTURE_TIME_SECS) {
        return Err(ValidationError::consensus(format!(
            "Weak share timestamp {weak_timestamp} is more than {MAX_FUTURE_TIME_SECS} seconds after its carrier's {carrier_timestamp}"
        )));
    }
    Ok(())
}

/// The future limit of a weak share relayed alone: at most
/// `MAX_FUTURE_TIME_SECS` ahead of `current_time`, the local clock in seconds
/// since the epoch. A weak share ahead of it is early, not invalid: the
/// failure is `Recoverable`, so the weak share is held and checked again, and
/// no verdict on it depends on this node's clock.
fn check_relayed_weak_time(weak_time: u32, current_time: u64) -> Result<(), ValidationError> {
    let weak_timestamp = u64::from(weak_time);
    if weak_timestamp > current_time.saturating_add(MAX_FUTURE_TIME_SECS) {
        return Err(ValidationError::recoverable(format!(
            "Weak share timestamp {weak_timestamp} is more than {MAX_FUTURE_TIME_SECS} seconds ahead of local time {current_time}"
        )));
    }
    Ok(())
}

/// The median time past rule every share timestamp follows: strictly greater
/// than the median of `ancestor_times`, up to `MTP_WINDOW` ancestors ending
/// at the parent. A share with no ancestor times has nothing to be measured
/// against and is rejected; callers always pass at least the parent's time.
/// Shared by full validation and header sync so both apply the same rule.
fn check_median_time_past(share_time: u32, ancestor_times: &[u32]) -> Result<(), ValidationError> {
    if ancestor_times.is_empty() {
        return Err(ValidationError::consensus(format!(
            "Share timestamp {share_time} has no ancestor times to measure median time past against"
        )));
    }
    let mut sorted_times = ancestor_times.to_vec();
    sorted_times.sort_unstable();
    let median = sorted_times[sorted_times.len() / 2];
    if share_time <= median {
        return Err(ValidationError::consensus(format!(
            "Share timestamp {share_time} is not greater than median time past {median}"
        )));
    }
    Ok(())
}

/// The band fields of the stored share `parent_hash` as the parent of the
/// next share (`shares::band`), read from its header alone.
pub(crate) fn stored_parent_band(
    parent_hash: &BlockHash,
    chain_store_handle: &ChainStoreHandle,
) -> Result<ParentBand, StoreError> {
    chain_store_handle
        .get_share_header(parent_hash)
        .map(|header| ParentBand::from_header(&header))
}

/// The times of up to `MTP_WINDOW` stored ancestors ending at `parent_hash`,
/// newest first, following each header's own parent pointer (not the
/// confirmed index), so the answer holds on a fork too. Stops at genesis.
///
/// A missing ancestor header is `Recoverable`: it can still arrive. Any other
/// read failure is `StoreAccess`.
pub(crate) fn stored_ancestor_times(
    parent_hash: BlockHash,
    chain_store_handle: &ChainStoreHandle,
) -> Result<Vec<u32>, ValidationError> {
    let mut ancestor_times = Vec::with_capacity(MTP_WINDOW);
    let mut current = parent_hash;
    while ancestor_times.len() < MTP_WINDOW && !is_terminal_blockhash(&current) {
        let header = chain_store_handle
            .get_share_header(&current)
            .map_err(|err| match err {
                StoreError::NotFound(_) => ValidationError::recoverable(format!(
                    "Ancestor header {current} for MTP check is not in the store: {err}"
                )),
                _ => ValidationError::store_access(format!(
                    "Failed to fetch ancestor header {current} for MTP check: {err}"
                )),
            })?;
        ancestor_times.push(header.time);
        current = header.prev_share_blockhash;
    }
    Ok(ancestor_times)
}

/// Tally the share-version votes of `count` shares, each by its work for the
/// version it desires, starting `skip` shares below `start` (0 starts at
/// `start` itself). Follows each header's own parent pointer, so the answer
/// holds on a fork too, and stops at genesis.
///
/// One header read for each share it passes. The vote that decides whether a
/// share may switch version is `ChainStoreHandle::tally_share_version_votes`,
/// which walks only where the confirmed chain cannot give the span at once;
/// the upgrade watch (`node::upgrade_watch`) also reads the newest shares
/// with `skip = 0`.
pub(crate) fn tally_share_version_votes_between(
    start: BlockHash,
    skip: u32,
    count: u32,
    mut get_share_header: impl FnMut(&BlockHash) -> Result<ShareHeader, StoreError>,
) -> Result<VersionTally, StoreError> {
    let mut current = start;
    for _ in 0..skip {
        if is_terminal_blockhash(&current) {
            return Ok(VersionTally::default());
        }
        current = get_share_header(&current)?.prev_share_blockhash;
    }
    let mut tally = VersionTally::default();
    for _ in 0..count {
        if is_terminal_blockhash(&current) {
            break;
        }
        let header = get_share_header(&current)?;
        tally.add_share(header.share_version, header.bits);
        current = header.prev_share_blockhash;
    }
    Ok(tally)
}

/// Total value the bitcoin coinbase pays out, in satoshis.
///
/// This is the value payout validation divides among the PPLNS window. The
/// coinbase is fixed by the proof of work.
///
/// A total above `Amount::MAX_MONEY`, or one that overflows, is
/// a malformed coinbase.
fn bitcoin_coinbase_value(coinbase: &Transaction) -> Result<u64, ValidationError> {
    coinbase
        .output
        .iter()
        .try_fold(Amount::ZERO, |total, output| {
            total.checked_add(output.value)
        })
        .filter(|total| *total <= Amount::MAX_MONEY)
        .map(Amount::to_sat)
        .ok_or_else(|| {
            ValidationError::consensus("Bitcoin coinbase output total exceeds the money supply")
        })
}

/// The verdict on a share, or a weak share, whose PPLNS window anchored at
/// its parent could not be resolved: none, a retry, or invalid.
fn window_error_verdict(error: WindowError) -> ValidationError {
    match error {
        // The anchor is below the confirmed entries this node's window
        // retains, and the window's oldest entry only moves forward
        // with the confirmed tip, so no retry can bring it back into
        // range. Drop the share without a verdict.
        WindowError::InsufficientEntries { .. } | WindowError::RightsHistoryTooShallow { .. } => {
            ValidationError::unresolvable(format!(
                "Cannot resolve PPLNS window from prev_share_blockhash: {error}"
            ))
        }
        // A store read failed, the ancestry is not stored yet, or a
        // BCH header the window places work with has not arrived;
        // each may resolve later.
        WindowError::ReadFailure(_)
        | WindowError::UnknownBchPrev { .. }
        | WindowError::MissingShares { .. } => ValidationError::recoverable(format!(
            "Failed to resolve PPLNS window from prev_share_blockhash: {error}"
        ))
        .with_missing_shares(error.into_missing_shares()),
        // Fallback arm if a caller outside coinbase reconstruction forwards
        // `WindowError::PaysNoEntry` without building alone weights; coinbase
        // reconstruction handles `PaysNoEntry` directly by paying the paying
        // share alone.
        WindowError::PaysNoEntry { .. } => ValidationError::recoverable(format!(
            "PPLNS window paid no entry for prev_share_blockhash: {error}"
        )),
    }
}

/// Refuse a share whose `time` is more than `MAX_FUTURE_TIME_SECS` ahead
/// of the local clock.
///
/// The verdict depends on the local clock and changes as time passes, so a
/// failure is `Recoverable`: the share is refused, never marked Invalid, and
/// is accepted when offered again once its time has come.
fn check_not_too_far_in_future(
    share_time: u32,
    time_provider: &dyn TimeProvider,
) -> Result<(), ValidationError> {
    let current_time = time_provider.seconds_since_epoch();
    let share_timestamp = u64::from(share_time);
    if share_timestamp > current_time + MAX_FUTURE_TIME_SECS {
        return Err(ValidationError::recoverable(format!(
            "Share timestamp {share_timestamp} is more than {MAX_FUTURE_TIME_SECS} seconds ahead of local time {current_time}"
        )));
    }
    Ok(())
}

/// Check whether a block is in the PPLNS zone (needing full
/// validation) or the prune zone (PoW-only validation).
///
/// The PPLNS zone spans the chain's payout depth (`ChainDepths`), the
/// maturity depth plus the PPLNS window, so every share a coinbase near the
/// tip can pay is fully validated.
///
/// PPLNS zone: block_height > tip_height - payout depth
/// Prune zone: everything else below that height
pub fn is_within_payout_depth(depths: ChainDepths, block_height: u32, tip_height: u32) -> bool {
    depths.is_within_payout_depth(block_height, tip_height)
}

/// Look up a block's height and the candidate tip height from the store,
/// then determine whether the block is in the PPLNS zone.
///
/// Returns `Ok(true)` for PPLNS zone (full validation), `Ok(false)` for
/// prune zone (PoW-only). Defaults to PPLNS zone when metadata is not
/// yet available (race with async store writes for locally mined or
/// recently received blocks). Returns `Err` only for real store
/// failures (Database, ChannelClosed, Serialization).
pub fn check_pplns_zone(
    blockhash: &BlockHash,
    chain_store_handle: &ChainStoreHandle,
    depths: ChainDepths,
) -> Result<bool, String> {
    let block_height = match chain_store_handle.get_block_metadata(blockhash) {
        Ok(metadata) => match metadata.expected_height {
            Some(height) => height,
            None => return Ok(true),
        },
        Err(StoreError::NotFound(_)) => return Ok(true),
        Err(error) => {
            return Err(format!(
                "Failed to get block metadata for {blockhash}: {error}"
            ));
        }
    };
    let candidate_tip = chain_store_handle
        .get_candidate_tip_height()
        .map_err(|error| format!("Failed to get candidate tip height: {error}"))?
        .unwrap_or(0);
    Ok(is_within_payout_depth(depths, block_height, candidate_tip))
}

/// Validate that no transaction after the share coinbase is
/// coinbase-shaped.
///
/// The coinbase is the transaction at index 0. A coinbase-shaped
/// transaction at a later index can only be a copy of another share's
/// coinbase, since a share coinbase carries its weak block hash. It is not
/// part of `validate_body_matches_header`: the header commits to the copy,
/// so the block itself is bad, not a bad copy of it.
///
/// Reads only the block, so `handle_share_block` runs it before the block
/// is buffered or stored; the store would refuse it anyway (see
/// `add_sharechain_txs`). Both validation tiers run it too, so such a block
/// is Invalid at any depth, including below the PPLNS depth, where
/// transactions are not otherwise validated.
pub fn validate_coinbase_only_at_index_zero(share: &ShareBlock) -> Result<(), ValidationError> {
    match first_coinbase_after_index_zero(&share.transactions) {
        Some((position, transaction)) => Err(ValidationError::consensus(format!(
            "Share transaction {} at index {position} is a coinbase; only index 0 may be",
            transaction.compute_txid()
        ))),
        None => Ok(()),
    }
}

/// Trait for share validation operations.
///
/// Provides methods to validate share headers, share blocks, uncles,
/// pool difficulty, and timestamps. Use `DefaultShareValidator` for
/// the production implementation.
pub trait ShareValidator {
    /// Validate that the bitcoin header in the share header meets the pool difficulty.
    ///
    /// Also validates that the advertised bits in the share header match
    /// the pool difficulty as computed by our node.
    ///
    /// Looks up the parent share in the chain store to obtain its height, time,
    /// bits and its own parent's time, then uses the stored pool difficulty to
    /// calculate the expected target for this share. Returns an error if the bitcoin block hash does not
    /// meet the calculated target.
    ///
    /// On Bitcoin Cash the calculated target is the share's minimum, which
    /// its `asert_bits` must equal, and its own bits must lie in the
    /// difficulty band with a band cap one step from the parent's
    /// (`shares::band::check_share_band`); the hash must meet its own bits.
    fn validate_with_pool_difficulty(
        &self,
        share_header: &ShareHeader,
        chain_store_handle: &ChainStoreHandle,
    ) -> Result<(), ValidationError>;

    /// Validate the share block, returning ValidationError in case of failure.
    ///
    /// Returns Ok immediately if the block's metadata status is already
    /// BlockValid, allowing re-scheduled blocks (e.g. children of a
    /// newly validated parent) to skip redundant validation while still
    /// proceeding through organise_block.
    fn validate_share_block(
        &self,
        share: &ShareBlock,
        chain_store_handle: &ChainStoreHandle,
    ) -> Result<(), ValidationError>;

    /// Validate a share block that is below the PPLNS depth (in the
    /// prune zone). Only checks the coinbase proof, that the body matches
    /// the header, that no transaction after the coinbase is coinbase-shaped,
    /// PoW, uncles, block size, and transaction count. Skips
    /// the bitcoin payout, transaction structure, and script validation
    /// since these blocks will not participate in PPLNS accounting.
    fn validate_below_pplns_depth(
        &self,
        share: &ShareBlock,
        chain_store_handle: &ChainStoreHandle,
    ) -> Result<(), ValidationError>;

    /// Validate uncles as a pure function of chain shape: count within
    /// MAX_UNCLES, no duplicates, and the structural position rules, which
    /// include that an uncle may have only one nephew on a chain. Whether an
    /// uncle's block body is stored is checked separately, and only for blocks
    /// inside the PPLNS zone.
    ///
    /// Needs only headers and metadata, never bodies, so it runs before a
    /// peer's header is organised (header sync and block receipt) as well as
    /// during block validation. On Bitcoin organising credits uncle work to
    /// chain work, so an unchecked header could otherwise inflate a branch's
    /// work; on either chain a header that breaks the uncle rules never
    /// becomes a candidate.
    fn validate_uncles(
        &self,
        share_header: &ShareHeader,
        chain_store_handle: &ChainStoreHandle,
    ) -> Result<(), ValidationError>;

    /// Validate a Bitcoin Cash share's version by the share-version vote
    /// (`shares::share_version`): it is its parent's, or the next one with
    /// 60% of the vote span's work behind it. Bitcoin shares carry no
    /// version.
    ///
    /// Runs during block validation and, for a share of version 2 or newer,
    /// before a peer's header is organised (header sync) and before its block
    /// is stored and relayed (block receipt). A node that does not implement a
    /// version disconnects the peer that sends it a share of it, so passing on
    /// a share that switches before the vote allows it would cut this node off
    /// from every peer still on the old version.
    ///
    /// A parent header or height that is not stored yet is `Recoverable`;
    /// any other read failure is `StoreAccess`.
    fn validate_share_version(
        &self,
        share_header: &ShareHeader,
        chain_store_handle: &ChainStoreHandle,
    ) -> Result<(), ValidationError>;

    /// Validate the share timestamp.
    ///
    /// Enforces two rules:
    /// 1. Share `header.time` must be strictly greater than the median time
    ///    of the previous 11 share-chain ancestors (median time past).
    /// 2. Share `header.time` must not be more than `MAX_FUTURE_TIME_SECS`
    ///    seconds ahead of the local clock. This is also checked on arrival
    ///    by `validate_header_on_arrival`; a failure here is
    ///    `Recoverable` (only reachable if the clock moved backwards), never
    ///    a reason to mark the share Invalid.
    fn validate_timestamp(
        &self,
        share: &ShareBlock,
        chain_store_handle: &ChainStoreHandle,
        time_provider: &dyn TimeProvider,
    ) -> Result<(), ValidationError>;

    /// Validate a share header's timestamp before its header is organised, on
    /// the header-sync and block-receipt paths, with the same two rules as
    /// `validate_timestamp`: `header.time` must be greater than the median of
    /// `ancestor_times`, and at most `MAX_FUTURE_TIME_SECS` ahead of this
    /// validator's clock. A time too far ahead is `Recoverable`, as in
    /// `validate_timestamp`: the verdict depends on the local clock.
    ///
    /// `ancestor_times` are the times of up to `MTP_WINDOW` ancestors ending
    /// at the parent, which header sync reads from the batch and the store,
    /// and block receipt from the store (`stored_ancestor_times`).
    /// Every header needs this check before it is organised: blocks below the
    /// full-validation zone never run `validate_timestamp`, and each header's
    /// ASERT target comes from its parent's time.
    fn validate_header_timestamp(
        &self,
        share_header: &ShareHeader,
        ancestor_times: &[u32],
    ) -> Result<(), ValidationError>;

    /// Validate the block's inputs against the rules fixed by the block
    /// itself: no outpoint spent twice within the block, every outpoint
    /// present in the `Outputs` column family, every coinbase root within
    /// `PAYOUT_DEPTH` of this block, and every coinbase output mature at this
    /// block's height. On Bitcoin Cash every non-coinbase transaction must
    /// also be final at this block's height.
    ///
    /// Rules whose answer depends on which branch is confirmed are not checked
    /// here. See the implementation for why.
    fn validate_prevouts(
        &self,
        share: &ShareBlock,
        chain_store_handle: &ChainStoreHandle,
    ) -> Result<(), ValidationError>;

    /// Run validations that depend on the chain context.
    ///
    /// Called by the organise worker just before promoting a block, when the
    /// parent is guaranteed `BlockValid` (or confirmed). The parent may lead or
    /// fork off the confirmed tip, so these checks read the share's own ancestry
    /// (e.g. MTP walks `prev_share_blockhash`) rather than assuming a confirmed
    /// ancestor window.
    fn validate_with_chain_context(
        &self,
        share: &ShareBlock,
        chain_store_handle: &ChainStoreHandle,
        pplns_window: Arc<RwLock<PplnsWindow>>,
    ) -> Result<(), ValidationError>;

    /// Validate a share header when it arrives, before it is stored or relayed.
    ///
    /// The gate every arriving header passes: per header at header sync, and
    /// at the block admission gate in `handle_share_block`. Cheap, with no
    /// parent or store lookups; full pool difficulty and chain-context
    /// validation happen later, once the block is stored.
    ///
    /// Checks donation and fee, the miner address, uncle count, that header's
    /// meets the header's own declared bits target, and that the declared
    /// target is no easier than MAX_POOL_TARGET. On Bitcoin Cash it also
    /// checks the payout scripts, the share version on its own and, for a
    /// token share of version 1, the ASERT header check by the network's pins.
    /// The vote behind the share version and a newer token share's check need
    /// a store and come later (`validate_share_version`,
    /// `validate_share_block`).
    ///
    /// Also refuses a header more than `MAX_FUTURE_TIME_SECS` ahead of the
    /// local clock, with a `Recoverable` error, so a far-future share is
    /// never stored or relayed and its descendants cannot be built on the
    /// easy ASERT target its time would give them.
    fn validate_header_on_arrival(&self, share_header: &ShareHeader)
    -> Result<(), ValidationError>;

    /// The rules of `validate_header_on_arrival` other than the future-time
    /// limit. None reads the local clock, so a share refused on arrival only
    /// for its time passes them: `handle_share_block` keeps its sender.
    fn validate_header_on_arrival_ignoring_clock(
        &self,
        share_header: &ShareHeader,
    ) -> Result<(), ValidationError>;

    /// Validate that the header's share commitment ends the coinbase of its
    /// bitcoin block, using the header's `CoinbaseProof` and `branch`, the
    /// coinbase merkle branch.
    ///
    /// This is what binds a header to its proof of work: without it one
    /// bitcoin header replays under unlimited share fields. It needs no store,
    /// body or PPLNS read, so it runs at the DoS gates beside
    /// `validate_header_on_arrival` -- header sync and block receipt
    /// -- as well as in block validation.
    fn validate_coinbase_proof(
        &self,
        share_header: &ShareHeader,
        branch: &[TxMerkleNode],
    ) -> Result<(), ValidationError>;

    /// Validate that the block's body is the one its header binds.
    ///
    /// The header binds the share transactions through its proof's
    /// `share_witness_root`, which the proof of work commits to: the
    /// non-coinbase transactions must each appear once and have that witness
    /// root, and the share coinbase must be the one the header implies
    /// (`build_sharechain_coinbase_for_witness_root`). On Bitcoin Cash,
    /// non-coinbase share transactions must also carry no witness data. The
    /// bitcoin coinbase must have the txid the header's proof gives and no
    /// witness, which the txid does not cover.
    ///
    /// Part of the ddos prevention gate alongside
    /// `validate_header_on_arrival` and `validate_block_size`: a block's
    /// identity is its header hash, so without this a peer can attach arbitrary
    /// transactions -- up to `BLOCK_TXS_SIZE_LIMIT` of them -- to a block whose
    /// hash says nothing about them, and have the result buffered and stored.
    /// It reads only the block itself, so it runs before the block is buffered
    /// or stored. A failure there means a bad copy of the block, not a bad
    /// block: the copy is dropped and the hash stays fetchable.
    fn validate_body_matches_header(&self, share: &ShareBlock) -> Result<(), ValidationError>;

    /// Validate the size of the share's body: on Bitcoin, its transactions
    /// and its bitcoin coinbase together within `BLOCK_TXS_SIZE_LIMIT`; on
    /// Bitcoin Cash, its transactions within `BLOCK_TXS_SIZE_LIMIT` and the
    /// bitcoin coinbase within BCH's `MAX_TX_SIZE`
    /// (`BCH_SHARE_BODY_SIZE_LIMIT` in all).
    ///
    /// The bitcoin coinbase counts because it is carried and buffered with
    /// the block, and a miner can make it as large as a message allows.
    ///
    /// Part of the ddos prevention gate alongside `validate_header_on_arrival`:
    /// it reads only the block itself, so it can run before the block is
    /// buffered or stored. Without it the only size bound on an
    /// incoming block is the transport's `MAX_P2P_MESSAGE_SIZE`, letting one
    /// minimum-difficulty share pin far more memory than it costs to produce.
    fn validate_block_size(&self, share: &ShareBlock) -> Result<(), ValidationError>;

    /// Return a reference to the pool difficulty anchored at the chain genesis.
    ///
    /// Used by header-sync validation to run ASERT checks without rebuilding a
    /// fresh PoolDifficulty on every batch.
    fn pool_difficulty(&self) -> &PoolDifficulty;

    /// The rules a Bitcoin Cash header from a peer must pass, or `None` on
    /// a Bitcoin node, which ignores carried headers.
    fn bch_header_rules(&self) -> Option<BchHeaderRules>;

    /// Check a weak share (`shares::weak`) before the weak pool keeps or
    /// relays it: every rule but the carrier's, its header rules and its
    /// coinbase paying the PPLNS window anchored at its parent
    /// (`DefaultShareValidator::validate_relayed_weak_share`). `cache` keeps
    /// the window's payouts between weak shares on one template.
    fn validate_weak_share(
        &self,
        weak_share: &WeakShare,
        chain_store_handle: &ChainStoreHandle,
        pplns_window: &RwLock<PplnsWindow>,
        cache: &mut WeakPayoutCache,
    ) -> Result<(), ValidationError>;

    /// Rebuild the Bitcoin Cash coinbase of a share relayed without its
    /// payouts (`ShareWithoutPayouts`): the input of `carried_coinbase`,
    /// which has no outputs, and every output from `header` and the PPLNS
    /// window anchored at its parent for the outputs' total
    /// `coinbase_value`, as a weak share's coinbase is rebuilt
    /// (`DefaultShareValidator::rebuild_coinbase_paying_window`). `cache`
    /// keeps the window's payouts between shares on one parent and template.
    ///
    /// Returns the coinbase only when its txid is the one the header's
    /// coinbase proof gives, so it is the coinbase the miner hashed. Any
    /// error is no verdict on the share: the window may not reach its parent
    /// yet, and a share relayed before its body was validated may carry a
    /// coinbase that does not pay its window, which only the whole share
    /// shows.
    fn rebuild_coinbase_without_payouts(
        &self,
        header: &ShareHeader,
        carried_coinbase: &Transaction,
        coinbase_value: u64,
        chain_store_handle: &ChainStoreHandle,
        pplns_window: &RwLock<PplnsWindow>,
        cache: &mut WeakPayoutCache,
    ) -> Result<Transaction, ValidationError>;
}

/// Production implementation of ShareValidator.
///
/// Stores a `PoolDifficulty` instance initialised at construction time,
/// avoiding repeated builds on each validation call.
pub struct DefaultShareValidator {
    pool_difficulty: PoolDifficulty,
    /// Time provider used to enforce the future-time bound on share timestamps.
    time_provider: Arc<dyn TimeProvider + Send + Sync>,
    /// Which chain's share owner this validator accepts.
    ///
    /// Bitcoin requires a taproot program and a BIP141 witness commitment.
    /// Bitcoin Cash requires a 20-byte P2PKH hash and rejects that commitment.
    chain: Chain,
    /// Easiest share target this validator accepts.
    ///
    /// Bitcoin and the Bitcoin Cash main chain use `MAX_POOL_TARGET`. The mini
    /// chain uses its own easier ceiling so its genesis target is valid.
    target_ceiling: CompactTarget,
    /// The Bitcoin Cash network's ASERT parameters, for the format check of
    /// a token share's bitcoin header. `None` on Bitcoin and on regtest,
    /// which has no ASERT anchor.
    bch_asert: Option<BchAsert>,
    /// Header rules of the Bitcoin Cash network, for carried headers.
    bch_header_rules: Option<BchHeaderRules>,
    /// The Bitcoin Cash network that a signed line names. `None` on Bitcoin.
    bitcoin_cash_network: Option<BitcoinCashNetwork>,
    /// Where the payout tree of each validated share that is a BCH block
    /// goes, to be kept and executed (`node::payout_tree_executor`). `None`
    /// keeps no trees, as in tests and on Bitcoin.
    payout_tree_sink: Option<PayoutTreeSender>,
    /// The weak shares this validator has checked, so that a share carrying
    /// them does not pay for the same checks again. The node's workers share
    /// one validator, and with it this memory.
    passed_weak_shares: PassedWeakShares,
}

impl DefaultShareValidator {
    /// Create a new DefaultShareValidator with the given pool difficulty. Uses
    /// `SystemTimeProvider` for timestamp validation.
    ///
    /// No node-local value decides payout validity: the pool signature is
    /// read from each block's own coinbase, and the PPLNS window below the
    /// immature shares (see `COINBASE_MATURITY`) is the fixed
    /// `PPLNS_WINDOW_SHARES` shares on Bitcoin and, on Bitcoin Cash, is sized
    /// by the difficulty in the share's own bitcoin header (see
    /// `BCH_PPLNS_WINDOW_BLOCKS`).
    pub fn new(pool_difficulty: PoolDifficulty) -> Self {
        Self::with_time_provider(pool_difficulty, Arc::new(SystemTimeProvider))
    }

    /// Create a new DefaultShareValidator with an explicit time provider.
    pub fn with_time_provider(
        pool_difficulty: PoolDifficulty,
        time_provider: Arc<dyn TimeProvider + Send + Sync>,
    ) -> Self {
        Self {
            pool_difficulty,
            time_provider,
            chain: Chain::Bitcoin,
            target_ceiling: CompactTarget::from_consensus(MAX_POOL_TARGET),
            bch_asert: None,
            bch_header_rules: None,
            bitcoin_cash_network: None,
            payout_tree_sink: None,
            passed_weak_shares: PassedWeakShares::with_capacity(MAX_POOL_WEAK_SHARES),
        }
    }

    /// Send the payout tree of every validated share that is a BCH block to
    /// `sink`, whatever the share's later status on the share chain: the
    /// tree is fixed in the block, and someone must execute it after
    /// maturity.
    pub fn with_payout_tree_sink(mut self, sink: PayoutTreeSender) -> Self {
        self.payout_tree_sink = Some(sink);
        self
    }

    /// Hand a found block's payout tree to the sink, if the share is a BCH
    /// block whose coinbase pays some payees through a tree.
    fn record_payout_tree(
        &self,
        share: &ShareBlock,
        coinbase: &Transaction,
        tree: Option<&PayoutTree>,
    ) {
        let (Some(sink), Some(tree)) = (&self.payout_tree_sink, tree) else {
            return;
        };
        if !share.header.meets_bitcoin_difficulty() {
            return;
        }
        let root_output = tree.root_output();
        let Some(root_vout) = coinbase
            .output
            .iter()
            .position(|output| *output == root_output)
        else {
            return;
        };
        let record = StoredPayoutTree::new(
            tree,
            coinbase.compute_txid(),
            u32::try_from(root_vout).expect("a coinbase has far fewer than 2^32 outputs"),
            share.header.bitcoin_header.block_hash(),
            share.header.bitcoin_height,
            share.block_hash(),
        );
        if sink.send(record).is_err() {
            tracing::warn!(
                "The payout tree executor has stopped; the tree of share {} is not kept",
                share.block_hash()
            );
        }
    }

    /// Select the Bitcoin Cash network whose ASERT parameters check a token
    /// share's bitcoin header ([`BchAsert::for_network`]), and whose name is
    /// in a signed line. Without one, or on regtest, the first check is
    /// skipped.
    pub fn with_bitcoin_cash_network(mut self, network: Option<BitcoinCashNetwork>) -> Self {
        self.bch_asert = network.and_then(BchAsert::for_network);
        self.bch_header_rules = network.map(BchHeaderRules::for_network);
        self.bitcoin_cash_network = network;
        self
    }

    /// The share chain that the signed lines in a Bitcoin Cash `share` are
    /// for, or `None` when its version carries none.
    fn line_chain(
        &self,
        share: &ShareBlock,
        chain_store_handle: &ChainStoreHandle,
    ) -> Result<Option<LineChain>, ValidationError> {
        if !share.header.share_version.carries_signed_lines() {
            return Ok(None);
        }
        let genesis = chain_store_handle.get_genesis_blockhash();
        let (network, genesis) = self.bitcoin_cash_network.zip(genesis).ok_or_else(|| {
            ValidationError::store_access(format!(
                "This node knows no network or no genesis share, which a signed line in share {} names",
                share.block_hash()
            ))
        })?;
        Ok(Some(LineChain { network, genesis }))
    }

    /// What the line of `transaction` is written from, or `None` when it is
    /// not signed as one or its share carries none (`line_chain`).
    ///
    /// The heights are the root heights by which prevouts expire. An output
    /// without one, or with no row any more, is a fact about the share's
    /// inputs, as in `check_prevouts` and `collect_spent_outputs`.
    fn line_source(
        line_chain: Option<LineChain>,
        transaction: &Transaction,
        chain_store_handle: &ChainStoreHandle,
    ) -> Result<Option<LineSource>, ValidationError> {
        let height_of = |outpoint: &OutPoint| {
            let (_output, origin) = chain_store_handle
                .get_output_with_origin(outpoint)
                .map_err(|error| match error {
                    StoreError::NotFound(_) => ValidationError::consensus(
                        PrevoutRejection::MissingOutput(*outpoint).to_string(),
                    ),
                    _ => ValidationError::store_access(format!(
                        "Failed to read the height of {outpoint} for a signed line: {error}"
                    )),
                })?;
            origin.coinbase_root_height().ok_or_else(|| {
                ValidationError::consensus(
                    PrevoutRejection::UnknownCoinbaseRoot(*outpoint).to_string(),
                )
            })
        };
        line_chain
            .filter(|_| bch_message_spend::is_signed_as_a_line(transaction))
            .map(|chain| LineSource::read(chain, transaction, height_of))
            .transpose()
    }

    /// Mining on the current chain: a Bitcoin Cash share in the payout zone
    /// needs its BCH prev's header known before it can be paid or pay
    /// others. Until a header arrives, with this share's message or a later
    /// one, the share is `Recoverable`, never invalid: a node that has not
    /// learned the header yet may learn it. The all-zero hash names no block:
    /// only the chain's first share, built locally from the network's first
    /// block, builds on it, and any other share that does is invalid. Shares
    /// below the payout zone are not checked (`validate_below_pplns_depth`),
    /// so a new node syncs old shares its header store does not reach.
    ///
    /// Returns the BCH prev's tick info, `None` on a Bitcoin node and for
    /// the chain's first share.
    fn validate_bch_prev_known(
        &self,
        share_header: &ShareHeader,
        chain_store_handle: &ChainStoreHandle,
    ) -> Result<Option<TickInfo>, ValidationError> {
        if self.bch_header_rules.is_none() {
            return Ok(None);
        }
        let prev = share_header.bitcoin_header.prev_blockhash;
        if prev == BlockHash::all_zeros() {
            if share_header.prev_share_blockhash == BlockHash::all_zeros() {
                return Ok(None);
            }
            return Err(ValidationError::consensus(format!(
                "Share {} builds on no Bitcoin Cash block",
                share_header.block_hash()
            )));
        }
        match chain_store_handle.get_bch_header(&prev) {
            Ok(Some(known)) => Ok(Some(known.tick_info())),
            Ok(None) => Err(ValidationError::recoverable(format!(
                "Bitcoin Cash block {prev} that share {} builds on is not known yet",
                share_header.block_hash()
            ))),
            Err(error) => Err(ValidationError::store_access(format!(
                "Cannot read Bitcoin Cash header {prev}: {error}"
            ))),
        }
    }

    /// Refuse a BIP141 witness commitment output in a Bitcoin Cash coinbase
    /// (audit A18). Bitcoin Cash has no SegWit and BCHN's templates carry no
    /// witness commitment, so an honest builder never adds one; without this
    /// rule the payout rebuild would copy whatever commitment a share
    /// carried. Bitcoin coinbases keep theirs.
    fn validate_no_bch_witness_commitment(
        &self,
        fields: &CoinbaseFields,
    ) -> Result<(), ValidationError> {
        if self.chain == Chain::BitcoinCash && fields.witness_commitment.is_some() {
            return Err(ValidationError::consensus(
                "Bitcoin Cash coinbase carries a SegWit witness commitment",
            ));
        }
        Ok(())
    }

    /// The ASERT format check of a token share's bitcoin header: its nBits
    /// must be what BCH's aserti3-2d gives after its BCH prev, within the
    /// band agreed for merge-mining proofs ([`BchAsert::check_header_bits`]).
    /// A token claim's covenant checks a band too, so a token share outside
    /// it could not be claimed; the share chain refuses it at the header.
    /// No-token shares are not checked: BCHN alone judges their blocks.
    ///
    /// `bch_prev` is the tick info of the share's BCH prev when its header
    /// is known: block validation has it, since a share in the payout zone
    /// waits for its BCH prev (`validate_bch_prev_known`). The header gate
    /// has no store and passes `None`:
    ///
    /// - A share of version 2 or newer is not checked there. Block
    ///   validation checks it with its BCH prev's own ticks, before any share
    ///   is built on it, so no release has to pin a switch.
    /// - A share of version 1 is checked with the network's pins, which give
    ///   the ticks and interval by the share's height. On chipnet they match
    ///   every header on its chain; on mainnet, whose switch is not pinned,
    ///   the gate computes ten-minute blocks and refuses token shares after
    ///   the switch.
    fn validate_token_share_asert(
        &self,
        share_header: &ShareHeader,
        bch_prev: Option<TickInfo>,
    ) -> Result<(), ValidationError> {
        let Some(asert) = self.bch_asert else {
            return Ok(());
        };
        if self.chain != Chain::BitcoinCash || !share_has_token_commitment(share_header) {
            return Ok(());
        }
        if bch_prev.is_none() && share_header.share_version.version >= BCH_SHARE_VERSION_2 {
            return Ok(());
        }
        asert
            .check_header_bits(
                share_header.bitcoin_header.bits,
                share_header.bitcoin_header.time,
                share_header.bitcoin_height,
                bch_prev,
            )
            .map_err(|error| {
                ValidationError::consensus(format!(
                    "Token share's bitcoin header fails the ASERT format check: {error}"
                ))
            })
    }

    /// Select the chain whose share owner this validator accepts.
    ///
    /// The default is Bitcoin, which keeps every existing caller on taproot
    /// shares. A Bitcoin Cash node passes [`Chain::BitcoinCash`].
    pub fn for_chain(mut self, chain: Chain) -> Self {
        self.chain = chain;
        self
    }

    /// Set the easiest share target this validator accepts.
    ///
    /// The default is [`MAX_POOL_TARGET`]. A mini Bitcoin Cash node passes the
    /// mini ceiling so shares on that chain are not rejected as too easy.
    pub fn with_target_ceiling(mut self, target_ceiling: CompactTarget) -> Self {
        self.target_ceiling = target_ceiling;
        self
    }

    /// Validate a share block's transactions: the context-free transaction
    /// checks, then scripts, values and sigops against the outputs they spend.
    ///
    /// Part of [`ShareValidator::validate_share_block`]. Public so tests of
    /// share trading can run the real transaction rules over shares built by
    /// hand, without a proof of work or a bitcoin coinbase.
    pub fn validate_share_transactions(
        &self,
        share: &ShareBlock,
        chain_store_handle: &ChainStoreHandle,
    ) -> Result<(), ValidationError> {
        self.validate_transactions(share)?;
        self.validate_scripts_values_and_sigops(share, chain_store_handle)
    }

    /// Require the block body of every uncle to be stored.
    ///
    /// Only the in-zone tier needs this. A block below the PPLNS zone is
    /// validated on PoW alone -- its own transactions are never read -- so
    /// demanding its uncles' transactions would hold it to a stricter standard
    /// than the block itself.
    ///
    /// Tiering it is also what keeps this in step with the BlockReceiver's
    /// admission gate, which exempts uncles below `prune_height` because their
    /// bodies are never fetched. The two boundaries are a full window apart and
    /// the gap covers the exemption with room to spare: an uncle sits at most
    /// `MAX_UNCLES_DEPTH` below its nephew, so a nephew whose uncle is below
    /// `prune_height` (`tip - 2 * PAYOUT_DEPTH`) is itself far below
    /// the zone boundary (`tip - PAYOUT_DEPTH`) and never reaches
    /// this check. Ungated, such a block is admitted, stored, and then fails
    /// validation forever on a body nothing will ever fetch.
    fn validate_uncle_bodies_present(
        &self,
        share: &ShareBlock,
        chain_store_handle: &ChainStoreHandle,
    ) -> Result<(), ValidationError> {
        for uncle in &share.header.uncles {
            if !chain_store_handle.share_block_exists(uncle) {
                return Err(ValidationError::recoverable(format!(
                    "Uncle {uncle} not found in store"
                )));
            };
        }
        Ok(())
    }

    /// Validate the header rules each uncle would face as a share and that
    /// the header gate cannot decide without a store, by the uncle's own
    /// version: the share-version vote (`validate_share_version`) and, from
    /// version 2, the token check against its BCH prev's own ticks
    /// (`validate_token_share_asert`).
    ///
    /// The window pays an uncle and its nephew's bonus for it, so an uncle no
    /// node accepts as a share must not be paid as one. Its stored status
    /// cannot tell, for the reason `validate_uncle_coinbases` gives, so its
    /// header is checked again here. A version 1 uncle's token header passed
    /// the gate's own check, by the pins, before any node stored it, and is
    /// not held to more.
    ///
    /// Runs where the nephew or the uncle follows a version a vote brought in.
    /// Between version 1 shares the uncle's version is not read, as on nodes
    /// that implement version 1 alone: they accept a nephew whose uncle claims
    /// version 0, so refusing it would split the chain before a vote carries.
    ///
    /// The nephew takes the uncle's verdict kind: a BCH prev not known yet is
    /// `Recoverable`, a broken rule `Consensus`.
    fn validate_uncle_headers(
        &self,
        share: &ShareBlock,
        chain_store_handle: &ChainStoreHandle,
    ) -> Result<(), ValidationError> {
        if self.chain != Chain::BitcoinCash {
            return Ok(());
        }
        for uncle_hash in &share.header.uncles {
            let uncle =
                chain_store_handle
                    .get_share_header(uncle_hash)
                    .map_err(|error| match error {
                        StoreError::NotFound(_) => ValidationError::recoverable(format!(
                            "Uncle {uncle_hash} not found: {error}"
                        )),
                        _ => ValidationError::store_access(format!(
                            "Failed to read the header of uncle {uncle_hash}: {error}"
                        )),
                    })?;
            //* Between version 1 shares it is accepted, as on older nodes.
            if share.header.share_version.follows_a_voted_version()
                || uncle.share_version.follows_a_voted_version()
            {
                self.validate_uncle_header(&uncle, chain_store_handle)
                    .map_err(|error| {
                        error.with_context(format!(
                            "Uncle {uncle_hash} fails a header check it faces as a share"
                        ))
                    })?;
            }
        }
        Ok(())
    }

    /// The checks of [`Self::validate_uncle_headers`] on one uncle's header.
    fn validate_uncle_header(
        &self,
        uncle: &ShareHeader,
        chain_store_handle: &ChainStoreHandle,
    ) -> Result<(), ValidationError> {
        self.validate_share_version(uncle, chain_store_handle)?;
        if uncle.share_version.version < BCH_SHARE_VERSION_2 {
            return Ok(());
        }
        let bch_prev = self.validate_bch_prev_known(uncle, chain_store_handle)?;
        self.validate_token_share_asert(uncle, bch_prev)
    }

    /// Validate each uncle's position relative to the nephew: strictly below
    /// the nephew's height, no deeper than `MAX_UNCLES_DEPTH`, not on the
    /// nephew's own ancestry, and not already an uncle of one of the nephew's
    /// ancestors.
    ///
    /// The depth bound keeps every valid uncle inside the PPLNS window. The
    /// last two rules stop the window paying a block twice, and both are pure
    /// functions of chain shape:
    ///
    /// - The ancestry check is what makes it safe to accept an uncle that
    ///   happens to be on the confirmed chain: a block would otherwise be paid
    ///   as a chain entry and again as an uncle.
    /// - An uncle may have only one nephew on a chain (upstream's
    ///   `validation.adoc`). The window credits every uncle reference it
    ///   walks, so an uncle that the nephew and one of its ancestors both name
    ///   would be paid twice, with two nephew bonuses. Siblings on different
    ///   branches may each name it, since only one of them can stay on the
    ///   chain.
    ///
    /// The nephew's height is derived from its parent (`prev_share_blockhash`),
    /// matching how the other chain-context checks resolve height. Parent and
    /// uncle metadata are read in a single batch to avoid per-uncle lookups.
    fn validate_uncle_positions(
        &self,
        share_header: &ShareHeader,
        chain_store_handle: &ChainStoreHandle,
    ) -> Result<(), ValidationError> {
        if share_header.uncles.is_empty() {
            return Ok(());
        }

        let parent_hash = share_header.prev_share_blockhash;
        let mut hashes = Vec::with_capacity(1 + share_header.uncles.len());
        hashes.push(parent_hash);
        hashes.extend_from_slice(&share_header.uncles);
        let metadata_by_hash: HashMap<BlockHash, BlockMetadata> = chain_store_handle
            .get_block_metadata_batch(&hashes)
            .map_err(|error| {
                ValidationError::store_access(format!(
                    "Failed to read metadata for uncle position check: {error}"
                ))
            })?
            .into_iter()
            .collect();

        let parent_height = metadata_by_hash
            .get(&parent_hash)
            .ok_or_else(|| {
                ValidationError::recoverable(format!(
                    "Parent share {parent_hash} metadata not found for uncle position check"
                ))
            })?
            .expected_height
            .ok_or_else(|| {
                ValidationError::recoverable(format!(
                    "Parent share {parent_hash} has no expected height for uncle position check"
                ))
            })?;
        let nephew_height = parent_height + 1;

        let ancestry = self.collect_recent_ancestry(parent_hash, chain_store_handle)?;

        for uncle in &share_header.uncles {
            let uncle_height = metadata_by_hash
                .get(uncle)
                .ok_or_else(|| {
                    ValidationError::recoverable(format!(
                        "Uncle {uncle} metadata not found for position check"
                    ))
                })?
                .expected_height
                .ok_or_else(|| {
                    ValidationError::recoverable(format!(
                        "Uncle {uncle} has no expected height for position check"
                    ))
                })?;

            if uncle_height >= nephew_height {
                return Err(ValidationError::consensus(format!(
                    "Uncle {uncle} at height {uncle_height} is not below nephew height {nephew_height}"
                )));
            }
            if nephew_height - uncle_height > MAX_UNCLES_DEPTH as u32 {
                return Err(ValidationError::consensus(format!(
                    "Uncle {uncle} at height {uncle_height} is more than {MAX_UNCLES_DEPTH} below nephew height {nephew_height}"
                )));
            }
            if ancestry.ancestors.contains(uncle) {
                return Err(ValidationError::consensus(format!(
                    "Uncle {uncle} is an ancestor of the nephew"
                )));
            }
            if ancestry.uncles_of_ancestors.contains(uncle) {
                return Err(ValidationError::consensus(format!(
                    "Uncle {uncle} is already an uncle of an ancestor of the nephew"
                )));
            }
        }
        Ok(())
    }

    /// Collect the nephew's ancestors within `MAX_UNCLES_DEPTH`, and the
    /// uncles they name, by following parent pointers from `parent_hash` (the
    /// nephew's direct parent).
    ///
    /// The walk covers exactly the heights a valid uncle can occupy, so an
    /// uncle on the nephew's own ancestry is always among the ancestors. It
    /// also covers every ancestor that could have named one of the nephew's
    /// uncles before: such an ancestor sits above the uncle, which is at most
    /// `MAX_UNCLES_DEPTH` below the nephew. The uncle lists come from the
    /// headers the walk already reads.
    fn collect_recent_ancestry(
        &self,
        parent_hash: BlockHash,
        chain_store_handle: &ChainStoreHandle,
    ) -> Result<RecentAncestry, ValidationError> {
        let mut ancestry = RecentAncestry {
            ancestors: HashSet::with_capacity(MAX_UNCLES_DEPTH as usize),
            uncles_of_ancestors: HashSet::with_capacity(MAX_UNCLES_DEPTH as usize * MAX_UNCLES),
        };
        let mut current = parent_hash;
        let mut steps = 0;
        while steps < MAX_UNCLES_DEPTH as usize && !is_terminal_blockhash(&current) {
            ancestry.ancestors.insert(current);
            let header = chain_store_handle.get_share_header(&current).map_err(|_| {
                ValidationError::recoverable(format!(
                    "Ancestor {current} header not found for uncle ancestry check"
                ))
            })?;
            ancestry
                .uncles_of_ancestors
                .extend(header.uncles.iter().copied());
            current = header.prev_share_blockhash;
            steps += 1;
        }
        Ok(ancestry)
    }

    /// Validate that the total number of transactions does not exceed TXS_COUNT_LIMIT.
    fn validate_transaction_count(&self, share: &ShareBlock) -> Result<(), ValidationError> {
        let count = share.transactions.len() as u32;
        if count > TXS_COUNT_LIMIT {
            return Err(ValidationError::consensus(format!(
                "Transaction count {count} exceeds limit of {TXS_COUNT_LIMIT}"
            )));
        }
        Ok(())
    }

    /// Validate scripts, input/output values, and the signature-check budget
    /// for all transactions in the share block.
    ///
    /// Collects spent outputs once per non-coinbase transaction and runs
    /// script verification, input-vs-output value checks, and the budget in
    /// a single pass. The coinbase is exempt from script and value
    /// validation.
    ///
    /// Bitcoin scripts are checked by libbitcoinconsensus and budgeted by
    /// BIP141 sigop cost, the coinbase included. Bitcoin Cash scripts are
    /// checked by [`bch_message_spend::verify_transaction`], because Bitcoin
    /// rules would reject a `SIGHASH_FORKID` or Schnorr signature and accept a
    /// Bitcoin one, and budgeted by BCH's SigChecks
    /// ([`check_bch_sig_checks`]), in which the coinbase and every output
    /// count nothing.
    fn validate_scripts_values_and_sigops(
        &self,
        share: &ShareBlock,
        chain_store_handle: &ChainStoreHandle,
    ) -> Result<(), ValidationError> {
        let mut total_sigop_cost: usize = 0;
        let mut sig_checks = Vec::with_capacity(share.transactions.len().saturating_sub(1));
        let line_chain = match self.chain {
            Chain::BitcoinCash => self.line_chain(share, chain_store_handle)?,
            Chain::Bitcoin => None,
        };

        for (index, transaction) in share.transactions.iter().enumerate() {
            if index == 0 {
                if self.chain == Chain::Bitcoin {
                    let coinbase_sigop_cost = transaction.0.total_sigop_cost(|_outpoint| None);
                    total_sigop_cost = total_sigop_cost.saturating_add(coinbase_sigop_cost);
                }
            } else {
                let txid = transaction.compute_txid();
                let spent_outputs =
                    Self::collect_spent_outputs(transaction, chain_store_handle, &txid)?;
                match self.chain {
                    Chain::BitcoinCash => {
                        let line_source =
                            Self::line_source(line_chain, transaction, chain_store_handle)?;
                        Self::validate_bitcoin_cash_scripts_for_tx(
                            transaction,
                            &spent_outputs,
                            line_source.as_ref(),
                            &txid,
                        )?;
                        sig_checks.push((txid, bch_script::sig_checks(&transaction.0)));
                    }
                    Chain::Bitcoin => {
                        Self::validate_scripts_for_tx(transaction, &spent_outputs, &txid)?;
                        let tx_sigop_cost =
                            Self::compute_transaction_sigop_cost(transaction, &spent_outputs);
                        total_sigop_cost = total_sigop_cost.saturating_add(tx_sigop_cost);
                    }
                }
                Self::validate_input_output_values(transaction, &spent_outputs, &txid)?;
            }
        }

        match self.chain {
            Chain::BitcoinCash => check_bch_sig_checks(&sig_checks),
            Chain::Bitcoin if total_sigop_cost > MAX_BLOCK_SIGOPS_COST => {
                Err(ValidationError::consensus(format!(
                    "Block sigop cost {total_sigop_cost} exceeds maximum {MAX_BLOCK_SIGOPS_COST}"
                )))
            }
            Chain::Bitcoin => Ok(()),
        }
    }

    /// Collect all spent outputs for a transaction from the chain store.
    ///
    /// Uses a batch query to fetch all previous outputs in a single
    /// store call. Taproot verification requires the full set of spent
    /// outputs for signature hashing, so all outputs are collected
    /// upfront. Returns (input_index, TxOut) pairs in input order.
    ///
    /// A prevout absent from the Outputs column family is a fact about the
    /// block's inputs, so it is a consensus failure and the block is marked
    /// Invalid. The BlockReceiver only admits a block once its parent's body
    /// is stored, and that holds inductively for every ancestor above the
    /// prune floor, so every output those blocks created is already in the
    /// Outputs CF by the time this runs: a missing one exists in no block
    /// this node holds. This is the same verdict validate_prevouts reaches
    /// for the same condition through PrevoutCheck::Rejected. Every other
    /// StoreError means the read itself failed, which says nothing about the
    /// block, so it must never invalidate it.
    fn collect_spent_outputs(
        transaction: &ShareTransaction,
        chain_store_handle: &ChainStoreHandle,
        txid: &bitcoin::Txid,
    ) -> Result<Vec<(usize, bitcoin::TxOut)>, ValidationError> {
        chain_store_handle
            .get_all_prevouts(&transaction.0)
            .map_err(|error| match error {
                StoreError::NotFound(_) => ValidationError::consensus(format!(
                    "Failed to look up spent outputs for transaction {txid}: {error}"
                )),
                _ => ValidationError::store_access(format!(
                    "Failed to read spent outputs for transaction {txid}: {error}"
                )),
            })
    }

    /// Verify all input scripts for a single transaction.
    ///
    /// Builds the bitcoinconsensus Utxo slice from the spent outputs and
    /// calls the consensus script verifier for each input. The Utxo
    /// struct holds raw pointers into the TxOut data, so spent_outputs
    /// must remain alive for the duration of verification.
    fn validate_scripts_for_tx(
        transaction: &ShareTransaction,
        spent_outputs: &[(usize, bitcoin::TxOut)],
        txid: &bitcoin::Txid,
    ) -> Result<(), ValidationError> {
        let serialized_tx = bitcoin::consensus::serialize(&transaction.0);

        let utxos: Vec<bitcoinconsensus::Utxo> = spent_outputs
            .iter()
            .map(|(_index, txout)| bitcoinconsensus::Utxo {
                script_pubkey: txout.script_pubkey.as_bytes().as_ptr(),
                script_pubkey_len: txout.script_pubkey.len() as u32,
                value: txout.value.to_sat() as i64,
            })
            .collect();

        for (input_index, spent_output) in spent_outputs {
            bitcoinconsensus::verify(
                spent_output.script_pubkey.as_bytes(),
                spent_output.value.to_sat(),
                &serialized_tx,
                Some(&utxos),
                *input_index,
            )
            .map_err(|error| {
                ValidationError::consensus(format!(
                    "Script verification failed for transaction {txid} input {input_index}: {error:?}"
                ))
            })?;
        }
        Ok(())
    }

    /// Verify the inputs and outputs of a Bitcoin Cash share transaction.
    ///
    /// Inputs: P2PKH spends and claims or refunds of the share-trading
    /// contract, with `SIGHASH_FORKID` ECDSA or Schnorr signatures, and with
    /// a `line_source` those signed as the line written from it. Outputs:
    /// P2PKH or P2SH32, each at or above BCHN's dust threshold. See
    /// [`bch_script`] and [`bch_message_spend`] for the rules.
    fn validate_bitcoin_cash_scripts_for_tx(
        transaction: &ShareTransaction,
        spent_outputs: &[(usize, bitcoin::TxOut)],
        line_source: Option<&LineSource>,
        txid: &bitcoin::Txid,
    ) -> Result<(), ValidationError> {
        bch_message_spend::verify_transaction(&transaction.0, spent_outputs, line_source)
            .and_then(|()| bch_script::verify_outputs(&transaction.0))
            .map_err(|error| {
                ValidationError::consensus(format!(
                    "Script verification failed for transaction {txid}: {error}"
                ))
            })
    }

    /// Check that every non-coinbase transaction is final at `block_height`,
    /// the height of the share that includes it.
    ///
    /// This is what stops a contract refund, whose lock time is the refund
    /// height, from being mined in a share at or below that height.
    fn validate_bitcoin_cash_finality(
        share: &ShareBlock,
        block_height: u32,
    ) -> Result<(), ValidationError> {
        for transaction in share.transactions.iter().skip(1) {
            bch_script::verify_final(&transaction.0, block_height).map_err(|error| {
                ValidationError::consensus(format!(
                    "Transaction {} is not final: {error}",
                    transaction.compute_txid()
                ))
            })?;
        }
        Ok(())
    }

    /// Check that total input value is at least total output value for a
    /// single non-coinbase transaction.
    fn validate_input_output_values(
        transaction: &ShareTransaction,
        spent_outputs: &[(usize, bitcoin::TxOut)],
        txid: &bitcoin::Txid,
    ) -> Result<(), ValidationError> {
        let mut total_input = Amount::ZERO;
        for (_index, txout) in spent_outputs {
            total_input = total_input.checked_add(txout.value).ok_or_else(|| {
                ValidationError::consensus(format!("Transaction {txid} total input value overflow"))
            })?;
        }
        if total_input > Amount::MAX_MONEY {
            return Err(ValidationError::consensus(format!(
                "Transaction {txid} total input value {total_input} exceeds maximum"
            )));
        }

        let mut total_output = Amount::ZERO;
        for output in &transaction.output {
            total_output = total_output.checked_add(output.value).ok_or_else(|| {
                ValidationError::consensus(format!(
                    "Transaction {txid} total output value overflow"
                ))
            })?;
        }

        if total_input < total_output {
            return Err(ValidationError::consensus(format!(
                "Transaction {txid} outputs {total_output} exceed inputs {total_input}"
            )));
        }
        Ok(())
    }

    /// Compute the BIP141 sigop cost for a single transaction given its
    /// spent outputs. Uses `Transaction::total_sigop_cost` which applies
    /// the correct weighting (legacy sigops * 4, witness sigops * 1).
    fn compute_transaction_sigop_cost(
        transaction: &ShareTransaction,
        spent_outputs: &[(usize, bitcoin::TxOut)],
    ) -> usize {
        let mut lookup: HashMap<bitcoin::OutPoint, &bitcoin::TxOut> =
            HashMap::with_capacity(spent_outputs.len());
        for (position, (_input_index, txout)) in spent_outputs.iter().enumerate() {
            let outpoint = transaction.input[position].previous_output;
            lookup.insert(outpoint, txout);
        }
        transaction
            .0
            .total_sigop_cost(|outpoint| lookup.get(outpoint).map(|txout| (*txout).clone()))
    }

    /// Validate each transaction in the share block (context-free checks).
    ///
    /// Checks performed on the block:
    /// - No duplicate transactions
    ///
    /// Checks performed per transaction:
    /// - Has at least one output
    /// - Non-coinbase transactions have at least one input
    /// - No duplicate inputs (non-coinbase only)
    /// - Each output value does not exceed MAX_MONEY
    /// - Total output value does not overflow or exceed MAX_MONEY
    ///
    /// Script validation and signature verification are not performed here
    /// as rust-bitcoin does not provide a script execution engine.
    fn validate_transactions(&self, share: &ShareBlock) -> Result<(), ValidationError> {
        let mut seen_txids = HashSet::with_capacity(share.transactions.len());
        for transaction in &share.transactions {
            let txid = transaction.compute_txid();
            if !seen_txids.insert(txid) {
                return Err(ValidationError::consensus(format!(
                    "Duplicate transaction {txid} in block"
                )));
            }
            if transaction.output.is_empty() {
                return Err(ValidationError::consensus(format!(
                    "Transaction {txid} has no outputs",
                )));
            }

            if !transaction.is_coinbase() && transaction.input.is_empty() {
                return Err(ValidationError::consensus(format!(
                    "Non-coinbase transaction {txid} has no inputs",
                )));
            }

            if !transaction.is_coinbase() {
                let capacity = transaction.input.len();
                let mut seen_outpoints = HashSet::with_capacity(capacity);
                for input in &transaction.input {
                    if !seen_outpoints.insert(input.previous_output) {
                        return Err(ValidationError::consensus(format!(
                            "Transaction {txid} has duplicate input {}",
                            input.previous_output
                        )));
                    }
                }
            }

            let mut total_output = Amount::ZERO;
            for output in &transaction.output {
                if output.value > Amount::MAX_MONEY {
                    return Err(ValidationError::consensus(format!(
                        "Transaction {txid} output value {} exceeds maximum",
                        output.value
                    )));
                }
                total_output = total_output.checked_add(output.value).ok_or_else(|| {
                    ValidationError::consensus(format!(
                        "Transaction {txid} total output value overflow",
                    ))
                })?;
            }
            if total_output > Amount::MAX_MONEY {
                return Err(ValidationError::consensus(format!(
                    "Transaction {txid} total output value {total_output} exceeds maximum",
                )));
            }
        }
        Ok(())
    }

    /// Validate the miner address for this validator's chain.
    ///
    /// Bitcoin accepts a taproot witness program. Bitcoin Cash accepts a
    /// 20-byte P2PKH hash. The header can carry either, and the tag on the
    /// cash form is outside the witness version range, so a Bitcoin decoder
    /// rejects a cash share while still reading an old taproot share.
    fn validate_miner_address(&self, share_header: &ShareHeader) -> Result<(), ValidationError> {
        match (self.chain, share_header.miner_address) {
            (Chain::Bitcoin, owner) if owner.is_taproot() => Ok(()),
            (Chain::BitcoinCash, p2poolv2_wallet::share_owner::ShareOwner::CashP2pkh(_)) => Ok(()),
            (Chain::Bitcoin, _) => Err(ValidationError::consensus(
                "Miner address must be a taproot witness program".to_string(),
            )),
            (Chain::BitcoinCash, _) => Err(ValidationError::consensus(
                "Miner address must be a 20-byte Bitcoin Cash P2PKH hash".to_string(),
            )),
        }
    }

    /// Validate the donation and fee a share takes before the PPLNS split.
    ///
    /// Each is a share of what is left, so each must be at most 100%. On
    /// Bitcoin Cash each must also stay within its own cap,
    /// [`MAX_BITCOIN_CASH_CUT`] (10%); there is no combined cap. The fee is
    /// taken from what the donation leaves, so it too is at most 10% of the
    /// coinbase value. The donation address is the node's own setting, as
    /// on upstream P2Poolv2: peers check the rate, not the address
    /// (`donation-any-address`). Without the cap a node could set a 100%
    /// fee to itself and keep every block it finds while its shares still
    /// earn from everyone else's.
    fn validate_payout_cuts(&self, share_header: &ShareHeader) -> Result<(), ValidationError> {
        let donation = share_header.donation.unwrap_or(0);
        let fee = share_header.fee.unwrap_or(0);
        if donation > MAX_BASIS_POINTS || fee > MAX_BASIS_POINTS {
            return Err(ValidationError::consensus(format!(
                "Share donation {donation} or fee {fee} exceeds {MAX_BASIS_POINTS} basis points"
            )));
        }
        if self.chain != Chain::BitcoinCash {
            return Ok(());
        }
        if donation > MAX_BITCOIN_CASH_CUT || fee > MAX_BITCOIN_CASH_CUT {
            return Err(ValidationError::consensus(format!(
                "Share donation {donation} or fee {fee} exceeds the Bitcoin Cash cap of \
                 {MAX_BITCOIN_CASH_CUT} basis points each"
            )));
        }
        Ok(())
    }

    /// Bitcoin Cash: every address a share header names must be a P2PKH,
    /// P2SH20 or P2SH32 script (`bch_script::is_bch_payout_script`).
    ///
    /// The payee is checked always, the donation and fee addresses when
    /// present, whether or not their cut is zero. A share-chain rule; Bitcoin
    /// headers keep upstream's addresses.
    fn validate_payout_scripts(&self, share_header: &ShareHeader) -> Result<(), ValidationError> {
        if self.chain != Chain::BitcoinCash {
            return Ok(());
        }
        let named = [
            ("payout", Some(&share_header.miner_bitcoin_address)),
            ("donation", share_header.donation_address.as_ref()),
            ("fee", share_header.fee_address.as_ref()),
        ];
        for (role, address) in named {
            if let Some(address) = address
                && !bch_script::is_bch_payout_script(address.script_pubkey().as_bytes())
            {
                return Err(ValidationError::consensus(format!(
                    "Bitcoin Cash share {role} address must be P2PKH, P2SH20 or P2SH32"
                )));
            }
        }
        Ok(())
    }

    /// Validate the bitcoin coinbase by reconstructing it from the share header
    /// fields and verifying the merkle root matches the bitcoin header.
    fn validate_bitcoin_coinbase(
        &self,
        share: &ShareBlock,
        chain_store_handle: &ChainStoreHandle,
        pplns_window: Arc<RwLock<PplnsWindow>>,
    ) -> Result<(), ValidationError> {
        self.validate_bitcoin_payout(share, chain_store_handle, pplns_window)?;
        Ok(())
    }

    /// Validate the bitcoin coinbase against the PPLNS window distribution.
    ///
    /// Computes the expected distribution from the PPLNS window -- the
    /// shares below the share's parent that are mature for this share (see
    /// `COINBASE_MATURITY`), sized from the difficulty in this share's own
    /// bitcoin header on Bitcoin Cash (see `BCH_PPLNS_WINDOW_BLOCKS`) --
    /// reconstructs the expected coinbase transaction, and verifies that the
    /// merkle root computed from the reconstructed coinbase and the template
    /// merkle branches matches the bitcoin header's merkle root.
    ///
    /// The window comes from the same `get_weights_from_start_hash` the
    /// notifier calls, and the difficulty from the same
    /// `bitcoin_block_difficulty`, applied to the bits the notifier's template
    /// put in this header. The share's own version picks the rule its window
    /// pays the main chain by. On Bitcoin Cash the weights carry each payee's
    /// payout level, and the draw is seeded from `prev_share_blockhash`, the
    /// window's anchor, as the notifier seeds it.
    ///
    /// When prev_share_blockhash is not on the confirmed chain (e.g.
    /// during a candidate chain reorg), walks backward through the
    /// store to find the confirmed ancestor and includes the
    /// intermediate candidate entries in the distribution.
    fn validate_bitcoin_payout(
        &self,
        share: &ShareBlock,
        chain_store_handle: &ChainStoreHandle,
        pplns_window: Arc<RwLock<PplnsWindow>>,
    ) -> Result<(), ValidationError> {
        let (reconstructed_coinbase, tree) =
            self.checked_bitcoin_payout(share, chain_store_handle, pplns_window)?;
        self.record_payout_tree(share, &reconstructed_coinbase, tree.as_ref());
        Ok(())
    }

    /// The checks of `validate_bitcoin_payout`, without handing the payout
    /// tree on: the rebuilt coinbase and its tree when `share`'s coinbase is
    /// the one its PPLNS window and fields imply. A pure function of the
    /// share's header, coinbase and template branches and of its ancestors,
    /// never of its share transactions, so it also judges an uncle read back
    /// from the store (`validate_uncle_coinbases`).
    fn checked_bitcoin_payout(
        &self,
        share: &ShareBlock,
        chain_store_handle: &ChainStoreHandle,
        pplns_window: Arc<RwLock<PplnsWindow>>,
    ) -> Result<(Transaction, Option<PayoutTree>), ValidationError> {
        let mut window = pplns_window
            .write()
            .expect("PPLNS window lock poisoned on write");

        let paying_block = PayingBlock::new(
            bitcoin_block_difficulty(share.header.bitcoin_header.bits, window.network()),
            share.header.bitcoin_header.prev_blockhash,
            share.header.share_version.version,
        );
        let address_difficulty_map = match window.get_weights_from_start_hash(
            share.header.prev_share_blockhash,
            paying_block,
            chain_store_handle,
        ) {
            Ok(weights) => weights,
            Err(WindowError::PaysNoEntry { .. }) => {
                paying_share_alone_weights_for_header(&share.header)
                    .map_err(ValidationError::consensus)?
            }
            Err(error) => return Err(window_error_verdict(error)),
        };

        // The total paid out is the bitcoin coinbase's own output total. The
        // admission gate has matched the coinbase to the proof of work, so this
        // is what the miner committed to; the rebuild below checks the payouts
        // divide it as the PPLNS window says.
        let coinbase_value = bitcoin_coinbase_value(&share.bitcoin_coinbase)?;

        let split = split_for_share(self.chain, &share.header);
        let expected_payouts = Self::build_expected_outputs(
            &share.header,
            &address_difficulty_map,
            coinbase_value,
            split,
        )?;
        //* The commitment takes its share transaction root from the header's
        //* coinbase proof, not from the body: the proof of work binds that
        //* root, and `validate_body_matches_header` has tied a full share's
        //* body to it. An uncle comes back from the store, which reads a
        //* failed transaction list as an empty one, so a root from the body
        //* would turn a read fault into a coinbase that does not match.
        let expected_commitment_hash = ShareCommitment::from_share_header_and_root(
            &share.header,
            share.header.coinbase_proof.share_witness_root,
        )
        .hash();
        let reconstructed_coinbase = self.rebuild_bitcoin_coinbase(
            &share.header,
            &share.bitcoin_coinbase,
            &expected_payouts,
            expected_commitment_hash,
        )?;

        if reconstructed_coinbase != share.bitcoin_coinbase {
            return Err(ValidationError::consensus(
                "Bitcoin coinbase is not the coinbase the PPLNS window and share fields imply",
            ));
        }
        // The split keeps room for every other field at its worst case, so
        // only a scriptSig past BCH's 100 bytes can push a coinbase over its
        // limit; a token share's coinbase must also keep its one-byte output
        // count. Both are share-chain rules (`bch-hybrid-payouts.md`, 3.4).
        check_bch_coinbase_limit(&reconstructed_coinbase, split)
            .map_err(|error| ValidationError::consensus(error.to_string()))?;

        let reconstructed_coinbase_txid = reconstructed_coinbase.compute_txid();
        let recomputed_root = compute_merkle_root_from_branches(
            reconstructed_coinbase_txid,
            &share.template_merkle_branches,
        );

        if recomputed_root != share.header.bitcoin_header.merkle_root {
            Err(ValidationError::consensus(
                "Coinbase and template merkle root don't match merkle root",
            ))
        } else {
            Ok((reconstructed_coinbase, expected_payouts.tree))
        }
    }

    /// Validate that every uncle `share` names passes the coinbase check it
    /// would face as a share (`checked_bitcoin_payout`): its PPLNS window
    /// anchored at its own parent, sized and paid by its own bitcoin header,
    /// rebuilt into the coinbase it must carry.
    ///
    /// The window pays an uncle and its nephew's bonus for it, so an uncle
    /// whose coinbase lies would be paid for a share no node accepts. Stored
    /// status cannot decide it: whether a node holds an uncle as `Invalid`
    /// depends on that node's validation progress and confirmed branch, so
    /// two nodes would judge the nephew differently and the chain would
    /// split (`docs/architecture/share-processing-pipeline.md`, uncle
    /// acceptance). The coinbase check is a pure function of the uncle and
    /// its ancestors, and it is the whole check the uncle's pay rests on: an
    /// uncle credits no weak shares.
    ///
    /// The nephew takes the uncle's verdict kind: a coinbase that does not
    /// match is `Consensus`, a missing header or failed read `Recoverable`,
    /// a window below what this node holds `Unresolvable`. An uncle not in
    /// the store is `Recoverable`, as `validate_uncle_bodies_present` has it.
    ///
    /// A Bitcoin Cash rule (`uncle-coinbase`): a Bitcoin share chain keeps
    /// the upstream rules, whose protocol string does not carry it.
    fn validate_uncle_coinbases(
        &self,
        share: &ShareBlock,
        chain_store_handle: &ChainStoreHandle,
        pplns_window: &Arc<RwLock<PplnsWindow>>,
    ) -> Result<(), ValidationError> {
        if self.chain != Chain::BitcoinCash {
            return Ok(());
        }
        for uncle_hash in &share.header.uncles {
            let uncle = chain_store_handle.get_share(uncle_hash).ok_or_else(|| {
                ValidationError::recoverable(format!("Uncle {uncle_hash} not found in store"))
            })?;
            self.checked_bitcoin_payout(&uncle, chain_store_handle, Arc::clone(pplns_window))
                .map_err(|error| {
                    error.with_context(format!(
                        "Uncle {uncle_hash} fails the coinbase check it faces as a share"
                    ))
                })?;
        }
        Ok(())
    }

    /// Rebuild the Bitcoin Cash or Bitcoin coinbase a share header implies
    /// for `expected_payouts` and `expected_commitment_hash`, taking from
    /// `carried_coinbase` only what the header cannot give: its scriptSig's
    /// aux flags, extranonce, nanosecond timestamp and pool signature, and on
    /// Bitcoin its witness commitment.
    ///
    /// A full share passes the coinbase it carries and compares the whole
    /// rebuild with it. A weak share carries only its scriptSig, so it passes
    /// a coinbase with that one input and no outputs and checks the rebuild's
    /// txid against its header's merkle root instead (`validate_weak_share`).
    fn rebuild_bitcoin_coinbase(
        &self,
        header: &ShareHeader,
        carried_coinbase: &Transaction,
        expected_payouts: &CoinbasePayouts,
        expected_commitment_hash: bitcoin::hashes::sha256::Hash,
    ) -> Result<Transaction, ValidationError> {
        // The aux flags, extranonce, nanosecond timestamp, pool signature and
        // witness commitment are read back from the coinbase itself. The
        // admission gate has already matched its txid to the proof of work,
        // so these are the values the miner hashed; rebuilding with them and
        // comparing the whole coinbase leaves only the payouts, the height
        // and the commitment to disagree. The pool signature in particular is
        // a tag, not consensus: nodes configured with different signatures
        // must still agree on validity.
        //
        // Bitcoin Cash puts the merge-mining commitment at output 0: on a
        // pool-built share the root its node built for its miner's token
        // leaves (`pool_merge_mining`) or the exact empty one, the declared
        // one otherwise, so a peer rebuilds it byte for byte. Only its format
        // is checked: no peer knows or needs the tokens behind a root, so
        // share validity never depends on them. A Bitcoin Cash coinbase may
        // not carry a SegWit witness commitment. A declared Bitcoin Cash
        // coinbase has the declarator's scriptSig
        // prefix followed by the 12-byte extranonce, so its extranonce is
        // what follows the prefix in the coinbase the miner hashed.
        if let Some(declared) = &header.bch_coinbase {
            if self.chain != Chain::BitcoinCash {
                return Err(ValidationError::consensus(
                    "Declared BCH coinbase on Bitcoin chain",
                ));
            }
            let script_sig = carried_coinbase
                .input
                .first()
                .map(|input| input.script_sig.as_bytes())
                .unwrap_or_default();
            let extranonce = script_sig.get(declared.prefix.len()..).ok_or_else(|| {
                ValidationError::consensus("Declared BCH coinbase is shorter than its prefix")
            })?;
            build_declared_coinbase(
                expected_payouts,
                header.bitcoin_height,
                expected_commitment_hash,
                extranonce,
                declared,
            )
        } else {
            let fields = parse_bitcoin_coinbase_fields(carried_coinbase).map_err(|error| {
                ValidationError::consensus(format!("Malformed bitcoin coinbase: {error}"))
            })?;
            self.validate_no_bch_witness_commitment(&fields)?;
            if self.chain != Chain::BitcoinCash && header.pool_merge_mining.is_some() {
                return Err(ValidationError::consensus(
                    "Pool-built token root on Bitcoin chain",
                ));
            }
            header
                .check_pool_merge_mining()
                .map_err(ValidationError::consensus)?;
            let merge_mining =
                (self.chain == Chain::BitcoinCash).then(|| header.merge_mining_commitment());
            build_coinbase(
                Version::TWO,
                &expected_payouts.outputs,
                header.bitcoin_height as i64,
                fields.aux_flags,
                fields.witness_commitment.as_ref(),
                &fields.pool_signature,
                Some(expected_commitment_hash),
                fields.nsecs,
                Some(&fields.extranonce),
                merge_mining,
                expected_payouts.tree_output().as_ref(),
            )
        }
        .map_err(|error| ValidationError::consensus(format!("Error building coinbase {error}")))
    }

    /// Build the expected payout outputs from share header donation/fee and PPLNS distribution.
    ///
    /// `split` is the share's: every payee on Bitcoin, the hybrid payout on
    /// Bitcoin Cash at the limit its merge-mining commitment sets, as the
    /// producer built them. Returns the payout tree too, when payees go to
    /// one.
    ///
    /// When the PPLNS window is empty (bootstrap phase), returns an error.
    fn build_expected_outputs(
        share_header: &ShareHeader,
        address_difficulty_map: &PplnsWeights,
        coinbase_value: u64,
        split: PayoutSplit,
    ) -> Result<CoinbasePayouts, ValidationError> {
        build_pplns_outputs(
            coinbase_value,
            address_difficulty_map,
            &share_header.donation_address,
            share_header.donation,
            &share_header.fee_address,
            share_header.fee,
            split,
        )
        .map_err(|error| {
            ValidationError::consensus(format!("Failed to compute payout distribution: {error}"))
        })
    }
}

impl ShareValidator for DefaultShareValidator {
    fn validate_coinbase_proof(
        &self,
        share_header: &ShareHeader,
        branch: &[TxMerkleNode],
    ) -> Result<(), ValidationError> {
        CoinbaseProof::verify(share_header, branch)
            .map_err(|error| ValidationError::consensus(format!("Invalid coinbase proof: {error}")))
    }

    fn validate_body_matches_header(&self, share: &ShareBlock) -> Result<(), ValidationError> {
        let share_witness_root = share.header.coinbase_proof.share_witness_root;
        let (coinbase, other_share_transactions) = share
            .transactions
            .split_first()
            .ok_or_else(|| ValidationError::consensus("Share block has no transactions"))?;

        // A merkle tree pairs the last node of an odd level with itself, so
        // repeating trailing transactions keeps the root (CVE-2012-2459). Any
        // repeat makes the copy a bad copy here, before the root is compared.
        let mut seen_wtxids = HashSet::with_capacity(other_share_transactions.len());
        if let Some(repeated) = other_share_transactions
            .iter()
            .map(|transaction| transaction.compute_wtxid())
            .find(|wtxid| !seen_wtxids.insert(*wtxid))
        {
            return Err(ValidationError::consensus(format!(
                "Share transaction {repeated} appears more than once"
            )));
        }

        let computed_root = compute_witness_root(other_share_transactions);
        if computed_root != share_witness_root {
            return Err(ValidationError::consensus(format!(
                "Share transactions witness root {computed_root} does not match the header's {share_witness_root}"
            )));
        }

        // Bitcoin Cash has no SegWit, so stored transactions are keyed by txid
        // and txid must equal wtxid. Rejecting witness data here stops a
        // witness-stuffed copy from overwriting a valid transaction before
        // full validation runs.
        if self.chain == Chain::BitcoinCash
            && let Some(transaction) = other_share_transactions.iter().find(|transaction| {
                transaction
                    .input
                    .iter()
                    .any(|input| !input.witness.is_empty())
            })
        {
            return Err(ValidationError::consensus(format!(
                "Bitcoin Cash share transaction {} carries witness data",
                transaction.compute_txid()
            )));
        }

        // Rebuild the coinbase this share must carry and compare, rather than
        // checking its fields one at a time. That proves it is the canonical
        // coinbase, not merely a well shaped one, which is what the share unit
        // accounting needs: its txid has to be a function of the share alone.
        // Every input is bound to the proof of work: `miner_address` and the
        // witness root through the share commitment, and the weak block hash
        // is the proof of work itself.
        let expected = build_sharechain_coinbase_for_witness_root(
            &share.header.miner_address,
            share.header.bitcoin_header.block_hash(),
            share_witness_root,
        );
        if coinbase.0 != expected {
            return Err(ValidationError::consensus(
                "Share coinbase is not the coinbase this share's header implies",
            ));
        }

        // The bitcoin coinbase is not in the block hash. Its txid has to be the
        // one the header's proof gives, which the proof of work commits to
        let proof_txid = share
            .header
            .coinbase_proof
            .coinbase_txid_for(&share.header)
            .map_err(|error| {
                ValidationError::consensus(format!("Invalid coinbase proof: {error}"))
            })?;
        let coinbase_txid = share.bitcoin_coinbase.compute_txid();
        if coinbase_txid != proof_txid {
            return Err(ValidationError::consensus(format!(
                "Bitcoin coinbase txid {coinbase_txid} is not the {proof_txid} its header's proof gives"
            )));
        }
        // A txid leaves out the witness, so the txid alone does not fix it.
        // Validate the coinbase has no witness, else an attacker can send
        // conflicting block txs with a coinbase that will make the block Invalid.
        if share
            .bitcoin_coinbase
            .input
            .iter()
            .any(|input| !input.witness.is_empty())
        {
            return Err(ValidationError::consensus(
                "Bitcoin coinbase carries a witness; it is carried as hashed, without one",
            ));
        }
        check_weak_shares_match_header(share)
    }

    fn validate_block_size(&self, share: &ShareBlock) -> Result<(), ValidationError> {
        let transactions_size: usize = share.transactions.iter().map(|tx| tx.total_size()).sum();
        let coinbase_size = share.bitcoin_coinbase.total_size();
        check_weak_shares_size(&share.weak_shares)?;
        if self.chain == Chain::BitcoinCash {
            if transactions_size > BLOCK_TXS_SIZE_LIMIT as usize {
                return Err(ValidationError::consensus(format!(
                    "Share transactions size {transactions_size} exceeds limit of {BLOCK_TXS_SIZE_LIMIT}"
                )));
            }
            if coinbase_size > BCH_MAX_TX_SIZE {
                return Err(ValidationError::consensus(format!(
                    "Bitcoin Cash coinbase size {coinbase_size} exceeds BCH's transaction limit of {BCH_MAX_TX_SIZE}"
                )));
            }
            return Ok(());
        }
        let total_size = transactions_size + coinbase_size;
        if total_size > BLOCK_TXS_SIZE_LIMIT as usize {
            return Err(ValidationError::consensus(format!(
                "Block transactions and bitcoin coinbase size {total_size} exceeds limit of {BLOCK_TXS_SIZE_LIMIT}"
            )));
        }
        Ok(())
    }

    fn pool_difficulty(&self) -> &PoolDifficulty {
        &self.pool_difficulty
    }

    fn bch_header_rules(&self) -> Option<BchHeaderRules> {
        self.bch_header_rules
    }

    fn validate_weak_share(
        &self,
        weak_share: &WeakShare,
        chain_store_handle: &ChainStoreHandle,
        pplns_window: &RwLock<PplnsWindow>,
        cache: &mut WeakPayoutCache,
    ) -> Result<(), ValidationError> {
        self.validate_relayed_weak_share(weak_share, chain_store_handle, pplns_window, cache)
    }

    fn rebuild_coinbase_without_payouts(
        &self,
        header: &ShareHeader,
        carried_coinbase: &Transaction,
        coinbase_value: u64,
        chain_store_handle: &ChainStoreHandle,
        pplns_window: &RwLock<PplnsWindow>,
        cache: &mut WeakPayoutCache,
    ) -> Result<Transaction, ValidationError> {
        let coinbase = {
            let mut window = pplns_window
                .write()
                .expect("PPLNS window lock poisoned on write");
            self.rebuild_coinbase_paying_window(
                header,
                carried_coinbase,
                coinbase_value,
                chain_store_handle,
                &mut window,
                cache,
            )?
        };
        let proof_txid = header
            .coinbase_proof
            .coinbase_txid_for(header)
            .map_err(|error| {
                ValidationError::consensus(format!("Invalid coinbase proof: {error}"))
            })?;
        let coinbase_txid = coinbase.compute_txid();
        if coinbase_txid != proof_txid {
            return Err(ValidationError::consensus(format!(
                "Rebuilt coinbase txid {coinbase_txid} is not the {proof_txid} its header's proof gives"
            )));
        }
        Ok(coinbase)
    }

    fn validate_with_pool_difficulty(
        &self,
        share_header: &ShareHeader,
        chain_store_handle: &ChainStoreHandle,
    ) -> Result<(), ValidationError> {
        self.validate_miner_address(share_header)?;
        self.validate_payout_cuts(share_header)?;
        self.validate_payout_scripts(share_header)?;

        let parent_hash = share_header.prev_share_blockhash;
        let parent = chain_store_handle
            .get_asert_parent(&parent_hash)
            .map_err(|_| {
                ValidationError::recoverable(format!(
                    "Parent share {parent_hash} not found in store"
                ))
            })?;

        let calculated_target = self.pool_difficulty.calculate_target_clamped(parent);
        let target = Target::from_compact(share_header.bits);
        let bitcoin_block_hash = share_header.bitcoin_header.block_hash();

        // Ensure the advertised header bits match the calculated pool target.
        if share_header.minimum_bits() != calculated_target {
            return Err(ValidationError::consensus(format!(
                "Share header bits {:#010x} does not match calculated pool target {:#010x}",
                share_header.minimum_bits().to_consensus(),
                calculated_target.to_consensus()
            )));
        }
        if share_header.carries_band() {
            let parent_band =
                stored_parent_band(&parent_hash, chain_store_handle).map_err(|_| {
                    ValidationError::recoverable(format!(
                        "Parent share {parent_hash} not found in store"
                    ))
                })?;
            check_share_band(share_header, &parent_band).map_err(|error| {
                ValidationError::consensus(format!("Share is outside the difficulty band: {error}"))
            })?;
        }

        if !sim_overrides::pow_meets(target, bitcoin_block_hash) {
            return Err(ValidationError::consensus(format!(
                "Bitcoin block hash {bitcoin_block_hash} does not meet share target {target}"
            )));
        }

        Ok(())
    }

    fn validate_header_on_arrival(
        &self,
        share_header: &ShareHeader,
    ) -> Result<(), ValidationError> {
        check_not_too_far_in_future(share_header.time, self.time_provider.as_ref())?;
        self.validate_header_on_arrival_ignoring_clock(share_header)
    }

    fn validate_header_on_arrival_ignoring_clock(
        &self,
        share_header: &ShareHeader,
    ) -> Result<(), ValidationError> {
        self.validate_miner_address(share_header)?;
        self.validate_payout_cuts(share_header)?;
        self.validate_payout_scripts(share_header)?;
        if share_header.uncles.len() > MAX_UNCLES {
            return Err(ValidationError::consensus(format!(
                "Too many uncles: {} exceeds maximum of {}",
                share_header.uncles.len(),
                MAX_UNCLES
            )));
        }

        let declared_target = Target::from_compact(share_header.bits);
        let max_pool_target = Target::from_compact(self.target_ceiling);
        if declared_target > max_pool_target {
            return Err(ValidationError::consensus(format!(
                "Share target {declared_target} is easier than maximum pool target {max_pool_target}"
            )));
        }

        let bitcoin_block_hash = share_header.bitcoin_header.block_hash();
        if !sim_overrides::pow_meets(declared_target, bitcoin_block_hash) {
            return Err(ValidationError::consensus(format!(
                "Bitcoin block hash {bitcoin_block_hash} does not meet declared target {declared_target}"
            )));
        }

        if self.chain == Chain::BitcoinCash {
            check_share_version_alone(share_header.share_version).map_err(|error| {
                //* After the proof-of-work check, so only a share with real
                //* work behind it can tell the operator to upgrade.
                if let ShareVersionError::Unsupported { version } = error {
                    crate::node::upgrade_watch::note_unsupported_version(version);
                }
                ValidationError::consensus(format!("Invalid share version: {error}"))
            })?;
        }
        // No store here: the pins give the BCH prev's ticks by height.
        //* A share of version 2 or newer waits for its BCH prev instead.
        self.validate_token_share_asert(share_header, None)
    }

    /// Validations run in parallel that don't require the chain context.
    fn validate_share_block(
        &self,
        share: &ShareBlock,
        chain_store_handle: &ChainStoreHandle,
    ) -> Result<(), ValidationError> {
        // A block re-delivered by a peer after it was already validated
        // reaches here again (process_share_block only short-circuits on
        // BlockValid and Invalid). Return Ok so organise_block gets another
        // chance to promote it without re-running validation.
        // Note: validate_and_emit also checks this before calling us,
        // but that check avoids duplicate organise/inv events, while
        // this one avoids redundant validation work if a caller bypasses
        // validate_and_emit.
        if chain_store_handle.has_status(&share.block_hash(), Status::BlockValid) {
            return Ok(());
        }
        //* A body whose weak shares were pruned is a copy for the zone below
        //* the payout depth: the weak share checks here need them whole, and
        //* checking it without them would judge the share on what is missing.
        if share.pruned_weak_shares.is_some() {
            return Err(ValidationError::unresolvable(format!(
                "Share {} has its weak shares pruned; inside the payout depth it is checked with them whole",
                share.block_hash()
            )));
        }
        // The header gate peers run before fetching a share. A share this
        // node mined reaches here without it (stratum, then the validation
        // worker), so without this a local token share would skip the ASERT
        // check every peer applies, and the node would build on a share its
        // peers refuse.
        self.validate_header_on_arrival(&share.header)?;
        self.validate_coinbase_proof(&share.header, &share.template_merkle_branches)?;
        self.validate_body_matches_header(share)?;
        validate_coinbase_only_at_index_zero(share)?;
        self.validate_with_pool_difficulty(&share.header, chain_store_handle)?;
        self.validate_share_version(&share.header, chain_store_handle)?;
        // With the BCH prev known, a token share's band follows the prev's
        // own ticks and next interval, not the pins.
        let bch_prev = self.validate_bch_prev_known(&share.header, chain_store_handle)?;
        self.validate_token_share_asert(&share.header, bch_prev)?;
        self.validate_uncles(&share.header, chain_store_handle)?;
        self.validate_uncle_bodies_present(share, chain_store_handle)?;
        self.validate_uncle_headers(share, chain_store_handle)?;
        self.validate_block_size(share)?;
        self.validate_transaction_count(share)?;
        self.validate_carried_weak_headers(share, chain_store_handle)?;
        self.validate_share_transactions(share, chain_store_handle)
    }

    fn validate_below_pplns_depth(
        &self,
        share: &ShareBlock,
        chain_store_handle: &ChainStoreHandle,
    ) -> Result<(), ValidationError> {
        if chain_store_handle.has_status(&share.block_hash(), Status::BlockValid) {
            return Ok(());
        }
        self.validate_coinbase_proof(&share.header, &share.template_merkle_branches)?;
        self.validate_body_matches_header(share)?;
        validate_coinbase_only_at_index_zero(share)?;
        self.validate_with_pool_difficulty(&share.header, chain_store_handle)?;
        self.validate_share_version(&share.header, chain_store_handle)?;
        self.validate_uncles(&share.header, chain_store_handle)?;
        self.validate_block_size(share)?;
        self.validate_transaction_count(share)?;
        Ok(())
    }

    fn validate_uncles(
        &self,
        share_header: &ShareHeader,
        chain_store_handle: &ChainStoreHandle,
    ) -> Result<(), ValidationError> {
        if share_header.uncles.len() > MAX_UNCLES {
            return Err(ValidationError::consensus(format!(
                "Too many uncles: {} exceeds maximum of {}",
                share_header.uncles.len(),
                MAX_UNCLES
            )));
        }
        let unique_uncles: HashSet<&BlockHash> = share_header.uncles.iter().collect();
        if share_header.uncles.len() != unique_uncles.len() {
            return Err(ValidationError::consensus("Share has duplicate uncles"));
        }
        self.validate_uncle_positions(share_header, chain_store_handle)?;
        Ok(())
    }

    fn validate_share_version(
        &self,
        share_header: &ShareHeader,
        chain_store_handle: &ChainStoreHandle,
    ) -> Result<(), ValidationError> {
        if self.chain != Chain::BitcoinCash {
            return Ok(());
        }
        let parent_hash = share_header.prev_share_blockhash;
        let read_error = |error: StoreError| match error {
            StoreError::NotFound(_) => ValidationError::recoverable(format!(
                "Share version check cannot read ancestry of {parent_hash}: {error}"
            )),
            _ => ValidationError::store_access(format!(
                "Share version check failed to read ancestry of {parent_hash}: {error}"
            )),
        };
        let parent = chain_store_handle
            .get_share_header(&parent_hash)
            .map_err(read_error)?;
        let parent_height = chain_store_handle
            .get_block_metadata(&parent_hash)
            .map_err(read_error)?
            .expected_height
            .ok_or_else(|| {
                ValidationError::recoverable(format!(
                    "Parent {parent_hash} has no height for the share version check"
                ))
            })?;
        check_share_version(
            share_header.share_version,
            parent.share_version.version,
            parent_height,
            || chain_store_handle.tally_share_version_votes(&parent_hash, parent_height),
        )
        .map_err(read_error)?
        .map_err(|error| ValidationError::consensus(format!("Invalid share version: {error}")))
    }

    /// Median time past is the median timestamp of up to MTP_WINDOW
    /// ancestors ending at the parent. Walk the share's own prev-pointer
    /// chain (not the confirmed index) so the check is stable even when the
    /// parent leads or forks off the confirmed tip; stop at genesis
    /// (all-zeros prev) or after MTP_WINDOW ancestors.
    fn validate_timestamp(
        &self,
        share: &ShareBlock,
        chain_store_handle: &ChainStoreHandle,
        time_provider: &dyn TimeProvider,
    ) -> Result<(), ValidationError> {
        check_not_too_far_in_future(share.header.time, time_provider)?;
        let ancestor_times =
            stored_ancestor_times(share.header.prev_share_blockhash, chain_store_handle)?;
        // The walk is empty only when the loop never ran, which needs a terminal
        // (all-zeros) parent pointer: a share claiming to have no parent. The
        // organise worker drops those before validation, because parent_state()
        // finds no metadata for the terminal hash and reports the parent
        // Unknown. So this is a fatal error.
        if ancestor_times.is_empty() {
            return Err(ValidationError::store_access(format!(
                "No ancestor headers found for MTP check from parent {}",
                share.header.prev_share_blockhash
            )));
        }
        check_median_time_past(share.header.time, &ancestor_times)
    }

    fn validate_header_timestamp(
        &self,
        share_header: &ShareHeader,
        ancestor_times: &[u32],
    ) -> Result<(), ValidationError> {
        check_not_too_far_in_future(share_header.time, self.time_provider.as_ref())?;
        check_median_time_past(share_header.time, ancestor_times)
    }

    /// Validation run before promotion, in sequence, as these need the chain
    /// context.
    ///
    /// The prevout rules that depend on which branch is confirmed are not run
    /// here; `recheck_block_prevouts_with_overlay` runs those inside the
    /// confirmation batch. See `validate_prevouts`.
    fn validate_with_chain_context(
        &self,
        share: &ShareBlock,
        chain_store_handle: &ChainStoreHandle,
        pplns_window: Arc<RwLock<PplnsWindow>>,
    ) -> Result<(), ValidationError> {
        self.validate_timestamp(share, chain_store_handle, self.time_provider.as_ref())?;
        self.validate_bitcoin_coinbase(share, chain_store_handle, Arc::clone(&pplns_window))?;
        self.validate_uncle_coinbases(share, chain_store_handle, &pplns_window)?;
        self.validate_carried_weak_coinbases(share, chain_store_handle, &pplns_window)?;
        self.validate_prevouts(share, chain_store_handle)
    }

    /// Validate every input of every non-coinbase transaction in the share
    /// block against the rules that depend only on the block itself:
    ///
    /// 1. No outpoint is spent by more than one input in this block.
    /// 2. Every outpoint exists in the `Outputs` column family.
    /// 3. Every outpoint's coinbase root is within the chain's payout depth of this
    ///    block, so an output stays spendable for a full PPLNS window after
    ///    it matures.
    /// 4. A coinbase output is mature relative to this block's own height.
    /// 5. On Bitcoin Cash, every non-coinbase transaction is final at this
    ///    block's height (`bch_script::verify_final`), so a share-trading
    ///    refund cannot be mined before its refund height.
    ///
    /// Each answer is fixed by the block and by data stamped on the outputs
    /// when they were stored, so a failure is a permanent verdict and the
    /// caller marks the block Invalid.
    ///
    /// Two rules are deliberately absent: whether a prevout's source
    /// transaction is on the confirmed chain, and whether the prevout is
    /// already spent. Both are answered against whichever branch this node has
    /// currently confirmed, and a reorg changes both answers -- a fork block
    /// spending an output the winning branch also spent would be rejected here,
    /// and a permanent Invalid then bars that fork from ever being adopted, no
    /// matter how much work it accumulates. `recheck_block_prevouts_with_overlay`
    /// asks both at confirmation time instead, where `ConfirmationOverlay`
    /// makes the answer relative to the branch actually being adopted, and
    /// `extend_confirmed` / `reorg_confirmed` mark the block Invalid there. This
    /// is the same rule `validate_with_chain_context` states: these checks read
    /// the share's own ancestry rather than assuming a confirmed ancestor window.
    fn validate_prevouts(
        &self,
        share: &ShareBlock,
        chain_store_handle: &ChainStoreHandle,
    ) -> Result<(), ValidationError> {
        let SpendingPrevouts { all_outpoints, .. } = extract_spending_prevouts(&share.transactions)
            .map_err(|duplicate| ValidationError::consensus(duplicate.to_string()))?;
        if all_outpoints.is_empty() {
            return Ok(());
        }
        let parent_hash = share.header.prev_share_blockhash;
        let block_height = chain_store_handle
            .get_block_metadata(&parent_hash)
            .map_err(|error| {
                ValidationError::store_access(format!(
                    "Failed to read validated parent {parent_hash} metadata for prevout checks: {error}"
                ))
            })?
            .expected_height
            .ok_or_else(|| {
                ValidationError::store_access(format!(
                    "Validated parent {parent_hash} has no expected height for prevout checks"
                ))
            })?
            + 1;
        if self.chain == Chain::BitcoinCash {
            Self::validate_bitcoin_cash_finality(share, block_height)?;
        }
        let depths = ChainDepths::for_chain(self.chain);
        let min_coinbase_root_height = block_height.saturating_sub(depths.payout_depth as u32);
        match chain_store_handle
            .check_prevouts(
                &all_outpoints,
                block_height,
                min_coinbase_root_height,
                depths.coinbase_maturity,
            )
            .map_err(|error| {
                ValidationError::store_access(format!("Prevout check failed: {error}"))
            })? {
            PrevoutCheck::Accepted => Ok(()),
            PrevoutCheck::Rejected(rejection) => {
                Err(ValidationError::consensus(rejection.to_string()))
            }
        }
    }
}

// Mock for DefaultShareValidator using mockall.
// Use with #[mockall_double::double] to swap real type for mock in tests.
#[cfg(test)]
mockall::mock! {
    pub DefaultShareValidator {
    }

    impl ShareValidator for DefaultShareValidator {
        fn validate_with_pool_difficulty(
            &self,
            share_header: &ShareHeader,
            chain_store_handle: &ChainStoreHandle,
        ) -> Result<(), ValidationError>;

        fn validate_share_block(
            &self,
            share: &ShareBlock,
            chain_store_handle: &ChainStoreHandle,
        ) -> Result<(), ValidationError>;

        fn validate_below_pplns_depth(
            &self,
            share: &ShareBlock,
            chain_store_handle: &ChainStoreHandle,
        ) -> Result<(), ValidationError>;

        fn validate_uncles(
            &self,
            share_header: &ShareHeader,
            chain_store_handle: &ChainStoreHandle,
        ) -> Result<(), ValidationError>;

        fn validate_share_version(
            &self,
            share_header: &ShareHeader,
            chain_store_handle: &ChainStoreHandle,
        ) -> Result<(), ValidationError>;

        fn validate_timestamp(
            &self,
            share: &ShareBlock,
            chain_store_handle: &ChainStoreHandle,
            time_provider: &dyn TimeProvider,
        ) -> Result<(), ValidationError>;

        fn validate_header_timestamp(
            &self,
            share_header: &ShareHeader,
            ancestor_times: &[u32],
        ) -> Result<(), ValidationError>;

        fn validate_prevouts(
            &self,
            share: &ShareBlock,
            chain_store_handle: &ChainStoreHandle,
        ) -> Result<(), ValidationError>;

        fn validate_with_chain_context(
            &self,
            share: &ShareBlock,
            chain_store_handle: &ChainStoreHandle,
            pplns_window: Arc<RwLock<PplnsWindow>>,
        ) -> Result<(), ValidationError>;

        fn validate_header_on_arrival(
            &self,
            share_header: &ShareHeader,
        ) -> Result<(), ValidationError>;

        fn validate_header_on_arrival_ignoring_clock(
            &self,
            share_header: &ShareHeader,
        ) -> Result<(), ValidationError>;

        fn validate_coinbase_proof(
            &self,
            share_header: &ShareHeader,
            branch: &[TxMerkleNode],
        ) -> Result<(), ValidationError>;

        fn validate_body_matches_header(&self, share: &ShareBlock) -> Result<(), ValidationError>;

        fn validate_block_size(&self, share: &ShareBlock) -> Result<(), ValidationError>;

        fn pool_difficulty(&self) -> &PoolDifficulty;

        fn bch_header_rules(&self) -> Option<BchHeaderRules>;

        fn validate_weak_share(
            &self,
            weak_share: &WeakShare,
            chain_store_handle: &ChainStoreHandle,
            pplns_window: &RwLock<PplnsWindow>,
            cache: &mut WeakPayoutCache,
        ) -> Result<(), ValidationError>;

        fn rebuild_coinbase_without_payouts(
            &self,
            header: &ShareHeader,
            carried_coinbase: &Transaction,
            coinbase_value: u64,
            chain_store_handle: &ChainStoreHandle,
            pplns_window: &RwLock<PplnsWindow>,
            cache: &mut WeakPayoutCache,
        ) -> Result<Transaction, ValidationError>;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounting::OutputPair;
    use crate::accounting::payout::sharechain_pplns::pplns_window::{
        BCH_COINBASE_MATURITY, BCH_PAYOUT_DEPTH, COINBASE_MATURITY, PAYOUT_DEPTH,
        PPLNS_WINDOW_SHARES,
    };
    use crate::config::{EXAMPLE_DONATION_PUBKEY_HASH, example_donation_address};
    use crate::shares::bch_coinbase::BchCoinbase;
    use crate::shares::bch_genesis;
    use crate::shares::bch_headers::KnownBchHeader;
    use crate::shares::bch_htlc::{HtlcContract, secret_hash};
    use crate::shares::bch_message_spend::ShareCoin;
    use crate::shares::bch_trade::{
        Coin, TradeKey, build_claim_transaction, build_lock_transaction, build_refund_transaction,
    };
    use crate::shares::coinbase_limit::CoinbaseLimit;
    use crate::shares::merge_mining::MergeMiningCommitment;
    use crate::shares::share_block::ShareTransaction;
    use crate::shares::share_commitment::ShareCommitment;
    use crate::shares::share_version::{
        BCH_SHARE_VERSION_3, BCH_SHARE_VERSION_4, MAX_SUPPORTED_SHARE_VERSION,
        SHARE_VERSION_VOTE_DEPTH, ShareVersion,
    };
    use crate::shares::weak::PrunedWeakShares;
    use crate::shares::witness_commitment::WitnessCommitment;
    use crate::store::block_tx_metadata::{BlockMetadata, ChainMembership};
    use crate::store::transaction_store::{CoinbaseRoot, OutputOrigin};
    use crate::store::writer::StoreError;
    use crate::stratum::session::{EXTRANONCE1_SIZE, EXTRANONCE2_SIZE};
    use crate::stratum::work::block_template::{BlockTemplate, parse_flags};
    use crate::stratum::work::gbt::build_merkle_branches_for_template;
    use crate::test_utils::{
        BCH_TRANSFER_ECDSA_ALL_WITHOUT_FORK_ID, BCH_TRANSFER_SCHNORR_ALL,
        BCH_TRANSFER_SCRIPT_PUBKEY, PUBKEY_2G, PUBKEY_3G, PUBKEY_4G, PUBKEY_5G, PUBKEY_G,
        TEST_COINBASE_NSECS, TRADE_BUYER_SECRET_KEY, TRADE_SECRET, TRADE_SELLER_SECRET_KEY,
        TestShareBlockBuilder, build_block_from_work_components, build_test_share_paying,
        genesis_for_tests, give_with_a_signed_line, load_share_headers_test_data,
        make_test_address, parse_address_from_string, setup_pool_difficulty_mocks,
        test_coinbase_transaction, test_weak_share_on, token_share_header_after_mainnet_switch,
    };
    use crate::utils::time_provider::TestTimeProvider;
    use bitcoin::Address;
    use bitcoin::consensus::encode::deserialize_hex;
    use bitcoin::pow::Work;
    use bitcoin::script::{Builder, PushBytesBuf};
    use bitcoin::transaction::Version;
    use bitcoin::{
        BlockHash, Network, NetworkKind, OutPoint, PrivateKey, PubkeyHash, ScriptBuf, TxOut, Txid,
        WitnessMerkleNode, hashes::Hash,
    };
    use mockall::predicate::*;
    use p2poolv2_wallet::bch_share::BchShareNetwork;
    use p2poolv2_wallet::payout_address::PayoutAddress;
    use p2poolv2_wallet::share_owner::ShareOwner;
    use std::collections::HashMap;
    use std::sync::{Arc, RwLock};
    use std::time::SystemTime;

    fn validator() -> DefaultShareValidator {
        DefaultShareValidator::new(PoolDifficulty::default())
    }

    fn validator_with(pool_difficulty: PoolDifficulty) -> DefaultShareValidator {
        DefaultShareValidator::new(pool_difficulty)
    }

    /// A Bitcoin Cash share follows its parent's version; a switch needs the
    /// vote depth below it, and a version this build does not implement is
    /// refused at the header gate. Bitcoin shares are not checked.
    #[test]
    fn bitcoin_cash_share_version_follows_the_vote_rule() {
        let parent = TestShareBlockBuilder::new()
            .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
            .build()
            .header;
        let child_of = |parent_version: u32, parent_height: u32| {
            let mut parent = parent.clone();
            parent.share_version.version = parent_version;
            let mut chain_store_handle = ChainStoreHandle::default();
            chain_store_handle
                .expect_get_share_header()
                .returning(move |_| Ok(parent.clone()));
            chain_store_handle
                .expect_get_block_metadata()
                .returning(move |_| Ok(metadata_at_height(parent_height)));
            chain_store_handle
        };
        let mut child = TestShareBlockBuilder::new()
            .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
            .build()
            .header;
        let bch = validator().for_chain(Chain::BitcoinCash);

        bch.validate_share_version(&child, &child_of(1, 10))
            .unwrap();

        // A switch below the vote depth has no history to count.
        child.share_version = ShareVersion {
            version: 2,
            desired_version: 2,
        };
        let error = bch
            .validate_share_version(&child, &child_of(1, SHARE_VERSION_VOTE_DEPTH - 1))
            .unwrap_err();
        assert_eq!(error.kind(), FailureKind::Consensus);
        assert!(error.to_string().contains("vote depth"), "{error}");

        child.share_version = ShareVersion {
            version: MAX_SUPPORTED_SHARE_VERSION + 1,
            desired_version: MAX_SUPPORTED_SHARE_VERSION + 1,
        };
        let error = bch
            .validate_share_version(&child, &child_of(1, 10))
            .unwrap_err();
        assert!(
            error.to_string().contains("newer than this node"),
            "{error}"
        );
        // Bitcoin shares carry no version.
        validator()
            .validate_share_version(&child, &ChainStoreHandle::default())
            .unwrap();
    }

    /// A share of version 2 on a version 1 parent at the vote depth: the
    /// votes below that parent decide it, and 60% of their work is enough.
    #[test]
    fn a_version_switch_passes_with_sixty_percent_of_the_votes_below_its_parent() {
        let child = TestShareBlockBuilder::new()
            .share_version(ShareVersion {
                version: 2,
                desired_version: 2,
            })
            .build()
            .header;
        let work = Work::from_le_bytes([1; 32]);
        let mut tally = VersionTally::default();
        (0..60).for_each(|_| tally.add(2, work));
        (0..40).for_each(|_| tally.add(1, work));
        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_get_share_header()
            .returning(|_| Ok(TestShareBlockBuilder::new().build().header));
        chain_store_handle
            .expect_get_block_metadata()
            .returning(|_| Ok(metadata_at_height(SHARE_VERSION_VOTE_DEPTH)));
        chain_store_handle
            .expect_tally_share_version_votes()
            .with(eq(child.prev_share_blockhash), eq(SHARE_VERSION_VOTE_DEPTH))
            .times(1)
            .returning(move |_, _| Ok(tally.clone()));

        validator()
            .for_chain(Chain::BitcoinCash)
            .validate_share_version(&child, &chain_store_handle)
            .unwrap();
    }

    #[test]
    fn a_version_switch_with_fifty_nine_percent_of_the_votes_is_invalid() {
        let child = TestShareBlockBuilder::new()
            .share_version(ShareVersion {
                version: 2,
                desired_version: 2,
            })
            .build()
            .header;
        let work = Work::from_le_bytes([1; 32]);
        let mut tally = VersionTally::default();
        (0..59).for_each(|_| tally.add(2, work));
        (0..41).for_each(|_| tally.add(1, work));
        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_get_share_header()
            .returning(|_| Ok(TestShareBlockBuilder::new().build().header));
        chain_store_handle
            .expect_get_block_metadata()
            .returning(|_| Ok(metadata_at_height(SHARE_VERSION_VOTE_DEPTH)));
        chain_store_handle
            .expect_tally_share_version_votes()
            .returning(move |_, _| Ok(tally.clone()));

        let error = validator()
            .for_chain(Chain::BitcoinCash)
            .validate_share_version(&child, &chain_store_handle)
            .unwrap_err();
        assert_eq!(error.kind(), FailureKind::Consensus);
        assert!(error.to_string().contains("without 60%"), "{error}");
    }

    /// Votes this node cannot count yet are no verdict on the share, so it
    /// can still arrive later.
    #[test]
    fn a_version_switch_with_a_missing_voter_is_recoverable() {
        let child = TestShareBlockBuilder::new()
            .share_version(ShareVersion {
                version: 2,
                desired_version: 2,
            })
            .build()
            .header;
        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_get_share_header()
            .returning(|_| Ok(TestShareBlockBuilder::new().build().header));
        chain_store_handle
            .expect_get_block_metadata()
            .returning(|_| Ok(metadata_at_height(SHARE_VERSION_VOTE_DEPTH)));
        chain_store_handle
            .expect_tally_share_version_votes()
            .returning(|_, _| Err(StoreError::NotFound("a voter".to_string())));

        let error = validator()
            .for_chain(Chain::BitcoinCash)
            .validate_share_version(&child, &chain_store_handle)
            .unwrap_err();
        assert_eq!(error.kind(), FailureKind::Recoverable);
    }

    #[test]
    fn a_version_switch_whose_votes_cannot_be_read_is_a_store_error() {
        let child = TestShareBlockBuilder::new()
            .share_version(ShareVersion {
                version: 2,
                desired_version: 2,
            })
            .build()
            .header;
        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_get_share_header()
            .returning(|_| Ok(TestShareBlockBuilder::new().build().header));
        chain_store_handle
            .expect_get_block_metadata()
            .returning(|_| Ok(metadata_at_height(SHARE_VERSION_VOTE_DEPTH)));
        chain_store_handle
            .expect_tally_share_version_votes()
            .returning(|_, _| Err(StoreError::Database("read failed".to_string())));

        let error = validator()
            .for_chain(Chain::BitcoinCash)
            .validate_share_version(&child, &chain_store_handle)
            .unwrap_err();
        assert_eq!(error.kind(), FailureKind::StoreAccess);
    }

    /// BCH's SigChecks budget: at most 3,000 in one transaction and 1,452
    /// (200 KiB / 141) in a share's transactions.
    #[test]
    fn bitcoin_cash_share_transactions_are_budgeted_by_sig_checks() {
        let txid = |byte: u8| bitcoin::Txid::from_byte_array([byte; 32]);
        assert_eq!(BCH_MAX_SHARE_SIGCHECKS, 1_452);
        check_bch_sig_checks(&[]).unwrap();
        // 3,000 in one transaction is within BCH's transaction limit but over
        // the share's density budget, which binds first.
        let error = check_bch_sig_checks(&[(txid(1), bch_script::MAX_TX_SIGCHECKS)]).unwrap_err();
        assert!(error.to_string().contains("a share may"), "{error}");
        let error =
            check_bch_sig_checks(&[(txid(1), bch_script::MAX_TX_SIGCHECKS + 1)]).unwrap_err();
        assert_eq!(error.kind(), FailureKind::Consensus);
        assert!(error.to_string().contains("a transaction may"), "{error}");
        check_bch_sig_checks(&[(txid(1), 1_000), (txid(2), 452)]).unwrap();
        let error = check_bch_sig_checks(&[(txid(1), 1_000), (txid(2), 453)]).unwrap_err();
        assert!(error.to_string().contains("a share may"), "{error}");
    }

    /// A Bitcoin Cash coinbase carrying a BIP141 witness commitment is
    /// refused; the same coinbase is fine on Bitcoin, and a Bitcoin Cash
    /// coinbase without one passes.
    #[test]
    fn bitcoin_cash_coinbase_with_a_witness_commitment_is_refused() {
        let witness_commitment =
            WitnessCommitment::from_hex(&format!("6a24aa21a9ed{}", "ab".repeat(32))).unwrap();
        let build = |witness: Option<&WitnessCommitment>| {
            build_coinbase(
                Version::TWO,
                &[OutputPair {
                    address: crate::test_utils::make_test_address(1),
                    amount: Amount::from_sat(312_500_000),
                }],
                900_000,
                PushBytesBuf::new(),
                witness,
                b"P2Poolv2",
                Some(bitcoin::hashes::sha256::Hash::all_zeros()),
                0,
                Some(&[0u8; 12]),
                Some(MergeMiningCommitment::empty()),
                None,
            )
            .unwrap()
        };
        let with_commitment =
            parse_bitcoin_coinbase_fields(&build(Some(&witness_commitment))).unwrap();
        assert_eq!(with_commitment.witness_commitment, Some(witness_commitment));
        let bch = validator().for_chain(Chain::BitcoinCash);
        let error = bch
            .validate_no_bch_witness_commitment(&with_commitment)
            .unwrap_err();
        assert_eq!(error.kind(), FailureKind::Consensus);
        assert!(error.to_string().contains("SegWit"), "{error}");
        validator()
            .validate_no_bch_witness_commitment(&with_commitment)
            .unwrap();
        let without = parse_bitcoin_coinbase_fields(&build(None)).unwrap();
        bch.validate_no_bch_witness_commitment(&without).unwrap();
    }

    /// A token share's bitcoin header must pass the ASERT format check on a
    /// network with an anchor; a no-token share and regtest are not checked.
    /// The header is real chipnet block 300,002 (bits `0x1c34e28b`).
    #[test]
    fn token_share_bitcoin_header_must_pass_the_asert_format_check() {
        let chipnet_block: bitcoin::block::Header = bitcoin::consensus::deserialize(
            &hex::decode(concat!(
                "00000020c5d7d2b0ceec4b1abd7e0959658bf74bce9d1612964b22006ff81557",
                "00000000d60d4fce09b3478d9d674fb1066d99c43f785fe7227145d792f64c63",
                "00e9c729f383d1698be2341c38f1a94a"
            ))
            .unwrap(),
        )
        .unwrap();
        let mut header = TestShareBlockBuilder::new().build().header;
        header.bitcoin_header = chipnet_block;
        header.bitcoin_height = 300_002;
        header.bch_coinbase = Some(crate::shares::bch_coinbase::BchCoinbase {
            prefix: Builder::new().push_int(300_002).into_bytes(),
            merge_mining: MergeMiningCommitment {
                root: [0x01; 32],
                height: 0,
                salt: 0,
            },
        });
        let chipnet = validator()
            .for_chain(Chain::BitcoinCash)
            .with_bitcoin_cash_network(Some(BitcoinCashNetwork::Chipnet));
        chipnet.validate_token_share_asert(&header, None).unwrap();

        // 256 times harder than ASERT gives is outside the band.
        let mut hard = header.clone();
        hard.bitcoin_header.bits = CompactTarget::from_consensus(0x1b34_e28b);
        let error = chipnet.validate_token_share_asert(&hard, None).unwrap_err();
        assert_eq!(error.kind(), FailureKind::Consensus);
        assert!(error.to_string().contains("ASERT"), "{error}");

        // The same header as a no-token share, or on regtest, is not checked.
        let mut no_token = hard.clone();
        no_token.bch_coinbase.as_mut().unwrap().merge_mining = MergeMiningCommitment::empty();
        chipnet.validate_token_share_asert(&no_token, None).unwrap();
        let regtest = validator()
            .for_chain(Chain::BitcoinCash)
            .with_bitcoin_cash_network(Some(BitcoinCashNetwork::Regtest));
        regtest.validate_token_share_asert(&hard, None).unwrap();
        // Mainnet's anchor is above this height: refused.
        let mainnet = validator()
            .for_chain(Chain::BitcoinCash)
            .with_bitcoin_cash_network(Some(BitcoinCashNetwork::Mainnet));
        assert!(mainnet.validate_token_share_asert(&header, None).is_err());

        // With its BCH prev known the band follows the prev's own ticks and
        // next interval. Real mainnet block 900,001 passes on its real
        // prev's, and on a prev with a one-minute next block its bits are
        // ten times harder than ASERT gives, outside mainnet's band.
        let (parent_height, _, child_hex) = crate::shares::bch_asert::tests::MAINNET_PAIRS[6];
        let mut mainnet_header = header.clone();
        mainnet_header.bitcoin_header = crate::shares::bch_asert::tests::header(child_hex);
        mainnet_header.bitcoin_height = u64::from(parent_height) + 1;
        mainnet
            .validate_token_share_asert(&mainnet_header, None)
            .unwrap();
        let ten_minutes = TickInfo {
            ticks: i64::from(parent_height) * 600,
            next_interval: 600,
        };
        mainnet
            .validate_token_share_asert(&mainnet_header, Some(ten_minutes))
            .unwrap();
        let one_minute = TickInfo {
            next_interval: 60,
            ..ten_minutes
        };
        let error = mainnet
            .validate_token_share_asert(&mainnet_header, Some(one_minute))
            .unwrap_err();
        assert!(error.to_string().contains("harder"), "{error}");
    }

    /// The header gate knows no BCH prev and checks a version 1 token share
    /// by the pins. No release pins mainnet's switch, so after it the gate
    /// refuses the nBits BCHN gives.
    #[test]
    fn the_header_gate_refuses_a_version_one_token_share_after_an_unpinned_switch() {
        let (mut header, _) = token_share_header_after_mainnet_switch();
        header.share_version.version = 1;
        let error = validator()
            .for_chain(Chain::BitcoinCash)
            .with_bitcoin_cash_network(Some(BitcoinCashNetwork::Mainnet))
            .validate_token_share_asert(&header, None)
            .unwrap_err();
        assert_eq!(error.kind(), FailureKind::Consensus);
        assert!(error.to_string().contains("easier"), "{error}");
    }

    /// A version 2 token share passes the gate, which leaves it to block
    /// validation: there the BCH prev is known, and its own ticks decide.
    #[test]
    fn a_version_two_token_share_is_checked_by_its_known_prev_alone() {
        let (mut header, one_minute) = token_share_header_after_mainnet_switch();
        header.share_version.version = 2;
        let mainnet = validator()
            .for_chain(Chain::BitcoinCash)
            .with_bitcoin_cash_network(Some(BitcoinCashNetwork::Mainnet));

        mainnet.validate_token_share_asert(&header, None).unwrap();
        mainnet
            .validate_token_share_asert(&header, Some(one_minute))
            .unwrap();

        // On a prev whose next block is a ten-minute one the same nBits are
        // over ten times too easy.
        let ten_minutes = TickInfo {
            next_interval: 600,
            ..one_minute
        };
        let error = mainnet
            .validate_token_share_asert(&header, Some(ten_minutes))
            .unwrap_err();
        assert_eq!(error.kind(), FailureKind::Consensus);
        assert!(error.to_string().contains("easier"), "{error}");
    }

    /// A nephew may not bring in an uncle that switched version before the
    /// vote allowed it: no node accepts that uncle as a share.
    #[test]
    fn a_nephew_of_an_uncle_the_version_vote_refuses_is_invalid() {
        let uncle = TestShareBlockBuilder::new()
            .share_version(ShareVersion {
                version: 2,
                desired_version: 2,
            })
            .build()
            .header;
        let uncle_hash = uncle.block_hash();
        let nephew = TestShareBlockBuilder::new()
            .uncles(vec![uncle_hash])
            .build();
        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_get_share_header()
            .with(eq(uncle.prev_share_blockhash))
            .returning(|_| Ok(TestShareBlockBuilder::new().build().header));
        chain_store_handle
            .expect_get_share_header()
            .with(eq(uncle_hash))
            .returning(move |_| Ok(uncle.clone()));
        chain_store_handle
            .expect_get_block_metadata()
            .returning(|_| Ok(metadata_at_height(10)));

        let error = validator()
            .for_chain(Chain::BitcoinCash)
            .validate_uncle_headers(&nephew, &chain_store_handle)
            .unwrap_err();
        assert_eq!(error.kind(), FailureKind::Consensus);
        assert!(
            error.to_string().contains(&uncle_hash.to_string()),
            "{error}"
        );
        assert!(error.to_string().contains("vote depth"), "{error}");
    }

    /// Nodes that implement version 1 alone store a share claiming version 0,
    /// mark it invalid once they have its body, and still accept a nephew
    /// naming it. Until a vote carries, this node accepts that nephew too.
    #[test]
    fn a_version_one_nephew_of_a_version_zero_uncle_passes_as_on_older_nodes() {
        let uncle = TestShareBlockBuilder::new()
            .share_version(ShareVersion {
                version: 0,
                desired_version: 1,
            })
            .build()
            .header;
        let uncle_hash = uncle.block_hash();
        let nephew = TestShareBlockBuilder::new()
            .uncles(vec![uncle_hash])
            .build();
        assert_eq!(nephew.header.share_version.version, 1);
        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_get_share_header()
            .with(eq(uncle_hash))
            .returning(move |_| Ok(uncle.clone()));

        validator()
            .for_chain(Chain::BitcoinCash)
            .validate_uncle_headers(&nephew, &chain_store_handle)
            .unwrap();
    }

    /// A version 2 nephew is refused for that uncle: every node that follows
    /// version 2 checks it.
    #[test]
    fn a_version_two_nephew_of_a_version_zero_uncle_is_invalid() {
        let uncle = TestShareBlockBuilder::new()
            .share_version(ShareVersion {
                version: 0,
                desired_version: 1,
            })
            .build()
            .header;
        let uncle_hash = uncle.block_hash();
        let nephew = TestShareBlockBuilder::new()
            .share_version(ShareVersion {
                version: 2,
                desired_version: 2,
            })
            .uncles(vec![uncle_hash])
            .build();
        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_get_share_header()
            .with(eq(uncle.prev_share_blockhash))
            .returning(|_| Ok(TestShareBlockBuilder::new().build().header));
        chain_store_handle
            .expect_get_share_header()
            .with(eq(uncle_hash))
            .returning(move |_| Ok(uncle.clone()));
        chain_store_handle
            .expect_get_block_metadata()
            .returning(|_| Ok(metadata_at_height(10)));

        let error = validator()
            .for_chain(Chain::BitcoinCash)
            .validate_uncle_headers(&nephew, &chain_store_handle)
            .unwrap_err();
        assert_eq!(error.kind(), FailureKind::Consensus);
        assert!(
            error.to_string().contains("cannot follow parent version"),
            "{error}"
        );
    }

    /// A version 2 uncle with tokens is held to the band after its own BCH
    /// prev, as it would be as a share. Every share header this store gives
    /// is the uncle's, so its parent follows version 2 as well.
    #[test]
    fn a_nephew_of_a_version_two_token_uncle_inside_its_band_passes() {
        let (mut uncle, one_minute) = token_share_header_after_mainnet_switch();
        uncle.share_version.version = 2;
        let nephew = TestShareBlockBuilder::new()
            .uncles(vec![uncle.block_hash()])
            .build();
        let bch_prev = uncle.bitcoin_header.prev_blockhash;
        let known_prev = KnownBchHeader {
            height: uncle.bitcoin_height as u32 - 1,
            header: uncle.bitcoin_header,
            ticks: one_minute.ticks,
            next_interval: one_minute.next_interval,
        };
        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_get_share_header()
            .returning(move |_| Ok(uncle.clone()));
        chain_store_handle
            .expect_get_block_metadata()
            .returning(|_| Ok(metadata_at_height(10)));
        chain_store_handle
            .expect_get_bch_header()
            .with(eq(bch_prev))
            .times(1)
            .returning(move |_| Ok(Some(known_prev)));

        validator()
            .for_chain(Chain::BitcoinCash)
            .with_bitcoin_cash_network(Some(BitcoinCashNetwork::Mainnet))
            .validate_uncle_headers(&nephew, &chain_store_handle)
            .unwrap();
    }

    /// The same uncle on a prev whose next block is a ten-minute one: its
    /// nBits are over ten times too easy, and the nephew is refused with it.
    #[test]
    fn a_nephew_of_a_version_two_token_uncle_outside_its_band_is_invalid() {
        let (mut uncle, one_minute) = token_share_header_after_mainnet_switch();
        uncle.share_version.version = 2;
        let nephew = TestShareBlockBuilder::new()
            .uncles(vec![uncle.block_hash()])
            .build();
        let known_prev = KnownBchHeader {
            height: uncle.bitcoin_height as u32 - 1,
            header: uncle.bitcoin_header,
            ticks: one_minute.ticks,
            next_interval: 600,
        };
        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_get_share_header()
            .returning(move |_| Ok(uncle.clone()));
        chain_store_handle
            .expect_get_block_metadata()
            .returning(|_| Ok(metadata_at_height(10)));
        chain_store_handle
            .expect_get_bch_header()
            .returning(move |_| Ok(Some(known_prev)));

        let error = validator()
            .for_chain(Chain::BitcoinCash)
            .with_bitcoin_cash_network(Some(BitcoinCashNetwork::Mainnet))
            .validate_uncle_headers(&nephew, &chain_store_handle)
            .unwrap_err();
        assert_eq!(error.kind(), FailureKind::Consensus);
        assert!(error.to_string().contains("Uncle"), "{error}");
        assert!(error.to_string().contains("ASERT"), "{error}");
    }

    /// Until the BCH block a version 2 uncle builds on is known there is no
    /// verdict on it, and none on its nephew.
    #[test]
    fn a_nephew_waits_for_the_bch_prev_of_a_version_two_uncle() {
        let (mut uncle, _) = token_share_header_after_mainnet_switch();
        uncle.share_version.version = 2;
        let nephew = TestShareBlockBuilder::new()
            .uncles(vec![uncle.block_hash()])
            .build();
        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_get_share_header()
            .returning(move |_| Ok(uncle.clone()));
        chain_store_handle
            .expect_get_block_metadata()
            .returning(|_| Ok(metadata_at_height(10)));
        chain_store_handle
            .expect_get_bch_header()
            .returning(|_| Ok(None));

        let error = validator()
            .for_chain(Chain::BitcoinCash)
            .with_bitcoin_cash_network(Some(BitcoinCashNetwork::Mainnet))
            .validate_uncle_headers(&nephew, &chain_store_handle)
            .unwrap_err();
        assert_eq!(error.kind(), FailureKind::Recoverable);
    }

    /// The header gate already checked a version 1 uncle's token header by the
    /// pins, and version 1 asks no more of its nephew: the uncle's BCH prev is
    /// not even read, which this store would panic at.
    #[test]
    fn a_nephew_of_a_version_one_uncle_faces_no_new_token_check() {
        let (mut uncle, _) = token_share_header_after_mainnet_switch();
        uncle.share_version.version = 1;
        let nephew = TestShareBlockBuilder::new()
            .uncles(vec![uncle.block_hash()])
            .build();
        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_get_share_header()
            .returning(move |_| Ok(uncle.clone()));
        chain_store_handle
            .expect_get_block_metadata()
            .returning(|_| Ok(metadata_at_height(10)));

        validator()
            .for_chain(Chain::BitcoinCash)
            .with_bitcoin_cash_network(Some(BitcoinCashNetwork::Mainnet))
            .validate_uncle_headers(&nephew, &chain_store_handle)
            .unwrap();
    }

    #[test]
    fn a_nephew_waits_for_the_header_of_an_uncle_not_in_the_store() {
        let nephew = TestShareBlockBuilder::new()
            .uncles(vec![BlockHash::from_byte_array([0x01; 32])])
            .build();
        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_get_share_header()
            .returning(|_| Err(StoreError::NotFound("the uncle".to_string())));

        let error = validator()
            .for_chain(Chain::BitcoinCash)
            .validate_uncle_headers(&nephew, &chain_store_handle)
            .unwrap_err();
        assert_eq!(error.kind(), FailureKind::Recoverable);
    }

    /// Bitcoin shares carry no version: this store would panic at any read.
    #[test]
    fn a_bitcoin_nephew_has_no_uncle_header_check() {
        let nephew = TestShareBlockBuilder::new()
            .uncles(vec![BlockHash::from_byte_array([0x01; 32])])
            .build();
        validator()
            .validate_uncle_headers(&nephew, &ChainStoreHandle::default())
            .unwrap();
    }

    /// A share this node mined goes from stratum to the validation worker
    /// without the header gate peers run, so `validate_share_block` runs the
    /// gate itself: a local token share outside the ASERT band is refused
    /// there, as every peer would refuse it.
    #[test]
    fn validate_share_block_refuses_a_token_share_outside_the_asert_band() {
        let chipnet_block: bitcoin::block::Header = bitcoin::consensus::deserialize(
            &hex::decode(concat!(
                "00000020c5d7d2b0ceec4b1abd7e0959658bf74bce9d1612964b22006ff81557",
                "00000000d60d4fce09b3478d9d674fb1066d99c43f785fe7227145d792f64c63",
                "00e9c729f383d1698be2341c38f1a94a"
            ))
            .unwrap(),
        )
        .unwrap();
        let mut share = TestShareBlockBuilder::new().build();
        share.header.miner_address = ShareOwner::CashP2pkh([0x22; 20]);
        share.header.miner_bitcoin_address = Address::from_script(
            &ScriptBuf::new_p2pkh(&PubkeyHash::from_byte_array([0x22; 20])),
            Network::Regtest,
        )
        .unwrap()
        .into();
        share.header.bitcoin_header = chipnet_block;
        // The mini chain's ceiling, which the real block's hash meets.
        let mini_ceiling =
            CompactTarget::from_consensus(crate::shares::bch_genesis::MINI_ANCHOR_TARGET);
        share.header.bits = mini_ceiling;
        let token_share_at = |share: &mut ShareBlock, height: u64| {
            share.header.bitcoin_height = height;
            share.header.bch_coinbase = Some(crate::shares::bch_coinbase::BchCoinbase {
                prefix: Builder::new().push_int(height as i64).into_bytes(),
                merge_mining: MergeMiningCommitment {
                    root: [0x01; 32],
                    height: 0,
                    salt: 0,
                },
            });
        };
        let chipnet = validator()
            .for_chain(Chain::BitcoinCash)
            .with_target_ceiling(mini_ceiling)
            .with_bitcoin_cash_network(Some(BitcoinCashNetwork::Chipnet));

        // At its real height the header passes the gate.
        token_share_at(&mut share, 300_002);
        chipnet.validate_header_on_arrival(&share.header).unwrap();

        // 2,000 blocks later at the same time ASERT gives a target far
        // harder than the header's: outside the band.
        token_share_at(&mut share, 302_002);
        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_has_status()
            .returning(|_, _| false);
        let error = chipnet
            .validate_share_block(&share, &chain_store_handle)
            .unwrap_err();
        assert_eq!(error.kind(), FailureKind::Consensus);
        assert!(error.to_string().contains("ASERT"), "{error}");
    }

    #[test]
    fn bitcoin_rejects_a_cash_share_owner() {
        let mut share = TestShareBlockBuilder::new().build();
        share.header.miner_address =
            p2poolv2_wallet::share_owner::ShareOwner::CashP2pkh([0x22; 20]);
        let error = validator()
            .validate_miner_address(&share.header)
            .unwrap_err();
        assert!(error.to_string().contains("taproot"), "{error}");
    }

    #[test]
    fn bitcoin_cash_accepts_a_p2pkh_owner_and_rejects_taproot() {
        let cash = p2poolv2_wallet::share_owner::ShareOwner::CashP2pkh([0x22; 20]);
        let share = TestShareBlockBuilder::new().share_owner(cash).build();
        let bch_validator = validator().for_chain(Chain::BitcoinCash);
        assert!(bch_validator.validate_miner_address(&share.header).is_ok());
        assert!(bch_validator.validate_body_matches_header(&share).is_ok());
        assert!(share.transactions[0].input[0].witness.is_empty());
        assert_eq!(share.transactions[0].output.len(), 1);

        let taproot = TestShareBlockBuilder::new().build();
        let error = bch_validator
            .validate_miner_address(&taproot.header)
            .unwrap_err();
        assert!(error.to_string().contains("P2PKH"), "{error}");
    }

    fn header_paying(script: ScriptBuf) -> ShareHeader {
        let mut header = TestShareBlockBuilder::new().build().header;
        header.miner_bitcoin_address = Address::from_script(&script, Network::Regtest)
            .unwrap()
            .into();
        header
    }

    #[test]
    fn bitcoin_cash_accepts_a_p2pkh_payee() {
        let header = header_paying(ScriptBuf::new_p2pkh(&PubkeyHash::from_byte_array([7; 20])));
        assert!(
            validator()
                .for_chain(Chain::BitcoinCash)
                .validate_payout_scripts(&header)
                .is_ok()
        );
    }

    #[test]
    fn bitcoin_cash_accepts_a_p2sh20_payee() {
        let header = header_paying(ScriptBuf::new_p2sh(&bitcoin::ScriptHash::from_byte_array(
            [7; 20],
        )));
        assert!(
            validator()
                .for_chain(Chain::BitcoinCash)
                .validate_payout_scripts(&header)
                .is_ok()
        );
    }

    /// Mining on the current chain: a Bitcoin Cash share whose BCH prev is
    /// not known is `Recoverable`, not invalid; known, it passes; on the
    /// all-zero hash it is invalid unless it is the chain's first share; a
    /// Bitcoin node does not check.
    #[test]
    fn a_share_on_an_unknown_bch_prev_is_recoverable() {
        let mut header = TestShareBlockBuilder::new().build().header;
        header.bitcoin_header.prev_blockhash = BlockHash::from_byte_array([0x77; 32]);
        let bch = validator()
            .for_chain(Chain::BitcoinCash)
            .with_bitcoin_cash_network(Some(BitcoinCashNetwork::Mainnet));
        let store_knowing = |known: bool| {
            let mut chain_store_handle = ChainStoreHandle::default();
            let header = header.bitcoin_header;
            chain_store_handle
                .expect_get_bch_header()
                .returning(move |_| {
                    Ok(known.then_some(KnownBchHeader {
                        height: 1,
                        header,
                        ticks: 600,
                        next_interval: 600,
                    }))
                });
            chain_store_handle
        };

        let error = bch
            .validate_bch_prev_known(&header, &store_knowing(false))
            .unwrap_err();
        assert_eq!(error.kind(), FailureKind::Recoverable);
        bch.validate_bch_prev_known(&header, &store_knowing(true))
            .unwrap();

        let mut on_nothing = header.clone();
        on_nothing.bitcoin_header.prev_blockhash = BlockHash::all_zeros();
        on_nothing.prev_share_blockhash = BlockHash::from_byte_array([0x55; 32]);
        let error = bch
            .validate_bch_prev_known(&on_nothing, &ChainStoreHandle::default())
            .unwrap_err();
        assert_eq!(error.kind(), FailureKind::Consensus);
        let mut first = on_nothing;
        first.prev_share_blockhash = BlockHash::all_zeros();
        bch.validate_bch_prev_known(&first, &ChainStoreHandle::default())
            .unwrap();
        validator()
            .for_chain(Chain::Bitcoin)
            .validate_bch_prev_known(&header, &ChainStoreHandle::default())
            .unwrap();
    }

    /// A P2SH32 payee (`OP_HASH256 <32 bytes> OP_EQUAL`), which
    /// `bitcoin::Address` cannot hold, passes the payout script rule.
    #[test]
    fn bitcoin_cash_accepts_a_p2sh32_payee() {
        let mut header = TestShareBlockBuilder::new().build().header;
        header.miner_bitcoin_address = PayoutAddress::p2sh32([7; 32], Network::Regtest);
        assert!(
            validator()
                .for_chain(Chain::BitcoinCash)
                .validate_payout_scripts(&header)
                .is_ok()
        );
    }

    #[test]
    fn bitcoin_cash_rejects_a_witness_program_payee() {
        let header = header_paying(ScriptBuf::new_p2wpkh(
            &bitcoin::WPubkeyHash::from_byte_array([7; 20]),
        ));
        let error = validator()
            .for_chain(Chain::BitcoinCash)
            .validate_payout_scripts(&header)
            .unwrap_err();
        assert_eq!(error.kind(), FailureKind::Consensus);
        assert!(error.to_string().contains("payout address"), "{error}");
    }

    #[test]
    fn bitcoin_cash_rejects_a_taproot_payee() {
        let header = header_paying(ScriptBuf::new_witness_program(
            &bitcoin::WitnessProgram::new(bitcoin::WitnessVersion::V1, &[7; 32]).unwrap(),
        ));
        assert!(
            validator()
                .for_chain(Chain::BitcoinCash)
                .validate_payout_scripts(&header)
                .is_err()
        );
    }

    #[test]
    fn bitcoin_cash_rejects_a_witness_program_fee_address() {
        let mut header = header_paying(ScriptBuf::new_p2pkh(&PubkeyHash::from_byte_array([7; 20])));
        header.fee_address = Some(
            Address::from_script(
                &ScriptBuf::new_p2wsh(&bitcoin::WScriptHash::from_byte_array([8; 32])),
                Network::Regtest,
            )
            .unwrap()
            .into(),
        );
        let error = validator()
            .for_chain(Chain::BitcoinCash)
            .validate_payout_scripts(&header)
            .unwrap_err();
        assert!(error.to_string().contains("fee address"), "{error}");
    }

    /// A header failing the rule fails `validate_header_on_arrival`, the gate
    /// every received header passes.
    #[test]
    fn bitcoin_cash_header_gate_rejects_a_witness_program_payee() {
        let mut header = header_paying(ScriptBuf::new_p2wpkh(
            &bitcoin::WPubkeyHash::from_byte_array([7; 20]),
        ));
        header.miner_address = ShareOwner::CashP2pkh([0x22; 20]);
        let error = validator()
            .for_chain(Chain::BitcoinCash)
            .validate_header_on_arrival(&header)
            .unwrap_err();
        assert!(
            error.to_string().contains("P2PKH, P2SH20 or P2SH32"),
            "{error}"
        );
    }

    #[test]
    fn bitcoin_keeps_witness_program_payees() {
        let header = header_paying(ScriptBuf::new_p2wpkh(
            &bitcoin::WPubkeyHash::from_byte_array([7; 20]),
        ));
        assert!(validator().validate_payout_scripts(&header).is_ok());
    }

    #[test]
    fn bitcoin_cash_accepts_a_share_with_its_coinbase_alone() {
        let share = TestShareBlockBuilder::new().build();
        assert_eq!(share.transactions.len(), 1);
        let bch_validator = validator().for_chain(Chain::BitcoinCash);
        assert!(bch_validator.validate_transaction_count(&share).is_ok());
    }

    #[test]
    fn bitcoin_cash_counts_a_non_coinbase_transaction_like_bitcoin() {
        let mut share = TestShareBlockBuilder::new().build();
        share
            .transactions
            .push(ShareTransaction(test_coinbase_transaction(5)));
        assert!(
            validator()
                .for_chain(Chain::BitcoinCash)
                .validate_transaction_count(&share)
                .is_ok()
        );
    }

    /// BCHN's Schnorr-signed transfer pays 0.00005 to `OP_RETURN OP_0`. Its
    /// signatures are good (`bch_script` verifies them), but a share output
    /// must be P2PKH or P2SH32, so the share chain refuses the burn.
    #[test]
    fn bitcoin_cash_rejects_a_bchn_signed_transfer_that_pays_op_return() {
        let mut chain_store_handle = ChainStoreHandle::default();
        let script = ScriptBuf::from_hex(BCH_TRANSFER_SCRIPT_PUBKEY).unwrap();
        let spent = vec![
            (
                0,
                TxOut {
                    value: bitcoin::Amount::from_sat(50_000),
                    script_pubkey: script.clone(),
                },
            ),
            (
                1,
                TxOut {
                    value: bitcoin::Amount::from_sat(70_000),
                    script_pubkey: script,
                },
            ),
        ];
        chain_store_handle
            .expect_get_all_prevouts()
            .returning(move |_transaction| Ok(spent.clone()));
        let share = TestShareBlockBuilder::new()
            .add_transaction(deserialize_hex(BCH_TRANSFER_SCHNORR_ALL).unwrap())
            .build();

        let error = validator()
            .for_chain(Chain::BitcoinCash)
            .validate_scripts_values_and_sigops(&share, &chain_store_handle)
            .unwrap_err();
        assert_eq!(error.kind(), FailureKind::Consensus);
        assert!(
            error
                .to_string()
                .contains("output 1 is neither P2PKH nor P2SH32"),
            "{error}"
        );
    }

    #[test]
    fn bitcoin_cash_accepts_a_share_lock_into_the_trade_contract() {
        let seller = TradeKey::new(
            bitcoin::PrivateKey::from_slice(&TRADE_SELLER_SECRET_KEY, bitcoin::NetworkKind::Test)
                .unwrap(),
        );
        let buyer = TradeKey::new(
            bitcoin::PrivateKey::from_slice(&TRADE_BUYER_SECRET_KEY, bitcoin::NetworkKind::Test)
                .unwrap(),
        );
        let contract = HtlcContract::new(
            secret_hash(&TRADE_SECRET),
            buyer.pubkey_hash(),
            seller.pubkey_hash(),
            5_000,
        )
        .unwrap();
        let coin = Coin {
            outpoint: bitcoin::OutPoint::new(bitcoin::Txid::from_byte_array([0x51; 32]), 0),
            value: bitcoin::Amount::from_int_btc(1),
        };
        let lock = build_lock_transaction(
            &[coin],
            &seller,
            &contract,
            bitcoin::Amount::from_sat(40_000_000),
            &seller.p2pkh_script(),
            0,
        )
        .unwrap();
        let seller_script = seller.p2pkh_script();
        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_get_all_prevouts()
            .returning(move |_transaction| {
                Ok(vec![(
                    0,
                    TxOut {
                        value: bitcoin::Amount::from_int_btc(1),
                        script_pubkey: seller_script.clone(),
                    },
                )])
            });
        let share = TestShareBlockBuilder::new().add_transaction(lock).build();

        let result = validator()
            .for_chain(Chain::BitcoinCash)
            .validate_share_transactions(&share, &chain_store_handle);
        assert!(result.is_ok(), "{:?}", result.err());
    }

    #[test]
    fn bitcoin_cash_accepts_a_share_claim_with_the_secret() {
        let seller = TradeKey::new(
            bitcoin::PrivateKey::from_slice(&TRADE_SELLER_SECRET_KEY, bitcoin::NetworkKind::Test)
                .unwrap(),
        );
        let buyer = TradeKey::new(
            bitcoin::PrivateKey::from_slice(&TRADE_BUYER_SECRET_KEY, bitcoin::NetworkKind::Test)
                .unwrap(),
        );
        let contract = HtlcContract::new(
            secret_hash(&TRADE_SECRET),
            buyer.pubkey_hash(),
            seller.pubkey_hash(),
            5_000,
        )
        .unwrap();
        let coin = Coin {
            outpoint: bitcoin::OutPoint::new(bitcoin::Txid::from_byte_array([0x52; 32]), 0),
            value: bitcoin::Amount::from_sat(40_000_000),
        };
        let claim = build_claim_transaction(
            &coin,
            &contract,
            &buyer,
            &TRADE_SECRET,
            &buyer.p2pkh_script(),
            0,
        )
        .unwrap();
        let locking_script = contract.locking_script();
        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_get_all_prevouts()
            .returning(move |_transaction| {
                Ok(vec![(
                    0,
                    TxOut {
                        value: bitcoin::Amount::from_sat(40_000_000),
                        script_pubkey: locking_script.clone(),
                    },
                )])
            });
        let share = TestShareBlockBuilder::new().add_transaction(claim).build();

        let result = validator()
            .for_chain(Chain::BitcoinCash)
            .validate_share_transactions(&share, &chain_store_handle);
        assert!(result.is_ok(), "{:?}", result.err());
    }

    /// A transfer that splits a share into a dust output is refused, even
    /// though its signature is valid.
    #[test]
    fn bitcoin_cash_rejects_a_share_output_below_the_dust_threshold() {
        let seller = TradeKey::new(
            bitcoin::PrivateKey::from_slice(&TRADE_SELLER_SECRET_KEY, bitcoin::NetworkKind::Test)
                .unwrap(),
        );
        let buyer = TradeKey::new(
            bitcoin::PrivateKey::from_slice(&TRADE_BUYER_SECRET_KEY, bitcoin::NetworkKind::Test)
                .unwrap(),
        );
        let mut transfer = Transaction {
            version: Version::TWO,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![bitcoin::TxIn {
                previous_output: bitcoin::OutPoint::new(
                    bitcoin::Txid::from_byte_array([0x53; 32]),
                    0,
                ),
                script_sig: ScriptBuf::new(),
                sequence: bitcoin::Sequence::MAX,
                witness: bitcoin::Witness::new(),
            }],
            output: vec![
                TxOut {
                    value: bitcoin::Amount::from_sat(545),
                    script_pubkey: buyer.p2pkh_script(),
                },
                TxOut {
                    value: bitcoin::Amount::from_sat(99_999_455),
                    script_pubkey: seller.p2pkh_script(),
                },
            ],
        };
        let signature = seller
            .sign_input(
                &transfer,
                0,
                seller.p2pkh_script().as_bytes(),
                bitcoin::Amount::from_int_btc(1),
            )
            .unwrap();
        transfer.input[0].script_sig = Builder::new()
            .push_slice(PushBytesBuf::try_from(signature).unwrap())
            .push_slice(PushBytesBuf::try_from(seller.public_key().to_vec()).unwrap())
            .into_script();
        let seller_script = seller.p2pkh_script();
        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_get_all_prevouts()
            .returning(move |_transaction| {
                Ok(vec![(
                    0,
                    TxOut {
                        value: bitcoin::Amount::from_int_btc(1),
                        script_pubkey: seller_script.clone(),
                    },
                )])
            });
        let share = TestShareBlockBuilder::new()
            .add_transaction(transfer)
            .build();

        let error = validator()
            .for_chain(Chain::BitcoinCash)
            .validate_share_transactions(&share, &chain_store_handle)
            .unwrap_err();
        assert_eq!(error.kind(), FailureKind::Consensus);
        assert!(
            error
                .to_string()
                .contains("output 0 holds 545, below the dust threshold 546"),
            "{error}"
        );
    }

    /// A refund signed with the refund height as its lock time cannot be
    /// mined in the share at that height: the transaction is not final yet.
    #[test]
    fn bitcoin_cash_rejects_a_refund_in_a_share_at_its_refund_height() {
        let seller = TradeKey::new(
            bitcoin::PrivateKey::from_slice(&TRADE_SELLER_SECRET_KEY, bitcoin::NetworkKind::Test)
                .unwrap(),
        );
        let buyer = TradeKey::new(
            bitcoin::PrivateKey::from_slice(&TRADE_BUYER_SECRET_KEY, bitcoin::NetworkKind::Test)
                .unwrap(),
        );
        let contract = HtlcContract::new(
            secret_hash(&TRADE_SECRET),
            buyer.pubkey_hash(),
            seller.pubkey_hash(),
            100,
        )
        .unwrap();
        let coin = Coin {
            outpoint: bitcoin::OutPoint::new(bitcoin::Txid::from_byte_array([0x54; 32]), 0),
            value: bitcoin::Amount::from_sat(40_000_000),
        };
        let refund =
            build_refund_transaction(&coin, &contract, &seller, &seller.p2pkh_script(), 0).unwrap();
        let mut chain_store_handle = ChainStoreHandle::default();
        // The parent is at height 99, so the share is at the refund height.
        chain_store_handle
            .expect_get_block_metadata()
            .returning(|_| Ok(metadata_at_height(99)));
        chain_store_handle.expect_check_prevouts().never();
        let share = TestShareBlockBuilder::new().add_transaction(refund).build();

        let error = validator()
            .for_chain(Chain::BitcoinCash)
            .validate_prevouts(&share, &chain_store_handle)
            .unwrap_err();
        assert_eq!(error.kind(), FailureKind::Consensus);
        assert!(
            error
                .to_string()
                .contains("lock time 100 is not final at share height 100"),
            "{error}"
        );
    }

    #[test]
    fn bitcoin_cash_accepts_a_refund_in_the_share_above_its_refund_height() {
        let seller = TradeKey::new(
            bitcoin::PrivateKey::from_slice(&TRADE_SELLER_SECRET_KEY, bitcoin::NetworkKind::Test)
                .unwrap(),
        );
        let buyer = TradeKey::new(
            bitcoin::PrivateKey::from_slice(&TRADE_BUYER_SECRET_KEY, bitcoin::NetworkKind::Test)
                .unwrap(),
        );
        let contract = HtlcContract::new(
            secret_hash(&TRADE_SECRET),
            buyer.pubkey_hash(),
            seller.pubkey_hash(),
            100,
        )
        .unwrap();
        let coin = Coin {
            outpoint: bitcoin::OutPoint::new(bitcoin::Txid::from_byte_array([0x55; 32]), 0),
            value: bitcoin::Amount::from_sat(40_000_000),
        };
        let refund =
            build_refund_transaction(&coin, &contract, &seller, &seller.p2pkh_script(), 0).unwrap();
        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_get_block_metadata()
            .returning(|_| Ok(metadata_at_height(100)));
        chain_store_handle
            .expect_check_prevouts()
            .with(always(), eq(101), always(), always())
            .returning(|_, _, _, _| Ok(PrevoutCheck::Accepted));
        let share = TestShareBlockBuilder::new().add_transaction(refund).build();

        let result = validator()
            .for_chain(Chain::BitcoinCash)
            .validate_prevouts(&share, &chain_store_handle);
        assert!(result.is_ok(), "{:?}", result.err());
    }

    /// Bitcoin keeps upstream's rules: no finality check of its own.
    #[test]
    fn bitcoin_does_not_check_share_transaction_finality() {
        let seller = TradeKey::new(
            bitcoin::PrivateKey::from_slice(&TRADE_SELLER_SECRET_KEY, bitcoin::NetworkKind::Test)
                .unwrap(),
        );
        let buyer = TradeKey::new(
            bitcoin::PrivateKey::from_slice(&TRADE_BUYER_SECRET_KEY, bitcoin::NetworkKind::Test)
                .unwrap(),
        );
        let contract = HtlcContract::new(
            secret_hash(&TRADE_SECRET),
            buyer.pubkey_hash(),
            seller.pubkey_hash(),
            100,
        )
        .unwrap();
        let coin = Coin {
            outpoint: bitcoin::OutPoint::new(bitcoin::Txid::from_byte_array([0x56; 32]), 0),
            value: bitcoin::Amount::from_sat(40_000_000),
        };
        let refund =
            build_refund_transaction(&coin, &contract, &seller, &seller.p2pkh_script(), 0).unwrap();
        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_get_block_metadata()
            .returning(|_| Ok(metadata_at_height(10)));
        chain_store_handle
            .expect_check_prevouts()
            .returning(|_, _, _, _| Ok(PrevoutCheck::Accepted));
        let share = TestShareBlockBuilder::new().add_transaction(refund).build();

        assert!(
            validator()
                .validate_prevouts(&share, &chain_store_handle)
                .is_ok()
        );
    }

    #[test]
    fn bitcoin_cash_rejects_a_share_transfer_signed_without_fork_id() {
        let mut chain_store_handle = ChainStoreHandle::default();
        let script = ScriptBuf::from_hex(BCH_TRANSFER_SCRIPT_PUBKEY).unwrap();
        let spent = vec![
            (
                0,
                TxOut {
                    value: bitcoin::Amount::from_sat(50_000),
                    script_pubkey: script.clone(),
                },
            ),
            (
                1,
                TxOut {
                    value: bitcoin::Amount::from_sat(70_000),
                    script_pubkey: script,
                },
            ),
        ];
        chain_store_handle
            .expect_get_all_prevouts()
            .returning(move |_transaction| Ok(spent.clone()));
        let share = TestShareBlockBuilder::new()
            .add_transaction(deserialize_hex(BCH_TRANSFER_ECDSA_ALL_WITHOUT_FORK_ID).unwrap())
            .build();

        let error = validator()
            .for_chain(Chain::BitcoinCash)
            .validate_scripts_values_and_sigops(&share, &chain_store_handle)
            .unwrap_err();
        assert_eq!(error.kind(), FailureKind::Consensus);
        assert!(error.to_string().contains("SIGHASH_FORKID"), "{error}");
    }

    /// A share in which the seller gives a share of theirs with a line signed
    /// for the genesis share `[7; 32]` and the height 4100, and what the
    /// chipnet node that checks it has stored.
    struct SignedGift {
        version: u32,
        /// Private key of the one who owns the share given.
        owner: [u8; 32],
        genesis: Option<BlockHash>,
        /// Root of the share given, or why its row cannot be read.
        root: Result<CoinbaseRoot, StoreError>,
    }

    impl SignedGift {
        /// The gift as every node accepts it.
        fn accepted() -> Self {
            Self {
                version: BCH_SHARE_VERSION_4,
                owner: TRADE_SELLER_SECRET_KEY,
                genesis: Some(BlockHash::from_byte_array([7; 32])),
                root: Ok(CoinbaseRoot::Height(4100)),
            }
        }

        fn verdict(self) -> Result<(), ValidationError> {
            let coin = Coin {
                outpoint: OutPoint::new(Txid::from_byte_array([0x57; 32]), 0),
                value: Amount::from_sat(100_000_000),
            };
            let chain = LineChain {
                network: BitcoinCashNetwork::Chipnet,
                genesis: BlockHash::from_byte_array([7; 32]),
            };
            let owner = PrivateKey::from_slice(&self.owner, NetworkKind::Test).unwrap();
            let spent = TxOut {
                value: coin.value,
                script_pubkey: TradeKey::new(owner).p2pkh_script(),
            };
            let row = self.root.map(|coinbase_root| {
                let origin = OutputOrigin {
                    is_coinbase: true,
                    coinbase_root,
                };
                (spent.clone(), origin)
            });
            let mut chain_store_handle = ChainStoreHandle::default();
            chain_store_handle
                .expect_get_all_prevouts()
                .returning(move |_transaction| Ok(vec![(0, spent.clone())]));
            chain_store_handle
                .expect_get_output_with_origin()
                .return_once(move |_outpoint| row);
            chain_store_handle
                .expect_get_genesis_blockhash()
                .return_const(self.genesis);
            let share = ShareCoin { coin, height: 4100 };
            let share_block = TestShareBlockBuilder::new()
                .share_version(ShareVersion {
                    version: self.version,
                    desired_version: self.version,
                })
                .add_transaction(give_with_a_signed_line(&[share], &chain))
                .build();
            validator()
                .for_chain(Chain::BitcoinCash)
                .with_bitcoin_cash_network(Some(chain.network))
                .validate_scripts_values_and_sigops(&share_block, &chain_store_handle)
        }
    }

    #[test]
    fn a_share_of_version_4_carries_a_signed_line() {
        let verdict = SignedGift::accepted().verdict();
        assert!(verdict.is_ok(), "{verdict:?}");
    }

    /// The same bytes in a share of the version before are as invalid as they
    /// always were.
    #[test]
    fn a_share_below_version_4_refuses_a_signed_line() {
        let gift = SignedGift {
            version: BCH_SHARE_VERSION_4 - 1,
            ..SignedGift::accepted()
        };
        let error = gift.verdict().unwrap_err();
        assert_eq!(error.kind(), FailureKind::Consensus);
        assert!(
            error
                .to_string()
                .contains("input 0 is not a <signature> <public key> spend"),
            "{error}"
        );
    }

    #[test]
    fn a_share_of_version_4_refuses_a_line_the_owner_did_not_sign() {
        let gift = SignedGift {
            owner: TRADE_BUYER_SECRET_KEY,
            ..SignedGift::accepted()
        };
        let error = gift.verdict().unwrap_err();
        assert_eq!(error.kind(), FailureKind::Consensus);
        assert!(
            error.to_string().contains(
                "the owner of the shares did not sign this line: \
                 P2Pool BCH chipnet (07070707): give 1 of my shares to tp2pool:q"
            ),
            "{error}"
        );
    }

    /// The node names its own genesis share in the line, not the one the
    /// signer had in mind.
    #[test]
    fn a_share_of_version_4_refuses_a_line_for_another_genesis_share() {
        let gift = SignedGift {
            genesis: Some(BlockHash::from_byte_array([8; 32])),
            ..SignedGift::accepted()
        };
        let error = gift.verdict().unwrap_err();
        assert_eq!(error.kind(), FailureKind::Consensus);
        assert!(error.to_string().contains("chipnet (08080808)"), "{error}");
    }

    /// The node names the height it has stored, not the one the signer saw.
    #[test]
    fn a_share_of_version_4_refuses_a_line_that_names_another_height() {
        let gift = SignedGift {
            root: Ok(CoinbaseRoot::Height(4101)),
            ..SignedGift::accepted()
        };
        let error = gift.verdict().unwrap_err();
        assert_eq!(error.kind(), FailureKind::Consensus);
        assert!(
            error
                .to_string()
                .contains(" share units, height 4101, digest "),
            "{error}"
        );
    }

    /// Such an output is expired, and `check_prevouts` says the same of it.
    #[test]
    fn a_share_of_version_4_refuses_a_line_for_an_output_of_unknown_root() {
        let gift = SignedGift {
            root: Ok(CoinbaseRoot::Unknown),
            ..SignedGift::accepted()
        };
        let error = gift.verdict().unwrap_err();
        assert_eq!(error.kind(), FailureKind::Consensus);
        assert!(
            error.to_string().contains("has an unknown coinbase root"),
            "{error}"
        );
    }

    /// The row was there a moment ago, so the output was pruned: it is
    /// expired. A failure of the store here would stop the node.
    #[test]
    fn a_share_of_version_4_refuses_a_line_for_an_output_that_is_gone() {
        let gift = SignedGift {
            root: Err(StoreError::NotFound("pruned".to_string())),
            ..SignedGift::accepted()
        };
        let error = gift.verdict().unwrap_err();
        assert_eq!(error.kind(), FailureKind::Consensus);
        assert!(error.to_string().contains("Output not found"), "{error}");
    }

    #[test]
    fn a_node_that_cannot_read_a_height_gives_no_verdict_on_a_signed_line() {
        let gift = SignedGift {
            root: Err(StoreError::Serialization("damaged".to_string())),
            ..SignedGift::accepted()
        };
        let error = gift.verdict().unwrap_err();
        assert_eq!(error.kind(), FailureKind::StoreAccess);
        assert!(
            error.to_string().contains("Failed to read the height"),
            "{error}"
        );
    }

    #[test]
    fn a_node_that_does_not_know_its_genesis_share_gives_no_verdict_on_a_signed_line() {
        let gift = SignedGift {
            genesis: None,
            ..SignedGift::accepted()
        };
        let error = gift.verdict().unwrap_err();
        assert_eq!(error.kind(), FailureKind::StoreAccess);
    }

    #[test]
    fn bitcoin_cash_rejects_the_bitcoin_op_true_p2sh_spend_bitcoin_accepts() {
        let mut chain_store_handle = ChainStoreHandle::default();
        let (spent_output, spending_tx) = build_p2sh_op_true_spent_output_and_spending_tx();
        chain_store_handle
            .expect_get_all_prevouts()
            .returning(move |_transaction| Ok(vec![(0, spent_output.clone())]));
        let share = TestShareBlockBuilder::new()
            .add_transaction(spending_tx)
            .build();

        let error = validator()
            .for_chain(Chain::BitcoinCash)
            .validate_scripts_values_and_sigops(&share, &chain_store_handle)
            .unwrap_err();
        assert!(error.to_string().contains("P2PKH"), "{error}");
    }

    #[test]
    fn bitcoin_keeps_accepting_non_coinbase_share_transactions() {
        let mut share = TestShareBlockBuilder::new().build();
        share
            .transactions
            .push(ShareTransaction(test_coinbase_transaction(5)));
        assert!(validator().validate_transaction_count(&share).is_ok());
    }

    #[test]
    fn bitcoin_cash_accepts_a_donation_to_the_example_key() {
        let mut share = TestShareBlockBuilder::new().build();
        share.header.donation_address = Some(
            Address::p2pkh(
                PubkeyHash::from_byte_array(EXAMPLE_DONATION_PUBKEY_HASH),
                Network::Testnet,
            )
            .into(),
        );
        share.header.donation = Some(150);
        let bch_validator = validator().for_chain(Chain::BitcoinCash);
        assert!(bch_validator.validate_payout_cuts(&share.header).is_ok());
    }

    /// `donation-any-address`: the donation address is the node setting, as
    /// on upstream P2Poolv2, so a donation to any other key is valid too.
    #[test]
    fn bitcoin_cash_accepts_a_donation_to_any_key() {
        let mut share = TestShareBlockBuilder::new().build();
        share.header.donation_address =
            Some(Address::p2pkh(PubkeyHash::from_byte_array([0x33; 20]), Network::Testnet).into());
        share.header.donation = Some(150);
        let bch_validator = validator().for_chain(Chain::BitcoinCash);
        assert!(bch_validator.validate_payout_cuts(&share.header).is_ok());
    }

    /// A Bitcoin Cash share header with the given donation (to the example
    /// key) and fee (to another key), in basis points.
    fn bitcoin_cash_header_with_cuts(donation: u16, fee: u16) -> ShareHeader {
        let mut share = TestShareBlockBuilder::new().build();
        share.header.donation_address = Some(
            Address::p2pkh(
                PubkeyHash::from_byte_array(EXAMPLE_DONATION_PUBKEY_HASH),
                Network::Testnet,
            )
            .into(),
        );
        share.header.donation = Some(donation);
        share.header.fee_address =
            Some(Address::p2pkh(PubkeyHash::from_byte_array([0x33; 20]), Network::Testnet).into());
        share.header.fee = Some(fee);
        share.header
    }

    #[test]
    fn bitcoin_cash_accepts_a_fee_at_the_cap_with_no_donation() {
        let header = bitcoin_cash_header_with_cuts(0, MAX_BITCOIN_CASH_CUT);
        let bch_validator = validator().for_chain(Chain::BitcoinCash);
        assert!(bch_validator.validate_payout_cuts(&header).is_ok());
    }

    /// The donation and the fee each have their own 10% cap, with no
    /// combined one: a share taking 10% and 10% is valid.
    #[test]
    fn bitcoin_cash_accepts_a_ten_percent_donation_and_a_ten_percent_fee() {
        let header = bitcoin_cash_header_with_cuts(1_000, 1_000);
        assert_eq!(MAX_BITCOIN_CASH_CUT, 1_000);
        let bch_validator = validator().for_chain(Chain::BitcoinCash);
        assert!(bch_validator.validate_payout_cuts(&header).is_ok());
    }

    #[test]
    fn bitcoin_cash_rejects_an_eleven_percent_donation() {
        let header = bitcoin_cash_header_with_cuts(1_100, 0);
        let error = validator()
            .for_chain(Chain::BitcoinCash)
            .validate_payout_cuts(&header)
            .unwrap_err();
        assert_eq!(error.kind(), FailureKind::Consensus);
        assert!(error.to_string().contains("cap"), "{error}");
    }

    #[test]
    fn bitcoin_cash_rejects_a_fee_one_basis_point_above_its_cap() {
        let header = bitcoin_cash_header_with_cuts(0, MAX_BITCOIN_CASH_CUT + 1);
        let error = validator()
            .for_chain(Chain::BitcoinCash)
            .validate_payout_cuts(&header)
            .unwrap_err();
        assert_eq!(error.kind(), FailureKind::Consensus);
        assert!(error.to_string().contains("cap"), "{error}");
    }

    #[test]
    fn bitcoin_accepts_a_full_donation_to_any_address() {
        let mut share = TestShareBlockBuilder::new().build();
        share.header.donation_address =
            Some(Address::p2pkh(PubkeyHash::from_byte_array([0x33; 20]), Network::Testnet).into());
        share.header.donation = Some(MAX_BASIS_POINTS);
        assert!(validator().validate_payout_cuts(&share.header).is_ok());
    }

    #[test]
    fn bitcoin_rejects_a_fee_above_one_hundred_percent() {
        let mut share = TestShareBlockBuilder::new().build();
        share.header.fee_address =
            Some(Address::p2pkh(PubkeyHash::from_byte_array([0x33; 20]), Network::Testnet).into());
        share.header.fee = Some(MAX_BASIS_POINTS + 1);
        let error = validator().validate_payout_cuts(&share.header).unwrap_err();
        assert_eq!(error.kind(), FailureKind::Consensus);
    }

    fn metadata_at_height(height: u32) -> BlockMetadata {
        BlockMetadata {
            expected_height: Some(height),
            chain_work: Work::from_le_bytes([0u8; 32]),
            status: Status::BlockValid,
            chain: ChainMembership::Confirmed,
        }
    }

    #[tokio::test]
    async fn test_validate_timestamp_should_fail_when_not_greater_than_mtp() {
        let mut share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .build();

        let mut time_provider = TestTimeProvider::new(SystemTime::now());
        time_provider.set_time(bitcoin::absolute::Time::from_consensus(share.header.time).unwrap());

        // 11 ancestor headers with times centred on share.header.time so the
        // median equals it. Linked by prev pointers so validate_timestamp's walk
        // traverses them; the oldest has an all-zeros prev (genesis).
        let share_time = share.header.time;
        let mut headers: HashMap<BlockHash, ShareHeader> = HashMap::new();
        let mut prev = BlockHash::all_zeros();
        for offset in 0..MTP_WINDOW as i32 {
            let mut ancestor = TestShareBlockBuilder::new()
                .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
                .prev_share_blockhash(prev.to_string())
                .nonce(0xe9690000 + offset as u32)
                .build();
            ancestor.header.time = (share_time as i32 + offset - MTP_WINDOW as i32 / 2) as u32;
            prev = ancestor.block_hash();
            headers.insert(prev, ancestor.header);
        }
        share.header.prev_share_blockhash = prev;

        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_get_share_header()
            .returning(move |hash| {
                headers
                    .get(hash)
                    .cloned()
                    .ok_or_else(|| StoreError::NotFound(hash.to_string()))
            });

        let median = share_time;
        let error = validator()
            .validate_timestamp(&share, &chain_store_handle, &time_provider)
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            format!(
                "Share timestamp {} is not greater than median time past {median}",
                share.header.time as u64
            )
        );
    }

    /// Header sync applies median time past: a header no later than the
    /// median of its ancestors' times is rejected.
    #[test]
    fn test_validate_header_timestamp_rejects_a_time_not_after_median_time_past() {
        let time_provider = TestTimeProvider::new(SystemTime::now());
        let validator = DefaultShareValidator::with_time_provider(
            PoolDifficulty::default(),
            Arc::new(time_provider),
        );
        let mut header = TestShareBlockBuilder::new().build().header;
        header.time = 1_700_000_005;
        // Median of these eleven times is 1_700_000_005.
        let ancestor_times = [
            1_700_000_010,
            1_700_000_009,
            1_700_000_008,
            1_700_000_007,
            1_700_000_006,
            1_700_000_005,
            1_700_000_004,
            1_700_000_003,
            1_700_000_002,
            1_700_000_001,
            1_700_000_000,
        ];

        let error = validator
            .validate_header_timestamp(&header, &ancestor_times)
            .unwrap_err();

        assert_eq!(error.kind(), FailureKind::Consensus);
        assert!(
            error.to_string().contains("median time past"),
            "unexpected error: {error}"
        );
    }

    /// Header sync applies the future limit with the validator's own clock.
    /// The verdict depends on that clock, so the failure is `Recoverable`,
    /// never a reason to mark the share Invalid.
    #[test]
    fn test_validate_header_timestamp_rejects_a_time_too_far_ahead() {
        let mut time_provider = TestTimeProvider::new(SystemTime::now());
        time_provider.set_since_epoch(1_700_000_000);
        let validator = DefaultShareValidator::with_time_provider(
            PoolDifficulty::default(),
            Arc::new(time_provider),
        );
        let mut header = TestShareBlockBuilder::new().build().header;
        header.time = 1_700_000_000 + MAX_FUTURE_TIME_SECS as u32 + 1;

        let error = validator
            .validate_header_timestamp(&header, &[1_699_999_990])
            .unwrap_err();

        assert_eq!(error.kind(), FailureKind::Recoverable);
        assert!(
            error.to_string().contains("seconds ahead of local time"),
            "unexpected error: {error}"
        );
    }

    /// A header after its ancestors' median and within the future limit
    /// passes; exactly `MAX_FUTURE_TIME_SECS` ahead is still allowed.
    #[test]
    fn test_validate_header_timestamp_accepts_a_time_after_median_and_within_the_limit() {
        let mut time_provider = TestTimeProvider::new(SystemTime::now());
        time_provider.set_since_epoch(1_700_000_000);
        let validator = DefaultShareValidator::with_time_provider(
            PoolDifficulty::default(),
            Arc::new(time_provider),
        );
        let mut header = TestShareBlockBuilder::new().build().header;
        header.time = 1_700_000_000 + MAX_FUTURE_TIME_SECS as u32;

        validator
            .validate_header_timestamp(&header, &[1_699_999_990, 1_699_999_980])
            .expect("a time after the median and within the limit is valid");
    }

    /// A header with no ancestor times has nothing to measure median time
    /// past against; header sync always passes its parent's time at least.
    #[test]
    fn test_validate_header_timestamp_rejects_no_ancestor_times() {
        let validator = validator();
        let header = TestShareBlockBuilder::new().build().header;

        let error = validator
            .validate_header_timestamp(&header, &[])
            .unwrap_err();

        assert_eq!(error.kind(), FailureKind::Consensus);
    }

    #[tokio::test]
    async fn test_validate_timestamp_should_fail_for_future_timestamp() {
        let share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .build();
        let mut time_provider = TestTimeProvider::new(SystemTime::now());
        let local_time = share.header.time as u64 - (MAX_FUTURE_TIME_SECS + 1);
        time_provider.set_time(bitcoin::absolute::Time::from_consensus(local_time as u32).unwrap());

        let chain_store_handle = ChainStoreHandle::default();
        let error = validator()
            .validate_timestamp(&share, &chain_store_handle, &time_provider)
            .unwrap_err();
        assert!(
            error.to_string().contains("seconds ahead of local time"),
            "unexpected error: {error}"
        );
        //* Clock-dependent, so retried at organise rather than marked Invalid
        assert_eq!(error.kind(), FailureKind::Recoverable);
    }

    /// A far-future header is refused on arrival, before it can be stored or
    /// relayed, and the refusal is not a reason to mark it Invalid.
    #[test]
    fn test_validate_header_on_arrival_rejects_far_future_header() {
        let header = TestShareBlockBuilder::new().build().header;
        let mut time_provider = TestTimeProvider::new(SystemTime::now());
        time_provider.set_since_epoch(u64::from(header.time) - (MAX_FUTURE_TIME_SECS + 1));
        let validator = DefaultShareValidator::with_time_provider(
            PoolDifficulty::default(),
            Arc::new(time_provider),
        );

        let error = validator.validate_header_on_arrival(&header).unwrap_err();

        assert_eq!(error.kind(), FailureKind::Recoverable);
        assert!(
            error.to_string().contains("seconds ahead of local time"),
            "unexpected error: {error}"
        );
    }

    /// A sound Bitcoin Cash header 121 s ahead fails the arrival gate only for
    /// its time: the gate without the clock passes it, which is what lets
    /// `handle_share_block` keep the peer that sent it.
    #[test]
    fn test_validate_header_on_arrival_ignoring_clock_passes_a_sound_header_ahead_of_the_clock() {
        let header = TestShareBlockBuilder::new()
            .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
            .payout_address(PayoutAddress::from(Address::p2pkh(
                PubkeyHash::from_byte_array([0x22; 20]),
                Network::Regtest,
            )))
            .bits(CompactTarget::from_consensus(0x2100_ffff))
            .build()
            .header;
        let mut time_provider = TestTimeProvider::new(SystemTime::now());
        time_provider.set_since_epoch(u64::from(header.time) - (MAX_FUTURE_TIME_SECS + 1));
        let validator = DefaultShareValidator::with_time_provider(
            PoolDifficulty::default(),
            Arc::new(time_provider),
        )
        .for_chain(Chain::BitcoinCash)
        .with_target_ceiling(CompactTarget::from_consensus(0x2100_ffff));

        let error = validator.validate_header_on_arrival(&header).unwrap_err();
        assert_eq!(error.kind(), FailureKind::Recoverable);

        validator
            .validate_header_on_arrival_ignoring_clock(&header)
            .expect("only the clock refuses this header");
    }

    /// The gate without the clock still runs every other arrival rule: a
    /// header 121 s ahead whose hash misses its own target fails it with
    /// `Consensus`, so its time cannot spare its sender.
    // Asserts PoW rejection, which the `sim` feature deliberately disables.
    #[cfg(not(feature = "sim"))]
    #[test]
    fn test_validate_header_on_arrival_ignoring_clock_refuses_a_header_without_proof_of_work() {
        let header = TestShareBlockBuilder::new()
            .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
            .payout_address(PayoutAddress::from(Address::p2pkh(
                PubkeyHash::from_byte_array([0x22; 20]),
                Network::Regtest,
            )))
            .bits(CompactTarget::from_consensus(0x1d00_ffff))
            .build()
            .header;
        let mut time_provider = TestTimeProvider::new(SystemTime::now());
        time_provider.set_since_epoch(u64::from(header.time) - (MAX_FUTURE_TIME_SECS + 1));
        let validator = DefaultShareValidator::with_time_provider(
            PoolDifficulty::default(),
            Arc::new(time_provider),
        )
        .for_chain(Chain::BitcoinCash)
        .with_target_ceiling(CompactTarget::from_consensus(0x2100_ffff));

        let error = validator
            .validate_header_on_arrival_ignoring_clock(&header)
            .unwrap_err();

        assert_eq!(error.kind(), FailureKind::Consensus);
        assert!(
            error.to_string().contains("does not meet declared target"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn test_check_not_too_far_in_future_accepts_boundary() {
        let header = TestShareBlockBuilder::new().build().header;
        let mut time_provider = TestTimeProvider::new(SystemTime::now());
        time_provider.set_since_epoch(u64::from(header.time) - MAX_FUTURE_TIME_SECS);

        let result = check_not_too_far_in_future(header.time, &time_provider);

        assert!(result.is_ok(), "got: {result:?}");
    }

    #[tokio::test]
    async fn test_validate_timestamp_should_succeed_for_valid_timestamp() {
        let mut share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .build();
        let mut time_provider = TestTimeProvider::new(SystemTime::now());
        time_provider.set_time(bitcoin::absolute::Time::from_consensus(share.header.time).unwrap());

        // 11 ancestors all strictly older than share.header.time so the median
        // is below it. Linked by prev pointers for validate_timestamp's walk.
        let share_time = share.header.time;
        let mut headers: HashMap<BlockHash, ShareHeader> = HashMap::new();
        let mut prev = BlockHash::all_zeros();
        for offset in (1..=MTP_WINDOW as u32).rev() {
            let mut ancestor = TestShareBlockBuilder::new()
                .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
                .prev_share_blockhash(prev.to_string())
                .nonce(0xe9690000 + offset)
                .build();
            ancestor.header.time = share_time - offset;
            prev = ancestor.block_hash();
            headers.insert(prev, ancestor.header);
        }
        share.header.prev_share_blockhash = prev;

        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_get_share_header()
            .returning(move |hash| {
                headers
                    .get(hash)
                    .cloned()
                    .ok_or_else(|| StoreError::NotFound(hash.to_string()))
            });

        assert!(
            validator()
                .validate_timestamp(&share, &chain_store_handle, &time_provider)
                .is_ok()
        );
    }

    #[tokio::test]
    async fn test_validate_timestamp_fails_when_ancestor_header_missing() {
        let mut share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .build();
        let mut time_provider = TestTimeProvider::new(SystemTime::now());
        time_provider.set_time(bitcoin::absolute::Time::from_consensus(share.header.time).unwrap());

        // Parent header is not in the store, so the MTP walk cannot proceed.
        share.header.prev_share_blockhash = BlockHash::from_byte_array([7u8; 32]);
        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_get_share_header()
            .returning(|hash| Err(StoreError::NotFound(hash.to_string())));

        let error = validator()
            .validate_timestamp(&share, &chain_store_handle, &time_provider)
            .unwrap_err();
        assert!(
            error.to_string().contains("is not in the store"),
            "unexpected error: {error}"
        );
        // A header this node has not synced is not corruption: classifying it
        // StoreAccess would make the organise worker treat it as fatal.
        assert_eq!(error.kind(), FailureKind::Recoverable);
    }

    #[tokio::test]
    async fn test_validate_timestamp_store_read_failure_is_store_access() {
        let mut share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .build();
        let mut time_provider = TestTimeProvider::new(SystemTime::now());
        time_provider.set_time(bitcoin::absolute::Time::from_consensus(share.header.time).unwrap());

        share.header.prev_share_blockhash = BlockHash::from_byte_array([7u8; 32]);
        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_get_share_header()
            .returning(|_hash| Err(StoreError::Database("rocksdb read failed".to_string())));

        let error = validator()
            .validate_timestamp(&share, &chain_store_handle, &time_provider)
            .unwrap_err();
        assert_eq!(error.kind(), FailureKind::StoreAccess);
    }

    #[tokio::test]
    async fn test_validate_timestamp_succeeds_with_fewer_than_window_ancestors() {
        let mut share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .build();
        let mut time_provider = TestTimeProvider::new(SystemTime::now());
        time_provider.set_time(bitcoin::absolute::Time::from_consensus(share.header.time).unwrap());

        // Only 3 ancestors before genesis: the walk stops at the all-zeros prev
        // and the median is taken over the 3 available times.
        let share_time = share.header.time;
        let mut headers: HashMap<BlockHash, ShareHeader> = HashMap::new();
        let mut prev = BlockHash::all_zeros();
        for offset in (1..=3u32).rev() {
            let mut ancestor = TestShareBlockBuilder::new()
                .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
                .prev_share_blockhash(prev.to_string())
                .nonce(0xe9690000 + offset)
                .build();
            ancestor.header.time = share_time - offset;
            prev = ancestor.block_hash();
            headers.insert(prev, ancestor.header);
        }
        share.header.prev_share_blockhash = prev;

        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_get_share_header()
            .returning(move |hash| {
                headers
                    .get(hash)
                    .cloned()
                    .ok_or_else(|| StoreError::NotFound(hash.to_string()))
            });

        assert!(
            validator()
                .validate_timestamp(&share, &chain_store_handle, &time_provider)
                .is_ok()
        );
    }

    #[tokio::test]
    async fn test_validate_uncles_valid() {
        let mut chain_store_handle = ChainStoreHandle::default();

        let uncle1 = TestShareBlockBuilder::new().miner_pubkey(PUBKEY_G).build();
        let uncle2 = TestShareBlockBuilder::new().miner_pubkey(PUBKEY_2G).build();
        let uncle3 = TestShareBlockBuilder::new().miner_pubkey(PUBKEY_3G).build();

        // All uncles exist
        chain_store_handle
            .expect_share_block_exists()
            .returning(|_| true);
        // Parent (all-zeros) at height 20 -> nephew at 21; uncles at 20 (depth 1).
        chain_store_handle
            .expect_get_block_metadata_batch()
            .returning(|hashes| {
                Ok(hashes
                    .iter()
                    .map(|h| (*h, metadata_at_height(20)))
                    .collect())
            });

        let valid_share = TestShareBlockBuilder::new()
            .uncles(vec![
                uncle1.block_hash(),
                uncle2.block_hash(),
                uncle3.block_hash(),
            ])
            .miner_pubkey(PUBKEY_G)
            .build();

        assert!(
            validator()
                .validate_uncles(&valid_share.header, &chain_store_handle)
                .is_ok()
        );
    }

    #[tokio::test]
    async fn test_validate_uncles_too_many() {
        let chain_store_handle = ChainStoreHandle::default();

        let uncle1 = TestShareBlockBuilder::new().miner_pubkey(PUBKEY_G).build();
        let uncle2 = TestShareBlockBuilder::new().miner_pubkey(PUBKEY_2G).build();
        let uncle3 = TestShareBlockBuilder::new().miner_pubkey(PUBKEY_3G).build();
        let uncle4 = TestShareBlockBuilder::new().miner_pubkey(PUBKEY_4G).build();

        let invalid_share = TestShareBlockBuilder::new()
            .uncles(vec![
                uncle1.block_hash(),
                uncle2.block_hash(),
                uncle3.block_hash(),
                uncle4.block_hash(),
            ])
            .miner_pubkey(PUBKEY_G)
            .build();

        let result = validator().validate_uncles(&invalid_share.header, &chain_store_handle);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("Too many uncles"));
    }

    #[tokio::test]
    async fn test_validate_uncles_duplicate() {
        let chain_store_handle = ChainStoreHandle::default();

        let uncle1 = TestShareBlockBuilder::new().miner_pubkey(PUBKEY_G).build();

        let invalid_share = TestShareBlockBuilder::new()
            .uncles(vec![uncle1.block_hash(), uncle1.block_hash()])
            .miner_pubkey(PUBKEY_G)
            .build();

        let result = validator().validate_uncles(&invalid_share.header, &chain_store_handle);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("duplicate uncles"));
    }

    /// An uncle whose block body is missing is not judged by the chain-shape
    /// rules, which must stay a pure function of the chain rather than of what
    /// this node happens to hold.
    #[tokio::test]
    async fn test_validate_uncle_bodies_present_requires_the_body() {
        let mut chain_store_handle = ChainStoreHandle::default();

        chain_store_handle
            .expect_share_block_exists()
            .returning(|_| false);

        let non_existent_hash = "0000000086704a35f17580d06f76d4c02d2b1f68774800675fb45f0411205bb7"
            .parse::<BlockHash>()
            .unwrap();

        let invalid_share = TestShareBlockBuilder::new()
            .uncles(vec![non_existent_hash])
            .miner_pubkey(PUBKEY_G)
            .build();

        let error = validator()
            .validate_uncle_bodies_present(&invalid_share, &chain_store_handle)
            .unwrap_err();
        assert_eq!(error.kind(), FailureKind::Recoverable);
        assert!(error.to_string().contains("not found in store"));
    }

    /// Uncle acceptance does not consult whether an uncle's body is stored.
    ///
    /// That is node-local state, not chain shape, and it is what the below-zone
    /// tier must not be held to: the BlockReceiver admits a block whose uncle
    /// sits below `prune_height` because such bodies are never fetched, so
    /// requiring one here left the block stored and permanently unvalidatable,
    /// waiting on data nothing will ever request.
    #[tokio::test]
    async fn test_validate_uncles_does_not_require_uncle_bodies() {
        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle.expect_share_block_exists().never();

        let uncle = TestShareBlockBuilder::new().miner_pubkey(PUBKEY_G).build();
        let uncle_hash = uncle.block_hash();
        // Parent (all-zeros) at height 20 -> nephew at 21; uncle at 20.
        chain_store_handle
            .expect_get_block_metadata_batch()
            .returning(|hashes| {
                Ok(hashes
                    .iter()
                    .map(|hash| (*hash, metadata_at_height(20)))
                    .collect())
            });

        let share = TestShareBlockBuilder::new()
            .uncles(vec![uncle_hash])
            .miner_pubkey(PUBKEY_2G)
            .build();

        validator()
            .validate_uncles(&share.header, &chain_store_handle)
            .expect("chain-shape acceptance must not depend on stored bodies");
    }

    #[tokio::test]
    async fn test_validate_uncles_rejects_ancestor() {
        let mut chain_store_handle = ChainStoreHandle::default();

        // The uncle is the nephew's grandparent -- on its own ancestry, which
        // would be double-counted in the payout window.
        let uncle = TestShareBlockBuilder::new().miner_pubkey(PUBKEY_G).build();
        let uncle_hash = uncle.block_hash();
        let parent = TestShareBlockBuilder::new()
            .prev_share_blockhash(uncle_hash.to_string())
            .miner_pubkey(PUBKEY_2G)
            .build();
        let parent_hash = parent.block_hash();

        chain_store_handle
            .expect_share_block_exists()
            .returning(|_| true);
        // Parent at height 20 -> nephew at 21; uncle (grandparent) at 19, depth 2.
        chain_store_handle
            .expect_get_block_metadata_batch()
            .returning(move |hashes| {
                Ok(hashes
                    .iter()
                    .map(|hash| {
                        let height = if *hash == uncle_hash { 19 } else { 20 };
                        (*hash, metadata_at_height(height))
                    })
                    .collect())
            });
        // Ancestry walk: parent -> uncle (grandparent) -> genesis sentinel.
        let parent_header = parent.header.clone();
        let uncle_header = uncle.header.clone();
        chain_store_handle
            .expect_get_share_header()
            .returning(move |hash| {
                if *hash == parent_hash {
                    Ok(parent_header.clone())
                } else {
                    Ok(uncle_header.clone())
                }
            });

        let invalid_share = TestShareBlockBuilder::new()
            .prev_share_blockhash(parent_hash.to_string())
            .uncles(vec![uncle_hash])
            .miner_pubkey(PUBKEY_3G)
            .build();

        let error = validator()
            .validate_uncles(&invalid_share.header, &chain_store_handle)
            .unwrap_err();
        // A rule violation with all data present is a Consensus failure.
        assert_eq!(error.kind(), FailureKind::Consensus);
        assert!(error.to_string().contains("is an ancestor of the nephew"));
    }

    /// A uncle-position check that cannot read the parent's metadata is a
    /// Recoverable failure (a stage-1 dependency that can still arrive), not a
    /// consensus violation and not fatal -- the block is retried when the data
    /// lands, never marked Invalid.
    #[tokio::test]
    async fn test_validate_uncle_positions_missing_parent_is_recoverable() {
        let mut chain_store_handle = ChainStoreHandle::default();
        let uncle = TestShareBlockBuilder::new().miner_pubkey(PUBKEY_G).build();

        chain_store_handle
            .expect_share_block_exists()
            .returning(|_| true);
        // The batch returns nothing, so the parent's metadata is missing.
        chain_store_handle
            .expect_get_block_metadata_batch()
            .returning(|_| Ok(Vec::new()));

        let share = TestShareBlockBuilder::new()
            .uncles(vec![uncle.block_hash()])
            .miner_pubkey(PUBKEY_2G)
            .build();

        let error = validator()
            .validate_uncles(&share.header, &chain_store_handle)
            .unwrap_err();
        assert_eq!(error.kind(), FailureKind::Recoverable);
        assert!(error.to_string().contains("metadata not found"));
    }

    #[tokio::test]
    async fn test_validate_uncles_allows_non_ancestor() {
        let mut chain_store_handle = ChainStoreHandle::default();

        let uncle = TestShareBlockBuilder::new().miner_pubkey(PUBKEY_G).build();
        let uncle_hash = uncle.block_hash();

        chain_store_handle
            .expect_share_block_exists()
            .returning(|_| true);
        // Parent (all-zeros) at height 20 -> nephew at 21; uncle at 20 (depth 1).
        // The parent is the genesis sentinel, so the nephew has no stored
        // ancestors and the uncle is trivially not an ancestor.
        chain_store_handle
            .expect_get_block_metadata_batch()
            .returning(|hashes| {
                Ok(hashes
                    .iter()
                    .map(|h| (*h, metadata_at_height(20)))
                    .collect())
            });

        let share = TestShareBlockBuilder::new()
            .uncles(vec![uncle_hash])
            .miner_pubkey(PUBKEY_2G)
            .build();

        assert!(
            validator()
                .validate_uncles(&share.header, &chain_store_handle)
                .is_ok()
        );
    }

    // Regression cases ported from pool2win's upstream P2Poolv2 commit
    // a57252b454a09c0307428158093a16bd1194f905 (MIT OR Apache-2.0).
    /// An uncle already listed by the nephew's parent is rejected as
    /// it would have its work and payout counted twice on one chain.
    #[tokio::test]
    async fn test_validate_uncles_rejects_uncle_listed_by_parent() {
        let mut chain_store_handle = ChainStoreHandle::default();

        // grandparent (h:19) <- parent (h:20, lists uncle) <- nephew (h:21).
        // The uncle (h:19) is the grandparent's sibling.
        let grandparent = TestShareBlockBuilder::new().miner_pubkey(PUBKEY_G).build();
        let grandparent_hash = grandparent.block_hash();
        let uncle = TestShareBlockBuilder::new().miner_pubkey(PUBKEY_2G).build();
        let uncle_hash = uncle.block_hash();
        let parent = TestShareBlockBuilder::new()
            .prev_share_blockhash(grandparent_hash.to_string())
            .uncles(vec![uncle_hash])
            .miner_pubkey(PUBKEY_3G)
            .build();
        let parent_hash = parent.block_hash();

        chain_store_handle
            .expect_get_block_metadata_batch()
            .withf(move |hashes| hashes == [parent_hash, uncle_hash])
            .times(1)
            .returning(move |_| {
                Ok(vec![
                    (parent_hash, metadata_at_height(20)),
                    (uncle_hash, metadata_at_height(19)),
                ])
            });
        // Ancestry walk: parent -> grandparent -> genesis sentinel.
        let parent_header = parent.header.clone();
        let grandparent_header = grandparent.header.clone();
        chain_store_handle
            .expect_get_share_header()
            .returning(move |hash| {
                if *hash == parent_hash {
                    Ok(parent_header.clone())
                } else {
                    Ok(grandparent_header.clone())
                }
            });

        let invalid_share = TestShareBlockBuilder::new()
            .prev_share_blockhash(parent_hash.to_string())
            .uncles(vec![uncle_hash])
            .miner_pubkey(PUBKEY_4G)
            .build();

        let error = validator()
            .validate_uncles(&invalid_share.header, &chain_store_handle)
            .unwrap_err();
        assert_eq!(error.kind(), FailureKind::Consensus);
        assert!(
            error
                .to_string()
                .contains("is already an uncle of an ancestor of the nephew")
        );
    }

    /// The reuse check covers every ancestor that could have listed the uncle,
    /// not only the parent.
    #[tokio::test]
    async fn test_validate_uncles_rejects_uncle_listed_by_grandparent() {
        let mut chain_store_handle = ChainStoreHandle::default();

        // great-grandparent (h:18) <- grandparent (h:19, lists uncle)
        // <- parent (h:20) <- nephew (h:21). The uncle (h:18) is the
        // great-grandparent's sibling, MAX_UNCLES_DEPTH below the nephew.
        let great_grandparent = TestShareBlockBuilder::new().miner_pubkey(PUBKEY_G).build();
        let great_grandparent_hash = great_grandparent.block_hash();
        let uncle = TestShareBlockBuilder::new().miner_pubkey(PUBKEY_2G).build();
        let uncle_hash = uncle.block_hash();
        let grandparent = TestShareBlockBuilder::new()
            .prev_share_blockhash(great_grandparent_hash.to_string())
            .uncles(vec![uncle_hash])
            .miner_pubkey(PUBKEY_3G)
            .build();
        let grandparent_hash = grandparent.block_hash();
        let parent = TestShareBlockBuilder::new()
            .prev_share_blockhash(grandparent_hash.to_string())
            .miner_pubkey(PUBKEY_4G)
            .build();
        let parent_hash = parent.block_hash();

        chain_store_handle
            .expect_get_block_metadata_batch()
            .withf(move |hashes| hashes == [parent_hash, uncle_hash])
            .times(1)
            .returning(move |_| {
                Ok(vec![
                    (parent_hash, metadata_at_height(20)),
                    (uncle_hash, metadata_at_height(18)),
                ])
            });
        // Ancestry walk: parent -> grandparent -> great-grandparent.
        let parent_header = parent.header.clone();
        let grandparent_header = grandparent.header.clone();
        let great_grandparent_header = great_grandparent.header.clone();
        chain_store_handle
            .expect_get_share_header()
            .returning(move |hash| {
                if *hash == parent_hash {
                    Ok(parent_header.clone())
                } else if *hash == grandparent_hash {
                    Ok(grandparent_header.clone())
                } else {
                    Ok(great_grandparent_header.clone())
                }
            });

        let invalid_share = TestShareBlockBuilder::new()
            .prev_share_blockhash(parent_hash.to_string())
            .uncles(vec![uncle_hash])
            .miner_pubkey(PUBKEY_5G)
            .build();

        let error = validator()
            .validate_uncles(&invalid_share.header, &chain_store_handle)
            .unwrap_err();
        assert_eq!(error.kind(), FailureKind::Consensus);
        assert!(
            error
                .to_string()
                .contains("is already an uncle of an ancestor of the nephew")
        );
    }

    /// Two nephews racing at the same height may both list the same uncle:
    /// neither is an ancestor of the other, so neither share is rejected.
    #[tokio::test]
    async fn test_validate_uncles_allows_sibling_nephews_listing_same_uncle() {
        let mut chain_store_handle = ChainStoreHandle::default();

        // parent (h:20) has two children, both at h:21, both listing the
        // uncle (h:20, the parent's sibling).
        let parent = TestShareBlockBuilder::new().miner_pubkey(PUBKEY_G).build();
        let parent_hash = parent.block_hash();
        let uncle = TestShareBlockBuilder::new().miner_pubkey(PUBKEY_2G).build();
        let uncle_hash = uncle.block_hash();

        chain_store_handle
            .expect_get_block_metadata_batch()
            .withf(move |hashes| hashes == [parent_hash, uncle_hash])
            .times(2)
            .returning(move |_| {
                Ok(vec![
                    (parent_hash, metadata_at_height(20)),
                    (uncle_hash, metadata_at_height(20)),
                ])
            });
        // Ancestry walk: parent -> genesis sentinel.
        let parent_header = parent.header.clone();
        chain_store_handle
            .expect_get_share_header()
            .returning(move |_| Ok(parent_header.clone()));

        let first_nephew = TestShareBlockBuilder::new()
            .prev_share_blockhash(parent_hash.to_string())
            .uncles(vec![uncle_hash])
            .miner_pubkey(PUBKEY_3G)
            .build();
        let second_nephew = TestShareBlockBuilder::new()
            .prev_share_blockhash(parent_hash.to_string())
            .uncles(vec![uncle_hash])
            .miner_pubkey(PUBKEY_4G)
            .build();

        assert!(
            validator()
                .validate_uncles(&first_nephew.header, &chain_store_handle)
                .is_ok()
        );
        assert!(
            validator()
                .validate_uncles(&second_nephew.header, &chain_store_handle)
                .is_ok()
        );
    }

    /// The losing nephew of a race can itself be an uncle on the winning chain,
    /// even though both nephews listed the same uncle. Only uncles listed by
    /// ancestors count, not uncles listed by uncles.
    #[tokio::test]
    async fn test_validate_uncles_allows_losing_nephew_as_uncle() {
        let mut chain_store_handle = ChainStoreHandle::default();

        // parent (h:20) <- winning_nephew (h:21, lists shared_uncle)
        //               <- losing_nephew (h:21, lists shared_uncle)
        // share (h:22) builds on winning_nephew and lists losing_nephew.
        let parent = TestShareBlockBuilder::new().miner_pubkey(PUBKEY_G).build();
        let parent_hash = parent.block_hash();
        let shared_uncle = TestShareBlockBuilder::new().miner_pubkey(PUBKEY_2G).build();
        let shared_uncle_hash = shared_uncle.block_hash();
        let winning_nephew = TestShareBlockBuilder::new()
            .prev_share_blockhash(parent_hash.to_string())
            .uncles(vec![shared_uncle_hash])
            .miner_pubkey(PUBKEY_3G)
            .build();
        let winning_nephew_hash = winning_nephew.block_hash();
        let losing_nephew = TestShareBlockBuilder::new()
            .prev_share_blockhash(parent_hash.to_string())
            .uncles(vec![shared_uncle_hash])
            .miner_pubkey(PUBKEY_4G)
            .build();
        let losing_nephew_hash = losing_nephew.block_hash();

        // Both nephews at h:21, so the share is at h:22.
        chain_store_handle
            .expect_get_block_metadata_batch()
            .withf(move |hashes| hashes == [winning_nephew_hash, losing_nephew_hash])
            .times(1)
            .returning(move |_| {
                Ok(vec![
                    (winning_nephew_hash, metadata_at_height(21)),
                    (losing_nephew_hash, metadata_at_height(21)),
                ])
            });
        // Ancestry walk: winning_nephew -> parent -> genesis sentinel.
        let winning_nephew_header = winning_nephew.header.clone();
        let parent_header = parent.header.clone();
        chain_store_handle
            .expect_get_share_header()
            .returning(move |hash| {
                if *hash == winning_nephew_hash {
                    Ok(winning_nephew_header.clone())
                } else {
                    Ok(parent_header.clone())
                }
            });

        let share = TestShareBlockBuilder::new()
            .prev_share_blockhash(winning_nephew_hash.to_string())
            .uncles(vec![losing_nephew_hash])
            .miner_pubkey(PUBKEY_5G)
            .build();

        assert!(
            validator()
                .validate_uncles(&share.header, &chain_store_handle)
                .is_ok()
        );
    }

    #[tokio::test]
    async fn test_validate_uncles_rejects_too_deep() {
        let mut chain_store_handle = ChainStoreHandle::default();

        let uncle = TestShareBlockBuilder::new().miner_pubkey(PUBKEY_G).build();
        let uncle_hash = uncle.block_hash();

        chain_store_handle
            .expect_share_block_exists()
            .returning(|_| true);
        // Parent (all-zeros) at height 20 -> nephew at 21; uncle at 17 is 4
        // heights below, deeper than MAX_UNCLES_DEPTH (3).
        chain_store_handle
            .expect_get_block_metadata_batch()
            .returning(move |hashes| {
                Ok(hashes
                    .iter()
                    .map(|hash| {
                        let height = if *hash == uncle_hash { 17 } else { 20 };
                        (*hash, metadata_at_height(height))
                    })
                    .collect())
            });

        let invalid_share = TestShareBlockBuilder::new()
            .uncles(vec![uncle_hash])
            .miner_pubkey(PUBKEY_G)
            .build();

        let result = validator().validate_uncles(&invalid_share.header, &chain_store_handle);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("more than 3 below nephew height")
        );
    }

    #[tokio::test]
    async fn test_validate_uncles_rejects_not_below_nephew() {
        let mut chain_store_handle = ChainStoreHandle::default();

        let uncle = TestShareBlockBuilder::new().miner_pubkey(PUBKEY_G).build();
        let uncle_hash = uncle.block_hash();

        chain_store_handle
            .expect_share_block_exists()
            .returning(|_| true);
        // Parent (all-zeros) at height 20 -> nephew at 21; uncle also at 21 is
        // not strictly below the nephew (a sibling height, not an ancestor).
        chain_store_handle
            .expect_get_block_metadata_batch()
            .returning(move |hashes| {
                Ok(hashes
                    .iter()
                    .map(|hash| {
                        let height = if *hash == uncle_hash { 21 } else { 20 };
                        (*hash, metadata_at_height(height))
                    })
                    .collect())
            });

        let invalid_share = TestShareBlockBuilder::new()
            .uncles(vec![uncle_hash])
            .miner_pubkey(PUBKEY_G)
            .build();

        let result = validator().validate_uncles(&invalid_share.header, &chain_store_handle);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("not below nephew height")
        );
    }

    #[tokio::test]
    async fn test_validate_uncles_allows_max_depth_boundary() {
        let mut chain_store_handle = ChainStoreHandle::default();

        let uncle = TestShareBlockBuilder::new().miner_pubkey(PUBKEY_G).build();
        let uncle_hash = uncle.block_hash();

        chain_store_handle
            .expect_share_block_exists()
            .returning(|_| true);
        // Parent (all-zeros) at height 20 -> nephew at 21; uncle at 18 is
        // exactly MAX_UNCLES_DEPTH (3) heights below, the deepest allowed.
        chain_store_handle
            .expect_get_block_metadata_batch()
            .returning(move |hashes| {
                Ok(hashes
                    .iter()
                    .map(|hash| {
                        let height = if *hash == uncle_hash { 18 } else { 20 };
                        (*hash, metadata_at_height(height))
                    })
                    .collect())
            });

        let valid_share = TestShareBlockBuilder::new()
            .uncles(vec![uncle_hash])
            .miner_pubkey(PUBKEY_G)
            .build();

        assert!(
            validator()
                .validate_uncles(&valid_share.header, &chain_store_handle)
                .is_ok()
        );
    }

    #[test_log::test(tokio::test)]
    async fn test_validate_share() {
        let mut chain_store_handle = ChainStoreHandle::default();

        let share_block = build_block_from_work_components(
            "../p2poolv2_tests/test_data/validation/stratum/b/",
            TEST_COINBASE_NSECS,
        );

        // Mark as BlockValid so validate_with_pool_difficulty is skipped.
        // The test fixture's bitcoin header doesn't have valid PoW against
        // pool difficulty. Pool difficulty is tested in dedicated tests.
        chain_store_handle
            .expect_has_status()
            .returning(|_, _| true);
        chain_store_handle
            .expect_add_share_block()
            .with(mockall::predicate::eq(share_block.clone()))
            .returning(|_| Ok(()));
        chain_store_handle
            .expect_get_share()
            .with(eq(bitcoin::BlockHash::all_zeros()))
            .returning(|_| Some(genesis_for_tests()));

        let validator = DefaultShareValidator::new(PoolDifficulty::default());
        let result = validator.validate_share_block(&share_block, &chain_store_handle);

        assert!(result.is_ok(), "Expected Ok, got: {:?}", result.err());
    }

    #[test]
    fn test_validate_share_block_returns_ok_for_block_valid_status() {
        let mut chain_store_handle = ChainStoreHandle::default();
        let share_block = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .build();

        chain_store_handle
            .expect_has_status()
            .returning(|_, _| true);

        let result = validator().validate_share_block(&share_block, &chain_store_handle);
        assert!(
            result.is_ok(),
            "Expected Ok for BlockValid status, got: {:?}",
            result.err()
        );
    }

    /// A body whose weak shares were pruned reaches full validation only when
    /// the candidate tip fell back across the payout depth after it was
    /// stored. The weak share checks need them whole, so it gets no verdict,
    /// never a false root mismatch or a miscount of its asking weak shares.
    #[test]
    fn test_validate_share_block_leaves_a_pruned_body_without_a_verdict() {
        let mut chain_store_handle = ChainStoreHandle::default();
        let mut share_block = TestShareBlockBuilder::new()
            .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
            .weak_shares(vec![test_weak_share_on(BlockHash::all_zeros(), 1)])
            .weak_asking(1)
            .build();
        share_block.pruned_weak_shares = Some(PrunedWeakShares::of(&share_block.weak_shares));
        share_block.weak_shares.clear();
        chain_store_handle
            .expect_has_status()
            .returning(|_, _| false);

        let error = validator()
            .validate_share_block(&share_block, &chain_store_handle)
            .unwrap_err();

        assert_eq!(error.kind(), FailureKind::Unresolvable);
        assert!(error.to_string().contains("pruned"), "{error}");
    }

    #[test]
    fn test_validate_below_pplns_depth_returns_ok_for_block_valid_status() {
        let mut chain_store_handle = ChainStoreHandle::default();
        let share_block = TestShareBlockBuilder::new().build();

        chain_store_handle
            .expect_has_status()
            .returning(|_, _| true);

        let result = validator().validate_below_pplns_depth(&share_block, &chain_store_handle);
        assert!(
            result.is_ok(),
            "Expected Ok for BlockValid status, got: {:?}",
            result.err()
        );
    }

    #[test_log::test(tokio::test)]
    async fn test_validate_below_pplns_depth_passes_with_fixture_block() {
        let mut chain_store_handle = ChainStoreHandle::default();

        let share_block = build_block_from_work_components(
            "../p2poolv2_tests/test_data/validation/stratum/b/",
            TEST_COINBASE_NSECS,
        );

        // Mark as BlockValid so validate_with_pool_difficulty is skipped.
        // The test fixture's bitcoin header doesn't have valid PoW against
        // pool difficulty. Pool difficulty is tested in dedicated tests.
        chain_store_handle
            .expect_has_status()
            .returning(|_, _| true);

        let result = validator().validate_below_pplns_depth(&share_block, &chain_store_handle);
        assert!(result.is_ok(), "Expected Ok, got: {:?}", result.err());
    }

    /// Below the PPLNS depth the body is still checked against the
    /// `share_witness_root` its proof commits to: a block whose header proof
    /// verifies but whose body carries other transactions is rejected.
    #[test]
    fn test_validate_below_pplns_depth_rejects_body_not_matching_proof_root() {
        let mut chain_store_handle = ChainStoreHandle::default();
        let mut share_block = TestShareBlockBuilder::new()
            .prev_share_blockhash(
                "0000000086704a35f17580d06f76d4c02d2b1f68774800675fb45f0411205bb5".to_string(),
            )
            .build();
        share_block
            .transactions
            .push(ShareTransaction(test_coinbase_transaction(1)));

        chain_store_handle
            .expect_has_status()
            .returning(|_, _| false);

        let error = validator()
            .validate_below_pplns_depth(&share_block, &chain_store_handle)
            .unwrap_err();
        assert_eq!(error.kind(), FailureKind::Consensus);
        assert!(
            error.to_string().contains("witness root"),
            "unexpected error: {error}"
        );
    }

    /// Below the PPLNS depth transactions are not validated, so a coinbase
    /// copy after index 0 that the header commits to used to pass. It is
    /// rejected as a bad block, not dropped as a bad copy: the header binds it.
    #[test]
    fn test_validate_below_pplns_depth_rejects_coinbase_after_index_zero() {
        let mut chain_store_handle = ChainStoreHandle::default();
        let share_block = TestShareBlockBuilder::new()
            .prev_share_blockhash(
                "0000000086704a35f17580d06f76d4c02d2b1f68774800675fb45f0411205bb5".to_string(),
            )
            .add_transaction(test_coinbase_transaction(1))
            .build();
        assert!(
            validator()
                .validate_body_matches_header(&share_block)
                .is_ok()
        );

        chain_store_handle
            .expect_has_status()
            .returning(|_, _| false);

        let error = validator()
            .validate_below_pplns_depth(&share_block, &chain_store_handle)
            .unwrap_err();
        assert_eq!(error.kind(), FailureKind::Consensus);
        assert!(
            error.to_string().contains("only index 0"),
            "unexpected error: {error}"
        );
    }

    /// The coinbase proof binds every share field to the bitcoin header's proof
    /// of work, so a bitcoin header replayed under another parent is rejected
    /// at the gate.
    ///
    /// `validate_header_on_arrival` reads only the uncle count, the
    /// declared bits and `bitcoin_header.block_hash()`, so it cannot tell the
    /// two apart. `validate_coinbase_proof` rebuilds the commitment from the
    /// share fields and checks it ends the coinbase the bitcoin header commits
    /// to -- needing neither the body nor the PPLNS window.
    #[test]
    fn test_coinbase_proof_rejects_replayed_bitcoin_header_under_other_share_fields() {
        let original = TestShareBlockBuilder::new()
            .prev_share_blockhash(
                "0000000086704a35f17580d06f76d4c02d2b1f68774800675fb45f0411205bb5".to_string(),
            )
            .build();

        let mut replayed = original.header.clone();
        replayed.prev_share_blockhash = BlockHash::from_byte_array([0x7a; 32]);

        assert_ne!(
            original.header.block_hash(),
            replayed.block_hash(),
            "the replay is a distinct block to every dedupe in the pipeline"
        );
        assert_eq!(
            original.header.bitcoin_header.block_hash(),
            replayed.bitcoin_header.block_hash(),
            "carrying the same proof of work"
        );

        let validator = validator();
        assert!(
            validator
                .validate_coinbase_proof(&original.header, &original.template_merkle_branches)
                .is_ok()
        );
        let error = validator
            .validate_coinbase_proof(&replayed, &original.template_merkle_branches)
            .unwrap_err();
        assert_eq!(error.kind(), FailureKind::Consensus);
        assert!(error.to_string().contains("Invalid coinbase proof"));
    }

    /// The `share_witness_root` a header's proof carries must be the root of
    /// the block's own non-coinbase transactions.
    #[test]
    fn test_validate_body_matches_header_rejects_root_not_matching_transactions() {
        let mut share_block = TestShareBlockBuilder::new()
            .prev_share_blockhash(
                "0000000086704a35f17580d06f76d4c02d2b1f68774800675fb45f0411205bb5".to_string(),
            )
            .build();
        let validator = validator();
        assert!(validator.validate_body_matches_header(&share_block).is_ok());

        share_block.header.coinbase_proof.share_witness_root =
            WitnessMerkleNode::from_byte_array([0x11; 32]);
        let error = validator
            .validate_body_matches_header(&share_block)
            .unwrap_err();
        assert_eq!(error.kind(), FailureKind::Consensus);
        assert!(error.to_string().contains("witness root"));
    }

    #[test]
    fn test_validate_share_header_valid() {
        let mut chain_store_handle = ChainStoreHandle::default();
        let mut pool_difficulty = PoolDifficulty::default();
        let test_data = load_share_headers_test_data();
        let header: ShareHeader =
            serde_json::from_value(test_data["valid_header"].clone()).unwrap();

        setup_pool_difficulty_mocks(
            &mut chain_store_handle,
            &mut pool_difficulty,
            BlockHash::all_zeros(),
            0x207FFFFF,
        );

        let result = validator_with(pool_difficulty)
            .validate_with_pool_difficulty(&header, &chain_store_handle);
        assert!(result.is_ok());
    }

    #[test]
    fn test_validate_share_header_fails_for_bits_mismatch() {
        let mut chain_store_handle = ChainStoreHandle::default();
        let mut pool_difficulty = PoolDifficulty::default();
        let test_data = load_share_headers_test_data();
        let header: ShareHeader =
            serde_json::from_value(test_data["tight_target_header"].clone()).unwrap();

        setup_pool_difficulty_mocks(
            &mut chain_store_handle,
            &mut pool_difficulty,
            BlockHash::all_zeros(),
            0x02020000,
        );

        let error = validator_with(pool_difficulty)
            .validate_with_pool_difficulty(&header, &chain_store_handle)
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("does not match calculated pool target")
        );
    }

    // Asserts PoW rejection, which the `sim` feature deliberately disables.
    #[cfg(not(feature = "sim"))]
    #[test]
    fn test_validate_share_header_fails_for_insufficient_work() {
        let mut chain_store_handle = ChainStoreHandle::default();
        let mut pool_difficulty = PoolDifficulty::default();
        let test_data = load_share_headers_test_data();
        let mut header: ShareHeader =
            serde_json::from_value(test_data["tight_target_header"].clone()).unwrap();

        // Use a tight target that matches the header bits so the bits check
        // passes, but the block hash will not meet this tight target.
        let tight_target_bits = 0x01010000u32;
        header.bits = bitcoin::CompactTarget::from_consensus(tight_target_bits);

        setup_pool_difficulty_mocks(
            &mut chain_store_handle,
            &mut pool_difficulty,
            BlockHash::all_zeros(),
            tight_target_bits,
        );

        let error = validator_with(pool_difficulty)
            .validate_with_pool_difficulty(&header, &chain_store_handle)
            .unwrap_err();
        assert!(error.to_string().contains("does not meet share target"));
    }

    #[test]
    fn test_validate_header_on_arrival_rejects_too_many_uncles_in_fixture() {
        let test_data = load_share_headers_test_data();
        let header: ShareHeader =
            serde_json::from_value(test_data["too_many_uncles_header"].clone()).unwrap();

        let error = validator().validate_header_on_arrival(&header).unwrap_err();
        assert!(error.to_string().contains("Too many uncles"));
    }

    #[test]
    fn test_validate_share_header_succeeds_with_max_uncles() {
        let mut chain_store_handle = ChainStoreHandle::default();
        let mut pool_difficulty = PoolDifficulty::default();
        let test_data = load_share_headers_test_data();
        let header: ShareHeader =
            serde_json::from_value(test_data["max_uncles_header"].clone()).unwrap();

        setup_pool_difficulty_mocks(
            &mut chain_store_handle,
            &mut pool_difficulty,
            BlockHash::all_zeros(),
            0x207FFFFF,
        );

        let result = validator_with(pool_difficulty)
            .validate_with_pool_difficulty(&header, &chain_store_handle);
        assert!(result.is_ok(), "Expected Ok but got: {:?}", result.err());
    }

    /// Build a transaction with a large script to produce a specific serialized size.
    fn build_large_transaction(target_size: usize) -> bitcoin::Transaction {
        let script = ScriptBuf::from_bytes(vec![0u8; target_size]);
        bitcoin::Transaction {
            version: bitcoin::transaction::Version::ONE,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: Vec::new(),
            output: vec![TxOut {
                value: bitcoin::Amount::ZERO,
                script_pubkey: script,
            }],
        }
    }

    #[test]
    fn test_validate_block_size_succeeds_for_small_block() {
        let share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .build();

        let result = validator().validate_block_size(&share);
        assert!(result.is_ok());
    }

    #[test]
    fn test_validate_block_size_fails_when_exceeding_limit() {
        let large_tx = build_large_transaction(BLOCK_TXS_SIZE_LIMIT as usize);
        let share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .add_transaction(large_tx)
            .build();

        let result = validator().validate_block_size(&share);
        let error = result.unwrap_err();
        assert!(error.to_string().contains("exceeds limit of"));
    }

    /// The bitcoin coinbase travels and is buffered with the block, so it
    /// counts toward the size limit. A miner can make it as large as a
    /// message allows; uncounted, a block of small share transactions could
    /// still pin close to `MAX_P2P_MESSAGE_SIZE` in every buffered slot.
    #[test]
    fn test_validate_block_size_fails_when_bitcoin_coinbase_exceeds_limit() {
        let mut share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .build();
        share.bitcoin_coinbase.output[0].script_pubkey =
            ScriptBuf::from_bytes(vec![0u8; BLOCK_TXS_SIZE_LIMIT as usize]);

        let error = validator().validate_block_size(&share).unwrap_err();
        assert!(
            error.to_string().contains("exceeds limit of"),
            "unexpected error: {error}"
        );
    }

    /// On Bitcoin Cash the bitcoin coinbase has BCH's own transaction limit:
    /// a coinbase of about 1,000,000 bytes, which pays every one of some
    /// 29,000 miners directly, fits beside the share's own transactions.
    #[test]
    fn bitcoin_cash_accepts_a_coinbase_up_to_bchs_transaction_limit() {
        let mut share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .build();
        let base = share.bitcoin_coinbase.total_size();
        let old_script = share.bitcoin_coinbase.output[0].script_pubkey.len();
        // The script's one-byte length becomes five bytes past 65,535.
        share.bitcoin_coinbase.output[0].script_pubkey =
            ScriptBuf::from_bytes(vec![0u8; BCH_MAX_TX_SIZE - base + old_script - 4]);
        assert_eq!(share.bitcoin_coinbase.total_size(), BCH_MAX_TX_SIZE);

        assert!(
            validator()
                .for_chain(Chain::BitcoinCash)
                .validate_block_size(&share)
                .is_ok()
        );
        assert!(validator().validate_block_size(&share).is_err());
    }

    #[test]
    fn bitcoin_cash_rejects_a_coinbase_past_bchs_transaction_limit() {
        let mut share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .build();
        share.bitcoin_coinbase.output[0].script_pubkey =
            ScriptBuf::from_bytes(vec![0u8; BCH_MAX_TX_SIZE]);

        let error = validator()
            .for_chain(Chain::BitcoinCash)
            .validate_block_size(&share)
            .unwrap_err();
        assert!(error.to_string().contains("transaction limit"), "{error}");
    }

    /// The share's own transactions keep their 200 KiB on Bitcoin Cash.
    #[test]
    fn bitcoin_cash_rejects_share_transactions_past_their_limit() {
        let large_tx = build_large_transaction(BLOCK_TXS_SIZE_LIMIT as usize);
        let share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .add_transaction(large_tx)
            .build();

        let error = validator()
            .for_chain(Chain::BitcoinCash)
            .validate_block_size(&share)
            .unwrap_err();
        assert!(
            error.to_string().contains("Share transactions size"),
            "{error}"
        );
    }

    #[test]
    fn the_bitcoin_cash_share_body_holds_a_full_coinbase_and_the_share_transactions() {
        assert_eq!(BCH_SHARE_BODY_SIZE_LIMIT, 1_000_000 + 204_800);
    }

    #[test]
    fn test_validate_block_size_succeeds_at_exactly_limit() {
        let share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .build();
        let base_size: usize = share
            .transactions
            .iter()
            .map(|tx| tx.total_size())
            .sum::<usize>()
            + share.bitcoin_coinbase.total_size();
        let remaining = BLOCK_TXS_SIZE_LIMIT as usize - base_size;

        // Use a two-pass approach: build a candidate transaction, measure its
        // total size, then adjust the script size to hit the exact target.
        let candidate_tx = build_large_transaction(remaining);
        let overshoot = candidate_tx.total_size() - remaining;
        let fill_size = remaining - overshoot;

        let fill_tx = build_large_transaction(fill_size);
        let share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .add_transaction(fill_tx)
            .build();

        let total_size: usize = share
            .transactions
            .iter()
            .map(|tx| tx.total_size())
            .sum::<usize>()
            + share.bitcoin_coinbase.total_size();
        assert_eq!(total_size, BLOCK_TXS_SIZE_LIMIT as usize);

        let result = validator().validate_block_size(&share);
        assert!(result.is_ok());
    }

    #[test]
    fn test_validate_body_matches_header_succeeds_for_valid_share() {
        let share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .build();

        let result = validator().validate_body_matches_header(&share);
        assert!(result.is_ok());
    }

    #[test]
    fn test_validate_body_matches_header_succeeds_with_share_transactions() {
        let share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .add_transaction(build_large_transaction(100))
            .build();

        let result = validator().validate_body_matches_header(&share);
        assert!(result.is_ok(), "unexpected error: {:?}", result.err());
    }

    #[test]
    fn test_validate_body_matches_header_fails_when_transaction_removed() {
        let mut share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .add_transaction(build_large_transaction(100))
            .build();

        // Remove the last transaction so the witness root diverges from the header's
        share.transactions.pop();

        let error = validator()
            .validate_body_matches_header(&share)
            .unwrap_err();
        assert!(error.to_string().contains("witness root"));
    }

    /// A Bitcoin Cash share carrying a non-coinbase transaction with witness
    /// data is rejected on arrival even when the header's witness root commits
    /// to it, so `txid == wtxid` holds for every stored BCH transaction.
    #[test]
    fn test_validate_body_matches_header_bch_rejects_share_transaction_witness() {
        let mut witnessed_transaction = deserialize_hex::<Transaction>(BCH_TRANSFER_SCHNORR_ALL)
            .expect("valid BCH transaction fixture");
        witnessed_transaction.input[0].witness.push([0x01u8]);
        let share = TestShareBlockBuilder::new()
            .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
            .add_transaction(witnessed_transaction)
            .build();

        let bch_error = validator()
            .for_chain(Chain::BitcoinCash)
            .validate_body_matches_header(&share)
            .unwrap_err();
        assert_eq!(bch_error.kind(), FailureKind::Consensus);
        assert!(
            bch_error.to_string().contains("carries witness data"),
            "unexpected error: {bch_error}"
        );

        let btc_share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .add_transaction(share.transactions[1].0.clone())
            .build();
        assert!(validator().validate_body_matches_header(&btc_share).is_ok());
    }

    /// A transaction's witness is bound by the header: a copy of the block
    /// with an altered witness, the same txids, does not match.
    #[test]
    fn test_validate_body_matches_header_fails_when_witness_altered() {
        let mut share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .add_transaction(test_coinbase_transaction(1))
            .build();
        let txid_before = share.transactions[1].compute_txid();

        share.transactions[1].0.input[0].witness.push([0x42u8; 4]);

        assert_eq!(share.transactions[1].compute_txid(), txid_before);
        let error = validator()
            .validate_body_matches_header(&share)
            .unwrap_err();
        assert!(error.to_string().contains("witness root"));
    }

    /// The bitcoin coinbase is not in the block hash, so a copy of the block
    /// could carry another one -- here a different scriptSig. Its txid is
    /// then not the one the header's proof gives, and the copy is rejected.
    #[test]
    fn test_validate_body_matches_header_fails_when_bitcoin_coinbase_differs() {
        let mut share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .build();
        let script_sig = share.bitcoin_coinbase.input[0].script_sig.to_bytes();
        let mut altered = script_sig.clone();
        let last = altered.len() - 1;
        altered[last] ^= 0x01;
        share.bitcoin_coinbase.input[0].script_sig = ScriptBuf::from_bytes(altered);

        let error = validator()
            .validate_body_matches_header(&share)
            .unwrap_err();
        assert_eq!(error.kind(), FailureKind::Consensus);
        assert!(
            error.to_string().contains("Bitcoin coinbase txid"),
            "unexpected error: {error}"
        );
    }

    /// A txid leaves out the witness, so the txid check alone would accept a
    /// copy of the block whose bitcoin coinbase gained a witness. Payout
    /// validation compares the whole coinbase and would then mark the real
    /// block's hash Invalid; the copy has to be rejected before it is stored.
    #[test]
    fn test_validate_body_matches_header_fails_when_bitcoin_coinbase_has_witness() {
        let mut share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .build();
        let txid_before = share.bitcoin_coinbase.compute_txid();

        share.bitcoin_coinbase.input[0].witness.push([0u8; 32]);

        assert_eq!(share.bitcoin_coinbase.compute_txid(), txid_before);
        let error = validator()
            .validate_body_matches_header(&share)
            .unwrap_err();
        assert_eq!(error.kind(), FailureKind::Consensus);
        assert!(
            error.to_string().contains("witness"),
            "unexpected error: {error}"
        );
    }

    /// A merkle tree pairs the last node of an odd level with itself, so
    /// repeating the last transaction leaves the witness root unchanged
    /// (CVE-2012-2459). Such a copy must be rejected at the gate: stored, it
    /// would fail transaction validation and mark the real block Invalid.
    #[test]
    fn test_validate_body_matches_header_fails_when_last_transaction_repeated() {
        let mut share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .add_transaction(test_coinbase_transaction(1))
            .add_transaction(test_coinbase_transaction(2))
            .build();
        let root_before = compute_witness_root(&share.transactions[1..]);

        let last = share.transactions.last().unwrap().clone();
        share.transactions.push(last);

        assert_eq!(compute_witness_root(&share.transactions[1..]), root_before);
        let error = validator()
            .validate_body_matches_header(&share)
            .unwrap_err();
        assert_eq!(error.kind(), FailureKind::Consensus);
        assert!(
            error.to_string().contains("more than once"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn test_validate_body_matches_header_fails_without_transactions() {
        let mut share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .build();
        share.transactions.clear();

        let error = validator()
            .validate_body_matches_header(&share)
            .unwrap_err();
        assert!(error.to_string().contains("no transactions"));
    }

    #[test]
    fn test_validate_transaction_count_succeeds_for_small_block() {
        let share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .build();

        let result = validator().validate_transaction_count(&share);
        assert!(result.is_ok());
    }

    #[test]
    fn test_validate_transaction_count_succeeds_at_exactly_limit() {
        let mut builder = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202");

        // Builder already includes 1 coinbase tx, so add TXS_COUNT_LIMIT - 1 more
        for _ in 0..(TXS_COUNT_LIMIT - 1) {
            builder = builder.add_transaction(build_large_transaction(10));
        }
        let share = builder.build();

        assert_eq!(share.transactions.len() as u32, TXS_COUNT_LIMIT);
        let result = validator().validate_transaction_count(&share);
        assert!(result.is_ok());
    }

    #[test]
    fn test_validate_transaction_count_fails_when_exceeding_limit() {
        let mut builder = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202");

        // Builder already includes 1 coinbase tx, so add TXS_COUNT_LIMIT more to exceed
        for _ in 0..TXS_COUNT_LIMIT {
            builder = builder.add_transaction(build_large_transaction(10));
        }
        let share = builder.build();

        assert!(share.transactions.len() as u32 > TXS_COUNT_LIMIT);
        let error = validator().validate_transaction_count(&share).unwrap_err();
        assert!(error.to_string().contains("exceeds limit of"));
    }

    #[test]
    fn test_validate_transactions_succeeds_for_valid_block() {
        let share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .build();

        let result = validator().validate_transactions(&share);
        assert!(result.is_ok());
    }

    #[test]
    fn test_validate_transactions_fails_for_empty_outputs() {
        let empty_output_tx = bitcoin::Transaction {
            version: bitcoin::transaction::Version::ONE,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![bitcoin::TxIn::default()],
            output: Vec::new(),
        };

        let mut share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .build();
        share.transactions.push(ShareTransaction(empty_output_tx));

        let error = validator().validate_transactions(&share).unwrap_err();
        assert!(error.to_string().contains("has no outputs"));
    }

    #[test]
    fn test_validate_transactions_fails_for_empty_inputs_non_coinbase() {
        let no_input_tx = bitcoin::Transaction {
            version: bitcoin::transaction::Version::ONE,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: Vec::new(),
            output: vec![TxOut {
                value: bitcoin::Amount::from_sat(1000),
                script_pubkey: ScriptBuf::new(),
            }],
        };

        let mut share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .build();
        share.transactions.push(ShareTransaction(no_input_tx));

        let error = validator().validate_transactions(&share).unwrap_err();
        assert!(error.to_string().contains("has no inputs"));
    }

    #[test]
    fn test_validate_transactions_fails_for_duplicate_inputs() {
        let outpoint = bitcoin::OutPoint {
            txid: bitcoin::Txid::all_zeros(),
            vout: 0,
        };
        let duplicate_input_tx = bitcoin::Transaction {
            version: bitcoin::transaction::Version::ONE,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![
                bitcoin::TxIn {
                    previous_output: outpoint,
                    ..Default::default()
                },
                bitcoin::TxIn {
                    previous_output: outpoint,
                    ..Default::default()
                },
            ],
            output: vec![TxOut {
                value: bitcoin::Amount::from_sat(1000),
                script_pubkey: ScriptBuf::new(),
            }],
        };

        let mut share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .build();
        share
            .transactions
            .push(ShareTransaction(duplicate_input_tx));

        let error = validator().validate_transactions(&share).unwrap_err();
        assert!(error.to_string().contains("has duplicate input"));
    }

    #[test]
    fn test_validate_transactions_fails_for_output_exceeding_max_money() {
        let over_max_tx = bitcoin::Transaction {
            version: bitcoin::transaction::Version::ONE,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![bitcoin::TxIn::default()],
            output: vec![TxOut {
                value: bitcoin::Amount::MAX_MONEY + bitcoin::Amount::from_sat(1),
                script_pubkey: ScriptBuf::new(),
            }],
        };

        let mut share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .build();
        share.transactions.push(ShareTransaction(over_max_tx));

        let error = validator().validate_transactions(&share).unwrap_err();
        assert!(error.to_string().contains("output value"));
        assert!(error.to_string().contains("exceeds maximum"));
    }

    #[test]
    fn test_validate_transactions_fails_for_total_output_overflow() {
        let near_max = bitcoin::Amount::MAX_MONEY;
        let overflow_tx = bitcoin::Transaction {
            version: bitcoin::transaction::Version::ONE,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![bitcoin::TxIn::default()],
            output: vec![
                TxOut {
                    value: near_max,
                    script_pubkey: ScriptBuf::new(),
                },
                TxOut {
                    value: bitcoin::Amount::from_sat(1),
                    script_pubkey: ScriptBuf::new(),
                },
            ],
        };

        let mut share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .build();
        share.transactions.push(ShareTransaction(overflow_tx));

        let error = validator().validate_transactions(&share).unwrap_err();
        assert!(
            error.to_string().contains("exceeds maximum") || error.to_string().contains("overflow")
        );
    }

    #[test]
    fn test_validate_transactions_fails_for_duplicate_transactions() {
        let duplicate_tx = bitcoin::Transaction {
            version: bitcoin::transaction::Version::ONE,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![bitcoin::TxIn::default()],
            output: vec![TxOut {
                value: bitcoin::Amount::from_sat(1000),
                script_pubkey: ScriptBuf::new(),
            }],
        };

        let mut share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .build();
        share
            .transactions
            .push(ShareTransaction(duplicate_tx.clone()));
        share.transactions.push(ShareTransaction(duplicate_tx));

        let error = validator().validate_transactions(&share).unwrap_err();
        assert!(error.to_string().contains("Duplicate transaction"));
    }

    #[test]
    fn test_validate_scripts_succeeds_for_coinbase_only() {
        let chain_store_handle = ChainStoreHandle::default();

        let share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .build();

        let result = validator().validate_scripts_values_and_sigops(&share, &chain_store_handle);
        assert!(
            result.is_ok(),
            "Coinbase-only block should pass script validation"
        );
    }

    /// Build a spending transaction that uses OP_TRUE as redeem script via P2SH.
    ///
    /// The scriptPubKey is P2SH `hash160 OP_TRUE equal`, and the scriptSig pushes
    /// the OP_TRUE redeem script. This creates a valid spend without needing
    /// real signatures.
    fn build_p2sh_op_true_spent_output_and_spending_tx() -> (bitcoin::TxOut, bitcoin::Transaction) {
        // Redeem script: OP_TRUE (0x51)
        let redeem_script = bitcoin::Script::builder()
            .push_opcode(bitcoin::opcodes::all::OP_PUSHNUM_1)
            .into_script();

        // P2SH scriptPubKey: OP_HASH160 <hash(redeem_script)> OP_EQUAL
        let script_pubkey = redeem_script.to_p2sh();

        let spent_output = bitcoin::TxOut {
            value: bitcoin::Amount::from_sat(50_000),
            script_pubkey,
        };

        // scriptSig pushes the redeem script.
        // Build the push manually: <length> <redeem_script_bytes>
        let mut script_sig_bytes = Vec::with_capacity(1 + redeem_script.len());
        script_sig_bytes.push(redeem_script.len() as u8);
        script_sig_bytes.extend_from_slice(redeem_script.as_bytes());
        let script_sig = ScriptBuf::from(script_sig_bytes);

        let spending_tx = bitcoin::Transaction {
            version: bitcoin::transaction::Version::ONE,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![bitcoin::TxIn {
                previous_output: bitcoin::OutPoint {
                    txid: bitcoin::Txid::all_zeros(),
                    vout: 0,
                },
                script_sig,
                sequence: bitcoin::Sequence::MAX,
                witness: bitcoin::Witness::new(),
            }],
            output: vec![bitcoin::TxOut {
                value: bitcoin::Amount::from_sat(49_000),
                script_pubkey: ScriptBuf::new(),
            }],
        };

        (spent_output, spending_tx)
    }

    #[test]
    fn test_validate_scripts_succeeds_for_valid_p2sh_script() {
        let mut chain_store_handle = ChainStoreHandle::default();

        let (spent_output, spending_tx) = build_p2sh_op_true_spent_output_and_spending_tx();

        let spent_output_clone = spent_output.clone();
        chain_store_handle
            .expect_get_all_prevouts()
            .returning(move |_tx| Ok(vec![(0, spent_output_clone.clone())]));

        let share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .add_transaction(spending_tx)
            .build();

        let result = validator().validate_scripts_values_and_sigops(&share, &chain_store_handle);
        assert!(
            result.is_ok(),
            "Valid P2SH OP_TRUE spend should pass: {:?}",
            result.err()
        );
    }

    #[test]
    fn test_validate_scripts_fails_for_invalid_script() {
        let mut chain_store_handle = ChainStoreHandle::default();

        // Build a spent output with P2SH wrapping OP_TRUE
        let redeem_script = bitcoin::Script::builder()
            .push_opcode(bitcoin::opcodes::all::OP_PUSHNUM_1)
            .into_script();
        let script_pubkey = redeem_script.to_p2sh();

        let spent_output = bitcoin::TxOut {
            value: bitcoin::Amount::from_sat(50_000),
            script_pubkey,
        };

        // Spending tx with EMPTY scriptSig -- does not push the redeem script
        let invalid_spending_tx = bitcoin::Transaction {
            version: bitcoin::transaction::Version::ONE,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![bitcoin::TxIn {
                previous_output: bitcoin::OutPoint {
                    txid: bitcoin::Txid::all_zeros(),
                    vout: 0,
                },
                script_sig: ScriptBuf::new(),
                sequence: bitcoin::Sequence::MAX,
                witness: bitcoin::Witness::new(),
            }],
            output: vec![bitcoin::TxOut {
                value: bitcoin::Amount::from_sat(49_000),
                script_pubkey: ScriptBuf::new(),
            }],
        };

        let spent_output_clone = spent_output.clone();
        chain_store_handle
            .expect_get_all_prevouts()
            .returning(move |_tx| Ok(vec![(0, spent_output_clone.clone())]));

        let share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .add_transaction(invalid_spending_tx)
            .build();

        let error = validator()
            .validate_scripts_values_and_sigops(&share, &chain_store_handle)
            .unwrap_err();
        assert!(
            error.to_string().contains("Script verification failed"),
            "Expected script verification failure, got: {error}"
        );
    }

    #[test]
    fn test_validate_scripts_fails_for_missing_utxo() {
        let mut chain_store_handle = ChainStoreHandle::default();

        let spending_tx = bitcoin::Transaction {
            version: bitcoin::transaction::Version::ONE,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![bitcoin::TxIn {
                previous_output: bitcoin::OutPoint {
                    txid: bitcoin::Txid::all_zeros(),
                    vout: 0,
                },
                script_sig: ScriptBuf::new(),
                sequence: bitcoin::Sequence::MAX,
                witness: bitcoin::Witness::new(),
            }],
            output: vec![bitcoin::TxOut {
                value: bitcoin::Amount::from_sat(49_000),
                script_pubkey: ScriptBuf::new(),
            }],
        };

        chain_store_handle
            .expect_get_all_prevouts()
            .returning(|_tx| Err(StoreError::NotFound("Output not found".to_string())));

        let share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .add_transaction(spending_tx)
            .build();

        let error = validator()
            .validate_scripts_values_and_sigops(&share, &chain_store_handle)
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Failed to look up spent outputs"),
            "Expected UTXO lookup failure, got: {error}"
        );
        assert_eq!(
            error.kind(),
            FailureKind::Consensus,
            "A prevout absent from the Outputs CF is a fact about the block"
        );
    }

    /// A RocksDB read failure says nothing about the block, so it must not
    /// mark it Invalid. Consensus here would let one transient disk fault
    /// permanently fork this node off a valid chain.
    #[test]
    fn test_validate_scripts_store_read_failure_is_store_access() {
        let mut chain_store_handle = ChainStoreHandle::default();

        let spending_tx = bitcoin::Transaction {
            version: bitcoin::transaction::Version::ONE,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![bitcoin::TxIn {
                previous_output: bitcoin::OutPoint {
                    txid: bitcoin::Txid::all_zeros(),
                    vout: 0,
                },
                script_sig: ScriptBuf::new(),
                sequence: bitcoin::Sequence::MAX,
                witness: bitcoin::Witness::new(),
            }],
            output: vec![bitcoin::TxOut {
                value: bitcoin::Amount::from_sat(49_000),
                script_pubkey: ScriptBuf::new(),
            }],
        };

        chain_store_handle
            .expect_get_all_prevouts()
            .returning(|_tx| {
                Err(StoreError::Database(
                    "IO error: No space left on device".to_string(),
                ))
            });

        let share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .add_transaction(spending_tx)
            .build();

        let error = validator()
            .validate_scripts_values_and_sigops(&share, &chain_store_handle)
            .unwrap_err();
        assert_eq!(
            error.kind(),
            FailureKind::StoreAccess,
            "A RocksDB failure must never mark the block Invalid, got: {error}"
        );
    }

    #[test]
    fn test_validate_prevouts_succeeds_for_coinbase_only() {
        // No non-coinbase inputs means no outpoints to check, so the store is
        // never read. Every expectation is left unset: any call would panic.
        let chain_store_handle = ChainStoreHandle::default();
        let share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .build();
        let result = validator().validate_prevouts(&share, &chain_store_handle);
        assert!(result.is_ok());
    }

    #[test]
    fn test_validate_prevouts_missing_output_is_a_consensus_failure() {
        let mut chain_store_handle = ChainStoreHandle::default();
        let (_spent_output, spending_tx) = build_p2sh_op_true_spent_output_and_spending_tx();
        let missing = spending_tx.input[0].previous_output;

        chain_store_handle
            .expect_get_block_metadata()
            .returning(|_| Ok(metadata_at_height(99)));
        chain_store_handle.expect_check_prevouts().returning(
            move |_outpoints, _spending_height, _min_coinbase_root_height, _coinbase_maturity| {
                Ok(PrevoutCheck::Rejected(PrevoutRejection::MissingOutput(
                    missing,
                )))
            },
        );

        let share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .add_transaction(spending_tx)
            .build();

        let error = validator()
            .validate_prevouts(&share, &chain_store_handle)
            .unwrap_err();
        // A peer block spending an output this node does not have is invalid,
        // not a local fault: StoreAccess here would stop the node.
        assert_eq!(error.kind(), FailureKind::Consensus);
        assert!(
            error.to_string().contains("Output not found"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn test_validate_prevouts_expired_coinbase_root_is_a_consensus_failure() {
        let mut chain_store_handle = ChainStoreHandle::default();
        let (_spent_output, spending_tx) = build_p2sh_op_true_spent_output_and_spending_tx();
        let outpoint = spending_tx.input[0].previous_output;

        chain_store_handle
            .expect_get_block_metadata()
            .returning(|_| Ok(metadata_at_height(99)));
        chain_store_handle.expect_check_prevouts().returning(
            move |_outpoints, _spending_height, _min_coinbase_root_height, _coinbase_maturity| {
                Ok(PrevoutCheck::Rejected(
                    PrevoutRejection::CoinbaseRootTooOld {
                        outpoint,
                        coinbase_root_height: 1,
                        minimum_height: 50,
                    },
                ))
            },
        );

        let share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .add_transaction(spending_tx)
            .build();

        let error = validator()
            .validate_prevouts(&share, &chain_store_handle)
            .unwrap_err();
        assert_eq!(error.kind(), FailureKind::Consensus);
        assert!(
            error.to_string().contains("coinbase_root_height"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn test_validate_prevouts_store_read_failure_is_store_access() {
        let mut chain_store_handle = ChainStoreHandle::default();
        let (_spent_output, spending_tx) = build_p2sh_op_true_spent_output_and_spending_tx();

        chain_store_handle
            .expect_get_block_metadata()
            .returning(|_| Ok(metadata_at_height(99)));
        chain_store_handle.expect_check_prevouts().returning(
            |_outpoints, _spending_height, _min_coinbase_root_height, _coinbase_maturity| {
                Err(StoreError::Database("rocksdb read failed".to_string()))
            },
        );

        let share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .add_transaction(spending_tx)
            .build();

        let error = validator()
            .validate_prevouts(&share, &chain_store_handle)
            .unwrap_err();
        assert_eq!(error.kind(), FailureKind::StoreAccess);
    }

    #[test]
    fn test_validate_prevouts_exist_succeeds_when_confirmed_present_and_unspent() {
        let mut chain_store_handle = ChainStoreHandle::default();
        let (_spent_output, spending_tx) = build_p2sh_op_true_spent_output_and_spending_tx();

        chain_store_handle
            .expect_get_block_metadata()
            .returning(|_| Ok(metadata_at_height(99)));
        chain_store_handle.expect_check_prevouts().returning(
            |_outpoints, _spending_height, _min_coinbase_root_height, _coinbase_maturity| {
                Ok(PrevoutCheck::Accepted)
            },
        );

        let share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .add_transaction(spending_tx)
            .build();

        let result = validator().validate_prevouts(&share, &chain_store_handle);
        assert!(result.is_ok(), "expected Ok, got {:?}", result.err());
    }

    #[test]
    fn test_validate_prevouts_exist_fails_when_prevout_missing() {
        let mut chain_store_handle = ChainStoreHandle::default();
        let (_spent_output, spending_tx) = build_p2sh_op_true_spent_output_and_spending_tx();

        chain_store_handle
            .expect_get_block_metadata()
            .returning(|_| Ok(metadata_at_height(99)));
        chain_store_handle.expect_check_prevouts().returning(
            |_outpoints, _spending_height, _min_coinbase_root_height, _coinbase_maturity| {
                Err(StoreError::NotFound("Output not found".to_string()))
            },
        );

        let share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .add_transaction(spending_tx)
            .build();

        let error = validator()
            .validate_prevouts(&share, &chain_store_handle)
            .unwrap_err();
        assert!(
            error.to_string().contains("Prevout check failed"),
            "got: {error}"
        );
    }

    #[test]
    fn test_validate_prevouts_exist_skips_in_block_source_tx() {
        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_get_block_metadata()
            .returning(|_| Ok(metadata_at_height(99)));

        let producing_tx = bitcoin::Transaction {
            version: bitcoin::transaction::Version::ONE,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![bitcoin::TxIn {
                previous_output: bitcoin::OutPoint {
                    txid: bitcoin::Txid::all_zeros(),
                    vout: 0,
                },
                script_sig: ScriptBuf::new(),
                sequence: bitcoin::Sequence::MAX,
                witness: bitcoin::Witness::new(),
            }],
            output: vec![bitcoin::TxOut {
                value: bitcoin::Amount::from_sat(50_000),
                script_pubkey: ScriptBuf::new(),
            }],
        };
        let producing_txid = producing_tx.compute_txid();

        let in_block_spender = bitcoin::Transaction {
            version: bitcoin::transaction::Version::ONE,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![bitcoin::TxIn {
                previous_output: bitcoin::OutPoint {
                    txid: producing_txid,
                    vout: 0,
                },
                script_sig: ScriptBuf::new(),
                sequence: bitcoin::Sequence::MAX,
                witness: bitcoin::Witness::new(),
            }],
            output: vec![bitcoin::TxOut {
                value: bitcoin::Amount::from_sat(49_000),
                script_pubkey: ScriptBuf::new(),
            }],
        };

        // The confirmation check sees only the producing tx's external
        // prevout (Txid::all_zeros) — the in-block source txid is
        // exempt. The existence and spent checks see *both* outpoints
        // because in-block prevouts must still be checked against the
        // Outputs CF (and harmlessly probed in SpendsIndex).
        let producing_txid_for_check = producing_txid;
        chain_store_handle
            .expect_check_prevouts()
            .withf(
                move |outpoints,
                      _spending_height,
                      _min_coinbase_root_height,
                      _coinbase_maturity| {
                    outpoints.len() == 2
                        && outpoints
                            .iter()
                            .any(|outpoint| outpoint.txid == bitcoin::Txid::all_zeros())
                        && outpoints
                            .iter()
                            .any(|outpoint| outpoint.txid == producing_txid_for_check)
                },
            )
            .returning(
                |_outpoints, _spending_height, _min_coinbase_root_height, _coinbase_maturity| {
                    Ok(PrevoutCheck::Accepted)
                },
            );

        let share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .add_transaction(producing_tx)
            .add_transaction(in_block_spender)
            .build();

        let result = validator().validate_prevouts(&share, &chain_store_handle);
        assert!(result.is_ok(), "expected Ok, got {:?}", result.err());
    }

    #[test]
    fn test_validate_prevouts_fails_when_in_block_spend_references_missing_vout() {
        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_get_block_metadata()
            .returning(|_| Ok(metadata_at_height(99)));

        let producing_tx = bitcoin::Transaction {
            version: bitcoin::transaction::Version::ONE,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![bitcoin::TxIn {
                previous_output: bitcoin::OutPoint {
                    txid: bitcoin::Txid::all_zeros(),
                    vout: 0,
                },
                script_sig: ScriptBuf::new(),
                sequence: bitcoin::Sequence::MAX,
                witness: bitcoin::Witness::new(),
            }],
            // producer has only one output (vout 0).
            output: vec![bitcoin::TxOut {
                value: bitcoin::Amount::from_sat(50_000),
                script_pubkey: ScriptBuf::new(),
            }],
        };
        let producing_txid = producing_tx.compute_txid();

        // spender references vout 5 — does not exist.
        let in_block_spender = bitcoin::Transaction {
            version: bitcoin::transaction::Version::ONE,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![bitcoin::TxIn {
                previous_output: bitcoin::OutPoint {
                    txid: producing_txid,
                    vout: 5,
                },
                script_sig: ScriptBuf::new(),
                sequence: bitcoin::Sequence::MAX,
                witness: bitcoin::Witness::new(),
            }],
            output: vec![bitcoin::TxOut {
                value: bitcoin::Amount::from_sat(49_000),
                script_pubkey: ScriptBuf::new(),
            }],
        };

        // Confirmation check passes for the external prevout.
        // Existence check fails because the in-block spender references
        // a non-existent vout.
        chain_store_handle.expect_check_prevouts().returning(
            |_outpoints, _spending_height, _min_coinbase_root_height, _coinbase_maturity| {
                Err(StoreError::NotFound("Output not found".to_string()))
            },
        );

        let share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .add_transaction(producing_tx)
            .add_transaction(in_block_spender)
            .build();

        let error = validator()
            .validate_prevouts(&share, &chain_store_handle)
            .unwrap_err();
        assert!(
            error.to_string().contains("Prevout check failed"),
            "got: {error}"
        );
    }

    #[test]
    fn test_validate_prevouts_fails_when_two_inputs_spend_same_prevout() {
        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_get_block_metadata()
            .returning(|_| Ok(metadata_at_height(99)));

        let shared_prevout = bitcoin::OutPoint {
            txid: bitcoin::Txid::all_zeros(),
            vout: 0,
        };

        let spender_a = bitcoin::Transaction {
            version: bitcoin::transaction::Version::ONE,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![bitcoin::TxIn {
                previous_output: shared_prevout,
                script_sig: ScriptBuf::new(),
                sequence: bitcoin::Sequence::MAX,
                witness: bitcoin::Witness::new(),
            }],
            output: vec![bitcoin::TxOut {
                value: bitcoin::Amount::from_sat(10_000),
                script_pubkey: ScriptBuf::new(),
            }],
        };
        let spender_b = bitcoin::Transaction {
            version: bitcoin::transaction::Version::ONE,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![bitcoin::TxIn {
                previous_output: shared_prevout,
                script_sig: ScriptBuf::new(),
                sequence: bitcoin::Sequence::MAX,
                witness: bitcoin::Witness::new(),
            }],
            output: vec![bitcoin::TxOut {
                value: bitcoin::Amount::from_sat(20_000),
                script_pubkey: ScriptBuf::new(),
            }],
        };

        // No store mocks set: the duplicate-prevout check rejects the
        // share before any chain_store_handle method is called.
        let share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .add_transaction(spender_a)
            .add_transaction(spender_b)
            .build();

        let error = validator()
            .validate_prevouts(&share, &chain_store_handle)
            .unwrap_err();
        assert!(
            error.to_string().contains("Duplicate prevout"),
            "got: {error}"
        );
    }

    #[test]
    fn test_validate_prevouts_rejects_immature_coinbase_spend() {
        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_get_block_metadata()
            .returning(|_| Ok(metadata_at_height(99)));

        let coinbase_outpoint = bitcoin::OutPoint::new(bitcoin::Txid::all_zeros(), 0);
        chain_store_handle.expect_check_prevouts().returning(
            move |_outpoints, spending_height, _min_coinbase_root_height, coinbase_maturity| {
                Ok(PrevoutCheck::Rejected(PrevoutRejection::ImmatureCoinbase {
                    outpoint: coinbase_outpoint,
                    coinbase_root_height: 1,
                    spending_height,
                    required_depth: coinbase_maturity,
                }))
            },
        );

        let spending_tx = bitcoin::Transaction {
            version: bitcoin::transaction::Version::ONE,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![bitcoin::TxIn {
                previous_output: bitcoin::OutPoint::new(bitcoin::Txid::all_zeros(), 0),
                script_sig: ScriptBuf::new(),
                sequence: bitcoin::Sequence::MAX,
                witness: bitcoin::Witness::new(),
            }],
            output: vec![bitcoin::TxOut {
                value: bitcoin::Amount::from_sat(10_000),
                script_pubkey: ScriptBuf::new(),
            }],
        };

        let share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .add_transaction(spending_tx)
            .build();

        let error = validator()
            .validate_prevouts(&share, &chain_store_handle)
            .unwrap_err();
        assert_eq!(error.kind(), FailureKind::Consensus);
        assert!(error.to_string().contains("is not mature"), "got: {error}");
    }

    #[test]
    fn test_validate_prevouts_accepts_mature_coinbase_spend() {
        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_get_block_metadata()
            .returning(|_| Ok(metadata_at_height(99)));

        chain_store_handle.expect_check_prevouts().returning(
            |_outpoints, _spending_height, _min_coinbase_root_height, _coinbase_maturity| {
                Ok(PrevoutCheck::Accepted)
            },
        );

        let spending_tx = bitcoin::Transaction {
            version: bitcoin::transaction::Version::ONE,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![bitcoin::TxIn {
                previous_output: bitcoin::OutPoint::new(bitcoin::Txid::all_zeros(), 0),
                script_sig: ScriptBuf::new(),
                sequence: bitcoin::Sequence::MAX,
                witness: bitcoin::Witness::new(),
            }],
            output: vec![bitcoin::TxOut {
                value: bitcoin::Amount::from_sat(10_000),
                script_pubkey: ScriptBuf::new(),
            }],
        };

        let share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .add_transaction(spending_tx)
            .build();

        let result = validator().validate_prevouts(&share, &chain_store_handle);
        assert!(result.is_ok());
    }

    #[test]
    fn test_validate_prevouts_uses_block_own_height_for_maturity() {
        // The maturity reference must be the spending block's OWN height
        // (parent height + 1), not the confirmed tip, so the check is
        // deterministic across nodes and stable across reorgs. The `withf`
        // guard makes the mock match only that exact spending height; any
        // other value would leave the call unmatched and panic.
        let parent_height = 50u32;
        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_get_block_metadata()
            .returning(move |_| Ok(metadata_at_height(parent_height)));
        chain_store_handle
            .expect_check_prevouts()
            .withf(
                move |_outpoints, spending_height, _min_root, coinbase_maturity| {
                    *spending_height == parent_height + 1 && *coinbase_maturity == COINBASE_MATURITY
                },
            )
            .returning(
                |_outpoints, _spending_height, _min_coinbase_root_height, _coinbase_maturity| {
                    Ok(PrevoutCheck::Accepted)
                },
            );

        let spending_tx = bitcoin::Transaction {
            version: bitcoin::transaction::Version::ONE,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![bitcoin::TxIn {
                previous_output: bitcoin::OutPoint::new(bitcoin::Txid::all_zeros(), 0),
                script_sig: ScriptBuf::new(),
                sequence: bitcoin::Sequence::MAX,
                witness: bitcoin::Witness::new(),
            }],
            output: vec![bitcoin::TxOut {
                value: bitcoin::Amount::from_sat(10_000),
                script_pubkey: ScriptBuf::new(),
            }],
        };

        let share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .add_transaction(spending_tx)
            .build();

        let result = validator().validate_prevouts(&share, &chain_store_handle);
        assert!(result.is_ok(), "got: {result:?}");
    }

    #[test]
    fn test_validate_prevouts_uses_bitcoin_cash_maturity() {
        // A Bitcoin Cash validator checks share coinbase spends against
        // `BCH_COINBASE_MATURITY` (100 shares, as Satoshi's 100 blocks), the
        // same depth its PPLNS window waits before paying a share. The `withf`
        // guard makes the mock match only that maturity.
        let parent_height = 50u32;
        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_get_block_metadata()
            .returning(move |_| Ok(metadata_at_height(parent_height)));
        chain_store_handle
            .expect_check_prevouts()
            .withf(
                |_outpoints, _spending_height, _min_root, coinbase_maturity| {
                    *coinbase_maturity == BCH_COINBASE_MATURITY
                },
            )
            .returning(
                |_outpoints, _spending_height, _min_coinbase_root_height, _coinbase_maturity| {
                    Ok(PrevoutCheck::Accepted)
                },
            );

        let spending_tx = bitcoin::Transaction {
            version: bitcoin::transaction::Version::ONE,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![bitcoin::TxIn {
                previous_output: bitcoin::OutPoint::new(bitcoin::Txid::all_zeros(), 0),
                script_sig: ScriptBuf::new(),
                sequence: bitcoin::Sequence::MAX,
                witness: bitcoin::Witness::new(),
            }],
            output: vec![bitcoin::TxOut {
                value: bitcoin::Amount::from_sat(10_000),
                script_pubkey: ScriptBuf::new(),
            }],
        };

        let share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .add_transaction(spending_tx)
            .build();

        let result = validator()
            .for_chain(Chain::BitcoinCash)
            .validate_prevouts(&share, &chain_store_handle);
        assert!(result.is_ok(), "got: {result:?}");
    }

    #[test]
    fn test_validate_prevouts_expires_coinbase_roots_below_payout_depth() {
        // An output stays spendable for a full PPLNS window after it matures,
        // so the oldest allowed coinbase root is the spending height less
        // `PAYOUT_DEPTH`. The `withf` guard makes the mock match only that
        // exact minimum; any other value leaves the call unmatched and panics.
        let parent_height = 200_000u32;
        let spending_height = parent_height + 1;
        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_get_block_metadata()
            .returning(move |_| Ok(metadata_at_height(parent_height)));
        chain_store_handle
            .expect_check_prevouts()
            .withf(
                move |_outpoints,
                      _spending_height,
                      min_coinbase_root_height,
                      _coinbase_maturity| {
                    *min_coinbase_root_height == spending_height - PAYOUT_DEPTH as u32
                },
            )
            .returning(
                |_outpoints, _spending_height, _min_coinbase_root_height, _coinbase_maturity| {
                    Ok(PrevoutCheck::Accepted)
                },
            );

        let spending_tx = bitcoin::Transaction {
            version: bitcoin::transaction::Version::ONE,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![bitcoin::TxIn {
                previous_output: bitcoin::OutPoint::new(bitcoin::Txid::all_zeros(), 0),
                script_sig: ScriptBuf::new(),
                sequence: bitcoin::Sequence::MAX,
                witness: bitcoin::Witness::new(),
            }],
            output: vec![bitcoin::TxOut {
                value: bitcoin::Amount::from_sat(10_000),
                script_pubkey: ScriptBuf::new(),
            }],
        };

        let share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .add_transaction(spending_tx)
            .build();

        let result = validator().validate_prevouts(&share, &chain_store_handle);
        assert!(result.is_ok(), "got: {result:?}");
    }

    /// On Bitcoin Cash an output expires `BCH_PAYOUT_DEPTH` (121,063) below
    /// the spending share and matures at 100, Bitcoin Cash's own depths
    /// rather than Bitcoin's 127,008 and 6,048.
    #[test]
    fn bitcoin_cash_outputs_expire_at_its_own_payout_depth() {
        let parent_height = 200_000u32;
        let spending_height = parent_height + 1;
        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_get_block_metadata()
            .returning(move |_| Ok(metadata_at_height(parent_height)));
        chain_store_handle
            .expect_check_prevouts()
            .withf(
                move |_outpoints, _spending_height, min_coinbase_root_height, coinbase_maturity| {
                    *min_coinbase_root_height == spending_height - BCH_PAYOUT_DEPTH as u32
                        && *coinbase_maturity == BCH_COINBASE_MATURITY
                },
            )
            .returning(|_, _, _, _| Ok(PrevoutCheck::Accepted));
        let spending_tx = bitcoin::Transaction {
            version: bitcoin::transaction::Version::TWO,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![bitcoin::TxIn {
                previous_output: bitcoin::OutPoint::new(bitcoin::Txid::all_zeros(), 0),
                script_sig: ScriptBuf::new(),
                sequence: bitcoin::Sequence::MAX,
                witness: bitcoin::Witness::new(),
            }],
            output: vec![bitcoin::TxOut {
                value: bitcoin::Amount::from_sat(10_000),
                script_pubkey: ScriptBuf::new(),
            }],
        };
        let share = TestShareBlockBuilder::new()
            .add_transaction(spending_tx)
            .build();

        let result = validator()
            .for_chain(Chain::BitcoinCash)
            .validate_prevouts(&share, &chain_store_handle);
        assert!(result.is_ok(), "got: {result:?}");
    }

    #[test]
    fn test_build_expected_outputs_empty_distribution_returns_error() {
        let header = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .build()
            .header;
        let empty_map = PplnsWeights::default();
        let result = DefaultShareValidator::build_expected_outputs(
            &header,
            &empty_map,
            5_000_000_000,
            PayoutSplit::EveryPayee,
        );
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("empty distribution"),
        );
    }

    #[test]
    fn test_build_expected_outputs_proportional_no_donation_or_fee() {
        let header = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .build()
            .header;

        let address_a = parse_address_from_string("bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq");
        let address_b = parse_address_from_string("bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4");

        let mut difficulty_map = HashMap::with_capacity(2);
        difficulty_map.insert(address_a.clone(), 600u128);
        difficulty_map.insert(address_b.clone(), 400u128);

        let total_amount = 1_000_000_000;
        let outputs = DefaultShareValidator::build_expected_outputs(
            &header,
            &PplnsWeights::without_levels(difficulty_map),
            total_amount,
            PayoutSplit::EveryPayee,
        )
        .unwrap()
        .outputs;

        assert_eq!(outputs.len(), 2);
        let total_distributed: Amount = outputs.iter().map(|output| output.amount).sum();
        assert_eq!(total_distributed, Amount::from_sat(total_amount));

        assert!(outputs.contains(&OutputPair {
            address: address_a,
            amount: Amount::from_sat(600_000_000)
        }));
        assert!(outputs.contains(&OutputPair {
            address: address_b,
            amount: Amount::from_sat(400_000_000)
        }));
    }

    #[test]
    fn test_build_expected_outputs_with_donation_and_fee() {
        let address_a = parse_address_from_string("bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq");
        let donation_address =
            parse_address_from_string("bc1q34aq5drpuwy3wgl9lhup9892qp6svr8ldzyy7c");
        let fee_address = parse_address_from_string("bc1qm34lsc65zpw79lxes69zkqmk6ee3ewf0j77s3h");

        let mut header = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .build()
            .header;

        header.donation_address = Some(donation_address.clone());
        header.donation = Some(500); // 5%
        header.fee_address = Some(fee_address.clone());
        header.fee = Some(200); // 2%

        let mut difficulty_map = HashMap::new();
        difficulty_map.insert(address_a.clone(), 1000u128);

        let total = 10_000_000_000;
        let outputs = DefaultShareValidator::build_expected_outputs(
            &header,
            &PplnsWeights::without_levels(difficulty_map),
            total,
            PayoutSplit::EveryPayee,
        )
        .unwrap()
        .outputs;

        // 3 outputs: donation, fee, miner
        assert_eq!(outputs.len(), 3);

        // Donation: 5% of 10 BTC = 0.5 BTC
        assert_eq!(outputs[0].address, donation_address);
        assert_eq!(outputs[0].amount, Amount::from_sat(500_000_000));

        // Fee: 2% of (10 - 0.5) = 2% of 9.5 BTC = 0.19 BTC
        assert_eq!(outputs[1].address, fee_address);
        assert_eq!(outputs[1].amount, Amount::from_sat(190_000_000));

        // Miner gets remainder: 10 - 0.5 - 0.19 = 9.31 BTC
        assert_eq!(outputs[2].address, address_a);
        assert_eq!(outputs[2].amount, Amount::from_sat(9_310_000_000));

        let total_distributed: Amount = outputs.iter().map(|output| output.amount).sum();
        assert_eq!(total_distributed, Amount::from_sat(total));
    }

    #[test]
    fn test_validate_bitcoin_payout_with_matching_distribution() {
        let address_a = parse_address_from_string("bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq");
        let address_b = parse_address_from_string("bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4");

        // Build share block first to get header fields for commitment
        let mut share_block = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .build();
        share_block.header.bitcoin_height = 840_000;

        let commitment_hash = ShareCommitment::from_share_block(&share_block).hash();

        // Build coinbase matching how the validator reconstructs it
        let coinbase_tx = build_bitcoin_coinbase_transaction(
            Version::TWO,
            &[
                OutputPair {
                    address: address_a.clone(),
                    amount: Amount::from_sat(187_500_000),
                },
                OutputPair {
                    address: address_b.clone(),
                    amount: Amount::from_sat(125_000_000),
                },
            ],
            share_block.header.bitcoin_height as i64,
            PushBytesBuf::from(&[0u8]),
            None,
            b"P2Poolv2",
            Some(commitment_hash),
            TEST_COINBASE_NSECS,
            Some(&[0u8; EXTRANONCE1_SIZE + EXTRANONCE2_SIZE]),
        )
        .unwrap();

        share_block.header.bitcoin_header.merkle_root = coinbase_tx.compute_txid().into();
        share_block.bitcoin_coinbase = coinbase_tx;

        // Mock PplnsWindow returning matching 60/40 distribution
        let mut mock_window = PplnsWindow::default();
        mock_window.expect_network().return_const(Network::Bitcoin);
        let addr_a_clone = address_a.clone();
        let addr_b_clone = address_b.clone();
        mock_window
            .expect_get_weights_from_start_hash()
            .returning(move |_, _, _| {
                let mut distribution = HashMap::with_capacity(2);
                distribution.insert(addr_a_clone.clone(), 600u128);
                distribution.insert(addr_b_clone.clone(), 400u128);
                Ok(PplnsWeights::without_levels(distribution))
            });
        let pplns_window = Arc::new(RwLock::new(mock_window));

        let validator = DefaultShareValidator::new(PoolDifficulty::default());
        let result = validator.validate_bitcoin_payout(
            &share_block,
            &ChainStoreHandle::default(),
            pplns_window,
        );
        assert!(
            result.is_ok(),
            "Expected valid payout, got: {}",
            result.unwrap_err()
        );
    }

    #[test]
    fn test_validate_bitcoin_payout_with_wrong_amounts() {
        let address_a = parse_address_from_string("bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq");
        let address_b = parse_address_from_string("bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4");

        // Build share block first to get header fields for commitment
        let mut share_block = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .build();
        share_block.header.bitcoin_height = 840_000;

        let commitment_hash = ShareCommitment::from_share_block(&share_block).hash();

        // Build coinbase with 50/50 split (wrong for 60/40 distribution)
        let coinbase_tx = build_bitcoin_coinbase_transaction(
            Version::TWO,
            &[
                OutputPair {
                    address: address_a.clone(),
                    amount: Amount::from_sat(156_250_000),
                },
                OutputPair {
                    address: address_b.clone(),
                    amount: Amount::from_sat(156_250_000),
                },
            ],
            share_block.header.bitcoin_height as i64,
            PushBytesBuf::from(&[0u8]),
            None,
            b"P2Poolv2",
            Some(commitment_hash),
            TEST_COINBASE_NSECS,
            Some(&[0u8; EXTRANONCE1_SIZE + EXTRANONCE2_SIZE]),
        )
        .unwrap();

        share_block.header.bitcoin_header.merkle_root = coinbase_tx.compute_txid().into();
        share_block.bitcoin_coinbase = coinbase_tx;

        // Mock PplnsWindow returning 60/40 distribution
        let mut mock_window = PplnsWindow::default();
        mock_window.expect_network().return_const(Network::Bitcoin);
        let addr_a_clone = address_a.clone();
        let addr_b_clone = address_b.clone();
        mock_window
            .expect_get_weights_from_start_hash()
            .returning(move |_, _, _| {
                let mut distribution = HashMap::with_capacity(2);
                distribution.insert(addr_a_clone.clone(), 600u128);
                distribution.insert(addr_b_clone.clone(), 400u128);
                Ok(PplnsWeights::without_levels(distribution))
            });
        let pplns_window = Arc::new(RwLock::new(mock_window));

        // The reconstructed coinbase will have different outputs (60/40)
        // from the 50/50 coinbase the block carries
        let validator = DefaultShareValidator::new(PoolDifficulty::default());
        let error = validator
            .validate_bitcoin_payout(&share_block, &ChainStoreHandle::default(), pplns_window)
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("PPLNS window and share fields imply"),
            "Expected coinbase mismatch error, got: {error}"
        );
    }

    #[test]
    fn test_validate_bitcoin_payout_empty_window_returns_error() {
        let mut share_block = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .build();
        share_block.header.bitcoin_height = 840_000;

        // Mock PplnsWindow returning empty distribution
        let mut mock_window = PplnsWindow::default();
        mock_window.expect_network().return_const(Network::Bitcoin);
        mock_window
            .expect_get_weights_from_start_hash()
            .returning(|_, _, _| Ok(PplnsWeights::default()));
        let pplns_window = Arc::new(RwLock::new(mock_window));

        let error = validator()
            .validate_bitcoin_payout(&share_block, &ChainStoreHandle::default(), pplns_window)
            .unwrap_err();
        assert!(
            error.to_string().contains("empty distribution"),
            "Expected empty distribution error, got: {error}"
        );
    }

    #[test]
    fn test_validate_bitcoin_payout_fails_when_prev_share_blockhash_not_in_window() {
        let address_a = parse_address_from_string("bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq");

        let coinbase_tx = build_bitcoin_coinbase_transaction(
            Version(2),
            &[OutputPair {
                address: address_a,
                amount: Amount::from_sat(312_500_000),
            }],
            840_000,
            PushBytesBuf::from(&[0u8]),
            None,
            &[],
            None,
            TEST_COINBASE_NSECS,
            Some(&[0u8; EXTRANONCE1_SIZE + EXTRANONCE2_SIZE]),
        )
        .unwrap();

        let mut share_block = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .build();
        share_block.header.bitcoin_height = 840_000;
        share_block.header.bitcoin_header.merkle_root = coinbase_tx.compute_txid().into();
        share_block.bitcoin_coinbase = coinbase_tx;

        let mut mock_window = PplnsWindow::default();
        mock_window.expect_network().return_const(Network::Bitcoin);
        mock_window
            .expect_get_weights_from_start_hash()
            .returning(|_, _, _| {
                Err(WindowError::ReadFailure(
                    "prev_share_blockhash not found in PPLNS window".into(),
                ))
            });
        let pplns_window = Arc::new(RwLock::new(mock_window));

        let error = validator()
            .validate_bitcoin_payout(&share_block, &ChainStoreHandle::default(), pplns_window)
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("prev_share_blockhash not found in PPLNS window"),
            "Expected PPLNS window miss error, got: {error}"
        );
        assert_eq!(
            error.kind(),
            FailureKind::Recoverable,
            "an unread anchor may still resolve, so the block is retried"
        );
    }

    /// A window that reads shares this node has not stored can be worked out
    /// later. The failure names them, also when it is reported for the share
    /// that names the checked one, and any other failure names none.
    #[test]
    fn test_shares_missing_from_the_window_are_named_by_a_recoverable_failure() {
        let missing_shares = vec![
            BlockHash::from_byte_array([0x91; 32]),
            BlockHash::from_byte_array([0x92; 32]),
        ];

        let missing = window_error_verdict(WindowError::MissingShares {
            shares: missing_shares.clone(),
        })
        .with_context("Uncle check failed");
        let failed_read = window_error_verdict(WindowError::ReadFailure("cannot read".into()));

        assert_eq!(missing.kind(), FailureKind::Recoverable);
        assert_eq!(missing.into_missing_shares(), missing_shares);
        assert_eq!(failed_read.kind(), FailureKind::Recoverable);
        assert!(failed_read.into_missing_shares().is_empty());
    }

    /// An anchor the window can no longer cover is dropped, not retried: the
    /// window's oldest entry only moves forward, so no retry can decide it.
    #[test]
    fn test_validate_bitcoin_payout_truncated_window_is_unresolvable() {
        let mut share_block = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .build();
        share_block.header.bitcoin_height = 840_000;

        let anchor = share_block.header.prev_share_blockhash;
        let mut mock_window = PplnsWindow::default();
        mock_window.expect_network().return_const(Network::Bitcoin);
        mock_window
            .expect_get_weights_from_start_hash()
            .returning(move |_, _, _| {
                Err(WindowError::InsufficientEntries {
                    anchor,
                    oldest_cached_height: 5_000,
                    max_window_shares: PPLNS_WINDOW_SHARES,
                })
            });

        let error = validator()
            .validate_bitcoin_payout(
                &share_block,
                &ChainStoreHandle::default(),
                Arc::new(RwLock::new(mock_window)),
            )
            .unwrap_err();
        assert_eq!(error.kind(), FailureKind::Unresolvable);
        assert!(
            error.to_string().contains("truncated by eviction"),
            "unexpected error: {error}"
        );
    }

    //* An uncle is judged by the coinbase check it faces as a share
    //* (`validate_uncle_coinbases`), never by its stored status.

    /// An uncle whose coinbase is the one its own window and fields imply,
    /// 60 to 40, leaves its nephew valid. The window is asked about the
    /// uncle's own parent and paying block, not the nephew's.
    #[test]
    fn test_validate_uncle_coinbases_accepts_an_uncle_paying_its_window() {
        let payee_a = PayoutAddress::from(Address::p2pkh(
            PubkeyHash::from_byte_array([0x51; 20]),
            Network::Regtest,
        ));
        let payee_b = PayoutAddress::from(Address::p2pkh(
            PubkeyHash::from_byte_array([0x52; 20]),
            Network::Regtest,
        ));
        let weights =
            PplnsWeights::without_levels(HashMap::from([(payee_a, 600u128), (payee_b, 400u128)]));
        let mut base = TestShareBlockBuilder::new().miner_pubkey(PUBKEY_2G).build();
        base.header.miner_address = ShareOwner::CashP2pkh([0x53; 20]);
        base.header.miner_bitcoin_address = PayoutAddress::from(Address::p2pkh(
            PubkeyHash::from_byte_array([0x53; 20]),
            Network::Regtest,
        ));
        base.header.prev_share_blockhash = BlockHash::from_byte_array([0x61; 32]);
        base.header.bitcoin_header.prev_blockhash = BlockHash::from_byte_array([0x62; 32]);
        base.header.bitcoin_height = 200;
        let uncle = build_test_share_paying(base, &weights, 5_000_000_000, None);
        let mut nephew = TestShareBlockBuilder::new().miner_pubkey(PUBKEY_G).build();
        nephew.header.uncles = vec![uncle.block_hash()];
        let mut store = ChainStoreHandle::default();
        let held = uncle.clone();
        store
            .expect_get_share()
            .with(eq(uncle.block_hash()))
            .times(1)
            .returning(move |_| Some(held.clone()));
        let paying_block = PayingBlock::new(
            bitcoin_block_difficulty(uncle.header.bitcoin_header.bits, Network::Regtest),
            uncle.header.bitcoin_header.prev_blockhash,
            uncle.header.share_version.version,
        );
        let mut mock_window = PplnsWindow::default();
        mock_window.expect_network().return_const(Network::Regtest);
        mock_window
            .expect_get_weights_from_start_hash()
            .with(
                eq(uncle.header.prev_share_blockhash),
                eq(paying_block),
                always(),
            )
            .times(1)
            .returning(move |_, _, _| Ok(weights.clone()));

        let result = validator()
            .for_chain(Chain::BitcoinCash)
            .validate_uncle_coinbases(&nephew, &store, &Arc::new(RwLock::new(mock_window)));

        assert!(result.is_ok(), "Expected Ok, got: {:?}", result.err());
    }

    /// An uncle the store hands back without its share transactions, as a
    /// failed read of its transaction list leaves it, is judged on the share
    /// transaction root its header's coinbase proof carries and leaves its
    /// nephew valid: a read fault is no verdict on the nephew.
    #[test]
    fn test_validate_uncle_coinbases_judges_an_uncle_read_back_without_its_transactions() {
        let payee_a = PayoutAddress::from(Address::p2pkh(
            PubkeyHash::from_byte_array([0x51; 20]),
            Network::Regtest,
        ));
        let payee_b = PayoutAddress::from(Address::p2pkh(
            PubkeyHash::from_byte_array([0x52; 20]),
            Network::Regtest,
        ));
        let weights =
            PplnsWeights::without_levels(HashMap::from([(payee_a, 600u128), (payee_b, 400u128)]));
        let mut base = TestShareBlockBuilder::new().miner_pubkey(PUBKEY_2G).build();
        base.header.miner_address = ShareOwner::CashP2pkh([0x53; 20]);
        base.header.miner_bitcoin_address = PayoutAddress::from(Address::p2pkh(
            PubkeyHash::from_byte_array([0x53; 20]),
            Network::Regtest,
        ));
        base.header.prev_share_blockhash = BlockHash::from_byte_array([0x61; 32]);
        base.header.bitcoin_header.prev_blockhash = BlockHash::from_byte_array([0x62; 32]);
        base.header.bitcoin_height = 200;
        base.header.coinbase_proof.share_witness_root =
            WitnessMerkleNode::from_byte_array([0x64; 32]);
        let uncle = build_test_share_paying(base, &weights, 5_000_000_000, None);
        assert_ne!(
            ShareCommitment::from_share_block(&uncle).hash(),
            ShareCommitment::from_share_header_and_root(
                &uncle.header,
                uncle.header.coinbase_proof.share_witness_root,
            )
            .hash(),
            "the body read back must give another root than the header commits"
        );
        let mut nephew = TestShareBlockBuilder::new().miner_pubkey(PUBKEY_G).build();
        nephew.header.uncles = vec![uncle.block_hash()];
        let mut store = ChainStoreHandle::default();
        let held = uncle.clone();
        store
            .expect_get_share()
            .with(eq(uncle.block_hash()))
            .times(1)
            .returning(move |_| Some(held.clone()));
        let paying_block = PayingBlock::new(
            bitcoin_block_difficulty(uncle.header.bitcoin_header.bits, Network::Regtest),
            uncle.header.bitcoin_header.prev_blockhash,
            uncle.header.share_version.version,
        );
        let mut mock_window = PplnsWindow::default();
        mock_window.expect_network().return_const(Network::Regtest);
        mock_window
            .expect_get_weights_from_start_hash()
            .with(
                eq(uncle.header.prev_share_blockhash),
                eq(paying_block),
                always(),
            )
            .times(1)
            .returning(move |_, _, _| Ok(weights.clone()));

        let result = validator()
            .for_chain(Chain::BitcoinCash)
            .validate_uncle_coinbases(&nephew, &store, &Arc::new(RwLock::new(mock_window)));

        assert!(result.is_ok(), "Expected Ok, got: {:?}", result.err());
    }

    /// An uncle whose coinbase pays 50 to 50 where its window says 60 to 40
    /// makes its nephew invalid: the window would pay the uncle, and the
    /// nephew its bonus, for a share no node accepts.
    #[test]
    fn test_validate_uncle_coinbases_refuses_an_uncle_whose_coinbase_lies() {
        let payee_a = PayoutAddress::from(Address::p2pkh(
            PubkeyHash::from_byte_array([0x51; 20]),
            Network::Regtest,
        ));
        let payee_b = PayoutAddress::from(Address::p2pkh(
            PubkeyHash::from_byte_array([0x52; 20]),
            Network::Regtest,
        ));
        let paid = PplnsWeights::without_levels(HashMap::from([
            (payee_a.clone(), 500u128),
            (payee_b.clone(), 500u128),
        ]));
        let window_weights =
            PplnsWeights::without_levels(HashMap::from([(payee_a, 600u128), (payee_b, 400u128)]));
        let mut base = TestShareBlockBuilder::new().miner_pubkey(PUBKEY_2G).build();
        base.header.miner_address = ShareOwner::CashP2pkh([0x53; 20]);
        base.header.miner_bitcoin_address = PayoutAddress::from(Address::p2pkh(
            PubkeyHash::from_byte_array([0x53; 20]),
            Network::Regtest,
        ));
        base.header.prev_share_blockhash = BlockHash::from_byte_array([0x61; 32]);
        base.header.bitcoin_header.prev_blockhash = BlockHash::from_byte_array([0x62; 32]);
        base.header.bitcoin_height = 200;
        let uncle = build_test_share_paying(base, &paid, 5_000_000_000, None);
        let mut nephew = TestShareBlockBuilder::new().miner_pubkey(PUBKEY_G).build();
        nephew.header.uncles = vec![uncle.block_hash()];
        let mut store = ChainStoreHandle::default();
        let held = uncle.clone();
        store
            .expect_get_share()
            .with(eq(uncle.block_hash()))
            .times(1)
            .returning(move |_| Some(held.clone()));
        let paying_block = PayingBlock::new(
            bitcoin_block_difficulty(uncle.header.bitcoin_header.bits, Network::Regtest),
            uncle.header.bitcoin_header.prev_blockhash,
            uncle.header.share_version.version,
        );
        let mut mock_window = PplnsWindow::default();
        mock_window.expect_network().return_const(Network::Regtest);
        mock_window
            .expect_get_weights_from_start_hash()
            .with(
                eq(uncle.header.prev_share_blockhash),
                eq(paying_block),
                always(),
            )
            .times(1)
            .returning(move |_, _, _| Ok(window_weights.clone()));

        let error = validator()
            .for_chain(Chain::BitcoinCash)
            .validate_uncle_coinbases(&nephew, &store, &Arc::new(RwLock::new(mock_window)))
            .unwrap_err();

        assert_eq!(error.kind(), FailureKind::Consensus);
        assert!(
            error.to_string().contains(&uncle.block_hash().to_string())
                && error
                    .to_string()
                    .contains("PPLNS window and share fields imply"),
            "{error}"
        );
    }

    /// An uncle not in the store leaves its nephew to be checked again, and
    /// no window is asked.
    #[test]
    fn test_validate_uncle_coinbases_waits_for_an_uncle_not_in_the_store() {
        let uncle_hash = BlockHash::from_byte_array([0x63; 32]);
        let mut nephew = TestShareBlockBuilder::new().miner_pubkey(PUBKEY_G).build();
        nephew.header.uncles = vec![uncle_hash];
        let mut store = ChainStoreHandle::default();
        store
            .expect_get_share()
            .with(eq(uncle_hash))
            .times(1)
            .returning(|_| None);
        let mock_window = PplnsWindow::default();

        let error = validator()
            .for_chain(Chain::BitcoinCash)
            .validate_uncle_coinbases(&nephew, &store, &Arc::new(RwLock::new(mock_window)))
            .unwrap_err();

        assert_eq!(error.kind(), FailureKind::Recoverable);
    }

    /// An uncle whose window waits for a Bitcoin Cash header this node lacks
    /// leaves its nephew to be checked again.
    #[test]
    fn test_validate_uncle_coinbases_waits_for_a_header_the_uncle_window_needs() {
        let mut base = TestShareBlockBuilder::new().miner_pubkey(PUBKEY_2G).build();
        base.header.prev_share_blockhash = BlockHash::from_byte_array([0x61; 32]);
        base.header.bitcoin_header.prev_blockhash = BlockHash::from_byte_array([0x62; 32]);
        let uncle = base;
        let mut nephew = TestShareBlockBuilder::new().miner_pubkey(PUBKEY_G).build();
        nephew.header.uncles = vec![uncle.block_hash()];
        let mut store = ChainStoreHandle::default();
        let held = uncle.clone();
        store
            .expect_get_share()
            .with(eq(uncle.block_hash()))
            .times(1)
            .returning(move |_| Some(held.clone()));
        let missing = uncle.header.bitcoin_header.prev_blockhash;
        let mut mock_window = PplnsWindow::default();
        mock_window.expect_network().return_const(Network::Regtest);
        mock_window
            .expect_get_weights_from_start_hash()
            .with(eq(uncle.header.prev_share_blockhash), always(), always())
            .times(1)
            .returning(move |_, _, _| Err(WindowError::UnknownBchPrev { block: missing }));

        let error = validator()
            .for_chain(Chain::BitcoinCash)
            .validate_uncle_coinbases(&nephew, &store, &Arc::new(RwLock::new(mock_window)))
            .unwrap_err();

        assert_eq!(error.kind(), FailureKind::Recoverable);
    }

    /// An uncle whose window reaches below the entries this node holds gives
    /// its nephew no verdict, as such a window gives a share none.
    #[test]
    fn test_validate_uncle_coinbases_gives_no_verdict_below_the_held_window() {
        let mut base = TestShareBlockBuilder::new().miner_pubkey(PUBKEY_2G).build();
        base.header.prev_share_blockhash = BlockHash::from_byte_array([0x61; 32]);
        let uncle = base;
        let mut nephew = TestShareBlockBuilder::new().miner_pubkey(PUBKEY_G).build();
        nephew.header.uncles = vec![uncle.block_hash()];
        let mut store = ChainStoreHandle::default();
        let held = uncle.clone();
        store
            .expect_get_share()
            .with(eq(uncle.block_hash()))
            .times(1)
            .returning(move |_| Some(held.clone()));
        let anchor = uncle.header.prev_share_blockhash;
        let mut mock_window = PplnsWindow::default();
        mock_window.expect_network().return_const(Network::Regtest);
        mock_window
            .expect_get_weights_from_start_hash()
            .with(eq(anchor), always(), always())
            .times(1)
            .returning(move |_, _, _| {
                Err(WindowError::InsufficientEntries {
                    anchor,
                    oldest_cached_height: 5_000,
                    max_window_shares: PPLNS_WINDOW_SHARES,
                })
            });

        let error = validator()
            .for_chain(Chain::BitcoinCash)
            .validate_uncle_coinbases(&nephew, &store, &Arc::new(RwLock::new(mock_window)))
            .unwrap_err();

        assert_eq!(error.kind(), FailureKind::Unresolvable);
    }

    /// A Bitcoin share chain keeps the upstream uncle rules: the uncle is
    /// neither read nor rebuilt, so a store and window that answer nothing
    /// leave the nephew valid.
    #[test]
    fn test_validate_uncle_coinbases_leaves_bitcoin_uncles_to_upstream_rules() {
        let mut nephew = TestShareBlockBuilder::new().miner_pubkey(PUBKEY_G).build();
        nephew.header.uncles = vec![BlockHash::from_byte_array([0x63; 32])];
        let store = ChainStoreHandle::default();
        let mock_window = PplnsWindow::default();

        let result = validator()
            .for_chain(Chain::Bitcoin)
            .validate_uncle_coinbases(&nephew, &store, &Arc::new(RwLock::new(mock_window)));

        assert!(result.is_ok(), "Expected Ok, got: {:?}", result.err());
    }

    /// The value payout validation divides is the coinbase's own output
    /// total, zero-valued commitment and padding outputs included.
    #[test]
    fn test_bitcoin_coinbase_value_sums_outputs() {
        let share_block = TestShareBlockBuilder::new().build();
        let expected: u64 = share_block
            .bitcoin_coinbase
            .output
            .iter()
            .map(|output| output.value.to_sat())
            .sum();

        assert_eq!(
            bitcoin_coinbase_value(&share_block.bitcoin_coinbase).unwrap(),
            expected
        );
        assert_eq!(expected, 5_000_000_000);
    }

    #[test]
    fn test_bitcoin_coinbase_value_rejects_total_above_money_supply() {
        let mut coinbase = TestShareBlockBuilder::new().build().bitcoin_coinbase;
        coinbase.output[0].value = Amount::MAX_MONEY + Amount::from_sat(1);

        let error = bitcoin_coinbase_value(&coinbase).unwrap_err();

        assert_eq!(error.kind(), FailureKind::Consensus);
    }

    #[test]
    fn test_bitcoin_coinbase_value_rejects_overflowing_total() {
        let mut coinbase = TestShareBlockBuilder::new().build().bitcoin_coinbase;
        coinbase.output[0].value = Amount::from_sat(u64::MAX);
        coinbase.output[1].value = Amount::from_sat(u64::MAX);

        let error = bitcoin_coinbase_value(&coinbase).unwrap_err();

        assert_eq!(error.kind(), FailureKind::Consensus);
    }

    /// The pool signature only tags a coinbase; it is read from the block, not
    /// from this node's config. A block another pool tagged differently is
    /// valid here too, or nodes with different configs would split.
    #[test]
    fn test_validate_bitcoin_payout_accepts_another_pools_signature() {
        let address_a = parse_address_from_string("bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq");
        let mut share_block = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .build();
        share_block.header.bitcoin_height = 840_000;
        let commitment_hash = ShareCommitment::from_share_block(&share_block).hash();

        let coinbase_tx = build_bitcoin_coinbase_transaction(
            Version::TWO,
            &[OutputPair {
                address: address_a.clone(),
                amount: Amount::from_sat(312_500_000),
            }],
            share_block.header.bitcoin_height as i64,
            PushBytesBuf::from(&[0u8]),
            None,
            b"OtherPool",
            Some(commitment_hash),
            TEST_COINBASE_NSECS,
            Some(&[0u8; EXTRANONCE1_SIZE + EXTRANONCE2_SIZE]),
        )
        .unwrap();
        share_block.header.bitcoin_header.merkle_root = coinbase_tx.compute_txid().into();
        share_block.bitcoin_coinbase = coinbase_tx;

        let mut mock_window = PplnsWindow::default();
        mock_window.expect_network().return_const(Network::Bitcoin);
        let addr_a_clone = address_a.clone();
        mock_window
            .expect_get_weights_from_start_hash()
            .returning(move |_, _, _| {
                Ok(PplnsWeights::without_levels(HashMap::from([(
                    addr_a_clone.clone(),
                    1000u128,
                )])))
            });

        let result = validator().validate_bitcoin_payout(
            &share_block,
            &ChainStoreHandle::default(),
            Arc::new(RwLock::new(mock_window)),
        );
        assert!(
            result.is_ok(),
            "Expected valid payout, got: {}",
            result.unwrap_err()
        );
    }

    /// A node with no pool signature configured pushes an empty one, and its
    /// blocks are valid everywhere.
    #[test]
    fn test_validate_bitcoin_payout_accepts_empty_signature() {
        let address_a = parse_address_from_string("bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq");
        let mut share_block = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .build();
        share_block.header.bitcoin_height = 840_000;
        let commitment_hash = ShareCommitment::from_share_block(&share_block).hash();

        let coinbase_tx = build_bitcoin_coinbase_transaction(
            Version::TWO,
            &[OutputPair {
                address: address_a.clone(),
                amount: Amount::from_sat(312_500_000),
            }],
            share_block.header.bitcoin_height as i64,
            PushBytesBuf::from(&[0u8]),
            None,
            b"",
            Some(commitment_hash),
            TEST_COINBASE_NSECS,
            Some(&[0u8; EXTRANONCE1_SIZE + EXTRANONCE2_SIZE]),
        )
        .unwrap();
        share_block.header.bitcoin_header.merkle_root = coinbase_tx.compute_txid().into();
        share_block.bitcoin_coinbase = coinbase_tx;

        let mut mock_window = PplnsWindow::default();
        mock_window.expect_network().return_const(Network::Bitcoin);
        let addr_a_clone = address_a.clone();
        mock_window
            .expect_get_weights_from_start_hash()
            .returning(move |_, _, _| {
                Ok(PplnsWeights::without_levels(HashMap::from([(
                    addr_a_clone.clone(),
                    1000u128,
                )])))
            });

        let result = validator().validate_bitcoin_payout(
            &share_block,
            &ChainStoreHandle::default(),
            Arc::new(RwLock::new(mock_window)),
        );
        assert!(
            result.is_ok(),
            "Expected valid payout, got: {}",
            result.unwrap_err()
        );
    }

    #[test]
    fn test_validate_bitcoin_payout_with_one_satoshi_coinbase() {
        let address_a = parse_address_from_string("bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq");

        let mut share_block = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .build();
        share_block.header.bitcoin_height = 840_000;

        let commitment_hash = ShareCommitment::from_share_block(&share_block).hash();

        // Build a coinbase paying out 1 sat in total
        let coinbase_tx = build_bitcoin_coinbase_transaction(
            Version::TWO,
            &[OutputPair {
                address: address_a.clone(),
                amount: Amount::from_sat(1),
            }],
            share_block.header.bitcoin_height as i64,
            PushBytesBuf::from(&[0u8]),
            None,
            b"P2Poolv2",
            Some(commitment_hash),
            TEST_COINBASE_NSECS,
            Some(&[0u8; EXTRANONCE1_SIZE + EXTRANONCE2_SIZE]),
        )
        .unwrap();

        share_block.header.bitcoin_header.merkle_root = coinbase_tx.compute_txid().into();
        share_block.bitcoin_coinbase = coinbase_tx;

        let mut mock_window = PplnsWindow::default();
        mock_window.expect_network().return_const(Network::Bitcoin);
        let addr_a_clone = address_a.clone();
        mock_window
            .expect_get_weights_from_start_hash()
            .returning(move |_, _, _| {
                Ok(PplnsWeights::without_levels(HashMap::from([(
                    addr_a_clone.clone(),
                    100u128,
                )])))
            });
        let pplns_window = Arc::new(RwLock::new(mock_window));

        // The reconstructed coinbase will also have 1 sat to address_a,
        // so merkle roots should match and validation should pass
        let validator = DefaultShareValidator::new(PoolDifficulty::default());
        let result = validator.validate_bitcoin_payout(
            &share_block,
            &ChainStoreHandle::default(),
            pplns_window,
        );
        assert!(
            result.is_ok(),
            "Expected valid payout, got: {}",
            result.unwrap_err()
        );
    }

    #[test]
    fn test_validate_bitcoin_payout_with_transactions_donation_and_fees() {
        let miner_a = parse_address_from_string("bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq");
        let miner_b = parse_address_from_string("bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4");
        let miner_c = parse_address_from_string("bc1q34aq5drpuwy3wgl9lhup9892qp6svr8ldzyy7c");
        let donation_address =
            parse_address_from_string("bc1qm34lsc65zpw79lxes69zkqmk6ee3ewf0j77s3h");
        let fee_address = parse_address_from_string("bc1qcr8te4kr609gcawutmrza0j4xv80jy8z306fyu");

        // At height 840000 the subsidy is 3.125 BTC = 312_500_000 sats.
        // Two regular transactions contribute 100_000 sats total in fees.
        // Total coinbase value = 312_500_000 + 100_000 = 312_600_000
        let total_coinbase_sats: u64 = 312_600_000;

        // Donation: 5% (500 bp)
        let donation_bp: u16 = 500;
        let donation_amount = total_coinbase_sats * donation_bp as u64 / 10_000;
        // Fee: 2% (200 bp) of remainder after donation
        let fee_bp: u16 = 200;
        let after_donation = total_coinbase_sats - donation_amount;
        let fee_amount = after_donation * fee_bp as u64 / 10_000;
        let remaining = after_donation - fee_amount;

        // Three miners with difficulties 500, 300, 200 (total 1000).
        // append_proportional_distribution sorts by address string:
        //   miner_c (bc1q34..): diff 200 -> 58_206_120
        //   miner_a (bc1qar..): diff 500 -> 145_515_300
        //   miner_b (bc1qw5..): diff 300 -> remainder = 87_309_180
        let miner_c_amount = remaining * 200 / 1000;
        let miner_a_amount = remaining * 500 / 1000;
        let miner_b_amount = remaining - miner_c_amount - miner_a_amount;

        // Build share block header with donation/fee fields
        let mut share_block = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .build();
        share_block.header.donation_address = Some(donation_address.clone());
        share_block.header.donation = Some(donation_bp);
        share_block.header.fee_address = Some(fee_address.clone());
        share_block.header.fee = Some(fee_bp);
        share_block.header.bitcoin_height = 840_000;

        let commitment_hash = ShareCommitment::from_share_block(&share_block).hash();

        // Build coinbase: donation, fee, then 3 miners in sorted address order
        let coinbase_tx = build_bitcoin_coinbase_transaction(
            Version::TWO,
            &[
                OutputPair {
                    address: donation_address.clone(),
                    amount: Amount::from_sat(donation_amount),
                },
                OutputPair {
                    address: fee_address.clone(),
                    amount: Amount::from_sat(fee_amount),
                },
                OutputPair {
                    address: miner_c.clone(),
                    amount: Amount::from_sat(miner_c_amount),
                },
                OutputPair {
                    address: miner_a.clone(),
                    amount: Amount::from_sat(miner_a_amount),
                },
                OutputPair {
                    address: miner_b.clone(),
                    amount: Amount::from_sat(miner_b_amount),
                },
            ],
            share_block.header.bitcoin_height as i64,
            PushBytesBuf::from(&[0u8]),
            None,
            b"P2Poolv2",
            Some(commitment_hash),
            TEST_COINBASE_NSECS,
            Some(&[0u8; EXTRANONCE1_SIZE + EXTRANONCE2_SIZE]),
        )
        .unwrap();

        share_block.header.bitcoin_header.merkle_root = coinbase_tx.compute_txid().into();
        share_block.bitcoin_coinbase = coinbase_tx;

        // Mock PplnsWindow returning 3 miners with difficulties 500, 300, 200
        let mut mock_window = PplnsWindow::default();
        mock_window.expect_network().return_const(Network::Bitcoin);
        let miner_a_clone = miner_a.clone();
        let miner_b_clone = miner_b.clone();
        let miner_c_clone = miner_c.clone();
        mock_window
            .expect_get_weights_from_start_hash()
            .returning(move |_, _, _| {
                let mut distribution = HashMap::with_capacity(3);
                distribution.insert(miner_a_clone.clone(), 500u128);
                distribution.insert(miner_b_clone.clone(), 300u128);
                distribution.insert(miner_c_clone.clone(), 200u128);
                Ok(PplnsWeights::without_levels(distribution))
            });
        let pplns_window = Arc::new(RwLock::new(mock_window));

        let validator = DefaultShareValidator::new(PoolDifficulty::default());
        let result = validator.validate_bitcoin_payout(
            &share_block,
            &ChainStoreHandle::default(),
            pplns_window,
        );
        assert!(
            result.is_ok(),
            "Expected valid payout with 3 miners, donation, fee, got: {}",
            result.unwrap_err()
        );

        // Verify the amounts sum correctly
        assert_eq!(donation_amount, 15_630_000);
        assert_eq!(fee_amount, 5_939_400);
        assert_eq!(miner_c_amount, 58_206_120);
        assert_eq!(miner_a_amount, 145_515_300);
        assert_eq!(miner_b_amount, 87_309_180);
        assert_eq!(
            donation_amount + fee_amount + miner_c_amount + miner_a_amount + miner_b_amount,
            total_coinbase_sats
        );
    }

    #[test]
    fn test_validate_bitcoin_payout_with_template_transactions() {
        let template: BlockTemplate = serde_json::from_str(include_str!(
            "../../../../p2poolv2_tests/test_data/validation/stratum/gbt_with_transactions.json"
        ))
        .expect("Failed to parse template JSON");

        let address_a = make_test_address(1);

        let mut share_block = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .build();
        share_block.header.bitcoin_height = template.height as u64;
        let aux_flags = template
            .coinbaseaux
            .get("flags")
            .and_then(|flags| hex::decode(flags).ok())
            .map(|bytes| PushBytesBuf::try_from(bytes).unwrap())
            .unwrap_or_else(|| PushBytesBuf::from(&[0u8]));
        let witness_commitment = template
            .default_witness_commitment
            .as_deref()
            .and_then(|hex_str| WitnessCommitment::from_hex(hex_str).ok());

        let commitment_hash = ShareCommitment::from_share_block(&share_block).hash();

        let coinbase_tx = build_bitcoin_coinbase_transaction(
            Version::TWO,
            &[OutputPair {
                address: address_a.clone(),
                amount: Amount::from_sat(template.coinbasevalue),
            }],
            template.height as i64,
            aux_flags,
            witness_commitment.as_ref(),
            b"P2Poolv2",
            Some(commitment_hash),
            TEST_COINBASE_NSECS,
            Some(&[0u8; EXTRANONCE1_SIZE + EXTRANONCE2_SIZE]),
        )
        .unwrap();

        // Build full bitcoin transaction list: coinbase + template transactions
        let template_transactions = template.decode_transactions().unwrap();
        let mut all_bitcoin_txids = vec![coinbase_tx.compute_txid()];
        all_bitcoin_txids.extend(template_transactions.iter().map(|tx| tx.compute_txid()));

        // Compute the full merkle root from all txids
        let full_merkle_root: TxMerkleNode =
            bitcoin::merkle_tree::calculate_root(all_bitcoin_txids.into_iter())
                .unwrap()
                .into();
        share_block.header.bitcoin_header.merkle_root = full_merkle_root;
        share_block.bitcoin_coinbase = coinbase_tx;

        // Set merkle branches from template transactions
        share_block.template_merkle_branches = build_merkle_branches_for_template(&template)
            .unwrap()
            .into_iter()
            .map(TxMerkleNode::from_raw_hash)
            .collect();

        // Mock PplnsWindow returning 100% to address_a
        let mut mock_window = PplnsWindow::default();
        mock_window.expect_network().return_const(Network::Bitcoin);
        let addr_a_clone = address_a.clone();
        mock_window
            .expect_get_weights_from_start_hash()
            .returning(move |_, _, _| {
                Ok(PplnsWeights::without_levels(HashMap::from([(
                    addr_a_clone.clone(),
                    1000u128,
                )])))
            });
        let pplns_window = Arc::new(RwLock::new(mock_window));

        let validator = DefaultShareValidator::new(PoolDifficulty::default());
        let result = validator.validate_bitcoin_payout(
            &share_block,
            &ChainStoreHandle::default(),
            pplns_window,
        );
        assert!(
            result.is_ok(),
            "Expected valid payout with 4 template transactions, got: {}",
            result.unwrap_err()
        );

        // Verify we actually tested with non-empty merkle branches
        assert_eq!(
            share_block.template_merkle_branches.len(),
            3,
            "Expected 3 merkle branches for 4 template transactions"
        );
    }

    #[test]
    fn a_bchn_template_share_rebuilds_the_coinbase_the_stratum_builder_made() {
        // BCHN sends `"coinbaseaux": {"flags": ""}`. The stratum builder
        // pushes one zero byte for it. Validators read the flags back from
        // the coinbase the share block carries, so they rebuild that same
        // push. A live regtest share was rejected by every node when the
        // header recorded the flags instead.
        let template: BlockTemplate = serde_json::from_str(include_str!(
            "../../../../bitcoindrpc/test_data/bchn-regtest-template.json"
        ))
        .expect("Failed to parse BCHN template JSON");

        let address_a = make_test_address(1);

        let mut share_block = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .build();
        share_block.header.bitcoin_height = template.height as u64;

        let commitment_hash = ShareCommitment::from_share_block(&share_block).hash();

        let builder_flags = parse_flags(template.coinbaseaux.get("flags").cloned()).unwrap();
        let coinbase_tx = build_coinbase(
            Version::TWO,
            &[OutputPair {
                address: address_a.clone(),
                amount: Amount::from_sat(template.coinbasevalue),
            }],
            template.height as i64,
            builder_flags,
            None,
            b"P2Poolv2",
            Some(commitment_hash),
            TEST_COINBASE_NSECS,
            Some(&[0u8; EXTRANONCE1_SIZE + EXTRANONCE2_SIZE]),
            Some(MergeMiningCommitment::empty()),
            None,
        )
        .unwrap();
        share_block.header.bitcoin_header.merkle_root =
            TxMerkleNode::from_raw_hash(coinbase_tx.compute_txid().to_raw_hash());
        share_block.bitcoin_coinbase = coinbase_tx;
        share_block.template_merkle_branches = Vec::new();

        let mut mock_window = PplnsWindow::default();
        mock_window
            .expect_network()
            .return_const(bitcoin::Network::Regtest);
        let addr_a_clone = address_a.clone();
        mock_window
            .expect_get_weights_from_start_hash()
            .returning(move |_, _, _| {
                Ok(PplnsWeights::without_levels(HashMap::from([(
                    addr_a_clone.clone(),
                    1000u128,
                )])))
            });
        let pplns_window = Arc::new(RwLock::new(mock_window));

        let validator =
            DefaultShareValidator::new(PoolDifficulty::default()).for_chain(Chain::BitcoinCash);
        let result = validator.validate_bitcoin_payout(
            &share_block,
            &ChainStoreHandle::default(),
            pplns_window,
        );
        assert!(
            result.is_ok(),
            "Expected the BCHN share coinbase to rebuild, got: {}",
            result.unwrap_err()
        );
    }

    #[test]
    fn declared_bch_payouts_are_rebuilt_and_diverted_rewards_are_rejected() {
        let address = make_test_address(1);
        let mut share = TestShareBlockBuilder::new().build();
        share.header.miner_address = ShareOwner::CashP2pkh([0x22; 20]);
        share.header.bitcoin_height = 702;
        share.header.bch_coinbase = Some(BchCoinbase {
            prefix: Builder::new()
                .push_int(702)
                .push_slice(b"miner")
                .into_bytes(),
            merge_mining: MergeMiningCommitment {
                root: [0x33; 32],
                height: 2,
                salt: 7,
            },
        });
        let mut coinbase = build_declared_coinbase(
            &CoinbasePayouts::direct(vec![OutputPair {
                address: address.clone(),
                amount: Amount::from_sat(100_000_000),
            }]),
            702,
            ShareCommitment::from_share_block(&share).hash(),
            &[0u8; EXTRANONCE1_SIZE + EXTRANONCE2_SIZE],
            share.header.bch_coinbase.as_ref().unwrap(),
        )
        .unwrap();
        share.template_merkle_branches.clear();
        share.header.bitcoin_header.merkle_root =
            TxMerkleNode::from_raw_hash(coinbase.compute_txid().to_raw_hash());
        share.bitcoin_coinbase = coinbase.clone();

        let mut window = PplnsWindow::default();
        window.expect_network().return_const(Network::Regtest);
        window
            .expect_get_weights_from_start_hash()
            .times(2)
            .returning(move |_, _, _| {
                Ok(PplnsWeights::without_levels(HashMap::from([(
                    address.clone(),
                    1000u128,
                )])))
            });
        let window = Arc::new(RwLock::new(window));
        let validator = validator().for_chain(Chain::BitcoinCash);
        validator
            .validate_bitcoin_payout(&share, &ChainStoreHandle::default(), window.clone())
            .unwrap();
        coinbase.output[0].script_pubkey = make_test_address(2).script_pubkey();
        share.header.bitcoin_header.merkle_root =
            TxMerkleNode::from_raw_hash(coinbase.compute_txid().to_raw_hash());
        share.bitcoin_coinbase = coinbase;
        assert!(
            validator
                .validate_bitcoin_payout(&share, &ChainStoreHandle::default(), window)
                .is_err()
        );
    }

    /// A token share with 120 payees: the producer's coinbase pays 79
    /// directly and the rest through the payout tree, within T, and the
    /// validator rebuilds exactly that coinbase from the same weights.
    #[test]
    fn a_token_share_past_t_is_rebuilt_with_its_payout_tree() {
        let weights = PplnsWeights::without_levels(
            (1..=120u8)
                .map(|byte| {
                    (
                        PayoutAddress::from(Address::p2pkh(
                            PubkeyHash::from_byte_array([byte; 20]),
                            Network::Regtest,
                        )),
                        u128::from(byte) * 1_000,
                    )
                })
                .collect(),
        );
        let commitment = MergeMiningCommitment {
            root: [0x33; 32],
            height: 2,
            salt: 7,
        };
        let mut share = TestShareBlockBuilder::new().build();
        share.header.miner_address = ShareOwner::CashP2pkh([0x22; 20]);
        share.header.bitcoin_height = 702;
        share.header.bch_coinbase = Some(BchCoinbase {
            prefix: Builder::new()
                .push_int(702)
                .push_slice(b"miner")
                .into_bytes(),
            merge_mining: commitment,
        });
        let producer_payouts = build_pplns_outputs(
            312_500_000,
            &weights,
            &None,
            None,
            &None,
            None,
            bch_split_for_commitment(&commitment),
        )
        .unwrap();
        let coinbase = build_declared_coinbase(
            &producer_payouts,
            702,
            ShareCommitment::from_share_block(&share).hash(),
            &[0u8; EXTRANONCE1_SIZE + EXTRANONCE2_SIZE],
            share.header.bch_coinbase.as_ref().unwrap(),
        )
        .unwrap();
        share.template_merkle_branches.clear();
        share.header.bitcoin_header.merkle_root =
            TxMerkleNode::from_raw_hash(coinbase.compute_txid().to_raw_hash());
        share.bitcoin_coinbase = coinbase.clone();
        let mut window = PplnsWindow::default();
        window.expect_network().return_const(Network::Regtest);
        window
            .expect_get_weights_from_start_hash()
            .returning(move |_, _, _| Ok(weights.clone()));

        let result = validator()
            .for_chain(Chain::BitcoinCash)
            .validate_bitcoin_payout(
                &share,
                &ChainStoreHandle::default(),
                Arc::new(RwLock::new(window)),
            );

        assert!(result.is_ok(), "{}", result.unwrap_err());
        let tree = producer_payouts.tree.as_ref().unwrap();
        assert_eq!(producer_payouts.outputs.len(), 79);
        assert_eq!(tree.payees().len(), 41);
        assert!(coinbase.output.contains(&tree.root_output()));
        assert!(coinbase.total_size() <= 3_072);
    }

    /// A pool-built share whose node merge-mines tokens for its miner: the
    /// header's token root is output 0 and the coinbase follows the token
    /// share's limit, 79 payees directly and 41 through the payout tree, and
    /// a peer rebuilds it from the header alone, knowing nothing of the
    /// tokens.
    #[test]
    fn a_pool_built_token_share_is_rebuilt_from_its_header_root() {
        let weights = PplnsWeights::without_levels(
            (1..=120u8)
                .map(|byte| {
                    (
                        PayoutAddress::from(Address::p2pkh(
                            PubkeyHash::from_byte_array([byte; 20]),
                            Network::Regtest,
                        )),
                        u128::from(byte) * 1_000,
                    )
                })
                .collect(),
        );
        let root = MergeMiningCommitment {
            root: [0x44; 32],
            height: 1,
            salt: 3,
        };
        let mut share = TestShareBlockBuilder::new().build();
        share.header.miner_address = ShareOwner::CashP2pkh([0x22; 20]);
        share.header.bitcoin_height = 702;
        share.header.pool_merge_mining = Some(root);
        let producer_payouts = build_pplns_outputs(
            312_500_000,
            &weights,
            &None,
            None,
            &None,
            None,
            bch_split_for_commitment(&root),
        )
        .unwrap();
        let coinbase = build_coinbase(
            Version::TWO,
            &producer_payouts.outputs,
            702,
            PushBytesBuf::from(&[0u8]),
            None,
            b"P2Poolv2",
            Some(ShareCommitment::from_share_block(&share).hash()),
            TEST_COINBASE_NSECS,
            Some(&[0u8; EXTRANONCE1_SIZE + EXTRANONCE2_SIZE]),
            Some(root),
            producer_payouts.tree_output().as_ref(),
        )
        .unwrap();
        assert_eq!(
            MergeMiningCommitment::from_output(&coinbase.output[0]),
            Ok(root)
        );
        share.template_merkle_branches.clear();
        share.header.bitcoin_header.merkle_root =
            TxMerkleNode::from_raw_hash(coinbase.compute_txid().to_raw_hash());
        share.bitcoin_coinbase = coinbase.clone();
        let mut window = PplnsWindow::default();
        window.expect_network().return_const(Network::Regtest);
        window
            .expect_get_weights_from_start_hash()
            .returning(move |_, _, _| Ok(weights.clone()));

        let result = validator()
            .for_chain(Chain::BitcoinCash)
            .validate_bitcoin_payout(
                &share,
                &ChainStoreHandle::default(),
                Arc::new(RwLock::new(window)),
            );

        assert!(result.is_ok(), "{}", result.unwrap_err());
        assert_eq!(producer_payouts.outputs.len(), 79);
        assert!(coinbase.total_size() <= 3_072);
    }

    /// 120 P2PKH payees, the smallest first.
    fn weights_of_120_payees() -> PplnsWeights {
        PplnsWeights::without_levels(
            (1..=120u8)
                .map(|byte| {
                    (
                        PayoutAddress::from(Address::p2pkh(
                            PubkeyHash::from_byte_array([byte; 20]),
                            Network::Regtest,
                        )),
                        u128::from(byte) * 1_000,
                    )
                })
                .collect(),
        )
    }

    /// A share of version 3 whose header sets `limit` on its coinbase and
    /// whose coinbase pays [`weights_of_120_payees`] as `split` splits them,
    /// which need not be the header's own limit; `tokens` is its merge-mining
    /// root.
    fn share_limited_and_split(
        limit: CoinbaseLimit,
        split: PayoutSplit,
        tokens: Option<MergeMiningCommitment>,
    ) -> ShareBlock {
        let mut share = TestShareBlockBuilder::new()
            .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
            .share_version(ShareVersion {
                version: BCH_SHARE_VERSION_3,
                desired_version: BCH_SHARE_VERSION_3,
            })
            .coinbase_limit(limit)
            .build();
        share.header.bitcoin_height = 702;
        share.header.pool_merge_mining = tokens;
        let payouts = build_pplns_outputs(
            312_500_000,
            &weights_of_120_payees(),
            &None,
            None,
            &None,
            None,
            split,
        )
        .unwrap();
        let coinbase = build_coinbase(
            Version::TWO,
            &payouts.outputs,
            702,
            PushBytesBuf::from(&[0u8]),
            None,
            b"P2Poolv2",
            Some(ShareCommitment::from_share_block(&share).hash()),
            TEST_COINBASE_NSECS,
            Some(&[0u8; EXTRANONCE1_SIZE + EXTRANONCE2_SIZE]),
            Some(share.header.merge_mining_commitment()),
            payouts.tree_output().as_ref(),
        )
        .unwrap();
        share.template_merkle_branches.clear();
        share.header.bitcoin_header.merkle_root =
            TxMerkleNode::from_raw_hash(coinbase.compute_txid().to_raw_hash());
        share.bitcoin_coinbase = coinbase;
        share
    }

    fn check_payout_to_120_payees(share: &ShareBlock) -> Result<(), ValidationError> {
        let mut window = PplnsWindow::default();
        window.expect_network().return_const(Network::Regtest);
        window
            .expect_get_weights_from_start_hash()
            .returning(|_, _, _| Ok(weights_of_120_payees()));
        validator()
            .for_chain(Chain::BitcoinCash)
            .validate_bitcoin_payout(
                share,
                &ChainStoreHandle::default(),
                Arc::new(RwLock::new(window)),
            )
    }

    const NO_TOKEN_SPLIT: PayoutSplit = PayoutSplit::BchHybrid {
        coinbase_limit: BCH_MAX_TX_SIZE,
    };

    /// A share that limits its coinbase to 2,000 bytes pays 48 of 120 payees
    /// directly and 72 through the payout tree, and a peer rebuilds exactly
    /// that from its header.
    #[test]
    fn a_share_with_a_coinbase_limit_is_rebuilt_within_it() {
        let limit = CoinbaseLimit::at_most(2_000).unwrap();
        let split = PayoutSplit::BchHybrid {
            coinbase_limit: 2_000,
        };
        let share = share_limited_and_split(limit, split, None);

        let result = check_payout_to_120_payees(&share);

        assert!(result.is_ok(), "{}", result.unwrap_err());
        assert!(share.bitcoin_coinbase.total_size() <= 2_000);
        //* Output 0, 48 payees, the tree, the padding and the commitment.
        assert_eq!(share.bitcoin_coinbase.output.len(), 52);
    }

    /// A share that says its coinbase is limited and pays everybody directly
    /// all the same is refused: every node must build one and the same
    /// coinbase from a header.
    #[test]
    fn a_share_paying_past_its_own_coinbase_limit_is_refused() {
        let limit = CoinbaseLimit::at_most(2_000).unwrap();
        let share = share_limited_and_split(limit, NO_TOKEN_SPLIT, None);

        assert!(check_payout_to_120_payees(&share).is_err());
    }

    /// A share that sends payees to the payout tree without saying in its
    /// header that its coinbase is limited is refused.
    #[test]
    fn a_share_using_the_tree_without_a_coinbase_limit_is_refused() {
        let split = PayoutSplit::BchHybrid {
            coinbase_limit: 2_000,
        };
        let share = share_limited_and_split(CoinbaseLimit::NONE, split, None);

        assert!(check_payout_to_120_payees(&share).is_err());
    }

    /// A token share keeps to 3,072 bytes though its own limit is higher.
    #[test]
    fn a_token_share_keeps_the_token_limit_below_a_higher_one_of_its_own() {
        let tokens = MergeMiningCommitment {
            root: [0x44; 32],
            height: 1,
            salt: 3,
        };
        let share = share_limited_and_split(
            CoinbaseLimit::at_most(6_000).unwrap(),
            bch_split_for_commitment(&tokens),
            Some(tokens),
        );

        let result = check_payout_to_120_payees(&share);

        assert!(result.is_ok(), "{}", result.unwrap_err());
        assert!(share.bitcoin_coinbase.total_size() <= 3_072);
    }

    /// A token share whose own limit is below 3,072 bytes keeps to its own.
    #[test]
    fn a_token_share_keeps_a_lower_coinbase_limit_of_its_own() {
        let tokens = MergeMiningCommitment {
            root: [0x44; 32],
            height: 1,
            salt: 3,
        };
        let split = PayoutSplit::BchHybrid {
            coinbase_limit: 2_000,
        };
        let share =
            share_limited_and_split(CoinbaseLimit::at_most(2_000).unwrap(), split, Some(tokens));

        let result = check_payout_to_120_payees(&share);

        assert!(result.is_ok(), "{}", result.unwrap_err());
        assert!(share.bitcoin_coinbase.total_size() <= 2_000);
    }

    /// A token share whose window pays 118 miners, the donation key and a
    /// fee address, relayed without its coinbase's outputs: the rebuild from
    /// the same window gives back every output, the token root at output 0,
    /// the payouts, the donation, the fee and the payout tree's output, and
    /// so the txid its header's coinbase proof commits.
    #[test]
    fn a_share_relayed_without_payouts_gets_back_its_coinbase_and_txid() {
        let donation = crate::config::example_donation_address(BitcoinCashNetwork::Regtest);
        let fee_address = PayoutAddress::from(Address::p2pkh(
            PubkeyHash::from_byte_array([0xfe; 20]),
            Network::Regtest,
        ));
        let mut weights: HashMap<PayoutAddress, u128> = (1..=118u8)
            .map(|byte| {
                (
                    PayoutAddress::from(Address::p2pkh(
                        PubkeyHash::from_byte_array([byte; 20]),
                        Network::Regtest,
                    )),
                    u128::from(byte) * 1_000,
                )
            })
            .collect();
        weights.insert(donation.clone(), 2_000);
        weights.insert(fee_address.clone(), 3_000);
        let weights = PplnsWeights::without_levels(weights);
        let root = MergeMiningCommitment {
            root: [0x44; 32],
            height: 1,
            salt: 3,
        };
        let share = crate::test_utils::build_test_share_paying(
            TestShareBlockBuilder::new()
                .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
                .donation(donation.clone(), 100)
                .fee(fee_address.clone(), 200)
                .build(),
            &weights,
            312_500_000,
            Some(root),
        );
        let coinbase = &share.bitcoin_coinbase;
        let pays = |address: &PayoutAddress| {
            coinbase
                .output
                .iter()
                .any(|output| output.script_pubkey == address.script_pubkey())
        };
        let tree = build_pplns_outputs(
            312_500_000,
            &weights,
            &None,
            None,
            &None,
            None,
            bch_split_for_commitment(&root),
        )
        .unwrap()
        .tree
        .unwrap();
        assert_eq!(
            MergeMiningCommitment::from_output(&coinbase.output[0]),
            Ok(root)
        );
        assert!(pays(&donation) && pays(&fee_address));
        assert!(coinbase.output.contains(&tree.root_output()));
        let mut carried = coinbase.clone();
        carried.output.clear();
        let mut window = PplnsWindow::default();
        window.expect_network().return_const(Network::Regtest);
        window
            .expect_get_weights_from_start_hash()
            .times(1)
            .returning(move |_, _, _| Ok(weights.clone()));

        let rebuilt = validator()
            .for_chain(Chain::BitcoinCash)
            .rebuild_coinbase_without_payouts(
                &share.header,
                &carried,
                312_500_000,
                &ChainStoreHandle::default(),
                &RwLock::new(window),
                &mut WeakPayoutCache::new(),
            )
            .unwrap();

        assert_eq!(&rebuilt, coinbase);
        assert_eq!(
            rebuilt.compute_txid(),
            share
                .header
                .coinbase_proof
                .coinbase_txid_for(&share.header)
                .unwrap()
        );
    }

    /// A pool-built share whose header names another root than its coinbase
    /// carries is refused: output 0 is rebuilt from the header.
    #[test]
    fn a_pool_built_share_whose_coinbase_carries_another_root_is_refused() {
        let address = make_test_address(1);
        let carried = MergeMiningCommitment {
            root: [0x44; 32],
            height: 1,
            salt: 3,
        };
        let mut share = TestShareBlockBuilder::new().build();
        share.header.miner_address = ShareOwner::CashP2pkh([0x22; 20]);
        share.header.bitcoin_height = 702;
        share.header.pool_merge_mining = Some(MergeMiningCommitment {
            root: [0x55; 32],
            ..carried
        });
        let coinbase = build_coinbase(
            Version::TWO,
            &[OutputPair {
                address: address.clone(),
                amount: Amount::from_sat(312_500_000),
            }],
            702,
            PushBytesBuf::from(&[0u8]),
            None,
            b"P2Poolv2",
            Some(ShareCommitment::from_share_block(&share).hash()),
            TEST_COINBASE_NSECS,
            Some(&[0u8; EXTRANONCE1_SIZE + EXTRANONCE2_SIZE]),
            Some(carried),
            None,
        )
        .unwrap();
        share.template_merkle_branches.clear();
        share.header.bitcoin_header.merkle_root =
            TxMerkleNode::from_raw_hash(coinbase.compute_txid().to_raw_hash());
        share.bitcoin_coinbase = coinbase;
        let mut window = PplnsWindow::default();
        window.expect_network().return_const(Network::Regtest);
        window
            .expect_get_weights_from_start_hash()
            .returning(move |_, _, _| {
                Ok(PplnsWeights::without_levels(HashMap::from([(
                    address.clone(),
                    1000u128,
                )])))
            });

        let result = validator()
            .for_chain(Chain::BitcoinCash)
            .validate_bitcoin_payout(
                &share,
                &ChainStoreHandle::default(),
                Arc::new(RwLock::new(window)),
            );

        assert!(result.is_err());
    }

    /// A validated token share that is also a BCH block hands its payout
    /// tree to the executor's sink, with the coinbase txid and the root's
    /// output index; the same share as a mere share hands over nothing.
    #[test]
    fn a_found_block_hands_its_payout_tree_to_the_sink() {
        let weights = PplnsWeights::without_levels(
            (1..=120u8)
                .map(|byte| {
                    (
                        PayoutAddress::from(Address::p2pkh(
                            PubkeyHash::from_byte_array([byte; 20]),
                            Network::Regtest,
                        )),
                        u128::from(byte) * 1_000,
                    )
                })
                .collect(),
        );
        let commitment = MergeMiningCommitment {
            root: [0x33; 32],
            height: 2,
            salt: 7,
        };
        let mut share = TestShareBlockBuilder::new().build();
        share.header.miner_address = ShareOwner::CashP2pkh([0x22; 20]);
        share.header.bitcoin_height = 702;
        share.header.bch_coinbase = Some(BchCoinbase {
            prefix: Builder::new()
                .push_int(702)
                .push_slice(b"miner")
                .into_bytes(),
            merge_mining: commitment,
        });
        let payouts = build_pplns_outputs(
            312_500_000,
            &weights,
            &None,
            None,
            &None,
            None,
            bch_split_for_commitment(&commitment),
        )
        .unwrap();
        let coinbase = build_declared_coinbase(
            &payouts,
            702,
            ShareCommitment::from_share_block(&share).hash(),
            &[0u8; EXTRANONCE1_SIZE + EXTRANONCE2_SIZE],
            share.header.bch_coinbase.as_ref().unwrap(),
        )
        .unwrap();
        share.template_merkle_branches.clear();
        share.header.bitcoin_header.merkle_root =
            TxMerkleNode::from_raw_hash(coinbase.compute_txid().to_raw_hash());
        share.bitcoin_coinbase = coinbase.clone();
        // Regtest's easiest target: about every other nonce makes a block.
        share.header.bitcoin_header.bits = CompactTarget::from_consensus(0x207f_ffff);
        while !share.header.meets_bitcoin_difficulty() {
            share.header.bitcoin_header.nonce += 1;
        }
        let mut window = PplnsWindow::default();
        window.expect_network().return_const(Network::Regtest);
        window
            .expect_get_weights_from_start_hash()
            .returning(move |_, _, _| Ok(weights.clone()));
        let window = Arc::new(RwLock::new(window));
        let (sink, mut found) = crate::node::payout_tree_executor::payout_tree_channel();
        let validator = validator()
            .for_chain(Chain::BitcoinCash)
            .with_payout_tree_sink(sink);

        validator
            .validate_bitcoin_payout(&share, &ChainStoreHandle::default(), window.clone())
            .unwrap();
        let record = found.try_recv().unwrap();
        let tree = payouts.tree.unwrap();
        assert_eq!(record.coinbase_txid, coinbase.compute_txid());
        assert_eq!(
            coinbase.output[record.root_vout as usize],
            tree.root_output()
        );
        assert_eq!(record.payees, tree.payees());
        assert_eq!(record.share_blockhash, share.block_hash());

        while share.header.meets_bitcoin_difficulty() {
            share.header.bitcoin_header.nonce += 1;
        }
        validator
            .validate_bitcoin_payout(&share, &ChainStoreHandle::default(), window)
            .unwrap();
        assert!(found.try_recv().is_err());
    }

    /// The same token share paying all 120 payees directly, as a no-token
    /// share would, is not the coinbase its commitment implies.
    #[test]
    fn a_token_share_paying_every_payee_directly_is_rejected() {
        let weights = PplnsWeights::without_levels(
            (1..=120u8)
                .map(|byte| {
                    (
                        PayoutAddress::from(Address::p2pkh(
                            PubkeyHash::from_byte_array([byte; 20]),
                            Network::Regtest,
                        )),
                        u128::from(byte) * 1_000,
                    )
                })
                .collect(),
        );
        let commitment = MergeMiningCommitment {
            root: [0x33; 32],
            height: 2,
            salt: 7,
        };
        let mut share = TestShareBlockBuilder::new().build();
        share.header.miner_address = ShareOwner::CashP2pkh([0x22; 20]);
        share.header.bitcoin_height = 702;
        share.header.bch_coinbase = Some(BchCoinbase {
            prefix: Builder::new()
                .push_int(702)
                .push_slice(b"miner")
                .into_bytes(),
            merge_mining: commitment,
        });
        let every_payee_direct = build_pplns_outputs(
            312_500_000,
            &weights,
            &None,
            None,
            &None,
            None,
            bch_split_for_commitment(&MergeMiningCommitment::empty()),
        )
        .unwrap();
        let coinbase = build_declared_coinbase(
            &every_payee_direct,
            702,
            ShareCommitment::from_share_block(&share).hash(),
            &[0u8; EXTRANONCE1_SIZE + EXTRANONCE2_SIZE],
            share.header.bch_coinbase.as_ref().unwrap(),
        )
        .unwrap();
        share.template_merkle_branches.clear();
        share.header.bitcoin_header.merkle_root =
            TxMerkleNode::from_raw_hash(coinbase.compute_txid().to_raw_hash());
        share.bitcoin_coinbase = coinbase;
        let mut window = PplnsWindow::default();
        window.expect_network().return_const(Network::Regtest);
        window
            .expect_get_weights_from_start_hash()
            .returning(move |_, _, _| Ok(weights.clone()));

        let result = validator()
            .for_chain(Chain::BitcoinCash)
            .validate_bitcoin_payout(
                &share,
                &ChainStoreHandle::default(),
                Arc::new(RwLock::new(window)),
            );

        assert!(every_payee_direct.tree.is_none());
        assert_eq!(result.unwrap_err().kind(), FailureKind::Consensus);
    }

    /// A no-token share with the same 120 payees pays every one directly,
    /// and the validator agrees.
    #[test]
    fn a_no_token_share_with_the_same_payees_pays_every_one_directly() {
        let weights = PplnsWeights::without_levels(
            (1..=120u8)
                .map(|byte| {
                    (
                        PayoutAddress::from(Address::p2pkh(
                            PubkeyHash::from_byte_array([byte; 20]),
                            Network::Regtest,
                        )),
                        u128::from(byte) * 1_000,
                    )
                })
                .collect(),
        );
        let mut share = TestShareBlockBuilder::new().build();
        share.header.miner_address = ShareOwner::CashP2pkh([0x22; 20]);
        share.header.bitcoin_height = 702;
        share.header.bch_coinbase = Some(BchCoinbase {
            prefix: Builder::new()
                .push_int(702)
                .push_slice(b"miner")
                .into_bytes(),
            merge_mining: MergeMiningCommitment::empty(),
        });
        let producer_payouts = build_pplns_outputs(
            312_500_000,
            &weights,
            &None,
            None,
            &None,
            None,
            bch_split_for_commitment(&MergeMiningCommitment::empty()),
        )
        .unwrap();
        let coinbase = build_declared_coinbase(
            &producer_payouts,
            702,
            ShareCommitment::from_share_block(&share).hash(),
            &[0u8; EXTRANONCE1_SIZE + EXTRANONCE2_SIZE],
            share.header.bch_coinbase.as_ref().unwrap(),
        )
        .unwrap();
        share.template_merkle_branches.clear();
        share.header.bitcoin_header.merkle_root =
            TxMerkleNode::from_raw_hash(coinbase.compute_txid().to_raw_hash());
        share.bitcoin_coinbase = coinbase;
        let mut window = PplnsWindow::default();
        window.expect_network().return_const(Network::Regtest);
        window
            .expect_get_weights_from_start_hash()
            .returning(move |_, _, _| Ok(weights.clone()));

        let result = validator()
            .for_chain(Chain::BitcoinCash)
            .validate_bitcoin_payout(
                &share,
                &ChainStoreHandle::default(),
                Arc::new(RwLock::new(window)),
            );

        assert!(result.is_ok(), "{}", result.unwrap_err());
        assert_eq!(producer_payouts.outputs.len(), 120);
        assert!(producer_payouts.tree.is_none());
    }

    #[test]
    fn test_validate_header_on_arrival_rejects_easy_target() {
        let share = TestShareBlockBuilder::new().build();
        // Default test shares use 0x1b4188f5 (genesis max target) which is
        // easier than MAX_POOL_TARGET (0x1b384bd7)
        let result = validator().validate_header_on_arrival(&share.header);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("easier than maximum pool target"),
        );
    }

    // Asserts PoW rejection, which the `sim` feature deliberately disables.
    #[cfg(not(feature = "sim"))]
    #[test]
    fn test_validate_header_on_arrival_rejects_invalid_pow() {
        let mut header = TestShareBlockBuilder::new().build().header;
        // Set bits to MAX_POOL_TARGET -- the bitcoin block hash from the
        // default test builder does not meet this target.
        header.bits = CompactTarget::from_consensus(MAX_POOL_TARGET);
        let result = validator().validate_header_on_arrival(&header);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("does not meet declared target"),
        );
    }

    #[test]
    fn test_validate_header_on_arrival_rejects_too_many_uncles() {
        let mut header = TestShareBlockBuilder::new().build().header;
        header.bits = CompactTarget::from_consensus(MAX_POOL_TARGET);
        header.uncles = vec![BlockHash::all_zeros(); MAX_UNCLES + 1];
        let result = validator().validate_header_on_arrival(&header);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("Too many uncles"),);
    }

    #[test]
    fn test_validate_input_output_values_fails_when_outputs_exceed_inputs() {
        let mut chain_store_handle = ChainStoreHandle::default();

        let redeem_script = bitcoin::Script::builder()
            .push_opcode(bitcoin::opcodes::all::OP_PUSHNUM_1)
            .into_script();
        let mut script_sig_bytes = Vec::with_capacity(1 + redeem_script.len());
        script_sig_bytes.push(redeem_script.len() as u8);
        script_sig_bytes.extend_from_slice(redeem_script.as_bytes());
        let script_sig = ScriptBuf::from(script_sig_bytes);

        let spent_output = bitcoin::TxOut {
            value: bitcoin::Amount::from_sat(50_000),
            script_pubkey: redeem_script.to_p2sh(),
        };

        // Output (100_000) exceeds the input (50_000)
        let overspending_tx = bitcoin::Transaction {
            version: bitcoin::transaction::Version::ONE,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![bitcoin::TxIn {
                previous_output: bitcoin::OutPoint {
                    txid: bitcoin::Txid::all_zeros(),
                    vout: 0,
                },
                script_sig,
                sequence: bitcoin::Sequence::MAX,
                witness: bitcoin::Witness::new(),
            }],
            output: vec![bitcoin::TxOut {
                value: bitcoin::Amount::from_sat(100_000),
                script_pubkey: ScriptBuf::new(),
            }],
        };

        let spent_output_clone = spent_output.clone();
        chain_store_handle
            .expect_get_all_prevouts()
            .returning(move |_tx| Ok(vec![(0, spent_output_clone.clone())]));

        let share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .add_transaction(overspending_tx)
            .build();

        let error = validator()
            .validate_scripts_values_and_sigops(&share, &chain_store_handle)
            .unwrap_err();
        assert!(
            error.to_string().contains("outputs") && error.to_string().contains("exceed inputs"),
            "Expected output-exceeds-input error, got: {error}"
        );
    }

    #[test]
    fn test_validate_input_output_values_fails_when_total_input_exceeds_max_money() {
        let mut chain_store_handle = ChainStoreHandle::default();

        let redeem_script = bitcoin::Script::builder()
            .push_opcode(bitcoin::opcodes::all::OP_PUSHNUM_1)
            .into_script();
        let mut script_sig_bytes = Vec::with_capacity(1 + redeem_script.len());
        script_sig_bytes.push(redeem_script.len() as u8);
        script_sig_bytes.extend_from_slice(redeem_script.as_bytes());
        let script_sig = ScriptBuf::from(script_sig_bytes);

        // Two inputs each worth MAX_MONEY, so total input exceeds MAX_MONEY
        let prevout_value = Amount::MAX_MONEY;
        let spent_output_a = bitcoin::TxOut {
            value: prevout_value,
            script_pubkey: redeem_script.to_p2sh(),
        };
        let spent_output_b = bitcoin::TxOut {
            value: Amount::from_sat(1),
            script_pubkey: redeem_script.to_p2sh(),
        };

        let spending_tx = bitcoin::Transaction {
            version: bitcoin::transaction::Version::ONE,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![
                bitcoin::TxIn {
                    previous_output: bitcoin::OutPoint {
                        txid: bitcoin::Txid::all_zeros(),
                        vout: 0,
                    },
                    script_sig: script_sig.clone(),
                    sequence: bitcoin::Sequence::MAX,
                    witness: bitcoin::Witness::new(),
                },
                bitcoin::TxIn {
                    previous_output: bitcoin::OutPoint {
                        txid: bitcoin::Txid::all_zeros(),
                        vout: 1,
                    },
                    script_sig,
                    sequence: bitcoin::Sequence::MAX,
                    witness: bitcoin::Witness::new(),
                },
            ],
            output: vec![bitcoin::TxOut {
                value: bitcoin::Amount::from_sat(1_000),
                script_pubkey: ScriptBuf::new(),
            }],
        };

        let spent_output_a_clone = spent_output_a.clone();
        let spent_output_b_clone = spent_output_b.clone();
        chain_store_handle
            .expect_get_all_prevouts()
            .returning(move |_tx| {
                Ok(vec![
                    (0, spent_output_a_clone.clone()),
                    (1, spent_output_b_clone.clone()),
                ])
            });

        let share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .add_transaction(spending_tx)
            .build();

        let error = validator()
            .validate_scripts_values_and_sigops(&share, &chain_store_handle)
            .unwrap_err();
        assert!(
            error.to_string().contains("total input value")
                && error.to_string().contains("exceeds maximum"),
            "Expected MAX_MONEY input error, got: {error}"
        );
    }

    #[test]
    fn test_validate_sigop_cost_fails_when_exceeding_limit() {
        let mut chain_store_handle = ChainStoreHandle::default();

        // Build a non-coinbase transaction whose outputs contain enough
        // OP_CHECKSIG opcodes to exceed MAX_BLOCK_SIGOPS_COST.
        // Each OP_CHECKSIG in an output scriptPubKey costs 4 sigop units
        // (legacy weight). MAX_BLOCK_SIGOPS_COST = 80_000, so
        // 20_001 OP_CHECKSIGs = 80_004 cost.
        let sigop_count = (MAX_BLOCK_SIGOPS_COST / 4) + 1;
        let mut script_bytes = Vec::with_capacity(sigop_count);
        for _ in 0..sigop_count {
            script_bytes.push(bitcoin::opcodes::all::OP_CHECKSIG.to_u8());
        }
        let heavy_script = ScriptBuf::from(script_bytes);

        // Use P2SH OP_TRUE so script validation passes; the heavy sigops
        // are in the output scriptPubKey, not the spending script.
        let redeem_script = bitcoin::Script::builder()
            .push_opcode(bitcoin::opcodes::all::OP_PUSHNUM_1)
            .into_script();
        let mut script_sig_bytes = Vec::with_capacity(1 + redeem_script.len());
        script_sig_bytes.push(redeem_script.len() as u8);
        script_sig_bytes.extend_from_slice(redeem_script.as_bytes());
        let script_sig = ScriptBuf::from(script_sig_bytes);

        let spent_output = bitcoin::TxOut {
            value: bitcoin::Amount::from_sat(5_000_000_000),
            script_pubkey: redeem_script.to_p2sh(),
        };

        let heavy_tx = bitcoin::Transaction {
            version: bitcoin::transaction::Version::ONE,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![bitcoin::TxIn {
                previous_output: bitcoin::OutPoint {
                    txid: bitcoin::Txid::all_zeros(),
                    vout: 0,
                },
                script_sig,
                sequence: bitcoin::Sequence::MAX,
                witness: bitcoin::Witness::new(),
            }],
            output: vec![bitcoin::TxOut {
                value: bitcoin::Amount::from_sat(4_999_000_000),
                script_pubkey: heavy_script,
            }],
        };

        let spent_output_clone = spent_output.clone();
        chain_store_handle
            .expect_get_all_prevouts()
            .returning(move |_tx| Ok(vec![(0, spent_output_clone.clone())]));

        let share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .add_transaction(heavy_tx)
            .build();

        let error = validator()
            .validate_scripts_values_and_sigops(&share, &chain_store_handle)
            .unwrap_err();
        assert!(
            error.to_string().contains("sigop cost")
                && error.to_string().contains("exceeds maximum"),
            "Expected sigop cost exceeded error, got: {error}"
        );
    }

    #[test]
    fn test_validate_body_matches_header_rejects_share_coinbase_with_tampered_commitment() {
        let mut share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .build();

        // Flip a byte inside the 32-byte commitment hash (after the 6-byte header).
        let mut script_bytes = share.transactions[0].output[1]
            .script_pubkey
            .as_bytes()
            .to_vec();
        script_bytes[10] ^= 0xFF;
        share.transactions[0].0.output[1].script_pubkey = ScriptBuf::from(script_bytes);

        let error = validator()
            .validate_body_matches_header(&share)
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("coinbase this share's header implies"),
            "Expected share coinbase mismatch, got: {error}"
        );
    }

    #[test]
    fn test_validate_body_matches_header_rejects_share_coinbase_with_bad_bip141_header() {
        let mut share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .build();

        // Corrupt the BIP141 magic bytes in the commitment output.
        let mut script_bytes = share.transactions[0].output[1]
            .script_pubkey
            .as_bytes()
            .to_vec();
        script_bytes[2] = 0x00;
        share.transactions[0].0.output[1].script_pubkey = ScriptBuf::from(script_bytes);

        let error = validator()
            .validate_body_matches_header(&share)
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("coinbase this share's header implies"),
            "Expected share coinbase mismatch, got: {error}"
        );
    }

    #[test]
    fn test_validate_body_matches_header_rejects_share_coinbase_with_bad_reserved_value() {
        let mut share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .build();

        // Replace the 32-byte reserved value with a 16-byte value.
        let mut witness = bitcoin::Witness::new();
        witness.push([0u8; 16]);
        share.transactions[0].0.input[0].witness = witness;

        let error = validator()
            .validate_body_matches_header(&share)
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("coinbase this share's header implies"),
            "Expected share coinbase mismatch, got: {error}"
        );
    }

    #[test]
    fn test_validate_body_matches_header_rejects_share_coinbase_with_non_zero_commitment_value() {
        let mut share = TestShareBlockBuilder::new()
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .build();

        // Set a non-zero value on the commitment output (BIP141 requires
        // zero value so miners cannot burn funds into an unspendable output).
        share.transactions[0].0.output[1].value = bitcoin::Amount::from_sat(1);

        let error = validator()
            .validate_body_matches_header(&share)
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("coinbase this share's header implies"),
            "Expected share coinbase mismatch, got: {error}"
        );
    }

    #[test]
    fn test_is_in_pplns_zone_at_tip() {
        // Block at tip height is in PPLNS zone
        assert!(is_within_payout_depth(
            ChainDepths::BITCOIN,
            300_000,
            300_000
        ));
    }

    #[test]
    fn test_is_in_pplns_zone_within_pplns_depth() {
        // Block just inside PPLNS zone
        let tip = 300_000u32;
        let pplns_boundary = tip - ChainDepths::BITCOIN.payout_depth as u32;
        assert!(is_within_payout_depth(
            ChainDepths::BITCOIN,
            pplns_boundary + 1,
            tip
        ));
    }

    #[test]
    fn test_is_in_pplns_zone_at_boundary_is_prune_zone() {
        // Block exactly at boundary is NOT in PPLNS zone (prune zone)
        let tip = 300_000u32;
        let pplns_boundary = tip - ChainDepths::BITCOIN.payout_depth as u32;
        assert!(!is_within_payout_depth(
            ChainDepths::BITCOIN,
            pplns_boundary,
            tip
        ));
    }

    #[test]
    fn test_is_in_pplns_zone_below_boundary_is_prune_zone() {
        let tip = 300_000u32;
        let pplns_boundary = tip - ChainDepths::BITCOIN.payout_depth as u32;
        assert!(!is_within_payout_depth(
            ChainDepths::BITCOIN,
            pplns_boundary - 1,
            tip
        ));
    }

    #[test]
    fn test_is_in_pplns_zone_short_chain() {
        // Chain shorter than PPLNS depth: all blocks are in PPLNS zone
        assert!(is_within_payout_depth(ChainDepths::BITCOIN, 1, 100));
        assert!(is_within_payout_depth(ChainDepths::BITCOIN, 50, 100));
    }

    #[test]
    fn test_is_in_pplns_zone_height_zero() {
        // Height 0 with any tip is NOT in PPLNS zone (0 > anything is false)
        assert!(!is_within_payout_depth(ChainDepths::BITCOIN, 0, 0));
        assert!(!is_within_payout_depth(ChainDepths::BITCOIN, 0, 300_000));
    }

    #[test]
    fn test_check_pplns_zone_defaults_to_pplns_when_metadata_not_found() {
        // Locally mined or recently received blocks may not have
        // metadata stored yet. check_pplns_zone should default to
        // PPLNS zone (full validation) rather than returning an error.
        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_get_block_metadata()
            .returning(|_| Err(StoreError::NotFound("not found".into())));

        let blockhash = TestShareBlockBuilder::new().build().block_hash();
        let result = check_pplns_zone(&blockhash, &chain_store_handle, ChainDepths::BITCOIN);

        assert!(result.is_ok());
        assert!(
            result.unwrap(),
            "Expected PPLNS zone (true) for missing metadata"
        );
    }

    #[test]
    fn test_check_pplns_zone_defaults_to_pplns_when_height_is_none() {
        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_get_block_metadata()
            .returning(|_| {
                Ok(BlockMetadata {
                    expected_height: None,
                    chain_work: Work::from_hex("0x00").unwrap(),
                    status: Status::HeaderValid,
                    chain: ChainMembership::Candidate,
                })
            });

        let blockhash = TestShareBlockBuilder::new().build().block_hash();
        let result = check_pplns_zone(&blockhash, &chain_store_handle, ChainDepths::BITCOIN);

        assert!(result.is_ok());
        assert!(
            result.unwrap(),
            "Expected PPLNS zone (true) for missing height"
        );
    }

    #[test]
    fn test_check_pplns_zone_propagates_real_store_errors() {
        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_get_block_metadata()
            .returning(|_| Err(StoreError::Database("disk failure".into())));

        let blockhash = TestShareBlockBuilder::new().build().block_hash();
        let result = check_pplns_zone(&blockhash, &chain_store_handle, ChainDepths::BITCOIN);

        assert!(result.is_err());
        assert!(
            result.unwrap_err().contains("disk failure"),
            "Expected database error to propagate"
        );
    }

    #[test]
    fn test_checked_bitcoin_payout_pays_paying_share_alone_on_pays_no_entry() {
        let miner_payout = PayoutAddress::from(Address::p2pkh(
            PubkeyHash::from_byte_array([0x41; 20]),
            Network::Regtest,
        ));
        let donation = example_donation_address(BitcoinCashNetwork::Regtest);
        let fee = PayoutAddress::from(Address::p2pkh(
            PubkeyHash::from_byte_array([0x42; 20]),
            Network::Regtest,
        ));
        let mut base = TestShareBlockBuilder::new().miner_pubkey(PUBKEY_G).build();
        base.header.miner_address = ShareOwner::CashP2pkh([0x41; 20]);
        base.header.miner_bitcoin_address = miner_payout;
        base.header.donation_address = Some(donation);
        base.header.donation = Some(100);
        base.header.fee_address = Some(fee);
        base.header.fee = Some(100);
        base.header.bitcoin_height = 200;
        let alone = paying_share_alone_weights_for_header(&base.header).unwrap();
        let share = build_test_share_paying(base, &alone, 5_000_000_000, None);

        let anchor = share.header.prev_share_blockhash;
        let bch_prev = share.header.bitcoin_header.prev_blockhash;
        let mut mock_window = PplnsWindow::default();
        mock_window.expect_network().return_const(Network::Regtest);
        mock_window
            .expect_get_weights_from_start_hash()
            .returning(move |_, _, _| Err(WindowError::PaysNoEntry { anchor, bch_prev }));

        let result = validator()
            .for_chain(Chain::BitcoinCash)
            .validate_bitcoin_payout(
                &share,
                &ChainStoreHandle::default(),
                Arc::new(RwLock::new(mock_window)),
            );
        assert!(result.is_ok(), "Expected Ok, got: {:?}", result.err());
    }

    #[test]
    fn test_checked_bitcoin_payout_rejects_genesis_key_on_pays_no_entry() {
        let miner_payout = PayoutAddress::from(Address::p2pkh(
            PubkeyHash::from_byte_array([0x41; 20]),
            Network::Regtest,
        ));
        let mut base = TestShareBlockBuilder::new().miner_pubkey(PUBKEY_G).build();
        base.header.miner_address = ShareOwner::CashP2pkh([0x41; 20]);
        base.header.miner_bitcoin_address = miner_payout;
        base.header.bitcoin_height = 200;
        let genesis_key = bch_genesis::build(BchShareNetwork::Regtest)
            .unwrap()
            .header
            .miner_bitcoin_address;
        let genesis_weights =
            PplnsWeights::without_levels(HashMap::from([(genesis_key, 1_000u128)]));
        let share = build_test_share_paying(base, &genesis_weights, 5_000_000_000, None);

        let anchor = share.header.prev_share_blockhash;
        let bch_prev = share.header.bitcoin_header.prev_blockhash;
        let mut mock_window = PplnsWindow::default();
        mock_window.expect_network().return_const(Network::Regtest);
        mock_window
            .expect_get_weights_from_start_hash()
            .returning(move |_, _, _| Err(WindowError::PaysNoEntry { anchor, bch_prev }));

        let error = validator()
            .for_chain(Chain::BitcoinCash)
            .validate_bitcoin_payout(
                &share,
                &ChainStoreHandle::default(),
                Arc::new(RwLock::new(mock_window)),
            )
            .unwrap_err();
        assert_eq!(error.kind(), FailureKind::Consensus);
    }
}
