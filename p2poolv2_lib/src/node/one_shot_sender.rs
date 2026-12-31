// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Brings one out-of-band payload to a few pool nodes and is gone
//! (`docs/out-of-band/`).
//!
//! It is no pool node: it listens on nothing, takes part in no Kademlia or
//! Identify, and meets every node under a peer id made for that one visit.
//! Through Tor's SOCKS5 port each visit also has a circuit of its own
//! ([`crate::stratum::sv2::socks5`]), so what a pool node sees of it is the
//! payload and nothing that leads to who sent it.
//!
//! A visit goes as between two pool nodes: both sides send a `Handshake`,
//! the sender says what it brings, and the node asks for the bytes with
//! `GetPayload` until it has them all. When the node is to announce the
//! payload with a key of its own, the sender stays until it has.

use super::behaviour::request_response::{
    RequestResponseBehaviour, network_prologue, substream_negotiation,
};
use super::behaviour::request_response_behaviour;
use super::dns_seeds::{dns_seeds_for_bitcoin_cash, spawn_dns_seed_dials};
use super::messages::out_of_band::OutOfBandMessage;
use super::messages::{
    BCH_MESSAGE_VERSION, BCH_MIN_MESSAGE_VERSION, HandshakeData, Message,
    OUT_OF_BAND_MESSAGE_VERSION,
};
use super::nostr_seeds::for_visitor;
use super::onion::{OnionProxy, OnionTransport};
use super::{SwarmSend, dns_or_tcp_transport, secured};
use crate::config::{BitcoinCashNetwork, Chain};
use crate::out_of_band::note::{Claim, Purpose, SignedClaim};
use crate::out_of_band::offer::SignedOffer;
use crate::out_of_band::shelf::Shelf;
use bitcoin::{BlockHash, Txid};
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use libp2p::core::transport::Transport;
use libp2p::dns::tokio::Transport as DnsTransport;
use libp2p::identity::Keypair;
use libp2p::request_response;
use libp2p::swarm::SwarmEvent;
use libp2p::tcp::Config as TcpConfig;
use libp2p::tcp::tokio::Transport as TcpTransport;
use libp2p::{Multiaddr, PeerId, Swarm, SwarmBuilder};
use std::collections::HashSet;
use std::error::Error;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::{Instant, timeout, timeout_at};
use tracing::debug;

/// How long the sender waits for what has to come next.
#[derive(Debug, Clone, Copy)]
pub struct Patience {
    /// Until a pool node is reached and has sent its handshake. An onion
    /// service takes up to half a minute to reach.
    pub greeting: Duration,
    /// Until it asks for bytes, the first or the next ones. A node fetches
    /// a few payloads at a time, the best paid first.
    pub request: Duration,
    /// Until it announces a payload whose bytes it has, when it was asked
    /// to: it checks the payload first, and others may come before it.
    pub announce: Duration,
    /// Until it tells a node once more of an envelope's payload that the node
    /// has not asked for: a node forgets an id that the commits of its next
    /// block do not name, and the envelope may come in a later one.
    pub reminder: Duration,
    /// For everything, however many nodes there are to try.
    pub delivery: Duration,
}

impl Default for Patience {
    fn default() -> Self {
        Self {
            greeting: Duration::from_secs(60),
            request: Duration::from_secs(60),
            announce: Duration::from_secs(300),
            reminder: Duration::from_secs(10),
            delivery: Duration::from_secs(300),
        }
    }
}

/// Nodes told of an envelope's payload at one time. Whether one of them will
/// ask for it shows only after the block with its commit, and the bytes are
/// late after the next.
const ENVELOPE_VISITS: usize = 16;

/// How long a connection has to close once the last byte is sent.
const CLOSING: Duration = Duration::from_secs(5);

/// A payload to bring, and what to say of it.
#[derive(Debug, Clone)]
pub struct Parcel {
    id: Txid,
    /// What it says once a node has greeted it.
    opening: OutOfBandMessage,
    /// Whether the node is to announce the payload with a key of its own.
    is_request: bool,
    /// Offers the payload alone, with no note, so a node that asks for
    /// notes is told of none twice.
    shelf: Shelf,
}

impl Parcel {
    /// `bytes`, the payload that `note` announces.
    pub fn with_note(bytes: Vec<u8>, note: SignedClaim) -> Self {
        Self::new(
            note.claim.id,
            bytes,
            OutOfBandMessage::Notes(vec![note.clone()]),
        )
    }

    /// `bytes`, the payload `id`, which the commit of an envelope names.
    pub fn of_envelope(id: Txid, bytes: Vec<u8>) -> Self {
        Self::new(id, bytes, OutOfBandMessage::Inventory(vec![id]))
    }

    /// `bytes`, the payload a node is to announce with its own key, against
    /// a `request` that a share key with work signed.
    pub fn with_request(bytes: Vec<u8>, request: SignedClaim) -> Self {
        Self {
            is_request: true,
            ..Self::new(request.claim.id, bytes, OutOfBandMessage::Swap(request))
        }
    }

    /// `bytes`, the payload of `claim`, which pays a node to announce it.
    pub fn for_pay(bytes: Vec<u8>, claim: Claim) -> Self {
        Self {
            is_request: true,
            ..Self::new(claim.id, bytes, OutOfBandMessage::Relay(claim))
        }
    }

    /// Whether an envelope names the payload, so that a node asks for it once
    /// a block has the commit.
    fn is_of_envelope(&self) -> bool {
        matches!(self.opening, OutOfBandMessage::Inventory(_))
    }

    fn new(id: Txid, bytes: Vec<u8>, opening: OutOfBandMessage) -> Self {
        let shelf = Shelf::default();
        shelf.put(id, bytes, None);
        Self {
            id,
            opening,
            is_request: false,
            shelf,
        }
    }
}

/// Nodes of the pool on `network` for a visitor behind the Tor SOCKS port at
/// `proxy`: the DNS seeds by name, for Tor to look up; then the nodes that
/// announce an onion address on `relays` (Nostr's), which need no exit, each
/// at the first it announces; then the seeds again, `visits` names in all,
/// since a name leads to another of its nodes on each visit. The seeds go
/// first because anyone can announce.
pub async fn nodes_through_tor(
    network: BitcoinCashNetwork,
    genesis_hash: BlockHash,
    relays: Vec<String>,
    proxy: &str,
    visits: usize,
) -> Vec<Multiaddr> {
    let protocol = network_prologue(network.legacy_network(), Chain::BitcoinCash, genesis_hash);
    let announced: Vec<Multiaddr> = match for_visitor(network, &protocol, relays, proxy) {
        Ok(relays) => relays
            .look_up(&HashSet::new())
            .await
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(peer, addresses)| {
                let address = addresses.into_iter().next()?;
                Some(address.with(libp2p::multiaddr::Protocol::P2p(peer)))
            })
            .collect(),
        Err(why) => {
            debug!("Cannot look pool nodes up on Nostr: {why}");
            Vec::new()
        }
    };
    let names = dns_seeds_for_bitcoin_cash(network).map_or_else(Vec::new, |seeds| seeds.names());
    let more = visits.saturating_sub(names.len());
    let again: Vec<Multiaddr> = names.iter().cloned().cycle().take(more).collect();
    [names, announced, again].concat()
}

/// Nodes of the pool on `network`: the addresses its DNS seeds list.
pub async fn seed_nodes(network: BitcoinCashNetwork) -> Vec<Multiaddr> {
    let Some(seeds) = dns_seeds_for_bitcoin_cash(network) else {
        return Vec::new();
    };
    let (found, mut dials) = mpsc::channel::<SwarmSend<()>>(1);
    spawn_dns_seed_dials(seeds, found);
    let mut nodes = Vec::new();
    while let Some(dial) = dials.recv().await {
        if let SwarmSend::Dial(address) = dial {
            nodes.push(address);
        }
    }
    nodes
}

/// The pool to bring a payload to, and the way there.
#[derive(Debug, Clone)]
pub struct PoolRoute {
    pub network: bitcoin::Network,
    /// The Bitcoin Cash network, for the text a wallet signs.
    pub bitcoin_cash_network: BitcoinCashNetwork,
    pub chain: Chain,
    pub genesis_hash: BlockHash,
    /// `host:port` of a SOCKS5 proxy, Tor's, every connection goes through,
    /// names unresolved. Without one the pool nodes see the address of this
    /// host.
    pub proxy: Option<String>,
}

impl PoolRoute {
    /// A swarm of its own for one visit.
    fn swarm(
        &self,
        patience: &Patience,
    ) -> Result<Swarm<RequestResponseBehaviour>, Box<dyn Error + Send + Sync>> {
        let id_keys = Keypair::generate_ed25519();
        let transport = match &self.proxy {
            Some(proxy) => OnionTransport::new(OnionProxy::new(Some(proxy.clone())))
                .with_clearnet(true)
                .boxed(),
            None => {
                let tcp = || TcpTransport::new(TcpConfig::default().nodelay(true));
                dns_or_tcp_transport(DnsTransport::system(tcp()), tcp())
            }
        };
        let prologue = network_prologue(self.network, self.chain, self.genesis_hash);
        let transport = secured(transport, &id_keys, &prologue)?;
        Ok(SwarmBuilder::with_existing_identity(id_keys)
            .with_tokio()
            .with_other_transport(|_| transport)?
            .with_behaviour(|_| {
                request_response_behaviour(self.network, self.chain, self.genesis_hash)
            })?
            .with_swarm_config(|config| {
                let config = config.with_idle_connection_timeout(patience.delivery);
                match substream_negotiation(self.chain) {
                    Some(version) => config.with_substream_upgrade_protocol_override(version),
                    None => config,
                }
            })
            .with_connection_timeout(patience.greeting)
            .build())
    }

    /// What the sender says of itself: on the share chain's first share, so
    /// no node asks it for headers.
    fn handshake(&self) -> Message {
        Message::Handshake(HandshakeData {
            tip_height: 0,
            tip_hash: self.genesis_hash,
            message_version: Some(BCH_MESSAGE_VERSION),
        })
    }
}

/// Why a pool node did not take the payload.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NotTaken {
    #[error("not reached: {0}")]
    Unreachable(String),
    #[error(
        "it speaks message version {0}, and out-of-band payloads need {OUT_OF_BAND_MESSAGE_VERSION}"
    )]
    TooOld(u32),
    #[error("it did not ask for the payload: it has it already, or does not take it")]
    NotAsked,
    #[error("it does not announce it")]
    Declined,
    #[error("it has the payload and did not announce it in time")]
    NotAnnounced,
    #[error("its offer is not its own")]
    FalseOffer,
    #[error("it hung up")]
    HungUp,
}

/// What a visit is for.
#[derive(Debug, Clone, Copy)]
enum Errand<'a> {
    /// To bring a payload.
    Bring(&'a Parcel),
    /// To hear what the node does for others.
    AskOffer,
}

impl Errand<'_> {
    /// How the visit to the node `peer`, on the share chain with this
    /// `genesis`, ends with what it `said`; `None` when it goes on.
    fn outcome(
        &self,
        said: &OutOfBandMessage,
        peer: &PeerId,
        network: BitcoinCashNetwork,
        genesis: BlockHash,
    ) -> Option<Result<Option<(PeerId, SignedOffer)>, NotTaken>> {
        match (self, said) {
            (Self::AskOffer, OutOfBandMessage::Offer(offer)) => {
                Some(if offer.is_of(genesis, peer) {
                    Ok(Some((*peer, offer.clone())))
                } else {
                    Err(NotTaken::FalseOffer)
                })
            }
            (Self::Bring(parcel), OutOfBandMessage::Notes(notes)) if parcel.is_request => notes
                .iter()
                .any(|note| {
                    // The sender's own request comes back as no note.
                    note.purpose == Purpose::Note
                        && note.claim.id == parcel.id
                        && note.is_signed(network, genesis)
                })
                .then_some(Ok(None)),
            (Self::Bring(parcel), OutOfBandMessage::Declined(id)) if parcel.is_request => {
                (*id == parcel.id).then_some(Err(NotTaken::Declined))
            }
            _ => None,
        }
    }
}

/// What the pool node at `address` does for others, and its peer id; `None`
/// when it says nothing of it.
pub async fn ask_offer(
    route: &PoolRoute,
    address: &Multiaddr,
    patience: Patience,
) -> Result<Option<(PeerId, SignedOffer)>, NotTaken> {
    let until = Instant::now() + patience.delivery;
    visit(Errand::AskOffer, route, address, &patience, until).await
}

/// Bring `parcel` to the pool nodes at `addresses`, in that order, until
/// `wanted` of them have all its bytes, and have announced it if they are to.
/// At most as many are visited at once as are still wanted, so no node is
/// left with half a payload. An envelope's goes to many at once, for the ones
/// that take it to have it before the next block, and those that are left with
/// half of it get it from these. Returns what came of each visit that ended.
pub async fn send(
    parcel: &Parcel,
    route: &PoolRoute,
    addresses: Vec<Multiaddr>,
    wanted: usize,
    patience: Patience,
) -> Vec<(Multiaddr, Result<(), NotTaken>)> {
    let until = Instant::now() + patience.delivery;
    let at_once = if parcel.is_of_envelope() {
        ENVELOPE_VISITS.max(wanted)
    } else {
        wanted
    };
    let mut addresses = addresses.into_iter();
    let mut visits = FuturesUnordered::new();
    let mut outcomes: Vec<(Multiaddr, Result<(), NotTaken>)> = Vec::new();
    loop {
        let taken = outcomes.iter().filter(|(_, taken)| taken.is_ok()).count();
        if taken >= wanted {
            return outcomes;
        }
        while taken + visits.len() < at_once && Instant::now() < until {
            let Some(address) = addresses.next() else {
                break;
            };
            visits.push(async {
                let taken = visit(Errand::Bring(parcel), route, &address, &patience, until).await;
                (address, taken.map(|_| ()))
            });
        }
        let Some((address, taken)) = visits.next().await else {
            return outcomes;
        };
        if let Err(why) = &taken {
            debug!("{address} did not take the payload: {why}");
        }
        outcomes.push((address, taken));
    }
}

/// Where a visit stands.
#[derive(Default)]
struct Visit {
    /// The node answered the sender's handshake, and so knows its message
    /// version.
    known: bool,
    /// The node's own handshake came.
    greeted: bool,
    /// The sender has said what it brings.
    opened: bool,
    /// The response that carries the payload's last bytes.
    last: Option<request_response::InboundRequestId>,
    /// The node has them all.
    brought: bool,
}

/// Go to the one pool node at `address` on `errand`, and be back at `until`.
async fn visit(
    errand: Errand<'_>,
    route: &PoolRoute,
    address: &Multiaddr,
    patience: &Patience,
    until: Instant,
) -> Result<Option<(PeerId, SignedOffer)>, NotTaken> {
    use request_response::{Event, Message as Exchange};

    let unreachable = |error: &dyn std::fmt::Display| NotTaken::Unreachable(error.to_string());
    let mut swarm = route.swarm(patience).map_err(|error| unreachable(&error))?;
    swarm
        .dial(address.clone())
        .map_err(|error| unreachable(&error))?;
    let mut visit = Visit::default();
    let within = |wait: Duration| (Instant::now() + wait).min(until);
    let mut deadline = within(patience.greeting);
    // When to tell a node again of a payload it has not asked for.
    let mut reminder: Option<(Instant, PeerId)> = None;
    loop {
        let next = reminder.map_or(deadline, |(at, _)| at.min(deadline));
        let event = timeout_at(next, swarm.select_next_some()).await;
        if event.is_err()
            && let Some((at, peer)) = reminder
            && at < deadline
            && let Errand::Bring(parcel) = errand
        {
            swarm
                .behaviour_mut()
                .send_request(&peer, Message::OutOfBand(parcel.opening.clone()));
            reminder = Some((Instant::now() + patience.reminder, peer));
            continue;
        }
        let event = match event {
            Ok(event) => event,
            Err(_) if !visit.opened => {
                return Err(NotTaken::Unreachable("no answer in time".to_string()));
            }
            Err(_) if visit.brought => return Err(NotTaken::NotAnnounced),
            Err(_) => {
                return match errand {
                    Errand::Bring(_) => Err(NotTaken::NotAsked),
                    Errand::AskOffer => Ok(None),
                };
            }
        };
        match event {
            SwarmEvent::ConnectionEstablished { peer_id, .. } => {
                swarm
                    .behaviour_mut()
                    .send_request(&peer_id, route.handshake());
            }
            SwarmEvent::OutgoingConnectionError { error, .. } => return Err(unreachable(&error)),
            SwarmEvent::ConnectionClosed { .. }
            | SwarmEvent::Behaviour(Event::OutboundFailure { .. }) => return Err(NotTaken::HungUp),
            SwarmEvent::Behaviour(Event::ResponseSent {
                peer, request_id, ..
            }) if visit.last == Some(request_id) => {
                if matches!(errand, Errand::Bring(parcel) if parcel.is_request) {
                    visit.brought = true;
                    deadline = within(patience.announce);
                    continue;
                }
                hang_up(&mut swarm, peer).await;
                return Ok(None);
            }
            SwarmEvent::Behaviour(Event::Message { peer, message, .. }) => {
                match message {
                    Exchange::Response { .. } => visit.known = true,
                    Exchange::Request {
                        request_id,
                        request,
                        channel,
                    } => {
                        let mut outcome = None;
                        let answer = match &request {
                            Message::Handshake(handshake) => {
                                let version =
                                    handshake.message_version.unwrap_or(BCH_MIN_MESSAGE_VERSION);
                                if version < OUT_OF_BAND_MESSAGE_VERSION {
                                    return Err(NotTaken::TooOld(version));
                                }
                                visit.greeted = true;
                                Message::Ack
                            }
                            Message::OutOfBand(request) => {
                                outcome = errand.outcome(
                                    request,
                                    &peer,
                                    route.bitcoin_cash_network,
                                    route.genesis_hash,
                                );
                                let answer = match errand {
                                    Errand::Bring(parcel) => parcel.shelf.answer(&peer, request),
                                    Errand::AskOffer => None,
                                };
                                if let Some(OutOfBandMessage::Payload(chunk)) = &answer {
                                    reminder = None;
                                    deadline = within(patience.request);
                                    if chunk.offset as usize + chunk.bytes.len()
                                        == chunk.size as usize
                                    {
                                        visit.last = Some(request_id);
                                    }
                                }
                                answer.map_or(Message::Ack, Message::OutOfBand)
                            }
                            // Whatever else a pool node tells its peers.
                            _ => Message::Ack,
                        };
                        // Fails only once the connection is gone, which the
                        // swarm reports next.
                        let _ = swarm.behaviour_mut().send_response(channel, answer);
                        if let Some(outcome) = outcome {
                            hang_up(&mut swarm, peer).await;
                            return outcome;
                        }
                    }
                }
                if visit.known && visit.greeted && !visit.opened {
                    visit.opened = true;
                    deadline = within(patience.request);
                    if let Errand::Bring(parcel) = errand {
                        if parcel.is_of_envelope() {
                            reminder = Some((Instant::now() + patience.reminder, peer));
                        }
                        swarm
                            .behaviour_mut()
                            .send_request(&peer, Message::OutOfBand(parcel.opening.clone()));
                    }
                }
            }
            _ => {}
        }
    }
}

/// Close the connection to `peer` once what was sent is on its way.
async fn hang_up(swarm: &mut Swarm<RequestResponseBehaviour>, peer: PeerId) {
    let _ = swarm.disconnect_peer_id(peer);
    let closed = async {
        while !matches!(
            swarm.select_next_some().await,
            SwarmEvent::ConnectionClosed { .. }
        ) {}
    };
    let _ = timeout(CLOSING, closed).await;
}

#[cfg(test)]
mod tests;
