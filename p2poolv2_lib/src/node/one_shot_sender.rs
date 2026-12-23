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
//! `GetPayload` until it has them all.

use super::behaviour::request_response::{
    RequestResponseBehaviour, network_prologue, substream_negotiation,
};
use super::behaviour::request_response_behaviour;
use super::messages::out_of_band::OutOfBandMessage;
use super::messages::{
    BCH_MESSAGE_VERSION, BCH_MIN_MESSAGE_VERSION, HandshakeData, Message,
    OUT_OF_BAND_MESSAGE_VERSION,
};
use super::onion::{OnionProxy, OnionTransport};
use super::{dns_or_tcp_transport, secured};
use crate::config::Chain;
use crate::out_of_band::note::SignedClaim;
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
use std::error::Error;
use std::time::Duration;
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
    /// For everything, however many nodes there are to try.
    pub delivery: Duration,
}

impl Default for Patience {
    fn default() -> Self {
        Self {
            greeting: Duration::from_secs(60),
            request: Duration::from_secs(60),
            delivery: Duration::from_secs(300),
        }
    }
}

/// How long a connection has to close once the last byte is sent.
const CLOSING: Duration = Duration::from_secs(5);

/// A payload to bring, and what to say of it.
#[derive(Debug, Clone)]
pub struct Parcel {
    /// What it says once a node has greeted it.
    opening: OutOfBandMessage,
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

    fn new(id: Txid, bytes: Vec<u8>, opening: OutOfBandMessage) -> Self {
        let shelf = Shelf::default();
        shelf.put(id, bytes, None);
        Self { opening, shelf }
    }
}

/// The pool to bring a payload to, and the way there.
#[derive(Debug, Clone)]
pub struct PoolRoute {
    pub network: bitcoin::Network,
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
    #[error("it hung up")]
    HungUp,
}

/// Bring `parcel` to the pool nodes at `addresses`, in that order, until
/// `wanted` of them have all its bytes. At most as many are visited at once
/// as are still wanted, so no node is left with half a payload. Returns what
/// came of each visit that ended.
pub async fn send(
    parcel: &Parcel,
    route: &PoolRoute,
    addresses: Vec<Multiaddr>,
    wanted: usize,
    patience: Patience,
) -> Vec<(Multiaddr, Result<(), NotTaken>)> {
    let deadline = Instant::now() + patience.delivery;
    let mut addresses = addresses.into_iter();
    let mut visits = FuturesUnordered::new();
    let mut outcomes: Vec<(Multiaddr, Result<(), NotTaken>)> = Vec::new();
    loop {
        let taken = outcomes.iter().filter(|(_, taken)| taken.is_ok()).count();
        while taken + visits.len() < wanted {
            let Some(address) = addresses.next() else {
                break;
            };
            visits.push(async {
                let taken = visit(parcel, route, &address, &patience).await;
                (address, taken)
            });
        }
        match timeout_at(deadline, visits.next()).await {
            Ok(Some((address, taken))) => {
                if let Err(why) = &taken {
                    debug!("{address} did not take the payload: {why}");
                }
                outcomes.push((address, taken));
            }
            Ok(None) | Err(_) => return outcomes,
        }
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
}

/// Bring `parcel` to the one pool node at `address`.
async fn visit(
    parcel: &Parcel,
    route: &PoolRoute,
    address: &Multiaddr,
    patience: &Patience,
) -> Result<(), NotTaken> {
    use request_response::{Event, Message as Exchange};

    let unreachable = |error: &dyn std::fmt::Display| NotTaken::Unreachable(error.to_string());
    let mut swarm = route.swarm(patience).map_err(|error| unreachable(&error))?;
    swarm
        .dial(address.clone())
        .map_err(|error| unreachable(&error))?;
    let mut visit = Visit::default();
    let mut deadline = Instant::now() + patience.greeting;
    loop {
        let event = match timeout_at(deadline, swarm.select_next_some()).await {
            Ok(event) => event,
            Err(_) if visit.opened => return Err(NotTaken::NotAsked),
            Err(_) => return Err(NotTaken::Unreachable("no answer in time".to_string())),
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
                hang_up(&mut swarm, peer).await;
                return Ok(());
            }
            SwarmEvent::Behaviour(Event::Message { peer, message, .. }) => {
                match message {
                    Exchange::Response { .. } => visit.known = true,
                    Exchange::Request {
                        request_id,
                        request,
                        channel,
                    } => {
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
                                let answer = parcel.shelf.answer(request);
                                if let Some(OutOfBandMessage::Payload(chunk)) = &answer {
                                    deadline = Instant::now() + patience.request;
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
                    }
                }
                if visit.known && visit.greeted && !visit.opened {
                    visit.opened = true;
                    deadline = Instant::now() + patience.request;
                    swarm
                        .behaviour_mut()
                        .send_request(&peer, Message::OutOfBand(parcel.opening.clone()));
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
