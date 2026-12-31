// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

pub mod share_transaction;
pub mod short_ids;

use super::transactions;
use crate::accounting::payout::payout_levels::{
    MAX_PAYOUT_LEVEL, MIN_PAYOUT_LEVEL, payout_level_too_low,
};
use crate::address::Address as P2PoolAddress;
use crate::shares::bch_coinbase::BchCoinbase;
use crate::shares::coinbase_limit::{CoinbaseLimit, payout_level_byte, read_payout_level_byte};
use crate::shares::coinbase_proof::{
    CoinbaseProof, MAX_COINBASE_MERKLE_BRANCH_LENGTH, maximum_merkle_branch_length,
};
use crate::shares::genesis;
use crate::shares::merge_mining::MergeMiningCommitment;
use crate::shares::share_commitment::ShareCommitment;
use crate::shares::share_version::ShareVersion;
use crate::shares::validation::MAX_UNCLES;
use crate::shares::weak::{PrunedWeakShares, WEAK_CAP, WeakShare};
use crate::sim_overrides;
use crate::stratum::work::coinbase::parse_bitcoin_coinbase_fields;
use crate::stratum::work::coinbase_tag::tag_text;
use bitcoin::consensus::encode::Error::ParseFailed;
use bitcoin::secp256k1::Secp256k1;
use bitcoin::{
    Address, BlockHash, CompactTarget, CompressedPublicKey, Target, Transaction, TxMerkleNode,
    Txid, VarInt,
    block::Header,
    consensus::{Decodable, Encodable},
    hashes::{Hash, sha256d},
};
use core::mem;
use p2poolv2_wallet::payout_address::PayoutAddress;
use p2poolv2_wallet::share_owner::{self, ShareOwner};
use serde::{Deserialize, Serialize};
pub use share_transaction::{
    DuplicatePrevoutError, ShareTransaction, SpendingPrevouts, extract_spending_prevouts,
    first_coinbase_after_index_zero,
};
use std::error::Error;
use std::sync::OnceLock;

/// The maximum target a share needs to have to be a valid share.
pub const MAX_POOL_TARGET: u32 = 0x1b384bd7;

/// The cumulative chain work multipler. We need at least as much work
/// on the cummulative chain as derived from MAX_POOL_TARGET times this constant.
pub const MIN_CUMULATIVE_CHAIN_WORK_MULTIPLIER: u64 = 1;

/// Header format with a declared BCH coinbase; legacy owner tags stay intact.
const DECLARED_BCH_HEADER_TAG: u8 = 0x21;

/// Header format of a pool-built BCH share whose output 0 commits to token
/// leaves (`ShareHeader::pool_merge_mining`). Written where the owner tag
/// would be, like the declared tag; the commitment follows the coinbase
/// proof.
const POOL_TOKEN_ROOT_BCH_HEADER_TAG: u8 = 0x23;

/// True when a blockhash is the terminal marker of a share's parent chain --
/// the all-zeros value the genesis share stores as its `prev_share_blockhash`
/// to mean "no parent". Walks up the parent chain stop here.
pub fn is_terminal_blockhash(blockhash: &BlockHash) -> bool {
    *blockhash == BlockHash::all_zeros()
}

/// Header for the share chain block.
///
/// Excludes bitcoin compact block and share chain transactions.
/// Includes the bitcoin block hash for the bitcoin compact block instead.
///
/// Every field is bound to the proof of work, because `block_hash` covers
/// every field: a field the proof of work did not fix could be changed to give
/// one proof of work many share hashes. Each field is the bitcoin header
/// itself, digested into the share commitment, fixed by the coinbase tail
/// (`bitcoin_height`, through the locktime), or the `coinbase_proof` whose
/// coinbase txid the bitcoin merkle root fixes. Data the proof of work fixes
/// but a header cannot check, such as the extranonce, lives in the bitcoin
/// coinbase carried by the `ShareBlock`.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct ShareHeader {
    /// The hash of the prev share block, will be None for genesis block
    pub prev_share_blockhash: BlockHash,
    /// The uncles of the share
    pub uncles: Vec<BlockHash>,
    /// Payout of the miner: the script its coinbase output pays, which may
    /// be a Bitcoin Cash P2SH32 script `bitcoin::Address` has no form for
    pub miner_bitcoin_address: PayoutAddress,
    /// Share chain miner address owning this share's coinbase output, stored
    /// as the witness program that address encodes. A different chain and a
    /// different key from `miner_bitcoin_address`.
    ///
    /// The witness program rather than the `Address` because an address also
    /// names a network, and the network is not consensus data: the chain knows
    /// which one it is from its own configuration, and a share from another
    /// chain fails on its parent hash and difficulty long before its miner
    /// address matters. Storing it would let one output be spelled four ways, and
    /// since `block_hash` covers every field, each spelling would be a
    /// distinct block carrying the same proof of work.
    #[serde(with = "p2poolv2_wallet::share_owner::serde_hex")]
    pub miner_address: p2poolv2_wallet::share_owner::ShareOwner,
    /// Bitcoin header the share is found for
    pub bitcoin_header: Header,
    /// Share chain difficult as compact target
    pub bits: CompactTarget,
    /// Timestamp for the share, as set by the miner
    pub time: u32,
    /// Donation address for developers
    #[serde(default)]
    pub donation_address: Option<PayoutAddress>,
    /// Donation in basis points
    #[serde(default)]
    pub donation: Option<u16>,
    /// Fee address for the pool operator
    #[serde(default)]
    pub fee_address: Option<PayoutAddress>,
    /// Fee in basis points
    #[serde(default)]
    pub fee: Option<u16>,
    /// Next bitcoin block height - from blocktemplate
    #[serde(default)]
    pub bitcoin_height: u64,
    /// Midstate proof that this header's commitment ends the coinbase of
    /// `bitcoin_header`, checkable with the coinbase merkle branch alone.
    /// See `CoinbaseProof`.
    #[serde(default)]
    pub coinbase_proof: CoinbaseProof,
    /// Present only for miner-declared BCH jobs. Legacy headers omit these bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bch_coinbase: Option<BchCoinbase>,
    /// The merge-mining commitment at output 0 of a pool-built Bitcoin Cash
    /// job whose node merge-mines tokens for this share's miner: the root of
    /// that miner's own token leaves. `None` is the exact empty commitment,
    /// and is the only way to write it. A declared job's commitment is in
    /// `bch_coinbase` instead, so at most one of the two is set. Peers check
    /// only its format and rebuild output 0 from it byte for byte: share
    /// validity never depends on the tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool_merge_mining: Option<MergeMiningCommitment>,
    /// The share-chain rule version this share follows and the one its node
    /// desires: the share-version vote (`shares::share_version`). Encoded,
    /// and committed, for Bitcoin Cash share owners only; Bitcoin shares
    /// follow upstream's rules and read as the current version.
    #[serde(default)]
    pub share_version: ShareVersion,
    /// The share's minimum target, `T_asert`: the ASERT target from its
    /// parent's own minimum (`shares::band`). `bits` may be up to
    /// `band_cap / 1024` times harder, never easier. Encoded after the share
    /// version, and committed, for Bitcoin Cash share owners only, like
    /// `wanted_bits` and `band_cap`; Bitcoin shares carry no band, these three
    /// read as zero, and a Bitcoin share's minimum is its `bits`
    /// ([`Self::minimum_bits`]).
    #[serde(default)]
    pub asert_bits: CompactTarget,
    /// The target this share's node wanted for its miner: equal to `bits`;
    /// harder when the band cap stopped it, which moves the next share's
    /// band cap up; or easier, which on a weak share asks for an easier weak
    /// target (`shares::weak::weak_share_asks`). A signal only: it makes no
    /// share valid or invalid.
    #[serde(default)]
    pub wanted_bits: CompactTarget,
    /// This share's band cap `C` in units of 1/1024 (1024 is a band of one),
    /// one step from its parent's (`shares::band::next_band_cap`).
    #[serde(default)]
    pub band_cap: u32,
    /// The payout level `k` of this share's miner, [`MIN_PAYOUT_LEVEL`] to
    /// [`MAX_PAYOUT_LEVEL`]: a slice of a found block below `546 * 2^k`
    /// satoshis paying the address this share credits is paid by a draw
    /// (`accounting::payout::payout_levels`). Encoded after the band, and
    /// committed after it under its own tag, for Bitcoin Cash share owners
    /// only; Bitcoin shares carry none and read as 0. A header below
    /// [`MIN_PAYOUT_LEVEL`] or above [`MAX_PAYOUT_LEVEL`] does not decode.
    #[serde(default)]
    pub payout_level: u8,
    /// How long this share's Bitcoin Cash coinbase may be, for a miner that
    /// cannot read a longer one ([`CoinbaseLimit`]). Encoded and committed in
    /// the five bits above the payout level, for Bitcoin Cash share owners
    /// only. [`CoinbaseLimit::NONE`], the normal case, leaves that byte the
    /// level alone. A header older than share version 3 that sets a limit does
    /// not decode.
    #[serde(default, skip_serializing_if = "CoinbaseLimit::is_none")]
    pub coinbase_limit: CoinbaseLimit,
    /// This share's weak ratio `R` in units of 1/1024, one step from its
    /// parent's (`shares::weak::next_weak_ratio`): weak shares mined on this
    /// share meet its weak target, its minimum times `R`
    /// (`shares::weak::parent_weak_target`). Encoded after the payout level,
    /// and committed with `weak_count`, `weak_asking` and `weak_root`, for
    /// Bitcoin Cash share owners only; Bitcoin shares read all four as zero.
    #[serde(default)]
    pub weak_ratio: u32,
    /// How many weak shares this share's body carries (`shares::weak`).
    #[serde(default)]
    pub weak_count: u16,
    /// How many of the weak shares this share's body carries ask for an
    /// easier weak target (`shares::weak::weak_share_asks`), which moves the
    /// next share's weak ratio (`shares::weak::next_weak_ratio`). At most
    /// `weak_count`: a header counting more does not decode.
    #[serde(default)]
    pub weak_asking: u16,
    /// The merkle root of the weak shares this share carries, in order, each
    /// leaf the SHA-256d of one weak share's whole encoding
    /// (`shares::weak::weak_root`); all zeros for none.
    #[serde(default = "crate::shares::weak::empty_weak_root")]
    pub weak_root: sha256d::Hash,
}

/// Network class an encoded address is rebuilt for: the part of a payout
/// address its script does not carry. Segwit addresses carry an HRP and
/// legacy ones a network kind; these three classes cover both.
const ADDRESS_NETWORK_MAIN: u8 = 0;
const ADDRESS_NETWORK_TEST: u8 = 1;
const ADDRESS_NETWORK_REGTEST: u8 = 2;

/// Encode an address as its network class and script pubkey.
///
/// Shorter than the address string (a P2TR script is 34 bytes against 62
/// characters), and exact: decoding rebuilds the same `PayoutAddress`.
pub(crate) fn encode_address<W: bitcoin::io::Write + ?Sized>(
    address: &PayoutAddress,
    writer: &mut W,
) -> Result<usize, bitcoin::io::Error> {
    let network_class = match address.network() {
        bitcoin::Network::Bitcoin => ADDRESS_NETWORK_MAIN,
        bitcoin::Network::Regtest => ADDRESS_NETWORK_REGTEST,
        _ => ADDRESS_NETWORK_TEST,
    };
    let mut len = network_class.consensus_encode(writer)?;
    len += address.script_pubkey().consensus_encode(writer)?;
    Ok(len)
}

/// Decode an address written by `encode_address`.
pub(crate) fn decode_address<R: bitcoin::io::Read + ?Sized>(
    reader: &mut R,
) -> Result<PayoutAddress, bitcoin::consensus::encode::Error> {
    let network = match u8::consensus_decode(reader)? {
        ADDRESS_NETWORK_MAIN => bitcoin::Network::Bitcoin,
        ADDRESS_NETWORK_TEST => bitcoin::Network::Testnet,
        ADDRESS_NETWORK_REGTEST => bitcoin::Network::Regtest,
        _ => return Err(ParseFailed("unknown address network class")),
    };
    let script = bitcoin::ScriptBuf::consensus_decode(reader)?;
    PayoutAddress::from_script(&script, network).map_err(|_| ParseFailed("invalid address script"))
}

/// Encode an optional address as a bool flag followed by the address when present.
pub(crate) fn encode_optional_address<W: bitcoin::io::Write + ?Sized>(
    address: &Option<PayoutAddress>,
    writer: &mut W,
) -> Result<usize, bitcoin::io::Error> {
    match address {
        Some(address) => Ok(true.consensus_encode(writer)? + encode_address(address, writer)?),
        None => false.consensus_encode(writer),
    }
}

/// Decode an optional address from a bool flag followed by the address.
pub(crate) fn decode_optional_address<R: bitcoin::io::Read + ?Sized>(
    reader: &mut R,
) -> Result<Option<PayoutAddress>, bitcoin::consensus::encode::Error> {
    if bool::consensus_decode(reader)? {
        Ok(Some(decode_address(reader)?))
    } else {
        Ok(None)
    }
}

impl ShareHeader {
    /// Get the work defined by the bits field.
    pub(crate) fn get_work(&self) -> bitcoin::Work {
        Target::from_compact(self.bits).to_work()
    }

    /// Get the share chain difficulty as u128 from the bits field.
    ///
    /// Uses the network's max attainable target to compute the integer
    /// difficulty ratio (max_target / target).
    pub(crate) fn get_difficulty(&self, network: bitcoin::Network) -> u128 {
        Target::from_compact(self.bits).difficulty(network)
    }

    /// Whether this header carries a difficulty band (`shares::band`): a
    /// Bitcoin Cash share owner's does, a Bitcoin share's does not.
    pub fn carries_band(&self) -> bool {
        matches!(self.miner_address, ShareOwner::CashP2pkh(_))
    }

    /// The share's minimum target, the one ASERT anchors the next share at:
    /// `asert_bits` on Bitcoin Cash, `bits` on Bitcoin, which has no band.
    pub fn minimum_bits(&self) -> CompactTarget {
        if self.carries_band() {
            self.asert_bits
        } else {
            self.bits
        }
    }

    /// Build a ShareHeader from a commitment and a bitcoin header
    /// which contains a coinbase matching the commitment.
    ///
    /// We do not validate the commitment is actually present in the
    /// bitcoin header. That happens at the receiving node, through
    /// `coinbase_proof`.
    pub(crate) fn from_commitment_and_header(
        commitment: ShareCommitment,
        bitcoin_header: Header,
        height: u64,
        coinbase_proof: CoinbaseProof,
    ) -> Self {
        Self {
            prev_share_blockhash: commitment.prev_share_blockhash,
            uncles: commitment.uncles,
            miner_bitcoin_address: commitment.miner_bitcoin_address,
            miner_address: commitment.miner_address,
            bitcoin_header,
            bits: commitment.bits,
            time: commitment.time,
            donation_address: commitment.donation_address,
            donation: commitment.donation,
            fee_address: commitment.fee_address,
            fee: commitment.fee,
            bitcoin_height: height,
            coinbase_proof,
            bch_coinbase: commitment.bch_coinbase,
            pool_merge_mining: commitment.pool_merge_mining,
            share_version: commitment.share_version,
            asert_bits: commitment.asert_bits,
            wanted_bits: commitment.wanted_bits,
            band_cap: commitment.band_cap,
            payout_level: commitment.payout_level,
            coinbase_limit: commitment.coinbase_limit,
            weak_ratio: commitment.weak_ratio,
            weak_count: commitment.weak_count,
            weak_asking: commitment.weak_asking,
            weak_root: commitment.weak_root,
        }
    }

    /// Block hash for the share header
    pub fn block_hash(&self) -> BlockHash {
        let mut engine = BlockHash::engine();
        self.consensus_encode(&mut engine)
            .expect("engines don't error");
        BlockHash::from_engine(engine)
    }

    /// True when the bitcoin header meets the target its own bits claim.
    /// This proves neither that BCHN requires that target nor that BCHN
    /// accepted the block. Found-block accounting requires BCHN evidence.
    pub fn meets_bitcoin_difficulty(&self) -> bool {
        Target::from_compact(self.bitcoin_header.bits).is_met_by(self.bitcoin_header.block_hash())
    }

    /// Network difficulty this header's own bits claim, mainnet-relative:
    /// the denominator of the block effort snapshot. Once BCHN confirms the
    /// block hash, these bits are the network difficulty at that height.
    /// Uses `difficulty_float`, the same conversion as the job tracker's
    /// `get_network_difficulty`, so both readings share units.
    pub fn bitcoin_network_difficulty(&self) -> f64 {
        Target::from_compact(self.bitcoin_header.bits).difficulty_float()
    }

    /// The merge-mining commitment at output 0 of this share's Bitcoin Cash
    /// coinbase: the one a Job Declaration miner declared, the root a
    /// pool-built job's node built for its miner's token leaves
    /// (`pool_merge_mining`), or else the exact empty commitment. Peers
    /// rebuild output 0 from it byte for byte. A Bitcoin share has no such
    /// output and reads as empty.
    pub fn merge_mining_commitment(&self) -> MergeMiningCommitment {
        match (&self.bch_coinbase, self.pool_merge_mining) {
            (Some(coinbase), _) => coinbase.merge_mining,
            (None, Some(commitment)) => commitment,
            (None, None) => MergeMiningCommitment::EMPTY,
        }
    }

    /// The format checks of a pool-built share's token root: a Bitcoin Cash
    /// share owner, no declared coinbase beside it, and a commitment that
    /// passes `MergeMiningCommitment::validate` and is not the exact empty
    /// one, which only `None` writes.
    pub fn check_pool_merge_mining(&self) -> Result<(), &'static str> {
        let Some(commitment) = &self.pool_merge_mining else {
            return Ok(());
        };
        if !matches!(self.miner_address, ShareOwner::CashP2pkh(_)) {
            return Err("a pool-built token root needs a Bitcoin Cash share owner");
        }
        if self.bch_coinbase.is_some() {
            return Err("a declared BCH share carries its commitment in its declared coinbase");
        }
        if commitment.is_empty() {
            return Err("a pool-built share writes the empty commitment by leaving it out");
        }
        commitment.validate()
    }
}

/// True for a token share: one whose merge-mining v2 commitment is anything
/// but the exact empty one (a zero root, `h = 0` and salt 0). A no-token
/// share pays every miner directly; a token share keeps its coinbase small
/// enough for a token claim (`docs/architecture/bch-hybrid-payouts.md`,
/// 3.1).
pub fn share_has_token_commitment(header: &ShareHeader) -> bool {
    !header.merge_mining_commitment().is_empty()
}

impl ShareHeader {
    /// Encode the header, optionally leaving out `bitcoin_header.merkle_root`.
    ///
    /// The canonical encoding -- the block hash, the store, a `ShareBlock` --
    /// includes the root. A `ShareHeaderBatch` leaves it out where the
    /// header's coinbase proof and branch give it back: the receiver derives
    /// the root, and a header whose proof derives the wrong root fails its
    /// proof-of-work check.
    pub(crate) fn consensus_encode_with<W: bitcoin::io::Write + ?Sized>(
        &self,
        w: &mut W,
        include_bitcoin_merkle_root: bool,
    ) -> Result<usize, bitcoin::io::Error> {
        let mut len = 0;
        len += self.prev_share_blockhash.consensus_encode(w)?;
        len += self.uncles.consensus_encode(w)?;
        len += encode_address(&self.miner_bitcoin_address, w)?;
        if self.bch_coinbase.is_some() {
            len += DECLARED_BCH_HEADER_TAG.consensus_encode(w)?;
        } else if self.pool_merge_mining.is_some() {
            len += POOL_TOKEN_ROOT_BCH_HEADER_TAG.consensus_encode(w)?;
        }
        len += share_owner::consensus_encode(&self.miner_address, w)?;
        if self.carries_band() {
            len += self.share_version.consensus_encode(w)?;
            len += self.wanted_bits.consensus_encode(w)?;
            len += self.band_cap.consensus_encode(w)?;
            len += self.asert_bits.consensus_encode(w)?;
            len += payout_level_byte(self.payout_level, self.coinbase_limit).consensus_encode(w)?;
            len += self.weak_ratio.consensus_encode(w)?;
            len += self.weak_count.consensus_encode(w)?;
            len += self.weak_asking.consensus_encode(w)?;
            len += self.weak_root.consensus_encode(w)?;
        }
        len += self.bitcoin_header.version.consensus_encode(w)?;
        len += self.bitcoin_header.prev_blockhash.consensus_encode(w)?;
        if include_bitcoin_merkle_root {
            len += self.bitcoin_header.merkle_root.consensus_encode(w)?;
        }
        len += self.bitcoin_header.time.consensus_encode(w)?;
        len += self.bitcoin_header.bits.consensus_encode(w)?;
        len += self.bitcoin_header.nonce.consensus_encode(w)?;
        len += self.bits.consensus_encode(w)?;
        len += self.time.consensus_encode(w)?;
        len += encode_optional_address(&self.donation_address, w)?;
        len += self.donation.unwrap_or(0).consensus_encode(w)?;
        len += encode_optional_address(&self.fee_address, w)?;
        len += self.fee.unwrap_or(0).consensus_encode(w)?;
        len += self.bitcoin_height.consensus_encode(w)?;
        len += self.coinbase_proof.consensus_encode(w)?;
        if let Some(coinbase) = &self.bch_coinbase {
            len += coinbase.consensus_encode(w)?;
        } else if let Some(commitment) = &self.pool_merge_mining {
            len += commitment.consensus_encode(w)?;
        }
        Ok(len)
    }

    /// Decode a header written by `consensus_encode_with`. Without the root,
    /// `bitcoin_header.merkle_root` is all zeros until the caller derives it.
    pub(crate) fn consensus_decode_with<R: bitcoin::io::Read + ?Sized>(
        r: &mut R,
        include_bitcoin_merkle_root: bool,
    ) -> Result<Self, bitcoin::consensus::encode::Error> {
        let prev_share_blockhash = BlockHash::consensus_decode(r)?;
        // The count is checked before the hashes are read, so a header cannot
        // make a node hold more uncle hashes than a share may name.
        let uncle_count = VarInt::consensus_decode(r)?.0;
        if uncle_count > MAX_UNCLES as u64 {
            return Err(ParseFailed(
                "share header names more uncles than a share may",
            ));
        }
        let uncles = (0..uncle_count)
            .map(|_| BlockHash::consensus_decode(r))
            .collect::<Result<Vec<_>, _>>()?;
        let miner_bitcoin_address = decode_address(r)?;
        let owner_tag = u8::consensus_decode(r)?;
        let declared_bch = owner_tag == DECLARED_BCH_HEADER_TAG;
        let pool_token_root = owner_tag == POOL_TOKEN_ROOT_BCH_HEADER_TAG;
        let miner_address = if declared_bch || pool_token_root {
            let owner = share_owner::consensus_decode(r)?;
            if !matches!(owner, ShareOwner::CashP2pkh(_)) {
                return Err(ParseFailed(
                    "declared or token-root BCH header requires a cash share owner",
                ));
            }
            owner
        } else {
            share_owner::consensus_decode_from_tag(owner_tag, r)?
        };
        let (share_version, wanted_bits, band_cap, asert_bits, (payout_level, coinbase_limit)) =
            if matches!(miner_address, ShareOwner::CashP2pkh(_)) {
                let share_version = ShareVersion::consensus_decode(r)?;
                (
                    share_version,
                    CompactTarget::consensus_decode(r)?,
                    u32::consensus_decode(r)?,
                    CompactTarget::consensus_decode(r)?,
                    decode_payout_level(r, share_version)?,
                )
            } else {
                (
                    ShareVersion::CURRENT,
                    CompactTarget::default(),
                    0,
                    CompactTarget::default(),
                    (0, CoinbaseLimit::NONE),
                )
            };
        let (weak_ratio, weak_count, weak_asking, weak_root) =
            if matches!(miner_address, ShareOwner::CashP2pkh(_)) {
                let weak_ratio = u32::consensus_decode(r)?;
                let weak_count = u16::consensus_decode(r)?;
                if usize::from(weak_count) > crate::shares::weak::WEAK_CAP {
                    return Err(ParseFailed("share header carries too many weak shares"));
                }
                let weak_asking = u16::consensus_decode(r)?;
                if weak_asking > weak_count {
                    return Err(ParseFailed(
                        "share header counts more asking weak shares than it carries",
                    ));
                }
                if !crate::shares::weak::weak_count_allowed(
                    usize::from(weak_count),
                    usize::from(weak_asking),
                ) {
                    return Err(ParseFailed(
                        "share header carries more weak shares than its asking ones allow",
                    ));
                }
                (
                    weak_ratio,
                    weak_count,
                    weak_asking,
                    sha256d::Hash::consensus_decode(r)?,
                )
            } else {
                (0, 0, 0, sha256d::Hash::all_zeros())
            };
        let bitcoin_version = bitcoin::block::Version::consensus_decode(r)?;
        let bitcoin_prev_blockhash = BlockHash::consensus_decode(r)?;
        let bitcoin_merkle_root = if include_bitcoin_merkle_root {
            TxMerkleNode::consensus_decode(r)?
        } else {
            TxMerkleNode::all_zeros()
        };
        let bitcoin_header = Header {
            version: bitcoin_version,
            prev_blockhash: bitcoin_prev_blockhash,
            merkle_root: bitcoin_merkle_root,
            time: u32::consensus_decode(r)?,
            bits: CompactTarget::consensus_decode(r)?,
            nonce: u32::consensus_decode(r)?,
        };
        let bits = CompactTarget::consensus_decode(r)?;
        let time = u32::consensus_decode(r)?;
        let donation_address = decode_optional_address(r)?;
        let donation_raw = u16::consensus_decode(r)?;
        let donation = if donation_raw > 0 {
            Some(donation_raw)
        } else {
            None
        };
        let fee_address = decode_optional_address(r)?;
        let fee_raw = u16::consensus_decode(r)?;
        let fee = if fee_raw > 0 { Some(fee_raw) } else { None };

        let bitcoin_height = u64::consensus_decode(r)?;
        let coinbase_proof = CoinbaseProof::consensus_decode(r)?;
        let bch_coinbase = if declared_bch {
            Some(BchCoinbase::consensus_decode(r)?)
        } else {
            None
        };
        // `MergeMiningCommitment`'s decoder applies its format checks; the
        // empty commitment is written by leaving the field out, never this
        // way, so one share has one encoding.
        let pool_merge_mining = if pool_token_root {
            let commitment = MergeMiningCommitment::consensus_decode(r)?;
            if commitment.is_empty() {
                return Err(ParseFailed(
                    "a pool-built BCH header writes the empty commitment by leaving it out",
                ));
            }
            Some(commitment)
        } else {
            None
        };

        Ok(ShareHeader {
            prev_share_blockhash,
            uncles,
            miner_bitcoin_address,
            miner_address,
            bitcoin_header,
            bits,
            time,
            donation_address,
            donation,
            fee_address,
            fee,
            bitcoin_height,
            coinbase_proof,
            bch_coinbase,
            pool_merge_mining,
            share_version,
            asert_bits,
            wanted_bits,
            band_cap,
            payout_level,
            coinbase_limit,
            weak_ratio,
            weak_count,
            weak_asking,
            weak_root,
        })
    }
}

/// Decode a Bitcoin Cash header's payout level and coinbase limit, which
/// share one byte ([`read_payout_level_byte`]). A level below
/// [`MIN_PAYOUT_LEVEL`] or above [`MAX_PAYOUT_LEVEL`], and a limit before
/// share version 3, are refused: share-chain rules, so header sync, block
/// receipt, the store and a job token all refuse such a header the same way.
pub(crate) fn decode_payout_level<R: bitcoin::io::Read + ?Sized>(
    reader: &mut R,
    share_version: ShareVersion,
) -> Result<(u8, CoinbaseLimit), bitcoin::consensus::encode::Error> {
    read_payout_level_byte(u8::consensus_decode(reader)?, share_version.version)
}

/// A Bitcoin Cash payout level, or why `level` is not one. A weak share's
/// credit group carries the same byte and refuses it the same way.
pub(crate) fn checked_payout_level(level: u8) -> Result<u8, bitcoin::consensus::encode::Error> {
    if level > MAX_PAYOUT_LEVEL {
        return Err(ParseFailed("payout level above 7"));
    }
    if level < MIN_PAYOUT_LEVEL {
        return Err(ParseFailed(payout_level_below_minimum(level)));
    }
    Ok(level)
}

/// The refusal of a level below [`MIN_PAYOUT_LEVEL`], as the `&'static str`
/// `ParseFailed` keeps. The only such byte is 0, so one message covers it.
fn payout_level_below_minimum(level: u8) -> &'static str {
    static MESSAGE: OnceLock<String> = OnceLock::new();
    MESSAGE.get_or_init(|| payout_level_too_low(level)).as_str()
}

impl Encodable for ShareHeader {
    #[inline]
    fn consensus_encode<W: bitcoin::io::Write + ?Sized>(
        &self,
        w: &mut W,
    ) -> Result<usize, bitcoin::io::Error> {
        self.consensus_encode_with(w, true)
    }
}

impl Decodable for ShareHeader {
    #[inline]
    fn consensus_decode<R: bitcoin::io::Read + ?Sized>(
        r: &mut R,
    ) -> Result<Self, bitcoin::consensus::encode::Error> {
        Self::consensus_decode_with(r, true)
    }
}

/// Captures a block on the share chain.
///
/// This captures the share chain header and the list of transactions
/// for the share chain, as well as bitcoin compact block.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct ShareBlock {
    /// Header for the block
    #[serde(flatten)]
    pub header: ShareHeader,
    /// Share chain transactions - including the coinbase for the share.
    pub transactions: Vec<ShareTransaction>,
    /// Merkle path (branches) from coinbase position to the bitcoin
    /// merkle root. Used by validators to verify the bitcoin header's
    /// merkle_root matches the reconstructed coinbase.
    #[serde(default)]
    pub template_merkle_branches: Vec<TxMerkleNode>,
    /// The bitcoin coinbase the miner hashed: its scriptSig carries the aux
    /// flags, extranonce and nanosecond timestamp, and its outputs the payouts,
    /// the BIP141 witness commitment and the share commitment.
    ///
    /// Not part of the block hash. The proof of work fixes it instead: its
    /// txid must be the one the header's `coinbase_proof` gives, which the
    /// admission gate checks before the block is stored, so a copy with a
    /// different coinbase is a bad copy rather than another block.
    #[serde(default = "empty_bitcoin_coinbase")]
    pub bitcoin_coinbase: Transaction,
    /// The weak shares this share carries (`shares::weak`), at most
    /// `WEAK_CAP` of them in `WEAK_BYTES`. Not part of the block hash: the
    /// header commits to their count and the merkle root of their whole
    /// encodings, which the body check compares, so a copy with any field of
    /// any of them changed is a bad copy. The header also commits how many of
    /// them ask (`ShareHeader::weak_asking`), which validation counts from
    /// the carried weak shares. Encoded on Bitcoin Cash shares only; always
    /// empty on Bitcoin.
    #[serde(default)]
    pub weak_shares: Vec<WeakShare>,
    /// The carried weak shares after a node pruned them: their leaf root
    /// and summary, which the header's weak root commits
    /// (`shares::weak::PrunedWeakShares`). Set only on a body whose header
    /// commits weak shares and whose `weak_shares` is empty: a body served or
    /// read below one payout depth on a node that prunes them. Such a body
    /// passes the body check by its weak root alone, and is checked fully
    /// only with its weak shares whole.
    #[serde(skip)]
    pub pruned_weak_shares: Option<PrunedWeakShares>,
}

/// The bitcoin coinbase of a block written before `ShareBlock` carried one:
/// no inputs and no outputs, so it matches no proof and never validates.
pub(crate) fn empty_bitcoin_coinbase() -> Transaction {
    Transaction {
        version: bitcoin::transaction::Version::TWO,
        lock_time: bitcoin::absolute::LockTime::ZERO,
        input: Vec::new(),
        output: Vec::new(),
    }
}

/// The coinbase tag a share's bitcoin coinbase carries, its lines joined by
/// ` | `, as [`ShareBlock::coinbase_tag`] reads it. Taking the coinbase
/// alone lets a reader that holds only the stored coinbase
/// (`ChainStoreHandle::get_share_coinbase_tag`) skip loading the rest of
/// the share body.
pub fn coinbase_tag_of(coinbase: &Transaction) -> Option<String> {
    let fields = parse_bitcoin_coinbase_fields(coinbase).ok()?;
    (!fields.pool_signature.is_empty()).then(|| tag_text(&fields.pool_signature))
}

impl ShareBlock {
    /// Get difficulty for share header with given bitcoin network
    pub fn get_difficulty(&self, network: bitcoin::Network) -> u128 {
        self.header.bitcoin_header.difficulty(network)
    }

    /// True when this share's bitcoin header meets its claimed target.
    /// This is a block candidate, not evidence of BCHN acceptance.
    pub fn is_bitcoin_block(&self) -> bool {
        self.header.meets_bitcoin_difficulty()
    }

    /// Compute and return the block hash for this share block
    pub fn block_hash(&self) -> BlockHash {
        self.header.block_hash()
    }

    /// Size of the block's consensus encoding, measured without
    /// allocating. The node's in-memory queues and buffers of share blocks
    /// are bounded by it. Encoding into a sink cannot fail; if it ever did,
    /// the block counts as too large for any of them.
    pub fn encoded_size(&self) -> usize {
        self.consensus_encode(&mut bitcoin::io::sink())
            .unwrap_or(usize::MAX)
    }

    /// Merkle root over the block's transactions, coinbase first.
    ///
    /// Computed rather than carried on the header: the header binds the
    /// transactions through its proof's `share_witness_root` and the share
    /// coinbase it implies, so a stored root would add nothing the proof of
    /// work holds to. Returns `None` for a block with no transactions.
    pub fn merkle_root(&self) -> Option<TxMerkleNode> {
        bitcoin::merkle_tree::calculate_root(
            self.transactions
                .iter()
                .map(|transaction| transaction.compute_txid()),
        )
        .map(TxMerkleNode::from)
    }

    /// The coinbase tag of the bitcoin block this share carries, its lines
    /// joined by ` | `.
    ///
    /// Read from the stored coinbase itself, never from this node's config
    /// (`stratum::work::coinbase`, `parse_bitcoin_coinbase_fields`): the
    /// tag names the node that built the coinbase, which on this sharechain
    /// may be another operator's node. A coinbase whose scriptSig does not
    /// parse, or whose signature push is empty (a pre-tag block), has no
    /// tag to show: `None`.
    pub fn coinbase_tag(&self) -> Option<String> {
        coinbase_tag_of(&self.bitcoin_coinbase)
    }

    /// Build a genesis share block for a given network
    /// The bitcoin blockhash is hardcoded, so are the coinbase, nonce2, nonce, ntime, diff
    /// The workinfoid and clientid are 0 for genesis block on all networks
    pub fn build_genesis_for_network(
        network: bitcoin::Network,
    ) -> Result<Self, Box<dyn Error + Send + Sync>> {
        tracing::debug!("USING NETWORK {network}");
        assert!(
            network == bitcoin::Network::Signet
                || network == bitcoin::Network::Bitcoin
                || network == bitcoin::Network::Testnet4
                || network == bitcoin::Network::Regtest,
            "Network Testnet not yet supported"
        );
        let genesis_data = genesis::genesis_data(network).unwrap();
        ShareBlock::build_genesis(&genesis_data, network)
    }

    /// Build a genesis share chain block from the genesis data
    /// available in the source code.
    ///
    /// Uses network to create coinbase transaction for miner that
    /// mined genesis block. This is a NUMPS miner pubkey.
    fn build_genesis(
        genesis_data: &genesis::GenesisData,
        network: bitcoin::Network,
    ) -> Result<Self, Box<dyn Error + Send + Sync>> {
        let public_key = genesis_data
            .public_key
            .parse::<CompressedPublicKey>()
            .unwrap();
        let btcaddress = Address::p2wpkh(&public_key, network);
        // Genesis is the one place deriving the share address from the bitcoin
        // key is right: this is a NUMS key nobody can spend on either chain.
        let secp = Secp256k1::verification_only();
        let miner_address = P2PoolAddress::from_internal_key(
            public_key.0.x_only_public_key().0,
            None,
            network,
            &secp,
        )?
        .witness_program()
        .into();
        // panic here, as if the genesis block is bad, we bail at the start of the process
        let bitcoin_block: bitcoin::Block =
            match bitcoin::consensus::deserialize(genesis_data.bitcoin_block) {
                Ok(block) => block,
                Err(e) => {
                    tracing::error!("Failed to deserialize genesis block: {e}");
                    return Err("Invalid genesis block data".into());
                }
            };

        // The bitcoin block is deserialized before the coinbase is built,
        // because the share coinbase now carries its hash. Genesis is the one
        // share whose weak block is fixed data rather than mined.
        let coinbase = transactions::coinbase::build_sharechain_coinbase_transaction(
            &miner_address,
            bitcoin_block.header.block_hash(),
            &[],
        );
        let transactions = vec![ShareTransaction(coinbase)];

        let genesis_time = sim_overrides::genesis_timestamp(genesis_data);
        let genesis_bits = sim_overrides::anchor_target();

        let header = ShareHeader {
            prev_share_blockhash: BlockHash::all_zeros(),
            uncles: vec![],
            miner_bitcoin_address: btcaddress.into(),
            miner_address,
            bitcoin_header: bitcoin_block.header,
            time: genesis_time,
            bits: genesis_bits,
            donation_address: None,
            donation: None,
            fee_address: None,
            fee: None,
            bitcoin_height: genesis_data.bitcoin_height,
            // The genesis coinbase predates the share chain and carries no
            // commitment. Genesis is built locally and never verified.
            coinbase_proof: CoinbaseProof::default(),
            bch_coinbase: None,
            pool_merge_mining: None,
            share_version: ShareVersion::CURRENT,
            asert_bits: CompactTarget::default(),
            wanted_bits: CompactTarget::default(),
            band_cap: 0,
            payout_level: 0,
            coinbase_limit: CoinbaseLimit::NONE,
            weak_ratio: 0,
            weak_count: 0,
            weak_asking: 0,
            weak_root: sha256d::Hash::all_zeros(),
        };
        let bitcoin_coinbase = bitcoin_block
            .txdata
            .first()
            .cloned()
            .ok_or("Genesis bitcoin block has no coinbase")?;
        Ok(Self {
            header,
            transactions,
            template_merkle_branches: vec![],
            bitcoin_coinbase,
            weak_shares: Vec::new(),
            pruned_weak_shares: None,
        })
    }
}

/// Encode ShareBlock using rust-bitcoin Encodable support
///
/// We have a new type ShareTransaction and have to encode a vector of
/// `transactions` manually.
impl Encodable for ShareBlock {
    fn consensus_encode<W: bitcoin::io::Write + ?Sized>(
        &self,
        w: &mut W,
    ) -> Result<usize, bitcoin::io::Error> {
        let mut len = 0;
        len += self.header.consensus_encode(w)?;
        // Encode share transactions
        len += VarInt(self.transactions.len() as u64).consensus_encode(w)?;
        for tx in &self.transactions {
            len += tx.consensus_encode(w)?;
        }
        // Encode template merkle path
        len += VarInt(self.template_merkle_branches.len() as u64).consensus_encode(w)?;
        for node in &self.template_merkle_branches {
            len += node.consensus_encode(w)?;
        }
        len += self.bitcoin_coinbase.consensus_encode(w)?;
        if self.header.carries_band() {
            len += VarInt(self.weak_shares.len() as u64).consensus_encode(w)?;
            for weak_share in &self.weak_shares {
                len += weak_share.consensus_encode(w)?;
            }
            // A count of zero under a header that commits weak shares is
            // followed by one byte: 1 when their pruned form follows, their
            // leaf root and summary, and 0 when the body leaves them out, as
            // a share relayed with weak hashes does.
            if self.weak_shares.is_empty() && self.header.weak_count > 0 {
                match &self.pruned_weak_shares {
                    Some(pruned_weak_shares) => {
                        len += WEAK_SHARES_PRUNED.consensus_encode(w)?;
                        len += pruned_weak_shares.consensus_encode(w)?;
                    }
                    None => len += WEAK_SHARES_LEFT_OUT.consensus_encode(w)?,
                }
            }
        }
        Ok(len)
    }
}

/// The byte after a zero weak share count, under a header that commits weak
/// shares, of a body that leaves them out: a share relayed with weak hashes.
const WEAK_SHARES_LEFT_OUT: u8 = 0;

/// The byte after a zero weak share count, under a header that commits weak
/// shares, of a body whose weak shares were pruned: their leaf root and
/// summary follow (`PrunedWeakShares`).
const WEAK_SHARES_PRUNED: u8 = 1;

/// Decode ShareBlock using rust-bitcoin.
///
/// See comment on Encodable for handling `transactions`.
impl Decodable for ShareBlock {
    fn consensus_decode<R: bitcoin::io::Read + ?Sized>(
        r: &mut R,
    ) -> Result<Self, bitcoin::consensus::encode::Error> {
        let header = ShareHeader::consensus_decode(r)?;
        // Decode share transactions
        let tx_count = VarInt::consensus_decode(r)?.0 as usize;
        let max_capacity =
            bitcoin::consensus::encode::MAX_VEC_SIZE / 4 / mem::size_of::<ShareTransaction>();
        let mut transactions = Vec::with_capacity(core::cmp::min(tx_count, max_capacity));
        for _ in 0..tx_count {
            transactions.push(ShareTransaction::consensus_decode(r)?);
        }
        // Decode template merkle path
        let path_count = VarInt::consensus_decode(r)?.0 as usize;
        if path_count > maximum_merkle_branch_length(header.miner_address) {
            return Err(ParseFailed("template merkle path too long"));
        }
        let mut template_merkle_branches = Vec::with_capacity(path_count);
        for _ in 0..path_count {
            template_merkle_branches.push(TxMerkleNode::consensus_decode(r)?);
        }
        let bitcoin_coinbase = Transaction::consensus_decode(r)?;
        let weak_shares = if header.carries_band() {
            let weak_count = VarInt::consensus_decode(r)?.0 as usize;
            if weak_count > WEAK_CAP {
                return Err(ParseFailed("share block carries too many weak shares"));
            }
            let mut weak_shares = Vec::with_capacity(weak_count);
            for _ in 0..weak_count {
                weak_shares.push(WeakShare::consensus_decode(r)?);
            }
            weak_shares
        } else {
            Vec::new()
        };
        let pruned_weak_shares =
            if header.carries_band() && weak_shares.is_empty() && header.weak_count > 0 {
                match u8::consensus_decode(r)? {
                    WEAK_SHARES_LEFT_OUT => None,
                    WEAK_SHARES_PRUNED => Some(PrunedWeakShares::consensus_decode(r)?),
                    _ => return Err(ParseFailed("unknown form of left out weak shares")),
                }
            } else {
                None
            };
        Ok(ShareBlock {
            header,
            transactions,
            template_merkle_branches,
            bitcoin_coinbase,
            weak_shares,
            pruned_weak_shares,
        })
    }
}

/// A new type for vector of txids.
/// We then provide Encodable/Decodable for this.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Txids(pub Vec<Txid>);

impl Encodable for Txids {
    #[inline]
    fn consensus_encode<W: bitcoin::io::Write + ?Sized>(
        &self,
        w: &mut W,
    ) -> Result<usize, bitcoin::io::Error> {
        let mut len = 0;
        len += VarInt(self.0.len() as u64).consensus_encode(w)?;
        for c in self.0.iter() {
            len += c.consensus_encode(w)?;
        }
        Ok(len)
    }
}

impl Decodable for Txids {
    #[inline]
    fn consensus_decode_from_finite_reader<R: bitcoin::io::Read + ?Sized>(
        r: &mut R,
    ) -> Result<Self, bitcoin::consensus::encode::Error> {
        let len = VarInt::consensus_decode_from_finite_reader(r)?.0;
        // Do not allocate upfront more items than if the sequence of type
        // occupied roughly quarter a block. This should never be the case
        // for normal data, but even if that's not true - `push` will just
        // reallocate.
        // Note: OOM protection relies on reader eventually running out of
        // data to feed us.
        let max_capacity = bitcoin::consensus::encode::MAX_VEC_SIZE / 4 / mem::size_of::<Txid>();
        let mut ret = Txids(Vec::with_capacity(core::cmp::min(
            len as usize,
            max_capacity,
        )));
        for _ in 0..len {
            ret.0
                .push(Decodable::consensus_decode_from_finite_reader(r)?);
        }
        Ok(ret)
    }
}

/// A newtype for a vector of merkle branch nodes.
/// Provides Encodable/Decodable for storing in RocksDB.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MerkleBranches(pub Vec<TxMerkleNode>);

impl Encodable for MerkleBranches {
    #[inline]
    fn consensus_encode<W: bitcoin::io::Write + ?Sized>(
        &self,
        w: &mut W,
    ) -> Result<usize, bitcoin::io::Error> {
        let mut len = 0;
        len += VarInt(self.0.len() as u64).consensus_encode(w)?;
        for node in self.0.iter() {
            len += node.consensus_encode(w)?;
        }
        Ok(len)
    }
}

impl Decodable for MerkleBranches {
    #[inline]
    fn consensus_decode_from_finite_reader<R: bitcoin::io::Read + ?Sized>(
        r: &mut R,
    ) -> Result<Self, bitcoin::consensus::encode::Error> {
        let count = VarInt::consensus_decode_from_finite_reader(r)?.0 as usize;
        if count > MAX_COINBASE_MERKLE_BRANCH_LENGTH {
            return Err(bitcoin::consensus::encode::Error::ParseFailed(
                "template merkle branches too long",
            ));
        }
        let mut branches = Vec::with_capacity(count);
        for _ in 0..count {
            branches.push(TxMerkleNode::consensus_decode_from_finite_reader(r)?);
        }
        Ok(MerkleBranches(branches))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounting::OutputPair;
    use crate::accounting::payout::payout_distribution::{
        append_proportional_distribution, include_address_and_cut,
    };
    use crate::accounting::payout::payout_levels::MIN_PAYOUT_LEVEL;
    use crate::accounting::payout::sharechain_pplns::pplns_window::{
        COINBASE_MATURITY, PPLNS_WINDOW_SHARES,
    };
    use crate::shares::share_commitment::ShareCommitment;
    use crate::shares::share_version::{BCH_SHARE_VERSION_2, BCH_SHARE_VERSION_3};
    use crate::shares::transactions::coinbase::compute_witness_root;
    use crate::stratum::work::coinbase::{
        build_bitcoin_coinbase_transaction, parse_bitcoin_coinbase_fields,
    };
    use crate::stratum::work::gbt::compute_merkle_root_from_branches;
    use crate::test_utils::TestShareBlockBuilder;
    use crate::test_utils::{make_test_address, make_test_share_program};
    use bitcoin::Amount;
    use bitcoin::ScriptBuf;
    use bitcoin::consensus::{deserialize, serialize};
    use bitcoin::script::PushBytesBuf;
    use bitcoin::transaction::Version;
    use p2poolv2_wallet::share_owner::ShareOwner;
    use std::collections::HashMap;
    use std::str::FromStr;

    #[test]
    fn test_is_bitcoin_block() {
        // A default test share is not a mined bitcoin block: its bitcoin
        // header hash does not meet the network target.
        let share = TestShareBlockBuilder::new().build();
        assert!(!share.is_bitcoin_block());

        // The regtest genesis header meets its own (easy) target by
        // construction, so it reads as a found bitcoin block.
        let mut block_share = TestShareBlockBuilder::new().build();
        block_share.header.bitcoin_header =
            bitcoin::blockdata::constants::genesis_block(bitcoin::Network::Regtest).header;
        assert!(block_share.is_bitcoin_block());
    }

    /// A coinbase whose signature push holds the four tag lines reads back
    /// with them joined by ` | `, the spelling the log prints for this
    /// node's own tag.
    #[test]
    fn coinbase_tag_reads_the_lines_of_a_stored_tag() {
        let mut share = TestShareBlockBuilder::new().build();
        share.bitcoin_coinbase = build_bitcoin_coinbase_transaction(
            Version::TWO,
            &[OutputPair {
                address: make_test_address(1),
                amount: Amount::from_sat(5_000_000_000),
            }],
            1,
            PushBytesBuf::from(&[0u8]),
            None,
            b"P2Poolv2\x0fCyberAshven\x0fKnuth 1.7.0\x0fa0w7dk",
            None,
            0,
            None,
        )
        .unwrap();

        assert_eq!(
            share.coinbase_tag().as_deref(),
            Some("P2Poolv2 | CyberAshven | Knuth 1.7.0 | a0w7dk")
        );
    }

    /// An older coinbase with a plain pool signature, no separator lines,
    /// still reads as its text: it names who wrote it.
    #[test]
    fn coinbase_tag_reads_a_plain_pool_signature() {
        let share = TestShareBlockBuilder::new().build();

        assert_eq!(share.coinbase_tag().as_deref(), Some("P2Poolv2"));
    }

    /// A coinbase written before this chain carried a signature push at all
    /// has no tag to show.
    #[test]
    fn coinbase_tag_is_none_without_a_signature_push() {
        let mut share = TestShareBlockBuilder::new().build();
        // A scriptSig with the height push but nothing after it.
        share.bitcoin_coinbase.input[0].script_sig =
            ScriptBuf::from_bytes(vec![0x51 /* OP_1 = height 1 */]);

        assert_eq!(share.coinbase_tag(), None);
    }

    /// A coinbase this node cannot parse (here: no input at all) has no
    /// tag to show rather than a wrong one.
    #[test]
    fn coinbase_tag_is_none_for_an_unparseable_coinbase() {
        let mut share = TestShareBlockBuilder::new().build();
        share.bitcoin_coinbase = empty_bitcoin_coinbase();

        assert_eq!(share.coinbase_tag(), None);
    }

    /// A Bitcoin Cash header carries its share version right after its
    /// owner, eight bytes, and the proof of work binds it; a Bitcoin header
    /// carries none.
    #[test]
    fn bitcoin_cash_header_carries_and_binds_its_share_version() {
        let cash = ShareOwner::CashP2pkh([0x22; 20]);
        let share = TestShareBlockBuilder::new().share_owner(cash).build();
        CoinbaseProof::verify(&share.header, &share.template_merkle_branches).unwrap();
        assert_eq!(share.header.share_version, ShareVersion::CURRENT);

        let mut voting = share.header.clone();
        voting.share_version.desired_version += 1;
        let decoded: ShareHeader = deserialize(&serialize(&voting)).unwrap();
        assert_eq!(decoded, voting);
        assert_ne!(voting.block_hash(), share.header.block_hash());
        assert_eq!(
            serialize(&voting).len(),
            serialize(&share.header).len(),
            "the version is a fixed eight bytes"
        );
        assert!(CoinbaseProof::verify(&voting, &share.template_merkle_branches).is_err());

        let bitcoin = TestShareBlockBuilder::new().build().header;
        let mut bitcoin_voting = bitcoin.clone();
        bitcoin_voting.share_version.desired_version += 1;
        assert_eq!(serialize(&bitcoin_voting), serialize(&bitcoin));
        let decoded: ShareHeader = deserialize(&serialize(&bitcoin_voting)).unwrap();
        assert_eq!(decoded.share_version, ShareVersion::CURRENT);
    }

    /// A Bitcoin Cash header round-trips a heavier share's band: its
    /// minimum, the target its node wanted and its band cap.
    #[test]
    fn bitcoin_cash_header_round_trips_its_band() {
        let share = TestShareBlockBuilder::new()
            .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
            .bits(CompactTarget::from_consensus(0x1c10_0000))
            .band(
                CompactTarget::from_consensus(0x1c40_0000),
                CompactTarget::from_consensus(0x1c08_0000),
                4096,
            )
            .build();

        let decoded: ShareHeader = deserialize(&serialize(&share.header)).unwrap();

        assert_eq!(decoded, share.header);
        assert_eq!(
            decoded.asert_bits,
            CompactTarget::from_consensus(0x1c40_0000)
        );
        assert_eq!(
            decoded.wanted_bits,
            CompactTarget::from_consensus(0x1c08_0000)
        );
        assert_eq!(decoded.band_cap, 4096);
        assert_eq!(decoded.minimum_bits(), decoded.asert_bits);
        CoinbaseProof::verify(&share.header, &share.template_merkle_branches).unwrap();
    }

    /// The band is a fixed twelve bytes the proof of work binds: another
    /// wanted target or band cap is another share hash and fails the
    /// coinbase proof.
    #[test]
    fn bitcoin_cash_header_binds_its_band() {
        let share = TestShareBlockBuilder::new()
            .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
            .build();
        let mut wanting_more = share.header.clone();
        wanting_more.wanted_bits = CompactTarget::from_consensus(0x1c08_0000);
        let mut wider = share.header.clone();
        wider.band_cap = 2048;

        assert_ne!(wanting_more.block_hash(), share.header.block_hash());
        assert_ne!(wider.block_hash(), share.header.block_hash());
        assert_eq!(serialize(&wider).len(), serialize(&share.header).len());
        assert!(CoinbaseProof::verify(&wanting_more, &share.template_merkle_branches).is_err());
        assert!(CoinbaseProof::verify(&wider, &share.template_merkle_branches).is_err());
    }

    /// A Bitcoin Cash header round-trips its weak ratio, the count and root
    /// of the weak shares it carries and how many of them ask, and its block
    /// round-trips them.
    #[test]
    fn bitcoin_cash_share_round_trips_its_weak_shares() {
        let weak_share = crate::shares::weak::WeakShare {
            header: TestShareBlockBuilder::new()
                .share_owner(ShareOwner::CashP2pkh([0x33; 20]))
                .nonce(7)
                .build()
                .header,
            coinbase_script_sig: ScriptBuf::from_bytes(vec![0x51; 20]),
            coinbase_value: 625_000_000,
            merkle_branch: vec![TxMerkleNode::all_zeros()],
        };
        let share = TestShareBlockBuilder::new()
            .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
            .weak_ratio(256_000)
            .weak_shares(vec![weak_share.clone()])
            .weak_asking(1)
            .build();

        let decoded: ShareBlock = deserialize(&serialize(&share)).unwrap();

        assert_eq!(decoded, share);
        assert_eq!(decoded.header.weak_ratio, 256_000);
        assert_eq!(decoded.header.weak_count, 1);
        assert_eq!(decoded.header.weak_asking, 1);
        assert_eq!(
            decoded.header.weak_root,
            crate::shares::weak::weak_root(std::slice::from_ref(&weak_share))
        );
        assert_eq!(decoded.weak_shares, vec![weak_share]);
        CoinbaseProof::verify(&share.header, &share.template_merkle_branches).unwrap();
    }

    /// The weak fields are bound by the proof of work: another ratio, count
    /// or number asking is another share hash and fails the coinbase proof.
    #[test]
    fn bitcoin_cash_header_binds_its_weak_shares() {
        let share = TestShareBlockBuilder::new()
            .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
            .build();
        let mut easier = share.header.clone();
        easier.weak_ratio -= 1;
        let mut counted = share.header.clone();
        counted.weak_count = 1;
        let mut asking = counted.clone();
        asking.weak_asking = 1;

        assert_ne!(easier.block_hash(), share.header.block_hash());
        assert_ne!(asking.block_hash(), counted.block_hash());
        assert_eq!(serialize(&asking).len(), serialize(&counted).len());
        assert!(CoinbaseProof::verify(&easier, &share.template_merkle_branches).is_err());
        assert!(CoinbaseProof::verify(&counted, &share.template_merkle_branches).is_err());
        assert!(CoinbaseProof::verify(&asking, &share.template_merkle_branches).is_err());
    }

    /// A header counts at most as many asking weak shares as it carries: one
    /// counting more does not decode, wherever a header is read.
    #[test]
    fn a_header_counting_more_asking_weak_shares_than_it_carries_does_not_decode() {
        let mut header = TestShareBlockBuilder::new()
            .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
            .build()
            .header;
        header.weak_count = 3;
        header.weak_asking = 3;
        let decoded: ShareHeader = deserialize(&serialize(&header)).unwrap();
        assert_eq!(decoded.weak_asking, 3);

        header.weak_asking = 4;
        let error = deserialize::<ShareHeader>(&serialize(&header)).unwrap_err();
        assert!(
            error.to_string().contains("more asking weak shares"),
            "{error}"
        );
    }

    /// A header commits at most `WEAK_CAP` (640) carried weak shares, and a
    /// body carries at most as many: one more does not decode.
    #[test]
    fn a_share_carrying_more_weak_shares_than_the_cap_does_not_decode() {
        let weak_share = crate::shares::weak::WeakShare {
            header: TestShareBlockBuilder::new()
                .share_owner(ShareOwner::CashP2pkh([0x33; 20]))
                .build()
                .header,
            coinbase_script_sig: ScriptBuf::new(),
            coinbase_value: 1,
            merkle_branch: Vec::new(),
        };
        let mut share = TestShareBlockBuilder::new()
            .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
            .build();
        share.header.weak_count = WEAK_CAP as u16;
        share.header.weak_asking = 11;
        share.weak_shares = vec![weak_share.clone(); WEAK_CAP];
        assert_eq!(WEAK_CAP, 640);

        let decoded: ShareBlock = deserialize(&serialize(&share)).unwrap();
        assert_eq!(decoded.weak_shares.len(), WEAK_CAP);

        share.weak_shares.push(weak_share);
        let error = deserialize::<ShareBlock>(&serialize(&share)).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("share block carries too many weak shares"),
            "{error}"
        );

        share.header.weak_count = WEAK_CAP as u16 + 1;
        let error = deserialize::<ShareHeader>(&serialize(&share.header)).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("share header carries too many weak shares"),
            "{error}"
        );
    }

    /// More than `WEAK_IDLE_CAP` (64) weak shares only while more than one
    /// in 64 of them ask: a header counting fewer asking ones does not
    /// decode, wherever a header is read.
    #[test]
    fn a_header_carrying_more_than_64_weak_shares_needs_enough_asking() {
        let mut header = TestShareBlockBuilder::new()
            .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
            .build()
            .header;
        let decodes = |header: &ShareHeader| deserialize::<ShareHeader>(&serialize(header));

        for (weak_count, weak_asking, allowed) in [
            (64, 0, true),
            (65, 1, false),
            (65, 2, true),
            (127, 2, true),
            (128, 2, false),
            (640, 10, false),
            (640, 11, true),
        ] {
            header.weak_count = weak_count;
            header.weak_asking = weak_asking;
            match decodes(&header) {
                Ok(decoded) => {
                    assert!(allowed, "{weak_count} with {weak_asking} asking decoded");
                    assert_eq!(decoded.weak_count, weak_count);
                }
                Err(error) => {
                    assert!(!allowed, "{weak_count} with {weak_asking} asking: {error}");
                    assert!(
                        error.to_string().contains("than its asking ones allow"),
                        "{error}"
                    );
                }
            }
        }
    }

    /// A Bitcoin header and block carry no weak shares: nothing is encoded,
    /// and they decode as zero and empty.
    #[test]
    fn bitcoin_share_carries_no_weak_shares() {
        let bitcoin = TestShareBlockBuilder::new().build();
        let mut weak = bitcoin.clone();
        weak.header.weak_ratio = 256_000;
        weak.header.weak_count = 3;
        weak.header.weak_asking = 2;

        assert_eq!(serialize(&weak), serialize(&bitcoin));
        let decoded: ShareBlock = deserialize(&serialize(&weak)).unwrap();
        assert_eq!(decoded.header.weak_ratio, 0);
        assert_eq!(decoded.header.weak_count, 0);
        assert_eq!(decoded.header.weak_asking, 0);
        assert!(decoded.weak_shares.is_empty());
    }

    /// A Bitcoin header carries no band: it is not encoded, and decodes as
    /// zero, with the share's bits as its minimum.
    #[test]
    fn bitcoin_header_carries_no_band() {
        let bitcoin = TestShareBlockBuilder::new().build().header;
        let mut banded = bitcoin.clone();
        banded.wanted_bits = CompactTarget::from_consensus(0x1c08_0000);
        banded.band_cap = 2048;

        assert_eq!(serialize(&banded), serialize(&bitcoin));
        let decoded: ShareHeader = deserialize(&serialize(&banded)).unwrap();
        assert_eq!(decoded.band_cap, 0);
        assert_eq!(decoded.wanted_bits, CompactTarget::default());
        assert_eq!(decoded.minimum_bits(), decoded.bits);
    }

    /// A Bitcoin Cash header round-trips its payout level, one byte after
    /// the band, and its coinbase proof holds: the commitment carries it.
    #[test]
    fn bitcoin_cash_header_round_trips_its_payout_level() {
        let share = TestShareBlockBuilder::new()
            .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
            .payout_level(6)
            .build();
        let defaulted = TestShareBlockBuilder::new()
            .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
            .build();

        let decoded: ShareHeader = deserialize(&serialize(&share.header)).unwrap();

        assert_eq!(decoded, share.header);
        assert_eq!(decoded.payout_level, 6);
        assert_eq!(
            serialize(&share.header).len(),
            serialize(&defaulted.header).len()
        );
        CoinbaseProof::verify(&share.header, &share.template_merkle_branches).unwrap();
    }

    /// The proof of work fixes the payout level: another level is another
    /// share hash and fails the coinbase proof.
    #[test]
    fn bitcoin_cash_header_binds_its_payout_level() {
        let share = TestShareBlockBuilder::new()
            .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
            .payout_level(5)
            .build();
        let mut lower = share.header.clone();
        lower.payout_level = 4;

        assert_ne!(lower.block_hash(), share.header.block_hash());
        assert!(CoinbaseProof::verify(&lower, &share.template_merkle_branches).is_err());
    }

    /// A Bitcoin Cash share of `version` at payout level 6 with `limit` on
    /// its coinbase.
    fn share_with_coinbase_limit(version: u32, limit: CoinbaseLimit) -> ShareBlock {
        TestShareBlockBuilder::new()
            .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
            .share_version(ShareVersion {
                version,
                desired_version: BCH_SHARE_VERSION_3,
            })
            .payout_level(6)
            .coinbase_limit(limit)
            .build()
    }

    /// A header of share version 3 round-trips its coinbase limit in the
    /// byte its payout level takes, and its coinbase proof holds: the
    /// commitment carries it.
    #[test]
    fn a_header_of_version_three_round_trips_its_coinbase_limit() {
        let limit = CoinbaseLimit::at_most(6_000).unwrap();
        let share = share_with_coinbase_limit(BCH_SHARE_VERSION_3, limit);
        let unlimited = share_with_coinbase_limit(BCH_SHARE_VERSION_3, CoinbaseLimit::NONE);

        let decoded: ShareHeader = deserialize(&serialize(&share.header)).unwrap();

        assert_eq!(decoded, share.header);
        assert_eq!(decoded.coinbase_limit, limit);
        assert_eq!(decoded.payout_level, 6);
        assert_eq!(
            serialize(&share.header).len(),
            serialize(&unlimited.header).len()
        );
        CoinbaseProof::verify(&share.header, &share.template_merkle_branches).unwrap();
    }

    /// The proof of work fixes the coinbase limit: without it, or with
    /// another, the header is another share and fails the coinbase proof.
    #[test]
    fn a_header_binds_its_coinbase_limit() {
        let share =
            share_with_coinbase_limit(BCH_SHARE_VERSION_3, CoinbaseLimit::at_most(6_000).unwrap());
        let mut without = share.header.clone();
        without.coinbase_limit = CoinbaseLimit::NONE;

        assert_ne!(without.block_hash(), share.header.block_hash());
        assert!(CoinbaseProof::verify(&without, &share.template_merkle_branches).is_err());
    }

    /// Before share version 3 no share may limit its coinbase: such a header
    /// does not decode, as before version 3 existed.
    #[test]
    fn a_header_of_version_two_with_a_coinbase_limit_does_not_decode() {
        let share =
            share_with_coinbase_limit(BCH_SHARE_VERSION_2, CoinbaseLimit::at_most(6_000).unwrap());

        let error = deserialize::<ShareHeader>(&serialize(&share.header)).unwrap_err();

        assert!(
            error.to_string().contains("payout level above 7"),
            "{error}"
        );
    }

    /// Without a limit a header of version 3 differs from one of version 2
    /// in its share version alone, so a node that does not know version 3
    /// reads it and tells its operator to upgrade.
    #[test]
    fn a_header_without_a_coinbase_limit_encodes_as_one_of_version_two() {
        let mut header = share_with_coinbase_limit(BCH_SHARE_VERSION_2, CoinbaseLimit::NONE).header;
        let version_two = serialize(&header);
        header.share_version.version = BCH_SHARE_VERSION_3;
        let version_three = serialize(&header);

        let differing = version_two
            .iter()
            .zip(&version_three)
            .filter(|(two, three)| two != three)
            .count();
        assert_eq!(version_two.len(), version_three.len());
        assert_eq!(differing, 1);
    }

    /// A stored or displayed header without a limit names none, as before
    /// the field existed, and reads back as having none.
    #[test]
    fn a_header_without_a_coinbase_limit_names_none_in_json() {
        let header = share_with_coinbase_limit(BCH_SHARE_VERSION_3, CoinbaseLimit::NONE).header;

        let json = serde_json::to_value(&header).unwrap();

        assert!(json.get("coinbase_limit").is_none(), "{json}");
        assert_eq!(serde_json::from_value::<ShareHeader>(json).unwrap(), header);
    }

    /// A Bitcoin Cash header claiming a payout level above 7 does not
    /// decode, so header sync, block receipt and the store refuse it alike.
    #[test]
    fn a_bitcoin_cash_header_above_level_seven_does_not_decode() {
        let mut header = TestShareBlockBuilder::new()
            .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
            .build()
            .header;
        header.payout_level = 8;

        let error = deserialize::<ShareHeader>(&serialize(&header)).unwrap_err();

        assert!(
            error.to_string().contains("payout level above 7"),
            "{error}"
        );
    }

    #[test]
    fn a_bitcoin_cash_header_at_level_seven_decodes() {
        let mut header = TestShareBlockBuilder::new()
            .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
            .build()
            .header;
        header.payout_level = 7;

        let decoded: ShareHeader = deserialize(&serialize(&header)).unwrap();

        assert_eq!(decoded.payout_level, 7);
    }

    /// A Bitcoin Cash header at level 0 does not decode: that level paid 546
    /// satoshis, below dust once the payout tree's fee is taken. The lowest
    /// level does decode.
    #[test]
    fn a_bitcoin_cash_header_below_the_lowest_level_does_not_decode() {
        use crate::accounting::payout::payout_levels::{MIN_PAYOUT_LEVEL, payout_level_too_low};

        let header = TestShareBlockBuilder::new()
            .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
            .payout_level(0)
            .build()
            .header;
        let error = deserialize::<ShareHeader>(&serialize(&header)).unwrap_err();

        assert!(
            error.to_string().contains(&payout_level_too_low(0)),
            "level 0 refused: {error}"
        );

        let lowest = TestShareBlockBuilder::new()
            .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
            .payout_level(MIN_PAYOUT_LEVEL)
            .build()
            .header;
        let decoded: ShareHeader = deserialize(&serialize(&lowest)).unwrap();
        assert_eq!(
            decoded.payout_level, MIN_PAYOUT_LEVEL,
            "lowest level accepted"
        );
    }

    /// A Bitcoin header carries no payout level: it is not encoded, and
    /// decodes as 0. Level 0 stays valid because the header never carried one.
    #[test]
    fn bitcoin_header_carries_no_payout_level() {
        let bitcoin = TestShareBlockBuilder::new().build().header;
        let mut leveled = bitcoin.clone();
        leveled.payout_level = 7;

        assert_eq!(serialize(&leveled), serialize(&bitcoin));
        let decoded: ShareHeader = deserialize(&serialize(&leveled)).unwrap();
        assert_eq!(decoded.payout_level, 0, "bitcoin header decodes as 0");
    }

    /// A header naming more uncles than a share may does not decode, so a
    /// peer cannot make a node hold thousands of uncle hashes before any rule
    /// is checked. The most a share may name still decodes.
    #[test]
    fn a_header_naming_too_many_uncles_does_not_decode() {
        let mut header = TestShareBlockBuilder::new().build().header;
        header.uncles = vec![BlockHash::from_byte_array([0x33; 32]); MAX_UNCLES + 1];
        let error = deserialize::<ShareHeader>(&serialize(&header)).unwrap_err();

        assert!(
            error.to_string().contains("more uncles than a share may"),
            "{} uncles: {error}",
            MAX_UNCLES + 1
        );

        header.uncles = vec![BlockHash::from_byte_array([0x33; 32]); MAX_UNCLES];
        let decoded: ShareHeader = deserialize(&serialize(&header)).unwrap();
        assert_eq!(decoded.uncles.len(), MAX_UNCLES, "{MAX_UNCLES} uncles");
    }

    /// A Bitcoin header built at level 0 is still accepted: Bitcoin shares
    /// carry no payout level, so the decoded 0 is not a Bitcoin Cash level.
    #[test]
    fn a_bitcoin_header_at_level_zero_is_accepted() {
        let header = TestShareBlockBuilder::new().payout_level(0).build().header;
        let decoded: ShareHeader = deserialize(&serialize(&header)).unwrap();

        assert_eq!(decoded.payout_level, 0, "bitcoin level 0");
    }

    /// A share is a token share exactly when its commitment is not the
    /// exact empty one: pool-built shares and declared shares with the empty
    /// commitment are no-token shares.
    #[test]
    fn token_share_test_reads_the_exact_empty_commitment() {
        let mut header = TestShareBlockBuilder::new().build().header;
        assert!(!share_has_token_commitment(&header));
        assert_eq!(
            header.merge_mining_commitment(),
            MergeMiningCommitment::EMPTY
        );
        let mut declared = crate::shares::bch_coinbase::BchCoinbase {
            prefix: vec![0x51],
            merge_mining: MergeMiningCommitment::empty(),
        };
        header.bch_coinbase = Some(declared.clone());
        assert!(!share_has_token_commitment(&header));
        declared.merge_mining = MergeMiningCommitment {
            root: [0x01; 32],
            height: 0,
            salt: 0,
        };
        header.bch_coinbase = Some(declared);
        assert!(share_has_token_commitment(&header));
    }

    /// A pool-built share whose node merge-mines tokens for its miner is a
    /// token share, and reads its root from `pool_merge_mining`.
    #[test]
    fn a_pool_built_token_root_makes_a_token_share() {
        let mut header = TestShareBlockBuilder::new().build().header;
        header.miner_address = ShareOwner::CashP2pkh([0x22; 20]);
        let root = MergeMiningCommitment {
            root: [0x44; 32],
            height: 1,
            salt: 3,
        };
        header.pool_merge_mining = Some(root);
        assert!(share_has_token_commitment(&header));
        assert_eq!(header.merge_mining_commitment(), root);
        assert_eq!(header.check_pool_merge_mining(), Ok(()));
    }

    /// A pool-built token root travels in the header: it round-trips, it
    /// changes the share hash, and it is decoded only in its canonical
    /// form, beside a Bitcoin Cash owner and never as the empty commitment.
    #[test]
    fn a_pool_built_token_root_round_trips_in_its_canonical_form() {
        let mut header = TestShareBlockBuilder::new().build().header;
        header.miner_address = ShareOwner::CashP2pkh([0x22; 20]);
        header.payout_level = MIN_PAYOUT_LEVEL;
        let without = header.block_hash();
        header.pool_merge_mining = Some(MergeMiningCommitment {
            root: [0x44; 32],
            height: 1,
            salt: 3,
        });
        let encoded = serialize(&header);
        assert_eq!(deserialize::<ShareHeader>(&encoded).unwrap(), header);
        assert_ne!(header.block_hash(), without);

        let mut empty = header.clone();
        empty.pool_merge_mining = Some(MergeMiningCommitment::EMPTY);
        assert!(deserialize::<ShareHeader>(&serialize(&empty)).is_err());
        assert!(empty.check_pool_merge_mining().is_err());

        let mut tall = header.clone();
        tall.pool_merge_mining = Some(MergeMiningCommitment {
            root: [0x44; 32],
            height: 17,
            salt: 3,
        });
        assert!(deserialize::<ShareHeader>(&serialize(&tall)).is_err());
        assert!(tall.check_pool_merge_mining().is_err());

        let mut bitcoin = header.clone();
        bitcoin.miner_address = make_test_share_program(1).into();
        assert!(deserialize::<ShareHeader>(&serialize(&bitcoin)).is_err());
        assert!(bitcoin.check_pool_merge_mining().is_err());

        let mut both = header;
        both.bch_coinbase = Some(crate::shares::bch_coinbase::BchCoinbase {
            prefix: vec![0x51],
            merge_mining: MergeMiningCommitment::empty(),
        });
        assert!(both.check_pool_merge_mining().is_err());
    }

    #[test]
    fn bch_share_block_and_stored_branch_round_trip_32_levels() {
        let mut share = TestShareBlockBuilder::new().build();
        share.header.miner_address = ShareOwner::CashP2pkh([0x11; 20]);
        share.header.payout_level = MIN_PAYOUT_LEVEL;
        share.template_merkle_branches = vec![TxMerkleNode::all_zeros(); 32];
        let decoded: ShareBlock = deserialize(&serialize(&share)).unwrap();
        assert_eq!(decoded, share);
        let stored = MerkleBranches(share.template_merkle_branches);
        let decoded: MerkleBranches = deserialize(&serialize(&stored)).unwrap();
        assert_eq!(decoded, stored);
    }

    #[test]
    fn test_build_genesis_share_header() {
        let share = ShareBlock::build_genesis_for_network(bitcoin::Network::Signet).unwrap();

        assert!(share.header.uncles.is_empty());
        // Verify the genesis address is derived from the known pubkey
        let expected_pubkey = "02ac493f2130ca56cb5c3a559860cef9a84f90b5a85dfe4ec6e6067eeee17f4d2d"
            .parse::<CompressedPublicKey>()
            .unwrap();
        let expected_bitcoin_address = Address::p2wpkh(&expected_pubkey, bitcoin::Network::Signet);
        assert_eq!(
            share.header.miner_bitcoin_address,
            PayoutAddress::from(&expected_bitcoin_address)
        );
        assert_eq!(share.transactions.len(), 1);
        assert!(share.transactions[0].is_coinbase());
        // payout output + BIP141 witness commitment output
        assert_eq!(share.transactions[0].output.len(), 2);
        assert_eq!(share.transactions[0].input.len(), 1);

        let output = &share.transactions[0].output[0];
        assert_eq!(output.value.to_sat(), 100_000_000);

        // The share coinbase pays the share chain miner address; the bitcoin address
        // is the payout identity on bitcoin and is not this output.
        assert_eq!(
            output.script_pubkey,
            share.header.miner_address.script_pubkey()
        );
        assert_ne!(
            output.script_pubkey,
            expected_bitcoin_address.script_pubkey(),
            "the two chains must not share an output script"
        );
        assert_eq!(
            share.header.bitcoin_header.block_hash().to_string(),
            "00000008819873e925422c1ff0f99f7cc9bbb232af63a077a480a3633bee1ef6"
        );
    }

    #[test]
    fn test_share_block_new_includes_coinbase_transaction() {
        let share_block = TestShareBlockBuilder::new().build();

        // Verify the coinbase transaction exists and has expected properties.
        // The share coinbase has two outputs: the payout and the BIP141
        // witness commitment.
        assert!(share_block.transactions[0].is_coinbase());
        assert_eq!(share_block.transactions[0].output.len(), 2);
        assert_eq!(share_block.transactions[0].input.len(), 1);

        let output = &share_block.transactions[0].output[0];
        assert_eq!(output.value.to_sat(), 100_000_000);

        // Verify the output script matches the builder's share chain address
        assert_eq!(
            output.script_pubkey,
            share_block.header.miner_address.script_pubkey()
        );
    }

    #[test]
    fn test_share_block_new() {
        // Create test data
        let prev_share_blockhash =
            "0000000086704a35f17580d06f76d4c02d2b1f68774800675fb45f0411205bb4";
        let uncles = vec![
            BlockHash::from_str("00000008819873e925422c1ff0f99f7cc9bbb232af63a077a480a3633bee1ef6")
                .unwrap(),
        ];
        let miner_pubkey = "020202020202020202020202020202020202020202020202020202020202020202";

        // Create a bitcoin block header
        let share_block = TestShareBlockBuilder::new()
            .prev_share_blockhash(prev_share_blockhash.into())
            .uncles(uncles)
            .miner_pubkey(miner_pubkey)
            .build();

        // Verify transactions include coinbase
        assert_eq!(share_block.transactions.len(), 1);
        assert!(share_block.transactions[0].is_coinbase());

        // The merkle root is computed from the transactions, coinbase first.
        let expected_merkle_root: TxMerkleNode = bitcoin::merkle_tree::calculate_root(
            share_block.transactions.iter().map(|tx| tx.compute_txid()),
        )
        .unwrap()
        .into();
        assert_eq!(share_block.merkle_root(), Some(expected_merkle_root));
    }

    #[test]
    fn test_from_commitment_and_header() {
        let bitcoin_header = TestShareBlockBuilder::new().build().header.bitcoin_header;
        let pubkey = "020202020202020202020202020202020202020202020202020202020202020202"
            .parse::<CompressedPublicKey>()
            .unwrap();
        let btcaddress = Address::p2wpkh(&pubkey, bitcoin::Network::Signet);

        let share_address = make_test_share_program(1);
        let commitment = ShareCommitment {
            miner_address: share_address.into(),
            share_witness_root: compute_witness_root(&[]),
            prev_share_blockhash: BlockHash::from_str(
                "0000000086704a35f17580d06f76d4c02d2b1f68774800675fb45f0411205bb4",
            )
            .unwrap(),
            uncles: vec![],
            miner_bitcoin_address: btcaddress.into(),
            bits: CompactTarget::from_consensus(0x1b4188f5),
            time: 1700000000,
            donation_address: None,
            donation: None,
            fee_address: None,
            fee: None,
            bch_coinbase: None,
            pool_merge_mining: None,
            share_version: ShareVersion::CURRENT,
            asert_bits: CompactTarget::default(),
            wanted_bits: CompactTarget::default(),
            band_cap: 0,
            payout_level: 0,
            coinbase_limit: CoinbaseLimit::NONE,
            weak_ratio: 0,
            weak_count: 0,
            weak_asking: 0,
            weak_root: sha256d::Hash::all_zeros(),
        };

        let cloned = commitment.clone();
        let header = ShareHeader::from_commitment_and_header(
            commitment,
            bitcoin_header,
            1,
            CoinbaseProof::default(),
        );

        assert_eq!(header.prev_share_blockhash, cloned.prev_share_blockhash);
        assert_eq!(header.uncles, cloned.uncles);
        assert_eq!(header.miner_bitcoin_address, cloned.miner_bitcoin_address);
        assert_eq!(header.miner_address, cloned.miner_address);
        assert_eq!(header.bitcoin_header, bitcoin_header);
        assert_eq!(header.bits, cloned.bits);
        assert_eq!(header.time, cloned.time);

        let hashed = cloned.hash();
        assert_ne!(hashed, bitcoin::hashes::sha256::Hash::all_zeros());
    }

    #[test]
    fn test_share_block_encode_decode_share_transaction_correctly() {
        // Build a share block with transactions
        let original = TestShareBlockBuilder::new()
            .prev_share_blockhash(
                "0000000086704a35f17580d06f76d4c02d2b1f68774800675fb45f0411205bb4".to_string(),
            )
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .build();

        // Verify we have share transactions
        assert!(!original.transactions.is_empty());
        assert!(original.transactions[0].is_coinbase());

        // Encode to bytes
        let encoded = serialize(&original);

        // Decode back
        let decoded: ShareBlock = deserialize(&encoded).expect("Failed to decode ShareBlock");

        // Verify share transactions match (comparing inner Transaction)
        for (orig_tx, decoded_tx) in original
            .transactions
            .iter()
            .zip(decoded.transactions.iter())
        {
            assert_eq!(orig_tx.compute_txid(), decoded_tx.compute_txid());
            assert_eq!(orig_tx.0, decoded_tx.0);
        }
    }

    /// Addresses encode as a network class and script and decode to the same
    /// `Address`, so the header and its hash round-trip.
    #[test]
    fn test_share_header_round_trips_mainnet_segwit_address() {
        let mut header = TestShareBlockBuilder::new().build().header;
        header.miner_bitcoin_address =
            Address::from_str("bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4")
                .unwrap()
                .assume_checked()
                .into();
        let decoded: ShareHeader = deserialize(&serialize(&header)).unwrap();
        assert_eq!(decoded, header);
        assert_eq!(decoded.block_hash(), header.block_hash());
    }

    #[test]
    fn test_share_header_round_trips_testnet_segwit_address() {
        let mut header = TestShareBlockBuilder::new().build().header;
        header.miner_bitcoin_address =
            Address::from_str("tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx")
                .unwrap()
                .assume_checked()
                .into();
        let decoded: ShareHeader = deserialize(&serialize(&header)).unwrap();
        assert_eq!(decoded, header);
    }

    #[test]
    fn test_share_header_round_trips_regtest_segwit_address() {
        let mut header = TestShareBlockBuilder::new().build().header;
        header.miner_bitcoin_address =
            Address::p2wsh(&ScriptBuf::new(), bitcoin::Network::Regtest).into();
        let decoded: ShareHeader = deserialize(&serialize(&header)).unwrap();
        assert_eq!(decoded, header);
    }

    #[test]
    fn test_share_header_round_trips_mainnet_legacy_address() {
        let mut header = TestShareBlockBuilder::new().build().header;
        header.miner_bitcoin_address = Address::from_str("1HpRF3JgafxaqjhMEjLNbevpRVvAp15t3A")
            .unwrap()
            .assume_checked()
            .into();
        let decoded: ShareHeader = deserialize(&serialize(&header)).unwrap();
        assert_eq!(decoded, header);
    }

    #[test]
    fn test_share_header_round_trips_donation_and_fee_addresses() {
        let mut header = TestShareBlockBuilder::new().build().header;
        header.donation_address = Some(
            Address::from_str("tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx")
                .unwrap()
                .assume_checked()
                .into(),
        );
        header.donation = Some(200);
        header.fee_address =
            Some(Address::p2wsh(&ScriptBuf::new(), bitcoin::Network::Regtest).into());
        header.fee = Some(100);
        let decoded: ShareHeader = deserialize(&serialize(&header)).unwrap();
        assert_eq!(decoded, header);
    }

    /// A P2SH32 payout encodes as its network class and 35-byte script, the
    /// same layout as every other payout, and decodes to the same payout.
    #[test]
    fn test_share_header_round_trips_p2sh32_payouts() {
        let mut header = TestShareBlockBuilder::new().build().header;
        header.miner_bitcoin_address = PayoutAddress::p2sh32([0x31; 32], bitcoin::Network::Regtest);
        header.fee_address = Some(PayoutAddress::p2sh32([0x42; 32], bitcoin::Network::Regtest));
        header.fee = Some(100);
        let bytes = serialize(&header);
        let decoded: ShareHeader = deserialize(&bytes).unwrap();
        assert_eq!(decoded, header);
        assert_eq!(decoded.block_hash(), header.block_hash());
        assert!(decoded.miner_bitcoin_address.is_p2sh32());

        let mut encoded = Vec::new();
        encode_address(&header.miner_bitcoin_address, &mut encoded).unwrap();
        let mut expected = vec![ADDRESS_NETWORK_REGTEST, 35, 0xaa, 0x20];
        expected.extend_from_slice(&[0x31; 32]);
        expected.push(0x87);
        assert_eq!(encoded, expected);
    }

    #[test]
    fn test_fixture_coinbase_reconstruction_matches_bitcoin_merkle_root() {
        let fixture_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../p2poolv2_tests/test_data/share_sync/share_blocks.json");
        let json_string =
            std::fs::read_to_string(&fixture_path).expect("Failed to read share_blocks fixture");
        let blocks: Vec<ShareBlock> =
            serde_json::from_str(&json_string).expect("Failed to parse share_blocks fixture");

        let network = bitcoin::Network::Signet;
        let difficulty_scale: u128 = 10;

        // Build PPLNS distribution matching the production PplnsWindow logic:
        // skip the shares below the block that are not yet mature for it, then
        // pay the next PPLNS_WINDOW_SHARES shares, each weighted by its share
        // chain difficulty (from header.bits). The fixture chain is shorter than
        // COINBASE_MATURITY, so its shares are all always mature and every
        // prior share is paid.
        for (index, block) in blocks.iter().enumerate().skip(1) {
            let header = &block.header;

            // The block at fixture index `index` is at share chain height `index`.
            let immature_share_count =
                (COINBASE_MATURITY - 1).min(index.saturating_sub(COINBASE_MATURITY));
            let mut address_difficulty_map: HashMap<PayoutAddress, u128> =
                HashMap::with_capacity(4);
            for prior_index in (0..index)
                .rev()
                .skip(immature_share_count)
                .take(PPLNS_WINDOW_SHARES)
            {
                let prior_header = &blocks[prior_index].header;
                let share_difficulty = prior_header.get_difficulty(network);
                *address_difficulty_map
                    .entry(prior_header.miner_bitcoin_address.clone())
                    .or_insert(0) += share_difficulty.saturating_mul(difficulty_scale);
            }

            // Build outputs the same way the validator does
            let mut outputs = Vec::with_capacity(address_difficulty_map.len() + 2);
            let remaining_after_donation = include_address_and_cut(
                &mut outputs,
                block
                    .bitcoin_coinbase
                    .output
                    .iter()
                    .map(|output| output.value)
                    .sum(),
                &header.donation_address,
                header.donation,
            );
            let remaining_after_fees = include_address_and_cut(
                &mut outputs,
                remaining_after_donation,
                &header.fee_address,
                header.fee,
            );
            append_proportional_distribution(
                &address_difficulty_map,
                remaining_after_fees,
                &mut outputs,
            )
            .unwrap_or_else(|error| {
                panic!("Block {index}: failed to compute distribution: {error}")
            });

            let commitment_hash = ShareCommitment::from_share_block(block).hash();

            let fields = parse_bitcoin_coinbase_fields(&block.bitcoin_coinbase)
                .unwrap_or_else(|error| panic!("Block {index}: malformed coinbase: {error}"));

            let reconstructed_coinbase = build_bitcoin_coinbase_transaction(
                Version::TWO,
                &outputs,
                header.bitcoin_height as i64,
                fields.aux_flags,
                fields.witness_commitment.as_ref(),
                &fields.pool_signature,
                Some(commitment_hash),
                fields.nsecs,
                Some(&fields.extranonce),
            )
            .unwrap_or_else(|error| panic!("Block {index}: failed to build coinbase: {error}"));

            let reconstructed_txid = reconstructed_coinbase.compute_txid();

            // With empty template_merkle_branches, the root equals the txid
            let recomputed_root = compute_merkle_root_from_branches(
                reconstructed_txid,
                &block.template_merkle_branches,
            );

            assert_eq!(
                recomputed_root, header.bitcoin_header.merkle_root,
                "Block {index}: reconstructed merkle root {} does not match bitcoin header merkle root {}",
                recomputed_root, header.bitcoin_header.merkle_root
            );
        }
    }
}
