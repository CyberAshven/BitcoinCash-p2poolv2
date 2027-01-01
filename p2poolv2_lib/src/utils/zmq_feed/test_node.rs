// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! A node's ZeroMQ feed for the tests. It sends what Bitcoin Cash Node
//! 29.2.0 sent on regtest, byte for byte, and checks that it hears what that
//! node accepted.

use super::frame;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};

/// Its greeting, and its READY command as a publisher.
pub(crate) const GREETING: &str = "ff00000000000000017f03014e554c4c000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000";
pub(crate) const READY: &str = "04190552454144590b536f636b65742d5479706500000003505542";
/// Two blocks on its `hashblock` feed.
pub(crate) const TWO_BLOCKS: &str = "010968617368626c6f636b01202eca91f380da4252c6b59051db3a7a308308a8d82ffa9b6e2a7e658fe1990284000400000000010968617368626c6f636b01207aca353a5b71c546a011f1b6dde08daba0ed7dbe3fde4a23e6249e38bd8167d9000401000000";
/// A coinbase on its `rawtx` feed.
pub(crate) const COINBASE: &str = "01057261777478015f02000000010000000000000000000000000000000000000000000000000000000000000000ffffffff0a530101062f41424c412fffffffff0100f2052a010000001976a9146c6f619ed989f3cd063d1887786b8af13b2f513988ac00000000000403000000";

/// What that node accepted from a subscriber: greeting and READY command.
pub(crate) const SUBSCRIBER: &str = "ff00000000000000007f03004e554c4c00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000004190552454144590b536f636b65742d5479706500000003535542";

pub(crate) fn bytes(hex: &str) -> Vec<u8> {
    hex::decode(hex).unwrap()
}

/// A node that publishes on a free port of this machine.
pub(crate) struct TestNode(TcpListener);

impl TestNode {
    pub(crate) fn start() -> Self {
        Self(TcpListener::bind("127.0.0.1:0").unwrap())
    }

    pub(crate) fn address(&self) -> String {
        format!("tcp://{}", self.0.local_addr().unwrap())
    }

    /// Wait for a connection, which has not said anything yet.
    pub(crate) fn connection(&self) -> TcpStream {
        self.0.accept().unwrap().0
    }

    /// Wait for the next subscriber to `topic`.
    pub(crate) fn subscriber(&self, topic: &str) -> TcpStream {
        let mut stream = self.connection();
        welcome(&mut stream, topic);
        stream
    }
}

/// Greet a subscriber as the node does, and check what it sends.
pub(crate) fn welcome(stream: &mut (impl Read + Write), topic: &str) {
    stream.write_all(&bytes(GREETING)).unwrap();
    stream.write_all(&bytes(READY)).unwrap();
    let size = u8::try_from(topic.len()).unwrap() + 1;
    let expected = [&bytes(SUBSCRIBER)[..], &[0, size, 1], topic.as_bytes()].concat();
    let mut heard = vec![0; expected.len()];
    stream.read_exact(&mut heard).unwrap();
    assert_eq!(hex::encode(heard), hex::encode(expected));
}

/// The bytes of a message as a node sends it: topic, body and counter.
pub(crate) fn message(topic: &str, body: &[u8]) -> Vec<u8> {
    [
        frame(super::MORE, topic.as_bytes()),
        frame(super::MORE, body),
        frame(0, &[0; 4]),
    ]
    .concat()
}
