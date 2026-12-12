// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! I2P peers through an I2P router's SAM bridge (`[network] i2p_sam`), as
//! Bitcoin Core's `-i2psam` and `-i2pacceptincoming` do (`src/i2p.cpp`).
//! Bitcoin Cash Node has no I2P; the settings and files follow Bitcoin Core.
//!
//! The node speaks SAM 3.1 (the SAM v3 spec on geti2p.net) with the router:
//!
//! 1. A session task opens one connection, sends `HELLO VERSION`, then
//!    `SESSION CREATE STYLE=STREAM` with the saved key, or `TRANSIENT` the
//!    first time. The router answers with the destination's private key;
//!    a new one is saved in `i2p_private_key` beside the store, readable by
//!    its owner only, so the I2P address stays the node's. With
//!    `ephemeral_node_key`, or when the node accepts no I2P peers, nothing is
//!    saved and the address is new on every start.
//! 2. With `listen_i2p`, a second connection asks `STREAM FORWARD ... SILENT=true`:
//!    the router hands every inbound stream to the node's listen address as
//!    a plain TCP connection from the router, as Tor forwards an onion
//!    service's. The node then advertises `/garlic32/<address>`.
//! 3. Each dial opens its own connection: `HELLO`, `NAMING LOOKUP` of the
//!    peer's `.b32.i2p` name, then `STREAM CONNECT` on the session. After
//!    `RESULT=OK` the connection carries the stream.
//!
//! The router removes the session when its connection closes. The task then
//! reports it gone and opens a new one after Bitcoin Cash Node's Tor control
//! backoff, 1 second growing 1.5 times a try, at most 10 minutes. A node
//! with no I2P router running logs each try at debug only. A dial the router
//! answers with `INVALID_ID` ends the session too, as Bitcoin Core's
//! `Session::Connect` disconnects on it: the router no longer knows it.
//!
//! A session with a saved key waits [`SAVED_KEY_WAIT`] before it is opened.
//! i2pd keeps a closed session's destination for 5 seconds; a session opened
//! with the same key within them joins that destination, which is then
//! stopped under it. The new session looks up but receives no stream. A node
//! restarted at once, or a session the router closed, would hit this.
//!
//! An I2P address is the SHA-256 of the destination, 32 bytes: its name is
//! those bytes in lowercase base32, 52 characters, then `.b32.i2p`. SAM 3.1
//! has no ports, so neither has the address: `/garlic32/<52 characters>`,
//! as Bitcoin Core uses port 0 for I2P.

use super::SwarmSend;
use super::onion::base32_lower;
use crate::config::{Config, PeerNetwork};
use base64::Engine;
use base64::alphabet::Alphabet;
use base64::engine::{GeneralPurpose, GeneralPurposeConfig};
use futures::future::{BoxFuture, Pending};
use libp2p::Multiaddr;
use libp2p::core::transport::{DialOpts, ListenerId, Transport, TransportError, TransportEvent};
use libp2p::multiaddr::Protocol;
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::hash::BuildHasher;
use std::io::{self, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, PoisonError, RwLock};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tracing::{debug, info, warn};

/// The SAM version the node speaks, as Bitcoin Core: 3.1, without ports.
const HELLO: &str = "HELLO VERSION MIN=3.1 MAX=3.1";

/// Ed25519 signatures and ECIES-X25519 lease sets with an ElGamal fallback,
/// as Bitcoin Core asks for.
const SESSION_OPTIONS: &str = "SIGNATURE_TYPE=7 i2cp.leaseSetEncType=4,0";

/// Bytes in an I2P address: the SHA-256 of the destination.
pub(crate) const ADDRESS_BYTES: usize = 32;

/// Where a destination's 2-byte certificate length sits in its binary form,
/// after 384 bytes of keys and padding and a 1-byte certificate type, as
/// Bitcoin Core reads it (`Session::MyDestination`).
const CERT_LEN_POS: usize = 385;

/// The length of a destination without its certificate.
const DEST_LEN_BASE: usize = 387;

/// The first wait before opening the session again, as Bitcoin Cash Node's
/// Tor control `RECONNECT_TIMEOUT_START`.
const RECONNECT_START: Duration = Duration::from_secs(1);

/// How much longer each wait is than the last.
const RECONNECT_GROWTH: f64 = 1.5;

/// The longest wait, so a router started after the node is found within it.
const RECONNECT_MAX: Duration = Duration::from_secs(600);

/// The longest the router may take to answer a session or forward request.
/// Building a session's first tunnels can take a while.
const SESSION_TIMEOUT: Duration = Duration::from_secs(180);

/// The wait before a session with a saved key is opened: longer than the
/// 5 seconds i2pd keeps a closed session's destination (`SAMBridge::
/// CloseSession` in i2pd 2.56.0).
pub(crate) const SAVED_KEY_WAIT: Duration = Duration::from_secs(6);

/// The longest the router may take to answer `HELLO` or a name lookup.
const REPLY_TIMEOUT: Duration = Duration::from_secs(60);

/// The longest reply line read. A private key in I2P's base64 is under 1 KB.
const MAX_LINE_BYTES: usize = 65_536;

/// I2P's base64: the standard alphabet with `-` and `~` for `+` and `/`.
fn i2p_base64() -> GeneralPurpose {
    let alphabet =
        Alphabet::new("ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-~")
            .expect("64 distinct characters");
    GeneralPurpose::new(&alphabet, GeneralPurposeConfig::new())
}

/// The SAM host name (`<52 base32 characters>.b32.i2p`) of a `/garlic32`
/// address, alone or followed by `/p2p`. None for any other address and for
/// a `/garlic32` that is not 32 bytes.
pub(crate) fn garlic32_target(address: &Multiaddr) -> Option<String> {
    let mut protocols = address.iter();
    let Some(Protocol::Garlic32(hash)) = protocols.next() else {
        return None;
    };
    if !matches!(protocols.next(), None | Some(Protocol::P2p(_))) || protocols.next().is_some() {
        return None;
    }
    (hash.len() == ADDRESS_BYTES).then(|| format!("{}.b32.i2p", base32_lower(&hash)))
}

/// The `/garlic32` address of the destination in `private_key`, a private
/// key in I2P's base64 as SAM gives it.
pub(crate) fn address_of_private_key(private_key: &str) -> Result<Multiaddr, String> {
    let binary = i2p_base64()
        .decode(private_key)
        .map_err(|error| format!("the private key is not I2P base64: {error}"))?;
    let destination = destination_of(&binary)?;
    let hash = Sha256::digest(destination);
    Ok(Multiaddr::empty().with(Protocol::Garlic32(Cow::Owned(hash.to_vec()))))
}

/// The public destination at the start of a private key's binary form: 387
/// bytes, then as many as its certificate length says.
fn destination_of(private_key: &[u8]) -> Result<&[u8], String> {
    if private_key.len() < DEST_LEN_BASE {
        return Err(format!(
            "the private key is {} bytes, shorter than a destination",
            private_key.len()
        ));
    }
    let cert_len = usize::from(u16::from_be_bytes([
        private_key[CERT_LEN_POS],
        private_key[CERT_LEN_POS + 1],
    ]));
    let length = DEST_LEN_BASE + cert_len;
    private_key.get(..length).ok_or_else(|| {
        format!(
            "the private key is {} bytes, shorter than its destination's {length}",
            private_key.len()
        )
    })
}

/// A session ID no other session on the router has: `p2pool-` and 16 hex
/// digits from the process's random hash keys.
fn new_session_id() -> String {
    let random = std::collections::hash_map::RandomState::new().hash_one(std::process::id());
    format!("p2pool-{random:016x}")
}

/// The I2P session dials go through, shared by the transport and the session
/// task: the SAM bridge, the session's ID while it is up, and a signal for
/// the task when a dial finds the router no longer knows the session. A
/// poisoned lock is recovered: a panic cannot leave an ID half written.
#[derive(Clone, Debug)]
pub(crate) struct I2pSession {
    sam: String,
    id: Arc<RwLock<Option<String>>>,
    unknown: Arc<Notify>,
}

impl I2pSession {
    pub(crate) fn new(sam: String) -> Self {
        Self {
            sam,
            id: Arc::new(RwLock::new(None)),
            unknown: Arc::new(Notify::new()),
        }
    }

    /// The session's ID, or None while it is not up.
    pub(crate) fn id(&self) -> Option<String> {
        self.id
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn set_id(&self, id: Option<String>) {
        *self.id.write().unwrap_or_else(PoisonError::into_inner) = id;
    }

    /// The router answered a dial on session `id` with `INVALID_ID`. While
    /// `id` is still the session's, dials stop and the task opens a new
    /// session; an older ID's answer changes nothing.
    fn forget(&self, id: &str) {
        let mut current = self.id.write().unwrap_or_else(PoisonError::into_inner);
        if current.as_deref() == Some(id) {
            *current = None;
            self.unknown.notify_one();
        }
    }

    /// Waits until a dial finds the router no longer knows the session.
    async fn forgotten(&self) {
        self.unknown.notified().await;
    }
}

/// Dials `/garlic32` addresses through the session's SAM bridge, and refuses
/// every other address with `MultiaddrNotSupported`, so `or_transport` hands
/// it to the transport beside it; I2P addresses too while the session is not
/// up. It listens on nothing: inbound I2P streams reach the TCP listener of
/// the node from the router (`STREAM FORWARD`).
pub(crate) struct I2pTransport {
    session: I2pSession,
}

impl I2pTransport {
    pub(crate) fn new(session: I2pSession) -> Self {
        Self { session }
    }
}

impl Transport for I2pTransport {
    type Output = libp2p::tcp::tokio::TcpStream;
    type Error = io::Error;
    type ListenerUpgrade = Pending<Result<Self::Output, Self::Error>>;
    type Dial = BoxFuture<'static, Result<Self::Output, Self::Error>>;

    fn listen_on(
        &mut self,
        _id: ListenerId,
        address: Multiaddr,
    ) -> Result<(), TransportError<Self::Error>> {
        Err(TransportError::MultiaddrNotSupported(address))
    }

    fn remove_listener(&mut self, _id: ListenerId) -> bool {
        false
    }

    fn dial(
        &mut self,
        address: Multiaddr,
        _opts: DialOpts,
    ) -> Result<Self::Dial, TransportError<Self::Error>> {
        let Some(host) = garlic32_target(&address) else {
            return Err(TransportError::MultiaddrNotSupported(address));
        };
        let Some(session_id) = self.session.id() else {
            debug!("Not dialing {host}: the I2P session is not up");
            return Err(TransportError::MultiaddrNotSupported(address));
        };
        let session = self.session.clone();
        debug!(
            "Dialing {host} through the I2P SAM bridge at {}",
            session.sam
        );
        Ok(Box::pin(async move {
            let stream = connect(&session, &session_id, &host)
                .await
                .map_err(io::Error::other)?;
            Ok(libp2p::tcp::tokio::TcpStream(stream))
        }))
    }

    fn poll(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<TransportEvent<Self::ListenerUpgrade, Self::Error>> {
        Poll::Pending
    }
}

/// Opens a stream to `host` on session `session_id`: a new connection to
/// the SAM bridge, `HELLO`, `NAMING LOOKUP`, then `STREAM CONNECT`, as
/// Bitcoin Core's `Session::Connect`. The connection then carries the stream.
/// `INVALID_ID` makes `session` forget `session_id`. No timeout of its own:
/// the swarm's connection timeout covers the dial.
async fn connect(session: &I2pSession, session_id: &str, host: &str) -> Result<TcpStream, String> {
    let mut stream = hello(&session.sam).await?;
    let lookup = request(
        &mut stream,
        &format!("NAMING LOOKUP NAME={host}"),
        "NAMING REPLY",
        REPLY_TIMEOUT,
    )
    .await?;
    let destination = lookup
        .get("VALUE")
        .filter(|value| is_base64_token(value))
        .ok_or_else(|| format!("NAMING LOOKUP of {host} gave no destination"))?
        .clone();
    send(
        &mut stream,
        &format!("STREAM CONNECT ID={session_id} DESTINATION={destination} SILENT=false"),
    )
    .await?;
    let reply = read_reply(&mut stream).await?;
    if reply.pairs.get("RESULT").map(String::as_str) == Some("INVALID_ID") {
        session.forget(session_id);
    }
    expect_ok(&reply, "STREAM STATUS", "STREAM CONNECT")?;
    Ok(stream)
}

/// What the node asks the SAM bridge for.
#[derive(Clone, Debug)]
pub(crate) struct I2pService {
    /// The SAM bridge, `host:port`.
    pub(crate) sam: String,
    /// Where inbound streams are forwarded: the node's listen address, its
    /// port set once known. None when the node accepts no I2P peers.
    pub(crate) target: Option<SocketAddr>,
    /// The file the destination's key is kept in, or None to keep none.
    pub(crate) key_file: Option<PathBuf>,
    /// The wait before a session with a saved key is opened:
    /// [`SAVED_KEY_WAIT`].
    pub(crate) saved_key_wait: Duration,
}

impl I2pService {
    /// The session `i2p_sam` asks for, forwarding to the node's listen
    /// address with `listen_i2p`, its key beside the store. None without
    /// `i2p_sam`, or when `onlynet` leaves I2P out: the node announces no
    /// address on a network it does not dial. Without `listen_i2p`, or when
    /// the node listens on no IP address, the session only dials, and its
    /// destination is a transient one that is never saved.
    pub(crate) fn from_config(config: &Config) -> Option<Self> {
        let network = &config.network;
        let sam = network.i2p_sam.clone()?;
        if !network.onlynet_allows(PeerNetwork::I2p) {
            info!("i2p_sam: onlynet leaves i2p out, so the node opens no I2P session");
            return None;
        }
        let target = if network.listen_i2p && !network.listen_address.is_empty() {
            match listen_ip(&network.listen_address) {
                Some(ip) => Some(SocketAddr::new(ip, 0)),
                None => {
                    warn!(
                        "listen_i2p: listen_address {} has no IP address for the I2P router to forward to; dialing I2P peers only",
                        network.listen_address
                    );
                    None
                }
            }
        } else {
            None
        };
        Some(Self {
            sam,
            key_file: target
                .is_some()
                .then(|| network.i2p_key_file(&config.store.path))
                .flatten(),
            target,
            saved_key_wait: SAVED_KEY_WAIT,
        })
    }
}

/// The IP of a listen address for a router or Tor to forward to: the
/// loopback address for an unspecified one.
pub(crate) fn listen_ip(listen_address: &str) -> Option<IpAddr> {
    let address = listen_address.parse::<Multiaddr>().ok()?;
    match address.iter().next()? {
        Protocol::Ip4(ip) if ip.is_unspecified() => Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
        Protocol::Ip4(ip) => Some(IpAddr::V4(ip)),
        Protocol::Ip6(ip) if ip.is_unspecified() => Some(IpAddr::V6(Ipv6Addr::LOCALHOST)),
        Protocol::Ip6(ip) => Some(IpAddr::V6(ip)),
        _ => None,
    }
}

/// The running session task. Dropping it ends the task, which closes the
/// session's connections, and the router removes the session.
pub(crate) struct I2pSessionTask(JoinHandle<()>);

impl Drop for I2pSessionTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Spawns the task that opens the I2P session and keeps it open, setting
/// the shared session ID while it is up and telling the node actor when the
/// node becomes reachable at its I2P address and when it no longer is.
pub(crate) fn spawn<C: Send + 'static>(
    service: I2pService,
    session: I2pSession,
    swarm_tx: mpsc::Sender<SwarmSend<C>>,
) -> I2pSessionTask {
    I2pSessionTask(tokio::spawn(run(service, session, swarm_tx)))
}

/// Why opening the session failed.
#[derive(Debug, PartialEq)]
enum Failure {
    /// Nothing answered at the SAM bridge: no router runs there.
    Unreachable(String),
    /// The router answered, then refused or broke off.
    Refused(String),
}

/// Opens the session, reports it, waits until the router closes one of its
/// connections, reports it gone, and starts again after the backoff. The
/// wait starts over once a session was up. A refusal is logged as a warning
/// the first time and at debug while it repeats.
async fn run<C: Send + 'static>(
    service: I2pService,
    session: I2pSession,
    swarm_tx: mpsc::Sender<SwarmSend<C>>,
) {
    let mut delay = RECONNECT_START;
    let mut last_refusal: Option<String> = None;
    loop {
        let session_id = new_session_id();
        match open(&service, &session_id).await {
            Ok(mut opened) => {
                last_refusal = None;
                session.set_id(Some(session_id));
                match &opened.address {
                    Some(address) => {
                        if swarm_tx
                            .send(SwarmSend::I2pServiceUp(address.clone()))
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                    None => info!(
                        "Dialing I2P peers through the SAM bridge at {}",
                        service.sam
                    ),
                }
                tokio::select! {
                    () = opened.wait_until_closed() => {}
                    () = session.forgotten() => info!(
                        "The I2P router at {} no longer knows the session; opening it again",
                        service.sam
                    ),
                }
                drop(opened.control);
                drop(opened.forward);
                session.set_id(None);
                match opened.address {
                    Some(address) => {
                        if swarm_tx
                            .send(SwarmSend::I2pServiceDown(address))
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                    None => info!(
                        "The I2P session at {} closed; opening it again",
                        service.sam
                    ),
                }
                delay = RECONNECT_START;
            }
            Err(Failure::Unreachable(error)) => debug!(
                "No I2P SAM bridge at {}: {error}; trying again in {:.1} s",
                service.sam,
                delay.as_secs_f64()
            ),
            Err(Failure::Refused(error)) => {
                if last_refusal.as_ref() == Some(&error) {
                    debug!(
                        "The I2P SAM bridge at {} still refuses: {error}",
                        service.sam
                    );
                } else {
                    warn!(
                        "The I2P SAM bridge at {} opened no session: {error}; trying again",
                        service.sam
                    );
                }
                last_refusal = Some(error);
            }
        }
        tokio::time::sleep(delay).await;
        delay = next_delay(delay);
    }
}

/// The wait after `delay`: [`RECONNECT_GROWTH`] times longer, at most
/// [`RECONNECT_MAX`].
fn next_delay(delay: Duration) -> Duration {
    delay.mul_f64(RECONNECT_GROWTH).min(RECONNECT_MAX)
}

/// An open session: its address when it accepts peers, and the connections
/// that keep it.
struct Opened {
    address: Option<Multiaddr>,
    control: TcpStream,
    forward: Option<TcpStream>,
}

impl Opened {
    /// Waits until the router closes the session's connection or its forward
    /// connection, either of which ends the session's use. Nothing is
    /// expected on them; whatever comes is read and dropped.
    async fn wait_until_closed(&mut self) {
        let control = wait_until_eof(&mut self.control);
        match &mut self.forward {
            Some(forward) => {
                tokio::select! {
                    () = control => {}
                    () = wait_until_eof(forward) => {}
                }
            }
            None => control.await,
        }
    }
}

/// Reads and drops whatever comes until the connection closes or fails.
async fn wait_until_eof(stream: &mut TcpStream) {
    let mut buffer = [0u8; 512];
    while matches!(stream.read(&mut buffer).await, Ok(read) if read > 0) {}
}

/// Opens session `session_id`, and with a forward target its forward
/// connection, saving a new key. A saved key waits `saved_key_wait` first.
async fn open(service: &I2pService, session_id: &str) -> Result<Opened, Failure> {
    let saved_key = match &service.key_file {
        Some(path) => read_key(path).map_err(Failure::Refused)?,
        None => None,
    };
    if saved_key.is_some() {
        tokio::time::sleep(service.saved_key_wait).await;
    }
    let mut control = hello(&service.sam).await.map_err(Failure::Unreachable)?;
    let destination = saved_key.as_deref().unwrap_or("TRANSIENT");
    let reply = request(
        &mut control,
        &format!("SESSION CREATE STYLE=STREAM ID={session_id} DESTINATION={destination} {SESSION_OPTIONS}"),
        "SESSION STATUS",
        SESSION_TIMEOUT,
    )
    .await
    .map_err(Failure::Refused)?;
    let Some(target) = service.target else {
        return Ok(Opened {
            address: None,
            control,
            forward: None,
        });
    };
    let private_key = match saved_key {
        Some(key) => key,
        None => {
            let key = reply
                .get("DESTINATION")
                .filter(|key| is_base64_token(key))
                .ok_or_else(|| Failure::Refused("SESSION CREATE gave no private key".to_string()))?
                .clone();
            if let Some(path) = &service.key_file {
                match write_key(path, &key) {
                    Ok(()) => info!("Saved this node's I2P key in {}", path.display()),
                    Err(error) => warn!("{error}; the I2P address changes on the next start"),
                }
            }
            key
        }
    };
    let address = address_of_private_key(&private_key).map_err(Failure::Refused)?;
    let mut forward = hello(&service.sam).await.map_err(Failure::Refused)?;
    request(
        &mut forward,
        &forward_command(session_id, target),
        "STREAM STATUS",
        SESSION_TIMEOUT,
    )
    .await
    .map_err(Failure::Refused)?;
    Ok(Opened {
        address: Some(address),
        control,
        forward: Some(forward),
    })
}

/// `STREAM FORWARD` of session `session_id` to `target`, silent so the node
/// gets the stream alone, without a line naming the peer's destination.
fn forward_command(session_id: &str, target: SocketAddr) -> String {
    format!(
        "STREAM FORWARD ID={session_id} PORT={} HOST={} SILENT=true",
        target.port(),
        target.ip()
    )
}

/// Connects to the SAM bridge at `sam` and says `HELLO`.
async fn hello(sam: &str) -> Result<TcpStream, String> {
    let mut stream = match timeout(REPLY_TIMEOUT, TcpStream::connect(sam)).await {
        Ok(Ok(stream)) => stream,
        Ok(Err(error)) => return Err(error.to_string()),
        Err(_) => return Err(format!("no connection in {} s", REPLY_TIMEOUT.as_secs())),
    };
    request(&mut stream, HELLO, "HELLO REPLY", REPLY_TIMEOUT).await?;
    Ok(stream)
}

/// Sends `line` and reads the reply, which must be `topic` with
/// `RESULT=OK`, within `limit`.
async fn request(
    stream: &mut TcpStream,
    line: &str,
    topic: &str,
    limit: Duration,
) -> Result<HashMap<String, String>, String> {
    let command = line
        .split_whitespace()
        .take(2)
        .collect::<Vec<_>>()
        .join(" ");
    let exchange = async {
        send(stream, line).await?;
        read_reply(stream).await
    };
    let reply = timeout(limit, exchange)
        .await
        .map_err(|_| format!("{command}: no answer in {} s", limit.as_secs()))??;
    expect_ok(&reply, topic, &command)?;
    Ok(reply.pairs)
}

async fn send(stream: &mut TcpStream, line: &str) -> Result<(), String> {
    stream
        .write_all(format!("{line}\n").as_bytes())
        .await
        .map_err(|error| format!("write: {error}"))
}

/// One SAM reply: its first two words, and its `KEY=VALUE` pairs.
#[derive(Debug, PartialEq)]
struct Reply {
    topic: String,
    pairs: HashMap<String, String>,
}

/// Whether `reply` is `topic` with `RESULT=OK`; else what the router said.
fn expect_ok(reply: &Reply, topic: &str, command: &str) -> Result<(), String> {
    if reply.topic != topic {
        return Err(format!("{command}: the router answered {}", reply.topic));
    }
    match reply.pairs.get("RESULT").map(String::as_str) {
        Some("OK") => Ok(()),
        result => {
            let mut error = format!("{command}: {}", result.unwrap_or("no RESULT"));
            if let Some(message) = reply.pairs.get("MESSAGE") {
                error.push_str(&format!(" ({message})"));
            }
            Err(error)
        }
    }
}

/// Reads one reply line, byte by byte: after `STREAM CONNECT` the stream
/// follows on the same connection, and none of it may be read here.
async fn read_reply(stream: &mut TcpStream) -> Result<Reply, String> {
    let mut line = Vec::new();
    loop {
        let byte = stream.read_u8().await.map_err(|error| {
            if error.kind() == io::ErrorKind::UnexpectedEof {
                "the router closed the connection".to_string()
            } else {
                format!("read: {error}")
            }
        })?;
        if byte == b'\n' {
            break;
        }
        if line.len() == MAX_LINE_BYTES {
            return Err(format!("a reply line longer than {MAX_LINE_BYTES} bytes"));
        }
        line.push(byte);
    }
    if line.last() == Some(&b'\r') {
        line.pop();
    }
    parse_reply(&String::from_utf8_lossy(&line))
}

/// A reply line: two words, then `KEY=VALUE` pairs, a value in double
/// quotes when it holds spaces (`MESSAGE="..."`, SAM 3.2), `\"` and `\\`
/// escaped in it. A word without `=` is a key with an empty value.
fn parse_reply(line: &str) -> Result<Reply, String> {
    let mut words = split_words(line)?.into_iter();
    let (Some(first), Some(second)) = (words.next(), words.next()) else {
        return Err(format!("not a SAM reply: {line:?}"));
    };
    let pairs = words
        .map(|word| match word.split_once('=') {
            Some((key, value)) => (key.to_string(), value.to_string()),
            None => (word, String::new()),
        })
        .collect();
    Ok(Reply {
        topic: format!("{first} {second}"),
        pairs,
    })
}

/// The words of a line, split at spaces outside double quotes, the quotes
/// removed.
fn split_words(line: &str) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quoted = false;
    let mut characters = line.chars();
    while let Some(character) = characters.next() {
        match character {
            '"' => quoted = !quoted,
            '\\' if quoted => match characters.next() {
                Some(escaped) => word.push(escaped),
                None => return Err(format!("a reply ending in a backslash: {line:?}")),
            },
            ' ' | '\t' if !quoted => {
                if !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
            }
            _ => word.push(character),
        }
    }
    if quoted {
        return Err(format!("an unclosed quote in a reply: {line:?}"));
    }
    if !word.is_empty() {
        words.push(word);
    }
    Ok(words)
}

/// Whether `token` is I2P base64 and nothing else, so it can go into a
/// command line.
fn is_base64_token(token: &str) -> bool {
    !token.is_empty()
        && token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'~' | b'='))
}

/// The I2P key saved in `path`, or None when there is none yet. A file that
/// holds no key is an error rather than replaced, since a new key is a new
/// I2P address.
fn read_key(path: &Path) -> Result<Option<String>, String> {
    match fs::read_to_string(path) {
        Ok(text) if is_base64_token(text.trim()) && address_of_private_key(text.trim()).is_ok() => {
            Ok(Some(text.trim().to_string()))
        }
        Ok(_) => Err(format!(
            "{} does not hold an I2P private key. Move it away to get a new I2P address",
            path.display()
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("Cannot read {}: {error}", path.display())),
    }
}

/// Writes `key` to a new file at `path` that only its owner can read, as the
/// node key is written (`node_key`). Refuses to overwrite a file.
fn write_key(path: &Path, key: &str) -> Result<(), String> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)
            .map_err(|error| format!("Cannot create {}: {error}", parent.display()))?;
    }
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .map_err(|error| format!("Cannot create {}: {error}", path.display()))?;
    file.write_all(key.as_bytes())
        .map_err(|error| format!("Cannot write {}: {error}", path.display()))?;
    file.sync_all()
        .map_err(|error| format!("Cannot write {}: {error}", path.display()))
}

#[cfg(test)]
mod tests;
