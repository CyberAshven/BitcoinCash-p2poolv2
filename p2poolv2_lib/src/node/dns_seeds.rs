// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Built-in DNS seeds used to find the first peers when a node has none.
//! The node queries them at startup without dial_peers, or after dial_peers
//! had time to connect and none did, and again every few minutes for as long
//! as no peer is connected.
//!
//! Like Bitcoin's chainparams, each network compiles in a list of seed
//! hostnames and the P2P port their nodes listen on. A seed's A/AAAA records
//! list the IPs of long-running nodes. Seeds only supply addresses to dial;
//! the noise handshake with the network protocol prologue still decides
//! whether a peer is on our network.
//!
//! Bitcoin's seeds are picked by Bitcoin network and Bitcoin Cash's by
//! Bitcoin Cash network, so a Bitcoin Cash node never gets Bitcoin's
//! (`dns_seeds_for_chain`). `network.dns_seed_hosts` replaces the built-in
//! list, so a new seed can be used before a release names it.

use super::{SwarmSend, address_filter, freedom_names};
use crate::config::{BitcoinCashNetwork, Chain};
use futures::stream::{FuturesUnordered, StreamExt};
use hickory_resolver::TokioResolver;
use libp2p::Multiaddr;
use libp2p::multiaddr::Protocol;
use std::collections::HashSet;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::timeout;
use tracing::{debug, info, warn};

/// Timeout for a single seed hostname lookup.
const DNS_SEED_LOOKUP_TIMEOUT_SECS: u64 = 10;

/// Time configured dial_peers get to connect before falling back to DNS
/// seeds.
const DNS_SEED_FALLBACK_DELAY_SECS: u64 = 10;

/// How often a node without a peer asks its seeds again, by name or by
/// address (`fixed_seeds`).
pub(crate) const ASK_SEEDS_EVERY: Duration = Duration::from_secs(10 * 60);

/// Maximum number of addresses taken from one seed, so a single seed
/// operator cannot fill every outbound connection slot.
const MAX_ADDRESSES_PER_SEED: usize = 16;

/// P2P port testnet4 nodes listen on.
const TESTNET4_P2P_PORT: u16 = 46884;

/// Seed hostnames for testnet4.
const TESTNET4_SEED_HOSTNAMES: &[&str] = &["seed.testnet4.p2poolv2.org"];

/// The P2P port of Bitcoin nodes on a network without a seed port of its
/// own. Bitcoin Cash nodes listen on their network's
/// `BitcoinCashNetwork::default_p2p_port` instead.
const DEFAULT_P2P_PORT: u16 = 6884;

/// Seed hostnames for Bitcoin Cash mainnet. Each is run by a different
/// operator; its A/AAAA records list long-running mainnet nodes on
/// mainnet's default port.
const BITCOIN_CASH_MAINNET_SEED_HOSTNAMES: &[&str] = &["p2poolv2.realbitcoin.cash"];

/// Seed hostnames for Bitcoin Cash chipnet, as for mainnet, on chipnet's
/// default port. An entry may name its own port as `host:port`, for a seed
/// node that listens on another port than the network's.
const BITCOIN_CASH_CHIPNET_SEED_HOSTNAMES: &[&str] = &["p2poolv2-chipnet.realbitcoin.cash"];

/// The P2P port a node on `chain` listens on by default, and the virtual
/// port of its onion service: its Bitcoin Cash network's default port, or
/// `DEFAULT_P2P_PORT` on Bitcoin.
pub(crate) fn default_p2p_port(
    chain: Chain,
    bitcoin_cash_network: Option<BitcoinCashNetwork>,
) -> u16 {
    match (chain, bitcoin_cash_network) {
        (Chain::BitcoinCash, Some(network)) => network.default_p2p_port(),
        _ => DEFAULT_P2P_PORT,
    }
}

/// The DNS seeds for one network and the port their nodes listen on. A
/// hostname written `host:port` overrides that port for its own nodes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DnsSeeds {
    pub(crate) hostnames: Vec<String>,
    pub(crate) port: u16,
    /// Where `.fn` hostnames are looked up, and nowhere else, or None to
    /// look them up like any other.
    pub(crate) freedom_names_dns: Option<SocketAddr>,
}

impl DnsSeeds {
    /// The seeds `hostnames` on `port`, or None when there are none.
    pub(crate) fn new<S: AsRef<str>>(hostnames: &[S], port: u16) -> Option<Self> {
        (!hostnames.is_empty()).then(|| Self {
            hostnames: hostnames
                .iter()
                .map(|host| host.as_ref().to_string())
                .collect(),
            port,
            freedom_names_dns: None,
        })
    }

    /// The same seeds, with `.fn` hostnames looked up at `server`.
    pub(crate) fn with_freedom_names_dns(mut self, server: Option<SocketAddr>) -> Self {
        self.freedom_names_dns = server;
        self
    }

    /// The seeds with a `.fn` hostname, for a node that asks no resolver but
    /// its Freedom Names one, or None when there are none.
    pub(crate) fn only_freedom_names(mut self) -> Option<Self> {
        self.hostnames
            .retain(|entry| freedom_names::is_freedom_name(seed_host_and_port(entry, 0).0));
        (!self.hostnames.is_empty()).then_some(self)
    }

    /// The seeds by name, for a proxy to look up.
    pub(crate) fn names(&self) -> Vec<Multiaddr> {
        self.hostnames
            .iter()
            .map(|entry| {
                let (hostname, port) = seed_host_and_port(entry, self.port);
                Multiaddr::empty()
                    .with(Protocol::Dns(hostname.into()))
                    .with(Protocol::Tcp(port))
            })
            .collect()
    }
}

/// Returns the built-in DNS seeds for a bitcoin network, or None when the
/// network has no seeds.
///
/// For use cases where people run multiple p2poolv2 networks for a
/// single bitcoin network, they should use dial_peers and set
/// dns_seed to false in their configs.
pub(crate) fn dns_seeds_for_network(network: bitcoin::Network) -> Option<DnsSeeds> {
    match network {
        bitcoin::Network::Testnet4 => DnsSeeds::new(TESTNET4_SEED_HOSTNAMES, TESTNET4_P2P_PORT),
        _ => None,
    }
}

/// Returns the built-in DNS seeds for a Bitcoin Cash network, or None when
/// the network has none.
pub(crate) fn dns_seeds_for_bitcoin_cash(network: BitcoinCashNetwork) -> Option<DnsSeeds> {
    let hostnames = match network {
        BitcoinCashNetwork::Mainnet => BITCOIN_CASH_MAINNET_SEED_HOSTNAMES,
        BitcoinCashNetwork::Chipnet => BITCOIN_CASH_CHIPNET_SEED_HOSTNAMES,
        _ => return None,
    };
    DnsSeeds::new(hostnames, network.default_p2p_port())
}

/// Returns the DNS seeds a node on `chain` may query, or None.
///
/// `configured` (`network.dns_seed_hosts`), when not empty, replaces the
/// built-in hostnames; their nodes listen on the network's seed port.
/// Otherwise Bitcoin looks the seeds up by `network` and Bitcoin Cash by
/// `bitcoin_cash_network`. A Bitcoin Cash node's `stratum.network` is a
/// Bitcoin network (`BitcoinCashNetwork::legacy_network`: mainnet is
/// `Bitcoin`, chipnet `Testnet`), so a lookup by that field would hand it
/// Bitcoin P2Poolv2 nodes.
pub(crate) fn dns_seeds_for_chain(
    chain: Chain,
    network: bitcoin::Network,
    bitcoin_cash_network: Option<BitcoinCashNetwork>,
    configured: &[String],
) -> Option<DnsSeeds> {
    let built_in = match chain {
        Chain::Bitcoin => dns_seeds_for_network(network),
        Chain::BitcoinCash => bitcoin_cash_network.and_then(dns_seeds_for_bitcoin_cash),
    };
    if configured.is_empty() {
        return built_in;
    }
    let port = built_in.map_or_else(
        || default_p2p_port(chain, bitcoin_cash_network),
        |seeds| seeds.port,
    );
    DnsSeeds::new(configured, port)
}

/// How long to wait before querying DNS seeds. Without dial_peers the seeds
/// are the only way to find the network, so they are queried at once.
/// Otherwise dial_peers get DNS_SEED_FALLBACK_DELAY_SECS to connect and the
/// seeds are only a fallback, as in Bitcoin Core.
pub(crate) fn dns_seed_delay(dial_peers_configured: bool) -> Duration {
    if dial_peers_configured {
        Duration::from_secs(DNS_SEED_FALLBACK_DELAY_SECS)
    } else {
        Duration::ZERO
    }
}

/// Spawns a short-lived task that resolves every seed in parallel and asks
/// the node actor to dial each unique address as soon as its seed finishes.
/// DNS lookups never run on the actor loop; if the actor has stopped, the
/// task exits early and cancels remaining lookups.
///
/// Seeds are resolved with the same hickory resolvers that the libp2p DNS
/// transport uses for `/dns` dial_peers ([`SeedResolvers`]), so both agree on
/// how names resolve. Hickory lookups are async, so a timed-out or cancelled
/// lookup leaves no blocking thread behind.
pub(crate) fn spawn_dns_seed_dials<C: Send + 'static>(
    seeds: DnsSeeds,
    swarm_tx: mpsc::Sender<SwarmSend<C>>,
) {
    tokio::spawn(async move {
        let resolvers = SeedResolvers::new(seeds.freedom_names_dns);
        dial_dns_seeds_with(&seeds, swarm_tx, |hostname, port| {
            resolvers.look_up(hostname, port)
        })
        .await;
    });
}

/// The resolvers seed hostnames are looked up with. One that could not be
/// set up is the error of every lookup it was for.
struct SeedResolvers {
    /// From /etc/resolv.conf.
    system: io::Result<TokioResolver>,
    /// For `.fn` names, with `freedom_names_dns`.
    freedom_names: Option<io::Result<TokioResolver>>,
}

impl SeedResolvers {
    fn new(freedom_names_dns: Option<SocketAddr>) -> Self {
        Self {
            system: TokioResolver::builder_tokio()
                .and_then(|builder| builder.build())
                .map_err(io::Error::other),
            freedom_names: freedom_names_dns.map(freedom_names::build_resolver),
        }
    }

    /// Looks up the A and AAAA records of a seed hostname and pairs each IP
    /// with the seed network's P2P `port`.
    async fn look_up(
        &self,
        hostname: &str,
        port: u16,
    ) -> io::Result<impl Iterator<Item = SocketAddr> + use<>> {
        let resolver = match &self.freedom_names {
            Some(resolver) if freedom_names::is_freedom_name(hostname) => resolver,
            _ => &self.system,
        };
        let lookup = resolver
            .as_ref()
            .map_err(|error| io::Error::other(format!("no resolver: {error}")))?
            .lookup_ip(hostname)
            .await
            .map_err(io::Error::other)?;
        let addresses: Vec<IpAddr> = lookup.iter().collect();
        Ok(addresses
            .into_iter()
            .map(move |ip_address| SocketAddr::new(ip_address, port)))
    }
}

/// Resolves every seed hostname in parallel using `lookup` and sends each
/// unique routable address to `swarm_tx` as its seed resolves, so a slow or
/// unresponsive seed does not delay dialing peers from faster seeds. Stops
/// without awaiting the remaining lookups once `swarm_tx` is closed. A seed
/// entry written `host:port` is looked up on its own port
/// (`seed_host_and_port`).
///
/// Seeds are resolved here rather than dialed as `/dns` addresses through
/// the libp2p DNS transport: a `/dns` dial stops at the first IP that
/// connects, while a seed must yield every A record so the node can connect
/// to many peers.
async fn dial_dns_seeds_with<'seeds, C, Lookup, LookupFuture, Resolved>(
    seeds: &'seeds DnsSeeds,
    swarm_tx: mpsc::Sender<SwarmSend<C>>,
    lookup: Lookup,
) where
    Lookup: Fn(&'seeds str, u16) -> LookupFuture,
    LookupFuture: Future<Output = io::Result<Resolved>>,
    Resolved: Iterator<Item = SocketAddr>,
{
    let mut pending_lookups: FuturesUnordered<_> = seeds
        .hostnames
        .iter()
        .map(|entry| {
            let (hostname, port) = seed_host_and_port(entry, seeds.port);
            resolve_dns_seed(hostname, lookup(hostname, port))
        })
        .collect();

    let mut queued_addresses =
        HashSet::with_capacity(seeds.hostnames.len() * MAX_ADDRESSES_PER_SEED);
    let mut channel_open = true;
    while channel_open && let Some(addresses) = pending_lookups.next().await {
        let mut new_addresses = addresses
            .into_iter()
            .filter(|address| queued_addresses.insert(address.clone()));
        while channel_open && let Some(address) = new_addresses.next() {
            channel_open = swarm_tx.send(SwarmSend::Dial(address)).await.is_ok();
        }
    }
    if channel_open {
        info!("Queued {} DNS seed dial requests", queued_addresses.len());
    } else {
        debug!("Node actor stopped before DNS seed dials were queued");
    }
}

/// Splits a seed entry into its hostname and port. `host:port` names its
/// own port; a bare `host`, or one whose part after the last colon is not a
/// port, listens on `default_port`.
fn seed_host_and_port(entry: &str, default_port: u16) -> (&str, u16) {
    match entry.rsplit_once(':') {
        Some((host, port)) if !host.is_empty() && !host.contains(':') => match port.parse() {
            Ok(port) => (host, port),
            Err(_) => (entry, default_port),
        },
        _ => (entry, default_port),
    }
}

/// Awaits the `lookup` for one seed hostname, giving up after
/// DNS_SEED_LOOKUP_TIMEOUT_SECS (dropping the lookup cancels it), and
/// returns at most MAX_ADDRESSES_PER_SEED routable addresses. Duplicates
/// are left to the caller, which deduplicates addresses across seeds.
async fn resolve_dns_seed(
    hostname: &str,
    lookup: impl Future<Output = io::Result<impl Iterator<Item = SocketAddr>>>,
) -> Vec<Multiaddr> {
    let timed_lookup = timeout(Duration::from_secs(DNS_SEED_LOOKUP_TIMEOUT_SECS), lookup);
    match timed_lookup.await {
        Ok(Ok(resolved)) => {
            let dial_addresses = seed_dial_addresses(resolved, MAX_ADDRESSES_PER_SEED);
            info!(
                "DNS seed {hostname} returned {} dialable addresses",
                dial_addresses.len()
            );
            dial_addresses
        }
        Ok(Err(error)) => {
            warn!("DNS seed {hostname} lookup failed: {error}");
            Vec::new()
        }
        Err(_) => {
            warn!("DNS seed {hostname} lookup timed out after {DNS_SEED_LOOKUP_TIMEOUT_SECS}s");
            Vec::new()
        }
    }
}

/// Converts resolved socket addresses to TCP multiaddrs, dropping
/// non-routable IPs and keeping at most `limit`.
fn seed_dial_addresses(resolved: impl Iterator<Item = SocketAddr>, limit: usize) -> Vec<Multiaddr> {
    resolved
        .map(socket_addr_to_multiaddr)
        .filter(address_filter::is_routable_multiaddr)
        .take(limit)
        .collect()
}

/// Maps a socket address to `/ip4/<ip>/tcp/<port>` or `/ip6/<ip>/tcp/<port>`.
fn socket_addr_to_multiaddr(address: SocketAddr) -> Multiaddr {
    Multiaddr::from(address.ip()).with(Protocol::Tcp(address.port()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::pending;
    use tokio::time::{Instant, sleep};

    #[test]
    fn socket_addr_to_multiaddr_ipv4() {
        let address: SocketAddr = "23.227.187.89:46884".parse().unwrap();
        let expected: Multiaddr = "/ip4/23.227.187.89/tcp/46884".parse().unwrap();
        assert_eq!(socket_addr_to_multiaddr(address), expected);
    }

    #[test]
    fn socket_addr_to_multiaddr_ipv6() {
        let address: SocketAddr = "[2606:4700::1111]:46884".parse().unwrap();
        let expected: Multiaddr = "/ip6/2606:4700::1111/tcp/46884".parse().unwrap();
        assert_eq!(socket_addr_to_multiaddr(address), expected);
    }

    #[test]
    fn seed_dial_addresses_drops_private_and_loopback() {
        let resolved: Vec<SocketAddr> = vec![
            "127.0.0.1:46884".parse().unwrap(),
            "192.168.1.10:46884".parse().unwrap(),
            "23.227.187.89:46884".parse().unwrap(),
        ];
        let expected: Multiaddr = "/ip4/23.227.187.89/tcp/46884".parse().unwrap();
        assert_eq!(
            seed_dial_addresses(resolved.into_iter(), MAX_ADDRESSES_PER_SEED),
            vec![expected]
        );
    }

    /// Non-routable addresses do not use up the limit.
    #[test]
    fn seed_dial_addresses_caps_routable_addresses_at_limit() {
        let resolved: Vec<SocketAddr> = vec![
            "127.0.0.1:46884".parse().unwrap(),
            "23.227.187.89:46884".parse().unwrap(),
            "23.227.187.90:46884".parse().unwrap(),
            "23.227.187.91:46884".parse().unwrap(),
        ];
        let first: Multiaddr = "/ip4/23.227.187.89/tcp/46884".parse().unwrap();
        let second: Multiaddr = "/ip4/23.227.187.90/tcp/46884".parse().unwrap();
        assert_eq!(
            seed_dial_addresses(resolved.into_iter(), 2),
            vec![first, second]
        );
    }

    /// A seed entry may carry its own port; a bare hostname, or a suffix
    /// that is no port, keeps the network's.
    #[test]
    fn a_seed_entry_may_name_its_own_port() {
        assert_eq!(
            seed_host_and_port("p2poolv2-chipnet.realbitcoin.cash:6886", 6884),
            ("p2poolv2-chipnet.realbitcoin.cash", 6886)
        );
        assert_eq!(
            seed_host_and_port("seed.example.org", 6884),
            ("seed.example.org", 6884)
        );
        assert_eq!(
            seed_host_and_port("seed.example.org:notaport", 6884),
            ("seed.example.org:notaport", 6884)
        );
        assert_eq!(seed_host_and_port(":6886", 6884), (":6886", 6884));
    }

    /// An entry's own port is the port its addresses are dialed on.
    #[tokio::test]
    async fn a_seed_with_its_own_port_is_dialed_on_that_port() {
        let seeds = DnsSeeds::new(&["seed.example.org:6886"], DEFAULT_P2P_PORT).unwrap();
        let (sender, mut receiver) = mpsc::channel::<SwarmSend<()>>(16);

        dial_dns_seeds_with(&seeds, sender, |hostname, port| async move {
            assert_eq!(hostname, "seed.example.org");
            Ok(vec![SocketAddr::from(([23, 227, 187, 89], port))].into_iter())
        })
        .await;

        let expected: Multiaddr = "/ip4/23.227.187.89/tcp/6886".parse().unwrap();
        match receiver.recv().await {
            Some(SwarmSend::Dial(address)) => assert_eq!(address, expected),
            other => panic!("expected dial message, got {other:?}"),
        }
        assert!(receiver.recv().await.is_none());
    }

    /// Mainnet has one built-in seed node, on mainnet's port 6884.
    #[test]
    fn mainnet_has_a_built_in_seed() {
        let seeds = dns_seeds_for_bitcoin_cash(BitcoinCashNetwork::Mainnet).unwrap();
        assert_eq!(
            seeds.hostnames,
            vec!["p2poolv2.realbitcoin.cash".to_string()]
        );
        assert_eq!(seeds.port, 6884);
    }

    /// Chipnet has one built-in seed node, on chipnet's port 6886.
    #[test]
    fn chipnet_has_a_built_in_seed() {
        let seeds = dns_seeds_for_bitcoin_cash(BitcoinCashNetwork::Chipnet).unwrap();
        assert_eq!(
            seeds.hostnames,
            vec!["p2poolv2-chipnet.realbitcoin.cash".to_string()]
        );
        assert_eq!(seeds.port, 6886);
    }

    /// Chipnet has a port of its own; every other Bitcoin Cash network and
    /// Bitcoin keep 6884.
    #[test]
    fn the_default_p2p_port_follows_the_bitcoin_cash_network() {
        assert_eq!(
            default_p2p_port(Chain::BitcoinCash, Some(BitcoinCashNetwork::Chipnet)),
            6886
        );
        for network in [
            BitcoinCashNetwork::Mainnet,
            BitcoinCashNetwork::Regtest,
            BitcoinCashNetwork::Scalenet,
        ] {
            assert_eq!(default_p2p_port(Chain::BitcoinCash, Some(network)), 6884);
        }
        assert_eq!(default_p2p_port(Chain::Bitcoin, None), 6884);
    }

    #[test]
    fn dns_seed_delay_is_zero_without_dial_peers() {
        assert_eq!(dns_seed_delay(false), Duration::ZERO);
    }

    #[test]
    fn dns_seed_delay_waits_for_dial_peers() {
        assert_eq!(
            dns_seed_delay(true),
            Duration::from_secs(DNS_SEED_FALLBACK_DELAY_SECS)
        );
    }

    #[test]
    fn dns_seeds_for_network_testnet4_has_seeds() {
        let seeds = dns_seeds_for_network(bitcoin::Network::Testnet4).unwrap();
        assert!(!seeds.hostnames.is_empty());
        assert_eq!(seeds.port, TESTNET4_P2P_PORT);
    }

    #[test]
    fn dns_seeds_for_network_signet_is_none() {
        assert_eq!(dns_seeds_for_network(bitcoin::Network::Signet), None);
    }

    #[test]
    fn dns_seeds_for_chain_bitcoin_testnet4_has_the_network_seeds() {
        assert_eq!(
            dns_seeds_for_chain(Chain::Bitcoin, bitcoin::Network::Testnet4, None, &[]),
            dns_seeds_for_network(bitcoin::Network::Testnet4)
        );
        assert!(
            dns_seeds_for_chain(Chain::Bitcoin, bitcoin::Network::Testnet4, None, &[]).is_some()
        );
    }

    /// Testnet4 is the network with Bitcoin seeds: a Bitcoin Cash node must
    /// not get them even with `stratum.network` set to it.
    #[test]
    fn a_bitcoin_cash_node_never_gets_bitcoin_seeds() {
        for bitcoin_cash_network in [
            None,
            Some(BitcoinCashNetwork::Mainnet),
            Some(BitcoinCashNetwork::Chipnet),
            Some(BitcoinCashNetwork::Regtest),
        ] {
            assert_eq!(
                dns_seeds_for_chain(
                    Chain::BitcoinCash,
                    bitcoin::Network::Testnet4,
                    bitcoin_cash_network,
                    &[]
                ),
                bitcoin_cash_network.and_then(dns_seeds_for_bitcoin_cash)
            );
        }
    }

    /// Mainnet and chipnet have seed lists; regtest and scalenet never have
    /// any.
    #[test]
    fn bitcoin_cash_seeds_are_picked_by_bitcoin_cash_network() {
        assert_eq!(
            dns_seeds_for_bitcoin_cash(BitcoinCashNetwork::Mainnet),
            DnsSeeds::new(BITCOIN_CASH_MAINNET_SEED_HOSTNAMES, 6884)
        );
        assert_eq!(
            dns_seeds_for_bitcoin_cash(BitcoinCashNetwork::Chipnet),
            DnsSeeds::new(BITCOIN_CASH_CHIPNET_SEED_HOSTNAMES, 6886)
        );
        assert_eq!(
            dns_seeds_for_bitcoin_cash(BitcoinCashNetwork::Regtest),
            None
        );
        assert_eq!(
            dns_seeds_for_bitcoin_cash(BitcoinCashNetwork::Scalenet),
            None
        );
    }

    /// `dns_seed_hosts` replaces the built-in list, on the network's seed
    /// port.
    #[test]
    fn configured_seed_hosts_replace_the_built_in_ones() {
        let configured = vec!["seed.example.org".to_string()];
        assert_eq!(
            dns_seeds_for_chain(
                Chain::BitcoinCash,
                bitcoin::Network::Testnet,
                Some(BitcoinCashNetwork::Chipnet),
                &configured
            ),
            Some(DnsSeeds {
                hostnames: configured.clone(),
                port: 6886,
                freedom_names_dns: None,
            })
        );
        // Regtest has no built-in seeds; configured ones take its port.
        assert_eq!(
            dns_seeds_for_chain(
                Chain::BitcoinCash,
                bitcoin::Network::Regtest,
                Some(BitcoinCashNetwork::Regtest),
                &configured
            ),
            Some(DnsSeeds {
                hostnames: configured.clone(),
                port: 6884,
                freedom_names_dns: None,
            })
        );
        assert_eq!(
            dns_seeds_for_chain(
                Chain::Bitcoin,
                bitcoin::Network::Testnet4,
                None,
                &configured
            ),
            Some(DnsSeeds {
                hostnames: configured,
                port: TESTNET4_P2P_PORT,
                freedom_names_dns: None,
            })
        );
    }

    #[tokio::test(start_paused = true)]
    async fn dial_dns_seeds_dials_fast_seed_before_stalled_seed_times_out() {
        let seeds = DnsSeeds::new(&["stalled.seed", "healthy.seed"], TESTNET4_P2P_PORT).unwrap();
        let (sender, mut receiver) = mpsc::channel::<SwarmSend<()>>(16);
        let started = Instant::now();

        let dial_task = tokio::spawn(async move {
            dial_dns_seeds_with(&seeds, sender, |hostname, port| async move {
                match hostname {
                    "stalled.seed" => {
                        pending::<()>().await;
                        Ok(Vec::new().into_iter())
                    }
                    "healthy.seed" => {
                        sleep(Duration::from_millis(50)).await;
                        Ok(vec![SocketAddr::from(([23, 227, 187, 89], port))].into_iter())
                    }
                    other => panic!("unexpected seed hostname: {other}"),
                }
            })
            .await
        });

        let expected: Multiaddr = "/ip4/23.227.187.89/tcp/46884".parse().unwrap();
        match receiver.recv().await {
            Some(SwarmSend::Dial(address)) => assert_eq!(address, expected),
            other => panic!("expected dial message, got {other:?}"),
        }
        assert_eq!(started.elapsed(), Duration::from_millis(50));

        dial_task.await.unwrap();
        assert_eq!(
            started.elapsed(),
            Duration::from_secs(DNS_SEED_LOOKUP_TIMEOUT_SECS)
        );
        assert!(receiver.recv().await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn dial_dns_seeds_runs_lookups_in_parallel() {
        let seeds = DnsSeeds::new(&["first.seed", "second.seed"], TESTNET4_P2P_PORT).unwrap();
        let (sender, mut receiver) = mpsc::channel::<SwarmSend<()>>(16);
        let lookup_delay = Duration::from_secs(DNS_SEED_LOOKUP_TIMEOUT_SECS - 1);
        let started = Instant::now();

        dial_dns_seeds_with(&seeds, sender, move |hostname, port| async move {
            sleep(lookup_delay).await;
            match hostname {
                "first.seed" => Ok(vec![SocketAddr::from(([23, 227, 187, 89], port))].into_iter()),
                "second.seed" => Ok(vec![SocketAddr::from(([23, 227, 187, 90], port))].into_iter()),
                other => panic!("unexpected seed hostname: {other}"),
            }
        })
        .await;

        assert_eq!(started.elapsed(), lookup_delay);
        let first_address = match receiver.recv().await {
            Some(SwarmSend::Dial(address)) => address,
            other => panic!("expected first dial message, got {other:?}"),
        };
        let second_address = match receiver.recv().await {
            Some(SwarmSend::Dial(address)) => address,
            other => panic!("expected second dial message, got {other:?}"),
        };
        assert!(receiver.recv().await.is_none());

        let first_expected: Multiaddr = "/ip4/23.227.187.89/tcp/46884".parse().unwrap();
        let second_expected: Multiaddr = "/ip4/23.227.187.90/tcp/46884".parse().unwrap();
        assert_eq!(
            HashSet::from([first_address, second_address]),
            HashSet::from([first_expected, second_expected])
        );
    }

    #[tokio::test(start_paused = true)]
    async fn dial_dns_seeds_skips_failed_seed_and_deduplicates() {
        let seeds = DnsSeeds::new(
            &["failing.seed", "first.seed", "second.seed"],
            TESTNET4_P2P_PORT,
        )
        .unwrap();
        let (sender, mut receiver) = mpsc::channel::<SwarmSend<()>>(16);

        dial_dns_seeds_with(&seeds, sender, |hostname, port| async move {
            match hostname {
                "failing.seed" => Err(io::Error::other("lookup failed")),
                "first.seed" => Ok(vec![
                    SocketAddr::from(([23, 227, 187, 89], port)),
                    SocketAddr::from(([23, 227, 187, 90], port)),
                ]
                .into_iter()),
                "second.seed" => Ok(vec![
                    SocketAddr::from(([23, 227, 187, 90], port)),
                    SocketAddr::from(([23, 227, 187, 91], port)),
                ]
                .into_iter()),
                other => panic!("unexpected seed hostname: {other}"),
            }
        })
        .await;

        let first_address = match receiver.recv().await {
            Some(SwarmSend::Dial(address)) => address,
            other => panic!("expected first dial message, got {other:?}"),
        };
        let second_address = match receiver.recv().await {
            Some(SwarmSend::Dial(address)) => address,
            other => panic!("expected second dial message, got {other:?}"),
        };
        let third_address = match receiver.recv().await {
            Some(SwarmSend::Dial(address)) => address,
            other => panic!("expected third dial message, got {other:?}"),
        };
        assert!(receiver.recv().await.is_none());

        let first_expected: Multiaddr = "/ip4/23.227.187.89/tcp/46884".parse().unwrap();
        let second_expected: Multiaddr = "/ip4/23.227.187.90/tcp/46884".parse().unwrap();
        let third_expected: Multiaddr = "/ip4/23.227.187.91/tcp/46884".parse().unwrap();
        assert_eq!(
            HashSet::from([first_address, second_address, third_address]),
            HashSet::from([first_expected, second_expected, third_expected])
        );
    }

    #[tokio::test(start_paused = true)]
    async fn spawn_dns_seed_dials_empty_hostnames_dials_nothing() {
        let seeds = DnsSeeds {
            hostnames: Vec::new(),
            port: TESTNET4_P2P_PORT,
            freedom_names_dns: None,
        };
        let (sender, mut receiver) = mpsc::channel::<SwarmSend<()>>(16);

        spawn_dns_seed_dials(seeds, sender);

        assert!(receiver.recv().await.is_none());
    }

    /// The resolvers of a node whose system and Freedom Names servers each
    /// know one name, and those servers.
    async fn resolvers() -> (SeedResolvers, [tokio::task::JoinHandle<()>; 2]) {
        let (system, system_server) = freedom_names::test_support::spawn_mock_dns_server(
            "seed.example.org",
            [198, 51, 100, 9].into(),
        )
        .await;
        let (freedom_names, freedom_names_server) =
            freedom_names::test_support::spawn_mock_dns_server("seed.fn", [203, 0, 113, 7].into())
                .await;
        (
            SeedResolvers {
                system: freedom_names::build_resolver(system),
                freedom_names: Some(freedom_names::build_resolver(freedom_names)),
            },
            [system_server, freedom_names_server],
        )
    }

    #[tokio::test]
    async fn a_freedom_name_is_looked_up_at_its_own_server_and_others_at_the_systems() {
        let (resolvers, servers) = resolvers().await;
        let freedom_name = resolvers.look_up("seed.fn", 6886).await.unwrap();
        assert!(freedom_name.eq(["203.0.113.7:6886".parse().unwrap()]));
        let other = resolvers.look_up("seed.example.org", 6886).await.unwrap();
        assert!(other.eq(["198.51.100.9:6886".parse().unwrap()]));
        servers.iter().for_each(|server| server.abort());
    }

    /// With a server for Freedom Names, no `.fn` name reaches the resolver of
    /// the system, even when that server cannot be asked.
    #[tokio::test]
    async fn a_freedom_name_never_falls_back_to_the_systems_resolver() {
        let (server, task) =
            freedom_names::test_support::spawn_mock_dns_server("seed.fn", [203, 0, 113, 7].into())
                .await;
        let resolvers = SeedResolvers {
            system: freedom_names::build_resolver(server),
            freedom_names: Some(Err(io::Error::other("unavailable"))),
        };
        assert!(resolvers.look_up("seed.fn", 6886).await.is_err());
        task.abort();
    }

    #[test]
    fn a_node_that_asks_no_other_resolver_keeps_only_the_freedom_names() {
        let seeds = DnsSeeds::new(&["seed.example.org", "seed.fn:6890"], 6886).unwrap();
        let kept = seeds.only_freedom_names().unwrap();
        assert_eq!(kept.hostnames, vec!["seed.fn:6890".to_string()]);
        let others = DnsSeeds::new(&["seed.example.org"], 6886).unwrap();
        assert_eq!(others.only_freedom_names(), None);
    }

    #[tokio::test(start_paused = true)]
    async fn dial_dns_seeds_stops_early_when_swarm_channel_closed() {
        let seeds = DnsSeeds::new(&["stalled.seed", "healthy.seed"], TESTNET4_P2P_PORT).unwrap();
        let (sender, receiver) = mpsc::channel::<SwarmSend<()>>(1);
        drop(receiver);
        let started = Instant::now();

        dial_dns_seeds_with(&seeds, sender, |hostname, port| async move {
            match hostname {
                "stalled.seed" => {
                    pending::<()>().await;
                    Ok(Vec::new().into_iter())
                }
                "healthy.seed" => {
                    sleep(Duration::from_millis(50)).await;
                    Ok(vec![SocketAddr::from(([23, 227, 187, 89], port))].into_iter())
                }
                other => panic!("unexpected seed hostname: {other}"),
            }
        })
        .await;

        assert_eq!(started.elapsed(), Duration::from_millis(50));
    }
}
