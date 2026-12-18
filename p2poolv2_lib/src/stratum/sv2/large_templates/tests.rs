// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;

/// The hex frames of CHIP-2026-12's `conformance/test-vectors.json` for the
/// messages `0x05` to `0x0A`, so this node encodes them byte for byte as
/// every other implementation does.
const CHUNK_OUTPUTS: &str =
    "01a0860100000000001976a914aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa88ac";

fn bytes(hex: &str) -> Vec<u8> {
    hex::decode(hex).unwrap()
}

#[test]
fn the_chunk_messages_encode_as_the_chip_vectors() {
    let suffix = bytes("deadbeefcafebabe");
    let outputs = bytes(CHUNK_OUTPUTS);
    let coinbase = bytes(
        "02000000010000000000000000000000000000000000000000000000000000000000000000ffffffff040384a30effffffff",
    );
    let cases = [
        (
            large_templates_frame(
                DECLARE_MINING_JOB_COINBASE_SUFFIX,
                false,
                DeclareMiningJobCoinbaseSuffix {
                    request_id: 42,
                    coinbase_tx_suffix_chunk: B016M::new(suffix.as_slice()).unwrap(),
                },
            )
            .unwrap(),
            "544c050f00002a000000080000deadbeefcafebabe",
        ),
        (
            large_templates_frame(
                SET_CUSTOM_MINING_JOB_COINBASE_OUTPUTS,
                true,
                SetCustomMiningJobCoinbaseOutputs {
                    channel_id: 3,
                    request_id: 99,
                    coinbase_tx_outputs_chunk: B016M::new(outputs.as_slice()).unwrap(),
                },
            )
            .unwrap(),
            "54cc062e0000030000006300000023000001a0860100000000001976a914aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa88ac",
        ),
        (
            large_templates_frame(
                NEW_EXTENDED_MINING_JOB_COINBASE_SUFFIX,
                true,
                NewExtendedMiningJobCoinbaseSuffix {
                    channel_id: 3,
                    job_id: 555,
                    coinbase_tx_suffix_chunk: B016M::new(suffix.as_slice()).unwrap(),
                },
            )
            .unwrap(),
            "54cc07130000030000002b020000080000deadbeefcafebabe",
        ),
        (
            large_templates_frame(
                SUBMIT_SOLUTION_COINBASE_TX,
                false,
                SubmitSolutionCoinbaseTx {
                    template_id: 1001,
                    coinbase_tx_chunk: B016M::new(coinbase.as_slice()).unwrap(),
                },
            )
            .unwrap(),
            "544c083d0000e90300000000000032000002000000010000000000000000000000000000000000000000000000000000000000000000ffffffff040384a30effffffff",
        ),
        (
            large_templates_frame(
                TEMPLATE_LIMITS,
                false,
                TemplateLimits {
                    template_id: 1001,
                    block_size_limit: 32_000_000,
                    max_tx_size: 1_000_000,
                    max_coinbase_size: 1_000_000,
                    min_tx_size: 65,
                },
            )
            .unwrap(),
            "544c09240000e9030000000000000048e8010000000040420f000000000040420f000000000041000000",
        ),
        (
            large_templates_frame(
                ALLOCATE_MINING_JOB_TOKEN_COINBASE_OUTPUTS,
                false,
                AllocateMiningJobTokenCoinbaseOutputs {
                    request_id: 12,
                    coinbase_tx_outputs_chunk: B016M::new(outputs.as_slice()).unwrap(),
                },
            )
            .unwrap(),
            "544c0a2a00000c00000023000001a0860100000000001976a914aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa88ac",
        ),
    ];
    for (frame, expected) in cases {
        assert_eq!(hex::encode(frame), expected);
    }
}

#[test]
fn template_limits_decode_from_the_chip_vector() {
    let mut payload =
        bytes("e9030000000000000048e8010000000040420f000000000040420f000000000041000000");
    assert_eq!(payload.len(), 36);
    let limits = TemplateLimits::from_bytes(&mut payload).unwrap();
    assert_eq!(
        limits,
        TemplateLimits {
            template_id: 1001,
            block_size_limit: 32_000_000,
            max_tx_size: 1_000_000,
            max_coinbase_size: 1_000_000,
            min_tx_size: 65,
        }
    );
}

/// A field of 65,535 bytes sends no chunk, and one of 65,536 sends one
/// chunk with every byte, so the boundary is byte for byte core Stratum V2
/// on one side and chunked on the other (`CB-01`, `CB-02`).
#[test]
fn a_field_of_65535_bytes_sends_no_chunk_and_one_more_sends_one() {
    let at_core = vec![7u8; MAX_CORE_FIELD];
    let (chunks, tail) = split_chunks(&at_core, 4);
    assert!(chunks.is_empty());
    assert_eq!(tail.len(), MAX_CORE_FIELD);

    let past_core = vec![7u8; MAX_CORE_FIELD + 1];
    let (chunks, tail) = split_chunks(&past_core, 4);
    assert_eq!(chunks.len(), 1);
    assert_eq!(chunks[0].len(), MAX_CORE_FIELD + 1);
    assert!(tail.is_empty());
}

/// A coinbase of 1,000,000 bytes is one chunk. One past 16 MiB, as a later
/// upgrade could allow, is two chunks of at most one frame each, and the
/// rebuilt bytes are the field (`CB-03`, `CB-04`).
#[test]
fn a_coinbase_past_one_frame_is_more_than_one_chunk() {
    let million = vec![1u8; 1_000_000];
    let (chunks, tail) = split_chunks(&million, 4);
    assert_eq!(chunks.len(), 1);
    assert!(tail.is_empty());

    let big = (0..17_000_000u32).map(|i| i as u8).collect::<Vec<_>>();
    let (chunks, tail) = split_chunks(&big, 8);
    assert_eq!(chunks.len(), 2);
    assert_eq!(chunks[0].len(), MAX_FRAME_PAYLOAD - 8 - 3);
    let mut rebuilt = chunks.concat();
    rebuilt.extend_from_slice(tail);
    assert_eq!(rebuilt, big);
    for chunk in &chunks[..chunks.len() - 1] {
        assert!(chunk.len() >= MAX_CORE_FIELD);
    }
    assert!(chunks.len() <= coinbase_chunk_cap(32_000_000));
}

/// A tail of 65,535 bytes after a chunk stays in the core message, and a
/// tail of 65,536 would make another chunk.
#[test]
fn the_tail_is_at_most_65535_bytes() {
    let max_chunk = MAX_FRAME_PAYLOAD - 4 - 3;
    let field = vec![3u8; max_chunk + MAX_CORE_FIELD];
    let (chunks, tail) = split_chunks(&field, 4);
    assert_eq!(chunks.len(), 1);
    assert_eq!(tail.len(), MAX_CORE_FIELD);

    let field = vec![3u8; max_chunk + MAX_CORE_FIELD + 1];
    let (chunks, tail) = split_chunks(&field, 4);
    assert_eq!(chunks.len(), 2);
    assert_eq!(chunks[1].len(), MAX_CORE_FIELD + 1);
    assert!(tail.is_empty());
}

#[test]
fn the_caps_follow_the_chip_formulas() {
    // max(16, ceil(1,000,000 / 65,535) + 1) = 17.
    assert_eq!(coinbase_chunk_cap(1_000_000), 17);
    // 65,535 * 16 = 1,048,560 bytes is 16 chunks' worth, and one byte more
    // needs a 17th.
    assert_eq!(coinbase_chunk_cap(65_535 * 16), 17);
    assert_eq!(coinbase_chunk_cap(65_535 * 16 + 1), 18);
    assert_eq!(coinbase_chunk_cap(16_777_216), 258);
    assert_eq!(coinbase_chunk_cap(1), 16);
    // floor(32,000,000 / 65) = 492,307 transactions: 8 pages, cap 16.
    assert_eq!(page_cap(32_000_000, 65), 16);
    // floor(64,000,000 / 65) = 984,615 transactions: 16 pages, cap 17.
    assert_eq!(page_cap(64_000_000, 65), 17);
    // 65,535 * 16 transactions need 16 pages, and one more a 17th.
    assert_eq!(page_cap(65_535 * 16 * 65, 65), 17);
    assert_eq!(page_cap((65_535 * 16 + 1) * 65, 65), 18);
}

#[test]
fn a_sequence_at_its_chunk_cap_is_taken_and_one_more_chunk_is_refused() {
    let cap = coinbase_chunk_cap(1_000_000);
    let mut sequences = ChunkSequences::new(MAX_OPEN_COINBASE_SEQUENCES);
    for _ in 0..cap {
        sequences.add(1u32, &[1], cap, 1_000_000, true).unwrap();
    }
    assert!(sequences.add(1u32, &[1], cap, 1_000_000, true).is_err());
    assert_eq!(sequences.take(&1).len(), cap);
}

#[test]
fn an_empty_chunk_is_refused() {
    let mut sequences = ChunkSequences::new(MAX_OPEN_COINBASE_SEQUENCES);
    assert!(sequences.add(1u32, &[], 17, 1_000_000, true).is_err());
}

/// The rebuilt size is checked before a chunk is kept: exactly
/// `max_coinbase_size` is taken, one byte more is refused (`CB-03`).
#[test]
fn chunks_up_to_the_largest_coinbase_are_taken_and_one_byte_more_is_refused() {
    let mut sequences = ChunkSequences::new(MAX_OPEN_COINBASE_SEQUENCES);
    sequences
        .add(1u32, &vec![0u8; 1_000_000], 17, 1_000_000, true)
        .unwrap();
    let mut sequences = ChunkSequences::new(MAX_OPEN_COINBASE_SEQUENCES);
    assert!(
        sequences
            .add(1u32, &vec![0u8; 1_000_001], 17, 1_000_000, true)
            .is_err()
    );
    assert!(rebuilt_field(vec![0u8; 999_999], &[1], 1_000_000).is_ok());
    assert!(rebuilt_field(vec![0u8; 999_999], &[1, 2], 1_000_000).is_err());
}

#[test]
fn eight_open_sequences_are_taken_and_a_ninth_is_refused() {
    let mut sequences = ChunkSequences::new(MAX_OPEN_COINBASE_SEQUENCES);
    for key in 0..MAX_OPEN_COINBASE_SEQUENCES as u32 {
        sequences.add(key, &[1], 17, 1_000_000, true).unwrap();
    }
    assert!(sequences.add(8u32, &[1], 17, 1_000_000, true).is_err());
    // An open key takes more chunks, and a taken one makes room.
    sequences.add(0u32, &[1], 17, 1_000_000, true).unwrap();
    sequences.take(&0);
    sequences.add(8u32, &[1], 17, 1_000_000, true).unwrap();
    // A key the caller counts elsewhere cannot open.
    let mut sequences = ChunkSequences::<u32>::new(MAX_OPEN_COINBASE_SEQUENCES);
    assert!(sequences.add(0, &[1], 17, 1_000_000, false).is_err());
}

fn limits(
    block_size_limit: u64,
    max_tx_size: u64,
    max_coinbase_size: u64,
    min_tx_size: u32,
) -> TemplateLimits {
    TemplateLimits {
        template_id: 7,
        block_size_limit,
        max_tx_size,
        max_coinbase_size,
        min_tx_size,
    }
}

/// `TD-06`: each bound of a valid `TemplateLimits` at its edge is taken, and
/// one past it is refused.
#[test]
fn template_limits_are_checked_at_each_edge() {
    for valid in [
        limits(32_000_000, 1_000_000, 1_000_000, 65),
        limits(64_000_000, 4_000_000, 4_000_000, 65),
        limits(32_000_000, 32_000_000, 32_000_000, 65),
        limits(3_200_000, 1_000_000, 1_000_000, 1_000_000),
        limits(1, 1, 1, 1),
    ] {
        assert!(
            ConsensusBounds::from_template_limits(&valid).is_ok(),
            "{valid:?}"
        );
    }
    for invalid in [
        limits(0, 1_000_000, 1_000_000, 65),
        limits(32_000_000, 0, 1_000_000, 65),
        limits(32_000_000, 1_000_000, 0, 65),
        limits(32_000_000, 1_000_000, 1_000_000, 0),
        limits(32_000_000, 32_000_001, 1_000_000, 65),
        limits(32_000_000, 1_000_000, 32_000_001, 65),
        limits(32_000_000, 64, 1_000_000, 65),
        limits(32_000_000, 1_000_000, 64, 65),
    ] {
        assert!(
            ConsensusBounds::from_template_limits(&invalid).is_err(),
            "{invalid:?}"
        );
    }
}

/// Without `TemplateLimits` a template's bounds are its size limit and
/// today's transaction limits, never above the size limit.
#[test]
fn bounds_from_a_size_limit_alone_keep_the_coinbase_within_it() {
    let bounds = ConsensusBounds::with_size_limit(32_000_000);
    assert_eq!(bounds.max_coinbase_size, 1_000_000);
    assert_eq!(bounds.min_tx_size, 65);
    let small = ConsensusBounds::with_size_limit(200_000);
    assert_eq!(small.max_coinbase_size, 200_000);
}

/// Decode the payload of the CHIP vector `$hex` as `$ty`, run `$check` on
/// it, encode it again and check the whole frame comes back byte for byte
/// under extension `0x4C54`, message type `$message_type` and the channel
/// bit `$channel`.
macro_rules! round_trips {
    ($ty:ty, $hex:expr, $message_type:expr, $channel:expr, $check:expr) => {{
        let frame = bytes($hex);
        assert_eq!(frame[2], $message_type);
        let mut payload = frame[6..].to_vec();
        let message = <$ty>::from_bytes(&mut payload).unwrap();
        let check: &dyn Fn(&$ty) = &$check;
        check(&message);
        assert_eq!(
            large_templates_frame($message_type, $channel, message).unwrap(),
            frame
        );
    }};
}

/// The CHIP-2026-12 conformance frames of `0x0001` and of `0x4C54` `0x01`
/// to `0x04` decode to their vector fields, and encode back byte for byte.
#[test]
fn the_negotiation_and_transaction_messages_round_trip_the_chip_vectors() {
    use crate::stratum::merge_disclosure::{
        EXTENSIONS_NEGOTIATION, REQUEST_EXTENSIONS, REQUEST_EXTENSIONS_ERROR,
        REQUEST_EXTENSIONS_SUCCESS, extensions_payload, extensions_required_error_payload,
        requested_extensions,
    };
    for (hex, message_type) in [
        ("01000008000001000200544c5250", REQUEST_EXTENSIONS),
        ("01000108000001000200544c5250", REQUEST_EXTENSIONS_SUCCESS),
    ] {
        let frame = bytes(hex);
        let (request, extensions) = requested_extensions(&frame[6..]).unwrap();
        assert_eq!((request, extensions.as_slice()), (1, &[0x4C54, 0x5052][..]));
        assert_eq!(
            encode_extension_frame(
                EXTENSIONS_NEGOTIATION,
                message_type,
                false,
                &extensions_payload(request, &extensions)
            )
            .unwrap(),
            frame
        );
    }
    assert_eq!(
        encode_extension_frame(
            EXTENSIONS_NEGOTIATION,
            REQUEST_EXTENSIONS_ERROR,
            false,
            &extensions_required_error_payload(7, &[0x9999], &[LARGE_TEMPLATES_EXTENSION])
        )
        .unwrap(),
        bytes("0100020a00000700010099990100544c")
    );

    round_trips!(
        DeclareMiningJobTransactions,
        "544c014600002a000000020011111111111111111111111111111111111111111111111111111111111111112222222222222222222222222222222222222222222222222222222222222222",
        DECLARE_MINING_JOB_TRANSACTIONS,
        false,
        |page: &DeclareMiningJobTransactions| {
            assert_eq!(page.request_id, 42);
            let ids = page
                .txid_list
                .iter()
                .map(|id| id.as_bytes().to_vec())
                .collect::<Vec<_>>();
            assert_eq!(ids, vec![vec![0x11; 32], vec![0x22; 32]]);
        }
    );
    round_trips!(
        ProvideMissingTransactionsPositions,
        "544c021600002a000000040000000000ffff00000000010070110100",
        PROVIDE_MISSING_TRANSACTIONS_POSITIONS,
        false,
        |positions: &ProvideMissingTransactionsPositions| {
            assert_eq!(positions.request_id, 42);
            assert_eq!(
                positions
                    .unknown_tx_position_list
                    .iter()
                    .copied()
                    .collect::<Vec<_>>(),
                vec![0, 65_535, 65_536, 70_000]
            );
        }
    );
    round_trips!(
        RequestTransactionDataTransactions,
        "544c03240000e90300000000000002000a0000010000000000000000000a000002000000000000000000",
        REQUEST_TRANSACTION_DATA_TRANSACTIONS,
        false,
        |page: &RequestTransactionDataTransactions| {
            assert_eq!(page.template_id, 1_001);
            let list = page
                .transaction_list
                .iter()
                .map(|transaction| hex::encode(transaction.as_bytes()))
                .collect::<Vec<_>>();
            assert_eq!(list, vec!["01000000000000000000", "02000000000000000000"]);
        }
    );
    round_trips!(
        RequestTransactionDataKept,
        "544c04150000ea03000000000000e9030000000000000200000101",
        REQUEST_TRANSACTION_DATA_KEPT,
        false,
        |kept: &RequestTransactionDataKept| {
            assert_eq!(kept.template_id, 1_002);
            assert_eq!(kept.base_template_id, 1_001);
            assert_eq!(kept.kept.as_bytes(), &[0x01, 0x01]);
        }
    );
}
