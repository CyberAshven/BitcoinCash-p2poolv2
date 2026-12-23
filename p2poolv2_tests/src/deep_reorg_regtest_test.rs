// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Height-one fallback (`genesis-unpaid`), deep-reorg recovery
//! (`main-chain-half`) and the majority main chain of share version 2 against
//! a real Bitcoin Cash regtest node.
//!
//! Run against a local regtest node with:
//!
//! ```text
//! P2POOL_TEST_NODE_RPC_URL=http://127.0.0.1:18443 \
//! P2POOL_TEST_NODE_RPC_USER=user P2POOL_TEST_NODE_RPC_PASSWORD=password \
//! cargo nextest run -p p2poolv2_tests --run-ignored only \
//!     -E 'test(node_regtest_height_one) | test(node_regtest_three_way_split)
//!         | test(reorg_regtest_deep_reorg)' -j 1
//! ```

use crate::found_block_rule_regtest_test::{best_at, block_on, miner, next_on, submit};
use crate::payout_tree_regtest_test::{NextBlock, call, mine_coinbase, next_block, regtest_node};
use bitcoin::block::Header;
use bitcoin::consensus::encode::deserialize_hex;
use bitcoin::{Block, BlockHash, CompactTarget, Network, ScriptBuf, Transaction};
use bitcoindrpc::BitcoindRpcClient;
use p2poolv2_lib::accounting::payout::coinbase_budget::PayoutSplit;
use p2poolv2_lib::accounting::payout::payout_distribution::build_pplns_outputs;
use p2poolv2_lib::accounting::payout::sharechain_pplns::PplnsWindow;
use p2poolv2_lib::accounting::payout::sharechain_pplns::pplns_window::{
    PayingBlock, WindowError, bitcoin_block_difficulty, paying_share_alone_weights_for_header,
};
use p2poolv2_lib::address::bch_share::BchShareNetwork;
use p2poolv2_lib::config::{BitcoinCashNetwork, Chain, PayoutAddress};
use p2poolv2_lib::shares::bch_genesis;
use p2poolv2_lib::shares::bch_headers::{BchHeaderRules, KnownBchHeader};
use p2poolv2_lib::shares::chain::chain_store_handle::ChainStoreHandle;
use p2poolv2_lib::shares::share_block::ShareBlock;
use p2poolv2_lib::shares::share_version::{BCH_SHARE_VERSION, BCH_SHARE_VERSION_2};
use p2poolv2_lib::test_utils::{TestShareBlockBuilder, setup_test_chain_store_handle};
use serde_json::json;
use std::collections::HashMap;

/// The legacy network Bitcoin Cash regtest payout addresses and difficulty
/// use, `BitcoinCashNetwork::Regtest.legacy_network()`.
const NETWORK: Network = Network::Regtest;

async fn read_mined_block(node: &BitcoindRpcClient, hash: BlockHash) -> Block {
    let raw = call(node, "getblock", vec![json!(hash.to_string()), json!(0)]).await;
    deserialize_hex::<Block>(raw.as_str().unwrap()).unwrap()
}

fn coinbase_amounts(coinbase: &Transaction) -> HashMap<ScriptBuf, u64> {
    let mut paid = HashMap::with_capacity(coinbase.output.len());
    for output in &coinbase.output {
        *paid.entry(output.script_pubkey.clone()).or_insert(0) += output.value.to_sat();
    }
    paid
}

async fn add_confirmed_share(
    store: &ChainStoreHandle,
    parent: &ShareBlock,
    bch_block: &Block,
    payout_address: &PayoutAddress,
    genesis_bits: CompactTarget,
    height: u32,
    time: u32,
) -> ShareBlock {
    let share = TestShareBlockBuilder::new()
        .bitcoin_header(bch_block.clone())
        .payout_address(payout_address.clone())
        .bits(genesis_bits)
        .prev_share_blockhash(parent.block_hash().to_string())
        .nonce(0x7700_0000 + height)
        .time(time)
        .build();
    assert_eq!(share.header.bitcoin_header, bch_block.header);
    store.add_share_block(share.clone()).await.unwrap();
    store.organise_header(share.header.clone()).await.unwrap();
    store.mark_block_valid(share.block_hash()).await.unwrap();
    store.organise_block().await.unwrap();
    assert_eq!(store.get_tip_height().unwrap(), Some(height));
    share
}

fn accepted_or_inconclusive(verdict: &serde_json::Value) -> bool {
    verdict.is_null() || verdict == "inconclusive"
}

/// Height-1 share on genesis: genesis earns nothing (`PaysNoEntry`), so the
/// block coinbase pays the height-1 share's own miner instead of the genesis
/// key.
#[tokio::test]
#[ignore = "needs a regtest node: set P2POOL_TEST_NODE_RPC_URL"]
async fn node_regtest_height_one_pays_miner_never_genesis() {
    let node = regtest_node();
    let info = call(&node, "getblockchaininfo", Vec::with_capacity(0)).await;
    assert_eq!(info["chain"], "regtest");

    let next = next_block(&node).await;
    let tip_height = next.height - 1;
    let tip_block = read_mined_block(&node, next.previous).await;

    let rules = BchHeaderRules::for_network(BitcoinCashNetwork::Regtest);
    let tick_info = rules.tick_schedule().tick_info(tip_height as u32);
    let known_tip = KnownBchHeader {
        height: tip_height as u32,
        header: tip_block.header,
        ticks: tick_info.ticks,
        next_interval: tick_info.next_interval,
    };

    let (store, _store_dir) = setup_test_chain_store_handle(true).await;
    store.add_bch_headers(vec![known_tip]).await.unwrap();
    let genesis = bch_genesis::build(BchShareNetwork::Regtest).unwrap();
    store.init_or_setup_genesis(genesis.clone()).await.unwrap();

    let mut window = PplnsWindow::new(NETWORK)
        .for_chain(Chain::BitcoinCash)
        .with_bch_header_rules(Some(rules));
    window.update(&store).unwrap();

    let paying = PayingBlock::new(
        bitcoin_block_difficulty(next.bits, NETWORK),
        next.previous,
        BCH_SHARE_VERSION,
    );
    let window_result = window.get_weights_from_start_hash(genesis.block_hash(), paying, &store);
    println!("deep reorg rule: height 1 window outcome: {window_result:?}");
    assert!(matches!(
        window_result,
        Err(WindowError::PaysNoEntry { anchor, bch_prev })
            if anchor == genesis.block_hash() && bch_prev == next.previous
    ));

    let height_one_miner = miner(0x01);
    let height_one_header = TestShareBlockBuilder::new()
        .bitcoin_header(block_on(&next, "height-1", 0, false))
        .payout_address(height_one_miner.clone())
        .bits(genesis.header.bits)
        .prev_share_blockhash(genesis.block_hash().to_string())
        .nonce(0x7700_0001)
        .time(genesis.header.time + 1)
        .build()
        .header;
    let alone_weights = paying_share_alone_weights_for_header(&height_one_header).unwrap();
    let payouts = build_pplns_outputs(
        next.coinbase_value,
        &alone_weights,
        &None,
        None,
        &None,
        None,
        PayoutSplit::for_chain(Chain::BitcoinCash, false),
    )
    .unwrap();

    let (coinbase, block_hash, mined_height) = mine_coinbase(&node, &payouts).await;
    let mined = read_mined_block(&node, block_hash).await;
    assert_eq!(mined.txdata[0], coinbase);

    let paid_amounts = coinbase_amounts(&coinbase);
    let genesis_script = genesis.header.miner_bitcoin_address.script_pubkey();
    let miner_script = height_one_miner.script_pubkey();
    println!(
        "deep reorg rule: height 1 block {block_hash} at height {mined_height}, outputs {}, miner_paid {:?}, genesis_paid {:?}",
        coinbase.output.len(),
        paid_amounts.get(&miner_script),
        paid_amounts.get(&genesis_script)
    );

    assert!(
        !alone_weights
            .weights
            .contains_key(&genesis.header.miner_bitcoin_address)
    );
    assert_eq!(alone_weights.weights.len(), 1);
    assert_eq!(coinbase.output.len(), 1);
    assert_eq!(
        paid_amounts.get(&miner_script).copied(),
        Some(next.coinbase_value)
    );
    assert_eq!(paid_amounts.get(&genesis_script), None);
}

/// A window whose work is split over the node's chain and two forks the node
/// never sees, as when a miner withholds them; P2Pool knows their headers,
/// which shares carry.
///
/// - Phase 1: the node's chain holds 1 of the 4 shares, fork F 2 and fork G 1.
///   The block of a version 1 share also pays F, at exactly half of the work;
///   the block of a version 2 share pays the node's chain alone.
/// - Phase 2: one more share on F gives it 3 of 5, more than half, and the
///   block of a version 2 share pays F too.
#[tokio::test]
#[ignore = "needs a regtest node: set P2POOL_TEST_NODE_RPC_URL"]
async fn node_regtest_three_way_split_pays_a_main_chain_by_share_version() {
    let node = regtest_node();
    let info = call(&node, "getblockchaininfo", Vec::with_capacity(0)).await;
    assert_eq!(info["chain"], "regtest");

    // Three branches off the node's tip T, two blocks each, so a share on one
    // tip is two blocks off the others. Only branch C is submitted.
    let tip = next_block(&node).await;
    let tip_height = tip.height - 1;
    let tip_block = read_mined_block(&node, tip.previous).await;
    let block_f1 = block_on(&tip, "split-F1", 0, true);
    let block_f2 = block_on(&next_on(&block_f1, tip.height + 1), "split-F2", 0, true);
    let block_g1 = block_on(&tip, "split-G1", 0, true);
    let block_g2 = block_on(&next_on(&block_g1, tip.height + 1), "split-G2", 0, true);
    let block_c1 = block_on(&tip, "split-C1", 0, true);
    assert!(submit(&node, &block_c1).await.is_null());
    let block_c2 = block_on(&next_on(&block_c1, tip.height + 1), "split-C2", 0, true);
    assert!(submit(&node, &block_c2).await.is_null());
    assert_eq!(best_at(&node, tip_height + 2).await, block_c2.block_hash());

    let rules = BchHeaderRules::for_network(BitcoinCashNetwork::Regtest);
    let tick_info = rules.tick_schedule().tick_info(tip_height as u32);
    let known_tip = KnownBchHeader {
        height: tip_height as u32,
        header: tip_block.header,
        ticks: tick_info.ticks,
        next_interval: tick_info.next_interval,
    };
    let mut known_headers = HashMap::with_capacity(9);
    known_headers.insert(known_tip.block_hash(), known_tip);
    let mut learn = |header: Header, parent: &KnownBchHeader| {
        let known = rules
            .known_on(header, parent, |hash| known_headers.get(hash).copied())
            .unwrap();
        known_headers.insert(known.block_hash(), known);
        known
    };
    let known_f1 = learn(block_f1.header, &known_tip);
    let known_f2 = learn(block_f2.header, &known_f1);
    let known_g1 = learn(block_g1.header, &known_tip);
    let known_g2 = learn(block_g2.header, &known_g1);
    let known_c1 = learn(block_c1.header, &known_tip);
    let known_c2 = learn(block_c2.header, &known_c1);

    let (store, _store_dir) = setup_test_chain_store_handle(true).await;
    store
        .add_bch_headers(vec![
            known_tip, known_f1, known_f2, known_g1, known_g2, known_c1, known_c2,
        ])
        .await
        .unwrap();
    let genesis = bch_genesis::build(BchShareNetwork::Regtest).unwrap();
    store.init_or_setup_genesis(genesis.clone()).await.unwrap();

    let miner_f1 = miner(0x21);
    let miner_f2 = miner(0x22);
    let miner_f3 = miner(0x23);
    let miner_g = miner(0x31);
    let miner_c = miner(0x41);
    let share_one = add_confirmed_share(
        &store,
        &genesis,
        &block_on(&next_on(&block_f2, tip.height + 2), "split-1", 0, false),
        &miner_f1,
        genesis.header.bits,
        1,
        genesis.header.time + 1,
    )
    .await;
    let share_two = add_confirmed_share(
        &store,
        &share_one,
        &block_on(&next_on(&block_f2, tip.height + 2), "split-2", 0, false),
        &miner_f2,
        genesis.header.bits,
        2,
        genesis.header.time + 2,
    )
    .await;
    let share_three = add_confirmed_share(
        &store,
        &share_two,
        &block_on(&next_on(&block_g2, tip.height + 2), "split-3", 0, false),
        &miner_g,
        genesis.header.bits,
        3,
        genesis.header.time + 3,
    )
    .await;
    let share_four = add_confirmed_share(
        &store,
        &share_three,
        &block_on(&next_on(&block_c2, tip.height + 2), "split-4", 0, false),
        &miner_c,
        genesis.header.bits,
        4,
        genesis.header.time + 4,
    )
    .await;
    let mut window = PplnsWindow::new(NETWORK)
        .for_chain(Chain::BitcoinCash)
        .with_bch_header_rules(Some(rules));
    window.update(&store).unwrap();

    // Phase 1, version 1: F holds the most work, 2 of 4, and is paid.
    let next_c3 = next_block(&node).await;
    let weights_version_one = window
        .get_weights_from_start_hash(
            share_four.block_hash(),
            PayingBlock::new(
                bitcoin_block_difficulty(next_c3.bits, NETWORK),
                next_c3.previous,
                BCH_SHARE_VERSION,
            ),
            &store,
        )
        .unwrap();
    let outputs = build_pplns_outputs(
        next_c3.coinbase_value,
        &weights_version_one,
        &None,
        None,
        &None,
        None,
        PayoutSplit::for_chain(Chain::BitcoinCash, false),
    )
    .unwrap();
    let (coinbase_c3, hash_c3, _) = mine_coinbase(&node, &outputs).await;
    let paid = coinbase_amounts(&coinbase_c3);
    println!(
        "main chain rule: F at 2/4, version 1 block {hash_c3}: {} payees",
        paid.len()
    );
    assert_eq!(paid.len(), 3);
    assert!(paid.contains_key(&miner_c.script_pubkey()));
    assert!(paid.contains_key(&miner_f1.script_pubkey()));
    assert!(paid.contains_key(&miner_f2.script_pubkey()));

    // Phase 1, version 2: 2 of 4 is no more than half, and only C is paid.
    let known_c3 = learn(read_mined_block(&node, hash_c3).await.header, &known_c2);
    store.add_bch_headers(vec![known_c3]).await.unwrap();
    let next_c4 = next_block(&node).await;
    assert_eq!(next_c4.previous, hash_c3);
    let weights_version_two = window
        .get_weights_from_start_hash(
            share_four.block_hash(),
            PayingBlock::new(
                bitcoin_block_difficulty(next_c4.bits, NETWORK),
                next_c4.previous,
                BCH_SHARE_VERSION_2,
            ),
            &store,
        )
        .unwrap();
    let outputs = build_pplns_outputs(
        next_c4.coinbase_value,
        &weights_version_two,
        &None,
        None,
        &None,
        None,
        PayoutSplit::for_chain(Chain::BitcoinCash, false),
    )
    .unwrap();
    let (coinbase_c4, hash_c4, _) = mine_coinbase(&node, &outputs).await;
    let paid = coinbase_amounts(&coinbase_c4);
    println!(
        "main chain rule: F at 2/4, version 2 block {hash_c4}: {} payees",
        paid.len()
    );
    assert_eq!(paid.len(), 1);
    assert_eq!(
        paid.get(&miner_c.script_pubkey()).copied(),
        Some(next_c4.coinbase_value)
    );

    // Phase 2, version 2: F at 3 of 5 is paid beside C, and G is not.
    let known_c4 = learn(read_mined_block(&node, hash_c4).await.header, &known_c3);
    store.add_bch_headers(vec![known_c4]).await.unwrap();
    let share_five = add_confirmed_share(
        &store,
        &share_four,
        &block_on(&next_on(&block_f2, tip.height + 2), "split-5", 0, false),
        &miner_f3,
        genesis.header.bits,
        5,
        genesis.header.time + 5,
    )
    .await;
    window.update(&store).unwrap();
    let next_c5 = next_block(&node).await;
    assert_eq!(next_c5.previous, hash_c4);
    let weights_majority = window
        .get_weights_from_start_hash(
            share_five.block_hash(),
            PayingBlock::new(
                bitcoin_block_difficulty(next_c5.bits, NETWORK),
                next_c5.previous,
                BCH_SHARE_VERSION_2,
            ),
            &store,
        )
        .unwrap();
    let outputs = build_pplns_outputs(
        next_c5.coinbase_value,
        &weights_majority,
        &None,
        None,
        &None,
        None,
        PayoutSplit::for_chain(Chain::BitcoinCash, false),
    )
    .unwrap();
    let (coinbase_c5, hash_c5, _) = mine_coinbase(&node, &outputs).await;
    let paid = coinbase_amounts(&coinbase_c5);
    println!(
        "main chain rule: F at 3/5, version 2 block {hash_c5}: {} payees",
        paid.len()
    );
    assert_eq!(paid.len(), 4);
    assert!(paid.contains_key(&miner_c.script_pubkey()));
    assert!(paid.contains_key(&miner_f1.script_pubkey()));
    assert!(paid.contains_key(&miner_f2.script_pubkey()));
    assert!(paid.contains_key(&miner_f3.script_pubkey()));
    assert!(!paid.contains_key(&miner_g.script_pubkey()));
}

/// Deep reorg across four blocks followed by a competing six-block fork:
/// - Phase 1 (0/4 on winning fork): main-chain fallback pays all four branch A
///   miners instead of halting.
/// - Phase 2 (2/6 < 1/2 on winning fork): main-chain fallback keeps paying
///   branch A alongside the two new branch B shares.
/// - Phase 3 (4/8 == 1/2 on winning fork): fallback stops and only branch B
///   miners are paid.
#[tokio::test]
#[ignore = "needs a regtest node that reorganises onto a branch it is sent over submitblock"]
async fn reorg_regtest_deep_reorg_keeps_paying_and_transitions() {
    let node = regtest_node();
    let info = call(&node, "getblockchaininfo", Vec::with_capacity(0)).await;
    assert_eq!(info["chain"], "regtest");

    let tip = next_block(&node).await;
    let tip_height = tip.height - 1;
    let tip_block = read_mined_block(&node, tip.previous).await;

    // Mine branch A: T -> A1 -> A2 -> A3 -> A4.
    let block_a1 = block_on(&tip, "reorg-A1", 0, true);
    assert!(submit(&node, &block_a1).await.is_null());
    let block_a2 = block_on(&next_on(&block_a1, tip.height + 1), "reorg-A2", 0, true);
    assert!(submit(&node, &block_a2).await.is_null());
    let block_a3 = block_on(&next_on(&block_a2, tip.height + 2), "reorg-A3", 0, true);
    assert!(submit(&node, &block_a3).await.is_null());
    let block_a4 = block_on(&next_on(&block_a3, tip.height + 3), "reorg-A4", 0, true);
    assert!(submit(&node, &block_a4).await.is_null());
    assert_eq!(best_at(&node, tip_height + 4).await, block_a4.block_hash());

    // Build and submit competing branch B: T -> B1 -> ... -> B6, forcing a
    // 4-block reorg off A1..A4.
    let branch_b_tip = NextBlock {
        height: tip.height,
        previous: tip.previous,
        time: tip.time + 10,
        bits: tip.bits,
        coinbase_value: tip.coinbase_value,
    };
    let block_b1 = block_on(&branch_b_tip, "reorg-B1", 0, true);
    assert!(accepted_or_inconclusive(&submit(&node, &block_b1).await));
    let block_b2 = block_on(&next_on(&block_b1, tip.height + 1), "reorg-B2", 0, true);
    assert!(accepted_or_inconclusive(&submit(&node, &block_b2).await));
    let block_b3 = block_on(&next_on(&block_b2, tip.height + 2), "reorg-B3", 0, true);
    assert!(accepted_or_inconclusive(&submit(&node, &block_b3).await));
    let block_b4 = block_on(&next_on(&block_b3, tip.height + 3), "reorg-B4", 0, true);
    assert!(accepted_or_inconclusive(&submit(&node, &block_b4).await));
    let block_b5 = block_on(&next_on(&block_b4, tip.height + 4), "reorg-B5", 0, true);
    let verdict_b5 = submit(&node, &block_b5).await;
    assert!(
        accepted_or_inconclusive(&verdict_b5),
        "node refused B5 reorg: {verdict_b5}"
    );
    if call(&node, "getbestblockhash", Vec::with_capacity(0))
        .await
        .as_str()
        != Some(block_b5.block_hash().to_string().as_str())
    {
        match node
            .request::<serde_json::Value>(
                "unparkblock",
                vec![json!(block_b1.block_hash().to_string())],
            )
            .await
        {
            Ok(_) => {}
            Err(error) if error.is_method_not_found() => {}
            Err(error) => panic!("unparkblock failed: {error}"),
        }
    }
    let block_b6 = block_on(&next_on(&block_b5, tip.height + 5), "reorg-B6", 0, true);
    let verdict_b6 = submit(&node, &block_b6).await;
    assert!(verdict_b6.is_null(), "node refused B6: {verdict_b6}");
    assert_eq!(best_at(&node, tip_height + 1).await, block_b1.block_hash());
    assert_eq!(best_at(&node, tip_height + 6).await, block_b6.block_hash());

    let rules = BchHeaderRules::for_network(BitcoinCashNetwork::Regtest);
    let tick_info = rules.tick_schedule().tick_info(tip_height as u32);
    let known_tip = KnownBchHeader {
        height: tip_height as u32,
        header: tip_block.header,
        ticks: tick_info.ticks,
        next_interval: tick_info.next_interval,
    };
    let mut known_headers = HashMap::with_capacity(14);
    known_headers.insert(known_tip.block_hash(), known_tip);

    let known_a1 = rules
        .known_on(block_a1.header, &known_tip, |hash| {
            known_headers.get(hash).copied()
        })
        .unwrap();
    known_headers.insert(known_a1.block_hash(), known_a1);
    let known_a2 = rules
        .known_on(block_a2.header, &known_a1, |hash| {
            known_headers.get(hash).copied()
        })
        .unwrap();
    known_headers.insert(known_a2.block_hash(), known_a2);
    let known_a3 = rules
        .known_on(block_a3.header, &known_a2, |hash| {
            known_headers.get(hash).copied()
        })
        .unwrap();
    known_headers.insert(known_a3.block_hash(), known_a3);
    let known_a4 = rules
        .known_on(block_a4.header, &known_a3, |hash| {
            known_headers.get(hash).copied()
        })
        .unwrap();
    known_headers.insert(known_a4.block_hash(), known_a4);

    let known_b1 = rules
        .known_on(block_b1.header, &known_tip, |hash| {
            known_headers.get(hash).copied()
        })
        .unwrap();
    known_headers.insert(known_b1.block_hash(), known_b1);
    let known_b2 = rules
        .known_on(block_b2.header, &known_b1, |hash| {
            known_headers.get(hash).copied()
        })
        .unwrap();
    known_headers.insert(known_b2.block_hash(), known_b2);
    let known_b3 = rules
        .known_on(block_b3.header, &known_b2, |hash| {
            known_headers.get(hash).copied()
        })
        .unwrap();
    known_headers.insert(known_b3.block_hash(), known_b3);
    let known_b4 = rules
        .known_on(block_b4.header, &known_b3, |hash| {
            known_headers.get(hash).copied()
        })
        .unwrap();
    known_headers.insert(known_b4.block_hash(), known_b4);
    let known_b5 = rules
        .known_on(block_b5.header, &known_b4, |hash| {
            known_headers.get(hash).copied()
        })
        .unwrap();
    known_headers.insert(known_b5.block_hash(), known_b5);
    let known_b6 = rules
        .known_on(block_b6.header, &known_b5, |hash| {
            known_headers.get(hash).copied()
        })
        .unwrap();
    known_headers.insert(known_b6.block_hash(), known_b6);

    let (store, _store_dir) = setup_test_chain_store_handle(true).await;
    store
        .add_bch_headers(vec![
            known_tip, known_a1, known_a2, known_a3, known_a4, known_b1, known_b2, known_b3,
            known_b4, known_b5, known_b6,
        ])
        .await
        .unwrap();

    let genesis = bch_genesis::build(BchShareNetwork::Regtest).unwrap();
    store.init_or_setup_genesis(genesis.clone()).await.unwrap();
    let genesis_script = genesis.header.miner_bitcoin_address.script_pubkey();

    // Four shares on A2, A3, A4, A4 (>= 2 blocks past T so none are 1-off T on branch B).
    let miner_a1 = miner(0x01);
    let miner_a2 = miner(0x02);
    let miner_a3 = miner(0x03);
    let miner_a4 = miner(0x04);
    let share_one = add_confirmed_share(
        &store,
        &genesis,
        &block_on(&next_on(&block_a2, tip.height + 2), "share-1", 0, false),
        &miner_a1,
        genesis.header.bits,
        1,
        genesis.header.time + 1,
    )
    .await;
    let share_two = add_confirmed_share(
        &store,
        &share_one,
        &block_on(&next_on(&block_a3, tip.height + 3), "share-2", 0, false),
        &miner_a2,
        genesis.header.bits,
        2,
        genesis.header.time + 2,
    )
    .await;
    let share_three = add_confirmed_share(
        &store,
        &share_two,
        &block_on(&next_on(&block_a4, tip.height + 4), "share-3", 0, false),
        &miner_a3,
        genesis.header.bits,
        3,
        genesis.header.time + 3,
    )
    .await;
    let share_four = add_confirmed_share(
        &store,
        &share_three,
        &block_on(&next_on(&block_a4, tip.height + 4), "share-4", 0, false),
        &miner_a4,
        genesis.header.bits,
        4,
        genesis.header.time + 4,
    )
    .await;

    let mut window = PplnsWindow::new(NETWORK)
        .for_chain(Chain::BitcoinCash)
        .with_bch_header_rules(Some(rules));
    window.update(&store).unwrap();

    // Phase 1: 0/4 shares on branch B; B6's coinbase still pays all four branch A miners.
    let next_b7 = next_block(&node).await;
    assert_eq!(next_b7.previous, block_b6.block_hash());
    let paying_phase_1 = PayingBlock::new(
        bitcoin_block_difficulty(next_b7.bits, NETWORK),
        next_b7.previous,
        BCH_SHARE_VERSION,
    );
    let weights_phase_1 = window
        .get_weights_from_start_hash(share_four.block_hash(), paying_phase_1, &store)
        .unwrap();
    let mut mature_window = PplnsWindow::new(NETWORK)
        .for_chain(Chain::BitcoinCash)
        .with_bch_header_rules(Some(rules))
        .with_max_window_shares(4);
    mature_window.update(&store).unwrap();
    let mature_weights = mature_window
        .get_weights_from_start_hash(share_four.block_hash(), paying_phase_1, &store)
        .unwrap();
    println!(
        "deep reorg rule: phase 1 mature window (genesis aged out): payees {}, weights_match {}",
        mature_weights.weights.len(),
        mature_weights == weights_phase_1
    );
    assert_eq!(mature_weights, weights_phase_1);
    let outputs_phase_1 = build_pplns_outputs(
        next_b7.coinbase_value,
        &weights_phase_1,
        &None,
        None,
        &None,
        None,
        PayoutSplit::for_chain(Chain::BitcoinCash, false),
    )
    .unwrap();
    let (coinbase_b7, hash_b7, _) = mine_coinbase(&node, &outputs_phase_1).await;
    let block_b7 = read_mined_block(&node, hash_b7).await;
    assert_eq!(block_b7.txdata[0], coinbase_b7);
    let paid_phase_1 = coinbase_amounts(&coinbase_b7);
    println!(
        "deep reorg rule: phase 1 (0/4 on branch B, B7={hash_b7}): payees {}, outputs {}",
        weights_phase_1.weights.len(),
        coinbase_b7.output.len()
    );
    assert_eq!(weights_phase_1.weights.len(), 4);
    assert!(
        !weights_phase_1
            .weights
            .contains_key(&genesis.header.miner_bitcoin_address)
    );
    assert_eq!(coinbase_b7.output.len(), 4);
    assert_eq!(paid_phase_1.get(&genesis_script), None);
    assert!(paid_phase_1.contains_key(&miner_a1.script_pubkey()));
    assert!(paid_phase_1.contains_key(&miner_a2.script_pubkey()));
    assert!(paid_phase_1.contains_key(&miner_a3.script_pubkey()));
    assert!(paid_phase_1.contains_key(&miner_a4.script_pubkey()));

    let known_b7 = rules
        .known_on(block_b7.header, &known_b6, |hash| {
            known_headers.get(hash).copied()
        })
        .unwrap();
    known_headers.insert(known_b7.block_hash(), known_b7);
    store.add_bch_headers(vec![known_b7]).await.unwrap();

    // Phase 2: 2 shares on B7 (total 2/6 < 1/2); pays all 4 branch A + 2 branch B miners.
    let miner_b1 = miner(0x11);
    let miner_b2 = miner(0x12);
    let next_b8 = next_block(&node).await;
    assert_eq!(next_b8.previous, hash_b7);
    let share_five = add_confirmed_share(
        &store,
        &share_four,
        &block_on(&next_b8, "share-5", 0, false),
        &miner_b1,
        genesis.header.bits,
        5,
        genesis.header.time + 5,
    )
    .await;
    let share_six = add_confirmed_share(
        &store,
        &share_five,
        &block_on(&next_b8, "share-6", 0, false),
        &miner_b2,
        genesis.header.bits,
        6,
        genesis.header.time + 6,
    )
    .await;
    window.update(&store).unwrap();

    let paying_phase_2 = PayingBlock::new(
        bitcoin_block_difficulty(next_b8.bits, NETWORK),
        next_b8.previous,
        BCH_SHARE_VERSION,
    );
    let weights_phase_2 = window
        .get_weights_from_start_hash(share_six.block_hash(), paying_phase_2, &store)
        .unwrap();
    let outputs_phase_2 = build_pplns_outputs(
        next_b8.coinbase_value,
        &weights_phase_2,
        &None,
        None,
        &None,
        None,
        PayoutSplit::for_chain(Chain::BitcoinCash, false),
    )
    .unwrap();
    let (coinbase_b8, hash_b8, _) = mine_coinbase(&node, &outputs_phase_2).await;
    let block_b8 = read_mined_block(&node, hash_b8).await;
    assert_eq!(block_b8.txdata[0], coinbase_b8);
    let paid_phase_2 = coinbase_amounts(&coinbase_b8);
    println!(
        "deep reorg rule: phase 2 (2/6 on branch B, B8={hash_b8}): payees {}, outputs {}",
        weights_phase_2.weights.len(),
        coinbase_b8.output.len()
    );
    assert_eq!(weights_phase_2.weights.len(), 6);
    assert!(
        !weights_phase_2
            .weights
            .contains_key(&genesis.header.miner_bitcoin_address)
    );
    assert_eq!(coinbase_b8.output.len(), 6);
    assert_eq!(paid_phase_2.get(&genesis_script), None);
    assert!(paid_phase_2.contains_key(&miner_a1.script_pubkey()));
    assert!(paid_phase_2.contains_key(&miner_a2.script_pubkey()));
    assert!(paid_phase_2.contains_key(&miner_a3.script_pubkey()));
    assert!(paid_phase_2.contains_key(&miner_a4.script_pubkey()));
    assert!(paid_phase_2.contains_key(&miner_b1.script_pubkey()));
    assert!(paid_phase_2.contains_key(&miner_b2.script_pubkey()));

    let known_b8 = rules
        .known_on(block_b8.header, &known_b7, |hash| {
            known_headers.get(hash).copied()
        })
        .unwrap();
    store.add_bch_headers(vec![known_b8]).await.unwrap();

    // Phase 3: 2 more shares on B8 (total 4/8 == 1/2, not < 1/2); branch A drops and only branch B is paid.
    let miner_b3 = miner(0x13);
    let miner_b4 = miner(0x14);
    let next_b9 = next_block(&node).await;
    assert_eq!(next_b9.previous, hash_b8);
    let share_seven = add_confirmed_share(
        &store,
        &share_six,
        &block_on(&next_b9, "share-7", 0, false),
        &miner_b3,
        genesis.header.bits,
        7,
        genesis.header.time + 7,
    )
    .await;
    let share_eight = add_confirmed_share(
        &store,
        &share_seven,
        &block_on(&next_b9, "share-8", 0, false),
        &miner_b4,
        genesis.header.bits,
        8,
        genesis.header.time + 8,
    )
    .await;
    window.update(&store).unwrap();

    let paying_phase_3 = PayingBlock::new(
        bitcoin_block_difficulty(next_b9.bits, NETWORK),
        next_b9.previous,
        BCH_SHARE_VERSION,
    );
    let weights_phase_3 = window
        .get_weights_from_start_hash(share_eight.block_hash(), paying_phase_3, &store)
        .unwrap();
    let outputs_phase_3 = build_pplns_outputs(
        next_b9.coinbase_value,
        &weights_phase_3,
        &None,
        None,
        &None,
        None,
        PayoutSplit::for_chain(Chain::BitcoinCash, false),
    )
    .unwrap();
    let (coinbase_b9, hash_b9, _) = mine_coinbase(&node, &outputs_phase_3).await;
    let block_b9 = read_mined_block(&node, hash_b9).await;
    assert_eq!(block_b9.txdata[0], coinbase_b9);
    let paid_phase_3 = coinbase_amounts(&coinbase_b9);
    println!(
        "deep reorg rule: phase 3 (4/8 on branch B, B9={hash_b9}): payees {}, outputs {}",
        weights_phase_3.weights.len(),
        coinbase_b9.output.len()
    );
    assert_eq!(weights_phase_3.weights.len(), 4);
    assert!(
        !weights_phase_3
            .weights
            .contains_key(&genesis.header.miner_bitcoin_address)
    );
    assert_eq!(coinbase_b9.output.len(), 4);
    assert_eq!(paid_phase_3.get(&genesis_script), None);
    assert_eq!(paid_phase_3.get(&miner_a1.script_pubkey()), None);
    assert_eq!(paid_phase_3.get(&miner_a2.script_pubkey()), None);
    assert_eq!(paid_phase_3.get(&miner_a3.script_pubkey()), None);
    assert_eq!(paid_phase_3.get(&miner_a4.script_pubkey()), None);
    assert!(paid_phase_3.contains_key(&miner_b1.script_pubkey()));
    assert!(paid_phase_3.contains_key(&miner_b2.script_pubkey()));
    assert!(paid_phase_3.contains_key(&miner_b3.script_pubkey()));
    assert!(paid_phase_3.contains_key(&miner_b4.script_pubkey()));
}
