// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;
use crate::out_of_band::envelope::{EnvelopeSettings, Note};
use crate::out_of_band::test_support::{
    coin, commit_tx, other_script, p2pkh_unlock, signed, signing_key, small_template, template, tx,
    tx_of_size, tx_with,
};
use crate::stratum::sv2::ProvidedTemplate;
use async_trait::async_trait;
use bitcoin::consensus::serialize;
use bitcoin::{Block, ScriptBuf, Transaction};
use std::collections::HashSet;
use std::sync::Mutex;
use tokio::sync::Semaphore;

mod beaten;
mod newest;
mod news;
mod reorg;
mod slow;

/// A node that knows `coins`, finds a proposal holding any of `invalid`
/// invalid, knows which txids each block mined and the parent and height
/// of each block in `parents`, and has every block on its active chain but
/// those in `inactive`.
#[derive(Default)]
struct FakeNode {
    coins: Mutex<HashMap<OutPoint, Coin>>,
    /// Confirmed coins the mempool spends.
    spent_in_mempool: Mutex<HashMap<OutPoint, Coin>>,
    invalid: Mutex<HashSet<Txid>>,
    mined: Mutex<HashMap<BlockHash, Vec<Txid>>>,
    parents: Mutex<HashMap<BlockHash, (BlockHash, u32)>>,
    inactive: Mutex<HashSet<BlockHash>>,
    /// Median times past by block; a block without one has none.
    times: Mutex<HashMap<BlockHash, i64>>,
    /// Ticks by block, as BCHN with CHIP-2025-03 and Knuth give them.
    ticks: Mutex<HashMap<BlockHash, i64>>,
    /// Each block's transactions, for its envelope commits; a block
    /// without any here has none.
    transactions: Mutex<HashMap<BlockHash, Vec<Transaction>>>,
    /// Blocks whose transactions the node cannot give.
    unreadable: Mutex<HashSet<BlockHash>>,
    /// Blocks the node cannot give at all.
    missing: Mutex<HashSet<BlockHash>>,
    /// Each proposal so far: its parent, and how long its check might take.
    proposed: Mutex<Vec<(BlockHash, Duration)>>,
    /// The verdicts on the next proposals, each after that long. One that is
    /// `None` is judged as the others are.
    next_verdicts: Mutex<VecDeque<Option<(Duration, Verdict)>>>,
    /// SigChecks by transaction; one that is not here runs one.
    sig_checks: Mutex<HashMap<Txid, u64>>,
    /// The SigChecks a block may run; any number when not set.
    max_sig_checks: Mutex<Option<u64>>,
    /// How long a proposal takes; 3 ms when not set.
    check_time: Mutex<Option<Duration>>,
    claims: Mutex<Vec<u64>>,
    no_verdict: Mutex<bool>,
    /// When set, a proposal waits for this before its verdict.
    gate: Mutex<Option<Arc<tokio::sync::Notify>>>,
    /// Coins asked for with [`OutOfBandNode::coin`].
    lookups: Mutex<usize>,
    /// When set, the answer to each of those uses up a permit.
    answers: Mutex<Option<Arc<Semaphore>>>,
}

impl FakeNode {
    fn with_coin(self, outpoint: OutPoint, value: u64) -> Self {
        self.with_locked_coin(outpoint, value, other_script())
    }

    fn with_locked_coin(self, outpoint: OutPoint, value: u64, script_pubkey: ScriptBuf) -> Self {
        self.coins.lock().unwrap().insert(
            outpoint,
            Coin {
                value,
                script_pubkey,
                confirmations: 6,
            },
        );
        self
    }

    /// Spend `outpoint` in the mempool: it is still confirmed.
    fn spend(&self, outpoint: &OutPoint) {
        if let Some(coin) = self.coins.lock().unwrap().remove(outpoint) {
            self.spent_in_mempool
                .lock()
                .unwrap()
                .insert(*outpoint, coin);
        }
    }

    fn proposals(&self) -> usize {
        self.proposed.lock().unwrap().len()
    }

    /// Wait until the node was asked for `count` checks.
    async fn asked_to_check(&self, count: usize) {
        while self.proposals() < count {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// From here on a check waits at the gate.
    fn hold_checks(&self) {
        *self.gate.lock().unwrap() = Some(Arc::new(tokio::sync::Notify::new()));
    }

    /// Let the check that waits at the gate go on, and all after it.
    fn release_checks(&self) {
        if let Some(gate) = self.gate.lock().unwrap().take() {
            gate.notify_one();
        }
    }

    /// Give `verdicts` on the next proposals.
    fn answer_next(&self, verdicts: impl IntoIterator<Item = Option<(Duration, Verdict)>>) {
        self.next_verdicts.lock().unwrap().extend(verdicts);
    }

    fn lookups(&self) -> usize {
        *self.lookups.lock().unwrap()
    }

    /// From here on no coin is looked up without a permit.
    fn hold_answers(&self) -> Arc<Semaphore> {
        let answers = Arc::new(Semaphore::new(0));
        *self.answers.lock().unwrap() = Some(Arc::clone(&answers));
        answers
    }

    /// Wait until the node was asked for `count` coins.
    async fn asked_for(&self, count: usize) {
        while self.lookups() < count {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    fn runs_too_many_sig_checks(&self, block: &Block) -> bool {
        let counts = self.sig_checks.lock().unwrap();
        let run: u64 = block
            .txdata
            .iter()
            .skip(1)
            .map(|transaction| counts.get(&transaction.compute_txid()).unwrap_or(&1))
            .sum();
        self.max_sig_checks
            .lock()
            .unwrap()
            .is_some_and(|most| run > most)
    }

    /// Have the node know the outputs of `transaction` as coins with
    /// `confirmations`, none in the mempool, and those it spends as spent.
    fn publish(&self, transaction: &Transaction, confirmations: u32) {
        for input in &transaction.input {
            self.spend(&input.previous_output);
        }
        let txid = transaction.compute_txid();
        let mut coins = self.coins.lock().unwrap();
        for (vout, output) in transaction.output.iter().enumerate() {
            coins.insert(
                OutPoint::new(txid, vout as u32),
                Coin {
                    value: output.value.to_sat(),
                    script_pubkey: output.script_pubkey.clone(),
                    confirmations,
                },
            );
        }
    }

    /// The opposite of [`Self::publish`], as when a reorg undoes a block.
    fn unpublish(&self, transaction: &Transaction) {
        let txid = transaction.compute_txid();
        let mut coins = self.coins.lock().unwrap();
        coins.retain(|outpoint, _| outpoint.txid != txid);
        let mut spent = self.spent_in_mempool.lock().unwrap();
        for input in &transaction.input {
            coins.extend(spent.remove_entry(&input.previous_output));
        }
    }

    /// Give `outpoint` this many confirmations: none in the mempool.
    fn confirm(&self, outpoint: &OutPoint, confirmations: u32) {
        let mut coins = self.coins.lock().unwrap();
        coins.get_mut(outpoint).unwrap().confirmations = confirmations;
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
        *self.lookups.lock().unwrap() += 1;
        let answers = self.answers.lock().unwrap().clone();
        if let Some(answers) = answers {
            answers.acquire().await.unwrap().forget();
        }
        Ok(self.coins.lock().unwrap().get(&outpoint).cloned())
    }

    async fn confirmed_coin(&self, outpoint: OutPoint) -> Result<Option<Coin>, String> {
        let unspent = self.coins.lock().unwrap().get(&outpoint).cloned();
        Ok(unspent.or_else(|| {
            self.spent_in_mempool
                .lock()
                .unwrap()
                .get(&outpoint)
                .cloned()
        }))
    }

    async fn propose(&self, block: &Block, within: Duration) -> Verdict {
        self.proposed
            .lock()
            .unwrap()
            .push((block.header.prev_blockhash, within));
        self.claims
            .lock()
            .unwrap()
            .push(block.txdata[0].output[0].value.to_sat());
        let gate = self.gate.lock().unwrap().clone();
        if let Some(gate) = gate {
            gate.notified().await;
        }
        let next = self.next_verdicts.lock().unwrap().pop_front().flatten();
        if let Some((after, verdict)) = next {
            tokio::time::sleep(after).await;
            return verdict;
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
        } else if self.runs_too_many_sig_checks(block) {
            Verdict::Invalid("blk-bad-inputs".to_string())
        } else {
            let check_time = *self.check_time.lock().unwrap();
            Verdict::Valid(check_time.unwrap_or(Duration::from_millis(3)))
        }
    }

    async fn block(&self, hash: BlockHash, txids: bool) -> Result<ChainBlock, String> {
        if self.missing.lock().unwrap().contains(&hash) {
            return Err(format!("cannot give {hash}"));
        }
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

    async fn block_transactions(&self, hash: BlockHash) -> Result<Vec<Transaction>, String> {
        if self.unreadable.lock().unwrap().contains(&hash) {
            return Err(format!("cannot read {hash}"));
        }
        Ok(self
            .transactions
            .lock()
            .unwrap()
            .get(&hash)
            .cloned()
            .unwrap_or_default())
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
        envelope: EnvelopeSettings::default(),
        coinbase_size: CoinbaseSize::default(),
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

/// The service on `node` as it runs in a pool node: what submits to it, what
/// the relay sends templates to, and what the notifier gets.
fn running(
    node: &Arc<FakeNode>,
    settings: OutOfBandSettings,
) -> (
    OutOfBandHandle,
    mpsc::Sender<NotifyCmd>,
    mpsc::Receiver<NotifyCmd>,
) {
    running_telling(node, settings, None)
}

/// [`running`], with what becomes of payloads told to `news`.
fn running_telling(
    node: &Arc<FakeNode>,
    settings: OutOfBandSettings,
    news: Option<News>,
) -> (
    OutOfBandHandle,
    mpsc::Sender<NotifyCmd>,
    mpsc::Receiver<NotifyCmd>,
) {
    let (handle, commands) = OutOfBandHandle::new();
    let (input, out_of_band_input) = mpsc::channel(16);
    let (out_of_band_output, output) = mpsc::channel(16);
    tokio::spawn(run_out_of_band(
        Arc::clone(node) as Arc<dyn OutOfBandNode>,
        settings,
        out_of_band_input,
        out_of_band_output,
        commands,
        None,
        news,
    ));
    (handle, input, output)
}

/// The next command the notifier gets.
async fn next_command(output: &mut mpsc::Receiver<NotifyCmd>) -> NotifyCmd {
    let command = tokio::time::timeout(Duration::from_secs(5), output.recv()).await;
    command
        .expect("no command came")
        .expect("the service stopped")
}

/// The next template the notifier gets.
async fn next_job(output: &mut mpsc::Receiver<NotifyCmd>) -> Arc<BlockTemplate> {
    match next_command(output).await {
        NotifyCmd::SendToAll { template } => template,
        _ => panic!("expected a template"),
    }
}

/// Hand `template` to a [`running`] service.
async fn relay(input: &mpsc::Sender<NotifyCmd>, template: &Arc<BlockTemplate>) {
    let template = Arc::clone(template);
    let sent = input.send(NotifyCmd::SendToAll { template }).await;
    assert!(sent.is_ok());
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
    submit_raw_by(service, vec![serialize(transaction)], Route::Local).await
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

/// What a Template Provider's coinbase value has in fees it does not say, so
/// a payload alone claims its own fee and nothing more: with the public fees
/// on top the node would call it invalid.
#[tokio::test]
async fn a_payload_on_a_providers_template_claims_its_own_fee_alone() {
    let node = Arc::new(FakeNode::default().with_coin(coin(1, 0), COIN_VALUE));
    let (mut service, mut received) = service(Arc::clone(&node));
    let mut provided = template(&[(tx(&[coin(2, 0)], &[1_000]), 700)]);
    provided.transactions[0].fee = 0;
    provided.provided = Some(ProvidedTemplate::disconnected());
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::new(provided.clone()),
        })
        .await;
    sent(&mut received);

    let accepted = submit(&mut service, &tx(&[coin(1, 0)], &[1_000]))
        .await
        .unwrap();
    assert_eq!(
        *node.claims.lock().unwrap(),
        vec![accepted.fee, provided.coinbasevalue + accepted.fee]
    );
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
    // The filled template alone, with no new proposal.
    let commands = sent(&mut received);
    assert_eq!(commands.len(), 1);
    assert!(
        matches!(&commands[0], NotifyCmd::SendToAll { template } if template.transactions.len() == 1)
    );
    assert_eq!(node.proposals(), proposals);
}

/// A spend of coins 0 to 4 of `seed` whose unlocking scripts hold 10,000
/// bytes each: they allow it 1,540 SigChecks, more than a block as small as
/// chipnet's.
fn large_scripts(seed: u8) -> Transaction {
    let coins: Vec<OutPoint> = (0..5).map(|vout| coin(seed, vout)).collect();
    let unlock = ScriptBuf::from_bytes(vec![0x51; 10_000]);
    tx_with(&coins, &unlock, &[1_000], 0)
}

/// The txids of each template sent, and none for any other command.
fn jobs(received: &mut mpsc::Receiver<NotifyCmd>) -> Vec<Vec<String>> {
    sent(received)
        .iter()
        .map(|command| match command {
            NotifyCmd::SendToAll { template } => template_txids(template),
            _ => Vec::new(),
        })
        .collect()
}

/// A service on a node whose blocks run 1,418 SigChecks at most, with the
/// template of `public` in it, that holds [`large_scripts`] of coin 1
/// running `sig_checks` of them.
async fn holding_large_scripts(
    public: &[(Transaction, u64)],
    sig_checks: u64,
) -> (
    Arc<FakeNode>,
    OutOfBand,
    mpsc::Receiver<NotifyCmd>,
    Transaction,
) {
    let mut node = FakeNode::default().with_coin(coin(2, 0), COIN_VALUE);
    for vout in 0..5 {
        node = node.with_coin(coin(1, vout), COIN_VALUE);
    }
    let node = Arc::new(node);
    *node.max_sig_checks.lock().unwrap() = Some(1_418);
    let large = large_scripts(1);
    node.sig_checks
        .lock()
        .unwrap()
        .insert(large.compute_txid(), sig_checks);
    let (mut service, mut received) = service(Arc::clone(&node));
    refresh(&mut service, public).await;
    assert_eq!(jobs(&mut received).len(), 1);
    submit(&mut service, &large).await.unwrap();
    (node, service, received, large)
}

/// Give `service` a template on the same tip, in a small block, with
/// `public` in it.
async fn refresh(service: &mut OutOfBand, public: &[(Transaction, u64)]) {
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::new(small_template(public)),
        })
        .await;
}

#[tokio::test]
async fn large_scripts_go_into_a_small_block_once_the_node_takes_it_whole() {
    let public = tx(&[coin(3, 0)], &[1_000]);
    let (node, _service, mut received, large) =
        holding_large_scripts(&[(public.clone(), 500)], 1_417).await;
    let job = jobs(&mut received).pop().unwrap();
    assert_eq!(job.len(), 2);
    assert!(job.contains(&large.compute_txid().to_string()));
    // Alone, then the whole block.
    assert_eq!(node.proposals(), 2);
}

#[tokio::test]
async fn one_sig_check_too_many_beside_the_public_ones_waits_and_others_go_in() {
    let public = tx(&[coin(3, 0)], &[1_000]);
    let base = [(public.clone(), 500)];
    let (node, mut service, mut received, large) = holding_large_scripts(&base, 1_418).await;
    // Valid alone, so it is held; no job has it.
    assert_eq!(jobs(&mut received), Vec::<Vec<String>>::new());
    assert_eq!((service.status().held, service.status().in_work), (1, 0));

    // It is not tried again where as many are left, and does not hold up one
    // that pays less per byte.
    let behind = tx_with(&[coin(2, 0)], &p2pkh_unlock(0x41), &[1_000], 50_000);
    submit(&mut service, &behind).await.unwrap();
    assert!(
        service.held.by_priority()[0]
            .payload
            .contains(&large.compute_txid())
    );
    let job = jobs(&mut received).pop().unwrap();
    assert!(job.contains(&behind.compute_txid().to_string()));
    assert!(!job.contains(&large.compute_txid().to_string()));
    let proposals = node.proposals();
    refresh(&mut service, &base).await;
    assert_eq!(jobs(&mut received), vec![job]);
    assert_eq!(node.proposals(), proposals);

    // With the public transaction gone there is one more for it.
    node.spend(&coin(2, 0));
    refresh(&mut service, &[]).await;
    let job = jobs(&mut received).pop().unwrap();
    assert_eq!(job, vec![large.compute_txid().to_string()]);
}

/// A check that alone could tell that a payload fits says nothing of a
/// block with less left for it.
#[tokio::test]
async fn large_scripts_are_checked_again_when_fewer_sig_checks_are_left() {
    let public = tx(&[coin(3, 0)], &[1_000]);
    let (node, mut service, mut received, large) = holding_large_scripts(&[], 1_417).await;
    let filled = vec![large.compute_txid().to_string()];
    assert_eq!(jobs(&mut received), vec![filled.clone()]);
    let proposals = node.proposals();
    // As many as when it passed.
    refresh(&mut service, &[]).await;
    assert_eq!(jobs(&mut received), vec![filled]);
    assert_eq!(node.proposals(), proposals);
    // One less: the plain template goes out while the node checks.
    refresh(&mut service, &[(public.clone(), 500)]).await;
    let sent = jobs(&mut received);
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0], vec![public.compute_txid().to_string()]);
    assert_eq!(sent[1].len(), 2);
    assert_eq!(node.proposals(), proposals + 1);
    // More again than at the last check.
    refresh(&mut service, &[]).await;
    assert_eq!(jobs(&mut received).len(), 1);
    assert_eq!(node.proposals(), proposals + 1);
}

/// Give `service` a Template Provider's template on the same tip, in a small
/// block, with `public` in it: neither what it pays nor its SigChecks are
/// known.
async fn refresh_provided(service: &mut OutOfBand, public: &Transaction) {
    let mut provided = small_template(&[(public.clone(), 0)]);
    provided.transactions[0].sigops = 0;
    provided.provided = Some(ProvidedTemplate::disconnected());
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::new(provided),
        })
        .await;
}

/// What a provider's template gets when, on the same tip, its public
/// transaction is replaced by one of the same size that runs `sig_checks`,
/// beside a payload that runs 1,000 and may run more than the 1,418 of the
/// block. Returns the txids in each job and how many proposals it took.
async fn after_a_provider_changed_its_template(sig_checks: u64) -> (Vec<Vec<String>>, usize) {
    let (node, mut service, mut received, large) = holding_large_scripts(&[], 1_000).await;
    let [first, second] = [3, 4].map(|seed| tx(&[coin(seed, 0)], &[1_000]));
    node.sig_checks
        .lock()
        .unwrap()
        .insert(second.compute_txid(), sig_checks);
    refresh_provided(&mut service, &first).await;
    let job = jobs(&mut received).pop().unwrap();
    assert!(job.contains(&large.compute_txid().to_string()));
    let proposals = node.proposals();
    refresh_provided(&mut service, &second).await;
    (jobs(&mut received), node.proposals() - proposals)
}

/// Both templates count the same SigChecks by their bytes, so only the node
/// tells whether the second takes the payload too.
#[tokio::test]
async fn a_providers_new_template_is_checked_again_with_a_payload_that_was_tried() {
    let (jobs, proposals) = after_a_provider_changed_its_template(418).await;
    let sizes: Vec<usize> = jobs.iter().map(Vec::len).collect();
    assert_eq!((sizes, proposals), (vec![1, 2], 1));
}

#[tokio::test]
async fn one_sig_check_too_many_on_a_providers_new_template_reaches_no_miner() {
    let (jobs, _) = after_a_provider_changed_its_template(419).await;
    let sizes: Vec<usize> = jobs.iter().map(Vec::len).collect();
    assert_eq!(sizes, vec![1]);
}

/// Its bytes show that it fits, whatever the provider's transactions run.
#[tokio::test]
async fn a_payload_that_fits_by_its_bytes_needs_no_new_check_on_a_providers_template() {
    let node = Arc::new(FakeNode::default().with_coin(coin(1, 0), COIN_VALUE));
    let (mut service, mut received) = service(Arc::clone(&node));
    let [first, second] = [3, 4].map(|seed| tx(&[coin(seed, 0)], &[1_000]));
    refresh_provided(&mut service, &first).await;
    submit(&mut service, &tx(&[coin(1, 0)], &[1_000]))
        .await
        .unwrap();
    jobs(&mut received);
    let proposals = node.proposals();
    refresh_provided(&mut service, &second).await;
    let sizes: Vec<usize> = jobs(&mut received).iter().map(Vec::len).collect();
    assert_eq!(sizes, vec![2]);
    assert_eq!(node.proposals(), proposals);
}

/// The most a payload may have in a small block beside a pool coinbase of
/// `coinbase` bytes: one byte more is refused before the node is asked, and
/// nobody waits.
async fn a_small_block_takes_at_most(most: usize, coinbase: u64) {
    let node = Arc::new(FakeNode::default().with_coin(coin(1, 0), COIN_VALUE));
    let (mut service, _received) = service(Arc::clone(&node));
    service.settings.coinbase_size.set(coinbase);
    refresh(&mut service, &[]).await;
    let refused = submit(&mut service, &tx_of_size(1, most + 1)).await;
    assert_eq!(
        refused,
        Err(Refused::Rules(format!(
            "it is {} bytes, and a block has room for {most} now",
            most + 1
        )))
    );
    assert_eq!((node.lookups(), node.proposals()), (0, 0));
    let accepted = submit(&mut service, &tx_of_size(1, most)).await;
    assert_eq!(accepted.unwrap().size, most as u64);
    assert_eq!(service.status().in_work, 1);
}

#[tokio::test]
async fn a_payload_larger_than_a_block_is_refused_and_the_largest_is_not() {
    a_small_block_takes_at_most(198_919, 0).await;
}

/// Held but too large for every job, it would wait for nothing.
#[tokio::test]
async fn a_large_pool_coinbase_leaves_less_room_for_a_payload() {
    a_small_block_takes_at_most(196_549, 2_370).await;
}

/// Each input costs the node a lookup, so a payload with too many costs none.
#[tokio::test]
async fn a_payload_with_an_input_too_many_costs_no_lookup() {
    let inputs: Vec<OutPoint> = (0..3).map(|vout| coin(1, vout)).collect();
    let node = inputs.iter().fold(FakeNode::default(), |node, &input| {
        node.with_coin(input, COIN_VALUE)
    });
    let node = Arc::new(node);
    let two = OutOfBandSettings {
        max_inputs: 2,
        ..settings()
    };
    let (mut service, _received) = service_with(Arc::clone(&node), two);
    refresh(&mut service, &[]).await;
    assert!(matches!(
        submit(&mut service, &tx(&inputs, &[1_000])).await,
        Err(Refused::Rules(_))
    ));
    assert_eq!(node.lookups(), 0);
    submit(&mut service, &tx(&inputs[..2], &[1_000]))
        .await
        .unwrap();
    assert_eq!(node.lookups(), 2);
}

/// What the notifier may take out of a block has to say what it pays.
#[tokio::test]
async fn a_package_goes_out_with_what_each_of_its_transactions_pays() {
    let node = Arc::new(FakeNode::default().with_coin(coin(1, 0), COIN_VALUE));
    let (mut service, mut received) = service(Arc::clone(&node));
    refresh(&mut service, &[]).await;
    sent(&mut received);
    let parent = tx(&[coin(1, 0)], &[3_000_000, 1_500_000]);
    let child = |vout: u32| tx(&[OutPoint::new(parent.compute_txid(), vout)], &[1_000_000]);
    let package = [parent.clone(), child(0), child(1)];
    let raw = package.iter().map(serialize).collect();
    submit_raw_by(&mut service, raw, Route::Local)
        .await
        .unwrap();
    let commands = sent(&mut received);
    let [NotifyCmd::SendToAll { template }] = &commands[..] else {
        panic!("expected one template");
    };
    let listed: HashMap<&str, u64> = template
        .transactions
        .iter()
        .map(|transaction| (transaction.txid.as_str(), transaction.fee))
        .collect();
    let fees = package.map(|transaction| listed[transaction.compute_txid().to_string().as_str()]);
    assert_eq!(fees, [500_000, 2_000_000, 500_000]);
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

/// The payload spending coin `n`, as a quote takes it.
fn quoted(n: u8, left: u64) -> Payload {
    Payload::from_raw(&[serialize(&tx(&[coin(n, 0)], &[left]))]).unwrap()
}

#[tokio::test]
async fn a_quote_says_what_each_way_in_asks_and_holds_nothing() {
    let node = Arc::new(
        FakeNode::default()
            .with_coin(coin(1, 0), COIN_VALUE)
            .with_coin(coin(2, 0), 2_000),
    );
    let (mut service, mut received) = service(Arc::clone(&node));
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::new(template(&[])),
        })
        .await;
    sent(&mut received);

    let payload = quoted(1, 1_000);
    let quote = service.quote(&payload).await.unwrap();
    assert_eq!((quote.id, quote.fee), (payload.id(), COIN_VALUE - 1_000));
    assert_eq!((quote.size, quote.check_ms), (payload.size(), 3));
    assert_eq!(quote.envelope_burn, payload.size());
    // Twice the bar, before either is rounded up.
    assert!((2 * quote.bar - 1..=2 * quote.bar).contains(&quote.envelope_bar));
    assert_eq!(service.status(), OutOfBandStatus::default());
    assert!(sent(&mut received).is_empty());

    // It is the bar the payload then clears, and a payload held already
    // costs the node no other proposal.
    let accepted = submit(&mut service, &payload.transactions()[0])
        .await
        .unwrap();
    assert_eq!(accepted.bar, quote.bar);
    let proposals = node.proposals();
    assert_eq!(service.quote(&payload).await.unwrap(), quote);
    assert_eq!(node.proposals(), proposals);

    // One that pays too little still learns what it needs to pay.
    let quote = service.quote(&quoted(2, 1_000)).await.unwrap();
    assert_eq!(quote.fee, 1_000);
    assert!(quote.bar > quote.fee);
}

/// The node is through its second look at a payload sooner, since it kept
/// the signatures. No other node has them.
#[tokio::test]
async fn a_payload_quoted_first_pays_for_the_first_check() {
    let node = Arc::new(FakeNode::default().with_coin(coin(1, 0), COIN_VALUE));
    let (mut service, _received) = service(Arc::clone(&node));
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::new(template(&[])),
        })
        .await;
    *node.check_time.lock().unwrap() = Some(Duration::from_millis(300));
    let payload = quoted(1, 1_000);
    let quote = service.quote(&payload).await.unwrap();
    assert_eq!(quote.check_ms, 300);
    *node.check_time.lock().unwrap() = Some(Duration::from_millis(1));
    let accepted = submit(&mut service, &payload.transactions()[0])
        .await
        .unwrap();
    assert_eq!((accepted.check_ms, accepted.bar), (300, quote.bar));
}

/// Any node of the pool may mine it, and most ask for the default margin.
#[tokio::test]
async fn a_quote_asks_the_default_bar_of_a_node_that_takes_less() {
    let node = Arc::new(FakeNode::default().with_coin(coin(1, 0), COIN_VALUE));
    let mut settings = settings();
    settings.bar.margin /= 2.0;
    let (mut service, _received) = service_with(node, settings);
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::new(template(&[])),
        })
        .await;
    let payload = quoted(1, 1_000);
    let quote = service.quote(&payload).await.unwrap();
    let accepted = submit(&mut service, &payload.transactions()[0])
        .await
        .unwrap();
    // Twice what this node asks above the ordinary fee of 1 sat per byte,
    // before either is rounded up.
    let twice = 2 * accepted.bar - payload.size();
    assert!((twice - 1..=twice).contains(&quote.bar), "{quote:?}");
}

#[tokio::test]
async fn a_quote_asks_the_bar_of_a_node_that_takes_more() {
    let node = Arc::new(FakeNode::default().with_coin(coin(1, 0), COIN_VALUE));
    let mut settings = settings();
    settings.bar.margin *= 2.0;
    let (mut service, _received) = service_with(node, settings);
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::new(template(&[])),
        })
        .await;
    let payload = quoted(1, 1_000);
    let quote = service.quote(&payload).await.unwrap();
    let accepted = submit(&mut service, &payload.transactions()[0])
        .await
        .unwrap();
    assert_eq!(quote.bar, accepted.bar);
}

/// A node that asks half of what most do, with what it sends and a payload
/// that pays `short` satoshis less than the whole pool asks.
async fn under_the_pools_bar(
    short: u64,
) -> (Arc<FakeNode>, OutOfBand, mpsc::Receiver<NotifyCmd>, Payload) {
    let node = Arc::new(FakeNode::default().with_coin(coin(1, 0), COIN_VALUE));
    let mut settings = settings();
    settings.bar.margin /= 2.0;
    let (mut service, received) = service_with(Arc::clone(&node), settings);
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::new(template(&[])),
        })
        .await;
    let asked = service.quote(&quoted(1, 1_000)).await.unwrap().bar;
    let payload = quoted(1, COIN_VALUE - asked + short);
    (node, service, received, payload)
}

async fn submit_for_pool(service: &mut OutOfBand, payload: &Payload) -> Result<Accepted, Refused> {
    submit_as(service, payload.clone(), Route::Local, None, true).await
}

#[tokio::test]
async fn a_payload_to_announce_pays_what_the_pool_asks() {
    let (_node, mut service, _received, payload) = under_the_pools_bar(0).await;
    let accepted = submit_for_pool(&mut service, &payload).await.unwrap();
    assert_eq!(accepted.fee, accepted.pool_bar);
    assert!(accepted.fee > accepted.bar);
    assert_eq!(service.status().held, 1);
}

/// Held here alone, it would keep out a version that pays the pool enough.
#[tokio::test]
async fn a_payload_to_announce_that_pays_a_satoshi_less_is_not_held() {
    let (_node, mut service, _received, payload) = under_the_pools_bar(1).await;
    let refused = submit_for_pool(&mut service, &payload).await.unwrap_err();
    assert!(
        matches!(refused, Refused::UnderBar { fee, bar } if bar == fee + 1),
        "{refused:?}"
    );
    assert_eq!(service.status().held, 0);
}

#[tokio::test]
async fn a_payload_that_stays_here_pays_what_this_node_asks() {
    let (_node, mut service, _received, payload) = under_the_pools_bar(1).await;
    let accepted = submit_payload(&mut service, payload, Route::Local, None).await;
    let accepted = accepted.unwrap();
    assert_eq!(accepted.pool_bar, accepted.fee + 1);
    assert_eq!(service.status().held, 1);
}

#[tokio::test]
async fn a_payload_to_announce_still_pays_the_pools_bar_when_checked_again() {
    let (node, mut service, _received, payload) = under_the_pools_bar(1).await;
    *node.no_verdict.lock().unwrap() = true;
    let refused = submit_for_pool(&mut service, &payload).await.unwrap_err();
    assert!(
        matches!(refused, Refused::NoVerdict { kept: true, .. }),
        "{refused:?}"
    );
    *node.no_verdict.lock().unwrap() = false;
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::new(template(&[])),
        })
        .await;
    assert_eq!(service.status(), OutOfBandStatus::default());
}

#[tokio::test]
async fn a_quote_refuses_what_cannot_be_mined_and_keeps_none_of_it() {
    let node = Arc::new(FakeNode::default().with_coin(coin(1, 0), COIN_VALUE));
    let (mut service, _received) = service(Arc::clone(&node));
    let payload = quoted(1, 1_000);
    let no_verdict = |refused| matches!(refused, Refused::NoVerdict { kept: false, .. });
    assert!(no_verdict(service.quote(&payload).await.unwrap_err()));
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::new(template(&[])),
        })
        .await;
    *node.no_verdict.lock().unwrap() = true;
    assert!(no_verdict(service.quote(&payload).await.unwrap_err()));
    *node.no_verdict.lock().unwrap() = false;
    node.invalid.lock().unwrap().insert(payload.id());
    let refused = service.quote(&payload).await.unwrap_err();
    assert!(matches!(refused, Refused::Invalid(_)), "{refused:?}");
    let refused = service.quote(&quoted(9, 1_000)).await.unwrap_err();
    assert!(matches!(refused, Refused::LostRace(_)), "{refused:?}");
    assert_eq!(service.status(), OutOfBandStatus::default());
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
        Err(Refused::NoVerdict { kept, reason }) => assert!(kept, "{reason}"),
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
        Err(Refused::NoVerdict { .. })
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
            .on_command(OutOfBandCmd::PublicSpend(tx(&[coin(1, 0)], &[2_000])))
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

/// The node tells each transaction of a block it takes, the payload's own
/// among them, before it gives a template on that block. The jobs that hold
/// it stay as they are.
#[tokio::test]
async fn a_payload_that_became_public_itself_leaves_the_jobs_holding_it() {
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

    assert!(service.on_command(OutOfBandCmd::PublicSpend(payload)).await);
    assert!(sent(&mut received).is_empty());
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
        .on_command(OutOfBandCmd::PublicSpend(tx(&[coin(2, 0)], &[2_000])))
        .await;
    assert!(sent(&mut received).is_empty());
    assert_eq!(service.status().held, 1);
}

/// A node with a P2PKH coin of [`signing_key`]'s, worth [`COIN_VALUE`].
fn node_with_p2pkh_coin(outpoint: OutPoint) -> Arc<FakeNode> {
    Arc::new(FakeNode::default().with_locked_coin(
        outpoint,
        COIN_VALUE,
        signing_key().p2pkh_script(),
    ))
}

/// A service on `node` sending proofs, and the receivers of its templates
/// and proofs.
fn proving_service(
    node: Arc<FakeNode>,
) -> (
    OutOfBand,
    mpsc::Receiver<NotifyCmd>,
    mpsc::Receiver<DoubleSpendProof>,
) {
    let (mut service, received) = service(node);
    let (proofs_tx, proofs) = mpsc::channel(8);
    service.send_proofs_to(proofs_tx);
    (service, received, proofs)
}

fn proofs_sent(proofs: &mut mpsc::Receiver<DoubleSpendProof>) -> Vec<DoubleSpendProof> {
    let mut sent = Vec::new();
    while let Ok(proof) = proofs.try_recv() {
        sent.push(proof);
    }
    sent
}

/// A signed spend of P2PKH `spent` paying `value`.
fn p2pkh_spend(spent: OutPoint, value: u64) -> Transaction {
    signed(tx(&[spent], &[value]), 0, COIN_VALUE)
}

#[tokio::test]
async fn a_public_spend_of_a_held_p2pkh_coin_sends_one_proof() {
    let node = node_with_p2pkh_coin(coin(1, 0));
    let (mut service, _received, mut proofs) = proving_service(Arc::clone(&node));
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::new(template(&[])),
        })
        .await;
    let payload = p2pkh_spend(coin(1, 0), 1_000);
    submit(&mut service, &payload).await.unwrap();

    let public = p2pkh_spend(coin(1, 0), 2_000);
    node.spend(&coin(1, 0));
    service
        .on_command(OutOfBandCmd::PublicSpend(public.clone()))
        .await;

    let sent = proofs_sent(&mut proofs);
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0],
        DoubleSpendProof::build(coin(1, 0), &signing_key().p2pkh_script(), &payload, &public)
            .unwrap()
    );
    assert_eq!(service.status().held, 0);

    // The same news again, as the template's lookup finds it too: no
    // second proof for the coin.
    service.on_command(OutOfBandCmd::PublicSpend(public)).await;
    assert!(proofs_sent(&mut proofs).is_empty());
}

#[tokio::test]
async fn a_public_spend_of_a_waiting_payloads_coin_sends_a_proof() {
    let node = Arc::new(
        FakeNode::default()
            .with_locked_coin(coin(1, 0), COIN_VALUE, signing_key().p2pkh_script())
            .with_locked_coin(coin(2, 0), COIN_VALUE, signing_key().p2pkh_script()),
    );
    // Room for one payload: the first, paying more, fills it.
    let first = p2pkh_spend(coin(2, 0), 500);
    let payload = p2pkh_spend(coin(1, 0), 1_000);
    let size = |t: &Transaction| Payload::from_transactions(vec![t.clone()]).unwrap().size();
    let (mut service, _received) = service_with(
        Arc::clone(&node),
        OutOfBandSettings {
            max_held_bytes: size(&first).max(size(&payload)),
            ..settings()
        },
    );
    let (proofs_tx, mut proofs) = mpsc::channel(8);
    service.send_proofs_to(proofs_tx);
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::new(template(&[])),
        })
        .await;
    assert_eq!(
        submit(&mut service, &first).await.unwrap().placed,
        Placed::Held
    );
    assert_eq!(
        submit(&mut service, &payload).await.unwrap().placed,
        Placed::Waiting
    );

    node.spend(&coin(1, 0));
    service
        .on_command(OutOfBandCmd::PublicSpend(p2pkh_spend(coin(1, 0), 2_000)))
        .await;

    assert_eq!(proofs_sent(&mut proofs).len(), 1);
}

#[tokio::test]
async fn no_proof_for_a_coin_that_is_not_p2pkh() {
    let node = Arc::new(FakeNode::default().with_coin(coin(1, 0), COIN_VALUE));
    let (mut service, _received, mut proofs) = proving_service(Arc::clone(&node));
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::new(template(&[])),
        })
        .await;
    submit(&mut service, &p2pkh_spend(coin(1, 0), 1_000))
        .await
        .unwrap();

    node.spend(&coin(1, 0));
    service
        .on_command(OutOfBandCmd::PublicSpend(p2pkh_spend(coin(1, 0), 2_000)))
        .await;

    assert_eq!(service.status().held, 0);
    assert!(proofs_sent(&mut proofs).is_empty());
}

#[tokio::test]
async fn no_proof_once_the_public_spend_is_mined() {
    let node = node_with_p2pkh_coin(coin(1, 0));
    let (mut service, _received, mut proofs) = proving_service(Arc::clone(&node));
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::new(template(&[])),
        })
        .await;
    submit(&mut service, &p2pkh_spend(coin(1, 0), 1_000))
        .await
        .unwrap();

    // Gone from the chain's coins too: a block mined the public spend.
    node.coins.lock().unwrap().remove(&coin(1, 0));
    service
        .on_command(OutOfBandCmd::PublicSpend(p2pkh_spend(coin(1, 0), 2_000)))
        .await;

    assert_eq!(service.status().held, 0);
    assert!(proofs_sent(&mut proofs).is_empty());
}

#[tokio::test]
async fn a_template_holding_the_public_spend_sends_the_proof() {
    let node = node_with_p2pkh_coin(coin(1, 0));
    let (mut service, _received, mut proofs) = proving_service(Arc::clone(&node));
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::new(template(&[])),
        })
        .await;
    let payload = p2pkh_spend(coin(1, 0), 1_000);
    submit(&mut service, &payload).await.unwrap();

    // The node's lookup still lags; its template holds the public spend.
    let public = p2pkh_spend(coin(1, 0), 2_000);
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::new(template(&[(public.clone(), 500)])),
        })
        .await;

    let sent = proofs_sent(&mut proofs);
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0],
        DoubleSpendProof::build(coin(1, 0), &signing_key().p2pkh_script(), &payload, &public)
            .unwrap()
    );
}

#[tokio::test]
async fn a_payload_that_lost_the_race_to_a_payment_still_sends_the_proof() {
    let node = node_with_p2pkh_coin(coin(1, 0));
    let (mut service, _received, mut proofs) = proving_service(Arc::clone(&node));
    // The payment came first: in the mempool and in the template.
    let public = p2pkh_spend(coin(1, 0), 2_000);
    node.spend(&coin(1, 0));
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::new(template(&[(public.clone(), 500)])),
        })
        .await;
    let payload = p2pkh_spend(coin(1, 0), 1_000);

    assert!(matches!(
        submit(&mut service, &payload).await,
        Err(Refused::LostRace(_))
    ));
    let sent = proofs_sent(&mut proofs);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].coin(), coin(1, 0));
}

/// The template is read once for all the coins asked for, and the next
/// template anew.
#[tokio::test]
async fn the_payment_for_a_proof_is_found_in_the_newest_template() {
    let script = signing_key().p2pkh_script();
    let node = Arc::new(
        FakeNode::default()
            .with_locked_coin(coin(1, 0), COIN_VALUE, script.clone())
            .with_locked_coin(coin(2, 0), COIN_VALUE, script),
    );
    let (mut service, _received, mut proofs) = proving_service(Arc::clone(&node));
    for paid in [coin(1, 0), coin(2, 0)] {
        node.spend(&paid);
        let payment = p2pkh_spend(paid, 2_000);
        service
            .on_template_command(NotifyCmd::SendToAll {
                template: Arc::new(template(&[(payment, 500)])),
            })
            .await;
        let refused = submit(&mut service, &p2pkh_spend(paid, 1_000)).await;
        assert!(matches!(refused, Err(Refused::LostRace(_))));
        let sent = proofs_sent(&mut proofs);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].coin(), paid);
    }
}

#[tokio::test]
async fn no_proof_without_a_template_holding_the_payment() {
    let node = node_with_p2pkh_coin(coin(1, 0));
    let (mut service, _received, mut proofs) = proving_service(Arc::clone(&node));
    node.spend(&coin(1, 0));
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::new(template(&[])),
        })
        .await;

    assert!(matches!(
        submit(&mut service, &p2pkh_spend(coin(1, 0), 1_000)).await,
        Err(Refused::LostRace(_))
    ));
    assert!(proofs_sent(&mut proofs).is_empty());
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

/// Jobs handed out before may hold a payload that the newest template has no
/// room for. The same payloads as before fill this one, but those jobs go.
#[tokio::test]
async fn a_spent_payload_that_only_older_jobs_hold_cleans_them() {
    let node = Arc::new(
        FakeNode::default()
            .with_coin(coin(1, 0), COIN_VALUE)
            .with_coin(coin(2, 0), COIN_VALUE),
    );
    let one = OutOfBandSettings {
        room: Room {
            max_payloads: 1,
            ..Room::default()
        },
        ..settings()
    };
    let (mut service, mut received) = service_with(Arc::clone(&node), one);
    let plain = Arc::new(template(&[]));
    let refresh = || NotifyCmd::SendToAll {
        template: Arc::clone(&plain),
    };
    service.on_template_command(refresh()).await;
    let older = tx(&[coin(1, 0)], &[900_000]);
    submit(&mut service, &older).await.unwrap();
    let better = tx(&[coin(2, 0)], &[1_000]);
    submit(&mut service, &better).await.unwrap();
    let last = sent(&mut received).pop();
    assert!(
        matches!(last, Some(NotifyCmd::SendToAll { template }) if template_txids(&template) == [better.compute_txid().to_string()])
    );

    node.spend(&coin(1, 0));
    service.on_template_command(refresh()).await;
    let commands = sent(&mut received);
    assert_eq!(commands.len(), 2);
    assert!(
        matches!(&commands[0], NotifyCmd::Drop { dropped, .. } if dropped == &vec![older.compute_txid()])
    );
    assert!(filled_with(&commands[1..], better.compute_txid()));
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
        Err(Refused::NoVerdict { .. })
    ));
}

#[tokio::test]
async fn a_template_is_passed_on_while_a_proposal_runs_and_filled_after() {
    let node = Arc::new(FakeNode::default().with_coin(coin(1, 0), COIN_VALUE));
    let (handle, input, mut output) = running(&node, settings());
    let first = Arc::new(template(&[]));
    relay(&input, &first).await;
    assert!(Arc::ptr_eq(&next_job(&mut output).await, &first));

    node.hold_checks();
    let payload = tx(&[coin(1, 0)], &[1_000]);
    let raw = vec![serialize(&payload)];
    let submitting = tokio::spawn(async move { handle.submit(raw, Route::Local).await });
    node.asked_to_check(1).await;

    // A template on a new tip goes out plain while the check runs.
    let mut next = template(&[]);
    next.previousblockhash =
        "00000000000000000000000000000000000000000000000000000000000beef2".to_string();
    let second = Arc::new(next);
    relay(&input, &second).await;
    assert!(Arc::ptr_eq(&next_job(&mut output).await, &second));

    // Once the check ends the payload is held, and the newer template, not
    // the one it was checked on, goes out filled, once and not plain again.
    node.release_checks();
    let accepted = submitting.await.unwrap().unwrap();
    assert_eq!(accepted.id, payload.compute_txid());
    let filled = next_job(&mut output).await;
    assert_eq!(filled.previousblockhash, second.previousblockhash);
    assert_eq!(
        template_txids(&filled),
        vec![payload.compute_txid().to_string()]
    );
    assert!(output.try_recv().is_err());
}

/// A [`running_telling`] service on block 100 that holds the payloads
/// spending coins 1 to `count`, all in work.
async fn running_with(
    count: u8,
    news: Option<News>,
) -> (
    Arc<FakeNode>,
    OutOfBandHandle,
    mpsc::Sender<NotifyCmd>,
    mpsc::Receiver<NotifyCmd>,
) {
    let node = (1..=count).fold(FakeNode::default(), |node, seed| {
        node.with_coin(coin(seed, 0), COIN_VALUE)
    });
    node.add_block(block_hash(101), block_hash(100), 101, Vec::new());
    let node = Arc::new(node);
    let (handle, input, mut output) = running_telling(&node, settings(), news);
    relay(&input, &template_on(block_hash(100))).await;
    next_job(&mut output).await;
    for seed in 1..=count {
        let raw = vec![serialize(&tx(&[coin(seed, 0)], &[1_000]))];
        handle.submit(raw, Route::Local).await.unwrap();
        next_job(&mut output).await;
    }
    (node, handle, input, output)
}

/// Miners have work on the new tip before the node answers anything.
#[tokio::test]
async fn work_on_a_new_tip_does_not_wait_for_the_coin_lookups() {
    let (node, _handle, input, mut output) = running_with(1, None).await;
    let answers = node.hold_answers();
    let next = template_on(block_hash(101));
    relay(&input, &next).await;
    assert!(Arc::ptr_eq(&next_job(&mut output).await, &next));
    answers.add_permits(1);
    assert_eq!(next_job(&mut output).await.transactions.len(), 1);
}

/// The lookups for a refresh of the old tip end with the one under way.
#[tokio::test]
async fn work_on_a_new_tip_waits_for_one_lookup_of_the_template_before_it() {
    let (node, _handle, input, mut output) = running_with(3, None).await;
    let before = node.lookups();
    let answers = node.hold_answers();
    relay(&input, &template_on(block_hash(100))).await;
    node.asked_for(before + 1).await;
    let next = template_on(block_hash(101));
    relay(&input, &next).await;
    answers.add_permits(1);
    // The refresh still goes out as it was checked.
    assert_eq!(next_job(&mut output).await.transactions.len(), 3);
    assert!(Arc::ptr_eq(&next_job(&mut output).await, &next));
    answers.add_permits(3);
    assert_eq!(next_job(&mut output).await.transactions.len(), 3);
}

/// Payloads that wait for room are looked at once a block makes some, one
/// after another. A newer block does not wait for all of them.
#[tokio::test]
async fn work_on_a_new_tip_waits_for_one_second_look() {
    let node = (1..=4).fold(FakeNode::default(), |node, seed| {
        node.with_coin(coin(seed, 0), COIN_VALUE)
    });
    let payloads = [(1, 1_000), (2, 1_000), (3, 900_000), (4, 900_000)]
        .map(|(seed, left)| tx(&[coin(seed, 0)], &[left]));
    let mined = payloads[..2].iter().map(Transaction::compute_txid);
    node.add_block(block_hash(101), block_hash(100), 101, mined.collect());
    node.add_block(block_hash(102), block_hash(101), 102, Vec::new());
    let node = Arc::new(node);
    let two = OutOfBandSettings {
        max_held_bytes: 2 * one_payload_store().max_held_bytes,
        ..settings()
    };
    let (handle, input, mut output) = running(&node, two);
    relay(&input, &template_on(block_hash(100))).await;
    next_job(&mut output).await;
    for payload in &payloads {
        let raw = vec![serialize(payload)];
        handle.submit(raw, Route::Local).await.unwrap();
    }
    assert_eq!(handle.status().await.unwrap().waiting, 2);

    let before = node.lookups();
    let answers = node.hold_answers();
    relay(&input, &template_on(block_hash(101))).await;
    node.asked_for(before + 1).await;
    let next = template_on(block_hash(102));
    relay(&input, &next).await;
    answers.add_permits(1);
    while !Arc::ptr_eq(&next_job(&mut output).await, &next) {}
    // The pass goes on with the newer block.
    answers.add_permits(10);
    while next_job(&mut output).await.transactions.len() < 2 {}
    assert_eq!(handle.status().await.unwrap().waiting, 0);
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

/// Better paying payloads may have taken its room meanwhile.
#[tokio::test]
async fn a_reorg_lets_what_an_undone_block_mined_wait_while_the_store_is_full() {
    let node = Arc::new(
        FakeNode::default()
            .with_coin(coin(1, 0), COIN_VALUE)
            .with_coin(coin(2, 0), COIN_VALUE),
    );
    let cheap = tx(&[coin(1, 0)], &[1_000_000]);
    let dear = tx(&[coin(2, 0)], &[1_000]);
    let (mut service, mut received) = service_with(Arc::clone(&node), one_payload_store());
    node.add_block(block_hash(100), block_hash(99), 100, Vec::new());
    on_block(&mut service, 100).await;
    submit(&mut service, &cheap).await.unwrap();
    node.add_block(
        block_hash(101),
        block_hash(100),
        101,
        vec![cheap.compute_txid()],
    );
    on_block(&mut service, 101).await;
    submit(&mut service, &dear).await.unwrap();
    assert_eq!(service.status().held, 1);

    // Block 201 replaces 101 at the same height, without the cheap one.
    node.add_block(block_hash(201), block_hash(100), 101, Vec::new());
    node.inactive.lock().unwrap().insert(block_hash(101));
    on_block(&mut service, 201).await;
    assert_eq!(service.status().held, 1);
    assert_eq!(service.status().waiting, 1);
    assert!(service.waiting_payloads.contains(&cheap.compute_txid()));

    // A block mines the other one: the cheap one takes its room.
    node.add_block(
        block_hash(202),
        block_hash(201),
        102,
        vec![dear.compute_txid()],
    );
    sent(&mut received);
    on_block(&mut service, 202).await;
    assert_eq!(service.status().waiting, 0);
    assert!(filled_with(&sent(&mut received), cheap.compute_txid()));
}

/// A reorg may put the transaction of a payload's coin back into the mempool.
/// Beside another payload that one might make way, and the block would hold
/// the payload without it.
#[tokio::test]
async fn a_payload_waits_until_a_block_holds_the_transaction_of_its_coin_again() {
    let (node, mut service, mut received, payload) = holding_on_block_100().await;
    for (block, confirmations, is_in) in [(101, 0, false), (102, 1, true)] {
        node.add_block(block_hash(block), block_hash(block - 1), block, Vec::new());
        node.confirm(&coin(1, 0), confirmations);
        service
            .on_template_command(NotifyCmd::SendToAll {
                template: template_on(block_hash(block)),
            })
            .await;
        assert_eq!(service.status().held, 1);
        let commands = sent(&mut received);
        assert_eq!(filled_with(&commands, payload.compute_txid()), is_in);
    }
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
    assert!(service.waiting_payloads.contains(&payload.compute_txid()));
    // It does not wait for room.
    assert_eq!(service.status(), OutOfBandStatus::default());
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
    assert!(service.waiting_payloads.contains(&payload.compute_txid()));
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
    assert!(service.waiting_payloads.is_empty());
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
    assert_eq!(service.waiting_payloads.len(), 1);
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
    service.waiting_payloads.len() == 1
}

/// A spend found on block 100 is final once BCHN would finalize every block
/// since: 6,000 ticks on top, known for two hours.
#[tokio::test(start_paused = true)]
async fn a_payload_whose_coin_was_spent_is_forgotten_once_the_spend_is_final() {
    assert!(remembered_after(9, FINALIZATION_DELAY).await);
    assert!(!remembered_after(10, FINALIZATION_DELAY).await);
    assert!(remembered_after(10, FINALIZATION_DELAY - Duration::from_secs(1)).await);
}

/// The template for height `height` on block `parent`.
fn template_at(parent: BlockHash, height: u32) -> Arc<BlockTemplate> {
    let mut next = template(&[]);
    next.previousblockhash = parent.to_string();
    next.height = height;
    Arc::new(next)
}

/// The template on block `n`, at height `n`, with `public` in it.
fn template_with(n: u32, public: &[Transaction]) -> Arc<BlockTemplate> {
    let public: Vec<(Transaction, u64)> = public
        .iter()
        .map(|transaction| (transaction.clone(), 500))
        .collect();
    let mut next = template(&public);
    next.previousblockhash = block_hash(n).to_string();
    next.height = n + 1;
    Arc::new(next)
}

/// The note naming `payload`, expiring at `expiry`.
fn note_for(payload: &Transaction, expiry: u32) -> Note {
    Note {
        id: payload.compute_txid(),
        size: serialize(payload).len() as u32,
        expiry,
    }
}

/// Block `n` at height `n` on block `n - 1`, confirming `commits`.
fn block_with_commits(node: &FakeNode, n: u32, commits: Vec<Transaction>) {
    node.add_block(block_hash(n), block_hash(n - 1), n, Vec::new());
    node.transactions
        .lock()
        .unwrap()
        .insert(block_hash(n), commits);
}

/// Move the service to the template on block `n`, for height `n + 1`.
async fn on_block(service: &mut OutOfBand, n: u32) {
    assert!(
        service
            .on_template_command(NotifyCmd::SendToAll {
                template: template_at(block_hash(n), n + 1),
            })
            .await
    );
}

async fn submit_by(
    service: &mut OutOfBand,
    transaction: &Transaction,
    route: Route,
) -> Result<Accepted, Refused> {
    submit_raw_by(service, vec![serialize(transaction)], route).await
}

/// A service on block 200, whose commit names `payload`, a spend of
/// `coin(1, 0)`, expiring at `expiry`.
async fn committed_on_block_200(
    expiry: u32,
) -> (
    Arc<FakeNode>,
    OutOfBand,
    mpsc::Receiver<NotifyCmd>,
    Transaction,
) {
    let node = Arc::new(FakeNode::default().with_coin(coin(1, 0), COIN_VALUE));
    let payload = tx(&[coin(1, 0)], &[1_000]);
    let commit = commit_tx(coin(9, 0), note_for(&payload, expiry), 10_000);
    block_with_commits(&node, 200, vec![commit]);
    let (mut service, received) = service(Arc::clone(&node));
    on_block(&mut service, 200).await;
    (node, service, received, payload)
}

#[tokio::test]
async fn bytes_named_by_an_open_commit_are_taken_at_the_envelope_bar() {
    let (_node, mut service, _received, payload) = committed_on_block_200(210).await;
    let accepted = submit_by(&mut service, &payload, Route::Envelope)
        .await
        .unwrap();
    assert_eq!(accepted.id, payload.compute_txid());
    assert_eq!(accepted.placed, Placed::Held);
    let template = service.latest.clone().unwrap();
    let local = service.bar(
        &Payload::from_transactions(vec![payload]).unwrap(),
        Duration::from_millis(3),
        &template,
        Route::Local,
    );
    // Twice the bar by default, give or take the rounding up.
    assert!(accepted.bar >= 2 * local - 1, "{} {local}", accepted.bar);
    assert_eq!(service.envelopes.len(), 1);
}

#[tokio::test]
async fn envelope_bytes_no_commit_names_are_refused_without_a_check() {
    let node = Arc::new(FakeNode::default().with_coin(coin(1, 0), COIN_VALUE));
    block_with_commits(&node, 200, Vec::new());
    let (mut service, _received) = service(Arc::clone(&node));
    on_block(&mut service, 200).await;
    let refused = submit_by(&mut service, &tx(&[coin(1, 0)], &[1_000]), Route::Envelope)
        .await
        .unwrap_err();
    assert!(matches!(refused, Refused::Envelope(_)), "{refused:?}");
    assert_eq!(node.proposals(), 0);
    assert_eq!(service.status().held, 0);
}

#[tokio::test]
async fn envelope_bytes_must_be_the_size_the_commit_claims() {
    let node = Arc::new(FakeNode::default().with_coin(coin(1, 0), COIN_VALUE));
    let payload = tx(&[coin(1, 0)], &[1_000]);
    let size = serialize(&payload).len() as u32;
    let claims = |size: u32| {
        commit_tx(
            coin(9, 0),
            Note {
                size,
                ..note_for(&payload, 210)
            },
            10_000,
        )
    };
    block_with_commits(&node, 200, vec![claims(size + 1)]);
    block_with_commits(&node, 201, vec![claims(size - 1)]);
    block_with_commits(&node, 202, vec![claims(size)]);
    let (mut service, _received) = service(Arc::clone(&node));
    for n in [200, 201] {
        on_block(&mut service, n).await;
        let refused = submit_by(&mut service, &payload, Route::Envelope)
            .await
            .unwrap_err();
        assert!(matches!(refused, Refused::Envelope(_)), "{refused:?}");
    }
    on_block(&mut service, 202).await;
    assert!(
        submit_by(&mut service, &payload, Route::Envelope)
            .await
            .is_ok()
    );
}

/// Whoever burns more for the same id under a false size voids nothing, and
/// such a commit later does not put the expiry off.
#[tokio::test]
async fn a_commit_with_a_false_size_changes_nothing() {
    let node = Arc::new(FakeNode::default().with_coin(coin(1, 0), COIN_VALUE));
    let payload = tx(&[coin(1, 0)], &[1_000]);
    let size = serialize(&payload).len() as u32;
    let claims = |seed: u8, size: u32, expiry: u32, burned: u64| {
        let note = Note {
            size,
            ..note_for(&payload, expiry)
        };
        commit_tx(coin(seed, 0), note, burned)
    };
    block_with_commits(
        &node,
        200,
        vec![
            claims(9, size - 1, 210, 30_000),
            claims(10, size, 202, 10_000),
            claims(11, size + 1, 210, 20_000),
        ],
    );
    block_with_commits(&node, 201, vec![claims(12, size + 1, 210, 10_000)]);
    block_with_commits(&node, 202, Vec::new());
    let (mut service, _received) = service(Arc::clone(&node));
    on_block(&mut service, 200).await;
    assert_eq!(service.commits.len(), 3);
    submit_by(&mut service, &payload, Route::Envelope)
        .await
        .unwrap();
    on_block(&mut service, 201).await;
    assert_eq!(service.status().held, 1);
    on_block(&mut service, 202).await;
    assert_eq!(service.status().held, 0);
}

#[tokio::test]
async fn envelope_bytes_after_the_next_block_are_late() {
    let (node, mut service, _received, payload) = committed_on_block_200(210).await;
    block_with_commits(&node, 201, Vec::new());
    on_block(&mut service, 201).await;
    let refused = submit_by(&mut service, &payload, Route::Envelope)
        .await
        .unwrap_err();
    assert!(matches!(refused, Refused::Envelope(_)), "{refused:?}");
    assert_eq!(node.proposals(), 0);
}

#[tokio::test]
async fn bytes_on_time_stay_held_after_the_next_block() {
    let (node, mut service, _received, payload) = committed_on_block_200(210).await;
    submit_by(&mut service, &payload, Route::Envelope)
        .await
        .unwrap();
    block_with_commits(&node, 201, Vec::new());
    on_block(&mut service, 201).await;
    assert_eq!(service.status().held, 1);
}

#[tokio::test]
async fn a_payload_is_mined_up_to_its_expiry_and_forgotten_after() {
    // Expiry 202: the template for height 202 still holds it, the one for
    // 203 does not.
    let (node, mut service, mut received, payload) = committed_on_block_200(202).await;
    submit_by(&mut service, &payload, Route::Envelope)
        .await
        .unwrap();
    block_with_commits(&node, 201, Vec::new());
    sent(&mut received);
    on_block(&mut service, 201).await;
    assert_eq!(service.status().held, 1);
    assert!(filled_with(&sent(&mut received), payload.compute_txid()));

    block_with_commits(&node, 202, Vec::new());
    on_block(&mut service, 202).await;
    assert_eq!(service.status().held, 0);
    assert!(!filled_with(&sent(&mut received), payload.compute_txid()));
    assert!(service.envelopes.is_empty());
}

#[tokio::test]
async fn a_later_commit_puts_the_expiry_off_and_never_brings_it_forward() {
    let (node, mut service, _received, payload) = committed_on_block_200(202).await;
    submit_by(&mut service, &payload, Route::Envelope)
        .await
        .unwrap();
    // Block 201 commits to it again, expiring at 204; block 202 once more,
    // expiring at 203.
    let again =
        |seed: u8, expiry: u32| commit_tx(coin(seed, 0), note_for(&payload, expiry), 10_000);
    block_with_commits(&node, 201, vec![again(10, 204)]);
    block_with_commits(&node, 202, vec![again(11, 203)]);
    block_with_commits(&node, 203, Vec::new());
    block_with_commits(&node, 204, Vec::new());
    for n in [201, 202, 203] {
        on_block(&mut service, n).await;
        assert_eq!(service.status().held, 1, "on block {n}");
    }
    on_block(&mut service, 204).await;
    assert_eq!(service.status().held, 0);
}

#[tokio::test]
async fn a_payload_handed_in_first_keeps_its_route_and_has_no_expiry() {
    let (node, mut service, _received, payload) = committed_on_block_200(202).await;
    let accepted = submit_by(&mut service, &payload, Route::Local)
        .await
        .unwrap();
    submit_by(&mut service, &payload, Route::Envelope)
        .await
        .unwrap();
    assert!(service.envelopes.is_empty());
    for n in [201, 202, 203] {
        block_with_commits(&node, n, Vec::new());
        on_block(&mut service, n).await;
    }
    assert_eq!(service.status().held, 1);
    assert_eq!(service.held.get(&accepted.id).unwrap().route, Route::Local);
}

/// Whoever paid for a commit in it is not told that there is none, and the
/// next template on it has the node asked again.
#[tokio::test]
async fn the_commits_of_a_block_the_node_gives_later_open_then() {
    let node = Arc::new(FakeNode::default().with_coin(coin(1, 0), COIN_VALUE));
    let payload = tx(&[coin(1, 0)], &[1_000]);
    block_with_commits(
        &node,
        200,
        vec![commit_tx(coin(9, 0), note_for(&payload, 210), 10_000)],
    );
    node.unreadable.lock().unwrap().insert(block_hash(200));
    let (mut service, _received) = service(Arc::clone(&node));
    let heard = news::listen(&mut service);
    let commits_told = || heard.tip.borrow().as_ref().unwrap().commits.len();
    on_block(&mut service, 200).await;
    assert_eq!(commits_told(), 0);
    let unread = "this node could not read the newest block yet";
    assert_eq!(
        submit_by(&mut service, &payload, Route::Envelope).await,
        Err(Refused::no_verdict(unread))
    );
    assert_eq!(service.status(), OutOfBandStatus::default());

    node.unreadable.lock().unwrap().clear();
    on_block(&mut service, 200).await;
    assert_eq!(commits_told(), 1);
    submit_by(&mut service, &payload, Route::Envelope)
        .await
        .unwrap();
}

#[tokio::test]
async fn an_envelope_payload_without_a_verdict_keeps_its_expiry() {
    let (node, mut service, _received, payload) = committed_on_block_200(202).await;
    *node.no_verdict.lock().unwrap() = true;
    let refused = submit_by(&mut service, &payload, Route::Envelope)
        .await
        .unwrap_err();
    assert!(matches!(refused, Refused::NoVerdict { .. }), "{refused:?}");
    assert_eq!(service.status().unchecked, 1);
    assert_eq!(service.envelopes.len(), 1);
    for n in [201, 202] {
        block_with_commits(&node, n, Vec::new());
        on_block(&mut service, n).await;
    }
    assert_eq!(service.status().unchecked, 0);
    assert!(service.envelopes.is_empty());
}

fn payload_note(payload: &Payload, expiry: u32) -> Note {
    Note {
        id: payload.id(),
        size: payload.size() as u32,
        expiry,
    }
}

async fn submit_raw_by(
    service: &mut OutOfBand,
    raw: Vec<Vec<u8>>,
    route: Route,
) -> Result<Accepted, Refused> {
    submit_payload(service, Payload::from_raw(&raw).unwrap(), route, None).await
}

async fn submit_payload(
    service: &mut OutOfBand,
    payload: Payload,
    route: Route,
    claim: Option<Claim>,
) -> Result<Accepted, Refused> {
    submit_as(service, payload, route, claim, false).await
}

async fn submit_as(
    service: &mut OutOfBand,
    payload: Payload,
    route: Route,
    claim: Option<Claim>,
    is_for_pool: bool,
) -> Result<Accepted, Refused> {
    let (reply, answer) = oneshot::channel();
    assert!(
        service
            .on_command(OutOfBandCmd::Submit {
                payload,
                route,
                claim,
                is_for_pool,
                reply: Some(reply),
            })
            .await
    );
    answer.await.unwrap()
}

/// Two spends of `coin` with fees such that the same-block draw on `block`
/// picks the lower-fee spend (`winner`) over the higher-fee one (`loser`).
fn draw_pair(block: BlockHash, spent: OutPoint) -> (Transaction, Transaction) {
    let loser = tx(&[spent], &[1_000]);
    let loser_key = envelope::draw_key(block, loser.compute_txid());
    for output_value in 1_000_000..1_010_000 {
        let winner = tx(&[spent], &[output_value]);
        if envelope::draw_key(block, winner.compute_txid()) < loser_key {
            return (winner, loser);
        }
    }
    panic!("no winner found in range");
}

#[tokio::test]
async fn an_earlier_commit_block_holds_over_a_later_one_even_for_a_higher_fee() {
    let node = Arc::new(FakeNode::default().with_coin(coin(1, 0), COIN_VALUE));
    let first = tx(&[coin(1, 0)], &[1_000_000]);
    let rival = tx(&[coin(1, 0)], &[1_000]);
    block_with_commits(
        &node,
        200,
        vec![commit_tx(coin(9, 0), note_for(&first, 210), 10_000)],
    );
    block_with_commits(
        &node,
        201,
        vec![commit_tx(coin(10, 0), note_for(&rival, 210), 10_000)],
    );
    let (mut service, _received) = service(Arc::clone(&node));
    on_block(&mut service, 200).await;
    assert_eq!(
        submit_by(&mut service, &first, Route::Envelope)
            .await
            .unwrap()
            .placed,
        Placed::Held
    );
    on_block(&mut service, 201).await;
    let proposals = node.proposals();
    let refused = submit_by(&mut service, &rival, Route::Envelope)
        .await
        .unwrap_err();
    assert!(
        matches!(refused, Refused::Held(ref reason) if reason.contains("earlier block")),
        "{refused:?}"
    );
    assert_eq!(node.proposals(), proposals);
    assert_eq!(
        service.held.spending(&coin(1, 0)).unwrap().payload.id(),
        first.compute_txid()
    );
}

#[tokio::test]
async fn a_same_block_draw_winner_arriving_first_refuses_the_loser_without_a_proposal() {
    let node = Arc::new(FakeNode::default().with_coin(coin(1, 0), COIN_VALUE));
    let (winner, loser) = draw_pair(block_hash(200), coin(1, 0));
    block_with_commits(
        &node,
        200,
        vec![
            commit_tx(coin(9, 0), note_for(&winner, 210), 10_000),
            commit_tx(coin(10, 0), note_for(&loser, 210), 10_000),
        ],
    );
    let (mut service, _received) = service(Arc::clone(&node));
    on_block(&mut service, 200).await;
    submit_by(&mut service, &winner, Route::Envelope)
        .await
        .unwrap();
    let proposals = node.proposals();
    let refused = submit_by(&mut service, &loser, Route::Envelope)
        .await
        .unwrap_err();
    assert!(
        matches!(refused, Refused::Held(ref reason) if reason.contains("same-block draw")),
        "{refused:?}"
    );
    assert_eq!(node.proposals(), proposals);
    assert_eq!(
        service.held.spending(&coin(1, 0)).unwrap().payload.id(),
        winner.compute_txid()
    );
}

#[tokio::test]
async fn a_same_block_draw_winner_arriving_second_drops_the_loser_with_clean_jobs() {
    let node = Arc::new(FakeNode::default().with_coin(coin(1, 0), COIN_VALUE));
    let (winner, loser) = draw_pair(block_hash(200), coin(1, 0));
    block_with_commits(
        &node,
        200,
        vec![
            commit_tx(coin(9, 0), note_for(&winner, 210), 10_000),
            commit_tx(coin(10, 0), note_for(&loser, 210), 10_000),
        ],
    );
    let (mut service, mut received) = service(Arc::clone(&node));
    on_block(&mut service, 200).await;
    submit_by(&mut service, &loser, Route::Envelope)
        .await
        .unwrap();
    assert_eq!(service.status().in_work, 1);
    sent(&mut received);

    let accepted = submit_by(&mut service, &winner, Route::Envelope)
        .await
        .unwrap();
    assert_eq!(accepted.id, winner.compute_txid());
    assert_eq!(accepted.placed, Placed::Held);
    let commands = sent(&mut received);
    assert!(commands.iter().any(
        |command| matches!(command, NotifyCmd::Drop { dropped, .. } if dropped == &vec![loser.compute_txid()])
    ));
    assert!(filled_with(&commands, winner.compute_txid()));
    assert_eq!(service.status().held, 1);
    assert_eq!(service.status().waiting, 0);
    assert!(!service.envelopes.contains_key(&loser.compute_txid()));
    assert!(service.envelopes.contains_key(&winner.compute_txid()));

    // Resubmitting the loser fails immediately with no proposal.
    let proposals = node.proposals();
    let refused = submit_by(&mut service, &loser, Route::Envelope)
        .await
        .unwrap_err();
    assert!(matches!(refused, Refused::Held(_)), "{refused:?}");
    assert_eq!(node.proposals(), proposals);
}

#[tokio::test]
async fn a_same_block_draw_winner_that_fails_checks_or_the_bar_leaves_the_loser_held() {
    let node = Arc::new(FakeNode::default().with_coin(coin(1, 0), COIN_VALUE));
    let (winner, loser) = draw_pair(block_hash(200), coin(1, 0));
    block_with_commits(
        &node,
        200,
        vec![
            commit_tx(coin(9, 0), note_for(&winner, 210), 10_000),
            commit_tx(coin(10, 0), note_for(&loser, 210), 10_000),
        ],
    );
    let (mut service, _received) = service(Arc::clone(&node));
    on_block(&mut service, 200).await;
    submit_by(&mut service, &loser, Route::Envelope)
        .await
        .unwrap();

    // Invalid script leaves the loser held.
    node.invalid.lock().unwrap().insert(winner.compute_txid());
    assert!(matches!(
        submit_by(&mut service, &winner, Route::Envelope).await,
        Err(Refused::Invalid(_))
    ));
    assert_eq!(
        service.held.spending(&coin(1, 0)).unwrap().payload.id(),
        loser.compute_txid()
    );

    // Fee under the bar leaves the loser held.
    node.invalid.lock().unwrap().remove(&winner.compute_txid());
    service.settings.bar.ordinary_fee_per_kb = 100_000_000;
    assert!(matches!(
        submit_by(&mut service, &winner, Route::Envelope).await,
        Err(Refused::UnderBar { .. })
    ));
    assert_eq!(
        service.held.spending(&coin(1, 0)).unwrap().payload.id(),
        loser.compute_txid()
    );

    // Late bytes after the next block leave the loser held.
    service.settings.bar.ordinary_fee_per_kb = 1_000;
    block_with_commits(&node, 201, Vec::new());
    on_block(&mut service, 201).await;
    assert!(matches!(
        submit_by(&mut service, &winner, Route::Envelope).await,
        Err(Refused::Envelope(_))
    ));
    assert_eq!(
        service.held.spending(&coin(1, 0)).unwrap().payload.id(),
        loser.compute_txid()
    );
}

#[tokio::test]
async fn a_rival_that_beats_one_held_payload_but_loses_to_another_drops_neither() {
    let node = Arc::new(
        FakeNode::default()
            .with_coin(coin(1, 0), COIN_VALUE)
            .with_coin(coin(2, 0), COIN_VALUE),
    );
    let block = block_hash(200);
    // Find a two-input rival whose draw key lies between two single-input held spends.
    let rival = tx(&[coin(1, 0), coin(2, 0)], &[1_000]);
    let rival_key = envelope::draw_key(block, rival.compute_txid());
    let mut beaten = None;
    let mut stronger = None;
    for value in 2_000..10_000 {
        let candidate = tx(&[coin(1, 0)], &[value]);
        if envelope::draw_key(block, candidate.compute_txid()) > rival_key {
            beaten = Some(candidate);
            break;
        }
    }
    for value in 2_000..10_000 {
        let candidate = tx(&[coin(2, 0)], &[value]);
        if envelope::draw_key(block, candidate.compute_txid()) < rival_key {
            stronger = Some(candidate);
            break;
        }
    }
    let beaten = beaten.unwrap();
    let stronger = stronger.unwrap();
    block_with_commits(
        &node,
        200,
        vec![
            commit_tx(coin(9, 0), note_for(&beaten, 210), 10_000),
            commit_tx(coin(10, 0), note_for(&stronger, 210), 10_000),
            commit_tx(coin(11, 0), note_for(&rival, 210), 10_000),
        ],
    );
    let (mut service, _received) = service(Arc::clone(&node));
    on_block(&mut service, 200).await;
    submit_by(&mut service, &beaten, Route::Envelope)
        .await
        .unwrap();
    submit_by(&mut service, &stronger, Route::Envelope)
        .await
        .unwrap();
    let proposals = node.proposals();
    let refused = submit_by(&mut service, &rival, Route::Envelope)
        .await
        .unwrap_err();
    assert!(matches!(refused, Refused::Held(_)), "{refused:?}");
    assert_eq!(node.proposals(), proposals);
    assert!(service.held.get(&beaten.compute_txid()).is_some());
    assert!(service.held.get(&stronger.compute_txid()).is_some());
}

#[tokio::test]
async fn an_envelope_never_displaces_a_local_or_note_payload_and_vice_versa() {
    let node = Arc::new(
        FakeNode::default()
            .with_coin(coin(1, 0), COIN_VALUE)
            .with_coin(coin(2, 0), COIN_VALUE),
    );
    let local = tx(&[coin(1, 0)], &[2_000]);
    let envelope_over_local = tx(&[coin(1, 0)], &[1_000]);
    let envelope_first = tx(&[coin(2, 0)], &[2_000]);
    let note_over_envelope = tx(&[coin(2, 0)], &[1_000]);
    block_with_commits(
        &node,
        200,
        vec![
            commit_tx(coin(9, 0), note_for(&envelope_over_local, 210), 10_000),
            commit_tx(coin(10, 0), note_for(&envelope_first, 210), 10_000),
        ],
    );
    let (mut service, _received) = service(Arc::clone(&node));
    on_block(&mut service, 200).await;

    submit_by(&mut service, &local, Route::Local).await.unwrap();
    assert!(matches!(
        submit_by(&mut service, &envelope_over_local, Route::Envelope).await,
        Err(Refused::Held(_))
    ));
    assert_eq!(
        service.held.spending(&coin(1, 0)).unwrap().payload.id(),
        local.compute_txid()
    );

    submit_by(&mut service, &envelope_first, Route::Envelope)
        .await
        .unwrap();
    assert!(matches!(
        submit_by(&mut service, &note_over_envelope, Route::Note).await,
        Err(Refused::Held(_))
    ));
    assert_eq!(
        service.held.spending(&coin(2, 0)).unwrap().payload.id(),
        envelope_first.compute_txid()
    );
}

#[tokio::test]
async fn a_later_commit_extending_expiry_keeps_the_original_commit_block_priority() {
    let node = Arc::new(FakeNode::default().with_coin(coin(1, 0), COIN_VALUE));
    let first = tx(&[coin(1, 0)], &[1_000_000]);
    let rival = tx(&[coin(1, 0)], &[1_000]);
    block_with_commits(
        &node,
        200,
        vec![commit_tx(coin(9, 0), note_for(&first, 205), 10_000)],
    );
    block_with_commits(
        &node,
        201,
        vec![
            commit_tx(coin(10, 0), note_for(&first, 210), 10_000),
            commit_tx(coin(11, 0), note_for(&rival, 210), 10_000),
        ],
    );
    let (mut service, _received) = service(Arc::clone(&node));
    on_block(&mut service, 200).await;
    submit_by(&mut service, &first, Route::Envelope)
        .await
        .unwrap();
    on_block(&mut service, 201).await;
    assert_eq!(
        service.envelopes.get(&first.compute_txid()).unwrap().height,
        200
    );
    assert_eq!(
        service
            .envelopes
            .get(&first.compute_txid())
            .unwrap()
            .note
            .expiry,
        210
    );
    let refused = submit_by(&mut service, &rival, Route::Envelope)
        .await
        .unwrap_err();
    assert!(
        matches!(refused, Refused::Held(ref reason) if reason.contains("earlier block")),
        "{refused:?}"
    );
}

#[tokio::test]
async fn a_same_block_draw_winner_without_a_verdict_displaces_the_loser_on_second_look() {
    let node = Arc::new(FakeNode::default().with_coin(coin(1, 0), COIN_VALUE));
    let (winner, loser) = draw_pair(block_hash(200), coin(1, 0));
    block_with_commits(
        &node,
        200,
        vec![
            commit_tx(coin(9, 0), note_for(&winner, 210), 10_000),
            commit_tx(coin(10, 0), note_for(&loser, 210), 10_000),
        ],
    );
    block_with_commits(&node, 201, Vec::new());
    let (mut service, mut received) = service(Arc::clone(&node));
    on_block(&mut service, 200).await;
    submit_by(&mut service, &loser, Route::Envelope)
        .await
        .unwrap();

    *node.no_verdict.lock().unwrap() = true;
    assert!(matches!(
        submit_by(&mut service, &winner, Route::Envelope).await,
        Err(Refused::NoVerdict { .. })
    ));
    assert_eq!(service.status().unchecked, 1);
    assert_eq!(service.status().held, 1);
    assert!(service.envelopes.contains_key(&winner.compute_txid()));
    sent(&mut received);

    *node.no_verdict.lock().unwrap() = false;
    // Same tip: loser is still in live work, so second_looks drops it with clean jobs.
    on_block(&mut service, 200).await;
    let commands = sent(&mut received);
    assert!(commands.iter().any(
        |command| matches!(command, NotifyCmd::Drop { dropped, .. } if dropped == &vec![loser.compute_txid()])
    ));
    assert!(filled_with(&commands, winner.compute_txid()));
    assert_eq!(service.status().unchecked, 0);
    assert_eq!(service.status().held, 1);
    assert!(!service.envelopes.contains_key(&loser.compute_txid()));
}

#[tokio::test]
async fn a_waiting_draw_winner_blocks_a_higher_fee_loser_and_vice_versa() {
    let node = Arc::new(
        FakeNode::default()
            .with_coin(coin(1, 0), COIN_VALUE)
            .with_coin(coin(2, 0), COIN_VALUE),
    );
    let blocker = tx(&[coin(2, 0)], &[500]);
    let (winner, loser) = draw_pair(block_hash(200), coin(1, 0));
    block_with_commits(
        &node,
        200,
        vec![
            commit_tx(coin(9, 0), note_for(&winner, 210), 10_000),
            commit_tx(coin(10, 0), note_for(&loser, 210), 10_000),
        ],
    );
    let (mut service, _received) = service_with(Arc::clone(&node), one_payload_store());
    on_block(&mut service, 200).await;
    submit_by(&mut service, &blocker, Route::Local)
        .await
        .unwrap();
    // Winner has lower fee than blocker, so it goes to waiting.
    assert_eq!(
        submit_by(&mut service, &winner, Route::Envelope)
            .await
            .unwrap()
            .placed,
        Placed::Waiting
    );
    // Loser pays more than winner, but the waiting winner blocks it.
    let proposals = node.proposals();
    let refused = submit_by(&mut service, &loser, Route::Envelope)
        .await
        .unwrap_err();
    assert!(
        matches!(refused, Refused::Held(ref reason) if reason.contains("same-block draw")),
        "{refused:?}"
    );
    assert_eq!(node.proposals(), proposals);

    // Opposite order: a held loser is dropped with clean jobs even when the
    // larger draw winner has lower fee per byte than the remaining payload
    // and lands in waiting.
    let loser_key = envelope::draw_key(block_hash(200), loser.compute_txid());
    let mut big_winner = tx_with(&[coin(1, 0)], &p2pkh_unlock(0x41), &[1_000_000], 250);
    for value in 1_000_000..1_010_000 {
        let candidate = tx_with(&[coin(1, 0)], &p2pkh_unlock(0x41), &[value], 250);
        if envelope::draw_key(block_hash(200), candidate.compute_txid()) < loser_key {
            big_winner = candidate;
            break;
        }
    }
    let big_size = Payload::from_transactions(vec![big_winner.clone()])
        .unwrap()
        .size();
    let node_two = Arc::new(
        FakeNode::default()
            .with_coin(coin(1, 0), COIN_VALUE)
            .with_coin(coin(2, 0), COIN_VALUE),
    );
    block_with_commits(
        &node_two,
        200,
        vec![
            commit_tx(coin(9, 0), note_for(&big_winner, 210), 10_000),
            commit_tx(coin(10, 0), note_for(&loser, 210), 10_000),
        ],
    );
    let (mut service, mut received) = service_with(
        Arc::clone(&node_two),
        OutOfBandSettings {
            max_held_bytes: big_size,
            ..settings()
        },
    );
    on_block(&mut service, 200).await;
    submit_by(&mut service, &blocker, Route::Local)
        .await
        .unwrap();
    submit_by(&mut service, &loser, Route::Envelope)
        .await
        .unwrap();
    sent(&mut received);
    let accepted = submit_by(&mut service, &big_winner, Route::Envelope)
        .await
        .unwrap();
    assert_eq!(accepted.placed, Placed::Waiting);
    assert!(service.held.get(&loser.compute_txid()).is_none());
    let commands = sent(&mut received);
    assert!(commands.iter().any(
        |command| matches!(command, NotifyCmd::Drop { dropped, .. } if dropped == &vec![loser.compute_txid()])
    ));
}

#[tokio::test]
async fn same_block_draw_works_for_a_package_using_its_package_hash() {
    let node = Arc::new(FakeNode::default().with_coin(coin(1, 0), COIN_VALUE));
    let block = block_hash(200);
    let parent = tx(&[coin(1, 0)], &[4_000_000]);
    let child = tx(&[OutPoint::new(parent.compute_txid(), 0)], &[3_000_000]);
    let package = Payload::from_transactions(vec![parent.clone(), child.clone()]).unwrap();
    let package_key = envelope::draw_key(block, package.id());
    let mut single_loser = tx(&[coin(1, 0)], &[1_000]);
    for value in 1_000..10_000 {
        let candidate = tx(&[coin(1, 0)], &[value]);
        if envelope::draw_key(block, candidate.compute_txid()) > package_key {
            single_loser = candidate;
            break;
        }
    }
    assert_ne!(package.id(), parent.compute_txid());
    block_with_commits(
        &node,
        200,
        vec![
            commit_tx(coin(9, 0), payload_note(&package, 210), 10_000),
            commit_tx(coin(10, 0), note_for(&single_loser, 210), 10_000),
        ],
    );
    let (mut service, mut received) = service(Arc::clone(&node));
    on_block(&mut service, 200).await;
    submit_by(&mut service, &single_loser, Route::Envelope)
        .await
        .unwrap();
    sent(&mut received);
    let accepted = submit_raw_by(
        &mut service,
        vec![serialize(&parent), serialize(&child)],
        Route::Envelope,
    )
    .await
    .unwrap();
    assert_eq!(accepted.id, package.id());
    assert_eq!(accepted.placed, Placed::Held);
    assert!(service.held.get(&single_loser.compute_txid()).is_none());
    let commands = sent(&mut received);
    assert!(commands.iter().any(
        |command| matches!(command, NotifyCmd::Drop { dropped, .. } if dropped == &vec![single_loser.compute_txid()])
    ));
}

#[tokio::test]
async fn an_envelope_conflicting_with_a_payment_in_the_template_sends_a_proof() {
    let node = node_with_p2pkh_coin(coin(1, 0));
    let payload = p2pkh_spend(coin(1, 0), 1_000);
    let public = p2pkh_spend(coin(1, 0), 2_000);
    node.spend(&coin(1, 0));
    block_with_commits(
        &node,
        200,
        vec![commit_tx(coin(9, 0), note_for(&payload, 210), 10_000)],
    );
    let (mut service, _received, mut proofs) = proving_service(Arc::clone(&node));
    let mut next = template(&[(public.clone(), 500)]);
    next.previousblockhash = block_hash(200).to_string();
    next.height = 201;
    service
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::new(next),
        })
        .await;
    assert!(matches!(
        submit_by(&mut service, &payload, Route::Envelope).await,
        Err(Refused::LostRace(_))
    ));
    let sent = proofs_sent(&mut proofs);
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0],
        DoubleSpendProof::build(coin(1, 0), &signing_key().p2pkh_script(), &payload, &public)
            .unwrap()
    );
}

#[tokio::test]
async fn an_envelope_conflicting_with_a_recent_public_spend_sends_a_proof_before_the_next_template()
{
    let node = node_with_p2pkh_coin(coin(1, 0));
    let payload = p2pkh_spend(coin(1, 0), 1_000);
    let public = p2pkh_spend(coin(1, 0), 2_000);
    block_with_commits(
        &node,
        200,
        vec![commit_tx(coin(9, 0), note_for(&payload, 210), 10_000)],
    );
    let (mut service, _received, mut proofs) = proving_service(Arc::clone(&node));
    // Template is empty: the public spend arrives only over PublicSpend.
    on_block(&mut service, 200).await;
    node.spend(&coin(1, 0));
    service
        .on_command(OutOfBandCmd::PublicSpend(public.clone()))
        .await;

    assert!(matches!(
        submit_by(&mut service, &payload, Route::Envelope).await,
        Err(Refused::LostRace(_))
    ));
    let sent = proofs_sent(&mut proofs);
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0],
        DoubleSpendProof::build(coin(1, 0), &signing_key().p2pkh_script(), &payload, &public)
            .unwrap()
    );
}

#[tokio::test]
async fn an_envelope_with_a_forged_signature_sends_no_proof() {
    let node = node_with_p2pkh_coin(coin(1, 0));
    let mut forged = p2pkh_spend(coin(1, 0), 1_000);
    let mut script_bytes = forged.input[0].script_sig.to_bytes();
    script_bytes[1] ^= 0xff;
    forged.input[0].script_sig = ScriptBuf::from_bytes(script_bytes);
    let public = p2pkh_spend(coin(1, 0), 2_000);
    node.spend(&coin(1, 0));
    block_with_commits(
        &node,
        200,
        vec![commit_tx(coin(9, 0), note_for(&forged, 210), 10_000)],
    );
    let (mut service, _received, mut proofs) = proving_service(Arc::clone(&node));
    on_block(&mut service, 200).await;
    service.on_command(OutOfBandCmd::PublicSpend(public)).await;
    assert!(matches!(
        submit_by(&mut service, &forged, Route::Envelope).await,
        Err(Refused::LostRace(_))
    ));
    assert!(proofs_sent(&mut proofs).is_empty());
}

#[tokio::test]
async fn a_payload_with_a_mined_first_input_still_proves_a_second_mempool_conflict() {
    let node = Arc::new(FakeNode::default().with_locked_coin(
        coin(2, 0),
        COIN_VALUE,
        signing_key().p2pkh_script(),
    ));
    // Input 0 is already gone from the chain (mined); input 1 is P2PKH spent
    // in the mempool.
    let mut payload = tx(&[coin(1, 0), coin(2, 0)], &[1_000]);
    payload = signed(payload, 1, COIN_VALUE);
    let public = p2pkh_spend(coin(2, 0), 2_000);
    node.spend(&coin(2, 0));
    block_with_commits(
        &node,
        200,
        vec![commit_tx(coin(9, 0), note_for(&payload, 210), 10_000)],
    );
    let (mut service, _received, mut proofs) = proving_service(Arc::clone(&node));
    on_block(&mut service, 200).await;
    service
        .on_command(OutOfBandCmd::PublicSpend(public.clone()))
        .await;
    assert!(matches!(
        submit_by(&mut service, &payload, Route::Envelope).await,
        Err(Refused::LostRace(_))
    ));
    let sent = proofs_sent(&mut proofs);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].coin(), coin(2, 0));
}

#[tokio::test]
async fn an_envelope_without_a_verdict_sends_a_proof_on_public_spend_and_on_second_look() {
    // Path 1: PublicSpend arrives while the envelope sits in unchecked.
    let node = node_with_p2pkh_coin(coin(1, 0));
    let payload = p2pkh_spend(coin(1, 0), 1_000);
    let public = p2pkh_spend(coin(1, 0), 2_000);
    block_with_commits(
        &node,
        200,
        vec![commit_tx(coin(9, 0), note_for(&payload, 210), 10_000)],
    );
    let (mut service, _received, mut proofs) = proving_service(Arc::clone(&node));
    on_block(&mut service, 200).await;
    *node.no_verdict.lock().unwrap() = true;
    assert!(matches!(
        submit_by(&mut service, &payload, Route::Envelope).await,
        Err(Refused::NoVerdict { .. })
    ));
    assert_eq!(service.status().unchecked, 1);
    node.spend(&coin(1, 0));
    service
        .on_command(OutOfBandCmd::PublicSpend(public.clone()))
        .await;
    assert_eq!(proofs_sent(&mut proofs).len(), 1);

    // Path 2: No PublicSpend arrived earlier; the conflict is found in the
    // template on second look of the unchecked envelope.
    let node_two = node_with_p2pkh_coin(coin(2, 0));
    let payload_two = p2pkh_spend(coin(2, 0), 1_000);
    let public_two = p2pkh_spend(coin(2, 0), 2_000);
    block_with_commits(
        &node_two,
        200,
        vec![commit_tx(coin(9, 0), note_for(&payload_two, 210), 10_000)],
    );
    let (mut service_two, _received_two, mut proofs_two) = proving_service(Arc::clone(&node_two));
    on_block(&mut service_two, 200).await;
    *node_two.no_verdict.lock().unwrap() = true;
    assert!(matches!(
        submit_by(&mut service_two, &payload_two, Route::Envelope).await,
        Err(Refused::NoVerdict { .. })
    ));
    *node_two.no_verdict.lock().unwrap() = false;
    node_two.spend(&coin(2, 0));
    let mut next = template(&[(public_two, 500)]);
    next.previousblockhash = block_hash(200).to_string();
    next.height = 201;
    service_two
        .on_template_command(NotifyCmd::SendToAll {
            template: Arc::new(next),
        })
        .await;
    assert_eq!(service_two.status().unchecked, 0);
    assert_eq!(proofs_sent(&mut proofs_two).len(), 1);
}

#[tokio::test]
async fn an_envelope_package_conflicting_with_the_mempool_sends_a_proof() {
    let node = node_with_p2pkh_coin(coin(1, 0));
    let parent = p2pkh_spend(coin(1, 0), 4_000_000);
    let child = tx(&[OutPoint::new(parent.compute_txid(), 0)], &[3_000_000]);
    let package = Payload::from_transactions(vec![parent.clone(), child.clone()]).unwrap();
    let public = p2pkh_spend(coin(1, 0), 2_000);
    node.spend(&coin(1, 0));
    block_with_commits(
        &node,
        200,
        vec![commit_tx(coin(9, 0), payload_note(&package, 210), 10_000)],
    );
    let (mut service, _received, mut proofs) = proving_service(Arc::clone(&node));
    on_block(&mut service, 200).await;
    service
        .on_command(OutOfBandCmd::PublicSpend(public.clone()))
        .await;
    assert!(matches!(
        submit_raw_by(
            &mut service,
            vec![serialize(&parent), serialize(&child)],
            Route::Envelope
        )
        .await,
        Err(Refused::LostRace(_))
    ));
    let sent = proofs_sent(&mut proofs);
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0],
        DoubleSpendProof::build(coin(1, 0), &signing_key().p2pkh_script(), &parent, &public)
            .unwrap()
    );
}
