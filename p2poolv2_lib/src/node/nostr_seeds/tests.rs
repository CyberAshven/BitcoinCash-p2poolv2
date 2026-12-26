// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;
use crate::config::{DEFAULT_NOSTR_RELAYS, NetworkConfig, PeerNetwork};
use crate::node::tor_control::DEFAULT_SOCKS_PROXY;
use crate::test_utils::TestSocksProxy;
use std::net::SocketAddr;
use std::sync::Mutex;
use tokio::net::TcpListener;

const TAG: &str = "p2poolv2/bch-regtest/0011223344556677";
const NOW: u64 = 1_800_000_000;

/// Proof of work for tests: enough to test the rule, quick in a debug build.
const TEST_POW_BITS: u32 = 8;

fn node_key() -> libp2p::identity::Keypair {
    libp2p::identity::Keypair::generate_ed25519()
}

fn address_of(key: &libp2p::identity::Keypair, address: &str) -> Multiaddr {
    format!("{address}/p2p/{}", key.public().to_peer_id())
        .parse()
        .unwrap()
}

fn announcement(key: &libp2p::identity::Keypair, address: &str, now: u64) -> Event {
    sign_announcement(
        &nostr_keys(key).unwrap(),
        TAG,
        &[address_of(key, address)],
        now,
        TEST_POW_BITS,
    )
}

fn seeds(own: &libp2p::identity::Keypair, relays: Vec<String>, accept_local: bool) -> NostrSeeds {
    NostrSeeds {
        relays,
        tag: TAG.into(),
        keys: nostr_keys(own).unwrap(),
        own_peer: own.public().to_peer_id(),
        announces: false,
        announce: vec![],
        accept_local,
        pow_bits: TEST_POW_BITS,
        reachable: address_filter::Reachable::from_config(&NetworkConfig::default()),
        yggdrasil: Yggdrasil::new(false),
        onion_proxy: None,
        relay_proxy: None,
        looks_up_directly: true,
    }
}

/// The id hashes exactly NIP-01's serialization: no whitespace, only its
/// seven escapes, every other character as it is.
#[test]
fn the_event_id_follows_nip01s_serialization() {
    let tags = vec![vec!["d".to_string(), "a\"b\\c".to_string()]];
    let content = "line\nnext\ttab\r\u{8}\u{c} \u{1} é";
    let expected =
        "[0,\"ab\",7,30078,[[\"d\",\"a\\\"b\\\\c\"]],\"line\\nnext\\ttab\\r\\b\\f \u{1} é\"]";
    assert_eq!(
        event_id("ab", 7, 30078, &tags, content),
        sha256::Hash::hash(expected.as_bytes()).to_byte_array()
    );
    assert_eq!(
        event_id("ab", 7, 30078, &[], ""),
        sha256::Hash::hash(b"[0,\"ab\",7,30078,[],\"\"]").to_byte_array()
    );
}

#[test]
fn leading_zero_bits_count_across_bytes() {
    let mut id = [0xff; 32];
    assert_eq!(leading_zero_bits(&id), 0);
    id[0] = 0x0f;
    assert_eq!(leading_zero_bits(&id), 4);
    id[0] = 0;
    id[1] = 0x01;
    assert_eq!(leading_zero_bits(&id), 15);
    assert_eq!(leading_zero_bits(&[0; 32]), 256);
}

/// A node's Nostr key is the same on every start with the same node key,
/// and another node's differs.
#[test]
fn the_nostr_key_follows_the_node_key() {
    let key = node_key();
    assert_eq!(nostr_keys(&key).unwrap(), nostr_keys(&key).unwrap());
    assert_ne!(nostr_keys(&key).unwrap(), nostr_keys(&node_key()).unwrap());
}

/// Every share-chain rule change gives the network another tag.
#[test]
fn the_tag_follows_the_network_protocol() {
    let before = announcement_tag("bch-chipnet", "/p2pool/test/a/1.0.0");
    let after = announcement_tag("bch-chipnet", "/p2pool/test/b/1.0.0");
    assert!(before.starts_with("p2poolv2/bch-chipnet/"), "{before}");
    assert_eq!(before.len(), "p2poolv2/bch-chipnet/".len() + 16);
    assert_ne!(before, after);
}

#[test]
fn a_signed_announcement_checks_out_with_its_tags() {
    let key = node_key();
    let event = announcement(&key, "/ip4/1.2.3.7/tcp/6890", NOW);
    check_announcement(&event, TAG, NOW, TEST_POW_BITS).unwrap();
    assert!(
        leading_zero_bits(&<[u8; 32]>::try_from(hex::decode(&event.id).unwrap()).unwrap())
            >= TEST_POW_BITS
    );
    assert_eq!(tag_value(&event, "d"), Some(TAG));
    assert_eq!(
        tag_value(&event, "expiration"),
        Some((NOW + ANNOUNCEMENT_LIFETIME.as_secs()).to_string().as_str())
    );
    assert_eq!(tag_value(&event, "alt"), Some(ALT_TEXT));
    assert_eq!(
        dialable_addresses(&event, |_| true),
        vec![(
            key.public().to_peer_id(),
            address_of(&key, "/ip4/1.2.3.7/tcp/6890")
        )]
    );
}

/// Any change to a signed announcement, too little work, the wrong tag or
/// the wrong time makes it fail.
#[test]
fn a_forged_cheap_stale_or_foreign_announcement_fails() {
    let key = node_key();
    let event = announcement(&key, "/ip4/1.2.3.7/tcp/6890", NOW);

    let mut moved = event.clone();
    moved.tags[3][1] = address_of(&key, "/ip4/1.2.5.9/tcp/6890").to_string();
    assert!(
        check_announcement(&moved, TAG, NOW, TEST_POW_BITS)
            .unwrap_err()
            .contains("id")
    );

    let mut resigned = moved.clone();
    resigned.id = hex::encode(event_id(
        &resigned.pubkey,
        resigned.created_at,
        resigned.kind,
        &resigned.tags,
        &resigned.content,
    ));
    let error = check_announcement(&resigned, TAG, NOW, TEST_POW_BITS).unwrap_err();
    assert!(
        error.contains("signature") || error.contains("work"),
        "{error}"
    );

    let cheap = sign_announcement(
        &nostr_keys(&key).unwrap(),
        TAG,
        &[address_of(&key, "/ip4/1.2.3.7/tcp/6890")],
        NOW,
        0,
    );
    assert!(
        check_announcement(&cheap, TAG, NOW, TEST_POW_BITS)
            .unwrap_err()
            .contains("work")
    );

    assert!(
        check_announcement(
            &event,
            "p2poolv2/bch-regtest/ffffffffffffffff",
            NOW,
            TEST_POW_BITS
        )
        .unwrap_err()
        .contains("tag")
    );
    let later = NOW + ANNOUNCEMENT_LIFETIME.as_secs() + 1;
    assert!(check_announcement(&event, TAG, later, TEST_POW_BITS).is_err());
    let earlier = NOW - MAX_CLOCK_SKEW_SECS - 1;
    assert!(
        check_announcement(&event, TAG, earlier, TEST_POW_BITS)
            .unwrap_err()
            .contains("future")
    );
}

/// A reader dials each announcing peer once, newest first, never itself or a
/// peer it has, at most MAX_NOSTR_DIALS, and only routable addresses unless
/// it accepts local ones.
#[test]
fn a_lookup_picks_the_newest_routable_peers() {
    let own = node_key();
    let connected_key = node_key();
    let mut events = vec![
        announcement(&own, "/ip4/1.2.3.1/tcp/6890", NOW),
        announcement(&connected_key, "/ip4/1.2.3.2/tcp/6890", NOW),
        announcement(&node_key(), "/ip4/192.168.1.5/tcp/6890", NOW),
    ];
    let moved = node_key();
    events.push(announcement(&moved, "/ip4/1.2.3.3/tcp/6890", NOW - 600));
    events.push(announcement(&moved, "/ip4/1.2.3.4/tcp/6890", NOW - 60));
    for index in 0..12 {
        events.push(announcement(
            &node_key(),
            &format!("/ip4/1.2.4.{index}/tcp/6890"),
            NOW - 1_000 - index,
        ));
    }
    let connected = HashSet::from([connected_key.public().to_peer_id()]);

    let dials = seeds(&own, vec![], false).pick_dials(events.clone(), &connected, NOW);

    assert_eq!(dials.len(), MAX_NOSTR_DIALS);
    assert_eq!(
        dials[0],
        (
            moved.public().to_peer_id(),
            vec!["/ip4/1.2.3.4/tcp/6890".parse().unwrap()]
        )
    );
    assert!(
        dials
            .iter()
            .all(|(peer, _)| { *peer != own.public().to_peer_id() && !connected.contains(peer) })
    );
    assert!(
        !dials
            .iter()
            .flat_map(|(_, addresses)| addresses.iter())
            .any(|address| address.to_string().contains("192.168."))
    );

    let local = seeds(&own, vec![], true).pick_dials(events, &connected, NOW);
    assert!(
        local
            .iter()
            .flat_map(|(_, addresses)| addresses.iter())
            .any(|address| address.to_string().contains("192.168."))
    );
}

/// Events a relay holds, and the replies NIP-01 gives.
#[derive(Default)]
pub(crate) struct Relay {
    pub(crate) events: Mutex<Vec<Event>>,
}

/// A NIP-01 relay on a local port: it keeps the newest event per author and
/// `d` tag, answers `EVENT` with `OK` and `REQ` with the matching events and
/// `EOSE`.
pub(crate) async fn spawn_relay() -> (String, Arc<Relay>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let relay = Arc::new(Relay::default());
    let state = Arc::clone(&relay);
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let state = Arc::clone(&state);
            tokio::spawn(async move {
                let Ok(mut socket) = tokio_tungstenite::accept_async(stream).await else {
                    return;
                };
                while let Some(Ok(WsMessage::Text(text))) = socket.next().await {
                    let parts: Vec<serde_json::Value> = serde_json::from_str(&text).unwrap();
                    match parts[0].as_str().unwrap() {
                        "EVENT" => {
                            let event: Event = serde_json::from_value(parts[1].clone()).unwrap();
                            let id = event.id.clone();
                            {
                                let mut events = state.events.lock().unwrap();
                                events.retain(|known| {
                                    known.pubkey != event.pubkey
                                        || tag_value(known, "d") != tag_value(&event, "d")
                                });
                                events.push(event);
                            }
                            let ok = serde_json::json!(["OK", id, true, ""]).to_string();
                            socket.send(WsMessage::Text(ok.into())).await.unwrap();
                        }
                        "REQ" => {
                            let subscription = parts[1].as_str().unwrap().to_string();
                            let tag = parts[2]["#d"][0].as_str().unwrap().to_string();
                            let matching: Vec<Event> = state
                                .events
                                .lock()
                                .unwrap()
                                .iter()
                                .filter(|event| tag_value(event, "d") == Some(tag.as_str()))
                                .cloned()
                                .collect();
                            for event in matching {
                                let message =
                                    serde_json::json!(["EVENT", subscription, event]).to_string();
                                socket.send(WsMessage::Text(message.into())).await.unwrap();
                            }
                            let eose = serde_json::json!(["EOSE", subscription]).to_string();
                            socket.send(WsMessage::Text(eose.into())).await.unwrap();
                        }
                        _ => {}
                    }
                }
            });
        }
    });
    (url, relay)
}

/// An announcement published on a relay is read back from it and picked to
/// dial; a second publication replaces the first.
#[tokio::test]
async fn an_announcement_goes_through_a_relay() {
    let (url, relay) = spawn_relay().await;
    let announcer = node_key();
    let now = unix_now();

    let first = announcement(&announcer, "/ip4/1.2.3.20/tcp/6890", now - 60);
    publish(&url, None, &first).await.unwrap();
    let second = announcement(&announcer, "/ip4/1.2.3.21/tcp/6890", now);
    publish(&url, None, &second).await.unwrap();
    assert_eq!(relay.events.lock().unwrap().len(), 1);

    let events = fetch_announcements(&url, None, TAG, now).await.unwrap();
    assert_eq!(events, vec![second]);
    let reader = seeds(&node_key(), vec![url], false);
    assert_eq!(
        reader.pick_dials(events, &HashSet::new(), now),
        vec![(
            announcer.public().to_peer_id(),
            vec!["/ip4/1.2.3.21/tcp/6890".parse().unwrap()]
        )]
    );
}

/// A node with no `external_address` announces nothing until it gains an
/// address while it runs, its onion service's, and then announces it,
/// ending in its peer ID.
#[tokio::test]
async fn the_announcer_publishes_an_address_gained_at_run_time() {
    let (url, relay) = spawn_relay().await;
    let key = node_key();
    let mut announcing = seeds(&key, vec![url], false);
    announcing.announces = true;
    let (run_time, receiver) = watch::channel(Vec::new());
    let announcer = spawn_announcer(Arc::new(announcing), receiver);

    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        relay.events.lock().unwrap().is_empty(),
        "nothing to announce yet"
    );

    let onion = "/onion3/2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid:6884";
    run_time.send_modify(|addresses| addresses.push(onion.parse().unwrap()));
    let published = timeout(Duration::from_secs(10), async {
        loop {
            let first = relay.events.lock().unwrap().first().cloned();
            if let Some(event) = first {
                return event;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the onion address was never announced");
    announcer.abort();

    let announced: Vec<&str> = published
        .tags
        .iter()
        .filter(|tag| tag.first().map(String::as_str) == Some("addr"))
        .filter_map(|tag| tag.get(1).map(String::as_str))
        .collect();
    assert_eq!(announced, vec![address_of(&key, onion).to_string()]);
}

/// A relay that is down or never answers costs a lookup its timeout, not
/// the lookup.
#[tokio::test]
async fn a_dead_relay_is_an_error_not_a_hang() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    drop(listener);
    assert!(fetch_announcements(&url, None, TAG, NOW).await.is_err());
}

/// A node that opens no clearnet connection of its own reaches its relays
/// through Tor's SOCKS port: the relay's name goes to the proxy unresolved,
/// so no resolver on this computer sees it, and the WebSocket exchange runs
/// over the proxied stream.
#[tokio::test]
async fn a_relay_is_reached_through_the_proxy_by_name() {
    let (url, relay) = spawn_relay().await;
    let relay_address: SocketAddr = url.trim_start_matches("ws://").parse().unwrap();
    let mut proxy = TestSocksProxy::start(Some(relay_address), true).await;
    let named_relay = "ws://relay.invalid:7447";
    let now = unix_now();
    let event = announcement(&node_key(), "/ip4/1.2.3.22/tcp/6890", now);

    publish(named_relay, Some(proxy.address.as_str()), &event)
        .await
        .unwrap();
    let request = proxy.next_request().await;
    assert_eq!(request.address_type, 3, "a name, not an address");
    assert_eq!(request.host, "relay.invalid".as_bytes());
    assert_eq!(request.port, 7447);
    assert_eq!(relay.events.lock().unwrap().len(), 1);

    let events = fetch_announcements(named_relay, Some(proxy.address.as_str()), TAG, now)
        .await
        .unwrap();
    assert_eq!(events, vec![event]);
}

/// An announced I2P address is dialed only by a node with an I2P SAM
/// bridge, never by one without it, on regtest either; an I2P-only node
/// skips announced IP and onion addresses.
#[test]
fn an_announced_i2p_address_is_dialed_only_with_i2p() {
    let own = node_key();
    let i2p_node = node_key();
    let i2p = "/garlic32/ukeu3k5oycgaauneqgtnvselmt4yemvoilkln7jpvamvfx7dnkdq";
    let events = vec![announcement(&i2p_node, i2p, NOW)];

    for accept_local in [false, true] {
        assert!(
            seeds(&own, vec![], accept_local)
                .pick_dials(events.clone(), &HashSet::new(), NOW)
                .is_empty()
        );
    }

    let mut i2p_only = seeds(&own, vec![], false);
    i2p_only.reachable = address_filter::Reachable::from_config(&NetworkConfig {
        i2p_sam: Some("127.0.0.1:7656".to_string()),
        onlynet: Some(vec![PeerNetwork::I2p]),
        ..NetworkConfig::default()
    });
    assert_eq!(
        i2p_only.pick_dials(events, &HashSet::new(), NOW),
        vec![(i2p_node.public().to_peer_id(), vec![i2p.parse().unwrap()])]
    );
    let others = vec![
        announcement(&node_key(), "/ip4/1.2.3.30/tcp/6890", NOW),
        announcement(
            &node_key(),
            "/onion3/2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid:6884",
            NOW,
        ),
    ];
    assert!(i2p_only.pick_dials(others, &HashSet::new(), NOW).is_empty());
}

/// An announced onion address is dialed only by a node that dials through
/// Tor, never by one without it, on regtest either; an onion-only node
/// skips announced IP addresses.
#[test]
fn an_announced_onion_address_is_dialed_only_with_tor() {
    let own = node_key();
    let onion_node = node_key();
    let onion = "/onion3/2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid:6884";
    let events = vec![announcement(&onion_node, onion, NOW)];
    let tor_proxy = Some("127.0.0.1:9050".to_string());

    let without_tor = seeds(&own, vec![], false);
    assert!(
        without_tor
            .pick_dials(events.clone(), &HashSet::new(), NOW)
            .is_empty()
    );
    let regtest_without_tor = seeds(&own, vec![], true);
    assert!(
        regtest_without_tor
            .pick_dials(events.clone(), &HashSet::new(), NOW)
            .is_empty()
    );

    let mut with_tor = seeds(&own, vec![], false);
    with_tor.reachable = address_filter::Reachable::from_config(&NetworkConfig {
        tor_proxy: tor_proxy.clone(),
        ..NetworkConfig::default()
    });
    assert_eq!(
        with_tor.pick_dials(events, &HashSet::new(), NOW),
        vec![(
            onion_node.public().to_peer_id(),
            vec![onion.parse().unwrap()]
        )]
    );

    let mut onion_only = seeds(&own, vec![], false);
    onion_only.reachable = address_filter::Reachable::from_config(&NetworkConfig {
        tor_proxy,
        onlynet: Some(vec![PeerNetwork::Onion]),
        ..NetworkConfig::default()
    });
    let ip_event = announcement(&node_key(), "/ip4/1.2.3.30/tcp/6890", NOW);
    assert!(
        onion_only
            .pick_dials(vec![ip_event], &HashSet::new(), NOW)
            .is_empty()
    );
}

/// A peer is dialed on every network it announced, and at a single address in
/// a network group, whatever it announces there.
#[test]
fn a_peer_is_dialed_at_one_address_in_each_network_group() {
    let other = node_key();
    let ip = "/ip4/1.2.3.30/tcp/6884";
    let same_host = "/ip4/1.2.3.30/tcp/22";
    let ipv6 = "/ip6/2001:4860:4860::8888/tcp/6884";
    let onion = "/onion3/2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid:6884";
    let event = sign_announcement(
        &nostr_keys(&other).unwrap(),
        TAG,
        &[ip, same_host, ipv6, onion].map(|address| address_of(&other, address)),
        NOW,
        TEST_POW_BITS,
    );
    let mut node = seeds(&node_key(), vec![], false);
    node.reachable = address_filter::Reachable::from_config(&NetworkConfig {
        tor_proxy: Some("127.0.0.1:9050".to_string()),
        ..NetworkConfig::default()
    });

    let dials = node.pick_dials([event], &HashSet::new(), NOW);
    assert_eq!(dials.len(), 1);
    assert_eq!(dials[0].0, other.public().to_peer_id());
    let addresses: HashSet<String> = dials[0].1.iter().map(ToString::to_string).collect();
    assert_eq!(addresses.len(), 3, "{addresses:?}");
    assert!(addresses.contains(ipv6) && addresses.contains(onion));
    assert!(addresses.contains(ip) || addresses.contains(same_host));
}

/// Announced Yggdrasil addresses are dialed while this host is on Yggdrasil.
#[test]
fn an_announced_yggdrasil_address_is_dialed_only_on_yggdrasil() {
    let other = node_key();
    let address = "/ip6/201:2345:6789::1/tcp/6884";
    let events = [announcement(&other, address, NOW)];
    let yggdrasil = Yggdrasil::new(false);
    let node = seeds(&node_key(), vec![], false).with_yggdrasil(yggdrasil.clone());
    assert!(
        node.pick_dials(events.clone(), &HashSet::new(), NOW)
            .is_empty()
    );
    yggdrasil.set_up(true);
    assert_eq!(
        node.pick_dials(events, &HashSet::new(), NOW),
        vec![(other.public().to_peer_id(), vec![address.parse().unwrap()])]
    );
}

/// A node's own announcements carry the full proof of work a reader needs.
#[test]
fn a_node_announces_with_the_minimum_proof_of_work() {
    let key = node_key();
    let event = sign_announcement(
        &nostr_keys(&key).unwrap(),
        TAG,
        &[address_of(&key, "/ip4/1.2.3.7/tcp/6890")],
        NOW,
        MIN_POW_BITS,
    );
    check_announcement(&event, TAG, NOW, MIN_POW_BITS).unwrap();
}

/// Every relay built into the node takes an announcement and gives it back,
/// and at least five do through Tor. nos.lol did not when they were picked, so
/// one bad circuit fails this: run it again before blaming a relay. The tag is
/// one no pool reads, the address one nobody can dial. Run by hand, with Tor on
/// its default port:
/// `cargo nextest run -p p2poolv2_lib --run-ignored only live_relays`.
#[tokio::test]
#[ignore = "talks to public Nostr relays"]
async fn live_relays_take_an_announcement_and_give_it_back() {
    let tag = "p2poolv2/relay-check";
    let now = unix_now();
    let there_and_back = async |relay: &'static str, proxy: Option<&'static str>| {
        let key = node_key();
        let event = sign_announcement(
            &nostr_keys(&key).unwrap(),
            tag,
            &[address_of(&key, "/ip4/192.0.2.1/tcp/6884")],
            now,
            MIN_POW_BITS,
        );
        publish(relay, proxy, &event).await?;
        let held = fetch_announcements(relay, proxy, tag, now).await?;
        held.contains(&event)
            .then_some(relay)
            .ok_or(format!("{relay}: took it and did not give it back"))
    };
    let relays = DEFAULT_NOSTR_RELAYS;
    let directly = join_all(relays.map(|relay| there_and_back(relay, None))).await;
    let through_tor =
        join_all(relays.map(|relay| there_and_back(relay, Some(DEFAULT_SOCKS_PROXY)))).await;
    println!("directly: {directly:#?}\nthrough Tor: {through_tor:#?}");
    assert!(directly.iter().all(Result::is_ok));
    assert!(through_tor.iter().filter(|answer| answer.is_ok()).count() >= 5);
}

/// A node announces only an `external_address` its operator set, ending in
/// its peer ID, reads its own network's tag, and stays off Nostr without
/// relays.
#[test]
fn the_config_decides_what_a_node_announces() {
    let mut config = crate::config::Config::load("../config.sample.toml").unwrap();
    let key = node_key();
    let protocol = "/p2pool/test/sample/1.0.0";

    let seeds = from_config(&config, &key, protocol, None).unwrap().unwrap();
    assert_eq!(seeds.relays, DEFAULT_NOSTR_RELAYS);
    assert!(
        seeds.announce.is_empty(),
        "no external_address, no announcement"
    );
    assert!(seeds.tag.starts_with("p2poolv2/bch-"), "{}", seeds.tag);
    assert!(!seeds.accept_local);
    assert_eq!(seeds.pow_bits, MIN_POW_BITS);

    config.network.external_address = vec!["/ip4/1.2.3.4/tcp/6890".into()];
    let seeds = from_config(&config, &key, protocol, None).unwrap().unwrap();
    assert_eq!(
        seeds.announce,
        vec![address_of(&key, "/ip4/1.2.3.4/tcp/6890")]
    );

    // A relay it reaches directly would see the IP of an onion-only node
    // beside its onion address.
    let mut onion_only = config.clone();
    onion_only.network.onion_only = true;
    onion_only.network.external_address =
        vec!["/onion3/2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid:6884".into()];
    assert!(
        from_config(&onion_only, &key, protocol, None)
            .unwrap()
            .unwrap()
            .announce
            .is_empty(),
        "an onion_only node that reaches the relays directly does not announce"
    );

    config.network.nostr_announce = false;
    assert!(
        from_config(&config, &key, protocol, None)
            .unwrap()
            .unwrap()
            .announce
            .is_empty()
    );

    config.network.nostr_relays = vec![];
    assert!(
        from_config(&config, &key, protocol, None)
            .unwrap()
            .is_none()
    );
}

/// An onion-only node announces on Nostr only through Tor. With `onion_only`
/// alone it reaches its relays directly, so it announces nothing: a relay
/// would see its IP beside its onion address. With `onlynet = ["onion"]` and
/// its proxy from the Tor control port, it reaches no relay before its
/// onion service is up, then announces the service through the Tor SOCKS
/// port, the name of the relay unresolved.
#[tokio::test]
async fn an_onion_only_node_announces_on_nostr_only_through_tor() {
    let (url, relay) = spawn_relay().await;
    let relay_address: SocketAddr = url.trim_start_matches("ws://").parse().unwrap();
    let mut tor = TestSocksProxy::start(Some(relay_address), true).await;
    let key = node_key();
    let protocol = "/p2pool/test/sample/1.0.0";
    let onion: Multiaddr = "/onion3/2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid:6884"
        .parse()
        .unwrap();
    let mut config = crate::config::Config::load("../config.sample.toml").unwrap();
    config.network.nostr_relays = vec!["ws://relay.invalid:7447".to_string()];
    config.network.onion_only = true;
    let onion_proxy = OnionProxy::new(None);

    let without_tor = from_config(&config, &key, protocol, None).unwrap().unwrap();
    assert_eq!(without_tor.look_up_route(), Ok(None));
    assert!(
        without_tor
            .addresses(std::slice::from_ref(&onion))
            .is_empty(),
        "relays reached directly"
    );
    let waits_for_tor = from_config(&config, &key, protocol, Some(&onion_proxy))
        .unwrap()
        .unwrap();
    assert_eq!(waits_for_tor.look_up_route(), Ok(None));
    assert!(waits_for_tor.announce_route().is_err());

    config.network.onion_only = false;
    config.network.onlynet = Some(vec![PeerNetwork::Onion]);
    let mut through_tor = from_config(&config, &key, protocol, Some(&onion_proxy))
        .unwrap()
        .unwrap();
    assert_eq!(
        through_tor.addresses(std::slice::from_ref(&onion)),
        vec![with_peer(onion.clone(), key.public().to_peer_id())]
    );
    assert!(
        through_tor.look_up_route().is_err() && through_tor.announce_route().is_err(),
        "no Tor proxy before the onion service is up"
    );
    through_tor.pow_bits = TEST_POW_BITS;
    let (run_time, receiver) = watch::channel(Vec::new());
    let announcer = spawn_announcer(Arc::new(through_tor), receiver);

    // As when the Tor control port has made the service: the node sets the
    // Tor SOCKS port, then hands the announcer the address of the service.
    assert!(onion_proxy.set_if_unset(&tor.address));
    run_time.send_modify(|addresses| addresses.push(onion.clone()));
    let request = tor.next_request().await;
    assert_eq!(request.address_type, 3, "a name, not an address");
    assert_eq!(request.host, "relay.invalid".as_bytes());
    assert_eq!(request.port, 7447);
    let published = timeout(Duration::from_secs(10), async {
        loop {
            let first = relay.events.lock().unwrap().first().cloned();
            if let Some(event) = first {
                return event;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the onion address was never announced");
    announcer.abort();

    let announced: Vec<&str> = published
        .tags
        .iter()
        .filter(|tag| tag.first().map(String::as_str) == Some("addr"))
        .filter_map(|tag| tag.get(1).map(String::as_str))
        .collect();
    assert_eq!(
        announced,
        vec![with_peer(onion, key.public().to_peer_id()).to_string()]
    );
}

/// A node that dials every network and announces only its onion address
/// reaches the relays through Tor, so none sees its IP beside the address.
#[tokio::test]
async fn a_node_with_only_an_onion_address_announces_through_tor() {
    let (url, _relay) = spawn_relay().await;
    let relay_address: SocketAddr = url.trim_start_matches("ws://").parse().unwrap();
    let mut tor = TestSocksProxy::start(Some(relay_address), true).await;
    let mut config = crate::config::Config::load("../config.sample.toml").unwrap();
    config.network.nostr_relays = vec!["ws://relay.invalid:7447".to_string()];
    config.network.tor_proxy = Some(tor.address.clone());
    config.network.external_address =
        vec!["/onion3/2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid:6884".to_string()];
    assert!(config.network.dials_clearnet_directly());
    let proxy = OnionProxy::new(config.network.tor_proxy.clone());

    let mut own = from_config(
        &config,
        &node_key(),
        "/p2pool/test/sample/1.0.0",
        Some(&proxy),
    )
    .unwrap()
    .unwrap();
    assert_eq!(own.look_up_route(), Ok(Some(tor.address.clone())));
    own.pow_bits = TEST_POW_BITS;
    let (_run_time, receiver) = watch::channel(Vec::new());
    let announcer = spawn_announcer(Arc::new(own), receiver);
    let request = tor.next_request().await;
    announcer.abort();
    assert_eq!(request.host, "relay.invalid".as_bytes());
}

/// The Yggdrasil or I2P address of a host is there before Tor has made the
/// onion service, or without any Tor. Announced directly, a relay would see
/// the IP of the node beside it, and beside the onion address that follows
/// under the same key.
#[test]
fn a_node_that_announces_no_ip_never_announces_directly() {
    let mut config = crate::config::Config::load("../config.sample.toml").unwrap();
    config.network.external_address = vec![];
    assert!(config.network.dials_clearnet_directly());
    let key = node_key();
    let protocol = "/p2pool/test/sample/1.0.0";
    let yggdrasil: Multiaddr = "/ip6/201:2345:6789::1/tcp/6884".parse().unwrap();

    let onion_proxy = OnionProxy::new(None);
    let waits_for_tor = from_config(&config, &key, protocol, Some(&onion_proxy))
        .unwrap()
        .unwrap();
    assert_eq!(
        waits_for_tor.addresses(std::slice::from_ref(&yggdrasil)),
        [with_peer(yggdrasil.clone(), key.public().to_peer_id())]
    );
    assert!(waits_for_tor.announce_route().is_err());
    assert_eq!(waits_for_tor.look_up_route(), Ok(None));
    assert!(onion_proxy.set_if_unset("127.0.0.1:9050"));
    let through_tor = Ok(Some("127.0.0.1:9050".to_string()));
    assert_eq!(waits_for_tor.announce_route(), through_tor);

    config.network.external_address =
        vec!["/onion3/2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid:6884".to_string()];
    let without_tor = from_config(&config, &key, protocol, None).unwrap().unwrap();
    assert!(without_tor.addresses(&[yggdrasil]).is_empty());
    assert_eq!(without_tor.look_up_route(), Ok(None));
}

/// An announced IP address is in the open, so such a node reaches every relay
/// directly, those that refuse Tor too.
#[test]
fn a_node_that_announces_an_ip_reaches_the_relays_directly() {
    let mut config = crate::config::Config::load("../config.sample.toml").unwrap();
    config.network.nostr_relays = vec!["ws://relay.invalid:7447".to_string()];
    config.network.tor_proxy = Some("127.0.0.1:9050".to_string());
    config.network.external_address = vec!["/ip4/93.184.216.34/tcp/6884".to_string()];
    let proxy = OnionProxy::new(config.network.tor_proxy.clone());
    let own = from_config(
        &config,
        &node_key(),
        "/p2pool/test/sample/1.0.0",
        Some(&proxy),
    )
    .unwrap()
    .unwrap();
    assert_eq!(own.look_up_route(), Ok(None));
    assert_eq!(own.announce_route(), Ok(None));
}

/// When no relay answers through Tor, a node that dials IP addresses itself
/// asks them directly, and one that does not finds nobody.
#[tokio::test]
async fn a_look_up_asks_directly_when_no_relay_answers_through_tor() {
    let (url, _relay) = spawn_relay().await;
    let other = libp2p::identity::Keypair::generate_ed25519();
    let address = with_peer(
        "/ip4/127.0.0.1/tcp/6884".parse().unwrap(),
        other.public().to_peer_id(),
    );
    let event = sign_announcement(
        &nostr_keys(&other).unwrap(),
        TAG,
        std::slice::from_ref(&address),
        unix_now(),
        TEST_POW_BITS,
    );
    publish(&url, None, &event).await.unwrap();

    let own = libp2p::identity::Keypair::generate_ed25519();
    let mut own = seeds(&own, vec![url], true);
    own.relay_proxy = Some(OnionProxy::new(Some("127.0.0.1:1".to_string())));
    assert_eq!(
        own.look_up(&HashSet::new()).await,
        Ok(vec![(
            other.public().to_peer_id(),
            vec!["/ip4/127.0.0.1/tcp/6884".parse().unwrap()]
        )])
    );
    own.looks_up_directly = false;
    assert_eq!(own.look_up(&HashSet::new()).await, Ok(Vec::new()));
}

/// Every `external_address` is announced, one listed twice once.
#[test]
fn a_node_announces_each_of_its_external_addresses_once() {
    let key = node_key();
    let mut config = crate::config::Config::load("../config.sample.toml").unwrap();
    config.network.external_address = vec![
        "/ip4/203.0.113.5/tcp/6886".to_string(),
        "/ip6/2001:4860:4860::8888/tcp/6886".to_string(),
        "/ip4/203.0.113.5/tcp/6886".to_string(),
    ];
    let seeds = from_config(&config, &key, "/p2pool/test/sample/1.0.0", None)
        .unwrap()
        .unwrap();
    let peer = key.public().to_peer_id();
    assert_eq!(
        seeds.announce,
        vec![
            with_peer("/ip4/203.0.113.5/tcp/6886".parse().unwrap(), peer),
            with_peer("/ip6/2001:4860:4860::8888/tcp/6886".parse().unwrap(), peer),
        ]
    );
}
