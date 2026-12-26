// SPDX-FileCopyrightText: 2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Real-node BCHN regtest integration tests for the SAFA v2 covenant.
//!
//! All tests are `#[ignore]` so default CI without Docker skips them. Run with:
//! `cargo nextest run -p p2poolv2_safa --test bchn_regtest -- --ignored`
//!
//! Every container binds `127.0.0.1` only and is removed on drop.

use std::net::TcpListener;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use bitcoindrpc::BitcoindRpcClient;
use libauth::{
    Input, Nft, NonFungibleTokenCapability, Output, Token, TransactionCommon,
    decode_transaction_bch, encode_data_push, encode_transaction_bch,
};
use p2poolv2_safa as safa;
use serde_json::{Value, json};

const BCHN_29_2_0: &str = "bchn-test:29.2.0";
const BCHN_MR2184: &str = "bchn-mr2184-test:local";
const RPC_USER: &str = "safa";
const RPC_PASS: &str = "safareg";
const PAYOUT_SCRIPT_A: &str = "76a914111111111111111111111111111111111111111188ac";
const PAYOUT_SCRIPT_B: &str = "76a914222222222222222222222222222222222222222288ac";
const DONATION_SCRIPT: &str = "76a914333333333333333333333333333333333333333388ac";
const FEE_SCRIPT: &str = "76a914444444444444444444444444444444444444444488ac";
const GRIND_TARGET_BITS: u32 = 0x200f_ffff;
const SWITCH_ACTIVATION_TIME: u32 = 1_700_000_000;

static NEXT_NODE: AtomicU64 = AtomicU64::new(0);

struct ContainerGuard(String);

impl Drop for ContainerGuard {
    fn drop(&mut self) {
        let _ = Command::new("docker").args(["rm", "-f", &self.0]).output();
    }
}

struct BchnRegtest {
    _guard: ContainerGuard,
    name: String,
    client: BitcoindRpcClient,
    rt: tokio::runtime::Runtime,
}

impl BchnRegtest {
    fn start(image: &str, extra_args: &[&str]) -> Self {
        let port = TcpListener::bind("127.0.0.1:0")
            .expect("bind free loopback port")
            .local_addr()
            .expect("local addr")
            .port();
        let id = NEXT_NODE.fetch_add(1, Ordering::Relaxed);
        let name = format!("safa-regtest-{}-{id}", std::process::id());
        let mut command = Command::new("docker");
        command.args([
            "run",
            "-d",
            "--rm",
            "--name",
            &name,
            "-p",
            &format!("127.0.0.1:{port}:18443"),
            image,
            "bitcoind",
            "-regtest",
            "-server=1",
            "-listen=0",
            "-rpcallowip=0.0.0.0/0",
            "-rpcbind=0.0.0.0:18443",
            &format!("-rpcuser={RPC_USER}"),
            &format!("-rpcpassword={RPC_PASS}"),
            "-fallbackfee=0.0001",
            "-txindex=1",
            "-allowunconnectedmining=1",
        ]);
        command.args(extra_args);
        let output = command.output().expect("start docker container");
        assert!(
            output.status.success(),
            "docker run {image} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let guard = ContainerGuard(name.clone());
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        let client =
            BitcoindRpcClient::new(&format!("http://127.0.0.1:{port}"), RPC_USER, RPC_PASS)
                .expect("rpc client");
        let node = Self {
            _guard: guard,
            name,
            client,
            rt,
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if node.try_rpc::<Value>("getblockchaininfo", vec![]).is_ok() {
                break;
            }
            if let Ok(inspect) = Command::new("docker")
                .args(["inspect", "--format", "{{.State.Running}}", &node.name])
                .output()
                && (!inspect.status.success()
                    || String::from_utf8_lossy(&inspect.stdout).trim() != "true")
            {
                let logs = Command::new("docker")
                    .args(["logs", &node.name])
                    .output()
                    .map(|out| {
                        format!(
                            "{}{}",
                            String::from_utf8_lossy(&out.stdout),
                            String::from_utf8_lossy(&out.stderr)
                        )
                    })
                    .unwrap_or_default();
                panic!("{image} exited before becoming ready:\n{logs}");
            }
            assert!(Instant::now() < deadline, "timed out waiting for {image}");
            thread::sleep(Duration::from_millis(150));
        }
        let wallets: Vec<String> = node.rpc("listwallets", vec![]);
        if wallets.is_empty() {
            let _ = node.try_rpc::<Value>("createwallet", vec![json!("")]);
        }
        node
    }

    fn try_rpc<T: serde::de::DeserializeOwned>(
        &self,
        method: &str,
        params: Vec<Value>,
    ) -> Result<T, bitcoindrpc::BitcoindRpcError> {
        self.rt.block_on(self.client.request(method, params))
    }

    fn rpc<T: serde::de::DeserializeOwned>(&self, method: &str, params: Vec<Value>) -> T {
        self.try_rpc(method, params)
            .unwrap_or_else(|error| panic!("RPC {method} failed: {error}"))
    }

    fn mine(&self, blocks: u32, address: &str) -> Vec<String> {
        self.rpc("generatetoaddress", vec![json!(blocks), json!(address)])
    }

    fn tip(&self) -> u32 {
        self.rpc("getblockcount", vec![])
    }

    fn header_by_height(&self, height: u32) -> Value {
        let hash: String = self.rpc("getblockhash", vec![json!(height)]);
        self.rpc("getblockheader", vec![json!(hash), json!(true)])
    }

    fn raw_header_by_height(&self, height: u32) -> Vec<u8> {
        let hash: String = self.rpc("getblockhash", vec![json!(height)]);
        let raw_hex: String = self.rpc("getblockheader", vec![json!(hash), json!(false)]);
        let bytes = hex::decode(raw_hex).expect("raw header hex");
        assert_eq!(bytes.len(), 80);
        bytes
    }

    fn test_accept(&self, tx_hex: &str) -> Result<(), String> {
        let result: Vec<Value> = self.rpc("testmempoolaccept", vec![json!([tx_hex])]);
        let entry = &result[0];
        if entry["allowed"] == true {
            Ok(())
        } else {
            Err(entry["reject-reason"]
                .as_str()
                .unwrap_or("rejected")
                .to_string())
        }
    }

    fn assert_rejected(&self, label: &str, tx_hex: &str, expected: &str) -> String {
        let result = self.test_accept(tx_hex);
        let reason =
            result.unwrap_err_or_else(|| panic!("{label}: expected rejection, got accepted"));
        assert!(
            reason.contains(expected),
            "{label}: expected reject reason containing {expected:?}, got {reason:?}"
        );
        eprintln!("  [reject ok] {label}: {reason}");
        reason
    }

    fn send_and_confirm(&self, label: &str, tx_hex: &str, address: &str) -> String {
        let accept = self.test_accept(tx_hex);
        assert!(
            accept.is_ok(),
            "{label}: testmempoolaccept rejected: {}",
            accept.unwrap_err()
        );
        let txid: String = self.rpc("sendrawtransaction", vec![json!(tx_hex)]);
        self.mine(1, address);
        let info: Value = self.rpc("getrawtransaction", vec![json!(txid), json!(true)]);
        assert!(
            info["confirmations"].as_u64().unwrap_or(0) >= 1,
            "{label}: tx {txid} did not confirm"
        );
        eprintln!("  [accept+mined ok] {label}: {txid}");
        txid
    }

    fn make_funding_vout0(&self, address: &str, amount_bch: &str) -> (String, u64, Vec<u8>) {
        let raw: String = self.rpc(
            "createrawtransaction",
            vec![json!([]), json!({ address: amount_bch })],
        );
        let funded: Value = self.rpc(
            "fundrawtransaction",
            vec![json!(raw), json!({ "changePosition": 1 })],
        );
        let signed: Value = self.rpc("signrawtransactionwithwallet", vec![json!(funded["hex"])]);
        assert_eq!(signed["complete"], true);
        let tx_hex = signed["hex"].as_str().unwrap();
        let txid = self.send_and_confirm("funding vout:0", tx_hex, address);
        let decoded: Value = self.rpc("getrawtransaction", vec![json!(txid), json!(true)]);
        let vout0 = &decoded["vout"][0];
        let value_sats = bch_value_to_sats(&vout0["value"]);
        let script = hex::decode(vout0["scriptPubKey"]["hex"].as_str().unwrap()).unwrap();
        (txid, value_sats, script)
    }

    fn deploy_genesis(
        &self,
        covenant: &safa::Covenant,
        address: &str,
        funding_bch: &str,
        seed_sats: u64,
        start_height: u32,
        target_bits: u32,
    ) -> (String, String, Vec<safa::Vault>) {
        let switch_height = safa::network_parameters(&covenant.network)
            .map(|parameters| parameters.default_switch_height())
            .unwrap_or(0);
        self.deploy_genesis_with_switch(
            covenant,
            address,
            funding_bch,
            seed_sats,
            start_height,
            target_bits,
            switch_height,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn deploy_genesis_with_switch(
        &self,
        covenant: &safa::Covenant,
        address: &str,
        funding_bch: &str,
        seed_sats: u64,
        start_height: u32,
        target_bits: u32,
        switch_height: u32,
    ) -> (String, String, Vec<safa::Vault>) {
        let (funding_txid_hex, funding_sats, funding_script) =
            self.make_funding_vout0(address, funding_bch);
        let category = hex::decode(&funding_txid_hex).unwrap();
        let change_script = funding_script.clone();
        let built = if seed_sats >= 10_000 {
            safa::build_genesis_with_switch(
                covenant,
                &safa::GenesisOptions {
                    funding: safa::Funding {
                        txid: category.clone(),
                        vout: 0,
                        value_satoshis: funding_sats,
                        locking_bytecode: funding_script.clone(),
                    },
                    change_locking_bytecode: change_script,
                    seed_sats,
                    start_height,
                    target_bits,
                    fee_rate: 1,
                },
                switch_height,
            )
            .expect("build_genesis_with_switch")
            .transaction
        } else {
            // Test-only dry genesis bypassing build_genesis's 10,000-sat floor.
            let emission = covenant.economics.emission().unwrap();
            let mut outputs = Vec::with_capacity(covenant.threads as usize + 1);
            for thread in 0..covenant.threads {
                outputs.push(Output {
                    locking_bytecode: covenant.locking_bytecode.clone(),
                    value_satoshis: seed_sats,
                    token: Some(Token {
                        category: category.clone(),
                        amount: emission.supply_per_thread,
                        nft: Some(Nft {
                            capability: NonFungibleTokenCapability::Mutable,
                            commitment: safa::encode_state(&safa::State {
                                thread,
                                height: start_height,
                                target_bits,
                                switch_height,
                                ref_bits: None,
                            })
                            .unwrap(),
                        }),
                    }),
                });
            }
            let total_seed = seed_sats * u64::from(covenant.threads);
            outputs.push(Output {
                locking_bytecode: change_script,
                value_satoshis: funding_sats - total_seed - 1_000,
                token: None,
            });
            TransactionCommon {
                version: 2,
                locktime: 0,
                inputs: vec![Input {
                    outpoint_transaction_hash: category.clone(),
                    outpoint_index: 0,
                    sequence_number: 0xffff_ffff,
                    unlocking_bytecode: Vec::new(),
                }],
                outputs,
            }
        };
        let unsigned_hex = hex::encode(encode_transaction_bch(&built));
        let signed: Value = self.rpc(
            "signrawtransactionwithwallet",
            vec![
                json!(unsigned_hex),
                json!([{
                    "txid": funding_txid_hex,
                    "vout": 0,
                    "scriptPubKey": hex::encode(&funding_script),
                    "amount": sats_to_bch_json(funding_sats),
                }]),
            ],
        );
        assert_eq!(signed["complete"], true);
        let genesis_txid =
            self.send_and_confirm("genesis", signed["hex"].as_str().unwrap(), address);
        let mut vaults = Vec::new();
        for thread in 0..covenant.threads {
            let vault =
                self.vault_from_chain(covenant, &funding_txid_hex, &genesis_txid, thread, thread);
            vaults.push(vault);
        }
        (genesis_txid, funding_txid_hex, vaults)
    }

    fn vault_from_chain(
        &self,
        covenant: &safa::Covenant,
        category_hex: &str,
        txid: &str,
        vout: u32,
        expected_thread: u32,
    ) -> safa::Vault {
        let utxo: Value = self.rpc("gettxout", vec![json!(txid), json!(vout), json!(true)]);
        assert!(!utxo.is_null(), "vault {txid}:{vout} is spent or missing");
        parse_vault_from_utxo(&utxo, covenant, category_hex, expected_thread)
    }

    #[allow(clippy::too_many_arguments)]
    fn sign_top_up_with_funding(
        &self,
        covenant: &safa::Covenant,
        category_hex: &str,
        vault_txid: &str,
        vault_vout: u32,
        vault: &safa::Vault,
        added_sats: i64,
        token_delta: i64,
        fund_txid: &str,
        fund_sats: u64,
        fund_script: &[u8],
    ) -> String {
        let new_vault_sats = (vault.value as i64 + added_sats).max(0) as u64;
        let new_token_amount = (vault.token_amount as i64 + token_delta).max(0) as u64;
        let fee: u64 = 2_500;
        let change_sats = (fund_sats as i64 - added_sats - fee as i64) as u64;
        let tx = TransactionCommon {
            version: 2,
            locktime: 0,
            inputs: vec![
                Input {
                    outpoint_transaction_hash: hex::decode(vault_txid).unwrap(),
                    outpoint_index: vault_vout,
                    sequence_number: 0xffff_ffff,
                    unlocking_bytecode: safa::top_up_unlocking_bytecode(covenant),
                },
                Input {
                    outpoint_transaction_hash: hex::decode(fund_txid).unwrap(),
                    outpoint_index: 0,
                    sequence_number: 0xffff_ffff,
                    unlocking_bytecode: Vec::new(),
                },
            ],
            outputs: vec![
                Output {
                    locking_bytecode: covenant.locking_bytecode.clone(),
                    value_satoshis: new_vault_sats,
                    token: Some(Token {
                        category: hex::decode(category_hex).unwrap(),
                        amount: new_token_amount,
                        nft: Some(Nft {
                            capability: NonFungibleTokenCapability::Mutable,
                            commitment: vault.commitment.clone(),
                        }),
                    }),
                },
                Output {
                    locking_bytecode: fund_script.to_vec(),
                    value_satoshis: change_sats,
                    token: None,
                },
            ],
        };
        let raw_hex = hex::encode(encode_transaction_bch(&tx));
        let signed: Value = self.rpc(
            "signrawtransactionwithwallet",
            vec![
                json!(raw_hex),
                json!([
                    {
                        "txid": vault_txid,
                        "vout": vault_vout,
                        "scriptPubKey": hex::encode(&covenant.locking_bytecode),
                        "amount": sats_to_bch_json(vault.value),
                        "tokenData": {
                            "category": category_hex,
                            "amount": vault.token_amount.to_string(),
                            "nft": {
                                "capability": "mutable",
                                "commitment": hex::encode(&vault.commitment),
                            },
                        },
                    },
                    {
                        "txid": fund_txid,
                        "vout": 0,
                        "scriptPubKey": hex::encode(fund_script),
                        "amount": sats_to_bch_json(fund_sats),
                    }
                ]),
            ],
        );
        // Input 0 belongs to the covenant, so signrawtransactionwithwallet signs input 1 only.
        let mut decoded =
            decode_transaction_bch(&hex::decode(signed["hex"].as_str().unwrap()).unwrap()).unwrap();
        decoded.inputs[0].unlocking_bytecode = safa::top_up_unlocking_bytecode(covenant);
        hex::encode(encode_transaction_bch(&decoded))
    }

    #[allow(clippy::too_many_arguments)]
    fn sign_top_up(
        &self,
        covenant: &safa::Covenant,
        category_hex: &str,
        vault_txid: &str,
        vault_vout: u32,
        vault: &safa::Vault,
        added_sats: i64,
        token_delta: i64,
        address: &str,
    ) -> String {
        let (fund_txid, fund_sats, fund_script) = self.make_funding_vout0(address, "0.01");
        self.sign_top_up_with_funding(
            covenant,
            category_hex,
            vault_txid,
            vault_vout,
            vault,
            added_sats,
            token_delta,
            &fund_txid,
            fund_sats,
            &fund_script,
        )
    }

    /// Build a real P2Pool-format coinbase (fixed head, 53-byte CTMM v2 output 0,
    /// two PPLNS-style payout outputs), mine it into a real regtest block via `submitblock`,
    /// and return `(height, block_time, head, tail)`.
    fn mine_p2pool_coinbase_block(
        &self,
        tree_root: &[u8],
        tree_height: u8,
        tree_salt: u32,
        payout_a: &[u8],
        payout_b: &[u8],
    ) -> (u32, u32, Vec<u8>, Vec<u8>) {
        let gbt: Value = self.rpc(
            "getblocktemplate",
            vec![json!({ "capabilities": ["coinbasevalue", "coinbase/append", "workid"] })],
        );
        let height = gbt["height"].as_u64().unwrap() as u32;
        let prev_hash_display = gbt["previousblockhash"].as_str().unwrap();
        let mut prev_hash = hex::decode(prev_hash_display).unwrap();
        prev_hash.reverse();
        let version = gbt["version"].as_u64().unwrap() as u32;
        let curtime = gbt["curtime"].as_u64().unwrap() as u32;
        let bits = u32::from_str_radix(gbt["bits"].as_str().unwrap(), 16).unwrap();
        let coinbase_value = gbt["coinbasevalue"].as_u64().unwrap();

        let height_push = encode_bip34_height(height);
        let mut script_sig = Vec::new();
        script_sig.extend_from_slice(&height_push);
        script_sig.extend_from_slice(b"/P2Poolv2/SAFA/");
        assert!(script_sig.len() <= 100);

        let mut head = Vec::new();
        head.extend_from_slice(&2_u32.to_le_bytes());
        head.push(1);
        head.extend_from_slice(&[0_u8; 32]);
        head.extend_from_slice(&0xffff_ffff_u32.to_le_bytes());
        head.push(script_sig.len() as u8);
        head.extend_from_slice(&script_sig);
        head.extend_from_slice(&0xffff_fffe_u32.to_le_bytes());
        head.push(3);

        let output0 = safa::commitment_output(tree_root, tree_height, tree_salt);
        assert_eq!(output0.len(), 53);

        let first = coinbase_value / 2;
        let second = coinbase_value - first;
        let mut tail = Vec::new();
        for (value, script) in [(first, payout_a), (second, payout_b)] {
            tail.extend_from_slice(&value.to_le_bytes());
            tail.push(script.len() as u8);
            tail.extend_from_slice(script);
        }
        tail.extend_from_slice(&height.saturating_sub(1).to_le_bytes());

        let mut coinbase = Vec::with_capacity(head.len() + output0.len() + tail.len());
        coinbase.extend_from_slice(&head);
        coinbase.extend_from_slice(&output0);
        coinbase.extend_from_slice(&tail);
        assert_eq!(safa::coinbase_height(&head).unwrap(), height);

        let merkle_root = safa::coinbase_merkle_root(&coinbase, &[]);
        let target = safa::set_compact(bits).expect("template bits");
        let header = grind_header(version, &prev_hash, &merkle_root, curtime, bits, &target);

        let mut block = Vec::with_capacity(header.len() + 1 + coinbase.len());
        block.extend_from_slice(&header);
        block.push(1);
        block.extend_from_slice(&coinbase);
        let result: Value = self.rpc("submitblock", vec![json!(hex::encode(&block))]);
        assert!(
            result.is_null(),
            "submitblock rejected P2Pool block: {result}"
        );
        assert_eq!(self.tip(), height);
        (height, curtime, head, tail)
    }
}

impl Drop for BchnRegtest {
    fn drop(&mut self) {
        let _ = Command::new("docker")
            .args(["rm", "-f", &self.name])
            .output();
    }
}

trait UnwrapErrOrElse<E> {
    fn unwrap_err_or_else(self, f: impl FnOnce() -> String) -> E;
}

impl UnwrapErrOrElse<String> for Result<(), String> {
    fn unwrap_err_or_else(self, f: impl FnOnce() -> String) -> String {
        match self {
            Err(error) => error,
            Ok(()) => panic!("{}", f()),
        }
    }
}

fn parse_vault_from_utxo(
    output: &Value,
    covenant: &safa::Covenant,
    category_display: &str,
    expected_thread: u32,
) -> safa::Vault {
    let token = &output["tokenData"];
    assert_eq!(token["category"].as_str().unwrap(), category_display);
    assert_eq!(token["nft"]["capability"].as_str().unwrap(), "mutable");
    let locking = hex::decode(output["scriptPubKey"]["hex"].as_str().unwrap()).unwrap();
    assert_eq!(locking, covenant.locking_bytecode);
    let commitment = hex::decode(token["nft"]["commitment"].as_str().unwrap()).unwrap();
    let state = safa::decode_state(&commitment).unwrap();
    assert_eq!(state.thread, expected_thread);
    let amount = token["amount"].as_str().unwrap().parse::<u64>().unwrap();
    let value = bch_value_to_sats(&output["value"]);
    safa::Vault {
        category: hex::decode(category_display).unwrap(),
        value,
        token_amount: amount,
        commitment,
    }
}

fn bch_value_to_sats(value: &Value) -> u64 {
    let text = value.to_string();
    let (mantissa, exponent) = match text.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, exponent.parse::<i32>().unwrap()),
        None => (text.as_str(), 0),
    };
    let (whole, frac) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = format!("{whole}{frac}").parse::<u128>().unwrap();
    let scale = 8 + exponent - frac.len() as i32;
    let factor = 10_u128.pow(scale.unsigned_abs());
    let sats = if scale >= 0 {
        digits * factor
    } else {
        assert_eq!(digits % factor, 0, "fractional satoshi in {text}");
        digits / factor
    };
    u64::try_from(sats).unwrap()
}

fn sats_to_bch_json(sats: u64) -> Value {
    let whole = sats / 100_000_000;
    let frac = sats % 100_000_000;
    let text = format!("{whole}.{frac:08}");
    serde_json::from_str(&text).unwrap()
}

fn encode_bip34_height(height: u32) -> Vec<u8> {
    let encoded = libauth::big_int_to_vm_number(&safa::BigInt::from_u64(u64::from(height)));
    encode_data_push(&encoded)
}

fn grind_header(
    version: u32,
    prev_hash: &[u8],
    merkle_root: &[u8],
    time: u32,
    bits: u32,
    target: &safa::BigInt,
) -> Vec<u8> {
    let mut header = Vec::with_capacity(80);
    header.extend_from_slice(&version.to_le_bytes());
    header.extend_from_slice(prev_hash);
    header.extend_from_slice(merkle_root);
    header.extend_from_slice(&time.to_le_bytes());
    header.extend_from_slice(&bits.to_le_bytes());
    header.extend_from_slice(&0_u32.to_le_bytes());
    for nonce in 0_u32..u32::MAX {
        header[76..80].copy_from_slice(&nonce.to_le_bytes());
        let hash = safa::hash256(&header);
        if safa::read_unsigned(&hash).cmp(target).is_le() {
            return header;
        }
    }
    panic!("failed to grind header");
}

#[allow(clippy::too_many_arguments)]
fn make_proof_for_p2pool_coinbase(
    covenant: &safa::Covenant,
    parameters: &safa::NetworkParameters,
    vault: &safa::Vault,
    payout: &[u8],
    split: Option<&safa::Split>,
    leaf_target_bits: Option<u32>,
    nbits: u32,
    node: &BchnRegtest,
) -> (u32, u32, u32, Vec<u8>) {
    let next_height = node.tip() + 1;
    let leaf = safa::claim_leaf_for(
        covenant,
        parameters,
        vault,
        payout,
        split,
        next_height,
        leaf_target_bits,
    )
    .expect("claim_leaf_for");
    let chosen_bits = leaf.target_bits;
    let tree = safa::build_tree(&[safa::TreeLeaf {
        category: leaf.leaf.category.clone(),
        hash: leaf.leaf_hash.clone(),
    }])
    .expect("build_tree");
    let payout_a = hex::decode(PAYOUT_SCRIPT_A).unwrap();
    let payout_b = hex::decode(PAYOUT_SCRIPT_B).unwrap();
    let (height, curtime, head, tail) =
        node.mine_p2pool_coinbase_block(&tree.root, tree.height, tree.salt, &payout_a, &payout_b);
    let mut coinbase = Vec::with_capacity(head.len() + 53 + tail.len());
    coinbase.extend_from_slice(&head);
    coinbase.extend_from_slice(&safa::commitment_output(&tree.root, tree.height, tree.salt));
    coinbase.extend_from_slice(&tail);
    let merkle_root = safa::coinbase_merkle_root(&coinbase, &[]);
    let target = safa::expand_token_target(chosen_bits).unwrap();
    let header = grind_header(
        0x2000_0000,
        &[0_u8; 32],
        &merkle_root,
        curtime,
        nbits,
        &target,
    );
    let proof = safa::encode_proof(&safa::Proof {
        header,
        height: tree.height,
        salt: tree.salt,
        aux_branch: tree.branches[0].clone(),
        head,
        tail,
        coinbase_branch: Vec::new(),
    })
    .expect("encode_proof");
    (height, curtime, chosen_bits, proof)
}

/// Rebuild a proof from the same coinbase with a modified header `nBits` (re-grinded).
fn regrind_proof_with_nbits(proof_bytes: &[u8], new_nbits: u32, leaf_target_bits: u32) -> Vec<u8> {
    let mut parts = safa::decode_proof(proof_bytes).unwrap();
    let merkle_root = parts.header[36..68].to_vec();
    let time = safa::read_uint32(&parts.header, 68);
    let target = safa::expand_token_target(leaf_target_bits).unwrap();
    parts.header = grind_header(
        0x2000_0000,
        &[0_u8; 32],
        &merkle_root,
        time,
        new_nbits,
        &target,
    );
    safa::encode_proof(&parts).unwrap()
}

/// Construct a raw claim transaction bypassing Rust builder guards so BCHN itself
/// enforces the rejected covenant rule.
#[allow(clippy::too_many_arguments)]
fn raw_claim_tx(
    covenant: &safa::Covenant,
    outpoint_txid: &[u8],
    outpoint_vout: u32,
    vault: &safa::Vault,
    payout: &[u8],
    split: Option<&safa::Split>,
    leaf_target_bits: u32,
    proof: &[u8],
    next_commitment: Vec<u8>,
    reward: u64,
    fee_sats: i64,
    locktime: u32,
    sequence: u32,
) -> String {
    let _ = safa::decode_proof(proof).unwrap();
    let preimage = match split {
        None => Vec::new(),
        Some(split) => safa::split_preimage(&safa::SplitCommitment {
            donation_bps: split.donation_bps,
            donation_hash: if split.donation_bps == 0 {
                vec![0; 32]
            } else {
                safa::hash256(&split.donation_locking_bytecode)
            },
            fee_bps: split.fee_bps,
            fee_hash: if split.fee_bps == 0 {
                vec![0; 32]
            } else {
                safa::hash256(&split.fee_locking_bytecode)
            },
        })
        .unwrap(),
    };
    let shares = match split {
        None => safa::Shares {
            miner: reward,
            donation: 0,
            fee: 0,
        },
        Some(split) => safa::split_shares(reward, split.donation_bps, split.fee_bps),
    };
    let mut share_outputs = Vec::new();
    if shares.miner > 0 {
        share_outputs.push(Output {
            locking_bytecode: payout.to_vec(),
            value_satoshis: safa::OUTPUT_SATS,
            token: Some(Token {
                category: vault.category.clone(),
                amount: shares.miner,
                nft: None,
            }),
        });
    }
    if let Some(split) = split {
        if shares.donation > 0 {
            share_outputs.push(Output {
                locking_bytecode: split.donation_locking_bytecode.clone(),
                value_satoshis: safa::OUTPUT_SATS,
                token: Some(Token {
                    category: vault.category.clone(),
                    amount: shares.donation,
                    nft: None,
                }),
            });
        }
        if shares.fee > 0 {
            share_outputs.push(Output {
                locking_bytecode: split.fee_locking_bytecode.clone(),
                value_satoshis: safa::OUTPUT_SATS,
                token: Some(Token {
                    category: vault.category.clone(),
                    amount: shares.fee,
                    nft: None,
                }),
            });
        }
    }
    let paid = share_outputs.len() as u64 * safa::OUTPUT_SATS;
    let vault_out_sats = (vault.value as i64 - fee_sats - paid as i64).max(0) as u64;
    let mut outputs = Vec::with_capacity(1 + share_outputs.len());
    outputs.push(Output {
        locking_bytecode: covenant.locking_bytecode.clone(),
        value_satoshis: vault_out_sats,
        token: Some(Token {
            category: vault.category.clone(),
            amount: vault.token_amount - reward,
            nft: Some(Nft {
                capability: NonFungibleTokenCapability::Mutable,
                commitment: next_commitment,
            }),
        }),
    });
    outputs.extend(share_outputs);
    let tx = TransactionCommon {
        version: 2,
        locktime,
        inputs: vec![Input {
            outpoint_transaction_hash: outpoint_txid.to_vec(),
            outpoint_index: outpoint_vout,
            sequence_number: sequence,
            unlocking_bytecode: safa::claim_unlocking_bytecode(
                covenant,
                &preimage,
                &safa::hash256(payout),
                leaf_target_bits,
                proof,
            )
            .unwrap(),
        }],
        outputs,
    };
    hex::encode(encode_transaction_bch(&tx))
}

fn find_exact_band_edge(
    parameters: &safa::NetworkParameters,
    bits_hint: u32,
    time: u32,
    height: u32,
    direction: i32,
) -> (u32, u32) {
    let mut bits = bits_hint;
    if direction < 0 {
        while !safa::asert_band_ok_for(parameters, bits, time, height).unwrap() {
            bits = bits.checked_add(1).unwrap();
        }
        while safa::asert_band_ok_for(parameters, bits.checked_sub(1).unwrap(), time, height)
            .unwrap()
        {
            bits -= 1;
        }
        (bits, bits - 1)
    } else {
        while !safa::asert_band_ok_for(parameters, bits, time, height).unwrap() {
            bits = bits.checked_sub(1).unwrap();
        }
        while safa::asert_band_ok_for(parameters, bits.checked_add(1).unwrap(), time, height)
            .unwrap()
        {
            bits += 1;
        }
        (bits, bits + 1)
    }
}

fn test_split() -> safa::Split {
    safa::Split {
        donation_bps: 100,
        donation_locking_bytecode: hex::decode(DONATION_SCRIPT).unwrap(),
        fee_bps: 50,
        fee_locking_bytecode: hex::decode(FEE_SCRIPT).unwrap(),
    }
}

fn default_claim_options(covenant: &safa::Covenant, proof: &[u8]) -> safa::ClaimBuildOptions {
    safa::ClaimBuildOptions {
        fee_sats: (covenant.fee_k + proof.len()) as u64,
        output_sats: safa::OUTPUT_SATS,
        min_vault_sats: safa::OUTPUT_SATS,
    }
}

fn run_exact_chipnet_suite(image: &str) {
    eprintln!("=== Running exact chipnet safa.cash suite on {image} ===");
    let node = BchnRegtest::start(image, &[]);
    let address: String = node.rpc("getnewaddress", vec![]);
    node.mine(105, &address);

    let covenant = safa::create_covenant("chipnet", 4, safa::Emission::BITCOIN_ON_FOUR_THREADS)
        .expect("chipnet covenant");
    assert_eq!(covenant.redeem_script.len(), 1_679);
    assert_eq!(covenant.fee_k, 2_264);
    let params = safa::network_parameters("chipnet").unwrap();
    let start_height = node.tip();

    let (genesis_txid, category_hex, vaults) = node.deploy_genesis(
        &covenant,
        &address,
        "0.081",
        2_000_000,
        start_height,
        GRIND_TARGET_BITS,
    );
    let genesis_bytes = hex::decode(&genesis_txid).unwrap();
    let payout = hex::decode(PAYOUT_SCRIPT_A).unwrap();
    let split = test_split();

    // 1. Real P2Pool coinbase claim on thread 0 with CLTV lock-height boundary checks.
    let (h0, _t0, leaf_bits0, proof0) = make_proof_for_p2pool_coinbase(
        &covenant,
        &params,
        &vaults[0],
        &payout,
        Some(&split),
        None,
        safa::POW_LIMIT_BITS,
        &node,
    );
    let opts0 = default_claim_options(&covenant, &proof0);
    let outpoint0 = safa::Outpoint {
        txid: genesis_bytes.clone(),
        vout: 0,
    };
    let valid_claim0 = safa::build_claim_for(
        &covenant,
        &params,
        &outpoint0,
        &vaults[0],
        &payout,
        Some(&split),
        Some(leaf_bits0),
        &proof0,
        opts0,
        Some(h0),
    )
    .expect("build claim 0");
    let valid_claim0_hex = hex::encode(encode_transaction_bch(&valid_claim0.transaction));

    // Lock height L - 1 rejected by CLTV script rule.
    let bad_lock_hex = raw_claim_tx(
        &covenant,
        &genesis_bytes,
        0,
        &vaults[0],
        &payout,
        Some(&split),
        leaf_bits0,
        &proof0,
        valid_claim0.plan.next_state.clone(),
        valid_claim0.plan.reward,
        opts0.fee_sats as i64,
        h0 - 1,
        0xffff_fffe,
    );
    node.assert_rejected(
        "lock_height L - 1",
        &bad_lock_hex,
        "Locktime requirement not satisfied",
    );

    // Final sequence disables CLTV.
    let bad_seq_hex = raw_claim_tx(
        &covenant,
        &genesis_bytes,
        0,
        &vaults[0],
        &payout,
        Some(&split),
        leaf_bits0,
        &proof0,
        valid_claim0.plan.next_state.clone(),
        valid_claim0.plan.reward,
        opts0.fee_sats as i64,
        h0,
        0xffff_ffff,
    );
    node.assert_rejected(
        "final sequence with CLTV",
        &bad_seq_hex,
        "Locktime requirement not satisfied",
    );

    // Wrong thread: spend thread-1 vault with thread-0's proof.
    let wrong_thread_hex = raw_claim_tx(
        &covenant,
        &genesis_bytes,
        1,
        &vaults[1],
        &payout,
        Some(&split),
        leaf_bits0,
        &proof0,
        valid_claim0.plan.next_state.clone(),
        valid_claim0.plan.reward,
        opts0.fee_sats as i64,
        h0,
        0xffff_fffe,
    );
    node.assert_rejected(
        "thread-0 proof on thread-1 vault",
        &wrong_thread_hex,
        "OP_EQUALVERIFY",
    );

    // Wrong thread byte in output commitment (0 -> 1).
    let mut bad_thread_state = valid_claim0.plan.next_state.clone();
    bad_thread_state[0] = 1;
    let bad_state_hex = raw_claim_tx(
        &covenant,
        &genesis_bytes,
        0,
        &vaults[0],
        &payout,
        Some(&split),
        leaf_bits0,
        &proof0,
        bad_thread_state,
        valid_claim0.plan.reward,
        opts0.fee_sats as i64,
        h0,
        0xffff_fffe,
    );
    node.assert_rejected(
        "changed thread byte in output state",
        &bad_state_hex,
        "OP_EQUALVERIFY",
    );

    // Valid claim at tip == h0 (next block is h0 + 1, so CLTV(h0) is final and succeeds).
    assert_eq!(node.tip(), h0);
    let claim0_txid = node.send_and_confirm(
        "claim 0 (real P2Pool coinbase)",
        &valid_claim0_hex,
        &address,
    );
    let v0_after = node.vault_from_chain(&covenant, &category_hex, &claim0_txid, 0, 0);
    assert_eq!(v0_after.token_amount, 525_000_000_000_000 - 5_000_000_000);
    assert_eq!(safa::decode_state(&v0_after.commitment).unwrap().height, h0);
    for (vout, expected_amount, expected_script) in [
        (1_u32, valid_claim0.plan.shares.miner, PAYOUT_SCRIPT_A),
        (2_u32, valid_claim0.plan.shares.donation, DONATION_SCRIPT),
        (3_u32, valid_claim0.plan.shares.fee, FEE_SCRIPT),
    ] {
        let out: Value = node.rpc(
            "gettxout",
            vec![json!(claim0_txid), json!(vout), json!(true)],
        );
        assert!(!out.is_null(), "split output {vout} missing");
        assert_eq!(
            out["scriptPubKey"]["hex"].as_str().unwrap(),
            expected_script
        );
        assert_eq!(out["tokenData"]["category"].as_str().unwrap(), category_hex);
        assert_eq!(
            out["tokenData"]["amount"].as_str().unwrap(),
            expected_amount.to_string()
        );
        assert!(out["tokenData"]["nft"].is_null());
    }

    // 2. Top-up boundaries on thread 1 (+0, -1, token -1 rejected; +1 accepted),
    //    then claim thread 1 using a proof built against its pre-top-up state.
    let (h1, _t1, leaf_bits1, proof1) = make_proof_for_p2pool_coinbase(
        &covenant,
        &params,
        &vaults[1],
        &payout,
        None,
        None,
        safa::POW_LIMIT_BITS,
        &node,
    );
    let bad_topup_zero = node.sign_top_up(
        &covenant,
        &category_hex,
        &genesis_txid,
        1,
        &vaults[1],
        0,
        0,
        &address,
    );
    node.assert_rejected("top-up +0 sat", &bad_topup_zero, "OP_VERIFY");
    let bad_topup_minus = node.sign_top_up(
        &covenant,
        &category_hex,
        &genesis_txid,
        1,
        &vaults[1],
        -1,
        0,
        &address,
    );
    node.assert_rejected("top-up -1 sat", &bad_topup_minus, "OP_VERIFY");
    let bad_topup_tok = node.sign_top_up(
        &covenant,
        &category_hex,
        &genesis_txid,
        1,
        &vaults[1],
        100,
        -1,
        &address,
    );
    node.assert_rejected("top-up -1 token", &bad_topup_tok, "OP_NUMEQUALVERIFY");

    let good_topup_hex = node.sign_top_up(
        &covenant,
        &category_hex,
        &genesis_txid,
        1,
        &vaults[1],
        1,
        0,
        &address,
    );
    let topup_txid = node.send_and_confirm("top-up +1 sat", &good_topup_hex, &address);
    let v1_topped = node.vault_from_chain(&covenant, &category_hex, &topup_txid, 0, 1);
    assert_eq!(v1_topped.value, vaults[1].value + 1);
    assert_eq!(v1_topped.commitment, vaults[1].commitment);

    // Proof built before top-up still claims the post-top-up outpoint.
    let opts1 = default_claim_options(&covenant, &proof1);
    let claim1 = safa::build_claim_for(
        &covenant,
        &params,
        &safa::Outpoint {
            txid: hex::decode(&topup_txid).unwrap(),
            vout: 0,
        },
        &v1_topped,
        &payout,
        None,
        Some(leaf_bits1),
        &proof1,
        opts1,
        Some(h1),
    )
    .expect("build claim 1 on topped-up outpoint");
    node.send_and_confirm(
        "claim 1 after +1 sat top-up",
        &hex::encode(encode_transaction_bch(&claim1.transaction)),
        &address,
    );

    // 3. Dry vault (1,000 sats) -> claim rejected -> top-up +20,000 sats -> claim accepted.
    let (dry_txid, dry_cat, dry_vaults) = node.deploy_genesis(
        &covenant,
        &address,
        "0.01",
        1_000,
        node.tip(),
        GRIND_TARGET_BITS,
    );
    let (hdry, _tdry, leaf_bits_dry, proof_dry) = make_proof_for_p2pool_coinbase(
        &covenant,
        &params,
        &dry_vaults[0],
        &payout,
        None,
        None,
        safa::POW_LIMIT_BITS,
        &node,
    );
    let dry_leaf = safa::claim_leaf_for(
        &covenant,
        &params,
        &dry_vaults[0],
        &payout,
        None,
        hdry,
        Some(leaf_bits_dry),
    )
    .unwrap();
    let dry_next_state = safa::encode_state(&safa::State {
        thread: 0,
        height: hdry,
        target_bits: dry_leaf.next_target_bits,
        switch_height: 332_450,
        ref_bits: None,
    })
    .unwrap();
    // Underpaying fee (only 200 sats from the 1,000-sat vault) fails BCHN relay policy.
    let dry_claim_hex = raw_claim_tx(
        &covenant,
        &hex::decode(&dry_txid).unwrap(),
        0,
        &dry_vaults[0],
        &payout,
        None,
        leaf_bits_dry,
        &proof_dry,
        dry_next_state,
        5_000_000_000,
        200,
        hdry,
        0xffff_fffe,
    );
    // Leaving 0 satoshis in output 0 after 200 sats of fee and 800 sats of share output fails dust policy.
    node.assert_rejected("dry vault zero-value output dust", &dry_claim_hex, "dust");

    let refill_hex = node.sign_top_up(
        &covenant,
        &dry_cat,
        &dry_txid,
        0,
        &dry_vaults[0],
        20_000,
        0,
        &address,
    );
    let refill_txid = node.send_and_confirm("dry vault top-up +20,000 sats", &refill_hex, &address);
    let dry_refilled = node.vault_from_chain(&covenant, &dry_cat, &refill_txid, 0, 0);
    let opts_dry = default_claim_options(&covenant, &proof_dry);
    let dry_claim_ok = safa::build_claim_for(
        &covenant,
        &params,
        &safa::Outpoint {
            txid: hex::decode(&refill_txid).unwrap(),
            vout: 0,
        },
        &dry_refilled,
        &payout,
        None,
        Some(leaf_bits_dry),
        &proof_dry,
        opts_dry,
        Some(hdry),
    )
    .expect("build dry claim after refill");
    node.send_and_confirm(
        "dry vault claim after top-up",
        &hex::encode(encode_transaction_bch(&dry_claim_ok.transaction)),
        &address,
    );

    // 4. Halving step (era 0 -> era 1 boundary): supply 1,000, first_reward 250, half 500.
    let small_emission = safa::Emission {
        supply_per_thread: 1_000,
        first_reward: 250,
    };
    let halving_cov =
        safa::create_covenant("chipnet", 2, small_emission).expect("halving covenant");
    let (h_gen_txid, h_cat, h_vaults) = node.deploy_genesis(
        &halving_cov,
        &address,
        "0.01",
        100_000,
        node.tip(),
        GRIND_TARGET_BITS,
    );

    // Claim 1: 1,000 -> 750 (era 0, reward 250).
    let (eh1, _et1, ebits1, ep1) = make_proof_for_p2pool_coinbase(
        &halving_cov,
        &params,
        &h_vaults[0],
        &payout,
        None,
        None,
        safa::POW_LIMIT_BITS,
        &node,
    );
    let ec1 = safa::build_claim_for(
        &halving_cov,
        &params,
        &safa::Outpoint {
            txid: hex::decode(&h_gen_txid).unwrap(),
            vout: 0,
        },
        &h_vaults[0],
        &payout,
        None,
        Some(ebits1),
        &ep1,
        default_claim_options(&halving_cov, &ep1),
        Some(eh1),
    )
    .unwrap();
    assert_eq!(ec1.plan.reward, 250);
    let ec1_txid = node.send_and_confirm(
        "halving claim 1 (1000->750)",
        &hex::encode(encode_transaction_bch(&ec1.transaction)),
        &address,
    );
    let hv1 = node.vault_from_chain(&halving_cov, &h_cat, &ec1_txid, 0, 0);
    assert_eq!(hv1.token_amount, 750);

    // Claim 2: 750 -> 500 (still era 0, lands exactly at tokens == half == 500).
    let (eh2, _et2, ebits2, ep2) = make_proof_for_p2pool_coinbase(
        &halving_cov,
        &params,
        &hv1,
        &payout,
        None,
        None,
        safa::POW_LIMIT_BITS,
        &node,
    );
    let ec2 = safa::build_claim_for(
        &halving_cov,
        &params,
        &safa::Outpoint {
            txid: hex::decode(&ec1_txid).unwrap(),
            vout: 0,
        },
        &hv1,
        &payout,
        None,
        Some(ebits2),
        &ep2,
        default_claim_options(&halving_cov, &ep2),
        Some(eh2),
    )
    .unwrap();
    assert_eq!(ec2.plan.reward, 250);
    let ec2_txid = node.send_and_confirm(
        "halving claim 2 (750->500)",
        &hex::encode(encode_transaction_bch(&ec2.transaction)),
        &address,
    );
    let hv2 = node.vault_from_chain(&halving_cov, &h_cat, &ec2_txid, 0, 0);
    assert_eq!(hv2.token_amount, 500);

    // Claim 3: trying era 0 reward (250) at tokens == 500 is rejected; era 1 (125) succeeds.
    let (eh3, _et3, ebits3, ep3) = make_proof_for_p2pool_coinbase(
        &halving_cov,
        &params,
        &hv2,
        &payout,
        None,
        None,
        safa::POW_LIMIT_BITS,
        &node,
    );
    let opts_ec3 = default_claim_options(&halving_cov, &ep3);
    let ec3 = safa::build_claim_for(
        &halving_cov,
        &params,
        &safa::Outpoint {
            txid: hex::decode(&ec2_txid).unwrap(),
            vout: 0,
        },
        &hv2,
        &payout,
        None,
        Some(ebits3),
        &ep3,
        opts_ec3,
        Some(eh3),
    )
    .unwrap();
    assert_eq!(ec3.plan.reward, 125);
    let bad_era_hex = raw_claim_tx(
        &halving_cov,
        &hex::decode(&ec2_txid).unwrap(),
        0,
        &hv2,
        &payout,
        None,
        ebits3,
        &ep3,
        ec3.plan.next_state.clone(),
        250,
        opts_ec3.fee_sats as i64,
        eh3,
        0xffff_fffe,
    );
    node.assert_rejected(
        "halving claim 3 with era-0 reward 250",
        &bad_era_hex,
        "OP_NUMEQUALVERIFY",
    );
    let ec3_txid = node.send_and_confirm(
        "halving claim 3 (500->375, era 1 reward 125)",
        &hex::encode(encode_transaction_bch(&ec3.transaction)),
        &address,
    );
    let hv3 = node.vault_from_chain(&halving_cov, &h_cat, &ec3_txid, 0, 0);
    assert_eq!(hv3.token_amount, 375);
}

#[test]
#[ignore = "requires Docker image bchn-test:29.2.0"]
fn chipnet_exact_covenant_on_bchn_29_2_0() {
    run_exact_chipnet_suite(BCHN_29_2_0);
}

#[test]
#[ignore = "requires Docker image bchn-mr2184-test:local"]
fn chipnet_exact_covenant_on_bchn_mr2184() {
    run_exact_chipnet_suite(BCHN_MR2184);
}

#[test]
#[ignore = "requires Docker image bchn-mr2184-test:local"]
fn asert_band_and_600_to_60_switch_on_bchn_mr2184() {
    eprintln!("=== Running ASERT band and 600->60 tick switch suite on {BCHN_MR2184} ===");
    let switch_arg = format!("-upgrade2027activationtime={SWITCH_ACTIVATION_TIME}");
    let node = BchnRegtest::start(BCHN_MR2184, &[&switch_arg]);
    let address: String = node.rpc("getnewaddress", vec![]);

    // Mine 115 pre-switch blocks at mocktime 1,699,990,000.
    node.rpc::<Value>("setmocktime", vec![json!(1_699_990_000)]);
    node.mine(115, &address);
    let anchor_height = 105_u32;
    let anchor_parent_time = node.header_by_height(anchor_height - 1)["time"]
        .as_u64()
        .unwrap() as u32;
    let anchor_bits = 0x1c0f_ffff_u32;

    // Advance mocktime past activation and find the exact switch block S_reg dynamically.
    node.rpc::<Value>("setmocktime", vec![json!(1_700_001_000)]);
    let mut s_reg = None;
    for _ in 0..20 {
        node.mine(1, &address);
        let tip = node.tip();
        let header = node.header_by_height(tip);
        if header["target_time"].as_u64() == Some(600)
            && header["next_target_time"].as_u64() == Some(60)
        {
            s_reg = Some(tip);
            break;
        }
    }
    let s_reg = s_reg.expect("failed to cross upgrade2027activationtime");
    let switch_header = node.header_by_height(s_reg);
    assert_eq!(
        switch_header["ticks"].as_u64().unwrap(),
        u64::from(s_reg) * 600
    );
    eprintln!("  [switch] S_reg={s_reg}, ticks={}", switch_header["ticks"]);

    let reg_params = safa::NetworkParameters {
        anchor_height,
        anchor_bits,
        anchor_parent_time,
        half_life: 172_800,
        allow_pow_limit: false,
        hard_divisor: 2,
        easy_numerator: 105,
        easy_denominator: 100,
        interval_switch: Some(safa::IntervalSwitch {
            height: s_reg,
            interval: 60,
        }),
        switch_activation_time: SWITCH_ACTIVATION_TIME,
        min_switch_height: anchor_height + 12,
        switch_interval: 60,
        pow_limit_override: None,
        cash_address_prefix: "bchreg",
    };
    let covenant = safa::create_covenant_for(
        "regtest",
        &reg_params,
        4,
        safa::Emission::BITCOIN_ON_FOUR_THREADS,
    )
    .expect("regtest covenant");
    let payout = hex::decode(PAYOUT_SCRIPT_A).unwrap();

    // Deploy genesis at state_height = s_reg - 1 so a claim at h = s_reg + 1 tests the crossing.
    let start_height = s_reg - 1;
    let (genesis_txid, _category_hex, vaults) = node.deploy_genesis_with_switch(
        &covenant,
        &address,
        "0.081",
        2_000_000,
        start_height,
        GRIND_TARGET_BITS,
        s_reg,
    );
    let genesis_bytes = hex::decode(&genesis_txid).unwrap();

    // Build a second real P2Pool coinbase block on the current tip (which is after S_reg,
    // so wait: let's build a real post-switch block right at tip+1!).
    // First, test pre-switch ASERT band edges using a synthetic coinbase proof at height = s_reg.
    let pre_height = s_reg;
    let pre_time = switch_header["time"].as_u64().unwrap() as u32;
    let pre_computed = safa::asert_target_for(&reg_params, pre_height, pre_time)
        .unwrap()
        .unwrap();
    let pre_hard_hint =
        safa::encode_token_target(&pre_computed.div_mod(&safa::BigInt::from_u64(2)).0).unwrap();
    let pre_easy_hint = safa::encode_token_target(
        &pre_computed
            .mul(&safa::BigInt::from_u64(105))
            .div_mod(&safa::BigInt::from_u64(100))
            .0,
    )
    .unwrap();
    let (pre_hard_in, pre_hard_out) =
        find_exact_band_edge(&reg_params, pre_hard_hint, pre_time, pre_height, -1);
    let (pre_easy_in, pre_easy_out) =
        find_exact_band_edge(&reg_params, pre_easy_hint, pre_time, pre_height, 1);
    eprintln!(
        "  [pre-switch band h={pre_height}] hard=({pre_hard_in:#x} in, {pre_hard_out:#x} out) easy=({pre_easy_in:#x} in, {pre_easy_out:#x} out)"
    );

    let pre_leaf = safa::claim_leaf_for(
        &covenant,
        &reg_params,
        &vaults[0],
        &payout,
        None,
        pre_height,
        None,
    )
    .unwrap();
    let pre_tree = safa::build_tree(&[safa::TreeLeaf {
        category: pre_leaf.leaf.category.clone(),
        hash: pre_leaf.leaf_hash.clone(),
    }])
    .unwrap();
    let pre_script_sig = [encode_bip34_height(pre_height), b"/P2Poolv2/pre/".to_vec()].concat();
    let mut pre_head = Vec::new();
    pre_head.extend_from_slice(&2_u32.to_le_bytes());
    pre_head.push(1);
    pre_head.extend_from_slice(&[0_u8; 32]);
    pre_head.extend_from_slice(&0xffff_ffff_u32.to_le_bytes());
    pre_head.push(pre_script_sig.len() as u8);
    pre_head.extend_from_slice(&pre_script_sig);
    pre_head.extend_from_slice(&0xffff_fffe_u32.to_le_bytes());
    pre_head.push(2);
    let mut pre_tail = Vec::new();
    pre_tail.extend_from_slice(&1_000_000_u64.to_le_bytes());
    pre_tail.push(payout.len() as u8);
    pre_tail.extend_from_slice(&payout);
    pre_tail.extend_from_slice(&pre_height.saturating_sub(1).to_le_bytes());
    let pre_out0 = safa::commitment_output(&pre_tree.root, pre_tree.height, pre_tree.salt);
    let pre_cb = [
        pre_head.as_slice(),
        pre_out0.as_slice(),
        pre_tail.as_slice(),
    ]
    .concat();
    let pre_merkle = safa::coinbase_merkle_root(&pre_cb, &[]);
    let pre_leaf_bits = pre_leaf.target_bits;
    let grind_target = safa::expand_token_target(pre_leaf_bits).unwrap();
    let pre_base_proof = safa::encode_proof(&safa::Proof {
        header: grind_header(
            0x2000_0000,
            &[0_u8; 32],
            &pre_merkle,
            pre_time,
            pre_hard_in,
            &grind_target,
        ),
        height: pre_tree.height,
        salt: pre_tree.salt,
        aux_branch: pre_tree.branches[0].clone(),
        head: pre_head,
        tail: pre_tail,
        coinbase_branch: Vec::new(),
    })
    .unwrap();
    let pre_next_state = safa::encode_state(&safa::State {
        thread: 0,
        height: pre_height,
        target_bits: pre_leaf.next_target_bits,
        switch_height: s_reg,
        ref_bits: None,
    })
    .unwrap();
    let pre_fee = (covenant.fee_k + pre_base_proof.len()) as i64;
    for (label, nbits, expect_ok) in [
        ("pre-switch hard edge IN", pre_hard_in, true),
        ("pre-switch hard edge OUT (-1)", pre_hard_out, false),
        ("pre-switch easy edge IN", pre_easy_in, true),
        ("pre-switch easy edge OUT (+1)", pre_easy_out, false),
        ("pre-switch powLimit refused", safa::POW_LIMIT_BITS, false),
    ] {
        let proof = regrind_proof_with_nbits(&pre_base_proof, nbits, pre_leaf_bits);
        let tx_hex = raw_claim_tx(
            &covenant,
            &genesis_bytes,
            0,
            &vaults[0],
            &payout,
            None,
            pre_leaf_bits,
            &proof,
            pre_next_state.clone(),
            5_000_000_000,
            pre_fee,
            pre_height,
            0xffff_fffe,
        );
        if expect_ok {
            node.test_accept(&tx_hex)
                .unwrap_or_else(|err| panic!("{label} rejected: {err}"));
            eprintln!("  [accept ok] {label}");
        } else {
            node.assert_rejected(label, &tx_hex, "OP_VERIFY");
        }
    }

    // Align the post-switch P2Pool block to tick offset 60 mod 600 so it waits nine extra blocks.
    while (node.header_by_height(node.tip())["ticks"].as_u64().unwrap() + 60) % 600 != 60 {
        node.mine(1, &address);
    }
    let post_state_height = node.tip();
    let (post_gen_txid, post_cat, post_vaults) = node.deploy_genesis_with_switch(
        &covenant,
        &address,
        "0.081",
        2_000_000,
        post_state_height,
        GRIND_TARGET_BITS,
        s_reg,
    );
    // Align again so the mined P2Pool block lands on tick offset 60 mod 600.
    while (node.header_by_height(node.tip())["ticks"].as_u64().unwrap() + 60) % 600 != 60 {
        node.mine(1, &address);
    }
    let post_state_h = node.tip();
    let h_post_expected = post_state_h + 1;
    let post_leaf_bits = safa::claim_target_bits(
        GRIND_TARGET_BITS,
        reg_params
            .tick_delta(post_state_height, h_post_expected)
            .unwrap(),
        4,
    )
    .unwrap();
    let post_computed_bits = {
        let cur_time = node.header_by_height(post_state_h)["time"]
            .as_u64()
            .unwrap() as u32;
        let c = safa::asert_target_for(&reg_params, h_post_expected, cur_time)
            .unwrap()
            .unwrap();
        let hint = safa::encode_token_target(&c).unwrap();
        let (inside, _) = find_exact_band_edge(&reg_params, hint, cur_time, h_post_expected, -1);
        inside
    };
    let (h_post, t_post, post_leaf_bits, proof_post) = make_proof_for_p2pool_coinbase(
        &covenant,
        &reg_params,
        &post_vaults[0],
        &payout,
        None,
        Some(post_leaf_bits),
        post_computed_bits,
        &node,
    );
    assert_eq!(h_post, h_post_expected);
    let h_post_header = node.header_by_height(h_post);
    assert_eq!(h_post_header["target_time"].as_u64(), Some(60));
    let h_post_ticks = h_post_header["ticks"].as_u64().unwrap();
    assert_eq!(h_post_ticks % 600, 60);
    let expected_lock = reg_params.lock_height(h_post);
    assert_eq!(expected_lock as u64, h_post_ticks.div_ceil(600));
    eprintln!(
        "  [post-switch block] h={h_post} ticks={h_post_ticks} lock_height={expected_lock} (first final block = {})",
        h_post + 10
    );

    // Post-switch ASERT band edges (both sides of hard/easy + wrong pre-switch 10x harder target).
    let post_computed = safa::asert_target_for(&reg_params, h_post, t_post)
        .unwrap()
        .unwrap();
    let post_hard_hint =
        safa::encode_token_target(&post_computed.div_mod(&safa::BigInt::from_u64(2)).0).unwrap();
    let post_easy_hint = safa::encode_token_target(
        &post_computed
            .mul(&safa::BigInt::from_u64(105))
            .div_mod(&safa::BigInt::from_u64(100))
            .0,
    )
    .unwrap();
    let (post_hard_in, post_hard_out) =
        find_exact_band_edge(&reg_params, post_hard_hint, t_post, h_post, -1);
    let (post_easy_in, post_easy_out) =
        find_exact_band_edge(&reg_params, post_easy_hint, t_post, h_post, 1);
    let wrong_ten_x_params = safa::NetworkParameters {
        interval_switch: None,
        ..reg_params.clone()
    };
    let wrong_ten_x_target = safa::asert_target_for(&wrong_ten_x_params, h_post, t_post)
        .unwrap()
        .unwrap();
    let wrong_ten_x_bits = safa::encode_token_target(&wrong_ten_x_target).unwrap();

    // Advance tip to h_post + 8 (next block is h_post + 9, ticks = lock * 600 -> NON-FINAL!).
    node.mine(8, &address);
    assert_eq!(node.tip(), h_post + 8);
    let post_claim = safa::build_claim_for(
        &covenant,
        &reg_params,
        &safa::Outpoint {
            txid: hex::decode(&post_gen_txid).unwrap(),
            vout: 0,
        },
        &post_vaults[0],
        &payout,
        None,
        Some(post_leaf_bits),
        &proof_post,
        default_claim_options(&covenant, &proof_post),
        Some(expected_lock),
    )
    .expect("build post-switch claim");
    let post_claim_hex = hex::encode(encode_transaction_bch(&post_claim.transaction));
    let non_final_reason = node.assert_rejected(
        "CHIP-2025-03 CLTV at h_post + 8 (next ticks == 600*L)",
        &post_claim_hex,
        "nonfinal",
    );
    let _ = non_final_reason;

    // Mine 1 more block -> tip is h_post + 9 (next block is h_post + 10, ticks = 600*L + 60 > 600*L -> FINAL!).
    node.mine(1, &address);
    assert_eq!(node.tip(), h_post + 9);
    let post_fee = (covenant.fee_k + proof_post.len()) as i64;
    for (label, nbits, expect_ok) in [
        ("post-switch hard edge IN", post_hard_in, true),
        ("post-switch hard edge OUT (-1)", post_hard_out, false),
        ("post-switch easy edge IN", post_easy_in, true),
        ("post-switch easy edge OUT (+1)", post_easy_out, false),
        (
            "post-switch pre-switch-formula 10x harder",
            wrong_ten_x_bits,
            false,
        ),
    ] {
        let proof = regrind_proof_with_nbits(&proof_post, nbits, post_leaf_bits);
        let tx_hex = raw_claim_tx(
            &covenant,
            &hex::decode(&post_gen_txid).unwrap(),
            0,
            &post_vaults[0],
            &payout,
            None,
            post_leaf_bits,
            &proof,
            post_claim.plan.next_state.clone(),
            5_000_000_000,
            post_fee,
            expected_lock,
            0xffff_fffe,
        );
        if expect_ok {
            node.test_accept(&tx_hex)
                .unwrap_or_else(|err| panic!("{label} rejected: {err}"));
            eprintln!("  [accept ok] {label}");
        } else {
            node.assert_rejected(label, &tx_hex, "OP_VERIFY");
        }
    }
    let mined_txid = node.send_and_confirm(
        "post-switch claim final at h_post + 9 (mined in +10)",
        &post_claim_hex,
        &address,
    );
    let mined_vault = node.vault_from_chain(&covenant, &post_cat, &mined_txid, 0, 0);
    assert_eq!(
        safa::decode_state(&mined_vault.commitment).unwrap().height,
        h_post
    );

    // SplitCap-ASERT 60-tick easing check: a block-counted target (dt = 600 per block instead of 60)
    // is strictly easier than the covenant's tick-counted target and is rejected by BCHN.
    let ease_state_h = node.tip();
    let (ease_gen_txid, _ease_cat, ease_vaults) = node.deploy_genesis_with_switch(
        &covenant,
        &address,
        "0.081",
        2_000_000,
        ease_state_h,
        0x2000_ffff,
        s_reg,
    );
    let ease_next_h = node.tip() + 1;
    let tick_dt = reg_params.tick_delta(ease_state_h, ease_next_h).unwrap();
    let block_dt = u64::from(ease_next_h - ease_state_h) * 600;
    assert!(block_dt > tick_dt);
    let tick_bits = safa::claim_target_bits(0x2000_ffff, tick_dt, 4).unwrap();
    let block_bits = safa::claim_target_bits(0x2000_ffff, block_dt, 4).unwrap();
    assert!(
        safa::expand_token_target(block_bits)
            .unwrap()
            .cmp(&safa::expand_token_target(tick_bits).unwrap())
            .is_gt()
    );
    let ease_nbits = {
        let cur_time = node.header_by_height(node.tip())["time"].as_u64().unwrap() as u32;
        let c = safa::asert_target_for(&reg_params, ease_next_h, cur_time)
            .unwrap()
            .unwrap();
        let hint = safa::encode_token_target(&c).unwrap();
        let (inside, _) = find_exact_band_edge(&reg_params, hint, cur_time, ease_next_h, -1);
        inside
    };
    let (eh, _et, _, eproof) = make_proof_for_p2pool_coinbase(
        &covenant,
        &reg_params,
        &ease_vaults[0],
        &payout,
        None,
        Some(tick_bits),
        ease_nbits,
        &node,
    );
    let ease_claim = safa::build_claim_for(
        &covenant,
        &reg_params,
        &safa::Outpoint {
            txid: hex::decode(&ease_gen_txid).unwrap(),
            vout: 0,
        },
        &ease_vaults[0],
        &payout,
        None,
        Some(tick_bits),
        &eproof,
        default_claim_options(&covenant, &eproof),
        Some(reg_params.lock_height(eh)),
    )
    .unwrap();
    let wrong_ease_hex = raw_claim_tx(
        &covenant,
        &hex::decode(&ease_gen_txid).unwrap(),
        0,
        &ease_vaults[0],
        &payout,
        None,
        block_bits,
        &eproof,
        ease_claim.plan.next_state.clone(),
        5_000_000_000,
        (covenant.fee_k + eproof.len()) as i64,
        reg_params.lock_height(eh),
        0xffff_fffe,
    );
    // Wait until tip makes lock_height final, then prove block-counted fails and tick-counted passes.
    while (node.header_by_height(node.tip())["ticks"].as_u64().unwrap() + 60)
        <= u64::from(reg_params.lock_height(eh)) * 600
    {
        node.mine(1, &address);
    }
    // Rejected at safa.cash line 493 (leaf_bits <= claim_bits) before the leaf hash check.
    node.assert_rejected(
        "SplitCap-ASERT block-counted dt target",
        &wrong_ease_hex,
        "OP_VERIFY",
    );
    node.send_and_confirm(
        "SplitCap-ASERT tick-counted dt target",
        &hex::encode(encode_transaction_bch(&ease_claim.transaction)),
        &address,
    );
}

/// P2SH20(OP_TRUE) locking bytecode: standard on BCHN and needs no signature.
fn p2sh_op_true_locking() -> Vec<u8> {
    let digest = libauth::hash160(&[0x51], None);
    let mut script = Vec::with_capacity(23);
    script.extend_from_slice(&[0xa9, 0x14]);
    script.extend_from_slice(&digest);
    script.push(0x87);
    script
}

fn send_batch(node: &BchnRegtest, txs: &[String]) {
    for chunk in txs.chunks(32) {
        node.rt.block_on(async {
            let mut set = tokio::task::JoinSet::new();
            for tx_hex in chunk {
                let client = node.client.clone();
                let owned = tx_hex.clone();
                set.spawn(async move {
                    let _: String = client
                        .request("sendrawtransaction", vec![json!(owned)])
                        .await
                        .expect("broadcast load tx");
                });
            }
            while let Some(res) = set.join_next().await {
                res.expect("broadcast task");
            }
        });
    }
}

#[test]
#[ignore = "requires Docker image bchn-test:29.2.0"]
fn claimer_mainnet_scale_large_mempool_and_full_blocks() {
    const BG_TX_COUNT: usize = 2_100;
    const OUTPUTS_PER_BG_TX: usize = 70;
    eprintln!(
        "=== Running mainnet-scale claimer test ({BG_TX_COUNT} mempool txs, >=4 MB block) ==="
    );
    let node = BchnRegtest::start(BCHN_29_2_0, &["-blockmaxsize=8000000", "-maxmempool=300"]);
    let address: String = node.rpc("getnewaddress", vec![]);
    node.mine(105, &address);

    let covenant = safa::create_covenant("chipnet", 4, safa::Emission::BITCOIN_ON_FOUR_THREADS)
        .expect("chipnet covenant");
    let (genesis_txid, category_hex, vaults) = node.deploy_genesis(
        &covenant,
        &address,
        "0.081",
        2_000_000,
        node.tip(),
        GRIND_TARGET_BITS,
    );
    // Prepare both top-up funding UTXOs before filling the mempool.
    let (fund1_txid, fund1_sats, fund1_script) = node.make_funding_vout0(&address, "0.01");
    let (fund2_txid, fund2_sats, fund2_script) = node.make_funding_vout0(&address, "0.01");
    let gen_height = node.tip();

    // Fund one P2SH20(OP_TRUE) output and fan it out into BG_TX_COUNT confirmed outputs.
    let (fan_fund_txid, fan_fund_sats, fan_fund_script) = node.make_funding_vout0(&address, "1.2");
    let op_true_lock = p2sh_op_true_locking();
    let per_output_sats: u64 = 50_000;
    let fan_fee: u64 = 100_000;
    let mut fan_outputs = Vec::with_capacity(BG_TX_COUNT + 1);
    for _ in 0..BG_TX_COUNT {
        fan_outputs.push(Output {
            locking_bytecode: op_true_lock.clone(),
            value_satoshis: per_output_sats,
            token: None,
        });
    }
    fan_outputs.push(Output {
        locking_bytecode: fan_fund_script.clone(),
        value_satoshis: fan_fund_sats - per_output_sats * BG_TX_COUNT as u64 - fan_fee,
        token: None,
    });
    let fan_tx = TransactionCommon {
        version: 2,
        locktime: 0,
        inputs: vec![Input {
            outpoint_transaction_hash: hex::decode(&fan_fund_txid).unwrap(),
            outpoint_index: 0,
            sequence_number: 0xffff_ffff,
            unlocking_bytecode: Vec::new(),
        }],
        outputs: fan_outputs,
    };
    let fan_signed: Value = node.rpc(
        "signrawtransactionwithwallet",
        vec![
            json!(hex::encode(encode_transaction_bch(&fan_tx))),
            json!([{
                "txid": fan_fund_txid,
                "vout": 0,
                "scriptPubKey": hex::encode(&fan_fund_script),
                "amount": sats_to_bch_json(fan_fund_sats),
            }]),
        ],
    );
    assert_eq!(fan_signed["complete"], true);
    let fan_txid = node.send_and_confirm(
        "fan-out 2,100 OP_TRUE UTXOs",
        fan_signed["hex"].as_str().unwrap(),
        &address,
    );
    let fan_txid_bytes = hex::decode(&fan_txid).unwrap();

    // Build BG_TX_COUNT standard ~2.3 KB transactions (70 P2SH20(OP_TRUE) outputs of 600 sats).
    let bg_outputs: Vec<Output> = (0..OUTPUTS_PER_BG_TX)
        .map(|_| Output {
            locking_bytecode: op_true_lock.clone(),
            value_satoshis: 600,
            token: None,
        })
        .collect();
    let bg_txs: Vec<String> = (0..BG_TX_COUNT)
        .map(|index| {
            let tx = TransactionCommon {
                version: 2,
                locktime: 0,
                inputs: vec![Input {
                    outpoint_transaction_hash: fan_txid_bytes.clone(),
                    outpoint_index: index as u32,
                    sequence_number: 0xffff_ffff,
                    unlocking_bytecode: encode_data_push(&[0x51]),
                }],
                outputs: bg_outputs.clone(),
            };
            hex::encode(encode_transaction_bch(&tx))
        })
        .collect();
    send_batch(&node, &bg_txs);
    let mempool_info: Value = node.rpc("getmempoolinfo", vec![]);
    let mempool_size = mempool_info["size"].as_u64().unwrap();
    assert!(mempool_size >= BG_TX_COUNT as u64);
    let tip = node.tip();
    eprintln!("  [mempool ready] size={mempool_size} txs, tip={tip}");

    let dir = tempfile::tempdir().unwrap();
    // 1. Baseline old mempool scan (getrawmempool + sequential verbose getrawtransaction)
    //    vs new claimer warm-cache scan against 2,100 background txs.
    let old_mp_start = Instant::now();
    let mp_txids: Vec<String> = node.rpc("getrawmempool", vec![]);
    let mut old_mp_bytes = 0_usize;
    for txid in &mp_txids {
        let verbose: Value = node.rpc("getrawtransaction", vec![json!(txid), json!(true)]);
        old_mp_bytes += serde_json::to_vec(&verbose).unwrap().len();
    }
    let old_mp_ms = old_mp_start.elapsed().as_secs_f64() * 1000.0;
    eprintln!(
        "  [baseline mempool verbose scan] {} txs in {:.1} ms ({} bytes JSON)",
        mp_txids.len(),
        old_mp_ms,
        old_mp_bytes
    );

    // Measure new cache: cold pass 1 scans all 2,100; warm pass 2 fetches 0 txs!
    let phantom = safa::claimer::config::VaultPoint {
        txid: "aa".repeat(32),
        vout: 0,
    };
    let mut warm_journal =
        safa::claimer::files::Journal::load(&dir.path().join("warm.json"), &phantom).unwrap();
    warm_journal.thread = Some(0);
    warm_journal.scan_height = Some(tip);
    let mut warm_cache = safa::claimer::chain::ChainScanCache::default();
    let cold_start = Instant::now();
    let cold_res = node
        .rt
        .block_on(safa::claimer::chain::follow_vault_rpc(
            &node.client,
            &covenant,
            &category_hex,
            &mut warm_journal,
            &mut warm_cache,
            tip,
        ))
        .unwrap();
    assert!(cold_res.vault.is_none());
    let cold_ms = cold_start.elapsed().as_secs_f64() * 1000.0;
    eprintln!(
        "  [new mempool cold scan] {:.1} ms, raw_tx_calls={}, raw_tx_bytes={}, block_calls={}",
        cold_ms,
        warm_cache.stats.raw_tx_calls,
        warm_cache.stats.raw_tx_bytes,
        warm_cache.stats.block_calls
    );
    assert_eq!(warm_cache.stats.raw_tx_calls, mempool_size);

    warm_cache.reset_stats();
    let warm_start = Instant::now();
    let warm_res = node
        .rt
        .block_on(safa::claimer::chain::follow_vault_rpc(
            &node.client,
            &covenant,
            &category_hex,
            &mut warm_journal,
            &mut warm_cache,
            tip,
        ))
        .unwrap();
    assert!(warm_res.vault.is_none());
    let warm_ms = warm_start.elapsed().as_secs_f64() * 1000.0;
    eprintln!(
        "  [new mempool warm poll] {:.1} ms, raw_tx_calls={}, raw_tx_bytes={}, block_calls={}",
        warm_ms,
        warm_cache.stats.raw_tx_calls,
        warm_cache.stats.raw_tx_bytes,
        warm_cache.stats.block_calls
    );
    assert_eq!(warm_cache.stats.raw_tx_calls, 0);
    assert_eq!(warm_cache.stats.block_calls, 0);

    // 2. Broadcast unconfirmed top-up #1 then chained unconfirmed top-up #2 and prove
    //    O(1) getmempoolentry.spentby following without scanning the 2,100-tx mempool.
    let topup1_hex = node.sign_top_up_with_funding(
        &covenant,
        &category_hex,
        &genesis_txid,
        0,
        &vaults[0],
        10_000,
        0,
        &fund1_txid,
        fund1_sats,
        &fund1_script,
    );
    let topup1_txid: String = node.rpc("sendrawtransaction", vec![json!(topup1_hex)]);
    let v0_after_1 = safa::Vault {
        value: vaults[0].value + 10_000,
        ..vaults[0].clone()
    };
    let topup2_hex = node.sign_top_up_with_funding(
        &covenant,
        &category_hex,
        &topup1_txid,
        0,
        &v0_after_1,
        10_000,
        0,
        &fund2_txid,
        fund2_sats,
        &fund2_script,
    );
    let topup2_txid: String = node.rpc("sendrawtransaction", vec![json!(topup2_hex)]);

    let chained_start_point = safa::claimer::config::VaultPoint {
        txid: topup1_txid.clone(),
        vout: 0,
    };
    let mut chained_journal =
        safa::claimer::files::Journal::load(&dir.path().join("chain.json"), &chained_start_point)
            .unwrap();
    chained_journal.thread = Some(0);
    chained_journal.scan_height = Some(tip);
    let mut chained_cache = safa::claimer::chain::ChainScanCache::default();
    let chained_start = Instant::now();
    let chained_followed = node
        .rt
        .block_on(safa::claimer::chain::follow_vault_rpc(
            &node.client,
            &covenant,
            &category_hex,
            &mut chained_journal,
            &mut chained_cache,
            tip,
        ))
        .unwrap();
    let chained_ms = chained_start.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(chained_journal.vault.txid, topup2_txid);
    assert_eq!(
        chained_followed.vault.unwrap().value,
        vaults[0].value + 20_000
    );
    assert_eq!(chained_cache.stats.mempool_list_calls, 0);
    assert_eq!(chained_cache.stats.block_calls, 0);
    assert_eq!(chained_cache.stats.mempool_entry_calls, 1);
    assert_eq!(chained_cache.stats.raw_tx_calls, 1);
    eprintln!(
        "  [chained unconfirmed O(1) spentby] {:.2} ms, entry_calls={}, raw_tx_calls={}, list_calls={}, block_calls={}",
        chained_ms,
        chained_cache.stats.mempool_entry_calls,
        chained_cache.stats.raw_tx_calls,
        chained_cache.stats.mempool_list_calls,
        chained_cache.stats.block_calls
    );

    // 3. Mine all 2,100 ~2.1 KB txs + top-up #1 + top-up #2 into ONE >=4 MB block.
    let full_block_hash = node.mine(1, &address).pop().unwrap();
    let full_height = node.tip();
    let full_header: Value = node.rpc("getblockheader", vec![json!(full_block_hash), json!(true)]);
    let full_ntx = full_header["nTx"].as_u64().unwrap();
    assert!(full_ntx >= (BG_TX_COUNT + 2) as u64);

    // Baseline: verbose getblock(hash, 2)
    let old_blk_start = Instant::now();
    let verbose_block: Value = node.rpc("getblock", vec![json!(full_block_hash), json!(2)]);
    let verbose_bytes = serde_json::to_vec(&verbose_block).unwrap().len();
    let old_blk_ms = old_blk_start.elapsed().as_secs_f64() * 1000.0;
    drop(verbose_block);

    // New: raw binary getblock(hash, 0) following BOTH vault hops in the single full block.
    let gen_point = safa::claimer::config::VaultPoint {
        txid: genesis_txid.clone(),
        vout: 0,
    };
    let mut blk_journal =
        safa::claimer::files::Journal::load(&dir.path().join("block.json"), &gen_point).unwrap();
    blk_journal.thread = Some(0);
    blk_journal.scan_height = Some(full_height.max(gen_height));
    let mut blk_cache = safa::claimer::chain::ChainScanCache::default();
    let new_blk_start = Instant::now();
    let blk_followed = node
        .rt
        .block_on(safa::claimer::chain::follow_vault_rpc(
            &node.client,
            &covenant,
            &category_hex,
            &mut blk_journal,
            &mut blk_cache,
            full_height,
        ))
        .unwrap();
    let new_blk_ms = new_blk_start.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(blk_journal.vault.txid, topup2_txid);
    assert_eq!(blk_followed.transactions, vec![topup1_txid, topup2_txid]);
    assert_eq!(blk_followed.vault.unwrap().value, vaults[0].value + 20_000);
    assert_eq!(blk_cache.stats.block_calls, 1);
    assert_eq!(blk_cache.stats.mempool_list_calls, 0);
    assert!(blk_cache.stats.block_bytes >= 4_000_000);
    eprintln!(
        "  [full block h={full_height} nTx={full_ntx} raw={} B ({:.2} MB)] verbose getblock(2): {:.1} ms ({} B JSON) | new raw follow (2 hops): {:.1} ms (block_calls={}, mempool_list_calls={})",
        blk_cache.stats.block_bytes,
        blk_cache.stats.block_bytes as f64 / 1_000_000.0,
        old_blk_ms,
        verbose_bytes,
        new_blk_ms,
        blk_cache.stats.block_calls,
        blk_cache.stats.mempool_list_calls
    );
}

#[allow(clippy::too_many_arguments)]
fn sign_activate_switch_tx(
    node: &BchnRegtest,
    covenant: &safa::Covenant,
    category_hex: &str,
    vault_txid: &str,
    vault_vout: u32,
    vault: &safa::Vault,
    fund_txid: &str,
    fund_sats: u64,
    fund_script: &[u8],
    headers: &[u8],
    switch_height: u32,
    locktime: u32,
) -> String {
    let mut next_state = vault.commitment.clone();
    next_state[12..16].copy_from_slice(&switch_height.to_le_bytes());
    let fee = 4_000_u64;
    let unlocking = safa::activate_switch_unlocking_bytecode(covenant, headers)
        .expect("activate_switch_unlocking_bytecode");
    let tx = TransactionCommon {
        version: 2,
        locktime,
        inputs: vec![
            Input {
                outpoint_transaction_hash: hex::decode(vault_txid).unwrap(),
                outpoint_index: vault_vout,
                sequence_number: 0xffff_fffe,
                unlocking_bytecode: unlocking.clone(),
            },
            Input {
                outpoint_transaction_hash: hex::decode(fund_txid).unwrap(),
                outpoint_index: 0,
                sequence_number: 0xffff_ffff,
                unlocking_bytecode: Vec::new(),
            },
        ],
        outputs: vec![
            Output {
                locking_bytecode: covenant.locking_bytecode.clone(),
                value_satoshis: vault.value,
                token: Some(Token {
                    category: hex::decode(category_hex).unwrap(),
                    amount: vault.token_amount,
                    nft: Some(Nft {
                        capability: NonFungibleTokenCapability::Mutable,
                        commitment: next_state,
                    }),
                }),
            },
            Output {
                locking_bytecode: fund_script.to_vec(),
                value_satoshis: fund_sats - fee,
                token: None,
            },
        ],
    };
    let unsigned_hex = hex::encode(encode_transaction_bch(&tx));
    let signed: Value = node.rpc(
        "signrawtransactionwithwallet",
        vec![
            json!(unsigned_hex),
            json!([
                {
                    "txid": vault_txid,
                    "vout": vault_vout,
                    "scriptPubKey": hex::encode(&covenant.locking_bytecode),
                    "amount": sats_to_bch_json(vault.value),
                    "tokenData": {
                        "category": category_hex,
                        "amount": vault.token_amount.to_string(),
                        "nft": {
                            "capability": "mutable",
                            "commitment": hex::encode(&vault.commitment),
                        }
                    }
                },
                {
                    "txid": fund_txid,
                    "vout": 0,
                    "scriptPubKey": hex::encode(fund_script),
                    "amount": sats_to_bch_json(fund_sats),
                }
            ]),
        ],
    );
    // Input 0 belongs to the covenant, so signrawtransactionwithwallet signs input 1 only.
    let mut decoded =
        decode_transaction_bch(&hex::decode(signed["hex"].as_str().unwrap()).unwrap()).unwrap();
    assert!(!decoded.inputs[1].unlocking_bytecode.is_empty());
    decoded.inputs[0].unlocking_bytecode = unlocking;
    hex::encode(encode_transaction_bch(&decoded))
}

#[test]
#[ignore = "requires Docker image bchn-mr2184-test:local"]
fn activate_switch_on_bchn_mr2184() {
    eprintln!("=== Running Option 2 activate_switch suite on {BCHN_MR2184} ===");
    let switch_arg = format!("-upgrade2027activationtime={SWITCH_ACTIVATION_TIME}");
    let node = BchnRegtest::start(BCHN_MR2184, &[&switch_arg]);
    let address: String = node.rpc("getnewaddress", vec![]);

    // Mine pre-switch blocks at mocktime below SWITCH_ACTIVATION_TIME.
    node.rpc::<Value>("setmocktime", vec![json!(1_699_990_000)]);
    node.mine(115, &address);
    let anchor_height = 105_u32;
    let anchor_parent_time = node.header_by_height(anchor_height - 1)["time"]
        .as_u64()
        .unwrap() as u32;
    let reg_params = safa::NetworkParameters {
        anchor_height,
        anchor_bits: 0x207f_ffff,
        anchor_parent_time,
        half_life: 172_800,
        allow_pow_limit: false,
        hard_divisor: 2,
        easy_numerator: 105,
        easy_denominator: 100,
        interval_switch: None,
        switch_activation_time: SWITCH_ACTIVATION_TIME,
        min_switch_height: anchor_height + 12,
        switch_interval: 60,
        pow_limit_override: Some(safa::max_token_target()),
        cash_address_prefix: "bchreg",
    };
    let covenant = safa::create_covenant_for(
        "regtest",
        &reg_params,
        4,
        safa::Emission::BITCOIN_ON_FOUR_THREADS,
    )
    .expect("option 2 regtest covenant");
    let payout = hex::decode(PAYOUT_SCRIPT_A).unwrap();
    let start_height = node.tip();
    let (genesis_txid, category_hex, vaults) = node.deploy_genesis_with_switch(
        &covenant,
        &address,
        "0.081",
        2_000_000,
        start_height,
        GRIND_TARGET_BITS,
        0,
    );
    let (fund_txid, fund_sats, fund_script) = node.make_funding_vout0(&address, "0.02");
    let (fund2_txid, fund2_sats, fund2_script) = node.make_funding_vout0(&address, "0.02");
    assert_eq!(
        safa::decode_state(&vaults[0].commitment)
            .unwrap()
            .switch_height,
        0
    );

    // Pre-switch claim on a block before the switch (S_reg - 1).
    let (h_before, _t_before, _lb_before, proof_before) = make_proof_for_p2pool_coinbase(
        &covenant,
        &reg_params,
        &vaults[0],
        &payout,
        None,
        None,
        0x207f_ffff,
        &node,
    );
    let claim_before = safa::build_claim_for(
        &covenant,
        &reg_params,
        &safa::Outpoint {
            txid: hex::decode(&genesis_txid).unwrap(),
            vout: 0,
        },
        &vaults[0],
        &payout,
        None,
        None,
        &proof_before,
        default_claim_options(&covenant, &proof_before),
        None,
    )
    .expect("build pre-switch claim");
    let before_txid = node.send_and_confirm(
        "pre-switch claim before S_reg",
        &hex::encode(encode_transaction_bch(&claim_before.transaction)),
        &address,
    );
    let vault_before = node.vault_from_chain(&covenant, &category_hex, &before_txid, 0, 0);
    assert_eq!(
        safa::decode_state(&vault_before.commitment).unwrap().height,
        h_before
    );
    assert_eq!(
        safa::decode_state(&vault_before.commitment)
            .unwrap()
            .switch_height,
        0
    );

    // Cross SWITCH_ACTIVATION_TIME and mine the switch block S_reg itself via a P2Pool coinbase.
    node.rpc::<Value>("setmocktime", vec![json!(1_700_001_000)]);
    let mut s_reg = None;
    let mut v0_txid = before_txid.clone();
    let mut v0 = vault_before.clone();
    for _ in 0..20 {
        let next_h = node.tip() + 1;
        let header_prev = node.header_by_height(next_h - 1);
        if header_prev["next_target_time"].as_u64() == Some(60) {
            panic!("crossed switch before claiming S_reg");
        }
        // Check if next block reaches MTP >= SWITCH_ACTIVATION_TIME by mining a real P2Pool block on v0.
        let (h_cur, _t_cur, _lb_cur, proof_cur) = make_proof_for_p2pool_coinbase(
            &covenant,
            &reg_params,
            &v0,
            &payout,
            None,
            None,
            0x207f_ffff,
            &node,
        );
        assert_eq!(h_cur, next_h);
        let cur_hdr = node.header_by_height(h_cur);
        if cur_hdr["target_time"].as_u64() == Some(600)
            && cur_hdr["next_target_time"].as_u64() == Some(60)
        {
            // Claim block S_reg itself so state_height == S_reg before activate_switch runs.
            let claim_s = safa::build_claim_for(
                &covenant,
                &reg_params,
                &safa::Outpoint {
                    txid: hex::decode(&v0_txid).unwrap(),
                    vout: 0,
                },
                &v0,
                &payout,
                None,
                None,
                &proof_cur,
                default_claim_options(&covenant, &proof_cur),
                None,
            )
            .expect("build claim on S_reg");
            v0_txid = node.send_and_confirm(
                "claim on switch block S_reg (state_height == S_reg)",
                &hex::encode(encode_transaction_bch(&claim_s.transaction)),
                &address,
            );
            v0 = node.vault_from_chain(&covenant, &category_hex, &v0_txid, 0, 0);
            s_reg = Some(h_cur);
            break;
        }
    }
    let s_reg = s_reg.expect("failed to cross upgrade2027activationtime");
    assert_eq!(safa::decode_state(&v0.commitment).unwrap().height, s_reg);
    assert_eq!(safa::decode_state(&v0.commitment).unwrap().switch_height, 0);
    eprintln!("  [switch] S_reg={s_reg}, state_height==S_reg, switch_height==0");

    // Fetch 12 real unmodified 80-byte headers for S_reg - 11 ..= S_reg.
    let mut headers = Vec::with_capacity(safa::SWITCH_PROOF_BYTES);
    for h in (s_reg - 11)..=s_reg {
        headers.extend_from_slice(&node.raw_header_by_height(h));
    }
    safa::validate_switch_headers(&reg_params, &headers, s_reg)
        .expect("real unmodified headers pass validate_switch_headers");

    // Before activation, a claim at S_reg + 2 locked to the 60-tick lock_height (S_reg + 1)
    // must be rejected because unpinned switch_height == 0 demands lock_height == S_reg + 2.
    // Advance tip to S_reg + 10 so lock_height S_reg + 1 is final in BCHN
    // (next block ticks > 600 * (S_reg + 1)), ensuring rejection comes from safa.cash CLTV.
    while node.tip() < s_reg + 10 {
        node.mine(1, &address);
    }
    let h_pre_post = s_reg + 2;
    let t_pre_post = node.header_by_height(h_pre_post)["time"].as_u64().unwrap() as u32;
    let pre_post_lock = reg_params.lock_height_with_switch(h_pre_post, s_reg);
    assert_eq!(pre_post_lock, s_reg + 1);
    let pre_post_leaf =
        safa::claim_leaf_for(&covenant, &reg_params, &v0, &payout, None, h_pre_post, None).unwrap();
    let pre_post_tree = safa::build_tree(&[safa::TreeLeaf {
        category: pre_post_leaf.leaf.category.clone(),
        hash: pre_post_leaf.leaf_hash.clone(),
    }])
    .unwrap();
    let pre_post_script_sig = [
        encode_bip34_height(h_pre_post),
        b"/P2Poolv2/prepost/".to_vec(),
    ]
    .concat();
    let mut pre_post_head = Vec::new();
    pre_post_head.extend_from_slice(&2_u32.to_le_bytes());
    pre_post_head.push(1);
    pre_post_head.extend_from_slice(&[0_u8; 32]);
    pre_post_head.extend_from_slice(&0xffff_ffff_u32.to_le_bytes());
    pre_post_head.push(pre_post_script_sig.len() as u8);
    pre_post_head.extend_from_slice(&pre_post_script_sig);
    pre_post_head.extend_from_slice(&0xffff_fffe_u32.to_le_bytes());
    pre_post_head.push(2);
    let mut pre_post_tail = Vec::new();
    pre_post_tail.extend_from_slice(&1_000_000_u64.to_le_bytes());
    pre_post_tail.push(payout.len() as u8);
    pre_post_tail.extend_from_slice(&payout);
    pre_post_tail.extend_from_slice(&(h_pre_post - 1).to_le_bytes());
    let pre_post_out0 = safa::commitment_output(
        &pre_post_tree.root,
        pre_post_tree.height,
        pre_post_tree.salt,
    );
    let pre_post_cb = [
        pre_post_head.as_slice(),
        pre_post_out0.as_slice(),
        pre_post_tail.as_slice(),
    ]
    .concat();
    let pre_post_merkle = safa::coinbase_merkle_root(&pre_post_cb, &[]);
    let pre_post_proof = safa::encode_proof(&safa::Proof {
        header: grind_header(
            0x2000_0000,
            &[0_u8; 32],
            &pre_post_merkle,
            t_pre_post,
            0x207f_ffff,
            &safa::expand_token_target(pre_post_leaf.target_bits).unwrap(),
        ),
        height: pre_post_tree.height,
        salt: pre_post_tree.salt,
        aux_branch: pre_post_tree.branches[0].clone(),
        head: pre_post_head,
        tail: pre_post_tail,
        coinbase_branch: Vec::new(),
    })
    .unwrap();
    let pre_post_next = safa::encode_state(&safa::State {
        thread: 0,
        height: h_pre_post,
        target_bits: pre_post_leaf.next_target_bits,
        switch_height: 0,
        ref_bits: None,
    })
    .unwrap();
    let pre_post_hex = raw_claim_tx(
        &covenant,
        &hex::decode(&v0_txid).unwrap(),
        0,
        &v0,
        &payout,
        None,
        pre_post_leaf.target_bits,
        &pre_post_proof,
        pre_post_next,
        5_000_000_000,
        (covenant.fee_k + pre_post_proof.len()) as i64,
        pre_post_lock,
        0xffff_fffe,
    );
    node.assert_rejected(
        "post-switch tick-locked claim before activate_switch",
        &pre_post_hex,
        "Locktime requirement not satisfied",
    );

    // Premature activate_switch with locktime T + 14,400 is still non-final while MTP <= T + 14,400.
    let unlock_time = SWITCH_ACTIVATION_TIME + safa::SWITCH_CONFIRM_SECONDS;
    let activate_hex = sign_activate_switch_tx(
        &node,
        &covenant,
        &category_hex,
        &v0_txid,
        0,
        &v0,
        &fund_txid,
        fund_sats,
        &fund_script,
        &headers,
        s_reg,
        unlock_time,
    );
    node.assert_rejected(
        "activate_switch premature while MTP <= T + 14,400",
        &activate_hex,
        "nonfinal",
    );

    // Advance mocktime past T + 14,400 and mine until MTP > T + 14,400.
    node.rpc::<Value>("setmocktime", vec![json!(unlock_time + 10)]);
    while node.header_by_height(node.tip())["mediantime"]
        .as_u64()
        .unwrap()
        <= u64::from(unlock_time)
    {
        node.mine(1, &address);
    }

    // locktime T + 14,399 is final in BCHN consensus now, so rejection comes from safa.cash CLTV.
    let early_lock_hex = sign_activate_switch_tx(
        &node,
        &covenant,
        &category_hex,
        &v0_txid,
        0,
        &v0,
        &fund_txid,
        fund_sats,
        &fund_script,
        &headers,
        s_reg,
        unlock_time - 1,
    );
    node.assert_rejected(
        "activate_switch locktime T + 14,399",
        &early_lock_hex,
        "Locktime requirement not satisfied",
    );

    // Future header timestamp above T + 86,400 with valid PoW is rejected by Function 25.
    let mut bad_future = headers.clone();
    bad_future[11 * 80 + 68..11 * 80 + 72].copy_from_slice(
        &(SWITCH_ACTIVATION_TIME + safa::SWITCH_MAX_FUTURE_SECONDS + 1).to_le_bytes(),
    );
    let limit = safa::max_token_target();
    let mut future_nonce = 0_u32;
    loop {
        bad_future[11 * 80 + 76..11 * 80 + 80].copy_from_slice(&future_nonce.to_le_bytes());
        if safa::BigInt::from_bytes_le(&safa::hash256(&bad_future[11 * 80..12 * 80]))
            .cmp(&limit)
            .is_le()
        {
            break;
        }
        future_nonce = future_nonce
            .checked_add(1)
            .expect("bad_future grind budget");
    }
    let bad_future_hex = sign_activate_switch_tx(
        &node,
        &covenant,
        &category_hex,
        &v0_txid,
        0,
        &v0,
        &fund_txid,
        fund_sats,
        &fund_script,
        &bad_future,
        s_reg,
        unlock_time,
    );
    node.assert_rejected(
        "activate_switch future header (H_11.time = T + 86,401)",
        &bad_future_hex,
        "OP_VERIFY",
    );

    let mut bad_mtp = headers.clone();
    bad_mtp[11 * 80 + 68..11 * 80 + 72]
        .copy_from_slice(&(SWITCH_ACTIVATION_TIME - 1).to_le_bytes());
    let mut nonce = 0_u32;
    loop {
        bad_mtp[11 * 80 + 76..11 * 80 + 80].copy_from_slice(&nonce.to_le_bytes());
        if safa::BigInt::from_bytes_le(&safa::hash256(&bad_mtp[11 * 80..12 * 80]))
            .cmp(&limit)
            .is_le()
        {
            break;
        }
        nonce = nonce.checked_add(1).expect("bad_mtp grind budget");
    }
    let bad_mtp_hex = sign_activate_switch_tx(
        &node,
        &covenant,
        &category_hex,
        &v0_txid,
        0,
        &v0,
        &fund_txid,
        fund_sats,
        &fund_script,
        &bad_mtp,
        s_reg,
        unlock_time,
    );
    node.assert_rejected(
        "activate_switch bad MTP (H_11.time = T - 1)",
        &bad_mtp_hex,
        "OP_VERIFY",
    );

    let mut bad_link = headers.clone();
    bad_link[80 + 4] ^= 0x01;
    let bad_link_hex = sign_activate_switch_tx(
        &node,
        &covenant,
        &category_hex,
        &v0_txid,
        0,
        &v0,
        &fund_txid,
        fund_sats,
        &fund_script,
        &bad_link,
        s_reg,
        unlock_time,
    );
    node.assert_rejected(
        "activate_switch broken prevBlockHash",
        &bad_link_hex,
        "OP_EQUALVERIFY",
    );

    let mut bad_pow = headers.clone();
    let mut bad_nonce = 0_u32;
    loop {
        bad_pow[11 * 80 + 76..11 * 80 + 80].copy_from_slice(&bad_nonce.to_le_bytes());
        if safa::BigInt::from_bytes_le(&safa::hash256(&bad_pow[11 * 80..12 * 80]))
            .cmp(&limit)
            .is_gt()
        {
            break;
        }
        bad_nonce = bad_nonce.checked_add(1).expect("bad_pow grind budget");
    }
    let bad_pow_hex = sign_activate_switch_tx(
        &node,
        &covenant,
        &category_hex,
        &v0_txid,
        0,
        &v0,
        &fund_txid,
        fund_sats,
        &fund_script,
        &bad_pow,
        s_reg,
        unlock_time,
    );
    node.assert_rejected("activate_switch failed PoW", &bad_pow_hex, "OP_VERIFY");

    let act_txid = node.send_and_confirm(
        "activate_switch with 12 real unmodified headers after MTP > T + 14,400",
        &activate_hex,
        &address,
    );
    let v0_active = node.vault_from_chain(&covenant, &category_hex, &act_txid, 0, 0);
    let active_state = safa::decode_state(&v0_active.commitment).unwrap();
    assert_eq!(active_state.switch_height, s_reg);
    assert_eq!(active_state.height, s_reg);

    // Repeat activation is refused (in_switch != 0). Use s_reg + 1 so out_c != in_c
    // and dispatch enters activate_switch rather than Top-up.
    let repeat_hex = sign_activate_switch_tx(
        &node,
        &covenant,
        &category_hex,
        &act_txid,
        0,
        &v0_active,
        &fund2_txid,
        fund2_sats,
        &fund2_script,
        &headers,
        s_reg + 1,
        unlock_time,
    );
    node.assert_rejected("repeat activate_switch", &repeat_hex, "OP_EQUALVERIFY");

    // Post-switch 1-minute P2Pool coinbase claim on activated vault succeeds and confirms!
    let (h_after, _t_after, _lb_after, proof_after) = make_proof_for_p2pool_coinbase(
        &covenant,
        &reg_params,
        &v0_active,
        &payout,
        None,
        None,
        0x207f_ffff,
        &node,
    );
    let claim_after = safa::build_claim_for(
        &covenant,
        &reg_params,
        &safa::Outpoint {
            txid: hex::decode(&act_txid).unwrap(),
            vout: 0,
        },
        &v0_active,
        &payout,
        None,
        None,
        &proof_after,
        default_claim_options(&covenant, &proof_after),
        None,
    )
    .expect("build post-switch claim after activation");
    assert_eq!(
        claim_after.transaction.locktime,
        reg_params.lock_height_with_switch(h_after, s_reg)
    );
    assert!(claim_after.transaction.locktime < h_after);
    // Advance until the post-switch tick lock is final (at most 10 one-minute blocks).
    while (node.header_by_height(node.tip())["ticks"].as_u64().unwrap() + 60)
        <= u64::from(claim_after.transaction.locktime) * 600
    {
        node.mine(1, &address);
    }
    let after_txid = node.send_and_confirm(
        "post-switch 1-minute claim after activate_switch",
        &hex::encode(encode_transaction_bch(&claim_after.transaction)),
        &address,
    );
    let v0_final = node.vault_from_chain(&covenant, &category_hex, &after_txid, 0, 0);
    let final_state = safa::decode_state(&v0_final.commitment).unwrap();
    assert_eq!(final_state.height, h_after);
    assert_eq!(final_state.switch_height, s_reg);
}
