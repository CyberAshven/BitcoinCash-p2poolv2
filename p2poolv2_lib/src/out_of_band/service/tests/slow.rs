// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! A node that takes long over a check, or gives no answer to one.

use super::*;

/// Enough for the bar of a check that takes [`PROPOSAL_TIMEOUT`].
const MUCH: u64 = 100_000_000;

/// The answer to a check the node does not get through.
const TOO_SLOW: Option<(Duration, Verdict)> = Some((PROPOSAL_TIMEOUT, Verdict::TooSlow));

/// A service with a template whose node has coins 1 and 2, worth [`MUCH`]
/// each.
async fn with_two_coins() -> (Arc<FakeNode>, OutOfBand, mpsc::Receiver<NotifyCmd>) {
    let node = Arc::new(
        FakeNode::default()
            .with_coin(coin(1, 0), MUCH)
            .with_coin(coin(2, 0), MUCH),
    );
    let (mut service, mut received) = service(Arc::clone(&node));
    refresh(&mut service, &[]).await;
    sent(&mut received);
    (node, service, received)
}

/// The payload that spends coin `seed`.
fn spend(seed: u8) -> Transaction {
    tx(&[coin(seed, 0)], &[1_000])
}

/// No answer, after `lost`.
fn no_answer(lost: Duration) -> Option<(Duration, Verdict)> {
    Some((lost, Verdict::NoVerdict("node busy".to_string())))
}

/// Kept for another look, it would hold up the node with every template, and
/// the payloads beside it would be in no job.
#[tokio::test(start_paused = true)]
async fn a_payload_whose_check_takes_too_long_is_refused_and_not_tried_again() {
    let (node, mut service, mut received) = with_two_coins().await;
    submit(&mut service, &spend(1)).await.unwrap();
    sent(&mut received);
    node.answer_next([TOO_SLOW]);
    let reason = "the node did not get through its check in 10 seconds";
    assert_eq!(
        submit(&mut service, &spend(2)).await,
        Err(Refused::Rules(reason.to_string()))
    );
    let status = service.status();
    assert_eq!((status.held, status.waiting, status.unchecked), (1, 0, 0));

    let proposals = node.proposals();
    for _ in 0..3 {
        refresh(&mut service, &[]).await;
    }
    let with_the_other = vec![spend(1).compute_txid().to_string()];
    assert_eq!(jobs(&mut received), vec![with_the_other; 3]);
    assert_eq!(node.proposals(), proposals);
}

/// The node may have gone on with the check, and be through it at once the
/// next time. Other nodes are not.
#[tokio::test(start_paused = true)]
async fn a_payload_that_took_too_long_once_pays_for_the_whole_limit() {
    let (node, mut service, _received) = with_two_coins().await;
    node.answer_next([TOO_SLOW]);
    assert!(submit(&mut service, &spend(1)).await.is_err());
    let accepted = submit(&mut service, &spend(1)).await.unwrap();
    assert_eq!(accepted.check_ms, 10_000);
}

#[tokio::test]
async fn a_whole_block_may_take_longer_to_check_than_a_payload_alone() {
    let (node, mut service, _received) = with_two_coins().await;
    submit(&mut service, &spend(1)).await.unwrap();
    let proposed = node.proposed.lock().unwrap();
    let limits: Vec<Duration> = proposed.iter().map(|(_, within)| *within).collect();
    assert_eq!(limits, vec![PROPOSAL_TIMEOUT, WHOLE_BLOCK_TIMEOUT]);
}

/// Whether the node is asked for a check again `later`, once it took `lost`
/// to give no answer to one. The payload waits for its check until then.
async fn is_asked_again(lost: Duration, later: Duration) -> bool {
    let (node, mut service, _received) = with_two_coins().await;
    node.answer_next([no_answer(lost)]);
    let refused = submit(&mut service, &spend(1)).await;
    assert!(matches!(
        refused,
        Err(Refused::NoVerdict { kept: true, .. })
    ));
    tokio::time::advance(later).await;
    refresh(&mut service, &[]).await;
    let is_asked = node.proposals() > 1;
    let status = service.status();
    assert_eq!(status.held, usize::from(is_asked));
    assert_eq!(status.unchecked, usize::from(!is_asked));
    is_asked
}

const MOMENT: Duration = Duration::from_millis(1);

#[tokio::test(start_paused = true)]
async fn a_node_that_gave_no_answer_is_left_alone_for_three_times_as_long() {
    let rest = 3 * PROPOSAL_TIMEOUT;
    assert!(!is_asked_again(PROPOSAL_TIMEOUT, rest - MOMENT).await);
    assert!(is_asked_again(PROPOSAL_TIMEOUT, rest).await);
}

/// It held nobody up.
#[tokio::test(start_paused = true)]
async fn a_node_that_gave_no_answer_within_a_second_is_asked_again_at_once() {
    assert!(is_asked_again(Duration::from_millis(990), Duration::ZERO).await);
    assert!(!is_asked_again(Duration::from_secs(1), Duration::ZERO).await);
}

/// Whether a block with a held payload is checked again `later`, once the
/// node did not get through its check. Until then the plain template goes
/// out, and a new payload waits for its check.
async fn is_block_checked_again(later: Duration) -> bool {
    let (node, mut service, mut received) = with_two_coins().await;
    node.answer_next([None, Some((WHOLE_BLOCK_TIMEOUT, Verdict::TooSlow))]);
    submit(&mut service, &spend(1)).await.unwrap();
    assert_eq!(jobs(&mut received), Vec::<Vec<String>>::new());
    let refused = submit(&mut service, &spend(2)).await;
    assert!(matches!(
        refused,
        Err(Refused::NoVerdict { kept: true, .. })
    ));
    assert_eq!(node.proposals(), 2);

    tokio::time::advance(later).await;
    refresh(&mut service, &[]).await;
    let is_checked = node.proposals() > 2;
    let filled = jobs(&mut received).pop().unwrap();
    assert_eq!(filled.len(), if is_checked { 2 } else { 0 });
    is_checked
}

#[tokio::test(start_paused = true)]
async fn a_block_whose_check_takes_too_long_is_tried_again_after_a_minute() {
    let minute = Duration::from_secs(60);
    assert!(!is_block_checked_again(minute - MOMENT).await);
    assert!(is_block_checked_again(minute).await);
}

/// A block is not valid with a payload that may run too many SigChecks, and
/// the node gives no answer on the payload alone: it may be the one at fault.
/// It is not left out of the next block for its SigChecks.
#[tokio::test(start_paused = true)]
async fn a_payload_is_not_left_out_for_a_check_without_an_answer() {
    let public = [(tx(&[coin(3, 0)], &[1_000]), 500)];
    for answer in [no_answer(PROPOSAL_TIMEOUT), TOO_SLOW] {
        let (node, mut service, mut received, large) = holding_large_scripts(&[], 1_418).await;
        let is_left_out = |service: &OutOfBand| {
            let held = service.held.get(&large.compute_txid()).unwrap();
            held.sig_checks_over > 0
        };
        sent(&mut received);
        node.answer_next([None, answer]);
        refresh(&mut service, &public).await;
        assert!(!is_left_out(&service));
        // The next one is checked again, and the node answers this time.
        tokio::time::advance(3 * PROPOSAL_TIMEOUT).await;
        refresh(&mut service, &public).await;
        assert!(is_left_out(&service));
        let sizes: Vec<usize> = jobs(&mut received).iter().map(Vec::len).collect();
        assert_eq!(sizes, vec![1, 1]);
    }
}
