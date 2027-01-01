// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! `GET /share_utxos`: share chain outputs and the payout rights on them, for
//! wallets, explorers and order books. Bitcoin Cash only, and read only.
//!
//! An output holds share units, which its script spends. The payout right of
//! a share sits on one output at a time and decides whom a found block pays
//! for that share. A sale moves it with input `i` to output `i`
//! (`docs/atomic-swap/bch-share-trading.md`, "Payout rights").
//!
//! An address is looked up by the rights it holds, in a snapshot of the
//! payout window that is made once per confirmed tip (`MinerWindowSource`).
//! The window reaches every share a found block can still pay. An output
//! without a right, such as the change of a sale, is found by its outpoint
//! alone: the node keeps no list of outputs by script.

use crate::api::endpoints::chain_info::fork_identity;
use crate::api::endpoints::share_address::owner_key;
use crate::api::endpoints::{MAX_NUM_SHARES_IN_RESPONSE, given};
use crate::api::error::ApiError;
use crate::api::server::{AppConfig, AppState};
use crate::api::store_read::{run_store_read, run_store_read_json};
use axum::{
    extract::{Query, State},
    response::Response,
};
use bitcoin::{BlockHash, OutPoint};
use p2poolv2_lib::accounting::payout::sharechain_pplns::pplns_window::{
    ChainDepths, ShareRightRecord, ShareRightsSnapshot,
};
use p2poolv2_lib::address::bch_share::BchShareNetwork;
use p2poolv2_lib::address::share_owner::{ShareOwner, to_address_string};
use p2poolv2_lib::address_display::payout_address_string;
use p2poolv2_lib::monitoring_events::ForkIdentity;
use p2poolv2_lib::shares::bch_htlc::p2sh32_hash;
use p2poolv2_lib::shares::chain::chain_store_handle::ChainStoreHandle;
use p2poolv2_lib::store::transaction_store::PrevoutCheck;
use p2poolv2_lib::store::writer::StoreError;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// Query parameters of `GET /share_utxos`: either `address` or `outpoint`.
#[derive(Default, Deserialize)]
pub struct ShareUtxosQuery {
    /// Who holds the payout rights: a share address, or the P2PKH CashAddr of
    /// the same key.
    pub address: Option<String>,
    /// One output, as `<txid>:<vout>`.
    pub outpoint: Option<String>,
    /// With `address`: list shares up to this height, inclusive. Defaults to
    /// the confirmed tip. The next page starts one below the last share of
    /// the page before.
    pub to: Option<u32>,
    /// With `address`: the most shares listed. Defaults to the maximum.
    pub limit: Option<u32>,
}

/// JSON response of `GET /share_utxos`.
#[derive(Serialize)]
pub struct ShareUtxosResponse {
    /// Which share chain the outputs are on.
    pub fork: ForkIdentity,
    /// The confirmed tip that the payout rights are read at.
    pub chain_tip_blockhash: String,
    pub chain_tip_height: u32,
    /// How many payout rights the address holds, on every page together. 1
    /// for an outpoint.
    pub total: usize,
    /// The outputs those rights sit on, newest share first.
    pub outputs: Vec<ShareOutput>,
}

/// One share chain output. The three heights are named as the Electrum
/// server names them.
#[derive(Serialize)]
pub struct ShareOutput {
    /// `<txid>:<vout>`.
    pub outpoint: String,
    /// Height of the confirmed share that carries the output.
    pub height: u32,
    /// The share units in it. A share mines 100,000,000.
    pub units: u64,
    /// The script that spends it, in hex.
    pub script_pubkey: String,
    /// Height of the oldest share the units were mined in, or null when this
    /// node does not know it.
    pub coinbase_root_height: Option<u32>,
    /// The first share that may spend it, for an output a miner was paid with
    /// (`BCH_COINBASE_MATURITY`). Null for any other.
    pub first_spendable_height: Option<u32>,
    /// The last share that may spend it, before it expires
    /// (`BCH_PAYOUT_DEPTH`). A sale does not extend it.
    pub last_spendable_height: Option<u32>,
    /// Whether a confirmed share has spent it.
    pub spent: bool,
    /// Whether the next share could carry a transaction that spends it, when
    /// its script is satisfied.
    pub spendable: bool,
    /// Whether it is locked in a sale: its script is P2SH32, which on the
    /// share chain only the trading contract can spend.
    pub htlc_locked: bool,
    /// The payout right that sits on it. A right on a spent output stays
    /// there, since the transaction that spent it had no output to move it
    /// to, and its holder is still paid.
    pub payout_right: Option<PayoutRight>,
}

impl ShareOutput {
    /// The height that the share goes by when it moves, or why its holder
    /// cannot give it away in the share at `next_height`.
    pub(crate) fn height_to_move(&self, next_height: u32) -> Result<u32, &'static str> {
        let is_too_new = self
            .first_spendable_height
            .is_some_and(|first| first > next_height);
        if self.spent {
            Err("spent")
        } else if self.htlc_locked {
            Err("locked for a sale")
        } else if is_too_new {
            Err("too new")
        } else {
            let height = self.coinbase_root_height.ok_or("of unknown age")?;
            self.spendable.then_some(height).ok_or("expired")
        }
    }
}

/// The payout right of one share.
#[derive(Serialize)]
pub struct PayoutRight {
    /// The share whose payout it is.
    pub share_hash: String,
    pub share_height: u32,
    /// Share address of the miner of that share.
    pub owner: String,
    /// Share address of who holds the right: the owner until it is sold.
    pub holder: String,
    /// The address a found block pays for the share.
    pub payout_address: String,
    /// The share's own work as the payout window weighs it, as a decimal
    /// string: its exact work, or its parent's weak work when it was mined at
    /// the minimum difficulty. The holder is credited with it less the share's
    /// donation and fee, plus a part of the uncles and weak shares it carries
    /// (`weight` of `/miner`, which has 10 or more for one of work).
    pub share_work: String,
    /// Whether a block found by the next share would pay for this one, when
    /// that block builds on the same one as the tip share's. It would not
    /// while this share is immature, once the window has moved past it, or
    /// when its Bitcoin Cash block is not on the chain.
    pub paid_by_window: bool,
}

/// What a request looks for.
pub(crate) enum Lookup {
    /// The payout rights of `holder`, from `newest_height` down.
    Holder {
        holder: ShareOwner,
        newest_height: u32,
        limit: usize,
    },
    /// The payout rights of `holder` on these outputs, in their order.
    Chosen {
        holder: ShareOwner,
        outpoints: Vec<OutPoint>,
    },
    /// One output.
    Output(OutPoint),
}

impl Lookup {
    fn from_query(
        query: &ShareUtxosQuery,
        share_network: BchShareNetwork,
    ) -> Result<Self, ApiError> {
        let limit = query.limit.unwrap_or(MAX_NUM_SHARES_IN_RESPONSE);
        if !(1..=MAX_NUM_SHARES_IN_RESPONSE).contains(&limit) {
            return Err(ApiError::BadRequest(format!(
                "limit must be between 1 and {MAX_NUM_SHARES_IN_RESPONSE}, got {limit}"
            )));
        }
        match (
            given(query.address.as_deref()),
            given(query.outpoint.as_deref()),
        ) {
            (Some(address), None) => {
                let key = owner_key(address, share_network).map_err(ApiError::BadRequest)?;
                Ok(Lookup::Holder {
                    holder: ShareOwner::CashP2pkh(key),
                    newest_height: query.to.unwrap_or(u32::MAX),
                    limit: limit as usize,
                })
            }
            (None, Some(outpoint)) => outpoint.parse().map(Lookup::Output).map_err(|error| {
                ApiError::BadRequest(format!("Invalid outpoint '{outpoint}': {error}"))
            }),
            _ => Err(ApiError::BadRequest(
                "Give either address or outpoint".to_string(),
            )),
        }
    }
}

/// Returns the share chain outputs that carry an address's payout rights, or
/// the one output at an outpoint.
///
/// Reads the store on a blocking thread and answers 503 when the API is at
/// its store read limit.
pub(crate) async fn share_utxos(
    State(state): State<Arc<AppState>>,
    Query(query): Query<ShareUtxosQuery>,
) -> Result<Response, ApiError> {
    let share_network = state.app_config.cash_network.ok_or_else(|| {
        ApiError::NotFound("Only a Bitcoin Cash node has payout rights".to_string())
    })?;
    let lookup = Lookup::from_query(&query, share_network)?;
    let rights = rights_at_tip(&state).await?;

    let chain_store_handle = state.chain_store_handle.clone();
    let app_config = state.app_config.clone();
    run_store_read_json(&state.store_reads, move || {
        answer_at(&rights, &lookup, &chain_store_handle, &app_config)
    })
    .await
}

/// Who holds the payout right of each share, at the confirmed tip.
pub(crate) async fn rights_at_tip(state: &AppState) -> Result<Arc<ShareRightsSnapshot>, ApiError> {
    let window_source = state.pplns_window.as_ref().ok_or_else(|| {
        ApiError::NotFound("This node does not pay from the share chain PPLNS window".to_string())
    })?;
    let chain_store_handle = state.chain_store_handle.clone();
    let tip = run_store_read(&state.store_reads, move || {
        confirmed_tip(&chain_store_handle)
    })
    .await?;
    window_source
        .share_rights_at(tip, &state.chain_store_handle)
        .await
}

/// What [`share_utxos`] answers to `lookup`, for a page of the dashboard, with
/// the `rights` of [`rights_at_tip`].
pub(crate) async fn listing(
    state: &AppState,
    rights: Arc<ShareRightsSnapshot>,
    lookup: Lookup,
) -> Result<ShareUtxosResponse, ApiError> {
    let chain_store_handle = state.chain_store_handle.clone();
    let app_config = state.app_config.clone();
    run_store_read(&state.store_reads, move || {
        answer_at(&rights, &lookup, &chain_store_handle, &app_config)
    })
    .await
}

pub(crate) fn read_error(error: StoreError) -> ApiError {
    ApiError::ServerError(format!("Failed to read the share chain: {error}"))
}

/// Said when the share chain moved between two reads, and while a share is
/// confirmed by its header before the node has its body.
fn chain_changed() -> ApiError {
    ApiError::ServiceUnavailable(
        "The share chain changed or is still loading, retry shortly".to_string(),
    )
}

/// The confirmed tip now. The store reads the height of the tip and then the
/// share there, and a reorganisation to fewer shares in between leaves none
/// at that height.
fn confirmed_tip(chain_store_handle: &ChainStoreHandle) -> Result<BlockHash, ApiError> {
    chain_store_handle
        .get_chain_tip()
        .map_err(|error| match error {
            StoreError::NotFound(_) => chain_changed(),
            error => read_error(error),
        })
}

/// The answer to `lookup` at the tip `rights` were read at. The outputs are
/// read from the chain as it is now, so there is none once the tip is another
/// one: a right of the old tip on an output that the new one spent would pass
/// for a right that is frozen.
fn answer_at(
    rights: &ShareRightsSnapshot,
    lookup: &Lookup,
    chain_store_handle: &ChainStoreHandle,
    app_config: &AppConfig,
) -> Result<ShareUtxosResponse, ApiError> {
    let (total, outputs) = look_up(lookup, rights, chain_store_handle, app_config)?;
    if confirmed_tip(chain_store_handle)? != rights.anchor {
        return Err(chain_changed());
    }
    Ok(ShareUtxosResponse {
        fork: fork_identity(chain_store_handle, app_config),
        chain_tip_blockhash: rights.anchor.to_string(),
        chain_tip_height: rights.anchor_height,
        total,
        outputs,
    })
}

/// The outputs `lookup` asks for, and how many there are on every page.
fn look_up(
    lookup: &Lookup,
    rights: &ShareRightsSnapshot,
    chain_store_handle: &ChainStoreHandle,
    app_config: &AppConfig,
) -> Result<(usize, Vec<ShareOutput>), ApiError> {
    let output_at = |outpoint: OutPoint, right: Option<&ShareRightRecord>| {
        share_output(
            outpoint,
            right,
            rights.anchor_height,
            chain_store_handle,
            app_config,
        )
    };
    match lookup {
        Lookup::Holder {
            holder,
            newest_height,
            limit,
        } => {
            let held: Vec<&ShareRightRecord> = rights
                .records
                .iter()
                .filter(|right| right.holder == *holder)
                .collect();
            //* Every right sits on an output of the chain it was read from. One
            //* that is missing means that the chain was reorganised in between
            //* or that the share's body is still on its way.
            let outputs = held
                .iter()
                .filter(|right| right.share_height <= *newest_height)
                .take(*limit)
                .map(|right| output_at(right.outpoint, Some(right))?.ok_or_else(chain_changed))
                .collect::<Result<Vec<_>, _>>()?;
            Ok((held.len(), outputs))
        }
        Lookup::Chosen { holder, outpoints } => {
            let wanted: HashSet<&OutPoint> = outpoints.iter().collect();
            let held: HashMap<&OutPoint, &ShareRightRecord> = rights
                .records
                .iter()
                .filter(|right| right.holder == *holder && wanted.contains(&right.outpoint))
                .map(|right| (&right.outpoint, right))
                .collect();
            let outputs = outpoints
                .iter()
                .map(|outpoint| {
                    let right = held.get(outpoint).ok_or_else(|| {
                        ApiError::BadRequest(format!(
                            "The output {outpoint} holds no share of this address"
                        ))
                    })?;
                    output_at(*outpoint, Some(right))?.ok_or_else(chain_changed)
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok((outputs.len(), outputs))
        }
        Lookup::Output(outpoint) => {
            let right = rights
                .records
                .iter()
                .find(|right| right.outpoint == *outpoint);
            let output = output_at(*outpoint, right)?.ok_or_else(|| {
                ApiError::NotFound(format!(
                    "No confirmed share on this node has the output {outpoint}"
                ))
            })?;
            Ok((1, vec![output]))
        }
    }
}

/// The output at `outpoint` with the payout `right` that sits on it, as the
/// share after the one at `tip_height` finds it. `None` when no confirmed
/// share has it.
fn share_output(
    outpoint: OutPoint,
    right: Option<&ShareRightRecord>,
    tip_height: u32,
    chain_store_handle: &ChainStoreHandle,
    app_config: &AppConfig,
) -> Result<Option<ShareOutput>, ApiError> {
    let Some((_, height)) = chain_store_handle
        .get_confirmed_block_for_txid(&outpoint.txid)
        .map_err(read_error)?
    else {
        return Ok(None);
    };
    let (output, origin) = match chain_store_handle.get_output_with_origin(&outpoint) {
        Ok(found) => found,
        Err(StoreError::NotFound(_)) => return Ok(None),
        Err(error) => return Err(read_error(error)),
    };
    let spent = chain_store_handle
        .is_any_prevout_spent(&[outpoint])
        .map_err(read_error)?;
    //* The question share validation asks of every input of the next share.
    let depths = ChainDepths::BITCOIN_CASH;
    let next_height = tip_height.saturating_add(1);
    let prevout_check = chain_store_handle
        .check_prevouts(
            &[outpoint],
            next_height,
            next_height.saturating_sub(depths.payout_depth as u32),
            depths.coinbase_maturity,
        )
        .map_err(read_error)?;
    Ok(Some(ShareOutput {
        outpoint: outpoint.to_string(),
        height,
        units: output.value.to_sat(),
        script_pubkey: output.script_pubkey.to_hex_string(),
        coinbase_root_height: origin.coinbase_root_height(),
        first_spendable_height: origin.first_spendable_height(depths),
        last_spendable_height: origin.last_spendable_height(depths),
        spent,
        spendable: !spent && prevout_check == PrevoutCheck::Accepted,
        htlc_locked: p2sh32_hash(output.script_pubkey.as_bytes()).is_some(),
        payout_right: right.map(|right| payout_right(right, app_config)),
    }))
}

/// `right` as the wire shows it, with every address for this node's chain.
fn payout_right(right: &ShareRightRecord, app_config: &AppConfig) -> PayoutRight {
    PayoutRight {
        share_hash: right.share_hash.to_string(),
        share_height: right.share_height,
        owner: to_address_string(&right.owner, app_config.network, app_config.cash_network),
        holder: to_address_string(&right.holder, app_config.network, app_config.cash_network),
        payout_address: payout_address_string(&right.payout_address, app_config.cash_network),
        share_work: right.share_work.to_string(),
        paid_by_window: right.paid_by_window,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::endpoints::miner::MinerWindowSource;
    use crate::api::node_status::NodeWatch;
    use crate::api::server::MinerTerms;
    use crate::api::store_read::{MAX_CONCURRENT_STORE_READS, STORE_READ_WAIT, StoreReadLimit};
    use crate::api::test_utils::response_json;
    use bitcoin::hashes::Hash;
    use bitcoin::{
        Address, Amount, Network, PubkeyHash, ScriptBuf, Target, Transaction, TxIn, TxOut, Txid,
        absolute, transaction,
    };
    use p2poolv2_lib::accounting::payout::sharechain_pplns::PplnsWindow;
    use p2poolv2_lib::accounting::stats::metrics;
    use p2poolv2_lib::address::bch_share::{BchShareAddress, CashAddrType, encode_cashaddr};
    use p2poolv2_lib::config::{BitcoinCashNetwork, Chain, PayoutAddress};
    use p2poolv2_lib::monitoring_events::create_monitoring_event_channel;
    use p2poolv2_lib::node::actor::NodeHandle;
    use p2poolv2_lib::shares::bch_htlc::p2sh32_script;
    use p2poolv2_lib::shares::share_block::ShareBlock;
    use p2poolv2_lib::stratum::work::tracker::start_tracker_actor;
    use p2poolv2_lib::test_utils::{
        TestShareBlockBuilder, coinbase_outpoint, confirm_test_block, genesis_for_tests,
        setup_test_bitcoin_cash_chain_store_handle,
    };
    use serde_json::json;
    use std::sync::RwLock;
    use std::time::Duration;

    /// The key that mines shares 1 and 3, sells the first and locks the other
    /// up for a sale.
    const SELLER: [u8; 20] = [0x11; 20];
    /// The key that buys share 1.
    const BUYER: [u8; 20] = [0x22; 20];
    /// The key that mines shares 2 and 4.
    const MINER: [u8; 20] = [0x33; 20];
    /// The key every share names for its payout.
    const PAYOUT: [u8; 20] = [0x44; 20];

    fn share_address(key: [u8; 20]) -> String {
        BchShareAddress::new(BchShareNetwork::Regtest, key).encode()
    }

    fn wallet_address(key: [u8; 20]) -> String {
        encode_cashaddr("bchreg", CashAddrType::PayToPublicKeyHash, &key)
    }

    fn address_query(address: String) -> ShareUtxosQuery {
        ShareUtxosQuery {
            address: Some(address),
            ..ShareUtxosQuery::default()
        }
    }

    fn outpoint_query(outpoint: OutPoint) -> ShareUtxosQuery {
        ShareUtxosQuery {
            outpoint: Some(outpoint.to_string()),
            ..ShareUtxosQuery::default()
        }
    }

    fn mined_by(key: [u8; 20], parent: &ShareBlock, height: u32) -> TestShareBlockBuilder {
        let payout = Address::p2pkh(PubkeyHash::from_byte_array(PAYOUT), Network::Regtest);
        TestShareBlockBuilder::new()
            .prev_share_blockhash(parent.block_hash().to_string())
            .share_owner(ShareOwner::CashP2pkh(key))
            .payout_address(PayoutAddress::from(payout))
            .time(1_700_000_000 + height)
    }

    fn spend(inputs: &[OutPoint], outputs: &[(u64, ScriptBuf)]) -> Transaction {
        Transaction {
            version: transaction::Version::TWO,
            lock_time: absolute::LockTime::ZERO,
            input: inputs
                .iter()
                .map(|previous_output| TxIn {
                    previous_output: *previous_output,
                    ..TxIn::default()
                })
                .collect(),
            output: outputs
                .iter()
                .map(|(units, script_pubkey)| TxOut {
                    value: Amount::from_sat(*units),
                    script_pubkey: script_pubkey.clone(),
                })
                .collect(),
        }
    }

    /// A node on a chain of four shares above genesis, and those shares by
    /// height. Share 2 carries the sale of share 1: 0.4 of its units go to
    /// the buyer, with its payout right, and 0.6 back to the seller. Share 4
    /// carries a lock of share 3 in the trading contract, which burns the
    /// units of share 2 as a second input. That one has no output to move a
    /// right to. Each share has the work of a block, so the window of three
    /// blocks' work ends at share 2.
    async fn build_test_state() -> (Arc<AppState>, Vec<ShareBlock>, tempfile::TempDir) {
        let (chain_store_handle, temp_dir) =
            setup_test_bitcoin_cash_chain_store_handle(BitcoinCashNetwork::Regtest).await;
        let genesis = genesis_for_tests();
        chain_store_handle
            .init_or_setup_genesis(genesis.clone())
            .await
            .unwrap();
        let first = mined_by(SELLER, &genesis, 1).build();
        confirm_test_block(&chain_store_handle, &first).await;
        let sale = spend(
            &[coinbase_outpoint(&first)],
            &[
                (
                    40_000_000,
                    ScriptBuf::new_p2pkh(&PubkeyHash::from_byte_array(BUYER)),
                ),
                (
                    60_000_000,
                    ScriptBuf::new_p2pkh(&PubkeyHash::from_byte_array(SELLER)),
                ),
            ],
        );
        let second = mined_by(MINER, &first, 2).add_transaction(sale).build();
        confirm_test_block(&chain_store_handle, &second).await;
        let third = mined_by(SELLER, &second, 3).build();
        confirm_test_block(&chain_store_handle, &third).await;
        let lock = spend(
            &[coinbase_outpoint(&third), coinbase_outpoint(&second)],
            &[(100_000_000, p2sh32_script(&[0x77; 32]))],
        );
        let fourth = mined_by(MINER, &third, 4).add_transaction(lock).build();
        confirm_test_block(&chain_store_handle, &fourth).await;
        let mut window = PplnsWindow::new(Network::Regtest).for_chain(Chain::BitcoinCash);
        window.update(&chain_store_handle).unwrap();

        let metrics_temp = tempfile::tempdir().unwrap();
        let metrics_handle =
            metrics::start_metrics(metrics_temp.path().to_str().unwrap().to_string())
                .await
                .unwrap();
        let state = Arc::new(AppState {
            app_config: AppConfig {
                network: Network::Regtest,
                cash_network: Some(BchShareNetwork::Regtest),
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
            pplns_window: Some(Arc::new(MinerWindowSource::new(Arc::new(RwLock::new(
                window,
            ))))),
            out_of_band: None,
            store_reads: StoreReadLimit::new(MAX_CONCURRENT_STORE_READS, STORE_READ_WAIT),
            node_watch: NodeWatch::default(),
        });
        (state, vec![genesis, first, second, third, fourth], temp_dir)
    }

    /// The buyer of a share finds it under either spelling of the key, with
    /// what it bought, until when it can sell it on, and whom a block pays.
    #[tokio::test]
    async fn test_a_buyer_finds_the_right_it_bought() {
        let (state, shares, _temp_dir) = build_test_state().await;
        let tip = shares[4].block_hash();

        let by_wallet_address = share_utxos(
            State(Arc::clone(&state)),
            Query(address_query(wallet_address(BUYER))),
        )
        .await
        .unwrap();
        let by_share_address = share_utxos(
            State(Arc::clone(&state)),
            Query(address_query(share_address(BUYER))),
        )
        .await
        .unwrap();

        let answer = response_json(by_wallet_address).await;
        assert_eq!(answer, response_json(by_share_address).await);
        assert_eq!(
            answer["fork"],
            json!(fork_identity(&state.chain_store_handle, &state.app_config))
        );
        assert_eq!(answer["chain_tip_blockhash"], tip.to_string());
        assert_eq!(answer["chain_tip_height"], 4);
        assert_eq!(answer["total"], 1);
        assert_eq!(
            answer["outputs"],
            json!([{
                "outpoint": OutPoint::new(shares[2].transactions[1].compute_txid(), 0).to_string(),
                "height": 2,
                "units": 40_000_000,
                "script_pubkey": format!("76a914{}88ac", "22".repeat(20)),
                "coinbase_root_height": 1,
                "first_spendable_height": null,
                "last_spendable_height": 1 + ChainDepths::BITCOIN_CASH.payout_depth,
                "spent": false,
                "spendable": true,
                "htlc_locked": false,
                "payout_right": {
                    "share_hash": shares[1].block_hash().to_string(),
                    "share_height": 1,
                    "owner": share_address(SELLER),
                    "holder": share_address(BUYER),
                    "payout_address": wallet_address(BUYER),
                    "share_work": Target::from_compact(shares[1].header.bits).to_work().to_string(),
                    "paid_by_window": false,
                },
            }])
        );
    }

    /// A share locked up for a sale is the seller's until the buyer claims
    /// it, and is still paid where its miner said.
    #[tokio::test]
    async fn test_a_locked_share_stays_with_its_seller() {
        let (state, shares, _temp_dir) = build_test_state().await;

        let answer = response_json(
            share_utxos(State(state), Query(address_query(share_address(SELLER))))
                .await
                .unwrap(),
        )
        .await;

        assert_eq!(answer["total"], 1);
        let locked = &answer["outputs"][0];
        assert_eq!(
            locked["outpoint"],
            OutPoint::new(shares[4].transactions[1].compute_txid(), 0).to_string()
        );
        assert_eq!(locked["htlc_locked"], true);
        assert_eq!(locked["spent"], false);
        assert_eq!(locked["payout_right"]["share_height"], 3);
        assert_eq!(locked["payout_right"]["holder"], share_address(SELLER));
        assert_eq!(
            locked["payout_right"]["payout_address"],
            wallet_address(PAYOUT)
        );
    }

    /// Share 4 is newer than share 2, whose units were burned: its right
    /// stays on the spent output, and the miner is still paid for it. A page
    /// up to share 2 has it, and one up to share 1 has nothing.
    #[tokio::test]
    async fn test_pages_run_from_the_newest_share_down() {
        let (state, shares, _temp_dir) = build_test_state().await;
        let mut newest = address_query(share_address(MINER));
        newest.limit = Some(1);
        let mut up_to_it = address_query(share_address(MINER));
        up_to_it.to = Some(2);
        let mut below_it = address_query(share_address(MINER));
        below_it.to = Some(1);

        let newest = response_json(
            share_utxos(State(Arc::clone(&state)), Query(newest))
                .await
                .unwrap(),
        )
        .await;
        let up_to_it = response_json(
            share_utxos(State(Arc::clone(&state)), Query(up_to_it))
                .await
                .unwrap(),
        )
        .await;
        let below_it =
            response_json(share_utxos(State(state), Query(below_it)).await.unwrap()).await;

        assert_eq!(newest["total"], 2);
        assert_eq!(newest["outputs"].as_array().unwrap().len(), 1);
        assert_eq!(newest["outputs"][0]["payout_right"]["share_height"], 4);
        assert_eq!(newest["outputs"][0]["spent"], false);
        assert_eq!(up_to_it["total"], 2);
        assert_eq!(up_to_it["outputs"].as_array().unwrap().len(), 1);
        assert_eq!(up_to_it["outputs"][0]["payout_right"]["share_height"], 2);
        assert_eq!(
            up_to_it["outputs"][0]["outpoint"],
            coinbase_outpoint(&shares[2]).to_string()
        );
        assert_eq!(up_to_it["outputs"][0]["spent"], true);
        assert_eq!(up_to_it["outputs"][0]["spendable"], false);
        assert_eq!(below_it["total"], 2);
        assert_eq!(below_it["outputs"], json!([]));
    }

    /// The page that gives shares away asks for the ones its visitor ticked
    /// and names them in the line in that order.
    #[tokio::test]
    async fn test_chosen_shares_come_in_the_order_asked_for() {
        let (state, shares, _temp_dir) = build_test_state().await;
        let rights = rights_at_tip(&state).await.unwrap();
        let chosen = Lookup::Chosen {
            holder: ShareOwner::CashP2pkh(MINER),
            outpoints: vec![coinbase_outpoint(&shares[2]), coinbase_outpoint(&shares[4])],
        };

        let listed = listing(&state, rights, chosen).await.unwrap();

        let heights: Vec<u32> = listed
            .outputs
            .iter()
            .filter_map(|output| output.payout_right.as_ref())
            .map(|right| right.share_height)
            .collect();
        assert_eq!(heights, vec![2, 4]);
        assert_eq!(listed.total, 2);
        assert_eq!(listed.chain_tip_height, 4);
    }

    /// Share 3 is the seller's, and the rest of the sale in share 2 holds
    /// units without a payout right.
    #[tokio::test]
    async fn test_a_share_of_somebody_else_cannot_be_chosen() {
        let (state, shares, _temp_dir) = build_test_state().await;
        let of_the_seller = OutPoint::new(shares[4].transactions[1].compute_txid(), 0);
        let without_a_right = OutPoint::new(shares[2].transactions[1].compute_txid(), 1);

        let refused = refusal_of_choice(&state, MINER, of_the_seller).await;
        assert!(refused.contains(&of_the_seller.to_string()), "{refused}");
        let refused = refusal_of_choice(&state, SELLER, without_a_right).await;
        assert!(refused.contains(&without_a_right.to_string()), "{refused}");
    }

    /// Why `key` cannot choose the output at `outpoint`.
    async fn refusal_of_choice(state: &AppState, key: [u8; 20], outpoint: OutPoint) -> String {
        let rights = rights_at_tip(state).await.unwrap();
        let chosen = Lookup::Chosen {
            holder: ShareOwner::CashP2pkh(key),
            outpoints: vec![outpoint],
        };
        match listing(state, rights, chosen).await {
            Err(ApiError::BadRequest(reason)) => reason,
            other => panic!("not refused: {:?}", other.map(|listed| listed.total)),
        }
    }

    /// Why each share of the fixture cannot be given away now, in the words of
    /// the page that lists them.
    #[tokio::test]
    async fn test_what_keeps_a_share_from_moving() {
        let (state, _shares, _temp_dir) = build_test_state().await;
        let rights = rights_at_tip(&state).await.unwrap();
        let held_by = |key| Lookup::Holder {
            holder: ShareOwner::CashP2pkh(key),
            newest_height: u32::MAX,
            limit: 10,
        };
        let miners = listing(&state, Arc::clone(&rights), held_by(MINER))
            .await
            .unwrap();
        let sellers = listing(&state, Arc::clone(&rights), held_by(SELLER))
            .await
            .unwrap();
        let buyers = listing(&state, rights, held_by(BUYER)).await.unwrap();

        assert_eq!(miners.outputs[0].height_to_move(5), Err("too new"));
        assert_eq!(miners.outputs[1].height_to_move(5), Err("spent"));
        assert_eq!(
            sellers.outputs[0].height_to_move(5),
            Err("locked for a sale")
        );
        assert_eq!(buyers.outputs[0].height_to_move(5), Ok(1));
        let expired = ShareOutput {
            spendable: false,
            ..buyers.outputs.into_iter().next().unwrap()
        };
        assert_eq!(expired.height_to_move(5), Err("expired"));
        let without_its_history = ShareOutput {
            coinbase_root_height: None,
            last_spendable_height: None,
            ..expired
        };
        assert_eq!(without_its_history.height_to_move(5), Err("of unknown age"));
    }

    /// The store confirms shares before the window caches them. Who asks in
    /// between gets the whole list too: it is kept for as long as the newest
    /// of them is the tip.
    #[tokio::test]
    async fn test_shares_are_listed_before_the_window_caches_them() {
        let (state, shares, _temp_dir) = build_test_state().await;
        let fifth = mined_by(MINER, &shares[4], 5).build();
        confirm_test_block(&state.chain_store_handle, &fifth).await;
        let sixth = mined_by(MINER, &fifth, 6).build();
        confirm_test_block(&state.chain_store_handle, &sixth).await;

        let answer = response_json(
            share_utxos(State(state), Query(address_query(share_address(MINER))))
                .await
                .unwrap(),
        )
        .await;

        assert_eq!(answer["chain_tip_height"], 6);
        assert_eq!(answer["total"], 4);
        let newest = &answer["outputs"][0];
        assert_eq!(newest["outpoint"], coinbase_outpoint(&sixth).to_string());
        assert_eq!(newest["height"], 6);
        assert_eq!(
            newest["payout_right"]["share_hash"],
            sixth.block_hash().to_string()
        );
        assert_eq!(newest["payout_right"]["share_height"], 6);
        assert_eq!(newest["payout_right"]["holder"], share_address(MINER));
        let next = &answer["outputs"][1];
        assert_eq!(next["outpoint"], coinbase_outpoint(&fifth).to_string());
        assert_eq!(next["height"], 5);
        assert_eq!(
            next["payout_right"]["share_hash"],
            fifth.block_hash().to_string()
        );
        assert_eq!(next["payout_right"]["share_height"], 5);
        assert_eq!(answer["outputs"][2]["payout_right"]["share_height"], 4);
        assert_eq!(answer["outputs"][3]["payout_right"]["share_height"], 2);
    }

    /// Share 5 sells share 4. The right of the tip before, on the output that
    /// share 5 spent, would say that the miner keeps it for good.
    #[tokio::test]
    async fn test_rights_and_outputs_of_two_tips_are_never_mixed() {
        let (state, shares, _temp_dir) = build_test_state().await;
        let rights = state
            .pplns_window
            .as_ref()
            .unwrap()
            .share_rights_at(shares[4].block_hash(), &state.chain_store_handle)
            .await
            .unwrap();
        let sold = Lookup::Output(coinbase_outpoint(&shares[4]));
        let sale = spend(
            &[coinbase_outpoint(&shares[4])],
            &[(
                100_000_000,
                ScriptBuf::new_p2pkh(&PubkeyHash::from_byte_array(BUYER)),
            )],
        );
        let fifth = mined_by(SELLER, &shares[4], 5)
            .add_transaction(sale)
            .build();

        let before = answer_at(&rights, &sold, &state.chain_store_handle, &state.app_config);
        confirm_test_block(&state.chain_store_handle, &fifth).await;
        let after = answer_at(&rights, &sold, &state.chain_store_handle, &state.app_config);

        assert!(!before.unwrap().outputs[0].spent);
        assert!(matches!(after, Err(ApiError::ServiceUnavailable(_))));
    }

    /// Between the height of the tip and the share there the chain can lose
    /// that height. The store then answers as one without any share does, and
    /// the wallet has to ask again. The tip is read before the rights and once
    /// more after the outputs.
    #[tokio::test]
    async fn test_a_tip_that_is_gone_is_asked_for_again() {
        let (state, shares, _temp_dir) = build_test_state().await;
        let (without_shares, _empty_dir) =
            setup_test_bitcoin_cash_chain_store_handle(BitcoinCashNetwork::Regtest).await;
        let rights = state
            .pplns_window
            .as_ref()
            .unwrap()
            .share_rights_at(shares[4].block_hash(), &state.chain_store_handle)
            .await
            .unwrap();
        let no_rights = Lookup::Holder {
            holder: ShareOwner::CashP2pkh(PAYOUT),
            newest_height: u32::MAX,
            limit: 1,
        };

        let gone_after = answer_at(&rights, &no_rights, &without_shares, &state.app_config);
        let state = AppState {
            chain_store_handle: without_shares,
            ..Arc::unwrap_or_clone(state)
        };
        let gone_before = share_utxos(
            State(Arc::new(state)),
            Query(address_query(share_address(MINER))),
        )
        .await;

        assert!(matches!(gone_before, Err(ApiError::ServiceUnavailable(_))));
        assert!(matches!(gone_after, Err(ApiError::ServiceUnavailable(_))));
    }

    /// The change of a sale has no payout right, so only its outpoint finds
    /// it.
    #[tokio::test]
    async fn test_an_outpoint_finds_units_without_a_right() {
        let (state, shares, _temp_dir) = build_test_state().await;
        let change = OutPoint::new(shares[2].transactions[1].compute_txid(), 1);

        let answer = response_json(
            share_utxos(State(state), Query(outpoint_query(change)))
                .await
                .unwrap(),
        )
        .await;

        assert_eq!(answer["total"], 1);
        assert_eq!(answer["outputs"][0]["outpoint"], change.to_string());
        assert_eq!(answer["outputs"][0]["units"], 60_000_000);
        assert_eq!(answer["outputs"][0]["spendable"], true);
        assert!(answer["outputs"][0]["payout_right"].is_null());
    }

    /// The right on a sold share left its coinbase output, which is spent.
    #[tokio::test]
    async fn test_an_outpoint_finds_a_spent_output() {
        let (state, shares, _temp_dir) = build_test_state().await;

        let answer = response_json(
            share_utxos(
                State(state),
                Query(outpoint_query(coinbase_outpoint(&shares[1]))),
            )
            .await
            .unwrap(),
        )
        .await;

        assert_eq!(answer["outputs"][0]["height"], 1);
        assert_eq!(answer["outputs"][0]["spent"], true);
        assert_eq!(answer["outputs"][0]["spendable"], false);
        assert!(answer["outputs"][0]["payout_right"].is_null());
    }

    /// The node may hold a share that never became part of the chain, such as
    /// an uncle. Its outputs can never be spent, so they are not shown.
    #[tokio::test]
    async fn test_an_output_of_an_unconfirmed_share_is_not_found() {
        let (state, shares, _temp_dir) = build_test_state().await;
        let unconfirmed = mined_by(MINER, &shares[4], 5).build();
        state
            .chain_store_handle
            .add_share_block(unconfirmed.clone())
            .await
            .unwrap();

        let stored = share_utxos(
            State(Arc::clone(&state)),
            Query(outpoint_query(coinbase_outpoint(&unconfirmed))),
        )
        .await;
        let unknown = share_utxos(
            State(Arc::clone(&state)),
            Query(outpoint_query(OutPoint::new(Txid::all_zeros(), 0))),
        )
        .await;
        let past_the_last = share_utxos(
            State(state),
            Query(outpoint_query(OutPoint::new(
                shares[2].transactions[1].compute_txid(),
                2,
            ))),
        )
        .await;

        assert!(matches!(stored, Err(ApiError::NotFound(_))));
        assert!(matches!(unknown, Err(ApiError::NotFound(_))));
        assert!(matches!(past_the_last, Err(ApiError::NotFound(_))));
    }

    /// What the next share could spend: with share 4 as the output's origin,
    /// share 104 is the first and share 4 + `BCH_PAYOUT_DEPTH` the last.
    #[tokio::test]
    async fn test_spendable_asks_about_the_next_share() {
        let (state, shares, _temp_dir) = build_test_state().await;
        let depths = ChainDepths::BITCOIN_CASH;
        let first = 4 + depths.coinbase_maturity as u32;
        let last = 4 + depths.payout_depth as u32;
        let spendable_at_tip = |tip_height: u32| {
            share_output(
                coinbase_outpoint(&shares[4]),
                None,
                tip_height,
                &state.chain_store_handle,
                &state.app_config,
            )
            .unwrap()
            .unwrap()
            .spendable
        };

        assert!(!spendable_at_tip(first - 2));
        assert!(spendable_at_tip(first - 1));
        assert!(spendable_at_tip(last - 1));
        assert!(!spendable_at_tip(last));
    }

    #[test]
    fn test_a_request_names_one_thing_to_look_for() {
        let share_network = BchShareNetwork::Regtest;
        let nothing = address_query(" ".to_string());
        let mut both = address_query(share_address(MINER));
        both.outpoint = Some(OutPoint::new(Txid::all_zeros(), 0).to_string());
        let mut bad_outpoint = outpoint_query(OutPoint::null());
        bad_outpoint.outpoint = Some("no outpoint".to_string());
        let mut no_shares = address_query(share_address(MINER));
        no_shares.limit = Some(0);
        let mut too_many = address_query(share_address(MINER));
        too_many.limit = Some(MAX_NUM_SHARES_IN_RESPONSE + 1);
        let mut the_most = address_query(share_address(MINER));
        the_most.limit = Some(MAX_NUM_SHARES_IN_RESPONSE);

        assert!(matches!(
            Lookup::from_query(&nothing, share_network),
            Err(ApiError::BadRequest(_))
        ));
        assert!(matches!(
            Lookup::from_query(&both, share_network),
            Err(ApiError::BadRequest(_))
        ));
        assert!(matches!(
            Lookup::from_query(&bad_outpoint, share_network),
            Err(ApiError::BadRequest(_))
        ));
        assert!(matches!(
            Lookup::from_query(&address_query("no address".to_string()), share_network),
            Err(ApiError::BadRequest(_))
        ));
        assert!(matches!(
            Lookup::from_query(&no_shares, share_network),
            Err(ApiError::BadRequest(_))
        ));
        assert!(matches!(
            Lookup::from_query(&too_many, share_network),
            Err(ApiError::BadRequest(_))
        ));
        assert!(matches!(
            Lookup::from_query(&the_most, share_network),
            Ok(Lookup::Holder { limit: 100, .. })
        ));
    }

    #[tokio::test]
    async fn test_a_node_without_payout_rights_has_nothing_to_look_up() {
        let (state, _shares, _temp_dir) = build_test_state().await;
        let mut bitcoin = (*state).clone();
        bitcoin.app_config.cash_network = None;
        let mut hydrapool = (*state).clone();
        hydrapool.pplns_window = None;

        let on_bitcoin = share_utxos(
            State(Arc::new(bitcoin)),
            Query(address_query(share_address(MINER))),
        )
        .await;
        let on_hydrapool = share_utxos(
            State(Arc::new(hydrapool)),
            Query(address_query(share_address(MINER))),
        )
        .await;

        assert!(matches!(on_bitcoin, Err(ApiError::NotFound(_))));
        assert!(matches!(on_hydrapool, Err(ApiError::NotFound(_))));
    }

    #[tokio::test]
    async fn test_share_utxos_returns_503_when_store_reads_saturated() {
        let (state, _shares, _temp_dir) = build_test_state().await;
        //* One read slot with a short wait, held by the test, as when the
        //* API is already serving its limit of reads.
        let mut saturated = (*state).clone();
        saturated.store_reads = StoreReadLimit::new(1, Duration::from_millis(10));
        let _held = saturated
            .store_reads
            .permits()
            .acquire_owned()
            .await
            .unwrap();

        let result = share_utxos(
            State(Arc::new(saturated)),
            Query(address_query(share_address(MINER))),
        )
        .await;

        assert!(matches!(result, Err(ApiError::ServiceUnavailable(_))));
    }
}
