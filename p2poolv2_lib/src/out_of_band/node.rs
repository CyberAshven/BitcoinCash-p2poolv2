// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The Bitcoin Cash node calls the watcher makes. A trait so tests can
//! stand in for the node.

use crate::out_of_band::rules::Coin;
use async_trait::async_trait;
use bitcoin::{Block, BlockHash, OutPoint, ScriptBuf, Txid};
use bitcoindrpc::{BitcoinRpcConfig, BitcoindRpcClient, BitcoindRpcError};
use std::str::FromStr;
use std::time::{Duration, Instant};

/// The most a proposal check may take before the watcher gives up on it.
/// A megabyte of the slowest scripts checked in under four seconds in the
/// lab; a node that takes longer is not answering.
pub const PROPOSAL_TIMEOUT: Duration = Duration::from_secs(10);

/// What the node said about a block proposal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Valid, checked in this long.
    Valid(Duration),
    /// Invalid, for this reason in the node's words.
    Invalid(String),
    /// No verdict: the node is on another tip, checks no proposals, timed
    /// out or did not answer.
    NoVerdict(String),
}

/// The node calls the watcher makes.
#[async_trait]
pub trait WatcherNode: Send + Sync {
    /// `outpoint` as the node sees it, counting its mempool: `None` when it
    /// is spent or never existed.
    async fn coin(&self, outpoint: OutPoint) -> Result<Option<Coin>, String>;
    /// Check `block` as a proposal, timing the check.
    async fn propose(&self, block: &Block) -> Verdict;
    /// The txids of the block `hash`, coinbase included.
    async fn block_txids(&self, hash: BlockHash) -> Result<Vec<Txid>, String>;
}

/// The node behind the watcher: coin and block lookups on the node in
/// `[bitcoinrpc]`, proposals on `checks`, a second node where the operator
/// has one. A proposal holds BCHN's main lock while it runs, so a megabyte
/// of slow scripts there would hold back the node the pool's templates
/// come from.
pub struct RpcWatcherNode {
    lookups: BitcoindRpcClient,
    checks: BitcoindRpcClient,
}

impl RpcWatcherNode {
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

#[async_trait]
impl WatcherNode for RpcWatcherNode {
    async fn coin(&self, outpoint: OutPoint) -> Result<Option<Coin>, String> {
        let answer: serde_json::Value = self
            .lookups
            .request(
                "gettxout",
                vec![
                    serde_json::Value::String(outpoint.txid.to_string()),
                    serde_json::Value::from(outpoint.vout),
                    serde_json::Value::Bool(true),
                ],
            )
            .await
            .map_err(|error| error.to_string())?;
        coin_from_gettxout(&answer)
    }

    async fn propose(&self, block: &Block) -> Verdict {
        let started = Instant::now();
        match tokio::time::timeout(PROPOSAL_TIMEOUT, self.checks.validate_block_proposal(block))
            .await
        {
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
            Ok(Err(error @ BitcoindRpcError::RpcError { .. })) => {
                Verdict::Invalid(error.to_string())
            }
            Ok(Err(error)) => Verdict::NoVerdict(error.to_string()),
            Err(_) => Verdict::NoVerdict(format!(
                "no answer within {} seconds",
                PROPOSAL_TIMEOUT.as_secs()
            )),
        }
    }

    async fn block_txids(&self, hash: BlockHash) -> Result<Vec<Txid>, String> {
        let block: serde_json::Value = self
            .lookups
            .request(
                "getblock",
                vec![
                    serde_json::Value::String(hash.to_string()),
                    serde_json::Value::from(1),
                ],
            )
            .await
            .map_err(|error| error.to_string())?;
        block
            .get("tx")
            .and_then(|txids| txids.as_array())
            .ok_or_else(|| format!("getblock {hash} gave no transactions"))?
            .iter()
            .map(|txid| {
                txid.as_str()
                    .and_then(|txid| Txid::from_str(txid).ok())
                    .ok_or_else(|| format!("getblock {hash} gave a bad txid: {txid}"))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests;
