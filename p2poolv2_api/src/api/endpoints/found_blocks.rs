// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::api::dashboard::unix_now;
use crate::api::error::ApiError;
use crate::api::server::AppState;
use crate::api::store_read::run_store_read_json;
use axum::{
    Json,
    extract::{Query, State},
    response::{IntoResponse, Response},
};
use bitcoin::BlockHash;
use p2poolv2_lib::address::bch_share::BchShareNetwork;
use p2poolv2_lib::address_display::payout_address_string;
use p2poolv2_lib::shares::chain::chain_store_handle::ChainStoreHandle;
use p2poolv2_lib::store::found_block::{
    EffortSnapshot, FoundBlock, FoundBlockChartPoint, FoundBlockSummary, FoundBlockTagCount,
};
use serde::{Deserialize, Serialize};
use std::str::FromStr;
use std::sync::Arc;

/// Maximum number of found blocks that can be requested in a single query.
const MAX_NUM_FOUND_BLOCKS_IN_RESPONSE: u32 = 100;

/// Default number of found blocks in a summary page.
const DEFAULT_SUMMARY_NUM: u32 = 5;

/// Longest summary window: one year.
const MAX_SUMMARY_WINDOW_SECS: u64 = 365 * 24 * 60 * 60;

/// Maximum number of share hashes accepted by `/found_block_shares`.
const MAX_FOUND_BLOCK_SHARE_HASHES: usize = 100;

/// Maximum raw `hashes` query length in bytes. Allows whitespace around commas
/// for a full batch of 100 64-character hashes while bounding request parsing.
const MAX_FOUND_BLOCK_SHARES_QUERY_LENGTH: usize = 8 * 1024;

/// Query parameters for the /found_blocks endpoint.
#[derive(Deserialize)]
pub struct FoundBlocksQuery {
    /// Number of most recent found blocks to return. Without it, every
    /// found block is returned.
    pub num: Option<u32>,
}

/// Query parameters for the /found_blocks/summary endpoint.
#[derive(Deserialize)]
pub struct FoundBlockSummaryQuery {
    /// Number of rows to return, newest first.
    pub num: Option<u32>,
    /// Number of newest rows to skip.
    pub offset: Option<u32>,
    /// Seconds around now for the chart points and tag counts. Without it,
    /// `window` is omitted from the response.
    pub window: Option<u64>,
}

/// Query parameters for the /found_block endpoint.
#[derive(Deserialize)]
pub struct FoundBlockQuery {
    /// Bitcoin block hash of the find.
    pub hash: Option<String>,
}

/// Query parameters for the /found_block_shares endpoint.
#[derive(Deserialize)]
pub struct FoundBlockSharesQuery {
    /// Comma-separated share block hashes to test for accepted finds.
    pub hashes: Option<String>,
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
        let effort = effective_effort(block, chain_store_handle);
        Self::with_effort(block, cash_network, effort)
    }

    /// Build one response row with an effort snapshot already resolved
    /// against the chain store.
    fn with_effort(
        block: &FoundBlock,
        cash_network: Option<BchShareNetwork>,
        effort: Option<EffortSnapshot>,
    ) -> Self {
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

/// The effort snapshot a row or average uses: the kept work and the chain
/// difficulty in force at the block's height, falling back to the snapshot's
/// own difficulty where the chain cannot be determined.
fn effective_effort(
    block: &FoundBlock,
    chain_store_handle: &ChainStoreHandle,
) -> Option<EffortSnapshot> {
    let snapshot = block.effort?;
    let inputs = chain_store_handle.effort_inputs(block);
    Some(EffortSnapshot {
        work: snapshot.work,
        network_difficulty: inputs.chain_difficulty.or(snapshot.network_difficulty),
    })
}

/// One find's effort as a ratio: its work over its positive network
/// difficulty, or `None` when it predates effort snapshots or has no
/// positive difficulty to divide by.
fn effort_ratio(effort: Option<&EffortSnapshot>) -> Option<f64> {
    let effort = effort?;
    if !effort.work.is_finite() {
        return None;
    }
    let difficulty = effort
        .network_difficulty
        .filter(|difficulty| difficulty.is_finite() && *difficulty > 0.0)?;
    let ratio = effort.work / difficulty;
    ratio.is_finite().then_some(ratio)
}

/// The mean of the per-block efforts among `efforts`, skipping finds
/// without a snapshot or positive difficulty.
fn effort_average(efforts: &[Option<EffortSnapshot>]) -> Option<f64> {
    let (total, count) = efforts
        .iter()
        .filter_map(|effort| effort_ratio(effort.as_ref()))
        .fold((0.0, 0usize), |(total, count), ratio| {
            (total + ratio, count + 1)
        });
    (count > 0).then(|| total / count as f64)
}

/// The Blocks headings' effort averages over the newest 10, 50 and 100
/// finds and over every find.
#[derive(Serialize, Debug, PartialEq)]
pub struct EffortAverages {
    pub newest_10: Option<f64>,
    pub newest_50: Option<f64>,
    pub newest_100: Option<f64>,
    pub all: Option<f64>,
}

/// The window data of a found-block summary.
#[derive(Serialize, Debug, PartialEq)]
pub struct FoundBlockSummaryWindow {
    pub seconds: u64,
    pub chart_blocks: Vec<FoundBlockChartPoint>,
    pub tag_counts: Vec<FoundBlockTagCount>,
}

/// `/found_blocks/summary`: one page of found blocks plus the averages and
/// optional window aggregates the dashboards show.
#[derive(Serialize, Debug, PartialEq)]
pub struct FoundBlockSummaryResponse {
    pub total: usize,
    pub blocks: Vec<FoundBlockResponse>,
    pub effort_averages: EffortAverages,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window: Option<FoundBlockSummaryWindow>,
}

/// Reads the coinbase tag each response row's share body carries, straight
/// from the chain store: one lookup per row, no cache, so a tag that arrives
/// with a body synced later shows on the next request. Each lookup reads the
/// stored bitcoin coinbase alone, not the whole share body, so a request
/// costs one coinbase read per row. A `share_blockhash` that does not parse
/// back (the response carries it as display text), or a store read that
/// fails, leaves the tag `None`, the same answer a pruned body gives, rather
/// than failing the whole list.
fn attach_coinbase_tag(block: &mut FoundBlockResponse, chain_store_handle: &ChainStoreHandle) {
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

fn attach_coinbase_tags(
    response: &mut [FoundBlockResponse],
    chain_store_handle: &ChainStoreHandle,
) {
    for block in response.iter_mut() {
        attach_coinbase_tag(block, chain_store_handle);
    }
}

/// Returns the bitcoin blocks found by the pool, newest first: the data
/// `/metrics` exposes for the newest ones as `found_block_time_seconds`, as
/// JSON, plus each find's coinbase tag read from its stored share body
/// (`coinbase_tag`, `null` once that body was pruned).
///
/// With `num`, only the `num` most recent blocks are read from the store,
/// so the cost of a request stays bounded as the list grows. Without it,
/// every found block is returned: the TUI and older callers still read
/// the whole list, while the WASM dashboard uses /found_blocks/summary,
/// /found_block and /found_block_shares.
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

/// Returns one page of the currently accepted found blocks with the
/// effort averages and optional window chart points and tag counts the
/// dashboards need, without sending the full found-block history.
///
/// `num` defaults to 5 and must be 1..=100; `offset` defaults to 0.
/// `window` is seconds before now and must be 1..=a year; invalid values
/// answer 400.
///
/// Reads the store on a blocking thread and answers 503 when the API
/// is at its store read limit.
pub(crate) async fn found_blocks_summary(
    State(state): State<Arc<AppState>>,
    Query(query): Query<FoundBlockSummaryQuery>,
) -> Result<Response, ApiError> {
    let num = query.num.unwrap_or(DEFAULT_SUMMARY_NUM);
    if !(1..=MAX_NUM_FOUND_BLOCKS_IN_RESPONSE).contains(&num) {
        return Err(ApiError::BadRequest(format!(
            "num must be between 1 and {MAX_NUM_FOUND_BLOCKS_IN_RESPONSE}, got {num}"
        )));
    }
    let offset = query.offset.unwrap_or(0);
    let window_seconds = query.window;
    if let Some(window) = window_seconds
        && !(1..=MAX_SUMMARY_WINDOW_SECS).contains(&window)
    {
        return Err(ApiError::BadRequest(format!(
            "window must be between 1 and {MAX_SUMMARY_WINDOW_SECS} seconds, got {window}"
        )));
    }
    let chain_store_handle = state.chain_store_handle.clone();
    let cash_network = state.app_config.cash_network;
    let now = unix_now();
    run_store_read_json(&state.store_reads, move || {
        let summary = chain_store_handle
            .get_found_block_summary(window_seconds, now)
            .map_err(|error| {
                ApiError::ServerError(format!("Failed to read found blocks: {error}"))
            })?;
        Ok(build_found_block_summary(
            summary,
            window_seconds,
            num,
            offset,
            cash_network,
            &chain_store_handle,
        ))
    })
    .await
}

fn build_found_block_summary(
    summary: FoundBlockSummary,
    window_seconds: Option<u64>,
    num: u32,
    offset: u32,
    cash_network: Option<BchShareNetwork>,
    chain_store_handle: &ChainStoreHandle,
) -> FoundBlockSummaryResponse {
    let efforts: Vec<Option<EffortSnapshot>> = summary
        .blocks
        .iter()
        .map(|block| effective_effort(block, chain_store_handle))
        .collect();
    let effort_averages = EffortAverages {
        newest_10: effort_average(&efforts[..efforts.len().min(10)]),
        newest_50: effort_average(&efforts[..efforts.len().min(50)]),
        newest_100: effort_average(&efforts[..efforts.len().min(100)]),
        all: effort_average(&efforts),
    };
    let start = (offset as usize).min(summary.blocks.len());
    let end = start.saturating_add(num as usize).min(summary.blocks.len());
    let mut blocks: Vec<FoundBlockResponse> = summary.blocks[start..end]
        .iter()
        .zip(&efforts[start..end])
        .map(|(block, effort)| FoundBlockResponse::with_effort(block, cash_network, *effort))
        .collect();
    attach_coinbase_tags(&mut blocks, chain_store_handle);
    let window = window_seconds.map(|seconds| FoundBlockSummaryWindow {
        seconds,
        chart_blocks: summary.chart_blocks,
        tag_counts: summary.tag_counts,
    });
    FoundBlockSummaryResponse {
        total: summary.total,
        blocks,
        effort_averages,
        window,
    }
}

/// Returns the accepted found block with `hash` (a Bitcoin block hash), if
/// any, in the same row form as `/found_blocks`. An invalid hash answers 400
/// and a block not found in the accepted set answers 404.
///
/// Reads the store on a blocking thread and answers 503 when the API
/// is at its store read limit.
pub(crate) async fn found_block(
    State(state): State<Arc<AppState>>,
    Query(query): Query<FoundBlockQuery>,
) -> Result<Response, ApiError> {
    let hash_string = query
        .hash
        .ok_or_else(|| ApiError::BadRequest("hash is required".to_string()))?;
    let bitcoin_blockhash = BlockHash::from_str(&hash_string).map_err(|error| {
        ApiError::BadRequest(format!("Invalid blockhash '{hash_string}': {error}"))
    })?;
    let chain_store_handle = state.chain_store_handle.clone();
    let cash_network = state.app_config.cash_network;
    run_store_read_json(&state.store_reads, move || {
        let block = chain_store_handle
            .get_accepted_found_block_by_blockhash(&bitcoin_blockhash)
            .map_err(|error| ApiError::ServerError(format!("Failed to read found block: {error}")))?
            .ok_or_else(|| {
                ApiError::NotFound(format!(
                    "Found block not found for blockhash {bitcoin_blockhash}"
                ))
            })?;
        let mut response = FoundBlockResponse::new(&block, cash_network, &chain_store_handle);
        attach_coinbase_tag(&mut response, &chain_store_handle);
        Ok(response)
    })
    .await
}

/// Returns the subset of comma-separated `hashes` whose shares carry a
/// Bitcoin Cash block BCHN accepted and still has in its best chain, in
/// input order. Missing, orphaned and unknown shares are left out.
///
/// An empty `hashes` answers an empty list. Malformed hashes, more than
/// 100 hashes and oversized query values answer 400.
///
/// Reads the store on a blocking thread and answers 503 when the API
/// is at its store read limit.
pub(crate) async fn found_block_shares(
    State(state): State<Arc<AppState>>,
    Query(query): Query<FoundBlockSharesQuery>,
) -> Result<Response, ApiError> {
    let share_hashes = parse_found_block_share_hashes(query.hashes.as_deref())?;
    if share_hashes.is_empty() {
        return Ok(Json(Vec::<String>::new()).into_response());
    }
    let chain_store_handle = state.chain_store_handle.clone();
    run_store_read_json(&state.store_reads, move || {
        let accepted = chain_store_handle
            .get_accepted_found_block_share_hashes(&share_hashes)
            .map_err(|error| {
                ApiError::ServerError(format!("Failed to read found block share hashes: {error}"))
            })?;
        Ok(accepted
            .into_iter()
            .map(|hash| hash.to_string())
            .collect::<Vec<String>>())
    })
    .await
}

fn parse_found_block_share_hashes(hashes: Option<&str>) -> Result<Vec<BlockHash>, ApiError> {
    let Some(raw) = hashes.map(str::trim).filter(|raw| !raw.is_empty()) else {
        return Ok(Vec::new());
    };
    if raw.len() > MAX_FOUND_BLOCK_SHARES_QUERY_LENGTH {
        return Err(ApiError::BadRequest(format!(
            "hashes query exceeds {MAX_FOUND_BLOCK_SHARES_QUERY_LENGTH} bytes"
        )));
    }
    let mut parsed = Vec::with_capacity((raw.len() / 65 + 1).min(MAX_FOUND_BLOCK_SHARE_HASHES));
    for hash_string in raw.split(',') {
        if parsed.len() == MAX_FOUND_BLOCK_SHARE_HASHES {
            return Err(ApiError::BadRequest(format!(
                "hashes must contain at most {MAX_FOUND_BLOCK_SHARE_HASHES} block hashes"
            )));
        }
        let hash_string = hash_string.trim();
        if hash_string.is_empty() {
            return Err(ApiError::BadRequest(
                "Invalid empty blockhash in hashes".to_string(),
            ));
        }
        let blockhash = BlockHash::from_str(hash_string).map_err(|error| {
            ApiError::BadRequest(format!("Invalid blockhash '{hash_string}': {error}"))
        })?;
        parsed.push(blockhash);
    }
    Ok(parsed)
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

    #[test]
    fn effort_ratio_requires_a_snapshot_and_positive_difficulty() {
        assert_eq!(effort_ratio(None), None);
        assert_eq!(
            effort_ratio(Some(&EffortSnapshot {
                work: 460.5,
                network_difficulty: None,
            })),
            None
        );
        assert_eq!(
            effort_ratio(Some(&EffortSnapshot {
                work: 460.5,
                network_difficulty: Some(0.0),
            })),
            None
        );
        assert_eq!(
            effort_ratio(Some(&EffortSnapshot {
                work: 460.5,
                network_difficulty: Some(-1.0),
            })),
            None
        );
        assert_eq!(
            effort_ratio(Some(&EffortSnapshot {
                work: f64::NAN,
                network_difficulty: Some(447_000.0),
            })),
            None
        );
        assert_eq!(
            effort_ratio(Some(&EffortSnapshot {
                work: f64::INFINITY,
                network_difficulty: Some(447_000.0),
            })),
            None
        );
        assert_eq!(
            effort_ratio(Some(&EffortSnapshot {
                work: 460.5,
                network_difficulty: Some(f64::NAN),
            })),
            None
        );
        assert_eq!(
            effort_ratio(Some(&EffortSnapshot {
                work: 460.5,
                network_difficulty: Some(f64::INFINITY),
            })),
            None
        );
        assert_eq!(
            effort_ratio(Some(&EffortSnapshot {
                work: 460.5,
                network_difficulty: Some(447_000.0),
            })),
            Some(460.5 / 447_000.0)
        );
    }

    #[test]
    fn effort_average_skips_missing_and_non_positive_difficulty() {
        let efforts = vec![
            Some(EffortSnapshot {
                work: 100.0,
                network_difficulty: Some(10.0),
            }),
            None,
            Some(EffortSnapshot {
                work: 500.0,
                network_difficulty: Some(0.0),
            }),
            Some(EffortSnapshot {
                work: 30.0,
                network_difficulty: Some(10.0),
            }),
        ];

        assert_eq!(effort_average(&efforts), Some(6.5));
        assert_eq!(effort_average(&[]), None);
        assert_eq!(
            effort_average(&[
                None,
                Some(EffortSnapshot {
                    work: 1.0,
                    network_difficulty: None,
                })
            ]),
            None
        );
    }

    #[test]
    fn parse_found_block_share_hashes_returns_empty_for_missing_and_blank_values() {
        assert_eq!(parse_found_block_share_hashes(None).unwrap(), vec![]);
        assert_eq!(parse_found_block_share_hashes(Some("")).unwrap(), vec![]);
        assert_eq!(parse_found_block_share_hashes(Some("   ")).unwrap(), vec![]);
    }

    #[test]
    fn parse_found_block_share_hashes_trims_and_keeps_input_order() {
        let first = "aa".repeat(32);
        let second = "bb".repeat(32);
        let raw = format!(" {first} , {second} ");
        let parsed = parse_found_block_share_hashes(Some(&raw)).unwrap();

        assert_eq!(
            parsed,
            vec![
                first.parse::<BlockHash>().unwrap(),
                second.parse::<BlockHash>().unwrap(),
            ]
        );
    }

    #[test]
    fn parse_found_block_share_hashes_rejects_empty_segments_and_malformed_hashes() {
        let valid = "aa".repeat(32);
        let empty_segment = format!("{valid},");
        let error = parse_found_block_share_hashes(Some(&empty_segment)).unwrap_err();
        assert!(
            matches!(error, ApiError::BadRequest(message) if message == "Invalid empty blockhash in hashes")
        );

        let error = parse_found_block_share_hashes(Some("nothex")).unwrap_err();
        assert!(
            matches!(error, ApiError::BadRequest(message) if message.contains("Invalid blockhash 'nothex'"))
        );
    }

    #[test]
    fn parse_found_block_share_hashes_rejects_more_than_one_hundred_hashes() {
        let hash = "aa".repeat(32);
        let raw = format!("{hash}{}", format!(",{hash}").repeat(100));

        let error = parse_found_block_share_hashes(Some(&raw)).unwrap_err();

        assert!(matches!(error, ApiError::BadRequest(message) if message.contains("at most 100")));
    }

    #[test]
    fn parse_found_block_share_hashes_accepts_one_hundred_hashes_including_whitespace() {
        let hash = "aa".repeat(32);
        let bare = format!("{hash}{}", format!(",{hash}").repeat(99));
        let spaced = format!("{hash}{}", format!(", {hash}").repeat(99));

        assert_eq!(
            parse_found_block_share_hashes(Some(&bare)).unwrap().len(),
            100
        );
        assert_eq!(
            parse_found_block_share_hashes(Some(&spaced)).unwrap().len(),
            100
        );
    }

    #[test]
    fn parse_found_block_share_hashes_rejects_oversized_query() {
        let oversized = "a".repeat(MAX_FOUND_BLOCK_SHARES_QUERY_LENGTH + 1);

        let error = parse_found_block_share_hashes(Some(&oversized)).unwrap_err();

        assert!(
            matches!(error, ApiError::BadRequest(message) if message.contains("exceeds") && message.contains("bytes"))
        );
    }
}
