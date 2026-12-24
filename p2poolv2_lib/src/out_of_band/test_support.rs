// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Transactions and templates for the service's tests.

use crate::config::BitcoinCashNetwork;
use crate::out_of_band::bar::{BarSettings, Route};
use crate::out_of_band::envelope::{EnvelopeSettings, Note};
use crate::out_of_band::held::HeldPayload;
use crate::out_of_band::notes::NotesNetwork;
use crate::out_of_band::notes::book::NotesSettings;
use crate::out_of_band::offer::Offer;
use crate::out_of_band::payload::Payload;
use crate::out_of_band::service::{News, OutOfBandCmd, OutOfBandHandle};
use crate::shares::bch_trade::TradeKey;
use crate::stratum::work::block_template::{BlockTemplate, TemplateTransaction};
use crate::test_utils::TRADE_SELLER_SECRET_KEY;
use bitcoin::absolute::LockTime;
use bitcoin::consensus::encode::serialize_hex;
use bitcoin::hashes::Hash;
use bitcoin::script::{Builder, PushBytesBuf};
use bitcoin::transaction::Version;
use bitcoin::{
    Amount, BlockHash, CompactTarget, NetworkKind, OutPoint, PrivateKey, ScriptBuf, Sequence,
    Transaction, TxIn, TxOut, Txid, WPubkeyHash, Witness,
};
use std::collections::HashMap;
use std::time::Duration;
use tokio::sync::mpsc;

/// The notes of a node that signs with `key`, not running yet, with what
/// the service tells its news to and what the service is asked.
pub fn notes_network(key: Option<TradeKey>) -> (NotesNetwork, News, mpsc::Receiver<OutOfBandCmd>) {
    let (service, commands) = OutOfBandHandle::new();
    let settings = NotesSettings {
        genesis: BlockHash::from_byte_array([0x11; 32]),
        bar: BarSettings::default(),
        envelope: EnvelopeSettings::default(),
        max_payload_bytes: 2_000_000,
        offer: Offer::default(),
        network: BitcoinCashNetwork::Regtest,
    };
    let ceiling = CompactTarget::from_consensus(0x1d00_ffff);
    let (network, news) = NotesNetwork::new(service, settings, ceiling, key);
    (network, news, commands)
}

/// A coin of a confirmed transaction made up from `seed`.
pub fn coin(seed: u8, vout: u32) -> OutPoint {
    OutPoint::new(Txid::from_byte_array([seed; 32]), vout)
}

/// A P2PKH locking script.
pub fn p2pkh_script() -> ScriptBuf {
    ScriptBuf::new_p2pkh(&bitcoin::PubkeyHash::from_byte_array([7; 20]))
}

/// A locking script that is not P2PKH.
pub fn other_script() -> ScriptBuf {
    ScriptBuf::new_p2wpkh(&WPubkeyHash::from_byte_array([9; 20]))
}

/// A P2PKH unlocking script whose signature ends in `hash_type`.
pub fn p2pkh_unlock(hash_type: u8) -> ScriptBuf {
    let mut signature = vec![0x30; 64];
    signature.push(hash_type);
    Builder::new()
        .push_slice(PushBytesBuf::try_from(signature).unwrap())
        .push_slice([0x02; 33])
        .into_script()
}

/// A transaction spending `inputs` with `unlock`, paying `outputs`, with
/// `pad` bytes of data in a last, zero-value output.
pub fn tx_with(
    inputs: &[OutPoint],
    unlock: &ScriptBuf,
    outputs: &[u64],
    pad: usize,
) -> Transaction {
    let mut output: Vec<TxOut> = outputs
        .iter()
        .map(|&value| TxOut {
            value: Amount::from_sat(value),
            script_pubkey: p2pkh_script(),
        })
        .collect();
    if pad > 0 {
        output.push(TxOut {
            value: Amount::ZERO,
            script_pubkey: ScriptBuf::new_op_return(
                PushBytesBuf::try_from(vec![0xab; pad]).unwrap(),
            ),
        });
    }
    Transaction {
        version: Version::TWO,
        lock_time: LockTime::ZERO,
        input: inputs
            .iter()
            .map(|&previous_output| TxIn {
                previous_output,
                script_sig: unlock.clone(),
                sequence: Sequence::MAX,
                witness: Witness::new(),
            })
            .collect(),
        output,
    }
}

/// The key the tests' P2PKH coins are locked to.
pub fn signing_key() -> TradeKey {
    TradeKey::new(PrivateKey::from_slice(&TRADE_SELLER_SECRET_KEY, NetworkKind::Test).unwrap())
}

/// `transaction` with input `index` signed by [`signing_key`], with
/// `SIGHASH_ALL | SIGHASH_FORKID`, for a P2PKH coin worth `value`.
pub fn signed(mut transaction: Transaction, index: usize, value: u64) -> Transaction {
    let key = signing_key();
    let script = key.p2pkh_script();
    let signature = key
        .sign_input(
            &transaction,
            index,
            script.as_bytes(),
            Amount::from_sat(value),
        )
        .unwrap();
    transaction.input[index].script_sig = Builder::new()
        .push_slice(PushBytesBuf::try_from(signature).unwrap())
        .push_slice(PushBytesBuf::try_from(key.public_key().to_vec()).unwrap())
        .into_script();
    transaction
}

/// A transaction spending `inputs` with a SIGHASH_ALL|FORKID P2PKH unlock.
pub fn tx(inputs: &[OutPoint], outputs: &[u64]) -> Transaction {
    tx_with(inputs, &p2pkh_unlock(0x41), outputs, 0)
}

/// A transaction of `size` bytes spending a coin of `seed`.
pub fn tx_of_size(seed: u8, size: usize) -> Transaction {
    let padded = |pad: usize| tx_with(&[coin(seed, 0)], &p2pkh_unlock(0x41), &[1_000], pad);
    let beside_pad = padded(size).total_size() - size;
    let transaction = padded(size - beside_pad);
    assert_eq!(transaction.total_size(), size);
    transaction
}

/// A commit spending `input`, burning `burned` in its output 0, which
/// carries `note`, with change after it.
pub fn commit_tx(input: OutPoint, note: Note, burned: u64) -> Transaction {
    let mut commit = tx(&[input], &[1_000]);
    commit.output.insert(
        0,
        TxOut {
            value: Amount::from_sat(burned),
            script_pubkey: note.script(),
        },
    );
    commit
}

/// A held payload of `transactions`, the last of which pays the whole `fee`,
/// first seen at `seen`.
pub fn held(transactions: Vec<Transaction>, fee: u64, route: Route, seen: u64) -> HeldPayload {
    let mut fees = vec![0; transactions.len()];
    if let Some(last) = fees.last_mut() {
        *last = fee;
    }
    HeldPayload {
        payload: Payload::from_transactions(transactions).unwrap(),
        fee,
        fees,
        route,
        check_time: Duration::from_millis(1),
        seen,
        taken_at: 201,
        sig_checks_over: 0,
    }
}

/// A template entry for `transaction`, in the node's form.
pub fn template_transaction(transaction: &Transaction, fee: u64) -> TemplateTransaction {
    let txid = transaction.compute_txid().to_string();
    TemplateTransaction {
        data: serialize_hex(transaction),
        txid: txid.clone(),
        hash: txid,
        depends: Vec::new(),
        fee,
        sigops: 1,
        weight: 0,
    }
}

/// A regtest-like template on a made-up parent holding `transactions` in
/// canonical order.
pub fn template(transactions: &[(Transaction, u64)]) -> BlockTemplate {
    let mut entries: Vec<TemplateTransaction> = transactions
        .iter()
        .map(|(transaction, fee)| template_transaction(transaction, *fee))
        .collect();
    entries.sort_by_cached_key(|entry| {
        crate::out_of_band::proposal::ctor_key(&entry.txid.parse().unwrap())
    });
    let fees: u64 = transactions.iter().map(|(_, fee)| fee).sum();
    BlockTemplate {
        version: 0x2000_0000,
        rules: Vec::new(),
        vbavailable: HashMap::new(),
        vbrequired: 0,
        previousblockhash: "000000000000000000000000000000000000000000000000000000000000abcd"
            .to_string(),
        transactions: entries,
        coinbaseaux: HashMap::new(),
        coinbasevalue: 312_500_000 + fees,
        longpollid: String::new(),
        target: "7fffff0000000000000000000000000000000000000000000000000000000000".to_string(),
        mintime: 1_700_000_000,
        mutable: Vec::new(),
        noncerange: "00000000ffffffff".to_string(),
        sigoplimit: 226_950,
        sizelimit: 32_000_000,
        weightlimit: 0,
        curtime: 1_700_000_100,
        bits: "207fffff".to_string(),
        height: 200,
        default_witness_commitment: None,
        provided: None,
        light: None,
        min_difficulty_mark: None,
    }
}

/// [`template`] in a block as small as chipnet's since it mines one a
/// minute: 200,000 bytes and 1,418 SigChecks, fewer than one transaction
/// may run.
pub fn small_template(transactions: &[(Transaction, u64)]) -> BlockTemplate {
    BlockTemplate {
        sizelimit: 200_000,
        sigoplimit: 1_418,
        ..template(transactions)
    }
}
