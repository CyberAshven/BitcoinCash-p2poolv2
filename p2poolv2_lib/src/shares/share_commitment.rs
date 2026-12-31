// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::bch_coinbase::BchCoinbase;
use super::coinbase_limit::{CoinbaseLimit, payout_level_byte};
use super::merge_mining::MergeMiningCommitment;
use super::share_block::{
    ShareBlock, ShareHeader, decode_optional_address, decode_payout_level, encode_address,
};
use super::share_version::ShareVersion;
use super::transactions::coinbase::compute_witness_root;
use super::validation::MAX_UNCLES;
use bitcoin::consensus::encode::VarInt;
use bitcoin::consensus::{Decodable, Encodable, serialize};
use bitcoin::hashes::Hash;
use bitcoin::hashes::sha256d;
use bitcoin::io::Write;
use bitcoin::{BlockHash, CompactTarget, WitnessMerkleNode, hashes};
use p2poolv2_wallet::payout_address::PayoutAddress;
use serde::Serialize;

/// Share commitment created by miner and embedded in the bitcoin
/// coinbase to tie the share to the bitcoin weak block
///
/// When we need to build ShareHeader from the commitment, we move the
/// fields into the ShareHeader. This does mean there is some code
/// duplication, but we don't want to use indirection as
/// header.commitment.time.
///
/// Instead, we let the compiler catch discrepancies between the two
/// by implementing a From in ShareHeader
///
/// We only ever serialize received commitment to check against the
/// hash in coinbase input scriptsig. We therefore leave out
/// Deserialize, which Address<NetworkChecked> doesn't support.
#[derive(Clone, PartialEq, Debug, Serialize)]
pub struct ShareCommitment {
    /// The hash of the prev share block, will be None for genesis block
    pub prev_share_blockhash: BlockHash,
    /// The uncles of the share
    pub uncles: Vec<BlockHash>,
    /// Bitcoin address identifying the miner mining the share
    pub miner_bitcoin_address: PayoutAddress,
    /// Share chain miner address owning the share coinbase output, stored as
    /// the witness program that address encodes. Distinct from
    /// `miner_bitcoin_address`, which receives the bitcoin payout.
    ///
    /// Hashed directly. The coinbase is no longer in the commitment,
    /// as it carries the weak block hash, so this is now the only thing
    /// binding a miner to the proof of work produced.
    #[serde(with = "p2poolv2_wallet::share_owner::serde_hex")]
    pub miner_address: p2poolv2_wallet::share_owner::ShareOwner,
    /// BIP141 witness root over this share's *non-coinbase* transactions,
    /// with the coinbase leaf all zeros (`compute_witness_root`).
    ///
    /// The coinbase is deliberately absent: it carries the weak block hash, so
    /// it cannot exist until the work is done, while this commitment is fixed
    /// before the miner starts hashing. Committing this root ties the rest of
    /// the transaction set, witnesses included, to the proof of work, which is
    /// what stops a peer taking a valid share, swapping or altering its
    /// transactions and republishing. With it bound, the share coinbase is
    /// determined by the header too.
    pub share_witness_root: WitnessMerkleNode,
    /// Share chain difficult as compact target
    pub bits: CompactTarget,
    /// Timestamp for the share, as set by the miner
    pub time: u32,
    /// Donation address for developers
    pub donation_address: Option<PayoutAddress>,
    /// Donation in basis points
    pub donation: Option<u16>,
    /// Fee address for the pool operator
    pub fee_address: Option<PayoutAddress>,
    /// Fee in basis points
    pub fee: Option<u16>,
    /// Declared BCH layout, committed before hashing begins. Legacy jobs omit it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bch_coinbase: Option<BchCoinbase>,
    /// A pool-built BCH job's token root (`ShareHeader::pool_merge_mining`):
    /// the commitment at output 0 when the node merge-mines tokens for this
    /// miner. `None` for the exact empty commitment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pool_merge_mining: Option<MergeMiningCommitment>,
    /// The share's rule version and desired version
    /// (`shares::share_version`), committed for Bitcoin Cash share owners.
    pub share_version: ShareVersion,
    /// The share's minimum target (`ShareHeader::asert_bits`), committed
    /// with its band for Bitcoin Cash share owners.
    pub asert_bits: CompactTarget,
    /// The target the share's node wanted for its miner before the band cap
    /// (`ShareHeader::wanted_bits`).
    pub wanted_bits: CompactTarget,
    /// The share's band cap in units of 1/1024 (`ShareHeader::band_cap`).
    pub band_cap: u32,
    /// The payout level of the share's miner (`ShareHeader::payout_level`),
    /// committed after the band for Bitcoin Cash share owners.
    pub payout_level: u8,
    /// How long the share's coinbase may be (`ShareHeader::coinbase_limit`),
    /// committed in the payout level's byte.
    pub coinbase_limit: CoinbaseLimit,
    /// The share's weak ratio in units of 1/1024 (`ShareHeader::weak_ratio`),
    /// committed with the weak shares it carries for Bitcoin Cash share
    /// owners.
    pub weak_ratio: u32,
    /// How many weak shares the share carries (`ShareHeader::weak_count`).
    pub weak_count: u16,
    /// How many of the carried weak shares ask for an easier weak target
    /// (`ShareHeader::weak_asking`).
    pub weak_asking: u16,
    /// The merkle root of the carried weak shares' whole encodings
    /// (`ShareHeader::weak_root`, `shares::weak::weak_root`).
    pub weak_root: sha256d::Hash,
}

/// Tag before the share version in a Bitcoin Cash commitment's suffix.
const SHARE_VERSION_TAG: u8 = 0x22;

/// Tag before a share's band in a Bitcoin Cash commitment's suffix, right
/// after the share version (`docs/sharechain/small-miners-design.md`, part
/// 2).
///
/// Each part of a Bitcoin Cash commitment's suffix has its own tag byte:
/// `0x21` a declared coinbase, `0x22` the share version, `0x23` a pool-built
/// job's token root, `0x24` the band, `0x25` the payout level
/// ([`PAYOUT_LEVEL_TAG`], part 4 of the design page), `0x26` the weak
/// shares ([`WEAK_SHARES_TAG`], part 3).
const BAND_TAG: u8 = 0x24;

/// Tag before a share's payout level in a Bitcoin Cash commitment's suffix,
/// right after the band (`docs/sharechain/small-miners-design.md`, part 4).
const PAYOUT_LEVEL_TAG: u8 = 0x25;

/// Tag before a share's weak shares in a Bitcoin Cash commitment's suffix,
/// right after the payout level (`docs/sharechain/small-miners-design.md`,
/// part 3).
const WEAK_SHARES_TAG: u8 = 0x26;

/// Tag before a pool-built job's token root in a Bitcoin Cash commitment's
/// suffix, after the share version.
const POOL_MERGE_MINING_TAG: u8 = 0x23;

/// Append a pool-built job's token root to a commitment suffix, after the
/// share version: what [`ShareCommitment::hash`] digests for a share whose
/// node merge-mines tokens for its miner, and what the notify path appends
/// per miner to its pre-built suffix. The root differs per miner, so it
/// cannot be part of the suffix shared by every miner on a template.
pub(crate) fn append_pool_merge_mining(suffix: &mut Vec<u8>, commitment: &MergeMiningCommitment) {
    suffix.push(POOL_MERGE_MINING_TAG);
    commitment
        .consensus_encode(suffix)
        .expect("encoding the merge-mining commitment should never fail");
}

/// Layout version of a Bitcoin Cash Job Declaration token: the layout
/// `decode_job_token_terms` reads, where the share version, the band cap,
/// the payout level and the weak ratio follow the fee
/// (`ShareCommitment::from_mining_job_token`). `docs/sharechain/rule-history.md`
/// lists the earlier layouts.
pub const BCH_JOB_TOKEN_VERSION: u8 = 5;

/// Append the share version to a commitment suffix: what a Bitcoin Cash
/// commitment digests after the shared fields and before a declared
/// coinbase. The notify path appends it to its pre-built suffix on Bitcoin
/// Cash; [`ShareCommitment::hash`] appends it for a Bitcoin Cash share owner.
pub(crate) fn append_share_version(suffix: &mut Vec<u8>, share_version: ShareVersion) {
    suffix.push(SHARE_VERSION_TAG);
    share_version
        .consensus_encode(suffix)
        .expect("encoding the share version should never fail");
}

/// Append a share's band to a commitment suffix, right after the share
/// version: [`BAND_TAG`], the 4-byte compact `wanted_bits`, the 4-byte
/// `band_cap` and the 4-byte compact `asert_bits`. [`ShareCommitment::hash`]
/// appends it for a Bitcoin Cash share owner; the notify path appends the
/// template's band to its pre-built suffix and a heavier miner's own band per
/// miner.
pub(crate) fn append_band(
    suffix: &mut Vec<u8>,
    wanted_bits: CompactTarget,
    band_cap: u32,
    asert_bits: CompactTarget,
) {
    suffix.push(BAND_TAG);
    wanted_bits
        .consensus_encode(suffix)
        .expect("encoding the wanted bits should never fail");
    band_cap
        .consensus_encode(suffix)
        .expect("encoding the band cap should never fail");
    asert_bits
        .consensus_encode(suffix)
        .expect("encoding the minimum bits should never fail");
}

/// Append a share's payout level to a commitment suffix, right after its
/// band: [`PAYOUT_LEVEL_TAG`] and one byte, the level and the coinbase limit
/// above it (`shares::coinbase_limit`).
/// [`ShareCommitment::hash`] appends it for a Bitcoin Cash share owner; the
/// notify path appends the node's default level to its pre-built suffix and
/// a miner's own level per miner.
pub(crate) fn append_payout_level(
    suffix: &mut Vec<u8>,
    payout_level: u8,
    coinbase_limit: CoinbaseLimit,
) {
    suffix.push(PAYOUT_LEVEL_TAG);
    suffix.push(payout_level_byte(payout_level, coinbase_limit));
}

/// Append a share's weak shares to a commitment suffix, right after its
/// payout level: [`WEAK_SHARES_TAG`], the 4-byte `weak_ratio`, the 2-byte
/// count, the 2-byte `weak_asking`, how many of them ask, and the 32-byte
/// merkle root of the carried weak shares' whole encodings
/// (`shares::weak::weak_root`). [`ShareCommitment::hash`] appends it for a
/// Bitcoin Cash share owner; the notify path appends the template's after the
/// payout level, since every miner on a template carries the same weak
/// shares.
pub(crate) fn append_weak_shares(
    suffix: &mut Vec<u8>,
    weak_ratio: u32,
    weak_count: u16,
    weak_asking: u16,
    weak_root: sha256d::Hash,
) {
    suffix.push(WEAK_SHARES_TAG);
    weak_ratio
        .consensus_encode(suffix)
        .expect("encoding the weak ratio should never fail");
    weak_count
        .consensus_encode(suffix)
        .expect("encoding the weak share count should never fail");
    weak_asking
        .consensus_encode(suffix)
        .expect("encoding the asking weak share count should never fail");
    weak_root
        .consensus_encode(suffix)
        .expect("encoding the weak share root should never fail");
}

/// Bytes the timestamp contributes to the commitment encoding.
const COMMITMENT_TIME_SIZE: usize = size_of::<u32>();

/// Upper bound on a consensus-encoded `script_pubkey`.
///
/// The longest script a `bitcoin::Address` can produce is a witness program
/// with the maximum payload, which encodes as:
///
/// ```text
///  1  CompactSize length prefix (these scripts are well under 253 bytes)
///  1  witness version opcode, OP_0 or OP_PUSHNUM_1 through OP_PUSHNUM_16
///  1  OP_PUSHBYTES_n for the program that follows
/// 40  witness program payload, which BIP141 caps at 40 bytes
/// ```
const MAX_ENCODED_SCRIPT_PUBKEY_SIZE: usize = 1 + 1 + 1 + 40;

/// The network class byte written before the bitcoin address script.
const ADDRESS_NETWORK_CLASS_SIZE: usize = 1;

/// A witness program as `witness_program_codec` writes it: version, length,
/// and at most 40 program bytes.
const MAX_ENCODED_WITNESS_PROGRAM_SIZE: usize = 1 + 1 + 40;

/// Bytes appended after the suffix, per miner. Only a capacity hint, so an
/// over-estimate costs nothing and an under-estimate costs one realloc.
const COMMITMENT_TAIL_SIZE: usize =
    ADDRESS_NETWORK_CLASS_SIZE + MAX_ENCODED_SCRIPT_PUBKEY_SIZE + MAX_ENCODED_WITNESS_PROGRAM_SIZE;

/// Serialize the commitment fields before time:
/// prev_share_blockhash + uncles + bits.
///
/// Shared across miners for a template: none of these vary per miner, and
/// `uncles` in particular is a length-prefixed vector nobody wants to re-encode
/// thousands of times per template.
pub(crate) fn build_commitment_prefix(
    prev_share_blockhash: BlockHash,
    uncles: &[BlockHash],
    bits: CompactTarget,
) -> Vec<u8> {
    let mut prefix = Vec::with_capacity(64);
    prev_share_blockhash
        .consensus_encode(&mut prefix)
        .expect("encoding prev_share_blockhash should never fail");
    uncles
        .to_vec()
        .consensus_encode(&mut prefix)
        .expect("encoding uncles should never fail");
    bits.consensus_encode(&mut prefix)
        .expect("encoding bits should never fail");
    prefix
}

/// Serialize the commitment fields after time:
/// donation_address + donation + fee_address + fee + share_witness_root.
///
/// Shared across miners for a template. Worth pre-building: the addresses
/// encode as their bech32 *strings*, so each one costs a checksum computation
/// and an allocation that would otherwise repeat for every connected miner.
/// `share_witness_root` belongs here for the same reason: it is a property of
/// the template's share transaction set, not of any one miner.
pub(crate) fn build_commitment_suffix(
    donation_address: &Option<PayoutAddress>,
    donation: Option<u16>,
    fee_address: &Option<PayoutAddress>,
    fee: Option<u16>,
    share_witness_root: WitnessMerkleNode,
) -> Vec<u8> {
    let mut suffix = Vec::with_capacity(128);
    encode_optional_address(donation_address, &mut suffix)
        .expect("encoding donation address should never fail");
    donation
        .unwrap_or(0)
        .consensus_encode(&mut suffix)
        .expect("encoding donation should never fail");
    encode_optional_address(fee_address, &mut suffix)
        .expect("encoding fee address should never fail");
    fee.unwrap_or(0)
        .consensus_encode(&mut suffix)
        .expect("encoding fee should never fail");
    share_witness_root
        .consensus_encode(&mut suffix)
        .expect("encoding share witness root should never fail");
    suffix
}

/// The single definition of the commitment byte layout.
///
/// Both callers go through here so the order can only be defined once:
/// [`ShareCommitment::hash`] serializes its own fields and calls it, while the
/// notify path pre-builds `prefix` and `suffix` once per template and calls it
/// per miner. Duplicating the order across those two paths is how a miner ends
/// up committing to a digest no peer will reconstruct.
pub(crate) fn commitment_digest(
    prefix: &[u8],
    time: u32,
    suffix: &[u8],
    miner_bitcoin_address: Option<&PayoutAddress>,
    miner_address: Option<p2poolv2_wallet::share_owner::ShareOwner>,
) -> hashes::sha256::Hash {
    let mut serialized = Vec::with_capacity(
        prefix.len() + COMMITMENT_TIME_SIZE + suffix.len() + COMMITMENT_TAIL_SIZE,
    );
    serialized.extend_from_slice(prefix);
    time.consensus_encode(&mut serialized)
        .expect("encoding time should never fail");
    serialized.extend_from_slice(suffix);

    //* The bitcoin address is digested exactly as the header encodes it,
    //* network class and script. The script alone would leave the class free,
    //* and since the header hash covers it, one proof of work would stand
    //* behind a share hash per class.
    if let Some(address) = miner_bitcoin_address {
        encode_address(address, &mut serialized)
            .expect("encoding miner bitcoin address should never fail");
    }
    if let Some(program) = miner_address {
        p2poolv2_wallet::share_owner::consensus_encode(&program, &mut serialized)
            .expect("encoding miner address should never fail");
    }

    hashes::sha256::Hash::hash(&serialized)
}

/// Terms a Bitcoin Cash job token carries, apart from the miner's identities.
struct JobTokenTerms {
    prev_share_blockhash: BlockHash,
    uncles: Vec<BlockHash>,
    bits: CompactTarget,
    time: u32,
    donation_address: Option<PayoutAddress>,
    donation: u16,
    fee_address: Option<PayoutAddress>,
    fee: u16,
    share_version: ShareVersion,
    band_cap: u32,
    payout_level: u8,
    coinbase_limit: CoinbaseLimit,
    weak_ratio: u32,
}

/// Decode a Bitcoin Cash job token's terms.
///
/// Any node can read one. The issuing node's registry is what tells that
/// node the token is one it allocated. A token is one version byte
/// (`BCH_JOB_TOKEN_VERSION`), a 32-byte nonce, then the share it anchors on:
/// previous share hash, uncle count and uncles, share bits, time, optional
/// donation address and amount, optional fee address and amount, the share
/// version, the band cap, the payout level's byte, which from share version 3
/// on also holds the coinbase limit, and the weak ratio. Its share
/// bits are the minimum, so a declared share's minimum and wanted bits are
/// its bits, and a declared share carries no weak shares, so none ask. At
/// most 255 bytes. More than [`MAX_UNCLES`] uncles, a payout level above 7
/// (`MAX_PAYOUT_LEVEL`) or below the lowest (`MIN_PAYOUT_LEVEL`), or bytes
/// left over, is not a token.
fn decode_job_token_terms(
    token: &[u8],
) -> Result<JobTokenTerms, bitcoin::consensus::encode::Error> {
    let invalid = bitcoin::consensus::encode::Error::ParseFailed;
    if token.len() < 33 || token.len() > 255 || token[0] != BCH_JOB_TOKEN_VERSION {
        return Err(invalid("unknown BCH job token format"));
    }
    let mut reader = &token[33..];
    let prev_share_blockhash = BlockHash::consensus_decode(&mut reader)?;
    let uncle_count = VarInt::consensus_decode(&mut reader)?.0;
    if uncle_count > MAX_UNCLES as u64 {
        return Err(invalid("too many job token uncles"));
    }
    let uncles = (0..uncle_count)
        .map(|_| BlockHash::consensus_decode(&mut reader))
        .collect::<Result<Vec<_>, _>>()?;
    let bits = CompactTarget::consensus_decode(&mut reader)?;
    let time = u32::consensus_decode(&mut reader)?;
    let donation_address = decode_optional_address(&mut reader)?;
    let donation = u16::consensus_decode(&mut reader)?;
    let fee_address = decode_optional_address(&mut reader)?;
    let fee = u16::consensus_decode(&mut reader)?;
    let share_version = ShareVersion::consensus_decode(&mut reader)?;
    let band_cap = u32::consensus_decode(&mut reader)?;
    let (payout_level, coinbase_limit) = decode_payout_level(&mut reader, share_version)?;
    let weak_ratio = u32::consensus_decode(&mut reader)?;
    if !reader.is_empty() {
        return Err(invalid("trailing BCH job token data"));
    }
    Ok(JobTokenTerms {
        prev_share_blockhash,
        uncles,
        bits,
        time,
        donation_address,
        donation,
        fee_address,
        fee,
        share_version,
        band_cap,
        payout_level,
        coinbase_limit,
        weak_ratio,
    })
}

impl ShareCommitment {
    /// The share a Bitcoin Cash job token anchors on.
    ///
    /// The same decode as [`Self::from_mining_job_token`], without the
    /// miner's identities: a node checking another node's token needs the
    /// anchor before it knows whom the outputs pay.
    pub(crate) fn mining_job_token_anchor(
        token: &[u8],
    ) -> Result<BlockHash, bitcoin::consensus::encode::Error> {
        decode_job_token_terms(token).map(|terms| terms.prev_share_blockhash)
    }

    /// Decode a Bitcoin Cash job token onto `miner_bitcoin_address` and
    /// `miner_address`.
    ///
    /// Any node can decode one. The issuing node's registry is what tells
    /// that node the token is one it allocated. The witness root is the
    /// empty one: a token carries no share transactions. The declared
    /// coinbase is absent until the builder that spends the token sets it.
    pub fn from_mining_job_token(
        token: &[u8],
        miner_bitcoin_address: PayoutAddress,
        miner_address: p2poolv2_wallet::share_owner::ShareOwner,
    ) -> Result<Self, bitcoin::consensus::encode::Error> {
        let terms = decode_job_token_terms(token)?;
        Ok(Self {
            prev_share_blockhash: terms.prev_share_blockhash,
            uncles: terms.uncles,
            miner_bitcoin_address,
            miner_address,
            share_witness_root: compute_witness_root(&[]),
            bits: terms.bits,
            time: terms.time,
            donation_address: terms.donation_address,
            donation: (terms.donation > 0).then_some(terms.donation),
            fee_address: terms.fee_address,
            fee: (terms.fee > 0).then_some(terms.fee),
            bch_coinbase: None,
            pool_merge_mining: None,
            share_version: terms.share_version,
            asert_bits: terms.bits,
            wanted_bits: terms.bits,
            band_cap: terms.band_cap,
            payout_level: terms.payout_level,
            coinbase_limit: terms.coinbase_limit,
            weak_ratio: terms.weak_ratio,
            weak_count: 0,
            weak_asking: 0,
            weak_root: crate::shares::weak::empty_weak_root(),
        })
    }

    /// Make a SHA256 hash for commitment using consensus encoding.
    ///
    /// Hash of this commitment, as embedded in the bitcoin coinbase scriptSig.
    ///
    /// Serializes its own fields and delegates the byte layout to
    /// [`commitment_digest`], which the notify path also uses with a
    /// pre-built prefix and suffix. This is the slower of the two callers: it
    /// re-encodes the shared fields every time, including the bech32 strings of
    /// the donation and fee addresses. That is fine here, because this path
    /// runs once per received share during validation rather than once per
    /// connected miner per template.
    ///
    /// `miner_address` is digested directly. The coinbase is not in the
    /// commitment as it carries the weak block hash and is unique
    /// per share, so this is now the only binding between a share's owner and
    /// its proof of work.
    ///
    /// `share_witness_root` commits to the non-coinbase transactions in the
    /// share block. The share coinbase follows from the header, so it needs no
    /// commitment of its own.
    ///
    /// Every field is digested: a field the header carries but the digest
    /// leaves out could be changed without touching the proof of work, giving
    /// one proof of work many share hashes.
    pub fn hash(&self) -> hashes::sha256::Hash {
        let prefix = build_commitment_prefix(self.prev_share_blockhash, &self.uncles, self.bits);
        let mut suffix = build_commitment_suffix(
            &self.donation_address,
            self.donation,
            &self.fee_address,
            self.fee,
            self.share_witness_root,
        );
        if matches!(
            self.miner_address,
            p2poolv2_wallet::share_owner::ShareOwner::CashP2pkh(_)
        ) {
            append_share_version(&mut suffix, self.share_version);
            append_band(
                &mut suffix,
                self.wanted_bits,
                self.band_cap,
                self.asert_bits,
            );
            append_payout_level(&mut suffix, self.payout_level, self.coinbase_limit);
            append_weak_shares(
                &mut suffix,
                self.weak_ratio,
                self.weak_count,
                self.weak_asking,
                self.weak_root,
            );
        }
        if let Some(coinbase) = &self.bch_coinbase {
            suffix.push(0x21);
            suffix.extend_from_slice(&serialize(coinbase));
        }
        if let Some(commitment) = &self.pool_merge_mining {
            append_pool_merge_mining(&mut suffix, commitment);
        }
        commitment_digest(
            &prefix,
            self.time,
            &suffix,
            Some(&self.miner_bitcoin_address),
            Some(self.miner_address),
        )
    }

    /// Reconstruct a ShareCommitment from a share block.
    ///
    /// Takes the whole block, not just its header, because
    /// `share_witness_root` is recomputed from the block's transactions rather
    /// than taken from the header's proof. Keeping it off the header is what stops the
    /// header growing with the share transaction set, and the block is always
    /// in hand where this is used: the only caller is `validate_bitcoin_payout`,
    /// which already takes a `ShareBlock`.
    ///
    /// The consequence worth knowing is that a commitment can only be verified
    /// while the block body is retained. That is the same horizon as before:
    /// the check also needs the PPLNS window, which stops resolving for an
    /// anchor older than the retained entries, so body and window expire
    /// together.
    pub fn from_share_block(share: &ShareBlock) -> Self {
        Self::from_share_header_and_root(
            &share.header,
            compute_witness_root(share.transactions.get(1..).unwrap_or_default()),
        )
    }

    /// Reconstruct a ShareCommitment from a share header and the witness root
    /// of its non-coinbase transactions.
    ///
    /// Header sync uses the root from the header's `CoinbaseProof`, so it can
    /// check the commitment without the block body.
    pub fn from_share_header_and_root(
        header: &ShareHeader,
        share_witness_root: WitnessMerkleNode,
    ) -> Self {
        Self {
            prev_share_blockhash: header.prev_share_blockhash,
            uncles: header.uncles.clone(),
            miner_bitcoin_address: header.miner_bitcoin_address.clone(),
            miner_address: header.miner_address,
            share_witness_root,
            bits: header.bits,
            time: header.time,
            donation_address: header.donation_address.clone(),
            donation: header.donation,
            fee_address: header.fee_address.clone(),
            fee: header.fee,
            bch_coinbase: header.bch_coinbase.clone(),
            pool_merge_mining: header.pool_merge_mining,
            share_version: header.share_version,
            asert_bits: header.asert_bits,
            wanted_bits: header.wanted_bits,
            band_cap: header.band_cap,
            payout_level: header.payout_level,
            coinbase_limit: header.coinbase_limit,
            weak_ratio: header.weak_ratio,
            weak_count: header.weak_count,
            weak_asking: header.weak_asking,
            weak_root: header.weak_root,
        }
    }
}

/// Encode an optional address as a bool flag followed by the address string when present.
pub(crate) fn encode_optional_address<W: Write + ?Sized>(
    address: &Option<PayoutAddress>,
    writer: &mut W,
) -> Result<usize, bitcoin::io::Error> {
    let mut len = 0;
    match address {
        Some(addr) => {
            len += true.consensus_encode(writer)?;
            len += addr.to_string().consensus_encode(writer)?;
        }
        None => {
            len += false.consensus_encode(writer)?;
        }
    }
    Ok(len)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shares::coinbase_proof::CoinbaseProof;
    use crate::shares::share_block::{ShareHeader, ShareTransaction};
    use crate::shares::share_version::{BCH_SHARE_VERSION_2, BCH_SHARE_VERSION_3};
    use crate::shares::transactions::coinbase::build_sharechain_coinbase_transaction;
    use crate::shares::transactions::coinbase::compute_witness_root;
    use crate::stratum::work::block_template::BlockTemplate;
    use crate::test_utils::create_test_commitment;
    use crate::test_utils::make_test_share_program;
    use crate::test_utils::test_coinbase_transaction;
    use bitcoin::Address;
    use bitcoin::PubkeyHash;
    use bitcoin::hashes::Hash;
    use bitcoin::hex::{DisplayHex, FromHex};
    use bitcoin::{CompressedPublicKey, Network, ScriptBuf, TxMerkleNode};
    use p2poolv2_config::EXAMPLE_DONATION_PUBKEY_HASH;
    use p2poolv2_wallet::share_owner;
    use std::str::FromStr;

    /// A Bitcoin Cash commitment digests the share version; a Bitcoin one,
    /// whose header carries none, does not.
    #[test]
    fn bitcoin_cash_commitment_binds_the_share_version() {
        let mut cash = create_test_commitment();
        cash.miner_address = p2poolv2_wallet::share_owner::ShareOwner::CashP2pkh([0x22; 20]);
        let mut voting = cash.clone();
        voting.share_version.desired_version += 1;
        assert_ne!(cash.hash(), voting.hash());

        let bitcoin = create_test_commitment();
        let mut bitcoin_voting = bitcoin.clone();
        bitcoin_voting.share_version.desired_version += 1;
        assert_eq!(bitcoin.hash(), bitcoin_voting.hash());
    }

    /// The proof of work fixes the target a share's node wanted: another
    /// wanted target is another commitment.
    #[test]
    fn bitcoin_cash_commitment_binds_the_wanted_bits() {
        let mut cash = create_test_commitment();
        cash.miner_address = p2poolv2_wallet::share_owner::ShareOwner::CashP2pkh([0x22; 20]);
        cash.asert_bits = cash.bits;
        cash.wanted_bits = cash.bits;
        cash.band_cap = crate::shares::band::BAND_CAP_UNIT;
        let mut wanting_more = cash.clone();
        wanting_more.wanted_bits = CompactTarget::from_consensus(0x1b10_0000);

        assert_ne!(cash.hash(), wanting_more.hash());
    }

    /// The proof of work fixes the band cap.
    #[test]
    fn bitcoin_cash_commitment_binds_the_band_cap() {
        let mut cash = create_test_commitment();
        cash.miner_address = p2poolv2_wallet::share_owner::ShareOwner::CashP2pkh([0x22; 20]);
        cash.asert_bits = cash.bits;
        cash.wanted_bits = cash.bits;
        cash.band_cap = crate::shares::band::BAND_CAP_UNIT;
        let mut wider = cash.clone();
        wider.band_cap = 2048;

        assert_ne!(cash.hash(), wider.hash());
    }

    /// The proof of work fixes the minimum the share claims.
    #[test]
    fn bitcoin_cash_commitment_binds_the_minimum_bits() {
        let mut cash = create_test_commitment();
        cash.miner_address = p2poolv2_wallet::share_owner::ShareOwner::CashP2pkh([0x22; 20]);
        cash.asert_bits = cash.bits;
        cash.wanted_bits = cash.bits;
        cash.band_cap = crate::shares::band::BAND_CAP_UNIT;
        let mut easier_minimum = cash.clone();
        easier_minimum.asert_bits = CompactTarget::from_consensus(0x1c38_4bd7);

        assert_ne!(cash.hash(), easier_minimum.hash());
    }

    /// The band has a tag byte of its own, unlike every other part of a
    /// suffix, so its bytes can never be read as a second share version: the
    /// same bytes behind the share version's tag are another suffix and
    /// another digest.
    #[test]
    fn the_band_has_its_own_commitment_tag() {
        let wanted_bits = CompactTarget::from_consensus(0x1b10_0000);
        let asert_bits = CompactTarget::from_consensus(0x1b40_0000);
        let mut banded = Vec::with_capacity(32);
        append_share_version(&mut banded, ShareVersion::CURRENT);
        append_band(&mut banded, wanted_bits, 2048, asert_bits);
        let share_version_length = 1 + serialize(&ShareVersion::CURRENT).len();
        let mut read_as_share_version = banded.clone();
        read_as_share_version[share_version_length] = SHARE_VERSION_TAG;

        assert_eq!(banded[share_version_length], BAND_TAG);
        assert_eq!(banded.len(), share_version_length + 1 + 12);
        assert_ne!(BAND_TAG, SHARE_VERSION_TAG);
        assert_ne!(BAND_TAG, POOL_MERGE_MINING_TAG);
        assert_ne!(BAND_TAG, 0x21);
        assert_ne!(
            commitment_digest(&[], 0, &banded, None, None),
            commitment_digest(&[], 0, &read_as_share_version, None, None)
        );
    }

    /// The proof of work fixes the weak ratio a share claims.
    #[test]
    fn bitcoin_cash_commitment_binds_the_weak_ratio() {
        let mut cash = create_test_commitment();
        cash.miner_address = p2poolv2_wallet::share_owner::ShareOwner::CashP2pkh([0x22; 20]);
        cash.weak_ratio = crate::shares::weak::WEAK_RATIO_MAX;
        let mut easier = cash.clone();
        easier.weak_ratio = crate::shares::weak::WEAK_RATIO_MAX - 1;

        assert_ne!(cash.hash(), easier.hash());
    }

    /// The proof of work fixes how many weak shares a share carries, how
    /// many of them ask and which they are: another count, another number
    /// asking or another root is another commitment.
    #[test]
    fn bitcoin_cash_commitment_binds_the_carried_weak_shares() {
        let mut cash = create_test_commitment();
        cash.miner_address = p2poolv2_wallet::share_owner::ShareOwner::CashP2pkh([0x22; 20]);
        let mut counted = cash.clone();
        counted.weak_count = 1;
        let mut asking = counted.clone();
        asking.weak_asking = 1;
        let mut rooted = cash.clone();
        rooted.weak_root = sha256d::Hash::from_byte_array([0x55; 32]);

        assert_ne!(cash.hash(), counted.hash());
        assert_ne!(counted.hash(), asking.hash());
        assert_ne!(cash.hash(), rooted.hash());
    }

    /// The weak shares have a tag byte of their own, after the band's: tag,
    /// then 4 + 2 + 2 + 32 bytes, the number asking right after the count,
    /// and read under the band's tag they are another digest.
    #[test]
    fn the_weak_shares_have_their_own_commitment_tag() {
        let mut suffix = Vec::with_capacity(64);
        append_band(
            &mut suffix,
            CompactTarget::from_consensus(0x1b10_0000),
            2048,
            CompactTarget::from_consensus(0x1b40_0000),
        );
        let band_length = suffix.len();
        append_weak_shares(
            &mut suffix,
            crate::shares::weak::WEAK_RATIO_MAX,
            3,
            2,
            sha256d::Hash::from_byte_array([0x55; 32]),
        );
        let mut read_as_band = suffix.clone();
        read_as_band[band_length] = BAND_TAG;

        assert_eq!(suffix[band_length], WEAK_SHARES_TAG);
        assert_eq!(suffix.len(), band_length + 1 + 4 + 2 + 2 + 32);
        assert_eq!(
            suffix[band_length + 5..band_length + 9],
            [0x03, 0x00, 0x02, 0x00]
        );
        assert_ne!(WEAK_SHARES_TAG, BAND_TAG);
        assert_ne!(WEAK_SHARES_TAG, SHARE_VERSION_TAG);
        assert_ne!(WEAK_SHARES_TAG, POOL_MERGE_MINING_TAG);
        assert_ne!(WEAK_SHARES_TAG, 0x21);
        assert_ne!(WEAK_SHARES_TAG, 0x25);
        assert_ne!(
            commitment_digest(&[], 0, &suffix, None, None),
            commitment_digest(&[], 0, &read_as_band, None, None)
        );
    }

    /// A Bitcoin header carries no weak shares, so a Bitcoin commitment
    /// digests none.
    #[test]
    fn bitcoin_commitment_ignores_the_weak_shares() {
        let bitcoin = create_test_commitment();
        let mut weak = bitcoin.clone();
        weak.weak_ratio = crate::shares::weak::WEAK_RATIO_MAX;
        weak.weak_count = 2;
        weak.weak_asking = 1;

        assert_eq!(bitcoin.hash(), weak.hash());
    }

    /// A Bitcoin header carries no band, so a Bitcoin commitment digests
    /// none.
    #[test]
    fn bitcoin_commitment_ignores_the_band() {
        let bitcoin = create_test_commitment();
        let mut banded = bitcoin.clone();
        banded.wanted_bits = CompactTarget::from_consensus(0x1b10_0000);
        banded.band_cap = 2048;

        assert_eq!(bitcoin.hash(), banded.hash());
    }

    /// The proof of work fixes the payout level: another level is another
    /// commitment.
    #[test]
    fn bitcoin_cash_commitment_binds_the_payout_level() {
        let mut cash = create_test_commitment();
        cash.miner_address = p2poolv2_wallet::share_owner::ShareOwner::CashP2pkh([0x22; 20]);
        cash.asert_bits = cash.bits;
        cash.wanted_bits = cash.bits;
        cash.band_cap = crate::shares::band::BAND_CAP_UNIT;
        cash.payout_level = 5;
        let mut higher = cash.clone();
        higher.payout_level = 6;

        assert_ne!(cash.hash(), higher.hash());
    }

    /// The payout level follows the band under its own tag, one byte.
    #[test]
    fn the_payout_level_follows_the_band_under_its_own_tag() {
        let level_offset = 1 + serialize(&ShareVersion::CURRENT).len() + 1 + 12;
        let mut suffix = Vec::with_capacity(32);
        append_share_version(&mut suffix, ShareVersion::CURRENT);
        append_band(
            &mut suffix,
            CompactTarget::from_consensus(0x1b10_0000),
            2048,
            CompactTarget::from_consensus(0x1b40_0000),
        );
        append_payout_level(&mut suffix, 5, CoinbaseLimit::NONE);

        assert_eq!(suffix.len(), level_offset + 2);
        assert_eq!(suffix[level_offset], 0x25);
        assert_eq!(suffix[level_offset + 1], 5);
        assert_ne!(PAYOUT_LEVEL_TAG, BAND_TAG);
        assert_ne!(PAYOUT_LEVEL_TAG, SHARE_VERSION_TAG);
        assert_ne!(PAYOUT_LEVEL_TAG, POOL_MERGE_MINING_TAG);
        assert_ne!(PAYOUT_LEVEL_TAG, 0x21);
    }

    /// The coinbase limit takes the five bits above the level in the same
    /// byte: 6,000 bytes is code 15.
    #[test]
    fn the_coinbase_limit_shares_the_payout_levels_byte() {
        let mut suffix = Vec::new();

        append_payout_level(&mut suffix, 5, CoinbaseLimit::at_most(6_000).unwrap());

        assert_eq!(suffix, [PAYOUT_LEVEL_TAG, 15 << 3 | 5]);
    }

    /// A Bitcoin header carries no payout level, so a Bitcoin commitment
    /// digests none.
    #[test]
    fn bitcoin_commitment_ignores_the_payout_level() {
        let bitcoin = create_test_commitment();
        let mut leveled = bitcoin.clone();
        leveled.payout_level = 7;

        assert_eq!(bitcoin.hash(), leveled.hash());
    }

    /// A job token's payout level reaches the commitment it decodes to. A
    /// token claiming a level above 7, or one below the lowest, is not a token.
    #[test]
    fn a_job_token_carries_its_payout_level() {
        let mut token = vec![BCH_JOB_TOKEN_VERSION];
        token.extend_from_slice(&[0x11; 32]);
        token.extend_from_slice(&build_commitment_prefix(
            BlockHash::all_zeros(),
            &[],
            CompactTarget::from_consensus(0x1c38_4bd7),
        ));
        token.extend_from_slice(&1_700_000_000u32.to_le_bytes());
        token.push(0);
        token.extend_from_slice(&0u16.to_le_bytes());
        token.push(0);
        token.extend_from_slice(&0u16.to_le_bytes());
        token.extend_from_slice(&serialize(&ShareVersion::CURRENT));
        token.extend_from_slice(&crate::shares::band::BAND_CAP_UNIT.to_le_bytes());
        let mut above = token.clone();
        let mut below = token.clone();
        token.push(6);
        above.push(8);
        below.push(0);
        let weak_ratio = crate::shares::weak::GENESIS_WEAK_RATIO.to_le_bytes();
        token.extend_from_slice(&weak_ratio);
        above.extend_from_slice(&weak_ratio);
        below.extend_from_slice(&weak_ratio);
        let payout = create_test_commitment().miner_bitcoin_address;
        let owner = p2poolv2_wallet::share_owner::ShareOwner::CashP2pkh([0x22; 20]);

        let commitment =
            ShareCommitment::from_mining_job_token(&token, payout.clone(), owner).unwrap();

        assert_eq!(commitment.payout_level, 6, "job token level");
        assert!(
            ShareCommitment::from_mining_job_token(&above, payout.clone(), owner).is_err(),
            "job token above 7"
        );
        assert!(
            ShareCommitment::from_mining_job_token(&below, payout, owner).is_err(),
            "job token level 0"
        );
    }

    /// A job token of `version` whose payout level byte is `level_byte`.
    fn job_token_with_level_byte(version: u32, level_byte: u8) -> Vec<u8> {
        let mut token = vec![BCH_JOB_TOKEN_VERSION];
        token.extend_from_slice(&[0x11; 32]);
        token.extend_from_slice(&build_commitment_prefix(
            BlockHash::all_zeros(),
            &[],
            CompactTarget::from_consensus(0x1c38_4bd7),
        ));
        token.extend_from_slice(&1_700_000_000u32.to_le_bytes());
        token.push(0);
        token.extend_from_slice(&0u16.to_le_bytes());
        token.push(0);
        token.extend_from_slice(&0u16.to_le_bytes());
        token.extend_from_slice(&serialize(&ShareVersion {
            version,
            desired_version: BCH_SHARE_VERSION_3,
        }));
        token.extend_from_slice(&crate::shares::band::BAND_CAP_UNIT.to_le_bytes());
        token.push(level_byte);
        token.extend_from_slice(&crate::shares::weak::GENESIS_WEAK_RATIO.to_le_bytes());
        token
    }

    /// A job token of share version 3 carries the coinbase limit its declared
    /// share must commit to.
    #[test]
    fn a_job_token_of_version_three_carries_its_coinbase_limit() {
        let commitment = ShareCommitment::from_mining_job_token(
            &job_token_with_level_byte(BCH_SHARE_VERSION_3, 15 << 3 | 6),
            create_test_commitment().miner_bitcoin_address,
            p2poolv2_wallet::share_owner::ShareOwner::CashP2pkh([0x22; 20]),
        )
        .unwrap();

        assert_eq!(commitment.payout_level, 6);
        assert_eq!(commitment.coinbase_limit.bytes(), Some(6_000));
    }

    #[test]
    fn a_job_token_of_version_two_with_a_coinbase_limit_is_refused() {
        assert!(
            ShareCommitment::from_mining_job_token(
                &job_token_with_level_byte(BCH_SHARE_VERSION_2, 15 << 3 | 6),
                create_test_commitment().miner_bitcoin_address,
                p2poolv2_wallet::share_owner::ShareOwner::CashP2pkh([0x22; 20]),
            )
            .is_err()
        );
    }

    /// A pool-built job's token root is digested, so one proof of work
    /// stands behind one root; and the notify path, which appends it per
    /// miner to the template's pre-built suffix, digests the same bytes as
    /// `hash`.
    #[test]
    fn bitcoin_cash_commitment_binds_a_pool_built_token_root() {
        let mut cash = create_test_commitment();
        cash.miner_address = p2poolv2_wallet::share_owner::ShareOwner::CashP2pkh([0x22; 20]);
        let mut rooted = cash.clone();
        let root = MergeMiningCommitment {
            root: [0x44; 32],
            height: 1,
            salt: 3,
        };
        rooted.pool_merge_mining = Some(root);
        assert_ne!(cash.hash(), rooted.hash());
        let mut other = rooted.clone();
        other.pool_merge_mining = Some(MergeMiningCommitment { salt: 4, ..root });
        assert_ne!(rooted.hash(), other.hash());

        let prefix =
            build_commitment_prefix(rooted.prev_share_blockhash, &rooted.uncles, rooted.bits);
        let mut suffix = build_commitment_suffix(
            &rooted.donation_address,
            rooted.donation,
            &rooted.fee_address,
            rooted.fee,
            rooted.share_witness_root,
        );
        append_share_version(&mut suffix, rooted.share_version);
        append_band(
            &mut suffix,
            rooted.wanted_bits,
            rooted.band_cap,
            rooted.asert_bits,
        );
        append_payout_level(&mut suffix, rooted.payout_level, rooted.coinbase_limit);
        append_weak_shares(
            &mut suffix,
            rooted.weak_ratio,
            rooted.weak_count,
            rooted.weak_asking,
            rooted.weak_root,
        );
        append_pool_merge_mining(&mut suffix, &root);
        assert_eq!(
            commitment_digest(
                &prefix,
                rooted.time,
                &suffix,
                Some(&rooted.miner_bitcoin_address),
                Some(rooted.miner_address),
            ),
            rooted.hash()
        );
    }

    #[test]
    fn test_hash_produces_valid_sha256() {
        let commitment = create_test_commitment();
        let hash = commitment.hash();

        // SHA256 hash should be 32 bytes
        assert_eq!(hash.as_byte_array().len(), 32);
        // Hash should not be all zeros
        assert_ne!(hash, hashes::sha256::Hash::all_zeros());
    }

    #[test]
    fn test_hash_determinism() {
        let commitment1 = create_test_commitment();
        let commitment2 = create_test_commitment();

        let hash1 = commitment1.hash();
        let hash2 = commitment2.hash();

        // Same commitment should produce same hash
        assert_eq!(hash1, hash2);
    }

    #[test]
    fn test_hash_uniqueness_different_prev_blockhash() {
        let commitment1 = create_test_commitment();
        let mut commitment2 = create_test_commitment();

        commitment2.prev_share_blockhash =
            BlockHash::from_str("00000008819873e925422c1ff0f99f7cc9bbb232af63a077a480a3633bee1ef6")
                .unwrap();

        let hash1 = commitment1.hash();
        let hash2 = commitment2.hash();

        // Different commitments should produce different hashes
        assert_ne!(hash1, hash2);
    }

    #[test]
    fn test_hash_uniqueness_different_btcaddress() {
        let commitment1 = create_test_commitment();
        let mut commitment2 = create_test_commitment();

        let other_pubkey = "02ac493f2130ca56cb5c3a559860cef9a84f90b5a85dfe4ec6e6067eeee17f4d2d"
            .parse::<CompressedPublicKey>()
            .unwrap();
        commitment2.miner_bitcoin_address = Address::p2wpkh(&other_pubkey, Network::Signet).into();

        let hash1 = commitment1.hash();
        let hash2 = commitment2.hash();

        assert_ne!(hash1, hash2);
    }

    /// Changing the miner address changes the share coinbase, hence the
    /// merkle root, hence the commitment hash.
    #[test]
    fn test_hash_uniqueness_different_share_address() {
        let commitment1 = create_test_commitment();
        let mut commitment2 = create_test_commitment();

        assert_eq!(
            commitment1.miner_bitcoin_address, commitment2.miner_bitcoin_address,
            "only the share address may differ for this test to mean anything"
        );
        commitment2.miner_address = make_test_share_program(2).into();

        assert_ne!(commitment1.hash(), commitment2.hash());
    }

    /// The root is what ties the whole share transaction set to the proof of
    /// work, so it must reach the hash on its own. Without this an attacker
    /// could swap a share's transactions, recompute the root, and republish
    /// under someone else's proof of work.
    #[test]
    fn test_hash_uniqueness_different_share_witness_root() {
        let commitment1 = create_test_commitment();
        let mut commitment2 = create_test_commitment();

        commitment2.share_witness_root =
            compute_witness_root(&[ShareTransaction(test_coinbase_transaction(3))]);

        assert_ne!(commitment1.hash(), commitment2.hash());
    }

    #[test]
    fn test_hash_changes_with_bitcoin_address_network() {
        let mut commitment1 = create_test_commitment();
        let mut commitment2 = create_test_commitment();
        commitment1.miner_bitcoin_address =
            Address::p2wsh(&ScriptBuf::new(), Network::Testnet).into();
        commitment2.miner_bitcoin_address =
            Address::p2wsh(&ScriptBuf::new(), Network::Regtest).into();

        assert_eq!(
            commitment1.miner_bitcoin_address.script_pubkey(),
            commitment2.miner_bitcoin_address.script_pubkey()
        );
        assert_ne!(commitment1.hash(), commitment2.hash());
    }

    #[test]
    fn test_hash_uniqueness_different_time() {
        let commitment1 = create_test_commitment();
        let mut commitment2 = create_test_commitment();

        commitment2.time = 1700000001;

        let hash1 = commitment1.hash();
        let hash2 = commitment2.hash();

        assert_ne!(hash1, hash2);
    }

    #[test]
    fn test_hash_changes_with_different_fields() {
        let commitment1 = create_test_commitment();
        let mut commitment2 = create_test_commitment();

        // Change each field and verify hash changes
        commitment2.bits = CompactTarget::from_consensus(0x20ffffff);
        assert_ne!(commitment1.hash(), commitment2.hash());

        let mut commitment3 = create_test_commitment();
        commitment3.uncles.push(BlockHash::all_zeros());
        assert_ne!(commitment1.hash(), commitment3.hash());
    }

    /// Build a ShareBlock from a commitment and a realistic bitcoin coinbase.
    ///
    /// Returns the whole block rather than a header because reconstructing a
    /// commitment needs the transactions: `share_witness_root` is recomputed
    /// from them rather than taken from the header.
    fn block_from_commitment(commitment: ShareCommitment) -> ShareBlock {
        let coinbase = test_coinbase_transaction(1);

        let json_content =
            include_str!("../../../p2poolv2_tests/test_data/validation/stratum/a/template.json");
        let template: BlockTemplate =
            serde_json::from_str(json_content).expect("Failed to parse template JSON");

        let mut bitcoin_transactions = template.decode_transactions().unwrap();
        bitcoin_transactions.insert(0, coinbase.clone());

        let template_merkle_root: TxMerkleNode = bitcoin::merkle_tree::calculate_root(
            bitcoin_transactions.iter().map(|tx| tx.compute_txid()),
        )
        .unwrap()
        .into();

        let bitcoin_header = bitcoin::block::Header {
            version: bitcoin::block::Version::from_consensus(template.version),
            prev_blockhash: BlockHash::from_str(&template.previousblockhash).unwrap(),
            merkle_root: template_merkle_root,
            time: 1700000000,
            bits: CompactTarget::from_unprefixed_hex(&template.bits).unwrap(),
            nonce: 0,
        };

        //* The share coinbase depends on the bitcoin header, so it is built
        //* here, mirroring what handle_stratum_share does.
        let share_coinbase = ShareTransaction(build_sharechain_coinbase_transaction(
            &commitment.miner_address,
            bitcoin_header.block_hash(),
            &[],
        ));
        let share_transactions = vec![share_coinbase];

        let header = ShareHeader::from_commitment_and_header(
            commitment,
            bitcoin_header,
            template.height as u64,
            CoinbaseProof::default(),
        );

        ShareBlock {
            header,
            transactions: share_transactions,
            template_merkle_branches: vec![],
            bitcoin_coinbase: coinbase,
            weak_shares: Vec::new(),
            pruned_weak_shares: None,
        }
    }

    #[test]
    fn test_from_share_header_copies_header_fields() {
        let commitment = create_test_commitment();
        let expected_prev = commitment.prev_share_blockhash;
        let expected_uncles = commitment.uncles.clone();
        let expected_address = commitment.miner_bitcoin_address.clone();
        let expected_share_address = commitment.miner_address;
        let expected_bits = commitment.bits;
        let expected_time = commitment.time;

        let share_block = block_from_commitment(commitment);

        let reconstructed = ShareCommitment::from_share_block(&share_block);

        assert_eq!(reconstructed.prev_share_blockhash, expected_prev);
        assert_eq!(reconstructed.uncles, expected_uncles);
        assert_eq!(reconstructed.miner_bitcoin_address, expected_address);
        assert_eq!(reconstructed.miner_address, expected_share_address);
        assert_eq!(reconstructed.bits, expected_bits);
        assert_eq!(reconstructed.time, expected_time);
    }

    #[test]
    fn test_from_share_header_hash_roundtrip() {
        // Build a commitment, then verify from_share_header produces the same hash.
        let commitment = create_test_commitment();
        let expected_hash = commitment.hash();

        let share_block = block_from_commitment(commitment);

        let reconstructed = ShareCommitment::from_share_block(&share_block);

        assert_eq!(reconstructed.hash(), expected_hash);
    }

    #[test]
    fn test_hash_changes_with_donation_address() {
        let commitment1 = create_test_commitment();
        let mut commitment2 = create_test_commitment();

        let donation_pubkey = "02ac493f2130ca56cb5c3a559860cef9a84f90b5a85dfe4ec6e6067eeee17f4d2d"
            .parse::<CompressedPublicKey>()
            .unwrap();
        commitment2.donation_address =
            Some(Address::p2wpkh(&donation_pubkey, Network::Signet).into());
        commitment2.donation = Some(100);

        assert_ne!(commitment1.hash(), commitment2.hash());
    }

    #[test]
    fn test_hash_changes_with_fee_address() {
        let commitment1 = create_test_commitment();
        let mut commitment2 = create_test_commitment();

        let fee_pubkey = "02ac493f2130ca56cb5c3a559860cef9a84f90b5a85dfe4ec6e6067eeee17f4d2d"
            .parse::<CompressedPublicKey>()
            .unwrap();
        commitment2.fee_address = Some(Address::p2wpkh(&fee_pubkey, Network::Signet).into());
        commitment2.fee = Some(50);

        assert_ne!(commitment1.hash(), commitment2.hash());
    }

    #[test]
    fn test_hash_changes_with_different_donation_basis_points() {
        let donation_pubkey = "02ac493f2130ca56cb5c3a559860cef9a84f90b5a85dfe4ec6e6067eeee17f4d2d"
            .parse::<CompressedPublicKey>()
            .unwrap();
        let donation_address =
            PayoutAddress::from(Address::p2wpkh(&donation_pubkey, Network::Signet));

        let mut commitment1 = create_test_commitment();
        commitment1.donation_address = Some(donation_address.clone());
        commitment1.donation = Some(100);

        let mut commitment2 = create_test_commitment();
        commitment2.donation_address = Some(donation_address);
        commitment2.donation = Some(200);

        assert_ne!(commitment1.hash(), commitment2.hash());
    }

    #[test]
    fn test_from_share_header_copies_donation_and_fee_fields() {
        let donation_pubkey = "02ac493f2130ca56cb5c3a559860cef9a84f90b5a85dfe4ec6e6067eeee17f4d2d"
            .parse::<CompressedPublicKey>()
            .unwrap();
        let donation_address =
            PayoutAddress::from(Address::p2wpkh(&donation_pubkey, Network::Signet));

        let fee_pubkey = "020202020202020202020202020202020202020202020202020202020202020202"
            .parse::<CompressedPublicKey>()
            .unwrap();
        let fee_address = PayoutAddress::from(Address::p2wpkh(&fee_pubkey, Network::Signet));

        let mut commitment = create_test_commitment();
        commitment.donation_address = Some(donation_address.clone());
        commitment.donation = Some(150);
        commitment.fee_address = Some(fee_address.clone());
        commitment.fee = Some(75);

        let expected_hash = commitment.hash();

        let share_block = block_from_commitment(commitment);

        assert_eq!(share_block.header.donation_address, Some(donation_address));
        assert_eq!(share_block.header.donation, Some(150));
        assert_eq!(share_block.header.fee_address, Some(fee_address));
        assert_eq!(share_block.header.fee, Some(75));

        let reconstructed = ShareCommitment::from_share_block(&share_block);

        assert_eq!(reconstructed.hash(), expected_hash);
    }

    /// The share commitment of the porting specification
    /// (`docs/porting/spec/06-coinbase-and-commitments.md`, section 7) for a
    /// Bitcoin Cash P2PKH owner with an uncle, a P2PKH donation, a P2SH32
    /// fee, a band, a payout level and carried weak shares. The preimage is
    /// laid out field by field in table order, and its SHA256 is what
    /// `ShareCommitment::hash` gives. Every input and output is the
    /// `bch_share_commitment` entry of `docs/porting/vectors/coinbase.json`.
    #[test]
    fn bch_share_commitment_preimage_and_hash_match_the_porting_vector() {
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../../docs/porting/vectors/coinbase.json"))
                .expect("the coinbase porting vectors are JSON");
        let vector = &vectors["bch_share_commitment"];
        let miner_pubkey_hash =
            <[u8; 20]>::from_hex(vector["miner_pubkey_hash_hex"].as_str().unwrap()).unwrap();
        let donation_pubkey_hash =
            <[u8; 20]>::from_hex(vector["donation_pubkey_hash_hex"].as_str().unwrap()).unwrap();
        let fee_script_hash =
            <[u8; 32]>::from_hex(vector["fee_p2sh32_hash_hex"].as_str().unwrap()).unwrap();
        let donation_address = PayoutAddress::from(Address::p2pkh(
            PubkeyHash::from_byte_array(donation_pubkey_hash),
            Network::Bitcoin,
        ));
        let fee_address = PayoutAddress::p2sh32(fee_script_hash, Network::Bitcoin);
        let commitment = ShareCommitment {
            prev_share_blockhash: BlockHash::from_byte_array(
                <[u8; 32]>::from_hex(vector["prev_share_blockhash_hex"].as_str().unwrap()).unwrap(),
            ),
            uncles: vec![BlockHash::from_byte_array(
                <[u8; 32]>::from_hex(vector["uncles_hex"][0].as_str().unwrap()).unwrap(),
            )],
            miner_bitcoin_address: PayoutAddress::from(Address::p2pkh(
                PubkeyHash::from_byte_array(miner_pubkey_hash),
                Network::Bitcoin,
            )),
            miner_address: share_owner::ShareOwner::CashP2pkh(miner_pubkey_hash),
            share_witness_root: WitnessMerkleNode::from_byte_array(
                <[u8; 32]>::from_hex(vector["share_witness_root_hex"].as_str().unwrap()).unwrap(),
            ),
            bits: CompactTarget::from_consensus(
                u32::from_str_radix(vector["bits_compact_hex"].as_str().unwrap(), 16).unwrap(),
            ),
            time: vector["time"].as_u64().unwrap() as u32,
            donation_address: Some(donation_address.clone()),
            donation: Some(vector["donation_basis_points"].as_u64().unwrap() as u16),
            fee_address: Some(fee_address.clone()),
            fee: Some(vector["fee_basis_points"].as_u64().unwrap() as u16),
            bch_coinbase: None,
            pool_merge_mining: None,
            share_version: ShareVersion {
                version: vector["share_version"].as_u64().unwrap() as u32,
                desired_version: vector["desired_share_version"].as_u64().unwrap() as u32,
            },
            asert_bits: CompactTarget::from_consensus(
                u32::from_str_radix(vector["asert_bits_compact_hex"].as_str().unwrap(), 16)
                    .unwrap(),
            ),
            wanted_bits: CompactTarget::from_consensus(
                u32::from_str_radix(vector["wanted_bits_compact_hex"].as_str().unwrap(), 16)
                    .unwrap(),
            ),
            band_cap: vector["band_cap"].as_u64().unwrap() as u32,
            payout_level: vector["payout_level"].as_u64().unwrap() as u8,
            coinbase_limit: CoinbaseLimit::NONE,
            weak_ratio: vector["weak_ratio"].as_u64().unwrap() as u32,
            weak_count: vector["weak_count"].as_u64().unwrap() as u16,
            weak_asking: vector["weak_asking"].as_u64().unwrap() as u16,
            weak_root: sha256d::Hash::from_byte_array(
                <[u8; 32]>::from_hex(vector["weak_root_hex"].as_str().unwrap()).unwrap(),
            ),
        };

        //* Fields 1 to 17 of the commitment table, in order.
        let mut preimage = build_commitment_prefix(
            commitment.prev_share_blockhash,
            &commitment.uncles,
            commitment.bits,
        );
        commitment.time.consensus_encode(&mut preimage).unwrap();
        preimage.extend_from_slice(&build_commitment_suffix(
            &commitment.donation_address,
            commitment.donation,
            &commitment.fee_address,
            commitment.fee,
            commitment.share_witness_root,
        ));
        append_share_version(&mut preimage, commitment.share_version);
        append_band(
            &mut preimage,
            commitment.wanted_bits,
            commitment.band_cap,
            commitment.asert_bits,
        );
        append_payout_level(
            &mut preimage,
            commitment.payout_level,
            commitment.coinbase_limit,
        );
        append_weak_shares(
            &mut preimage,
            commitment.weak_ratio,
            commitment.weak_count,
            commitment.weak_asking,
            commitment.weak_root,
        );
        encode_address(&commitment.miner_bitcoin_address, &mut preimage).unwrap();
        share_owner::consensus_encode(&commitment.miner_address, &mut preimage).unwrap();

        assert_eq!(donation_pubkey_hash, EXAMPLE_DONATION_PUBKEY_HASH);
        assert_eq!(
            vector["donation_address_text"],
            donation_address.to_string()
        );
        assert_eq!(vector["fee_address_text"], fee_address.to_string());
        assert_eq!(vector["preimage_hex"], preimage.to_lower_hex_string());
        assert_eq!(hashes::sha256::Hash::hash(&preimage), commitment.hash());
        assert_eq!(
            vector["commitment_hash_hex"],
            commitment.hash().as_byte_array().to_lower_hex_string()
        );
    }
}
