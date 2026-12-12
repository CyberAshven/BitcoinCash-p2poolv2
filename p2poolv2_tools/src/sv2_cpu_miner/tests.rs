// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::wire::{self, Frame, Reader, Writer};
use super::work::{Job, JobBook, Tip, Verdict, Work, grind};
use super::*;
use binary_sv2::{B032, Sv2Option};
use bitcoin::Target;
use bitcoin::hashes::Hash;
use codec_sv2::{Handshake, NoiseEncoder};
use common_messages_sv2::SetupConnectionSuccess;
use noise_sv2::{ELLSWIFT_ENCODING_SIZE, Responder};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Regtest's nBits: half of all hashes meet it.
const REGTEST_NBITS: u32 = 0x207f_ffff;
/// Mainnet's genesis nBits: no CPU test meets it.
const MAINNET_NBITS: u32 = 0x1d00_ffff;
/// A channel target no hash meets.
const NO_SHARES: [u8; 32] = [0; 32];

/// Public disposable authority vectors, the ones p2poolv2_lib's tests use,
/// never an operator's signing key.
const AUTHORITY_PUBLIC_KEY: &str = "9bDuixKmZqAJnrmP746n8zU1wyAQRrus7th9dxnkPg6RzQvCnan";
const AUTHORITY_SECRET_KEY: &str = "zmBEmPhqo3A92FkiLVvyCz6htc3e53ph3ZbD4ASqGaLjwnFLi";
/// A valid x-only key that did not sign the test certificate.
const OTHER_PUBLIC_KEY: &str = "9auqWEzQDVyd2oe1JVGFLMLHZtCo2FFqZwtKA5gd9xbuEu7PH72";

fn work(nbits: u32, target: [u8; 32]) -> Work {
    Work {
        channel_id: 7,
        job_id: 3,
        version: 0x2000_0000,
        prev_hash: [0x11; 32],
        merkle_root: [0x22; 32],
        ntime: 1_700_000_000,
        nbits,
        target,
    }
}

fn job(job_id: u32, ntime_start: Option<u32>) -> Job {
    Job {
        job_id,
        version: 0x2000_0000,
        merkle_root: [job_id as u8; 32],
        ntime_start,
    }
}

fn tip(job_id: u32) -> Tip {
    Tip {
        job_id,
        prev_hash: [0x33; 32],
        ntime_start: 1_700_000_100,
        nbits: REGTEST_NBITS,
    }
}

/// `target` minus one, little-endian.
fn less_one(mut target: [u8; 32]) -> [u8; 32] {
    for byte in target.iter_mut() {
        let (value, borrow) = byte.overflowing_sub(1);
        *byte = value;
        if !borrow {
            break;
        }
    }
    target
}

#[test]
fn the_header_puts_each_field_in_place() {
    let work = work(REGTEST_NBITS, NO_SHARES);
    let header = work.header(1_700_000_005, 0xdead_beef);
    assert_eq!(header.version.to_consensus(), 0x2000_0000);
    assert_eq!(header.prev_blockhash.to_byte_array(), [0x11; 32]);
    assert_eq!(header.merkle_root.to_byte_array(), [0x22; 32]);
    assert_eq!(header.time, 1_700_000_005);
    assert_eq!(header.bits.to_consensus(), REGTEST_NBITS);
    assert_eq!(header.nonce, 0xdead_beef);
}

#[test]
fn a_hash_equal_to_the_channel_target_is_a_share_and_one_above_is_not() {
    let base = work(MAINNET_NBITS, NO_SHARES);
    let header = base.header(base.ntime, 0);
    let hash = header.block_hash().to_byte_array();

    let at = work(MAINNET_NBITS, hash);
    assert_eq!(
        at.judge(&header),
        Verdict {
            share: true,
            block: false
        }
    );
    let below = work(MAINNET_NBITS, less_one(hash));
    assert_eq!(
        below.judge(&header),
        Verdict {
            share: false,
            block: false
        }
    );
    assert!(!below.judge(&header).worth_submitting());
}

#[test]
fn a_block_is_worth_submitting_whatever_the_channel_target() {
    let work = work(REGTEST_NBITS, NO_SHARES);
    let (tried, candidate) = grind(&work, work.ntime, 0, 1, NONCE_SPACE);
    let candidate = candidate.expect("half of all hashes meet regtest's target");
    assert!(tried >= 1);
    assert_eq!(
        candidate.verdict,
        Verdict {
            share: false,
            block: true
        }
    );
    let header = work.header(candidate.ntime, candidate.nonce);
    assert!(
        Target::from_compact(header.bits).is_met_by(header.block_hash()),
        "the candidate's header meets nBits"
    );
}

#[test]
fn grind_tries_its_own_nonces_and_stops_at_the_first_candidate() {
    let every_hash = work(MAINNET_NBITS, [0xff; 32]);
    let (tried, candidate) = grind(&every_hash, every_hash.ntime, 5, 3, 100);
    assert_eq!(tried, 1);
    assert_eq!(candidate.unwrap().nonce, 5);

    let (tried, candidate) = grind(&every_hash, every_hash.ntime, 5, 3, 5);
    assert_eq!((tried, candidate), (0, None));

    let nothing = work(MAINNET_NBITS, NO_SHARES);
    let (tried, candidate) = grind(&nothing, nothing.ntime, 1, 2, 2001);
    assert_eq!((tried, candidate), (1000, None));
}

#[test]
fn a_future_job_waits_for_the_tip_that_names_it() {
    let mut book = JobBook::new(7, NO_SHARES);
    assert_eq!(book.new_job(job(1, None)), None);
    assert_eq!(book.current(), None);
    let work = book.new_tip(tip(1)).unwrap();
    assert_eq!(work.job_id, 1);
    assert_eq!(work.channel_id, 7);
    assert_eq!(work.prev_hash, [0x33; 32]);
    assert_eq!(work.merkle_root, [1; 32]);
    assert_eq!(work.ntime, 1_700_000_100);
    assert_eq!(work.nbits, REGTEST_NBITS);
    assert_eq!(book.current(), Some(work));
}

#[test]
fn a_job_with_an_ntime_mines_on_the_known_tip_at_once() {
    let mut book = JobBook::new(7, NO_SHARES);
    assert_eq!(
        book.new_job(job(2, Some(1_700_000_200))),
        None,
        "no tip yet"
    );
    book.new_job(job(1, None));
    book.new_tip(tip(1));
    let work = book.new_job(job(3, Some(1_700_000_300))).unwrap();
    assert_eq!(work.job_id, 3);
    assert_eq!(work.ntime, 1_700_000_300);
    assert_eq!(work.prev_hash, [0x33; 32]);
}

#[test]
fn a_new_tip_drops_the_jobs_built_on_the_old_one() {
    let mut book = JobBook::new(7, NO_SHARES);
    book.new_job(job(1, None));
    book.new_tip(tip(1));
    book.new_job(job(2, None));
    book.new_tip(tip(2));
    assert_eq!(book.new_tip(tip(1)), None, "job 1 was dropped");
    assert_eq!(book.current(), None, "the miner idles");
}

#[test]
fn a_new_target_applies_to_the_current_work() {
    let mut book = JobBook::new(7, NO_SHARES);
    assert_eq!(book.set_target([0xff; 32]), None);
    book.new_job(job(1, None));
    assert_eq!(book.new_tip(tip(1)).unwrap().target, [0xff; 32]);
    assert_eq!(book.set_target([0x0f; 32]).unwrap().target, [0x0f; 32]);
}

#[test]
fn the_submit_interval_spreads_a_minute_over_the_limit() {
    assert_eq!(submit_interval(0), None);
    assert_eq!(submit_interval(1), Some(Duration::from_secs(60)));
    assert_eq!(submit_interval(6), Some(Duration::from_secs(10)));
}

#[test]
fn the_submit_slot_waits_out_the_interval() {
    let (hashers, _found) = Hashers::start(1, Some(Duration::from_millis(200)));
    let started = Instant::now();
    assert!(hashers.shared.wait_for_submit_slot(0));
    assert!(started.elapsed() < Duration::from_millis(150));
    assert!(hashers.shared.wait_for_submit_slot(0));
    assert!(started.elapsed() >= Duration::from_millis(150));
    hashers.stop();
}

#[test]
fn new_work_ends_the_wait_for_a_submit_slot() {
    let (hashers, _found) = Hashers::start(1, Some(Duration::from_secs(60)));
    assert!(hashers.shared.wait_for_submit_slot(0));
    let shared = Arc::clone(&hashers.shared);
    let waiter = std::thread::spawn(move || shared.wait_for_submit_slot(0));
    std::thread::sleep(Duration::from_millis(100));
    hashers.publish(None);
    assert!(!waiter.join().unwrap());
    hashers.stop();
}

/// The frame `wire::encode` makes, as the reader hands it on.
fn frame_of(encoded: Vec<u8>) -> Frame {
    Frame {
        extension_type: u16::from_le_bytes([encoded[0], encoded[1]]) & 0x7fff,
        message_type: encoded[2],
        payload: encoded[6..].to_vec(),
    }
}

#[test]
fn handle_turns_a_job_and_its_tip_into_work() {
    let mut book = JobBook::new(7, NO_SHARES);
    let job = wire::encode(
        NewMiningJob {
            channel_id: 7,
            job_id: 4,
            ntime_start: Sv2Option::new(None),
            version: 0x2000_0000,
            merkle_root: U256::new(&[0x44; 32]).unwrap(),
        },
        MESSAGE_TYPE_NEW_MINING_JOB,
        true,
    )
    .unwrap();
    assert_eq!(handle(frame_of(job), &mut book).unwrap(), Event::None);
    let tip = wire::encode(
        SetNewPrevHash {
            channel_id: 7,
            job_id: 4,
            prev_hash: U256::new(&[0x55; 32]).unwrap(),
            ntime_start: 1_700_000_400,
            nbits: REGTEST_NBITS,
        },
        MESSAGE_TYPE_MINING_SET_NEW_PREV_HASH,
        true,
    )
    .unwrap();
    let Event::Work(Some(work)) = handle(frame_of(tip), &mut book).unwrap() else {
        panic!("the tip names job 4");
    };
    assert_eq!(
        (work.job_id, work.prev_hash, work.merkle_root, work.ntime),
        (4, [0x55; 32], [0x44; 32], 1_700_000_400)
    );
}

#[test]
fn handle_reports_rejections_and_a_closed_channel() {
    let mut book = JobBook::new(7, NO_SHARES);
    let error = wire::encode(
        SubmitSharesError {
            channel_id: 7,
            sequence_number: 1,
            error_code: "difficulty-too-low".try_into().unwrap(),
        },
        MESSAGE_TYPE_SUBMIT_SHARES_ERROR,
        true,
    )
    .unwrap();
    assert_eq!(
        handle(frame_of(error), &mut book).unwrap(),
        Event::Rejected("difficulty-too-low".to_string())
    );
    let close = wire::encode(
        CloseChannel {
            channel_id: 7,
            reason_code: "shutdown".try_into().unwrap(),
        },
        MESSAGE_TYPE_CLOSE_CHANNEL,
        true,
    )
    .unwrap();
    let error = handle(frame_of(close), &mut book).unwrap_err().to_string();
    assert!(error.contains("closed channel 7: shutdown"), "{error}");
}

#[test]
fn handle_ignores_an_extension_message() {
    let mut book = JobBook::new(7, NO_SHARES);
    let frame = Frame {
        extension_type: 0x5052,
        message_type: MESSAGE_TYPE_CLOSE_CHANNEL,
        payload: vec![1, 2, 3],
    };
    assert_eq!(handle(frame, &mut book).unwrap(), Event::None);
}

#[test]
fn a_submission_is_a_channel_message_carrying_the_candidate() {
    let candidate = Candidate {
        channel_id: 7,
        job_id: 3,
        version: 0x2000_0000,
        ntime: 1_700_000_000,
        nonce: 42,
        verdict: Verdict {
            share: true,
            block: false,
        },
    };
    let encoded = submission(&candidate, 9).unwrap();
    assert_eq!(
        u16::from_le_bytes([encoded[0], encoded[1]]),
        0x8000,
        "channel bit"
    );
    let mut frame = frame_of(encoded);
    assert_eq!(frame.message_type, MESSAGE_TYPE_SUBMIT_SHARES_STANDARD);
    let decoded = SubmitSharesStandard::from_bytes(&mut frame.payload).unwrap();
    assert_eq!(
        (
            decoded.channel_id,
            decoded.sequence_number,
            decoded.job_id,
            decoded.nonce,
            decoded.ntime,
            decoded.version
        ),
        (7, 9, 3, 42, 1_700_000_000, 0x2000_0000)
    );
}

#[test]
fn the_endpoint_is_split_from_the_pool_address() {
    assert_eq!(split_host_port("127.0.0.1:3336"), ("127.0.0.1", 3336));
    assert_eq!(split_host_port("[::1]:3336"), ("::1", 3336));
    assert_eq!(split_host_port("p2pool"), ("p2pool", 0));
}

fn options(pool: String, authority_public_key: Option<[u8; 32]>) -> MinerOptions {
    MinerOptions {
        pool,
        user_identity: "bchreg:qpayout.cpu,p2p=rp2pool:share".to_string(),
        authority_public_key,
        threads: 2,
        nominal_hashrate: 1.0e6,
        max_submits_per_minute: 0,
        connect_timeout: Duration::from_secs(5),
        report_interval: Duration::from_secs(60),
    }
}

fn authority_public_key() -> [u8; 32] {
    p2poolv2_config::decode_sv2_public_key(AUTHORITY_PUBLIC_KEY, "test").unwrap()
}

/// Accept one miner, answering its handshake with the test authority when
/// `noise` is set.
async fn accept(listener: &TcpListener, noise: bool) -> (Reader, Writer) {
    let (mut stream, _) = listener.accept().await.unwrap();
    if !noise {
        return wire::split(stream, None);
    }
    let secret: [u8; 32] = bitcoin::base58::decode_check(AUTHORITY_SECRET_KEY)
        .unwrap()
        .try_into()
        .unwrap();
    let responder =
        Responder::from_authority_kp(&authority_public_key(), &secret, Duration::from_secs(3600))
            .unwrap();
    let mut hello = [0u8; ELLSWIFT_ENCODING_SIZE];
    stream.read_exact(&mut hello).await.unwrap();
    let (reply, transport) = Handshake::responder(responder).step_1(hello).unwrap();
    let mut encoder = NoiseEncoder::new();
    stream
        .write_all(encoder.encode_handshake(reply).as_ref())
        .await
        .unwrap();
    let (encrypt, decrypt) = transport.split();
    wire::split(stream, Some((encoder, encrypt, decrypt)))
}

/// A stand-in pool: open a channel with a target no hash meets, hand out
/// one regtest job and return the first submission's header.
async fn serve_one_job(listener: TcpListener, noise: bool) -> bitcoin::block::Header {
    let (mut reader, mut writer) = accept(&listener, noise).await;
    let mut setup = reader.next().await.unwrap();
    assert_eq!(setup.message_type, MESSAGE_TYPE_SETUP_CONNECTION);
    let setup = SetupConnection::from_bytes(&mut setup.payload).unwrap();
    assert_eq!(setup.protocol, Protocol::MiningProtocol);
    assert_eq!((setup.min_version, setup.max_version), (2, 2));
    writer
        .send(
            wire::encode(
                SetupConnectionSuccess {
                    used_version: 2,
                    flags: 0,
                },
                MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS,
                false,
            )
            .unwrap(),
        )
        .await
        .unwrap();
    let mut open = reader.next().await.unwrap();
    assert_eq!(open.message_type, MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL);
    let open = OpenStandardMiningChannel::from_bytes(&mut open.payload).unwrap();
    assert_eq!(
        open.user_identity.as_utf8_or_hex(),
        "bchreg:qpayout.cpu,p2p=rp2pool:share"
    );
    for frame in [
        wire::encode(
            OpenStandardMiningChannelSuccess {
                request_id: open.request_id,
                channel_id: 7,
                target: U256::new(&NO_SHARES).unwrap(),
                extranonce_prefix: B032::new(&[]).unwrap(),
                group_channel_id: 0,
            },
            MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL_SUCCESS,
            false,
        ),
        wire::encode(
            NewMiningJob {
                channel_id: 7,
                job_id: 1,
                ntime_start: Sv2Option::new(None),
                version: 0x2000_0000,
                merkle_root: U256::new(&[0x66; 32]).unwrap(),
            },
            MESSAGE_TYPE_NEW_MINING_JOB,
            true,
        ),
        wire::encode(
            SetNewPrevHash {
                channel_id: 7,
                job_id: 1,
                prev_hash: U256::new(&[0x77; 32]).unwrap(),
                ntime_start: 1_700_000_000,
                nbits: REGTEST_NBITS,
            },
            MESSAGE_TYPE_MINING_SET_NEW_PREV_HASH,
            true,
        ),
    ] {
        writer.send(frame.unwrap()).await.unwrap();
    }
    let mut submit = reader.next().await.unwrap();
    assert_eq!(submit.message_type, MESSAGE_TYPE_SUBMIT_SHARES_STANDARD);
    let submit = SubmitSharesStandard::from_bytes(&mut submit.payload).unwrap();
    assert_eq!((submit.channel_id, submit.job_id), (7, 1));
    assert_eq!(submit.ntime, 1_700_000_000);
    bitcoin::block::Header {
        version: bitcoin::block::Version::from_consensus(submit.version as i32),
        prev_blockhash: bitcoin::BlockHash::from_byte_array([0x77; 32]),
        merkle_root: bitcoin::TxMerkleNode::from_byte_array([0x66; 32]),
        time: submit.ntime,
        bits: bitcoin::CompactTarget::from_consensus(REGTEST_NBITS),
        nonce: submit.nonce,
    }
}

async fn mine_one_block(noise: bool) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let pool = tokio::spawn(serve_one_job(listener, noise));
    let options = options(address, noise.then(authority_public_key));
    let miner = tokio::spawn(async move { mine(&options).await });
    let header = tokio::time::timeout(Duration::from_secs(10), pool)
        .await
        .expect("the miner submitted within 10 s")
        .unwrap();
    assert!(
        Target::from_compact(header.bits).is_met_by(header.block_hash()),
        "the submitted header meets the network target"
    );
    let ended = tokio::time::timeout(Duration::from_secs(5), miner)
        .await
        .expect("the miner ends with its connection")
        .unwrap()
        .unwrap_err()
        .to_string();
    assert!(
        ended.contains("closed the connection") || ended.contains("cannot"),
        "{ended}"
    );
}

#[tokio::test]
async fn the_miner_submits_a_block_in_plain_text() {
    mine_one_block(false).await;
}

#[tokio::test]
async fn the_miner_submits_a_block_over_noise() {
    mine_one_block(true).await;
}

#[tokio::test]
async fn the_miner_refuses_a_pool_its_key_did_not_sign() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let pool = tokio::spawn(async move {
        let _ = accept(&listener, true).await;
    });
    let other = p2poolv2_config::decode_sv2_public_key(OTHER_PUBLIC_KEY, "test").unwrap();
    let error = mine(&options(address, Some(other)))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("not signed by the pinned authority key"),
        "{error}"
    );
    pool.await.unwrap();
}

#[tokio::test]
async fn the_miner_reports_a_refused_channel() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let pool = tokio::spawn(async move {
        let (mut reader, mut writer) = accept(&listener, false).await;
        reader.next().await.unwrap();
        writer
            .send(
                wire::encode(
                    SetupConnectionSuccess {
                        used_version: 2,
                        flags: 0,
                    },
                    MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS,
                    false,
                )
                .unwrap(),
            )
            .await
            .unwrap();
        let mut open = reader.next().await.unwrap();
        let open = OpenStandardMiningChannel::from_bytes(&mut open.payload).unwrap();
        writer
            .send(
                wire::encode(
                    OpenMiningChannelError {
                        request_id: open.request_id,
                        error_code: "unknown-user".try_into().unwrap(),
                    },
                    MESSAGE_TYPE_OPEN_MINING_CHANNEL_ERROR,
                    false,
                )
                .unwrap(),
            )
            .await
            .unwrap();
        // Hold the connection until the miner has read the refusal.
        let _ = reader.next().await;
    });
    let error = mine(&options(address, None)).await.unwrap_err().to_string();
    assert_eq!(error, "the pool refused the channel: unknown-user");
    pool.await.unwrap();
}
