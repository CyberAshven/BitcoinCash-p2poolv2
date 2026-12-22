// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Transaction and block builders for the out-of-band regtest lab.
//!
//! All signing keys are generated freshly per run from OS entropy; there are
//! no hardcoded private keys in this module.

use bitcoin::absolute::LockTime;
use bitcoin::block::{Header, Version as BlockVersion};
use bitcoin::blockdata::opcodes::all::{OP_DROP, OP_RETURN};
use bitcoin::blockdata::opcodes::{OP_FALSE, OP_TRUE};
use bitcoin::consensus::Encodable;
use bitcoin::consensus::encode::VarInt;
use bitcoin::hashes::{Hash, sha256d};
use bitcoin::script::{Builder, PushBytes, PushBytesBuf};
use bitcoin::secp256k1::{SecretKey, rand as secp_rand};
use bitcoin::transaction::Version;
use bitcoin::{
    Address, Amount, Block, BlockHash, CompactTarget, Network, NetworkKind, OutPoint, PrivateKey,
    PubkeyHash, ScriptBuf, Sequence, Transaction, TxIn, TxMerkleNode, TxOut, Witness,
};
use p2poolv2_lib::out_of_band::proposal::canonical_order;
use p2poolv2_lib::out_of_band::rules::SIGHASH_UTXOS;
use p2poolv2_lib::shares::bch_asert::BCH_BLOCK_SPACING;
use p2poolv2_lib::shares::bch_schnorr;
use p2poolv2_lib::shares::bch_trade::TradeKey;
use p2poolv2_lib::stratum::work::block_template::BlockTemplate;
use serde_json::Value;
use std::str::FromStr;

const BCHN_TEMPLATE: &str =
    include_str!("../../../bitcoindrpc/test_data/bchn-regtest-template.json");

/// Size of the oversized `OP_RETURN` data output that default relay refuses.
pub const DATA_BYTES: usize = 1_000;

/// Number of P2SH outputs used to exceed the 100 kB standard relay size cap.
pub const OVERSIZED_OUTPUTS: usize = 3_200;

/// Value per output in [`oversized_tx`], safely above the 540-sat P2SH dust floor.
pub const OVERSIZED_OUTPUT_VALUE: u64 = 1_000;

/// `SIGHASH_ALL | SIGHASH_FORKID | SIGHASH_UTXOS`.
pub const SIGHASH_ALL_FORKID_UTXOS: u8 = 0x41 | SIGHASH_UTXOS;

/// Fresh throwaway P2PKH signing key generated at runtime.
pub struct LabKey {
    secret_bytes: [u8; 32],
    trade_key: TradeKey,
}

impl LabKey {
    /// Generate a new random secp256k1 key for one lab run.
    pub fn generate() -> Self {
        let secret = SecretKey::new(&mut secp_rand::thread_rng());
        let secret_bytes = secret.secret_bytes();
        let private_key = PrivateKey::from_slice(&secret_bytes, NetworkKind::Test)
            .expect("random secp256k1 key is valid");
        Self {
            secret_bytes,
            trade_key: TradeKey::new(private_key),
        }
    }

    /// The P2PKH locking script controlled by this key.
    pub fn p2pkh_script(&self) -> ScriptBuf {
        self.trade_key.p2pkh_script()
    }

    /// Sign input 0 of a single-input P2PKH transaction with standard
    /// `SIGHASH_ALL | SIGHASH_FORKID` (`0x41`).
    pub fn sign_p2pkh(&self, mut transaction: Transaction, value: u64) -> Transaction {
        let script = self.p2pkh_script();
        let signature = self
            .trade_key
            .sign_input(&transaction, 0, script.as_bytes(), Amount::from_sat(value))
            .expect("signing test input succeeds");
        transaction.input[0].script_sig = Builder::new()
            .push_slice(PushBytesBuf::try_from(signature).expect("signature fits push"))
            .push_slice(
                PushBytesBuf::try_from(self.trade_key.public_key().to_vec())
                    .expect("pubkey fits push"),
            )
            .into_script();
        transaction
    }

    /// Sign input 0 of a single-input P2PKH transaction with
    /// `SIGHASH_ALL | SIGHASH_FORKID | SIGHASH_UTXOS` (`0x61`).
    pub fn sign_p2pkh_sighash_utxos(
        &self,
        mut transaction: Transaction,
        value: u64,
    ) -> Transaction {
        let script_code = self.p2pkh_script();
        let spent_utxo = TxOut {
            value: Amount::from_sat(value),
            script_pubkey: script_code.clone(),
        };
        let mut prevouts_bytes = Vec::with_capacity(36);
        encode_into(&transaction.input[0].previous_output, &mut prevouts_bytes);
        let hash_prevouts = sha256d::Hash::hash(&prevouts_bytes);

        let mut utxos_bytes = Vec::with_capacity(40);
        encode_into(&spent_utxo, &mut utxos_bytes);
        let hash_utxos = sha256d::Hash::hash(&utxos_bytes);

        let mut sequence_bytes = Vec::with_capacity(4);
        sequence_bytes.extend_from_slice(
            &transaction.input[0]
                .sequence
                .to_consensus_u32()
                .to_le_bytes(),
        );
        let hash_sequences = sha256d::Hash::hash(&sequence_bytes);

        let mut outputs_bytes = Vec::with_capacity(transaction.output.len() * 34);
        for output in &transaction.output {
            encode_into(output, &mut outputs_bytes);
        }
        let hash_outputs = sha256d::Hash::hash(&outputs_bytes);

        let mut preimage = Vec::with_capacity(200);
        preimage.extend_from_slice(&transaction.version.0.to_le_bytes());
        preimage.extend_from_slice(hash_prevouts.as_byte_array());
        preimage.extend_from_slice(hash_utxos.as_byte_array());
        preimage.extend_from_slice(hash_sequences.as_byte_array());
        encode_into(&transaction.input[0].previous_output, &mut preimage);
        encode_into(&VarInt::from(script_code.len()), &mut preimage);
        preimage.extend_from_slice(script_code.as_bytes());
        preimage.extend_from_slice(&value.to_le_bytes());
        preimage.extend_from_slice(
            &transaction.input[0]
                .sequence
                .to_consensus_u32()
                .to_le_bytes(),
        );
        preimage.extend_from_slice(hash_outputs.as_byte_array());
        preimage.extend_from_slice(&transaction.lock_time.to_consensus_u32().to_le_bytes());
        preimage.extend_from_slice(&u32::from(SIGHASH_ALL_FORKID_UTXOS).to_le_bytes());
        let digest = sha256d::Hash::hash(&preimage).to_byte_array();

        let raw_sig = bch_schnorr::sign(&self.secret_bytes, &digest).expect("signing succeeds");
        let mut sig_with_type = Vec::with_capacity(65);
        sig_with_type.extend_from_slice(&raw_sig);
        sig_with_type.push(SIGHASH_ALL_FORKID_UTXOS);
        transaction.input[0].script_sig = Builder::new()
            .push_slice(PushBytesBuf::try_from(sig_with_type).expect("signature fits push"))
            .push_slice(
                PushBytesBuf::try_from(self.trade_key.public_key().to_vec())
                    .expect("pubkey fits push"),
            )
            .into_script();
        transaction
    }
}

/// Minimal redeem script anyone can satisfy: `OP_1 OP_1 OP_DROP`.
pub fn redeem_script() -> ScriptBuf {
    Builder::new()
        .push_opcode(OP_TRUE)
        .push_opcode(OP_TRUE)
        .push_opcode(OP_DROP)
        .into_script()
}

/// P2SH20 locking script for [`redeem_script`].
pub fn anyone_can_spend_script() -> ScriptBuf {
    ScriptBuf::new_p2sh(&redeem_script().script_hash())
}

/// Unlocking script for [`anyone_can_spend_script`].
pub fn unlock_anyone_can_spend() -> ScriptBuf {
    let redeem = PushBytesBuf::try_from(redeem_script().into_bytes()).expect("redeem fits push");
    Builder::new().push_slice(redeem).into_script()
}

/// Intentionally failing unlocking script (`OP_FALSE`).
pub fn bad_unlock() -> ScriptBuf {
    Builder::new().push_opcode(OP_FALSE).into_script()
}

/// Unspent sink script used for coinbase rewards on filler blocks.
pub fn burn_script() -> ScriptBuf {
    Address::p2pkh(PubkeyHash::from_byte_array([0xee; 20]), Network::Regtest).script_pubkey()
}

/// A 1,000-byte `OP_RETURN` data output refused by default relay policy.
pub fn data_output() -> TxOut {
    let data = PushBytesBuf::try_from(vec![0x6f; DATA_BYTES]).expect("data fits push");
    TxOut {
        value: Amount::ZERO,
        script_pubkey: Builder::new()
            .push_opcode(OP_RETURN)
            .push_slice(data)
            .into_script(),
    }
}

/// Build a single-input spend of `coin` with `outputs`.
pub fn spend(coin: OutPoint, outputs: Vec<TxOut>) -> Transaction {
    Transaction {
        version: Version::TWO,
        lock_time: LockTime::ZERO,
        input: vec![TxIn {
            previous_output: coin,
            script_sig: unlock_anyone_can_spend(),
            sequence: Sequence::MAX,
            witness: Witness::new(),
        }],
        output: outputs,
    }
}

/// Build a spend of `coin` carrying a 1,000-byte `OP_RETURN` output.
pub fn refused_data_tx(coin: OutPoint, value: u64, fee: u64) -> Transaction {
    spend(
        coin,
        vec![
            data_output(),
            TxOut {
                value: Amount::from_sat(value - fee),
                script_pubkey: anyone_can_spend_script(),
            },
        ],
    )
}

/// Build a spend of `coin` carrying a 1-satoshi dust output.
pub fn dust_tx(coin: OutPoint, value: u64, fee: u64) -> Transaction {
    spend(
        coin,
        vec![
            TxOut {
                value: Amount::from_sat(1),
                script_pubkey: anyone_can_spend_script(),
            },
            TxOut {
                value: Amount::from_sat(value - fee - 1),
                script_pubkey: anyone_can_spend_script(),
            },
        ],
    )
}

/// Build a consensus-valid transaction larger than 100 kB using P2SH outputs.
pub fn oversized_tx(coin: OutPoint, value: u64, fee: u64) -> Transaction {
    let small_total = OVERSIZED_OUTPUTS as u64 * OVERSIZED_OUTPUT_VALUE;
    let script = anyone_can_spend_script();
    let mut outputs = Vec::with_capacity(OVERSIZED_OUTPUTS + 1);
    for _ in 0..OVERSIZED_OUTPUTS {
        outputs.push(TxOut {
            value: Amount::from_sat(OVERSIZED_OUTPUT_VALUE),
            script_pubkey: script.clone(),
        });
    }
    outputs.push(TxOut {
        value: Amount::from_sat(value - small_total - fee),
        script_pubkey: script,
    });
    spend(coin, outputs)
}

/// Regtest's halving interval, in block ticks: 150 ten-minute blocks.
const HALVING_TICKS: i64 = 150 * BCH_BLOCK_SPACING;

/// The subsidy of a regtest block at `ticks` whose interval is `interval`
/// ticks: 50 BCH for each ten minutes, halved every [`HALVING_TICKS`].
fn regtest_subsidy(ticks: i64, interval: i64) -> u64 {
    let ten_minutes = (50 * 100_000_000i64) >> (ticks / HALVING_TICKS);
    u64::try_from(ten_minutes * interval / BCH_BLOCK_SPACING).expect("subsidy is not negative")
}

/// Next regtest block parameters derived from the current tip header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NextBlock {
    pub height: u64,
    pub previous: BlockHash,
    pub time: u32,
    pub bits: CompactTarget,
    pub coinbase_value: u64,
    /// The block's own ticks: 600 for each ten-minute block up to it, 60
    /// for each one-minute block.
    pub ticks: i64,
    /// The ticks this block adds: its target time in seconds.
    pub interval: i64,
}

impl NextBlock {
    /// The parameters of a block on top of `parent`, built on `self`.
    pub fn following(&self, parent: BlockHash) -> Self {
        let ticks = self.ticks + self.interval;
        Self {
            height: self.height + 1,
            previous: parent,
            time: self.time + 1,
            bits: self.bits,
            coinbase_value: regtest_subsidy(ticks, self.interval),
            ticks,
            interval: self.interval,
        }
    }
}

/// Parse `getbestblockhash` and verbose `getblockheader` answers into [`NextBlock`],
/// clamping the block timestamp to at least `min_time` so regtest nodes exit IBD.
/// A node with one-minute blocks gives the tip's `ticks` and the next block's
/// `next_target_time`; without them every block takes ten minutes.
pub fn next_block_from_header(tip: &Value, header: &Value, min_time: u32) -> NextBlock {
    let tip_height = header["height"].as_u64().expect("header height");
    let previous = BlockHash::from_str(tip.as_str().expect("tip hash")).expect("valid tip hash");
    let time = (header["time"].as_u64().expect("header time") as u32 + 1).max(min_time);
    let bits = CompactTarget::from_unprefixed_hex(header["bits"].as_str().expect("header bits"))
        .expect("valid bits");
    let interval = header["next_target_time"]
        .as_i64()
        .unwrap_or(BCH_BLOCK_SPACING);
    let tip_ticks = header["ticks"]
        .as_i64()
        .unwrap_or(tip_height as i64 * BCH_BLOCK_SPACING);
    let ticks = tip_ticks + interval;
    NextBlock {
        height: tip_height + 1,
        previous,
        time,
        bits,
        coinbase_value: regtest_subsidy(ticks, interval),
        ticks,
        interval,
    }
}

/// Build a regtest template matching `next` with an empty transaction list.
pub fn template_on(next: &NextBlock) -> BlockTemplate {
    let mut template: BlockTemplate =
        serde_json::from_str(BCHN_TEMPLATE).expect("embedded BCHN template parses");
    template.previousblockhash = next.previous.to_string();
    template.height = u32::try_from(next.height).expect("height fits u32");
    template.curtime = next.time;
    template.mintime = next.time;
    template.bits = format!("{:08x}", next.bits.to_consensus());
    template.coinbasevalue = next.coinbase_value;
    template.transactions.clear();
    template
}

/// Build a coinbase transaction at `height` carrying `outputs` and `tag`.
pub fn coinbase_tx(height: u64, outputs: Vec<TxOut>, tag: &str) -> Transaction {
    let push = <&PushBytes>::try_from(tag.as_bytes()).expect("coinbase tag fits push");
    Transaction {
        version: Version::TWO,
        lock_time: LockTime::ZERO,
        input: vec![TxIn {
            previous_output: OutPoint::null(),
            script_sig: Builder::new()
                .push_int(height as i64)
                .push_slice(push)
                .into_script(),
            sequence: Sequence::MAX,
            witness: Witness::new(),
        }],
        output: outputs,
    }
}

/// Assemble and solve PoW for a regtest block extending `next`, its
/// `transactions` put in canonical order.
pub fn build_block(
    next: &NextBlock,
    coinbase: Transaction,
    mut transactions: Vec<Transaction>,
) -> Block {
    canonical_order(&mut transactions);
    let mut txdata = Vec::with_capacity(transactions.len() + 1);
    txdata.push(coinbase);
    txdata.extend(transactions);
    let mut block = Block {
        header: Header {
            version: BlockVersion::from_consensus(0x2000_0000),
            prev_blockhash: next.previous,
            merkle_root: TxMerkleNode::all_zeros(),
            time: next.time,
            bits: next.bits,
            nonce: 0,
        },
        txdata,
    };
    block.header.merkle_root = block
        .compute_merkle_root()
        .expect("block has at least coinbase");
    while block.header.validate_pow(block.header.target()).is_err() {
        block.header.nonce += 1;
    }
    block
}

fn encode_into<T: Encodable>(value: &T, bytes: &mut Vec<u8>) {
    value
        .consensus_encode(bytes)
        .expect("encoding into Vec cannot fail");
}
