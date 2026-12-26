// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::freedom_names::is_freedom_name;
use super::i2p::ADDRESS_BYTES as I2P_ADDRESS_BYTES;
use super::onion::is_valid_onion3;
use super::yggdrasil;
use crate::config::{NetworkConfig, PeerNetwork};
use bitcoin::secp256k1::rand::seq::SliceRandom;
use bitcoin::secp256k1::rand::thread_rng;
use libp2p::Multiaddr;
use libp2p::multiaddr::Protocol;
use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// Returns true if an IPv4 address is globally routable.
/// Rejects loopback, private (RFC 1918), link-local, unspecified,
/// broadcast, documentation, shared address space, multicast,
/// reserved, and benchmarking ranges.
fn is_ipv4_global(ip: &std::net::Ipv4Addr) -> bool {
    let octets = ip.octets();
    let first = octets[0];
    let second = octets[1];
    // Unspecified (0.0.0.0/8)
    if first == 0 {
        return false;
    }
    // Loopback (127.0.0.0/8)
    if ip.is_loopback() {
        return false;
    }
    // Private: 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16
    if ip.is_private() {
        return false;
    }
    // Link-local (169.254.0.0/16)
    if ip.is_link_local() {
        return false;
    }
    // Broadcast (255.255.255.255)
    if ip.is_broadcast() {
        return false;
    }
    // Documentation: 192.0.2.0/24, 198.51.100.0/24, 203.0.113.0/24
    // IETF Protocol Assignments: 192.0.0.0/24
    if (first == 192 && second == 0 && (octets[2] == 0 || octets[2] == 2))
        || (first == 198 && second == 51 && octets[2] == 100)
        || (first == 203 && second == 0 && octets[2] == 113)
    {
        return false;
    }
    // Shared address space (100.64.0.0/10)
    if first == 100 && (second & 0xC0) == 64 {
        return false;
    }
    // Multicast (224.0.0.0/4)
    if (224..=239).contains(&first) {
        return false;
    }
    // Reserved for future use (240.0.0.0/4, excluding broadcast)
    if first >= 240 {
        return false;
    }
    // Benchmarking (198.18.0.0/15)
    if first == 198 && (second == 18 || second == 19) {
        return false;
    }
    true
}

/// Returns true if an IPv6 address is globally routable.
/// Rejects loopback, unspecified, link-local, site-local, unique local,
/// documentation, discard-only, benchmarking, Teredo, ORCHID, SRv6 SIDs,
/// IPv4-compatible, IPv4-mapped, IPv4-translated, local-use NAT64, and
/// well-known NAT64 or 6to4 addresses whose embedded IPv4 is not global.
fn is_ipv6_global(ip: &std::net::Ipv6Addr) -> bool {
    if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() {
        return false;
    }
    let segments = ip.segments();
    // Link-local (fe80::/10) and deprecated site-local (fec0::/10)
    if (segments[0] & 0xFFC0) == 0xFE80 || (segments[0] & 0xFFC0) == 0xFEC0 {
        return false;
    }
    // Unique local (fc00::/7)
    if (segments[0] & 0xFE00) == 0xFC00 {
        return false;
    }
    // Documentation (2001:db8::/32 and 3fff::/20)
    if (segments[0] == 0x2001 && segments[1] == 0x0DB8)
        || (segments[0] == 0x3FFF && (segments[1] & 0xF000) == 0)
    {
        return false;
    }
    // Teredo (2001:0::/32), benchmarking (2001:2::/48), ORCHID/ORCHIDv2
    // (2001:10::/28, 2001:20::/28)
    if segments[0] == 0x2001
        && (segments[1] == 0
            || (segments[1] == 0x0002 && segments[2] == 0)
            || (segments[1] & 0xFFF0) == 0x0010
            || (segments[1] & 0xFFF0) == 0x0020)
    {
        return false;
    }
    // 6to4 (2002::/16, RFC 3056): check the embedded IPv4.
    if segments[0] == 0x2002 {
        let ipv4 = Ipv4Addr::from((u32::from(segments[1]) << 16) | u32::from(segments[2]));
        return is_ipv4_global(&ipv4);
    }
    // SRv6 SIDs (5f00::/16, RFC 9602)
    if segments[0] == 0x5F00 {
        return false;
    }
    // Discard-only (100::/64, RFC 6666)
    if segments[0] == 0x0100 && segments[1] == 0 && segments[2] == 0 && segments[3] == 0 {
        return false;
    }
    // IPv4-compatible (deprecated, ::/96) and IPv4-mapped (::ffff:0:0/96)
    if segments[0] == 0
        && segments[1] == 0
        && segments[2] == 0
        && segments[3] == 0
        && segments[4] == 0
        && (segments[5] == 0 || segments[5] == 0xFFFF)
    {
        return false;
    }
    // IPv4-translated (::ffff:0:0:0/96, RFC 2765)
    if segments[0] == 0
        && segments[1] == 0
        && segments[2] == 0
        && segments[3] == 0
        && segments[4] == 0xFFFF
        && segments[5] == 0
    {
        return false;
    }
    // Local-use NAT64 (64:ff9b:1::/48, RFC 8215)
    if segments[0] == 0x0064 && segments[1] == 0xFF9B && segments[2] == 0x0001 {
        return false;
    }
    // Well-known NAT64 (64:ff9b::/96, RFC 6052): check the embedded IPv4.
    if segments[0] == 0x0064
        && segments[1] == 0xFF9B
        && segments[2] == 0
        && segments[3] == 0
        && segments[4] == 0
        && segments[5] == 0
    {
        let ipv4 = Ipv4Addr::from((u32::from(segments[6]) << 16) | u32::from(segments[7]));
        return is_ipv4_global(&ipv4);
    }
    true
}

/// Whether `address` is an onion or I2P address, which shows no IP.
pub(crate) fn is_onion_or_i2p(address: &Multiaddr) -> bool {
    matches!(
        address.iter().next(),
        Some(Protocol::Onion3(_) | Protocol::Garlic32(_))
    )
}

/// Whether `address` is on a network of its own on top of the internet: an
/// onion, I2P or Yggdrasil address, none of which tells the IP of its host.
pub(crate) fn is_overlay(address: &Multiaddr) -> bool {
    is_onion_or_i2p(address) || yggdrasil::is_yggdrasil_multiaddr(address)
}

/// Whether both addresses begin with an IP address of the same version, so
/// that who listens on one may be reached at the other. A Yggdrasil address
/// is on a network of its own.
pub(crate) fn is_same_ip_version(one: &Multiaddr, other: &Multiaddr) -> bool {
    !is_overlay(one)
        && !is_overlay(other)
        && matches!(
            (one.iter().next(), other.iter().next()),
            (Some(Protocol::Ip4(_)), Some(Protocol::Ip4(_)))
                | (Some(Protocol::Ip6(_)), Some(Protocol::Ip6(_)))
        )
}

/// Whether `address` names one host: its first component does, and only a TCP
/// port and a peer ID follow. The TCP transport connects to the last IP
/// address in what it is given, so a second host would be the one dialed while
/// the first is the one judged.
fn names_one_host(address: &Multiaddr) -> bool {
    address
        .iter()
        .skip(1)
        .all(|protocol| matches!(protocol, Protocol::Tcp(_) | Protocol::P2p(_)))
}

/// Whether `address` begins with a loopback IP address, where only this
/// computer gets in.
pub(crate) fn is_loopback(address: &Multiaddr) -> bool {
    match address.iter().next() {
        Some(Protocol::Ip4(ip)) => ip.is_loopback(),
        Some(Protocol::Ip6(ip)) => ip.is_loopback(),
        _ => false,
    }
}

/// `addresses` with at most one left in each network group, chosen at random,
/// so that whoever names a peer's addresses cannot turn one dial into many
/// connections to the same host. Those without a group stay: loopback and
/// private ones, which only regtest dials.
pub(crate) fn one_per_group(mut addresses: Vec<Multiaddr>) -> Vec<Multiaddr> {
    addresses.shuffle(&mut thread_rng());
    let mut groups = HashSet::with_capacity(addresses.len());
    addresses.retain(|address| network_group(address).is_none_or(|group| groups.insert(group)));
    addresses
}

/// Returns true if the multiaddr contains a globally routable IP address.
/// Rejects loopback, private, link-local, and unspecified addresses.
pub fn is_routable_multiaddr(address: &Multiaddr) -> bool {
    for protocol in address.iter() {
        match protocol {
            Protocol::Ip4(ip) => return is_ipv4_global(&ip),
            Protocol::Ip6(ip) => return is_ipv6_global(&ip),
            _ => {}
        }
    }
    false
}

/// The networks the node dials peers on (`NetworkConfig::dials`): those
/// `onlynet` lists, or IPv4, IPv6, through a Tor proxy onion, and through an
/// I2P SAM bridge I2P.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Reachable {
    ipv4: bool,
    ipv6: bool,
    /// Whether `onlynet` allows onion, so onion becomes reachable once the
    /// node has a proxy for it (`with_onion_proxy`).
    onion_allowed: bool,
    onion: bool,
    i2p: bool,
    /// Whether `onlynet` allows Yggdrasil and `proxy_clearnet` is off, so
    /// Yggdrasil becomes reachable when the host has a `200::/7` address.
    yggdrasil_allowed: bool,
    yggdrasil: bool,
    /// Whether the node looks `.fn` names up itself (`freedom_names_dns`),
    /// which may lead to Yggdrasil addresses.
    freedom_names: bool,
}

impl Reachable {
    /// The networks the node dials from the start: onion only with a
    /// `tor_proxy`, and Yggdrasil only while the host is on it
    /// (`with_yggdrasil`).
    pub(crate) fn from_config(config: &NetworkConfig) -> Self {
        Self {
            ipv4: config.dials(PeerNetwork::Ipv4),
            ipv6: config.dials(PeerNetwork::Ipv6),
            onion_allowed: config.onlynet_allows(PeerNetwork::Onion),
            onion: config.dials(PeerNetwork::Onion),
            i2p: config.dials(PeerNetwork::I2p),
            yggdrasil_allowed: config.dials(PeerNetwork::Yggdrasil),
            yggdrasil: false,
            freedom_names: config.freedom_names_server().is_some(),
        }
    }

    /// The same networks once the node has a proxy for onion peers, as when
    /// the Tor control port has made its onion service and the node dials
    /// through the default Tor SOCKS port: onion too, unless `onlynet`
    /// leaves it out.
    pub(crate) fn with_onion_proxy(self) -> Self {
        Self {
            onion: self.onion_allowed,
            ..self
        }
    }

    /// The same networks with Yggdrasil while this host `is_up` on it, unless
    /// `onlynet` leaves it out or `proxy_clearnet` is on.
    pub(crate) fn with_yggdrasil(self, is_up: bool) -> Self {
        Self {
            yggdrasil: is_up && self.yggdrasil_allowed,
            ..self
        }
    }

    /// Whether `address` is on a network the node dials, by its first
    /// component. An address in `200::/7` is Yggdrasil's, any other IPv6
    /// address clearnet. A host name is clearnet: `/dns4` is IPv4, `/dns6`
    /// IPv6, and `/dns` or `/dnsaddr` either; a `.fn` name the node looks up
    /// itself may be on Yggdrasil as well. No other address is dialable, and
    /// none that names a second host behind the first (`names_one_host`).
    pub(crate) fn allows(self, address: &Multiaddr) -> bool {
        if !names_one_host(address) {
            return false;
        }
        match address.iter().next() {
            Some(Protocol::Ip4(_) | Protocol::Dns4(_)) => self.ipv4,
            Some(Protocol::Ip6(ip)) if yggdrasil::is_yggdrasil_ip(&ip) => self.yggdrasil,
            Some(Protocol::Ip6(_)) => self.ipv6,
            Some(Protocol::Dns6(host)) => self.ipv6 || self.may_be_on_yggdrasil(&host),
            Some(Protocol::Dns(host) | Protocol::Dnsaddr(host)) => {
                self.ipv4 || self.ipv6 || self.may_be_on_yggdrasil(&host)
            }
            Some(Protocol::Onion3(_)) => self.onion,
            Some(Protocol::Garlic32(_)) => self.i2p,
            _ => false,
        }
    }

    /// Whether `host` is a `.fn` name this node looks up itself, while it is
    /// on Yggdrasil.
    fn may_be_on_yggdrasil(self, host: &str) -> bool {
        self.yggdrasil && self.freedom_names && is_freedom_name(host)
    }
}

/// Whether the node can reach `address`: one on a network it dials
/// (`Reachable::allows`), at a globally routable IP, a v3 onion address or a
/// 32-byte I2P address. A node without Tor neither learns nor dials onion
/// addresses, one without I2P no I2P address, and an onion-only node no IP.
pub(crate) fn is_reachable(address: &Multiaddr, reachable: Reachable) -> bool {
    reachable.allows(address)
        && (is_routable_multiaddr(address)
            || address.iter().any(|protocol| match protocol {
                Protocol::Onion3(onion3) => is_valid_onion3(onion3.hash()),
                Protocol::Garlic32(hash) => hash.len() == I2P_ADDRESS_BYTES,
                _ => false,
            }))
}

/// A network group as Bitcoin Cash Node draws one (`CNetAddr::GetGroup` in
/// `src/netaddress.cpp`): the first 16 bits of an IPv4 address or the first
/// 32 bits of an IPv6 address. Addresses in one group are cheap to get in
/// bulk; many groups are not, so outgoing peers are spread over groups. An
/// onion address's group is the first 4 bits of its key, as in Bitcoin Cash
/// Node, and an I2P address's the first 4 bits of its hash, as in Bitcoin
/// Core; such keys are cheap to make, so these groups spread peers less.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum NetworkGroup {
    Ipv4([u8; 2]),
    Ipv6([u16; 2]),
    Onion(u8),
    I2p(u8),
    Yggdrasil(u8),
}

/// The network group of the globally routable IP address, Yggdrasil address,
/// I2P address or v3 onion address in `address`, or None when it has none.
pub(crate) fn network_group(address: &Multiaddr) -> Option<NetworkGroup> {
    for protocol in address.iter() {
        match protocol {
            Protocol::Ip4(ip) => {
                let octets = ip.octets();
                return is_ipv4_global(&ip).then_some(NetworkGroup::Ipv4([octets[0], octets[1]]));
            }
            Protocol::Ip6(ip) => {
                if yggdrasil::is_yggdrasil_ip(&ip) {
                    return Some(NetworkGroup::Yggdrasil(ip.octets()[2] >> 4));
                }
                let segments = ip.segments();
                return is_ipv6_global(&ip)
                    .then_some(NetworkGroup::Ipv6([segments[0], segments[1]]));
            }
            Protocol::Onion3(onion) => {
                let key = onion.hash();
                return is_valid_onion3(key).then_some(NetworkGroup::Onion(key[0] >> 4));
            }
            Protocol::Garlic32(hash) => {
                return (hash.len() == I2P_ADDRESS_BYTES).then(|| NetworkGroup::I2p(hash[0] >> 4));
            }
            _ => {}
        }
    }
    None
}

/// The one of `listen_addresses` that Tor and the I2P router forward to: the
/// first IPv4 one, on which a running node always listens, or without any the
/// first.
pub(crate) fn main_listen_address(listen_addresses: &[String]) -> Option<&str> {
    listen_addresses
        .iter()
        .find(|address| address.starts_with("/ip4/"))
        .or(listen_addresses.first())
        .map(String::as_str)
}

/// The IP of a listen address for Tor or an I2P router to forward to: the
/// loopback address for an unspecified one.
pub(crate) fn forward_target_ip(listen_address: &str) -> Option<IpAddr> {
    let address = listen_address.parse::<Multiaddr>().ok()?;
    match address.iter().next()? {
        Protocol::Ip4(ip) if ip.is_unspecified() => Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
        Protocol::Ip4(ip) => Some(IpAddr::V4(ip)),
        Protocol::Ip6(ip) if ip.is_unspecified() => Some(IpAddr::V6(Ipv6Addr::LOCALHOST)),
        Protocol::Ip6(ip) => Some(IpAddr::V6(ip)),
        _ => None,
    }
}

/// Extracts the TCP port from a multiaddr string (e.g. "/ip4/0.0.0.0/tcp/6884").
/// Returns None if the string is not a valid multiaddr, has no TCP component,
/// or the port is 0 (ephemeral).
pub fn extract_listen_port(listen_address: &str) -> Option<u16> {
    let multiaddr: Multiaddr = listen_address.parse().ok()?;
    extract_tcp_port(&multiaddr)
}

/// Extracts a non-zero TCP port from a parsed multiaddr.
/// Returns None if no TCP component is present or the port is 0.
pub fn extract_tcp_port(address: &Multiaddr) -> Option<u16> {
    for protocol in address.iter() {
        if let Protocol::Tcp(port) = protocol {
            if port > 0 {
                return Some(port);
            }
            return None;
        }
    }
    None
}

/// Builds an external multiaddr by taking the IP from `observed_addr` and
/// replacing the port with `listen_port`. Returns None if the observed address
/// has no IP component or the IP is not globally routable.
pub fn build_external_address(observed_addr: &Multiaddr, listen_port: u16) -> Option<Multiaddr> {
    for protocol in observed_addr.iter() {
        match protocol {
            Protocol::Ip4(ip) => {
                if is_ipv4_global(&ip) {
                    let mut addr = Multiaddr::empty();
                    addr.push(Protocol::Ip4(ip));
                    addr.push(Protocol::Tcp(listen_port));
                    return Some(addr);
                }
                return None;
            }
            Protocol::Ip6(ip) => {
                if is_ipv6_global(&ip) {
                    let mut addr = Multiaddr::empty();
                    addr.push(Protocol::Ip6(ip));
                    addr.push(Protocol::Tcp(listen_port));
                    return Some(addr);
                }
                return None;
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rejects_loopback() {
        let addr: Multiaddr = "/ip4/127.0.0.1/tcp/6884".parse().unwrap();
        assert!(!is_routable_multiaddr(&addr));
    }

    #[test]
    fn test_rejects_private_10() {
        let addr: Multiaddr = "/ip4/10.0.0.1/tcp/6884".parse().unwrap();
        assert!(!is_routable_multiaddr(&addr));
    }

    #[test]
    fn test_rejects_private_172() {
        let addr: Multiaddr = "/ip4/172.16.0.1/tcp/6884".parse().unwrap();
        assert!(!is_routable_multiaddr(&addr));
    }

    #[test]
    fn test_rejects_private_192() {
        let addr: Multiaddr = "/ip4/192.168.1.1/tcp/6884".parse().unwrap();
        assert!(!is_routable_multiaddr(&addr));
    }

    #[test]
    fn test_rejects_unspecified() {
        let addr: Multiaddr = "/ip4/0.0.0.0/tcp/6884".parse().unwrap();
        assert!(!is_routable_multiaddr(&addr));
    }

    #[test]
    fn test_rejects_ipv6_loopback() {
        let addr: Multiaddr = "/ip6/::1/tcp/6884".parse().unwrap();
        assert!(!is_routable_multiaddr(&addr));
    }

    #[test]
    fn test_rejects_ipv6_link_local() {
        let addr: Multiaddr = "/ip6/fe80::1/tcp/6884".parse().unwrap();
        assert!(!is_routable_multiaddr(&addr));
    }

    #[test]
    fn test_rejects_ipv6_unique_local() {
        let addr: Multiaddr = "/ip6/fd00::1/tcp/6884".parse().unwrap();
        assert!(!is_routable_multiaddr(&addr));
    }

    #[test]
    fn test_rejects_ipv6_documentation() {
        let addr: Multiaddr = "/ip6/2001:db8::1/tcp/6884".parse().unwrap();
        assert!(!is_routable_multiaddr(&addr));
    }

    #[test]
    fn test_rejects_ipv6_discard_only() {
        let addr: Multiaddr = "/ip6/100::1/tcp/6884".parse().unwrap();
        assert!(!is_routable_multiaddr(&addr));
    }

    #[test]
    fn test_rejects_ipv4_mapped_ipv6() {
        let addr: Multiaddr = "/ip6/::ffff:192.0.2.1/tcp/6884".parse().unwrap();
        assert!(!is_routable_multiaddr(&addr));
    }

    #[test]
    fn test_accepts_public_ipv4() {
        let addr: Multiaddr = "/ip4/8.8.8.8/tcp/6884".parse().unwrap();
        assert!(is_routable_multiaddr(&addr));
    }

    #[test]
    fn test_accepts_public_ipv6() {
        let addr: Multiaddr = "/ip6/2001:4860:4860::8888/tcp/6884".parse().unwrap();
        assert!(is_routable_multiaddr(&addr));
    }

    #[test]
    fn test_rejects_no_ip() {
        let addr: Multiaddr = "/tcp/6884".parse().unwrap();
        assert!(!is_routable_multiaddr(&addr));
    }

    #[test]
    fn test_rejects_shared_address_space() {
        let addr: Multiaddr = "/ip4/100.64.0.1/tcp/6884".parse().unwrap();
        assert!(!is_routable_multiaddr(&addr));
    }

    #[test]
    fn test_rejects_documentation_range() {
        let addr: Multiaddr = "/ip4/192.0.2.1/tcp/6884".parse().unwrap();
        assert!(!is_routable_multiaddr(&addr));
    }

    #[test]
    fn test_rejects_multicast() {
        let addr: Multiaddr = "/ip4/224.0.0.1/tcp/6884".parse().unwrap();
        assert!(!is_routable_multiaddr(&addr));
    }

    #[test]
    fn test_rejects_reserved() {
        let addr: Multiaddr = "/ip4/240.0.0.1/tcp/6884".parse().unwrap();
        assert!(!is_routable_multiaddr(&addr));
    }

    #[test]
    fn test_rejects_benchmarking() {
        let addr: Multiaddr = "/ip4/198.18.0.1/tcp/6884".parse().unwrap();
        assert!(!is_routable_multiaddr(&addr));
    }

    #[test]
    fn ipv4_global_boundaries_reject_every_reserved_range_and_accept_neighbors() {
        let check = |ip: &str, expected: bool| {
            let addr: Multiaddr = format!("/ip4/{ip}/tcp/6884").parse().unwrap();
            assert_eq!(is_routable_multiaddr(&addr), expected, "ipv4 {ip}");
        };
        for (non_global, neighbors) in [
            (&["0.0.0.0", "0.255.255.255"][..], &["1.0.0.0"][..]),
            (
                &["10.0.0.0", "10.255.255.255"],
                &["9.255.255.255", "11.0.0.0"],
            ),
            (
                &["100.64.0.0", "100.127.255.255"],
                &["100.63.255.255", "100.128.0.0"],
            ),
            (
                &["127.0.0.0", "127.255.255.255"],
                &["126.255.255.255", "128.0.0.0"],
            ),
            (
                &["169.254.0.0", "169.254.255.255"],
                &["169.253.255.255", "169.255.0.0"],
            ),
            (
                &["172.16.0.0", "172.31.255.255"],
                &["172.15.255.255", "172.32.0.0"],
            ),
            (
                &["192.0.0.0", "192.0.0.255"],
                &["191.255.255.255", "192.0.1.0"],
            ),
            (&["192.0.2.0", "192.0.2.255"], &["192.0.1.255", "192.0.3.0"]),
            (
                &["192.168.0.0", "192.168.255.255"],
                &["192.167.255.255", "192.169.0.0"],
            ),
            (
                &["198.18.0.0", "198.19.255.255"],
                &["198.17.255.255", "198.20.0.0"],
            ),
            (
                &["198.51.100.0", "198.51.100.255"],
                &["198.51.99.255", "198.51.101.0"],
            ),
            (
                &["203.0.113.0", "203.0.113.255"],
                &["203.0.112.255", "203.0.114.0"],
            ),
            (
                &[
                    "224.0.0.0",
                    "239.255.255.255",
                    "240.0.0.0",
                    "255.255.255.254",
                    "255.255.255.255",
                ],
                &["223.255.255.255"],
            ),
        ] {
            for ip in non_global {
                check(ip, false);
            }
            for ip in neighbors {
                check(ip, true);
            }
        }
    }

    #[test]
    fn ipv6_global_boundaries_cover_mapped_translated_nat64_and_reserved_ranges() {
        let check = |ip: &str, expected: bool| {
            let addr: Multiaddr = format!("/ip6/{ip}/tcp/6884").parse().unwrap();
            assert_eq!(is_routable_multiaddr(&addr), expected, "ipv6 {ip}");
        };
        for (non_global, neighbors) in [
            // ::/96 (IPv4-compatible, unspecified, loopback)
            (
                &["::", "::1", "::255.255.255.255"][..],
                &["0:0:0:0:0:1::"][..],
            ),
            // IPv4-mapped ::ffff:0:0/96
            (
                &[
                    "::ffff:0.0.0.0",
                    "::ffff:127.0.0.1",
                    "::ffff:8.8.8.8",
                    "::ffff:255.255.255.255",
                ],
                &["0:0:0:0:0:fffe:ffff:ffff", "0:0:0:0:1::"],
            ),
            // IPv4-translated ::ffff:0:0:0/96
            (
                &["0:0:0:0:ffff::", "0:0:0:0:ffff:0:ffff:ffff"],
                &["0:0:0:0:fffe:ffff:ffff:ffff", "0:0:0:0:ffff:1::"],
            ),
            // Local-use NAT64 64:ff9b:1::/48
            (
                &[
                    "64:ff9b:1::",
                    "64:ff9b:1::8.8.8.8",
                    "64:ff9b:1:ffff:ffff:ffff:ffff:ffff",
                ],
                &["64:ff9b:0:ffff:ffff:ffff:ffff:ffff", "64:ff9b:2::"],
            ),
            // Well-known NAT64 64:ff9b::/96 (embedded IPv4 decides)
            (
                &[
                    "64:ff9b::0.0.0.0",
                    "64:ff9b::0.255.255.255",
                    "64:ff9b::10.0.0.0",
                    "64:ff9b::10.255.255.255",
                    "64:ff9b::100.64.0.0",
                    "64:ff9b::100.127.255.255",
                    "64:ff9b::127.0.0.0",
                    "64:ff9b::127.255.255.255",
                    "64:ff9b::169.254.0.0",
                    "64:ff9b::169.254.255.255",
                    "64:ff9b::172.16.0.0",
                    "64:ff9b::172.31.255.255",
                    "64:ff9b::192.168.0.0",
                    "64:ff9b::192.168.255.255",
                    "64:ff9b::224.0.0.0",
                    "64:ff9b::255.255.255.255",
                ],
                &[
                    "64:ff9a:ffff:ffff:ffff:ffff:ffff:ffff",
                    "64:ff9b:0:0:0:1::",
                    "64:ff9b::1.0.0.0",
                    "64:ff9b::9.255.255.255",
                    "64:ff9b::104.164.55.69",
                    "64:ff9b::223.255.255.255",
                ],
            ),
            // Discard-only 100::/64
            (
                &["100::", "100::ffff:ffff:ffff:ffff"],
                &["ff:ffff:ffff:ffff:ffff:ffff:ffff:ffff", "100:0:0:1::"],
            ),
            // Documentation 2001:db8::/32 and 3fff::/20
            (
                &["2001:db8::", "2001:db8:ffff:ffff:ffff:ffff:ffff:ffff"],
                &["2001:db7:ffff:ffff:ffff:ffff:ffff:ffff", "2001:db9::"],
            ),
            (
                &["3fff::", "3fff:0fff:ffff:ffff:ffff:ffff:ffff:ffff"],
                &["3ffe:ffff:ffff:ffff:ffff:ffff:ffff:ffff", "3fff:1000::"],
            ),
            // Teredo 2001:0::/32, benchmarking 2001:2::/48, ORCHID 2001:10::/28 and 2001:20::/28
            (
                &["2001::", "2001:0:ffff:ffff:ffff:ffff:ffff:ffff"],
                &["2000:ffff:ffff:ffff:ffff:ffff:ffff:ffff", "2001:1::"],
            ),
            (
                &["2001:2::", "2001:2:0:ffff:ffff:ffff:ffff:ffff"],
                &["2001:1:ffff:ffff:ffff:ffff:ffff:ffff", "2001:2:1::"],
            ),
            (
                &[
                    "2001:10::",
                    "2001:1f:ffff:ffff:ffff:ffff:ffff:ffff",
                    "2001:20::",
                    "2001:2f:ffff:ffff:ffff:ffff:ffff:ffff",
                ],
                &["2001:f:ffff:ffff:ffff:ffff:ffff:ffff", "2001:30::"],
            ),
            // 6to4 2002::/16 (embedded IPv4 decides)
            (
                &[
                    "2002:7f00:1::",
                    "2002:c0a8:101::",
                    "2002:6440:1::",
                    "2002:c000:1::",
                ],
                &[
                    "2001:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
                    "2002:0808:0808::",
                    "2003::",
                ],
            ),
            // SRv6 SIDs 5f00::/16
            (
                &["5f00::", "5f00:ffff:ffff:ffff:ffff:ffff:ffff:ffff"],
                &["5eff:ffff:ffff:ffff:ffff:ffff:ffff:ffff", "5f01::"],
            ),
            // Unique local fc00::/7
            (
                &["fc00::", "fdff:ffff:ffff:ffff:ffff:ffff:ffff:ffff"],
                &["fbff:ffff:ffff:ffff:ffff:ffff:ffff:ffff", "fe00::"],
            ),
            // Link-local fe80::/10, deprecated site-local fec0::/10, and multicast ff00::/8
            (
                &[
                    "fe80::",
                    "febf:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
                    "fec0::",
                    "feff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
                    "ff00::",
                    "ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
                ],
                &["fe7f:ffff:ffff:ffff:ffff:ffff:ffff:ffff"],
            ),
        ] {
            for ip in non_global {
                check(ip, false);
            }
            for ip in neighbors {
                check(ip, true);
            }
        }
        // Yggdrasil 200::/7 stays global.
        check("200::", true);
        check("3ff:ffff:ffff:ffff:ffff:ffff:ffff:ffff", true);
    }

    #[test]
    fn test_extract_listen_port_from_valid_multiaddr() {
        assert_eq!(extract_listen_port("/ip4/0.0.0.0/tcp/6884"), Some(6884));
    }

    #[test]
    fn test_extract_listen_port_from_ipv6() {
        assert_eq!(extract_listen_port("/ip6/::0/tcp/9999"), Some(9999));
    }

    #[test]
    fn test_extract_listen_port_returns_none_for_no_tcp() {
        assert_eq!(extract_listen_port("/ip4/0.0.0.0/udp/6884"), None);
    }

    #[test]
    fn test_extract_listen_port_returns_none_for_invalid() {
        assert_eq!(extract_listen_port("not-a-multiaddr"), None);
    }

    #[test]
    fn test_extract_listen_port_returns_none_for_ephemeral() {
        assert_eq!(extract_listen_port("/ip4/0.0.0.0/tcp/0"), None);
    }

    #[test]
    fn test_extract_tcp_port_from_resolved_address() {
        let addr: Multiaddr = "/ip4/127.0.0.1/tcp/45678".parse().unwrap();
        assert_eq!(extract_tcp_port(&addr), Some(45678));
    }

    #[test]
    fn test_extract_tcp_port_returns_none_for_zero() {
        let addr: Multiaddr = "/ip4/127.0.0.1/tcp/0".parse().unwrap();
        assert_eq!(extract_tcp_port(&addr), None);
    }

    #[test]
    fn test_build_external_address_replaces_port() {
        let observed: Multiaddr = "/ip4/8.8.8.8/tcp/54321".parse().unwrap();
        let result = build_external_address(&observed, 6884);
        let expected: Multiaddr = "/ip4/8.8.8.8/tcp/6884".parse().unwrap();
        assert_eq!(result, Some(expected));
    }

    #[test]
    fn test_build_external_address_with_ipv6() {
        let observed: Multiaddr = "/ip6/2001:4860:4860::8888/tcp/54321".parse().unwrap();
        let result = build_external_address(&observed, 6884);
        let expected: Multiaddr = "/ip6/2001:4860:4860::8888/tcp/6884".parse().unwrap();
        assert_eq!(result, Some(expected));
    }

    #[test]
    fn test_build_external_address_rejects_private() {
        let observed: Multiaddr = "/ip4/192.168.1.1/tcp/54321".parse().unwrap();
        assert_eq!(build_external_address(&observed, 6884), None);
    }

    #[test]
    fn test_build_external_address_rejects_loopback() {
        let observed: Multiaddr = "/ip4/127.0.0.1/tcp/54321".parse().unwrap();
        assert_eq!(build_external_address(&observed, 6884), None);
    }

    #[test]
    fn test_network_group_of_ipv4_is_its_slash_16() {
        let first: Multiaddr = "/ip4/8.8.4.4/tcp/6884".parse().unwrap();
        let second: Multiaddr = "/ip4/8.8.200.1/tcp/6885".parse().unwrap();
        let other: Multiaddr = "/ip4/8.9.4.4/tcp/6884".parse().unwrap();
        assert_eq!(network_group(&first), Some(NetworkGroup::Ipv4([8, 8])));
        assert_eq!(network_group(&first), network_group(&second));
        assert_ne!(network_group(&first), network_group(&other));
    }

    #[test]
    fn test_network_group_of_ipv6_is_its_slash_32() {
        let first: Multiaddr = "/ip6/2001:4860:4860::8888/tcp/6884".parse().unwrap();
        let second: Multiaddr = "/ip6/2001:4860:1::1/tcp/6884".parse().unwrap();
        let other: Multiaddr = "/ip6/2001:4861::1/tcp/6884".parse().unwrap();
        assert_eq!(
            network_group(&first),
            Some(NetworkGroup::Ipv6([0x2001, 0x4860]))
        );
        assert_eq!(network_group(&first), network_group(&second));
        assert_ne!(network_group(&first), network_group(&other));
    }

    #[test]
    fn test_network_group_is_none_for_unroutable_and_dns_addresses() {
        let loopback: Multiaddr = "/ip4/127.0.0.1/tcp/6884".parse().unwrap();
        let private: Multiaddr = "/ip4/192.168.1.1/tcp/6884".parse().unwrap();
        let dns: Multiaddr = "/dns4/pool.example.com/tcp/6884".parse().unwrap();
        assert_eq!(network_group(&loopback), None);
        assert_eq!(network_group(&private), None);
        assert_eq!(network_group(&dns), None);
    }

    #[test]
    fn yggdrasil_is_reachable_only_when_enabled_and_allowed() {
        let ygg: Multiaddr = "/ip6/201:2345:6789::1/tcp/6886".parse().unwrap();
        let clear_v6: Multiaddr = "/ip6/2001:4860:4860::8888/tcp/6886".parse().unwrap();

        let default_no_ygg = Reachable::from_config(&NetworkConfig::default());
        assert!(!default_no_ygg.allows(&ygg));
        assert!(default_no_ygg.allows(&clear_v6));

        let default_with_ygg = default_no_ygg.with_yggdrasil(true);
        assert!(default_with_ygg.allows(&ygg));
        assert!(default_with_ygg.allows(&clear_v6));
        assert!(!default_with_ygg.with_yggdrasil(false).allows(&ygg));

        let ygg_only = Reachable::from_config(&NetworkConfig {
            onlynet: Some(vec![PeerNetwork::Yggdrasil]),
            ..NetworkConfig::default()
        })
        .with_yggdrasil(true);
        assert!(ygg_only.allows(&ygg));
        assert!(!ygg_only.allows(&clear_v6));

        let no_ygg = Reachable::from_config(&NetworkConfig {
            onlynet: Some(vec![PeerNetwork::Ipv6]),
            ..NetworkConfig::default()
        })
        .with_yggdrasil(true);
        assert!(!no_ygg.allows(&ygg));
        assert!(no_ygg.allows(&clear_v6));
    }

    #[test]
    fn yggdrasil_network_group_uses_key_derived_bits_not_ipv6_slash_32() {
        let first: Multiaddr = "/ip6/200:1000::1/tcp/6886".parse().unwrap();
        let second: Multiaddr = "/ip6/200:2000::1/tcp/6886".parse().unwrap();
        let same: Multiaddr = "/ip6/200:1f00::9/tcp/6886".parse().unwrap();
        assert_eq!(network_group(&first), Some(NetworkGroup::Yggdrasil(0x1)));
        assert_eq!(network_group(&second), Some(NetworkGroup::Yggdrasil(0x2)));
        assert_eq!(network_group(&first), network_group(&same));
    }

    #[test]
    fn freedom_names_allowed_on_yggdrasil_only_with_resolver_configured() {
        let dns_fn: Multiaddr = "/dns/pool.fn/tcp/6886".parse().unwrap();
        let dns6_fn: Multiaddr = "/dns6/pool.fn/tcp/6886".parse().unwrap();
        let dns4_fn: Multiaddr = "/dns4/pool.fn/tcp/6886".parse().unwrap();
        let dns_clear: Multiaddr = "/dns/example.com/tcp/6886".parse().unwrap();

        let ygg_with_fn = Reachable::from_config(&NetworkConfig {
            onlynet: Some(vec![PeerNetwork::Yggdrasil]),
            freedom_names_dns: Some("127.0.0.1:8053".to_string()),
            ..NetworkConfig::default()
        })
        .with_yggdrasil(true);
        assert!(ygg_with_fn.allows(&dns_fn));
        assert!(ygg_with_fn.allows(&dns6_fn));
        assert!(!ygg_with_fn.allows(&dns4_fn));
        assert!(!ygg_with_fn.allows(&dns_clear));

        let ygg_no_fn = Reachable::from_config(&NetworkConfig {
            onlynet: Some(vec![PeerNetwork::Yggdrasil]),
            ..NetworkConfig::default()
        })
        .with_yggdrasil(true);
        assert!(!ygg_no_fn.allows(&dns_fn));
        assert!(!ygg_no_fn.allows(&dns6_fn));
    }

    /// The TCP transport would connect to the second IP address of these.
    #[test]
    fn an_address_with_a_second_host_behind_the_first_is_not_dialed() {
        let peer = libp2p::PeerId::random();
        let on_every_network =
            Reachable::from_config(&NetworkConfig::default()).with_yggdrasil(true);
        for (first, second) in [
            ("/ip6/201:2345:6789::1/tcp/1", "/ip4/8.8.8.8/tcp/6884"),
            ("/ip4/8.8.8.8/tcp/1", "/ip4/192.168.1.1/tcp/80"),
            ("/ip4/8.8.8.8/tcp/1", "/ip6/2001:4860:4860::8888/tcp/6884"),
            ("/dns4/pool.example.com/tcp/1", "/ip4/127.0.0.1/tcp/6884"),
        ] {
            let alone: Multiaddr = format!("{first}/p2p/{peer}").parse().unwrap();
            let both: Multiaddr = format!("{first}{second}/p2p/{peer}").parse().unwrap();
            assert!(on_every_network.allows(&alone), "{alone}");
            assert!(!on_every_network.allows(&both), "{both}");
            assert!(!is_reachable(&both, on_every_network), "{both}");
        }
    }

    fn addresses(texts: &[&str]) -> Vec<Multiaddr> {
        texts.iter().map(|text| text.parse().unwrap()).collect()
    }

    #[test]
    fn one_per_group_keeps_a_single_address_of_a_host_with_many_ports() {
        let same_host = addresses(&[
            "/ip4/8.8.4.4/tcp/1",
            "/ip4/8.8.4.4/tcp/2",
            "/ip4/8.8.200.1/tcp/3",
        ]);
        let kept = one_per_group(same_host.clone());
        assert_eq!(kept.len(), 1);
        assert!(same_host.contains(&kept[0]));
    }

    #[test]
    fn one_per_group_keeps_one_address_on_each_network() {
        let on_each = addresses(&[
            "/ip4/8.8.4.4/tcp/6884",
            "/ip6/2001:4860:4860::8888/tcp/6884",
            "/ip6/201:2345:6789::1/tcp/6884",
            "/onion3/2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid:6884",
            "/garlic32/ukeu3k5oycgaauneqgtnvselmt4yemvoilkln7jpvamvfx7dnkdq",
        ]);
        let mut kept = one_per_group(on_each.clone());
        kept.sort_by_key(|address| on_each.iter().position(|known| known == address));
        assert_eq!(kept, on_each);
    }

    #[test]
    fn one_per_group_keeps_addresses_without_a_group() {
        let loopback = addresses(&["/ip4/127.0.0.1/tcp/1", "/ip4/127.0.0.1/tcp/2"]);
        assert_eq!(one_per_group(loopback).len(), 2);
    }

    #[test]
    fn only_addresses_of_one_ip_version_match() {
        let of = |text: &str| text.parse::<Multiaddr>().unwrap();
        let ipv4 = of("/ip4/8.8.8.8/tcp/6884");
        let ipv6 = of("/ip6/2001:4860:4860::8888/tcp/6884");
        assert!(is_same_ip_version(&of("/ip4/0.0.0.0/tcp/6884"), &ipv4));
        assert!(is_same_ip_version(&of("/ip6/::/tcp/6884"), &ipv6));
        assert!(!is_same_ip_version(&ipv4, &ipv6));
        let onion = of("/onion3/2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid:6884");
        assert!(!is_same_ip_version(&onion, &onion));
    }

    /// A Yggdrasil address is an IPv6 one, but on a network of its own.
    #[test]
    fn a_yggdrasil_address_matches_no_ip_version() {
        let yggdrasil: Multiaddr = "/ip6/201:2345:6789::1/tcp/6884".parse().unwrap();
        let ipv6: Multiaddr = "/ip6/2001:4860:4860::8888/tcp/6884".parse().unwrap();
        assert!(!is_same_ip_version(&yggdrasil, &ipv6));
        assert!(!is_same_ip_version(&ipv6, &yggdrasil));
        assert!(!is_same_ip_version(&yggdrasil, &yggdrasil));
    }

    #[test]
    fn tor_and_i2p_forward_to_the_ipv4_listen_address_wherever_it_stands() {
        let both = [
            "/ip6/::/tcp/6886".to_string(),
            "/ip4/0.0.0.0/tcp/6884".to_string(),
        ];
        assert_eq!(main_listen_address(&both), Some("/ip4/0.0.0.0/tcp/6884"));
    }

    #[test]
    fn tor_and_i2p_forward_to_the_first_ipv6_listen_address_without_an_ipv4_one() {
        let ipv6_only = [
            "/ip6/::1/tcp/6886".to_string(),
            "/ip6/::/tcp/6887".to_string(),
        ];
        assert_eq!(main_listen_address(&ipv6_only), Some("/ip6/::1/tcp/6886"));
        assert_eq!(main_listen_address(&[]), None);
    }

    #[test]
    fn an_unspecified_listen_address_is_forwarded_to_at_loopback() {
        let loopback_v4 = Some(IpAddr::V4(Ipv4Addr::LOCALHOST));
        let loopback_v6 = Some(IpAddr::V6(Ipv6Addr::LOCALHOST));
        assert_eq!(forward_target_ip("/ip4/0.0.0.0/tcp/6884"), loopback_v4);
        assert_eq!(forward_target_ip("/ip6/::/tcp/6884"), loopback_v6);
        assert_eq!(
            forward_target_ip("/ip4/192.168.1.5/tcp/6884"),
            Some("192.168.1.5".parse().unwrap())
        );
        assert_eq!(forward_target_ip("/dns4/localhost/tcp/6884"), None);
    }
}
