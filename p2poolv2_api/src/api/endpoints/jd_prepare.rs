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
