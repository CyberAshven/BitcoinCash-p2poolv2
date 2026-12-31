// SPDX-FileCopyrightText: 2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Reusable, socket-free claimer fixtures and exact RPC transcripts.

use std::collections::VecDeque;
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;

use bitcoindrpc::BitcoindRpcError;
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};

use super::Claimer;
use super::chain::{ChainRpc, ChainScanCache};
use super::config::{Config, RpcConfig, VaultPoint};
use super::files::{Journal, PendingClaim};
use super::wins::{Win, build_win_claim, parse_win};
use crate::{Covenant, Economics, Emission, Vault, covenant_from_redeem_script, hash256};

pub(super) const CATEGORY: &str =
    "6945227c0ca9329cf173fb2424af37d0ac884f03262e071fa1e5791ce540a783";
pub(super) const CATEGORY_WIRE: &str =
    "83a740e51c79e5a11f072e26034f88acd037af2424fb73f19c32a90c7c224569";
pub(super) const GENESIS: &str = "134a4d7f189d841f1104a9ff6838400e301c20638d7251eb75ca3bff98c9b7b9";
pub(super) const CLAIM_TXID: &str =
    "a85e6e7ab92b834ec3a48ab377714410b134da94a21cdc6fdd1c43ca4d31e5a8";
pub(super) const NEXT_STATE: &str = "000000004b130600a5fa001d";
/// The first tip from which the live win's claim is final: its coinbase has
/// height 398,155, and lock height 339,021 is final in block 398,161.
pub(super) const TIP: u32 = 398_160;

/// The covenant of the chipnet tSAFA vaults created on 2026-12-31, read back
/// from its recorded redeem script. The live win was mined for its
/// `lock_hash`, so the fixtures replay it against this covenant.
pub(super) fn deployed_covenant() -> Covenant {
    let record: Value = serde_json::from_str(include_str!(
        "../../test_data/tsafa-chipnet-deployed-2026-12-31.json"
    ))
    .unwrap();
    covenant_from_redeem_script(
        "chipnet",
        4,
        Economics::Halving(Emission::BITCOIN_ON_FOUR_THREADS),
        hex::decode(record["params"]["redeem_script"].as_str().unwrap()).unwrap(),
    )
}

pub(super) struct ExpectedCall {
    pub method: &'static str,
    pub parameters: Vec<Value>,
    pub result: Result<Value, BitcoindRpcError>,
    /// When set, require that this transaction was journaled before the call.
    pub persisted_pending: Option<(PathBuf, String)>,
}

pub(super) struct FakeRpc {
    calls: Mutex<VecDeque<ExpectedCall>>,
}

impl FakeRpc {
    pub fn new(calls: Vec<ExpectedCall>) -> Self {
        Self {
            calls: Mutex::new(calls.into()),
        }
    }

    pub fn assert_finished(&self) {
        assert!(
            self.calls.lock().unwrap().is_empty(),
            "unconsumed RPC expectations"
        );
    }
}

impl ChainRpc for FakeRpc {
    async fn call(&self, method: &str, parameters: Vec<Value>) -> Result<Value, BitcoindRpcError> {
        let expected = self
            .calls
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected RPC call");
        assert_eq!(method, expected.method);
        assert_eq!(parameters, expected.parameters);
        if let Some((path, txid)) = expected.persisted_pending {
            let journal: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
            assert_eq!(journal["pending"][0]["txid"], txid);
        }
        expected.result
    }
}

pub(super) struct RuntimeFixture {
    pub _directory: TempDir,
    pub claimer: Claimer<FakeRpc>,
    pub vault: Vault,
    pub win: Win,
    pub prepared: PendingClaim,
}

/// Build a verified public-data claim without installing any RPC expectations.
pub(super) fn runtime_fixture(client: FakeRpc, dry_run: bool) -> RuntimeFixture {
    let directory = tempdir().unwrap();
    let origin = VaultPoint {
        txid: GENESIS.into(),
        vout: 0,
    };
    let config = Config {
        deployment: directory.path().join("deployment.json"),
        vault: origin.clone(),
        token_file: directory.path().join("tokens.json"),
        wins_log: directory.path().join("wins.jsonl"),
        payout_scripts: vec!["76a9146cd7cc80aa9be16ec5e11c4d5e87a2aae8c5603a88ac".into()],
        split_scripts: vec![
            "76a914480a613c3e4791e526f068aae413f6393f82fde288ac".into(),
            "76a914f3534dc3d8ddb774576045cb2e8d2568abb15ad788ac".into(),
        ],
        p2pool_config: None,
        rpc: Some(RpcConfig {
            url: "http://127.0.0.1:1".into(),
            username: "unused".into(),
            password_file: directory.path().join("unused-password"),
        }),
        fee_rate: 1,
        delay_seconds: [0, 0],
        poll_seconds: 5,
        journal: directory.path().join("journal.json"),
    };
    let deployment = json!({"network":"chipnet", "threads":4,
        "supply_per_thread": "525000000000000", "first_reward": "5000000000", "category":CATEGORY});
    let covenant = deployed_covenant();
    let vault = Vault {
        category: hex::decode(CATEGORY).unwrap(),
        value: 2_000_000,
        token_amount: 525_000_000_000_000,
        commitment: hex::decode("000000002e130600ffff001d").unwrap(),
    };
    let win = parse_win(
        include_bytes!("../../test_data/tsafa-live-win-2026-12-31.jsonl"),
        CATEGORY_WIRE,
    )
    .unwrap()
    .unwrap();
    let built = build_win_claim(
        &covenant,
        &deployment,
        &win,
        &origin,
        &vault,
        &config.payout_scripts,
        &config.split_scripts,
        config.fee_rate,
    )
    .unwrap();
    let prepared = PendingClaim {
        win: win.id(),
        txid: built["txid"].as_str().unwrap().into(),
        hex: built["hex"].as_str().unwrap().into(),
        next_state: built["next_state"].as_str().unwrap().into(),
        previous: origin.clone(),
    };
    let mut journal = Journal::load(&config.journal, &origin).unwrap();
    journal.commitment = Some(hex::encode(&vault.commitment));
    journal.thread = Some(0);
    journal.wins.push(win.clone());
    journal.delays.insert(win.id(), 0);
    fs::write(
        &config.token_file,
        serde_json::to_vec(&json!({"keep":true, "tokens":[{
            "category":CATEGORY_WIRE, "other":123,
            "state_hash":hex::encode(hash256(&vault.commitment)),
            "target_bits":"1d00ffff"
        }]}))
        .unwrap(),
    )
    .unwrap();
    journal.save(&config.journal).unwrap();
    RuntimeFixture {
        _directory: directory,
        claimer: Claimer {
            config,
            deployment,
            covenant,
            category_display: CATEGORY.into(),
            category_wire: CATEGORY_WIRE.into(),
            client,
            journal,
            scan_cache: ChainScanCache::default(),
            dry_run,
        },
        vault,
        win,
        prepared,
    }
}
