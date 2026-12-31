// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;
use crate::accounting::payout::payout_distribution::MockPayoutDistribution;
use crate::accounting::{CoinbasePayouts, OutputPair};
use crate::config::{BitcoinCashNetwork, Chain, StratumConfig};
use crate::pool_difficulty::{AsertParent, PoolDifficulty};
use crate::shares::bch_asert::tests::{MAINNET_PAIRS, chipnet_times_around_activation, header};
use crate::shares::bch_asert::{BCH_POW_LIMIT_BITS, BchAsert};
use crate::shares::bch_headers::tests::ten_minute_header;
use crate::store::writer::StoreError;
use crate::stratum::sv2::PoolTransactionCache;
use crate::stratum::work::coinbase_tag::NodeCoinbaseTag;
use crate::stratum::work::gbt::start_gbt;
use crate::stratum::work::notify::start_notify;
use crate::stratum::work::template_trigger::merge_template_triggers;
use crate::stratum::work::tracker::start_tracker_actor;
use crate::test_utils::{
    TestLog, bch_template_transaction, genesis_for_tests, test_share_chain_id,
};
use bitcoin::block::Version;
use bitcoin::consensus::serialize;
use bitcoin::{Address, CompactTarget, Network, PubkeyHash, Target, TxMerkleNode};
use bitcoindrpc::test_utils::{mock_method, setup_mock_bitcoin_rpc};
use p2poolv2_wallet::payout_address::PayoutAddress;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use tokio::sync::watch;
use wiremock::matchers::{body_partial_json, method};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Three real consecutive mainnet headers: 661,647, 661,648 and 661,649.
fn mainnet_chain() -> [Header; 3] {
    [
        header(MAINNET_PAIRS[0].1),
        header(MAINNET_PAIRS[1].1),
        header(MAINNET_PAIRS[1].2),
    ]
}

/// `length` linked headers from a first block at height 0, dated from
/// `first_time` 600 seconds apart, as a regtest chain has. The feeder trusts
/// its own BCHN, so they need no proof of work. `fork` changes every merkle
/// root, for a competing branch.
fn chain_dated_from(length: u8, fork: u8, first_time: u32) -> Vec<Header> {
    let mut chain: Vec<Header> = Vec::new();
    for height in 0..length {
        chain.push(Header {
            version: Version::from_consensus(0x2000_0000),
            prev_blockhash: chain
                .last()
                .map_or(BlockHash::all_zeros(), Header::block_hash),
            merkle_root: TxMerkleNode::from_byte_array([height ^ fork; 32]),
            time: first_time + u32::from(height) * 600,
            bits: CompactTarget::from_consensus(0x207f_ffff),
            nonce: u32::from(fork),
        });
    }
    chain
}

/// [`chain_dated_from`] in 2023, long before any switch.
fn chain_from_first_block(length: u8, fork: u8) -> Vec<Header> {
    chain_dated_from(length, fork, 1_700_000_000)
}

/// `chain`'s headers with their heights, from 0.
fn at_heights(chain: &[Header]) -> Vec<(u32, Header)> {
    chain
        .iter()
        .enumerate()
        .map(|(height, header)| (height as u32, *header))
        .collect()
}

async fn answer(server: &MockServer, request: serde_json::Value, result: serde_json::Value) {
    answer_after(server, request, result, Duration::ZERO).await;
}

async fn answer_after(
    server: &MockServer,
    request: serde_json::Value,
    result: serde_json::Value,
    delay: Duration,
) {
    Mock::given(method("POST"))
        .and(body_partial_json(request))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({
                    "result": result, "error": null, "id": 0
                }))
                .set_delay(delay),
        )
        .mount(server)
        .await;
}

/// The verbose `getblockheader` of `header`: `report`, such as its height.
async fn report(server: &MockServer, header: &Header, report: serde_json::Value) {
    answer(
        server,
        serde_json::json!({
            "method": "getblockheader",
            "params": [header.block_hash().to_string(), true]
        }),
        report,
    )
    .await;
}

/// BCHN at `tip`, serving the raw headers of `served` and their heights,
/// each answer `delay` late.
async fn bchn_after(tip: &Header, served: &[(u32, Header)], delay: Duration) -> MockServer {
    let server = MockServer::start().await;
    answer(
        &server,
        serde_json::json!({ "method": "getbestblockhash" }),
        serde_json::json!(tip.block_hash().to_string()),
    )
    .await;
    for (height, served) in served {
        answer_after(
            &server,
            serde_json::json!({
                "method": "getblockheader",
                "params": [served.block_hash().to_string(), false]
            }),
            serde_json::json!(hex::encode(serialize(served))),
            delay,
        )
        .await;
        answer_after(
            &server,
            serde_json::json!({
                "method": "getblockheader",
                "params": [served.block_hash().to_string(), true]
            }),
            serde_json::json!({ "height": height }),
            delay,
        )
        .await;
    }
    server
}

/// BCHN at `tip`, serving `served` at once.
async fn bchn(tip: &Header, served: &[(u32, Header)]) -> MockServer {
    bchn_after(tip, served, Duration::ZERO).await
}

/// What a store holds: known headers and the best-chain index.
#[derive(Default)]
struct Held {
    headers: HashMap<BlockHash, KnownBchHeader>,
    /// The heights of each write of headers, in the order written.
    writes: Vec<Vec<u32>>,
    index: BTreeMap<u32, BlockHash>,
    tip: Option<u32>,
    index_reads: usize,
    index_writes: usize,
    /// The next write of the index is made and reported as failed.
    index_write_fails: bool,
}

/// A mocked store backed by `held`, behaving as the RocksDB store does.
fn store_holding(held: Arc<Mutex<Held>>) -> ChainStoreHandle {
    let mut store = ChainStoreHandle::default();
    let reads = Arc::clone(&held);
    store
        .expect_get_bch_header()
        .returning(move |hash| Ok(reads.lock().unwrap().headers.get(hash).copied()));
    let writes = Arc::clone(&held);
    store.expect_add_bch_headers().returning(move |headers| {
        let mut held = writes.lock().unwrap();
        held.writes
            .push(headers.iter().map(|known| known.height).collect());
        for known in headers {
            held.headers.insert(known.block_hash(), known);
        }
        Ok(())
    });
    let index_reads = Arc::clone(&held);
    store.expect_get_bch_best_hash().returning(move |height| {
        let mut held = index_reads.lock().unwrap();
        held.index_reads += 1;
        Ok(held.index.get(&height).copied())
    });
    let tip_reads = Arc::clone(&held);
    store
        .expect_get_bch_best_tip()
        .returning(move || Ok(tip_reads.lock().unwrap().tip));
    let index_writes = Arc::clone(&held);
    store
        .expect_set_bch_best_chain()
        .returning(move |updates, tip| {
            let mut held = index_writes.lock().unwrap();
            held.index.retain(|height, _| *height <= tip);
            held.index.extend(updates);
            held.tip = Some(tip);
            held.index_writes += 1;
            if std::mem::take(&mut held.index_write_fails) {
                return Err(StoreError::Database("reported as failed".to_string()));
            }
            Ok(())
        });
    store
}

fn known(height: u32, header: Header) -> KnownBchHeader {
    ten_minute_header(height, header)
}

fn feeder(server: &MockServer, held: &Arc<Mutex<Held>>) -> BchHeaderFeeder {
    BchHeaderFeeder::new(
        BitcoindRpcClient::new(&server.uri(), "user", "pass").unwrap(),
        store_holding(Arc::clone(held)),
        None,
    )
}

/// Requests to BCHN for headers, raw and verbose.
async fn header_requests(server: &MockServer) -> usize {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|request| String::from_utf8_lossy(&request.body).contains("getblockheader"))
        .count()
}

#[tokio::test]
async fn a_new_tip_is_walked_back_to_the_known_header_and_indexed() {
    let [first, second, third] = mainnet_chain();
    let server = bchn(&third, &[(661_648, second), (661_649, third)]).await;
    let held = Arc::new(Mutex::new(Held::default()));
    held.lock()
        .unwrap()
        .headers
        .insert(first.block_hash(), known(661_647, first));

    assert_eq!(feeder(&server, &held).sync_once().await, Ok(2));

    let held = held.lock().unwrap();
    assert_eq!(held.headers[&second.block_hash()], known(661_648, second));
    assert_eq!(held.headers[&third.block_hash()], known(661_649, third));
    assert_eq!(held.tip, Some(661_649));
    assert_eq!(held.index[&661_649], third.block_hash());
    assert_eq!(held.index[&661_648], second.block_hash());
    assert_eq!(held.index[&661_647], first.block_hash());
}

/// A tip already known and indexed costs no write.
#[tokio::test]
async fn a_known_indexed_tip_writes_nothing() {
    let chain = chain_from_first_block(3, 0);
    let server = bchn(&chain[2], &[]).await;
    let held = Arc::new(Mutex::new(Held::default()));
    {
        let mut held = held.lock().unwrap();
        for (height, header) in chain.iter().enumerate() {
            held.headers
                .insert(header.block_hash(), known(height as u32, *header));
            held.index.insert(height as u32, header.block_hash());
        }
        held.tip = Some(2);
    }

    assert_eq!(feeder(&server, &held).sync_once().await, Ok(0));
    assert_eq!(held.lock().unwrap().index_writes, 0);
}

/// A chain shorter than the initial walk, as on regtest, is learned down to
/// its first block at height 0, at ticks 0.
#[tokio::test]
async fn a_short_chain_is_learned_from_its_first_block() {
    let chain = chain_from_first_block(4, 0);
    let server = bchn(&chain[3], &at_heights(&chain)).await;
    let held = Arc::new(Mutex::new(Held::default()));

    assert_eq!(feeder(&server, &held).sync_once().await, Ok(4));

    let held = held.lock().unwrap();
    for (height, header) in chain.iter().enumerate() {
        assert_eq!(
            held.headers[&header.block_hash()],
            known(height as u32, *header)
        );
        assert_eq!(held.index[&(height as u32)], header.block_hash());
    }
    assert_eq!(held.tip, Some(3));
}

/// A store that knows no header learns a bounded stretch back from the tip,
/// at the height BCHN gives the tip: here the two headers 1,200 ticks span,
/// after walking the ten below them that their next intervals read.
#[tokio::test]
async fn an_empty_store_learns_a_bounded_stretch_anchored_on_bchns_height() {
    let chain = chain_from_first_block(20, 0);
    let server = bchn(&chain[19], &at_heights(&chain)).await;
    let held = Arc::new(Mutex::new(Held::default()));
    let mut feeder = feeder(&server, &held);
    feeder.initial_header_ticks = 2 * 600;

    assert_eq!(feeder.sync_once().await, Ok(2));

    {
        let held = held.lock().unwrap();
        assert_eq!(held.headers.len(), 2);
        assert_eq!(held.headers[&chain[19].block_hash()], known(19, chain[19]));
        assert_eq!(held.headers[&chain[18].block_hash()], known(18, chain[18]));
    }
    // The walk fetched the two, the ten below the older one and one more,
    // and asked for the tip's height once.
    assert_eq!(header_requests(&server).await, 1 + 13);
}

/// BCHN reorganises onto a branch this node already learned from a peer:
/// nothing new to fetch, but the index moves to the branch.
#[tokio::test]
async fn a_reorg_onto_a_known_branch_moves_the_index() {
    let main = chain_from_first_block(4, 0);
    let mut branch = main[..2].to_vec();
    // A competing block 2 and 3 on block 1.
    for (height, header) in chain_from_first_block(4, 0x55)
        .into_iter()
        .enumerate()
        .skip(2)
    {
        let prev = branch.last().unwrap().block_hash();
        branch.push(Header {
            prev_blockhash: prev,
            ..header
        });
        assert_eq!(branch.len(), height + 1);
    }
    let server = bchn(&branch[3], &[]).await;
    let held = Arc::new(Mutex::new(Held::default()));
    {
        let mut held = held.lock().unwrap();
        for chain in [&main, &branch] {
            for (height, header) in chain.iter().enumerate() {
                held.headers
                    .insert(header.block_hash(), known(height as u32, *header));
            }
        }
        for (height, header) in main.iter().enumerate() {
            held.index.insert(height as u32, header.block_hash());
        }
        held.tip = Some(3);
    }

    assert_eq!(feeder(&server, &held).sync_once().await, Ok(0));

    let held = held.lock().unwrap();
    assert_eq!(held.index[&3], branch[3].block_hash());
    assert_eq!(held.index[&2], branch[2].block_hash());
    assert_eq!(held.index[&1], main[1].block_hash());
    assert_eq!(held.tip, Some(3));
}

/// BCHN reorganises onto a shorter branch: heights above its tip leave the
/// index.
#[tokio::test]
async fn a_reorg_onto_a_shorter_branch_trims_the_index() {
    let main = chain_from_first_block(4, 0);
    let server = bchn(&main[2], &[]).await;
    let held = Arc::new(Mutex::new(Held::default()));
    {
        let mut held = held.lock().unwrap();
        for (height, header) in main.iter().enumerate() {
            held.headers
                .insert(header.block_hash(), known(height as u32, *header));
            held.index.insert(height as u32, header.block_hash());
        }
        held.tip = Some(3);
    }

    assert_eq!(feeder(&server, &held).sync_once().await, Ok(0));

    let held = held.lock().unwrap();
    assert_eq!(held.tip, Some(2));
    assert_eq!(held.index.get(&3), None);
    assert_eq!(held.index[&2], main[2].block_hash());
}

/// `learn_from` walks back from a block that is not BCHN's best, such as a
/// new template's previous block, without touching the index.
#[tokio::test]
async fn learn_from_walks_back_from_any_block_bchn_knows() {
    let chain = chain_from_first_block(3, 0);
    let server = bchn(&chain[2], &at_heights(&chain)).await;
    let held = Arc::new(Mutex::new(Held::default()));

    assert_eq!(
        feeder(&server, &held)
            .learn_from(chain[1].block_hash())
            .await,
        Ok(2)
    );

    let held = held.lock().unwrap();
    assert_eq!(held.headers.len(), 2);
    assert_eq!(held.headers[&chain[1].block_hash()], known(1, chain[1]));
    assert_eq!(held.index_writes, 0);
}

/// The relay learns each new template's previous block before passing the
/// template on, and asks BCHN only when the previous block changes.
#[tokio::test]
async fn the_template_relay_learns_a_new_templates_parent_first() {
    let chain = chain_from_first_block(3, 0);
    let server = bchn(&chain[2], &at_heights(&chain)).await;
    let held = Arc::new(Mutex::new(Held::default()));
    let mut template: BlockTemplate = serde_json::from_str(include_str!(
        "../../../../bitcoindrpc/test_data/bchn-regtest-template.json"
    ))
    .unwrap();
    template.previousblockhash = chain[2].block_hash().to_string();
    let template = Arc::new(template);

    let (input_tx, input_rx) = tokio::sync::mpsc::channel(4);
    let (output_tx, mut output_rx) = tokio::sync::mpsc::channel(4);
    let relay = tokio::spawn(relay_templates_learning_prevs(
        BitcoindRpcClient::new(&server.uri(), "user", "pass").unwrap(),
        store_holding(Arc::clone(&held)),
        None,
        input_rx,
        output_tx,
        None,
    ));
    for _ in 0..2 {
        input_tx
            .send(NotifyCmd::SendToAll {
                template: Arc::clone(&template),
            })
            .await
            .unwrap();
        let relayed = output_rx.recv().await.unwrap();
        assert!(matches!(relayed, NotifyCmd::SendToAll { .. }));
        assert_eq!(held.lock().unwrap().headers.len(), 3);
    }
    drop(input_tx);
    relay.await.unwrap();

    assert_eq!(
        header_requests(&server).await,
        1 + 3,
        "one walk of three headers, not two"
    );
}

/// A one-minute chipnet parent dated `time`: block 332,455 moved in time
/// with its ticks moved by as much, so ASERT's target on it stays the real
/// one's, harder than the limit.
fn chipnet_parent_dated(time: u32) -> KnownBchHeader {
    let times: HashMap<u32, u32> = chipnet_times_around_activation().into_iter().collect();
    let shift = time - times[&332_455];
    let tick_info = TickSchedule::for_network(BitcoinCashNetwork::Chipnet).tick_info(332_455);
    KnownBchHeader {
        height: 332_455,
        header: Header {
            version: Version::from_consensus(0x2000_0000),
            prev_blockhash: BlockHash::all_zeros(),
            merkle_root: TxMerkleNode::from_byte_array([0x22; 32]),
            time,
            bits: CompactTarget::from_consensus(0x1a21_8c7e),
            nonce: 0,
        },
        ticks: tick_info.ticks + i64::from(shift),
        next_interval: tick_info.next_interval,
    }
}

/// This node's clock, in seconds since the epoch.
fn seconds_now() -> u32 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as u32
}

/// A second after the mark of a chipnet template with ASERT's bits, two
/// minutes after its one-minute parent, the relay passes on the same
/// template switched to the limit's bits, the ones `required_bits` gives a
/// second after the mark: the limit's target, times past the mark, the same
/// transactions, coinbase value and parent. Nothing is switched before the
/// mark. It then asks the node for a template as well.
#[tokio::test]
async fn the_relay_switches_a_template_to_the_limits_bits_a_second_after_the_mark() {
    let now = seconds_now();
    let parent = chipnet_parent_dated(now - 119);
    let mark = parent.header.time + 120;
    let rules = BchHeaderRules::for_network(BitcoinCashNetwork::Chipnet);
    let asert = rules.required_bits(&parent, mark).unwrap();
    let limit = rules.required_bits(&parent, mark + 1).unwrap();
    assert_ne!(asert.to_consensus(), BCH_POW_LIMIT_BITS);
    assert_eq!(limit.to_consensus(), BCH_POW_LIMIT_BITS);
    let held = Arc::new(Mutex::new(Held::default()));
    held.lock()
        .unwrap()
        .headers
        .insert(parent.block_hash(), parent);
    let mut template: BlockTemplate = serde_json::from_str(include_str!(
        "../../../../bitcoindrpc/test_data/bchn-regtest-template.json"
    ))
    .unwrap();
    template.previousblockhash = parent.block_hash().to_string();
    template.bits = format!("{:08x}", asert.to_consensus());
    template.target = hex::encode(Target::from_compact(asert).to_be_bytes());
    template.transactions = vec![bch_template_transaction(1)];
    template.mintime = now - 60;
    template.curtime = now;
    let transaction = template.transactions[0].clone();
    let coinbasevalue = template.coinbasevalue;

    let (input_tx, input_rx) = tokio::sync::mpsc::channel(4);
    let (output_tx, mut output_rx) = tokio::sync::mpsc::channel(4);
    let (refresh_tx, mut refresh_rx) = tokio::sync::mpsc::channel(1);
    let relay = tokio::spawn(relay_templates_learning_prevs(
        BitcoindRpcClient::new("http://127.0.0.1:1", "user", "pass").unwrap(),
        store_holding(Arc::clone(&held)),
        Some(BitcoinCashNetwork::Chipnet),
        input_rx,
        output_tx,
        Some(refresh_tx),
    ));
    input_tx
        .send(NotifyCmd::SendToAll {
            template: Arc::new(template),
        })
        .await
        .unwrap();
    let Some(NotifyCmd::SendToAll { template: first }) = output_rx.recv().await else {
        panic!("the template is relayed");
    };
    assert_eq!(first.bits, format!("{:08x}", asert.to_consensus()));
    assert_eq!(
        first.min_difficulty_mark,
        Some(MinDifficultyMark::Until(mark))
    );
    assert_eq!(first.curtime, now);
    assert!(output_rx.try_recv().is_err(), "no switch before the mark");
    assert!(refresh_rx.try_recv().is_err(), "no refresh before the mark");

    let Some(NotifyCmd::SendToAll { template: switched }) =
        timeout(Duration::from_secs(10), output_rx.recv())
            .await
            .expect("a switch after the mark")
    else {
        panic!("the switched template is relayed");
    };
    assert!(SystemTime::now() >= UNIX_EPOCH + Duration::from_secs(u64::from(mark) + 1));
    assert_eq!(switched.bits, format!("{:08x}", limit.to_consensus()));
    assert_eq!(
        switched.target,
        hex::encode(Target::from_compact(limit).to_be_bytes())
    );
    assert_eq!(
        switched.min_difficulty_mark,
        Some(MinDifficultyMark::After(mark))
    );
    assert!(switched.curtime > mark);
    assert!(switched.mintime > mark);
    assert!(switched.allows_ntime(switched.curtime));
    assert_eq!(switched.previousblockhash, first.previousblockhash);
    assert_eq!(switched.height, first.height);
    assert_eq!(switched.coinbasevalue, coinbasevalue);
    assert_eq!(switched.transactions.len(), 1);
    assert_eq!(switched.transactions[0].txid, transaction.txid);
    assert_eq!(switched.transactions[0].data, transaction.data);
    timeout(Duration::from_secs(1), refresh_rx.recv())
        .await
        .expect("a refresh after the switch")
        .unwrap();
    drop(input_tx);
    relay.await.unwrap();
}

/// A Template Provider's template cannot be asked for anew: with no refresh
/// to send, the relay still switches a chipnet template with ASERT's bits
/// to the limit's a second after the mark.
#[tokio::test]
async fn the_relay_switches_a_template_providers_template_at_the_mark() {
    let now = seconds_now();
    let parent = chipnet_parent_dated(now - 119);
    let mark = parent.header.time + 120;
    let rules = BchHeaderRules::for_network(BitcoinCashNetwork::Chipnet);
    let asert = rules.required_bits(&parent, mark).unwrap();
    let held = Arc::new(Mutex::new(Held::default()));
    held.lock()
        .unwrap()
        .headers
        .insert(parent.block_hash(), parent);
    let mut template: BlockTemplate = serde_json::from_str(include_str!(
        "../../../../bitcoindrpc/test_data/bchn-regtest-template.json"
    ))
    .unwrap();
    template.previousblockhash = parent.block_hash().to_string();
    template.bits = format!("{:08x}", asert.to_consensus());
    template.mintime = now - 60;
    template.curtime = now;

    let (input_tx, input_rx) = tokio::sync::mpsc::channel(4);
    let (output_tx, mut output_rx) = tokio::sync::mpsc::channel(4);
    let relay = tokio::spawn(relay_templates_learning_prevs(
        BitcoindRpcClient::new("http://127.0.0.1:1", "user", "pass").unwrap(),
        store_holding(Arc::clone(&held)),
        Some(BitcoinCashNetwork::Chipnet),
        input_rx,
        output_tx,
        None,
    ));
    input_tx
        .send(NotifyCmd::SendToAll {
            template: Arc::new(template),
        })
        .await
        .unwrap();
    let Some(NotifyCmd::SendToAll { template: first }) = output_rx.recv().await else {
        panic!("the template is relayed");
    };
    assert_eq!(
        first.min_difficulty_mark,
        Some(MinDifficultyMark::Until(mark))
    );
    let Some(NotifyCmd::SendToAll { template: switched }) =
        timeout(Duration::from_secs(10), output_rx.recv())
            .await
            .expect("a switch after the mark")
    else {
        panic!("the switched template is relayed");
    };
    assert_eq!(switched.bits, format!("{BCH_POW_LIMIT_BITS:08x}"));
    assert_eq!(
        switched.min_difficulty_mark,
        Some(MinDifficultyMark::After(mark))
    );
    assert!(switched.curtime > mark);
    drop(input_tx);
    relay.await.unwrap();
}

/// A chipnet template with ASERT's bits that arrives when its mark has
/// passed, as one from a node or Template Provider with a slower clock can,
/// is passed on switched to the limit's bits, and only that: it asks for
/// no refresh, since the node just gave it.
#[tokio::test]
async fn the_relay_switches_a_template_past_its_mark_at_once() {
    let now = seconds_now();
    let parent = chipnet_parent_dated(now - 150);
    let mark = parent.header.time + 120;
    let rules = BchHeaderRules::for_network(BitcoinCashNetwork::Chipnet);
    let asert = rules.required_bits(&parent, mark).unwrap();
    let held = Arc::new(Mutex::new(Held::default()));
    held.lock()
        .unwrap()
        .headers
        .insert(parent.block_hash(), parent);
    let mut template: BlockTemplate = serde_json::from_str(include_str!(
        "../../../../bitcoindrpc/test_data/bchn-regtest-template.json"
    ))
    .unwrap();
    template.previousblockhash = parent.block_hash().to_string();
    template.bits = format!("{:08x}", asert.to_consensus());
    template.mintime = now - 140;
    template.curtime = mark - 5;

    let (input_tx, input_rx) = tokio::sync::mpsc::channel(4);
    let (output_tx, mut output_rx) = tokio::sync::mpsc::channel(4);
    let (refresh_tx, mut refresh_rx) = tokio::sync::mpsc::channel(1);
    let relay = tokio::spawn(relay_templates_learning_prevs(
        BitcoindRpcClient::new("http://127.0.0.1:1", "user", "pass").unwrap(),
        store_holding(Arc::clone(&held)),
        Some(BitcoinCashNetwork::Chipnet),
        input_rx,
        output_tx,
        Some(refresh_tx),
    ));
    input_tx
        .send(NotifyCmd::SendToAll {
            template: Arc::new(template),
        })
        .await
        .unwrap();
    let Some(NotifyCmd::SendToAll { template }) = output_rx.recv().await else {
        panic!("the template is relayed");
    };
    assert_eq!(template.bits, format!("{BCH_POW_LIMIT_BITS:08x}"));
    assert_eq!(
        template.min_difficulty_mark,
        Some(MinDifficultyMark::After(mark))
    );
    assert_eq!(template.curtime, mark + 1);
    assert_eq!(template.mintime, mark + 1);
    drop(input_tx);
    relay.await.unwrap();
    assert!(output_rx.try_recv().is_err(), "only the switched template");
    assert!(refresh_rx.try_recv().is_err());
}

/// Work withdrawn while a template waits for its mark stays withdrawn: the
/// switch is dropped with it, so no switched template republishes the old
/// one's work.
#[tokio::test(start_paused = true)]
async fn withdrawn_work_is_not_switched_at_the_mark() {
    let now = seconds_now();
    let parent = chipnet_parent_dated(now - 119);
    let mark = parent.header.time + 120;
    let rules = BchHeaderRules::for_network(BitcoinCashNetwork::Chipnet);
    let asert = rules.required_bits(&parent, mark).unwrap();
    let held = Arc::new(Mutex::new(Held::default()));
    held.lock()
        .unwrap()
        .headers
        .insert(parent.block_hash(), parent);
    let mut template: BlockTemplate = serde_json::from_str(include_str!(
        "../../../../bitcoindrpc/test_data/bchn-regtest-template.json"
    ))
    .unwrap();
    template.previousblockhash = parent.block_hash().to_string();
    template.bits = format!("{:08x}", asert.to_consensus());
    template.mintime = now - 60;
    template.curtime = now;

    let (input_tx, input_rx) = tokio::sync::mpsc::channel(4);
    let (output_tx, mut output_rx) = tokio::sync::mpsc::channel(4);
    let (refresh_tx, mut refresh_rx) = tokio::sync::mpsc::channel(1);
    let relay = tokio::spawn(relay_templates_learning_prevs(
        BitcoindRpcClient::new("http://127.0.0.1:1", "user", "pass").unwrap(),
        store_holding(Arc::clone(&held)),
        Some(BitcoinCashNetwork::Chipnet),
        input_rx,
        output_tx,
        Some(refresh_tx),
    ));
    input_tx
        .send(NotifyCmd::SendToAll {
            template: Arc::new(template),
        })
        .await
        .unwrap();
    assert!(matches!(
        output_rx.recv().await,
        Some(NotifyCmd::SendToAll { .. })
    ));
    input_tx.send(NotifyCmd::Withdraw).await.unwrap();
    assert!(matches!(output_rx.recv().await, Some(NotifyCmd::Withdraw)));

    assert!(
        timeout(Duration::from_secs(600), output_rx.recv())
            .await
            .is_err(),
        "nothing is switched after the work is withdrawn"
    );
    assert!(refresh_rx.try_recv().is_err());
    drop(input_tx);
    relay.await.unwrap();
}

/// On mainnet the relay passes a template on as the node gave it, the very
/// same object: no mark, the node's time. Nothing follows it, no switched
/// template and no refresh, though it is dated three hours after its
/// parent, long past where a test network's mark would be.
#[tokio::test(start_paused = true)]
async fn the_relay_passes_a_mainnet_template_on_untouched_and_never_switches_it() {
    let (parent_height, parent_hex, child_hex) = MAINNET_PAIRS[1];
    let parent = known(parent_height, header(parent_hex));
    let held = Arc::new(Mutex::new(Held::default()));
    held.lock()
        .unwrap()
        .headers
        .insert(parent.block_hash(), parent);
    let mut template: BlockTemplate = serde_json::from_str(include_str!(
        "../../../../bitcoindrpc/test_data/bchn-regtest-template.json"
    ))
    .unwrap();
    template.previousblockhash = parent.block_hash().to_string();
    template.bits = format!("{:08x}", header(child_hex).bits.to_consensus());
    template.curtime = parent.header.time + 3 * 60 * 60;
    let curtime = template.curtime;
    let template = Arc::new(template);

    let (input_tx, input_rx) = tokio::sync::mpsc::channel(4);
    let (output_tx, mut output_rx) = tokio::sync::mpsc::channel(4);
    let (refresh_tx, mut refresh_rx) = tokio::sync::mpsc::channel(1);
    let relay = tokio::spawn(relay_templates_learning_prevs(
        BitcoindRpcClient::new("http://127.0.0.1:1", "user", "pass").unwrap(),
        store_holding(Arc::clone(&held)),
        Some(BitcoinCashNetwork::Mainnet),
        input_rx,
        output_tx,
        Some(refresh_tx),
    ));
    input_tx
        .send(NotifyCmd::SendToAll {
            template: Arc::clone(&template),
        })
        .await
        .unwrap();
    let Some(NotifyCmd::SendToAll { template: relayed }) = output_rx.recv().await else {
        panic!("the template is relayed");
    };
    assert!(
        Arc::ptr_eq(&relayed, &template),
        "the node's template itself, not a copy"
    );
    assert_eq!(relayed.min_difficulty_mark, None);
    assert_eq!(relayed.curtime, curtime);
    assert!(
        timeout(Duration::from_secs(3600), output_rx.recv())
            .await
            .is_err(),
        "nothing follows within an hour"
    );
    assert!(refresh_rx.try_recv().is_err());
    drop(input_tx);
    relay.await.unwrap();
}

/// On regtest, which never retargets, the relay passes a template on as the
/// node gave it, the very same object, and nothing follows it.
#[tokio::test(start_paused = true)]
async fn the_relay_passes_a_regtest_template_on_untouched_and_never_switches_it() {
    let chain = chain_from_first_block(2, 0);
    let parent = known(1, chain[1]);
    let held = Arc::new(Mutex::new(Held::default()));
    held.lock()
        .unwrap()
        .headers
        .insert(parent.block_hash(), parent);
    let mut template: BlockTemplate = serde_json::from_str(include_str!(
        "../../../../bitcoindrpc/test_data/bchn-regtest-template.json"
    ))
    .unwrap();
    template.previousblockhash = parent.block_hash().to_string();
    template.bits = format!("{:08x}", parent.header.bits.to_consensus());
    template.curtime = parent.header.time + 3 * 60 * 60;
    let template = Arc::new(template);

    let (input_tx, input_rx) = tokio::sync::mpsc::channel(4);
    let (output_tx, mut output_rx) = tokio::sync::mpsc::channel(4);
    let (refresh_tx, mut refresh_rx) = tokio::sync::mpsc::channel(1);
    let relay = tokio::spawn(relay_templates_learning_prevs(
        BitcoindRpcClient::new("http://127.0.0.1:1", "user", "pass").unwrap(),
        store_holding(Arc::clone(&held)),
        Some(BitcoinCashNetwork::Regtest),
        input_rx,
        output_tx,
        Some(refresh_tx),
    ));
    input_tx
        .send(NotifyCmd::SendToAll {
            template: Arc::clone(&template),
        })
        .await
        .unwrap();
    let Some(NotifyCmd::SendToAll { template: relayed }) = output_rx.recv().await else {
        panic!("the template is relayed");
    };
    assert!(
        Arc::ptr_eq(&relayed, &template),
        "the node's template itself, not a copy"
    );
    assert_eq!(relayed.min_difficulty_mark, None);
    assert!(
        timeout(Duration::from_secs(3600), output_rx.recv())
            .await
            .is_err(),
        "nothing follows within an hour"
    );
    assert!(refresh_rx.try_recv().is_err());
    drop(input_tx);
    relay.await.unwrap();
}

/// The template task, its trigger merge and the relay together, as a node
/// on chipnet runs them, against a node that gives ASERT's bits until the
/// mark and the limit's after it. A second after the mark the relay's own
/// switch of the node's last template comes first; the node's own
/// template on the parent, fetched at once, follows and replaces it.
#[tokio::test]
async fn a_chipnet_pool_switches_at_the_mark_and_takes_the_nodes_template_next() {
    let now = seconds_now();
    let parent = chipnet_parent_dated(now - 119);
    let mark = parent.header.time + 120;
    let rules = BchHeaderRules::for_network(BitcoinCashNetwork::Chipnet);
    let asert = rules.required_bits(&parent, mark).unwrap();
    let limit = rules.required_bits(&parent, mark + 1).unwrap();
    let held = Arc::new(Mutex::new(Held::default()));
    held.lock()
        .unwrap()
        .headers
        .insert(parent.block_hash(), parent);
    let mut asert_template: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../bitcoindrpc/test_data/bchn-regtest-template.json"
    ))
    .unwrap();
    asert_template["previousblockhash"] = parent.block_hash().to_string().into();
    asert_template["mintime"] = (now - 60).into();
    let asert_value = asert_template["coinbasevalue"].as_u64().unwrap();
    let mut limit_template = asert_template.clone();
    asert_template["bits"] = format!("{:08x}", asert.to_consensus()).into();
    asert_template["target"] = hex::encode(Target::from_compact(asert).to_be_bytes()).into();
    asert_template["curtime"] = now.into();
    limit_template["bits"] = format!("{:08x}", limit.to_consensus()).into();
    limit_template["target"] = hex::encode(Target::from_compact(limit).to_be_bytes()).into();
    limit_template["curtime"] = (mark + 1).into();
    limit_template["coinbasevalue"] = (asert_value + 1_000).into();
    let request = serde_json::json!([{
        "capabilities": ["coinbasevalue", "coinbase/append", "workid"]
    }]);
    let (server, config) = setup_mock_bitcoin_rpc().await;
    mock_method(
        &server,
        "getblocktemplate",
        request.clone(),
        asert_template.to_string(),
    )
    .await;

    let (_zmq_tx, zmq_rx) = tokio::sync::mpsc::channel(1);
    let (refresh_tx, trigger_rx) = merge_template_triggers(zmq_rx, None);
    let (learning_tx, learning_rx) = tokio::sync::mpsc::channel(4);
    let (notify_tx, mut notify_rx) = tokio::sync::mpsc::channel(4);
    tokio::spawn(relay_templates_learning_prevs(
        BitcoindRpcClient::new(&config.url, &config.username, &config.password).unwrap(),
        store_holding(Arc::clone(&held)),
        Some(BitcoinCashNetwork::Chipnet),
        learning_rx,
        notify_tx,
        Some(refresh_tx),
    ));
    let _handle = tokio::spawn(start_gbt(
        config,
        learning_tx,
        60,
        bitcoin::Network::Regtest,
        Chain::BitcoinCash,
        false,
        trigger_rx,
    ));

    let Some(NotifyCmd::SendToAll { template }) = timeout(Duration::from_secs(5), notify_rx.recv())
        .await
        .unwrap()
    else {
        panic!("the first poll's template is relayed");
    };
    assert_eq!(template.bits, format!("{:08x}", asert.to_consensus()));
    assert_eq!(
        template.min_difficulty_mark,
        Some(MinDifficultyMark::Until(mark))
    );

    server.reset().await;
    mock_method(
        &server,
        "getblocktemplate",
        request,
        limit_template.to_string(),
    )
    .await;
    let Some(NotifyCmd::SendToAll { template: switched }) =
        timeout(Duration::from_secs(10), notify_rx.recv())
            .await
            .expect("the switched template before the next poll")
    else {
        panic!("the switched template is relayed");
    };
    assert!(SystemTime::now() >= UNIX_EPOCH + Duration::from_secs(u64::from(mark) + 1));
    assert_eq!(switched.bits, format!("{BCH_POW_LIMIT_BITS:08x}"));
    assert_eq!(switched.coinbasevalue, asert_value);
    assert_eq!(switched.mintime, mark + 1);
    assert_eq!(
        switched.min_difficulty_mark,
        Some(MinDifficultyMark::After(mark))
    );

    let Some(NotifyCmd::SendToAll { template: nodes }) =
        timeout(Duration::from_secs(5), notify_rx.recv())
            .await
            .expect("the node's template before the next poll")
    else {
        panic!("the node's template is relayed");
    };
    assert_eq!(nodes.bits, format!("{BCH_POW_LIMIT_BITS:08x}"));
    assert_eq!(nodes.coinbasevalue, asert_value + 1_000);
    assert_eq!(nodes.mintime, now - 60);
    assert_eq!(
        nodes.min_difficulty_mark,
        Some(MinDifficultyMark::After(mark))
    );
    assert!(nodes.allows_ntime(nodes.curtime));
    assert!(
        timeout(Duration::from_secs(1), notify_rx.recv())
            .await
            .is_err(),
        "the node's template is not switched again"
    );
}

/// The switch comes a second after the mark, at once when that second has
/// already come.
#[test]
fn the_switch_comes_a_second_after_the_mark() {
    let mark = 1_800_000_000;
    let clock = |seconds: u64, millis: u64| {
        UNIX_EPOCH + Duration::from_secs(seconds) + Duration::from_millis(millis)
    };
    assert_eq!(
        past_min_difficulty_mark_in(mark, clock(1_799_999_990, 0)),
        Duration::from_secs(11)
    );
    assert_eq!(
        past_min_difficulty_mark_in(mark, clock(1_800_000_000, 500)),
        Duration::from_millis(500)
    );
    assert_eq!(
        past_min_difficulty_mark_in(mark, clock(1_800_000_001, 0)),
        Duration::ZERO
    );
    assert_eq!(
        past_min_difficulty_mark_in(mark, clock(1_800_000_060, 0)),
        Duration::ZERO
    );
}

/// Two walks at once, as the feeder and the template relay start them on a
/// new store, fetch each header from BCHN once: the second waits and finds
/// them known.
#[tokio::test]
async fn walks_at_once_fetch_each_header_once() {
    let chain = chain_from_first_block(3, 0);
    let server = bchn(&chain[2], &at_heights(&chain)).await;
    let held = Arc::new(Mutex::new(Held::default()));
    let first = feeder(&server, &held);
    let second = feeder(&server, &held);

    let (first_added, second_added) = tokio::join!(
        first.learn_from(chain[2].block_hash()),
        second.learn_from(chain[2].block_hash())
    );

    let mut added = [first_added.unwrap(), second_added.unwrap()];
    added.sort_unstable();
    assert_eq!(added, [0, 3]);
    assert_eq!(header_requests(&server).await, 1 + 3);
}

/// The round before share sync learns and indexes BCHN's chain.
#[tokio::test]
async fn the_first_sync_learns_bchns_chain() {
    let chain = chain_from_first_block(3, 0);
    let server = bchn(&chain[2], &at_heights(&chain)).await;
    let held = Arc::new(Mutex::new(Held::default()));

    feeder(&server, &held)
        .first_sync(Duration::from_secs(10))
        .await;

    let held = held.lock().unwrap();
    assert_eq!(held.headers.len(), 3);
    assert_eq!(held.tip, Some(2));
}

/// A BCHN that does not answer in time, or at all, never holds up the node:
/// the first round gives up and learns nothing.
#[tokio::test]
async fn the_first_sync_gives_up_on_a_slow_or_absent_bchn() {
    let slow = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"result": null, "error": null, "id": 0}))
                .set_delay(Duration::from_secs(30)),
        )
        .mount(&slow)
        .await;
    let held = Arc::new(Mutex::new(Held::default()));
    let started = std::time::Instant::now();
    feeder(&slow, &held)
        .first_sync(Duration::from_millis(200))
        .await;
    assert!(started.elapsed() < Duration::from_secs(10));

    let absent = BchHeaderFeeder::new(
        BitcoindRpcClient::new("http://127.0.0.1:9", "user", "pass").unwrap(),
        store_holding(Arc::clone(&held)),
        None,
    );
    absent.first_sync(Duration::from_secs(10)).await;

    assert!(held.lock().unwrap().headers.is_empty());
}

/// On one-minute blocks a store with nothing to link to learns until its
/// headers span the ticks it needs: 3 one-minute blocks for 180 ticks,
/// where one ten-minute block spans them. Mainnet's blocks dated after its
/// activation time switch by their own median time past, and the walk counts
/// ticks down from the ticks the node reports for its tip.
#[tokio::test]
async fn an_empty_store_on_one_minute_blocks_learns_until_the_span_is_covered() {
    for (first_time, tip_ticks, learned, interval) in [
        (1_810_400_000, 1_140, 3, 60),
        (1_700_000_000, 11_400, 1, 600),
    ] {
        let chain = chain_dated_from(20, 0, first_time);
        let server = bchn(&chain[19], &[]).await;
        for (height, header) in at_heights(&chain) {
            answer(
                &server,
                serde_json::json!({
                    "method": "getblockheader",
                    "params": [header.block_hash().to_string(), false]
                }),
                serde_json::json!(hex::encode(serialize(&header))),
            )
            .await;
            let reported = if height == 19 {
                serde_json::json!({ "height": height, "ticks": tip_ticks })
            } else {
                serde_json::json!({ "height": height })
            };
            report(&server, &header, reported).await;
        }
        let held = Arc::new(Mutex::new(Held::default()));
        let mut feeder = feeder(&server, &held);
        feeder.initial_header_ticks = 180;
        feeder.tick_schedule = TickSchedule::for_network(BitcoinCashNetwork::Mainnet);

        assert_eq!(feeder.sync_once().await, Ok(learned), "{first_time}");

        let held = held.lock().unwrap();
        for (depth, header) in chain.iter().rev().take(learned).enumerate() {
            let stored = held.headers[&header.block_hash()];
            assert_eq!(stored.height, 19 - depth as u32);
            assert_eq!(stored.ticks, tip_ticks - interval * depth as i64);
            assert_eq!(stored.next_interval, interval);
        }
    }
}

/// A new store's walk stores the tip's region first and the rest in chunks
/// as it goes back, newest first, each header with the ticks counted down
/// from the tip, down to the chain's first block, where they meet the ticks
/// worked out up from it.
#[tokio::test]
async fn a_first_walk_stores_the_tip_region_first_in_chunks() {
    let chain = chain_from_first_block(40, 0);
    let server = bchn(&chain[39], &at_heights(&chain)).await;
    let held = Arc::new(Mutex::new(Held::default()));
    let mut feeder = feeder(&server, &held);
    feeder.store_chunk = 5;

    assert_eq!(feeder.learn_from(chain[39].block_hash()).await, Ok(40));

    let held = held.lock().unwrap();
    // Each chunk is stored once the ten headers below it are walked; the
    // last write is everything from the first block up.
    let expected: Vec<Vec<u32>> = vec![
        (35..=39).rev().collect(),
        (30..=34).rev().collect(),
        (25..=29).rev().collect(),
        (20..=24).rev().collect(),
        (15..=19).rev().collect(),
        (0..=14).collect(),
    ];
    assert_eq!(held.writes, expected);
    for (height, header) in chain.iter().enumerate() {
        assert_eq!(
            held.headers[&header.block_hash()],
            known(height as u32, *header)
        );
    }
}

/// While a first walk goes on, the template relay's block, the tip, is
/// stored with the first chunk, and the relay's own walk of it returns
/// then: the first walk lets it in between chunks instead of holding the
/// lock to the end.
#[tokio::test]
async fn the_relay_is_not_held_up_by_a_first_walk() {
    let chain = chain_from_first_block(60, 0);
    let server = bchn_after(&chain[59], &at_heights(&chain), Duration::from_millis(20)).await;
    let held = Arc::new(Mutex::new(Held::default()));
    let mut walker = feeder(&server, &held);
    walker.store_chunk = 5;
    let relay = feeder(&server, &held);
    let tip = chain[59].block_hash();

    let walk = tokio::spawn(async move { walker.learn_from(tip).await });
    // Let the first walk take the lock before the relay asks.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(relay.learn_from(tip).await, Ok(0));
    assert!(held.lock().unwrap().headers.contains_key(&tip));
    assert!(!walk.is_finished(), "the relay waited for the whole walk");

    assert_eq!(walk.await.unwrap(), Ok(60));
    assert_eq!(held.lock().unwrap().headers.len(), 60);
}

/// A node reporting a next interval P2Pool does not work out gets an error
/// in the log, and P2Pool keeps its own value: the node is never followed.
#[tokio::test]
async fn a_disagreeing_node_report_is_logged_and_ignored() {
    let (log, _capture) = TestLog::capture();
    let chain = chain_from_first_block(4, 0);
    let server = bchn(&chain[3], &[]).await;
    for (height, header) in at_heights(&chain) {
        answer(
            &server,
            serde_json::json!({
                "method": "getblockheader",
                "params": [header.block_hash().to_string(), false]
            }),
            serde_json::json!(hex::encode(serialize(&header))),
        )
        .await;
        report(
            &server,
            &header,
            serde_json::json!({
                "height": height,
                "ticks": i64::from(height) * 600,
                "target_time": 600,
                "next_target_time": 60
            }),
        )
        .await;
    }
    let held = Arc::new(Mutex::new(Held::default()));

    assert_eq!(feeder(&server, &held).sync_once().await, Ok(4));

    assert_eq!(
        held.lock().unwrap().headers[&chain[3].block_hash()],
        known(3, chain[3])
    );
    let logged = log.text();
    assert!(logged.contains("ERROR"), "{logged}");
    assert!(
        logged.contains("next_target_time 60") && logged.contains("works out 600"),
        "{logged}"
    );
    assert!(!logged.contains("target_time 600 "), "{logged}");
}

/// The cross-check compares each value the node reports and skips those it
/// does not.
#[test]
fn report_disagreements_name_each_field_that_differs() {
    let tip = KnownBchHeader {
        height: 332_451,
        header: header(MAINNET_PAIRS[0].1),
        ticks: 199_470_060,
        next_interval: 60,
    };
    let summary = |ticks, target_time, next_target_time| BlockHeaderSummary {
        height: 332_451,
        next_block_size_limit: None,
        ticks,
        target_time,
        next_target_time,
    };
    assert!(report_disagreements(&summary(None, None, None), &tip, Some(60)).is_empty());
    assert!(
        report_disagreements(
            &summary(Some(199_470_060), Some(60), Some(60)),
            &tip,
            Some(60)
        )
        .is_empty()
    );
    let disagreements = report_disagreements(
        &summary(Some(199_470_600), Some(600), Some(60)),
        &tip,
        Some(60),
    );
    assert_eq!(disagreements.len(), 2);
    assert!(disagreements[0].contains("ticks 199470600"));
    assert!(disagreements[1].contains("target_time 600"));
    // An own interval P2Pool cannot tell is not compared.
    assert!(report_disagreements(&summary(None, Some(600), None), &tip, None).is_empty());
}

/// BCHN at the last of `served`, serving every header with its height and
/// reporting `tip_ticks` for the last, as a node with CHIP-2025-03 does.
async fn bchn_reporting(served: &[(u32, Header)], tip_ticks: Option<i64>) -> MockServer {
    let (tip_height, tip) = *served.last().unwrap();
    let server = bchn(&tip, &[]).await;
    for (height, header) in served {
        answer(
            &server,
            serde_json::json!({
                "method": "getblockheader",
                "params": [header.block_hash().to_string(), false]
            }),
            serde_json::json!(hex::encode(serialize(header))),
        )
        .await;
        let mut summary = serde_json::json!({ "height": height });
        if *height == tip_height
            && let Some(ticks) = tip_ticks
        {
            summary["ticks"] = serde_json::json!(ticks);
        }
        report(&server, header, summary).await;
    }
    server
}

/// A walk that stops part way, here on a BCHN error at height 30, keeps the
/// chunks it stored. The next round finds the run below the best block short
/// of the span and walks on below its lowest header, down to the chain's
/// first block, giving every header the values one whole walk gives it, and
/// indexes them.
#[tokio::test]
async fn a_walk_that_stopped_part_way_goes_on_in_the_next_round() {
    let chain = chain_from_first_block(60, 0);
    let served: Vec<(u32, Header)> = at_heights(&chain)
        .into_iter()
        .filter(|(height, _)| *height != 30)
        .collect();
    let server = bchn(&chain[59], &served).await;
    let held = Arc::new(Mutex::new(Held::default()));
    let mut feeder = feeder(&server, &held);
    feeder.store_chunk = 5;

    let stopped = feeder.sync_once().await;
    assert!(stopped.is_err(), "{stopped:?}");
    let stored = held.lock().unwrap().headers.len();
    assert!(stored > 0 && stored < 30, "{stored}");

    // BCHN answers for block 30 again.
    answer(
        &server,
        serde_json::json!({
            "method": "getblockheader",
            "params": [chain[30].block_hash().to_string(), false]
        }),
        serde_json::json!(hex::encode(serialize(&chain[30]))),
    )
    .await;
    assert_eq!(feeder.sync_once().await, Ok(60 - stored));

    let held = held.lock().unwrap();
    for (height, header) in chain.iter().enumerate() {
        assert_eq!(
            held.headers[&header.block_hash()],
            known(height as u32, *header)
        );
        assert_eq!(held.index[&(height as u32)], header.block_hash());
    }
    assert_eq!(held.tip, Some(59));
}

/// A walk that stops twice, here on BCHN errors at heights 40 and 20, stores
/// headers of the second stretch below a tip the index already has. The round
/// that ends the walk indexes those too.
#[tokio::test]
async fn a_walk_that_stopped_twice_leaves_no_gap_in_the_index() {
    let chain = chain_from_first_block(60, 0);
    let served: Vec<(u32, Header)> = at_heights(&chain)
        .into_iter()
        .filter(|(height, _)| *height != 40 && *height != 20)
        .collect();
    let server = bchn(&chain[59], &served).await;
    let held = Arc::new(Mutex::new(Held::default()));
    let mut feeder = feeder(&server, &held);
    feeder.store_chunk = 5;

    let stopped = feeder.sync_once().await;
    assert!(stopped.is_err(), "{stopped:?}");
    let first_stretch = held.lock().unwrap().headers.len();
    answer(
        &server,
        serde_json::json!({
            "method": "getblockheader",
            "params": [chain[40].block_hash().to_string(), false]
        }),
        serde_json::json!(hex::encode(serialize(&chain[40]))),
    )
    .await;
    // The walk goes on and stops again, which is logged and tried again.
    assert_eq!(feeder.sync_once().await, Ok(0));
    let both_stretches = held.lock().unwrap().headers.len();
    assert!(both_stretches > first_stretch, "{both_stretches}");
    answer(
        &server,
        serde_json::json!({
            "method": "getblockheader",
            "params": [chain[20].block_hash().to_string(), false]
        }),
        serde_json::json!(hex::encode(serialize(&chain[20]))),
    )
    .await;
    assert_eq!(feeder.sync_once().await, Ok(60 - both_stretches));

    let held = held.lock().unwrap();
    let not_indexed: Vec<u32> = at_heights(&chain)
        .into_iter()
        .filter(|(height, header)| held.index.get(height) != Some(&header.block_hash()))
        .map(|(height, _)| height)
        .collect();
    assert!(not_indexed.is_empty(), "{not_indexed:?}");
}

/// A gap in the index of a store from before, such as a node leaves that was
/// stopped twice during its first walk, is closed by the first round.
#[tokio::test]
async fn the_first_round_closes_a_gap_in_the_index() {
    let chain = chain_from_first_block(6, 0);
    let server = bchn(&chain[5], &[]).await;
    let best_chain: BTreeMap<u32, BlockHash> =
        (0..).zip(chain.iter().map(Header::block_hash)).collect();
    let held = Arc::new(Mutex::new(Held {
        headers: at_heights(&chain)
            .into_iter()
            .map(|(height, header)| (header.block_hash(), known(height, header)))
            .collect(),
        index: best_chain.clone(),
        tip: Some(5),
        ..Held::default()
    }));
    held.lock().unwrap().index.remove(&2);

    assert_eq!(feeder(&server, &held).sync_once().await, Ok(0));

    assert_eq!(held.lock().unwrap().index, best_chain);
}

/// The template relay walks a new store too, and rounds come while it does.
/// What it stores below the headers a round has indexed is indexed later.
#[tokio::test]
async fn headers_another_walk_stored_are_indexed_by_a_later_round() {
    let chain = chain_from_first_block(40, 0);
    let server = bchn(&chain[39], &[]).await;
    let known_chain = at_heights(&chain)
        .into_iter()
        .map(|(height, header)| (header.block_hash(), known(height, header)));
    let held = Arc::new(Mutex::new(Held {
        headers: known_chain.clone().skip(30).collect(),
        ..Held::default()
    }));
    let feeder = feeder(&server, &held);
    assert_eq!(feeder.sync_once().await, Ok(0));
    assert_eq!(held.lock().unwrap().index.len(), 10);

    held.lock().unwrap().headers.extend(known_chain);
    assert_eq!(feeder.sync_once().await, Ok(0));

    assert_eq!(held.lock().unwrap().index.len(), 40);
}

/// Once a round has found the whole span indexed, the next one looks at a new
/// block and the one below it.
#[tokio::test]
async fn a_later_round_looks_down_to_the_first_height_that_is_right() {
    let chain = chain_from_first_block(20, 0);
    let held = Arc::new(Mutex::new(Held::default()));
    let earlier = bchn(&chain[18], &at_heights(&chain)).await;
    assert_eq!(feeder(&earlier, &held).sync_once().await, Ok(19));
    let reads_before = held.lock().unwrap().index_reads;

    let later = bchn(&chain[19], &at_heights(&chain)).await;
    assert_eq!(feeder(&later, &held).sync_once().await, Ok(1));

    let held = held.lock().unwrap();
    assert_eq!(held.index_reads - reads_before, 2);
    assert_eq!(held.index[&19], chain[19].block_hash());
}

/// A node whose whole span is indexed falls far behind, and its walk to the
/// new best block stops twice. The next rounds go on with it all the same and
/// leave no gap.
#[tokio::test]
async fn a_walk_to_a_much_later_block_that_stopped_twice_leaves_no_gap() {
    let chain = chain_from_first_block(60, 0);
    let held = Arc::new(Mutex::new(Held::default()));
    let earlier = bchn(&chain[9], &at_heights(&chain)[..10]).await;
    assert_eq!(feeder(&earlier, &held).sync_once().await, Ok(10));

    let first_stop = bchn(&chain[59], &at_heights(&chain)[40..]).await;
    let mut stopped = feeder(&first_stop, &held);
    stopped.store_chunk = 5;
    let result = stopped.sync_once().await;
    assert!(result.is_err(), "{result:?}");
    let second_stop = bchn(&chain[59], &at_heights(&chain)[20..]).await;
    let mut stopped = feeder(&second_stop, &held);
    stopped.store_chunk = 5;
    assert_eq!(stopped.sync_once().await, Ok(0));
    let known_so_far = held.lock().unwrap().headers.len();
    assert!(known_so_far > 10 && known_so_far < 50, "{known_so_far}");

    let all = bchn(&chain[59], &at_heights(&chain)).await;
    assert_eq!(feeder(&all, &held).sync_once().await, Ok(60 - known_so_far));

    assert_eq!(held.lock().unwrap().index.len(), 60);
}

/// The best block falls back to the one the index ended at before a walk that
/// stopped part way, then returns. The index has forgotten what it had above
/// that block, so the walk is gone on with.
#[tokio::test]
async fn a_best_block_that_falls_back_and_returns_leaves_no_gap() {
    let chain = chain_from_first_block(40, 0);
    let held = Arc::new(Mutex::new(Held::default()));
    let earlier = bchn(&chain[9], &at_heights(&chain)[..10]).await;
    assert_eq!(feeder(&earlier, &held).sync_once().await, Ok(10));
    let stop = bchn(&chain[39], &at_heights(&chain)[20..]).await;
    let mut stopped = feeder(&stop, &held);
    stopped.store_chunk = 5;
    let result = stopped.sync_once().await;
    assert!(result.is_err(), "{result:?}");
    assert_eq!(stopped.sync_once().await, Ok(0));
    assert_eq!(held.lock().unwrap().tip, Some(39));

    assert_eq!(feeder(&earlier, &held).sync_once().await, Ok(0));
    assert_eq!(held.lock().unwrap().tip, Some(9));
    let returned = bchn(&chain[39], &at_heights(&chain)).await;
    let learned = feeder(&returned, &held).sync_once().await;

    assert!(learned.is_ok(), "{learned:?}");
    assert_eq!(held.lock().unwrap().index.len(), 40);
}

/// The index of a walk that stopped part way is written, and the write is
/// reported as failed. The next round looks at the whole span, so the walk is
/// gone on with.
#[tokio::test]
async fn an_index_write_reported_as_failed_leaves_no_gap() {
    let chain = chain_from_first_block(40, 0);
    let held = Arc::new(Mutex::new(Held::default()));
    let earlier = bchn(&chain[9], &at_heights(&chain)[..10]).await;
    assert_eq!(feeder(&earlier, &held).sync_once().await, Ok(10));
    let stop = bchn(&chain[39], &at_heights(&chain)[20..]).await;
    let mut stopped = feeder(&stop, &held);
    stopped.store_chunk = 5;
    let result = stopped.sync_once().await;
    assert!(result.is_err(), "{result:?}");
    held.lock().unwrap().index_write_fails = true;
    let failed = stopped.sync_once().await.unwrap_err();
    assert!(failed.contains("best-chain index"), "{failed}");
    assert_eq!(held.lock().unwrap().tip, Some(39));

    let all = bchn(&chain[39], &at_heights(&chain)).await;
    let learned = feeder(&all, &held).sync_once().await;

    assert!(learned.is_ok(), "{learned:?}");
    assert_eq!(held.lock().unwrap().index.len(), 40);
}

/// The block after which these tests pin mainnet's switch to one-minute
/// blocks, as a release would.
const TEST_SWITCH: u32 = 1_003_000;

/// Ticks of a mainnet block at `height`, after a switch after
/// [`TEST_SWITCH`].
fn ticks_after_test_switch(height: u32) -> i64 {
    600 * i64::from(TEST_SWITCH) + 60 * i64::from(height - TEST_SWITCH)
}

/// `length` linked mainnet headers from `first_height`, after a switch
/// after [`TEST_SWITCH`]: each dated on ASERT's schedule for its ticks, and
/// from the second on carrying the nBits mainnet's ASERT requires on its
/// parent's ticks. A chain whose difficulty fits those ticks and no others.
fn one_minute_mainnet_chain(length: u32, first_height: u32) -> Vec<Header> {
    let asert = BchAsert::MAINNET;
    let mut chain: Vec<Header> = Vec::new();
    for index in 0..length {
        let height = first_height + index;
        let time = asert.anchor_parent_time + ticks_after_test_switch(height)
            - 600 * i64::from(asert.anchor_height);
        let bits = match chain.last() {
            Some(parent) => asert
                .next_bits(
                    TickInfo {
                        ticks: ticks_after_test_switch(height - 1),
                        next_interval: 60,
                    },
                    parent.time,
                )
                .unwrap(),
            // Its parent is never walked.
            None => CompactTarget::from_consensus(0x1802_0000),
        };
        chain.push(Header {
            version: Version::from_consensus(0x2000_0000),
            prev_blockhash: chain
                .last()
                .map_or(BlockHash::from_byte_array([0x77; 32]), Header::block_hash),
            merkle_root: TxMerkleNode::from_byte_array([index as u8; 32]),
            time: u32::try_from(time).unwrap(),
            bits,
            nonce: 0,
        });
    }
    chain
}

/// A first walk's starting ticks must give the chain's own nBits before
/// anything is stored: the node's report where it does, else the pins where
/// they do, and nothing where neither does. Here mainnet after its switch:
/// with the switch not pinned the pins give ten-minute ticks, which the
/// chain's nBits refute, as they refute a report one block off.
#[tokio::test]
async fn a_first_walks_starting_ticks_must_give_the_chains_nbits() {
    let first_height = 1_005_339;
    let chain = one_minute_mainnet_chain(30, first_height);
    let served: Vec<(u32, Header)> = chain
        .iter()
        .enumerate()
        .map(|(index, header)| (first_height + index as u32, *header))
        .collect();
    let (tip_height, tip) = *served.last().unwrap();
    let ticks = ticks_after_test_switch(tip_height);
    let unpinned = TickSchedule::for_network(BitcoinCashNetwork::Mainnet);
    let pinned = unpinned
        .with_switch(crate::shares::bch_asert::IntervalSwitch {
            height: TEST_SWITCH,
            interval: 60,
        })
        .unwrap();
    assert_eq!(pinned.ticks(tip_height), ticks);
    assert_ne!(unpinned.ticks(tip_height), ticks);

    for (schedule, reported, stored) in [
        (unpinned, Some(ticks), true),
        (pinned, None, true),
        (pinned, Some(ticks + 540), true),
        (unpinned, None, false),
        (unpinned, Some(ticks + 540), false),
    ] {
        let case = format!("pinned {}, reported {reported:?}", schedule == pinned);
        let server = bchn_reporting(&served, reported).await;
        let held = Arc::new(Mutex::new(Held::default()));
        let mut feeder = feeder(&server, &held);
        feeder.tick_schedule = schedule;
        feeder.rules = Some(BchHeaderRules::for_network(BitcoinCashNetwork::Mainnet));
        feeder.initial_header_ticks = 15 * 60;

        let learned = feeder.learn_from(tip.block_hash()).await;

        let held = held.lock().unwrap();
        if stored {
            assert_eq!(learned, Ok(15), "{case}");
            for (depth, header) in chain.iter().rev().take(15).enumerate() {
                let known = held.headers[&header.block_hash()];
                assert_eq!(known.ticks, ticks - 60 * depth as i64, "{case}");
                assert_eq!(known.next_interval, 60, "{case}");
            }
        } else {
            let error = learned.unwrap_err();
            assert!(error.contains("cannot tell the ticks"), "{case}: {error}");
            assert!(held.headers.is_empty(), "{case}");
        }
    }
}

/// A node that reports the fewest ticks a block at the tip's height can have.
/// They are below the ASERT anchor's, where no nBits judge them, and counted
/// down they would fall below zero, which the store cannot read back. The
/// walk does not take them and counts from the pins.
#[tokio::test]
async fn a_first_walk_refuses_reported_ticks_below_the_anchors() {
    let first_height = 1_005_339;
    let chain = one_minute_mainnet_chain(30, first_height);
    let served: Vec<(u32, Header)> = (first_height..).zip(chain.iter().copied()).collect();
    let (tip_height, tip) = *served.last().unwrap();
    let server = bchn_reporting(&served, Some(i64::from(tip_height))).await;
    let held = Arc::new(Mutex::new(Held::default()));
    let mut feeder = feeder(&server, &held);
    feeder.tick_schedule = TickSchedule::for_network(BitcoinCashNetwork::Mainnet)
        .with_switch(crate::shares::bch_asert::IntervalSwitch {
            height: TEST_SWITCH,
            interval: 60,
        })
        .unwrap();
    feeder.rules = Some(BchHeaderRules::for_network(BitcoinCashNetwork::Mainnet));
    feeder.initial_header_ticks = 15 * 60;

    let learned = feeder.learn_from(tip.block_hash()).await;

    assert_eq!(learned, Ok(15));
    assert_eq!(
        held.lock().unwrap().headers[&tip.block_hash()].ticks,
        ticks_after_test_switch(tip_height)
    );
}

/// A new block on a known parent takes its ticks from the parent. Impossible
/// ones from the node are logged and do not keep the block from being known,
/// or its work would be withdrawn.
#[tokio::test]
async fn a_new_block_with_impossible_reported_ticks_is_learned() {
    let (log, _capture) = TestLog::capture();
    let [parent, tip, _] = mainnet_chain();
    let server = bchn_reporting(&[(661_648, tip)], Some(i64::MAX)).await;
    let held = Arc::new(Mutex::new(Held::default()));
    held.lock()
        .unwrap()
        .headers
        .insert(parent.block_hash(), known(661_647, parent));

    let learned = feeder(&server, &held).learn_from(tip.block_hash()).await;

    assert_eq!(learned, Ok(1));
    assert_eq!(
        held.lock().unwrap().headers[&tip.block_hash()],
        known(661_648, tip)
    );
    let logged = log.text();
    assert!(
        logged.contains("ERROR") && logged.contains("ticks 9223372036854775807"),
        "{logged}"
    );
}

/// Blocks 600 seconds apart from 12,000 seconds before mainnet's activation
/// time: block 25 is the first whose median time past (block 20's time)
/// reaches it, so its next block is one minute.
fn chain_across_mainnet_activation() -> Vec<Header> {
    chain_dated_from(40, 0, 1_810_382_400 - 12_000)
}

/// The values one walk from the chain's first block gives `header`, at
/// `height` of [`chain_across_mainnet_activation`].
fn across_activation(height: u32, header: Header) -> KnownBchHeader {
    let blocks = i64::from(height);
    KnownBchHeader {
        height,
        header,
        ticks: if blocks <= 25 {
            600 * blocks
        } else {
            15_000 + 60 * (blocks - 25)
        },
        next_interval: if blocks >= 25 { 60 } else { 600 },
    }
}

/// Every way a node learns a chain across mainnet's activation gives each
/// header the same values: one walk down to the chain's first block, a first
/// walk counted down from the tip's ticks over the switch, where each
/// header's ticks are the block above's less its own next interval, and a
/// walk up from a known header below the switch, whose first headers' median
/// time past needs the known header's ancestors.
#[tokio::test]
async fn walks_across_mainnets_activation_agree_however_they_start() {
    let chain = chain_across_mainnet_activation();
    let served = at_heights(&chain);
    let mainnet = TickSchedule::for_network(BitcoinCashNetwork::Mainnet);
    let expected = |height: u32| across_activation(height, chain[height as usize]);

    // Down to the first block.
    let server = bchn_reporting(&served, None).await;
    let held = Arc::new(Mutex::new(Held::default()));
    let mut whole = feeder(&server, &held);
    whole.tick_schedule = mainnet;
    assert_eq!(whole.learn_from(chain[39].block_hash()).await, Ok(40));
    for height in 0..40 {
        assert_eq!(
            held.lock().unwrap().headers[&chain[height as usize].block_hash()],
            expected(height),
            "whole walk, block {height}"
        );
    }

    // Counted down from the tip's ticks, stopping at block 23.
    let server = bchn_reporting(&served, Some(expected(39).ticks)).await;
    let held = Arc::new(Mutex::new(Held::default()));
    let mut counted = feeder(&server, &held);
    counted.tick_schedule = mainnet;
    counted.initial_header_ticks = 1_500;
    assert_eq!(counted.learn_from(chain[39].block_hash()).await, Ok(16));
    for height in 24..40 {
        assert_eq!(
            held.lock().unwrap().headers[&chain[height as usize].block_hash()],
            expected(height),
            "counted down, block {height}"
        );
    }

    // Up from block 22, known with its ancestors.
    let server = bchn_reporting(&served, None).await;
    let held = Arc::new(Mutex::new(Held::default()));
    for height in 0..=22 {
        held.lock()
            .unwrap()
            .headers
            .insert(chain[height as usize].block_hash(), expected(height));
    }
    let mut up = feeder(&server, &held);
    up.tick_schedule = mainnet;
    assert_eq!(up.learn_from(chain[39].block_hash()).await, Ok(17));
    for height in 23..40 {
        assert_eq!(
            held.lock().unwrap().headers[&chain[height as usize].block_hash()],
            expected(height),
            "up from a known header, block {height}"
        );
    }
}

/// A long walk counted down from wrong starting ticks, which no nBits check
/// catches here (no rules, as on regtest), stores chunks with them; once it
/// reaches a known header, the values worked up from that header win: every
/// walked header is stored again with them, and the disagreement is logged.
#[tokio::test]
async fn a_walk_reaching_a_known_header_keeps_the_values_worked_up_from_it() {
    let (log, _capture) = TestLog::capture();
    let chain = chain_from_first_block(40, 0);
    let served = at_heights(&chain);
    let server = bchn_reporting(&served, Some(39 * 600 - 540)).await;
    let held = Arc::new(Mutex::new(Held::default()));
    for (height, header) in chain.iter().enumerate().take(10) {
        held.lock()
            .unwrap()
            .headers
            .insert(header.block_hash(), known(height as u32, *header));
    }
    let mut feeder = feeder(&server, &held);
    feeder.store_chunk = 5;

    assert_eq!(
        feeder.learn_from(chain[39].block_hash()).await,
        Ok(4 * 5 + 30)
    );

    let held = held.lock().unwrap();
    // Chunks of five counted down from the wrong ticks, then all 30 walked
    // headers again, worked up from block 9.
    assert_eq!(held.writes.len(), 5);
    assert_eq!(held.writes[4], (10..=39).collect::<Vec<u32>>());
    for (height, header) in chain.iter().enumerate() {
        assert_eq!(
            held.headers[&header.block_hash()],
            known(height as u32, *header)
        );
    }
    let logged = log.text();
    assert!(logged.contains("keeps the values worked up"), "{logged}");
}

/// One failed verbose `getblockheader` for a new template's parent must not
/// leave the parent unknown and make the notifier withdraw mining work: the
/// relay retries quickly, learns the header on the next call, and the
/// notifier publishes the new template without withdrawing.
#[tokio::test]
async fn one_failed_verbose_header_call_keeps_miners_working() {
    let chain = chain_from_first_block(3, 0);
    let server = bchn(&chain[2], &at_heights(&chain)).await;
    Mock::given(method("POST"))
        .and(body_partial_json(serde_json::json!({
            "method": "getblockheader",
            "params": [chain[2].block_hash().to_string(), true]
        })))
        .respond_with(ResponseTemplate::new(503).set_body_string("busy"))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;

    let held = Arc::new(Mutex::new(Held::default()));
    {
        let mut locked = held.lock().unwrap();
        locked
            .headers
            .insert(chain[0].block_hash(), known(0, chain[0]));
        locked
            .headers
            .insert(chain[1].block_hash(), known(1, chain[1]));
    }

    let (template_tx, mut template_rx) = watch::channel(None);
    let (input_tx, input_rx) = mpsc::channel(4);
    let (notify_tx, notify_rx) = mpsc::channel(4);

    let genesis = genesis_for_tests();
    let genesis_hash = genesis.block_hash();
    let genesis_header = genesis.header.clone();
    let mut notify_store = ChainStoreHandle::default();
    let notify_reads = Arc::clone(&held);
    notify_store
        .expect_get_bch_header()
        .returning(move |hash| Ok(notify_reads.lock().unwrap().headers.get(hash).copied()));
    notify_store
        .expect_get_mining_base_and_uncles()
        .returning(move || Ok((genesis_hash, vec![])));
    notify_store.expect_get_asert_parent().returning(|_| {
        let header = genesis_for_tests().header;
        Ok(AsertParent::from_header(&header, 0, header.time))
    });
    notify_store
        .expect_get_share_header()
        .returning(|_| Ok(genesis_for_tests().header));
    notify_store
        .expect_chain_difficulty_for_prev()
        .returning(|_| None);
    notify_store
        .expect_get_confirmed_headers_in_range()
        .returning(|_, _| Ok(vec![]));

    let mut config = StratumConfig::new_for_test_default().parse().unwrap();
    config.chain = Chain::BitcoinCash;
    config.bitcoin_cash_network = Some(BitcoinCashNetwork::Regtest);
    let address = PayoutAddress::from(Address::p2pkh(
        PubkeyHash::from_byte_array([0x22; 20]),
        Network::Regtest,
    ));
    let mut payout = MockPayoutDistribution::default();
    payout.expect_pplns_weights().returning(|| None);
    payout.expect_pays_paying_share_alone().returning(|| false);
    payout
        .expect_get_output_distribution()
        .returning(move |store, _, paying_block, amount, _| {
            let bch_prev = paying_block
                .bch_prev
                .expect("BCH paying block carries previous block hash");
            if store
                .get_bch_header(&bch_prev)
                .map_err(|error| error.to_string())?
                .is_none()
            {
                return Err(format!("unknown BCH parent {bch_prev}").into());
            }
            Ok(CoinbasePayouts::direct(vec![OutputPair {
                address: address.clone(),
                amount,
            }]))
        });

    let pool_difficulty = PoolDifficulty::new(genesis_header.bits, genesis_header.time, 0);
    let relay = tokio::spawn(relay_templates_learning_prevs(
        BitcoindRpcClient::new(&server.uri(), "user", "pass").unwrap(),
        store_holding(Arc::clone(&held)),
        Some(BitcoinCashNetwork::Regtest),
        input_rx,
        notify_tx,
        None,
    ));
    let notifier = tokio::spawn(async move {
        start_notify(
            notify_rx,
            template_tx,
            notify_store,
            &config,
            NodeCoinbaseTag::new("", "", test_share_chain_id()),
            Box::new(payout),
            pool_difficulty,
            PoolTransactionCache::new(),
            None,
            None,
            start_tracker_actor(),
        )
        .await;
    });

    let base_template: BlockTemplate = serde_json::from_str(include_str!(
        "../../../../bitcoindrpc/test_data/bchn-regtest-template.json"
    ))
    .unwrap();
    let mut first_template = base_template.clone();
    first_template.previousblockhash = chain[1].block_hash().to_string();
    first_template.height = 2;
    input_tx
        .send(NotifyCmd::SendToAll {
            template: Arc::new(first_template),
        })
        .await
        .unwrap();
    timeout(Duration::from_secs(5), template_rx.changed())
        .await
        .unwrap()
        .unwrap();
    assert!(template_rx.borrow_and_update().is_some());

    let mut next_template = base_template;
    next_template.previousblockhash = chain[2].block_hash().to_string();
    next_template.height = 3;
    input_tx
        .send(NotifyCmd::SendToAll {
            template: Arc::new(next_template),
        })
        .await
        .unwrap();
    timeout(Duration::from_secs(5), template_rx.changed())
        .await
        .expect("notifier must publish work after the retry learns the parent")
        .unwrap();
    let prepared = template_rx
        .borrow_and_update()
        .clone()
        .expect("one failed header call must not withdraw mining work");
    assert_eq!(
        prepared.template().previousblockhash,
        chain[2].block_hash().to_string()
    );
    assert!(
        held.lock()
            .unwrap()
            .headers
            .contains_key(&chain[2].block_hash())
    );

    drop(input_tx);
    relay.await.unwrap();
    notifier.await.unwrap();
}

/// One failed raw `getblockheader` during the walk for a new template's
/// parent must also recover on retry and keep miners working.
#[tokio::test]
async fn one_failed_raw_header_call_keeps_miners_working() {
    let chain = chain_from_first_block(3, 0);
    let server = bchn(&chain[2], &at_heights(&chain)).await;
    Mock::given(method("POST"))
        .and(body_partial_json(serde_json::json!({
            "method": "getblockheader",
            "params": [chain[2].block_hash().to_string(), false]
        })))
        .respond_with(ResponseTemplate::new(503).set_body_string("busy"))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;

    let held = Arc::new(Mutex::new(Held::default()));
    {
        let mut locked = held.lock().unwrap();
        locked
            .headers
            .insert(chain[0].block_hash(), known(0, chain[0]));
        locked
            .headers
            .insert(chain[1].block_hash(), known(1, chain[1]));
    }

    let (template_tx, mut template_rx) = watch::channel(None);
    let (input_tx, input_rx) = mpsc::channel(4);
    let (notify_tx, notify_rx) = mpsc::channel(4);

    let genesis = genesis_for_tests();
    let genesis_hash = genesis.block_hash();
    let genesis_header = genesis.header.clone();
    let mut notify_store = ChainStoreHandle::default();
    let notify_reads = Arc::clone(&held);
    notify_store
        .expect_get_bch_header()
        .returning(move |hash| Ok(notify_reads.lock().unwrap().headers.get(hash).copied()));
    notify_store
        .expect_get_mining_base_and_uncles()
        .returning(move || Ok((genesis_hash, vec![])));
    notify_store.expect_get_asert_parent().returning(|_| {
        let header = genesis_for_tests().header;
        Ok(AsertParent::from_header(&header, 0, header.time))
    });
    notify_store
        .expect_get_share_header()
        .returning(|_| Ok(genesis_for_tests().header));
    notify_store
        .expect_chain_difficulty_for_prev()
        .returning(|_| None);
    notify_store
        .expect_get_confirmed_headers_in_range()
        .returning(|_, _| Ok(vec![]));

    let mut config = StratumConfig::new_for_test_default().parse().unwrap();
    config.chain = Chain::BitcoinCash;
    config.bitcoin_cash_network = Some(BitcoinCashNetwork::Regtest);
    let address = PayoutAddress::from(Address::p2pkh(
        PubkeyHash::from_byte_array([0x22; 20]),
        Network::Regtest,
    ));
    let mut payout = MockPayoutDistribution::default();
    payout.expect_pplns_weights().returning(|| None);
    payout.expect_pays_paying_share_alone().returning(|| false);
    payout
        .expect_get_output_distribution()
        .returning(move |store, _, paying_block, amount, _| {
            let bch_prev = paying_block
                .bch_prev
                .expect("BCH paying block carries previous block hash");
            if store
                .get_bch_header(&bch_prev)
                .map_err(|error| error.to_string())?
                .is_none()
            {
                return Err(format!("unknown BCH parent {bch_prev}").into());
            }
            Ok(CoinbasePayouts::direct(vec![OutputPair {
                address: address.clone(),
                amount,
            }]))
        });

    let pool_difficulty = PoolDifficulty::new(genesis_header.bits, genesis_header.time, 0);
    let relay = tokio::spawn(relay_templates_learning_prevs(
        BitcoindRpcClient::new(&server.uri(), "user", "pass").unwrap(),
        store_holding(Arc::clone(&held)),
        Some(BitcoinCashNetwork::Regtest),
        input_rx,
        notify_tx,
        None,
    ));
    let notifier = tokio::spawn(async move {
        start_notify(
            notify_rx,
            template_tx,
            notify_store,
            &config,
            NodeCoinbaseTag::new("", "", test_share_chain_id()),
            Box::new(payout),
            pool_difficulty,
            PoolTransactionCache::new(),
            None,
            None,
            start_tracker_actor(),
        )
        .await;
    });

    let base_template: BlockTemplate = serde_json::from_str(include_str!(
        "../../../../bitcoindrpc/test_data/bchn-regtest-template.json"
    ))
    .unwrap();
    let mut first_template = base_template.clone();
    first_template.previousblockhash = chain[1].block_hash().to_string();
    first_template.height = 2;
    input_tx
        .send(NotifyCmd::SendToAll {
            template: Arc::new(first_template),
        })
        .await
        .unwrap();
    timeout(Duration::from_secs(5), template_rx.changed())
        .await
        .unwrap()
        .unwrap();
    assert!(template_rx.borrow_and_update().is_some());

    let mut next_template = base_template;
    next_template.previousblockhash = chain[2].block_hash().to_string();
    next_template.height = 3;
    input_tx
        .send(NotifyCmd::SendToAll {
            template: Arc::new(next_template),
        })
        .await
        .unwrap();
    timeout(Duration::from_secs(5), template_rx.changed())
        .await
        .expect("notifier must publish work after the retry learns the parent")
        .unwrap();
    let prepared = template_rx
        .borrow_and_update()
        .clone()
        .expect("one failed raw header call must not withdraw mining work");
    assert_eq!(
        prepared.template().previousblockhash,
        chain[2].block_hash().to_string()
    );
    assert!(
        held.lock()
            .unwrap()
            .headers
            .contains_key(&chain[2].block_hash())
    );

    drop(input_tx);
    relay.await.unwrap();
    notifier.await.unwrap();
}

/// When the node keeps refusing `getblockheader`, the relay stops after its
/// short retry cap and the notifier withdraws mining work rather than mining
/// on an unknown parent.
#[tokio::test]
async fn persistent_header_failure_still_withdraws_mining_work() {
    let chain = chain_from_first_block(3, 0);
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_partial_json(serde_json::json!({
            "method": "getblockheader"
        })))
        .respond_with(ResponseTemplate::new(503).set_body_string("busy"))
        .mount(&server)
        .await;

    let held = Arc::new(Mutex::new(Held::default()));
    {
        let mut locked = held.lock().unwrap();
        locked
            .headers
            .insert(chain[0].block_hash(), known(0, chain[0]));
        locked
            .headers
            .insert(chain[1].block_hash(), known(1, chain[1]));
    }

    let (template_tx, mut template_rx) = watch::channel(None);
    let (input_tx, input_rx) = mpsc::channel(4);
    let (notify_tx, notify_rx) = mpsc::channel(4);

    let genesis = genesis_for_tests();
    let genesis_hash = genesis.block_hash();
    let genesis_header = genesis.header.clone();
    let mut notify_store = ChainStoreHandle::default();
    let notify_reads = Arc::clone(&held);
    notify_store
        .expect_get_bch_header()
        .returning(move |hash| Ok(notify_reads.lock().unwrap().headers.get(hash).copied()));
    notify_store
        .expect_get_mining_base_and_uncles()
        .returning(move || Ok((genesis_hash, vec![])));
    notify_store.expect_get_asert_parent().returning(|_| {
        let header = genesis_for_tests().header;
        Ok(AsertParent::from_header(&header, 0, header.time))
    });
    notify_store
        .expect_get_share_header()
        .returning(|_| Ok(genesis_for_tests().header));
    notify_store
        .expect_chain_difficulty_for_prev()
        .returning(|_| None);
    notify_store
        .expect_get_confirmed_headers_in_range()
        .returning(|_, _| Ok(vec![]));

    let mut config = StratumConfig::new_for_test_default().parse().unwrap();
    config.chain = Chain::BitcoinCash;
    config.bitcoin_cash_network = Some(BitcoinCashNetwork::Regtest);
    let address = PayoutAddress::from(Address::p2pkh(
        PubkeyHash::from_byte_array([0x22; 20]),
        Network::Regtest,
    ));
    let mut payout = MockPayoutDistribution::default();
    payout.expect_pplns_weights().returning(|| None);
    payout.expect_pays_paying_share_alone().returning(|| false);
    payout
        .expect_get_output_distribution()
        .returning(move |store, _, paying_block, amount, _| {
            let bch_prev = paying_block
                .bch_prev
                .expect("BCH paying block carries previous block hash");
            if store
                .get_bch_header(&bch_prev)
                .map_err(|error| error.to_string())?
                .is_none()
            {
                return Err(format!("unknown BCH parent {bch_prev}").into());
            }
            Ok(CoinbasePayouts::direct(vec![OutputPair {
                address: address.clone(),
                amount,
            }]))
        });

    let pool_difficulty = PoolDifficulty::new(genesis_header.bits, genesis_header.time, 0);
    let relay = tokio::spawn(relay_templates_learning_prevs(
        BitcoindRpcClient::new(&server.uri(), "user", "pass").unwrap(),
        store_holding(Arc::clone(&held)),
        Some(BitcoinCashNetwork::Regtest),
        input_rx,
        notify_tx,
        None,
    ));
    let notifier = tokio::spawn(async move {
        start_notify(
            notify_rx,
            template_tx,
            notify_store,
            &config,
            NodeCoinbaseTag::new("", "", test_share_chain_id()),
            Box::new(payout),
            pool_difficulty,
            PoolTransactionCache::new(),
            None,
            None,
            start_tracker_actor(),
        )
        .await;
    });

    let base_template: BlockTemplate = serde_json::from_str(include_str!(
        "../../../../bitcoindrpc/test_data/bchn-regtest-template.json"
    ))
    .unwrap();
    let mut first_template = base_template.clone();
    first_template.previousblockhash = chain[1].block_hash().to_string();
    first_template.height = 2;
    input_tx
        .send(NotifyCmd::SendToAll {
            template: Arc::new(first_template),
        })
        .await
        .unwrap();
    timeout(Duration::from_secs(5), template_rx.changed())
        .await
        .unwrap()
        .unwrap();
    assert!(template_rx.borrow_and_update().is_some());

    let mut next_template = base_template;
    next_template.previousblockhash = chain[2].block_hash().to_string();
    next_template.height = 3;
    input_tx
        .send(NotifyCmd::SendToAll {
            template: Arc::new(next_template),
        })
        .await
        .unwrap();
    timeout(Duration::from_secs(5), template_rx.changed())
        .await
        .expect("notifier must withdraw work when the parent stays unknown")
        .unwrap();
    assert!(
        template_rx.borrow_and_update().is_none(),
        "must never mine on an unknown parent"
    );
    assert!(
        !held
            .lock()
            .unwrap()
            .headers
            .contains_key(&chain[2].block_hash())
    );
    assert_eq!(
        header_requests(&server).await,
        usize::try_from(TEMPLATE_PARENT_ATTEMPTS).unwrap(),
        "retries must stop at TEMPLATE_PARENT_ATTEMPTS"
    );

    drop(input_tx);
    relay.await.unwrap();
    notifier.await.unwrap();
}

/// When the first header attempt already spends longer than
/// `TEMPLATE_PARENT_RETRY_LIMIT`, the relay stops without sending another
/// request and the notifier withdraws mining work.
#[tokio::test]
async fn slow_header_failure_stops_at_retry_limit_and_withdraws_work() {
    let chain = chain_from_first_block(3, 0);
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_partial_json(serde_json::json!({
            "method": "getblockheader"
        })))
        .respond_with(
            ResponseTemplate::new(503)
                .set_body_string("busy")
                .set_delay(TEMPLATE_PARENT_RETRY_LIMIT + Duration::from_millis(100)),
        )
        .mount(&server)
        .await;

    let held = Arc::new(Mutex::new(Held::default()));
    {
        let mut locked = held.lock().unwrap();
        locked
            .headers
            .insert(chain[0].block_hash(), known(0, chain[0]));
        locked
            .headers
            .insert(chain[1].block_hash(), known(1, chain[1]));
    }

    let (template_tx, mut template_rx) = watch::channel(None);
    let (input_tx, input_rx) = mpsc::channel(4);
    let (notify_tx, notify_rx) = mpsc::channel(4);

    let genesis = genesis_for_tests();
    let genesis_hash = genesis.block_hash();
    let genesis_header = genesis.header.clone();
    let mut notify_store = ChainStoreHandle::default();
    let notify_reads = Arc::clone(&held);
    notify_store
        .expect_get_bch_header()
        .returning(move |hash| Ok(notify_reads.lock().unwrap().headers.get(hash).copied()));
    notify_store
        .expect_get_mining_base_and_uncles()
        .returning(move || Ok((genesis_hash, vec![])));
    notify_store.expect_get_asert_parent().returning(|_| {
        let header = genesis_for_tests().header;
        Ok(AsertParent::from_header(&header, 0, header.time))
    });
    notify_store
        .expect_get_share_header()
        .returning(|_| Ok(genesis_for_tests().header));
    notify_store
        .expect_chain_difficulty_for_prev()
        .returning(|_| None);
    notify_store
        .expect_get_confirmed_headers_in_range()
        .returning(|_, _| Ok(vec![]));

    let mut config = StratumConfig::new_for_test_default().parse().unwrap();
    config.chain = Chain::BitcoinCash;
    config.bitcoin_cash_network = Some(BitcoinCashNetwork::Regtest);
    let address = PayoutAddress::from(Address::p2pkh(
        PubkeyHash::from_byte_array([0x22; 20]),
        Network::Regtest,
    ));
    let mut payout = MockPayoutDistribution::default();
    payout.expect_pplns_weights().returning(|| None);
    payout.expect_pays_paying_share_alone().returning(|| false);
    payout
        .expect_get_output_distribution()
        .returning(move |store, _, paying_block, amount, _| {
            let bch_prev = paying_block
                .bch_prev
                .expect("BCH paying block carries previous block hash");
            if store
                .get_bch_header(&bch_prev)
                .map_err(|error| error.to_string())?
                .is_none()
            {
                return Err(format!("unknown BCH parent {bch_prev}").into());
            }
            Ok(CoinbasePayouts::direct(vec![OutputPair {
                address: address.clone(),
                amount,
            }]))
        });

    let pool_difficulty = PoolDifficulty::new(genesis_header.bits, genesis_header.time, 0);
    let relay = tokio::spawn(relay_templates_learning_prevs(
        BitcoindRpcClient::new(&server.uri(), "user", "pass").unwrap(),
        store_holding(Arc::clone(&held)),
        Some(BitcoinCashNetwork::Regtest),
        input_rx,
        notify_tx,
        None,
    ));
    let notifier = tokio::spawn(async move {
        start_notify(
            notify_rx,
            template_tx,
            notify_store,
            &config,
            NodeCoinbaseTag::new("", "", test_share_chain_id()),
            Box::new(payout),
            pool_difficulty,
            PoolTransactionCache::new(),
            None,
            None,
            start_tracker_actor(),
        )
        .await;
    });

    let base_template: BlockTemplate = serde_json::from_str(include_str!(
        "../../../../bitcoindrpc/test_data/bchn-regtest-template.json"
    ))
    .unwrap();
    let mut first_template = base_template.clone();
    first_template.previousblockhash = chain[1].block_hash().to_string();
    first_template.height = 2;
    input_tx
        .send(NotifyCmd::SendToAll {
            template: Arc::new(first_template),
        })
        .await
        .unwrap();
    timeout(Duration::from_secs(5), template_rx.changed())
        .await
        .unwrap()
        .unwrap();
    assert!(template_rx.borrow_and_update().is_some());

    let mut next_template = base_template;
    next_template.previousblockhash = chain[2].block_hash().to_string();
    next_template.height = 3;
    input_tx
        .send(NotifyCmd::SendToAll {
            template: Arc::new(next_template),
        })
        .await
        .unwrap();
    timeout(Duration::from_secs(5), template_rx.changed())
        .await
        .expect("notifier must withdraw work after a slow header failure")
        .unwrap();
    assert!(
        template_rx.borrow_and_update().is_none(),
        "must never mine on an unknown parent"
    );
    assert_eq!(
        header_requests(&server).await,
        1,
        "a slow failure past TEMPLATE_PARENT_RETRY_LIMIT must not send extra retries"
    );

    drop(input_tx);
    relay.await.unwrap();
    notifier.await.unwrap();
}
