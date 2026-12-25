// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::i2p::ADDRESS_BYTES as I2P_ADDRESS_BYTES;
use super::onion::is_valid_onion3;
use super::yggdrasil;
use crate::config::{NetworkConfig, PeerNetwork};
use libp2p::Multiaddr;
use libp2p::multiaddr::Protocol;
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
    if (first == 192 && second == 0 && octets[2] == 2)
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
/// Rejects loopback, unspecified, link-local, unique local,
/// documentation, discard-only, and IPv4-mapped/compatible ranges.
fn is_ipv6_global(ip: &std::net::Ipv6Addr) -> bool {
    if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() {
        return false;
    }
    let segments = ip.segments();
    // Link-local (fe80::/10)
    if (segments[0] & 0xFFC0) == 0xFE80 {
        return false;
    }
    // Unique local (fc00::/7)
    if (segments[0] & 0xFE00) == 0xFC00 {
        return false;
    }
    // Documentation (2001:db8::/32)
    if segments[0] == 0x2001 && segments[1] == 0x0DB8 {
        return false;
    }
    // Discard-only (100::/64, RFC 6666)
    if segments[0] == 0x0100 && segments[1] == 0 && segments[2] == 0 && segments[3] == 0 {
        return false;
    }
    // IPv4-mapped (::ffff:0:0/96) and IPv4-compatible (deprecated, ::/96)
    if segments[0] == 0
        && segments[1] == 0
        && segments[2] == 0
        && segments[3] == 0
        && segments[4] == 0
    {
        return false;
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

/// Whether `address` is on an overlay network (Tor onion, I2P or Yggdrasil)
/// rather than clearnet IPv4/IPv6.
pub(crate) fn is_non_clearnet_overlay(address: &Multiaddr) -> bool {
    is_onion_or_i2p(address) || yggdrasil::is_yggdrasil_multiaddr(address)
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
    /// Whether IP addresses and host names are dialed through Tor too
    /// (`proxy_clearnet`).
    clearnet_through_tor: bool,
    /// Whether `freedom_names_dns` is configured and clearnet is not proxied.
    freedom_names_dns: bool,
}

impl Reachable {
    /// The networks the node dials from the start: onion only with a
    /// `tor_proxy`, and Yggdrasil only once the host reports a local
    /// `200::/7` address (`with_yggdrasil`).
    pub(crate) fn from_config(config: &NetworkConfig) -> Self {
        Self {
            ipv4: config.dials(PeerNetwork::Ipv4),
            ipv6: config.dials(PeerNetwork::Ipv6),
            onion_allowed: config.onlynet_allows(PeerNetwork::Onion),
            onion: config.dials(PeerNetwork::Onion),
            i2p: config.dials(PeerNetwork::I2p),
            yggdrasil_allowed: config.onlynet_allows(PeerNetwork::Yggdrasil)
                && !config.proxy_clearnet,
            yggdrasil: false,
            clearnet_through_tor: config.proxy_clearnet,
            freedom_names_dns: config.freedom_names_dns.is_some() && !config.proxy_clearnet,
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

    /// The same networks when this host has a Yggdrasil `200::/7` address:
    /// Yggdrasil too, unless `onlynet` leaves it out or `proxy_clearnet` is
    /// on.
    pub(crate) fn with_yggdrasil(self) -> Self {
        Self {
            yggdrasil: self.yggdrasil_allowed,
            ..self
        }
    }

    /// Whether Yggdrasil dialing is currently active.
    pub(crate) fn allows_yggdrasil(self) -> bool {
        self.yggdrasil
    }

    /// Whether `address` is on a network the node dials, by its first
    /// component. A host name is clearnet: `/dns4` is IPv4, `/dns6` IPv6,
    /// and `/dns` or `/dnsaddr` either. Yggdrasil (`200::/7`) is checked
    /// separately from clearnet IPv6. No other address is dialable.
    pub(crate) fn allows(self, address: &Multiaddr) -> bool {
        match address.iter().next() {
            Some(Protocol::Ip4(_) | Protocol::Dns4(_)) => self.ipv4,
            Some(Protocol::Ip6(ip)) if yggdrasil::is_yggdrasil_ip(&ip) => self.yggdrasil,
            Some(Protocol::Ip6(_)) => self.ipv6,
            Some(Protocol::Dns6(host)) => {
                self.ipv6
                    || (self.yggdrasil
                        && self.freedom_names_dns
                        && super::freedom_names::is_freedom_name(host.as_ref()))
            }
            Some(Protocol::Dns(host) | Protocol::Dnsaddr(host)) => {
                self.ipv4
                    || self.ipv6
                    || (self.yggdrasil
                        && self.freedom_names_dns
                        && super::freedom_names::is_freedom_name(host.as_ref()))
            }
            Some(Protocol::Onion3(_)) => self.onion,
            Some(Protocol::Garlic32(_)) => self.i2p,
            _ => false,
        }
    }

    /// Whether the node dials `address` through a Tor exit
    /// (`proxy_clearnet`). Most exits refuse the ports pool nodes listen on,
    /// so an onion or I2P address, which needs none, goes before such a one.
    pub(crate) fn needs_an_exit(self, address: &Multiaddr) -> bool {
        self.clearnet_through_tor && !is_onion_or_i2p(address)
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

/// Extracts the TCP port from the first listen address that carries a
/// non-zero TCP port.
pub fn extract_listen_port_from_list(listen_addresses: &[String]) -> Option<u16> {
    listen_addresses
        .iter()
        .find_map(|listen_address| extract_listen_port(listen_address))
}

/// The local IP a Tor onion service or I2P router should forward inbound
/// streams to from `listen_addresses`. Prefers IPv4 over IPv6 when both are
/// configured, mapping unspecified addresses to loopback.
pub(crate) fn forward_target_ip(listen_addresses: &[String]) -> Option<IpAddr> {
    let mut ipv6_fallback = None;
    for listen_address in listen_addresses {
        let Ok(address) = listen_address.parse::<Multiaddr>() else {
            continue;
        };
        match address.iter().next() {
            Some(Protocol::Ip4(ip)) if ip.is_unspecified() => {
                return Some(IpAddr::V4(Ipv4Addr::LOCALHOST));
            }
            Some(Protocol::Ip4(ip)) => return Some(IpAddr::V4(ip)),
            Some(Protocol::Ip6(ip)) if ipv6_fallback.is_none() => {
                ipv6_fallback = Some(if ip.is_unspecified() {
                    IpAddr::V6(Ipv6Addr::LOCALHOST)
                } else {
                    IpAddr::V6(ip)
                });
            }
            _ => {}
        }
    }
    ipv6_fallback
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

    /// Only a node that dials clearnet through Tor needs an exit, and not
    /// for an onion address.
    #[test]
    fn test_tells_which_addresses_need_a_tor_exit() {
        let through_tor = |proxy_clearnet| {
            Reachable::from_config(&NetworkConfig {
                tor_proxy: Some("127.0.0.1:9050".to_string()),
                proxy_clearnet,
                ..NetworkConfig::default()
            })
        };
        let at = |address: &str| address.parse::<Multiaddr>().unwrap();
        for clearnet in ["/ip4/8.8.8.8/tcp/6884", "/dns4/pool.example.com/tcp/6884"] {
            assert!(through_tor(true).needs_an_exit(&at(clearnet)));
            assert!(!through_tor(false).needs_an_exit(&at(clearnet)));
        }
        let onion = "/onion3/2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid:6884";
        assert!(!through_tor(true).needs_an_exit(&at(onion)));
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

        let default_with_ygg = default_no_ygg.with_yggdrasil();
        assert!(default_with_ygg.allows(&ygg));
        assert!(default_with_ygg.allows(&clear_v6));

        let ygg_only = Reachable::from_config(&NetworkConfig {
            onlynet: Some(vec![PeerNetwork::Yggdrasil]),
            ..NetworkConfig::default()
        })
        .with_yggdrasil();
        assert!(ygg_only.allows(&ygg));
        assert!(!ygg_only.allows(&clear_v6));

        let no_ygg = Reachable::from_config(&NetworkConfig {
            onlynet: Some(vec![PeerNetwork::Ipv6]),
            ..NetworkConfig::default()
        })
        .with_yggdrasil();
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
        .with_yggdrasil();
        assert!(ygg_with_fn.allows(&dns_fn));
        assert!(ygg_with_fn.allows(&dns6_fn));
        assert!(!ygg_with_fn.allows(&dns4_fn));
        assert!(!ygg_with_fn.allows(&dns_clear));

        let ygg_no_fn = Reachable::from_config(&NetworkConfig {
            onlynet: Some(vec![PeerNetwork::Yggdrasil]),
            ..NetworkConfig::default()
        })
        .with_yggdrasil();
        assert!(!ygg_no_fn.allows(&dns_fn));
        assert!(!ygg_no_fn.allows(&dns6_fn));
    }
}
