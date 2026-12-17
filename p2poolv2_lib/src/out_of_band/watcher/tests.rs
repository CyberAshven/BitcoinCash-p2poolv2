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
/// invalid, and knows which txids each block mined.
#[derive(Default)]
struct FakeNode {
    coins: Mutex<HashMap<OutPoint, Coin>>,
    invalid: Mutex<HashSet<Txid>>,
    mined: Mutex<HashMap<BlockHash, Vec<Txid>>>,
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
}

#[async_trait]
impl WatcherNode for FakeNode {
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

    async fn block_txids(&self, hash: BlockHash) -> Result<Vec<Txid>, String> {
        Ok(self
            .mined
            .lock()
            .unwrap()
            .get(&hash)
            .cloned()
            .unwrap_or_default())
    }
}

fn settings() -> WatcherSettings {
    WatcherSettings {
        bar: BarSettings::default(),
        room: Room::default(),
        max_inputs: rules::DEFAULT_MAX_INPUTS,
        max_held_bytes: crate::out_of_band::held::DEFAULT_MAX_HELD_BYTES,
        network: BitcoinCashNetwork::Regtest,
    }
}

const COIN_VALUE: u64 = 5_000_000;

fn watcher(node: Arc<FakeNode>) -> (Watcher, mpsc::Receiver<NotifyCmd>) {
    let (output, received) = mpsc::channel(64);
    (Watcher::new(node, settings(), output), received)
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

async fn submit(watcher: &mut Watcher, transaction: &Transaction) -> Result<Accepted, Refused> {
    let (reply, answer) = oneshot::channel();
    assert!(
        watcher
            .on_command(WatcherCmd::Submit {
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
    let (mut watcher, mut received) = watcher(Arc::clone(&node));
    let plain = Arc::new(template(&[]));
    assert!(
        watcher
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
    let (mut watcher, mut received) = watcher(Arc::clone(&node));
    let plain = Arc::new(template(&[]));
    watcher
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::clone(&plain),
        })
        .await;
    sent(&mut received);

    let payload = tx(&[coin(1, 0)], &[1_000]);
    let accepted = submit(&mut watcher, &payload).await.unwrap();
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
    assert_eq!(watcher.status().in_work, 1);
}

#[tokio::test]
async fn the_same_tip_and_payloads_are_not_checked_again() {
    let node = Arc::new(FakeNode::default().with_coin(coin(1, 0), COIN_VALUE));
    let (mut watcher, mut received) = watcher(Arc::clone(&node));
    let plain = Arc::new(template(&[]));
    watcher
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::clone(&plain),
        })
        .await;
    submit(&mut watcher, &tx(&[coin(1, 0)], &[1_000]))
        .await
        .unwrap();
    sent(&mut received);
    let proposals = node.proposals();

    watcher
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
    let (mut watcher, _received) = watcher(Arc::clone(&node));
    watcher
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::new(template(&[])),
        })
        .await;
    let refused = submit(&mut watcher, &tx(&[coin(1, 0)], &[1_000]))
        .await
        .unwrap_err();
    assert!(
        matches!(refused, Refused::UnderBar { fee: 1_000, .. }),
        "{refused:?}"
    );
    assert_eq!(watcher.status().held, 0);
}

#[tokio::test]
async fn a_spent_coin_is_a_lost_race_and_costs_no_proposal() {
    let node = Arc::new(FakeNode::default());
    let (mut watcher, _received) = watcher(Arc::clone(&node));
    watcher
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::new(template(&[])),
        })
        .await;
    let refused = submit(&mut watcher, &tx(&[coin(1, 0)], &[1_000]))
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
    let (mut watcher, _received) = watcher(Arc::clone(&node));
    watcher
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::new(template(&[])),
        })
        .await;
    assert_eq!(
        submit(&mut watcher, &payload).await,
        Err(Refused::Invalid(
            "mandatory-script-verify-flag-failed".to_string()
        ))
    );
}

#[tokio::test]
async fn no_template_and_no_verdict_ask_to_send_again() {
    let node = Arc::new(FakeNode::default().with_coin(coin(1, 0), COIN_VALUE));
    let (mut watcher, _received) = watcher(Arc::clone(&node));
    let payload = tx(&[coin(1, 0)], &[1_000]);
    assert!(matches!(
        submit(&mut watcher, &payload).await,
        Err(Refused::NoVerdict(_))
    ));
    watcher
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::new(template(&[])),
        })
        .await;
    *node.no_verdict.lock().unwrap() = true;
    assert!(matches!(
        submit(&mut watcher, &payload).await,
        Err(Refused::NoVerdict(_))
    ));
    *node.no_verdict.lock().unwrap() = false;
    assert!(submit(&mut watcher, &payload).await.is_ok());
}

#[tokio::test]
async fn a_rival_spend_of_a_held_coin_is_refused_whatever_it_pays() {
    let node = Arc::new(FakeNode::default().with_coin(coin(1, 0), COIN_VALUE));
    let (mut watcher, _received) = watcher(Arc::clone(&node));
    watcher
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::new(template(&[])),
        })
        .await;
    submit(&mut watcher, &tx(&[coin(1, 0)], &[4_000_000]))
        .await
        .unwrap();
    assert!(matches!(
        submit(&mut watcher, &tx(&[coin(1, 0)], &[1_000])).await,
        Err(Refused::Held(_))
    ));
}

#[tokio::test]
async fn a_public_spend_of_a_payload_in_work_cleans_the_jobs_holding_it() {
    let node = Arc::new(FakeNode::default().with_coin(coin(1, 0), COIN_VALUE));
    let (mut watcher, mut received) = watcher(Arc::clone(&node));
    let plain = Arc::new(template(&[]));
    watcher
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::clone(&plain),
        })
        .await;
    let payload = tx(&[coin(1, 0)], &[1_000]);
    submit(&mut watcher, &payload).await.unwrap();
    sent(&mut received);

    assert!(
        watcher
            .on_command(WatcherCmd::PublicSpends(vec![coin(1, 0)]))
            .await
    );
    let commands = sent(&mut received);
    assert_eq!(commands.len(), 1);
    let NotifyCmd::Drop { template, dropped } = &commands[0] else {
        panic!("expected clean jobs");
    };
    assert!(Arc::ptr_eq(template, &plain));
    assert_eq!(dropped, &vec![payload.compute_txid()]);
    assert_eq!(watcher.status().held, 0);
    assert_eq!(watcher.status().in_work, 0);
}

#[tokio::test]
async fn a_public_spend_of_a_coin_no_held_payload_spends_changes_nothing() {
    let node = Arc::new(FakeNode::default().with_coin(coin(1, 0), COIN_VALUE));
    let (mut watcher, mut received) = watcher(Arc::clone(&node));
    watcher
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::new(template(&[])),
        })
        .await;
    submit(&mut watcher, &tx(&[coin(1, 0)], &[1_000]))
        .await
        .unwrap();
    sent(&mut received);
    watcher
        .on_command(WatcherCmd::PublicSpends(vec![coin(2, 0)]))
        .await;
    assert!(sent(&mut received).is_empty());
    assert_eq!(watcher.status().held, 1);
}

#[tokio::test]
async fn a_coin_found_spent_on_the_next_template_drops_the_payload_with_clean_jobs() {
    let node = Arc::new(FakeNode::default().with_coin(coin(1, 0), COIN_VALUE));
    let (mut watcher, mut received) = watcher(Arc::clone(&node));
    watcher
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::new(template(&[])),
        })
        .await;
    let payload = tx(&[coin(1, 0)], &[1_000]);
    submit(&mut watcher, &payload).await.unwrap();
    sent(&mut received);

    node.spend(&coin(1, 0));
    watcher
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
    let (mut watcher, mut received) = watcher(Arc::clone(&node));
    watcher
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::new(template(&[])),
        })
        .await;
    let payload = tx(&[coin(1, 0)], &[1_000]);
    submit(&mut watcher, &payload).await.unwrap();
    sent(&mut received);

    // The node still reports the coin (its lookup lags), but its template
    // holds a public spend of it.
    let public = tx(&[coin(1, 0)], &[2_000]);
    watcher
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::new(template(&[(public, 500)])),
        })
        .await;
    let commands = sent(&mut received);
    assert!(commands.iter().any(
        |command| matches!(command, NotifyCmd::Drop { dropped, .. } if dropped == &vec![payload.compute_txid()])
    ));
    assert_eq!(watcher.status().held, 0);
}

#[tokio::test]
async fn a_mined_payload_leaves_the_store_on_the_new_tip() {
    let node = Arc::new(FakeNode::default().with_coin(coin(1, 0), COIN_VALUE));
    let (mut watcher, mut received) = watcher(Arc::clone(&node));
    watcher
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::new(template(&[])),
        })
        .await;
    let payload = tx(&[coin(1, 0)], &[1_000]);
    submit(&mut watcher, &payload).await.unwrap();
    sent(&mut received);

    let mut next = template(&[]);
    next.previousblockhash =
        "00000000000000000000000000000000000000000000000000000000000beef1".to_string();
    node.mined.lock().unwrap().insert(
        BlockHash::from_str(&next.previousblockhash).unwrap(),
        vec![payload.compute_txid()],
    );
    node.spend(&coin(1, 0));
    watcher
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::new(next),
        })
        .await;
    let commands = sent(&mut received);
    assert_eq!(commands.len(), 1);
    assert!(
        matches!(&commands[0], NotifyCmd::SendToAll { template } if template.transactions.is_empty())
    );
    assert_eq!(watcher.status().held, 0);
}

#[tokio::test]
async fn a_payload_that_fails_in_the_whole_block_is_found_and_dropped() {
    let node = Arc::new(
        FakeNode::default()
            .with_coin(coin(1, 0), COIN_VALUE)
            .with_coin(coin(2, 0), COIN_VALUE),
    );
    let (mut watcher, mut received) = watcher(Arc::clone(&node));
    watcher
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::new(template(&[])),
        })
        .await;
    let good = tx(&[coin(1, 0)], &[1_000]);
    let bad = tx(&[coin(2, 0)], &[1_000]);
    submit(&mut watcher, &good).await.unwrap();
    submit(&mut watcher, &bad).await.unwrap();
    sent(&mut received);

    // On a new tip the second no longer holds.
    node.invalid.lock().unwrap().insert(bad.compute_txid());
    let mut next = template(&[]);
    next.previousblockhash =
        "00000000000000000000000000000000000000000000000000000000000beef2".to_string();
    watcher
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
    assert_eq!(watcher.status().held, 1);
}

#[tokio::test]
async fn withdraw_passes_on_and_forgets_the_template() {
    let node = Arc::new(FakeNode::default().with_coin(coin(1, 0), COIN_VALUE));
    let (mut watcher, mut received) = watcher(Arc::clone(&node));
    watcher
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::new(template(&[])),
        })
        .await;
    watcher.on_template_command(NotifyCmd::Withdraw).await;
    assert!(matches!(
        sent(&mut received).last(),
        Some(NotifyCmd::Withdraw)
    ));
    assert!(matches!(
        submit(&mut watcher, &tx(&[coin(1, 0)], &[1_000])).await,
        Err(Refused::NoVerdict(_))
    ));
}

#[tokio::test]
async fn a_template_is_passed_on_while_a_proposal_runs_and_filled_after() {
    let node = Arc::new(FakeNode::default().with_coin(coin(1, 0), COIN_VALUE));
    let (handle, commands) = WatcherHandle::new();
    let (input, watcher_input) = mpsc::channel(16);
    let (watcher_output, mut output) = mpsc::channel(16);
    tokio::spawn(run_watcher(
        Arc::clone(&node) as Arc<dyn WatcherNode>,
        settings(),
        watcher_input,
        watcher_output,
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
