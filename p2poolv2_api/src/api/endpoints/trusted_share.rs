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
    use crate::api::server::{AppConfig, AppState};
    use crate::api::store_read::{MAX_CONCURRENT_STORE_READS, STORE_READ_WAIT, StoreReadLimit};
    use crate::api::test_utils::response_json;
    use axum::extract::State;
    use p2poolv2_lib::accounting::stats::metrics;
    use p2poolv2_lib::monitoring_events::create_monitoring_event_channel;
    use p2poolv2_lib::node::actor::NodeHandle;
    use p2poolv2_lib::stratum::work::tracker::start_tracker_actor;
    use p2poolv2_lib::test_utils::{genesis_for_tests, setup_test_chain_store_handle};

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
                network: bitcoin::Network::Signet,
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
            pplns_window: None,
            out_of_band: None,
            store_reads: StoreReadLimit::new(MAX_CONCURRENT_STORE_READS, STORE_READ_WAIT),
        });

        let response = trusted_share(State(state)).await.unwrap();
        let json = response_json(response).await;
        assert!(json["share_to_copy"].is_null());
        assert_eq!(json["active"], serde_json::json!([]));
        assert_eq!(json["stale_warning"], false);
        assert!(json["warning_message"].is_null());
    }
}
