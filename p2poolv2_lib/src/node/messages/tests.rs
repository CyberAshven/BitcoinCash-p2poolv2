use super::*;
use crate::accounting::payout::coinbase_budget::BCH_MAX_TX_SIZE;
use crate::accounting::payout::payout_levels::MIN_PAYOUT_LEVEL;
use crate::node::messages::out_of_band::MAX_NOTES_PER_MESSAGE;
use crate::out_of_band::note::{Claim, SignedClaim};
use crate::out_of_band::shelf::{CHUNK_BYTES, Chunk};
use crate::shares::bch_coinbase::BchCoinbase;
use crate::shares::merge_mining::MergeMiningCommitment;
use crate::shares::share_block::ShareTransaction;
use crate::shares::validation::{BCH_SHARE_BODY_SIZE_LIMIT, BLOCK_TXS_SIZE_LIMIT, MAX_UNCLES};
use crate::shares::weak::{WEAK_BYTES, WEAK_CAP, WeakShare};
use crate::test_utils::TestShareBlockBuilder;
use bitcoin::consensus::encode;
use bitcoin::hashes::Hash;
use bitcoin::script::Builder;
use p2poolv2_wallet::share_owner::ShareOwner;
use std::str::FromStr;

#[test]
fn test_raw_message_roundtrip() {
    let block_hashes = vec![
        BlockHash::from_str("0000000086704a35f17580d06f76d4c02d2b1f68774800675fb45f0411205bb5")
            .unwrap(),
    ];
    let msg = Message::Inventory(InventoryMessage::BlockHashes(block_hashes.clone()));
    let raw = RawMessage::new(msg.clone());

    // Test encoding
    let mut encoded = Vec::new();
    raw.consensus_encode(&mut encoded).unwrap();

    // Test decoding
    let decoded = RawMessage::consensus_decode(&mut &encoded[..]).unwrap();

    assert_eq!(decoded.payload, msg);
    assert_eq!(decoded.payload_len, raw.payload_len);
    assert_eq!(decoded.checksum, raw.checksum);
}

#[test]
fn test_raw_message_checksum_verification() {
    let msg = Message::NotFound(GetData::Block(BlockHash::all_zeros()));
    let raw = RawMessage::new(msg);

    let mut encoded = Vec::new();
    raw.consensus_encode(&mut encoded).unwrap();

    // Corrupt the checksum. The header is now payload_len (4 bytes) followed
    // by the checksum (4 bytes), so the checksum starts at byte 4.
    encoded[4] ^= 0xFF;

    // Decoding should fail
    let result = RawMessage::consensus_decode(&mut &encoded[..]);
    assert!(result.is_err());
}

/// A raw message with a correct checksum over a valid message plus an
/// extra byte fails to decode.
#[test]
fn test_raw_message_rejects_trailing_payload_bytes() {
    let raw = RawMessage::new(Message::Ack);
    let mut encoded = Vec::new();
    raw.consensus_encode(&mut encoded).unwrap();

    encoded.push(0xff);
    let payload_len = (encoded.len() - 8) as u32;
    encoded[..4].copy_from_slice(&payload_len.to_le_bytes());
    let checksum = sha256d::Hash::hash(&encoded[8..]);
    encoded[4..8].copy_from_slice(&checksum[..4]);

    let result = RawMessage::consensus_decode(&mut &encoded[..]);
    assert!(matches!(
        result,
        Err(encode::Error::ParseFailed(
            "Trailing bytes after P2P message"
        ))
    ));
}

/// The largest legitimate message -- a full `ShareHeaders` response of
/// worst-case headers -- must fit under `MAX_P2P_MESSAGE_SIZE`, or header
/// sync would be rejected by our own codec. Worst case per header: the
/// maximum uncles, the longest address script (P2WSH) in every address
/// field, the bitcoin merkle root included, and a distinct coinbase branch of the maximum
/// length -- no two headers sharing a block template. The sender completes
/// whole heights, so a response can overshoot `MAX_HEADERS_IN_RESPONSE` by
/// up to one dense height.
#[test]
fn test_full_share_headers_response_fits_max_message_size() {
    let longest_address =
        bitcoin::Address::p2wsh(&bitcoin::ScriptBuf::new(), bitcoin::Network::Regtest);
    let mut header = TestShareBlockBuilder::new()
        .uncles(vec![BlockHash::all_zeros(); MAX_UNCLES])
        .build()
        .header;
    // Changing committed fields after the build leaves the proof unable to
    // derive the root, so the encoder includes it: the larger encoding.
    header.miner_bitcoin_address = longest_address.clone().into();
    header.donation_address = Some(longest_address.clone().into());
    header.donation = Some(u16::MAX);
    header.fee_address = Some(longest_address.into());
    header.fee = Some(u16::MAX);

    header.miner_address = ShareOwner::CashP2pkh([0x11; 20]);
    header.bch_coinbase = Some(BchCoinbase {
        prefix: vec![0xff; 88],
        merge_mining: MergeMiningCommitment::empty(),
    });

    let header_count = MAX_SHARE_HEADER_BATCH_LENGTH;
    let mut entries = Vec::with_capacity(header_count);
    for index in 0..header_count as u32 {
        let mut node = [0u8; 32];
        node[..4].copy_from_slice(&index.to_le_bytes());
        let branch =
            vec![bitcoin::TxMerkleNode::from_byte_array(node); MAX_COINBASE_MERKLE_BRANCH_LENGTH];
        entries.push((header.clone(), branch));
    }
    let message = Message::ShareHeaders(ShareHeaderBatch::from_headers_with_branches(entries));
    let encoded = encode::serialize(&message);

    assert!(
        encoded.len() < MAX_P2P_MESSAGE_SIZE,
        "a full ShareHeaders response is {} bytes, over the {} byte cap",
        encoded.len(),
        MAX_P2P_MESSAGE_SIZE
    );
}

/// The largest Bitcoin Cash share a peer may send -- a 1,000,000-byte
/// coinbase, 200 KiB of share transactions, a 32-level coinbase branch and a
/// header with every field at its largest -- fits one message.
#[test]
fn test_largest_bch_share_block_fits_max_message_size() {
    let mut share = TestShareBlockBuilder::new()
        .uncles(vec![BlockHash::all_zeros(); MAX_UNCLES])
        .build();
    share.header.miner_address = ShareOwner::CashP2pkh([0x11; 20]);
    share.header.bch_coinbase = Some(BchCoinbase {
        prefix: vec![0xff; 88],
        merge_mining: MergeMiningCommitment::empty(),
    });
    let coinbase_padding = BCH_MAX_TX_SIZE - share.bitcoin_coinbase.total_size();
    share.bitcoin_coinbase.output[0].script_pubkey =
        bitcoin::ScriptBuf::from_bytes(vec![0; coinbase_padding]);
    let mut share_transaction = share.transactions[0].0.clone();
    share_transaction.output[0].script_pubkey =
        bitcoin::ScriptBuf::from_bytes(vec![0; BLOCK_TXS_SIZE_LIMIT as usize]);
    share.transactions = vec![ShareTransaction(share_transaction)];
    share.template_merkle_branches = vec![TxMerkleNode::all_zeros(); 32];
    //* The most weak shares a share carries: `WEAK_BYTES` of them, each with
    //* a full scriptSig and a 32-level branch.
    let weak_share = WeakShare {
        header: share.header.clone(),
        coinbase_script_sig: bitcoin::ScriptBuf::from_bytes(vec![0x51; 100]),
        coinbase_value: 0,
        merkle_branch: vec![TxMerkleNode::all_zeros(); 32],
    };
    let weak_count = (WEAK_BYTES / weak_share.encoded_size()).min(WEAK_CAP);
    share.header.weak_count = weak_count as u16;
    share.weak_shares = vec![weak_share; weak_count];

    let encoded = encode::serialize(&Message::ShareBlock(share, Vec::new()));

    assert!(encoded.len() > BCH_SHARE_BODY_SIZE_LIMIT);
    assert!(
        encoded.len() < MAX_P2P_MESSAGE_SIZE,
        "the largest share is {} bytes, over the {} byte cap",
        encoded.len(),
        MAX_P2P_MESSAGE_SIZE
    );
}

#[test]
fn declared_bch_header_batch_round_trips_a_compressed_32_level_proof() {
    let mut header = TestShareBlockBuilder::new().build().header;
    header.miner_address = ShareOwner::CashP2pkh([0x11; 20]);
    header.payout_level = MIN_PAYOUT_LEVEL;
    header.bch_coinbase = Some(BchCoinbase {
        prefix: Builder::new()
            .push_int(header.bitcoin_height as i64)
            .into_bytes(),
        merge_mining: MergeMiningCommitment::empty(),
    });
    let branch = vec![TxMerkleNode::all_zeros(); 32];
    header.bitcoin_header.merkle_root =
        header.coinbase_proof.merkle_root(&header, &branch).unwrap();
    let batch = ShareHeaderBatch::from_headers_with_branches(vec![(header, branch)]);
    let decoded: ShareHeaderBatch = encode::deserialize(&encode::serialize(&batch)).unwrap();
    assert_eq!(decoded, batch);
}

#[test]
fn test_raw_message_rejects_oversized_payload_len() {
    // A malicious peer advertises a payload length larger than the maximum
    // message size. Decoding must reject it without allocating the buffer.
    let payload_len = (MAX_P2P_MESSAGE_SIZE as u32) + 1;
    let mut encoded = Vec::new();
    encoded.extend_from_slice(&payload_len.to_le_bytes());
    encoded.extend_from_slice(&[0u8; 4]); // checksum placeholder

    let result = RawMessage::consensus_decode(&mut &encoded[..]);
    assert!(result.is_err());
}

#[test]
fn test_message_not_found_roundtrip() {
    let msg = Message::NotFound(GetData::Block(BlockHash::all_zeros()));
    let mut encoded = Vec::new();
    msg.consensus_encode(&mut encoded).unwrap();

    let decoded = Message::consensus_decode(&mut &encoded[..]).unwrap();
    assert_eq!(decoded, msg);
}

#[test]
fn test_get_share_headers_v1_1_roundtrip_with_resume_point() {
    let locator = vec![
        BlockHash::from_str("0000000086704a35f17580d06f76d4c02d2b1f68774800675fb45f0411205bb5")
            .unwrap(),
        BlockHash::from_str("0000000086704a35f17580d06f76d4c02d2b1f68774800675fb45f0411205bb6")
            .unwrap(),
    ];
    let stop =
        BlockHash::from_str("0000000086704a35f17580d06f76d4c02d2b1f68774800675fb45f0411205bb7")
            .unwrap();
    let request = GetShareHeaders::new(
        locator,
        stop,
        Some(
            BlockHash::from_str("a3fbd2a0e62c42446e4e6d18dab3a479ebc84c279757450e019eafc89dfc1a62")
                .unwrap(),
        ),
    );
    let message = Message::GetShareHeaders(request);

    let mut encoded = Vec::new();
    message
        .consensus_encode_with_version(ProtocolVersion::V1_1, &mut encoded)
        .unwrap();
    let decoded =
        Message::consensus_decode_with_version(ProtocolVersion::V1_1, &mut &encoded[..]).unwrap();

    assert_eq!(decoded, message);
}

#[test]
fn test_get_share_headers_v1_1_roundtrip_without_resume_point() {
    let locator = vec![
        BlockHash::from_str("0000000086704a35f17580d06f76d4c02d2b1f68774800675fb45f0411205bb5")
            .unwrap(),
    ];
    let message =
        Message::GetShareHeaders(GetShareHeaders::new(locator, BlockHash::all_zeros(), None));

    let mut encoded = Vec::new();
    message
        .consensus_encode_with_version(ProtocolVersion::V1_1, &mut encoded)
        .unwrap();
    let decoded =
        Message::consensus_decode_with_version(ProtocolVersion::V1_1, &mut &encoded[..]).unwrap();

    assert_eq!(decoded, message);
}

/// A v0.18 server decodes exactly discriminant, locator and stop. Encoding
/// for 1.0.0 must produce those bytes and nothing else, dropping the
/// resume point the old server would not understand.
#[test]
fn test_get_share_headers_v1_0_encoding_matches_legacy_layout() {
    let locator = vec![
        BlockHash::from_str("0000000086704a35f17580d06f76d4c02d2b1f68774800675fb45f0411205bb5")
            .unwrap(),
    ];
    let stop =
        BlockHash::from_str("0000000086704a35f17580d06f76d4c02d2b1f68774800675fb45f0411205bb7")
            .unwrap();
    let request = GetShareHeaders::new(
        locator.clone(),
        stop,
        Some(
            BlockHash::from_str("a3fbd2a0e62c42446e4e6d18dab3a479ebc84c279757450e019eafc89dfc1a62")
                .unwrap(),
        ),
    );

    let mut encoded = Vec::new();
    Message::GetShareHeaders(request)
        .consensus_encode_with_version(ProtocolVersion::V1_0, &mut encoded)
        .unwrap();

    let mut legacy = Vec::new();
    message_discriminants::GET_SHARE_HEADERS
        .consensus_encode(&mut legacy)
        .unwrap();
    locator.consensus_encode(&mut legacy).unwrap();
    stop.consensus_encode(&mut legacy).unwrap();
    assert_eq!(encoded, legacy);
}

/// A request from a v0.18 peer decodes with no resume point and records
/// the 1.0.0 stream it arrived on, so the server answers the old way.
#[test]
fn test_get_share_headers_v1_0_decode_records_stream_version() {
    let locator = vec![
        BlockHash::from_str("0000000086704a35f17580d06f76d4c02d2b1f68774800675fb45f0411205bb5")
            .unwrap(),
    ];
    let stop =
        BlockHash::from_str("0000000086704a35f17580d06f76d4c02d2b1f68774800675fb45f0411205bb7")
            .unwrap();
    let mut legacy = Vec::new();
    message_discriminants::GET_SHARE_HEADERS
        .consensus_encode(&mut legacy)
        .unwrap();
    locator.consensus_encode(&mut legacy).unwrap();
    stop.consensus_encode(&mut legacy).unwrap();

    let decoded =
        Message::consensus_decode_with_version(ProtocolVersion::V1_0, &mut &legacy[..]).unwrap();

    assert_eq!(
        decoded,
        Message::GetShareHeaders(GetShareHeaders {
            locator,
            stop,
            resume_after: None,
            protocol_version: ProtocolVersion::V1_0,
        })
    );
}

#[test]
fn test_get_share_headers_v1_1_rejects_invalid_resume_presence_byte() {
    let mut encoded = Vec::new();
    message_discriminants::GET_SHARE_HEADERS
        .consensus_encode(&mut encoded)
        .unwrap();
    Vec::<BlockHash>::new()
        .consensus_encode(&mut encoded)
        .unwrap();
    BlockHash::all_zeros()
        .consensus_encode(&mut encoded)
        .unwrap();
    2u8.consensus_encode(&mut encoded).unwrap();

    let result = Message::consensus_decode_with_version(ProtocolVersion::V1_1, &mut &encoded[..]);

    assert!(result.is_err());
}

#[test]
fn test_message_get_share_blocks_roundtrip() {
    let hashes = vec![
        BlockHash::from_str("0000000086704a35f17580d06f76d4c02d2b1f68774800675fb45f0411205bb5")
            .unwrap(),
    ];
    let stop = BlockHash::all_zeros();

    let msg = Message::GetShareBlocks(hashes.clone(), stop);
    let mut encoded = Vec::new();
    msg.consensus_encode(&mut encoded).unwrap();

    let decoded = Message::consensus_decode(&mut &encoded[..]).unwrap();
    match decoded {
        Message::GetShareBlocks(decoded_hashes, decoded_stop) => {
            assert_eq!(decoded_hashes, hashes);
            assert_eq!(decoded_stop, stop);
        }
        _ => panic!("Expected GetShareBlocks variant"),
    }
}

#[test]
fn test_inventory_message_block_hashes_roundtrip() {
    let hashes = vec![
        BlockHash::from_str("0000000086704a35f17580d06f76d4c02d2b1f68774800675fb45f0411205bb5")
            .unwrap(),
        BlockHash::from_str("0000000086704a35f17580d06f76d4c02d2b1f68774800675fb45f0411205bb6")
            .unwrap(),
    ];

    let inv = InventoryMessage::BlockHashes(hashes.clone());
    let mut encoded = Vec::new();
    inv.consensus_encode(&mut encoded).unwrap();

    let decoded = InventoryMessage::consensus_decode(&mut &encoded[..]).unwrap();
    match decoded {
        InventoryMessage::BlockHashes(decoded_hashes) => {
            assert_eq!(decoded_hashes, hashes);
        }
        _ => panic!("Expected BlockHashes variant"),
    }
}

#[test]
fn test_get_data_block_roundtrip() {
    let hash =
        BlockHash::from_str("0000000086704a35f17580d06f76d4c02d2b1f68774800675fb45f0411205bb5")
            .unwrap();

    let get_data = GetData::Block(hash);
    let mut encoded = Vec::new();
    get_data.consensus_encode(&mut encoded).unwrap();

    let decoded = GetData::consensus_decode(&mut &encoded[..]).unwrap();
    assert_eq!(decoded, get_data);
}

#[test]
fn test_get_data_txid_roundtrip() {
    let txid =
        Txid::from_str("d2528fc2d7a4f95ace97860f157c895b6098667df0e43912b027cfe58edf304e").unwrap();

    let get_data = GetData::Txid(txid);
    let mut encoded = Vec::new();
    get_data.consensus_encode(&mut encoded).unwrap();

    let decoded = GetData::consensus_decode(&mut &encoded[..]).unwrap();
    assert_eq!(decoded, get_data);
}

fn weak_share_hash(index: u8) -> BlockHash {
    let mut bytes = [0u8; 32];
    bytes[0] = index;
    BlockHash::from_byte_array(bytes)
}

#[test]
fn test_weak_share_hashes_roundtrip_through_raw_message() {
    for count in [0usize, 1, 64] {
        let hashes: Vec<BlockHash> = (0..count)
            .map(|index| weak_share_hash(index as u8))
            .collect();
        let message = Message::Inventory(InventoryMessage::WeakShareHashes(hashes));
        let raw = RawMessage::new(message.clone());
        let mut encoded = Vec::new();
        raw.consensus_encode(&mut encoded).unwrap();

        let decoded = RawMessage::consensus_decode(&mut &encoded[..]).unwrap();
        assert_eq!(
            decoded.payload, message,
            "weak share inventory of {count} hashes round-trips through RawMessage"
        );
        assert_eq!(
            decoded.payload_len, raw.payload_len,
            "weak share inventory of {count} hashes keeps its payload length"
        );
        assert_eq!(
            decoded.checksum, raw.checksum,
            "weak share inventory of {count} hashes keeps its checksum"
        );
    }
}

#[test]
fn test_get_data_weak_share_roundtrip_through_raw_message() {
    let get_data = GetData::WeakShare(weak_share_hash(7));
    let message = Message::GetData(get_data);
    let raw = RawMessage::new(message.clone());
    let mut encoded = Vec::new();
    raw.consensus_encode(&mut encoded).unwrap();

    let decoded = RawMessage::consensus_decode(&mut &encoded[..]).unwrap();
    assert_eq!(
        decoded.payload, message,
        "GetData::WeakShare round-trips through RawMessage"
    );
}

#[test]
fn test_inventory_and_getdata_discriminant_3_fails_decode() {
    let encoded = [3u8];
    let inventory = InventoryMessage::consensus_decode(&mut &encoded[..]);
    assert!(inventory.is_err(), "inventory discriminant 3 fails decode");
    let get_data = GetData::consensus_decode(&mut &encoded[..]);
    assert!(get_data.is_err(), "getdata discriminant 3 fails decode");
}

#[test]
fn test_message_discriminants_unique() {
    use message_discriminants::*;
    let discriminants = [
        INVENTORY,
        NOT_FOUND,
        GET_SHARE_HEADERS,
        GET_SHARE_BLOCKS,
        SHARE_HEADERS,
        SHARE_BLOCK,
        GET_DATA,
        TRANSACTION,
        HANDSHAKE,
        ACK,
        SHARE_HEADERS_WITH_BCH,
        SHARE_BLOCK_WITH_BCH,
        WEAK_SHARE,
        SHARE_WITH_WEAK_HASHES,
        GET_CARRIED_WEAK_SHARES,
        CARRIED_WEAK_SHARES,
        SHARE_WITHOUT_PAYOUTS,
    ];

    // Check all discriminants are unique
    for i in 0..discriminants.len() {
        for j in (i + 1)..discriminants.len() {
            assert_ne!(
                discriminants[i], discriminants[j],
                "Discriminants at positions {i} and {j} are not unique"
            );
        }
    }
}

#[test]
fn test_inventory_message_serde() {
    let have_shares = vec![
        "0000000086704a35f17580d06f76d4c02d2b1f68774800675fb45f0411205bb5"
            .parse::<BlockHash>()
            .unwrap(),
        "0000000086704a35f17580d06f76d4c02d2b1f68774800675fb45f0411205bb6"
            .parse::<BlockHash>()
            .unwrap(),
        "0000000086704a35f17580d06f76d4c02d2b1f68774800675fb45f0411205bb7"
            .parse::<BlockHash>()
            .unwrap(),
    ];

    let msg = Message::Inventory(InventoryMessage::BlockHashes(have_shares.clone()));

    // Test serialization
    let mut serialized = Vec::new();
    msg.consensus_encode(&mut serialized).unwrap();

    // Test deserialization
    let deserialized = encode::deserialize::<Message>(&serialized).unwrap();

    let deserialized: Vec<BlockHash> = match deserialized {
        Message::Inventory(InventoryMessage::BlockHashes(have_shares)) => have_shares,
        _ => panic!("Expected Inventory variant"),
    };

    // Verify the deserialized message matches original
    assert_eq!(deserialized.len(), 3);
    assert!(deserialized.contains(&have_shares[0]));
    assert!(deserialized.contains(&have_shares[1]));
    assert!(deserialized.contains(&have_shares[2]));
}

#[test]
fn test_get_data_message_serde() {
    // Test BlockHash variant
    let block_msg = Message::GetData(GetData::Block(
        "0000000086704a35f17580d06f76d4c02d2b1f68774800675fb45f0411205bb5"
            .parse::<BlockHash>()
            .unwrap(),
    ));
    let mut serialized = Vec::new();
    block_msg.consensus_encode(&mut serialized).unwrap();

    // Test deserialization
    let deserialized = encode::deserialize::<Message>(&serialized).unwrap();

    match deserialized {
        Message::GetData(GetData::Block(hash)) => {
            assert_eq!(
                hash.to_string(),
                "0000000086704a35f17580d06f76d4c02d2b1f68774800675fb45f0411205bb5"
            )
        }
        _ => panic!("Expected BlockHash variant"),
    }

    // Test Txid variant
    let tx_msg = Message::GetData(GetData::Txid(
        Txid::from_str("d2528fc2d7a4f95ace97860f157c895b6098667df0e43912b027cfe58edf304e").unwrap(),
    ));
    let mut serialized = Vec::new();
    tx_msg.consensus_encode(&mut serialized).unwrap();

    let deserialized = encode::deserialize::<Message>(&serialized).unwrap();
    match deserialized {
        Message::GetData(GetData::Txid(hash)) => {
            assert_eq!(
                hash,
                Txid::from_str("d2528fc2d7a4f95ace97860f157c895b6098667df0e43912b027cfe58edf304e")
                    .unwrap()
            )
        }
        _ => panic!("Expected Txid variant"),
    }
}

#[test]
fn test_handshake_message_roundtrip() {
    let tip_hash =
        BlockHash::from_str("0000000086704a35f17580d06f76d4c02d2b1f68774800675fb45f0411205bb5")
            .unwrap();
    let handshake_data = HandshakeData {
        tip_height: 42,
        tip_hash,
        message_version: None,
    };

    let msg = Message::Handshake(handshake_data.clone());
    let mut encoded = Vec::new();
    msg.consensus_encode(&mut encoded).unwrap();

    let decoded = Message::consensus_decode(&mut &encoded[..]).unwrap();
    match decoded {
        Message::Handshake(decoded_data) => {
            assert_eq!(decoded_data.tip_height, 42);
            assert_eq!(decoded_data.tip_hash, tip_hash);
        }
        _ => panic!("Expected Handshake variant"),
    }
}

#[test]
fn test_handshake_message_fresh_node_roundtrip() {
    let handshake_data = HandshakeData {
        tip_height: 0,
        tip_hash: BlockHash::all_zeros(),
        message_version: None,
    };

    let msg = Message::Handshake(handshake_data);
    let mut encoded = Vec::new();
    msg.consensus_encode(&mut encoded).unwrap();

    let decoded = Message::consensus_decode(&mut &encoded[..]).unwrap();
    match decoded {
        Message::Handshake(decoded_data) => {
            assert_eq!(decoded_data.tip_height, 0);
            assert_eq!(decoded_data.tip_hash, BlockHash::all_zeros());
        }
        _ => panic!("Expected Handshake variant"),
    }
}

#[test]
fn test_ack_message_roundtrip() {
    let msg = Message::Ack;
    let mut encoded = Vec::new();
    msg.consensus_encode(&mut encoded).unwrap();

    let decoded = Message::consensus_decode(&mut &encoded[..]).unwrap();
    assert_eq!(decoded, Message::Ack);
}

/// Shares mined on one template share a coinbase branch, so the batch
/// carries it once.
#[test]
fn test_share_header_batch_stores_shared_branch_once() {
    let first = TestShareBlockBuilder::new().nonce(1).build().header;
    let second = TestShareBlockBuilder::new().nonce(2).build().header;
    let branch = vec![bitcoin::TxMerkleNode::from_byte_array([0x42; 32])];

    let batch = ShareHeaderBatch::from_headers_with_branches(vec![
        (first, branch.clone()),
        (second, branch.clone()),
    ]);

    assert_eq!(batch.len(), 2);
    assert_eq!(batch.branch_count(), 1);
    assert_eq!(batch.branch(0), branch.as_slice());
    assert_eq!(batch.branch(1), branch.as_slice());
}

#[test]
fn test_share_header_batch_keeps_distinct_branches_apart() {
    let first = TestShareBlockBuilder::new().nonce(1).build().header;
    let second = TestShareBlockBuilder::new().nonce(2).build().header;
    let first_branch = vec![bitcoin::TxMerkleNode::from_byte_array([0x42; 32])];
    let second_branch = vec![bitcoin::TxMerkleNode::from_byte_array([0x43; 32])];

    let batch = ShareHeaderBatch::from_headers_with_branches(vec![
        (first, first_branch.clone()),
        (second, second_branch.clone()),
    ]);

    assert_eq!(batch.branch_count(), 2);
    assert_eq!(batch.branch(0), first_branch.as_slice());
    assert_eq!(batch.branch(1), second_branch.as_slice());
}

#[test]
fn test_share_headers_message_round_trips_with_branches() {
    let first = TestShareBlockBuilder::new().nonce(1).build().header;
    let second = TestShareBlockBuilder::new().nonce(2).build().header;
    let branch = vec![
        bitcoin::TxMerkleNode::from_byte_array([0x42; 32]),
        bitcoin::TxMerkleNode::from_byte_array([0x43; 32]),
    ];
    let message = Message::ShareHeaders(ShareHeaderBatch::from_headers_with_branches(vec![
        (first, branch.clone()),
        (second, Vec::new()),
    ]));

    let decoded: Message = encode::deserialize(&encode::serialize(&message)).unwrap();

    assert_eq!(decoded, message);
}

/// Real mainnet blocks 661,647 and 661,648, as carried BCH headers.
fn carried() -> Vec<bitcoin::block::Header> {
    use crate::shares::bch_asert::tests::{MAINNET_PAIRS, header};
    vec![header(MAINNET_PAIRS[0].1), header(MAINNET_PAIRS[1].1)]
}

/// A batch carrying BCH headers uses its own discriminant and round trips
/// with them; without any it keeps the plain one, so Bitcoin bytes are
/// unchanged.
#[test]
fn test_share_headers_round_trip_with_carried_bch_headers() {
    use message_discriminants::*;
    let header = TestShareBlockBuilder::new().nonce(1).build().header;
    let plain = ShareHeaderBatch::from_headers_with_branches(vec![(header, Vec::new())]);
    let plain_bytes = encode::serialize(&Message::ShareHeaders(plain.clone()));
    assert_eq!(plain_bytes[0], SHARE_HEADERS);

    let message = Message::ShareHeaders(plain.clone().with_bch_headers(carried()));
    let bytes = encode::serialize(&message);
    assert_eq!(bytes[0], SHARE_HEADERS_WITH_BCH);
    assert_eq!(bytes.len(), plain_bytes.len() + 1 + 2 * 80);
    let decoded: Message = encode::deserialize(&bytes).unwrap();
    assert_eq!(decoded, message);
}

#[test]
fn test_share_block_round_trips_with_carried_bch_headers() {
    use message_discriminants::*;
    let block = TestShareBlockBuilder::new().nonce(1).build();
    let plain = encode::serialize(&Message::ShareBlock(block.clone(), Vec::new()));
    assert_eq!(plain[0], SHARE_BLOCK);

    let message = Message::ShareBlock(block, carried());
    let bytes = encode::serialize(&message);
    assert_eq!(bytes[0], SHARE_BLOCK_WITH_BCH);
    let decoded: Message = encode::deserialize(&bytes).unwrap();
    assert_eq!(decoded, message);
}

/// The carried-header count is checked before anything is allocated: none
/// (which a sender writes with the plain discriminant) and more than the
/// cap are both malformed.
#[test]
fn test_carried_bch_header_count_outside_one_to_the_cap_is_rejected() {
    use crate::shares::bch_carried_headers::MAX_CARRIED_BCH_HEADERS;
    use message_discriminants::*;
    for count in [0, MAX_CARRIED_BCH_HEADERS + 1] {
        let mut bytes = vec![SHARE_BLOCK_WITH_BCH];
        bytes.extend(encode::serialize(&bitcoin::VarInt::from(count)));
        bytes.extend(vec![0u8; 80 * count]);
        assert!(encode::deserialize::<Message>(&bytes).is_err(), "{count}");
    }
}

/// A Bitcoin Cash share carrying `count` weak shares.
fn share_carrying_weak_shares(count: u32) -> ShareBlock {
    let weak_shares = (0..count)
        .map(|nonce| WeakShare {
            header: TestShareBlockBuilder::new()
                .share_owner(ShareOwner::CashP2pkh([0x33; 20]))
                .nonce(nonce)
                .build()
                .header,
            coinbase_script_sig: bitcoin::ScriptBuf::from_bytes(vec![0x51; 40]),
            coinbase_value: 625_000_000,
            merkle_branch: vec![TxMerkleNode::all_zeros(); 12],
        })
        .collect();
    TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .weak_shares(weak_shares)
        .build()
}

/// A share relayed with weak hashes round-trips, with and without carried
/// Bitcoin Cash headers, and lists its weak shares by proof-of-work hash in
/// the order carried: 32 bytes each instead of the whole weak share. Filled
/// in that order it is the share again.
#[test]
fn test_share_with_weak_hashes_round_trips_and_lists_weak_shares_by_hash() {
    use message_discriminants::*;
    let share = share_carrying_weak_shares(3);
    let relayed = ShareWithWeakHashes::new(share.clone());
    assert_eq!(
        relayed.weak_hashes(),
        share
            .weak_shares
            .iter()
            .map(WeakShare::pow_hash)
            .collect::<Vec<_>>()
    );
    assert!(relayed.share_block().weak_shares.is_empty());

    for bch_headers in [Vec::new(), carried()] {
        let message = Message::ShareWithWeakHashes(relayed.clone(), bch_headers.clone());
        let bytes = encode::serialize(&message);
        assert_eq!(bytes[0], SHARE_WITH_WEAK_HASHES);
        assert_eq!(bytes.len(), message.encoded_size());
        let decoded: Message = encode::deserialize(&bytes).unwrap();
        assert_eq!(decoded, message);

        //* Besides the hashes, the message keeps the share's empty weak list,
        //* the byte saying its weak shares are left out and an empty prefilled
        //* list (a byte each) and always writes the header count, which a
        //* whole share without carried headers leaves out (one more).
        let overhead = if bch_headers.is_empty() { 4 } else { 3 };
        let whole = Message::ShareBlock(share.clone(), bch_headers);
        let weak_bytes: usize = share.weak_shares.iter().map(WeakShare::encoded_size).sum();
        assert_eq!(
            whole.encoded_size() - message.encoded_size(),
            weak_bytes - 3 * 32 - overhead,
            "the share message is smaller by the weak shares less their hashes"
        );
    }
    assert_eq!(relayed.with_weak_shares(share.weak_shares.clone()), share);
}

/// A share relayed without payouts round-trips, with and without carried
/// Bitcoin Cash headers. It lists its weak shares by proof-of-work hash in
/// the order carried, 32 bytes each instead of the whole weak share, and
/// keeps its coinbase's input and the outputs' total but no output. With
/// its coinbase and weak shares put back it is the share again.
#[test]
fn test_share_without_payouts_round_trips_and_leaves_out_outputs_and_weak_shares() {
    use message_discriminants::*;
    let share = share_carrying_weak_shares(3);
    let outputs = &share.bitcoin_coinbase.output;
    assert!(!outputs.is_empty());
    let output_total: u64 = outputs.iter().map(|output| output.value.to_sat()).sum();
    let relayed = ShareWithoutPayouts::new(ShareWithWeakHashes::new(share.clone()));
    assert_eq!(relayed.coinbase_value(), output_total);
    let sent_coinbase = &relayed.share_block().bitcoin_coinbase;
    assert!(sent_coinbase.output.is_empty());
    assert_eq!(sent_coinbase.input, share.bitcoin_coinbase.input);
    assert!(relayed.share_block().weak_shares.is_empty());

    for bch_headers in [Vec::new(), carried()] {
        let message = Message::ShareWithoutPayouts(relayed.clone(), bch_headers.clone());
        let bytes = encode::serialize(&message);
        assert_eq!(bytes[0], SHARE_WITHOUT_PAYOUTS);
        assert_eq!(bytes.len(), message.encoded_size());
        let decoded: Message = encode::deserialize(&bytes).unwrap();
        assert_eq!(decoded, message);

        //* Besides the hashes, the message keeps the share's empty weak list,
        //* the byte saying its weak shares are left out and an empty
        //* prefilled list (a byte each) and the outputs' total (8 bytes), and
        //* always writes the header count, which a whole share without
        //* carried headers leaves out (one more).
        let overhead = if bch_headers.is_empty() { 12 } else { 11 };
        let whole = Message::ShareBlock(share.clone(), bch_headers);
        let weak_bytes: usize = share.weak_shares.iter().map(WeakShare::encoded_size).sum();
        let output_bytes: usize = outputs
            .iter()
            .map(|output| encode::serialize(output).len())
            .sum();
        assert_eq!(
            whole.encoded_size() - message.encoded_size(),
            weak_bytes - 3 * 32 + output_bytes - overhead,
            "the message is smaller by the outputs and the weak shares less their hashes"
        );
    }
    let filled = relayed
        .with_coinbase(share.bitcoin_coinbase.clone())
        .with_weak_shares(share.weak_shares.clone());
    assert_eq!(filled, share);
}

/// Malformed shares without payouts are refused at decode: one carrying
/// weak shares whole besides its hashes, one listing more hashes or
/// prefilling more weak shares than a share may carry, one whose coinbase
/// still carries outputs, which no sender leaves in, and a Bitcoin share.
#[test]
fn test_share_without_payouts_decode_refuses_malformed_shares() {
    use message_discriminants::*;
    let value = encode::serialize(&625_000_000u64);
    let without_outputs = |mut share: ShareBlock| {
        share.bitcoin_coinbase.output.clear();
        share
    };
    let mut bytes = vec![SHARE_WITHOUT_PAYOUTS, 0];
    bytes.extend(encode::serialize(&without_outputs(
        share_carrying_weak_shares(1),
    )));
    bytes.extend(encode::serialize(&VarInt::from(0usize)));
    bytes.extend(encode::serialize(&VarInt::from(0usize)));
    bytes.extend(&value);
    assert!(encode::deserialize::<Message>(&bytes).is_err());

    let mut bytes = vec![SHARE_WITHOUT_PAYOUTS, 0];
    bytes.extend(encode::serialize(&without_outputs(
        share_carrying_weak_shares(0),
    )));
    bytes.extend(encode::serialize(&VarInt::from(WEAK_CAP + 1)));
    bytes.extend(vec![0u8; 32 * (WEAK_CAP + 1)]);
    assert!(encode::deserialize::<Message>(&bytes).is_err());

    //* More prefilled weak shares than a share may carry are refused
    //* before any is read.
    let mut bytes = vec![SHARE_WITHOUT_PAYOUTS, 0];
    bytes.extend(encode::serialize(&without_outputs(
        share_carrying_weak_shares(0),
    )));
    bytes.extend(encode::serialize(&VarInt::from(0usize)));
    bytes.extend(encode::serialize(&VarInt::from(WEAK_CAP + 1)));
    assert!(matches!(
        encode::deserialize::<Message>(&bytes),
        Err(encode::Error::ParseFailed(_))
    ));

    //* The same share decodes once its coinbase outputs are left out.
    let encode_with_coinbase = |share: ShareBlock| {
        let mut bytes = vec![SHARE_WITHOUT_PAYOUTS, 0];
        bytes.extend(encode::serialize(&share));
        bytes.extend(encode::serialize(&VarInt::from(0usize)));
        bytes.extend(encode::serialize(&VarInt::from(0usize)));
        bytes.extend(&value);
        bytes
    };
    let with_outputs = share_carrying_weak_shares(0);
    assert!(matches!(
        encode::deserialize::<Message>(&encode_with_coinbase(with_outputs.clone())),
        Err(encode::Error::ParseFailed(_))
    ));
    assert!(
        encode::deserialize::<Message>(&encode_with_coinbase(without_outputs(with_outputs)))
            .is_ok()
    );

    let bitcoin_share = without_outputs(TestShareBlockBuilder::new().build());
    assert!(matches!(
        encode::deserialize::<Message>(&encode_with_coinbase(bitcoin_share)),
        Err(encode::Error::ParseFailed(_))
    ));
}

/// A share without payouts round-trips with prefilled weak shares, which
/// go whole beside the full list in the order carried; filled, it is the
/// share again.
#[test]
fn test_share_without_payouts_round_trips_with_prefilled_weak_shares() {
    let share = share_carrying_weak_shares(3);
    let young = [
        share.weak_shares[0].pow_hash(),
        share.weak_shares[2].pow_hash(),
    ];
    let relayed = ShareWithoutPayouts::new(ShareWithWeakHashes::prefilling(
        share.clone(),
        |weak_share| young.contains(&weak_share.pow_hash()),
    ));
    assert_eq!(
        relayed.prefilled(),
        [share.weak_shares[0].clone(), share.weak_shares[2].clone()]
    );

    let message = Message::ShareWithoutPayouts(relayed.clone(), Vec::new());
    let decoded: Message = encode::deserialize(&encode::serialize(&message)).unwrap();
    assert_eq!(decoded, message);
    let listed_only = Message::ShareWithoutPayouts(
        ShareWithoutPayouts::new(ShareWithWeakHashes::new(share.clone())),
        Vec::new(),
    );
    assert_eq!(
        message.encoded_size() - listed_only.encoded_size(),
        share.weak_shares[0].encoded_size() + share.weak_shares[2].encoded_size()
    );
    let filled = relayed
        .with_coinbase(share.bitcoin_coinbase.clone())
        .with_weak_shares(share.weak_shares.clone());
    assert_eq!(filled, share);
}

/// The request for carried weak shares and its answer round-trip through
/// `RawMessage`, and neither may name more than a share carries.
#[test]
fn test_carried_weak_shares_request_and_answer_round_trip() {
    use message_discriminants::*;
    let share = share_carrying_weak_shares(2);
    let share_hash = share.block_hash();
    for message in [
        Message::GetCarriedWeakShares(
            share_hash,
            share.weak_shares.iter().map(WeakShare::pow_hash).collect(),
        ),
        Message::CarriedWeakShares(share_hash, share.weak_shares.clone()),
        Message::CarriedWeakShares(share_hash, Vec::new()),
    ] {
        let raw = RawMessage::new(message.clone());
        let mut encoded = Vec::new();
        raw.consensus_encode(&mut encoded).unwrap();
        let decoded = RawMessage::consensus_decode(&mut &encoded[..]).unwrap();
        assert_eq!(decoded.payload, message);
    }

    for discriminant in [GET_CARRIED_WEAK_SHARES, CARRIED_WEAK_SHARES] {
        let mut bytes = vec![discriminant];
        bytes.extend(encode::serialize(&share_hash));
        bytes.extend(encode::serialize(&VarInt::from(WEAK_CAP + 1)));
        bytes.extend(vec![0u8; 32 * (WEAK_CAP + 1)]);
        assert!(
            encode::deserialize::<Message>(&bytes).is_err(),
            "discriminant {discriminant}"
        );
    }
}

/// A header naming a branch the batch does not carry is a malformed
/// message, rejected at decode so a decoded batch always resolves.
#[test]
fn test_share_header_batch_decode_rejects_branch_index_outside_table() {
    let header = TestShareBlockBuilder::new().build().header;
    let mut bytes = Vec::new();
    VarInt::from(0usize).consensus_encode(&mut bytes).unwrap();
    VarInt::from(1usize).consensus_encode(&mut bytes).unwrap();
    header.consensus_encode(&mut bytes).unwrap();
    0u16.consensus_encode(&mut bytes).unwrap();

    let result: Result<ShareHeaderBatch, _> = encode::deserialize(&bytes);

    assert!(result.is_err());
}

/// A branch table longer than any legitimate response is rejected before
/// it is read: empty branches cost one byte each on the wire but a `Vec`
/// each in memory, so a bounded message could otherwise allocate tens of
/// megabytes.
#[test]
fn test_share_header_batch_decode_rejects_branch_table_over_limit() {
    let mut bytes = Vec::new();
    VarInt::from(MAX_SHARE_HEADER_BATCH_LENGTH + 1)
        .consensus_encode(&mut bytes)
        .unwrap();
    bytes.resize(bytes.len() + MAX_SHARE_HEADER_BATCH_LENGTH + 1, 0);
    VarInt::from(0usize).consensus_encode(&mut bytes).unwrap();

    let result: Result<ShareHeaderBatch, _> = encode::deserialize(&bytes);

    assert!(result.is_err());
}

#[test]
fn test_share_header_batch_decode_accepts_branch_table_at_limit() {
    let mut bytes = Vec::new();
    VarInt::from(MAX_SHARE_HEADER_BATCH_LENGTH)
        .consensus_encode(&mut bytes)
        .unwrap();
    bytes.resize(bytes.len() + MAX_SHARE_HEADER_BATCH_LENGTH, 0);
    VarInt::from(0usize).consensus_encode(&mut bytes).unwrap();

    let result: Result<ShareHeaderBatch, _> = encode::deserialize(&bytes);

    assert!(result.is_ok());
}

/// A header whose proof derives its bitcoin merkle root travels without
/// it, and the receiver restores it exactly.
#[test]
fn test_share_header_batch_omits_derivable_bitcoin_merkle_root() {
    let header = TestShareBlockBuilder::new()
        .prev_share_blockhash(
            "0000000086704a35f17580d06f76d4c02d2b1f68774800675fb45f0411205bb5".to_string(),
        )
        .build()
        .header;
    let derivable = ShareHeaderBatch::from_headers_with_branches(vec![(header.clone(), vec![])]);
    let underivable = ShareHeaderBatch::from_headers_with_branches(vec![(
        header.clone(),
        vec![bitcoin::TxMerkleNode::from_byte_array([0x42; 32])],
    )]);

    let derivable_bytes = encode::serialize(&derivable);
    let underivable_bytes = encode::serialize(&underivable);

    // The underivable batch carries one more branch node and the root.
    assert_eq!(underivable_bytes.len() - derivable_bytes.len(), 32 + 32);
    let decoded: ShareHeaderBatch = encode::deserialize(&derivable_bytes).unwrap();
    assert_eq!(decoded.headers(), [header].as_slice());
}

/// A sender that leaves the root out under a forged proof makes the
/// receiver derive a different root, so the bitcoin header the receiver
/// sees is not the one the proof of work was done on.
#[test]
fn test_share_header_batch_forged_proof_derives_a_different_root() {
    let original = TestShareBlockBuilder::new()
        .prev_share_blockhash(
            "0000000086704a35f17580d06f76d4c02d2b1f68774800675fb45f0411205bb5".to_string(),
        )
        .build()
        .header;
    let mut forged = original.clone();
    forged.coinbase_proof.midstate[0] ^= 1;

    let mut bytes = Vec::new();
    VarInt::from(1usize).consensus_encode(&mut bytes).unwrap();
    VarInt::from(0usize).consensus_encode(&mut bytes).unwrap();
    VarInt::from(1usize).consensus_encode(&mut bytes).unwrap();
    0u16.consensus_encode(&mut bytes).unwrap();
    false.consensus_encode(&mut bytes).unwrap();
    forged.consensus_encode_with(&mut bytes, false).unwrap();

    let decoded: ShareHeaderBatch = encode::deserialize(&bytes).unwrap();

    let decoded_header = &decoded.headers()[0];
    assert_ne!(
        decoded_header.bitcoin_header.merkle_root,
        original.bitcoin_header.merkle_root
    );
    assert_ne!(
        decoded_header.bitcoin_header.block_hash(),
        original.bitcoin_header.block_hash()
    );
}

/// The wire test vectors of `docs/porting/spec/02-wire-messages.md`
/// section 11, as published for porters. Each `wire_vector_` test builds its
/// message from the file's inputs, frames it through `RawMessage`, checks the
/// frame against the file's `frame_hex` and decodes the frame back. Each
/// `wire_vector_must_fail_` test decodes the file's bytes and checks the
/// refusal and its reason.
const WIRE_VECTORS: &str = include_str!("../../../../docs/porting/vectors/wire.json");

/// The hash `name` of the file's inputs, in display order.
fn wire_input(name: &str) -> String {
    let vectors: serde_json::Value = serde_json::from_str(WIRE_VECTORS).unwrap();
    vectors["inputs"][name].as_str().unwrap().to_string()
}

/// Check the frame `name` both ways: `message` is framed as the file says,
/// and the file's frame holds `message`.
fn check_frame(name: &str, message: Message) {
    let vectors: serde_json::Value = serde_json::from_str(WIRE_VECTORS).unwrap();
    let expected = vectors["frames"][name]["frame_hex"].as_str().unwrap();
    let mut frame = Vec::new();
    RawMessage::new(message.clone())
        .consensus_encode(&mut frame)
        .unwrap();
    assert_eq!(expected, hex::encode(&frame));

    let frame = hex::decode(expected).unwrap();
    let decoded = RawMessage::consensus_decode(&mut &frame[..]).unwrap();
    assert_eq!(decoded.payload, message);
}

/// Check that decoding the message payload `name` of `must_fail` fails with
/// the error text `refusal`, and return its bytes.
fn check_refused_payload(name: &str, refusal: &str) -> Vec<u8> {
    let vectors: serde_json::Value = serde_json::from_str(WIRE_VECTORS).unwrap();
    let vector = &vectors["must_fail"][name];
    assert_eq!(vector["input"], "payload");
    let mut bytes = hex::decode(vector["hex"].as_str().unwrap()).unwrap();
    bytes.resize(
        bytes.len() + vector["zero_bytes_after"].as_u64().unwrap() as usize,
        0,
    );
    match Message::consensus_decode(&mut &bytes[..]) {
        Err(encode::Error::ParseFailed(text)) => assert_eq!(text, refusal),
        other => panic!("{name}: expected a refusal, got {other:?}"),
    }
    bytes
}

#[test]
fn wire_vector_inventory_share_hashes_h5() {
    let vectors: serde_json::Value = serde_json::from_str(WIRE_VECTORS).unwrap();
    let vector = &vectors["frames"]["inventory_share_hashes_h5"];
    let share_hash = BlockHash::from_str(vectors["inputs"]["H5"].as_str().unwrap()).unwrap();
    let message = Message::Inventory(InventoryMessage::BlockHashes(vec![share_hash]));

    let mut frame = Vec::new();
    RawMessage::new(message.clone())
        .consensus_encode(&mut frame)
        .unwrap();
    assert_eq!(vector["frame_hex"], hex::encode(&frame));

    let frame = hex::decode(vector["frame_hex"].as_str().unwrap()).unwrap();
    let decoded = RawMessage::consensus_decode(&mut &frame[..]).unwrap();
    assert_eq!(decoded.payload, message);
}

#[test]
fn wire_vector_not_found_share_zero() {
    let vectors: serde_json::Value = serde_json::from_str(WIRE_VECTORS).unwrap();
    let vector = &vectors["frames"]["not_found_share_zero"];
    let share_hash = BlockHash::from_str(vectors["inputs"]["Z"].as_str().unwrap()).unwrap();
    let message = Message::NotFound(GetData::Block(share_hash));

    let mut frame = Vec::new();
    RawMessage::new(message.clone())
        .consensus_encode(&mut frame)
        .unwrap();
    assert_eq!(vector["frame_hex"], hex::encode(&frame));

    let frame = hex::decode(vector["frame_hex"].as_str().unwrap()).unwrap();
    let decoded = RawMessage::consensus_decode(&mut &frame[..]).unwrap();
    assert_eq!(decoded.payload, message);
}

#[test]
fn wire_vector_get_share_headers_v1_1_with_resume() {
    let vectors: serde_json::Value = serde_json::from_str(WIRE_VECTORS).unwrap();
    let vector = &vectors["frames"]["get_share_headers_v1_1_with_resume"];
    let inputs = &vectors["inputs"];
    let locator = vec![
        BlockHash::from_str(inputs["H5"].as_str().unwrap()).unwrap(),
        BlockHash::from_str(inputs["H6"].as_str().unwrap()).unwrap(),
    ];
    let stop = BlockHash::from_str(inputs["H7"].as_str().unwrap()).unwrap();
    let resume = BlockHash::from_str(inputs["R"].as_str().unwrap()).unwrap();
    let message = Message::GetShareHeaders(GetShareHeaders::new(locator, stop, Some(resume)));

    let mut frame = Vec::new();
    RawMessage::new_with_version(ProtocolVersion::V1_1, message.clone())
        .consensus_encode(&mut frame)
        .unwrap();
    assert_eq!(vector["frame_hex"], hex::encode(&frame));

    let frame = hex::decode(vector["frame_hex"].as_str().unwrap()).unwrap();
    let decoded = RawMessage::consensus_decode(&mut &frame[..]).unwrap();
    assert_eq!(decoded.payload, message);
}

#[test]
fn wire_vector_get_share_headers_v1_1_without_resume() {
    let vectors: serde_json::Value = serde_json::from_str(WIRE_VECTORS).unwrap();
    let vector = &vectors["frames"]["get_share_headers_v1_1_without_resume"];
    let inputs = &vectors["inputs"];
    let locator = vec![BlockHash::from_str(inputs["H5"].as_str().unwrap()).unwrap()];
    let stop = BlockHash::from_str(inputs["Z"].as_str().unwrap()).unwrap();
    let message = Message::GetShareHeaders(GetShareHeaders::new(locator, stop, None));

    let mut frame = Vec::new();
    RawMessage::new_with_version(ProtocolVersion::V1_1, message.clone())
        .consensus_encode(&mut frame)
        .unwrap();
    assert_eq!(vector["frame_hex"], hex::encode(&frame));

    let frame = hex::decode(vector["frame_hex"].as_str().unwrap()).unwrap();
    let decoded = RawMessage::consensus_decode(&mut &frame[..]).unwrap();
    assert_eq!(decoded.payload, message);
}

/// The 1.0.0 layout leaves the resume point out, so the frame decodes with
/// none even though the request had one.
#[test]
fn wire_vector_get_share_headers_v1_0_bitcoin_only() {
    let vectors: serde_json::Value = serde_json::from_str(WIRE_VECTORS).unwrap();
    let vector = &vectors["frames"]["get_share_headers_v1_0_bitcoin_only"];
    let inputs = &vectors["inputs"];
    let locator = vec![BlockHash::from_str(inputs["H5"].as_str().unwrap()).unwrap()];
    let stop = BlockHash::from_str(inputs["H7"].as_str().unwrap()).unwrap();
    let resume = BlockHash::from_str(inputs["R"].as_str().unwrap()).unwrap();
    let message =
        Message::GetShareHeaders(GetShareHeaders::new(locator.clone(), stop, Some(resume)));

    let mut frame = Vec::new();
    RawMessage::new_with_version(ProtocolVersion::V1_0, message)
        .consensus_encode(&mut frame)
        .unwrap();
    assert_eq!(vector["frame_hex"], hex::encode(&frame));

    let frame = hex::decode(vector["frame_hex"].as_str().unwrap()).unwrap();
    let decoded =
        Message::consensus_decode_with_version(ProtocolVersion::V1_0, &mut &frame[8..]).unwrap();
    assert_eq!(
        decoded,
        Message::GetShareHeaders(GetShareHeaders {
            locator,
            stop,
            resume_after: None,
            protocol_version: ProtocolVersion::V1_0,
        })
    );
}

#[test]
fn wire_vector_get_share_blocks_h5_stop_zero() {
    let vectors: serde_json::Value = serde_json::from_str(WIRE_VECTORS).unwrap();
    let vector = &vectors["frames"]["get_share_blocks_h5_stop_zero"];
    let inputs = &vectors["inputs"];
    let share_hash = BlockHash::from_str(inputs["H5"].as_str().unwrap()).unwrap();
    let stop = BlockHash::from_str(inputs["Z"].as_str().unwrap()).unwrap();
    let message = Message::GetShareBlocks(vec![share_hash], stop);

    let mut frame = Vec::new();
    RawMessage::new(message.clone())
        .consensus_encode(&mut frame)
        .unwrap();
    assert_eq!(vector["frame_hex"], hex::encode(&frame));

    let frame = hex::decode(vector["frame_hex"].as_str().unwrap()).unwrap();
    let decoded = RawMessage::consensus_decode(&mut &frame[..]).unwrap();
    assert_eq!(decoded.payload, message);
}

#[test]
fn wire_vector_get_data_share_h5() {
    let vectors: serde_json::Value = serde_json::from_str(WIRE_VECTORS).unwrap();
    let vector = &vectors["frames"]["get_data_share_h5"];
    let share_hash = BlockHash::from_str(vectors["inputs"]["H5"].as_str().unwrap()).unwrap();
    let message = Message::GetData(GetData::Block(share_hash));

    let mut frame = Vec::new();
    RawMessage::new(message.clone())
        .consensus_encode(&mut frame)
        .unwrap();
    assert_eq!(vector["frame_hex"], hex::encode(&frame));

    let frame = hex::decode(vector["frame_hex"].as_str().unwrap()).unwrap();
    let decoded = RawMessage::consensus_decode(&mut &frame[..]).unwrap();
    assert_eq!(decoded.payload, message);
}

#[test]
fn wire_vector_get_data_txid_t() {
    let vectors: serde_json::Value = serde_json::from_str(WIRE_VECTORS).unwrap();
    let vector = &vectors["frames"]["get_data_txid_t"];
    let txid = Txid::from_str(vectors["inputs"]["T"].as_str().unwrap()).unwrap();
    let message = Message::GetData(GetData::Txid(txid));

    let mut frame = Vec::new();
    RawMessage::new(message.clone())
        .consensus_encode(&mut frame)
        .unwrap();
    assert_eq!(vector["frame_hex"], hex::encode(&frame));

    let frame = hex::decode(vector["frame_hex"].as_str().unwrap()).unwrap();
    let decoded = RawMessage::consensus_decode(&mut &frame[..]).unwrap();
    assert_eq!(decoded.payload, message);
}

/// `W7` is written in display order, so its first internal byte is 7.
#[test]
fn wire_vector_get_data_weak_share_w7() {
    let vectors: serde_json::Value = serde_json::from_str(WIRE_VECTORS).unwrap();
    let vector = &vectors["frames"]["get_data_weak_share_w7"];
    let weak_share_hash = BlockHash::from_str(vectors["inputs"]["W7"].as_str().unwrap()).unwrap();
    assert_eq!(weak_share_hash.to_byte_array()[0], 7);
    let message = Message::GetData(GetData::WeakShare(weak_share_hash));

    let mut frame = Vec::new();
    RawMessage::new(message.clone())
        .consensus_encode(&mut frame)
        .unwrap();
    assert_eq!(vector["frame_hex"], hex::encode(&frame));

    let frame = hex::decode(vector["frame_hex"].as_str().unwrap()).unwrap();
    let decoded = RawMessage::consensus_decode(&mut &frame[..]).unwrap();
    assert_eq!(decoded.payload, message);
}

#[test]
fn wire_vector_inventory_weak_share_hashes_none() {
    let vectors: serde_json::Value = serde_json::from_str(WIRE_VECTORS).unwrap();
    let vector = &vectors["frames"]["inventory_weak_share_hashes_none"];
    let message = Message::Inventory(InventoryMessage::WeakShareHashes(Vec::new()));

    let mut frame = Vec::new();
    RawMessage::new(message.clone())
        .consensus_encode(&mut frame)
        .unwrap();
    assert_eq!(vector["frame_hex"], hex::encode(&frame));

    let frame = hex::decode(vector["frame_hex"].as_str().unwrap()).unwrap();
    let decoded = RawMessage::consensus_decode(&mut &frame[..]).unwrap();
    assert_eq!(decoded.payload, message);
}

#[test]
fn wire_vector_inventory_weak_share_hashes_zero_hash() {
    let vectors: serde_json::Value = serde_json::from_str(WIRE_VECTORS).unwrap();
    let vector = &vectors["frames"]["inventory_weak_share_hashes_zero_hash"];
    let weak_share_hash = BlockHash::from_str(vectors["inputs"]["Z"].as_str().unwrap()).unwrap();
    let message = Message::Inventory(InventoryMessage::WeakShareHashes(vec![weak_share_hash]));

    let mut frame = Vec::new();
    RawMessage::new(message.clone())
        .consensus_encode(&mut frame)
        .unwrap();
    assert_eq!(vector["frame_hex"], hex::encode(&frame));

    let frame = hex::decode(vector["frame_hex"].as_str().unwrap()).unwrap();
    let decoded = RawMessage::consensus_decode(&mut &frame[..]).unwrap();
    assert_eq!(decoded.payload, message);
}

#[test]
fn wire_vector_handshake_height_42_tip_h5() {
    let vectors: serde_json::Value = serde_json::from_str(WIRE_VECTORS).unwrap();
    let vector = &vectors["frames"]["handshake_height_42_tip_h5"];
    let tip_hash = BlockHash::from_str(vectors["inputs"]["H5"].as_str().unwrap()).unwrap();
    let message = Message::Handshake(HandshakeData {
        tip_height: 42,
        tip_hash,
        message_version: None,
    });

    let mut frame = Vec::new();
    RawMessage::new(message.clone())
        .consensus_encode(&mut frame)
        .unwrap();
    assert_eq!(vector["frame_hex"], hex::encode(&frame));

    let frame = hex::decode(vector["frame_hex"].as_str().unwrap()).unwrap();
    let decoded = RawMessage::consensus_decode(&mut &frame[..]).unwrap();
    assert_eq!(decoded.payload, message);
}

#[test]
fn wire_vector_handshake_height_0_tip_zero() {
    let vectors: serde_json::Value = serde_json::from_str(WIRE_VECTORS).unwrap();
    let vector = &vectors["frames"]["handshake_height_0_tip_zero"];
    let tip_hash = BlockHash::from_str(vectors["inputs"]["Z"].as_str().unwrap()).unwrap();
    let message = Message::Handshake(HandshakeData {
        tip_height: 0,
        tip_hash,
        message_version: None,
    });

    let mut frame = Vec::new();
    RawMessage::new(message.clone())
        .consensus_encode(&mut frame)
        .unwrap();
    assert_eq!(vector["frame_hex"], hex::encode(&frame));

    let frame = hex::decode(vector["frame_hex"].as_str().unwrap()).unwrap();
    let decoded = RawMessage::consensus_decode(&mut &frame[..]).unwrap();
    assert_eq!(decoded.payload, message);
}

/// The handshake with a message version (`HANDSHAKE_WITH_MESSAGE_VERSION`,
/// type 17), here the version a node without the out-of-band messages sends.
#[test]
fn wire_vector_handshake_message_version_1_height_42_tip_h5() {
    let vectors: serde_json::Value = serde_json::from_str(WIRE_VECTORS).unwrap();
    let vector = &vectors["frames"]["handshake_message_version_1_height_42_tip_h5"];
    let tip_hash = BlockHash::from_str(vectors["inputs"]["H5"].as_str().unwrap()).unwrap();
    let message = Message::Handshake(HandshakeData {
        tip_height: 42,
        tip_hash,
        message_version: Some(1),
    });

    let mut frame = Vec::new();
    RawMessage::new(message.clone())
        .consensus_encode(&mut frame)
        .unwrap();
    assert_eq!(vector["frame_hex"], hex::encode(&frame));

    let frame = hex::decode(vector["frame_hex"].as_str().unwrap()).unwrap();
    let decoded = RawMessage::consensus_decode(&mut &frame[..]).unwrap();
    assert_eq!(decoded.payload, message);
}

/// What a node whose out-of-band claims name no share chain sends.
#[test]
fn wire_vector_handshake_message_version_2_height_42_tip_h5() {
    check_frame(
        "handshake_message_version_2_height_42_tip_h5",
        Message::Handshake(HandshakeData {
            tip_height: 42,
            tip_hash: BlockHash::from_str(&wire_input("H5")).unwrap(),
            message_version: Some(2),
        }),
    );
}

/// What a Bitcoin Cash node sends: its handshake with
/// `BCH_MESSAGE_VERSION`.
#[test]
fn wire_vector_handshake_message_version_3_height_42_tip_h5() {
    assert_eq!(BCH_MESSAGE_VERSION, 3);
    check_frame(
        "handshake_message_version_3_height_42_tip_h5",
        Message::Handshake(HandshakeData {
            tip_height: 42,
            tip_hash: BlockHash::from_str(&wire_input("H5")).unwrap(),
            message_version: Some(BCH_MESSAGE_VERSION),
        }),
    );
}

#[test]
fn wire_vector_out_of_band_get_notes() {
    check_frame(
        "out_of_band_get_notes",
        Message::OutOfBand(OutOfBandMessage::GetNotes),
    );
}

#[test]
fn wire_vector_out_of_band_notes_none() {
    check_frame(
        "out_of_band_notes_none",
        Message::OutOfBand(OutOfBandMessage::Notes(Vec::new())),
    );
}

/// What `out_of_band.json` has encoded under `list` and `name`, which its
/// own tests check field by field.
fn out_of_band_vector<T: bitcoin::consensus::Decodable>(list: &str, name: &str) -> T {
    let vectors: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../docs/porting/vectors/out_of_band.json"
    ))
    .unwrap();
    let encoded = vectors[list][name]["encoded"].as_str().unwrap();
    bitcoin::consensus::encode::deserialize_hex(encoded).unwrap()
}

#[test]
fn wire_vector_out_of_band_notes_one() {
    let note = out_of_band_vector("claims", "chipnet_note");
    check_frame(
        "out_of_band_notes_one",
        Message::OutOfBand(OutOfBandMessage::Notes(vec![note])),
    );
}

#[test]
fn wire_vector_out_of_band_offer() {
    let offer = out_of_band_vector("offers", "mainnet_offer_for_miners_and_for_pay");
    check_frame(
        "out_of_band_offer",
        Message::OutOfBand(OutOfBandMessage::Offer(offer)),
    );
}

/// The request is the claim `chipnet_request`, and the paid one the same
/// claim without its first two bytes, signature and key hash.
#[test]
fn wire_vector_out_of_band_swap() {
    let request: SignedClaim = out_of_band_vector("claims", "chipnet_request");
    check_frame(
        "out_of_band_relay_t",
        Message::OutOfBand(OutOfBandMessage::Relay(request.claim)),
    );
    check_frame(
        "out_of_band_swap",
        Message::OutOfBand(OutOfBandMessage::Swap(request)),
    );
}

#[test]
fn wire_vector_out_of_band_relay_t() {
    check_frame(
        "out_of_band_relay_t",
        Message::OutOfBand(OutOfBandMessage::Relay(Claim {
            id: Txid::from_str(&wire_input("T")).unwrap(),
            fee: 1_904_695,
            size: 974_144,
            expiry: 332_600,
        })),
    );
}

#[test]
fn wire_vector_out_of_band_declined_t() {
    check_frame(
        "out_of_band_declined_t",
        Message::OutOfBand(OutOfBandMessage::Declined(
            Txid::from_str(&wire_input("T")).unwrap(),
        )),
    );
}

#[test]
fn wire_vector_out_of_band_inventory_t() {
    check_frame(
        "out_of_band_inventory_t",
        Message::OutOfBand(OutOfBandMessage::Inventory(vec![
            Txid::from_str(&wire_input("T")).unwrap(),
        ])),
    );
}

#[test]
fn wire_vector_out_of_band_get_payload_t_offset_262144() {
    check_frame(
        "out_of_band_get_payload_t_offset_262144",
        Message::OutOfBand(OutOfBandMessage::GetPayload {
            id: Txid::from_str(&wire_input("T")).unwrap(),
            offset: 262_144,
        }),
    );
}

#[test]
fn wire_vector_out_of_band_payload_t_offset_262144() {
    check_frame(
        "out_of_band_payload_t_offset_262144",
        Message::OutOfBand(OutOfBandMessage::Payload(Chunk {
            id: Txid::from_str(&wire_input("T")).unwrap(),
            size: 262_149,
            offset: 262_144,
            bytes: vec![1, 2, 3, 4, 5],
        })),
    );
}

#[test]
fn wire_vector_out_of_band_not_found_t() {
    check_frame(
        "out_of_band_not_found_t",
        Message::OutOfBand(OutOfBandMessage::NotFound(
            Txid::from_str(&wire_input("T")).unwrap(),
        )),
    );
}

#[test]
fn wire_vector_ack() {
    let vectors: serde_json::Value = serde_json::from_str(WIRE_VECTORS).unwrap();
    let vector = &vectors["frames"]["ack"];
    let message = Message::Ack;

    let mut frame = Vec::new();
    RawMessage::new(message.clone())
        .consensus_encode(&mut frame)
        .unwrap();
    assert_eq!(vector["frame_hex"], hex::encode(&frame));

    let frame = hex::decode(vector["frame_hex"].as_str().unwrap()).unwrap();
    let decoded = RawMessage::consensus_decode(&mut &frame[..]).unwrap();
    assert_eq!(decoded.payload, message);
}

/// The frame header alone is refused: the length is checked before any
/// payload byte is read.
#[test]
fn wire_vector_must_fail_frame_payload_len_one_above_limit() {
    let vectors: serde_json::Value = serde_json::from_str(WIRE_VECTORS).unwrap();
    let vector = &vectors["must_fail"]["frame_payload_len_one_above_limit"];
    assert_eq!(vector["input"], "frame");
    let mut bytes = hex::decode(vector["hex"].as_str().unwrap()).unwrap();
    bytes.resize(
        bytes.len() + vector["zero_bytes_after"].as_u64().unwrap() as usize,
        0,
    );
    let payload_len = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    assert_eq!(payload_len as usize, MAX_P2P_MESSAGE_SIZE + 1);

    assert!(matches!(
        RawMessage::consensus_decode(&mut &bytes[..]),
        Err(encode::Error::ParseFailed(
            "Payload length exceeds maximum message size"
        ))
    ));
}

#[test]
fn wire_vector_must_fail_frame_ack_checksum_bit_flipped() {
    let vectors: serde_json::Value = serde_json::from_str(WIRE_VECTORS).unwrap();
    let vector = &vectors["must_fail"]["frame_ack_checksum_bit_flipped"];
    assert_eq!(vector["input"], "frame");
    let mut bytes = hex::decode(vector["hex"].as_str().unwrap()).unwrap();
    bytes.resize(
        bytes.len() + vector["zero_bytes_after"].as_u64().unwrap() as usize,
        0,
    );
    let mut ack_frame = Vec::new();
    RawMessage::new(Message::Ack)
        .consensus_encode(&mut ack_frame)
        .unwrap();
    ack_frame[4] ^= 0x01;
    assert_eq!(bytes, ack_frame);

    assert!(matches!(
        RawMessage::consensus_decode(&mut &bytes[..]),
        Err(encode::Error::ParseFailed("Checksum mismatch"))
    ));
}

#[test]
fn wire_vector_must_fail_frame_ack_trailing_byte() {
    let vectors: serde_json::Value = serde_json::from_str(WIRE_VECTORS).unwrap();
    let vector = &vectors["must_fail"]["frame_ack_trailing_byte"];
    assert_eq!(vector["input"], "frame");
    let mut bytes = hex::decode(vector["hex"].as_str().unwrap()).unwrap();
    bytes.resize(
        bytes.len() + vector["zero_bytes_after"].as_u64().unwrap() as usize,
        0,
    );
    let mut ack_frame = Vec::new();
    RawMessage::new(Message::Ack)
        .consensus_encode(&mut ack_frame)
        .unwrap();
    ack_frame.push(0xff);
    let payload_len = (ack_frame.len() - 8) as u32;
    ack_frame[..4].copy_from_slice(&payload_len.to_le_bytes());
    let checksum = sha256d::Hash::hash(&ack_frame[8..]);
    ack_frame[4..8].copy_from_slice(&checksum[..4]);
    assert_eq!(bytes, ack_frame);

    assert!(matches!(
        RawMessage::consensus_decode(&mut &bytes[..]),
        Err(encode::Error::ParseFailed(
            "Trailing bytes after P2P message"
        ))
    ));
}

#[test]
fn wire_vector_must_fail_inventory_unknown_kind() {
    let vectors: serde_json::Value = serde_json::from_str(WIRE_VECTORS).unwrap();
    let vector = &vectors["must_fail"]["inventory_unknown_kind"];
    assert_eq!(vector["input"], "payload");
    let mut bytes = hex::decode(vector["hex"].as_str().unwrap()).unwrap();
    bytes.resize(
        bytes.len() + vector["zero_bytes_after"].as_u64().unwrap() as usize,
        0,
    );

    assert!(matches!(
        Message::consensus_decode(&mut &bytes[..]),
        Err(encode::Error::ParseFailed(
            "Invalid InventoryMessage discriminant"
        ))
    ));
}

#[test]
fn wire_vector_must_fail_get_data_unknown_kind() {
    let vectors: serde_json::Value = serde_json::from_str(WIRE_VECTORS).unwrap();
    let vector = &vectors["must_fail"]["get_data_unknown_kind"];
    assert_eq!(vector["input"], "payload");
    let mut bytes = hex::decode(vector["hex"].as_str().unwrap()).unwrap();
    bytes.resize(
        bytes.len() + vector["zero_bytes_after"].as_u64().unwrap() as usize,
        0,
    );

    assert!(matches!(
        Message::consensus_decode(&mut &bytes[..]),
        Err(encode::Error::ParseFailed("Invalid GetData discriminant"))
    ));
}

#[test]
fn wire_vector_must_fail_get_share_headers_resume_presence_byte_2() {
    let vectors: serde_json::Value = serde_json::from_str(WIRE_VECTORS).unwrap();
    let vector = &vectors["must_fail"]["get_share_headers_resume_presence_byte_2"];
    assert_eq!(vector["input"], "payload");
    let mut bytes = hex::decode(vector["hex"].as_str().unwrap()).unwrap();
    bytes.resize(
        bytes.len() + vector["zero_bytes_after"].as_u64().unwrap() as usize,
        0,
    );

    assert!(matches!(
        Message::consensus_decode_with_version(ProtocolVersion::V1_1, &mut &bytes[..]),
        Err(encode::Error::ParseFailed(
            "Invalid optional blockhash presence byte"
        ))
    ));
}

#[test]
fn wire_vector_must_fail_share_block_with_bch_no_headers() {
    let vectors: serde_json::Value = serde_json::from_str(WIRE_VECTORS).unwrap();
    let vector = &vectors["must_fail"]["share_block_with_bch_no_headers"];
    assert_eq!(vector["input"], "payload");
    let mut bytes = hex::decode(vector["hex"].as_str().unwrap()).unwrap();
    bytes.resize(
        bytes.len() + vector["zero_bytes_after"].as_u64().unwrap() as usize,
        0,
    );

    assert!(matches!(
        Message::consensus_decode(&mut &bytes[..]),
        Err(encode::Error::ParseFailed(
            "Bitcoin Cash header count outside 1 to 128"
        ))
    ));
}

#[test]
fn wire_vector_must_fail_share_block_with_bch_129_headers() {
    let vectors: serde_json::Value = serde_json::from_str(WIRE_VECTORS).unwrap();
    let vector = &vectors["must_fail"]["share_block_with_bch_129_headers"];
    assert_eq!(vector["input"], "payload");
    let mut bytes = hex::decode(vector["hex"].as_str().unwrap()).unwrap();
    bytes.resize(
        bytes.len() + vector["zero_bytes_after"].as_u64().unwrap() as usize,
        0,
    );
    assert_eq!(bytes.len(), 2 + (MAX_CARRIED_BCH_HEADERS + 1) * 80);

    assert!(matches!(
        Message::consensus_decode(&mut &bytes[..]),
        Err(encode::Error::ParseFailed(
            "Bitcoin Cash header count outside 1 to 128"
        ))
    ));
}

#[test]
fn wire_vector_must_fail_get_carried_weak_shares_641_hashes() {
    let vectors: serde_json::Value = serde_json::from_str(WIRE_VECTORS).unwrap();
    let vector = &vectors["must_fail"]["get_carried_weak_shares_641_hashes"];
    assert_eq!(vector["input"], "payload");
    let mut bytes = hex::decode(vector["hex"].as_str().unwrap()).unwrap();
    bytes.resize(
        bytes.len() + vector["zero_bytes_after"].as_u64().unwrap() as usize,
        0,
    );
    assert_eq!(bytes.len(), 1 + 32 + 3 + (WEAK_CAP + 1) * 32);

    assert!(matches!(
        Message::consensus_decode(&mut &bytes[..]),
        Err(encode::Error::ParseFailed(
            "More weak share hashes than a share carries"
        ))
    ));
}

#[test]
fn wire_vector_must_fail_carried_weak_shares_641_weak_shares() {
    let vectors: serde_json::Value = serde_json::from_str(WIRE_VECTORS).unwrap();
    let vector = &vectors["must_fail"]["carried_weak_shares_641_weak_shares"];
    assert_eq!(vector["input"], "payload");
    let mut bytes = hex::decode(vector["hex"].as_str().unwrap()).unwrap();
    bytes.resize(
        bytes.len() + vector["zero_bytes_after"].as_u64().unwrap() as usize,
        0,
    );
    assert_eq!(bytes.len(), 1 + 32 + 3 + (WEAK_CAP + 1) * 32);

    assert!(matches!(
        Message::consensus_decode(&mut &bytes[..]),
        Err(encode::Error::ParseFailed(
            "More weak shares than a share carries"
        ))
    ));
}

#[test]
fn wire_vector_must_fail_share_headers_621_branches() {
    let vectors: serde_json::Value = serde_json::from_str(WIRE_VECTORS).unwrap();
    let vector = &vectors["must_fail"]["share_headers_621_branches"];
    assert_eq!(vector["input"], "payload");
    let mut bytes = hex::decode(vector["hex"].as_str().unwrap()).unwrap();
    bytes.resize(
        bytes.len() + vector["zero_bytes_after"].as_u64().unwrap() as usize,
        0,
    );
    assert_eq!(bytes.len(), 1 + 3 + (MAX_SHARE_HEADER_BATCH_LENGTH + 1) + 1);

    assert!(matches!(
        Message::consensus_decode(&mut &bytes[..]),
        Err(encode::Error::ParseFailed(
            "Share header batch has too many branches"
        ))
    ));
}

#[test]
fn wire_vector_must_fail_share_headers_branch_index_outside_table() {
    let vectors: serde_json::Value = serde_json::from_str(WIRE_VECTORS).unwrap();
    let vector = &vectors["must_fail"]["share_headers_branch_index_outside_table"];
    assert_eq!(vector["input"], "payload");
    let mut bytes = hex::decode(vector["hex"].as_str().unwrap()).unwrap();
    bytes.resize(
        bytes.len() + vector["zero_bytes_after"].as_u64().unwrap() as usize,
        0,
    );

    assert!(matches!(
        Message::consensus_decode(&mut &bytes[..]),
        Err(encode::Error::ParseFailed(
            "Share header names a branch outside the batch"
        ))
    ));
}

#[test]
fn wire_vector_must_fail_out_of_band_unknown_kind() {
    check_refused_payload("out_of_band_unknown_kind", "Invalid out-of-band message");
}

#[test]
fn wire_vector_must_fail_out_of_band_257_notes() {
    let bytes = check_refused_payload(
        "out_of_band_257_notes",
        "More out-of-band entries than one message carries",
    );
    // Long enough for each of the 257, so only the count refuses it.
    assert_eq!(bytes.len(), 2 + 3 + (MAX_NOTES_PER_MESSAGE + 1) * 147);
}

#[test]
fn wire_vector_must_fail_out_of_band_257_ids() {
    let bytes = check_refused_payload(
        "out_of_band_257_ids",
        "More out-of-band entries than one message carries",
    );
    assert_eq!(bytes.len(), 2 + 3 + (MAX_NOTES_PER_MESSAGE + 1) * 32);
}

#[test]
fn wire_vector_must_fail_out_of_band_payload_one_byte_over() {
    let bytes = check_refused_payload(
        "out_of_band_payload_one_byte_over",
        "More payload bytes than one message carries",
    );
    assert_eq!(bytes.len(), 2 + 32 + 4 + 4 + 5 + CHUNK_BYTES + 1);
}

#[test]
fn wire_vector_must_fail_out_of_band_note_unknown_purpose() {
    check_refused_payload("out_of_band_note_unknown_purpose", "Unknown claim purpose");
}

/// The largest Bitcoin Cash share has room for 88 carried headers, fewer
/// than the 128 a message may carry, and with that many it still fits one
/// message, with no room for one more: the headers a share message carries
/// never take it over the cap.
#[test]
fn test_largest_bch_share_block_with_its_carried_header_room_fits_max_message_size() {
    let mut share = TestShareBlockBuilder::new()
        .uncles(vec![BlockHash::all_zeros(); MAX_UNCLES])
        .build();
    share.header.miner_address = ShareOwner::CashP2pkh([0x11; 20]);
    share.header.bch_coinbase = Some(BchCoinbase {
        prefix: vec![0xff; 88],
        merge_mining: MergeMiningCommitment::empty(),
    });
    let coinbase_padding = BCH_MAX_TX_SIZE - share.bitcoin_coinbase.total_size();
    share.bitcoin_coinbase.output[0].script_pubkey =
        bitcoin::ScriptBuf::from_bytes(vec![0; coinbase_padding]);
    let mut share_transaction = share.transactions[0].0.clone();
    share_transaction.output[0].script_pubkey =
        bitcoin::ScriptBuf::from_bytes(vec![0; BLOCK_TXS_SIZE_LIMIT as usize]);
    share.transactions = vec![ShareTransaction(share_transaction)];
    share.template_merkle_branches = vec![TxMerkleNode::all_zeros(); 32];
    let weak_share = WeakShare {
        header: share.header.clone(),
        coinbase_script_sig: bitcoin::ScriptBuf::from_bytes(vec![0x51; 100]),
        coinbase_value: 0,
        merkle_branch: vec![TxMerkleNode::all_zeros(); 32],
    };
    let weak_count = (WEAK_BYTES / weak_share.encoded_size()).min(WEAK_CAP);
    share.header.weak_count = weak_count as u16;
    share.weak_shares = vec![weak_share; weak_count];

    let room = carried_header_room(&share);
    let headers = vec![share.header.bitcoin_header; room];
    let encoded = encode::serialize(&Message::ShareBlock(share, headers));

    assert_eq!(room, 88);
    assert!(
        encoded.len() <= MAX_P2P_MESSAGE_SIZE,
        "the largest share with {room} headers is {} bytes, over the {} byte cap",
        encoded.len(),
        MAX_P2P_MESSAGE_SIZE
    );
    assert!(encoded.len() + Header::SIZE > MAX_P2P_MESSAGE_SIZE);
}

/// An ordinary share leaves room for every carried header the cap allows.
#[test]
fn test_an_ordinary_share_block_has_room_for_every_carried_header() {
    let share = TestShareBlockBuilder::new().build();
    assert_eq!(carried_header_room(&share), MAX_CARRIED_BCH_HEADERS);
}
