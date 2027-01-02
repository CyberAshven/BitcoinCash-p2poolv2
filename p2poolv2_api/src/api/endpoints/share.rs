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
use bitcoin::{BlockHash, Network};
use p2poolv2_lib::address::bch_share::BchShareNetwork;
use p2poolv2_lib::address::share_owner::to_address_string;
use p2poolv2_lib::address_display::payout_address_string;
use p2poolv2_lib::shares::chain::chain_store_handle::ChainStoreHandle;
use p2poolv2_lib::shares::share_block::ShareBlock;
use p2poolv2_lib::store::dag_store::MAX_UNCLES_DEPTH;
use p2poolv2_lib::store::writer::StoreError;
use p2poolv2_lib::utils::time_provider::format_timestamp;
use serde::{Deserialize, Serialize};
use std::str::FromStr;
use std::sync::Arc;

/// Query parameters for the /share endpoint.
#[derive(Deserialize)]
pub struct ShareLookupQuery {
    /// Full blockhash of the share to look up.
    pub hash: Option<String>,
    /// Height to look up shares at.
    pub height: Option<u32>,
    /// Include full transaction list in the response.
    pub full: Option<bool>,
}

/// JSON output for the bitcoin block header embedded in a share.
#[derive(Serialize)]
pub struct BitcoinHeaderOutput {
    pub block_hash: String,
    pub version: i32,
    pub prev_blockhash: String,
    pub merkle_root: String,
    pub time: String,
    pub bits: String,
    pub nonce: u32,
}

/// JSON output for a share lookup result.
#[derive(Serialize)]
pub struct ShareLookupOutput {
    pub blockhash: String,
    pub height: Option<u32>,
    /// Validation state only. Chain position is reported separately in `chain`.
    pub validation_status: String,
    pub chain: String,
    pub parent: String,
    pub uncles: Vec<String>,
    pub miner_bitcoin_address: String,
    pub miner_address: String,
    pub share_witness_root: String,
    pub bits: String,
    pub time: String,
    pub bitcoin_header: BitcoinHeaderOutput,
    pub template_merkle_branches_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transactions: Option<Vec<String>>,
    /// The coinbase tag of the bitcoin block this share carries, its lines
    /// joined by ` | ` (`docs/stratum.md`, "The coinbase tag"), read from
    /// the stored coinbase: it names whichever node on this sharechain
    /// built it. Absent when the body was pruned or the coinbase carries
    /// no tag.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coinbase_tag: Option<String>,
    /// The body was pruned, so a full lookup has no transactions. Only
    /// serialized when true.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub pruned: bool,
    /// How many weak shares this share carries, from its header
    /// (`ShareHeader::weak_count`).
    pub weak_count: u16,
    /// How many of the carried weak shares ask for an easier weak target,
    /// from its header (`ShareHeader::weak_asking`).
    pub weak_asking: u16,
    /// This share's weak ratio R (`ShareHeader::weak_ratio`): its weak
    /// target over its minimum, in `WEAK_RATIO_UNIT` (1024) parts.
    pub weak_ratio: u32,
    /// The root committing the carried weak shares
    /// (`ShareHeader::weak_root`), hex.
    pub weak_root: String,
    /// The carried weak shares' bodies, empty when the share carries none
    /// or they were pruned: then `weak_summary` sums them up while the body
    /// is kept, and `weak_count` alone reports the count after.
    pub weak_shares: Vec<WeakShareOutput>,
    /// The summary of the carried weak shares the payouts read, when their
    /// whole bodies were pruned, one payout depth below the tip on a node
    /// that does not keep them (`store.keep_whole_weak_shares`). Only
    /// serialized then.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weak_summary: Option<WeakSummaryOutput>,
}

/// JSON output for the summary of a share's pruned weak shares: their
/// proof-of-work hashes and who their credit goes to.
#[derive(Serialize)]
pub struct WeakSummaryOutput {
    pub pow_hashes: Vec<String>,
    pub groups: Vec<WeakCreditGroupOutput>,
}

/// JSON output for weak shares of one share that pay one payee alike.
#[derive(Serialize)]
pub struct WeakCreditGroupOutput {
    /// The share they were mined on.
    pub parent: String,
    pub miner_bitcoin_address: String,
    pub miner_address: String,
    pub payout_level: u8,
    /// How many of the carried weak shares the group holds.
    pub count: u32,
}

/// JSON output for one weak share a share carries: its identity, the
/// bitcoin header block hash of its proof of work, plus the fields the
/// dashboard shows.
#[derive(Serialize)]
pub struct WeakShareOutput {
    pub pow_hash: String,
    pub miner_bitcoin_address: String,
    pub miner_address: String,
    pub time: String,
    pub bits: String,
}

/// Build the JSON output for a single share identified by its blockhash.
///
/// A full lookup of a share below `prune_height` whose body is gone returns
/// the header with `pruned` set instead of failing.
pub(crate) fn build_share_output(
    chain_store_handle: &ChainStoreHandle,
    blockhash: &BlockHash,
    full: bool,
    network: Network,
    cash_network: Option<BchShareNetwork>,
    prune_height: u32,
) -> Result<ShareLookupOutput, ApiError> {
    let store = chain_store_handle.store_handle().store();

    let share_header = store
        .get_share_header(blockhash)
        .map_err(|error| ApiError::ServerError(format!("Store error: {error}")))?
        .ok_or_else(|| ApiError::NotFound(format!("Share not found for blockhash {blockhash}")))?;

    let metadata = match chain_store_handle.get_block_metadata(blockhash) {
        Ok(metadata) => Some(metadata),
        Err(StoreError::NotFound(_)) => None,
        Err(error) => {
            return Err(ApiError::ServerError(format!(
                "Failed to get metadata for {blockhash}: {error}"
            )));
        }
    };

    let height = metadata
        .as_ref()
        .and_then(|metadata| metadata.expected_height);
    let status = metadata
        .as_ref()
        .map(|metadata| metadata.status.as_str())
        .unwrap_or("Unknown");
    let chain = metadata
        .as_ref()
        .map(|metadata| metadata.chain.as_str())
        .unwrap_or("Unknown");

    let bitcoin_header = &share_header.bitcoin_header;
    let bitcoin_header_output = BitcoinHeaderOutput {
        block_hash: bitcoin_header.block_hash().to_string(),
        version: bitcoin_header.version.to_consensus(),
        prev_blockhash: bitcoin_header.prev_blockhash.to_string(),
        merkle_root: bitcoin_header.merkle_root.to_string(),
        time: format_timestamp(bitcoin_header.time as u64),
        bits: format!("{:#x}", bitcoin_header.bits.to_consensus()),
        nonce: bitcoin_header.nonce,
    };

    let template_merkle_branches_count = store
        .get_template_merkle_branches(blockhash)
        .unwrap_or_default()
        .len();

    // Empty for a share carrying no weak shares and for one whose body was
    // pruned: pruning deletes the weak share bodies with the body, while the
    // header's weak_count still reports how many there were.
    let carried_weak_shares = store
        .get_weak_shares(blockhash)
        .map_err(|error| ApiError::ServerError(format!("Store error: {error}")))?;
    //* Whole weak shares go one payout depth below the tip; their summary
    //* stays with the body.
    let weak_summary = if carried_weak_shares.is_empty() && share_header.weak_count > 0 {
        store
            .get_pruned_weak_shares(blockhash)
            .map_err(|error| ApiError::ServerError(format!("Store error: {error}")))?
            .map(|pruned_weak_shares| WeakSummaryOutput {
                pow_hashes: pruned_weak_shares
                    .summary
                    .pow_hashes
                    .iter()
                    .map(BlockHash::to_string)
                    .collect(),
                groups: pruned_weak_shares
                    .summary
                    .groups
                    .iter()
                    .map(|group| WeakCreditGroupOutput {
                        parent: group.parent.to_string(),
                        miner_bitcoin_address: payout_address_string(
                            &group.payout_address,
                            cash_network,
                        ),
                        miner_address: to_address_string(&group.share_owner, network, cash_network),
                        payout_level: group.payout_level,
                        count: group.count,
                    })
                    .collect(),
            })
    } else {
        None
    };
    let weak_shares = carried_weak_shares
        .iter()
        .map(|weak_share| WeakShareOutput {
            pow_hash: weak_share.pow_hash().to_string(),
            miner_bitcoin_address: payout_address_string(
                &weak_share.header.miner_bitcoin_address,
                cash_network,
            ),
            miner_address: to_address_string(
                &weak_share.header.miner_address,
                network,
                cash_network,
            ),
            time: format_timestamp(weak_share.header.time as u64),
            bits: format!("{:#x}", weak_share.header.bits.to_consensus()),
        })
        .collect();

    let below_prune_height = height.is_some_and(|height| height < prune_height);
    // The share body carries the bitcoin coinbase, so one read serves both
    // the full lookup's txids and the tag. A non-full lookup reads it only
    // for the tag; a pruned body has neither.
    let share_block = chain_store_handle.get_share(blockhash);
    let (transaction_ids, pruned) = if full {
        match share_block.as_ref() {
            Some(share_block) => {
                let txids: Vec<String> = share_block
                    .transactions
                    .iter()
                    .map(|transaction| transaction.compute_txid().to_string())
                    .collect();
                (Some(txids), false)
            }
            None if below_prune_height => (None, true),
            None => {
                return Err(ApiError::NotFound(format!(
                    "Full share not found for blockhash {blockhash}"
                )));
            }
        }
    } else {
        (None, false)
    };
    let coinbase_tag = share_block.as_ref().and_then(ShareBlock::coinbase_tag);

    Ok(ShareLookupOutput {
        blockhash: blockhash.to_string(),
        height,
        validation_status: status.to_string(),
        chain: chain.to_string(),
        parent: share_header.prev_share_blockhash.to_string(),
        uncles: share_header
            .uncles
            .iter()
            .map(|uncle| uncle.to_string())
            .collect(),
        miner_bitcoin_address: payout_address_string(
            &share_header.miner_bitcoin_address,
            cash_network,
        ),
        miner_address: to_address_string(&share_header.miner_address, network, cash_network),
        share_witness_root: share_header.coinbase_proof.share_witness_root.to_string(),
        bits: format!("{:#x}", share_header.bits.to_consensus()),
        time: format_timestamp(share_header.time as u64),
        bitcoin_header: bitcoin_header_output,
        template_merkle_branches_count,
        transactions: transaction_ids,
        coinbase_tag,
        pruned,
        weak_count: share_header.weak_count,
        weak_asking: share_header.weak_asking,
        weak_ratio: share_header.weak_ratio,
        weak_root: share_header.weak_root.to_string(),
        weak_shares,
        weak_summary,
    })
}

/// Which shares a /share request asks for.
enum ShareLookup {
    Hash(BlockHash),
    Height(u32),
}

/// Look up shares by hash or height.
///
/// Returns a JSON array of share details. Hash lookup returns a single-element
/// array. Height lookup returns all shares (confirmed and uncles) at that height.
///
/// The request is validated before any store access. Reads the store on a
/// blocking thread and answers 503 when the API is at its store read limit.
pub(crate) async fn share(
    State(state): State<Arc<AppState>>,
    Query(query): Query<ShareLookupQuery>,
) -> Result<Response, ApiError> {
    let full = query.full.unwrap_or(false);
    let lookup = match (query.hash, query.height) {
        (Some(hash_string), None) => {
            let blockhash = BlockHash::from_str(&hash_string).map_err(|error| {
                ApiError::BadRequest(format!("Invalid blockhash '{hash_string}': {error}"))
            })?;
            ShareLookup::Hash(blockhash)
        }
        (None, Some(height)) => ShareLookup::Height(height),
        _ => {
            return Err(ApiError::BadRequest(
                "Exactly one of hash or height must be provided".to_string(),
            ));
        }
    };

    let chain_store_handle = state.chain_store_handle.clone();
    let network = state.app_config.network;
    let cash_network = state.app_config.cash_network;
    run_store_read_json(&state.store_reads, move || {
        let prune_height = chain_store_handle
            .store_handle()
            .store()
            .prune_height()
            .map_err(|error| {
                ApiError::ServerError(format!("Failed to read prune height: {error}"))
            })?;
        match lookup {
            ShareLookup::Hash(blockhash) => {
                let output = build_share_output(
                    &chain_store_handle,
                    &blockhash,
                    full,
                    network,
                    cash_network,
                    prune_height,
                )?;
                Ok(vec![output])
            }
            ShareLookup::Height(height) => lookup_by_height(
                &chain_store_handle,
                height,
                full,
                network,
                cash_network,
                prune_height,
            ),
        }
    })
    .await
}

/// Look up the confirmed share at a given height and any uncles at that
/// height.
fn lookup_by_height(
    chain_store_handle: &ChainStoreHandle,
    height: u32,
    full: bool,
    network: Network,
    cash_network: Option<BchShareNetwork>,
    prune_height: u32,
) -> Result<Vec<ShareLookupOutput>, ApiError> {
    let store = chain_store_handle.store_handle().store();
    let mut blockhashes = Vec::with_capacity(4);

    if let Ok(confirmed_hash) = chain_store_handle.get_confirmed_at_height(height) {
        blockhashes.push(confirmed_hash);
    }

    let upper_height = height.saturating_add(MAX_UNCLES_DEPTH as u32);
    if let Some(start_height) = height.checked_add(1) {
        for scan_height in start_height..=upper_height {
            let Ok(scan_hash) = chain_store_handle.get_confirmed_at_height(scan_height) else {
                continue;
            };
            let Ok(Some(header)) = store.get_share_header(&scan_hash) else {
                continue;
            };
            for uncle_hash in &header.uncles {
                if blockhashes.contains(uncle_hash) {
                    continue;
                }
                let uncle_height = match chain_store_handle.get_block_metadata(uncle_hash) {
                    Ok(metadata) => metadata.expected_height,
                    Err(StoreError::NotFound(_)) => None,
                    Err(error) => {
                        return Err(ApiError::ServerError(format!(
                            "Failed to get metadata for uncle {uncle_hash}: {error}"
                        )));
                    }
                };
                if uncle_height == Some(height) {
                    blockhashes.push(*uncle_hash);
                }
            }
        }
    }

    if blockhashes.is_empty() {
        return Err(ApiError::NotFound(format!(
            "No shares found at height {height}"
        )));
    }

    let mut outputs = Vec::with_capacity(blockhashes.len());
    for blockhash in &blockhashes {
        outputs.push(build_share_output(
            chain_store_handle,
            blockhash,
            full,
            network,
            cash_network,
            prune_height,
        )?);
    }
    Ok(outputs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::node_status::NodeWatch;
    use crate::api::server::{AppConfig, AppState, MinerTerms};
    use crate::api::store_read::{MAX_CONCURRENT_STORE_READS, STORE_READ_WAIT, StoreReadLimit};
    use crate::api::test_utils::response_json;
    use axum::extract::{Query, State};
    use bitcoin::hashes::Hash;
    use p2poolv2_lib::accounting::stats::metrics;
    use p2poolv2_lib::address::share_owner::ShareOwner;
    use p2poolv2_lib::config::{
        BitcoinCashNetwork, Chain, example_donation_cashaddr, parse_payout_address,
    };
    use p2poolv2_lib::monitoring_events::create_monitoring_event_channel;
    use p2poolv2_lib::node::actor::NodeHandle;
    use p2poolv2_lib::shares::weak::{WEAK_RATIO_MAX, empty_weak_root, weak_root};
    use p2poolv2_lib::stratum::work::tracker::start_tracker_actor;
    use p2poolv2_lib::test_utils::{
        TestShareBlockBuilder, build_confirmed_test_chain, confirm_test_block, genesis_for_tests,
        setup_test_chain_store_handle, test_weak_share_on,
    };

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
    async fn test_share_requires_hash_or_height() {
        let node_handle = NodeHandle::new_for_test();
        let (state, _temp_dir) = build_test_state(node_handle).await;

        let query = Query(ShareLookupQuery {
            hash: None,
            height: None,
            full: None,
        });

        let result = share(State(state), query).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_share_rejects_both_hash_and_height() {
        let node_handle = NodeHandle::new_for_test();
        let (state, _temp_dir) = build_test_state(node_handle).await;

        let query = Query(ShareLookupQuery {
            hash: Some(
                "0000000000000000000000000000000000000000000000000000000000000000".to_string(),
            ),
            height: Some(0),
            full: None,
        });

        let result = share(State(state), query).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_share_invalid_blockhash() {
        let node_handle = NodeHandle::new_for_test();
        let (state, _temp_dir) = build_test_state(node_handle).await;

        let query = Query(ShareLookupQuery {
            hash: Some("not-a-valid-hash".to_string()),
            height: None,
            full: None,
        });

        let result = share(State(state), query).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_share_not_found_by_hash() {
        let node_handle = NodeHandle::new_for_test();
        let (state, _temp_dir) = build_test_state(node_handle).await;

        let query = Query(ShareLookupQuery {
            hash: Some(
                "0000000000000000000000000000000000000000000000000000000000000001".to_string(),
            ),
            height: None,
            full: None,
        });

        let result = share(State(state), query).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_share_lookup_genesis_by_hash() {
        let node_handle = NodeHandle::new_for_test();
        let (state, _temp_dir) = build_test_state(node_handle).await;

        let genesis = genesis_for_tests();
        let genesis_hash = genesis.block_hash().to_string();
        state
            .chain_store_handle
            .init_or_setup_genesis(genesis)
            .await
            .unwrap();

        let query = Query(ShareLookupQuery {
            hash: Some(genesis_hash.clone()),
            height: None,
            full: Some(false),
        });

        let result = share(State(state), query).await;
        assert!(result.is_ok());

        let output = response_json(result.unwrap()).await;
        assert_eq!(output.as_array().unwrap().len(), 1);
        assert_eq!(output[0]["blockhash"], genesis_hash);
    }

    #[tokio::test]
    async fn weak_lookup_reports_the_carried_weak_share() {
        let node_handle = NodeHandle::new_for_test();
        let (state, _temp_dir) = build_test_state(node_handle).await;

        let genesis = genesis_for_tests();
        let genesis_hash = genesis.block_hash();
        state
            .chain_store_handle
            .init_or_setup_genesis(genesis)
            .await
            .unwrap();

        let weak_share = test_weak_share_on(BlockHash::from_byte_array([7; 32]), 1);
        let carrier = TestShareBlockBuilder::new()
            .prev_share_blockhash(genesis_hash.to_string())
            .time(1_700_000_001)
            .share_owner(ShareOwner::CashP2pkh([0x44; 20]))
            .weak_shares(vec![weak_share.clone()])
            .weak_asking(1)
            .build();
        confirm_test_block(&state.chain_store_handle, &carrier).await;

        let result = share(
            State(state),
            Query(ShareLookupQuery {
                hash: Some(carrier.block_hash().to_string()),
                height: None,
                full: None,
            }),
        )
        .await
        .unwrap();

        let output = &response_json(result).await[0];
        assert_eq!(output["weak_count"], 1);
        assert_eq!(output["weak_asking"], 1);
        assert_eq!(output["weak_ratio"], WEAK_RATIO_MAX);
        assert_eq!(
            output["weak_root"],
            weak_root(std::slice::from_ref(&weak_share)).to_string()
        );
        assert_eq!(output["weak_shares"].as_array().unwrap().len(), 1);
        let weak_output = &output["weak_shares"][0];
        assert_eq!(weak_output["pow_hash"], weak_share.pow_hash().to_string());
        assert_eq!(
            weak_output["miner_bitcoin_address"],
            payout_address_string(&weak_share.header.miner_bitcoin_address, None)
        );
        assert_eq!(
            weak_output["time"],
            format_timestamp(weak_share.header.time as u64)
        );
        assert_eq!(
            weak_output["bits"],
            format!("{:#x}", weak_share.header.bits.to_consensus())
        );
    }

    #[tokio::test]
    async fn share_lookup_reports_no_weak_shares_for_a_share_that_carries_none() {
        let node_handle = NodeHandle::new_for_test();
        let (state, _temp_dir) = build_test_state(node_handle).await;

        let genesis = genesis_for_tests();
        let genesis_hash = genesis.block_hash();
        state
            .chain_store_handle
            .init_or_setup_genesis(genesis)
            .await
            .unwrap();

        let carrier = TestShareBlockBuilder::new()
            .prev_share_blockhash(genesis_hash.to_string())
            .time(1_700_000_001)
            .share_owner(ShareOwner::CashP2pkh([0x44; 20]))
            .build();
        confirm_test_block(&state.chain_store_handle, &carrier).await;

        let result = share(
            State(state),
            Query(ShareLookupQuery {
                hash: Some(carrier.block_hash().to_string()),
                height: None,
                full: None,
            }),
        )
        .await
        .unwrap();

        let output = &response_json(result).await[0];
        assert_eq!(output["weak_count"], 0);
        assert_eq!(output["weak_asking"], 0);
        assert_eq!(output["weak_root"], empty_weak_root().to_string());
        assert!(output["weak_shares"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn bitcoin_cash_share_lookup_formats_the_chipnet_payout() {
        let (mut state, _temp_dir) = build_test_state(NodeHandle::new_for_test()).await;
        Arc::get_mut(&mut state).unwrap().app_config.cash_network = Some(BchShareNetwork::Chipnet);
        let cashaddr = example_donation_cashaddr(BitcoinCashNetwork::Chipnet);
        let mut genesis = genesis_for_tests();
        genesis.header.miner_bitcoin_address = parse_payout_address(
            cashaddr,
            Chain::BitcoinCash,
            Network::Testnet4,
            Some(BitcoinCashNetwork::Chipnet),
        )
        .unwrap();
        let blockhash = genesis.block_hash();
        state
            .chain_store_handle
            .init_or_setup_genesis(genesis)
            .await
            .unwrap();
        let result = share(
            State(state),
            Query(ShareLookupQuery {
                hash: Some(blockhash.to_string()),
                height: None,
                full: None,
            }),
        )
        .await
        .unwrap();
        let output = response_json(result).await;
        assert_eq!(output[0]["miner_bitcoin_address"], cashaddr);
    }

    #[tokio::test]
    async fn test_share_lookup_genesis_by_height() {
        let node_handle = NodeHandle::new_for_test();
        let (state, _temp_dir) = build_test_state(node_handle).await;

        let genesis = genesis_for_tests();
        let genesis_hash = genesis.block_hash().to_string();
        state
            .chain_store_handle
            .init_or_setup_genesis(genesis)
            .await
            .unwrap();

        let query = Query(ShareLookupQuery {
            hash: None,
            height: Some(0),
            full: Some(false),
        });

        let result = share(State(state), query).await;
        assert!(result.is_ok());

        let output = response_json(result.unwrap()).await;
        assert_eq!(output.as_array().unwrap().len(), 1);
        assert_eq!(output[0]["blockhash"], genesis_hash);
    }

    #[tokio::test]
    async fn test_share_not_found_by_height() {
        let node_handle = NodeHandle::new_for_test();
        let (state, _temp_dir) = build_test_state(node_handle).await;

        let query = Query(ShareLookupQuery {
            hash: None,
            height: Some(999),
            full: None,
        });

        let result = share(State(state), query).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_full_lookup_of_pruned_share_returns_header_marked_pruned() {
        let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
        let blocks = build_confirmed_test_chain(&chain_store_handle, 4).await;
        chain_store_handle.prune_block_bodies(1, 3).await.unwrap();

        let output = build_share_output(
            &chain_store_handle,
            &blocks[1].block_hash(),
            true,
            Network::Signet,
            None,
            3,
        )
        .unwrap();

        assert!(output.pruned);
        assert!(output.transactions.is_none());
        assert_eq!(output.height, Some(1));
    }

    /// A missing body at or above the prune height has not been fetched yet;
    /// that is still NotFound, not pruned.
    #[tokio::test]
    async fn test_full_lookup_of_missing_body_above_prune_height_is_not_found() {
        let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
        let blocks = build_confirmed_test_chain(&chain_store_handle, 4).await;
        chain_store_handle.prune_block_bodies(1, 3).await.unwrap();

        let result = build_share_output(
            &chain_store_handle,
            &blocks[1].block_hash(),
            true,
            Network::Signet,
            None,
            0,
        );

        assert!(matches!(result, Err(ApiError::NotFound(_))));
    }

    #[tokio::test]
    async fn test_full_lookup_of_kept_share_lists_transactions_and_is_not_pruned() {
        let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
        let blocks = build_confirmed_test_chain(&chain_store_handle, 4).await;
        chain_store_handle.prune_block_bodies(1, 3).await.unwrap();

        let output = build_share_output(
            &chain_store_handle,
            &blocks[3].block_hash(),
            true,
            Network::Signet,
            None,
            3,
        )
        .unwrap();

        assert!(!output.pruned);
        assert_eq!(
            output.transactions.unwrap().len(),
            blocks[3].transactions.len()
        );
    }

    /// A lookup that asks for no transactions still reports the tag: it is
    /// read from the share body's stored coinbase, whichever node on this
    /// sharechain built it. The test chain's coinbases carry a plain
    /// `P2Poolv2` signature.
    #[tokio::test]
    async fn share_lookup_reports_the_coinbase_tag_read_from_the_stored_body() {
        let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
        let blocks = build_confirmed_test_chain(&chain_store_handle, 4).await;

        let output = build_share_output(
            &chain_store_handle,
            &blocks[3].block_hash(),
            false,
            Network::Signet,
            None,
            3,
        )
        .unwrap();

        assert_eq!(output.coinbase_tag.as_deref(), Some("P2Poolv2"));
    }

    /// A pruned body takes the tag with it: the header alone does not carry
    /// the coinbase the tag would be read from.
    #[tokio::test]
    async fn share_lookup_reports_no_coinbase_tag_for_a_pruned_body() {
        let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
        let blocks = build_confirmed_test_chain(&chain_store_handle, 4).await;
        chain_store_handle.prune_block_bodies(1, 3).await.unwrap();

        let output = build_share_output(
            &chain_store_handle,
            &blocks[1].block_hash(),
            true,
            Network::Signet,
            None,
            3,
        )
        .unwrap();

        assert!(output.pruned);
        assert!(output.coinbase_tag.is_none());
    }
}
