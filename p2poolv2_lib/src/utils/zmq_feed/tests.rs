// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::test_node::{
    COINBASE, GREETING, READY, SUBSCRIBER, TWO_BLOCKS, TestNode, bytes, message, welcome,
};
use super::*;
use crate::test_utils::TestLog;
use std::net::{Shutdown, SocketAddr};
use std::sync::mpsc::{Receiver, channel};

const SOON: Duration = Duration::from_secs(10);

/// What a web server says to a ZeroMQ greeting.
const WEB_SERVER: &[u8] =
    b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

/// Short pauses, to see many attempts in one test.
const QUICK: Pace = Pace {
    patience: SOON,
    first_pause: Duration::from_millis(1),
    longest_pause: Duration::from_millis(4),
    recovered_after: Duration::from_millis(20),
};

/// The bodies that a follower of `topic` at `address` passes on.
fn bodies(address: &str, topic: &'static str) -> Receiver<Vec<u8>> {
    let (tx, rx) = channel();
    follow(address, topic, move |body| tx.send(body).is_ok()).unwrap();
    rx
}

/// Send the end, and wait until the subscriber is gone. To close the stream
/// before that could cut off what it has not read yet.
fn end(mut stream: TcpStream) {
    let _ = stream.shutdown(Shutdown::Write);
    let _ = stream.read_to_end(&mut Vec::new());
}

/// A subscription to `hashblock` that hears `sent`, and then the end.
fn hearing(sent: &[u8]) -> Connection<'static> {
    let node = TestNode::start();
    let sent = sent.to_vec();
    let endpoint: Endpoint = node.address().parse().unwrap();
    std::thread::spawn(move || {
        let mut stream = node.subscriber("hashblock");
        // Fails when the subscriber hangs up at a frame it refuses.
        let _ = stream.write_all(&sent);
        end(stream);
    });
    Connection::open(&endpoint, "hashblock", SOON).unwrap()
}

/// What a connection says when the node answers with `answer` and ends.
fn refusal(answer: &[u8]) -> String {
    let node = TestNode::start();
    let endpoint: Endpoint = node.address().parse().unwrap();
    let answer = answer.to_vec();
    let node = std::thread::spawn(move || {
        let mut stream = node.connection();
        stream.write_all(&answer).unwrap();
        end(stream);
    });
    let error = Connection::open(&endpoint, "hashblock", SOON)
        .err()
        .expect("the connection must be refused");
    node.join().unwrap();
    error.to_string()
}

#[test]
fn the_blocks_of_a_real_node_are_heard() {
    let node = TestNode::start();
    let heard = bodies(&node.address(), "hashblock");
    let mut subscriber = node.subscriber("hashblock");
    subscriber.write_all(&bytes(TWO_BLOCKS)).unwrap();
    for hash in [
        "2eca91f380da4252c6b59051db3a7a308308a8d82ffa9b6e2a7e658fe1990284",
        "7aca353a5b71c546a011f1b6dde08daba0ed7dbe3fde4a23e6249e38bd8167d9",
    ] {
        assert_eq!(hex::encode(heard.recv_timeout(SOON).unwrap()), hash);
    }
}

#[test]
fn a_transaction_of_a_real_node_is_heard() {
    let node = TestNode::start();
    let heard = bodies(&node.address(), "rawtx");
    let mut subscriber = node.subscriber("rawtx");
    subscriber.write_all(&bytes(COINBASE)).unwrap();
    let transaction: bitcoin::Transaction =
        bitcoin::consensus::deserialize(&heard.recv_timeout(SOON).unwrap()).unwrap();
    assert!(transaction.is_coinbase());
}

#[test]
fn a_message_in_pieces_is_heard_whole() {
    let node = TestNode::start();
    let heard = bodies(&node.address(), "hashblock");
    let mut subscriber = node.subscriber("hashblock");
    subscriber.set_nodelay(true).unwrap();
    for byte in bytes(TWO_BLOCKS) {
        subscriber.write_all(&[byte]).unwrap();
    }
    for _ in 0..2 {
        assert_eq!(heard.recv_timeout(SOON).unwrap().len(), 32);
    }
}

#[test]
fn a_node_that_restarts_is_heard_again() {
    let node = TestNode::start();
    let heard = bodies(&node.address(), "hashblock");
    for restart in 0..3u8 {
        let mut subscriber = node.subscriber("hashblock");
        let block = [restart; 32];
        subscriber.write_all(&message("hashblock", &block)).unwrap();
        assert_eq!(heard.recv_timeout(SOON).unwrap(), block);
    }
}

#[cfg(unix)]
#[test]
fn a_node_on_a_unix_socket_is_heard_when_it_starts_later() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("node");
    let heard = bodies(&format!("ipc://{}", path.display()), "hashblock");
    // The first attempts find nobody.
    std::thread::sleep(PACE.first_pause * 2);
    let node = std::os::unix::net::UnixListener::bind(&path).unwrap();
    let mut subscriber = node.accept().unwrap().0;
    welcome(&mut subscriber, "hashblock");
    subscriber
        .write_all(&message("hashblock", &[7; 32]))
        .unwrap();
    assert_eq!(heard.recv_timeout(SOON).unwrap(), [7; 32]);
}

#[test]
fn the_address_where_the_node_answers_is_taken() {
    let (web_server, node) = (TestNode::start(), TestNode::start());
    let here = |node: &TestNode| -> SocketAddr {
        let address = node.address();
        address.strip_prefix("tcp://").unwrap().parse().unwrap()
    };
    // As `localhost` often does, the name leads to an address first on which
    // the node does not listen.
    let nobody = SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], here(&node).port()));
    let addresses = [nobody, here(&web_server), here(&node)];
    std::thread::spawn(move || {
        let mut stream = web_server.connection();
        stream.write_all(WEB_SERVER).unwrap();
        end(stream);
    });
    std::thread::spawn(move || {
        let mut stream = node.subscriber("hashblock");
        stream.write_all(&message("hashblock", &[7; 32])).unwrap();
        end(stream);
    });
    let mut connection = Connection::over_tcp(&addresses[..], "hashblock", SOON).unwrap();
    assert_eq!(connection.next_body().unwrap(), [7; 32]);
}

#[test]
fn a_follower_that_has_enough_hangs_up() {
    let node = TestNode::start();
    let mut seen = 0;
    follow(&node.address(), "hashblock", move |_| {
        seen += 1;
        seen < 2
    })
    .unwrap();
    let mut subscriber = node.subscriber("hashblock");
    subscriber.write_all(&bytes(TWO_BLOCKS)).unwrap();
    subscriber.set_read_timeout(Some(SOON)).unwrap();
    assert_eq!(subscriber.read(&mut [0]).unwrap(), 0);
}

#[test]
fn other_topics_and_commands_are_passed_over() {
    let ping = frame(COMMAND, b"\x04PING\x00\x00");
    let mut sent = [
        // Begins like the topic, so the subscription covers it too.
        message("hashblock2", &[1; 32]),
        ping.clone(),
        // Two parts and four, where a node sends three.
        [frame(MORE, b"hashblock"), frame(0, &[2; 32])].concat(),
        [frame(MORE, b"hashblock"), message("x", &[3; 32])].concat(),
    ]
    .concat();
    // A command may come between the parts of a message.
    sent.extend(frame(MORE, b"hashblock"));
    sent.extend(ping);
    sent.extend(frame(MORE, &[4; 32]));
    sent.extend(frame(0, &[0; 4]));
    let mut connection = hearing(&sent);
    assert_eq!(connection.next_body().unwrap(), [4; 32]);
    assert_eq!(
        connection.next_body().unwrap_err().kind(),
        ErrorKind::UnexpectedEof
    );
}

#[test]
fn a_ping_is_answered() {
    let node = TestNode::start();
    let _heard = bodies(&node.address(), "hashblock");
    let mut subscriber = node.subscriber("hashblock");
    subscriber.set_read_timeout(Some(SOON)).unwrap();
    // Without the two bytes for the time it waits, it is none.
    subscriber
        .write_all(&frame(COMMAND, b"\x04PING\x00"))
        .unwrap();
    let mut answer_to = |context: &[u8]| {
        let ping = [b"\x04PING\x00\x0a", context].concat();
        subscriber.write_all(&frame(COMMAND, &ping)).unwrap();
        let answer = read_frame(&mut subscriber).unwrap();
        assert_eq!(answer.flags, COMMAND);
        answer.body
    };
    assert_eq!(answer_to(b"abc"), b"\x04PONGabc");
    assert_eq!(answer_to(b""), b"\x04PONG");
    // No more than the protocol allows.
    assert_eq!(answer_to(b"0123456789abcdef"), b"\x04PONG0123456789abcdef");
    assert_eq!(answer_to(b"0123456789abcdefg"), b"\x04PONG0123456789abcdef");
}

/// A publisher that asks and asks, and reads none of the answers.
fn ask_without_reading(mut stream: impl Read + Write) {
    welcome(&mut stream, "hashblock");
    // Long answers, so that the buffers in between are full sooner.
    let ping = frame(COMMAND, b"\x04PING\x00\x000123456789abcdef");
    let pings = ping.repeat(1000);
    while stream.write_all(&pings).is_ok() {}
}

/// Why a subscriber leaves the publisher at `endpoint`.
fn why_it_leaves(endpoint: Endpoint) -> String {
    let (tx, left) = channel();
    std::thread::spawn(move || {
        let patience = Duration::from_secs(1);
        let mut connection = Connection::open(&endpoint, "hashblock", patience).unwrap();
        tx.send(connection.next_body().unwrap_err())
    });
    reason(&left.recv_timeout(3 * SOON).unwrap())
}

#[test]
fn whoever_takes_no_answers_is_left() {
    let node = TestNode::start();
    let endpoint = node.address().parse().unwrap();
    std::thread::spawn(move || ask_without_reading(node.connection()));
    assert_eq!(why_it_leaves(endpoint), "it does not answer");
}

#[cfg(unix)]
#[test]
fn whoever_takes_no_answers_over_a_unix_socket_is_left() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("node");
    let node = std::os::unix::net::UnixListener::bind(&path).unwrap();
    let endpoint = format!("ipc://{}", path.display()).parse().unwrap();
    std::thread::spawn(move || ask_without_reading(node.accept().unwrap().0));
    assert_eq!(why_it_leaves(endpoint), "it does not answer");
}

/// A socket that takes all but one byte of what it is given.
struct AlmostFull;

impl Read for AlmostFull {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        Ok(0)
    }
}

impl Write for AlmostFull {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        Ok(bytes.len() - 1)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Socket for AlmostFull {
    fn set_patience(&self, _: Option<Duration>) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn the_rest_of_an_answer_is_not_waited_for_again() {
    let mut connection = Connection {
        socket: BufReader::new(Box::new(AlmostFull)),
        topic: "hashblock",
    };
    let error = connection.answer(b"\x04PING\x00\x00").unwrap_err();
    assert_eq!(reason(&error), "it does not answer");
}

#[test]
fn a_body_of_any_length_arrives() {
    for length in [0, 1, 255, 256, 257, 65_536, 1_000_000] {
        let body: Vec<u8> = (0..length).map(|index| index as u8).collect();
        let mut connection = hearing(&message("hashblock", &body));
        assert_eq!(connection.next_body().unwrap(), body, "{length} bytes");
    }
}

#[test]
fn the_size_of_a_frame_takes_one_byte_up_to_255() {
    assert_eq!(frame(MORE, &[9; 255])[..2], [MORE, 255]);
    assert_eq!(
        frame(MORE, &[9; 256])[..9],
        [MORE | LONG, 0, 0, 0, 0, 0, 0, 1, 0]
    );
}

#[test]
fn a_message_that_is_too_large_ends_the_connection() {
    // Nine bytes are the topic's.
    let most = MAX_MESSAGE_BYTES as usize - 9;
    let topic = frame(MORE, b"hashblock");
    let last = frame(0, b"");
    let fits = [&topic[..], &frame(MORE, &vec![5; most]), &last].concat();
    assert_eq!(hearing(&fits).next_body().unwrap().len(), most);

    let too_large = [&topic[..], &frame(MORE, &vec![5; most + 1]), &last].concat();
    let error = hearing(&too_large).next_body().unwrap_err();
    assert_eq!(error.to_string(), "its message is too large");

    // The same goes for one part alone. A larger one is refused by its size,
    // before anything of it arrives.
    let most = MAX_MESSAGE_BYTES as usize;
    let part = read_frame(&mut &frame(0, &vec![5; most])[..]).unwrap();
    assert_eq!(part.body.len(), most);
    let announced = &frame(0, &vec![5; most + 1])[..9];
    let error = hearing(announced).next_body().unwrap_err();
    assert_eq!(error.to_string(), "its message is too large");
}

#[test]
fn a_message_of_too_many_parts_ends_the_connection() {
    let parts = |count: usize| {
        let mut parts = frame(MORE, b"").repeat(count - 1);
        parts.extend(frame(0, b""));
        parts.extend(message("hashblock", &[6; 32]));
        parts
    };
    assert_eq!(
        hearing(&parts(MAX_PARTS)).next_body().unwrap(),
        [6; 32],
        "a message of {MAX_PARTS} parts is passed over"
    );
    let error = hearing(&parts(MAX_PARTS + 1)).next_body().unwrap_err();
    assert_eq!(error.to_string(), "its message is too large");
}

#[test]
fn a_frame_of_an_unknown_kind_ends_the_connection() {
    for kind in [8, 16, 32, 64, 128] {
        let error = hearing(&[kind, 0]).next_body().unwrap_err();
        assert_eq!(error.to_string(), "it sends a frame of an unknown kind");
    }
}

#[test]
fn a_connection_that_breaks_off_is_an_end() {
    let whole = message("hashblock", &[8; 300]);
    for length in 0..whole.len() {
        let error = hearing(&whole[..length]).next_body().unwrap_err();
        assert_eq!(error.kind(), ErrorKind::UnexpectedEof, "{length} bytes");
    }
}

#[test]
fn whoever_does_not_greet_as_a_node_is_refused() {
    let greeting = bytes(GREETING);
    let with = |index: usize, value: u8| {
        let mut greeting = greeting.clone();
        greeting[index] = value;
        [greeting, bytes(READY)].concat()
    };
    assert_eq!(refusal(WEB_SERVER), "it does not greet as ZeroMQ does");
    assert_eq!(refusal(&with(9, 0)), "it does not greet as ZeroMQ does");
    assert_eq!(refusal(&with(10, 2)), "its ZeroMQ is older than version 4");
    assert_eq!(refusal(&with(12, b'C')), "it asks for a key");
    // Version 3 sends less: the signature, its revision and socket type, and
    // no name.
    let version_3 = [&greeting[..10], &[1, 1, 0, 0]].concat();
    assert_eq!(refusal(&version_3), "its ZeroMQ is older than version 4");
    // Whoever speaks a later protocol speaks this one too.
    let mut later = greeting.clone();
    later[10] = 4;
    assert!(check_version(&later).is_ok());

    let error = frame(COMMAND, b"\x05ERROR\x06reason");
    let refused = [&greeting[..], &error].concat();
    assert_eq!(refusal(&refused), "it refuses the subscription");
    let mut no_command = bytes(READY);
    no_command[0] = 0;
    let no_command = [&greeting[..], &no_command].concat();
    assert_eq!(refusal(&no_command), "it refuses the subscription");
}

#[test]
fn only_a_publisher_is_followed() {
    // What a socket hears that is connected to itself.
    assert_eq!(refusal(&bytes(SUBSCRIBER)), "it does not publish");

    for properties in [
        &b"\x0bSocket-Type\x00\x00\x00\x04XPUB"[..],
        b"\x0bsocket-type\x00\x00\x00\x03PUB",
        b"\x08Identity\x00\x00\x00\x00\x0bSocket-Type\x00\x00\x00\x03PUB",
    ] {
        let ready = Frame {
            flags: COMMAND,
            body: [b"\x05READY", properties].concat(),
        };
        assert!(check_ready(&ready).is_ok(), "{}", ready.body.escape_ascii());
    }
}

#[test]
fn whoever_says_nothing_is_not_waited_for() {
    let node = TestNode::start();
    let endpoint: Endpoint = node.address().parse().unwrap();
    let error = Connection::open(&endpoint, "hashblock", Duration::from_millis(50))
        .err()
        .expect("nobody answers");
    assert_eq!(reason(&error), "it does not answer");
}

#[test]
fn a_quiet_feed_is_not_given_up() {
    let patience = Duration::from_secs(1);
    let node = TestNode::start();
    let endpoint: Endpoint = node.address().parse().unwrap();
    let node = std::thread::spawn(move || {
        let mut subscriber = node.subscriber("hashblock");
        for block in [[1; 32], [2; 32]] {
            std::thread::sleep(patience + patience / 4);
            subscriber.write_all(&message("hashblock", &block)).unwrap();
        }
    });
    let mut connection = Connection::open(&endpoint, "hashblock", patience).unwrap();
    assert_eq!(connection.next_body().unwrap(), [1; 32]);
    // Nor when it had to prove itself first, as after an outage.
    connection.prove(patience / 10).unwrap();
    assert_eq!(connection.next_body().unwrap(), [2; 32]);
    node.join().unwrap();
}

#[test]
fn the_pauses_grow_up_to_a_second() {
    let pauses = std::iter::successors(Some(PACE.first_pause), |pause| Some(PACE.after(*pause)));
    let pauses: Vec<u128> = pauses.take(6).map(|pause| pause.as_millis()).collect();
    assert_eq!(pauses, [100, 200, 400, 800, 1000, 1000]);
}

#[test]
fn each_attempt_waits_longer_than_the_one_before() {
    let pace = Pace {
        longest_pause: SOON,
        recovered_after: SOON,
        ..QUICK
    };
    let node = TestNode::start();
    let endpoint: Endpoint = node.address().parse().unwrap();
    std::thread::spawn(move || follow_here(&endpoint, "hashblock", pace, |_| true));
    let first = node.connection();
    let since = Instant::now();
    drop(first);
    // Also when the node says something before it hangs up.
    for _ in 0..7 {
        let mut subscriber = node.subscriber("hashblock");
        subscriber
            .write_all(&message("hashblock", &[7; 32]))
            .unwrap();
    }
    // Seven pauses: 1, 2, 4, 8, 16, 32 and 64 ms.
    assert!(since.elapsed() >= Duration::from_millis(127));
}

#[test]
fn after_a_feed_that_ran_the_pauses_begin_anew() {
    // If they went on growing, the last one would take more than two hours.
    let pace = Pace {
        longest_pause: Duration::MAX,
        ..QUICK
    };
    let node = TestNode::start();
    let endpoint: Endpoint = node.address().parse().unwrap();
    std::thread::spawn(move || {
        loop {
            let mut subscriber = node.subscriber("hashblock");
            subscriber
                .write_all(&message("hashblock", &[7; 32]))
                .unwrap();
            std::thread::sleep(QUICK.recovered_after);
        }
    });
    let (tx, heard) = channel();
    std::thread::spawn(move || {
        follow_here(&endpoint, "hashblock", pace, |body| tx.send(body).is_ok());
    });
    for _ in 0..24 {
        assert_eq!(heard.recv_timeout(SOON).unwrap(), [7; 32]);
    }
}

const FOLLOWING: &str = "INFO Following the node's hashblock feed at ADDRESS";
const ENDED: &str =
    "WARN No hashblock feed at ADDRESS (the connection ended); trying until it is there";

/// What a follower logs that lives through `outages` and hears a block then.
fn log_of(pace: Pace, outages: impl FnOnce(&TestNode, &TestLog)) -> Vec<String> {
    let node = TestNode::start();
    let address = node.address();
    let endpoint: Endpoint = address.parse().unwrap();
    let (tx, rx) = channel();
    let follower = std::thread::spawn(move || {
        let (log, _guard) = TestLog::capture();
        tx.send(log).unwrap();
        follow_here(&endpoint, "hashblock", pace, |body| body.len() < 32);
    });
    let log = rx.recv().unwrap();
    outages(&node, &log);
    let mut subscriber = node.subscriber("hashblock");
    subscriber.write_all(&bytes(TWO_BLOCKS)).unwrap();
    follower.join().unwrap();
    let text = log.text().replace(&address, "ADDRESS");
    text.lines()
        .map(|line| {
            let (time_and_level, said) = line.split_once("zmq_feed: ").unwrap();
            let level = time_and_level.split_whitespace().nth(1).unwrap();
            format!("{level} {said}")
        })
        .collect()
}

#[test]
fn the_log_says_when_a_feed_ends_and_when_it_is_back() {
    let log = log_of(QUICK, |node, log| {
        node.subscriber("hashblock");
        // Back with the first message, however soon the end follows.
        let mut subscriber = node.subscriber("hashblock");
        subscriber.write_all(&message("hashblock", &[1])).unwrap();
        drop(subscriber);
        // And when the connection has stood for a while.
        let subscriber = node.subscriber("hashblock");
        let deadline = Instant::now() + SOON;
        while log.text().matches("Following").count() < 3 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        drop(subscriber);
    });
    let lines = [
        FOLLOWING, ENDED, FOLLOWING, ENDED, FOLLOWING, ENDED, FOLLOWING,
    ];
    assert_eq!(log, lines);
}

#[test]
fn a_node_that_keeps_hanging_up_does_not_fill_the_log() {
    let pace = Pace {
        recovered_after: SOON,
        ..QUICK
    };
    let log = log_of(pace, |node, _| {
        for _ in 0..5 {
            node.subscriber("hashblock");
        }
    });
    assert_eq!(log, [FOLLOWING, ENDED, FOLLOWING]);
}

#[test]
fn an_outage_is_warned_of_once_however_long_an_attempt_takes() {
    let log = log_of(QUICK, |node, _| {
        for _ in 0..5 {
            let connection = node.connection();
            std::thread::sleep(QUICK.recovered_after * 2);
            drop(connection);
        }
    });
    let [outage, back] = &log[..] else {
        panic!("{log:?}");
    };
    let warning = "WARN No hashblock feed at ADDRESS (";
    assert!(outage.starts_with(warning), "{outage}");
    assert_eq!(back, FOLLOWING);
}

#[test]
fn an_address_is_a_host_with_a_port_or_a_path() {
    for address in [
        "tcp://127.0.0.1:28332",
        "tcp://bitcoind:1",
        "tcp://[::1]:65535",
        #[cfg(unix)]
        "ipc:///run/bitcoind/zmq",
    ] {
        let endpoint: Endpoint = address.parse().unwrap();
        assert_eq!(endpoint.to_string(), address);
    }
    for address in [
        "",
        "127.0.0.1:28332",
        "http://127.0.0.1:28332",
        "tcp://",
        "tcp://127.0.0.1",
        "tcp://127.0.0.1:",
        "tcp://127.0.0.1:0",
        "tcp://127.0.0.1:65536",
        "tcp://127.0.0.1:28332/",
        "tcp://:28332",
        "tcp://*:28332",
        "ipc://",
        "ipc://@node",
    ] {
        assert!(address.parse::<Endpoint>().is_err(), "{address}");
        assert!(follow(address, "hashblock", |_| true).is_err(), "{address}");
    }
}
