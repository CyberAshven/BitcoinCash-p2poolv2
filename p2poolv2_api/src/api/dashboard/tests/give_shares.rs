// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! "Give shares away" over HTTP: the shares to choose from, the line to sign,
//! and what becomes of a signature.

use super::out_of_band::{post_to, routes};
use super::*;
use crate::api::dashboard::give_shares::{PAGE, SHARES_A_PAGE};
use crate::api::dashboard::pages::{share_href, url_component};
use crate::api::endpoints::miner::MinerWindowSource;
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use bitcoin::hashes::Hash;
use bitcoin::secp256k1::{Message, Secp256k1, SecretKey};
use bitcoin::sign_message::{MessageSignature, signed_msg_hash};
use bitcoin::{Amount, OutPoint, PublicKey, Transaction, Txid, absolute, transaction};
use futures::StreamExt;
use p2poolv2_lib::accounting::payout::sharechain_pplns::PplnsWindow;
use p2poolv2_lib::accounting::payout::sharechain_pplns::pplns_window::ChainDepths;
use p2poolv2_lib::address::share_owner::ShareOwner;
use p2poolv2_lib::config::{BitcoinCashNetwork, Chain};
use p2poolv2_lib::shares::bch_message_spend::{
    LineChain, MessageAction, ShareCoin, UnsignedMessageSpend,
};
use p2poolv2_lib::shares::bch_trade::Coin;
use p2poolv2_lib::shares::share_block::ShareBlock;
use p2poolv2_lib::shares::share_version::{BCH_SHARE_VERSION_3, BCH_SHARE_VERSION_4, ShareVersion};
use p2poolv2_lib::shares::transaction_pool::{
    PoolRejection, RelayReceiver, ShareTransactionPool, TransactionSource,
    VISITOR_TRANSACTION_BURST,
};
use p2poolv2_lib::test_utils::{
    build_confirmed_chain_owned_by, coinbase_outpoint, confirm_test_block,
    setup_test_bitcoin_cash_chain_store_handle,
};
use std::sync::RwLock;

/// Whose shares 1 to 3 and the newest are.
const GIVER: Wallet = Wallet {
    secret: [0x17; 32],
    is_short_form: true,
};
/// Whose share 4 is: a key in long form, which cannot sign a line.
const OLD_PAPER: Wallet = Wallet {
    secret: [0x19; 32],
    is_short_form: false,
};
/// Who gets the shares.
const RECEIVER: [u8; 20] = [0x22; 20];
/// Units in the coinbase of a share.
const SHARE_UNITS: u64 = 100_000_000;
/// The newest share. Those up to 100 below the next one can move: 1 to 4.
const TIP_HEIGHT: usize = 3 + ChainDepths::BITCOIN_CASH.coinbase_maturity;

/// A key as a wallet keeps it.
struct Wallet {
    secret: [u8; 32],
    is_short_form: bool,
}

impl Wallet {
    fn key_hash(&self) -> [u8; 20] {
        let secret = SecretKey::from_slice(&self.secret).unwrap();
        let key = PublicKey {
            compressed: self.is_short_form,
            inner: secret.public_key(&Secp256k1::signing_only()),
        };
        key.pubkey_hash().to_byte_array()
    }

    fn share_address(&self) -> String {
        share_address(self.key_hash())
    }

    /// What the wallet gives for its user to copy.
    fn sign(&self, line: &str) -> String {
        let secret = SecretKey::from_slice(&self.secret).unwrap();
        let message = Message::from_digest(signed_msg_hash(line).to_byte_array());
        let signature = Secp256k1::signing_only().sign_ecdsa_recoverable(&message, &secret);
        BASE64_STANDARD.encode(MessageSignature::new(signature, self.is_short_form).serialize())
    }
}

fn share_address(key: [u8; 20]) -> String {
    BchShareAddress::new(BchShareNetwork::Chipnet, key).encode()
}

fn wallet_address(key: [u8; 20]) -> String {
    encode_cashaddr("bchtest", CashAddrType::PayToPublicKeyHash, &key)
}

/// A public chipnet node, its shares by height, and its pool of share
/// transactions.
struct GivingNode {
    state: Arc<AppState>,
    shares: Vec<ShareBlock>,
    pool: ShareTransactionPool,
    _relayed: RelayReceiver,
    _folders: [tempfile::TempDir; 3],
}

impl GivingNode {
    /// A node with the shares of [`GIVER`] and [`OLD_PAPER`]. Its newest
    /// share has this `version`.
    async fn with_tip_of(version: u32) -> Self {
        let owner_of = |height| match height {
            1..=3 => Some(ShareOwner::CashP2pkh(GIVER.key_hash())),
            4 => Some(ShareOwner::CashP2pkh(OLD_PAPER.key_hash())),
            _ => None,
        };
        Self::new(owner_of, version).await
    }

    /// A node with [`TIP_HEIGHT`] shares, each owned by the `owner_of` its
    /// height. The newest is the giver's and has this `version`.
    async fn new(owner_of: impl Fn(usize) -> Option<ShareOwner>, version: u32) -> Self {
        let (chain, chain_dir) =
            setup_test_bitcoin_cash_chain_store_handle(BitcoinCashNetwork::Chipnet).await;
        let mut shares = build_confirmed_chain_owned_by(&chain, TIP_HEIGHT - 1, owner_of).await;
        let tip = TestShareBlockBuilder::new()
            .prev_share_blockhash(shares[TIP_HEIGHT - 1].block_hash().to_string())
            .share_owner(ShareOwner::CashP2pkh(GIVER.key_hash()))
            .time(1_700_000_000 + TIP_HEIGHT as u32)
            .share_version(both_at(version))
            .build();
        confirm_test_block(&chain, &tip).await;
        shares.push(tip);
        let mut window = PplnsWindow::new(bitcoin::Network::Signet).for_chain(Chain::BitcoinCash);
        window.update(&chain).unwrap();
        let (pool, relayed) = ShareTransactionPool::new(chain.clone());

        let (mut state, store_dir, metrics_dir) =
            build_state(None, Some(BchShareNetwork::Chipnet)).await;
        let node = Arc::get_mut(&mut state).unwrap();
        node.chain_store_handle = chain;
        node.node_handle = NodeHandle::new_for_test_with_share_transaction_pool(pool.clone());
        node.pplns_window = Some(Arc::new(MinerWindowSource::new(Arc::new(RwLock::new(
            window,
        )))));
        Self {
            state,
            shares,
            pool,
            _relayed: relayed,
            _folders: [chain_dir, store_dir, metrics_dir],
        }
    }

    /// Confirm the giver's next share, of version 4 with what waits in the
    /// pool, and return its hash.
    async fn mine(&mut self) -> String {
        let tip = self.shares[self.shares.len() - 1].block_hash();
        let waiting = self.pool.select_for_share(tip);
        let next = waiting
            .into_iter()
            .fold(
                TestShareBlockBuilder::new()
                    .prev_share_blockhash(tip.to_string())
                    .share_owner(ShareOwner::CashP2pkh(GIVER.key_hash()))
                    .time(1_700_000_000 + self.shares.len() as u32)
                    .share_version(both_at(BCH_SHARE_VERSION_4)),
                |share, given| share.add_transaction(given.0),
            )
            .build();
        confirm_test_block(&self.state.chain_store_handle, &next).await;
        let hash = next.block_hash().to_string();
        self.shares.push(next);
        hash
    }

    /// Use up what visitors may send at once, with nothing that a pool takes.
    fn use_up_the_visitors_limit(&self) {
        let nothing = Transaction {
            version: transaction::Version::TWO,
            lock_time: absolute::LockTime::ZERO,
            input: Vec::new(),
            output: Vec::new(),
        };
        let is_refused_for_the_limit = |_| {
            matches!(
                self.pool
                    .submit(nothing.clone(), TransactionSource::Visitor),
                Err(PoolRejection::RateLimited)
            )
        };
        assert!((0..2 * VISITOR_TRANSACTION_BURST).any(is_refused_for_the_limit));
    }

    /// The output of the share at `height`, as the form names it.
    fn outpoint(&self, height: usize) -> OutPoint {
        coinbase_outpoint(&self.shares[height])
    }

    /// The gift of the shares at these `heights` to `to`, unsigned.
    fn gift(&self, to: [u8; 20], heights: &[usize]) -> UnsignedMessageSpend {
        let shares: Vec<ShareCoin> = heights
            .iter()
            .map(|height| ShareCoin {
                coin: Coin {
                    outpoint: self.outpoint(*height),
                    value: Amount::from_sat(SHARE_UNITS),
                },
                height: *height as u32,
            })
            .collect();
        let action = MessageAction::Give { to };
        UnsignedMessageSpend::new(action, &shares, Amount::ZERO).unwrap()
    }

    /// The line that gives the shares at these `heights` to the receiver.
    fn line(&self, heights: &[usize]) -> String {
        self.line_to(RECEIVER, heights)
    }

    /// The line of [`Self::gift`].
    fn line_to(&self, to: [u8; 20], heights: &[usize]) -> String {
        self.gift(to, heights).line(&self.line_chain())
    }

    /// The share chain that every line names.
    fn line_chain(&self) -> LineChain {
        LineChain {
            network: BitcoinCashNetwork::Chipnet,
            genesis: self.shares[0].block_hash(),
        }
    }

    /// Open the page with this `query`.
    async fn open(&self, query: &str) -> (StatusCode, String) {
        let (status, page, _) = get_with(&self.state, &format!("{PAGE}{query}"), public()).await;
        (status, page)
    }

    /// Open the list of `owner`'s shares.
    async fn list(&self, owner: &str) -> String {
        let (status, page) = self.open(&format!("?from={}", url_component(owner))).await;
        assert_eq!(status, StatusCode::OK);
        page
    }

    /// Send the form with these `fields`, as a browser does.
    async fn send(&self, fields: &[(&str, &str)]) -> (StatusCode, String, HeaderMap) {
        post_to(routes(&self.state, public()), PAGE, &[], form(fields)).await
    }

    /// Ask for the line that gives the `owner`'s shares at `heights` to `to`,
    /// or send its `signature` when there is one.
    async fn give(
        &self,
        owner: &Wallet,
        heights: &[usize],
        to: &str,
        signature: &str,
    ) -> (StatusCode, String, HeaderMap) {
        let from = owner.share_address();
        let ticked: Vec<String> = heights
            .iter()
            .map(|height| self.outpoint(*height).to_string())
            .collect();
        let mut fields = vec![
            ("from", from.as_str()),
            ("to", to),
            ("signature", signature),
        ];
        fields.extend(ticked.iter().map(|outpoint| ("share", outpoint.as_str())));
        self.send(&fields).await
    }
}

/// The version of a share whose miner asks for no other one.
fn both_at(version: u32) -> ShareVersion {
    ShareVersion {
        version,
        desired_version: version,
    }
}

/// The body of a form with these `fields`.
fn form(fields: &[(&str, &str)]) -> Body {
    let pairs: Vec<String> = fields
        .iter()
        .map(|(name, value)| format!("{name}={}", url_component(value)))
        .collect();
    Body::from(pairs.join("&"))
}

/// How the page writes the box of the share on `outpoint`.
fn checkbox(outpoint: OutPoint) -> String {
    format!(r#"type="checkbox" name="share" value="{outpoint}""#)
}

/// Where the browser is sent once the line is signed, which ends with the id of
/// the transaction.
fn sent_to(txid: Txid) -> String {
    format!("{PAGE}?sent={txid}")
}

#[tokio::test]
async fn the_page_asks_whose_shares_to_give() {
    let node = GivingNode::with_tip_of(BCH_SHARE_VERSION_4).await;
    let (status, page) = node.open("").await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("Give shares away"));
    assert!(page.contains(r#"name="from""#));
    assert!(!page.contains(r#"name="share""#));
    assert!(!page.contains("<script"));
}

/// The newest share is the giver's as well, but cannot move yet, and share 4
/// is somebody else's.
#[tokio::test]
async fn the_list_has_a_box_for_each_share_that_can_move() {
    let node = GivingNode::with_tip_of(BCH_SHARE_VERSION_4).await;
    let page = node.list(&GIVER.share_address()).await;
    let boxes: Vec<&str> = page
        .match_indices(r#"type="checkbox" name="share" value=""#)
        .map(|(start, _)| &page[start..start + checkbox(node.outpoint(1)).len()])
        .collect();
    assert_eq!(
        boxes,
        [3, 2, 1].map(|height| checkbox(node.outpoint(height)))
    );
    let newest = node.shares[TIP_HEIGHT].block_hash().to_string();
    assert!(!page.contains(&share_href(&newest)));
    let from = GIVER.share_address();
    assert!(page.contains(&format!(r#"type="hidden" name="from" value="{from}""#)));
    assert!(page.contains(r#"type="hidden" name="newest" value="4""#));
    assert!(page.contains(r#"name="to""#));
    assert!(!page.contains(" checked"));
    assert!(!page.contains("Older shares"));
    assert!(!page.contains("<script"));
}

/// A wallet shows its key in another spelling than the pool.
#[tokio::test]
async fn a_wallet_address_finds_the_same_shares() {
    let node = GivingNode::with_tip_of(BCH_SHARE_VERSION_4).await;
    let page = node.list(&wallet_address(GIVER.key_hash())).await;
    assert!(page.contains(&checkbox(node.outpoint(3))));
    assert!(page.contains(&checkbox(node.outpoint(1))));
}

/// The link names the newest share listed, so that it ticks what is on the
/// page and no share that could not move yet when the page was made.
#[tokio::test]
async fn one_link_ticks_every_box() {
    let node = GivingNode::with_tip_of(BCH_SHARE_VERSION_4).await;
    let from = url_component(&GIVER.share_address());
    let list = node.list(&GIVER.share_address()).await;
    let here = format!("{PAGE}?from={from}&amp;newest=4");
    assert!(list.contains(&format!("{here}&amp;all=1\"")), "{list}");
    assert!(list.contains(&format!("{here}\"")), "{list}");
    let (status, page) = node.open(&format!("?from={from}&newest=4&all=1")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page.matches(" checked").count(), 3);
}

/// The link to older shares names the newest of them.
#[tokio::test]
async fn the_list_goes_on_from_the_share_named() {
    let node = GivingNode::with_tip_of(BCH_SHARE_VERSION_4).await;
    let from = url_component(&GIVER.share_address());
    let (status, page) = node.open(&format!("?from={from}&newest=2")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains(&checkbox(node.outpoint(2))));
    assert!(page.contains(&checkbox(node.outpoint(1))));
    assert!(!page.contains(&checkbox(node.outpoint(3))));
}

/// The shares of somebody who found every one, from the tip down. Most of them
/// cannot move yet and are listed like the others, with the reason.
#[tokio::test]
async fn a_page_lists_a_hundred_shares_and_leads_to_the_rest() {
    let givers = |_| Some(ShareOwner::CashP2pkh(GIVER.key_hash()));
    let node = GivingNode::new(givers, BCH_SHARE_VERSION_4).await;
    let from = url_component(&GIVER.share_address());
    let (status, page) = node
        .open(&format!("?from={from}&newest={TIP_HEIGHT}"))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page.matches(r#"<td class="mono">"#).count(), SHARES_A_PAGE);
    assert_eq!(page.matches(r#"name="share""#).count(), 1, "share 4");
    assert!(page.contains("<td>too new</td>"));
    assert!(page.contains(&format!("{PAGE}?from={from}&amp;newest=3\"")));
}

/// Whoever made a link could have put an address of their own into it.
#[tokio::test]
async fn a_link_does_not_fill_in_who_gets_the_shares() {
    let node = GivingNode::with_tip_of(BCH_SHARE_VERSION_4).await;
    let from = url_component(&GIVER.share_address());
    let to = share_address(RECEIVER);
    let query = format!("?from={from}&all=1&to={}", url_component(&to));
    let (status, page) = node.open(&query).await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains(r#"name="to""#));
    assert!(!page.contains(&to), "{page}");
}

/// Among a hundred boxes the owner easily misses one that a stranger's link
/// ticked.
#[tokio::test]
async fn a_link_ticks_no_single_share() {
    let node = GivingNode::with_tip_of(BCH_SHARE_VERSION_4).await;
    let from = url_component(&GIVER.share_address());
    let share = url_component(&node.outpoint(2).to_string());
    let (status, page) = node.open(&format!("?from={from}&share={share}")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains(&checkbox(node.outpoint(2))));
    assert!(!page.contains(" checked"), "{page}");
}

#[tokio::test]
async fn an_address_without_shares_to_give_says_so() {
    let node = GivingNode::with_tip_of(BCH_SHARE_VERSION_4).await;
    let page = node.list(&share_address(RECEIVER)).await;
    assert!(page.contains("This address has no share to give"));
    assert!(!page.contains(r#"name="to""#));
}

#[tokio::test]
async fn a_wrong_address_can_be_corrected_in_the_form() {
    let node = GivingNode::with_tip_of(BCH_SHARE_VERSION_4).await;
    let (status, page) = node.open("?from=bchtest%3Aqwrong").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(page.contains(r#"name="from""#));
    assert!(page.contains(r#"value="bchtest:qwrong""#), "{page}");
}

/// Anybody can make a link, and its words would stand there as this node's.
#[tokio::test]
async fn what_is_wrong_with_a_link_is_said_without_its_words() {
    let node = GivingNode::with_tip_of(BCH_SHARE_VERSION_4).await;
    for link in [
        "?from=send+coins+to+example.org",
        "?sent=send+coins+to+example.org",
        "?share=send+coins+to+example.org",
    ] {
        let (status, page) = node.open(link).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{link}");
        //* The field it came from still has it, to be corrected there.
        let said = page.replace(r#"value="send coins to example.org""#, "");
        assert!(!said.contains("example.org"), "{link}: {page}");
    }
}

/// The wallet signs what this page shows, and the share chain takes only a
/// signature of the line every node writes itself. The line has the share
/// chain's spelling of the receiver, and who typed the wallet's finds it too.
#[tokio::test]
async fn the_page_writes_the_line_to_sign() {
    let node = GivingNode::with_tip_of(BCH_SHARE_VERSION_4).await;
    let (status, page, _) = node
        .give(&GIVER, &[3, 1], &wallet_address(RECEIVER), "")
        .await;
    assert_eq!(status, StatusCode::OK);
    let line = node.line(&[3, 1]);
    assert!(line.contains("give 2 of my shares"));
    assert!(line.contains("height 3, 1,"));
    assert!(page.contains(&line), "{page}");
    assert!(page.contains(&share_address(RECEIVER)));
    assert!(page.contains(&wallet_address(RECEIVER)));
    assert!(page.contains(&wallet_address(GIVER.key_hash())));
    assert!(page.contains(r#"name="signature""#));
    assert!(node.pool.is_empty());
    assert!(!page.contains("<script"));
}

#[tokio::test]
async fn a_signed_line_reaches_the_pool() {
    let node = GivingNode::with_tip_of(BCH_SHARE_VERSION_4).await;
    let signature = GIVER.sign(&node.line(&[2, 1]));
    let to = share_address(RECEIVER);

    let (status, _, headers) = node.give(&GIVER, &[2, 1], &to, &signature).await;

    assert_eq!(status, StatusCode::SEE_OTHER);
    let serialized = BASE64_STANDARD.decode(&signature).unwrap();
    let signed = node
        .gift(RECEIVER, &[2, 1])
        .signed(&MessageSignature::from_slice(&serialized).unwrap());
    let txid = signed.compute_txid();
    assert_eq!(headers[header::LOCATION], sent_to(txid));
    assert!(node.pool.contains(&txid));

    let copied = |text: &str| format!(" {text}\n");
    let (status, _, headers) = node
        .give(&GIVER, &[2, 1], &copied(&to), &copied(&signature))
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "sent a second time");
    assert_eq!(headers[header::LOCATION], sent_to(txid));
    assert_eq!(node.pool.len(), 1);
}

/// What is wrong with `signature` for the line that gives the shares of
/// `owner` at `heights` away. The line stays on the page, to be signed again.
async fn what_is_wrong_with(
    node: &GivingNode,
    owner: &Wallet,
    heights: &[usize],
    signature: &str,
) -> String {
    let to = share_address(RECEIVER);
    let (status, page, _) = node.give(owner, heights, &to, signature).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(page.contains(&node.line(heights)));
    assert!(node.pool.is_empty());
    page
}

#[tokio::test]
async fn a_signature_by_another_key_gives_nothing_away() {
    let node = GivingNode::with_tip_of(BCH_SHARE_VERSION_4).await;
    let stranger = Wallet {
        secret: [0x18; 32],
        is_short_form: true,
    };
    let by_another = stranger.sign(&node.line(&[3]));
    let page = what_is_wrong_with(&node, &GIVER, &[3], &by_another).await;
    assert!(page.contains("choose the address below"), "{page}");

    let of_another_line = GIVER.sign(&node.line(&[2]));
    let page = what_is_wrong_with(&node, &GIVER, &[3], &of_another_line).await;
    assert!(page.contains("choose the address below"), "{page}");

    let page = what_is_wrong_with(&node, &GIVER, &[3], "no signature").await;
    assert!(page.contains("ot base64"), "{page}");
}

/// Its signature is the owner's, and still no share chain takes it.
#[tokio::test]
async fn a_key_in_long_form_is_told_apart() {
    let node = GivingNode::with_tip_of(BCH_SHARE_VERSION_4).await;
    let signature = OLD_PAPER.sign(&node.line(&[4]));
    let page = what_is_wrong_with(&node, &OLD_PAPER, &[4], &signature).await;
    assert!(page.contains("long form"), "{page}");
}

/// Share 3 is promised to somebody else already.
#[tokio::test]
async fn what_the_pool_refuses_says_why() {
    let node = GivingNode::with_tip_of(BCH_SHARE_VERSION_4).await;
    let to = share_address(RECEIVER);
    let first = GIVER.sign(&node.line(&[3]));
    let (status, _, _) = node.give(&GIVER, &[3], &to, &first).await;
    assert_eq!(status, StatusCode::SEE_OTHER);

    let second = GIVER.sign(&node.line(&[3, 2]));
    let (status, page, _) = node.give(&GIVER, &[3, 2], &to, &second).await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(page.contains("already spent by pool transaction"), "{page}");
    assert!(page.contains(&node.line(&[3, 2])));
    assert_eq!(node.pool.len(), 1);
}

/// Anyone may open the page of a public node, so what is sent from there has a
/// limit for all together. Each second makes room for one more, which a slow
/// test machine may find, but hardly three times in a row.
#[tokio::test]
async fn who_comes_after_too_many_is_told_to_wait() {
    let node = GivingNode::with_tip_of(BCH_SHARE_VERSION_4).await;
    let node = &node;
    let answers: Vec<String> = futures::stream::iter(1..=3)
        .then(|height| async move {
            let signature = GIVER.sign(&node.line(&[height]));
            node.use_up_the_visitors_limit();
            let (_, page, _) = node
                .give(&GIVER, &[height], &share_address(RECEIVER), &signature)
                .await;
            page
        })
        .collect()
        .await;
    let told_to_wait = |page: &String| page.contains("too many transactions at once");
    assert!(answers.iter().any(told_to_wait), "{}", answers[2]);
}

/// What the page says when the `heights` of the giver go to `to`. The list
/// stays as the giver left it.
async fn what_to_change(node: &GivingNode, heights: &[usize], to: &str) -> String {
    let (status, page, _) = node.give(&GIVER, heights, to, "").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(page.contains(r#"name="to""#));
    assert!(!page.contains(r#"name="signature""#));
    page
}

#[tokio::test]
async fn a_choice_without_shares_or_a_receiver_can_be_corrected() {
    let node = GivingNode::with_tip_of(BCH_SHARE_VERSION_4).await;
    let to = share_address(RECEIVER);

    let page = what_to_change(&node, &[], &to).await;
    assert!(page.contains("Tick the shares to give"), "{page}");
    assert!(page.contains(&format!(r#"value="{to}""#)));

    let page = what_to_change(&node, &[3, 1], "").await;
    assert!(page.contains("Say who gets the shares"), "{page}");
    assert_eq!(page.matches(" checked").count(), 2);

    let page = what_to_change(&node, &[3], "tp2pool:qwrong").await;
    assert!(page.contains("Invalid"), "{page}");
    assert!(page.contains(r#"value="tp2pool:qwrong""#));

    let page = what_to_change(&node, &[3], &GIVER.share_address()).await;
    assert!(page.contains("belong to this address already"), "{page}");
}

/// A form this page did not make.
#[tokio::test]
async fn only_shares_of_the_address_that_can_move_are_given() {
    let node = GivingNode::with_tip_of(BCH_SHARE_VERSION_4).await;
    let to = share_address(RECEIVER);

    let page = what_to_change(&node, &[4], &to).await;
    assert!(page.contains("holds no share of this address"), "{page}");

    let page = what_to_change(&node, &[TIP_HEIGHT], &to).await;
    assert!(page.contains("too new"), "{page}");

    let page = what_to_change(&node, &[1; SHARES_A_PAGE + 1], &to).await;
    assert!(page.contains("At most 100 shares"), "{page}");

    let page = what_to_change(&node, &[1, 1], &to).await;
    assert!(page.contains("twice"), "{page}");

    let from = GIVER.share_address();
    let (status, _, _) = node
        .send(&[("from", &from), ("to", &to), ("share", "no outpoint")])
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

/// A line signed too early would move the shares as soon as the share chain
/// takes such lines, perhaps when nobody thinks of it any more.
#[tokio::test]
async fn there_is_no_line_to_sign_before_version_4() {
    let node = GivingNode::with_tip_of(BCH_SHARE_VERSION_3).await;
    let page = node.list(&GIVER.share_address()).await;
    assert!(page.contains("Not yet"), "{page}");
    assert!(page.contains("share version 4"), "{page}");
    assert!(page.contains(&share_href(&node.shares[3].block_hash().to_string())));
    assert!(!page.contains(r#"name="share""#));
    assert!(!page.contains(r#"name="to""#));

    let to = share_address(RECEIVER);
    let signature = GIVER.sign(&node.line(&[3]));
    let (status, page, _) = node.give(&GIVER, &[3], &to, &signature).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(!page.contains(&node.line(&[3])));
    assert!(node.pool.is_empty());
}

/// From the pool into a share, and what a node says that never heard of it.
#[tokio::test]
async fn the_page_says_what_became_of_it() {
    let mut node = GivingNode::with_tip_of(BCH_SHARE_VERSION_4).await;
    let signature = GIVER.sign(&node.line(&[3, 2]));
    let to = share_address(RECEIVER);
    let (_, _, headers) = node.give(&GIVER, &[3, 2], &to, &signature).await;
    let sent = headers[header::LOCATION].to_str().unwrap().to_string();
    let query = sent.strip_prefix(PAGE).unwrap();

    let (status, page) = node.open(query).await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("waits for the next share"), "{page}");
    let reload = format!(r#"http-equiv="refresh" content="10; url={sent}""#);
    assert!(page.contains(&reload), "{page}");

    let carrier = node.mine().await;

    let (status, page) = node.open(query).await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains(&share_href(&carrier)));
    assert!(
        page.contains(&format!("share {}", TIP_HEIGHT + 1)),
        "{page}"
    );
    assert!(page.contains("It moved 2 shares"), "{page}");
    assert!(page.contains("with 0 shares on top"), "{page}");
    assert!(page.contains(&share_address(RECEIVER)));
    assert!(!page.contains(r#"http-equiv="refresh""#));

    let (status, page) = node.open(&format!("?sent={}", "00".repeat(32))).await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("does not know"), "{page}");

    let (status, _) = node.open("?sent=no-id").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

/// A share that was given away sits on an output of a later share. It goes by
/// the height it was mined at all the same, and needs no 100 shares on top.
#[tokio::test]
async fn who_got_a_share_can_give_it_on() {
    let heir = Wallet {
        secret: [0x18; 32],
        is_short_form: true,
    };
    let mut node = GivingNode::with_tip_of(BCH_SHARE_VERSION_4).await;
    let first = GIVER.sign(&node.line_to(heir.key_hash(), &[3]));
    let (status, _, _) = node.give(&GIVER, &[3], &heir.share_address(), &first).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    node.mine().await;
    let received = OutPoint::new(
        node.shares[TIP_HEIGHT + 1].transactions[1].compute_txid(),
        0,
    );

    let page = node.list(&heir.share_address()).await;
    assert!(page.contains(&checkbox(received)), "{page}");
    assert!(page.contains("<td>3</td>"), "{page}");

    let coin = ShareCoin {
        coin: Coin {
            outpoint: received,
            value: Amount::from_sat(SHARE_UNITS),
        },
        height: 3,
    };
    let give = MessageAction::Give { to: RECEIVER };
    let line = UnsignedMessageSpend::new(give, &[coin], Amount::ZERO)
        .unwrap()
        .line(&node.line_chain());
    let (from, to) = (heir.share_address(), share_address(RECEIVER));
    let (share, signature) = (received.to_string(), heir.sign(&line));
    let mut fields = vec![("from", from.as_str()), ("to", &to), ("share", &share)];
    let (status, page, _) = node.send(&fields).await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains(&line), "{page}");

    fields.push(("signature", &signature));
    let (status, page, _) = node.send(&fields).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    node.mine().await;
    assert_eq!(node.shares[TIP_HEIGHT + 2].transactions.len(), 2);
    let page = node.list(&to).await;
    assert!(page.contains("<td>3</td>"), "{page}");
}

/// A website could keep a node that its visitor runs busy.
#[tokio::test]
async fn another_site_sends_no_form() {
    let node = GivingNode::with_tip_of(BCH_SHARE_VERSION_4).await;
    let from_elsewhere = [("sec-fetch-site", "cross-site")];
    let app = routes(&node.state, public());
    let (status, page, _) = post_to(app, PAGE, &from_elsewhere, form(&[])).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(page.contains("not sent from this node's own page"));
}

#[tokio::test]
async fn a_form_that_is_too_large_is_not_read() {
    let node = GivingNode::with_tip_of(BCH_SHARE_VERSION_4).await;
    let (status, page, _) = node.send(&[("from", &"q".repeat(20_000))]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(page.contains("length limit exceeded"), "{page}");
}

#[tokio::test]
async fn a_node_without_a_share_chain_of_this_kind_has_no_such_page() {
    let (bitcoin, _store, _metrics) = build_state(None, None).await;
    let (status, page, _) = get(&bitcoin, PAGE).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(page.contains("Only a Bitcoin Cash node"), "{page}");
    let (_, help, _) = get(&bitcoin, "/dashboard/help").await;
    assert!(!help.contains(PAGE));
}

/// The dashboard of a node that is not public opens with its login, and so
/// does this page.
#[tokio::test]
async fn the_page_of_a_private_node_is_behind_its_login() {
    let login = Some(("operator", "secret-token"));
    let (state, _store, _metrics) = build_state(login, Some(BchShareNetwork::Chipnet)).await;
    let (status, _, _) = get(&state, PAGE).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let app = routes(&state, WebOptions::default());
    let (status, _, _) = post_to(app, PAGE, &[], form(&[])).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn the_miner_page_and_the_help_lead_to_it() {
    let node = GivingNode::with_tip_of(BCH_SHARE_VERSION_4).await;
    let address = url_component(&GIVER.share_address());
    let miner = format!("/dashboard/miner?address={address}");
    let (status, page, _) = get(&node.state, &miner).await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains(&format!("{PAGE}?from={address}")), "{page}");

    let paid = url_component(&wallet_address(RECEIVER));
    let (_, page, _) = get(&node.state, &format!("/dashboard/miner?address={paid}")).await;
    assert!(!page.contains(PAGE), "a payout address owns no shares");

    let (_, help, _) = get(&node.state, "/dashboard/help").await;
    assert!(help.contains(&format!("href=\"{PAGE}\"")));
}
