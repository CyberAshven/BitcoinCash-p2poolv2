// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The found-block rule (`found-block-on-chain`) against a real regtest
//! node: Knuth, and BCHN as a second backend.
//!
//! The test mines real blocks on the node's tip `T`:
//!
//! - `B1` on `T`, which the node accepts;
//! - `O` on `T` after `B1`, which loses the orphan race: the node keeps `B1`;
//! - `W` on `B1`, never submitted: a withheld block;
//! - `X` on `B1`, whose coinbase claims one satoshi more than the block
//!   earns, which the node refuses;
//! - `B2` on `B1`, which the node accepts.
//!
//! A share chain on the regtest mini genesis then carries one share for each
//! of these blocks, and a share on `B2` that found no block, each paying its
//! own miner. The window of the node's next block, on `B2`, is the one a
//! node builds: Bitcoin Cash's with regtest's header rules, which know `T`,
//! `B1` and `B2`. It pays the shares that found `B1` and `B2` and the share
//! that found none. The shares that found `O`, `W` and `X` keep their place
//! in the window and earn nothing. The coinbase it builds is mined on the
//! node and read back.
//!
//! The test prints each share's weight on `found block rule:` lines before
//! it checks anything, so a run on a build without the rule shows every
//! share paid. It needs a regtest node and is ignored by default; the nightly
//! sim workflow runs it with the other `node_regtest` tests, on Knuth and on
//! BCHN:
//!
//! ```text
//! P2POOL_TEST_NODE_RPC_URL=http://127.0.0.1:18443 \
//! P2POOL_TEST_NODE_RPC_USER=user P2POOL_TEST_NODE_RPC_PASSWORD=password \
//! cargo nextest run -p p2poolv2_tests --run-ignored only \
//!     -E 'test(node_regtest_found_block_rule)' -j 1
//! ```

use crate::payout_tree_regtest_test::{NextBlock, call, mine_coinbase, next_block, regtest_node};
use bitcoin::absolute::LockTime;
use bitcoin::block::{Header, Version as BlockVersion};
use bitcoin::consensus::encode::{deserialize_hex, serialize_hex};
use bitcoin::hashes::Hash;
use bitcoin::script::{Builder, PushBytes};
use bitcoin::transaction::Version;
use bitcoin::{
    Address, Amount, Block, BlockHash, OutPoint, PubkeyHash, ScriptBuf, Sequence, Transaction,
    TxIn, TxMerkleNode, TxOut, Witness,
};
use bitcoindrpc::BitcoindRpcClient;
use p2poolv2_lib::accounting::payout::coinbase_budget::PayoutSplit;
use p2poolv2_lib::accounting::payout::payout_distribution::build_pplns_outputs;
use p2poolv2_lib::accounting::payout::sharechain_pplns::PplnsWindow;
use p2poolv2_lib::accounting::payout::sharechain_pplns::pplns_window::{
    PayingBlock, bitcoin_block_difficulty,
};
use p2poolv2_lib::address::bch_share::BchShareNetwork;
use p2poolv2_lib::config::{BitcoinCashNetwork, Chain, PayoutAddress};
use p2poolv2_lib::shares::bch_genesis;
use p2poolv2_lib::shares::bch_headers::{BchHeaderRules, KnownBchHeader};
use p2poolv2_lib::shares::share_block::ShareBlock;
use p2poolv2_lib::shares::share_version::BCH_SHARE_VERSION;
use p2poolv2_lib::test_utils::{TestShareBlockBuilder, setup_test_chain_store_handle};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::str::FromStr;

/// The legacy network Bitcoin Cash regtest payout addresses and difficulty
/// use, `BitcoinCashNetwork::Regtest.legacy_network()`.
const NETWORK: bitcoin::Network = bitcoin::Network::Regtest;

pub(crate) fn miner(seed: u8) -> PayoutAddress {
    Address::p2pkh(PubkeyHash::from_byte_array([seed; 20]), NETWORK).into()
}

/// A locking script no test spends from.
fn burn_script() -> ScriptBuf {
    Address::p2pkh(PubkeyHash::from_byte_array([0xee; 20]), NETWORK).script_pubkey()
}

/// A block on `next` whose coinbase carries `tag`, so blocks on one parent
/// differ, and claims `overpay` satoshis more than the block earns. With
/// `finds` the nonce is ground until the hash meets the block's nBits, a
/// block; without it, until the hash misses them, a share that found none.
pub(crate) fn block_on(next: &NextBlock, tag: &str, overpay: u64, finds: bool) -> Block {
    let coinbase = Transaction {
        version: Version::TWO,
        lock_time: LockTime::ZERO,
        input: vec![TxIn {
            previous_output: OutPoint::null(),
            script_sig: Builder::new()
                .push_int(next.height as i64)
                .push_slice(
                    <&PushBytes>::try_from(format!("found block rule {tag}").as_bytes()).unwrap(),
                )
                .into_script(),
            sequence: Sequence::MAX,
            witness: Witness::new(),
        }],
        output: vec![TxOut {
            value: Amount::from_sat(next.coinbase_value + overpay),
            script_pubkey: burn_script(),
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
    while block.header.validate_pow(block.header.target()).is_ok() != finds {
        block.header.nonce += 1;
    }
    block
}

/// What the next block on `parent` at `height` needs.
pub(crate) fn next_on(parent: &Block, height: u64) -> NextBlock {
    NextBlock {
        height,
        previous: parent.block_hash(),
        time: parent.header.time + 1,
        bits: parent.header.bits,
        coinbase_value: (50 * 100_000_000u64) >> (height / 150),
    }
}

/// Submit `block` and return the node's answer: null for a block it
/// accepted, a reason for one it refused. A node may answer `inconclusive`
/// for a valid block it keeps off its best chain, as BCHN does.
pub(crate) async fn submit(node: &BitcoindRpcClient, block: &Block) -> serde_json::Value {
    call(node, "submitblock", vec![json!(serialize_hex(block))]).await
}

/// The block on the node's best chain at `height`.
pub(crate) async fn best_at(node: &BitcoindRpcClient, height: u64) -> BlockHash {
    let hash = call(node, "getblockhash", vec![json!(height)]).await;
    BlockHash::from_str(hash.as_str().unwrap()).unwrap()
}

/// Whether the node knows `block`'s header, on its best chain or off it.
async fn knows(node: &BitcoindRpcClient, block: &Block) -> bool {
    node.request::<serde_json::Value>(
        "getblockheader",
        vec![json!(block.block_hash().to_string()), json!(true)],
    )
    .await
    .is_ok()
}

/// One share of the test chain: what its block was, and its miner.
struct Case {
    label: &'static str,
    block: Block,
    miner: PayoutAddress,
    paid: bool,
}

/// Real blocks on a regtest node: an accepted block, a block that lost an
/// orphan race, a withheld block, a block the node refused and a second
/// accepted block, each carried by a share. The window of the next block
/// pays only the shares whose block is on its chain, and a share that found
/// no block.
#[tokio::test]
#[ignore = "needs a regtest node: set P2POOL_TEST_NODE_RPC_URL"]
async fn node_regtest_found_block_rule_pays_only_blocks_on_the_paying_chain() {
    let node = regtest_node();
    let info = call(&node, "getblockchaininfo", Vec::new()).await;
    assert_eq!(info["chain"], "regtest");

    // The node's tip T, and the blocks around it.
    let tip = next_block(&node).await;
    let raw_tip = call(
        &node,
        "getblock",
        vec![json!(tip.previous.to_string()), json!(0)],
    )
    .await;
    let tip_header = deserialize_hex::<Block>(raw_tip.as_str().unwrap())
        .unwrap()
        .header;
    let tip_height = tip.height - 1;

    let b1 = block_on(&tip, "B1", 0, true);
    let b1_verdict = submit(&node, &b1).await;
    let orphan = block_on(&tip, "O", 0, true);
    let orphan_verdict = submit(&node, &orphan).await;
    let on_b1 = next_on(&b1, tip.height + 1);
    let withheld = block_on(&on_b1, "W", 0, true);
    let invalid = block_on(&on_b1, "X", 1, true);
    let invalid_verdict = submit(&node, &invalid).await;
    let b2 = block_on(&on_b1, "B2", 0, true);
    let b2_verdict = submit(&node, &b2).await;
    let none = block_on(&next_on(&b2, tip.height + 2), "none", 0, false);

    println!(
        "found block rule: node answers: B1 {b1_verdict}, O {orphan_verdict}, X {invalid_verdict}, B2 {b2_verdict}"
    );
    assert!(b1_verdict.is_null(), "the node refused B1: {b1_verdict}");
    assert!(b2_verdict.is_null(), "the node refused B2: {b2_verdict}");
    assert!(
        orphan_verdict.is_null() || orphan_verdict == "inconclusive",
        "the node refused O: {orphan_verdict}"
    );
    assert!(
        !invalid_verdict.is_null() && invalid_verdict != "inconclusive",
        "the node took X, whose coinbase claims one satoshi too many: {invalid_verdict}"
    );
    assert_eq!(best_at(&node, tip_height + 1).await, b1.block_hash());
    assert_eq!(best_at(&node, tip_height + 2).await, b2.block_hash());
    assert!(!knows(&node, &withheld).await, "W was never submitted");

    // The BCH headers a node of the share chain knows: T, B1 and B2. O, W
    // and X are known to it only as the bitcoin headers of shares.
    let rules = BchHeaderRules::for_network(BitcoinCashNetwork::Regtest);
    let tick_info = rules.tick_schedule().tick_info(tip_height as u32);
    let known_tip = KnownBchHeader {
        height: tip_height as u32,
        header: tip_header,
        ticks: tick_info.ticks,
        next_interval: tick_info.next_interval,
    };
    let mut known = HashMap::from([(known_tip.block_hash(), known_tip)]);
    let known_b1 = rules
        .known_on(b1.header, &known_tip, |hash| known.get(hash).copied())
        .unwrap();
    known.insert(known_b1.block_hash(), known_b1);
    let known_b2 = rules
        .known_on(b2.header, &known_b1, |hash| known.get(hash).copied())
        .unwrap();

    let (store, _store_dir) = setup_test_chain_store_handle(true).await;
    store
        .add_bch_headers(vec![known_tip, known_b1, known_b2])
        .await
        .unwrap();
    let genesis = bch_genesis::build(BchShareNetwork::Regtest).unwrap();
    store.init_or_setup_genesis(genesis.clone()).await.unwrap();

    let cases = [
        ("B1, on the chain", b1.clone(), 0x01, true),
        ("O, lost the orphan race", orphan, 0x02, false),
        ("W, withheld", withheld, 0x03, false),
        ("X, refused by the node", invalid, 0x04, false),
        ("B2, on the chain", b2.clone(), 0x05, true),
        ("no block", none, 0x06, true),
    ]
    .map(|(label, block, seed, paid)| Case {
        label,
        block,
        miner: miner(seed),
        paid,
    });

    // One share per case, in order, each confirmed on the tip.
    let mut tip_share: ShareBlock = genesis.clone();
    for (index, case) in cases.iter().enumerate() {
        let height = index as u32 + 1;
        let share = TestShareBlockBuilder::new()
            .bitcoin_header(case.block.clone())
            .payout_address(case.miner.clone())
            .bits(genesis.header.bits)
            .prev_share_blockhash(tip_share.block_hash().to_string())
            .nonce(0x6600_0000 + height)
            .time(genesis.header.time + height)
            .build();
        assert_eq!(share.header.bitcoin_header, case.block.header);
        store.add_share_block(share.clone()).await.unwrap();
        store.organise_header(share.header.clone()).await.unwrap();
        store.mark_block_valid(share.block_hash()).await.unwrap();
        store.organise_block().await.unwrap();
        assert_eq!(store.get_tip_height().unwrap(), Some(height));
        tip_share = share;
    }

    // The window of the node's next block, on B2, as a node builds it.
    let next = next_block(&node).await;
    assert_eq!(next.previous, b2.block_hash());
    let mut window = PplnsWindow::new(NETWORK)
        .for_chain(Chain::BitcoinCash)
        .with_bch_header_rules(Some(rules));
    window.update(&store).unwrap();
    let paying = PayingBlock::new(
        bitcoin_block_difficulty(next.bits, NETWORK),
        next.previous,
        BCH_SHARE_VERSION,
    );
    let weights = window
        .get_weights_from_start_hash(tip_share.block_hash(), paying, &store)
        .unwrap();
    let credits = window
        .get_window_credits_from_start_hash(tip_share.block_hash(), paying, &store, 0)
        .unwrap();

    for case in &cases {
        println!(
            "found block rule: {}: block {} weight {}",
            case.label,
            case.block.block_hash(),
            weights.weights.get(&case.miner).copied().unwrap_or(0)
        );
    }
    println!(
        "found block rule: window shares {}, payees {}",
        credits.window_share_count,
        weights.weights.len()
    );
    assert_eq!(
        credits.window_share_count,
        cases.len() + 1,
        "every share and genesis keep their place in the window"
    );

    // The coinbase the window builds, mined on the node and read back.
    let payouts = build_pplns_outputs(
        next.coinbase_value,
        &weights,
        &None,
        None,
        &None,
        None,
        PayoutSplit::for_chain(Chain::BitcoinCash, false),
    )
    .unwrap();
    let (coinbase, hash, _) = mine_coinbase(&node, &payouts).await;
    let raw = call(&node, "getblock", vec![json!(hash.to_string()), json!(0)]).await;
    let mined: Block = deserialize_hex(raw.as_str().unwrap()).unwrap();
    assert_eq!(mined.txdata[0], coinbase);
    let paid_scripts: HashSet<ScriptBuf> = coinbase
        .output
        .iter()
        .map(|output| output.script_pubkey.clone())
        .collect();
    println!(
        "found block rule: the node accepted the paying block {hash} with {} outputs",
        coinbase.output.len()
    );

    for case in &cases {
        assert_eq!(
            weights.weights.contains_key(&case.miner),
            case.paid,
            "{}: weighed {:?}",
            case.label,
            weights.weights.get(&case.miner)
        );
        if !case.paid {
            assert!(
                !paid_scripts.contains(&case.miner.script_pubkey()),
                "{}: the coinbase pays its miner",
                case.label
            );
        }
    }
    let paid_miners: HashSet<ScriptBuf> = cases
        .iter()
        .filter(|case| case.paid)
        .map(|case| case.miner.script_pubkey())
        .collect();
    assert!(
        paid_scripts.is_subset(&paid_miners),
        "the coinbase pays a script that is not a paid miner's"
    );
    assert_eq!(
        weights.weights.len(),
        paid_miners.len(),
        "genesis is paid beside the paid shares"
    );
}
