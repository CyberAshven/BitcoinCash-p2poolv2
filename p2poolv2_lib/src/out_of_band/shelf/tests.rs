// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;
use crate::config::BitcoinCashNetwork;
use crate::out_of_band::note::{Claim, Purpose};
use crate::out_of_band::test_support::signing_key;
use bitcoin::hashes::Hash;

fn id(seed: u8) -> Txid {
    Txid::from_byte_array([seed; 32])
}

/// A peer of its own for each `seed`.
fn peer(seed: u8) -> PeerId {
    let key = libp2p::identity::Keypair::ed25519_from_bytes([seed; 32]).unwrap();
    key.public().to_peer_id()
}

fn note(seed: u8, fee: u64) -> SignedClaim {
    Claim {
        id: id(seed),
        fee,
        size: 100,
        expiry: 10,
    }
    .sign(
        Purpose::Note,
        &signing_key(),
        BitcoinCashNetwork::Regtest,
        bitcoin::BlockHash::from_byte_array([0x11; 32]),
    )
    .unwrap()
}

/// The chunks of a payload, asked for one after the other, are its bytes.
#[test]
fn a_payload_is_served_in_chunks() {
    for size in [1, CHUNK_BYTES - 1, CHUNK_BYTES, CHUNK_BYTES + 1] {
        let bytes: Vec<u8> = (0..size).map(|index| index as u8).collect();
        let shelf = Shelf::default();
        shelf.put(id(1), bytes.clone(), None);
        let mut read = Vec::new();
        let mut requests = 0;
        while let Some(chunk) = shelf.chunk(&peer(1), &id(1), read.len() as u32) {
            assert_eq!(chunk.id, id(1));
            assert_eq!(chunk.size as usize, size);
            assert_eq!(chunk.offset as usize, read.len());
            assert!(chunk.bytes.len() <= CHUNK_BYTES);
            read.extend(chunk.bytes);
            requests += 1;
        }
        assert_eq!(read, bytes);
        assert_eq!(requests, size.div_ceil(CHUNK_BYTES));
    }
}

#[test]
fn a_payload_not_offered_is_not_served() {
    let shelf = Shelf::default();
    assert!(shelf.is_empty());
    assert_eq!(shelf.chunk(&peer(1), &id(1), 0), None);
    shelf.put(id(1), vec![1, 2, 3], None);
    assert_eq!(shelf.len(), 1);
    assert_eq!(shelf.chunk(&peer(1), &id(1), 2).unwrap().bytes, vec![3]);
    assert_eq!(shelf.chunk(&peer(1), &id(1), 3), None);
    assert_eq!(shelf.chunk(&peer(1), &id(1), u32::MAX), None);
    shelf.remove(&id(1));
    assert_eq!(shelf.chunk(&peer(1), &id(1), 0), None);
}

#[test]
fn the_notes_that_pay_most_come_first() {
    let shelf = Shelf::default();
    shelf.put(id(1), vec![1], Some(note(1, 500)));
    shelf.put(id(2), vec![2], None);
    shelf.put(id(3), vec![3], Some(note(3, 900)));
    assert_eq!(shelf.notes(10), vec![note(3, 900), note(1, 500)]);
    assert_eq!(shelf.notes(1), vec![note(3, 900)]);
    // A payload that came in an envelope may get a note later.
    shelf.announce_with(&id(2), Some(note(2, 700)));
    assert_eq!(
        shelf.notes(10),
        vec![note(3, 900), note(2, 700), note(1, 500)]
    );
    // Or lose the one it has.
    shelf.announce_with(&id(3), None);
    assert_eq!(shelf.notes(10), vec![note(2, 700), note(1, 500)]);
    // One not offered gets none.
    shelf.announce_with(&id(4), Some(note(4, 1)));
    assert_eq!(shelf.len(), 3);
}

/// Whoever else asks for a payload lent to one peer learns nothing of it.
#[test]
fn a_payload_is_lent_to_one_peer() {
    let shelf = Shelf::default();
    let ask = OutOfBandMessage::GetPayload {
        id: id(1),
        offset: 0,
    };
    let not_found = Some(OutOfBandMessage::NotFound(id(1)));
    shelf.lend(id(1), vec![1, 2, 3], peer(1));
    assert_eq!(shelf.chunk(&peer(1), &id(1), 0).unwrap().bytes, [1, 2, 3]);
    assert_eq!(shelf.answer(&peer(2), &ask), not_found);
    assert!(shelf.notes(10).is_empty());
    // The next peer it is lent to is the only one again.
    shelf.lend(id(1), vec![1, 2, 3], peer(2));
    assert_eq!(shelf.answer(&peer(1), &ask), not_found);
    assert!(shelf.chunk(&peer(2), &id(1), 0).is_some());
    shelf.take_back(&id(1));
    assert_eq!(shelf.answer(&peer(2), &ask), not_found);

    // Once it is offered to all it stays so.
    shelf.lend(id(1), vec![1, 2, 3], peer(1));
    shelf.put(id(1), vec![1, 2, 3], Some(note(1, 500)));
    shelf.lend(id(1), vec![1, 2, 3], peer(1));
    shelf.take_back(&id(1));
    assert!(shelf.chunk(&peer(2), &id(1), 0).is_some());
    assert_eq!(shelf.notes(10), vec![note(1, 500)]);
}
