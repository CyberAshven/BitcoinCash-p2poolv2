// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use crate::out_of_band::test_support::{coin, other_script, template, tx};
use async_trait::async_trait;
use bitcoin::consensus::serialize;
use bitcoin::{Block, Transaction};
use std::collections::HashSet;
use std::sync::Mutex;

/// A node that knows `coins`, finds a proposal holding any of `invalid`
/// invalid, knows which txids each block mined and the parent and height
/// of each block in `parents`, and has every block on its active chain but
/// those in `inactive`.
#[derive(Default)]
struct FakeNode {
    coins: Mutex<HashMap<OutPoint, Coin>>,
    invalid: Mutex<HashSet<Txid>>,
    mined: Mutex<HashMap<BlockHash, Vec<Txid>>>,
    parents: Mutex<HashMap<BlockHash, (BlockHash, u32)>>,
    inactive: Mutex<HashSet<BlockHash>>,
    /// Median times past by block; a block without one has none.
    times: Mutex<HashMap<BlockHash, i64>>,
    /// Ticks by block, as BCHN with CHIP-2025-03 and Knuth give them.
    ticks: Mutex<HashMap<BlockHash, i64>>,
    proposals: Mutex<usize>,
    claims: Mutex<Vec<u64>>,
    no_verdict: Mutex<bool>,
    /// When set, a proposal waits for this before its verdict.
    gate: Mutex<Option<Arc<tokio::sync::Notify>>>,
}

impl FakeNode {
    fn with_coin(self, outpoint: OutPoint, value: u64) -> Self {
        self.coins.lock().unwrap().insert(
            outpoint,
            Coin {
                value,
                script_pubkey: other_script(),
                confirmations: 6,
            },
        );
        self
    }

    fn spend(&self, outpoint: &OutPoint) {
        self.coins.lock().unwrap().remove(outpoint);
    }

    fn proposals(&self) -> usize {
        *self.proposals.lock().unwrap()
    }

    /// Block `hash` at `height` on `parent`, mining `txids`.
    fn add_block(&self, hash: BlockHash, parent: BlockHash, height: u32, txids: Vec<Txid>) {
        self.parents.lock().unwrap().insert(hash, (parent, height));
        self.mined.lock().unwrap().insert(hash, txids);
    }
}

#[async_trait]
impl OutOfBandNode for FakeNode {
    async fn coin(&self, outpoint: OutPoint) -> Result<Option<Coin>, String> {
        Ok(self.coins.lock().unwrap().get(&outpoint).cloned())
    }

    async fn propose(&self, block: &Block) -> Verdict {
        *self.proposals.lock().unwrap() += 1;
        self.claims
            .lock()
            .unwrap()
            .push(block.txdata[0].output[0].value.to_sat());
        let gate = self.gate.lock().unwrap().clone();
        if let Some(gate) = gate {
            gate.notified().await;
        }
        if *self.no_verdict.lock().unwrap() {
            return Verdict::NoVerdict("node busy".to_string());
        }
        let invalid = self.invalid.lock().unwrap();
        if block
            .txdata
            .iter()
            .any(|transaction| invalid.contains(&transaction.compute_txid()))
        {
            Verdict::Invalid("mandatory-script-verify-flag-failed".to_string())
        } else {
            Verdict::Valid(Duration::from_millis(3))
        }
    }

    async fn block(&self, hash: BlockHash, txids: bool) -> Result<ChainBlock, String> {
        let txids = if txids {
            self.mined
                .lock()
                .unwrap()
                .get(&hash)
                .cloned()
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let parent = self.parents.lock().unwrap().get(&hash).copied();
        Ok(ChainBlock {
            txids,
            previous: parent.map(|(parent, _)| parent),
            height: parent.map_or(0, |(_, height)| height),
            active: !self.inactive.lock().unwrap().contains(&hash),
            ticks: self.ticks.lock().unwrap().get(&hash).copied(),
            median_time_past: self.times.lock().unwrap().get(&hash).copied(),
        })
    }
}

fn settings() -> OutOfBandSettings {
    OutOfBandSettings {
        bar: BarSettings::default(),
        room: Room::default(),
        max_inputs: rules::DEFAULT_MAX_INPUTS,
        max_held_bytes: crate::out_of_band::held::DEFAULT_MAX_HELD_BYTES,
        max_waiting_bytes: crate::out_of_band::kept::DEFAULT_MAX_WAITING_BYTES,
        max_unchecked_bytes: crate::out_of_band::kept::DEFAULT_MAX_UNCHECKED_BYTES,
        network: BitcoinCashNetwork::Regtest,
    }
}

const COIN_VALUE: u64 = 5_000_000;

fn service(node: Arc<FakeNode>) -> (OutOfBand, mpsc::Receiver<NotifyCmd>) {
    service_with(node, settings())
}

fn service_with(
    node: Arc<FakeNode>,
    settings: OutOfBandSettings,
) -> (OutOfBand, mpsc::Receiver<NotifyCmd>) {
    let (output, received) = mpsc::channel(64);
    (OutOfBand::new(node, settings, output), received)
}

fn sent(received: &mut mpsc::Receiver<NotifyCmd>) -> Vec<NotifyCmd> {
    let mut commands = Vec::new();
    while let Ok(command) = received.try_recv() {
        commands.push(command);
    }
    commands
}

fn template_txids(template: &BlockTemplate) -> Vec<String> {
    template
        .transactions
        .iter()
        .map(|transaction| transaction.txid.clone())
        .collect()
}

async fn submit(service: &mut OutOfBand, transaction: &Transaction) -> Result<Accepted, Refused> {
    let (reply, answer) = oneshot::channel();
    assert!(
        service
            .on_command(OutOfBandCmd::Submit {
                raw: vec![serialize(transaction)],
                route: Route::Local,
                reply,
            })
            .await
    );
    answer.await.unwrap()
}

#[tokio::test]
async fn a_template_passes_through_at_once_when_nothing_is_held() {
    let node = Arc::new(FakeNode::default());
    let (mut service, mut received) = service(Arc::clone(&node));
    let plain = Arc::new(template(&[]));
    assert!(
        service
            .on_template_command(NotifyCmd::SendToAll {
                template: Arc::clone(&plain),
            })
            .await
    );
    let commands = sent(&mut received);
    assert_eq!(commands.len(), 1);
    assert!(
        matches!(&commands[0], NotifyCmd::SendToAll { template } if Arc::ptr_eq(template, &plain))
    );
    assert_eq!(node.proposals(), 0);
}

#[tokio::test]
async fn a_payload_is_checked_held_and_sent_in_the_template() {
    let node = Arc::new(FakeNode::default().with_coin(coin(1, 0), COIN_VALUE));
    let (mut service, mut received) = service(Arc::clone(&node));
    let plain = Arc::new(template(&[]));
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::clone(&plain),
        })
        .await;
    sent(&mut received);

    let payload = tx(&[coin(1, 0)], &[1_000]);
    let accepted = submit(&mut service, &payload).await.unwrap();
    assert_eq!(accepted.id, payload.compute_txid());
    assert_eq!(accepted.fee, COIN_VALUE - 1_000);
    assert!(accepted.bar < accepted.fee);
    assert_eq!(accepted.check_ms, 3);

    let commands = sent(&mut received);
    assert_eq!(commands.len(), 1);
    let NotifyCmd::SendToAll { template } = &commands[0] else {
        panic!("expected a template");
    };
    assert_eq!(
        template_txids(template),
        vec![payload.compute_txid().to_string()]
    );
    assert_eq!(template.coinbasevalue, plain.coinbasevalue + accepted.fee);
    // One proposal of the payload alone, one of the whole block. The first
    // claims the subsidy plus the payload's fee, the second the filled
    // template's whole coinbase value, so the node checks the fee is real.
    assert_eq!(node.proposals(), 2);
    assert_eq!(
        *node.claims.lock().unwrap(),
        vec![plain.subsidy() + accepted.fee, template.coinbasevalue]
    );
    assert_eq!(plain.subsidy(), 312_500_000);
    assert_eq!(service.status().in_work, 1);
}

#[tokio::test]
async fn the_same_tip_and_payloads_are_not_checked_again() {
    let node = Arc::new(FakeNode::default().with_coin(coin(1, 0), COIN_VALUE));
    let (mut service, mut received) = service(Arc::clone(&node));
    let plain = Arc::new(template(&[]));
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::clone(&plain),
        })
        .await;
    submit(&mut service, &tx(&[coin(1, 0)], &[1_000]))
        .await
        .unwrap();
    sent(&mut received);
    let proposals = node.proposals();

    service
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::clone(&plain),
        })
        .await;
    let commands = sent(&mut received);
    // The plain template, then the filled one, with no new proposal.
    assert_eq!(commands.len(), 2);
    assert!(
        matches!(&commands[1], NotifyCmd::SendToAll { template } if template.transactions.len() == 1)
    );
    assert_eq!(node.proposals(), proposals);
}

#[tokio::test]
async fn a_fee_under_the_bar_is_refused() {
    let node = Arc::new(FakeNode::default().with_coin(coin(1, 0), 2_000));
    let (mut service, _received) = service(Arc::clone(&node));
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::new(template(&[])),
        })
        .await;
    let refused = submit(&mut service, &tx(&[coin(1, 0)], &[1_000]))
        .await
        .unwrap_err();
    assert!(
        matches!(refused, Refused::UnderBar { fee: 1_000, .. }),
        "{refused:?}"
    );
    assert_eq!(service.status().held, 0);
}

#[tokio::test]
async fn a_spent_coin_is_a_lost_race_and_costs_no_proposal() {
    let node = Arc::new(FakeNode::default());
    let (mut service, _received) = service(Arc::clone(&node));
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::new(template(&[])),
        })
        .await;
    let refused = submit(&mut service, &tx(&[coin(1, 0)], &[1_000]))
        .await
        .unwrap_err();
    assert!(matches!(refused, Refused::LostRace(_)), "{refused:?}");
    assert_eq!(node.proposals(), 0);
}

#[tokio::test]
async fn an_invalid_payload_is_refused_with_the_node_reason() {
    let node = Arc::new(FakeNode::default().with_coin(coin(1, 0), COIN_VALUE));
    let payload = tx(&[coin(1, 0)], &[1_000]);
    node.invalid.lock().unwrap().insert(payload.compute_txid());
    let (mut service, _received) = service(Arc::clone(&node));
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::new(template(&[])),
        })
        .await;
    assert_eq!(
        submit(&mut service, &payload).await,
        Err(Refused::Invalid(
            "mandatory-script-verify-flag-failed".to_string()
        ))
    );
}

#[tokio::test]
async fn a_payload_with_no_template_yet_is_kept_and_held_with_the_first_template() {
    let node = Arc::new(FakeNode::default().with_coin(coin(1, 0), COIN_VALUE));
    let (mut service, _received) = service(Arc::clone(&node));
    let payload = tx(&[coin(1, 0)], &[1_000]);
    match submit(&mut service, &payload).await {
        Err(Refused::NoVerdict(reason)) => assert!(reason.contains("kept"), "{reason}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(service.status().unchecked, 1);
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::new(template(&[])),
        })
        .await;
    assert_eq!(service.status().unchecked, 0);
    assert_eq!(service.status().held, 1);
}

#[tokio::test]
async fn a_payload_the_node_gives_no_verdict_on_is_checked_again_until_it_answers() {
    let node = Arc::new(FakeNode::default().with_coin(coin(1, 0), COIN_VALUE));
    let (mut service, _received) = service(Arc::clone(&node));
    let next = || NotifyCmd::SendToAll {
        template: Arc::new(template(&[])),
    };
    service.on_template_command(next()).await;
    *node.no_verdict.lock().unwrap() = true;
    let payload = tx(&[coin(1, 0)], &[1_000]);
    assert!(matches!(
        submit(&mut service, &payload).await,
        Err(Refused::NoVerdict(_))
    ));
    // Still no answer: still kept, one more try counted.
    service.on_template_command(next()).await;
    let id = payload.compute_txid();
    assert_eq!(service.unchecked.get(&id).unwrap().tries, 1);
    *node.no_verdict.lock().unwrap() = false;
    service.on_template_command(next()).await;
    assert_eq!(service.status().unchecked, 0);
    assert_eq!(service.status().held, 1);
    // Sent again once held, it is held already.
    assert!(matches!(
        submit(&mut service, &payload).await,
        Err(Refused::Held(_))
    ));
}

#[tokio::test]
async fn a_template_costs_at_most_one_look_without_an_answer() {
    let node = Arc::new(
        FakeNode::default()
            .with_coin(coin(1, 0), COIN_VALUE)
            .with_coin(coin(2, 0), COIN_VALUE),
    );
    let (mut service, _received) = service(Arc::clone(&node));
    let next = || NotifyCmd::SendToAll {
        template: Arc::new(template(&[])),
    };
    service.on_template_command(next()).await;
    *node.no_verdict.lock().unwrap() = true;
    for seed in [1, 2] {
        let _ = submit(&mut service, &tx(&[coin(seed, 0)], &[1_000])).await;
    }
    assert_eq!(service.status().unchecked, 2);
    let before = node.proposals();
    service.on_template_command(next()).await;
    assert_eq!(node.proposals(), before + 1);
}

#[tokio::test]
async fn a_rival_spend_of_a_held_coin_is_refused_whatever_it_pays() {
    let node = Arc::new(FakeNode::default().with_coin(coin(1, 0), COIN_VALUE));
    let (mut service, _received) = service(Arc::clone(&node));
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::new(template(&[])),
        })
        .await;
    submit(&mut service, &tx(&[coin(1, 0)], &[4_000_000]))
        .await
        .unwrap();
    assert!(matches!(
        submit(&mut service, &tx(&[coin(1, 0)], &[1_000])).await,
        Err(Refused::Held(_))
    ));
}

#[tokio::test]
async fn a_public_spend_of_a_payload_in_work_cleans_the_jobs_holding_it() {
    let node = Arc::new(FakeNode::default().with_coin(coin(1, 0), COIN_VALUE));
    let (mut service, mut received) = service(Arc::clone(&node));
    let plain = Arc::new(template(&[]));
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::clone(&plain),
        })
        .await;
    let payload = tx(&[coin(1, 0)], &[1_000]);
    submit(&mut service, &payload).await.unwrap();
    sent(&mut received);

    assert!(
        service
            .on_command(OutOfBandCmd::PublicSpends(vec![coin(1, 0)]))
            .await
    );
    let commands = sent(&mut received);
    assert_eq!(commands.len(), 1);
    let NotifyCmd::Drop { template, dropped } = &commands[0] else {
        panic!("expected clean jobs");
    };
    assert!(Arc::ptr_eq(template, &plain));
    assert_eq!(dropped, &vec![payload.compute_txid()]);
    assert_eq!(service.status().held, 0);
    assert_eq!(service.status().in_work, 0);
}

#[tokio::test]
async fn a_public_spend_of_a_coin_no_held_payload_spends_changes_nothing() {
    let node = Arc::new(FakeNode::default().with_coin(coin(1, 0), COIN_VALUE));
    let (mut service, mut received) = service(Arc::clone(&node));
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::new(template(&[])),
        })
        .await;
    submit(&mut service, &tx(&[coin(1, 0)], &[1_000]))
        .await
        .unwrap();
    sent(&mut received);
    service
        .on_command(OutOfBandCmd::PublicSpends(vec![coin(2, 0)]))
        .await;
    assert!(sent(&mut received).is_empty());
    assert_eq!(service.status().held, 1);
}

#[tokio::test]
async fn a_coin_found_spent_on_the_next_template_drops_the_payload_with_clean_jobs() {
    let node = Arc::new(FakeNode::default().with_coin(coin(1, 0), COIN_VALUE));
    let (mut service, mut received) = service(Arc::clone(&node));
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::new(template(&[])),
        })
        .await;
    let payload = tx(&[coin(1, 0)], &[1_000]);
    submit(&mut service, &payload).await.unwrap();
    sent(&mut received);

    node.spend(&coin(1, 0));
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::new(template(&[])),
        })
        .await;
    let commands = sent(&mut received);
    assert_eq!(commands.len(), 1);
    assert!(
        matches!(&commands[0], NotifyCmd::Drop { dropped, .. } if dropped == &vec![payload.compute_txid()])
    );
}

#[tokio::test]
async fn a_template_holding_the_public_spend_drops_the_payload() {
    let node = Arc::new(FakeNode::default().with_coin(coin(1, 0), COIN_VALUE));
    let (mut service, mut received) = service(Arc::clone(&node));
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::new(template(&[])),
        })
        .await;
    let payload = tx(&[coin(1, 0)], &[1_000]);
    submit(&mut service, &payload).await.unwrap();
    sent(&mut received);

    // The node still reports the coin (its lookup lags), but its template
    // holds a public spend of it.
    let public = tx(&[coin(1, 0)], &[2_000]);
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::new(template(&[(public, 500)])),
        })
        .await;
    let commands = sent(&mut received);
    assert!(commands.iter().any(
        |command| matches!(command, NotifyCmd::Drop { dropped, .. } if dropped == &vec![payload.compute_txid()])
    ));
    assert_eq!(service.status().held, 0);
}

#[tokio::test]
async fn a_mined_payload_leaves_the_store_on_the_new_tip() {
    let node = Arc::new(FakeNode::default().with_coin(coin(1, 0), COIN_VALUE));
    let (mut service, mut received) = service(Arc::clone(&node));
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::new(template(&[])),
        })
        .await;
    let payload = tx(&[coin(1, 0)], &[1_000]);
    submit(&mut service, &payload).await.unwrap();
    sent(&mut received);

    let mut next = template(&[]);
    next.previousblockhash =
        "00000000000000000000000000000000000000000000000000000000000beef1".to_string();
    node.mined.lock().unwrap().insert(
        BlockHash::from_str(&next.previousblockhash).unwrap(),
        vec![payload.compute_txid()],
    );
    node.spend(&coin(1, 0));
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::new(next),
        })
        .await;
    let commands = sent(&mut received);
    assert_eq!(commands.len(), 1);
    assert!(
        matches!(&commands[0], NotifyCmd::SendToAll { template } if template.transactions.is_empty())
    );
    assert_eq!(service.status().held, 0);
}

#[tokio::test]
async fn a_payload_that_fails_in_the_whole_block_is_found_and_dropped() {
    let node = Arc::new(
        FakeNode::default()
            .with_coin(coin(1, 0), COIN_VALUE)
            .with_coin(coin(2, 0), COIN_VALUE),
    );
    let (mut service, mut received) = service(Arc::clone(&node));
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::new(template(&[])),
        })
        .await;
    let good = tx(&[coin(1, 0)], &[1_000]);
    let bad = tx(&[coin(2, 0)], &[1_000]);
    submit(&mut service, &good).await.unwrap();
    submit(&mut service, &bad).await.unwrap();
    sent(&mut received);

    // On a new tip the second no longer holds.
    node.invalid.lock().unwrap().insert(bad.compute_txid());
    let mut next = template(&[]);
    next.previousblockhash =
        "00000000000000000000000000000000000000000000000000000000000beef2".to_string();
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::new(next),
        })
        .await;
    let commands = sent(&mut received);
    let NotifyCmd::SendToAll { template } = commands.last().unwrap() else {
        panic!("expected a template");
    };
    assert_eq!(
        template_txids(template),
        vec![good.compute_txid().to_string()]
    );
    assert_eq!(service.status().held, 1);
}

#[tokio::test]
async fn withdraw_passes_on_and_forgets_the_template() {
    let node = Arc::new(FakeNode::default().with_coin(coin(1, 0), COIN_VALUE));
    let (mut service, mut received) = service(Arc::clone(&node));
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::new(template(&[])),
        })
        .await;
    service.on_template_command(NotifyCmd::Withdraw).await;
    assert!(matches!(
        sent(&mut received).last(),
        Some(NotifyCmd::Withdraw)
    ));
    assert!(matches!(
        submit(&mut service, &tx(&[coin(1, 0)], &[1_000])).await,
        Err(Refused::NoVerdict(_))
    ));
}

#[tokio::test]
async fn a_template_is_passed_on_while_a_proposal_runs_and_filled_after() {
    let node = Arc::new(FakeNode::default().with_coin(coin(1, 0), COIN_VALUE));
    let (handle, commands) = OutOfBandHandle::new();
    let (input, out_of_band_input) = mpsc::channel(16);
    let (out_of_band_output, mut output) = mpsc::channel(16);
    tokio::spawn(run_out_of_band(
        Arc::clone(&node) as Arc<dyn OutOfBandNode>,
        settings(),
        out_of_band_input,
        out_of_band_output,
        commands,
    ));
    let first = Arc::new(template(&[]));
    input
        .send(NotifyCmd::SendToAll {
            template: Arc::clone(&first),
        })
        .await
        .unwrap();
    assert!(
        matches!(output.recv().await, Some(NotifyCmd::SendToAll { template }) if Arc::ptr_eq(&template, &first))
    );

    // The payload's proposal waits at the gate.
    let gate = Arc::new(tokio::sync::Notify::new());
    *node.gate.lock().unwrap() = Some(Arc::clone(&gate));
    let payload = tx(&[coin(1, 0)], &[1_000]);
    let raw = vec![serialize(&payload)];
    let submitting = tokio::spawn(async move { handle.submit(raw, Route::Local).await });
    while node.proposals() == 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // A template on a new tip goes out plain while the check runs.
    let mut next = template(&[]);
    next.previousblockhash =
        "00000000000000000000000000000000000000000000000000000000000beef2".to_string();
    let second = Arc::new(next);
    input
        .send(NotifyCmd::SendToAll {
            template: Arc::clone(&second),
        })
        .await
        .unwrap();
    let passed = tokio::time::timeout(Duration::from_secs(5), output.recv())
        .await
        .expect("the template waited on the check");
    assert!(
        matches!(passed, Some(NotifyCmd::SendToAll { template }) if Arc::ptr_eq(&template, &second))
    );

    // Once the check ends the payload is held, and the newer template, not
    // the one it was checked on, goes out filled, once and not plain again.
    *node.gate.lock().unwrap() = None;
    gate.notify_one();
    let accepted = submitting.await.unwrap().unwrap();
    assert_eq!(accepted.id, payload.compute_txid());
    let filled = tokio::time::timeout(Duration::from_secs(5), output.recv())
        .await
        .unwrap()
        .unwrap();
    let NotifyCmd::SendToAll { template: filled } = filled else {
        panic!("expected the filled template");
    };
    assert_eq!(filled.previousblockhash, second.previousblockhash);
    assert_eq!(
        template_txids(&filled),
        vec![payload.compute_txid().to_string()]
    );
    assert!(output.try_recv().is_err());
}

/// Block hash `n`, ending in its number.
fn block_hash(n: u32) -> BlockHash {
    BlockHash::from_str(&format!("{:064x}", 0xb000_0000u64 + u64::from(n))).unwrap()
}

/// The template on block `parent`.
fn template_on(parent: BlockHash) -> Arc<BlockTemplate> {
    let mut next = template(&[]);
    next.previousblockhash = parent.to_string();
    Arc::new(next)
}

fn filled_with(commands: &[NotifyCmd], txid: Txid) -> bool {
    commands.iter().any(|command| {
        matches!(command, NotifyCmd::SendToAll { template }
            if template_txids(template).contains(&txid.to_string()))
    })
}

/// A service on block 100 holding a payload on `coin(1, 0)`, which stays
/// unspent on the node so only a block can take the payload out.
async fn holding_on_block_100() -> (
    Arc<FakeNode>,
    OutOfBand,
    mpsc::Receiver<NotifyCmd>,
    Transaction,
) {
    let node = Arc::new(FakeNode::default().with_coin(coin(1, 0), COIN_VALUE));
    node.add_block(block_hash(100), block_hash(99), 100, Vec::new());
    let (mut service, mut received) = service(Arc::clone(&node));
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: template_on(block_hash(100)),
        })
        .await;
    let payload = tx(&[coin(1, 0)], &[1_000]);
    submit(&mut service, &payload).await.unwrap();
    sent(&mut received);
    (node, service, received, payload)
}

#[tokio::test]
async fn a_payload_mined_in_the_first_of_two_new_blocks_leaves_the_store() {
    let (node, mut service, mut received, payload) = holding_on_block_100().await;
    node.add_block(
        block_hash(101),
        block_hash(100),
        101,
        vec![payload.compute_txid()],
    );
    node.add_block(block_hash(102), block_hash(101), 102, Vec::new());
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: template_on(block_hash(102)),
        })
        .await;
    assert_eq!(service.status().held, 0);
    assert!(!filled_with(&sent(&mut received), payload.compute_txid()));
}

#[tokio::test]
async fn a_reorg_holds_again_at_once_what_an_undone_block_mined() {
    let (node, mut service, mut received, payload) = holding_on_block_100().await;
    node.add_block(
        block_hash(101),
        block_hash(100),
        101,
        vec![payload.compute_txid()],
    );
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: template_on(block_hash(101)),
        })
        .await;
    assert_eq!(service.status().held, 0);
    sent(&mut received);

    // Block 201 replaces 101 at the same height, without the payload.
    node.add_block(block_hash(201), block_hash(100), 101, Vec::new());
    node.inactive.lock().unwrap().insert(block_hash(101));
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: template_on(block_hash(201)),
        })
        .await;
    assert_eq!(service.status().held, 1);
    assert!(filled_with(&sent(&mut received), payload.compute_txid()));
}

#[tokio::test]
async fn a_reorg_onto_a_chain_that_mined_the_payload_too_does_not_hold_it() {
    let (node, mut service, mut received, payload) = holding_on_block_100().await;
    node.add_block(
        block_hash(101),
        block_hash(100),
        101,
        vec![payload.compute_txid()],
    );
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: template_on(block_hash(101)),
        })
        .await;
    node.add_block(block_hash(201), block_hash(100), 101, Vec::new());
    node.add_block(
        block_hash(202),
        block_hash(201),
        102,
        vec![payload.compute_txid()],
    );
    node.inactive.lock().unwrap().insert(block_hash(101));
    sent(&mut received);
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: template_on(block_hash(202)),
        })
        .await;
    assert_eq!(service.status().held, 0);
    assert!(!filled_with(&sent(&mut received), payload.compute_txid()));
}

#[tokio::test]
async fn a_payload_held_again_whose_coin_the_new_chain_spent_is_dropped() {
    let (node, mut service, mut received, payload) = holding_on_block_100().await;
    node.add_block(
        block_hash(101),
        block_hash(100),
        101,
        vec![payload.compute_txid()],
    );
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: template_on(block_hash(101)),
        })
        .await;
    node.add_block(block_hash(201), block_hash(100), 101, Vec::new());
    node.inactive.lock().unwrap().insert(block_hash(101));
    node.spend(&coin(1, 0));
    sent(&mut received);
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: template_on(block_hash(201)),
        })
        .await;
    assert_eq!(service.status().held, 0);
    assert!(!filled_with(&sent(&mut received), payload.compute_txid()));
}

/// How the blocks of a test chain come from the node.
#[derive(Clone, Copy)]
enum Blocks {
    /// Ten-minute blocks, with no ticks and no median time past (BCHN
    /// 29.2.0 before the switch gives a median time past; without one the
    /// pins count).
    TenMinutes,
    /// One-minute blocks by median time past after mainnet's switch, with
    /// no ticks: BCHN 29.2.0 after the switch.
    OneMinuteByTime,
    /// One-minute blocks whose ticks the node gives: BCHN with CHIP-2025-03
    /// and Knuth.
    OneMinuteTicks,
}

/// Mainnet's one-minute switch, 2027-05-15 12:00 UTC.
const MAINNET_ONE_MINUTE: i64 = 1_810_382_400;

/// Add block `hash` at `height` on `parent` in the way `blocks` says.
fn add_chain_block(
    node: &FakeNode,
    blocks: Blocks,
    hash: BlockHash,
    parent: BlockHash,
    height: u32,
    txids: Vec<Txid>,
) {
    node.add_block(hash, parent, height, txids);
    match blocks {
        Blocks::TenMinutes => {}
        Blocks::OneMinuteByTime => {
            node.times
                .lock()
                .unwrap()
                .insert(hash, MAINNET_ONE_MINUTE + i64::from(height));
        }
        Blocks::OneMinuteTicks => {
            node.ticks
                .lock()
                .unwrap()
                .insert(hash, 1_000_000 + 60 * i64::from(height));
        }
    }
}

/// Mine the payload in block 101, build `on_top` more blocks on it, let
/// `known_for` pass, then switch to a longer chain that replaces block 101.
/// Returns whether the payload is held again.
async fn held_again_after_a_reorg(blocks: Blocks, on_top: u32, known_for: Duration) -> bool {
    let (node, mut service, mut received, payload) = holding_on_block_100().await;
    add_chain_block(
        &node,
        blocks,
        block_hash(101),
        block_hash(100),
        101,
        vec![payload.compute_txid()],
    );
    let tip_height = 101 + on_top;
    for height in 101..tip_height {
        add_chain_block(
            &node,
            blocks,
            block_hash(height + 1),
            block_hash(height),
            height + 1,
            Vec::new(),
        );
    }
    for height in 101..=tip_height {
        service
            .on_template_command(NotifyCmd::SendToAll {
                template: template_on(block_hash(height)),
            })
            .await;
        sent(&mut received);
    }
    assert_eq!(service.status().held, 0);
    tokio::time::advance(known_for).await;
    // A competing chain from block 100 that is one block longer.
    let mut parent = block_hash(100);
    for height in 101..=tip_height + 1 {
        let hash = block_hash(10_000 + height);
        add_chain_block(&node, blocks, hash, parent, height, Vec::new());
        parent = hash;
    }
    for height in 101..=tip_height {
        node.inactive.lock().unwrap().insert(block_hash(height));
    }
    sent(&mut received);
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: template_on(parent),
        })
        .await;
    service.status().held == 1
}

/// BCHN finalizes a block 6,000 ticks deep that it has known for two hours:
/// 10 ten-minute blocks on top. One block fewer and it can still be
/// replaced.
#[tokio::test(start_paused = true)]
async fn with_ten_minute_blocks_a_payload_is_final_under_ten_blocks() {
    assert!(held_again_after_a_reorg(Blocks::TenMinutes, 9, FINALIZATION_DELAY).await);
    assert!(!held_again_after_a_reorg(Blocks::TenMinutes, 10, FINALIZATION_DELAY).await);
}

/// After the switch 6,000 ticks are 100 one-minute blocks, counted from the
/// median time past when the node gives no ticks.
#[tokio::test(start_paused = true)]
async fn with_one_minute_blocks_a_payload_is_final_under_a_hundred_blocks() {
    assert!(held_again_after_a_reorg(Blocks::OneMinuteByTime, 99, FINALIZATION_DELAY).await);
    assert!(!held_again_after_a_reorg(Blocks::OneMinuteByTime, 100, FINALIZATION_DELAY).await);
}

#[tokio::test(start_paused = true)]
async fn the_ticks_the_node_gives_set_the_depth() {
    assert!(held_again_after_a_reorg(Blocks::OneMinuteTicks, 99, FINALIZATION_DELAY).await);
    assert!(!held_again_after_a_reorg(Blocks::OneMinuteTicks, 100, FINALIZATION_DELAY).await);
}

/// Deep enough is not enough: BCHN waits two hours after it first sees a
/// header, so 100 one-minute blocks found in less than that can still be
/// replaced.
#[tokio::test(start_paused = true)]
async fn a_block_known_for_less_than_two_hours_is_not_final() {
    let short = FINALIZATION_DELAY - Duration::from_secs(1);
    assert!(held_again_after_a_reorg(Blocks::OneMinuteTicks, 100, short).await);
    assert!(held_again_after_a_reorg(Blocks::TenMinutes, 10, short).await);
}

#[test]
fn the_bar_takes_the_interval_from_the_parent_median_time_past() {
    let mainnet = BitcoinCashNetwork::Mainnet;
    let before = u32::try_from(MAINNET_ONE_MINUTE).unwrap();
    // mintime is the parent's median time past plus one.
    assert_eq!(block_interval(mainnet, before), Duration::from_secs(600));
    assert_eq!(block_interval(mainnet, before + 1), Duration::from_secs(60));
}

/// A held store with room for exactly one test payload: they are all one
/// input and one output, so all the same size.
fn one_payload_store() -> OutOfBandSettings {
    let size = Payload::from_transactions(vec![tx(&[coin(1, 0)], &[1_000])])
        .unwrap()
        .size();
    OutOfBandSettings {
        max_held_bytes: size,
        ..settings()
    }
}

#[tokio::test]
async fn a_payload_that_finds_the_store_full_waits_and_is_held_once_there_is_room() {
    let node = Arc::new(
        FakeNode::default()
            .with_coin(coin(1, 0), COIN_VALUE)
            .with_coin(coin(2, 0), COIN_VALUE),
    );
    let (mut service, mut received) = service_with(Arc::clone(&node), one_payload_store());
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: template_on(block_hash(100)),
        })
        .await;
    let first = tx(&[coin(1, 0)], &[1_000]);
    assert_eq!(
        submit(&mut service, &first).await.unwrap().placed,
        Placed::Held
    );
    let second = tx(&[coin(2, 0)], &[1_000_000]);
    let accepted = submit(&mut service, &second).await.unwrap();
    assert_eq!(accepted.placed, Placed::Waiting);
    assert_eq!(service.status().waiting, 1);
    assert_eq!(service.status().largest_waiting_fee, accepted.fee);
    // A new block without the first: no room, and a second look pushes
    // nothing out.
    node.add_block(block_hash(101), block_hash(100), 101, Vec::new());
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: template_on(block_hash(101)),
        })
        .await;
    assert_eq!(service.status().waiting, 1);
    // A block mines the first: the second takes its room.
    node.add_block(
        block_hash(102),
        block_hash(101),
        102,
        vec![first.compute_txid()],
    );
    sent(&mut received);
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: template_on(block_hash(102)),
        })
        .await;
    assert_eq!(service.status().waiting, 0);
    assert_eq!(service.status().held, 1);
    assert!(filled_with(&sent(&mut received), second.compute_txid()));
}

#[tokio::test]
async fn a_payload_pushed_out_of_a_full_store_waits_instead_of_being_forgotten() {
    let node = Arc::new(
        FakeNode::default()
            .with_coin(coin(1, 0), COIN_VALUE)
            .with_coin(coin(2, 0), COIN_VALUE),
    );
    let (mut service, _received) = service_with(Arc::clone(&node), one_payload_store());
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: template_on(block_hash(100)),
        })
        .await;
    let cheap = tx(&[coin(1, 0)], &[1_000_000]);
    submit(&mut service, &cheap).await.unwrap();
    let dear = tx(&[coin(2, 0)], &[1_000]);
    assert_eq!(
        submit(&mut service, &dear).await.unwrap().placed,
        Placed::Held
    );
    assert_eq!(service.status().held, 1);
    assert!(service.waiting_payloads.contains(&cheap.compute_txid()));
}

#[tokio::test]
async fn a_payload_dropped_for_a_spent_coin_is_held_again_when_a_reorg_brings_the_coin_back() {
    let (node, mut service, _received, payload) = holding_on_block_100().await;
    node.spend(&coin(1, 0));
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: template_on(block_hash(100)),
        })
        .await;
    assert_eq!(service.status().held, 0);
    assert_eq!(service.status().waiting, 1);
    // Sent again meanwhile, it is a lost race.
    assert!(matches!(
        submit(&mut service, &payload).await,
        Err(Refused::LostRace(_))
    ));
    // Still spent on the next block: it keeps waiting.
    node.add_block(block_hash(101), block_hash(100), 101, Vec::new());
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: template_on(block_hash(101)),
        })
        .await;
    assert_eq!(service.status().waiting, 1);
    // A reorg takes the spend out: the coin is back, and so is the payload.
    node.add_block(block_hash(201), block_hash(100), 101, Vec::new());
    node.add_block(block_hash(202), block_hash(201), 102, Vec::new());
    node.inactive.lock().unwrap().insert(block_hash(101));
    node.coins.lock().unwrap().insert(
        coin(1, 0),
        Coin {
            value: COIN_VALUE,
            script_pubkey: other_script(),
            confirmations: 6,
        },
    );
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: template_on(block_hash(202)),
        })
        .await;
    assert_eq!(service.status().waiting, 0);
    assert_eq!(service.status().held, 1);
    assert!(service.held.holding(&payload.compute_txid()).is_some());
}

/// Hold a payload on block 100, spend its coin, then build `blocks`
/// ten-minute blocks and let `known_for` pass. Returns whether the payload
/// is still remembered.
async fn remembered_after(blocks: u32, known_for: Duration) -> bool {
    let (node, mut service, mut received, _payload) = holding_on_block_100().await;
    node.add_block(block_hash(100), block_hash(99), 100, Vec::new());
    node.spend(&coin(1, 0));
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: template_on(block_hash(100)),
        })
        .await;
    assert_eq!(service.status().waiting, 1);
    tokio::time::advance(known_for).await;
    for height in 101..=100 + blocks {
        node.add_block(
            block_hash(height),
            block_hash(height - 1),
            height,
            Vec::new(),
        );
        service
            .on_template_command(NotifyCmd::SendToAll {
                template: template_on(block_hash(height)),
            })
            .await;
        sent(&mut received);
    }
    service.status().waiting == 1
}

/// A spend found on block 100 is final once BCHN would finalize every block
/// since: 6,000 ticks on top, known for two hours.
#[tokio::test(start_paused = true)]
async fn a_payload_whose_coin_was_spent_is_forgotten_once_the_spend_is_final() {
    assert!(remembered_after(9, FINALIZATION_DELAY).await);
    assert!(!remembered_after(10, FINALIZATION_DELAY).await);
    assert!(remembered_after(10, FINALIZATION_DELAY - Duration::from_secs(1)).await);
}
