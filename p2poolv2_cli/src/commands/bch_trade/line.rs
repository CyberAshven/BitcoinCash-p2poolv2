// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Share transactions signed in a wallet that keeps its key.
//!
//! Each command runs twice with the same options. The first time it prints
//! the line of text to sign and the wallet address to sign it with. With the
//! wallet's signature in `--signature` it prints the transaction, after the
//! check a share of version 4 makes ([`bch_message_spend`]).
//!
//! The command asks no node, so it writes the heights of the shares into the
//! line as `--coin` names them. A node refuses the signature of a line with
//! another height than the one it has stored.
//!
//! [`bch_message_spend`]: p2poolv2_lib::shares::bch_message_spend

use super::{
    ChainArgs, TradeChain, address_text, parse_coin, parse_contract, pubkey_hash, read_secret,
    refund_valid_from_height,
};
use crate::commands::bch_share_address::parse_network;
use bitcoin::consensus::encode::serialize_hex;
use bitcoin::hashes::Hash;
use bitcoin::{Amount, BlockHash, PubkeyHash, ScriptBuf, TxOut};
use clap::{Args, Subcommand};
use p2poolv2_lib::config::BitcoinCashNetwork;
use p2poolv2_lib::out_of_band::voucher::{key_hash_of, signature_from_base64};
use p2poolv2_lib::shares::bch_genesis;
use p2poolv2_lib::shares::bch_message_spend::{
    LineChain, LineSource, MessageAction, ShareCoin, UnsignedMessageSpend, verify_transaction,
};
use serde_json::{Value, json};
use std::error::Error;
use std::path::PathBuf;

/// What every line needs.
#[derive(Args, Debug)]
pub struct LineArgs {
    /// Bitcoin Cash network: mainnet, chipnet or regtest
    #[arg(short, long, value_parser = parse_network)]
    network: BitcoinCashNetwork,
    /// Shares to move, as txid:vout:units:height. Repeat for more. Each stays
    /// an output of its own, which its payout right goes to. The height names
    /// the share in the line: a node gives it as `coinbase_root_height` in
    /// /share_utxos
    #[arg(long = "coin", required = true)]
    coins: Vec<String>,
    /// Share units to burn. None are needed unless a node's pool is full: it
    /// ranks transactions by units burned per byte
    #[arg(long, default_value_t = 0)]
    fee: u64,
    /// The wallet's signature of the line, base64. Without it the command
    /// prints the line
    #[arg(long)]
    signature: Option<String>,
    /// Hash of the genesis share, on a share chain that is not the network's
    /// own
    #[arg(long)]
    genesis: Option<BlockHash>,
}

/// The `bch-trade line` subcommands.
#[derive(Subcommand, Debug)]
pub enum LineCommand {
    /// Give shares to another share address
    Give {
        #[command(flatten)]
        line: LineArgs,
        /// Share address that owns the shares
        #[arg(long)]
        from: String,
        /// Share address that gets them
        #[arg(long)]
        to: String,
    },
    /// Lock shares into a contract that gives them back to their owner
    Lock {
        #[command(flatten)]
        line: LineArgs,
        /// Redeem script of the contract, hex
        #[arg(long)]
        redeem_script: String,
    },
    /// Claim the shares locked in a contract with the secret
    Claim {
        #[command(flatten)]
        line: LineArgs,
        /// Redeem script of the contract, hex
        #[arg(long)]
        redeem_script: String,
        /// File holding the secret as 64 hex characters. Prompts when omitted.
        #[arg(long)]
        secret_file: Option<PathBuf>,
    },
    /// Take shares back out of a contract, above its refund height
    TakeBack {
        #[command(flatten)]
        line: LineArgs,
        /// Redeem script of the contract, hex
        #[arg(long)]
        redeem_script: String,
    },
}

/// Run a `bch-trade line` subcommand: the line to sign, or the transaction.
pub(super) fn execute(command: &LineCommand) -> Result<Value, Box<dyn Error>> {
    match command {
        LineCommand::Give { line, from, to } => {
            let owner = line.share_key(from)?;
            let to = line.share_key(to)?;
            line.carry_out(MessageAction::Give { to }, owner, p2pkh_script(owner))
        }
        LineCommand::Lock {
            line,
            redeem_script,
        } => {
            let contract = parse_contract(redeem_script)?;
            let owner = contract.refund_pubkey_hash;
            line.carry_out(MessageAction::Lock(contract), owner, p2pkh_script(owner))
        }
        LineCommand::Claim {
            line,
            redeem_script,
            secret_file,
        } => {
            let contract = parse_contract(redeem_script)?;
            let secret = read_secret(secret_file.as_deref())?;
            line.carry_out(
                MessageAction::Claim { contract, secret },
                contract.claim_pubkey_hash,
                contract.locking_script(),
            )
        }
        LineCommand::TakeBack {
            line,
            redeem_script,
        } => {
            let contract = parse_contract(redeem_script)?;
            let mut printed = line.carry_out(
                MessageAction::TakeBack(contract),
                contract.refund_pubkey_hash,
                contract.locking_script(),
            )?;
            let chain = line.on(TradeChain::Share);
            printed["valid_from_height"] =
                json!(refund_valid_from_height(chain, contract.refund_height));
            Ok(printed)
        }
    }
}

impl LineArgs {
    /// Do `action` with the shares, which lie on `spent_script` and which the
    /// key with the hash `signer` moves.
    fn carry_out(
        &self,
        action: MessageAction,
        signer: [u8; 20],
        spent_script: ScriptBuf,
    ) -> Result<Value, Box<dyn Error>> {
        let chain = self.line_chain()?;
        let shares = self
            .coins
            .iter()
            .map(|share| parse_share(share))
            .collect::<Result<Vec<_>, _>>()?;
        let unsigned = UnsignedMessageSpend::new(action, &shares, Amount::from_sat(self.fee))
            .map_err(|error| error.to_string())?;
        let line = unsigned.line(&chain);
        let Some(signature) = &self.signature else {
            return Ok(json!({
                "line": line,
                "sign_with": address_text(self.on(TradeChain::Bch), &signer),
            }));
        };
        let signature = signature_from_base64(signature)?;
        if !signature.compressed && key_hash_of(&signature, &line) == Some(signer) {
            return Err(
                "the key of this address is in long form, and only a key in short form can sign \
                 a line"
                    .into(),
            );
        }
        let transaction = unsigned.signed(&signature);
        let spent_outputs: Vec<(usize, TxOut)> = shares
            .iter()
            .map(|share| TxOut {
                value: share.coin.value,
                script_pubkey: spent_script.clone(),
            })
            .enumerate()
            .collect();
        let source = LineSource {
            chain,
            heights: shares.iter().map(|share| share.height).collect(),
        };
        verify_transaction(&transaction, &spent_outputs, Some(&source))
            .map_err(|error| error.to_string())?;
        let txid = transaction.compute_txid();
        let moved: Vec<String> = transaction
            .output
            .iter()
            .zip(&shares)
            .enumerate()
            .map(|(position, (output, share))| {
                let units = output.value.to_sat();
                format!("{txid}:{position}:{units}:{}", share.height)
            })
            .collect();
        Ok(json!({
            "txid": txid.to_string(),
            "hex": serialize_hex(&transaction),
            "coins": moved,
        }))
    }

    /// The share chain the line is for.
    fn line_chain(&self) -> Result<LineChain, Box<dyn Error>> {
        let genesis = match self.genesis {
            Some(genesis) => genesis,
            None => bch_genesis::build(self.network.share_network())
                .map_err(|error| error.to_string())?
                .block_hash(),
        };
        Ok(LineChain {
            network: self.network,
            genesis,
        })
    }

    /// The hash of the key that a share address on this network names.
    fn share_key(&self, address: &str) -> Result<[u8; 20], Box<dyn Error>> {
        pubkey_hash(self.on(TradeChain::Share), address)
    }

    fn on(&self, chain: TradeChain) -> ChainArgs {
        ChainArgs {
            chain,
            network: self.network,
        }
    }
}

/// Parse `txid:vout:units:height`.
fn parse_share(text: &str) -> Result<ShareCoin, Box<dyn Error>> {
    let (coin, height) = text
        .rsplit_once(':')
        .filter(|(coin, _)| coin.matches(':').count() == 2)
        .ok_or_else(|| format!("share '{text}' is not txid:vout:units:height"))?;
    Ok(ShareCoin {
        coin: parse_coin(coin)?,
        height: height.trim().parse()?,
    })
}

fn p2pkh_script(key: [u8; 20]) -> ScriptBuf {
    ScriptBuf::new_p2pkh(&PubkeyHash::from_byte_array(key))
}

#[cfg(test)]
mod tests;
