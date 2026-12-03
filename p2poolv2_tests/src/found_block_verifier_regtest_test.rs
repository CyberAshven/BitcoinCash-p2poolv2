// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The found block verifier against a real regtest node: Knuth, and BCHN
//! as a second backend.
//!
//! The verifier runs on a real store against real blocks: a pool block the
//! node accepts, candidates that lose their height to a block the node then
//! finalizes, and candidates still pending while the node stops answering.
//! A restart is the store closed and opened again under a new verifier.
//! The node is reached through a proxy in the test, which counts the
//! requests by method and can stop answering, as a node behind a dropped
//! link does. A second test takes an accepted pool block out of the node's
//! chain with a reorganisation.
//!
//! Each test prints what it counted on `found block verifier:` lines before
//! it checks anything, so a run on a build without the fix still shows the
//! numbers. They need a regtest node and are ignored by default:
//!
//! ```text
//! P2POOL_TEST_NODE_RPC_URL=http://127.0.0.1:18443 \
//! P2POOL_TEST_NODE_RPC_USER=user P2POOL_TEST_NODE_RPC_PASSWORD=password \
//! cargo nextest run -p p2poolv2_tests --run-ignored only \
//!     -E 'test(node_regtest_found_block_verifier) or test(reorg_regtest_found_block_verifier)' -j 1
//! ```
//!
//! The reorganisation test is named apart from the `node_regtest` tests, so
//! the nightly runs it on BCHN only and last: Knuth e48d8496 keeps only the
//! header of a block submitted at the same work as its tip, and when a
//! child submitted next makes that branch longer, it rewinds to the fork and
//! waits for a peer to send the dropped body, which a regtest node without
//! peers never gets. The `submitblock` call does not return meanwhile.

use crate::payout_tree_regtest_test::{NextBlock, call, next_block, regtest_node};
use bitcoin::absolute::LockTime;
use bitcoin::block::{Header, Version as BlockVersion};
use bitcoin::consensus::encode::serialize_hex;
use bitcoin::hashes::Hash;
use bitcoin::script::Builder;
use bitcoin::transaction::Version;
use bitcoin::{
    Address, Amount, Block, BlockHash, Network, OutPoint, PubkeyHash, Sequence, Transaction, TxIn,
    TxMerkleNode, TxOut, Witness,
};
use bitcoindrpc::BitcoindRpcClient;
use p2poolv2_lib::accounting::stats::metrics::{MetricsHandle, start_metrics};
use p2poolv2_lib::config::Chain;
use p2poolv2_lib::node::TestFoundBlockVerifier;
use p2poolv2_lib::shares::chain::chain_store_handle::ChainStoreHandle;
use p2poolv2_lib::store::Store;
use p2poolv2_lib::store::found_block::FoundBlock;
use p2poolv2_lib::store::writer::{StoreHandle, StoreWriter, write_channel};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tracing_subscriber::fmt::MakeWriter;

/// Candidates that lose their height to a block the node finalizes.
const LOST_CANDIDATES: u8 = 4;

/// Candidates at the height above the node's tip while it stops
/// answering.
const PENDING_CANDIDATES: u8 = 3;

/// Rounds the verifier runs while the node does not answer.
const SILENT_ROUNDS: usize = 3;

/// Blocks mined on a lost candidate's height before the verifier checks
/// it: BCHN finalizes 6,000 ticks deep, ten ten-minute blocks, and the
/// verifier counts a regtest block as ten minutes, as the node's headers
/// are not in its store.
const FINAL_DEPTH: u64 = 11;

/// What the operator sees: the node's log lines at info and above.
#[derive(Clone, Default)]
struct LogLines(Arc<Mutex<Vec<u8>>>);

impl LogLines {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }

    fn count(&self, marker: &str) -> usize {
        self.text()
            .lines()
            .filter(|line| line.contains(marker))
            .count()
    }
}

impl std::io::Write for LogLines {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for LogLines {
    type Writer = LogLines;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// A proxy in front of the node's RPC port that records every request
/// and, while silent, takes requests without ever answering them. Each
/// connection carries one request, so every request is seen.
struct NodeProxy {
    url: String,
    silent: Arc<AtomicBool>,
    requests: Arc<Mutex<Vec<(String, Value)>>>,
}

impl NodeProxy {
    async fn start() -> Self {
        let node_url = std::env::var("P2POOL_TEST_NODE_RPC_URL")
            .expect("set P2POOL_TEST_NODE_RPC_URL to a regtest node's RPC URL");
        let upstream = node_url
            .trim_start_matches("http://")
            .trim_end_matches('/')
            .to_string();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let silent = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (accept_silent, accept_requests) = (silent.clone(), requests.clone());
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                tokio::spawn(relay(
                    client,
                    upstream.clone(),
                    accept_silent.clone(),
                    accept_requests.clone(),
                ));
            }
        });
        Self {
            url,
            silent,
            requests,
        }
    }

    fn client(&self) -> BitcoindRpcClient {
        let user = std::env::var("P2POOL_TEST_NODE_RPC_USER").unwrap_or_default();
        let password = std::env::var("P2POOL_TEST_NODE_RPC_PASSWORD").unwrap_or_default();
        BitcoindRpcClient::new(&self.url, &user, &password).unwrap()
    }

    fn set_silent(&self, silent: bool) {
        self.silent.store(silent, Ordering::SeqCst);
    }

    fn request_count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }

    /// The `getblockhash` requests so far for any of `heights`.
    fn block_hash_requests(&self, heights: &HashSet<u64>) -> usize {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|(method, params)| {
                method == "getblockhash"
                    && params[0]
                        .as_u64()
                        .is_some_and(|height| heights.contains(&height))
            })
            .count()
    }
}

/// Relay one request from `client` to the node at `upstream`, or hold it
/// unanswered while `silent`, until the client gives up.
async fn relay(
    mut client: TcpStream,
    upstream: String,
    silent: Arc<AtomicBool>,
    requests: Arc<Mutex<Vec<(String, Value)>>>,
) {
    let Some((request, head_end)) = read_message(&mut client).await else {
        return;
    };
    if let Ok(body) = serde_json::from_slice::<Value>(&request[head_end..]) {
        let method = body["method"].as_str().unwrap_or_default().to_string();
        requests
            .lock()
            .unwrap()
            .push((method, body["params"].clone()));
    }
    if silent.load(Ordering::SeqCst) {
        let mut rest = [0u8; 64];
        while matches!(client.read(&mut rest).await, Ok(read) if read > 0) {}
        return;
    }
    let Ok(mut node) = TcpStream::connect(&upstream).await else {
        return;
    };
    if node.write_all(&closing(&request, head_end)).await.is_err() {
        return;
    }
    let Some((response, head_end)) = read_message(&mut node).await else {
        return;
    };
    let _ = client.write_all(&closing(&response, head_end)).await;
    let _ = client.shutdown().await;
}

/// Read one HTTP message: its head, and a body of its `Content-Length`,
/// or to the end of the stream without one. Returns the message and where
/// its body starts.
async fn read_message(stream: &mut TcpStream) -> Option<(Vec<u8>, usize)> {
    let mut message = Vec::new();
    let mut buffer = [0u8; 8192];
    loop {
        let head_end = message
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .map(|position| position + 4);
        if let Some(head_end) = head_end
            && let Some(length) = content_length(&message[..head_end])
            && message.len() >= head_end + length
        {
            return Some((message, head_end));
        }
        let read = stream.read(&mut buffer).await.ok()?;
        if read == 0 {
            return head_end.map(|head_end| (message, head_end));
        }
        message.extend_from_slice(&buffer[..read]);
    }
}

fn content_length(head: &[u8]) -> Option<usize> {
    String::from_utf8_lossy(head).lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.trim()
            .eq_ignore_ascii_case("content-length")
            .then(|| value.trim().parse().ok())?
    })
}

/// `message` with `Connection: close`, so neither side keeps the
/// connection for another request.
fn closing(message: &[u8], head_end: usize) -> Vec<u8> {
    let head = String::from_utf8_lossy(&message[..head_end - 4]);
    let mut closed: Vec<&str> = head
        .split("\r\n")
        .filter(|line| {
            !line
                .split_once(':')
                .is_some_and(|(name, _)| name.trim().eq_ignore_ascii_case("connection"))
        })
        .collect();
    closed.push("Connection: close");
    let mut bytes = closed.join("\r\n").into_bytes();
    bytes.extend_from_slice(b"\r\n\r\n");
    bytes.extend_from_slice(&message[head_end..]);
    bytes
}

/// The store a node opens at `path`, its handle and its writer, which
/// stops once every handle is dropped.
fn open_store(path: &Path) -> (ChainStoreHandle, Arc<Store>, JoinHandle<()>) {
    let store = Arc::new(
        Store::new(path.to_str().unwrap().to_string(), false)
            .unwrap()
            .with_chain(Chain::BitcoinCash),
    );
    let (write_tx, write_rx) = write_channel();
    let writer_store = store.clone();
    let writer =
        tokio::task::spawn_blocking(move || StoreWriter::new(writer_store, write_rx).run());
    let handle = ChainStoreHandle::new(StoreHandle::new(store.clone(), write_tx), Network::Regtest);
    (handle, store, writer)
}

/// A block on `next` whose coinbase carries `tag`, so blocks on one
/// parent differ.
fn build_block(next: &NextBlock, tag: &str) -> Block {
    let coinbase = Transaction {
        version: Version::TWO,
        lock_time: LockTime::ZERO,
        input: vec![TxIn {
            previous_output: OutPoint::null(),
            script_sig: Builder::new()
                .push_int(next.height as i64)
                .push_slice(
                    <&bitcoin::script::PushBytes>::try_from(
                        format!("found block verifier {tag}").as_bytes(),
                    )
                    .unwrap(),
                )
                .into_script(),
            sequence: Sequence::MAX,
            witness: Witness::new(),
        }],
        output: vec![TxOut {
            value: Amount::from_sat(next.coinbase_value),
            script_pubkey: Address::p2pkh(
                PubkeyHash::from_byte_array([0xee; 20]),
                Network::Regtest,
            )
            .script_pubkey(),
        }],
    };
    let mut block = Block {
        header: Header {
            version: BlockVersion::from_consensus(0x2000_0000),
            prev_blockhash: next.previous,
            merkle_root: TxMerkleNode::all_zeros(),
            time: next.time,
            bits: next.bits,
            nonce: 0,
        },
        txdata: vec![coinbase],
    };
    block.header.merkle_root = block.compute_merkle_root().unwrap();
    while block.header.validate_pow(block.header.target()).is_err() {
        block.header.nonce += 1;
    }
    block
}

/// What the next block on `parent` at `height` needs.
fn next_on(parent: &Block, height: u64) -> NextBlock {
    NextBlock {
        height,
        previous: parent.block_hash(),
        time: parent.header.time + 1,
        bits: parent.header.bits,
        coinbase_value: (50 * 100_000_000u64) >> (height / 150),
    }
}

async fn submit(node: &BitcoindRpcClient, block: &Block) {
    let verdict = call(node, "submitblock", vec![json!(serialize_hex(block))]).await;
    assert!(verdict.is_null(), "the node refused the block: {verdict}");
}

/// Submit a block that does not extend the node's tip. A node may answer
/// `inconclusive` for a valid block it keeps off its best chain, as BCHN
/// does.
async fn submit_side(node: &BitcoindRpcClient, block: &Block) {
    let verdict = call(node, "submitblock", vec![json!(serialize_hex(block))]).await;
    assert!(
        verdict.is_null() || verdict == "inconclusive",
        "the node refused the side block: {verdict}"
    );
}

/// Mine one block on the node's tip, returning it and its height.
async fn mine(node: &BitcoindRpcClient, tag: &str) -> (Block, u64) {
    let next = next_block(node).await;
    let block = build_block(&next, tag);
    submit(node, &block).await;
    (block, next.height)
}

/// The found block a pool share carrying `block` at `height` records.
fn found(block: &Block, height: u64, share: u8) -> FoundBlock {
    FoundBlock {
        bitcoin_height: height,
        bitcoin_blockhash: block.block_hash(),
        share_blockhash: BlockHash::from_byte_array([share; 32]),
        bitcoin_time: block.header.time,
        miner_bitcoin_address: "bchreg:found-block-verifier-test".to_string(),
        effort: None,
    }
}

fn hashes(found_blocks: &[FoundBlock]) -> HashSet<BlockHash> {
    found_blocks
        .iter()
        .map(|found_block| found_block.bitcoin_blockhash)
        .collect()
}

/// A regtest node, the proxy in front of it, a store directory and the
/// verifier's log at info and above.
struct Bench {
    node: BitcoindRpcClient,
    lines: LogLines,
    _subscriber: tracing::subscriber::DefaultGuard,
    proxy: NodeProxy,
    store_dir: TempDir,
    _metrics_dir: TempDir,
    metrics: MetricsHandle,
}

impl Bench {
    async fn start() -> Self {
        let node = regtest_node();
        let info = call(&node, "getblockchaininfo", Vec::new()).await;
        assert_eq!(info["chain"], "regtest");
        let lines = LogLines::default();
        let subscriber = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_writer(lines.clone())
                .with_ansi(false)
                .with_max_level(tracing::Level::INFO)
                .finish(),
        );
        let metrics_dir = tempfile::tempdir().unwrap();
        let metrics = start_metrics(metrics_dir.path().to_str().unwrap().to_string())
            .await
            .unwrap();
        Self {
            node,
            lines,
            _subscriber: subscriber,
            proxy: NodeProxy::start().await,
            store_dir: tempfile::tempdir().unwrap(),
            _metrics_dir: metrics_dir,
            metrics,
        }
    }

    fn verifier(&self, store: &ChainStoreHandle) -> TestFoundBlockVerifier {
        TestFoundBlockVerifier::new(self.proxy.client(), store.clone(), self.metrics.clone())
    }
}

/// A pool block the node accepts settles; candidates the node has
/// finalized another block over are dropped and, after a restart, not
/// asked about again; and a node that stops answering is logged once and
/// costs one wait a round, not one a candidate.
#[tokio::test]
#[ignore = "needs a regtest node: set P2POOL_TEST_NODE_RPC_URL"]
async fn node_regtest_found_block_verifier_drops_lost_candidates_and_logs_an_outage_once() {
    let bench = Bench::start().await;
    let (node, lines, proxy) = (&bench.node, &bench.lines, &bench.proxy);
    let (store, raw_store, writer) = open_store(bench.store_dir.path());
    let mut verifier = bench.verifier(&store);

    let (accepted, accepted_height) = mine(node, "accepted").await;
    raw_store
        .add_candidate_found_block(&found(&accepted, accepted_height, 1))
        .unwrap();
    verifier.verify_round().await;
    let accepted_first = hashes(&store.get_found_blocks().unwrap());

    // Candidates that lose their height: another block wins it, and the
    // node finalizes that block.
    let mut lost_heights = HashSet::new();
    for index in 0..LOST_CANDIDATES {
        let next = next_block(node).await;
        let winner = build_block(&next, &format!("winner {index}"));
        let loser = build_block(&next, &format!("lost {index}"));
        submit(node, &winner).await;
        raw_store
            .add_candidate_found_block(&found(&loser, next.height, 10 + index))
            .unwrap();
        lost_heights.insert(next.height);
    }
    for depth in 0..FINAL_DEPTH {
        mine(node, &format!("depth {depth}")).await;
    }
    verifier.verify_round().await;
    verifier.verify_round().await;
    let lost_logged_before_restart = lines.count("lost its height");
    let lost_asked_before_restart = proxy.block_hash_requests(&lost_heights);
    let candidates_before_restart = store.get_candidate_found_blocks().unwrap().len();

    // A restart: the store closes and opens again under a new verifier.
    drop(verifier);
    drop(store);
    drop(raw_store);
    writer.await.unwrap();
    let (store, raw_store, writer) = open_store(bench.store_dir.path());
    let candidates_after_restart = store.get_candidate_found_blocks().unwrap().len();
    let mut verifier = bench.verifier(&store);
    verifier.verify_round().await;
    let lost_logged_after_restart = lines.count("lost its height") - lost_logged_before_restart;
    let lost_asked_after_restart =
        proxy.block_hash_requests(&lost_heights) - lost_asked_before_restart;

    // Candidates still pending, one block above the tip, while the node
    // stops answering; then it answers again and one of them is mined.
    let next = next_block(node).await;
    let pending: Vec<Block> = (0..PENDING_CANDIDATES)
        .map(|index| build_block(&next, &format!("pending {index}")))
        .collect();
    for (index, block) in pending.iter().enumerate() {
        raw_store
            .add_candidate_found_block(&found(block, next.height, 20 + index as u8))
            .unwrap();
    }
    verifier.verify_round().await;
    let timed_out_before = lines.count("The node timed out");
    let requests_before = proxy.request_count();
    proxy.set_silent(true);
    let silence = Instant::now();
    for _ in 0..SILENT_ROUNDS {
        verifier.verify_round().await;
    }
    let silent_seconds = silence.elapsed().as_secs_f64();
    let silent_requests = proxy.request_count() - requests_before;
    let timed_out_lines = lines.count("The node timed out") - timed_out_before;
    proxy.set_silent(false);
    submit(node, &pending[0]).await;
    verifier.verify_round().await;
    let answered_lines = lines.count("The node answers pool block checks again");
    let accepted_after_outage = hashes(&store.get_found_blocks().unwrap());
    let candidates_after_outage = store.get_candidate_found_blocks().unwrap().len();

    println!(
        "found block verifier: accepted: {} of 1 pool blocks in the node's chain accepted in the \
         first round",
        accepted_first.len()
    );
    println!(
        "found block verifier: lost candidates: {LOST_CANDIDATES} lost, logged \
         {lost_logged_before_restart} times and asked about {lost_asked_before_restart} times \
         over two rounds; {candidates_before_restart} candidates left before the restart"
    );
    println!(
        "found block verifier: restart: {candidates_after_restart} candidates on reopening, \
         lost candidates asked about {lost_asked_after_restart} times and logged \
         {lost_logged_after_restart} times in the first round"
    );
    println!(
        "found block verifier: outage: {SILENT_ROUNDS} rounds with {PENDING_CANDIDATES} pending \
         candidates took {silent_seconds:.1} s, sent {silent_requests} requests and logged \
         {timed_out_lines} time-out lines at info or above; {answered_lines} line when the node \
         answered; {} accepted and {candidates_after_outage} candidates after it",
        accepted_after_outage.len()
    );
    println!(
        "found block verifier: log at info and above:\n{}",
        lines.text()
    );

    assert_eq!(accepted_first, HashSet::from([accepted.block_hash()]));
    assert_eq!(lost_logged_before_restart, usize::from(LOST_CANDIDATES));
    assert_eq!(lost_asked_before_restart, usize::from(LOST_CANDIDATES));
    assert_eq!(candidates_before_restart, 0);
    assert_eq!(candidates_after_restart, 0);
    assert_eq!(lost_asked_after_restart, 0);
    assert_eq!(lost_logged_after_restart, 0);
    assert_eq!(timed_out_lines, 1);
    assert_eq!(answered_lines, 1);
    assert_eq!(
        accepted_after_outage,
        HashSet::from([accepted.block_hash(), pending[0].block_hash()])
    );
    assert_eq!(candidates_after_outage, usize::from(PENDING_CANDIDATES) - 1);

    drop(verifier);
    drop(store);
    drop(raw_store);
    writer.await.unwrap();
}

/// Two pool blocks the node accepts, then a reorganisation takes the
/// second out of its chain: it is recorded as orphaned and the first stays
/// accepted.
#[tokio::test]
#[ignore = "needs a regtest node that reorganises onto a branch it is sent over submitblock"]
async fn reorg_regtest_found_block_verifier_orphans_a_block_the_node_reorganises_out() {
    let bench = Bench::start().await;
    let node = &bench.node;
    let (store, raw_store, writer) = open_store(bench.store_dir.path());
    let mut verifier = bench.verifier(&store);

    let (accepted, accepted_height) = mine(node, "accepted").await;
    let (orphaned, orphaned_height) = mine(node, "orphaned").await;
    raw_store
        .add_candidate_found_block(&found(&accepted, accepted_height, 1))
        .unwrap();
    raw_store
        .add_candidate_found_block(&found(&orphaned, orphaned_height, 2))
        .unwrap();
    verifier.verify_round().await;
    let accepted_before = hashes(&store.get_found_blocks().unwrap());

    let rival = build_block(&next_on(&accepted, orphaned_height), "rival");
    let rival_child = build_block(&next_on(&rival, orphaned_height + 1), "rival child");
    submit_side(node, &rival).await;
    let verdict = node
        .request("submitblock", vec![json!(serialize_hex(&rival_child))])
        .await;
    println!(
        "found block verifier: reorganisation: the node answered submitblock of the block that \
         makes the branch longer with {verdict:?}"
    );
    let best = call(node, "getbestblockhash", Vec::new()).await;
    let reorganised = verdict.as_ref().is_ok_and(Value::is_null)
        && best.as_str() == Some(rival_child.block_hash().to_string().as_str());
    println!("found block verifier: reorganisation: the node's best block is {best}");
    assert!(
        reorganised,
        "the node did not reorganise to the longer branch"
    );

    verifier.verify_round().await;
    let accepted_after = hashes(&store.get_found_blocks().unwrap());
    let orphaned_after = hashes(&store.get_orphaned_found_blocks().unwrap());
    println!(
        "found block verifier: reorganisation: {} accepted before it; {} accepted and {} \
         orphaned after it",
        accepted_before.len(),
        accepted_after.len(),
        orphaned_after.len()
    );
    println!(
        "found block verifier: log at info and above:\n{}",
        bench.lines.text()
    );

    assert_eq!(
        accepted_before,
        HashSet::from([accepted.block_hash(), orphaned.block_hash()])
    );
    assert_eq!(accepted_after, HashSet::from([accepted.block_hash()]));
    assert_eq!(orphaned_after, HashSet::from([orphaned.block_hash()]));

    drop(verifier);
    drop(store);
    drop(raw_store);
    writer.await.unwrap();
}
