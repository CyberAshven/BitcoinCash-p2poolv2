// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Follows one ZeroMQ feed of a node, as `-zmqpubhashblock` and
//! `-zmqpubrawtx` open them.
//!
//! A node publishes every notification as a message of three parts: the
//! topic, the body and a counter. Hearing them takes a small part of
//! ZeroMQ's protocol, which this module speaks itself, so that the node needs
//! no C++ library for it: ZMTP 3.0 (<https://rfc.zeromq.org/spec/23/>) as a
//! SUB socket without encryption, which is all that nodes offer.
//!
//! As a ZeroMQ socket does, it keeps trying until the node is there, and
//! connects again when the connection ends. What the node publishes in
//! between is lost, so whoever follows a feed needs a second way to learn of
//! it, as the template task has with its poll.

use std::fmt;
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::str::FromStr;
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

/// How patient a follower is with its node.
#[derive(Debug, Clone, Copy)]
struct Pace {
    /// How long a node may take to accept the connection, and then for each
    /// answer until the subscription stands. After that a feed may be silent
    /// for any time.
    patience: Duration,
    /// The pause before the first new attempt. Each further one waits twice
    /// as long, up to `longest_pause`. They begin anew after an attempt that
    /// lasted for `recovered_after`.
    first_pause: Duration,
    longest_pause: Duration,
    /// An outage is over when a connection has stood this long, or when the
    /// node has sent something.
    recovered_after: Duration,
}

impl Pace {
    fn after(self, pause: Duration) -> Duration {
        (pause * 2).min(self.longest_pause)
    }
}

const PACE: Pace = Pace {
    patience: Duration::from_secs(10),
    first_pause: Duration::from_millis(100),
    longest_pause: Duration::from_secs(1),
    recovered_after: Duration::from_secs(10),
};

/// The most bytes one message may have, all parts together. The largest body
/// is a transaction: at most 1 MB on Bitcoin Cash and 4 MB on Bitcoin.
const MAX_MESSAGE_BYTES: u64 = 8 * 1024 * 1024;

/// The most parts one message may have. A node sends three.
const MAX_PARTS: usize = 8;

/// The length of the greeting with which both sides begin, and of its first
/// part, up to the version. An older ZeroMQ sends little more than that.
const GREETING_BYTES: usize = 64;
const VERSION_END: usize = 11;

/// The only mechanism without keys, padded to the greeting's 20 bytes.
const NULL_MECHANISM: &[u8; 20] = b"NULL\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0";

/// Flags of a frame. The other bits are reserved and zero.
const MORE: u8 = 1;
const LONG: u8 = 2;
const COMMAND: u8 = 4;

/// Follow `topic` at `address` on a thread of its own, and pass the body of
/// each message to `on_body` until that returns `false`.
///
/// `address` is `tcp://HOST:PORT` or, on Unix, `ipc://PATH`. An error means
/// that it is neither, or that the thread could not start; a node that is not
/// there yet is no error.
pub fn follow(
    address: &str,
    topic: &'static str,
    on_body: impl FnMut(Vec<u8>) -> bool + Send + 'static,
) -> Result<(), String> {
    let endpoint: Endpoint = address.parse()?;
    std::thread::Builder::new()
        .name(format!("zmq-{topic}"))
        .spawn(move || follow_here(&endpoint, topic, PACE, on_body))
        .map_err(|error| format!("cannot start a thread for the {topic} feed: {error}"))?;
    Ok(())
}

/// [`follow`] on the calling thread.
fn follow_here(
    endpoint: &Endpoint,
    topic: &str,
    pace: Pace,
    mut on_body: impl FnMut(Vec<u8>) -> bool,
) {
    let mut pause = pace.first_pause;
    let mut outage = false;
    loop {
        let since = Instant::now();
        let opened = Connection::open(endpoint, topic, pace.patience);
        let followed = opened.and_then(|mut connection| {
            // Whoever hangs up again and again does not end an outage.
            if outage {
                connection.prove(pace.recovered_after)?;
            }
            info!("Following the node's {topic} feed at {endpoint}");
            outage = false;
            connection.pass_on(&mut on_body)
        });
        let Err(error) = followed else {
            return;
        };
        let reason = reason(&error);
        // One warning for each outage, however long it lasts.
        if outage {
            debug!("Still no {topic} feed at {endpoint}: {reason}");
        } else {
            warn!("No {topic} feed at {endpoint} ({reason}); trying until it is there");
            outage = true;
        }
        // Only an attempt that lasted begins the pauses anew, so a node that
        // says something and hangs up is not asked any faster.
        if since.elapsed() >= pace.recovered_after {
            pause = pace.first_pause;
        }
        std::thread::sleep(pause);
        pause = pace.after(pause);
    }
}

/// Why there is no feed, for the log.
fn reason(error: &io::Error) -> String {
    match error.kind() {
        _ if ran_out_of_time(error) => "it does not answer".to_string(),
        ErrorKind::UnexpectedEof => "the connection ended".to_string(),
        _ => error.to_string(),
    }
}

/// Unix gives the first kind for it, Windows the second.
fn ran_out_of_time(error: &io::Error) -> bool {
    matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)
}

/// Where a node publishes.
#[derive(Debug)]
enum Endpoint {
    /// `HOST:PORT`. A name is looked up again for every connection.
    Tcp(String),
    /// The path of a Unix socket.
    #[cfg(unix)]
    Ipc(String),
}

impl FromStr for Endpoint {
    type Err = String;

    fn from_str(address: &str) -> Result<Self, String> {
        if let Some(host_and_port) = address.strip_prefix("tcp://") {
            let (host, port) = host_and_port.rsplit_once(':').unwrap_or_default();
            // A node listens on `tcp://*:PORT`; nobody can connect to that.
            if matches!(host, "" | "*") || !port.parse::<u16>().is_ok_and(|port| port > 0) {
                return Err(format!("{address} is not tcp://HOST:PORT"));
            }
            return Ok(Self::Tcp(host_and_port.to_string()));
        }
        #[cfg(unix)]
        if let Some(path) = address.strip_prefix("ipc://")
            // libzmq takes `@NAME` for a socket without a file.
            && !path.is_empty()
            && !path.starts_with('@')
        {
            return Ok(Self::Ipc(path.to_string()));
        }
        Err(format!(
            "{address} is neither tcp://HOST:PORT nor ipc://PATH"
        ))
    }
}

impl fmt::Display for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Tcp(host_and_port) => write!(f, "tcp://{host_and_port}"),
            #[cfg(unix)]
            Self::Ipc(path) => write!(f, "ipc://{path}"),
        }
    }
}

/// What the two kinds of connection have in common.
trait Socket: Read + Write {
    /// How long a read may wait. For a write the limit always stands: we say
    /// little, and a publisher that does not take it is left.
    fn set_patience(&self, patience: Option<Duration>) -> io::Result<()>;
}

impl Socket for TcpStream {
    fn set_patience(&self, patience: Option<Duration>) -> io::Result<()> {
        self.set_read_timeout(patience)
    }
}

#[cfg(unix)]
impl Socket for UnixStream {
    fn set_patience(&self, patience: Option<Duration>) -> io::Result<()> {
        self.set_read_timeout(patience)
    }
}

/// One frame: part of a message, or a command.
struct Frame {
    flags: u8,
    body: Vec<u8>,
}

/// A connection whose subscription stands.
struct Connection<'a> {
    socket: BufReader<Box<dyn Socket>>,
    topic: &'a str,
}

impl<'a> Connection<'a> {
    fn open(endpoint: &Endpoint, topic: &'a str, patience: Duration) -> io::Result<Self> {
        match endpoint {
            Endpoint::Tcp(host_and_port) => Self::over_tcp(host_and_port, topic, patience),
            #[cfg(unix)]
            Endpoint::Ipc(path) => {
                let stream = UnixStream::connect(path)?;
                stream.set_write_timeout(Some(patience))?;
                Self::over(stream, topic, patience)
            }
        }
    }

    /// The first of `addresses` with a publisher. A name can lead to several,
    /// and what answers at one of them need not be the node.
    fn over_tcp(
        addresses: impl ToSocketAddrs,
        topic: &'a str,
        patience: Duration,
    ) -> io::Result<Self> {
        let mut failure = io::Error::new(ErrorKind::NotFound, "the name has no address");
        for address in addresses.to_socket_addrs()? {
            let opened = TcpStream::connect_timeout(&address, patience).and_then(|stream| {
                // As libzmq does: the subscription goes out at once.
                stream.set_nodelay(true)?;
                stream.set_write_timeout(Some(patience))?;
                Self::over(stream, topic, patience)
            });
            match opened {
                Ok(connection) => return Ok(connection),
                Err(error) => failure = error,
            }
        }
        Err(failure)
    }

    /// Greet the node and subscribe to `topic`.
    fn over(socket: impl Socket + 'static, topic: &'a str, patience: Duration) -> io::Result<Self> {
        socket.set_patience(Some(patience))?;
        let mut socket = BufReader::new(Box::new(socket) as Box<dyn Socket>);
        subscribe(&mut socket, topic)?;
        socket.get_ref().set_patience(None)?;
        Ok(Self { socket, topic })
    }

    /// Wait until the connection has stood for `time`, or the node has sent
    /// something. An error means that it ended before.
    ///
    /// Windows can lose what arrives in the very moment the time runs out.
    /// That is as if the outage had lasted longer.
    fn prove(&mut self, time: Duration) -> io::Result<()> {
        self.socket.get_ref().set_patience(Some(time))?;
        loop {
            match self.socket.fill_buf() {
                Ok([]) => return Err(ErrorKind::UnexpectedEof.into()),
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) if !ran_out_of_time(&error) => return Err(error),
                _ => return self.socket.get_ref().set_patience(None),
            }
        }
    }

    /// Pass each body to `on_body` until that returns `false`.
    fn pass_on(&mut self, on_body: &mut impl FnMut(Vec<u8>) -> bool) -> io::Result<()> {
        while on_body(self.next_body()?) {}
        Ok(())
    }

    /// The body of the next message of the topic.
    fn next_body(&mut self) -> io::Result<Vec<u8>> {
        loop {
            // A subscription names how a topic begins, so another topic that
            // begins the same way comes too.
            if let Ok([topic, body, _counter]) = <[_; 3]>::try_from(self.next_message()?)
                && topic == self.topic.as_bytes()
            {
                return Ok(body);
            }
        }
    }

    /// The parts of the next message.
    fn next_message(&mut self) -> io::Result<Vec<Vec<u8>>> {
        let mut parts = Vec::with_capacity(3);
        let mut bytes = 0;
        loop {
            let Frame { flags, body } = read_frame(&mut self.socket)?;
            if flags & COMMAND != 0 {
                self.answer(&body)?;
                continue;
            }
            bytes += body.len() as u64;
            parts.push(body);
            if bytes > MAX_MESSAGE_BYTES || parts.len() > MAX_PARTS {
                return Err(not_a_feed("its message is too large"));
            }
            if flags & MORE == 0 {
                return Ok(parts);
            }
        }
    }

    /// Answer a PING. No node sends one today, but a publisher that does hangs
    /// up when nobody answers.
    fn answer(&mut self, command: &[u8]) -> io::Result<()> {
        // Two bytes say how long it waits. The rest it wants to hear again,
        // of which the protocol allows 16 bytes.
        let Some([_, _, context @ ..]) = command.strip_prefix(b"\x04PING") else {
            return Ok(());
        };
        let context = &context[..context.len().min(16)];
        let pong = frame(COMMAND, &[&b"\x04PONG"[..], context].concat());
        // The socket takes less than all only when its time has run out.
        // `write_all` would wait that long again for the rest.
        if self.socket.get_mut().write(&pong)? < pong.len() {
            return Err(ErrorKind::TimedOut.into());
        }
        Ok(())
    }
}

/// Greet the node and subscribe to `topic`.
fn subscribe(socket: &mut BufReader<Box<dyn Socket>>, topic: &str) -> io::Result<()> {
    socket.get_mut().write_all(&greeting())?;
    let mut theirs = [0; GREETING_BYTES];
    socket.read_exact(&mut theirs[..VERSION_END])?;
    check_version(&theirs)?;
    socket.read_exact(&mut theirs[VERSION_END..])?;
    if theirs[12..32] != NULL_MECHANISM[..] {
        return Err(not_a_feed("it asks for a key"));
    }

    let ready = b"\x05READY\x0bSocket-Type\x00\x00\x00\x03SUB";
    socket.get_mut().write_all(&frame(COMMAND, ready))?;
    check_ready(&read_frame(socket)?)?;

    let subscription = [b"\x01", topic.as_bytes()].concat();
    socket.get_mut().write_all(&frame(0, &subscription))
}

/// Our greeting: version 3.0, no encryption, and we are not the server.
fn greeting() -> [u8; GREETING_BYTES] {
    let mut greeting = [0; GREETING_BYTES];
    greeting[0] = 0xff;
    greeting[9] = 0x7f;
    greeting[10] = 3;
    greeting[12..32].copy_from_slice(NULL_MECHANISM);
    greeting
}

fn check_version(greeting: &[u8]) -> io::Result<()> {
    if greeting[0] != 0xff || greeting[9] & 1 != 1 {
        return Err(not_a_feed("it does not greet as ZeroMQ does"));
    }
    if greeting[10] < 3 {
        return Err(not_a_feed("its ZeroMQ is older than version 4"));
    }
    Ok(())
}

/// The node's answer to our READY is its own, as a publisher, or an ERROR.
///
/// A socket can also end up connected to itself, when nobody listens on a
/// port that the system hands out for outgoing connections as well. It would
/// never hear anything and keep the node from opening the port, so whoever
/// is no publisher is left at once.
fn check_ready(answer: &Frame) -> io::Result<()> {
    if answer.flags & COMMAND == 0 || !answer.body.starts_with(b"\x05READY") {
        return Err(not_a_feed("it refuses the subscription"));
    }
    // The name of a property counts in any case.
    let is = |socket_type: &[u8]| {
        let mut properties = answer.body.windows(socket_type.len());
        properties.any(|property| property.eq_ignore_ascii_case(socket_type))
    };
    // A proxy in front of a node is of the second type.
    if is(b"\x0bSocket-Type\x00\x00\x00\x03PUB") || is(b"\x0bSocket-Type\x00\x00\x00\x04XPUB") {
        return Ok(());
    }
    Err(not_a_feed("it does not publish"))
}

/// The bytes of a frame: its size takes one byte, or eight from 256 on.
fn frame(flags: u8, body: &[u8]) -> Vec<u8> {
    match u8::try_from(body.len()) {
        Ok(size) => [&[flags, size], body].concat(),
        Err(_) => {
            let size = (body.len() as u64).to_be_bytes();
            [&[flags | LONG], &size[..], body].concat()
        }
    }
}

fn read_frame(from: &mut impl Read) -> io::Result<Frame> {
    let mut flags = [0];
    from.read_exact(&mut flags)?;
    let [flags] = flags;
    if flags & !(MORE | LONG | COMMAND) != 0 {
        return Err(not_a_feed("it sends a frame of an unknown kind"));
    }
    let size = if flags & LONG != 0 {
        let mut size = [0; 8];
        from.read_exact(&mut size)?;
        u64::from_be_bytes(size)
    } else {
        let mut size = [0];
        from.read_exact(&mut size)?;
        u64::from(size[0])
    };
    if size > MAX_MESSAGE_BYTES {
        return Err(not_a_feed("its message is too large"));
    }
    // Takes memory for what arrives, not for what the size announces.
    let mut body = Vec::new();
    from.take(size).read_to_end(&mut body)?;
    if (body.len() as u64) < size {
        return Err(ErrorKind::UnexpectedEof.into());
    }
    Ok(Frame { flags, body })
}

fn not_a_feed(reason: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, reason)
}

#[cfg(test)]
pub(crate) mod test_node;
#[cfg(test)]
mod tests;
