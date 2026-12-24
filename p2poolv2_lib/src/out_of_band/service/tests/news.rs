// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What the service tells the notes task, and the claims notes come with.

use super::*;

/// What the service has told.
pub struct Heard {
    pub settled: mpsc::UnboundedReceiver<Settled>,
    pub tip: watch::Receiver<Option<Tip>>,
    pub mined: mpsc::UnboundedReceiver<MinedPayload>,
}

impl Heard {
    /// The payloads settled since the last call, in order.
    pub fn fates(&mut self) -> Vec<(Txid, Fate)> {
        let mut fates = Vec::new();
        while let Ok(Settled { id, fate }) = self.settled.try_recv() {
            fates.push((id, fate));
        }
        fates
    }
}

/// Where a service tells its news, and what is heard there.
pub fn news() -> (News, Heard) {
    let (settled, settled_rx) = mpsc::unbounded_channel();
    let (tip, tip_rx) = watch::channel(None);
    let (mined, mined_rx) = mpsc::unbounded_channel();
    let news = News {
        settled,
        tip,
        mined,
    };
    let heard = Heard {
        settled: settled_rx,
        tip: tip_rx,
        mined: mined_rx,
    };
    (news, heard)
}

/// Listen to `service`.
pub fn listen(service: &mut OutOfBand) -> Heard {
    let (news, heard) = news();
    service.send_news_to(news);
    heard
}

/// A listened-to service on block 200 whose node has coins 1 to 3.
pub async fn on_block_200(
    settings: OutOfBandSettings,
) -> (Arc<FakeNode>, OutOfBand, mpsc::Receiver<NotifyCmd>, Heard) {
    let node = Arc::new(
        FakeNode::default()
            .with_coin(coin(1, 0), COIN_VALUE)
            .with_coin(coin(2, 0), COIN_VALUE)
            .with_coin(coin(3, 0), COIN_VALUE),
    );
    block_with_commits(&node, 200, Vec::new());
    let (mut service, received) = service_with(Arc::clone(&node), settings);
    let heard = listen(&mut service);
    on_block(&mut service, 200).await;
    (node, service, received, heard)
}

/// A spend of coin `seed` that pays [`FEE`].
pub fn spend(seed: u8) -> Payload {
    leaving(coin(seed, 0), 1_000)
}

/// A spend of `spent` that leaves `left` of it.
pub fn leaving(spent: OutPoint, left: u64) -> Payload {
    Payload::from_transactions(vec![tx(&[spent], &[left])]).unwrap()
}

/// Hand `payload` in to stay on this node.
pub async fn submit_here(service: &mut OutOfBand, payload: &Payload) -> Result<Accepted, Refused> {
    submit_payload(service, payload.clone(), Route::Local, None).await
}

const FEE: u64 = COIN_VALUE - 1_000;

/// A true claim for `payload`, expiring at 210.
fn claim(payload: &Payload) -> Claim {
    Claim {
        id: payload.id(),
        fee: FEE,
        size: payload.size() as u32,
        expiry: 210,
    }
}

async fn submit_note(
    service: &mut OutOfBand,
    payload: &Payload,
    claim: Claim,
) -> Result<Accepted, Refused> {
    submit_payload(service, payload.clone(), Route::Note, Some(claim)).await
}

#[tokio::test]
async fn every_tip_is_told_and_its_end() {
    let (node, mut service, _received, mut heard) = on_block_200(settings()).await;
    let first = heard.tip.borrow_and_update().clone().unwrap();
    assert_eq!(first.next_height, 201);
    assert_eq!(first.reward, 312_500_000);
    assert_eq!(first.interval, Duration::from_secs(600));
    assert_eq!(first.largest_payload, 31_998_919);
    assert_eq!(first.commits, Vec::new());

    let payload = tx(&[coin(1, 0)], &[1_000]);
    let note = note_for(&payload, 210);
    block_with_commits(&node, 201, vec![commit_tx(coin(9, 0), note, 10_000)]);
    service.settings.coinbase_size.set(2_370);
    on_block(&mut service, 201).await;
    let second = heard.tip.borrow_and_update().clone().unwrap();
    assert_eq!(second.next_height, 202);
    assert_eq!(second.largest_payload, 31_998_919 - 2_370);
    assert_eq!(second.commits.len(), 1);
    assert_eq!(second.commits[0].note, note);
    assert_eq!(second.commits[0].burned, 10_000);

    service.on_template_command(NotifyCmd::Withdraw).await;
    assert_eq!(*heard.tip.borrow_and_update(), None);
}

/// The answer to a submission without a reply comes as news, and so does
/// one with a reply. Sending a held payload once more is none.
#[tokio::test]
async fn an_answer_is_news_once() {
    let (_node, mut service, _received, mut heard) = on_block_200(settings()).await;
    let payload = spend(1);
    assert!(
        service
            .on_command(OutOfBandCmd::Submit {
                payload: payload.clone(),
                route: Route::Note,
                claim: Some(claim(&payload)),
                is_for_pool: false,
                reply: None,
            })
            .await
    );
    let fates = heard.fates();
    assert!(
        matches!(&fates[..], [(id, Fate::Accepted(accepted))]
            if *id == payload.id() && accepted.fee == FEE && accepted.placed == Placed::Held),
        "{fates:?}"
    );
    assert!(matches!(
        submit_payload(&mut service, payload, Route::Local, None).await,
        Err(Refused::Held(_))
    ));
    assert_eq!(heard.fates(), Vec::new());

    let other = spend(2);
    let accepted = submit_payload(&mut service, other.clone(), Route::Local, None)
        .await
        .unwrap();
    assert_eq!(heard.fates(), vec![(other.id(), Fate::Accepted(accepted))]);
}

/// The claimed size is exact and the claimed fee at most what the payload
/// pays. A false claim costs the node no proposal.
#[tokio::test]
async fn a_claim_must_be_true_of_the_payload() {
    let payload = spend(1);
    let truth = claim(&payload);
    let cases = [
        (truth, true),
        (
            Claim {
                size: truth.size - 1,
                ..truth
            },
            false,
        ),
        (
            Claim {
                size: truth.size + 1,
                ..truth
            },
            false,
        ),
        (
            Claim {
                fee: truth.fee - 1,
                ..truth
            },
            true,
        ),
        (
            Claim {
                fee: truth.fee + 1,
                ..truth
            },
            false,
        ),
    ];
    for (claim, is_true) in cases {
        let (node, mut service, _received, mut heard) = on_block_200(settings()).await;
        let outcome = submit_note(&mut service, &payload, claim).await;
        if is_true {
            assert_eq!(outcome.unwrap().fee, FEE, "{claim:?}");
        } else {
            let refused = outcome.unwrap_err();
            assert!(matches!(refused, Refused::FalseClaim(_)), "{refused:?}");
            assert_eq!(heard.fates(), vec![(payload.id(), Fate::Refused(refused))]);
            assert_eq!(node.proposals(), 0);
            assert!(service.claims.is_empty());
        }
    }
}

/// A note for a payload held already is held against what is known of it,
/// with no further check.
#[tokio::test]
async fn a_note_for_a_held_payload_is_answered_from_the_store() {
    let (node, mut service, _received, _heard) = on_block_200(settings()).await;
    let payload = spend(1);
    let first = submit_payload(&mut service, payload.clone(), Route::Local, None)
        .await
        .unwrap();
    let proposals = node.proposals();
    assert_eq!(
        submit_note(&mut service, &payload, claim(&payload)).await,
        Ok(first)
    );
    let false_claim = Claim {
        fee: FEE + 1,
        ..claim(&payload)
    };
    assert!(matches!(
        submit_note(&mut service, &payload, false_claim).await,
        Err(Refused::FalseClaim(_))
    ));
    assert_eq!(node.proposals(), proposals);
    assert_eq!(service.status().held, 1);
    // It came from the operator first, so no note's expiry ends it.
    assert!(service.claims.is_empty());
}

/// A service on block 201, which holds `payload` and whose newest block has an
/// envelope for it that is good until 230.
async fn holding_what_an_envelope_names(
    payload: &Payload,
    check_time: Duration,
) -> (Arc<FakeNode>, OutOfBand, mpsc::Receiver<NotifyCmd>, Heard) {
    let (node, mut service, received, heard) = on_block_200(settings()).await;
    *node.check_time.lock().unwrap() = Some(check_time);
    submit_note(&mut service, payload, claim(payload))
        .await
        .unwrap();
    let note = note_for(&payload.transactions()[0], 230);
    block_with_commits(&node, 201, vec![commit_tx(coin(9, 0), note, 10_000)]);
    on_block(&mut service, 201).await;
    (node, service, received, heard)
}

/// Its price is burned, so it is announced, and not checked twice.
#[tokio::test]
async fn an_envelope_for_a_held_payload_is_answered_from_the_store() {
    let payload = spend(1);
    let (node, mut service, _received, _heard) =
        holding_what_an_envelope_names(&payload, Duration::from_millis(1)).await;
    let proposals = node.proposals();
    let accepted = submit_payload(&mut service, payload.clone(), Route::Envelope, None)
        .await
        .unwrap();
    assert_eq!((accepted.id, accepted.fee), (payload.id(), FEE));
    assert_eq!(node.proposals(), proposals);
    assert_eq!(service.status().held, 1);
}

/// The note it came with ends before what the envelope paid for.
#[tokio::test]
async fn an_envelope_keeps_a_held_payload_until_its_own_expiry() {
    let payload = spend(1);
    let (_node, mut service, _received, _heard) =
        holding_what_an_envelope_names(&payload, Duration::from_millis(1)).await;
    submit_payload(&mut service, payload.clone(), Route::Envelope, None)
        .await
        .unwrap();
    service.expire(230);
    assert_eq!(service.status().held, 1);
    service.expire(231);
    assert_eq!(service.status().held, 0);
}

/// An envelope's payload has to pay twice what one with a note does.
#[tokio::test]
async fn a_held_payload_that_pays_too_little_for_an_envelope_stays_as_it_came() {
    let payload = spend(1);
    let (_node, mut service, _received, _heard) =
        holding_what_an_envelope_names(&payload, Duration::from_secs(1)).await;
    let refused = submit_payload(&mut service, payload.clone(), Route::Envelope, None).await;
    assert!(
        matches!(refused, Err(Refused::UnderBar { fee: FEE, .. })),
        "{refused:?}"
    );
    assert_eq!(service.status().held, 1);
    assert_eq!(service.claims[&payload.id()].expiry, 210);
}

/// One who cannot spend the coin learns nothing of the payload that does.
#[tokio::test]
async fn a_rival_handed_in_here_is_told_only_after_its_check() {
    let (node, mut service, _received, _heard) = on_block_200(settings()).await;
    submit_payload(&mut service, spend(1), Route::Local, None)
        .await
        .unwrap();
    let rival = Payload::from_transactions(vec![tx(&[coin(1, 0)], &[2_000])]).unwrap();
    node.invalid.lock().unwrap().insert(rival.id());
    let refused = submit_as(&mut service, rival.clone(), Route::Local, None, true).await;
    assert!(matches!(refused, Err(Refused::Invalid(_))), "{refused:?}");
    node.invalid.lock().unwrap().clear();
    let refused = submit_as(&mut service, rival, Route::Local, None, true).await;
    assert!(matches!(refused, Err(Refused::Held(_))), "{refused:?}");
}

/// Nor does one the node was too busy to check at first.
#[tokio::test]
async fn a_rival_without_a_verdict_is_told_only_after_its_check() {
    let (node, mut service, _received, mut heard) = on_block_200(settings()).await;
    submit_payload(&mut service, spend(1), Route::Local, None)
        .await
        .unwrap();
    let rival = Payload::from_transactions(vec![tx(&[coin(1, 0)], &[2_000])]).unwrap();
    *node.no_verdict.lock().unwrap() = true;
    let refused = submit_as(&mut service, rival.clone(), Route::Local, None, true).await;
    assert!(
        matches!(refused, Err(Refused::NoVerdict { kept: true, .. })),
        "{refused:?}"
    );
    *node.no_verdict.lock().unwrap() = false;
    node.invalid.lock().unwrap().insert(rival.id());
    heard.fates();
    block_with_commits(&node, 201, Vec::new());
    on_block(&mut service, 201).await;
    let fates = heard.fates();
    assert!(
        matches!(
            &fates[..],
            [(id, Fate::Refused(Refused::Invalid(_)))] if *id == rival.id()
        ),
        "{fates:?}"
    );
}

/// What the pool sends costs no look when a rival is here.
#[tokio::test]
async fn a_rival_from_the_pool_is_refused_before_its_check() {
    let (node, mut service, _received, _heard) = on_block_200(settings()).await;
    submit_payload(&mut service, spend(1), Route::Local, None)
        .await
        .unwrap();
    let proposals = node.proposals();
    let rival = Payload::from_transactions(vec![tx(&[coin(1, 0)], &[2_000])]).unwrap();
    let refused = submit_payload(&mut service, rival, Route::Local, None).await;
    assert!(matches!(refused, Err(Refused::Held(_))), "{refused:?}");
    assert_eq!(node.proposals(), proposals);
}

#[tokio::test]
async fn a_notes_payload_leaves_after_its_expiry() {
    let (node, mut service, _received, mut heard) = on_block_200(settings()).await;
    let payload = spend(1);
    let until_202 = Claim {
        expiry: 202,
        ..claim(&payload)
    };
    submit_note(&mut service, &payload, until_202)
        .await
        .unwrap();
    heard.fates();
    block_with_commits(&node, 201, Vec::new());
    on_block(&mut service, 201).await;
    assert_eq!(service.status().held, 1);
    assert_eq!(heard.fates(), Vec::new());
    block_with_commits(&node, 202, Vec::new());
    on_block(&mut service, 202).await;
    assert_eq!(service.status().held, 0);
    assert_eq!(heard.fates(), vec![(payload.id(), Fate::Gone)]);
    assert!(service.claims.is_empty());
}

#[tokio::test]
async fn a_mined_payload_is_news_and_needs_no_miner_again() {
    let (node, mut service, _received, mut heard) = on_block_200(settings()).await;
    let payload = spend(1);
    submit_note(&mut service, &payload, claim(&payload))
        .await
        .unwrap();
    heard.fates();
    node.add_block(block_hash(201), block_hash(200), 201, vec![payload.id()]);
    node.spend(&coin(1, 0));
    on_block(&mut service, 201).await;
    assert_eq!(
        heard.fates(),
        vec![(payload.id(), Fate::Mined { height: 201 })]
    );
    assert_eq!(
        heard.mined.try_recv(),
        Ok(MinedPayload {
            id: payload.id(),
            fee: FEE,
            size: payload.size(),
            taken_at: 201,
            mined_at: 201,
            block: block_hash(201),
        })
    );
    let proposals = node.proposals();
    assert!(matches!(
        submit_note(&mut service, &payload, claim(&payload)).await,
        Err(Refused::AlreadyPublic { .. })
    ));
    assert_eq!(node.proposals(), proposals);
}

/// Another miner's block may hold a payload that waits here for room.
#[tokio::test]
async fn a_waiting_payload_mined_by_another_node_is_news() {
    let (node, mut service, _received, mut heard) = on_block_200(one_payload_store()).await;
    submit_payload(&mut service, spend(1), Route::Local, None)
        .await
        .unwrap();
    // Pays one satoshi less, so it does not push the first out.
    let waiting = Payload::from_transactions(vec![tx(&[coin(2, 0)], &[1_001])]).unwrap();
    assert_eq!(
        submit_payload(&mut service, waiting.clone(), Route::Local, None)
            .await
            .unwrap()
            .placed,
        Placed::Waiting
    );
    heard.fates();
    node.add_block(block_hash(201), block_hash(200), 201, vec![waiting.id()]);
    node.spend(&coin(2, 0));
    on_block(&mut service, 201).await;
    assert_eq!(
        heard.fates(),
        vec![(waiting.id(), Fate::Mined { height: 201 })]
    );
    assert_eq!(service.status().waiting, 0);
    assert_eq!(service.status().held, 1);
}

/// A payload whose coin is spent lost a race, unless its own outputs show
/// that it is what spent it.
#[tokio::test]
async fn a_payload_in_the_chain_already_is_no_lost_race() {
    for is_public in [false, true] {
        let (node, mut service, _received, _heard) = on_block_200(settings()).await;
        let payload = spend(1);
        node.spend(&coin(1, 0));
        if is_public {
            node.coins.lock().unwrap().insert(
                OutPoint::new(payload.id(), 0),
                Coin {
                    value: 1_000,
                    script_pubkey: other_script(),
                    confirmations: 1,
                },
            );
        }
        let refused = submit_note(&mut service, &payload, claim(&payload))
            .await
            .unwrap_err();
        assert_eq!(
            matches!(refused, Refused::AlreadyPublic { .. }),
            is_public,
            "{refused:?}"
        );
        assert_eq!(matches!(refused, Refused::LostRace(_)), !is_public);
        assert!(service.claims.is_empty());
    }
}

/// The same for a held payload whose coin the public mempool spends.
#[tokio::test]
async fn a_held_payload_that_became_public_is_no_lost_race() {
    let payload = spend(1);
    let rival = tx(&[coin(1, 0)], &[2_000]);
    for (public, fates) in [
        (payload.transactions()[0].clone(), Vec::new()),
        (rival, vec![(payload.id(), Fate::LostRace)]),
    ] {
        let (_node, mut service, _received, mut heard) = on_block_200(settings()).await;
        submit_note(&mut service, &payload, claim(&payload))
            .await
            .unwrap();
        heard.fates();
        service.on_command(OutOfBandCmd::PublicSpend(public)).await;
        assert_eq!(service.status().held, 0);
        assert_eq!(heard.fates(), fates);
    }
}

/// Coin 1 split in two by a parent, and a child on each half.
fn package() -> Payload {
    let parent = tx(&[coin(1, 0)], &[2_000_000, 2_000_000]);
    let child = |vout: u32| tx(&[OutPoint::new(parent.compute_txid(), vout)], &[1_000]);
    let (first, second) = (child(0), child(1));
    Payload::from_transactions(vec![parent, first, second]).unwrap()
}

/// A service on block 200 that holds [`package`].
pub async fn holding_a_package() -> (
    Arc<FakeNode>,
    OutOfBand,
    mpsc::Receiver<NotifyCmd>,
    Heard,
    Payload,
) {
    let (node, mut service, received, mut heard) = on_block_200(settings()).await;
    let package = package();
    submit_payload(&mut service, package.clone(), Route::Local, None)
        .await
        .unwrap();
    heard.fates();
    (node, service, received, heard, package)
}

/// How a first look at [`package`] ends once its transactions are public,
/// each with this many confirmations.
async fn refused_when_public(confirmations: [Option<u32>; 3]) -> Refused {
    let (node, mut service, _received, _heard) = on_block_200(settings()).await;
    let package = package();
    for (transaction, confirmations) in package.transactions().iter().zip(confirmations) {
        if let Some(confirmations) = confirmations {
            node.publish(transaction, confirmations);
        }
    }
    submit_payload(&mut service, package, Route::Local, None)
        .await
        .unwrap_err()
}

/// The rest can be mined without it, but not the package.
#[tokio::test]
async fn a_package_with_only_its_parent_public_has_lost_a_race() {
    let refused = refused_when_public([Some(0), None, None]).await;
    let parent = package().txids()[0];
    assert!(
        matches!(&refused, Refused::LostRace(reason) if reason.contains(&parent.to_string())),
        "{refused:?}"
    );
}

#[tokio::test]
async fn a_package_with_one_child_not_public_has_lost_a_race() {
    let refused = refused_when_public([Some(1), Some(1), None]).await;
    assert!(matches!(refused, Refused::LostRace(_)), "{refused:?}");
}

#[tokio::test]
async fn a_package_in_the_chain_was_mined_with_its_last_transaction() {
    let refused = refused_when_public([Some(3), Some(3), Some(2)]).await;
    assert!(
        matches!(
            refused,
            Refused::AlreadyPublic {
                mined_at: Some(199),
                ..
            }
        ),
        "{refused:?}"
    );
}

#[tokio::test]
async fn a_package_partly_in_the_mempool_is_public_and_not_mined() {
    let refused = refused_when_public([Some(2), Some(2), Some(0)]).await;
    assert!(
        matches!(refused, Refused::AlreadyPublic { mined_at: None, .. }),
        "{refused:?}"
    );
}

/// A block had it before the news of it came.
#[tokio::test]
async fn a_payload_that_is_mined_is_known_with_its_block_whenever_its_spend_was_heard_of() {
    let (node, mut service, _received, _heard) = on_block_200(settings()).await;
    let payload = spend(1);
    let public = payload.transactions()[0].clone();
    node.publish(&public, 2);
    service.on_command(OutOfBandCmd::PublicSpend(public)).await;
    let refused = submit_note(&mut service, &payload, claim(&payload)).await;
    assert!(
        matches!(
            refused,
            Err(Refused::AlreadyPublic {
                mined_at: Some(199),
                ..
            })
        ),
        "{refused:?}"
    );
}

/// A parent with change, and a child that is all data.
fn data_package() -> Payload {
    let parent = tx(&[coin(1, 0)], &[2_000_000, 1_000]);
    let mut child = tx(&[OutPoint::new(parent.compute_txid(), 0)], &[0]);
    child.output[0].script_pubkey = ScriptBuf::new_op_return([7; 4]);
    Payload::from_transactions(vec![parent, child]).unwrap()
}

/// The child leaves no coin to find it by, but the coin it spends is gone.
#[tokio::test]
async fn a_package_that_ends_in_data_is_public_once_its_parents_coin_is_spent() {
    let (node, mut service, _received, _heard) = on_block_200(settings()).await;
    let package = data_package();
    node.publish(&package.transactions()[0], 1);
    node.spend(&package.transactions()[1].input[0].previous_output);
    let refused = submit_payload(&mut service, package, Route::Local, None).await;
    assert!(
        matches!(refused, Err(Refused::AlreadyPublic { mined_at: None, .. })),
        "{refused:?}"
    );
}

#[tokio::test]
async fn a_package_that_ends_in_data_is_not_public_while_its_parents_coin_is_left() {
    let (node, mut service, _received, _heard) = on_block_200(settings()).await;
    let package = data_package();
    node.publish(&package.transactions()[0], 1);
    let refused = submit_payload(&mut service, package, Route::Local, None).await;
    assert!(matches!(refused, Err(Refused::LostRace(_))), "{refused:?}");
}

#[tokio::test]
async fn a_held_package_whose_parent_is_published_has_lost_a_race() {
    let (_node, mut service, _received, mut heard, package) = holding_a_package().await;
    let parent = package.transactions()[0].clone();
    service.on_command(OutOfBandCmd::PublicSpend(parent)).await;
    assert_eq!(service.status().held, 0);
    assert_eq!(heard.fates(), vec![(package.id(), Fate::LostRace)]);
}

#[tokio::test]
async fn a_block_with_only_a_parent_has_not_mined_the_package() {
    let (node, mut service, _received, mut heard, package) = holding_a_package().await;
    let parent = package.txids()[0];
    node.add_block(block_hash(201), block_hash(200), 201, vec![parent]);
    node.publish(&package.transactions()[0], 1);
    on_block(&mut service, 201).await;
    assert_eq!(heard.fates(), vec![(package.id(), Fate::LostRace)]);
    assert!(heard.mined.try_recv().is_err());
    assert_eq!(service.status().held, 0);
}

/// The parent went into the block before, with the children in the mempool.
/// Their fee is not this package's to count: they may have come alone too.
#[tokio::test]
async fn a_package_mined_in_two_blocks_is_mined_with_the_second() {
    let (node, mut service, _received, mut heard, package) = holding_a_package().await;
    let txids = package.txids().to_vec();
    node.add_block(block_hash(201), block_hash(200), 201, vec![txids[0]]);
    for transaction in package.transactions() {
        node.publish(transaction, 0);
    }
    on_block(&mut service, 201).await;
    assert_eq!(heard.fates(), Vec::new());
    node.add_block(
        block_hash(202),
        block_hash(201),
        202,
        vec![txids[1], txids[2]],
    );
    on_block(&mut service, 202).await;
    assert_eq!(
        heard.fates(),
        vec![(package.id(), Fate::Mined { height: 202 })]
    );
    assert!(heard.mined.try_recv().is_err());
}

/// Kept in case a reorg brings its coin back, it is still no lost race.
#[tokio::test]
async fn a_payload_that_became_public_needs_no_miner_when_sent_again() {
    let (_node, mut service, _received, _heard) = on_block_200(settings()).await;
    let payload = spend(1);
    submit_payload(&mut service, payload.clone(), Route::Local, None)
        .await
        .unwrap();
    let public = payload.transactions()[0].clone();
    service.on_command(OutOfBandCmd::PublicSpend(public)).await;
    let again = submit_payload(&mut service, payload, Route::Local, None).await;
    assert!(
        matches!(again, Err(Refused::AlreadyPublic { mined_at: None, .. })),
        "{again:?}"
    );
}

/// A service on block 200 that holds a payload block 201 mines, which the
/// node cannot give.
async fn mined_in_a_missing_block() -> (
    Arc<FakeNode>,
    OutOfBand,
    mpsc::Receiver<NotifyCmd>,
    Heard,
    Payload,
) {
    let (node, mut service, received, mut heard) = on_block_200(settings()).await;
    let payload = spend(1);
    submit_payload(&mut service, payload.clone(), Route::Local, None)
        .await
        .unwrap();
    heard.fates();
    node.add_block(block_hash(201), block_hash(200), 201, vec![payload.id()]);
    node.publish(&payload.transactions()[0], 1);
    node.missing.lock().unwrap().insert(block_hash(201));
    on_block(&mut service, 201).await;
    (node, service, received, heard, payload)
}

#[tokio::test]
async fn a_block_the_node_could_not_give_is_read_with_the_next_tip() {
    let (node, mut service, _received, mut heard, payload) = mined_in_a_missing_block().await;
    assert_eq!(heard.fates(), Vec::new());
    node.missing.lock().unwrap().clear();
    node.add_block(block_hash(202), block_hash(201), 202, Vec::new());
    on_block(&mut service, 202).await;
    assert_eq!(
        heard.fates(),
        vec![(payload.id(), Fate::Mined { height: 201 })]
    );
}

/// Three tips are left unread, and the fourth is where the service goes on.
#[tokio::test]
async fn a_block_the_node_never_gives_is_given_up_on() {
    let (node, mut service, _received, _heard, _payload) = mined_in_a_missing_block().await;
    let read_up_to = |service: &OutOfBand| service.chain.back().unwrap().height;
    for n in [202, 203] {
        node.add_block(block_hash(n), block_hash(n - 1), n, Vec::new());
        on_block(&mut service, n).await;
    }
    assert_eq!(read_up_to(&service), 200);
    node.add_block(block_hash(204), block_hash(203), 204, Vec::new());
    on_block(&mut service, 204).await;
    assert_eq!(read_up_to(&service), 204);
    assert_eq!(service.unread_tips, 0);
}

/// A coin found spent on the next template is a lost race too, told once.
#[tokio::test]
async fn a_coin_found_spent_is_a_lost_race_once() {
    let (node, mut service, _received, mut heard) = on_block_200(settings()).await;
    let payload = spend(1);
    submit_note(&mut service, &payload, claim(&payload))
        .await
        .unwrap();
    heard.fates();
    node.spend(&coin(1, 0));
    for n in [201, 202] {
        block_with_commits(&node, n, Vec::new());
        on_block(&mut service, n).await;
    }
    assert_eq!(heard.fates(), vec![(payload.id(), Fate::LostRace)]);
}

/// Without a verdict the claim is kept with the payload, and judged when
/// the node answers.
#[tokio::test]
async fn a_payload_without_a_verdict_is_judged_by_its_claim_later() {
    for (fee, is_true) in [(FEE, true), (FEE + 1, false)] {
        let node = Arc::new(FakeNode::default().with_coin(coin(1, 0), COIN_VALUE));
        block_with_commits(&node, 200, Vec::new());
        let (mut service, _received) = service(Arc::clone(&node));
        let mut heard = listen(&mut service);
        let payload = spend(1);
        let claim = Claim {
            fee,
            ..claim(&payload)
        };
        let refused = submit_note(&mut service, &payload, claim)
            .await
            .unwrap_err();
        assert!(
            matches!(refused, Refused::NoVerdict { kept: true, .. }),
            "{refused:?}"
        );
        assert_eq!(heard.fates(), vec![(payload.id(), Fate::Refused(refused))]);
        assert_eq!(service.claims.len(), 1);
        on_block(&mut service, 200).await;
        let fates = heard.fates();
        assert_eq!(fates.len(), 1);
        assert_eq!(matches!(fates[0].1, Fate::Accepted(_)), is_true);
        assert_eq!(
            matches!(fates[0].1, Fate::Refused(Refused::FalseClaim(_))),
            !is_true
        );
        assert_eq!(service.status().held, usize::from(is_true));
    }
}

/// A note does not lower the bar of a payload that came in an envelope
/// first and has no verdict yet.
#[tokio::test]
async fn a_payload_without_a_verdict_keeps_its_first_route() {
    let (node, mut service, _received, payload) = committed_on_block_200(210).await;
    let payload = Payload::from_transactions(vec![payload]).unwrap();
    *node.no_verdict.lock().unwrap() = true;
    for (route, claim) in [
        (Route::Envelope, None),
        (Route::Note, Some(claim(&payload))),
    ] {
        assert!(matches!(
            submit_payload(&mut service, payload.clone(), route, claim).await,
            Err(Refused::NoVerdict { kept: true, .. })
        ));
    }
    *node.no_verdict.lock().unwrap() = false;
    let accepted = submit_payload(&mut service, payload.clone(), Route::Local, None)
        .await
        .unwrap();
    assert_eq!(
        service.held.get(&accepted.id).unwrap().route,
        Route::Envelope
    );
    assert_eq!(service.envelopes.len(), 1);
}

/// What pushes a payload out of the service for no fault of its own.
#[tokio::test]
async fn a_payload_no_longer_kept_is_gone() {
    // A full waiting store forgets the payload paying least.
    let mut full = one_payload_store();
    full.max_waiting_bytes = full.max_held_bytes;
    let (_node, mut service, _received, mut heard) = on_block_200(full).await;
    let paying = |seed: u8, output: u64| {
        Payload::from_transactions(vec![tx(&[coin(seed, 0)], &[output])]).unwrap()
    };
    let (best, middle, least) = (paying(1, 1_000), paying(2, 2_000), paying(3, 3_000));
    for payload in [&best, &least, &middle] {
        submit_payload(&mut service, payload.clone(), Route::Local, None)
            .await
            .unwrap();
    }
    assert_eq!(service.status().waiting, 1);
    let gone: Vec<Txid> = heard
        .fates()
        .into_iter()
        .filter(|(_, fate)| *fate == Fate::Gone)
        .map(|(id, _)| id)
        .collect();
    assert_eq!(gone, vec![least.id()]);

    // The node finds the whole block invalid with it.
    let (node, mut service, _received, mut heard) = on_block_200(settings()).await;
    submit_payload(&mut service, best.clone(), Route::Local, None)
        .await
        .unwrap();
    heard.fates();
    node.invalid.lock().unwrap().insert(best.id());
    block_with_commits(&node, 201, Vec::new());
    on_block(&mut service, 201).await;
    assert_eq!(service.status().held, 0);
    assert_eq!(heard.fates(), vec![(best.id(), Fate::Gone)]);
}

/// The loser of a same-block draw is gone, held or waiting.
#[tokio::test]
async fn the_loser_of_a_draw_is_gone() {
    let (winner, loser) = draw_pair(block_hash(201), coin(1, 0));
    let (node, mut service, _received, mut heard) = on_block_200(settings()).await;
    block_with_commits(
        &node,
        201,
        vec![
            commit_tx(coin(9, 0), note_for(&winner, 210), 10_000),
            commit_tx(coin(10, 0), note_for(&loser, 210), 10_000),
        ],
    );
    on_block(&mut service, 201).await;
    submit_by(&mut service, &loser, Route::Envelope)
        .await
        .unwrap();
    heard.fates();
    submit_by(&mut service, &winner, Route::Envelope)
        .await
        .unwrap();
    let fates = heard.fates();
    assert_eq!(fates.len(), 2);
    assert_eq!(fates[0], (loser.compute_txid(), Fate::Gone));
    assert!(
        matches!(&fates[1], (id, Fate::Accepted(_)) if *id == winner.compute_txid()),
        "{fates:?}"
    );
}

/// Bytes that are no payload never reach the service.
#[tokio::test]
async fn bytes_that_are_no_payload_are_refused_at_the_door() {
    let (handle, mut commands) = OutOfBandHandle::new();
    assert!(matches!(
        handle.submit(vec![vec![0x02]], Route::Local).await,
        Err(Refused::NotAPayload(_))
    ));
    assert!(commands.try_recv().is_err());
    drop(commands);
    let raw = vec![serialize(&spend(1).transactions()[0])];
    assert_eq!(
        handle.submit(raw, Route::Local).await,
        Err(Refused::stopped())
    );
    assert!(
        !handle
            .submit_for_news(spend(1), Route::Note, None, false)
            .await
    );
}
