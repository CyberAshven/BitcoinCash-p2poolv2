// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::api::error::ApiError;
use crate::api::server::{AppConfig, AppState};
use crate::api::store_read::run_store_read_json;
use axum::{extract::State, response::Response};
use p2poolv2_lib::config::{BitcoinCashNetwork, Chain};
use p2poolv2_lib::monitoring_events::{ChainInfo, ForkIdentity};
use p2poolv2_lib::node::behaviour::request_response::{
    genesis_tag, network_prologue, share_chain_rule_tag,
};
use p2poolv2_lib::shares::chain::chain_store_handle::ChainStoreHandle;
use std::sync::Arc;

/// Which share chain this node is on.
pub(crate) fn fork_identity(
    chain_store_handle: &ChainStoreHandle,
    app_config: &AppConfig,
) -> ForkIdentity {
    let (chain, base_chain, network) = match app_config.cash_network {
        Some(share_network) => (
            Chain::BitcoinCash,
            "bch",
            BitcoinCashNetwork::from_share_network(share_network)
                .name()
                .to_string(),
        ),
        None => (Chain::Bitcoin, "btc", app_config.network.to_string()),
    };
    let genesis = chain_store_handle.get_genesis_blockhash();
    ForkIdentity {
        base_chain,
        network,
        genesis_blockhash: genesis.map(|genesis| genesis.to_string()),
        genesis_tag: genesis.map(genesis_tag),
        rule_tag: share_chain_rule_tag(chain),
        protocol_string: genesis
            .map(|genesis| network_prologue(app_config.network, chain, genesis)),
    }
}

/// Returns which share chain this node is on and its state: tip height, total
/// work and candidate info.
///
/// Reads the store on a blocking thread and answers 503 when the API
/// is at its store read limit.
pub(crate) async fn chain_info(State(state): State<Arc<AppState>>) -> Result<Response, ApiError> {
    let chain_store_handle = state.chain_store_handle.clone();
    let app_config = state.app_config.clone();
    run_store_read_json(&state.store_reads, move || {
        let fork = fork_identity(&chain_store_handle, &app_config);

        let chain_tip_height = chain_store_handle
            .get_tip_height()
            .map_err(|error| ApiError::ServerError(format!("Failed to get tip height: {error}")))?;

        let chain_tip_blockhash = chain_store_handle
            .get_chain_tip()
            .map(|hash| Some(hash.to_string()))
            .map_err(|error| ApiError::ServerError(format!("Failed to get chain tip: {error}")))?;

        let total_work = format!(
            "{:#x}",
            chain_store_handle
                .get_total_work()
                .map_err(|error| ApiError::ServerError(format!(
                    "Failed to get total work: {error}"
                )))?
        );

        let top_candidate_height =
            chain_store_handle
                .get_candidate_tip_height()
                .map_err(|error| {
                    ApiError::ServerError(format!("Failed to get candidate tip height: {error}"))
                })?;

        let top_candidate_blockhash = top_candidate_height.and_then(|height| {
            chain_store_handle
                .store_handle()
                .store()
                .get_candidate_at_height(height)
                .ok()
                .map(|hash| hash.to_string())
        });

        let response = ChainInfo {
            fork,
            chain_tip_height,
            total_work,
            chain_tip_blockhash,
            top_candidate_height,
            top_candidate_blockhash,
        };

        Ok(response)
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
    use p2poolv2_lib::accounting::stats::metrics;
    use p2poolv2_lib::address::bch_share::BchShareNetwork;
    use p2poolv2_lib::monitoring_events::create_monitoring_event_channel;
    use p2poolv2_lib::node::actor::NodeHandle;
    use p2poolv2_lib::stratum::work::tracker::start_tracker_actor;
    use p2poolv2_lib::test_utils::{genesis_for_tests, setup_test_chain_store_handle};

    async fn build_test_state(node_handle: NodeHandle) -> (Arc<AppState>, tempfile::TempDir) {
        let (chain_store_handle, temp_dir) = setup_test_chain_store_handle(true).await;
        let metrics_temp = tempfile::tempdir().unwrap();
        let metrics_handle =
            metrics::start_metrics(metrics_temp.path().to_str().unwrap().to_string())
                .await
                .unwrap();
        let tracker_handle = start_tracker_actor();
        let state = Arc::new(AppState {
            app_config: AppConfig {
                network: bitcoin::Network::Signet,
                cash_network: None,
                cors_allowed: false,
            },
            chain_store_handle,
            metrics_handle,
            tracker_handle,
            node_handle,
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
        (state, temp_dir)
    }

    #[tokio::test]
    async fn test_chain_info_errors_on_empty_store() {
        let node_handle = NodeHandle::new_for_test();
        let (state, _temp_dir) = build_test_state(node_handle).await;

        let result = chain_info(State(state)).await;
        // Empty store has no total_work data, so handler returns ServerError
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_chain_info_after_genesis() {
        let node_handle = NodeHandle::new_for_test();
        let (state, _temp_dir) = build_test_state(node_handle).await;

        let genesis = genesis_for_tests();
        let genesis_hash = genesis.block_hash();
        state
            .chain_store_handle
            .init_or_setup_genesis(genesis)
            .await
            .unwrap();

        let result = chain_info(State(state)).await;
        assert!(result.is_ok());

        let response = response_json(result.unwrap()).await;
        assert_eq!(response["genesis_blockhash"], genesis_hash.to_string());
        assert_eq!(response["chain_tip_height"], 0);
        assert!(response["chain_tip_blockhash"].is_string());
        assert!(!response["total_work"].as_str().unwrap().is_empty());
        assert_eq!(response["base_chain"], "btc");
        assert_eq!(response["network"], "signet");
        let tag = &genesis_hash.to_string()[..8];
        assert_eq!(response["genesis_tag"], tag);
        assert!(response["rule_tag"].is_null());
        assert_eq!(
            response["protocol_string"],
            format!("/p2pool/signet/{tag}/1.0.0")
        );
    }

    /// The fields by which a wallet tells two Bitcoin Cash pools apart, spelled
    /// as the nodes' own handshake spells them: chipnet is `test` there.
    #[tokio::test]
    async fn test_chain_info_names_the_bitcoin_cash_share_chain() {
        let (state, _temp_dir) = build_test_state(NodeHandle::new_for_test()).await;
        let mut state = (*state).clone();
        state.app_config.network = bitcoin::Network::Testnet;
        state.app_config.cash_network = Some(BchShareNetwork::Chipnet);
        let genesis = genesis_for_tests();
        let genesis_hash = genesis.block_hash();
        state
            .chain_store_handle
            .init_or_setup_genesis(genesis)
            .await
            .unwrap();

        let response = response_json(chain_info(State(Arc::new(state))).await.unwrap()).await;

        let tag = &genesis_hash.to_string()[..8];
        let rules = share_chain_rule_tag(Chain::BitcoinCash).unwrap();
        assert_eq!(response["base_chain"], "bch");
        assert_eq!(response["network"], "chipnet");
        assert_eq!(response["genesis_blockhash"], genesis_hash.to_string());
        assert_eq!(response["genesis_tag"], tag);
        assert_eq!(response["rule_tag"], rules);
        assert_eq!(
            response["protocol_string"],
            format!("/p2pool/test/{tag}/{rules}/messages-by-handshake/1.0.0")
        );
    }

    #[tokio::test]
    async fn test_chain_info_returns_none_when_no_genesis() {
        let node_handle = NodeHandle::new_for_test();
        let (state, _temp_dir) = build_test_state(node_handle).await;

        // get_total_work errors on empty store, so this will return ServerError.
        // The key point is that it propagates the error rather than returning
        // fake defaults like height=0 and all-zero blockhash.
        let result = chain_info(State(state)).await;
        assert!(result.is_err());
    }
}
