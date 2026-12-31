// SPDX-FileCopyrightText: 2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Follow the selected mutable NFT through claims and top-up transactions.

use std::collections::HashSet;

use bitcoindrpc::{BitcoindRpcClient, BitcoindRpcError};
use libauth::{NonFungibleTokenCapability, Output, TransactionCommon, decode_transaction_bch};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::task::JoinSet;

use super::config::VaultPoint;
use super::files::Journal;
use crate::{Covenant, Vault, decode_state, decode_state_for, encode_state, from_hex, hash256};

const MEMPOOL_FETCH_BATCH: usize = 16;

/// The current vault and verified transaction lineage observed during this pass.
#[derive(Debug)]
pub struct Followed {
    pub vault: Option<Vault>,
    pub transactions: Vec<String>,
}

/// Exact RPC and payload counters recorded by [`ChainScanCache`] during scans.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScanStats {
    pub mempool_entry_calls: u64,
    pub mempool_list_calls: u64,
    pub raw_tx_calls: u64,
    pub raw_tx_bytes: u64,
    pub block_calls: u64,
    pub block_bytes: u64,
}

/// Per-claimer cache avoiding repeated full-block downloads and repeated
/// mempool transaction fetches across poll passes; `mempool_non_spenders` is
/// pruned to the active `getrawmempool` set on every mempool scan.
#[derive(Debug, Default)]
pub struct ChainScanCache {
    mempool_target: Option<VaultPoint>,
    mempool_non_spenders: HashSet<String>,
    last_scanned_block: Option<(VaultPoint, u32, String)>,
    pub stats: ScanStats,
}

impl ChainScanCache {
    /// Reset recorded RPC and payload counters.
    pub fn reset_stats(&mut self) {
        self.stats = ScanStats::default();
    }

    fn clear_for_new_target(&mut self, point: &VaultPoint) {
        if self.mempool_target.as_ref() != Some(point) {
            self.mempool_target = Some(point.clone());
            self.mempool_non_spenders.clear();
        }
    }
}

pub(super) trait ChainRpc: Send + Sync {
    async fn call(&self, method: &str, parameters: Vec<Value>) -> Result<Value, BitcoindRpcError>;

    async fn fetch_raw_batch(
        &self,
        txids: &[String],
    ) -> Result<Vec<(String, Result<Value, BitcoindRpcError>)>, String> {
        let mut results = Vec::with_capacity(txids.len());
        for txid in txids {
            let result = self
                .call("getrawtransaction", vec![json!(txid), json!(false)])
                .await;
            results.push((txid.clone(), result));
        }
        Ok(results)
    }
}

impl ChainRpc for BitcoindRpcClient {
    async fn call(&self, method: &str, parameters: Vec<Value>) -> Result<Value, BitcoindRpcError> {
        self.request(method, parameters).await
    }

    async fn fetch_raw_batch(
        &self,
        txids: &[String],
    ) -> Result<Vec<(String, Result<Value, BitcoindRpcError>)>, String> {
        let mut tasks = JoinSet::new();
        for txid in txids {
            let client = self.clone();
            let txid_owned = txid.clone();
            tasks.spawn(async move {
                let result = client
                    .request("getrawtransaction", vec![json!(txid_owned), json!(false)])
                    .await;
                (txid_owned, result)
            });
        }
        let mut results = Vec::with_capacity(txids.len());
        while let Some(joined) = tasks.join_next().await {
            let entry = joined.map_err(|_| "raw transaction fetch task failed".to_string())?;
            results.push(entry);
        }
        Ok(results)
    }
}

struct RawVaultFields<'a> {
    actual_category: &'a [u8],
    is_mutable: bool,
    locking_bytecode: &'a [u8],
    commitment: &'a [u8],
    amount: u64,
    value: u64,
}

fn validate_vault_fields(
    covenant: &Covenant,
    category_display: &str,
    expected_thread: Option<u32>,
    fields: RawVaultFields<'_>,
) -> Result<Vault, String> {
    let category = from_hex(category_display, Some(32), "deployment category")?;
    if fields.actual_category != category.as_slice() {
        return Err("vault category does not match the deployment".into());
    }
    if !fields.is_mutable {
        return Err("vault must contain a mutable NFT".into());
    }
    if fields.locking_bytecode != covenant.locking_bytecode.as_slice() {
        return Err("vault locking bytecode does not match the covenant".into());
    }
    if fields.commitment.len() != covenant.state_len() {
        return Err("vault commitment has an unexpected length".into());
    }
    let state = decode_state_for(&covenant.economics, fields.commitment)?;
    encode_state(&state)?;
    if state.thread >= covenant.threads
        || expected_thread.is_some_and(|thread| thread != state.thread)
    {
        return Err("vault moved to a different or invalid thread".into());
    }
    Ok(Vault {
        category,
        value: fields.value,
        token_amount: fields.amount,
        commitment: fields.commitment.to_vec(),
    })
}

/// Read the common output fields returned by `gettxout` and verbose transactions.
/// Category identifiers here, unlike the wins log, are in display order.
pub fn parse_vault_output(
    output: &Value,
    covenant: &Covenant,
    category_display: &str,
    expected_thread: Option<u32>,
) -> Result<Vault, String> {
    let token = &output["tokenData"];
    let actual_category = from_hex(
        token["category"]
            .as_str()
            .ok_or("vault has no token category")?,
        Some(32),
        "vault category",
    )?;
    let is_mutable = token["nft"]["capability"] == "mutable";
    let locking_bytecode = from_hex(
        output["scriptPubKey"]["hex"]
            .as_str()
            .ok_or("vault has no locking bytecode")?,
        None,
        "vault locking bytecode",
    )?;
    let commitment = from_hex(
        token["nft"]["commitment"]
            .as_str()
            .ok_or("vault has no NFT commitment")?,
        Some(covenant.state_len()),
        "vault commitment",
    )?;
    let amount = token["amount"]
        .as_str()
        .filter(|amount| !amount.is_empty() && amount.bytes().all(|byte| byte.is_ascii_digit()))
        .ok_or("vault token amount must be decimal base units")?
        .parse::<u64>()
        .map_err(|_| "vault token amount is out of range")?;
    let Value::Number(value) = &output["value"] else {
        return Err("vault value must be a BCH number".into());
    };
    validate_vault_fields(
        covenant,
        category_display,
        expected_thread,
        RawVaultFields {
            actual_category: &actual_category,
            is_mutable,
            locking_bytecode: &locking_bytecode,
            commitment: &commitment,
            amount,
            value: decimal_satoshis(&value.to_string())?,
        },
    )
}

fn parse_vault_decoded_output(
    output: &Output,
    covenant: &Covenant,
    category_display: &str,
    expected_thread: Option<u32>,
) -> Result<Vault, String> {
    let token = output.token.as_ref().ok_or("vault has no token data")?;
    let nft = token.nft.as_ref().ok_or("vault has no NFT")?;
    validate_vault_fields(
        covenant,
        category_display,
        expected_thread,
        RawVaultFields {
            actual_category: &token.category,
            is_mutable: matches!(nft.capability, NonFungibleTokenCapability::Mutable),
            locking_bytecode: &output.locking_bytecode,
            commitment: &nft.commitment,
            amount: token.amount,
            value: output.value_satoshis,
        },
    )
}

/// Convert the decimal RPC amount without rounding a floating point product.
fn decimal_satoshis(text: &str) -> Result<u64, String> {
    let invalid = || "vault BCH value must be an exact non-negative satoshi amount".to_string();
    let (mantissa, exponent) = match text.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, exponent.parse::<i32>().map_err(|_| invalid())?),
        None => (text, 0),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    if whole.is_empty()
        || !whole.bytes().all(|byte| byte.is_ascii_digit())
        || !fraction.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(invalid());
    }
    let digits = format!("{whole}{fraction}")
        .parse::<u128>()
        .map_err(|_| invalid())?;
    let fractional_digits = i32::try_from(fraction.len()).map_err(|_| invalid())?;
    let scale = 8_i32
        .checked_add(exponent)
        .and_then(|scale| scale.checked_sub(fractional_digits))
        .ok_or_else(invalid)?;
    let factor = 10_u128
        .checked_pow(scale.unsigned_abs())
        .ok_or_else(invalid)?;
    let satoshis = if scale >= 0 {
        digits.checked_mul(factor).ok_or_else(invalid)?
    } else if digits.is_multiple_of(factor) {
        digits / factor
    } else {
        return Err(invalid());
    };
    u64::try_from(satoshis).map_err(|_| invalid())
}

fn rpc_error(method: &str, error: &BitcoindRpcError) -> String {
    match error {
        BitcoindRpcError::RpcError { code, .. } => format!("{method} failed with RPC code {code}"),
        _ => format!("{method} failed; check the node and RPC connection"),
    }
}

async fn request<T: DeserializeOwned>(
    client: &impl ChainRpc,
    method: &str,
    parameters: Vec<Value>,
) -> Result<T, String> {
    let value = client
        .call(method, parameters)
        .await
        .map_err(|error| rpc_error(method, &error))?;
    serde_json::from_value(value).map_err(|_| format!("{method} returned an invalid result"))
}

fn point_wire_txid(point: &VaultPoint) -> Result<[u8; 32], String> {
    let mut bytes = from_hex(&point.txid, Some(32), "vault txid")?;
    bytes.reverse();
    bytes
        .try_into()
        .map_err(|_| "vault txid must be 32 bytes".to_string())
}

fn read_bytes<'a>(data: &'a [u8], offset: &mut usize, length: usize) -> Result<&'a [u8], String> {
    let end = offset
        .checked_add(length)
        .ok_or("binary transaction offset overflow")?;
    let slice = data
        .get(*offset..end)
        .ok_or("binary transaction ended unexpectedly")?;
    *offset = end;
    Ok(slice)
}

fn skip_bytes(data: &[u8], offset: &mut usize, length: u64) -> Result<(), String> {
    let length = usize::try_from(length).map_err(|_| "binary transaction field too large")?;
    let end = offset
        .checked_add(length)
        .ok_or("binary transaction offset overflow")?;
    if end > data.len() {
        return Err("binary transaction ended unexpectedly".into());
    }
    *offset = end;
    Ok(())
}

fn read_compact_size(data: &[u8], offset: &mut usize) -> Result<u64, String> {
    let first = read_bytes(data, offset, 1)?[0];
    match first {
        0..=0xfc => Ok(u64::from(first)),
        0xfd => {
            let value =
                u16::from_le_bytes(read_bytes(data, offset, 2)?.try_into().expect("two bytes"));
            if value < 0xfd {
                return Err("non-canonical compact size".into());
            }
            Ok(u64::from(value))
        }
        0xfe => {
            let value =
                u32::from_le_bytes(read_bytes(data, offset, 4)?.try_into().expect("four bytes"));
            if value < 0x1_0000 {
                return Err("non-canonical compact size".into());
            }
            Ok(u64::from(value))
        }
        0xff => {
            let value = u64::from_le_bytes(
                read_bytes(data, offset, 8)?
                    .try_into()
                    .expect("eight bytes"),
            );
            if value < 0x1_0000_0000 {
                return Err("non-canonical compact size".into());
            }
            Ok(value)
        }
    }
}

/// Walk one serialized BCH transaction starting at `offset`, returning whether
/// any input spends `(txid_wire, vout)`.
///
/// In Bitcoin Cash, CashTokens output prefixes (`0xef`) live inside the
/// serialized `scriptPubKey` byte slice counted by the script length prefix.
fn scan_tx_for_point(
    data: &[u8],
    offset: &mut usize,
    txid_wire: &[u8; 32],
    vout: u32,
) -> Result<bool, String> {
    skip_bytes(data, offset, 4)?;
    let input_count = read_compact_size(data, offset)?;
    if input_count == 0 {
        return Err("binary transaction has no inputs".into());
    }
    let mut matched = false;
    for _ in 0..input_count {
        let prev_txid = read_bytes(data, offset, 32)?;
        let prev_vout =
            u32::from_le_bytes(read_bytes(data, offset, 4)?.try_into().expect("four bytes"));
        if prev_txid == txid_wire.as_slice() && prev_vout == vout {
            matched = true;
        }
        let script_len = read_compact_size(data, offset)?;
        skip_bytes(data, offset, script_len)?;
        skip_bytes(data, offset, 4)?;
    }
    let output_count = read_compact_size(data, offset)?;
    for _ in 0..output_count {
        skip_bytes(data, offset, 8)?;
        let script_len = read_compact_size(data, offset)?;
        skip_bytes(data, offset, script_len)?;
    }
    skip_bytes(data, offset, 4)?;
    Ok(matched)
}

fn tx_spends_point(raw_tx: &[u8], txid_wire: &[u8; 32], vout: u32) -> Result<bool, String> {
    let mut offset = 0;
    let matched = scan_tx_for_point(raw_tx, &mut offset, txid_wire, vout)?;
    if offset != raw_tx.len() {
        return Err("binary transaction has trailing bytes".into());
    }
    Ok(matched)
}

fn display_txid(raw_tx: &[u8]) -> String {
    let mut digest = hash256(raw_tx);
    digest.reverse();
    hex::encode(digest)
}

fn decode_matched_tx(raw_tx: &[u8]) -> Result<(String, TransactionCommon), String> {
    let txid = display_txid(raw_tx);
    let transaction =
        decode_transaction_bch(raw_tx).map_err(|_| "matched transaction could not be decoded")?;
    Ok((txid, transaction))
}

fn find_block_spender(
    raw_block: &[u8],
    txid_wire: &[u8; 32],
    vout: u32,
) -> Result<Option<(String, TransactionCommon)>, String> {
    let mut offset = 0;
    skip_bytes(raw_block, &mut offset, 80)?;
    let tx_count = read_compact_size(raw_block, &mut offset)?;
    for _ in 0..tx_count {
        let tx_start = offset;
        let matched = scan_tx_for_point(raw_block, &mut offset, txid_wire, vout)?;
        if matched {
            return decode_matched_tx(&raw_block[tx_start..offset]).map(Some);
        }
    }
    if offset != raw_block.len() {
        return Err("raw block has trailing bytes".into());
    }
    Ok(None)
}

fn transaction_point(transaction: &Value) -> Result<VaultPoint, String> {
    let txid = transaction["txid"]
        .as_str()
        .ok_or("verbose transaction has no txid")?;
    from_hex(txid, Some(32), "transaction txid")?;
    Ok(VaultPoint {
        txid: txid.to_ascii_lowercase(),
        vout: 0,
    })
}

fn record_vault(journal: &mut Journal, vault: &Vault) -> Result<(), String> {
    journal.thread = Some(decode_state(&vault.commitment)?.thread);
    journal.commitment = Some(hex::encode(&vault.commitment));
    Ok(())
}

async fn anchor_scan(
    client: &impl ChainRpc,
    journal: &mut Journal,
    height: u32,
) -> Result<(), String> {
    let hash: String = request(client, "getblockhash", vec![json!(height)]).await?;
    journal.scan_height = Some(height);
    journal.scan_hash = Some(hash);
    Ok(())
}

async fn check_scan_anchor(
    client: &impl ChainRpc,
    journal: &Journal,
    tip: u32,
) -> Result<Option<(u32, String)>, String> {
    if let Some(height) = journal.scan_height {
        if height > tip {
            return Err("chain tip precedes the journal scan; recover the journal after reviewing the reorg".into());
        }
        if let Some(expected_hash) = journal.scan_hash.as_ref() {
            let current_hash: String = request(client, "getblockhash", vec![json!(height)]).await?;
            if &current_hash != expected_hash {
                return Err("chain scan anchor changed; recover the journal from the configured starting vault after reviewing the reorg".into());
            }
            return Ok(Some((height, current_hash)));
        }
    }
    Ok(None)
}

/// Pin the thread and creation height before following an already spent start.
/// Historical verbose lookup requires the node's transaction index.
async fn initialize_spent_vault(
    client: &impl ChainRpc,
    covenant: &Covenant,
    category_display: &str,
    journal: &mut Journal,
    tip: u32,
) -> Result<(), String> {
    let transaction: Value = client
        .call("getrawtransaction", vec![json!(journal.vault.txid), json!(true)])
        .await
        .map_err(|_| "cannot read the spent starting vault; the node has to be synced and needs txindex, or use a journal captured while the vault was unspent".to_string())?;
    let actual_point = transaction_point(&transaction)?;
    if !actual_point.txid.eq_ignore_ascii_case(&journal.vault.txid) {
        return Err("starting vault transaction identifier does not match".into());
    }
    let output = transaction["vout"]
        .as_array()
        .and_then(|outputs| outputs.get(journal.vault.vout as usize))
        .ok_or("starting vault output is absent")?;
    let vault = parse_vault_output(output, covenant, category_display, journal.thread)?;
    record_vault(journal, &vault)?;
    if let Some(block_hash) = transaction["blockhash"].as_str() {
        let header: Value = request(
            client,
            "getblockheader",
            vec![json!(block_hash), json!(true)],
        )
        .await?;
        let height = header["height"]
            .as_u64()
            .and_then(|height| u32::try_from(height).ok())
            .ok_or("starting vault block has no valid height")?;
        if height > tip {
            return Err("starting vault block is above the current chain tip".into());
        }
        let active_hash: String = request(client, "getblockhash", vec![json!(height)]).await?;
        if active_hash != block_hash {
            return Err("starting vault transaction is outside the active chain".into());
        }
        journal.scan_height = Some(height);
        journal.scan_hash = Some(active_hash);
    } else {
        anchor_scan(client, journal, tip).await?;
    }
    Ok(())
}

/// O(1) lookup for chained spends when the vault transaction itself is in the mempool.
async fn mempool_entry_spender(
    client: &impl ChainRpc,
    point: &VaultPoint,
    txid_wire: &[u8; 32],
    cache: &mut ChainScanCache,
) -> Result<Option<(String, TransactionCommon)>, String> {
    cache.stats.mempool_entry_calls += 1;
    let entry = match client
        .call("getmempoolentry", vec![json!(point.txid)])
        .await
    {
        Ok(entry) => entry,
        // Not in mempool (-5, and -32602 on Knuth) or RPC unavailable (-32601, and -1 on BCHD
        // 0.22.4: "Command unimplemented"). This lookup is a shortcut: the block search and the
        // whole mempool come after it.
        Err(BitcoindRpcError::RpcError {
            code: -1 | -5 | -32601 | -32602,
            ..
        }) => return Ok(None),
        Err(error) => return Err(rpc_error("getmempoolentry", &error)),
    };
    let spent_by = match entry["spentby"].as_array() {
        Some(list) => list
            .iter()
            .filter_map(|value| value.as_str().map(str::to_string))
            .collect::<Vec<_>>(),
        None => return Ok(None),
    };
    for child_txid in spent_by {
        cache.stats.raw_tx_calls += 1;
        let result = client
            .call("getrawtransaction", vec![json!(child_txid), json!(false)])
            .await;
        match result {
            Ok(raw_hex) => {
                let raw_hex = raw_hex
                    .as_str()
                    .ok_or("getrawtransaction returned a non-string hex result")?;
                let raw_bytes = from_hex(raw_hex, None, "raw transaction")?;
                cache.stats.raw_tx_bytes += raw_bytes.len() as u64;
                let (actual_txid, matched) = if tx_spends_point(&raw_bytes, txid_wire, point.vout)?
                {
                    (display_txid(&raw_bytes), true)
                } else {
                    (display_txid(&raw_bytes), false)
                };
                if !actual_txid.eq_ignore_ascii_case(&child_txid) {
                    return Err("getrawtransaction returned a different transaction id".into());
                }
                if matched {
                    return decode_matched_tx(&raw_bytes).map(Some);
                }
            }
            // The child transaction left the mempool between the two requests.
            Err(BitcoindRpcError::RpcError { code: -5, .. }) => {}
            Err(error) => return Err(rpc_error("getrawtransaction", &error)),
        }
    }
    Ok(None)
}

async fn mempool_spender(
    client: &impl ChainRpc,
    point: &VaultPoint,
    txid_wire: &[u8; 32],
    cache: &mut ChainScanCache,
) -> Result<Option<(String, TransactionCommon)>, String> {
    cache.clear_for_new_target(point);
    cache.stats.mempool_list_calls += 1;
    let transactions: Vec<String> = request(client, "getrawmempool", Vec::with_capacity(0)).await?;
    let current: HashSet<&str> = transactions.iter().map(String::as_str).collect();
    cache
        .mempool_non_spenders
        .retain(|txid| current.contains(txid.as_str()));
    let unseen: Vec<String> = transactions
        .into_iter()
        .filter(|txid| !cache.mempool_non_spenders.contains(txid))
        .collect();
    for chunk in unseen.chunks(MEMPOOL_FETCH_BATCH) {
        cache.stats.raw_tx_calls += chunk.len() as u64;
        let batch = client.fetch_raw_batch(chunk).await?;
        for (txid, result) in batch {
            match result {
                Ok(raw_hex) => {
                    let raw_hex = raw_hex
                        .as_str()
                        .ok_or("getrawtransaction returned a non-string hex result")?;
                    let raw_bytes = from_hex(raw_hex, None, "raw transaction")?;
                    cache.stats.raw_tx_bytes += raw_bytes.len() as u64;
                    if !display_txid(&raw_bytes).eq_ignore_ascii_case(&txid) {
                        return Err("getrawtransaction returned a different transaction id".into());
                    }
                    if tx_spends_point(&raw_bytes, txid_wire, point.vout)? {
                        return decode_matched_tx(&raw_bytes).map(Some);
                    }
                    cache.mempool_non_spenders.insert(txid);
                }
                // A transaction may leave the mempool between the two requests.
                Err(BitcoindRpcError::RpcError { code: -5, .. }) => {}
                Err(error) => return Err(rpc_error("getrawtransaction", &error)),
            }
        }
    }
    Ok(None)
}

async fn block_spender(
    client: &impl ChainRpc,
    journal: &mut Journal,
    tip: u32,
    txid_wire: &[u8; 32],
    verified_anchor: Option<(u32, String)>,
    cache: &mut ChainScanCache,
    cached_block: &mut Option<(u32, String, Vec<u8>)>,
) -> Result<Option<(String, TransactionCommon)>, String> {
    let start = journal
        .scan_height
        .ok_or("spent vault has no chain scan starting height")?;
    for height in start..=tip {
        let hash: String = match verified_anchor.as_ref() {
            Some((anchor_height, anchor_hash)) if *anchor_height == height => anchor_hash.clone(),
            _ => request(client, "getblockhash", vec![json!(height)]).await?,
        };
        if cache
            .last_scanned_block
            .as_ref()
            .is_some_and(|(point, scanned_height, scanned_hash)| {
                point == &journal.vault && *scanned_height == height && scanned_hash == &hash
            })
        {
            journal.scan_height = Some(height);
            journal.scan_hash = Some(hash);
            continue;
        }
        let reuse_cached = cached_block
            .as_ref()
            .is_some_and(|(cached_height, cached_hash, _)| {
                *cached_height == height && cached_hash == &hash
            });
        if !reuse_cached {
            cache.stats.block_calls += 1;
            let raw_hex: String = request(client, "getblock", vec![json!(hash), json!(0)]).await?;
            let raw_block = from_hex(&raw_hex, None, "raw block")?;
            cache.stats.block_bytes += raw_block.len() as u64;
            *cached_block = Some((height, hash.clone(), raw_block));
        }
        let raw_block = &cached_block.as_ref().expect("raw block cached above").2;
        if let Some(found) = find_block_spender(raw_block, txid_wire, journal.vault.vout)? {
            // Keep this height inclusive: output 0 can move again in this block.
            journal.scan_height = Some(height);
            journal.scan_hash = Some(hash);
            return Ok(Some(found));
        }
        cache.last_scanned_block = Some((journal.vault.clone(), height, hash.clone()));
        journal.scan_height = Some(height);
        journal.scan_hash = Some(hash);
    }
    Ok(None)
}

/// Return the current unspent vault, following every output-0 successor first.
/// An absent vault means its spender is not visible yet; the verified lineage
/// still lets the caller reconcile a pending transaction seen along the way.
/// The chain scan anchor only guards the block search for a confirmed spender,
/// so a reorg under an unspent vault, or under one whose spender is still in
/// the mempool, moves the anchor to the new tip. Without such a spender a
/// changed anchor fails closed for operator-reviewed recovery.
pub(super) async fn follow_vault(
    client: &impl ChainRpc,
    covenant: &Covenant,
    category_display: &str,
    journal: &mut Journal,
    cache: &mut ChainScanCache,
    tip: u32,
) -> Result<Followed, String> {
    follow_with_rpc(client, covenant, category_display, journal, cache, tip).await
}

/// Public entry point over [`BitcoindRpcClient`] for integration tests.
pub async fn follow_vault_rpc(
    client: &BitcoindRpcClient,
    covenant: &Covenant,
    category_display: &str,
    journal: &mut Journal,
    cache: &mut ChainScanCache,
    tip: u32,
) -> Result<Followed, String> {
    follow_with_rpc(client, covenant, category_display, journal, cache, tip).await
}

async fn follow_with_rpc(
    client: &impl ChainRpc,
    covenant: &Covenant,
    category_display: &str,
    journal: &mut Journal,
    cache: &mut ChainScanCache,
    tip: u32,
) -> Result<Followed, String> {
    // Keep at most one raw block in memory for the duration of this follow call.
    let mut cached_block: Option<(u32, String, Vec<u8>)> = None;
    let mut transactions = Vec::with_capacity(4);
    loop {
        let output: Value = request(
            client,
            "gettxout",
            vec![
                json!(journal.vault.txid),
                json!(journal.vault.vout),
                json!(true),
            ],
        )
        .await?;
        if !output.is_null() {
            let vault = parse_vault_output(&output, covenant, category_display, journal.thread)?;
            record_vault(journal, &vault)?;
            anchor_scan(client, journal, tip).await?;
            return Ok(Followed {
                vault: Some(vault),
                transactions,
            });
        }
        if journal.thread.is_none() || journal.scan_height.is_none() {
            initialize_spent_vault(client, covenant, category_display, journal, tip).await?;
        }
        let txid_wire = point_wire_txid(&journal.vault)?;
        let spender = match mempool_entry_spender(client, &journal.vault, &txid_wire, cache).await?
        {
            Some(found) => Some(found),
            None => match check_scan_anchor(client, journal, tip).await {
                Ok(verified_anchor) => match block_spender(
                    client,
                    journal,
                    tip,
                    &txid_wire,
                    verified_anchor,
                    cache,
                    &mut cached_block,
                )
                .await?
                {
                    Some(found) => Some(found),
                    None => mempool_spender(client, &journal.vault, &txid_wire, cache).await?,
                },
                // The anchor guards the block search only: a move that is
                // still unconfirmed is followed across a reorg.
                Err(changed) => Some(
                    mempool_spender(client, &journal.vault, &txid_wire, cache)
                        .await?
                        .ok_or(changed)?,
                ),
            },
        };
        if let Some((next_txid, transaction)) = spender {
            let output = transaction
                .outputs
                .first()
                .ok_or("vault spender has no output 0")?;
            let vault =
                parse_vault_decoded_output(output, covenant, category_display, journal.thread)?;
            transactions.push(next_txid.clone());
            journal.vault = VaultPoint {
                txid: next_txid,
                vout: 0,
            };
            record_vault(journal, &vault)?;
        } else {
            return Ok(Followed {
                vault: None,
                transactions,
            });
        }
    }
}

#[cfg(test)]
mod test_utils {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use bitcoindrpc::BitcoindRpcError;
    use serde_json::Value;

    use super::ChainRpc;

    type QueuedResponse = (&'static str, Vec<Value>, Result<Value, BitcoindRpcError>);

    /// A strict in-memory RPC transcript; no socket or node is involved.
    pub(super) struct QueuedRpc {
        pub responses: Mutex<VecDeque<QueuedResponse>>,
    }

    impl ChainRpc for QueuedRpc {
        async fn call(
            &self,
            method: &str,
            parameters: Vec<Value>,
        ) -> Result<Value, BitcoindRpcError> {
            let (expected_method, expected_parameters, result) = self
                .responses
                .lock()
                .expect("queued rpc lock")
                .pop_front()
                .expect("unexpected RPC request");
            assert_eq!(method, expected_method);
            assert_eq!(parameters, expected_parameters);
            result
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use bitcoindrpc::BitcoindRpcError;
    use libauth::{
        Input, Nft, NonFungibleTokenCapability, Output, Token, TransactionCommon,
        encode_transaction_bch,
    };
    use serde_json::json;

    use super::test_utils::QueuedRpc;
    use super::{
        ChainScanCache, decimal_satoshis, display_txid, find_block_spender, follow_with_rpc,
        mempool_entry_spender, parse_vault_output, point_wire_txid, rpc_error, tx_spends_point,
    };
    use crate::claimer::config::VaultPoint;
    use crate::claimer::files::Journal;
    use crate::{Covenant, Economics, Emission, create_covenant};

    fn raw_tx(prev_txid: &str, prev_vout: u32, output: Output) -> (String, Vec<u8>) {
        let tx = TransactionCommon {
            version: 2,
            locktime: 0,
            inputs: vec![Input {
                outpoint_transaction_hash: hex::decode(prev_txid).unwrap(),
                outpoint_index: prev_vout,
                sequence_number: 0xffff_ffff,
                unlocking_bytecode: vec![0x51],
            }],
            outputs: vec![output],
        };
        let bytes = encode_transaction_bch(&tx);
        (display_txid(&bytes), bytes)
    }

    fn raw_block(txs: &[Vec<u8>]) -> Vec<u8> {
        let mut block = vec![0_u8; 80];
        assert!(txs.len() < 0xfd);
        block.push(txs.len() as u8);
        for tx in txs {
            block.extend_from_slice(tx);
        }
        block
    }

    fn vault_output(covenant: &Covenant, category: &str, value_satoshis: u64) -> Output {
        Output {
            locking_bytecode: covenant.locking_bytecode.clone(),
            value_satoshis,
            token: Some(Token {
                category: hex::decode(category).unwrap(),
                amount: 525_000_000_000_000,
                nft: Some(Nft {
                    capability: NonFungibleTokenCapability::Mutable,
                    commitment: hex::decode("0300000011090500ffff001d").unwrap(),
                }),
            }),
        }
    }

    fn not_found() -> Result<serde_json::Value, BitcoindRpcError> {
        Err(BitcoindRpcError::RpcError {
            code: -5,
            message: "not found".into(),
        })
    }

    #[test]
    fn decimal_bch_is_converted_without_fractional_satoshi_rounding() {
        assert_eq!(decimal_satoshis("0.02000000").unwrap(), 2_000_000);
        assert_eq!(decimal_satoshis("8e-6").unwrap(), 800);
        assert_eq!(decimal_satoshis("1e+0").unwrap(), 100_000_000);
        assert!(decimal_satoshis("0.000000001").is_err());
        assert!(decimal_satoshis("-1.0").is_err());
        assert!(decimal_satoshis("1e999").is_err());
    }

    #[test]
    fn chain_output_pins_display_category_and_thread() {
        let covenant = create_covenant("chipnet", 4, Emission::BITCOIN_ON_FOUR_THREADS).unwrap();
        let category = "1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef";
        let output = json!({
            "value": 0.02,
            "scriptPubKey": {"hex": hex::encode(&covenant.locking_bytecode)},
            "tokenData": {
                "category": category,
                "amount": "525000000000000",
                "nft": {"capability": "mutable", "commitment": "0300000011090500ffff001d"}
            }
        });
        let vault = parse_vault_output(&output, &covenant, category, Some(3)).unwrap();
        assert_eq!(vault.value, 2_000_000);
        assert_eq!(vault.token_amount, 525_000_000_000_000);
        assert_eq!(hex::encode(vault.category), category);
        assert!(parse_vault_output(&output, &covenant, category, Some(2)).is_err());
    }

    #[test]
    fn chain_output_rejects_another_category() {
        let covenant = Covenant {
            network: "chipnet".into(),
            threads: 4,
            economics: Economics::Halving(Emission::BITCOIN_ON_FOUR_THREADS),
            fee_k: 0,
            redeem_script: Vec::with_capacity(0),
            locking_bytecode: vec![0x51],
            lock_hash: vec![0; 32],
        };
        let output = json!({"tokenData": {"category": "11".repeat(32)}});
        assert!(parse_vault_output(&output, &covenant, &"22".repeat(32), None).is_err());
    }

    #[test]
    fn chain_output_rejects_a_nonmutable_nft() {
        let covenant = create_covenant("chipnet", 4, Emission::BITCOIN_ON_FOUR_THREADS).unwrap();
        let output =
            json!({"tokenData": {"category": "11".repeat(32), "nft": {"capability": "minting"}}});
        assert!(parse_vault_output(&output, &covenant, &"11".repeat(32), None).is_err());
    }

    #[test]
    fn chain_output_rejects_another_locking_bytecode() {
        let covenant = create_covenant("chipnet", 4, Emission::BITCOIN_ON_FOUR_THREADS).unwrap();
        let output = json!({
            "tokenData": {"category": "11".repeat(32), "nft": {"capability": "mutable"}},
            "scriptPubKey": {"hex": "51"}
        });
        assert!(parse_vault_output(&output, &covenant, &"11".repeat(32), None).is_err());
    }

    #[test]
    fn raw_block_scanner_handles_cashtokens_outputs_and_multiple_inputs() {
        let covenant = create_covenant("chipnet", 4, Emission::BITCOIN_ON_FOUR_THREADS).unwrap();
        let category = "aa".repeat(32);
        let target_point = VaultPoint {
            txid: "11".repeat(32),
            vout: 3,
        };
        let target_wire = point_wire_txid(&target_point).unwrap();
        let decoy_out = vault_output(&covenant, &category, 2_000_000);
        let (_, decoy_bytes) = raw_tx(&"22".repeat(32), 3, decoy_out.clone());
        let wrong_vout = raw_tx(&target_point.txid, 2, decoy_out.clone()).1;
        let matching_tx = TransactionCommon {
            version: 2,
            locktime: 0,
            inputs: vec![
                Input {
                    outpoint_transaction_hash: vec![0x33; 32],
                    outpoint_index: 0,
                    sequence_number: 0xffff_ffff,
                    unlocking_bytecode: vec![0x51],
                },
                Input {
                    outpoint_transaction_hash: hex::decode(&target_point.txid).unwrap(),
                    outpoint_index: 3,
                    sequence_number: 0xffff_fffe,
                    unlocking_bytecode: vec![0x52, 0x53],
                },
            ],
            outputs: vec![decoy_out],
        };
        let matching_bytes = encode_transaction_bch(&matching_tx);
        let expected_txid = display_txid(&matching_bytes);
        let block = raw_block(&[
            decoy_bytes.clone(),
            wrong_vout.clone(),
            matching_bytes.clone(),
        ]);
        assert!(!tx_spends_point(&decoy_bytes, &target_wire, 3).unwrap());
        assert!(!tx_spends_point(&wrong_vout, &target_wire, 3).unwrap());
        assert!(tx_spends_point(&matching_bytes, &target_wire, 3).unwrap());
        let (found_txid, found_tx) = find_block_spender(&block, &target_wire, 3)
            .unwrap()
            .unwrap();
        assert_eq!(found_txid, expected_txid);
        assert_eq!(
            found_tx.outputs[0].token.as_ref().unwrap().category,
            hex::decode(&category).unwrap()
        );
    }

    #[test]
    fn binary_scanner_rejects_noncanonical_compact_sizes_and_bad_lengths() {
        use super::{read_compact_size, tx_spends_point};
        for bad in [
            vec![0xfd, 0xfc, 0x00],
            vec![0xfe, 0xff, 0xff, 0x00, 0x00],
            vec![0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00, 0x00, 0x00],
        ] {
            let mut offset = 0;
            assert!(read_compact_size(&bad, &mut offset).is_err());
        }
        let mut ok_offset = 0;
        assert_eq!(
            read_compact_size(&[0xfd, 0xfd, 0x00], &mut ok_offset).unwrap(),
            0xfd
        );
        assert_eq!(ok_offset, 3);

        let wire = [0x11; 32];
        assert!(tx_spends_point(&[0; 4], &wire, 0).is_err());
        // input_count == 0 is invalid.
        assert!(tx_spends_point(&[2, 0, 0, 0, 0, 0, 0, 0, 0, 0], &wire, 0).is_err());
        // Valid tx with a trailing byte is rejected.
        let covenant = create_covenant("chipnet", 4, Emission::BITCOIN_ON_FOUR_THREADS).unwrap();
        let (_, mut good_tx) = raw_tx(
            &"11".repeat(32),
            0,
            vault_output(&covenant, &"aa".repeat(32), 1_000),
        );
        good_tx.push(0);
        assert!(tx_spends_point(&good_tx, &wire, 0).is_err());
        // Multi-byte compact-size tx_count (0xfd = 253 txs) in a raw block.
        good_tx.pop();
        let mut block = vec![0_u8; 80];
        block.extend_from_slice(&[0xfd, 0xfd, 0x00]);
        let (_, decoy) = raw_tx(
            &"22".repeat(32),
            0,
            vault_output(&covenant, &"aa".repeat(32), 1_000),
        );
        for _ in 0..252 {
            block.extend_from_slice(&decoy);
        }
        block.extend_from_slice(&good_tx);
        assert_eq!(
            find_block_spender(&block, &wire, 0).unwrap().unwrap().0,
            display_txid(&good_tx)
        );
        block.push(0);
        assert!(find_block_spender(&block, &wire, 99).is_err());
    }

    #[test]
    fn rpc_errors_never_include_node_messages_or_transport_urls() {
        assert_eq!(
            rpc_error(
                "gettxout",
                &BitcoindRpcError::RpcError {
                    code: -5,
                    message: "secret".into()
                }
            ),
            "gettxout failed with RPC code -5"
        );
        assert_eq!(
            rpc_error(
                "gettxout",
                &BitcoindRpcError::Transport {
                    message: "secret".into()
                }
            ),
            "gettxout failed; check the node and RPC connection"
        );
    }

    #[tokio::test]
    async fn unspent_vault_is_read_from_chain_without_transaction_index() {
        let directory = tempfile::tempdir().unwrap();
        let point = VaultPoint {
            txid: "11".repeat(32),
            vout: 3,
        };
        let mut journal = Journal::load(&directory.path().join("journal.json"), &point).unwrap();
        let mut cache = ChainScanCache::default();
        let covenant = create_covenant("chipnet", 4, Emission::BITCOIN_ON_FOUR_THREADS).unwrap();
        let output = json!({
            "value": 0.02, "scriptPubKey": {"hex": hex::encode(&covenant.locking_bytecode)},
            "tokenData": {"category": "aa".repeat(32), "amount": "525000000000000", "nft": {
                "capability": "mutable", "commitment": "0300000011090500ffff001d"
            }}
        });
        let rpc = QueuedRpc {
            responses: Mutex::new(VecDeque::from([
                (
                    "gettxout",
                    vec![json!(point.txid), json!(3), json!(true)],
                    Ok(output),
                ),
                ("getblockhash", vec![json!(100)], Ok(json!("tip-hash"))),
            ])),
        };
        let vault = follow_with_rpc(
            &rpc,
            &covenant,
            &"aa".repeat(32),
            &mut journal,
            &mut cache,
            100,
        )
        .await
        .unwrap()
        .vault
        .unwrap();
        assert_eq!(vault.value, 2_000_000);
        assert_eq!(journal.thread, Some(3));
        assert_eq!(journal.scan_height, Some(100));
        assert_eq!(journal.scan_hash.as_deref(), Some("tip-hash"));
        assert!(rpc.responses.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn unconfirmed_vault_uses_mempool_spentby_without_scanning_mempool() {
        let directory = tempfile::tempdir().unwrap();
        let point = VaultPoint {
            txid: "11".repeat(32),
            vout: 3,
        };
        let mut journal = Journal::load(&directory.path().join("journal.json"), &point).unwrap();
        journal.thread = Some(3);
        journal.scan_height = Some(100);
        let mut cache = ChainScanCache::default();
        let covenant = create_covenant("chipnet", 4, Emission::BITCOIN_ON_FOUR_THREADS).unwrap();
        let category = "aa".repeat(32);
        let (spender_txid, spender_bytes) = raw_tx(
            &point.txid,
            3,
            vault_output(&covenant, &category, 3_000_000),
        );
        let output = json!({
            "value": 0.03, "scriptPubKey": {"hex": hex::encode(&covenant.locking_bytecode)},
            "tokenData": {"category": category, "amount": "525000000000000", "nft": {
                "capability": "mutable", "commitment": "0300000011090500ffff001d"
            }}
        });
        let rpc = QueuedRpc {
            responses: Mutex::new(VecDeque::from([
                (
                    "gettxout",
                    vec![json!(point.txid), json!(3), json!(true)],
                    Ok(json!(null)),
                ),
                (
                    "getmempoolentry",
                    vec![json!(point.txid)],
                    Ok(json!({"spentby": [spender_txid]})),
                ),
                (
                    "getrawtransaction",
                    vec![json!(spender_txid), json!(false)],
                    Ok(json!(hex::encode(&spender_bytes))),
                ),
                (
                    "gettxout",
                    vec![json!(spender_txid), json!(0), json!(true)],
                    Ok(output),
                ),
                ("getblockhash", vec![json!(100)], Ok(json!("tip-hash"))),
            ])),
        };
        let vault = follow_with_rpc(&rpc, &covenant, &category, &mut journal, &mut cache, 100)
            .await
            .unwrap()
            .vault
            .unwrap();
        assert_eq!(vault.value, 3_000_000);
        assert_eq!(journal.vault.txid, spender_txid);
        assert_eq!(cache.stats.mempool_list_calls, 0);
        assert_eq!(cache.stats.block_calls, 0);
        assert!(rpc.responses.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn mempool_non_spenders_cache_skips_already_checked_transactions_on_next_pass() {
        let directory = tempfile::tempdir().unwrap();
        let point = VaultPoint {
            txid: "11".repeat(32),
            vout: 3,
        };
        let mut journal = Journal::load(&directory.path().join("journal.json"), &point).unwrap();
        journal.thread = Some(3);
        journal.scan_height = Some(100);
        let mut cache = ChainScanCache::default();
        let covenant = create_covenant("chipnet", 4, Emission::BITCOIN_ON_FOUR_THREADS).unwrap();
        let category = "aa".repeat(32);
        let (other_txid, other_bytes) = raw_tx(
            &"22".repeat(32),
            0,
            vault_output(&covenant, &category, 1_000_000),
        );
        let empty_block = hex::encode(raw_block(&[]));
        let rpc = QueuedRpc {
            responses: Mutex::new(VecDeque::from([
                (
                    "gettxout",
                    vec![json!(point.txid), json!(3), json!(true)],
                    Ok(json!(null)),
                ),
                ("getmempoolentry", vec![json!(point.txid)], not_found()),
                ("getblockhash", vec![json!(100)], Ok(json!("block-100"))),
                (
                    "getblock",
                    vec![json!("block-100"), json!(0)],
                    Ok(json!(empty_block)),
                ),
                ("getrawmempool", vec![], Ok(json!([other_txid]))),
                (
                    "getrawtransaction",
                    vec![json!(other_txid), json!(false)],
                    Ok(json!(hex::encode(&other_bytes))),
                ),
                // Pass 2: same tip and same mempool tx -> 0 getblock and 0 getrawtransaction calls.
                (
                    "gettxout",
                    vec![json!(point.txid), json!(3), json!(true)],
                    Ok(json!(null)),
                ),
                ("getmempoolentry", vec![json!(point.txid)], not_found()),
                ("getblockhash", vec![json!(100)], Ok(json!("block-100"))),
                ("getrawmempool", vec![], Ok(json!([other_txid]))),
            ])),
        };
        assert!(
            follow_with_rpc(&rpc, &covenant, &category, &mut journal, &mut cache, 100)
                .await
                .unwrap()
                .vault
                .is_none()
        );
        assert_eq!(cache.stats.raw_tx_calls, 1);
        assert_eq!(cache.stats.block_calls, 1);
        assert!(
            follow_with_rpc(&rpc, &covenant, &category, &mut journal, &mut cache, 100)
                .await
                .unwrap()
                .vault
                .is_none()
        );
        assert_eq!(cache.stats.raw_tx_calls, 1);
        assert_eq!(cache.stats.block_calls, 1);
        assert!(rpc.responses.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn repeated_moves_in_one_block_fetch_raw_block_only_once() {
        let directory = tempfile::tempdir().unwrap();
        let point = VaultPoint {
            txid: "11".repeat(32),
            vout: 3,
        };
        let mut journal = Journal::load(&directory.path().join("journal.json"), &point).unwrap();
        journal.thread = Some(3);
        journal.scan_height = Some(99);
        let mut cache = ChainScanCache::default();
        let covenant = create_covenant("chipnet", 4, Emission::BITCOIN_ON_FOUR_THREADS).unwrap();
        let category = "aa".repeat(32);
        let (first_txid, first_bytes) = raw_tx(
            &point.txid,
            3,
            vault_output(&covenant, &category, 2_000_000),
        );
        let (second_txid, second_bytes) = raw_tx(
            &first_txid,
            0,
            vault_output(&covenant, &category, 2_000_000),
        );
        let block_hex = hex::encode(raw_block(&[first_bytes, second_bytes]));
        let output = json!({
            "value": 0.02, "scriptPubKey": {"hex": hex::encode(&covenant.locking_bytecode)},
            "tokenData": {"category": category, "amount": "525000000000000", "nft": {
                "capability": "mutable", "commitment": "0300000011090500ffff001d"
            }}
        });
        let rpc = QueuedRpc {
            responses: Mutex::new(VecDeque::from([
                (
                    "gettxout",
                    vec![json!(point.txid), json!(3), json!(true)],
                    Ok(json!(null)),
                ),
                ("getmempoolentry", vec![json!(point.txid)], not_found()),
                ("getblockhash", vec![json!(99)], Ok(json!("block-99"))),
                (
                    "getblock",
                    vec![json!("block-99"), json!(0)],
                    Ok(json!(block_hex)),
                ),
                (
                    "gettxout",
                    vec![json!(first_txid), json!(0), json!(true)],
                    Ok(json!(null)),
                ),
                ("getmempoolentry", vec![json!(first_txid)], not_found()),
                ("getblockhash", vec![json!(99)], Ok(json!("block-99"))),
                (
                    "gettxout",
                    vec![json!(second_txid), json!(0), json!(true)],
                    Ok(output),
                ),
                ("getblockhash", vec![json!(100)], Ok(json!("tip-hash"))),
            ])),
        };
        assert!(
            follow_with_rpc(&rpc, &covenant, &category, &mut journal, &mut cache, 100)
                .await
                .unwrap()
                .vault
                .is_some()
        );
        assert_eq!(
            journal.vault,
            VaultPoint {
                txid: second_txid,
                vout: 0
            }
        );
        assert_eq!(cache.stats.block_calls, 1);
        assert!(rpc.responses.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn already_spent_start_is_validated_before_following_its_successor() {
        let directory = tempfile::tempdir().unwrap();
        let point = VaultPoint {
            txid: "11".repeat(32),
            vout: 3,
        };
        let mut journal = Journal::load(&directory.path().join("journal.json"), &point).unwrap();
        let mut cache = ChainScanCache::default();
        let covenant = create_covenant("chipnet", 4, Emission::BITCOIN_ON_FOUR_THREADS).unwrap();
        let category = "aa".repeat(32);
        let (spender_txid, spender_bytes) = raw_tx(
            &point.txid,
            3,
            vault_output(&covenant, &category, 2_000_000),
        );
        let output = json!({
            "value": 0.02, "scriptPubKey": {"hex": hex::encode(&covenant.locking_bytecode)},
            "tokenData": {"category": category, "amount": "525000000000000", "nft": {
                "capability": "mutable", "commitment": "0300000011090500ffff001d"
            }}
        });
        let original = json!({"txid": point.txid, "vout": [null, null, null, output.clone()], "blockhash": "birth-hash"});
        let empty_block = hex::encode(raw_block(&[]));
        let rpc = QueuedRpc {
            responses: Mutex::new(VecDeque::from([
                (
                    "gettxout",
                    vec![json!(point.txid), json!(3), json!(true)],
                    Ok(json!(null)),
                ),
                (
                    "getrawtransaction",
                    vec![json!(point.txid), json!(true)],
                    Ok(original),
                ),
                (
                    "getblockheader",
                    vec![json!("birth-hash"), json!(true)],
                    Ok(json!({"height": 99})),
                ),
                ("getblockhash", vec![json!(99)], Ok(json!("birth-hash"))),
                ("getmempoolentry", vec![json!(point.txid)], not_found()),
                ("getblockhash", vec![json!(99)], Ok(json!("birth-hash"))),
                (
                    "getblock",
                    vec![json!("birth-hash"), json!(0)],
                    Ok(json!(empty_block)),
                ),
                ("getblockhash", vec![json!(100)], Ok(json!("tip-hash"))),
                (
                    "getblock",
                    vec![json!("tip-hash"), json!(0)],
                    Ok(json!(empty_block)),
                ),
                ("getrawmempool", vec![], Ok(json!([spender_txid]))),
                (
                    "getrawtransaction",
                    vec![json!(spender_txid), json!(false)],
                    Ok(json!(hex::encode(&spender_bytes))),
                ),
                (
                    "gettxout",
                    vec![json!(spender_txid), json!(0), json!(true)],
                    Ok(output),
                ),
                ("getblockhash", vec![json!(100)], Ok(json!("tip-hash"))),
            ])),
        };
        assert!(
            follow_with_rpc(&rpc, &covenant, &category, &mut journal, &mut cache, 100)
                .await
                .unwrap()
                .vault
                .is_some()
        );
        assert_eq!(journal.thread, Some(3));
        assert_eq!(
            journal.vault,
            VaultPoint {
                txid: spender_txid,
                vout: 0
            }
        );
        assert!(rpc.responses.lock().unwrap().is_empty());
    }

    /// Knuth answers -32602 for a transaction that is not in its mempool, where Bitcoin Cash
    /// Node says -5. A vault that moved in a block is then found in that block.
    #[tokio::test]
    async fn an_unknown_mempool_entry_on_knuth_leads_to_the_block_search() {
        let directory = tempfile::tempdir().unwrap();
        let point = VaultPoint {
            txid: "11".repeat(32),
            vout: 3,
        };
        let mut journal = Journal::load(&directory.path().join("journal.json"), &point).unwrap();
        journal.thread = Some(3);
        journal.scan_height = Some(100);
        let mut cache = ChainScanCache::default();
        let covenant = create_covenant("chipnet", 4, Emission::BITCOIN_ON_FOUR_THREADS).unwrap();
        let category = "aa".repeat(32);
        let (spender_txid, spender_bytes) = raw_tx(
            &point.txid,
            3,
            vault_output(&covenant, &category, 3_000_000),
        );
        let rpc = QueuedRpc {
            responses: Mutex::new(VecDeque::from([
                (
                    "gettxout",
                    vec![json!(point.txid), json!(3), json!(true)],
                    Ok(json!(null)),
                ),
                (
                    "getmempoolentry",
                    vec![json!(point.txid)],
                    Err(BitcoindRpcError::RpcError {
                        code: -32602,
                        message: "transaction not in mempool".into(),
                    }),
                ),
                ("getblockhash", vec![json!(100)], Ok(json!("tip-hash"))),
                (
                    "getblock",
                    vec![json!("tip-hash"), json!(0)],
                    Ok(json!(hex::encode(raw_block(&[spender_bytes])))),
                ),
                (
                    "gettxout",
                    vec![json!(spender_txid), json!(0), json!(true)],
                    Ok(json!({
                        "value": 0.03,
                        "scriptPubKey": {"hex": hex::encode(&covenant.locking_bytecode)},
                        "tokenData": {"category": category, "amount": "525000000000000", "nft": {
                            "capability": "mutable", "commitment": "0300000011090500ffff001d"
                        }}
                    })),
                ),
                ("getblockhash", vec![json!(100)], Ok(json!("tip-hash"))),
            ])),
        };
        let followed = follow_with_rpc(&rpc, &covenant, &category, &mut journal, &mut cache, 100)
            .await
            .unwrap();
        assert_eq!(followed.vault.unwrap().value, 3_000_000);
        assert_eq!(journal.vault.txid, spender_txid);
        assert!(rpc.responses.lock().unwrap().is_empty());
    }

    /// A node without this method (-32601, on BCHD 0.22.4 -1) is no error: the block search and
    /// the whole mempool come after the lookup.
    #[tokio::test]
    async fn a_node_without_the_mempool_lookup_does_not_end_the_pass() {
        let point = VaultPoint {
            txid: "11".repeat(32),
            vout: 3,
        };
        for (code, message) in [(-32601, "method not found"), (-1, "Command unimplemented")] {
            let rpc = QueuedRpc {
                responses: Mutex::new(VecDeque::from([(
                    "getmempoolentry",
                    vec![json!(point.txid)],
                    Err(BitcoindRpcError::RpcError {
                        code,
                        message: message.into(),
                    }),
                )])),
            };
            let found = mempool_entry_spender(
                &rpc,
                &point,
                &point_wire_txid(&point).unwrap(),
                &mut ChainScanCache::default(),
            )
            .await;
            assert_eq!(found.map(|spender| spender.is_none()), Ok(true), "{code}");
        }
    }

    /// A node that is still starting (-28) knows nothing yet, so the pass ends there.
    #[tokio::test]
    async fn a_starting_node_ends_the_pass_at_the_mempool_lookup() {
        let point = VaultPoint {
            txid: "11".repeat(32),
            vout: 3,
        };
        let rpc = QueuedRpc {
            responses: Mutex::new(VecDeque::from([(
                "getmempoolentry",
                vec![json!(point.txid)],
                Err(BitcoindRpcError::RpcError {
                    code: -28,
                    message: "loading".into(),
                }),
            )])),
        };
        let found = mempool_entry_spender(
            &rpc,
            &point,
            &point_wire_txid(&point).unwrap(),
            &mut ChainScanCache::default(),
        )
        .await;
        assert_eq!(
            found.unwrap_err(),
            "getmempoolentry failed with RPC code -28"
        );
    }

    #[tokio::test]
    async fn invisible_spender_keeps_polling_without_inventing_vault_state() {
        let directory = tempfile::tempdir().unwrap();
        let point = VaultPoint {
            txid: "11".repeat(32),
            vout: 3,
        };
        let mut journal = Journal::load(&directory.path().join("journal.json"), &point).unwrap();
        journal.thread = Some(3);
        journal.scan_height = Some(100);
        let mut cache = ChainScanCache::default();
        let covenant = create_covenant("chipnet", 4, Emission::BITCOIN_ON_FOUR_THREADS).unwrap();
        let empty_block = hex::encode(raw_block(&[]));
        let rpc = QueuedRpc {
            responses: Mutex::new(VecDeque::from([
                (
                    "gettxout",
                    vec![json!(point.txid), json!(3), json!(true)],
                    Ok(json!(null)),
                ),
                ("getmempoolentry", vec![json!(point.txid)], not_found()),
                ("getblockhash", vec![json!(100)], Ok(json!("tip-hash"))),
                (
                    "getblock",
                    vec![json!("tip-hash"), json!(0)],
                    Ok(json!(empty_block)),
                ),
                ("getrawmempool", vec![], Ok(json!([]))),
            ])),
        };
        assert!(
            follow_with_rpc(
                &rpc,
                &covenant,
                &"aa".repeat(32),
                &mut journal,
                &mut cache,
                100,
            )
            .await
            .unwrap()
            .vault
            .is_none()
        );
        assert_eq!(journal.vault, point);
        assert!(rpc.responses.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn reorged_scan_anchor_fails_closed_before_a_block_search() {
        let directory = tempfile::tempdir().unwrap();
        let point = VaultPoint {
            txid: "11".repeat(32),
            vout: 3,
        };
        let mut journal = Journal::load(&directory.path().join("journal.json"), &point).unwrap();
        journal.thread = Some(3);
        journal.scan_height = Some(100);
        journal.scan_hash = Some("old-tip".into());
        let mut cache = ChainScanCache::default();
        let covenant = create_covenant("chipnet", 4, Emission::BITCOIN_ON_FOUR_THREADS).unwrap();
        let rpc = QueuedRpc {
            responses: Mutex::new(VecDeque::from([
                (
                    "gettxout",
                    vec![json!(point.txid), json!(3), json!(true)],
                    Ok(json!(null)),
                ),
                ("getmempoolentry", vec![json!(point.txid)], not_found()),
                ("getblockhash", vec![json!(100)], Ok(json!("new-tip"))),
                ("getrawmempool", vec![], Ok(json!([]))),
            ])),
        };
        let error = follow_with_rpc(
            &rpc,
            &covenant,
            &"aa".repeat(32),
            &mut journal,
            &mut cache,
            100,
        )
        .await
        .unwrap_err();
        assert!(error.contains("anchor changed"), "{error}");
        assert_eq!(journal.vault, point);
        assert_eq!(journal.scan_hash.as_deref(), Some("old-tip"));
        assert!(rpc.responses.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn scan_anchor_above_the_tip_fails_closed_before_a_block_search() {
        // Block 100, the last one scanned, is gone and nothing has replaced it yet.
        let directory = tempfile::tempdir().unwrap();
        let point = VaultPoint {
            txid: "11".repeat(32),
            vout: 3,
        };
        let mut journal = Journal::load(&directory.path().join("journal.json"), &point).unwrap();
        journal.thread = Some(3);
        journal.scan_height = Some(100);
        journal.scan_hash = Some("old-tip".into());
        let mut cache = ChainScanCache::default();
        let covenant = create_covenant("chipnet", 4, Emission::BITCOIN_ON_FOUR_THREADS).unwrap();
        let rpc = QueuedRpc {
            responses: Mutex::new(VecDeque::from([
                (
                    "gettxout",
                    vec![json!(point.txid), json!(3), json!(true)],
                    Ok(json!(null)),
                ),
                ("getmempoolentry", vec![json!(point.txid)], not_found()),
                ("getrawmempool", vec![], Ok(json!([]))),
            ])),
        };
        let error = follow_with_rpc(
            &rpc,
            &covenant,
            &"aa".repeat(32),
            &mut journal,
            &mut cache,
            99,
        )
        .await
        .unwrap_err();
        assert!(error.contains("tip precedes the journal scan"), "{error}");
        assert_eq!(journal.vault, point);
        assert_eq!(journal.scan_hash.as_deref(), Some("old-tip"));
        assert!(rpc.responses.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn reorged_scan_anchor_does_not_stop_an_unconfirmed_spender() {
        let directory = tempfile::tempdir().unwrap();
        let point = VaultPoint {
            txid: "11".repeat(32),
            vout: 3,
        };
        let mut journal = Journal::load(&directory.path().join("journal.json"), &point).unwrap();
        journal.thread = Some(3);
        journal.scan_height = Some(100);
        journal.scan_hash = Some("old-tip".into());
        let mut cache = ChainScanCache::default();
        let covenant = create_covenant("chipnet", 4, Emission::BITCOIN_ON_FOUR_THREADS).unwrap();
        let category = "aa".repeat(32);
        let (spender_txid, spender_bytes) = raw_tx(
            &point.txid,
            3,
            vault_output(&covenant, &category, 3_000_000),
        );
        let output = json!({
            "value": 0.03, "scriptPubKey": {"hex": hex::encode(&covenant.locking_bytecode)},
            "tokenData": {"category": category, "amount": "525000000000000", "nft": {
                "capability": "mutable", "commitment": "0300000011090500ffff001d"
            }}
        });
        let rpc = QueuedRpc {
            responses: Mutex::new(VecDeque::from([
                (
                    "gettxout",
                    vec![json!(point.txid), json!(3), json!(true)],
                    Ok(json!(null)),
                ),
                ("getmempoolentry", vec![json!(point.txid)], not_found()),
                ("getblockhash", vec![json!(100)], Ok(json!("new-tip"))),
                ("getrawmempool", vec![], Ok(json!([spender_txid]))),
                (
                    "getrawtransaction",
                    vec![json!(spender_txid), json!(false)],
                    Ok(json!(hex::encode(&spender_bytes))),
                ),
                (
                    "gettxout",
                    vec![json!(spender_txid), json!(0), json!(true)],
                    Ok(output),
                ),
                ("getblockhash", vec![json!(100)], Ok(json!("new-tip"))),
            ])),
        };
        let followed = follow_with_rpc(&rpc, &covenant, &category, &mut journal, &mut cache, 100)
            .await
            .unwrap();
        assert_eq!(followed.vault.unwrap().value, 3_000_000);
        assert_eq!(followed.transactions, std::slice::from_ref(&spender_txid));
        assert_eq!(journal.vault.txid, spender_txid);
        assert_eq!(journal.scan_height, Some(100));
        assert_eq!(journal.scan_hash.as_deref(), Some("new-tip"));
        assert_eq!(cache.stats.block_calls, 0);
        assert!(rpc.responses.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn scan_anchor_above_the_tip_does_not_stop_an_unconfirmed_spender() {
        // Block 100, the last one scanned, is gone and nothing has replaced it yet.
        let directory = tempfile::tempdir().unwrap();
        let point = VaultPoint {
            txid: "11".repeat(32),
            vout: 3,
        };
        let mut journal = Journal::load(&directory.path().join("journal.json"), &point).unwrap();
        journal.thread = Some(3);
        journal.scan_height = Some(100);
        journal.scan_hash = Some("old-tip".into());
        let mut cache = ChainScanCache::default();
        let covenant = create_covenant("chipnet", 4, Emission::BITCOIN_ON_FOUR_THREADS).unwrap();
        let category = "aa".repeat(32);
        let (spender_txid, spender_bytes) = raw_tx(
            &point.txid,
            3,
            vault_output(&covenant, &category, 3_000_000),
        );
        let output = json!({
            "value": 0.03, "scriptPubKey": {"hex": hex::encode(&covenant.locking_bytecode)},
            "tokenData": {"category": category, "amount": "525000000000000", "nft": {
                "capability": "mutable", "commitment": "0300000011090500ffff001d"
            }}
        });
        let rpc = QueuedRpc {
            responses: Mutex::new(VecDeque::from([
                (
                    "gettxout",
                    vec![json!(point.txid), json!(3), json!(true)],
                    Ok(json!(null)),
                ),
                ("getmempoolentry", vec![json!(point.txid)], not_found()),
                ("getrawmempool", vec![], Ok(json!([spender_txid]))),
                (
                    "getrawtransaction",
                    vec![json!(spender_txid), json!(false)],
                    Ok(json!(hex::encode(&spender_bytes))),
                ),
                (
                    "gettxout",
                    vec![json!(spender_txid), json!(0), json!(true)],
                    Ok(output),
                ),
                ("getblockhash", vec![json!(99)], Ok(json!("new-tip"))),
            ])),
        };
        let followed = follow_with_rpc(&rpc, &covenant, &category, &mut journal, &mut cache, 99)
            .await
            .unwrap();
        assert_eq!(followed.vault.unwrap().value, 3_000_000);
        assert_eq!(followed.transactions, std::slice::from_ref(&spender_txid));
        assert_eq!(journal.vault.txid, spender_txid);
        assert_eq!(journal.scan_height, Some(99));
        assert_eq!(journal.scan_hash.as_deref(), Some("new-tip"));
        assert_eq!(cache.stats.block_calls, 0);
        assert!(rpc.responses.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn reorged_scan_anchor_under_an_unspent_vault_moves_to_the_tip() {
        let directory = tempfile::tempdir().unwrap();
        let point = VaultPoint {
            txid: "11".repeat(32),
            vout: 0,
        };
        let mut journal = Journal::load(&directory.path().join("journal.json"), &point).unwrap();
        journal.thread = Some(3);
        journal.scan_height = Some(100);
        journal.scan_hash = Some("old-tip".into());
        let mut cache = ChainScanCache::default();
        let covenant = create_covenant("chipnet", 4, Emission::BITCOIN_ON_FOUR_THREADS).unwrap();
        let output = json!({
            "value": 0.02, "scriptPubKey": {"hex": hex::encode(&covenant.locking_bytecode)},
            "tokenData": {"category": "aa".repeat(32), "amount": "525000000000000", "nft": {
                "capability": "mutable", "commitment": "0300000011090500ffff001d"
            }}
        });
        let rpc = QueuedRpc {
            responses: Mutex::new(VecDeque::from([
                (
                    "gettxout",
                    vec![json!(point.txid), json!(0), json!(true)],
                    Ok(output),
                ),
                ("getblockhash", vec![json!(101)], Ok(json!("new-tip"))),
            ])),
        };
        assert!(
            follow_with_rpc(
                &rpc,
                &covenant,
                &"aa".repeat(32),
                &mut journal,
                &mut cache,
                101,
            )
            .await
            .unwrap()
            .vault
            .is_some()
        );
        assert_eq!(journal.vault, point);
        assert_eq!(journal.scan_height, Some(101));
        assert_eq!(journal.scan_hash.as_deref(), Some("new-tip"));
        assert!(rpc.responses.lock().unwrap().is_empty());
    }
}
