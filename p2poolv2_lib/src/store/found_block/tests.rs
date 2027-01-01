use super::*;
use crate::config::BitcoinCashNetwork;
use crate::test_utils::{
    TestShareBlockBuilder, build_confirmed_test_chain, confirm_test_block,
    setup_test_bitcoin_cash_chain_store_handle, setup_test_chain_store_handle,
};
use bitcoin::Target;
use bitcoin::blockdata::constants::genesis_block;
use bitcoin::hashes::Hash;
use tempfile::tempdir;

#[test]
fn test_confirmed_share_meeting_claimed_target_remains_unverified_candidate() {
    let temp_dir = tempdir().unwrap();
    let store = Store::new(temp_dir.path().to_str().unwrap().to_string(), false).unwrap();
    let genesis = TestShareBlockBuilder::new().nonce(0xe9695791).build();
    let mut batch = Store::get_write_batch();
    store.setup_genesis(&genesis, &mut batch).unwrap();
    store.commit_batch(batch).unwrap();

    // Meeting a header's claimed target does not establish BCHN acceptance.
    let mut share = TestShareBlockBuilder::new()
        .prev_share_blockhash(genesis.block_hash().to_string())
        .nonce(0xe9695792)
        .build();
    share.header.bitcoin_header = genesis_block(bitcoin::Network::Regtest).header;
    store.push_to_confirmed_chain(&share).unwrap();

    assert!(store.get_found_blocks().unwrap().is_empty());
    let found_blocks = store.get_candidate_found_blocks().unwrap();
    assert_eq!(
        found_blocks,
        vec![FoundBlock {
            bitcoin_height: share.header.bitcoin_height,
            bitcoin_blockhash: share.header.bitcoin_header.block_hash(),
            share_blockhash: share.block_hash(),
            bitcoin_time: share.header.bitcoin_header.time,
            miner_bitcoin_address: share.header.miner_bitcoin_address.to_string(),
            effort: None,
        }]
    );
}

#[test]
fn test_confirmed_share_missing_bitcoin_target_is_not_recorded() {
    let temp_dir = tempdir().unwrap();
    let store = Store::new(temp_dir.path().to_str().unwrap().to_string(), false).unwrap();
    let genesis = TestShareBlockBuilder::new().nonce(0xe9695791).build();
    let mut batch = Store::get_write_batch();
    store.setup_genesis(&genesis, &mut batch).unwrap();
    store.commit_batch(batch).unwrap();

    let share = TestShareBlockBuilder::new()
        .prev_share_blockhash(genesis.block_hash().to_string())
        .nonce(0xe9695792)
        .build();
    assert!(!share.header.meets_bitcoin_difficulty());
    store.push_to_confirmed_chain(&share).unwrap();

    assert_eq!(
        store.get_confirmed_at_height(1).unwrap(),
        share.block_hash()
    );
    assert!(store.get_found_blocks().unwrap().is_empty());
    assert!(store.get_candidate_found_blocks().unwrap().is_empty());
}

#[test]
fn test_uncle_meeting_claimed_target_becomes_candidate_when_nephew_confirms() {
    let temp_dir = tempdir().unwrap();
    let store = Store::new(temp_dir.path().to_str().unwrap().to_string(), false).unwrap();
    let genesis = TestShareBlockBuilder::new().nonce(0xe9695791).build();
    let mut batch = Store::get_write_batch();
    store.setup_genesis(&genesis, &mut batch).unwrap();
    store.commit_batch(batch).unwrap();

    let share1 = TestShareBlockBuilder::new()
        .prev_share_blockhash(genesis.block_hash().to_string())
        .nonce(0xe9695792)
        .build();
    store.push_to_confirmed_chain(&share1).unwrap();

    // The uncle is a sibling of share1 that lost the share chain race
    // and meets its claimed BCH target. It arrives after share1 with equal
    // work, so it stays off the candidate and confirmed chains.
    let mut uncle = TestShareBlockBuilder::new()
        .prev_share_blockhash(genesis.block_hash().to_string())
        .nonce(0xe9695793)
        .build();
    uncle.header.bitcoin_header = genesis_block(bitcoin::Network::Regtest).header;
    store.push_to_candidate_chain(&uncle).unwrap();
    let mut batch = Store::get_write_batch();
    store.add_share_block(&uncle, &mut batch).unwrap();
    store.commit_batch(batch).unwrap();
    assert_eq!(
        store.get_confirmed_at_height(1).unwrap(),
        share1.block_hash()
    );
    assert!(store.get_found_blocks().unwrap().is_empty());

    let nephew = TestShareBlockBuilder::new()
        .prev_share_blockhash(share1.block_hash().to_string())
        .uncles(vec![uncle.block_hash()])
        .nonce(0xe9695794)
        .build();
    store.push_to_confirmed_chain(&nephew).unwrap();

    assert_eq!(
        store.get_confirmed_at_height(2).unwrap(),
        nephew.block_hash()
    );
    assert!(store.get_found_blocks().unwrap().is_empty());
    let found_blocks = store.get_candidate_found_blocks().unwrap();
    assert_eq!(found_blocks.len(), 1);
    assert_eq!(found_blocks[0].share_blockhash, uncle.block_hash());
    assert_eq!(
        found_blocks[0].bitcoin_blockhash,
        uncle.header.bitcoin_header.block_hash()
    );
}

#[test]
fn test_header_only_share_meeting_claimed_target_becomes_unverified_candidate() {
    let temp_dir = tempdir().unwrap();
    let store = Store::new(temp_dir.path().to_str().unwrap().to_string(), false).unwrap();
    let genesis = TestShareBlockBuilder::new().nonce(0xe9695791).build();
    let mut batch = Store::get_write_batch();
    store.setup_genesis(&genesis, &mut batch).unwrap();
    store.commit_batch(batch).unwrap();

    // Below the prune height a syncing node promotes shares header-only,
    // so recording must not need the share body.
    let mut share = TestShareBlockBuilder::new()
        .prev_share_blockhash(genesis.block_hash().to_string())
        .nonce(0xe9695792)
        .build();
    share.header.bitcoin_header = genesis_block(bitcoin::Network::Regtest).header;
    store.push_to_candidate_chain(&share).unwrap();
    assert!(!store.share_block_exists(&share.block_hash()));

    let mut batch = Store::get_write_batch();
    store
        .record_found_blocks(&share.block_hash(), &mut batch)
        .unwrap();
    store.commit_batch(batch).unwrap();

    assert!(store.get_found_blocks().unwrap().is_empty());
    let found_blocks = store.get_candidate_found_blocks().unwrap();
    assert_eq!(found_blocks.len(), 1);
    assert_eq!(found_blocks[0].share_blockhash, share.block_hash());
}

#[test]
fn test_get_latest_found_blocks_empty_store() {
    let temp_dir = tempdir().unwrap();
    let store = Store::new(temp_dir.path().to_str().unwrap().to_string(), false).unwrap();

    let latest_found_blocks = store.get_latest_found_blocks(10, 1000).unwrap();

    assert_eq!(latest_found_blocks.counted, 0);
    assert!(!latest_found_blocks.scan_limit_reached);
    assert!(latest_found_blocks.found_blocks.is_empty());
}

#[test]
fn test_get_latest_found_blocks_returns_newest_first_and_bounds_count_by_scan_limit() {
    let temp_dir = tempdir().unwrap();
    let store = Store::new(temp_dir.path().to_str().unwrap().to_string(), false).unwrap();

    //* Three accepted blocks at bitcoin heights 100, 101 and 102; the
    //* height prefix orders their keys. Each has its own blockhash, so an
    //* effort snapshot joins onto one block only.
    let mut accepted = Vec::new();
    for (nonce, bitcoin_height) in [(0xe9695792, 100), (0xe9695793, 101), (0xe9695794, 102)] {
        let share = TestShareBlockBuilder::new().nonce(nonce).build();
        let found_block = FoundBlock {
            bitcoin_height,
            bitcoin_blockhash: BlockHash::from_byte_array([bitcoin_height as u8; 32]),
            share_blockhash: share.block_hash(),
            bitcoin_time: share.header.bitcoin_header.time,
            miner_bitcoin_address: share.header.miner_bitcoin_address.to_string(),
            effort: None,
        };
        assert!(store.record_accepted_found_block(&found_block).unwrap());
        accepted.push(found_block);
    }
    let snapshot = EffortSnapshot {
        work: 460.5,
        network_difficulty: Some(447_000.0),
    };
    store
        .set_accepted_found_block_effort(&accepted[2].bitcoin_blockhash, snapshot)
        .unwrap();

    let latest_found_blocks = store.get_latest_found_blocks(2, 1000).unwrap();

    //* The count includes the undecoded oldest entry too; the list
    //* holds only the two newest, highest height first, each joined to
    //* the effort kept for it.
    assert_eq!(latest_found_blocks.counted, 3);
    assert!(!latest_found_blocks.scan_limit_reached);
    let mut newest = accepted[2].clone();
    newest.effort = Some(snapshot);
    assert_eq!(
        latest_found_blocks.found_blocks,
        vec![newest, accepted[1].clone()]
    );

    //* A scan limit below the entry count stops the walk early and
    //* flags that more entries remain.
    let capped = store.get_latest_found_blocks(2, 2).unwrap();
    assert_eq!(capped.counted, 2);
    assert!(capped.scan_limit_reached);
    assert_eq!(capped.found_blocks, latest_found_blocks.found_blocks);

    //* A scan limit equal to the entry count walks every entry, so
    //* nothing remains and the count is exact.
    let exact = store.get_latest_found_blocks(2, 3).unwrap();
    assert_eq!(exact.counted, 3);
    assert!(!exact.scan_limit_reached);
}

/// A page past the end of the list is empty, and a page the list ends on
/// holds what is left.
#[test]
fn test_get_found_blocks_page_steps_over_the_newest() {
    let temp_dir = tempdir().unwrap();
    let store = Store::new(temp_dir.path().to_str().unwrap().to_string(), false).unwrap();
    let block_at = |bitcoin_height: u64| FoundBlock {
        bitcoin_height,
        bitcoin_blockhash: BlockHash::from_byte_array([bitcoin_height as u8; 32]),
        share_blockhash: BlockHash::all_zeros(),
        bitcoin_time: 1_700_000_000,
        miner_bitcoin_address: "miner".to_string(),
        effort: None,
    };
    store.record_accepted_found_block(&block_at(100)).unwrap();
    store.record_accepted_found_block(&block_at(101)).unwrap();
    store.record_accepted_found_block(&block_at(102)).unwrap();
    store.record_accepted_found_block(&block_at(103)).unwrap();
    let snapshot = EffortSnapshot {
        work: 460.5,
        network_difficulty: Some(447_000.0),
    };
    store
        .set_accepted_found_block_effort(&block_at(102).bitcoin_blockhash, snapshot)
        .unwrap();
    let mut with_effort = block_at(102);
    with_effort.effort = Some(snapshot);

    assert_eq!(
        store.get_found_blocks_page(1, 2).unwrap(),
        vec![with_effort, block_at(101)]
    );
    assert_eq!(
        store.get_found_blocks_page(3, 2).unwrap(),
        vec![block_at(100)]
    );
    assert!(store.get_found_blocks_page(4, 2).unwrap().is_empty());
    assert!(store.get_found_blocks_page(0, 0).unwrap().is_empty());
}

/// Header times follow heights only roughly: a block below one that is just
/// too old can still be recent enough, and must not be left out.
#[test]
fn test_get_found_blocks_since_reads_past_a_header_time_out_of_order() {
    let temp_dir = tempdir().unwrap();
    let store = Store::new(temp_dir.path().to_str().unwrap().to_string(), false).unwrap();
    let block_at = |bitcoin_height: u64, bitcoin_time: u32| FoundBlock {
        bitcoin_height,
        bitcoin_blockhash: BlockHash::from_byte_array([bitcoin_height as u8; 32]),
        share_blockhash: BlockHash::all_zeros(),
        bitcoin_time,
        miner_bitcoin_address: "miner".to_string(),
        effort: None,
    };
    let oldest_time = 1_700_000_000;
    let on_the_edge = block_at(101, oldest_time);
    let just_too_old = block_at(102, oldest_time - 1);
    let newest = block_at(103, oldest_time + 600);
    store
        .record_accepted_found_block(&block_at(100, oldest_time - HEADER_TIME_DISORDER_SECS - 1))
        .unwrap();
    store.record_accepted_found_block(&on_the_edge).unwrap();
    store.record_accepted_found_block(&just_too_old).unwrap();
    store.record_accepted_found_block(&newest).unwrap();

    assert_eq!(
        store.get_found_blocks_since(oldest_time).unwrap(),
        vec![newest, on_the_edge]
    );
    assert!(store.get_found_blocks_since(u32::MAX).unwrap().is_empty());
}

#[test]
fn test_get_found_blocks_at_keeps_to_the_heights() {
    let temp_dir = tempdir().unwrap();
    let store = Store::new(temp_dir.path().to_str().unwrap().to_string(), false).unwrap();
    let block_at = |bitcoin_height: u64| FoundBlock {
        bitcoin_height,
        bitcoin_blockhash: BlockHash::from_byte_array([0xff; 32]),
        share_blockhash: BlockHash::all_zeros(),
        bitcoin_time: 1_700_000_000,
        miner_bitcoin_address: "miner".to_string(),
        effort: None,
    };
    store.record_accepted_found_block(&block_at(100)).unwrap();
    store.record_accepted_found_block(&block_at(101)).unwrap();
    store.record_accepted_found_block(&block_at(103)).unwrap();
    store.record_accepted_found_block(&block_at(104)).unwrap();

    assert_eq!(
        store.get_found_blocks_at(101..104).unwrap(),
        vec![block_at(103), block_at(101)]
    );
    assert!(store.get_found_blocks_at(102..103).unwrap().is_empty());
    assert!(store.get_found_blocks_at(105..200).unwrap().is_empty());
}

/// The bounded read, like `get_found_blocks`, returns accepted blocks only:
/// a candidate awaiting BCHN verification is neither returned nor counted.
#[test]
fn test_get_latest_found_blocks_leaves_out_candidates() {
    let temp_dir = tempdir().unwrap();
    let store = Store::new(temp_dir.path().to_str().unwrap().to_string(), false).unwrap();
    let mut share = TestShareBlockBuilder::new().nonce(0xe9695792).build();
    share.header.bitcoin_header = genesis_block(bitcoin::Network::Regtest).header;
    let mut batch = Store::get_write_batch();
    store.put_found_block_if_bitcoin_block(&share.header, &mut batch);
    store.commit_batch(batch).unwrap();
    assert_eq!(store.get_candidate_found_blocks().unwrap().len(), 1);

    let latest_found_blocks = store.get_latest_found_blocks(10, 1000).unwrap();

    assert_eq!(latest_found_blocks.counted, 0);
    assert!(latest_found_blocks.found_blocks.is_empty());
}

#[test]
fn test_record_found_blocks_errors_when_header_missing() {
    let temp_dir = tempdir().unwrap();
    let store = Store::new(temp_dir.path().to_str().unwrap().to_string(), false).unwrap();
    let share = TestShareBlockBuilder::new().nonce(0xe9695792).build();

    let mut batch = Store::get_write_batch();
    let result = store.record_found_blocks(&share.block_hash(), &mut batch);

    assert!(matches!(result, Err(StoreError::NotFound(_))));
}

/// A candidate is not a found block. Once accepted it is one, it survives a
/// reopen, it is recorded only once and it is no longer a candidate.
#[test]
fn test_accepted_candidate_is_recorded_once_and_survives_reopen() {
    let temp_dir = tempdir().unwrap();
    let path = temp_dir.path().to_str().unwrap().to_string();
    let store = Store::new(path.clone(), false).unwrap();
    let mut share = TestShareBlockBuilder::new().nonce(0xe9695792).build();
    share.header.bitcoin_header = genesis_block(bitcoin::Network::Regtest).header;
    let mut batch = Store::get_write_batch();
    store.put_found_block_if_bitcoin_block(&share.header, &mut batch);
    store.commit_batch(batch).unwrap();

    assert!(store.get_found_blocks().unwrap().is_empty());
    let candidate = store.get_candidate_found_blocks().unwrap().remove(0);
    assert_eq!(candidate.share_blockhash, share.block_hash());
    assert!(store.record_accepted_found_block(&candidate).unwrap());
    assert_eq!(store.get_found_blocks().unwrap(), vec![candidate.clone()]);
    assert!(store.get_candidate_found_blocks().unwrap().is_empty());
    drop(store);

    let store = Store::new(path, false).unwrap();
    assert_eq!(store.get_found_blocks().unwrap(), vec![candidate.clone()]);
    assert!(!store.record_accepted_found_block(&candidate).unwrap());
    assert!(store.get_candidate_found_blocks().unwrap().is_empty());
}

#[tokio::test]
async fn test_accepted_block_is_serialized_and_recorded_once_before_share_persists() {
    let (chain_store, _temp_dir) = setup_test_chain_store_handle(true).await;
    let share = TestShareBlockBuilder::new().nonce(0xe9695792).build();
    let accepted = FoundBlock {
        bitcoin_height: share.header.bitcoin_height,
        bitcoin_blockhash: share.header.bitcoin_header.block_hash(),
        share_blockhash: share.block_hash(),
        bitcoin_time: share.header.bitcoin_header.time,
        miner_bitcoin_address: share.header.miner_bitcoin_address.to_string(),
        effort: None,
    };
    assert!(!chain_store.share_block_exists(&share.block_hash()));
    assert!(
        chain_store
            .record_accepted_found_block(accepted.clone())
            .await
            .unwrap()
    );
    let mut duplicate = accepted.clone();
    duplicate.bitcoin_time += 1;
    assert!(
        !chain_store
            .record_accepted_found_block(duplicate)
            .await
            .unwrap()
    );
    assert_eq!(chain_store.get_found_blocks().unwrap(), vec![accepted]);
    assert!(chain_store.get_candidate_found_blocks().unwrap().is_empty());
    assert!(!chain_store.share_block_exists(&share.block_hash()));
}

/// A find's effort snapshot is written after the accepted block and read
/// back joined to it: the work since the previous find over the network
/// difficulty of the header that claimed it.
#[tokio::test]
async fn test_effort_snapshot_joins_onto_the_accepted_block() {
    let (chain_store, _temp_dir) = setup_test_chain_store_handle(true).await;
    let share = TestShareBlockBuilder::new().nonce(0xe9695792).build();
    let accepted = FoundBlock {
        bitcoin_height: share.header.bitcoin_height,
        bitcoin_blockhash: share.header.bitcoin_header.block_hash(),
        share_blockhash: share.block_hash(),
        bitcoin_time: share.header.bitcoin_header.time,
        miner_bitcoin_address: share.header.miner_bitcoin_address.to_string(),
        effort: None,
    };
    assert!(
        chain_store
            .record_accepted_found_block(accepted.clone())
            .await
            .unwrap()
    );
    let snapshot = EffortSnapshot {
        work: 460.5,
        network_difficulty: Some(447_000.0),
    };
    chain_store
        .set_accepted_found_block_effort(accepted.bitcoin_blockhash, snapshot)
        .await
        .unwrap();
    let mut expected = accepted;
    expected.effort = Some(snapshot);
    assert_eq!(chain_store.get_found_blocks().unwrap(), vec![expected]);
}

/// The snapshot lives in its own column family beside the accepted record
/// and survives reopening the store.
#[test]
fn test_effort_snapshot_survives_reopen() {
    let temp_dir = tempdir().unwrap();
    let path = temp_dir.path().to_str().unwrap().to_string();
    let share = TestShareBlockBuilder::new().nonce(0xe9695792).build();
    let accepted = FoundBlock {
        bitcoin_height: share.header.bitcoin_height,
        bitcoin_blockhash: share.header.bitcoin_header.block_hash(),
        share_blockhash: share.block_hash(),
        bitcoin_time: share.header.bitcoin_header.time,
        miner_bitcoin_address: share.header.miner_bitcoin_address.to_string(),
        effort: None,
    };
    let snapshot = EffortSnapshot {
        work: 33.0,
        network_difficulty: Some(447_000.0),
    };
    {
        let store = Store::new(path.clone(), false).unwrap();
        assert!(store.record_accepted_found_block(&accepted).unwrap());
        store
            .set_accepted_found_block_effort(&accepted.bitcoin_blockhash, snapshot)
            .unwrap();
    }
    let reopened = Store::new(path, false).unwrap();
    let mut expected = accepted;
    expected.effort = Some(snapshot);
    assert_eq!(reopened.get_found_blocks().unwrap(), vec![expected]);
}

/// Read-only tools open the effort column family like every other one, so
/// they read the accepted finds with their effort.
#[test]
fn test_read_only_open_reads_found_blocks_with_effort() {
    let temp_dir = tempdir().unwrap();
    let path = temp_dir.path().to_str().unwrap().to_string();
    let share = TestShareBlockBuilder::new().nonce(0xe9695792).build();
    let accepted = FoundBlock {
        bitcoin_height: share.header.bitcoin_height,
        bitcoin_blockhash: share.header.bitcoin_header.block_hash(),
        share_blockhash: share.block_hash(),
        bitcoin_time: share.header.bitcoin_header.time,
        miner_bitcoin_address: share.header.miner_bitcoin_address.to_string(),
        effort: None,
    };
    let snapshot = EffortSnapshot {
        work: 460.5,
        network_difficulty: Some(447_000.0),
    };
    {
        let store = Store::new(path.clone(), false).unwrap();
        assert!(store.record_accepted_found_block(&accepted).unwrap());
        store
            .set_accepted_found_block_effort(&accepted.bitcoin_blockhash, snapshot)
            .unwrap();
    }
    let read_only = Store::new(path, true).unwrap();
    let mut expected = accepted;
    expected.effort = Some(snapshot);
    assert_eq!(read_only.get_found_blocks().unwrap(), vec![expected]);
}

/// The height kept with an effort snapshot is the share chain's at the reset:
/// it stays when the chain grows and survives reopening the store. A block
/// without a snapshot has none.
#[test]
fn test_effort_reset_height_is_the_confirmed_height_at_the_reset() {
    let temp_dir = tempdir().unwrap();
    let path = temp_dir.path().to_str().unwrap().to_string();
    let store = Store::new(path.clone(), false).unwrap();
    let genesis = TestShareBlockBuilder::new().nonce(0xe9695791).build();
    let mut batch = Store::get_write_batch();
    store.setup_genesis(&genesis, &mut batch).unwrap();
    store.commit_batch(batch).unwrap();
    let share1 = TestShareBlockBuilder::new()
        .prev_share_blockhash(genesis.block_hash().to_string())
        .nonce(0xe9695792)
        .build();
    store.push_to_confirmed_chain(&share1).unwrap();
    let block = accepted_block(100);
    let snapshot = EffortSnapshot {
        work: 460.5,
        network_difficulty: Some(447_000.0),
    };
    assert!(store.record_accepted_found_block(&block).unwrap());
    assert_eq!(
        store
            .get_effort_reset_height(&block.bitcoin_blockhash)
            .unwrap(),
        None
    );

    store
        .set_accepted_found_block_effort(&block.bitcoin_blockhash, snapshot)
        .unwrap();
    let share2 = TestShareBlockBuilder::new()
        .prev_share_blockhash(share1.block_hash().to_string())
        .nonce(0xe9695793)
        .build();
    store.push_to_confirmed_chain(&share2).unwrap();
    assert_eq!(store.get_top_confirmed_height().unwrap(), 2);
    drop(store);

    let store = Store::new(path, false).unwrap();
    assert_eq!(
        store
            .get_effort_reset_height(&block.bitcoin_blockhash)
            .unwrap(),
        Some(1)
    );
    assert_eq!(
        store
            .get_accepted_found_block_effort(&block.bitcoin_blockhash)
            .unwrap(),
        Some(snapshot)
    );
}

/// Without a share chain there is no height to keep, and the snapshot is
/// written all the same.
#[test]
fn test_effort_snapshot_without_a_share_chain_has_no_reset_height() {
    let temp_dir = tempdir().unwrap();
    let store = Store::new(temp_dir.path().to_str().unwrap().to_string(), false).unwrap();
    let block = accepted_block(100);
    let snapshot = EffortSnapshot {
        work: 460.5,
        network_difficulty: Some(447_000.0),
    };
    assert!(store.record_accepted_found_block(&block).unwrap());

    store
        .set_accepted_found_block_effort(&block.bitcoin_blockhash, snapshot)
        .unwrap();

    assert_eq!(
        store
            .get_effort_reset_height(&block.bitcoin_blockhash)
            .unwrap(),
        None
    );
    assert_eq!(
        store
            .get_accepted_found_block_effort(&block.bitcoin_blockhash)
            .unwrap(),
        Some(snapshot)
    );
}

/// A height of the share chain that cannot be read costs that height alone:
/// the snapshot is written all the same.
#[test]
fn test_effort_snapshot_is_kept_when_the_confirmed_height_is_unreadable() {
    let temp_dir = tempdir().unwrap();
    let store = Store::new(temp_dir.path().to_str().unwrap().to_string(), false).unwrap();
    let block_height = store.db.cf_handle(&ColumnFamily::BlockHeight).unwrap();
    store
        .db
        .put_cf(&block_height, "meta:top_confirmed_height", [1u8])
        .unwrap();
    assert!(matches!(
        store.get_top_confirmed_height(),
        Err(StoreError::Serialization(_))
    ));
    let block = accepted_block(100);
    let snapshot = EffortSnapshot {
        work: 460.5,
        network_difficulty: Some(447_000.0),
    };
    assert!(store.record_accepted_found_block(&block).unwrap());

    store
        .set_accepted_found_block_effort(&block.bitcoin_blockhash, snapshot)
        .unwrap();

    assert_eq!(
        store
            .get_effort_reset_height(&block.bitcoin_blockhash)
            .unwrap(),
        None
    );
    assert_eq!(
        store
            .get_accepted_found_block_effort(&block.bitcoin_blockhash)
            .unwrap(),
        Some(snapshot)
    );
}

/// A share whose row cannot be read is a fault of the store and not a find
/// without a share: the height kept at the reset does not stand in for it.
#[tokio::test]
async fn test_effort_seed_fails_on_an_undecodable_share_row_of_a_found_block() {
    let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
    let shares = build_confirmed_test_chain(&chain_store_handle, 3).await;
    let store = chain_store_handle.store_handle().store();
    let mut block = accepted_block(100);
    block.share_blockhash = shares[2].block_hash();
    let snapshot = EffortSnapshot {
        work: 460.5,
        network_difficulty: None,
    };
    assert!(store.record_accepted_found_block(&block).unwrap());
    store
        .set_accepted_found_block_effort(&block.bitcoin_blockhash, snapshot)
        .unwrap();
    let block_metadata = store.db.cf_handle(&ColumnFamily::BlockMetadata).unwrap();
    store
        .db
        .put_cf(
            &block_metadata,
            encode::serialize(&block.share_blockhash),
            [0xff],
        )
        .unwrap();

    let result = chain_store_handle.work_since_last_block();

    assert!(matches!(result, Err(StoreError::Serialization(_))));
}

/// An accepted block at `bitcoin_height` whose hash is that height's low
/// byte repeated.
fn accepted_block(bitcoin_height: u64) -> FoundBlock {
    FoundBlock {
        bitcoin_height,
        bitcoin_blockhash: BlockHash::from_byte_array([bitcoin_height as u8; 32]),
        share_blockhash: BlockHash::from_byte_array([0x22; 32]),
        bitcoin_time: 1_700_000_000,
        miner_bitcoin_address: "miner".to_string(),
        effort: None,
    }
}

/// A block's effort is the work of the shares after the pool block before it,
/// its own included, whatever snapshot the store has. A node that was off
/// while the pool found blocks used to keep all the work it had counted for
/// the first of them and none for the others.
#[tokio::test]
async fn test_effort_is_read_from_the_share_chain_over_a_wrong_snapshot() {
    let (chain_store, _temp_dir) =
        setup_test_bitcoin_cash_chain_store_handle(BitcoinCashNetwork::Chipnet).await;
    let shares = build_confirmed_test_chain(&chain_store, 6).await;
    let store = chain_store.store_handle().store();
    let first = FoundBlock {
        share_blockhash: shares[2].block_hash(),
        ..accepted_block(100)
    };
    let second = FoundBlock {
        share_blockhash: shares[5].block_hash(),
        ..accepted_block(101)
    };
    assert!(store.record_accepted_found_block(&first).unwrap());
    assert!(store.record_accepted_found_block(&second).unwrap());
    let all_the_work = EffortSnapshot {
        work: 9_000.0,
        network_difficulty: Some(447_000.0),
    };
    let none_of_it = EffortSnapshot {
        work: 0.0,
        network_difficulty: Some(447_000.0),
    };
    store
        .set_accepted_found_block_effort(&first.bitcoin_blockhash, all_the_work)
        .unwrap();
    store
        .set_accepted_found_block_effort(&second.bitcoin_blockhash, none_of_it)
        .unwrap();

    let found_blocks = store.get_found_blocks().unwrap();
    let newest = store.get_latest_found_blocks(1, 1).unwrap().found_blocks;

    let share_difficulty = Target::from_compact(shares[1].header.bits).difficulty_float();
    let first_effort = found_blocks[0].effort.unwrap();
    let second_effort = found_blocks[1].effort.unwrap();
    assert!((first_effort.work - 2.0 * share_difficulty).abs() < 1e-6);
    assert!((second_effort.work - 3.0 * share_difficulty).abs() < 1e-6);
    assert_eq!(
        second_effort.network_difficulty,
        Some(shares[5].header.bitcoin_network_difficulty())
    );
    assert_eq!(newest, [found_blocks[1].clone()]);
}

/// The work for a block begins at the pool block before it, also at one a
/// reorganisation orphaned since.
#[tokio::test]
async fn test_effort_begins_at_the_pool_block_before_in_the_share_chain() {
    let (chain_store, _temp_dir) =
        setup_test_bitcoin_cash_chain_store_handle(BitcoinCashNetwork::Chipnet).await;
    let shares = build_confirmed_test_chain(&chain_store, 6).await;
    let store = chain_store.store_handle().store();
    let orphaned = FoundBlock {
        share_blockhash: shares[2].block_hash(),
        ..accepted_block(100)
    };
    let newest = FoundBlock {
        share_blockhash: shares[6].block_hash(),
        ..accepted_block(102)
    };
    assert!(store.record_accepted_found_block(&orphaned).unwrap());
    assert!(store.record_orphaned_found_block(&orphaned).unwrap());
    assert!(store.record_accepted_found_block(&newest).unwrap());

    let found_blocks = store.get_found_blocks().unwrap();
    let orphaned_blocks = store.get_orphaned_found_blocks().unwrap();

    let share_difficulty = Target::from_compact(shares[1].header.bits).difficulty_float();
    let orphaned_work = orphaned_blocks[0].effort.unwrap().work;
    let newest_work = found_blocks[0].effort.unwrap().work;
    assert!((orphaned_work - 2.0 * share_difficulty).abs() < 1e-6);
    assert!((newest_work - 4.0 * share_difficulty).abs() < 1e-6);
}

/// Without the height of its reset, nothing says where a block without a share
/// was found. That block and the one after it have the snapshots of their
/// acceptance. Read from the share chain, the second would have the work for
/// both.
#[tokio::test]
async fn test_effort_beside_a_missing_share_is_the_snapshot() {
    let (chain_store, _temp_dir) =
        setup_test_bitcoin_cash_chain_store_handle(BitcoinCashNetwork::Chipnet).await;
    let store = chain_store.store_handle().store();
    let without_share = accepted_block(101);
    let without_share_snapshot = EffortSnapshot {
        work: 460.5,
        network_difficulty: Some(1.0),
    };
    let after_it_snapshot = EffortSnapshot {
        work: 77.0,
        network_difficulty: Some(447_000.0),
    };
    //* Before the share chain begins, no height is kept with a snapshot.
    store
        .set_accepted_found_block_effort(&without_share.bitcoin_blockhash, without_share_snapshot)
        .unwrap();
    store
        .set_accepted_found_block_effort(&accepted_block(102).bitcoin_blockhash, after_it_snapshot)
        .unwrap();
    let shares = build_confirmed_test_chain(&chain_store, 6).await;
    let first = FoundBlock {
        share_blockhash: shares[1].block_hash(),
        ..accepted_block(100)
    };
    let after_it = FoundBlock {
        share_blockhash: shares[4].block_hash(),
        ..accepted_block(102)
    };
    let newest = FoundBlock {
        share_blockhash: shares[6].block_hash(),
        ..accepted_block(103)
    };
    assert!(store.record_accepted_found_block(&first).unwrap());
    assert!(store.record_accepted_found_block(&without_share).unwrap());
    assert!(store.record_accepted_found_block(&after_it).unwrap());
    assert!(store.record_accepted_found_block(&newest).unwrap());

    let found_blocks = store.get_found_blocks().unwrap();

    let share_difficulty = Target::from_compact(shares[1].header.bits).difficulty_float();
    let newest_work = found_blocks[3].effort.unwrap().work;
    assert_eq!(found_blocks[1].effort, Some(without_share_snapshot));
    assert_eq!(found_blocks[2].effort, Some(after_it_snapshot));
    assert!((newest_work - 2.0 * share_difficulty).abs() < 1e-6);
}

/// A block without a share ended its round at the height kept with its
/// snapshot: the share confirmed last before the reset does not count for the
/// next block, and the one after it does.
#[tokio::test]
async fn test_effort_after_a_missing_share_begins_at_the_height_of_its_reset() {
    let (chain_store, _temp_dir) =
        setup_test_bitcoin_cash_chain_store_handle(BitcoinCashNetwork::Chipnet).await;
    let mut shares = build_confirmed_test_chain(&chain_store, 3).await;
    let store = chain_store.store_handle().store();
    let first = FoundBlock {
        share_blockhash: shares[1].block_hash(),
        ..accepted_block(100)
    };
    let without_share = accepted_block(101);
    let without_share_snapshot = EffortSnapshot {
        work: 460.5,
        network_difficulty: Some(1.0),
    };
    assert!(store.record_accepted_found_block(&first).unwrap());
    assert!(store.record_accepted_found_block(&without_share).unwrap());
    store
        .set_accepted_found_block_effort(&without_share.bitcoin_blockhash, without_share_snapshot)
        .unwrap();
    for height in 4..=5 {
        let share = TestShareBlockBuilder::new()
            .prev_share_blockhash(shares[height - 1].block_hash().to_string())
            .time(1_700_000_000 + height as u32)
            .build();
        confirm_test_block(&chain_store, &share).await;
        shares.push(share);
    }
    let after_it = FoundBlock {
        share_blockhash: shares[5].block_hash(),
        ..accepted_block(102)
    };
    assert!(store.record_accepted_found_block(&after_it).unwrap());

    let found_blocks = store.get_found_blocks().unwrap();

    let share_difficulty = Target::from_compact(shares[1].header.bits).difficulty_float();
    let after_it_work = found_blocks[2].effort.unwrap().work;
    assert_eq!(found_blocks[1].effort, Some(without_share_snapshot));
    assert!((after_it_work - 2.0 * share_difficulty).abs() < 1e-6);
}

/// The chain can have gone over to other shares after a block without one reset
/// the counter, the node heard of that block late, or a share was confirmed
/// before it read the height of the reset. Then the next find can lie at that
/// height, and nothing says how much of the work was for which: counted from the
/// find before, it would have the work for both.
#[tokio::test]
async fn test_effort_of_a_find_at_the_height_of_an_earlier_reset_is_the_snapshot() {
    let snapshot = EffortSnapshot {
        work: 77.0,
        network_difficulty: Some(447_000.0),
    };
    let next_after = async |without_share_height: u64, next_share_height: usize| {
        let (chain_store, _temp_dir) =
            setup_test_bitcoin_cash_chain_store_handle(BitcoinCashNetwork::Chipnet).await;
        let mut shares = build_confirmed_test_chain(&chain_store, 5).await;
        let store = chain_store.store_handle().store();
        let first = FoundBlock {
            share_blockhash: shares[1].block_hash(),
            ..accepted_block(100)
        };
        let without_share = FoundBlock {
            bitcoin_blockhash: BlockHash::from_byte_array([0x44; 32]),
            ..accepted_block(without_share_height)
        };
        assert!(store.record_accepted_found_block(&first).unwrap());
        assert!(store.record_accepted_found_block(&without_share).unwrap());
        store
            .set_accepted_found_block_effort(&without_share.bitcoin_blockhash, snapshot)
            .unwrap();
        let sixth = TestShareBlockBuilder::new()
            .prev_share_blockhash(shares[5].block_hash().to_string())
            .time(1_700_000_006)
            .build();
        confirm_test_block(&chain_store, &sixth).await;
        shares.push(sixth);
        let next = FoundBlock {
            share_blockhash: shares[next_share_height].block_hash(),
            ..accepted_block(102)
        };
        assert!(store.record_accepted_found_block(&next).unwrap());
        store
            .set_accepted_found_block_effort(&next.bitcoin_blockhash, snapshot)
            .unwrap();
        let found_blocks = store.get_found_blocks().unwrap();
        let next = found_blocks
            .iter()
            .find(|block| block.bitcoin_blockhash == next.bitcoin_blockhash);
        let share_difficulty = Target::from_compact(shares[1].header.bits).difficulty_float();
        (next.unwrap().effort.unwrap(), share_difficulty)
    };

    let (above_the_reset, share_difficulty) = next_after(101, 6).await;
    let (at_the_reset, _) = next_after(101, 5).await;
    let (at_one_height, _) = next_after(102, 5).await;

    assert!((above_the_reset.work - share_difficulty).abs() < 1e-6);
    assert_eq!(at_the_reset, snapshot);
    assert_eq!(at_one_height, snapshot);
}

/// Another node's find has no snapshot here, so after a block without a share
/// its effort is not known.
#[tokio::test]
async fn test_effort_after_a_missing_share_without_a_snapshot_is_unknown() {
    let (chain_store, _temp_dir) =
        setup_test_bitcoin_cash_chain_store_handle(BitcoinCashNetwork::Chipnet).await;
    let shares = build_confirmed_test_chain(&chain_store, 3).await;
    let store = chain_store.store_handle().store();
    let without_share = accepted_block(100);
    let after_it = FoundBlock {
        share_blockhash: shares[3].block_hash(),
        ..accepted_block(101)
    };
    assert!(store.record_accepted_found_block(&without_share).unwrap());
    assert!(store.record_accepted_found_block(&after_it).unwrap());

    let found_blocks = store.get_found_blocks().unwrap();

    assert_eq!(found_blocks[1].effort, None);
}

/// Two shares on one parent can both be blocks for one height, of which the
/// chain keeps one. The work for each began at the pool block before both.
#[tokio::test]
async fn test_two_finds_at_one_place_in_the_share_chain_have_the_same_effort() {
    let (chain_store, _temp_dir) =
        setup_test_bitcoin_cash_chain_store_handle(BitcoinCashNetwork::Chipnet).await;
    let shares = build_confirmed_test_chain(&chain_store, 5).await;
    let beside = TestShareBlockBuilder::new()
        .prev_share_blockhash(shares[4].block_hash().to_string())
        .time(1_700_000_050)
        .build();
    chain_store.add_share_block(beside.clone()).await.unwrap();
    chain_store
        .organise_header(beside.header.clone())
        .await
        .unwrap();
    let store = chain_store.store_handle().store();
    let before_both = FoundBlock {
        share_blockhash: shares[2].block_hash(),
        ..accepted_block(100)
    };
    let kept = FoundBlock {
        share_blockhash: shares[5].block_hash(),
        ..accepted_block(101)
    };
    let orphaned = FoundBlock {
        bitcoin_blockhash: BlockHash::from_byte_array([0x33; 32]),
        share_blockhash: beside.block_hash(),
        ..accepted_block(101)
    };
    assert!(store.record_accepted_found_block(&before_both).unwrap());
    assert!(store.record_accepted_found_block(&kept).unwrap());
    assert!(store.record_accepted_found_block(&orphaned).unwrap());
    assert!(store.record_orphaned_found_block(&orphaned).unwrap());

    let found_blocks = store.get_found_blocks().unwrap();
    let orphaned_blocks = store.get_orphaned_found_blocks().unwrap();

    let share_difficulty = Target::from_compact(shares[1].header.bits).difficulty_float();
    let kept_work = found_blocks[1].effort.unwrap().work;
    let orphaned_work = orphaned_blocks[0].effort.unwrap().work;
    assert!((kept_work - 3.0 * share_difficulty).abs() < 1e-6);
    assert!((orphaned_work - 3.0 * share_difficulty).abs() < 1e-6);
}

/// An orphaned block leaves the found blocks with its effort snapshot,
/// survives a reopen, cannot be accepted a second time, and comes back as
/// it was when restored.
#[test]
fn test_orphaned_block_moves_out_of_found_blocks_and_back() {
    let temp_dir = tempdir().unwrap();
    let path = temp_dir.path().to_str().unwrap().to_string();
    let store = Store::new(path.clone(), false).unwrap();
    let block = accepted_block(100);
    let snapshot = EffortSnapshot {
        work: 460.5,
        network_difficulty: Some(447_000.0),
    };
    assert!(store.record_accepted_found_block(&block).unwrap());
    store
        .set_accepted_found_block_effort(&block.bitcoin_blockhash, snapshot)
        .unwrap();
    let mut with_effort = block.clone();
    with_effort.effort = Some(snapshot);

    assert!(store.record_orphaned_found_block(&block).unwrap());
    assert!(!store.record_orphaned_found_block(&block).unwrap());
    assert!(store.get_found_blocks().unwrap().is_empty());
    assert_eq!(
        store.get_orphaned_found_blocks().unwrap(),
        vec![with_effort.clone()]
    );
    drop(store);

    let store = Store::new(path, false).unwrap();
    assert_eq!(
        store.get_orphaned_found_blocks().unwrap(),
        vec![with_effort.clone()]
    );
    assert!(!store.record_accepted_found_block(&block).unwrap());
    assert!(store.get_found_blocks().unwrap().is_empty());

    assert!(store.restore_orphaned_found_block(&block).unwrap());
    assert!(!store.restore_orphaned_found_block(&block).unwrap());
    assert!(store.get_orphaned_found_blocks().unwrap().is_empty());
    assert_eq!(store.get_found_blocks().unwrap(), vec![with_effort]);
}

/// A candidate whose block was accepted and then orphaned is not offered
/// for verification again: only a restore brings it back, so its find is
/// never counted twice.
#[test]
fn test_orphaned_block_is_not_a_candidate() {
    let temp_dir = tempdir().unwrap();
    let store = Store::new(temp_dir.path().to_str().unwrap().to_string(), false).unwrap();
    let mut share = TestShareBlockBuilder::new().nonce(0xe9695792).build();
    share.header.bitcoin_header = genesis_block(bitcoin::Network::Regtest).header;
    let mut batch = Store::get_write_batch();
    store.put_found_block_if_bitcoin_block(&share.header, &mut batch);
    store.commit_batch(batch).unwrap();
    let candidate = store.get_candidate_found_blocks().unwrap().remove(0);
    assert!(store.record_accepted_found_block(&candidate).unwrap());

    assert!(store.record_orphaned_found_block(&candidate).unwrap());

    assert!(store.get_candidate_found_blocks().unwrap().is_empty());
}

/// A candidate recorded as lost is no longer a candidate, is recorded only
/// once, and stays lost when the store is opened again, so a restart does
/// not ask the node about it. It is never a found block.
#[test]
fn test_lost_candidate_is_no_longer_a_candidate_after_reopen() {
    let temp_dir = tempdir().unwrap();
    let path = temp_dir.path().to_str().unwrap().to_string();
    let store = Store::new(path.clone(), false).unwrap();
    let mut share = TestShareBlockBuilder::new().nonce(0xe9695792).build();
    share.header.bitcoin_header = genesis_block(bitcoin::Network::Regtest).header;
    let mut batch = Store::get_write_batch();
    store.put_found_block_if_bitcoin_block(&share.header, &mut batch);
    store.commit_batch(batch).unwrap();
    let candidate = store.get_candidate_found_blocks().unwrap().remove(0);

    assert!(store.record_lost_found_block(&candidate).unwrap());
    assert!(!store.record_lost_found_block(&candidate).unwrap());
    assert!(store.get_candidate_found_blocks().unwrap().is_empty());
    drop(store);

    let store = Store::new(path, false).unwrap();
    assert!(store.get_candidate_found_blocks().unwrap().is_empty());
    assert!(!store.record_lost_found_block(&candidate).unwrap());
    assert!(store.get_found_blocks().unwrap().is_empty());
    assert!(store.get_orphaned_found_blocks().unwrap().is_empty());
}

/// An accepted or orphaned block is never recorded as lost, and stays where
/// it is.
#[test]
fn test_accepted_or_orphaned_block_is_never_recorded_as_lost() {
    let temp_dir = tempdir().unwrap();
    let store = Store::new(temp_dir.path().to_str().unwrap().to_string(), false).unwrap();
    let accepted = accepted_block(100);
    let orphaned = accepted_block(101);
    assert!(store.record_accepted_found_block(&accepted).unwrap());
    assert!(store.record_accepted_found_block(&orphaned).unwrap());
    assert!(store.record_orphaned_found_block(&orphaned).unwrap());

    assert!(!store.record_lost_found_block(&accepted).unwrap());
    assert!(!store.record_lost_found_block(&orphaned).unwrap());

    assert_eq!(store.get_found_blocks().unwrap(), vec![accepted]);
    assert_eq!(store.get_orphaned_found_blocks().unwrap(), vec![orphaned]);
}

/// A lost candidate is recorded through the serialized writer.
#[tokio::test]
async fn test_lost_candidate_is_recorded_through_the_writer() {
    let (chain_store, _temp_dir) = setup_test_chain_store_handle(true).await;
    let lost = accepted_block(100);

    assert!(
        chain_store
            .record_lost_found_block(lost.clone())
            .await
            .unwrap()
    );
    assert!(!chain_store.record_lost_found_block(lost).await.unwrap());
}

/// The latest accepted and orphaned blocks come merged, highest height
/// first, each with its status, cut to the limit.
#[test]
fn test_latest_accepted_and_orphaned_blocks_merge_highest_first() {
    let temp_dir = tempdir().unwrap();
    let store = Store::new(temp_dir.path().to_str().unwrap().to_string(), false).unwrap();
    assert!(
        store
            .get_latest_accepted_and_orphaned_found_blocks(10)
            .unwrap()
            .is_empty()
    );
    for height in [100, 101, 102, 103] {
        assert!(
            store
                .record_accepted_found_block(&accepted_block(height))
                .unwrap()
        );
    }
    assert!(
        store
            .record_orphaned_found_block(&accepted_block(101))
            .unwrap()
    );
    assert!(
        store
            .record_orphaned_found_block(&accepted_block(103))
            .unwrap()
    );

    let latest = store
        .get_latest_accepted_and_orphaned_found_blocks(3)
        .unwrap();

    assert_eq!(
        latest,
        vec![
            (accepted_block(103), FoundBlockStatus::Orphaned),
            (accepted_block(102), FoundBlockStatus::Accepted),
            (accepted_block(101), FoundBlockStatus::Orphaned),
        ]
    );
}

#[test]
fn test_has_found_block_matches_candidate_entry() {
    let temp_dir = tempdir().unwrap();
    let store = Store::new(temp_dir.path().to_str().unwrap().to_string(), false).unwrap();
    let mut share = TestShareBlockBuilder::new().nonce(0xe9695792).build();
    share.header.bitcoin_header = genesis_block(bitcoin::Network::Regtest).header;
    let height = share.header.bitcoin_height;
    let block_hash = share.header.bitcoin_header.block_hash();
    let mut batch = Store::get_write_batch();
    store.put_found_block_if_bitcoin_block(&share.header, &mut batch);
    store.commit_batch(batch).unwrap();

    assert!(store.has_found_block(height, &block_hash).unwrap());
    assert!(!store.has_found_block(height + 1, &block_hash).unwrap());
    assert!(
        !store
            .has_found_block(height, &BlockHash::from_byte_array([0x44; 32]))
            .unwrap()
    );
}

#[test]
fn test_has_found_block_matches_accepted_entry() {
    let temp_dir = tempdir().unwrap();
    let store = Store::new(temp_dir.path().to_str().unwrap().to_string(), false).unwrap();
    let block = accepted_block(200);
    assert!(store.record_accepted_found_block(&block).unwrap());

    assert!(
        store
            .has_found_block(block.bitcoin_height, &block.bitcoin_blockhash)
            .unwrap()
    );
    assert!(
        !store
            .has_found_block(block.bitcoin_height + 1, &block.bitcoin_blockhash)
            .unwrap()
    );
    assert!(
        !store
            .has_found_block(
                block.bitcoin_height,
                &BlockHash::from_byte_array([0x44; 32])
            )
            .unwrap()
    );
}

#[test]
fn test_has_found_block_matches_orphaned_entry() {
    let temp_dir = tempdir().unwrap();
    let store = Store::new(temp_dir.path().to_str().unwrap().to_string(), false).unwrap();
    let block = accepted_block(201);
    assert!(store.record_accepted_found_block(&block).unwrap());
    assert!(store.record_orphaned_found_block(&block).unwrap());

    assert!(
        store
            .has_found_block(block.bitcoin_height, &block.bitcoin_blockhash)
            .unwrap()
    );
    assert!(
        !store
            .has_found_block(block.bitcoin_height + 1, &block.bitcoin_blockhash)
            .unwrap()
    );
}

#[test]
fn test_has_found_block_returns_false_for_unknown_block() {
    let temp_dir = tempdir().unwrap();
    let store = Store::new(temp_dir.path().to_str().unwrap().to_string(), false).unwrap();
    assert!(
        !store
            .has_found_block(300, &BlockHash::from_byte_array([0x55; 32]))
            .unwrap()
    );
}

#[test]
fn test_get_accepted_found_block_by_blockhash_returns_accepted_match_with_effort() {
    let temp_dir = tempdir().unwrap();
    let store = Store::new(temp_dir.path().to_str().unwrap().to_string(), false).unwrap();
    let older = accepted_block(100);
    let wanted = accepted_block(101);
    let newer = accepted_block(102);
    assert!(store.record_accepted_found_block(&older).unwrap());
    assert!(store.record_accepted_found_block(&wanted).unwrap());
    assert!(store.record_accepted_found_block(&newer).unwrap());
    assert!(store.record_orphaned_found_block(&newer).unwrap());
    let mut candidate_share = TestShareBlockBuilder::new().nonce(0xe9695799).build();
    candidate_share.header.bitcoin_header = genesis_block(bitcoin::Network::Regtest).header;
    candidate_share.header.bitcoin_height = 103;
    let mut batch = Store::get_write_batch();
    store.put_found_block_if_bitcoin_block(&candidate_share.header, &mut batch);
    store.commit_batch(batch).unwrap();
    let candidate_blockhash = candidate_share.header.bitcoin_header.block_hash();
    assert_eq!(store.get_candidate_found_blocks().unwrap().len(), 1);
    let snapshot = EffortSnapshot {
        work: 460.5,
        network_difficulty: Some(447_000.0),
    };
    store
        .set_accepted_found_block_effort(&wanted.bitcoin_blockhash, snapshot)
        .unwrap();

    let mut expected = wanted.clone();
    expected.effort = Some(snapshot);
    assert_eq!(
        store
            .get_accepted_found_block_by_blockhash(&wanted.bitcoin_blockhash)
            .unwrap(),
        Some(expected)
    );
    assert_eq!(
        store
            .get_accepted_found_block_by_blockhash(&older.bitcoin_blockhash)
            .unwrap(),
        Some(older)
    );
    assert_eq!(
        store
            .get_accepted_found_block_by_blockhash(&newer.bitcoin_blockhash)
            .unwrap(),
        None
    );
    assert_eq!(
        store
            .get_accepted_found_block_by_blockhash(&candidate_blockhash)
            .unwrap(),
        None
    );
    assert_eq!(
        store
            .get_accepted_found_block_by_blockhash(&BlockHash::from_byte_array([0x77; 32]))
            .unwrap(),
        None
    );
}

#[test]
fn test_get_accepted_found_block_share_hashes_excludes_candidates_orphans_and_unknowns() {
    let temp_dir = tempdir().unwrap();
    let store = Store::new(temp_dir.path().to_str().unwrap().to_string(), false).unwrap();
    let mut accepted = TestShareBlockBuilder::new().nonce(0xe9695792).build();
    accepted.header.bitcoin_height = 101;
    let mut candidate = TestShareBlockBuilder::new().nonce(0xe9695793).build();
    candidate.header.bitcoin_header = genesis_block(bitcoin::Network::Regtest).header;
    candidate.header.bitcoin_height = 102;
    let mut orphaned = TestShareBlockBuilder::new().nonce(0xe9695794).build();
    orphaned.header.bitcoin_height = 103;
    let unknown = TestShareBlockBuilder::new().nonce(0xe9695795).build();
    let accepted_found = FoundBlock {
        bitcoin_height: accepted.header.bitcoin_height,
        bitcoin_blockhash: accepted.header.bitcoin_header.block_hash(),
        share_blockhash: accepted.block_hash(),
        bitcoin_time: accepted.header.bitcoin_header.time,
        miner_bitcoin_address: accepted.header.miner_bitcoin_address.to_string(),
        effort: None,
    };
    let orphaned_found = FoundBlock {
        bitcoin_height: orphaned.header.bitcoin_height,
        bitcoin_blockhash: orphaned.header.bitcoin_header.block_hash(),
        share_blockhash: orphaned.block_hash(),
        bitcoin_time: orphaned.header.bitcoin_header.time,
        miner_bitcoin_address: orphaned.header.miner_bitcoin_address.to_string(),
        effort: None,
    };
    let mut batch = Store::get_write_batch();
    store
        .add_share_header(&accepted.header, &mut batch)
        .unwrap();
    store
        .add_share_header(&candidate.header, &mut batch)
        .unwrap();
    store
        .add_share_header(&orphaned.header, &mut batch)
        .unwrap();
    store.add_share_header(&unknown.header, &mut batch).unwrap();
    store.put_found_block_if_bitcoin_block(&candidate.header, &mut batch);
    store.commit_batch(batch).unwrap();
    assert!(store.record_accepted_found_block(&accepted_found).unwrap());
    assert!(store.record_accepted_found_block(&orphaned_found).unwrap());
    assert!(store.record_orphaned_found_block(&orphaned_found).unwrap());
    assert_eq!(store.get_candidate_found_blocks().unwrap().len(), 1);

    let accepted_hashes = store
        .get_accepted_found_block_share_hashes(&[
            unknown.block_hash(),
            candidate.block_hash(),
            accepted.block_hash(),
            BlockHash::from_byte_array([0x77; 32]),
            candidate.block_hash(),
            orphaned.block_hash(),
        ])
        .unwrap();

    assert_eq!(accepted_hashes, vec![accepted.block_hash()]);
    assert!(
        store
            .get_accepted_found_block_share_hashes(&[])
            .unwrap()
            .is_empty()
    );
}

#[test]
fn test_get_accepted_found_block_share_hashes_ignores_other_share_with_same_bitcoin_header() {
    let temp_dir = tempdir().unwrap();
    let store = Store::new(temp_dir.path().to_str().unwrap().to_string(), false).unwrap();
    let first = TestShareBlockBuilder::new().nonce(0xe9695792).build();
    let mut second = TestShareBlockBuilder::new()
        .prev_share_blockhash(first.block_hash().to_string())
        .nonce(0xe9695793)
        .build();
    second.header.bitcoin_height = first.header.bitcoin_height;
    second.header.bitcoin_header = first.header.bitcoin_header;
    assert_ne!(first.block_hash(), second.block_hash());
    let accepted = FoundBlock {
        bitcoin_height: first.header.bitcoin_height,
        bitcoin_blockhash: first.header.bitcoin_header.block_hash(),
        share_blockhash: first.block_hash(),
        bitcoin_time: first.header.bitcoin_header.time,
        miner_bitcoin_address: first.header.miner_bitcoin_address.to_string(),
        effort: None,
    };
    let mut batch = Store::get_write_batch();
    store.add_share_header(&first.header, &mut batch).unwrap();
    store.add_share_header(&second.header, &mut batch).unwrap();
    store.commit_batch(batch).unwrap();
    assert!(store.record_accepted_found_block(&accepted).unwrap());

    let accepted_hashes = store
        .get_accepted_found_block_share_hashes(&[first.block_hash(), second.block_hash()])
        .unwrap();

    assert_eq!(accepted_hashes, vec![first.block_hash()]);
}
