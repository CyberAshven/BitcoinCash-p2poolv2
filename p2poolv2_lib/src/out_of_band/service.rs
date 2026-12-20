// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The out-of-band service: a task between the template relay and the notifier.
//!
//! Every template passes through at once, unchanged, so miners never wait
//! on a check: a template that comes while the node checks a proposal is
//! passed on plain at once and filled once the check ends. When payloads
//! are held, the service then sends the same template with them in, once a
//! proposal of the whole block has passed; it checks again only when the
//! tip or the payloads in it change.
//!
//! A payload is taken from [`OutOfBandCmd::Submit`]: it must be a payload,
//! spend no coin a held one spends, pass the checks that need no script,
//! pass a proposal of a coinbase plus itself on the latest template's
//! parent, and pay at least the bar for its size and measured check time.
//!
//! The public mempool wins. A held payload is dropped as soon as a coin it
//! spends is spent elsewhere: from the node's transaction feed
//! ([`OutOfBandCmd::PublicSpend`]), from a template that holds the public
//! spend, or from a coin lookup on every template. A block found on a job
//! handed out earlier would still carry the payload, so when a payload that
//! may be in live work is dropped, the template goes out as
//! [`NotifyCmd::Drop`]: clean jobs, and the jobs holding it forgotten.
//! When the coin is P2PKH, the service also sends the node the
//! double-spend proof of the payload and the public spend, so that the
//! payment's receiver is warned; the node never makes one for a
//! transaction it refuses. A payload refused because the payment came
//! first gets the same proof.
//!
//! A payload may also come in an envelope ([`Route::Envelope`]): a commit
//! in the newest block names it, its size and an expiry height, and burns
//! at least the node's price for that size ([`envelope`]). Its bytes must
//! match the commit and arrive before the next block, when the commits of
//! that block replace those of the one before. It leaves every store once
//! the next block's height is past its expiry; a later commit for it may
//! put the expiry off, never bring it forward.
//!
//! A payload leaves the store when a block on the active chain mines it.
//! The service reads every block since the last one it saw, not only the
//! tip, and keeps what each block mined until BCHN would finalize the block:
//! [`BCHN_FINALIZATION_TICKS`] deep (10 ten-minute or 100 one-minute
//! blocks) and seen at least [`FINALIZATION_DELAY`] ago. When a reorg takes
//! one of those blocks off the active chain, its payloads are held again at
//! once, and then dropped as usual if the new chain spends their coins.

use crate::config::BitcoinCashNetwork;
use crate::out_of_band::bar::{BarSettings, Route};
use crate::out_of_band::envelope::{self, Commit, EnvelopeSettings};
use crate::out_of_band::held::{HeldPayload, HeldSet, HoldError};
use crate::out_of_band::kept::{
    DEFAULT_MAX_RECENT_SPEND_BYTES, RecentSpends, Spent, Unchecked, UncheckedSet, Waiting,
    WaitingSet,
};
use crate::out_of_band::node::{ChainBlock, OutOfBandNode, Verdict};
use crate::out_of_band::payload::Payload;
use crate::out_of_band::proof::{DoubleSpendProof, ProofError, verify_p2pkh_spend};
use crate::out_of_band::proposal::proposal_block;
use crate::out_of_band::rules::{self, Coin};
use crate::out_of_band::template::{Room, with_payloads};
use crate::shares::bch_asert::{BCHN_FINALIZATION_TICKS, TickSchedule};
use crate::stratum::work::block_template::BlockTemplate;
use crate::stratum::work::notify::{NotifyCmd, NotifyReceiver, NotifySender};
use bitcoin::{Block, BlockHash, OutPoint, Transaction, Txid};
use serde::Serialize;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;
use tracing::{debug, info, warn};

/// Commands the service's handle can queue.
const COMMAND_CAPACITY: usize = 1_024;

/// Coins the service remembers sending a double-spend proof for, so that
/// each gets one. A node keeps one proof per coin and ignores the rest.
const MAX_PROVEN_COINS: usize = 1_000;

/// How many times one template is filled again after a payload in it is
/// found to fail, before the plain template is left to stand.
const MAX_REFILLS: usize = 3;

/// The service's settings.
#[derive(Debug, Clone)]
pub struct OutOfBandSettings {
    /// The bar's settings.
    pub bar: BarSettings,
    /// One block's room for payloads.
    pub room: Room,
    /// The most inputs a payload may have.
    pub max_inputs: usize,
    /// Bytes of payloads held at most.
    pub max_held_bytes: u64,
    /// Bytes of payloads that passed but are not held, at most.
    pub max_waiting_bytes: u64,
    /// Bytes of payloads without a verdict, at most.
    pub max_unchecked_bytes: u64,
    /// The chain, for the block interval the bar is worked out over.
    pub network: BitcoinCashNetwork,
    /// What envelopes must burn, and how many bytes one block's commits
    /// may claim.
    pub envelope: EnvelopeSettings,
}

/// A payload the service holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Accepted {
    /// The payload's id: its txid, or the package hash.
    pub id: Txid,
    /// Its transactions' txids, parent first.
    pub txids: Vec<Txid>,
    /// Its size in bytes.
    pub size: u64,
    /// Its fee in satoshis.
    pub fee: u64,
    /// The bar it cleared, in satoshis.
    pub bar: u64,
    /// How long its proposal took, in milliseconds.
    pub check_ms: u64,
    /// Whether it is held, or waits for room.
    pub placed: Placed,
}

/// Where a payload that passed every check went.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Placed {
    /// Held: it goes into templates.
    Held,
    /// Waiting: the store is full of payloads paying as much per byte or
    /// more. It is held once there is room.
    Waiting,
}

/// Why the service did not take a payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "refused", content = "reason", rename_all = "snake_case")]
pub enum Refused {
    /// The bytes are not a payload.
    NotAPayload(String),
    /// It, or a coin it spends, is held already.
    Held(String),
    /// Refused before its proposal ([`rules::Refusal`]).
    Rules(String),
    /// A coin it spends is spent first: a lost race.
    LostRace(String),
    /// The node found it invalid.
    Invalid(String),
    /// Its fee is under the bar.
    UnderBar { fee: u64, bar: u64 },
    /// It came in an envelope, but no open commit names it, or the commit
    /// claims another size.
    Envelope(String),
    /// No verdict yet: no template, or the node did not answer. The
    /// payload is kept and checked again with the next template, unless the
    /// reason says to send it again.
    NoVerdict(String),
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAPayload(reason) => write!(f, "not a payload: {reason}"),
            Self::Held(reason) => write!(f, "held already: {reason}"),
            Self::Rules(reason) => write!(f, "refused: {reason}"),
            Self::LostRace(reason) => write!(f, "lost race: {reason}"),
            Self::Invalid(reason) => write!(f, "invalid: {reason}"),
            Self::UnderBar { fee, bar } => {
                write!(f, "fee {fee} sat is under the bar of {bar} sat")
            }
            Self::NoVerdict(reason) => write!(f, "no verdict yet: {reason}"),
            Self::Envelope(reason) => write!(f, "envelope: {reason}"),
        }
    }
}

impl std::error::Error for Refused {}

/// What the service holds, for the API and the dashboard.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct OutOfBandStatus {
    /// Payloads held.
    pub held: usize,
    /// Their bytes.
    pub held_bytes: u64,
    /// Their fees in all, in satoshis.
    pub held_fees: u64,
    /// The largest fee among them.
    pub largest_fee: u64,
    /// Payloads in the work miners have now.
    pub in_work: usize,
    /// Payloads that passed but are not held: no room, or a coin found
    /// spent that a reorg could bring back.
    pub waiting: usize,
    /// Their bytes.
    pub waiting_bytes: u64,
    /// The largest fee among them.
    pub largest_waiting_fee: u64,
    /// Payloads the node gave no verdict on yet.
    pub unchecked: usize,
    /// Their bytes.
    pub unchecked_bytes: u64,
}

/// A command for the service.
#[derive(Debug)]
pub enum OutOfBandCmd {
    /// Check and hold a payload: one serialized transaction each, parent
    /// first.
    Submit {
        raw: Vec<Vec<u8>>,
        route: Route,
        reply: oneshot::Sender<Result<Accepted, Refused>>,
    },
    /// A transaction the node has just taken, spending coins.
    PublicSpend(Transaction),
    /// Report what is held.
    Status {
        reply: oneshot::Sender<OutOfBandStatus>,
    },
}

/// A handle to the service.
#[derive(Debug, Clone)]
pub struct OutOfBandHandle {
    commands: mpsc::Sender<OutOfBandCmd>,
}

impl OutOfBandHandle {
    /// A handle and the receiver [`run_out_of_band`] reads.
    pub fn new() -> (Self, mpsc::Receiver<OutOfBandCmd>) {
        let (commands, receiver) = mpsc::channel(COMMAND_CAPACITY);
        (Self { commands }, receiver)
    }

    /// Check and hold `raw`, one serialized transaction each, parent first.
    pub async fn submit(&self, raw: Vec<Vec<u8>>, route: Route) -> Result<Accepted, Refused> {
        let (reply, answer) = oneshot::channel();
        self.commands
            .send(OutOfBandCmd::Submit { raw, route, reply })
            .await
            .map_err(|_| Refused::NoVerdict("the out-of-band service has stopped".to_string()))?;
        answer
            .await
            .map_err(|_| Refused::NoVerdict("the out-of-band service has stopped".to_string()))?
    }

    /// Tell the service the node has taken `transaction`. Drops the news
    /// when the service is busy: the next template's coin lookup finds the
    /// spends too.
    pub fn public_spend(&self, transaction: Transaction) {
        if let Err(error) = self
            .commands
            .try_send(OutOfBandCmd::PublicSpend(transaction))
        {
            debug!("OutOfBand busy, a public spend waits for the next template: {error}");
        }
    }

    /// What the service holds; `None` once it has stopped.
    pub async fn status(&self) -> Option<OutOfBandStatus> {
        let (reply, answer) = oneshot::channel();
        self.commands
            .send(OutOfBandCmd::Status { reply })
            .await
            .ok()?;
        answer.await.ok()
    }
}

/// How long BCHN has known a block's header before it may finalize the
/// block (`-finalizationdelay`). With one-minute blocks this, not the
/// depth, is what finalizes: two hours is about 120 blocks.
pub const FINALIZATION_DELAY: Duration = Duration::from_secs(7_200);

/// The most blocks read back from a new tip to the last block read: two
/// hours of the shortest interval CHIP-2025-03 allows, six seconds.
const MAX_BLOCKS_READ: usize = 1_200;

/// A block of the active chain the service has read.
#[derive(Debug, Clone)]
struct ChainEntry {
    hash: BlockHash,
    height: u32,
    /// Its ticks: the node's where it gives them, otherwise counted from
    /// its parent's.
    ticks: i64,
    /// The ticks of the block after it.
    next_interval: i64,
    /// When the service first read it; BCHN saw its header no later.
    seen: Instant,
}

impl ChainEntry {
    /// Whether BCHN has finalized this block, with its tip at `tip_ticks`:
    /// deep enough and known long enough. A reorg can no longer undo it.
    fn is_final(&self, tip_ticks: i64, now: Instant) -> bool {
        tip_ticks - self.ticks >= BCHN_FINALIZATION_TICKS
            && now.duration_since(self.seen) >= FINALIZATION_DELAY
    }
}

/// A payload a block on the active chain mined, kept while a reorg could
/// still undo it.
#[derive(Debug, Clone)]
struct Mined {
    block: ChainEntry,
    payload: HeldPayload,
}

/// The service's state.
pub struct OutOfBand {
    node: Arc<dyn OutOfBandNode>,
    settings: OutOfBandSettings,
    held: HeldSet,
    /// The latest template as it came, without payloads.
    latest: Option<Arc<BlockTemplate>>,
    /// The payloads that may be in live jobs: every one sent in work since
    /// the jobs were last cleaned. A template on the same parent does not
    /// clean jobs, so the earlier jobs, and their payloads, stay live.
    in_work: HashSet<Txid>,
    /// The parent and payloads of the last whole block found valid.
    checked: Option<(String, Vec<Txid>)>,
    output: NotifySender,
    /// The relay's templates, read while a proposal runs so that a template
    /// is passed on at once even then. Set by [`run_out_of_band`].
    input: Option<NotifyReceiver>,
    /// The newest template passed on plain while a proposal ran, to be
    /// filled once the proposal ends.
    waiting: Option<Arc<BlockTemplate>>,
    /// Whether the relay or the notifier has stopped.
    stopped: bool,
    /// The blocks of the active chain read so far, oldest first, back to
    /// the newest one BCHN has finalized.
    chain: VecDeque<ChainEntry>,
    /// What those blocks mined.
    mined: Vec<Mined>,
    /// Payloads that passed but are not held.
    waiting_payloads: WaitingSet,
    /// Payloads the node gave no verdict on.
    unchecked: UncheckedSet,
    /// Whether kept payloads get another look with the next template: a
    /// hold ended, or a look found no answer.
    looks_due: bool,
    /// Where double-spend proofs go; `None` sends none.
    proofs: Option<mpsc::Sender<DoubleSpendProof>>,
    /// The coins proofs were sent for, oldest first.
    proven: VecDeque<OutPoint>,
    /// The commits of the newest block read, by the id they name: open for
    /// their payloads' bytes until the next block.
    commits: HashMap<Txid, Commit>,
    /// The commit each payload kept here came in, for its expiry.
    envelopes: HashMap<Txid, Commit>,
    /// Recent public mempool transactions, so envelope bytes arriving
    /// between template refreshes still find their conflicting payment.
    recent_spends: RecentSpends,
}

impl OutOfBand {
    /// A service asking `node`, sending templates to `output`.
    pub fn new(
        node: Arc<dyn OutOfBandNode>,
        settings: OutOfBandSettings,
        output: NotifySender,
    ) -> Self {
        let held = HeldSet::new(settings.max_held_bytes);
        let waiting_payloads = WaitingSet::new(settings.max_waiting_bytes);
        let unchecked = UncheckedSet::new(settings.max_unchecked_bytes);
        Self {
            node,
            settings,
            held,
            latest: None,
            in_work: HashSet::new(),
            checked: None,
            output,
            input: None,
            waiting: None,
            stopped: false,
            chain: VecDeque::new(),
            mined: Vec::new(),
            waiting_payloads,
            unchecked,
            looks_due: false,
            proofs: None,
            proven: VecDeque::new(),
            commits: HashMap::new(),
            envelopes: HashMap::new(),
            recent_spends: RecentSpends::new(DEFAULT_MAX_RECENT_SPEND_BYTES),
        }
    }

    /// Send double-spend proofs to `proofs`.
    pub fn send_proofs_to(&mut self, proofs: mpsc::Sender<DoubleSpendProof>) {
        self.proofs = Some(proofs);
    }

    /// Send the proof that `public`, a spend of `coin` the node has taken,
    /// and `payload` spend the same coin, when one can be made: the coin is
    /// P2PKH and still in the chain's coins (a mined spend needs no
    /// warning), and neither signature sets `SIGHASH_UTXOS`. Without
    /// `public`, the latest template's spend of the coin is used. One proof
    /// per coin.
    async fn prove(&mut self, payload: &Payload, coin: OutPoint, public: Option<&Transaction>) {
        let Some(proofs) = self.proofs.clone() else {
            return;
        };
        if self.proven.contains(&coin) {
            return;
        }
        let from_cache;
        let public = match public {
            Some(public) => public,
            None => match self
                .recent_spends
                .spending(&coin)
                .cloned()
                .or_else(|| self.template_spender(coin))
            {
                Some(found) => {
                    from_cache = found;
                    &from_cache
                }
                None => {
                    debug!("No double-spend proof for {coin}: no public spend is known");
                    return;
                }
            },
        };
        let Some(ours) = payload.transactions().iter().find(|transaction| {
            transaction
                .input
                .iter()
                .any(|input| input.previous_output == coin)
        }) else {
            return;
        };
        let found_coin = match self.node.confirmed_coin(coin).await {
            Ok(Some(found)) => found,
            Ok(None) => {
                debug!("No double-spend proof for {coin}: its spend is mined");
                return;
            }
            Err(error) => {
                warn!("No double-spend proof for {coin}: cannot look it up: {error}");
                return;
            }
        };
        if !found_coin.script_pubkey.is_p2pkh() {
            return;
        }
        if let Err(error) =
            verify_p2pkh_spend(ours, coin, found_coin.value, &found_coin.script_pubkey)
        {
            info!(
                "No double-spend proof for {coin}: payload {} did not verify: {error}",
                payload.id()
            );
            return;
        }
        if let Err(error) =
            verify_p2pkh_spend(public, coin, found_coin.value, &found_coin.script_pubkey)
        {
            info!(
                "No double-spend proof for {coin}: public spend {} did not verify: {error}",
                public.compute_txid()
            );
            return;
        }
        match DoubleSpendProof::build(coin, &found_coin.script_pubkey, ours, public) {
            Ok(proof) => {
                self.proven.push_back(coin);
                if self.proven.len() > MAX_PROVEN_COINS {
                    self.proven.pop_front();
                }
                info!(
                    "Sending double-spend proof {} for {coin}: payload {} and public {}",
                    proof.id(),
                    payload.id(),
                    public.compute_txid()
                );
                if let Err(error) = proofs.try_send(proof) {
                    warn!("Double-spend proof for {coin} not sent: {error}");
                }
            }
            Err(ProofError::NotP2pkh | ProofError::SameTransaction) => {}
            Err(error) => info!("No double-spend proof for {coin}: {error}"),
        }
    }

    /// Send double-spend proofs for every external input of `payload` that
    /// is spent in the mempool.
    async fn prove_lost_race(&mut self, payload: &Payload) {
        if self.proofs.is_none() {
            return;
        }
        for coin in payload.external_inputs() {
            if matches!(self.node.coin(coin).await, Ok(None)) {
                self.prove(payload, coin, None).await;
            }
        }
    }

    /// The transaction in the latest template that spends `coin`.
    fn template_spender(&self, coin: OutPoint) -> Option<Transaction> {
        self.latest
            .as_ref()?
            .transactions
            .iter()
            .filter_map(|transaction| Transaction::try_from(transaction).ok())
            .find(|transaction| {
                transaction
                    .input
                    .iter()
                    .any(|input| input.previous_output == coin)
            })
    }

    /// Handle `command`. Returns false once the notifier has stopped.
    pub async fn on_command(&mut self, command: OutOfBandCmd) -> bool {
        match command {
            OutOfBandCmd::Submit { raw, route, reply } => {
                let outcome = self.submit(&raw, route).await;
                let listening = match &outcome {
                    Ok(_) => self.fill_and_publish().await,
                    Err(_) => true,
                };
                let _ = reply.send(outcome);
                listening
            }
            OutOfBandCmd::PublicSpend(public) => {
                self.recent_spends.record(public.clone());
                let coins: Vec<OutPoint> = public
                    .input
                    .iter()
                    .map(|input| input.previous_output)
                    .collect();
                let removed = self.held.remove_spending(&coins);
                let waiting: Vec<Payload> = self
                    .waiting_payloads
                    .spending(&coins)
                    .map(|waiting| waiting.payload.payload.clone())
                    .collect();
                let unchecked: Vec<Payload> = self
                    .unchecked
                    .spending(&coins)
                    .map(|unchecked| unchecked.payload.clone())
                    .collect();
                for payload in removed
                    .iter()
                    .map(|held| &held.payload)
                    .chain(waiting.iter())
                    .chain(unchecked.iter())
                {
                    for coin in payload.spends().filter(|coin| coins.contains(coin)) {
                        self.prove(payload, coin, Some(&public)).await;
                    }
                }
                if removed.is_empty() {
                    return true;
                }
                for payload in &removed {
                    info!(
                        "Dropped held payload {}: a coin it spends was spent in public",
                        payload.payload.id()
                    );
                }
                self.remember_spent(&removed, &coins);
                self.after_removal(&removed).await && self.fill_and_publish().await
            }
            OutOfBandCmd::Status { reply } => {
                let _ = reply.send(self.status());
                true
            }
        }
    }

    /// Pass on `command` from the relay, then fill a new template. Returns
    /// false once the notifier has stopped.
    pub async fn on_template_command(&mut self, command: NotifyCmd) -> bool {
        match command {
            NotifyCmd::SendToAll { template } => self.on_template(template, false).await,
            NotifyCmd::Withdraw => {
                self.latest = None;
                self.in_work.clear();
                self.checked = None;
                self.output.send(NotifyCmd::Withdraw).await.is_ok()
            }
            other => self.output.send(other).await.is_ok(),
        }
    }

    fn status(&self) -> OutOfBandStatus {
        let payloads = self.held.by_priority();
        OutOfBandStatus {
            held: payloads.len(),
            held_bytes: self.held.bytes(),
            held_fees: payloads.iter().map(|held| held.fee).sum(),
            largest_fee: payloads.iter().map(|held| held.fee).max().unwrap_or(0),
            in_work: self.in_work.len(),
            waiting: self.waiting_payloads.len(),
            waiting_bytes: self.waiting_payloads.bytes(),
            largest_waiting_fee: self.waiting_payloads.largest_fee(),
            unchecked: self.unchecked.len(),
            unchecked_bytes: self.unchecked.bytes(),
        }
    }

    /// Take `template`, the relay's newest. `passed_on` says it already
    /// went out plain while a proposal ran, so it goes out again only to
    /// drop payloads from live jobs.
    async fn on_template(&mut self, template: Arc<BlockTemplate>, passed_on: bool) -> bool {
        let new_tip = self
            .latest
            .as_ref()
            .is_none_or(|latest| latest.previousblockhash != template.previousblockhash);
        let mut removed = Vec::new();
        if new_tip {
            match BlockHash::from_str(&template.previousblockhash) {
                Ok(tip) => {
                    removed.extend(self.follow_chain(tip).await);
                    self.expire_envelopes(template.height);
                    self.open_commits(tip, template.height.saturating_sub(1))
                        .await;
                }
                Err(error) => {
                    warn!("Template parent is not a block hash: {error}");
                    self.commits.clear();
                }
            }
        }
        // Jobs on another parent can no longer make a block on the tip.
        if new_tip {
            self.in_work.clear();
            self.checked = None;
        }
        removed.extend(self.drop_spent().await);
        self.latest = Some(Arc::clone(&template));
        let dropped = self.dropped_from_work(&removed);
        let sent = if !dropped.is_empty() {
            Some(NotifyCmd::Drop { template, dropped })
        } else if passed_on {
            None
        } else {
            Some(NotifyCmd::SendToAll { template })
        };
        if let Some(sent) = sent
            && self.output.send(sent).await.is_err()
        {
            return false;
        }
        // After the plain template went out: a look may run a proposal.
        if new_tip || self.looks_due {
            self.second_looks().await;
        }
        self.fill_and_publish().await
    }

    /// Follow the active chain to `tip`: hold again what blocks a reorg
    /// took off it had mined, then stop holding what the new blocks mined.
    /// Returns the payloads pushed out of a full store to make room.
    ///
    /// With nothing held and nothing mined only the headers are read, to
    /// keep the chain without fetching blocks.
    async fn follow_chain(&mut self, tip: BlockHash) -> Vec<HeldPayload> {
        // What became final since the last tip can no longer be undone.
        self.forget_final(Instant::now());
        let txids = !self.held.is_empty() || !self.mined.is_empty();
        let oldest = self.chain.front().map(|entry| entry.height);
        // The new blocks, newest first, back to one already read.
        let mut new_blocks: Vec<(BlockHash, ChainBlock)> = Vec::new();
        let mut fork = None;
        let mut next = Some(tip);
        while let Some(hash) = next {
            if let Some(at) = self.chain.iter().position(|entry| entry.hash == hash) {
                fork = Some(at);
                break;
            }
            let read_enough = match (oldest, new_blocks.last()) {
                // Nothing read yet: the tip alone.
                (None, Some(_)) => true,
                // The next block would be below every block read.
                (Some(oldest), Some((_, last))) => last.height <= oldest,
                _ => false,
            };
            if read_enough || new_blocks.len() >= MAX_BLOCKS_READ {
                break;
            }
            match self.node.block(hash, txids).await {
                Ok(block) => {
                    next = block.previous;
                    new_blocks.push((hash, block));
                }
                Err(error) => {
                    warn!("Cannot read block {hash} for mined payloads: {error}");
                    break;
                }
            }
        }
        let undone = match fork {
            Some(at) => self
                .chain
                .split_off(at + 1)
                .into_iter()
                .map(|entry| entry.hash)
                .collect(),
            None => self.undone_without_fork().await,
        };
        let pushed = self.hold_again(&undone);
        let schedule = TickSchedule::for_network(self.settings.network);
        let now = Instant::now();
        for (hash, block) in new_blocks.into_iter().rev() {
            let ticks = block.ticks.unwrap_or_else(|| match self.chain.back() {
                Some(parent) if block.previous == Some(parent.hash) => {
                    parent.ticks + parent.next_interval
                }
                _ => schedule.ticks(block.height),
            });
            let next_interval = block.median_time_past.map_or_else(
                || schedule.interval_after(block.height),
                |median_time_past| schedule.interval_reached(median_time_past),
            );
            let entry = ChainEntry {
                hash,
                height: block.height,
                ticks,
                next_interval,
                seen: now,
            };
            for payload in self.held.remove_holding(&block.txids) {
                info!("Held payload {} was mined in {hash}", payload.payload.id());
                self.mined.push(Mined {
                    block: entry.clone(),
                    payload,
                });
            }
            self.chain.push_back(entry);
        }
        self.forget_final(now);
        pushed
    }

    /// Forget the blocks BCHN has finalized under the newest block read,
    /// and what they mined, keeping the newest block.
    fn forget_final(&mut self, now: Instant) {
        let Some(tip_ticks) = self.chain.back().map(|entry| entry.ticks) else {
            return;
        };
        self.mined
            .retain(|mined| !mined.block.is_final(tip_ticks, now));
        while self.chain.len() > 1
            && self
                .chain
                .front()
                .is_some_and(|entry| entry.is_final(tip_ticks, now))
        {
            self.chain.pop_front();
        }
    }

    /// The blocks that mined a payload and are no longer on the active
    /// chain, when the new tip does not build on any block read: a reorg
    /// deeper than every block read, or a block the node could not give.
    /// The node is asked about each such block. The chain read so far is
    /// dropped, and a block still on the active chain takes the node's
    /// ticks for it, or the ones its height gives.
    async fn undone_without_fork(&mut self) -> HashSet<BlockHash> {
        self.chain.clear();
        let schedule = TickSchedule::for_network(self.settings.network);
        let mut undone = HashSet::new();
        for mined in &mut self.mined {
            match self.node.block(mined.block.hash, false).await {
                Ok(block) if !block.active => {
                    undone.insert(mined.block.hash);
                }
                Ok(block) => {
                    mined.block.ticks = block
                        .ticks
                        .unwrap_or_else(|| schedule.ticks(mined.block.height));
                }
                Err(error) => warn!(
                    "Cannot read block {} for a reorg: {error}",
                    mined.block.hash
                ),
            }
        }
        undone
    }

    /// Hold again the payloads the `undone` blocks had mined. Returns the
    /// payloads pushed out of a full store to make room, and any held
    /// envelope payloads beaten by a re-held envelope.
    fn hold_again(&mut self, undone: &HashSet<BlockHash>) -> Vec<HeldPayload> {
        let mut pushed = Vec::new();
        let (again, kept): (Vec<Mined>, Vec<Mined>) = std::mem::take(&mut self.mined)
            .into_iter()
            .partition(|mined| undone.contains(&mined.block.hash));
        self.mined = kept;
        for mined in again {
            let id = mined.payload.payload.id();
            let commit = (mined.payload.route == Route::Envelope)
                .then(|| self.envelopes.get(&id).copied())
                .flatten();
            if commit.is_some()
                && let Ok(held_losers) = self.beats_held(&mined.payload.payload, commit)
                && !held_losers.is_empty()
                && mined.payload.payload.size() <= self.held.max_bytes()
            {
                let losers = self.drop_held_losers(id, &held_losers);
                pushed.extend(losers);
            }
            match self.held.hold(mined.payload) {
                Ok(out) => {
                    info!(
                        "Holding payload {id} again: a reorg undid block {}",
                        mined.block.hash
                    );
                    for payload in &out {
                        self.wait(payload.clone(), None);
                    }
                    pushed.extend(out);
                }
                Err(error) => warn!("Cannot hold payload {id} again after a reorg: {error}"),
            }
        }
        pushed
    }

    /// Drop every held payload a coin of which the node no longer has
    /// unspent, counting its mempool. Returns them.
    async fn drop_spent(&mut self) -> Vec<HeldPayload> {
        let mut spent = Vec::new();
        for held in self.held.by_priority() {
            for coin in held.payload.external_inputs() {
                match self.node.coin(coin).await {
                    Ok(Some(_)) => {}
                    Ok(None) => {
                        spent.push(coin);
                        break;
                    }
                    Err(error) => {
                        warn!("Cannot look up {coin} for a held payload: {error}");
                        break;
                    }
                }
            }
        }
        let removed = self.held.remove_spending(&spent);
        for payload in &removed {
            info!(
                "Dropped held payload {}: a coin it spends is spent",
                payload.payload.id()
            );
            for coin in payload.payload.spends().filter(|coin| spent.contains(coin)) {
                self.prove(&payload.payload, coin, None).await;
            }
        }
        self.remember_spent(&removed, &spent);
        removed
    }

    /// Keep `removed`, dropped because one of `coins` was spent, as
    /// waiting: remembered while a reorg could bring the coin back.
    fn remember_spent(&mut self, removed: &[HeldPayload], coins: &[OutPoint]) {
        for payload in removed {
            let coin = payload.payload.spends().find(|coin| coins.contains(coin));
            self.wait(payload.clone(), coin);
        }
    }

    /// Keep `payload` as waiting; with `spent`, the coin found spent, it
    /// is remembered until that spend could no longer be undone.
    fn wait(&mut self, payload: HeldPayload, spent: Option<OutPoint>) {
        let id = payload.payload.id();
        let spent = spent.map(|coin| Spent {
            coin,
            ticks: self.chain.back().map_or(0, |entry| entry.ticks),
            at: Instant::now(),
        });
        let forgotten = self.waiting_payloads.keep(Waiting {
            payload,
            spent,
            looked_at: None,
        });
        for forgotten in forgotten {
            if forgotten == id {
                info!("Payload {id} not kept: the waiting store is full of payloads paying more");
            } else {
                info!("Forgot waiting payload {forgotten}: the waiting store is full");
            }
        }
    }

    /// Whether the spend `spent` could no longer be undone: BCHN has
    /// finalized every block since it was found, as for a mined payload.
    fn spend_is_final(&self, spent: &Spent, now: Instant) -> bool {
        self.chain.back().is_some_and(|tip| {
            tip.ticks - spent.ticks >= BCHN_FINALIZATION_TICKS
                && now.duration_since(spent.at) >= FINALIZATION_DELAY
        })
    }

    /// The txids of `removed` payloads that may be in live jobs, which
    /// then no longer count as in work: the jobs holding them are about to
    /// be forgotten.
    fn dropped_from_work(&mut self, removed: &[HeldPayload]) -> Vec<Txid> {
        let mut dropped = Vec::new();
        for payload in removed {
            if self.in_work.remove(&payload.payload.id()) {
                dropped.extend(payload.payload.txids().iter().copied());
            }
        }
        dropped
    }

    /// After `removed` left the store: if any may be in live jobs, send
    /// the plain template with clean jobs. Returns false once the notifier
    /// has stopped.
    async fn after_removal(&mut self, removed: &[HeldPayload]) -> bool {
        if !removed.is_empty() {
            self.looks_due = true;
        }
        let dropped = self.dropped_from_work(removed);
        if dropped.is_empty() {
            return true;
        }
        let Some(template) = self.latest.clone() else {
            return true;
        };
        self.checked = None;
        self.output
            .send(NotifyCmd::Drop { template, dropped })
            .await
            .is_ok()
    }

    /// Check and hold `raw`. A payload that came in an envelope must match
    /// an open commit, and keeps that commit's expiry and draw priority.
    async fn submit(&mut self, raw: &[Vec<u8>], route: Route) -> Result<Accepted, Refused> {
        let payload =
            Payload::from_raw(raw).map_err(|error| Refused::NotAPayload(error.to_string()))?;
        let commit = match route {
            Route::Envelope => Some(self.open_commit(&payload)?),
            Route::Local | Route::Note => None,
        };
        self.take(payload, route, commit).await
    }

    /// Check whether `payload` (with `commit` if it came by envelope) can
    /// replace every conflicting held payload. Returns the held losers to
    /// drop if all are beaten, or refuses with the first unbeaten conflict.
    fn beats_held(&self, payload: &Payload, commit: Option<Commit>) -> Result<Vec<Txid>, Refused> {
        let own_id = payload.id();
        if self.held.get(&own_id).is_some() {
            return Err(Refused::Held(HoldError::AlreadyHeld(own_id).to_string()));
        }
        let conflicting = self.held.conflicting(payload);
        for conflict_id in &conflicting {
            let Some(conflict) = self.held.get(conflict_id) else {
                continue;
            };
            let beaten = matches!(
                (commit, conflict.route, self.envelopes.get(conflict_id)),
                (Some(incoming_commit), Route::Envelope, Some(held_commit))
                    if incoming_commit.beats(held_commit)
            );
            if !beaten {
                let fallback = self
                    .held
                    .check(payload)
                    .err()
                    .map(|error| error.to_string())
                    .unwrap_or_else(|| format!("{conflict_id} is held already"));
                return Err(self.conflict_refusal(commit, *conflict_id, conflict.route, fallback));
            }
        }
        Ok(conflicting)
    }

    /// Check whether `payload` (with `commit` if it came by envelope) can
    /// replace every conflicting unspent waiting payload. Returns the
    /// waiting losers to drop if all are beaten.
    fn beats_waiting(
        &self,
        payload: &Payload,
        commit: Option<Commit>,
    ) -> Result<Vec<Txid>, Refused> {
        let conflicting = self.waiting_payloads.conflicting_unspent(payload);
        for conflict_id in &conflicting {
            let Some(conflict) = self.waiting_payloads.get(conflict_id) else {
                continue;
            };
            let beaten = matches!(
                (commit, conflict.payload.route, self.envelopes.get(conflict_id)),
                (Some(incoming_commit), Route::Envelope, Some(waiting_commit))
                    if incoming_commit.beats(waiting_commit)
            );
            if !beaten {
                let fallback = format!("{conflict_id} waits already for the same coin");
                return Err(self.conflict_refusal(
                    commit,
                    *conflict_id,
                    conflict.payload.route,
                    fallback,
                ));
            }
        }
        Ok(conflicting)
    }

    /// Describe why `conflict_id` blocks an incoming payload.
    fn conflict_refusal(
        &self,
        incoming: Option<Commit>,
        conflict_id: Txid,
        conflict_route: Route,
        fallback: String,
    ) -> Refused {
        if let (Some(incoming_commit), Route::Envelope, Some(existing_commit)) =
            (incoming, conflict_route, self.envelopes.get(&conflict_id))
        {
            if incoming_commit.block == existing_commit.block {
                return Refused::Held(format!("{conflict_id} won the same-block draw"));
            }
            if existing_commit.height < incoming_commit.height {
                return Refused::Held(format!("{conflict_id} was committed in an earlier block"));
            }
        }
        Refused::Held(fallback)
    }

    /// Whether every unbeaten conflict of `payload` in `self.held` is an
    /// envelope whose commit beats `commit`.
    fn beaten_by_held_envelopes(&self, payload: &Payload, commit: Option<Commit>) -> bool {
        let Some(incoming_commit) = commit else {
            return false;
        };
        let conflicting = self.held.conflicting(payload);
        if conflicting.is_empty() {
            return false;
        }
        conflicting.iter().all(|conflict_id| {
            let Some(conflict) = self.held.get(conflict_id) else {
                return false;
            };
            if conflict.route != Route::Envelope {
                return false;
            }
            let Some(held_commit) = self.envelopes.get(conflict_id) else {
                return false;
            };
            incoming_commit.beats(held_commit) || held_commit.beats(&incoming_commit)
        })
    }

    /// Remove `loser_ids` from `self.held` without putting them into
    /// `waiting_payloads`, forgetting their envelopes if unused.
    fn drop_held_losers(&mut self, winner: Txid, loser_ids: &[Txid]) -> Vec<HeldPayload> {
        let mut dropped = Vec::with_capacity(loser_ids.len());
        for loser_id in loser_ids {
            if let Some(loser) = self.held.remove(loser_id) {
                info!("Dropped held payload {loser_id}: beaten by envelope {winner}");
                self.forget_envelope_if_unused(loser_id);
                dropped.push(loser);
            }
        }
        dropped
    }

    /// Forget the envelope commit for `id` when `id` is neither kept by
    /// envelope nor remembered as mined.
    fn forget_envelope_if_unused(&mut self, id: &Txid) {
        let is_mined = self
            .mined
            .iter()
            .any(|mined| mined.payload.payload.id() == *id);
        if self.route_of(id) != Some(Route::Envelope) && !is_mined {
            self.envelopes.remove(id);
        }
    }

    /// The open commit naming `payload`, which must claim its size.
    fn open_commit(&self, payload: &Payload) -> Result<Commit, Refused> {
        let id = payload.id();
        let commit = self.commits.get(&id).copied().ok_or_else(|| {
            Refused::Envelope(format!(
                "no commit in the newest block names {id}; the bytes come after the commit confirms and before the next block"
            ))
        })?;
        if u64::from(commit.note.size) != payload.size() {
            return Err(Refused::Envelope(format!(
                "its commit claims {} bytes, it has {}",
                commit.note.size,
                payload.size()
            )));
        }
        Ok(commit)
    }

    /// The route by which the payload `id` is kept here, if it is.
    fn route_of(&self, id: &Txid) -> Option<Route> {
        self.held
            .get(id)
            .map(|held| held.route)
            .or_else(|| {
                self.waiting_payloads
                    .get(id)
                    .map(|waiting| waiting.payload.route)
            })
            .or_else(|| self.unchecked.get(id).map(|unchecked| unchecked.route))
    }

    /// Read the commits of `tip`, at `height`: they replace those of the
    /// block before, whose payloads' bytes are late now. A commit for a
    /// payload already here puts its expiry off, never brings it forward.
    async fn open_commits(&mut self, tip: BlockHash, height: u32) {
        self.commits.clear();
        let transactions = match self.node.block_transactions(tip).await {
            Ok(transactions) => transactions,
            Err(error) => {
                warn!("Cannot read block {tip} for envelope commits: {error}");
                return;
            }
        };
        self.recent_spends.remove_mined(&transactions);
        for commit in envelope::read_commits(&transactions, tip, height, &self.settings.envelope) {
            if let Some(kept) = self.envelopes.get_mut(&commit.note.id) {
                // Keep the original confirming block and height so an
                // expiry-extending commit does not forfeit earlier priority.
                kept.note.expiry = kept.note.expiry.max(commit.note.expiry);
            }
            self.commits.insert(commit.note.id, commit);
        }
        if !self.commits.is_empty() {
            info!(
                "Block {tip} has {} envelope commits open until the next block",
                self.commits.len()
            );
        }
    }

    /// Forget the payloads that came in an envelope whose expiry is before
    /// `next_height`, the height of the next block, from every store, and
    /// the envelopes of payloads no longer kept or mined.
    fn expire_envelopes(&mut self, next_height: u32) {
        let mined: HashSet<Txid> = self
            .mined
            .iter()
            .map(|mined| mined.payload.payload.id())
            .collect();
        let mut expired = Vec::new();
        let kept: HashSet<Txid> = self
            .envelopes
            .keys()
            .filter(|id| self.route_of(id) == Some(Route::Envelope))
            .copied()
            .collect();
        // A mined payload keeps its envelope, expired or not, in case a
        // reorg holds it again.
        self.envelopes.retain(|id, commit| {
            let is_kept = kept.contains(id);
            if is_kept && commit.note.expiry < next_height {
                expired.push((*id, commit.note.expiry));
                return false;
            }
            is_kept || mined.contains(id)
        });
        for (id, expiry) in expired {
            if self.held.remove(&id).is_some() {
                // Its room may hold a waiting payload.
                self.looks_due = true;
            }
            self.waiting_payloads.remove(&id);
            self.unchecked.remove(&id);
            info!("Forgot payload {id}: its envelope expired at height {expiry}");
        }
    }

    /// Check and hold `payload`.
    async fn take(
        &mut self,
        payload: Payload,
        route: Route,
        commit: Option<Commit>,
    ) -> Result<Accepted, Refused> {
        self.beats_held(&payload, commit)?;
        self.beats_waiting(&payload, commit)?;
        let id = payload.id();
        if let Some(waiting) = self.waiting_payloads.get(&id) {
            return Err(match waiting.spent {
                Some(spent) => Refused::LostRace(format!(
                    "{} is spent; kept in case a reorg brings it back",
                    spent.coin
                )),
                None => Refused::Held(format!("{id} waits already for room")),
            });
        }
        let seen = match self.unchecked.get(&id) {
            Some(unchecked) => unchecked.seen,
            None => self.held.next_seen(),
        };
        match self.first_look(payload.clone(), route, seen).await {
            Ok(checked) => {
                self.unchecked.remove(&id);
                self.place(checked, commit).await
            }
            Err(Refused::NoVerdict(reason)) => {
                let kept = self.keep_unchecked(Unchecked {
                    payload,
                    route,
                    seen,
                    tries: 0,
                });
                if kept
                    && let Some(commit) = commit
                    && self.route_of(&id) == Some(Route::Envelope)
                {
                    self.envelopes.insert(id, commit);
                }
                Err(Refused::NoVerdict(if kept {
                    format!("{reason}; kept and checked again with the next template")
                } else {
                    format!("{reason}; not kept, send it again")
                }))
            }
            Err(refused) => {
                self.unchecked.remove(&id);
                self.forget_envelope_if_unused(&id);
                // The payment came first: the payload is refused, and the
                // proof warns the payment's receiver all the same, since
                // the payload may have gone to other miners too.
                if matches!(refused, Refused::LostRace(_)) {
                    self.prove_lost_race(&payload).await;
                }
                Err(refused)
            }
        }
    }

    /// Keep `unchecked` for a look with the next template. Returns whether
    /// it is kept.
    fn keep_unchecked(&mut self, unchecked: Unchecked) -> bool {
        let id = unchecked.payload.id();
        self.looks_due = true;
        let forgotten = self.unchecked.keep(unchecked);
        for forgotten in &forgotten {
            if *forgotten != id {
                info!("Forgot payload {forgotten} without a verdict: the store is full");
            }
        }
        !forgotten.contains(&id)
    }

    /// The first look at `payload`: its coins, the rules, its proposal and
    /// the bar. Returns it ready to hold, with the bar it cleared.
    async fn first_look(
        &mut self,
        payload: Payload,
        route: Route,
        seen: u64,
    ) -> Result<(HeldPayload, u64), Refused> {
        let template = self
            .latest
            .clone()
            .ok_or_else(|| Refused::NoVerdict("no template yet".to_string()))?;
        let fee = self.judge(&payload).await?;
        let claim = template.subsidy().saturating_add(fee);
        let block = proposal_block(&template, payload.transactions().to_vec(), claim)
            .map_err(|error| Refused::NoVerdict(error.to_string()))?;
        let check_time = match self.propose(&block).await {
            Verdict::Valid(check_time) => check_time,
            Verdict::Invalid(reason) if reason.contains("inputs-missingorspent") => {
                return Err(Refused::LostRace(reason));
            }
            Verdict::Invalid(reason) => return Err(Refused::Invalid(reason)),
            Verdict::NoVerdict(reason) => return Err(Refused::NoVerdict(reason)),
        };
        let bar = self.bar(&payload, check_time, &template, route);
        if fee < bar {
            return Err(Refused::UnderBar { fee, bar });
        }
        Ok((
            HeldPayload {
                payload,
                fee,
                route,
                check_time,
                seen,
            },
            bar,
        ))
    }

    /// Look up `payload`'s coins and apply the rules that need no script.
    /// Returns its fee.
    async fn judge(&self, payload: &Payload) -> Result<u64, Refused> {
        let mut coins: HashMap<OutPoint, Option<Coin>> = HashMap::new();
        for coin in payload.external_inputs() {
            let found =
                self.node.coin(coin).await.map_err(|error| {
                    Refused::NoVerdict(format!("cannot look up {coin}: {error}"))
                })?;
            coins.insert(coin, found);
        }
        rules::judge(payload, &coins, self.settings.max_inputs).map_err(|refusal| {
            if refusal.is_lost_race() {
                Refused::LostRace(refusal.to_string())
            } else {
                Refused::Rules(refusal.to_string())
            }
        })
    }

    /// The bar `payload` must pay on `template`.
    fn bar(
        &self,
        payload: &Payload,
        check_time: Duration,
        template: &BlockTemplate,
        route: Route,
    ) -> u64 {
        self.settings.bar.bar(
            payload.size(),
            check_time,
            template.coinbasevalue,
            block_interval(self.settings.network, template.mintime),
            route,
        )
    }

    /// Hold `checked`, a payload that passed its first look, dropping any
    /// conflicting envelope rivals it beats (with clean jobs if in work),
    /// pushing out payloads paying less per byte, which then wait; or keep
    /// it waiting when the store is full of payloads paying as much or more.
    async fn place(
        &mut self,
        checked: (HeldPayload, u64),
        commit: Option<Commit>,
    ) -> Result<Accepted, Refused> {
        let (held, bar) = checked;
        let id = held.payload.id();
        let size = held.payload.size();
        if size > self.held.max_bytes() {
            return Err(Refused::Held(
                HoldError::LargerThanStore {
                    size,
                    cap: self.held.max_bytes(),
                }
                .to_string(),
            ));
        }
        let held_losers = self.beats_held(&held.payload, commit)?;
        let waiting_losers = self.beats_waiting(&held.payload, commit)?;
        let mut accepted = Accepted {
            id,
            txids: held.payload.txids().to_vec(),
            size,
            fee: held.fee,
            bar,
            check_ms: held.check_time.as_millis() as u64,
            placed: Placed::Held,
        };
        let dropped_losers = self.drop_held_losers(id, &held_losers);
        for loser_id in &waiting_losers {
            if self.waiting_payloads.remove(loser_id).is_some() {
                info!("Forgot waiting payload {loser_id}: beaten by envelope {id}");
                self.forget_envelope_if_unused(loser_id);
            }
        }
        match self.held.hold(held.clone()) {
            Ok(pushed) => {
                if let Some(commit) = commit {
                    self.envelopes.insert(id, commit);
                }
                info!(
                    "Holding payload {} ({} bytes, fee {} sat, bar {bar} sat, checked in {} ms)",
                    accepted.id, accepted.size, accepted.fee, accepted.check_ms
                );
                for payload in &pushed {
                    info!(
                        "Payload {} pushed out of the full store by one paying more per byte; it waits",
                        payload.payload.id()
                    );
                    self.wait(payload.clone(), None);
                }
                let mut removed = Vec::with_capacity(dropped_losers.len() + pushed.len());
                removed.extend(dropped_losers);
                removed.extend(pushed);
                self.after_removal(&removed).await;
                Ok(accepted)
            }
            Err(HoldError::Full) => {
                if let Some(commit) = commit {
                    self.envelopes.insert(id, commit);
                }
                info!(
                    "Payload {} waits: the store is full of payloads paying as much per byte or more",
                    accepted.id
                );
                self.wait(held, None);
                if !dropped_losers.is_empty() {
                    self.after_removal(&dropped_losers).await;
                }
                accepted.placed = Placed::Waiting;
                Ok(accepted)
            }
            Err(error) => Err(Refused::Held(error.to_string())),
        }
    }

    /// Second looks at the kept payloads, after a new block or a reorg and
    /// when a hold has ended. Waiting payloads go first, first seen first,
    /// and take only free room: a second look pushes nothing out. One
    /// remembered for a spent coin is looked at again only once a lookup,
    /// one for each new tip, finds the coin unspent. Payloads without a
    /// verdict go last, placed as at a first look. If the node does not
    /// answer, the pass ends and the next template starts another, so a
    /// template costs at most one look without an answer.
    async fn second_looks(&mut self) {
        self.looks_due = false;
        let Some(template) = self.latest.clone() else {
            return;
        };
        let tip = template.previousblockhash.clone();
        let now = Instant::now();
        for id in self.waiting_payloads.in_look_order() {
            let Some(waiting) = self.waiting_payloads.get(&id).cloned() else {
                continue;
            };
            let commit = (waiting.payload.route == Route::Envelope)
                .then(|| self.envelopes.get(&id).copied())
                .flatten();
            let held_losers = match self.beats_held(&waiting.payload.payload, commit) {
                Ok(losers) => losers,
                Err(_) => {
                    if self.held.get(&id).is_some()
                        || self.beaten_by_held_envelopes(&waiting.payload.payload, commit)
                    {
                        self.waiting_payloads.remove(&id);
                        self.forget_envelope_if_unused(&id);
                    }
                    continue;
                }
            };
            if let Some(spent) = waiting.spent {
                if self.spend_is_final(&spent, now) {
                    self.waiting_payloads.remove(&id);
                    self.forget_envelope_if_unused(&id);
                    info!("Forgot payload {id}: the spend of {} is final", spent.coin);
                    continue;
                }
                if waiting.looked_at.as_deref() == Some(tip.as_str()) {
                    continue;
                }
                if let Some(waiting) = self.waiting_payloads.get_mut(&id) {
                    waiting.looked_at = Some(tip.clone());
                }
                match self.node.coin(spent.coin).await {
                    Ok(Some(_)) => {}
                    Ok(None) => continue,
                    Err(error) => {
                        debug!("No answer on {} for a waiting payload: {error}", spent.coin);
                        self.looks_due = true;
                        return;
                    }
                }
            }
            let freed: u64 = held_losers
                .iter()
                .filter_map(|loser_id| self.held.get(loser_id))
                .map(|loser| loser.payload.size())
                .sum();
            if self
                .held
                .bytes()
                .saturating_sub(freed)
                .saturating_add(waiting.payload.payload.size())
                > self.held.max_bytes()
            {
                continue;
            }
            let fee = match self.judge(&waiting.payload.payload).await {
                Ok(fee) => fee,
                Err(Refused::NoVerdict(reason)) => {
                    debug!("No answer for waiting payload {id}: {reason}");
                    self.looks_due = true;
                    return;
                }
                Err(Refused::LostRace(reason)) => {
                    let coin = self.spent_coin(&waiting.payload.payload).await;
                    if let Some(waiting) = self.waiting_payloads.get_mut(&id)
                        && waiting.spent.is_none()
                    {
                        waiting.spent = coin.map(|coin| Spent {
                            coin,
                            ticks: self.chain.back().map_or(0, |entry| entry.ticks),
                            at: now,
                        });
                        waiting.looked_at = Some(tip.clone());
                    }
                    debug!("Waiting payload {id} lost a race: {reason}");
                    continue;
                }
                Err(refused) => {
                    self.waiting_payloads.remove(&id);
                    self.forget_envelope_if_unused(&id);
                    info!("Forgot waiting payload {id}: {refused}");
                    continue;
                }
            };
            let bar = self.bar(
                &waiting.payload.payload,
                waiting.payload.check_time,
                &template,
                waiting.payload.route,
            );
            if fee < bar {
                self.waiting_payloads.remove(&id);
                self.forget_envelope_if_unused(&id);
                info!("Forgot waiting payload {id}: fee {fee} sat is under the bar of {bar} sat");
                continue;
            }
            let Ok(held_losers) = self.beats_held(&waiting.payload.payload, commit) else {
                continue;
            };
            let freed: u64 = held_losers
                .iter()
                .filter_map(|loser_id| self.held.get(loser_id))
                .map(|loser| loser.payload.size())
                .sum();
            if self
                .held
                .bytes()
                .saturating_sub(freed)
                .saturating_add(waiting.payload.payload.size())
                > self.held.max_bytes()
            {
                continue;
            }
            let Some(waiting) = self.waiting_payloads.remove(&id) else {
                continue;
            };
            let dropped_losers = self.drop_held_losers(id, &held_losers);
            match self.held.hold(HeldPayload {
                fee,
                ..waiting.payload
            }) {
                Ok(_) => {
                    info!("Holding payload {id} after waiting");
                    if !dropped_losers.is_empty() {
                        self.after_removal(&dropped_losers).await;
                    }
                }
                Err(error) => {
                    self.forget_envelope_if_unused(&id);
                    info!("Forgot waiting payload {id}: {error}");
                    if !dropped_losers.is_empty() {
                        self.after_removal(&dropped_losers).await;
                    }
                }
            }
        }
        for id in self.unchecked.in_look_order() {
            let Some(unchecked) = self.unchecked.get(&id).cloned() else {
                continue;
            };
            let commit = (unchecked.route == Route::Envelope)
                .then(|| self.envelopes.get(&id).copied())
                .flatten();
            if self.beats_held(&unchecked.payload, commit).is_err()
                || self.beats_waiting(&unchecked.payload, commit).is_err()
                || self.waiting_payloads.contains(&id)
            {
                self.unchecked.remove(&id);
                self.forget_envelope_if_unused(&id);
                continue;
            }
            let payload_for_proof = unchecked.payload.clone();
            match self
                .first_look(unchecked.payload, unchecked.route, unchecked.seen)
                .await
            {
                Ok(checked) => {
                    self.unchecked.remove(&id);
                    if let Err(refused) = self.place(checked, commit).await {
                        self.forget_envelope_if_unused(&id);
                        info!("Forgot payload {id} after its check: {refused}");
                    }
                }
                Err(Refused::NoVerdict(reason)) => {
                    if let Some(unchecked) = self.unchecked.get_mut(&id) {
                        unchecked.tries += 1;
                    }
                    debug!("Still no verdict on payload {id}: {reason}");
                    self.looks_due = true;
                    return;
                }
                Err(refused) => {
                    self.unchecked.remove(&id);
                    self.forget_envelope_if_unused(&id);
                    if matches!(refused, Refused::LostRace(_)) {
                        self.prove_lost_race(&payload_for_proof).await;
                    }
                    info!("Payload {id} refused after waiting for a verdict: {refused}");
                }
            }
        }
    }

    /// The first of `payload`'s coins the node does not have unspent.
    async fn spent_coin(&self, payload: &Payload) -> Option<OutPoint> {
        for coin in payload.external_inputs() {
            if let Ok(None) = self.node.coin(coin).await {
                return Some(coin);
            }
        }
        None
    }

    /// Send the latest template with the held payloads in it, once a
    /// proposal of the whole block passes. A payload the template's own
    /// transactions conflict with is dropped; a payload that fails is found
    /// by checking each alone, and dropped. Returns false once the notifier
    /// has stopped.
    async fn fill_and_publish(&mut self) -> bool {
        for _ in 0..MAX_REFILLS {
            // A newer template came while the node checked: fill that one.
            if self.waiting.is_some() {
                return !self.stopped;
            }
            let Some(plain) = self.latest.clone() else {
                return true;
            };
            if self.held.is_empty() {
                return true;
            }
            let priority = self.held.by_priority();
            let Some(filled) = with_payloads(&plain, &priority, self.settings.room) else {
                return true;
            };
            if !filled.conflicting.is_empty() {
                let mut removed = Vec::new();
                for id in &filled.conflicting {
                    if let Some(payload) = self.held.remove(id) {
                        info!(
                            "Dropped held payload {id}: the node's template holds a public spend of its coins"
                        );
                        for coin in payload.payload.external_inputs() {
                            if let Some(public) = self.template_spender(coin) {
                                self.prove(&payload.payload, coin, Some(&public)).await;
                            }
                        }
                        let coin = self.spent_coin(&payload.payload).await;
                        self.wait(payload.clone(), coin);
                        removed.push(payload);
                    }
                }
                if !self.after_removal(&removed).await {
                    return false;
                }
                continue;
            }
            if filled.included.is_empty() {
                return true;
            }
            let key = (plain.previousblockhash.clone(), filled.included.clone());
            if self.checked.as_ref() != Some(&key) {
                match self.check_whole_block(&filled.template).await {
                    Verdict::Valid(_) => self.checked = Some(key),
                    Verdict::Invalid(reason) => {
                        warn!("A template with held payloads is invalid: {reason}");
                        if !self.drop_failing(&plain, &filled.included).await {
                            return true;
                        }
                        continue;
                    }
                    Verdict::NoVerdict(reason) => {
                        debug!("No verdict on a template with held payloads: {reason}");
                        return true;
                    }
                }
            }
            let still_latest = self
                .latest
                .as_ref()
                .is_some_and(|latest| Arc::ptr_eq(latest, &plain));
            if self.waiting.is_some() || !still_latest {
                return !self.stopped;
            }
            self.in_work.extend(filled.included.iter().copied());
            return self
                .output
                .send(NotifyCmd::SendToAll {
                    template: Arc::new(filled.template),
                })
                .await
                .is_ok();
        }
        true
    }

    /// Ask the node to check `block`. Every template the relay sends
    /// meanwhile is passed on plain at once, so miners never wait on a
    /// check; the newest is filled once the check ends.
    async fn propose(&mut self, block: &Block) -> Verdict {
        let node = Arc::clone(&self.node);
        let check = node.propose(block);
        tokio::pin!(check);
        loop {
            let Some(input) = self.input.as_mut() else {
                return check.await;
            };
            let command = tokio::select! {
                verdict = &mut check => return verdict,
                command = input.recv() => command,
            };
            match command {
                Some(command) => self.pass_on(command).await,
                None => {
                    self.input = None;
                    self.stopped = true;
                }
            }
        }
    }

    /// Pass on `command`, which came from the relay while a proposal ran.
    async fn pass_on(&mut self, command: NotifyCmd) {
        let sent = match command {
            NotifyCmd::SendToAll { template } => {
                self.waiting = Some(Arc::clone(&template));
                NotifyCmd::SendToAll { template }
            }
            NotifyCmd::Withdraw => {
                self.waiting = None;
                self.latest = None;
                self.in_work.clear();
                self.checked = None;
                NotifyCmd::Withdraw
            }
            other => other,
        };
        if self.output.send(sent).await.is_err() {
            self.stopped = true;
        }
    }

    /// A proposal of `template` as a whole, its coinbase claiming the
    /// template's whole coinbase value: the subsidy and every fee it lists.
    async fn check_whole_block(&mut self, template: &BlockTemplate) -> Verdict {
        let transactions = match template.decode_transactions() {
            Ok(transactions) => transactions,
            Err(error) => return Verdict::NoVerdict(error.to_string()),
        };
        match proposal_block(template, transactions, template.coinbasevalue) {
            Ok(block) => self.propose(&block).await,
            Err(error) => Verdict::NoVerdict(error.to_string()),
        }
    }

    /// Check each of `included` alone on `plain`'s parent and drop those
    /// the node finds invalid. Returns whether one was dropped.
    async fn drop_failing(&mut self, plain: &BlockTemplate, included: &[Txid]) -> bool {
        let mut removed = Vec::new();
        for id in included {
            let Some(held) = self
                .held
                .by_priority()
                .into_iter()
                .find(|held| held.payload.id() == *id)
            else {
                continue;
            };
            let claim = plain.subsidy().saturating_add(held.fee);
            let Ok(block) = proposal_block(plain, held.payload.transactions().to_vec(), claim)
            else {
                continue;
            };
            if let Verdict::Invalid(reason) = self.propose(&block).await
                && let Some(payload) = self.held.remove(id)
            {
                info!("Dropped held payload {id}: {reason}");
                removed.push(payload);
            }
        }
        let dropped_one = !removed.is_empty();
        self.after_removal(&removed).await;
        dropped_one
    }
}

/// How long the block of a template whose `mintime` is `mintime` takes on
/// `network`. `mintime` is the parent's median time past plus one, which
/// sets the block's interval (CHIP-2025-03), so a switch set by time, such
/// as mainnet's, counts before any block is pinned to it.
fn block_interval(network: BitcoinCashNetwork, mintime: u32) -> Duration {
    let median_time_past = i64::from(mintime) - 1;
    let ticks = TickSchedule::for_network(network).interval_reached(median_time_past);
    Duration::from_secs(u64::try_from(ticks).unwrap_or(600).max(1))
}

/// Run the service between `input`, the relay's templates, and `output`,
/// the notifier, taking `commands` from its handles and sending
/// double-spend proofs to `proofs`, until the relay or the notifier stops.
pub async fn run_out_of_band(
    node: Arc<dyn OutOfBandNode>,
    settings: OutOfBandSettings,
    input: NotifyReceiver,
    output: NotifySender,
    mut commands: mpsc::Receiver<OutOfBandCmd>,
    proofs: Option<mpsc::Sender<DoubleSpendProof>>,
) {
    /// What the service's loop waits for.
    enum Event {
        Template(Option<NotifyCmd>),
        Command(Option<OutOfBandCmd>),
    }

    let mut service = OutOfBand::new(node, settings, output);
    service.input = Some(input);
    if let Some(proofs) = proofs {
        service.send_proofs_to(proofs);
    }
    let mut taking_commands = true;
    loop {
        if service.stopped {
            return;
        }
        if let Some(template) = service.waiting.take() {
            if !service.on_template(template, true).await {
                return;
            }
            continue;
        }
        let Some(input) = service.input.as_mut() else {
            return;
        };
        let event = tokio::select! {
            command = input.recv() => Event::Template(command),
            command = commands.recv(), if taking_commands => Event::Command(command),
        };
        let listening = match event {
            Event::Template(Some(command)) => service.on_template_command(command).await,
            Event::Template(None) => false,
            Event::Command(Some(command)) => service.on_command(command).await,
            Event::Command(None) => {
                taking_commands = false;
                true
            }
        };
        if !listening {
            return;
        }
    }
}

#[cfg(test)]
mod tests;
