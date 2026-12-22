// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use crate::out_of_band::note::{Claim, Purpose};
use crate::out_of_band::test_support::signing_key;
use bitcoin::BlockHash;
use bitcoin::consensus::encode::{deserialize, serialize};
use bitcoin::hashes::Hash;

fn id(seed: u8) -> Txid {
    Txid::from_byte_array([seed; 32])
}

fn note(seed: u8) -> SignedClaim {
    Claim {
        id: id(seed),
        fee: 1_000,
        size: 100,
        expiry: 10,
    }
    .sign(Purpose::Note, &signing_key(), BlockHash::all_zeros())
    .unwrap()
}

fn chunk(length: usize) -> Chunk {
    Chunk {
        id: id(1),
        size: 2_000_000,
        offset: 262_144,
        bytes: vec![0xab; length],
    }
}

#[test]
fn every_message_survives_its_encoding() {
    for message in [
        OutOfBandMessage::GetNotes,
        OutOfBandMessage::Notes(Vec::new()),
        OutOfBandMessage::Notes(vec![note(1), note(2)]),
        OutOfBandMessage::Inventory(vec![id(1), id(2), id(3)]),
        OutOfBandMessage::GetPayload {
            id: id(1),
            offset: 7,
        },
        OutOfBandMessage::Payload(chunk(3)),
        OutOfBandMessage::NotFound(id(9)),
    ] {
        let mut bytes = Vec::new();
        let length = message.consensus_encode(&mut bytes).unwrap();
        assert_eq!(length, bytes.len());
        assert_eq!(deserialize::<OutOfBandMessage>(&bytes).unwrap(), message);
    }
}

#[test]
fn an_unknown_message_is_refused() {
    assert!(deserialize::<OutOfBandMessage>(&[6]).is_err());
}

#[test]
fn a_list_is_bounded_before_it_is_read() {
    let ids = |count: usize| OutOfBandMessage::Inventory(vec![id(1); count]);
    let full = serialize(&ids(MAX_NOTES_PER_MESSAGE));
    assert!(deserialize::<OutOfBandMessage>(&full).is_ok());
    let over = serialize(&ids(MAX_NOTES_PER_MESSAGE + 1));
    assert!(deserialize::<OutOfBandMessage>(&over).is_err());
    let notes = serialize(&OutOfBandMessage::Notes(vec![
        note(1);
        MAX_NOTES_PER_MESSAGE + 1
    ]));
    assert!(deserialize::<OutOfBandMessage>(&notes).is_err());
    // A count alone allocates nothing.
    assert!(deserialize::<OutOfBandMessage>(&[2, 0xfe, 0xff, 0xff, 0xff, 0xff]).is_err());
}

#[test]
fn a_chunk_is_bounded_before_it_is_read() {
    let full = serialize(&OutOfBandMessage::Payload(chunk(CHUNK_BYTES)));
    assert!(deserialize::<OutOfBandMessage>(&full).is_ok());
    let over = serialize(&OutOfBandMessage::Payload(chunk(CHUNK_BYTES + 1)));
    assert!(deserialize::<OutOfBandMessage>(&over).is_err());
}
