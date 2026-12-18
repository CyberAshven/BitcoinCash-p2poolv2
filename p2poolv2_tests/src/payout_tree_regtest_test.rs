// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The Bitcoin Cash hybrid payout against a real regtest node: Knuth, and
//! BCHN as a second backend.
//!
//! The node is the authority on both consensus and relay policy, so the
//! payout tree must pass a real node's mempool, not only the test script
//! machine. These tests mine a block whose coinbase the hybrid payout
//! splits, mature it, run the node's own payout tree executor against the
//! node and check every payee's output to the satoshi. The tests build and
//! submit every block themselves over `submitblock`, so they need no wallet
//! and no `generatetoaddress`, which Knuth does not have. They need a
//! regtest node and are ignored by default; run them with
//!
//! ```text
//! P2POOL_TEST_NODE_RPC_URL=http://127.0.0.1:18443 \
//! P2POOL_TEST_NODE_RPC_USER=user P2POOL_TEST_NODE_RPC_PASSWORD=password \
//! cargo nextest run -p p2poolv2_tests --run-ignored only -E 'test(node_regtest)' -j 1
//! ```
//!
//! Knuth and BCHN both refuse non-standard transactions on regtest, as on
//! mainnet (Knuth's `accept_non_standard_transactions`, BCHN's
//! `-acceptnonstdtxn=0`), so the node transactions are checked against
//! relay policy too.

use bitcoin::absolute::LockTime;
use bitcoin::block::{Header, Version as BlockVersion};
use bitcoin::consensus::encode::{deserialize_hex, serialize_hex};
use bitcoin::hashes::Hash;
use bitcoin::script::Builder;
use bitcoin::transaction::Version;
use bitcoin::{
    Address, Amount, Block, BlockHash, CompactTarget, Network, OutPoint, PubkeyHash, ScriptBuf,
    Sequence, Transaction, TxIn, TxMerkleNode, TxOut, Txid, Witness,
};
use bitcoindrpc::{BitcoindRpcClient, BitcoindRpcError};
use p2poolv2_lib::accounting::CoinbasePayouts;
use p2poolv2_lib::accounting::payout::coinbase_budget::PayoutSplit;
use p2poolv2_lib::accounting::payout::payout_distribution::build_pplns_outputs;
use p2poolv2_lib::accounting::payout::payout_levels::PplnsWeights;
use p2poolv2_lib::accounting::payout::payout_tree::BCH_TREE_EXECUTION_FEE_RATE;
use p2poolv2_lib::config::Chain;
use p2poolv2_lib::config::PayoutAddress;
use p2poolv2_lib::node::payout_tree_executor::{
    PayoutTreeExecutor, SETTLED_TIPS, payout_tree_channel,
};
use p2poolv2_lib::node::payout_tree_folder::PayoutTreeFolder;
use p2poolv2_lib::store::payout_tree::StoredPayoutTree;
use p2poolv2_lib::test_utils::setup_test_chain_store_handle;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::str::FromStr;
use tempfile::tempdir;

/// The regtest node the tests mine on, from the environment.
pub(crate) fn regtest_node() -> BitcoindRpcClient {
    let url = std::env::var("P2POOL_TEST_NODE_RPC_URL")
        .expect("set P2POOL_TEST_NODE_RPC_URL to a regtest node's RPC URL");
    let user = std::env::var("P2POOL_TEST_NODE_RPC_USER").unwrap_or_default();
    let password = std::env::var("P2POOL_TEST_NODE_RPC_PASSWORD").unwrap_or_default();
    BitcoindRpcClient::new(&url, &user, &password).unwrap()
}

pub(crate) async fn call(node: &BitcoindRpcClient, method: &str, params: Vec<Value>) -> Value {
    node.request(method, params)
        .await
        .unwrap_or_else(|error| panic!("{method} failed: {error}"))
}

/// A locking script no test spends from, for blocks mined only to move the
/// tip.
pub(crate) fn burn_script() -> ScriptBuf {
    Address::p2pkh(PubkeyHash::from_byte_array([0xee; 20]), Network::Regtest).script_pubkey()
}

/// Mine `blocks` blocks on the node's tip, each paying the subsidy to
/// [`burn_script`] and carrying every transaction in the node's mempool.
pub(crate) async fn mine(node: &BitcoindRpcClient, blocks: u64) {
    for _ in 0..blocks {
        let next = next_block(node).await;
        let mempool = call(node, "getrawmempool", Vec::new()).await;
        let mut transactions = Vec::new();
        for txid in mempool.as_array().unwrap() {
            let raw = call(node, "getrawtransaction", vec![txid.clone()]).await;
            transactions.push(deserialize_hex(raw.as_str().unwrap()).unwrap());
        }
        let output = TxOut {
            value: Amount::from_sat(next.coinbase_value),
            script_pubkey: burn_script(),
        };
        submit_block(
            node,
            &next,
            coinbase(next.height, vec![output]),
            transactions,
        )
        .await;
    }
}

/// `count` P2PKH payees weighing their number.
fn weights(count: u32, seed: u8) -> HashMap<PayoutAddress, u128> {
    (1..=count)
        .map(|number| {
            let mut hash = [seed; 20];
            hash[..4].copy_from_slice(&number.to_le_bytes());
            (
                Address::p2pkh(PubkeyHash::from_byte_array(hash), Network::Regtest).into(),
                u128::from(number),
            )
        })
        .collect()
}

/// What the next block on the node's tip needs: its height, the tip's hash,
/// time and bits, and the coinbase value. A node serves `getblocktemplate`
/// only once it counts itself synced, which a regtest node alone may not,
/// so this reads the tip instead: regtest never retargets and halves the
/// 50-coin subsidy every 150 blocks. The value is the subsidy alone; a block
/// that carries transactions leaves their fees unclaimed.
pub(crate) struct NextBlock {
    pub(crate) height: u64,
    pub(crate) previous: BlockHash,
    pub(crate) time: u32,
    pub(crate) bits: CompactTarget,
    pub(crate) coinbase_value: u64,
}

pub(crate) async fn next_block(node: &BitcoindRpcClient) -> NextBlock {
    let tip = call(node, "getbestblockhash", Vec::new()).await;
    let header = call(node, "getblockheader", vec![tip.clone(), json!(true)]).await;
    let height = header["height"].as_u64().unwrap() + 1;
    NextBlock {
        height,
        previous: BlockHash::from_str(tip.as_str().unwrap()).unwrap(),
        time: header["time"].as_u64().unwrap() as u32 + 1,
        bits: CompactTarget::from_unprefixed_hex(header["bits"].as_str().unwrap()).unwrap(),
        coinbase_value: (50 * 100_000_000u64) >> (height / 150),
    }
}

/// A coinbase for a block at `height` paying `output`.
pub(crate) fn coinbase(height: u64, output: Vec<TxOut>) -> Transaction {
    Transaction {
        version: Version::TWO,
        lock_time: LockTime::ZERO,
        input: vec![TxIn {
            previous_output: OutPoint::null(),
            script_sig: Builder::new()
                .push_int(height as i64)
                .push_slice(b"p2pool-tree-test")
                .into_script(),
            sequence: Sequence::MAX,
            witness: Witness::new(),
        }],
        output,
    }
}

/// Mine `coinbase` and `transactions` into one block on the node's tip and
/// submit it. The transactions follow the coinbase in canonical order,
/// ascending txid compared as a number, as Bitcoin Cash has required since
/// November 2018. Asserts the node accepts the block.
pub(crate) async fn submit_block(
    node: &BitcoindRpcClient,
    next: &NextBlock,
    coinbase: Transaction,
    mut transactions: Vec<Transaction>,
) -> Block {
    transactions.sort_by_cached_key(|transaction| {
        let mut txid = transaction.compute_txid().to_byte_array();
        txid.reverse();
        txid
    });
    let mut block = Block {
        header: Header {
            version: BlockVersion::from_consensus(0x2000_0000),
            prev_blockhash: next.previous,
            merkle_root: TxMerkleNode::all_zeros(),
            time: next.time,
            bits: next.bits,
            nonce: 0,
        },
        txdata: std::iter::once(coinbase).chain(transactions).collect(),
    };
    block.header.merkle_root = block.compute_merkle_root().unwrap();
    while block.header.validate_pow(block.header.target()).is_err() {
        block.header.nonce += 1;
    }
    let verdict = call(node, "submitblock", vec![json!(serialize_hex(&block))]).await;
    assert!(verdict.is_null(), "the node refused the block: {verdict}");
    block
}

/// Mine one block whose coinbase pays `payouts` on top of the node's tip,
/// returning the coinbase. Asserts the node accepts the block.
pub(crate) async fn mine_coinbase(
    node: &BitcoindRpcClient,
    payouts: &CoinbasePayouts,
) -> (Transaction, BlockHash, u64) {
    let next = next_block(node).await;
    let mut outputs: Vec<TxOut> = payouts
        .outputs
        .iter()
        .map(|pair| TxOut {
            value: pair.amount,
            script_pubkey: pair.address.script_pubkey(),
        })
        .collect();
    outputs.extend(payouts.tree_output());
    let coinbase = coinbase(next.height, outputs);
    let block = submit_block(node, &next, coinbase.clone(), Vec::new()).await;
    (coinbase, block.block_hash(), next.height)
}

/// The value of output `vout` of `txid` in the node's UTXO set, mempool
/// excluded.
async fn utxo_value(node: &BitcoindRpcClient, txid: Txid, vout: u32) -> Option<u64> {
    let output = call(
        node,
        "gettxout",
        vec![json!(txid.to_string()), json!(vout), json!(false)],
    )
    .await;
    output["value"]
        .as_f64()
        .map(|value| Amount::from_btc(value).unwrap().to_sat())
}

/// A token share's coinbase with 700 payees: 79 are paid directly and 621
/// through a two-level payout tree. After 100 blocks P2Pool's executor
/// broadcasts the tree at 1,000 sat/kB, the regtest node accepts every tree
/// transaction into its mempool and a block, every payee holds its amount to
/// the satoshi, and the executor marks the tree executed once it settles.
#[tokio::test]
#[ignore = "needs a regtest node: set P2POOL_TEST_NODE_RPC_URL"]
async fn node_regtest_executes_a_two_level_payout_tree() {
    let node = regtest_node();
    let info = call(&node, "getblockchaininfo", Vec::new()).await;
    assert_eq!(info["chain"], "regtest");
    mine(&node, 1).await;
    let next = next_block(&node).await;
    let value = next.coinbase_value;
    let payouts = build_pplns_outputs(
        value,
        &PplnsWeights::without_levels(weights(700, 0x31)),
        &None,
        None,
        &None,
        None,
        PayoutSplit::for_chain(Chain::BitcoinCash, true),
    )
    .unwrap();
    let tree = payouts.tree.clone().unwrap();
    assert_eq!(payouts.outputs.len(), 79);
    assert_eq!(tree.node_count(), 3);

    let (coinbase, blockhash, height) = mine_coinbase(&node, &payouts).await;
    let root_vout = coinbase
        .output
        .iter()
        .position(|output| *output == tree.root_output())
        .unwrap() as u32;
    let stored = StoredPayoutTree::new(
        &tree,
        coinbase.compute_txid(),
        root_vout,
        blockhash,
        height,
        BlockHash::all_zeros(),
    );
    let (chain_store_handle, _store_dir) = setup_test_chain_store_handle(true).await;
    let mut executor = PayoutTreeExecutor::new(
        node.clone(),
        chain_store_handle.clone(),
        payout_tree_channel().1,
    );
    executor.keep(stored.clone()).await;

    // 99 blocks on top: the coinbase cannot be spent in the next block yet.
    mine(&node, 98).await;
    executor.execute_round().await;
    let mempool = call(&node, "getrawmempool", Vec::new()).await;
    assert!(mempool.as_array().unwrap().is_empty());

    mine(&node, 1).await;
    executor.execute_round().await;
    let transactions = tree
        .node_transactions(BCH_TREE_EXECUTION_FEE_RATE, stored.root_outpoint())
        .unwrap();
    let mempool = call(&node, "getrawmempool", Vec::new()).await;
    let mempool: Vec<&str> = mempool
        .as_array()
        .unwrap()
        .iter()
        .map(|txid| txid.as_str().unwrap())
        .collect();
    assert_eq!(mempool.len(), transactions.len());
    assert!(
        transactions
            .iter()
            .all(|transaction| mempool.contains(&transaction.compute_txid().to_string().as_str()))
    );

    mine(&node, 1).await;
    // Every payee output of the two nodes paying the payees, to the satoshi,
    // as the node's UTXO set holds it.
    let expected: Vec<(Txid, u32, u64)> = transactions[1..]
        .iter()
        .flat_map(|transaction| {
            let txid = transaction.compute_txid();
            transaction
                .output
                .iter()
                .enumerate()
                .map(move |(vout, output)| (txid, vout as u32, output.value.to_sat()))
        })
        .collect();
    let mut held = Vec::with_capacity(expected.len());
    for (txid, vout, _) in &expected {
        held.push((
            *txid,
            *vout,
            utxo_value(&node, *txid, *vout).await.unwrap_or(0),
        ));
    }
    assert_eq!(held, expected);
    assert_eq!(expected.len(), 621);
    let paid: u64 = expected.iter().map(|(_, _, value)| value).sum();
    assert_eq!(
        paid + tree.total_fee(BCH_TREE_EXECUTION_FEE_RATE).unwrap(),
        tree.value()
    );

    for _ in 0..SETTLED_TIPS {
        executor.execute_round().await;
        mine(&node, 1).await;
    }
    executor.execute_round().await;
    assert!(
        chain_store_handle
            .get_payout_tree(&stored.coinbase_txid)
            .unwrap()
            .unwrap()
            .executed
    );
}

/// A one-node tree whose two payees spend both its outputs one block after
/// it confirms. The payees are P2SH of `OP_1` and of `OP_2`, which anyone
/// can spend, weighing more than 79 others, so a token share pays the 79
/// directly and the two through the tree. Once both outputs are spent the
/// node answers "missing inputs" (-25) for the confirmed root, not "already
/// in chain" (-27), and the executor still marks the tree executed: its
/// coinbase output is spent and no node transaction is waiting.
#[tokio::test]
#[ignore = "needs a regtest node: set P2POOL_TEST_NODE_RPC_URL"]
async fn node_regtest_settles_a_tree_whose_payees_spend_every_output() {
    let node = regtest_node();
    let info = call(&node, "getblockchaininfo", Vec::new()).await;
    assert_eq!(info["chain"], "regtest");
    mine(&node, 1).await;
    let next = next_block(&node).await;
    let anyone_can_spend =
        |opcode: u8| Address::p2sh(&ScriptBuf::from_bytes(vec![opcode]), Network::Regtest).unwrap();
    let mut payee_weights = weights(79, 0x34);
    payee_weights.insert(anyone_can_spend(0x51).into(), 1_000);
    payee_weights.insert(anyone_can_spend(0x52).into(), 1_001);
    let payouts = build_pplns_outputs(
        next.coinbase_value,
        &PplnsWeights::without_levels(payee_weights),
        &None,
        None,
        &None,
        None,
        PayoutSplit::for_chain(Chain::BitcoinCash, true),
    )
    .unwrap();
    let tree = payouts.tree.clone().unwrap();
    assert_eq!(payouts.outputs.len(), 79);
    assert_eq!(tree.payees().len(), 2);
    assert_eq!(tree.node_count(), 1);

    let (coinbase, blockhash, height) = mine_coinbase(&node, &payouts).await;
    let root_vout = coinbase
        .output
        .iter()
        .position(|output| *output == tree.root_output())
        .unwrap() as u32;
    let stored = StoredPayoutTree::new(
        &tree,
        coinbase.compute_txid(),
        root_vout,
        blockhash,
        height,
        BlockHash::all_zeros(),
    );
    let (chain_store_handle, _store_dir) = setup_test_chain_store_handle(true).await;
    let mut executor = PayoutTreeExecutor::new(
        node.clone(),
        chain_store_handle.clone(),
        payout_tree_channel().1,
    );
    executor.keep(stored.clone()).await;
    mine(&node, 99).await;
    executor.execute_round().await;
    mine(&node, 1).await;
    let root = tree
        .node_transactions(BCH_TREE_EXECUTION_FEE_RATE, stored.root_outpoint())
        .unwrap()
        .remove(0);
    let root_txid = root.compute_txid();
    assert!(utxo_value(&node, root_txid, 0).await.is_some());

    let inputs: Vec<TxIn> = root
        .output
        .iter()
        .enumerate()
        .map(|(vout, output)| {
            let opcode = if output.script_pubkey == anyone_can_spend(0x51).script_pubkey() {
                0x51
            } else {
                0x52
            };
            TxIn {
                previous_output: OutPoint::new(root_txid, vout as u32),
                script_sig: Builder::new().push_slice([opcode]).into_script(),
                sequence: Sequence::MAX,
                witness: Witness::new(),
            }
        })
        .collect();
    let spent_value: u64 = root.output.iter().map(|output| output.value.to_sat()).sum();
    let spend = Transaction {
        version: Version::TWO,
        lock_time: LockTime::ZERO,
        input: inputs,
        output: vec![TxOut {
            value: Amount::from_sat(spent_value - 2_000),
            script_pubkey: burn_script(),
        }],
    };
    call(
        &node,
        "sendrawtransaction",
        vec![json!(serialize_hex(&spend))],
    )
    .await;
    mine(&node, 1).await;
    assert_eq!(utxo_value(&node, root_txid, 0).await, None);
    assert_eq!(utxo_value(&node, root_txid, 1).await, None);
    let resent: Result<Value, BitcoindRpcError> = node
        .request("sendrawtransaction", vec![json!(serialize_hex(&root))])
        .await;
    assert!(
        matches!(resent, Err(BitcoindRpcError::RpcError { code: -25, .. })),
        "the confirmed, fully spent root: {resent:?}"
    );

    for _ in 0..SETTLED_TIPS {
        executor.execute_round().await;
        mine(&node, 1).await;
    }
    executor.execute_round().await;
    assert!(
        chain_store_handle
            .get_payout_tree(&stored.coinbase_txid)
            .unwrap()
            .unwrap()
            .executed
    );
}

/// A flag day before a tree executes: the operator deletes the store and the
/// node starts with a fresh one. The tree kept with the first store is saved
/// in the folder beside it; the executor of the fresh store puts it back,
/// broadcasts it after maturity, every payee is paid to the satoshi, and
/// once the tree settles its copy is removed. Without the folder the fresh
/// store holds no tree and nothing is ever broadcast.
#[tokio::test]
#[ignore = "needs a regtest node: set P2POOL_TEST_NODE_RPC_URL"]
async fn node_regtest_a_pending_tree_survives_a_fresh_store() {
    let node = regtest_node();
    let info = call(&node, "getblockchaininfo", Vec::new()).await;
    assert_eq!(info["chain"], "regtest");
    mine(&node, 1).await;
    let next = next_block(&node).await;
    let payouts = build_pplns_outputs(
        next.coinbase_value,
        &PplnsWeights::without_levels(weights(81, 0x35)),
        &None,
        None,
        &None,
        None,
        PayoutSplit::for_chain(Chain::BitcoinCash, true),
    )
    .unwrap();
    let tree = payouts.tree.clone().unwrap();
    assert_eq!(tree.payees().len(), 2);
    assert_eq!(tree.node_count(), 1);
    let (coinbase, blockhash, height) = mine_coinbase(&node, &payouts).await;
    let root_vout = coinbase
        .output
        .iter()
        .position(|output| *output == tree.root_output())
        .unwrap() as u32;
    let stored = StoredPayoutTree::new(
        &tree,
        coinbase.compute_txid(),
        root_vout,
        blockhash,
        height,
        BlockHash::all_zeros(),
    );
    let folder_dir = tempdir().unwrap();
    let folder = PayoutTreeFolder::new(folder_dir.path().join("payout_trees"));

    let (old_store, old_store_dir) = setup_test_chain_store_handle(true).await;
    let old_executor =
        PayoutTreeExecutor::new(node.clone(), old_store.clone(), payout_tree_channel().1)
            .with_folder(folder.clone());
    old_executor.keep(stored.clone()).await;
    assert!(folder.holds(&stored.coinbase_txid));
    drop(old_executor);
    drop(old_store);
    drop(old_store_dir);

    let (new_store, _new_store_dir) = setup_test_chain_store_handle(true).await;
    assert!(
        new_store
            .get_payout_tree(&stored.coinbase_txid)
            .unwrap()
            .is_none()
    );
    let mut executor =
        PayoutTreeExecutor::new(node.clone(), new_store.clone(), payout_tree_channel().1)
            .with_folder(folder.clone());
    executor.restore_saved_trees().await;
    assert_eq!(
        new_store.get_payout_tree(&stored.coinbase_txid).unwrap(),
        Some(stored.clone())
    );

    mine(&node, 99).await;
    executor.execute_round().await;
    mine(&node, 1).await;
    let root = tree
        .node_transactions(BCH_TREE_EXECUTION_FEE_RATE, stored.root_outpoint())
        .unwrap()
        .remove(0);
    let root_txid = root.compute_txid();
    let expected: Vec<Option<u64>> = root
        .output
        .iter()
        .map(|output| Some(output.value.to_sat()))
        .collect();
    let held = vec![
        utxo_value(&node, root_txid, 0).await,
        utxo_value(&node, root_txid, 1).await,
    ];
    assert_eq!(held, expected);

    for _ in 0..SETTLED_TIPS {
        executor.execute_round().await;
        mine(&node, 1).await;
    }
    executor.execute_round().await;
    assert!(
        new_store
            .get_payout_tree(&stored.coinbase_txid)
            .unwrap()
            .unwrap()
            .executed
    );
    assert!(!folder.holds(&stored.coinbase_txid));
}

/// A no-token share pays every miner directly: the node accepts a coinbase
/// paying 3,000 payees, about 102 KB, past the 100 KB relay limit, which a
/// coinbase never meets.
#[tokio::test]
#[ignore = "needs a regtest node: set P2POOL_TEST_NODE_RPC_URL"]
async fn node_regtest_accepts_a_no_token_coinbase_paying_every_miner() {
    let node = regtest_node();
    let info = call(&node, "getblockchaininfo", Vec::new()).await;
    assert_eq!(info["chain"], "regtest");
    let next = next_block(&node).await;
    let value = next.coinbase_value;
    let payouts = build_pplns_outputs(
        value,
        &PplnsWeights::without_levels(weights(3_000, 0x32)),
        &None,
        None,
        &None,
        None,
        PayoutSplit::for_chain(Chain::BitcoinCash, false),
    )
    .unwrap();
    assert!(payouts.tree.is_none());

    let (coinbase, blockhash, _) = mine_coinbase(&node, &payouts).await;

    assert!(coinbase.total_size() > 100_000);
    let best = call(&node, "getbestblockhash", Vec::new()).await;
    assert_eq!(best.as_str().unwrap(), blockhash.to_string());
    let raw = call(
        &node,
        "getblock",
        vec![json!(blockhash.to_string()), json!(0)],
    )
    .await;
    let block: Block = deserialize_hex(raw.as_str().unwrap()).unwrap();
    assert_eq!(block.txdata[0], coinbase);
}
