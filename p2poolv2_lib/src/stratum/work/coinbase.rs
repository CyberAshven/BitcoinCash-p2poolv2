// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::accounting::payout::coinbase_budget::{
    BCH_COINBASE_BYTES_BESIDE_PAYOUTS, BCH_TOKEN_SHARE_COINBASE_LIMIT,
    MAX_TOKEN_SHARE_COINBASE_OUTPUTS, PayoutSplit, TREE_OUTPUT_BYTES,
};
use crate::accounting::{CoinbasePayouts, OutputPair};
use crate::shares::bch_coinbase::BchCoinbase;
use crate::shares::merge_mining::{MERGE_MINING_OUTPUT_LENGTH, MergeMiningCommitment};
use crate::shares::transactions::coinbase::BIP141_COMMITMENT_HEADER;
use crate::shares::witness_commitment::{WITNESS_COMMITMENT_LENGTH, WitnessCommitment};
use crate::stratum::session::{EXTRANONCE1_SIZE, EXTRANONCE2_SIZE};
use crate::stratum::work::error::WorkError;
use crate::utils::time_provider::TimeProvider;
use bitcoin::Amount;
use bitcoin::absolute::LockTime;
use bitcoin::blockdata::script::Builder;
use bitcoin::consensus::{deserialize, serialize};
use bitcoin::hashes::{self, Hash, sha256d};
use bitcoin::network::Network;
use bitcoin::opcodes::all::{OP_PUSHBYTES_32, OP_RETURN};
use bitcoin::script::{Instruction, PushBytesBuf, Script};
use bitcoin::transaction::{Sequence, Transaction, TxIn, TxOut, Version};
use hashes::sha256;
use hex::FromHex;
use p2poolv2_wallet::payout_address::PayoutAddress;

pub(crate) const EXTRANONCE_SEPARATOR: [u8; EXTRANONCE1_SIZE + EXTRANONCE2_SIZE] =
    [1u8; EXTRANONCE1_SIZE + EXTRANONCE2_SIZE];

/// Length of the sequence bytes in coinbase
pub(crate) const SEQUENCE_LENGTH: usize = 4;

/// Length of the lock time bytes in coinbase
pub(crate) const LOCKTIME_LENGTH: usize = 4;

/// Sequence for coinbase
const BIP54_COINBASE_SEQUENCE: Sequence = Sequence(0xffff_fffe);

/// Script of the commitment output: OP_RETURN, OP_PUSHBYTES_32, then the
/// 32-byte share commitment hash.
const COMMITMENT_SCRIPT_LENGTH: usize = 2 + 32;

/// Serialized bytes that follow the coinbase prefix: the commitment output
/// (8-byte value, 1-byte script length, script) and the locktime.
///
/// Everything before these bytes is the prefix a SHA256 midstate summarises,
/// so a verifier holding the midstate, the commitment hash and the locktime
/// can recompute the coinbase txid without the payout outputs.
pub(crate) const COMMITMENT_TAIL_LENGTH: usize = 8 + 1 + COMMITMENT_SCRIPT_LENGTH + LOCKTIME_LENGTH;

/// SHA256 block size. The coinbase prefix is padded to a multiple of it, so a
/// midstate covers the whole prefix and no prefix bytes trail into the tail.
pub(crate) const SHA256_BLOCK_SIZE: usize = 64;

/// Coinbase transaction fields around the input's scriptSig and the outputs:
/// version, input count, outpoint, scriptSig length, sequence, output count
/// (one byte below 253 outputs) and locktime.
const COINBASE_TRANSACTION_FIELD_BYTES: usize =
    4 + 1 + 36 + 1 + SEQUENCE_LENGTH + 1 + LOCKTIME_LENGTH;

/// Bitcoin Cash's consensus limit on a coinbase scriptSig. A declared
/// prefix is at most 88 bytes, plus the 12-byte extranonce. The coinbase
/// tag gets what the other pushes leave (`coinbase_tag::MAX_COINBASE_TAG_BYTES`).
pub(crate) const MAX_COINBASE_SCRIPT_SIG_BYTES: usize = 100;

/// Extra bytes the output count takes from 253 outputs on (a three-byte
/// CompactSize instead of one).
const LARGE_OUTPUT_COUNT_EXTRA_BYTES: usize = 2;

/// The merge-mining output 0 (`MergeMiningCommitment::output`): 53 bytes.
const MERGE_MINING_OUTPUT_BYTES: usize = MERGE_MINING_OUTPUT_LENGTH;

/// The largest padding output (`padding_output`): 63 bytes of padding.
const MAX_PADDING_OUTPUT_BYTES: usize = 8 + 1 + 2 + (SHA256_BLOCK_SIZE - 1);

/// The commitment output (`commitment_output`).
const COMMITMENT_OUTPUT_BYTES: usize = COMMITMENT_TAIL_LENGTH - LOCKTIME_LENGTH;

// The coinbase this builder lays out, besides its PPLNS payouts and at the
// worst case of every field (the transaction fields, the largest scriptSig, a
// three-byte output count, output 0, the tree output, the largest padding and
// the commitment), is exactly what the hybrid payout keeps room for, so a
// coinbase it splits never exceeds its limit. A Bitcoin Cash share chain's
// donation and fee are payees; outputs placed before the split, as
// Hydrapool's donation and fee are, take their bytes from the limit
// (`append_payout_split`).
const _: () = assert!(
    COINBASE_TRANSACTION_FIELD_BYTES
        + MAX_COINBASE_SCRIPT_SIG_BYTES
        + LARGE_OUTPUT_COUNT_EXTRA_BYTES
        + MERGE_MINING_OUTPUT_BYTES
        + TREE_OUTPUT_BYTES
        + MAX_PADDING_OUTPUT_BYTES
        + COMMITMENT_OUTPUT_BYTES
        == BCH_COINBASE_BYTES_BESIDE_PAYOUTS
);

/// Refuse a Bitcoin Cash coinbase the share chain would refuse: larger than
/// `split`'s coinbase limit, or, for a token share, with 253 outputs or more.
///
/// The job builders call it on every coinbase they hand out. The hybrid
/// payout keeps room for every other field at its worst case, so only a
/// scriptSig past Bitcoin Cash's 100 bytes, such as one swollen by a
/// template's `coinbaseaux` flags, can exceed the limit, and Bitcoin Cash
/// rejects that block anyway.
pub(crate) fn check_bch_coinbase_limit(
    coinbase: &Transaction,
    split: PayoutSplit,
) -> Result<(), WorkError> {
    let Some(limit) = split.coinbase_limit() else {
        return Ok(());
    };
    let size = coinbase.total_size();
    if size > limit {
        return Err(WorkError {
            message: format!(
                "Bitcoin Cash coinbase of {size} bytes exceeds the share chain's {limit}-byte limit"
            ),
        });
    }
    if limit == BCH_TOKEN_SHARE_COINBASE_LIMIT
        && coinbase.output.len() >= MAX_TOKEN_SHARE_COINBASE_OUTPUTS
    {
        return Err(WorkError {
            message: format!(
                "Bitcoin Cash token share coinbase has {} outputs, at least {MAX_TOKEN_SHARE_COINBASE_OUTPUTS}",
                coinbase.output.len()
            ),
        });
    }
    Ok(())
}

/// Parse Address from a string provided by the miner.
///
/// Delegates to `p2poolv2_config::parse_address` and converts the error.
#[allow(dead_code)]
pub fn parse_address(address: &str, network: Network) -> Result<PayoutAddress, WorkError> {
    p2poolv2_config::parse_address(address, network)
        .map(PayoutAddress::from)
        .map_err(WorkError::from)
}

/// Get timestamp from provider, in seconds and nanoseconds.
#[allow(dead_code)]
pub(crate) fn get_timestamp_bytes<T: TimeProvider + ?Sized>(time_provider: &T) -> u64 {
    time_provider
        .now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos() as u64
}

/// Build outputs for the transaction from the provided address and value and pairs.
#[allow(dead_code)]
fn build_outputs(output_data: &[OutputPair]) -> Vec<TxOut> {
    output_data
        .iter()
        .map(|pair| TxOut {
            value: pair.amount,
            script_pubkey: pair.address.script_pubkey(),
        })
        .collect()
}

#[allow(dead_code)]
/// Append a BIP141 witness commitment output if present.
fn append_default_witness_commitment(
    outputs: &mut Vec<TxOut>,
    default_witness_commitment: Option<&WitnessCommitment>,
) {
    if let Some(commitment) = default_witness_commitment {
        outputs.push(TxOut {
            value: Amount::ZERO,
            script_pubkey: commitment.to_script_buf(),
        });
    }
}

/// The output carrying the share commitment hash: `OP_RETURN OP_PUSHBYTES_32 <hash>`.
///
/// It is the coinbase's last output, so only the locktime follows it. Its
/// script does not match the BIP141 witness commitment pattern
/// (`6a24aa21a9ed`), so the witness commitment output before it is still the
/// one BIP141 selects.
pub(crate) fn commitment_output(commitment_hash: &sha256::Hash) -> TxOut {
    TxOut {
        value: Amount::ZERO,
        script_pubkey: Builder::new()
            .push_opcode(OP_RETURN)
            .push_slice(commitment_hash.as_byte_array())
            .into_script(),
    }
}

/// Whether `output` is a share commitment output: zero value and the exact
/// 34-byte script `OP_RETURN OP_PUSHBYTES_32 <32 bytes>`.
pub(crate) fn is_share_commitment_output(output: &TxOut) -> bool {
    let script = output.script_pubkey.as_bytes();
    output.value == Amount::ZERO
        && script.len() == COMMITMENT_SCRIPT_LENGTH
        && script[0] == OP_RETURN.to_u8()
        && script[1] == OP_PUSHBYTES_32.to_u8()
}

/// A zero-value `OP_RETURN` output pushing `padding_length` zero bytes.
///
/// `padding_length` is below `SHA256_BLOCK_SIZE`, so the push is a single
/// `OP_PUSHBYTES_n` opcode and the output grows by exactly one byte per byte
/// of padding.
fn padding_output(padding_length: usize) -> TxOut {
    let padding = PushBytesBuf::try_from(vec![0u8; padding_length])
        .expect("padding is shorter than SHA256_BLOCK_SIZE, far under the push limit");
    TxOut {
        value: Amount::ZERO,
        script_pubkey: Builder::new()
            .push_opcode(OP_RETURN)
            .push_slice(padding)
            .into_script(),
    }
}

/// The zero-value outputs a declared coinbase carries beside its PPLNS
/// payouts, each at its largest: output 0 with the exact empty merge-mining
/// commitment, then the largest padding and the commitment. A Job
/// Declaration token reserves room for them for a client of the requested
/// payout outputs extension, whose answer carries them.
pub(crate) fn declared_reservation_outputs() -> (TxOut, [TxOut; 2]) {
    (
        MergeMiningCommitment::empty().output(),
        [
            padding_output(SHA256_BLOCK_SIZE - 1),
            commitment_output(&sha256::Hash::all_zeros()),
        ],
    )
}

/// Bytes of padding that bring `unpadded_prefix_length` up to the next
/// multiple of `SHA256_BLOCK_SIZE`; zero when it is already a multiple.
fn padding_to_block_boundary(unpadded_prefix_length: usize) -> usize {
    (SHA256_BLOCK_SIZE - unpadded_prefix_length % SHA256_BLOCK_SIZE) % SHA256_BLOCK_SIZE
}

/// Append the padding and commitment outputs, padding so the serialized
/// coinbase prefix -- everything before the commitment output -- is a whole
/// number of SHA256 blocks.
///
/// The padding length depends on everything before it (payouts, scriptSig,
/// witness commitment) and is determined by it: the validator rebuilds the
/// coinbase with this function and gets the same padding, and a proof
/// verifier never sees it, as it lies inside the midstate.
///
/// The coinbase is sized once, with an empty padding output already in
/// place. Padding it by n bytes then grows the coinbase by exactly n: the
/// push stays one `OP_PUSHBYTES_n` opcode, the script length stays a one-byte
/// CompactSize, and the output count does not change.
fn append_commitment_outputs(coinbase: &mut Transaction, commitment_hash: &sha256::Hash) {
    coinbase.output.push(padding_output(0));
    coinbase.output.push(commitment_output(commitment_hash));

    let unpadded_prefix_length = coinbase.base_size() - COMMITMENT_TAIL_LENGTH;
    let padding_length = padding_to_block_boundary(unpadded_prefix_length);
    let [padding, _commitment] = coinbase
        .output
        .last_chunk_mut()
        .expect("the padding and commitment outputs were just appended");
    *padding = padding_output(padding_length);

    debug_assert!(
        (coinbase.base_size() - COMMITMENT_TAIL_LENGTH).is_multiple_of(SHA256_BLOCK_SIZE)
    );
}

/// Build a coinbase transaction from the provided output pairs and height.
///
/// Example of a coinbase transaction:
/// coinbase generated by ckpool for regtest four txns
/// [2025-05-23 07:11:04.762] Coinb1: 01000000010000000000000000000000000000000000000000000000000000000000000000ffffffff2d02fa0100046803306804eba96d2d0c
/// [2025-05-23 07:11:04.762] Coinb2: 0a636b706f6f6c0a2f7032706f6f6c76322fffffffff034f2d822400000000
/// [2025-05-23 07:11:04.762] Header: 2000000065a7ea67c8083743a195e7ec5b424bdca660573756eab19968460fbf5e9a18370000000000000000000000000000000000000000000000000000000000000000683003
/// 68207fffff000000000000008000000000000000000000000000000000000000000000000000000000
///
/// Coinbase1:
/// 01000000010000000000000000000000000000000000000000000000000000000000000000ffffffff - standard header for single output coinbase
/// 2d - script length
/// 02fa01 - height
/// 00 - empty flags
/// 04 68033068 - timestamp seconds
/// 04 eba96d2d - enonce1 from tv_nsec ??
/// 0c - 12, the length of the two nonces put together
#[allow(dead_code)]
/// Build a coinbase transaction for the share chain.
///
/// When `extranonce` is provided, it replaces the placeholder separator
/// in the scriptSig. When `None`, the separator placeholder is left in
/// place (used by the stratum server before split_coinbase).
///
/// When `commitment_hash` is provided, the coinbase ends with a padding output
/// and the commitment output (`commitment_output`), padded so the bytes before
/// the commitment output are a whole number of SHA256 blocks. The commitment
/// is then checkable from a SHA256 midstate of that prefix, the hash, the
/// locktime and the merkle branch -- without the payout outputs.
#[allow(clippy::too_many_arguments)] // wiring constructor: each parameter is a distinct collaborator, a params struct would only move the list
pub(crate) fn build_bitcoin_coinbase_transaction(
    version: Version,
    output_data: &[OutputPair],
    height: i64,
    aux_flags: PushBytesBuf,
    default_witness_commitment: Option<&WitnessCommitment>,
    pool_signature: &[u8],
    commitment_hash: Option<sha256::Hash>,
    nsecs: u64,
    extranonce: Option<&[u8]>,
) -> Result<Transaction, WorkError> {
    build_coinbase(
        version,
        output_data,
        height,
        aux_flags,
        default_witness_commitment,
        pool_signature,
        commitment_hash,
        nsecs,
        extranonce,
        None,
        None,
    )
}

/// Put the Bitcoin Cash merge-mining commitment, if any, at output 0, before
/// every payout, as merge-mining format v2 requires: a token covenant finds
/// it right after the coinbase's fixed-shape head without a search.
///
/// The one place the builder decides where the merge-mining output sits.
/// The share commitment output stays last with its padding
/// (`append_commitment_outputs`), and `validate_custom_job` reads a declared
/// job's commitment from output 0.
fn place_merge_mining_output(
    outputs: &mut Vec<TxOut>,
    merge_mining: Option<MergeMiningCommitment>,
) {
    if let Some(commitment) = merge_mining {
        outputs.insert(0, commitment.output());
    }
}

/// Build a coinbase, optionally adding the Bitcoin Cash merge-mining output
/// (`place_merge_mining_output`) at output 0 and the payout tree's root
/// output (`tree_output`) right after the direct payouts.
///
/// The outputs are output 0, the donation, the fee, the direct payouts in
/// canonical order, the tree output, then the padding and the share
/// commitment last (`bch-hybrid-payouts.md`, 3.6). BCH sets no rule on
/// output order inside a transaction, so this order is the share chain's.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_coinbase(
    version: Version,
    output_data: &[OutputPair],
    height: i64,
    aux_flags: PushBytesBuf,
    default_witness_commitment: Option<&WitnessCommitment>,
    pool_signature: &[u8],
    commitment_hash: Option<sha256::Hash>,
    nsecs: u64,
    extranonce: Option<&[u8]>,
    merge_mining: Option<MergeMiningCommitment>,
    tree_output: Option<&TxOut>,
) -> Result<Transaction, WorkError> {
    if output_data.is_empty() {
        return Err(WorkError {
            message: "Empty output distribution".to_string(),
        });
    }
    // Before the height goes into the scriptSig: a share header carries any
    // number as its height.
    let lock_time = height
        .checked_sub(1)
        .and_then(|height| u32::try_from(height).ok())
        .and_then(|height| LockTime::from_height(height).ok())
        .ok_or_else(|| WorkError {
            message: "Error getting locktime from height".into(),
        })?;

    let extranonce_bytes = match extranonce {
        Some(bytes) => bytes,
        None => &EXTRANONCE_SEPARATOR,
    };
    let mut extranonce_buf = PushBytesBuf::with_capacity(extranonce_bytes.len());
    extranonce_buf.extend_from_slice(extranonce_bytes).unwrap();

    let mut signature_buf = PushBytesBuf::with_capacity(pool_signature.len());
    signature_buf.extend_from_slice(pool_signature).unwrap();

    let coinbase_script = Builder::new()
        .push_int(height)
        .push_slice(aux_flags)
        .push_slice(extranonce_buf)
        .push_slice(nsecs.to_le_bytes())
        .push_slice(signature_buf)
        .into_script();

    let mut outputs = build_outputs(output_data);
    outputs.extend(tree_output.cloned());
    append_default_witness_commitment(&mut outputs, default_witness_commitment);
    place_merge_mining_output(&mut outputs, merge_mining);

    let mut coinbase_tx = Transaction {
        version,
        lock_time,
        input: vec![TxIn {
            previous_output: bitcoin::OutPoint {
                txid: sha256d::Hash::all_zeros().into(),
                vout: u32::MAX,
            },
            script_sig: coinbase_script,
            sequence: BIP54_COINBASE_SEQUENCE,
            witness: Vec::<Vec<u8>>::new().into(),
        }],
        output: outputs,
    };
    if let Some(hash) = commitment_hash {
        append_commitment_outputs(&mut coinbase_tx, &hash);
    }
    Ok(coinbase_tx)
}

/// Reconstruct a declared BCH coinbase with the same canonical payout tail:
/// `payouts`' direct outputs and tree output, which the caller split at the
/// declared commitment's limit.
pub(crate) fn build_declared_coinbase(
    payouts: &CoinbasePayouts,
    height: u64,
    commitment_hash: sha256::Hash,
    extranonce: &[u8],
    declared: &BchCoinbase,
) -> Result<Transaction, WorkError> {
    declared.validate(height).map_err(|message| WorkError {
        message: message.into(),
    })?;
    if extranonce.len() != EXTRANONCE_SEPARATOR.len() {
        return Err(WorkError {
            message: "declared BCH extranonce must be 12 bytes".into(),
        });
    }
    let mut coinbase = build_coinbase(
        Version::TWO,
        &payouts.outputs,
        height as i64,
        PushBytesBuf::new(),
        None,
        &[],
        None,
        0,
        Some(extranonce),
        Some(declared.merge_mining),
        payouts.tree_output().as_ref(),
    )?;
    let mut script = Vec::with_capacity(declared.prefix.len() + extranonce.len());
    script.extend_from_slice(&declared.prefix);
    script.extend_from_slice(extranonce);
    coinbase.input[0].script_sig = script.into();
    append_commitment_outputs(&mut coinbase, &commitment_hash);
    Ok(coinbase)
}

/// Splits the coinbase transaction into two parts: coinbase1 and coinbase2, separated by our
/// extranonce2 separator.
#[allow(dead_code)]
pub fn split_coinbase(coinbase: &Transaction) -> Result<(String, String), WorkError> {
    let deserialized_coinbase = serialize::<Transaction>(coinbase);
    let separator_pos = match deserialized_coinbase
        .as_slice()
        .windows(EXTRANONCE1_SIZE + EXTRANONCE2_SIZE)
        .position(|window| window == EXTRANONCE_SEPARATOR)
    {
        Some(pos) => pos,
        None => {
            return Err(WorkError {
                message: "Invalid coinbase transaction".to_string(),
            });
        }
    };

    let coinbase1 = hex::encode(&deserialized_coinbase[..separator_pos]);
    let coinbase2 = hex::encode(
        &deserialized_coinbase[separator_pos + (EXTRANONCE1_SIZE + EXTRANONCE2_SIZE)..],
    );
    Ok((coinbase1, coinbase2))
}

/// Parses the `coinbase2` hex string to extract the transaction outputs.
///
/// Based on `build_bitcoin_coinbase_transaction` and `split_coinbase`,
/// `coinbase2` has the following structure:
///
///  `nsecs` (`[0x08] + [8 bytes]`)
///  `pool_signature`, the coinbase tag (a data push: its opcode, then its
///  bytes)
///  `sequence` (4 bytes)
///  `output_count` (CompactSize)
///  `outputs` (serialized `Vec<TxOut>`, ending with the padding and
///  commitment outputs when a commitment is present)
///  `lock_time` (4 bytes)
///
/// This function parses this structure to return the `Vec<TxOut>`. The two
/// pushes are read as script pushes, so the coinbase tag gives its own
/// length, whatever the operator, node and chain lines hold.
pub fn extract_outputs_from_coinbase2(coinbase2_hex: &str) -> Result<Vec<TxOut>, WorkError> {
    let coinbase2_bytes = Vec::from_hex(coinbase2_hex).map_err(|_| WorkError {
        message: "Error parsing coinbase hex".into(),
    })?;

    let script_sig_part2_len = script_sig_part2_length(&coinbase2_bytes)?;
    let output_data_start_index = script_sig_part2_len + SEQUENCE_LENGTH;

    // Bounds check: need at least start_index + LOCKTIME_LENGTH bytes
    let min_len = output_data_start_index + LOCKTIME_LENGTH;
    if coinbase2_bytes.len() < min_len {
        return Err(WorkError {
            message: "coinbase2 too short".into(),
        });
    }

    let output_data_end_index = coinbase2_bytes.len() - LOCKTIME_LENGTH;
    let output_data = &coinbase2_bytes[output_data_start_index..output_data_end_index];

    deserialize::<Vec<TxOut>>(output_data).map_err(|_| WorkError {
        message: "Bad outputs in coinbase2".into(),
    })
}

/// The bytes of the nanosecond time push and the coinbase tag push that
/// start `coinbase2_bytes`, read as script pushes.
fn script_sig_part2_length(coinbase2_bytes: &[u8]) -> Result<usize, WorkError> {
    let mut pushes = Script::from_bytes(coinbase2_bytes).instructions();
    let has_both_pushes = matches!(
        pushes.next(),
        Some(Ok(Instruction::PushBytes(nsecs))) if nsecs.len() == 8
    ) && matches!(pushes.next(), Some(Ok(Instruction::PushBytes(_))));
    if !has_both_pushes {
        return Err(WorkError {
            message: "coinbase2 too short for its nanosecond time and coinbase tag pushes".into(),
        });
    }
    Ok(coinbase2_bytes.len() - pushes.as_script().len())
}

/// Extracts the commitment hash from the coinbase's last output.
///
/// The last output must be exactly `OP_RETURN OP_PUSHBYTES_32 <32 bytes>`,
/// as written by `commitment_output`.
pub fn extract_commitment_hash_from_coinbase(
    coinbase: &Transaction,
) -> Result<sha256::Hash, WorkError> {
    let last_output = coinbase.output.last().ok_or_else(|| WorkError {
        message: "Bitcoin coinbase has no outputs".to_string(),
    })?;
    let script = last_output.script_pubkey.as_bytes();
    let has_commitment_layout = script.len() == COMMITMENT_SCRIPT_LENGTH
        && script[0] == OP_RETURN.to_u8()
        && script[1] == OP_PUSHBYTES_32.to_u8();
    if !has_commitment_layout {
        return Err(WorkError {
            message: "Bitcoin coinbase last output is not a 32-byte commitment".to_string(),
        });
    }
    let mut hash_bytes = [0u8; 32];
    hash_bytes.copy_from_slice(&script[2..]);
    Ok(sha256::Hash::from_byte_array(hash_bytes))
}

/// The values a bitcoin coinbase carries that its share header does not:
/// what `build_bitcoin_coinbase_transaction` takes besides the payouts, the
/// height and the commitment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CoinbaseFields {
    /// The coinbaseaux flags push, the scriptSig's second item.
    pub(crate) aux_flags: PushBytesBuf,
    /// The extranonce push (enonce1 || enonce2), the scriptSig's third item.
    pub(crate) extranonce: Vec<u8>,
    /// The nanosecond timestamp push, the scriptSig's fourth item.
    pub(crate) nsecs: u64,
    /// The pool signature push, the fifth item of the scriptSig: the coinbase tag
    /// of the node that built the coinbase (`coinbase_tag`), whatever its
    /// lines and length. It only tags the coinbase, so it is read from the
    /// block rather than taken from config: nodes with different tags, or
    /// older nodes with a plain signature, still agree on validity.
    pub(crate) pool_signature: Vec<u8>,
    /// The BIP141 witness commitment output, if the coinbase has one.
    pub(crate) witness_commitment: Option<WitnessCommitment>,
}

/// Read the values `build_bitcoin_coinbase_transaction` put into a coinbase
/// that a share header does not carry.
///
/// Validation rebuilds the expected coinbase with these and compares it whole
/// with the coinbase, so this only has to find each value where the builder
/// writes it: the scriptSig pushes in order, and the witness commitment as the
/// output before the padding and commitment outputs.
pub(crate) fn parse_bitcoin_coinbase_fields(
    coinbase: &Transaction,
) -> Result<CoinbaseFields, WorkError> {
    let input = match coinbase.input.as_slice() {
        [input] => input,
        _ => {
            return Err(WorkError {
                message: "Bitcoin coinbase must have exactly one input".to_string(),
            });
        }
    };
    //* The first push is the height, which the header carries. The next four
    //* are the aux flags, the extranonce, the nanosecond timestamp and the
    //* pool signature, the coinbase tag, read as opaque bytes of any length.
    let mut pushes = input
        .script_sig
        .instructions()
        .skip(1)
        .map(|instruction| match instruction {
            Ok(Instruction::PushBytes(bytes)) => Ok(bytes.as_bytes().to_vec()),
            _ => Err(WorkError {
                message: "Bitcoin coinbase scriptSig item is not a data push".to_string(),
            }),
        });
    let mut next_push = |name: &str| {
        pushes.next().unwrap_or_else(|| {
            Err(WorkError {
                message: format!("Bitcoin coinbase scriptSig has no {name}"),
            })
        })
    };
    let aux_flags = PushBytesBuf::try_from(next_push("aux flags")?).map_err(|_| WorkError {
        message: "Bitcoin coinbase aux flags are too long".to_string(),
    })?;
    let extranonce = next_push("extranonce")?;
    let nsecs_bytes: [u8; 8] =
        next_push("nanosecond timestamp")?
            .try_into()
            .map_err(|_| WorkError {
                message: "Bitcoin coinbase nanosecond timestamp is not 8 bytes".to_string(),
            })?;
    let pool_signature = next_push("pool signature")?;

    let witness_commitment = coinbase.output.iter().rev().skip(2).find_map(|output| {
        let script: [u8; WITNESS_COMMITMENT_LENGTH] =
            output.script_pubkey.as_bytes().try_into().ok()?;
        script
            .starts_with(&BIP141_COMMITMENT_HEADER)
            .then(|| WitnessCommitment::new(script))
    });

    Ok(CoinbaseFields {
        aux_flags,
        extranonce,
        nsecs: u64::from_le_bytes(nsecs_bytes),
        pool_signature,
        witness_commitment,
    })
}

#[cfg(test)]
mod tests {
    use crate::shares::share_commitment::ShareCommitment;
    use crate::shares::witness_commitment::WitnessCommitment;
    use crate::utils::time_provider::SystemTimeProvider;
    use bitcoin::hex::DisplayHex;
    use std::str::FromStr;

    use super::*;
    use crate::accounting::payout::payout_distribution::build_pplns_outputs;
    use crate::accounting::payout::payout_levels::PplnsWeights;
    use crate::stratum::work::block_template::parse_flags;
    use crate::test_utils::PUBKEY_2G;
    use crate::{
        stratum::work::block_template::BlockTemplate,
        test_utils::{create_test_commitment, genesis_for_tests},
    };
    use bitcoin::Address;
    use bitcoin::PubkeyHash;
    use bitcoin::PublicKey;
    use std::collections::HashMap;

    #[test]
    fn test_parse_address_valid_mainnet() {
        let addr = "1HpRF3JgafxaqjhMEjLNbevpRVvAp15t3A";
        let result = parse_address(addr, Network::Bitcoin);
        assert!(result.is_ok());
    }

    #[test]
    fn test_parse_address_valid_testnet() {
        let addr = "tb1q0afww6y0kgl4tyjjyv6xlttvfwdfqxvrfzz35f";
        let result = parse_address(addr, Network::Testnet);
        assert!(result.is_ok());
    }

    #[test]
    fn test_parse_address_invalid_format() {
        let addr = "not_a_valid_address";
        let result = parse_address(addr, Network::Bitcoin);
        assert!(result.is_err());
        assert!(
            result
                .err()
                .unwrap()
                .to_string()
                .contains("Invalid address")
        );
    }

    #[test]
    fn test_parse_address_wrong_network() {
        // This is a mainnet address, but we require testnet
        let addr = "1HpRF3JgafxaqjhMEjLNbevpRVvAp15t3A";
        let result = parse_address(addr, Network::Testnet);
        assert!(result.is_err());
        let msg = result.err().unwrap().to_string();
        assert!(msg.contains("Address does not match network"));
        assert!(msg.contains("testnet"));
    }

    #[test]
    fn test_build_coinbase_transaction_without_default_witness() {
        let addr = parse_address(
            "1HpRF3JgafxaqjhMEjLNbevpRVvAp15t3A",
            bitcoin::Network::Bitcoin,
        )
        .unwrap();
        let value = Amount::from_str("50 BTC").unwrap();
        let height = 100;
        let coinbase = build_bitcoin_coinbase_transaction(
            Version(2),
            &[OutputPair {
                address: addr.clone(),
                amount: value,
            }],
            height,
            PushBytesBuf::from(&[0u8]),
            None,
            &[],
            None,
            get_timestamp_bytes(&SystemTimeProvider),
            None,
        )
        .unwrap();

        // Check version and BIP54 lock_time (height - 1)
        assert_eq!(coinbase.version, Version(2));
        assert_eq!(
            coinbase.lock_time,
            LockTime::from_height(height as u32 - 1).unwrap()
        );

        // Check input
        assert_eq!(coinbase.input.len(), 1);
        let input = &coinbase.input[0];
        assert_eq!(
            input.previous_output.txid,
            sha256d::Hash::all_zeros().into()
        );
        assert_eq!(input.previous_output.vout, u32::MAX);
        assert_eq!(input.sequence, BIP54_COINBASE_SEQUENCE);

        let script_bytes = input.script_sig.as_bytes();
        // Check coinbase script contains height
        assert!(script_bytes.contains(&(height as u8)));
        // Check coinbase script contains extranonce separator
        assert!(
            script_bytes
                .windows(EXTRANONCE1_SIZE + EXTRANONCE2_SIZE)
                .any(|w| w == EXTRANONCE_SEPARATOR)
        );

        // Check output
        assert_eq!(coinbase.output.len(), 1);
        let output = &coinbase.output[0];
        assert_eq!(output.value, value);
        assert_eq!(output.script_pubkey, addr.script_pubkey());
    }

    /// The coinbase of the block at `height`, paying one payee.
    fn coinbase_at(height: i64) -> Result<Transaction, WorkError> {
        build_bitcoin_coinbase_transaction(
            Version::TWO,
            &[bch_payout(1, 25_000_000)],
            height,
            PushBytesBuf::new(),
            None,
            b"P2Poolv2",
            None,
            0,
            None,
        )
    }

    /// The locktime is the height less one, and a locktime from 500,000,000
    /// on is a time, so these are the first and the last height with one.
    #[test]
    fn test_the_first_and_the_last_height_with_a_locktime_are_built() {
        assert_eq!(coinbase_at(1).unwrap().lock_time, LockTime::ZERO);
        assert_eq!(
            coinbase_at(500_000_000).unwrap().lock_time,
            LockTime::from_height(499_999_999).unwrap()
        );
    }

    /// Every other height is an error: it does not panic, and one past 32
    /// bits does not get the locktime of a low block.
    #[test]
    fn test_a_height_without_a_locktime_is_refused() {
        for height in [
            i64::MIN,
            -1,
            0,
            500_000_001,
            1 << 32,
            (1 << 32) + 1,
            i64::MAX,
        ] {
            assert!(coinbase_at(height).is_err(), "height {height}");
        }
    }

    #[test]
    fn test_split_coinbase_without_default_commitment() {
        let addr = parse_address(
            "1HpRF3JgafxaqjhMEjLNbevpRVvAp15t3A",
            bitcoin::Network::Bitcoin,
        )
        .unwrap();
        let value = Amount::from_str("50 BTC").unwrap();
        let height = 100;
        let coinbase = build_bitcoin_coinbase_transaction(
            Version(2),
            &[OutputPair {
                address: addr.clone(),
                amount: value,
            }],
            height,
            PushBytesBuf::from(&[0u8]),
            None,
            &[],
            None,
            get_timestamp_bytes(&SystemTimeProvider),
            None,
        )
        .unwrap();

        let (coinbase1, coinbase2) = split_coinbase(&coinbase).unwrap();

        // Reconstruct the coinbase by concatenating coinbase1, extranonce2, and coinbase2
        let extranonce2 = EXTRANONCE_SEPARATOR.to_vec();
        let coinbase1_bytes = hex::decode(&coinbase1).unwrap();
        let coinbase2_bytes = hex::decode(&coinbase2).unwrap();

        let mut reconstructed = Vec::new();
        reconstructed.extend_from_slice(&coinbase1_bytes);
        reconstructed.extend_from_slice(&extranonce2);
        reconstructed.extend_from_slice(&coinbase2_bytes);

        let reconstructed_coinbase: Transaction =
            bitcoin::consensus::deserialize(&reconstructed).unwrap();
        assert_eq!(reconstructed_coinbase, coinbase);
    }

    #[test]
    fn test_building_coinbase_with_regtest_ckpool_data() {
        // Load GBT and expected notify JSON
        let data = include_str!(
            "../../../../p2poolv2_tests/test_data/gbt/regtest/ckpool/four-txns/gbt.json"
        );
        let template: BlockTemplate = serde_json::from_str(data).expect("Invalid JSON");

        let data = include_str!(
            "../../../../p2poolv2_tests/test_data/gbt/regtest/ckpool/four-txns/notify.json"
        );
        let _notify: serde_json::Value = serde_json::from_str(data).expect("Invalid JSON");

        // Address used in ckpool regtest conf
        let address = parse_address(
            "bcrt1qe2qaq0e8qlp425pxytrakala7725dynwhknufr",
            bitcoin::Network::Regtest,
        )
        .unwrap();

        let donation_address = parse_address(
            "bcrt1qlk935ze2fsu86zjp395uvtegztrkaezawxx0wf",
            bitcoin::Network::Regtest,
        )
        .unwrap();

        let coinbase = build_bitcoin_coinbase_transaction(
            Version(1), // ckpool uses version 1
            &[
                OutputPair {
                    address: address.clone(),
                    amount: Amount::from_str("49 BTC").unwrap(),
                },
                OutputPair {
                    address: donation_address.clone(),
                    amount: Amount::from_str("1 BTC").unwrap(), // ckpool uses 2% donation address. We replicate that for test.
                },
            ],
            template.height as i64,
            PushBytesBuf::from(&[0u8]),
            template
                .default_witness_commitment
                .as_deref()
                .and_then(|hex_str| WitnessCommitment::from_hex(hex_str).ok())
                .as_ref(),
            b"P2Poolv2",
            None,
            get_timestamp_bytes(&SystemTimeProvider),
            None,
        )
        .unwrap();

        assert_eq!(coinbase.version, Version(1));
        assert_eq!(
            coinbase.lock_time,
            LockTime::from_height(template.height as u32 - 1).unwrap()
        );
        assert_eq!(coinbase.input.len(), 1);
        let input = &coinbase.input[0];
        assert_eq!(
            input.previous_output.txid,
            sha256d::Hash::all_zeros().into()
        );
        assert_eq!(input.previous_output.vout, u32::MAX);
        assert_eq!(input.sequence, BIP54_COINBASE_SEQUENCE);
        assert_eq!(input.witness.len(), 0); // No witness data in this test
        assert_eq!(coinbase.output.len(), 3);
        let output1 = &coinbase.output[0];
        let output2 = &coinbase.output[1];
        let output3 = &coinbase.output[2];

        assert_eq!(output1.value, Amount::from_str("49 BTC").unwrap());
        assert_eq!(output1.script_pubkey, address.script_pubkey());

        assert_eq!(output2.value, Amount::from_str("1 BTC").unwrap());
        assert_eq!(output2.script_pubkey, donation_address.script_pubkey());

        assert_eq!(output3.value, Amount::ZERO);
        assert_eq!(
            Some(output3.script_pubkey.to_hex_string()),
            template.default_witness_commitment
        );

        // Check the coinbase input script layout:
        // [height][flags][EXTRANONCE_SEPARATOR][nsecs][pool_sig]
        assert_eq!(coinbase.input[0].script_sig.len(), 36);
        let script_bytes = coinbase.input[0].script_sig.as_bytes();
        assert_eq!(script_bytes[0], 2);
        assert_eq!(script_bytes[1..3].as_hex().to_string(), "fa01"); // Height 506 in little-endian
        assert_eq!(script_bytes[3..5].as_hex().to_string(), "0100"); // Flags (empty in this case)
        assert_eq!(script_bytes[5..6].as_hex().to_string(), "0c"); // Extranonce separator length (12 bytes)
        assert_eq!(script_bytes[6..18], EXTRANONCE_SEPARATOR); // Extranonce separator
        assert_eq!(script_bytes[18..19].as_hex().to_string(), "08"); // Timestamp length (8 bytes for u64 nanos)
        assert_eq!(script_bytes[27], 8u8); // Pool signature length
        assert_eq!(
            &script_bytes[28..36],
            b"P2Poolv2", // Check the pool signature
        );
    }

    #[test]
    fn test_building_coinbase_with_share_commitment_should_include_the_commitment() {
        // Load GBT and expected notify JSON
        let data = include_str!(
            "../../../../p2poolv2_tests/test_data/gbt/regtest/ckpool/four-txns/gbt.json"
        );
        let template: BlockTemplate = serde_json::from_str(data).expect("Invalid JSON");

        let data = include_str!(
            "../../../../p2poolv2_tests/test_data/gbt/regtest/ckpool/four-txns/notify.json"
        );
        let _notify: serde_json::Value = serde_json::from_str(data).expect("Invalid JSON");

        // Address used in ckpool regtest conf
        let address = parse_address(
            "bcrt1qe2qaq0e8qlp425pxytrakala7725dynwhknufr",
            bitcoin::Network::Regtest,
        )
        .unwrap();

        let donation_address = parse_address(
            "bcrt1qlk935ze2fsu86zjp395uvtegztrkaezawxx0wf",
            bitcoin::Network::Regtest,
        )
        .unwrap();

        let genesis = genesis_for_tests();

        let share_commitment = create_test_commitment();
        let share_commitment = ShareCommitment {
            prev_share_blockhash: genesis.block_hash(),
            ..share_commitment
        };

        let share_commitment_cloned = share_commitment.clone();

        let coinbase = build_bitcoin_coinbase_transaction(
            Version(1), // ckpool uses version 1
            &[
                OutputPair {
                    address: address.clone(),
                    amount: Amount::from_str("49 BTC").unwrap(),
                },
                OutputPair {
                    address: donation_address.clone(),
                    amount: Amount::from_str("1 BTC").unwrap(), // ckpool uses 2% donation address. We replicate that for test.
                },
            ],
            template.height as i64,
            PushBytesBuf::from(&[0u8]),
            template
                .default_witness_commitment
                .as_deref()
                .and_then(|hex_str| WitnessCommitment::from_hex(hex_str).ok())
                .as_ref(),
            b"P2Poolv2",
            Some(share_commitment.hash()),
            get_timestamp_bytes(&SystemTimeProvider),
            None,
        )
        .unwrap();

        assert_eq!(coinbase.version, Version(1));
        assert_eq!(
            coinbase.lock_time,
            LockTime::from_height(template.height as u32 - 1).unwrap()
        );
        assert_eq!(coinbase.input.len(), 1);
        let input = &coinbase.input[0];
        assert_eq!(
            input.previous_output.txid,
            sha256d::Hash::all_zeros().into()
        );
        assert_eq!(input.previous_output.vout, u32::MAX);
        assert_eq!(input.sequence, BIP54_COINBASE_SEQUENCE);
        assert_eq!(input.witness.len(), 0); // No witness data in this test
        // 2 payouts, witness commitment, padding, share commitment
        assert_eq!(coinbase.output.len(), 5);
        let output1 = &coinbase.output[0];
        let output2 = &coinbase.output[1];
        let output3 = &coinbase.output[2];
        let output4 = &coinbase.output[3];
        let output5 = &coinbase.output[4];

        assert_eq!(output1.value, Amount::from_str("49 BTC").unwrap());
        assert_eq!(output1.script_pubkey, address.script_pubkey());

        assert_eq!(output2.value, Amount::from_str("1 BTC").unwrap());
        assert_eq!(output2.script_pubkey, donation_address.script_pubkey());

        assert_eq!(output3.value, Amount::ZERO);
        assert_eq!(
            Some(output3.script_pubkey.to_hex_string()),
            template.default_witness_commitment
        );

        // Padding then the share commitment end the outputs
        assert_eq!(output4.value, Amount::ZERO);
        assert!(output4.script_pubkey.is_op_return());
        assert_eq!(*output5, commitment_output(&share_commitment_cloned.hash()));

        // Check the coinbase input script layout:
        // [height][flags][EXTRANONCE_SEPARATOR][nsecs][pool_sig]
        assert_eq!(coinbase.input[0].script_sig.len(), 36);
        let script_bytes = coinbase.input[0].script_sig.as_bytes();
        assert_eq!(script_bytes[0], 2);
        assert_eq!(script_bytes[1..3].as_hex().to_string(), "fa01"); // Height 506 in little-endian
        assert_eq!(script_bytes[3..5].as_hex().to_string(), "0100"); // Flags (empty in this case)
        assert_eq!(script_bytes[5..6].as_hex().to_string(), "0c"); // Extranonce separator length (12 bytes)
        assert_eq!(script_bytes[6..18], EXTRANONCE_SEPARATOR); // Extranonce separator
        assert_eq!(script_bytes[18..19].as_hex().to_string(), "08"); // Timestamp length (8 bytes for u64 nanos)
        assert_eq!(script_bytes[27], 8u8); // Pool signature length
        assert_eq!(
            &script_bytes[28..36],
            b"P2Poolv2", // Check the pool signature
        );
    }

    #[test]
    fn test_extract_outputs_from_coinbase2_integration() {
        // This Test builds splits then parse

        let data = include_str!(
            "../../../../p2poolv2_tests/test_data/gbt/regtest/ckpool/four-txns/gbt.json"
        );
        let template: BlockTemplate = serde_json::from_str(data).expect("Invalid JSON");

        let address = parse_address(
            "bcrt1qe2qaq0e8qlp425pxytrakala7725dynwhknufr",
            bitcoin::Network::Regtest,
        )
        .unwrap();
        let donation_address = parse_address(
            "bcrt1qlk935ze2fsu86zjp395uvtegztrkaezawxx0wf",
            bitcoin::Network::Regtest,
        )
        .unwrap();

        let output_pairs = vec![
            OutputPair {
                address: address.clone(),
                amount: Amount::from_str("49 BTC").unwrap(),
            },
            OutputPair {
                address: donation_address.clone(),
                amount: Amount::from_str("1 BTC").unwrap(),
            },
        ];

        let pool_sig = b"P2Poolv2\x0fCyberAshven\x0fBCHN 29.2.1 node1\x0fzg690z";
        //  Build and Split
        let coinbase_tx = build_bitcoin_coinbase_transaction(
            Version(1),
            &output_pairs,
            template.height as i64,
            PushBytesBuf::from(&[0u8]),
            template
                .default_witness_commitment
                .as_deref()
                .and_then(|hex_str| WitnessCommitment::from_hex(hex_str).ok())
                .as_ref(),
            pool_sig,
            None,
            get_timestamp_bytes(&SystemTimeProvider),
            None,
        )
        .unwrap();

        let expected_outputs = coinbase_tx.output.clone();
        assert_eq!(expected_outputs.len(), 3); // 2 payments + 1 witness

        let (_coinbase1, coinbase2_hex) = split_coinbase(&coinbase_tx).unwrap();

        //  Parse
        let extracted_outputs = extract_outputs_from_coinbase2(&coinbase2_hex).unwrap();

        //  Verify
        assert_eq!(extracted_outputs, expected_outputs);
        assert_eq!(
            extracted_outputs[0].value,
            Amount::from_str("49 BTC").unwrap()
        );
        assert_eq!(
            extracted_outputs[1].value,
            Amount::from_str("1 BTC").unwrap()
        );
        assert_eq!(extracted_outputs[2].value, Amount::ZERO); // Witness
    }

    #[test]
    fn test_extract_outputs_from_coinbase2_bounds_checking() {
        // Test empty input
        let result = extract_outputs_from_coinbase2("");
        assert!(result.is_err());
        assert!(result.unwrap_err().message.contains("too short"));

        // Test input that's too short for the expected structure
        let short_hex = "00112233445566778899aabbccddeeff"; // 16 bytes = 32 hex chars
        let result = extract_outputs_from_coinbase2(short_hex);
        assert!(result.is_err());
        assert!(result.unwrap_err().message.contains("too short"));

        // A coinbase tag push longer than the bytes left is too short too
        let cut_tag_hex = format!("08{}40{}", "00".repeat(8), "00".repeat(4));
        let result = extract_outputs_from_coinbase2(&cut_tag_hex);
        assert!(result.unwrap_err().message.contains("too short"));

        // No room for the sequence and locktime after the pushes
        let no_sequence_hex = format!("08{}00{}", "00".repeat(8), "00".repeat(7));
        let result = extract_outputs_from_coinbase2(&no_sequence_hex);
        assert!(result.unwrap_err().message.contains("too short"));

        // Test exactly at minimum length (should fail on deserialize, not bounds)
        let min_hex = format!("08{}00{}", "00".repeat(8), "00".repeat(8));
        let result = extract_outputs_from_coinbase2(&min_hex);
        assert!(result.is_err());
        // This should fail on deserialize, not bounds check
        assert!(result.unwrap_err().message.contains("Bad outputs"));

        // Test invalid hex
        let result = extract_outputs_from_coinbase2("not_valid_hex!");
        assert!(result.is_err());
        assert!(result.unwrap_err().message.contains("parsing coinbase hex"));
    }

    #[test]
    fn test_extract_commitment_hash_from_coinbase_with_commitment() {
        let data = include_str!(
            "../../../../p2poolv2_tests/test_data/gbt/regtest/ckpool/four-txns/gbt.json"
        );
        let template: BlockTemplate = serde_json::from_str(data).expect("Invalid JSON");

        let address = parse_address(
            "bcrt1qe2qaq0e8qlp425pxytrakala7725dynwhknufr",
            bitcoin::Network::Regtest,
        )
        .unwrap();

        let share_commitment = ShareCommitment {
            prev_share_blockhash: genesis_for_tests().block_hash(),
            ..create_test_commitment()
        };
        let expected_hash = share_commitment.hash();

        let coinbase = build_bitcoin_coinbase_transaction(
            Version(1),
            &[OutputPair {
                address: address.clone(),
                amount: Amount::from_str("50 BTC").unwrap(),
            }],
            template.height as i64,
            PushBytesBuf::from(&[0u8]),
            None,
            b"P2Poolv2",
            Some(expected_hash),
            get_timestamp_bytes(&SystemTimeProvider),
            None,
        )
        .unwrap();

        let extracted_hash = extract_commitment_hash_from_coinbase(&coinbase).unwrap();
        assert_eq!(extracted_hash, expected_hash);
    }

    /// The parser returns exactly what the builder was given, so a coinbase
    /// rebuilt from the parsed values is the coinbase itself.
    #[test]
    fn test_parse_bitcoin_coinbase_fields_returns_builder_inputs() {
        let address = parse_address(
            "bcrt1qe2qaq0e8qlp425pxytrakala7725dynwhknufr",
            bitcoin::Network::Regtest,
        )
        .unwrap();
        let witness_commitment = WitnessCommitment::from_hex(
            "6a24aa21a9ede2f61c3f71d1defd3fa999dfa36953755c690689799962b48bebd836974e8cf9",
        )
        .unwrap();
        let extranonce = [
            0xaa, 0xbb, 0xcc, 0xdd, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88,
        ];
        let outputs = [OutputPair {
            address,
            amount: Amount::from_str("50 BTC").unwrap(),
        }];
        let commitment_hash = create_test_commitment().hash();

        let coinbase = build_bitcoin_coinbase_transaction(
            Version::TWO,
            &outputs,
            200,
            PushBytesBuf::from(&[0x01, 0x02, 0x03]),
            Some(&witness_commitment),
            b"OtherPool",
            Some(commitment_hash),
            1_700_000_000_123_456_789,
            Some(&extranonce),
        )
        .unwrap();

        let fields = parse_bitcoin_coinbase_fields(&coinbase).unwrap();

        assert_eq!(fields.aux_flags.as_bytes(), [0x01, 0x02, 0x03]);
        assert_eq!(fields.extranonce, extranonce);
        assert_eq!(fields.nsecs, 1_700_000_000_123_456_789);
        assert_eq!(fields.pool_signature, b"OtherPool");
        assert_eq!(fields.witness_commitment, Some(witness_commitment));
        let rebuilt = build_bitcoin_coinbase_transaction(
            Version::TWO,
            &outputs,
            200,
            fields.aux_flags,
            fields.witness_commitment.as_ref(),
            &fields.pool_signature,
            Some(commitment_hash),
            fields.nsecs,
            Some(&fields.extranonce),
        )
        .unwrap();
        assert_eq!(rebuilt, coinbase);
    }

    #[test]
    fn test_parse_bitcoin_coinbase_fields_without_witness_commitment() {
        let address = parse_address(
            "bcrt1qe2qaq0e8qlp425pxytrakala7725dynwhknufr",
            bitcoin::Network::Regtest,
        )
        .unwrap();
        let coinbase = build_bitcoin_coinbase_transaction(
            Version::TWO,
            &[OutputPair {
                address,
                amount: Amount::from_str("50 BTC").unwrap(),
            }],
            200,
            PushBytesBuf::from(&[0u8]),
            None,
            b"P2Poolv2",
            Some(create_test_commitment().hash()),
            1,
            None,
        )
        .unwrap();

        let fields = parse_bitcoin_coinbase_fields(&coinbase).unwrap();

        assert_eq!(fields.witness_commitment, None);
    }

    /// A node with no pool signature configured pushes an empty one, which
    /// is written as OP_0 and must still read back as an empty signature.
    #[test]
    fn test_parse_bitcoin_coinbase_fields_reads_empty_pool_signature() {
        let address = parse_address(
            "bcrt1qe2qaq0e8qlp425pxytrakala7725dynwhknufr",
            bitcoin::Network::Regtest,
        )
        .unwrap();
        let outputs = [OutputPair {
            address,
            amount: Amount::from_str("50 BTC").unwrap(),
        }];
        let commitment_hash = create_test_commitment().hash();
        let coinbase = build_bitcoin_coinbase_transaction(
            Version::TWO,
            &outputs,
            200,
            PushBytesBuf::from(&[0u8]),
            None,
            b"",
            Some(commitment_hash),
            1,
            None,
        )
        .unwrap();

        let fields = parse_bitcoin_coinbase_fields(&coinbase).unwrap();

        assert!(fields.pool_signature.is_empty());
        let rebuilt = build_bitcoin_coinbase_transaction(
            Version::TWO,
            &outputs,
            200,
            fields.aux_flags,
            None,
            &fields.pool_signature,
            Some(commitment_hash),
            fields.nsecs,
            Some(&fields.extranonce),
        )
        .unwrap();
        assert_eq!(rebuilt, coinbase);
    }

    #[test]
    fn test_parse_bitcoin_coinbase_fields_rejects_coinbase_without_inputs() {
        let coinbase = Transaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: vec![],
            output: vec![],
        };

        assert!(parse_bitcoin_coinbase_fields(&coinbase).is_err());
    }

    #[test]
    fn test_extract_commitment_hash_from_coinbase_without_commitment() {
        let address = parse_address(
            "bcrt1qe2qaq0e8qlp425pxytrakala7725dynwhknufr",
            bitcoin::Network::Regtest,
        )
        .unwrap();

        let coinbase = build_bitcoin_coinbase_transaction(
            Version(1),
            &[OutputPair {
                address: address.clone(),
                amount: Amount::from_str("50 BTC").unwrap(),
            }],
            100,
            PushBytesBuf::from(&[0u8]),
            None,
            b"P2Poolv2",
            None,
            get_timestamp_bytes(&SystemTimeProvider),
            None,
        )
        .unwrap();

        let result = extract_commitment_hash_from_coinbase(&coinbase);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .message
                .contains("is not a 32-byte commitment")
        );
    }

    #[test]
    fn test_extract_commitment_hash_from_coinbase_empty_outputs() {
        let coinbase = Transaction {
            version: Version(1),
            lock_time: LockTime::ZERO,
            input: vec![],
            output: vec![],
        };

        let result = extract_commitment_hash_from_coinbase(&coinbase);
        assert!(result.is_err());
        assert!(result.unwrap_err().message.contains("no outputs"));
    }

    /// The commitment is the last output and the BIP141 witness commitment is
    /// still the highest-index output matching the witness pattern, so bitcoin
    /// finds the same witness commitment it would without ours.
    #[test]
    fn test_coinbase_ends_with_commitment_after_witness_commitment() {
        let data = include_str!(
            "../../../../p2poolv2_tests/test_data/gbt/regtest/ckpool/four-txns/gbt.json"
        );
        let template: BlockTemplate = serde_json::from_str(data).expect("Invalid JSON");
        let witness_commitment = template
            .default_witness_commitment
            .as_deref()
            .and_then(|hex_str| WitnessCommitment::from_hex(hex_str).ok())
            .expect("four-txns template has a witness commitment");
        let address = parse_address(
            "bcrt1qe2qaq0e8qlp425pxytrakala7725dynwhknufr",
            bitcoin::Network::Regtest,
        )
        .unwrap();
        let commitment_hash = create_test_commitment().hash();

        let coinbase = build_bitcoin_coinbase_transaction(
            Version::TWO,
            &[OutputPair {
                address,
                amount: Amount::from_str("50 BTC").unwrap(),
            }],
            template.height as i64,
            PushBytesBuf::from(&[0u8]),
            Some(&witness_commitment),
            b"P2Poolv2",
            Some(commitment_hash),
            get_timestamp_bytes(&SystemTimeProvider),
            None,
        )
        .unwrap();

        // payout, witness commitment, padding, commitment
        assert_eq!(coinbase.output.len(), 4);
        assert_eq!(coinbase.output[3], commitment_output(&commitment_hash));
        assert_eq!(coinbase.output[2].value, Amount::ZERO);
        assert!(coinbase.output[2].script_pubkey.is_op_return());

        let witness_pattern = [0x6a, 0x24, 0xaa, 0x21, 0xa9, 0xed];
        let last_witness_match = coinbase.output.iter().rposition(|output| {
            output
                .script_pubkey
                .as_bytes()
                .starts_with(&witness_pattern)
        });
        assert_eq!(last_witness_match, Some(1));
        assert_eq!(
            coinbase.output[1].script_pubkey,
            witness_commitment.to_script_buf()
        );
        assert_eq!(
            extract_commitment_hash_from_coinbase(&coinbase).unwrap(),
            commitment_hash
        );
    }

    /// The padding fills only the shortfall to the next block boundary.
    #[test]
    fn test_padding_to_block_boundary() {
        assert_eq!(padding_to_block_boundary(0), 0);
        assert_eq!(padding_to_block_boundary(1), 63);
        assert_eq!(padding_to_block_boundary(63), 1);
        assert_eq!(padding_to_block_boundary(64), 0);
        assert_eq!(padding_to_block_boundary(65), 63);
    }

    /// With one payout the bytes before the commitment output are a whole
    /// number of SHA256 blocks, and the bytes after are exactly the
    /// commitment output and locktime.
    #[test]
    fn test_coinbase_prefix_is_block_aligned_with_one_payout() {
        let address = parse_address(
            "bcrt1qe2qaq0e8qlp425pxytrakala7725dynwhknufr",
            bitcoin::Network::Regtest,
        )
        .unwrap();
        let commitment_hash = create_test_commitment().hash();

        let coinbase = build_bitcoin_coinbase_transaction(
            Version::TWO,
            &[OutputPair {
                address,
                amount: Amount::from_str("50 BTC").unwrap(),
            }],
            100,
            PushBytesBuf::from(&[0u8]),
            None,
            b"P2Poolv2",
            Some(commitment_hash),
            get_timestamp_bytes(&SystemTimeProvider),
            None,
        )
        .unwrap();

        let serialized = serialize(&coinbase);
        let prefix_length = serialized.len() - COMMITMENT_TAIL_LENGTH;
        assert_eq!(prefix_length % SHA256_BLOCK_SIZE, 0);
        let mut expected_tail = serialize(&commitment_output(&commitment_hash));
        expected_tail.extend_from_slice(&serialize(&coinbase.lock_time));
        assert_eq!(&serialized[prefix_length..], expected_tail.as_slice());
    }

    /// Twenty payouts shift the prefix length; the padding still aligns it.
    #[test]
    fn test_coinbase_prefix_is_block_aligned_with_many_payouts() {
        let address = parse_address(
            "bcrt1qe2qaq0e8qlp425pxytrakala7725dynwhknufr",
            bitcoin::Network::Regtest,
        )
        .unwrap();
        let mut output_pairs = Vec::with_capacity(20);
        for _ in 0..20 {
            output_pairs.push(OutputPair {
                address: address.clone(),
                amount: Amount::from_str("2.5 BTC").unwrap(),
            });
        }

        let coinbase = build_bitcoin_coinbase_transaction(
            Version::TWO,
            &output_pairs,
            100,
            PushBytesBuf::from(&[0u8]),
            None,
            b"P2Poolv2",
            Some(create_test_commitment().hash()),
            get_timestamp_bytes(&SystemTimeProvider),
            None,
        )
        .unwrap();

        let prefix_length = serialize(&coinbase).len() - COMMITMENT_TAIL_LENGTH;
        assert_eq!(prefix_length % SHA256_BLOCK_SIZE, 0);
    }

    /// 300 payouts take the output count past 252, where its CompactSize
    /// encoding grows from one byte to three; the padding still aligns the
    /// prefix.
    #[test]
    fn test_coinbase_prefix_is_block_aligned_with_three_byte_output_count() {
        let address = parse_address(
            "bcrt1qe2qaq0e8qlp425pxytrakala7725dynwhknufr",
            bitcoin::Network::Regtest,
        )
        .unwrap();
        let mut output_pairs = Vec::with_capacity(300);
        for _ in 0..300 {
            output_pairs.push(OutputPair {
                address: address.clone(),
                amount: Amount::from_sat(1_000_000),
            });
        }

        let coinbase = build_bitcoin_coinbase_transaction(
            Version::TWO,
            &output_pairs,
            100,
            PushBytesBuf::from(&[0u8]),
            None,
            b"P2Poolv2",
            Some(create_test_commitment().hash()),
            get_timestamp_bytes(&SystemTimeProvider),
            None,
        )
        .unwrap();

        let prefix_length = serialize(&coinbase).len() - COMMITMENT_TAIL_LENGTH;
        assert_eq!(prefix_length % SHA256_BLOCK_SIZE, 0);
    }

    /// A P2PKH payout output on Bitcoin Cash.
    fn bch_payout(byte: u8, amount: u64) -> OutputPair {
        OutputPair {
            address: Address::p2pkh(PubkeyHash::from_byte_array([byte; 20]), Network::Regtest)
                .into(),
            amount: Amount::from_sat(amount),
        }
    }

    /// `count` P2PKH payees weighing their number: the canonical order is by
    /// number.
    fn bch_weights(count: u8) -> HashMap<PayoutAddress, u128> {
        (1..=count)
            .map(|byte| {
                (
                    PayoutAddress::from(Address::p2pkh(
                        PubkeyHash::from_byte_array([byte; 20]),
                        Network::Regtest,
                    )),
                    u128::from(byte),
                )
            })
            .collect()
    }

    /// The payouts of a token share with `count` payees, split at the token
    /// share's limit. Donation and fee are payees in the window's weights on
    /// Bitcoin Cash, so the share's own cuts add no output.
    fn token_share_payouts(count: u8) -> CoinbasePayouts {
        build_pplns_outputs(
            312_500_000,
            &PplnsWeights::without_levels(bch_weights(count)),
            &Some(bch_payout(0xd0, 0).address),
            Some(150),
            &Some(bch_payout(0xd1, 0).address),
            Some(100),
            PayoutSplit::for_chain(crate::config::Chain::BitcoinCash, true),
        )
        .unwrap()
    }

    /// The largest coinbase a token share builds, a declared 88-byte prefix,
    /// the 12-byte extranonce, a token commitment, 79 direct payouts and the
    /// tree output, stays within T.
    #[test]
    fn test_the_largest_token_share_coinbase_fits_its_limit() {
        let height = 900_000u64;
        let mut prefix = Builder::new()
            .push_int(height as i64)
            .into_script()
            .into_bytes();
        prefix.resize(88, 0x42);
        let declared = BchCoinbase {
            prefix,
            merge_mining: MergeMiningCommitment {
                root: [0x33; 32],
                height: 16,
                salt: 7,
            },
        };
        let payouts = token_share_payouts(200);

        let coinbase = build_declared_coinbase(
            &payouts,
            height,
            sha256::Hash::all_zeros(),
            &EXTRANONCE_SEPARATOR,
            &declared,
        )
        .unwrap();

        assert_eq!(coinbase.input[0].script_sig.len(), 100);
        assert_eq!(payouts.outputs.len(), 79);
        assert!(payouts.tree.is_some());
        assert!(coinbase.total_size() <= BCH_TOKEN_SHARE_COINBASE_LIMIT);
        assert!(
            check_bch_coinbase_limit(
                &coinbase,
                PayoutSplit::for_chain(crate::config::Chain::BitcoinCash, true)
            )
            .is_ok()
        );
    }

    /// The tree output follows the direct payouts, after output 0 and before
    /// the padding and the share commitment.
    #[test]
    fn test_the_tree_output_follows_the_direct_payouts() {
        let payouts = token_share_payouts(100);
        let tree_output = payouts.tree_output().unwrap();

        let coinbase = build_coinbase(
            Version::TWO,
            &payouts.outputs,
            900_000,
            PushBytesBuf::new(),
            None,
            b"P2Poolv2",
            Some(sha256::Hash::all_zeros()),
            0,
            None,
            Some(MergeMiningCommitment::empty()),
            Some(&tree_output),
        )
        .unwrap();

        let tree_index = 1 + payouts.outputs.len();
        assert_eq!(coinbase.output[tree_index], tree_output);
        assert_eq!(coinbase.output.len(), tree_index + 3);
    }

    /// Ninety direct payouts, more than a token share's split ever makes, are
    /// refused at the token share's limit and accepted at the no-token one.
    #[test]
    fn test_a_coinbase_past_the_token_limit_is_refused() {
        let outputs: Vec<OutputPair> = (1..=90u8)
            .map(|byte| bch_payout(byte, 25_000_000))
            .collect();
        let coinbase = build_coinbase(
            Version::TWO,
            &outputs,
            900_000,
            PushBytesBuf::new(),
            None,
            b"P2Poolv2",
            Some(sha256::Hash::all_zeros()),
            0,
            None,
            Some(MergeMiningCommitment::empty()),
            None,
        )
        .unwrap();

        assert!(coinbase.total_size() > BCH_TOKEN_SHARE_COINBASE_LIMIT);
        assert!(
            check_bch_coinbase_limit(
                &coinbase,
                PayoutSplit::for_chain(crate::config::Chain::BitcoinCash, true)
            )
            .is_err()
        );
        assert!(
            check_bch_coinbase_limit(
                &coinbase,
                PayoutSplit::for_chain(crate::config::Chain::BitcoinCash, false)
            )
            .is_ok()
        );
    }

    /// A token share's coinbase must have fewer than 253 outputs, so its
    /// output count is the one byte a token covenant expects. Real payouts
    /// reach the byte limit first; this coinbase of empty outputs does not.
    #[test]
    fn test_a_token_coinbase_of_253_outputs_is_refused() {
        let coinbase = Transaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: Vec::new(),
            output: vec![
                TxOut {
                    value: Amount::ZERO,
                    script_pubkey: bitcoin::ScriptBuf::new(),
                };
                253
            ],
        };

        assert!(coinbase.total_size() < BCH_TOKEN_SHARE_COINBASE_LIMIT);
        assert!(
            check_bch_coinbase_limit(
                &coinbase,
                PayoutSplit::for_chain(crate::config::Chain::BitcoinCash, true)
            )
            .is_err()
        );
    }

    #[test]
    fn test_bitcoin_coinbases_have_no_share_chain_size_limit() {
        let outputs: Vec<OutputPair> = (1..=90u8)
            .map(|byte| bch_payout(byte, 25_000_000))
            .collect();
        let coinbase = build_bitcoin_coinbase_transaction(
            Version::TWO,
            &outputs,
            900_000,
            PushBytesBuf::new(),
            None,
            b"P2Poolv2",
            Some(sha256::Hash::all_zeros()),
            0,
            None,
        )
        .unwrap();

        assert!(check_bch_coinbase_limit(&coinbase, PayoutSplit::EveryPayee).is_ok());
    }

    /// The worked layout of the porting specification
    /// (`docs/porting/spec/06-coinbase-and-commitments.md`, section 12): a
    /// pool-built Bitcoin Cash job at height 506 with no template flags, tag
    /// `P2Poolv2`, the exact empty merge-mining record and one P2PKH payee,
    /// ending with the commitment of the `bch_share_commitment` vector. It is
    /// built by `build_coinbase` with the arguments the job producer passes,
    /// and the validator's rebuild from the fields it reads back gives the
    /// same bytes. Every input and output is the
    /// `bch_worked_layout_coinbase` entry of
    /// `docs/porting/vectors/coinbase.json`.
    #[test]
    fn test_bch_worked_layout_coinbase_matches_the_porting_vector() {
        let vectors: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../docs/porting/vectors/coinbase.json"
        ))
        .expect("the coinbase porting vectors are JSON");
        let vector = &vectors["bch_worked_layout_coinbase"];
        let payee_pubkey_hash: [u8; 20] =
            hex::decode(vector["payees"][0]["pubkey_hash_hex"].as_str().unwrap())
                .unwrap()
                .try_into()
                .unwrap();
        let payee_key: PublicKey = PUBKEY_2G.parse().unwrap();
        let payee = PayoutAddress::from(Address::p2pkh(
            PubkeyHash::from_byte_array(payee_pubkey_hash),
            Network::Bitcoin,
        ));
        let aux_flags =
            PushBytesBuf::try_from(hex::decode(vector["aux_flags_hex"].as_str().unwrap()).unwrap())
                .unwrap();
        let extranonce1 = hex::decode(vector["extranonce1_hex"].as_str().unwrap()).unwrap();
        let extranonce2 = hex::decode(vector["extranonce2_hex"].as_str().unwrap()).unwrap();
        let mut extranonce = Vec::with_capacity(EXTRANONCE1_SIZE + EXTRANONCE2_SIZE);
        extranonce.extend_from_slice(&extranonce1);
        extranonce.extend_from_slice(&extranonce2);
        let commitment_hash = sha256::Hash::from_byte_array(
            hex::decode(
                vectors["bch_share_commitment"]["commitment_hash_hex"]
                    .as_str()
                    .unwrap(),
            )
            .unwrap()
            .try_into()
            .unwrap(),
        );
        let nanoseconds = vector["nanoseconds"].as_u64().unwrap();
        let tag = vector["coinbase_tag_text"].as_str().unwrap().as_bytes();
        let payouts = [OutputPair {
            address: payee,
            amount: Amount::from_sat(vector["payees"][0]["value"].as_u64().unwrap()),
        }];

        let coinbase = build_coinbase(
            Version(vector["version"].as_i64().unwrap() as i32),
            &payouts,
            vector["height"].as_i64().unwrap(),
            aux_flags.clone(),
            None,
            tag,
            Some(commitment_hash),
            nanoseconds,
            Some(&extranonce),
            Some(MergeMiningCommitment::empty()),
            None,
        )
        .unwrap();
        let fields = parse_bitcoin_coinbase_fields(&coinbase).unwrap();
        let rebuilt = build_coinbase(
            Version::TWO,
            &payouts,
            vector["height"].as_i64().unwrap(),
            fields.aux_flags,
            fields.witness_commitment.as_ref(),
            &fields.pool_signature,
            Some(commitment_hash),
            fields.nsecs,
            Some(&fields.extranonce),
            Some(MergeMiningCommitment::empty()),
            None,
        )
        .unwrap();
        let serialized = serialize(&coinbase);

        assert_eq!(payee_key.pubkey_hash().to_byte_array(), payee_pubkey_hash);
        assert_eq!(aux_flags, parse_flags(None).unwrap());
        assert_eq!(extranonce1.len(), EXTRANONCE1_SIZE);
        assert_eq!(extranonce2.len(), EXTRANONCE2_SIZE);
        assert_eq!(
            vector["nanoseconds_le_hex"],
            nanoseconds.to_le_bytes().to_lower_hex_string()
        );
        assert_eq!(rebuilt, coinbase);
        assert_eq!(coinbase.output.len(), 4);
        assert_eq!(
            vector["script_sig_hex"],
            coinbase.input[0]
                .script_sig
                .as_bytes()
                .to_lower_hex_string()
        );
        assert_eq!(
            vector["merge_mining_output_hex"],
            serialize(&coinbase.output[0]).to_lower_hex_string()
        );
        assert_eq!(
            vector["padding_length"],
            coinbase.output[2].script_pubkey.len() - 2
        );
        assert_eq!(
            vector["prefix_length"],
            serialized.len() - COMMITMENT_TAIL_LENGTH
        );
        assert_eq!(vector["coinbase_size"], serialized.len());
        assert_eq!(vector["coinbase_hex"], serialized.to_lower_hex_string());
        assert_eq!(
            vector["txid_hex"],
            coinbase
                .compute_txid()
                .to_byte_array()
                .to_lower_hex_string()
        );
        assert_eq!(vector["txid_display"], coinbase.compute_txid().to_string());
    }
}
