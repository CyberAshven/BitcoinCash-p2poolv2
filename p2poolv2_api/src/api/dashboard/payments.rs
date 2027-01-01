// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What the pool's blocks paid, read from the coinbase that the share carrying
//! a block brings along.

use super::pages::Paging;
use super::pages::payments::PaidView;
use crate::api::endpoints::payout_trees::payee_address;
use crate::api::server::AppConfig;
use bitcoin::{Amount, BlockHash, Script, TxOut, Txid};
use p2poolv2_lib::shares::chain::chain_store_handle::ChainStoreHandle;
use p2poolv2_lib::store::found_block::FoundBlock;
use p2poolv2_lib::store::writer::StoreError;
use std::cmp::Reverse;

/// Blocks of the pool that a miner's page looks at for payments.
const NEWEST_BLOCKS: usize = 10;

/// The payments of one block, the largest first.
#[derive(Debug, PartialEq)]
pub(crate) struct BlockPayments {
    coinbase_txid: Txid,
    payments: Vec<TxOut>,
    /// How many of them the coinbase leaves to a payout tree.
    through_tree: usize,
}

impl BlockPayments {
    /// Reads what the block carried by the share `share_hash` paid. `None`
    /// once this node has pruned the body of that share.
    pub(crate) fn read(
        chain: &ChainStoreHandle,
        share_hash: &BlockHash,
    ) -> Result<Option<Self>, StoreError> {
        let store = chain.store_handle().store();
        let Some(coinbase) = store.get_bitcoin_coinbase(share_hash)? else {
            return Ok(None);
        };
        let coinbase_txid = coinbase.compute_txid();
        let mut payments = coinbase.output;
        let mut through_tree = 0;
        //* The miners a payout tree pays stand in place of its output.
        if let Some(tree) = chain.get_payout_tree(&coinbase_txid)? {
            if let Some(root) = payments.get_mut(tree.root_vout as usize) {
                root.value = Amount::ZERO;
            }
            through_tree = tree.payees.len();
            payments.extend(tree.payees.into_iter().map(|payee| TxOut {
                value: Amount::from_sat(payee.amount),
                script_pubkey: payee.script_pubkey,
            }));
        }
        payments.retain(|payment| payment.value > Amount::ZERO);
        payments.sort_by_key(|payment| Reverse(payment.value));
        Ok(Some(Self {
            coinbase_txid,
            payments,
            through_tree,
        }))
    }

    /// What the block paid to `script`.
    fn to(&self, script: &Script) -> Amount {
        self.payments
            .iter()
            .filter(|payment| payment.script_pubkey.as_script() == script)
            .map(|payment| payment.value)
            .sum()
    }

    /// One page of them for the block's page.
    pub(crate) fn view(&self, page: Option<usize>, app_config: &AppConfig) -> PaidView {
        let total: Amount = self.payments.iter().map(|payment| payment.value).sum();
        let paging = Paging::of(page, self.payments.len());
        let rows = paging.slice(&self.payments).iter().map(|payment| {
            let payee = payee_address(
                &payment.script_pubkey,
                app_config.network,
                app_config.cash_network,
            );
            (payee, payment.value.to_sat())
        });
        PaidView {
            coinbase_txid: self.coinbase_txid,
            total: total.to_sat(),
            payees: self.payments.len(),
            through_tree: self.through_tree,
            rows: rows.collect(),
            paging,
        }
    }
}

/// The pool's newest blocks, the newest first, each with the satoshis it paid to
/// `script`. A block is left out once the body of its share is pruned.
pub(crate) fn newest_payments(
    chain: &ChainStoreHandle,
    script: &Script,
) -> Result<Vec<(FoundBlock, u64)>, StoreError> {
    let blocks = chain.get_found_blocks_page(0, NEWEST_BLOCKS)?;
    let mut payments = Vec::with_capacity(blocks.len());
    for block in blocks {
        if let Some(paid) = BlockPayments::read(chain, &block.share_blockhash)? {
            payments.push((block, paid.to(script).to_sat()));
        }
    }
    Ok(payments)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitcoin::hashes::Hash;
    use bitcoin::{Network, PubkeyHash, ScriptBuf};
    use p2poolv2_lib::accounting::payout::payout_tree::{PayoutTree, TreePayee};
    use p2poolv2_lib::address::bch_share::BchShareNetwork;
    use p2poolv2_lib::config::BitcoinCashNetwork;
    use p2poolv2_lib::store::payout_tree::StoredPayoutTree;
    use p2poolv2_lib::test_utils::{
        TestShareBlockBuilder, setup_test_bitcoin_cash_chain_store_handle, store_test_header_chain,
    };

    #[tokio::test]
    async fn the_largest_payment_comes_first_and_an_output_without_value_is_none() {
        let (chain, _store) =
            setup_test_bitcoin_cash_chain_store_handle(BitcoinCashNetwork::Chipnet).await;
        let mut share = TestShareBlockBuilder::new().build();
        let small = TxOut {
            value: Amount::from_sat(1_000),
            script_pubkey: ScriptBuf::new_p2pkh(&PubkeyHash::from_byte_array([1; 20])),
        };
        let large = TxOut {
            value: Amount::from_sat(3_000),
            script_pubkey: ScriptBuf::new_p2pkh(&PubkeyHash::from_byte_array([2; 20])),
        };
        let commitment = TxOut {
            value: Amount::ZERO,
            script_pubkey: ScriptBuf::new_op_return([0x43; 4]),
        };
        share.bitcoin_coinbase.output = vec![small.clone(), commitment, large.clone()];
        chain.add_share_block(share.clone()).await.unwrap();

        let paid = BlockPayments::read(&chain, &share.block_hash())
            .unwrap()
            .unwrap();

        assert_eq!(paid.payments, [large, small]);
        assert_eq!(paid.coinbase_txid, share.bitcoin_coinbase.compute_txid());
        assert_eq!(paid.through_tree, 0);
    }

    #[tokio::test]
    async fn the_miners_of_a_payout_tree_stand_in_place_of_its_output() {
        let (chain, _store) =
            setup_test_bitcoin_cash_chain_store_handle(BitcoinCashNetwork::Chipnet).await;
        let direct = TxOut {
            value: Amount::from_sat(500_000),
            script_pubkey: ScriptBuf::new_p2pkh(&PubkeyHash::from_byte_array([7; 20])),
        };
        let first = TreePayee {
            script_pubkey: ScriptBuf::new_p2pkh(&PubkeyHash::from_byte_array([1; 20])),
            amount: 20_000,
        };
        let second = TreePayee {
            script_pubkey: ScriptBuf::new_p2pkh(&PubkeyHash::from_byte_array([2; 20])),
            amount: 30_000,
        };
        let tree = PayoutTree::build(vec![first, second]).unwrap();
        let mut share = TestShareBlockBuilder::new().build();
        share.bitcoin_coinbase.output = vec![direct, tree.root_output()];
        chain.add_share_block(share.clone()).await.unwrap();
        let stored = StoredPayoutTree::new(
            &tree,
            share.bitcoin_coinbase.compute_txid(),
            1,
            BlockHash::from_byte_array([0x55; 32]),
            900_000,
            share.block_hash(),
        );
        chain.put_payout_tree(stored).await.unwrap();

        let paid = BlockPayments::read(&chain, &share.block_hash())
            .unwrap()
            .unwrap();

        let amounts: Vec<u64> = paid
            .payments
            .iter()
            .map(|payment| payment.value.to_sat())
            .collect();
        assert_eq!(amounts, [500_000, 30_000, 20_000]);
        assert_eq!(paid.through_tree, 2);
    }

    #[tokio::test]
    async fn a_share_without_its_body_has_no_payments_to_show() {
        let (chain, _store) =
            setup_test_bitcoin_cash_chain_store_handle(BitcoinCashNetwork::Chipnet).await;
        let header = TestShareBlockBuilder::new().build().header;
        let share_hash = store_test_header_chain(&chain, &header, 1, |_, _| {})[0];

        assert_eq!(BlockPayments::read(&chain, &share_hash).unwrap(), None);
    }

    /// Block 7 pays the miner twice what block 5 does and block 6 nothing. Block 4
    /// is known to have been found, but the body of its share is gone.
    #[tokio::test]
    async fn a_miners_payments_are_those_of_the_blocks_whose_shares_are_kept() {
        let (chain, _store) =
            setup_test_bitcoin_cash_chain_store_handle(BitcoinCashNetwork::Chipnet).await;
        let miner = ScriptBuf::new_p2pkh(&PubkeyHash::from_byte_array([1; 20]));
        let other = ScriptBuf::new_p2pkh(&PubkeyHash::from_byte_array([2; 20]));
        let share_that_pays = |nonce, script_pubkey: &ScriptBuf, satoshis| {
            let mut share = TestShareBlockBuilder::new().nonce(nonce).build();
            share.bitcoin_coinbase.output = vec![TxOut {
                value: Amount::from_sat(satoshis),
                script_pubkey: script_pubkey.clone(),
            }];
            share
        };
        let found_in = |bitcoin_height, share_blockhash| FoundBlock {
            bitcoin_height,
            bitcoin_blockhash: BlockHash::from_byte_array([bitcoin_height as u8; 32]),
            share_blockhash,
            bitcoin_time: 1_700_000_000,
            miner_bitcoin_address: "miner".to_string(),
            effort: None,
        };
        let fifth = share_that_pays(5, &miner, 1_000);
        let sixth = share_that_pays(6, &other, 9_000);
        let seventh = share_that_pays(7, &miner, 2_000);
        let blocks = [
            found_in(4, BlockHash::from_byte_array([0xbb; 32])),
            found_in(5, fifth.block_hash()),
            found_in(6, sixth.block_hash()),
            found_in(7, seventh.block_hash()),
        ];
        for share in [fifth, sixth, seventh] {
            chain.add_share_block(share).await.unwrap();
        }
        for block in blocks {
            chain.record_accepted_found_block(block).await.unwrap();
        }

        let payments = newest_payments(&chain, &miner).unwrap();

        let paid: Vec<(u64, u64)> = payments
            .iter()
            .map(|(block, satoshis)| (block.bitcoin_height, *satoshis))
            .collect();
        assert_eq!(paid, [(7, 2_000), (6, 0), (5, 1_000)]);
    }

    /// The coinbase pays 3,000 miners 1,001 to 4,000 satoshis: the page shows 25
    /// of them and the sum of them all.
    #[test]
    fn a_page_shows_some_of_the_payments_and_the_sum_of_all() {
        let paid = BlockPayments {
            coinbase_txid: Txid::all_zeros(),
            payments: (0..3_000)
                .map(|place| TxOut {
                    value: Amount::from_sat(4_000 - place),
                    script_pubkey: ScriptBuf::new_p2pkh(&PubkeyHash::from_byte_array([9; 20])),
                })
                .collect(),
            through_tree: 0,
        };
        let app_config = AppConfig {
            network: Network::Testnet4,
            cash_network: Some(BchShareNetwork::Chipnet),
            cors_allowed: false,
        };

        let view = paid.view(Some(2), &app_config);

        assert_eq!(view.payees, 3_000);
        assert_eq!(view.total, 7_501_500);
        assert_eq!(view.rows.len(), 25);
        assert_eq!(view.rows[0].1, 3_975);
        assert!(view.rows[0].0.starts_with("bchtest:q"));
        assert_eq!(
            view.paging,
            Paging {
                page: 2,
                pages: 120
            }
        );
    }
}
