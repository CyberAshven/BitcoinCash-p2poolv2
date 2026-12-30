// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Read-only share-chain UTXO and payout-rights lookup (`GET /share_utxos`).
//!
//! Exposes spendable share outpoints, share units, root height (expiry),
//! maturity, HTLC lock state, current holder, original owner, exact work, and
//! active PPLNS window status so external wallets, explorers, and orderbooks
//! can price and display shares without touching share-chain rules.
//!
//! A lookup by address lists the payout rights the address holds, among the
//! shares this node's window has cached. Units without a right, such as the
//! change of a trade, are found by their outpoint only.

use crate::api::endpoints::MAX_NUM_SHARES_IN_RESPONSE;
use crate::api::error::ApiError;
use crate::api::server::AppState;
use axum::Json;
use axum::extract::{Query, State};
use bitcoin::{OutPoint, Txid};
use p2poolv2_lib::accounting::payout::sharechain_pplns::pplns_window::{
    ChainDepths, ShareRightRecord,
};
use p2poolv2_lib::address::bch_share::{self, BchShareNetwork};
use p2poolv2_lib::address::share_owner::{ShareOwner, to_address_string};
use p2poolv2_lib::config::{BitcoinCashNetwork, Chain, parse_payout_address};
use p2poolv2_lib::node::behaviour::request_response;
use p2poolv2_lib::shares::bch_htlc::p2sh32_hash;
use p2poolv2_lib::shares::bch_script::p2pkh_hash;
use p2poolv2_lib::shares::chain::chain_store_handle::ChainStoreHandle;
use p2poolv2_lib::store::transaction_store::CoinbaseRoot;
use p2poolv2_lib::store::writer::StoreError;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// Query parameters for `GET /share_utxos`.
#[derive(Deserialize)]
pub struct ShareUtxosQuery {
    /// Share CashAddr (`p2pool:q...`) or BCH P2PKH CashAddr (`bitcoincash:q...`).
    pub address: Option<String>,
    /// Specific share outpoint in `<txid>:<vout>` form.
    pub outpoint: Option<String>,
    /// Maximum number of items returned for `address` queries (1..=100, default 100).
    pub limit: Option<u32>,
}

/// Fork identity carried on every `/share_utxos` response.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ForkIdentity {
    pub base_chain: &'static str,
    pub network: String,
    pub genesis_blockhash: Option<String>,
    pub genesis_tag: Option<String>,
    pub rule_tag: Option<String>,
}

/// One share UTXO and optional payout-right summary.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ShareUtxoItem {
    pub outpoint: String,
    pub txid: String,
    pub vout: u32,
    pub units: u64,
    pub root_height: Option<u32>,
    pub expiry_height: Option<u32>,
    pub maturity_height: Option<u32>,
    pub mature: bool,
    pub spent: bool,
    pub htlc_locked: bool,
    pub share_hash: Option<String>,
    pub share_height: Option<u32>,
    pub owner: Option<String>,
    pub holder: Option<String>,
    pub payout_address: Option<String>,
    pub exact_work: Option<String>,
    pub in_pplns_window: bool,
}

/// JSON response for `GET /share_utxos`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ShareUtxosResponse {
    pub fork: ForkIdentity,
    pub anchor: String,
    pub anchor_height: u32,
    pub tip_height: u32,
    pub total_matching: usize,
    pub utxos: Vec<ShareUtxoItem>,
}

/// Parse an address query as a 20-byte BCH `ShareOwner::CashP2pkh`.
fn parse_holder(address: &str, share_network: BchShareNetwork) -> Result<ShareOwner, ApiError> {
    if let Ok(decoded) = bch_share::parse(address, share_network) {
        return Ok(ShareOwner::CashP2pkh(decoded.hash));
    }
    let cash_network = BitcoinCashNetwork::from_share_network(share_network);
    let payout = parse_payout_address(
        address,
        Chain::BitcoinCash,
        cash_network.legacy_network(),
        Some(cash_network),
    )
    .map_err(|error| {
        ApiError::BadRequest(format!(
            "Invalid address '{address}': expected a {} share address or P2PKH CashAddr ({})",
            cash_network.name(),
            error.message
        ))
    })?;
    let hash = p2pkh_hash(payout.as_script().as_bytes())
        .copied()
        .ok_or_else(|| {
            ApiError::BadRequest(format!(
                "Invalid address '{address}': share UTXO lookups require a P2PKH (q...) address"
            ))
        })?;
    Ok(ShareOwner::CashP2pkh(hash))
}

/// Parse `<txid>:<vout>`.
fn parse_outpoint(value: &str) -> Result<OutPoint, ApiError> {
    let (txid_str, vout_str) = value
        .split_once(':')
        .ok_or_else(|| ApiError::BadRequest("outpoint must be <txid>:<vout>".to_string()))?;
    let txid: Txid = txid_str
        .parse()
        .map_err(|error| ApiError::BadRequest(format!("invalid txid in outpoint: {error}")))?;
    let vout: u32 = vout_str
        .parse()
        .map_err(|error| ApiError::BadRequest(format!("invalid vout in outpoint: {error}")))?;
    Ok(OutPoint::new(txid, vout))
}

/// Build the fork identity header for a BCH node.
fn fork_identity(
    chain_store_handle: &ChainStoreHandle,
    share_network: BchShareNetwork,
) -> ForkIdentity {
    let genesis_hash = chain_store_handle.get_genesis_blockhash();
    ForkIdentity {
        base_chain: "bch",
        network: BitcoinCashNetwork::from_share_network(share_network)
            .name()
            .to_string(),
        genesis_blockhash: genesis_hash.map(|hash| hash.to_string()),
        genesis_tag: genesis_hash.map(request_response::genesis_tag),
        rule_tag: request_response::share_chain_rule_tag(Chain::BitcoinCash),
    }
}

/// Build one `ShareUtxoItem` from store output data and an optional right record.
fn build_utxo_item(
    chain_store_handle: &ChainStoreHandle,
    outpoint: OutPoint,
    right: Option<&ShareRightRecord>,
    share_network: BchShareNetwork,
    tip_height: u32,
) -> Result<Option<ShareUtxoItem>, ApiError> {
    let (tx, origins) = match chain_store_handle.get_tx_with_output_origins(&outpoint.txid) {
        Ok(data) => data,
        Err(StoreError::NotFound(_)) => return Ok(None),
        Err(error) => {
            return Err(ApiError::ServerError(format!(
                "Failed to read share transaction {}: {error}",
                outpoint.txid
            )));
        }
    };
    let output_index = usize::try_from(outpoint.vout)
        .map_err(|_| ApiError::BadRequest("outpoint vout is out of range".to_string()))?;
    let (Some(txout), Some(origin)) = (tx.output.get(output_index), origins.get(output_index))
    else {
        return Ok(None);
    };
    let spent = chain_store_handle
        .is_any_prevout_spent(&[outpoint])
        .map_err(|error| {
            ApiError::ServerError(format!(
                "Failed to check spend status for {outpoint}: {error}"
            ))
        })?;
    let confirmed_height = chain_store_handle
        .get_confirmed_block_for_txid(&outpoint.txid)
        .map_err(|error| {
            ApiError::ServerError(format!(
                "Failed to look up confirmed share for {}: {error}",
                outpoint.txid
            ))
        })?
        .map(|(_, height)| height);
    let depths = ChainDepths::for_chain(Chain::BitcoinCash);
    let root_height = match origin.coinbase_root {
        CoinbaseRoot::Height(height) => Some(height),
        CoinbaseRoot::Unknown => None,
    };
    let expiry_height = root_height.map(|height| height.saturating_add(depths.payout_depth as u32));
    let maturity_height = if origin.is_coinbase {
        confirmed_height
            .or_else(|| right.map(|record| record.share_height))
            .map(|height| height.saturating_add(depths.maturity as u32))
    } else {
        None
    };
    let mature = maturity_height.is_none_or(|height| tip_height >= height);
    let htlc_locked = p2sh32_hash(txout.script_pubkey.as_bytes()).is_some();
    let legacy_network = BitcoinCashNetwork::from_share_network(share_network).legacy_network();
    let (share_hash, share_height, owner, holder, payout_address, exact_work, in_pplns_window) =
        match right {
            Some(record) => {
                let payout = if record.holder == record.owner {
                    record.original_payout.cashaddr(share_network)
                } else {
                    match record.holder {
                        ShareOwner::CashP2pkh(hash) => {
                            Some(p2poolv2_lib::address::bch_share::encode_cashaddr(
                                share_network.payout_prefix(),
                                p2poolv2_lib::address::bch_share::CashAddrType::PayToPublicKeyHash,
                                &hash,
                            ))
                        }
                        ShareOwner::Taproot(_) => None,
                    }
                };
                (
                    Some(record.share_hash.to_string()),
                    Some(record.share_height),
                    Some(to_address_string(
                        &record.owner,
                        legacy_network,
                        Some(share_network),
                    )),
                    Some(to_address_string(
                        &record.holder,
                        legacy_network,
                        Some(share_network),
                    )),
                    payout,
                    Some(record.exact_work.to_string()),
                    record.in_pplns_window,
                )
            }
            None => (None, confirmed_height, None, None, None, None, false),
        };
    Ok(Some(ShareUtxoItem {
        outpoint: outpoint.to_string(),
        txid: outpoint.txid.to_string(),
        vout: outpoint.vout,
        units: txout.value.to_sat(),
        root_height,
        expiry_height,
        maturity_height,
        mature,
        spent,
        htlc_locked,
        share_hash,
        share_height,
        owner,
        holder,
        payout_address,
        exact_work,
        in_pplns_window,
    }))
}

/// `GET /share_utxos`: read-only share UTXO and payout-rights lookup.
pub(crate) async fn share_utxos(
    State(state): State<Arc<AppState>>,
    Query(query): Query<ShareUtxosQuery>,
) -> Result<Json<ShareUtxosResponse>, ApiError> {
    let share_network = state.app_config.cash_network.ok_or_else(|| {
        ApiError::ServiceUnavailable(
            "share_utxos is only available on Bitcoin Cash nodes".to_string(),
        )
    })?;
    let address = query
        .address
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let outpoint = query
        .outpoint
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let limit = query.limit.unwrap_or(MAX_NUM_SHARES_IN_RESPONSE);
    if !(1..=MAX_NUM_SHARES_IN_RESPONSE).contains(&limit) {
        return Err(ApiError::BadRequest(format!(
            "limit must be between 1 and {MAX_NUM_SHARES_IN_RESPONSE}, got {limit}"
        )));
    }
    let window_source = state.pplns_window.as_ref().ok_or_else(|| {
        ApiError::ServiceUnavailable(
            "This node does not serve share chain payout rights".to_string(),
        )
    })?;
    let anchor = state
        .chain_store_handle
        .get_mining_base()
        .map_err(|error| match error {
            StoreError::NotFound(_) => {
                ApiError::NotFound("No share chain tip to anchor the snapshot on".to_string())
            }
            error => ApiError::ServerError(format!("Failed to get the mining base: {error}")),
        })?
        .blockhash;
    let tip_height = state
        .chain_store_handle
        .get_tip_height()
        .map_err(|error| ApiError::ServerError(format!("Failed to get tip height: {error}")))?
        .unwrap_or(0);

    match (address, outpoint) {
        (Some(address), None) => {
            let holder = parse_holder(address, share_network)?;
            let snapshot = window_source
                .share_rights_at(anchor, &state.chain_store_handle)
                .await?;
            let matching: Vec<ShareRightRecord> = snapshot
                .records
                .iter()
                .filter(|record| record.holder == holder)
                .cloned()
                .collect();
            let total_matching = matching.len();
            let store = state.chain_store_handle.clone();
            let anchor_height = snapshot.anchor_height;
            let utxos = tokio::task::spawn_blocking(move || {
                let mut items = Vec::with_capacity(matching.len().min(limit as usize));
                for record in matching.iter().take(limit as usize) {
                    if let Some(item) = build_utxo_item(
                        &store,
                        record.outpoint,
                        Some(record),
                        share_network,
                        tip_height,
                    )? {
                        items.push(item);
                    }
                }
                Ok::<Vec<ShareUtxoItem>, ApiError>(items)
            })
            .await
            .map_err(|error| ApiError::ServerError(format!("Share UTXO task failed: {error}")))??;
            Ok(Json(ShareUtxosResponse {
                fork: fork_identity(&state.chain_store_handle, share_network),
                anchor: anchor.to_string(),
                anchor_height,
                tip_height,
                total_matching,
                utxos,
            }))
        }
        (None, Some(outpoint_text)) => {
            let parsed_outpoint = parse_outpoint(outpoint_text)?;
            let snapshot = window_source
                .share_rights_at(anchor, &state.chain_store_handle)
                .await?;
            let right = snapshot
                .records
                .iter()
                .find(|record| record.outpoint == parsed_outpoint)
                .cloned();
            let store = state.chain_store_handle.clone();
            let anchor_height = snapshot.anchor_height;
            let item = tokio::task::spawn_blocking(move || {
                build_utxo_item(
                    &store,
                    parsed_outpoint,
                    right.as_ref(),
                    share_network,
                    tip_height,
                )
            })
            .await
            .map_err(|error| ApiError::ServerError(format!("Share UTXO task failed: {error}")))??;
            let item = item.ok_or_else(|| {
                ApiError::NotFound(format!(
                    "Share outpoint {parsed_outpoint} was not found on the confirmed chain"
                ))
            })?;
            Ok(Json(ShareUtxosResponse {
                fork: fork_identity(&state.chain_store_handle, share_network),
                anchor: anchor.to_string(),
                anchor_height,
                tip_height,
                total_matching: 1,
                utxos: vec![item],
            }))
        }
        _ => Err(ApiError::BadRequest(
            "Provide exactly one of address or outpoint".to_string(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::endpoints::miner::MinerWindowSource;
    use crate::api::server::{AppConfig, AppState};
    use crate::api::store_read::{MAX_CONCURRENT_STORE_READS, STORE_READ_WAIT, StoreReadLimit};
    use bitcoin::hashes::Hash;
    use bitcoin::transaction::Version;
    use bitcoin::{
        Amount, BlockHash, Network, PubkeyHash, ScriptBuf, Sequence, Transaction, TxIn, TxOut,
        Witness, absolute,
    };
    use p2poolv2_lib::accounting::payout::sharechain_pplns::PplnsWindow;
    use p2poolv2_lib::accounting::stats::metrics;
    use p2poolv2_lib::address::bch_share::{BchShareAddress, CashAddrType, encode_cashaddr};
    use p2poolv2_lib::config::PayoutAddress;
    use p2poolv2_lib::monitoring_events::create_monitoring_event_channel;
    use p2poolv2_lib::node::actor::NodeHandle;
    use p2poolv2_lib::shares::bch_htlc::p2sh32_script;
    use p2poolv2_lib::shares::share_block::ShareTransaction;
    use p2poolv2_lib::shares::transactions::coinbase::compute_witness_root;
    use p2poolv2_lib::stratum::work::tracker::start_tracker_actor;
    use p2poolv2_lib::test_utils::{
        TestShareBlockBuilder, TestShareHeaderBuilder, setup_test_chain_store_handle,
    };
    use std::sync::RwLock;

    const MINER: [u8; 20] = [0x11; 20];
    const BUYER: [u8; 20] = [0x22; 20];
    const CHANGE: [u8; 20] = [0x33; 20];

    fn p2pkh_script(hash: [u8; 20]) -> ScriptBuf {
        ScriptBuf::new_p2pkh(&PubkeyHash::from_byte_array(hash))
    }

    async fn build_bch_state_with_chain() -> (Arc<AppState>, OutPoint, OutPoint, OutPoint, OutPoint)
    {
        let (store, _temp_dir) = setup_test_chain_store_handle(true).await;
        let metrics_temp = tempfile::tempdir().unwrap();
        let metrics_handle =
            metrics::start_metrics(metrics_temp.path().to_str().unwrap().to_string())
                .await
                .unwrap();

        let genesis = TestShareBlockBuilder::new()
            .header(
                TestShareHeaderBuilder::new()
                    .miner_address(ShareOwner::CashP2pkh(MINER))
                    .miner_bitcoin_address(
                        PayoutAddress::from_script(&p2pkh_script(MINER), Network::Regtest).unwrap(),
                    )
                    .build(),
            )
            .build();
        let genesis_hash = genesis.block_hash();
        let genesis_cb = OutPoint::new(genesis.share_txs[0].compute_txid(), 0);
        store.init_or_setup_genesis(genesis).await.unwrap();

        // Share 1: miner earns coinbase 1.
        let share1 = TestShareBlockBuilder::new()
            .header(
                TestShareHeaderBuilder::new()
                    .previous_share_blockhash(genesis_hash)
                    .miner_address(ShareOwner::CashP2pkh(MINER))
                    .miner_bitcoin_address(
                        PayoutAddress::from_script(&p2pkh_script(MINER), Network::Regtest).unwrap(),
                    )
                    .build(),
            )
            .build();
        let share1_hash = share1.block_hash();
        let share1_cb = OutPoint::new(share1.share_txs[0].compute_txid(), 0);
        store.insert_test_confirmed_share(share1, 1).await.unwrap();

        // Share 2: transfers share 1's right to BUYER (output 0) with unit change (output 1).
        let transfer = Transaction {
            version: Version::TWO,
            lock_time: absolute::LockTime::ZERO,
            input: vec![TxIn {
                previous_output: share1_cb,
                script_sig: ScriptBuf::new(),
                sequence: Sequence::MAX,
                witness: Witness::new(),
            }],
            output: vec![
                TxOut {
                    value: Amount::from_sat(40_000_000),
                    script_pubkey: p2pkh_script(BUYER),
                },
                TxOut {
                    value: Amount::from_sat(60_000_000),
                    script_pubkey: p2pkh_script(CHANGE),
                },
            ],
        };
        let transfer_txid = transfer.compute_txid();
        let traded_out = OutPoint::new(transfer_txid, 0);
        let change_out = OutPoint::new(transfer_txid, 1);
        let mut share2_txs = vec![ShareTransaction::new(transfer)];
        let share2_base = TestShareBlockBuilder::new()
            .header(
                TestShareHeaderBuilder::new()
                    .previous_share_blockhash(share1_hash)
                    .miner_address(ShareOwner::CashP2pkh(MINER))
                    .miner_bitcoin_address(
                        PayoutAddress::from_script(&p2pkh_script(MINER), Network::Regtest).unwrap(),
                    )
                    .build(),
            )
            .build();
        let mut share2 = share2_base;
        let share2_cb_tx = share2.share_txs[0].clone();
        share2_txs.insert(0, share2_cb_tx);
        share2.share_txs = share2_txs;
        share2.header.coinbase_proof.share_witness_root = compute_witness_root(&share2.share_txs);
        let share2_hash = share2.block_hash();
        store.insert_test_confirmed_share(share2, 2).await.unwrap();

        // Share 3: locks genesis coinbase into a P2SH32 HTLC (seller remains holder).
        let lock = Transaction {
            version: Version::TWO,
            lock_time: absolute::LockTime::ZERO,
            input: vec![TxIn {
                previous_output: genesis_cb,
                script_sig: ScriptBuf::new(),
                sequence: Sequence::MAX,
                witness: Witness::new(),
            }],
            output: vec![TxOut {
                value: Amount::from_sat(50_000_000),
                script_pubkey: p2sh32_script(&[0x77; 32]),
            }],
        };
        let locked_out = OutPoint::new(lock.compute_txid(), 0);
        let mut share3 = TestShareBlockBuilder::new()
            .header(
                TestShareHeaderBuilder::new()
                    .previous_share_blockhash(share2_hash)
                    .miner_address(ShareOwner::CashP2pkh(MINER))
                    .miner_bitcoin_address(
                        PayoutAddress::from_script(&p2pkh_script(MINER), Network::Regtest).unwrap(),
                    )
                    .build(),
            )
            .build();
        let share3_cb_tx = share3.share_txs[0].clone();
        share3.share_txs = vec![share3_cb_tx, ShareTransaction::new(lock)];
        share3.header.coinbase_proof.share_witness_root = compute_witness_root(&share3.share_txs);
        let share3_hash = share3.block_hash();
        let share3_cb = OutPoint::new(share3.share_txs[0].compute_txid(), 0);
        store.insert_test_confirmed_share(share3, 3).await.unwrap();

        let mut window = PplnsWindow::new(Network::Regtest).for_chain(Chain::BitcoinCash);
        let _ = window.update(share3_hash, 3, &store);
        let state = Arc::new(AppState {
            app_config: AppConfig {
                network: Network::Regtest,
                cash_network: Some(BchShareNetwork::Regtest),
                cors_allowed: false,
            },
            chain_store_handle: store,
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
            pplns_window: Some(Arc::new(MinerWindowSource::new(Arc::new(RwLock::new(
                window,
            ))))),
            out_of_band: None,
            store_reads: StoreReadLimit::new(MAX_CONCURRENT_STORE_READS, STORE_READ_WAIT),
        });
        (state, traded_out, change_out, locked_out, share3_cb)
    }

    #[tokio::test]
    async fn lists_share_rights_for_share_and_payout_addresses() {
        let (state, traded_out, _change_out, locked_out, share3_cb) =
            build_bch_state_with_chain().await;
        let buyer_share = BchShareAddress::new(BchShareNetwork::Regtest, BUYER).encode();
        let buyer_payout = encode_cashaddr("bchreg", CashAddrType::PayToPublicKeyHash, &BUYER);

        for addr in [buyer_share, buyer_payout.clone()] {
            let Json(resp) = share_utxos(
                State(Arc::clone(&state)),
                Query(ShareUtxosQuery {
                    address: Some(addr),
                    outpoint: None,
                    limit: None,
                }),
            )
            .await
            .unwrap();
            assert_eq!(resp.fork.base_chain, "bch");
            assert_eq!(resp.fork.network, "regtest");
            assert_eq!(resp.total_matching, 1);
            let item = &resp.utxos[0];
            assert_eq!(item.outpoint, traded_out.to_string());
            assert_eq!(item.units, 40_000_000);
            assert_eq!(item.root_height, Some(1));
            assert!(!item.spent);
            assert!(!item.htlc_locked);
            assert_eq!(item.payout_address.as_deref(), Some(buyer_payout.as_str()));
        }

        // Miner still holds genesis (HTLC locked) and immature share 3 coinbase.
        let miner_share = BchShareAddress::new(BchShareNetwork::Regtest, MINER).encode();
        let Json(resp) = share_utxos(
            State(state),
            Query(ShareUtxosQuery {
                address: Some(miner_share),
                outpoint: None,
                limit: Some(10),
            }),
        )
        .await
        .unwrap();
        let locked = resp
            .utxos
            .iter()
            .find(|item| item.outpoint == locked_out.to_string())
            .expect("HTLC-locked right stays with miner");
        assert!(locked.htlc_locked);
        let newest = resp
            .utxos
            .iter()
            .find(|item| item.outpoint == share3_cb.to_string())
            .expect("newest coinbase present");
        assert!(!newest.mature);
        assert_eq!(newest.maturity_height, Some(103));
    }

    #[tokio::test]
    async fn looks_up_plain_change_and_missing_outpoints() {
        let (state, _traded_out, change_out, _locked_out, _share3_cb) =
            build_bch_state_with_chain().await;
        let Json(resp) = share_utxos(
            State(Arc::clone(&state)),
            Query(ShareUtxosQuery {
                address: None,
                outpoint: Some(change_out.to_string()),
                limit: None,
            }),
        )
        .await
        .unwrap();
        assert_eq!(resp.total_matching, 1);
        assert_eq!(resp.utxos[0].units, 60_000_000);
        assert!(resp.utxos[0].holder.is_none());

        let missing = OutPoint::new(Txid::from_byte_array([0xee; 32]), 9);
        let error = share_utxos(
            State(state),
            Query(ShareUtxosQuery {
                address: None,
                outpoint: Some(missing.to_string()),
                limit: None,
            }),
        )
        .await
        .unwrap_err();
        assert!(matches!(error, ApiError::NotFound(_)), "{error:?}");
    }

    #[tokio::test]
    async fn validates_query_parameters_and_chain_mode() {
        let (state, _traded_out, _change_out, _locked_out, _share3_cb) =
            build_bch_state_with_chain().await;
        for (address, outpoint) in [
            (None, None),
            (Some("a".to_string()), Some("b".to_string())),
            (Some("bad".to_string()), None),
            (None, Some("bad".to_string())),
        ] {
            let error = share_utxos(
                State(Arc::clone(&state)),
                Query(ShareUtxosQuery {
                    address,
                    outpoint,
                    limit: None,
                }),
            )
            .await
            .unwrap_err();
            assert!(matches!(error, ApiError::BadRequest(_)), "{error:?}");
        }

        // Bitcoin mode returns 503.
        let mut btc_state = (*state).clone();
        btc_state.app_config.cash_network = None;
        let error = share_utxos(
            State(Arc::new(btc_state)),
            Query(ShareUtxosQuery {
                address: Some("bc1qexample".to_string()),
                outpoint: None,
                limit: None,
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
