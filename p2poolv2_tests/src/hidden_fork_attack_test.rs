// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Before-and-after tests for the hidden private fork attack described in #374.
//!
//! Each test constructs an honest share chain and a heavier hidden branch
//! splitting at height 1 (new and young nodes) or height 7 (offline node),
//! then checks new nodes, nodes offline past the reorg limit, running nodes,
//! and young chains:
//!
//! - Without trusted shares or deep-split stop (pre-Step-2/3 behaviour), all
//!   three vulnerable node states follow the hidden heavier branch.
//! - With a trusted share checkpoint (Step 2, #378), all three refuse the
//!   conflicting branch without marking it invalid and stay on the honest one.
//! - With deep-split stop (Step 3, #379), behind new and offline nodes stop
//!   instead of choosing, running nodes record `Refused` and keep confirming
//!   honest shares, and young chains still require `trusted_share`.

use bitcoin::Network;
use p2poolv2_lib::accounting::payout::sharechain_pplns::pplns_window::ChainDepths;
use p2poolv2_lib::address::bch_share::BchShareNetwork;
use p2poolv2_lib::config::{Chain, TrustedShare, TrustedShareSource};
use p2poolv2_lib::node::trusted_share::{DeepSplitStage, DeepSplitStatus};
use p2poolv2_lib::shares::bch_genesis;
use p2poolv2_lib::shares::chain::chain_store_handle::ChainStoreHandle;
use p2poolv2_lib::shares::share_block::ShareBlock;
use p2poolv2_lib::store::block_tx_metadata::Status;
use p2poolv2_lib::store::writer::{StoreHandle, StoreWriter, write_channel};
use p2poolv2_lib::store::{HeaderSyncRefusal, Store};
use p2poolv2_lib::test_utils::TestShareBlockBuilder;
use std::slice;
use std::sync::Arc;
use tempfile::TempDir;
use tokio::task::JoinHandle;

/// Small depths so the deep-split and reorg-floor boundaries stay fast:
/// `max_reorg_depth = 6`, `prune_depth = 14`.
const ATTACK_DEPTHS: ChainDepths = ChainDepths {
    coinbase_maturity: 2,
    payout_depth: 6,
    weak_anchor_depth: 2,
};

const BEHIND_OFFSET_SECS: u64 = 10_000;
const CURRENT_OFFSET_SECS: u64 = 200;

struct TestNode {
    handle: ChainStoreHandle,
    store: Arc<Store>,
    writer: JoinHandle<()>,
    _dir: TempDir,
}

impl TestNode {
    async fn open(
        genesis: &ShareBlock,
        depths: Option<ChainDepths>,
        trusted_shares: Vec<TrustedShare>,
        now_secs: u64,
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut raw_store = Store::new(dir.path().to_str().unwrap().to_string(), false)
            .unwrap()
            .with_chain(Chain::BitcoinCash)
            .with_publish_deep_split_global(false)
            .with_now_secs(now_secs)
            .with_trusted_shares(trusted_shares);
        if let Some(depths) = depths {
            raw_store = raw_store.with_depths(depths);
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

fn build_child(parent: &ShareBlock, nonce: u32, time: u32) -> ShareBlock {
    TestShareBlockBuilder::new()
        .bits(parent.header.bits)
        .prev_share_blockhash(parent.block_hash().to_string())
        .nonce(nonce)
        .time(time)
        .build()
}

fn build_branch(
    genesis_time: u32,
    start: &ShareBlock,
    start_height: u32,
    end_height: u32,
    nonce_base: u32,
) -> Vec<ShareBlock> {
    let count = (end_height - start_height + 1) as usize;
    let mut shares = Vec::with_capacity(count);
    let mut parent = start.clone();
    for height in start_height..=end_height {
        let share = build_child(&parent, nonce_base + height, genesis_time + height * 10);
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

fn assert_stopped_status(status: &DeepSplitStatus, expected_split_height: u32) {
    assert_eq!(status.stage, DeepSplitStage::Stopped);
    assert_eq!(status.split_height, expected_split_height);
    assert!(status.message.contains("trusted_share"));
    assert!(status.branches[0].height > 0);
    assert!(status.branches[1].height > 0);
    assert!(!status.branches[0].work.is_empty());
    assert!(!status.branches[1].work.is_empty());
    assert!(!status.branches[0].work_since_split.is_empty());
    assert!(!status.branches[1].work_since_split.is_empty());
    assert!(status.branches[0].time.is_some());
    assert!(status.branches[1].time.is_some());
}

/// Without trusted shares or deep-split stop (`ChainDepths::BITCOIN_CASH` has
/// `reorg_floor == 0` at these heights), a heavier hidden branch wins on a new
/// node, an offline node, and a young chain alike.
#[tokio::test]
async fn hidden_fork_without_protections_fools_new_node_offline_node_and_young_chain() {
    let genesis = bch_genesis::build(BchShareNetwork::Regtest).unwrap();
    let base_time = genesis.header.time;
    let behind_now = u64::from(base_time) + BEHIND_OFFSET_SECS;
    let current_now = u64::from(base_time) + CURRENT_OFFSET_SECS;
    let split = build_child(&genesis, 0x1001, base_time + 10);
    let honest = build_branch(base_time, &split, 2, 8, 0x1000);
    let attacker = build_branch(base_time, &split, 2, 9, 0x2000);
    let honest_tip = honest.last().unwrap().block_hash();
    let attacker_tip = attacker.last().unwrap().block_hash();

    //* New node: starts at genesis, sees honest h1..h8 then heavier hidden a2..a9.
    let new_node = TestNode::open(&genesis, None, Vec::new(), behind_now).await;
    assert!(!new_node.store.is_confirmed_tip_current());
    confirm_shares(&new_node.handle, slice::from_ref(&split)).await;
    confirm_shares(&new_node.handle, &honest).await;
    assert_eq!(new_node.handle.get_chain_tip().unwrap(), honest_tip);
    confirm_shares(&new_node.handle, &attacker).await;
    assert_eq!(new_node.handle.get_chain_tip().unwrap(), attacker_tip);
    assert_eq!(
        new_node.handle.get_mining_base().unwrap().blockhash,
        attacker_tip
    );
    assert!(new_node.store.deep_split().is_none());
    new_node.close().await;

    //* Offline node: stale confirmed tip at h8 (default BCH depths, reorg_floor == 0),
    //* splits at h7, receives honest h9..h14 then heavier hidden a8..a15.
    let offline_prefix = build_branch(base_time, &genesis, 1, 7, 0x3000);
    let offline_split = offline_prefix.last().unwrap();
    let offline_h8 = build_child(offline_split, 0x3008, base_time + 80);
    let offline_honest_tail = build_branch(base_time, &offline_h8, 9, 14, 0x3000);
    let offline_attacker = build_branch(base_time, offline_split, 8, 15, 0x4000);
    let offline_honest_tip = offline_honest_tail.last().unwrap().block_hash();
    let offline_attacker_tip = offline_attacker.last().unwrap().block_hash();
    let offline = TestNode::open(&genesis, None, Vec::new(), behind_now).await;
    confirm_shares(&offline.handle, &offline_prefix).await;
    confirm_shares(&offline.handle, slice::from_ref(&offline_h8)).await;
    assert!(!offline.store.is_confirmed_tip_current());
    assert_eq!(offline.handle.get_tip_height().unwrap(), Some(8));
    confirm_shares(&offline.handle, &offline_honest_tail).await;
    assert_eq!(offline.handle.get_chain_tip().unwrap(), offline_honest_tip);
    confirm_shares(&offline.handle, &offline_attacker).await;
    assert_eq!(
        offline.handle.get_chain_tip().unwrap(),
        offline_attacker_tip
    );
    assert_eq!(
        offline.handle.get_mining_base().unwrap().blockhash,
        offline_attacker_tip
    );
    assert!(offline.store.deep_split().is_none());
    offline.close().await;

    //* Young chain: current confirmed tip at h8 with reorg_floor == 0.
    let young = TestNode::open(&genesis, None, Vec::new(), current_now).await;
    confirm_shares(&young.handle, slice::from_ref(&split)).await;
    confirm_shares(&young.handle, &honest).await;
    assert!(young.store.is_confirmed_tip_current());
    assert_eq!(young.store.reorg_floor().unwrap(), 0);
    confirm_shares(&young.handle, &attacker).await;
    assert_eq!(young.handle.get_chain_tip().unwrap(), attacker_tip);
    assert_eq!(
        young.handle.get_mining_base().unwrap().blockhash,
        attacker_tip
    );
    assert!(young.store.deep_split().is_none());
    young.close().await;
}

/// With a trusted share checkpoint at height 4 (Step 2), new nodes, offline
/// nodes, and young chains all refuse the heavier conflicting branch without
/// marking it `Invalid` and converge on the honest branch.
#[tokio::test]
async fn trusted_share_step2_protects_new_node_offline_node_and_young_chain() {
    let genesis = bch_genesis::build(BchShareNetwork::Regtest).unwrap();
    let base_time = genesis.header.time;
    let behind_now = u64::from(base_time) + BEHIND_OFFSET_SECS;
    let current_now = u64::from(base_time) + CURRENT_OFFSET_SECS;
    let split = build_child(&genesis, 0x1001, base_time + 10);
    let honest = build_branch(base_time, &split, 2, 8, 0x1000);
    let attacker = build_branch(base_time, &split, 2, 9, 0x2000);
    let checkpoint_share = &honest[2]; // height 4
    let honest_tip = honest.last().unwrap().block_hash();
    let attacker_hashes: Vec<_> = attacker.iter().map(ShareBlock::block_hash).collect();
    let trusted = vec![TrustedShare {
        height: 4,
        hash: checkpoint_share.block_hash(),
        source: TrustedShareSource::Config,
        time: Some(u64::from(checkpoint_share.header.time)),
    }];

    //* New node: attacker arrives first and is validated, then honest arrives.
    let new_node = TestNode::open(&genesis, None, trusted.clone(), behind_now).await;
    confirm_shares(&new_node.handle, slice::from_ref(&split)).await;
    confirm_shares(&new_node.handle, &attacker).await;
    assert_eq!(
        new_node.handle.header_sync_refusal(&attacker_hashes, false),
        HeaderSyncRefusal::BranchRefused
    );
    assert_ne!(
        new_node
            .handle
            .get_block_metadata(&attacker[2].block_hash())
            .unwrap()
            .status,
        Status::Invalid
    );
    assert_ne!(
        new_node
            .handle
            .get_block_metadata(&attacker[7].block_hash())
            .unwrap()
            .status,
        Status::Invalid
    );
    confirm_shares(&new_node.handle, &honest).await;
    assert_eq!(new_node.handle.get_chain_tip().unwrap(), honest_tip);
    assert_eq!(
        new_node.handle.get_mining_base().unwrap().blockhash,
        honest_tip
    );
    new_node.close().await;

    //* Offline node: stale confirmed tip at h8 (default BCH depths, reorg_floor == 0),
    //* checkpoint at h11, attacker a8..a15 arrives then honest h9..h14.
    let offline_prefix = build_branch(base_time, &genesis, 1, 7, 0x3000);
    let offline_split = offline_prefix.last().unwrap();
    let offline_h8 = build_child(offline_split, 0x3008, base_time + 80);
    let offline_honest_tail = build_branch(base_time, &offline_h8, 9, 14, 0x3000);
    let offline_attacker = build_branch(base_time, offline_split, 8, 15, 0x4000);
    let offline_checkpoint = &offline_honest_tail[2]; // height 11
    let offline_honest_tip = offline_honest_tail.last().unwrap().block_hash();
    let offline_attacker_hashes: Vec<_> = offline_attacker
        .iter()
        .map(ShareBlock::block_hash)
        .collect();
    let offline_trusted = vec![TrustedShare {
        height: 11,
        hash: offline_checkpoint.block_hash(),
        source: TrustedShareSource::Config,
        time: Some(u64::from(offline_checkpoint.header.time)),
    }];
    let offline = TestNode::open(&genesis, None, offline_trusted, behind_now).await;
    confirm_shares(&offline.handle, &offline_prefix).await;
    confirm_shares(&offline.handle, slice::from_ref(&offline_h8)).await;
    assert!(!offline.store.is_confirmed_tip_current());
    assert_eq!(offline.handle.get_tip_height().unwrap(), Some(8));
    confirm_shares(&offline.handle, &offline_attacker).await;
    assert_eq!(
        offline
            .handle
            .header_sync_refusal(&offline_attacker_hashes, false),
        HeaderSyncRefusal::BranchRefused
    );
    assert_ne!(
        offline
            .handle
            .get_block_metadata(&offline_attacker[3].block_hash())
            .unwrap()
            .status,
        Status::Invalid
    );
    assert_ne!(
        offline
            .handle
            .get_block_metadata(&offline_attacker[7].block_hash())
            .unwrap()
            .status,
        Status::Invalid
    );
    confirm_shares(&offline.handle, &offline_honest_tail).await;
    assert_eq!(offline.handle.get_chain_tip().unwrap(), offline_honest_tip);
    assert_eq!(
        offline.handle.get_mining_base().unwrap().blockhash,
        offline_honest_tip
    );
    offline.close().await;

    //* Young chain: current confirmed tip at h8 with reorg_floor == 0.
    let young = TestNode::open(&genesis, None, trusted, current_now).await;
    confirm_shares(&young.handle, slice::from_ref(&split)).await;
    confirm_shares(&young.handle, &honest).await;
    assert!(young.store.is_confirmed_tip_current());
    assert_eq!(young.store.reorg_floor().unwrap(), 0);
    confirm_shares(&young.handle, &attacker).await;
    assert_eq!(
        young.handle.header_sync_refusal(&attacker_hashes, false),
        HeaderSyncRefusal::BranchRefused
    );
    assert_ne!(
        young
            .handle
            .get_block_metadata(&attacker[2].block_hash())
            .unwrap()
            .status,
        Status::Invalid
    );
    assert_ne!(
        young
            .handle
            .get_block_metadata(&attacker[7].block_hash())
            .unwrap()
            .status,
        Status::Invalid
    );
    assert_eq!(young.handle.get_chain_tip().unwrap(), honest_tip);
    assert_eq!(
        young.handle.get_mining_base().unwrap().blockhash,
        honest_tip
    );
    young.close().await;
}

/// With deep-split stop (Step 3, `max_reorg_depth = 6`) and no trusted share:
/// - behind new nodes stop in both arrival orders and block progression;
/// - behind offline nodes stop instead of adopting the hidden branch;
/// - running nodes record `Refused` and keep confirming honest shares;
/// - young chains within `max_reorg_depth` still yield without `trusted_share`.
#[tokio::test]
async fn deep_split_stop_step3_stops_new_and_offline_nodes_and_protects_running_node() {
    let genesis = bch_genesis::build(BchShareNetwork::Regtest).unwrap();
    let base_time = genesis.header.time;
    let behind_now = u64::from(base_time) + BEHIND_OFFSET_SECS;
    let current_now = u64::from(base_time) + CURRENT_OFFSET_SECS;
    let split = build_child(&genesis, 0x1001, base_time + 10);
    let honest = build_branch(base_time, &split, 2, 9, 0x1000);
    let attacker = build_branch(base_time, &split, 2, 9, 0x2000);
    let honest_h8 = &honest[..7]; // heights 2..=8
    let honest_h9 = &honest[7]; // height 9
    let honest_h8_hash = honest[6].block_hash();
    let attacker_hashes: Vec<_> = attacker.iter().map(ShareBlock::block_hash).collect();

    //* New node, honest first (behind).
    let new_honest_first =
        TestNode::open(&genesis, Some(ATTACK_DEPTHS), Vec::new(), behind_now).await;
    confirm_shares(&new_honest_first.handle, slice::from_ref(&split)).await;
    confirm_shares(&new_honest_first.handle, honest_h8).await;
    assert!(!new_honest_first.store.is_confirmed_tip_current());
    send_headers(&new_honest_first.handle, &attacker).await;
    assert!(new_honest_first.handle.is_deep_split_stopped());
    let status = new_honest_first.store.deep_split().unwrap();
    assert_stopped_status(&status, 1);
    assert_eq!(status.split_hash, split.block_hash().to_string());
    assert_eq!(
        new_honest_first
            .handle
            .header_sync_refusal(&attacker_hashes, false),
        HeaderSyncRefusal::DeepSplitStopped
    );
    assert_eq!(
        new_honest_first
            .handle
            .organise_header(honest_h9.header.clone())
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        new_honest_first.handle.organise_block().await.unwrap(),
        None
    );
    new_honest_first.close().await;

    //* New node, attacker first (behind).
    let new_attacker_first =
        TestNode::open(&genesis, Some(ATTACK_DEPTHS), Vec::new(), behind_now).await;
    confirm_shares(&new_attacker_first.handle, slice::from_ref(&split)).await;
    confirm_shares(&new_attacker_first.handle, &attacker).await;
    assert!(!new_attacker_first.store.is_confirmed_tip_current());
    send_headers(&new_attacker_first.handle, honest_h8).await;
    assert!(new_attacker_first.handle.is_deep_split_stopped());
    let status = new_attacker_first.store.deep_split().unwrap();
    assert_stopped_status(&status, 1);
    assert_eq!(
        new_attacker_first
            .handle
            .header_sync_refusal(&attacker_hashes, false),
        HeaderSyncRefusal::DeepSplitStopped
    );
    new_attacker_first.close().await;

    //* Offline node: stale confirmed tip at h8 (`reorg_floor == 2 <= split 7`),
    //* sees honest h9..h14 headers then competing heavier a8..a15 headers.
    let offline_prefix = build_branch(base_time, &genesis, 1, 7, 0x3000);
    let offline_split = offline_prefix.last().unwrap();
    let offline_h8 = build_child(offline_split, 0x3008, base_time + 80);
    let offline_honest_tail = build_branch(base_time, &offline_h8, 9, 14, 0x3000);
    let offline_attacker = build_branch(base_time, offline_split, 8, 15, 0x4000);
    let offline = TestNode::open(&genesis, Some(ATTACK_DEPTHS), Vec::new(), behind_now).await;
    confirm_shares(&offline.handle, &offline_prefix).await;
    confirm_shares(&offline.handle, slice::from_ref(&offline_h8)).await;
    assert!(!offline.store.is_confirmed_tip_current());
    assert_eq!(offline.store.reorg_floor().unwrap(), 2);
    send_headers(&offline.handle, &offline_honest_tail).await;
    send_headers(&offline.handle, &offline_attacker).await;
    assert!(offline.handle.is_deep_split_stopped());
    let offline_status = offline.store.deep_split().unwrap();
    assert_stopped_status(&offline_status, 7);
    assert_eq!(
        offline_status.split_hash,
        offline_split.block_hash().to_string()
    );
    assert_eq!(offline.handle.organise_block().await.unwrap(), None);
    assert_eq!(
        offline.handle.get_chain_tip().unwrap(),
        offline_h8.block_hash()
    );
    offline.close().await;

    //* Running node: current confirmed tip at h8 (`reorg_floor == 2 > 1`).
    let running = TestNode::open(&genesis, Some(ATTACK_DEPTHS), Vec::new(), current_now).await;
    confirm_shares(&running.handle, slice::from_ref(&split)).await;
    confirm_shares(&running.handle, honest_h8).await;
    assert!(running.store.is_confirmed_tip_current());
    assert_eq!(running.store.reorg_floor().unwrap(), 2);
    send_headers(&running.handle, &attacker).await;
    assert!(!running.handle.is_deep_split_stopped());
    assert_eq!(
        running.store.deep_split().unwrap().stage,
        DeepSplitStage::Refused
    );
    assert_eq!(
        running.handle.get_mining_base().unwrap().blockhash,
        honest_h8_hash
    );
    confirm_shares(&running.handle, slice::from_ref(honest_h9)).await;
    assert_eq!(running.handle.get_tip_height().unwrap(), Some(9));
    assert_eq!(
        running.handle.get_chain_tip().unwrap(),
        honest_h9.block_hash()
    );
    running.close().await;

    //* Young chain contrast: height 4 <= max_reorg_depth (6), no trusted_share.
    let young = TestNode::open(&genesis, Some(ATTACK_DEPTHS), Vec::new(), current_now).await;
    let young_honest = &honest[..3]; // heights 2..=4
    let young_attacker = &attacker[..4]; // heights 2..=5
    let young_attacker_tip = young_attacker.last().unwrap().block_hash();
    confirm_shares(&young.handle, slice::from_ref(&split)).await;
    confirm_shares(&young.handle, young_honest).await;
    assert!(young.store.is_confirmed_tip_current());
    assert_eq!(young.store.reorg_floor().unwrap(), 0);
    confirm_shares(&young.handle, young_attacker).await;
    assert!(!young.handle.is_deep_split_stopped());
    assert!(young.store.deep_split().is_none());
    assert_eq!(young.handle.get_chain_tip().unwrap(), young_attacker_tip);
    assert_eq!(
        young.handle.get_mining_base().unwrap().blockhash,
        young_attacker_tip
    );
    young.close().await;
}
