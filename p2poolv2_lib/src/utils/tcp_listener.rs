// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::{
    future::poll_fn,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    task::Poll,
    time::Duration,
};
#[cfg(all(any(test, feature = "test-utils"), target_os = "linux"))]
use std::{net, os::fd::AsFd};
#[cfg(all(any(test, feature = "test-utils"), target_os = "linux"))]
use tokio::net::TcpSocket;
use tokio::net::{TcpListener, TcpStream, lookup_host};
use tokio::time::{Instant, sleep, sleep_until, timeout};
use tracing::{info, warn};

/// How long [`TcpListenerSet::accept`] waits after a failed accept before it
/// tries again. A process with no file descriptor left fails every accept at
/// once while the connection stays in the backlog, so a server that only logs
/// the error would otherwise repeat it as fast as the processor allows.
pub const ACCEPT_ERROR_DELAY: Duration = Duration::from_millis(100);

/// How long a server waits for a port that is taken although nobody listens
/// there. Any outgoing connection of the computer can hold a port of the range
/// from which the system gives them out, and the API (46884) and the Electrum
/// server (50001) have their default ports in it. Linux keeps the port for
/// another 60 seconds when that connection ends, and for up to 5 more because
/// its timers go off in steps of that size (64 measured).
const TAKEN_PORT_WAIT: Duration = Duration::from_secs(70);

/// The pause between two attempts to bind such a port.
const TAKEN_PORT_RETRY_DELAY: Duration = Duration::from_secs(1);

/// How long an address may take to say whether somebody listens there.
/// Windows needs two seconds to refuse a connection.
const LISTENER_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// TCP listeners bound to every available address resolved from one
/// hostname, all on one shared port.
#[derive(Debug)]
pub struct TcpListenerSet {
    listeners: Vec<TcpListener>,
    port: u16,
    next_listener: usize,
    /// When the pause after a failed accept ends.
    retry_at: Option<Instant>,
}

impl TcpListenerSet {
    /// Resolve `hostname` and bind every available address on one shared port.
    pub async fn bind(hostname: &str, port: u16, server_name: &str) -> Result<Self, io::Error> {
        let (listeners, port) = bind_tcp_listeners(hostname, port, server_name).await?;
        Ok(Self {
            listeners,
            port,
            next_listener: 0,
            retry_at: None,
        })
    }

    /// Return the port shared by every bound listener.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Return the address of the first bound listener.
    pub fn first_local_addr(&self) -> io::Result<SocketAddr> {
        self.listeners[0].local_addr()
    }

    /// Return the address of every bound listener.
    pub fn local_addrs(&self) -> io::Result<Vec<SocketAddr>> {
        self.listeners.iter().map(TcpListener::local_addr).collect()
    }

    /// Accept a connection from any bound address.
    ///
    /// Polling starts after the listener that returned last, whether with a
    /// connection or an error, so a busy or failing address cannot starve
    /// the others.
    ///
    /// An error is returned at once, and the next call then waits until
    /// [`ACCEPT_ERROR_DELAY`] has passed since. A call dropped while it waits,
    /// as in a `select!`, leaves the end of that pause where it was.
    pub async fn accept(&mut self) -> io::Result<(TcpStream, SocketAddr)> {
        if let Some(retry_at) = self.retry_at {
            sleep_until(retry_at).await;
            self.retry_at = None;
        }
        let accepted = poll_fn(|context| {
            let listener_count = self.listeners.len();
            for offset in 0..listener_count {
                let listener_index = (self.next_listener + offset) % listener_count;
                if let Poll::Ready(connection) = self.listeners[listener_index].poll_accept(context)
                {
                    self.next_listener = (listener_index + 1) % listener_count;
                    return Poll::Ready(connection);
                }
            }
            Poll::Pending
        })
        .await;
        if accepted.is_err() {
            self.retry_at = Some(Instant::now() + ACCEPT_ERROR_DELAY);
        }
        accepted
    }
}

/// Resolve `hostname` and bind every resolved address on one shared port.
///
/// See `resolve_addresses` and `bind_addresses` for how duplicates,
/// port 0 and addresses that fail to bind are handled.
pub async fn bind_tcp_listeners(
    hostname: &str,
    port: u16,
    server_name: &str,
) -> Result<(Vec<TcpListener>, u16), io::Error> {
    let addresses = resolve_addresses(hostname, port, server_name).await?;
    bind_addresses(&addresses, server_name).await
}

/// Resolve the configured hostname and port to the socket addresses to
/// bind, in resolver order with duplicates removed.
///
/// Resolvers can return the same address more than once (for example
/// when /etc/hosts lists localhost on two lines); binding it twice
/// would log a spurious bind failure. A lookup failure is returned with
/// the server name, hostname and port added, so the operator can tell
/// which configured hostname failed to resolve.
async fn resolve_addresses(
    hostname: &str,
    port: u16,
    server_name: &str,
) -> Result<Vec<SocketAddr>, io::Error> {
    let resolved = lookup_host((hostname, port)).await.map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("{server_name} could not resolve {hostname}:{port}: {error}"),
        )
    })?;
    let mut addresses = Vec::with_capacity(resolved.size_hint().0);
    for address in resolved {
        if !addresses.contains(&address) {
            addresses.push(address);
        }
    }
    Ok(addresses)
}

/// Bind a listener on each address and return the listeners with their
/// shared port. Log lines and errors name the server as `server_name`.
///
/// When the requested port is 0 (used by tests), the port the OS picks
/// for the first successful bind is reused for the remaining addresses,
/// so all listeners share one port. A port that an outgoing connection holds
/// is waited for, see `bind_when_free`. An address that fails to bind is
/// logged as a warning and skipped. If no address binds, returns the last
/// bind error with context added, or `AddrNotAvailable` when there are no
/// addresses.
///
/// Serving on a subset of the resolved addresses is intended policy,
/// matching Bitcoin Core's RPC server: startup succeeds as long as at
/// least one address binds, and each failed address is reported in the
/// log.
async fn bind_addresses(
    addresses: &[SocketAddr],
    server_name: &str,
) -> Result<(Vec<TcpListener>, u16), io::Error> {
    let mut listeners = Vec::with_capacity(addresses.len());
    let mut bound_port = addresses.first().map_or(0, SocketAddr::port);
    let mut last_error = None;
    let deadline = Instant::now() + TAKEN_PORT_WAIT;
    for address in addresses {
        let mut address = *address;
        address.set_port(bound_port);
        match bind_when_free(address, server_name, deadline).await {
            Ok(listener) => {
                let local_address = listener.local_addr()?;
                info!("{server_name} listening on {local_address}");
                bound_port = local_address.port();
                listeners.push(listener);
            }
            Err(error) => {
                warn!("{server_name} could not bind {address}: {error}");
                last_error = Some(error);
            }
        }
    }
    if listeners.is_empty() {
        let error = last_error.unwrap_or_else(|| {
            io::Error::new(io::ErrorKind::AddrNotAvailable, "no addresses to bind")
        });
        return Err(io::Error::new(
            error.kind(),
            format!("{server_name} could not bind any address: {error}"),
        ));
    }
    Ok((listeners, bound_port))
}

/// Bind a listener on `address`, and until `deadline` try again as long as its
/// port is taken although nobody listens there. When somebody does, the port
/// stays taken, so that error is returned at once.
async fn bind_when_free(
    address: SocketAddr,
    server_name: &str,
    deadline: Instant,
) -> io::Result<TcpListener> {
    let mut is_waiting = false;
    loop {
        match TcpListener::bind(address).await {
            Err(error) if error.kind() == io::ErrorKind::AddrInUse && Instant::now() < deadline => {
                if !is_waiting {
                    if somebody_listens(address).await {
                        return Err(error);
                    }
                    warn!(
                        "{server_name}: {address} is in use, but no server answers there. An \
                         outgoing connection, or a server on another address, probably has this \
                         port. Trying again for up to {} seconds",
                        TAKEN_PORT_WAIT.as_secs()
                    );
                    is_waiting = true;
                }
                sleep(TAKEN_PORT_RETRY_DELAY).await;
            }
            result => return result,
        }
    }
}

/// Whether a server takes connections on `address`. No answer in time counts
/// as one. The unspecified address stands for every address of the computer,
/// but only loopback is asked for it, and for that of IPv6 the loopback of
/// IPv4 too, because such a listener serves both. A server on one other
/// address is not found, and is waited for like a connection.
async fn somebody_listens(address: SocketAddr) -> bool {
    let port = address.port();
    let asked = match address.ip() {
        IpAddr::V4(Ipv4Addr::UNSPECIFIED) => vec![SocketAddr::from((Ipv4Addr::LOCALHOST, port))],
        IpAddr::V6(Ipv6Addr::UNSPECIFIED) => vec![
            SocketAddr::from((Ipv6Addr::LOCALHOST, port)),
            SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
        ],
        _ => vec![address],
    };
    for address in asked {
        let answer = timeout(LISTENER_PROBE_TIMEOUT, TcpStream::connect(address)).await;
        if !matches!(answer, Ok(Err(_))) {
            return true;
        }
    }
    false
}

#[cfg(all(any(test, feature = "test-utils"), target_os = "linux"))]
impl TcpListenerSet {
    /// A set whose every accept fails at once, as on a process with no file
    /// descriptor left: its one socket is bound but does not listen.
    pub fn refusing_accepts() -> Self {
        let socket = TcpSocket::new_v4().unwrap();
        socket.bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let descriptor = socket.as_fd().try_clone_to_owned().unwrap();
        let listener = TcpListener::from_std(net::TcpListener::from(descriptor)).unwrap();
        Self {
            port: listener.local_addr().unwrap().port(),
            listeners: vec![listener],
            next_listener: 0,
            retry_at: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    #[tokio::test]
    async fn test_bind_tcp_listeners_accepts_ipv6_literal() {
        let (listeners, port) = bind_tcp_listeners("::1", 0, "Test server").await.unwrap();

        assert_ne!(port, 0);
        assert_eq!(listeners.len(), 1);
        assert_eq!(
            listeners[0].local_addr().unwrap().ip(),
            IpAddr::V6(Ipv6Addr::LOCALHOST)
        );
    }

    #[tokio::test]
    #[cfg_attr(target_os = "macos", ignore)] // macOS doesn't support two localhost addresses
    async fn test_bind_addresses_shares_ephemeral_port_across_addresses() {
        let addresses = [
            SocketAddr::from(([127, 0, 0, 1], 0)),
            SocketAddr::from(([127, 0, 0, 2], 0)),
        ];

        let (listeners, port) = bind_addresses(&addresses, "Test server").await.unwrap();

        //* Both addresses bound, and the second reused the port the OS picked for the first.
        assert_ne!(port, 0);
        assert_eq!(listeners.len(), 2);
        assert_eq!(
            listeners[0].local_addr().unwrap(),
            SocketAddr::from(([127, 0, 0, 1], port))
        );
        assert_eq!(
            listeners[1].local_addr().unwrap(),
            SocketAddr::from(([127, 0, 0, 2], port))
        );
    }

    #[tokio::test]
    async fn test_bind_addresses_skips_address_that_fails_to_bind() {
        //* 192.0.2.1 is TEST-NET-1, never assigned to a local interface.
        let addresses = [
            SocketAddr::from(([192, 0, 2, 1], 0)),
            SocketAddr::from(([127, 0, 0, 1], 0)),
        ];

        let (listeners, port) = bind_addresses(&addresses, "Test server").await.unwrap();

        assert_eq!(listeners.len(), 1);
        assert_eq!(
            listeners[0].local_addr().unwrap(),
            SocketAddr::from(([127, 0, 0, 1], port))
        );
    }

    #[tokio::test]
    async fn test_bind_addresses_fails_when_no_address_binds() {
        let addresses = [SocketAddr::from(([192, 0, 2, 1], 0))];

        let error = bind_addresses(&addresses, "Test server").await.unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::AddrNotAvailable);
        assert!(
            error
                .to_string()
                .starts_with("Test server could not bind any address")
        );
    }

    /// An outgoing connection from a port of its own on 127.0.0.1: that
    /// address, this end of the connection and the other one.
    async fn outgoing_connection() -> (SocketAddr, TcpStream, TcpStream) {
        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let outgoing = socket.connect(server.local_addr().unwrap()).await.unwrap();
        let (accepted, address) = server.accept().await.unwrap();
        (address, outgoing, accepted)
    }

    #[tokio::test]
    async fn test_bind_addresses_waits_for_the_port_of_an_outgoing_connection() {
        let (address, mut outgoing, accepted) = outgoing_connection().await;
        let addresses = [address];

        let (bound, ()) = tokio::join!(bind_addresses(&addresses, "Test server"), async {
            sleep(Duration::from_millis(100)).await;
            //* The end that closes first keeps its port for a minute, so that is the other one.
            drop(accepted);
            assert_eq!(outgoing.read(&mut [0]).await.unwrap(), 0);
            drop(outgoing);
        });

        let (listeners, port) = bound.unwrap();
        assert_eq!(port, address.port());
        assert_eq!(listeners[0].local_addr().unwrap(), address);
    }

    #[tokio::test(start_paused = true)]
    #[cfg(target_os = "linux")]
    async fn test_bind_addresses_gives_up_on_a_port_that_stays_taken() {
        let (address, _outgoing, _accepted) = outgoing_connection().await;
        let started = Instant::now();

        let error = bind_addresses(&[address], "Test server").await.unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::AddrInUse);
        let waited = started.elapsed();
        assert!(waited >= TAKEN_PORT_WAIT, "{waited:?}");
        assert!(
            waited <= TAKEN_PORT_WAIT + TAKEN_PORT_RETRY_DELAY,
            "{waited:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    #[cfg(target_os = "linux")]
    async fn test_bind_addresses_does_not_wait_when_somebody_listens() {
        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = server.local_addr().unwrap().port();
        let hosts: [IpAddr; 3] = [
            Ipv4Addr::LOCALHOST.into(),
            Ipv4Addr::UNSPECIFIED.into(),
            Ipv6Addr::UNSPECIFIED.into(),
        ];
        for host in hosts {
            let started = Instant::now();

            let error = bind_addresses(&[SocketAddr::new(host, port)], "Test server")
                .await
                .unwrap_err();

            assert_eq!(error.kind(), io::ErrorKind::AddrInUse, "{host}");
            let waited = started.elapsed();
            assert!(waited < TAKEN_PORT_WAIT, "{host}: {waited:?}");
        }
    }

    #[tokio::test]
    async fn test_bind_addresses_fails_with_no_addresses() {
        let error = bind_addresses(&[], "Test server").await.unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::AddrNotAvailable);
        assert!(error.to_string().contains("no addresses to bind"));
    }

    #[tokio::test]
    async fn test_resolve_addresses_adds_context_to_lookup_errors() {
        let error = resolve_addresses("invalid\0hostname", 0, "Test server")
            .await
            .unwrap_err();

        assert!(
            error
                .to_string()
                .starts_with("Test server could not resolve invalid\0hostname:0")
        );
    }

    #[tokio::test]
    async fn test_listener_set_binds_ipv6_literal() {
        let listeners = TcpListenerSet::bind("::1", 0, "Test server").await.unwrap();

        assert_ne!(listeners.port(), 0);
        assert_eq!(
            listeners.first_local_addr().unwrap(),
            SocketAddr::from((Ipv6Addr::LOCALHOST, listeners.port()))
        );
    }

    #[tokio::test]
    #[cfg_attr(target_os = "macos", ignore)]
    async fn test_listener_set_accepts_from_each_address() {
        let addresses = [
            SocketAddr::from(([127, 0, 0, 1], 0)),
            SocketAddr::from(([127, 0, 0, 2], 0)),
        ];
        let (listeners, port) = bind_addresses(&addresses, "Test server").await.unwrap();
        let mut listeners = TcpListenerSet {
            listeners,
            port,
            next_listener: 0,
            retry_at: None,
        };

        assert_eq!(listeners.port(), port);
        assert!(
            timeout(Duration::from_millis(10), listeners.accept())
                .await
                .is_err()
        );

        let first_client = TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], port)))
            .await
            .unwrap();
        let (first_server, first_client_address) = listeners.accept().await.unwrap();
        assert_eq!(first_server.local_addr().unwrap().ip(), addresses[0].ip());
        assert_eq!(
            first_client.peer_addr().unwrap(),
            first_server.local_addr().unwrap()
        );
        assert_eq!(first_client_address, first_client.local_addr().unwrap());

        let second_client = TcpStream::connect(SocketAddr::from(([127, 0, 0, 2], port)))
            .await
            .unwrap();
        let (second_server, second_client_address) = listeners.accept().await.unwrap();
        assert_eq!(second_server.local_addr().unwrap().ip(), addresses[1].ip());
        assert_eq!(
            second_client.peer_addr().unwrap(),
            second_server.local_addr().unwrap()
        );
        assert_eq!(second_client_address, second_client.local_addr().unwrap());
    }

    #[tokio::test]
    #[cfg_attr(target_os = "macos", ignore)]
    async fn test_listener_set_rotates_between_ready_addresses() {
        let addresses = [
            SocketAddr::from(([127, 0, 0, 1], 0)),
            SocketAddr::from(([127, 0, 0, 2], 0)),
        ];
        let (listeners, port) = bind_addresses(&addresses, "Test server").await.unwrap();
        let mut listeners = TcpListenerSet {
            listeners,
            port,
            next_listener: 0,
            retry_at: None,
        };

        //* Queue two clients on the first address and one on the second before accepting.
        let _first_client = TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], port)))
            .await
            .unwrap();
        let _second_client = TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], port)))
            .await
            .unwrap();
        let _third_client = TcpStream::connect(SocketAddr::from(([127, 0, 0, 2], port)))
            .await
            .unwrap();
        sleep(Duration::from_millis(50)).await;

        //* A scan that always starts at the first listener would return 1, 1, 2.
        let (first_server, _) = listeners.accept().await.unwrap();
        let (second_server, _) = listeners.accept().await.unwrap();
        let (third_server, _) = listeners.accept().await.unwrap();
        assert_eq!(first_server.local_addr().unwrap().ip(), addresses[0].ip());
        assert_eq!(second_server.local_addr().unwrap().ip(), addresses[1].ip());
        assert_eq!(third_server.local_addr().unwrap().ip(), addresses[0].ip());
    }

    #[tokio::test]
    async fn test_listener_set_binds_and_accepts_ipv6_literal() {
        let mut listeners = TcpListenerSet::bind("::1", 0, "Test server").await.unwrap();
        let server_address = SocketAddr::from((Ipv6Addr::LOCALHOST, listeners.port()));

        let client = TcpStream::connect(server_address).await.unwrap();
        let (server, client_address) = listeners.accept().await.unwrap();

        assert_eq!(server.local_addr().unwrap(), server_address);
        assert_eq!(client.peer_addr().unwrap(), server_address);
        assert_eq!(client_address, client.local_addr().unwrap());
    }

    #[tokio::test(start_paused = true)]
    #[cfg(target_os = "linux")]
    async fn test_listener_set_waits_after_a_failed_accept() {
        let mut listeners = TcpListenerSet::refusing_accepts();
        let started = Instant::now();

        //* The failure itself is reported without delay.
        listeners.accept().await.unwrap_err();
        assert_eq!(started.elapsed(), Duration::ZERO);

        //* A waiting accept that a `select!` drops neither ends the pause nor starts it again.
        let almost = ACCEPT_ERROR_DELAY - Duration::from_millis(1);
        timeout(almost, listeners.accept()).await.unwrap_err();
        assert_eq!(started.elapsed(), almost);
        listeners.accept().await.unwrap_err();
        assert_eq!(started.elapsed(), ACCEPT_ERROR_DELAY);
    }
}
