// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Yggdrasil mesh network detection and address checks.
//!
//! Yggdrasil assigns addresses from `200::/7`: node addresses from `200::/8`
//! and routed subnets from `300::/8`. Addresses are derived from each node's
//! cryptographic key, so the node probes for a local Yggdrasil route without
//! sending packets and groups Yggdrasil peers differently from ISP IPv6 `/32`
//! prefixes.

use libp2p::Multiaddr;
use libp2p::multiaddr::Protocol;
use std::net::{IpAddr, Ipv6Addr, UdpSocket};

/// Probe destination inside `200::/8` used for the local routing table
/// lookup. Connecting a UDP socket sends no packets on the wire.
const YGGDRASIL_PROBE_ADDR: Ipv6Addr = Ipv6Addr::new(0x0200, 0, 0, 0, 0, 0, 0, 1);
const YGGDRASIL_PROBE_PORT: u16 = 6884;

/// Whether `ip` lies inside Yggdrasil's `200::/7` prefix (`200::/8` nodes and
/// `300::/8` subnets).
pub(crate) fn is_yggdrasil_ip(ip: &Ipv6Addr) -> bool {
    (ip.segments()[0] & 0xFE00) == 0x0200
}

/// Whether `address` begins with a Yggdrasil IPv6 address.
pub(crate) fn is_yggdrasil_multiaddr(address: &Multiaddr) -> bool {
    matches!(address.iter().next(), Some(Protocol::Ip6(ip)) if is_yggdrasil_ip(&ip))
}

/// Returns this host's source Yggdrasil address if the kernel has a route to
/// `200::/7` originating from a Yggdrasil IP. Sends no packets.
pub(crate) fn local_yggdrasil_ip() -> Option<Ipv6Addr> {
    let socket = UdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0)).ok()?;
    socket
        .connect((YGGDRASIL_PROBE_ADDR, YGGDRASIL_PROBE_PORT))
        .ok()?;
    match socket.local_addr().ok()?.ip() {
        IpAddr::V6(ip) if is_yggdrasil_ip(&ip) => Some(ip),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn yggdrasil_prefix_rejects_just_below_range() {
        let below: Ipv6Addr = "1ff:ffff:ffff:ffff:ffff:ffff:ffff:ffff".parse().unwrap();
        assert!(!is_yggdrasil_ip(&below));
    }

    #[test]
    fn yggdrasil_prefix_accepts_lower_bound_and_node_address() {
        let lower: Ipv6Addr = "200::".parse().unwrap();
        let node: Ipv6Addr = "200::1".parse().unwrap();
        assert!(is_yggdrasil_ip(&lower));
        assert!(is_yggdrasil_ip(&node));
    }

    #[test]
    fn yggdrasil_prefix_accepts_subnet_upper_bound() {
        let upper: Ipv6Addr = "3ff:ffff:ffff:ffff:ffff:ffff:ffff:ffff".parse().unwrap();
        assert!(is_yggdrasil_ip(&upper));
    }

    #[test]
    fn yggdrasil_prefix_rejects_just_above_range() {
        let above: Ipv6Addr = "400::".parse().unwrap();
        assert!(!is_yggdrasil_ip(&above));
    }

    #[test]
    fn yggdrasil_multiaddr_matches_only_yggdrasil_ipv6() {
        let ygg: Multiaddr = "/ip6/201:2345:6789::1/tcp/6886".parse().unwrap();
        let clear_v6: Multiaddr = "/ip6/2001:4860:4860::8888/tcp/6886".parse().unwrap();
        let clear_v4: Multiaddr = "/ip4/203.0.113.1/tcp/6886".parse().unwrap();
        assert!(is_yggdrasil_multiaddr(&ygg));
        assert!(!is_yggdrasil_multiaddr(&clear_v6));
        assert!(!is_yggdrasil_multiaddr(&clear_v4));
    }
}
