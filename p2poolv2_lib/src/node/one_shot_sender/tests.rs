// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;
use crate::node::nostr_seeds::tests::spawn_relay;
use crate::node::nostr_seeds::{
    MIN_POW_BITS, announcement_tag, nostr_keys, publish, sign_announcement, unix_now,
};
use crate::out_of_band::note::Purpose;
use crate::out_of_band::offer::Offer;
use crate::out_of_band::shelf::CHUNK_BYTES;
use crate::out_of_band::test_support::signing_key;
use crate::test_utils::TestSocksProxy;
use bitcoin::hashes::Hash;
use request_response::{Event, Message as Exchange};
use std::net::SocketAddr;

/// Long enough for a loaded machine, short enough to fail a hung test.
const PATIENT: Patience = Patience {
    greeting: Duration::from_secs(20),
    request: Duration::from_secs(20),
    announce: Duration::from_secs(20),
    reminder: Duration::from_secs(20),
    delivery: Duration::from_secs(60),
};

/// What came to a [`PoolNode`], in order.
#[derive(Debug, PartialEq)]
enum Seen {
    Came(PeerId),
    Told(OutOfBandMessage),
    /// Every byte of the payload.
    Fetched(Vec<u8>),
    Left,
}

/// What a [`PoolNode`] does.
#[derive(Debug, Clone, Default)]
struct Manners {
    /// The message version it says it speaks.
    version: u32,
    /// Whether it fetches each payload it is told of.
    asks: bool,
    /// What it says once it has one.
    then: Option<OutOfBandMessage>,
    /// What it says as soon as it is reached.
    first: Option<OutOfBandMessage>,
}

/// A pool node reduced to what a visit needs of it.
struct PoolNode {
    peer: PeerId,
    address: SocketAddr,
    seen: mpsc::UnboundedReceiver<Seen>,
}

impl PoolNode {
    /// A node that says it speaks `version` and, when it `asks`, fetches
    /// each payload it is told of.
    async fn start(version: u32, asks: bool) -> Self {
        Self::with(|_| Manners {
            version,
            asks,
            ..Manners::default()
        })
        .await
    }

    /// A node with the manners `of` gives the peer id it has.
    async fn with(of: impl Fn(&PeerId) -> Manners) -> Self {
        let mut swarm = route(None).swarm(&PATIENT).unwrap();
        let peer = *swarm.local_peer_id();
        let manners = of(&peer);
        swarm
            .listen_on("/ip4/127.0.0.1/tcp/0".parse().unwrap())
            .unwrap();
        let address = loop {
            if let SwarmEvent::NewListenAddr { address, .. } = swarm.select_next_some().await {
                let port = address.to_string().rsplit('/').next().unwrap().to_string();
                break format!("127.0.0.1:{port}").parse().unwrap();
            }
        };
        let (tell, seen) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            loop {
                Self::step(&mut swarm, &manners, &tell).await;
            }
        });
        Self {
            peer,
            address,
            seen,
        }
    }

    async fn step(
        swarm: &mut Swarm<RequestResponseBehaviour>,
        manners: &Manners,
        tell: &mpsc::UnboundedSender<Seen>,
    ) {
        let ask = |id, offset| Message::OutOfBand(OutOfBandMessage::GetPayload { id, offset });
        match swarm.select_next_some().await {
            SwarmEvent::ConnectionEstablished { peer_id, .. } => {
                let _ = tell.send(Seen::Came(peer_id));
                let handshake = Message::Handshake(HandshakeData {
                    tip_height: 5,
                    tip_hash: BlockHash::from_byte_array([5; 32]),
                    message_version: Some(manners.version),
                });
                swarm.behaviour_mut().send_request(&peer_id, handshake);
                if let Some(first) = manners.first.clone() {
                    swarm
                        .behaviour_mut()
                        .send_request(&peer_id, Message::OutOfBand(first));
                }
            }
            SwarmEvent::ConnectionClosed { .. } => {
                let _ = tell.send(Seen::Left);
            }
            SwarmEvent::Behaviour(Event::Message { peer, message, .. }) => match message {
                Exchange::Request {
                    request, channel, ..
                } => {
                    let _ = swarm.behaviour_mut().send_response(channel, Message::Ack);
                    let Message::OutOfBand(told) = request else {
                        return;
                    };
                    let id = match &told {
                        OutOfBandMessage::Notes(notes) => notes[0].claim.id,
                        OutOfBandMessage::Inventory(ids) => ids[0],
                        OutOfBandMessage::Swap(request) => request.claim.id,
                        OutOfBandMessage::Relay(claim) => claim.id,
                        other => panic!("a sender does not say {other:?}"),
                    };
                    let _ = tell.send(Seen::Told(told));
                    if manners.asks {
                        swarm.behaviour_mut().send_request(&peer, ask(id, 0));
                    }
                }
                Exchange::Response {
                    response: Message::OutOfBand(OutOfBandMessage::Payload(chunk)),
                    ..
                } => {
                    let end = chunk.offset + chunk.bytes.len() as u32;
                    if end < chunk.size {
                        swarm
                            .behaviour_mut()
                            .send_request(&peer, ask(chunk.id, end));
                    } else {
                        let _ = tell.send(Seen::Fetched(chunk.bytes));
                        if let Some(then) = manners.then.clone() {
                            swarm
                                .behaviour_mut()
                                .send_request(&peer, Message::OutOfBand(then));
                        }
                    }
                }
                Exchange::Response { .. } => {}
            },
            _ => {}
        }
    }

    fn multiaddr(&self) -> Multiaddr {
        format!("/ip4/127.0.0.1/tcp/{}", self.address.port())
            .parse()
            .unwrap()
    }

    async fn next(&mut self) -> Seen {
        timeout(Duration::from_secs(20), self.seen.recv())
            .await
            .expect("nothing came to the pool node")
            .unwrap()
    }

    /// The next thing that came, a sender's peer id.
    async fn next_peer(&mut self) -> PeerId {
        match self.next().await {
            Seen::Came(peer) => peer,
            other => panic!("not a new peer: {other:?}"),
        }
    }
}

const GENESIS: [u8; 32] = [0x11; 32];

fn route(proxy: Option<String>) -> PoolRoute {
    PoolRoute {
        network: bitcoin::Network::Regtest,
        chain: Chain::BitcoinCash,
        genesis_hash: BlockHash::from_byte_array(GENESIS),
        proxy,
    }
}

const ID: [u8; 32] = [7; 32];

fn claim(size: usize) -> Claim {
    Claim {
        id: Txid::from_byte_array(ID),
        fee: 1_000,
        size: size as u32,
        expiry: 900,
    }
}

fn signed(claim: Claim, purpose: Purpose) -> SignedClaim {
    let genesis = BlockHash::from_byte_array(GENESIS);
    claim.sign(purpose, &signing_key(), genesis).unwrap()
}

fn note(size: usize) -> SignedClaim {
    signed(claim(size), Purpose::Note)
}

fn payload(size: usize) -> Vec<u8> {
    (0..size).map(|index| (index % 251) as u8).collect()
}

/// An address nothing listens on.
async fn nowhere() -> Multiaddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    format!("/ip4/127.0.0.1/tcp/{port}").parse().unwrap()
}

/// The node is greeted, told the note, and gets every byte, whether the last
/// part is short of a whole one, whole, or a single byte.
#[tokio::test]
async fn a_pool_node_gets_the_note_and_every_byte() {
    for size in [CHUNK_BYTES - 1, CHUNK_BYTES, CHUNK_BYTES + 1] {
        let mut node = PoolNode::start(BCH_MESSAGE_VERSION, true).await;
        let parcel = Parcel::with_note(payload(size), note(size));
        let address = node.multiaddr();
        let outcomes = send(&parcel, &route(None), vec![address.clone()], 1, PATIENT).await;
        assert_eq!(outcomes, [(address, Ok(()))], "{size} bytes");

        node.next_peer().await;
        assert_eq!(
            node.next().await,
            Seen::Told(OutOfBandMessage::Notes(vec![note(size)]))
        );
        let last = if size > CHUNK_BYTES { CHUNK_BYTES } else { 0 };
        assert_eq!(
            node.next().await,
            Seen::Fetched(payload(size)[last..].to_vec())
        );
        assert_eq!(node.next().await, Seen::Left);
    }
}

/// The payload of an envelope has no note: its id is what the node knows.
#[tokio::test]
async fn an_envelopes_payload_is_told_by_its_id() {
    let mut node = PoolNode::start(BCH_MESSAGE_VERSION, true).await;
    let id = Txid::from_byte_array(ID);
    let parcel = Parcel::of_envelope(id, payload(300));
    let outcomes = send(&parcel, &route(None), vec![node.multiaddr()], 1, PATIENT).await;
    assert_eq!(outcomes[0].1, Ok(()));
    node.next_peer().await;
    assert_eq!(
        node.next().await,
        Seen::Told(OutOfBandMessage::Inventory(vec![id]))
    );
}

/// The block with the envelope may not be the next one, and a node forgets an
/// id that the next block does not name.
#[tokio::test]
async fn a_node_is_told_again_of_an_envelopes_payload_until_it_asks() {
    let mut node = PoolNode::start(BCH_MESSAGE_VERSION, false).await;
    let id = Txid::from_byte_array(ID);
    let parcel = Parcel::of_envelope(id, payload(300));
    let patience = Patience {
        reminder: Duration::from_millis(100),
        request: Duration::from_millis(1_500),
        ..PATIENT
    };
    let outcomes = send(&parcel, &route(None), vec![node.multiaddr()], 1, patience).await;
    assert_eq!(outcomes[0].1, Err(NotTaken::NotAsked));
    node.next_peer().await;
    let told = Seen::Told(OutOfBandMessage::Inventory(vec![id]));
    assert_eq!(node.next().await, told);
    assert_eq!(node.next().await, told);
}

/// Its key may lose one of its allowance for each.
#[tokio::test]
async fn a_node_is_told_of_a_note_once() {
    let mut node = PoolNode::start(BCH_MESSAGE_VERSION, false).await;
    let parcel = Parcel::with_note(payload(10), note(10));
    let patience = Patience {
        reminder: Duration::from_millis(100),
        request: Duration::from_millis(1_500),
        ..PATIENT
    };
    let outcomes = send(&parcel, &route(None), vec![node.multiaddr()], 1, patience).await;
    assert_eq!(outcomes[0].1, Err(NotTaken::NotAsked));
    node.next_peer().await;
    assert!(matches!(node.next().await, Seen::Told(_)));
    assert_eq!(node.next().await, Seen::Left);
}

/// Which nodes take it shows only after the block with the envelope, and by
/// the next block it is late.
#[tokio::test]
async fn a_node_that_does_not_ask_holds_up_no_envelope() {
    let silent = PoolNode::start(BCH_MESSAGE_VERSION, false).await;
    let asking = PoolNode::start(BCH_MESSAGE_VERSION, true).await;
    let parcel = Parcel::of_envelope(Txid::from_byte_array(ID), payload(300));
    let addresses = vec![silent.multiaddr(), asking.multiaddr()];
    let begun = Instant::now();
    let outcomes = send(&parcel, &route(None), addresses, 1, PATIENT).await;
    assert_eq!(outcomes, vec![(asking.multiaddr(), Ok(()))]);
    assert!(begun.elapsed() < PATIENT.request);
}

/// Through the proxy every visit asks for a circuit of its own and brings a
/// peer id of its own, and no name is looked up here.
#[tokio::test]
async fn two_visits_through_tor_have_nothing_in_common() {
    let mut node = PoolNode::start(BCH_MESSAGE_VERSION, true).await;
    let mut proxy = TestSocksProxy::start(Some(node.address), true).await;
    let onion = "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid";
    let addresses = vec![
        format!("/onion3/{onion}:6884").parse().unwrap(),
        "/dns4/pool.invalid/tcp/6884".parse().unwrap(),
    ];
    let parcel = Parcel::with_note(payload(10), note(10));
    let route = route(Some(proxy.address.clone()));
    let outcomes = send(&parcel, &route, addresses, 2, PATIENT).await;
    assert_eq!(outcomes.len(), 2);
    assert!(outcomes.iter().all(|(_, taken)| taken.is_ok()));

    let requests = [proxy.next_request().await, proxy.next_request().await];
    let mut hosts: Vec<_> = requests
        .iter()
        .map(|request| String::from_utf8(request.host.clone()).unwrap())
        .collect();
    hosts.sort();
    assert_eq!(hosts, [format!("{onion}.onion"), "pool.invalid".into()]);
    assert_ne!(requests[0].username, requests[1].username);

    let mut peers = Vec::new();
    while peers.len() < 2 {
        if let Seen::Came(peer) = node.next().await {
            peers.push(peer);
        }
    }
    assert_ne!(peers[0], peers[1]);
}

/// A node one message version back cannot read what the sender says, so it
/// is told nothing; one a version ahead is.
#[tokio::test]
async fn a_node_on_an_older_message_version_is_told_nothing() {
    let older = OUT_OF_BAND_MESSAGE_VERSION - 1;
    let mut node = PoolNode::start(older, true).await;
    let parcel = Parcel::with_note(payload(10), note(10));
    let outcomes = send(&parcel, &route(None), vec![node.multiaddr()], 1, PATIENT).await;
    assert_eq!(outcomes[0].1, Err(NotTaken::TooOld(older)));
    node.next_peer().await;
    assert_eq!(node.next().await, Seen::Left);

    let newer = PoolNode::start(OUT_OF_BAND_MESSAGE_VERSION + 1, true).await;
    let outcomes = send(&parcel, &route(None), vec![newer.multiaddr()], 1, PATIENT).await;
    assert_eq!(outcomes[0].1, Ok(()));
}

/// An unreachable node is replaced by the next one, and nobody is visited
/// past the number wanted.
#[tokio::test]
async fn a_node_that_fails_is_replaced_and_no_more_are_visited_than_wanted() {
    let nodes = [
        PoolNode::start(BCH_MESSAGE_VERSION, true).await,
        PoolNode::start(BCH_MESSAGE_VERSION, true).await,
    ];
    let mut spare = PoolNode::start(BCH_MESSAGE_VERSION, true).await;
    let dead = nowhere().await;
    let addresses = vec![
        dead.clone(),
        nodes[0].multiaddr(),
        nodes[1].multiaddr(),
        spare.multiaddr(),
    ];
    let parcel = Parcel::with_note(payload(10), note(10));
    let outcomes = send(&parcel, &route(None), addresses, 2, PATIENT).await;
    let (taken, failed): (Vec<_>, Vec<_>) =
        outcomes.into_iter().partition(|(_, taken)| taken.is_ok());
    let mut taken: Vec<_> = taken.into_iter().map(|(address, _)| address).collect();
    taken.sort();
    let mut expected: Vec<_> = nodes.iter().map(PoolNode::multiaddr).collect();
    expected.sort();
    assert_eq!(taken, expected);
    assert!(
        matches!(&failed[..], [(address, Err(NotTaken::Unreachable(_)))] if *address == dead),
        "{failed:?}"
    );
    assert!(spare.seen.try_recv().is_err(), "the spare was visited");
}

/// A node that has the payload already never asks for it. The sender does
/// not stay for ever.
#[tokio::test]
async fn a_node_that_does_not_ask_is_left_again() {
    let mut node = PoolNode::start(BCH_MESSAGE_VERSION, false).await;
    let parcel = Parcel::with_note(payload(10), note(10));
    let patience = Patience {
        request: Duration::from_millis(200),
        ..PATIENT
    };
    let outcomes = send(&parcel, &route(None), vec![node.multiaddr()], 1, patience).await;
    assert_eq!(outcomes[0].1, Err(NotTaken::NotAsked));
    node.next_peer().await;
    assert!(matches!(node.next().await, Seen::Told(_)));
    assert_eq!(node.next().await, Seen::Left);
}

/// A host that takes the connection and says nothing holds the delivery up
/// only until its deadline.
#[tokio::test]
async fn a_delivery_ends_at_its_deadline() {
    let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = silent.local_addr().unwrap().port();
    let address = format!("/ip4/127.0.0.1/tcp/{port}").parse().unwrap();
    let parcel = Parcel::with_note(payload(10), note(10));
    let patience = Patience {
        delivery: Duration::from_millis(300),
        ..PATIENT
    };
    let begun = Instant::now();
    let outcomes = send(&parcel, &route(None), vec![address], 1, patience).await;
    let why = NotTaken::Unreachable("no answer in time".to_string());
    assert_eq!(outcomes[0].1, Err(why));
    assert!(begun.elapsed() >= patience.delivery);
    assert!(begun.elapsed() < PATIENT.greeting);
}

/// Behind a seed's name another node may answer than the one that was asked
/// for its price.
#[tokio::test]
async fn a_node_that_is_not_the_one_named_is_told_nothing() {
    let mut node = PoolNode::start(BCH_MESSAGE_VERSION, true).await;
    let another = node.multiaddr().with_p2p(PeerId::random()).unwrap();
    let parcel = Parcel::for_pay(payload(10), claim(10));
    let outcomes = send(&parcel, &route(None), vec![another], 1, PATIENT).await;
    assert!(matches!(&outcomes[0].1, Err(NotTaken::Unreachable(_))));
    while let Ok(Some(seen)) = timeout(Duration::from_millis(300), node.seen.recv()).await {
        assert!(matches!(seen, Seen::Came(_) | Seen::Left), "{seen:?}");
    }
}

/// Asked to announce the payload with its own key, the node has the sender
/// wait until it has, or until it says that it does not.
#[tokio::test]
async fn a_sender_waits_for_the_node_to_announce() {
    let size = CHUNK_BYTES + 1;
    let id = Txid::from_byte_array(ID);
    let other = Claim {
        id: Txid::from_byte_array([8; 32]),
        ..claim(size)
    };
    let elsewhere = claim(size)
        .sign(Purpose::Note, &signing_key(), BlockHash::all_zeros())
        .unwrap();
    let notes = |note: SignedClaim| Some(OutOfBandMessage::Notes(vec![note]));
    let request = signed(claim(size), Purpose::Swap);
    let swap = Parcel::with_request(payload(size), request.clone());
    let paid = Parcel::for_pay(payload(size), claim(size));
    for (parcel, opening, then, expected) in [
        (
            &swap,
            OutOfBandMessage::Swap(request.clone()),
            notes(note(size)),
            Ok(()),
        ),
        (
            &paid,
            OutOfBandMessage::Relay(claim(size)),
            notes(note(size)),
            Ok(()),
        ),
        (
            &paid,
            OutOfBandMessage::Relay(claim(size)),
            Some(OutOfBandMessage::Declined(id)),
            Err(NotTaken::Declined),
        ),
        (
            &swap,
            OutOfBandMessage::Swap(request.clone()),
            None,
            Err(NotTaken::NotAnnounced),
        ),
        // The note of another payload, and one that is not signed for this
        // share chain, are no answer.
        (
            &swap,
            OutOfBandMessage::Swap(request.clone()),
            notes(signed(other, Purpose::Note)),
            Err(NotTaken::NotAnnounced),
        ),
        (
            &swap,
            OutOfBandMessage::Swap(request.clone()),
            notes(elsewhere),
            Err(NotTaken::NotAnnounced),
        ),
        // Nor is the sender's own request.
        (
            &swap,
            OutOfBandMessage::Swap(request.clone()),
            notes(request.clone()),
            Err(NotTaken::NotAnnounced),
        ),
    ] {
        let mut node = PoolNode::with(|_| Manners {
            version: BCH_MESSAGE_VERSION,
            asks: true,
            then: then.clone(),
            first: None,
        })
        .await;
        let patience = Patience {
            announce: Duration::from_millis(500),
            ..PATIENT
        };
        let outcomes = send(parcel, &route(None), vec![node.multiaddr()], 1, patience).await;
        assert_eq!(outcomes[0].1, expected);
        node.next_peer().await;
        assert_eq!(node.next().await, Seen::Told(opening));
        assert!(matches!(node.next().await, Seen::Fetched(_)));
        assert_eq!(node.next().await, Seen::Left);
    }
}

/// A node tells what it does for others, signed for itself.
#[tokio::test]
async fn a_node_is_asked_for_its_offer() {
    let genesis = BlockHash::from_byte_array(GENESIS);
    let offer = Offer {
        swaps: true,
        price: None,
    };
    let signed_for = |peer: &PeerId| offer.clone().sign(&signing_key(), genesis, peer).unwrap();
    let impatient = Patience {
        request: Duration::from_millis(500),
        ..PATIENT
    };
    let another = PeerId::random();
    for case in ["its own", "another's", "none"] {
        let node = PoolNode::with(|peer| Manners {
            version: BCH_MESSAGE_VERSION,
            first: match case {
                "its own" => Some(OutOfBandMessage::Offer(signed_for(peer))),
                "another's" => Some(OutOfBandMessage::Offer(signed_for(&another))),
                _ => None,
            },
            ..Manners::default()
        })
        .await;
        let asked = ask_offer(&route(None), &node.multiaddr(), impatient).await;
        match case {
            "its own" => assert_eq!(asked, Ok(Some((node.peer, signed_for(&node.peer))))),
            "another's" => assert_eq!(asked, Err(NotTaken::FalseOffer)),
            _ => assert_eq!(asked, Ok(None)),
        }
    }
}

/// The nodes a visitor behind `proxy` goes to, for three visits.
async fn through_tor(network: BitcoinCashNetwork, relays: Vec<String>, proxy: &str) -> Vec<String> {
    let nodes = nodes_through_tor(network, BlockHash::all_zeros(), relays, proxy, 3).await;
    nodes.iter().map(Multiaddr::to_string).collect()
}

/// Through a proxy the seeds go by name, so that no name is looked up here,
/// and once for each visit.
#[tokio::test]
async fn seeds_go_by_name_through_a_proxy() {
    let network = BitcoinCashNetwork::Chipnet;
    let names = through_tor(network, Vec::new(), "127.0.0.1:9050").await;
    assert!(names.len() >= 3);
    let port = format!("/tcp/{}", network.default_p2p_port());
    for name in names {
        assert!(name.starts_with("/dns/") && name.ends_with(&port), "{name}");
    }
    let regtest = through_tor(BitcoinCashNetwork::Regtest, Vec::new(), "127.0.0.1:9050").await;
    assert!(regtest.is_empty());
}

/// Tor's exits refuse the seeds' port, so a visitor goes to the nodes that
/// announce an onion address first, and to none by its IP address.
#[tokio::test]
async fn through_tor_announced_onion_addresses_go_before_the_seeds() {
    let network = BitcoinCashNetwork::Chipnet;
    let (url, _relay) = spawn_relay().await;
    let relay_address = url.trim_start_matches("ws://").parse().unwrap();
    let mut proxy = TestSocksProxy::start(Some(relay_address), true).await;
    let prologue = network_prologue(
        network.legacy_network(),
        Chain::BitcoinCash,
        BlockHash::all_zeros(),
    );
    let node = Keypair::generate_ed25519();
    let clearnet = "/ip4/1.2.3.4/tcp/6886".parse::<Multiaddr>().unwrap();
    let onion = "/onion3/2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid:6886";
    let onion = onion.parse::<Multiaddr>().unwrap();
    let peer = node.public().to_peer_id();
    let onion = onion.with_p2p(peer).unwrap();
    let event = sign_announcement(
        &nostr_keys(&node).unwrap(),
        &announcement_tag("bch-chipnet", &prologue),
        &[clearnet.with_p2p(peer).unwrap(), onion.clone()],
        unix_now(),
        MIN_POW_BITS,
    );
    publish(&url, None, &event).await.unwrap();

    let relays = vec!["ws://relay.invalid:7447".to_string()];
    let nodes = through_tor(network, relays, &proxy.address).await;
    assert_eq!(nodes[0], onion.to_string());
    assert!(nodes.len() >= 4);
    assert!(nodes[1..].iter().all(|node| node.starts_with("/dns/")));
    let request = proxy.next_request().await;
    assert_eq!(request.host, "relay.invalid".as_bytes());
}

/// A visit that fails where Tor's exits refuse to go says what helps.
#[tokio::test]
async fn a_port_that_exits_refuse_is_explained() {
    let proxy = TestSocksProxy::start(None, true).await;
    let through_tor = route(Some(proxy.address.clone()));
    let reason = async |route: &PoolRoute, address: &str| {
        let asked = ask_offer(route, &address.parse().unwrap(), PATIENT).await;
        let Err(NotTaken::Unreachable(why)) = asked else {
            panic!("{address} was reached: {asked:?}");
        };
        why
    };
    let hint = "onion address";
    let refused = reason(&through_tor, "/dns4/pool.invalid/tcp/6884").await;
    assert!(refused.contains(hint), "{refused}");
    let other_port = reason(&through_tor, "/dns4/pool.invalid/tcp/443").await;
    assert!(!other_port.contains(hint), "{other_port}");
    let nowhere = nowhere().await.to_string();
    let direct = reason(&route(None), &nowhere).await;
    assert!(!direct.contains(hint), "{direct}");
}
