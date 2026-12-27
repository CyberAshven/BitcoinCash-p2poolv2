// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Two-node regtest check for the unknown pool block watch against a real
//! Bitcoin Cash node (BCHN or Knuth).
//!
//! Two stores represent two separate share chains sharing one regtest node:
//! each mines two pool blocks carrying the same chain line tag and records only
//! its own finds. A third watcher monitors the same node under a different
//! chain line. Each watcher must ignore its own blocks, raise the unseen-chain
//! alarm for the other pool's blocks on the same chain line, raise the
//! other-rules alarm when configured with a different chain line, and clear
//! the alarm once those blocks arrive in its store.
//!
//! Ignored by default because it needs a running regtest node:
//!
//! ```text
//! P2POOL_TEST_NODE_RPC_URL=http://127.0.0.1:18443 \
//! P2POOL_TEST_NODE_RPC_USER=p2pool P2POOL_TEST_NODE_RPC_PASSWORD=p2pool \
//! cargo nextest run --locked -p p2poolv2_tests --run-ignored only \
//!     -E 'test(node_regtest_unknown_pool_blocks)' -j 1
//! ```

use crate::payout_tree_regtest_test::{burn_script, next_block, regtest_node, submit_block};
use bitcoin::absolute::LockTime;
use bitcoin::hashes::Hash;
use bitcoin::opcodes::all::OP_RETURN;
use bitcoin::script::{Builder, PushBytes};
use bitcoin::transaction::Version;
use bitcoin::{
    Amount, Block, BlockHash, Network, OutPoint, Sequence, Transaction, TxIn, TxOut, Witness,
};
use bitcoindrpc::BitcoindRpcClient;
use p2poolv2_lib::config::Chain;
use p2poolv2_lib::config::coinbase_tag::coinbase_tag;
use p2poolv2_lib::node::TestUnknownPoolBlockWatcher;
use p2poolv2_lib::node::unknown_pool_blocks::{UnknownPoolBlockStage, UnknownPoolBlockStatus};
use p2poolv2_lib::shares::chain::chain_store_handle::ChainStoreHandle;
use p2poolv2_lib::shares::merge_mining::MergeMiningCommitment;
use p2poolv2_lib::store::Store;
use p2poolv2_lib::store::found_block::FoundBlock;
use p2poolv2_lib::store::writer::{StoreHandle, StoreWriter, write_channel};
use p2poolv2_lib::stratum::work::coinbase_tag::ShareChainId;
use p2poolv2_lib::test_utils::TestShareBlockBuilder;
use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::task::JoinHandle;

fn open_current_store(path: &Path, nonce: u32) -> (ChainStoreHandle, Arc<Store>, JoinHandle<()>) {
    let store = Arc::new(
        Store::new(path.to_str().unwrap().to_string(), false)
            .unwrap()
            .with_chain(Chain::BitcoinCash),
    );
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as u32;
    let genesis = TestShareBlockBuilder::new()
        .nonce(nonce)
        .time(now_secs)
        .build();
    let mut batch = Store::get_write_batch();
    store.setup_genesis(&genesis, &mut batch).unwrap();
    store.commit_batch(batch).unwrap();

    let (write_tx, write_rx) = write_channel();
    let writer_store = store.clone();
    let writer =
        tokio::task::spawn_blocking(move || StoreWriter::new(writer_store, write_rx).run());
    let handle = ChainStoreHandle::new(StoreHandle::new(store.clone(), write_tx), Network::Regtest);
    assert!(handle.is_current());
    (handle, store, writer)
}

pub(crate) async fn mine_pool_block(
    node: &BitcoindRpcClient,
    operator: &str,
    chain_line: ShareChainId,
    commitment_fill: u8,
) -> (Block, u64) {
    let next = next_block(node).await;
    let tag = coinbase_tag(operator, "Regtest 1.0", chain_line.as_bytes());
    let tag_push: &PushBytes = tag.as_slice().try_into().unwrap();
    let commitment_output = TxOut {
        value: Amount::ZERO,
        script_pubkey: Builder::new()
            .push_opcode(OP_RETURN)
            .push_slice([commitment_fill; 32])
            .into_script(),
    };
    let coinbase = Transaction {
        version: Version::TWO,
        lock_time: LockTime::ZERO,
        input: vec![TxIn {
            previous_output: OutPoint::null(),
            script_sig: Builder::new()
                .push_int(next.height as i64)
                .push_slice(tag_push)
                .into_script(),
            sequence: Sequence::MAX,
            witness: Witness::new(),
        }],
        output: vec![
            MergeMiningCommitment::empty().output(),
            TxOut {
                value: Amount::from_sat(next.coinbase_value),
                script_pubkey: burn_script(),
            },
            commitment_output,
        ],
    };
    let block = submit_block(node, &next, coinbase, Vec::new()).await;
    (block, next.height)
}

pub(crate) async fn mine_ordinary_block(node: &BitcoindRpcClient, label: &[u8]) -> (Block, u64) {
    let next = next_block(node).await;
    let label_push: &PushBytes = label.try_into().unwrap();
    let coinbase = Transaction {
        version: Version::TWO,
        lock_time: LockTime::ZERO,
        input: vec![TxIn {
            previous_output: OutPoint::null(),
            script_sig: Builder::new()
                .push_int(next.height as i64)
                .push_slice(label_push)
                .into_script(),
            sequence: Sequence::MAX,
            witness: Witness::new(),
        }],
        output: vec![TxOut {
            value: Amount::from_sat(next.coinbase_value),
            script_pubkey: burn_script(),
        }],
    };
    let block = submit_block(node, &next, coinbase, Vec::new()).await;
    (block, next.height)
}

pub(crate) fn found_entry(block: &Block, height: u64, share_fill: u8) -> FoundBlock {
    FoundBlock {
        bitcoin_height: height,
        bitcoin_blockhash: block.block_hash(),
        share_blockhash: BlockHash::from_byte_array([share_fill; 32]),
        bitcoin_time: block.header.time,
        miner_bitcoin_address: "bchreg:unknown-pool-blocks-test".to_string(),
        effort: None,
    }
}

fn summarize(name: &str, status: &UnknownPoolBlockStatus) {
    println!(
        "unknown pool blocks: {name} stage={:?} same={} other={} no_tag={} last={:?}",
        status.stage,
        status.counts.same_line,
        status.counts.other_line,
        status.counts.no_tag,
        status.last_checked_height
    );
}

#[tokio::test]
#[ignore = "needs a regtest node: set P2POOL_TEST_NODE_RPC_URL"]
async fn node_regtest_unknown_pool_blocks_between_separate_share_chains() {
    let node = regtest_node();
    let same_chain_line = ShareChainId::new(
        Network::Regtest,
        Chain::BitcoinCash,
        BlockHash::from_byte_array([0x11; 32]),
    );
    let other_chain_line = ShareChainId::new(
        Network::Regtest,
        Chain::BitcoinCash,
        BlockHash::from_byte_array([0x22; 32]),
    );
    assert_ne!(same_chain_line, other_chain_line);

    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let dir_other = tempfile::tempdir().unwrap();
    let (store_a, raw_a, writer_a) = open_current_store(dir_a.path(), 0xe969_5791);
    let (store_b, raw_b, writer_b) = open_current_store(dir_b.path(), 0xe969_5792);
    let (store_other, raw_other, writer_other) = open_current_store(dir_other.path(), 0xe969_5793);

    let mut watcher_a =
        TestUnknownPoolBlockWatcher::new(node.clone(), store_a.clone(), same_chain_line, false);
    let mut watcher_b =
        TestUnknownPoolBlockWatcher::new(node.clone(), store_b.clone(), same_chain_line, false);
    let mut watcher_other = TestUnknownPoolBlockWatcher::new(
        node.clone(),
        store_other.clone(),
        other_chain_line,
        false,
    );

    //* Establish two ordinary spacer blocks before initializing the baseline.
    let _ = mine_ordinary_block(&node, b"spacer-1").await;
    let _ = mine_ordinary_block(&node, b"spacer-2").await;
    watcher_a.scan_round().await;
    watcher_b.scan_round().await;
    watcher_other.scan_round().await;

    let (pool_a_one, height_a_one) = mine_pool_block(&node, "PoolA", same_chain_line, 0xa1).await;
    let (pool_a_two, height_a_two) = mine_pool_block(&node, "PoolA", same_chain_line, 0xa2).await;
    raw_a
        .add_candidate_found_block(&found_entry(&pool_a_one, height_a_one, 0x01))
        .unwrap();
    raw_a
        .add_candidate_found_block(&found_entry(&pool_a_two, height_a_two, 0x02))
        .unwrap();
    let _ = mine_ordinary_block(&node, b"lag-a-1").await;
    let _ = mine_ordinary_block(&node, b"lag-a-2").await;

    watcher_a.scan_round().await;
    watcher_b.scan_round().await;
    watcher_other.scan_round().await;

    let status_a_after_a = watcher_a.status();
    let status_b_after_a = watcher_b.status();
    let status_other_after_a = watcher_other.status();
    summarize("after-pool-a watcher_a", &status_a_after_a);
    summarize("after-pool-a watcher_b", &status_b_after_a);
    summarize("after-pool-a watcher_other", &status_other_after_a);

    assert_eq!(status_a_after_a.stage, UnknownPoolBlockStage::None);
    assert_eq!(status_a_after_a.counts.total(), 0);
    assert_eq!(
        status_b_after_a.stage,
        UnknownPoolBlockStage::UnseenShareChain
    );
    assert_eq!(status_b_after_a.counts.same_line, 2);
    assert!(
        status_b_after_a
            .message
            .as_deref()
            .unwrap()
            .contains("share chain this node does not see")
    );
    assert_eq!(
        status_other_after_a.stage,
        UnknownPoolBlockStage::OtherChainLine
    );
    assert_eq!(status_other_after_a.counts.other_line, 2);
    assert!(
        status_other_after_a
            .message
            .as_deref()
            .unwrap()
            .contains("other rules")
    );

    let (pool_b_one, height_b_one) = mine_pool_block(&node, "PoolB", same_chain_line, 0xb1).await;
    let (pool_b_two, height_b_two) = mine_pool_block(&node, "PoolB", same_chain_line, 0xb2).await;
    raw_b
        .add_candidate_found_block(&found_entry(&pool_b_one, height_b_one, 0x03))
        .unwrap();
    raw_b
        .add_candidate_found_block(&found_entry(&pool_b_two, height_b_two, 0x04))
        .unwrap();
    let _ = mine_ordinary_block(&node, b"lag-b-1").await;
    let _ = mine_ordinary_block(&node, b"lag-b-2").await;

    watcher_a.scan_round().await;
    watcher_b.scan_round().await;

    let status_a_after_b = watcher_a.status();
    let status_b_after_b = watcher_b.status();
    summarize("after-pool-b watcher_a", &status_a_after_b);
    summarize("after-pool-b watcher_b", &status_b_after_b);

    assert_eq!(
        status_a_after_b.stage,
        UnknownPoolBlockStage::UnseenShareChain
    );
    assert_eq!(status_a_after_b.counts.same_line, 2);
    assert_eq!(
        status_a_after_b.blocks[0].bitcoin_blockhash,
        pool_b_two.block_hash()
    );
    assert_eq!(
        status_a_after_b.blocks[1].bitcoin_blockhash,
        pool_b_one.block_hash()
    );
    assert_eq!(status_b_after_b.counts.same_line, 2);
    assert_eq!(
        status_b_after_b.blocks[0].bitcoin_blockhash,
        pool_a_two.block_hash()
    );
    assert_eq!(
        status_b_after_b.blocks[1].bitcoin_blockhash,
        pool_a_one.block_hash()
    );

    //* Simulate late arrival of Pool B's shares into store A.
    raw_a
        .add_candidate_found_block(&found_entry(&pool_b_one, height_b_one, 0x05))
        .unwrap();
    watcher_a.scan_round().await;
    let status_a_one_late = watcher_a.status();
    summarize("after-late-1 watcher_a", &status_a_one_late);
    assert_eq!(status_a_one_late.stage, UnknownPoolBlockStage::Listed);
    assert_eq!(status_a_one_late.counts.total(), 1);
    assert_eq!(status_a_one_late.message, None);

    raw_a
        .add_candidate_found_block(&found_entry(&pool_b_two, height_b_two, 0x06))
        .unwrap();
    watcher_a.scan_round().await;
    let status_a_both_late = watcher_a.status();
    summarize("after-late-2 watcher_a", &status_a_both_late);
    assert_eq!(status_a_both_late.stage, UnknownPoolBlockStage::None);
    assert_eq!(status_a_both_late.counts.total(), 0);

    drop(watcher_a);
    drop(watcher_b);
    drop(watcher_other);
    drop(store_a);
    drop(store_b);
    drop(store_other);
    drop(raw_a);
    drop(raw_b);
    drop(raw_other);
    writer_a.await.unwrap();
    writer_b.await.unwrap();
    writer_other.await.unwrap();
}
