// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! An out-of-band payload one pool node announces reaches other nodes over
//! the real P2P stack: libp2p, Noise, the request-response codec, the
//! per-peer service and each node's notes task.
//!
//! Every node holds the same share chain, on which the announcing keys found
//! the shares. The test plays the nodes' out-of-band services, which take
//! every payload, so no Bitcoin Cash node is needed.

use crate::common;
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use bitcoin::absolute::LockTime;
use bitcoin::consensus::encode::serialize;
use bitcoin::hashes::Hash;
use bitcoin::hex::DisplayHex;
use bitcoin::script::PushBytesBuf;
use bitcoin::secp256k1::{Message, Secp256k1, SecretKey};
use bitcoin::sign_message::{MessageSignature, signed_msg_hash};
use bitcoin::transaction::Version;
use bitcoin::{
    Amount, BlockHash, CompactTarget, NetworkKind, OutPoint, PrivateKey, ScriptBuf, Sequence,
    Transaction, TxIn, TxOut, Txid, Witness,
};
use p2poolv2_lib::accounting::payout::sharechain_pplns::PplnsWindow;
use p2poolv2_lib::accounting::stats::metrics;
use p2poolv2_lib::address::share_owner::ShareOwner;
use p2poolv2_lib::config::{BitcoinCashNetwork, Chain};
use p2poolv2_lib::monitoring_events::create_monitoring_event_channel;
use p2poolv2_lib::node::actor::NodeHandle;
use p2poolv2_lib::out_of_band::bar::{BarSettings, Route};
use p2poolv2_lib::out_of_band::envelope::{Commit, EnvelopeSettings, Note};
use p2poolv2_lib::out_of_band::note::{Claim, Purpose, SignedClaim};
use p2poolv2_lib::out_of_band::notes::book::NotesSettings;
use p2poolv2_lib::out_of_band::notes::{
    Announce, ErrandState, NotesHandle, NotesNetwork, NotesStatus,
};
use p2poolv2_lib::out_of_band::offer::Offer;
use p2poolv2_lib::out_of_band::payload::Payload;
use p2poolv2_lib::out_of_band::service::{
    Accepted, Fate, News, OutOfBandCmd, OutOfBandHandle, Placed, Quote, Settled, Tip,
};
use p2poolv2_lib::out_of_band::shelf::CHUNK_BYTES;
use p2poolv2_lib::out_of_band::voucher;
use p2poolv2_lib::out_of_band::work::WORK_DEPTH;
use p2poolv2_lib::shares::bch_trade::TradeKey;
use p2poolv2_lib::shares::share_block::ShareBlock;
use p2poolv2_lib::stratum::emission::Emission;
use p2poolv2_lib::stratum::work::notify::NotifyCmd;
use p2poolv2_lib::test_utils::{
    TRADE_BUYER_SECRET_KEY, TRADE_SELLER_SECRET_KEY, TestShareBlockBuilder, confirm_test_block,
    genesis_for_tests, setup_test_chain_store_handle,
};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tempfile::TempDir;
use tokio::sync::mpsc;

/// Shares on the chain: ten of them are deep enough to count as work.
const SHARES: u32 = WORK_DEPTH + 10;

/// How long each step between the nodes may take.
const STEP_TIMEOUT: Duration = Duration::from_secs(20);

/// The payload's fee, well over the bar for its size.
const FEE: u64 = 100_000_000;

/// The height of the next block.
const NEXT_HEIGHT: u32 = 100_000;

fn trade_key(secret: [u8; 32]) -> TradeKey {
    TradeKey::new(PrivateKey::from_slice(&secret, NetworkKind::Test).unwrap())
}

/// A share chain whose shares `keys` found in turn, one every ten seconds,
/// the newest just now: work is counted only on a chain that is up to date.
pub(crate) fn share_chain(keys: &[TradeKey]) -> Vec<ShareBlock> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as u32;
    let mut chain = vec![genesis_for_tests()];
    for height in 1..=SHARES {
        let parent = chain[chain.len() - 1].block_hash();
        let owner = ShareOwner::CashP2pkh(keys[height as usize % keys.len()].pubkey_hash());
        chain.push(
            TestShareBlockBuilder::new()
                .prev_share_blockhash(parent.to_string())
                .share_owner(owner)
                .time(now - (SHARES - height) * 10)
                .build(),
        );
    }
    chain
}

/// A payload of three chunks, two of them full.
fn large_payload() -> Payload {
    let data = PushBytesBuf::try_from(vec![0x6f; 2 * CHUNK_BYTES + 1]).unwrap();
    let transaction = Transaction {
        version: Version::TWO,
        lock_time: LockTime::ZERO,
        input: vec![TxIn {
            previous_output: OutPoint::new(Txid::from_byte_array([1; 32]), 0),
            script_sig: ScriptBuf::new(),
            sequence: Sequence::MAX,
            witness: Witness::new(),
        }],
        output: vec![TxOut {
            value: Amount::ZERO,
            script_pubkey: ScriptBuf::new_op_return(data),
        }],
    };
    Payload::from_transactions(vec![transaction]).unwrap()
}

/// A payload the service was asked to check, and how it came.
type Checked = (Payload, Route, Option<Claim>);

/// Play an out-of-band service that takes every payload it is asked to
/// check, and pass each on to `checked`.
async fn take_every_payload(
    mut commands: mpsc::Receiver<OutOfBandCmd>,
    news: News,
    checked: mpsc::UnboundedSender<Checked>,
) {
    while let Some(command) = commands.recv().await {
        let (payload, route, claim) = match command {
            OutOfBandCmd::Submit {
                payload,
                route,
                claim,
                ..
            } => (payload, route, claim),
            OutOfBandCmd::Quote { payload, reply } => {
                let _ = reply.send(Ok(Quote {
                    id: payload.id(),
                    txids: payload.txids().to_vec(),
                    size: payload.size(),
                    fee: FEE,
                    check_ms: 0,
                    bar: 0,
                    envelope_bar: 0,
                    envelope_burn: 0,
                }));
                continue;
            }
            _ => continue,
        };
        let accepted = Accepted {
            id: payload.id(),
            txids: payload.txids().to_vec(),
            size: payload.size(),
            fee: FEE,
            bar: 0,
            pool_bar: 0,
            check_ms: 0,
            placed: Placed::Held,
        };
        let _ = news.settled.send(Settled {
            id: payload.id(),
            fate: Fate::Accepted(accepted),
        });
        let _ = checked.send((payload, route, claim));
    }
}

/// The notes part of the out-of-band service behind `service`, on `chain`,
/// signing its own notes with `key`, and what the service tells its news to.
/// With a key it also announces for others.
pub(crate) fn notes_network(
    chain: &[ShareBlock],
    service: OutOfBandHandle,
    key: Option<TradeKey>,
) -> (NotesNetwork, News) {
    let settings = NotesSettings {
        genesis: chain[0].block_hash(),
        bar: BarSettings::default(),
        envelope: EnvelopeSettings::default(),
        max_payload_bytes: 2_000_000,
        offer: Offer {
            swaps: key.is_some(),
            price: None,
        },
        network: BitcoinCashNetwork::Regtest,
    };
    let ceiling = CompactTarget::from_consensus(0x1d00_ffff);
    NotesNetwork::new(service, settings, ceiling, key)
}

/// A pool node that trades notes with its peers.
pub(crate) struct PoolNode {
    node: NodeHandle,
    pub(crate) notes: NotesHandle,
    _emissions: mpsc::Sender<Emission>,
    _templates: mpsc::Receiver<NotifyCmd>,
    _dirs: [TempDir; 2],
}

impl PoolNode {
    /// Start a node on `chain` that listens on `port`, dials the nodes on
    /// `dials` and runs `network`, the notes part of its service.
    pub(crate) async fn start(
        port: u16,
        dials: &[u16],
        chain: &[ShareBlock],
        network: NotesNetwork,
    ) -> Self {
        let (chain_store_handle, store_dir) = setup_test_chain_store_handle(true).await;
        chain_store_handle
            .init_or_setup_genesis(chain[0].clone())
            .await
            .unwrap();
        for share in &chain[1..] {
            confirm_test_block(&chain_store_handle, share).await;
        }

        let address = |port: &u16| format!("/ip4/127.0.0.1/tcp/{port}");
        let mut config = common::default_test_config()
            .with_listen_address(address(&port))
            .with_store_path(format!("test_out_of_band_notes_{port}.db"))
            .with_dial_peers(dials.iter().map(address).collect());
        config.network.max_requests_per_second = 100;
        // Message versions are Bitcoin Cash's. No node listens on port 1, so
        // the share chain runs without the headers of a Bitcoin Cash node.
        config.stratum.chain = Chain::BitcoinCash;
        config.stratum.bitcoin_cash_network = Some(BitcoinCashNetwork::Regtest);
        config.bitcoinrpc.url = "http://127.0.0.1:1".to_string();

        let notes = network.handle.clone();
        let stats_dir = tempfile::tempdir().unwrap();
        let metrics = metrics::start_metrics(stats_dir.path().to_str().unwrap().to_string())
            .await
            .unwrap();
        let (emissions, emissions_rx) = mpsc::channel(10);
        let (notify_tx, templates) = mpsc::channel(10);
        let (node, _stopping) = NodeHandle::new(
            config,
            chain_store_handle,
            emissions_rx,
            metrics,
            create_monitoring_event_channel(),
            notify_tx,
            Arc::new(RwLock::new(PplnsWindow::new(bitcoin::Network::Regtest))),
            None,
            None,
            Some(network),
        )
        .await
        .expect("the node did not start");
        Self {
            node,
            notes,
            _emissions: emissions,
            _templates: templates,
            _dirs: [store_dir, stats_dir],
        }
    }

    /// Wait until the notes task reports what `is_met` looks for.
    pub(crate) async fn wait_for(&self, what: &str, is_met: impl Fn(&NotesStatus) -> bool) {
        let mut last = None;
        let met = tokio::time::timeout(STEP_TIMEOUT, async {
            loop {
                let status = self.notes.status().await.expect("the notes task stopped");
                if is_met(&status) {
                    return;
                }
                last = Some(status);
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
        assert!(met.is_ok(), "{what}: the last status was {last:?}");
    }

    /// Wait until the node has a peer to trade notes with, and has counted
    /// the shares of its own key on [`share_chain`].
    pub(crate) async fn wait_until_it_can_announce(&self) {
        self.wait_for("a peer and work of its own", |status| {
            status.peers == 1
                && status
                    .relayer_key
                    .as_ref()
                    .is_some_and(|key| key.worth == 10)
        })
        .await;
    }

    pub(crate) async fn stop(self) {
        self.node.shutdown().await.unwrap();
    }
}

/// A pool node whose out-of-band service the test plays.
struct PlayedNode {
    pool: PoolNode,
    checked: mpsc::UnboundedReceiver<Checked>,
    _news: News,
}

impl PlayedNode {
    /// Start one as [`PoolNode::start`] does, signing its own notes with
    /// `key`, whose newest block holds `commits`.
    async fn start(
        port: u16,
        dials: &[u16],
        chain: &[ShareBlock],
        key: Option<TradeKey>,
        commits: Vec<Commit>,
    ) -> Self {
        let (service, commands) = OutOfBandHandle::new();
        let (network, news) = notes_network(chain, service, key);
        news.tip.send_replace(Some(Tip {
            next_height: NEXT_HEIGHT,
            reward: 312_500_000,
            interval: Duration::from_secs(600),
            largest_payload: 31_998_919,
            commits,
        }));
        let (checked_tx, checked) = mpsc::unbounded_channel();
        tokio::spawn(take_every_payload(commands, news.clone(), checked_tx));
        Self {
            pool: PoolNode::start(port, dials, chain, network).await,
            checked,
            _news: news,
        }
    }

    /// The next payload the service is asked to check.
    async fn next_checked(&mut self) -> Checked {
        tokio::time::timeout(STEP_TIMEOUT, self.checked.recv())
            .await
            .expect("no payload arrived")
            .expect("the service stopped")
    }
}

/// Announce a payload on one node, see it reach the node connected to it,
/// stop the first, and see a node that joins later get it from the second.
/// Returns how the second and the third node's services got it.
async fn announce_to_two_nodes(
    ports: [u16; 3],
    announce: Announce,
    commits: Vec<Commit>,
) -> [(Route, Option<Claim>); 2] {
    let key = trade_key(TRADE_SELLER_SECRET_KEY);
    let chain = share_chain(std::slice::from_ref(&key));
    let payload = large_payload();
    let raw: Vec<Vec<u8>> = payload.transactions().iter().map(serialize).collect();

    let mut first = PlayedNode::start(ports[0], &[], &chain, Some(key), commits.clone()).await;
    let mut second = PlayedNode::start(ports[1], &ports[..1], &chain, None, commits.clone()).await;
    first.pool.wait_until_it_can_announce().await;

    let submitted = first.pool.notes.submit(raw, announce).await.unwrap();
    assert_eq!(submitted.accepted.id, payload.id());
    assert_eq!(submitted.not_announced, None);
    assert_eq!(first.next_checked().await.0, payload);

    let (received, route, claim) = second.next_checked().await;
    assert_eq!(received, payload);
    second
        .pool
        .wait_for("the payload offered on", |status| status.live == 1)
        .await;
    first.pool.stop().await;
    second
        .pool
        .wait_for("the first node gone", |status| status.peers == 0)
        .await;

    let mut third = PlayedNode::start(ports[2], &ports[1..2], &chain, None, commits).await;
    let (passed_on, route_on, claim_on) = third.next_checked().await;
    assert_eq!(passed_on, payload);
    second.pool.stop().await;
    third.pool.stop().await;
    [(route, claim), (route_on, claim_on)]
}

#[test_log::test(tokio::test)]
async fn test_a_note_brings_its_payload_from_node_to_node() {
    let payload = large_payload();
    let reached = announce_to_two_nodes([7901, 7902, 7903], Announce::Fast, Vec::new()).await;
    for (route, claim) in reached {
        assert_eq!(route, Route::Note);
        let claim = claim.expect("the note's claim comes with its payload");
        assert_eq!(claim.id, payload.id());
        assert_eq!(claim.fee, FEE);
        assert_eq!(u64::from(claim.size), payload.size());
        assert!(claim.expiry > NEXT_HEIGHT);
    }
}

/// A note signed in the miner's wallet travels between nodes, with no wallet
/// key on either node.
#[test_log::test(tokio::test)]
async fn test_a_wallet_signed_note_brings_its_payload_from_node_to_node() {
    let ports = [7921, 7922, 7923];
    let secret = SecretKey::from_slice(&TRADE_SELLER_SECRET_KEY).unwrap();
    let wallet = trade_key(TRADE_SELLER_SECRET_KEY);
    let chain = share_chain(std::slice::from_ref(&wallet));
    let payload = large_payload();
    let raw: Vec<Vec<u8>> = payload.transactions().iter().map(serialize).collect();
    let claim = Claim {
        id: payload.id(),
        fee: FEE,
        size: u32::try_from(payload.size()).unwrap(),
        expiry: NEXT_HEIGHT + 900,
    };
    let line = voucher::ticket_text(
        BitcoinCashNetwork::Regtest,
        chain[0].block_hash(),
        Purpose::Note,
        &claim,
    );
    let digest = signed_msg_hash(&line);
    let message = Message::from_digest(digest.to_byte_array());
    let signature = Secp256k1::new().sign_ecdsa_recoverable(&message, &secret);
    let signature = BASE64_STANDARD.encode(MessageSignature::new(signature, true).serialize());
    let note = SignedClaim::wallet(
        claim,
        Purpose::Note,
        &signature,
        BitcoinCashNetwork::Regtest,
        chain[0].block_hash(),
    )
    .unwrap();

    let mut first = PlayedNode::start(ports[0], &[], &chain, None, Vec::new()).await;
    let mut second = PlayedNode::start(ports[1], &ports[..1], &chain, None, Vec::new()).await;
    first
        .pool
        .wait_for("the week's work counted", |status| {
            status.peers == 1 && status.work_counted && status.next_height == NEXT_HEIGHT
        })
        .await;
    let submitted = first
        .pool
        .notes
        .submit(raw, Announce::With(note))
        .await
        .unwrap();
    assert_eq!(submitted.accepted.id, payload.id());
    assert_eq!(submitted.not_announced, None);
    assert_eq!(first.next_checked().await.0, payload);
    let (received, route, received_claim) = second.next_checked().await;
    assert_eq!(received, payload);
    assert_eq!(route, Route::Note);
    assert_eq!(received_claim.unwrap().fee, FEE);
    second
        .pool
        .wait_for("the wallet's payload offered on", |status| status.live == 1)
        .await;
    first.pool.stop().await;
    second
        .pool
        .wait_for("the first node gone", |status| status.peers == 0)
        .await;
    let mut third = PlayedNode::start(ports[2], &ports[1..2], &chain, None, Vec::new()).await;
    let (passed_on, route_on, _) = third.next_checked().await;
    assert_eq!(passed_on, payload);
    assert_eq!(route_on, Route::Note);
    second.pool.stop().await;
    third.pool.stop().await;
}

#[test_log::test(tokio::test)]
async fn test_an_envelopes_bytes_travel_from_node_to_node() {
    let payload = large_payload();
    let commit = Commit {
        note: Note {
            id: payload.id(),
            size: u32::try_from(payload.size()).unwrap(),
            expiry: NEXT_HEIGHT + 10,
        },
        burned: 1_000_000,
        block: BlockHash::from_byte_array([2; 32]),
        height: NEXT_HEIGHT - 1,
    };
    let reached = announce_to_two_nodes([7904, 7905, 7906], Announce::Envelope, vec![commit]).await;
    assert_eq!(reached, [(Route::Envelope, None), (Route::Envelope, None)]);
}

/// A payload sent out privately is lent to the one node that announces for
/// others, and comes back to its sender, and to a node behind the relayer,
/// with the relayer's note.
#[test_log::test(tokio::test)]
async fn test_another_node_announces_a_private_payload() {
    let ports = [7909, 7910, 7911];
    let key = || trade_key(TRADE_SELLER_SECRET_KEY);
    let relayer_key = || trade_key(TRADE_BUYER_SECRET_KEY);
    let chain = share_chain(&[key(), relayer_key()]);
    let payload = large_payload();
    let raw: Vec<Vec<u8>> = payload.transactions().iter().map(serialize).collect();

    let mut sender = PlayedNode::start(ports[0], &[], &chain, Some(key()), Vec::new()).await;
    let key_of_relayer = Some(relayer_key());
    let mut relayer =
        PlayedNode::start(ports[1], &ports[..1], &chain, key_of_relayer, Vec::new()).await;
    let mut watcher = PlayedNode::start(ports[2], &ports[1..2], &chain, None, Vec::new()).await;
    sender
        .pool
        .wait_for("a node that announces for others", |status| {
            status.relayers.len() == 1
                && status.relayer_key.as_ref().is_some_and(|key| key.worth > 0)
        })
        .await;
    relayer
        .pool
        .wait_for("both peers and work of its own", |status| {
            status.peers == 2 && status.relayer_key.as_ref().is_some_and(|key| key.worth > 0)
        })
        .await;

    let submitted = sender.pool.notes.submit(raw, Announce::Private).await;
    let submitted = submitted.unwrap();
    assert_eq!(submitted.accepted.placed, Placed::WithRelayer);
    assert_eq!(submitted.not_announced, None);
    for node in [&mut relayer, &mut sender, &mut watcher] {
        let (received, route, claim) = node.next_checked().await;
        assert_eq!(received, payload);
        assert_eq!((route, claim.unwrap().fee), (Route::Note, FEE));
    }
    sender
        .pool
        .wait_for("its payload announced by the relayer", |status| {
            let [errand] = &status.sent_through_relayers[..] else {
                return false;
            };
            matches!(errand.state, ErrandState::Announced { .. })
                && errand.told == [relayer_key().pubkey_hash().to_lower_hex_string()]
        })
        .await;
    for node in [sender, relayer, watcher] {
        node.pool.stop().await;
    }
}
