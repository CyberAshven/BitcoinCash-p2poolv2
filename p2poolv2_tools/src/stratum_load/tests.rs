// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::process_stats::ProcessStats;
use super::report::{percentile, rounds};
use super::{next_candidate, user_identity};
use crate::sim::addresses::check_payout_address;
use crate::sv2_cpu_miner::work::Work;

fn regtest_work() -> Work {
    Work {
        channel_id: 1,
        job_id: 7,
        version: 0x2000_0000,
        prev_hash: [0; 32],
        merkle_root: [3; 32],
        ntime: 1_700_000_000,
        nbits: 0x207f_ffff,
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
