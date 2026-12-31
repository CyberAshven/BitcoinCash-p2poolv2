// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::test_node::{
    COINBASE, GREETING, READY, SUBSCRIBER, TWO_BLOCKS, TestNode, bytes, message, welcome,
};
use super::*;
use crate::test_utils::TestLog;
use std::net::TcpListener;
use std::sync::mpsc::{Receiver, channel};

const SOON: Duration = Duration::from_secs(10);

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

/// A subscription to `hashblock` that hears `sent`, and then the end.
fn hearing(sent: &[u8]) -> Connection<'static> {
    let node = TestNode::start();
    let sent = sent.to_vec();
    let endpoint: Endpoint = node.address().parse().unwrap();
    std::thread::spawn(move || {
        // Fails when the subscriber hangs up at a frame it refuses.
        let _ = node.subscriber("hashblock").write_all(&sent);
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
        stream.shutdown(std::net::Shutdown::Write).unwrap();
        // Until the subscriber is gone, so that nothing cuts the answer off.
        let _ = stream.read_to_end(&mut Vec::new());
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

#[test]
fn a_node_that_starts_later_is_heard() {
    // A free port, on which nothing listens for now.
    let address = TestNode::start().address();
    let heard = bodies(&address, "hashblock");
    std::thread::sleep(Duration::from_millis(300));
    let node = TcpListener::bind(address.strip_prefix("tcp://").unwrap()).unwrap();
    let mut subscriber = node.accept().unwrap().0;
    welcome(&mut subscriber, "hashblock");
    subscriber
        .write_all(&message("hashblock", &[7; 32]))
        .unwrap();
    assert_eq!(heard.recv_timeout(SOON).unwrap(), [7; 32]);
}

#[cfg(unix)]
#[test]
fn a_node_on_a_unix_socket_is_heard() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("node");
    let node = std::os::unix::net::UnixListener::bind(&path).unwrap();
    let heard = bodies(&format!("ipc://{}", path.display()), "hashblock");
    let mut subscriber = node.accept().unwrap().0;
    welcome(&mut subscriber, "hashblock");
    subscriber
        .write_all(&message("hashblock", &[7; 32]))
        .unwrap();
    assert_eq!(heard.recv_timeout(SOON).unwrap(), [7; 32]);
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

    // Refused by its size alone, before anything of it arrives.
    let mut announced = vec![LONG];
    announced.extend((MAX_MESSAGE_BYTES + 1).to_be_bytes());
    let error = hearing(&announced).next_body().unwrap_err();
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
    let web_server = b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    assert_eq!(refusal(web_server), "it does not greet as ZeroMQ does");
    assert_eq!(refusal(&with(9, 0)), "it does not greet as ZeroMQ does");
    assert_eq!(refusal(&with(10, 2)), "its ZeroMQ is older than version 4");
    assert_eq!(refusal(&with(12, b'C')), "it asks for a key");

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

    let proxy = frame(COMMAND, b"\x05READY\x0bSocket-Type\x00\x00\x00\x04XPUB");
    let answer = read_frame(&mut &proxy[..]).unwrap();
    assert!(check_ready(&answer).is_ok());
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
        std::thread::sleep(patience + patience / 4);
        subscriber
            .write_all(&message("hashblock", &[7; 32]))
            .unwrap();
    });
    let mut connection = Connection::open(&endpoint, "hashblock", patience).unwrap();
    assert_eq!(connection.next_body().unwrap(), [7; 32]);
    node.join().unwrap();
}

/// The log of a follower that lives through `outages` and hears a block then.
fn log_of(pace: Pace, outages: impl FnOnce(&TestNode)) -> String {
    let node = TestNode::start();
    let endpoint: Endpoint = node.address().parse().unwrap();
    let follower = std::thread::spawn(move || {
        let (log, _guard) = TestLog::capture();
        follow_here(&endpoint, "hashblock", pace, |_| false);
        log.text().replace(&endpoint.to_string(), "ADDRESS")
    });
    outages(&node);
    let mut subscriber = node.subscriber("hashblock");
    subscriber.write_all(&bytes(TWO_BLOCKS)).unwrap();
    follower.join().unwrap()
}

#[test]
fn an_outage_is_warned_of_once_however_long_an_attempt_takes() {
    let log = log_of(QUICK, |node| {
        for _ in 0..5 {
            let connection = node.connection();
            std::thread::sleep(QUICK.recovered_after * 2);
            drop(connection);
        }
    });
    assert_eq!(log.matches("WARN").count(), 1, "{log}");
    assert_eq!(log.matches("No hashblock feed at ADDRESS (").count(), 1);
    let following = "Following the node's hashblock feed at ADDRESS";
    assert_eq!(log.matches(following).count(), 1, "{log}");
}

#[test]
fn each_outage_of_a_feed_that_ran_is_warned_of() {
    let log = log_of(QUICK, |node| {
        for _ in 0..3 {
            let subscriber = node.subscriber("hashblock");
            std::thread::sleep(QUICK.recovered_after * 2);
            drop(subscriber);
        }
    });
    let ended = "No hashblock feed at ADDRESS (the connection ended); trying until it is there";
    assert_eq!(log.matches(ended).count(), 3, "{log}");
    assert_eq!(log.matches("WARN").count(), 3, "{log}");
}

#[test]
fn a_feed_that_keeps_breaking_off_is_one_outage() {
    let pace = Pace {
        recovered_after: SOON,
        ..QUICK
    };
    let log = log_of(pace, |node| {
        for _ in 0..3 {
            node.subscriber("hashblock");
        }
    });
    assert_eq!(log.matches("WARN").count(), 1, "{log}");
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
    ] {
        assert!(address.parse::<Endpoint>().is_err(), "{address}");
        assert!(follow(address, "hashblock", |_| true).is_err(), "{address}");
    }
}
