// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! `/trusted_share`: active trusted share checkpoints, a recent confirmed
//! share for a new node operator to copy, and any stale-checkpoint warning.

use crate::api::error::ApiError;
use crate::api::server::AppState;
use crate::api::store_read::run_store_read_json;
use axum::{extract::State, response::Response};
use p2poolv2_lib::node::trusted_share::{set_current_warning, status_from_store};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// Returns the node's trusted share status and refreshes the cached banner
/// warning when the node is behind with an outdated checkpoint.
pub(crate) async fn trusted_share(
    State(state): State<Arc<AppState>>,
) -> Result<Response, ApiError> {
    let chain_store_handle = state.chain_store_handle.clone();
    run_store_read_json(&state.store_reads, move || {
        let status = status_from_store(
            chain_store_handle.store_handle().store(),
            chain_store_handle.is_current(),
            now_secs(),
        );
        set_current_warning(status.warning_message.clone());
        Ok(status)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::node_status::NodeWatch;
    use crate::api::server::{AppConfig, AppState, MinerTerms};
    use crate::api::store_read::{MAX_CONCURRENT_STORE_READS, STORE_READ_WAIT, StoreReadLimit};
    use crate::api::test_utils::response_json;
    use axum::extract::State;
    use bitcoin::{CompactTarget, Network};
    use p2poolv2_lib::accounting::payout::sharechain_pplns::pplns_window::ChainDepths;
    use p2poolv2_lib::accounting::stats::metrics;
    use p2poolv2_lib::monitoring_events::create_monitoring_event_channel;
    use p2poolv2_lib::node::actor::NodeHandle;
    use p2poolv2_lib::shares::chain::chain_store_handle::ChainStoreHandle;
    use p2poolv2_lib::store::Store;
    use p2poolv2_lib::store::writer::{StoreHandle, StoreWriter, write_channel};
    use p2poolv2_lib::stratum::work::tracker::start_tracker_actor;
    use p2poolv2_lib::test_utils::{
        TestShareBlockBuilder, genesis_for_tests, setup_test_chain_store_handle,
    };

    #[tokio::test]
    async fn empty_chain_reports_no_share_to_copy_and_no_warning() {
        let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
        chain_store_handle
            .init_or_setup_genesis(genesis_for_tests())
            .await
            .unwrap();
        let metrics_temp = tempfile::tempdir().unwrap();
        let metrics_handle =
            metrics::start_metrics(metrics_temp.path().to_str().unwrap().to_string())
                .await
                .unwrap();
        let state = Arc::new(AppState {
            app_config: AppConfig {
                network: Network::Signet,
                cash_network: None,
                cors_allowed: false,
            },
            chain_store_handle,
            metrics_handle,
            tracker_handle: start_tracker_actor(),
            node_handle: NodeHandle::new_for_test(),
            monitoring_event_sender: create_monitoring_event_channel(),
            auth_user: None,
            auth_token: None,
            sv2_port: None,
            sv2_pubkey: None,
            node_fee_bp: 0,
            donation_bp: 0,
            miner_terms: MinerTerms::default(),
            pplns_window: None,
            out_of_band: None,
            store_reads: StoreReadLimit::new(MAX_CONCURRENT_STORE_READS, STORE_READ_WAIT),
            node_watch: NodeWatch::default(),
        });

        let response = trusted_share(State(state)).await.unwrap();
        let json = response_json(response).await;
        assert!(json["share_to_copy"].is_null());
        assert_eq!(json["active"], serde_json::json!([]));
        assert_eq!(json["stale_warning"], false);
        assert!(json["warning_message"].is_null());
        assert!(json["deep_split"].is_null());
    }

    #[tokio::test]
    async fn reports_deep_split_status_from_store() {
        let base_time = 1_700_000_000u32;
        let unit = CompactTarget::from_consensus(0x1e04_0000);
        let depths = ChainDepths {
            coinbase_maturity: 1,
            payout_depth: 3,
            weak_anchor_depth: 0,
        };
        let temp_dir = tempfile::tempdir().unwrap();
        let store = Store::new(temp_dir.path().to_str().unwrap().to_string(), false)
            .unwrap()
            .with_depths(depths)
            .with_now_secs(u64::from(base_time) + 1_000);
        let (write_tx, write_rx) = write_channel();
        let store_arc = Arc::new(store);
        let store_for_writer = store_arc.clone();
        tokio::task::spawn_blocking(move || {
            StoreWriter::new(store_for_writer, write_rx).run();
        });
        let chain_store_handle =
            ChainStoreHandle::new(StoreHandle::new(store_arc, write_tx), Network::Signet);
        let g = TestShareBlockBuilder::new()
            .time(base_time)
            .bits(unit)
            .nonce(0xd509_0000)
            .build();
        let a1 = TestShareBlockBuilder::new()
            .prev_share_blockhash(g.block_hash().to_string())
            .time(base_time + 10)
            .bits(unit)
            .nonce(0xd509_0001)
            .build();
        let a2 = TestShareBlockBuilder::new()
            .prev_share_blockhash(a1.block_hash().to_string())
            .time(base_time + 20)
            .bits(unit)
            .nonce(0xd509_0002)
            .build();
        let a3 = TestShareBlockBuilder::new()
            .prev_share_blockhash(a2.block_hash().to_string())
            .time(base_time + 30)
            .bits(unit)
            .nonce(0xd509_0003)
            .build();
        let a4 = TestShareBlockBuilder::new()
            .prev_share_blockhash(a3.block_hash().to_string())
            .time(base_time + 40)
            .bits(unit)
            .nonce(0xd509_0004)
            .build();
        let b1 = TestShareBlockBuilder::new()
            .prev_share_blockhash(g.block_hash().to_string())
            .time(base_time + 11)
            .bits(unit)
            .nonce(0xd509_0101)
            .build();
        let b2 = TestShareBlockBuilder::new()
            .prev_share_blockhash(b1.block_hash().to_string())
            .time(base_time + 21)
            .bits(unit)
            .nonce(0xd509_0102)
            .build();
        let b3 = TestShareBlockBuilder::new()
            .prev_share_blockhash(b2.block_hash().to_string())
            .time(base_time + 31)
            .bits(unit)
            .nonce(0xd509_0103)
            .build();
        chain_store_handle.init_or_setup_genesis(g).await.unwrap();
        chain_store_handle.organise_header(a1.header).await.unwrap();
        chain_store_handle.organise_header(a2.header).await.unwrap();
        chain_store_handle.organise_header(a3.header).await.unwrap();
        chain_store_handle.organise_header(b1.header).await.unwrap();
        chain_store_handle.organise_header(b2.header).await.unwrap();
        chain_store_handle.organise_header(b3.header).await.unwrap();
        chain_store_handle.organise_header(a4.header).await.unwrap();
        let metrics_temp = tempfile::tempdir().unwrap();
        let metrics_handle =
            metrics::start_metrics(metrics_temp.path().to_str().unwrap().to_string())
                .await
                .unwrap();
        let state = Arc::new(AppState {
            app_config: AppConfig {
                network: Network::Signet,
                cash_network: None,
                cors_allowed: false,
            },
            chain_store_handle,
            metrics_handle,
            tracker_handle: start_tracker_actor(),
            node_handle: NodeHandle::new_for_test(),
            monitoring_event_sender: create_monitoring_event_channel(),
            auth_user: None,
            auth_token: None,
            sv2_port: None,
            sv2_pubkey: None,
            node_fee_bp: 0,
            donation_bp: 0,
            miner_terms: MinerTerms::default(),
            pplns_window: None,
            out_of_band: None,
            store_reads: StoreReadLimit::new(MAX_CONCURRENT_STORE_READS, STORE_READ_WAIT),
            node_watch: NodeWatch::default(),
        });
        let response = trusted_share(State(state)).await.unwrap();
        let json = response_json(response).await;
        assert_eq!(json["deep_split"]["stage"], "stopped");
        assert_eq!(json["deep_split"]["split_height"], 0);
        assert_eq!(json["deep_split"]["branches"][0]["height"], 4);
        assert_eq!(json["deep_split"]["branches"][0]["on_this_node"], false);
        assert_eq!(json["deep_split"]["branches"][1]["height"], 3);
        assert_eq!(json["deep_split"]["branches"][1]["on_this_node"], false);
    }
}
