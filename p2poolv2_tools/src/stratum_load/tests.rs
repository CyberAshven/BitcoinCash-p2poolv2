// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::process_stats::ProcessStats;
use super::report::{Report, percentile, rounds};
use super::{LoadOptions, next_candidate, run, user_identity};
use crate::sim::addresses::check_payout_address;
use crate::sv2_cpu_miner::wire::{self, Writer};
use crate::sv2_cpu_miner::work::Work;
use binary_sv2::{B032, Deserialize, GetSize, Serialize, Sv2Option, U256};
use bitcoin::block::{Header, Version};
use bitcoin::hashes::Hash;
use bitcoin::{BlockHash, CompactTarget, Target, TxMerkleNode};
use common_messages_sv2::{MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS, SetupConnectionSuccess};
use mining_sv2::{
    MESSAGE_TYPE_MINING_SET_NEW_PREV_HASH, MESSAGE_TYPE_NEW_MINING_JOB,
    MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL_SUCCESS, MESSAGE_TYPE_SUBMIT_SHARES_ERROR,
    MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS, NewMiningJob, OpenStandardMiningChannel,
    OpenStandardMiningChannelSuccess, SetNewPrevHash, SubmitSharesError, SubmitSharesStandard,
    SubmitSharesSuccess,
};
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};

/// Regtest's nBits: half of all hashes meet it, so a driver that did not
/// skip blocks would send some.
const REGTEST_NBITS: u32 = 0x207f_ffff;

fn regtest_work() -> Work {
    Work {
        channel_id: 1,
        job_id: 7,
        version: 0x2000_0000,
        prev_hash: [0; 32],
        merkle_root: [3; 32],
        ntime: 1_700_000_000,
        nbits: REGTEST_NBITS,
        target: [0; 32],
    }
}

#[test]
fn a_miner_has_a_regtest_payout_and_share_address() {
    let identity = user_identity(3).unwrap();
    let (payout, options) = identity.split_once(".load3,p2p=").unwrap();
    assert_eq!(check_payout_address(payout), Ok(()));
    assert!(options.starts_with("rp2pool:"), "{options}");
}

#[test]
fn two_miners_have_two_addresses() {
    let first = user_identity(0).unwrap();
    let second = user_identity(1).unwrap();
    assert_ne!(
        first.split_once('.').unwrap().0,
        second.split_once('.').unwrap().0
    );
}

/// Half of all hashes meet a regtest target, so a submission that is one
/// would send the node a block.
#[test]
fn a_candidate_is_never_a_block_and_the_next_one_differs() {
    let work = regtest_work();
    let mut nonce = 0;
    let first = next_candidate(&work, &mut nonce);
    let second = next_candidate(&work, &mut nonce);
    assert!(!work.judge(&work.header(first.ntime, first.nonce)).block);
    assert!(!work.judge(&work.header(second.ntime, second.nonce)).block);
    assert!(second.nonce > first.nonce);
}

#[test]
fn process_stats_read_past_a_command_name_with_spaces() {
    let stat = "42 (a (b) c) S 1 2 3 4 5 6 7 8 9 10 250 50 0 0 20 0 9 0 1";
    let status = "Name:\ta\nVmHWM:\t  2048 kB\nVmRSS:\t  1024 kB\n";
    assert_eq!(
        ProcessStats::parse(stat, status),
        Some(ProcessStats {
            cpu_seconds: 3.0,
            resident_kib: 1024,
            peak_kib: 2048,
        })
    );
}

#[test]
fn process_stats_need_every_field() {
    assert_eq!(ProcessStats::parse("42 (a) S 1", "VmRSS:\t1 kB\n"), None);
}

#[test]
fn a_percentile_of_nothing_is_zero() {
    assert_eq!(percentile(&[], 99), 0);
}

#[test]
fn percentiles_index_the_sorted_values() {
    let values: Vec<u32> = (0..=100).collect();
    assert_eq!(percentile(&values, 50), 50);
    assert_eq!(percentile(&values, 99), 99);
}

#[test]
fn a_round_is_measured_from_its_first_to_its_last_job() {
    let arrivals = vec![9_000_040, 10, 25, 9_000_000];
    assert_eq!(rounds(arrivals, 2), vec![15, 40]);
}

/// A round that missed a miner is a miner's own job, not a round.
#[test]
fn a_round_that_missed_a_miner_is_left_out() {
    assert_eq!(rounds(vec![10, 25, 9_000_000], 2), vec![15]);
}

/// Encode a message of the pool's side and send it.
async fn send<T: Serialize + GetSize>(
    writer: &mut Writer,
    message: T,
    message_type: u8,
    channel_message: bool,
) {
    let frame = wire::encode(message, message_type, channel_message).unwrap();
    writer.send(frame).await.unwrap();
}

/// Send job `job_id` and the tip that makes it the current one.
async fn send_job(writer: &mut Writer, job_id: u32) {
    let job = NewMiningJob {
        channel_id: 7,
        job_id,
        ntime_start: Sv2Option::new(None),
        version: 0x2000_0000,
        merkle_root: U256::new(&[0x66; 32]).unwrap(),
    };
    send(writer, job, MESSAGE_TYPE_NEW_MINING_JOB, true).await;
    let tip = SetNewPrevHash {
        channel_id: 7,
        job_id,
        prev_hash: U256::new(&[0x77; 32]).unwrap(),
        ntime_start: 1_700_000_000,
        nbits: REGTEST_NBITS,
    };
    send(writer, tip, MESSAGE_TYPE_MINING_SET_NEW_PREV_HASH, true).await;
}

/// Whether `submit`, on a job of `send_job`, is a block.
fn is_block(submit: &SubmitSharesStandard) -> bool {
    let header = Header {
        version: Version::from_consensus(submit.version as i32),
        prev_blockhash: BlockHash::from_byte_array([0x77; 32]),
        merkle_root: TxMerkleNode::from_byte_array([0x66; 32]),
        time: submit.ntime,
        bits: CompactTarget::from_consensus(REGTEST_NBITS),
        nonce: submit.nonce,
    };
    Target::from_compact(header.bits).is_met_by(header.block_hash())
}

/// A stand-in pool's side of one miner's connection: open its channel, hand
/// out job 1, refuse the miner's first submission and accept the others,
/// and hand out job 2 before the first reply. Returns the blocks the miner
/// sent, once it has left.
async fn serve_miner(stream: TcpStream) -> u64 {
    let (mut reader, mut writer) = wire::split(stream, None);
    reader.next().await.unwrap();
    let setup = SetupConnectionSuccess {
        used_version: 2,
        flags: 0,
    };
    let setup_type = MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS;
    send(&mut writer, setup, setup_type, false).await;
    let mut open = reader.next().await.unwrap();
    let open = OpenStandardMiningChannel::from_bytes(&mut open.payload).unwrap();
    let opened = OpenStandardMiningChannelSuccess {
        request_id: open.request_id,
        channel_id: 7,
        target: U256::new(&[0; 32]).unwrap(),
        extranonce_prefix: B032::new(&[]).unwrap(),
        group_channel_id: 0,
    };
    let opened_type = MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL_SUCCESS;
    send(&mut writer, opened, opened_type, false).await;
    send_job(&mut writer, 1).await;
    let mut blocks = 0;
    while let Ok(mut frame) = reader.next().await {
        let submit = SubmitSharesStandard::from_bytes(&mut frame.payload).unwrap();
        blocks += u64::from(is_block(&submit));
        let answer = if submit.sequence_number == 1 {
            send_job(&mut writer, 2).await;
            let refused = SubmitSharesError {
                channel_id: 7,
                sequence_number: submit.sequence_number,
                error_code: "difficulty-too-low".try_into().unwrap(),
            };
            wire::encode(refused, MESSAGE_TYPE_SUBMIT_SHARES_ERROR, true)
        } else {
            let accepted = SubmitSharesSuccess {
                channel_id: 7,
                last_sequence_number: submit.sequence_number,
                new_submits_accepted_count: 1,
                new_shares_sum: 1,
            };
            wire::encode(accepted, MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS, true)
        };
        // The miner leaves at the end of the run, with replies on the way.
        if writer.send(answer.unwrap()).await.is_err() {
            break;
        }
    }
    blocks
}

fn options(pool: String, connections: u32, submits_per_minute: Option<f64>) -> LoadOptions {
    LoadOptions {
        pool,
        pool_pid: std::process::id(),
        authority_public_key: None,
        connections,
        connects_per_second: 100,
        submits_per_minute,
        window: 4,
        settle: Duration::from_millis(300),
        duration: Duration::from_millis(700),
    }
}

/// Run two miners against the stand-in pool. Returns the report and the
/// blocks the miners sent.
async fn run_two_miners(submits_per_minute: Option<f64>) -> (Report, u64) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let pool = listener.local_addr().unwrap().to_string();
    let served = tokio::spawn(async move {
        let (first, _) = listener.accept().await.unwrap();
        let (second, _) = listener.accept().await.unwrap();
        let (first, second) = tokio::join!(serve_miner(first), serve_miner(second));
        first + second
    });
    let report = tokio::time::timeout(
        Duration::from_secs(20),
        run(options(pool, 2, submits_per_minute)),
    )
    .await
    .expect("the run ends")
    .unwrap();
    (report, served.await.unwrap())
}

/// Both miners stayed, each had one submission refused and others accepted,
/// and each got the job the pool handed out while they were measured.
fn assert_two_miners_measured(report: &Report) {
    let text = report.to_string();
    assert!(
        text.contains("connections           2 (0 failed)"),
        "{text}"
    );
    assert!(
        text.contains("refused               2 difficulty-too-low"),
        "{text}"
    );
    assert!(!text.contains("accepted              0\n"), "{text}");
    assert!(text.contains("jobs sent             2\n"), "{text}");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn miners_at_a_set_rate_are_measured_and_send_no_block() {
    let (report, blocks) = run_two_miners(Some(6_000.0)).await;
    assert_two_miners_measured(&report);
    assert_eq!(blocks, 0);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn miners_as_fast_as_the_pool_answers_are_measured_and_send_no_block() {
    let (report, blocks) = run_two_miners(None).await;
    assert_two_miners_measured(&report);
    assert_eq!(blocks, 0);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_miner_whose_pool_hangs_up_is_reported_as_failed() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let pool = listener.local_addr().unwrap().to_string();
    let hang_up = tokio::spawn(async move { drop(listener.accept().await.unwrap()) });
    let text = run(options(pool, 1, None)).await.unwrap().to_string();
    hang_up.await.unwrap();
    assert!(
        text.contains("connections           0 (1 failed)"),
        "{text}"
    );
    assert!(text.contains("first failure"), "{text}");
}
