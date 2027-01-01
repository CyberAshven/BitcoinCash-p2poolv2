// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! WalletConnect HD (BCH `bch-wc2`) in Rust.
//!
//! The node acts as the dapp: it generates a `wc:` pairing URI, proposes a
//! `bch` session once, keeps the resulting session in memory for later
//! tickets, reads the wallet's addresses with `bch_getAddresses`, finds one
//! with share work, asks the wallet to sign the ticket line with
//! `bch_signMessage`, verifies the recoverable signature, and submits the
//! ticket through the existing out-of-band service. For a miner's login
//! ([`login`]) it asks for the addresses alone.
//!
//! No browser script or browser SDK is involved. The relay connection is
//! opened only while a ticket or a login waits for the wallet, which can
//! answer from its relay inbox when the user opens it.

use super::connector::{
    Connector, Job, JobStatus, Sessions as StatusSessions, WalletRelay, chain_id, random_bytes,
    send, status_page_for, token, unix_now, wanted_network_class,
};
use super::login::{self, HELP};
use super::wizard::{self, Errand, Stop};
use super::{FORM, PAGE};
use crate::api::dashboard::DashboardState;
use crate::api::endpoints::out_of_band::OutOfBand;
use crate::api::server::WebOptions;
use axum::Extension;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::response::Response;
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
#[cfg(test)]
use bitcoin::Txid;
use bitcoin::hashes::{Hash, sha256};
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use ed25519_dalek::{Signer as _, SigningKey};
use futures::StreamExt;
use hkdf::Hkdf;
use p2poolv2_lib::address::payout_address::PayoutAddress;
use p2poolv2_lib::config::BitcoinCashNetwork;
use p2poolv2_lib::node::relay_socket::RelaySocket;
use p2poolv2_lib::out_of_band::note::KeyHash;
use p2poolv2_lib::shares::bch_script::p2pkh_hash;
use serde_json::{Value, json};
use sha2::Sha256;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tracing::debug;
use x25519_dalek::{PublicKey as X25519PublicKey, StaticSecret};

/// The WalletConnect relay.
const RELAY_URL: &str = "wss://relay.walletconnect.org/";
/// The public WalletConnect project id shipped for the relay connection.
/// Can be overridden with `P2POOL_WALLETCONNECT_PROJECT_ID`.
const PROJECT_ID: &str = "f62aa2bb589104d059ca7b5bb64b18fb";
/// The relay protocol name in the pairing URI.
const RELAY_PROTOCOL: &str = "irn";

/// How long a pairing URI stays valid.
const PAIRING_TTL: u64 = 300;
/// How long a request and its relay copy stay valid.
const REQUEST_TTL: u64 = 600;
/// How long to wait for a wallet to pair.
const PAIRING_WAIT: Duration = Duration::from_secs(10 * 60);
/// How long to wait for a wallet's signature, including while it is offline.
const SIGNING_WAIT: Duration = Duration::from_secs(10 * 60);
/// A saved WalletConnect session expires after this many seconds.
const SESSION_TTL: u64 = 7 * 24 * 60 * 60;
/// A session delete and its response stay in the relay for a day.
const SESSION_DELETE_TTL: u64 = 24 * 60 * 60;
/// How many messages of a wallet may wait to be read, each of at most
/// 256 KiB.
const UNREAD_MESSAGES: usize = 16;
/// The code with which either side ends a session.
const USER_DISCONNECTED: i64 = 6000;
/// The relay's codes for having too much to do and for trouble of its own. Both
/// pass.
const PASSING_ERRORS: [i64; 2] = [3001, -32603];
/// How long the relay may take to answer a command.
const ANSWER_WAIT: Duration = Duration::from_secs(15);
/// The picture a wallet shows beside this node's name.
const ICON_URL: &str = "https://raw.githubusercontent.com/CyberAshven/BitcoinCash-p2poolv2/main/packaging/umbrel/bch-p2pool/icon.png";
/// What a page shows while an earlier ticket uses the same wallet.
const EARLIER_REQUEST: &str =
    "The wallet still has an earlier request of yours. Answer that one first, then this one comes.";
/// How long a ticket waits for the earlier ones. Its page would be gone after
/// [`SESSION_LIFETIME`](super::connector::SESSION_LIFETIME).
const TURN_WAIT: Duration = Duration::from_secs(25 * 60);
/// What a page shows when the earlier tickets took that long.
const TURN_MISSED: &str = "The wallet did not get to this transaction, because it still has earlier requests of yours. Answer those first, then send this one again.";

/// The connected WalletConnect session kept between tickets.
#[derive(Debug, Clone)]
pub(crate) struct SavedSession {
    topic: String,
    sym_key: [u8; 32],
    /// What this node logged in to the relay with when it made the session. The
    /// relay takes messages for a session only from the two that made it.
    relay_key: [u8; 32],
    wallet_name: String,
    methods: Vec<String>,
    expiry: u64,
}

impl SavedSession {
    /// Whether `other` is this session. The wallet may have changed its methods
    /// or its end meanwhile.
    fn is(&self, other: &Self) -> bool {
        self.topic == other.topic
    }

    fn is_usable(&self, now: u64) -> bool {
        self.expiry > now + 60
            && self.methods.iter().any(|m| m == "bch_signMessage")
            && self.methods.iter().any(|m| m == "bch_getAddresses")
    }
}

/// The sessions and paired wallet for this node's WalletConnect connector.
#[derive(Clone, Default)]
pub(crate) struct Sessions {
    jobs: StatusSessions,
    paired: Arc<Mutex<Option<SavedSession>>>,
    /// Held by the ticket that uses the kept session.
    in_use: Arc<Mutex<()>>,
}

impl Sessions {
    pub(crate) fn jobs(&self) -> &StatusSessions {
        &self.jobs
    }

    async fn saved(&self) -> Option<SavedSession> {
        let now = unix_now();
        let mut paired = self.paired.lock().await;
        if paired
            .as_ref()
            .is_some_and(|session| !session.is_usable(now))
        {
            *paired = None;
        }
        paired.clone()
    }

    /// Keep `session` for the operator's next ticket. Returns false when it
    /// can sign none, or another is kept already.
    async fn keep(&self, session: &SavedSession) -> bool {
        let mut paired = self.paired.lock().await;
        if paired.as_ref().is_some_and(|kept| !kept.is(session)) {
            return false;
        }
        *paired = session.is_usable(unix_now()).then(|| session.clone());
        paired.is_some()
    }

    /// Drop `session`, if it is the one kept.
    async fn forget(&self, session: &SavedSession) {
        self.paired.lock().await.take_if(|kept| kept.is(session));
    }

    /// Keep a wallet that an operator signed a ticket with.
    #[cfg(test)]
    pub(crate) async fn keep_for_test(&self) {
        let sym_key = random_bytes::<32>();
        let session = SavedSession {
            topic: hex::encode(sym_key),
            sym_key,
            relay_key: random_bytes::<32>(),
            wallet_name: "The operator's wallet".to_string(),
            methods: vec![
                "bch_getAddresses".to_string(),
                "bch_signMessage".to_string(),
            ],
            expiry: unix_now() + SESSION_TTL,
        };
        assert!(self.keep(&session).await);
    }

    #[cfg(test)]
    pub(crate) async fn insert_for_test(
        &self,
        token: String,
        status: JobStatus,
        back: &'static str,
    ) {
        self.jobs.insert_for_test(token, status, back).await;
    }
}

/// A freshly generated pairing URI.
struct PairingMaterial {
    sym_key: [u8; 32],
    topic: String,
    uri: String,
}

impl PairingMaterial {
    /// What the page shows until a wallet takes the pairing.
    fn status(&self) -> JobStatus {
        JobStatus::Pairing {
            uri: self.uri.clone(),
            qr: wizard::qr_svg(&self.uri),
        }
    }
}

/// The relay settings for one WalletConnect session.
struct RelayConfig {
    base: String,
    audience: String,
    project_id: String,
    /// The Tor proxy the relay is reached through, if any.
    proxy: Option<String>,
}

impl RelayConfig {
    fn from_env(proxy: Option<String>) -> Self {
        let project_id = std::env::var("P2POOL_WALLETCONNECT_PROJECT_ID")
            .ok()
            .filter(|id| !id.trim().is_empty())
            .unwrap_or_else(|| PROJECT_ID.to_string());
        let base = std::env::var("P2POOL_WALLETCONNECT_RELAY_URL")
            .unwrap_or_else(|_| RELAY_URL.to_string());
        let audience = base.trim_end_matches('/').to_string();
        Self {
            base,
            audience,
            project_id,
            proxy,
        }
    }

    /// The relay, with a fresh login of `relay_key` in its URL.
    fn relay(&self, relay_key: &[u8; 32]) -> WalletRelay {
        WalletRelay {
            url: relay_url(
                &self.base,
                &self.audience,
                &self.project_id,
                relay_key,
                unix_now(),
            ),
            proxy: self.proxy.clone(),
        }
    }
}

/// Start an operator's WalletConnect session for `way` (`fast` or
/// `private`). Returns the status page token.
pub(crate) async fn start_operator(
    out_of_band: &OutOfBand,
    transactions: &str,
    way: &str,
    network: BitcoinCashNetwork,
) -> Result<String, String> {
    let (line, finish) = wizard::prepare_operator(out_of_band, transactions, way, network).await?;
    let errand = Errand::Ticket { line, finish };
    let relay = RelayConfig::from_env(out_of_band.wallet_relay_proxy.clone());
    spawn_session(out_of_band, token(), errand, FORM, true, relay).await
}

/// Start a public visitor's WalletConnect session. Returns the status page
/// token.
pub(crate) async fn start_visitor(
    out_of_band: &OutOfBand,
    transactions: &str,
    network: BitcoinCashNetwork,
) -> Result<String, String> {
    let (line, finish) = wizard::prepare_visitor(out_of_band, transactions, network).await?;
    let errand = Errand::Ticket { line, finish };
    let relay = RelayConfig::from_env(out_of_band.wallet_relay_proxy.clone());
    spawn_session(out_of_band, token(), errand, PAGE, false, relay).await
}

/// Start a WalletConnect session that reads the addresses of a miner's login.
/// Returns the status page token.
pub(crate) async fn start_login(
    out_of_band: &OutOfBand,
    network: BitcoinCashNetwork,
) -> Result<String, String> {
    let errand = wizard::prepare_login(out_of_band, network).await?;
    let relay = RelayConfig::from_env(out_of_band.wallet_relay_proxy.clone());
    spawn_session(out_of_band, token(), errand, HELP, false, relay).await
}

/// Start a visitor's session for a line of its own, for tests of the session
/// setup.
#[cfg(test)]
pub(crate) async fn start_visitor_for_test(
    out_of_band: &OutOfBand,
    network: BitcoinCashNetwork,
) -> Result<String, String> {
    let finish = wizard::Finish::Voucher {
        id: Txid::from_byte_array([0x22; 32]),
        until: 123_456,
        network,
        raw: vec![vec![0xaa]],
    };
    let line = "P2Pool chipnet: test".to_string();
    let errand = Errand::Ticket { line, finish };
    let relay = RelayConfig::from_env(out_of_band.wallet_relay_proxy.clone());
    spawn_session(out_of_band, token(), errand, PAGE, false, relay).await
}

async fn spawn_session(
    out_of_band: &OutOfBand,
    token: String,
    errand: Errand,
    back: &'static str,
    reuse: bool,
    relay: RelayConfig,
) -> Result<String, String> {
    let saved = if reuse {
        out_of_band.walletconnect.saved().await
    } else {
        None
    };
    let (initial, pairing) = match &saved {
        Some(session) => (
            JobStatus::Connecting {
                wallet: session.wallet_name.clone(),
            },
            None,
        ),
        None => {
            let material = pairing_material();
            (material.status(), Some(material))
        }
    };
    let job = Arc::new(Mutex::new(Job::with_connector(
        Connector::WalletConnect,
        initial,
        back,
    )));
    let shown = job.clone();
    let notes = out_of_band.notes.clone();
    let sessions = out_of_band.walletconnect.clone();
    let work = async move {
        let outcome = match saved {
            Some(kept) => run_in_turn(&shown, kept, errand, &notes, &sessions, &relay).await,
            None => {
                run_session_on(
                    &shown, None, pairing, errand, &notes, &sessions, reuse, &relay,
                )
                .await
            }
        };
        let status = outcome.unwrap_or_else(|reason| JobStatus::Failed { reason });
        shown.lock().await.show(status);
    };
    let sessions = out_of_band.walletconnect.jobs();
    sessions.start(token.clone(), job, reuse, work).await?;
    Ok(token)
}

fn pairing_material() -> PairingMaterial {
    let sym_key = random_bytes::<32>();
    let topic = hex::encode(sha256::Hash::hash(&sym_key).to_byte_array());
    let expiry = unix_now() + PAIRING_TTL;
    let uri = format!(
        "wc:{topic}@2?relay-protocol={RELAY_PROTOCOL}&symKey={}&expiryTimestamp={expiry}",
        hex::encode(sym_key)
    );
    PairingMaterial {
        sym_key,
        topic,
        uri,
    }
}

/// The relay URL with a fresh EdDSA JWT and the project id. The relay knows
/// this node by `relay_key`, which signs the JWT.
pub(crate) fn relay_url(
    base: &str,
    audience: &str,
    project_id: &str,
    relay_key: &[u8; 32],
    now: u64,
) -> String {
    let signing = SigningKey::from_bytes(relay_key);
    let mut issuer_bytes = vec![0xed, 0x01];
    issuer_bytes.extend_from_slice(signing.verifying_key().as_bytes());
    let issuer = format!("did:key:z{}", bs58::encode(issuer_bytes).into_string());
    let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"EdDSA","typ":"JWT"}"#);
    let claims = json!({
        "iss": issuer,
        "sub": hex::encode(random_bytes::<32>()),
        "aud": audience,
        "iat": now,
        "exp": now + 86_400,
    });
    let claims = URL_SAFE_NO_PAD.encode(claims.to_string());
    let data = format!("{header}.{claims}");
    let signature = signing.sign(data.as_bytes());
    let token = format!("{data}.{}", URL_SAFE_NO_PAD.encode(signature.to_bytes()));
    let user_agent = format!(
        "wc-2/rust-p2poolv2-{}/{}",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS
    );
    format!(
        "{}/?auth={}&projectId={}&ua={}&useOnCloseEvent=true",
        base.trim_end_matches('/'),
        percent_encode(&token),
        percent_encode(project_id),
        percent_encode(&user_agent)
    )
}

fn percent_encode(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn seal(key: &[u8; 32], message: &[u8]) -> String {
    let iv = random_bytes::<12>();
    let cipher = ChaCha20Poly1305::new(<&Key>::from(key));
    let sealed = cipher
        .encrypt(<&Nonce>::from(&iv), message)
        .expect("ChaCha20-Poly1305 encrypts");
    let mut out = Vec::with_capacity(1 + iv.len() + sealed.len());
    out.push(0);
    out.extend_from_slice(&iv);
    out.extend_from_slice(&sealed);
    STANDARD.encode(out)
}

fn open(key: &[u8; 32], text: &str) -> Result<Vec<u8>, String> {
    let bytes = STANDARD
        .decode(text.as_bytes())
        .map_err(|error| format!("not base64: {error}"))?;
    if bytes.first() != Some(&0) || bytes.len() < 1 + 12 + 16 {
        return Err("not a type 0 WalletConnect envelope".to_string());
    }
    let iv: [u8; 12] = bytes[1..13]
        .try_into()
        .map_err(|_| "not a type 0 WalletConnect envelope".to_string())?;
    let sealed = &bytes[13..];
    let cipher = ChaCha20Poly1305::new(<&Key>::from(key));
    cipher
        .decrypt(<&Nonce>::from(&iv), sealed)
        .map_err(|_| "the envelope did not decrypt".to_string())
}

/// A request to the relay, and where its answer goes.
struct Command {
    method: &'static str,
    params: Value,
    reply: oneshot::Sender<Result<(), Stop>>,
}

/// A message delivered on a subscribed relay topic.
struct Incoming {
    topic: String,
    message: String,
}

/// A small JSON-RPC client for the WalletConnect relay.
struct RelayClient {
    commands: mpsc::Sender<Command>,
    incoming: mpsc::Receiver<Incoming>,
}

impl RelayClient {
    async fn connect(relay: &WalletRelay) -> Result<Self, String> {
        let socket = relay
            .connect()
            .await
            .map_err(|error| format!("Could not reach the WalletConnect relay: {error}"))?;
        let (commands, next_commands) = mpsc::channel(1);
        let (messages, incoming) = mpsc::channel(UNREAD_MESSAGES);
        let link = RelayLink {
            socket,
            waiting: HashMap::new(),
            next_id: next_id(),
            messages,
        };
        tokio::spawn(link.run(next_commands));
        Ok(Self { commands, incoming })
    }

    async fn subscribe(&self, topic: &str) -> Result<(), Stop> {
        self.ask("irn_subscribe", json!({"topic": topic})).await
    }

    /// Leave `message` for the wallet.
    async fn publish(
        &self,
        topic: &str,
        message: String,
        ttl: u64,
        tag: u32,
        prompt: bool,
    ) -> Result<(), Stop> {
        let params = json!({
            "topic": topic,
            "message": message,
            "ttl": ttl,
            "tag": tag,
            "prompt": prompt,
        });
        self.ask("irn_publish", params).await
    }

    /// Send the relay a request and wait until it has done it.
    async fn ask(&self, method: &'static str, params: Value) -> Result<(), Stop> {
        let (reply, answer) = oneshot::channel();
        let command = Command {
            method,
            params,
            reply,
        };
        let answered = tokio::time::timeout(ANSWER_WAIT, async {
            self.commands.send(command).await.ok()?;
            answer.await.ok()
        });
        answered
            .await
            .map_err(|_| "The WalletConnect relay did not answer.".to_string())?
            .ok_or_else(|| "The WalletConnect relay closed the connection.".to_string())?
    }
}

/// The connection of a [`RelayClient`]. One task reads and writes it, so nothing
/// piles up between the two: it reads the relay's next message once its answer
/// to the last one is sent.
struct RelayLink {
    socket: RelaySocket,
    /// Where the answers to the requests go, by the id of each request.
    waiting: HashMap<u64, oneshot::Sender<Result<(), Stop>>>,
    next_id: u64,
    messages: mpsc::Sender<Incoming>,
}

impl RelayLink {
    /// Serve the client until it or the relay is gone.
    async fn run(mut self, mut commands: mpsc::Receiver<Command>) {
        let mut served = Ok(());
        while served.is_ok() {
            served = self.serve(&mut commands).await;
        }
        let _ = tokio::time::timeout(ANSWER_WAIT, self.socket.close(None)).await;
        debug!("The connection to the WalletConnect relay ended: {served:?}");
    }

    /// Send the client's next request, or read the relay's next message.
    async fn serve(&mut self, commands: &mut mpsc::Receiver<Command>) -> Result<(), String> {
        tokio::select! {
            command = commands.recv() => {
                self.request(command.ok_or("nobody needs it any more")?).await
            }
            frame = self.socket.next() => {
                match frame.ok_or("the relay closed it")?.map_err(|error| error.to_string())? {
                    WsMessage::Text(text) => self.read(&text).await,
                    _ => Ok(()),
                }
            }
        }
    }

    async fn request(&mut self, command: Command) -> Result<(), String> {
        let id = self.next_id;
        self.next_id += 1;
        self.waiting.insert(id, command.reply);
        let request = json!({
            "id": id,
            "jsonrpc": "2.0",
            "method": command.method,
            "params": command.params,
        });
        send(&mut self.socket, request.to_string()).await
    }

    /// Take a message of the relay: one from a wallet, for which it wants a
    /// receipt, or the answer to a request.
    async fn read(&mut self, text: &str) -> Result<(), String> {
        let message: Value = serde_json::from_str(text).unwrap_or_default();
        if message["method"] == "irn_subscription" {
            self.deliver(&message["params"]["data"]);
            let receipt = json!({"id": message["id"], "jsonrpc": "2.0", "result": true});
            return send(&mut self.socket, receipt.to_string()).await;
        }
        let id = &message["id"];
        let id = id.as_u64().or_else(|| id.as_str()?.parse().ok());
        if let Some(reply) = id.and_then(|id| self.waiting.remove(&id)) {
            let answer = message
                .get("error")
                .map_or(Ok(()), |error| Err(refused(error)));
            let _ = reply.send(answer);
        }
        Ok(())
    }

    /// Hand a wallet's message on. What it sends faster than this node reads is
    /// lost.
    fn deliver(&self, data: &Value) {
        if let (Some(topic), Some(message)) = (data["topic"].as_str(), data["message"].as_str()) {
            let _ = self.messages.try_send(Incoming {
                topic: topic.to_string(),
                message: message.to_string(),
            });
        }
    }
}

/// Why the relay does not take a request, by its `error`. What it refuses once
/// it refuses again, so the session is of no use after that, unless the relay
/// only has too much to do.
fn refused(error: &Value) -> Stop {
    let message = error["message"].as_str().unwrap_or("relay error");
    if error["code"]
        .as_i64()
        .is_some_and(|code| PASSING_ERRORS.contains(&code))
    {
        Stop::Failed(format!(
            "The WalletConnect relay cannot do this right now: {message}. Try again in a minute."
        ))
    } else {
        Stop::unfit(format!(
            "The WalletConnect relay refused the request: {message}. Pair the wallet again."
        ))
    }
}

fn response(id: u64, result: Value) -> Value {
    json!({"id": id, "jsonrpc": "2.0", "result": result})
}

fn rpc_error_message(value: &Value) -> String {
    let error = &value["error"];
    let code = error.get("code").and_then(Value::as_i64).unwrap_or(0);
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("the wallet rejected the request");
    format!("{message} ({code})")
}

/// The methods a wallet has to offer for `errand`.
fn methods_for(errand: &Errand) -> &'static [&'static str] {
    if errand.needs_signature() {
        &["bch_getAddresses", "bch_signMessage"]
    } else {
        &["bch_getAddresses"]
    }
}

/// Establish a fresh pairing over the relay, where this node logged in with
/// `relay_key`, for `errand` and return the session.
async fn establish_session(
    relay: &mut RelayClient,
    relay_key: [u8; 32],
    pairing: &PairingMaterial,
    chain: &str,
    errand: &Errand,
) -> Result<SavedSession, String> {
    relay
        .subscribe(&pairing.topic)
        .await
        .map_err(Stop::into_reason)?;
    let proposal_id = next_id();
    let session_keys = StaticSecret::from(random_bytes::<32>());
    let session_public = X25519PublicKey::from(&session_keys).to_bytes();
    let proposal = json!({
        "id": proposal_id,
        "jsonrpc": "2.0",
        "method": "wc_sessionPropose",
        "params": {
            "id": proposal_id,
            "pairingTopic": pairing.topic,
            "relays": [{"protocol": RELAY_PROTOCOL}],
            "requiredNamespaces": {},
            "optionalNamespaces": {
                "bch": {
                    "chains": [chain],
                    "methods": methods_for(errand),
                    "events": ["addressesChanged"],
                }
            },
            "proposer": {
                "publicKey": hex::encode(session_public),
                "metadata": {
                    "name": "P2Poolv2",
                    "description": "A node of the P2Pool v2 mining pool",
                    "url": "https://github.com/CyberAshven/BitcoinCash-p2poolv2",
                    "icons": [ICON_URL],
                },
            },
            "expiryTimestamp": unix_now() + PAIRING_TTL,
        },
    });
    let sealed = seal(
        &pairing.sym_key,
        serde_json::to_string(&proposal)
            .map_err(|error| error.to_string())?
            .as_bytes(),
    );
    relay
        .publish(&pairing.topic, sealed, PAIRING_TTL, 1100, true)
        .await
        .map_err(Stop::into_reason)?;

    let deadline = tokio::time::Instant::now() + PAIRING_WAIT;
    let mut session_key: Option<[u8; 32]> = None;
    let mut session_topic: Option<String> = None;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err("The wallet did not answer the pairing in time. Scan the code or open the link in your WalletConnect wallet and try again.".to_string());
        }
        let incoming = tokio::time::timeout(remaining, relay.incoming.recv())
            .await
            .map_err(|_| "The wallet did not answer the pairing in time. Scan the code or open the link in your WalletConnect wallet and try again.".to_string())?
            .ok_or_else(|| "The WalletConnect relay closed the connection.".to_string())?;
        let (key, is_pairing) = if incoming.topic == pairing.topic {
            (&pairing.sym_key, true)
        } else if session_topic.as_deref() == Some(incoming.topic.as_str()) {
            match &session_key {
                Some(key) => (key, false),
                None => continue,
            }
        } else {
            continue;
        };
        let Ok(plain) = open(key, &incoming.message) else {
            continue;
        };
        let Ok(value) = serde_json::from_slice::<Value>(&plain) else {
            continue;
        };
        if is_pairing {
            if value.get("method").is_none()
                && value.get("id").and_then(Value::as_u64) == Some(proposal_id)
            {
                if value.get("error").is_some() {
                    return Err(format!(
                        "The wallet rejected the pairing: {}",
                        rpc_error_message(&value)
                    ));
                }
                let Some(responder) = value
                    .get("result")
                    .and_then(|result| result.get("responderPublicKey"))
                    .and_then(Value::as_str)
                else {
                    return Err("The wallet sent no responder public key.".to_string());
                };
                let peer: [u8; 32] = hex::decode(responder)
                    .map_err(|_| "The wallet sent an invalid public key.".to_string())?
                    .try_into()
                    .map_err(|_| "The wallet sent an invalid public key.".to_string())?;
                let shared = session_keys.diffie_hellman(&X25519PublicKey::from(peer));
                let hk = Hkdf::<Sha256>::new(None, shared.as_bytes());
                let mut derived = [0u8; 32];
                hk.expand(&[], &mut derived)
                    .map_err(|_| "Could not derive the session key.".to_string())?;
                let topic = hex::encode(sha256::Hash::hash(&derived).to_byte_array());
                relay.subscribe(&topic).await.map_err(Stop::into_reason)?;
                session_key = Some(derived);
                session_topic = Some(topic);
            } else if let Some(method) = value.get("method").and_then(Value::as_str) {
                // Pairing ping/delete from the wallet.
                if let Some(id) = value.get("id").and_then(Value::as_u64) {
                    if method == "wc_sessionPing" || method == "wc_pairingPing" {
                        let reply = seal(
                            &pairing.sym_key,
                            response(id, Value::Bool(true)).to_string().as_bytes(),
                        );
                        let _ = relay.publish(&pairing.topic, reply, 30, 1003, false).await;
                    } else if method == "wc_pairingDelete" || method == "wc_sessionDelete" {
                        let reply = seal(
                            &pairing.sym_key,
                            response(id, Value::Bool(true)).to_string().as_bytes(),
                        );
                        let (ttl, tag) = if method == "wc_sessionDelete" {
                            (SESSION_DELETE_TTL, 1113)
                        } else {
                            (SESSION_DELETE_TTL, 1001)
                        };
                        let _ = relay.publish(&pairing.topic, reply, ttl, tag, false).await;
                        return Err("The wallet closed the pairing.".to_string());
                    }
                }
            }
            continue;
        }
        let Some(key) = &session_key else {
            continue;
        };
        let Some(topic) = &session_topic else {
            continue;
        };
        if value.get("method").and_then(Value::as_str) == Some("wc_sessionSettle") {
            let Some(request_id) = value.get("id").and_then(Value::as_u64) else {
                continue;
            };
            let settled = match parse_settle(&value["params"], chain, errand) {
                Ok(settled) => settled,
                Err(reason) => {
                    refuse_settle(relay, topic, key, request_id, &reason).await;
                    return Err(reason);
                }
            };
            let reply = seal(
                key,
                response(request_id, Value::Bool(true))
                    .to_string()
                    .as_bytes(),
            );
            let _ = relay.publish(topic, reply, PAIRING_TTL, 1103, false).await;
            return Ok(SavedSession {
                topic: topic.clone(),
                sym_key: *key,
                relay_key,
                wallet_name: settled.wallet_name,
                methods: settled.methods,
                expiry: settled.expiry.min(unix_now() + SESSION_TTL),
            });
        }
        if let Some(method) = value.get("method").and_then(Value::as_str)
            && let Some(id) = value.get("id").and_then(Value::as_u64)
        {
            if method == "wc_sessionPing" {
                let reply = seal(key, response(id, Value::Bool(true)).to_string().as_bytes());
                let _ = relay.publish(topic, reply, 30, 1115, false).await;
            } else if method == "wc_sessionDelete" {
                let reply = seal(key, response(id, Value::Bool(true)).to_string().as_bytes());
                let _ = relay
                    .publish(topic, reply, SESSION_DELETE_TTL, 1113, false)
                    .await;
                return Err("The wallet closed the session.".to_string());
            }
        }
    }
}

/// Answer the wallet's settlement with `reason`. The wallet drops a session
/// that the other side did not accept.
async fn refuse_settle(
    relay: &RelayClient,
    topic: &str,
    key: &[u8; 32],
    request_id: u64,
    reason: &str,
) {
    let refusal = json!({
        "id": request_id,
        "jsonrpc": "2.0",
        "error": {"code": 7000, "message": reason},
    });
    let sealed = seal(key, refusal.to_string().as_bytes());
    if let Err(error) = relay.publish(topic, sealed, PAIRING_TTL, 1103, false).await {
        let reason = error.into_reason();
        debug!("The WalletConnect wallet was not told of the refusal: {reason}");
    }
}

/// Delete `session` at the wallet, which would show it as connected for
/// another week.
async fn delete_session(relay: &RelayClient, session: &SavedSession) {
    let request = json!({
        "id": next_id(),
        "jsonrpc": "2.0",
        "method": "wc_sessionDelete",
        "params": {"code": USER_DISCONNECTED, "message": "User disconnected."},
    });
    let sealed = seal(&session.sym_key, request.to_string().as_bytes());
    if let Err(error) = relay
        .publish(&session.topic, sealed, SESSION_DELETE_TTL, 1112, false)
        .await
    {
        let reason = error.into_reason();
        debug!("The WalletConnect wallet was not told of the end: {reason}");
    }
}

#[derive(Debug)]
struct Settled {
    wallet_name: String,
    methods: Vec<String>,
    expiry: u64,
}

fn parse_settle(params: &Value, chain: &str, errand: &Errand) -> Result<Settled, String> {
    let namespaces = params
        .get("namespaces")
        .and_then(Value::as_object)
        .ok_or_else(|| "The wallet sent no session namespaces.".to_string())?;
    let bch = namespaces
        .get("bch")
        .and_then(Value::as_object)
        .ok_or_else(|| "The wallet approved no bch namespace.".to_string())?;
    let accounts: Vec<&str> = bch
        .get("accounts")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let prefix = format!("{chain}:");
    let matched: Vec<String> = accounts
        .iter()
        .filter(|account| account.starts_with(&prefix))
        .map(|account| account.strip_prefix("bch:").unwrap_or(account).to_string())
        .collect();
    if matched.is_empty() {
        if accounts.iter().any(|account| account.starts_with("bch:")) {
            return Err(
                "The wallet is on another network. Switch it to the node's network and try again."
                    .to_string(),
            );
        }
        return Err("The wallet approved no account on the node's network.".to_string());
    }
    let methods: Vec<String> = bch
        .get("methods")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    if errand.needs_signature() && !methods.iter().any(|method| method == "bch_signMessage") {
        return Err("This WalletConnect wallet did not approve signing messages. Use manual signing or another wallet.".to_string());
    }
    if !methods.iter().any(|method| method == "bch_getAddresses") {
        return Err("This WalletConnect wallet did not approve sharing its addresses.".to_string());
    }
    let wallet_name = params
        .get("controller")
        .and_then(|controller| controller.get("metadata"))
        .and_then(|metadata| metadata.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("wallet")
        .to_string();
    let expiry = params
        .get("expiry")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| unix_now() + SESSION_TTL);
    Ok(Settled {
        wallet_name,
        methods,
        expiry,
    })
}

fn next_id() -> u64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_micros() as u64);
    (now & 0x1f_ffff_ffff_ffff).max(1)
}

/// Why a wallet's error answer ends the ticket. It is about this one request,
/// so the session stays: the user may decline one ticket and sign the next,
/// for which each wallet has a code of its own.
fn refusal(answer: &Value) -> Stop {
    let reason = format!(
        "The wallet refused the request: {}",
        rpc_error_message(answer)
    );
    if answer["error"]["code"] == USER_DISCONNECTED {
        Stop::unfit(reason)
    } else {
        Stop::Failed(reason)
    }
}

/// Send one `wc_sessionRequest` and wait for its response, answering the
/// wallet's own protocol pings and reacting to session deletion.
async fn wallet_request(
    relay: &mut RelayClient,
    session: &mut SavedSession,
    chain: &str,
    method: &str,
    params: Value,
) -> Result<Value, Stop> {
    let id = next_id();
    let request = json!({
        "id": id,
        "jsonrpc": "2.0",
        "method": "wc_sessionRequest",
        "params": {
            "request": {
                "method": method,
                "params": params,
                "expiryTimestamp": unix_now() + REQUEST_TTL,
            },
            "chainId": chain,
        },
    });
    let sealed = seal(
        &session.sym_key,
        serde_json::to_string(&request)
            .map_err(|error| error.to_string())?
            .as_bytes(),
    );
    relay
        .publish(&session.topic, sealed, REQUEST_TTL, 1108, true)
        .await?;

    let too_late = || {
        Stop::unfit(
            "The wallet did not answer in time. Open the WalletConnect wallet and try again.",
        )
    };
    let deadline = tokio::time::Instant::now() + SIGNING_WAIT;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(too_late());
        }
        let incoming = tokio::time::timeout(remaining, relay.incoming.recv())
            .await
            .map_err(|_| too_late())?
            .ok_or_else(|| "The WalletConnect relay closed the connection.".to_string())?;
        if incoming.topic != session.topic {
            continue;
        }
        let Ok(plain) = open(&session.sym_key, &incoming.message) else {
            continue;
        };
        let Ok(value) = serde_json::from_slice::<Value>(&plain) else {
            continue;
        };
        if value.get("id").and_then(Value::as_u64) == Some(id) && value.get("method").is_none() {
            if value.get("error").is_some() {
                return Err(refusal(&value));
            }
            return Ok(value.get("result").cloned().unwrap_or(Value::Null));
        }
        let Some(method) = value.get("method").and_then(Value::as_str) else {
            continue;
        };
        let Some(request_id) = value.get("id").and_then(Value::as_u64) else {
            continue;
        };
        match method {
            "wc_sessionDelete" | "wc_pairingDelete" => {
                let reply = seal(
                    &session.sym_key,
                    response(request_id, Value::Bool(true))
                        .to_string()
                        .as_bytes(),
                );
                let (ttl, tag) = if method == "wc_sessionDelete" {
                    (SESSION_DELETE_TTL, 1113)
                } else {
                    (SESSION_DELETE_TTL, 1001)
                };
                let _ = relay.publish(&session.topic, reply, ttl, tag, false).await;
                return Err(Stop::Left(
                    "The wallet disconnected the session. (6000)".to_string(),
                ));
            }
            "wc_sessionPing" => {
                let reply = seal(
                    &session.sym_key,
                    response(request_id, Value::Bool(true))
                        .to_string()
                        .as_bytes(),
                );
                let _ = relay.publish(&session.topic, reply, 30, 1115, false).await;
            }
            "wc_sessionUpdate" => {
                if let Some(methods) = value["params"]["namespaces"]["bch"]["methods"]
                    .as_array()
                    .map(|methods| {
                        methods
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect::<Vec<_>>()
                    })
                    .filter(|methods| !methods.is_empty())
                {
                    session.methods = methods;
                }
                let reply = seal(
                    &session.sym_key,
                    response(request_id, Value::Bool(true))
                        .to_string()
                        .as_bytes(),
                );
                let _ = relay
                    .publish(&session.topic, reply, SESSION_DELETE_TTL, 1105, false)
                    .await;
            }
            "wc_sessionExtend" => {
                if let Some(expiry) = value["params"]["expiry"].as_u64() {
                    session.expiry = expiry.min(unix_now() + SESSION_TTL);
                }
                let reply = seal(
                    &session.sym_key,
                    response(request_id, Value::Bool(true))
                        .to_string()
                        .as_bytes(),
                );
                let _ = relay
                    .publish(&session.topic, reply, SESSION_DELETE_TTL, 1107, false)
                    .await;
            }
            "wc_sessionEvent" => {
                let reply = seal(
                    &session.sym_key,
                    response(request_id, Value::Bool(true))
                        .to_string()
                        .as_bytes(),
                );
                let _ = relay
                    .publish(&session.topic, reply, PAIRING_TTL, 1111, false)
                    .await;
            }
            _ => {}
        }
    }
}

/// The wallet's P2PKH addresses in its answer to `bch_getAddresses`, in its
/// order, each with its key.
fn read_addresses(
    answer: &Value,
    network: BitcoinCashNetwork,
) -> Result<Vec<(String, KeyHash)>, Stop> {
    let shared = answer
        .as_array()
        .ok_or_else(|| Stop::unfit("The wallet sent no addresses."))?;
    let expected_network = wanted_network_class(network);
    let mut addresses = Vec::with_capacity(shared.len());
    for address in shared.iter().filter_map(Value::as_str) {
        let payout = PayoutAddress::from_cashaddr(address.trim()).map_err(|_| {
            Stop::unfit(format!(
                "The wallet sent an address this node cannot read: {address}"
            ))
        })?;
        if payout.network() != expected_network {
            return Err(Stop::unfit(
                "The wallet is on another network. Switch it to the node's network and try again.",
            ));
        }
        if let Some(key) = p2pkh_hash(payout.as_script().as_bytes()) {
            addresses.push((address.to_string(), *key));
        }
    }
    if addresses.is_empty() {
        return Err(Stop::unfit(
            "The wallet shared no P2PKH address that can own shares.",
        ));
    }
    Ok(addresses)
}

/// Do the `errand` with the wallet `kept` for the operator, after the tickets
/// that came before it. The relay hands a message to one connection of a login
/// only, so two at once would take each other's answers. Pairs again when the
/// ticket before this one lost the wallet.
async fn run_in_turn<P: wizard::Pool>(
    job: &Arc<Mutex<Job>>,
    kept: SavedSession,
    errand: Errand,
    notes: &P,
    sessions: &Sessions,
    relay: &RelayConfig,
) -> Result<JobStatus, String> {
    let turn = match sessions.in_use.try_lock() {
        Ok(turn) => turn,
        Err(_) => {
            job.lock().await.show(JobStatus::Waiting {
                wallet: kept.wallet_name,
                note: EARLIER_REQUEST.to_string(),
            });
            tokio::time::timeout(TURN_WAIT, sessions.in_use.lock())
                .await
                .map_err(|_| TURN_MISSED.to_string())?
        }
    };
    let saved = sessions.saved().await;
    //* A ticket that pairs anew shares no wallet with those behind it.
    let _turn = saved.is_some().then_some(turn);
    let pairing = saved.is_none().then(pairing_material);
    if let Some(pairing) = &pairing {
        job.lock().await.show(pairing.status());
    }
    run_session_on(job, saved, pairing, errand, notes, sessions, true, relay).await
}

/// Run a session and return what its page shows at the end. The session is
/// kept for the operator's next ticket (`reuse`) while it is of use, and
/// deleted at the wallet otherwise.
#[allow(clippy::too_many_arguments)]
async fn run_session_on<P: wizard::Pool>(
    job: &Arc<Mutex<Job>>,
    saved: Option<SavedSession>,
    pairing: Option<PairingMaterial>,
    errand: Errand,
    notes: &P,
    sessions: &Sessions,
    reuse: bool,
    relay: &RelayConfig,
) -> Result<JobStatus, String> {
    let chain = chain_id(errand.network());
    let relay_key = saved
        .as_ref()
        .map_or_else(random_bytes::<32>, |session| session.relay_key);
    let mut relay = RelayClient::connect(&relay.relay(&relay_key)).await?;

    let (mut session, subscribed) = match saved {
        Some(session) => {
            let subscribed = relay.subscribe(&session.topic).await;
            (session, subscribed)
        }
        None => {
            let pairing =
                pairing.ok_or_else(|| "No WalletConnect pairing was started.".to_string())?;
            let session =
                establish_session(&mut relay, relay_key, &pairing, chain, &errand).await?;
            (session, Ok(()))
        }
    };

    job.lock().await.show(JobStatus::Connecting {
        wallet: session.wallet_name.clone(),
    });
    let ended = match subscribed {
        Ok(()) => run_connected_session(&mut relay, &mut session, chain, errand, notes, job).await,
        Err(stop) => Err(stop),
    };
    let is_good = matches!(ended, Ok(_) | Err(Stop::Failed(_)));
    let is_kept = reuse && is_good && sessions.keep(&session).await;
    if reuse && !is_good {
        sessions.forget(&session).await;
    }
    if !is_kept && !matches!(ended, Err(Stop::Left(_))) {
        //* The page shows the end meanwhile.
        tokio::spawn(async move { delete_session(&relay, &session).await });
    }
    ended.map_err(Stop::into_reason)
}

/// Read the wallet's addresses and do the `errand` with them.
async fn run_connected_session<P: wizard::Pool>(
    relay: &mut RelayClient,
    session: &mut SavedSession,
    chain: &str,
    errand: Errand,
    notes: &P,
    job: &Arc<Mutex<Job>>,
) -> Result<JobStatus, Stop> {
    let answer = wallet_request(relay, session, chain, "bch_getAddresses", json!({})).await?;
    let addresses = read_addresses(&answer, errand.network())?;
    let keys: Vec<KeyHash> = addresses.iter().map(|(_, key)| *key).collect();
    let (line, finish) = match errand {
        Errand::Ticket { line, finish } => (line, finish),
        Errand::Login(network) => {
            return Ok(login::from_wallet(&keys, &keys, network, notes).await?);
        }
    };
    let place = notes
        .most_worth(&keys)
        .await?
        .ok_or_else(|| Stop::unfit(wizard::NO_SHARE_WORK))?;
    job.lock().await.show(JobStatus::Signing {
        wallet: session.wallet_name.clone(),
        address: addresses[place].0.clone(),
    });
    let signature_value = wallet_request(
        relay,
        session,
        chain,
        "bch_signMessage",
        json!({
            "message": line,
            "userPrompt": "Sign the P2Pool ticket for your transaction",
        }),
    )
    .await?;
    let signature = signature_value
        .as_str()
        .ok_or_else(|| Stop::unfit("The wallet sent no signature."))?;
    let recovered = wizard::recovered_key_hash(&line, signature).map_err(Stop::unfit)?;
    if !keys.contains(&recovered) {
        return Err(Stop::unfit(
            "The wallet signed with a different address than one it shared.",
        ));
    }
    let has_work = recovered == keys[place] || notes.most_worth(&[recovered]).await?.is_some();
    if !has_work {
        return Err(Stop::unfit(
            "The wallet signed with a different address than one with share work.",
        ));
    }
    Ok(wizard::apply_finish(finish, signature, notes).await?)
}

/// The status page for a WalletConnect session token.
pub(crate) async fn status_page(
    State(dashboard): State<Arc<DashboardState>>,
    Extension(web): Extension<WebOptions>,
    Path(token): Path<String>,
    headers: HeaderMap,
) -> Response {
    let sessions = dashboard
        .app
        .out_of_band
        .as_ref()
        .map(|out| out.walletconnect.jobs());
    status_page_for(&dashboard, &web, &headers, sessions, &token).await
}

#[cfg(test)]
mod tests {
    use super::super::Outcome;
    use super::super::connector::SESSION_LIFETIME;
    use super::super::login::assert_login;
    use super::*;
    use crate::api::dashboard::tests::out_of_band::build_state_with_service;
    use base64::prelude::BASE64_STANDARD;
    use bitcoin::hashes::Hash;
    use bitcoin::sign_message::{MessageSignature, signed_msg_hash};
    use bitcoin::{NetworkKind, PrivateKey, Txid};
    use futures::SinkExt;
    use p2poolv2_lib::address::bch_share::{CashAddrType, encode_cashaddr};
    use p2poolv2_lib::out_of_band::notes::{Announce, Submitted};
    use p2poolv2_lib::out_of_band::service::Refused;
    use p2poolv2_lib::out_of_band::voucher;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio_tungstenite::connect_async;
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

    /// The relay a test runs on `address`.
    fn relay_config(address: std::net::SocketAddr) -> RelayConfig {
        RelayConfig {
            base: format!("ws://{address}"),
            audience: "ws://127.0.0.1:0".to_string(),
            project_id: "test-project".to_string(),
            proxy: None,
        }
    }

    struct FakePool {
        key: KeyHash,
        txid: Txid,
        submitted: Mutex<Option<Announce>>,
    }

    impl wizard::Pool for FakePool {
        async fn worth(&self, keys: &[KeyHash]) -> Option<Vec<u64>> {
            Some(
                keys.iter()
                    .map(|key| if *key == self.key { 42 } else { 0 })
                    .collect(),
            )
        }

        async fn submit(
            &self,
            _raw: Vec<Vec<u8>>,
            announce: Announce,
        ) -> Result<Submitted, Refused> {
            *self.submitted.lock().await = Some(announce);
            Ok(Submitted {
                accepted: p2poolv2_lib::out_of_band::service::Accepted {
                    id: self.txid,
                    txids: vec![],
                    size: 0,
                    fee: 0,
                    bar: 0,
                    pool_bar: 0,
                    check_ms: 0,
                    placed: p2poolv2_lib::out_of_band::service::Placed::Held,
                },
                not_announced: None,
            })
        }
    }

    struct Ticket {
        hash: KeyHash,
        address: String,
        line: String,
        signature: String,
        until: u32,
        txid: Txid,
    }

    fn ticket() -> Ticket {
        let key = PrivateKey::from_slice(&[0x5e; 32], NetworkKind::Test).unwrap();
        let public = key.public_key(&bitcoin::secp256k1::Secp256k1::new());
        let hash = public.pubkey_hash().to_byte_array();
        let address = encode_cashaddr("bchtest", CashAddrType::PayToPublicKeyHash, &hash);
        let until = 123_456u32;
        let txid = Txid::from_byte_array([0x22; 32]);
        let line = voucher::text(
            BitcoinCashNetwork::Chipnet,
            bitcoin::BlockHash::all_zeros(),
            &txid,
            until,
        );
        let signature = sign(&key, &line);
        Ticket {
            hash,
            address,
            line,
            signature,
            until,
            txid,
        }
    }

    fn sign(key: &PrivateKey, line: &str) -> String {
        let secp = bitcoin::secp256k1::Secp256k1::new();
        let digest = signed_msg_hash(line);
        let message = bitcoin::secp256k1::Message::from_digest(digest.to_byte_array());
        let signature = secp.sign_ecdsa_recoverable(&message, &key.inner);
        BASE64_STANDARD.encode(MessageSignature::new(signature, true).serialize())
    }

    /// Whom a relay knows by the login in `url`.
    fn client_of(url: &str) -> String {
        let login = url.split_once("auth=").expect("a login").1;
        let claims = login.split('.').nth(1).expect("its claims");
        let claims: Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(claims).unwrap()).unwrap();
        claims["iss"].as_str().expect("an issuer").to_string()
    }

    /// Whom a relay knows by a login with `relay_key`.
    fn client_with(relay_key: &[u8; 32]) -> String {
        client_of(&relay_url("", "", "", relay_key, 0))
    }

    /// A [`relay_of`] that takes messages from everybody.
    async fn test_relay(listener: tokio::net::TcpListener) {
        relay_of(listener, None).await;
    }

    /// A local relay for the dapp's JSON-RPC and a raw mailbox for the test
    /// wallet. Messages for the wallet wait in its inbox while it is offline,
    /// and messages from the wallet are kept so a late subscription catches up.
    /// Like the public one it takes messages for a session only from who made
    /// it, `maker` if that is known. Returns whom it knows the dapp by, once
    /// both have left.
    #[allow(clippy::result_large_err)]
    async fn relay_of(listener: tokio::net::TcpListener, maker: Option<String>) -> String {
        let (dapp_tcp, _) = listener.accept().await.expect("dapp socket");
        let mut client = String::new();
        let mut dapp = tokio_tungstenite::accept_hdr_async(
            dapp_tcp,
            |request: &Request, response: Response| {
                client = client_of(&request.uri().to_string());
                Ok(response)
            },
        )
        .await
        .expect("dapp handshake");
        let is_refused = maker.is_some_and(|maker| maker != client);
        let publish_answer = |id: &str| {
            if is_refused {
                let error =
                    json!({"code": -32000, "message": "Topic service: Topic(NotParticipant)"});
                json!({"id": id, "jsonrpc": "2.0", "error": error}).to_string()
            } else {
                json!({"id": id, "jsonrpc": "2.0", "result": true}).to_string()
            }
        };
        let mut stored: HashMap<String, Vec<String>> = HashMap::new();
        let mut subscribers: HashMap<String, Vec<String>> = HashMap::new();
        let mut inbox: Vec<(String, String)> = Vec::new();
        let mut notify_id = 10_000u64;
        let mut next_sub = 1u64;

        // Before the wallet connects, still answer the dapp and keep what it
        // publishes for the wallet.
        let (wallet_tcp, _) = loop {
            tokio::select! {
                accepted = listener.accept() => break accepted.expect("wallet socket"),
                frame = dapp.next() => {
                    let Some(Ok(WsMessage::Text(text))) = frame else {
                        return client;
                    };
                    let Ok(value) = serde_json::from_str::<Value>(&text) else { continue };
                    let Some(id) = value.get("id").and_then(|id| {
                        id.as_str().map(str::to_string).or_else(|| id.as_u64().map(|n| n.to_string()))
                    }) else { continue };
                    match value.get("method").and_then(Value::as_str) {
                        Some("irn_subscribe") => {
                            let topic = value["params"]["topic"].as_str().unwrap_or("").to_string();
                            let subid = format!("sub-{}", next_sub);
                            next_sub += 1;
                            subscribers.entry(topic.clone()).or_default().push(subid.clone());
                            let reply = json!({"id": id, "jsonrpc": "2.0", "result": subid}).to_string();
                            let _ = dapp.send(WsMessage::Text(reply.into())).await;
                            if let Some(messages) = stored.get(&topic).cloned() {
                                for message in messages {
                                    notify_id += 1;
                                    let frame = json!({
                                        "id": notify_id,
                                        "jsonrpc": "2.0",
                                        "method": "irn_subscription",
                                        "params": {"id": subid, "data": {"topic": topic, "message": message, "publishedAt": unix_now() * 1000}},
                                    }).to_string();
                                    let _ = dapp.send(WsMessage::Text(frame.into())).await;
                                }
                            }
                        }
                        Some("irn_publish") => {
                            let topic = value["params"]["topic"].as_str().unwrap_or("").to_string();
                            let message = value["params"]["message"].as_str().unwrap_or("").to_string();
                            if !is_refused {
                                inbox.push((topic, message));
                            }
                            let _ = dapp.send(WsMessage::Text(publish_answer(&id).into())).await;
                        }
                        _ => {
                            let reply = json!({"id": id, "jsonrpc": "2.0", "result": true}).to_string();
                            let _ = dapp.send(WsMessage::Text(reply.into())).await;
                        }
                    }
                }
            }
        };
        let mut wallet = tokio_tungstenite::accept_async(wallet_tcp)
            .await
            .expect("wallet handshake");
        for (topic, message) in inbox {
            let to_wallet = json!({"topic": topic, "message": message}).to_string();
            let _ = wallet.send(WsMessage::Text(to_wallet.into())).await;
        }

        let mut dapp_open = true;
        let mut wallet_open = true;
        while dapp_open || wallet_open {
            tokio::select! {
                frame = dapp.next(), if dapp_open => {
                    let Some(Ok(WsMessage::Text(text))) = frame else {
                        if frame.is_none() || matches!(frame, Some(Err(_))) || matches!(frame, Some(Ok(WsMessage::Close(_)))) {
                            dapp_open = false;
                        }
                        continue;
                    };
                    let Ok(value) = serde_json::from_str::<Value>(&text) else { continue };
                    let Some(id) = value.get("id").and_then(|id| {
                        id.as_str().map(str::to_string).or_else(|| id.as_u64().map(|n| n.to_string()))
                    }) else { continue };
                    match value.get("method").and_then(Value::as_str) {
                        Some("irn_subscribe") => {
                            let topic = value["params"]["topic"].as_str().unwrap_or("").to_string();
                            let subid = format!("sub-{}", next_sub);
                            next_sub += 1;
                            subscribers.entry(topic.clone()).or_default().push(subid.clone());
                            let reply = json!({"id": id, "jsonrpc": "2.0", "result": subid}).to_string();
                            let _ = dapp.send(WsMessage::Text(reply.into())).await;
                            if let Some(messages) = stored.get(&topic).cloned() {
                                for message in messages {
                                    notify_id += 1;
                                    let frame = json!({
                                        "id": notify_id,
                                        "jsonrpc": "2.0",
                                        "method": "irn_subscription",
                                        "params": {"id": subid, "data": {"topic": topic, "message": message, "publishedAt": unix_now() * 1000}},
                                    }).to_string();
                                    let _ = dapp.send(WsMessage::Text(frame.into())).await;
                                }
                            }
                        }
                        Some("irn_publish") => {
                            let topic = value["params"]["topic"].as_str().unwrap_or("").to_string();
                            let message = value["params"]["message"].as_str().unwrap_or("").to_string();
                            let _ = dapp.send(WsMessage::Text(publish_answer(&id).into())).await;
                            if wallet_open && !is_refused {
                                let to_wallet = json!({"topic": topic, "message": message}).to_string();
                                let _ = wallet.send(WsMessage::Text(to_wallet.into())).await;
                            }
                        }
                        _ => {
                            let reply = json!({"id": id, "jsonrpc": "2.0", "result": true}).to_string();
                            let _ = dapp.send(WsMessage::Text(reply.into())).await;
                        }
                    }
                }
                frame = wallet.next(), if wallet_open => {
                    let Some(Ok(WsMessage::Text(text))) = frame else {
                        if frame.is_none() || matches!(frame, Some(Err(_))) || matches!(frame, Some(Ok(WsMessage::Close(_)))) {
                            wallet_open = false;
                        }
                        continue;
                    };
                    let Ok(value) = serde_json::from_str::<Value>(&text) else { continue };
                    let Some(topic) = value.get("topic").and_then(Value::as_str) else { continue };
                    let Some(message) = value.get("message").and_then(Value::as_str) else { continue };
                    stored.entry(topic.to_string()).or_default().push(message.to_string());
                    if let Some(subs) = subscribers.get(topic).cloned() {
                        for subid in subs {
                            notify_id += 1;
                            let frame = json!({
                                "id": notify_id,
                                "jsonrpc": "2.0",
                                "method": "irn_subscription",
                                "params": {"id": subid, "data": {"topic": topic, "message": message, "publishedAt": unix_now() * 1000}},
                            }).to_string();
                            let _ = dapp.send(WsMessage::Text(frame.into())).await;
                        }
                    }
                }
                else => break,
            }
        }
        client
    }

    async fn wallet_publish(
        ws: &mut tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        topic: &str,
        key: &[u8; 32],
        payload: Value,
    ) {
        let sealed = seal(key, payload.to_string().as_bytes());
        let frame = json!({"topic": topic, "message": sealed}).to_string();
        ws.send(WsMessage::Text(frame.into())).await.unwrap();
    }

    async fn read_wallet_message(
        ws: &mut tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        key: &[u8; 32],
    ) -> Value {
        loop {
            let Some(Ok(WsMessage::Text(text))) = ws.next().await else {
                panic!("wallet link closed");
            };
            let frame: Value = serde_json::from_str(&text).unwrap();
            let Some(message) = frame.get("message").and_then(Value::as_str) else {
                continue;
            };
            let Ok(plain) = open(key, message) else {
                continue;
            };
            if let Ok(value) = serde_json::from_slice::<Value>(&plain) {
                return value;
            }
        }
    }

    async fn read_wallet_request(
        ws: &mut tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        key: &[u8; 32],
    ) -> Value {
        loop {
            let value = read_wallet_message(ws, key).await;
            if value.get("method").and_then(Value::as_str) == Some("wc_sessionRequest") {
                return value;
            }
        }
    }

    async fn wallet_serve(
        ws: &mut tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        session_topic: &str,
        session_key: &[u8; 32],
        ticket: &Ticket,
        saw_pairing: Option<&AtomicBool>,
    ) {
        let mut served = 0;
        loop {
            let value = read_wallet_message(ws, session_key).await;
            if value.get("method").and_then(Value::as_str) == Some("wc_sessionRequest") {
                let id = value["id"].as_u64().unwrap();
                let inner = &value["params"]["request"];
                let result = match inner["method"].as_str() {
                    Some("bch_getAddresses") => json!([ticket.address]),
                    Some("bch_signMessage") => {
                        assert_eq!(
                            inner["params"]["message"].as_str(),
                            Some(ticket.line.as_str())
                        );
                        json!(ticket.signature)
                    }
                    other => panic!("unexpected wallet method {other:?}"),
                };
                wallet_publish(
                    ws,
                    session_topic,
                    session_key,
                    json!({"id": id, "jsonrpc": "2.0", "result": result}),
                )
                .await;
                served += 1;
                if served == 2 {
                    if let Some(flag) = saw_pairing {
                        flag.store(false, Ordering::Relaxed);
                    }
                    return;
                }
            }
        }
    }

    /// Answer the node's proposal as a wallet that shares `account` and allows
    /// what is asked for, with a ping on each topic. Returns the topic and the
    /// key of the session, and the methods the node asked for.
    async fn approve(
        ws: &mut RelaySocket,
        pairing_topic: &str,
        pairing_key: &[u8; 32],
        account: &str,
    ) -> (String, [u8; 32], Value) {
        let proposal = read_wallet_message(ws, pairing_key).await;
        let methods = proposal["params"]["optionalNamespaces"]["bch"]["methods"].clone();
        assert_eq!(proposal["method"], "wc_sessionPropose");
        let ping = json!({"id": 55, "jsonrpc": "2.0", "method": "wc_pairingPing", "params": {}});
        wallet_publish(ws, pairing_topic, pairing_key, ping).await;
        let proposer = &proposal["params"]["proposer"];
        assert_eq!(proposer["metadata"]["icons"], json!([ICON_URL]));
        let proposer = proposer["publicKey"].as_str().unwrap();
        let proposer: [u8; 32] = hex::decode(proposer).unwrap().try_into().unwrap();
        let session_secret = StaticSecret::from(random_bytes::<32>());
        let session_public = X25519PublicKey::from(&session_secret).to_bytes();
        let shared = session_secret.diffie_hellman(&X25519PublicKey::from(proposer));
        let hk = Hkdf::<Sha256>::new(None, shared.as_bytes());
        let mut session_key = [0u8; 32];
        hk.expand(&[], &mut session_key).unwrap();
        let session_topic = hex::encode(sha256::Hash::hash(&session_key).to_byte_array());
        let approval = json!({
            "id": proposal["id"],
            "jsonrpc": "2.0",
            "result": {
                "relay": {"protocol": "irn"},
                "responderPublicKey": hex::encode(session_public),
            },
        });
        wallet_publish(ws, pairing_topic, pairing_key, approval).await;
        let ping = json!({"id": 56, "jsonrpc": "2.0", "method": "wc_sessionPing", "params": {}});
        wallet_publish(ws, &session_topic, &session_key, ping).await;
        let settle = json!({
            "id": 77,
            "jsonrpc": "2.0",
            "method": "wc_sessionSettle",
            "params": {
                "relay": {"protocol": "irn"},
                "namespaces": {
                    "bch": {
                        "accounts": [account],
                        "methods": methods,
                        "events": ["addressesChanged"],
                    }
                },
                "controller": {
                    "publicKey": hex::encode(session_public),
                    "metadata": {"name": "Test Wallet", "description": "", "url": "http://test", "icons": []},
                },
                "expiry": unix_now() + 3600,
            },
        });
        wallet_publish(ws, &session_topic, &session_key, settle).await;
        (session_topic, session_key, methods)
    }

    /// Read on until this node sends the wallet a message that `matches`.
    async fn wait_for(
        ws: &mut RelaySocket,
        key: &[u8; 32],
        matches: impl Fn(&Value) -> bool,
    ) -> Value {
        loop {
            let message = read_wallet_message(ws, key).await;
            if matches(&message) {
                return message;
            }
        }
    }

    /// To have `ticket`'s line signed.
    fn errand(ticket: &Ticket) -> Errand {
        Errand::Ticket {
            line: ticket.line.clone(),
            finish: wizard::Finish::Voucher {
                id: ticket.txid,
                until: ticket.until,
                network: BitcoinCashNetwork::Chipnet,
                raw: vec![vec![0xaa]],
            },
        }
    }

    fn job() -> Arc<Mutex<Job>> {
        Arc::new(Mutex::new(Job::with_connector(
            Connector::WalletConnect,
            JobStatus::Connecting {
                wallet: "Test Wallet".to_string(),
            },
            PAGE,
        )))
    }

    #[tokio::test]
    async fn pairs_over_the_relay_and_signs_a_voucher() {
        let ticket = ticket();
        let pool = FakePool {
            key: ticket.hash,
            txid: ticket.txid,
            submitted: Mutex::new(None),
        };
        let material = pairing_material();
        let pairing_key = material.sym_key;
        let pairing_topic = material.topic.clone();
        let ticket_for_wallet = Ticket {
            hash: ticket.hash,
            address: ticket.address.clone(),
            line: ticket.line.clone(),
            signature: ticket.signature.clone(),
            until: ticket.until,
            txid: ticket.txid,
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let relay = tokio::spawn(relay_of(listener, None));
        let saw_proposal = Arc::new(AtomicBool::new(true));
        let saw_proposal_wallet = saw_proposal.clone();
        let wallet = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let (mut ws, _) = connect_async(format!("ws://{addr}")).await.unwrap();
            let account = format!("bch:bchtest:{}", ticket_for_wallet.address);
            let (session_topic, session_key, _) =
                approve(&mut ws, &pairing_topic, &pairing_key, &account).await;
            saw_proposal_wallet.store(false, Ordering::Relaxed);
            wallet_serve(
                &mut ws,
                &session_topic,
                &session_key,
                &ticket_for_wallet,
                None,
            )
            .await;
        });
        let sessions = Sessions::default();
        let job = job();
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            run_session_on(
                &job,
                None,
                Some(material),
                errand(&ticket),
                &pool,
                &sessions,
                true,
                &relay_config(addr),
            ),
        )
        .await
        .expect("session finishes")
        .expect("session succeeds");
        wallet.await.expect("wallet task");
        let maker = relay.await.expect("both leave the relay");
        assert!(matches!(result, JobStatus::Told(Outcome::Sent { .. })));
        let announce = pool.submitted.lock().await.take().unwrap();
        match announce {
            Announce::Visitor(Some(voucher)) => {
                assert_eq!(
                    voucher.key_hash(
                        BitcoinCashNetwork::Chipnet,
                        bitcoin::BlockHash::all_zeros(),
                        &ticket.txid
                    ),
                    Some(ticket.hash)
                );
            }
            _ => panic!("expected visitor voucher"),
        }
        assert!(!saw_proposal.load(Ordering::Relaxed));
        let saved = sessions.saved().await.expect("session kept");
        assert_eq!(saved.wallet_name, "Test Wallet");
        assert_eq!(client_with(&saved.relay_key), maker);
    }

    #[tokio::test]
    async fn reuses_a_saved_session_without_pairing() {
        let ticket = ticket();
        let pool = FakePool {
            key: ticket.hash,
            txid: ticket.txid,
            submitted: Mutex::new(None),
        };
        let session_key = [0x33u8; 32];
        let session_topic = hex::encode(sha256::Hash::hash(&session_key).to_byte_array());
        let saved = SavedSession {
            topic: session_topic.clone(),
            sym_key: session_key,
            relay_key: [0x34; 32],
            wallet_name: "Saved Wallet".to_string(),
            methods: vec![
                "bch_getAddresses".to_string(),
                "bch_signMessage".to_string(),
            ],
            expiry: unix_now() + 3600,
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let maker = client_with(&saved.relay_key);
        let relay = tokio::spawn(relay_of(listener, Some(maker)));
        let ticket_for_wallet = Ticket {
            hash: ticket.hash,
            address: ticket.address.clone(),
            line: ticket.line.clone(),
            signature: ticket.signature.clone(),
            until: ticket.until,
            txid: ticket.txid,
        };
        let wallet = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let (mut ws, _) = connect_async(format!("ws://{addr}")).await.unwrap();
            wallet_serve(
                &mut ws,
                &session_topic,
                &session_key,
                &ticket_for_wallet,
                None,
            )
            .await;
        });
        let sessions = Sessions::default();
        let job = job();
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            run_session_on(
                &job,
                Some(saved),
                None,
                errand(&ticket),
                &pool,
                &sessions,
                true,
                &relay_config(addr),
            ),
        )
        .await
        .expect("session finishes")
        .expect("session succeeds");
        wallet.await.expect("wallet task");
        relay.abort();
        assert!(matches!(result, JobStatus::Told(Outcome::Sent { .. })));
        assert!(pool.submitted.lock().await.is_some());
    }

    fn saved_session(topic: &str, key: [u8; 32]) -> SavedSession {
        SavedSession {
            topic: topic.to_string(),
            sym_key: key,
            relay_key: [0x34; 32],
            wallet_name: "Saved Wallet".to_string(),
            methods: vec![
                "bch_getAddresses".to_string(),
                "bch_signMessage".to_string(),
            ],
            expiry: unix_now() + 3600,
        }
    }

    #[tokio::test]
    async fn clears_a_saved_session_when_the_wallet_disconnected() {
        let ticket = ticket();
        let pool = FakePool {
            key: ticket.hash,
            txid: ticket.txid,
            submitted: Mutex::new(None),
        };
        let session_key = [0x44u8; 32];
        let session_topic = hex::encode(sha256::Hash::hash(&session_key).to_byte_array());
        let saved = saved_session(&session_topic, session_key);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let relay = tokio::spawn(test_relay(listener));
        let topic = session_topic.clone();
        let wallet = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let (mut ws, _) = connect_async(format!("ws://{addr}")).await.unwrap();
            let request = read_wallet_message(&mut ws, &session_key).await;
            let id = request["id"].as_u64().unwrap();
            wallet_publish(
                &mut ws,
                &topic,
                &session_key,
                json!({
                    "id": id,
                    "jsonrpc": "2.0",
                    "error": {"code": 6000, "message": "User disconnected"}
                }),
            )
            .await;
            wait_for(&mut ws, &session_key, |message| {
                message["method"] == "wc_sessionDelete"
            })
            .await;
        });
        let sessions = Sessions::default();
        assert!(sessions.keep(&saved).await);
        let error = run_session_on(
            &job(),
            Some(saved),
            None,
            errand(&ticket),
            &pool,
            &sessions,
            true,
            &relay_config(addr),
        )
        .await
        .unwrap_err();
        wallet.await.unwrap();
        relay.abort();
        assert!(error.contains("User disconnected"), "{error}");
        assert!(sessions.saved().await.is_none());
        assert!(pool.submitted.lock().await.is_none());
    }

    #[tokio::test]
    async fn clears_a_saved_session_when_the_wallet_sends_session_delete() {
        let ticket = ticket();
        let pool = FakePool {
            key: ticket.hash,
            txid: ticket.txid,
            submitted: Mutex::new(None),
        };
        let session_key = [0x45u8; 32];
        let session_topic = hex::encode(sha256::Hash::hash(&session_key).to_byte_array());
        let saved = saved_session(&session_topic, session_key);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let relay = tokio::spawn(test_relay(listener));
        let topic = session_topic.clone();
        let wallet = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let (mut ws, _) = connect_async(format!("ws://{addr}")).await.unwrap();
            let request = read_wallet_message(&mut ws, &session_key).await;
            assert_eq!(
                request.get("method").and_then(Value::as_str),
                Some("wc_sessionRequest")
            );
            wallet_publish(
                &mut ws,
                &topic,
                &session_key,
                json!({
                    "id": 991,
                    "jsonrpc": "2.0",
                    "method": "wc_sessionDelete",
                    "params": {"code": 6000, "message": "User disconnected"}
                }),
            )
            .await;
        });
        let sessions = Sessions::default();
        assert!(sessions.keep(&saved).await);
        let error = run_session_on(
            &job(),
            Some(saved),
            None,
            errand(&ticket),
            &pool,
            &sessions,
            true,
            &relay_config(addr),
        )
        .await
        .unwrap_err();
        wallet.await.unwrap();
        relay.abort();
        assert!(error.contains("disconnected the session"), "{error}");
        assert!(sessions.saved().await.is_none());
    }

    /// The user may decline one ticket and sign the next. OPTN Wallet says so
    /// with this code, Cashonize and Paytaca with 5000.
    #[tokio::test]
    async fn a_declined_request_keeps_the_session() {
        let ticket = ticket();
        let pool = FakePool {
            key: ticket.hash,
            txid: ticket.txid,
            submitted: Mutex::new(None),
        };
        let session_key = [0x49u8; 32];
        let topic = hex::encode(sha256::Hash::hash(&session_key).to_byte_array());
        let saved = saved_session(&topic, session_key);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let relay = tokio::spawn(test_relay(listener));
        let wallet = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let (mut ws, _) = connect_async(format!("ws://{addr}")).await.unwrap();
            let request = read_wallet_request(&mut ws, &session_key).await;
            let declined = json!({
                "id": request["id"],
                "jsonrpc": "2.0",
                "error": {"code": 1001, "message": "User rejected message signing"},
            });
            wallet_publish(&mut ws, &topic, &session_key, declined).await;
            let deletion = wait_for(&mut ws, &session_key, |message| {
                message["method"] == "wc_sessionDelete"
            });
            tokio::time::timeout(Duration::from_millis(500), deletion)
                .await
                .is_ok()
        });
        let sessions = Sessions::default();
        let error = run_session_on(
            &job(),
            Some(saved),
            None,
            errand(&ticket),
            &pool,
            &sessions,
            true,
            &relay_config(addr),
        )
        .await
        .unwrap_err();
        assert!(
            error.contains("User rejected message signing (1001)"),
            "{error}"
        );
        assert!(sessions.saved().await.is_some());
        let is_deleted = wallet.await.unwrap();
        relay.abort();
        assert!(!is_deleted, "the wallet keeps the session too");
    }

    /// The next ticket pairs anew then. It would be refused as well otherwise,
    /// for as long as the session lasts.
    #[tokio::test]
    async fn a_session_that_the_relay_refuses_is_dropped() {
        let ticket = ticket();
        let pool = FakePool {
            key: ticket.hash,
            txid: ticket.txid,
            submitted: Mutex::new(None),
        };
        let session_key = [0x4c; 32];
        let topic = hex::encode(sha256::Hash::hash(&session_key).to_byte_array());
        let saved = saved_session(&topic, session_key);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let somebody_else = client_with(&[0x4d; 32]);
        let relay = tokio::spawn(relay_of(listener, Some(somebody_else)));
        let sessions = Sessions::default();
        assert!(sessions.keep(&saved).await);
        let error = run_session_on(
            &job(),
            Some(saved),
            None,
            errand(&ticket),
            &pool,
            &sessions,
            true,
            &relay_config(addr),
        )
        .await
        .unwrap_err();
        relay.abort();
        assert!(error.contains("Topic(NotParticipant)"), "{error}");
        assert!(sessions.saved().await.is_none());
    }

    /// Answer every request of the node with `error`.
    async fn relay_that_refuses(listener: tokio::net::TcpListener, error: Value) {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
        while let Some(Ok(WsMessage::Text(text))) = ws.next().await {
            let request: Value = serde_json::from_str(&text).unwrap();
            let answer = json!({"id": request["id"], "jsonrpc": "2.0", "error": error});
            let _ = ws.send(WsMessage::Text(answer.to_string().into())).await;
        }
    }

    /// What the relay refuses for good would fail for every later ticket too.
    /// One that has too much to do takes the next ticket.
    #[tokio::test]
    async fn a_session_survives_only_a_passing_error_of_the_relay() {
        let ticket = ticket();
        let pool = FakePool {
            key: ticket.hash,
            txid: ticket.txid,
            submitted: Mutex::new(None),
        };
        for (code, survives) in [
            (-32000, false),
            (-32600, false),
            (3000, false),
            (3001, true),
            (-32603, true),
        ] {
            let saved = saved_session("a kept session", [0x53; 32]);
            let sessions = Sessions::default();
            assert!(sessions.keep(&saved).await);
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let relay = relay_config(listener.local_addr().unwrap());
            let error = json!({"code": code, "message": "no subscription"});
            let refusing = tokio::spawn(relay_that_refuses(listener, error));
            let ended = run_session_on(
                &job(),
                Some(saved),
                None,
                errand(&ticket),
                &pool,
                &sessions,
                true,
                &relay,
            )
            .await;
            let reason = ended.unwrap_err();
            refusing.abort();
            assert!(reason.contains("no subscription"), "{reason}");
            assert_eq!(sessions.saved().await.is_some(), survives, "{code}");
        }
    }

    /// Wallets load it from the `main` branch of this repository.
    #[test]
    fn the_picture_for_wallets_is_in_the_repository() {
        let (_, picture) = ICON_URL.split_once("/main/").unwrap();
        let repository = concat!(env!("CARGO_MANIFEST_DIR"), "/..");
        assert!(std::path::Path::new(repository).join(picture).is_file());
    }

    /// The topic and the key of the pairing that `uri` asks a wallet for.
    fn pairing_of(uri: &str) -> (String, [u8; 32]) {
        let (topic, rest) = uri.strip_prefix("wc:").unwrap().split_once('@').unwrap();
        let key = rest.split_once("symKey=").unwrap().1;
        let key = hex::decode(&key[..64]).unwrap();
        (topic.to_string(), key.try_into().unwrap())
    }

    /// The operator's signs the next ticket too, even when it refused this one.
    #[tokio::test]
    async fn only_an_operators_wallet_is_kept() {
        for is_operators in [true, false] {
            let (state, _requests, _folders) = build_state_with_service(None).await;
            let out_of_band = state.out_of_band.clone().unwrap();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let relay = tokio::spawn(test_relay(listener));
            let errand = errand(&ticket());
            let relay_at = relay_config(addr);
            let token = spawn_session(&out_of_band, token(), errand, PAGE, is_operators, relay_at);
            let token = token.await.unwrap();
            let jobs = out_of_band.walletconnect.jobs();
            let job = jobs.get(&token).await.unwrap();
            let JobStatus::Pairing { uri, .. } = job.status() else {
                panic!("no pairing code: {job:?}");
            };
            let (pairing_topic, pairing_key) = pairing_of(uri);
            let wallet = tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                let (mut ws, _) = connect_async(format!("ws://{addr}")).await.unwrap();
                let account = format!("bch:bchtest:{}", ticket().address);
                let (topic, key, _methods) =
                    approve(&mut ws, &pairing_topic, &pairing_key, &account).await;
                let request = read_wallet_request(&mut ws, &key).await;
                let error = json!({"code": 5000, "message": "User rejected"});
                let refusal = json!({"id": request["id"], "jsonrpc": "2.0", "error": error});
                wallet_publish(&mut ws, &topic, &key, refusal).await;
            });
            let end = jobs.end_of(&token).await;
            wallet.await.unwrap();
            relay.abort();
            assert!(
                matches!(&end, JobStatus::Failed { reason } if reason.contains("User rejected")),
                "{end:?}"
            );
            let kept = out_of_band.walletconnect.saved().await;
            assert_eq!(kept.is_some(), is_operators);
        }
    }

    /// With one login for all, the relay could tell which pairings are this
    /// node's.
    #[tokio::test]
    async fn every_pairing_logs_in_to_the_relay_as_somebody_else() {
        let ticket = ticket();
        let pool = FakePool {
            key: ticket.hash,
            txid: ticket.txid,
            submitted: Mutex::new(None),
        };
        let mut logins = Vec::new();
        for _ in 0..2 {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let relay = relay_config(listener.local_addr().unwrap());
            //* It hangs up once it knows who came.
            let login = tokio::spawn(login_at(listener));
            let ended = run_session_on(
                &job(),
                None,
                Some(pairing_material()),
                errand(&ticket),
                &pool,
                &Sessions::default(),
                false,
                &relay,
            )
            .await;
            assert!(ended.is_err());
            logins.push(login.await.unwrap());
        }
        assert_ne!(logins[0], logins[1]);
    }

    /// Whom a relay at `listener` knows the first visitor by.
    #[allow(clippy::result_large_err)]
    async fn login_at(listener: tokio::net::TcpListener) -> String {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut client = String::new();
        let greet = |request: &Request, response: Response| {
            client = client_of(&request.uri().to_string());
            Ok(response)
        };
        tokio_tungstenite::accept_hdr_async(tcp, greet)
            .await
            .unwrap();
        client
    }

    /// The relay would hand the answer that the first ticket waits for to the
    /// second one's connection.
    #[tokio::test]
    async fn a_second_ticket_waits_until_the_kept_wallet_is_free() {
        let ticket = ticket();
        let pool = FakePool {
            key: ticket.hash,
            txid: ticket.txid,
            submitted: Mutex::new(None),
        };
        let saved = saved_session("a kept session", [0x4e; 32]);
        let sessions = Sessions::default();
        assert!(sessions.keep(&saved).await);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay = relay_config(listener.local_addr().unwrap());
        let job = job();
        let first = sessions.in_use.lock().await;
        let second = run_in_turn(&job, saved, errand(&ticket), &pool, &sessions, &relay);
        tokio::pin!(second);
        tokio::select! {
            ended = &mut second => panic!("it did not wait: {ended:?}"),
            _ = listener.accept() => panic!("it connects beside the first"),
            () = tokio::time::sleep(Duration::from_millis(200)) => {}
        }
        assert!(matches!(
            job.lock().await.status(),
            JobStatus::Waiting { note, .. } if note == EARLIER_REQUEST
        ));
        drop(first);
        tokio::select! {
            ended = &mut second => panic!("it did not connect: {ended:?}"),
            accepted = listener.accept() => assert!(accepted.is_ok()),
        }
    }

    /// The ticket before it may have lost the wallet, which left or did not
    /// answer.
    #[tokio::test]
    async fn a_ticket_pairs_again_when_the_kept_session_is_gone() {
        let ticket = ticket();
        let pool = FakePool {
            key: ticket.hash,
            txid: ticket.txid,
            submitted: Mutex::new(None),
        };
        let gone = saved_session("a session that was kept", [0x4f; 32]);
        let sessions = Sessions::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay = relay_config(listener.local_addr().unwrap());
        let job = job();
        let pairing_anew = run_in_turn(&job, gone, errand(&ticket), &pool, &sessions, &relay);
        tokio::pin!(pairing_anew);
        tokio::select! {
            ended = &mut pairing_anew => panic!("it gave up: {ended:?}"),
            accepted = listener.accept() => assert!(accepted.is_ok()),
        }
        assert!(matches!(
            job.lock().await.status(),
            JobStatus::Pairing { uri, .. } if uri.starts_with("wc:")
        ));
        //* The next one waits for no wallet of this one's.
        assert!(sessions.in_use.try_lock().is_ok());
    }

    /// Its page would be gone, and nobody would know why.
    #[tokio::test(start_paused = true)]
    async fn a_ticket_gives_up_its_turn_before_its_page_is_gone() {
        let ticket = ticket();
        let pool = FakePool {
            key: ticket.hash,
            txid: ticket.txid,
            submitted: Mutex::new(None),
        };
        let saved = saved_session("a kept session", [0x51; 32]);
        let sessions = Sessions::default();
        assert!(sessions.keep(&saved).await);
        let _first = sessions.in_use.lock().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay = relay_config(listener.local_addr().unwrap());
        let job = job();
        let begun = tokio::time::Instant::now();
        let ended = run_in_turn(&job, saved, errand(&ticket), &pool, &sessions, &relay).await;
        assert_eq!(ended.unwrap_err(), TURN_MISSED);
        assert_eq!(begun.elapsed(), TURN_WAIT);
        assert!(TURN_WAIT < SESSION_LIFETIME);
        assert!(sessions.saved().await.is_some());
    }

    #[tokio::test]
    async fn a_ticket_that_waited_keeps_the_session_for_the_next_one() {
        let ticket = ticket();
        let errand = errand(&ticket);
        let pool = FakePool {
            key: ticket.hash,
            txid: ticket.txid,
            submitted: Mutex::new(None),
        };
        let session_key = [0x52; 32];
        let topic = hex::encode(sha256::Hash::hash(&session_key).to_byte_array());
        let saved = saved_session(&topic, session_key);
        let sessions = Sessions::default();
        assert!(sessions.keep(&saved).await);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let relay = relay_config(addr);
        let job = job();
        let first = sessions.in_use.lock().await;
        let second = run_in_turn(&job, saved.clone(), errand, &pool, &sessions, &relay);
        tokio::pin!(second);
        tokio::select! {
            biased;
            ended = &mut second => panic!("it did not wait: {ended:?}"),
            () = std::future::ready(()) => drop(first),
        }
        let relay = tokio::spawn(test_relay(listener));
        let wallet = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let (mut ws, _) = connect_async(format!("ws://{addr}")).await.unwrap();
            wallet_serve(&mut ws, &topic, &session_key, &ticket, None).await;
            let next = read_wallet_message(&mut ws, &session_key);
            tokio::time::timeout(Duration::from_millis(300), next).await
        });
        let ended = second.await;
        assert!(matches!(ended, Ok(JobStatus::Told(Outcome::Sent { .. }))));
        let next = wallet.await.unwrap();
        relay.abort();
        assert!(next.is_err(), "the wallet hears of an end: {next:?}");
        assert!(sessions.saved().await.is_some_and(|kept| kept.is(&saved)));
    }

    /// An operator may have two tickets open, each with a wallet of its own.
    #[tokio::test]
    async fn a_session_leaves_another_one_that_is_kept_alone() {
        let [first, second] =
            [[0x4a; 32], [0x4b; 32]].map(|key| saved_session(&hex::encode(key), key));
        let sessions = Sessions::default();
        assert!(sessions.keep(&first).await);
        assert!(!sessions.keep(&second).await);
        sessions.forget(&second).await;
        let kept = sessions.saved().await.expect("the first is kept");
        assert!(kept.is(&first));
        sessions.forget(&first).await;
        assert!(sessions.saved().await.is_none());
    }

    /// A wallet may send faster than this node answers.
    #[tokio::test]
    async fn only_a_few_messages_of_a_wallet_wait_to_be_read() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let relay = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let message = json!({
                "id": 1,
                "jsonrpc": "2.0",
                "method": "irn_subscription",
                "params": {"id": "sub", "data": {"topic": "topic", "message": "message"}},
            });
            let message = WsMessage::Text(message.to_string().into());
            let flood = std::iter::repeat_n(message, 10 * UNREAD_MESSAGES).map(Ok);
            ws.send_all(&mut futures::stream::iter(flood))
                .await
                .unwrap();
            while let Some(Ok(WsMessage::Text(text))) = ws.next().await {
                let request: Value = serde_json::from_str(&text).unwrap();
                if request["method"] == "irn_subscribe" {
                    let answer = json!({"id": request["id"], "jsonrpc": "2.0", "result": "sub"});
                    ws.send(WsMessage::Text(answer.to_string().into()))
                        .await
                        .unwrap();
                }
            }
        });
        let client = RelayClient::connect(&relay_config(addr).relay(&[0x35; 32]))
            .await
            .unwrap();
        client
            .subscribe("topic")
            .await
            .expect("the answer that comes after them is read");
        relay.abort();
        assert_eq!(client.incoming.len(), UNREAD_MESSAGES);
    }

    /// The relay's messages and the receipts for them would pile up in this
    /// node.
    #[tokio::test]
    async fn a_relay_that_only_sends_is_held_back() {
        const ENDLESS: usize = 500;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let relay = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            //* The receipt repeats the id, so it is as long as the message.
            let message = json!({
                "id": "i".repeat(200 * 1024),
                "jsonrpc": "2.0",
                "method": "irn_subscription",
                "params": {},
            });
            let message = WsMessage::Text(message.to_string().into());
            let mut taken = 0;
            let mut is_taken = true;
            while is_taken && taken < ENDLESS {
                let sent = ws.send(message.clone());
                is_taken = tokio::time::timeout(Duration::from_secs(1), sent)
                    .await
                    .is_ok();
                taken += 1;
            }
            taken
        });
        let _client = RelayClient::connect(&relay_config(addr).relay(&[0x35; 32]))
            .await
            .unwrap();
        let taken = relay.await.unwrap();
        assert!(taken < ENDLESS, "this node took all {taken} messages");
    }

    /// JSON-RPC wants the very value back, and the relay sends a number.
    #[tokio::test]
    async fn the_relay_gets_a_receipt_with_the_id_of_its_message() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let relay = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let message = json!({
                "id": 1_798_740_000_000_000_001_u64,
                "jsonrpc": "2.0",
                "method": "irn_subscription",
                "params": {"id": "sub", "data": {"topic": "topic", "message": "message"}},
            });
            ws.send(WsMessage::Text(message.to_string().into()))
                .await
                .unwrap();
            let receipt = ws.next().await.unwrap().unwrap();
            serde_json::from_str::<Value>(receipt.to_text().unwrap()).unwrap()
        });
        let _client = RelayClient::connect(&relay_config(addr).relay(&[0x35; 32]))
            .await
            .unwrap();
        assert_eq!(
            relay.await.unwrap(),
            json!({"id": 1_798_740_000_000_000_001_u64, "jsonrpc": "2.0", "result": true})
        );
    }

    /// This node keeps no visitor's session, so the wallet need not either.
    #[tokio::test]
    async fn a_visitors_session_is_deleted_at_the_wallet() {
        let ticket = ticket();
        let errand = errand(&ticket);
        let pool = FakePool {
            key: ticket.hash,
            txid: ticket.txid,
            submitted: Mutex::new(None),
        };
        let session_key = [0x47u8; 32];
        let topic = hex::encode(sha256::Hash::hash(&session_key).to_byte_array());
        let session = saved_session(&topic, session_key);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let relay = tokio::spawn(test_relay(listener));
        let wallet = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let (mut ws, _) = connect_async(format!("ws://{addr}")).await.unwrap();
            wallet_serve(&mut ws, &topic, &session_key, &ticket, None).await;
            wait_for(&mut ws, &session_key, |message| {
                message["method"] == "wc_sessionDelete"
            })
            .await
        });
        let sessions = Sessions::default();
        let result = run_session_on(
            &job(),
            Some(session),
            None,
            errand,
            &pool,
            &sessions,
            false,
            &relay_config(addr),
        )
        .await;
        assert!(matches!(result, Ok(JobStatus::Told(Outcome::Sent { .. }))));
        let deletion = wallet.await.unwrap();
        relay.abort();
        assert_eq!(deletion["params"]["code"], 6000);
        assert!(sessions.saved().await.is_none());
    }

    /// The wallet counts the session as settled until it hears otherwise.
    #[tokio::test]
    async fn a_session_refused_here_is_refused_to_the_wallet() {
        let ticket = ticket();
        let pool = FakePool {
            key: ticket.hash,
            txid: ticket.txid,
            submitted: Mutex::new(None),
        };
        let material = pairing_material();
        let pairing_key = material.sym_key;
        let pairing_topic = material.topic.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let relay = tokio::spawn(test_relay(listener));
        let wallet = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let (mut ws, _) = connect_async(format!("ws://{addr}")).await.unwrap();
            let mainnet = "bch:bitcoincash:qtest";
            let (_, session_key, _) = approve(&mut ws, &pairing_topic, &pairing_key, mainnet).await;
            wait_for(&mut ws, &session_key, |message| message["id"] == 77).await
        });
        let error = run_session_on(
            &job(),
            None,
            Some(material),
            errand(&ticket),
            &pool,
            &Sessions::default(),
            true,
            &relay_config(addr),
        )
        .await
        .unwrap_err();
        assert!(error.contains("another network"), "{error}");
        let answer = wallet.await.unwrap();
        relay.abort();
        assert_eq!(answer["error"]["code"], 7000);
        assert_eq!(answer["error"]["message"], error);
    }

    #[tokio::test]
    async fn answers_a_request_stored_while_the_wallet_was_offline() {
        let ticket = ticket();
        let pool = FakePool {
            key: ticket.hash,
            txid: ticket.txid,
            submitted: Mutex::new(None),
        };
        let session_key = [0x46u8; 32];
        let session_topic = hex::encode(sha256::Hash::hash(&session_key).to_byte_array());
        let saved = saved_session(&session_topic, session_key);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let relay = tokio::spawn(test_relay(listener));
        let topic = session_topic.clone();
        let ticket_for_wallet = Ticket {
            hash: ticket.hash,
            address: ticket.address.clone(),
            line: ticket.line.clone(),
            signature: ticket.signature.clone(),
            until: ticket.until,
            txid: ticket.txid,
        };
        let wallet = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            let (mut ws, _) = connect_async(format!("ws://{addr}")).await.unwrap();
            wallet_serve(&mut ws, &topic, &session_key, &ticket_for_wallet, None).await;
        });
        let sessions = Sessions::default();
        let started = tokio::time::Instant::now();
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            run_session_on(
                &job(),
                Some(saved),
                None,
                errand(&ticket),
                &pool,
                &sessions,
                true,
                &relay_config(addr),
            ),
        )
        .await
        .expect("session finishes")
        .expect("session succeeds");
        let waited = started.elapsed();
        wallet.await.unwrap();
        relay.abort();
        assert!(waited >= Duration::from_millis(250), "{waited:?}");
        assert!(matches!(result, JobStatus::Told(Outcome::Sent { .. })));
        assert!(pool.submitted.lock().await.is_some());
    }

    /// Answer the node's request for the wallet's addresses with `addresses`,
    /// and return the next thing it asks of the wallet.
    async fn show_addresses(
        ws: &mut RelaySocket,
        topic: &str,
        key: &[u8; 32],
        addresses: Value,
    ) -> Value {
        let request = read_wallet_request(ws, key).await;
        assert_eq!(request["params"]["request"]["method"], "bch_getAddresses");
        let answer = json!({"id": request["id"], "jsonrpc": "2.0", "result": addresses});
        wallet_publish(ws, topic, key, answer).await;
        wait_for(ws, key, |message| message["method"].is_string()).await
    }

    #[tokio::test]
    async fn a_wallet_without_shares_is_not_asked_to_sign() {
        let ticket = ticket();
        let errand = errand(&ticket);
        let pool = FakePool {
            key: [0x99; 20],
            txid: ticket.txid,
            submitted: Mutex::new(None),
        };
        let session_key = [0x49u8; 32];
        let topic = hex::encode(sha256::Hash::hash(&session_key).to_byte_array());
        let session = saved_session(&topic, session_key);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let relay = tokio::spawn(test_relay(listener));
        let wallet = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let (mut ws, _) = connect_async(format!("ws://{addr}")).await.unwrap();
            show_addresses(&mut ws, &topic, &session_key, json!([ticket.address])).await
        });
        let error = run_session_on(
            &job(),
            Some(session),
            None,
            errand,
            &pool,
            &Sessions::default(),
            false,
            &relay_config(addr),
        )
        .await
        .unwrap_err();
        assert!(error.contains("No address with share work"), "{error}");
        let next = wallet.await.unwrap();
        relay.abort();
        assert_eq!(next["method"], "wc_sessionDelete");
    }

    /// It takes no signature, so the wallet is not asked for the right to one.
    #[tokio::test]
    async fn a_login_asks_a_wallet_for_its_addresses_alone() {
        let ticket = ticket();
        let owner = ticket.hash;
        let paid = [0x99; 20];
        let paid_address = encode_cashaddr("bchtest", CashAddrType::PayToPublicKeyHash, &paid);
        let pool = FakePool {
            key: owner,
            txid: ticket.txid,
            submitted: Mutex::new(None),
        };
        let material = pairing_material();
        let pairing_key = material.sym_key;
        let pairing_topic = material.topic.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let relay = tokio::spawn(test_relay(listener));
        let wallet = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let (mut ws, _) = connect_async(format!("ws://{addr}")).await.unwrap();
            let account = format!("bch:bchtest:{}", ticket.address);
            let (topic, key, methods) =
                approve(&mut ws, &pairing_topic, &pairing_key, &account).await;
            let addresses = json!([ticket.address, paid_address]);
            let next = show_addresses(&mut ws, &topic, &key, addresses).await;
            (methods, next)
        });
        let sessions = Sessions::default();
        let status = run_session_on(
            &job(),
            None,
            Some(material),
            Errand::Login(BitcoinCashNetwork::Chipnet),
            &pool,
            &sessions,
            false,
            &relay_config(addr),
        )
        .await
        .unwrap();
        //* The key that has shares keeps them.
        assert_login(&status, owner, paid);
        let (methods, next) = wallet.await.unwrap();
        relay.abort();
        assert_eq!(methods, json!(["bch_getAddresses"]));
        assert_eq!(next["method"], "wc_sessionDelete");
        assert!(sessions.saved().await.is_none());
    }

    #[test]
    fn reads_the_wallets_addresses_of_this_network() {
        let ticket = ticket();
        let network = BitcoinCashNetwork::Chipnet;
        let mainnet = encode_cashaddr(
            "bitcoincash",
            CashAddrType::PayToPublicKeyHash,
            &ticket.hash,
        );
        let error = read_addresses(&json!([mainnet]), network)
            .unwrap_err()
            .into_reason();
        assert!(error.contains("another network"), "{error}");

        let script = encode_cashaddr("bchtest", CashAddrType::PayToScriptHash, &ticket.hash);
        let error = read_addresses(&json!([script]), network)
            .unwrap_err()
            .into_reason();
        assert!(error.contains("no P2PKH"), "{error}");

        let addresses = read_addresses(&json!([script, ticket.address]), network).unwrap();
        assert_eq!(addresses, [(ticket.address, ticket.hash)]);
    }

    #[test]
    fn settle_requires_the_node_chain_and_the_methods_it_needs() {
        let chain = "bch:bchtest";
        let good = json!({
            "namespaces": {
                "bch": {
                    "accounts": ["bch:bchtest:qtest"],
                    "methods": ["bch_getAddresses", "bch_signMessage"],
                }
            },
            "controller": {"metadata": {"name": "Wallet"}},
            "expiry": 123,
        });
        let signing = errand(&ticket());
        let settled = parse_settle(&good, chain, &signing).unwrap();
        assert_eq!(settled.wallet_name, "Wallet");
        assert_eq!(settled.expiry, 123);

        let mut wrong_chain = good.clone();
        wrong_chain["namespaces"]["bch"]["accounts"] = json!(["bch:bitcoincash:qtest"]);
        let error = parse_settle(&wrong_chain, chain, &signing).unwrap_err();
        assert!(error.contains("another network"), "{error}");

        let mut no_signing = good.clone();
        no_signing["namespaces"]["bch"]["methods"] = json!(["bch_getAddresses"]);
        let error = parse_settle(&no_signing, chain, &signing).unwrap_err();
        assert!(error.contains("signing messages"), "{error}");
        let login = Errand::Login(BitcoinCashNetwork::Chipnet);
        assert!(parse_settle(&no_signing, chain, &login).is_ok());

        let mut no_addresses = good.clone();
        no_addresses["namespaces"]["bch"]["methods"] = json!(["bch_signMessage"]);
        let error = parse_settle(&no_addresses, chain, &signing).unwrap_err();
        assert!(error.contains("sharing its addresses"), "{error}");

        let error = parse_settle(&json!({}), chain, &signing).unwrap_err();
        assert!(error.contains("no session namespaces"), "{error}");

        let error = parse_settle(&json!({"namespaces": {}}), chain, &signing).unwrap_err();
        assert!(error.contains("no bch namespace"), "{error}");

        let mut no_account = good.clone();
        no_account["namespaces"]["bch"]["accounts"] = json!([]);
        let error = parse_settle(&no_account, chain, &signing).unwrap_err();
        assert!(error.contains("no account"), "{error}");
    }

    #[tokio::test]
    #[ignore = "needs the public WalletConnect relay"]
    async fn live_relay_accepts_auth_and_forwards_a_topic() {
        let topic = hex::encode(random_bytes::<32>());
        let relay = RelayConfig::from_env(None);
        let mut subscriber = RelayClient::connect(&relay.relay(&random_bytes::<32>()))
            .await
            .expect("subscriber connects to relay");
        subscriber
            .subscribe(&topic)
            .await
            .expect("subscribe accepted");
        tokio::time::sleep(Duration::from_millis(300)).await;
        let publisher = RelayClient::connect(&relay.relay(&random_bytes::<32>()))
            .await
            .expect("publisher connects to relay");
        let payload = seal(&random_bytes::<32>(), b"hello");
        publisher
            .publish(&topic, payload.clone(), 300, 1108, false)
            .await
            .expect("publish accepted");
        let incoming = tokio::time::timeout(Duration::from_secs(10), subscriber.incoming.recv())
            .await
            .expect("message arrives")
            .expect("relay open");
        assert_eq!(incoming.topic, topic);
        assert_eq!(incoming.message, payload);
    }

    #[test]
    fn envelope_round_trip_and_id() {
        let key = random_bytes::<32>();
        let sealed = seal(&key, b"hello");
        assert_eq!(open(&key, &sealed).unwrap(), b"hello");
        assert!(open(&random_bytes::<32>(), &sealed).is_err());
        assert!(open(&key, &STANDARD.encode([1u8; 40])).is_err());
        assert!(open(&key, "not base64!").is_err());
        let material = pairing_material();
        assert!(
            material
                .uri
                .starts_with(&format!("wc:{}@2?", material.topic))
        );
        assert!(material.uri.contains("relay-protocol=irn&symKey="));
    }

    #[tokio::test]
    async fn handles_wallet_pings_and_session_updates() {
        let ticket = ticket();
        let pool = FakePool {
            key: ticket.hash,
            txid: ticket.txid,
            submitted: Mutex::new(None),
        };
        let session_key = [0x48u8; 32];
        let session_topic = hex::encode(sha256::Hash::hash(&session_key).to_byte_array());
        let saved = saved_session(&session_topic, session_key);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let relay = tokio::spawn(test_relay(listener));
        let topic = session_topic.clone();
        let address = ticket.address.clone();
        let signature = ticket.signature.clone();
        let extended_expiry = unix_now() + 100_000;
        let wallet = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let (mut ws, _) = connect_async(format!("ws://{addr}")).await.unwrap();
            for (id, method, params) in [
                (501u64, "wc_sessionPing", json!({})),
                (
                    502,
                    "wc_sessionUpdate",
                    json!({"namespaces": {"bch": {"methods": [
                        "bch_getAddresses", "bch_signMessage", "bch_extra"
                    ]}}}),
                ),
                (503, "wc_sessionExtend", json!({"expiry": extended_expiry})),
                (
                    504,
                    "wc_sessionEvent",
                    json!({"event": {"name": "addressesChanged", "data": []}}),
                ),
            ] {
                wallet_publish(
                    &mut ws,
                    &topic,
                    &session_key,
                    json!({"id": id, "jsonrpc": "2.0", "method": method, "params": params}),
                )
                .await;
            }
            let request = read_wallet_request(&mut ws, &session_key).await;
            assert_eq!(
                request["params"]["request"]["method"].as_str(),
                Some("bch_getAddresses")
            );
            wallet_publish(
                &mut ws,
                &topic,
                &session_key,
                json!({"id": request["id"], "jsonrpc": "2.0", "result": [address]}),
            )
            .await;
            let request = read_wallet_request(&mut ws, &session_key).await;
            assert_eq!(
                request["params"]["request"]["method"].as_str(),
                Some("bch_signMessage")
            );
            wallet_publish(
                &mut ws,
                &topic,
                &session_key,
                json!({"id": request["id"], "jsonrpc": "2.0", "result": signature}),
            )
            .await;
        });
        let sessions = Sessions::default();
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            run_session_on(
                &job(),
                Some(saved),
                None,
                errand(&ticket),
                &pool,
                &sessions,
                true,
                &relay_config(addr),
            ),
        )
        .await
        .expect("session finishes")
        .expect("session succeeds");
        wallet.await.unwrap();
        relay.abort();
        assert!(matches!(result, JobStatus::Told(Outcome::Sent { .. })));
        assert!(pool.submitted.lock().await.is_some());
        let saved = sessions.saved().await.expect("session kept");
        assert!(saved.methods.iter().any(|method| method == "bch_extra"));
        assert_eq!(saved.expiry, extended_expiry);
    }

    #[tokio::test]
    async fn expired_or_incomplete_saved_sessions_are_dropped() {
        let key = [0x55u8; 32];
        let topic = hex::encode(sha256::Hash::hash(&key).to_byte_array());
        let usable = saved_session(&topic, key);
        let sessions = Sessions::default();
        let mut expired = usable.clone();
        expired.expiry = unix_now();
        *sessions.paired.lock().await = Some(expired);
        assert!(sessions.saved().await.is_none());

        let mut incomplete = usable.clone();
        incomplete.methods = vec!["bch_getAddresses".to_string()];
        assert!(sessions.keep(&usable).await);
        assert!(!sessions.keep(&incomplete).await);
        assert!(sessions.saved().await.is_none());
    }

    #[test]
    fn relay_url_signs_a_jwt_for_the_configured_relay() {
        let url = relay_url(
            "wss://relay.example/",
            "wss://relay.example",
            "proj-1",
            &[0x36; 32],
            1_700_000_000,
        );
        assert!(url.starts_with("wss://relay.example/?auth="));
        assert!(url.contains("projectId=proj-1"));
        let token = url
            .split("auth=")
            .nth(1)
            .unwrap()
            .split('&')
            .next()
            .unwrap();
        let parts: Vec<&str> = token.split('.').collect();
        assert_eq!(parts.len(), 3);
        let header: Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[0]).unwrap()).unwrap();
        let claims: Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[1]).unwrap()).unwrap();
        assert_eq!(header["alg"], "EdDSA");
        assert_eq!(claims["aud"], "wss://relay.example");
        assert_eq!(claims["iat"], 1_700_000_000u64);
        assert_eq!(claims["exp"], 1_700_000_000u64 + 86_400);
        let issuer = claims["iss"].as_str().unwrap();
        let decoded = bs58::decode(issuer.strip_prefix("did:key:z").unwrap())
            .into_vec()
            .unwrap();
        assert_eq!(&decoded[..2], &[0xed, 0x01]);
        let key: [u8; 32] = decoded[2..34].try_into().unwrap();
        let key = ed25519_dalek::VerifyingKey::from_bytes(&key).unwrap();
        assert_eq!(key, SigningKey::from_bytes(&[0x36; 32]).verifying_key());
        let signature =
            ed25519_dalek::Signature::from_slice(&URL_SAFE_NO_PAD.decode(parts[2]).unwrap())
                .unwrap();
        use ed25519_dalek::Verifier as _;
        key.verify(format!("{}.{}", parts[0], parts[1]).as_bytes(), &signature)
            .unwrap();
    }
}
