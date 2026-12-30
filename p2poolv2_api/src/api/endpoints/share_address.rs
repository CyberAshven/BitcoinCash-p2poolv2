// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Share-address onboarding helper: derives a Bitcoin Cash share-chain address
//! (`p2pool:q...`) and ready-to-copy Stratum settings from a self-custodied
//! P2PKH receiving address.

use crate::api::error::ApiError;
use crate::api::server::AppState;
use axum::Json;
use axum::extract::{Query, State};
use p2poolv2_lib::address::bch_share::{BchShareAddress, BchShareNetwork};
use p2poolv2_lib::config::{BitcoinCashNetwork, Chain, parse_payout_address};
use p2poolv2_lib::shares::bch_script::p2pkh_hash;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// Default worker name when the caller omits `worker`.
const DEFAULT_WORKER: &str = "rig1";
/// Longest accepted worker name.
const MAX_WORKER_LEN: usize = 64;

/// Warnings returned alongside every derived share-address configuration.
pub(crate) const SHARE_ADDRESS_WARNINGS: [&str; 2] = [
    "Use a receiving address from a wallet whose seed you control, never an exchange deposit address.",
    "Using a separate receiving address for p2p= keeps your payout key and share-signing key distinct (recommended for cold storage and future post-quantum setups); p2p=self is shorter for ASIC firmware that truncates long passwords but reuses the payout key hash.",
];

/// Query parameters for `GET /share_address`.
#[derive(Deserialize)]
pub struct ShareAddressQuery {
    /// Self-custodied P2PKH receiving CashAddr on this node's network.
    pub payout: Option<String>,
    /// Optional Stratum worker name (defaults to `rig1`).
    pub worker: Option<String>,
}

/// JSON response for `GET /share_address`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ShareAddressResponse {
    pub network: String,
    pub payout_address: String,
    pub share_address: String,
    pub stratum_user: String,
    pub stratum_password: String,
    pub stratum_password_short: &'static str,
    pub sv2_identity: String,
    pub sv2_identity_short: String,
    pub password_length: usize,
    pub warnings: Vec<&'static str>,
}

/// Validate and normalize an optional worker name.
pub(crate) fn normalize_worker(worker: Option<&str>) -> Result<String, ApiError> {
    let raw = worker.map(str::trim).unwrap_or("");
    if raw.is_empty() {
        return Ok(DEFAULT_WORKER.to_string());
    }
    if raw.len() > MAX_WORKER_LEN {
        return Err(ApiError::BadRequest(format!(
            "worker must be at most {MAX_WORKER_LEN} characters"
        )));
    }
    if raw
        .chars()
        .any(|ch| ch.is_control() || ch.is_whitespace() || ch == ',' || ch == ';')
    {
        return Err(ApiError::BadRequest(
            "worker must not contain spaces, control characters, commas, or semicolons".to_string(),
        ));
    }
    Ok(raw.to_string())
}

/// Derive a BCH share-chain address and Stratum login strings for `payout`.
pub(crate) fn build_share_address_response(
    share_network: BchShareNetwork,
    payout: &str,
    worker: Option<&str>,
) -> Result<ShareAddressResponse, ApiError> {
    let payout = payout.trim();
    if payout.is_empty() {
        return Err(ApiError::BadRequest("payout is required".to_string()));
    }
    let worker = normalize_worker(worker)?;
    let cash_network = BitcoinCashNetwork::from_share_network(share_network);
    let parsed = parse_payout_address(
        payout,
        Chain::BitcoinCash,
        cash_network.legacy_network(),
        Some(cash_network),
    )
    .map_err(|error| {
        ApiError::BadRequest(format!(
            "A BCH share address requires a P2PKH (q...) receiving address from a wallet you control on {}: {}",
            cash_network.name(),
            error.message
        ))
    })?;
    let hash = p2pkh_hash(parsed.as_script().as_bytes())
        .copied()
        .ok_or_else(|| {
            ApiError::BadRequest(format!(
                "A BCH share address requires a P2PKH (q...) receiving address from a wallet you control on {}.",
                cash_network.name()
            ))
        })?;
    let payout_address = parsed
        .cashaddr(share_network)
        .unwrap_or_else(|| payout.to_string());
    let share_address = BchShareAddress::new(share_network, hash).encode();
    let stratum_user = format!("{payout_address}.{worker}");
    let stratum_password = format!("p2p={share_address}");
    let sv2_identity = format!("{stratum_user},{stratum_password}");
    let sv2_identity_short = format!("{stratum_user},p2p=self");
    let password_length = stratum_password.len();
    Ok(ShareAddressResponse {
        network: cash_network.name().to_string(),
        payout_address,
        share_address,
        stratum_user,
        stratum_password,
        stratum_password_short: "p2p=self",
        sv2_identity,
        sv2_identity_short,
        password_length,
        warnings: SHARE_ADDRESS_WARNINGS.to_vec(),
    })
}

/// `GET /share_address`: derive a BCH share address and Stratum configuration.
pub(crate) async fn share_address(
    State(state): State<Arc<AppState>>,
    Query(query): Query<ShareAddressQuery>,
) -> Result<Json<ShareAddressResponse>, ApiError> {
    let share_network = state.app_config.cash_network.ok_or_else(|| {
        ApiError::ServiceUnavailable(
            "share_address is only available on Bitcoin Cash nodes".to_string(),
        )
    })?;
    let payout = query
        .payout
        .as_deref()
        .ok_or_else(|| ApiError::BadRequest("payout is required".to_string()))?;
    build_share_address_response(share_network, payout, query.worker.as_deref()).map(Json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::server::{AppConfig, AppState};
    use crate::api::store_read::{MAX_CONCURRENT_STORE_READS, STORE_READ_WAIT, StoreReadLimit};
    use p2poolv2_lib::accounting::stats::metrics;
    use p2poolv2_lib::address::bch_share::{CashAddrType, encode_cashaddr, encode_p2sh32_cashaddr};
    use p2poolv2_lib::monitoring_events::create_monitoring_event_channel;
    use p2poolv2_lib::node::actor::NodeHandle;
    use p2poolv2_lib::stratum::work::tracker::start_tracker_actor;
    use p2poolv2_lib::test_utils::setup_test_chain_store_handle;

    async fn build_test_state(cash_network: Option<BchShareNetwork>) -> Arc<AppState> {
        let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
        let metrics_temp = tempfile::tempdir().unwrap();
        let metrics_handle =
            metrics::start_metrics(metrics_temp.path().to_str().unwrap().to_string())
                .await
                .unwrap();
        Arc::new(AppState {
            app_config: AppConfig {
                network: bitcoin::Network::Testnet,
                cash_network,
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
        })
    }

    #[test]
    fn derives_share_address_for_each_bch_network() {
        for (share_net, payout_prefix, share_prefix, name) in [
            (BchShareNetwork::Mainnet, "bitcoincash", "p2pool", "mainnet"),
            (BchShareNetwork::Chipnet, "bchtest", "tp2pool", "chipnet"),
            (BchShareNetwork::Regtest, "bchreg", "rp2pool", "regtest"),
        ] {
            let payout =
                encode_cashaddr(payout_prefix, CashAddrType::PayToPublicKeyHash, &[0x22; 20]);
            let response = build_share_address_response(share_net, &payout, Some("asic1")).unwrap();
            assert_eq!(response.network, name);
            assert_eq!(response.payout_address, payout);
            assert!(
                response
                    .share_address
                    .starts_with(&format!("{share_prefix}:q")),
                "{}",
                response.share_address
            );
            assert_eq!(response.stratum_user, format!("{payout}.asic1"));
            assert_eq!(
                response.stratum_password,
                format!("p2p={}", response.share_address)
            );
            assert_eq!(response.stratum_password_short, "p2p=self");
            assert_eq!(response.password_length, response.stratum_password.len());
            assert_eq!(
                response.sv2_identity,
                format!("{payout}.asic1,p2p={}", response.share_address)
            );
            assert_eq!(
                response.sv2_identity_short,
                format!("{payout}.asic1,p2p=self")
            );
            assert_eq!(response.warnings.len(), 2);
        }
    }

    #[test]
    fn rejects_p2sh20_and_p2sh32() {
        let p2sh20 = encode_cashaddr("bchtest", CashAddrType::PayToScriptHash, &[0x33; 20]);
        let p2sh32 = encode_p2sh32_cashaddr("bchtest", &[0x44; 32]);
        for payout in [p2sh20, p2sh32] {
            let error =
                build_share_address_response(BchShareNetwork::Chipnet, &payout, None).unwrap_err();
            assert!(
                matches!(error, ApiError::BadRequest(msg) if msg.contains("P2PKH (q...)")),
                "{error:?}"
            );
        }
    }

    #[test]
    fn rejects_wrong_network_and_bad_worker() {
        let mainnet = encode_cashaddr("bitcoincash", CashAddrType::PayToPublicKeyHash, &[0x22; 20]);
        assert!(matches!(
            build_share_address_response(BchShareNetwork::Chipnet, &mainnet, None),
            Err(ApiError::BadRequest(_))
        ));
        let chipnet = encode_cashaddr("bchtest", CashAddrType::PayToPublicKeyHash, &[0x22; 20]);
        for bad in ["a,b", "a;b", "a b", "a\nb", &"x".repeat(65)] {
            assert!(
                matches!(
                    build_share_address_response(BchShareNetwork::Chipnet, &chipnet, Some(bad)),
                    Err(ApiError::BadRequest(_))
                ),
                "{bad:?}"
            );
        }
    }

    #[tokio::test]
    async fn bitcoin_mode_returns_503() {
        let state = build_test_state(None).await;
        let error = share_address(
            State(state),
            Query(ShareAddressQuery {
                payout: Some("bc1qexample".to_string()),
                worker: None,
            }),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(error, ApiError::ServiceUnavailable(_)),
            "{error:?}"
        );
    }
}
