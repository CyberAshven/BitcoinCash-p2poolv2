// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Payloads whose coins the public mempool spends: the jobs that hold them,
//! the room they leave, and the double-spend proofs.

use super::news::{holding_a_package, leaving, on_block_200, spend, submit_here};
use super::*;

/// The commands sent once the node gives a template on the same block with
/// `public` in it.
async fn commands_after(
    service: &mut OutOfBand,
    received: &mut mpsc::Receiver<NotifyCmd>,
    public: &[Transaction],
) -> Vec<NotifyCmd> {
    sent(received);
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: template_with(200, public),
        })
        .await;
    sent(received)
}

/// Whether `commands` are one template and no clean jobs.
fn is_one_template(commands: &[NotifyCmd]) -> bool {
    matches!(commands, [NotifyCmd::SendToAll { .. }])
}

/// The node has taken the payload itself, so a block found on those jobs is
/// good. Its lookups may tell so later than its template.
#[tokio::test]
async fn jobs_with_a_payload_the_next_template_holds_itself_stay() {
    for is_coin_spent in [true, false] {
        let (node, mut service, mut received, _heard) = on_block_200(settings()).await;
        let payload = spend(1);
        submit_here(&mut service, &payload).await.unwrap();
        assert_eq!(service.status().in_work, 1);
        if is_coin_spent {
            node.spend(&coin(1, 0));
        }
        let public = payload.transactions();
        let commands = commands_after(&mut service, &mut received, public).await;
        assert!(is_one_template(&commands));
        assert_eq!(service.status(), OutOfBandStatus::default());
    }
}

/// While one of its transactions is not public, a payment can still take the
/// coins of that one.
#[tokio::test]
async fn jobs_with_a_package_stay_once_all_of_it_is_public_and_not_before() {
    for count in [2, 3] {
        let (node, mut service, mut received, _heard, package) = holding_a_package().await;
        node.spend(&coin(1, 0));
        let public = &package.transactions()[..count];
        let commands = commands_after(&mut service, &mut received, public).await;
        if count == 3 {
            assert!(is_one_template(&commands));
        } else {
            assert!(matches!(
                &commands[..],
                [NotifyCmd::Drop { dropped, .. }] if dropped[..] == *package.txids()
            ));
        }
    }
}

/// The feed tells of a package's transactions one after another.
#[tokio::test]
async fn jobs_with_a_package_go_when_the_feed_tells_of_its_parent() {
    let (_node, mut service, mut received, _heard, package) = holding_a_package().await;
    sent(&mut received);
    let parent = package.transactions()[0].clone();
    service.on_command(OutOfBandCmd::PublicSpend(parent)).await;
    let commands = sent(&mut received);
    assert!(matches!(
        &commands[..],
        [NotifyCmd::Drop { dropped, .. }] if dropped[..] == *package.txids()
    ));
}

/// Room for one held payload, and for one that waits.
fn room_for_one_each() -> OutOfBandSettings {
    let one = one_payload_store();
    OutOfBandSettings {
        max_waiting_bytes: one.max_held_bytes,
        ..one
    }
}

/// What pays less than [`spend`], and so waits for its room.
fn cheaper(seed: u8) -> Payload {
    leaving(coin(seed, 0), 2_000)
}

/// It is remembered until a block holds it, which takes no room from the one
/// that waits.
#[tokio::test]
async fn a_payload_that_became_public_leaves_its_room_to_the_one_that_waits() {
    let (node, mut service, _received, mut heard) = on_block_200(room_for_one_each()).await;
    let (first, second) = (spend(1), cheaper(2));
    for payload in [&first, &second] {
        submit_here(&mut service, payload).await.unwrap();
    }
    heard.fates();
    let public = first.transactions()[0].clone();
    node.publish(&public, 0);
    service.on_command(OutOfBandCmd::PublicSpend(public)).await;
    assert_eq!(heard.fates(), Vec::new());

    node.add_block(block_hash(201), block_hash(200), 201, vec![first.id()]);
    on_block(&mut service, 201).await;
    let mined = (first.id(), Fate::Mined { height: 201 });
    assert_eq!(heard.fates(), vec![mined]);
    assert!(service.held.get(&second.id()).is_some());
}

/// Waiting for room, it might wait for long.
#[tokio::test]
async fn a_waiting_payload_is_told_at_once_that_its_coin_is_spent() {
    let (_node, mut service, mut received, mut heard) = on_block_200(one_payload_store()).await;
    let waits = cheaper(2);
    for payload in [&spend(1), &waits] {
        submit_here(&mut service, payload).await.unwrap();
    }
    assert_eq!(service.status().waiting, 1);
    heard.fates();
    sent(&mut received);
    service
        .on_command(OutOfBandCmd::PublicSpend(tx(&[coin(2, 0)], &[3_000])))
        .await;
    assert_eq!(heard.fates(), vec![(waits.id(), Fate::LostRace)]);
    assert_eq!((service.status().held, service.status().waiting), (1, 0));
    // No job had it.
    assert!(sent(&mut received).is_empty());
    let again = submit_here(&mut service, &waits).await;
    assert!(matches!(again, Err(Refused::LostRace(_))), "{again:?}");
}

/// Whoever sends one that pays no more than what is here already is not told
/// that this node has it.
#[tokio::test]
async fn a_payload_no_store_has_room_for_is_to_be_sent_again() {
    for (left, is_kept) in [(2_001, false), (2_000, false), (1_999, true)] {
        let (_node, mut service, _received, _heard) = on_block_200(room_for_one_each()).await;
        let waits = cheaper(2);
        for payload in [&spend(1), &waits] {
            submit_here(&mut service, payload).await.unwrap();
        }
        let third = leaving(coin(3, 0), left);
        let answer = submit_here(&mut service, &third).await;
        if is_kept {
            assert_eq!(answer.unwrap().placed, Placed::Waiting);
        } else {
            let no_room = "there is no room for it: what is here pays as much per byte or more";
            assert_eq!(answer, Err(Refused::no_verdict(no_room)));
        }
        let kept = [&third, &waits].map(|payload| service.waiting_payloads.contains(&payload.id()));
        assert_eq!(kept, [is_kept, !is_kept]);
        assert_eq!(service.status().held, 1);
    }
}

#[tokio::test]
async fn an_envelope_no_store_has_room_for_leaves_nothing_behind() {
    let (node, mut service, _received, _heard) = on_block_200(room_for_one_each()).await;
    for payload in [&spend(1), &cheaper(2)] {
        submit_here(&mut service, payload).await.unwrap();
    }
    let third = tx(&[coin(3, 0)], &[2_001]);
    let commit = commit_tx(coin(9, 0), note_for(&third, 210), 10_000);
    block_with_commits(&node, 201, vec![commit]);
    on_block(&mut service, 201).await;
    let refused = submit_by(&mut service, &third, Route::Envelope).await;
    assert!(matches!(
        refused,
        Err(Refused::NoVerdict { kept: false, .. })
    ));
    assert!(service.envelopes.is_empty());
}

fn lost(payload: &Payload) -> (Txid, Fate) {
    (payload.id(), Fate::LostRace)
}

/// One public transaction spends the coins of the held payload and of the one
/// that waits, and only one of them can be remembered. The other is not told
/// as merely forgotten: the key of a note pays for a lost race.
#[tokio::test]
async fn payloads_that_lose_their_coins_together_have_all_lost_a_race() {
    let (_node, mut service, _received, mut heard) = on_block_200(room_for_one_each()).await;
    let (first, second) = (spend(1), cheaper(2));
    for payload in [&first, &second] {
        submit_here(&mut service, payload).await.unwrap();
    }
    heard.fates();
    let coins = [coin(1, 0), coin(2, 0)];
    service
        .on_command(OutOfBandCmd::PublicSpend(tx(&coins, &[3_000])))
        .await;
    assert_eq!(heard.fates(), vec![lost(&first), lost(&second)]);
    let kept = [&first, &second].map(|payload| service.waiting_payloads.contains(&payload.id()));
    assert_eq!(kept, [false, true]);
}

/// Two payloads, in the order in which the store lets them go.
fn two_payloads() -> [Payload; 2] {
    let mut two = [spend(1), spend(2)];
    two.sort_by_key(Payload::id);
    two
}

/// Two held payloads, both coins of which a public transaction spends while
/// the template on the next block waits. That one is taken before it is told
/// what became of the second payload.
async fn told_with_the_next_block(mines_the_second: bool) -> (Payload, Vec<(Txid, Fate)>) {
    let (node, mut service, _received, mut heard) = on_block_200(settings()).await;
    let [first, second] = two_payloads();
    for payload in [&first, &second] {
        submit_here(&mut service, payload).await.unwrap();
    }
    heard.fates();
    let mined = Vec::from_iter(mines_the_second.then_some(second.id()));
    node.add_block(block_hash(201), block_hash(200), 201, mined);
    service.waiting = Some(template_at(block_hash(201), 202));
    let coins = [coin(1, 0), coin(2, 0)];
    for spent in &coins {
        node.spend(spent);
    }
    service
        .on_command(OutOfBandCmd::PublicSpend(tx(&coins, &[2_000])))
        .await;
    assert_eq!(heard.fates(), vec![lost(&first)]);
    let next = service.waiting.take().unwrap();
    service.on_template(next, true).await;
    (second, heard.fates())
}

#[tokio::test]
async fn what_became_of_the_rest_is_told_with_the_next_block() {
    let (second, fates) = told_with_the_next_block(false).await;
    assert_eq!(fates, vec![lost(&second)]);
}

#[tokio::test]
async fn a_payload_the_next_block_mined_is_told_as_nothing_else() {
    let (second, fates) = told_with_the_next_block(true).await;
    assert_eq!(fates, vec![(second.id(), Fate::Mined { height: 201 })]);
}

/// Another one that lost its coin took its place among those remembered
/// before it was told, so no block that mines it will be noticed.
#[tokio::test]
async fn a_payload_that_became_public_and_is_not_remembered_is_gone() {
    let two = OutOfBandSettings {
        max_held_bytes: 2 * one_payload_store().max_held_bytes,
        ..settings()
    };
    let (node, mut service, _received, mut heard) = on_block_200(two).await;
    let [first, public] = two_payloads();
    for payload in [&first, &public] {
        submit_here(&mut service, payload).await.unwrap();
    }
    node.publish(&public.transactions()[0], 0);
    let coins = HashSet::from([coin(1, 0), coin(2, 0)]);
    let removed = service.held.remove_spending(&coins);
    service.remember_spent(removed, &coins);
    let large = Payload::from_transactions(vec![tx(&[coin(3, 0)], &[1_000; 3])]).unwrap();
    submit_here(&mut service, &large).await.unwrap();
    heard.fates();
    service
        .on_command(OutOfBandCmd::PublicSpend(tx(&[coin(3, 0)], &[2_000])))
        .await;
    let gone = (public.id(), Fate::Gone);
    assert_eq!(heard.fates(), vec![lost(&first), gone, lost(&large)]);
}

/// The proof for `spent` of a payload and the payment that came first.
fn proof(spent: OutPoint, payload: &Transaction, payment: &Transaction) -> DoubleSpendProof {
    let script = signing_key().p2pkh_script();
    DoubleSpendProof::build(spent, &script, payload, payment).unwrap()
}

/// A node without the feed hears of a payment from its next template, and its
/// lookups tell the coin as spent by then.
#[tokio::test]
async fn a_payment_in_the_next_template_sends_the_proof_without_the_feed() {
    let node = node_with_p2pkh_coin(coin(1, 0));
    let (mut service, mut received, mut proofs) = proving_service(Arc::clone(&node));
    on_block(&mut service, 200).await;
    let payload = p2pkh_spend(coin(1, 0), 1_000);
    submit(&mut service, &payload).await.unwrap();
    let payment = p2pkh_spend(coin(1, 0), 2_000);
    node.spend(&coin(1, 0));
    let public = std::slice::from_ref(&payment);
    commands_after(&mut service, &mut received, public).await;
    assert_eq!(service.status().held, 0);
    let expected = proof(coin(1, 0), &payload, &payment);
    assert_eq!(proofs_sent(&mut proofs), vec![expected]);
}

/// A payload that waits for room is looked at once there is some, and the
/// payment is found then.
#[tokio::test]
async fn a_payment_found_when_there_is_room_again_sends_the_proof() {
    let script = signing_key().p2pkh_script();
    let node = Arc::new(
        FakeNode::default()
            .with_locked_coin(coin(1, 0), COIN_VALUE, script.clone())
            .with_locked_coin(coin(2, 0), COIN_VALUE, script),
    );
    let first = p2pkh_spend(coin(1, 0), 1_000);
    let waits = p2pkh_spend(coin(2, 0), 1_000_000);
    let one = OutOfBandSettings {
        max_held_bytes: first.total_size().max(waits.total_size()) as u64,
        ..settings()
    };
    let (mut service, _received) = service_with(Arc::clone(&node), one);
    let (proofs_tx, mut proofs) = mpsc::channel(8);
    service.send_proofs_to(proofs_tx);
    on_block(&mut service, 200).await;
    for payload in [&first, &waits] {
        submit(&mut service, payload).await.unwrap();
    }
    assert_eq!(service.status().waiting, 1);

    let payment = p2pkh_spend(coin(2, 0), 2_000);
    node.spend(&coin(2, 0));
    let mined = vec![first.compute_txid()];
    node.add_block(block_hash(201), block_hash(200), 201, mined);
    let template = template_with(201, std::slice::from_ref(&payment));
    service
        .on_template_command(NotifyCmd::SendToAll { template })
        .await;
    assert_eq!(service.status(), OutOfBandStatus::default());
    let expected = proof(coin(2, 0), &waits, &payment);
    assert_eq!(proofs_sent(&mut proofs), vec![expected]);
}

/// Only a P2PKH coin has a proof, and here the first coin is none.
#[tokio::test]
async fn a_payment_of_two_coins_sends_the_proof_for_the_one_that_has_one() {
    let node = Arc::new(
        FakeNode::default()
            .with_coin(coin(1, 0), COIN_VALUE)
            .with_locked_coin(coin(2, 0), COIN_VALUE, signing_key().p2pkh_script()),
    );
    let coins = [coin(1, 0), coin(2, 0)];
    let spending_both = |left: u64| signed(tx(&coins, &[left]), 1, COIN_VALUE);
    let (mut service, mut received, mut proofs) = proving_service(Arc::clone(&node));
    on_block(&mut service, 200).await;
    let payload = spending_both(1_000);
    submit(&mut service, &payload).await.unwrap();
    for spent in &coins {
        node.spend(spent);
    }
    let payment = spending_both(2_000);
    let public = std::slice::from_ref(&payment);
    commands_after(&mut service, &mut received, public).await;
    let expected = proof(coin(2, 0), &payload, &payment);
    assert_eq!(proofs_sent(&mut proofs), vec![expected]);
}
