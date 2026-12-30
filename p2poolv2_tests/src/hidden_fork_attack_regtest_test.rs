// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! End-to-end regtest verification of the hidden private fork attack and all
//! three defenses from #374 against a real Bitcoin Cash node (BCHN or Knuth).
//!
//! Uses only node-agnostic RPC calls (`getbestblockhash`, `getblockheader`,
//! `submitblock`, and `TestUnknownPoolBlockWatcher`'s scans:
//! `getbestblockhash`, `getblockchaininfo`, `getblockhash`, `getblockheader`,
//! and `getblock <hash> 0`).
//!
//! Run against a local regtest node with:
//!
//! ```text
//! P2POOL_TEST_NODE_RPC_URL=http://127.0.0.1:19443 \
//! P2POOL_TEST_NODE_RPC_USER=p2pool P2POOL_TEST_NODE_RPC_PASSWORD=p2pool \
//! cargo nextest run --locked -p p2poolv2_tests --run-ignored only \
//!     --no-capture -E 'test(node_regtest_hidden_fork_attack)' -j 1
//! ```

use crate::payout_tree_regtest_test::regtest_node;
use crate::unknown_pool_blocks_regtest_test::{found_entry, mine_ordinary_block, mine_pool_block};
use bitcoin::hashes::Hash;
use bitcoin::{Block, BlockHash, Network};
use p2poolv2_lib::accounting::payout::sharechain_pplns::pplns_window::ChainDepths;
use p2poolv2_lib::address::bch_share::BchShareNetwork;
use p2poolv2_lib::config::{Chain, TrustedShare, TrustedShareSource};
use p2poolv2_lib::node::TestUnknownPoolBlockWatcher;
use p2poolv2_lib::node::trusted_share::DeepSplitStage;
use p2poolv2_lib::node::unknown_pool_blocks::UnknownPoolBlockStage;
use p2poolv2_lib::shares::bch_genesis;
use p2poolv2_lib::shares::chain::chain_store_handle::ChainStoreHandle;
use p2poolv2_lib::shares::share_block::ShareBlock;
use p2poolv2_lib::store::block_tx_metadata::Status;
use p2poolv2_lib::store::writer::{StoreHandle, StoreWriter, write_channel};
use p2poolv2_lib::store::{HeaderSyncRefusal, Store};
use p2poolv2_lib::stratum::work::coinbase_tag::ShareChainId;
use p2poolv2_lib::test_utils::TestShareBlockBuilder;
use std::slice;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tempfile::TempDir;
use tokio::task::JoinHandle;

const ATTACK_DEPTHS: ChainDepths = ChainDepths {
    coinbase_maturity: 2,
    payout_depth: 6,
    weak_anchor_depth: 2,
};

const BEHIND_OFFSET_SECS: u64 = 10_000;
const CURRENT_OFFSET_SECS: u64 = 200;

struct RegtestShareNode {
    handle: ChainStoreHandle,
    store: Arc<Store>,
    writer: JoinHandle<()>,
    _dir: TempDir,
}

impl RegtestShareNode {
    async fn open(
        genesis: &ShareBlock,
        depths: Option<ChainDepths>,
        trusted_shares: Vec<TrustedShare>,
        now_secs: Option<u64>,
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut raw_store = Store::new(dir.path().to_str().unwrap().to_string(), false)
            .unwrap()
            .with_chain(Chain::BitcoinCash)
            .with_publish_deep_split_global(false)
            .with_trusted_shares(trusted_shares);
        if let Some(depths) = depths {
            raw_store = raw_store.with_depths(depths);
        }
        if let Some(now_secs) = now_secs {
            raw_store = raw_store.with_now_secs(now_secs);
        }
        let store = Arc::new(raw_store);
        let mut batch = Store::get_write_batch();
        store.setup_genesis(genesis, &mut batch).unwrap();
        store.commit_batch(batch).unwrap();

        let (write_tx, write_rx) = write_channel();
        let writer_store = store.clone();
        let writer =
            tokio::task::spawn_blocking(move || StoreWriter::new(writer_store, write_rx).run());
        let handle =
            ChainStoreHandle::new(StoreHandle::new(store.clone(), write_tx), Network::Regtest);
        Self {
            handle,
            store,
            writer,
            _dir: dir,
        }
    }

    async fn close(self) {
        drop(self.handle);
        drop(self.store);
        self.writer.await.unwrap();
    }
}

fn build_regtest_share(
    parent: &ShareBlock,
    bch_block: &Block,
    nonce: u32,
    time: u32,
) -> ShareBlock {
    TestShareBlockBuilder::new()
        .bitcoin_header(bch_block.clone())
        .bits(parent.header.bits)
        .prev_share_blockhash(parent.block_hash().to_string())
        .nonce(nonce)
        .time(time)
        .build()
}

fn build_regtest_branch(
    genesis_time: u32,
    start: &ShareBlock,
    start_height: u32,
    end_height: u32,
    nonce_base: u32,
    blocks: &[Block],
) -> Vec<ShareBlock> {
    let count = (end_height - start_height + 1) as usize;
    let mut shares = Vec::with_capacity(count);
    let mut parent = start.clone();
    for height in start_height..=end_height {
        let block = &blocks[(height as usize) % blocks.len()];
        let share = build_regtest_share(
            &parent,
            block,
            nonce_base + height,
            genesis_time + height * 10,
        );
        parent = share.clone();
        shares.push(share);
    }
    shares
}

async fn confirm_shares(handle: &ChainStoreHandle, shares: &[ShareBlock]) {
    for share in shares {
        handle.add_share_block(share.clone()).await.unwrap();
        handle.organise_header(share.header.clone()).await.unwrap();
        handle.mark_block_valid(share.block_hash()).await.unwrap();
        handle.organise_block().await.unwrap();
    }
}

async fn send_headers(handle: &ChainStoreHandle, shares: &[ShareBlock]) {
    for share in shares {
        handle.organise_header(share.header.clone()).await.unwrap();
    }
}

#[tokio::test]
#[ignore = "needs a regtest node: set P2POOL_TEST_NODE_RPC_URL"]
async fn node_regtest_hidden_fork_attack_before_and_after_defenses() {
    let node = regtest_node();
    let chain_line = ShareChainId::new(
        Network::Regtest,
        Chain::BitcoinCash,
        BlockHash::from_byte_array([0x44; 32]),
    );

    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as u32;
    let watcher_genesis = TestShareBlockBuilder::new()
        .nonce(0x4400_0001)
        .time(now_secs)
        .build();
    let watch_node = RegtestShareNode::open(&watcher_genesis, None, Vec::new(), None).await;
    assert!(watch_node.handle.is_current());
    let mut watcher = TestUnknownPoolBlockWatcher::new(
        node.clone(),
        watch_node.handle.clone(),
        chain_line,
        false,
    );

    //* Establish baseline before mining honest and hidden pool blocks.
    let (spacer_one, _) = mine_ordinary_block(&node, b"attack-spacer-1").await;
    let (spacer_two, _) = mine_ordinary_block(&node, b"attack-spacer-2").await;
    watcher.scan_round().await;

    let (honest_bch_one, honest_h_one) =
        mine_pool_block(&node, "HonestPool", chain_line, 0x11).await;
    let (honest_bch_two, honest_h_two) =
        mine_pool_block(&node, "HonestPool", chain_line, 0x12).await;
    watch_node
        .store
        .add_candidate_found_block(&found_entry(&honest_bch_one, honest_h_one, 0x21))
        .unwrap();
    watch_node
        .store
        .add_candidate_found_block(&found_entry(&honest_bch_two, honest_h_two, 0x22))
        .unwrap();

    let (attacker_bch_one, _) = mine_pool_block(&node, "HiddenFork", chain_line, 0xa1).await;
    let (attacker_bch_two, _) = mine_pool_block(&node, "HiddenFork", chain_line, 0xa2).await;
    let (lag_one, _) = mine_ordinary_block(&node, b"attack-lag-1").await;
    let (lag_two, _) = mine_ordinary_block(&node, b"attack-lag-2").await;

    //* Stage 1: unknown pool block alarm (Step 1, #377) detects the two hidden blocks.
    watcher.scan_round().await;
    let alarm_status = watcher.status();
    println!(
        "hidden fork attack step1: stage={:?} same_line={} other_line={} no_tag={}",
        alarm_status.stage,
        alarm_status.counts.same_line,
        alarm_status.counts.other_line,
        alarm_status.counts.no_tag
    );
    assert_eq!(alarm_status.stage, UnknownPoolBlockStage::UnseenShareChain);
    assert_eq!(alarm_status.counts.same_line, 2);
    assert_eq!(alarm_status.blocks.len(), 2);
    assert_eq!(
        alarm_status.blocks[0].bitcoin_blockhash,
        attacker_bch_two.block_hash()
    );
    assert_eq!(
        alarm_status.blocks[1].bitcoin_blockhash,
        attacker_bch_one.block_hash()
    );
    drop(watcher);
    watch_node.close().await;

    let honest_blocks = vec![
        spacer_one,
        spacer_two,
        honest_bch_one,
        honest_bch_two,
        lag_one.clone(),
        lag_two.clone(),
    ];
    let attacker_blocks = vec![attacker_bch_one, attacker_bch_two, lag_one, lag_two];

    let genesis = bch_genesis::build(BchShareNetwork::Regtest).unwrap();
    let base_time = genesis.header.time;
    let behind_now = u64::from(base_time) + BEHIND_OFFSET_SECS;
    let current_now = u64::from(base_time) + CURRENT_OFFSET_SECS;
    let split = build_regtest_share(&genesis, &honest_blocks[0], 0x5001, base_time + 10);
    let honest = build_regtest_branch(base_time, &split, 2, 9, 0x5000, &honest_blocks);
    let attacker = build_regtest_branch(base_time, &split, 2, 9, 0x6000, &attacker_blocks);
    let honest_h8 = &honest[..7];
    let honest_h9 = &honest[7];
    let honest_h8_hash = honest[6].block_hash();
    let attacker_tip = attacker.last().unwrap().block_hash();
    let attacker_hashes: Vec<_> = attacker.iter().map(ShareBlock::block_hash).collect();

    //* Stage 2: before Steps 2 and 3, new, offline, and young nodes adopt the hidden fork.
    let unprotected_new =
        RegtestShareNode::open(&genesis, None, Vec::new(), Some(behind_now)).await;
    confirm_shares(&unprotected_new.handle, slice::from_ref(&split)).await;
    confirm_shares(&unprotected_new.handle, honest_h8).await;
    confirm_shares(&unprotected_new.handle, &attacker).await;
    assert_eq!(
        unprotected_new.handle.get_chain_tip().unwrap(),
        attacker_tip
    );
    assert_eq!(
        unprotected_new.handle.get_mining_base().unwrap().blockhash,
        attacker_tip
    );
    unprotected_new.close().await;

    let offline_prefix = build_regtest_branch(base_time, &genesis, 1, 7, 0x7000, &honest_blocks);
    let offline_split = offline_prefix.last().unwrap();
    let offline_h8 = build_regtest_share(offline_split, &honest_blocks[2], 0x7008, base_time + 80);
    let offline_honest_tail =
        build_regtest_branch(base_time, &offline_h8, 9, 14, 0x7000, &honest_blocks);
    let offline_attacker =
        build_regtest_branch(base_time, offline_split, 8, 15, 0x8000, &attacker_blocks);
    let offline_honest_tip = offline_honest_tail.last().unwrap().block_hash();
    let offline_attacker_tip = offline_attacker.last().unwrap().block_hash();
    let offline_attacker_hashes: Vec<_> = offline_attacker
        .iter()
        .map(ShareBlock::block_hash)
        .collect();

    let unprotected_offline =
        RegtestShareNode::open(&genesis, None, Vec::new(), Some(behind_now)).await;
    confirm_shares(&unprotected_offline.handle, &offline_prefix).await;
    confirm_shares(&unprotected_offline.handle, slice::from_ref(&offline_h8)).await;
    assert!(!unprotected_offline.store.is_confirmed_tip_current());
    assert_eq!(
        unprotected_offline.handle.get_tip_height().unwrap(),
        Some(8)
    );
    confirm_shares(&unprotected_offline.handle, &offline_honest_tail).await;
    confirm_shares(&unprotected_offline.handle, &offline_attacker).await;
    assert_eq!(
        unprotected_offline.handle.get_chain_tip().unwrap(),
        offline_attacker_tip
    );
    unprotected_offline.close().await;

    let unprotected_young =
        RegtestShareNode::open(&genesis, None, Vec::new(), Some(current_now)).await;
    confirm_shares(&unprotected_young.handle, slice::from_ref(&split)).await;
    confirm_shares(&unprotected_young.handle, honest_h8).await;
    assert!(unprotected_young.store.is_confirmed_tip_current());
    confirm_shares(&unprotected_young.handle, &attacker).await;
    assert_eq!(
        unprotected_young.handle.get_chain_tip().unwrap(),
        attacker_tip
    );
    println!("hidden fork attack before defenses: new=attacker offline=attacker young=attacker");
    unprotected_young.close().await;

    //* Stage 3: Step 2 trusted_share protects new, offline, and young nodes.
    let checkpoint = &honest[2]; // height 4
    let trusted = vec![TrustedShare {
        height: 4,
        hash: checkpoint.block_hash(),
        source: TrustedShareSource::Config,
        time: Some(u64::from(checkpoint.header.time)),
    }];

    let trusted_new =
        RegtestShareNode::open(&genesis, None, trusted.clone(), Some(behind_now)).await;
    confirm_shares(&trusted_new.handle, slice::from_ref(&split)).await;
    confirm_shares(&trusted_new.handle, &attacker).await;
    assert_eq!(
        trusted_new
            .handle
            .header_sync_refusal(&attacker_hashes, false),
        HeaderSyncRefusal::BranchRefused
    );
    assert_ne!(
        trusted_new
            .handle
            .get_block_metadata(&attacker[2].block_hash())
            .unwrap()
            .status,
        Status::Invalid
    );
    assert_ne!(
        trusted_new
            .handle
            .get_block_metadata(&attacker[7].block_hash())
            .unwrap()
            .status,
        Status::Invalid
    );
    confirm_shares(&trusted_new.handle, honest_h8).await;
    assert_eq!(trusted_new.handle.get_chain_tip().unwrap(), honest_h8_hash);
    assert_eq!(
        trusted_new.handle.get_mining_base().unwrap().blockhash,
        honest_h8_hash
    );
    trusted_new.close().await;

    let offline_checkpoint = &offline_honest_tail[2]; // height 11
    let offline_trusted = vec![TrustedShare {
        height: 11,
        hash: offline_checkpoint.block_hash(),
        source: TrustedShareSource::Config,
        time: Some(u64::from(offline_checkpoint.header.time)),
    }];

    let trusted_offline =
        RegtestShareNode::open(&genesis, None, offline_trusted, Some(behind_now)).await;
    confirm_shares(&trusted_offline.handle, &offline_prefix).await;
    confirm_shares(&trusted_offline.handle, slice::from_ref(&offline_h8)).await;
    assert!(!trusted_offline.store.is_confirmed_tip_current());
    assert_eq!(trusted_offline.handle.get_tip_height().unwrap(), Some(8));
    confirm_shares(&trusted_offline.handle, &offline_attacker).await;
    assert_eq!(
        trusted_offline
            .handle
            .header_sync_refusal(&offline_attacker_hashes, false),
        HeaderSyncRefusal::BranchRefused
    );
    assert_ne!(
        trusted_offline
            .handle
            .get_block_metadata(&offline_attacker[3].block_hash())
            .unwrap()
            .status,
        Status::Invalid
    );
    assert_ne!(
        trusted_offline
            .handle
            .get_block_metadata(&offline_attacker[7].block_hash())
            .unwrap()
            .status,
        Status::Invalid
    );
    confirm_shares(&trusted_offline.handle, &offline_honest_tail).await;
    assert_eq!(
        trusted_offline.handle.get_chain_tip().unwrap(),
        offline_honest_tip
    );
    trusted_offline.close().await;

    let trusted_young = RegtestShareNode::open(&genesis, None, trusted, Some(current_now)).await;
    confirm_shares(&trusted_young.handle, slice::from_ref(&split)).await;
    confirm_shares(&trusted_young.handle, honest_h8).await;
    confirm_shares(&trusted_young.handle, &attacker).await;
    assert_eq!(
        trusted_young
            .handle
            .header_sync_refusal(&attacker_hashes, false),
        HeaderSyncRefusal::BranchRefused
    );
    assert_ne!(
        trusted_young
            .handle
            .get_block_metadata(&attacker[2].block_hash())
            .unwrap()
            .status,
        Status::Invalid
    );
    assert_ne!(
        trusted_young
            .handle
            .get_block_metadata(&attacker[7].block_hash())
            .unwrap()
            .status,
        Status::Invalid
    );
    assert_eq!(
        trusted_young.handle.get_chain_tip().unwrap(),
        honest_h8_hash
    );
    println!("hidden fork attack step2 trusted_share: new=honest offline=honest young=honest");
    trusted_young.close().await;

    //* Stage 4: Step 3 deep-split stop (max_reorg_depth = 6, no trusted_share).
    let stopped_honest_first =
        RegtestShareNode::open(&genesis, Some(ATTACK_DEPTHS), Vec::new(), Some(behind_now)).await;
    confirm_shares(&stopped_honest_first.handle, slice::from_ref(&split)).await;
    confirm_shares(&stopped_honest_first.handle, honest_h8).await;
    send_headers(&stopped_honest_first.handle, &attacker).await;
    assert!(stopped_honest_first.handle.is_deep_split_stopped());
    assert_eq!(
        stopped_honest_first.store.deep_split().unwrap().stage,
        DeepSplitStage::Stopped
    );
    assert!(
        stopped_honest_first
            .store
            .deep_split()
            .unwrap()
            .message
            .contains("trusted_share")
    );
    stopped_honest_first.close().await;

    let stopped_attacker_first =
        RegtestShareNode::open(&genesis, Some(ATTACK_DEPTHS), Vec::new(), Some(behind_now)).await;
    confirm_shares(&stopped_attacker_first.handle, slice::from_ref(&split)).await;
    confirm_shares(&stopped_attacker_first.handle, &attacker).await;
    send_headers(&stopped_attacker_first.handle, honest_h8).await;
    assert!(stopped_attacker_first.handle.is_deep_split_stopped());
    assert_eq!(
        stopped_attacker_first.store.deep_split().unwrap().stage,
        DeepSplitStage::Stopped
    );
    stopped_attacker_first.close().await;

    let stopped_offline =
        RegtestShareNode::open(&genesis, Some(ATTACK_DEPTHS), Vec::new(), Some(behind_now)).await;
    confirm_shares(&stopped_offline.handle, &offline_prefix).await;
    confirm_shares(&stopped_offline.handle, slice::from_ref(&offline_h8)).await;
    assert!(!stopped_offline.store.is_confirmed_tip_current());
    assert_eq!(stopped_offline.store.reorg_floor().unwrap(), 2);
    send_headers(&stopped_offline.handle, &offline_honest_tail).await;
    send_headers(&stopped_offline.handle, &offline_attacker).await;
    assert!(stopped_offline.handle.is_deep_split_stopped());
    assert_eq!(stopped_offline.store.deep_split().unwrap().split_height, 7);
    assert_eq!(stopped_offline.handle.organise_block().await.unwrap(), None);
    assert_eq!(
        stopped_offline.handle.get_chain_tip().unwrap(),
        offline_h8.block_hash()
    );
    stopped_offline.close().await;

    let running =
        RegtestShareNode::open(&genesis, Some(ATTACK_DEPTHS), Vec::new(), Some(current_now)).await;
    confirm_shares(&running.handle, slice::from_ref(&split)).await;
    confirm_shares(&running.handle, honest_h8).await;
    send_headers(&running.handle, &attacker).await;
    assert!(!running.handle.is_deep_split_stopped());
    assert_eq!(
        running.store.deep_split().unwrap().stage,
        DeepSplitStage::Refused
    );
    confirm_shares(&running.handle, slice::from_ref(honest_h9)).await;
    assert_eq!(running.handle.get_tip_height().unwrap(), Some(9));
    running.close().await;

    let young_step3_only =
        RegtestShareNode::open(&genesis, Some(ATTACK_DEPTHS), Vec::new(), Some(current_now)).await;
    confirm_shares(&young_step3_only.handle, slice::from_ref(&split)).await;
    confirm_shares(&young_step3_only.handle, &honest[..3]).await;
    confirm_shares(&young_step3_only.handle, &attacker[..4]).await;
    assert!(!young_step3_only.handle.is_deep_split_stopped());
    assert!(young_step3_only.store.deep_split().is_none());
    assert_eq!(
        young_step3_only.handle.get_chain_tip().unwrap(),
        attacker[3].block_hash()
    );
    println!(
        "hidden fork attack step3 deep-split: new_honest_first=stopped new_attacker_first=stopped offline=stopped running=refused_continued young_without_trusted_share=attacker"
    );
    young_step3_only.close().await;
}
