// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The Bitcoin Cash node calls the service makes. A trait so tests can
//! stand in for the node.

use crate::out_of_band::rules::Coin;
use async_trait::async_trait;
use bitcoin::{Block, BlockHash, OutPoint, ScriptBuf, Transaction, Txid};
use bitcoindrpc::{BitcoinRpcConfig, BitcoindRpcClient, BitcoindRpcError, possible_block_ticks};
use std::future::Future;
use std::str::FromStr;
use std::time::Duration;
use tokio::time::Instant;

/// The most the node's check of one payload may take. A megabyte of the
/// slowest scripts checked in under four seconds in the lab.
pub const PROPOSAL_TIMEOUT: Duration = Duration::from_secs(10);

/// The most its check of a whole block may take: more than any payload in it
/// may alone.
pub const WHOLE_BLOCK_TIMEOUT: Duration = Duration::from_secs(20);

/// What the node said about a block proposal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Valid, checked in this long.
    Valid(Duration),
    /// Invalid, for this reason in the node's words.
    Invalid(String),
    /// No verdict: the node is on another tip, checks no proposals, is busy
    /// or did not answer.
    NoVerdict(String),
    /// None either: the node was at the check for as long as it may take.
    TooSlow,
}

/// A block as the node sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChainBlock {
    /// Its txids, coinbase included; empty when only the header was read.
    pub txids: Vec<Txid>,
    /// The block it builds on; `None` for the genesis block.
    pub previous: Option<BlockHash>,
    /// Its height.
    pub height: u32,
    /// Whether it is on the node's active chain. A reorg takes a block
    /// off it.
    pub active: bool,
    /// Its ticks (CHIP-2025-03), where the node gives them: BCHN with
    /// CHIP-2025-03 and Knuth do, BCHN 29.2.0 does not.
    pub ticks: Option<i64>,
    /// Its median time past, which sets the interval of the block after
    /// it; Knuth does not give it.
    pub median_time_past: Option<i64>,
}

/// The node calls the service makes.
#[async_trait]
pub trait OutOfBandNode: Send + Sync {
    /// `outpoint` as the node sees it, counting its mempool: `None` when it
    /// is spent or never existed.
    async fn coin(&self, outpoint: OutPoint) -> Result<Option<Coin>, String>;
    /// `outpoint` as the chain alone sees it, not counting the mempool: a
    /// confirmed coin the mempool spends is still found.
    async fn confirmed_coin(&self, outpoint: OutPoint) -> Result<Option<Coin>, String>;
    /// Check `block` as a proposal, timing the check, which may take
    /// `within`.
    async fn propose(&self, block: &Block, within: Duration) -> Verdict;
    /// The block `hash`, with its txids when `txids` is set and otherwise
    /// from its header alone.
    async fn block(&self, hash: BlockHash, txids: bool) -> Result<ChainBlock, String>;
    /// The transactions of block `hash`, coinbase first, for the envelope
    /// commits in it.
    async fn block_transactions(&self, hash: BlockHash) -> Result<Vec<Transaction>, String>;
}

/// The transactions of the block in `getblock`'s answer at verbosity 0:
/// the block's bytes in hex.
pub fn transactions_from_raw_block(
    hash: BlockHash,
    answer: &serde_json::Value,
) -> Result<Vec<Transaction>, String> {
    let hex = answer
        .as_str()
        .ok_or_else(|| format!("getblock {hash} gave no block bytes"))?;
    let bytes = hex::decode(hex).map_err(|error| format!("getblock {hash}: {error}"))?;
    let block: Block = bitcoin::consensus::deserialize(&bytes)
        .map_err(|error| format!("getblock {hash} gave a block that does not read: {error}"))?;
    if block.block_hash() != hash {
        return Err(format!("getblock {hash} gave block {}", block.block_hash()));
    }
    Ok(block.txdata)
}

/// The node behind the service: coin and block lookups on the node in
/// `[bitcoinrpc]`, proposals on `checks`, a second node where the operator
/// has one. A proposal holds BCHN's main lock while it runs, so a megabyte
/// of slow scripts there would hold back the node the pool's templates
/// come from.
pub struct RpcOutOfBandNode {
    lookups: BitcoindRpcClient,
    checks: BitcoindRpcClient,
}

impl RpcOutOfBandNode {
    /// Look up on `lookups` and check proposals on `checks`.
    pub fn new(
        lookups: &BitcoinRpcConfig,
        checks: &BitcoinRpcConfig,
    ) -> Result<Self, BitcoindRpcError> {
        Ok(Self {
            lookups: BitcoindRpcClient::new(&lookups.url, &lookups.username, &lookups.password)?,
            checks: BitcoindRpcClient::new(&checks.url, &checks.username, &checks.password)?,
        })
    }

    /// `gettxout` for `outpoint`, counting the mempool when `mempool` is
    /// set.
    async fn gettxout(&self, outpoint: OutPoint, mempool: bool) -> Result<Option<Coin>, String> {
        let answer: serde_json::Value = self
            .lookups
            .request(
                "gettxout",
                vec![
                    serde_json::Value::String(outpoint.txid.to_string()),
                    serde_json::Value::from(outpoint.vout),
                    serde_json::Value::Bool(mempool),
                ],
            )
            .await
            .map_err(|error| error.to_string())?;
        coin_from_gettxout(&answer)
    }
}

/// Time `check`, a proposal, for at most `within`, from when the node has
/// answered `question`, which waits for the same lock as a proposal. What a
/// busy node makes both wait for is so not taken for the check's own time.
async fn time_check<T>(
    question: impl Future<Output = Result<T, BitcoindRpcError>>,
    check: impl Future<Output = Result<(), BitcoindRpcError>>,
    within: Duration,
) -> Verdict {
    match tokio::time::timeout(PROPOSAL_TIMEOUT, question).await {
        Ok(Err(error)) if error.is_transient() => return Verdict::NoVerdict(error.to_string()),
        // Any other error is an answer.
        Ok(_) => {}
        Err(_) => {
            return Verdict::NoVerdict(format!(
                "the node is busy or away: no answer within {} seconds",
                PROPOSAL_TIMEOUT.as_secs()
            ));
        }
    }
    let started = Instant::now();
    match tokio::time::timeout(within, check).await {
        Ok(Ok(())) => Verdict::Valid(started.elapsed()),
        Ok(Err(error)) if error.is_proposal_off_best_block() => {
            Verdict::NoVerdict(error.to_string())
        }
        Ok(Err(BitcoindRpcError::ProposalRejected { reason })) => Verdict::Invalid(reason),
        // A node that checks no proposals says nothing about the block;
        // one that cannot read it does (`Block decode failed`).
        Ok(Err(error)) if error.is_proposal_unsupported() || error.is_transient() => {
            Verdict::NoVerdict(error.to_string())
        }
        Ok(Err(error @ BitcoindRpcError::RpcError { .. })) => Verdict::Invalid(error.to_string()),
        Ok(Err(error)) => Verdict::NoVerdict(error.to_string()),
        Err(_) => Verdict::TooSlow,
    }
}

/// A coin value the node gives in BCH, with eight decimals, in satoshis.
fn satoshis(value: &serde_json::Value) -> Option<u64> {
    let bch = value.as_f64()?;
    if !(0.0..=21_000_000.0).contains(&bch) {
        return None;
    }
    Some((bch * 100_000_000.0).round() as u64)
}

/// Read `gettxout`'s answer: `null` for a coin that is spent or unknown.
pub fn coin_from_gettxout(answer: &serde_json::Value) -> Result<Option<Coin>, String> {
    if answer.is_null() {
        return Ok(None);
    }
    let value = answer
        .get("value")
        .and_then(satoshis)
        .ok_or_else(|| format!("gettxout gave no value: {answer}"))?;
    let script_pubkey = answer
        .get("scriptPubKey")
        .and_then(|script| script.get("hex"))
        .and_then(|hex| hex.as_str())
        .and_then(|hex| ScriptBuf::from_hex(hex).ok())
        .ok_or_else(|| format!("gettxout gave no locking script: {answer}"))?;
    let confirmations = answer
        .get("confirmations")
        .and_then(|confirmations| confirmations.as_u64())
        .and_then(|confirmations| u32::try_from(confirmations).ok())
        .ok_or_else(|| format!("gettxout gave no confirmations: {answer}"))?;
    Ok(Some(Coin {
        value,
        script_pubkey,
        confirmations,
    }))
}

/// The block `getblock` (verbosity 1) or, without `txids`, `getblockheader`
/// (verbose) gave for `hash`: its txids, the previous block, its height,
/// whether it is on the active chain (a block off it has `confirmations`
/// -1), and its ticks and median time past where the node gives them. Ticks
/// no block at that height has count as not given ([`possible_block_ticks`]).
pub fn chain_block_from_answer(
    hash: BlockHash,
    answer: &serde_json::Value,
    txids: bool,
) -> Result<ChainBlock, String> {
    let txids = if txids {
        answer
            .get("tx")
            .and_then(|txids| txids.as_array())
            .ok_or_else(|| format!("getblock {hash} gave no transactions"))?
            .iter()
            .map(|txid| {
                txid.as_str()
                    .and_then(|txid| Txid::from_str(txid).ok())
                    .ok_or_else(|| format!("getblock {hash} gave a bad txid: {txid}"))
            })
            .collect::<Result<Vec<Txid>, String>>()?
    } else {
        Vec::new()
    };
    let previous = match answer.get("previousblockhash") {
        None => None,
        Some(previous) => Some(
            previous
                .as_str()
                .and_then(|previous| BlockHash::from_str(previous).ok())
                .ok_or_else(|| format!("block {hash} gave a bad previous block: {previous}"))?,
        ),
    };
    let height = answer
        .get("height")
        .and_then(|height| height.as_u64())
        .and_then(|height| u32::try_from(height).ok())
        .ok_or_else(|| format!("block {hash} gave no height"))?;
    let confirmations = answer
        .get("confirmations")
        .and_then(|confirmations| confirmations.as_i64())
        .ok_or_else(|| format!("block {hash} gave no confirmations"))?;
    let optional = |field: &str| match answer.get(field) {
        None => Ok(None),
        Some(value) => value
            .as_i64()
            .map(Some)
            .ok_or_else(|| format!("block {hash} gave a bad {field}: {value}")),
    };
    let ticks = optional("ticks")?.and_then(|ticks| possible_block_ticks(hash, height, ticks));
    let median_time_past = optional("mediantime")?;
    Ok(ChainBlock {
        txids,
        previous,
        height,
        active: confirmations >= 0,
        ticks,
        median_time_past,
    })
}

#[async_trait]
impl OutOfBandNode for RpcOutOfBandNode {
    async fn coin(&self, outpoint: OutPoint) -> Result<Option<Coin>, String> {
        self.gettxout(outpoint, true).await
    }

    async fn confirmed_coin(&self, outpoint: OutPoint) -> Result<Option<Coin>, String> {
        self.gettxout(outpoint, false).await
    }

    async fn propose(&self, block: &Block, within: Duration) -> Verdict {
        let question = self.checks.get_best_block_hash();
        time_check(question, self.checks.validate_block_proposal(block), within).await
    }

    async fn block(&self, hash: BlockHash, txids: bool) -> Result<ChainBlock, String> {
        let hash_param = serde_json::Value::String(hash.to_string());
        let (method, params) = if txids {
            ("getblock", vec![hash_param, serde_json::Value::from(1)])
        } else {
            (
                "getblockheader",
                vec![hash_param, serde_json::Value::Bool(true)],
            )
        };
        let answer: serde_json::Value = self
            .lookups
            .request(method, params)
            .await
            .map_err(|error| error.to_string())?;
        chain_block_from_answer(hash, &answer, txids)
    }

    async fn block_transactions(&self, hash: BlockHash) -> Result<Vec<Transaction>, String> {
        let answer: serde_json::Value = self
            .lookups
            .request(
                "getblock",
                vec![
                    serde_json::Value::String(hash.to_string()),
                    serde_json::Value::from(0),
                ],
            )
            .await
            .map_err(|error| error.to_string())?;
        transactions_from_raw_block(hash, &answer)
    }
}

#[cfg(test)]
mod tests;
