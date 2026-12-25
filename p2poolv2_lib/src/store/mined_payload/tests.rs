// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;
use crate::store::found_block::FoundBlock;
use bitcoin::hashes::Hash;
use tempfile::{TempDir, tempdir};

fn store() -> (Store, TempDir) {
    let folder = tempdir().unwrap();
    let store = Store::new(folder.path().to_str().unwrap().to_string(), false).unwrap();
    (store, folder)
}

/// The block at `height`, the pool's or another's.
fn block_at(height: u32) -> BlockHash {
    BlockHash::from_byte_array([height as u8; 32])
}

/// The payload `seed`, taken when the next block was `taken_at` and mined by
/// the block at `mined_at`.
fn mined(seed: u8, fee: u64, taken_at: u32, mined_at: u32) -> MinedPayload {
    MinedPayload {
        id: Txid::from_byte_array([seed; 32]),
        fee,
        size: 1_500,
        taken_at,
        mined_at,
        block: block_at(mined_at),
    }
}

/// The pool's block at `height`.
fn pool_block(height: u32) -> FoundBlock {
    FoundBlock {
        bitcoin_height: u64::from(height),
        bitcoin_blockhash: block_at(height),
        share_blockhash: BlockHash::all_zeros(),
        bitcoin_time: 1_700_000_000,
        miner_bitcoin_address: "address".to_string(),
        effort: None,
    }
}

/// The node hears that a block is the pool's after it saw the block.
#[test]
fn a_payload_counts_once_its_block_is_the_pools() {
    let (store, _folder) = store();
    let payload = mined(1, 5_000, 200, 201);
    store.record_mined_payload(&payload).unwrap();
    assert_eq!(store.get_pool_income(10).unwrap(), PoolIncome::default());

    store.record_accepted_found_block(&pool_block(201)).unwrap();
    assert_eq!(
        store.get_pool_income(10).unwrap(),
        PoolIncome {
            payloads: 1,
            fees: 5_000,
            latest: vec![EarnedPayload {
                mined: payload,
                pool_blocks: 1,
            }],
        }
    );
}

#[test]
fn a_payload_no_longer_counts_once_its_block_is_orphaned() {
    let (store, _folder) = store();
    store
        .record_mined_payload(&mined(1, 5_000, 200, 201))
        .unwrap();
    store.record_accepted_found_block(&pool_block(201)).unwrap();
    store.record_orphaned_found_block(&pool_block(201)).unwrap();
    assert_eq!(store.get_pool_income(10).unwrap(), PoolIncome::default());

    // The payload is held again, and the next block mines it.
    store
        .record_mined_payload(&mined(1, 5_000, 200, 202))
        .unwrap();
    store.record_accepted_found_block(&pool_block(202)).unwrap();
    assert_eq!(store.get_pool_income(10).unwrap().fees, 5_000);
}

#[test]
fn another_block_at_the_height_does_not_count() {
    let (store, _folder) = store();
    let mut payload = mined(1, 5_000, 200, 201);
    payload.block = block_at(99);
    store.record_mined_payload(&payload).unwrap();
    store.record_accepted_found_block(&pool_block(201)).unwrap();
    assert_eq!(store.get_pool_income(10).unwrap(), PoolIncome::default());
}

/// Every payload is counted, and the newest are listed first.
#[test]
fn the_newest_payloads_are_listed_and_all_are_counted() {
    let (store, _folder) = store();
    store
        .record_mined_payload(&mined(1, 1_000, 200, 201))
        .unwrap();
    store
        .record_mined_payload(&mined(2, 2_000, 200, 201))
        .unwrap();
    store
        .record_mined_payload(&mined(3, 4_000, 200, 300))
        .unwrap();
    store.record_accepted_found_block(&pool_block(201)).unwrap();
    store.record_accepted_found_block(&pool_block(300)).unwrap();

    let income = store.get_pool_income(2).unwrap();
    assert_eq!(income.payloads, 3);
    assert_eq!(income.fees, 7_000);
    let ids: Vec<Txid> = income.latest.iter().map(|earned| earned.mined.id).collect();
    assert_eq!(
        ids,
        [
            Txid::from_byte_array([3; 32]),
            Txid::from_byte_array([2; 32])
        ]
    );
}

/// The pool's block at the height the payload came at may be too early, and
/// the one that mined it always counts.
#[test]
fn the_pool_blocks_a_payload_took_are_counted_from_the_next_height() {
    let (store, _folder) = store();
    store.record_accepted_found_block(&pool_block(200)).unwrap();
    store.record_accepted_found_block(&pool_block(201)).unwrap();
    store.record_accepted_found_block(&pool_block(205)).unwrap();
    store.record_accepted_found_block(&pool_block(206)).unwrap();
    store
        .record_mined_payload(&mined(1, 1_000, 200, 205))
        .unwrap();
    assert_eq!(store.get_pool_income(1).unwrap().latest[0].pool_blocks, 2);

    store
        .record_mined_payload(&mined(2, 1_000, 201, 205))
        .unwrap();
    let latest = store.get_pool_income(2).unwrap().latest;
    assert_eq!(latest[0].mined.id, Txid::from_byte_array([2; 32]));
    assert_eq!(latest[0].pool_blocks, 1);

    // Mined at the height it came at.
    store
        .record_mined_payload(&mined(3, 1_000, 206, 206))
        .unwrap();
    assert_eq!(store.get_pool_income(1).unwrap().latest[0].pool_blocks, 1);
}

#[test]
fn a_record_with_a_key_of_another_length_is_an_error() {
    let payload = mined(1, 5_000, 200, 201);
    let (key, value) = (payload.key(), payload.value());
    assert_eq!(MinedPayload::decode(&key, &value).unwrap(), payload);
    assert!(MinedPayload::decode(&key[..KEY_LENGTH - 1], &value).is_err());
    assert!(MinedPayload::decode(&[key.as_slice(), &[0]].concat(), &value).is_err());
    assert!(MinedPayload::decode(&key, &value[..value.len() - 1]).is_err());
}
