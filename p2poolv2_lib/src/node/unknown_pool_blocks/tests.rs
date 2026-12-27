// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;
use crate::config::coinbase_tag::{COINBASE_TAG_MARKER, COINBASE_TAG_SEPARATOR, coinbase_tag};
use crate::shares::bch_headers::KnownBchHeader;
use bitcoin::absolute::LockTime;
use bitcoin::block::Version as BlockVersion;
use bitcoin::consensus::encode::serialize_hex;
use bitcoin::hashes::Hash;
use bitcoin::opcodes::all::{OP_PUSHBYTES_32, OP_RETURN};
use bitcoin::script::Builder;
use bitcoin::transaction::Version;
use bitcoin::{
    Amount, Block, CompactTarget, OutPoint, ScriptBuf, Sequence, TxIn, TxMerkleNode, TxOut, Witness,
};
use wiremock::matchers::{body_partial_json, method};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn chipnet_current_line() -> ShareChainId {
    let line = ShareChainId::from_digest_starts([0xeb, 0xdd, 0xe0], [0x4d, 0x40]);
    assert_eq!(line.to_string(), "a0w7f4");
    line
}

fn empty_mm_output() -> TxOut {
    MergeMiningCommitment::empty().output()
}

fn share_commitment_output(fill: u8) -> TxOut {
    TxOut {
        value: Amount::ZERO,
        script_pubkey: Builder::new()
            .push_opcode(OP_RETURN)
            .push_slice([fill; 32])
            .into_script(),
    }
}

fn build_coinbase_with_tag(
    script_sig_hex: &str,
    output_zero: TxOut,
    last_output: TxOut,
) -> Transaction {
    let script_sig = ScriptBuf::from_bytes(hex::decode(script_sig_hex).unwrap());
    Transaction {
        version: Version::TWO,
        lock_time: LockTime::ZERO,
        input: vec![TxIn {
            previous_output: OutPoint::null(),
            script_sig,
            sequence: Sequence::MAX,
            witness: Witness::new(),
        }],
        output: vec![output_zero, last_output],
    }
}

fn build_coinbase_with_outputs(outputs: Vec<TxOut>, tag: Option<&[u8]>) -> Transaction {
    let mut builder = Builder::new().push_int(100);
    if let Some(tag_bytes) = tag {
        builder = builder.push_slice(<&bitcoin::script::PushBytes>::try_from(tag_bytes).unwrap());
    }
    Transaction {
        version: Version::TWO,
        lock_time: LockTime::ZERO,
        input: vec![TxIn {
            previous_output: OutPoint::null(),
            script_sig: builder.into_script(),
            sequence: Sequence::MAX,
            witness: Witness::new(),
        }],
        output: outputs,
    }
}

fn build_block(
    coinbase: Transaction,
    time: u32,
    bits: u32,
    extra_tx: Option<Transaction>,
) -> Block {
    let mut txdata = Vec::with_capacity(2);
    txdata.push(coinbase);
    if let Some(transaction) = extra_tx {
        txdata.push(transaction);
    }
    let mut block = Block {
        header: Header {
            version: BlockVersion::from_consensus(0x2000_0000),
            prev_blockhash: BlockHash::all_zeros(),
            merkle_root: TxMerkleNode::all_zeros(),
            time,
            bits: CompactTarget::from_consensus(bits),
            nonce: 1,
        },
        txdata,
    };
    block.header.merkle_root = block.compute_merkle_root().unwrap();
    block
}

fn ordinary_tx(value_sat: u64) -> Transaction {
    Transaction {
        version: Version::TWO,
        lock_time: LockTime::ZERO,
        input: vec![TxIn {
            previous_output: OutPoint::null(),
            script_sig: ScriptBuf::new(),
            sequence: Sequence::MAX,
            witness: Witness::new(),
        }],
        output: vec![TxOut {
            value: Amount::from_sat(value_sat),
            script_pubkey: ScriptBuf::from_bytes(vec![0x76, 0xa9, 0x14]),
        }],
    }
}

async fn mount_rpc(
    server: &MockServer,
    request: serde_json::Value,
    result: serde_json::Value,
    expected: u64,
) {
    Mock::given(method("POST"))
        .and(body_partial_json(request))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "result": result,
            "error": null,
            "id": 0
        })))
        .expect(expected)
        .mount(server)
        .await;
}

fn pool_block_hex(chain_line: &[u8], time: u32, bits: u32) -> (BlockHash, String) {
    let tag = coinbase_tag("Tester", "BCHN 29.2.0", chain_line);
    let coinbase = build_coinbase_with_outputs(
        vec![empty_mm_output(), share_commitment_output(0xab)],
        Some(&tag),
    );
    let block = build_block(coinbase, time, bits, None);
    (block.block_hash(), serialize_hex(&block))
}

fn non_pool_block_hex(time: u32, bits: u32) -> (BlockHash, String) {
    let coinbase = build_coinbase_with_outputs(
        vec![TxOut {
            value: Amount::from_sat(50_0000_0000),
            script_pubkey: ScriptBuf::from_bytes(
                hex::decode("76a914a6e1fe66c85e40fce708c231c7a481e533fc43e388ac").unwrap(),
            ),
        }],
        None,
    );
    let block = build_block(coinbase, time, bits, None);
    (block.block_hash(), serialize_hex(&block))
}

#[test]
fn output_zero_script_length_43_bytes_is_rejected() {
    let mut script = empty_mm_output().script_pubkey.into_bytes();
    script.pop();
    assert_eq!(script.len(), 43);
    let coinbase = build_coinbase_with_outputs(
        vec![
            TxOut {
                value: Amount::ZERO,
                script_pubkey: ScriptBuf::from_bytes(script),
            },
            share_commitment_output(0x11),
        ],
        None,
    );
    assert_eq!(
        classify_pool_coinbase(&coinbase, chipnet_current_line()),
        None
    );
}

#[test]
fn output_zero_script_length_44_bytes_is_accepted() {
    let output_zero = empty_mm_output();
    assert_eq!(output_zero.script_pubkey.len(), 44);
    let coinbase =
        build_coinbase_with_outputs(vec![output_zero, share_commitment_output(0x11)], None);
    assert_eq!(
        classify_pool_coinbase(&coinbase, chipnet_current_line()),
        Some(PoolBlockClassification {
            group: PoolBlockGroup::NoTag,
            chain_line: None,
        })
    );
}

#[test]
fn output_zero_script_length_45_bytes_is_rejected() {
    let mut script = empty_mm_output().script_pubkey.into_bytes();
    script.push(0x00);
    assert_eq!(script.len(), 45);
    let coinbase = build_coinbase_with_outputs(
        vec![
            TxOut {
                value: Amount::ZERO,
                script_pubkey: ScriptBuf::from_bytes(script),
            },
            share_commitment_output(0x11),
        ],
        None,
    );
    assert_eq!(
        classify_pool_coinbase(&coinbase, chipnet_current_line()),
        None
    );
}

#[test]
fn output_zero_with_nonzero_value_is_rejected() {
    let mut output_zero = empty_mm_output();
    output_zero.value = Amount::from_sat(1);
    let coinbase =
        build_coinbase_with_outputs(vec![output_zero, share_commitment_output(0x11)], None);
    assert_eq!(
        classify_pool_coinbase(&coinbase, chipnet_current_line()),
        None
    );
}

#[test]
fn last_output_push_of_31_bytes_is_rejected() {
    let mut script = Vec::with_capacity(33);
    script.push(OP_RETURN.to_u8());
    script.push(31);
    script.extend_from_slice(&[0xaa; 31]);
    let coinbase = build_coinbase_with_outputs(
        vec![
            empty_mm_output(),
            TxOut {
                value: Amount::ZERO,
                script_pubkey: ScriptBuf::from_bytes(script),
            },
        ],
        None,
    );
    assert_eq!(
        classify_pool_coinbase(&coinbase, chipnet_current_line()),
        None
    );
}

#[test]
fn last_output_push_of_32_bytes_is_accepted() {
    let mut script = Vec::with_capacity(34);
    script.push(OP_RETURN.to_u8());
    script.push(OP_PUSHBYTES_32.to_u8());
    script.extend_from_slice(&[0xaa; 32]);
    let coinbase = build_coinbase_with_outputs(
        vec![
            empty_mm_output(),
            TxOut {
                value: Amount::ZERO,
                script_pubkey: ScriptBuf::from_bytes(script),
            },
        ],
        None,
    );
    assert_eq!(
        classify_pool_coinbase(&coinbase, chipnet_current_line()),
        Some(PoolBlockClassification {
            group: PoolBlockGroup::NoTag,
            chain_line: None,
        })
    );
}

#[test]
fn last_output_push_of_33_bytes_is_rejected() {
    let mut script = Vec::with_capacity(35);
    script.push(OP_RETURN.to_u8());
    script.push(33);
    script.extend_from_slice(&[0xaa; 33]);
    let coinbase = build_coinbase_with_outputs(
        vec![
            empty_mm_output(),
            TxOut {
                value: Amount::ZERO,
                script_pubkey: ScriptBuf::from_bytes(script),
            },
        ],
        None,
    );
    assert_eq!(
        classify_pool_coinbase(&coinbase, chipnet_current_line()),
        None
    );
}

#[test]
fn last_output_with_nonzero_value_is_rejected() {
    let mut last_output = share_commitment_output(0x11);
    last_output.value = Amount::from_sat(1);
    let coinbase = build_coinbase_with_outputs(vec![empty_mm_output(), last_output], None);
    assert_eq!(
        classify_pool_coinbase(&coinbase, chipnet_current_line()),
        None
    );
}

#[test]
fn single_output_coinbase_is_rejected() {
    let coinbase = build_coinbase_with_outputs(vec![empty_mm_output()], None);
    assert_eq!(
        classify_pool_coinbase(&coinbase, chipnet_current_line()),
        None
    );
}

#[test]
fn tag_without_mandatory_outputs_is_rejected() {
    let tag = coinbase_tag("Tester", "BCHN 29.2.0", b"a0w7f4");
    let neither = build_coinbase_with_outputs(
        vec![
            ordinary_tx(100).output[0].clone(),
            ordinary_tx(200).output[0].clone(),
        ],
        Some(&tag),
    );
    let only_output_zero = build_coinbase_with_outputs(
        vec![empty_mm_output(), ordinary_tx(200).output[0].clone()],
        Some(&tag),
    );
    let only_last_output = build_coinbase_with_outputs(
        vec![
            ordinary_tx(100).output[0].clone(),
            share_commitment_output(0x22),
        ],
        Some(&tag),
    );

    assert_eq!(
        classify_pool_coinbase(&neither, chipnet_current_line()),
        None
    );
    assert_eq!(
        classify_pool_coinbase(&only_output_zero, chipnet_current_line()),
        None
    );
    assert_eq!(
        classify_pool_coinbase(&only_last_output, chipnet_current_line()),
        None
    );
}

#[test]
fn mandatory_outputs_without_text_tag_group_as_no_tag() {
    let coinbase =
        build_coinbase_with_outputs(vec![empty_mm_output(), share_commitment_output(0x55)], None);
    assert_eq!(
        classify_pool_coinbase(&coinbase, chipnet_current_line()),
        Some(PoolBlockClassification {
            group: PoolBlockGroup::NoTag,
            chain_line: None,
        })
    );
}

#[test]
fn mandatory_outputs_with_malformed_tag_group_as_no_tag() {
    let mut bad_tag = Vec::from(COINBASE_TAG_MARKER.as_bytes());
    bad_tag.push(COINBASE_TAG_SEPARATOR);
    bad_tag.extend_from_slice(b"short");
    let coinbase = build_coinbase_with_outputs(
        vec![empty_mm_output(), share_commitment_output(0x55)],
        Some(&bad_tag),
    );
    assert_eq!(
        classify_pool_coinbase(&coinbase, chipnet_current_line()),
        Some(PoolBlockClassification {
            group: PoolBlockGroup::NoTag,
            chain_line: None,
        })
    );
}

#[test]
fn real_chipnet_block_391817_groups_as_same_line() {
    let coinbase = build_coinbase_with_tag(
        "0389fa0501000c1b0c6e99a77789376000000008bd75852f93d4f418285032506f6f6c76320f437962657241736876656e0f4b6e75746820312e31312e300f613077376634",
        TxOut {
            value: Amount::ZERO,
            script_pubkey: ScriptBuf::from_bytes(
                hex::decode("6a2a43544d4d0200000000000000000000000000000000000000000000000000000000000000000000000000").unwrap(),
            ),
        },
        TxOut {
            value: Amount::ZERO,
            script_pubkey: ScriptBuf::from_bytes(
                hex::decode("6a205d3bf834b2e5bc07ab571e231f9d790acb18d27a5396fd66bd5b8a021f11ce35").unwrap(),
            ),
        },
    );
    assert_eq!(
        classify_pool_coinbase(&coinbase, chipnet_current_line()),
        Some(PoolBlockClassification {
            group: PoolBlockGroup::SameLine,
            chain_line: Some("a0w7f4".to_string()),
        })
    );
}

#[test]
fn real_chipnet_block_391765_groups_as_same_line() {
    let coinbase = build_coinbase_with_tag(
        "0355fa0501000ce19bf781000000000000000308d63666a44dd2f418325032506f6f6c76320f4d696e652e5265616c426974636f696e2e436173680f4b6e75746820312e31312e300f613077376634",
        TxOut {
            value: Amount::ZERO,
            script_pubkey: ScriptBuf::from_bytes(
                hex::decode("6a2a43544d4d0200000000000000000000000000000000000000000000000000000000000000000000000000").unwrap(),
            ),
        },
        TxOut {
            value: Amount::ZERO,
            script_pubkey: ScriptBuf::from_bytes(
                hex::decode("6a20f3280c314610abeb02ebdaeec1a1d55de3109117fd0fa1c23f6b3b22723bb22f").unwrap(),
            ),
        },
    );
    assert_eq!(
        classify_pool_coinbase(&coinbase, chipnet_current_line()),
        Some(PoolBlockClassification {
            group: PoolBlockGroup::SameLine,
            chain_line: Some("a0w7f4".to_string()),
        })
    );
}

#[test]
fn real_chipnet_block_381408_groups_as_other_line() {
    let coinbase = build_coinbase_with_tag(
        "03e0d10501000c6cf2e7398db6c1584a000000080e309524da9bf218275032506f6f6c76320f437962657241736876656e0f4b6e75746820312e372e300f61307737646b",
        TxOut {
            value: Amount::ZERO,
            script_pubkey: ScriptBuf::from_bytes(
                hex::decode("6a2a43544d4d0200000000000000000000000000000000000000000000000000000000000000000000000000").unwrap(),
            ),
        },
        TxOut {
            value: Amount::ZERO,
            script_pubkey: ScriptBuf::from_bytes(
                hex::decode("6a20968e1ef753a96144b3755173c8bea7240b16a6a13669c9205e18048f76fb5aa8").unwrap(),
            ),
        },
    );
    assert_eq!(
        classify_pool_coinbase(&coinbase, chipnet_current_line()),
        Some(PoolBlockClassification {
            group: PoolBlockGroup::OtherLine,
            chain_line: Some("a0w7dk".to_string()),
        })
    );
}

#[test]
fn real_chipnet_block_388946_groups_as_same_line() {
    let coinbase = build_coinbase_with_tag(
        "0352ef0501000cce3b7e341a3110d2a300000008dcfc9f058937f4182e5032506f6f6c76320f4d656c6f646963506563616e0f4243484e2032392e322e31206f6f622d610f613077376634",
        TxOut {
            value: Amount::ZERO,
            script_pubkey: ScriptBuf::from_bytes(
                hex::decode("6a2a43544d4d0200000000000000000000000000000000000000000000000000000000000000000000000000").unwrap(),
            ),
        },
        TxOut {
            value: Amount::ZERO,
            script_pubkey: ScriptBuf::from_bytes(
                hex::decode("6a20d2516b9b8d85d0fbcf5c55a5979069c36c7abcf06c13eae2279869abe16f9a21").unwrap(),
            ),
        },
    );
    assert_eq!(
        classify_pool_coinbase(&coinbase, chipnet_current_line()),
        Some(PoolBlockClassification {
            group: PoolBlockGroup::SameLine,
            chain_line: Some("a0w7f4".to_string()),
        })
    );
}

#[test]
fn real_chipnet_block_391819_is_not_a_pool_block() {
    let coinbase = Transaction {
        version: Version::TWO,
        lock_time: LockTime::ZERO,
        input: vec![TxIn {
            previous_output: OutPoint::null(),
            script_sig: ScriptBuf::from_bytes(
                hex::decode("038bfa050004f0d12f6b043e72d50c0c0c11296b2d02000000000000").unwrap(),
            ),
            sequence: Sequence::MAX,
            witness: Witness::new(),
        }],
        output: vec![TxOut {
            value: Amount::from_sat(250_165_279),
            script_pubkey: ScriptBuf::from_bytes(
                hex::decode("76a914a6e1fe66c85e40fce708c231c7a481e533fc43e388ac").unwrap(),
            ),
        }],
    };
    assert_eq!(
        classify_pool_coinbase(&coinbase, chipnet_current_line()),
        None
    );
}

#[test]
fn decode_block_header_and_coinbase_reads_only_first_transaction() {
    let tag = coinbase_tag("Tester", "BCHN 29.2.0", b"a0w7f4");
    let coinbase = build_coinbase_with_outputs(
        vec![empty_mm_output(), share_commitment_output(0x77)],
        Some(&tag),
    );
    let block = build_block(
        coinbase.clone(),
        1_798_000_000,
        0x1a01_2345,
        Some(ordinary_tx(500)),
    );
    let raw_hex = serialize_hex(&block);

    let (decoded_header, decoded_coinbase) =
        decode_block_header_and_coinbase(block.block_hash(), &raw_hex).unwrap();
    assert_eq!(decoded_header, block.header);
    assert_eq!(decoded_coinbase, coinbase);
}

#[test]
fn decode_block_header_and_coinbase_rejects_mismatched_hash_and_bad_hex() {
    let (_, raw_hex) = pool_block_hex(b"a0w7f4", 1_798_000_000, 0x1a01_2345);
    assert!(
        decode_block_header_and_coinbase(BlockHash::from_byte_array([0xee; 32]), &raw_hex).is_err()
    );
    assert!(decode_block_header_and_coinbase(BlockHash::all_zeros(), "").is_err());
    assert!(decode_block_header_and_coinbase(BlockHash::all_zeros(), "abc").is_err());
    assert!(decode_block_header_and_coinbase(BlockHash::all_zeros(), "zzzz").is_err());

    let empty_block = Block {
        header: Header {
            version: BlockVersion::from_consensus(0x2000_0000),
            prev_blockhash: BlockHash::all_zeros(),
            merkle_root: TxMerkleNode::all_zeros(),
            time: 1_798_000_000,
            bits: CompactTarget::from_consensus(0x1a01_2345),
            nonce: 1,
        },
        txdata: Vec::new(),
    };
    let empty_hex = serialize_hex(&empty_block);
    assert!(decode_block_header_and_coinbase(empty_block.block_hash(), &empty_hex).is_err());
}

#[test]
fn stages_and_messages_follow_threshold_and_groups() {
    let none = UnknownPoolBlockCounts::default();
    assert_eq!(stage_of(none), UnknownPoolBlockStage::None);
    assert_eq!(message_of(UnknownPoolBlockStage::None, none, &[]), None);

    let listed = UnknownPoolBlockCounts {
        same_line: 1,
        other_line: 0,
        no_tag: 0,
    };
    assert_eq!(stage_of(listed), UnknownPoolBlockStage::Listed);
    assert_eq!(message_of(UnknownPoolBlockStage::Listed, listed, &[]), None);

    let other_only = UnknownPoolBlockCounts {
        same_line: 0,
        other_line: 2,
        no_tag: 0,
    };
    let other_lines = vec!["a0w7dk".to_string()];
    assert_eq!(stage_of(other_only), UnknownPoolBlockStage::OtherChainLine);
    let other_message = message_of(
        UnknownPoolBlockStage::OtherChainLine,
        other_only,
        &other_lines,
    )
    .unwrap();
    assert!(other_message.contains("a0w7dk"));
    assert!(other_message.contains("other rules"));
    assert!(other_message.contains("version"));

    let same_two = UnknownPoolBlockCounts {
        same_line: 2,
        other_line: 0,
        no_tag: 0,
    };
    assert_eq!(stage_of(same_two), UnknownPoolBlockStage::UnseenShareChain);
    let same_message = message_of(UnknownPoolBlockStage::UnseenShareChain, same_two, &[]).unwrap();
    assert!(same_message.contains("share chain this node does not see"));

    let untagged_two = UnknownPoolBlockCounts {
        same_line: 0,
        other_line: 0,
        no_tag: 2,
    };
    assert_eq!(
        stage_of(untagged_two),
        UnknownPoolBlockStage::UnseenShareChain
    );

    let same_and_untagged = UnknownPoolBlockCounts {
        same_line: 1,
        other_line: 0,
        no_tag: 1,
    };
    assert_eq!(
        stage_of(same_and_untagged),
        UnknownPoolBlockStage::UnseenShareChain
    );

    let mixed = UnknownPoolBlockCounts {
        same_line: 1,
        other_line: 1,
        no_tag: 0,
    };
    assert_eq!(stage_of(mixed), UnknownPoolBlockStage::UnseenShareChain);
    let mixed_message =
        message_of(UnknownPoolBlockStage::UnseenShareChain, mixed, &other_lines).unwrap();
    assert!(mixed_message.contains("share chain this node does not see"));
    assert!(mixed_message.contains("other rules"));
    assert!(mixed_message.contains("a0w7dk"));
}

#[test]
fn window_boundary_keeps_block_at_exact_14_days_and_prunes_one_second_later() {
    let server_url = "http://127.0.0.1:1";
    let client = BitcoindRpcClient::new(server_url, "user", "pass").unwrap();
    let store = ChainStoreHandle::default();
    let mut watcher = UnknownPoolBlockWatcher::new(client, store, chipnet_current_line(), false);
    let base_time = 1_798_000_000u64;
    watcher.record_unknown_block(
        100,
        BlockHash::from_byte_array([0x01; 32]),
        base_time,
        PoolBlockClassification {
            group: PoolBlockGroup::SameLine,
            chain_line: Some("a0w7f4".to_string()),
        },
    );
    watcher.record_unknown_block(
        101,
        BlockHash::from_byte_array([0x02; 32]),
        base_time + WINDOW_SECS,
        PoolBlockClassification {
            group: PoolBlockGroup::SameLine,
            chain_line: Some("a0w7f4".to_string()),
        },
    );

    watcher.latest_chain_time = base_time + WINDOW_SECS;
    watcher.prune_and_cap();
    assert_eq!(
        watcher.status().stage,
        UnknownPoolBlockStage::UnseenShareChain
    );
    assert_eq!(watcher.status().counts.total(), 2);

    watcher.latest_chain_time = base_time + WINDOW_SECS + 1;
    watcher.prune_and_cap();
    assert_eq!(watcher.status().stage, UnknownPoolBlockStage::Listed);
    assert_eq!(watcher.status().counts.total(), 1);
    assert_eq!(watcher.status().message, None);
}

#[tokio::test]
async fn watcher_makes_no_rpc_calls_while_not_current() {
    let server = MockServer::start().await;
    let mut store = ChainStoreHandle::default();
    store.expect_is_current().return_const(false);
    let client = BitcoindRpcClient::new(&server.uri(), "user", "pass").unwrap();
    let mut watcher = UnknownPoolBlockWatcher::new(client, store, chipnet_current_line(), false);

    watcher.scan_round().await;

    assert!(server.received_requests().await.unwrap().is_empty());
    assert_eq!(watcher.status().stage, UnknownPoolBlockStage::None);
}

#[tokio::test]
async fn watcher_skips_min_difficulty_blocks_without_fetching_raw_block() {
    let server = MockServer::start().await;
    let easy_block = build_block(
        build_coinbase_with_outputs(vec![empty_mm_output(), share_commitment_output(0x11)], None),
        1_798_000_010,
        BCH_POW_LIMIT_BITS,
        None,
    );
    let easy_hash = easy_block.block_hash();
    let easy_header = easy_block.header;
    let (full_hash, full_hex) = pool_block_hex(b"a0w7f4", 1_798_000_020, 0x1a01_2345);
    let tip_hash = BlockHash::from_byte_array([0x99; 32]);
    let tip_header = build_block(ordinary_tx(100), 1_798_000_030, 0x1a01_2345, None).header;

    mount_rpc(
        &server,
        serde_json::json!({ "method": "getbestblockhash" }),
        serde_json::json!(tip_hash.to_string()),
        1,
    )
    .await;
    mount_rpc(
        &server,
        serde_json::json!({ "method": "getblockchaininfo" }),
        serde_json::json!({ "blocks": 103 }),
        1,
    )
    .await;
    mount_rpc(
        &server,
        serde_json::json!({ "method": "getblockheader", "params": [tip_hash.to_string(), false] }),
        serde_json::json!(serialize_hex(&tip_header)),
        1,
    )
    .await;
    mount_rpc(
        &server,
        serde_json::json!({ "method": "getblockhash", "params": [100] }),
        serde_json::json!(easy_hash.to_string()),
        1,
    )
    .await;
    mount_rpc(
        &server,
        serde_json::json!({ "method": "getblockhash", "params": [101] }),
        serde_json::json!(full_hash.to_string()),
        1,
    )
    .await;
    mount_rpc(
        &server,
        serde_json::json!({ "method": "getblock", "params": [easy_hash.to_string(), 0] }),
        serde_json::json!(serialize_hex(&easy_block)),
        0,
    )
    .await;
    mount_rpc(
        &server,
        serde_json::json!({ "method": "getblock", "params": [full_hash.to_string(), 0] }),
        serde_json::json!(full_hex),
        1,
    )
    .await;

    let mut store = ChainStoreHandle::default();
    store.expect_is_current().return_const(true);
    store.expect_has_found_block().returning(|_, _| Ok(false));
    store
        .expect_get_bch_header()
        .withf(move |hash| *hash == easy_hash)
        .returning(move |_| {
            Ok(Some(KnownBchHeader {
                height: 100,
                header: easy_header,
                ticks: 0,
                next_interval: 60,
            }))
        });
    store
        .expect_get_bch_header()
        .withf(move |hash| *hash == full_hash)
        .returning(move |_| {
            Ok(Some(KnownBchHeader {
                height: 101,
                header: build_block(ordinary_tx(100), 1_798_000_020, 0x1a01_2345, None).header,
                ticks: 60,
                next_interval: 60,
            }))
        });
    store.expect_get_bch_header().returning(|_| Ok(None));

    let client = BitcoindRpcClient::new(&server.uri(), "user", "pass").unwrap();
    let mut watcher = UnknownPoolBlockWatcher::new(client, store, chipnet_current_line(), true)
        .with_start_height(99);

    watcher.scan_round().await;

    let status = watcher.status();
    assert_eq!(status.stage, UnknownPoolBlockStage::Listed);
    assert_eq!(status.counts.same_line, 1);
    assert_eq!(status.blocks[0].bitcoin_blockhash, full_hash);
}

#[tokio::test]
async fn late_share_is_ignored_while_within_lag_and_reconciled_after_flagged() {
    let server = MockServer::start().await;
    let (pool_hash, pool_hex) = pool_block_hex(b"a0w7f4", 1_798_000_010, 0x1a01_2345);
    let (lag_hash, _) = non_pool_block_hex(1_798_000_020, 0x1a01_2345);
    let tip_hash_one = BlockHash::from_byte_array([0x11; 32]);
    let tip_hash_two = BlockHash::from_byte_array([0x22; 32]);
    let tip_header = build_block(ordinary_tx(100), 1_798_000_030, 0x1a01_2345, None).header;

    mount_rpc(
        &server,
        serde_json::json!({ "method": "getblockhash", "params": [100] }),
        serde_json::json!(pool_hash.to_string()),
        1,
    )
    .await;
    mount_rpc(
        &server,
        serde_json::json!({ "method": "getblock", "params": [pool_hash.to_string(), 0] }),
        serde_json::json!(pool_hex),
        1,
    )
    .await;
    mount_rpc(
        &server,
        serde_json::json!({ "method": "getblockhash", "params": [101] }),
        serde_json::json!(lag_hash.to_string()),
        0,
    )
    .await;
    mount_rpc(
        &server,
        serde_json::json!({ "method": "getbestblockhash" }),
        serde_json::json!(tip_hash_one.to_string()),
        1,
    )
    .await;
    mount_rpc(
        &server,
        serde_json::json!({ "method": "getblockchaininfo" }),
        serde_json::json!({ "blocks": 102 }),
        1,
    )
    .await;
    mount_rpc(
        &server,
        serde_json::json!({ "method": "getblockheader" }),
        serde_json::json!(serialize_hex(&tip_header)),
        1,
    )
    .await;

    let mut store = ChainStoreHandle::default();
    store.expect_is_current().return_const(true);
    store.expect_get_bch_header().returning(|_| Ok(None));
    store
        .expect_has_found_block()
        .times(1)
        .returning(|_, _| Ok(false));

    let client = BitcoindRpcClient::new(&server.uri(), "user", "pass").unwrap();
    let mut watcher = UnknownPoolBlockWatcher::new(client, store, chipnet_current_line(), false)
        .with_start_height(99);

    watcher.scan_round().await;
    assert_eq!(watcher.status().counts.same_line, 1);
    assert_eq!(watcher.status().last_checked_height, Some(100));

    let server_two = MockServer::start().await;
    mount_rpc(
        &server_two,
        serde_json::json!({ "method": "getbestblockhash" }),
        serde_json::json!(tip_hash_two.to_string()),
        1,
    )
    .await;
    mount_rpc(
        &server_two,
        serde_json::json!({ "method": "getblockchaininfo" }),
        serde_json::json!({ "blocks": 102 }),
        1,
    )
    .await;
    mount_rpc(
        &server_two,
        serde_json::json!({ "method": "getblockheader" }),
        serde_json::json!(serialize_hex(&tip_header)),
        1,
    )
    .await;
    mount_rpc(
        &server_two,
        serde_json::json!({ "method": "getblockhash", "params": [100] }),
        serde_json::json!(pool_hash.to_string()),
        1,
    )
    .await;

    let mut store_two = ChainStoreHandle::default();
    store_two.expect_is_current().return_const(true);
    store_two.expect_get_bch_header().returning(|_| Ok(None));
    store_two
        .expect_has_found_block()
        .times(1)
        .withf(move |height, hash| *height == 100 && *hash == pool_hash)
        .returning(|_, _| Ok(true));
    watcher.client = BitcoindRpcClient::new(&server_two.uri(), "user", "pass").unwrap();
    watcher.store = store_two;

    watcher.scan_round().await;
    assert_eq!(watcher.status().stage, UnknownPoolBlockStage::None);
    assert_eq!(watcher.status().counts.total(), 0);
}

#[tokio::test]
async fn timeout_ends_round_and_transient_error_defers_height() {
    let server = MockServer::start().await;
    let tip_hash = BlockHash::from_byte_array([0x33; 32]);
    let tip_header = build_block(ordinary_tx(100), 1_798_000_030, 0x1a01_2345, None).header;
    let (pool_hash, _) = pool_block_hex(b"a0w7f4", 1_798_000_010, 0x1a01_2345);

    mount_rpc(
        &server,
        serde_json::json!({ "method": "getbestblockhash" }),
        serde_json::json!(tip_hash.to_string()),
        2,
    )
    .await;
    mount_rpc(
        &server,
        serde_json::json!({ "method": "getblockchaininfo" }),
        serde_json::json!({ "blocks": 102 }),
        2,
    )
    .await;
    mount_rpc(
        &server,
        serde_json::json!({ "method": "getblockheader" }),
        serde_json::json!(serialize_hex(&tip_header)),
        2,
    )
    .await;
    mount_rpc(
        &server,
        serde_json::json!({ "method": "getblockhash", "params": [100] }),
        serde_json::json!(pool_hash.to_string()),
        2,
    )
    .await;
    Mock::given(method("POST"))
        .and(body_partial_json(
            serde_json::json!({ "method": "getblock" }),
        ))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(body_partial_json(
            serde_json::json!({ "method": "getblock" }),
        ))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({
                    "result": "",
                    "error": null,
                    "id": 0
                }))
                .set_delay(Duration::from_millis(200)),
        )
        .expect(1)
        .mount(&server)
        .await;

    let mut store = ChainStoreHandle::default();
    store.expect_is_current().return_const(true);
    store.expect_get_bch_header().returning(|_| Ok(None));
    store.expect_has_found_block().returning(|_, _| Ok(false));

    let client = BitcoindRpcClient::new(&server.uri(), "user", "pass").unwrap();
    let mut watcher = UnknownPoolBlockWatcher::new(client, store, chipnet_current_line(), false)
        .with_start_height(99)
        .with_check_timeout(Duration::from_millis(50));

    watcher.scan_round().await;
    assert_eq!(watcher.status().last_checked_height, Some(99));

    watcher.scan_round().await;
    assert_eq!(watcher.status().last_checked_height, Some(99));
    assert!(watcher.node_silent);
}

#[tokio::test]
async fn permanent_rpc_error_skips_pruned_block_without_wedging() {
    let server = MockServer::start().await;
    let tip_hash = BlockHash::from_byte_array([0x44; 32]);
    let tip_header = build_block(ordinary_tx(100), 1_798_000_030, 0x1a01_2345, None).header;
    let (pruned_hash, _) = pool_block_hex(b"a0w7f4", 1_798_000_010, 0x1a01_2345);

    mount_rpc(
        &server,
        serde_json::json!({ "method": "getbestblockhash" }),
        serde_json::json!(tip_hash.to_string()),
        1,
    )
    .await;
    mount_rpc(
        &server,
        serde_json::json!({ "method": "getblockchaininfo" }),
        serde_json::json!({ "blocks": 102 }),
        1,
    )
    .await;
    mount_rpc(
        &server,
        serde_json::json!({ "method": "getblockheader" }),
        serde_json::json!(serialize_hex(&tip_header)),
        1,
    )
    .await;
    mount_rpc(
        &server,
        serde_json::json!({ "method": "getblockhash", "params": [100] }),
        serde_json::json!(pruned_hash.to_string()),
        1,
    )
    .await;
    Mock::given(method("POST"))
        .and(body_partial_json(
            serde_json::json!({ "method": "getblock" }),
        ))
        .respond_with(ResponseTemplate::new(500).set_body_json(serde_json::json!({
            "result": null,
            "error": { "code": -1, "message": "Block not available (pruned data)" },
            "id": 0
        })))
        .expect(1)
        .mount(&server)
        .await;

    let mut store = ChainStoreHandle::default();
    store.expect_is_current().return_const(true);
    store.expect_get_bch_header().returning(|_| Ok(None));
    store.expect_has_found_block().returning(|_, _| Ok(false));

    let client = BitcoindRpcClient::new(&server.uri(), "user", "pass").unwrap();
    let mut watcher = UnknownPoolBlockWatcher::new(client, store, chipnet_current_line(), false)
        .with_start_height(99);

    watcher.scan_round().await;

    assert_eq!(watcher.status().last_checked_height, Some(100));
    assert!(watcher.pruned_warned);
    assert_eq!(watcher.status().stage, UnknownPoolBlockStage::None);
}

#[tokio::test]
async fn shallow_bch_reorg_drops_orphaned_unknown_block() {
    let server = MockServer::start().await;
    let tip_hash = BlockHash::from_byte_array([0x55; 32]);
    let tip_header = build_block(ordinary_tx(100), 1_798_000_030, 0x1a01_2345, None).header;
    let common_hash = BlockHash::from_byte_array([0xaa; 32]);
    let old_hash = BlockHash::from_byte_array([0xbb; 32]);
    let (new_hash, new_hex) = non_pool_block_hex(1_798_000_020, 0x1a01_2345);

    mount_rpc(
        &server,
        serde_json::json!({ "method": "getbestblockhash" }),
        serde_json::json!(tip_hash.to_string()),
        1,
    )
    .await;
    mount_rpc(
        &server,
        serde_json::json!({ "method": "getblockchaininfo" }),
        serde_json::json!({ "blocks": 102 }),
        1,
    )
    .await;
    mount_rpc(
        &server,
        serde_json::json!({ "method": "getblockheader" }),
        serde_json::json!(serialize_hex(&tip_header)),
        1,
    )
    .await;
    mount_rpc(
        &server,
        serde_json::json!({ "method": "getblockhash", "params": [99] }),
        serde_json::json!(common_hash.to_string()),
        1,
    )
    .await;
    mount_rpc(
        &server,
        serde_json::json!({ "method": "getblockhash", "params": [100] }),
        serde_json::json!(new_hash.to_string()),
        2,
    )
    .await;
    mount_rpc(
        &server,
        serde_json::json!({ "method": "getblock", "params": [new_hash.to_string(), 0] }),
        serde_json::json!(new_hex),
        1,
    )
    .await;

    let mut store = ChainStoreHandle::default();
    store.expect_is_current().return_const(true);
    store.expect_get_bch_header().returning(|_| Ok(None));
    store.expect_has_found_block().returning(|_, _| Ok(false));

    let client = BitcoindRpcClient::new(&server.uri(), "user", "pass").unwrap();
    let mut watcher = UnknownPoolBlockWatcher::new(client, store, chipnet_current_line(), false);
    watcher.record_checked_height(99, common_hash);
    watcher.record_checked_height(100, old_hash);
    watcher.record_unknown_block(
        100,
        old_hash,
        1_798_000_010,
        PoolBlockClassification {
            group: PoolBlockGroup::SameLine,
            chain_line: Some("a0w7f4".to_string()),
        },
    );
    watcher.last_tip_hash = Some(BlockHash::from_byte_array([0x66; 32]));

    watcher.scan_round().await;

    assert_eq!(watcher.status().stage, UnknownPoolBlockStage::None);
    assert_eq!(watcher.status().counts.total(), 0);
    assert_eq!(watcher.status().last_checked_height, Some(100));
}

#[test]
fn format_exposition_emits_expected_metrics_and_alarm_gauge() {
    let quiet = UnknownPoolBlockStatus::default();
    let quiet_text = format_exposition(&quiet);
    assert!(quiet_text.contains("unknown_pool_blocks_recent{group=\"same_line\"} 0"));
    assert!(quiet_text.contains("unknown_pool_blocks_recent{group=\"other_line\"} 0"));
    assert!(quiet_text.contains("unknown_pool_blocks_recent{group=\"no_tag\"} 0"));
    assert!(quiet_text.contains("unknown_pool_blocks_total{group=\"same_line\"} 0"));
    assert!(quiet_text.contains("unknown_pool_blocks_alarm 0"));

    let alarm = UnknownPoolBlockStatus {
        stage: UnknownPoolBlockStage::UnseenShareChain,
        counts: UnknownPoolBlockCounts {
            same_line: 2,
            other_line: 1,
            no_tag: 3,
        },
        total_detected: UnknownPoolBlockTotals {
            same_line: 4,
            other_line: 5,
            no_tag: 6,
        },
        ..UnknownPoolBlockStatus::default()
    };
    let alarm_text = format_exposition(&alarm);
    assert!(alarm_text.contains("unknown_pool_blocks_recent{group=\"same_line\"} 2"));
    assert!(alarm_text.contains("unknown_pool_blocks_recent{group=\"other_line\"} 1"));
    assert!(alarm_text.contains("unknown_pool_blocks_recent{group=\"no_tag\"} 3"));
    assert!(alarm_text.contains("unknown_pool_blocks_total{group=\"same_line\"} 4"));
    assert!(alarm_text.contains("unknown_pool_blocks_total{group=\"other_line\"} 5"));
    assert!(alarm_text.contains("unknown_pool_blocks_total{group=\"no_tag\"} 6"));
    assert!(alarm_text.contains("unknown_pool_blocks_alarm 1"));
}
