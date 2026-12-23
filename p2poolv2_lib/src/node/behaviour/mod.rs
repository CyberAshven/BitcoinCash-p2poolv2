// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

pub mod request_response;
use crate::config::{Chain, Config};
use bitcoin::BlockHash;
use libp2p::connection_limits;
use libp2p::ping;
use libp2p::request_response::{Config as RequestResponseConfig, ProtocolSupport};
use libp2p::yamux;
use libp2p::{
    Multiaddr, PeerId, identify,
    identity::{Keypair, PublicKey},
    kad::{self, store::MemoryStore},
    swarm::NetworkBehaviour,
};
use request_response::{
    ConsensusCodec, P2PoolRequestResponseProtocol, kad_protocol_string, network_prologue,
    protocol_versions,
};
use request_response::{RequestResponseBehaviour, RequestResponseEvent};
use std::convert::Infallible;
use std::error::Error;
use std::time::Duration;

/// Interval between ping probes sent to each connected peer
const PING_INTERVAL_SECS: u64 = 30;

//* The libp2p timeouts and limits below are the library defaults at
//* libp2p 0.57.1, written out so an upgrade cannot move what a compatible
//* peer must match. `docs/porting/spec/01-transport-and-handshake.md`
//* states each one.

/// How long a ping waits for its answer before it counts as a failure
/// (libp2p-ping 0.48.0 default).
const PING_TIMEOUT_SECS: u64 = 20;

/// Interval between Identify exchanges on a connection after the first
/// (libp2p-identify 0.48.0 default). `IDLE_CONNECTION_TIMEOUT_SECS` relies on
/// it to keep a quiet connection open, so it must stay below that timeout.
const IDENTIFY_INTERVAL_SECS: u64 = 5 * 60;

//* Fails the build if the Identify interval reaches the idle timeout, which
//* would close quiet but healthy connections.
const _: () = assert!(IDENTIFY_INTERVAL_SECS < super::IDLE_CONNECTION_TIMEOUT_SECS);

/// Peers whose Identify answers are cached for address lookups
/// (libp2p-identify 0.48.0 default).
const IDENTIFY_CACHE_SIZE: usize = 100;

/// How long a request-response exchange may take, request and response
/// together, before it fails on the side that timed out
/// (libp2p-request-response 0.30.0 default).
const REQUEST_TIMEOUT_SECS: u64 = 10;

/// Request-response streams open at once on one connection, inbound and
/// outbound together; a further inbound stream is dropped
/// (libp2p-request-response 0.30.0 default).
const MAX_CONCURRENT_REQUEST_STREAMS: usize = 100;

/// Yamux streams open at once on one connection (yamux 0.14.1 default).
/// libp2p-yamux sets only this; its other settings (a 1 GiB receive window
/// per connection, reading after close, 16 KiB frames) are yamux defaults,
/// pinned by `test_yamux_config_is_pinned`.
const YAMUX_MAX_STREAMS: usize = 512;

/// The longest a Kademlia query runs.
pub(crate) const KADEMLIA_QUERY_TIMEOUT_SECS: u64 = 60;

// Combine the behaviors we want to use
//
// `limits` comes first: the derive asks each behaviour in field order to take
// an established connection and stops at the first refusal. Request-response
// records a connection as soon as it is asked and forgets it only on
// ConnectionClosed, which a refused connection never gets; asked before the
// limits refuse, it keeps a dead connection and silently loses every request
// it routes there.
#[derive(NetworkBehaviour)]
#[behaviour(to_swarm = "P2PoolBehaviourEvent")]
pub struct P2PoolBehaviour {
    pub limits: connection_limits::Behaviour,
    pub kademlia: kad::Behaviour<MemoryStore>,
    pub identify: identify::Behaviour,
    pub ping: ping::Behaviour,
    pub request_response: RequestResponseBehaviour,
}

// Define the events that can be emitted by our behavior
#[derive(Debug)]
#[allow(dead_code)]
// Variant sizes are set by the libp2p event types we wrap; boxing them would
// force an allocation on every swarm event.
#[allow(clippy::large_enum_variant)]
pub enum P2PoolBehaviourEvent {
    Kademlia(kad::Event),
    Identify(identify::Event),
    Ping(ping::Event),
    RequestResponse(RequestResponseEvent),
}

#[allow(dead_code)]
impl P2PoolBehaviour {
    /// Build the swarm behaviour for the share chain identified by
    /// `genesis_hash`. The hash, and on Bitcoin Cash the payout rule, are
    /// carried in every protocol name so peers on another share chain or
    /// another rule cannot negotiate with this node.
    pub fn new(
        local_key: &Keypair,
        config: &Config,
        genesis_hash: BlockHash,
    ) -> Result<Self, Box<dyn Error>> {
        // Initialise Kademlia
        let store = MemoryStore::new(local_key.public().to_peer_id());
        let mut kad_config = kad::Config::new(libp2p::StreamProtocol::try_from_owned(
            kad_protocol_string(config.stratum.network, config.stratum.chain, genesis_hash),
        )?);
        kad_config.set_query_timeout(tokio::time::Duration::from_secs(
            KADEMLIA_QUERY_TIMEOUT_SECS,
        ));

        let mut kademlia_behaviour =
            kad::Behaviour::with_config(local_key.public().to_peer_id(), store, kad_config);
        kademlia_behaviour.set_mode(Some(kad::Mode::Server));

        let identify_config = identify_config(
            network_prologue(config.stratum.network, config.stratum.chain, genesis_hash),
            local_key.public(),
        )
        // An onion-only node (`onion_only`, or an `onlynet` without IPv4 and
        // IPv6) sends only its external, onion, address: a listen address
        // would name the host it hides.
        .with_hide_listen_addrs(config.network.announces_no_clearnet());
        let identify_behaviour = identify::Behaviour::new(identify_config);

        let limits_config = connection_limits::ConnectionLimits::default()
            .with_max_pending_incoming(Some(config.network.max_pending_incoming))
            .with_max_pending_outgoing(Some(config.network.max_pending_outgoing))
            .with_max_established_incoming(Some(config.network.max_established_incoming))
            .with_max_established_outgoing(Some(config.network.max_established_outgoing))
            .with_max_established_per_peer(Some(config.network.max_established_per_peer));
        let limits = connection_limits::Behaviour::new(limits_config);

        let ping_behaviour = ping::Behaviour::new(ping_config());

        let behaviour = P2PoolBehaviour {
            kademlia: kademlia_behaviour,
            identify: identify_behaviour,
            ping: ping_behaviour,
            request_response: request_response_behaviour(
                config.stratum.network,
                config.stratum.chain,
                genesis_hash,
            ),
            limits,
        };

        Ok(behaviour)
    }

    /// Add a peer's address to Kademlia's routing table and get the closest peers so the peer availablility propagates across the network
    pub fn add_address(&mut self, peer_id: PeerId, addr: Multiaddr) {
        // Add the peer's address to Kademlia's routing table
        self.kademlia.add_address(&peer_id, addr);
    }

    pub fn remove_peer(&mut self, peer_id: &PeerId) {
        // Remove the peer from Kademlia's routing table
        self.kademlia.remove_peer(peer_id);
    }
}

/// The Identify configuration: `protocol_version` is the network prologue,
/// the agent version names this crate and the commit it was built from,
/// listen address changes are pushed, and the interval and cache size are
/// set explicitly.
fn identify_config(protocol_version: String, local_public_key: PublicKey) -> identify::Config {
    identify::Config::new(protocol_version, local_public_key)
        .with_agent_version(format!("p2poolv2/{}", crate::VERSION))
        .with_push_listen_addr_updates(true)
        .with_interval(Duration::from_secs(IDENTIFY_INTERVAL_SECS))
        .with_cache_size(IDENTIFY_CACHE_SIZE)
}

/// The Ping configuration: a probe every `PING_INTERVAL_SECS`, each failing
/// after `PING_TIMEOUT_SECS`.
fn ping_config() -> ping::Config {
    ping::Config::new()
        .with_interval(Duration::from_secs(PING_INTERVAL_SECS))
        .with_timeout(Duration::from_secs(PING_TIMEOUT_SECS))
}

/// The request-response behaviour of the share chain identified by
/// `genesis_hash`, offering every protocol version `chain` speaks.
pub(crate) fn request_response_behaviour(
    network: bitcoin::Network,
    chain: Chain,
    genesis_hash: BlockHash,
) -> RequestResponseBehaviour {
    let protocols = protocol_versions(chain).iter().map(|&version| {
        (
            P2PoolRequestResponseProtocol::new(network, chain, genesis_hash, version),
            ProtocolSupport::Full,
        )
    });
    RequestResponseBehaviour::with_codec(ConsensusCodec, protocols, request_response_config())
}

/// The request-response configuration: `REQUEST_TIMEOUT_SECS` per exchange
/// and at most `MAX_CONCURRENT_REQUEST_STREAMS` streams per connection.
fn request_response_config() -> RequestResponseConfig {
    RequestResponseConfig::default()
        .with_request_timeout(Duration::from_secs(REQUEST_TIMEOUT_SECS))
        .with_max_concurrent_streams(MAX_CONCURRENT_REQUEST_STREAMS)
}

/// The Yamux multiplexer configuration, with at most `YAMUX_MAX_STREAMS`
/// streams per connection.
pub(crate) fn yamux_config() -> yamux::Config {
    let mut config = yamux::Config::default();
    config.set_max_num_streams(YAMUX_MAX_STREAMS);
    config
}

impl From<kad::Event> for P2PoolBehaviourEvent {
    fn from(event: kad::Event) -> Self {
        P2PoolBehaviourEvent::Kademlia(event)
    }
}

impl From<identify::Event> for P2PoolBehaviourEvent {
    fn from(event: identify::Event) -> Self {
        P2PoolBehaviourEvent::Identify(event)
    }
}

impl From<ping::Event> for P2PoolBehaviourEvent {
    fn from(event: ping::Event) -> Self {
        P2PoolBehaviourEvent::Ping(event)
    }
}

impl From<RequestResponseEvent> for P2PoolBehaviourEvent {
    fn from(event: RequestResponseEvent) -> Self {
        P2PoolBehaviourEvent::RequestResponse(event)
    }
}

// Provide From for the uninhabited type the connection_limits behaviour emits.
impl From<Infallible> for P2PoolBehaviourEvent {
    fn from(event: Infallible) -> Self {
        // Infallible can never be constructed, so this is unreachable.
        match event {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    //* Each test pins libp2p settings to their values at libp2p 0.57.1. A
    //* failure after a libp2p upgrade means a default moved: keep the old
    //* value, or change it deliberately with the porting spec (section 01).

    /// A request and its response within 10 s; 100 streams per connection.
    #[test]
    fn test_request_response_config_is_pinned() {
        assert_eq!(
            format!("{:?}", request_response_config()),
            "Config { request_timeout: 10s, max_concurrent_streams: 100 }"
        );
    }

    /// A ping every 30 s, each failing after 20 s.
    #[test]
    fn test_ping_config_is_pinned() {
        assert_eq!(
            format!("{:?}", ping_config()),
            "Config { timeout: 20s, interval: 30s }"
        );
    }

    /// Identify every 5 minutes, caching 100 peers' answers.
    #[test]
    fn test_identify_config_is_pinned() {
        let config = identify_config(
            "/p2pool/test/1.0.0".to_string(),
            Keypair::generate_ed25519().public(),
        );

        assert_eq!(config.protocol_version(), "/p2pool/test/1.0.0");
        assert_eq!(
            config.agent_version(),
            format!("p2poolv2/{}", crate::VERSION)
        );
        assert_eq!(config.interval(), Duration::from_secs(300));
        assert_eq!(config.cache_size(), 100);
        assert!(config.push_listen_addr_updates());
        assert!(!config.hide_listen_addrs());
    }

    /// 512 streams per connection; and the yamux defaults libp2p-yamux
    /// cannot set: a 1 GiB receive window per connection, reading after
    /// close, and 16 KiB frames.
    #[test]
    fn test_yamux_config_is_pinned() {
        assert_eq!(
            format!("{:?}", yamux_config()),
            "Config(Config { max_connection_receive_window: Some(1073741824), \
             max_num_streams: 512, read_after_close: true, split_send_size: 16384 })"
        );
    }
}
