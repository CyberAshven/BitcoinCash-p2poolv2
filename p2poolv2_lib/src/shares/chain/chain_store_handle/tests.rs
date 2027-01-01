use crate::config::{BitcoinCashNetwork, PoolMode};
use crate::pool_difficulty::AsertParent;
use crate::shares::bch_asert::BchAsert;
use crate::shares::bch_asert::tests::{MAINNET_PAIRS, header};
use crate::shares::bch_headers::KnownBchHeader;
use crate::store::Store;
use crate::store::found_block::{EffortSnapshot, FoundBlock};
use crate::store::script_history::{ScriptHistoryEntry, ScriptHistoryPage, script_hash};
use crate::store::writer::StoreError;
use crate::test_utils::{
    TestShareBlockBuilder, build_confirmed_test_chain, funding_outpoint, genesis_for_tests,
    setup_test_bitcoin_cash_chain_store_handle, setup_test_chain_store_handle,
    store_test_header_chain, test_funding_transaction,
};
use bitcoin::BlockHash;
use bitcoin::Target;
use bitcoin::block::Header;
use bitcoin::hashes::Hash;
use bitcoin::pow::CompactTarget;
use std::time::{SystemTime, UNIX_EPOCH};

/// A store already holding another share chain must be rejected, not
/// quietly given a second genesis. This is the stale-store case an
/// operator hits by upgrading across a chain reset without deleting the
/// store directory.
///
/// The restart is simulated by calling init again with a different
/// genesis: the in-memory genesis blockhash a real restart clears does
/// not gate this path, so the branch taken is the same one.
#[tokio::test]
async fn test_init_or_setup_genesis_rejects_store_built_on_another_chain() {
    let (chain_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let genesis = genesis_for_tests();
    chain_handle
        .init_or_setup_genesis(genesis.clone())
        .await
        .unwrap();

    let other_genesis = TestShareBlockBuilder::new().nonce(0xe9695792).build();
    assert_ne!(other_genesis.block_hash(), genesis.block_hash());

    let error = chain_handle
        .init_or_setup_genesis(other_genesis)
        .await
        .expect_err("store on another chain must be rejected");

    assert!(
        matches!(error, StoreError::GenesisMismatch(_)),
        "expected GenesisMismatch, got {error:?}"
    );
    assert!(
        error
            .to_string()
            .contains(&genesis.block_hash().to_string()),
        "error must name the genesis already in the store: {error}"
    );
}

/// Hydrapool must start on a store built on another share chain, so an
/// upgrade across a genesis change does not stop the pool. The code's
/// genesis replaces the stored one as the confirmed tip at height 0.
#[tokio::test]
async fn test_init_for_mode_hydrapool_replaces_genesis_of_another_chain() {
    let (chain_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let genesis = genesis_for_tests();
    chain_handle
        .init_or_setup_genesis(genesis.clone())
        .await
        .unwrap();

    let other_genesis = TestShareBlockBuilder::new().nonce(0xe9695792).build();
    assert_ne!(other_genesis.block_hash(), genesis.block_hash());

    chain_handle
        .init_for_mode(other_genesis.clone(), PoolMode::Hydrapool)
        .await
        .unwrap();

    assert_eq!(
        chain_handle.get_confirmed_at_height(0).unwrap(),
        other_genesis.block_hash()
    );
    assert_eq!(
        chain_handle.get_chain_tip().unwrap(),
        other_genesis.block_hash()
    );
    assert_eq!(chain_handle.get_tip_height().unwrap(), Some(0));
    assert_eq!(
        chain_handle.get_genesis_blockhash(),
        Some(other_genesis.block_hash())
    );
}

/// In Hydrapool mode, a store already on the code's genesis is
/// initialised from the store, leaving the confirmed chain as it was.
#[tokio::test]
async fn test_init_for_mode_hydrapool_keeps_matching_genesis() {
    let (chain_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let genesis = genesis_for_tests();
    chain_handle
        .init_or_setup_genesis(genesis.clone())
        .await
        .unwrap();

    chain_handle
        .init_for_mode(genesis.clone(), PoolMode::Hydrapool)
        .await
        .unwrap();

    assert_eq!(
        chain_handle.get_confirmed_at_height(0).unwrap(),
        genesis.block_hash()
    );
    assert_eq!(chain_handle.get_chain_tip().unwrap(), genesis.block_hash());
    assert_eq!(chain_handle.get_tip_height().unwrap(), Some(0));
}

/// An empty store in Hydrapool mode takes the same path as
/// `init_or_setup_genesis`: there is no confirmed block at height 0,
/// so the code's genesis is set up and confirmed there.
#[tokio::test]
async fn test_init_for_mode_hydrapool_sets_up_empty_store() {
    let (chain_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let genesis = genesis_for_tests();

    chain_handle
        .init_for_mode(genesis.clone(), PoolMode::Hydrapool)
        .await
        .unwrap();

    assert_eq!(
        chain_handle.get_confirmed_at_height(0).unwrap(),
        genesis.block_hash()
    );
    assert_eq!(chain_handle.get_chain_tip().unwrap(), genesis.block_hash());
    assert_eq!(chain_handle.get_tip_height().unwrap(), Some(0));
    assert_eq!(
        chain_handle.get_genesis_blockhash(),
        Some(genesis.block_hash())
    );
}

/// P2Poolv2 mode must keep rejecting a store built on another share
/// chain, since it would serve the old chain to peers on the new one.
#[tokio::test]
async fn test_init_for_mode_p2poolv2_rejects_store_built_on_another_chain() {
    let (chain_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let genesis = genesis_for_tests();
    chain_handle
        .init_or_setup_genesis(genesis.clone())
        .await
        .unwrap();

    let other_genesis = TestShareBlockBuilder::new().nonce(0xe9695792).build();
    assert_ne!(other_genesis.block_hash(), genesis.block_hash());

    let error = chain_handle
        .init_for_mode(other_genesis, PoolMode::P2poolv2)
        .await
        .expect_err("store on another chain must be rejected");

    assert!(
        matches!(error, StoreError::GenesisMismatch(_)),
        "expected GenesisMismatch, got {error:?}"
    );
    assert_eq!(
        chain_handle.get_confirmed_at_height(0).unwrap(),
        genesis.block_hash()
    );
    assert_eq!(chain_handle.get_chain_tip().unwrap(), genesis.block_hash());
    assert_eq!(
        chain_handle.get_genesis_blockhash(),
        Some(genesis.block_hash())
    );
}

/// Hydrapool replaces a store that holds only another genesis. A store
/// with a confirmed share above that genesis was used as a real share
/// chain, so the original mismatch is returned and the chain stays.
#[tokio::test]
async fn test_init_for_mode_hydrapool_rejects_confirmed_share_above_genesis() {
    let (chain_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let blocks = build_confirmed_test_chain(&chain_handle, 1).await;
    let genesis_hash = blocks[0].block_hash();
    let height_1_hash = blocks[1].block_hash();
    assert_eq!(chain_handle.get_tip_height().unwrap(), Some(1));
    assert_eq!(
        chain_handle.get_confirmed_at_height(0).unwrap(),
        genesis_hash
    );
    assert_eq!(
        chain_handle.get_confirmed_at_height(1).unwrap(),
        height_1_hash
    );
    assert_eq!(chain_handle.get_genesis_blockhash(), Some(genesis_hash));

    let other_genesis = TestShareBlockBuilder::new().nonce(0xe9695792).build();
    assert_ne!(other_genesis.block_hash(), genesis_hash);
    assert_ne!(other_genesis.block_hash(), height_1_hash);

    let error = chain_handle
        .init_for_mode(other_genesis, PoolMode::Hydrapool)
        .await
        .expect_err("a confirmed share above genesis must be rejected");

    assert!(
        matches!(error, StoreError::GenesisMismatch(_)),
        "expected GenesisMismatch, got {error:?}"
    );
    assert!(
        error.to_string().contains(&genesis_hash.to_string()),
        "error must name the genesis already in the store: {error}"
    );
    assert_eq!(
        chain_handle.get_confirmed_at_height(0).unwrap(),
        genesis_hash
    );
    assert_eq!(
        chain_handle.get_confirmed_at_height(1).unwrap(),
        height_1_hash
    );
    assert_eq!(chain_handle.get_chain_tip().unwrap(), height_1_hash);
    assert_eq!(chain_handle.get_tip_height().unwrap(), Some(1));
    assert_eq!(chain_handle.get_genesis_blockhash(), Some(genesis_hash));
}

#[tokio::test]
async fn test_chain_store_handle_creation() {
    let (chain_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    assert_eq!(chain_handle.network(), bitcoin::Network::Signet);
}

/// Genesis has no parent, so as an ASERT parent its previous time is
/// its own time.
#[tokio::test]
async fn test_get_asert_parent_of_genesis_uses_its_own_time() {
    let (chain_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let genesis = genesis_for_tests();
    chain_handle
        .init_or_setup_genesis(genesis.clone())
        .await
        .unwrap();

    let parent = chain_handle
        .get_asert_parent(&genesis.block_hash())
        .unwrap();

    assert_eq!(
        parent,
        AsertParent {
            height: 0,
            time: genesis.header.time,
            bits: genesis.header.bits,
            previous_time: genesis.header.time,
        }
    );
}

/// A share's ASERT parent carries its own height, time and bits and
/// its parent's time, the interval the Bitcoin Cash rule reads.
#[tokio::test]
async fn test_get_asert_parent_reads_the_share_and_its_parent_time() {
    let (chain_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let genesis = genesis_for_tests();
    chain_handle
        .init_or_setup_genesis(genesis.clone())
        .await
        .unwrap();
    let share = TestShareBlockBuilder::new()
        .prev_share_blockhash(genesis.block_hash().to_string())
        .nonce(0xe9695792)
        .time(genesis.header.time + 7)
        .build();
    chain_handle
        .store_handle()
        .store()
        .store_with_valid_metadata(&share);

    let parent = chain_handle.get_asert_parent(&share.block_hash()).unwrap();

    assert_eq!(
        parent,
        AsertParent {
            height: 1,
            time: genesis.header.time + 7,
            bits: share.header.bits,
            previous_time: genesis.header.time,
        }
    );
}

#[tokio::test]
async fn test_get_mining_base_defaults_to_confirmed_tip() {
    let (chain_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let genesis = genesis_for_tests();
    chain_handle
        .init_or_setup_genesis(genesis.clone())
        .await
        .unwrap();

    // No BlockValid block yet -> mining base is the confirmed (genesis) tip.
    assert_eq!(
        chain_handle.get_mining_base().unwrap().blockhash,
        genesis.block_hash()
    );
}

#[tokio::test]
async fn test_get_mining_base_prefers_higher_work_block_valid() {
    let (chain_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let genesis = genesis_for_tests();
    chain_handle
        .init_or_setup_genesis(genesis.clone())
        .await
        .unwrap();

    // A real block validated on top of genesis out-works the confirmed
    // (genesis) tip, so it becomes the mining base.
    let store = chain_handle.store_handle().store();
    let block = TestShareBlockBuilder::new()
        .prev_share_blockhash(genesis.block_hash().to_string())
        .nonce(0xe9695792)
        .work(2)
        .build();
    store.store_with_valid_metadata(&block);
    let mut batch = Store::get_write_batch();
    store
        .mark_block_valid(&block.block_hash(), &mut batch)
        .unwrap();
    store.commit_batch(batch).unwrap();

    assert_eq!(
        chain_handle.get_mining_base().unwrap().blockhash,
        block.block_hash()
    );
}

/// A validated block that forks off below the confirmed tip is never the
/// mining base, however much work it carries: the base must descend from
/// the confirmed tip. Adopting a heavier branch is `reorg_confirmed`'s job,
/// not the mining base's.
#[tokio::test]
async fn test_get_mining_base_ignores_validated_sibling_of_confirmed_tip() {
    let (chain_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let genesis = genesis_for_tests();
    chain_handle
        .init_or_setup_genesis(genesis.clone())
        .await
        .unwrap();

    let store = chain_handle.store_handle().store();
    let confirmed = TestShareBlockBuilder::new()
        .prev_share_blockhash(genesis.block_hash().to_string())
        .nonce(0xe9695792)
        .work(2)
        .build();
    store.push_to_confirmed_chain(&confirmed).unwrap();

    // A validated sibling of the confirmed tip, with far more work.
    let sibling = TestShareBlockBuilder::new()
        .prev_share_blockhash(genesis.block_hash().to_string())
        .nonce(0xe9695799)
        .work(8)
        .build();
    store.store_with_valid_metadata(&sibling);
    let mut batch = Store::get_write_batch();
    store
        .mark_block_valid(&sibling.block_hash(), &mut batch)
        .unwrap();
    store.commit_batch(batch).unwrap();

    assert_eq!(
        chain_handle.get_mining_base().unwrap().blockhash,
        confirmed.block_hash(),
        "a sibling of the confirmed tip is not a descendant of it"
    );
}

/// Two validated descendants of the confirmed tip with equal cumulative
/// work: the lexicographically smaller hash wins, so every node picks the
/// same base.
#[tokio::test]
async fn test_get_mining_base_tiebreak_smallest_hash_on_equal_work() {
    let (chain_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let genesis = genesis_for_tests();
    chain_handle
        .init_or_setup_genesis(genesis.clone())
        .await
        .unwrap();

    let store = chain_handle.store_handle().store();
    // Both build on the confirmed (genesis) tip with the same work, so
    // they tie on cumulative work.
    let child_a = TestShareBlockBuilder::new()
        .prev_share_blockhash(genesis.block_hash().to_string())
        .nonce(0xe9695792)
        .work(3)
        .build();
    let child_b = TestShareBlockBuilder::new()
        .prev_share_blockhash(genesis.block_hash().to_string())
        .nonce(0xe9695793)
        .work(3)
        .build();
    store.store_with_valid_metadata(&child_a);
    store.store_with_valid_metadata(&child_b);
    let mut batch = Store::get_write_batch();
    store
        .mark_block_valid(&child_a.block_hash(), &mut batch)
        .unwrap();
    store
        .mark_block_valid(&child_b.block_hash(), &mut batch)
        .unwrap();
    store.commit_batch(batch).unwrap();

    let expected = std::cmp::min(child_a.block_hash(), child_b.block_hash());
    let other = std::cmp::max(child_a.block_hash(), child_b.block_hash());
    assert_ne!(expected, other, "fixture must produce two distinct hashes");
    assert_eq!(chain_handle.get_mining_base().unwrap().blockhash, expected);
}

/// Blocks sit above the confirmed tip but none is validated yet -- the
/// state header sync leaves behind. The base is the confirmed tip, and
/// get_mining_base warns because confirmation is not keeping up.
#[tokio::test]
async fn test_get_mining_base_returns_confirmed_tip_when_nothing_above_is_validated() {
    let (chain_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let genesis = genesis_for_tests();
    chain_handle
        .init_or_setup_genesis(genesis.clone())
        .await
        .unwrap();

    let store = chain_handle.store_handle().store();
    // Header-only, as header sync stores it: metadata but no BlockValid.
    let header_only = TestShareBlockBuilder::new()
        .prev_share_blockhash(genesis.block_hash().to_string())
        .nonce(0xe9695792)
        .work(5)
        .build();
    store.create_valid_metadata_only(&header_only);
    let mut batch = Store::get_write_batch();
    store
        .update_block_index(&genesis.block_hash(), &header_only.block_hash(), &mut batch)
        .unwrap();
    store.commit_batch(batch).unwrap();

    assert_eq!(
        chain_handle.get_mining_base().unwrap().blockhash,
        genesis.block_hash()
    );
}

#[tokio::test]
async fn test_get_mining_base_and_uncles_excludes_base() {
    let (chain_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let genesis = genesis_for_tests();
    chain_handle
        .init_or_setup_genesis(genesis.clone())
        .await
        .unwrap();

    // With only genesis, the mining base is genesis and it is never
    // listed as an uncle (its own-ancestry is excluded).
    let (base, uncles) = chain_handle.get_mining_base_and_uncles().unwrap();
    assert_eq!(base, genesis.block_hash());
    assert!(!uncles.contains(&genesis.block_hash()));
    assert!(uncles.is_empty());
}

#[tokio::test]
async fn test_get_mining_base_and_uncles_returns_sibling_uncle() {
    let (chain_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let genesis = genesis_for_tests();
    chain_handle
        .init_or_setup_genesis(genesis.clone())
        .await
        .unwrap();

    let store = chain_handle.store_handle().store();
    // Confirm a block at height 1.
    let confirmed = TestShareBlockBuilder::new()
        .prev_share_blockhash(genesis.block_hash().to_string())
        .nonce(0xe9695792)
        .work(2)
        .build();
    store.push_to_confirmed_chain(&confirmed).unwrap();

    // A sibling of the confirmed block (also a child of genesis) with its
    // body stored is a valid uncle candidate.
    let sibling = TestShareBlockBuilder::new()
        .prev_share_blockhash(genesis.block_hash().to_string())
        .nonce(0xe9695793)
        .work(1)
        .build();
    store.store_with_block_valid_metadata(&sibling);

    // With no BlockValid block, the mining base is the confirmed tip. The
    // sibling is returned as an uncle, and the mining base is never listed
    // among the uncles.
    let (base, uncles) = chain_handle.get_mining_base_and_uncles().unwrap();
    assert_eq!(base, confirmed.block_hash());
    assert!(uncles.contains(&sibling.block_hash()));
    assert!(!uncles.contains(&confirmed.block_hash()));
}

#[tokio::test]
async fn test_get_mining_base_and_uncles_excludes_fork_ancestry() {
    let (chain_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let genesis = genesis_for_tests();
    chain_handle
        .init_or_setup_genesis(genesis.clone())
        .await
        .unwrap();

    let store = chain_handle.store_handle().store();
    // Confirm a block at height 1.
    let confirmed = TestShareBlockBuilder::new()
        .prev_share_blockhash(genesis.block_hash().to_string())
        .nonce(0xe9695792)
        .work(2)
        .build();
    store.push_to_confirmed_chain(&confirmed).unwrap();

    // A BlockValid block above the confirmed tip, off the candidate chain,
    // becomes the mining base.
    let fork = TestShareBlockBuilder::new()
        .prev_share_blockhash(confirmed.block_hash().to_string())
        .nonce(0xe9695793)
        .work(5)
        .build();
    store.store_with_block_valid_metadata(&fork);
    let mut batch = Store::get_write_batch();
    store
        .mark_block_valid(&fork.block_hash(), &mut batch)
        .unwrap();
    store.commit_batch(batch).unwrap();

    // Another sibling off genesis is a genuine uncle, outside the fork's
    // ancestry.
    let sibling = TestShareBlockBuilder::new()
        .prev_share_blockhash(genesis.block_hash().to_string())
        .nonce(0xe9695794)
        .work(1)
        .build();
    store.store_with_block_valid_metadata(&sibling);

    let (base, uncles) = chain_handle.get_mining_base_and_uncles().unwrap();
    // The mining base is the validated block above the confirmed tip; it
    // and its ancestry (down to genesis) are excluded from the uncle set.
    assert_eq!(base, fork.block_hash());
    assert!(!uncles.contains(&fork.block_hash()));
    assert!(!uncles.contains(&genesis.block_hash()));
    // The confirmed tip is never an uncle, but the unrelated sibling is.
    assert!(!uncles.contains(&confirmed.block_hash()));
    assert!(uncles.contains(&sibling.block_hash()));
}

#[tokio::test]
async fn test_chain_store_handle_init_genesis() {
    let (chain_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let genesis = genesis_for_tests();

    chain_handle
        .init_or_setup_genesis(genesis.clone())
        .await
        .unwrap();

    // Verify genesis is stored
    let stored_genesis = chain_handle.get_share(&genesis.block_hash());
    assert!(stored_genesis.is_some());
    assert_eq!(stored_genesis.unwrap().block_hash(), genesis.block_hash());
}

#[tokio::test]
async fn test_chain_store_handle_add_share_block() {
    let (chain_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let genesis = genesis_for_tests();

    chain_handle
        .init_or_setup_genesis(genesis.clone())
        .await
        .unwrap();

    // Add a share
    let share1 = TestShareBlockBuilder::new()
        .prev_share_blockhash(genesis.block_hash().to_string())
        .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
        .work(2)
        .build();

    chain_handle.add_share_block(share1.clone()).await.unwrap();

    // Verify share is stored
    let stored_share = chain_handle.get_share(&share1.block_hash());
    assert!(stored_share.is_some());
}

#[tokio::test]
async fn test_build_locator_genesis_only() {
    let (chain_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let genesis = genesis_for_tests();

    chain_handle
        .init_or_setup_genesis(genesis.clone())
        .await
        .unwrap();

    let locator = chain_handle.build_locator(0).unwrap();
    assert_eq!(locator.len(), 1, "Locator should contain exactly genesis");
    assert_eq!(
        locator[0],
        genesis.block_hash(),
        "Locator should contain the genesis blockhash"
    );
}

#[tokio::test]
async fn test_build_locator_empty_chain() {
    let (chain_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let locator = chain_handle.build_locator(0).unwrap();
    assert!(
        locator.is_empty(),
        "Locator for empty chain should be empty"
    );
}

#[tokio::test]
async fn test_build_locator_short_chain() {
    let (chain_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let genesis = genesis_for_tests();

    chain_handle
        .init_or_setup_genesis(genesis.clone())
        .await
        .unwrap();

    // Build a chain of 5 shares after genesis
    let mut prev_hash = genesis.block_hash();
    let mut shares = Vec::with_capacity(5);
    for _ in 0..5 {
        let share = TestShareBlockBuilder::new()
            .prev_share_blockhash(prev_hash.to_string())
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .work(2)
            .build();
        chain_handle.add_share_block(share.clone()).await.unwrap();
        chain_handle
            .organise_header(share.header.clone())
            .await
            .unwrap();
        chain_handle
            .mark_block_valid(share.block_hash())
            .await
            .unwrap();
        chain_handle.organise_block().await.unwrap();
        prev_hash = share.block_hash();
        shares.push(share);
    }

    let locator = chain_handle.build_locator(0).unwrap();
    // With tip at height 5, step=1 for all entries: heights 5,4,3,2,1,0
    assert_eq!(
        locator.len(),
        6,
        "Short chain locator should include all heights"
    );
    // First entry should be the tip (height 5)
    assert_eq!(locator[0], shares[4].block_hash());
    // Last entry should be genesis (height 0)
    assert_eq!(locator[locator.len() - 1], genesis.block_hash());

    // Validate get_confirmed_at_height returns the correct blockhash for each height
    let confirmed_genesis = chain_handle.get_confirmed_at_height(0).unwrap();
    assert_eq!(
        confirmed_genesis,
        genesis.block_hash(),
        "Confirmed at height 0 should be genesis"
    );
    for (index, share) in shares.iter().enumerate() {
        let height = (index + 1) as u32;
        let confirmed = chain_handle.get_confirmed_at_height(height).unwrap();
        assert_eq!(
            confirmed,
            share.block_hash(),
            "Confirmed at height {height} should match share {index}"
        );
    }

    // Querying beyond the tip should return an error
    assert!(
        chain_handle.get_confirmed_at_height(6).is_err(),
        "Querying beyond tip height should return an error"
    );
}

#[tokio::test]
async fn test_build_locator_long_chain_step_doubling() {
    let (chain_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let genesis = genesis_for_tests();

    chain_handle
        .init_or_setup_genesis(genesis.clone())
        .await
        .unwrap();

    // Build a chain of 20 shares
    let mut prev_hash = genesis.block_hash();
    let mut shares = Vec::with_capacity(20);
    for _ in 0..20 {
        let share = TestShareBlockBuilder::new()
            .prev_share_blockhash(prev_hash.to_string())
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .work(2)
            .build();
        chain_handle.add_share_block(share.clone()).await.unwrap();
        chain_handle
            .organise_header(share.header.clone())
            .await
            .unwrap();
        chain_handle
            .mark_block_valid(share.block_hash())
            .await
            .unwrap();
        chain_handle.organise_block().await.unwrap();
        prev_hash = share.block_hash();
        shares.push(share);
    }

    let locator = chain_handle.build_locator(0).unwrap();
    // The locator should have fewer entries than the chain length
    // due to step doubling after 10 entries
    assert!(
        locator.len() < 21,
        "Long chain locator should be shorter than total chain height + 1"
    );
    // First should be tip
    assert_eq!(locator[0], shares[19].block_hash());
    // Last should be genesis
    assert_eq!(locator[locator.len() - 1], genesis.block_hash());
}

#[tokio::test]
async fn test_chain_store_handle_get_depth() {
    let (chain_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let genesis = genesis_for_tests();

    chain_handle
        .init_or_setup_genesis(genesis.clone())
        .await
        .unwrap();

    // Add shares
    let share1 = TestShareBlockBuilder::new()
        .prev_share_blockhash(genesis.block_hash().to_string())
        .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
        .work(1)
        .build();

    chain_handle
        .add_share_block_and_organise_header(share1.clone())
        .await
        .unwrap();

    let share2 = TestShareBlockBuilder::new()
        .prev_share_blockhash(share1.block_hash().to_string())
        .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
        .work(1)
        .build();

    chain_handle
        .add_share_block_and_organise_header(share2)
        .await
        .unwrap();
}

#[tokio::test]
async fn test_get_confirmed_headers_in_range() {
    let (chain_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let genesis = genesis_for_tests();

    chain_handle
        .init_or_setup_genesis(genesis.clone())
        .await
        .unwrap();

    let mut prev_hash = genesis.block_hash();
    let mut shares = vec![genesis.clone()];
    for _ in 0..4 {
        let share = TestShareBlockBuilder::new()
            .prev_share_blockhash(prev_hash.to_string())
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .work(2)
            .build();
        chain_handle.add_share_block(share.clone()).await.unwrap();
        chain_handle
            .organise_header(share.header.clone())
            .await
            .unwrap();
        chain_handle
            .mark_block_valid(share.block_hash())
            .await
            .unwrap();
        chain_handle.organise_block().await.unwrap();
        prev_hash = share.block_hash();
        shares.push(share);
    }

    // Full range: heights 0..4, returned newest-to-oldest
    let headers = chain_handle.get_confirmed_headers_in_range(0, 4).unwrap();
    assert_eq!(headers.len(), 5);
    assert_eq!(headers[0].blockhash, shares[4].block_hash());
    assert_eq!(headers[4].blockhash, genesis.block_hash());

    // Partial range: heights 2..4, returned newest-to-oldest
    let headers = chain_handle.get_confirmed_headers_in_range(2, 4).unwrap();
    assert_eq!(headers.len(), 3);
    assert_eq!(headers[0].blockhash, shares[4].block_hash());
    assert_eq!(headers[2].blockhash, shares[2].block_hash());

    // Long range: heights 0..10, returned newest-to-oldest
    let headers = chain_handle.get_confirmed_headers_in_range(0, 10).unwrap();
    assert_eq!(headers.len(), 5);
    assert_eq!(headers[0].blockhash, shares[4].block_hash());
    assert_eq!(headers[4].blockhash, shares[0].block_hash());
}

#[tokio::test]
async fn test_get_confirmed_headers_in_range_empty() {
    let (chain_handle, _temp_dir) = setup_test_chain_store_handle(true).await;

    // No genesis, no confirmed shares -- range query returns empty
    let headers = chain_handle.get_confirmed_headers_in_range(0, 10).unwrap();
    assert!(headers.is_empty());
}

#[tokio::test]
async fn test_is_current_returns_false_when_no_chain_tip() {
    let (chain_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    // No genesis initialised, so get_chain_tip_header will fail
    assert!(!chain_handle.is_current());
}

#[tokio::test]
async fn test_is_current_returns_true_when_tip_is_recent() {
    let (chain_handle, _temp_dir) = setup_test_chain_store_handle(true).await;

    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as u32;

    let genesis = TestShareBlockBuilder::new().time(now_secs).build();

    chain_handle.init_or_setup_genesis(genesis).await.unwrap();

    assert!(chain_handle.is_current());
}

#[tokio::test]
async fn test_is_current_returns_false_when_tip_is_stale() {
    let (chain_handle, _temp_dir) = setup_test_chain_store_handle(true).await;

    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as u32;
    // Set the tip timestamp 600 seconds in the past, well beyond the 300s threshold
    let stale_time = now_secs.saturating_sub(600);

    let genesis = TestShareBlockBuilder::new().time(stale_time).build();

    chain_handle.init_or_setup_genesis(genesis).await.unwrap();

    assert!(!chain_handle.is_current());
}

/// The age rule is decided by `is_tip_current`, which `is_current` calls
/// after reading the tip and the clock. Driving it directly pins both
/// sides of the boundary and cannot race the clock -- the previous version
/// read `SystemTime::now()` once to build the tip and again inside
/// `is_current`, so a one-second tick between them flipped the result.
#[test]
fn test_is_tip_current_at_boundary() {
    let now_secs = 1_000_000u64;
    let max_age = super::MAX_TIP_AGE_SECS;

    assert!(
        super::is_tip_current((now_secs - max_age) as u32, now_secs),
        "a tip exactly MAX_TIP_AGE_SECS old is still current"
    );
    assert!(
        !super::is_tip_current((now_secs - max_age - 1) as u32, now_secs),
        "one second past the boundary is stale"
    );
    assert!(
        super::is_tip_current(now_secs as u32, now_secs),
        "a tip stamped now is current"
    );
}

/// A sync has its headers first: they reach the present while the confirmed
/// chain is still old.
#[tokio::test]
async fn headers_can_be_current_before_the_chain_is() {
    let (chain_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let genesis = genesis_for_tests();
    chain_handle
        .init_or_setup_genesis(genesis.clone())
        .await
        .unwrap();
    let old_share = TestShareBlockBuilder::new()
        .prev_share_blockhash(genesis.block_hash().to_string())
        .time(1_700_000_000)
        .work(2)
        .build();
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let recent_share = TestShareBlockBuilder::new()
        .prev_share_blockhash(old_share.block_hash().to_string())
        .time(now_secs as u32)
        .work(2)
        .build();

    assert!(!chain_handle.are_headers_current().unwrap());
    chain_handle
        .organise_header(old_share.header)
        .await
        .unwrap();
    assert!(!chain_handle.are_headers_current().unwrap());
    chain_handle
        .organise_header(recent_share.header)
        .await
        .unwrap();
    assert!(chain_handle.are_headers_current().unwrap());
    assert!(!chain_handle.is_current());
}

/// When an off-chain block (uncle) exists at the same height as a
/// chain block, the locator must contain only the chain block. The
/// locator walks the candidate chain, which has one entry per height,
/// so siblings sitting at that height are never picked up.
#[tokio::test]
async fn test_build_locator_excludes_blocks_not_on_chain() {
    let (chain_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let genesis = genesis_for_tests();

    chain_handle
        .init_or_setup_genesis(genesis.clone())
        .await
        .unwrap();

    // Build confirmed chain: genesis -> share_a (h:1) -> share_b (h:2)
    let share_a = TestShareBlockBuilder::new()
        .prev_share_blockhash(genesis.block_hash().to_string())
        .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
        .work(2)
        .build();
    chain_handle.add_share_block(share_a.clone()).await.unwrap();
    chain_handle
        .organise_header(share_a.header.clone())
        .await
        .unwrap();
    chain_handle
        .mark_block_valid(share_a.block_hash())
        .await
        .unwrap();
    chain_handle.organise_block().await.unwrap();

    let share_b = TestShareBlockBuilder::new()
        .prev_share_blockhash(share_a.block_hash().to_string())
        .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
        .work(2)
        .build();
    chain_handle.add_share_block(share_b.clone()).await.unwrap();
    chain_handle
        .organise_header(share_b.header.clone())
        .await
        .unwrap();
    chain_handle
        .mark_block_valid(share_b.block_hash())
        .await
        .unwrap();
    chain_handle.organise_block().await.unwrap();

    // Store an uncle at height 1 (same height as share_a) via the
    // underlying Store, which puts it in the BlockHeight CF without
    // confirming it.
    let uncle = TestShareBlockBuilder::new()
        .prev_share_blockhash(genesis.block_hash().to_string())
        .nonce(999)
        .build();
    chain_handle
        .store_handle()
        .store()
        .store_with_valid_metadata(&uncle);

    // Verify the uncle is indeed stored at height 1
    let blocks_at_height_1 = chain_handle.store_handle().get_blockhashes_for_height(1);
    assert!(
        blocks_at_height_1.contains(&uncle.block_hash()),
        "Uncle should be stored at height 1"
    );
    assert!(
        blocks_at_height_1.len() > 1,
        "Height 1 should have both confirmed share and uncle"
    );

    let locator = chain_handle.build_locator(0).unwrap();

    // Locator should contain only confirmed blocks
    assert!(
        !locator.contains(&uncle.block_hash()),
        "Locator must not contain the non-confirmed uncle"
    );
    assert_eq!(
        locator[0],
        share_b.block_hash(),
        "First entry should be tip"
    );
    assert_eq!(
        locator[locator.len() - 1],
        genesis.block_hash(),
        "Last entry should be genesis"
    );
    // Heights 2, 1, 0 -- all confirmed
    assert_eq!(locator.len(), 3);
    assert_eq!(locator[1], share_a.block_hash());
}

/// The locator anchors on the candidate tip, not the confirmed tip.
///
/// Confirmed lags candidate whenever bodies lag headers, so anchoring on
/// the confirmed tip made a restarting node re-request every header above
/// it.
#[tokio::test]
async fn test_build_locator_anchors_on_candidate_tip() {
    let (chain_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let genesis = genesis_for_tests();
    chain_handle
        .init_or_setup_genesis(genesis.clone())
        .await
        .unwrap();

    // Confirmed chain reaches height 1.
    let confirmed_share = TestShareBlockBuilder::new()
        .prev_share_blockhash(genesis.block_hash().to_string())
        .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
        .work(2)
        .build();
    chain_handle
        .add_share_block(confirmed_share.clone())
        .await
        .unwrap();
    chain_handle
        .organise_header(confirmed_share.header.clone())
        .await
        .unwrap();
    chain_handle
        .mark_block_valid(confirmed_share.block_hash())
        .await
        .unwrap();
    chain_handle.organise_block().await.unwrap();

    // Height 2 is header-only: on the candidate chain, never confirmed.
    let candidate_share = TestShareBlockBuilder::new()
        .prev_share_blockhash(confirmed_share.block_hash().to_string())
        .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
        .work(2)
        .build();
    chain_handle
        .add_share_block(candidate_share.clone())
        .await
        .unwrap();
    chain_handle
        .organise_header(candidate_share.header.clone())
        .await
        .unwrap();

    let locator = chain_handle.build_locator(0).unwrap();
    assert_eq!(
        locator[0],
        candidate_share.block_hash(),
        "locator must anchor on the candidate tip, not the confirmed tip"
    );
}

/// The candidate walk keeps its genesis anchor.
///
/// Genesis is registered on the confirmed chain only, so resolving each
/// height must fall back to the confirmed index. Without that fallback the
/// locator loses genesis, the peer matches nothing, and it answers with
/// genesis -- a full header refetch.
#[tokio::test]
async fn test_build_locator_keeps_genesis_anchor_above_confirmed() {
    let (chain_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let genesis = genesis_for_tests();
    chain_handle
        .init_or_setup_genesis(genesis.clone())
        .await
        .unwrap();

    let confirmed_share = TestShareBlockBuilder::new()
        .prev_share_blockhash(genesis.block_hash().to_string())
        .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
        .work(2)
        .build();
    chain_handle
        .add_share_block(confirmed_share.clone())
        .await
        .unwrap();
    chain_handle
        .organise_header(confirmed_share.header.clone())
        .await
        .unwrap();
    chain_handle
        .mark_block_valid(confirmed_share.block_hash())
        .await
        .unwrap();
    chain_handle.organise_block().await.unwrap();

    let candidate_share = TestShareBlockBuilder::new()
        .prev_share_blockhash(confirmed_share.block_hash().to_string())
        .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
        .work(2)
        .build();
    chain_handle
        .add_share_block(candidate_share.clone())
        .await
        .unwrap();
    chain_handle
        .organise_header(candidate_share.header.clone())
        .await
        .unwrap();

    let locator = chain_handle.build_locator(0).unwrap();
    assert_eq!(
        locator[locator.len() - 1],
        genesis.block_hash(),
        "locator must still end at genesis"
    );
    assert!(
        locator.contains(&confirmed_share.block_hash()),
        "locator must still cover the confirmed chain below the candidate tip"
    );
}

/// find_fork_point_height walks from a fork block back to the
/// confirmed chain and returns the confirmed ancestor's height.
///
/// Chain: genesis(h:0) -> A(h:1) -> B(h:2) -> C(h:3)  [confirmed]
/// Fork:                  A(h:1) -> D(h:2) -> E(h:3)   [header only]
///
/// find_fork_point_height(E) should return height 1 (A is the
/// confirmed ancestor where the fork meets the confirmed chain).
#[tokio::test]
async fn test_find_fork_point_height_returns_confirmed_ancestor_height() {
    let (chain_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let genesis = genesis_for_tests();

    chain_handle
        .init_or_setup_genesis(genesis.clone())
        .await
        .unwrap();

    // Build confirmed chain: genesis -> A -> B -> C
    let mut prev_hash = genesis.block_hash();
    let mut confirmed_shares = Vec::with_capacity(3);
    for index in 0..3 {
        let share = TestShareBlockBuilder::new()
            .prev_share_blockhash(prev_hash.to_string())
            .miner_pubkey("020202020202020202020202020202020202020202020202020202020202020202")
            .nonce(index)
            .work(2)
            .build();
        chain_handle.add_share_block(share.clone()).await.unwrap();
        chain_handle
            .organise_header(share.header.clone())
            .await
            .unwrap();
        chain_handle
            .mark_block_valid(share.block_hash())
            .await
            .unwrap();
        chain_handle.organise_block().await.unwrap();
        prev_hash = share.block_hash();
        confirmed_shares.push(share);
    }

    // Build fork: A(h:1) -> D(h:2) -> E(h:3), header only
    let share_a_hash = confirmed_shares[0].block_hash();
    let fork_d = TestShareBlockBuilder::new()
        .prev_share_blockhash(share_a_hash.to_string())
        .nonce(100)
        .work(1)
        .build();
    chain_handle
        .store_handle()
        .store()
        .store_with_valid_metadata(&fork_d);

    let fork_e = TestShareBlockBuilder::new()
        .prev_share_blockhash(fork_d.block_hash().to_string())
        .nonce(101)
        .work(1)
        .build();
    chain_handle
        .store_handle()
        .store()
        .store_with_valid_metadata(&fork_e);

    // Fork point for E should be A's height (1)
    let fork_height = chain_handle
        .find_fork_point_height(&fork_e.block_hash())
        .unwrap();
    assert_eq!(fork_height, Some(1));

    // Fork point for D should also be A's height (1)
    let fork_height_d = chain_handle
        .find_fork_point_height(&fork_d.block_hash())
        .unwrap();
    assert_eq!(fork_height_d, Some(1));

    // Fork point for a confirmed block (C) should be its own height (3)
    let confirmed_height = chain_handle
        .find_fork_point_height(&confirmed_shares[2].block_hash())
        .unwrap();
    assert_eq!(confirmed_height, Some(3));
}

/// find_fork_point_height returns None when the blockhash is
/// not in the store (ancestry cannot be walked).
#[tokio::test]
async fn test_find_fork_point_height_returns_none_for_unknown_block() {
    let (chain_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let genesis = genesis_for_tests();

    chain_handle
        .init_or_setup_genesis(genesis.clone())
        .await
        .unwrap();

    let unknown_hash = BlockHash::all_zeros();
    let result = chain_handle.find_fork_point_height(&unknown_hash).unwrap();
    assert_eq!(result, None);
}

/// A node that is not current never prunes, even with bodies far below
/// the target: its confirmed tip may lag the candidate tip.
#[tokio::test]
async fn test_prune_block_bodies_if_due_skips_when_not_current() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let blocks = build_confirmed_test_chain(&chain_store_handle, 4).await;
    let mut next_prune_start = None;

    chain_store_handle
        .prune_block_bodies_if_due(&mut next_prune_start)
        .await
        .unwrap();

    assert!(!chain_store_handle.is_current());
    assert_eq!(next_prune_start, None);
    assert!(
        chain_store_handle
            .store_handle()
            .store()
            .share_block_exists(&blocks[1].block_hash())
    );
}

/// A current node moves the script history compaction threshold to its
/// confirmed tip on every run, even when no bodies are due.
#[tokio::test]
async fn test_prune_block_bodies_if_due_updates_gc_threshold_when_current() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as u32;
    let genesis = TestShareBlockBuilder::new().time(now_secs).build();
    chain_store_handle
        .init_or_setup_genesis(genesis)
        .await
        .unwrap();
    assert!(chain_store_handle.is_current());
    let store = chain_store_handle.store_handle().store();
    store.set_script_history_gc_threshold(7);
    let mut next_prune_start = None;

    chain_store_handle
        .prune_block_bodies_if_due(&mut next_prune_start)
        .await
        .unwrap();

    assert_eq!(store.script_history_gc_threshold(), 0);
}

/// A node that is not current never raises the threshold, so a syncing
/// node never drops script history.
#[tokio::test]
async fn test_prune_block_bodies_if_due_keeps_gc_threshold_when_not_current() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    build_confirmed_test_chain(&chain_store_handle, 4).await;
    assert!(!chain_store_handle.is_current());
    let store = chain_store_handle.store_handle().store();
    store.set_script_history_gc_threshold(7);
    let mut next_prune_start = None;

    chain_store_handle
        .prune_block_bodies_if_due(&mut next_prune_start)
        .await
        .unwrap();

    assert_eq!(store.script_history_gc_threshold(), 7);
}

#[tokio::test]
async fn test_get_confirmed_block_for_txid_returns_block_and_height() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let blocks = build_confirmed_test_chain(&chain_store_handle, 3).await;
    let coinbase_txid = blocks[2].transactions[0].0.compute_txid();

    let confirmed = chain_store_handle
        .get_confirmed_block_for_txid(&coinbase_txid)
        .unwrap();

    assert_eq!(confirmed, Some((blocks[2].block_hash(), 2)));
}

/// The block is stored and on the candidate chain, so it has metadata,
/// but is never confirmed, as an uncle or fork block would be. Its
/// transactions have no confirmed block.
#[tokio::test]
async fn test_get_confirmed_block_for_txid_ignores_unconfirmed_block() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let blocks = build_confirmed_test_chain(&chain_store_handle, 2).await;
    let unconfirmed = TestShareBlockBuilder::new()
        .prev_share_blockhash(blocks[2].block_hash().to_string())
        .add_transaction(test_funding_transaction(funding_outpoint(&blocks[2]), 99))
        .build();
    chain_store_handle
        .add_share_block_and_organise_header(unconfirmed.clone())
        .await
        .unwrap();
    assert!(
        chain_store_handle
            .store_handle()
            .store()
            .share_block_exists(&unconfirmed.block_hash())
    );

    let confirmed = chain_store_handle
        .get_confirmed_block_for_txid(&unconfirmed.transactions[0].0.compute_txid())
        .unwrap();

    assert_eq!(confirmed, None);
}

#[tokio::test]
async fn test_get_confirmed_block_for_txid_unknown_txid_is_none() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    build_confirmed_test_chain(&chain_store_handle, 2).await;

    let confirmed = chain_store_handle
        .get_confirmed_block_for_txid(&bitcoin::Txid::from_byte_array([9; 32]))
        .unwrap();

    assert_eq!(confirmed, None);
}

#[tokio::test]
async fn test_get_script_history_returns_whole_history_from_genesis() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let blocks = build_confirmed_test_chain(&chain_store_handle, 2).await;
    let payout = script_hash(&blocks[1].transactions[0].0.output[0].script_pubkey);

    let history = chain_store_handle
        .get_script_history(&payout, 0, 10)
        .unwrap();

    assert_eq!(
        history,
        ScriptHistoryPage {
            entries: vec![
                ScriptHistoryEntry {
                    height: 0,
                    txid: blocks[0].transactions[0].0.compute_txid(),
                },
                ScriptHistoryEntry {
                    height: 1,
                    txid: blocks[1].transactions[0].0.compute_txid(),
                },
                ScriptHistoryEntry {
                    height: 1,
                    txid: blocks[1].transactions[1].0.compute_txid(),
                },
                ScriptHistoryEntry {
                    height: 2,
                    txid: blocks[2].transactions[0].0.compute_txid(),
                },
            ],
            has_more: false,
        }
    );
}

/// Both the start height and the page size reach the store: a page of one
/// row starting at height 1 holds that height's two rows (block 1's
/// coinbase and its funding spend of the genesis payout), since a page
/// only ends at a height boundary, and reports the row after them.
#[tokio::test]
async fn test_get_script_history_passes_start_height_and_max_rows() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let blocks = build_confirmed_test_chain(&chain_store_handle, 2).await;
    let payout = script_hash(&blocks[1].transactions[0].0.output[0].script_pubkey);

    let history = chain_store_handle
        .get_script_history(&payout, 1, 1)
        .unwrap();

    assert_eq!(
        history,
        ScriptHistoryPage {
            entries: vec![
                ScriptHistoryEntry {
                    height: 1,
                    txid: blocks[1].transactions[0].0.compute_txid(),
                },
                ScriptHistoryEntry {
                    height: 1,
                    txid: blocks[1].transactions[1].0.compute_txid(),
                },
            ],
            has_more: true,
        }
    );
}

#[tokio::test]
async fn test_get_script_history_unknown_scripthash_is_empty() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    build_confirmed_test_chain(&chain_store_handle, 2).await;

    let history = chain_store_handle
        .get_script_history(&[9; 32], 0, 10)
        .unwrap();

    assert_eq!(
        history,
        ScriptHistoryPage {
            entries: Vec::new(),
            has_more: false,
        }
    );
}

/// A parent four below the mining base (the confirmed tip at 5, nothing
/// validated above it) can no longer be an uncle's parent.
#[tokio::test]
async fn test_parent_beyond_uncle_depth_of_mining_base() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let blocks = build_confirmed_test_chain(&chain_store_handle, 5).await;

    assert!(
        chain_store_handle
            .is_beyond_uncle_depth_of_mining_base(&blocks[1].block_hash())
            .unwrap()
    );
}

/// A parent three below the mining base is still within uncle depth.
#[tokio::test]
async fn test_parent_at_uncle_depth_of_mining_base() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let blocks = build_confirmed_test_chain(&chain_store_handle, 5).await;

    assert!(
        !chain_store_handle
            .is_beyond_uncle_depth_of_mining_base(&blocks[2].block_hash())
            .unwrap()
    );
}

/// The mining base itself is the parent of every fresh share.
#[tokio::test]
async fn test_mining_base_is_not_beyond_uncle_depth() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let blocks = build_confirmed_test_chain(&chain_store_handle, 5).await;

    assert!(
        !chain_store_handle
            .is_beyond_uncle_depth_of_mining_base(&blocks[5].block_hash())
            .unwrap()
    );
}

/// An unknown parent is a read error, not a verdict.
#[tokio::test]
async fn test_unknown_parent_uncle_depth_is_an_error() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    build_confirmed_test_chain(&chain_store_handle, 5).await;

    assert!(
        chain_store_handle
            .is_beyond_uncle_depth_of_mining_base(&BlockHash::all_zeros())
            .is_err()
    );
}

/// A share stamped now is recent.
#[tokio::test]
async fn test_share_stamped_now_is_recent() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let blocks = build_confirmed_test_chain(&chain_store_handle, 1).await;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as u32;
    let share = TestShareBlockBuilder::new()
        .prev_share_blockhash(blocks[1].block_hash().to_string())
        .time(now)
        .build();
    chain_store_handle
        .add_share_block(share.clone())
        .await
        .unwrap();
    chain_store_handle
        .organise_header(share.header.clone())
        .await
        .unwrap();
    chain_store_handle
        .mark_block_valid(share.block_hash())
        .await
        .unwrap();
    chain_store_handle.organise_block().await.unwrap();

    assert!(chain_store_handle.is_share_recent(&share.block_hash()));
}

/// A share stamped in 2023, as `build_confirmed_test_chain` stamps them,
/// is not recent.
#[tokio::test]
async fn test_old_share_is_not_recent() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let blocks = build_confirmed_test_chain(&chain_store_handle, 2).await;

    assert!(!chain_store_handle.is_share_recent(&blocks[2].block_hash()));
}

/// A share whose header is not stored is not recent.
#[tokio::test]
async fn test_unknown_share_is_not_recent() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    build_confirmed_test_chain(&chain_store_handle, 1).await;

    assert!(!chain_store_handle.is_share_recent(&BlockHash::all_zeros()));
}

/// A block stored above the confirmed tip but not yet validated leaves the
/// mining base on the confirmed tip, and is counted as unvalidated, which
/// job building warns about.
#[tokio::test]
async fn test_mining_base_counts_unvalidated_blocks_above_confirmed_tip() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let blocks = build_confirmed_test_chain(&chain_store_handle, 2).await;
    //* Stored with its body, still HeaderValid: validation has not run.
    let unvalidated = TestShareBlockBuilder::new()
        .prev_share_blockhash(blocks[2].block_hash().to_string())
        .nonce(0x0000c0de)
        .build();
    chain_store_handle
        .add_share_block_and_organise_header(unvalidated)
        .await
        .unwrap();

    let mining_base = chain_store_handle.get_mining_base().unwrap();
    assert_eq!(mining_base.blockhash, blocks[2].block_hash());
    assert_eq!(mining_base.unvalidated_above, 1);
}

/// The chain difficulty for a template parent is the ASERT requirement
/// from that parent's header, not the minimum-difficulty allowance a
/// template's own nBits can carry.
#[tokio::test]
async fn test_chain_difficulty_for_prev_reads_the_asert_requirement() {
    let (chain_store_handle, _temp_dir) =
        setup_test_bitcoin_cash_chain_store_handle(BitcoinCashNetwork::Chipnet).await;
    let prev = KnownBchHeader {
        height: 20_000,
        header: Header {
            version: bitcoin::block::Version::TWO,
            prev_blockhash: BlockHash::all_zeros(),
            merkle_root: bitcoin::TxMerkleNode::all_zeros(),
            time: 1_605_451_779 + 1_893_600,
            bits: CompactTarget::from_consensus(0x1d00ffff),
            nonce: 0,
        },
        ticks: 12_000_000,
        next_interval: 600,
    };
    let prev_hash = prev.block_hash();
    chain_store_handle
        .add_bch_headers(vec![prev])
        .await
        .unwrap();

    let required = BchAsert::CHIPNET
        .next_bits(prev.tick_info(), prev.header.time)
        .expect("ASERT governs chipnet above its anchor");
    let expected = Target::from_compact(required).difficulty_float();

    assert_eq!(
        chain_store_handle.chain_difficulty_for_prev(&prev_hash),
        Some(expected)
    );
    assert!(
        expected > 1.0,
        "the fixture must sit above difficulty 1, got {expected}"
    );
}

/// An unknown parent header leaves the chain difficulty unresolved.
#[tokio::test]
async fn test_chain_difficulty_for_prev_with_unknown_prev_returns_none() {
    let (chain_store_handle, _temp_dir) =
        setup_test_bitcoin_cash_chain_store_handle(BitcoinCashNetwork::Chipnet).await;

    assert_eq!(
        chain_store_handle.chain_difficulty_for_prev(&BlockHash::all_zeros()),
        None
    );
}

/// A Bitcoin node has no Bitcoin Cash rules, so no parent header gives a
/// chain difficulty.
#[tokio::test]
async fn test_chain_difficulty_for_prev_on_a_bitcoin_node_returns_none() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let prev = KnownBchHeader {
        height: 100,
        header: Header {
            version: bitcoin::block::Version::TWO,
            prev_blockhash: BlockHash::all_zeros(),
            merkle_root: bitcoin::TxMerkleNode::all_zeros(),
            time: 1_605_451_779 + 1_893_600,
            bits: CompactTarget::from_consensus(0x1d00ffff),
            nonce: 0,
        },
        ticks: 12_000_000,
        next_interval: 600,
    };
    let prev_hash = prev.block_hash();
    chain_store_handle
        .add_bch_headers(vec![prev])
        .await
        .unwrap();

    assert_eq!(
        chain_store_handle.chain_difficulty_for_prev(&prev_hash),
        None
    );
}

/// Scalenet does not check nBits, so a known parent header still leaves
/// the chain difficulty unresolved.
#[tokio::test]
async fn test_chain_difficulty_for_prev_on_scalenet_returns_none() {
    let (chain_store_handle, _temp_dir) =
        setup_test_bitcoin_cash_chain_store_handle(BitcoinCashNetwork::Scalenet).await;
    let prev = KnownBchHeader {
        height: 100,
        header: Header {
            version: bitcoin::block::Version::TWO,
            prev_blockhash: BlockHash::all_zeros(),
            merkle_root: bitcoin::TxMerkleNode::all_zeros(),
            time: 1_605_451_779 + 1_893_600,
            bits: CompactTarget::from_consensus(0x1d00ffff),
            nonce: 0,
        },
        ticks: 12_000_000,
        next_interval: 600,
    };
    let prev_hash = prev.block_hash();
    chain_store_handle
        .add_bch_headers(vec![prev])
        .await
        .unwrap();

    assert_eq!(
        chain_store_handle.chain_difficulty_for_prev(&prev_hash),
        None
    );
}

/// On mainnet above the ASERT anchor, the chain difficulty for a known
/// parent matches the child's required nBits.
#[tokio::test]
async fn test_chain_difficulty_for_prev_on_mainnet_matches_required_bits() {
    let (chain_store_handle, _temp_dir) =
        setup_test_bitcoin_cash_chain_store_handle(BitcoinCashNetwork::Mainnet).await;
    let (parent_height, parent_hex, child_hex) = MAINNET_PAIRS[2];
    let parent = KnownBchHeader {
        height: parent_height,
        header: header(parent_hex),
        ticks: i64::from(parent_height) * 600,
        next_interval: 600,
    };
    let child = header(child_hex);
    let parent_hash = parent.block_hash();
    chain_store_handle
        .add_bch_headers(vec![parent])
        .await
        .unwrap();

    assert_eq!(
        chain_store_handle.chain_difficulty_for_prev(&parent_hash),
        Some(Target::from_compact(child.bits).difficulty_float())
    );
}

/// Below the mainnet ASERT anchor, no chain difficulty is defined, so the
/// caller falls back to the template's bits.
#[tokio::test]
async fn test_chain_difficulty_for_prev_below_mainnet_anchor_returns_none() {
    let (chain_store_handle, _temp_dir) =
        setup_test_bitcoin_cash_chain_store_handle(BitcoinCashNetwork::Mainnet).await;
    let parent = KnownBchHeader {
        height: 100,
        header: Header {
            version: bitcoin::block::Version::TWO,
            prev_blockhash: BlockHash::all_zeros(),
            merkle_root: bitcoin::TxMerkleNode::all_zeros(),
            time: 1_231_006_505,
            bits: CompactTarget::from_consensus(0x1d00_ffff),
            nonce: 0,
        },
        ticks: 60_000,
        next_interval: 600,
    };
    let parent_hash = parent.block_hash();
    chain_store_handle
        .add_bch_headers(vec![parent])
        .await
        .unwrap();

    assert_eq!(
        chain_store_handle.chain_difficulty_for_prev(&parent_hash),
        None
    );
}

/// On chipnet after the switch to one-minute blocks, the chain difficulty
/// follows ASERT with the 60-tick next interval rather than dropping to 1.
#[tokio::test]
async fn test_chain_difficulty_for_prev_on_chipnet_one_minute_blocks() {
    let (chain_store_handle, _temp_dir) =
        setup_test_bitcoin_cash_chain_store_handle(BitcoinCashNetwork::Chipnet).await;
    let parent_height = 340_000;
    let parent_ticks = 332_450 * 600 + (i64::from(parent_height) - 332_450) * 60;
    let tick_delta = parent_ticks - i64::from(BchAsert::CHIPNET.anchor_height) * 600;
    let parent_time = u32::try_from(BchAsert::CHIPNET.anchor_parent_time + tick_delta - 36_000)
        .expect("chipnet parent time fits u32");
    let parent = KnownBchHeader {
        height: parent_height,
        header: Header {
            version: bitcoin::block::Version::TWO,
            prev_blockhash: BlockHash::all_zeros(),
            merkle_root: bitcoin::TxMerkleNode::all_zeros(),
            time: parent_time,
            bits: CompactTarget::from_consensus(0x1d00_ffff),
            nonce: 0,
        },
        ticks: parent_ticks,
        next_interval: 60,
    };
    let parent_hash = parent.block_hash();
    chain_store_handle
        .add_bch_headers(vec![parent])
        .await
        .unwrap();

    let required = BchAsert::CHIPNET
        .next_bits(parent.tick_info(), parent.header.time)
        .expect("ASERT governs chipnet above its anchor");
    let expected = Target::from_compact(required).difficulty_float();

    assert_eq!(
        chain_store_handle.chain_difficulty_for_prev(&parent_hash),
        Some(expected)
    );
    assert!(
        expected > 1.0,
        "one-minute chipnet fixture must sit above difficulty 1, got {expected}"
    );
}

/// On regtest, the chain difficulty comes from the parent's nBits.
#[tokio::test]
async fn test_chain_difficulty_for_prev_on_regtest_uses_parent_bits() {
    let (chain_store_handle, _temp_dir) =
        setup_test_bitcoin_cash_chain_store_handle(BitcoinCashNetwork::Regtest).await;
    let parent = KnownBchHeader {
        height: 100,
        header: Header {
            version: bitcoin::block::Version::TWO,
            prev_blockhash: BlockHash::all_zeros(),
            merkle_root: bitcoin::TxMerkleNode::all_zeros(),
            time: 1_700_000_000,
            bits: CompactTarget::from_consensus(0x207f_ffff),
            nonce: 0,
        },
        ticks: 60_000,
        next_interval: 600,
    };
    let parent_hash = parent.block_hash();
    chain_store_handle
        .add_bch_headers(vec![parent])
        .await
        .unwrap();

    assert_eq!(
        chain_store_handle.chain_difficulty_for_prev(&parent_hash),
        Some(Target::from_compact(parent.header.bits).difficulty_float())
    );
}

/// The chain difficulty in force at a found block's height comes from its
/// bitcoin prev's required nBits, not from the found block's own. Here the
/// find is a minimum-difficulty block (own nBits at the proof-of-work
/// limit) while ASERT asks more of a block at that height, so the effort
/// denominator is the chain's requirement rather than 1.
#[tokio::test]
async fn test_effort_inputs_reads_the_chain_difficulty_from_the_bitcoin_prev() {
    let (chain_store_handle, _temp_dir) =
        setup_test_bitcoin_cash_chain_store_handle(BitcoinCashNetwork::Chipnet).await;
    let prev = KnownBchHeader {
        height: 20_000,
        header: Header {
            version: bitcoin::block::Version::TWO,
            prev_blockhash: BlockHash::all_zeros(),
            merkle_root: bitcoin::TxMerkleNode::all_zeros(),
            // On schedule after the chipnet anchor: a hundred days in,
            // a thousand ten-minute blocks (tick delta 1,893,600).
            time: 1_605_451_779 + 1_893_600,
            bits: CompactTarget::from_consensus(0x1d00ffff),
            nonce: 0,
        },
        ticks: 12_000_000,
        next_interval: 600,
    };
    chain_store_handle
        .add_bch_headers(vec![prev])
        .await
        .unwrap();
    let mut share = TestShareBlockBuilder::new().build().header;
    share.bitcoin_header.prev_blockhash = prev.block_hash();
    share.bitcoin_header.bits = CompactTarget::from_consensus(0x1d00ffff);
    let share_hash = store_test_header_chain(&chain_store_handle, &share, 1, |_, _| {})[0];
    let block = FoundBlock {
        bitcoin_height: 20_001,
        bitcoin_blockhash: BlockHash::from_byte_array([1; 32]),
        share_blockhash: share_hash,
        bitcoin_time: prev.header.time,
        miner_bitcoin_address: "miner".to_string(),
        effort: Some(EffortSnapshot {
            work: 4_200.0,
            network_difficulty: Some(1.0),
        }),
    };

    let inputs = chain_store_handle.effort_inputs(&block);

    let required = BchAsert::CHIPNET
        .next_bits(prev.tick_info(), prev.header.time)
        .expect("ASERT governs chipnet above its anchor");
    let chain_difficulty = Target::from_compact(required).difficulty_float();
    assert_eq!(inputs.work, Some(4_200.0));
    assert_eq!(inputs.chain_difficulty, Some(chain_difficulty));
    assert!(
        chain_difficulty > 1.0,
        "the fixture must sit above difficulty 1 to tell the denominator apart from the block's own nBits, got {chain_difficulty}"
    );
}

/// A found block whose bitcoin prev this node never learned has no chain
/// difficulty: the work still reads, and only the denominator is missing
/// rather than guessed.
#[tokio::test]
async fn test_effort_inputs_without_a_known_bitcoin_prev_has_no_chain_difficulty() {
    let (chain_store_handle, _temp_dir) =
        setup_test_bitcoin_cash_chain_store_handle(BitcoinCashNetwork::Chipnet).await;
    let share = TestShareBlockBuilder::new().build().header;
    let share_hash = store_test_header_chain(&chain_store_handle, &share, 1, |_, _| {})[0];
    let block = FoundBlock {
        bitcoin_height: 20_001,
        bitcoin_blockhash: BlockHash::from_byte_array([2; 32]),
        share_blockhash: share_hash,
        bitcoin_time: share.bitcoin_header.time,
        miner_bitcoin_address: "miner".to_string(),
        effort: Some(EffortSnapshot {
            work: 4_200.0,
            network_difficulty: Some(1.0),
        }),
    };

    let inputs = chain_store_handle.effort_inputs(&block);

    assert_eq!(inputs.work, Some(4_200.0));
    assert_eq!(inputs.chain_difficulty, None);
}

/// A block accepted before snapshots were kept has no work to report, but
/// the denominator still reads: it comes from headers, not the snapshot.
#[tokio::test]
async fn test_effort_inputs_reads_the_chain_difficulty_for_a_block_without_a_snapshot() {
    let (chain_store_handle, _temp_dir) =
        setup_test_bitcoin_cash_chain_store_handle(BitcoinCashNetwork::Chipnet).await;
    let prev = KnownBchHeader {
        height: 20_000,
        header: Header {
            version: bitcoin::block::Version::TWO,
            prev_blockhash: BlockHash::all_zeros(),
            merkle_root: bitcoin::TxMerkleNode::all_zeros(),
            time: 1_605_451_779 + 1_893_600,
            bits: CompactTarget::from_consensus(0x1d00ffff),
            nonce: 0,
        },
        ticks: 12_000_000,
        next_interval: 600,
    };
    chain_store_handle
        .add_bch_headers(vec![prev])
        .await
        .unwrap();
    let mut share = TestShareBlockBuilder::new().build().header;
    share.bitcoin_header.prev_blockhash = prev.block_hash();
    let share_hash = store_test_header_chain(&chain_store_handle, &share, 1, |_, _| {})[0];
    let block = FoundBlock {
        bitcoin_height: 20_001,
        bitcoin_blockhash: BlockHash::from_byte_array([3; 32]),
        share_blockhash: share_hash,
        bitcoin_time: prev.header.time,
        miner_bitcoin_address: "miner".to_string(),
        effort: None,
    };

    let inputs = chain_store_handle.effort_inputs(&block);

    assert_eq!(inputs.work, None);
    assert_eq!(
        inputs.chain_difficulty,
        Some(
            Target::from_compact(
                BchAsert::CHIPNET
                    .next_bits(prev.tick_info(), prev.header.time)
                    .unwrap()
            )
            .difficulty_float()
        )
    );
}

/// A found block this node holds no header for at all -- its share
/// header is gone (pruned away, or never written for a below-pool-
/// difficulty share) and its own bitcoin header was never learned --
/// names no bitcoin prev, so it has no denominator, but its work still
/// reads.
#[tokio::test]
async fn test_effort_inputs_without_a_share_header_has_no_chain_difficulty() {
    let (chain_store_handle, _temp_dir) =
        setup_test_bitcoin_cash_chain_store_handle(BitcoinCashNetwork::Chipnet).await;
    let block = FoundBlock {
        bitcoin_height: 20_001,
        bitcoin_blockhash: BlockHash::from_byte_array([4; 32]),
        share_blockhash: BlockHash::from_byte_array([7; 32]),
        bitcoin_time: 1_607_345_379,
        miner_bitcoin_address: "miner".to_string(),
        effort: Some(EffortSnapshot {
            work: 4_200.0,
            network_difficulty: Some(741680.6586),
        }),
    };

    let inputs = chain_store_handle.effort_inputs(&block);

    assert_eq!(inputs.work, Some(4_200.0));
    assert_eq!(inputs.chain_difficulty, None);
}

/// A find whose share never entered the share chain (a below-pool-
/// difficulty share) has no share header to name the bitcoin prev, but
/// its own header is in the header feeder's store like any near-tip
/// header, and its prev names the same chain difficulty. The stored
/// snapshot of 1.0 (the min-difficulty block's own nBits) is ignored.
#[tokio::test]
async fn test_effort_inputs_falls_back_to_the_blocks_own_header_without_a_share_header() {
    let (chain_store_handle, _temp_dir) =
        setup_test_bitcoin_cash_chain_store_handle(BitcoinCashNetwork::Chipnet).await;
    let prev = KnownBchHeader {
        height: 20_000,
        header: Header {
            version: bitcoin::block::Version::TWO,
            prev_blockhash: BlockHash::all_zeros(),
            merkle_root: bitcoin::TxMerkleNode::all_zeros(),
            // On schedule after the chipnet anchor: a hundred days in,
            // a thousand ten-minute blocks (tick delta 1,893,600).
            time: 1_605_451_779 + 1_893_600,
            bits: CompactTarget::from_consensus(0x1d00ffff),
            nonce: 0,
        },
        ticks: 12_000_000,
        next_interval: 600,
    };
    let own = KnownBchHeader {
        height: 20_001,
        header: Header {
            version: bitcoin::block::Version::TWO,
            prev_blockhash: prev.block_hash(),
            merkle_root: bitcoin::TxMerkleNode::all_zeros(),
            time: prev.header.time + 600,
            bits: CompactTarget::from_consensus(0x1d00ffff),
            nonce: 1,
        },
        ticks: prev.ticks + prev.next_interval,
        next_interval: 600,
    };
    chain_store_handle
        .add_bch_headers(vec![prev, own])
        .await
        .unwrap();
    let block = FoundBlock {
        bitcoin_height: 20_001,
        bitcoin_blockhash: own.block_hash(),
        share_blockhash: BlockHash::from_byte_array([7; 32]),
        bitcoin_time: own.header.time,
        miner_bitcoin_address: "miner".to_string(),
        effort: Some(EffortSnapshot {
            work: 4_200.0,
            network_difficulty: Some(1.0),
        }),
    };

    let inputs = chain_store_handle.effort_inputs(&block);

    let required = BchAsert::CHIPNET
        .next_bits(prev.tick_info(), prev.header.time)
        .expect("ASERT governs chipnet above its anchor");
    let chain_difficulty = Target::from_compact(required).difficulty_float();
    assert_eq!(inputs.work, Some(4_200.0));
    assert_eq!(inputs.chain_difficulty, Some(chain_difficulty));
    assert!(
        chain_difficulty > 1.0,
        "the fixture must sit above difficulty 1 to tell the fallback apart from the stored snapshot, got {chain_difficulty}"
    );
}

/// A Bitcoin node has no Bitcoin Cash rules, so nothing can say what a
/// block at that height was required to cost, however its headers read.
#[tokio::test]
async fn test_effort_inputs_on_a_bitcoin_node_has_no_chain_difficulty() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let share = TestShareBlockBuilder::new().build().header;
    let share_hash = store_test_header_chain(&chain_store_handle, &share, 1, |_, _| {})[0];
    let block = FoundBlock {
        bitcoin_height: 100,
        bitcoin_blockhash: BlockHash::from_byte_array([5; 32]),
        share_blockhash: share_hash,
        bitcoin_time: share.bitcoin_header.time,
        miner_bitcoin_address: "miner".to_string(),
        effort: Some(EffortSnapshot {
            work: 900_000.0,
            network_difficulty: Some(600_000.0),
        }),
    };

    let inputs = chain_store_handle.effort_inputs(&block);

    assert_eq!(inputs.work, Some(900_000.0));
    assert_eq!(inputs.chain_difficulty, None);
}

/// The coinbase-only read gives the same tag the whole share does.
#[tokio::test]
async fn test_get_share_coinbase_tag_matches_the_tag_of_the_whole_share() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let blocks = build_confirmed_test_chain(&chain_store_handle, 2).await;
    let hash = blocks[2].block_hash();
    let whole_share_tag = chain_store_handle.get_share(&hash).unwrap().coinbase_tag();

    let tag = chain_store_handle.get_share_coinbase_tag(&hash).unwrap();

    assert_eq!(tag.as_deref(), Some("P2Poolv2"));
    assert_eq!(tag, whole_share_tag);
}

/// A share the store does not hold has no tag, and that is not an error.
#[tokio::test]
async fn test_get_share_coinbase_tag_is_none_for_an_unknown_share() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;

    assert_eq!(
        chain_store_handle
            .get_share_coinbase_tag(&BlockHash::all_zeros())
            .unwrap(),
        None
    );
}

/// Pruning a body deletes its coinbase, so the tag goes with it, while the
/// share just above the pruned range keeps its tag.
#[tokio::test]
async fn test_get_share_coinbase_tag_is_none_once_the_body_is_pruned() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let blocks = build_confirmed_test_chain(&chain_store_handle, 4).await;
    let pruned = blocks[1].block_hash();
    let kept = blocks[3].block_hash();
    assert!(
        chain_store_handle
            .get_share_coinbase_tag(&pruned)
            .unwrap()
            .is_some()
    );

    chain_store_handle.prune_block_bodies(1, 3).await.unwrap();

    assert_eq!(
        chain_store_handle.get_share_coinbase_tag(&pruned).unwrap(),
        None
    );
    assert!(chain_store_handle.get_share(&pruned).is_none());
    assert_eq!(
        chain_store_handle
            .get_share_coinbase_tag(&kept)
            .unwrap()
            .as_deref(),
        Some("P2Poolv2")
    );
}
