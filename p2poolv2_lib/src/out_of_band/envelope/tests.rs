// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;
use crate::out_of_band::test_support::{coin, commit_tx, tx};
use bitcoin::{Amount, TxOut};

const HEIGHT: u32 = 200;

fn block() -> BlockHash {
    BlockHash::from_byte_array([0xb1; 32])
}

fn note(seed: u8, size: u32) -> Note {
    Note {
        id: Txid::from_byte_array([seed; 32]),
        size,
        expiry: HEIGHT + 6,
    }
}

/// A commit for `note` burning `burned`, spending a coin made from `seed`.
fn commit(seed: u8, note: Note, burned: u64) -> Transaction {
    commit_tx(coin(seed, 0), note, burned)
}

fn read(transactions: &[Transaction], settings: &EnvelopeSettings) -> Vec<Commit> {
    read_commits(transactions, block(), HEIGHT, settings)
}

fn named(commits: &[Commit]) -> Vec<Txid> {
    commits.iter().map(|commit| commit.note.id).collect()
}

#[test]
fn a_note_is_the_tag_id_size_and_expiry_in_four_pushes() {
    let note = Note {
        id: Txid::from_byte_array([0x11; 32]),
        size: 974_144,
        expiry: 1_500,
    };
    let script = note.script();
    assert_eq!(script.len(), 49);
    let expected = format!(
        "6a04{}20{}04{}04{}",
        hex::encode(b"P194"),
        "11".repeat(32),
        hex::encode(974_144u32.to_le_bytes()),
        hex::encode(1_500u32.to_le_bytes()),
    );
    assert_eq!(hex::encode(script.as_bytes()), expected);
    assert_eq!(Note::read(&script), Some(note));
}

#[test]
fn a_script_that_is_not_exactly_a_note_is_none() {
    let script = note(1, 1_000).script();
    let mut bytes = script.to_bytes();

    let mut other_tag = bytes.clone();
    other_tag[2] = b'Q';
    let mut not_op_return = bytes.clone();
    not_op_return[0] = 0x51;
    let mut short_id = bytes.clone();
    short_id[6] = 31;
    let mut longer = bytes.clone();
    longer.push(0x00);
    let shorter = bytes[..48].to_vec();
    // The same tag pushed with OP_PUSHDATA1: not the lab's minimal push.
    bytes.splice(1..2, [0x4c, 0x04]);
    let pushdata = bytes[..49].to_vec();

    for script in [
        other_tag,
        not_op_return,
        short_id,
        longer,
        shorter,
        pushdata,
    ] {
        assert_eq!(Note::read(&ScriptBuf::from_bytes(script)), None);
    }
}

#[test]
fn the_expiry_is_after_the_block_and_at_most_a_thousand_blocks_ahead() {
    let settings = EnvelopeSettings::default();
    let at = |expiry: u32| {
        let note = Note {
            expiry,
            ..note(1, 1_000)
        };
        read(&[commit(1, note, 1_000)], &settings).len()
    };
    assert_eq!(at(HEIGHT), 0);
    assert_eq!(at(HEIGHT + 1), 1);
    assert_eq!(at(HEIGHT + MAX_EXPIRY_AHEAD), 1);
    assert_eq!(at(HEIGHT + MAX_EXPIRY_AHEAD + 1), 0);
    assert_eq!(at(0), 0);
    assert_eq!(at(u32::MAX), 0);
}

#[test]
fn a_commit_burns_at_least_the_price_of_what_it_claims() {
    let settings = EnvelopeSettings::default();
    assert_eq!(settings.price(1_000), 1_000);
    assert_eq!(settings.price(1_001), 1_001);
    let at = |size: u32, burned: u64| read(&[commit(1, note(1, size), burned)], &settings).len();
    assert_eq!(at(1_000, 999), 0);
    assert_eq!(at(1_000, 1_000), 1);
    assert_eq!(at(1_001, 1_000), 0);
    assert_eq!(at(1_001, 1_001), 1);

    let rounded = EnvelopeSettings {
        price_per_kb: 1_500,
        ..settings
    };
    // 65 bytes at 1.5 sat a byte is 97.5 sat: 98.
    assert_eq!(rounded.price(65), 98);
    let unpriced = EnvelopeSettings {
        price_per_kb: 0,
        ..settings
    };
    assert_eq!(read(&[commit(1, note(1, 1_000), 0)], &unpriced).len(), 1);
    let huge = EnvelopeSettings {
        price_per_kb: u64::MAX,
        ..settings
    };
    assert_eq!(huge.price(u64::from(u32::MAX)), u64::MAX);
}

#[test]
fn a_commit_claims_at_least_the_smallest_transaction() {
    let settings = EnvelopeSettings::default();
    let at = |size: u32| read(&[commit(1, note(1, size), 1_000)], &settings).len();
    assert_eq!(at(MIN_TRANSACTION_SIZE as u32 - 1), 0);
    assert_eq!(at(MIN_TRANSACTION_SIZE as u32), 1);
}

#[test]
fn commits_are_taken_by_amount_burned_up_to_the_claimed_bytes_cap() {
    let settings = EnvelopeSettings {
        max_claimed_bytes_per_block: 3_000,
        ..EnvelopeSettings::default()
    };
    // In block order: a small one burning least, a large one burning
    // most, and one that takes the cap to exactly 3,000.
    let small = commit(1, note(1, 500), 600);
    let large = commit(2, note(2, 2_000), 9_000);
    let exact = commit(3, note(3, 1_000), 5_000);
    let commits = read(&[small.clone(), large.clone(), exact.clone()], &settings);
    assert_eq!(
        named(&commits),
        vec![note(2, 0).id, note(3, 0).id],
        "the cap is full at exactly 3,000 bytes"
    );
    assert_eq!(commits[0].burned, 9_000);
    assert_eq!(commits[0].block, block());
    assert_eq!(commits[0].height, HEIGHT);

    // One byte more than the cap: the commit that would pass it is
    // skipped, and a smaller one burning less still fits.
    let over = commit(3, note(3, 1_001), 5_000);
    let commits = read(&[small, large, over], &settings);
    assert_eq!(named(&commits), vec![note(2, 0).id, note(1, 0).id]);

    // A commit claiming more than the whole cap is never taken.
    let whole = EnvelopeSettings {
        max_claimed_bytes_per_block: 999,
        ..settings
    };
    assert!(read(&[commit(4, note(4, 1_000), 50_000)], &whole).is_empty());
}

/// Commits that name one payload are one, with the most any of them burned
/// and the latest expiry: burning more for it cannot cut its time short.
#[test]
fn commits_that_name_the_same_payload_are_one() {
    let settings = EnvelopeSettings {
        max_claimed_bytes_per_block: 1_000,
        ..EnvelopeSettings::default()
    };
    let until = |expiry: u32| Note {
        expiry,
        ..note(1, 1_000)
    };
    let short = commit(1, until(HEIGHT + 1), 3_000);
    let long = commit(2, until(HEIGHT + 9), 1_000);
    let middle = commit(3, until(HEIGHT + 6), 2_000);
    let commits = read(&[long, short, middle], &settings);
    assert_eq!(commits.len(), 1);
    assert_eq!(commits[0].burned, 3_000);
    assert_eq!(commits[0].note, until(HEIGHT + 9));
}

/// A commit that gives an id another size names another payload: it stands
/// beside the true one, and its bytes count too.
#[test]
fn a_commit_with_another_size_stands_beside_the_true_one() {
    let truth = commit(1, note(1, 1_000), 1_000);
    let rival = commit(2, note(1, 999), 9_000);
    let sizes = |cap: u64| -> Vec<u32> {
        let settings = EnvelopeSettings {
            max_claimed_bytes_per_block: cap,
            ..EnvelopeSettings::default()
        };
        read(&[truth.clone(), rival.clone()], &settings)
            .iter()
            .map(|commit| commit.note.size)
            .collect()
    };
    assert_eq!(sizes(1_999), vec![999, 1_000]);
    assert_eq!(sizes(1_998), vec![999]);
}

#[test]
fn only_output_zero_of_a_transaction_that_is_not_the_coinbase_counts() {
    let settings = EnvelopeSettings::default();
    let mut second = tx(&[coin(1, 0)], &[1_000]);
    second.output.push(TxOut {
        value: Amount::from_sat(5_000),
        script_pubkey: note(1, 1_000).script(),
    });
    let mut coinbase = commit(2, note(2, 1_000), 5_000);
    coinbase.input[0].previous_output = bitcoin::OutPoint::null();
    assert!(coinbase.is_coinbase());
    assert!(read(&[coinbase, second], &settings).is_empty());
}

#[test]
fn draw_key_is_double_sha256_of_block_hash_and_payload_id_in_internal_order() {
    let confirming_block = BlockHash::from_byte_array([0xaa; 32]);
    let id = Txid::from_byte_array([0x55; 32]);
    let mut preimage = [0u8; 64];
    preimage[..32].copy_from_slice(confirming_block.as_byte_array());
    preimage[32..].copy_from_slice(id.as_byte_array());
    let expected = sha256d::Hash::hash(&preimage).to_byte_array();
    assert_eq!(draw_key(confirming_block, id), expected);
    let commit = Commit {
        note: Note {
            id,
            size: 100,
            expiry: HEIGHT + 5,
        },
        burned: 1_000,
        block: confirming_block,
        height: HEIGHT,
    };
    assert_eq!(commit.draw_key(), expected);
}

#[test]
fn an_earlier_commit_block_beats_a_later_one_and_same_block_uses_the_draw() {
    let block_a = BlockHash::from_byte_array([0x11; 32]);
    let block_b = BlockHash::from_byte_array([0x22; 32]);
    let id_one = Txid::from_byte_array([0x01; 32]);
    let id_two = Txid::from_byte_array([0x02; 32]);
    let make = |block: BlockHash, height: u32, id: Txid| Commit {
        note: Note {
            id,
            size: 100,
            expiry: height + 5,
        },
        burned: 1_000,
        block,
        height,
    };
    let earlier = make(block_a, HEIGHT - 1, id_one);
    let current = make(block_b, HEIGHT, id_two);
    let later = make(block_a, HEIGHT + 1, id_one);
    assert!(earlier.beats(&current));
    assert!(!current.beats(&earlier));
    assert!(current.beats(&later));
    assert!(!later.beats(&current));
    // Different block at the same height leaves the existing payload standing.
    let sibling = make(block_a, HEIGHT, id_one);
    assert!(!sibling.beats(&current));
    assert!(!current.beats(&sibling));
    // Same commit does not beat itself.
    assert!(!current.beats(&current));
    // Same block: strictly lower draw key wins.
    let one = make(block_a, HEIGHT, id_one);
    let two = make(block_a, HEIGHT, id_two);
    if one.draw_key() < two.draw_key() {
        assert!(one.beats(&two));
        assert!(!two.beats(&one));
    } else {
        assert!(two.beats(&one));
        assert!(!one.beats(&two));
    }
}
