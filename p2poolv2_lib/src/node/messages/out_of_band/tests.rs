// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;
use crate::config::BitcoinCashNetwork;
use crate::out_of_band::note::Purpose;
use crate::out_of_band::offer::Offer;
use crate::out_of_band::test_support::signing_key;
use bitcoin::BlockHash;
use bitcoin::consensus::encode::{deserialize, serialize};
use bitcoin::hashes::Hash;
use libp2p::PeerId;

fn id(seed: u8) -> Txid {
    Txid::from_byte_array([seed; 32])
}

fn claim(seed: u8) -> Claim {
    Claim {
        id: id(seed),
        fee: 1_000,
        size: 100,
        expiry: 10,
    }
}

fn signed(seed: u8, purpose: Purpose) -> SignedClaim {
    claim(seed)
        .sign(
            purpose,
            &signing_key(),
            BitcoinCashNetwork::Regtest,
            BlockHash::from_byte_array([0x11; 32]),
        )
        .unwrap()
}

fn note(seed: u8) -> SignedClaim {
    signed(seed, Purpose::Note)
}

fn offer() -> SignedOffer {
    let offer = Offer {
        swaps: true,
        price: None,
    };
    offer
        .sign(&signing_key(), BlockHash::all_zeros(), &PeerId::random())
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
        OutOfBandMessage::Offer(offer()),
        OutOfBandMessage::Swap(signed(1, Purpose::Swap)),
        OutOfBandMessage::Relay(claim(1)),
        OutOfBandMessage::Declined(id(9)),
    ] {
        let mut bytes = Vec::new();
        let length = message.consensus_encode(&mut bytes).unwrap();
        assert_eq!(length, bytes.len());
        assert_eq!(deserialize::<OutOfBandMessage>(&bytes).unwrap(), message);
    }
}

#[test]
fn an_unknown_message_is_refused() {
    // The first kind nobody has given a meaning, and the last.
    for kind in [discriminants::DECLINED + 1, u8::MAX] {
        let mut bytes = vec![kind];
        bytes.extend_from_slice(&[0; 32]);
        let error = deserialize::<OutOfBandMessage>(&bytes).unwrap_err();
        assert!(error.to_string().contains("Invalid out-of-band message"));
    }
}

/// A node without the service has no notes and no payloads, and announces
/// nothing for anyone.
#[test]
fn a_node_without_the_service_answers_every_message() {
    let declined = Message::OutOfBand(OutOfBandMessage::Declined(id(1)));
    for (message, answer) in [
        (
            OutOfBandMessage::GetNotes,
            Message::OutOfBand(OutOfBandMessage::Notes(Vec::new())),
        ),
        (
            OutOfBandMessage::GetPayload {
                id: id(1),
                offset: 0,
            },
            Message::OutOfBand(OutOfBandMessage::NotFound(id(1))),
        ),
        (
            OutOfBandMessage::Swap(signed(1, Purpose::Swap)),
            declined.clone(),
        ),
        (OutOfBandMessage::Relay(claim(1)), declined),
        (OutOfBandMessage::Notes(vec![note(1)]), Message::Ack),
        (OutOfBandMessage::Inventory(vec![id(1)]), Message::Ack),
        (OutOfBandMessage::Payload(chunk(1)), Message::Ack),
        (OutOfBandMessage::NotFound(id(1)), Message::Ack),
        (OutOfBandMessage::Offer(offer()), Message::Ack),
        (OutOfBandMessage::Declined(id(1)), Message::Ack),
    ] {
        assert_eq!(message.answer_without_service(), answer, "{message:?}");
    }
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
