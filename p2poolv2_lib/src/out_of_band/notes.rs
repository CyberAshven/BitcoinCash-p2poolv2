// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Trading payloads with the pool: the task that hears of them from other
//! nodes, has the service check them, and tells other nodes about the ones
//! it took.
//!
//! A payload travels in two ways. A *note* ([`SignedClaim`]) announces one
//! with a ticket that proves a share key: the key must have found shares in
//! the last week ([`ShareWork`]), and what it costs this node for nothing is
//! counted against that work. The ticket is a message signature over a line
//! naming the claim, by the miner's wallet or the node's dedicated relayer
//! key, so a node can send without a miner key. An
//! *envelope*'s commit in the newest block announces one by paying for it on
//! chain. Either way a node offers its peers only what its own service took,
//! so a payload that fails stops at the first node, and each peer answers for
//! what it announces.
//!
//! A note tells the pool which key sent a payload. An operator who would
//! rather not tell has another miner announce it ([`Announce::Private`]),
//! against a request the miner's wallet signed and with a note signed by the
//! relayer's dedicated key ([`Announce::With`] carries either ticket). Anyone
//! can do the same without a share key by paying that miner in the payload
//! itself ([`Announce::Paid`]). Both work without a node too, on that miner's
//! public page ([`Announce::Visitor`]): whoever mines signs a line of text in
//! the wallet that holds the share key ([`Voucher`]).
//!
//! The rules are in [`book`], which does no I/O. This module is the way in
//! ([`NotesHandle`]) and the loop around it ([`NotesTask`]).

use crate::node::SwarmSend;
use crate::node::messages::Message;
use crate::node::messages::out_of_band::OutOfBandMessage;
use crate::out_of_band::bar::PoolBar;
use crate::out_of_band::note::{KeyHash, SignedClaim};
use crate::out_of_band::notes::book::{Action, NoteBook, NotesSettings};
use crate::out_of_band::offer::Price;
use crate::out_of_band::payload::Payload;
use crate::out_of_band::service::{Accepted, News, OutOfBandHandle, Quote, Refused, Settled, Tip};
use crate::out_of_band::shelf::Shelf;
use crate::out_of_band::voucher::Voucher;
use crate::out_of_band::work::ShareWork;
use crate::shares::bch_trade::TradeKey;
#[cfg(test)]
#[mockall_double::double]
use crate::shares::chain::chain_store_handle::ChainStoreHandle;
#[cfg(not(test))]
use crate::shares::chain::chain_store_handle::ChainStoreHandle;
use crate::store::mined_payload::MinedPayload;
use bitcoin::{BlockHash, CompactTarget, Txid};
use libp2p::PeerId;
use serde::Serialize;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tokio::time::{Instant, MissedTickBehavior};
use tracing::{debug, warn};

pub mod book;

/// Messages of peers waiting to be read. More are dropped: a note comes
/// again with the next answer to `GetNotes`.
const MESSAGE_CAPACITY: usize = 64;

/// Answers waiting to be read: room for one from every peer, as each is
/// asked for its notes at once when this node is ready. Only what this node
/// asked for comes this way.
const ANSWER_CAPACITY: usize = 256;

/// Submissions and status requests waiting.
const COMMAND_CAPACITY: usize = 64;

/// How often late peers are looked for.
const TICK: Duration = Duration::from_secs(1);

/// How often the share chain's new work is counted.
const WORK_EVERY: Duration = Duration::from_secs(30);

/// How a payload handed to this node is announced: by its operator, but for
/// [`Announce::Visitor`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Announce {
    /// With a note signed by this node's dedicated relayer key, for a node
    /// configured to relay for others; the dashboard uses [`Announce::With`]
    /// with the miner's wallet-signed ticket instead.
    Fast,
    /// With a note signed elsewhere, or by another miner against a request
    /// signed elsewhere, as the claim's purpose says.
    With(SignedClaim),
    /// It came in an envelope, whose commit announces it.
    Envelope,
    /// By another miner, against a request signed by this node's dedicated
    /// relayer key. This node does not hold it, and the pool does not learn
    /// who sent it. The dashboard sends a wallet-signed request through
    /// [`Announce::With`] instead.
    Private,
    /// By another miner that the payload pays.
    Paid,
    /// A visitor of this node's public page handed it in. It is checked only
    /// when something answers for that: a commit in the newest block that names
    /// it, which announces it, the work of the share key that signed the
    /// voucher, or what it pays this node, which announces it with its own
    /// share key for either.
    Visitor(Option<Voucher>),
}

/// What became of a payload handed to this node to be announced.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Submitted {
    /// How the service took it.
    #[serde(flatten)]
    pub accepted: Accepted,
    /// Why the pool was not told of it; it is held on this node alone.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_announced: Option<String>,
}

impl Submitted {
    /// The pool was told of the payload the service took as `accepted`.
    fn announced(accepted: Accepted) -> Self {
        Self {
            accepted,
            not_announced: None,
        }
    }
}

/// The notes a node trades with its peers, for the API and the dashboard.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct NotesStatus {
    /// Peers that take these messages.
    pub peers: usize,
    /// Payloads waiting to be fetched.
    pub queued: usize,
    /// Payloads being fetched or checked.
    pub under_way: usize,
    /// Payloads offered to the pool.
    pub live: usize,
    /// The height of the next block; 0 until this node has a template.
    pub next_height: u32,
    /// Whether this node has counted the shares of the last week. Until then
    /// no key has any work.
    pub work_counted: bool,
    /// The dedicated relayer key this node announces for others with; none
    /// without one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relayer_key: Option<KeyStatus>,
    /// The peers that would announce a payload for others now, most work
    /// first.
    pub relayers: Vec<RelayerStatus>,
    /// The payloads this node has other miners announce.
    pub sent_through_relayers: Vec<ErrandStatus>,
    /// What this node announces for others; none when it does not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relaying: Option<RelayingStatus>,
    /// What a payload must pay in the next block; none until this node has a
    /// template.
    #[serde(skip)]
    pub pool_bar: Option<PoolBar>,
}

/// A peer that announces payloads for others with its dedicated relayer key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RelayerStatus {
    /// The key's hash, in hex.
    pub key_hash: String,
    /// The weak shares' worth of work it did in the last week.
    pub worth: u64,
    /// Whether it does so for free, for a miner with work.
    pub swaps: bool,
    /// What it asks of anyone else, in satoshis; none if it does not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price_sats: Option<u64>,
    /// The address a payload pays that to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    /// Both as the peer offered them, to see whether a payload pays it.
    #[serde(skip)]
    pub price: Option<Price>,
}

/// A payload this node has another miner announce.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ErrandStatus {
    /// The payload's id.
    pub id: Txid,
    /// Its size in bytes.
    pub size: u64,
    /// Its fee in satoshis, once it is known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fee: Option<u64>,
    /// How far it has come.
    #[serde(flatten)]
    pub state: ErrandState,
    /// The key hashes of the miners that know of it, in hex.
    pub told: Vec<String>,
}

/// How far a payload that another miner is to announce has come.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ErrandState {
    /// The node works out what it pays.
    Quoting,
    /// No miner that would announce it is connected, or it waits for the next
    /// block.
    Waiting,
    /// This miner was asked.
    Asked { relayer: String },
    /// The pool has it, by a note that ends at this height.
    Announced { expiry: u32 },
    /// It came to nothing.
    Stopped { reason: String },
}

/// What this node announces for others with its dedicated relayer key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RelayingStatus {
    /// Whether it does so for free, for a miner with work.
    pub swaps: bool,
    /// What it asks of anyone else, in satoshis; none if it does not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price_sats: Option<u64>,
    /// The address a payload pays that to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    /// How many more payloads it takes on now.
    pub room: u64,
    /// How many of those may be ones that pay it.
    pub paid_room: u64,
    /// Payloads under way or offered to the pool for others.
    pub under_way: u64,
    /// Notes for others it lost in the last week.
    pub lost: u64,
    /// The payloads that paid it and were mined, since it started.
    pub paid_mined: u64,
    /// What those paid, in satoshis.
    pub income_sats: u64,
}

/// What a share key may announce, as this node counts it. Each node counts
/// for itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct KeyStatus {
    /// The key's hash, in hex: the owner of the shares it found.
    pub key_hash: String,
    /// The weak shares' worth of work it did in the last week.
    pub worth: u64,
    /// Notes it lost in the last week.
    pub lost: u64,
    /// Notes it may still lose before its notes are ignored.
    pub allowance_left: u64,
    /// How long a false claim still pauses it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paused_seconds: Option<u64>,
}

/// A peer that takes these messages came or went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PeerChange {
    Joined {
        peer: PeerId,
        /// Whether this node dialed it.
        is_dialed: bool,
    },
    Left(PeerId),
}

/// What the API asks.
#[derive(Debug)]
enum NotesCmd {
    Submit {
        payload: Payload,
        announce: Box<Announce>,
        reply: oneshot::Sender<Result<Submitted, Refused>>,
    },
    Look {
        id: Txid,
        reply: oneshot::Sender<Option<Result<Submitted, Refused>>>,
    },
    Status(oneshot::Sender<NotesStatus>),
    /// The weak shares' worth of work for each key asked of.
    Worth {
        keys: Vec<KeyHash>,
        reply: oneshot::Sender<Vec<u64>>,
    },
}

/// The way in for the peers' messages and the payloads handed to this node.
#[derive(Debug, Clone)]
pub struct NotesHandle {
    /// Genesis share hash of the share chain this handle serves.
    genesis: BlockHash,
    /// Unbounded, since a peer whose going is missed would be asked for
    /// good: at most two for each connection.
    changes: mpsc::UnboundedSender<PeerChange>,
    messages: mpsc::Sender<(PeerId, OutOfBandMessage)>,
    answers: mpsc::Sender<(PeerId, OutOfBandMessage)>,
    commands: mpsc::Sender<NotesCmd>,
    shelf: Shelf,
}

impl NotesHandle {
    /// The genesis share hash of the share chain this handle serves.
    pub fn genesis(&self) -> BlockHash {
        self.genesis
    }

    /// `peer` takes these messages from now on. This node dialed it if
    /// `is_dialed`.
    pub fn peer_joined(&self, peer: PeerId, is_dialed: bool) {
        let _ = self.changes.send(PeerChange::Joined { peer, is_dialed });
    }

    /// `peer` has gone.
    pub fn peer_left(&self, peer: PeerId) {
        let _ = self.changes.send(PeerChange::Left(peer));
    }

    /// The response to `request`, which `peer` sent. What asks for something
    /// is answered from the shelf at once, never waiting on a check; what
    /// tells something is passed on to the task.
    pub fn answer(&self, peer: PeerId, request: OutOfBandMessage) -> Message {
        if let Some(answer) = self.shelf.answer(&peer, &request) {
            return Message::OutOfBand(answer);
        }
        match request {
            told @ (OutOfBandMessage::Notes(_)
            | OutOfBandMessage::Inventory(_)
            | OutOfBandMessage::Offer(_)
            | OutOfBandMessage::Swap(_)
            | OutOfBandMessage::Relay(_)
            | OutOfBandMessage::Declined(_)) => {
                if let Err(error) = self.messages.try_send((peer, told)) {
                    debug!("Out-of-band message from {peer} dropped: {error}");
                    let (mpsc::error::TrySendError::Full((_, told))
                    | mpsc::error::TrySendError::Closed((_, told))) = error;
                    // One that asks for something is declined.
                    return told.answer_without_service();
                }
            }
            // Answered above, or answers to nothing this node asked.
            OutOfBandMessage::GetNotes
            | OutOfBandMessage::GetPayload { .. }
            | OutOfBandMessage::Payload(_)
            | OutOfBandMessage::NotFound(_) => {}
        }
        Message::Ack
    }

    /// `peer` answered a request of this node with `response`.
    pub fn answered(&self, peer: PeerId, response: OutOfBandMessage) {
        if let Err(error) = self.answers.try_send((peer, response)) {
            debug!("Out-of-band answer from {peer} dropped: {error}");
        }
    }

    /// Check and hold `raw`, one serialized transaction each, parent first,
    /// and tell the pool of it.
    pub async fn submit(
        &self,
        raw: Vec<Vec<u8>>,
        announce: Announce,
    ) -> Result<Submitted, Refused> {
        let payload = Payload::from_raw(&raw)?;
        let (reply, answer) = oneshot::channel();
        self.commands
            .send(NotesCmd::Submit {
                payload,
                announce: Box::new(announce),
                reply,
            })
            .await
            .map_err(|_| Refused::stopped())?;
        answer.await.map_err(|_| Refused::stopped())?
    }

    /// What this node can say of the payload `id`: that the pool has it, that
    /// it has no verdict yet, or why it was given up. `None` when it knows
    /// nothing of it.
    pub async fn look(&self, id: Txid) -> Option<Result<Submitted, Refused>> {
        let (reply, answer) = oneshot::channel();
        let look = NotesCmd::Look { id, reply };
        if self.commands.send(look).await.is_err() {
            return Some(Err(Refused::stopped()));
        }
        answer
            .await
            .unwrap_or_else(|_| Some(Err(Refused::stopped())))
    }

    /// What is traded with the pool; `None` once the task has stopped.
    pub async fn status(&self) -> Option<NotesStatus> {
        let (reply, answer) = oneshot::channel();
        self.commands.send(NotesCmd::Status(reply)).await.ok()?;
        answer.await.ok()
    }

    /// The work each of `keys` did in the share chain's last week, in the
    /// order asked; `None` once the task has stopped.
    pub async fn worth(&self, keys: &[KeyHash]) -> Option<Vec<u64>> {
        let (reply, answer) = oneshot::channel();
        self.commands
            .send(NotesCmd::Worth {
                keys: keys.to_vec(),
                reply,
            })
            .await
            .ok()?;
        answer.await.ok()
    }
}

/// The task that trades notes with the pool, ready to run.
pub struct NotesTask {
    book: NoteBook,
    /// The share chain's easiest target, for counting work.
    ceiling: CompactTarget,
    changes: mpsc::UnboundedReceiver<PeerChange>,
    messages: mpsc::Receiver<(PeerId, OutOfBandMessage)>,
    answers: mpsc::Receiver<(PeerId, OutOfBandMessage)>,
    commands: mpsc::Receiver<NotesCmd>,
    settled: mpsc::UnboundedReceiver<Settled>,
    tip: watch::Receiver<Option<Tip>>,
    /// What blocks mined, for the store, until [`NotesTask::run`] takes it.
    mined: Option<mpsc::UnboundedReceiver<MinedPayload>>,
    service: OutOfBandHandle,
}

/// The out-of-band part of a pool node: the way in, and the task the node
/// runs once it has a swarm to send with.
pub struct NotesNetwork {
    pub handle: NotesHandle,
    pub task: NotesTask,
}

impl NotesNetwork {
    /// The notes of the service behind `service`, on a share chain whose
    /// easiest target is `ceiling`, signing this node's own with `key`.
    /// Returns them with what the service tells its news to.
    pub fn new(
        service: OutOfBandHandle,
        settings: NotesSettings,
        ceiling: CompactTarget,
        key: Option<TradeKey>,
    ) -> (Self, News) {
        let (changes, changes_rx) = mpsc::unbounded_channel();
        let (messages, messages_rx) = mpsc::channel(MESSAGE_CAPACITY);
        let (answers, answers_rx) = mpsc::channel(ANSWER_CAPACITY);
        let (commands, commands_rx) = mpsc::channel(COMMAND_CAPACITY);
        let (settled, settled_rx) = mpsc::unbounded_channel();
        let (tip, tip_rx) = watch::channel(None);
        let (mined, mined_rx) = mpsc::unbounded_channel();
        let shelf = Shelf::default();
        let genesis = settings.genesis;
        let network = Self {
            handle: NotesHandle {
                genesis,
                changes,
                messages,
                answers,
                commands,
                shelf: shelf.clone(),
            },
            task: NotesTask {
                book: NoteBook::new(settings, key, shelf, ShareWork::new(ceiling)),
                ceiling,
                changes: changes_rx,
                messages: messages_rx,
                answers: answers_rx,
                commands: commands_rx,
                settled: settled_rx,
                tip: tip_rx,
                mined: Some(mined_rx),
                service,
            },
        };
        let news = News {
            settled,
            tip,
            mined,
        };
        (network, news)
    }
}

impl NotesTask {
    /// Trade notes with the peers `swarm` sends to, which know this node as
    /// `own_peer`, counting the work of the shares on `chain`, until the
    /// service or the node stops. What blocks mined of the payloads held here
    /// is kept in the store of `chain`.
    pub async fn run<C: Send + 'static>(
        mut self,
        swarm: mpsc::Sender<SwarmSend<C>>,
        chain: ChainStoreHandle,
        own_peer: PeerId,
    ) {
        self.book.set_peer_id(own_peer);
        if let Some(mined) = self.mined.take() {
            tokio::spawn(keep_mined(chain.clone(), mined));
        }
        let (work, work_rx) = watch::channel(ShareWork::new(self.ceiling));
        let counting = tokio::spawn(count_work(chain, work));
        self.trade(swarm, work_rx).await;
        counting.abort();
    }

    /// The loop, with the week's work coming from `work`.
    async fn trade<C>(
        mut self,
        swarm: mpsc::Sender<SwarmSend<C>>,
        mut work: watch::Receiver<ShareWork>,
    ) {
        /// What the loop waits for.
        enum Event {
            Peers(PeerChange),
            Tip,
            Work,
            Settled(Settled),
            Message(PeerId, OutOfBandMessage),
            Command(NotesCmd),
            Quoted(Txid, Result<Quote, Refused>),
            Tick,
        }

        // What payloads for other miners pay, worked out beside the loop.
        let mut quotes: JoinSet<(Txid, Result<Quote, Refused>)> = JoinSet::new();
        let mut tick = tokio::time::interval(TICK);
        tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            // The outcome of what is under way first, then what is new.
            let event = tokio::select! {
                biased;
                Some(change) = self.changes.recv() => Event::Peers(change),
                Ok(()) = self.tip.changed() => Event::Tip,
                settled = self.settled.recv() => match settled {
                    Some(settled) => Event::Settled(settled),
                    // The service has stopped.
                    None => return,
                },
                Some((peer, answer)) = self.answers.recv() => Event::Message(peer, answer),
                Some(Ok((id, quoted))) = quotes.join_next() => Event::Quoted(id, quoted),
                Some(command) = self.commands.recv() => Event::Command(command),
                _ = tick.tick() => Event::Tick,
                Ok(()) = work.changed() => Event::Work,
                Some((peer, told)) = self.messages.recv() => Event::Message(peer, told),
            };
            let now = Instant::now();
            match event {
                Event::Peers(PeerChange::Joined { peer, is_dialed }) => {
                    self.book.on_peer_joined(peer, is_dialed, now);
                }
                Event::Peers(PeerChange::Left(peer)) => self.book.on_peer_left(peer, now),
                Event::Tip => {
                    let tip = self.tip.borrow_and_update().clone();
                    self.book.on_tip(tip, now);
                }
                Event::Work => {
                    let work = work.borrow_and_update().clone();
                    self.book.on_work(work, now);
                }
                Event::Settled(settled) => self.book.on_settled(settled, now),
                Event::Message(peer, message) => self.book.on_message(peer, message, now),
                Event::Quoted(id, quoted) => self.book.on_quote(id, quoted, now),
                Event::Command(NotesCmd::Submit {
                    payload,
                    announce,
                    reply,
                }) => self.book.on_submission(payload, *announce, reply, now),
                Event::Command(NotesCmd::Look { id, reply }) => {
                    let _ = reply.send(self.book.look(&id));
                }
                Event::Command(NotesCmd::Status(reply)) => {
                    let _ = reply.send(self.book.status(now));
                }
                Event::Command(NotesCmd::Worth { keys, reply }) => {
                    let _ = reply.send(self.book.worth(&keys));
                }
                Event::Tick => {
                    if swarm.is_closed() {
                        return;
                    }
                }
            }
            self.book.advance(now);
            for action in self.book.take_actions() {
                let done = match action {
                    Action::Send(peer, message) => swarm
                        .send(SwarmSend::RequestConnected(
                            peer,
                            Message::OutOfBand(message),
                        ))
                        .await
                        .is_ok(),
                    Action::Check {
                        payload,
                        route,
                        claim,
                        is_for_pool,
                        after,
                    } => {
                        let service = self.service.clone();
                        let check = async move {
                            service
                                .submit_for_news(payload, route, claim, is_for_pool)
                                .await
                        };
                        if after.is_zero() {
                            check.await
                        } else {
                            // The loop finds out itself when the service stops.
                            tokio::spawn(async move {
                                tokio::time::sleep(after).await;
                                check.await
                            });
                            true
                        }
                    }
                    Action::Quote(payload) => {
                        let service = self.service.clone();
                        quotes.spawn(async move { (payload.id(), service.quote(payload).await) });
                        true
                    }
                };
                if !done {
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
impl NotesTask {
    /// The peers that came (`true`) and went since the last call.
    pub(crate) fn peer_changes(&mut self) -> Vec<(PeerId, bool)> {
        let mut changes = Vec::new();
        while let Ok(change) = self.changes.try_recv() {
            changes.push(match change {
                PeerChange::Joined { peer, .. } => (peer, true),
                PeerChange::Left(peer) => (peer, false),
            });
        }
        changes
    }

    /// The answers that came since the last call.
    pub(crate) fn answers(&mut self) -> Vec<(PeerId, OutOfBandMessage)> {
        std::iter::from_fn(|| self.answers.try_recv().ok()).collect()
    }

    /// What peers told since the last call.
    pub(crate) fn messages(&mut self) -> Vec<(PeerId, OutOfBandMessage)> {
        std::iter::from_fn(|| self.messages.try_recv().ok()).collect()
    }
}

/// Keep in the store of `chain` every payload `mined` tells of, for what the
/// pool earned, until the service stops.
async fn keep_mined(chain: ChainStoreHandle, mut mined: mpsc::UnboundedReceiver<MinedPayload>) {
    while let Some(payload) = mined.recv().await {
        let id = payload.id;
        if let Err(error) = chain.record_mined_payload(payload).await {
            warn!("Cannot keep that payload {id} was mined: {error}");
        }
    }
}

/// Count each share key's work as `chain` grows, while it is current, and
/// tell `work`.
async fn count_work(chain: ChainStoreHandle, work: watch::Sender<ShareWork>) {
    let mut every = tokio::time::interval(WORK_EVERY);
    every.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        every.tick().await;
        if work.is_closed() {
            return;
        }
        if !chain.is_current() {
            continue;
        }
        let mut counted = work.borrow().clone();
        let chain = chain.clone();
        // The first count reads a week of share headers.
        let count = tokio::task::spawn_blocking(move || counted.refresh(&chain).map(|()| counted));
        match count.await {
            Ok(Ok(counted)) => {
                work.send_replace(counted);
            }
            Ok(Err(error)) => warn!("Cannot count the last week's share work: {error}"),
            Err(error) => warn!("Counting the last week's share work failed: {error}"),
        }
    }
}

#[cfg(test)]
mod tests;
