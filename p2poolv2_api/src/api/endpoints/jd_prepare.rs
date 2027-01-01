// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Read-only preparation against this node's verified PPLNS snapshot. The
//! external miner keeps its transaction set and uses the resulting coinbase
//! in the standard SV2 Job Declaration messages on the public pool's listener.
//! The node writes the coinbase tag after the miner's scriptSig head, as it
//! does for the requested payout outputs (`0x5052`).

use crate::api::{error::ApiError, server::AppState};
use axum::{Json, extract::State};
use p2poolv2_lib::accounting::payout::sharechain_pplns::pplns_window::paying_share_alone_weights;
use p2poolv2_lib::address::{bch_share, share_owner::ShareOwner};
use p2poolv2_lib::config::{BitcoinCashNetwork, Chain, parse_payout_address};
use p2poolv2_lib::node::trusted_share;
use p2poolv2_lib::shares::{
    bch_coinbase::BchCoinbase, merge_mining::MergeMiningCommitment,
    share_commitment::ShareCommitment,
};
use p2poolv2_lib::stratum::sv2::preparation::prepare_coinbase;
use p2poolv2_lib::stratum::work::coinbase_tag::{MAX_SCRIPT_HEAD_BYTES, declared_coinbase_prefix};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PrepareRequest {
    version: u8,
    token: String,
    payout: String,
    share_owner: String,
    height: u32,
    nbits: u32,
    previous_hash: String,
    coinbase_value: u64,
    script_head: String,
    operator_name: String,
    node_subversion: String,
    auxiliary: MergeMiningCommitment,
}

#[derive(Serialize)]
pub(crate) struct PrepareResponse {
    version: u8,
    token_hash: String,
    anchor: String,
    height: u32,
    coinbase_value: u64,
    script_prefix: String,
    coinbase_prefix: String,
    coinbase_suffix: String,
    extranonce_size: u8,
}

pub(crate) async fn prepare(
    State(state): State<Arc<AppState>>,
    Json(request): Json<PrepareRequest>,
) -> Result<Json<PrepareResponse>, ApiError> {
    if state
        .chain_store_handle
        .store_handle()
        .store()
        .is_deep_split_stopped()
        || trusted_share::is_deep_split_stopped()
    {
        return Err(ApiError::ServiceUnavailable(
            "mining paused after a deep share-chain split; set [network] trusted_share and restart"
                .into(),
        ));
    }
    if request.version != 2
        || request.token.len() > 510
        || request.payout.len() > 120
        || request.share_owner.len() > 120
        || request.script_head.len() > 2 * MAX_SCRIPT_HEAD_BYTES
        || request.operator_name.len() > 255
        || request.node_subversion.len() > 255
    {
        return Err(ApiError::BadRequest(
            "unsupported or oversized preparation request".into(),
        ));
    }
    let cash_network = state
        .app_config
        .cash_network
        .ok_or_else(|| ApiError::BadRequest("BCH preparation requires a BCH share chain".into()))?;
    let network = BitcoinCashNetwork::from_share_network(cash_network);
    let invalid = |_| ApiError::BadRequest("invalid BCH identity or token".into());
    let payout = parse_payout_address(
        &request.payout,
        Chain::BitcoinCash,
        state.app_config.network,
        Some(network),
    )
    .map_err(invalid)?;
    let owner = bch_share::parse(&request.share_owner, cash_network)
        .map_err(|_| ApiError::BadRequest("invalid share owner for this network".into()))?;
    let token = hex::decode(&request.token)
        .map_err(|_| ApiError::BadRequest("invalid token encoding".into()))?;
    let commitment =
        ShareCommitment::from_mining_job_token(&token, payout, ShareOwner::CashP2pkh(owner.hash))
            .map_err(|_| ApiError::BadRequest("invalid BCH job token".into()))?;
    let anchor = commitment.prev_share_blockhash;
    let current = state
        .chain_store_handle
        .get_mining_base()
        .map_err(|_| ApiError::ServiceUnavailable("share-chain anchor unavailable".into()))?
        .blockhash;
    if anchor != current {
        return Err(ApiError::ServiceUnavailable(
            "preparation node and pool token anchors differ; retry after synchronization".into(),
        ));
    }
    let current_job = state
        .tracker_handle
        .get_job(state.tracker_handle.get_latest_job_id())
        .ok_or_else(|| ApiError::ServiceUnavailable("BCH template unavailable".into()))?;
    if current_job.blocktemplate.bits != format!("{:08x}", request.nbits)
        || current_job.blocktemplate.height != request.height
        || current_job.blocktemplate.previousblockhash != request.previous_hash
    {
        return Err(ApiError::ServiceUnavailable(
            "preparation and selected BCH tips differ".into(),
        ));
    }
    let share_chain_id = state
        .tracker_handle
        .share_chain_id()
        .ok_or_else(|| ApiError::ServiceUnavailable("share chain id unavailable".into()))?;
    let window = state
        .pplns_window
        .as_ref()
        .ok_or_else(|| ApiError::ServiceUnavailable("verified PPLNS window unavailable".into()))?;
    let previous_hash = request
        .previous_hash
        .parse()
        .map_err(|_| ApiError::BadRequest("invalid previous block hash".into()))?;
    let weights = match window
        .preparation_weights(
            anchor,
            request.nbits,
            previous_hash,
            commitment.share_version.version,
            &state.chain_store_handle,
        )
        .await?
    {
        Some(weights) => weights,
        None => Arc::new(
            paying_share_alone_weights(
                &commitment.miner_bitcoin_address,
                commitment.donation_address.as_ref(),
                commitment.donation,
                commitment.fee_address.as_ref(),
                commitment.fee,
            )
            .map_err(|error| ApiError::BadRequest(error.into()))?,
        ),
    };
    let script_head = hex::decode(&request.script_head)
        .map_err(|_| ApiError::BadRequest("invalid script head".into()))?;
    let descriptor = BchCoinbase {
        prefix: declared_coinbase_prefix(
            &script_head,
            &request.operator_name,
            &request.node_subversion,
            share_chain_id,
        )
        .map_err(ApiError::BadRequest)?,
        merge_mining: request.auxiliary,
    };
    let prepared = prepare_coinbase(
        &token,
        commitment,
        &weights,
        request.coinbase_value,
        request.height,
        descriptor,
    )
    .map_err(ApiError::BadRequest)?;
    Ok(Json(PrepareResponse {
        version: 2,
        token_hash: hex::encode(prepared.token_hash),
        anchor: anchor.to_string(),
        height: request.height,
        coinbase_value: request.coinbase_value,
        script_prefix: hex::encode(prepared.script_prefix()),
        coinbase_prefix: hex::encode(prepared.prefix),
        coinbase_suffix: hex::encode(prepared.suffix),
        extranonce_size: 12,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::node_status::NodeWatch;
    use crate::api::server::{AppConfig, MinerTerms};
    use crate::api::store_read::{MAX_CONCURRENT_STORE_READS, STORE_READ_WAIT, StoreReadLimit};
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use bitcoin::CompactTarget;
    use p2poolv2_lib::accounting::payout::sharechain_pplns::pplns_window::ChainDepths;
    use p2poolv2_lib::accounting::stats::metrics;
    use p2poolv2_lib::address::bch_share::BchShareNetwork;
    use p2poolv2_lib::monitoring_events::create_monitoring_event_channel;
    use p2poolv2_lib::node::actor::NodeHandle;
    use p2poolv2_lib::shares::chain::chain_store_handle::ChainStoreHandle;
    use p2poolv2_lib::store::Store;
    use p2poolv2_lib::store::writer::{StoreHandle, StoreWriter, write_channel};
    use p2poolv2_lib::stratum::work::tracker::start_tracker_actor;
    use p2poolv2_lib::test_utils::TestShareBlockBuilder;

    #[tokio::test]
    async fn prepare_returns_503_when_deep_split_stopped() {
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
        let chain_store_handle = ChainStoreHandle::new(
            StoreHandle::new(store_arc, write_tx),
            bitcoin::Network::Testnet,
        );
        let g = TestShareBlockBuilder::new()
            .time(base_time)
            .bits(unit)
            .nonce(0xd50a_0000)
            .build();
        let a1 = TestShareBlockBuilder::new()
            .prev_share_blockhash(g.block_hash().to_string())
            .time(base_time + 10)
            .bits(unit)
            .nonce(0xd50a_0001)
            .build();
        let a2 = TestShareBlockBuilder::new()
            .prev_share_blockhash(a1.block_hash().to_string())
            .time(base_time + 20)
            .bits(unit)
            .nonce(0xd50a_0002)
            .build();
        let a3 = TestShareBlockBuilder::new()
            .prev_share_blockhash(a2.block_hash().to_string())
            .time(base_time + 30)
            .bits(unit)
            .nonce(0xd50a_0003)
            .build();
        let a4 = TestShareBlockBuilder::new()
            .prev_share_blockhash(a3.block_hash().to_string())
            .time(base_time + 40)
            .bits(unit)
            .nonce(0xd50a_0004)
            .build();
        let b1 = TestShareBlockBuilder::new()
            .prev_share_blockhash(g.block_hash().to_string())
            .time(base_time + 11)
            .bits(unit)
            .nonce(0xd50a_0101)
            .build();
        let b2 = TestShareBlockBuilder::new()
            .prev_share_blockhash(b1.block_hash().to_string())
            .time(base_time + 21)
            .bits(unit)
            .nonce(0xd50a_0102)
            .build();
        let b3 = TestShareBlockBuilder::new()
            .prev_share_blockhash(b2.block_hash().to_string())
            .time(base_time + 31)
            .bits(unit)
            .nonce(0xd50a_0103)
            .build();
        chain_store_handle.init_or_setup_genesis(g).await.unwrap();
        chain_store_handle.organise_header(a1.header).await.unwrap();
        chain_store_handle.organise_header(a2.header).await.unwrap();
        chain_store_handle.organise_header(a3.header).await.unwrap();
        chain_store_handle.organise_header(b1.header).await.unwrap();
        chain_store_handle.organise_header(b2.header).await.unwrap();
        chain_store_handle.organise_header(b3.header).await.unwrap();
        chain_store_handle.organise_header(a4.header).await.unwrap();
        assert!(chain_store_handle.is_deep_split_stopped());

        let metrics_temp = tempfile::tempdir().unwrap();
        let metrics_handle =
            metrics::start_metrics(metrics_temp.path().to_str().unwrap().to_string())
                .await
                .unwrap();
        let state = Arc::new(AppState {
            app_config: AppConfig {
                network: bitcoin::Network::Testnet,
                cash_network: Some(BchShareNetwork::Chipnet),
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
        let request = PrepareRequest {
            version: 2,
            token: String::new(),
            payout: String::new(),
            share_owner: String::new(),
            height: 1,
            nbits: 0,
            previous_hash: String::new(),
            coinbase_value: 0,
            script_head: String::new(),
            operator_name: String::new(),
            node_subversion: String::new(),
            auxiliary: MergeMiningCommitment::EMPTY,
        };
        let result = prepare(State(state), Json(request)).await;
        let Err(error) = result else {
            panic!("expected ServiceUnavailable error");
        };
        let response = error.into_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }
}
