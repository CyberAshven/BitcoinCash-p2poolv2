// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;
use std::sync::Mutex;
use tempfile::tempdir;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::Notify;

/// A private key in the binary form SAM gives it in base64: a destination of
/// 384 bytes of keys and padding, a key certificate (type 5) of 7 bytes, then
/// the private keys. Only the destination's bytes count for the address.
fn private_key_binary(fill: u8) -> Vec<u8> {
    let mut key = vec![fill; 384];
    key.extend_from_slice(&[5, 0, 7]);
    key.extend_from_slice(&[0, 7, 0, 4, 0, 0, 0]);
    key.extend(std::iter::repeat_n(0xAB, 288));
    key
}

fn private_key(fill: u8) -> String {
    i2p_base64().encode(private_key_binary(fill))
}

/// The `/garlic32` address of [`private_key`]: SHA-256 over its first 394
/// bytes, the destination with its certificate.
fn address_of(fill: u8) -> Multiaddr {
    let hash = Sha256::digest(&private_key_binary(fill)[..394]);
    Multiaddr::empty().with(Protocol::Garlic32(Cow::Owned(hash.to_vec())))
}

/// What the fake router does with one command line.
enum Answer {
    /// Send this line.
    Line(String),
    /// Send this line, then these bytes at once, and from then on echo
    /// whatever comes: the connection carries a stream.
    Stream(String, Vec<u8>),
}

/// A scripted SAM bridge on a local port. It answers each command line as
/// its script says, records the commands, and closes the connections it
/// holds when `close` is notified.
struct FakeSam {
    address: String,
    commands: Arc<Mutex<Vec<String>>>,
    close: Arc<Notify>,
}

impl FakeSam {
    async fn start(script: impl Fn(&str) -> Answer + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let commands = Arc::new(Mutex::new(Vec::new()));
        let close = Arc::new(Notify::new());
        let script = Arc::new(script);
        let (recorded, closing) = (Arc::clone(&commands), Arc::clone(&close));
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (script, recorded, closing) = (
                    Arc::clone(&script),
                    Arc::clone(&recorded),
                    Arc::clone(&closing),
                );
                tokio::spawn(async move {
                    let (reader, mut writer) = stream.into_split();
                    let mut reader = BufReader::new(reader);
                    loop {
                        let mut line = String::new();
                        tokio::select! {
                            read = reader.read_line(&mut line) => {
                                if !matches!(read, Ok(read) if read > 0) {
                                    return;
                                }
                            }
                            () = closing.notified() => return,
                        }
                        let line = line.trim_end().to_string();
                        recorded.lock().unwrap().push(line.clone());
                        match script(&line) {
                            Answer::Line(reply) => {
                                if writer
                                    .write_all(format!("{reply}\n").as_bytes())
                                    .await
                                    .is_err()
                                {
                                    return;
                                }
                            }
                            Answer::Stream(reply, data) => {
                                let mut sent = format!("{reply}\n").into_bytes();
                                sent.extend_from_slice(&data);
                                if writer.write_all(&sent).await.is_err() {
                                    return;
                                }
                                let mut reader = reader.into_inner();
                                let _ = tokio::io::copy(&mut reader, &mut writer).await;
                                return;
                            }
                        }
                    }
                });
            }
        });
        Self {
            address,
            commands,
            close,
        }
    }

    fn commands(&self) -> Vec<String> {
        self.commands.lock().unwrap().clone()
    }
}

/// A router that says hello and makes every session, giving `key` for a
/// transient one, forwards and resolves `peer` to `destination`.
fn router(key: String) -> impl Fn(&str) -> Answer + Send + Sync + 'static {
    move |command| {
        let reply = if command.starts_with("HELLO VERSION") {
            "HELLO REPLY RESULT=OK VERSION=3.1".to_string()
        } else if command.starts_with("SESSION CREATE") {
            let given = command
                .split_whitespace()
                .find_map(|word| word.strip_prefix("DESTINATION="))
                .unwrap();
            let returned = if given == "TRANSIENT" {
                key.as_str()
            } else {
                given
            };
            format!("SESSION STATUS RESULT=OK DESTINATION={returned}")
        } else if command.starts_with("STREAM FORWARD") {
            "STREAM STATUS RESULT=OK".to_string()
        } else {
            "SESSION STATUS RESULT=I2P_ERROR MESSAGE=\"unknown command\"".to_string()
        };
        Answer::Line(reply)
    }
}

fn service(sam: &str, target: Option<SocketAddr>, key_file: Option<PathBuf>) -> I2pService {
    I2pService {
        sam: sam.to_string(),
        target,
        key_file,
        saved_key_wait: Duration::ZERO,
    }
}

/// The next message the task sends the node actor, within 10 seconds.
async fn next_message(swarm_rx: &mut mpsc::Receiver<SwarmSend<u32>>) -> SwarmSend<u32> {
    timeout(Duration::from_secs(10), swarm_rx.recv())
        .await
        .expect("the node actor heard nothing")
        .expect("the task stopped")
}

/// Waits until `condition` holds, within 10 seconds.
async fn eventually(mut condition: impl FnMut() -> bool) {
    for _ in 0..200 {
        if condition() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the condition never held");
}

/// A 32-byte `/garlic32` address, alone or with a peer ID, is dialed at its
/// `.b32.i2p` name; nothing else is an I2P address.
#[test]
fn only_a_32_byte_garlic32_address_is_an_i2p_target() {
    let address = address_of(1);
    let host = garlic32_target(&address).unwrap();
    assert!(host.ends_with(".b32.i2p"), "{host}");
    assert_eq!(host.len(), 52 + ".b32.i2p".len());
    assert_eq!(format!("/garlic32/{}", &host[..52]), address.to_string());

    let peer = libp2p::PeerId::random();
    assert_eq!(
        garlic32_target(&address.clone().with(Protocol::P2p(peer))),
        Some(host)
    );
    assert_eq!(
        garlic32_target(&address.clone().with(Protocol::Tcp(1))),
        None
    );
    let short = Multiaddr::empty().with(Protocol::Garlic32(Cow::Owned(vec![7; 31])));
    assert_eq!(garlic32_target(&short), None);
    assert_eq!(
        garlic32_target(&"/ip4/1.2.3.4/tcp/6884".parse().unwrap()),
        None
    );
}

/// The address is the SHA-256 of the destination alone: 387 bytes plus its
/// certificate's length, not the private keys after it.
#[test]
fn the_address_hashes_the_destination_and_its_certificate() {
    assert_eq!(
        address_of_private_key(&private_key(1)).unwrap(),
        address_of(1)
    );
    assert_ne!(address_of(1), address_of(2));

    let mut changed_private_part = private_key_binary(1);
    *changed_private_part.last_mut().unwrap() = 0;
    assert_eq!(
        address_of_private_key(&i2p_base64().encode(&changed_private_part)).unwrap(),
        address_of(1)
    );

    // A certificate longer than the key, and a key shorter than 387 bytes.
    let mut overlong = private_key_binary(1);
    overlong[385..387].copy_from_slice(&1000u16.to_be_bytes());
    assert!(address_of_private_key(&i2p_base64().encode(&overlong)).is_err());
    assert!(address_of_private_key(&i2p_base64().encode([1u8; 386])).is_err());
    assert!(address_of_private_key("not+base64/").is_err());
}

/// A reply's first two words are its topic; a quoted value keeps its spaces.
#[test]
fn a_reply_is_parsed_into_its_topic_and_pairs() {
    let reply =
        parse_reply("STREAM STATUS RESULT=CANT_REACH_PEER MESSAGE=\"no \\\"lease\\\" set\"")
            .unwrap();
    assert_eq!(reply.topic, "STREAM STATUS");
    assert_eq!(reply.pairs["RESULT"], "CANT_REACH_PEER");
    assert_eq!(reply.pairs["MESSAGE"], "no \"lease\" set");
    assert_eq!(
        expect_ok(&reply, "STREAM STATUS", "STREAM CONNECT").unwrap_err(),
        "STREAM CONNECT: CANT_REACH_PEER (no \"lease\" set)"
    );
    assert!(
        expect_ok(
            &parse_reply("STREAM STATUS RESULT=OK").unwrap(),
            "STREAM STATUS",
            "x"
        )
        .is_ok()
    );
    assert!(
        expect_ok(
            &parse_reply("HELLO REPLY RESULT=OK").unwrap(),
            "STREAM STATUS",
            "x"
        )
        .is_err()
    );
    assert!(parse_reply("HELLO").is_err());
    assert!(parse_reply("A B C=\"open").is_err());
}

/// The first start makes a transient destination, saves its key readable by
/// the owner only, forwards inbound streams silently to the listen address
/// and advertises the destination; the next start sends the saved key, so the
/// address stays.
#[tokio::test]
async fn a_new_destination_is_saved_forwarded_and_kept() {
    let sam = FakeSam::start(router(private_key(1))).await;
    let directory = tempdir().unwrap();
    let key_file = directory.path().join("i2p_private_key");
    let target: SocketAddr = "127.0.0.1:6886".parse().unwrap();
    let session = I2pSession::new(sam.address.clone());
    let (swarm_tx, mut swarm_rx) = mpsc::channel(8);
    let task = spawn(
        service(&sam.address, Some(target), Some(key_file.clone())),
        session.clone(),
        swarm_tx,
    );
    assert!(matches!(
        next_message(&mut swarm_rx).await,
        SwarmSend::I2pServiceUp(address) if address == address_of(1)
    ));
    let id = session.id().expect("the session is up");
    assert!(id.starts_with("p2pool-"), "{id}");
    assert_eq!(fs::read_to_string(&key_file).unwrap(), private_key(1));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&key_file).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    let commands = sam.commands();
    assert!(commands.contains(&format!(
        "SESSION CREATE STYLE=STREAM ID={id} DESTINATION=TRANSIENT {SESSION_OPTIONS}"
    )));
    assert!(commands.contains(&format!(
        "STREAM FORWARD ID={id} PORT=6886 HOST=127.0.0.1 SILENT=true"
    )));
    drop(task);

    // A router that would give another key for a transient destination.
    let sam = FakeSam::start(router(private_key(2))).await;
    let (swarm_tx, mut swarm_rx) = mpsc::channel(8);
    let _task = spawn(
        service(&sam.address, Some(target), Some(key_file.clone())),
        I2pSession::new(sam.address.clone()),
        swarm_tx,
    );
    assert!(matches!(
        next_message(&mut swarm_rx).await,
        SwarmSend::I2pServiceUp(address) if address == address_of(1)
    ));
    assert!(
        sam.commands()
            .iter()
            .any(|command| command.contains(&format!("DESTINATION={}", private_key(1))))
    );
    assert_eq!(fs::read_to_string(&key_file).unwrap(), private_key(1));
}

/// A node that accepts no I2P peers opens a transient session to dial
/// through: no forward, no key saved and nothing advertised.
#[tokio::test]
async fn a_dial_only_session_is_transient_and_advertises_nothing() {
    let sam = FakeSam::start(router(private_key(1))).await;
    let session = I2pSession::new(sam.address.clone());
    let (swarm_tx, mut swarm_rx) = mpsc::channel::<SwarmSend<u32>>(8);
    let _task = spawn(service(&sam.address, None, None), session.clone(), swarm_tx);
    eventually(|| session.id().is_some()).await;
    assert!(
        !sam.commands()
            .iter()
            .any(|command| command.starts_with("STREAM FORWARD"))
    );
    assert!(
        timeout(Duration::from_millis(300), swarm_rx.recv())
            .await
            .is_err(),
        "a dial-only session is not advertised"
    );
}

/// When the router closes the session, the node stops advertising it and
/// the session's ID is cleared; the task opens a new session with the same
/// key, under a new ID, no sooner than the saved-key wait.
#[tokio::test]
async fn a_closed_session_is_reported_gone_and_opened_again() {
    let sam = FakeSam::start(router(private_key(1))).await;
    let directory = tempdir().unwrap();
    let session = I2pSession::new(sam.address.clone());
    let (swarm_tx, mut swarm_rx) = mpsc::channel(8);
    let wait = Duration::from_millis(1500);
    let _task = spawn(
        I2pService {
            saved_key_wait: wait,
            ..service(
                &sam.address,
                Some("127.0.0.1:6884".parse().unwrap()),
                Some(directory.path().join("i2p_private_key")),
            )
        },
        session.clone(),
        swarm_tx,
    );
    assert!(matches!(
        next_message(&mut swarm_rx).await,
        SwarmSend::I2pServiceUp(_)
    ));
    let first_id = session.id().unwrap();
    sam.close.notify_waiters();
    assert!(matches!(
        next_message(&mut swarm_rx).await,
        SwarmSend::I2pServiceDown(address) if address == address_of(1)
    ));
    let closed = tokio::time::Instant::now();
    assert!(matches!(
        next_message(&mut swarm_rx).await,
        SwarmSend::I2pServiceUp(address) if address == address_of(1)
    ));
    assert!(closed.elapsed() >= wait, "{:?}", closed.elapsed());
    assert_ne!(session.id().unwrap(), first_id);
}

/// i2pd keeps a closed session's destination for 5 seconds; the saved-key
/// wait outlasts them.
#[test]
fn the_saved_key_wait_outlasts_the_routers_cleanup() {
    assert!(SAVED_KEY_WAIT > Duration::from_secs(5));
    let config = Config::load("../config.sample.toml").unwrap();
    if let Some(service) = I2pService::from_config(&config) {
        assert_eq!(service.saved_key_wait, SAVED_KEY_WAIT);
    }
}

/// A dial the router answers with `INVALID_ID` ends the session: the node
/// stops advertising it and opens a new one, under a new ID.
#[tokio::test]
async fn a_session_the_router_no_longer_knows_is_opened_again() {
    let base = router(private_key(1));
    let sam = FakeSam::start(move |command| {
        if command.starts_with("NAMING LOOKUP") {
            Answer::Line(format!(
                "NAMING REPLY RESULT=OK VALUE={}",
                i2p_base64().encode(&private_key_binary(3)[..394])
            ))
        } else if command.starts_with("STREAM CONNECT") {
            Answer::Line("STREAM STATUS RESULT=INVALID_ID".to_string())
        } else {
            base(command)
        }
    })
    .await;
    let session = I2pSession::new(sam.address.clone());
    let (swarm_tx, mut swarm_rx) = mpsc::channel(8);
    let _task = spawn(
        service(&sam.address, Some("127.0.0.1:6884".parse().unwrap()), None),
        session.clone(),
        swarm_tx,
    );
    assert!(matches!(
        next_message(&mut swarm_rx).await,
        SwarmSend::I2pServiceUp(_)
    ));
    let first_id = session.id().unwrap();
    let mut transport = I2pTransport::new(session.clone());
    let opts = DialOpts {
        role: libp2p::core::Endpoint::Dialer,
        port_use: libp2p::core::transport::PortUse::New,
    };
    let Ok(dial) = transport.dial(address_of(3), opts) else {
        panic!("dialed while the session is up");
    };
    assert!(dial.await.unwrap_err().to_string().contains("INVALID_ID"));
    assert!(matches!(
        next_message(&mut swarm_rx).await,
        SwarmSend::I2pServiceDown(address) if address == address_of(1)
    ));
    assert!(matches!(
        next_message(&mut swarm_rx).await,
        SwarmSend::I2pServiceUp(address) if address == address_of(1)
    ));
    assert_ne!(session.id().unwrap(), first_id);
}

/// A router that refuses the session makes none, and a saved file that holds
/// no key stops the node from replacing it.
#[tokio::test]
async fn a_refused_session_or_a_broken_key_file_makes_no_session() {
    let sam = FakeSam::start(|command| {
        Answer::Line(if command.starts_with("HELLO") {
            "HELLO REPLY RESULT=OK VERSION=3.1".to_string()
        } else {
            "SESSION STATUS RESULT=DUPLICATED_DEST".to_string()
        })
    })
    .await;
    let target = Some("127.0.0.1:6884".parse().unwrap());
    assert!(matches!(
        open(&service(&sam.address, target, None), "p2pool-x").await,
        Err(Failure::Refused(error)) if error.contains("DUPLICATED_DEST")
    ));

    let directory = tempdir().unwrap();
    let key_file = directory.path().join("i2p_private_key");
    fs::write(&key_file, "not a key").unwrap();
    let sam = FakeSam::start(router(private_key(1))).await;
    assert!(matches!(
        open(&service(&sam.address, target, Some(key_file.clone())), "p2pool-y").await,
        Err(Failure::Refused(error)) if error.contains("does not hold an I2P private key")
    ));
    assert_eq!(fs::read_to_string(&key_file).unwrap(), "not a key");

    let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let nobody = closed.local_addr().unwrap().to_string();
    drop(closed);
    assert!(matches!(
        open(&service(&nobody, target, None), "p2pool-z").await,
        Err(Failure::Unreachable(_))
    ));
}

/// A dial looks the peer's name up, connects on the session, and hands over
/// the connection as the stream: bytes the router sends right after
/// `RESULT=OK`, in the same packet, are the stream's first.
#[tokio::test]
async fn a_dial_looks_up_the_peer_and_carries_the_stream() {
    let peer = address_of(3);
    let host = garlic32_target(&peer).unwrap();
    let peer_destination = i2p_base64().encode(&private_key_binary(3)[..394]);
    let expected_lookup = format!("NAMING LOOKUP NAME={host}");
    let lookup_reply = format!("NAMING REPLY RESULT=OK NAME={host} VALUE={peer_destination}");
    let expected_connect = format!("DESTINATION={peer_destination} SILENT=false");
    let sam = FakeSam::start(move |command| {
        if command.starts_with("HELLO") {
            Answer::Line("HELLO REPLY RESULT=OK VERSION=3.1".to_string())
        } else if command == expected_lookup {
            Answer::Line(lookup_reply.clone())
        } else if command.starts_with("STREAM CONNECT ID=p2pool-dial ")
            && command.ends_with(&expected_connect)
        {
            Answer::Stream("STREAM STATUS RESULT=OK".to_string(), b"first".to_vec())
        } else {
            Answer::Line("STREAM STATUS RESULT=INVALID_ID".to_string())
        }
    })
    .await;

    let session = I2pSession::new(sam.address.clone());
    let mut transport = I2pTransport::new(session.clone());
    let opts = DialOpts {
        role: libp2p::core::Endpoint::Dialer,
        port_use: libp2p::core::transport::PortUse::New,
    };
    assert!(
        matches!(
            transport.dial(peer.clone(), opts),
            Err(TransportError::MultiaddrNotSupported(_))
        ),
        "no dial before the session is up"
    );
    assert!(matches!(
        transport.dial("/ip4/1.2.3.4/tcp/6884".parse().unwrap(), opts),
        Err(TransportError::MultiaddrNotSupported(_))
    ));

    session.set_id(Some("p2pool-dial".to_string()));
    let peer_id = libp2p::PeerId::random();
    let Ok(dial) = transport.dial(peer.with(Protocol::P2p(peer_id)), opts) else {
        panic!("a /garlic32 address is dialed once the session is up");
    };
    let mut stream = dial.await.unwrap().0;
    let mut first = [0u8; 5];
    stream.read_exact(&mut first).await.unwrap();
    assert_eq!(&first, b"first");
    stream.write_all(b"echo").await.unwrap();
    let mut echoed = [0u8; 4];
    stream.read_exact(&mut echoed).await.unwrap();
    assert_eq!(&echoed, b"echo");

    // The session is gone: the router refuses the ID.
    session.set_id(Some("p2pool-gone".to_string()));
    let Ok(dial) = transport.dial(address_of(3), opts) else {
        panic!("dialed while the session is up");
    };
    let error = dial.await.unwrap_err().to_string();
    assert!(error.contains("INVALID_ID"), "{error}");
    assert_eq!(session.id(), None, "the router no longer knows the session");

    // An answer for an older ID leaves a newer session alone.
    session.set_id(Some("p2pool-dial".to_string()));
    session.forget("p2pool-gone");
    assert_eq!(session.id().as_deref(), Some("p2pool-dial"));
}

/// The session `i2p_sam` asks for: forwarding to the listen address, the
/// unspecified one as loopback, with the key beside the store; dial-only and
/// keyless without `listen_i2p`; none when `onlynet` leaves I2P out.
#[test]
fn the_service_follows_the_config() {
    let mut config = Config::load("../config.sample.toml").unwrap();
    config.store.path = "/srv/p2pool/store.db".to_string();
    config.network.listen_address = vec!["/ip4/0.0.0.0/tcp/6884".to_string()];
    assert!(I2pService::from_config(&config).is_none(), "no i2p_sam");

    config.network.i2p_sam = Some("127.0.0.1:7656".to_string());
    let service = I2pService::from_config(&config).unwrap();
    assert_eq!(service.sam, "127.0.0.1:7656");
    assert_eq!(service.target, Some("127.0.0.1:0".parse().unwrap()));
    assert_eq!(
        service.key_file,
        Some(PathBuf::from("/srv/p2pool/i2p_private_key"))
    );

    config.network.ephemeral_node_key = true;
    assert_eq!(I2pService::from_config(&config).unwrap().key_file, None);
    config.network.ephemeral_node_key = false;

    config.network.listen_i2p = false;
    let service = I2pService::from_config(&config).unwrap();
    assert_eq!((service.target, service.key_file), (None, None));
    config.network.listen_i2p = true;

    config.network.onlynet = Some(vec![PeerNetwork::Ipv4]);
    assert!(I2pService::from_config(&config).is_none());
    config.network.onlynet = Some(vec![PeerNetwork::I2p]);
    assert!(I2pService::from_config(&config).is_some());
}

/// Through the node's whole dial path, an I2P-only node hands a `/garlic32`
/// address to its I2P session and refuses an IP address before connecting.
#[tokio::test]
async fn an_i2p_only_node_dials_i2p_through_the_session_alone() {
    use super::super::base_transport;
    use super::super::connection_tracker::BlockedIps;
    use super::super::yggdrasil::Yggdrasil;
    use libp2p::tcp::Config as TcpConfig;

    let peer_destination = i2p_base64().encode(&private_key_binary(4)[..394]);
    let sam = FakeSam::start(move |command| {
        if command.starts_with("HELLO") {
            Answer::Line("HELLO REPLY RESULT=OK VERSION=3.1".to_string())
        } else if command.starts_with("NAMING LOOKUP") {
            Answer::Line(format!("NAMING REPLY RESULT=OK VALUE={peer_destination}"))
        } else {
            Answer::Stream("STREAM STATUS RESULT=OK".to_string(), Vec::new())
        }
    })
    .await;
    let network = crate::config::NetworkConfig {
        i2p_sam: Some(sam.address.clone()),
        onlynet: Some(vec![PeerNetwork::I2p]),
        ..crate::config::NetworkConfig::default()
    };
    let session = I2pSession::new(sam.address.clone());
    session.set_id(Some("p2pool-path".to_string()));
    let mut transport = base_transport(
        TcpConfig::default(),
        &network,
        BlockedIps::default(),
        None,
        Some(session),
        Yggdrasil::new(false),
        false,
    );
    let opts = DialOpts {
        role: libp2p::core::Endpoint::Dialer,
        port_use: libp2p::core::transport::PortUse::New,
    };
    assert!(
        transport
            .dial("/ip4/127.0.0.1/tcp/1".parse().unwrap(), opts)
            .is_err(),
        "an I2P-only node dials no IP"
    );
    let Ok(dial) = transport.dial(address_of(4), opts) else {
        panic!("an I2P-only node dials an I2P address");
    };
    dial.await.unwrap();
    assert!(
        sam.commands()
            .iter()
            .any(|command| command.starts_with("STREAM CONNECT ID=p2pool-path "))
    );
}
