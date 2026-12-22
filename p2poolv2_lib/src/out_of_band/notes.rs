// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Trading payloads with the pool: the task that hears of them from other
//! nodes, has the service check them, and tells other nodes about the ones
//! it took.
//!
//! A payload travels in two ways. A *note* ([`SignedClaim`]) announces one
//! with a share key's signature: the key must have found shares in the last
//! week ([`ShareWork`]), and what it costs this node for nothing is counted
//! against that work. An *envelope*'s commit in the newest block announces
//! one by paying for it on chain. Either way a node offers its peers only
//! what its own service took, so a payload that fails stops at the first
//! node, and each peer answers for what it announces.
//!
//! The rules are in [`book`], which does no I/O. This module is the way in
//! ([`NotesHandle`]) and the loop around it ([`NotesTask`]).

use crate::node::SwarmSend;
use crate::node::messages::Message;
use crate::node::messages::out_of_band::{MAX_NOTES_PER_MESSAGE, OutOfBandMessage};
use crate::out_of_band::note::SignedClaim;
use crate::out_of_band::notes::book::{Action, NoteBook, NotesSettings};
use crate::out_of_band::payload::Payload;
use crate::out_of_band::service::{Accepted, News, OutOfBandHandle, Refused, Settled, Tip};
use crate::out_of_band::shelf::Shelf;
use crate::out_of_band::work::ShareWork;
use crate::shares::bch_trade::TradeKey;
#[cfg(test)]
#[mockall_double::double]
use crate::shares::chain::chain_store_handle::ChainStoreHandle;
#[cfg(not(test))]
use crate::shares::chain::chain_store_handle::ChainStoreHandle;
use bitcoin::CompactTarget;
use libp2p::PeerId;
use serde::Serialize;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, watch};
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

/// The operator's submissions and status requests waiting.
const COMMAND_CAPACITY: usize = 64;

/// How often late peers are looked for.
const TICK: Duration = Duration::from_secs(1);

/// How often the share chain's new work is counted.
const WORK_EVERY: Duration = Duration::from_secs(30);

/// How a payload of the operator's is announced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Announce {
    /// With a note signed by this node's own share key.
    Fast,
    /// With a note signed elsewhere.
    With(SignedClaim),
    /// It came in an envelope, whose commit announces it.
    Envelope,
}

/// What became of a payload the operator sent to be announced.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Submitted {
    /// How the service took it.
    #[serde(flatten)]
    pub accepted: Accepted,
    /// Why the pool was not told of it; it is held on this node alone.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_announced: Option<String>,
}

/// The notes a node trades with its peers, for the API and the dashboard.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct NotesStatus {
    /// Peers that take these messages.
    pub peers: usize,
    /// Payloads waiting to be fetched.
    pub queued: usize,
    /// Payloads being fetched or checked.
    pub under_way: usize,
    /// Payloads offered to the pool.
    pub live: usize,
    /// The share key this node signs its own notes with; none without one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub own_key: Option<KeyStatus>,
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
    Joined(PeerId),
    Left(PeerId),
}

/// What the operator asks.
#[derive(Debug)]
enum NotesCmd {
    Submit {
        payload: Payload,
        announce: Box<Announce>,
        reply: oneshot::Sender<Result<Submitted, Refused>>,
    },
    Status(oneshot::Sender<NotesStatus>),
}

/// The way in for the peers' messages and the operator's payloads.
#[derive(Debug, Clone)]
pub struct NotesHandle {
    /// Unbounded, since a peer whose going is missed would be asked for
    /// good: at most two for each connection.
    changes: mpsc::UnboundedSender<PeerChange>,
    messages: mpsc::Sender<(PeerId, OutOfBandMessage)>,
    answers: mpsc::Sender<(PeerId, OutOfBandMessage)>,
    commands: mpsc::Sender<NotesCmd>,
    shelf: Shelf,
}

impl NotesHandle {
    /// `peer` takes these messages from now on.
    pub fn peer_joined(&self, peer: PeerId) {
        let _ = self.changes.send(PeerChange::Joined(peer));
    }

    /// `peer` has gone.
    pub fn peer_left(&self, peer: PeerId) {
        let _ = self.changes.send(PeerChange::Left(peer));
    }

    /// The response to `request`, which `peer` sent. What asks for something
    /// is answered from the shelf at once, never waiting on a check; what
    /// tells something is passed on to the task.
    pub fn answer(&self, peer: PeerId, request: OutOfBandMessage) -> Message {
        match request {
            OutOfBandMessage::GetNotes => Message::OutOfBand(OutOfBandMessage::Notes(
                self.shelf.notes(MAX_NOTES_PER_MESSAGE),
            )),
            OutOfBandMessage::GetPayload { id, offset } => {
                Message::OutOfBand(match self.shelf.chunk(&id, offset) {
                    Some(chunk) => OutOfBandMessage::Payload(chunk),
                    None => OutOfBandMessage::NotFound(id),
                })
            }
            told @ (OutOfBandMessage::Notes(_) | OutOfBandMessage::Inventory(_)) => {
                if let Err(error) = self.messages.try_send((peer, told)) {
                    debug!("Out-of-band notes from {peer} dropped: {error}");
                }
                Message::Ack
            }
            // Answers to nothing this node asked.
            OutOfBandMessage::Payload(_) | OutOfBandMessage::NotFound(_) => Message::Ack,
        }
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
        let payload =
            Payload::from_raw(&raw).map_err(|error| Refused::NotAPayload(error.to_string()))?;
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

    /// What is traded with the pool; `None` once the task has stopped.
    pub async fn status(&self) -> Option<NotesStatus> {
        let (reply, answer) = oneshot::channel();
        self.commands.send(NotesCmd::Status(reply)).await.ok()?;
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
        let shelf = Shelf::default();
        let network = Self {
            handle: NotesHandle {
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
                service,
            },
        };
        (network, News { settled, tip })
    }
}

impl NotesTask {
    /// Trade notes with the peers `swarm` sends to, counting the work of
    /// the shares on `chain`, until the service or the node stops.
    pub async fn run<C: Send + 'static>(
        self,
        swarm: mpsc::Sender<SwarmSend<C>>,
        chain: ChainStoreHandle,
    ) {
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
            Tick,
        }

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
                Some(command) = self.commands.recv() => Event::Command(command),
                _ = tick.tick() => Event::Tick,
                Ok(()) = work.changed() => Event::Work,
                Some((peer, told)) = self.messages.recv() => Event::Message(peer, told),
            };
            let now = Instant::now();
            match event {
                Event::Peers(PeerChange::Joined(peer)) => self.book.on_peer_joined(peer, now),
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
                Event::Command(NotesCmd::Submit {
                    payload,
                    announce,
                    reply,
                }) => self.book.on_submission(payload, *announce, reply, now),
                Event::Command(NotesCmd::Status(reply)) => {
                    let _ = reply.send(self.book.status(now));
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
                    } => self.service.submit_for_news(payload, route, claim).await,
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
                PeerChange::Joined(peer) => (peer, true),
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
