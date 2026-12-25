// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::cluster::{
    ClusterConfig, ClusterEndpoints, NodeRole, RegtestCluster, bitcoind_args, find_bitcoind,
    pick_free_port, read_cookie, rpc_call, stop_child, wait_dsproof, wait_for_rpc,
    wait_mempool_has, wait_peers, wait_tip_sync,
};
use super::cost_bar::{CostBarOptions, compute_table, format_table};
use super::experiments::{ensure, run_all};
use super::report::{ExperimentRecord, LabReport};
use super::tx::{
    DATA_BYTES, LabKey, NextBlock, anyone_can_spend_script, bad_unlock, build_block, burn_script,
    coinbase_tx, data_output, dust_tx, next_block_from_header, oversized_tx, refused_data_tx,
    template_on,
};
use super::{Cli, LabCommand, run_cli};
use bitcoin::consensus::encode::{Decodable, Encodable, deserialize_hex, serialize, serialize_hex};
use bitcoin::hashes::Hash;
use bitcoin::p2p::message::{NetworkMessage, RawNetworkMessage};
use bitcoin::p2p::message_network::VersionMessage;
use bitcoin::p2p::{Address as P2pAddress, Magic, ServiceFlags};
use bitcoin::{
    Amount, Block, BlockHash, CompactTarget, Network, OutPoint, Transaction, TxOut, Txid,
};
use bitcoindrpc::BitcoinRpcConfig;
use hex::ToHex as _;
use p2poolv2_lib::config::BitcoinCashNetwork;
use p2poolv2_lib::out_of_band::proof::DEFAULT_PROOF_MESSAGE;
use p2poolv2_lib::out_of_band::proposal::ctor_key;
use p2poolv2_lib::out_of_band::rules::SIGHASH_UTXOS;
use p2poolv2_lib::stratum::node_p2p_listener::network_magic;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

struct MockNodeState {
    chain: Vec<Block>,
    blocks: HashMap<BlockHash, Block>,
    mempool: HashMap<Txid, Transaction>,
    dsproofs: HashMap<Txid, String>,
}

impl MockNodeState {
    fn new() -> Self {
        let genesis_header = bitcoin::block::Header {
            version: bitcoin::block::Version::from_consensus(1),
            prev_blockhash: BlockHash::all_zeros(),
            merkle_root: bitcoin::TxMerkleNode::all_zeros(),
            time: 1_296_688_602,
            bits: CompactTarget::from_consensus(0x207f_ffff),
            nonce: 0,
        };
        let genesis = Block {
            header: genesis_header,
            txdata: Vec::new(),
        };
        let hash = genesis.block_hash();
        let mut blocks = HashMap::new();
        blocks.insert(hash, genesis.clone());
        Self {
            chain: vec![genesis],
            blocks,
            mempool: HashMap::new(),
            dsproofs: HashMap::new(),
        }
    }

    fn tip_hash(&self) -> BlockHash {
        self.chain.last().expect("genesis").block_hash()
    }

    fn height_of(&self, hash: BlockHash) -> Option<usize> {
        self.chain
            .iter()
            .position(|block| block.block_hash() == hash)
    }

    fn confirmations(&self, hash: BlockHash) -> i64 {
        match self.height_of(hash) {
            Some(index) => (self.chain.len() - index) as i64,
            None => -1,
        }
    }

    fn utxo(&self, outpoint: OutPoint, include_mempool: bool) -> Option<(TxOut, i64)> {
        if include_mempool
            && self.mempool.values().any(|tx| {
                tx.input
                    .iter()
                    .any(|input| input.previous_output == outpoint)
            })
        {
            return None;
        }
        let mut found: Option<(TxOut, i64)> = None;
        for (height, block) in self.chain.iter().enumerate() {
            for tx in &block.txdata {
                if tx.compute_txid() == outpoint.txid
                    && let Some(output) = tx.output.get(outpoint.vout as usize)
                {
                    if output.script_pubkey.is_op_return() {
                        return None;
                    }
                    found = Some((output.clone(), (self.chain.len() - height) as i64));
                }
                if tx
                    .input
                    .iter()
                    .any(|input| input.previous_output == outpoint)
                {
                    found = None;
                }
            }
        }
        if found.is_none() && include_mempool {
            for tx in self.mempool.values() {
                if tx.compute_txid() == outpoint.txid
                    && let Some(output) = tx.output.get(outpoint.vout as usize)
                    && !output.script_pubkey.is_op_return()
                {
                    found = Some((output.clone(), 0));
                }
            }
        }
        found
    }

    fn is_non_standard(tx: &Transaction) -> bool {
        if serialize(tx).len() > 100_000 {
            return true;
        }
        for output in &tx.output {
            if output.script_pubkey.is_op_return() && output.script_pubkey.len() > 223 {
                return true;
            }
            if !output.script_pubkey.is_op_return() && output.value.to_sat() < 540 {
                return true;
            }
        }
        false
    }

    fn handle_rpc(&mut self, method: &str, params: &Value) -> Result<Value, Value> {
        match method {
            "getblockchaininfo" => Ok(json!({ "chain": "regtest" })),
            "getnetworkinfo" => Ok(json!({ "subversion": "/Bitcoin Cash Node:29.2.0(mock)/" })),
            "getpeerinfo" => Ok(json!([
                { "version": 70016 },
                { "version": 70016 }
            ])),
            "getbestblockhash" => Ok(json!(self.tip_hash().to_string())),
            "getblockheader" => {
                let hash = BlockHash::from_str(params[0].as_str().unwrap()).unwrap();
                let block = self.blocks.get(&hash).unwrap();
                let height = self.height_of(hash).unwrap_or(0);
                let mut answer = json!({
                    "hash": hash.to_string(),
                    "confirmations": self.confirmations(hash),
                    "height": height,
                    "time": block.header.time,
                    "bits": format!("{:08x}", block.header.bits.to_consensus()),
                });
                if height > 0 {
                    answer["previousblockhash"] = json!(block.header.prev_blockhash.to_string());
                }
                Ok(answer)
            }
            "getblock" => {
                let hash = BlockHash::from_str(params[0].as_str().unwrap()).unwrap();
                let verbosity = params.get(1).and_then(Value::as_u64).unwrap_or(1);
                let block = self.blocks.get(&hash).unwrap();
                if verbosity == 0 {
                    return Ok(json!(serialize_hex(block)));
                }
                let height = self.height_of(hash).unwrap_or(0);
                let txids: Vec<String> = block
                    .txdata
                    .iter()
                    .map(|tx| tx.compute_txid().to_string())
                    .collect();
                let mut answer = json!({
                    "hash": hash.to_string(),
                    "confirmations": self.confirmations(hash),
                    "height": height,
                    "tx": txids,
                    "time": block.header.time,
                    "bits": format!("{:08x}", block.header.bits.to_consensus()),
                });
                if height > 0 {
                    answer["previousblockhash"] = json!(block.header.prev_blockhash.to_string());
                }
                Ok(answer)
            }
            "gettxout" => {
                let txid = Txid::from_str(params[0].as_str().unwrap()).unwrap();
                let vout = params[1].as_u64().unwrap() as u32;
                let include_mempool = params.get(2).and_then(Value::as_bool).unwrap_or(true);
                match self.utxo(OutPoint::new(txid, vout), include_mempool) {
                    Some((output, confirmations)) => Ok(json!({
                        "value": output.value.to_sat() as f64 / 100_000_000.0,
                        "confirmations": confirmations,
                        "scriptPubKey": { "hex": output.script_pubkey.to_hex_string() },
                    })),
                    None => Ok(Value::Null),
                }
            }
            "getrawmempool" => {
                let list: Vec<String> = self.mempool.keys().map(ToString::to_string).collect();
                Ok(json!(list))
            }
            "sendrawtransaction" => {
                let tx: Transaction = deserialize_hex(params[0].as_str().unwrap()).unwrap();
                if Self::is_non_standard(&tx) {
                    return Err(json!({ "code": -26, "message": "non-standard" }));
                }
                let spent: HashSet<OutPoint> = self
                    .mempool
                    .values()
                    .flat_map(|existing| existing.input.iter().map(|input| input.previous_output))
                    .collect();
                for input in &tx.input {
                    if spent.contains(&input.previous_output) {
                        return Err(json!({ "code": -26, "message": "txn-mempool-conflict" }));
                    }
                }
                let txid = tx.compute_txid();
                self.mempool.insert(txid, tx);
                Ok(json!(txid.to_string()))
            }
            "getblocktemplate" => {
                let proposal_hex = params[0]["data"].as_str().unwrap();
                let block: Block = deserialize_hex(proposal_hex).unwrap();
                let tip_height = self.chain.len() as u64;
                let subsidy = (50 * 100_000_000u64) >> (tip_height / 150);
                let mut available = subsidy;
                let mut inside_outputs: HashMap<OutPoint, u64> = HashMap::new();
                // Pre-index all block transaction outputs because CTOR may place
                // a child before its parent.
                for tx in block.txdata.iter().skip(1) {
                    let txid = tx.compute_txid();
                    for (vout, output) in tx.output.iter().enumerate() {
                        inside_outputs
                            .insert(OutPoint::new(txid, vout as u32), output.value.to_sat());
                    }
                }
                for tx in block.txdata.iter().skip(1) {
                    for input in &tx.input {
                        if input.script_sig == bad_unlock() {
                            return Ok(json!("blk-bad-inputs"));
                        }
                        if let Some((coin, _)) = self.utxo(input.previous_output, false) {
                            available += coin.value.to_sat();
                        } else if let Some(val) = inside_outputs.get(&input.previous_output) {
                            available += *val;
                        } else {
                            return Ok(json!("blk-bad-inputs"));
                        }
                    }
                    let out_sum: u64 = tx.output.iter().map(|output| output.value.to_sat()).sum();
                    if out_sum > available {
                        return Ok(json!("bad-txns-in-belowout"));
                    }
                    available -= out_sum;
                }
                let coinbase_val: u64 = block.txdata[0]
                    .output
                    .iter()
                    .map(|output| output.value.to_sat())
                    .sum();
                if coinbase_val > available {
                    return Ok(json!("bad-cb-amount"));
                }
                Ok(Value::Null)
            }
            "submitblock" => {
                let block: Block = deserialize_hex(params[0].as_str().unwrap()).unwrap();
                let hash = block.block_hash();
                let parent = block.header.prev_blockhash;
                self.blocks.insert(hash, block.clone());
                if parent == self.tip_hash() {
                    for tx in &block.txdata {
                        self.mempool.remove(&tx.compute_txid());
                    }
                    self.chain.push(block);
                    return Ok(Value::Null);
                }
                let mut branch = vec![block];
                let mut cursor = parent;
                while self.height_of(cursor).is_none() {
                    let prev_block = self.blocks.get(&cursor).unwrap().clone();
                    cursor = prev_block.header.prev_blockhash;
                    branch.push(prev_block);
                }
                let fork_height = self.height_of(cursor).unwrap();
                if fork_height + 1 + branch.len() > self.chain.len() {
                    self.chain.truncate(fork_height + 1);
                    branch.reverse();
                    for entry in branch {
                        for tx in &entry.txdata {
                            self.mempool.remove(&tx.compute_txid());
                        }
                        self.chain.push(entry);
                    }
                    Ok(Value::Null)
                } else {
                    Ok(json!("inconclusive"))
                }
            }
            "getdsproof" => {
                let txid = Txid::from_str(params[0].as_str().unwrap()).unwrap();
                match self.dsproofs.get(&txid) {
                    Some(hex) => Ok(json!({ "txid": txid.to_string(), "hex": hex })),
                    None => Ok(Value::Null),
                }
            }
            "getdsproofscore" => {
                let txid = Txid::from_str(params[0].as_str().unwrap()).unwrap();
                let score = if self.dsproofs.contains_key(&txid) {
                    0.0
                } else {
                    1.0
                };
                Ok(json!(score))
            }
            _ => Err(json!({ "code": -32601, "message": format!("unknown method {method}") })),
        }
    }
}

async fn spawn_mock_rpc(state: Arc<Mutex<MockNodeState>>) -> BitcoinRpcConfig {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let state = Arc::clone(&state);
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let head_end = loop {
                    if let Some(pos) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
                        break pos + 4;
                    }
                    let read = stream.read(&mut chunk).await.unwrap_or(0);
                    if read == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..read]);
                };
                let content_len = String::from_utf8_lossy(&buf[..head_end])
                    .lines()
                    .find_map(|line| {
                        let (key, val) = line.split_once(':')?;
                        key.trim()
                            .eq_ignore_ascii_case("content-length")
                            .then(|| val.trim().parse::<usize>().ok())?
                    })
                    .unwrap_or(0);
                while buf.len() < head_end + content_len {
                    let read = stream.read(&mut chunk).await.unwrap_or(0);
                    if read == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..read]);
                }
                let body: Value =
                    serde_json::from_slice(&buf[head_end..head_end + content_len]).unwrap();
                let method = body["method"].as_str().unwrap_or_default();
                let id = body["id"].clone();
                let reply = match state.lock().unwrap().handle_rpc(method, &body["params"]) {
                    Ok(result) => json!({ "result": result, "error": Value::Null, "id": id }),
                    Err(error) => json!({ "result": Value::Null, "error": error, "id": id }),
                };
                let encoded = serde_json::to_vec(&reply).unwrap();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    encoded.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.write_all(&encoded).await;
            });
        }
    });
    BitcoinRpcConfig {
        url: format!("http://{addr}"),
        username: String::new(),
        password: String::new(),
    }
}

fn write_p2p_msg(stream: &mut Vec<u8>, magic: Magic, message: NetworkMessage) {
    let raw = RawNetworkMessage::new(magic, message);
    raw.consensus_encode(stream).unwrap();
}

async fn read_p2p_msg(stream: &mut TcpStream, magic: Magic) -> Option<NetworkMessage> {
    let mut header = [0u8; 24];
    stream.read_exact(&mut header).await.ok()?;
    let len = u32::from_le_bytes(header[16..20].try_into().unwrap()) as usize;
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload).await.ok()?;
    let mut full = Vec::with_capacity(24 + len);
    full.extend_from_slice(&header);
    full.extend_from_slice(&payload);
    let mut cursor = std::io::Cursor::new(full);
    let raw = RawNetworkMessage::consensus_decode(&mut cursor).ok()?;
    if raw.magic() != &magic {
        return None;
    }
    Some(raw.into_payload())
}

async fn spawn_mock_p2p(state: Arc<Mutex<MockNodeState>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let magic = network_magic(Some(BitcoinCashNetwork::Regtest), Network::Regtest);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let state = Arc::clone(&state);
            tokio::spawn(async move {
                let Some(NetworkMessage::Version(_)) = read_p2p_msg(&mut stream, magic).await
                else {
                    return;
                };
                let peer_addr = P2pAddress::new(
                    &SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
                    ServiceFlags::NONE,
                );
                let version = VersionMessage::new(
                    ServiceFlags::NONE,
                    0,
                    peer_addr.clone(),
                    peer_addr,
                    1,
                    "/mock:0/".to_string(),
                    0,
                );
                let mut out = Vec::new();
                write_p2p_msg(&mut out, magic, NetworkMessage::Version(version));
                write_p2p_msg(&mut out, magic, NetworkMessage::Verack);
                if stream.write_all(&out).await.is_err() {
                    return;
                }
                while let Some(msg) = read_p2p_msg(&mut stream, magic).await {
                    match msg {
                        NetworkMessage::Unknown { command, payload }
                            if command.as_ref() == DEFAULT_PROOF_MESSAGE =>
                        {
                            let coin =
                                OutPoint::consensus_decode(&mut std::io::Cursor::new(&payload))
                                    .unwrap();
                            let hex = payload.encode_hex::<String>();
                            let mut guard = state.lock().unwrap();
                            let matching: Vec<Txid> = guard
                                .mempool
                                .iter()
                                .filter(|(_, tx)| {
                                    tx.input.iter().any(|input| input.previous_output == coin)
                                })
                                .map(|(txid, _)| *txid)
                                .collect();
                            for txid in matching {
                                guard.dsproofs.insert(txid, hex.clone());
                            }
                        }
                        NetworkMessage::Ping(nonce) => {
                            let mut pong = Vec::new();
                            write_p2p_msg(&mut pong, magic, NetworkMessage::Pong(nonce));
                            let _ = stream.write_all(&pong).await;
                        }
                        _ => {}
                    }
                }
            });
        }
    });
    addr.to_string()
}

#[test]
fn cost_bar_matches_one_minute_scaling_and_formats_table() {
    let table = compute_table(&CostBarOptions::default());
    assert_eq!(table.reward_10m_sat, 312_500_000);
    assert_eq!(table.reward_1m_sat, 31_250_000);
    assert_eq!(table.rows.len(), 5);
    assert!((table.sat_per_ms_at_risk - 520.833).abs() < 0.1);
    let megabyte = &table.rows[4];
    assert!(megabyte.orphan_chance_1m_pct > megabyte.orphan_chance_10m_pct * 9.0);
    assert!(megabyte.envelope_bar_1m_sat >= megabyte.bar_1m_sat * 2 - 1);
    assert!(megabyte.linear_overcharge_1m_pct > 0.0);

    let busy = compute_table(&CostBarOptions {
        extra_fees_bch: 5.0,
        ..CostBarOptions::default()
    });
    assert!((busy.sat_per_ms_at_risk - 1354.166).abs() < 0.1);
    let text = format_table(&busy);
    assert!(text.contains("Cost bar: 10-min reward"));
    assert!(text.contains("1 MB worst-case"));
}

#[test]
fn tx_builders_produce_expected_sizes_and_signatures() {
    let key = LabKey::generate();
    let coin = OutPoint::new(Txid::all_zeros(), 0);
    let data = refused_data_tx(coin, 10_000_000, 1_000_000);
    assert!(serialize(&data).len() > DATA_BYTES);
    let dust = dust_tx(coin, 10_000_000, 1_000_000);
    assert_eq!(dust.output[0].value, Amount::from_sat(1));
    let oversized = oversized_tx(coin, 100_000_000, 10_000_000);
    assert!(serialize(&oversized).len() > 100_000);

    let signed_std = key.sign_p2pkh(data.clone(), 10_000_000);
    assert!(signed_std.input[0].script_sig.len() > 90);
    let signed_utxos = key.sign_p2pkh_sighash_utxos(data, 10_000_000);
    let first_push = match signed_utxos.input[0]
        .script_sig
        .instructions()
        .next()
        .unwrap()
    {
        Ok(bitcoin::script::Instruction::PushBytes(bytes)) => bytes.as_bytes().to_vec(),
        other => panic!("expected push bytes, got {other:?}"),
    };
    assert_eq!(*first_push.last().unwrap() & SIGHASH_UTXOS, SIGHASH_UTXOS);

    let next = next_block_from_header(
        &json!(BlockHash::all_zeros().to_string()),
        &json!({
            "height": 0,
            "time": 1_700_000_000,
            "bits": "207fffff"
        }),
        0,
    );
    let clamped = next_block_from_header(
        &json!(BlockHash::all_zeros().to_string()),
        &json!({
            "height": 0,
            "time": 1_296_688_602,
            "bits": "207fffff"
        }),
        1_700_000_000,
    );
    assert_eq!(clamped.time, 1_700_000_000);
    assert_eq!((next.ticks, next.interval), (600, 600));
    let tpl = template_on(&next);
    assert_eq!(tpl.height, 1);
    assert!(tpl.transactions.is_empty());
    let cb = coinbase_tx(
        next.height,
        vec![TxOut {
            value: Amount::from_sat(next.coinbase_value),
            script_pubkey: burn_script(),
        }],
        "test",
    );
    let blk = build_block(&next, cb, Vec::new());
    assert!(blk.header.validate_pow(blk.header.target()).is_ok());
    assert_ne!(anyone_can_spend_script(), burn_script());
}

/// The subsidy follows the node's ticks, one step either side of a halving,
/// and a one-minute block earns a tenth of a ten-minute one.
#[test]
fn next_block_takes_ticks_and_interval_from_the_node() {
    let tip = json!(BlockHash::all_zeros().to_string());
    let next = |height: u64, ticks: Option<i64>, interval: Option<i64>| {
        let mut header = json!({ "height": height, "time": 1_700_000_000, "bits": "207fffff" });
        if let Some(ticks) = ticks {
            header["ticks"] = json!(ticks);
        }
        if let Some(interval) = interval {
            header["next_target_time"] = json!(interval);
        }
        next_block_from_header(&tip, &header, 0)
    };
    assert_eq!(next(148, None, None).coinbase_value, 5_000_000_000);
    assert_eq!(next(149, None, None).coinbase_value, 2_500_000_000);

    let before = next(1_490, Some(89_880), Some(60));
    assert_eq!((before.ticks, before.coinbase_value), (89_940, 500_000_000));
    let after = next(1_491, Some(89_940), Some(60));
    assert_eq!((after.ticks, after.coinbase_value), (90_000, 250_000_000));
    let following = before.following(BlockHash::all_zeros());
    assert_eq!(
        NextBlock {
            time: after.time,
            ..following
        },
        NextBlock {
            height: 1_492,
            ..after
        }
    );
}

/// A block lists its transactions in canonical order however they are given,
/// as a node refuses any other.
#[test]
fn build_block_puts_transactions_in_canonical_order() {
    let next = next_block_from_header(
        &json!(BlockHash::all_zeros().to_string()),
        &json!({ "height": 0, "time": 1_700_000_000, "bits": "207fffff" }),
        0,
    );
    let one = refused_data_tx(OutPoint::new(Txid::all_zeros(), 0), 10_000_000, 1_000);
    let other = refused_data_tx(OutPoint::new(Txid::all_zeros(), 1), 10_000_000, 1_000);
    let blocks = [vec![one.clone(), other.clone()], vec![other, one]].map(|transactions| {
        let coinbase = coinbase_tx(next.height, vec![data_output()], "order");
        build_block(&next, coinbase, transactions)
    });
    assert_eq!(blocks[0], blocks[1]);
    let keys: Vec<_> = blocks[0].txdata[1..]
        .iter()
        .map(|transaction| ctor_key(&transaction.compute_txid()))
        .collect();
    assert!(keys[0] < keys[1]);
}

#[test]
fn report_formats_and_writes_json() {
    let mut metrics = BTreeMap::new();
    metrics.insert("check_ms".to_string(), json!(4));
    let report = LabReport {
        node_version: "/Bitcoin Cash Node:29.2.0/".to_string(),
        upgrade_2027: false,
        block_interval_secs: 600,
        experiments: vec![
            ExperimentRecord::passed("first", 12, metrics, "ok"),
            ExperimentRecord::failed("second", 3, "boom"),
        ],
    };
    assert!(!report.all_passed());
    assert_eq!(report.passed_count(), 1);
    let table = report.format_table();
    assert!(table.contains("PASS"));
    assert!(table.contains("FAIL"));
    assert!(table.contains("check_ms: 4"));

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nested").join("report.json");
    report.write_json(&path).unwrap();
    let parsed: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(parsed["experiments"].as_array().unwrap().len(), 2);
}

#[test]
fn cluster_helpers_handle_args_cookies_and_binary_lookup() {
    assert_eq!(NodeRole::Builder.name(), "builder");
    assert_eq!(NodeRole::Relay.name(), "relay");
    assert_eq!(NodeRole::Far.name(), "far");

    let args = bitcoind_args(Path::new("/tmp/node"), 18443, 18444, true, 1_700_000_000);
    assert!(args.iter().any(|arg| arg == "-acceptnonstdtxn=0"));
    assert!(args.iter().any(|arg| arg == "-listenonion=0"));
    assert!(args.iter().any(|arg| arg == "-discover=0"));
    assert!(
        args.iter()
            .any(|arg| arg == "-upgrade2027activationtime=1699913600")
    );
    assert!(args.iter().any(|arg| arg == "-expire=0"));
    assert!(!args.iter().any(|arg| arg.contains("rpcpassword")));

    assert!(pick_free_port().unwrap() > 0);
    assert_eq!(
        find_bitcoind(Some(Path::new("/custom/bitcoind"))).unwrap(),
        Path::new("/custom/bitcoind")
    );

    let dir = tempfile::tempdir().unwrap();
    let regtest_dir = dir.path().join("regtest");
    std::fs::create_dir_all(&regtest_dir).unwrap();
    std::fs::write(regtest_dir.join(".cookie"), "__cookie__:abc123\n").unwrap();
    assert_eq!(
        read_cookie(dir.path()).unwrap(),
        ("__cookie__".to_string(), "abc123".to_string())
    );
    std::fs::write(regtest_dir.join(".cookie"), "malformed\n").unwrap();
    assert!(read_cookie(dir.path()).is_err());
}

#[tokio::test]
async fn cli_cost_bar_outputs_table_and_json() {
    let table_out = run_cli(Cli {
        command: LabCommand::CostBar {
            extra_fees_bch: 0.0,
            hops: 2,
            margin: 3.0,
            round_trip_ms: 115,
            json: false,
        },
    })
    .await
    .unwrap();
    assert!(table_out.contains("Profile"));

    let json_out = run_cli(Cli {
        command: LabCommand::CostBar {
            extra_fees_bch: 2.0,
            hops: 2,
            margin: 3.0,
            round_trip_ms: 115,
            json: true,
        },
    })
    .await
    .unwrap();
    let parsed: Value = serde_json::from_str(&json_out).unwrap();
    assert_eq!(parsed["reward_10m_sat"], 512_500_000);
}

#[tokio::test]
async fn all_ten_lab_experiments_pass_against_mock_three_node_cluster() {
    let state = Arc::new(Mutex::new(MockNodeState::new()));
    let builder_rpc = spawn_mock_rpc(Arc::clone(&state)).await;
    let builder_p2p = spawn_mock_p2p(Arc::clone(&state)).await;
    let relay_rpc = spawn_mock_rpc(Arc::clone(&state)).await;
    let far_rpc = spawn_mock_rpc(Arc::clone(&state)).await;
    let endpoints = ClusterEndpoints {
        builder_rpc: builder_rpc.clone(),
        builder_p2p,
        relay_rpc,
        far_rpc: far_rpc.clone(),
        node_version: "/Bitcoin Cash Node:29.2.0(mock)/".to_string(),
    };

    let report = run_all(&endpoints, false).await.unwrap();
    let table = report.format_table();
    assert!(report.all_passed(), "lab report had failures:\n{table}");
    assert_eq!(report.experiments.len(), 10);

    let tip = rpc_call(&builder_rpc, "getbestblockhash", Vec::new())
        .await
        .unwrap();
    wait_tip_sync(&far_rpc, tip.as_str().unwrap(), Duration::from_secs(2))
        .await
        .unwrap();
    assert!(
        wait_mempool_has(
            &far_rpc,
            &Txid::all_zeros().to_string(),
            Duration::from_millis(80)
        )
        .await
        .is_err()
    );
    assert!(
        wait_dsproof(
            &far_rpc,
            &Txid::all_zeros().to_string(),
            Duration::from_millis(80)
        )
        .await
        .is_err()
    );
    wait_peers(&far_rpc, 2).await.unwrap();
}

#[tokio::test]
async fn ensure_and_cluster_lifecycle_helpers_work() {
    ensure(true, "should pass").unwrap();
    assert!(ensure(false, "expected failure").is_err());

    let missing = RegtestCluster::start(&ClusterConfig {
        bitcoind_bin: Path::new("/nonexistent/bitcoind-oob-lab").to_path_buf(),
        upgrade_2027: false,
        keep_datadir: false,
    })
    .await;
    assert!(missing.is_err());

    let state = Arc::new(Mutex::new(MockNodeState::new()));
    let rpc = spawn_mock_rpc(Arc::clone(&state)).await;
    let port = rpc.url.rsplit(':').next().unwrap().parse::<u16>().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let regtest_dir = dir.path().join("regtest");
    std::fs::create_dir_all(&regtest_dir).unwrap();
    std::fs::write(regtest_dir.join(".cookie"), "__cookie__:token\n").unwrap();
    let ready = wait_for_rpc(dir.path(), port).await.unwrap();
    assert_eq!(ready.username, "__cookie__");

    #[cfg(unix)]
    {
        let mut child = std::process::Command::new("sleep")
            .arg("5")
            .spawn()
            .unwrap();
        stop_child(&mut child);
        assert!(matches!(child.try_wait(), Ok(Some(_))));
    }
}
