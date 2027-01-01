// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::block_template::{BlockTemplate, TRIMMED_TEMPLATE_SPARE};
use super::error::WorkError;
use super::gbt::LOST_CONTACT_AFTER;
use crate::accounting::CoinbasePayouts;
use crate::accounting::payout::coinbase_budget::PayoutSplit;
use crate::accounting::payout::payout_distribution::{PayoutDistribution, build_pplns_outputs};
use crate::accounting::payout::payout_levels::PplnsWeights;
use crate::accounting::payout::sharechain_pplns::pplns_window::{
    PayingBlock, bitcoin_block_difficulty,
};
use crate::config::StratumConfig;
use crate::node::trusted_share;
use crate::pool_difficulty;
use crate::shares::band::{BAND_CAP_UNIT, ParentBand, next_band_cap};
use crate::shares::bch_asert::BchAsert;
#[cfg(test)]
#[mockall_double::double]
use crate::shares::chain::chain_store_handle::ChainStoreHandle;
#[cfg(not(test))]
use crate::shares::chain::chain_store_handle::ChainStoreHandle;
use crate::shares::share_version::{ShareVersion, next_share_version};
use crate::shares::transaction_pool::ShareTransactionPool;
use crate::shares::weak::{
    WEAK_DEPTH, WeakShare, keep_within_asks, next_weak_ratio, parent_weak_target, weak_share_asks,
};
use crate::shares::weak_pool::WeakPool;
use crate::store::writer::StoreError;
use crate::stratum::sv2::PoolTransactionCache;
use crate::stratum::work::band_policy::{
    POOL_HASHRATE_SHARES, recent_pool_hashrate, share_rate_limit,
};
use crate::stratum::work::coinbase_tag::NodeCoinbaseTag;
use crate::stratum::work::merge_tokens::{TokenFile, TokenSet};
use crate::stratum::work::prepared_notify::{
    PreparedNotifyParams, PreparedNotifyParamsBuilder, fit_weak_shares,
};
use crate::stratum::work::tracker::JobTracker;
use p2poolv2_wallet::payout_address::PayoutAddress;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::{mpsc, watch};
use tracing::{debug, error, info, warn};

mod refresh;
use refresh::Refresh;

/// Session-level context for building notify messages.
///
/// Groups parameters that remain constant across the notifier loop.
pub(crate) struct NotifyContext {
    pub chain_store_handle: ChainStoreHandle,
    pub config: StratumConfig<crate::config::Parsed>,
    /// The coinbase tag of this node, the signature push of every coinbase
    /// it builds, and the share chain its chain line names.
    pub coinbase_tag: NodeCoinbaseTag,
    pub pool_difficulty: pool_difficulty::PoolDifficulty,
    pub payout: Box<dyn PayoutDistribution + Send>,
    /// Latest prepared template, for Stratum V2 Job Declaration tokens.
    pub pool_transactions: PoolTransactionCache,
    /// Bitcoin Cash: the share transactions waiting for a share. `None` on
    /// Bitcoin, whose shares carry their coinbase alone.
    pub share_transaction_pool: Option<ShareTransactionPool>,
    /// Records each prepared template's `bits` and, when resolved, the
    /// chain difficulty in force for its parent so the network difficulty
    /// stays readable when no miner is connected to receive a job.
    pub tracker: Arc<JobTracker>,
    /// The tokens a Bitcoin Cash P2Pool node merge-mines for its miners
    /// (`[stratum] merge_mining_tokens`), read again when the file changes.
    pub merge_tokens: Option<TokenFile>,
    /// Bitcoin Cash P2Pool: the weak shares waiting for a share to carry
    /// them (`shares::weak_pool`). `None` carries none.
    pub weak_pool: Option<WeakPool>,
}

/// Build the output distribution for the coinbase transaction using
/// payout accounting in NotifyContext.
///
/// The template's bitcoin difficulty and previous block are passed to the
/// payout. Hydrapool uses the difficulty as its window target. The share
/// chain uses both on Bitcoin Cash, to size the window and pick the work it
/// pays, which is why they must come from the template: the share's header
/// carries the template's bits and previous block, so a validator reading
/// them from the header resolves the same window. It also uses
/// `share_version`, the version the template's shares follow, for the rule
/// that picks the window's main chain. On Bitcoin the share chain window is
/// `PPLNS_WINDOW_SHARES` deep and ignores all three.
///
/// Returns `Err` if the payout distribution cannot be resolved.
fn build_output_distribution(
    template: &BlockTemplate,
    anchor: bitcoin::BlockHash,
    share_version: u32,
    context: &mut NotifyContext,
) -> Result<CoinbasePayouts, WorkError> {
    let total_amount = bitcoin::Amount::from_sat(template.coinbasevalue);

    let compact_target = bitcoin::pow::CompactTarget::from_unprefixed_hex(&template.bits).unwrap();
    let bitcoin_difficulty = bitcoin_block_difficulty(compact_target, context.config.network);
    let bch_prev = template
        .previousblockhash
        .parse::<bitcoin::BlockHash>()
        .map_err(|error| WorkError {
            message: format!(
                "Template previous block {} is not a block hash: {error}",
                template.previousblockhash
            ),
        })?;

    context
        .payout
        .get_output_distribution(
            &context.chain_store_handle,
            anchor,
            PayingBlock::new(bitcoin_difficulty, bch_prev, share_version),
            total_amount,
            &context.config,
        )
        .map_err(|error| WorkError {
            message: format!("Payout distribution failed: {error}"),
        })
}

/// How many times one template is trimmed for the pool's coinbase before
/// the job is given up. Each round drops at least the bytes the coinbase was
/// over by and pays the window again on the lower value, which leaves the
/// coinbase the same size or smaller, so a second round is already rare.
const MAX_TEMPLATE_TRIMS: usize = 4;

/// Build a PreparedNotifyParams from a template using the notify context.
///
/// Queries chain state (tip, uncles, difficulty) and prepares the
/// pre-serialized notify template for per-miner customization.
fn build_prepared_notify(
    template: &Arc<BlockTemplate>,
    clean_jobs: bool,
    context: &mut NotifyContext,
) -> Result<PreparedNotifyParams, WorkError> {
    let (tip, uncles) = context
        .chain_store_handle
        .get_mining_base_and_uncles()
        .map_err(|error| WorkError {
            message: format!("Failed to get mining base: {error}"),
        })?;
    let parent = context
        .chain_store_handle
        .get_asert_parent(&tip)
        .map_err(|error| WorkError {
            message: format!("Failed to read the mining base for ASERT: {error}"),
        })?;
    let target = context.pool_difficulty.calculate_target_clamped(parent);
    context.tracker.set_pool_target(target);
    // Bitcoin Cash shares follow the mining base's rule version, or the next
    // one once 95% of the vote span's work desires it (`next_share_version`).
    let (share_version, band_cap, pool_hashrate, weak) = if context.config.chain
        == crate::config::Chain::BitcoinCash
    {
        let mining_base = context
            .chain_store_handle
            .get_share_header(&tip)
            .map_err(|error| WorkError {
                message: format!(
                    "Failed to read the mining base's share version and band: {error}"
                ),
            })?;
        let share_version =
            next_share_version(mining_base.share_version.version, parent.height, || {
                context
                    .chain_store_handle
                    .tally_share_version_votes(&tip, parent.height)
            })
            .map_err(|error| WorkError {
                message: format!("Failed to tally the share version vote: {error}"),
            })?;
        //* Every share on this template carries the band cap one step
        //* from the mining base's, and the node sizes heavier jobs and
        //* lowers payout levels from the pool's recent hashrate.
        (
            share_version,
            next_band_cap(&ParentBand::from_header(&mining_base)),
            bch_pool_hashrate(parent.height, &context.chain_store_handle),
            Some(template_weak_shares(
                &mining_base,
                tip,
                parent.height,
                context,
            )),
        )
    } else {
        (ShareVersion::CURRENT, BAND_CAP_UNIT, None, None)
    };
    let (weak_ratio, weak_shares, weak_asking, weak_target) =
        weak.unwrap_or((crate::shares::weak::GENESIS_WEAK_RATIO, Vec::new(), 0, None));
    let share_rate_limit =
        pool_hashrate.and_then(|pool_hashrate| bch_share_rate_limit(template, pool_hashrate));

    let share_transactions = context
        .share_transaction_pool
        .as_ref()
        .map(|pool| pool.select_for_share(tip))
        .unwrap_or_default();

    //* A Bitcoin Cash coinbase paying many miners can be larger than the
    //* room BCHN leaves in a full template. Drop BCHN's cheapest
    //* transactions until it fits, then pay the window again on the lower
    //* coinbase value: the payouts, and so the coinbase's size, follow it.
    let mut template = Arc::clone(template);
    for round in 0..=MAX_TEMPLATE_TRIMS {
        //* Anchor the payout on the same `tip` we commit as prev_share_blockhash
        //* below, so a confirmed-chain advance between reads cannot make the
        //* coinbase pay a window inconsistent with its declared prev.
        let output_distribution =
            build_output_distribution(&template, tip, share_version.version, context)?;
        let pays_paying_share_alone = context.payout.pays_paying_share_alone();
        let weights = context.payout.pplns_weights();
        let merge_tokens = context.merge_tokens.as_mut().and_then(TokenFile::current);
        let (output_distribution, merge_tokens) = merge_token_payouts(
            &template,
            share_version.version,
            output_distribution,
            weights.as_ref(),
            merge_tokens,
            context,
        )?;

        //* The coinbases of this template depend only on it, the payouts
        //* and whether the window paid no entry, so they are measured
        //* before the share's other parts are moved in.
        let builder = PreparedNotifyParamsBuilder::new(
            Arc::clone(&template),
            output_distribution,
            context.coinbase_tag.as_bytes(),
            clean_jobs,
        )
        .payout_split(PayoutSplit::for_chain(
            context.config.chain,
            merge_tokens.is_some(),
        ))
        .merge_tokens(merge_tokens)
        .include_merge_mining(context.config.chain == crate::config::Chain::BitcoinCash)
        .paying_share_alone(
            pays_paying_share_alone.then(|| context.config.bootstrap_address().clone()),
        );

        // The out-of-band service leaves this much room in the next template
        // it fills, so it is told also when the block below fails for want
        // of it.
        let fit = builder.bch_coinbase_fit()?;
        if let Some(fit) = fit {
            context.tracker.coinbase_size().set(fit.size);
        }
        let trimmed = match fit.and_then(|fit| fit.excess) {
            Some(excess) if round < MAX_TEMPLATE_TRIMS => template
                .without_cheapest_transactions(excess.saturating_add(TRIMMED_TEMPLATE_SPARE)),
            _ => None,
        };
        let Some(trimmed) = trimmed else {
            return builder
                .share_chain_id(Some(context.coinbase_tag.share_chain_id()))
                .pplns_weights(weights)
                .prev_share_blockhash(tip)
                .uncles(uncles)
                .bits(target)
                .donation_address(context.config.donation_address().cloned())
                .donation(context.config.donation)
                .fee_address(context.config.fee_address().cloned())
                .fee(context.config.fee)
                .miner_donations(miner_donation_address(&context.config))
                .share_version(share_version)
                .band_cap(band_cap)
                .share_rate_limit(share_rate_limit)
                .target_ceiling(Some(context.pool_difficulty.target_ceiling()))
                .weak_shares(weak_ratio, weak_shares, weak_asking)
                .weak_target(weak_target)
                .pool_hashrate(pool_hashrate)
                .payout_level(context.config.payout_level())
                .spend_cost(context.config.spend_cost())
                .share_transactions(share_transactions)
                .build();
        };
        info!(
            "Dropped {} of {} template transactions ({} sat of fees) at height {} so the pool's \
             coinbase fits the {}-byte block size limit",
            template.transactions.len() - trimmed.transactions.len(),
            template.transactions.len(),
            template.coinbasevalue - trimmed.coinbasevalue,
            template.height,
            template.sizelimit
        );
        template = Arc::new(trimmed);
    }
    unreachable!("the last round builds without trimming")
}

/// The weak shares of a Bitcoin Cash template on `mining_base` (`tip`, at
/// `mining_base_height`): the weak ratio its shares carry, one step from the
/// mining base's; the weak shares they carry, from the node's weak pool,
/// oldest parent first, as many as fit one share
/// (`prepared_notify::fit_weak_shares`) and more than `WEAK_IDLE_CAP` only
/// as far as the asking ones allow (`shares::weak::keep_within_asks`); how
/// many of those ask for an easier weak target ([`asking_weak_shares`]); and
/// the mining base's weak target, which jobs at the minimum turn submissions
/// into weak shares at. Without a weak pool the shares carry none.
///
/// A share commits how many of its weak shares ask, so when that cannot be
/// counted, a parent's header failing to read, the shares carry none, which
/// is always valid.
fn template_weak_shares(
    mining_base: &crate::shares::share_block::ShareHeader,
    tip: bitcoin::BlockHash,
    mining_base_height: u32,
    context: &NotifyContext,
) -> (u32, Vec<WeakShare>, u16, Option<bitcoin::Target>) {
    let ceiling = context.pool_difficulty.target_ceiling();
    let weak_target = parent_weak_target(mining_base, ceiling);
    let weak_shares = fit_weak_shares(
        context
            .weak_pool
            .as_ref()
            .map(|pool| pool.select_for_share(tip, mining_base_height))
            .unwrap_or_default(),
    );
    let (weak_shares, weak_asking) = match asking_weak_shares(
        weak_shares,
        (tip, weak_target),
        ceiling,
        &context.chain_store_handle,
    ) {
        Ok(offered) => {
            let kept = keep_within_asks(offered);
            let weak_asking = kept.iter().filter(|(_, asks)| *asks).count();
            (
                kept.into_iter().map(|(weak_share, _)| weak_share).collect(),
                //* At most WEAK_CAP, 640, of them.
                weak_asking as u16,
            )
        }
        Err(error) => {
            debug!("No weak shares for a share on {tip}: cannot count the ones asking: {error}");
            (Vec::new(), 0)
        }
    };
    (
        next_weak_ratio(
            mining_base.weak_ratio,
            mining_base.weak_count,
            mining_base.weak_asking,
        ),
        weak_shares,
        weak_asking,
        Some(weak_target),
    )
}

/// `weak_shares`, each with whether it asks for an easier weak target
/// (`shares::weak::weak_share_asks`): whether its `wanted_bits` is easier
/// than the weak target it met, its own parent's. A share carrying them
/// commits the number asking as `weak_asking`, exactly as every node counts
/// it when it validates that share.
///
/// `mining_base` is the mining base's hash and its weak target, already in
/// hand; the header of each other parent is read once, at most `WEAK_DEPTH`
/// of them.
fn asking_weak_shares(
    weak_shares: Vec<WeakShare>,
    mining_base: (bitcoin::BlockHash, bitcoin::Target),
    ceiling: bitcoin::CompactTarget,
    chain_store_handle: &ChainStoreHandle,
) -> Result<Vec<(WeakShare, bool)>, StoreError> {
    let mut weak_targets = HashMap::with_capacity(WEAK_DEPTH as usize);
    weak_targets.insert(mining_base.0, mining_base.1);
    let mut offered = Vec::with_capacity(weak_shares.len());
    for weak_share in weak_shares {
        let parent = weak_share.header.prev_share_blockhash;
        let weak_target = match weak_targets.get(&parent) {
            Some(weak_target) => *weak_target,
            None => {
                let parent_header = chain_store_handle.get_share_header(&parent)?;
                let weak_target = parent_weak_target(&parent_header, ceiling);
                weak_targets.insert(parent, weak_target);
                weak_target
            }
        };
        let asks = weak_share_asks(&weak_share.header, weak_target);
        offered.push((weak_share, asks));
    }
    Ok(offered)
}

/// The Bitcoin Cash pool's hashrate from the newest
/// [`POOL_HASHRATE_SHARES`] confirmed shares up to `tip_height`. `None`
/// while the chain is too short or the read fails: every job is then at the
/// minimum and at its miner's chosen payout level, which is always valid, so
/// a node that cannot estimate the pool's block rate loses nothing but the
/// heavier shares and the level policy.
fn bch_pool_hashrate(tip_height: u32, chain_store_handle: &ChainStoreHandle) -> Option<f64> {
    let from_height = tip_height.saturating_sub(POOL_HASHRATE_SHARES - 1);
    let headers = chain_store_handle
        .get_confirmed_headers_in_range(from_height, tip_height)
        .inspect_err(|error| {
            debug!("No pool hashrate for heavier shares, every job at the minimum: {error}")
        })
        .ok()?;
    recent_pool_hashrate(&headers)
}

/// The share rate above which a Bitcoin Cash miner gets heavier shares on
/// `template` (`band_policy::share_rate_limit`): `pool_hashrate` against
/// the template's block target.
fn bch_share_rate_limit(template: &BlockTemplate, pool_hashrate: f64) -> Option<f64> {
    let block_bits = bitcoin::pow::CompactTarget::from_unprefixed_hex(&template.bits).ok()?;
    Some(share_rate_limit(pool_hashrate, block_bits))
}

/// The payouts of jobs that merge-mine `merge_tokens` for every miner, and
/// the tokens they carry.
///
/// Every such job's share is a token share, following `share_version`, whose
/// header must pass the check peers make of it
/// ([`template_meets_token_asert`]), and its coinbase follows the
/// token share's limit (`PayoutSplit::for_chain`): the same weights, cuts
/// and amounts, split again at that limit, as each validator rebuilds them.
/// Without the window's weights (a node that has not built one yet) the
/// split cannot be redone, and the template is mined without tokens.
fn merge_token_payouts(
    template: &BlockTemplate,
    share_version: u32,
    output_distribution: CoinbasePayouts,
    weights: Option<&PplnsWeights>,
    merge_tokens: Option<Arc<TokenSet>>,
    context: &NotifyContext,
) -> Result<(CoinbasePayouts, Option<Arc<TokenSet>>), WorkError> {
    let Some(merge_tokens) = merge_tokens else {
        return Ok((output_distribution, None));
    };
    if let Err(reason) = template_meets_token_asert(
        template,
        share_version,
        &context.config,
        &context.chain_store_handle,
    ) {
        warn!(
            "Template at height {} fails the ASERT band token shares must meet ({reason}); it is mined without merge-mined tokens",
            template.height
        );
        return Ok((output_distribution, None));
    }
    let Some(weights) = weights else {
        warn!("No PPLNS weights for this template yet; it is mined without merge-mined tokens");
        return Ok((output_distribution, None));
    };
    let payouts = build_pplns_outputs(
        template.coinbasevalue,
        weights,
        &context.config.donation_address().cloned(),
        context.config.donation,
        &context.config.fee_address().cloned(),
        context.config.fee,
        PayoutSplit::for_chain(context.config.chain, true),
    )
    .map_err(|error| WorkError {
        message: format!("Token share payouts failed: {error}"),
    })?;
    Ok((payouts, Some(merge_tokens)))
}

/// Whether a token share of `share_version` mined on `template` would pass the
/// ASERT checks peers run on token shares (`validate_token_share_asert`,
/// [`BchAsert::check_token_share_bits`]): its nBits after its previous block,
/// with its `curtime` standing in for the header's time. A network without an
/// ASERT anchor (regtest, scalenet) always passes.
fn template_meets_token_asert(
    template: &BlockTemplate,
    share_version: u32,
    config: &StratumConfig<crate::config::Parsed>,
    chain_store_handle: &ChainStoreHandle,
) -> Result<(), String> {
    let Some(asert) = config.bitcoin_cash_network.and_then(BchAsert::for_network) else {
        return Ok(());
    };
    let bits = bitcoin::pow::CompactTarget::from_unprefixed_hex(&template.bits)
        .map_err(|error| format!("template bits {}: {error}", template.bits))?;
    let prev = template
        .previousblockhash
        .parse::<bitcoin::BlockHash>()
        .map_err(|error| format!("template previous block: {error}"))?;
    let known_prev = chain_store_handle
        .get_bch_header(&prev)
        .map_err(|error| format!("reading header {prev}: {error}"))?;
    asert.check_token_share_bits(
        share_version,
        bits,
        template.curtime,
        u64::from(template.height),
        known_prev.map(|known| known.tick_info()),
    )
}

/// The address a miner's own `donation=` choice pays: the node's configured
/// `donation_address` on a Bitcoin Cash node in P2Pool mode, which builds
/// every miner's jobs and shares itself. `None` elsewhere: a Bitcoin node or
/// Hydrapool mode mines with the node's donation and refuses the option, and
/// a Bitcoin Cash node without `donation_address` refuses a choice above 0.
fn miner_donation_address(config: &StratumConfig<crate::config::Parsed>) -> Option<PayoutAddress> {
    match (config.chain, config.mode) {
        (crate::config::Chain::BitcoinCash, crate::config::PoolMode::P2poolv2) => {
            config.miner_donation_address().cloned()
        }
        _ => None,
    }
}

/// NotifyCmd is used to send a new block template to the notifier.
pub enum NotifyCmd {
    /// Send a new block template to all connected miners.
    SendToAll {
        /// The block template to notify clients about.
        template: Arc<BlockTemplate>,
    },
    /// Rebuild and resend work using the latest template.
    ///
    /// Sent by the organise worker when the mining base moves (see
    /// `OrganiseWorker::notify_if_mining_base_moved`): miners need work on
    /// the new base, with its payout distribution, so they do not build
    /// uncles on the previous one.
    NewNotify,
    /// Withdraw mining work until the next template.
    ///
    /// Sent by the template poller once the node has given no template for
    /// [`LOST_CONTACT_AFTER`], and by the Template Provider client once no
    /// provider connection has published one for as long: the latest
    /// template may no longer build on the node's tip, so mining
    /// connections close and no Job Declaration token
    /// is allocated, rather than miners hashing work that cannot pay. The
    /// next template publishes work again, with clean jobs.
    Withdraw,
    /// Send `template` with clean jobs, and forget every job whose template
    /// holds one of `dropped`.
    ///
    /// Sent by the out-of-band service (`out_of_band::service`) when a
    /// transaction in work it published must leave: a coin it spends was
    /// spent in public, and the public mempool wins. A block found on a job
    /// handed out earlier would still carry it.
    Drop {
        /// The template to send, without the dropped transactions.
        template: Arc<BlockTemplate>,
        /// The txids that must leave every job.
        dropped: Vec<bitcoin::Txid>,
    },
}

/// Sender half of the notify command channel.
pub type NotifySender = mpsc::Sender<NotifyCmd>;
pub type NotifyReceiver = mpsc::Receiver<NotifyCmd>;

/// Build a PreparedNotifyParams and publish it via the watch channel.
///
/// A preparation failure withdraws the previous job from both mining and Job
/// Declaration, and returns `Ok(false)` so a later template can recover. A
/// template too full for the pool's coinbase is trimmed first
/// ([`BlockTemplate::without_cheapest_transactions`]); it fails only when even
/// that cannot make room.
/// Returns `Ok(true)` after publishing, or `Err` if all receivers were dropped.
fn publish_prepared_notify(
    template: &Arc<BlockTemplate>,
    clean_jobs: bool,
    context: &mut NotifyContext,
    template_tx: &watch::Sender<Option<Arc<PreparedNotifyParams>>>,
) -> Result<bool, WorkError> {
    publish_prepared_notify_checked(
        template,
        clean_jobs,
        context,
        template_tx,
        trusted_share::is_deep_split_stopped(),
    )
}

fn publish_prepared_notify_checked(
    template: &Arc<BlockTemplate>,
    clean_jobs: bool,
    context: &mut NotifyContext,
    template_tx: &watch::Sender<Option<Arc<PreparedNotifyParams>>>,
    deep_split_stopped: bool,
) -> Result<bool, WorkError> {
    if deep_split_stopped {
        warn!(
            "Withdrawing mining work at height {}: paused after a deep share-chain split; set [network] trusted_share and restart",
            template.height
        );
        context.pool_transactions.clear_prepared();
        template_tx.send(None).map_err(|_| WorkError {
            message: "All template receivers dropped".to_string(),
        })?;
        return Ok(false);
    }
    let prepared = match build_prepared_notify(template, clean_jobs, context) {
        Ok(prepared) => {
            let prepared = Arc::new(prepared);
            context
                .pool_transactions
                .set_prepared(Arc::clone(&prepared));
            if let Ok(compact_target) =
                bitcoin::pow::CompactTarget::from_unprefixed_hex(&template.bits)
            {
                let chain_difficulty = template
                    .previousblockhash
                    .parse::<bitcoin::BlockHash>()
                    .ok()
                    .and_then(|prev| context.chain_store_handle.chain_difficulty_for_prev(&prev));
                context
                    .tracker
                    .set_network_difficulty(compact_target, chain_difficulty);
            }
            Some(prepared)
        }
        Err(reason) => {
            warn!(
                "Withdrawing mining work at height {}: {reason}; waiting for a fitting template",
                template.height
            );
            context.pool_transactions.clear_prepared();
            None
        }
    };
    let published = prepared.is_some();
    template_tx.send(prepared).map_err(|_| WorkError {
        message: "All template receivers dropped".to_string(),
    })?;
    Ok(published)
}

/// Start the notifier task that broadcasts prepared templates via a watch channel.
///
/// Listens for new block templates on notifier_rx, builds a
/// PreparedNotifyParams once per template, and publishes it via the
/// watch channel. Each connection handler receives the prepared
/// template and builds per-miner notifies independently.
///
/// A template that cannot be prepared withdraws the previous work. Mining
/// connections close on that withdrawal, rather than leaving miners hashing a
/// stale previousblockhash. The worker stays available for the next template or
/// a rebuild of the latest template, and recovery always clears previous jobs.
///
/// A template that only brings new transactions waits for the next job, or for
/// `REFRESH_INTERVAL` after the last one (`Refresh`).
///
/// Returns when the command channel or all template receivers have closed.
///
/// On Bitcoin Cash `share_transaction_pool` supplies the share transactions
/// each notify's shares carry, and `weak_pool` their weak shares; Bitcoin
/// passes `None` for both.
///
/// A token file (`merge_mining_tokens`) that cannot be read or is not valid
/// returns at once too, so a node never starts mining without the tokens it
/// was told to merge-mine.
///
/// Every coinbase carries `coinbase_tag` as its signature push, and every
/// job a miner declares on these params must name its share chain
/// (`stratum::work::coinbase_tag`).
#[allow(clippy::too_many_arguments)] // wiring constructor: each parameter is a distinct collaborator, a params struct would only move the list
pub async fn start_notify(
    mut notifier_rx: mpsc::Receiver<NotifyCmd>,
    template_tx: watch::Sender<Option<Arc<PreparedNotifyParams>>>,
    chain_store_handle: ChainStoreHandle,
    config: &StratumConfig<crate::config::Parsed>,
    coinbase_tag: NodeCoinbaseTag,
    payout: Box<dyn PayoutDistribution + Send>,
    pool_difficulty: pool_difficulty::PoolDifficulty,
    pool_transactions: PoolTransactionCache,
    share_transaction_pool: Option<ShareTransactionPool>,
    weak_pool: Option<WeakPool>,
    tracker: Arc<JobTracker>,
) {
    let merge_tokens = match config
        .merge_mining_tokens
        .as_deref()
        .map(TokenFile::open)
        .transpose()
    {
        Ok(merge_tokens) => merge_tokens,
        Err(reason) => {
            error!("Cannot merge-mine the tokens in merge_mining_tokens, shutting down: {reason}");
            return;
        }
    };
    // `/jd_prepare` writes the chain line of the jobs built here.
    tracker.set_share_chain_id(coinbase_tag.share_chain_id());

    let mut notify_context = NotifyContext {
        chain_store_handle,
        config: config.clone(),
        coinbase_tag,
        pool_difficulty,
        payout,
        pool_transactions,
        share_transaction_pool,
        tracker,
        merge_tokens,
        weak_pool,
    };

    let mut latest_template: Option<Arc<BlockTemplate>> = None;
    let mut work_available = false;
    let mut refresh = Refresh::default();

    loop {
        let cmd = tokio::select! {
            cmd = notifier_rx.recv() => match cmd {
                Some(cmd) => cmd,
                None => return,
            },
            () = refresh.due() => match &latest_template {
                Some(template) => NotifyCmd::SendToAll {
                    template: Arc::clone(template),
                },
                None => {
                    refresh.withdrawn();
                    continue;
                }
            },
        };
        match cmd {
            NotifyCmd::SendToAll { template } => {
                // New bits on the same parent, as a test network's
                // minimum-difficulty rule brings, also clean the jobs.
                let clean_jobs = !work_available
                    || latest_template.is_none()
                    || latest_template.as_ref().unwrap().previousblockhash
                        != template.previousblockhash
                    || latest_template.as_ref().unwrap().bits != template.bits;
                let only_transactions = latest_template
                    .as_ref()
                    .is_some_and(|latest| latest.only_transactions_changed(&template));
                latest_template = Some(Arc::clone(&template));
                // After a deep split this publish withdraws the work instead.
                if !clean_jobs
                    && only_transactions
                    && !trusted_share::is_deep_split_stopped()
                    && refresh.holds(template.coinbasevalue)
                {
                    debug!("Only new transactions: they go out with the next job");
                    continue;
                }

                match publish_prepared_notify(
                    &template,
                    clean_jobs,
                    &mut notify_context,
                    &template_tx,
                ) {
                    Ok(published) => {
                        work_available = published;
                        refresh.given(template.coinbasevalue);
                    }
                    Err(error) => {
                        error!("Failed to publish notify, shutting down: {error}");
                        return;
                    }
                }
            }
            NotifyCmd::Drop { template, dropped } => {
                let forgotten = notify_context.tracker.forget_jobs_holding(&dropped);
                info!(
                    "Replacing work without {} dropped out-of-band transaction(s); forgot {forgotten} job(s) holding them",
                    dropped.len()
                );
                latest_template = Some(Arc::clone(&template));
                match publish_prepared_notify(&template, true, &mut notify_context, &template_tx) {
                    Ok(published) => {
                        work_available = published;
                        refresh.given(template.coinbasevalue);
                    }
                    Err(error) => {
                        error!("Failed to publish notify, shutting down: {error}");
                        return;
                    }
                }
            }
            NotifyCmd::NewNotify => {
                if let Some(ref template) = latest_template {
                    debug!("NewNotify: sending notify with latest template");
                    match publish_prepared_notify(template, true, &mut notify_context, &template_tx)
                    {
                        Ok(published) => {
                            work_available = published;
                            refresh.given(template.coinbasevalue);
                        }
                        Err(error) => {
                            error!("Failed to publish new notify, shutting down: {error}");
                            return;
                        }
                    }
                } else {
                    debug!("NewNotify received but no template available yet");
                }
            }
            NotifyCmd::Withdraw => {
                let deep_split_stopped = trusted_share::is_deep_split_stopped();
                let had_template = latest_template.take().is_some();
                refresh.withdrawn();
                if deep_split_stopped && (work_available || had_template) {
                    warn!(
                        "Withdrawing mining work: paused after a deep share-chain split; set [network] trusted_share and restart"
                    );
                    notify_context.pool_transactions.clear_prepared();
                    if template_tx.send(None).is_err() {
                        error!(
                            "Failed to withdraw work, shutting down: all template receivers dropped"
                        );
                        return;
                    }
                    work_available = false;
                } else if had_template {
                    warn!(
                        "Withdrawing mining work: no template for {} seconds; waiting for one",
                        LOST_CONTACT_AFTER.as_secs()
                    );
                    notify_context.pool_transactions.clear_prepared();
                    if template_tx.send(None).is_err() {
                        error!(
                            "Failed to withdraw work, shutting down: all template receivers dropped"
                        );
                        return;
                    }
                    work_available = false;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::refresh::REFRESH_INTERVAL;
    use super::*;
    use crate::accounting::OutputPair;
    use crate::accounting::payout::payout_distribution::MockPayoutDistribution;
    use crate::accounting::payout::sharechain_pplns::pplns_window::paying_share_alone_weights;
    use crate::config::BitcoinCashNetwork;
    use crate::pool_difficulty::AsertParent;
    use crate::shares::bch_asert::{U256, get_compact};
    use crate::shares::bch_headers::KnownBchHeader;
    use crate::shares::share_version::{SHARE_VERSION_VOTE_DEPTH, VersionTally};
    #[cfg(feature = "stratum-v1")]
    use crate::stratum::messages::Notify;
    use crate::stratum::work::block_template::{BlockTemplate, TemplateTransaction};
    use crate::stratum::work::coinbase::{EXTRANONCE_SEPARATOR, extract_outputs_from_coinbase2};
    use crate::stratum::work::prepared_notify::PreparedNotifyParamsBuilder;
    #[cfg(feature = "stratum-v1")]
    use crate::stratum::work::prepared_notify::build_notify_from_prepared;
    use crate::stratum::work::prepared_notify::insert_miner_job;
    use crate::stratum::work::tracker::start_tracker_actor;
    use crate::test_utils::TestShareBlockBuilder;
    use crate::test_utils::genesis_for_tests;
    use crate::test_utils::make_test_share_address;
    use crate::test_utils::test_share_chain_id;
    use crate::test_utils::token_share_header_after_mainnet_switch;
    use bitcoin::CompactTarget;
    use bitcoin::CompressedPublicKey;
    use bitcoin::hashes::Hash;
    use bitcoin::{Address, Amount, Network, ScriptBuf, TxOut};
    use mockall::predicate::eq;
    use p2poolv2_wallet::bch_share::BchShareNetwork;
    use std::collections::HashMap;
    use std::str::FromStr;
    use tokio::sync::mpsc;

    /// Create a mock payout that returns a fixed output distribution.
    fn mock_payout_with_distribution(distribution: Vec<OutputPair>) -> MockPayoutDistribution {
        let mut mock_payout = MockPayoutDistribution::default();
        mock_payout.expect_pplns_weights().returning(|| None);
        mock_payout
            .expect_pays_paying_share_alone()
            .returning(|| false);
        mock_payout
            .expect_get_output_distribution()
            .return_once(move |_, _, _, _, _| Ok(CoinbasePayouts::direct(distribution)));
        mock_payout
    }

    #[cfg(feature = "stratum-v1")]
    #[tokio::test]
    async fn test_build_notify_from_gbt_and_compare_to_expected() {
        let data = include_str!(
            "../../../../p2poolv2_tests/test_data/gbt/regtest/ckpool/one-txn/gbt.json"
        );
        let template: BlockTemplate =
            serde_json::from_str(data).expect("Failed to parse BlockTemplate");

        let test_distribution = vec![OutputPair {
            address: "bcrt1qe2qaq0e8qlp425pxytrakala7725dynwhknufr"
                .parse::<bitcoin::Address<_>>()
                .unwrap()
                .assume_checked()
                .into(),
            amount: Amount::from_sat(template.coinbasevalue),
        }];

        let prepared =
            PreparedNotifyParamsBuilder::new(Arc::new(template), test_distribution, &[], false)
                .bits(bitcoin::CompactTarget::from_consensus(0x1d00ffff))
                .build()
                .expect("Failed to build prepared notify");

        let address: PayoutAddress = "bcrt1qe2qaq0e8qlp425pxytrakala7725dynwhknufr"
            .parse()
            .unwrap();
        let tracker_handle = start_tracker_actor();
        let notify_json = build_notify_from_prepared(
            &prepared,
            Some(&address),
            Some(p2poolv2_wallet::share_owner::ShareOwner::Taproot(
                make_test_share_address(1, bitcoin::Network::Signet).witness_program(),
            )),
            &tracker_handle,
        )
        .expect("Failed to build notify");

        let notify: Notify = serde_json::from_str(&notify_json).expect("Invalid notify JSON");

        // Compare all fields except job_id (random) and coinbase which has current time component
        assert_eq!(notify.params.version, "20000000");
        assert_eq!(notify.params.nbits, "207fffff");
        assert_eq!(notify.params.ntime, "68300262"); // we use curtime from gbt
        assert!(!notify.params.clean_jobs);
        assert_eq!(
            notify.params.prevhash,
            "aadbdeb0c770ef1cc9115a42aa0a34e91732c422c0cd7ddbe71b3d9145f85fa6"
        );

        assert_eq!(
            notify.params.merkle_branches,
            vec!["fecdf8cf1147587b0b3a262b16a955849053c6dfe0239718559f6a3d3ed20523".to_string()]
        );
    }

    /// A failed payout resolution withdraws work without ending the notifier.
    #[tokio::test]
    async fn test_start_notify_withdraws_when_a_template_cannot_be_prepared() {
        let (template_tx, mut template_rx) =
            watch::channel::<Option<Arc<PreparedNotifyParams>>>(None);
        let (notify_tx, notify_rx) = mpsc::channel::<NotifyCmd>(10);

        let mut chain_store_handle = ChainStoreHandle::default();
        let genesis = genesis_for_tests();
        let genesis_hash = genesis.block_hash();
        let genesis_header = genesis.header.clone();
        chain_store_handle
            .expect_get_mining_base_and_uncles()
            .returning(move || Ok((genesis_hash, vec![])));
        chain_store_handle.expect_get_asert_parent().returning(|_| {
            let genesis_header = genesis_for_tests().header;
            Ok(AsertParent::from_header(
                &genesis_header,
                0,
                genesis_header.time,
            ))
        });
        chain_store_handle
            .expect_chain_difficulty_for_prev()
            .returning(|_| None);

        let pool_difficulty =
            pool_difficulty::PoolDifficulty::new(genesis_header.bits, genesis_header.time, 0);
        let stratum_config = StratumConfig::new_for_test_default().parse().unwrap();

        // The payout anchor cannot be resolved, which is persistent: the mining
        // base does not move while confirmation is stalled.
        let mut mock_payout = MockPayoutDistribution::default();
        mock_payout
            .expect_get_output_distribution()
            .returning(|_, _, _, _, _| Err("no payout distribution for anchor".into()));

        let task_handle = tokio::spawn(async move {
            start_notify(
                notify_rx,
                template_tx,
                chain_store_handle,
                &stratum_config,
                NodeCoinbaseTag::new("", "", test_share_chain_id()),
                Box::new(mock_payout),
                pool_difficulty,
                PoolTransactionCache::new(),
                None,
                None,
                start_tracker_actor(),
            )
            .await;
        });

        let data = include_str!(
            "../../../../p2poolv2_tests/test_data/gbt/regtest/ckpool/one-txn/gbt.json"
        );
        let gbt_json: serde_json::Value = serde_json::from_str(data).expect("Invalid JSON");
        let template: BlockTemplate =
            serde_json::from_value(gbt_json).expect("Failed to parse BlockTemplate");
        notify_tx
            .send(NotifyCmd::SendToAll {
                template: Arc::new(template),
            })
            .await
            .expect("Failed to send template");

        tokio::time::timeout(std::time::Duration::from_secs(5), template_rx.changed())
            .await
            .expect("notifier must withdraw work when preparation fails")
            .expect("notifier must keep its template sender open");

        assert!(
            template_rx.borrow_and_update().is_none(),
            "no job may be published from a template that failed to prepare"
        );
        assert!(!task_handle.is_finished());
        drop(notify_tx);
        task_handle.await.expect("notifier task panicked");
    }

    /// An oversized BCH job withdraws the old work, and the next fitting
    /// template is published with clean_jobs even at the same BCH chain tip.
    /// Either says how large the coinbase is, so that whoever fills the next
    /// template can leave room for it.
    #[tokio::test]
    async fn test_start_notify_recovers_after_an_oversized_bch_template() {
        let (template_tx, mut template_rx) = watch::channel(None);
        let (notify_tx, notify_rx) = mpsc::channel(10);
        let mut chain_store_handle = ChainStoreHandle::default();
        let genesis = genesis_for_tests();
        let genesis_hash = genesis.block_hash();
        let genesis_header = genesis.header.clone();
        chain_store_handle
            .expect_get_mining_base_and_uncles()
            .returning(move || Ok((genesis_hash, vec![])));
        chain_store_handle.expect_get_asert_parent().returning(|_| {
            let header = genesis_for_tests().header;
            Ok(AsertParent::from_header(&header, 0, header.time))
        });
        chain_store_handle
            .expect_get_share_header()
            .returning(|_| Ok(genesis_for_tests().header));
        chain_store_handle
            .expect_chain_difficulty_for_prev()
            .returning(|_| None);
        chain_store_handle
            .expect_get_confirmed_headers_in_range()
            .returning(|_, _| Ok(vec![]));
        let pool_difficulty =
            pool_difficulty::PoolDifficulty::new(genesis_header.bits, genesis_header.time, 0);
        let mut config = StratumConfig::new_for_test_default().parse().unwrap();
        config.chain = crate::config::Chain::BitcoinCash;
        config.bitcoin_cash_network = Some(BitcoinCashNetwork::Regtest);
        let address = PayoutAddress::from(Address::p2pkh(
            bitcoin::PubkeyHash::from_byte_array([0x22; 20]),
            Network::Regtest,
        ));
        let mut payout = MockPayoutDistribution::default();
        payout.expect_pplns_weights().returning(|| None);
        payout.expect_pays_paying_share_alone().returning(|| false);
        payout
            .expect_get_output_distribution()
            .returning(move |_, _, _, amount, _| {
                Ok(CoinbasePayouts::direct(vec![OutputPair {
                    address: address.clone(),
                    amount,
                }]))
            });
        let tracker = start_tracker_actor();
        let coinbase_size = tracker.coinbase_size().clone();
        let task_handle = tokio::spawn(async move {
            start_notify(
                notify_rx,
                template_tx,
                chain_store_handle,
                &config,
                NodeCoinbaseTag::new("", "", test_share_chain_id()),
                Box::new(payout),
                pool_difficulty,
                PoolTransactionCache::new(),
                None,
                None,
                tracker,
            )
            .await;
        });
        let template: BlockTemplate = serde_json::from_str(include_str!(
            "../../../../bitcoindrpc/test_data/bchn-regtest-template.json"
        ))
        .unwrap();
        notify_tx
            .send(NotifyCmd::SendToAll {
                template: Arc::new(template.clone()),
            })
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), template_rx.changed())
            .await
            .unwrap()
            .unwrap();
        assert!(template_rx.borrow_and_update().is_some());
        let size = coinbase_size.get();
        assert!(size > 0);
        coinbase_size.set(0);

        let mut oversized = template.clone();
        oversized.sizelimit = 81;
        oversized.validate_bch().unwrap();
        notify_tx
            .send(NotifyCmd::SendToAll {
                template: Arc::new(oversized),
            })
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), template_rx.changed())
            .await
            .unwrap()
            .unwrap();
        assert!(template_rx.borrow_and_update().is_none());
        assert!(!task_handle.is_finished());
        assert_eq!(coinbase_size.get(), size);

        notify_tx
            .send(NotifyCmd::SendToAll {
                template: Arc::new(template.clone()),
            })
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), template_rx.changed())
            .await
            .unwrap()
            .unwrap();
        let prepared = template_rx.borrow_and_update().clone().unwrap();
        assert_eq!(
            prepared.template().previousblockhash,
            template.previousblockhash
        );
        // Stratum V1 miners are told to drop their older jobs.
        #[cfg(feature = "stratum-v1")]
        {
            let tracker = start_tracker_actor();
            let notify: Notify = serde_json::from_str(
                &build_notify_from_prepared(&prepared, None, None, &tracker).unwrap(),
            )
            .unwrap();
            assert!(notify.params.clean_jobs);
        }
        drop(notify_tx);
        task_handle.await.unwrap();
    }

    /// A BCHN template too full for the pool's coinbase is no longer
    /// withdrawn: the cheapest transactions are dropped, with the spare
    /// BCHN itself leaves, the coinbase pays the lower value, and the job
    /// fits the block size limit.
    #[tokio::test]
    async fn test_start_notify_trims_a_full_bch_template_for_the_coinbase() {
        let (template_tx, mut template_rx) = watch::channel(None);
        let (notify_tx, notify_rx) = mpsc::channel(10);
        let mut chain_store_handle = ChainStoreHandle::default();
        let genesis = genesis_for_tests();
        let genesis_hash = genesis.block_hash();
        let genesis_header = genesis.header.clone();
        chain_store_handle
            .expect_get_mining_base_and_uncles()
            .returning(move || Ok((genesis_hash, vec![])));
        chain_store_handle.expect_get_asert_parent().returning(|_| {
            let header = genesis_for_tests().header;
            Ok(AsertParent::from_header(&header, 0, header.time))
        });
        chain_store_handle
            .expect_get_share_header()
            .returning(|_| Ok(genesis_for_tests().header));
        chain_store_handle
            .expect_chain_difficulty_for_prev()
            .returning(|_| None);
        chain_store_handle
            .expect_get_confirmed_headers_in_range()
            .returning(|_, _| Ok(vec![]));
        let pool_difficulty =
            pool_difficulty::PoolDifficulty::new(genesis_header.bits, genesis_header.time, 0);
        let mut config = StratumConfig::new_for_test_default().parse().unwrap();
        config.chain = crate::config::Chain::BitcoinCash;
        config.bitcoin_cash_network = Some(BitcoinCashNetwork::Regtest);
        let address = PayoutAddress::from(Address::p2pkh(
            bitcoin::PubkeyHash::from_byte_array([0x22; 20]),
            Network::Regtest,
        ));
        let mut payout = MockPayoutDistribution::default();
        payout.expect_pplns_weights().returning(|| None);
        payout.expect_pays_paying_share_alone().returning(|| false);
        payout
            .expect_get_output_distribution()
            .returning(move |_, _, _, amount, _| {
                Ok(CoinbasePayouts::direct(vec![OutputPair {
                    address: address.clone(),
                    amount,
                }]))
            });
        let task_handle = tokio::spawn(async move {
            start_notify(
                notify_rx,
                template_tx,
                chain_store_handle,
                &config,
                NodeCoinbaseTag::new("", "", test_share_chain_id()),
                Box::new(payout),
                pool_difficulty,
                PoolTransactionCache::new(),
                None,
                None,
                start_tracker_actor(),
            )
            .await;
        });

        let mut template: BlockTemplate = serde_json::from_str(include_str!(
            "../../../../bitcoindrpc/test_data/bchn-regtest-template.json"
        ))
        .unwrap();
        let mut transactions: Vec<_> = (0..60)
            .map(|index| {
                let mut transaction = crate::test_utils::bch_template_transaction(index + 1);
                transaction.fee = 1_000 + u64::from(index);
                transaction
            })
            .collect();
        transactions.sort_by(|a, b| {
            let txid = |t: &crate::stratum::work::block_template::TemplateTransaction| {
                t.txid.parse::<bitcoin::Txid>().unwrap()
            };
            txid(a)
                .as_byte_array()
                .iter()
                .rev()
                .cmp(txid(b).as_byte_array().iter().rev())
        });
        let transaction_bytes: u64 = transactions
            .iter()
            .map(|transaction| transaction.data.len() as u64 / 2)
            .sum();
        template.transactions = transactions;
        template.coinbasevalue += 60 * 1_000 + (0..60).sum::<u64>();
        // Room for the header, the count and every transaction, and 100
        // bytes: less than the pool's coinbase.
        template.sizelimit = 80 + 1 + transaction_bytes + 100;
        template.validate_bch().unwrap();

        notify_tx
            .send(NotifyCmd::SendToAll {
                template: Arc::new(template.clone()),
            })
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), template_rx.changed())
            .await
            .unwrap()
            .unwrap();
        let prepared = template_rx.borrow_and_update().clone().unwrap();
        let trimmed = prepared.template();
        let dropped = template.transactions.len() - trimmed.transactions.len();
        assert!(dropped > 0 && dropped < template.transactions.len());
        // The cheapest went: every kept fee is above every dropped one.
        let kept: std::collections::HashSet<_> = trimmed
            .transactions
            .iter()
            .map(|t| t.txid.clone())
            .collect();
        let lowest_kept = trimmed.transactions.iter().map(|t| t.fee).min().unwrap();
        let dropped_fees: Vec<u64> = template
            .transactions
            .iter()
            .filter(|t| !kept.contains(&t.txid))
            .map(|t| t.fee)
            .collect();
        assert!(dropped_fees.iter().all(|fee| *fee < lowest_kept));
        assert_eq!(
            trimmed.coinbasevalue,
            template.coinbasevalue - dropped_fees.iter().sum::<u64>()
        );
        trimmed.validate_bch().unwrap();
        let tracker = start_tracker_actor();
        insert_miner_job(&prepared, None, None, None, None, &tracker);
        drop(notify_tx);
        task_handle.await.unwrap();
    }

    /// When the window pays no entry, each miner's coinbase pays that miner
    /// alone and can be larger than the node's own. A template with room for
    /// the node's coinbase and not a byte more is trimmed, so a miner with a
    /// larger payout script and their own donation still gets a job on it.
    #[tokio::test]
    async fn a_full_bch_template_keeps_room_for_a_miner_paid_alone() {
        let mut chain_store_handle = ChainStoreHandle::default();
        let genesis = genesis_for_tests();
        let genesis_hash = genesis.block_hash();
        chain_store_handle
            .expect_get_mining_base_and_uncles()
            .returning(move || Ok((genesis_hash, vec![])));
        chain_store_handle.expect_get_asert_parent().returning(|_| {
            let header = genesis_for_tests().header;
            Ok(AsertParent::from_header(&header, 0, header.time))
        });
        chain_store_handle
            .expect_get_share_header()
            .returning(|_| Ok(genesis_for_tests().header));
        chain_store_handle
            .expect_get_confirmed_headers_in_range()
            .returning(|_, _| Ok(vec![]));

        // The node pays its own fee address, so its coinbase has one payout,
        // of the smallest script. The miner's has three: their payout and
        // the donation, both P2SH32, and the node's fee.
        let node_payout = PayoutAddress::from(Address::p2sh_from_hash(
            bitcoin::ScriptHash::from_byte_array([0x22; 20]),
            Network::Regtest,
        ));
        let donation = PayoutAddress::p2sh32([0x33; 32], Network::Regtest);
        let miner = PayoutAddress::p2sh32([0x44; 32], Network::Regtest);
        let mut config = StratumConfig::new_for_test_default();
        config.chain = crate::config::Chain::BitcoinCash;
        config.bitcoin_cash_network = Some(BitcoinCashNetwork::Regtest);
        config.bootstrap_address = node_payout.cashaddr(BchShareNetwork::Regtest).unwrap();
        config.fee_address = node_payout.cashaddr(BchShareNetwork::Regtest);
        config.fee = Some(100);
        config.donation_address = donation.cashaddr(BchShareNetwork::Regtest);
        config.donation = Some(0);
        let config = config.parse().unwrap();

        let weights =
            paying_share_alone_weights(&node_payout, None, None, Some(&node_payout), Some(100))
                .unwrap();
        let mut payout = MockPayoutDistribution::default();
        payout.expect_pays_paying_share_alone().returning(|| true);
        let window_weights = weights.clone();
        payout
            .expect_pplns_weights()
            .returning(move || Some(window_weights.clone()));
        payout
            .expect_get_output_distribution()
            .returning(move |_, _, _, amount, _| {
                build_pplns_outputs(
                    amount.to_sat(),
                    &weights,
                    &None,
                    None,
                    &Some(node_payout.clone()),
                    Some(100),
                    PayoutSplit::for_chain(crate::config::Chain::BitcoinCash, false),
                )
            });
        let mut context = NotifyContext {
            chain_store_handle,
            config,
            coinbase_tag: NodeCoinbaseTag::new("", "", test_share_chain_id()),
            pool_difficulty: pool_difficulty::PoolDifficulty::new(
                genesis.header.bits,
                genesis.header.time,
                0,
            ),
            payout: Box::new(payout),
            pool_transactions: PoolTransactionCache::new(),
            share_transaction_pool: None,
            tracker: start_tracker_actor(),
            merge_tokens: None,
            weak_pool: None,
        };

        let mut template: BlockTemplate = serde_json::from_str(include_str!(
            "../../../../bitcoindrpc/test_data/bchn-regtest-template.json"
        ))
        .unwrap();
        template.transactions = (0..60)
            .map(|index| {
                let mut transaction = crate::test_utils::bch_template_transaction(index + 1);
                transaction.fee = 1_000 + u64::from(index);
                transaction
            })
            .collect();
        template.coinbasevalue += 60 * 1_000 + (0..60).sum::<u64>();

        // With room to spare nothing is dropped, and the miner's coinbase is
        // larger than the node's by the most it can be: the two P2SH32
        // outputs take it over two more SHA256 blocks.
        let roomy = build_prepared_notify(&Arc::new(template.clone()), true, &mut context).unwrap();
        assert_eq!(roomy.template().transactions.len(), 60);
        let (prefix_length, suffix_length) = roomy.coinbase_part_lengths();
        let miner_params = roomy.for_miner(Some(1_000), Some(&miner)).unwrap().unwrap();
        let (miner_prefix_length, miner_suffix_length) = miner_params.coinbase_part_lengths();
        assert_eq!(miner_prefix_length, prefix_length);
        assert_eq!(miner_suffix_length, suffix_length + 128);
        // Whoever fills the next template leaves room for the largest.
        let node_coinbase_bytes = prefix_length + EXTRANONCE_SEPARATOR.len() + suffix_length;
        assert_eq!(
            context.tracker.coinbase_size().get(),
            node_coinbase_bytes as u64 + 128
        );

        // The header, the count, every transaction and the node's coinbase
        // fill the block to the byte. The trim makes room for the 128 bytes
        // and 1,000 to spare: 9 transactions of 127 bytes.
        let transaction_bytes: usize = template
            .transactions
            .iter()
            .map(|transaction| transaction.data.len() / 2)
            .sum();
        template.sizelimit = (80 + 1 + transaction_bytes + node_coinbase_bytes) as u64;
        let full = build_prepared_notify(&Arc::new(template), true, &mut context).unwrap();
        full.for_miner(Some(1_000), Some(&miner)).unwrap().unwrap();
        assert_eq!(full.template().transactions.len(), 51);
    }

    /// A template with new bits on the same parent, as a test network's
    /// minimum-difficulty rule brings two minutes after a one-minute parent,
    /// is published with clean jobs; the same bits again are not.
    #[cfg(feature = "stratum-v1")]
    #[tokio::test]
    async fn test_start_notify_cleans_jobs_on_new_bits_at_the_same_parent() {
        let (template_tx, mut template_rx) = watch::channel(None);
        let (notify_tx, notify_rx) = mpsc::channel(10);
        let mut chain_store_handle = ChainStoreHandle::default();
        let genesis = genesis_for_tests();
        let genesis_hash = genesis.block_hash();
        let genesis_header = genesis.header.clone();
        chain_store_handle
            .expect_get_mining_base_and_uncles()
            .returning(move || Ok((genesis_hash, vec![])));
        chain_store_handle.expect_get_asert_parent().returning(|_| {
            let header = genesis_for_tests().header;
            Ok(AsertParent::from_header(&header, 0, header.time))
        });
        chain_store_handle
            .expect_get_share_header()
            .returning(|_| Ok(genesis_for_tests().header));
        chain_store_handle
            .expect_chain_difficulty_for_prev()
            .returning(|_| None);
        chain_store_handle
            .expect_get_confirmed_headers_in_range()
            .returning(|_, _| Ok(vec![]));
        let pool_difficulty =
            pool_difficulty::PoolDifficulty::new(genesis_header.bits, genesis_header.time, 0);
        let mut config = StratumConfig::new_for_test_default().parse().unwrap();
        config.chain = crate::config::Chain::BitcoinCash;
        config.bitcoin_cash_network = Some(BitcoinCashNetwork::Regtest);
        let address = PayoutAddress::from(Address::p2pkh(
            bitcoin::PubkeyHash::from_byte_array([0x22; 20]),
            Network::Regtest,
        ));
        let mut payout = MockPayoutDistribution::default();
        payout.expect_pplns_weights().returning(|| None);
        payout.expect_pays_paying_share_alone().returning(|| false);
        payout
            .expect_get_output_distribution()
            .returning(move |_, _, _, amount, _| {
                Ok(CoinbasePayouts::direct(vec![OutputPair {
                    address: address.clone(),
                    amount,
                }]))
            });
        let task_handle = tokio::spawn(async move {
            start_notify(
                notify_rx,
                template_tx,
                chain_store_handle,
                &config,
                NodeCoinbaseTag::new("", "", test_share_chain_id()),
                Box::new(payout),
                pool_difficulty,
                PoolTransactionCache::new(),
                None,
                None,
                start_tracker_actor(),
            )
            .await;
        });
        let template: BlockTemplate = serde_json::from_str(include_str!(
            "../../../../bitcoindrpc/test_data/bchn-regtest-template.json"
        ))
        .unwrap();
        let mut limit = template.clone();
        limit.bits = "1d00ffff".to_string();
        limit.target =
            "00000000ffff0000000000000000000000000000000000000000000000000000".to_string();
        limit.validate_bch().unwrap();
        let wait = std::time::Duration::from_secs(5);
        let tracker = start_tracker_actor();

        notify_tx
            .send(NotifyCmd::SendToAll {
                template: Arc::new(template),
            })
            .await
            .unwrap();
        tokio::time::timeout(wait, template_rx.changed())
            .await
            .unwrap()
            .unwrap();
        assert!(template_rx.borrow_and_update().is_some());

        notify_tx
            .send(NotifyCmd::SendToAll {
                template: Arc::new(limit.clone()),
            })
            .await
            .unwrap();
        tokio::time::timeout(wait, template_rx.changed())
            .await
            .unwrap()
            .unwrap();
        let prepared = template_rx.borrow_and_update().clone().unwrap();
        let notify: Notify = serde_json::from_str(
            &build_notify_from_prepared(&prepared, None, None, &tracker).unwrap(),
        )
        .unwrap();
        assert_eq!(notify.params.nbits, "1d00ffff");
        assert!(notify.params.clean_jobs);

        limit.coinbasevalue += limit.coinbasevalue / 100;
        notify_tx
            .send(NotifyCmd::SendToAll {
                template: Arc::new(limit),
            })
            .await
            .unwrap();
        tokio::time::timeout(wait, template_rx.changed())
            .await
            .unwrap()
            .unwrap();
        let prepared = template_rx.borrow_and_update().clone().unwrap();
        let notify: Notify = serde_json::from_str(
            &build_notify_from_prepared(&prepared, None, None, &tracker).unwrap(),
        )
        .unwrap();
        assert!(!notify.params.clean_jobs);
        drop(notify_tx);
        task_handle.await.unwrap();
    }

    /// A device can lose a second to every new job. New transactions alone
    /// wait for the interval or for the job on the next share, whichever is
    /// first. A new block never waits.
    #[tokio::test(start_paused = true)]
    async fn new_transactions_wait_for_the_interval_or_the_next_share() {
        /// The parent and the value of the next work within `wait`, `None`
        /// when none came.
        async fn next_work(
            template_rx: &mut watch::Receiver<Option<Arc<PreparedNotifyParams>>>,
            wait: std::time::Duration,
        ) -> Option<(String, u64)> {
            tokio::time::timeout(wait, template_rx.changed())
                .await
                .ok()?
                .unwrap();
            let prepared = template_rx.borrow_and_update().clone().unwrap();
            let template = prepared.template();
            Some((template.previousblockhash.clone(), template.coinbasevalue))
        }
        let (template_tx, mut template_rx) = watch::channel(None);
        let (notify_tx, notify_rx) = mpsc::channel(10);
        let mut chain_store_handle = ChainStoreHandle::default();
        let genesis = genesis_for_tests();
        let genesis_hash = genesis.block_hash();
        let genesis_header = genesis.header.clone();
        chain_store_handle
            .expect_get_mining_base_and_uncles()
            .returning(move || Ok((genesis_hash, vec![])));
        chain_store_handle.expect_get_asert_parent().returning(|_| {
            let header = genesis_for_tests().header;
            Ok(AsertParent::from_header(&header, 0, header.time))
        });
        chain_store_handle
            .expect_get_share_header()
            .returning(|_| Ok(genesis_for_tests().header));
        chain_store_handle
            .expect_chain_difficulty_for_prev()
            .returning(|_| None);
        chain_store_handle
            .expect_get_confirmed_headers_in_range()
            .returning(|_, _| Ok(vec![]));
        let pool_difficulty =
            pool_difficulty::PoolDifficulty::new(genesis_header.bits, genesis_header.time, 0);
        let mut config = StratumConfig::new_for_test_default().parse().unwrap();
        config.chain = crate::config::Chain::BitcoinCash;
        config.bitcoin_cash_network = Some(BitcoinCashNetwork::Regtest);
        let address = PayoutAddress::from(Address::p2pkh(
            bitcoin::PubkeyHash::from_byte_array([0x22; 20]),
            Network::Regtest,
        ));
        let mut payout = MockPayoutDistribution::default();
        payout.expect_pplns_weights().returning(|| None);
        payout.expect_pays_paying_share_alone().returning(|| false);
        payout
            .expect_get_output_distribution()
            .returning(move |_, _, _, amount, _| {
                Ok(CoinbasePayouts::direct(vec![OutputPair {
                    address: address.clone(),
                    amount,
                }]))
            });
        let task_handle = tokio::spawn(async move {
            start_notify(
                notify_rx,
                template_tx,
                chain_store_handle,
                &config,
                NodeCoinbaseTag::new("", "", test_share_chain_id()),
                Box::new(payout),
                pool_difficulty,
                PoolTransactionCache::new(),
                None,
                None,
                start_tracker_actor(),
            )
            .await;
        });
        let second = std::time::Duration::from_secs(1);
        let mut template: BlockTemplate = serde_json::from_str(include_str!(
            "../../../../bitcoindrpc/test_data/bchn-regtest-template.json"
        ))
        .unwrap();
        let send = |template: &BlockTemplate| NotifyCmd::SendToAll {
            template: Arc::new(template.clone()),
        };
        notify_tx.send(send(&template)).await.unwrap();
        assert!(next_work(&mut template_rx, second).await.is_some());

        // New transactions go out when the interval is over, not before.
        template.coinbasevalue += 1;
        notify_tx.send(send(&template)).await.unwrap();
        let early = next_work(&mut template_rx, REFRESH_INTERVAL - second).await;
        assert_eq!(early, None);
        let (_, value) = next_work(&mut template_rx, second * 2).await.unwrap();
        assert_eq!(value, template.coinbasevalue);

        // The job on a new share takes them along, and none follows for them.
        template.coinbasevalue += 1;
        notify_tx.send(send(&template)).await.unwrap();
        notify_tx.send(NotifyCmd::NewNotify).await.unwrap();
        let (_, value) = next_work(&mut template_rx, second).await.unwrap();
        assert_eq!(value, template.coinbasevalue);
        let later = next_work(&mut template_rx, REFRESH_INTERVAL * 3).await;
        assert_eq!(later, None);

        // Once the interval is over they need not wait, and a new block right
        // after them does not either.
        template.coinbasevalue += 1;
        notify_tx.send(send(&template)).await.unwrap();
        assert!(next_work(&mut template_rx, second).await.is_some());
        template.previousblockhash = "11".repeat(32);
        notify_tx.send(send(&template)).await.unwrap();
        let (parent, _) = next_work(&mut template_rx, second).await.unwrap();
        assert_eq!(parent, template.previousblockhash);

        drop(notify_tx);
        task_handle.await.unwrap();
    }

    /// The poller's withdrawal, once the node has given no template for a
    /// minute, withdraws the published work. A new share cannot republish
    /// the old template, and the node's next template brings work back with
    /// clean jobs.
    #[tokio::test]
    async fn test_start_notify_withdraws_work_until_the_node_gives_a_template() {
        let (template_tx, mut template_rx) = watch::channel(None);
        let (notify_tx, notify_rx) = mpsc::channel(10);
        let mut chain_store_handle = ChainStoreHandle::default();
        let genesis = genesis_for_tests();
        let genesis_hash = genesis.block_hash();
        let genesis_header = genesis.header.clone();
        chain_store_handle
            .expect_get_mining_base_and_uncles()
            .returning(move || Ok((genesis_hash, vec![])));
        chain_store_handle.expect_get_asert_parent().returning(|_| {
            let header = genesis_for_tests().header;
            Ok(AsertParent::from_header(&header, 0, header.time))
        });
        chain_store_handle
            .expect_get_share_header()
            .returning(|_| Ok(genesis_for_tests().header));
        chain_store_handle
            .expect_chain_difficulty_for_prev()
            .returning(|_| None);
        chain_store_handle
            .expect_get_confirmed_headers_in_range()
            .returning(|_, _| Ok(vec![]));
        let pool_difficulty =
            pool_difficulty::PoolDifficulty::new(genesis_header.bits, genesis_header.time, 0);
        let mut config = StratumConfig::new_for_test_default().parse().unwrap();
        config.chain = crate::config::Chain::BitcoinCash;
        config.bitcoin_cash_network = Some(BitcoinCashNetwork::Regtest);
        let address = PayoutAddress::from(Address::p2pkh(
            bitcoin::PubkeyHash::from_byte_array([0x22; 20]),
            Network::Regtest,
        ));
        let mut payout = MockPayoutDistribution::default();
        payout.expect_pplns_weights().returning(|| None);
        payout.expect_pays_paying_share_alone().returning(|| false);
        payout
            .expect_get_output_distribution()
            .returning(move |_, _, _, amount, _| {
                Ok(CoinbasePayouts::direct(vec![OutputPair {
                    address: address.clone(),
                    amount,
                }]))
            });
        let task_handle = tokio::spawn(async move {
            start_notify(
                notify_rx,
                template_tx,
                chain_store_handle,
                &config,
                NodeCoinbaseTag::new("", "", test_share_chain_id()),
                Box::new(payout),
                pool_difficulty,
                PoolTransactionCache::new(),
                None,
                None,
                start_tracker_actor(),
            )
            .await;
        });
        let template: BlockTemplate = serde_json::from_str(include_str!(
            "../../../../bitcoindrpc/test_data/bchn-regtest-template.json"
        ))
        .unwrap();
        let wait = std::time::Duration::from_secs(5);
        notify_tx
            .send(NotifyCmd::SendToAll {
                template: Arc::new(template.clone()),
            })
            .await
            .unwrap();
        tokio::time::timeout(wait, template_rx.changed())
            .await
            .unwrap()
            .unwrap();
        assert!(template_rx.borrow_and_update().is_some());

        notify_tx.send(NotifyCmd::Withdraw).await.unwrap();
        tokio::time::timeout(wait, template_rx.changed())
            .await
            .expect("the withdrawal must reach the miners")
            .unwrap();
        assert!(template_rx.borrow_and_update().is_none());

        notify_tx.send(NotifyCmd::NewNotify).await.unwrap();
        notify_tx.send(NotifyCmd::Withdraw).await.unwrap();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(500), template_rx.changed())
                .await
                .is_err(),
            "a new share or a second withdrawal must not publish anything"
        );
        assert!(!task_handle.is_finished());

        notify_tx
            .send(NotifyCmd::SendToAll {
                template: Arc::new(template.clone()),
            })
            .await
            .unwrap();
        tokio::time::timeout(wait, template_rx.changed())
            .await
            .unwrap()
            .unwrap();
        let prepared = template_rx.borrow_and_update().clone().unwrap();
        assert_eq!(
            prepared.template().previousblockhash,
            template.previousblockhash
        );
        // Stratum V1 miners are told to drop their older jobs.
        #[cfg(feature = "stratum-v1")]
        {
            let tracker = start_tracker_actor();
            let notify: Notify = serde_json::from_str(
                &build_notify_from_prepared(&prepared, None, None, &tracker).unwrap(),
            )
            .unwrap();
            assert!(notify.params.clean_jobs);
        }
        drop(notify_tx);
        task_handle.await.unwrap();
    }

    /// The out-of-band service's drop republishes work with clean jobs and
    /// forgets every job holding the dropped transaction, so no block found
    /// on one is submitted.
    #[tokio::test]
    async fn a_drop_republishes_with_clean_jobs_and_forgets_the_jobs_holding_it() {
        let (template_tx, mut template_rx) = watch::channel(None);
        let (notify_tx, notify_rx) = mpsc::channel(10);
        let mut chain_store_handle = ChainStoreHandle::default();
        let genesis = genesis_for_tests();
        let genesis_hash = genesis.block_hash();
        let genesis_header = genesis.header.clone();
        chain_store_handle
            .expect_get_mining_base_and_uncles()
            .returning(move || Ok((genesis_hash, vec![])));
        chain_store_handle.expect_get_asert_parent().returning(|_| {
            let header = genesis_for_tests().header;
            Ok(AsertParent::from_header(&header, 0, header.time))
        });
        chain_store_handle
            .expect_get_share_header()
            .returning(|_| Ok(genesis_for_tests().header));
        chain_store_handle
            .expect_chain_difficulty_for_prev()
            .returning(|_| None);
        chain_store_handle
            .expect_get_confirmed_headers_in_range()
            .returning(|_, _| Ok(vec![]));
        let pool_difficulty =
            pool_difficulty::PoolDifficulty::new(genesis_header.bits, genesis_header.time, 0);
        let mut config = StratumConfig::new_for_test_default().parse().unwrap();
        config.chain = crate::config::Chain::BitcoinCash;
        config.bitcoin_cash_network = Some(BitcoinCashNetwork::Regtest);
        let address = PayoutAddress::from(Address::p2pkh(
            bitcoin::PubkeyHash::from_byte_array([0x22; 20]),
            Network::Regtest,
        ));
        let mut payout = MockPayoutDistribution::default();
        payout.expect_pplns_weights().returning(|| None);
        payout.expect_pays_paying_share_alone().returning(|| false);
        payout
            .expect_get_output_distribution()
            .returning(move |_, _, _, amount, _| {
                Ok(CoinbasePayouts::direct(vec![OutputPair {
                    address: address.clone(),
                    amount,
                }]))
            });
        let tracker = start_tracker_actor();
        let notify_tracker = Arc::clone(&tracker);
        let task_handle = tokio::spawn(async move {
            start_notify(
                notify_rx,
                template_tx,
                chain_store_handle,
                &config,
                NodeCoinbaseTag::new("", "", test_share_chain_id()),
                Box::new(payout),
                pool_difficulty,
                PoolTransactionCache::new(),
                None,
                None,
                notify_tracker,
            )
            .await;
        });
        let template: BlockTemplate = serde_json::from_str(include_str!(
            "../../../../bitcoindrpc/test_data/bchn-regtest-template.json"
        ))
        .unwrap();
        let dropped: bitcoin::Txid =
            "0303030303030303030303030303030303030303030303030303030303030303"
                .parse()
                .unwrap();
        let mut holding = template.clone();
        holding.transactions.push(TemplateTransaction {
            data: String::new(),
            txid: dropped.to_string(),
            hash: dropped.to_string(),
            depends: Vec::new(),
            fee: 0,
            sigops: 0,
            weight: 0,
        });
        let old_job = tracker.insert_job(
            Arc::new(holding),
            String::new(),
            String::new(),
            None,
            0,
            vec![],
            tracker.get_next_job_id(),
        );

        let wait = std::time::Duration::from_secs(5);
        notify_tx
            .send(NotifyCmd::SendToAll {
                template: Arc::new(template.clone()),
            })
            .await
            .unwrap();
        tokio::time::timeout(wait, template_rx.changed())
            .await
            .unwrap()
            .unwrap();
        template_rx.borrow_and_update();
        assert!(tracker.get_job(old_job).is_some());

        notify_tx
            .send(NotifyCmd::Drop {
                template: Arc::new(template.clone()),
                dropped: vec![dropped],
            })
            .await
            .unwrap();
        tokio::time::timeout(wait, template_rx.changed())
            .await
            .expect("the drop must republish work")
            .unwrap();
        let prepared = template_rx.borrow_and_update().clone().unwrap();
        assert_eq!(
            prepared.template().previousblockhash,
            template.previousblockhash
        );
        assert!(tracker.get_job(old_job).is_none());
        drop(notify_tx);
        task_handle.await.unwrap();
    }

    #[tokio::test]
    async fn publish_records_the_chain_difficulty_for_the_template_parent() {
        let template: BlockTemplate = serde_json::from_str(include_str!(
            "../../../../p2poolv2_tests/test_data/gbt/regtest/ckpool/one-txn/gbt.json"
        ))
        .unwrap();
        let prev = template
            .previousblockhash
            .parse::<bitcoin::BlockHash>()
            .unwrap();
        let mut chain_store_handle = ChainStoreHandle::default();
        let genesis = genesis_for_tests();
        let genesis_hash = genesis.block_hash();
        chain_store_handle
            .expect_get_mining_base_and_uncles()
            .returning(move || Ok((genesis_hash, vec![])));
        chain_store_handle.expect_get_asert_parent().returning(|_| {
            let header = genesis_for_tests().header;
            Ok(AsertParent::from_header(&header, 0, header.time))
        });
        let chain_difficulty = 776_294.1;
        chain_store_handle
            .expect_chain_difficulty_for_prev()
            .with(eq(prev))
            .times(1)
            .returning(move |_| Some(chain_difficulty));
        let distribution = vec![OutputPair {
            address: "bcrt1qe2qaq0e8qlp425pxytrakala7725dynwhknufr"
                .parse::<bitcoin::Address<_>>()
                .unwrap()
                .assume_checked()
                .into(),
            amount: Amount::from_sat(template.coinbasevalue),
        }];
        let tracker = start_tracker_actor();
        let mut context = NotifyContext {
            chain_store_handle,
            config: StratumConfig::new_for_test_default().parse().unwrap(),
            coinbase_tag: NodeCoinbaseTag::new("", "", test_share_chain_id()),
            pool_difficulty: pool_difficulty::PoolDifficulty::new(
                genesis.header.bits,
                genesis.header.time,
                0,
            ),
            payout: Box::new(mock_payout_with_distribution(distribution)),
            pool_transactions: PoolTransactionCache::new(),
            share_transaction_pool: None,
            tracker: Arc::clone(&tracker),
            merge_tokens: None,
            weak_pool: None,
        };
        let (template_tx, _template_rx) = watch::channel::<Option<Arc<PreparedNotifyParams>>>(None);

        let published =
            publish_prepared_notify(&Arc::new(template), true, &mut context, &template_tx).unwrap();

        assert!(published);
        assert_eq!(tracker.get_network_difficulty(), Some(chain_difficulty));
    }

    #[tokio::test]
    async fn publish_falls_back_to_template_bits_without_chain_difficulty() {
        let template: BlockTemplate = serde_json::from_str(include_str!(
            "../../../../p2poolv2_tests/test_data/gbt/regtest/ckpool/one-txn/gbt.json"
        ))
        .unwrap();
        let prev = template
            .previousblockhash
            .parse::<bitcoin::BlockHash>()
            .unwrap();
        let bits = CompactTarget::from_unprefixed_hex(&template.bits).unwrap();
        let expected = bitcoin::Target::from_compact(bits).difficulty_float();
        let mut chain_store_handle = ChainStoreHandle::default();
        let genesis = genesis_for_tests();
        let genesis_hash = genesis.block_hash();
        chain_store_handle
            .expect_get_mining_base_and_uncles()
            .returning(move || Ok((genesis_hash, vec![])));
        chain_store_handle.expect_get_asert_parent().returning(|_| {
            let header = genesis_for_tests().header;
            Ok(AsertParent::from_header(&header, 0, header.time))
        });
        chain_store_handle
            .expect_chain_difficulty_for_prev()
            .with(eq(prev))
            .times(1)
            .returning(|_| None);
        let distribution = vec![OutputPair {
            address: "bcrt1qe2qaq0e8qlp425pxytrakala7725dynwhknufr"
                .parse::<bitcoin::Address<_>>()
                .unwrap()
                .assume_checked()
                .into(),
            amount: Amount::from_sat(template.coinbasevalue),
        }];
        let tracker = start_tracker_actor();
        let mut context = NotifyContext {
            chain_store_handle,
            config: StratumConfig::new_for_test_default().parse().unwrap(),
            coinbase_tag: NodeCoinbaseTag::new("", "", test_share_chain_id()),
            pool_difficulty: pool_difficulty::PoolDifficulty::new(
                genesis.header.bits,
                genesis.header.time,
                0,
            ),
            payout: Box::new(mock_payout_with_distribution(distribution)),
            pool_transactions: PoolTransactionCache::new(),
            share_transaction_pool: None,
            tracker: Arc::clone(&tracker),
            merge_tokens: None,
            weak_pool: None,
        };
        let (template_tx, _template_rx) = watch::channel::<Option<Arc<PreparedNotifyParams>>>(None);

        let published =
            publish_prepared_notify(&Arc::new(template), true, &mut context, &template_tx).unwrap();

        assert!(published);
        assert_eq!(tracker.get_network_difficulty(), Some(expected));
    }

    #[tokio::test]
    async fn test_start_notify() {
        // Create watch channel for prepared templates
        let (template_tx, mut template_rx) =
            watch::channel::<Option<Arc<PreparedNotifyParams>>>(None);

        // Create a channel for block template notifications
        let (notify_tx, notify_rx) = mpsc::channel::<NotifyCmd>(10);

        let mut chain_store_handle = ChainStoreHandle::default();

        let genesis = genesis_for_tests();
        let genesis_hash = genesis.block_hash();
        let genesis_header = genesis.header.clone();
        chain_store_handle
            .expect_get_mining_base_and_uncles()
            .returning(move || Ok((genesis_hash, vec![])));

        let pool_difficulty =
            pool_difficulty::PoolDifficulty::new(genesis_header.bits, genesis_header.time, 0);

        chain_store_handle.expect_get_asert_parent().returning(|_| {
            let genesis_header = genesis_for_tests().header;
            Ok(AsertParent::from_header(
                &genesis_header,
                0,
                genesis_header.time,
            ))
        });
        chain_store_handle
            .expect_chain_difficulty_for_prev()
            .returning(|_| None);

        let stratum_config = StratumConfig::new_for_test_default().parse().unwrap();

        let test_distribution = vec![OutputPair {
            address: "bcrt1qe2qaq0e8qlp425pxytrakala7725dynwhknufr"
                .parse::<bitcoin::Address<_>>()
                .unwrap()
                .assume_checked()
                .into(),
            amount: Amount::from_sat(5000000000),
        }];
        let mut mock_payout = MockPayoutDistribution::default();
        mock_payout.expect_pplns_weights().returning(|| None);
        mock_payout
            .expect_pays_paying_share_alone()
            .returning(|| false);
        mock_payout
            .expect_get_output_distribution()
            .returning(move |_, _, _, _, _| Ok(CoinbasePayouts::direct(test_distribution.clone())));

        let task_handle = tokio::spawn(async move {
            start_notify(
                notify_rx,
                template_tx,
                chain_store_handle,
                &stratum_config,
                NodeCoinbaseTag::new("", "", test_share_chain_id()),
                Box::new(mock_payout),
                pool_difficulty,
                PoolTransactionCache::new(),
                None,
                None,
                start_tracker_actor(),
            )
            .await;
        });

        // Load a sample block template
        let data = include_str!(
            "../../../../p2poolv2_tests/test_data/gbt/regtest/ckpool/one-txn/gbt.json"
        );
        let gbt_json: serde_json::Value = serde_json::from_str(data).expect("Invalid JSON");
        let template: BlockTemplate =
            serde_json::from_value(gbt_json.clone()).expect("Failed to parse BlockTemplate");

        // Send the template through the channel
        notify_tx
            .send(NotifyCmd::SendToAll {
                template: Arc::new(template),
            })
            .await
            .expect("Failed to send template");

        // Wait for the watch channel to receive the prepared template
        template_rx.changed().await.expect("Watch channel closed");
        let prepared = template_rx.borrow_and_update().clone();
        assert!(
            prepared.is_some(),
            "Watch channel should contain PreparedNotifyParams"
        );

        // Verify we can build a per-miner notify from the prepared template
        let miner_pubkey: CompressedPublicKey =
            "020202020202020202020202020202020202020202020202020202020202020202"
                .parse()
                .unwrap();
        let miner_address = PayoutAddress::from(Address::p2wpkh(&miner_pubkey, Network::Signet));
        let tracker_handle = start_tracker_actor();
        let (job_id, _coinbase2) = insert_miner_job(
            prepared.as_ref().unwrap(),
            Some(&miner_address),
            Some(p2poolv2_wallet::share_owner::ShareOwner::Taproot(
                make_test_share_address(1, bitcoin::Network::Signet).witness_program(),
            )),
            None,
            None,
            &tracker_handle,
        );
        assert!(tracker_handle.get_job(job_id).is_some());

        // Cleanup
        drop(notify_tx);
        task_handle.await.expect("Task failed");
    }

    #[tokio::test]
    async fn test_build_prepared_notify() {
        // Load a sample block template
        let data = include_str!(
            "../../../../p2poolv2_tests/test_data/gbt/regtest/ckpool/one-txn/gbt.json"
        );
        let gbt_json: serde_json::Value = serde_json::from_str(data).expect("Invalid JSON");
        let template: BlockTemplate =
            serde_json::from_value(gbt_json.clone()).expect("Failed to parse BlockTemplate");

        let mut chain_store_handle = ChainStoreHandle::default();

        let genesis = genesis_for_tests();
        let genesis_hash = genesis.block_hash();
        chain_store_handle
            .expect_get_mining_base_and_uncles()
            .returning(move || Ok((genesis_hash, vec![])));

        chain_store_handle.expect_get_asert_parent().returning(|_| {
            let genesis_header = genesis_for_tests().header;
            Ok(AsertParent::from_header(
                &genesis_header,
                0,
                genesis_header.time,
            ))
        });

        // Setup config and tracker
        let stratum_config = StratumConfig::new_for_test_default().parse().unwrap();
        let tracker_handle = start_tracker_actor();
        let miner_pubkey: CompressedPublicKey =
            "020202020202020202020202020202020202020202020202020202020202020202"
                .parse()
                .unwrap();
        let btcaddress = PayoutAddress::from(Address::p2wpkh(&miner_pubkey, Network::Signet));

        let pool_difficulty =
            pool_difficulty::PoolDifficulty::new(genesis.header.bits, genesis.header.time, 0);

        let test_distribution = vec![OutputPair {
            address: "bcrt1qe2qaq0e8qlp425pxytrakala7725dynwhknufr"
                .parse::<bitcoin::Address<_>>()
                .unwrap()
                .assume_checked()
                .into(),
            amount: Amount::from_sat(template.coinbasevalue),
        }];
        let mock_payout = mock_payout_with_distribution(test_distribution);

        let mut context = NotifyContext {
            chain_store_handle,
            config: stratum_config,
            coinbase_tag: NodeCoinbaseTag::new("test_pool", "", test_share_chain_id()),
            pool_difficulty,
            payout: Box::new(mock_payout),
            pool_transactions: PoolTransactionCache::new(),
            share_transaction_pool: None,
            tracker: start_tracker_actor(),
            merge_tokens: None,
            weak_pool: None,
        };

        // Build prepared notify
        let prepared = build_prepared_notify(&Arc::new(template.clone()), false, &mut context);
        assert!(prepared.is_ok());
        let prepared = prepared.unwrap();

        // Build per-miner notify from prepared
        let (job_id, _coinbase2) = insert_miner_job(
            &prepared,
            Some(&btcaddress),
            Some(p2poolv2_wallet::share_owner::ShareOwner::Taproot(
                make_test_share_address(1, bitcoin::Network::Signet).witness_program(),
            )),
            None,
            None,
            &tracker_handle,
        );
        assert_eq!(prepared.template().version, 0x20000000);
        assert_eq!(prepared.template().bits, "207fffff");

        // Verify the job was inserted in the tracker
        let job_details = tracker_handle.get_job(job_id);
        assert!(job_details.is_some());
        let details = job_details.unwrap();

        // Verify share_commitment is properly set in tracker
        assert!(details.share_commitment.is_some());
        let stored_commitment = details.share_commitment.unwrap();
        assert_eq!(stored_commitment.miner_bitcoin_address, btcaddress);
        assert_eq!(stored_commitment.prev_share_blockhash, genesis.block_hash());
    }

    /// Build notify via prepared path, parse coinbase2, and verify extracted outputs match.
    #[tokio::test]
    async fn test_build_notify_and_extract_outputs_integration() {
        let template = BlockTemplate {
            default_witness_commitment: Some(
                "6a24aa21a9ed0100000000000000000000000000000000000000000000000000000000000000"
                    .to_string(),
            ),
            height: 100,
            version: 0x20000000,
            previousblockhash: "0000000000000000000000000000000000000000000000000000000000000000"
                .to_string(),
            bits: "1d00ffff".to_string(),
            curtime: 1234567890,
            transactions: vec![TemplateTransaction {
                data: "".to_string(),
                txid: "0000000000000000000000000000000000000000000000000000000000000001"
                    .to_string(),
                hash: "".to_string(),
                depends: vec![],
                fee: 0,
                sigops: 0,
                weight: 0,
            }],
            coinbasevalue: 100000,
            coinbaseaux: HashMap::new(),
            rules: vec![],
            vbavailable: HashMap::new(),
            vbrequired: 0,
            longpollid: "".to_string(),
            target: "".to_string(),
            mintime: 0,
            mutable: vec![],
            noncerange: "".to_string(),
            sigoplimit: 0,
            sizelimit: 0,
            weightlimit: 0,
            provided: None,
            light: None,
            min_difficulty_mark: None,
        };

        let original_output_pairs = vec![
            OutputPair {
                address: bitcoin::Address::from_str("bcrt1qe2qaq0e8qlp425pxytrakala7725dynwhknufr")
                    .unwrap()
                    .assume_checked()
                    .into(),
                amount: Amount::from_sat(50000),
            },
            OutputPair {
                address: bitcoin::Address::from_str("bcrt1qlk935ze2fsu86zjp395uvtegztrkaezawxx0wf")
                    .unwrap()
                    .assume_checked()
                    .into(),
                amount: Amount::from_sat(12345),
            },
        ];

        let pool_signature = b"P2Poolv2\x0fCyberAshven\x0fBCHN 29.2.1\x0fzg690z";
        let witness_commitment = template.default_witness_commitment.clone();

        let prepared = PreparedNotifyParamsBuilder::new(
            Arc::new(template),
            original_output_pairs.clone(),
            pool_signature,
            true,
        )
        .bits(bitcoin::CompactTarget::from_consensus(0x1d00ffff))
        .build()
        .expect("Failed to build prepared notify");

        let address = original_output_pairs[0].address.clone();
        let tracker_handle = start_tracker_actor();
        let (_job_id, coinbase2_hex) = insert_miner_job(
            &prepared,
            Some(&address),
            Some(p2poolv2_wallet::share_owner::ShareOwner::Taproot(
                make_test_share_address(1, bitcoin::Network::Signet).witness_program(),
            )),
            None,
            None,
            &tracker_handle,
        );
        let coinbase2_hex = &coinbase2_hex.to_hex();

        // Extract outputs from coinbase2 and verify they match the original
        let extracted_txouts = extract_outputs_from_coinbase2(coinbase2_hex).unwrap();

        let expected_txout_1 = TxOut {
            value: original_output_pairs[0].amount,
            script_pubkey: original_output_pairs[0].address.script_pubkey(),
        };
        let expected_txout_2 = TxOut {
            value: original_output_pairs[1].amount,
            script_pubkey: original_output_pairs[1].address.script_pubkey(),
        };

        let witness_script = ScriptBuf::from(hex::decode(witness_commitment.unwrap()).unwrap());
        let expected_txout_3 = TxOut {
            value: Amount::ZERO,
            script_pubkey: witness_script,
        };

        // 2 payments + witness commitment + padding + share commitment
        assert_eq!(extracted_txouts.len(), 5);
        assert_eq!(extracted_txouts[0], expected_txout_1);
        assert_eq!(extracted_txouts[1], expected_txout_2);
        assert_eq!(extracted_txouts[2], expected_txout_3);
        assert_eq!(extracted_txouts[3].value, Amount::ZERO);
        assert_eq!(extracted_txouts[4].value, Amount::ZERO);
    }

    /// A store that knows `known` as every block's header.
    fn store_knowing_bch(known: Option<KnownBchHeader>) -> ChainStoreHandle {
        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_get_bch_header()
            .returning(move |_| Ok(known));
        chain_store_handle
    }

    /// A template whose nBits fail the token ASERT band gets no tokens: its
    /// token shares would be refused by every peer. Regtest has no anchor.
    #[test]
    fn token_jobs_need_a_template_inside_the_asert_band() {
        let data = include_str!(
            "../../../../p2poolv2_tests/test_data/gbt/regtest/ckpool/one-txn/gbt.json"
        );
        let mut template: BlockTemplate = serde_json::from_str(data).unwrap();
        let chipnet = BchAsert::CHIPNET;
        template.height = chipnet.anchor_height + 1 + 120;
        template.curtime = (chipnet.anchor_parent_time + 600) as u32;
        let parent = chipnet.tick_schedule.tick_info(template.height - 1);
        let computed = chipnet.next_target(parent, template.curtime).unwrap();
        let mut config = StratumConfig::new_for_test_default().parse().unwrap();
        config.bitcoin_cash_network = Some(BitcoinCashNetwork::Chipnet);
        let unknown = store_knowing_bch(None);

        template.bits = format!("{:08x}", get_compact(computed).to_consensus());
        template_meets_token_asert(&template, 1, &config, &unknown).unwrap();
        template.bits = format!(
            "{:08x}",
            get_compact(computed / U256::from(16)).to_consensus()
        );
        assert!(
            template_meets_token_asert(&template, 1, &config, &unknown)
                .unwrap_err()
                .contains("harder")
        );
        config.bitcoin_cash_network = Some(BitcoinCashNetwork::Regtest);
        template_meets_token_asert(&template, 1, &config, &unknown).unwrap();
    }

    /// Peers check a version 1 token share at the header gate by the pins and
    /// in block validation by its previous block's own ticks: a template must
    /// pass both. Here the known previous block has a one-minute next block where
    /// the pins say ten minutes, so the pins' nBits are ten times harder than
    /// the known block requires, past the band, and the template gets no
    /// tokens.
    #[test]
    fn token_jobs_follow_the_known_previous_blocks_ticks_too() {
        let data = include_str!(
            "../../../../p2poolv2_tests/test_data/gbt/regtest/ckpool/one-txn/gbt.json"
        );
        let mut template: BlockTemplate = serde_json::from_str(data).unwrap();
        let chipnet = BchAsert::CHIPNET;
        template.height = chipnet.anchor_height + 1 + 120;
        template.curtime = (chipnet.anchor_parent_time + 600) as u32;
        let pinned = chipnet.tick_schedule.tick_info(template.height - 1);
        let computed = chipnet.next_target(pinned, template.curtime).unwrap();
        template.bits = format!("{:08x}", get_compact(computed).to_consensus());
        let mut config = StratumConfig::new_for_test_default().parse().unwrap();
        config.bitcoin_cash_network = Some(BitcoinCashNetwork::Chipnet);
        let prev_header = bitcoin::block::Header {
            version: bitcoin::block::Version::from_consensus(0x2000_0000),
            prev_blockhash: bitcoin::BlockHash::all_zeros(),
            merkle_root: bitcoin::TxMerkleNode::all_zeros(),
            time: template.curtime,
            bits: CompactTarget::from_consensus(0x1d00_ffff),
            nonce: 0,
        };
        let same = KnownBchHeader {
            height: template.height - 1,
            header: prev_header,
            ticks: pinned.ticks,
            next_interval: pinned.next_interval,
        };
        template_meets_token_asert(&template, 1, &config, &store_knowing_bch(Some(same))).unwrap();
        let one_minute = KnownBchHeader {
            next_interval: 60,
            ..same
        };
        assert!(
            template_meets_token_asert(&template, 1, &config, &store_knowing_bch(Some(one_minute)))
                .unwrap_err()
                .contains("harder")
        );
    }

    /// Mainnet after its switch, which no release pins: a job whose shares
    /// follow version 2 is checked by the known previous block alone and
    /// keeps its tokens, where peers' gates would refuse a version 1 one.
    #[test]
    fn version_two_token_jobs_follow_the_known_previous_block_alone() {
        let data = include_str!(
            "../../../../p2poolv2_tests/test_data/gbt/regtest/ckpool/one-txn/gbt.json"
        );
        let mut template: BlockTemplate = serde_json::from_str(data).unwrap();
        let (header, prev) = token_share_header_after_mainnet_switch();
        template.height = header.bitcoin_height as u32;
        template.curtime = header.bitcoin_header.time;
        template.bits = format!("{:08x}", header.bitcoin_header.bits.to_consensus());
        let mut config = StratumConfig::new_for_test_default().parse().unwrap();
        config.bitcoin_cash_network = Some(BitcoinCashNetwork::Mainnet);
        let known = store_knowing_bch(Some(KnownBchHeader {
            height: template.height - 1,
            header: header.bitcoin_header,
            ticks: prev.ticks,
            next_interval: prev.next_interval,
        }));

        template_meets_token_asert(&template, 2, &config, &known).unwrap();
        assert!(
            template_meets_token_asert(&template, 1, &config, &known)
                .unwrap_err()
                .contains("easier")
        );
    }

    /// Peers wait for the block a version 2 token share builds on, so a job
    /// carries no tokens until this node knows that block's header.
    #[test]
    fn version_two_token_jobs_wait_for_the_previous_blocks_header() {
        let data = include_str!(
            "../../../../p2poolv2_tests/test_data/gbt/regtest/ckpool/one-txn/gbt.json"
        );
        let mut template: BlockTemplate = serde_json::from_str(data).unwrap();
        let (header, _) = token_share_header_after_mainnet_switch();
        template.height = header.bitcoin_height as u32;
        template.curtime = header.bitcoin_header.time;
        template.bits = format!("{:08x}", header.bitcoin_header.bits.to_consensus());
        let mut config = StratumConfig::new_for_test_default().parse().unwrap();
        config.bitcoin_cash_network = Some(BitcoinCashNetwork::Mainnet);

        let error = template_meets_token_asert(&template, 2, &config, &store_knowing_bch(None))
            .unwrap_err();
        assert!(error.contains("not known yet"), "{error}");
    }

    /// Once 95% of the votes below the mining base want version 2, the next
    /// job's shares follow it: the window is asked for a version 2 share's
    /// payouts, and the share commitment carries the version.
    #[tokio::test]
    async fn a_job_follows_version_two_once_the_vote_carries_it() {
        let genesis = genesis_for_tests();
        let genesis_hash = genesis.block_hash();
        let work = genesis.header.get_work();
        let mut tally = VersionTally::default();
        (0..95).for_each(|_| tally.add(2, work));
        (0..5).for_each(|_| tally.add(1, work));
        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_get_mining_base_and_uncles()
            .returning(move || Ok((genesis_hash, vec![])));
        chain_store_handle.expect_get_asert_parent().returning(|_| {
            let header = genesis_for_tests().header;
            Ok(AsertParent::from_header(
                &header,
                SHARE_VERSION_VOTE_DEPTH,
                header.time,
            ))
        });
        chain_store_handle
            .expect_get_share_header()
            .returning(|_| Ok(genesis_for_tests().header));
        chain_store_handle
            .expect_get_confirmed_headers_in_range()
            .returning(|_, _| Ok(vec![]));
        chain_store_handle
            .expect_tally_share_version_votes()
            .with(eq(genesis_hash), eq(SHARE_VERSION_VOTE_DEPTH))
            .times(1)
            .returning(move |_, _| Ok(tally.clone()));

        let miner = PayoutAddress::from(Address::p2sh_from_hash(
            bitcoin::ScriptHash::from_byte_array([0x22; 20]),
            Network::Regtest,
        ));
        let mut config = StratumConfig::new_for_test_default();
        config.chain = crate::config::Chain::BitcoinCash;
        config.bitcoin_cash_network = Some(BitcoinCashNetwork::Regtest);
        config.bootstrap_address = miner.cashaddr(BchShareNetwork::Regtest).unwrap();
        let config = config.parse().unwrap();

        let weights = paying_share_alone_weights(&miner, None, None, None, None).unwrap();
        let window_weights = weights.clone();
        let mut payout = MockPayoutDistribution::default();
        payout.expect_pays_paying_share_alone().returning(|| false);
        payout
            .expect_pplns_weights()
            .returning(move || Some(window_weights.clone()));
        payout
            .expect_get_output_distribution()
            .withf(|_, _, paying_block, _, _| paying_block.share_version == 2)
            .times(1)
            .returning(move |_, _, _, amount, _| {
                build_pplns_outputs(
                    amount.to_sat(),
                    &weights,
                    &None,
                    None,
                    &None,
                    None,
                    PayoutSplit::for_chain(crate::config::Chain::BitcoinCash, false),
                )
            });
        let tracker = start_tracker_actor();
        let mut context = NotifyContext {
            chain_store_handle,
            config,
            coinbase_tag: NodeCoinbaseTag::new("", "", test_share_chain_id()),
            pool_difficulty: pool_difficulty::PoolDifficulty::new(
                genesis.header.bits,
                genesis.header.time,
                0,
            ),
            payout: Box::new(payout),
            pool_transactions: PoolTransactionCache::new(),
            share_transaction_pool: None,
            tracker: tracker.clone(),
            merge_tokens: None,
            weak_pool: None,
        };
        let template: BlockTemplate = serde_json::from_str(include_str!(
            "../../../../bitcoindrpc/test_data/bchn-regtest-template.json"
        ))
        .unwrap();

        let prepared = build_prepared_notify(&Arc::new(template), true, &mut context).unwrap();

        let (job_id, _coinbase2) = insert_miner_job(
            &prepared,
            Some(&miner),
            Some(p2poolv2_wallet::share_owner::ShareOwner::CashP2pkh(
                [0x22; 20],
            )),
            None,
            None,
            &tracker,
        );
        let commitment = tracker.get_job(job_id).unwrap().share_commitment.unwrap();
        assert_eq!(
            commitment.share_version,
            ShareVersion {
                version: 2,
                desired_version: 4,
            }
        );
    }

    #[tokio::test]
    async fn publish_prepared_notify_withdraws_when_deep_split_stopped() {
        let genesis = TestShareBlockBuilder::new().build();
        let config = StratumConfig::new_for_test_default().parse().unwrap();
        let tracker = start_tracker_actor();
        let pool_transactions = PoolTransactionCache::new();
        let mut context = NotifyContext {
            chain_store_handle: ChainStoreHandle::default(),
            config,
            coinbase_tag: NodeCoinbaseTag::new("", "", test_share_chain_id()),
            pool_difficulty: pool_difficulty::PoolDifficulty::new(
                genesis.header.bits,
                genesis.header.time,
                0,
            ),
            payout: Box::new(MockPayoutDistribution::default()),
            pool_transactions,
            share_transaction_pool: None,
            tracker,
            merge_tokens: None,
            weak_pool: None,
        };
        let template: BlockTemplate = serde_json::from_str(include_str!(
            "../../../../bitcoindrpc/test_data/bchn-regtest-template.json"
        ))
        .unwrap();
        let (template_tx, template_rx) = watch::channel(None);

        let published = publish_prepared_notify_checked(
            &Arc::new(template),
            true,
            &mut context,
            &template_tx,
            true,
        )
        .unwrap();

        assert!(!published);
        assert!(template_rx.borrow().is_none());
    }
}
