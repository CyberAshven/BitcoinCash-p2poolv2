// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;
use bitcoin::hashes::Hash;
use tokio::time::advance;

const SECOND: Duration = Duration::from_secs(1);

/// Parents of a job on share `share`, all on one block.
fn on_share(share: u8) -> JobParents {
    JobParents {
        block: "00".to_string(),
        share: Some(BlockHash::from_byte_array([share; 32])),
    }
}

/// A miner that answered job 1 and then got job 2, on a new share.
fn answered_the_first_of_two() -> JobAnswers {
    let mut answers = JobAnswers::default();
    answers.given(1, on_share(1), Some(300));
    assert_eq!(answers.answered(1), None);
    answers.given(2, on_share(2), Some(6_255));
    answers
}

fn is_behind(answer: Option<JobAnswer>) -> bool {
    matches!(answer, Some(JobAnswer::Behind(_)))
}

#[tokio::test(start_paused = true)]
async fn a_miner_on_an_old_job_is_behind_after_two_minutes() {
    let mut answers = answered_the_first_of_two();
    advance(BEHIND_AFTER).await;
    assert!(is_behind(answers.answered(1)));
}

#[tokio::test(start_paused = true)]
async fn a_miner_on_an_old_job_is_not_behind_a_second_earlier() {
    let mut answers = answered_the_first_of_two();
    advance(BEHIND_AFTER - SECOND).await;
    assert_eq!(answers.answered(1), None);
}

#[tokio::test(start_paused = true)]
async fn the_time_counts_from_the_first_move_left_unanswered() {
    let mut answers = answered_the_first_of_two();
    advance(BEHIND_AFTER - SECOND).await;
    answers.given(3, on_share(3), Some(6_255));
    advance(SECOND).await;
    assert!(is_behind(answers.answered(1)));
}

#[tokio::test(start_paused = true)]
async fn a_miner_behind_is_told_the_newest_jobs_coinbase_size() {
    let mut answers = answered_the_first_of_two();
    answers.given(3, on_share(2), Some(6_289));
    advance(BEHIND_AFTER).await;
    let Some(JobAnswer::Behind(behind)) = answers.answered(1) else {
        panic!("a miner two minutes on an old job is behind");
    };
    assert_eq!(behind.coinbase_size, Some(6_289));
}

#[tokio::test(start_paused = true)]
async fn since_is_when_the_first_unanswered_job_went_out() {
    let mut answers = answered_the_first_of_two();
    advance(BEHIND_AFTER * 5).await;
    let Some(JobAnswer::Behind(behind)) = answers.answered(1) else {
        panic!("a miner ten minutes on an old job is behind");
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    assert!((599..=601).contains(&(now - behind.since)));
}

#[tokio::test(start_paused = true)]
async fn a_miner_that_stays_behind_is_said_once() {
    let mut answers = answered_the_first_of_two();
    advance(BEHIND_AFTER).await;
    assert!(is_behind(answers.answered(1)));
    advance(BEHIND_AFTER).await;
    assert_eq!(answers.answered(1), None);
}

#[tokio::test(start_paused = true)]
async fn an_answer_to_a_newer_job_catches_up() {
    let mut answers = answered_the_first_of_two();
    advance(BEHIND_AFTER).await;
    let Some(JobAnswer::Behind(behind)) = answers.answered(1) else {
        panic!("a miner two minutes on an old job is behind");
    };
    assert_eq!(answers.behind(), Some(behind));
    assert_eq!(answers.answered(2), Some(JobAnswer::CaughtUp(behind)));
    assert_eq!(answers.behind(), None);
}

#[tokio::test(start_paused = true)]
async fn a_miner_that_was_never_behind_does_not_catch_up() {
    let mut answers = answered_the_first_of_two();
    assert_eq!(answers.answered(2), None);
}

/// The job before a refresh is as good as the refresh: a Job Declaration
/// client stays on its own job while the share chain stands.
#[tokio::test(start_paused = true)]
async fn a_miner_that_skips_new_transactions_is_not_behind() {
    let mut answers = JobAnswers::default();
    answers.given(1, on_share(1), Some(300));
    assert_eq!(answers.answered(1), None);
    for job_id in 2..=40 {
        advance(SECOND * 10).await;
        answers.given(job_id, on_share(1), Some(300));
        assert_eq!(answers.answered(1), None);
    }
}

#[tokio::test(start_paused = true)]
async fn a_new_block_under_the_same_share_is_a_move() {
    let mut answers = JobAnswers::default();
    answers.given(1, on_share(1), Some(300));
    assert_eq!(answers.answered(1), None);
    let on_the_next_block = JobParents {
        block: "01".to_string(),
        ..on_share(1)
    };
    answers.given(2, on_the_next_block, Some(300));
    advance(BEHIND_AFTER).await;
    assert!(is_behind(answers.answered(1)));
}

/// The miner takes up job 2 only after job 3 went out and stays there. If
/// every miner of the chain does, no further job comes.
#[tokio::test(start_paused = true)]
async fn a_move_during_the_change_to_a_job_still_counts() {
    let mut answers = answered_the_first_of_two();
    answers.given(3, on_share(3), Some(6_255));
    assert_eq!(answers.answered(2), None);
    advance(BEHIND_AFTER).await;
    assert!(is_behind(answers.answered(2)));
}

#[tokio::test(start_paused = true)]
async fn a_slow_miner_that_follows_the_jobs_is_not_behind() {
    let mut answers = answered_the_first_of_two();
    for job in 3..=20 {
        advance(BEHIND_AFTER).await;
        answers.given(u32::from(job), on_share(job), Some(300));
        assert_eq!(answers.answered(u32::from(job)), None);
    }
}

#[tokio::test(start_paused = true)]
async fn a_miner_that_was_silent_through_many_moves_is_not_behind() {
    let mut answers = answered_the_first_of_two();
    for job in 3..=200 {
        answers.given(u32::from(job), on_share(job), Some(300));
        advance(SECOND * 10).await;
    }
    assert!(answers.moves.len() <= MAX_MOVES);
    assert_eq!(answers.answered(200), None);
}

#[tokio::test(start_paused = true)]
async fn job_ids_count_on_past_their_wrap() {
    let mut answers = JobAnswers::default();
    answers.given(u32::MAX, on_share(1), None);
    assert_eq!(answers.answered(u32::MAX), None);
    answers.given(0, on_share(2), None);
    advance(BEHIND_AFTER).await;
    assert_eq!(answers.answered(0), None);
}
