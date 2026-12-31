// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::utils::zmq_feed::follow;

const BLOCK_HASH_SIZE: usize = 32;

#[allow(dead_code)]
const ZMQ_PUB_BLOCKHASH: &str = "hashblock"; // blockhash messages only
#[allow(dead_code)]
const ZMQ_CHANNEL_SIZE: usize = 1;

#[derive(Debug)]
pub struct ZmqError {
    pub message: String,
}
impl std::fmt::Display for ZmqError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ZMQ Error: {}", self.message)
    }
}
impl std::error::Error for ZmqError {}

#[allow(dead_code)]
pub trait ZmqListenerTrait {
    /// Starts the ZeroMQ subscriber socket.
    /// Asynchronously listens for messages on the specified address and topic, sending unit message to a channel.
    /// Returns the receiver end of the channel.
    fn start(&self, address: &str) -> Result<tokio::sync::mpsc::Receiver<()>, ZmqError>;
}

#[allow(dead_code)]
#[derive(Default)]
pub struct ZmqListener;

impl ZmqListenerTrait for ZmqListener {
    fn start(&self, address: &str) -> Result<tokio::sync::mpsc::Receiver<()>, ZmqError> {
        let (tx, rx) = tokio::sync::mpsc::channel::<()>(ZMQ_CHANNEL_SIZE);
        follow(address, ZMQ_PUB_BLOCKHASH, move |hash| {
            // Ends with the receiver, and skips what is no block hash.
            hash.len() != BLOCK_HASH_SIZE || tx.blocking_send(()).is_ok()
        })
        .map_err(|error| ZmqError {
            message: format!("Failed to connect ZMQ socket: {error}"),
        })?;
        Ok(rx)
    }
}

#[cfg(test)]
mod zmq_tests {
    use super::*;
    use crate::utils::zmq_feed::test_node::{TestNode, message};
    use std::io::Write;
    use std::time::Duration;

    #[test]
    fn test_zmq_error_display() {
        let err = ZmqError {
            message: "test error".to_string(),
        };
        assert_eq!(format!("{err}"), "ZMQ Error: test error");
    }

    #[tokio::test]
    async fn test_start_should_receive_message_when_zmq_socket_receieves_a_message() {
        let node = TestNode::start();
        let mut blocks = ZmqListener.start(&node.address()).unwrap();
        let mut subscriber = node.subscriber(ZMQ_PUB_BLOCKHASH);
        // Only the second one is as long as a block hash.
        for length in [BLOCK_HASH_SIZE - 1, BLOCK_HASH_SIZE, BLOCK_HASH_SIZE + 1] {
            let body = vec![7; length];
            subscriber
                .write_all(&message(ZMQ_PUB_BLOCKHASH, &body))
                .unwrap();
        }
        drop(subscriber);
        let block = tokio::time::timeout(Duration::from_secs(5), blocks.recv()).await;
        assert_eq!(block, Ok(Some(())));
        // The listener is back once it has read everything.
        node.subscriber(ZMQ_PUB_BLOCKHASH);
        assert!(blocks.try_recv().is_err());
    }

    #[test]
    fn test_start_invalid_address() {
        let invalid_address = "invalid-address";
        let result = ZmqListener.start(invalid_address);
        assert!(result.is_err());
        let err = result.err().unwrap();
        assert!(err.message.contains("Failed to connect ZMQ socket"));
    }
}
