// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Every Bitcoin Cash P2Pool node executes the payout trees of found blocks.
//!
//! The node that finds a block keeps its payout tree in the store before
//! submitting it (`submit_found_block`), and the validator hands the
//! executor the payout tree of every share it validates that is a BCH block
//! (`DefaultShareValidator::with_payout_tree_sink`). The executor keeps it,
//! whatever the share's later status on the share chain, and on each new BCH
//! tip:
//!
//! - waits until the coinbase output can be spent in the next block: 100
//!   confirmations before one-minute blocks, 1,000 one-minute blocks after
//!   (BCH's coinbase maturity, 60,000 ticks under CHIP-2025-03), counted
//!   from the ticks of the known headers of the tip and the coinbase's
//!   block (`TickInfo::coinbase_spendable_in_next_block`), or by the
//!   network's pins while either is not known;
//! - broadcasts the tree's node transactions at
//!   `BCH_TREE_EXECUTION_FEE_RATE`, 1,000 satoshis per 1,000 bytes, root
//!   first and each node before its children, and the child nodes of the
//!   other accepted rates, so a tree someone else started at 2,000 or 3,000
//!   satoshis per 1,000 bytes is finished too;
//! - rebroadcasts until the tree has looked settled for `SETTLED_TIPS` tips
//!   in a row, then marks the tree executed. It looks settled when every
//!   node transaction of one root variant is confirmed, or when the
//!   coinbase's tree output is spent on chain and no node transaction is
//!   accepted or refused (`settles_without_any_waiting_transaction`): BCHN
//!   and Knuth answer "already in chain" only while a confirmed transaction
//!   has an unspent output, and "missing inputs" once every output is
//!   spent, as for each inner node of a three-level tree;
//! - drops the record of a block BCHN still does not know after
//!   `UNKNOWN_BLOCK_TIP_LIMIT` new tips, counted only outside initial block
//!   download, so minimum-difficulty claims on test networks cannot build an
//!   unbounded polling backlog.
//!
//! With a folder (`with_folder`, `payout_trees/` beside the store on a
//! running node) it also keeps a copy of every pending tree there, and at
//! start-up puts the copies back into the store, so a flag day's fresh store
//! does not lose a tree that still waits (`node::payout_tree_folder`).
//!
//! It needs no keys and no money: the covenant fixes every transaction, so
//! every node broadcasts the same bytes and duplicates are harmless. BCH has
//! no unconfirmed chain limit since 2021, so a whole tree goes at once. A
//! node-local task, not a share-chain rule.

use crate::accounting::payout::payout_tree::{BCH_TREE_EXECUTION_FEE_RATE, BCH_TREE_FEE_RATES};
use crate::node::payout_tree_folder::PayoutTreeFolder;
use crate::shares::bch_asert::TickSchedule;
#[cfg(test)]
#[mockall_double::double]
use crate::shares::chain::chain_store_handle::ChainStoreHandle;
#[cfg(not(test))]
use crate::shares::chain::chain_store_handle::ChainStoreHandle;
use crate::store::payout_tree::StoredPayoutTree;
use async_trait::async_trait;
use bitcoin::consensus::encode::serialize_hex;
use bitcoin::{BlockHash, OutPoint, Transaction, Txid};
use bitcoindrpc::{BitcoindRpcClient, BitcoindRpcError};
use std::collections::HashMap;
use std::str::FromStr;
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

/// How often the executor asks BCHN for its tip.
pub const EXECUTOR_POLL_INTERVAL: Duration = Duration::from_secs(30);

/// Where a block is on the node's chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockDepth {
    /// The block's height.
    pub height: u32,
    /// Its confirmations: -1 when it is off the main chain.
    pub confirmations: i64,
}

/// New tips in a row with every transaction of a root variant confirmed
/// before a tree counts as executed.
pub const SETTLED_TIPS: u32 = 6;

/// BCHN's `RPC_VERIFY_ALREADY_IN_CHAIN`.
const RPC_VERIFY_ALREADY_IN_CHAIN: i32 = -27;
/// BCHN's `RPC_TRANSACTION_ERROR`, which `sendrawtransaction` answers for
/// missing or spent inputs.
const RPC_TRANSACTION_ERROR: i32 = -25;
/// BCHN's `RPC_INVALID_ADDRESS_OR_KEY`, which `getblockheader` answers for a
/// block it does not know.
const RPC_INVALID_ADDRESS_OR_KEY: i32 = -5;

/// Sends the validator's found trees to the executor.
pub type PayoutTreeSender = mpsc::UnboundedSender<StoredPayoutTree>;
/// The executor's end of `PayoutTreeSender`.
pub type PayoutTreeReceiver = mpsc::UnboundedReceiver<StoredPayoutTree>;

/// A channel from the validator to the executor.
pub fn payout_tree_channel() -> (PayoutTreeSender, PayoutTreeReceiver) {
    mpsc::unbounded_channel()
}

/// What BCHN said about one node transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BroadcastOutcome {
    /// Accepted, or already waiting in the mempool.
    Accepted,
    /// Already confirmed, with an output still unspent.
    InChain,
    /// An input is missing or spent: the parent is not out yet, the
    /// transaction is confirmed and spent, or another rate's spends it.
    MissingInputs,
    /// Refused for another reason, such as a relay fee above the tree's.
    Rejected(String),
}

/// The BCHN calls the executor makes. A trait so tests can stand in for
/// BCHN.
#[async_trait]
pub trait TreeExecutionNode: Send + Sync {
    /// The hash of the node's best block.
    async fn best_block_hash(&self) -> Result<BlockHash, String>;
    /// Whether the node is still in initial block download, when its not
    /// knowing a block says nothing.
    async fn in_initial_block_download(&self) -> Result<bool, String>;
    /// Height and confirmations of `blockhash`, `None` when the node does
    /// not know it.
    async fn block_confirmations(&self, blockhash: BlockHash)
    -> Result<Option<BlockDepth>, String>;
    /// Broadcast `transaction`.
    async fn send_raw_transaction(&self, transaction: &Transaction) -> BroadcastOutcome;
    /// Whether `outpoint` is an unspent output of a confirmed transaction.
    async fn unspent_on_chain(&self, outpoint: OutPoint) -> Result<bool, String>;
}

#[async_trait]
impl TreeExecutionNode for BitcoindRpcClient {
    async fn best_block_hash(&self) -> Result<BlockHash, String> {
        let hash: String = self
            .request("getbestblockhash", Vec::new())
            .await
            .map_err(|error| error.to_string())?;
        BlockHash::from_str(&hash).map_err(|error| error.to_string())
    }

    async fn in_initial_block_download(&self) -> Result<bool, String> {
        BitcoindRpcClient::in_initial_block_download(self)
            .await
            .map_err(|error| error.to_string())
    }

    async fn block_confirmations(
        &self,
        blockhash: BlockHash,
    ) -> Result<Option<BlockDepth>, String> {
        let header: Result<serde_json::Value, BitcoindRpcError> = self
            .request(
                "getblockheader",
                vec![
                    serde_json::Value::String(blockhash.to_string()),
                    serde_json::Value::Bool(true),
                ],
            )
            .await;
        match header {
            Ok(header) => Ok(header
                .get("confirmations")
                .and_then(|value| value.as_i64())
                .zip(
                    header
                        .get("height")
                        .and_then(|value| value.as_u64())
                        .and_then(|height| u32::try_from(height).ok()),
                )
                .map(|(confirmations, height)| BlockDepth {
                    height,
                    confirmations,
                })),
            Err(BitcoindRpcError::RpcError { code, .. }) if code == RPC_INVALID_ADDRESS_OR_KEY => {
                Ok(None)
            }
            Err(error) => Err(error.to_string()),
        }
    }

    async fn send_raw_transaction(&self, transaction: &Transaction) -> BroadcastOutcome {
        let sent: Result<String, BitcoindRpcError> = self
            .request(
                "sendrawtransaction",
                vec![serde_json::Value::String(serialize_hex(transaction))],
            )
            .await;
        match sent {
            Ok(_) => BroadcastOutcome::Accepted,
            Err(BitcoindRpcError::RpcError { code, message }) => classify_rejection(code, &message),
            Err(error) => BroadcastOutcome::Rejected(error.to_string()),
        }
    }

    async fn unspent_on_chain(&self, outpoint: OutPoint) -> Result<bool, String> {
        let output: serde_json::Value = self
            .request(
                "gettxout",
                vec![
                    serde_json::Value::String(outpoint.txid.to_string()),
                    serde_json::Value::from(outpoint.vout),
                    serde_json::Value::Bool(false),
                ],
            )
            .await
            .map_err(|error| error.to_string())?;
        Ok(!output.is_null())
    }
}

/// Read a `sendrawtransaction` error as a broadcast outcome.
fn classify_rejection(code: i32, message: &str) -> BroadcastOutcome {
    let missing_inputs = message.contains("issing inputs")
        || message.contains("bad-txns-inputs-missingorspent")
        || message.contains("txn-mempool-conflict");
    match code {
        RPC_VERIFY_ALREADY_IN_CHAIN => BroadcastOutcome::InChain,
        RPC_TRANSACTION_ERROR => BroadcastOutcome::MissingInputs,
        _ if missing_inputs => BroadcastOutcome::MissingInputs,
        // BCHD refuses a transaction already in its mempool; BCHN accepts it
        // again.
        _ if message.contains("txn-already-in-mempool") => BroadcastOutcome::Accepted,
        _ => BroadcastOutcome::Rejected(format!("RPC error {code}: {message}")),
    }
}

/// Keeps found payout trees and executes them after maturity.
pub struct PayoutTreeExecutor<N: TreeExecutionNode> {
    node: N,
    chain_store_handle: ChainStoreHandle,
    found_rx: PayoutTreeReceiver,
    last_tip: Option<BlockHash>,
    /// New tips in a row each tree has looked settled, by coinbase txid.
    settled_tips: HashMap<Txid, u32>,
    /// The network's pins, which count a coinbase's maturity by height
    /// while the known headers cannot.
    tick_schedule: TickSchedule,
    /// Where a copy of every pending tree is kept, if anywhere.
    folder: Option<PayoutTreeFolder>,
}

impl<N: TreeExecutionNode> PayoutTreeExecutor<N> {
    /// An executor talking to `node`, keeping trees in `chain_store_handle`
    /// and receiving them on `found_rx`.
    pub fn new(
        node: N,
        chain_store_handle: ChainStoreHandle,
        found_rx: PayoutTreeReceiver,
    ) -> Self {
        Self {
            node,
            chain_store_handle,
            found_rx,
            last_tip: None,
            settled_tips: HashMap::new(),
            tick_schedule: TickSchedule::TEN_MINUTES,
            folder: None,
        }
    }

    /// The executor for a network whose pins are `tick_schedule`, for when
    /// the known headers cannot count a coinbase's maturity. Without it,
    /// that count takes every block as a ten-minute block.
    pub fn with_tick_schedule(mut self, tick_schedule: TickSchedule) -> Self {
        self.tick_schedule = tick_schedule;
        self
    }

    /// The executor that keeps a copy of every pending tree in `folder` and
    /// puts the copies back into the store when it starts.
    pub fn with_folder(mut self, folder: PayoutTreeFolder) -> Self {
        self.folder = Some(folder);
        self
    }

    /// Put the folder's saved trees back into the store, then keep every
    /// tree sent on the channel and execute on each poll, until the channel
    /// closes.
    pub async fn run(mut self) {
        self.restore_saved_trees().await;
        let mut interval = tokio::time::interval(EXECUTOR_POLL_INTERVAL);
        loop {
            tokio::select! {
                found = self.found_rx.recv() => match found {
                    Some(tree) => self.keep(tree).await,
                    None => break,
                },
                _ = interval.tick() => self.execute_round().await,
            }
        }
        info!("Payout tree executor stopped: the validator's channel closed");
    }

    /// Keep a found block's tree, and a copy in the folder unless the store
    /// already holds it executed.
    pub async fn keep(&self, tree: StoredPayoutTree) {
        let coinbase_txid = tree.coinbase_txid;
        self.save_unless_executed(&tree);
        match self.chain_store_handle.put_payout_tree(tree).await {
            Ok(()) => info!("Kept the payout tree of coinbase {coinbase_txid}"),
            Err(error) => warn!("Failed to keep the payout tree of {coinbase_txid}: {error}"),
        }
    }

    /// Put every tree saved in the folder that the store does not hold back
    /// into the store, so the trees still pending when the store was deleted
    /// (a flag day) are executed as before. A saved tree the store holds
    /// executed is removed from the folder.
    pub async fn restore_saved_trees(&self) {
        let Some(folder) = &self.folder else {
            return;
        };
        let saved = match folder.trees() {
            Ok(saved) => saved,
            Err(error) => {
                warn!(
                    "Cannot read the saved payout trees in {}: {error}",
                    folder.path().display()
                );
                return;
            }
        };
        let mut restored = 0usize;
        for tree in saved {
            match self.chain_store_handle.get_payout_tree(&tree.coinbase_txid) {
                Ok(Some(kept)) if kept.executed => self.forget_saved(&kept.coinbase_txid),
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => {
                    let coinbase_txid = tree.coinbase_txid;
                    match self.chain_store_handle.put_payout_tree(tree).await {
                        Ok(()) => restored += 1,
                        Err(error) => warn!(
                            "Failed to restore the saved payout tree of {coinbase_txid}: {error}"
                        ),
                    }
                }
            }
        }
        if restored > 0 {
            info!(
                "Restored {restored} saved payout trees from {} into the store",
                folder.path().display()
            );
        }
    }

    /// Save `tree` in the folder, unless the store already holds it
    /// executed: a validator hands over a found block's tree again whenever
    /// it validates the share again.
    fn save_unless_executed(&self, tree: &StoredPayoutTree) {
        if self.folder.is_none() {
            return;
        }
        let executed = matches!(
            self.chain_store_handle.get_payout_tree(&tree.coinbase_txid),
            Ok(Some(kept)) if kept.executed
        );
        if !executed {
            self.save(tree);
        }
    }

    /// Save a pending `tree` the folder does not hold: a found block's tree
    /// goes into the store before the executor sees it, and trees kept
    /// before the folder existed have no copy yet.
    fn save_if_missing(&self, tree: &StoredPayoutTree) {
        if let Some(folder) = &self.folder
            && !folder.holds(&tree.coinbase_txid)
        {
            self.save(tree);
        }
    }

    /// Save `tree` in the folder, logging a failure.
    fn save(&self, tree: &StoredPayoutTree) {
        if let Some(folder) = &self.folder
            && let Err(error) = folder.save(tree)
        {
            warn!(
                "Failed to save the payout tree of {} in {}: {error}",
                tree.coinbase_txid,
                folder.path().display()
            );
        }
    }

    /// Remove the folder's copy of the tree of `coinbase_txid`, logging a
    /// failure.
    fn forget_saved(&self, coinbase_txid: &Txid) {
        if let Some(folder) = &self.folder
            && let Err(error) = folder.remove(coinbase_txid)
        {
            warn!(
                "Failed to remove the saved payout tree of {coinbase_txid} from {}: {error}",
                folder.path().display()
            );
        }
    }

    /// On a new BCH tip, broadcast every mature tree not yet executed.
    pub async fn execute_round(&mut self) {
        let tip = match self.node.best_block_hash().await {
            Ok(tip) => tip,
            Err(error) => {
                debug!("Payout tree executor cannot read the node's tip: {error}");
                return;
            }
        };
        if self.last_tip == Some(tip) {
            return;
        }
        self.last_tip = Some(tip);
        let trees = match self.chain_store_handle.get_payout_trees() {
            Ok(trees) => trees,
            Err(error) => {
                warn!("Failed to read the kept payout trees: {error}");
                return;
            }
        };
        // An unknown block counts towards expiry only on a synced BCHN: one
        // still downloading the chain does not know blocks it will soon have.
        let synced = matches!(self.node.in_initial_block_download().await, Ok(false));
        for tree in trees.iter().filter(|tree| !tree.executed) {
            self.save_if_missing(tree);
            self.execute_tree(tree, tip, synced).await;
        }
    }

    /// Whether the coinbase of `stored`'s block, at `depth` on the node's
    /// chain, can be spent in a block on `bitcoin_tip`: the block's on the
    /// node's main chain, and a block on the tip is at least 60,000 ticks
    /// past it, as BCHN's `CheckTxInputs` counts, `tip.ticks +
    /// tip.next_interval - coin_block.ticks`. Both blocks' ticks come from
    /// their known headers; while either is not known yet, the network's pins
    /// count by height.
    fn coinbase_spendable_in_next_block(
        &self,
        stored: &StoredPayoutTree,
        bitcoin_tip: BlockHash,
        depth: BlockDepth,
    ) -> bool {
        if depth.confirmations <= 0 {
            return false;
        }
        let known = |hash: &BlockHash| self.chain_store_handle.get_bch_header(hash).ok().flatten();
        match (known(&bitcoin_tip), known(&stored.bitcoin_blockhash)) {
            (Some(tip), Some(coin_block)) => tip
                .tick_info()
                .coinbase_spendable_in_next_block(coin_block.ticks),
            _ => self
                .tick_schedule
                .coinbase_spendable_in_next_block(depth.height, depth.confirmations),
        }
    }

    /// Whether `stored`'s tree has settled on this tip though no root variant
    /// answered "already in chain" for every node transaction: every node
    /// transaction broadcast this round answered "already in chain" or
    /// "missing inputs", none accepted or refused
    /// (`none_accepted_or_refused`), and the coinbase's tree output is spent
    /// on the node's chain.
    ///
    /// BCHN, BCHD and Knuth answer "already in chain" only while a confirmed
    /// transaction has an unspent output, and "missing inputs" once all its
    /// outputs are spent: every inner node of a three-level tree, whose
    /// leaves spend it in the same block, and any node whose payees spend
    /// their outputs at once. Only a root variant can spend the tree output,
    /// so a spent tree output means one root is confirmed. Below a confirmed
    /// node "missing inputs" means confirmed too: the covenant fixes the one
    /// transaction that can spend each node's coin, so the coin is gone only
    /// once that child spent it, and a child still in the mempool is
    /// accepted again. The other variants miss inputs that never existed.
    async fn settles_without_any_waiting_transaction(
        &self,
        stored: &StoredPayoutTree,
        none_accepted_or_refused: bool,
    ) -> bool {
        none_accepted_or_refused
            && matches!(
                self.node.unspent_on_chain(stored.root_outpoint()).await,
                Ok(false)
            )
    }

    /// Broadcast one tree if it is mature, and mark it executed once it has
    /// settled.
    async fn execute_tree(
        &mut self,
        stored: &StoredPayoutTree,
        bitcoin_tip: BlockHash,
        synced: bool,
    ) {
        match self
            .node
            .block_confirmations(stored.bitcoin_blockhash)
            .await
        {
            Ok(Some(depth))
                if self.coinbase_spendable_in_next_block(stored, bitcoin_tip, depth) => {}
            Ok(None) => {
                self.settled_tips.remove(&stored.coinbase_txid);
                if !synced {
                    return;
                }
                match self
                    .chain_store_handle
                    .record_unknown_payout_tree_tip(stored.coinbase_txid, bitcoin_tip)
                    .await
                {
                    Ok(true) => {
                        self.forget_saved(&stored.coinbase_txid);
                        info!(
                            "Expired payout tree of unknown block {} (coinbase {})",
                            stored.bitcoin_blockhash, stored.coinbase_txid
                        )
                    }
                    Ok(false) => {}
                    Err(error) => warn!(
                        "Cannot age payout tree of unknown block {}: {error}",
                        stored.bitcoin_blockhash
                    ),
                }
                return;
            }
            Ok(Some(_)) => {
                self.settled_tips.remove(&stored.coinbase_txid);
                return;
            }
            Err(error) => {
                self.settled_tips.remove(&stored.coinbase_txid);
                debug!(
                    "Cannot read the confirmations of block {}: {error}",
                    stored.bitcoin_blockhash
                );
                return;
            }
        }
        let tree = match stored.tree() {
            Ok(tree) => tree,
            Err(error) => {
                warn!(
                    "Cannot rebuild the payout tree of {}: {error}",
                    stored.coinbase_txid
                );
                return;
            }
        };
        let mut confirmed_variant = false;
        let mut none_accepted_or_refused = true;
        for fee_rate in BCH_TREE_FEE_RATES {
            let Some(transactions) = tree.node_transactions(fee_rate, stored.root_outpoint())
            else {
                continue;
            };
            // Only P2Pool's own rate starts a tree; the others are finished.
            let skip = usize::from(fee_rate != BCH_TREE_EXECUTION_FEE_RATE);
            let mut root_confirmed = false;
            let mut descendants_confirmed = true;
            for (index, transaction) in transactions.iter().enumerate().skip(skip) {
                let outcome = self.node.send_raw_transaction(transaction).await;
                none_accepted_or_refused &= matches!(
                    outcome,
                    BroadcastOutcome::InChain | BroadcastOutcome::MissingInputs
                );
                match outcome {
                    BroadcastOutcome::InChain => {
                        // A confirmed descendant also proves its root was
                        // confirmed, even after every root output is spent.
                        root_confirmed = true;
                    }
                    BroadcastOutcome::Accepted | BroadcastOutcome::MissingInputs => {
                        if index != 0 {
                            descendants_confirmed = false;
                        }
                    }
                    BroadcastOutcome::Rejected(reason) => {
                        if index != 0 {
                            descendants_confirmed = false;
                        }
                        warn!(
                            "The node refused payout tree transaction {} of coinbase {}: {reason}",
                            transaction.compute_txid(),
                            stored.coinbase_txid
                        );
                    }
                }
            }
            // An alternate variant with no children is never broadcast by
            // this node. An unspent confirmed output proves it was mined.
            if skip == 1 && transactions.len() == 1 {
                root_confirmed = matches!(
                    self.node
                        .unspent_on_chain(OutPoint::new(transactions[0].compute_txid(), 0))
                        .await,
                    Ok(true)
                );
            }
            confirmed_variant |= root_confirmed && descendants_confirmed;
        }
        let settled_on_this_tip = confirmed_variant
            || self
                .settles_without_any_waiting_transaction(stored, none_accepted_or_refused)
                .await;
        let settled = self.settled_tips.entry(stored.coinbase_txid).or_insert(0);
        if !settled_on_this_tip {
            *settled = 0;
            return;
        }
        *settled += 1;
        if *settled < SETTLED_TIPS {
            return;
        }
        match self
            .chain_store_handle
            .mark_payout_tree_executed(stored.coinbase_txid)
            .await
        {
            Ok(()) => {
                self.settled_tips.remove(&stored.coinbase_txid);
                self.forget_saved(&stored.coinbase_txid);
                info!("Payout tree of coinbase {} executed", stored.coinbase_txid);
            }
            Err(error) => warn!(
                "Failed to mark the payout tree of {} executed: {error}",
                stored.coinbase_txid
            ),
        }
    }
}

#[cfg(test)]
mod tests;
