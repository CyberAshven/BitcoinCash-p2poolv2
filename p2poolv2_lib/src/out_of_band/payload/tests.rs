// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;
use crate::out_of_band::test_support::{coin, tx, tx_with};
use bitcoin::ScriptBuf;
use bitcoin::consensus::serialize;

#[test]
fn one_transaction_is_a_payload_named_by_its_txid() {
    let transaction = tx(&[coin(1, 0)], &[1_000]);
    let payload = Payload::from_raw(&[serialize(&transaction)]).unwrap();
    assert_eq!(payload.id(), transaction.compute_txid());
    assert_eq!(payload.size(), serialize(&transaction).len() as u64);
    assert_eq!(payload.external_inputs(), vec![coin(1, 0)]);
    assert_eq!(payload.input_count(), 1);
}

#[test]
fn a_package_is_parent_first_and_named_by_one_hash_over_its_txids() {
    let parent = tx(&[coin(1, 0)], &[5_000, 4_000]);
    let child = tx(&[OutPoint::new(parent.compute_txid(), 1)], &[3_000]);
    let payload = Payload::from_transactions(vec![parent.clone(), child.clone()]).unwrap();

    let mut bytes = Vec::new();
    bytes.extend_from_slice(parent.compute_txid().as_byte_array());
    bytes.extend_from_slice(child.compute_txid().as_byte_array());
    assert_eq!(payload.id(), Txid::hash(&bytes));
    assert_eq!(payload.external_inputs(), vec![coin(1, 0)]);
    assert_eq!(payload.input_count(), 2);
    assert!(payload.contains(&child.compute_txid()));
}

#[test]
fn a_child_listed_before_its_parent_is_refused() {
    let parent = tx(&[coin(1, 0)], &[5_000]);
    let child = tx(&[OutPoint::new(parent.compute_txid(), 0)], &[3_000]);
    assert_eq!(
        Payload::from_transactions(vec![child, parent]),
        Err(PayloadError::ChildBeforeParent(0))
    );
}

#[test]
fn an_output_the_parent_does_not_have_is_refused() {
    let parent = tx(&[coin(1, 0)], &[5_000]);
    let missing = OutPoint::new(parent.compute_txid(), 1);
    let child = tx(&[missing], &[3_000]);
    assert_eq!(
        Payload::from_transactions(vec![parent, child]),
        Err(PayloadError::NoSuchParentOutput(missing))
    );
}

#[test]
fn two_inputs_on_one_coin_are_refused() {
    let first = tx(&[coin(1, 0)], &[5_000]);
    let second = tx(&[coin(1, 0)], &[4_000]);
    assert_eq!(
        Payload::from_transactions(vec![first, second]),
        Err(PayloadError::SpendsTwice(coin(1, 0)))
    );
}

#[test]
fn the_same_transaction_twice_is_refused() {
    let transaction = tx(&[coin(1, 0)], &[5_000]);
    assert_eq!(
        Payload::from_transactions(vec![transaction.clone(), transaction.clone()]),
        Err(PayloadError::Duplicate(transaction.compute_txid()))
    );
}

#[test]
fn a_package_holds_at_most_25_transactions() {
    let chain = |count: usize| {
        let mut transactions = vec![tx(&[coin(1, 0)], &[100_000])];
        for _ in 1..count {
            let previous = OutPoint::new(transactions.last().unwrap().compute_txid(), 0);
            transactions.push(tx(&[previous], &[100_000]));
        }
        transactions
    };
    assert!(Payload::from_transactions(chain(MAX_PACKAGE_TRANSACTIONS)).is_ok());
    assert_eq!(
        Payload::from_transactions(chain(MAX_PACKAGE_TRANSACTIONS + 1)),
        Err(PayloadError::TooManyTransactions(26))
    );
    let raw: Vec<Vec<u8>> = chain(MAX_PACKAGE_TRANSACTIONS + 1)
        .iter()
        .map(serialize)
        .collect();
    assert_eq!(
        Payload::from_raw(&raw),
        Err(PayloadError::TooManyTransactions(26))
    );
}

#[test]
fn nothing_is_not_a_payload() {
    assert_eq!(Payload::from_raw(&[]), Err(PayloadError::Empty));
    assert_eq!(
        Payload::from_transactions(Vec::new()),
        Err(PayloadError::Empty)
    );
}

/// A transaction of exactly `size` bytes: one input with an empty unlock,
/// one output whose locking script takes up the rest.
fn sized(size: usize) -> Transaction {
    // version 4, input count 1, outpoint 36, script length 1, sequence 4,
    // output count 1, value 8, lock time 4, then the locking script and its
    // CompactSize length.
    let fixed = 4 + 1 + 36 + 1 + 4 + 1 + 8 + 4;
    let compact_size = |length: usize| match length {
        0..=252 => 1,
        253..=0xffff => 3,
        _ => 5,
    };
    let script_len = [1, 3, 5]
        .into_iter()
        .map(|prefix| size - fixed - prefix)
        .find(|&length| compact_size(length) + length + fixed == size)
        .unwrap();
    let mut transaction = tx_with(&[coin(1, 0)], &ScriptBuf::new(), &[1_000], 0);
    transaction.output[0].script_pubkey = ScriptBuf::from_bytes(vec![0x51; script_len]);
    assert_eq!(serialize(&transaction).len(), size);
    transaction
}

#[test]
fn a_transaction_of_65_bytes_is_taken_and_64_is_refused() {
    assert!(Payload::from_transactions(vec![sized(MIN_TRANSACTION_SIZE)]).is_ok());
    assert_eq!(
        Payload::from_transactions(vec![sized(MIN_TRANSACTION_SIZE - 1)]),
        Err(PayloadError::TooSmall { index: 0, size: 64 })
    );
}

#[test]
fn a_transaction_of_1_000_000_bytes_is_taken_and_one_more_is_refused() {
    assert!(Payload::from_transactions(vec![sized(MAX_TRANSACTION_SIZE)]).is_ok());
    assert_eq!(
        Payload::from_transactions(vec![sized(MAX_TRANSACTION_SIZE + 1)]),
        Err(PayloadError::TooLarge {
            index: 0,
            size: 1_000_001
        })
    );
}

#[test]
fn trailing_bytes_are_not_a_transaction() {
    let mut bytes = serialize(&tx(&[coin(1, 0)], &[1_000]));
    bytes.push(0);
    assert_eq!(
        Payload::from_raw(&[bytes]),
        Err(PayloadError::NotATransaction(0))
    );
    assert_eq!(
        Payload::from_raw(&[vec![1, 2, 3]]),
        Err(PayloadError::NotATransaction(0))
    );
}

#[test]
fn a_coinbase_is_refused() {
    let mut coinbase = tx(&[OutPoint::null()], &[1_000]);
    coinbase.input[0].script_sig = ScriptBuf::from_bytes(vec![0x51; 10]);
    assert_eq!(
        Payload::from_transactions(vec![coinbase]),
        Err(PayloadError::Coinbase(0))
    );
}

#[test]
fn a_transaction_without_outputs_is_refused() {
    let mut transaction = tx_with(
        &[coin(1, 0)],
        &ScriptBuf::from_bytes(vec![0x51; 40]),
        &[],
        0,
    );
    transaction.output.clear();
    assert_eq!(
        Payload::from_transactions(vec![transaction]),
        Err(PayloadError::NoInputsOrOutputs(0))
    );
}

/// A lone transaction's bytes, and a package's one after another, make the
/// same payload again under its id.
#[test]
fn a_payload_is_read_back_from_its_bytes() {
    let parent = tx(&[coin(1, 0)], &[5_000, 4_000]);
    let child = tx(&[OutPoint::new(parent.compute_txid(), 1)], &[3_000]);
    for transactions in [vec![parent.clone()], vec![parent, child]] {
        let payload = Payload::from_transactions(transactions).unwrap();
        let bytes = payload.bytes();
        assert_eq!(bytes.len() as u64, payload.size());
        assert_eq!(
            Payload::from_bytes(payload.id(), &bytes),
            Ok(payload.clone())
        );

        // One byte more, one less or one changed: other bytes, the fault of
        // whoever sent them.
        let mut longer = bytes.clone();
        longer.push(0);
        let mut changed = bytes.clone();
        let last = changed.len() - 1;
        changed[last] ^= 1;
        for wrong in [&longer[..], &bytes[..last], &changed[..], &[]] {
            assert_eq!(
                Payload::from_bytes(payload.id(), wrong),
                Err(BytesError::WrongBytes)
            );
        }
    }
}

#[test]
fn pasted_transactions_make_one_payload() {
    let parent = tx(&[coin(1, 0)], &[5_000]);
    let child = tx(&[OutPoint::new(parent.compute_txid(), 0)], &[3_000]);
    let package = Payload::from_transactions(vec![parent, child]).unwrap();
    assert_eq!(Payload::from_joined(&package.bytes()), Ok(package));
}

#[test]
fn nothing_pasted_is_not_a_payload() {
    assert_eq!(Payload::from_joined(&[]), Err(PayloadError::Empty));
}

/// The error names the transaction the paste went wrong at.
#[test]
fn what_follows_a_pasted_transaction_is_one_too() {
    let mut bytes = serialize(&tx(&[coin(1, 0)], &[1_000]));
    bytes.push(0);
    assert_eq!(
        Payload::from_joined(&bytes),
        Err(PayloadError::NotATransaction(1))
    );
}

/// Bytes that hash to the id and are no payload are the fault of whoever
/// named the id.
#[test]
fn bytes_that_match_their_id_and_are_no_payload_are_told_apart() {
    let junk = [0xab; 100];
    assert_eq!(
        Payload::from_bytes(Txid::hash(&junk), &junk),
        Err(BytesError::NotAPayload(PayloadError::NotATransaction(0)))
    );

    // A child before its parent, under the hash of the txids in that order.
    let parent = tx(&[coin(1, 0)], &[5_000]);
    let child = tx(&[OutPoint::new(parent.compute_txid(), 0)], &[3_000]);
    let id = id_of(&[child.compute_txid(), parent.compute_txid()]);
    let bytes = [serialize(&child), serialize(&parent)].concat();
    assert_eq!(
        Payload::from_bytes(id, &bytes),
        Err(BytesError::NotAPayload(PayloadError::ChildBeforeParent(0)))
    );
}

/// A Bitcoin witness encoding has the txids of the transaction without its
/// witness; its bytes are not the payload's.
#[test]
fn a_witness_put_into_a_package_makes_other_bytes() {
    let parent = tx(&[coin(1, 0)], &[5_000]);
    let mut child = tx(&[OutPoint::new(parent.compute_txid(), 0)], &[3_000]);
    let id = id_of(&[parent.compute_txid(), child.compute_txid()]);
    child.input[0].witness.push([1, 2, 3]);
    let bytes = [serialize(&parent), serialize(&child)].concat();
    assert_eq!(Payload::from_bytes(id, &bytes), Err(BytesError::WrongBytes));
}

/// A parent with two children and a transaction that stands alone.
fn family() -> Payload {
    let parent = tx(&[coin(1, 0)], &[5_000, 5_000]);
    let first = tx(&[OutPoint::new(parent.compute_txid(), 0)], &[4_000]);
    let second = tx(&[OutPoint::new(parent.compute_txid(), 1)], &[4_000]);
    let alone = tx(&[coin(2, 0)], &[4_000]);
    Payload::from_transactions(vec![parent, first, alone, second]).unwrap()
}

#[test]
fn the_leaves_of_a_package_are_what_no_other_of_it_spends() {
    assert_eq!(family().leaves(), vec![1, 2, 3]);
}

#[test]
fn a_lone_transaction_is_its_own_leaf() {
    let payload = Payload::from_transactions(vec![tx(&[coin(1, 0)], &[5_000])]).unwrap();
    assert_eq!(payload.leaves(), vec![0]);
}

#[test]
fn a_block_with_every_leaf_completes_a_package() {
    let family = family();
    let leaves: HashSet<Txid> = family.txids()[1..].iter().copied().collect();
    assert!(family.is_completed_by(&leaves));
}

#[test]
fn a_block_without_one_leaf_does_not_complete_a_package() {
    let family = family();
    let others: HashSet<Txid> = family.txids()[..3].iter().copied().collect();
    assert!(!family.is_completed_by(&others));
}
