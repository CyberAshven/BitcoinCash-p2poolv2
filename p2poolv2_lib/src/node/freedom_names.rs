// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Freedom Names (`.fn`) DNS resolution without modifying `/etc/resolv.conf`.
//!
//! When `[network] freedom_names_dns` is configured (for example
//! `"127.0.0.1:8053"`), the node routes `.fn` lookups strictly to that
//! resolver and keeps all other hostnames on the system resolver.

use hickory_resolver::TokioResolver;
use hickory_resolver::config::{ConnectionConfig, NameServerConfig, ResolverConfig, ResolverOpts};
use hickory_resolver::net::runtime::TokioRuntimeProvider;
use libp2p::Multiaddr;
use libp2p::core::transport::{DialOpts, ListenerId, Transport, TransportError, TransportEvent};
use libp2p::multiaddr::Protocol;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::task::{Context, Poll};
use tracing::warn;

/// Parses an optional `freedom_names_dns` setting as a non-zero `SocketAddr`.
pub(crate) fn parse_dns_addr(configured: Option<&str>) -> Option<SocketAddr> {
    let raw = configured?;
    match raw.parse::<SocketAddr>() {
        Ok(addr) if addr.port() != 0 => Some(addr),
        Ok(_) => {
            warn!("Ignoring freedom_names_dns '{raw}': port must be non-zero");
            None
        }
        Err(error) => {
            warn!("Ignoring invalid freedom_names_dns '{raw}': {error}");
            None
        }
    }
}

/// Returns true when `host` is a `.fn` name with at least one non-empty label
/// before the `.fn` suffix. Accepts a single trailing dot.
pub(crate) fn is_freedom_name(host: &str) -> bool {
    let trimmed = host.strip_suffix('.').unwrap_or(host);
    let Some((prefix, suffix)) = trimmed.rsplit_once('.') else {
        return false;
    };
    suffix.eq_ignore_ascii_case("fn") && !prefix.is_empty() && !prefix.ends_with('.')
}

/// Returns true when any DNS component of `address` holds a `.fn` hostname.
pub(crate) fn has_freedom_name(address: &Multiaddr) -> bool {
    address.iter().any(|protocol| match protocol {
        Protocol::Dns(host)
        | Protocol::Dns4(host)
        | Protocol::Dns6(host)
        | Protocol::Dnsaddr(host) => is_freedom_name(host.as_ref()),
        _ => false,
    })
}

/// Builds a hickory resolver config pointing only at the Freedom Names DNS
/// server over UDP and TCP.
pub(crate) fn resolver_config(server: SocketAddr) -> (ResolverConfig, ResolverOpts) {
    let mut udp = ConnectionConfig::udp();
    udp.port = server.port();
    let mut tcp = ConnectionConfig::tcp();
    tcp.port = server.port();
    let nameserver = NameServerConfig::new(server.ip(), true, vec![udp, tcp]);
    (
        ResolverConfig::from_name_servers(vec![nameserver]),
        ResolverOpts::default(),
    )
}

/// Builds an async hickory resolver for `server`.
pub(crate) fn build_resolver(server: SocketAddr) -> io::Result<TokioResolver> {
    let (config, opts) = resolver_config(server);
    TokioResolver::builder_with_config(config, TokioRuntimeProvider::default())
        .with_options(opts)
        .build()
        .map_err(io::Error::other)
}

/// Wraps a transport so `listen_on` always returns `MultiaddrNotSupported`,
/// letting `or_transport` route listeners to the primary transport.
pub(crate) struct DialOnly<T>(T);

impl<T> DialOnly<T> {
    pub(crate) fn new(inner: T) -> Self {
        Self(inner)
    }
}

impl<T> Transport for DialOnly<T>
where
    T: Transport + Unpin,
{
    type Output = T::Output;
    type Error = T::Error;
    type ListenerUpgrade = T::ListenerUpgrade;
    type Dial = T::Dial;

    fn listen_on(
        &mut self,
        _id: ListenerId,
        address: Multiaddr,
    ) -> Result<(), TransportError<Self::Error>> {
        Err(TransportError::MultiaddrNotSupported(address))
    }

    fn remove_listener(&mut self, id: ListenerId) -> bool {
        self.0.remove_listener(id)
    }

    fn dial(
        &mut self,
        address: Multiaddr,
        opts: DialOpts,
    ) -> Result<Self::Dial, TransportError<Self::Error>> {
        self.0.dial(address, opts)
    }

    fn poll(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<TransportEvent<Self::ListenerUpgrade, Self::Error>> {
        Pin::new(&mut self.0).poll(cx)
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::net::{Ipv4Addr, SocketAddr};
    use tokio::net::UdpSocket;
    use tokio::task::JoinHandle;

    /// Starts a minimal RFC 1035 UDP DNS responder on `127.0.0.1:0` that
    /// answers A queries for `expected_name` with `answer_ip` and returns
    /// NOERROR with zero answers for AAAA queries.
    pub(crate) async fn spawn_mock_dns_server(
        expected_name: &'static str,
        answer_ip: Ipv4Addr,
    ) -> (SocketAddr, JoinHandle<()>) {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = socket.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let mut buf = [0u8; 512];
            while let Ok((len, peer)) = socket.recv_from(&mut buf).await {
                if let Some(reply) = build_dns_reply(&buf[..len], expected_name, answer_ip) {
                    let _ = socket.send_to(&reply, peer).await;
                }
            }
        });
        (addr, handle)
    }

    fn build_dns_reply(query: &[u8], expected_name: &str, answer_ip: Ipv4Addr) -> Option<Vec<u8>> {
        if query.len() < 12 {
            return None;
        }
        let mut labels = Vec::new();
        let mut pos = 12;
        while pos < query.len() {
            let len = query[pos] as usize;
            pos += 1;
            if len == 0 {
                break;
            }
            let end = pos.checked_add(len)?;
            let label = std::str::from_utf8(query.get(pos..end)?).ok()?;
            labels.push(label);
            pos = end;
        }
        let qtype_end = pos.checked_add(4)?;
        if qtype_end > query.len() {
            return None;
        }
        let qtype = u16::from_be_bytes([query[pos], query[pos + 1]]);
        let qname = labels.join(".");
        let matches = qname.eq_ignore_ascii_case(expected_name);

        let mut reply = Vec::with_capacity(qtype_end + 16);
        reply.extend_from_slice(&query[0..2]); // transaction ID
        if matches {
            reply.extend_from_slice(&[0x84, 0x00]); // QR=1, AA=1, NOERROR
        } else {
            reply.extend_from_slice(&[0x84, 0x03]); // QR=1, AA=1, NXDOMAIN
        }
        reply.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT
        let ancount = if matches && qtype == 1 { 1u16 } else { 0u16 };
        reply.extend_from_slice(&ancount.to_be_bytes()); // ANCOUNT
        reply.extend_from_slice(&0u16.to_be_bytes()); // NSCOUNT
        reply.extend_from_slice(&0u16.to_be_bytes()); // ARCOUNT
        reply.extend_from_slice(&query[12..qtype_end]);
        if matches && qtype == 1 {
            reply.extend_from_slice(&[0xC0, 0x0C]); // pointer to question name
            reply.extend_from_slice(&1u16.to_be_bytes()); // TYPE A
            reply.extend_from_slice(&1u16.to_be_bytes()); // CLASS IN
            reply.extend_from_slice(&60u32.to_be_bytes()); // TTL
            reply.extend_from_slice(&4u16.to_be_bytes()); // RDLENGTH
            reply.extend_from_slice(&answer_ip.octets());
        }
        Some(reply)
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::spawn_mock_dns_server;
    use super::*;
    use crate::node::dial_filter::DialFilter;
    use libp2p::core::Endpoint;
    use libp2p::core::transport::PortUse;
    use libp2p::dns::tokio::Transport as DnsTransport;
    use libp2p::tcp::Config as TcpConfig;
    use libp2p::tcp::tokio::Transport as TcpTransport;
    use std::net::Ipv4Addr;
    use tokio::net::TcpListener;

    #[test]
    fn freedom_name_accepts_valid_names_and_rejects_boundaries() {
        assert!(is_freedom_name("pool.fn"));
        assert!(is_freedom_name("POOL.FN"));
        assert!(is_freedom_name("pool.abc123.fn."));
        assert!(!is_freedom_name(".fn"));
        assert!(!is_freedom_name("fn"));
        assert!(!is_freedom_name("example.com"));
        assert!(!is_freedom_name("foo.fn.example.com"));
        assert!(!is_freedom_name("foo..fn"));
    }

    #[test]
    fn has_freedom_name_detects_all_dns_multiaddr_variants() {
        let dns: Multiaddr = "/dns/pool.fn/tcp/6886".parse().unwrap();
        let dns4: Multiaddr = "/dns4/pool.fn/tcp/6886".parse().unwrap();
        let dns6: Multiaddr = "/dns6/pool.fn/tcp/6886".parse().unwrap();
        let dnsaddr: Multiaddr = "/dnsaddr/pool.fn".parse().unwrap();
        let regular: Multiaddr = "/dns4/example.com/tcp/6886".parse().unwrap();
        let ip4: Multiaddr = "/ip4/1.2.3.4/tcp/6886".parse().unwrap();

        assert!(has_freedom_name(&dns));
        assert!(has_freedom_name(&dns4));
        assert!(has_freedom_name(&dns6));
        assert!(has_freedom_name(&dnsaddr));
        assert!(!has_freedom_name(&regular));
        assert!(!has_freedom_name(&ip4));
    }

    #[tokio::test]
    async fn custom_transport_dials_freedom_name_and_refuses_non_fn() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_port = listener.local_addr().unwrap().port();
        let accept = tokio::spawn(async move { listener.accept().await.unwrap() });
        let (dns_addr, dns_task) = spawn_mock_dns_server("test.fn", Ipv4Addr::LOCALHOST).await;

        let (cfg, opts) = resolver_config(dns_addr);
        let mut transport = DialFilter::new(
            DialOnly::new(DnsTransport::custom(
                TcpTransport::new(TcpConfig::default().nodelay(true)),
                cfg,
                opts,
            )),
            has_freedom_name,
        );
        let dial_opts = DialOpts {
            role: Endpoint::Dialer,
            port_use: PortUse::New,
        };

        let non_fn: Multiaddr = format!("/dns4/example.com/tcp/{target_port}")
            .parse()
            .unwrap();
        assert!(matches!(
            transport.dial(non_fn, dial_opts),
            Err(TransportError::MultiaddrNotSupported(_))
        ));

        let fn_listen: Multiaddr = "/ip4/127.0.0.1/tcp/0".parse().unwrap();
        assert!(matches!(
            transport.listen_on(ListenerId::next(), fn_listen),
            Err(TransportError::MultiaddrNotSupported(_))
        ));

        let fn_addr: Multiaddr = format!("/dns4/test.fn/tcp/{target_port}").parse().unwrap();
        let stream = transport.dial(fn_addr, dial_opts).unwrap().await.unwrap();
        drop(stream);
        let _ = accept.await.unwrap();
        dns_task.abort();
    }
}
