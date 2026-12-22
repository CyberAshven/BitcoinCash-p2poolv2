// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Sign the note that announces an out-of-band transaction to the pool,
//! offline (`docs/out-of-band/`).
//!
//! A note names a transaction that default relay refuses, the fee it pays
//! and the last height it may be mined at, signed with a share key that
//! found shares in the last week. A node with that key signs its own notes;
//! this command is for an owner who keeps the key off the node. The note
//! and the transaction then go to a node's `POST /out_of_band`.
//!
//! The key is read from a file or a hidden prompt, never from the command
//! line, and is never generated here.

use super::bch_trade::read_key;
use clap::Subcommand;
use p2poolv2_lib::address::bch_share::BchShareAddress;
use p2poolv2_lib::config::BitcoinCashNetwork;
use p2poolv2_lib::out_of_band::note::{Claim, Purpose};
use p2poolv2_lib::out_of_band::payload::Payload;
use p2poolv2_lib::shares::bch_genesis;
use p2poolv2_lib::shares::bch_trade::TradeKey;
use serde_json::{Value, json};
use std::error::Error;
use std::path::PathBuf;

/// The `out-of-band` subcommands.
#[derive(Subcommand, Debug)]
pub enum OutOfBandCommand {
    /// Print a signed note for a transaction, or for a package of them
    ///
    /// Hand it with the transactions to a node's `POST /out_of_band`, as
    /// `"note"`. It counts once the key owns shares of the last week.
    SignNote {
        /// Bitcoin Cash network: mainnet, chipnet, scalenet or regtest
        #[arg(short, long, value_parser = super::bch_share_address::parse_network)]
        network: BitcoinCashNetwork,
        /// Fee the transactions pay in all, in satoshis. If they pay less,
        /// the pool ignores the key's notes for a week
        #[arg(long)]
        fee: u64,
        /// Last height the transactions may be mined at, at most 1,000
        /// blocks ahead
        #[arg(long)]
        expiry: u32,
        /// File holding the share key in WIF. Prompts when omitted.
        #[arg(long)]
        wif_file: Option<PathBuf>,
        /// Signed transactions, in hex, parent first. Omit to read them from
        /// stdin, one a line: a large one does not fit a command line
        transactions: Vec<String>,
    },
}

/// Run an `out-of-band` subcommand and print its JSON.
pub fn execute(command: &OutOfBandCommand) -> Result<(), Box<dyn Error>> {
    match command {
        OutOfBandCommand::SignNote {
            network,
            fee,
            expiry,
            wif_file,
            transactions,
        } => {
            // The transactions first, so that a typo costs no key prompt.
            let payload = if transactions.is_empty() {
                read_payload(std::io::read_to_string(std::io::stdin())?.lines())?
            } else {
                read_payload(transactions.iter().map(String::as_str))?
            };
            let key = read_key(wif_file.as_deref(), *network)?;
            let note = sign_note(&payload, *fee, *expiry, &key, *network)?;
            println!("{}", serde_json::to_string_pretty(&note)?);
            Ok(())
        }
    }
}

/// The payload of these transactions, in hex, parent first. Empty lines are
/// left out.
fn read_payload<'a>(lines: impl Iterator<Item = &'a str>) -> Result<Payload, Box<dyn Error>> {
    let raw = lines
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(hex::decode)
        .collect::<Result<Vec<Vec<u8>>, _>>()
        .map_err(|error| format!("a transaction is not hex: {error}"))?;
    Ok(Payload::from_raw(&raw)?)
}

fn sign_note(
    payload: &Payload,
    fee: u64,
    expiry: u32,
    key: &TradeKey,
    network: BitcoinCashNetwork,
) -> Result<Value, Box<dyn Error>> {
    let share_network = network.share_network();
    let genesis = bch_genesis::build(share_network)
        .map_err(|error| error.to_string())?
        .block_hash();
    let claim = Claim {
        id: payload.id(),
        fee,
        size: u32::try_from(payload.size())?,
        expiry,
    };
    let note = claim.sign(Purpose::Note, key, genesis)?;
    Ok(json!({
        "id": claim.id.to_string(),
        "size": claim.size,
        "fee": claim.fee,
        "expiry": claim.expiry,
        "share_address": BchShareAddress::new(share_network, key.pubkey_hash()).encode(),
        "note": note.to_hex(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitcoin::consensus::encode::serialize_hex;
    use bitcoin::hashes::Hash;
    use bitcoin::{
        Amount, NetworkKind, OutPoint, PrivateKey, ScriptBuf, Sequence, Transaction, TxIn, TxOut,
        Txid, Witness, absolute, transaction,
    };
    use p2poolv2_lib::out_of_band::note::SignedClaim;

    fn key() -> TradeKey {
        TradeKey::new(PrivateKey::from_slice(&[0x5e; 32], NetworkKind::Test).unwrap())
    }

    fn transaction(spends: OutPoint) -> Transaction {
        Transaction {
            version: transaction::Version::TWO,
            lock_time: absolute::LockTime::ZERO,
            input: vec![TxIn {
                previous_output: spends,
                script_sig: ScriptBuf::new(),
                sequence: Sequence::MAX,
                witness: Witness::new(),
            }],
            output: vec![TxOut {
                value: Amount::from_sat(1_000),
                script_pubkey: key().p2pkh_script(),
            }],
        }
    }

    /// The printed note is for the transactions given, and holds on the
    /// share chain of its network alone.
    #[test]
    fn a_note_names_the_transactions_and_its_network() {
        let parent = transaction(OutPoint::new(Txid::from_byte_array([7; 32]), 0));
        let child = transaction(OutPoint::new(parent.compute_txid(), 0));
        let stdin = format!("{}\n{}\n\n", serialize_hex(&parent), serialize_hex(&child));
        let payload = read_payload(stdin.lines()).unwrap();
        assert_eq!(payload.transactions(), [parent, child]);

        let printed = sign_note(
            &payload,
            5_000,
            332_600,
            &key(),
            BitcoinCashNetwork::Chipnet,
        )
        .unwrap();
        let note = SignedClaim::from_hex(printed["note"].as_str().unwrap()).unwrap();
        assert_eq!(
            note.claim,
            Claim {
                id: payload.id(),
                fee: 5_000,
                size: payload.size() as u32,
                expiry: 332_600,
            }
        );
        assert_eq!(printed["id"], payload.id().to_string());
        assert!(
            printed["share_address"]
                .as_str()
                .unwrap()
                .starts_with("tp2pool:q")
        );
        let genesis = |network: BitcoinCashNetwork| {
            bch_genesis::build(network.share_network())
                .unwrap()
                .block_hash()
        };
        assert!(note.is_signed(genesis(BitcoinCashNetwork::Chipnet)));
        assert!(!note.is_signed(genesis(BitcoinCashNetwork::Mainnet)));
    }

    #[test]
    fn what_is_no_transaction_is_refused() {
        assert!(read_payload(["zz"].into_iter()).is_err());
        assert!(read_payload(["00"].into_iter()).is_err());
        assert!(read_payload(std::iter::empty()).is_err());
    }
}
