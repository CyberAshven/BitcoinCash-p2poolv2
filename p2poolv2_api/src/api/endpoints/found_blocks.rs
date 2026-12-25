// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::api::error::ApiError;
use crate::api::server::AppState;
use crate::api::store_read::run_store_read_json;
use axum::{
    extract::{Query, State},
    response::Response,
};
use bitcoin::BlockHash;
use p2poolv2_lib::address::bch_share::BchShareNetwork;
use p2poolv2_lib::address_display::payout_address_string;
use p2poolv2_lib::shares::chain::chain_store_handle::ChainStoreHandle;
use p2poolv2_lib::store::found_block::{EffortSnapshot, FoundBlock};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// Maximum number of found blocks that can be requested in a single query.
const MAX_NUM_FOUND_BLOCKS_IN_RESPONSE: u32 = 100;

/// Query parameters for the /found_blocks endpoint.
#[derive(Deserialize)]
pub struct FoundBlocksQuery {
    /// Number of most recent found blocks to return. Without it, every
    /// found block is returned.
    pub num: Option<u32>,
}

/// A bitcoin block found by the pool, as JSON.
#[derive(Serialize, Debug, PartialEq)]
pub struct FoundBlockResponse {
    pub bitcoin_height: u64,
    pub bitcoin_blockhash: String,
    pub share_blockhash: String,
    pub bitcoin_time: u32,
    pub miner_bitcoin_address: String,
    /// The work since the previous find over the network difficulty the
    /// chain required at this block's height, kept when it was accepted
    /// and re-derived from the store at read time. The denominator falls
    /// back to the block's own nBits where the chain cannot be
    /// determined, which on a test network that allows
    /// minimum-difficulty blocks can read far too high. Blocks accepted
    /// before snapshots were kept have no effort.
    pub effort: Option<EffortSnapshot>,
    /// The coinbase tag of the bitcoin block this find's share carries, its
    /// lines joined by ` | ` (`docs/stratum.md`, "The coinbase tag"), read
    /// live from the stored share body: it names whichever node on this
    /// sharechain built it. `None` (JSON `null`) when the body was pruned or
    /// the coinbase carries no tag.
    pub coinbase_tag: Option<String>,
}

impl FoundBlockResponse {
    /// The store keeps the payout address in Bitcoin's base58 spelling; on a
    /// Bitcoin Cash node it is shown as CashAddr, as everywhere else.
    ///
    /// `chain_store_handle` derives the effort denominator at read time
    /// (`ChainStoreHandle::effort_inputs`); nothing extra is stored on
    /// the block.
    fn new(
        block: &FoundBlock,
        cash_network: Option<BchShareNetwork>,
        chain_store_handle: &ChainStoreHandle,
    ) -> Self {
        let inputs = chain_store_handle.effort_inputs(block);
        let effort = block.effort.map(|snapshot| EffortSnapshot {
            work: snapshot.work,
            network_difficulty: inputs.chain_difficulty.or(snapshot.network_difficulty),
        });
        Self {
            bitcoin_height: block.bitcoin_height,
            bitcoin_blockhash: block.bitcoin_blockhash.to_string(),
            share_blockhash: block.share_blockhash.to_string(),
            bitcoin_time: block.bitcoin_time,
            miner_bitcoin_address: match block
                .miner_bitcoin_address
                .parse::<p2poolv2_lib::config::PayoutAddress>()
            {
                Ok(address) => payout_address_string(&address, cash_network),
                Err(_) => block.miner_bitcoin_address.clone(),
            },
            effort,
            // Filled in per response by `attach_coinbase_tags`, which reads
            // each share body from the chain store after `new`.
            coinbase_tag: None,
        }
    }
}

/// Reads the coinbase tag each response row's share body carries, straight
/// from the chain store: one lookup per row, no cache, so a tag that arrives
/// with a body synced later shows on the next request. Each lookup reads the
/// stored bitcoin coinbase alone, not the whole share body, so a request
/// costs one coinbase read per row. A `share_blockhash` that does not parse
/// back (the response carries it as display text), or a store read that
/// fails, leaves the tag `None`, the same answer a pruned body gives, rather
/// than failing the whole list.
fn attach_coinbase_tags(
    response: &mut [FoundBlockResponse],
    chain_store_handle: &ChainStoreHandle,
) {
    for block in response.iter_mut() {
        block.coinbase_tag = block
            .share_blockhash
            .parse::<BlockHash>()
            .ok()
            .and_then(|hash| {
                chain_store_handle
                    .get_share_coinbase_tag(&hash)
                    .ok()
                    .flatten()
            });
    }
}

/// Returns the bitcoin blocks found by the pool, newest first: the data
/// `/metrics` exposes for the newest ones as `found_block_time_seconds`, as
/// JSON, plus each find's coinbase tag read from its stored share body
/// (`coinbase_tag`, `null` once that body was pruned).
///
/// With `num`, only the `num` most recent blocks are read from the store,
/// so the cost of a request stays bounded as the list grows. Without it,
/// every found block is returned: the dashboards count, page and look up
/// blocks by hash in the whole list.
///
/// Reads the store on a blocking thread and answers 503 when the API
/// is at its store read limit.
pub(crate) async fn found_blocks(
    State(state): State<Arc<AppState>>,
    Query(query): Query<FoundBlocksQuery>,
) -> Result<Response, ApiError> {
    let chain_store_handle = state.chain_store_handle.clone();
    let cash_network = state.app_config.cash_network;
    let Some(num) = query.num else {
        return run_store_read_json(&state.store_reads, move || {
            let found_blocks = chain_store_handle.get_found_blocks().map_err(|error| {
                ApiError::ServerError(format!("Failed to read found blocks: {error}"))
            })?;
            Ok(newest_first(
                &found_blocks,
                cash_network,
                &chain_store_handle,
            ))
        })
        .await;
    };

    if !(1..=MAX_NUM_FOUND_BLOCKS_IN_RESPONSE).contains(&num) {
        return Err(ApiError::BadRequest(format!(
            "num must be between 1 and {MAX_NUM_FOUND_BLOCKS_IN_RESPONSE}, got {num}"
        )));
    }

    run_store_read_json(&state.store_reads, move || {
        // The response carries no total, so the walk stops at the last block
        // returned: the scan limit is `num` too.
        let latest_found_blocks = chain_store_handle
            .get_latest_found_blocks(num as usize, num as usize)
            .map_err(|error| {
                ApiError::ServerError(format!("Failed to read found blocks: {error}"))
            })?;
        Ok(newest_first(
            &latest_found_blocks.found_blocks,
            cash_network,
            &chain_store_handle,
        ))
    })
    .await
}

/// Returns the pool blocks BCHN accepted that a Bitcoin Cash reorganisation
/// later took out of its best chain, newest first, in the same form as
/// `/found_blocks`. `/metrics` exposes the newest ones as
/// `orphaned_block_time_seconds`.
/// A block BCHN reorganises back to moves back to `/found_blocks`.
pub(crate) async fn orphaned_blocks(
    State(state): State<Arc<AppState>>,
) -> Result<Response, ApiError> {
    let chain_store_handle = state.chain_store_handle.clone();
    let cash_network = state.app_config.cash_network;
    run_store_read_json(&state.store_reads, move || {
        let orphaned_blocks = chain_store_handle
            .get_orphaned_found_blocks()
            .map_err(|error| {
                ApiError::ServerError(format!("Failed to read orphaned blocks: {error}"))
            })?;
        Ok(newest_first(
            &orphaned_blocks,
            cash_network,
            &chain_store_handle,
        ))
    })
    .await
}

/// The response rows of `blocks`, highest bitcoin height first, each with its
/// coinbase tag.
fn newest_first(
    blocks: &[FoundBlock],
    cash_network: Option<BchShareNetwork>,
    chain_store_handle: &ChainStoreHandle,
) -> Vec<FoundBlockResponse> {
    let mut response: Vec<FoundBlockResponse> = blocks
        .iter()
        .map(|block| FoundBlockResponse::new(block, cash_network, chain_store_handle))
        .collect();
    response.sort_by_key(|block| std::cmp::Reverse(block.bitcoin_height));
    attach_coinbase_tags(&mut response, chain_store_handle);
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::store_read::{MAX_CONCURRENT_STORE_READS, STORE_READ_WAIT, StoreReadLimit};
    use crate::api::test_utils::response_json;

    use bitcoin::BlockHash;
    use p2poolv2_lib::accounting::stats::metrics;
    use p2poolv2_lib::monitoring_events::create_monitoring_event_channel;
    use p2poolv2_lib::node::actor::NodeHandle;
    use p2poolv2_lib::stratum::work::tracker::start_tracker_actor;
    use p2poolv2_lib::test_utils::{build_confirmed_test_chain, setup_test_chain_store_handle};

    use crate::api::server::AppConfig;

    /// `/found_blocks` carries the tag read from a find's stored share body.
    /// The test chain's coinbases carry a plain `P2Poolv2` signature.
    #[tokio::test]
    async fn found_blocks_carries_the_coinbase_tag_read_from_the_stored_body() {
        let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
        let blocks = build_confirmed_test_chain(&chain_store_handle, 4).await;
        let found = FoundBlock {
            bitcoin_height: 4,
            bitcoin_blockhash: "aa".repeat(32).parse::<BlockHash>().unwrap(),
            share_blockhash: blocks[3].block_hash(),
            bitcoin_time: 1_700_000_000,
            miner_bitcoin_address: "miner".to_string(),
            effort: None,
        };
        chain_store_handle
            .record_accepted_found_block(found)
            .await
            .unwrap();
        let metrics_temp = tempfile::tempdir().unwrap();
        let metrics_dir = metrics_temp.path().to_str().unwrap().to_string();
        let state = Arc::new(AppState {
            app_config: AppConfig {
                network: bitcoin::Network::Signet,
                cash_network: None,
                cors_allowed: false,
            },
            chain_store_handle,
            metrics_handle: metrics::start_metrics(metrics_dir).await.unwrap(),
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

        let response = found_blocks(State(state), Query(FoundBlocksQuery { num: None }))
            .await
            .unwrap();
        let response = response_json(response).await;

        assert_eq!(response.as_array().unwrap().len(), 1);
        assert_eq!(response[0]["coinbase_tag"], "P2Poolv2");
    }

    /// A pruned share body takes its tag with it: the header alone does not
    /// carry the coinbase the tag would be read from, so the row reports
    /// `null`.
    #[tokio::test]
    async fn found_blocks_reports_a_null_tag_for_a_pruned_share_body() {
        let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
        let blocks = build_confirmed_test_chain(&chain_store_handle, 4).await;
        let found = FoundBlock {
            bitcoin_height: 1,
            bitcoin_blockhash: "aa".repeat(32).parse::<BlockHash>().unwrap(),
            share_blockhash: blocks[1].block_hash(),
            bitcoin_time: 1_700_000_000,
            miner_bitcoin_address: "miner".to_string(),
            effort: None,
        };
        chain_store_handle
            .record_accepted_found_block(found)
            .await
            .unwrap();
        chain_store_handle.prune_block_bodies(1, 3).await.unwrap();
        let metrics_temp = tempfile::tempdir().unwrap();
        let metrics_dir = metrics_temp.path().to_str().unwrap().to_string();
        let state = Arc::new(AppState {
            app_config: AppConfig {
                network: bitcoin::Network::Signet,
                cash_network: None,
                cors_allowed: false,
            },
            chain_store_handle,
            metrics_handle: metrics::start_metrics(metrics_dir).await.unwrap(),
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

        let response = found_blocks(State(state), Query(FoundBlocksQuery { num: None }))
            .await
            .unwrap();
        let response = response_json(response).await;

        assert_eq!(response.as_array().unwrap().len(), 1);
        let row = response[0].as_object().unwrap();
        assert!(row["coinbase_tag"].is_null());
    }
}
