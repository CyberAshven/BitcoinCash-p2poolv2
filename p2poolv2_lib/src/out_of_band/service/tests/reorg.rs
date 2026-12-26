// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What a reorg does to payloads whose coins, or whose block, it undoes.

use super::news::{leaving, on_block_200, spend, submit_here};
use super::*;

/// Block 201 mines a payload, and a second one spends its coin. Then block
/// 211 takes the place of 201 without the first one, and mines `rivals`
/// payloads that kept the second one waiting for room. The second one is
/// kept and in no job until block 212 mines the first one after all; and
/// each is told as `placed` and mined, and as nothing else.
async fn both_are_mined_after_a_reorg(rivals: u8, placed: Placed) {
    let two = OutOfBandSettings {
        max_held_bytes: 2 * one_payload_store().max_held_bytes,
        ..settings()
    };
    let (node, mut service, mut received, mut heard) = on_block_200(two).await;
    let first = leaving(coin(1, 0), 2_000_000);
    let second = leaving(OutPoint::new(first.id(), 0), 1_000);
    let rivals: Vec<Payload> = (0..rivals).map(|rival| spend(2 + rival)).collect();
    submit_here(&mut service, &first).await.unwrap();
    node.publish(&first.transactions()[0], 1);
    node.add_block(block_hash(201), block_hash(200), 201, vec![first.id()]);
    on_block(&mut service, 201).await;
    for payload in rivals.iter().chain([&second]) {
        submit_here(&mut service, payload).await.unwrap();
    }
    heard.fates();
    sent(&mut received);

    node.unpublish(&first.transactions()[0]);
    let mined = rivals.iter().map(Payload::id).collect();
    node.add_block(block_hash(211), block_hash(200), 201, mined);
    node.inactive.lock().unwrap().insert(block_hash(201));
    let template = template_at(block_hash(211), 202);
    service
        .on_template_command(NotifyCmd::SendToAll { template })
        .await;
    let fates = heard.fates();
    assert!(
        matches!(
            &fates[0],
            (id, Fate::Accepted(accepted)) if *id == first.id() && accepted.placed == placed
        ),
        "{fates:?}"
    );
    let mined_rivals = |fate: &Fate| *fate == Fate::Mined { height: 201 };
    assert!(fates[1..].iter().all(|(_, fate)| mined_rivals(fate)));
    assert_eq!(fates.len(), 1 + rivals.len());
    let commands = sent(&mut received);
    assert!(filled_with(&commands, first.id()));
    assert!(!filled_with(&commands, second.id()));

    node.publish(&first.transactions()[0], 1);
    node.add_block(block_hash(212), block_hash(211), 202, vec![first.id()]);
    let template = template_at(block_hash(212), 203);
    service
        .on_template_command(NotifyCmd::SendToAll { template })
        .await;
    let mined = (first.id(), Fate::Mined { height: 202 });
    assert_eq!(heard.fates(), vec![mined]);
    assert!(filled_with(&sent(&mut received), second.id()));
}

/// Its coin comes back with the first one, so it has lost no race.
#[tokio::test]
async fn a_held_payload_on_a_coin_of_an_undone_block_waits_for_it() {
    both_are_mined_after_a_reorg(0, Placed::Held).await;
}

#[tokio::test]
async fn a_waiting_payload_on_a_coin_of_an_undone_block_waits_on() {
    both_are_mined_after_a_reorg(2, Placed::Waiting).await;
}

/// The transaction of its coin went back into the mempool, and a block may
/// hold it again.
#[tokio::test]
async fn a_payload_that_waits_for_room_waits_for_its_coin_too() {
    let (node, mut service, _received, mut heard) = on_block_200(one_payload_store()).await;
    let (first, second) = (spend(1), leaving(coin(2, 0), 2_000));
    for payload in [&first, &second] {
        submit_here(&mut service, payload).await.unwrap();
    }
    heard.fates();
    node.confirm(&coin(2, 0), 0);
    node.add_block(block_hash(201), block_hash(200), 201, vec![first.id()]);
    on_block(&mut service, 201).await;
    let mined = (first.id(), Fate::Mined { height: 201 });
    assert_eq!(heard.fates(), vec![mined]);
    assert_eq!((service.status().held, service.status().waiting), (0, 1));

    node.confirm(&coin(2, 0), 1);
    node.add_block(block_hash(202), block_hash(201), 202, Vec::new());
    on_block(&mut service, 202).await;
    assert_eq!((service.status().held, service.status().waiting), (1, 0));
    assert_eq!(heard.fates(), Vec::new());
}
