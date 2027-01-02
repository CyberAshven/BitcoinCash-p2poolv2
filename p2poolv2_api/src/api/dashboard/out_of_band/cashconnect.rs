// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! CashConnect v1 (Nostr) in Rust.
//!
//! The node acts as the dapp: it generates a `bch-cc-v1:` invite, waits for a
//! CashConnect wallet to send a `sessionProposal` request over a Nostr kind
//! 5001 channel, answers with the P2Pool template, confirms `sessionCreate`,
//! and keeps the paired wallet for later tickets. Requests to the wallet are
//! `executeAction` calls on the P2Pool template's `signTicket` action.
//!
//! CashConnect's template actions are signed with a sandboxed CashConnect key
//! derived by the wallet from its CashConnect identity key and the dapp's URL,
//! not with the wallet's share key. The node verifies the returned BCH Schnorr
//! signature over the ticket line, then checks whether that key has share
//! work; a sandboxed key does not, so ticket signing cannot complete through
//! CashConnect v1 until the protocol offers a share-key signing request. The
//! status page says so instead of claiming the ticket was accepted.
//!
//! No browser script or browser SDK is involved. The relay connection is
//! opened only while a ticket waits for a signature, and the wallet can
//! answer from its relay inbox when the user opens it.

use super::connector::{
    Connector, ICON_URL, Job, JobStatus, Sessions as StatusSessions, UNREAD_MESSAGES, WalletRelay,
    random_bytes, send, status_page_for, token, unix_now,
};
use super::wizard::{self, Stop};
use super::{FORM, PAGE};
use crate::api::dashboard::DashboardState;
use crate::api::endpoints::out_of_band::OutOfBand;
use crate::api::server::WebOptions;
use aes_gcm::Aes256Gcm;
use aes_gcm::aead::{Aead, KeyInit};
use axum::Extension;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Uri};
use axum::response::Response;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
#[cfg(test)]
use bitcoin::Txid;
use bitcoin::hashes::{Hash, hash160, sha256};
use bitcoin::secp256k1::{Parity, PublicKey as SecpPublicKey, SecretKey, XOnlyPublicKey, ecdh};
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use futures::StreamExt;
use nostr::prelude::{Event, EventBuilder, FinalizeEvent, Keys, Kind, PublicKey, Tag, Timestamp};
use p2poolv2_lib::config::BitcoinCashNetwork;
use p2poolv2_lib::node::relay_socket::RelaySocket;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::Mutex;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tracing::debug;

/// The default CashConnect Nostr relay.
const RELAY_URL: &str = "wss://nostr.infra.cash";
/// Environment variable that overrides the relay.
const RELAY_ENV: &str = "P2POOL_CASHCONNECT_RELAY_URL";
/// The CashConnect v1 invite scheme.
const PROTOCOL_HANDLER: &str = "bch-cc-v1:";
/// The stored Nostr event kind CashConnect v1 uses.
const CHANNEL_KIND: u16 = 5001;
/// How long a pairing invite stays valid.
const PAIRING_TTL: u64 = 300;
/// How long to wait for a wallet to pair.
const PAIRING_WAIT: Duration = Duration::from_secs(10 * 60);
/// How long to wait for a wallet's action signature.
const SIGNING_WAIT: Duration = Duration::from_secs(10 * 60);
/// How long a request and its relay copy stay valid.
const REQUEST_TTL: u64 = 600;
/// A saved CashConnect session expires after this many seconds.
const SESSION_TTL: u64 = 7 * 24 * 60 * 60;
/// The largest decompressed CashConnect envelope this node accepts.
const MAX_ENVELOPE_BYTES: u64 = 256 * 1024;
/// The largest base64 CashConnect envelope this node accepts.
const MAX_ENVELOPE_CONTENT: usize = 512 * 1024;
/// The status note shown while waiting for a CashConnect action signature.
const ACTION_NOTE: &str = "CashConnect signs dapp actions with a sandboxed CashConnect key, not the key that owns your P2Pool share address.";
/// Why a verified CashConnect signature still cannot claim a ticket.
const SHARE_KEY_BLOCKER: &str = "CashConnect signed your ticket with its sandboxed CashConnect key, which does not own P2Pool share work. CashConnect v1 has no request to sign with your share key, so this node cannot credit the ticket. Use WalletConnect HD, WizardConnect, or the copy/paste line below.";
/// The dapp name shown in the wallet's session proposal.
const DAPP_NAME: &str = "P2Poolv2";
/// The dapp URL shown in the wallet's session proposal. The wallet uses it to
/// derive its sandboxed CashConnect key, so it must stay stable.
const DAPP_URL: &str = "https://github.com/CyberAshven/BitcoinCash-p2poolv2";

/// A wallet paired with this node. Every ticket that uses the pairing holds it,
/// and so does `Sessions` while it is kept.
pub(crate) struct SavedSession {
    /// The secret of the key that the node has for this pairing alone.
    node_secret: String,
    /// The wallet's session Nostr public key, x-only hex.
    wallet: String,
    /// The token categories the wallet allowed this session to see.
    allowed_tokens: Vec<String>,
    /// When this saved session stops being used.
    expires: u64,
    /// The time of the wallet's newest message that a ticket has read, 0 at
    /// first. The next ticket's subscription starts after it, so the relay does
    /// not repeat the old ones.
    last_event: AtomicU64,
}

impl SavedSession {
    fn new(node_secret: &str, wallet: String, allowed_tokens: Vec<String>) -> Arc<Self> {
        Arc::new(Self {
            node_secret: node_secret.to_string(),
            wallet,
            allowed_tokens,
            expires: unix_now() + SESSION_TTL,
            last_event: AtomicU64::new(0),
        })
    }

    /// Ask for no message again that is as old as `event` of the wallet. A time
    /// ahead counts as now: a wallet that then sets its clock right would not be
    /// heard until that time.
    fn mark_read(&self, event: &Event) {
        let at = event.created_at.as_secs().min(unix_now());
        self.last_event.fetch_max(at, Ordering::Relaxed);
    }

    fn is_usable(&self, now: u64) -> bool {
        self.expires > now + 60
            && self.wallet.len() == 64
            && self.allowed_tokens.iter().all(|token| !token.is_empty())
    }
}

/// The sessions and paired wallet for this node's CashConnect connector.
#[derive(Clone, Default)]
pub(crate) struct Sessions {
    jobs: StatusSessions,
    paired: Arc<Mutex<Option<Arc<SavedSession>>>>,
}

impl Sessions {
    pub(crate) fn jobs(&self) -> &StatusSessions {
        &self.jobs
    }

    async fn saved(&self) -> Option<Arc<SavedSession>> {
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

    /// Keep `session` for the operator's next tickets, unless another is kept.
    async fn keep(&self, session: &Arc<SavedSession>) {
        let mut paired = self.paired.lock().await;
        paired.get_or_insert_with(|| session.clone());
    }

    /// Drop `session`, if it is the one kept.
    async fn forget(&self, session: &Arc<SavedSession>) {
        let mut paired = self.paired.lock().await;
        paired.take_if(|kept| Arc::ptr_eq(kept, session));
    }

    /// Keep a wallet that an operator connected for a ticket.
    #[cfg(test)]
    pub(crate) async fn keep_for_test(&self) {
        let secret = Keys::generate().secret_key().to_secret_hex();
        let wallet = Keys::generate().public_key().to_hex();
        let session = SavedSession::new(&secret, wallet, Vec::new());
        self.keep(&session).await;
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

/// Start an operator's CashConnect session for `way` (`fast` or `private`).
pub(crate) async fn start_operator(
    out_of_band: &OutOfBand,
    transactions: &str,
    way: &str,
    network: BitcoinCashNetwork,
) -> Result<String, String> {
    let (line, finish) = wizard::prepare_operator(out_of_band, transactions, way, network).await?;
    spawn_session(out_of_band, token(), line, finish, FORM, true).await
}

/// Start a public visitor's CashConnect session.
pub(crate) async fn start_visitor(
    out_of_band: &OutOfBand,
    transactions: &str,
    network: BitcoinCashNetwork,
) -> Result<String, String> {
    let (line, finish) = wizard::prepare_visitor(out_of_band, transactions, network).await?;
    spawn_session(out_of_band, token(), line, finish, PAGE, false).await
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
    spawn_session(out_of_band, token(), line, finish, PAGE, false).await
}

fn relay_url() -> String {
    std::env::var(RELAY_ENV)
        .ok()
        .map(|url| url.trim().to_string())
        .filter(|url| !url.is_empty())
        .unwrap_or_else(|| RELAY_URL.to_string())
}

/// The pairing URI for a dapp public key and relay.
pub(crate) fn invite_uri(pubkey_hex: &str, relay_url: &str) -> String {
    format!(
        "{PROTOCOL_HANDLER}{pubkey_hex}?relay={}",
        query_encode(relay_url)
    )
}

fn query_encode(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.*".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

async fn spawn_session(
    out_of_band: &OutOfBand,
    token: String,
    line: String,
    finish: wizard::Finish,
    back: &'static str,
    reuse: bool,
) -> Result<String, String> {
    let relay = WalletRelay {
        url: relay_url(),
        proxy: out_of_band.wallet_relay_proxy.clone(),
    };
    let saved = if reuse {
        out_of_band.cashconnect.saved().await
    } else {
        None
    };
    let secret_hex = match &saved {
        Some(session) => session.node_secret.clone(),
        None => Keys::generate().secret_key().to_secret_hex(),
    };
    let keys = Keys::parse(&secret_hex).map_err(|error| error.to_string())?;
    let initial = match &saved {
        Some(_) => JobStatus::Connecting {
            wallet: "CashConnect wallet".to_string(),
        },
        None => {
            let uri = invite_uri(&keys.public_key().to_hex(), &relay.url);
            let qr = wizard::qr_svg(&uri);
            JobStatus::Pairing { uri, qr }
        }
    };
    let job = Arc::new(Mutex::new(Job::with_connector(
        Connector::CashConnect,
        initial,
        back,
    )));
    let shown = job.clone();
    let notes = out_of_band.notes.clone();
    let sessions = out_of_band.cashconnect.clone();
    let work = async move {
        let outcome = run_session_on(
            &shown,
            &secret_hex,
            saved,
            &line,
            finish,
            &notes,
            &sessions,
            reuse,
            &relay,
        )
        .await;
        let status = outcome.unwrap_or_else(|reason| JobStatus::Failed { reason });
        shown.lock().await.show(status);
    };
    let sessions = out_of_band.cashconnect.jobs();
    sessions.start(token.clone(), job, reuse, work).await?;
    Ok(token)
}

/// The CashConnect template the wallet instantiates for this dapp's actions.
///
/// `signTicket` resolves `key.public_key` and a BCH Schnorr data signature
/// over the ticket line's SHA-256 with the wallet's sandboxed CashConnect key.
/// The wallet's key is the only private key in the template compilation data.
pub(crate) fn template() -> Value {
    json!({
        "name": "P2Poolv2",
        "description": "P2Pool v2 out-of-band transaction tickets",
        "actions": {
            "signTicket": {
                "meta": {
                    "title": "Verify P2Pool ticket request",
                    "description": "Sign the P2Pool ticket request with this dapp's sandboxed CashConnect key",
                    "requiresApproval": false,
                },
                "params": {
                    "message": {"type": "string", "name": "Ticket line"},
                },
                "instructions": [
                    {
                        "type": "resolve",
                        "payload": {
                            "publicKey": "<key.public_key>",
                            "signature": "<key.schnorr_data_signature.ticketText>",
                        },
                    },
                ],
                "returns": {
                    "publicKey": {"type": "publicKey", "name": "Public key"},
                    "signature": {"type": "signature", "name": "Signature"},
                },
            },
        },
        "scripts": {
            "ticketText": {"script": "$(<message>)"},
        },
    })
}

/// Extended JSON bytes, as CashConnect encodes `Uint8Array` values.
fn ext_bytes(bytes: &[u8]) -> Value {
    Value::String(format!("<Uint8Array: {}>", hex::encode(bytes)))
}

/// Decode an extended JSON `Uint8Array` value.
fn ext_to_bytes(value: &Value) -> Result<Vec<u8>, String> {
    let text = value
        .as_str()
        .ok_or_else(|| "expected an extended JSON byte string".to_string())?;
    let hex = text
        .strip_prefix("<Uint8Array: ")
        .and_then(|rest| rest.strip_suffix('>'))
        .ok_or_else(|| "expected an extended JSON byte string".to_string())?;
    hex::decode(hex).map_err(|error| format!("bad extended JSON bytes: {error}"))
}

/// Derive CashConnect's per-peer AES key:
/// SHA256(x(dapp_secret * wallet_xonly_pubkey)).
pub(crate) fn derive_shared_key(
    secret_hex: &str,
    peer_pubkey_hex: &str,
) -> Result<[u8; 32], String> {
    let secret_bytes = hex::decode(secret_hex).map_err(|_| "invalid secret key".to_string())?;
    let secret =
        SecretKey::from_slice(&secret_bytes).map_err(|_| "invalid secret key".to_string())?;
    let peer_bytes: [u8; 32] = hex::decode(peer_pubkey_hex)
        .map_err(|_| "invalid peer public key".to_string())?
        .try_into()
        .map_err(|_| "invalid peer public key".to_string())?;
    let xonly = XOnlyPublicKey::from_slice(&peer_bytes)
        .map_err(|_| "invalid peer public key".to_string())?;
    // CashConnect lifts x-only keys with the even-Y prefix.
    let peer = SecpPublicKey::from_x_only_public_key(xonly, Parity::Even);
    let point = ecdh::shared_secret_point(&peer, &secret);
    Ok(sha256::Hash::hash(&point[..32]).to_byte_array())
}

fn gzip(data: &[u8]) -> Result<Vec<u8>, String> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(data).map_err(|error| error.to_string())?;
    encoder.finish().map_err(|error| error.to_string())
}

fn gunzip(data: &[u8], limit: u64) -> Result<Vec<u8>, String> {
    let decoder = GzDecoder::new(data);
    let mut out = Vec::new();
    decoder
        .take(limit + 1)
        .read_to_end(&mut out)
        .map_err(|error| error.to_string())?;
    if out.len() as u64 > limit {
        return Err("the CashConnect envelope is too large".to_string());
    }
    Ok(out)
}

/// Encrypt a CashConnect envelope: base64(iv || AES-256-GCM(gzip(json))).
fn seal_envelope(key: &[u8; 32], envelope: &Value) -> Result<String, String> {
    let json = serde_json::to_string(envelope).map_err(|error| error.to_string())?;
    let compressed = gzip(json.as_bytes())?;
    let iv = random_bytes::<12>();
    let cipher = Aes256Gcm::new_from_slice(key)
        .map_err(|_| "could not start the CashConnect cipher".to_string())?;
    let nonce = iv.into();
    let encrypted = cipher
        .encrypt(&nonce, compressed.as_slice())
        .map_err(|_| "could not encrypt the CashConnect envelope".to_string())?;
    let mut out = Vec::with_capacity(iv.len() + encrypted.len());
    out.extend_from_slice(&iv);
    out.extend_from_slice(&encrypted);
    Ok(STANDARD.encode(out))
}

/// Decrypt a CashConnect envelope.
fn open_envelope(key: &[u8; 32], content: &str) -> Result<Value, String> {
    if content.len() > MAX_ENVELOPE_CONTENT {
        return Err("the CashConnect envelope is too large".to_string());
    }
    let bytes = STANDARD
        .decode(content.as_bytes())
        .map_err(|error| format!("not base64: {error}"))?;
    if bytes.len() < 12 + 16 {
        return Err("too short for a CashConnect envelope".to_string());
    }
    let (iv, encrypted) = bytes.split_at(12);
    let iv: [u8; 12] = iv
        .try_into()
        .map_err(|_| "too short for a CashConnect envelope".to_string())?;
    let cipher = Aes256Gcm::new_from_slice(key)
        .map_err(|_| "could not start the CashConnect cipher".to_string())?;
    let nonce = iv.into();
    let compressed = cipher
        .decrypt(&nonce, encrypted)
        .map_err(|_| "the CashConnect envelope did not decrypt".to_string())?;
    let json = gunzip(&compressed, MAX_ENVELOPE_BYTES)?;
    let text =
        String::from_utf8(json).map_err(|_| "the CashConnect envelope is not UTF-8".to_string())?;
    serde_json::from_str(&text).map_err(|error| error.to_string())
}

fn rpc_id() -> String {
    hex::encode(random_bytes::<8>())
}

/// Whether `event` is a valid, unexpired CashConnect event addressed to
/// `dapp_pubkey` and newer than `min_created_at`.
fn event_is_acceptable(
    event: &Event,
    dapp_pubkey: &str,
    min_created_at: Option<u64>,
    now: u64,
) -> bool {
    if event.kind != Kind::Custom(CHANNEL_KIND) || event.verify().is_err() {
        return false;
    }
    if let Some(min) = min_created_at
        && event.created_at.as_secs() < min
    {
        return false;
    }
    let expired = event.tags.iter().any(|tag| {
        let parts = tag.as_slice();
        parts.len() >= 2
            && parts[0] == "expiration"
            && parts[1].parse::<u64>().is_ok_and(|expires| expires <= now)
    });
    if expired {
        return false;
    }
    event.tags.iter().any(|tag| {
        let parts = tag.as_slice();
        parts.len() >= 2 && parts[0] == "p" && parts[1] == dapp_pubkey
    })
}

/// A Nostr relay connection subscribed to this dapp's CashConnect events.
struct Relay {
    ws: RelaySocket,
    subscription: String,
    dapp_pubkey: String,
    pending: VecDeque<Event>,
    /// First event timestamp this subscription accepts, when resuming.
    min_created_at: Option<u64>,
}

impl Relay {
    async fn connect(
        relay: &WalletRelay,
        dapp_pubkey: &str,
        cursor: Option<u64>,
    ) -> Result<Self, String> {
        let mut ws = relay
            .connect()
            .await
            .map_err(|error| format!("Could not reach the CashConnect relay: {error}"))?;
        let subscription = format!("p2pool-{}", token());
        let mut filter = json!({
            "kinds": [CHANNEL_KIND],
            "#p": [dapp_pubkey],
        });
        let min_created_at = cursor.map(|cursor| cursor.saturating_add(1));
        if let Some(since) = min_created_at {
            filter["since"] = json!(since);
        }
        send(&mut ws, json!(["REQ", subscription, filter]).to_string())
            .await
            .map_err(|error| format!("Could not subscribe on the CashConnect relay: {error}"))?;
        Ok(Self {
            ws,
            subscription,
            dapp_pubkey: dapp_pubkey.to_string(),
            pending: VecDeque::new(),
            min_created_at,
        })
    }

    fn accepts(&self, event: &Event) -> bool {
        event_is_acceptable(event, &self.dapp_pubkey, self.min_created_at, unix_now())
    }

    fn push_event_frame(&mut self, message: &Value) {
        if self.pending.len() >= UNREAD_MESSAGES {
            return;
        }
        let Some(event) = parse_event(message) else {
            return;
        };
        if self.accepts(&event) {
            self.pending.push_back(event);
        }
    }

    /// Publish one signed CashConnect event and wait for the relay's OK. The
    /// first events that arrive while waiting are kept for `next_event`.
    async fn publish(
        &mut self,
        keys: &Keys,
        peer_hex: &str,
        content: String,
        expiration: Option<u64>,
    ) -> Result<(), String> {
        let peer =
            PublicKey::parse(peer_hex).map_err(|_| "invalid wallet public key".to_string())?;
        let mut builder =
            EventBuilder::new(Kind::Custom(CHANNEL_KIND), content).tag(Tag::public_key(peer));
        if let Some(expires) = expiration {
            builder = builder.tag(Tag::expiration(Timestamp::from(expires)));
        }
        let event = builder.finalize(keys).map_err(|error| error.to_string())?;
        let id = event.id.to_hex();
        let value = serde_json::to_value(&event).map_err(|error| error.to_string())?;
        send(&mut self.ws, json!(["EVENT", value]).to_string())
            .await
            .map_err(|error| format!("Could not send to the CashConnect relay: {error}"))?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err("The CashConnect relay did not answer the publish.".to_string());
            }
            let frame = tokio::time::timeout(remaining, self.ws.next())
                .await
                .map_err(|_| "The CashConnect relay did not answer the publish.".to_string())?
                .ok_or_else(|| "The CashConnect relay closed the connection.".to_string())?
                .map_err(|error| format!("The CashConnect relay connection failed: {error}"))?;
            let WsMessage::Text(text) = frame else {
                continue;
            };
            let Ok(message) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            match message.get(0).and_then(Value::as_str) {
                Some("OK") => {
                    if message.get(1).and_then(Value::as_str) == Some(id.as_str()) {
                        if message.get(2).and_then(Value::as_bool) == Some(true) {
                            return Ok(());
                        }
                        let reason = message
                            .get(3)
                            .and_then(Value::as_str)
                            .unwrap_or("the relay refused the event");
                        return Err(format!("The CashConnect relay refused the event: {reason}"));
                    }
                }
                Some("CLOSED")
                    if message.get(1).and_then(Value::as_str)
                        == Some(self.subscription.as_str()) =>
                {
                    let reason = message
                        .get(2)
                        .and_then(Value::as_str)
                        .unwrap_or("the relay closed the subscription");
                    return Err(format!(
                        "The CashConnect relay closed the subscription: {reason}"
                    ));
                }
                Some("EVENT") => self.push_event_frame(&message),
                _ => {}
            }
        }
    }

    /// The next verified event addressed to this dapp before `deadline`. A
    /// wallet that sends none until then is given up with `timeout_message`.
    async fn next_event(
        &mut self,
        deadline: tokio::time::Instant,
        timeout_message: &str,
    ) -> Result<Event, Stop> {
        if let Some(event) = self.pending.pop_front() {
            return Ok(event);
        }
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(Stop::unfit(timeout_message));
            }
            let frame = tokio::time::timeout(remaining, self.ws.next())
                .await
                .map_err(|_| Stop::unfit(timeout_message))?
                .ok_or_else(|| "The CashConnect relay closed the connection.".to_string())?
                .map_err(|error| format!("The CashConnect relay connection failed: {error}"))?;
            let WsMessage::Text(text) = frame else {
                continue;
            };
            let Ok(message) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            match message.get(0).and_then(Value::as_str) {
                Some("EVENT") => {
                    let Some(event) = parse_event(&message) else {
                        continue;
                    };
                    if self.accepts(&event) {
                        return Ok(event);
                    }
                }
                Some("CLOSED")
                    if message.get(1).and_then(Value::as_str)
                        == Some(self.subscription.as_str()) =>
                {
                    let reason = message
                        .get(2)
                        .and_then(Value::as_str)
                        .unwrap_or("the relay closed the subscription");
                    return Err(Stop::Failed(format!(
                        "The CashConnect relay closed the subscription: {reason}"
                    )));
                }
                _ => {}
            }
        }
    }
}

fn parse_event(message: &Value) -> Option<Event> {
    let value = message.get(2)?;
    let event: Event = serde_json::from_value(value.clone()).ok()?;
    event.verify().ok()?;
    Some(event)
}

/// Reply to the reserved `__rpcPing` request of the wallet of `session`.
async fn answer_ping(
    relay: &mut Relay,
    keys: &Keys,
    session: &SavedSession,
    rpc_id: &str,
) -> Result<(), String> {
    let key = derive_shared_key(&session.node_secret, &session.wallet)?;
    let response = json!({
        "type": "response",
        "method": "__rpcPing",
        "rpcId": rpc_id,
        "payload": {},
    });
    let sealed = seal_envelope(&key, &response)?;
    relay.publish(keys, &session.wallet, sealed, None).await
}

/// Establish a fresh CashConnect pairing over the relay, with the first wallet
/// that says something. A link holds no secret, and that wallet's message shows
/// everybody at the relay which key it names, so whoever comes later may be a
/// stranger. A wallet whose user declines tells nobody and comes back with
/// another key, so the page says from then on that the link is used up.
async fn establish_session(
    job: &Arc<Mutex<Job>>,
    relay: &mut Relay,
    keys: &Keys,
    secret_hex: &str,
    chain: &str,
) -> Result<Arc<SavedSession>, Stop> {
    let deadline = tokio::time::Instant::now() + PAIRING_WAIT;
    let mut wallet: Option<String> = None;
    loop {
        let event = relay
            .next_event(
                deadline,
                "The wallet did not answer the pairing in time. Scan the code or open the link in your CashConnect wallet and try again.",
            )
            .await?;
        let peer = event.pubkey.to_hex();
        if wallet.as_ref().is_some_and(|wallet| *wallet != peer) {
            continue;
        }
        let Ok(key) = derive_shared_key(secret_hex, &peer) else {
            continue;
        };
        let Ok(envelope) = open_envelope(&key, &event.content) else {
            continue;
        };
        let is_first = wallet.replace(peer.clone()).is_none();
        if is_first {
            job.lock().await.show(JobStatus::Asked);
        }
        let kind = envelope.get("type").and_then(Value::as_str);
        let method = envelope.get("method").and_then(Value::as_str);
        let rpc = envelope
            .get("rpcId")
            .and_then(Value::as_str)
            .map(str::to_string);
        if kind == Some("request") && method == Some("__rpcPing") {
            if let Some(rpc) = rpc {
                let response = json!({
                    "type": "response",
                    "method": "__rpcPing",
                    "rpcId": rpc,
                    "payload": {},
                });
                let sealed = seal_envelope(&key, &response)?;
                relay.publish(keys, &peer, sealed, None).await?;
            }
            continue;
        }
        if kind != Some("request") {
            continue;
        }
        match method {
            Some("sessionProposal") => {
                let Some(rpc) = rpc else {
                    continue;
                };
                let response = json!({
                    "type": "response",
                    "method": "sessionProposal",
                    "rpcId": rpc,
                    "payload": {
                        "id": unix_now() * 1000,
                        "dapp": {
                            "name": DAPP_NAME,
                            "url": DAPP_URL,
                            "icon": ICON_URL,
                            "description": "P2Pool v2 out-of-band transaction tickets",
                        },
                        "chain": chain,
                        "template": template(),
                        "allowedTokens": [],
                        "methods": ["getBalances", "getTokens", "executeAction"],
                        "events": ["balancesChanged"],
                    },
                });
                let sealed = seal_envelope(&key, &response)?;
                relay
                    .publish(keys, &peer, sealed, Some(unix_now() + PAIRING_TTL))
                    .await?;
            }
            Some("sessionCreate") => {
                let Some(rpc) = rpc else {
                    continue;
                };
                let allowed_tokens = envelope
                    .get("payload")
                    .and_then(|payload| payload.get("allowedTokens"))
                    .and_then(Value::as_array)
                    .map(|tokens| {
                        tokens
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                let response = json!({
                    "type": "response",
                    "method": "sessionCreate",
                    "rpcId": rpc,
                    "payload": {},
                });
                let sealed = seal_envelope(&key, &response)?;
                relay.publish(keys, &peer, sealed, None).await?;
                return Ok(SavedSession::new(secret_hex, peer, allowed_tokens));
            }
            _ => continue,
        }
    }
}

struct Proof {
    public_key: Vec<u8>,
    signature: Vec<u8>,
}

fn parse_action_proof(payload: &Value) -> Result<Proof, String> {
    let data = payload
        .get("data")
        .ok_or_else(|| "The wallet sent no action data.".to_string())?;
    let public_key = data
        .get("publicKey")
        .ok_or_else(|| "The wallet sent no public key.".to_string())
        .and_then(ext_to_bytes)?;
    let signature = data
        .get("signature")
        .ok_or_else(|| "The wallet sent no signature.".to_string())
        .and_then(ext_to_bytes)?;
    Ok(Proof {
        public_key,
        signature,
    })
}

/// Verify the CashConnect template's signature over `line`, returning the
/// HASH160 of the key that signed it.
fn verify_proof(line: &str, public_key: &[u8], signature: &[u8]) -> Result<[u8; 20], String> {
    if signature.len() != 64 {
        return Err("The wallet's CashConnect signature is not 64 bytes.".to_string());
    }
    let key = bitcoin::PublicKey::from_slice(public_key)
        .map_err(|_| "The wallet's CashConnect public key is not valid.".to_string())?;
    let digest = sha256::Hash::hash(line.as_bytes()).to_byte_array();
    if !p2poolv2_lib::shares::bch_schnorr::verify(signature, public_key, &digest) {
        return Err("The wallet's CashConnect signature did not verify.".to_string());
    }
    Ok(hash160::Hash::hash(&key.to_bytes()).to_byte_array())
}

/// Ask the paired wallet to run the template's `signTicket` action over
/// `line` and wait for its signature.
async fn request_ticket_signature(
    relay: &mut Relay,
    keys: &Keys,
    session: &SavedSession,
    line: &str,
) -> Result<Proof, Stop> {
    let key = derive_shared_key(&session.node_secret, &session.wallet).map_err(Stop::unfit)?;
    let rpc = rpc_id();
    let request = json!({
        "type": "request",
        "method": "executeAction",
        "rpcId": rpc,
        "payload": {
            "action": "signTicket",
            "params": {
                "message": ext_bytes(line.as_bytes()),
            },
        },
    });
    let sealed = seal_envelope(&key, &request).map_err(Stop::unfit)?;
    relay
        .publish(
            keys,
            &session.wallet,
            sealed,
            Some(unix_now() + REQUEST_TTL),
        )
        .await?;
    let deadline = tokio::time::Instant::now() + SIGNING_WAIT;
    loop {
        let event = relay
            .next_event(
                deadline,
                "The wallet did not answer the signing request in time. Open the CashConnect wallet and try again.",
            )
            .await?;
        if event.pubkey.to_hex() != session.wallet {
            continue;
        }
        let Ok(envelope) = open_envelope(&key, &event.content) else {
            continue;
        };
        session.mark_read(&event);
        let kind = envelope.get("type").and_then(Value::as_str);
        let method = envelope.get("method").and_then(Value::as_str);
        let incoming_rpc = envelope.get("rpcId").and_then(Value::as_str);
        let payload = envelope.get("payload").unwrap_or(&Value::Null);
        if kind == Some("response") && incoming_rpc == Some(rpc.as_str()) {
            if method == Some("__rpcError") {
                let message = payload
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("Unknown remote error");
                return Err(Stop::Failed(format!(
                    "The wallet refused the request: {message}"
                )));
            }
            if method == Some("executeAction") {
                return parse_action_proof(payload).map_err(Stop::unfit);
            }
            continue;
        }
        if kind == Some("notification") {
            match method {
                Some("sessionDelete") => {
                    return Err(Stop::Left(
                        "The wallet disconnected the session. (6000)".to_string(),
                    ));
                }
                Some("__rpcCancel")
                    if payload.get("requestId").and_then(Value::as_str) == Some(rpc.as_str()) =>
                {
                    let reason = "The wallet cancelled the signing request.";
                    return Err(Stop::Failed(reason.to_string()));
                }
                _ => continue,
            }
        }
        if kind == Some("request") && method == Some("__rpcPing") {
            let Some(incoming_rpc) = incoming_rpc else {
                continue;
            };
            answer_ping(relay, keys, session, incoming_rpc).await?;
        }
    }
}

/// Delete `session` at the wallet, which would go on showing it as connected. A
/// wallet that is offline finds the message later.
async fn delete_session(
    relay: &mut Relay,
    keys: &Keys,
    session: &SavedSession,
) -> Result<(), String> {
    let key = derive_shared_key(&session.node_secret, &session.wallet)?;
    let notification = json!({
        "type": "notification",
        "method": "sessionDelete",
        "payload": {},
    });
    let sealed = seal_envelope(&key, &notification)?;
    let expires = Some(unix_now() + SESSION_TTL);
    relay.publish(keys, &session.wallet, sealed, expires).await
}

/// Run a session and return what its page shows at the end. It is kept for the
/// operator's next ticket (`reuse`) while it is of use, and otherwise deleted at
/// the wallet by the last ticket that uses it.
#[allow(clippy::too_many_arguments)]
async fn run_session_on<P: wizard::Pool>(
    job: &Arc<Mutex<Job>>,
    secret_hex: &str,
    saved: Option<Arc<SavedSession>>,
    line: &str,
    finish: wizard::Finish,
    notes: &P,
    sessions: &Sessions,
    reuse: bool,
    relay: &WalletRelay,
) -> Result<JobStatus, String> {
    let keys = Keys::parse(secret_hex).map_err(|error| error.to_string())?;
    let dapp_pubkey = keys.public_key().to_hex();
    let last_event = saved
        .as_ref()
        .map(|session| session.last_event.load(Ordering::Relaxed));
    let mut relay = Relay::connect(relay, &dapp_pubkey, last_event).await?;
    let session = match saved {
        Some(session) => session,
        None => {
            let chain = finish.network().cashaddr_prefix();
            let session = establish_session(job, &mut relay, &keys, secret_hex, chain)
                .await
                .map_err(Stop::into_reason)?;
            if reuse {
                sessions.keep(&session).await;
            }
            session
        }
    };
    let ended = sign_ticket(&mut relay, &keys, &session, line, notes, job).await;
    let is_good = matches!(ended, Ok(_) | Err(Stop::Failed(_)));
    if !is_good {
        sessions.forget(&session).await;
    }
    let knows_the_end = matches!(ended, Err(Stop::Left(_)));
    //* Nothing while it is kept or another ticket uses it.
    let last_use = Arc::into_inner(session);
    if let Some(session) = last_use.filter(|_| !knows_the_end) {
        //* The page shows the end meanwhile.
        tokio::spawn(async move {
            if let Err(reason) = delete_session(&mut relay, &keys, &session).await {
                debug!("The CashConnect wallet was not told of the end: {reason}");
            }
        });
    }
    ended.map_err(Stop::into_reason)
}

/// Have the wallet of `session` sign `line`, and say why that cannot finish the
/// ticket.
async fn sign_ticket<P: wizard::Pool>(
    relay: &mut Relay,
    keys: &Keys,
    session: &SavedSession,
    line: &str,
    notes: &P,
    job: &Arc<Mutex<Job>>,
) -> Result<JobStatus, Stop> {
    job.lock().await.show(JobStatus::Waiting {
        wallet: "CashConnect wallet".to_string(),
        note: ACTION_NOTE.to_string(),
    });
    let proof = request_ticket_signature(relay, keys, session, line).await?;
    let hash = verify_proof(line, &proof.public_key, &proof.signature).map_err(Stop::unfit)?;
    let worths = notes
        .worth(&[hash])
        .await
        .ok_or_else(|| "The out-of-band service has stopped.".to_string())?;
    if worths.first().copied().unwrap_or(0) == 0 {
        return Err(Stop::Failed(SHARE_KEY_BLOCKER.to_string()));
    }
    Err(Stop::Failed(
        "The CashConnect key signed the ticket and has share work, but CashConnect v1 signatures are BCH Schnorr, not the Bitcoin signed-message signature the P2Pool ticket verifier checks. Use WalletConnect HD, WizardConnect, or copy/paste signing."
            .to_string(),
    ))
}

/// The status page for a CashConnect session token.
pub(crate) async fn status_page(
    State(dashboard): State<Arc<DashboardState>>,
    Extension(web): Extension<WebOptions>,
    Path(token): Path<String>,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    let sessions = dashboard
        .app
        .out_of_band
        .as_ref()
        .map(|out| out.cashconnect.jobs());
    status_page_for(&dashboard, &web, &uri, &headers, sessions, &token).await
}

#[cfg(test)]
mod tests {
    use super::super::connector::relay_at;
    use super::*;
    use bitcoin::hashes::Hash;
    use bitcoin::{NetworkKind, PrivateKey, Txid};
    use futures::SinkExt;
    use p2poolv2_lib::address::bch_share::{CashAddrType, encode_cashaddr};
    use p2poolv2_lib::out_of_band::note::KeyHash;
    use p2poolv2_lib::out_of_band::notes::{Announce, Submitted};
    use p2poolv2_lib::out_of_band::service::Refused;
    use p2poolv2_lib::out_of_band::voucher;
    use std::sync::atomic::AtomicBool;
    use tokio_tungstenite::connect_async;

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

    #[derive(Clone)]
    struct Ticket {
        hash: KeyHash,
        address: String,
        line: String,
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
        Ticket {
            hash,
            address,
            line,
            until,
            txid,
        }
    }

    fn finish(ticket: &Ticket) -> wizard::Finish {
        wizard::Finish::Voucher {
            id: ticket.txid,
            until: ticket.until,
            network: BitcoinCashNetwork::Chipnet,
            raw: vec![vec![0xaa]],
        }
    }

    fn job() -> Arc<Mutex<Job>> {
        Arc::new(Mutex::new(Job::with_connector(
            Connector::CashConnect,
            JobStatus::Pairing {
                uri: "bch-cc-v1:test".to_string(),
                qr: String::new(),
            },
            PAGE,
        )))
    }

    fn sandbox_key() -> ([u8; 32], Vec<u8>) {
        let secret = [0x77u8; 32];
        let key = PrivateKey::from_slice(&secret, NetworkKind::Test).unwrap();
        let public = key
            .public_key(&bitcoin::secp256k1::Secp256k1::new())
            .to_bytes();
        (secret, public)
    }

    type WalletSocket = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    async fn read_wallet_event(ws: &mut WalletSocket) -> Value {
        loop {
            let Some(Ok(WsMessage::Text(text))) = ws.next().await else {
                panic!("wallet link closed");
            };
            let Ok(message) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            if message.get(0).and_then(Value::as_str) == Some("EVENT") {
                return message.get(2).cloned().expect("event value");
            }
        }
    }

    /// Wallet event timestamps strictly increase across tests, so a later
    /// subscription's `since` cursor never filters a new test event.
    fn next_wallet_timestamp() -> u64 {
        static CLOCK: AtomicU64 = AtomicU64::new(0);
        let tick = CLOCK.fetch_add(1, Ordering::Relaxed) + 1;
        unix_now().saturating_add(tick)
    }

    fn build_wallet_event(
        keys: &Keys,
        dapp_hex: &str,
        wallet_secret: &str,
        envelope: &Value,
        created_at: u64,
        expiration: Option<u64>,
    ) -> Value {
        let key = derive_shared_key(wallet_secret, dapp_hex).unwrap();
        let content = seal_envelope(&key, envelope).unwrap();
        let peer = PublicKey::parse(dapp_hex).unwrap();
        let mut builder = EventBuilder::new(Kind::Custom(CHANNEL_KIND), content)
            .tag(Tag::public_key(peer))
            .custom_created_at(Timestamp::from(created_at));
        if let Some(expires) = expiration {
            builder = builder.tag(Tag::expiration(Timestamp::from(expires)));
        }
        let event = builder.finalize(keys).unwrap();
        serde_json::to_value(&event).unwrap()
    }

    async fn wallet_publish(
        ws: &mut WalletSocket,
        keys: &Keys,
        dapp_hex: &str,
        wallet_secret: &str,
        envelope: &Value,
        expiration: Option<u64>,
    ) {
        let value = build_wallet_event(
            keys,
            dapp_hex,
            wallet_secret,
            envelope,
            next_wallet_timestamp(),
            expiration,
        );
        ws.send(WsMessage::Text(json!(["EVENT", value]).to_string().into()))
            .await
            .unwrap();
        loop {
            let Some(Ok(WsMessage::Text(text))) = ws.next().await else {
                panic!("wallet link closed");
            };
            let Ok(message) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            if message.get(0).and_then(Value::as_str) == Some("OK") {
                assert_eq!(message.get(2).and_then(Value::as_bool), Some(true));
                return;
            }
        }
    }

    async fn wallet_request(
        ws: &mut WalletSocket,
        keys: &Keys,
        dapp_hex: &str,
        wallet_secret: &str,
        method: &str,
        payload: Value,
        rpc_id: &str,
    ) -> Value {
        wallet_publish(
            ws,
            keys,
            dapp_hex,
            wallet_secret,
            &json!({
                "type": "request",
                "method": method,
                "rpcId": rpc_id,
                "payload": payload,
            }),
            None,
        )
        .await;
        loop {
            let event = read_wallet_event(ws).await;
            assert_eq!(event.get("pubkey").and_then(Value::as_str), Some(dapp_hex));
            let key = derive_shared_key(wallet_secret, dapp_hex).unwrap();
            let Some(content) = event.get("content").and_then(Value::as_str) else {
                continue;
            };
            let Ok(envelope) = open_envelope(&key, content) else {
                continue;
            };
            if envelope.get("type").and_then(Value::as_str) == Some("response")
                && envelope.get("rpcId").and_then(Value::as_str) == Some(rpc_id)
            {
                return envelope;
            }
        }
    }

    #[derive(Clone, Copy)]
    enum WalletMode {
        Normal,
        PingThenNormal,
        AmongStrangers,
        Cancel,
        BadSignature,
        SessionDelete,
        Refuse(&'static str),
    }

    /// A simulated CashConnect wallet: optionally pairs through
    /// `sessionProposal`/`sessionCreate`, then answers `executeAction`.
    #[allow(clippy::too_many_arguments)]
    async fn wallet_serve(
        ws: &mut WalletSocket,
        keys: &Keys,
        wallet_secret: &str,
        dapp_hex: &str,
        sandbox_secret: [u8; 32],
        sandbox_public: &[u8],
        ticket: &Ticket,
        pair: bool,
        mode: WalletMode,
        actions: Arc<std::sync::atomic::AtomicUsize>,
        saw_proposal: Option<Arc<AtomicBool>>,
    ) {
        let key = derive_shared_key(wallet_secret, dapp_hex).unwrap();
        if pair {
            if matches!(mode, WalletMode::AmongStrangers) {
                let (stranger, nobodys) = (Keys::generate(), json!({}));
                wallet_publish(ws, &stranger, dapp_hex, wallet_secret, &nobodys, None).await;
            }
            if matches!(
                mode,
                WalletMode::PingThenNormal | WalletMode::AmongStrangers
            ) {
                wallet_publish(
                    ws,
                    keys,
                    dapp_hex,
                    wallet_secret,
                    &json!({
                        "type": "request",
                        "method": "__rpcPing",
                        "rpcId": "pair-ping",
                        "payload": {},
                    }),
                    None,
                )
                .await;
            }
            if matches!(mode, WalletMode::AmongStrangers) {
                let stranger = Keys::generate();
                let secret = stranger.secret_key().to_secret_hex();
                for method in ["sessionProposal", "sessionCreate"] {
                    let request = json!({
                        "type": "request",
                        "method": method,
                        "rpcId": "stranger",
                        "payload": {},
                    });
                    wallet_publish(ws, &stranger, dapp_hex, &secret, &request, None).await;
                }
            }
            let response = wallet_request(
                ws,
                keys,
                dapp_hex,
                wallet_secret,
                "sessionProposal",
                json!({}),
                "proposal-1",
            )
            .await;
            assert_eq!(
                response.get("method").and_then(Value::as_str),
                Some("sessionProposal")
            );
            let proposal = &response["payload"];
            assert_eq!(proposal["chain"], "bchtest");
            assert_eq!(proposal["dapp"]["name"], "P2Poolv2");
            assert_eq!(proposal["dapp"]["icon"], ICON_URL);
            let action = &proposal["template"]["actions"]["signTicket"];
            assert_eq!(
                proposal["template"]["scripts"]["ticketText"]["script"],
                "$(<message>)"
            );
            assert_eq!(
                action["instructions"][0]["payload"]["signature"],
                "<key.schnorr_data_signature.ticketText>"
            );
            if let Some(flag) = &saw_proposal {
                flag.store(true, Ordering::Relaxed);
            }
            let response = wallet_request(
                ws,
                keys,
                dapp_hex,
                wallet_secret,
                "sessionCreate",
                json!({"allowedTokens": []}),
                "create-1",
            )
            .await;
            assert_eq!(
                response.get("method").and_then(Value::as_str),
                Some("sessionCreate")
            );
            assert_eq!(response["payload"], json!({}));
        }
        loop {
            let event = read_wallet_event(ws).await;
            let Some(content) = event.get("content").and_then(Value::as_str) else {
                continue;
            };
            let Ok(envelope) = open_envelope(&key, content) else {
                continue;
            };
            if envelope.get("type").and_then(Value::as_str) != Some("request") {
                continue;
            }
            if envelope.get("method").and_then(Value::as_str) == Some("__rpcPing") {
                let rpc = envelope["rpcId"].as_str().unwrap();
                wallet_publish(
                    ws,
                    keys,
                    dapp_hex,
                    wallet_secret,
                    &json!({
                        "type": "response",
                        "method": "__rpcPing",
                        "rpcId": rpc,
                        "payload": {},
                    }),
                    None,
                )
                .await;
                continue;
            }
            assert_eq!(
                envelope.get("method").and_then(Value::as_str),
                Some("executeAction")
            );
            let rpc = envelope["rpcId"].as_str().unwrap().to_string();
            assert_eq!(envelope["payload"]["action"], "signTicket");
            let message = ext_to_bytes(&envelope["payload"]["params"]["message"]).unwrap();
            assert_eq!(message, ticket.line.as_bytes());
            actions.fetch_add(1, Ordering::Relaxed);
            if matches!(mode, WalletMode::PingThenNormal) {
                wallet_publish(
                    ws,
                    keys,
                    dapp_hex,
                    wallet_secret,
                    &json!({
                        "type": "request",
                        "method": "__rpcPing",
                        "rpcId": "action-ping",
                        "payload": {},
                    }),
                    None,
                )
                .await;
            }
            if matches!(mode, WalletMode::Cancel) {
                wallet_publish(
                    ws,
                    keys,
                    dapp_hex,
                    wallet_secret,
                    &json!({
                        "type": "notification",
                        "method": "__rpcCancel",
                        "payload": {"requestId": rpc},
                    }),
                    None,
                )
                .await;
                return;
            }
            match mode {
                WalletMode::Normal | WalletMode::PingThenNormal | WalletMode::AmongStrangers => {
                    let digest = sha256::Hash::hash(&message).to_byte_array();
                    let signature =
                        p2poolv2_lib::shares::bch_schnorr::sign(&sandbox_secret, &digest).unwrap();
                    wallet_publish(
                        ws,
                        keys,
                        dapp_hex,
                        wallet_secret,
                        &json!({
                            "type": "response",
                            "method": "executeAction",
                            "rpcId": rpc,
                            "payload": {
                                "data": {
                                    "publicKey": ext_bytes(sandbox_public),
                                    "signature": ext_bytes(&signature),
                                },
                                "transactions": [],
                                "utxos": {"consumed": [], "emitted": []},
                                "balanceChanges": {},
                            },
                        }),
                        None,
                    )
                    .await;
                }
                WalletMode::BadSignature => {
                    let digest = sha256::Hash::hash(&message).to_byte_array();
                    let mut signature =
                        p2poolv2_lib::shares::bch_schnorr::sign(&sandbox_secret, &digest).unwrap();
                    signature[0] ^= 0xff;
                    wallet_publish(
                        ws,
                        keys,
                        dapp_hex,
                        wallet_secret,
                        &json!({
                            "type": "response",
                            "method": "executeAction",
                            "rpcId": rpc,
                            "payload": {
                                "data": {
                                    "publicKey": ext_bytes(sandbox_public),
                                    "signature": ext_bytes(&signature),
                                },
                            },
                        }),
                        None,
                    )
                    .await;
                }
                WalletMode::Cancel => unreachable!("handled above"),
                WalletMode::SessionDelete => {
                    wallet_publish(
                        ws,
                        keys,
                        dapp_hex,
                        wallet_secret,
                        &json!({
                            "type": "notification",
                            "method": "sessionDelete",
                            "payload": {},
                        }),
                        None,
                    )
                    .await;
                    return;
                }
                WalletMode::Refuse(reason) => {
                    wallet_publish(
                        ws,
                        keys,
                        dapp_hex,
                        wallet_secret,
                        &json!({
                            "type": "response",
                            "method": "__rpcError",
                            "rpcId": rpc,
                            "payload": {"message": reason},
                        }),
                        None,
                    )
                    .await;
                }
            }
            return;
        }
    }

    async fn test_relay(listener: tokio::net::TcpListener) {
        test_relay_seeded(listener, Vec::new()).await
    }

    /// A relay that replays stored wallet events to the dapp on REQ without
    /// applying the filter's `since`, so the client's own stale-event guard
    /// is what is tested.
    async fn test_relay_seeded(listener: tokio::net::TcpListener, seeds: Vec<Value>) {
        let (dapp_tcp, _) = listener.accept().await.expect("dapp socket");
        let mut dapp = tokio_tungstenite::accept_async(dapp_tcp)
            .await
            .expect("dapp handshake");
        let (wallet_tcp, _) = listener.accept().await.expect("wallet socket");
        let mut wallet = tokio_tungstenite::accept_async(wallet_tcp)
            .await
            .expect("wallet handshake");
        let mut stored = seeds;
        let mut dapp_sub: Option<String> = None;
        let mut dapp_filter_p: Option<String> = None;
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
                    let Ok(message) = serde_json::from_str::<Value>(&text) else { continue };
                    match message.get(0).and_then(Value::as_str) {
                        Some("REQ") => {
                            let sub = message.get(1).and_then(Value::as_str).unwrap_or("").to_string();
                            dapp_sub = Some(sub.clone());
                            dapp_filter_p = message.get(2)
                                .and_then(|filter| filter.get("#p"))
                                .and_then(Value::as_array)
                                .and_then(|topics| topics.first())
                                .and_then(Value::as_str)
                                .map(str::to_string);
                            for event in &stored {
                                let recipient = event.get("tags").and_then(Value::as_array).and_then(|tags| {
                                    tags.iter().find_map(|tag| {
                                        let parts = tag.as_array()?;
                                        if parts.first()?.as_str()? != "p" {
                                            return None;
                                        }
                                        parts.get(1)?.as_str().map(str::to_string)
                                    })
                                });
                                if recipient.as_deref() == dapp_filter_p.as_deref() {
                                    let _ = dapp.send(WsMessage::Text(json!(["EVENT", sub, event]).to_string().into())).await;
                                }
                            }
                            let _ = dapp.send(WsMessage::Text(json!(["EOSE", sub]).to_string().into())).await;
                        }
                        Some("EVENT") => {
                            let Some(event) = message.get(1).cloned() else { continue };
                            let id = event.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                            let _ = dapp.send(WsMessage::Text(json!(["OK", id, true, ""]).to_string().into())).await;
                            if wallet_open {
                                let _ = wallet.send(WsMessage::Text(json!(["EVENT", "wallet", event]).to_string().into())).await;
                            }
                        }
                        _ => {}
                    }
                }
                frame = wallet.next(), if wallet_open => {
                    let Some(Ok(WsMessage::Text(text))) = frame else {
                        if frame.is_none() || matches!(frame, Some(Err(_))) || matches!(frame, Some(Ok(WsMessage::Close(_)))) {
                            wallet_open = false;
                        }
                        continue;
                    };
                    let Ok(message) = serde_json::from_str::<Value>(&text) else { continue };
                    match message.get(0).and_then(Value::as_str) {
                        Some("EVENT") => {
                            let Some(event) = message.get(1).cloned() else { continue };
                            let id = event.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                            stored.push(event.clone());
                            let _ = wallet.send(WsMessage::Text(json!(["OK", id, true, ""]).to_string().into())).await;
                            let recipient = event.get("tags").and_then(Value::as_array).and_then(|tags| {
                                tags.iter().find_map(|tag| {
                                    let parts = tag.as_array()?;
                                    if parts.first()?.as_str()? != "p" {
                                        return None;
                                    }
                                    parts.get(1)?.as_str().map(str::to_string)
                                })
                            });
                            if let (Some(sub), Some(filter_p)) = (&dapp_sub, &dapp_filter_p)
                                && recipient.as_deref() == Some(filter_p.as_str())
                            {
                                let _ = dapp.send(WsMessage::Text(json!(["EVENT", sub, event]).to_string().into())).await;
                            }
                        }
                        Some("REQ") => {
                            let sub = message.get(1).and_then(Value::as_str).unwrap_or("").to_string();
                            let _ = wallet.send(WsMessage::Text(json!(["EOSE", sub]).to_string().into())).await;
                        }
                        _ => {}
                    }
                }
                else => break,
            }
        }
    }

    #[test]
    fn shared_key_matches_cashconnect_js() {
        // Computed with @cashconnect-js/core 1.0.0-alpha.31's
        // PrivateKey.deriveSharedKey for secret 0x11*32 and peer 0x22*32.
        let shared = derive_shared_key(
            &hex::encode([0x11u8; 32]),
            "466d7fcae563e5cb09a0d1870bb580344804617879a14949cf22285f1bae3f27",
        )
        .unwrap();
        assert_eq!(
            hex::encode(shared),
            "fd264454c8f37c9c4b000f0672399b9c76011de71f489fd8a043e25e558226f9"
        );
        let reverse = derive_shared_key(
            &hex::encode([0x22u8; 32]),
            "4f355bdcb7cc0af728ef3cceb9615d90684bb5b2ca5f859ab0f0b704075871aa",
        )
        .unwrap();
        assert_eq!(shared, reverse);
    }

    #[test]
    fn invite_uri_matches_cashconnect_js() {
        let pubkey = "ab".repeat(32);
        assert_eq!(
            invite_uri(&pubkey, RELAY_URL),
            format!("bch-cc-v1:{pubkey}?relay=wss%3A%2F%2Fnostr.infra.cash")
        );
    }

    #[test]
    fn envelopes_round_trip_with_extended_json_bytes() {
        let key = random_bytes::<32>();
        let envelope = json!({
            "type": "request",
            "method": "executeAction",
            "rpcId": "abc",
            "payload": {"params": {"message": ext_bytes(b"hello world")}},
        });
        let sealed = seal_envelope(&key, &envelope).unwrap();
        let opened = open_envelope(&key, &sealed).unwrap();
        assert_eq!(opened, envelope);
        assert_eq!(
            ext_to_bytes(&opened["payload"]["params"]["message"]).unwrap(),
            b"hello world"
        );
        assert!(open_envelope(&random_bytes::<32>(), &sealed).is_err());
    }

    #[test]
    fn verifies_a_libauth_template_signature_vector() {
        // Produced by @cashconnect-js/core 1.0.0-alpha.31's TemplateInstance
        // with this module's template and sandbox key 0x77*32.
        let line = "P2Pool chipnet: my shares vouch for 2222222222222222222222222222222222222222222222222222222222222222 until block 123456";
        let public =
            hex::decode("037962d45b38e8bcf82fa8efa8432a01f20c9a53e24c7d3f11df197cb8e70926da")
                .unwrap();
        let signature = hex::decode(
            "548c53914688544bc46b8c4b8e1a6783d770621e594c633112e28017dd04bc877b3cfe1c71c88e49147687dc090628409bd0b7034ffc969e9c0b8a1e7ba216f0",
        )
        .unwrap();
        let digest = sha256::Hash::hash(line.as_bytes()).to_byte_array();
        assert_eq!(
            p2poolv2_lib::shares::bch_schnorr::sign(&[0x77u8; 32], &digest).unwrap(),
            signature.as_slice()
        );
        let hash = verify_proof(line, &public, &signature).unwrap();
        assert_eq!(hash, hash160::Hash::hash(&public).to_byte_array());
        assert!(verify_proof("another line", &public, &signature).is_err());
        assert!(verify_proof(line, &public, &signature[..63]).is_err());
    }

    #[test]
    fn template_carries_the_ticket_action() {
        let template = template();
        let action = &template["actions"]["signTicket"];
        assert_eq!(action["params"]["message"]["type"], "string");
        assert_eq!(template["scripts"]["ticketText"]["script"], "$(<message>)");
        assert_eq!(
            action["instructions"][0]["payload"]["publicKey"],
            "<key.public_key>"
        );
    }

    #[tokio::test]
    async fn pairs_saves_a_session_and_reports_the_sandbox_key_limit() {
        let ticket = ticket();
        let (sandbox_secret, sandbox_public) = sandbox_key();
        let pool = FakePool {
            key: ticket.hash,
            txid: ticket.txid,
            submitted: Mutex::new(None),
        };
        let wallet_keys = Keys::generate();
        let wallet_secret = wallet_keys.secret_key().to_secret_hex();
        let wallet_hex = wallet_keys.public_key().to_hex();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let relay = tokio::spawn(test_relay(listener));
        let dapp_secret = Keys::generate().secret_key().to_secret_hex();
        let dapp_hex = Keys::parse(&dapp_secret).unwrap().public_key().to_hex();
        let dapp_hex_for_wallet = dapp_hex.clone();
        let line = ticket.line.clone();
        let ticket_for_wallet = Ticket {
            hash: ticket.hash,
            address: ticket.address.clone(),
            line: ticket.line.clone(),
            until: ticket.until,
            txid: ticket.txid,
        };
        let actions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let actions_for_wallet = actions.clone();
        let saw_proposal = Arc::new(AtomicBool::new(false));
        let saw_proposal_for_wallet = saw_proposal.clone();
        let sandbox_public_for_first_wallet = sandbox_public.clone();
        let ticket_for_first_wallet = ticket_for_wallet.clone();
        let wallet = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let (mut ws, _) = connect_async(format!("ws://{addr}")).await.unwrap();
            wallet_serve(
                &mut ws,
                &wallet_keys,
                &wallet_secret,
                &dapp_hex_for_wallet,
                sandbox_secret,
                &sandbox_public_for_first_wallet,
                &ticket_for_first_wallet,
                true,
                WalletMode::Normal,
                actions_for_wallet,
                Some(saw_proposal_for_wallet),
            )
            .await;
        });
        let sessions = Sessions::default();
        let error = run_session_on(
            &job(),
            &dapp_secret,
            None,
            &line,
            finish(&ticket),
            &pool,
            &sessions,
            true,
            &relay_at(addr),
        )
        .await
        .unwrap_err();
        wallet.await.unwrap();
        relay.abort();
        assert_eq!(error, SHARE_KEY_BLOCKER);
        assert!(saw_proposal.load(Ordering::Relaxed));
        assert_eq!(actions.load(Ordering::Relaxed), 1);
        let saved = sessions.saved().await.expect("session saved");
        assert_eq!(saved.wallet, wallet_hex);
        assert!(pool.submitted.lock().await.is_none());

        // A second operator ticket reuses the saved session without pairing.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let relay = tokio::spawn(test_relay(listener));
        let wallet_keys = Keys::generate();
        let wallet_secret = wallet_keys.secret_key().to_secret_hex();
        let wallet_hex = wallet_keys.public_key().to_hex();
        let save = SavedSession::new(&dapp_secret, wallet_hex.clone(), vec![]);
        sessions.forget(&saved).await;
        sessions.keep(&save).await;
        let dapp_hex_for_wallet = dapp_hex.clone();
        let actions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let actions_for_wallet = actions.clone();
        let sandbox_public_for_wallet = sandbox_public.clone();
        let ticket_for_second_wallet = ticket_for_wallet.clone();
        let wallet = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let (mut ws, _) = connect_async(format!("ws://{addr}")).await.unwrap();
            wallet_serve(
                &mut ws,
                &wallet_keys,
                &wallet_secret,
                &dapp_hex_for_wallet,
                sandbox_secret,
                &sandbox_public_for_wallet,
                &ticket_for_second_wallet,
                false,
                WalletMode::Normal,
                actions_for_wallet,
                None,
            )
            .await;
        });
        let error = run_session_on(
            &job(),
            &dapp_secret,
            Some(save),
            &line,
            finish(&ticket),
            &pool,
            &sessions,
            true,
            &relay_at(addr),
        )
        .await
        .unwrap_err();
        wallet.await.unwrap();
        relay.abort();
        assert_eq!(error, SHARE_KEY_BLOCKER);
        assert_eq!(actions.load(Ordering::Relaxed), 1);
        assert_eq!(sessions.saved().await.unwrap().wallet, wallet_hex);
    }

    async fn run_against_wallet(
        mode: WalletMode,
        saved: bool,
        clear_on_gone: bool,
    ) -> (Result<JobStatus, String>, Sessions, usize) {
        let ticket = ticket();
        let (sandbox_secret, sandbox_public) = sandbox_key();
        let pool = FakePool {
            key: ticket.hash,
            txid: ticket.txid,
            submitted: Mutex::new(None),
        };
        let wallet_keys = Keys::generate();
        let wallet_secret = wallet_keys.secret_key().to_secret_hex();
        let wallet_hex = wallet_keys.public_key().to_hex();
        let dapp_secret = Keys::generate().secret_key().to_secret_hex();
        let dapp_hex = Keys::parse(&dapp_secret).unwrap().public_key().to_hex();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let relay = tokio::spawn(test_relay(listener));
        let ticket_for_wallet = Ticket {
            hash: ticket.hash,
            address: ticket.address.clone(),
            line: ticket.line.clone(),
            until: ticket.until,
            txid: ticket.txid,
        };
        let actions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let actions_for_wallet = actions.clone();
        let dapp_hex_for_wallet = dapp_hex.clone();
        let wallet = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let (mut ws, _) = connect_async(format!("ws://{addr}")).await.unwrap();
            wallet_serve(
                &mut ws,
                &wallet_keys,
                &wallet_secret,
                &dapp_hex_for_wallet,
                sandbox_secret,
                &sandbox_public,
                &ticket_for_wallet,
                !saved,
                mode,
                actions_for_wallet,
                None,
            )
            .await;
        });
        let sessions = Sessions::default();
        let saved_session = if saved {
            let save = SavedSession::new(&dapp_secret, wallet_hex, vec![]);
            sessions.keep(&save).await;
            Some(save)
        } else {
            None
        };
        let result = run_session_on(
            &job(),
            &dapp_secret,
            saved_session,
            &ticket.line,
            finish(&ticket),
            &pool,
            &sessions,
            true,
            &relay_at(addr),
        )
        .await;
        wallet.await.unwrap();
        relay.abort();
        if clear_on_gone {
            assert!(sessions.saved().await.is_none());
        }
        (result, sessions, actions.load(Ordering::Relaxed))
    }

    #[tokio::test]
    async fn rejects_a_bad_template_signature_and_clears_the_session() {
        let (result, sessions, actions) =
            run_against_wallet(WalletMode::BadSignature, true, false).await;
        let error = result.unwrap_err();
        assert!(error.contains("did not verify"), "{error}");
        assert_eq!(actions, 1);
        assert!(sessions.saved().await.is_none());
    }

    #[tokio::test]
    async fn clears_a_saved_session_on_session_delete() {
        let (result, _sessions, actions) =
            run_against_wallet(WalletMode::SessionDelete, true, true).await;
        let error = result.unwrap_err();
        assert!(error.contains("disconnected the session"), "{error}");
        assert_eq!(actions, 1);
    }

    #[tokio::test]
    async fn reports_a_wallet_refusal_and_keeps_the_session() {
        let (result, sessions, actions) =
            run_against_wallet(WalletMode::Refuse("User rejected"), true, false).await;
        let error = result.unwrap_err();
        assert!(error.contains("User rejected"), "{error}");
        assert_eq!(actions, 1);
        assert!(sessions.saved().await.is_some());
    }

    /// The first message of a wallet shows everybody at the relay which key the
    /// link names, and the link holds no secret.
    #[tokio::test]
    async fn a_stranger_cannot_take_the_pairing() {
        let paired = run_against_wallet(WalletMode::AmongStrangers, false, false);
        let (result, sessions, actions) = tokio::time::timeout(Duration::from_secs(5), paired)
            .await
            .expect("the wallet gets no answer");
        assert_eq!(result.unwrap_err(), SHARE_KEY_BLOCKER);
        assert_eq!(actions, 1);
        assert!(sessions.saved().await.is_some());
    }

    /// The first message takes it, whatever it says. Its user may have declined,
    /// and the wallet does not tell.
    #[tokio::test]
    async fn the_page_says_that_a_link_is_used_up() {
        let job = job();
        let ticket = ticket();
        let wallet = Keys::generate();
        let wallet_secret = wallet.secret_key().to_secret_hex();
        let secret = Keys::generate().secret_key().to_secret_hex();
        let dapp = Keys::parse(&secret).unwrap().public_key().to_hex();
        let pool = FakePool {
            key: ticket.hash,
            txid: ticket.txid,
            submitted: Mutex::new(None),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let relay = tokio::spawn(test_relay(listener));
        let (sessions, address) = (Sessions::default(), relay_at(addr));
        let shown = job.clone();
        let asks = async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let (mut ws, _) = connect_async(format!("ws://{addr}")).await.unwrap();
            let method = "__rpcPing";
            wallet_request(
                &mut ws,
                &wallet,
                &dapp,
                &wallet_secret,
                method,
                json!({}),
                "1",
            )
            .await;
            while !matches!(shown.lock().await.status(), JobStatus::Asked) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        let pairs = run_session_on(
            &job,
            &secret,
            None,
            &ticket.line,
            finish(&ticket),
            &pool,
            &sessions,
            true,
            &address,
        );
        let asked = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                () = asks => {}
                _ = pairs => panic!("the session has ended"),
            }
        });
        asked.await.expect("the page goes on showing the link");
        relay.abort();
    }

    /// Pair a wallet that answers as `mode` says, and see whether it `hears`
    /// that the connection is over. An operator's may be kept in `sessions`.
    async fn check_the_end(
        mode: WalletMode,
        is_operators: bool,
        sessions: &Sessions,
        hears: bool,
        why: &str,
    ) {
        let ticket = ticket();
        let (sandbox_secret, sandbox_public) = sandbox_key();
        let pool = FakePool {
            key: ticket.hash,
            txid: ticket.txid,
            submitted: Mutex::new(None),
        };
        let wallet_keys = Keys::generate();
        let wallet_secret = wallet_keys.secret_key().to_secret_hex();
        let dapp_secret = Keys::generate().secret_key().to_secret_hex();
        let dapp_hex = Keys::parse(&dapp_secret).unwrap().public_key().to_hex();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let relay = tokio::spawn(test_relay(listener));
        let signed = ticket.clone();
        let wallet = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let (mut ws, _) = connect_async(format!("ws://{addr}")).await.unwrap();
            wallet_serve(
                &mut ws,
                &wallet_keys,
                &wallet_secret,
                &dapp_hex,
                sandbox_secret,
                &sandbox_public,
                &signed,
                true,
                mode,
                Arc::default(),
                None,
            )
            .await;
            let key = derive_shared_key(&wallet_secret, &dapp_hex).unwrap();
            let next = read_wallet_event(&mut ws);
            let wait = Duration::from_millis(if hears { 5_000 } else { 300 });
            tokio::time::timeout(wait, next).await.is_ok_and(|event| {
                let envelope = open_envelope(&key, event["content"].as_str().unwrap()).unwrap();
                assert_eq!(envelope["type"], "notification");
                assert_eq!(envelope["method"], "sessionDelete");
                true
            })
        });
        let ended = run_session_on(
            &job(),
            &dapp_secret,
            None,
            &ticket.line,
            finish(&ticket),
            &pool,
            sessions,
            is_operators,
            &relay_at(addr),
        )
        .await;
        assert!(ended.is_err());
        assert_eq!(wallet.await.unwrap(), hears, "{why}");
        relay.abort();
    }

    /// It would go on showing this node as connected.
    #[tokio::test]
    async fn a_wallet_hears_when_its_connection_is_over() {
        let (visitors, operators) = (false, true);
        let refuses = WalletMode::Refuse("User rejected");
        let cases = [
            (WalletMode::Normal, visitors, true, "it is for one ticket"),
            (refuses, visitors, true, "it is for one ticket"),
            (WalletMode::Normal, operators, false, "it is kept"),
            (refuses, operators, false, "it is kept"),
            (WalletMode::BadSignature, operators, true, "it is unfit"),
            (WalletMode::SessionDelete, visitors, false, "it knows"),
        ];
        for (mode, is_operators, hears, why) in cases {
            check_the_end(mode, is_operators, &Sessions::default(), hears, why).await;
        }
    }

    /// Two tickets of an operator can pair two wallets at the same time.
    #[tokio::test]
    async fn one_wallet_is_kept_and_the_other_hears_of_the_end() {
        let sessions = Sessions::default();
        sessions.keep_for_test().await;
        let first = sessions.saved().await.unwrap();
        check_the_end(WalletMode::Normal, true, &sessions, true, "another is kept").await;
        assert!(Arc::ptr_eq(&sessions.saved().await.unwrap(), &first));
    }

    type NodeSocket = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

    /// Be the relay: take the node's request to a wallet, and send `first`
    /// before the receipt.
    async fn take_request(listener: tokio::net::TcpListener, first: &[Value]) -> NodeSocket {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
        let _subscription = ws.next().await.unwrap().unwrap();
        let request = ws.next().await.unwrap().unwrap();
        let request: Value = serde_json::from_str(request.to_text().unwrap()).unwrap();
        for event in first {
            let message = json!(["EVENT", "wallet", event]).to_string();
            ws.send(WsMessage::Text(message.into())).await.unwrap();
        }
        let receipt = json!(["OK", request[1]["id"], true, ""]).to_string();
        ws.send(WsMessage::Text(receipt.into())).await.unwrap();
        ws
    }

    /// Say nothing for a wallet until the node gives up. Returns what the node
    /// sends then, if anything.
    async fn told_after_silence(ws: &mut NodeSocket) -> Option<String> {
        tokio::time::sleep(Duration::from_millis(200)).await;
        tokio::time::pause();
        tokio::time::advance(SIGNING_WAIT).await;
        tokio::time::resume();
        let told = ws.next().await?.ok()?;
        Some(told.to_text().ok()?.to_string())
    }

    fn pairing(node: &Keys, wallet: &Keys) -> Arc<SavedSession> {
        let secret = node.secret_key().to_secret_hex();
        SavedSession::new(&secret, wallet.public_key().to_hex(), vec![])
    }

    /// A pairing with a wallet that is not there.
    fn some_pairing() -> Arc<SavedSession> {
        pairing(&Keys::generate(), &Keys::generate())
    }

    /// The first ticket had dropped its wallet, and the next one has paired
    /// another since.
    #[tokio::test]
    async fn an_older_ticket_leaves_a_newer_wallet_alone() {
        let ticket = ticket();
        let pool = FakePool {
            key: ticket.hash,
            txid: ticket.txid,
            submitted: Mutex::new(None),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let relay = tokio::spawn(async move {
            let mut ws = take_request(listener, &[]).await;
            told_after_silence(&mut ws).await
        });
        let older = some_pairing();
        let (secret, wallet) = (older.node_secret.clone(), older.wallet.clone());
        let sessions = Sessions::default();
        sessions.keep_for_test().await;
        let newer = sessions.saved().await.unwrap();
        let ended = run_session_on(
            &job(),
            &secret,
            Some(older),
            &ticket.line,
            finish(&ticket),
            &pool,
            &sessions,
            true,
            &relay_at(addr),
        )
        .await;
        assert!(ended.is_err());
        let told = relay.await.unwrap().unwrap();
        assert!(told.contains(&wallet) && !told.contains(&newer.wallet));
        assert!(Arc::ptr_eq(&sessions.saved().await.unwrap(), &newer));
    }

    /// The wallet would drop the request of the other ticket.
    #[tokio::test]
    async fn a_wallet_hears_of_the_end_from_the_last_ticket_that_uses_it() {
        let ticket = ticket();
        let pool = FakePool {
            key: ticket.hash,
            txid: ticket.txid,
            submitted: Mutex::new(None),
        };
        let sessions = Sessions::default();
        sessions.keep_for_test().await;
        let first = sessions.saved().await.unwrap();
        let secret = first.node_secret.clone();
        let second = first.clone();
        for (session, hears) in [(first, false), (second, true)] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let relay = tokio::spawn(async move {
                let mut ws = take_request(listener, &[]).await;
                told_after_silence(&mut ws).await
            });
            let ended = run_session_on(
                &job(),
                &secret,
                Some(session),
                &ticket.line,
                finish(&ticket),
                &pool,
                &sessions,
                true,
                &relay_at(addr),
            )
            .await;
            assert!(ended.is_err());
            assert!(sessions.saved().await.is_none());
            assert_eq!(relay.await.unwrap().is_some(), hears);
        }
    }

    #[tokio::test]
    async fn a_relay_that_sends_without_end_does_not_fill_the_memory() {
        let wallet = Keys::generate();
        let secret = wallet.secret_key().to_secret_hex();
        let keys = Keys::generate();
        let dapp = keys.public_key().to_hex();
        let (start, most) = (unix_now(), UNREAD_MESSAGES as u64);
        let events: Vec<Value> = (start..start + most + 4)
            .map(|at| build_wallet_event(&wallet, &dapp, &secret, &json!({}), at, None))
            .collect();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = relay_at(listener.local_addr().unwrap());
        let sends = tokio::spawn(async move { take_request(listener, &events).await });
        let mut relay = Relay::connect(&address, &dapp, None).await.unwrap();
        let peer = wallet.public_key().to_hex();
        let published = relay.publish(&keys, &peer, "request".to_string(), None);
        assert_eq!(published.await, Ok(()));
        sends.await.unwrap();
        assert_eq!(relay.pending.len(), UNREAD_MESSAGES);
    }

    /// A wallet that does not answer may have lost the session. When the relay
    /// goes away, it is as good as before.
    #[tokio::test]
    async fn a_silent_wallets_session_is_dropped() {
        let ticket = ticket();
        let pool = FakePool {
            key: ticket.hash,
            txid: ticket.txid,
            submitted: Mutex::new(None),
        };
        for end in ["silence", "a hang-up", "a close"] {
            let is_silent = end == "silence";
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let relay = tokio::spawn(async move {
                let mut ws = take_request(listener, &[]).await;
                if is_silent {
                    told_after_silence(&mut ws).await;
                }
                if end == "a close" {
                    ws.close(None).await.unwrap();
                }
            });
            let saved = some_pairing();
            let secret = saved.node_secret.clone();
            let sessions = Sessions::default();
            sessions.keep(&saved).await;
            let ended = run_session_on(
                &job(),
                &secret,
                Some(saved),
                &ticket.line,
                finish(&ticket),
                &pool,
                &sessions,
                true,
                &relay_at(addr),
            )
            .await;
            let reason = ended.unwrap_err();
            relay.await.unwrap();
            assert_eq!(reason.contains("did not answer"), is_silent, "{reason}");
            assert_eq!(sessions.saved().await.is_none(), is_silent, "{reason}");
        }
    }

    #[test]
    fn a_saved_session_expires() {
        let now = unix_now();
        let session = SavedSession::new("", "ab".repeat(32), vec![]);
        assert!(session.is_usable(now));
        assert!(!session.is_usable(session.expires - 60));
        assert!(session.is_usable(session.expires - 61));
        assert!(!SavedSession::new("", "short".to_string(), vec![]).is_usable(now));
    }

    #[test]
    fn filters_expired_and_old_events() {
        let dapp = Keys::generate();
        let dapp_hex = dapp.public_key().to_hex();
        let other_dapp = Keys::generate().public_key().to_hex();
        let wallet = Keys::generate();
        let event = EventBuilder::new(Kind::Custom(CHANNEL_KIND), "content")
            .tag(Tag::public_key(dapp.public_key()))
            .custom_created_at(Timestamp::from(1_000))
            .finalize(&wallet)
            .unwrap();
        assert!(event_is_acceptable(&event, &dapp_hex, None, 2_000));
        assert!(event_is_acceptable(&event, &dapp_hex, Some(1_000), 2_000));
        assert!(!event_is_acceptable(&event, &dapp_hex, Some(1_001), 2_000));
        assert!(!event_is_acceptable(&event, &other_dapp, None, 2_000));

        let expired = EventBuilder::new(Kind::Custom(CHANNEL_KIND), "content")
            .tag(Tag::public_key(dapp.public_key()))
            .tag(Tag::expiration(Timestamp::from(1_500)))
            .custom_created_at(Timestamp::from(1_200))
            .finalize(&wallet)
            .unwrap();
        assert!(!event_is_acceptable(&expired, &dapp_hex, None, 1_500));
        assert!(event_is_acceptable(&expired, &dapp_hex, None, 1_499));

        let wrong_kind = EventBuilder::new(Kind::TextNote, "content")
            .tag(Tag::public_key(dapp.public_key()))
            .finalize(&wallet)
            .unwrap();
        assert!(!event_is_acceptable(&wrong_kind, &dapp_hex, None, 2_000));
    }

    #[test]
    fn rejects_an_oversized_envelope() {
        let key = random_bytes::<32>();
        let huge = json!({"value": "a".repeat(MAX_ENVELOPE_BYTES as usize + 1024)});
        let sealed = seal_envelope(&key, &huge).unwrap();
        let error = open_envelope(&key, &sealed).unwrap_err();
        assert!(error.contains("too large"), "{error}");
        let compressed = gzip(&vec![b'a'; MAX_ENVELOPE_BYTES as usize + 1024]).unwrap();
        assert!(gunzip(&compressed, MAX_ENVELOPE_BYTES).is_err());
        assert!(gunzip(&gzip(b"small").unwrap(), MAX_ENVELOPE_BYTES).is_ok());
    }

    /// Do a ticket over the `saved` pairing of `wallet`, at a relay that has
    /// `stored` messages and does not heed `since`. Returns how it ended.
    async fn ticket_over(
        sessions: &Sessions,
        saved: Arc<SavedSession>,
        wallet: &Keys,
        stored: Vec<Value>,
    ) -> String {
        let ticket = ticket();
        let (sandbox_secret, sandbox_public) = sandbox_key();
        let pool = FakePool {
            key: ticket.hash,
            txid: ticket.txid,
            submitted: Mutex::new(None),
        };
        let dapp_secret = saved.node_secret.clone();
        let dapp_hex = Keys::parse(&dapp_secret).unwrap().public_key().to_hex();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let relay = tokio::spawn(test_relay_seeded(listener, stored));
        let (keys, signed) = (wallet.clone(), ticket.clone());
        let wallet = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let (mut ws, _) = connect_async(format!("ws://{addr}")).await.unwrap();
            wallet_serve(
                &mut ws,
                &keys,
                &keys.secret_key().to_secret_hex(),
                &dapp_hex,
                sandbox_secret,
                &sandbox_public,
                &signed,
                false,
                WalletMode::Normal,
                Arc::default(),
                None,
            )
            .await;
        });
        let (job, address) = (job(), relay_at(addr));
        let ends = run_session_on(
            &job,
            &dapp_secret,
            Some(saved),
            &ticket.line,
            finish(&ticket),
            &pool,
            sessions,
            true,
            &address,
        );
        let ended = tokio::time::timeout(Duration::from_secs(5), ends).await;
        wallet.abort();
        relay.abort();
        ended
            .expect("the node does not hear the wallet")
            .unwrap_err()
    }

    /// A message to `node` by somebody with `keys`, sent at the time `at`.
    fn message_at(keys: &Keys, node: &Keys, message: &Value, at: u64) -> Value {
        let secret = keys.secret_key().to_secret_hex();
        build_wallet_event(
            keys,
            &node.public_key().to_hex(),
            &secret,
            message,
            at,
            None,
        )
    }

    /// The message of a wallet whose user has ended the connection.
    fn goodbye() -> Value {
        json!({
            "type": "notification",
            "method": "sessionDelete",
            "payload": {},
        })
    }

    #[tokio::test]
    async fn events_that_an_earlier_ticket_has_read_are_ignored() {
        let (wallet, node) = (Keys::generate(), Keys::generate());
        let old_time = unix_now() - 5;
        let read_before = message_at(&wallet, &node, &goodbye(), old_time);
        let sessions = Sessions::default();
        let saved = pairing(&node, &wallet);
        saved.last_event.store(old_time, Ordering::Relaxed);
        sessions.keep(&saved).await;
        let ended = ticket_over(&sessions, saved, &wallet, vec![read_before]).await;
        assert_eq!(ended, SHARE_KEY_BLOCKER);
        let kept = sessions.saved().await.expect("the wallet is still there");
        assert!(kept.last_event.load(Ordering::Relaxed) > old_time);
    }

    /// Everybody at the relay can read which key the node has.
    #[tokio::test]
    async fn a_stranger_does_not_make_the_node_deaf() {
        let (wallet, node) = (Keys::generate(), Keys::generate());
        let ahead = unix_now() + 600;
        let strangers = message_at(&Keys::generate(), &node, &json!({}), ahead);
        let (sessions, saved) = (Sessions::default(), pairing(&node, &wallet));
        for stored in [vec![strangers], Vec::new()] {
            let ended = ticket_over(&sessions, saved.clone(), &wallet, stored).await;
            assert_eq!(ended, SHARE_KEY_BLOCKER);
        }
    }

    /// The clock of this wallet is a minute behind. It would not be heard for a
    /// minute if a message counted that nobody can read, or one that a stranger
    /// has copied from the wallet and sent again.
    #[tokio::test]
    async fn only_what_the_wallet_says_counts_as_read() {
        let (wallet, node, stranger) = (Keys::generate(), Keys::generate(), Keys::generate());
        let (now, behind) = (unix_now(), unix_now() - 60);
        let node_hex = node.public_key().to_hex();
        let sealed_by = |sealer: &Keys, sender: &Keys| {
            let secret = sealer.secret_key().to_secret_hex();
            build_wallet_event(sender, &node_hex, &secret, &goodbye(), now, None)
        };
        let stored = vec![
            sealed_by(&wallet, &stranger),
            sealed_by(&stranger, &wallet),
            message_at(&wallet, &node, &goodbye(), behind),
        ];
        let saved = pairing(&node, &wallet);

        let ended = ticket_over(&Sessions::default(), saved.clone(), &wallet, stored).await;

        assert_eq!(ended, "The wallet disconnected the session. (6000)");
        assert_eq!(saved.last_event.load(Ordering::Relaxed), behind);
    }

    #[test]
    fn a_wallet_that_sets_its_clock_right_is_still_heard() {
        let (wallet, node) = (Keys::generate(), Keys::generate());
        let message = message_at(&wallet, &node, &json!({}), unix_now() + 600);
        let session = pairing(&node, &wallet);
        session.mark_read(&serde_json::from_value(message).unwrap());
        assert!(session.last_event.load(Ordering::Relaxed) <= unix_now());
    }

    #[tokio::test]
    async fn answers_wallet_pings_while_pairing_and_signing() {
        let (result, sessions, actions) =
            run_against_wallet(WalletMode::PingThenNormal, false, false).await;
        assert_eq!(result.unwrap_err(), SHARE_KEY_BLOCKER);
        assert_eq!(actions, 1);
        assert!(sessions.saved().await.is_some());
    }

    #[tokio::test]
    async fn reports_a_wallet_cancel_and_keeps_the_session() {
        let (result, sessions, actions) = run_against_wallet(WalletMode::Cancel, true, false).await;
        let error = result.unwrap_err();
        assert!(error.contains("cancelled"), "{error}");
        assert_eq!(actions, 1);
        assert!(sessions.saved().await.is_some());
    }

    #[tokio::test]
    async fn an_expired_session_is_not_used() {
        let sessions = Sessions::default();
        let mut expired = some_pairing();
        Arc::get_mut(&mut expired).unwrap().expires = unix_now();
        sessions.keep(&expired).await;
        assert!(sessions.saved().await.is_none());
    }

    #[test]
    fn rejects_bad_envelopes() {
        let key = random_bytes::<32>();
        assert!(open_envelope(&key, "not base64!").is_err());
        assert!(open_envelope(&key, "AAAA").is_err());
        assert!(open_envelope(&key, &"a".repeat(MAX_ENVELOPE_CONTENT + 1)).is_err());
    }
}
