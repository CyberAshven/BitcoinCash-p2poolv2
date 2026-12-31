// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The node's transaction feed (BCHN `-zmqpubrawtx`): every transaction the
//! node takes, into its mempool or in a block, as raw bytes. Each one goes
//! to the out-of-band service, which drops a held payload spending one of
//! its coins at once, rather than at the next template, and sends the
//! double-spend proof of the two.

use crate::out_of_band::service::OutOfBandHandle;
use crate::utils::zmq_feed::follow;
use bitcoin::Transaction;
use tracing::debug;

/// The feed's ZMQ topic.
const ZMQ_RAWTX: &str = "rawtx";

/// The transaction `bytes` holds, when it spends coins: `None` for a
/// coinbase, and an error for bytes that are not one transaction.
pub fn spending_transaction(
    bytes: &[u8],
) -> Result<Option<Transaction>, bitcoin::consensus::encode::Error> {
    let transaction: Transaction = bitcoin::consensus::deserialize(bytes)?;
    Ok((!transaction.is_coinbase()).then_some(transaction))
}

/// Subscribe to the raw transaction feed at `address` and pass every
/// transaction that spends coins to `service`, on a thread of its own. Returns an
/// error only when the subscription cannot be set up; a feed that goes quiet
/// leaves the service's lookup on every template.
pub fn start_mempool_feed(address: &str, service: OutOfBandHandle) -> Result<(), String> {
    follow(address, ZMQ_RAWTX, move |body| {
        match spending_transaction(&body) {
            Ok(Some(transaction)) => service.public_spend(transaction),
            Ok(None) => {}
            Err(error) => {
                debug!("The raw transaction feed sent bytes that are not one: {error}")
            }
        }
        true
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::out_of_band::service::OutOfBandCmd;
    use crate::out_of_band::test_support::{coin, tx};
    use crate::utils::zmq_feed::test_node::{COINBASE, TestNode, bytes, message};
    use bitcoin::consensus::serialize;
    use std::io::Write;

    #[test]
    fn a_transaction_passes_whole() {
        let transaction = tx(&[coin(1, 0), coin(2, 3)], &[1_000]);
        assert_eq!(
            spending_transaction(&serialize(&transaction)).unwrap(),
            Some(transaction)
        );
    }

    #[test]
    fn a_coinbase_spends_nothing_and_junk_is_not_a_transaction() {
        let mut coinbase = tx(&[bitcoin::OutPoint::null()], &[1_000]);
        coinbase.input[0].script_sig = bitcoin::ScriptBuf::from_bytes(vec![0x51; 4]);
        assert_eq!(spending_transaction(&serialize(&coinbase)).unwrap(), None);
        assert!(spending_transaction(&[1, 2, 3]).is_err());
    }

    #[tokio::test]
    async fn a_published_transaction_reaches_the_service() {
        let node = TestNode::start();
        let (handle, mut commands) = OutOfBandHandle::new();
        start_mempool_feed(&node.address(), handle).unwrap();
        let mut subscriber = node.subscriber(ZMQ_RAWTX);
        let transaction = tx(&[coin(7, 1)], &[1_000]);
        // Neither a coinbase nor junk stops the feed.
        subscriber.write_all(&bytes(COINBASE)).unwrap();
        subscriber
            .write_all(&message(ZMQ_RAWTX, &[1, 2, 3]))
            .unwrap();
        subscriber
            .write_all(&message(ZMQ_RAWTX, &serialize(&transaction)))
            .unwrap();
        let received = tokio::time::timeout(std::time::Duration::from_secs(5), commands.recv())
            .await
            .expect("the feed must pass the transaction on");
        assert!(matches!(
            received,
            Some(OutOfBandCmd::PublicSpend(public)) if public == transaction
        ));
    }
}
