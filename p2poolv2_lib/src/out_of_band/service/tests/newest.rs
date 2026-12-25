// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What the notifier gets is the newest there is, sooner than anything the
//! node is asked, and once.

use super::news::{leaving, on_block_200, spend, submit_here};
use super::*;

/// A payload in the jobs is pushed out by one whose check runs while a new
/// block comes. The jobs on that block are with the miners by then, and none
/// on the old one may take their place.
#[tokio::test]
async fn clean_jobs_after_a_check_are_on_the_newest_block() {
    let node = Arc::new(
        FakeNode::default()
            .with_coin(coin(1, 0), COIN_VALUE)
            .with_coin(coin(2, 0), COIN_VALUE),
    );
    node.add_block(block_hash(101), block_hash(100), 101, Vec::new());
    let (handle, input, mut output) = running(&node, one_payload_store());
    relay(&input, &template_on(block_hash(100))).await;
    next_job(&mut output).await;
    let cheap = tx(&[coin(1, 0)], &[1_000_000]);
    let raw = vec![serialize(&cheap)];
    handle.submit(raw, Route::Local).await.unwrap();
    next_job(&mut output).await;

    node.hold_checks();
    let before = node.proposals();
    let dear = tx(&[coin(2, 0)], &[1_000]);
    let raw = vec![serialize(&dear)];
    let submitting = tokio::spawn(async move { handle.submit(raw, Route::Local).await });
    node.asked_to_check(before + 1).await;
    let next = template_on(block_hash(101));
    relay(&input, &next).await;
    assert!(Arc::ptr_eq(&next_job(&mut output).await, &next));
    node.release_checks();
    submitting.await.unwrap().unwrap();

    let NotifyCmd::Drop { template, dropped } = next_command(&mut output).await else {
        panic!("expected clean jobs");
    };
    assert!(Arc::ptr_eq(&template, &next));
    assert_eq!(dropped, vec![cheap.compute_txid()]);
    let filled = next_job(&mut output).await;
    assert_eq!(filled.previousblockhash, next.previousblockhash);
    let with_dear = vec![dear.compute_txid().to_string()];
    assert_eq!(template_txids(&filled), with_dear);
}

/// Looks at payloads without a verdict end with the one under way when a new
/// block comes: the node gives none on the old one any more.
#[tokio::test]
async fn looks_end_with_the_one_under_way_and_go_on_with_the_new_block() {
    let node = (1..=3).fold(FakeNode::default(), |node, seed| {
        node.with_coin(coin(seed, 0), COIN_VALUE)
    });
    node.add_block(block_hash(101), block_hash(100), 101, Vec::new());
    let node = Arc::new(node);
    let (handle, input, mut output) = running(&node, settings());
    relay(&input, &template_on(block_hash(100))).await;
    next_job(&mut output).await;
    *node.no_verdict.lock().unwrap() = true;
    for seed in 1..=3 {
        let raw = vec![serialize(&tx(&[coin(seed, 0)], &[1_000]))];
        let refused = handle.submit(raw, Route::Local).await;
        assert!(matches!(
            refused,
            Err(Refused::NoVerdict { kept: true, .. })
        ));
    }
    *node.no_verdict.lock().unwrap() = false;

    let before = node.proposals();
    node.hold_checks();
    relay(&input, &template_on(block_hash(100))).await;
    node.asked_to_check(before + 1).await;
    let next = template_on(block_hash(101));
    relay(&input, &next).await;
    while !Arc::ptr_eq(&next_job(&mut output).await, &next) {}
    node.release_checks();
    while next_job(&mut output).await.transactions.len() < 3 {}
    let proposed = node.proposed.lock().unwrap();
    let parents: Vec<BlockHash> = proposed[before..].iter().map(|(on, _)| *on).collect();
    assert_eq!(parents[0], block_hash(100));
    assert!(parents.len() > 3);
    assert!(parents[1..].iter().all(|on| *on == block_hash(101)));
}

/// One public transaction takes a coin of every payload in the jobs. A block
/// found on those jobs is lost, so the miners get others before the node is
/// asked what became of the payloads, and a new block waits for one of them.
#[tokio::test]
async fn clean_jobs_do_not_wait_for_what_became_of_the_payloads() {
    let (news, mut heard) = news::news();
    let (node, handle, input, mut output) = running_with(3, Some(news)).await;
    heard.fates();
    let before = node.lookups();
    let answers = node.hold_answers();
    let coins = [1, 2, 3].map(|seed| coin(seed, 0));
    handle.public_spend(tx(&coins, &[2_000]));
    let command = next_command(&mut output).await;
    assert!(matches!(command, NotifyCmd::Drop { dropped, .. } if dropped.len() == 3));

    node.asked_for(before + 1).await;
    let next = template_on(block_hash(101));
    relay(&input, &next).await;
    answers.add_permits(1);
    assert!(Arc::ptr_eq(&next_job(&mut output).await, &next));
    answers.add_permits(10);
    for _ in 0..3 {
        let settled = heard.settled.recv().await.unwrap();
        assert_eq!(settled.fate, Fate::LostRace);
    }
}

/// The last transactions of a package stand on all the others, so one of
/// them that is nowhere settles it.
#[tokio::test]
async fn what_became_of_a_large_package_takes_a_few_lookups() {
    let (node, mut service, _received, mut heard) = on_block_200(settings()).await;
    let parent = tx(&[coin(1, 0)], &[200_000; 24]);
    let children = (0..24).map(|vout| {
        let half = OutPoint::new(parent.compute_txid(), vout);
        tx(&[half], &[1_000; MAX_OWN_COINS_LOOKED_UP])
    });
    let transactions = std::iter::once(parent.clone()).chain(children).collect();
    let package = Payload::from_transactions(transactions).unwrap();
    submit_here(&mut service, &package).await.unwrap();
    heard.fates();
    let before = node.lookups();
    service
        .on_command(OutOfBandCmd::PublicSpend(tx(&[coin(1, 0)], &[2_000])))
        .await;
    assert_eq!(heard.fates(), vec![(package.id(), Fate::LostRace)]);
    assert_eq!(node.lookups() - before, MAX_OWN_COINS_LOOKED_UP);
}

/// The jobs do not change with it, and new ones cost the miners work.
#[tokio::test]
async fn a_payload_that_only_waits_sends_no_job() {
    let (_node, mut service, mut received, _heard) = on_block_200(one_payload_store()).await;
    submit_here(&mut service, &spend(1)).await.unwrap();
    assert_eq!(jobs(&mut received).len(), 2);
    let waits = leaving(coin(2, 0), 2_000);
    let accepted = submit_here(&mut service, &waits).await.unwrap();
    assert_eq!(accepted.placed, Placed::Waiting);
    assert_eq!(jobs(&mut received), Vec::<Vec<String>>::new());
}

/// Each template is filled once, with a look at what has no verdict or
/// without.
#[tokio::test]
async fn a_look_that_changes_nothing_sends_no_second_job() {
    let (node, mut service, mut received, _heard) = on_block_200(settings()).await;
    submit_here(&mut service, &spend(1)).await.unwrap();
    *node.no_verdict.lock().unwrap() = true;
    assert!(submit_here(&mut service, &spend(2)).await.is_err());
    sent(&mut received);
    let proposals = node.proposals();
    for _ in 0..2 {
        on_block(&mut service, 200).await;
    }
    assert_eq!(node.proposals(), proposals + 2);
    let filled = vec![spend(1).id().to_string()];
    assert_eq!(jobs(&mut received), vec![filled; 2]);
}

/// The relay withdraws its template when the node is away, and may send the
/// same one again.
#[tokio::test]
async fn a_template_that_was_withdrawn_is_filled_again() {
    let (_node, mut service, mut received, _heard) = on_block_200(settings()).await;
    submit_here(&mut service, &spend(1)).await.unwrap();
    let same = service.latest.clone().unwrap();
    service.on_template_command(NotifyCmd::Withdraw).await;
    sent(&mut received);
    service
        .on_template_command(NotifyCmd::SendToAll { template: same })
        .await;
    let filled = vec![spend(1).id().to_string()];
    assert_eq!(jobs(&mut received), vec![Vec::new(), filled]);
}
