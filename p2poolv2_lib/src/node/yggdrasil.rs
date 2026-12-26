// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Peers over Yggdrasil, an encrypted mesh whose nodes reach each other at
//! IPv6 addresses, behind NAT too.
//!
//! Yggdrasil takes its addresses from `200::/7`, which the internet does not
//! route: `200::/8` for its nodes and `300::/8` for the networks behind them.
//! The operating system carries the traffic, so the node dials and listens as
//! for any IPv6 address and only has to know whether this host is on
//! Yggdrasil ([`Yggdrasil`]). An address comes from the key of its node, so
//! the first bits of the key are its network group, not an IPv6 /32.

use libp2p::Multiaddr;
use libp2p::multiaddr::Protocol;
use std::net::{IpAddr, Ipv6Addr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// An address on Yggdrasil, to ask the system which of this host's own it
/// would reach it from.
const SOME_YGGDRASIL_NODE: Ipv6Addr = Ipv6Addr::new(0x0200, 0, 0, 0, 0, 0, 0, 1);
const SOME_PORT: u16 = 6884;

/// Whether this host is on Yggdrasil now, shared by the node, its transport
/// and its Nostr look-ups. It is looked up at start; a node that listens on
/// every IPv6 address of the host hears when Yggdrasil comes up or goes down
/// later, since its listener gains or loses that address.
#[derive(Debug, Clone)]
pub(crate) struct Yggdrasil(Arc<AtomicBool>);

impl Yggdrasil {
    /// As it is on this host now.
    pub(crate) fn of_this_host() -> Self {
        Self::new(local_yggdrasil_ip().is_some())
    }

    pub(crate) fn new(is_up: bool) -> Self {
        Self(Arc::new(AtomicBool::new(is_up)))
    }

    pub(crate) fn is_up(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }

    pub(crate) fn set_up(&self, is_up: bool) {
        self.0.store(is_up, Ordering::Relaxed);
    }
}

/// Whether `ip` lies inside Yggdrasil's `200::/7` prefix (`200::/8` nodes and
/// `300::/8` subnets).
pub(crate) fn is_yggdrasil_ip(ip: &Ipv6Addr) -> bool {
    (ip.segments()[0] & 0xFE00) == 0x0200
}

/// Whether `address` begins with a Yggdrasil IPv6 address.
pub(crate) fn is_yggdrasil_multiaddr(address: &Multiaddr) -> bool {
    matches!(address.iter().next(), Some(Protocol::Ip6(ip)) if is_yggdrasil_ip(&ip))
}

/// The address this host reaches Yggdrasil from, or None when it is not on
/// it. Connecting a UDP socket only picks the route and sends nothing.
fn local_yggdrasil_ip() -> Option<Ipv6Addr> {
    let socket = UdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0)).ok()?;
    socket.connect((SOME_YGGDRASIL_NODE, SOME_PORT)).ok()?;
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
