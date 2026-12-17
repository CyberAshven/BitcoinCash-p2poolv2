// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The node's transaction feed (BCHN `-zmqpubrawtx`): every transaction the
//! node takes, into its mempool or in a block, as raw bytes. The coins each
//! one spends go to the out-of-band service, which drops a held payload spending one of
//! them at once, rather than at the next template.

use crate::out_of_band::service::OutOfBandHandle;
use bitcoin::{OutPoint, Transaction};
use tracing::{debug, error, info};

/// The feed's ZMQ topic.
const ZMQ_RAWTX: &str = "rawtx";

/// The coins `bytes`, one raw transaction, spends; `None` for bytes that
/// are not one.
pub fn spent_coins(bytes: &[u8]) -> Option<Vec<OutPoint>> {
    let transaction: Transaction = bitcoin::consensus::deserialize(bytes).ok()?;
    if transaction.is_coinbase() {
        return Some(Vec::new());
    }
    Some(
        transaction
            .input
            .iter()
            .map(|input| input.previous_output)
            .collect(),
    )
}

/// Subscribe to the raw transaction feed at `address` and pass the coins
/// every transaction spends to `service`, on a thread of its own. Returns an
/// error only when the socket cannot be set up; a feed that goes quiet
/// leaves the service's lookup on every template.
pub fn start_mempool_feed(address: &str, service: OutOfBandHandle) -> Result<(), String> {
    let context = zmq::Context::new();
    let socket = context
        .socket(zmq::SUB)
        .map_err(|error| format!("Failed to create the raw transaction ZMQ socket: {error}"))?;
    socket
        .set_subscribe(ZMQ_RAWTX.as_bytes())
        .map_err(|error| format!("Failed to subscribe to {ZMQ_RAWTX}: {error}"))?;
    socket
        .connect(address)
        .map_err(|error| format!("Failed to connect to {address}: {error}"))?;
    info!("Following the node's transactions at {address} for the out-of-band service");
    std::thread::spawn(move || {
        loop {
            match socket.recv_multipart(0) {
                Ok(parts) => {
                    let [topic, body, _sequence] = parts.as_slice() else {
                        continue;
                    };
                    if topic.as_slice() != ZMQ_RAWTX.as_bytes() {
                        continue;
                    }
                    match spent_coins(body) {
                        Some(coins) if !coins.is_empty() => service.public_spends(coins),
                        Some(_) => {}
                        None => debug!("The raw transaction feed sent bytes that are not one"),
                    }
                }
                Err(error) => {
                    error!("The raw transaction feed failed: {error}");
                    return;
                }
            }
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::out_of_band::test_support::{coin, tx};
    use bitcoin::consensus::serialize;

    #[test]
    fn a_transaction_gives_the_coins_it_spends() {
        let transaction = tx(&[coin(1, 0), coin(2, 3)], &[1_000]);
        assert_eq!(
            spent_coins(&serialize(&transaction)),
            Some(vec![coin(1, 0), coin(2, 3)])
        );
    }

    #[test]
    fn a_coinbase_spends_nothing_and_junk_is_not_a_transaction() {
        let mut coinbase = tx(&[OutPoint::null()], &[1_000]);
        coinbase.input[0].script_sig = bitcoin::ScriptBuf::from_bytes(vec![0x51; 4]);
        assert_eq!(spent_coins(&serialize(&coinbase)), Some(Vec::new()));
        assert_eq!(spent_coins(&[1, 2, 3]), None);
    }

    #[tokio::test]
    async fn a_published_transaction_reaches_the_service() {
        let address = "tcp://127.0.0.1:28398";
        let context = zmq::Context::new();
        let publisher = context.socket(zmq::PUB).unwrap();
        publisher.bind(address).unwrap();
        let (handle, mut commands) = OutOfBandHandle::new();
        start_mempool_feed(address, handle).unwrap();
        let transaction = tx(&[coin(7, 1)], &[1_000]);
        let bytes = serialize(&transaction);
        let received = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                publisher
                    .send_multipart([ZMQ_RAWTX.as_bytes(), &bytes[..], &[0, 0, 0, 0][..]], 0)
                    .unwrap();
                if let Ok(Some(command)) =
                    tokio::time::timeout(std::time::Duration::from_millis(100), commands.recv())
                        .await
                {
                    return command;
                }
            }
        })
        .await
        .expect("the feed must pass the coins on");
        assert!(matches!(
            received,
            crate::out_of_band::service::OutOfBandCmd::PublicSpends(coins) if coins == vec![coin(7, 1)]
        ));
    }
}
