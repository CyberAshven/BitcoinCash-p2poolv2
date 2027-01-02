// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

mod address_filter;
pub mod bch_header_feeder;
pub mod behaviour;
pub mod bitcoin_node_watch;
pub mod connection_tracker;
mod dial_filter;
mod dns_seeds;
pub mod emission_worker;
mod fixed_seeds;
mod found_block_verifier;
mod freedom_names;
mod i2p;
#[cfg(feature = "test-utils")]
pub use found_block_verifier::TestFoundBlockVerifier;
mod node_key;
pub(crate) mod nostr_seeds;
pub mod one_shot_sender;
mod onion;
pub mod operator_name;
pub mod organise_worker;
mod outgoing_peer_target;
pub mod p2p_health;
pub mod payout_tree_executor;
pub mod payout_tree_folder;
mod peer_book;
pub mod peer_reconnector;
pub mod relay_socket;
pub mod request_response_handler;
pub mod request_sender;
pub mod response_worker;
mod running_lock;
mod tor_control;
pub mod trusted_share;
pub mod unknown_pool_blocks;
#[cfg(feature = "test-utils")]
pub use unknown_pool_blocks::TestUnknownPoolBlockWatcher;
pub mod upgrade_watch;
pub mod validation_worker;
mod weak_share_fetch;
mod weak_share_fill;
pub mod weak_share_worker;
mod yggdrasil;
pub use crate::config::Config;
pub mod actor;
pub mod messages;
pub mod p2p_message_handlers;

use crate::accounting::payout::simple_pplns::SimplePplnsShare;
use crate::config::{NetworkConfig, PeerNetwork};
use crate::monitoring_events::{MonitoringEvent, MonitoringEventSender, PeerResponse, PeerStatus};
use crate::node::messages::Message;
use crate::node::p2p_health::P2pHealth;
use crate::node::p2p_message_handlers::receivers::block_receiver::BlockReceiverHandle;
use crate::node::p2p_message_handlers::senders::build_handshake_message;
use crate::node::request_response_handler::RequestResponseHandler;
use crate::node::request_response_handler::block_fetcher::BlockFetcherHandle;
use crate::node::request_sender::RequestSender;
use crate::node::response_worker::ResponseWorkerSender;
use crate::node::validation_worker::ValidationSender;
#[cfg(test)]
#[mockall_double::double]
use crate::shares::chain::chain_store_handle::ChainStoreHandle;
#[cfg(not(test))]
use crate::shares::chain::chain_store_handle::ChainStoreHandle;
use crate::shares::share_block::ShareBlock;
use crate::shares::transaction_pool::ShareTransactionPool;
use crate::shares::validation::ShareValidator;
use crate::stratum::work::coinbase_tag::ShareChainId;
use behaviour::request_response::{network_prologue, substream_negotiation};
use behaviour::{P2PoolBehaviour, P2PoolBehaviourEvent};
use libp2p::PeerId;
use libp2p::SwarmBuilder;
use libp2p::core::muxing::StreamMuxerBox;
use libp2p::core::transport::{Boxed, Transport};
use libp2p::dns::tokio::Transport as DnsTransport;
use libp2p::identify;
use libp2p::identity::Keypair;
use libp2p::multiaddr::Protocol;
use libp2p::ping::Failure;
use libp2p::request_response::ResponseChannel;
use libp2p::tcp::Config as TcpConfig;
use libp2p::tcp::tokio::{TcpStream, Transport as TcpTransport};
use libp2p::{
    Multiaddr, Swarm,
    kad::{Event as KademliaEvent, QueryResult},
    swarm::{ConnectionError, DialError, ListenError, SwarmEvent, dial_opts::DialOpts},
};
use std::collections::HashSet;
use std::error::Error;
use std::io;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::{debug, error, info, warn};
use yggdrasil::Yggdrasil;

pub struct SwarmResponseChannel<T> {
    channel: ResponseChannel<T>,
}

#[allow(dead_code)]
pub trait SwarmResponseChannelTrait<T> {
    fn new(channel: ResponseChannel<T>) -> Self;
    fn channel(&self) -> &ResponseChannel<T>;
}

impl<T> SwarmResponseChannelTrait<T> for SwarmResponseChannel<T> {
    fn new(channel: ResponseChannel<T>) -> Self {
        Self { channel }
    }
    fn channel(&self) -> &ResponseChannel<T> {
        &self.channel
    }
}

/// Capture send type for swarm p2p messages that can be sent to the swarm
#[allow(dead_code)]
#[derive(Debug)]
pub enum SwarmSend<C> {
    Request(PeerId, Message),
    /// A request for a share-chain peer this node is connected to now,
    /// dropped when it no longer is. `Request` would dial the peer again,
    /// over whatever address is known for it.
    RequestConnected(PeerId, Message),
    Response(C, Message),
    /// Broadcast a full ShareBlock to connected peers, filtering by
    /// peer_block_knowledge. The actor records each recipient so that
    /// subsequent broadcasts of the same block are suppressed.
    /// A share block to relay, with the Bitcoin Cash headers it carries: one
    /// this node mined, once validated, or one a peer sent, once its header
    /// checked out and before its body is validated.
    BroadcastBlock(ShareBlock, Vec<bitcoin::block::Header>),
    Disconnect(PeerId),
    /// Dial an address once, without reconnect tracking. Used for
    /// addresses returned by DNS seeds.
    Dial(Multiaddr),
    /// Dial a peer once at all these addresses, without reconnect tracking.
    /// Used for peers returned by Nostr.
    DialPeer(PeerId, Vec<Multiaddr>),
    /// Tor's control port made this node an onion service at this address
    /// (`tor_control`): advertise it.
    OnionServiceUp(Multiaddr),
    /// The control connection closed and Tor removed the service at this
    /// address: stop advertising it.
    OnionServiceDown(Multiaddr),
    /// The I2P router opened this node's session, forwarding inbound
    /// streams, at this address (`i2p`): advertise it.
    I2pServiceUp(Multiaddr),
    /// The session at this address closed: stop advertising it.
    I2pServiceDown(Multiaddr),
    /// A peer sent a header batch whose branch was refused (trusted share or
    /// reorg floor): stop paging it and ask another peer when behind.
    PeerBranchRefused(PeerId),
    /// A deep share-chain split stopped this node from choosing a chain:
    /// withdraw mining work immediately and pause sync retries.
    DeepSplitStopped,
}

use connection_tracker::{BlockedIps, ConnectionAction, ConnectionTracker, PING_FAILURE_THRESHOLD};
use dial_filter::DialFilter;
use outgoing_peer_target::{OutgoingCounts, OutgoingPeerTarget};

/// Close a connection after this long with no streams in use and no protocol
/// asking to keep it alive.
///
/// A backstop only. Identify exchanges every 5 minutes, which counts as
/// activity, so a healthy but quiet connection is never reaped -- the timeout
/// must stay above that interval. For the same reason it does not catch a
/// connection that negotiated but cannot carry p2pool messages (identify
/// keeps working there); closing on repeated ping failures handles that. This
/// only reaps connections where everything, identify included, has gone quiet.
const IDLE_CONNECTION_TIMEOUT_SECS: u64 = 600;

/// The `dial_timeout_secs` below which a node with I2P is warned: opening a
/// stream to an I2P destination takes tunnel building and a lease set
/// lookup, often tens of seconds.
const I2P_DIAL_TIMEOUT_SECS: u64 = 60;

/// The transport below the noise and yamux upgrade. A dial passes through
/// four layers, in this order:
///
/// 1. Refused before anything is dialed or resolved: an address on a network
///    the node does not dial (`address_filter::Reachable`: `onlynet`, onion
///    only with a Tor proxy, and Yggdrasil only while this host is on it), or
///    that names a second host behind the first, which TCP would dial; a
///    `/dns`, `/dns4`, `/dns6` or `/dnsaddr` address that is not a
///    configured dial_peer, so hostnames learned from peers (Kademlia) are
///    never resolved or dialed; and an IP on the blocklist, for the dials
///    that go through Tor.
/// 2. With an I2P SAM bridge (`i2p_sam`), a `/garlic32` address is dialed
///    through the node's I2P session (`i2p::I2pTransport`) while it is up.
///    With a Tor proxy (`tor_proxy`, or the default Tor SOCKS port once the
///    Tor control port has made the onion service), an `/onion3` address
///    is dialed through that Tor SOCKS5 proxy (`onion::OnionTransport`), and
///    with `proxy_clearnet` an IP or host-name address too, the name
///    unresolved. Every other address goes on unchanged.
/// 3. DNS resolves the hostname to IP addresses, using the system's
///    resolv.conf; with `freedom_names_dns`, a `.fn` name is looked up at
///    that server alone. IP addresses pass through unchanged.
/// 4. Each resolved IP is refused if it is on the blocklist or on a network
///    the node does not dial, otherwise TCP connects to it. These checks sit
///    after DNS because only there is the IP behind a hostname known.
///
/// A node that opens no clearnet connection of its own (`proxy_clearnet`, or
/// an `onlynet` without IPv4 and IPv6) has no layers 3 and 4: its TCP only
/// listens, and nothing reaches the system's resolver. With `yggdrasil` in
/// its `onlynet` it keeps layer 4 for Yggdrasil addresses, and layer 3 for
/// `.fn` names with `freedom_names_dns`.
///
/// `onion_proxy` is the Tor proxy of layer 2, shared with the node: `tor_proxy`,
/// or none until the Tor control port has made the onion service and the
/// node sets the default Tor SOCKS port. None when the node can never dial
/// through Tor. Layer 1 lets onion addresses through whenever there is an
/// `onion_proxy` and `onlynet` allows onion; while no proxy is set, layer 2
/// refuses them, and so do layers 3 and 4, which never dial an onion address.
fn base_transport(
    tcp_config: TcpConfig,
    network: &NetworkConfig,
    blocked_ips: BlockedIps,
    onion_proxy: Option<onion::OnionProxy>,
    i2p_session: Option<i2p::I2pSession>,
    yggdrasil: Yggdrasil,
    allow_local_dials: bool,
) -> Boxed<TcpStream> {
    let mut reachable = address_filter::Reachable::from_config(network);
    if onion_proxy.is_some() {
        reachable = reachable.with_onion_proxy();
    }
    let policy = DialPolicy {
        reachable,
        yggdrasil,
        blocked_ips,
    };
    let tcp = || filtered_tcp(tcp_config.clone(), policy.clone());
    let direct = if network.dials_clearnet_directly() {
        dns_or_tcp_transport(DnsTransport::system(tcp()), tcp())
    } else if network.dials(PeerNetwork::Yggdrasil) {
        tcp().boxed()
    } else {
        DialFilter::new(TcpTransport::new(tcp_config.clone()), |_: &Multiaddr| false).boxed()
    };
    let direct = match network.freedom_names_server() {
        Some(server) => {
            let (resolver_config, options) = freedom_names::resolver_config(server);
            let names = DnsTransport::custom(tcp(), resolver_config, options);
            let freedom_names = DialFilter::new(
                freedom_names::DialOnly::new(names),
                freedom_names::has_freedom_name,
            )
            .map_err(io::Error::other);
            let others = DialFilter::new(direct, |address: &Multiaddr| {
                !freedom_names::has_freedom_name(address)
            });
            freedom_names
                .or_transport(others)
                .map(|stream, _| stream.into_inner())
                .map_err(|error| error.into_inner())
                .boxed()
        }
        None => direct,
    };
    let tor_or_direct = match onion_proxy {
        Some(proxy) => onion::OnionTransport::new(proxy)
            .with_clearnet(network.proxy_clearnet)
            .or_transport(direct)
            .map(|stream, _| stream.into_inner())
            .map_err(|error| error.into_inner())
            .boxed(),
        None => direct,
    };
    let overlay_or_direct = match i2p_session {
        Some(session) => i2p::I2pTransport::new(session)
            .or_transport(tor_or_direct)
            .map(|stream, _| stream.into_inner())
            .map_err(|error| error.into_inner())
            .boxed(),
        None => tor_or_direct,
    };
    let configured_dns = dial_filter::configured_dns_addresses(&network.dial_peers);
    let fixed_seed_addresses = if network.uses_fixed_seeds() {
        network.fixed_seed_addresses.as_slice()
    } else {
        &[]
    };
    let configured_local =
        dial_filter::configured_non_routable_ips(&network.dial_peers, fixed_seed_addresses);
    DialFilter::new(overlay_or_direct, move |address: &Multiaddr| {
        policy.allows(address)
            && dial_filter::is_configured_or_not_dns(address, &configured_dns)
            && (allow_local_dials
                || dial_filter::is_routable_or_configured_ip(address, &configured_local))
    })
    .boxed()
}

/// Which addresses the transport dials: those on a network the node dials,
/// Yggdrasil's only while this host is on it, and none on the blocklist.
#[derive(Clone)]
struct DialPolicy {
    reachable: address_filter::Reachable,
    yggdrasil: Yggdrasil,
    blocked_ips: BlockedIps,
}

impl DialPolicy {
    fn allows(&self, address: &Multiaddr) -> bool {
        self.reachable
            .with_yggdrasil(self.yggdrasil.is_up())
            .allows(address)
            && dial_filter::is_not_blocked(address, &self.blocked_ips)
    }
}

/// `transport` with the encryption and stream multiplexing pool nodes speak:
/// Noise with `network_protocol` as its prologue, then Yamux.
fn secured(
    transport: Boxed<TcpStream>,
    id_keys: &Keypair,
    network_protocol: &str,
) -> Result<Boxed<(PeerId, StreamMuxerBox)>, libp2p::noise::Error> {
    let noise_config =
        libp2p::noise::Config::new(id_keys)?.with_prologue(network_protocol.as_bytes().to_vec());
    Ok(transport
        .upgrade(libp2p::core::upgrade::Version::V1)
        .authenticate(noise_config)
        .multiplex(behaviour::yamux_config())
        .boxed())
}

/// TCP that refuses to dial IPs on the blocklist, and IPs on a network the
/// node does not dial, which a host name may resolve to (`policy`).
fn filtered_tcp(
    tcp_config: TcpConfig,
    policy: DialPolicy,
) -> DialFilter<TcpTransport, impl Fn(&Multiaddr) -> bool + Send + Sync + Unpin + 'static> {
    DialFilter::new(TcpTransport::new(tcp_config), move |address: &Multiaddr| {
        policy.allows(address)
    })
}

/// Boxes the DNS transport, or, when the system resolver config could not
/// be loaded (no /etc/resolv.conf or no nameservers in it, as in some minimal
/// containers), warns and boxes `fallback` instead. The node then still runs
/// with `/ip4` and `/ip6` peers; `/dns` dials fail with MultiaddrNotSupported.
/// `fallback` is passed in because DnsTransport::system consumes the inner
/// transport even when it fails.
fn dns_or_tcp_transport<T>(
    dns_transport: Result<DnsTransport<T>, io::Error>,
    fallback: T,
) -> Boxed<TcpStream>
where
    T: Transport<Output = TcpStream> + Send + Unpin + 'static,
    T::Error: Send + Sync + 'static,
    T::Dial: Send + 'static,
    T::ListenerUpgrade: Send + 'static,
{
    match dns_transport {
        Ok(dns_transport) => dns_transport.boxed(),
        Err(error) => {
            warn!(
                "Failed to load system resolver config, /dns dial addresses will not resolve: {error}"
            );
            fallback.boxed()
        }
    }
}

/// Node is the main struct that represents the node
struct Node {
    swarm: Swarm<P2PoolBehaviour>,
    swarm_tx: mpsc::Sender<SwarmSend<ResponseChannel<Message>>>,
    swarm_rx: mpsc::Receiver<SwarmSend<ResponseChannel<Message>>>,
    chain_store_handle: ChainStoreHandle,
    /// The message version this node's handshake carries:
    /// `messages::BCH_MESSAGE_VERSION` on Bitcoin Cash, none on Bitcoin.
    message_version: Option<u32>,
    request_response_handler: RequestResponseHandler<ResponseChannel<Message>>,
    monitoring_event_sender: MonitoringEventSender,
    peer_reconnector: peer_reconnector::PeerReconnector,
    /// Dials known peers while the node has fewer outgoing peers than
    /// target_outgoing_peers.
    outgoing_peer_target: OutgoingPeerTarget,
    /// Where the outgoing peer target's book is saved, or None with
    /// `ephemeral_node_key` (`peer_book`).
    peer_book_path: Option<std::path::PathBuf>,
    connection_tracker: ConnectionTracker,
    /// Whether the operator configured external addresses: the node then
    /// takes none from observations or its routable listen addresses.
    has_configured_external_address: bool,
    /// Whether the node announces no clearnet address (`onion_only`, or an
    /// `onlynet` without IPv4 and IPv6): it then takes no external address
    /// from observations or its routable listen addresses.
    onion_only: bool,
    /// Whether the node dials every peer through Tor (`proxy_clearnet`): the
    /// address a peer observes is that of a Tor exit, so it takes none, as
    /// `-proxy` sets `-discover=0` in Bitcoin Cash Node.
    proxy_clearnet: bool,
    /// Whether this host is on Yggdrasil now, shared with the transport, the
    /// outgoing peer target and the Nostr look-ups.
    yggdrasil: Yggdrasil,
    /// Whether the node advertises a Yggdrasil address it listens on: it
    /// dials Yggdrasil peers and is not `onion_only`.
    announces_yggdrasil: bool,
    /// The TCP port of the main listen address, to which Tor and the I2P
    /// router forward (`address_filter::main_listen_address`), or None until
    /// the system has chosen one for port 0.
    listen_port: Option<u16>,
    /// Whether one of the `listen_address` entries is IPv4: the main one then
    /// is.
    listens_on_ipv4: bool,
    /// The `listen_address` entries where peers from other computers get in:
    /// those not on loopback.
    open_listen_addresses: Vec<Multiaddr>,
    /// Whether kademlia bootstrap has been triggered at least once
    has_bootstrapped_kad: bool,
    /// DNS seeds to ask while the node has no peer, or None when disabled in
    /// config, when the network has none, or on a node that looks no name up.
    dns_seeds: Option<dns_seeds::DnsSeeds>,
    /// Seed nodes to dial by address while the node has no peer, or None when
    /// off or the network has none.
    fixed_seeds: Option<fixed_seeds::FixedSeeds>,
    /// The blocklist, shared with the transport.
    blocked_ips: BlockedIps,
    /// Nostr relays to announce on and look peers up on, or None without
    /// relays (`nostr_seeds`).
    nostr_seeds: Option<Arc<nostr_seeds::NostrSeeds>>,
    /// The task publishing this node's announcement, while it runs.
    nostr_announcer: Option<tokio::task::JoinHandle<()>>,
    /// The onion service `listen_onion` asks Tor's control port for, or None
    /// (`tor_control`).
    onion_service: Option<tor_control::OnionService>,
    /// The task that keeps that service, while it runs. Dropping it closes
    /// the control connection, and Tor removes the service.
    onion_service_task: Option<tor_control::OnionServiceTask>,
    /// Addresses the node gains while it runs, its onion service's, I2P and
    /// Yggdrasil ones, for the Nostr announcer.
    run_time_addresses: tokio::sync::watch::Sender<Vec<Multiaddr>>,
    /// The proxy onion dials go through, or None when the node can never
    /// dial onion peers: neither `tor_proxy` nor an onion service.
    onion_proxy: Option<onion::OnionProxy>,
    /// The I2P session `i2p_sam` asks for, or None (`i2p`).
    i2p_service: Option<i2p::I2pService>,
    /// The session I2P dials go through, shared with the transport, or None
    /// without `i2p_sam`.
    i2p_session: Option<i2p::I2pSession>,
    /// The task that keeps the session open, while it runs. Dropping it
    /// closes the session's connections, and the router removes it.
    i2p_session_task: Option<i2p::I2pSessionTask>,
    /// Held while the node runs, so no other node starts on its key or its
    /// peer book (`running_lock`). None for a node with `ephemeral_node_key`,
    /// which keeps neither.
    _node_key_lock: Option<running_lock::RunningLock>,
    _peer_book_lock: Option<running_lock::RunningLock>,
}

impl Node {
    #[allow(clippy::too_many_arguments)] // wiring constructor: each parameter is a distinct collaborator, a params struct would only move the list
    pub fn new(
        config: Config,
        chain_store_handle: ChainStoreHandle,
        block_fetcher_handle: BlockFetcherHandle,
        validation_tx: ValidationSender,
        block_receiver_handle: BlockReceiverHandle,
        monitoring_event_sender: MonitoringEventSender,
        share_validator: Arc<dyn ShareValidator + Send + Sync>,
        response_worker_tx: ResponseWorkerSender,
        share_transaction_pool: Option<ShareTransactionPool>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let (id_keys, node_key_lock) =
            node_key::load_or_create(config.network.node_key_file(&config.store.path).as_deref())?;
        let peer_book_lock = match config.network.peer_book_file(&config.store.path) {
            Some(path) => running_lock::hold(&path).map_err(|_| {
                format!(
                    "Another node keeps its peer list in {}. A node keeps it beside its store, so two nodes whose stores share a directory would load each other's peers. Give each node its own directory",
                    path.display()
                )
            })?,
            None => None,
        };

        let genesis_hash = crate::shares::bch_genesis::genesis_for_stratum(&config.stratum)
            .map_err(|error| -> Box<dyn Error> { error })?
            .block_hash();
        let network_protocol =
            network_prologue(config.stratum.network, config.stratum.chain, genesis_hash);

        // Onion peers are dialed through `tor_proxy`, or, as in Bitcoin Cash
        // Node, through Tor's default SOCKS port once Tor's control port has
        // made this node an onion service. A node that opens no clearnet
        // connection of its own reaches its Nostr relays through it too.
        let onion_service = tor_control::OnionService::from_config(&config);
        let onion_proxy = (config.network.tor_proxy.is_some() || onion_service.is_some())
            .then(|| onion::OnionProxy::new(config.network.tor_proxy.clone()));
        if !config.network.dials_clearnet_directly() && config.network.tor_proxy.is_none() {
            if onion_service.is_some() {
                info!(
                    "This node opens no clearnet connection and has no tor_proxy: it dials peers and reaches its Nostr relays through the Tor SOCKS port at {} once the Tor control port has made it an onion service",
                    tor_control::DEFAULT_SOCKS_PROXY
                );
            } else {
                warn!(
                    "This node opens no clearnet connection, and with neither tor_proxy nor an onion service from the Tor control port (listen_onion) it dials no onion peer and reaches no Nostr relay"
                );
            }
        }

        let yggdrasil = Yggdrasil::of_this_host();
        if config.network.dials(PeerNetwork::Yggdrasil) {
            if yggdrasil.is_up() {
                info!("This host is on Yggdrasil: the node dials Yggdrasil peers too");
            } else if config.network.onlynet.is_some() {
                warn!(
                    "onlynet lists yggdrasil, but this host has no Yggdrasil address (200::/7): the node dials no Yggdrasil peer until it has one"
                );
            }
        }

        let i2p_service = i2p::I2pService::from_config(&config);
        let i2p_session = i2p_service
            .as_ref()
            .map(|service| i2p::I2pSession::new(service.sam.clone()));
        if i2p_session.is_some() && config.network.dial_timeout_secs < I2P_DIAL_TIMEOUT_SECS {
            warn!(
                "dial_timeout_secs is {}: a stream to an I2P peer often takes longer to open; set it to {I2P_DIAL_TIMEOUT_SECS} or more",
                config.network.dial_timeout_secs
            );
        }

        let nostr_seeds =
            nostr_seeds::from_config(&config, &id_keys, &network_protocol, onion_proxy.as_ref())?
                .map(|seeds| Arc::new(seeds.with_yggdrasil(yggdrasil.clone())));

        let behavior = match P2PoolBehaviour::new(&id_keys, &config, genesis_hash) {
            Ok(behavior) => behavior,
            Err(err) => {
                error!("Failed to create P2PoolBehaviour: {}", err);
                std::process::exit(1);
            }
        };

        let dial_timeout_secs = config.network.dial_timeout_secs;

        let tcp_config = TcpConfig::default().nodelay(true);

        let blocked_ips: HashSet<IpAddr> = config
            .network
            .blocked_ips
            .iter()
            .filter_map(|ip_str| {
                ip_str
                    .parse::<IpAddr>()
                    .map_err(|error| {
                        warn!("Invalid blocked IP '{}' in config: {}", ip_str, error);
                    })
                    .ok()
            })
            .collect();

        if !blocked_ips.is_empty() {
            info!("Loaded {} blocked IPs from config", blocked_ips.len());
        }
        let blocked_ips = BlockedIps::new(blocked_ips);

        let allow_local_dials = match config.stratum.chain {
            crate::config::Chain::BitcoinCash => {
                config.stratum.bitcoin_cash_network
                    == Some(crate::config::BitcoinCashNetwork::Regtest)
            }
            crate::config::Chain::Bitcoin => config.stratum.network == bitcoin::Network::Regtest,
        };
        let transport = secured(
            base_transport(
                tcp_config,
                &config.network,
                blocked_ips.clone(),
                onion_proxy.clone(),
                i2p_session.clone(),
                yggdrasil.clone(),
                allow_local_dials,
            ),
            &id_keys,
            &network_protocol,
        )?;

        let mut swarm = SwarmBuilder::with_existing_identity(id_keys)
            .with_tokio()
            .with_other_transport(|_| transport)?
            .with_behaviour(|_| behavior)?
            .with_swarm_config(|cfg| {
                let cfg = cfg.with_idle_connection_timeout(Duration::from_secs(
                    IDLE_CONNECTION_TIMEOUT_SECS,
                ));
                match substream_negotiation(config.stratum.chain) {
                    Some(version) => cfg.with_substream_upgrade_protocol_override(version),
                    None => cfg,
                }
            })
            // The only connection setup timeout, covering dials and inbound upgrades
            .with_connection_timeout(Duration::from_secs(dial_timeout_secs))
            .build();

        info!("Local peer id: {}", swarm.local_peer_id());
        info!("P2P protocol string: {network_protocol}");
        info!(
            "Share chain line: {}",
            ShareChainId::new(config.stratum.network, config.stratum.chain, genesis_hash)
        );

        let listen_port = address_filter::main_listen_address(&config.network.listen_address)
            .and_then(address_filter::extract_listen_port);

        // `onion_only`, or an `onlynet` without IPv4 and IPv6: Bitcoin Cash
        // Node advertises no clearnet address on a network it does not reach.
        let onion_only = config.network.announces_no_clearnet();
        let announces_yggdrasil =
            !config.network.onion_only && config.network.dials(PeerNetwork::Yggdrasil);
        if onion_only {
            let announced = if announces_yggdrasil {
                "onion, I2P and Yggdrasil"
            } else {
                "onion and I2P"
            };
            // Announcing an IP address would give away what an onion-only
            // node hides.
            for external_address in &config.network.external_address {
                if let Ok(external_address) = external_address.parse::<Multiaddr>()
                    && onion::onion3_target(&external_address).is_none()
                    && i2p::garlic32_target(&external_address).is_none()
                    && !(announces_yggdrasil
                        && yggdrasil::is_yggdrasil_multiaddr(&external_address))
                {
                    return Err(format!(
                        "external_address {external_address} is not an /onion3 or /garlic32 address, and an onion-only node (onion_only, or an onlynet without ipv4 and ipv6) announces only {announced} addresses"
                    )
                    .into());
                }
            }
            info!(
                "Onion-only: this node announces only {announced} addresses and takes none from peers' observations"
            );
        }
        if config.network.proxy_clearnet {
            info!(
                "proxy_clearnet: the peers this node dials see a Tor exit, so it takes no address from what they observe and does not advertise its own listen addresses"
            );
        }

        let mut has_configured_external_address = false;
        for external_address in &config.network.external_address {
            match external_address.parse::<Multiaddr>() {
                Ok(address) => {
                    info!("Using configured external address: {address}");
                    swarm.add_external_address(address);
                    has_configured_external_address = true;
                }
                Err(error) => {
                    warn!("Invalid external_address '{external_address}' in config: {error}");
                }
            }
        }

        let listens_on_ipv4 = config
            .network
            .listen_address
            .iter()
            .any(|address| address.starts_with("/ip4/"));
        let mut open_listen_addresses = Vec::with_capacity(config.network.listen_address.len());
        for listen_address in &config.network.listen_address {
            let address: Multiaddr = match listen_address.parse() {
                Ok(address) => address,
                Err(error) => {
                    error!("Invalid listen address {listen_address}: {error}");
                    return Err(format!("Invalid listen address {listen_address}: {error}").into());
                }
            };
            match swarm.listen_on(address.clone()) {
                Ok(_) => {
                    info!("Node listening on {listen_address}");
                    if !address_filter::is_loopback(&address) {
                        open_listen_addresses.push(address);
                    }
                }
                // So that one list serves hosts with and without IPv6.
                Err(error) if listens_on_ipv4 && listen_address.starts_with("/ip6/") => {
                    warn!("Not listening on {listen_address}, only on IPv4: {error}");
                }
                Err(error) => {
                    error!("Failed to listen on {listen_address}: {error}");
                    return Err(format!("Failed to listen on {listen_address}: {error}").into());
                }
            }
        }

        let (swarm_tx, swarm_rx) = mpsc::channel(100);

        let freedom_names_dns = config.network.freedom_names_server();
        let seeds = dns_seeds::dns_seeds_for_chain(
            config.stratum.chain,
            config.stratum.network,
            config.stratum.bitcoin_cash_network,
            &config.network.dns_seed_hosts,
        )
        .map(|seeds| seeds.with_freedom_names_dns(freedom_names_dns));
        let dns_seeds = if !config.network.dns_seed {
            None
        } else if config.network.dials_clearnet_directly() {
            seeds
        } else if freedom_names_dns.is_some() && config.network.dials(PeerNetwork::Yggdrasil) {
            // The only names such a node looks up.
            seeds.and_then(dns_seeds::DnsSeeds::only_freedom_names)
        } else {
            info!(
                "DNS seeds are off: this node resolves no host name itself (proxy_clearnet or onlynet)"
            );
            None
        };
        if dns_seeds.is_none() {
            info!(
                "No DNS seeds to ask; finding peers through dial_peers, saved peers, Nostr and built-in addresses, those that are on"
            );
        }

        let request_response_handler = RequestResponseHandler::new(
            config.network.clone(),
            chain_store_handle.clone(),
            swarm_tx.clone(),
            block_fetcher_handle,
            validation_tx,
            block_receiver_handle,
            share_validator,
            response_worker_tx,
            share_transaction_pool,
        );

        let peer_reconnector = peer_reconnector::PeerReconnector::new(&config.network.dial_peers);
        let mut outgoing_peer_target =
            OutgoingPeerTarget::new(&config.network, blocked_ips.clone())
                .with_yggdrasil(yggdrasil.clone());
        let peer_book_path = config.network.peer_book_file(&config.store.path);
        if let Some(path) = &peer_book_path {
            outgoing_peer_target.load_book(peer_book::load(path));
        }

        let fixed_seeds = if config.network.uses_fixed_seeds() {
            fixed_seeds::FixedSeeds::for_chain(
                config.stratum.chain,
                config.stratum.bitcoin_cash_network,
                &config.network.fixed_seed_addresses,
            )
        } else {
            None
        };

        let mut node = Self {
            swarm,
            swarm_tx,
            swarm_rx,
            chain_store_handle,
            message_version: (config.stratum.chain == crate::config::Chain::BitcoinCash)
                .then_some(messages::BCH_MESSAGE_VERSION),
            request_response_handler,
            monitoring_event_sender,
            peer_reconnector,
            outgoing_peer_target,
            peer_book_path,
            connection_tracker: ConnectionTracker::new(blocked_ips.clone()),
            blocked_ips,
            has_configured_external_address,
            onion_only,
            proxy_clearnet: config.network.proxy_clearnet,
            yggdrasil,
            announces_yggdrasil,
            listen_port,
            listens_on_ipv4,
            open_listen_addresses,
            has_bootstrapped_kad: false,
            dns_seeds,
            fixed_seeds,
            nostr_seeds,
            nostr_announcer: None,
            onion_service,
            onion_service_task: None,
            run_time_addresses: tokio::sync::watch::Sender::new(Vec::new()),
            onion_proxy,
            i2p_service,
            i2p_session,
            i2p_session_task: None,
            _node_key_lock: node_key_lock,
            _peer_book_lock: peer_book_lock,
        };
        node.attempt_reconnections();
        Ok(node)
    }

    /// Starts publishing this node's announcement on its Nostr relays, when
    /// it has relays: its `external_address`, and the addresses it gains while
    /// it runs, its onion service's, I2P and Yggdrasil ones. The actor calls
    /// this once, inside the runtime.
    pub(crate) fn start_nostr_announcer(&mut self) {
        if let Some(seeds) = &self.nostr_seeds
            && seeds.announces
            && self.nostr_announcer.is_none()
        {
            let mut announced: Vec<String> =
                seeds.announce.iter().map(ToString::to_string).collect();
            if self.onion_service.is_some() {
                announced.push("its onion service once Tor makes it".to_string());
            }
            if self.accepts_i2p() {
                announced.push("its I2P address once the router opens it".to_string());
            }
            if !announced.is_empty() {
                info!(
                    "Announcing {} on {} Nostr relays",
                    announced.join(", "),
                    seeds.relays.len()
                );
            }
            self.nostr_announcer = Some(nostr_seeds::spawn_announcer(
                Arc::clone(seeds),
                self.run_time_addresses.subscribe(),
            ));
        }
    }

    /// Starts asking Tor's control port to make this node an onion service
    /// (`listen_onion`), forwarding to its listen port once that is known.
    /// The actor calls this at start, and the node again when a listen
    /// address gives the port.
    pub(crate) fn start_onion_service(&mut self) {
        let (Some(service), Some(port)) = (&self.onion_service, self.listen_port) else {
            return;
        };
        if self.onion_service_task.is_some() {
            return;
        }
        let mut service = service.clone();
        service.target.set_port(port);
        info!(
            "Asking Tor's control port at {} to make this node an onion service",
            service.control
        );
        self.onion_service_task = Some(tor_control::spawn(service, self.swarm_tx.clone()));
    }

    /// Whether the node accepts I2P peers: its I2P session forwards inbound
    /// streams, and it advertises the session's address once it is open.
    fn accepts_i2p(&self) -> bool {
        self.i2p_service
            .as_ref()
            .is_some_and(|service| service.target.is_some())
    }

    /// Starts opening this node's I2P session (`i2p_sam`), one that accepts
    /// peers once the listen port is known, a dial-only one at once. The
    /// actor calls this at start, and the node again when a listen address
    /// gives the port.
    pub(crate) fn start_i2p_session(&mut self) {
        let (Some(service), Some(session)) = (&self.i2p_service, &self.i2p_session) else {
            return;
        };
        if self.i2p_session_task.is_some() {
            return;
        }
        let mut service = service.clone();
        if let Some(target) = &mut service.target {
            let Some(port) = self.listen_port else {
                return;
            };
            target.set_port(port);
        }
        info!(
            "Asking the I2P SAM bridge at {} for this node's session",
            service.sam
        );
        self.i2p_session_task = Some(i2p::spawn(service, session.clone(), self.swarm_tx.clone()));
    }

    /// Peers reach this node at `address`, which it gained while it runs:
    /// Identify sends it from now on, pushed to connected peers at once, and
    /// the Nostr announcer publishes it.
    fn advertise(&mut self, address: Multiaddr) {
        self.swarm.add_external_address(address.clone());
        self.push_identify();
        self.run_time_addresses.send_modify(|addresses| {
            if !addresses.contains(&address) {
                addresses.push(address);
            }
        });
    }

    /// Peers no longer reach this node at `address`, which it advertised.
    fn stop_advertising(&mut self, address: &Multiaddr) {
        self.swarm.remove_external_address(address);
        self.push_identify();
        self.run_time_addresses
            .send_modify(|addresses| addresses.retain(|known| known != address));
    }

    /// The I2P router opened this node's session at `address`, forwarding
    /// inbound streams to it.
    fn i2p_service_up(&mut self, address: Multiaddr) {
        info!("This node is reachable over I2P at {address}");
        self.advertise(address);
    }

    /// The I2P session at `address` closed: the node stops advertising it
    /// until the router opens it again.
    fn i2p_service_down(&mut self, address: &Multiaddr) {
        info!(
            "This node is no longer reachable over I2P at {address}, until the SAM bridge opens its session again"
        );
        self.stop_advertising(address);
    }

    /// Tor's control port made this node an onion service at `address`, which
    /// it advertises. Without a `tor_proxy`, onion peers are dialed through
    /// Tor's default SOCKS port from now on, as Bitcoin Cash Node does once
    /// the Tor control port answers, unless `onlynet` leaves onion out; so are
    /// the Nostr relays of a node that opens no clearnet connection of its
    /// own. The proxy is set before the announcer learns the address, so it
    /// publishes through Tor.
    fn onion_service_up(&mut self, address: Multiaddr) {
        info!("This node is reachable over Tor at {address}");
        if let Some(proxy) = &self.onion_proxy
            && proxy.set_if_unset(tor_control::DEFAULT_SOCKS_PROXY)
        {
            info!(
                "Dialing onion peers through Tor's SOCKS port at {}, as tor_proxy is not set",
                tor_control::DEFAULT_SOCKS_PROXY
            );
            self.outgoing_peer_target.set_onion_reachable();
        }
        self.advertise(address);
    }

    /// Tor removed this node's onion service at `address`, its control
    /// connection having closed: the node stops advertising it until the
    /// control port makes it again.
    fn onion_service_down(&mut self, address: &Multiaddr) {
        info!(
            "This node is no longer reachable over Tor at {address}, until Tor's control port answers again"
        );
        self.stop_advertising(address);
    }

    /// The node listens on `address` from now on, one of the host's own for a
    /// listener on all of them. A Yggdrasil one shows that the host is on
    /// Yggdrasil: the node dials peers there and advertises the address. Any
    /// other globally routable one becomes an external address, unless the
    /// operator configured some, the node announces no clearnet address
    /// (`onion_only`), as Bitcoin Cash Node with -discover=0, the node dials
    /// clearnet through Tor (`proxy_clearnet`), or `onlynet` leaves its
    /// network out.
    fn listen_address_up(&mut self, address: Multiaddr) {
        let is_ipv4 = matches!(address.iter().next(), Some(Protocol::Ip4(_)));
        if self.listen_port.is_none()
            && is_ipv4 == self.listens_on_ipv4
            && let Some(port) = address_filter::extract_tcp_port(&address)
        {
            info!("Resolved actual listen port: {port}");
            self.listen_port = Some(port);
            self.start_onion_service();
            self.start_i2p_session();
        }
        if yggdrasil::is_yggdrasil_multiaddr(&address) {
            self.yggdrasil.set_up(true);
            if self.announces_yggdrasil {
                info!("This node is reachable over Yggdrasil at {address}");
                self.advertise(address);
            }
        } else if !self.has_configured_external_address
            && !self.onion_only
            && !self.proxy_clearnet
            && address_filter::is_routable_multiaddr(&address)
            && self.outgoing_peer_target.reachable().allows(&address)
        {
            info!("Added routable listen address as external: {address}");
            self.swarm.add_external_address(address);
        }
    }

    /// The host lost `address`, on which the node listened: it is no longer
    /// an external address, and without another Yggdrasil one the node dials
    /// no peer there.
    fn listen_address_down(&mut self, address: &Multiaddr) {
        if yggdrasil::is_yggdrasil_multiaddr(address) {
            let has_another = self
                .swarm
                .listeners()
                .any(yggdrasil::is_yggdrasil_multiaddr);
            self.yggdrasil.set_up(has_another);
            if self.announces_yggdrasil {
                info!("This node is no longer reachable over Yggdrasil at {address}");
                self.stop_advertising(address);
            }
        } else if !self.has_configured_external_address {
            self.swarm.remove_external_address(address);
        }
    }

    /// Sends this node's Identify information to every connected peer now,
    /// rather than at its next periodic exchange.
    fn push_identify(&mut self) {
        let peers: Vec<PeerId> = self.swarm.connected_peers().copied().collect();
        self.swarm.behaviour_mut().identify.push(peers);
    }

    /// Asks the Nostr relays for announced peers and dials the newest few,
    /// while this node has fewer than `nostr_seeds::LOOKUP_BELOW_PEERS`
    /// peers.
    pub(crate) fn look_up_nostr_peers_if_short(&self) {
        let Some(seeds) = &self.nostr_seeds else {
            return;
        };
        let connected: HashSet<libp2p::PeerId> = self.swarm.connected_peers().copied().collect();
        if connected.len() >= nostr_seeds::LOOKUP_BELOW_PEERS {
            debug!(
                "Skipping the Nostr lookup, {} peers connected",
                connected.len()
            );
            return;
        }
        info!(
            "{} peers connected, asking {} Nostr relays for more",
            connected.len(),
            seeds.relays.len()
        );
        nostr_seeds::spawn_lookup(Arc::clone(seeds), connected, self.swarm_tx.clone());
    }

    /// Queries the DNS seeds and dials the returned addresses, unless a peer
    /// is already connected. The actor calls this after
    /// dns_seeds::dns_seed_delay and then every dns_seeds::ASK_SEEDS_EVERY.
    fn query_dns_seeds_if_isolated(&self) {
        let connected_peer_count = self.connection_tracker.connected_peer_count();
        match &self.dns_seeds {
            Some(seeds) if connected_peer_count == 0 => {
                info!("No peers connected, querying DNS seeds");
                dns_seeds::spawn_dns_seed_dials(seeds.clone(), self.swarm_tx.clone());
            }
            Some(_) => {
                debug!("Skipping DNS seeds, {connected_peer_count} peers already connected");
            }
            None => {}
        }
    }

    /// Dials the seed nodes by address, unless a peer is connected. The actor
    /// calls this after fixed_seeds::FIXED_SEED_DELAY and then every
    /// dns_seeds::ASK_SEEDS_EVERY.
    pub(crate) fn dial_fixed_seeds_if_isolated(&mut self) {
        let connected_peer_count = self.connection_tracker.connected_peer_count();
        let Some(seeds) = &self.fixed_seeds else {
            return;
        };
        if connected_peer_count > 0 {
            debug!("Skipping the seed addresses, {connected_peer_count} peers already connected");
            return;
        }
        let addresses =
            seeds.dial_addresses(self.outgoing_peer_target.reachable(), &self.blocked_ips);
        if addresses.is_empty() {
            debug!("No seed address is on a network this node dials");
            return;
        }
        info!(
            "No peers connected, dialing {} seed addresses",
            addresses.len()
        );
        for address in addresses {
            self.dial_seed(address);
        }
    }

    /// Returns a Vec of peer IDs that are currently connected to this node
    #[allow(dead_code)]
    pub fn connected_peers(&self) -> Vec<libp2p::PeerId> {
        self.swarm.connected_peers().cloned().collect()
    }

    /// Connected peers that share-chain traffic goes to: each sent a
    /// handshake and is not connected only through this node's lookup.
    pub fn share_chain_peers(&self) -> Vec<libp2p::PeerId> {
        self.swarm
            .connected_peers()
            .filter(|peer_id| self.request_response_handler.is_share_chain_peer(peer_id))
            .cloned()
            .collect()
    }

    /// Save the outgoing peer target's book (`peer_book`), unless the node
    /// keeps none. A failure is logged; the node goes on.
    pub(crate) fn save_peer_book(&self) {
        if let Some(path) = &self.peer_book_path
            && let Err(error) = peer_book::save(path, &self.outgoing_peer_target.saved_book())
        {
            warn!("{error}");
        }
    }

    #[allow(dead_code)]
    pub fn shutdown(&mut self) -> Result<(), Box<dyn Error>> {
        self.save_peer_book();
        if let Some(announcer) = self.nostr_announcer.take() {
            announcer.abort();
        }
        self.onion_service_task = None;
        self.i2p_session_task = None;
        for peer_id in self.swarm.connected_peers().cloned().collect::<Vec<_>>() {
            self.swarm.disconnect_peer_id(peer_id).unwrap_or_default();
        }
        Ok(())
    }

    /// Snapshot of P2P health counters for `/metrics`.
    pub(crate) fn p2p_health(&self) -> P2pHealth {
        let connected_peers = self.connection_tracker.connected_peer_count();
        let outgoing_peers = self.outgoing_peer_target.outgoing_peer_count();
        P2pHealth {
            connected_peers,
            outgoing_peers,
            incoming_peers: connected_peers.saturating_sub(outgoing_peers),
            outgoing_target_dials_total: self.outgoing_peer_target.dials_attempted_total(),
            connections_total: self.connection_tracker.connections_total(),
            ping_failures_total: self.connection_tracker.ping_failures_total(),
            connections_closed_unresponsive_total: self
                .connection_tracker
                .connections_closed_unresponsive_total(),
            connections_refused_total: self.connection_tracker.connections_refused_total(),
            outbound_failures_total: self.request_response_handler.outbound_failures_total(),
            inbound_failures_total: self.request_response_handler.inbound_failures_total(),
            responses_dropped_total: self.request_response_handler.responses_dropped_total(),
            response_queue_depth: self.request_response_handler.response_queue_depth(),
            share_relay: self.request_response_handler.share_relay(),
            share_rebuilds: self.request_response_handler.share_rebuilds(),
        }
    }

    /// Dial any configured dial_peers that are not connected and have no dial
    /// in flight. Called once from Node::new and then on the reconnect timer.
    /// Each started dial's ConnectionId is handed to the reconnector so the
    /// outcome can be matched back to it.
    fn attempt_reconnections(&mut self) {
        let connected_dial_addresses = self.connection_tracker.connected_dial_addresses();
        let addresses = self
            .peer_reconnector
            .addresses_to_reconnect(&connected_dial_addresses);
        for address in addresses {
            let dial_opts = DialOpts::unknown_peer_id().address(address.clone()).build();
            let connection_id = dial_opts.connection_id();
            match self.swarm.dial(dial_opts) {
                Ok(_) => {
                    info!("Dialing {address}");
                    self.peer_reconnector
                        .record_dial_started(&address, connection_id);
                }
                Err(error) => {
                    error!("Failed to redial {address}: {error}");
                    self.peer_reconnector.record_dial_failure(&address, &error);
                }
            }
        }
    }

    /// Dial one known peer while the node has fewer outgoing peers than
    /// target_outgoing_peers. Called on the outgoing target timer; see
    /// outgoing_peer_target for how the peer is chosen. The started dial's
    /// ConnectionId is handed to the target so its outcome can be matched
    /// back to it.
    fn dial_toward_outgoing_target(&mut self) {
        let network_info = self.swarm.network_info();
        let counters = network_info.connection_counters();
        let counts = OutgoingCounts {
            pending: counters.num_pending_outgoing(),
            established: counters.num_established_outgoing(),
        };
        let swarm = &self.swarm;
        let Some(dial) = self
            .outgoing_peer_target
            .next_dial(counts, |peer_id| swarm.is_connected(peer_id))
        else {
            return;
        };
        let dial_opts = DialOpts::peer_id(dial.peer_id)
            .addresses(dial.addresses.clone())
            .build();
        let connection_id = dial_opts.connection_id();
        match self.swarm.dial(dial_opts) {
            Ok(()) => {
                debug!(
                    "Dialing {} at {:?} toward the outgoing peer target",
                    dial.peer_id, dial.addresses
                );
                self.outgoing_peer_target
                    .record_dial_started(connection_id, dial);
            }
            // Another dial to the peer is in flight, or the connection limits
            // are full: neither is the peer's fault.
            Err(error @ (DialError::DialPeerConditionFalse(_) | DialError::Denied { .. })) => {
                debug!(
                    "Did not dial {} at {:?}: {error}",
                    dial.peer_id, dial.addresses
                );
            }
            Err(error) => {
                debug!(
                    "Failed to dial {} at {:?}: {error}",
                    dial.peer_id, dial.addresses
                );
                self.outgoing_peer_target.record_dial_failure(&dial.peer_id);
            }
        }
    }

    /// Close the connections Kademlia opened for lookups once no query needs
    /// them (see outgoing_peer_target), unless target_outgoing_peers is 0.
    /// Called on the outgoing target timer and when a Kademlia query ends.
    fn close_finished_lookups(&mut self) {
        if !self.outgoing_peer_target.has_target() {
            return;
        }
        let queries_running = self
            .swarm
            .behaviour()
            .kademlia
            .iter_queries()
            .next()
            .is_some();
        for connection_id in self.outgoing_peer_target.finished_lookups(queries_running) {
            if self.swarm.close_connection(connection_id) {
                debug!("Closing connection {connection_id}, which Kademlia opened for a lookup");
                self.outgoing_peer_target
                    .record_lookup_closing(connection_id);
            }
        }
    }

    /// Dial an address of a seed node, once, without reconnect tracking. The
    /// connection is the node's own, not a lookup to close.
    fn dial_seed(&mut self, address: Multiaddr) {
        let dial_opts = DialOpts::unknown_peer_id().address(address.clone()).build();
        let connection_id = dial_opts.connection_id();
        match self.swarm.dial(dial_opts) {
            Ok(()) => {
                info!("Dialed {address}");
                self.outgoing_peer_target
                    .record_seed_dial_started(connection_id);
            }
            Err(error) => debug!("Failed to dial {address}: {error}"),
        }
    }

    /// Dial a peer Nostr returned at all its addresses at once, keeping the
    /// first to answer, once and without reconnect tracking.
    fn dial_seed_peer(&mut self, peer_id: PeerId, addresses: Vec<Multiaddr>) {
        let dial_opts = DialOpts::peer_id(peer_id)
            .addresses(addresses.clone())
            .build();
        let connection_id = dial_opts.connection_id();
        match self.swarm.dial(dial_opts) {
            Ok(()) => {
                info!("Dialed {peer_id} at {addresses:?}");
                self.outgoing_peer_target
                    .record_seed_dial_started(connection_id);
            }
            Err(error) => debug!("Failed to dial {peer_id} at {addresses:?}: {error}"),
        }
    }

    /// Send a message to a specific peer
    pub fn send_to_peer(
        &mut self,
        peer_id: &libp2p::PeerId,
        message: Message,
    ) -> Result<(), Box<dyn Error>> {
        debug!("Sending message to peer: {peer_id}, message: {message:?}");
        self.swarm
            .behaviour_mut()
            .request_response
            .send_request(peer_id, message);
        Ok(())
    }

    /// Handle the command to get pplns shares from store
    pub fn handle_get_pplns_shares(
        &self,
        query: crate::command::GetPplnsShareQuery,
    ) -> Vec<SimplePplnsShare> {
        self.chain_store_handle.get_pplns_shares_filtered(
            Some(query.limit),
            query.start_time,
            query.end_time,
        )
    }

    /// Handle swarm events, these are events that are generated by the libp2p library
    pub fn handle_swarm_event(
        &mut self,
        event: SwarmEvent<P2PoolBehaviourEvent>,
    ) -> Result<(), Box<dyn Error>> {
        match event {
            SwarmEvent::NewListenAddr { address, .. } => {
                info!("Listening on {address:?}");
                self.listen_address_up(address);
                Ok(())
            }
            SwarmEvent::ExpiredListenAddr { address, .. } => {
                info!("No longer listening on {address:?}");
                self.listen_address_down(&address);
                Ok(())
            }
            SwarmEvent::ConnectionEstablished {
                peer_id,
                connection_id,
                endpoint,
                num_established,
                ..
            } => {
                self.peer_reconnector
                    .record_connection_established(connection_id);
                // A lookup only discovers addresses: with the target on, this
                // node sends no handshake on it, so it carries no share-chain
                // traffic and closing it cuts nothing.
                let lookup = self.outgoing_peer_target.record_connection_established(
                    peer_id,
                    connection_id,
                    &endpoint,
                ) && self.outgoing_peer_target.has_target();
                let is_dialed = endpoint.is_dialer() && !lookup;

                match self
                    .connection_tracker
                    .handle_established(peer_id, &endpoint)
                {
                    ConnectionAction::Block => {
                        let _ = self.swarm.disconnect_peer_id(peer_id);
                        return Ok(());
                    }
                    // A further connection to an already connected peer needs
                    // none of the per-peer setup: re-running add_peer would
                    // replace the peer's request service and drop its queue.
                    ConnectionAction::Accept(ref peer_info) if num_established.get() > 1 => {
                        info!(
                            "{:?} connection {} to already connected peer {} ({} open)",
                            peer_info.direction, connection_id, peer_id, num_established
                        );
                        if is_dialed {
                            self.request_response_handler.set_dialed(peer_id);
                        }
                        // A connection that is not a lookup, to a peer this
                        // node reached only through one, makes the peer a
                        // share-chain peer.
                        if !lookup && self.request_response_handler.clear_lookup_only(&peer_id) {
                            info!(
                                "Connection {connection_id} to lookup-only peer {peer_id} is not a lookup, sending the handshake"
                            );
                            if let Ok(handshake_message) = build_handshake_message(
                                &self.chain_store_handle,
                                self.message_version,
                            ) {
                                self.swarm.send_request(&peer_id, handshake_message);
                            }
                        }
                        return Ok(());
                    }
                    ConnectionAction::Accept(ref peer_info) if lookup => {
                        self.request_response_handler.set_lookup_only(peer_id);
                        debug!(
                            "{:?} connection {} to {} is a Kademlia lookup, no handshake",
                            peer_info.direction, connection_id, peer_id
                        );
                    }
                    ConnectionAction::Accept(ref peer_info) => {
                        if is_dialed {
                            self.request_response_handler.set_dialed(peer_id);
                        }
                        match build_handshake_message(
                            &self.chain_store_handle,
                            self.message_version,
                        ) {
                            Ok(handshake_message) => {
                                self.swarm.send_request(&peer_id, handshake_message);
                                debug!(
                                    "{:?} connection {} established, handshake sent to peer: {}",
                                    peer_info.direction, connection_id, peer_id
                                );
                            }
                            Err(error) => {
                                error!(
                                    "Failed to build handshake for peer {} on connection {}: {}",
                                    peer_id, connection_id, error
                                );
                            }
                        }
                    }
                }

                self.request_response_handler.add_peer(peer_id);
                let _ = self
                    .monitoring_event_sender
                    .send(MonitoringEvent::Peer(PeerResponse {
                        peer_id: peer_id.to_string(),
                        status: PeerStatus::Connected,
                    }));
                Ok(())
            }
            SwarmEvent::ConnectionClosed {
                peer_id,
                connection_id,
                num_established,
                cause,
                ..
            } => {
                self.connection_tracker.clear_ping_failures(connection_id);
                self.connection_tracker
                    .handle_closed(&peer_id, num_established);
                let closed_lookup = self
                    .outgoing_peer_target
                    .record_connection_closed(connection_id);
                let close_cause = connection_close_cause(cause.as_ref());
                if num_established > 0 {
                    info!(
                        "Closed connection {connection_id} to peer {peer_id} ({close_cause}), {num_established} still open"
                    );
                    return Ok(());
                }
                info!(
                    "Disconnected from peer: {peer_id} on connection {connection_id} ({close_cause})"
                );
                // A peer whose lookup connection this node closed is still up:
                // Kademlia keeps it in its routing table, as disconnected.
                if !closed_lookup {
                    self.swarm.behaviour_mut().remove_peer(&peer_id);
                }
                self.request_response_handler.remove_peer(&peer_id);
                let _ = self
                    .monitoring_event_sender
                    .send(MonitoringEvent::Peer(PeerResponse {
                        peer_id: peer_id.to_string(),
                        status: PeerStatus::Disconnected,
                    }));
                Ok(())
            }
            SwarmEvent::OutgoingConnectionError {
                peer_id,
                error,
                connection_id,
            } => {
                debug!(
                    "Failed to connect to peer: {peer_id:?}, error: {error}, connection_id: {connection_id}"
                );
                if is_decrypt_error(&error) {
                    warn!("Peer {peer_id:?}: {OTHER_RULES_HINT}");
                }
                self.peer_reconnector
                    .record_connection_failure(connection_id, &error);
                self.outgoing_peer_target
                    .record_connection_failure(connection_id);
                // Kademlia keeps a peer whose lookup connection this node
                // closed, and keeps an unreachable peer at its last address,
                // so a peer that has gone, or comes back under another ID,
                // would stay in the routing table, be handed to other nodes'
                // lookups and be dialed again by all of them. A peer the node
                // failed to reach, and has no connection to, is forgotten; a
                // live one is learned again from the next lookup that finds
                // it. A dial the node itself declined says nothing of the peer.
                if let Some(peer_id) = peer_id
                    && !self.swarm.is_connected(&peer_id)
                    && matches!(
                        error,
                        DialError::WrongPeerId { .. }
                            | DialError::Transport(_)
                            | DialError::NoAddresses
                    )
                {
                    debug!("Removing unreachable peer {peer_id} from the routing table");
                    self.swarm.behaviour_mut().remove_peer(&peer_id);
                }
                if matches!(error, DialError::Denied { .. }) {
                    self.connection_tracker.record_refused_connection();
                }
                Ok(())
            }
            // Counted so `/metrics` shows the connection limits at work; a
            // refusal is not logged above debug, since a peer can repeat it.
            SwarmEvent::IncomingConnectionError {
                connection_id,
                send_back_addr,
                error,
                peer_id,
                ..
            } => {
                if matches!(error, ListenError::Denied { .. }) {
                    self.connection_tracker.record_refused_connection();
                    debug!(
                        "Refused incoming connection {connection_id} from {peer_id:?} at {send_back_addr}: {error}"
                    );
                } else if is_decrypt_error(&error) {
                    warn!(
                        "Incoming connection {connection_id} from {send_back_addr} failed: {error}; {OTHER_RULES_HINT}"
                    );
                } else {
                    debug!(
                        "Incoming connection {connection_id} from {send_back_addr} failed: {error}"
                    );
                }
                Ok(())
            }
            SwarmEvent::Behaviour(event) => match event {
                P2PoolBehaviourEvent::Identify(identify_event) => {
                    self.handle_identify_event(identify_event);
                    Ok(())
                }
                P2PoolBehaviourEvent::Kademlia(kad_event) => {
                    self.handle_kademlia_event(kad_event);
                    Ok(())
                }
                P2PoolBehaviourEvent::Ping(ping_event) => {
                    self.handle_ping_event(ping_event);
                    Ok(())
                }
                P2PoolBehaviourEvent::RequestResponse(request_response_event) => self
                    .request_response_handler
                    .handle_event(request_response_event, &mut self.swarm),
            },
            _ => Ok(()),
        }
    }

    /// Handle identify events, these are events that are generated by the identify protocol
    fn handle_identify_event(&mut self, event: identify::Event) {
        match event {
            identify::Event::Received {
                peer_id,
                info,
                connection_id,
            } => {
                info!(
                    "Identified Peer {} on connection {} with protocol version {:?}",
                    peer_id, connection_id, info.protocol_version
                );
                self.connection_tracker
                    .record_identified(&peer_id, info.agent_version.clone());
                self.outgoing_peer_target
                    .learn_addresses(peer_id, &info.listen_addrs);
                // Add the peer's reachable advertised addresses to Kademlia:
                // routable IPs, onion and I2P addresses on networks the node
                // dials.
                let reachable = self.outgoing_peer_target.reachable();
                for addr in info.listen_addrs {
                    if address_filter::is_reachable(&addr, reachable) {
                        self.swarm
                            .behaviour_mut()
                            .kademlia
                            .add_address(&peer_id, addr.clone());
                    } else {
                        debug!(
                            "Skipping non-routable address {} from peer {}",
                            addr, peer_id
                        );
                    }
                }
                self.try_confirm_external_address(&info.observed_addr);
                if !self.has_bootstrapped_kad {
                    self.attempt_kademlia_bootstrap();
                }
            }
            _ => {
                debug!("Other identify event: {:?}", event);
            }
        }
    }

    /// Triggers a kademlia bootstrap query to discover peers in the DHT.
    /// Called once on first identify event and periodically thereafter.
    fn attempt_kademlia_bootstrap(&mut self) {
        match self.swarm.behaviour_mut().kademlia.bootstrap() {
            Ok(_) => {
                debug!("Started Kademlia bootstrap");
                self.has_bootstrapped_kad = true;
            }
            Err(error) => {
                warn!("Failed to bootstrap Kademlia: {error}");
            }
        }
    }

    /// Attempts to derive and confirm an external address from an identify
    /// observation: the observed IP with the port this node listens on at
    /// that IP version, the first of each version. It takes none of a version
    /// it does not listen on or only on loopback, where no peer gets in. An
    /// onion-only node takes none: the IP a peer saw is the one it hides. Nor
    /// does one with `proxy_clearnet`: the peers it dials see a Tor exit.
    fn try_confirm_external_address(&mut self, observed_addr: &Multiaddr) {
        if self.has_configured_external_address || self.onion_only || self.proxy_clearnet {
            return;
        }
        let is_same_version =
            |address: &&Multiaddr| address_filter::is_same_ip_version(address, observed_addr);
        let open_address = self.open_listen_addresses.iter().find(is_same_version);
        let Some(listen_port) = open_address.and_then(|address| {
            address_filter::extract_tcp_port(address).or_else(|| {
                // Port 0: the system chose one, which the listener names.
                let mut listeners = self.swarm.listeners();
                address_filter::extract_tcp_port(listeners.find(is_same_version)?)
            })
        }) else {
            debug!("Peer observed us as {observed_addr}, where no peer gets in");
            return;
        };
        let Some(external_addr) =
            address_filter::build_external_address(observed_addr, listen_port)
        else {
            debug!("Peer observed us as {observed_addr}, not usable as external address");
            return;
        };
        let has_one = self
            .swarm
            .external_addresses()
            .any(|known| address_filter::is_same_ip_version(known, &external_addr));
        if !has_one && self.outgoing_peer_target.reachable().allows(&external_addr) {
            info!("Detected external address from peer observation: {external_addr}");
            self.swarm.add_external_address(external_addr);
        }
    }

    /// Handle ping events from the libp2p ping protocol.
    /// Ping failures are logged; libp2p handles connection closure automatically.
    fn handle_ping_event(&mut self, event: libp2p::ping::Event) {
        match event.result {
            Ok(rtt) => {
                debug!("Ping to {} succeeded, rtt: {:?}", event.peer, rtt);
                self.connection_tracker.record_ping_rtt(&event.peer, rtt);
                self.connection_tracker
                    .clear_ping_failures(event.connection);
            }
            // The handler reports this once and then stops pinging; it says the
            // peer lacks the protocol, not that the connection is dead, so it is
            // not counted towards closing the connection.
            Err(Failure::Unsupported) => {
                warn!(
                    "Peer {} on connection {} does not support ping",
                    event.peer, event.connection
                );
            }
            Err(error) => {
                let failures = self
                    .connection_tracker
                    .record_ping_failure(event.connection);
                warn!(
                    "Ping to {} on connection {} failed ({failures} consecutive): {error}",
                    event.peer, event.connection
                );
                // A connection can negotiate yet fail to exchange messages
                // Close it so the reconnector dials a fresh one; only this connection,
                // not a healthy sibling to the peer.
                if failures >= PING_FAILURE_THRESHOLD {
                    warn!(
                        "Closing unresponsive connection {} to {} after {failures} ping failures",
                        event.connection, event.peer
                    );
                    self.connection_tracker
                        .clear_ping_failures(event.connection);
                    self.connection_tracker.record_unresponsive_close();
                    self.swarm.close_connection(event.connection);
                }
            }
        }
    }

    /// Handle kademlia events, these are events that are generated by the kademlia protocol
    fn handle_kademlia_event(&mut self, event: KademliaEvent) {
        match event {
            KademliaEvent::RoutingUpdated {
                peer,
                is_new_peer,
                addresses,
                bucket_range,
                old_peer,
            } => {
                debug!(
                    "Routing updated for peer: {peer}, is_new_peer: {is_new_peer}, addresses: {addresses:?}, bucket_range: {bucket_range:?}, old_peer: {old_peer:?}"
                );
                self.outgoing_peer_target
                    .learn_addresses(peer, addresses.iter());
            }
            KademliaEvent::OutboundQueryProgressed { result, step, .. } => {
                match result {
                    QueryResult::GetClosestPeers(Ok(ok)) => {
                        debug!("Got closest peers: {:?}", ok.peers);
                    }
                    QueryResult::GetClosestPeers(Err(err)) => {
                        error!("Failed to get closest peers: {err}");
                    }
                    _ => debug!("Other query result: {:?}", result),
                }
                if step.last {
                    self.close_finished_lookups();
                }
            }
            _ => debug!("Other Kademlia event: {:?}", event),
        }
    }
}

/// Describe why an established connection closed, for logging.
///
/// libp2p reports `None` for a successful active close, otherwise the I/O
/// error or keep-alive timeout that ended the connection. It does not report
/// which side initiated an active close. Only the I/O error kind is reported,
/// so peer addresses that some transports put in error messages never reach
/// the log.
fn connection_close_cause(cause: Option<&ConnectionError>) -> String {
    match cause {
        None => "active close".to_string(),
        Some(ConnectionError::KeepAliveTimeout) => "keep-alive timeout".to_string(),
        Some(ConnectionError::IO(io_error)) => format!("I/O error: {:?}", io_error.kind()),
    }
}

/// Logged beside a connection that failed with a Noise decrypt error. Each
/// node hashes its P2P protocol string into the Noise handshake as its
/// prologue (`network_prologue`), so two nodes whose strings differ fail the
/// handshake with `decrypt error` and nothing else says why: most often the
/// peer runs other share-chain rules, from an older or newer release.
pub(crate) const OTHER_RULES_HINT: &str = "the peer may run other share-chain rules: \
    nodes whose P2P protocol strings differ fail the Noise handshake with a decrypt \
    error. Compare the protocol string and share chain line each node logs at start \
    (docs/sharechain/rule-history.md)";

/// Whether `error`, or an error it wraps, is a Noise `decrypt error`. libp2p
/// writes a failed dial's or upgrade's whole cause chain into its message,
/// so the message is searched as well as the chain of sources.
pub(crate) fn is_decrypt_error(error: &(dyn Error + 'static)) -> bool {
    let mut cause = Some(error);
    while let Some(error) = cause {
        if error.to_string().contains("decrypt error") {
            return true;
        }
        cause = error.source();
    }
    false
}

/// This test verifies that dialing an unreachable peer does not hang indefinitely,
/// and that the libp2p Swarm emits a connection error within a reasonable timeout.
///
/// How it works:
/// - We configure the node to dial a local address on an unused TCP port (`127.0.0.1:65535`).
///   This port is almost certainly closed, so the TCP connection will either be refused immediately,
///   or will time out during the transport handshake phase.
/// - The Swarm is polled for events. We expect to receive a `SwarmEvent::OutgoingConnectionError`
///   within a few seconds.
/// - The test asserts that the error string contains either "timeout", "connection refused",
///   or "failed to negotiate transport protocol" (to cover all error variants libp2p might emit
///   for failed or timed-out dials).
/// - If no such event is received within the timeout window (e.g., 5 or 10 seconds), the test fails.
///
/// Why this is important:
/// - It ensures that the node’s dial logic and libp2p’s handshake timeout are working as intended,
///   and that attempts to connect to unreachable peers do not block or hang the node.
/// - This is critical for network robustness, as hanging dials can lead to resource exhaustion
///   or degraded peer connectivity in real-world deployments.
///
/// Note:
/// - The test does not require the error to be specifically a "timeout"; it accepts any connection
///   failure, since the exact error string may vary by OS and libp2p version.
/// - The test must not set connection limits (like `max_pending_outgoing`) to zero, or the dial
///   will be denied before it is attempted.
#[cfg(test)]
mod tests {
    use super::ChainStoreHandle;
    use super::P2PoolBehaviourEvent;
    use super::address_filter::{extract_tcp_port, is_same_ip_version};
    use super::base_transport;
    use super::connection_close_cause;
    use super::connection_tracker::BlockedIps;
    use super::dns_or_tcp_transport;
    use super::is_decrypt_error;
    use super::outgoing_peer_target::OutgoingPeerTarget;
    use super::peer_book;
    use super::yggdrasil::Yggdrasil;
    use crate::config::{
        ApiConfig, BitcoinCashNetwork, Chain, Config, ElectrumConfig, LoggingConfig, NetworkConfig,
        PeerNetwork, StoreConfig, StratumConfig,
    };
    use crate::monitoring_events::create_monitoring_event_channel;
    use crate::node::Node;
    use crate::node::p2p_message_handlers::receivers::block_receiver::create_block_receiver_channel;
    use crate::node::request_response_handler::block_fetcher::create_block_fetcher_channel;
    use crate::node::response_worker::create_response_worker_channel;
    use crate::node::validation_worker::create_validation_channel;
    use bitcoin::BlockHash;
    use bitcoin::hashes::Hash;
    use bitcoindrpc::BitcoinRpcConfig;
    use futures::StreamExt;
    use libp2p::core::transport::timeout::TransportTimeoutError;
    use libp2p::core::transport::{DialOpts as TransportDialOpts, PortUse, Transport};
    use libp2p::core::{ConnectedPoint, Endpoint};
    use libp2p::identify;
    use libp2p::identity::Keypair;
    use libp2p::multiaddr::Protocol;
    use libp2p::ping::Failure;
    use libp2p::swarm::{ConnectionError, ConnectionId, DialError, SwarmEvent};
    use libp2p::tcp::Config as TcpConfig;
    use libp2p::tcp::tokio::{TcpStream, Transport as TcpTransport};
    use libp2p::{Multiaddr, PeerId, TransportError};
    use std::collections::HashSet;
    use std::io;
    use std::num::NonZeroU32;
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use tokio::time::advance;

    #[tokio::test]
    async fn test_node_dial_timeout_does_not_hang() {
        // Use a local address that will refuse connections immediately
        let unreachable_peer = "/ip4/127.0.0.1/tcp/65535".to_string(); // Fast fail

        let mut network_config = NetworkConfig {
            listen_address: vec!["/ip4/127.0.0.1/tcp/0".to_string()],
            dial_peers: vec![],
            max_pending_incoming: 10,
            max_pending_outgoing: 10,
            max_established_incoming: 10,
            max_established_outgoing: 10,
            max_established_per_peer: 10,
            max_workbase_per_second: 10,
            max_userworkbase_per_second: 10,
            max_miningshare_per_second: 10,
            max_inventory_per_second: 10,
            max_transaction_per_second: 10,
            max_requests_per_second: 1,
            dial_timeout_secs: 2,
            blocked_ips: vec![],
            external_address: Vec::new(),
            dns_seed: false,
            tor_proxy: None,
            onion_only: false,
            listen_onion: false,
            tor_control: crate::config::DEFAULT_TOR_CONTROL.to_string(),
            tor_password: None,
            i2p_sam: None,
            listen_i2p: false,
            proxy_clearnet: false,
            onlynet: None,
            dns_seed_hosts: vec![],
            freedom_names_dns: None,
            fixed_seeds: Some(false),
            fixed_seed_addresses: vec![],
            node_key_path: None,
            ephemeral_node_key: true,
            nostr_relays: vec![],
            nostr_announce: false,
            target_outgoing_peers: 16,
            trusted_share: None,
        };
        network_config.dial_peers = vec![unreachable_peer];
        network_config.dial_timeout_secs = 2;

        let mut config = Config {
            network: network_config.clone(),
            bitcoinrpc: BitcoinRpcConfig {
                url: "http://localhost:8332".to_string(),
                username: "testuser".to_string(),
                password: "testpass".to_string(),
            },
            submit_nodes: vec![],
            store: StoreConfig {
                path: "test_chain.db".to_string(),
                pplns_ttl_days: 3,
                keep_whole_weak_shares: false,
            },

            stratum: StratumConfig::new_for_test_default(),
            logging: LoggingConfig {
                console: Some(true),
                level: "info".to_string(),
                file: Some("./p2pool.log".to_string()),
                stats_dir: "./logs/stats".to_string(),
            },
            api: ApiConfig {
                hostname: "127.0.0.1".to_string(),
                port: 3000,
                auth_user: None,
                auth_token: None,
                auth_password: None,
                cors_allowed: false,
                public_dashboard: false,
                web_root: None,
            },
            electrum: ElectrumConfig::default(),
            out_of_band: Default::default(),
            ignored_sv2_backward_compatible: false,
        };
        config.network = network_config;

        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_clone()
            .returning(ChainStoreHandle::default);

        let (block_fetcher_tx, _block_fetcher_rx) = create_block_fetcher_channel();
        let (validation_tx, _validation_rx) = create_validation_channel();
        let (block_receiver_handle, _block_receiver_rx) = create_block_receiver_channel();
        let monitoring_tx = create_monitoring_event_channel();
        let (response_worker_tx, _response_worker_rx) = create_response_worker_channel();
        let mut node = Node::new(
            config.clone(),
            chain_store_handle,
            block_fetcher_tx,
            validation_tx,
            block_receiver_handle,
            monitoring_tx,
            Arc::new(crate::shares::validation::MockDefaultShareValidator::default()),
            response_worker_tx,
            None,
        )
        .expect("Node initialization failed");

        //  Initiate the dial manually!
        let unreachable_peer_multiaddr: libp2p::Multiaddr =
            config.network.dial_peers[0].parse().unwrap();
        node.swarm
            .dial(unreachable_peer_multiaddr.clone())
            .expect("Dial failed to start");

        let start = Instant::now();
        let timeout = tokio::time::sleep(Duration::from_secs(5));
        tokio::pin!(timeout);

        loop {
            tokio::select! {
                event = node.swarm.next() => {
                    match event {
                        Some(SwarmEvent::OutgoingConnectionError { error, .. }) => {
                            let elapsed = start.elapsed();
                            let err_str = error.to_string();
                            let err_str_lower = err_str.to_lowercase();
                            assert!(
                                err_str_lower.contains("timeout")
                                    || err_str_lower.contains("connection refused")
                                    || err_str_lower
                                        .contains("failed to negotiate transport protocol"),
                                "Expected timeout or connection refused error, got: {err_str}"
                            );
                            assert!(
                                elapsed.as_secs_f32() <= 10.0,
                                "Dialing took too long: {elapsed:?}, expected ~10s"
                            );
                            break;
                        }
                        Some(_) => continue,
                        None => panic!("Swarm event stream ended unexpectedly"),
                    }
                }
                _ = &mut timeout => {
                    panic!("Test timed out after 5 seconds, dial timeout not triggered");
                }
            }
        }
    }

    /// The Noise handshake between two sockets whose prologues are
    /// `dialer_prologue` and `listener_prologue`: the dialer's result.
    async fn noise_dial(
        dialer_prologue: &str,
        listener_prologue: &str,
    ) -> Result<PeerId, libp2p::noise::Error> {
        use libp2p::core::upgrade::{InboundConnectionUpgrade, OutboundConnectionUpgrade};
        let noise = |prologue: &str| {
            libp2p::noise::Config::new(&libp2p::identity::Keypair::generate_ed25519())
                .unwrap()
                .with_prologue(prologue.as_bytes().to_vec())
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (dialed, accepted) =
            tokio::join!(tokio::net::TcpStream::connect(address), listener.accept());
        let (dialed, (accepted, _)) = (dialed.unwrap(), accepted.unwrap());
        let (dial, _listen) = tokio::join!(
            noise(dialer_prologue).upgrade_outbound(TcpStream(dialed), "/noise"),
            noise(listener_prologue).upgrade_inbound(TcpStream(accepted), "/noise"),
        );
        dial.map(|(peer_id, _)| peer_id)
    }

    /// A dial to a node on another protocol string fails with a Noise decrypt
    /// error, which the node recognises in the dial error the swarm reports
    /// and logs the other-rules hint for. The same strings shake hands, and
    /// a refused connection is not taken for a decrypt error.
    #[tokio::test]
    async fn a_dial_to_a_node_on_other_rules_is_recognised_by_its_decrypt_error() {
        let address: libp2p::Multiaddr = "/ip4/127.0.0.1/tcp/6886".parse().unwrap();
        let dial_error = |error: io::Error| {
            DialError::Transport(vec![(address.clone(), TransportError::Other(error))])
        };

        let mismatch = noise_dial("/p2pool/a", "/p2pool/b").await.unwrap_err();
        assert!(is_decrypt_error(&dial_error(io::Error::other(mismatch))));

        assert!(noise_dial("/p2pool/a", "/p2pool/a").await.is_ok());

        let refused = io::Error::from(io::ErrorKind::ConnectionRefused);
        assert!(!is_decrypt_error(&dial_error(refused)));
    }

    fn build_test_config(listen_address: &str, external_address: Option<String>) -> Config {
        Config {
            network: NetworkConfig {
                listen_address: if listen_address.is_empty() {
                    Vec::new()
                } else {
                    vec![listen_address.to_string()]
                },
                dial_peers: vec![],
                max_pending_incoming: 10,
                max_pending_outgoing: 10,
                max_established_incoming: 10,
                max_established_outgoing: 10,
                max_established_per_peer: 10,
                max_workbase_per_second: 10,
                max_userworkbase_per_second: 10,
                max_miningshare_per_second: 10,
                max_inventory_per_second: 10,
                max_transaction_per_second: 10,
                max_requests_per_second: 1,
                dial_timeout_secs: 2,
                blocked_ips: vec![],
                external_address: external_address.into_iter().collect(),
                dns_seed: false,
                tor_proxy: None,
                onion_only: false,
                listen_onion: false,
                tor_control: crate::config::DEFAULT_TOR_CONTROL.to_string(),
                tor_password: None,
                i2p_sam: None,
                listen_i2p: false,
                proxy_clearnet: false,
                onlynet: None,
                dns_seed_hosts: vec![],
                freedom_names_dns: None,
                fixed_seeds: Some(false),
                fixed_seed_addresses: vec![],
                node_key_path: None,
                ephemeral_node_key: true,
                nostr_relays: vec![],
                nostr_announce: false,
                target_outgoing_peers: 16,
                trusted_share: None,
            },
            bitcoinrpc: BitcoinRpcConfig {
                url: "http://localhost:8332".to_string(),
                username: "testuser".to_string(),
                password: "testpass".to_string(),
            },
            submit_nodes: vec![],
            store: StoreConfig {
                path: "test_chain.db".to_string(),
                pplns_ttl_days: 3,
                keep_whole_weak_shares: false,
            },
            stratum: StratumConfig::new_for_test_default(),
            logging: LoggingConfig {
                console: Some(true),
                level: "info".to_string(),
                file: Some("./p2pool.log".to_string()),
                stats_dir: "./logs/stats".to_string(),
            },
            api: ApiConfig {
                hostname: "127.0.0.1".to_string(),
                port: 3000,
                auth_user: None,
                auth_token: None,
                auth_password: None,
                cors_allowed: false,
                public_dashboard: false,
                web_root: None,
            },
            electrum: ElectrumConfig::default(),
            out_of_band: Default::default(),
            ignored_sv2_backward_compatible: false,
        }
    }

    fn build_test_node(config: Config) -> Node {
        try_build_test_node(config).expect("Node initialization failed")
    }

    fn try_build_test_node(config: Config) -> Result<Node, Box<dyn std::error::Error>> {
        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_clone()
            .returning(ChainStoreHandle::default);
        let (block_fetcher_tx, _block_fetcher_rx) = create_block_fetcher_channel();
        let (validation_tx, _validation_rx) = create_validation_channel();
        let (block_receiver_handle, _block_receiver_rx) = create_block_receiver_channel();
        let monitoring_tx = create_monitoring_event_channel();
        let (response_worker_tx, _response_worker_rx) = create_response_worker_channel();
        Node::new(
            config,
            chain_store_handle,
            block_fetcher_tx,
            validation_tx,
            block_receiver_handle,
            monitoring_tx,
            Arc::new(crate::shares::validation::MockDefaultShareValidator::default()),
            response_worker_tx,
            None,
        )
    }

    /// A node with `config` once it listens on all its addresses.
    async fn listening_node(config: Config) -> Node {
        let listen_addresses = config.network.listen_address.len();
        let mut node = build_test_node(config);
        tokio::time::timeout(Duration::from_secs(5), async {
            while node.swarm.listeners().count() < listen_addresses {
                node.swarm.select_next_some().await;
            }
        })
        .await
        .expect("the node listens on all its addresses");
        node
    }

    /// A `listening_node` whose loopback addresses count as open to peers from
    /// other computers, so that no test has to open a port.
    async fn visited_node(config: Config) -> Node {
        let mut node = listening_node(config).await;
        node.open_listen_addresses = node.swarm.listeners().cloned().collect();
        node
    }

    /// `address` with the port `node` listens on at that IP version.
    fn at_listen_port(node: &Node, address: &str) -> Multiaddr {
        let address: Multiaddr = address.parse().unwrap();
        let port = node
            .swarm
            .listeners()
            .find(|listener| is_same_ip_version(listener, &address))
            .and_then(extract_tcp_port)
            .expect("a listener at this IP version");
        address.with(Protocol::Tcp(port))
    }

    fn external_addresses(node: &Node) -> Vec<Multiaddr> {
        node.swarm.external_addresses().cloned().collect()
    }

    /// What the swarm reports once `node` listens on `address`.
    fn listening_on(address: &str) -> SwarmEvent<P2PoolBehaviourEvent> {
        SwarmEvent::NewListenAddr {
            listener_id: libp2p::core::transport::ListenerId::next(),
            address: address.parse().unwrap(),
        }
    }

    /// What the swarm reports once the host has lost `address`.
    fn no_longer_listening_on(address: &str) -> SwarmEvent<P2PoolBehaviourEvent> {
        SwarmEvent::ExpiredListenAddr {
            listener_id: libp2p::core::transport::ListenerId::next(),
            address: address.parse().unwrap(),
        }
    }

    /// End to end on regtest: node A announces its address on a relay, and
    /// node B, which knows no peer, finds A there and connects to it.
    #[tokio::test]
    async fn a_node_with_no_peers_finds_one_through_a_nostr_relay() {
        use crate::node::nostr_seeds::tests::spawn_relay;
        let (relay_url, relay) = spawn_relay().await;
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let regtest = |mut config: Config| {
            config.stratum.network = bitcoin::Network::Regtest;
            config.network.nostr_relays = vec![relay_url.clone()];
            config
        };
        let mut config_a = regtest(build_test_config(
            &format!("/ip4/127.0.0.1/tcp/{port}"),
            Some(format!("/ip4/127.0.0.1/tcp/{port}")),
        ));
        config_a.network.nostr_announce = true;
        let config_b = regtest(build_test_config("/ip4/127.0.0.1/tcp/0", None));

        let mut node_a = build_test_node(config_a);
        let mut node_b = build_test_node(config_b);
        let peer_a = *node_a.swarm.local_peer_id();
        assert!(node_b.nostr_seeds.as_ref().unwrap().announce.is_empty());
        node_a.start_nostr_announcer();

        let found = tokio::time::timeout(Duration::from_secs(20), async {
            let mut asked = false;
            loop {
                if !asked && !relay.events.lock().unwrap().is_empty() {
                    node_b.look_up_nostr_peers_if_short();
                    asked = true;
                }
                tokio::select! {
                    _ = node_a.swarm.select_next_some() => {}
                    event = node_b.swarm.select_next_some() => {
                        if let SwarmEvent::ConnectionEstablished { peer_id, .. } = event
                            && peer_id == peer_a
                        {
                            return;
                        }
                    }
                    Some(send) = node_b.swarm_rx.recv() => {
                        if let crate::node::SwarmSend::DialPeer(peer_id, addresses) = send {
                            node_b.dial_seed_peer(peer_id, addresses);
                        }
                    }
                    () = tokio::time::sleep(Duration::from_millis(50)) => {}
                }
            }
        })
        .await;

        assert!(found.is_ok(), "node B never connected to node A");
        node_a.shutdown().unwrap();
        assert!(node_a.nostr_announcer.is_none());
    }

    /// End to end on loopback: node A dials B, B dials C, and A's Kademlia
    /// lookup through B dials C. Once no query runs, A closes that lookup
    /// connection, keeps its dial_peer B, and keeps C in its routing table.
    #[tokio::test]
    async fn a_lookup_connection_closes_and_its_peer_stays_in_the_routing_table() {
        let listener_b = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let listener_c = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address_b = format!(
            "/ip4/127.0.0.1/tcp/{}",
            listener_b.local_addr().unwrap().port()
        );
        let address_c = format!(
            "/ip4/127.0.0.1/tcp/{}",
            listener_c.local_addr().unwrap().port()
        );
        drop((listener_b, listener_c));
        let mut config_c = build_test_config(&address_c, None);
        config_c.stratum.network = bitcoin::Network::Regtest;
        let mut node_c = build_test_node(config_c);
        let mut config_b = build_test_config(&address_b, None);
        config_b.stratum.network = bitcoin::Network::Regtest;
        config_b.network.dial_peers = vec![address_c];
        let mut node_b = build_test_node(config_b);
        let mut config_a = build_test_config("/ip4/127.0.0.1/tcp/0", None);
        config_a.stratum.network = bitcoin::Network::Regtest;
        config_a.network.dial_peers = vec![address_b];
        let mut node_a = build_test_node(config_a.clone());
        node_a.outgoing_peer_target =
            OutgoingPeerTarget::new(&config_a.network, BlockedIps::default())
                .with_lookup_settle(Duration::from_millis(300));
        node_a
            .chain_store_handle
            .expect_get_tip_height()
            .returning(|| Ok(None));
        node_a
            .chain_store_handle
            .expect_get_chain_tip()
            .returning(|| Ok(BlockHash::all_zeros()));
        let peer_a = *node_a.swarm.local_peer_id();
        let peer_b = *node_b.swarm.local_peer_id();
        let peer_c = *node_c.swarm.local_peer_id();

        let mut tick = tokio::time::interval(Duration::from_millis(100));
        let mut lookup_opened = false;
        let mut lookup_was_share_chain_peer = false;
        let mut c_got_a_request = false;
        let closed = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                tokio::select! {
                    event = node_a.swarm.select_next_some() => {
                        let mut lookup_closed = false;
                        match &event {
                            SwarmEvent::ConnectionEstablished { peer_id, endpoint, .. }
                                if *peer_id == peer_c =>
                            {
                                assert!(endpoint.is_dialer(), "A dials C for its lookup");
                                lookup_opened = true;
                            }
                            SwarmEvent::ConnectionClosed { peer_id, .. } if *peer_id == peer_c => {
                                lookup_closed = lookup_opened;
                            }
                            _ => {}
                        }
                        node_a.handle_swarm_event(event).unwrap();
                        lookup_was_share_chain_peer |=
                            node_a.share_chain_peers().contains(&peer_c);
                        if lookup_closed {
                            return;
                        }
                    }
                    _ = node_b.swarm.select_next_some() => {}
                    event = node_c.swarm.select_next_some() => {
                        // A sends nothing of the share chain on its lookup.
                        if let SwarmEvent::Behaviour(P2PoolBehaviourEvent::RequestResponse(
                            libp2p::request_response::Event::Message {
                                peer,
                                message: libp2p::request_response::Message::Request { .. },
                                ..
                            },
                        )) = &event
                        {
                            c_got_a_request |= *peer == peer_a;
                        }
                    }
                    _ = tick.tick() => node_a.close_finished_lookups(),
                }
            }
        })
        .await;
        assert!(
            !c_got_a_request,
            "A sends no handshake or request on its lookup"
        );
        assert!(
            !lookup_was_share_chain_peer,
            "share-chain traffic never goes to a lookup-only peer"
        );

        assert!(closed.is_ok(), "A never closed its lookup connection to C");
        assert!(node_a.swarm.is_connected(&peer_b), "the dial_peer stays");
        assert!(!node_a.swarm.is_connected(&peer_c));
        let routing_table_has_c = node_a
            .swarm
            .behaviour_mut()
            .kademlia
            .kbuckets()
            .any(|bucket| {
                bucket
                    .iter()
                    .any(|entry| *entry.node.key.preimage() == peer_c)
            });
        assert!(routing_table_has_c, "C stays in A's routing table");
    }

    /// End to end on loopback, one connection allowed per peer: B dials A,
    /// dials A again, and B's connection limits refuse the second connection.
    /// Every request B then sends A is answered. With request-response asked
    /// before the limits, it kept the refused connection, and each request it
    /// routed there got no answer, no timeout and no failure (swarm run
    /// 44468164275, where restarted nodes lost most of their requests so).
    #[tokio::test]
    async fn every_request_is_answered_after_the_limits_refuse_a_connection() {
        use crate::node::messages::{GetData, Message};
        use libp2p::request_response;
        use libp2p::swarm::dial_opts::{DialOpts, PeerCondition};
        use std::collections::HashSet;

        const REQUESTS: usize = 20;
        let listener_a = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address_a = format!(
            "/ip4/127.0.0.1/tcp/{}",
            listener_a.local_addr().unwrap().port()
        );
        drop(listener_a);
        let mut config_a = build_test_config(&address_a, None);
        config_a.stratum.network = bitcoin::Network::Regtest;
        config_a.network.max_established_per_peer = 1;
        let mut node_a = build_test_node(config_a);
        let mut config_b = build_test_config("/ip4/127.0.0.1/tcp/0", None);
        config_b.stratum.network = bitcoin::Network::Regtest;
        config_b.network.max_established_per_peer = 1;
        let mut node_b = build_test_node(config_b);
        let peer_a = *node_a.swarm.local_peer_id();
        let address_a: Multiaddr = address_a.parse().unwrap();
        let dial_a = || {
            DialOpts::peer_id(peer_a)
                .addresses(vec![address_a.clone()])
                .condition(PeerCondition::Always)
                .allocate_new_port()
                .build()
        };

        let mut second_dial_refused = false;
        let mut pending: HashSet<request_response::OutboundRequestId> = HashSet::new();
        let mut answered = 0;
        let outcome = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                tokio::select! {
                    event = node_a.swarm.select_next_some() => match event {
                        SwarmEvent::NewListenAddr { .. } => node_b.swarm.dial(dial_a()).unwrap(),
                        SwarmEvent::Behaviour(P2PoolBehaviourEvent::RequestResponse(
                            request_response::Event::Message {
                                message: request_response::Message::Request { channel, .. },
                                ..
                            },
                        )) => {
                            let _ = node_a
                                .swarm
                                .behaviour_mut()
                                .request_response
                                .send_response(channel, Message::Ack);
                        }
                        _ => {}
                    },
                    event = node_b.swarm.select_next_some() => match event {
                        SwarmEvent::ConnectionEstablished { peer_id, .. } if peer_id == peer_a => {
                            node_b.swarm.dial(dial_a()).unwrap();
                        }
                        SwarmEvent::OutgoingConnectionError {
                            error: DialError::Denied { .. },
                            ..
                        } => {
                            second_dial_refused = true;
                            for _ in 0..REQUESTS {
                                let request = Message::GetData(GetData::Block(BlockHash::all_zeros()));
                                pending.insert(
                                    node_b
                                        .swarm
                                        .behaviour_mut()
                                        .request_response
                                        .send_request(&peer_a, request),
                                );
                            }
                        }
                        SwarmEvent::Behaviour(P2PoolBehaviourEvent::RequestResponse(
                            request_response::Event::Message {
                                message: request_response::Message::Response { request_id, .. },
                                ..
                            },
                        )) => {
                            pending.remove(&request_id);
                            answered += 1;
                        }
                        SwarmEvent::Behaviour(P2PoolBehaviourEvent::RequestResponse(
                            request_response::Event::OutboundFailure { request_id, .. },
                        )) => {
                            pending.remove(&request_id);
                        }
                        _ => {}
                    },
                }
                if second_dial_refused && pending.is_empty() {
                    return;
                }
            }
        })
        .await;

        assert!(
            second_dial_refused,
            "B's limits refuse the second connection"
        );
        assert!(
            outcome.is_ok(),
            "{} of {REQUESTS} requests got no answer, timeout or failure",
            pending.len()
        );
        assert_eq!(answered, REQUESTS, "every request is answered");
    }

    /// A node saves the peers it knows beside its store, and a node started
    /// again on that store knows them; an ephemeral node writes no book.
    #[tokio::test]
    async fn a_restarted_node_knows_the_peers_it_saved() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = build_test_config("/ip4/127.0.0.1/tcp/0", None);
        config.store.path = dir.path().join("store.db").display().to_string();
        config.network.ephemeral_node_key = false;
        let peer = PeerId::random();

        let mut node = build_test_node(config.clone());
        node.outgoing_peer_target
            .learn_addresses(peer, [&"/ip4/1.2.3.4/tcp/6884".parse().unwrap()]);
        node.save_peer_book();
        let book = dir.path().join(crate::config::DEFAULT_PEER_BOOK_FILE);
        assert!(book.exists());
        drop(node);

        let restarted = build_test_node(config.clone());
        assert!(
            restarted
                .outgoing_peer_target
                .saved_book()
                .peers
                .iter()
                .any(|saved| saved.peer_id == peer.to_string())
        );

        std::fs::remove_file(&book).unwrap();
        config.network.ephemeral_node_key = true;
        build_test_node(config).save_peer_book();
        assert!(!book.exists());
    }

    /// Two nodes whose stores share a directory share the default key file.
    /// The second is refused at start while the first runs, where it used to
    /// take the first one's peer ID; with a key of its own it is still refused
    /// on the peer book beside the stores. In its own directory, or once the
    /// first has stopped, it starts.
    #[tokio::test]
    async fn a_second_node_in_one_directory_is_refused_while_the_first_runs() {
        let dir = tempfile::tempdir().unwrap();
        let mut first_config = build_test_config("/ip4/127.0.0.1/tcp/0", None);
        first_config.store.path = dir.path().join("store-a.db").display().to_string();
        first_config.network.ephemeral_node_key = false;
        let mut second_config = first_config.clone();
        second_config.store.path = dir.path().join("store-b.db").display().to_string();

        let refusal = |config: Config| match try_build_test_node(config) {
            Ok(_) => panic!("a second node started beside the first"),
            Err(error) => error.to_string(),
        };

        let first = build_test_node(first_config);
        let error = refusal(second_config.clone());
        assert!(
            error.contains("Another node is running on the node key"),
            "{error}"
        );

        let mut own_key = second_config.clone();
        own_key.network.node_key_path =
            Some(dir.path().join("b.p2p_node_key").display().to_string());
        let error = refusal(own_key);
        assert!(
            error.contains("Another node keeps its peer list"),
            "{error}"
        );

        let mut own_directory = second_config.clone();
        own_directory.store.path = dir.path().join("b").join("store.db").display().to_string();
        let second = build_test_node(own_directory);
        assert_ne!(first.swarm.local_peer_id(), second.swarm.local_peer_id());

        let first_peer = *first.swarm.local_peer_id();
        drop(first);
        let after = build_test_node(second_config);
        assert_eq!(*after.swarm.local_peer_id(), first_peer);
    }

    /// A node restarted on the same key file has the same peer ID; one with
    /// `ephemeral_node_key` gets a new one each start.
    #[tokio::test]
    async fn a_restarted_node_keeps_its_peer_id() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = build_test_config("/ip4/127.0.0.1/tcp/0", None);
        config.store.path = dir.path().join("store.db").display().to_string();
        config.network.ephemeral_node_key = false;

        let first = *build_test_node(config.clone()).swarm.local_peer_id();
        assert!(
            dir.path()
                .join(crate::config::DEFAULT_NODE_KEY_FILE)
                .exists()
        );
        let restarted = *build_test_node(config.clone()).swarm.local_peer_id();
        assert_eq!(first, restarted);

        config.network.ephemeral_node_key = true;
        let ephemeral = *build_test_node(config.clone()).swarm.local_peer_id();
        let ephemeral_again = *build_test_node(config).swarm.local_peer_id();
        assert_ne!(ephemeral, first);
        assert_ne!(ephemeral, ephemeral_again);
    }

    #[tokio::test]
    async fn test_config_external_address_is_added_to_swarm() {
        let config = build_test_config(
            "/ip4/127.0.0.1/tcp/0",
            Some("/ip4/203.0.113.5/tcp/6884".to_string()),
        );
        let node = build_test_node(config);

        let external_addrs: Vec<_> = node.swarm.external_addresses().cloned().collect();
        let expected: libp2p::Multiaddr = "/ip4/203.0.113.5/tcp/6884".parse().unwrap();
        assert!(
            external_addrs.contains(&expected),
            "Expected external address {expected} not found in {external_addrs:?}"
        );
    }

    /// The Tor Project's own v3 onion service.
    const TOR_PROJECT_ONION: &str = "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid";

    /// An onion-only node stops at start on an IP `external_address`, which
    /// would announce what it hides, and starts on an onion one.
    #[tokio::test]
    async fn an_onion_only_node_refuses_an_ip_external_address() {
        let mut config = build_test_config(
            "/ip4/127.0.0.1/tcp/0",
            Some("/ip4/203.0.113.5/tcp/6884".to_string()),
        );
        config.network.onion_only = true;
        let error = match try_build_test_node(config.clone()) {
            Ok(_) => panic!("an onion-only node started with an IP external_address"),
            Err(error) => error.to_string(),
        };
        assert!(
            error.contains("not an /onion3 or /garlic32 address"),
            "{error}"
        );

        for external_address in [
            format!("/onion3/{TOR_PROJECT_ONION}:6884"),
            format!("/garlic32/{I2P_ADDRESS}"),
        ] {
            config.network.external_address = vec![external_address.clone()];
            let node = build_test_node(config.clone());
            assert_eq!(
                external_addresses(&node),
                vec![external_address.parse::<Multiaddr>().unwrap()]
            );
        }
    }

    /// A 52-character I2P address (the base32 of a 32-byte hash).
    const I2P_ADDRESS: &str = "ukeu3k5oycgaauneqgtnvselmt4yemvoilkln7jpvamvfx7dnkdq";

    /// The I2P session the router opens is advertised and handed to the
    /// Nostr announcer while it is up, and taken away when it closes.
    #[tokio::test]
    async fn an_i2p_session_is_advertised_while_it_is_up() {
        let mut node = build_test_node(build_test_config("/ip4/127.0.0.1/tcp/0", None));
        let address: Multiaddr = format!("/garlic32/{I2P_ADDRESS}").parse().unwrap();
        let mut announced = node.run_time_addresses.subscribe();

        node.i2p_service_up(address.clone());
        assert!(
            node.swarm
                .external_addresses()
                .any(|known| *known == address)
        );
        assert_eq!(*announced.borrow_and_update(), vec![address.clone()]);

        node.i2p_service_down(&address);
        assert!(
            !node
                .swarm
                .external_addresses()
                .any(|known| *known == address)
        );
        assert!(announced.borrow_and_update().is_empty());
    }

    /// An I2P-only node (`onlynet = ["i2p"]`) dials I2P peers alone and
    /// announces only I2P addresses; it accepts I2P peers once it knows its
    /// listen port, and without `i2p_sam` it does not start.
    #[tokio::test]
    async fn an_i2p_only_node_dials_and_announces_only_i2p() {
        let mut config = build_test_config("/ip4/127.0.0.1/tcp/0", None);
        config.network.onlynet = Some(vec![PeerNetwork::I2p]);
        assert!(config.validate_tor_proxy().is_err(), "i2p needs i2p_sam");
        config.network.i2p_sam = Some("127.0.0.1:1".to_string());
        config.network.listen_i2p = true;
        config.validate_tor_proxy().unwrap();
        let node = build_test_node(config);
        assert!(node.onion_only, "an onlynet without IPv4 and IPv6");
        assert!(node.accepts_i2p());
        let reachable = node.outgoing_peer_target.reachable();
        let i2p: Multiaddr = format!("/garlic32/{I2P_ADDRESS}").parse().unwrap();
        assert!(reachable.allows(&i2p));
        assert!(!reachable.allows(&"/ip4/93.184.216.34/tcp/6884".parse().unwrap()));
        assert!(super::address_filter::is_reachable(&i2p, reachable));
        assert_eq!(
            super::address_filter::network_group(&i2p),
            Some(super::address_filter::NetworkGroup::I2p(0xa))
        );
    }

    /// A node makes an IP its external address from a peer's observation or
    /// from a routable listen address; an onion-only node from neither.
    #[tokio::test]
    async fn an_onion_only_node_takes_no_ip_as_its_external_address() {
        let observed: Multiaddr = "/ip4/93.184.216.34/tcp/54321".parse().unwrap();
        for onion_only in [false, true] {
            let mut config = build_test_config("/ip4/127.0.0.1/tcp/0", None);
            config.network.onion_only = onion_only;

            let mut observed_node = visited_node(config.clone()).await;
            observed_node.try_confirm_external_address(&observed);

            let mut routable_node = build_test_node(config);
            routable_node
                .handle_swarm_event(listening_on("/ip4/93.184.216.34/tcp/6884"))
                .unwrap();

            for node in [&observed_node, &routable_node] {
                assert_eq!(
                    node.swarm.external_addresses().count(),
                    usize::from(!onion_only),
                    "onion_only {onion_only}"
                );
            }
        }
    }

    /// End to end on loopback: B dials A and reads A's addresses from
    /// Identify. A sends the address it announces alone, not the ones it
    /// listens on, `onion_only` or not: with an onion `external_address` they
    /// would name the host behind it.
    #[tokio::test]
    async fn a_node_sends_only_what_it_announces_through_identify() {
        let onion: Multiaddr = format!("/onion3/{TOR_PROJECT_ONION}:6884").parse().unwrap();
        for onion_only in [false, true] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let address_a = format!(
                "/ip4/127.0.0.1/tcp/{}",
                listener.local_addr().unwrap().port()
            );
            drop(listener);
            let mut config_a = build_test_config(&address_a, Some(onion.to_string()));
            config_a.network.onion_only = onion_only;
            let mut node_a = build_test_node(config_a);
            let mut config_b = build_test_config("/ip4/127.0.0.1/tcp/0", None);
            config_b.network.dial_peers = vec![address_a.clone()];
            let mut node_b = build_test_node(config_b);
            let peer_a = *node_a.swarm.local_peer_id();

            let sent = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    tokio::select! {
                        _ = node_a.swarm.select_next_some() => {}
                        event = node_b.swarm.select_next_some() => {
                            if let SwarmEvent::Behaviour(P2PoolBehaviourEvent::Identify(
                                identify::Event::Received { peer_id, info, .. },
                            )) = event
                                && peer_id == peer_a
                            {
                                return info.listen_addrs;
                            }
                        }
                    }
                }
            })
            .await
            .expect("B never identified A");

            assert_eq!(
                sent,
                std::slice::from_ref(&onion),
                "onion_only {onion_only}"
            );
        }
    }

    /// The onion service Tor's control port makes is advertised, and handed
    /// to the Nostr announcer, while it is up, and no longer once it is gone.
    /// Once it is up, a node without a `tor_proxy` dials onion peers through
    /// Tor's default SOCKS port, and still learns its IP address.
    #[tokio::test]
    async fn an_onion_service_is_advertised_while_it_is_up() {
        let mut node = build_test_node(build_test_config("/ip4/127.0.0.1/tcp/0", None));
        let proxy = super::onion::OnionProxy::new(None);
        node.onion_proxy = Some(proxy.clone());
        let mut announced = node.run_time_addresses.subscribe();
        let address: Multiaddr = format!("/onion3/{TOR_PROJECT_ONION}:6884").parse().unwrap();
        assert!(!node.outgoing_peer_target.reachable().allows(&address));

        node.onion_service_up(address.clone());
        assert!(
            node.swarm
                .external_addresses()
                .any(|known| *known == address)
        );
        assert_eq!(*announced.borrow_and_update(), vec![address.clone()]);
        assert!(node.outgoing_peer_target.reachable().allows(&address));
        assert!(
            !proxy.set_if_unset("127.0.0.1:9150"),
            "Tor's default SOCKS port is set"
        );

        node.onion_service_down(&address);
        assert_eq!(node.swarm.external_addresses().count(), 0);
        assert!(announced.borrow_and_update().is_empty());
    }

    /// An onion-only node (`onlynet = ["onion"]`, no `tor_proxy`) whose
    /// onion service comes from the Tor control port. Before the service is
    /// up it has no proxy, dials no onion peer and reaches no Nostr relay.
    /// Once it is up the node dials onion peers and reaches its relays
    /// through the default Tor SOCKS port and announces the service on
    /// Nostr. It never dials an IP peer and, as with `onion_only`, takes no
    /// IP from what peers observe.
    #[tokio::test]
    async fn an_onion_only_node_uses_the_tor_socks_port_once_its_service_is_up() {
        let mut config = build_test_config("/ip4/127.0.0.1/tcp/0", None);
        config.network.onlynet = Some(vec![PeerNetwork::Onion]);
        config.network.listen_onion = true;
        config.network.nostr_relays = vec!["wss://relay.example".to_string()];
        config.network.nostr_announce = true;
        let mut node = listening_node(config).await;
        let proxy = node
            .onion_proxy
            .clone()
            .expect("the onion service brings a proxy");
        let seeds = Arc::clone(node.nostr_seeds.as_ref().expect("Nostr through Tor"));
        let address: Multiaddr = format!("/onion3/{TOR_PROJECT_ONION}:6884").parse().unwrap();
        let ip: Multiaddr = "/ip4/93.184.216.34/tcp/6884".parse().unwrap();
        assert_eq!(proxy.get(), None);
        assert!(!node.outgoing_peer_target.reachable().allows(&address));
        assert!(seeds.announce_route().is_err());
        assert!(node.onion_only, "an onlynet without IPv4 and IPv6");

        node.onion_service_up(address.clone());
        let socks_port = super::tor_control::DEFAULT_SOCKS_PROXY;
        assert_eq!(proxy.get().as_deref(), Some(socks_port));
        assert!(node.outgoing_peer_target.reachable().allows(&address));
        assert!(!node.outgoing_peer_target.reachable().allows(&ip));
        assert_eq!(seeds.announce_route(), Ok(Some(socks_port.to_string())));
        assert_eq!(seeds.addresses(std::slice::from_ref(&address)).len(), 1);

        let observed: Multiaddr = "/ip4/93.184.216.34/tcp/54321".parse().unwrap();
        node.try_confirm_external_address(&observed);
        assert_eq!(external_addresses(&node), vec![address]);
    }

    /// The peers a `proxy_clearnet` node dials see a Tor exit, so it takes
    /// no external address from what they observe, as `-proxy` sets
    /// `-discover=0` in Bitcoin Cash Node.
    #[tokio::test]
    async fn a_proxy_clearnet_node_takes_no_observed_address() {
        let mut config = build_test_config("/ip4/127.0.0.1/tcp/0", None);
        config.network.tor_proxy = Some("127.0.0.1:9050".to_string());
        config.network.proxy_clearnet = true;
        let mut node = visited_node(config).await;
        let observed: Multiaddr = "/ip4/93.184.216.34/tcp/54321".parse().unwrap();
        node.try_confirm_external_address(&observed);
        assert_eq!(node.swarm.external_addresses().count(), 0);
    }

    #[tokio::test]
    async fn test_dns_seeds_enabled_on_network_with_seeds() {
        let mut config = build_test_config("", None);
        config.stratum.network = bitcoin::Network::Testnet4;
        config.network.dns_seed = true;
        let node = build_test_node(config);

        assert!(node.dns_seeds.is_some());
    }

    #[tokio::test]
    async fn test_dns_seeds_disabled_by_config() {
        let mut config = build_test_config("", None);
        config.stratum.network = bitcoin::Network::Testnet4;
        config.network.dns_seed = false;
        let node = build_test_node(config);

        assert!(node.dns_seeds.is_none());
    }

    /// A Bitcoin Cash node with `dns_seed` on gets its own network's seeds,
    /// never Bitcoin's, even on a `stratum.network` that has Bitcoin seeds:
    /// those seeds are Bitcoin nodes.
    #[tokio::test]
    async fn test_a_bitcoin_cash_node_gets_its_own_seeds_not_bitcoins() {
        let mut config = build_test_config("", None);
        config.stratum.chain = Chain::BitcoinCash;
        config.stratum.bitcoin_cash_network = Some(BitcoinCashNetwork::Chipnet);
        config.stratum.network = bitcoin::Network::Testnet4;
        config.network.dns_seed = true;
        let node = build_test_node(config);

        assert_eq!(
            node.dns_seeds,
            super::dns_seeds::dns_seeds_for_bitcoin_cash(BitcoinCashNetwork::Chipnet)
        );
        assert_ne!(
            node.dns_seeds,
            super::dns_seeds::dns_seeds_for_network(bitcoin::Network::Testnet4)
        );
    }

    /// A node that does not listen still dials its configured peers.
    #[tokio::test]
    async fn test_dial_peers_are_dialed_without_listen_address() {
        let mut config = build_test_config("", None);
        config.network.dial_peers = vec!["/ip4/127.0.0.1/tcp/65535".to_string()];
        let node = build_test_node(config);

        assert_eq!(
            node.swarm
                .network_info()
                .connection_counters()
                .num_pending_outgoing(),
            1
        );
    }

    /// Without a usable system resolver config the node falls back to plain
    /// TCP: `/ip4` dials are accepted and `/dns` dials are refused, instead of
    /// the node failing to start.
    #[tokio::test]
    async fn test_dns_or_tcp_transport_falls_back_to_tcp_without_resolver_config() {
        let mut transport = dns_or_tcp_transport::<TcpTransport>(
            Err(io::Error::other("no nameservers found in config")),
            TcpTransport::new(TcpConfig::default()),
        );
        let dial_opts = TransportDialOpts {
            role: Endpoint::Dialer,
            port_use: PortUse::New,
        };

        let ip_address: Multiaddr = "/ip4/127.0.0.1/tcp/65535".parse().unwrap();
        assert!(transport.dial(ip_address, dial_opts).is_ok());

        let dns_address: Multiaddr = "/dns4/localhost/tcp/65535".parse().unwrap();
        assert!(matches!(
            transport.dial(dns_address, dial_opts),
            Err(TransportError::MultiaddrNotSupported(_))
        ));
    }

    /// A dial_peer hostname that resolves to a blocked IP is refused by the
    /// transport before any TCP connection is opened. The listener stands in
    /// for the peer: it must never see a connection.
    #[tokio::test]
    async fn test_dns_dial_to_blocked_ip_is_refused_before_connecting() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut config = build_test_config("", None);
        config.network.dial_peers = vec![format!("/dns4/localhost/tcp/{port}")];
        config.network.blocked_ips = vec!["127.0.0.1".to_string()];
        let mut node = build_test_node(config);

        let dial_error = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(SwarmEvent::OutgoingConnectionError { error, .. }) =
                    node.swarm.next().await
                {
                    return error;
                }
            }
        })
        .await
        .expect("Dial should fail");

        assert!(
            tokio::time::timeout(Duration::from_millis(200), listener.accept())
                .await
                .is_err(),
            "No TCP connection should reach a blocked IP, dial error: {dial_error}"
        );
    }

    /// TCP connects to the last IP address of what it is given. Named behind
    /// a Yggdrasil address, a clearnet host would learn the IP and the peer ID
    /// of a node that opens no clearnet connection.
    #[tokio::test]
    async fn a_host_behind_a_yggdrasil_address_is_refused_before_connecting() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let network = NetworkConfig {
            onlynet: Some(vec![PeerNetwork::Yggdrasil]),
            ..NetworkConfig::default()
        };
        let mut transport = base_transport(
            TcpConfig::default(),
            &network,
            BlockedIps::default(),
            None,
            None,
            Yggdrasil::new(true),
            false,
        );
        let dial_opts = TransportDialOpts {
            role: Endpoint::Dialer,
            port_use: PortUse::New,
        };

        let address: Multiaddr = format!("/ip6/201:2345:6789::1/tcp/1/ip4/127.0.0.1/tcp/{port}")
            .parse()
            .unwrap();
        assert!(matches!(
            transport.dial(address, dial_opts),
            Err(TransportError::MultiaddrNotSupported(_))
        ));
    }

    /// A peer that accepts TCP but never answers the protocol handshake
    /// makes the dial fail at dial_timeout_secs, set on the swarm with
    /// with_connection_timeout in place of the libp2p builder default of
    /// 10 seconds. A 2s setting keeps the test short and still fails if
    /// the default is back in force.
    #[tokio::test]
    async fn test_dial_times_out_at_dial_timeout_secs_not_builder_default() {
        //* Silent peer: accepts the TCP connection, then holds it without
        //* ever answering multistream-select, so only a timeout ends the dial
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let silent_peer = tokio::spawn(async move {
            let (_held_stream, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(30)).await;
        });
        let mut config = build_test_config("", None);
        config.network.dial_peers = vec![format!("/ip4/127.0.0.1/tcp/{port}")];
        config.network.dial_timeout_secs = 2;
        let start = Instant::now();
        let mut node = build_test_node(config);

        //* Wait at most 5s for the dial error. A swarm still on the 10s
        //* builder default would not fail the dial in time, so the test fails
        let dial_error = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(SwarmEvent::OutgoingConnectionError { error, .. }) =
                    node.swarm.next().await
                {
                    return error;
                }
            }
        })
        .await
        .expect("Dial should time out at dial_timeout_secs, before the 10s builder default");
        let elapsed = start.elapsed();
        silent_peer.abort();

        assert!(
            elapsed >= Duration::from_secs(2),
            "Dial failed after {elapsed:?}, before dial_timeout_secs of 2s: {dial_error}"
        );

        //* The dial must end in the transport timeout, not in some other
        //* handshake failure that happens to land inside the window
        let DialError::Transport(transport_errors) = &dial_error else {
            panic!("Expected a transport dial error, got: {dial_error}");
        };
        assert_eq!(transport_errors.len(), 1, "Dial error: {dial_error}");
        let (_, TransportError::Other(io_error)) = &transport_errors[0] else {
            panic!("Expected a transport upgrade error, got: {dial_error}");
        };
        //* The builder's OrTransport makes the boxed error a
        //* TransportTimeoutError<Either<..>>, so compare against the Timeout
        //* variant's own text instead of downcasting to that type
        let expected_timeout = TransportTimeoutError::<io::Error>::Timeout.to_string();
        assert_eq!(
            io_error.get_ref().map(|error| error.to_string()),
            Some(expected_timeout),
            "Expected a transport timeout, got: {dial_error}"
        );
    }

    /// A failed dial_peer dial reported by the swarm reaches the reconnector,
    /// which ends the pending dial and backs off from 5s to 10s.
    #[tokio::test(start_paused = true)]
    async fn test_outgoing_connection_error_backs_off_dial_peer() {
        let mut config = build_test_config("", None);
        config.network.dial_peers = vec!["/ip4/127.0.0.1/tcp/65535".to_string()];
        let mut node = build_test_node(config);
        let address: Multiaddr = "/ip4/127.0.0.1/tcp/65535".parse().unwrap();
        let connection_id = node
            .peer_reconnector
            .pending_dial(&address)
            .expect("Node::new should have dialed the dial_peer");

        let event = SwarmEvent::OutgoingConnectionError {
            connection_id,
            peer_id: None,
            error: DialError::Transport(vec![(
                address.clone(),
                TransportError::Other(io::Error::other("connection refused")),
            )]),
        };
        node.handle_swarm_event(event).unwrap();

        advance(Duration::from_secs(9)).await;
        assert!(
            node.peer_reconnector.addresses_to_reconnect(&[]).is_empty(),
            "Should still be in 10s backoff"
        );
        advance(Duration::from_secs(2)).await;
        assert_eq!(
            node.peer_reconnector.addresses_to_reconnect(&[]),
            vec![address]
        );
    }

    /// A peer the node failed to reach and has no connection to leaves
    /// Kademlia's routing table, so a node that has gone, or came back under
    /// another ID, is not handed to lookups and dialed again; a dial the node
    /// itself declined keeps the peer.
    #[tokio::test]
    async fn an_unreachable_peer_leaves_the_routing_table() {
        let mut node = build_test_node(build_test_config("", None));
        let address: Multiaddr = "/ip4/11.6.0.1/tcp/7005".parse().unwrap();
        let in_routing_table = |node: &mut Node, peer_id: PeerId| {
            node.swarm
                .behaviour_mut()
                .kademlia
                .kbuckets()
                .any(|bucket| {
                    bucket
                        .iter()
                        .any(|entry| *entry.node.key.preimage() == peer_id)
                })
        };
        let gone = PeerId::random();
        let declined = PeerId::random();
        for peer_id in [gone, declined] {
            node.swarm
                .behaviour_mut()
                .add_address(peer_id, address.clone());
            assert!(in_routing_table(&mut node, peer_id));
        }

        node.handle_swarm_event(SwarmEvent::OutgoingConnectionError {
            connection_id: ConnectionId::new_unchecked(1),
            peer_id: Some(gone),
            error: DialError::WrongPeerId {
                obtained: PeerId::random(),
                address: address.clone(),
            },
        })
        .unwrap();
        node.handle_swarm_event(SwarmEvent::OutgoingConnectionError {
            connection_id: ConnectionId::new_unchecked(2),
            peer_id: Some(declined),
            error: DialError::Aborted,
        })
        .unwrap();

        assert!(
            !in_routing_table(&mut node, gone),
            "the gone peer is forgotten"
        );
        assert!(
            in_routing_table(&mut node, declined),
            "a declined dial keeps it"
        );
    }

    #[tokio::test]
    async fn test_no_config_external_address_leaves_unconfirmed() {
        let config = build_test_config("/ip4/127.0.0.1/tcp/0", None);
        let node = build_test_node(config);

        let external_addrs: Vec<_> = node.swarm.external_addresses().cloned().collect();
        assert!(
            external_addrs.is_empty(),
            "Expected no external addresses, got {external_addrs:?}"
        );
    }

    #[tokio::test]
    async fn test_try_confirm_from_routable_observation() {
        let mut node = visited_node(build_test_config("/ip4/127.0.0.1/tcp/0", None)).await;

        let observed: libp2p::Multiaddr = "/ip4/93.184.216.34/tcp/54321".parse().unwrap();
        node.try_confirm_external_address(&observed);

        assert_eq!(
            external_addresses(&node),
            vec![at_listen_port(&node, "/ip4/93.184.216.34")]
        );
    }

    #[tokio::test]
    async fn test_try_confirm_ignores_private_observation() {
        let mut node = visited_node(build_test_config("/ip4/127.0.0.1/tcp/0", None)).await;

        let observed: libp2p::Multiaddr = "/ip4/192.168.1.1/tcp/54321".parse().unwrap();
        node.try_confirm_external_address(&observed);

        assert!(external_addresses(&node).is_empty());
    }

    #[tokio::test]
    async fn test_try_confirm_noop_with_a_configured_address() {
        let configured = "/ip4/203.0.113.5/tcp/7003";
        let config = build_test_config("/ip4/127.0.0.1/tcp/0", Some(configured.to_string()));
        let mut node = visited_node(config).await;

        let observed: libp2p::Multiaddr = "/ip4/93.184.216.34/tcp/54321".parse().unwrap();
        node.try_confirm_external_address(&observed);

        assert_eq!(
            external_addresses(&node),
            vec![configured.parse::<Multiaddr>().unwrap()]
        );
    }

    /// Before the node listens it does not know at which port peers reach it.
    #[tokio::test]
    async fn test_try_confirm_noop_when_no_listen_port() {
        let config = build_test_config("/ip4/127.0.0.1/tcp/0", None);
        let mut node = build_test_node(config);
        node.open_listen_addresses = vec!["/ip4/0.0.0.0/tcp/0".parse().unwrap()];
        assert_eq!(node.swarm.listeners().count(), 0);

        let observed: libp2p::Multiaddr = "/ip4/93.184.216.34/tcp/54321".parse().unwrap();
        node.try_confirm_external_address(&observed);

        assert!(external_addresses(&node).is_empty());
    }

    /// A node that listens on IPv4 only is not reachable at the IPv6 address
    /// a peer saw it come from.
    #[tokio::test]
    async fn an_observed_address_counts_only_where_the_node_listens() {
        let mut node = visited_node(build_test_config("/ip4/127.0.0.1/tcp/0", None)).await;

        let observed: Multiaddr = "/ip6/2001:4860:4860::8888/tcp/50002".parse().unwrap();
        node.try_confirm_external_address(&observed);

        assert!(external_addresses(&node).is_empty());
    }

    /// Only this computer gets in on loopback, so a node that listens there
    /// alone has no public address to announce.
    #[tokio::test]
    async fn an_observed_address_does_not_count_on_loopback() {
        let mut node = listening_node(build_test_config("/ip4/127.0.0.1/tcp/0", None)).await;

        let observed: Multiaddr = "/ip4/93.184.216.34/tcp/54321".parse().unwrap();
        node.try_confirm_external_address(&observed);

        assert!(external_addresses(&node).is_empty());
    }

    /// With one port for Tor on loopback and another for everybody, peers are
    /// told the second.
    #[tokio::test]
    async fn an_observed_address_gets_the_port_open_to_peers() {
        let mut config = build_test_config("/ip4/127.0.0.1/tcp/0", None);
        let everybody = "/ip4/0.0.0.0/tcp/0".to_string();
        config.network.listen_address.push(everybody.clone());
        let mut node = listening_node(config).await;
        assert_eq!(node.open_listen_addresses, [everybody.parse().unwrap()]);

        node.open_listen_addresses = vec!["/ip4/0.0.0.0/tcp/6884".parse().unwrap()];
        node.try_confirm_external_address(&"/ip4/93.184.216.34/tcp/54321".parse().unwrap());

        let expected: Multiaddr = "/ip4/93.184.216.34/tcp/6884".parse().unwrap();
        assert_eq!(external_addresses(&node), [expected]);
    }

    #[tokio::test]
    async fn test_new_listen_addr_resolves_ephemeral_port() {
        let config = build_test_config("/ip4/127.0.0.1/tcp/0", None);
        let mut node = build_test_node(config);
        assert!(node.listen_port.is_none());

        node.handle_swarm_event(listening_on("/ip4/127.0.0.1/tcp/45678"))
            .unwrap();

        assert_eq!(node.listen_port, Some(45678));
    }

    /// Tor and the I2P router forward to the IPv4 listen address, so its port
    /// is the one to know, also when the IPv6 one comes up first.
    #[tokio::test]
    async fn port_zero_in_a_list_resolves_to_the_port_of_the_ipv4_address() {
        let mut config = build_test_config("/ip6/::1/tcp/0", None);
        let listen_addresses = &mut config.network.listen_address;
        listen_addresses.push("/ip4/127.0.0.1/tcp/0".to_string());
        let mut node = build_test_node(config);

        node.handle_swarm_event(listening_on("/ip6/::1/tcp/45677"))
            .unwrap();
        assert_eq!(node.listen_port, None);

        node.handle_swarm_event(listening_on("/ip4/127.0.0.1/tcp/45678"))
            .unwrap();
        assert_eq!(node.listen_port, Some(45678));
    }

    #[tokio::test]
    async fn port_zero_resolves_on_a_node_that_listens_on_ipv6_only() {
        let mut node = build_test_node(build_test_config("/ip6/::1/tcp/0", None));

        node.handle_swarm_event(listening_on("/ip6/::1/tcp/45677"))
            .unwrap();
        assert_eq!(node.listen_port, Some(45677));
    }

    /// A public address the host gets while the node runs is announced for
    /// as long as the host has it.
    #[tokio::test]
    async fn a_routable_listen_address_is_external_while_the_host_has_it() {
        let address = "/ip6/2001:4860:4860::8888/tcp/6886";
        let mut node = build_test_node(build_test_config("/ip4/127.0.0.1/tcp/0", None));

        node.handle_swarm_event(listening_on(address)).unwrap();
        assert_eq!(
            external_addresses(&node),
            vec![address.parse::<Multiaddr>().unwrap()]
        );

        node.handle_swarm_event(no_longer_listening_on(address))
            .unwrap();
        assert!(external_addresses(&node).is_empty());
    }

    /// What the operator configured is announced alone, whatever addresses
    /// the host has.
    #[tokio::test]
    async fn a_configured_external_address_outlives_the_listen_address() {
        let configured = "/ip4/93.184.216.34/tcp/6886";
        let mut node = build_test_node(build_test_config(
            "/ip4/127.0.0.1/tcp/0",
            Some(configured.to_string()),
        ));

        for address in [configured, "/ip4/93.184.216.35/tcp/6886"] {
            node.handle_swarm_event(listening_on(address)).unwrap();
            node.handle_swarm_event(no_longer_listening_on(address))
                .unwrap();
            assert_eq!(
                external_addresses(&node),
                vec![configured.parse::<Multiaddr>().unwrap()]
            );
        }
    }

    fn ping_failure(peer: PeerId, connection: ConnectionId) -> libp2p::ping::Event {
        libp2p::ping::Event {
            peer,
            connection,
            result: Err(Failure::Timeout),
        }
    }

    #[tokio::test]
    async fn test_ping_threshold_closes_connection_and_clears_count() {
        let mut node = build_test_node(build_test_config("/ip4/127.0.0.1/tcp/0", None));
        let peer = PeerId::random();
        let connection = ConnectionId::new_unchecked(7);

        node.handle_ping_event(ping_failure(peer, connection));
        node.handle_ping_event(ping_failure(peer, connection));
        assert_eq!(node.connection_tracker.ping_failures(connection), 2);

        // The third reported failure reaches the threshold: the connection is
        // closed and its count reset.
        node.handle_ping_event(ping_failure(peer, connection));
        assert_eq!(node.connection_tracker.ping_failures(connection), 0);

        let health = node.p2p_health();
        assert_eq!(health.ping_failures_total, 3);
        assert_eq!(health.connections_closed_unresponsive_total, 1);
    }

    /// Connections the limits refuse, incoming and outgoing, show on
    /// `/metrics`; other connection errors do not count as refusals.
    #[tokio::test]
    async fn refused_connections_are_counted() {
        use libp2p::swarm::{ConnectionDenied, ListenError};

        let mut node = build_test_node(build_test_config("/ip4/127.0.0.1/tcp/0", None));
        let address: Multiaddr = "/ip4/11.6.0.1/tcp/7005".parse().unwrap();
        let incoming = |id, error| SwarmEvent::IncomingConnectionError {
            connection_id: ConnectionId::new_unchecked(id),
            local_addr: address.clone(),
            send_back_addr: address.clone(),
            error,
            peer_id: Some(PeerId::random()),
        };

        node.handle_swarm_event(incoming(
            1,
            ListenError::Denied {
                cause: ConnectionDenied::new(io::Error::other("max_established_per_peer")),
            },
        ))
        .unwrap();
        node.handle_swarm_event(incoming(2, ListenError::Aborted))
            .unwrap();
        node.handle_swarm_event(SwarmEvent::OutgoingConnectionError {
            connection_id: ConnectionId::new_unchecked(3),
            peer_id: Some(PeerId::random()),
            error: DialError::Denied {
                cause: ConnectionDenied::new(io::Error::other("max_established_outgoing")),
            },
        })
        .unwrap();

        assert_eq!(node.p2p_health().connections_refused_total, 2);
    }

    #[tokio::test]
    async fn test_ping_success_resets_failure_count() {
        let mut node = build_test_node(build_test_config("/ip4/127.0.0.1/tcp/0", None));
        let peer = PeerId::random();
        let connection = ConnectionId::new_unchecked(7);

        node.handle_ping_event(ping_failure(peer, connection));
        node.handle_ping_event(ping_failure(peer, connection));
        assert_eq!(node.connection_tracker.ping_failures(connection), 2);

        node.handle_ping_event(libp2p::ping::Event {
            peer,
            connection,
            result: Ok(Duration::from_millis(20)),
        });
        assert_eq!(node.connection_tracker.ping_failures(connection), 0);
    }

    #[tokio::test]
    async fn test_ping_unsupported_is_not_counted() {
        let mut node = build_test_node(build_test_config("/ip4/127.0.0.1/tcp/0", None));
        let peer = PeerId::random();
        let connection = ConnectionId::new_unchecked(7);

        node.handle_ping_event(libp2p::ping::Event {
            peer,
            connection,
            result: Err(Failure::Unsupported),
        });
        assert_eq!(node.connection_tracker.ping_failures(connection), 0);

        node.handle_ping_event(ping_failure(peer, connection));
        assert_eq!(node.connection_tracker.ping_failures(connection), 1);
    }

    fn connection_closed(
        peer_id: PeerId,
        connection: u64,
        remaining: u32,
    ) -> SwarmEvent<P2PoolBehaviourEvent> {
        SwarmEvent::ConnectionClosed {
            peer_id,
            connection_id: ConnectionId::new_unchecked(connection as usize),
            endpoint: libp2p::core::ConnectedPoint::Dialer {
                address: "/ip4/1.2.3.4/tcp/46884".parse().unwrap(),
                role_override: libp2p::core::Endpoint::Dialer,
                port_use: libp2p::core::transport::PortUse::New,
            },
            num_established: remaining,
            cause: None,
        }
    }

    /// Closing one of two connections to a peer must keep its request service:
    /// removing it would drop the peer's queued requests while it is still
    /// connected. Only the last close tears the peer down.
    #[tokio::test]
    async fn test_peer_torn_down_only_when_last_connection_closes() {
        let mut node = build_test_node(build_test_config("/ip4/127.0.0.1/tcp/0", None));
        let peer = PeerId::random();
        node.request_response_handler.add_peer(peer);

        node.handle_swarm_event(connection_closed(peer, 1, 1))
            .unwrap();
        assert!(node.request_response_handler.has_peer(&peer));

        node.handle_swarm_event(connection_closed(peer, 2, 0))
            .unwrap();
        assert!(!node.request_response_handler.has_peer(&peer));
    }

    /// Below its outgoing target the node dials a peer that Identify reported
    /// at a routable address. The swarm is never polled, so the dial stays
    /// pending and no packet is sent.
    #[tokio::test]
    async fn test_outgoing_target_dials_a_peer_identify_reported() {
        let mut node = build_test_node(build_test_config("/ip4/127.0.0.1/tcp/0", None));
        let public_key = Keypair::generate_ed25519().public();
        let peer_id = public_key.to_peer_id();
        let info = identify::Info {
            public_key,
            protocol_version: "test".to_string(),
            agent_version: "p2poolv2/test".to_string(),
            listen_addrs: vec!["/ip4/1.2.3.4/tcp/6884".parse().unwrap()],
            protocols: vec![],
            observed_addr: "/ip4/127.0.0.1/tcp/1".parse().unwrap(),
            signed_peer_record: None,
        };
        node.handle_identify_event(identify::Event::Received {
            connection_id: ConnectionId::new_unchecked(1),
            peer_id,
            info,
        });

        node.dial_toward_outgoing_target();

        let counters = node.swarm.network_info();
        assert_eq!(counters.connection_counters().num_pending_outgoing(), 1);
        assert_eq!(node.p2p_health().outgoing_target_dials_total, 1);
    }

    fn connection_established(
        peer_id: PeerId,
        connection: usize,
        endpoint: ConnectedPoint,
    ) -> SwarmEvent<P2PoolBehaviourEvent> {
        SwarmEvent::ConnectionEstablished {
            peer_id,
            connection_id: ConnectionId::new_unchecked(connection),
            endpoint,
            num_established: NonZeroU32::new(1).unwrap(),
            concurrent_dial_errors: None,
            established_in: Duration::from_millis(10),
        }
    }

    /// /metrics splits the connected peers into those this node dialed and
    /// those that only dialed it.
    #[tokio::test]
    async fn test_p2p_health_splits_connected_peers_into_outgoing_and_incoming() {
        let mut node = build_test_node(build_test_config("/ip4/127.0.0.1/tcp/0", None));
        node.chain_store_handle
            .expect_get_tip_height()
            .returning(|| Ok(None));
        node.chain_store_handle
            .expect_get_chain_tip()
            .returning(|| Ok(BlockHash::all_zeros()));
        let outgoing = PeerId::random();
        let incoming = PeerId::random();

        node.handle_swarm_event(connection_established(
            outgoing,
            1,
            ConnectedPoint::Dialer {
                address: "/ip4/1.2.3.4/tcp/6884".parse().unwrap(),
                role_override: Endpoint::Dialer,
                port_use: PortUse::Reuse,
            },
        ))
        .unwrap();
        node.handle_swarm_event(connection_established(
            incoming,
            2,
            ConnectedPoint::Listener {
                local_addr: "/ip4/0.0.0.0/tcp/6884".parse().unwrap(),
                send_back_addr: "/ip4/5.6.7.8/tcp/51234".parse().unwrap(),
            },
        ))
        .unwrap();

        let health = node.p2p_health();
        assert_eq!(health.connected_peers, 2);
        assert_eq!(health.outgoing_peers, 1);
        assert_eq!(health.incoming_peers, 1);

        node.handle_swarm_event(connection_closed(outgoing, 1, 0))
            .unwrap();
        let health = node.p2p_health();
        assert_eq!(health.outgoing_peers, 0);
        assert_eq!(health.incoming_peers, 1);
    }

    #[test]
    fn test_connection_close_cause_reports_active_close() {
        assert_eq!(connection_close_cause(None), "active close");
    }

    #[test]
    fn test_connection_close_cause_reports_keep_alive_timeout() {
        assert_eq!(
            connection_close_cause(Some(&ConnectionError::KeepAliveTimeout)),
            "keep-alive timeout"
        );
    }

    /// The I/O error message can carry a peer address, so only its kind
    /// may appear in the log.
    #[test]
    fn test_connection_close_cause_reports_io_error_kind_only() {
        let error = ConnectionError::IO(io::Error::new(
            io::ErrorKind::ConnectionReset,
            "reset by /onion3/exampleonionaddress:56886",
        ));
        let cause = connection_close_cause(Some(&error));

        assert_eq!(cause, "I/O error: ConnectionReset");
        assert!(!cause.contains("onion"));
    }

    #[tokio::test]
    async fn node_listens_on_ipv4_and_ipv6_at_the_same_port() {
        let ipv4_probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = ipv4_probe.local_addr().unwrap().port();
        drop(ipv4_probe);
        if std::net::TcpListener::bind(("::1", port)).is_err() {
            eprintln!("IPv6 loopback unavailable on this host, skipping dual-stack test");
            return;
        }
        let mut config = build_test_config("", None);
        config.network.listen_address = vec![
            format!("/ip4/127.0.0.1/tcp/{port}"),
            format!("/ip6/::1/tcp/{port}"),
        ];
        let mut node = build_test_node(config);
        let mut heard = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), async {
            while heard.len() < 2 {
                if let SwarmEvent::NewListenAddr { address, .. } =
                    node.swarm.select_next_some().await
                {
                    heard.push(address);
                }
            }
        })
        .await
        .expect("both IPv4 and IPv6 listeners should report ready");
        let ipv4_addr: Multiaddr = format!("/ip4/127.0.0.1/tcp/{port}").parse().unwrap();
        let ipv6_addr: Multiaddr = format!("/ip6/::1/tcp/{port}").parse().unwrap();
        assert!(heard.contains(&ipv4_addr), "{heard:?}");
        assert!(heard.contains(&ipv6_addr), "{heard:?}");
    }

    /// Why a node that listens on `listen_addresses` does not start, or None
    /// when it does.
    fn start_error(listen_addresses: &[&str]) -> Option<String> {
        let mut config = build_test_config("", None);
        config.network.listen_address = listen_addresses
            .iter()
            .map(|address| address.to_string())
            .collect();
        try_build_test_node(config)
            .err()
            .map(|error| error.to_string())
    }

    /// An IPv6 address this host does not have (documentation, RFC 3849).
    const IPV6_OF_ANOTHER_HOST: &str = "/ip6/2001:db8::1/tcp/6886";

    #[tokio::test]
    async fn an_ipv6_listen_address_the_host_lacks_is_skipped_beside_ipv4() {
        assert_eq!(
            start_error(&["/ip4/127.0.0.1/tcp/0", IPV6_OF_ANOTHER_HOST]),
            None
        );
        assert_eq!(
            start_error(&[IPV6_OF_ANOTHER_HOST, "/ip4/127.0.0.1/tcp/0"]),
            None
        );
    }

    #[tokio::test]
    async fn an_ipv6_listen_address_the_host_lacks_stops_a_node_without_ipv4() {
        let error = start_error(&[IPV6_OF_ANOTHER_HOST]).expect("the node starts");
        assert!(error.contains("Failed to listen on"), "{error}");
    }

    #[tokio::test]
    async fn an_ipv4_listen_address_the_host_lacks_stops_the_node() {
        let error = start_error(&["/ip4/127.0.0.1/tcp/0", "/ip4/192.0.2.1/tcp/6886"])
            .expect("the node starts");
        assert!(error.contains("Failed to listen on"), "{error}");
    }

    #[tokio::test]
    async fn an_unreadable_listen_address_stops_the_node() {
        let error = start_error(&["/ip4/127.0.0.1/tcp/0", "[::]:6886"]).expect("the node starts");
        assert!(error.contains("Invalid listen address"), "{error}");
    }

    #[tokio::test]
    async fn node_advertises_all_configured_external_addresses() {
        let mut config = build_test_config("/ip4/127.0.0.1/tcp/0", None);
        let first = "/ip4/203.0.113.5/tcp/6886";
        let second = "/ip6/2001:4860:4860::8888/tcp/6886";
        config.network.external_address = vec![first.to_string(), second.to_string()];
        let node = build_test_node(config);
        let external = external_addresses(&node);
        assert!(external.contains(&first.parse().unwrap()), "{external:?}");
        assert!(external.contains(&second.parse().unwrap()), "{external:?}");
    }

    /// A node on IPv4 and IPv6 takes the first address of each version that
    /// peers observe, each with the port it listens on there.
    #[tokio::test]
    async fn try_confirm_records_one_observed_ipv4_and_one_observed_ipv6() {
        if std::net::TcpListener::bind("[::1]:0").is_err() {
            eprintln!("IPv6 loopback unavailable on this host, skipping the test");
            return;
        }
        let mut config = build_test_config("/ip4/127.0.0.1/tcp/0", None);
        config
            .network
            .listen_address
            .push("/ip6/::1/tcp/0".to_string());
        let mut node = visited_node(config).await;
        for observed in [
            "/ip4/93.184.216.34/tcp/50000",
            "/ip4/93.184.216.35/tcp/50001",
            "/ip6/2001:4860:4860::8888/tcp/50002",
            "/ip6/2001:4860:4860::8844/tcp/50003",
        ] {
            node.try_confirm_external_address(&observed.parse().unwrap());
        }
        let external: HashSet<Multiaddr> = node.swarm.external_addresses().cloned().collect();
        assert_eq!(
            external,
            HashSet::from([
                at_listen_port(&node, "/ip4/93.184.216.34"),
                at_listen_port(&node, "/ip6/2001:4860:4860::8888"),
            ])
        );
    }

    #[tokio::test]
    async fn dial_seed_peer_connects_though_one_address_is_unreachable() {
        let unused = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let dead_port = unused.local_addr().unwrap().port();
        drop(unused);

        let mut listener_config = build_test_config("/ip4/127.0.0.1/tcp/0", None);
        listener_config.stratum.network = bitcoin::Network::Regtest;
        let mut listener = build_test_node(listener_config);
        let peer_id = *listener.swarm.local_peer_id();
        let live_addr = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let SwarmEvent::NewListenAddr { address, .. } =
                    listener.swarm.select_next_some().await
                {
                    return address;
                }
            }
        })
        .await
        .unwrap();
        let dead_addr: Multiaddr = format!("/ip4/127.0.0.1/tcp/{dead_port}").parse().unwrap();

        let mut dialer_config = build_test_config("/ip4/127.0.0.1/tcp/0", None);
        dialer_config.stratum.network = bitcoin::Network::Regtest;
        let mut dialer = build_test_node(dialer_config);
        dialer.dial_seed_peer(peer_id, vec![dead_addr, live_addr]);

        let connected = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                tokio::select! {
                    _ = listener.swarm.select_next_some() => {}
                    event = dialer.swarm.select_next_some() => {
                        if let SwarmEvent::ConnectionEstablished { peer_id: connected_peer, .. } = event {
                            return connected_peer;
                        }
                    }
                }
            }
        })
        .await
        .expect("dialer should reach the peer at its other address");
        assert_eq!(connected, peer_id);
    }

    #[tokio::test]
    async fn yggdrasil_only_node_accepts_yggdrasil_external_address_and_rejects_clearnet() {
        let mut config = build_test_config("/ip4/127.0.0.1/tcp/0", None);
        config.network.onlynet = Some(vec![PeerNetwork::Yggdrasil]);
        config.network.external_address = vec!["/ip4/203.0.113.5/tcp/6886".to_string()];
        let err = match try_build_test_node(config.clone()) {
            Ok(_) => panic!("yggdrasil-only node should reject clearnet IPv4 external address"),
            Err(error) => error.to_string(),
        };
        assert!(err.contains("onlynet"), "{err}");

        let address = "/ip6/201:2345:6789::1/tcp/6886";
        config.network.external_address = vec![address.to_string()];
        let node = build_test_node(config);
        assert_eq!(
            external_addresses(&node),
            vec![address.parse::<Multiaddr>().unwrap()]
        );
    }

    /// An address of this host on Yggdrasil.
    const YGGDRASIL_ADDRESS: &str = "/ip6/201:2345:6789::42/tcp/6886";

    /// The Yggdrasil address the node listens on is advertised, and handed to
    /// the Nostr announcer, for as long as the host has it, and only then
    /// does the node dial Yggdrasil peers.
    #[tokio::test]
    async fn a_yggdrasil_address_is_advertised_while_the_host_has_it() {
        let mut node = build_test_node(build_test_config("/ip4/127.0.0.1/tcp/0", None));
        node.yggdrasil.set_up(false);
        let mut announced = node.run_time_addresses.subscribe();
        let address: Multiaddr = YGGDRASIL_ADDRESS.parse().unwrap();

        node.handle_swarm_event(listening_on(YGGDRASIL_ADDRESS))
            .unwrap();
        assert_eq!(external_addresses(&node), vec![address.clone()]);
        assert_eq!(*announced.borrow_and_update(), vec![address.clone()]);
        assert!(node.outgoing_peer_target.reachable().allows(&address));

        node.handle_swarm_event(no_longer_listening_on(YGGDRASIL_ADDRESS))
            .unwrap();
        assert!(external_addresses(&node).is_empty());
        assert!(announced.borrow_and_update().is_empty());
        assert!(!node.outgoing_peer_target.reachable().allows(&address));
    }

    /// An `onion_only` node, one with `proxy_clearnet` and one whose
    /// `onlynet` leaves Yggdrasil out tell nobody the host's address there.
    #[tokio::test]
    async fn a_node_not_on_yggdrasil_by_its_settings_does_not_advertise_it() {
        let config = build_test_config("/ip4/127.0.0.1/tcp/0", None);
        let mut onion_only = config.clone();
        onion_only.network.onion_only = true;
        let mut proxy_clearnet = config.clone();
        proxy_clearnet.network.tor_proxy = Some("127.0.0.1:9050".to_string());
        proxy_clearnet.network.proxy_clearnet = true;
        let mut only_ipv6 = config;
        only_ipv6.network.onlynet = Some(vec![PeerNetwork::Ipv6]);

        for config in [onion_only, proxy_clearnet, only_ipv6] {
            let mut node = build_test_node(config);
            node.handle_swarm_event(listening_on(YGGDRASIL_ADDRESS))
                .unwrap();
            assert!(external_addresses(&node).is_empty());
            assert!(node.run_time_addresses.borrow().is_empty());
        }
    }

    /// A node on Yggdrasil alone asks no DNS seed but those behind `.fn`
    /// names, and those only with `freedom_names_dns`.
    #[tokio::test]
    async fn a_yggdrasil_only_node_asks_only_fn_seeds() {
        let mut config = build_test_config("/ip4/127.0.0.1/tcp/0", None);
        config.network.onlynet = Some(vec![PeerNetwork::Yggdrasil]);
        config.network.dns_seed = true;
        config.network.dns_seed_hosts =
            vec!["seed.example.org".to_string(), "seed.pool.fn".to_string()];
        assert!(build_test_node(config.clone()).dns_seeds.is_none());

        config.network.freedom_names_dns = Some("127.0.0.1:8053".to_string());
        let seeds = build_test_node(config).dns_seeds.expect("the .fn seed");
        let names: Vec<String> = seeds.names().iter().map(Multiaddr::to_string).collect();
        assert_eq!(names, vec!["/dns/seed.pool.fn/tcp/6884"]);
    }

    #[tokio::test]
    async fn no_dns_discovery_through_nostr_alone() {
        use crate::node::nostr_seeds::tests::spawn_relay;
        let (relay_url, relay) = spawn_relay().await;
        let dead_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let dead_port = dead_listener.local_addr().unwrap().port();
        let live_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let live_port = live_listener.local_addr().unwrap().port();
        drop((dead_listener, live_listener));

        let mut config_a = build_test_config(&format!("/ip4/127.0.0.1/tcp/{live_port}"), None);
        config_a.stratum.network = bitcoin::Network::Regtest;
        config_a.network.dns_seed = false;
        config_a.network.fixed_seeds = Some(false);
        config_a.network.nostr_relays = vec![relay_url.clone()];
        config_a.network.nostr_announce = true;
        config_a.network.external_address = vec![
            format!("/ip4/127.0.0.1/tcp/{dead_port}"),
            format!("/ip4/127.0.0.1/tcp/{live_port}"),
        ];

        let mut config_b = build_test_config("/ip4/127.0.0.1/tcp/0", None);
        config_b.stratum.network = bitcoin::Network::Regtest;
        config_b.network.dns_seed = false;
        config_b.network.fixed_seeds = Some(false);
        config_b.network.dial_peers = vec![];
        config_b.network.nostr_relays = vec![relay_url];
        config_b.network.nostr_announce = false;

        let mut node_a = build_test_node(config_a);
        let mut node_b = build_test_node(config_b);
        let peer_a = *node_a.swarm.local_peer_id();
        assert!(node_b.dns_seeds.is_none());
        assert!(node_b.fixed_seeds.is_none());
        node_a.start_nostr_announcer();

        let mut dial_addr_count = 0usize;
        let found = tokio::time::timeout(Duration::from_secs(20), async {
            let mut asked = false;
            loop {
                if !asked && !relay.events.lock().unwrap().is_empty() {
                    node_b.look_up_nostr_peers_if_short();
                    asked = true;
                }
                tokio::select! {
                    _ = node_a.swarm.select_next_some() => {}
                    event = node_b.swarm.select_next_some() => {
                        if let SwarmEvent::ConnectionEstablished { peer_id, .. } = event
                            && peer_id == peer_a
                        {
                            return;
                        }
                    }
                    Some(send) = node_b.swarm_rx.recv() => {
                        if let crate::node::SwarmSend::DialPeer(peer_id, addresses) = send {
                            dial_addr_count = addresses.len();
                            node_b.dial_seed_peer(peer_id, addresses);
                        }
                    }
                    () = tokio::time::sleep(Duration::from_millis(50)) => {}
                }
            }
        })
        .await;

        assert!(found.is_ok(), "node B never connected to node A via Nostr");
        assert_eq!(dial_addr_count, 2);
        node_a.shutdown().unwrap();
    }

    #[tokio::test]
    async fn no_dns_discovery_through_saved_peer_book_alone() {
        let dir = tempfile::tempdir().unwrap();
        let store_path = dir.path().join("store.db");
        let saved_peer = PeerId::random();
        let saved_addr = "/ip4/1.2.3.4/tcp/6884".to_string();

        let mut config = build_test_config("/ip4/127.0.0.1/tcp/0", None);
        config.store.path = store_path.to_string_lossy().to_string();
        config.network.ephemeral_node_key = false;
        config.network.dns_seed = false;
        config.network.fixed_seeds = Some(false);
        config.network.nostr_relays = vec![];
        config.network.dial_peers = vec![];

        let book_path = config.network.peer_book_file(&config.store.path).unwrap();
        peer_book::save(
            &book_path,
            &peer_book::SavedBook {
                version: peer_book::SAVED_BOOK_VERSION,
                peers: vec![peer_book::SavedPeer {
                    peer_id: saved_peer.to_string(),
                    addresses: vec![saved_addr.clone()],
                    verified: true,
                }],
                anchors: vec![saved_peer.to_string()],
            },
        )
        .unwrap();

        let mut node = build_test_node(config);
        assert!(node.dns_seeds.is_none());
        assert!(node.fixed_seeds.is_none());
        assert!(node.nostr_seeds.is_none());
        let dial = node
            .outgoing_peer_target
            .next_dial(
                crate::node::outgoing_peer_target::OutgoingCounts::default(),
                |_| false,
            )
            .expect("saved peer book should yield a dial candidate without DNS");
        assert_eq!(dial.peer_id, saved_peer);
        assert_eq!(
            dial.addresses,
            vec![saved_addr.parse::<Multiaddr>().unwrap()]
        );
    }

    #[tokio::test]
    async fn no_dns_discovery_through_kademlia_alone() {
        let listener_b = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let listener_c = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address_b = format!(
            "/ip4/127.0.0.1/tcp/{}",
            listener_b.local_addr().unwrap().port()
        );
        let address_c = format!(
            "/ip4/127.0.0.1/tcp/{}",
            listener_c.local_addr().unwrap().port()
        );
        drop((listener_b, listener_c));

        let mut config_c = build_test_config(&address_c, None);
        config_c.stratum.network = bitcoin::Network::Regtest;
        let mut node_c = build_test_node(config_c);
        let mut config_b = build_test_config(&address_b, None);
        config_b.stratum.network = bitcoin::Network::Regtest;
        config_b.network.dial_peers = vec![address_c];
        let mut node_b = build_test_node(config_b);
        let mut config_a = build_test_config("/ip4/127.0.0.1/tcp/0", None);
        config_a.stratum.network = bitcoin::Network::Regtest;
        config_a.network.dial_peers = vec![address_b];
        let mut node_a = build_test_node(config_a);
        node_a
            .chain_store_handle
            .expect_get_tip_height()
            .returning(|| Ok(None));
        node_a
            .chain_store_handle
            .expect_get_chain_tip()
            .returning(|| Ok(BlockHash::all_zeros()));
        let peer_c = *node_c.swarm.local_peer_id();
        assert!(node_a.dns_seeds.is_none());
        assert!(node_a.fixed_seeds.is_none());
        assert!(node_a.nostr_seeds.is_none());

        let discovered = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                tokio::select! {
                    event = node_a.swarm.select_next_some() => {
                        let connected_c = matches!(
                            &event,
                            SwarmEvent::ConnectionEstablished { peer_id, .. } if *peer_id == peer_c
                        );
                        node_a.handle_swarm_event(event).unwrap();
                        if connected_c {
                            return;
                        }
                    }
                    _ = node_b.swarm.select_next_some() => {}
                    _ = node_c.swarm.select_next_some() => {}
                }
            }
        })
        .await;
        assert!(
            discovered.is_ok(),
            "node A never discovered node C via Kademlia"
        );
    }

    #[tokio::test]
    async fn no_dns_discovery_through_fixed_seeds_alone_and_skipped_when_connected() {
        let listener_a = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address_a = format!(
            "/ip4/127.0.0.1/tcp/{}",
            listener_a.local_addr().unwrap().port()
        );
        let listener_c = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address_c = format!(
            "/ip4/127.0.0.1/tcp/{}",
            listener_c.local_addr().unwrap().port()
        );
        drop((listener_a, listener_c));

        let mut node_a = build_test_node(build_test_config(&address_a, None));
        let peer_a = *node_a.swarm.local_peer_id();

        let mut config_b = build_test_config("/ip4/127.0.0.1/tcp/0", None);
        config_b.network.dns_seed = false;
        config_b.network.nostr_relays = vec![];
        config_b.network.dial_peers = vec![];
        config_b.network.fixed_seeds = Some(true);
        config_b.network.fixed_seed_addresses = vec![address_a.clone()];
        let mut node_b = build_test_node(config_b);
        assert!(node_b.dns_seeds.is_none());
        assert!(node_b.nostr_seeds.is_none());
        node_b.dial_fixed_seeds_if_isolated();

        let connected_b = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                tokio::select! {
                    _ = node_a.swarm.select_next_some() => {}
                    event = node_b.swarm.select_next_some() => {
                        if let SwarmEvent::ConnectionEstablished { peer_id, .. } = event
                            && peer_id == peer_a
                        {
                            return;
                        }
                    }
                }
            }
        })
        .await;
        assert!(
            connected_b.is_ok(),
            "node B never connected to fixed seed A"
        );

        let mut node_c = build_test_node(build_test_config(&address_c, None));
        let peer_c = *node_c.swarm.local_peer_id();
        let mut config_d = build_test_config("/ip4/127.0.0.1/tcp/0", None);
        config_d.network.dns_seed = false;
        config_d.network.nostr_relays = vec![];
        config_d.network.dial_peers = vec![address_c];
        config_d.network.fixed_seeds = Some(true);
        config_d.network.fixed_seed_addresses = vec![address_a];
        let mut node_d = build_test_node(config_d);
        node_d
            .chain_store_handle
            .expect_get_tip_height()
            .returning(|| Ok(None));
        node_d
            .chain_store_handle
            .expect_get_chain_tip()
            .returning(|| Ok(BlockHash::all_zeros()));

        let connected_c = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                tokio::select! {
                    _ = node_c.swarm.select_next_some() => {}
                    event = node_d.swarm.select_next_some() => {
                        let got_c = matches!(
                            &event,
                            SwarmEvent::ConnectionEstablished { peer_id, .. } if *peer_id == peer_c
                        );
                        node_d.handle_swarm_event(event).unwrap();
                        if got_c {
                            return;
                        }
                    }
                }
            }
        })
        .await;
        assert!(connected_c.is_ok(), "node D never connected to peer C");
        assert_eq!(node_d.connection_tracker.connected_peer_count(), 1);

        node_d.dial_fixed_seeds_if_isolated();
        let dial_to_a = tokio::time::timeout(Duration::from_millis(300), async {
            loop {
                tokio::select! {
                    _ = node_a.swarm.select_next_some() => {}
                    _ = node_c.swarm.select_next_some() => {}
                    event = node_d.swarm.select_next_some() => {
                        if let SwarmEvent::ConnectionEstablished { peer_id, .. } = event
                            && peer_id == peer_a
                        {
                            return true;
                        }
                    }
                }
            }
        })
        .await;
        assert!(
            dial_to_a.is_err(),
            "node D should skip fixed seeds when already connected"
        );
    }

    #[tokio::test]
    async fn unconfigured_private_ips_are_refused_and_configured_private_peer_is_dialed() {
        use crate::config::{BitcoinCashNetwork, Chain};
        let configured_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let configured_addr: Multiaddr = format!(
            "/ip4/127.0.0.1/tcp/{}",
            configured_listener.local_addr().unwrap().port()
        )
        .parse()
        .unwrap();
        let unconfigured_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let unconfigured_addr: Multiaddr = format!(
            "/ip4/127.0.0.1/tcp/{}",
            unconfigured_listener.local_addr().unwrap().port()
        )
        .parse()
        .unwrap();

        let mut config = build_test_config("/ip4/127.0.0.1/tcp/0", None);
        config.stratum.chain = Chain::BitcoinCash;
        config.stratum.bitcoin_cash_network = Some(BitcoinCashNetwork::Chipnet);
        config.network.dial_peers = vec![configured_addr.to_string()];
        config.network.fixed_seeds = Some(false);
        config.network.fixed_seed_addresses = vec![unconfigured_addr.to_string()];
        let mut node = build_test_node(config);

        for refused in [
            unconfigured_addr.clone(),
            "/ip4/192.168.1.50/tcp/6886".parse().unwrap(),
            "/ip4/100.100.51.120/tcp/6886".parse().unwrap(),
            "/ip6/::1/tcp/6886".parse().unwrap(),
            "/ip6/::ffff:127.0.0.1/tcp/6886".parse().unwrap(),
            "/ip6/64:ff9b::127.0.0.1/tcp/6886".parse().unwrap(),
            "/ip6/64:ff9b:1::1/tcp/6886".parse().unwrap(),
        ] {
            let dial_opts = super::DialOpts::unknown_peer_id()
                .address(refused.clone())
                .build();
            let target_connection = dial_opts.connection_id();
            let err = tokio::time::timeout(Duration::from_secs(3), async {
                node.swarm
                    .dial(dial_opts)
                    .expect("swarm accepts dial request");
                loop {
                    if let SwarmEvent::OutgoingConnectionError {
                        connection_id,
                        error,
                        ..
                    } = node.swarm.select_next_some().await
                        && connection_id == target_connection
                    {
                        return format!("{error}");
                    }
                }
            })
            .await
            .expect("refused dial completes quickly");
            assert!(
                err.contains("not supported") || err.contains("MultiaddrNotSupported"),
                "expected refusal for {refused}, got: {err}"
            );
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(150), unconfigured_listener.accept())
                .await
                .is_err(),
            "no TCP connection may reach the unconfigured private listener"
        );

        let configured_with_p2p = configured_addr
            .clone()
            .with(Protocol::P2p(PeerId::random()));
        node.swarm
            .dial(
                super::DialOpts::unknown_peer_id()
                    .address(configured_with_p2p)
                    .build(),
            )
            .expect("configured private dial_peer is dialed");
        let accepted = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                tokio::select! {
                    stream = configured_listener.accept() => return stream.is_ok(),
                    _ = node.swarm.select_next_some() => {}
                }
            }
        })
        .await
        .expect("configured private peer received a TCP connection");
        assert!(accepted);

        // Regtest still allows dialing an unconfigured loopback listener.
        let mut regtest_config = build_test_config("/ip4/127.0.0.1/tcp/0", None);
        regtest_config.stratum.chain = Chain::BitcoinCash;
        regtest_config.stratum.bitcoin_cash_network = Some(BitcoinCashNetwork::Regtest);
        let mut regtest_node = build_test_node(regtest_config);
        regtest_node
            .swarm
            .dial(
                super::DialOpts::unknown_peer_id()
                    .address(unconfigured_addr)
                    .build(),
            )
            .expect("regtest allows unconfigured loopback dial");
        let regtest_accepted = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                tokio::select! {
                    stream = unconfigured_listener.accept() => return stream.is_ok(),
                    _ = regtest_node.swarm.select_next_some() => {}
                }
            }
        })
        .await
        .expect("regtest node reached unconfigured loopback listener");
        assert!(regtest_accepted);
    }

    #[tokio::test]
    async fn a_proxy_clearnet_node_does_not_leak_its_listen_address_to_peers_or_nostr() {
        let mut node_b = listening_node(build_test_config("/ip4/127.0.0.1/tcp/0", None)).await;
        let address_b = node_b.swarm.listeners().next().unwrap().clone();
        let socket_b: std::net::SocketAddr =
            match (address_b.iter().next(), address_b.iter().nth(1)) {
                (Some(Protocol::Ip4(ip)), Some(Protocol::Tcp(port))) => (ip, port).into(),
                other => panic!("unexpected listener: {other:?}"),
            };
        let proxy = crate::test_utils::TestSocksProxy::start(Some(socket_b), true).await;

        let mut config_a = build_test_config("/ip4/127.0.0.1/tcp/0", None);
        config_a.network.tor_proxy = Some(proxy.address);
        config_a.network.proxy_clearnet = true;
        config_a.network.onion_only = false;
        config_a.network.nostr_relays = vec!["wss://relay.example.invalid".to_string()];
        config_a.network.nostr_announce = true;
        config_a.network.dial_peers = vec![address_b.to_string()];
        let mut node_a = build_test_node(config_a);
        let peer_a = *node_a.swarm.local_peer_id();
        node_a
            .handle_swarm_event(listening_on("/ip6/2001:4860:4860::8888/tcp/6886"))
            .unwrap();
        node_a
            .handle_swarm_event(listening_on("/ip4/93.184.216.34/tcp/6886"))
            .unwrap();

        let received = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                tokio::select! {
                    _ = node_a.swarm.select_next_some() => {}
                    event = node_b.swarm.select_next_some() => {
                        if let SwarmEvent::Behaviour(P2PoolBehaviourEvent::Identify(
                            identify_event @ identify::Event::Received { peer_id, .. },
                        )) = event
                            && peer_id == peer_a
                        {
                            let listen_addrs = match &identify_event {
                                identify::Event::Received { info, .. } => info.listen_addrs.clone(),
                                _ => unreachable!(),
                            };
                            node_b.handle_identify_event(identify_event);
                            return listen_addrs;
                        }
                    }
                }
            }
        })
        .await
        .expect("B never identified A");

        assert!(
            received.is_empty(),
            "peer B received listen addresses: {received:?}"
        );
        assert_eq!(node_a.swarm.external_addresses().count(), 0);
        let kad_has_a = node_b
            .swarm
            .behaviour_mut()
            .kademlia
            .kbuckets()
            .any(|bucket| {
                bucket
                    .iter()
                    .any(|entry| entry.node.key.preimage() == &peer_a)
            });
        assert!(!kad_has_a, "peer B added A's listen address to Kademlia");
        let nostr_addrs = node_a
            .nostr_seeds
            .as_ref()
            .unwrap()
            .addresses(&node_a.run_time_addresses.borrow());
        assert!(
            nostr_addrs.is_empty(),
            "Nostr would announce: {nostr_addrs:?}"
        );
    }
}
