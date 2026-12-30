// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `/kpi`: the overview's KPI tiles in one small JSON response.
//!
//! Fixed-size scalars only, so the WASM dashboard can poll it instead of
//! fetching the hashrate history, miner list, chain info and found-block
//! summary just to fill five cards. The values are resolved with the same
//! fallbacks the dashboard uses, so the tiles read the same.

use crate::api::dashboard::history::{self, HashrateHistory, Sample};
use crate::api::dashboard::{hashrate_or_sample, online_counts_from_metrics};
use crate::api::endpoints::hashrate::current_hashrate_point;
use crate::api::error::ApiError;
use crate::api::server::AppState;
use crate::api::store_read::run_store_read;
use axum::{Json, Router, extract::State, routing::get};
use p2poolv2_lib::accounting::stats::metrics::SUBMISSION_WINDOW_SECS;
use serde::Serialize;
use std::sync::Arc;

/// This node's hashrate and how the browser ages a sampled value.
#[derive(Serialize, Debug, PartialEq)]
pub struct LocalHashrateKpi {
    /// The newest sample's local rate, or the live window read before the
    /// first sample. When samples exist but none has a local rate, `null`.
    pub value: Option<f64>,
    /// Unix time of the sample `value` came from; `null` when read live
    /// before the first sample.
    pub sample_time: Option<u64>,
    /// Seconds after `sample_time` the value stops standing in for a live
    /// rate.
    pub window_secs: u64,
}

#[derive(Serialize, Debug, PartialEq)]
pub struct HashrateKpi {
    /// Current pool rate, else the newest sample that has one.
    pub pool_hashrate: Option<f64>,
    pub local_hashrate: LocalHashrateKpi,
    /// Current network rate, else the newest sample that has one.
    pub network_hashrate: Option<f64>,
    pub share_difficulty: Option<f64>,
    pub work_since_last_block: Option<f64>,
    /// The live tracker difficulty, else the difficulty implied by the
    /// displayed network rate. Used for the block effort.
    pub network_difficulty: Option<f64>,
    /// The difficulty implied by the displayed network rate, used for the
    /// network card.
    pub network_difficulty_from_hashrate: Option<f64>,
    /// Seconds between Bitcoin Cash blocks now, as `/hashrate` reports it.
    /// The blocks chart's distribution scales its window with it.
    pub block_interval_secs: f64,
}

#[derive(Serialize, Debug, PartialEq)]
pub struct MinersKpi {
    pub miners_online: usize,
    pub workers_online: usize,
    pub accepted_shares_total: u64,
    pub rejected_shares_total: u64,
}

#[derive(Serialize, Debug, PartialEq)]
pub struct ChainKpi {
    pub tip_height: Option<u32>,
}

#[derive(Serialize, Debug, PartialEq)]
pub struct BlocksKpi {
    pub total: usize,
    pub last_bitcoin_time: Option<u32>,
}

#[derive(Serialize, Debug, PartialEq)]
pub struct KpiResponse {
    pub hashrate: HashrateKpi,
    pub miners: MinersKpi,
    pub chain: ChainKpi,
    pub blocks: BlocksKpi,
}

struct KpiState {
    app: Arc<AppState>,
    history: Arc<HashrateHistory>,
}

pub(crate) fn router(app: Arc<AppState>, history: Arc<HashrateHistory>) -> Router<Arc<AppState>> {
    Router::new()
        .route("/kpi", get(kpi))
        .with_state(Arc::new(KpiState { app, history }))
}

/// The local rate and the sample time the browser ages it against. With
/// samples, the newest one carrying a local value; without them, the live
/// window read from the metrics actor.
fn local_hashrate_kpi(samples: &[Sample], live: Option<f64>) -> LocalHashrateKpi {
    if samples.is_empty() {
        return LocalHashrateKpi {
            value: live,
            sample_time: None,
            window_secs: SUBMISSION_WINDOW_SECS,
        };
    }
    let newest = samples
        .iter()
        .rev()
        .find_map(|sample| sample.local.map(|value| (value, sample.time)));
    LocalHashrateKpi {
        value: newest.map(|(value, _)| value),
        sample_time: newest.map(|(_, time)| time),
        window_secs: SUBMISSION_WINDOW_SECS,
    }
}

/// GET /kpi: the overview KPI tiles as fixed-size scalars.
async fn kpi(State(state): State<Arc<KpiState>>) -> Result<Json<KpiResponse>, ApiError> {
    let app = &state.app;
    let samples = state.history.samples();
    let now = history::unix_now();
    let block_interval = history::block_interval_seconds(app);
    let metrics = app.metrics_handle.get_metrics().await;
    let current = current_hashrate_point(app, &samples, &metrics, now, block_interval).await?;

    let pool_hashrate = hashrate_or_sample(current.pool_hashrate, &samples, |sample| sample.pool);
    let network_hashrate =
        hashrate_or_sample(current.network_hashrate, &samples, |sample| sample.network);
    let network_difficulty_from_hashrate = network_hashrate
        .map(|rate| history::difficulty_from_network_hashrate(rate, block_interval));
    let network_difficulty = app
        .tracker_handle
        .get_network_difficulty()
        .or(network_difficulty_from_hashrate);
    let local_hashrate = local_hashrate_kpi(&samples, current.local_hashrate);

    let (miners_online, workers_online) = online_counts_from_metrics(&metrics);
    let miners = MinersKpi {
        miners_online,
        workers_online,
        accepted_shares_total: metrics.accepted_total,
        rejected_shares_total: metrics.rejected_total,
    };

    let chain_store_handle = app.chain_store_handle.clone();
    let (chain, blocks) = run_store_read(&app.store_reads, move || {
        let tip_height = chain_store_handle
            .get_tip_height()
            .map_err(|error| ApiError::ServerError(format!("Failed to get tip height: {error}")))?;
        let latest = chain_store_handle
            .get_latest_found_blocks(1, usize::MAX)
            .map_err(|error| {
                ApiError::ServerError(format!("Failed to read found blocks: {error}"))
            })?;
        Ok((
            ChainKpi { tip_height },
            BlocksKpi {
                total: latest.counted,
                last_bitcoin_time: latest.found_blocks.first().map(|block| block.bitcoin_time),
            },
        ))
    })
    .await?;

    Ok(Json(KpiResponse {
        hashrate: HashrateKpi {
            pool_hashrate,
            local_hashrate,
            network_hashrate,
            share_difficulty: app.tracker_handle.get_pool_difficulty(),
            work_since_last_block: Some(metrics.work_since_last_block),
            network_difficulty,
            network_difficulty_from_hashrate,
            block_interval_secs: block_interval,
        },
        miners,
        chain,
        blocks,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(time: u64, local: Option<f64>) -> Sample {
        Sample {
            time,
            pool: Some(1.0),
            local,
            network: Some(2.0),
            miners: Some(1),
            workers: Some(2),
        }
    }

    #[test]
    fn local_hashrate_kpi_reads_live_before_the_first_sample() {
        let kpi = local_hashrate_kpi(&[], Some(7.5));
        assert_eq!(kpi.value, Some(7.5));
        assert_eq!(kpi.sample_time, None);
        assert_eq!(kpi.window_secs, SUBMISSION_WINDOW_SECS);
    }

    #[test]
    fn local_hashrate_kpi_uses_the_newest_sample_with_a_local_value() {
        let samples = [
            sample(60, Some(3.0)),
            sample(120, None),
            sample(180, Some(5.0)),
            sample(240, None),
        ];
        let kpi = local_hashrate_kpi(&samples, None);
        assert_eq!(kpi.value, Some(5.0));
        assert_eq!(kpi.sample_time, Some(180));
        assert_eq!(kpi.window_secs, SUBMISSION_WINDOW_SECS);
    }

    #[test]
    fn local_hashrate_kpi_is_unknown_when_no_sample_has_a_local_value() {
        let samples = [sample(60, None), sample(120, None)];
        let kpi = local_hashrate_kpi(&samples, Some(9.0));
        assert_eq!(kpi.value, None);
        assert_eq!(kpi.sample_time, None);
        assert_eq!(kpi.window_secs, SUBMISSION_WINDOW_SECS);
    }
}
