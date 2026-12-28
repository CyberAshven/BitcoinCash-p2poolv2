// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The loop around the note book, with the swarm and the service played by
//! the tests.

use super::*;
use crate::out_of_band::bar::Route;
use crate::out_of_band::service::{Fate, OutOfBandCmd, Placed};
use crate::out_of_band::shelf::Chunk;
use crate::out_of_band::test_support::{coin, notes_network, tx_with};
use crate::shares::chain::chain_store_handle::ConfirmedHeaderResult;
use crate::store::writer::StoreError;
use crate::test_utils::TestShareBlockBuilder;
use bitcoin::consensus::encode::serialize;
use bitcoin::hashes::Hash;
use bitcoin::{BlockHash, NetworkKind, PrivateKey, ScriptBuf, Txid};
use p2poolv2_wallet::share_owner::ShareOwner;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::task::JoinHandle;

fn ceiling() -> CompactTarget {
    CompactTarget::from_consensus(0x1d00_ffff)
}

fn key(seed: u8) -> TradeKey {
    TradeKey::new(PrivateKey::from_slice(&[seed; 32], NetworkKind::Test).unwrap())
}

fn network(signer: u8) -> (NotesNetwork, News, mpsc::Receiver<OutOfBandCmd>) {
    notes_network(Some(key(signer)))
}

/// The next message `requests` has, before a peer is asked again.
async fn next<T>(requests: &mut mpsc::Receiver<T>) -> T {
    tokio::time::timeout(Duration::from_secs(5), requests.recv())
        .await
        .expect("nothing came")
        .expect("it stopped")
}

/// The next thing `told` has.
async fn next_of<T>(told: &mut mpsc::UnboundedReceiver<T>) -> T {
    tokio::time::timeout(Duration::from_secs(5), told.recv())
        .await
        .expect("nothing came")
        .expect("it stopped")
}

/// A node whose notes task runs, with the tip and the week's work known.
struct Node {
    peer: PeerId,
    handle: NotesHandle,
    swarm: mpsc::Receiver<SwarmSend<()>>,
    commands: mpsc::Receiver<OutOfBandCmd>,
    news: News,
    _work: watch::Sender<ShareWork>,
    task: JoinHandle<()>,
}

impl Node {
    /// A node signing with key `signer`. Keys 1 and 2 have done work.
    fn start(signer: u8) -> Self {
        let (network, news, commands) = network(signer);
        news.tip.send_replace(Some(Tip {
            next_height: 1_000,
            reward: 312_500_000,
            interval: Duration::from_secs(60),
            largest_payload: 31_998_919,
            commits: Vec::new(),
        }));
        let (swarm, swarm_rx) = mpsc::channel(64);
        let (work, work_rx) = watch::channel(ShareWork::new(ceiling()));
        work.send_replace(ShareWork::of([
            (key(1).pubkey_hash(), 10),
            (key(2).pubkey_hash(), 10),
        ]));
        Self {
            peer: PeerId::random(),
            handle: network.handle,
            swarm: swarm_rx,
            commands,
            news,
            _work: work,
            task: tokio::spawn(network.task.trade(swarm, work_rx)),
        }
    }

    /// The next message the task sends, and to whom.
    async fn sends(&mut self) -> (PeerId, OutOfBandMessage) {
        match next(&mut self.swarm).await {
            SwarmSend::RequestConnected(peer, Message::OutOfBand(message)) => (peer, message),
            other => panic!("{other:?}"),
        }
    }

    /// The service finds the next payload it is given good, at `fee`.
    /// Returns how it was given.
    async fn service_accepts(&mut self, fee: u64) -> (Payload, Route, Option<u64>) {
        let OutOfBandCmd::Submit {
            payload,
            route,
            claim,
            reply,
            ..
        } = next(&mut self.commands).await
        else {
            panic!("expected a submission");
        };
        assert!(reply.is_none());
        let accepted = Accepted {
            id: payload.id(),
            txids: payload.txids().to_vec(),
            size: payload.size(),
            fee,
            bar: 0,
            pool_bar: 0,
            check_ms: 1,
            placed: Placed::Held,
        };
        self.news
            .settled
            .send(Settled {
                id: payload.id(),
                fate: Fate::Accepted(accepted),
            })
            .unwrap();
        (payload, route, claim.map(|claim| claim.fee))
    }
}

/// What a request to `node` from `peer` is answered with.
fn answered(node: &Node, peer: PeerId, request: OutOfBandMessage) -> OutOfBandMessage {
    match node.handle.answer(peer, request) {
        Message::OutOfBand(answer) => answer,
        other => panic!("{other:?}"),
    }
}

fn raw_transaction() -> Vec<u8> {
    serialize(&tx_with(
        &[coin(1, 0)],
        &ScriptBuf::new(),
        &[1_000],
        300_000,
    ))
}

/// The operator of one node submits a payload of two chunks. The other node
/// hears of it, fetches it, has it checked and offers it on.
#[tokio::test(start_paused = true)]
async fn a_payload_goes_from_one_node_to_the_next() {
    const FEE: u64 = 5_000_000;
    let (mut first, mut second) = (Node::start(1), Node::start(2));
    first.handle.peer_joined(second.peer, true);
    second.handle.peer_joined(first.peer, false);
    // Both ask for what the other has: nothing yet.
    let peers = (first.peer, second.peer);
    for (node, other) in [(&mut first, peers.1), (&mut second, peers.0)] {
        assert_eq!(node.sends().await, (other, OutOfBandMessage::GetNotes));
        assert_eq!(
            answered(node, other, OutOfBandMessage::GetNotes),
            OutOfBandMessage::Notes(Vec::new())
        );
    }

    let handle = first.handle.clone();
    let submission =
        tokio::spawn(async move { handle.submit(vec![raw_transaction()], Announce::Fast).await });
    let (payload, route, _) = first.service_accepts(FEE).await;
    assert_eq!(route, Route::Local);
    let submitted = submission.await.unwrap().unwrap();
    assert_eq!(submitted.accepted.fee, FEE);
    assert_eq!(submitted.not_announced, None);

    let (to, told) = first.sends().await;
    assert_eq!(to, second.peer);
    let OutOfBandMessage::Notes(notes) = &told else {
        panic!("{told:?}");
    };
    assert_eq!(notes[0].claim.id, payload.id());
    assert_eq!(notes[0].key_hash(), key(1).pubkey_hash());
    // A peer that asks finds the same note.
    assert_eq!(
        answered(&first, second.peer, OutOfBandMessage::GetNotes),
        told
    );

    assert!(matches!(
        second.handle.answer(first.peer, told.clone()),
        Message::Ack
    ));
    let mut chunks = 0;
    for _ in 0..2 {
        let (to, request) = second.sends().await;
        assert_eq!(to, first.peer);
        let chunk = answered(&first, second.peer, request);
        assert!(matches!(chunk, OutOfBandMessage::Payload(_)), "{chunk:?}");
        second.handle.answered(first.peer, chunk);
        chunks += 1;
    }
    assert_eq!(chunks, 2);
    let (fetched, route, claimed) = second.service_accepts(FEE).await;
    assert_eq!((fetched, route), (payload.clone(), Route::Note));
    assert_eq!(claimed, Some(FEE));
    // The second node serves it under the first one's note.
    let status = second.handle.status().await.unwrap();
    assert_eq!((status.peers, status.live), (1, 1));
    assert_eq!(
        answered(&second, first.peer, OutOfBandMessage::GetNotes),
        told
    );

    // Once mined, it is served no more.
    second
        .news
        .settled
        .send(Settled {
            id: payload.id(),
            fate: Fate::Mined { height: 1_000 },
        })
        .unwrap();
    assert_eq!(second.handle.status().await.unwrap().live, 0);
    assert_eq!(
        answered(
            &second,
            first.peer,
            OutOfBandMessage::GetPayload {
                id: payload.id(),
                offset: 0
            }
        ),
        OutOfBandMessage::NotFound(payload.id())
    );
}

#[tokio::test(start_paused = true)]
async fn the_task_says_what_became_of_a_payload() {
    let mut node = Node::start(1);
    let handle = node.handle.clone();
    let submission =
        tokio::spawn(async move { handle.submit(vec![raw_transaction()], Announce::Fast).await });
    let (payload, ..) = node.service_accepts(5_000_000).await;
    let submitted = submission.await.unwrap();
    assert!(submitted.is_ok(), "{submitted:?}");
    assert_eq!(node.handle.look(payload.id()).await, Some(submitted));
}

#[tokio::test(start_paused = true)]
async fn the_task_knows_nothing_of_a_payload_nobody_sent() {
    let node = Node::start(1);
    let id = Txid::from_byte_array([7; 32]);
    assert_eq!(node.handle.look(id).await, None);
}

/// Requests are answered without the task, and a full queue drops what
/// peers tell instead of holding up the node.
#[tokio::test]
async fn a_busy_task_never_holds_up_an_answer() {
    let (network, _news, _commands) = network(1);
    let peer = PeerId::random();
    let id = Txid::from_byte_array([7; 32]);
    for _ in 0..=MESSAGE_CAPACITY {
        assert!(matches!(
            network
                .handle
                .answer(peer, OutOfBandMessage::Inventory(vec![id])),
            Message::Ack
        ));
    }
    for _ in 0..=ANSWER_CAPACITY {
        network
            .handle
            .answered(peer, OutOfBandMessage::NotFound(id));
    }
    assert_eq!(network.task.messages.len(), MESSAGE_CAPACITY);
    assert_eq!(network.task.answers.len(), ANSWER_CAPACITY);
    assert!(matches!(
        network.handle.answer(peer, OutOfBandMessage::GetNotes),
        Message::OutOfBand(OutOfBandMessage::Notes(notes)) if notes.is_empty()
    ));
}

/// A request that carries an answer is not taken for one this node waits
/// for.
#[tokio::test]
async fn an_answer_sent_as_a_request_is_not_passed_on() {
    let (network, _news, _commands) = network(1);
    let id = Txid::from_byte_array([7; 32]);
    let chunk = Chunk {
        id,
        size: 100,
        offset: 0,
        bytes: vec![0; 100],
    };
    for message in [
        OutOfBandMessage::Payload(chunk),
        OutOfBandMessage::NotFound(id),
    ] {
        assert!(matches!(
            network.handle.answer(PeerId::random(), message),
            Message::Ack
        ));
    }
    assert_eq!(network.task.messages.len(), 0);
    assert_eq!(network.task.answers.len(), 0);
}

#[tokio::test(start_paused = true)]
async fn the_status_follows_peers_and_names_the_key() {
    let node = Node::start(1);
    let peers = [PeerId::random(), PeerId::random()];
    for peer in peers {
        node.handle.peer_joined(peer, false);
    }
    assert_eq!(node.handle.status().await.unwrap().peers, 2);
    node.handle.peer_left(peers[0]);
    let status = node.handle.status().await.unwrap();
    assert_eq!(status.peers, 1);
    assert_eq!(
        status.relayer_key,
        Some(KeyStatus {
            key_hash: hex::encode(key(1).pubkey_hash()),
            worth: 10,
            lost: 0,
            allowance_left: 20,
            paused_seconds: None,
        })
    );
}

/// The task ends with the service, with the node's swarm, and when the
/// service takes no more payloads. A submission then has an answer.
#[tokio::test(start_paused = true)]
async fn the_task_ends_with_the_service_or_the_node() {
    async fn assert_ended(task: JoinHandle<()>, handle: NotesHandle) {
        tokio::time::timeout(2 * TICK, task)
            .await
            .expect("it still runs")
            .unwrap();
        assert_eq!(handle.status().await, None);
        assert_eq!(
            handle.submit(vec![raw_transaction()], Announce::Fast).await,
            Err(Refused::stopped())
        );
        let id = Txid::from_byte_array([7; 32]);
        assert_eq!(handle.look(id).await, Some(Err(Refused::stopped())));
    }
    let Node {
        news, task, handle, ..
    } = Node::start(1);
    drop(news);
    assert_ended(task, handle).await;

    let node = Node::start(1);
    let (task, handle) = (node.task, node.handle);
    drop(node.swarm);
    assert_ended(task, handle).await;

    let node = Node::start(1);
    let (task, handle) = (node.task, node.handle);
    drop(node.commands);
    assert_eq!(
        handle.submit(vec![raw_transaction()], Announce::Fast).await,
        Err(Refused::stopped())
    );
    assert_ended(task, handle).await;
    drop(node.news);
}

/// A share chain 101 shares deep whose first share is key 1's, current once
/// `is_current` says so.
fn chain(is_current: Arc<AtomicBool>) -> ChainStoreHandle {
    let mut chain = ChainStoreHandle::default();
    let current = Arc::clone(&is_current);
    chain
        .expect_is_current()
        .returning(move || current.load(Ordering::Relaxed));
    chain
        .expect_clone()
        .returning(move || self::chain(Arc::clone(&is_current)));
    chain.expect_get_tip_height().returning(|| Ok(Some(101)));
    chain
        .expect_get_confirmed_at_height()
        .returning(|_| Ok(BlockHash::from_byte_array([1; 32])));
    chain
        .expect_get_confirmed_headers_in_range()
        .returning(|from, to| {
            Ok((from..=to)
                .map(|height| ConfirmedHeaderResult {
                    height,
                    blockhash: BlockHash::from_byte_array([height as u8; 32]),
                    header: TestShareBlockBuilder::new()
                        .share_owner(ShareOwner::CashP2pkh(key(1).pubkey_hash()))
                        .build()
                        .header,
                })
                .collect())
        });
    chain
}

/// Peers are asked for their notes only once the share chain is current and
/// its work counted: until then this node cannot tell who may announce.
#[tokio::test(start_paused = true)]
async fn the_work_is_counted_once_the_share_chain_is_current() {
    let (network, news, _commands) = network(1);
    let is_current = Arc::new(AtomicBool::new(false));
    let (swarm, mut swarm_rx) = mpsc::channel::<SwarmSend<()>>(64);
    let handle = network.handle;
    let own_peer = PeerId::random();
    tokio::spawn(
        network
            .task
            .run(swarm, chain(Arc::clone(&is_current)), own_peer),
    );
    news.tip.send_replace(Some(Tip {
        next_height: 1_000,
        reward: 312_500_000,
        interval: Duration::from_secs(60),
        largest_payload: 31_998_919,
        commits: Vec::new(),
    }));
    let peer = PeerId::random();
    handle.peer_joined(peer, false);
    tokio::time::sleep(2 * WORK_EVERY).await;
    assert!(swarm_rx.try_recv().is_err());
    assert_eq!(handle.status().await.unwrap().relayer_key.unwrap().worth, 0);

    is_current.store(true, Ordering::Relaxed);
    tokio::time::sleep(2 * WORK_EVERY).await;
    assert!(matches!(
        swarm_rx.try_recv(),
        Ok(SwarmSend::RequestConnected(
            to,
            Message::OutOfBand(OutOfBandMessage::GetNotes)
        )) if to == peer
    ));
    assert_eq!(handle.status().await.unwrap().relayer_key.unwrap().worth, 1);
}

/// The dashboard shows what the pool earned from the store.
#[tokio::test]
async fn what_blocks_mined_is_kept_in_the_store() {
    let (network, news, _commands) = network(1);
    let (kept, mut kept_rx) = mpsc::unbounded_channel();
    let mut chain = ChainStoreHandle::default();
    chain.expect_is_current().return_const(false);
    chain.expect_clone().return_once(move || {
        let mut store = ChainStoreHandle::default();
        store
            .expect_record_mined_payload()
            .returning(move |mined| kept.send(mined).map_err(|_| StoreError::ChannelClosed));
        store
    });
    let (swarm, _swarm_rx) = mpsc::channel::<SwarmSend<()>>(64);
    tokio::spawn(network.task.run(swarm, chain, PeerId::random()));

    let mined = MinedPayload {
        id: Txid::from_byte_array([7; 32]),
        fee: 5_000,
        size: 1_500,
        taken_at: 200,
        mined_at: 201,
        block: BlockHash::from_byte_array([1; 32]),
    };
    news.mined.send(mined.clone()).unwrap();
    assert_eq!(next_of(&mut kept_rx).await, mined);
}
