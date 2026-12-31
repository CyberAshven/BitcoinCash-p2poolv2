// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Broadcast event types for monitoring via WebSocket subscriptions.
//!
//! Workers emit `MonitoringEvent` values to a `tokio::sync::broadcast`
//! channel. Each WebSocket client subscribes to the channel and filters
//! events by topic.
//!
//! Share events use `ShareInfo` from the store directly so there is
//! a single source of truth for the wire format.

use crate::store::dag_store::ShareInfo;
use serde::Serialize;
use tokio::sync::broadcast;

/// Capacity of the broadcast channel. A slow consumer that falls behind
/// this many messages receives a `Lagged` error and loses intermediate
/// events.
const MONITORING_EVENT_CHANNEL_CAPACITY: usize = 256;

/// Which share chain a node is on, so that a wallet or an explorer does not
/// take the shares of one fork for those of another. An address cannot tell
/// it: every pool on one network spells its share addresses alike.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ForkIdentity {
    /// The chain the pool mines: `bch` or `btc`.
    pub base_chain: &'static str,
    /// The network of that chain, such as `mainnet` or `chipnet`.
    pub network: String,
    /// Blockhash of the genesis share, or `None` before the store has one.
    pub genesis_blockhash: Option<String>,
    /// The start of `genesis_blockhash` that names the share chain in
    /// protocol strings and signed lines. It tells pools apart that were
    /// never meant to meet, and is too short to prove anything: compare
    /// `genesis_blockhash` where money depends on it.
    pub genesis_tag: Option<String>,
    /// The share-chain rules beyond upstream's, one segment for each. `None`
    /// on Bitcoin.
    pub rule_tag: Option<String>,
    /// What two nodes must have in common to connect: the network, the
    /// genesis tag and the rules.
    pub protocol_string: Option<String>,
}

/// JSON response for chain state information.
#[derive(Clone, Debug, Serialize)]
pub struct ChainInfo {
    #[serde(flatten)]
    pub fork: ForkIdentity,
    pub chain_tip_height: Option<u32>,
    pub total_work: String,
    pub chain_tip_blockhash: Option<String>,
    pub top_candidate_height: Option<u32>,
    pub top_candidate_blockhash: Option<String>,
}

/// JSON response for a peer event.
#[derive(Clone, Debug, Serialize)]
pub struct PeerResponse {
    pub peer_id: String,
    pub status: PeerStatus,
}

/// Whether a peer connected or disconnected.
#[derive(Clone, Debug, Serialize)]
pub enum PeerStatus {
    Connected,
    Disconnected,
}

/// Events pushed to WebSocket subscribers.
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "topic", content = "data")]
pub enum MonitoringEvent {
    /// A new share was confirmed on the chain, with full uncle details.
    Share(ShareInfo),
    /// A peer connected or disconnected.
    Peer(PeerResponse),
}

/// Sender half of the monitoring event broadcast channel.
pub type MonitoringEventSender = broadcast::Sender<MonitoringEvent>;

/// Receiver half of the monitoring event broadcast channel.
pub type MonitoringEventReceiver = broadcast::Receiver<MonitoringEvent>;

/// Creates a broadcast channel for monitoring events and returns its sender.
///
/// The channel starts with no receivers. Each consumer (a WebSocket client,
/// the Electrum tip watcher) gets its own with `sender.subscribe()` and
/// sees only events sent after it subscribed. Sending with no receivers
/// returns an error, which emitters ignore.
pub fn create_monitoring_event_channel() -> MonitoringEventSender {
    MonitoringEventSender::new(MONITORING_EVENT_CHANNEL_CAPACITY)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::dag_store::UncleInfo;
    use crate::test_utils::{make_test_share_program, parse_address_from_string};
    use bitcoin::hashes::Hash;
    use bitcoin::{BlockHash, CompactTarget};
    use p2poolv2_wallet::witness_program_codec::to_hex;

    #[test]
    fn test_share_event_serialization() {
        let share = ShareInfo {
            blockhash: BlockHash::all_zeros(),
            prev_blockhash: BlockHash::all_zeros(),
            height: 100,
            miner_bitcoin_address: parse_address_from_string(
                "tb1q4axuxtvt0q6x4r7g8qjqmzfhkkw4tjgvjrxe7q",
            ),
            miner_address: make_test_share_program(1).into(),
            timestamp: 1700000000,
            bits: CompactTarget::from_consensus(0x1d00ffff),
            weak_count: 0,
            weak_asking: 0,
            uncles: vec![],
        };
        let event = MonitoringEvent::Share(share);
        let json = serde_json::to_string(&event).unwrap();
        assert!(json.contains("\"topic\":\"Share\""));
        assert!(json.contains("\"height\":100"));
        assert!(
            json.contains(
                "\"miner_bitcoin_address\":\"tb1q4axuxtvt0q6x4r7g8qjqmzfhkkw4tjgvjrxe7q\""
            )
        );
        assert!(json.contains(&format!(
            "\"miner_address\":\"{}\"",
            to_hex(&make_test_share_program(1))
        )));
    }

    #[test]
    fn test_peer_connected_event_serialization() {
        let event = MonitoringEvent::Peer(PeerResponse {
            peer_id: "12D3KooW".to_string(),
            status: PeerStatus::Connected,
        });
        let json = serde_json::to_string(&event).unwrap();
        assert!(json.contains("\"topic\":\"Peer\""));
        assert!(json.contains("\"peer_id\":\"12D3KooW\""));
        assert!(json.contains("\"status\":\"Connected\""));
    }

    #[test]
    fn test_peer_disconnected_event_serialization() {
        let event = MonitoringEvent::Peer(PeerResponse {
            peer_id: "12D3KooW".to_string(),
            status: PeerStatus::Disconnected,
        });
        let json = serde_json::to_string(&event).unwrap();
        assert!(json.contains("\"status\":\"Disconnected\""));
    }

    #[test]
    fn test_share_info_event_serialization() {
        let share = ShareInfo {
            blockhash: BlockHash::all_zeros(),
            prev_blockhash: BlockHash::all_zeros(),
            height: 42,
            miner_bitcoin_address: parse_address_from_string(
                "tb1q4axuxtvt0q6x4r7g8qjqmzfhkkw4tjgvjrxe7q",
            ),
            miner_address: make_test_share_program(1).into(),
            timestamp: 1_700_000_000,
            bits: CompactTarget::from_consensus(0x1b4188f5),
            weak_count: 0,
            weak_asking: 0,
            uncles: vec![],
        };

        let event = MonitoringEvent::Share(share);
        let json = serde_json::to_string(&event).unwrap();
        assert!(json.contains("\"height\":42"));
        assert!(
            json.contains(
                "\"miner_bitcoin_address\":\"tb1q4axuxtvt0q6x4r7g8qjqmzfhkkw4tjgvjrxe7q\""
            )
        );
        assert!(json.contains(&format!(
            "\"miner_address\":\"{}\"",
            to_hex(&make_test_share_program(1))
        )));
        assert!(json.contains("\"timestamp\":1700000000"));
    }

    #[test]
    fn test_share_event_with_uncles_serialization() {
        let uncle = UncleInfo {
            blockhash: BlockHash::all_zeros(),
            prev_blockhash: BlockHash::all_zeros(),
            miner_bitcoin_address: parse_address_from_string(
                "tb1qyazxde6558qj6z3d9np5e6msmrspwpf6k0qggk",
            ),
            miner_address: make_test_share_program(2).into(),
            timestamp: 1_700_000_010,
            height: Some(41),
        };

        let share = ShareInfo {
            blockhash: BlockHash::all_zeros(),
            prev_blockhash: BlockHash::all_zeros(),
            height: 42,
            miner_bitcoin_address: parse_address_from_string(
                "tb1q4axuxtvt0q6x4r7g8qjqmzfhkkw4tjgvjrxe7q",
            ),
            miner_address: make_test_share_program(1).into(),
            timestamp: 1_700_000_020,
            bits: CompactTarget::from_consensus(0x1b4188f5),
            weak_count: 0,
            weak_asking: 0,
            uncles: vec![uncle],
        };

        let event = MonitoringEvent::Share(share);
        let json = serde_json::to_string(&event).unwrap();
        assert!(json.contains("\"uncles\""));
        assert!(json.contains(&format!("\"{}\"", to_hex(&make_test_share_program(2)))));
        assert!(json.contains("\"height\":42"));
    }

    #[test]
    fn test_broadcast_channel_send_receive() {
        let sender = create_monitoring_event_channel();
        let mut receiver = sender.subscribe();
        let event = MonitoringEvent::Peer(PeerResponse {
            peer_id: "12D3KooW".to_string(),
            status: PeerStatus::Connected,
        });
        sender.send(event.clone()).unwrap();
        let received = receiver.try_recv().unwrap();
        match received {
            MonitoringEvent::Peer(peer) => {
                assert_eq!(peer.peer_id, "12D3KooW");
            }
            _ => panic!("unexpected event variant"),
        }
    }
}
