// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;
use tokio::time::{advance, timeout};

const SECOND: Duration = Duration::from_secs(1);
const VALUE: u64 = 312_500_000;

fn just_given() -> Refresh {
    let mut refresh = Refresh::default();
    refresh.given(VALUE);
    refresh
}

#[tokio::test(start_paused = true)]
async fn new_transactions_wait_within_the_interval() {
    let mut refresh = just_given();
    advance(REFRESH_INTERVAL - SECOND).await;
    assert!(refresh.holds(VALUE));
}

#[tokio::test(start_paused = true)]
async fn new_transactions_go_out_after_the_interval() {
    let mut refresh = just_given();
    advance(REFRESH_INTERVAL).await;
    assert!(!refresh.holds(VALUE));
}

#[tokio::test(start_paused = true)]
async fn a_template_worth_one_percent_more_goes_out_at_once() {
    assert!(!just_given().holds(VALUE + VALUE / 100));
}

#[tokio::test(start_paused = true)]
async fn a_template_worth_a_satoshi_less_than_that_waits() {
    assert!(just_given().holds(VALUE + VALUE / 100 - 1));
}

#[tokio::test(start_paused = true)]
async fn a_template_worth_less_waits() {
    assert!(just_given().holds(VALUE - 1));
}

#[tokio::test(start_paused = true)]
async fn the_first_template_does_not_wait() {
    assert!(!Refresh::default().holds(VALUE));
}

#[tokio::test(start_paused = true)]
async fn what_waits_is_due_an_interval_after_the_last_job() {
    let mut refresh = just_given();
    advance(SECOND * 50).await;
    assert!(refresh.holds(VALUE));
    assert!(timeout(SECOND * 9, refresh.due()).await.is_err());
    assert!(timeout(SECOND * 2, refresh.due()).await.is_ok());
}

#[tokio::test(start_paused = true)]
async fn nothing_is_due_while_nothing_waits() {
    let refresh = just_given();
    assert!(timeout(REFRESH_INTERVAL * 10, refresh.due()).await.is_err());
}

#[tokio::test(start_paused = true)]
async fn a_new_job_takes_along_what_waited() {
    let mut refresh = just_given();
    assert!(refresh.holds(VALUE));
    refresh.given(VALUE);
    assert!(timeout(REFRESH_INTERVAL * 10, refresh.due()).await.is_err());
}

#[tokio::test(start_paused = true)]
async fn withdrawn_work_leaves_nothing_waiting() {
    let mut refresh = just_given();
    assert!(refresh.holds(VALUE));
    refresh.withdrawn();
    assert!(timeout(REFRESH_INTERVAL * 10, refresh.due()).await.is_err());
}
