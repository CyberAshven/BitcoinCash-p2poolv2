// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What happens to a share a miner found, whichever channel it came in on:
//! blocks go to the node, shares that meet the pool target go to the share
//! chain, and shares that meet only the weak target go to the weak share
//! worker.

use crate::accounting::payout::simple_pplns::SimplePplnsShare;
use crate::accounting::stats::metrics::WeakShareCarrier;
use crate::config::PoolMode;
use crate::node::weak_share_worker::WeakShareEvent;
use crate::shares::coinbase_proof::CoinbaseProof;
use crate::shares::share_block::ShareHeader;
use crate::shares::share_commitment::ShareCommitment;
use crate::shares::weak::WeakShare;
use crate::shares::weak_pool::WeakShareSource;
#[cfg(not(feature = "sim"))]
use crate::store::found_block::FoundBlock;
use crate::store::payout_tree::StoredPayoutTree;
#[cfg(not(feature = "sim"))]
use crate::stratum::block_submit::{
    FoundBlockAcceptance, spawn_extra_node_submissions, submit_to_primary_node,
};
use crate::stratum::{
    emission::Emission,
    error::Error,
    server::StratumContext,
    work::{
        block_template::BlockTemplate,
        error::WorkError,
        tracker::{JobDetails, JobId},
    },
};
use bitcoin::{BlockHash, block::Header, blockdata::block::Block, hashes::Hash};
use std::sync::Arc;
use tracing::{debug, error, info};

/// Submit a block whose header met the bitcoin target.
///
/// Under the `sim` feature this does nothing: on regtest a random header
/// meets the bitcoin target about half the time, so submitting would spam
/// spurious blocks and (via the confirmation -> re-notify loop) distort the
/// measured uncle rate. Real block-finds in the load test go only through the
/// statistical block-find path. See docs/simulation/load-test-plan.md.
///
/// A block on a template from a Stratum V2 Template Provider goes back to
/// that provider; when the provider's connection cannot take it, or the pool
/// changed the template's transactions, it goes to the node over RPC like
/// every other block. Over RPC the node gets it again
/// after a connection error or time-out, for up to two minutes on a running
/// node ([`crate::stratum::block_submit::FOUND_BLOCK_RETRY_POLICY`]). Every
/// node in `[[submit_nodes]]` gets it too, provider or not, from background
/// tasks.
///
/// A block on a light template is its header and coinbase only, and goes to
/// the node that made the template with `submitblocklight`, which adds the
/// transactions it kept for the job. `[[submit_nodes]]` is refused with
/// light templates.
///
/// Before the block goes anywhere, the job's payout tree is kept with the
/// coinbase's txid and root output (`record_found_payout_tree`), so this node
/// executes it even if the share is later rejected or the node stops before
/// validating it. SV1, SV2 standard and extended channels, Template
/// Provider templates and declared jobs all submit through here.
pub(crate) async fn submit_found_block(
    stratum_context: &StratumContext,
    header: Header,
    coinbase: bitcoin::Transaction,
    job: &JobDetails,
) -> Result<(), Error> {
    record_found_payout_tree(stratum_context, header, &coinbase, job).await;
    if !job.block_available {
        info!(
            "Private declared block {} must be broadcast by its declarator",
            header.block_hash()
        );
        return Ok(());
    }
    #[cfg(not(feature = "sim"))]
    {
        let acceptance = found_block_acceptance(stratum_context, header, &coinbase, job);
        // Decode the template transactions only for this rare case.
        let block = Arc::new(
            build_full_block(header, coinbase, &job.blocktemplate)
                .map_err(|error| Error::SubmitFailure(error.to_string()))?,
        );
        let light_job_id = job
            .blocktemplate
            .light
            .as_ref()
            .map(|light| light.job_id.as_str());
        match light_job_id {
            Some(job_id) => info!(
                "Submitting BCH block candidate {} on light template job {job_id}",
                block.block_hash()
            ),
            None => info!("Submitting BCH block candidate {}", block.block_hash()),
        }
        let submitter = &stratum_context.found_block_submitter;
        spawn_extra_node_submissions(
            &block,
            &submitter.extra_nodes,
            &stratum_context.metrics,
            submitter.retry,
            acceptance.clone(),
        );
        let unsent = match &job.blocktemplate.provided {
            Some(provided) => provided.submit(Arc::unwrap_or_clone(block)).err(),
            None => Some(Arc::unwrap_or_clone(block)),
        };
        if let Some(block) = unsent {
            let result = submit_to_primary_node(
                &block,
                light_job_id,
                &stratum_context.bitcoindrpc_client,
                &stratum_context.metrics,
                &submitter.retry,
            )
            .await;
            if let Some(acceptance) = acceptance {
                acceptance.record(&result, &stratum_context.metrics).await;
            }
            if result.node_has_block() {
                request_template_refresh(stratum_context);
            }
        }
    }
    #[cfg(feature = "sim")]
    {
        let _ = (stratum_context, header, coinbase, job);
    }
    Ok(())
}

/// Submit a block a Job Declaration client reported with `PushSolution`,
/// rebuilt from its Full-Template declaration, to the node and the extra
/// nodes, as `submit_found_block` does.
///
/// Nothing is recorded as found here: the client's share, when it sends one
/// on its Mining connection, goes through `submit_found_block`, and this
/// node may already have submitted the same block there (the node then
/// answers `duplicate`).
pub(crate) async fn submit_pushed_block(stratum_context: &StratumContext, block: Block) {
    #[cfg(not(feature = "sim"))]
    {
        info!(
            "Submitting BCH block {} from a Job Declaration PushSolution",
            block.block_hash()
        );
        let block = Arc::new(block);
        let submitter = &stratum_context.found_block_submitter;
        spawn_extra_node_submissions(
            &block,
            &submitter.extra_nodes,
            &stratum_context.metrics,
            submitter.retry,
            None,
        );
        let result = submit_to_primary_node(
            &block,
            None,
            &stratum_context.bitcoindrpc_client,
            &stratum_context.metrics,
            &submitter.retry,
        )
        .await;
        if result.node_has_block() {
            request_template_refresh(stratum_context);
        }
    }
    #[cfg(feature = "sim")]
    {
        let _ = (stratum_context, block);
    }
}

/// Describe the locally mined share for a later positive BCHN verdict.
/// Constructing this record alone never publishes a found block.
#[cfg(not(feature = "sim"))]
fn found_block_acceptance(
    context: &StratumContext,
    header: Header,
    coinbase: &bitcoin::Transaction,
    job: &JobDetails,
) -> Option<FoundBlockAcceptance> {
    let commitment = job.share_commitment.as_ref()?;
    let coinbase_proof = match CoinbaseProof::from_coinbase(coinbase, commitment.share_witness_root)
    {
        Ok(proof) => proof,
        Err(error) => {
            error!(
                "Cannot name the share for BCH candidate {}: {error}",
                header.block_hash()
            );
            return None;
        }
    };
    let share_header = ShareHeader::from_commitment_and_header(
        commitment.clone(),
        header,
        u64::from(job.blocktemplate.height),
        coinbase_proof,
    );
    Some(FoundBlockAcceptance {
        store: context.chain_store_handle.clone(),
        found: FoundBlock {
            bitcoin_height: share_header.bitcoin_height,
            bitcoin_blockhash: header.block_hash(),
            share_blockhash: share_header.block_hash(),
            bitcoin_time: header.time,
            miner_bitcoin_address: share_header.miner_bitcoin_address.to_string(),
            effort: None,
        },
        network_difficulty: Some(share_header.bitcoin_network_difficulty()),
    })
}

/// Keep the payout tree of a block this node found before the block goes to
/// BCHN, the Template Provider or the declarator: the tree from the job, the
/// coinbase's txid and the index of its root output.
///
/// The validator keeps it again when the share comes back through
/// validation, and every peer keeps it when it validates the share; this is
/// the copy that survives the share being rejected or this node stopping
/// first. A failure is logged and the block still goes out: holding back a
/// found block over a local store error would lose the whole reward, while
/// the tree is fixed in the block and peers keep their own copies.
async fn record_found_payout_tree(
    stratum_context: &StratumContext,
    header: Header,
    coinbase: &bitcoin::Transaction,
    job: &JobDetails,
) {
    let Some(tree) = &job.payout_tree else {
        return;
    };
    let blockhash = header.block_hash();
    let root_output = tree.root_output();
    let Some(root_vout) = coinbase
        .output
        .iter()
        .position(|output| *output == root_output)
    else {
        error!("The payout tree root of found block {blockhash} is missing from its coinbase");
        return;
    };
    let share_blockhash = match &job.share_commitment {
        Some(commitment) => {
            match CoinbaseProof::from_coinbase(coinbase, commitment.share_witness_root) {
                Ok(coinbase_proof) => ShareHeader::from_commitment_and_header(
                    commitment.clone(),
                    header,
                    u64::from(job.blocktemplate.height),
                    coinbase_proof,
                )
                .block_hash(),
                Err(error) => {
                    error!("Cannot name the share of found block {blockhash}: {error}");
                    BlockHash::all_zeros()
                }
            }
        }
        None => BlockHash::all_zeros(),
    };
    let record = StoredPayoutTree::new(
        tree,
        coinbase.compute_txid(),
        u32::try_from(root_vout).expect("a coinbase has far fewer than 2^32 outputs"),
        blockhash,
        u64::from(job.blocktemplate.height),
        share_blockhash,
    );
    if let Err(error) = stratum_context
        .chain_store_handle
        .put_payout_tree(record)
        .await
    {
        error!("Failed to keep the payout tree of found block {blockhash}: {error}");
    }
}

/// A share rebuilt from a tracker job, ready for the share chain or the
/// Hydrapool PPLNS share worker.
pub(crate) struct PoolShare<'a> {
    pub job_id: JobId,
    pub job: &'a JobDetails,
    pub header: Header,
    pub block_hash: BlockHash,
    /// The coinbase the share was mined on. `None` for a hash that meets no
    /// target of its job ([`JobDetails::meets_a_target`]), which the share
    /// chain has no use for: most submissions are such, and a coinbase paying
    /// thousands of miners costs more to build than all else they need.
    pub coinbase: Option<&'a bitcoin::Transaction>,
    pub share: SimplePplnsShare,
    /// Whether the share's hash meets the difficulty it is credited at: the
    /// SV1 session difficulty or the SV2 channel target. Never opened by
    /// `ignore_difficulty`, which only changes the miner's reply and metrics.
    pub meets_credited_difficulty: bool,
}

/// Send an accepted share where the pool mode stores it.
///
/// P2Poolv2 emits it to the share chain when it meets the pool target
/// (`emit_share_chain_share`). Hydrapool queues it for the PPLNS share worker
/// when its hash meets the difficulty it is credited at, and never emits it.
/// Callers keep hashrate and vardiff accounting on the full share stream
/// either way. Shared by SV1 and SV2. Returns whether the share was sent.
pub(crate) async fn emit_pool_share(
    stratum_context: &StratumContext,
    pool_share: PoolShare<'_>,
) -> Result<bool, Error> {
    match stratum_context.mode {
        PoolMode::P2poolv2 => emit_share_chain_share(stratum_context, pool_share).await,
        PoolMode::Hydrapool => {
            if !pool_share.meets_credited_difficulty {
                return Ok(false);
            }
            // The send only enqueues, so the connection returns to the miner
            // without waiting on the store.
            stratum_context
                .pplns_shares_tx
                .send(pool_share.share)
                .await
                .map_err(|e| {
                    Error::SubmitFailure(format!("Failed to send PPLNS share to store: {e}"))
                })?;
            Ok(true)
        }
    }
}

/// Emit a P2Poolv2 share to the share chain when it meets the pool target.
///
/// The share commitment carries the ASERT-computed pool target (bits), and on
/// Bitcoin Cash the declared coinbase layout. A job without a commitment (no
/// miner share address) has nothing to emit, nor has a hash that meets no
/// target of its job and so comes without its coinbase. Returns whether the
/// share was emitted.
async fn emit_share_chain_share(
    stratum_context: &StratumContext,
    pool_share: PoolShare<'_>,
) -> Result<bool, Error> {
    let job = pool_share.job;
    let (Some(commitment), Some(coinbase)) = (&job.share_commitment, pool_share.coinbase) else {
        return Ok(false);
    };
    let pool_target = bitcoin::Target::from_compact(commitment.bits);
    if !pool_target.is_met_by(pool_share.block_hash) {
        emit_weak_share(stratum_context, &pool_share, commitment, coinbase);
        debug!(
            "Share does not meet pool difficulty, not emitting to share chain: hash {} target {:?}",
            pool_share.block_hash, commitment.bits
        );
        return Ok(false);
    }
    // The full coinbase exists only here, so the proof is built now. Every
    // coinbase this pool builds ends with the commitment, so a failure is a
    // malformed job, not the miner's fault: log it and keep the share off the
    // share chain. Hashrate and vardiff accounting still run in the caller.
    let coinbase_proof = match CoinbaseProof::from_coinbase(coinbase, commitment.share_witness_root)
    {
        Ok(coinbase_proof) => coinbase_proof,
        Err(error) => {
            error!(
                "Failed to build coinbase proof for job {}, not emitting to share chain: {error}",
                pool_share.job_id.0
            );
            return Ok(false);
        }
    };
    stratum_context
        .emissions_tx
        .send(Emission {
            header: pool_share.header,
            blocktemplate: job.blocktemplate.clone(),
            share_commitment: commitment.clone(),
            template_merkle_branches: job.template_merkle_branches.clone(),
            bitcoin_coinbase: coinbase.clone(),
            coinbase_proof,
            share_transactions: Arc::clone(&job.share_transactions),
            weak_shares: Arc::clone(&job.weak_shares),
        })
        .await
        .map_err(|closed| {
            error!(
                "A share that a miner found is lost, this node stores no more: {}",
                pool_share.block_hash
            );
            Error::SubmitFailure(format!("Failed to send share to store: {closed}"))
        })?;
    if !job.weak_shares.is_empty() {
        let _ = stratum_context
            .metrics
            .record_weak_shares_carried(WeakShareCarrier::ThisNode, job.weak_shares.len() as u64)
            .await;
    }
    Ok(true)
}

/// Send a submission that missed its share target but meets its job's weak
/// target to the weak share worker, as a weak share (`shares::weak`): the
/// share header as mined, its coinbase's scriptSig and total value, and the
/// job's merkle branch. Only a Bitcoin Cash job at the minimum has a weak
/// target. A full queue drops it, as a lost share would be: the worker
/// checks and relays at its own pace, never holding up the miner.
fn emit_weak_share(
    stratum_context: &StratumContext,
    pool_share: &PoolShare<'_>,
    commitment: &ShareCommitment,
    coinbase: &bitcoin::Transaction,
) {
    let (Some(weak_share_tx), Some(weak_target)) =
        (&stratum_context.weak_share_tx, pool_share.job.weak_target)
    else {
        return;
    };
    if !weak_target.is_met_by(pool_share.block_hash) {
        return;
    }
    let Some(weak_share) = build_weak_share(pool_share, commitment, coinbase) else {
        return;
    };
    if weak_share_tx
        .try_send(WeakShareEvent {
            weak_share,
            source: WeakShareSource::Local,
        })
        .is_err()
    {
        debug!(
            "Weak share queue full, dropping weak share {}",
            pool_share.block_hash
        );
    }
}

/// The weak share a submission on `pool_share`'s job makes: the share header
/// its commitment and Bitcoin Cash header give, with the coinbase's scriptSig
/// and total value and the job's coinbase merkle branch. `None` for a
/// coinbase this pool did not build, which has no commitment to prove.
pub(crate) fn build_weak_share(
    pool_share: &PoolShare<'_>,
    commitment: &ShareCommitment,
    coinbase: &bitcoin::Transaction,
) -> Option<WeakShare> {
    let coinbase_proof =
        CoinbaseProof::from_coinbase(coinbase, commitment.share_witness_root).ok()?;
    let header = ShareHeader::from_commitment_and_header(
        commitment.clone(),
        pool_share.header,
        u64::from(pool_share.job.blocktemplate.height),
        coinbase_proof,
    );
    let coinbase_script_sig = coinbase.input.first()?.script_sig.clone();
    let coinbase_value = coinbase
        .output
        .iter()
        .map(|output| output.value.to_sat())
        .sum();
    Some(WeakShare {
        header,
        coinbase_script_sig,
        coinbase_value,
        merkle_branch: pool_share.job.template_merkle_branches.clone(),
    })
}

/// Ask the template task for a new template now, so miners move off the
/// parent of the block this node just found instead of finding same-height
/// siblings until the next ZMQ event or poll. A full channel means a refresh
/// is already pending, which is all this needs.
#[cfg(not(feature = "sim"))]
fn request_template_refresh(stratum_context: &StratumContext) {
    if let Some(template_refresh_tx) = &stratum_context.template_refresh_tx {
        let _ = template_refresh_tx.try_send(());
    }
}

/// Build full block from header, coinbase and blocktemplate
/// Return an error for malformed template transactions rather than panicking.
/// A light template lists no transactions, so its block is the header and
/// coinbase that `submitblocklight` takes.
/// Only called for the rare case of finding a bitcoin block (real auto-submit
/// in non-sim builds; the sim statistical block-find under `sim`).
pub(crate) fn build_full_block(
    header: Header,
    coinbase: bitcoin::Transaction,
    blocktemplate: &BlockTemplate,
) -> Result<Block, WorkError> {
    let mut all_transactions = Vec::with_capacity(blocktemplate.transactions.len() + 1);
    all_transactions.push(coinbase);
    all_transactions.extend(blocktemplate.decode_transactions()?);

    Ok(Block {
        header,
        txdata: all_transactions,
    })
}

/// Use bitcoin mainnet max attainable target to convert the hash into difficulty
/// This global difficulty to used to track difficult adjustment by the pool, independent of the chain that is being mined.
pub(crate) fn get_true_difficulty(hash: &bitcoin::BlockHash) -> u128 {
    let mut bytes = hash.to_byte_array();
    bytes.reverse();
    let diff = u128::from_str_radix(&hex::encode(&bytes[..16]), 16).unwrap();
    (0xFFFF_u128 << (208 - 128)) / diff
}

#[cfg(test)]
mod tests;
