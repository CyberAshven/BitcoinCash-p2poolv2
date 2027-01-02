// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::block_template::{BlockTemplate, parse_flags};
#[cfg(test)]
use super::coinbase::build_bitcoin_coinbase_transaction;
use super::coinbase::{
    EXTRANONCE_SEPARATOR, LOCKTIME_LENGTH, SHA256_BLOCK_SIZE, build_coinbase,
    check_bch_coinbase_limit, get_timestamp_bytes, split_coinbase,
};
use super::coinbase_tag::ShareChainId;
use super::error::WorkError;
use super::gbt::build_merkle_branches_for_template;
use super::merge_tokens::{MinerTokenJob, TokenSet};
use super::tracker::coinbase2::Coinbase2;
use super::tracker::{JobDetails, JobId, JobTracker};
use crate::accounting::CoinbasePayouts;
use crate::accounting::payout::coinbase_budget::{
    PayoutSplit, TREE_OUTPUT_BYTES, bch_split_for_commitment,
};
use crate::accounting::payout::payout_distribution::build_pplns_outputs;
use crate::accounting::payout::payout_levels::PplnsWeights;
use crate::accounting::payout::payout_tree::PayoutTree;
use crate::accounting::payout::sharechain_pplns::pplns_window::paying_share_alone_weights;
use crate::accounting::stats::metrics::HASHES_PER_DIFFICULTY;
use crate::pool_difficulty::target_to_u512;
use crate::shares::auxpow::{SplitSlot, TokenSplit};
use crate::shares::band::{BAND_CAP_UNIT, JobBand, compact_at_or_above};
use crate::shares::coinbase_limit::{CoinbaseLimit, payout_level_byte};
use crate::shares::merge_mining::MergeMiningCommitment;
use crate::shares::share_block::{ShareTransaction, encode_optional_address};
use crate::shares::share_commitment::{
    BCH_JOB_TOKEN_VERSION, ShareCommitment, append_band, append_payout_level,
    append_pool_merge_mining, append_share_version, append_weak_shares, build_commitment_prefix,
    build_commitment_suffix, commitment_digest,
};
use crate::shares::share_version::ShareVersion;
use crate::shares::transactions::coinbase::compute_witness_root;
use crate::shares::validation::BLOCK_TXS_SIZE_LIMIT;
use crate::shares::weak::{
    GENESIS_WEAK_RATIO, WEAK_BYTES, WEAK_CAP, WEAK_FILL_MAX, WeakShare, empty_weak_root,
    weak_cap_for_asking, weak_count_allowed, weak_root,
};
use crate::shares::witness_commitment::WitnessCommitment;
use crate::sim_overrides;
use crate::stratum::difficulty_adjuster::share_difficulty_ceiling;
use crate::stratum::parse_password::MINER_DONATION_STEP;
#[cfg(feature = "stratum-v1")]
use crate::stratum::util::{reverse_four_byte_chunks, to_be_hex};
use crate::utils::time_provider::{SystemTimeProvider, TimeProvider};
use bitcoin::consensus::Encodable;
use bitcoin::hashes::{self, Hash, sha256d};
use bitcoin::transaction::Version;
use bitcoin::{BlockHash, CompactTarget, ScriptBuf, Target, TxMerkleNode, WitnessMerkleNode};
use p2poolv2_config::{DEFAULT_PAYOUT_LEVEL, DEFAULT_SPEND_COST, MAX_BITCOIN_CASH_CUT};
use p2poolv2_wallet::payout_address::PayoutAddress;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::{Arc, Mutex, OnceLock};

/// Hex characters per byte.
const HEX_PER_BYTE: usize = 2;

/// Hex of the opcode starting coinbase2: the nsecs push, OP_PUSHBYTES_8.
const NSECS_PUSH_OPCODE_HEX: &str = "08";

/// Hex length of the nsecs push at the front of coinbase2: the
/// OP_PUSHBYTES_8 opcode (1 byte) and the 8-byte little-endian nsecs.
const NSECS_PUSH_HEX_LENGTH: usize = HEX_PER_BYTE * (1 + 8);

/// Hex of the commitment output's script opcodes preceding the hash:
/// OP_RETURN (0x6a) and OP_PUSHBYTES_32 (0x20).
const COMMITMENT_SCRIPT_OPCODES_HEX: &str = "6a20";

/// Hex length of the 32-byte commitment hash in the commitment output.
const COMMITMENT_HASH_HEX_LENGTH: usize = HEX_PER_BYTE * 32;

/// Hex length of the 4-byte locktime ending coinbase2, which follows the
/// commitment hash.
const LOCKTIME_HEX_LENGTH: usize = HEX_PER_BYTE * LOCKTIME_LENGTH;

/// Bytes of a merge-mining output before its root: the 8-byte value, the
/// script length, `OP_RETURN`, the push, `"CTMM"` and the version.
const MERGE_MINING_ROOT_OFFSET: usize = 8 + 1 + 1 + 1 + 4 + 1;

/// The bytes each miner's token root changes in output 0: the root, `h`
/// and the salt.
const MERGE_MINING_ROOT_FIELDS_LENGTH: usize = 32 + 1 + 4;

/// A coinbase's bytes before its scriptSig: version, the input count, the
/// null outpoint and the one-byte scriptSig length. The fixed-shape head of
/// merge-mining v2 is these, the scriptSig, the sequence and a one-byte
/// output count, so output 0 starts 47 bytes past the scriptSig's length.
const COINBASE_BYTES_BEFORE_SCRIPT_SIG: usize = 4 + 1 + 36 + 1;

/// The most submissions a second the node asks one miner for, 32: as many as
/// the shares of the whole pool carry weak shares at most, [`WEAK_FILL_MAX`]
/// each. The weak ratio follows what they carry, so once it has settled no
/// miner finds more than that at the weak difficulty.
fn most_submissions_per_second() -> f64 {
    f64::from(WEAK_FILL_MAX) / f64::from(sim_overrides::ideal_block_time())
}

/// The bytes of a commitment's root, `h` and salt, as output 0 carries them.
fn merge_mining_root_fields(commitment: &MergeMiningCommitment) -> Vec<u8> {
    let mut fields = Vec::with_capacity(MERGE_MINING_ROOT_FIELDS_LENGTH);
    fields.extend_from_slice(&commitment.root);
    fields.push(commitment.height);
    fields.extend_from_slice(&commitment.salt.to_le_bytes());
    fields
}

/// Where a miner's token root goes in coinbase2's static middle: the offset
/// of the root, `h` and salt of output 0, which the coinbase was built with
/// as `placeholder`.
///
/// Output 0 follows the coinbase's fixed-shape head
/// (`COINBASE_BYTES_BEFORE_SCRIPT_SIG`, the scriptSig, the sequence and a
/// one-byte output count). coinbase1 ends before the 12-byte extranonce,
/// and the middle starts after the nsecs push. The placeholder must sit at
/// the offset found, or every miner's root would land in the wrong bytes.
fn merge_mining_root_offset(
    coinbase: &bitcoin::Transaction,
    coinbase1: &str,
    coinbase2_middle: &[u8],
    placeholder: &MergeMiningCommitment,
) -> Result<usize, WorkError> {
    let script_sig_length = coinbase
        .input
        .first()
        .map(|input| input.script_sig.len())
        .unwrap_or_default();
    let root =
        COINBASE_BYTES_BEFORE_SCRIPT_SIG + script_sig_length + 4 + 1 + MERGE_MINING_ROOT_OFFSET;
    let middle_start = coinbase1.len() / HEX_PER_BYTE
        + super::coinbase::EXTRANONCE_SEPARATOR.len()
        + NSECS_PUSH_HEX_LENGTH / HEX_PER_BYTE;
    let offset = root.checked_sub(middle_start).ok_or_else(|| WorkError {
        message: "the merge-mining output is not in coinbase2".to_string(),
    })?;
    let expected = merge_mining_root_fields(placeholder);
    if coinbase2_middle.get(offset..offset + expected.len()) != Some(expected.as_slice()) {
        return Err(WorkError {
            message:
                "coinbase2 does not carry the merge-mining output where each miner's root goes"
                    .to_string(),
        });
    }
    Ok(offset)
}

/// Split coinbase2 around its per-miner parts -- the nsecs push at the front
/// and the commitment hash before the locktime -- into the bytes of the
/// static middle and the hex of the locktime.
///
/// Checks the layout before slicing: the nsecs push opens coinbase2, and the
/// commitment output's opcodes and `dummy_commitment_hex` sit right before the
/// locktime. A coinbase built any other way would place each miner's
/// commitment in the wrong bytes, and every share would then fail validation
/// with nothing pointing back here.
fn split_coinbase2(
    coinbase2: &str,
    dummy_commitment_hex: &str,
) -> Result<(Arc<[u8]>, String), WorkError> {
    let minimum_length = NSECS_PUSH_HEX_LENGTH
        + COMMITMENT_SCRIPT_OPCODES_HEX.len()
        + COMMITMENT_HASH_HEX_LENGTH
        + LOCKTIME_HEX_LENGTH;
    if coinbase2.len() < minimum_length {
        return Err(WorkError {
            message: format!("coinbase2 of {} hex chars is too short", coinbase2.len()),
        });
    }
    let locktime_start = coinbase2.len() - LOCKTIME_HEX_LENGTH;
    let commitment_start = locktime_start - COMMITMENT_HASH_HEX_LENGTH;
    let opcodes_start = commitment_start - COMMITMENT_SCRIPT_OPCODES_HEX.len();

    let has_expected_layout = coinbase2.starts_with(NSECS_PUSH_OPCODE_HEX)
        && &coinbase2[opcodes_start..commitment_start] == COMMITMENT_SCRIPT_OPCODES_HEX
        && &coinbase2[commitment_start..locktime_start] == dummy_commitment_hex;
    if !has_expected_layout {
        return Err(WorkError {
            message: "coinbase2 does not start with the nsecs push and end with the commitment output and locktime".to_string(),
        });
    }

    let middle =
        hex::decode(&coinbase2[NSECS_PUSH_HEX_LENGTH..commitment_start]).map_err(|error| {
            WorkError {
                message: format!("coinbase2 is not hex: {error}"),
            }
        })?;
    Ok((middle.into(), coinbase2[locktime_start..].to_string()))
}

/// Builder inputs the params do not otherwise keep, for a rebuild
/// ([`PreparedNotifyParams::rebuild_variant`]).
#[derive(Clone)]
struct RebuildInputs {
    pool_signature: Vec<u8>,
    clean_jobs: bool,
    include_merge_mining: bool,
}

/// What a job needs to be rebuilt for miners that cannot read its whole
/// coinbase (`shares::coinbase_limit`), and the params rebuilt so far.
///
/// Every miner with one limit and one donation on one template shares one
/// rebuild, however many miners connect. A miner gets one of the six limits
/// the node serves (`parse_password`) and chooses one of
/// [`MINER_DONATION_CHOICES`] donations, so a template is rebuilt at most
/// once for each pair in use. Rebuilt params carry no `CoinbaseLimits` of
/// their own.
struct CoinbaseLimits {
    inputs: RebuildInputs,
    /// Rebuilt params, by [`CoinbaseLimit::code`].
    variants: [OnceLock<Arc<PreparedNotifyParams>>; CoinbaseLimit::CODES],
}

/// Donations a miner may choose: 0 to [`MAX_BITCOIN_CASH_CUT`] in steps of
/// [`MINER_DONATION_STEP`], 21 of them.
const MINER_DONATION_CHOICES: usize = (MAX_BITCOIN_CASH_CUT / MINER_DONATION_STEP) as usize + 1;

/// What a Bitcoin Cash P2Pool job needs to be rebuilt at each donation a
/// miner may choose with `donation=`, and the params rebuilt so far.
///
/// Every miner who chooses one donation on one template shares one rebuild,
/// so a template is rebuilt at most once per choice in use, however many
/// miners connect. Rebuilt params carry no `MinerDonations` of their own.
struct MinerDonations {
    /// The node's `donation_address`, which a miner's donation pays.
    address: PayoutAddress,
    inputs: RebuildInputs,
    /// Rebuilt params, by basis points divided by [`MINER_DONATION_STEP`].
    variants: [OnceLock<Arc<PreparedNotifyParams>>; MINER_DONATION_CHOICES],
}

/// The params rebuilt for each miner when a Bitcoin Cash window paid no
/// entry, by payout script and donation ([`PayingShareAlone`]).
type AloneVariants = HashMap<(ScriptBuf, Option<u16>), Arc<PreparedNotifyParams>>;

/// Most rebuilt params one template keeps for miners when its window paid
/// no entry. A miner past it gets params rebuilt for its job and not kept,
/// so the payout scripts clients choose cannot grow a live template
/// without bound: the token and channel limits bound tokens, not these.
const MAX_PAYING_SHARE_ALONE_VARIANTS: usize = 64;

/// The most bytes a miner's own coinbase takes beyond the node's when the
/// window paid no entry and each miner's coinbase pays that miner alone
/// ([`PreparedNotifyParams::for_miner`]).
///
/// The operator's fee is a payee of both, so the miner's has at most two
/// outputs the node's has not, their payout and their donation, neither
/// larger than a P2SH32 output, as the tree output is. Both are padded to
/// whole SHA256 blocks before the share commitment, so they differ by whole
/// blocks. In every other window a miner's coinbase carries the node's own
/// payouts, whatever donation they chose, and is the node's size.
const PAYING_SHARE_ALONE_GROWTH: u64 =
    (2 * TREE_OUTPUT_BYTES).next_multiple_of(SHA256_BLOCK_SIZE) as u64;

/// How the pool's coinbase fits a Bitcoin Cash block
/// ([`PreparedNotifyParamsBuilder::bch_coinbase_fit`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CoinbaseFit {
    /// Its size in bytes.
    pub size: u64,
    /// How many bytes the block with it is over the block size limit; `None`
    /// when it fits, and for a template the pool never trims
    /// ([`BlockTemplate::bch_block_excess`]).
    pub excess: Option<u64>,
}

/// Rebuilder for a Bitcoin Cash window that paid no entry
/// (`WindowError::PaysNoEntry`): the coinbase pays only the paying share
/// itself, so miners with different payout scripts or `donation=` choices get
/// distinct coinbases cached by `(payout_script, donation)`. Rebuilt params
/// keep `pays_paying_share_alone = true` and carry no `PayingShareAlone` or
/// `MinerDonations` of their own.
///
/// `variants` keeps at most [`MAX_PAYING_SHARE_ALONE_VARIANTS`]. It is
/// locked only to read or insert one entry, never while a variant is
/// rebuilt, and no other lock is taken while it is held, so it cannot
/// deadlock. Two miners asking for the same new variant at once may both
/// build it; the first inserted is the one every miner gets.
struct PayingShareAlone {
    base_payout_address: PayoutAddress,
    base_payout_script: ScriptBuf,
    inputs: RebuildInputs,
    variants: Mutex<AloneVariants>,
}

/// The parts of a job that do not depend on whom its coinbase pays, so a
/// rebuild ([`PreparedNotifyParams::rebuild_variant`]) takes them over from
/// the params it starts from.
///
/// They are what costs most to compute: the merkle branches hash the whole
/// template and the weak root every weak share carried. When the window paid
/// no entry each miner's job is a rebuild, so computing them again there
/// would cost the node a full template's hashing for every miner.
struct SharedParts {
    merkle_branches: Vec<TxMerkleNode>,
    weak_shares: Arc<[WeakShare]>,
    weak_asking: u16,
    weak_root: sha256d::Hash,
}

impl SharedParts {
    /// The parts of the node's own params on `template`, carrying
    /// `weak_shares` of which `weak_asking` ask, or why no share can carry
    /// them ([`checked_weak_shares`]).
    fn new(
        template: &BlockTemplate,
        weak_shares: Vec<WeakShare>,
        weak_asking: u16,
    ) -> Result<Self, WorkError> {
        let merkle_branches = build_merkle_branches_for_template(template)?
            .into_iter()
            .map(TxMerkleNode::from_raw_hash)
            .collect();
        let weak_shares = checked_weak_shares(weak_shares, weak_asking)?;
        Ok(Self {
            merkle_branches,
            weak_root: weak_root(&weak_shares),
            weak_shares: weak_shares.into(),
            weak_asking,
        })
    }
}

/// Pre-serialized notify message with placeholders for per-miner fields.
///
/// coinbase1 is static (same for all miners): [height][aux_flags][EXTRANONCE_SEPARATOR]
/// coinbase2 is built per-miner:
/// [nsecs][pool_sig][sequence][outputs..][padding output][commitment output][locktime]
/// where the commitment output is `OP_RETURN OP_PUSHBYTES_32 <commitment_hash>`.
/// Only the nsecs push and the 32 commitment bytes differ between miners, and
/// both are fixed size, so the padding that block-aligns the prefix is the same
/// for every miner on a template.
///
/// The JSON template has fixed-size placeholders for job_id and the full coinbase2.
/// The commitment encoding is split into a prefix (fields before time) and a
/// suffix (fields after time), so that per-share hashing inserts a fresh 4-byte
/// timestamp between them without rebuilding the whole commitment.
///
/// A Bitcoin Cash miner who chose their own donation with `donation=` mines
/// params rebuilt at that donation instead ([`Self::for_miner`]),
/// shared by every miner who chose the same; when the window pays no entry
/// (`WindowError::PaysNoEntry`), params are rebuilt per payout script as well.
/// A miner whose `max-coinbase=` is shorter than the coinbase mines params
/// rebuilt within that limit ([`Self::for_login`]).
pub struct PreparedNotifyParams {
    /// Exact difficulty weights at this job's share-chain anchor, and on
    /// Bitcoin Cash the payout level each payee is drawn at.
    pplns_weights: Option<Arc<PplnsWeights>>,
    /// Set on a Bitcoin Cash P2Pool node's own params: how to rebuild them
    /// for a miner's own donation ([`Self::for_miner`]).
    miner_donations: Option<Box<MinerDonations>>,
    /// Set on Bitcoin Cash params that keep no coinbase limit yet and may
    /// need one: how to rebuild them within it ([`Self::for_login`]).
    coinbase_limits: Option<Box<CoinbaseLimits>>,
    /// The limit every share on these params sets on its coinbase, which
    /// `payout_split` keeps: none but on a rebuild for miners that need one.
    coinbase_limit: CoinbaseLimit,
    /// Set when the PPLNS window paid no entry (`WindowError::PaysNoEntry`):
    /// how to rebuild params paying each miner's own payout script.
    paying_share_alone: Option<Box<PayingShareAlone>>,
    /// Whether this template (or its rebuilt variant) pays only the paying
    /// share alone (`WindowError::PaysNoEntry`).
    pays_paying_share_alone: bool,
    /// How those weights become outputs: the chain's split, anchored at
    /// `prev_share_blockhash`.
    payout_split: PayoutSplit,
    /// Pre-serialized Stratum V1 `mining.notify` JSON with placeholder
    /// job_id and coinbase2.
    #[cfg(feature = "stratum-v1")]
    json_template: String,
    /// Byte offset of the 16-char job_id placeholder in json_template
    #[cfg(feature = "stratum-v1")]
    job_id_offset: usize,
    /// Byte offset of the coinbase2 placeholder in json_template
    #[cfg(feature = "stratum-v1")]
    coinbase2_offset: usize,
    /// Length of the coinbase2 placeholder in json_template
    #[cfg(feature = "stratum-v1")]
    coinbase2_placeholder_len: usize,
    /// Pre-serialized commitment fields before time:
    /// prev_share_blockhash + uncles + bits
    commitment_prefix: Vec<u8>,
    /// Pre-serialized commitment fields after time (before miner address):
    /// donation_address + donation + fee_address + fee, and on Bitcoin Cash
    /// the share version, the band of a job at the minimum and the default
    /// payout level
    commitment_suffix: Vec<u8>,
    /// Where the band starts in `commitment_suffix`, on Bitcoin Cash: a
    /// heavier job's own band, or a miner's own payout level, replaces the
    /// rest from there ([`Self::commitment_suffix_for`]). `None` on Bitcoin,
    /// which has no band and no levels.
    commitment_band_offset: Option<usize>,
    /// Previous share block hash (for building ShareCommitment struct)
    prev_share_blockhash: BlockHash,
    /// Uncle block hashes (for building ShareCommitment struct)
    uncles: Vec<BlockHash>,
    /// Share chain difficulty target (for building ShareCommitment struct):
    /// the minimum, `T_asert`, on Bitcoin Cash
    bits: CompactTarget,
    /// The band cap every share on these params carries, one step from the
    /// mining base's (`shares::band::next_band_cap`). Bitcoin Cash only.
    band_cap: u32,
    /// The share rate, in shares a second, above which a miner gets heavier
    /// shares (`stratum::work::band_policy`). `None` without an estimate of
    /// the pool's block rate, or on Bitcoin: every job is at the minimum.
    share_rate_limit: Option<f64>,
    /// The chain's target ceiling, the easiest the minimum can be: heavier
    /// jobs go no further than the room the minimum has to ease before it
    /// (`stratum::work::band_policy`). `None` leaves them uncapped by it.
    target_ceiling: Option<CompactTarget>,
    /// The pool's hashrate, in hashes a second, from its newest confirmed
    /// shares, for the node's payout level policy
    /// (`stratum::work::level_policy`). `None` without an estimate, or on
    /// Bitcoin.
    pool_hashrate: Option<f64>,
    /// Average uncles per share across the newest confirmed shares, for the
    /// per-channel longer-jobs safety cap (`stratum::sv2::longer_jobs`).
    recent_uncle_rate: Option<f64>,
    /// The payout level of a job whose miner chose none: the node's
    /// `payout_level`. Committed only on Bitcoin Cash.
    payout_level: u8,
    /// What spending one payment costs, in satoshis: the node's
    /// `spend_cost`, for a miner's `fee-tolerance=` and the level policy.
    spend_cost: u64,
    /// The weak ratio every share on these params carries, one step from the
    /// mining base's (`shares::weak::next_weak_ratio`). Bitcoin Cash only.
    weak_ratio: u32,
    /// The weak shares every share on these params carries, taken from the
    /// node's weak pool when the params were built; committed after the
    /// payout level.
    weak_shares: Arc<[WeakShare]>,
    /// How many of `weak_shares` ask for an easier weak target
    /// (`shares::weak::weak_share_asks`), committed after their count.
    weak_asking: u16,
    /// The merkle root of `weak_shares`' whole encodings
    /// (`shares::weak::weak_root`).
    weak_root: sha256d::Hash,
    /// The weak target of the mining base (`shares::weak::parent_weak_target`):
    /// a submission on a job at the minimum that meets it but not the share
    /// target becomes a weak share. `None` on Bitcoin.
    weak_target: Option<Target>,
    /// Donation address for developers
    donation_address: Option<PayoutAddress>,
    /// Donation in basis points
    donation: Option<u16>,
    /// Fee address for the pool operator
    fee_address: Option<PayoutAddress>,
    /// Fee in basis points
    fee: Option<u16>,
    /// Shared block template
    template: Arc<BlockTemplate>,
    /// Static coinbase1 hex (identical for all miners)
    coinbase1: String,
    /// Coinbase2 bytes between the nsecs push and the commitment hash bytes:
    /// [pool_sig][sequence][outputs..][padding output][commitment output header]
    /// Every job built on these params shares them ([`Coinbase2`]).
    coinbase2_middle: Arc<[u8]>,
    /// Coinbase2 hex after the commitment hash bytes: the locktime.
    coinbase2_locktime: String,
    /// Merkle branches for the template transactions (excluding coinbase).
    /// Passed through to JobDetails so validators can verify the bitcoin merkle root.
    merkle_branches: Vec<TxMerkleNode>,
    /// Share transactions every share on these params carries after its
    /// coinbase, shared with each job.
    share_transactions: Arc<[ShareTransaction]>,
    /// BIP141 witness root of `share_transactions`, committed by every
    /// miner's share commitment.
    share_witness_root: WitnessMerkleNode,
    /// The rule version and desired version every share on these params
    /// carries (`shares::share_version`).
    share_version: ShareVersion,
    /// The tokens a Bitcoin Cash P2Pool node merge-mines for its miners:
    /// each miner's job carries a root of their own leaves at output 0.
    /// `None` puts the exact empty commitment in every job.
    merge_tokens: Option<Arc<TokenSet>>,
    /// The split every miner's leaves on these params commit to: their
    /// donation, then the node's fee, each to the script the coinbase pays
    /// it to.
    merge_token_split: TokenSplit,
    /// Offset in `coinbase2_middle` of output 0's root, `h` and salt,
    /// which each miner's job replaces with their own. Set with
    /// `merge_tokens`.
    merge_mining_offset: Option<usize>,
    /// Shared payout tree behind these params' coinbase root output.
    payout_tree: Option<Arc<PayoutTree>>,
    /// The share chain ID the chain line of the coinbase tag of this node
    /// names (`stratum::work::coinbase_tag`), which the tag of a job a miner
    /// declares on these params must name too. `None` refuses every declared
    /// job.
    share_chain_id: Option<ShareChainId>,
}

impl PreparedNotifyParams {
    /// The share chain ID the coinbase tag of this node names, which a
    /// declared job must name too; `None` when none was set.
    pub(crate) fn share_chain_id(&self) -> Option<ShareChainId> {
        self.share_chain_id
    }

    /// Height of the Bitcoin Cash block a job on these params can find.
    pub fn bitcoin_height(&self) -> u32 {
        self.template.height
    }

    /// What that block pays in all, in satoshis.
    pub fn coinbase_value(&self) -> u64 {
        self.template.coinbasevalue
    }

    /// Template whose share-chain payout snapshot this job commits to.
    pub(crate) fn template(&self) -> &Arc<BlockTemplate> {
        &self.template
    }

    /// The donation, in basis points, these params pay and commit to.
    pub(crate) fn donation(&self) -> Option<u16> {
        self.donation
    }

    /// The share these params build on: the share-chain anchor of every job
    /// and Job Declaration token made from them.
    pub(crate) fn prev_share_blockhash(&self) -> BlockHash {
        self.prev_share_blockhash
    }

    /// Exact difficulty weights at [`Self::prev_share_blockhash`], with the
    /// payout levels the draw uses on Bitcoin Cash, which
    /// [`Self::declared_outputs`] splits; `None` without a PPLNS snapshot.
    pub(crate) fn pplns_weights(&self) -> Option<&PplnsWeights> {
        self.pplns_weights.as_deref()
    }

    /// Whether these params pay the paying share alone (`WindowError::PaysNoEntry`).
    pub(crate) fn pays_paying_share_alone(&self) -> bool {
        self.pays_paying_share_alone
    }

    /// The payout level of a job whose miner chose none: the node's own.
    pub(crate) fn payout_level(&self) -> u8 {
        self.payout_level
    }

    /// What spending one payment costs, in satoshis.
    pub(crate) fn spend_cost(&self) -> u64 {
        self.spend_cost
    }

    /// The pool's hashrate, in hashes a second, from its newest confirmed
    /// shares; `None` without an estimate.
    pub(crate) fn pool_hashrate(&self) -> Option<f64> {
        self.pool_hashrate
    }

    /// Average uncles per share across the newest confirmed shares; `None`
    /// without an estimate.
    pub(crate) fn recent_uncle_rate(&self) -> Option<f64> {
        self.recent_uncle_rate
    }

    /// The params a miner mines when their login chose a donation of
    /// `donation` basis points (a step of 0.5% from 0 to 10%) or when a
    /// Bitcoin Cash window paid no entry (`WindowError::PaysNoEntry`) so the
    /// coinbase must pay `payout_address` alone.
    ///
    /// `Ok(None)` means these params already match both the miner's donation
    /// and (when paying the paying share alone) payout script. Any other
    /// choice gets rebuilt params shared by every miner with the same choice
    /// and payout script. When the window paid no entry, a template shares
    /// at most [`MAX_PAYING_SHARE_ALONE_VARIANTS`] of them; past that, each
    /// call rebuilds params for its caller alone.
    ///
    /// A miner's donation pays the node's `donation_address`. Only the params
    /// of a Bitcoin Cash P2Pool node with that address set can be rebuilt for
    /// it; others, and params that are themselves a rebuild, refuse any other
    /// choice.
    pub(crate) fn for_miner(
        &self,
        donation: Option<u16>,
        payout_address: Option<&PayoutAddress>,
    ) -> Result<Option<Arc<PreparedNotifyParams>>, WorkError> {
        if let Some(basis_points) = donation
            && (basis_points > MAX_BITCOIN_CASH_CUT
                || !basis_points.is_multiple_of(MINER_DONATION_STEP))
        {
            return Err(WorkError {
                message: format!(
                    "A miner's donation of {basis_points} basis points is not a step of 0.5% from 0 to 10%"
                ),
            });
        }
        let donation_differs =
            donation.is_some_and(|basis_points| basis_points != self.donation.unwrap_or(0));
        if donation_differs && self.miner_donations.is_none() {
            return Err(WorkError {
                message: "This node cannot pay a miner's own donation: that needs a Bitcoin Cash \
                          node in P2Pool mode with donation_address set"
                    .to_string(),
            });
        }

        if let Some(alone) = self.paying_share_alone.as_deref() {
            let payout_differs = payout_address
                .is_some_and(|address| address.script_pubkey() != alone.base_payout_script);
            if !donation_differs && !payout_differs {
                return Ok(None);
            }
            let effective_payout = payout_address.unwrap_or(&alone.base_payout_address);
            let (donation_address, effective_donation) = if donation_differs {
                let basis_points = donation.expect("checked above");
                match basis_points {
                    0 => (None, None),
                    basis_points => (
                        Some(
                            self.miner_donations
                                .as_deref()
                                .expect("checked above")
                                .address
                                .clone(),
                        ),
                        Some(basis_points),
                    ),
                }
            } else {
                (self.donation_address.clone(), self.donation)
            };
            let cache_key = (effective_payout.script_pubkey(), effective_donation);
            if let Some(cached) = alone
                .variants
                .lock()
                .expect("paying share alone variants lock")
                .get(&cache_key)
                .cloned()
            {
                return Ok(Some(cached));
            }
            let weights = Arc::new(
                paying_share_alone_weights(
                    effective_payout,
                    donation_address.as_ref(),
                    effective_donation,
                    self.fee_address.as_ref(),
                    self.fee,
                )
                .map_err(|message| WorkError {
                    message: message.to_string(),
                })?,
            );
            let rebuilt = Arc::new(self.rebuild_variant(
                &alone.inputs,
                weights,
                donation_address,
                effective_donation,
                self.coinbase_limit,
            )?);
            let mut variants = alone
                .variants
                .lock()
                .expect("paying share alone variants lock");
            let kept = variants.len();
            let variant = match variants.entry(cache_key) {
                Entry::Occupied(cached) => Arc::clone(cached.get()),
                Entry::Vacant(slot) if kept < MAX_PAYING_SHARE_ALONE_VARIANTS => {
                    Arc::clone(slot.insert(rebuilt))
                }
                Entry::Vacant(_) => rebuilt,
            };
            return Ok(Some(variant));
        }

        if !donation_differs {
            return Ok(None);
        }
        let basis_points = donation.expect("checked above");
        let miner_donations = self.miner_donations.as_deref().expect("checked above");
        let slot = &miner_donations.variants[usize::from(basis_points / MINER_DONATION_STEP)];
        if let Some(rebuilt) = slot.get() {
            return Ok(Some(Arc::clone(rebuilt)));
        }
        let weights = self.pplns_weights.as_ref().ok_or_else(|| WorkError {
            message: "PPLNS snapshot is unavailable for a miner's donation".into(),
        })?;
        let (donation_address, donation) = match basis_points {
            0 => (None, None),
            basis_points => (Some(miner_donations.address.clone()), Some(basis_points)),
        };
        // Two miners choosing a new donation at once may both build; the
        // first stored is the one every miner gets.
        let rebuilt = Arc::new(self.rebuild_variant(
            &miner_donations.inputs,
            Arc::clone(weights),
            donation_address,
            donation,
            self.coinbase_limit,
        )?);
        Ok(Some(Arc::clone(slot.get_or_init(|| rebuilt))))
    }

    /// The params of a job the pool builds for a miner whose login chose
    /// `donation` and `coinbase_limit`: [`Self::for_miner`], rebuilt within
    /// the limit when the coinbase is longer than that.
    ///
    /// `Ok(None)` means these params are the miner's. A share sets a limit
    /// only when it needs one, so while the payout list is short every miner
    /// shares the same jobs.
    pub(crate) fn for_login(
        &self,
        donation: Option<u16>,
        payout_address: Option<&PayoutAddress>,
        coinbase_limit: CoinbaseLimit,
    ) -> Result<Option<Arc<PreparedNotifyParams>>, WorkError> {
        let own = self.for_miner(donation, payout_address)?;
        if !own.as_deref().unwrap_or(self).outgrows(coinbase_limit) {
            return Ok(own);
        }
        self.within_limit(own, coinbase_limit)
    }

    /// [`Self::for_login`] for a job the miner declares, always within its
    /// limit. The payout list follows the revenue of the miner's own block,
    /// which the node does not know yet, so a list that fits now may not fit
    /// the declared job.
    pub(crate) fn for_declaration(
        &self,
        donation: Option<u16>,
        payout_address: Option<&PayoutAddress>,
        coinbase_limit: CoinbaseLimit,
    ) -> Result<Option<Arc<PreparedNotifyParams>>, WorkError> {
        let own = self.for_miner(donation, payout_address)?;
        if coinbase_limit.is_none() {
            return Ok(own);
        }
        self.within_limit(own, coinbase_limit)
    }

    /// `own`, or these params when it is `None`, rebuilt within
    /// `coinbase_limit`. Params without [`Self::coinbase_limits`] stay as
    /// they are.
    fn within_limit(
        &self,
        own: Option<Arc<PreparedNotifyParams>>,
        coinbase_limit: CoinbaseLimit,
    ) -> Result<Option<Arc<PreparedNotifyParams>>, WorkError> {
        let params = own.as_deref().unwrap_or(self);
        let (Some(limits), Some(weights)) = (&params.coinbase_limits, &params.pplns_weights) else {
            return Ok(own);
        };
        let slot = &limits.variants[usize::from(coinbase_limit.code())];
        if let Some(rebuilt) = slot.get() {
            return Ok(Some(Arc::clone(rebuilt)));
        }
        // Two miners asking for a new limit at once may both build; the first
        // stored is the one every miner gets.
        let rebuilt = Arc::new(params.rebuild_variant(
            &limits.inputs,
            Arc::clone(weights),
            params.donation_address.clone(),
            params.donation,
            coinbase_limit,
        )?);
        Ok(Some(Arc::clone(slot.get_or_init(|| rebuilt))))
    }

    /// Whether the coinbase of a job on these params is longer than
    /// `coinbase_limit`, which no coinbase is when that is none.
    pub(crate) fn outgrows(&self, coinbase_limit: CoinbaseLimit) -> bool {
        coinbase_limit
            .bytes()
            .is_some_and(|bytes| self.coinbase_size() > bytes)
    }

    /// Bytes of the coinbase a miner's job on these params has.
    pub(crate) fn coinbase_size(&self) -> usize {
        let (prefix, suffix) = self.coinbase_part_lengths();
        prefix + EXTRANONCE_SEPARATOR.len() + suffix
    }

    /// These params built again with `weights`, `donation_address`,
    /// `donation` and `coinbase_limit`, through the same builder as the node's own. What does not
    /// depend on whom the coinbase pays is taken over, not computed again
    /// ([`SharedParts`]).
    fn rebuild_variant(
        &self,
        inputs: &RebuildInputs,
        weights: Arc<PplnsWeights>,
        donation_address: Option<PayoutAddress>,
        donation: Option<u16>,
        coinbase_limit: CoinbaseLimit,
    ) -> Result<PreparedNotifyParams, WorkError> {
        let payout_split = self.payout_split.within(coinbase_limit);
        let payouts = build_pplns_outputs(
            self.template.coinbasevalue,
            &weights,
            &donation_address,
            donation,
            &self.fee_address,
            self.fee,
            payout_split,
        )
        .map_err(|error| WorkError {
            message: error.to_string(),
        })?;
        let mut builder = PreparedNotifyParamsBuilder::new(
            Arc::clone(&self.template),
            payouts,
            &inputs.pool_signature,
            inputs.clean_jobs,
        )
        .payout_split(payout_split)
        .coinbase_limit(coinbase_limit)
        .prev_share_blockhash(self.prev_share_blockhash)
        .uncles(self.uncles.clone())
        .bits(self.bits)
        .donation_address(donation_address)
        .donation(donation)
        .fee_address(self.fee_address.clone())
        .fee(self.fee)
        .include_merge_mining(inputs.include_merge_mining)
        .merge_tokens(self.merge_tokens.clone())
        .share_version(self.share_version)
        .band_cap(self.band_cap)
        .share_rate_limit(self.share_rate_limit)
        .target_ceiling(self.target_ceiling)
        .pool_hashrate(self.pool_hashrate)
        .recent_uncle_rate(self.recent_uncle_rate)
        .payout_level(self.payout_level)
        .spend_cost(self.spend_cost)
        .weak_target(self.weak_target)
        .share_chain_id(self.share_chain_id)
        .share_transactions(self.share_transactions.to_vec());
        builder.weak_ratio = self.weak_ratio;
        builder.shared_parts = Some(SharedParts {
            merkle_branches: self.merkle_branches.clone(),
            weak_shares: Arc::clone(&self.weak_shares),
            weak_asking: self.weak_asking,
            weak_root: self.weak_root,
        });
        builder.pplns_weights = Some(weights);
        builder.pays_paying_share_alone = self.pays_paying_share_alone;
        builder.build()
    }

    /// The leaves of the miner paid to `miner_bitcoin_address` on these
    /// params: each binds their payout script, with these params' donation
    /// and fee in its split. `None` without tokens or without a payout.
    pub(crate) fn miner_token_job(
        &self,
        miner_bitcoin_address: Option<&PayoutAddress>,
    ) -> Option<MinerTokenJob> {
        let tokens = self.merge_tokens.as_ref()?;
        let address = miner_bitcoin_address?;
        Some(tokens.miner_job(address.script_pubkey().as_bytes(), self.merge_token_split))
    }

    /// [`Self::mining_job_token_at_level`] at the node's own payout level.
    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn mining_job_token(
        &self,
        nonce: [u8; 32],
        time: u32,
    ) -> Result<Vec<u8>, WorkError> {
        self.mining_job_token_at_level(nonce, time, self.payout_level)
    }

    /// Versioned BCH job terms, preceded by an unpredictable connection nonce.
    ///
    /// The terms are the template's own: a declared job's share is at the
    /// minimum, its bits, carries the template's band cap and weak ratio,
    /// carries no weak shares and wants its own bits, so it asks for no
    /// easier weak target. Its payout level is `payout_level`, the one the
    /// token's identity chose or the node's own, and its coinbase limit that
    /// of these params.
    pub(crate) fn mining_job_token_at_level(
        &self,
        nonce: [u8; 32],
        time: u32,
        payout_level: u8,
    ) -> Result<Vec<u8>, WorkError> {
        let mut token = Vec::with_capacity(255);
        token.push(BCH_JOB_TOKEN_VERSION);
        token.extend_from_slice(&nonce);
        token.extend_from_slice(&self.commitment_prefix);
        time.consensus_encode(&mut token).expect("vector writer");
        encode_optional_address(&self.donation_address, &mut token).expect("vector writer");
        self.donation
            .unwrap_or(0)
            .consensus_encode(&mut token)
            .expect("vector writer");
        encode_optional_address(&self.fee_address, &mut token).expect("vector writer");
        self.fee
            .unwrap_or(0)
            .consensus_encode(&mut token)
            .expect("vector writer");
        self.share_version
            .consensus_encode(&mut token)
            .expect("vector writer");
        self.band_cap
            .consensus_encode(&mut token)
            .expect("vector writer");
        token.push(payout_level_byte(payout_level, self.coinbase_limit));
        self.weak_ratio
            .consensus_encode(&mut token)
            .expect("vector writer");
        if token.len() > 255 {
            return Err(WorkError {
                message: "BCH job terms exceed the SV2 token budget".into(),
            });
        }
        Ok(token)
    }

    /// Recompute payouts when a declared transaction set changes fee revenue.
    ///
    /// Splits by the rule the validator applies to the declared coinbase: on
    /// Bitcoin Cash the hybrid payout at the limit `merge_mining` sets (the
    /// token share's when it names tokens, BCH's transaction limit when it is
    /// the exact empty commitment) or the lower one of these params, so the validator rebuilds the same
    /// outputs and tree for the declared value.
    pub(crate) fn declared_outputs(
        &self,
        value: u64,
        merge_mining: &MergeMiningCommitment,
    ) -> Result<CoinbasePayouts, WorkError> {
        let weights = self.pplns_weights.as_ref().ok_or_else(|| WorkError {
            message: "PPLNS snapshot is unavailable for declared work".into(),
        })?;
        build_pplns_outputs(
            value,
            weights,
            &self.donation_address,
            self.donation,
            &self.fee_address,
            self.fee,
            self.declared_split(merge_mining),
        )
        .map_err(|error| WorkError {
            message: error.to_string(),
        })
    }

    /// Recompute payouts for a declared transaction set for `miner_address`.
    /// When the template pays the paying share alone (`WindowError::PaysNoEntry`),
    /// uses `miner_address` with these params' donation and fee cuts instead of
    /// the cached node-address snapshot.
    pub(crate) fn declared_outputs_for_miner(
        &self,
        value: u64,
        merge_mining: &MergeMiningCommitment,
        miner_address: &PayoutAddress,
    ) -> Result<CoinbasePayouts, WorkError> {
        if !self.pays_paying_share_alone {
            return self.declared_outputs(value, merge_mining);
        }
        let weights = paying_share_alone_weights(
            miner_address,
            self.donation_address.as_ref(),
            self.donation,
            self.fee_address.as_ref(),
            self.fee,
        )
        .map_err(|message| WorkError {
            message: message.to_string(),
        })?;
        build_pplns_outputs(
            value,
            &weights,
            &self.donation_address,
            self.donation,
            &self.fee_address,
            self.fee,
            self.declared_split(merge_mining),
        )
        .map_err(|error| WorkError {
            message: error.to_string(),
        })
    }

    /// The split a declared coinbase carrying `merge_mining` follows: this
    /// chain's, at the limit the commitment sets or the lower one of these
    /// params.
    pub(crate) fn declared_split(&self, merge_mining: &MergeMiningCommitment) -> PayoutSplit {
        match self.payout_split {
            PayoutSplit::EveryPayee => PayoutSplit::EveryPayee,
            PayoutSplit::BchHybrid { .. } => {
                bch_split_for_commitment(merge_mining).within(self.coinbase_limit)
            }
        }
    }

    /// The ASERT-computed pool target for shares built on these params: the
    /// minimum on Bitcoin Cash, where a heavier job's shares are harder.
    pub fn bits(&self) -> bitcoin::CompactTarget {
        self.bits
    }

    /// The band cap every share on these params carries.
    pub(crate) fn band_cap(&self) -> u32 {
        self.band_cap
    }

    /// The share rate, in shares a second, above which a miner gets heavier
    /// shares; `None` when every job is at the minimum.
    pub(crate) fn share_rate_limit(&self) -> Option<f64> {
        self.share_rate_limit
    }

    /// The chain's target ceiling, which bounds how heavy a job gets;
    /// `None` when it does not.
    pub(crate) fn target_ceiling(&self) -> Option<CompactTarget> {
        self.target_ceiling
    }

    /// The band of a job at the minimum: its bits are the minimum, and it
    /// wants nothing harder.
    pub(crate) fn minimum_job_band(&self) -> JobBand {
        JobBand {
            bits: self.bits,
            wanted_bits: self.bits,
        }
    }

    /// `bits` as a share's band field holds it: itself on Bitcoin Cash, zero
    /// on Bitcoin, whose shares carry no band.
    fn band_bits(&self, bits: CompactTarget) -> CompactTarget {
        if self.commitment_band_offset.is_some() {
            bits
        } else {
            CompactTarget::default()
        }
    }

    /// The band cap a share on these params commits: zero on Bitcoin.
    fn commitment_band_cap(&self) -> u32 {
        if self.commitment_band_offset.is_some() {
            self.band_cap
        } else {
            0
        }
    }

    /// The commitment suffix of a job whose shares carry `job_band` and
    /// `payout_level`: the shared suffix up to its band, then that job's band
    /// and level and the weak shares every job on these params carries.
    /// `None` on Bitcoin, which has none of them.
    fn commitment_suffix_for(&self, job_band: JobBand, payout_level: u8) -> Option<Vec<u8>> {
        let band_offset = self.commitment_band_offset?;
        let mut suffix = Vec::with_capacity(self.commitment_suffix.len());
        suffix.extend_from_slice(&self.commitment_suffix[..band_offset]);
        append_band(&mut suffix, job_band.wanted_bits, self.band_cap, self.bits);
        append_payout_level(&mut suffix, payout_level, self.coinbase_limit);
        append_weak_shares(
            &mut suffix,
            self.weak_ratio,
            self.weak_shares.len() as u16,
            self.weak_asking,
            self.weak_root,
        );
        Some(suffix)
    }

    /// The weak ratio, count, number asking and root a share on these params
    /// commits: zero on Bitcoin, whose shares carry no weak shares.
    fn commitment_weak_shares(&self) -> (u32, u16, u16, sha256d::Hash) {
        if self.commitment_band_offset.is_some() {
            (
                self.weak_ratio,
                self.weak_shares.len() as u16,
                self.weak_asking,
                self.weak_root,
            )
        } else {
            (0, 0, 0, empty_weak_root())
        }
    }

    /// The weak ratio every share on these params carries. Read by the sim's
    /// emitter for its stats.
    #[cfg_attr(not(feature = "sim"), allow(dead_code))]
    pub(crate) fn weak_ratio(&self) -> u32 {
        self.weak_ratio
    }

    /// How many weak shares every share on these params carries, and how many
    /// of those ask for an easier weak target. Read by the sim's emitter for
    /// its stats.
    #[cfg_attr(not(feature = "sim"), allow(dead_code))]
    pub(crate) fn weak_counts(&self) -> (usize, u16) {
        (self.weak_shares.len(), self.weak_asking)
    }

    /// The weak target of the mining base: what a weak share on a job at the
    /// minimum on these params must meet. `None` on Bitcoin. Read by the
    /// node's default that asks for an easier one
    /// (`stratum::work::band_policy`) and by the sim's emitter; stratum reads
    /// it through each job (`JobDetails::weak_target`).
    pub(crate) fn weak_target(&self) -> Option<Target> {
        self.weak_target
    }

    /// The weak target of a job with `job_bits` on these params. Only a job
    /// at the minimum makes weak shares (rule 1 of part 3), including a
    /// heavier miner's that the band cap holds at the minimum.
    fn job_weak_target(&self, job_bits: CompactTarget) -> Option<Target> {
        self.weak_target.filter(|_| job_bits == self.bits)
    }

    /// The highest difficulty a session may mine a job with `job_band` on
    /// these params at: the one from which its miner is paid for its hashes.
    /// A miner hands in only what meets its session difficulty, so above it
    /// the miner loses part of its pay.
    ///
    /// A job heavier than the minimum pays for full shares alone, from its
    /// own share difficulty. A job at the minimum pays for every weak share,
    /// and for a full share no more than for a weak one: from the weak
    /// difficulty, or, for a miner that would hand in more than
    /// [`most_submissions_per_second`] there, from the first whole difficulty
    /// where it does not, and never above the share difficulty.
    ///
    /// `miner_hashrate` is `None` while the node does not know the miner
    /// (`Session::settled_hashrate`). Such a miner is held at the share
    /// difficulty: a big device at the weak difficulty would flood the node
    /// until vardiff could raise it.
    pub(crate) fn session_ceiling_difficulty(
        &self,
        job_band: Option<JobBand>,
        miner_hashrate: Option<f64>,
    ) -> Option<u64> {
        let job_bits = job_band.map_or(self.bits, |band| band.bits);
        let share_difficulty = share_difficulty_ceiling(job_bits)?;
        let weak_difficulty = self.job_weak_target(job_bits).and_then(|weak_target| {
            share_difficulty_ceiling(compact_at_or_above(target_to_u512(weak_target)))
        });
        let (Some(weak_difficulty), Some(hashrate)) = (weak_difficulty, miner_hashrate) else {
            return Some(share_difficulty);
        };
        //* `as` saturates, so no hashrate wraps.
        let difficulty_at_most_submissions =
            (hashrate / HASHES_PER_DIFFICULTY / most_submissions_per_second()).ceil() as u64;
        Some(
            difficulty_at_most_submissions
                .max(weak_difficulty)
                .min(share_difficulty),
        )
    }

    /// The share transactions shares built on these params carry.
    pub fn share_transactions(&self) -> &[ShareTransaction] {
        &self.share_transactions
    }

    /// Serialized coinbase bytes before and after the miner's extranonce.
    ///
    /// The timestamp and commitment vary per miner, but their encoded lengths
    /// do not. Channels can check their wire limits before allocating a job
    /// or changing session state.
    pub(crate) fn coinbase_part_lengths(&self) -> (usize, usize) {
        (
            self.coinbase1.len() / HEX_PER_BYTE,
            self.coinbase2_middle.len()
                + (NSECS_PUSH_HEX_LENGTH
                    + COMMITMENT_HASH_HEX_LENGTH
                    + self.coinbase2_locktime.len())
                    / HEX_PER_BYTE,
        )
    }
}

#[cfg(feature = "stratum-v1")]
/// Serialize the merkle branches array as a JSON array string.
fn serialize_merkle_branches_json(branches: &[String]) -> String {
    let mut result = String::with_capacity(branches.len() * 68);
    result.push('[');
    for (index, branch) in branches.iter().enumerate() {
        if index > 0 {
            result.push(',');
        }
        result.push('"');
        result.push_str(branch);
        result.push('"');
    }
    result.push(']');
    result
}

#[cfg(feature = "stratum-v1")]
/// Build the pre-serialized JSON notify string by concatenation.
///
/// coinbase1 is static. coinbase2 gets a placeholder that is replaced per-miner.
/// Returns the JSON string, the byte offset of the job_id placeholder,
/// the byte offset of the coinbase2 placeholder, and the placeholder length.
#[allow(clippy::too_many_arguments)] // wiring constructor: each parameter is a distinct collaborator, a params struct would only move the list
fn build_json_template(
    coinbase1: &str,
    coinbase2_placeholder: &str,
    prevhash_byte_swapped: &str,
    merkle_branches: &[String],
    version_hex: &str,
    nbits: &str,
    ntime_hex: &str,
    clean_jobs: bool,
) -> (String, usize, usize, usize) {
    let estimated_capacity =
        256 + coinbase1.len() + coinbase2_placeholder.len() + merkle_branches.len() * 68;
    let mut json = String::with_capacity(estimated_capacity);

    json.push_str(r#"{"method":"mining.notify","params":[""#);
    let job_id_offset = json.len();
    json.push_str("0000000000000000"); // 16-char placeholder for job_id
    json.push_str(r#"",""#);
    json.push_str(prevhash_byte_swapped);
    json.push_str(r#"",""#);
    json.push_str(coinbase1);
    json.push_str(r#"",""#);
    let coinbase2_offset = json.len();
    let coinbase2_placeholder_len = coinbase2_placeholder.len();
    json.push_str(coinbase2_placeholder);
    json.push_str(r#"","#);
    json.push_str(&serialize_merkle_branches_json(merkle_branches));
    json.push_str(r#",""#);
    json.push_str(version_hex);
    json.push_str(r#"",""#);
    json.push_str(nbits);
    json.push_str(r#"",""#);
    json.push_str(ntime_hex);
    json.push_str(r#"","#);
    if clean_jobs {
        json.push_str("true");
    } else {
        json.push_str("false");
    }
    json.push_str("]}");

    (
        json,
        job_id_offset,
        coinbase2_offset,
        coinbase2_placeholder_len,
    )
}

/// Builder for constructing PreparedNotifyParams with pre-computed shared fields.
///
/// By serializing notify params once, we avoid needing to serialize
/// for each stratum client. Instead, we pick up the prepared notify
/// params and use the miner address to build share commitment, thus
/// the coinbase1 for each individual client.
pub(crate) struct PreparedNotifyParamsBuilder {
    pplns_weights: Option<Arc<PplnsWeights>>,
    miner_donation_address: Option<PayoutAddress>,
    paying_share_alone: Option<PayoutAddress>,
    pays_paying_share_alone: bool,
    payout_split: PayoutSplit,
    coinbase_limit: CoinbaseLimit,
    template: Arc<BlockTemplate>,
    payouts: CoinbasePayouts,
    pool_signature: Vec<u8>,
    clean_jobs: bool,
    prev_share_blockhash: BlockHash,
    uncles: Vec<BlockHash>,
    bits: CompactTarget,
    donation_address: Option<PayoutAddress>,
    donation: Option<u16>,
    fee_address: Option<PayoutAddress>,
    fee: Option<u16>,
    include_merge_mining: bool,
    merge_tokens: Option<Arc<TokenSet>>,
    share_version: ShareVersion,
    band_cap: u32,
    share_rate_limit: Option<f64>,
    target_ceiling: Option<CompactTarget>,
    pool_hashrate: Option<f64>,
    recent_uncle_rate: Option<f64>,
    payout_level: u8,
    spend_cost: u64,
    weak_ratio: u32,
    weak_shares: Vec<WeakShare>,
    weak_asking: u16,
    weak_target: Option<Target>,
    share_transactions: Vec<ShareTransaction>,
    share_chain_id: Option<ShareChainId>,
    /// Set for a rebuild: used in place of `weak_shares` and of the
    /// template's merkle branches.
    shared_parts: Option<SharedParts>,
}

impl PreparedNotifyParamsBuilder {
    /// Create a new builder with required parameters.
    pub fn new(
        template: Arc<BlockTemplate>,
        payouts: impl Into<CoinbasePayouts>,
        pool_signature: &[u8],
        clean_jobs: bool,
    ) -> Self {
        Self {
            pplns_weights: None,
            miner_donation_address: None,
            paying_share_alone: None,
            pays_paying_share_alone: false,
            payout_split: PayoutSplit::EveryPayee,
            coinbase_limit: CoinbaseLimit::NONE,
            template,
            payouts: payouts.into(),
            pool_signature: pool_signature.to_vec(),
            clean_jobs,
            prev_share_blockhash: BlockHash::all_zeros(),
            uncles: Vec::new(),
            bits: CompactTarget::from_consensus(0),
            donation_address: None,
            donation: None,
            fee_address: None,
            fee: None,
            include_merge_mining: false,
            merge_tokens: None,
            share_version: ShareVersion::CURRENT,
            band_cap: BAND_CAP_UNIT,
            share_rate_limit: None,
            target_ceiling: None,
            pool_hashrate: None,
            recent_uncle_rate: None,
            payout_level: DEFAULT_PAYOUT_LEVEL,
            spend_cost: DEFAULT_SPEND_COST,
            weak_ratio: GENESIS_WEAK_RATIO,
            weak_shares: Vec::new(),
            weak_asking: 0,
            weak_target: None,
            share_transactions: Vec::new(),
            share_chain_id: None,
            shared_parts: None,
        }
    }

    /// The share chain ID the coinbase tag in `pool_signature` names, which
    /// a job a miner declares on these params must name too. By default
    /// none, which refuses every declared job.
    pub fn share_chain_id(mut self, share_chain_id: Option<ShareChainId>) -> Self {
        self.share_chain_id = share_chain_id;
        self
    }

    /// The weak ratio every share on these params carries, one step from the
    /// mining base's (`shares::weak::next_weak_ratio`), the weak shares they
    /// carry, from the node's weak pool, and how many of those ask for an
    /// easier weak target (`shares::weak::weak_share_asks`). By default the
    /// genesis ratio, which stays put under a mining base carrying none, and
    /// no weak shares.
    ///
    /// The weak shares are the ones one share may carry, within `WEAK_CAP`
    /// and `WEAK_BYTES` ([`fit_weak_shares`]): the number asking counts
    /// exactly them, so `build` refuses a list it would have to cut.
    /// Committed only on Bitcoin Cash (`include_merge_mining`).
    pub fn weak_shares(
        mut self,
        weak_ratio: u32,
        weak_shares: Vec<WeakShare>,
        weak_asking: u16,
    ) -> Self {
        self.weak_ratio = weak_ratio;
        self.weak_shares = weak_shares;
        self.weak_asking = weak_asking;
        self
    }

    /// The mining base's weak target: a submission on a job at the minimum
    /// that meets it but not the share target becomes a weak share, and the
    /// session difficulty ceiling for such jobs follows it once the miner is
    /// known ([`PreparedNotifyParams::session_ceiling_difficulty`]). `None`,
    /// the default, makes no weak shares.
    pub fn weak_target(mut self, weak_target: Option<Target>) -> Self {
        self.weak_target = weak_target;
        self
    }

    /// Share transactions for every share on these params to carry after its
    /// coinbase, in order, already checked against the mining base (on
    /// Bitcoin Cash, `ShareTransactionPool::select_for_share`). `build` drops
    /// transactions from the end until the share fits `BLOCK_TXS_SIZE_LIMIT`
    /// with its coinbases.
    pub fn share_transactions(mut self, share_transactions: Vec<ShareTransaction>) -> Self {
        self.share_transactions = share_transactions;
        self
    }

    pub fn prev_share_blockhash(mut self, prev_share_blockhash: BlockHash) -> Self {
        self.prev_share_blockhash = prev_share_blockhash;
        self
    }

    pub fn pplns_weights(mut self, weights: Option<PplnsWeights>) -> Self {
        self.pplns_weights = weights.map(Arc::new);
        self
    }

    /// The payout level of a job whose miner chose none: the node's
    /// `payout_level`, [`DEFAULT_PAYOUT_LEVEL`] by default. Committed only on
    /// Bitcoin Cash (`include_merge_mining`).
    pub fn payout_level(mut self, payout_level: u8) -> Self {
        self.payout_level = payout_level;
        self
    }

    /// What spending one payment costs, in satoshis: the node's
    /// `spend_cost`, [`DEFAULT_SPEND_COST`] by default.
    pub fn spend_cost(mut self, spend_cost: u64) -> Self {
        self.spend_cost = spend_cost;
        self
    }

    /// The pool's hashrate, in hashes a second, for the node's payout level
    /// policy; `None`, the default, leaves every miner at its chosen level.
    pub fn pool_hashrate(mut self, pool_hashrate: Option<f64>) -> Self {
        self.pool_hashrate = pool_hashrate;
        self
    }

    /// Average uncles per share across the newest confirmed shares, for the
    /// per-channel longer-jobs safety cap.
    pub fn recent_uncle_rate(mut self, recent_uncle_rate: Option<f64>) -> Self {
        self.recent_uncle_rate = recent_uncle_rate;
        self
    }

    /// The split the job's own outputs were built with: every payee on
    /// Bitcoin, the hybrid payout at the no-token limit on Bitcoin Cash. A
    /// declared job follows the limit its commitment sets (`declared_split`).
    pub fn payout_split(mut self, payout_split: PayoutSplit) -> Self {
        self.payout_split = payout_split;
        self
    }

    /// The limit every share on these params sets on its coinbase, which
    /// `payout_split` must keep already; none by default
    /// (`shares::coinbase_limit`).
    fn coinbase_limit(mut self, coinbase_limit: CoinbaseLimit) -> Self {
        self.coinbase_limit = coinbase_limit;
        self
    }

    pub fn uncles(mut self, uncles: Vec<BlockHash>) -> Self {
        self.uncles = uncles;
        self
    }

    pub fn bits(mut self, bits: CompactTarget) -> Self {
        self.bits = bits;
        self
    }

    pub fn donation_address(mut self, donation_address: Option<PayoutAddress>) -> Self {
        self.donation_address = donation_address;
        self
    }

    pub fn donation(mut self, donation: Option<u16>) -> Self {
        self.donation = donation;
        self
    }

    pub fn fee_address(mut self, fee_address: Option<PayoutAddress>) -> Self {
        self.fee_address = fee_address;
        self
    }

    pub fn fee(mut self, fee: Option<u16>) -> Self {
        self.fee = fee;
        self
    }

    /// The rule version and desired version every share on these params
    /// carries (`shares::share_version::next_share_version`); this build's
    /// current version by default.
    pub fn share_version(mut self, share_version: ShareVersion) -> Self {
        self.share_version = share_version;
        self
    }

    /// The band cap every share on these params carries, one step from the
    /// mining base's (`shares::band::next_band_cap`); a band of one by
    /// default. Committed only on Bitcoin Cash (`include_merge_mining`).
    pub fn band_cap(mut self, band_cap: u32) -> Self {
        self.band_cap = band_cap;
        self
    }

    /// The share rate, in shares a second, above which a miner gets heavier
    /// shares (`stratum::work::band_policy`); `None`, the default, keeps
    /// every job at the minimum.
    pub fn share_rate_limit(mut self, share_rate_limit: Option<f64>) -> Self {
        self.share_rate_limit = share_rate_limit;
        self
    }

    /// The chain's target ceiling: a heavier job is at most as many times
    /// the minimum's work as the minimum is times the ceiling's
    /// (`stratum::work::band_policy`); `None`, the default, leaves heavier
    /// jobs uncapped by it.
    pub fn target_ceiling(mut self, target_ceiling: Option<CompactTarget>) -> Self {
        self.target_ceiling = target_ceiling;
        self
    }

    /// Put the exact empty merge-mining commitment at output 0 and check the
    /// final BCH block size and the share chain's coinbase limit
    /// (`check_bch_coinbase_limit`). Only Bitcoin Cash sets this.
    pub fn include_merge_mining(mut self, include_merge_mining: bool) -> Self {
        self.include_merge_mining = include_merge_mining;
        self
    }

    /// Merge-mine `merge_tokens` for every miner: each miner's job carries a
    /// root of their own leaves at output 0 instead of the empty commitment
    /// (`TokenSet::miner_job`). Needs `include_merge_mining`, and payouts
    /// and a `payout_split` at the token share's limit, which every such
    /// job's share follows.
    pub fn merge_tokens(mut self, merge_tokens: Option<Arc<TokenSet>>) -> Self {
        self.merge_tokens = merge_tokens;
        self
    }

    /// Let each miner choose their own donation to the node's
    /// `donation_address` (`PreparedNotifyParams::for_miner`).
    /// Only a Bitcoin Cash P2Pool node sets this, with the PPLNS weights the
    /// rebuilds split; `None`, the default, refuses a miner's choice.
    pub fn miner_donations(mut self, donation_address: Option<PayoutAddress>) -> Self {
        self.miner_donation_address = donation_address;
        self
    }

    /// Rebuild params per miner payout address when the Bitcoin Cash PPLNS
    /// window paid no entry (`WindowError::PaysNoEntry`), seeded from the
    /// node's own `base_payout_address`.
    pub fn paying_share_alone(mut self, base_payout_address: Option<PayoutAddress>) -> Self {
        self.pays_paying_share_alone = base_payout_address.is_some();
        self.paying_share_alone = base_payout_address;
        self
    }

    /// The commitment hash every job's coinbase is built with before each
    /// miner's own replaces it.
    fn dummy_commitment_hash() -> hashes::sha256::Hash {
        hashes::sha256::Hash::from_byte_array([0xab_u8; 32])
    }

    /// The coinbase this builder's jobs carry, with a placeholder commitment
    /// hash and nsecs, and output 0: the empty merge-mining commitment, or,
    /// when the node merge-mines tokens, their layout with a placeholder root
    /// each miner's own replaces. Every miner's coinbase is then this size.
    fn placeholder_coinbase(
        &self,
    ) -> Result<(bitcoin::Transaction, Option<MergeMiningCommitment>), WorkError> {
        let coinbaseaux = parse_flags(self.template.coinbaseaux.get("flags").cloned())?;
        let witness_commitment = self
            .template
            .default_witness_commitment
            .as_deref()
            .map(WitnessCommitment::from_hex)
            .transpose()
            .map_err(|error| WorkError {
                message: format!("Invalid witness commitment: {error}"),
            })?;
        let merge_tokens = self
            .merge_tokens
            .as_ref()
            .filter(|_| self.include_merge_mining);
        let merge_mining = self.include_merge_mining.then(|| {
            merge_tokens.map_or(MergeMiningCommitment::empty(), |tokens| {
                tokens.placeholder_commitment()
            })
        });
        if merge_tokens.is_some()
            && self.payout_split
                != PayoutSplit::for_chain(crate::config::Chain::BitcoinCash, true)
                    .within(self.coinbase_limit)
        {
            return Err(WorkError {
                message: "jobs merge-mining tokens need payouts at the token share's limit"
                    .to_string(),
            });
        }
        let coinbase = build_coinbase(
            Version::TWO,
            self.payouts.outputs.as_slice(),
            self.template.height as i64,
            coinbaseaux,
            witness_commitment.as_ref(),
            &self.pool_signature,
            Some(Self::dummy_commitment_hash()),
            0u64,
            None,
            merge_mining,
            self.payouts.tree_output().as_ref(),
        )?;
        Ok((coinbase, merge_mining))
    }

    /// How the largest coinbase a miner's job on this builder's template
    /// carries fits a Bitcoin Cash block; `None` on Bitcoin. The largest is
    /// the node's own, and [`PAYING_SHARE_ALONE_GROWTH`] more when the window
    /// paid no entry.
    pub fn bch_coinbase_fit(&self) -> Result<Option<CoinbaseFit>, WorkError> {
        if !self.include_merge_mining {
            return Ok(None);
        }
        let growth = if self.pays_paying_share_alone {
            PAYING_SHARE_ALONE_GROWTH
        } else {
            0
        };
        let (coinbase, _) = self.placeholder_coinbase()?;
        Ok(Some(CoinbaseFit {
            size: coinbase.total_size() as u64 + growth,
            excess: self.template.bch_block_excess(&coinbase, growth),
        }))
    }

    /// Build the PreparedNotifyParams by constructing the coinbase transaction
    /// with a dummy commitment hash, splitting it, and constructing the
    /// pre-serialized JSON template.
    ///
    /// coinbase1 is static (same for all miners). coinbase2 is split around its
    /// two per-miner parts -- the nsecs push at the front and the commitment
    /// hash bytes before the locktime -- into a static middle and locktime.
    pub fn build(self) -> Result<PreparedNotifyParams, WorkError> {
        let dummy_commitment_hash = Self::dummy_commitment_hash();
        let (coinbase, merge_mining) = self.placeholder_coinbase()?;
        let merge_tokens = self.merge_tokens.filter(|_| self.include_merge_mining);

        if self.include_merge_mining {
            self.template.validate_bch_block_size(&coinbase)?;
            check_bch_coinbase_limit(&coinbase, self.payout_split)?;
        }

        let share_transactions = fit_share_transactions(
            self.share_transactions,
            &coinbase,
            !self.include_merge_mining,
        );
        let share_witness_root = compute_witness_root(&share_transactions);

        let (coinbase1, coinbase2_full) = split_coinbase(&coinbase)?;

        let (coinbase2_middle, coinbase2_locktime) = split_coinbase2(
            &coinbase2_full,
            &hex::encode(dummy_commitment_hash.as_byte_array()),
        )?;
        let merge_mining_offset = match (&merge_tokens, &merge_mining) {
            (Some(_), Some(placeholder)) => Some(merge_mining_root_offset(
                &coinbase,
                &coinbase1,
                &coinbase2_middle,
                placeholder,
            )?),
            _ => None,
        };
        let merge_token_split = token_split(
            &self.donation_address,
            self.donation,
            &self.fee_address,
            self.fee,
        )?;

        let SharedParts {
            merkle_branches,
            weak_shares,
            weak_asking,
            weak_root,
        } = match self.shared_parts {
            Some(shared_parts) => shared_parts,
            None if self.include_merge_mining => {
                SharedParts::new(&self.template, self.weak_shares, self.weak_asking)?
            }
            None => SharedParts::new(&self.template, Vec::new(), 0)?,
        };
        // The Stratum V1 notify, serialized once for every miner.
        #[cfg(feature = "stratum-v1")]
        let (json_template, job_id_offset, coinbase2_offset, coinbase2_placeholder_len) = {
            let merkle_branches_hex: Vec<String> = merkle_branches
                .iter()
                .map(|branch| to_be_hex(&branch.to_string()))
                .collect();

            let prevhash_byte_swapped = reverse_four_byte_chunks(&self.template.previousblockhash)
                .map_err(|error| WorkError {
                    message: format!("Failed to reverse previous block hash: {error}"),
                })?;

            let version_hex = hex::encode(self.template.version.to_be_bytes());
            let ntime_hex = hex::encode(self.template.curtime.to_be_bytes());

            // Use a zero-filled placeholder for coinbase2 in the JSON template.
            // It will be replaced per-miner with the actual coinbase2.
            let coinbase2_placeholder = "0".repeat(coinbase2_full.len());

            build_json_template(
                &coinbase1,
                &coinbase2_placeholder,
                &prevhash_byte_swapped,
                &merkle_branches_hex,
                &version_hex,
                &self.template.bits,
                &ntime_hex,
                self.clean_jobs,
            )
        };

        let commitment_prefix =
            build_commitment_prefix(self.prev_share_blockhash, &self.uncles, self.bits);
        let mut commitment_suffix = build_commitment_suffix(
            &self.donation_address,
            self.donation,
            &self.fee_address,
            self.fee,
            share_witness_root,
        );
        // A Bitcoin Cash commitment digests the share version after the
        // shared fields, as `ShareCommitment::hash` does for a cash owner.
        if self.include_merge_mining {
            append_share_version(&mut commitment_suffix, self.share_version);
        }
        //* The band of a job at the minimum and the node's payout level follow
        //* the share version, and the weak shares follow the level; a heavier
        //* job, or a miner at another level, replaces all three from the
        //* band's offset.
        let commitment_band_offset = self.include_merge_mining.then(|| {
            let band_offset = commitment_suffix.len();
            append_band(&mut commitment_suffix, self.bits, self.band_cap, self.bits);
            append_payout_level(
                &mut commitment_suffix,
                self.payout_level,
                self.coinbase_limit,
            );
            append_weak_shares(
                &mut commitment_suffix,
                self.weak_ratio,
                weak_shares.len() as u16,
                weak_asking,
                weak_root,
            );
            band_offset
        });

        let inputs = RebuildInputs {
            pool_signature: self.pool_signature,
            clean_jobs: self.clean_jobs,
            include_merge_mining: self.include_merge_mining,
        };
        //* A coinbase that pays the paying share alone needs no limit: with a
        //* donation and a fee it has three payees at most, which fit the
        //* smallest one (`CoinbaseLimit::SMALLEST_BYTES`).
        let coinbase_limits = (self.include_merge_mining
            && self.coinbase_limit.is_none()
            && self.pplns_weights.is_some()
            && !self.pays_paying_share_alone)
            .then(|| {
                Box::new(CoinbaseLimits {
                    inputs: inputs.clone(),
                    variants: std::array::from_fn(|_| OnceLock::new()),
                })
            });

        let paying_share_alone = self.paying_share_alone.map(|base_payout_address| {
            Box::new(PayingShareAlone {
                base_payout_script: base_payout_address.script_pubkey(),
                base_payout_address,
                inputs: inputs.clone(),
                variants: Mutex::new(HashMap::with_capacity(MINER_DONATION_CHOICES)),
            })
        });

        let miner_donations = self.miner_donation_address.map(|address| {
            Box::new(MinerDonations {
                address,
                inputs,
                variants: std::array::from_fn(|_| OnceLock::new()),
            })
        });

        Ok(PreparedNotifyParams {
            pplns_weights: self.pplns_weights,
            miner_donations,
            coinbase_limits,
            coinbase_limit: self.coinbase_limit,
            paying_share_alone,
            pays_paying_share_alone: self.pays_paying_share_alone,
            payout_split: self.payout_split,
            #[cfg(feature = "stratum-v1")]
            json_template,
            #[cfg(feature = "stratum-v1")]
            job_id_offset,
            #[cfg(feature = "stratum-v1")]
            coinbase2_offset,
            #[cfg(feature = "stratum-v1")]
            coinbase2_placeholder_len,
            commitment_prefix,
            commitment_suffix,
            commitment_band_offset,
            prev_share_blockhash: self.prev_share_blockhash,
            uncles: self.uncles,
            bits: self.bits,
            band_cap: self.band_cap,
            share_rate_limit: self.share_rate_limit,
            target_ceiling: self.target_ceiling,
            pool_hashrate: self.pool_hashrate,
            recent_uncle_rate: self.recent_uncle_rate,
            payout_level: self.payout_level,
            spend_cost: self.spend_cost,
            weak_ratio: self.weak_ratio,
            weak_shares,
            weak_asking,
            weak_root,
            weak_target: self.weak_target.filter(|_| self.include_merge_mining),
            donation_address: self.donation_address,
            donation: self.donation,
            fee_address: self.fee_address,
            fee: self.fee,
            template: self.template,
            coinbase1,
            coinbase2_middle,
            coinbase2_locktime,
            merkle_branches,
            share_transactions: share_transactions.into(),
            share_witness_root,
            share_version: self.share_version,
            merge_tokens,
            merge_token_split,
            merge_mining_offset,
            payout_tree: self.payouts.tree.map(Arc::new),
            share_chain_id: self.share_chain_id,
        })
    }
}

/// The split a miner's token leaves commit to: the donation, then the fee,
/// each at the rate the coinbase takes it and to the script the coinbase
/// pays it to, so each token win is shared as each block is. A rate of 0,
/// or none, leaves its slot empty; both empty is a zero `ext`.
pub(crate) fn token_split(
    donation_address: &Option<PayoutAddress>,
    donation: Option<u16>,
    fee_address: &Option<PayoutAddress>,
    fee: Option<u16>,
) -> Result<TokenSplit, WorkError> {
    let slot = |address: &Option<PayoutAddress>, rate: Option<u16>| {
        match (address, rate) {
            (Some(address), Some(rate)) => SplitSlot::new(rate, address.script_pubkey().as_bytes()),
            _ => Ok(SplitSlot::EMPTY),
        }
        .map_err(|error| WorkError {
            message: format!("A token split cannot carry a cut of {rate:?} basis points: {error}"),
        })
    };
    Ok(TokenSplit {
        donation: slot(donation_address, donation)?,
        fee: slot(fee_address, fee)?,
    })
}

/// Keep the weak shares, in the order given, that fit one share's `WEAK_CAP`
/// and `WEAK_BYTES`: the rest stay in the weak pool for a later share. A
/// weak share too large to fit is skipped rather than ending the list, so a
/// later smaller one can still be carried. A list that fits is kept whole.
pub(crate) fn fit_weak_shares(weak_shares: Vec<WeakShare>) -> Vec<WeakShare> {
    let mut carried = Vec::with_capacity(weak_shares.len().min(WEAK_CAP));
    let mut carried_bytes: usize = 0;
    for weak_share in weak_shares {
        let size = weak_share.encoded_size();
        if carried.len() < WEAK_CAP && carried_bytes.saturating_add(size) <= WEAK_BYTES {
            carried_bytes += size;
            carried.push(weak_share);
        }
    }
    carried
}

/// `weak_shares` as a share carries them with `weak_asking` of them asking,
/// or why no share can: more than fit one share ([`fit_weak_shares`]), of
/// which the number asking would no longer be known, more asking than
/// carried, or more carried than the asking ones allow
/// ([`weak_count_allowed`]). A share built on any would be invalid.
fn checked_weak_shares(
    weak_shares: Vec<WeakShare>,
    weak_asking: u16,
) -> Result<Vec<WeakShare>, WorkError> {
    let offered = weak_shares.len();
    let carried = fit_weak_shares(weak_shares);
    if carried.len() != offered {
        return Err(WorkError {
            message: format!(
                "{offered} weak shares do not fit one share, which carries {WEAK_CAP} in {WEAK_BYTES} bytes"
            ),
        });
    }
    if usize::from(weak_asking) > carried.len() {
        return Err(WorkError {
            message: format!(
                "{weak_asking} asking weak shares are more than the {} carried",
                carried.len()
            ),
        });
    }
    if !weak_count_allowed(carried.len(), usize::from(weak_asking)) {
        return Err(WorkError {
            message: format!(
                "{} weak shares with {weak_asking} asking are more than the {} they allow",
                carried.len(),
                weak_cap_for_asking(usize::from(weak_asking))
            ),
        });
    }
    Ok(carried)
}

/// Bytes a miner's bitcoin coinbase may add to the one `build` sizes: the
/// extranonce and the nanosecond timestamp.
const BITCOIN_COINBASE_SIZE_ALLOWANCE: usize = 64;

/// Bytes kept for the share coinbase, which holds the weak block hash and so
/// cannot be built before the share is found.
const SHARE_COINBASE_SIZE_ALLOWANCE: usize = 256;

/// Drop share transactions from the end until they fit
/// `BLOCK_TXS_SIZE_LIMIT` beside the share coinbase and, when it counts
/// (`coinbase_counts`, Bitcoin), `bitcoin_coinbase`, which a share block also
/// carries. On Bitcoin Cash the bitcoin coinbase has its own limit
/// (`BCH_SHARE_BODY_SIZE_LIMIT`).
fn fit_share_transactions(
    mut share_transactions: Vec<ShareTransaction>,
    bitcoin_coinbase: &bitcoin::Transaction,
    coinbase_counts: bool,
) -> Vec<ShareTransaction> {
    let carried_coinbase = if coinbase_counts {
        bitcoin_coinbase.total_size() + BITCOIN_COINBASE_SIZE_ALLOWANCE
    } else {
        0
    };
    let budget = (BLOCK_TXS_SIZE_LIMIT as usize)
        .saturating_sub(carried_coinbase + SHARE_COINBASE_SIZE_ALLOWANCE);
    let mut total: usize = share_transactions
        .iter()
        .map(|transaction| transaction.total_size())
        .sum();
    while total > budget
        && let Some(dropped) = share_transactions.pop()
    {
        total -= dropped.total_size();
    }
    share_transactions
}

/// Hex of the commitment digest for one miner.
///
/// Uses the prefix and suffix pre-built once per template, so the per-miner
/// cost is a memcpy plus the tail append -- not a re-encode of the shared
/// fields. With thousands of workers these calls are serial, so the last miner
/// to be notified pays the sum of all of them; re-encoding the donation and fee
/// bech32 strings per miner is exactly what this avoids.
fn get_commitment_hex(
    commitment_prefix: &[u8],
    time: u32,
    commitment_suffix: &[u8],
    miner_bitcoin_address: Option<&PayoutAddress>,
    miner_address: Option<p2poolv2_wallet::share_owner::ShareOwner>,
) -> String {
    let digest = commitment_digest(
        commitment_prefix,
        time,
        commitment_suffix,
        miner_bitcoin_address,
        miner_address,
    );
    hex::encode(digest.as_byte_array())
}

/// Build a per-miner coinbase2 from the commitment hash, a fresh timestamp,
/// and the middle and locktime every miner shares.
///
/// With `merge_mining` the miner's own output 0 fields replace those at that
/// offset of the middle. Only what is before them becomes the miner's own;
/// the payouts after them stay shared.
fn build_per_miner_coinbase2(
    commitment_hash_hex: &str,
    nsecs: u64,
    coinbase2_middle: &Arc<[u8]>,
    merge_mining: Option<(usize, &[u8])>,
    coinbase2_locktime: &str,
) -> Coinbase2 {
    // nsecs push: 0x08 opcode + 8 bytes LE
    let mut head = format!("08{}", hex::encode(nsecs.to_le_bytes()));
    let mut shared_start = 0;
    if let Some((offset, fields)) = merge_mining {
        head.push_str(&hex::encode(&coinbase2_middle[..offset]));
        head.push_str(&hex::encode(fields));
        shared_start = offset + fields.len();
    }
    Coinbase2::new(
        head,
        Arc::clone(coinbase2_middle),
        shared_start,
        format!("{commitment_hash_hex}{coinbase2_locktime}"),
    )
}

/// Insert one miner's job for `prepared` into the tracker.
///
/// Computes the miner-specific commitment hash and coinbase2 and stores the
/// job, returning its id and coinbase2. SV1 wraps this in a notify message;
/// Stratum V2 reads the job back from the tracker to build its own messages.
/// When either address is None (solo or Hydrapool mode), a commitment hash is
/// still computed from whatever is available, but no `ShareCommitment` is
/// built: a share needs both a bitcoin payout identity and a share chain owner.
///
/// On params that merge-mine tokens, output 0 carries the root of this
/// miner's own token leaves (`PreparedNotifyParams::miner_token_job`), the
/// share commitment digests it, and the job keeps the leaves for the
/// miner's disclosure and wins. A job without a payout address carries the
/// empty commitment.
///
/// On Bitcoin Cash `job_band` gives a heavier miner's job its own target and
/// wanted target inside the band (`stratum::work::band_policy`): the
/// commitment then carries them, its digest is built from a prefix with
/// those bits and a suffix with that band. A job at the minimum whose miner
/// finds too few weak shares carries the minimum with an easier wanted
/// target the same way, which asks for an easier weak target. `None`, and
/// every Bitcoin job, mines at the minimum, `prepared.bits`.
///
/// On Bitcoin Cash `payout_level` is the miner's own payout level
/// (`stratum::work::level_policy`), which the commitment carries after the
/// band. `None` is the node's level, `prepared.payout_level()`. A Bitcoin
/// job carries no level.
pub(crate) fn insert_miner_job(
    prepared: &PreparedNotifyParams,
    miner_bitcoin_address: Option<&PayoutAddress>,
    miner_address: Option<p2poolv2_wallet::share_owner::ShareOwner>,
    job_band: Option<JobBand>,
    payout_level: Option<u8>,
    tracker_handle: &JobTracker,
) -> (JobId, Coinbase2) {
    let fresh_time = SystemTimeProvider.seconds_since_epoch() as u32;

    let nsecs = get_timestamp_bytes(&SystemTimeProvider);

    let merge_tokens = prepared
        .miner_token_job(miner_bitcoin_address)
        .map(Arc::new);
    let pool_merge_mining = merge_tokens.as_ref().map(|job| job.commitment);

    let minimum_band = prepared.minimum_job_band();
    let requested_band = job_band.unwrap_or(minimum_band);
    let requested_level = payout_level.unwrap_or(prepared.payout_level);
    //* A heavier job's band, or a miner's own level, replaces the template's
    //* from the band's offset. Bitcoin has neither, so its suffix stays and
    //* its jobs keep the minimum.
    let own_suffix = (requested_band != minimum_band || requested_level != prepared.payout_level)
        .then(|| prepared.commitment_suffix_for(requested_band, requested_level))
        .flatten();
    let (job_band, job_level) = if prepared.commitment_band_offset.is_some() {
        (requested_band, requested_level)
    } else {
        (minimum_band, 0)
    };
    let weak_target = prepared.job_weak_target(job_band.bits);
    let (weak_ratio, weak_count, weak_asking, weak_root) = prepared.commitment_weak_shares();

    // Build ShareCommitment only when both addresses are available: the share
    // chain coinbase needs an owner and the bitcoin coinbase needs a payee.
    let share_commitment = match (miner_bitcoin_address, miner_address) {
        (Some(bitcoin_address), Some(share_address)) => Some(ShareCommitment {
            prev_share_blockhash: prepared.prev_share_blockhash,
            uncles: prepared.uncles.clone(),
            miner_bitcoin_address: bitcoin_address.clone(),
            miner_address: share_address,
            share_witness_root: prepared.share_witness_root,
            bits: job_band.bits,
            time: fresh_time,
            donation_address: prepared.donation_address.clone(),
            donation: prepared.donation,
            fee_address: prepared.fee_address.clone(),
            fee: prepared.fee,
            bch_coinbase: None,
            pool_merge_mining,
            share_version: prepared.share_version,
            asert_bits: prepared.band_bits(prepared.bits),
            wanted_bits: prepared.band_bits(job_band.wanted_bits),
            band_cap: prepared.commitment_band_cap(),
            payout_level: job_level,
            coinbase_limit: prepared.coinbase_limit,
            weak_ratio,
            weak_count,
            weak_asking,
            weak_root,
        }),
        _ => None,
    };

    //* A heavier job's own bits replace the template's minimum in the
    //* digest's prefix.
    let rebuilt_prefix = (job_band != minimum_band).then(|| {
        build_commitment_prefix(
            prepared.prev_share_blockhash,
            &prepared.uncles,
            job_band.bits,
        )
    });
    // The hash the miner embeds in its bitcoin coinbase must be the hash of the
    // commitment we store, so derive one from the other rather than building
    // the same digest twice. A miner's token root follows the shared suffix,
    // as `ShareCommitment::hash` digests it.
    let mut miner_suffix = own_suffix;
    if let Some(commitment) = pool_merge_mining {
        let suffix = miner_suffix.get_or_insert_with(|| prepared.commitment_suffix.clone());
        append_pool_merge_mining(suffix, &commitment);
    }
    let commitment_hash_hex = get_commitment_hex(
        rebuilt_prefix
            .as_deref()
            .unwrap_or(&prepared.commitment_prefix),
        fresh_time,
        miner_suffix
            .as_deref()
            .unwrap_or(&prepared.commitment_suffix),
        miner_bitcoin_address,
        miner_address,
    );

    // Output 0 carries this miner's root, or the empty commitment without a
    // payout to bind their leaves to.
    let miner_root = prepared.merge_mining_offset.map(|offset| {
        let commitment = pool_merge_mining.unwrap_or(MergeMiningCommitment::EMPTY);
        (offset, merge_mining_root_fields(&commitment))
    });

    // Build per-miner coinbase2
    let coinbase2 = build_per_miner_coinbase2(
        &commitment_hash_hex,
        nsecs,
        &prepared.coinbase2_middle,
        miner_root
            .as_ref()
            .map(|(offset, fields)| (*offset, fields.as_slice())),
        &prepared.coinbase2_locktime,
    );

    let job_id = tracker_handle.get_next_job_id();
    tracker_handle.insert_job_details(
        job_id,
        JobDetails {
            block_available: true,
            blocktemplate: Arc::clone(&prepared.template),
            coinbase1: prepared.coinbase1.clone(),
            coinbase2: coinbase2.clone(),
            generation_timestamp: fresh_time as u64,
            share_commitment,
            coinbase_nsecs: nsecs,
            template_merkle_branches: prepared.merkle_branches.clone(),
            share_transactions: Arc::clone(&prepared.share_transactions),
            merge_tokens,
            payout_tree: prepared.payout_tree.clone(),
            weak_shares: Arc::clone(&prepared.weak_shares),
            weak_target,
        },
    );
    (job_id, coinbase2)
}

/// Build a per-miner notify message from the prepared template.
///
/// Inserts the miner's job with [`insert_miner_job`] and overwrites the
/// job id and coinbase2 placeholders in the pre-built JSON. The SV1 server
/// uses [`build_notify_with_job_id`], which also gives the job's id. The job
/// is at the minimum.
#[cfg(all(test, feature = "stratum-v1"))]
pub(crate) fn build_notify_from_prepared(
    prepared: &PreparedNotifyParams,
    miner_bitcoin_address: Option<&PayoutAddress>,
    miner_address: Option<p2poolv2_wallet::share_owner::ShareOwner>,
    tracker_handle: &JobTracker,
) -> Result<String, WorkError> {
    build_notify_with_job_id(
        prepared,
        miner_bitcoin_address,
        miner_address,
        None,
        None,
        tracker_handle,
    )
    .map(|(notify_json, _job_id)| notify_json)
}

/// [`build_notify_from_prepared`], also returning the id of the job it
/// inserted, for what follows the notify (a miner's token leaves). A heavier
/// miner's `job_band` and a miner's own `payout_level` pass through to
/// [`insert_miner_job`].
#[cfg(feature = "stratum-v1")]
pub(crate) fn build_notify_with_job_id(
    prepared: &PreparedNotifyParams,
    miner_bitcoin_address: Option<&PayoutAddress>,
    miner_address: Option<p2poolv2_wallet::share_owner::ShareOwner>,
    job_band: Option<JobBand>,
    payout_level: Option<u8>,
    tracker_handle: &JobTracker,
) -> Result<(String, JobId), WorkError> {
    let (job_id, coinbase2) = insert_miner_job(
        prepared,
        miner_bitcoin_address,
        miner_address,
        job_band,
        payout_level,
        tracker_handle,
    );
    let job_id_hex = format!("{job_id:016x}");

    // Clone the JSON template and overwrite the fixed-size placeholders.
    let mut notify_json = prepared.json_template.clone();
    notify_json.replace_range(
        prepared.job_id_offset..prepared.job_id_offset + 16,
        &job_id_hex,
    );
    notify_json.replace_range(
        prepared.coinbase2_offset..prepared.coinbase2_offset + prepared.coinbase2_placeholder_len,
        &coinbase2.to_hex(),
    );

    Ok((notify_json, job_id))
}

/// Set `clean_jobs` on `notify_json`, a notify built from prepared params,
/// whether or not the params were published with it. The flag is the
/// notify's last param ([`build_json_template`]).
#[cfg(feature = "stratum-v1")]
pub(crate) fn set_clean_jobs(notify_json: &mut String) {
    const NOT_CLEAN: &str = ",false]}";
    if notify_json.ends_with(NOT_CLEAN) {
        notify_json.truncate(notify_json.len() - NOT_CLEAN.len());
        notify_json.push_str(",true]}");
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod coinbase_limit_tests;
#[cfg(test)]
mod donation_tests;
