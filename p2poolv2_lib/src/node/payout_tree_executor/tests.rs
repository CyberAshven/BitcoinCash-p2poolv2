// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use crate::accounting::payout::payout_tree::{PayoutTree, TreePayee};
use crate::config::BitcoinCashNetwork;
use crate::shares::bch_asert::tests::{MAINNET_PAIRS, header};
use crate::shares::bch_headers::KnownBchHeader;
use bitcoin::hashes::Hash;
use bitcoin::{PubkeyHash, ScriptBuf};
use std::sync::{Arc, Mutex};
use tempfile::tempdir;

/// The height the stand-in node reports for every block: a chipnet block
/// after its one-minute activation, where it matters.
const FAKE_BLOCK_HEIGHT: u32 = 340_000;

/// BCHN as the executor sees it, scripted by each test.
#[derive(Clone)]
struct FakeNode {
    tip: Arc<Mutex<BlockHash>>,
    confirmations: Arc<Mutex<Option<i64>>>,
    confirmation_error: Arc<Mutex<Option<String>>>,
    outcome: Arc<Mutex<BroadcastOutcome>>,
    transaction_outcomes: Arc<Mutex<HashMap<Txid, BroadcastOutcome>>>,
    root_unspent: Arc<Mutex<bool>>,
    initial_block_download: Arc<Mutex<bool>>,
    sent: Arc<Mutex<Vec<Txid>>>,
}

impl FakeNode {
    fn new(confirmations: i64) -> Self {
        Self {
            tip: Arc::new(Mutex::new(BlockHash::from_byte_array([1; 32]))),
            confirmations: Arc::new(Mutex::new(Some(confirmations))),
            confirmation_error: Arc::new(Mutex::new(None)),
            outcome: Arc::new(Mutex::new(BroadcastOutcome::Accepted)),
            transaction_outcomes: Arc::new(Mutex::new(HashMap::with_capacity(8))),
            root_unspent: Arc::new(Mutex::new(true)),
            initial_block_download: Arc::new(Mutex::new(false)),
            sent: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn advance_tip(&self, byte: u8) {
        *self.tip.lock().unwrap() = BlockHash::from_byte_array([byte; 32]);
    }

    fn sent(&self) -> Vec<Txid> {
        self.sent.lock().unwrap().clone()
    }
}

#[async_trait]
impl TreeExecutionNode for FakeNode {
    async fn best_block_hash(&self) -> Result<BlockHash, String> {
        Ok(*self.tip.lock().unwrap())
    }

    async fn in_initial_block_download(&self) -> Result<bool, String> {
        Ok(*self.initial_block_download.lock().unwrap())
    }

    async fn block_confirmations(
        &self,
        _blockhash: BlockHash,
    ) -> Result<Option<BlockDepth>, String> {
        match self.confirmation_error.lock().unwrap().clone() {
            Some(error) => Err(error),
            None => Ok(self
                .confirmations
                .lock()
                .unwrap()
                .map(|confirmations| BlockDepth {
                    height: FAKE_BLOCK_HEIGHT,
                    confirmations,
                })),
        }
    }

    async fn send_raw_transaction(&self, transaction: &Transaction) -> BroadcastOutcome {
        self.sent.lock().unwrap().push(transaction.compute_txid());
        self.transaction_outcomes
            .lock()
            .unwrap()
            .get(&transaction.compute_txid())
            .cloned()
            .unwrap_or_else(|| self.outcome.lock().unwrap().clone())
    }

    async fn unspent_on_chain(&self, outpoint: OutPoint) -> Result<bool, String> {
        Ok(
            outpoint.txid == Txid::from_byte_array([0x44; 32])
                && *self.root_unspent.lock().unwrap(),
        )
    }
}

/// A kept tree of `count` P2PKH payees.
fn stored_tree(count: u32) -> StoredPayoutTree {
    let payees: Vec<TreePayee> = (0..count)
        .map(|number| {
            let mut hash = [0x11u8; 20];
            hash[..4].copy_from_slice(&number.to_le_bytes());
            TreePayee {
                script_pubkey: ScriptBuf::new_p2pkh(&PubkeyHash::from_byte_array(hash)),
                amount: 100_000,
            }
        })
        .collect();
    StoredPayoutTree::new(
        &PayoutTree::build(payees).unwrap(),
        Txid::from_byte_array([0x44; 32]),
        3,
        BlockHash::from_byte_array([0x55; 32]),
        900_000,
        BlockHash::from_byte_array([0x66; 32]),
    )
}

fn store_with(tree: StoredPayoutTree) -> ChainStoreHandle {
    store_with_headers(tree, HashMap::new())
}

/// A store keeping `tree` and knowing the Bitcoin Cash `headers`.
fn store_with_headers(
    tree: StoredPayoutTree,
    headers: HashMap<BlockHash, KnownBchHeader>,
) -> ChainStoreHandle {
    let mut store = ChainStoreHandle::default();
    store
        .expect_get_payout_trees()
        .returning(move || Ok(vec![tree.clone()]));
    store
        .expect_get_bch_header()
        .returning(move |hash| Ok(headers.get(hash).copied()));
    store
}

/// A known header with `ticks` and a next block of `next_interval`.
fn known_with_ticks(ticks: i64, next_interval: i64) -> KnownBchHeader {
    KnownBchHeader {
        height: FAKE_BLOCK_HEIGHT,
        header: header(MAINNET_PAIRS[0].1),
        ticks,
        next_interval,
    }
}

/// With the tip's and the coinbase block's headers known, maturity counts
/// their own ticks, as BCHN's `CheckTxInputs`: on a mainnet branch past its
/// switch, 100 one-minute confirmations are 6,000 ticks, not mature, though
/// the pins, with no mainnet switch, would count 100 ten-minute blocks; the
/// tree goes once the block on the tip is 60,000 ticks past the coinbase's.
#[tokio::test]
async fn maturity_counts_the_known_headers_ticks() {
    let coin_ticks = 1_000_010 * 600;
    for (confirmations, tip_ticks, broadcast) in [
        (100, coin_ticks + 99 * 60, false),
        (999, coin_ticks + 998 * 60, false),
        (1_000, coin_ticks + 999 * 60, true),
    ] {
        let node = FakeNode::new(confirmations);
        let stored = stored_tree(3);
        let headers = HashMap::from([
            (stored.bitcoin_blockhash, known_with_ticks(coin_ticks, 60)),
            (
                BlockHash::from_byte_array([1; 32]),
                known_with_ticks(tip_ticks, 60),
            ),
        ]);
        let mut executor = PayoutTreeExecutor::new(
            node.clone(),
            store_with_headers(stored, headers),
            payout_tree_channel().1,
        )
        .with_tick_schedule(TickSchedule::for_network(BitcoinCashNetwork::Mainnet));

        executor.execute_round().await;

        assert_eq!(
            !node.sent().is_empty(),
            broadcast,
            "{confirmations} confirmations"
        );
    }
}

#[tokio::test]
async fn an_immature_tree_is_not_broadcast() {
    let node = FakeNode::new(99);
    let mut executor = PayoutTreeExecutor::new(
        node.clone(),
        store_with(stored_tree(3)),
        payout_tree_channel().1,
    );

    executor.execute_round().await;

    assert!(node.sent().is_empty());
}

/// After chipnet's one-minute activation a coinbase matures in 60,000
/// ticks, 1,000 one-minute blocks: 100 confirmations are not enough, and
/// the tree waits until the next block is 1,000 blocks past it.
#[tokio::test]
async fn after_one_minute_blocks_a_tree_waits_a_thousand_blocks() {
    for (confirmations, broadcast) in [(100, false), (999, false), (1_000, true)] {
        let node = FakeNode::new(confirmations);
        let mut executor = PayoutTreeExecutor::new(
            node.clone(),
            store_with(stored_tree(3)),
            payout_tree_channel().1,
        )
        .with_tick_schedule(TickSchedule::for_network(BitcoinCashNetwork::Chipnet));

        executor.execute_round().await;

        assert_eq!(
            !node.sent().is_empty(),
            broadcast,
            "{confirmations} confirmations"
        );
    }
}

/// At 100 confirmations the root goes first, then its children, at
/// 1 sat/byte; the children of the other rates are tried too, never their
/// roots.
#[tokio::test]
async fn a_mature_tree_is_broadcast_root_first_at_one_sat_per_byte() {
    let stored = stored_tree(501);
    let tree = stored.tree().unwrap();
    let at_one: Vec<Txid> = tree
        .node_transactions(1_000, stored.root_outpoint())
        .unwrap()
        .iter()
        .map(Transaction::compute_txid)
        .collect();
    let at_two_root = tree
        .node_transactions(2_000, stored.root_outpoint())
        .unwrap()[0]
        .compute_txid();
    let node = FakeNode::new(100);
    let mut executor =
        PayoutTreeExecutor::new(node.clone(), store_with(stored), payout_tree_channel().1);

    executor.execute_round().await;

    let sent = node.sent();
    assert_eq!(sent[..3], at_one[..]);
    assert_eq!(sent.len(), 3 + 2 + 2);
    assert!(!sent.contains(&at_two_root));
}

#[tokio::test]
async fn nothing_is_broadcast_again_on_the_same_tip() {
    let node = FakeNode::new(100);
    let mut executor = PayoutTreeExecutor::new(
        node.clone(),
        store_with(stored_tree(3)),
        payout_tree_channel().1,
    );

    executor.execute_round().await;
    executor.execute_round().await;

    assert_eq!(node.sent().len(), 1);
}

#[tokio::test]
async fn a_tree_is_rebroadcast_on_each_new_tip_until_it_settles() {
    let node = FakeNode::new(100);
    let mut executor = PayoutTreeExecutor::new(
        node.clone(),
        store_with(stored_tree(3)),
        payout_tree_channel().1,
    );

    executor.execute_round().await;
    node.advance_tip(2);
    executor.execute_round().await;

    assert_eq!(node.sent().len(), 2);
}

/// Once every transaction is confirmed and the coinbase output spent for
/// six tips in a row, the tree is marked executed, once.
#[tokio::test]
async fn a_settled_tree_is_marked_executed_after_six_tips() {
    let stored = stored_tree(3);
    let coinbase_txid = stored.coinbase_txid;
    let mut store = store_with(stored);
    store
        .expect_mark_payout_tree_executed()
        .withf(move |txid| *txid == coinbase_txid)
        .times(1)
        .returning(|_| Ok(()));
    let node = FakeNode::new(150);
    *node.outcome.lock().unwrap() = BroadcastOutcome::InChain;
    *node.root_unspent.lock().unwrap() = false;
    let mut executor = PayoutTreeExecutor::new(node.clone(), store, payout_tree_channel().1);

    for byte in 1..=SETTLED_TIPS as u8 {
        node.advance_tip(byte);
        executor.execute_round().await;
    }
}

/// A transaction still waiting in the mempool keeps the tree open.
#[tokio::test]
async fn a_pending_tree_is_not_marked_executed() {
    let mut store = store_with(stored_tree(3));
    store.expect_mark_payout_tree_executed().never();
    let node = FakeNode::new(150);
    *node.root_unspent.lock().unwrap() = false;
    let mut executor = PayoutTreeExecutor::new(node.clone(), store, payout_tree_channel().1);

    for byte in 1..=(SETTLED_TIPS as u8 + 2) {
        node.advance_tip(byte);
        executor.execute_round().await;
    }
}

/// A tree BCHN refuses (here for its fee) stays kept and is tried again.
#[tokio::test]
async fn a_refused_tree_is_not_marked_executed() {
    let mut store = store_with(stored_tree(3));
    store.expect_mark_payout_tree_executed().never();
    let node = FakeNode::new(150);
    *node.outcome.lock().unwrap() = BroadcastOutcome::Rejected("min relay fee not met".to_string());
    let mut executor = PayoutTreeExecutor::new(node.clone(), store, payout_tree_channel().1);

    for byte in 1..=(SETTLED_TIPS as u8 + 2) {
        node.advance_tip(byte);
        executor.execute_round().await;
    }

    assert_eq!(node.sent().len(), SETTLED_TIPS as usize + 2);
}

/// The review's case: 501 payees make a root and two children. The root is
/// confirmed and its outputs spent, but BCHN refuses both children (here for
/// their fee). The tree is never marked executed and is broadcast again on
/// every tip: a spent root says nothing about its children.
#[tokio::test]
async fn a_501_payee_tree_with_confirmed_root_and_rejected_children_stays_pending() {
    let stored = stored_tree(501);
    let transactions = stored
        .tree()
        .unwrap()
        .node_transactions(1_000, stored.root_outpoint())
        .unwrap();
    let mut store = store_with(stored);
    store.expect_mark_payout_tree_executed().never();
    let node = FakeNode::new(150);
    *node.root_unspent.lock().unwrap() = false;
    *node.outcome.lock().unwrap() = BroadcastOutcome::Rejected("min relay fee not met".to_string());
    node.transaction_outcomes
        .lock()
        .unwrap()
        .insert(transactions[0].compute_txid(), BroadcastOutcome::InChain);
    let mut executor = PayoutTreeExecutor::new(node.clone(), store, payout_tree_channel().1);
    let rounds = SETTLED_TIPS as u8 + 2;

    for byte in 1..=rounds {
        node.advance_tip(byte);
        executor.execute_round().await;
    }

    // Each round: the 1 sat/byte root and its two children, and the two
    // children of each other rate.
    assert_eq!(node.sent().len(), usize::from(rounds) * (3 + 2 + 2));
    assert_eq!(
        executor.settled_tips.values().copied().collect::<Vec<_>>(),
        vec![0]
    );
}

/// A confirmed root does not turn missing children into confirmed payouts.
#[tokio::test]
async fn a_501_payee_tree_with_missing_children_stays_pending() {
    let stored = stored_tree(501);
    let transactions = stored
        .tree()
        .unwrap()
        .node_transactions(1_000, stored.root_outpoint())
        .unwrap();
    let mut store = store_with(stored);
    store.expect_mark_payout_tree_executed().never();
    let node = FakeNode::new(150);
    *node.outcome.lock().unwrap() = BroadcastOutcome::MissingInputs;
    node.transaction_outcomes
        .lock()
        .unwrap()
        .insert(transactions[0].compute_txid(), BroadcastOutcome::InChain);
    let mut executor = PayoutTreeExecutor::new(node.clone(), store, payout_tree_channel().1);

    executor.execute_round().await;

    assert_eq!(
        executor.settled_tips.values().copied().collect::<Vec<_>>(),
        vec![0]
    );
}

/// An RPC failure cannot count as another settled tip, or as evidence
/// that a found block is unknown and should expire.
#[tokio::test]
async fn a_confirmation_rpc_error_resets_settlement_without_aging_the_record() {
    let mut store = store_with(stored_tree(501));
    store.expect_mark_payout_tree_executed().never();
    store.expect_record_unknown_payout_tree_tip().never();
    let node = FakeNode::new(150);
    *node.outcome.lock().unwrap() = BroadcastOutcome::InChain;
    let mut executor = PayoutTreeExecutor::new(node.clone(), store, payout_tree_channel().1);

    executor.execute_round().await;
    assert_eq!(
        executor.settled_tips.values().copied().collect::<Vec<_>>(),
        vec![1]
    );
    let sent_before_error = node.sent().len();
    *node.confirmation_error.lock().unwrap() = Some("BCHN RPC connection closed".to_string());
    node.advance_tip(2);
    executor.execute_round().await;

    assert!(executor.settled_tips.is_empty());
    assert_eq!(node.sent().len(), sent_before_error);

    *node.confirmation_error.lock().unwrap() = None;
    node.advance_tip(3);
    executor.execute_round().await;
    assert_eq!(
        executor.settled_tips.values().copied().collect::<Vec<_>>(),
        vec![1]
    );
}

/// Rejections belonging to conflicting fee variants do not keep a fully
/// confirmed variant open. Its confirmed children prove the spent root.
#[tokio::test]
async fn a_501_payee_tree_settles_only_after_one_whole_variant_is_confirmed() {
    let stored = stored_tree(501);
    let coinbase_txid = stored.coinbase_txid;
    let transactions = stored
        .tree()
        .unwrap()
        .node_transactions(2_000, stored.root_outpoint())
        .unwrap();
    let mut store = store_with(stored);
    store
        .expect_mark_payout_tree_executed()
        .withf(move |txid| *txid == coinbase_txid)
        .times(1)
        .returning(|_| Ok(()));
    let node = FakeNode::new(150);
    *node.root_unspent.lock().unwrap() = false;
    *node.outcome.lock().unwrap() = BroadcastOutcome::MissingInputs;
    node.transaction_outcomes
        .lock()
        .unwrap()
        .insert(transactions[1].compute_txid(), BroadcastOutcome::InChain);
    node.transaction_outcomes
        .lock()
        .unwrap()
        .insert(transactions[2].compute_txid(), BroadcastOutcome::InChain);
    let mut executor = PayoutTreeExecutor::new(node.clone(), store, payout_tree_channel().1);

    for byte in 1..=SETTLED_TIPS as u8 {
        node.advance_tip(byte);
        executor.execute_round().await;
    }
}

/// A one-node tree whose payees spent both outputs: BCHN answers "missing
/// inputs" for the confirmed root and for every other variant, and the
/// coinbase's tree output is spent, so the tree settles.
#[tokio::test]
async fn a_one_node_tree_whose_payees_spent_every_output_settles_after_six_tips() {
    let stored = stored_tree(3);
    let coinbase_txid = stored.coinbase_txid;
    let mut store = store_with(stored);
    store
        .expect_mark_payout_tree_executed()
        .withf(move |txid| *txid == coinbase_txid)
        .times(1)
        .returning(|_| Ok(()));
    let node = FakeNode::new(150);
    *node.outcome.lock().unwrap() = BroadcastOutcome::MissingInputs;
    *node.root_unspent.lock().unwrap() = false;
    let mut executor = PayoutTreeExecutor::new(node.clone(), store, payout_tree_channel().1);

    for byte in 1..=SETTLED_TIPS as u8 {
        node.advance_tip(byte);
        executor.execute_round().await;
    }
}

/// 501 payees make a root and two leaves. The root's outputs are spent by
/// both leaves, one leaf still has an unspent payee output and the other's
/// payees spent all of theirs: "missing inputs", "already in chain",
/// "missing inputs". Every node is confirmed, so the tree settles.
#[tokio::test]
async fn a_tree_with_a_leaf_its_payees_emptied_settles_after_six_tips() {
    let stored = stored_tree(501);
    let coinbase_txid = stored.coinbase_txid;
    let transactions = stored
        .tree()
        .unwrap()
        .node_transactions(1_000, stored.root_outpoint())
        .unwrap();
    let mut store = store_with(stored);
    store
        .expect_mark_payout_tree_executed()
        .withf(move |txid| *txid == coinbase_txid)
        .times(1)
        .returning(|_| Ok(()));
    let node = FakeNode::new(150);
    *node.outcome.lock().unwrap() = BroadcastOutcome::MissingInputs;
    *node.root_unspent.lock().unwrap() = false;
    node.transaction_outcomes
        .lock()
        .unwrap()
        .insert(transactions[1].compute_txid(), BroadcastOutcome::InChain);
    let mut executor = PayoutTreeExecutor::new(node.clone(), store, payout_tree_channel().1);

    for byte in 1..=SETTLED_TIPS as u8 {
        node.advance_tip(byte);
        executor.execute_round().await;
    }
}

/// The root's outputs are spent, but one leaf is still in the mempool: BCHN
/// accepts it again, and the tree stays open.
#[tokio::test]
async fn a_spent_root_with_a_leaf_still_in_the_mempool_stays_pending() {
    let stored = stored_tree(501);
    let transactions = stored
        .tree()
        .unwrap()
        .node_transactions(1_000, stored.root_outpoint())
        .unwrap();
    let mut store = store_with(stored);
    store.expect_mark_payout_tree_executed().never();
    let node = FakeNode::new(150);
    *node.outcome.lock().unwrap() = BroadcastOutcome::MissingInputs;
    *node.root_unspent.lock().unwrap() = false;
    node.transaction_outcomes
        .lock()
        .unwrap()
        .insert(transactions[1].compute_txid(), BroadcastOutcome::InChain);
    node.transaction_outcomes
        .lock()
        .unwrap()
        .insert(transactions[2].compute_txid(), BroadcastOutcome::Accepted);
    let mut executor = PayoutTreeExecutor::new(node.clone(), store, payout_tree_channel().1);

    for byte in 1..=(SETTLED_TIPS as u8 + 2) {
        node.advance_tip(byte);
        executor.execute_round().await;
    }

    assert_eq!(
        executor.settled_tips.values().copied().collect::<Vec<_>>(),
        vec![0]
    );
}

/// "Missing inputs" everywhere proves nothing while the coinbase's tree
/// output is unspent: no root is confirmed.
#[tokio::test]
async fn missing_inputs_with_the_tree_output_unspent_stay_pending() {
    let mut store = store_with(stored_tree(3));
    store.expect_mark_payout_tree_executed().never();
    let node = FakeNode::new(150);
    *node.outcome.lock().unwrap() = BroadcastOutcome::MissingInputs;
    let mut executor = PayoutTreeExecutor::new(node.clone(), store, payout_tree_channel().1);

    for byte in 1..=(SETTLED_TIPS as u8 + 2) {
        node.advance_tip(byte);
        executor.execute_round().await;
    }

    assert_eq!(
        executor.settled_tips.values().copied().collect::<Vec<_>>(),
        vec![0]
    );
}

#[tokio::test]
async fn an_unknown_block_is_aged_once_per_new_bch_tip() {
    let stored = stored_tree(3);
    let coinbase_txid = stored.coinbase_txid;
    let mut store = store_with(stored);
    store
        .expect_record_unknown_payout_tree_tip()
        .withf(move |txid, tip| {
            *txid == coinbase_txid && *tip == BlockHash::from_byte_array([1; 32])
        })
        .times(1)
        .returning(|_, _| Ok(false));
    store.expect_mark_payout_tree_executed().never();
    let node = FakeNode::new(0);
    *node.confirmations.lock().unwrap() = None;
    let mut executor = PayoutTreeExecutor::new(node.clone(), store, payout_tree_channel().1);

    executor.execute_round().await;
    executor.execute_round().await;

    assert!(node.sent().is_empty());
}

/// A BCHN still downloading the chain does not know blocks it will soon
/// have, so its new tips never count towards removing a kept tree.
#[tokio::test]
async fn an_unknown_block_is_not_aged_during_initial_block_download() {
    let mut store = store_with(stored_tree(3));
    store.expect_record_unknown_payout_tree_tip().never();
    let node = FakeNode::new(0);
    *node.confirmations.lock().unwrap() = None;
    *node.initial_block_download.lock().unwrap() = true;
    let mut executor = PayoutTreeExecutor::new(node.clone(), store, payout_tree_channel().1);

    for byte in 2..=9 {
        node.advance_tip(byte);
        executor.execute_round().await;
    }

    assert!(node.sent().is_empty());
}

#[tokio::test]
async fn a_found_tree_is_kept() {
    let stored = stored_tree(3);
    let expected = stored.clone();
    let mut store = ChainStoreHandle::default();
    store
        .expect_put_payout_tree()
        .withf(move |tree| *tree == expected)
        .times(1)
        .returning(|_| Ok(()));
    let executor = PayoutTreeExecutor::new(FakeNode::new(0), store, payout_tree_channel().1);

    executor.keep(stored).await;
}

/// A kept tree is also saved in the folder.
#[tokio::test]
async fn a_kept_tree_is_saved_in_the_folder() {
    let directory = tempdir().unwrap();
    let folder = PayoutTreeFolder::new(directory.path().join("payout_trees"));
    let stored = stored_tree(3);
    let mut store = ChainStoreHandle::default();
    store.expect_get_payout_tree().returning(|_| Ok(None));
    store
        .expect_put_payout_tree()
        .times(1)
        .returning(|_| Ok(()));
    let executor = PayoutTreeExecutor::new(FakeNode::new(0), store, payout_tree_channel().1)
        .with_folder(folder.clone());

    executor.keep(stored.clone()).await;

    assert_eq!(folder.trees().unwrap(), vec![stored]);
}

/// A validator hands over a found block's tree again when it validates the
/// share again; a tree the store holds executed gets no new copy.
#[tokio::test]
async fn a_tree_the_store_holds_executed_is_not_saved_again() {
    let directory = tempdir().unwrap();
    let folder = PayoutTreeFolder::new(directory.path().to_path_buf());
    let stored = stored_tree(3);
    let mut executed = stored.clone();
    executed.executed = true;
    let mut store = ChainStoreHandle::default();
    store
        .expect_get_payout_tree()
        .returning(move |_| Ok(Some(executed.clone())));
    store.expect_put_payout_tree().returning(|_| Ok(()));
    let executor = PayoutTreeExecutor::new(FakeNode::new(0), store, payout_tree_channel().1)
        .with_folder(folder.clone());

    executor.keep(stored).await;

    assert!(folder.trees().unwrap().is_empty());
}

/// The case of a flag day: the store is new and holds no tree, and the
/// folder's copy goes back into it.
#[tokio::test]
async fn a_saved_tree_the_store_lacks_is_restored() {
    let directory = tempdir().unwrap();
    let folder = PayoutTreeFolder::new(directory.path().to_path_buf());
    let stored = stored_tree(3);
    folder.save(&stored).unwrap();
    let expected = stored.clone();
    let mut store = ChainStoreHandle::default();
    store.expect_get_payout_tree().returning(|_| Ok(None));
    store
        .expect_put_payout_tree()
        .withf(move |tree| *tree == expected)
        .times(1)
        .returning(|_| Ok(()));
    let executor = PayoutTreeExecutor::new(FakeNode::new(0), store, payout_tree_channel().1)
        .with_folder(folder.clone());

    executor.restore_saved_trees().await;

    assert!(folder.holds(&stored.coinbase_txid));
}

/// A copy left behind for a tree the store holds executed is removed, not
/// restored.
#[tokio::test]
async fn a_saved_tree_the_store_holds_executed_is_removed_at_start() {
    let directory = tempdir().unwrap();
    let folder = PayoutTreeFolder::new(directory.path().to_path_buf());
    let stored = stored_tree(3);
    folder.save(&stored).unwrap();
    let mut executed = stored.clone();
    executed.executed = true;
    let mut store = ChainStoreHandle::default();
    store
        .expect_get_payout_tree()
        .returning(move |_| Ok(Some(executed.clone())));
    store.expect_put_payout_tree().never();
    let executor = PayoutTreeExecutor::new(FakeNode::new(0), store, payout_tree_channel().1)
        .with_folder(folder.clone());

    executor.restore_saved_trees().await;

    assert!(!folder.holds(&stored.coinbase_txid));
}

/// A tree that went into the store without the executor, as a found
/// block's does, or before the folder existed, is saved on the next tip,
/// mature or not.
#[tokio::test]
async fn a_pending_tree_without_a_copy_is_saved_on_a_new_tip() {
    let directory = tempdir().unwrap();
    let folder = PayoutTreeFolder::new(directory.path().to_path_buf());
    let stored = stored_tree(3);
    let node = FakeNode::new(99);
    let mut executor = PayoutTreeExecutor::new(
        node.clone(),
        store_with(stored.clone()),
        payout_tree_channel().1,
    )
    .with_folder(folder.clone());

    executor.execute_round().await;

    assert!(node.sent().is_empty());
    assert_eq!(folder.trees().unwrap(), vec![stored]);
}

/// Once a tree is marked executed its copy is removed.
#[tokio::test]
async fn an_executed_tree_is_removed_from_the_folder() {
    let directory = tempdir().unwrap();
    let folder = PayoutTreeFolder::new(directory.path().to_path_buf());
    let stored = stored_tree(3);
    let coinbase_txid = stored.coinbase_txid;
    folder.save(&stored).unwrap();
    let mut store = store_with(stored);
    store
        .expect_mark_payout_tree_executed()
        .withf(move |txid| *txid == coinbase_txid)
        .times(1)
        .returning(|_| Ok(()));
    let node = FakeNode::new(150);
    *node.outcome.lock().unwrap() = BroadcastOutcome::InChain;
    *node.root_unspent.lock().unwrap() = false;
    let mut executor = PayoutTreeExecutor::new(node.clone(), store, payout_tree_channel().1)
        .with_folder(folder.clone());

    for byte in 1..=SETTLED_TIPS as u8 {
        node.advance_tip(byte);
        executor.execute_round().await;
    }

    assert!(!folder.holds(&coinbase_txid));
}

/// The record of a block BCHN never learns is removed, and its copy with it.
#[tokio::test]
async fn an_expired_tree_of_an_unknown_block_is_removed_from_the_folder() {
    let directory = tempdir().unwrap();
    let folder = PayoutTreeFolder::new(directory.path().to_path_buf());
    let stored = stored_tree(3);
    let coinbase_txid = stored.coinbase_txid;
    folder.save(&stored).unwrap();
    let mut store = store_with(stored);
    store
        .expect_record_unknown_payout_tree_tip()
        .times(1)
        .returning(|_, _| Ok(true));
    let node = FakeNode::new(0);
    *node.confirmations.lock().unwrap() = None;
    let mut executor = PayoutTreeExecutor::new(node.clone(), store, payout_tree_channel().1)
        .with_folder(folder.clone());

    executor.execute_round().await;

    assert!(!folder.holds(&coinbase_txid));
}

#[test]
fn bchn_rejections_are_classified() {
    assert_eq!(
        classify_rejection(-27, "Transaction already in block chain"),
        BroadcastOutcome::InChain
    );
    assert_eq!(
        classify_rejection(-25, "Missing inputs"),
        BroadcastOutcome::MissingInputs
    );
    assert_eq!(
        classify_rejection(-26, "txn-mempool-conflict"),
        BroadcastOutcome::MissingInputs
    );
    assert_eq!(
        classify_rejection(-26, "min relay fee not met"),
        BroadcastOutcome::Rejected("RPC error -26: min relay fee not met".to_string())
    );
}

/// BCHD 0.22.4's answers, from its `rpcserver.go` and `mempool/mempool.go`.
#[test]
fn bchd_rejections_are_classified() {
    let txid = "503f8d7f32d542ab27b9515313b66ce93d78bf7d3c91dabe40e215b491859963";
    assert_eq!(
        classify_rejection(-27, "TX rejected: transaction already exists"),
        BroadcastOutcome::InChain
    );
    assert_eq!(
        classify_rejection(
            -25,
            &format!(
                "TX rejected: orphan transaction {txid} references outputs of unknown or fully-spent transaction {txid}"
            )
        ),
        BroadcastOutcome::MissingInputs
    );
    assert_eq!(
        classify_rejection(
            -26,
            &format!(
                "txn-mempool-conflict, output {txid}:0 already spent by transaction {txid} in the memory pool (code 18)"
            )
        ),
        BroadcastOutcome::MissingInputs
    );
    assert_eq!(
        classify_rejection(
            -26,
            &format!("txn-already-in-mempool, already have transaction {txid} (code 18)")
        ),
        BroadcastOutcome::Accepted
    );
}
