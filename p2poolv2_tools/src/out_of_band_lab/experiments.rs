// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! End-to-end out-of-band experiments run against a three-node regtest cluster.
//!
//! The service runs on `builder`, sends block proposals to `relay`, submits
//! double-spend proofs to `builder`'s P2P port, and measures block and proof
//! propagation to `far` (the shop node).

use crate::error::{ToolError, ToolResult};
use crate::out_of_band_lab::cluster::{
    ClusterEndpoints, rpc_client, wait_dsproof, wait_mempool_has, wait_tip_sync,
};
use crate::out_of_band_lab::report::{ExperimentRecord, LabReport};
use crate::out_of_band_lab::tx::{
    LabKey, NextBlock, anyone_can_spend_script, bad_unlock, build_block, burn_script, coinbase_tx,
    data_output, dust_tx, next_block_from_header, oversized_tx, refused_data_tx, spend,
    template_on,
};
use bitcoin::consensus::encode::{serialize, serialize_hex};
use bitcoin::{Amount, Block, Network, OutPoint, ScriptBuf, Transaction, TxOut, Txid};
use bitcoindrpc::{BitcoindRpcClient, BitcoindRpcError};
use hex::ToHex as _;
use p2poolv2_lib::config::BitcoinCashNetwork;
use p2poolv2_lib::out_of_band::bar::{BarSettings, Route};
use p2poolv2_lib::out_of_band::envelope::{EnvelopeSettings, Note, draw_key};
use p2poolv2_lib::out_of_band::held::DEFAULT_MAX_HELD_BYTES;
use p2poolv2_lib::out_of_band::kept::{DEFAULT_MAX_UNCHECKED_BYTES, DEFAULT_MAX_WAITING_BYTES};
use p2poolv2_lib::out_of_band::node::RpcOutOfBandNode;
use p2poolv2_lib::out_of_band::payload::Payload;
use p2poolv2_lib::out_of_band::proof::{DEFAULT_PROOF_MESSAGE, DoubleSpendProof, send_proofs};
use p2poolv2_lib::out_of_band::proposal::{canonical_order, proposal_block};
use p2poolv2_lib::out_of_band::rules::DEFAULT_MAX_INPUTS;
use p2poolv2_lib::out_of_band::service::{
    OutOfBandHandle, OutOfBandSettings, Refused, run_out_of_band,
};
use p2poolv2_lib::out_of_band::template::Room;
use p2poolv2_lib::shares::bch_asert::BCH_COINBASE_MATURITY_TICKS;
use p2poolv2_lib::stratum::node_p2p_listener::network_magic;
use p2poolv2_lib::stratum::work::block_template::BlockTemplate;
use p2poolv2_lib::stratum::work::notify::NotifyCmd;
use p2poolv2_lib::stratum::work::tracker::CoinbaseSize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;

const WAIT_TIMEOUT: Duration = Duration::from_secs(30);
const BURNED_SAT: u64 = 100_000;
const STANDARD_FEE_SAT: u64 = 10_000;

struct Bench {
    endpoints: ClusterEndpoints,
    builder_client: BitcoindRpcClient,
    relay_client: BitcoindRpcClient,
    far_client: BitcoindRpcClient,
    min_block_time: u32,
    key: LabKey,
    handle: OutOfBandHandle,
    input: mpsc::Sender<NotifyCmd>,
    output: mpsc::Receiver<NotifyCmd>,
    coins: Vec<OutPoint>,
    coin_value: u64,
    fee: u64,
}

pub(crate) fn ensure(condition: bool, message: impl Into<String>) -> ToolResult<()> {
    if condition {
        Ok(())
    } else {
        Err(ToolError::message(message))
    }
}

impl Bench {
    async fn call_client(
        client: &BitcoindRpcClient,
        method: &str,
        params: Vec<Value>,
    ) -> ToolResult<Value> {
        client
            .request(method, params)
            .await
            .map_err(|source| ToolError::Rpc {
                method: method.to_string(),
                source,
            })
    }

    async fn next_on(&self, client: &BitcoindRpcClient) -> ToolResult<NextBlock> {
        let tip = Self::call_client(client, "getbestblockhash", Vec::new()).await?;
        let header =
            Self::call_client(client, "getblockheader", vec![tip.clone(), json!(true)]).await?;
        Ok(next_block_from_header(&tip, &header, self.min_block_time))
    }

    async fn submit_block(&self, block: &Block) -> ToolResult<()> {
        let verdict = Self::call_client(
            &self.builder_client,
            "submitblock",
            vec![json!(serialize_hex(block))],
        )
        .await?;
        ensure(
            verdict.is_null(),
            format!("builder rejected block {}: {verdict}", block.block_hash()),
        )
    }

    async fn submit_block_and_wait(&self, block: &Block) -> ToolResult<(u64, u64)> {
        self.submit_block(block).await?;
        let hash = block.block_hash().to_string();
        let relay_delay = wait_tip_sync(&self.endpoints.relay_rpc, &hash, WAIT_TIMEOUT).await?;
        let far_delay = wait_tip_sync(&self.endpoints.far_rpc, &hash, WAIT_TIMEOUT).await?;
        Ok((
            u64::try_from(relay_delay.as_millis()).unwrap_or(u64::MAX),
            u64::try_from(far_delay.as_millis()).unwrap_or(u64::MAX),
        ))
    }

    async fn mine_empty(&self, tag: &str) -> ToolResult<()> {
        let next = self.next_on(&self.builder_client).await?;
        let _ = self.submit_block_and_wait(&empty_block(&next, tag)).await?;
        Ok(())
    }

    /// Mine empty blocks until a coinbase at `coin_ticks` can be spent in the
    /// next block: 100 ten-minute or 1,000 one-minute blocks. Returns the
    /// next block's interval.
    async fn mature(&self, coin_ticks: i64) -> ToolResult<i64> {
        loop {
            let next = self.next_on(&self.builder_client).await?;
            if next.ticks - coin_ticks >= BCH_COINBASE_MATURITY_TICKS {
                let tip = next.previous.to_string();
                wait_tip_sync(&self.endpoints.relay_rpc, &tip, WAIT_TIMEOUT).await?;
                wait_tip_sync(&self.endpoints.far_rpc, &tip, WAIT_TIMEOUT).await?;
                return Ok(next.interval);
            }
            self.submit_block(&empty_block(&next, "mature")).await?;
        }
    }

    async fn recv_cmd(&mut self) -> ToolResult<NotifyCmd> {
        tokio::time::timeout(WAIT_TIMEOUT, self.output.recv())
            .await
            .map_err(|_| ToolError::message("out-of-band service sent no template command"))?
            .ok_or_else(|| ToolError::message("out-of-band service stopped"))
    }

    /// Send the service a template on the builder's tip. Returns it and the
    /// first command the service answers it with.
    async fn feed_template(&mut self) -> ToolResult<(NextBlock, Arc<BlockTemplate>, NotifyCmd)> {
        let next = self.next_on(&self.builder_client).await?;
        let plain = Arc::new(template_on(&next));
        self.input
            .send(NotifyCmd::SendToAll {
                template: Arc::clone(&plain),
            })
            .await
            .map_err(|_| ToolError::message("out-of-band input channel closed"))?;
        let answer = self.recv_cmd().await?;
        Ok((next, plain, answer))
    }

    /// Send the service a template that it passes on plain.
    async fn feed_plain_template(&mut self) -> ToolResult<(NextBlock, Arc<BlockTemplate>)> {
        let (next, plain, _passed_on) = self.feed_template().await?;
        Ok((next, plain))
    }

    async fn assert_refused_by_all_nodes(&self, tx: &Transaction) -> ToolResult<()> {
        let hex = serialize_hex(tx);
        for (name, client) in [
            ("builder", &self.builder_client),
            ("relay", &self.relay_client),
            ("far", &self.far_client),
        ] {
            if client
                .request::<Value>("sendrawtransaction", vec![json!(hex)])
                .await
                .is_ok()
            {
                return Err(ToolError::message(format!(
                    "{name} unexpectedly accepted non-standard tx {}",
                    tx.compute_txid()
                )));
            }
        }
        Ok(())
    }

    async fn broadcast_and_wait_builder(&self, tx: &Transaction) -> ToolResult<u64> {
        let txid = tx.compute_txid().to_string();
        let taken = Self::call_client(
            &self.far_client,
            "sendrawtransaction",
            vec![json!(serialize_hex(tx))],
        )
        .await?;
        if taken.as_str() != Some(txid.as_str()) {
            return Err(ToolError::message(format!(
                "far returned unexpected txid {taken} for {txid}"
            )));
        }
        let relay_delay =
            wait_mempool_has(&self.endpoints.builder_rpc, &txid, WAIT_TIMEOUT).await?;
        Ok(u64::try_from(relay_delay.as_millis()).unwrap_or(u64::MAX))
    }

    async fn confirm_output(&self, txid: Txid, vout: u32) -> ToolResult<()> {
        let answer = Self::call_client(
            &self.far_client,
            "gettxout",
            vec![json!(txid.to_string()), json!(vout), json!(false)],
        )
        .await?;
        if answer["confirmations"].as_u64() != Some(1) {
            return Err(ToolError::message(format!(
                "far did not see {txid}:{vout} confirmed with 1 confirmation: {answer}"
            )));
        }
        Ok(())
    }

    async fn commit_for(
        &self,
        commit_coin: OutPoint,
        payload: &Transaction,
        expiry: u32,
    ) -> Transaction {
        let note = Note {
            id: payload.compute_txid(),
            size: u32::try_from(serialize(payload).len()).expect("size fits u32"),
            expiry,
        };
        spend(
            commit_coin,
            vec![
                TxOut {
                    value: Amount::from_sat(BURNED_SAT),
                    script_pubkey: note.script(),
                },
                TxOut {
                    value: Amount::from_sat(self.coin_value - BURNED_SAT - STANDARD_FEE_SAT),
                    script_pubkey: anyone_can_spend_script(),
                },
            ],
        )
    }
}

/// A block on `next` with no transactions, its reward sent to nobody.
fn empty_block(next: &NextBlock, tag: &str) -> Block {
    let coinbase = coinbase_tx(
        next.height,
        vec![TxOut {
            value: Amount::from_sat(next.coinbase_value),
            script_pubkey: burn_script(),
        }],
        tag,
    );
    build_block(next, coinbase, Vec::new())
}

fn template_txids(template: &BlockTemplate) -> Vec<String> {
    template
        .transactions
        .iter()
        .map(|entry| entry.txid.clone())
        .collect()
}

fn check_dsproof_score(value: &Value, expected: f64, label: &str) -> ToolResult<()> {
    let actual = value
        .as_f64()
        .ok_or_else(|| ToolError::message(format!("{label}: missing numeric score in {value}")))?;
    if (actual - expected).abs() > 1e-9 {
        return Err(ToolError::message(format!(
            "{label}: expected dsproofscore {expected}, got {actual}"
        )));
    }
    Ok(())
}

/// Run all ten out-of-band lab experiments against `endpoints`.
pub async fn run_all(endpoints: &ClusterEndpoints, upgrade_2027: bool) -> ToolResult<LabReport> {
    let key = LabKey::generate();
    let scripts: Vec<ScriptBuf> = vec![
        anyone_can_spend_script(), // 0: exp1
        anyone_can_spend_script(), // 1: exp2 dust
        anyone_can_spend_script(), // 2: exp2 oversized
        anyone_can_spend_script(), // 3: exp3 valid
        anyone_can_spend_script(), // 4: exp3 bad
        anyone_can_spend_script(), // 5: exp4 package
        anyone_can_spend_script(), // 6: exp4 held parent
        anyone_can_spend_script(), // 7: exp5 commit on-time
        anyone_can_spend_script(), // 8: exp5 commit late
        anyone_can_spend_script(), // 9: exp5 payload on-time
        anyone_can_spend_script(), // 10: exp5 payload late
        anyone_can_spend_script(), // 11: exp6 commit a
        anyone_can_spend_script(), // 12: exp6 commit b
        anyone_can_spend_script(), // 13: exp6 commit c
        anyone_can_spend_script(), // 14: exp6 payload
        anyone_can_spend_script(), // 15: exp7 reorg
        key.p2pkh_script(),        // 16: exp8 p2pkh
        anyone_can_spend_script(), // 17: exp9 commit
        key.p2pkh_script(),        // 18: exp9 p2pkh
        key.p2pkh_script(),        // 19: exp10 rules p2pkh
        key.p2pkh_script(),        // 20: exp10 conflict p2pkh
    ];

    let (proofs_tx, proofs_rx) = mpsc::channel(16);
    let proof_task = tokio::spawn(send_proofs(
        proofs_rx,
        endpoints.builder_p2p.clone(),
        network_magic(Some(BitcoinCashNetwork::Regtest), Network::Regtest),
        DEFAULT_PROOF_MESSAGE.to_string(),
    ));
    let node_adapter = Arc::new(
        RpcOutOfBandNode::new(&endpoints.builder_rpc, &endpoints.relay_rpc).map_err(|source| {
            ToolError::Rpc {
                method: "RpcOutOfBandNode::new".to_string(),
                source,
            }
        })?,
    );
    let settings = OutOfBandSettings {
        bar: BarSettings::default(),
        room: Room::default(),
        max_inputs: DEFAULT_MAX_INPUTS,
        max_held_bytes: DEFAULT_MAX_HELD_BYTES,
        max_waiting_bytes: DEFAULT_MAX_WAITING_BYTES,
        max_unchecked_bytes: DEFAULT_MAX_UNCHECKED_BYTES,
        network: BitcoinCashNetwork::Regtest,
        envelope: EnvelopeSettings::default(),
        coinbase_size: CoinbaseSize::default(),
    };
    let (handle, commands) = OutOfBandHandle::new();
    let (input, service_input) = mpsc::channel(32);
    let (service_output, output) = mpsc::channel(32);
    let service_task = tokio::spawn(run_out_of_band(
        node_adapter,
        settings,
        service_input,
        service_output,
        commands,
        Some(proofs_tx),
        None,
    ));

    let min_block_time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .saturating_sub(3_600) as u32;
    let mut bench = Bench {
        endpoints: endpoints.clone(),
        builder_client: rpc_client(&endpoints.builder_rpc)?,
        relay_client: rpc_client(&endpoints.relay_rpc)?,
        far_client: rpc_client(&endpoints.far_rpc)?,
        min_block_time,
        key,
        handle,
        input,
        output,
        coins: Vec::new(),
        coin_value: 0,
        fee: 0,
    };

    // Fund and mature all experiment coins in a single coinbase.
    let funding_next = bench.next_on(&bench.builder_client).await?;
    let coin_value = funding_next.coinbase_value / scripts.len() as u64;
    let outputs: Vec<TxOut> = scripts
        .into_iter()
        .map(|script_pubkey| TxOut {
            value: Amount::from_sat(coin_value),
            script_pubkey,
        })
        .collect();
    let funding_cb = coinbase_tx(funding_next.height, outputs, "oob-lab-fund");
    let funding_txid = funding_cb.compute_txid();
    let funding_block = build_block(&funding_next, funding_cb, Vec::new());
    let _ = bench.submit_block_and_wait(&funding_block).await?;
    let block_interval_secs = bench.mature(funding_next.ticks).await?;
    bench.coins = (0..21)
        .map(|index| OutPoint::new(funding_txid, index))
        .collect();
    bench.coin_value = coin_value;
    bench.fee = coin_value / 4;

    let mut experiments = Vec::with_capacity(10);
    experiments.push(
        run_one(
            "refused_op_return_mined_and_propagated",
            exp_op_return(&mut bench),
        )
        .await,
    );
    experiments.push(
        run_one(
            "dust_and_oversized_payloads",
            exp_dust_and_oversized(&mut bench),
        )
        .await,
    );
    experiments.push(
        run_one(
            "proposal_fee_and_script_boundaries",
            exp_proposal_boundaries(&mut bench),
        )
        .await,
    );
    experiments.push(run_one("package_all_or_nothing", exp_package(&mut bench)).await);
    experiments.push(
        run_one(
            "envelope_commit_burn_and_deadlines",
            exp_envelope_burn_and_deadline(&mut bench),
        )
        .await,
    );
    experiments.push(
        run_one(
            "same_block_rival_envelopes_draw",
            exp_rival_envelopes_draw(&mut bench),
        )
        .await,
    );
    experiments.push(run_one("reorg_reholds_mined_payload", exp_reorg_rehold(&mut bench)).await);
    experiments.push(
        run_one(
            "public_spend_dsproof_relay_to_shop",
            exp_dsproof_held_first(&mut bench),
        )
        .await,
    );
    experiments.push(
        run_one(
            "payment_first_envelope_dsproof_relay",
            exp_dsproof_payment_first(&mut bench),
        )
        .await,
    );
    experiments.push(
        run_one(
            "sighash_utxos_refused_and_no_dsproof",
            exp_sighash_utxos(&mut bench),
        )
        .await,
    );

    drop(bench);
    let _ = tokio::time::timeout(Duration::from_secs(5), service_task).await;
    proof_task.abort();
    let _ = proof_task.await;

    Ok(LabReport {
        node_version: endpoints.node_version.clone(),
        upgrade_2027,
        block_interval_secs,
        experiments,
    })
}

async fn run_one(
    name: &str,
    future: impl std::future::Future<Output = ToolResult<(BTreeMap<String, Value>, String)>>,
) -> ExperimentRecord {
    let started = Instant::now();
    match future.await {
        Ok((metrics, note)) => ExperimentRecord::passed(
            name,
            u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            metrics,
            note,
        ),
        Err(error) => ExperimentRecord::failed(
            name,
            u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            error.to_string(),
        ),
    }
}

async fn exp_op_return(bench: &mut Bench) -> ToolResult<(BTreeMap<String, Value>, String)> {
    let tx = refused_data_tx(bench.coins[0], bench.coin_value, bench.fee);
    bench.assert_refused_by_all_nodes(&tx).await?;
    let (next, plain) = bench.feed_plain_template().await?;
    let accepted = bench
        .handle
        .submit(vec![serialize(&tx)], Route::Local)
        .await
        .map_err(|err| ToolError::message(err.to_string()))?;
    let NotifyCmd::SendToAll { template: filled } = bench.recv_cmd().await? else {
        return Err(ToolError::message("expected filled template"));
    };
    ensure(
        template_txids(&filled) == vec![tx.compute_txid().to_string()]
            && filled.coinbasevalue == plain.coinbasevalue + bench.fee,
        "unexpected filled template contents",
    )?;
    let decoded = filled
        .decode_transactions()
        .map_err(|err| ToolError::message(err.to_string()))?;
    let block = build_block(
        &next,
        coinbase_tx(
            next.height,
            vec![TxOut {
                value: Amount::from_sat(filled.coinbasevalue),
                script_pubkey: burn_script(),
            }],
            "oob-exp1",
        ),
        decoded,
    );
    let (relay_ms, far_ms) = bench.submit_block_and_wait(&block).await?;
    bench.confirm_output(tx.compute_txid(), 1).await?;

    let mut metrics = BTreeMap::new();
    metrics.insert("tx_bytes".to_string(), json!(accepted.size));
    metrics.insert("check_ms".to_string(), json!(accepted.check_ms));
    metrics.insert("relay_ms".to_string(), json!(relay_ms));
    metrics.insert("far_ms".to_string(), json!(far_ms));
    Ok((
        metrics,
        "refused by all 3 nodes, mined and synced to far".to_string(),
    ))
}

async fn exp_dust_and_oversized(
    bench: &mut Bench,
) -> ToolResult<(BTreeMap<String, Value>, String)> {
    let dust = dust_tx(bench.coins[1], bench.coin_value, bench.fee);
    let oversized = oversized_tx(bench.coins[2], bench.coin_value, bench.fee);
    bench.assert_refused_by_all_nodes(&dust).await?;
    bench.assert_refused_by_all_nodes(&oversized).await?;

    let (next, plain) = bench.feed_plain_template().await?;
    let dust_acc = bench
        .handle
        .submit(vec![serialize(&dust)], Route::Local)
        .await
        .map_err(|err| ToolError::message(err.to_string()))?;
    let _ = bench.recv_cmd().await?;
    let big_acc = bench
        .handle
        .submit(vec![serialize(&oversized)], Route::Local)
        .await
        .map_err(|err| ToolError::message(err.to_string()))?;
    let NotifyCmd::SendToAll { template: filled } = bench.recv_cmd().await? else {
        return Err(ToolError::message("expected filled template"));
    };
    ensure(
        filled.coinbasevalue == plain.coinbasevalue + bench.fee * 2,
        "expected both fees in template",
    )?;
    let decoded = filled
        .decode_transactions()
        .map_err(|err| ToolError::message(err.to_string()))?;
    let block = build_block(
        &next,
        coinbase_tx(
            next.height,
            vec![TxOut {
                value: Amount::from_sat(filled.coinbasevalue),
                script_pubkey: burn_script(),
            }],
            "oob-exp2",
        ),
        decoded,
    );
    let (relay_ms, far_ms) = bench.submit_block_and_wait(&block).await?;
    bench.confirm_output(dust.compute_txid(), 0).await?;
    bench.confirm_output(oversized.compute_txid(), 0).await?;

    let mut metrics = BTreeMap::new();
    metrics.insert("dust_check_ms".to_string(), json!(dust_acc.check_ms));
    metrics.insert("oversized_bytes".to_string(), json!(big_acc.size));
    metrics.insert("oversized_check_ms".to_string(), json!(big_acc.check_ms));
    metrics.insert("relay_ms".to_string(), json!(relay_ms));
    metrics.insert("far_ms".to_string(), json!(far_ms));
    Ok((
        metrics,
        "1-sat dust and >100 kB tx mined and synced to far".to_string(),
    ))
}

async fn exp_proposal_boundaries(
    bench: &mut Bench,
) -> ToolResult<(BTreeMap<String, Value>, String)> {
    let (_next, plain) = bench.feed_plain_template().await?;
    let valid = refused_data_tx(bench.coins[3], bench.coin_value, bench.fee);
    let mut bad = refused_data_tx(bench.coins[4], bench.coin_value, bench.fee);
    bad.input[0].script_sig = bad_unlock();

    match bench
        .handle
        .submit(vec![serialize(&bad)], Route::Local)
        .await
    {
        Err(Refused::Invalid(_)) => {}
        other => {
            return Err(ToolError::message(format!(
                "expected invalid refusal for bad script, got {other:?}"
            )));
        }
    }

    let exact = proposal_block(&plain, vec![valid.clone()], plain.coinbasevalue + bench.fee)
        .map_err(|err| ToolError::message(err.to_string()))?;
    bench
        .relay_client
        .validate_block_proposal(&exact)
        .await
        .map_err(|err| ToolError::message(format!("exact proposal failed: {err}")))?;
    let over = proposal_block(&plain, vec![valid], plain.coinbasevalue + bench.fee + 1)
        .map_err(|err| ToolError::message(err.to_string()))?;
    let over_reason = match bench.relay_client.validate_block_proposal(&over).await {
        Err(BitcoindRpcError::ProposalRejected { reason }) if reason.contains("bad-cb-amount") => {
            reason
        }
        other => {
            return Err(ToolError::message(format!(
                "expected bad-cb-amount for +1 sat proposal, got {other:?}"
            )));
        }
    };

    let mut metrics = BTreeMap::new();
    metrics.insert("exact_fee_sat".to_string(), json!(bench.fee));
    metrics.insert("over_rejection".to_string(), json!(over_reason));
    Ok((
        metrics,
        "bad script refused; +1 sat over fee rejected with bad-cb-amount".to_string(),
    ))
}

async fn exp_package(bench: &mut Bench) -> ToolResult<(BTreeMap<String, Value>, String)> {
    let (next, _plain) = bench.feed_plain_template().await?;
    let parent = refused_data_tx(bench.coins[5], bench.coin_value, 0);
    let child = refused_data_tx(
        OutPoint::new(parent.compute_txid(), 1),
        bench.coin_value,
        bench.fee,
    );
    ensure(
        matches!(
            bench
                .handle
                .submit(vec![serialize(&child), serialize(&parent)], Route::Local)
                .await,
            Err(Refused::NotAPayload(_))
        ),
        "child-first package was not refused",
    )?;
    let overspend_child = spend(
        OutPoint::new(parent.compute_txid(), 1),
        vec![
            data_output(),
            TxOut {
                value: Amount::from_sat(bench.coin_value + 1),
                script_pubkey: anyone_can_spend_script(),
            },
        ],
    );
    ensure(
        matches!(
            bench
                .handle
                .submit(
                    vec![serialize(&parent), serialize(&overspend_child)],
                    Route::Local,
                )
                .await,
            Err(Refused::Invalid(_))
        ),
        "overspending child was not refused",
    )?;
    let expected_id = Payload::from_transactions(vec![parent.clone(), child.clone()])
        .map_err(|err| ToolError::message(err.to_string()))?
        .id();
    let accepted = bench
        .handle
        .submit(vec![serialize(&parent), serialize(&child)], Route::Local)
        .await
        .map_err(|err| ToolError::message(err.to_string()))?;
    ensure(
        accepted.id == expected_id && accepted.fee == bench.fee,
        "unexpected package id or fee",
    )?;
    let NotifyCmd::SendToAll { template: filled } = bench.recv_cmd().await? else {
        return Err(ToolError::message("expected filled template for package"));
    };
    let mut ctor = vec![parent.clone(), child.clone()];
    canonical_order(&mut ctor);
    let expected_order: Vec<String> = ctor
        .iter()
        .map(|tx| tx.compute_txid().to_string())
        .collect();
    ensure(
        template_txids(&filled) == expected_order,
        "package not placed in canonical order",
    )?;
    let decoded = filled
        .decode_transactions()
        .map_err(|err| ToolError::message(err.to_string()))?;
    let block = build_block(
        &next,
        coinbase_tx(
            next.height,
            vec![TxOut {
                value: Amount::from_sat(filled.coinbasevalue),
                script_pubkey: burn_script(),
            }],
            "oob-exp4",
        ),
        decoded,
    );
    let (relay_ms, far_ms) = bench.submit_block_and_wait(&block).await?;
    bench.confirm_output(child.compute_txid(), 1).await?;

    // Held parent blocks a package reusing it, without double-counting fees.
    let (_next_after, _plain_after) = bench.feed_plain_template().await?;
    let parent_two = refused_data_tx(bench.coins[6], bench.coin_value, bench.fee);
    let child_two = refused_data_tx(
        OutPoint::new(parent_two.compute_txid(), 1),
        bench.coin_value - bench.fee,
        bench.fee,
    );
    bench
        .handle
        .submit(vec![serialize(&parent_two)], Route::Local)
        .await
        .map_err(|err| ToolError::message(err.to_string()))?;
    let _ = bench.recv_cmd().await?;
    ensure(
        matches!(
            bench
                .handle
                .submit(
                    vec![serialize(&parent_two), serialize(&child_two)],
                    Route::Local,
                )
                .await,
            Err(Refused::Held(_))
        ),
        "package reusing held parent was not refused",
    )?;
    // Mine parent_two so the next experiment starts with an empty held set.
    // It passed on this tip, so the next template comes with it in at once.
    let (next_clean, _plain_clean, answer) = bench.feed_template().await?;
    let NotifyCmd::SendToAll {
        template: clean_fill,
    } = answer
    else {
        return Err(ToolError::message(
            "expected filled template for parent_two",
        ));
    };
    ensure(
        template_txids(&clean_fill) == vec![parent_two.compute_txid().to_string()],
        "a payload that passed on this tip was not in the next template at once",
    )?;
    let clean_decoded = clean_fill
        .decode_transactions()
        .map_err(|err| ToolError::message(err.to_string()))?;
    let clean_block = build_block(
        &next_clean,
        coinbase_tx(
            next_clean.height,
            vec![TxOut {
                value: Amount::from_sat(clean_fill.coinbasevalue),
                script_pubkey: burn_script(),
            }],
            "oob-exp4-clean",
        ),
        clean_decoded,
    );
    let _ = bench.submit_block_and_wait(&clean_block).await?;

    let mut metrics = BTreeMap::new();
    metrics.insert("package_bytes".to_string(), json!(accepted.size));
    metrics.insert("package_check_ms".to_string(), json!(accepted.check_ms));
    metrics.insert("relay_ms".to_string(), json!(relay_ms));
    metrics.insert("far_ms".to_string(), json!(far_ms));
    Ok((
        metrics,
        "0-fee parent and paying child mined together in CTOR order".to_string(),
    ))
}

async fn exp_envelope_burn_and_deadline(
    bench: &mut Bench,
) -> ToolResult<(BTreeMap<String, Value>, String)> {
    let payload_on_time = refused_data_tx(bench.coins[9], bench.coin_value, bench.fee);
    let payload_late = refused_data_tx(bench.coins[10], bench.coin_value, bench.fee);
    let next = bench.next_on(&bench.builder_client).await?;
    let expiry = u32::try_from(next.height).expect("height fits u32") + 10;

    let commit_on_time = bench
        .commit_for(bench.coins[7], &payload_on_time, expiry)
        .await;
    let commit_relay_ms = bench.broadcast_and_wait_builder(&commit_on_time).await?;
    let commit_block = build_block(
        &next,
        coinbase_tx(
            next.height,
            vec![TxOut {
                value: Amount::from_sat(next.coinbase_value),
                script_pubkey: burn_script(),
            }],
            "oob-exp5-commit",
        ),
        vec![commit_on_time.clone()],
    );
    let _ = bench.submit_block_and_wait(&commit_block).await?;

    let burned_out = Bench::call_client(
        &bench.builder_client,
        "gettxout",
        vec![
            json!(commit_on_time.compute_txid().to_string()),
            json!(0),
            json!(false),
        ],
    )
    .await?;
    ensure(burned_out.is_null(), "burned output 0 entered the UTXO set")?;

    let (next_reveal, _plain) = bench.feed_plain_template().await?;
    let accepted = bench
        .handle
        .submit(vec![serialize(&payload_on_time)], Route::Envelope)
        .await
        .map_err(|err| ToolError::message(err.to_string()))?;
    let NotifyCmd::SendToAll { template: filled } = bench.recv_cmd().await? else {
        return Err(ToolError::message("expected filled template for envelope"));
    };
    let decoded = filled
        .decode_transactions()
        .map_err(|err| ToolError::message(err.to_string()))?;
    let reveal_block = build_block(
        &next_reveal,
        coinbase_tx(
            next_reveal.height,
            vec![TxOut {
                value: Amount::from_sat(filled.coinbasevalue),
                script_pubkey: burn_script(),
            }],
            "oob-exp5-reveal",
        ),
        decoded,
    );
    let (relay_ms, far_ms) = bench.submit_block_and_wait(&reveal_block).await?;
    bench
        .confirm_output(payload_on_time.compute_txid(), 1)
        .await?;

    // Second commit whose bytes arrive one block too late.
    let next_late = bench.next_on(&bench.builder_client).await?;
    let commit_late = bench
        .commit_for(bench.coins[8], &payload_late, expiry + 10)
        .await;
    let _ = bench.broadcast_and_wait_builder(&commit_late).await?;
    let late_block = build_block(
        &next_late,
        coinbase_tx(
            next_late.height,
            vec![TxOut {
                value: Amount::from_sat(next_late.coinbase_value),
                script_pubkey: burn_script(),
            }],
            "oob-exp5-late-commit",
        ),
        vec![commit_late],
    );
    let _ = bench.submit_block_and_wait(&late_block).await?;
    bench.mine_empty("oob-exp5-miss-deadline").await?;
    let _ = bench.feed_plain_template().await?;
    ensure(
        matches!(
            bench
                .handle
                .submit(vec![serialize(&payload_late)], Route::Envelope)
                .await,
            Err(Refused::Envelope(_))
        ),
        "late envelope bytes were not refused",
    )?;

    let mut metrics = BTreeMap::new();
    metrics.insert("commit_relay_ms".to_string(), json!(commit_relay_ms));
    metrics.insert("burned_sat".to_string(), json!(BURNED_SAT));
    metrics.insert("reveal_check_ms".to_string(), json!(accepted.check_ms));
    metrics.insert("relay_ms".to_string(), json!(relay_ms));
    metrics.insert("far_ms".to_string(), json!(far_ms));
    Ok((
        metrics,
        "burned commit stayed out of UTXO set; on-time mined, late refused".to_string(),
    ))
}

async fn exp_rival_envelopes_draw(
    bench: &mut Bench,
) -> ToolResult<(BTreeMap<String, Value>, String)> {
    let spend_a = refused_data_tx(bench.coins[14], bench.coin_value, bench.fee);
    let spend_b = refused_data_tx(bench.coins[14], bench.coin_value, bench.fee + 5_000);
    let spend_c = refused_data_tx(bench.coins[14], bench.coin_value, bench.fee + 10_000);

    let next = bench.next_on(&bench.builder_client).await?;
    let expiry = u32::try_from(next.height).expect("height fits u32") + 10;
    let commit_a = bench.commit_for(bench.coins[11], &spend_a, expiry).await;
    let commit_b = bench.commit_for(bench.coins[12], &spend_b, expiry).await;
    let commit_c = bench.commit_for(bench.coins[13], &spend_c, expiry).await;

    let block = build_block(
        &next,
        coinbase_tx(
            next.height,
            vec![TxOut {
                value: Amount::from_sat(next.coinbase_value),
                script_pubkey: burn_script(),
            }],
            "oob-exp6-rivals",
        ),
        vec![commit_a, commit_b],
    );
    let _ = bench.submit_block_and_wait(&block).await?;
    let block_hash = block.block_hash();
    let (winner, loser) = if draw_key(block_hash, spend_a.compute_txid())
        < draw_key(block_hash, spend_b.compute_txid())
    {
        (spend_a, spend_b)
    } else {
        (spend_b, spend_a)
    };

    let _ = bench.feed_plain_template().await?;
    bench
        .handle
        .submit(vec![serialize(&loser)], Route::Envelope)
        .await
        .map_err(|err| ToolError::message(err.to_string()))?;
    let _ = bench.recv_cmd().await?;
    bench
        .handle
        .submit(vec![serialize(&winner)], Route::Envelope)
        .await
        .map_err(|err| ToolError::message(err.to_string()))?;
    let NotifyCmd::Drop { dropped, .. } = bench.recv_cmd().await? else {
        return Err(ToolError::message(
            "expected NotifyCmd::Drop for draw loser",
        ));
    };
    ensure(dropped == vec![loser.compute_txid()], "dropped wrong rival")?;
    let NotifyCmd::SendToAll { template: filled } = bench.recv_cmd().await? else {
        return Err(ToolError::message("expected winner in filled template"));
    };
    ensure(
        template_txids(&filled) == vec![winner.compute_txid().to_string()],
        "winner missing from filled template",
    )?;

    // Later-block rival is refused while earlier-block winner holds.
    let next_later = bench.next_on(&bench.builder_client).await?;
    let later_block = build_block(
        &next_later,
        coinbase_tx(
            next_later.height,
            vec![TxOut {
                value: Amount::from_sat(next_later.coinbase_value),
                script_pubkey: burn_script(),
            }],
            "oob-exp6-later",
        ),
        vec![commit_c],
    );
    let _ = bench.submit_block_and_wait(&later_block).await?;
    let (next_mine, _plain) = bench.feed_plain_template().await?;
    let NotifyCmd::SendToAll {
        template: filled_later,
    } = bench.recv_cmd().await?
    else {
        return Err(ToolError::message("expected winner held across tip"));
    };
    match bench
        .handle
        .submit(vec![serialize(&spend_c)], Route::Envelope)
        .await
    {
        Err(Refused::Held(ref reason)) if reason.contains("earlier block") => {}
        other => {
            return Err(ToolError::message(format!(
                "expected earlier-block refusal for later rival, got {other:?}"
            )));
        }
    }
    let decoded = filled_later
        .decode_transactions()
        .map_err(|err| ToolError::message(err.to_string()))?;
    let mine_block = build_block(
        &next_mine,
        coinbase_tx(
            next_mine.height,
            vec![TxOut {
                value: Amount::from_sat(filled_later.coinbasevalue),
                script_pubkey: burn_script(),
            }],
            "oob-exp6-win",
        ),
        decoded,
    );
    let (relay_ms, far_ms) = bench.submit_block_and_wait(&mine_block).await?;
    bench.confirm_output(winner.compute_txid(), 1).await?;

    let mut metrics = BTreeMap::new();
    metrics.insert(
        "winner_txid".to_string(),
        json!(winner.compute_txid().to_string()),
    );
    metrics.insert("relay_ms".to_string(), json!(relay_ms));
    metrics.insert("far_ms".to_string(), json!(far_ms));
    Ok((
        metrics,
        "same-block draw displaced loser; later-block rival refused".to_string(),
    ))
}

async fn exp_reorg_rehold(bench: &mut Bench) -> ToolResult<(BTreeMap<String, Value>, String)> {
    let payload = refused_data_tx(bench.coins[15], bench.coin_value, bench.fee);
    let (next_a, _plain_a) = bench.feed_plain_template().await?;

    bench
        .handle
        .submit(vec![serialize(&payload)], Route::Local)
        .await
        .map_err(|err| ToolError::message(err.to_string()))?;
    let NotifyCmd::SendToAll { template: filled } = bench.recv_cmd().await? else {
        return Err(ToolError::message("expected filled template before reorg"));
    };
    let decoded = filled
        .decode_transactions()
        .map_err(|err| ToolError::message(err.to_string()))?;
    let block_a = build_block(
        &next_a,
        coinbase_tx(
            next_a.height,
            vec![TxOut {
                value: Amount::from_sat(filled.coinbasevalue),
                script_pubkey: burn_script(),
            }],
            "oob-exp7-a",
        ),
        decoded,
    );
    let _ = bench.submit_block_and_wait(&block_a).await?;
    let _ = bench.feed_plain_template().await?;

    let rival_one_next = NextBlock {
        time: next_a.time + 1,
        ..next_a
    };
    let rival_one = empty_block(&rival_one_next, "oob-exp7-r1");
    let rival_two_next = rival_one_next.following(rival_one.block_hash());
    let rival_two = empty_block(&rival_two_next, "oob-exp7-r2");
    let side_verdict = Bench::call_client(
        &bench.builder_client,
        "submitblock",
        vec![json!(serialize_hex(&rival_one))],
    )
    .await?;
    ensure(
        side_verdict.is_null() || side_verdict == "inconclusive",
        format!("builder rejected side block: {side_verdict}"),
    )?;
    let (relay_ms, far_ms) = bench.submit_block_and_wait(&rival_two).await?;
    let mempool = Bench::call_client(&bench.builder_client, "getrawmempool", Vec::new()).await?;
    ensure(
        mempool.as_array().map(Vec::len).unwrap_or(1) == 0,
        "refused tx re-entered mempool on reorg",
    )?;

    let (next_new, _plain_new) = bench.feed_plain_template().await?;
    let NotifyCmd::SendToAll { template: refilled } = bench.recv_cmd().await? else {
        return Err(ToolError::message("expected payload re-held after reorg"));
    };
    ensure(
        template_txids(&refilled) == vec![payload.compute_txid().to_string()],
        "wrong payload re-held after reorg",
    )?;
    let refilled_decoded = refilled
        .decode_transactions()
        .map_err(|err| ToolError::message(err.to_string()))?;
    let block_new = build_block(
        &next_new,
        coinbase_tx(
            next_new.height,
            vec![TxOut {
                value: Amount::from_sat(refilled.coinbasevalue),
                script_pubkey: burn_script(),
            }],
            "oob-exp7-remine",
        ),
        refilled_decoded,
    );
    let _ = bench.submit_block_and_wait(&block_new).await?;
    bench.confirm_output(payload.compute_txid(), 1).await?;

    let mut metrics = BTreeMap::new();
    metrics.insert("reorg_relay_ms".to_string(), json!(relay_ms));
    metrics.insert("reorg_far_ms".to_string(), json!(far_ms));
    Ok((
        metrics,
        "mined payload re-held after 2-block reorg and remined".to_string(),
    ))
}

async fn exp_dsproof_held_first(
    bench: &mut Bench,
) -> ToolResult<(BTreeMap<String, Value>, String)> {
    let coin = bench.coins[16];
    let payload = bench.key.sign_p2pkh(
        refused_data_tx(coin, bench.coin_value, bench.fee),
        bench.coin_value,
    );
    let public = bench.key.sign_p2pkh(
        spend(
            coin,
            vec![TxOut {
                value: Amount::from_sat(bench.coin_value - STANDARD_FEE_SAT),
                script_pubkey: bench.key.p2pkh_script(),
            }],
        ),
        bench.coin_value,
    );
    let _ = bench.feed_plain_template().await?;
    bench
        .handle
        .submit(vec![serialize(&payload)], Route::Local)
        .await
        .map_err(|err| ToolError::message(err.to_string()))?;
    let _ = bench.recv_cmd().await?;

    let mempool_relay_ms = bench.broadcast_and_wait_builder(&public).await?;
    let proof_sent = Instant::now();
    bench.handle.public_spend(public.clone());
    let NotifyCmd::Drop { dropped, .. } = bench.recv_cmd().await? else {
        return Err(ToolError::message("expected held payload dropped"));
    };
    ensure(
        dropped == vec![payload.compute_txid()],
        "dropped unexpected payload",
    )?;

    let expected_hex = DoubleSpendProof::build(coin, &bench.key.p2pkh_script(), &payload, &public)
        .map_err(|err| ToolError::message(err.to_string()))?
        .to_bytes()
        .encode_hex::<String>();
    let public_txid = public.compute_txid().to_string();
    let (proof, _) = wait_dsproof(&bench.endpoints.far_rpc, &public_txid, WAIT_TIMEOUT).await?;
    let dsproof_relay_ms = u64::try_from(proof_sent.elapsed().as_millis()).unwrap_or(u64::MAX);
    ensure(
        proof["hex"].as_str() == Some(expected_hex.as_str()),
        "far stored unexpected DSProof hex",
    )?;
    let score = Bench::call_client(
        &bench.far_client,
        "getdsproofscore",
        vec![json!(public_txid)],
    )
    .await?;
    check_dsproof_score(&score, 0.0, "held-first far")?;

    let mut metrics = BTreeMap::new();
    metrics.insert("mempool_relay_ms".to_string(), json!(mempool_relay_ms));
    metrics.insert("dsproof_relay_ms".to_string(), json!(dsproof_relay_ms));
    metrics.insert("far_dsproofscore".to_string(), score);
    Ok((
        metrics,
        "held payload dropped; DSProof relayed to far with score 0".to_string(),
    ))
}

async fn exp_dsproof_payment_first(
    bench: &mut Bench,
) -> ToolResult<(BTreeMap<String, Value>, String)> {
    let coin = bench.coins[18];
    let payload = bench.key.sign_p2pkh(
        refused_data_tx(coin, bench.coin_value, bench.fee),
        bench.coin_value,
    );
    let next = bench.next_on(&bench.builder_client).await?;
    let expiry = u32::try_from(next.height).expect("height fits u32") + 10;
    let commit = bench.commit_for(bench.coins[17], &payload, expiry).await;
    let commit_block = build_block(
        &next,
        coinbase_tx(
            next.height,
            vec![TxOut {
                value: Amount::from_sat(next.coinbase_value),
                script_pubkey: burn_script(),
            }],
            "oob-exp9-commit",
        ),
        vec![commit],
    );
    let _ = bench.submit_block_and_wait(&commit_block).await?;
    let _ = bench.feed_plain_template().await?;

    let public = bench.key.sign_p2pkh(
        spend(
            coin,
            vec![TxOut {
                value: Amount::from_sat(bench.coin_value - STANDARD_FEE_SAT),
                script_pubkey: bench.key.p2pkh_script(),
            }],
        ),
        bench.coin_value,
    );
    let mempool_relay_ms = bench.broadcast_and_wait_builder(&public).await?;
    let proof_sent = Instant::now();
    bench.handle.public_spend(public.clone());
    ensure(
        matches!(
            bench
                .handle
                .submit(vec![serialize(&payload)], Route::Envelope)
                .await,
            Err(Refused::LostRace(_))
        ),
        "expected LostRace for payment-first envelope",
    )?;

    let expected_hex = DoubleSpendProof::build(coin, &bench.key.p2pkh_script(), &payload, &public)
        .map_err(|err| ToolError::message(err.to_string()))?
        .to_bytes()
        .encode_hex::<String>();
    let public_txid = public.compute_txid().to_string();
    let (proof, _) = wait_dsproof(&bench.endpoints.far_rpc, &public_txid, WAIT_TIMEOUT).await?;
    let dsproof_relay_ms = u64::try_from(proof_sent.elapsed().as_millis()).unwrap_or(u64::MAX);
    ensure(
        proof["hex"].as_str() == Some(expected_hex.as_str()),
        "far stored unexpected payment-first DSProof hex",
    )?;
    let score = Bench::call_client(
        &bench.far_client,
        "getdsproofscore",
        vec![json!(public_txid)],
    )
    .await?;
    check_dsproof_score(&score, 0.0, "payment-first far")?;

    let mut metrics = BTreeMap::new();
    metrics.insert("mempool_relay_ms".to_string(), json!(mempool_relay_ms));
    metrics.insert("dsproof_relay_ms".to_string(), json!(dsproof_relay_ms));
    metrics.insert("far_dsproofscore".to_string(), score);
    Ok((
        metrics,
        "payment-first envelope lost race; DSProof relayed to far with score 0".to_string(),
    ))
}

async fn exp_sighash_utxos(bench: &mut Bench) -> ToolResult<(BTreeMap<String, Value>, String)> {
    let (_next, plain) = bench.feed_plain_template().await?;
    let rules_coin = bench.coins[19];
    let utxos_refused = bench.key.sign_p2pkh_sighash_utxos(
        refused_data_tx(rules_coin, bench.coin_value, bench.fee),
        bench.coin_value,
    );
    let proposal = proposal_block(
        &plain,
        vec![utxos_refused.clone()],
        plain.coinbasevalue + bench.fee,
    )
    .map_err(|err| ToolError::message(err.to_string()))?;
    bench
        .relay_client
        .validate_block_proposal(&proposal)
        .await
        .map_err(|err| ToolError::message(format!("SIGHASH_UTXOS tx rejected by node: {err}")))?;
    match bench
        .handle
        .submit(vec![serialize(&utxos_refused)], Route::Local)
        .await
    {
        Err(Refused::Rules(ref reason)) if reason.contains("SIGHASH_UTXOS") => {}
        other => {
            return Err(ToolError::message(format!(
                "expected SIGHASH_UTXOS rule refusal, got {other:?}"
            )));
        }
    }

    // Confirm a conflicting standard SIGHASH_UTXOS double spend leaves far at score 1.
    let conflict_coin = bench.coins[20];
    let first_spend = bench.key.sign_p2pkh(
        spend(
            conflict_coin,
            vec![TxOut {
                value: Amount::from_sat(bench.coin_value - STANDARD_FEE_SAT),
                script_pubkey: bench.key.p2pkh_script(),
            }],
        ),
        bench.coin_value,
    );
    let second_utxos = bench.key.sign_p2pkh_sighash_utxos(
        spend(
            conflict_coin,
            vec![TxOut {
                value: Amount::from_sat(bench.coin_value - STANDARD_FEE_SAT * 2),
                script_pubkey: anyone_can_spend_script(),
            }],
        ),
        bench.coin_value,
    );
    let _ = bench.broadcast_and_wait_builder(&first_spend).await?;
    ensure(
        bench
            .builder_client
            .request::<Value>(
                "sendrawtransaction",
                vec![json!(serialize_hex(&second_utxos))],
            )
            .await
            .is_err(),
        "builder accepted conflicting SIGHASH_UTXOS spend",
    )?;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let first_txid = first_spend.compute_txid().to_string();
    let score = Bench::call_client(
        &bench.far_client,
        "getdsproofscore",
        vec![json!(first_txid)],
    )
    .await?;
    check_dsproof_score(&score, 1.0, "sighash_utxos far")?;
    let stored = Bench::call_client(
        &bench.far_client,
        "getdsproof",
        vec![json!(first_txid), json!(1)],
    )
    .await?;
    ensure(
        stored.is_null(),
        "unexpected DSProof generated for SIGHASH_UTXOS conflict",
    )?;

    let mut metrics = BTreeMap::new();
    metrics.insert("far_dsproofscore".to_string(), score);
    Ok((
        metrics,
        "SIGHASH_UTXOS refused by service rules and left far score at 1".to_string(),
    ))
}
