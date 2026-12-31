// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The commands as a person types them, against lines that Electron Cash's
//! own code signed (`docs/porting/vectors/message_spends.json`).

use super::super::TradeCommand;
use super::*;
use crate::commands::{Cli, Commands};
use clap::Parser;
use tempfile::NamedTempFile;

const VECTORS: &str = include_str!("../../../../../docs/porting/vectors/message_spends.json");

const SELLER: &str = "p2pool:qrttdftx0ay29uxjfayk292zmsr3nwcpey8dlgz72d";
const SELLER_WALLET: &str = "bitcoincash:qrttdftx0ay29uxjfayk292zmsr3nwcpey3tw37sfu";
const SELLER_CHIPNET_WALLET: &str = "bchtest:qrttdftx0ay29uxjfayk292zmsr3nwcpey4e2ku8wq";
const BUYER: &str = "p2pool:qquqp9k6nptmmjvqt4qquxmr9lumwjlcgv35yhuyvh";
const BUYER_CHIPNET_WALLET: &str = "bchtest:qquqp9k6nptmmjvqt4qquxmr9lumwjlcgvrq3fzag6";

/// A published transaction, and the command that makes it.
struct Published {
    fields: Value,
    command: String,
}

impl Published {
    /// The vector `name`, made by `action` on its network with its shares and
    /// its fee.
    fn new(name: &str, action: &str) -> Self {
        let vectors: Value = serde_json::from_str(VECTORS).unwrap();
        let fields = vectors["accepted"][name].clone();
        let coins: String = fields["spent"]
            .as_array()
            .unwrap()
            .iter()
            .map(|spent| {
                let txid = spent["txid"].as_str().unwrap();
                format!(" --coin {txid}:{}:{}", spent["vout"], spent["value"])
            })
            .collect();
        let network = fields["network"].as_str().unwrap();
        let fee = &fields["fee"];
        Self {
            command: format!("{action} --network {network} --fee {fee}{coins}"),
            fields,
        }
    }

    /// The same for a contract, which `action` needs the redeem script of.
    fn with_contract(name: &str, action: &str) -> Self {
        let mut published = Self::new(name, action);
        let redeem_script = published.fields["redeem_script"].as_str().unwrap();
        published.command = format!("{} --redeem-script {redeem_script}", published.command);
        published
    }

    fn with(mut self, options: &str) -> Self {
        self.command = format!("{} {options}", self.command);
        self
    }

    fn signature(&self) -> &str {
        self.fields["signature_base64"].as_str().unwrap()
    }

    /// See that the command asks the wallet address `signer` for the published
    /// line, and that the published signature gives the published transaction.
    fn assert_made(&self, signer: &str) {
        let asked = run(&self.command).unwrap();
        assert_eq!(asked["line"], self.fields["line"]);
        assert_eq!(asked["sign_with"], signer);
        let made = self.signed(self.signature()).unwrap();
        assert_eq!(made["hex"], self.fields["transaction"]);
    }

    fn signed(&self, signature: &str) -> Result<Value, String> {
        run(&format!("{} --signature {signature}", self.command))
    }
}

/// What `p2poolv2_cli bch-trade line <words>` prints.
fn run(words: &str) -> Result<Value, String> {
    let typed = ["p2poolv2_cli", "bch-trade", "line"]
        .into_iter()
        .chain(words.split_whitespace());
    let cli = Cli::try_parse_from(typed).map_err(|error| error.to_string())?;
    let Some(Commands::BchTrade {
        command: TradeCommand::Line { command },
    }) = cli.command
    else {
        panic!("not a line command: {words}");
    };
    execute(&command).map_err(|error| format!("{error:?}"))
}

fn gift() -> Published {
    Published::new("give_one_on_mainnet", "give").with(&format!("--from {SELLER} --to {BUYER}"))
}

#[test]
fn a_gift_is_signed_in_the_wallet_of_the_owner() {
    gift().assert_made(SELLER_WALLET);
}

#[test]
fn a_lock_is_signed_in_the_wallet_of_the_seller() {
    Published::with_contract("lock", "lock").assert_made(SELLER_CHIPNET_WALLET);
}

#[test]
fn a_claim_is_signed_in_the_wallet_of_the_buyer() {
    let claim = Published::with_contract("claim", "claim");
    let secret_file = NamedTempFile::new().unwrap();
    std::fs::write(secret_file.path(), claim.fields["secret"].as_str().unwrap()).unwrap();
    claim
        .with(&format!("--secret-file {}", secret_file.path().display()))
        .assert_made(BUYER_CHIPNET_WALLET);
}

#[test]
fn shares_are_taken_back_in_the_wallet_of_the_seller() {
    Published::with_contract("take_back", "take-back").assert_made(SELLER_CHIPNET_WALLET);
}

/// The next command takes them as `--coin`.
#[test]
fn the_moved_shares_are_named_as_coins() {
    let gift = gift();
    let made = gift.signed(gift.signature()).unwrap();
    let txid = made["txid"].as_str().unwrap();
    assert_eq!(made["coins"], json!([format!("{txid}:0:99999454")]));
}

/// A wallet has many addresses, and it signs with the one that is picked.
#[test]
fn a_signature_by_another_address_is_refused() {
    let claim = Published::with_contract("claim", "claim");
    let refused = gift().signed(claim.signature()).unwrap_err();
    assert!(
        refused.contains("the owner of the shares did not sign this line"),
        "{refused}"
    );
}

#[test]
fn a_wallet_address_is_no_share_address() {
    let gift = Published::new("give_one_on_mainnet", "give");
    let refused = run(&gift
        .with(&format!("--from {SELLER} --to {SELLER_WALLET}"))
        .command)
    .unwrap_err();
    assert!(refused.contains("not a share address"), "{refused}");
}

#[test]
fn a_line_names_the_share_chain_it_is_for() {
    let genesis = "0123456789abcdef".repeat(4);
    let asked = run(&gift().with(&format!("--genesis {genesis}")).command).unwrap();
    let line = asked["line"].as_str().unwrap();
    assert!(
        line.starts_with("P2Pool BCH mainnet (01234567): give 1 of my shares"),
        "{line}"
    );
}
