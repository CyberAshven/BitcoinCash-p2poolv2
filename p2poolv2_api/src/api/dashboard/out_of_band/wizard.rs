// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! WizardConnect in Rust: a server-side dapp session that pairs with a BCH
//! wallet over the WizardConnect Nostr relay, derives the wallet's addresses
//! from its `hdwalletv1` xpubs, asks the wallet to sign the ticket line with
//! `sign_message_request`, checks the recovered key has share work, and
//! submits the transaction with the existing out-of-band service.
//!
//! The browser connects to no relay and runs no script. The node renders the
//! pairing URI and QR, and the status page reloads itself until the wallet
//! answers.

pub(crate) use super::connector::JobStatus;
use super::connector::{
    Job, Sessions as StatusSessions, WalletRelay, random_bytes, status_page_for, token, unix_now,
};
#[cfg(test)]
use super::connector::{MAX_SESSIONS, SESSION_LIFETIME, job_page, relay_at};
use super::{FORM, PAGE, Way, told};
use crate::api::dashboard::DashboardState;
use crate::api::endpoints::out_of_band::OutOfBand;
use crate::api::server::WebOptions;
use axum::Extension;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::response::Response;
use base64::Engine;
use bitcoin::Txid;
use bitcoin::bip32::{ChildNumber, Xpub};
use bitcoin::consensus::serialize;
use bitcoin::hashes::{Hash, hash160};
use bitcoin::secp256k1::Secp256k1;
use bitcoin::sign_message::{MessageSignature, signed_msg_hash};
use futures::{SinkExt, StreamExt};
use nostr::nips::nip59::{GiftWrapBuilder, UnwrappedGift};
use nostr::prelude::{
    Event, EventBuilder, FinalizeEvent, FinalizeUnsignedEvent, Keys, Kind, PublicKey, Tag,
    Timestamp, UnsignedEvent,
};
use p2poolv2_lib::address::bch_share::BchShareAddress;
use p2poolv2_lib::config::BitcoinCashNetwork;
use p2poolv2_lib::node::relay_socket::RelaySocket;
use p2poolv2_lib::out_of_band::note::{Claim, KeyHash, Purpose, SignedClaim};
use p2poolv2_lib::out_of_band::notes::{Announce, NotesHandle, Submitted};
use p2poolv2_lib::out_of_band::payload::Payload;
use p2poolv2_lib::out_of_band::service::Refused;
use p2poolv2_lib::out_of_band::voucher::{self, Voucher};
use qrcodegen::{QrCode, QrCodeEcc};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tracing::debug;

/// The WizardConnect relay named by the default `wiz://` URI.
pub(crate) const RELAY_URL: &str = "wss://relay.riften.net:443";

/// The protocol selected with an `hdwalletv1` wallet.
const PROTOCOL: &str = "hdwalletv1";

/// How many addresses to derive on each chain-level xpub to look for share
/// work. WizardConnect's `hdwalletv1` sends the receive/change chain xpub
/// (`m/44'/145'/0'/0` and `/1`), so each normal child index is an address.
const ADDRESSES_PER_PATH: u32 = 100;

/// How long a pairing or signing request may wait for the wallet.
const PAIRING_WAIT: Duration = Duration::from_secs(10 * 60);
const SIGNING_WAIT: Duration = Duration::from_secs(5 * 60);

/// The most xpub paths to read from one wallet handshake.
const MAX_PATHS: usize = 16;

/// How often to ping the wallet while waiting for it.
const PING_INTERVAL: Duration = Duration::from_secs(20);

/// How far behind the node's clock a wallet's envelope `time` may be. The
/// pairing key is fresh for every session, so the cutoff only needs to drop
/// stale messages from the same session, and must tolerate clock skew.
const CLOCK_SKEW: u64 = 10 * 60;

/// What the wallet's signature is for and what to do with it.
#[derive(Debug, Clone)]
pub(super) enum Finish {
    /// An operator's fast or private ticket.
    Claim {
        claim: Claim,
        purpose: Purpose,
        network: BitcoinCashNetwork,
        genesis: bitcoin::BlockHash,
        raw: Vec<Vec<u8>>,
    },
    /// A public page visitor's voucher.
    Voucher {
        id: Txid,
        until: u32,
        network: BitcoinCashNetwork,
        raw: Vec<Vec<u8>>,
    },
}

impl Finish {
    pub(super) fn network(&self) -> BitcoinCashNetwork {
        match self {
            Self::Claim { network, .. } | Self::Voucher { network, .. } => *network,
        }
    }
}

/// What a wallet pairs with: the relay key this node has for the session, and
/// the secret the wallet sends back to show that it saw the page's code. The
/// code shows the secret, so it tells nothing about the key.
#[derive(Debug, Clone)]
struct Credentials {
    keys: Keys,
    secret: [u8; 8],
}

impl Credentials {
    fn random() -> Self {
        Self {
            keys: Keys::generate(),
            secret: random_bytes(),
        }
    }

    /// The link a wallet opens to pair.
    fn uri(&self) -> String {
        format!(
            "wiz://?p={}&s={}",
            bech32_padded(self.keys.public_key().as_bytes()),
            bech32_padded(&self.secret)
        )
    }
}

/// A WizardConnect pairing kept in memory so the next ticket does not need a
/// QR code.
#[derive(Debug, Clone)]
struct SavedPairing {
    credentials: Credentials,
    wallet: String,
    wallet_name: String,
    paths: Vec<(String, String)>,
}

/// The status sessions and optional paired wallet for this node's
/// WizardConnect connector.
#[derive(Clone, Default)]
pub(crate) struct Sessions {
    jobs: StatusSessions,
    paired: Arc<Mutex<Option<SavedPairing>>>,
}

impl Sessions {
    fn jobs(&self) -> &StatusSessions {
        &self.jobs
    }

    async fn saved(&self) -> Option<SavedPairing> {
        self.paired.lock().await.clone()
    }

    async fn save(&self, pairing: SavedPairing) {
        *self.paired.lock().await = Some(pairing);
    }

    async fn clear(&self) {
        *self.paired.lock().await = None;
    }

    pub(super) async fn add(&self, token: String, job: Arc<Mutex<Job>>) -> bool {
        self.jobs.add(token, job).await
    }

    #[cfg(test)]
    pub(crate) async fn get(&self, token: &str) -> Option<Job> {
        self.jobs.get(token).await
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

/// Start an operator's WizardConnect session for `way` (`fast` or `private`).
/// Returns the session token.
pub(crate) async fn start_operator(
    out_of_band: &OutOfBand,
    transactions: &str,
    way: &str,
    network: BitcoinCashNetwork,
) -> Result<String, String> {
    let (line, finish) = prepare_operator(out_of_band, transactions, way, network).await?;
    spawn_session(out_of_band, token(), line, finish, FORM, true).await
}

/// What a connector needs to ask the wallet to sign an operator's ticket.
pub(super) async fn prepare_operator(
    out_of_band: &OutOfBand,
    transactions: &str,
    way: &str,
    network: BitcoinCashNetwork,
) -> Result<(String, Finish), String> {
    let way = match way {
        "fast" => Way::Fast,
        "private" => Way::Private,
        _ => return Err("Choose Fast or Private to sign with a wallet.".to_string()),
    };
    let payload = parse_payload(transactions)?;
    let status = out_of_band
        .notes
        .status()
        .await
        .ok_or_else(|| "The out-of-band service has stopped.".to_string())?;
    if !status.work_counted {
        return Err(
            "This node is still counting the shares of the last week. Try again in a few minutes."
                .to_string(),
        );
    }
    if status.next_height == 0 {
        return Err("This node has no template yet, so it cannot show a line to sign.".to_string());
    }
    if way == Way::Private && !status.relayers.iter().any(|relayer| relayer.swaps) {
        return Err(
            "No miner connected to this node announces private sends right now. Try again later, or use Fast."
                .to_string(),
        );
    }
    let quote = out_of_band
        .service
        .quote(payload.clone())
        .await
        .map_err(|error| error.to_string())?;
    let commit = super::commit_at(&payload, status.next_height);
    let claim = Claim {
        id: payload.id(),
        fee: quote.fee,
        size: u32::try_from(quote.size).unwrap_or(u32::MAX),
        expiry: commit.expiry,
    };
    let purpose = match way {
        Way::Fast => Purpose::Note,
        Way::Private => Purpose::Swap,
        _ => return Err("Only Fast and Private use a wallet ticket.".to_string()),
    };
    let genesis = out_of_band.notes.genesis();
    let line = voucher::ticket_text(network, genesis, purpose, &claim);
    let raw = raw(&payload);
    let finish = Finish::Claim {
        claim,
        purpose,
        network,
        genesis,
        raw,
    };
    Ok((line, finish))
}

/// Start a public-page visitor's WizardConnect session for the transaction
/// text. Returns the session token.
pub(crate) async fn start_visitor(
    out_of_band: &OutOfBand,
    transactions: &str,
    network: BitcoinCashNetwork,
) -> Result<String, String> {
    let (line, finish) = prepare_visitor(out_of_band, transactions, network).await?;
    spawn_session(out_of_band, token(), line, finish, PAGE, false).await
}

/// Start a visitor's session for a line of its own, for tests of the session
/// setup.
#[cfg(test)]
pub(crate) async fn start_visitor_for_test(
    out_of_band: &OutOfBand,
    network: BitcoinCashNetwork,
) -> Result<String, String> {
    let finish = Finish::Voucher {
        id: Txid::from_byte_array([0x22; 32]),
        until: 123_456,
        network,
        raw: vec![vec![0xaa]],
    };
    let line = "P2Pool chipnet: test".to_string();
    spawn_session(out_of_band, token(), line, finish, PAGE, false).await
}

/// What a connector needs to ask the wallet to sign a visitor's voucher line.
pub(super) async fn prepare_visitor(
    out_of_band: &OutOfBand,
    transactions: &str,
    network: BitcoinCashNetwork,
) -> Result<(String, Finish), String> {
    let payload = parse_payload(transactions)?;
    let status = out_of_band
        .notes
        .status()
        .await
        .ok_or_else(|| "The out-of-band service has stopped.".to_string())?;
    if !status.work_counted {
        return Err(
            "This node is still counting the shares of the last week. Try again in a few minutes."
                .to_string(),
        );
    }
    if status.next_height == 0 {
        return Err("This node has no template yet, so it cannot show a line to sign.".to_string());
    }
    let until = super::commit_at(&payload, status.next_height).expiry;
    let line = voucher::text(network, out_of_band.notes.genesis(), &payload.id(), until);
    let finish = Finish::Voucher {
        id: payload.id(),
        until,
        network,
        raw: raw(&payload),
    };
    Ok((line, finish))
}

/// Create the pairing credentials, store the session, and run it in a Rust
/// task.
async fn spawn_session(
    out_of_band: &OutOfBand,
    token: String,
    line: String,
    finish: Finish,
    back: &'static str,
    reuse: bool,
) -> Result<String, String> {
    let saved = if reuse {
        out_of_band.wizard.saved().await
    } else {
        None
    };
    let (credentials, initial) = match &saved {
        Some(pairing) => (
            pairing.credentials.clone(),
            JobStatus::Connecting {
                wallet: pairing.wallet_name.clone(),
            },
        ),
        None => {
            let credentials = Credentials::random();
            let uri = credentials.uri();
            let qr = qr_svg(&qr_uri(&uri));
            (credentials, JobStatus::Pairing { uri, qr })
        }
    };
    let job = Arc::new(Mutex::new(Job::new(initial, back)));
    if !out_of_band.wizard.add(token.clone(), job.clone()).await {
        return Err(
            "Too many wallet connections are waiting. Try again in a few minutes.".to_string(),
        );
    }
    let notes = out_of_band.notes.clone();
    let sessions = out_of_band.wizard.clone();
    let relay = WalletRelay {
        url: RELAY_URL.to_string(),
        proxy: out_of_band.wallet_relay_proxy.clone(),
    };
    tokio::spawn(async move {
        let outcome = run_session_with(
            &job,
            &credentials,
            &line,
            finish,
            &notes,
            &relay,
            saved,
            Some(&sessions),
            reuse,
        )
        .await;
        let status = outcome.unwrap_or_else(|reason| JobStatus::Failed { reason });
        job.lock().await.show(status);
    });
    Ok(token)
}

/// The transactions in `text` as a payload.
fn parse_payload(text: &str) -> Result<Payload, String> {
    super::read_pasted(text).map_err(|refused| refused.to_string())
}

/// The transactions of `payload`, each serialized.
fn raw(payload: &Payload) -> Vec<Vec<u8>> {
    payload.transactions().iter().map(serialize).collect()
}

/// The pairing URI's padded bech32 encoding, without an HRP or checksum, as
/// WizardConnect's `binToBech32Padded` writes it.
pub(crate) fn bech32_padded(bytes: &[u8]) -> String {
    const CHARSET: &[u8; 32] = b"qpzry9x8gf2tvdw0s3jn54khce6mua7l";
    let mut result = String::new();
    let mut accumulator: u32 = 0;
    let mut bits = 0u32;
    for &value in bytes {
        accumulator = (accumulator << 8) | u32::from(value);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            result.push(CHARSET[((accumulator >> bits) & 31) as usize] as char);
        }
    }
    if bits > 0 {
        result.push(CHARSET[((accumulator << (5 - bits)) & 31) as usize] as char);
    }
    result
}

/// The QR-alphanumeric-safe form of a pairing URI, as WizardConnect's
/// `encodeKeyExchangeURI` returns it: uppercase with `?`, `=` and `&`
/// percent-encoded, so the code stays in QR alphanumeric mode.
pub(crate) fn qr_uri(uri: &str) -> String {
    uri.to_uppercase()
        .replacen('?', "%3F", 1)
        .replace('=', "%3D")
        .replace('&', "%26")
}

/// An SVG QR code for `text`, black on white, with no script.
pub(crate) fn qr_svg(text: &str) -> String {
    let Ok(qr) = QrCode::encode_text(text, QrCodeEcc::Medium) else {
        return String::new();
    };
    let size = qr.size();
    let mut path = String::new();
    for y in 0..size {
        for x in 0..size {
            if qr.get_module(x, y) {
                path.push_str(&format!("M{x} {y}h1v1h-1z"));
            }
        }
    }
    let border = 4;
    let total = size + 2 * border;
    format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"-{border} -{border} {total} {total}\" width=\"240\" height=\"240\" role=\"img\" aria-label=\"Wallet pairing QR code\"><rect x=\"-{border}\" y=\"-{border}\" width=\"{total}\" height=\"{total}\" fill=\"#fff\"/><path d=\"{path}\" fill=\"#000\"/></svg>"
    )
}

/// Share work and submission, so the relay task can be tested without a
/// running pool.
pub(super) trait Pool {
    async fn worth(&self, keys: &[KeyHash]) -> Option<Vec<u64>>;
    async fn submit(&self, raw: Vec<Vec<u8>>, announce: Announce) -> Result<Submitted, Refused>;
}

impl Pool for NotesHandle {
    async fn worth(&self, keys: &[KeyHash]) -> Option<Vec<u64>> {
        NotesHandle::worth(self, keys).await
    }

    async fn submit(&self, raw: Vec<Vec<u8>>, announce: Announce) -> Result<Submitted, Refused> {
        NotesHandle::submit(self, raw, announce).await
    }
}

/// The `time` of a protocol message: a positive whole Unix second.
fn envelope_time(payload: &serde_json::Value) -> Option<u64> {
    let time = payload.get("time")?.as_f64()?;
    if !time.is_finite() || time <= 0.0 || time.fract() != 0.0 || time > u64::MAX as f64 {
        return None;
    }
    Some(time as u64)
}

/// The xpubs a `wallet_ready` carries for this node's network, at most
/// [`MAX_PATHS`], skipping unreadable xpubs. An xpub of another network is an
/// error. WizardConnect's `hdwalletv1` `paths[].xpub` is the chain-level xpub
/// (`m/44'/145'/0'/0` receive, `/1` change), not the account xpub; see the
/// protocol's xpub-sharing page.
fn parse_paths(
    session: &serde_json::Value,
    network: BitcoinCashNetwork,
) -> Result<Vec<(String, Xpub)>, String> {
    let wanted_kind = match network {
        BitcoinCashNetwork::Mainnet => bitcoin::NetworkKind::Main,
        _ => bitcoin::NetworkKind::Test,
    };
    let mut paths = Vec::new();
    for path in session
        .get("paths")
        .and_then(|value| value.as_array())
        .into_iter()
        .flatten()
        .take(MAX_PATHS)
    {
        let Some(name) = path.get("name").and_then(|value| value.as_str()) else {
            continue;
        };
        let Some(xpub) = path.get("xpub").and_then(|value| value.as_str()) else {
            continue;
        };
        if let Ok(parsed) = xpub.trim().parse::<Xpub>() {
            if parsed.network != wanted_kind {
                return Err("This wallet is on another network. Switch it to the node's network and try again.".to_string());
            }
            paths.push((name.to_string(), parsed));
        }
    }
    Ok(paths)
}

/// Whether the session advertises the `sign_message` extension.
fn offers_message_signing(session: &serde_json::Value) -> bool {
    session
        .get("extensions")
        .and_then(|value| value.get("sign_message"))
        .is_some()
}

/// The `sign_message_request` for `line` on `path` at `address_index`.
fn sign_request(line: &str, sequence: u64, path: &str, address_index: u32) -> serde_json::Value {
    serde_json::json!({
        "action": "sign_message_request",
        "sequence": sequence,
        "time": unix_now(),
        "message": line,
        "userPrompt": "Sign the P2Pool ticket for your transaction",
        "path": path,
        "addressIndex": address_index,
        "scheme": "bitcoin_signed_message",
    })
}

/// Run the relay, handshake, address scan, work check and signing request for
/// one session, without a saved pairing.
#[cfg(test)]
async fn run_session<P: Pool>(
    job: &Arc<Mutex<Job>>,
    credentials: &Credentials,
    line: &str,
    finish: Finish,
    pool: &P,
    relay: &WalletRelay,
) -> Result<JobStatus, String> {
    run_session_with(
        job,
        credentials,
        line,
        finish,
        pool,
        relay,
        None,
        None,
        false,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_session_with<P: Pool>(
    job: &Arc<Mutex<Job>>,
    credentials: &Credentials,
    line: &str,
    finish: Finish,
    pool: &P,
    relay: &WalletRelay,
    saved: Option<SavedPairing>,
    sessions: Option<&Sessions>,
    reuse: bool,
) -> Result<JobStatus, String> {
    let keys = &credentials.keys;
    let secret_hex = hex::encode(credentials.secret);
    let network = match &finish {
        Finish::Claim { network, .. } | Finish::Voucher { network, .. } => *network,
    };
    let mut ws = relay
        .connect()
        .await
        .map_err(|error| format!("Could not reach the WizardConnect relay: {error}"))?;
    let subscription = format!("p2pool-{}", token());
    let connected_at = unix_now();
    let mut last_processed = connected_at.saturating_sub(CLOCK_SKEW);
    // NIP-59 randomizes the gift wrap's created_at, so a relay-side `since`
    // filter would drop live messages. The envelope's own `time` is the
    // replay cutoff, with CLOCK_SKEW tolerance for the wallet's clock.
    let filter = serde_json::json!({
        "kinds": [1059],
        "#p": [keys.public_key().to_hex()],
    });
    ws.send(WsMessage::Text(
        serde_json::json!(["REQ", subscription, filter])
            .to_string()
            .into(),
    ))
    .await
    .map_err(|error| format!("Could not subscribe on the WizardConnect relay: {error}"))?;

    let deadline = tokio::time::Instant::now() + PAIRING_WAIT;
    let mut paths: Vec<(String, Xpub)> = match &saved {
        Some(pairing) => pairing
            .paths
            .iter()
            .filter_map(|(name, xpub)| Some((name.clone(), xpub.parse::<Xpub>().ok()?)))
            .collect(),
        None => Vec::new(),
    };
    let mut sequence: u64 = 0;
    let mut wallet: Option<PublicKey> = match &saved {
        Some(pairing) => PublicKey::parse(&pairing.wallet).ok(),
        None => None,
    };
    if saved.is_some() && (wallet.is_none() || paths.is_empty()) {
        if let Some(sessions) = sessions {
            sessions.clear().await;
        }
        return Err(
            "The saved WizardConnect pairing is no longer usable. Start a new pairing.".to_string(),
        );
    }
    let mut expected_hash: Option<KeyHash> = None;
    let mut pending_request: Option<(String, u32)> = None;
    let mut signing_deadline: Option<tokio::time::Instant> = None;
    let mut saw_empty_paths = false;
    let mut ping_due = tokio::time::Instant::now() + PING_INTERVAL;

    if let Some(pairing) = &saved
        && let Some(wallet_key) = wallet
    {
        send_gift(
            &mut ws,
            keys,
            wallet_key,
            &serde_json::json!({
                "action": "dapp_ready",
                "supported_protocols": [PROTOCOL],
                "selected_protocol": PROTOCOL,
                "wallet_discovered": true,
                "dapp_name": "P2Poolv2",
                "time": unix_now(),
            }),
        )
        .await?;
        let (hash, path, index) = match find_share_address(&paths, pool).await {
            Ok(found) => found,
            Err(reason) => {
                if let Some(sessions) = sessions {
                    sessions.clear().await;
                }
                return Err(reason);
            }
        };
        expected_hash = Some(hash);
        let address = BchShareAddress::new(network.share_network(), hash).encode();
        job.lock().await.show(JobStatus::Signing {
            wallet: pairing.wallet_name.clone(),
            address,
        });
        sequence = ((unix_now() % 1_000_000_000) + 1) * 2;
        pending_request = Some((path.clone(), index));
        send_gift(
            &mut ws,
            keys,
            wallet_key,
            &sign_request(line, sequence, &path, index),
        )
        .await?;
        signing_deadline = Some(tokio::time::Instant::now() + SIGNING_WAIT);
    }

    loop {
        let phase_deadline = signing_deadline.unwrap_or(deadline);
        let now = tokio::time::Instant::now();
        if now >= phase_deadline {
            if let Some(wallet_key) = wallet
                && signing_deadline.is_some()
                && sequence != 0
            {
                let _ = send_gift(
                    &mut ws,
                    keys,
                    wallet_key,
                    &serde_json::json!({
                        "action": "sign_cancel",
                        "sequence": sequence,
                        "reason": "The P2Pool session timed out",
                        "time": unix_now(),
                    }),
                )
                .await;
            }
            return Err(if signing_deadline.is_some() {
                "The wallet did not answer the signing request in time. Open the wallet, check its WizardConnect connection, and try again.".to_string()
            } else if saw_empty_paths {
                "The wallet did not share any usable public keys. Update the wallet or use the copy/paste line below.".to_string()
            } else {
                "The wallet did not answer in time. Open the wallet, check its WizardConnect connection, and try again.".to_string()
            });
        }
        let mut wake = phase_deadline;
        if let Some(wallet_key) = wallet {
            if now >= ping_due {
                send_gift(
                    &mut ws,
                    keys,
                    wallet_key,
                    &serde_json::json!({"action": "ping", "time": unix_now()}),
                )
                .await?;
                ping_due = now + PING_INTERVAL;
            } else if ping_due < wake {
                wake = ping_due;
            }
        }
        let remaining = wake.saturating_duration_since(tokio::time::Instant::now());
        let frame = match tokio::time::timeout(remaining, ws.next()).await {
            Err(_) => continue,
            Ok(None) => return Err("The WizardConnect relay closed the connection.".to_string()),
            Ok(Some(Err(error))) => {
                return Err(format!(
                    "The WizardConnect relay connection failed: {error}"
                ));
            }
            Ok(Some(Ok(frame))) => frame,
        };
        let WsMessage::Text(text) = frame else {
            continue;
        };
        let Ok(message) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        let Some(kind) = message.get(0).and_then(|value| value.as_str()) else {
            continue;
        };
        if kind == "CLOSED"
            && message.get(1).and_then(|value| value.as_str()) == Some(subscription.as_str())
        {
            let reason = message
                .get(2)
                .and_then(|value| value.as_str())
                .unwrap_or("the relay refused the subscription");
            return Err(format!(
                "The WizardConnect relay refused the subscription: {reason}"
            ));
        }
        if kind != "EVENT" {
            continue;
        }
        let Some(event_value) = message.get(2) else {
            continue;
        };
        let Ok(event) = serde_json::from_value::<Event>(event_value.clone()) else {
            continue;
        };
        let Ok(gift) = UnwrappedGift::from_gift_wrap(keys, &event) else {
            debug!("Dropping unreadable WizardConnect gift wrap");
            continue;
        };
        if gift.rumor.kind != Kind::Custom(14) || gift.rumor.pubkey != gift.sender {
            continue;
        }
        let Ok(payload) = serde_json::from_str::<serde_json::Value>(&gift.rumor.content) else {
            continue;
        };
        let Some(action) = payload
            .get("action")
            .and_then(|value| value.as_str())
            .filter(|action| !action.is_empty())
        else {
            continue;
        };
        let Some(time) = envelope_time(&payload) else {
            continue;
        };
        if let Some(pinned) = wallet {
            if gift.sender != pinned {
                continue;
            }
        } else if action != "wallet_ready" {
            continue;
        }
        let sender_hex = gift.sender.to_hex();
        if action == "wallet_ready"
            && payload.get("public_key").and_then(|value| value.as_str())
                != Some(sender_hex.as_str())
        {
            continue;
        }
        if time < last_processed {
            continue;
        }
        if wallet.is_none() {
            // The pairing secret is checked only while unpaired, before the
            // wallet's relay key is pinned.
            if !payload
                .get("secret")
                .and_then(|value| value.as_str())
                .is_some_and(|secret| secret.eq_ignore_ascii_case(&secret_hex))
            {
                continue;
            }
            wallet = Some(gift.sender);
            last_processed = last_processed.max(time);
        } else if time > last_processed {
            last_processed = time;
        }
        let wallet_key = gift.sender;
        match action {
            "wallet_ready" => {
                let Some(protocols) = payload
                    .get("supported_protocols")
                    .and_then(|value| value.as_array())
                else {
                    continue;
                };
                if !protocols
                    .iter()
                    .any(|value| value.as_str() == Some(PROTOCOL))
                {
                    let _ = send_gift(
                        &mut ws,
                        keys,
                        wallet_key,
                        &serde_json::json!({
                            "action": "disconnect",
                            "reason": "protocol_mismatch",
                            "time": unix_now(),
                        }),
                    )
                    .await;
                    return Err(
                        "This wallet does not offer the WizardConnect HD wallet protocol."
                            .to_string(),
                    );
                }
                let session = payload
                    .get("session")
                    .and_then(|value| value.get(PROTOCOL))
                    .ok_or_else(|| "The wallet sent no hdwalletv1 session data.".to_string())?;
                if signing_deadline.is_none() {
                    if !offers_message_signing(session) {
                        let _ = send_gift(
                            &mut ws,
                            keys,
                            wallet_key,
                            &serde_json::json!({
                                "action": "disconnect",
                                "reason": "user_disconnect",
                                "message": "The wallet does not support signing messages.",
                                "time": unix_now(),
                            }),
                        )
                        .await;
                        return Err("This wallet does not offer WizardConnect message signing (sign_message). Update the wallet or use the copy/paste line below.".to_string());
                    }
                    match parse_paths(session, network) {
                        Ok(parsed) if !parsed.is_empty() => {
                            paths = parsed;
                            saw_empty_paths = false;
                        }
                        // Some wallets send wallet_ready twice, with empty
                        // xpubs first; wait for a later ready to carry them.
                        Ok(_) => saw_empty_paths = true,
                        Err(reason) => {
                            let _ = send_gift(
                                &mut ws,
                                keys,
                                wallet_key,
                                &serde_json::json!({
                                    "action": "disconnect",
                                    "reason": "user_disconnect",
                                    "message": reason,
                                    "time": unix_now(),
                                }),
                            )
                            .await;
                            return Err(reason);
                        }
                    }
                }
                let wallet_name = payload
                    .get("wallet_name")
                    .and_then(|value| value.as_str())
                    .unwrap_or("wallet")
                    .to_string();
                if reuse
                    && signing_deadline.is_none()
                    && !paths.is_empty()
                    && let Some(sessions) = sessions
                {
                    sessions
                        .save(SavedPairing {
                            credentials: credentials.clone(),
                            wallet: gift.sender.to_hex(),
                            wallet_name: wallet_name.clone(),
                            paths: paths
                                .iter()
                                .map(|(name, xpub)| (name.clone(), xpub.to_string()))
                                .collect(),
                        })
                        .await;
                }
                if signing_deadline.is_none() {
                    job.lock().await.show(JobStatus::Connecting {
                        wallet: wallet_name.clone(),
                    });
                }
                send_gift(
                    &mut ws,
                    keys,
                    wallet_key,
                    &serde_json::json!({
                        "action": "dapp_ready",
                        "supported_protocols": [PROTOCOL],
                        "selected_protocol": PROTOCOL,
                        "wallet_discovered": true,
                        "dapp_name": "P2Poolv2",
                        "time": unix_now(),
                    }),
                )
                .await?;
                if signing_deadline.is_some() {
                    // The wallet reconnected while the request was open:
                    // re-send it with a fresh time and the same sequence.
                    if let Some((path, index)) = &pending_request {
                        send_gift(
                            &mut ws,
                            keys,
                            wallet_key,
                            &sign_request(line, sequence, path, *index),
                        )
                        .await?;
                    }
                    continue;
                }
                if paths.is_empty() {
                    continue;
                }
                let (hash, path, index) = match find_share_address(&paths, pool).await {
                    Ok(found) => found,
                    Err(reason) => {
                        let _ = send_gift(
                            &mut ws,
                            keys,
                            wallet_key,
                            &serde_json::json!({
                                "action": "disconnect",
                                "reason": "user_disconnect",
                                "message": reason,
                                "time": unix_now(),
                            }),
                        )
                        .await;
                        return Err(reason);
                    }
                };
                expected_hash = Some(hash);
                let address = BchShareAddress::new(network.share_network(), hash).encode();
                job.lock().await.show(JobStatus::Signing {
                    wallet: wallet_name,
                    address,
                });
                sequence = ((unix_now() % 1_000_000_000) + 1) * 2;
                pending_request = Some((path.clone(), index));
                send_gift(
                    &mut ws,
                    keys,
                    wallet_key,
                    &sign_request(line, sequence, &path, index),
                )
                .await?;
                signing_deadline = Some(tokio::time::Instant::now() + SIGNING_WAIT);
            }
            "sign_message_response" if sequence != 0 => {
                if payload.get("sequence").and_then(|value| value.as_u64()) != Some(sequence) {
                    continue;
                }
                if let Some(error) = payload.get("error").and_then(|value| value.as_str()) {
                    let mut message = format!("The wallet did not sign: {error}");
                    if payload.get("errorCode").and_then(|value| value.as_str())
                        == Some("already_answered")
                    {
                        message.push_str(" Start again to ask for a new signature.");
                    }
                    return Err(message);
                }
                let signature = payload
                    .get("signature")
                    .and_then(|value| value.as_str())
                    .ok_or_else(|| "The wallet sent no signature.".to_string())?;
                let public_key = payload
                    .get("publicKey")
                    .and_then(|value| value.as_str())
                    .ok_or_else(|| "The wallet sent no public key.".to_string())?;
                let expected = expected_hash
                    .ok_or_else(|| "The wallet answered before pairing.".to_string())?;
                verify_response(line, signature, public_key, &expected)?;
                return apply_finish(finish, signature, pool).await;
            }
            "disconnect" => {
                let reason = payload
                    .get("reason")
                    .and_then(|value| value.as_str())
                    .unwrap_or("user_disconnect");
                let message = payload
                    .get("message")
                    .and_then(|value| value.as_str())
                    .unwrap_or("The wallet disconnected.");
                return Err(format!("The wallet disconnected ({reason}): {message}"));
            }
            "ping" => {
                send_gift(
                    &mut ws,
                    keys,
                    wallet_key,
                    &serde_json::json!({"action": "pong", "time": unix_now()}),
                )
                .await?;
            }
            _ => {}
        }
    }
}

/// Find a derived address with share work in the last week. Returns its key
/// hash, xpub path name and child index. Each xpub is the chain-level node
/// WizardConnect shares; children `0..ADDRESSES_PER_PATH` are the unhardened
/// address indices, hashed as compressed public keys like `bch_htlc`.
async fn find_share_address<P: Pool>(
    paths: &[(String, Xpub)],
    pool: &P,
) -> Result<(KeyHash, String, u32), String> {
    let secp = Secp256k1::verification_only();
    let mut candidates: Vec<(KeyHash, &str, u32)> = Vec::new();
    for (name, xpub) in paths {
        for index in 0..ADDRESSES_PER_PATH {
            let child = ChildNumber::from_normal_idx(index)
                .map_err(|_| "Invalid child index".to_string())?;
            let Ok(derived) = xpub.derive_pub(&secp, &[child]) else {
                continue;
            };
            let key_hash = hash160::Hash::hash(&derived.public_key.serialize()).to_byte_array();
            candidates.push((key_hash, name.as_str(), index));
        }
    }
    let hashes: Vec<KeyHash> = candidates.iter().map(|(hash, ..)| *hash).collect();
    let worths = pool
        .worth(&hashes)
        .await
        .ok_or_else(|| "The out-of-band service has stopped.".to_string())?;
    let best = candidates
        .iter()
        .zip(worths)
        .filter(|(_, worth)| *worth > 0)
        .max_by_key(|(_, worth)| *worth);
    let Some((&(hash, path, index), _worth)) = best else {
        return Err("No address with share work in the last week was found in this wallet. Check that the wallet is the one that owns your p2pool: share address, or use the copy/paste line below.".to_string());
    };
    Ok((hash, path.to_string(), index))
}

/// Build and publish one WizardConnect protocol message in a NIP-59 gift wrap.
async fn send_gift(
    ws: &mut RelaySocket,
    keys: &Keys,
    receiver: PublicKey,
    message: &serde_json::Value,
) -> Result<(), String> {
    let content = serde_json::to_string(message).map_err(|error| error.to_string())?;
    let rumor: UnsignedEvent = EventBuilder::new(Kind::Custom(14), content)
        .tag(Tag::public_key(receiver))
        .custom_created_at(Timestamp::now())
        .finalize_unsigned(keys.public_key());
    let wrapped = GiftWrapBuilder::new(receiver, rumor)
        .finalize(keys)
        .map_err(|error| error.to_string())?;
    let event_json: serde_json::Value =
        serde_json::from_str(&wrapped.as_json()).map_err(|error| error.to_string())?;
    let frame = serde_json::to_string(&serde_json::json!(["EVENT", event_json]))
        .map_err(|error| error.to_string())?;
    ws.send(WsMessage::Text(frame.into()))
        .await
        .map_err(|error| format!("Could not send to the WizardConnect relay: {error}"))
}

/// Recover the share key hash from a canonical Bitcoin signed message
/// signature, when the wallet does not also send its public key.
pub(super) fn recovered_key_hash(line: &str, signature: &str) -> Result<KeyHash, String> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(signature.as_bytes())
        .map_err(|error| format!("The wallet signature is not base64: {error}"))?;
    let canonical = base64::engine::general_purpose::STANDARD.encode(&bytes);
    if canonical != signature {
        return Err("The wallet signature is not canonical padded base64.".to_string());
    }
    if bytes.len() != 65 || !(27..=34).contains(&bytes[0]) {
        return Err("The wallet signature is not a Bitcoin signed message.".to_string());
    }
    let parsed = MessageSignature::from_slice(&bytes)
        .map_err(|error| format!("The wallet signature is malformed: {error}"))?;
    let recovered = parsed
        .recover_pubkey(&Secp256k1::verification_only(), signed_msg_hash(line))
        .map_err(|_| "The wallet signature does not recover a key for this ticket.".to_string())?;
    Ok(hash160::Hash::hash(&recovered.to_bytes()).to_byte_array())
}

/// Check that the returned signature is canonical padded base64, recovers the
/// wallet's public key, and that key hashes to the selected share key.
fn verify_response(
    line: &str,
    signature: &str,
    public_key: &str,
    expected: &KeyHash,
) -> Result<(), String> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(signature.as_bytes())
        .map_err(|error| format!("The wallet signature is not base64: {error}"))?;
    let canonical = base64::engine::general_purpose::STANDARD.encode(&bytes);
    if canonical != signature {
        return Err("The wallet signature is not canonical padded base64.".to_string());
    }
    if bytes.len() != 65 || !(27..=34).contains(&bytes[0]) {
        return Err("The wallet signature is not a Bitcoin signed message.".to_string());
    }
    let parsed = MessageSignature::from_slice(&bytes)
        .map_err(|error| format!("The wallet signature is malformed: {error}"))?;
    let digest = signed_msg_hash(line);
    let recovered = parsed
        .recover_pubkey(&Secp256k1::verification_only(), digest)
        .map_err(|_| "The wallet signature does not recover a key for this ticket.".to_string())?;
    let public_bytes = hex::decode(public_key.trim())
        .map_err(|_| "The wallet public key is not hex.".to_string())?;
    let reported = bitcoin::PublicKey::from_slice(&public_bytes)
        .map_err(|_| "The wallet public key is not a valid key.".to_string())?;
    if reported.inner != recovered.inner {
        return Err("The wallet signature and public key do not agree.".to_string());
    }
    let hash = hash160::Hash::hash(&public_bytes).to_byte_array();
    if &hash != expected {
        return Err(
            "The wallet signed with a different address than the one with share work.".to_string(),
        );
    }
    Ok(())
}

/// Hand the transaction to the service with the wallet's `signature` on its
/// ticket. The session's page then shows what a pasted signature leads to.
pub(super) async fn apply_finish<P: Pool>(
    finish: Finish,
    signature: &str,
    pool: &P,
) -> Result<JobStatus, String> {
    let (id, answer) = match finish {
        Finish::Claim {
            claim,
            purpose,
            network,
            genesis,
            raw,
        } => {
            let note = SignedClaim::wallet(claim, purpose, signature, network, genesis)?;
            (claim.id, pool.submit(raw, Announce::With(note)).await)
        }
        Finish::Voucher {
            id,
            until,
            network: _,
            raw,
        } => {
            let voucher = Voucher::from_base64(signature, until)?;
            let answer = pool.submit(raw, Announce::Visitor(Some(voucher))).await;
            (id, answer.map_err(Refused::for_visitors))
        }
    };
    Ok(JobStatus::Told(told(id, answer)))
}

/// The status page for a WizardConnect session token.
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
        .map(|out| out.wizard.jobs());
    status_page_for(&dashboard, &web, &headers, sessions, &token).await
}

#[cfg(test)]
mod tests {
    use super::super::Outcome;
    use super::*;
    use base64::prelude::BASE64_STANDARD;
    use bitcoin::bip32::{ChildNumber, Xpriv, Xpub};
    use bitcoin::hashes::Hash;
    use bitcoin::sign_message::MessageSignature;
    use std::time::Instant;
    use tokio_tungstenite::connect_async;

    fn fake_submitted(txid: Txid) -> Submitted {
        Submitted {
            accepted: p2poolv2_lib::out_of_band::service::Accepted {
                id: txid,
                txids: vec![],
                size: 0,
                fee: 0,
                bar: 0,
                pool_bar: 0,
                check_ms: 0,
                placed: p2poolv2_lib::out_of_band::service::Placed::Held,
            },
            not_announced: None,
        }
    }

    /// The transaction that `status` says the pool took.
    fn sent(status: &JobStatus) -> Txid {
        match status {
            JobStatus::Told(Outcome::Sent { submitted, .. }) => submitted.accepted.id,
            other => panic!("not sent: {other:?}"),
        }
    }

    fn branch_xpub(network: bitcoin::NetworkKind, seed: [u8; 32], chain: u32) -> String {
        let secp = Secp256k1::new();
        let master = Xpriv::new_master(network, &seed).unwrap();
        let account = master
            .derive_priv(
                &secp,
                &[
                    ChildNumber::from_hardened_idx(44).unwrap(),
                    ChildNumber::from_hardened_idx(145).unwrap(),
                    ChildNumber::from_hardened_idx(0).unwrap(),
                ],
            )
            .unwrap();
        let branch = account
            .derive_priv(&secp, &[ChildNumber::from_normal_idx(chain).unwrap()])
            .unwrap();
        Xpub::from_priv(&secp, &branch).to_string()
    }

    struct Fixture {
        credentials: Credentials,
        line: String,
        network: BitcoinCashNetwork,
        until: u32,
        txid: Txid,
    }

    fn fixture() -> Fixture {
        let network = BitcoinCashNetwork::Chipnet;
        let until = 123_456u32;
        let txid = Txid::from_byte_array([0x22; 32]);
        let line = voucher::text(network, bitcoin::BlockHash::all_zeros(), &txid, until);
        Fixture {
            credentials: Credentials::random(),
            line,
            network,
            until,
            txid,
        }
    }

    fn voucher_finish(fixture: &Fixture) -> Finish {
        Finish::Voucher {
            id: fixture.txid,
            until: fixture.until,
            network: fixture.network,
            raw: vec![vec![0xaa]],
        }
    }

    fn fake_pool(key: Option<KeyHash>, txid: Txid) -> FakePool {
        FakePool {
            key,
            txid,
            submitted: Mutex::new(None),
        }
    }

    fn wallet_ready(
        wallet_keys: &Keys,
        secret: Option<&str>,
        protocols: serde_json::Value,
        paths: serde_json::Value,
        extensions: serde_json::Value,
    ) -> serde_json::Value {
        let mut message = serde_json::json!({
            "action": "wallet_ready",
            "time": unix_now(),
            "wallet_name": "Test wallet",
            "wallet_icon": "",
            "dapp_discovered": false,
            "supported_protocols": protocols,
            "session": {
                PROTOCOL: {
                    "paths": paths,
                    "extensions": extensions,
                }
            },
            "public_key": wallet_keys.public_key().to_hex(),
        });
        if let Some(secret) = secret {
            message["secret"] = serde_json::json!(secret);
        }
        message
    }

    fn full_ready(
        wallet_keys: &Keys,
        secret: &str,
        receive: &str,
        change: &str,
    ) -> serde_json::Value {
        wallet_ready(
            wallet_keys,
            Some(secret),
            serde_json::json!([PROTOCOL]),
            serde_json::json!([
                {"name": "receive", "xpub": receive},
                {"name": "change", "xpub": change},
            ]),
            serde_json::json!({"sign_message": {}}),
        )
    }

    async fn run_against_wallet<F, Fut>(
        fixture: &Fixture,
        pool: &FakePool,
        wallet: F,
    ) -> Result<JobStatus, String>
    where
        F: FnOnce(RelaySocket, Keys, PublicKey, String) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let relay = tokio::spawn(test_relay(listener));
        let dapp_public = fixture.credentials.keys.public_key();
        let secret = hex::encode(fixture.credentials.secret);
        let wallet_task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let (ws, _) = connect_async(format!("ws://{addr}")).await.unwrap();
            let wallet_keys = Keys::generate();
            wallet(ws, wallet_keys, dapp_public, secret).await;
        });
        let job = Arc::new(Mutex::new(Job::new(
            JobStatus::Pairing {
                uri: "wiz://?p=q&s=q".to_string(),
                qr: String::new(),
            },
            PAGE,
        )));
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            run_session(
                &job,
                &fixture.credentials,
                &fixture.line,
                voucher_finish(fixture),
                pool,
                &relay_at(addr),
            ),
        )
        .await
        .expect("session finishes");
        wallet_task.await.expect("wallet task");
        relay.abort();
        result
    }

    async fn reply_to_sign_request(
        ws: &mut RelaySocket,
        wallet_keys: &Keys,
        dapp_public: PublicKey,
        make_response: impl FnOnce(serde_json::Value) -> serde_json::Value,
    ) {
        loop {
            let frame = ws.next().await.expect("frame").expect("ws");
            let WsMessage::Text(text) = frame else {
                continue;
            };
            let message: serde_json::Value = serde_json::from_str(&text).unwrap();
            if message.get(0).and_then(|value| value.as_str()) != Some("EVENT") {
                continue;
            }
            let event: Event = serde_json::from_value(message.get(2).cloned().unwrap()).unwrap();
            let gift = UnwrappedGift::from_gift_wrap(wallet_keys, &event).unwrap();
            let payload: serde_json::Value = serde_json::from_str(&gift.rumor.content).unwrap();
            match payload.get("action").and_then(|value| value.as_str()) {
                Some("sign_message_request") => {
                    let response = make_response(payload);
                    send_gift(ws, wallet_keys, dapp_public, &response)
                        .await
                        .unwrap();
                    break;
                }
                Some("ping") => {
                    send_gift(
                        ws,
                        wallet_keys,
                        dapp_public,
                        &serde_json::json!({"action": "pong", "time": unix_now()}),
                    )
                    .await
                    .unwrap();
                }
                _ => {}
            }
        }
    }

    #[test]
    fn the_padded_bech32_matches_libauth() {
        // libauth's binToBech32Padded over these bytes.
        assert_eq!(
            bech32_padded(&[0x00, 0xff, 0x10, 0x20, 0x30, 0x40, 0x50, 0x60, 0x70, 0x80]),
            "qrl3qgpsgpgxquyq"
        );
    }

    #[test]
    fn the_pairing_uri_is_default_and_has_padding() {
        let credentials = Credentials {
            keys: Keys::parse(&"01".repeat(32)).unwrap(),
            secret: [0x00, 0xff, 0x10, 0x20, 0x30, 0x40, 0x50, 0x60],
        };
        let public = bech32_padded(credentials.keys.public_key().as_bytes());
        let secret = bech32_padded(&credentials.secret);
        assert_eq!(credentials.uri(), format!("wiz://?p={public}&s={secret}"));
        assert_eq!((public.len(), secret.len()), (52, 13));
    }

    /// Whoever sees the page or its code sees the secret.
    #[test]
    fn the_pairing_secret_is_no_part_of_the_key() {
        let credentials = Credentials::random();
        let key = credentials.keys.secret_key().to_secret_hex();
        assert!(!key.contains(&hex::encode(credentials.secret)));
        assert_ne!(credentials.secret, Credentials::random().secret);
    }

    #[test]
    fn a_qr_is_svg_without_script() {
        let svg = qr_svg("wiz://?p=q&s=q");
        assert!(svg.starts_with("<svg"));
        assert!(svg.contains("path"));
        assert!(!svg.contains("<script"));
    }

    #[test]
    fn the_wallet_signature_must_recover_the_expected_share_key() {
        use bitcoin::{NetworkKind, PrivateKey};
        let key = PrivateKey::from_slice(&[0x5e; 32], NetworkKind::Test).unwrap();
        let line = "P2Pool chipnet: my shares vouch for abc until block 100";
        let digest = signed_msg_hash(line);
        let message = bitcoin::secp256k1::Message::from_digest(digest.to_byte_array());
        let signature = Secp256k1::new().sign_ecdsa_recoverable(&message, &key.inner);
        let signature = BASE64_STANDARD.encode(MessageSignature::new(signature, true).serialize());
        let public = key.public_key(&Secp256k1::new());
        let public_key = hex::encode(public.to_bytes());
        let expected = public.pubkey_hash().to_byte_array();
        verify_response(line, &signature, &public_key, &expected).unwrap();
        let other = [0x11; 20];
        assert!(verify_response(line, &signature, &public_key, &other).is_err());
        assert!(verify_response("another line", &signature, &public_key, &expected).is_err());
        let unpadded = signature.trim_end_matches('=');
        assert!(verify_response(line, unpadded, &public_key, &expected).is_err());
        assert!(verify_response(line, &signature, "not-hex", &expected).is_err());
        assert!(verify_response(line, &signature, &hex::encode([0u8; 33]), &expected).is_err());
    }

    #[test]
    fn the_qr_uri_is_alphanumeric_safe() {
        assert_eq!(qr_uri("wiz://?p=qpz&s=qs"), "WIZ://%3FP%3DQPZ%26S%3DQS");
        let uri = format!(
            "wiz://?p={}&s={}",
            bech32_padded(&[1; 32]),
            bech32_padded(&[2; 8])
        );
        let qr = qr_uri(&uri);
        assert!(qr.starts_with("WIZ://%3FP%3D"));
        assert!(qr.contains("%26S%3D"));
        assert!(!qr.contains('?') && !qr.contains('=') && !qr.contains('&'));
    }

    #[test]
    fn a_protocol_envelope_needs_a_positive_whole_time() {
        assert_eq!(
            envelope_time(&serde_json::json!({"time": 1_700_000_000u64})),
            Some(1_700_000_000)
        );
        assert_eq!(envelope_time(&serde_json::json!({"time": 1.5})), None);
        assert_eq!(envelope_time(&serde_json::json!({"time": 0})), None);
        assert_eq!(envelope_time(&serde_json::json!({})), None);
    }

    #[test]
    fn the_electron_cash_signed_message_vector_verifies() {
        // From WizardConnect's message-signing.vectors.json ("one/simple").
        let message = "hello";
        let signature = "H/mzy5+5Fm+EooCaer1daNEoxZIySWMG5z0nltbDsTQkXLtxnEbYsx50nq6Jn82QZkuEPAeOX8AiOmb2sIdSs7M=";
        let public_key = "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798";
        let expected = hash160::Hash::hash(&hex::decode(public_key).unwrap()).to_byte_array();
        verify_response(message, signature, public_key, &expected).unwrap();
        let bad = signature.replace("H/mzy", "I/mzy");
        assert!(verify_response(message, &bad, public_key, &expected).is_err());
    }

    struct FakePool {
        key: Option<KeyHash>,
        txid: bitcoin::Txid,
        submitted: Mutex<Option<(Vec<Vec<u8>>, Announce)>>,
    }

    impl Pool for FakePool {
        async fn worth(&self, keys: &[KeyHash]) -> Option<Vec<u64>> {
            Some(
                keys.iter()
                    .map(|key| {
                        if self.key.is_none_or(|key_to_match| key_to_match == *key) {
                            42
                        } else {
                            0
                        }
                    })
                    .collect(),
            )
        }

        async fn submit(
            &self,
            raw: Vec<Vec<u8>>,
            announce: Announce,
        ) -> Result<Submitted, Refused> {
            self.submitted.lock().await.replace((raw, announce));
            Ok(fake_submitted(self.txid))
        }
    }

    async fn test_relay(listener: tokio::net::TcpListener) {
        let (dapp_tcp, _) = listener.accept().await.expect("dapp socket");
        let mut dapp = tokio_tungstenite::accept_async(dapp_tcp)
            .await
            .expect("dapp handshake");
        let (wallet_tcp, _) = listener.accept().await.expect("wallet socket");
        let mut wallet = tokio_tungstenite::accept_async(wallet_tcp)
            .await
            .expect("wallet handshake");
        let mut subid = "p2pool".to_string();
        let mut dapp_open = true;
        let mut wallet_open = true;
        while dapp_open || wallet_open {
            tokio::select! {
                frame = dapp.next(), if dapp_open => {
                    match frame {
                        Some(Ok(WsMessage::Text(text))) => {
                            let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
                                continue;
                            };
                            match value.get(0).and_then(|v| v.as_str()) {
                                Some("REQ") => {
                                    if let Some(id) = value.get(1).and_then(|v| v.as_str()) {
                                        subid = id.to_string();
                                    }
                                }
                                Some("EVENT") => {
                                    if let Some(event) = value.get(1) {
                                        let line = serde_json::json!(["EVENT", "wallet", event])
                                            .to_string();
                                        let _ = wallet.send(WsMessage::Text(line.into())).await;
                                    }
                                }
                                _ => {}
                            }
                        }
                        Some(Ok(_)) => {}
                        _ => dapp_open = false,
                    }
                }
                frame = wallet.next(), if wallet_open => {
                    match frame {
                        Some(Ok(WsMessage::Text(text))) => {
                            let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
                                continue;
                            };
                            if value.get(0).and_then(|v| v.as_str()) == Some("EVENT")
                                && let Some(event) = value.get(1)
                            {
                                let line = serde_json::json!(["EVENT", subid, event])
                                    .to_string();
                                let _ = dapp.send(WsMessage::Text(line.into())).await;
                            }
                        }
                        Some(Ok(_)) => {}
                        _ => wallet_open = false,
                    }
                }
                else => break,
            }
        }
    }

    #[tokio::test]
    async fn a_wallet_pairs_over_the_relay_and_signs_a_voucher() {
        let secp = Secp256k1::new();
        let seed = [0x42; 32];
        let master = Xpriv::new_master(bitcoin::NetworkKind::Test, &seed).unwrap();
        let account = master
            .derive_priv(
                &secp,
                &[
                    ChildNumber::from_hardened_idx(44).unwrap(),
                    ChildNumber::from_hardened_idx(145).unwrap(),
                    ChildNumber::from_hardened_idx(0).unwrap(),
                ],
            )
            .unwrap();
        let receive = account
            .derive_priv(&secp, &[ChildNumber::from_normal_idx(0).unwrap()])
            .unwrap();
        let change = account
            .derive_priv(&secp, &[ChildNumber::from_normal_idx(1).unwrap()])
            .unwrap();
        let receive_xpub = Xpub::from_priv(&secp, &receive).to_string();
        let change_xpub = Xpub::from_priv(&secp, &change).to_string();
        let child_index = 37u32;
        let child = receive
            .derive_priv(&secp, &[ChildNumber::from_normal_idx(child_index).unwrap()])
            .unwrap();
        let public = bitcoin::secp256k1::PublicKey::from_secret_key(&secp, &child.private_key);
        let public_bytes = public.serialize();
        let public_hex = hex::encode(public_bytes);
        let key_hash = hash160::Hash::hash(&public_bytes).to_byte_array();
        let network = BitcoinCashNetwork::Chipnet;
        let address = BchShareAddress::new(network.share_network(), key_hash).encode();
        let until = 123_456u32;
        let txid = Txid::from_byte_array([0x22; 32]);
        let line = voucher::text(network, bitcoin::BlockHash::all_zeros(), &txid, until);
        let digest = signed_msg_hash(&line);
        let message = bitcoin::secp256k1::Message::from_digest(digest.to_byte_array());
        let signature = BASE64_STANDARD.encode(
            MessageSignature::new(
                secp.sign_ecdsa_recoverable(&message, &child.private_key),
                true,
            )
            .serialize(),
        );

        let credentials = Credentials::random();
        let dapp_public = credentials.keys.public_key();
        let wallet_keys = Keys::generate();
        let job = Arc::new(Mutex::new(Job::new(
            JobStatus::Pairing {
                uri: "wiz://?p=q&s=q".to_string(),
                qr: String::new(),
            },
            PAGE,
        )));
        let pool = fake_pool(Some(key_hash), txid);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let relay = tokio::spawn(test_relay(listener));
        let wallet_secret = hex::encode_upper(credentials.secret);
        let wallet_line = line.clone();
        let wallet = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let (mut ws, _) = connect_async(format!("ws://{addr}")).await.unwrap();
            let empty_ready = serde_json::json!({
                "action": "wallet_ready",
                "time": unix_now().saturating_sub(30),
                "wallet_name": "Test wallet",
                "wallet_icon": "",
                "dapp_discovered": false,
                "supported_protocols": [PROTOCOL],
                "session": {
                    PROTOCOL: {
                        "paths": [],
                        "extensions": { "sign_message": {} },
                    }
                },
                "public_key": wallet_keys.public_key().to_hex(),
                "secret": wallet_secret,
            });
            send_gift(&mut ws, &wallet_keys, dapp_public, &empty_ready)
                .await
                .unwrap();
            // The second ready carries the xpubs and omits the secret: once
            // pinned, a wallet_ready is checked by signer only.
            let full_ready = serde_json::json!({
                "action": "wallet_ready",
                "time": unix_now(),
                "wallet_name": "Test wallet",
                "wallet_icon": "",
                "dapp_discovered": true,
                "supported_protocols": [PROTOCOL],
                "session": {
                    PROTOCOL: {
                        "paths": [
                            { "name": "receive", "xpub": receive_xpub },
                            { "name": "change", "xpub": change_xpub },
                        ],
                        "extensions": { "sign_message": {} },
                    }
                },
                "public_key": wallet_keys.public_key().to_hex(),
            });
            let mut sent_full = false;
            loop {
                let frame = ws.next().await.unwrap().unwrap();
                let WsMessage::Text(text) = frame else {
                    continue;
                };
                let message: serde_json::Value = serde_json::from_str(&text).unwrap();
                if message.get(0).and_then(|value| value.as_str()) != Some("EVENT") {
                    continue;
                }
                let event: Event =
                    serde_json::from_value(message.get(2).cloned().unwrap()).unwrap();
                let gift = UnwrappedGift::from_gift_wrap(&wallet_keys, &event).unwrap();
                let payload: serde_json::Value = serde_json::from_str(&gift.rumor.content).unwrap();
                match payload.get("action").and_then(|value| value.as_str()) {
                    Some("dapp_ready") => {
                        assert_eq!(payload["selected_protocol"].as_str(), Some(PROTOCOL));
                        if !sent_full {
                            sent_full = true;
                            send_gift(&mut ws, &wallet_keys, dapp_public, &full_ready)
                                .await
                                .unwrap();
                        }
                    }
                    Some("sign_message_request") => {
                        let sequence = payload["sequence"].as_u64().unwrap();
                        assert_eq!(payload["message"].as_str(), Some(wallet_line.as_str()));
                        assert_eq!(payload["path"].as_str(), Some("receive"));
                        assert_eq!(
                            payload["addressIndex"].as_u64(),
                            Some(u64::from(child_index))
                        );
                        assert_eq!(payload["scheme"].as_str(), Some("bitcoin_signed_message"));
                        let response = serde_json::json!({
                            "action": "sign_message_response",
                            "sequence": sequence,
                            "time": unix_now(),
                            "signature": signature,
                            "publicKey": public_hex,
                            "address": address,
                            "scheme": "bitcoin_signed_message",
                            "path": "receive",
                            "addressIndex": child_index,
                        });
                        send_gift(&mut ws, &wallet_keys, dapp_public, &response)
                            .await
                            .unwrap();
                        break;
                    }
                    Some("ping") => {
                        send_gift(
                            &mut ws,
                            &wallet_keys,
                            dapp_public,
                            &serde_json::json!({"action": "pong", "time": unix_now()}),
                        )
                        .await
                        .unwrap();
                    }
                    _ => {}
                }
            }
        });
        let finish = Finish::Voucher {
            id: txid,
            until,
            network,
            raw: vec![vec![0xaa]],
        };
        let sessions = Sessions::default();
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            run_session_with(
                &job,
                &credentials,
                &line,
                finish,
                &pool,
                &relay_at(addr),
                None,
                Some(&sessions),
                true,
            ),
        )
        .await
        .expect("session finishes")
        .expect("session succeeds");
        wallet.await.expect("wallet task");
        relay.abort();
        assert!(sessions.saved().await.is_some());
        assert_eq!(sent(&result), txid);
        let (raw, announce) = pool.submitted.lock().await.take().expect("submitted");
        assert_eq!(raw, vec![vec![0xaa]]);
        match announce {
            Announce::Visitor(Some(voucher)) => {
                assert_eq!(voucher.expiry, until);
                assert_eq!(
                    voucher.key_hash(network, bitcoin::BlockHash::all_zeros(), &txid),
                    Some(key_hash)
                );
            }
            _ => panic!("expected a visitor voucher"),
        }
    }

    #[tokio::test]
    async fn a_saved_wizard_pairing_skips_the_qr() {
        use bitcoin::bip32::{ChildNumber, Xpriv};
        let secp = Secp256k1::new();
        let seed = [0x43; 32];
        let master = Xpriv::new_master(bitcoin::NetworkKind::Test, &seed).unwrap();
        let account = master
            .derive_priv(
                &secp,
                &[
                    ChildNumber::from_hardened_idx(44).unwrap(),
                    ChildNumber::from_hardened_idx(145).unwrap(),
                    ChildNumber::from_hardened_idx(0).unwrap(),
                ],
            )
            .unwrap();
        let receive = account
            .derive_priv(&secp, &[ChildNumber::from_normal_idx(0).unwrap()])
            .unwrap();
        let change = account
            .derive_priv(&secp, &[ChildNumber::from_normal_idx(1).unwrap()])
            .unwrap();
        let receive_xpub = Xpub::from_priv(&secp, &receive).to_string();
        let change_xpub = Xpub::from_priv(&secp, &change).to_string();
        let child_index = 37u32;
        let child = receive
            .derive_priv(&secp, &[ChildNumber::from_normal_idx(child_index).unwrap()])
            .unwrap();
        let public = bitcoin::secp256k1::PublicKey::from_secret_key(&secp, &child.private_key);
        let public_bytes = public.serialize();
        let public_hex = hex::encode(public_bytes);
        let key_hash = hash160::Hash::hash(&public_bytes).to_byte_array();
        let network = BitcoinCashNetwork::Chipnet;
        let until = 123_456u32;
        let txid = Txid::from_byte_array([0x22; 32]);
        let line = voucher::text(network, bitcoin::BlockHash::all_zeros(), &txid, until);
        let digest = signed_msg_hash(&line);
        let message = bitcoin::secp256k1::Message::from_digest(digest.to_byte_array());
        let signature = BASE64_STANDARD.encode(
            MessageSignature::new(
                secp.sign_ecdsa_recoverable(&message, &child.private_key),
                true,
            )
            .serialize(),
        );
        let credentials = Credentials::random();
        let dapp_public = credentials.keys.public_key();
        let wallet_keys = Keys::generate();
        let saved = SavedPairing {
            credentials: credentials.clone(),
            wallet: wallet_keys.public_key().to_hex(),
            wallet_name: "Saved Wallet".to_string(),
            paths: vec![
                ("receive".to_string(), receive_xpub),
                ("change".to_string(), change_xpub),
            ],
        };
        let pool = FakePool {
            key: Some(key_hash),
            txid,
            submitted: Mutex::new(None),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let relay = tokio::spawn(test_relay(listener));
        let wallet_line = line.clone();
        let wallet = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let (mut ws, _) = connect_async(format!("ws://{addr}")).await.unwrap();
            loop {
                let frame = ws.next().await.unwrap().unwrap();
                let WsMessage::Text(text) = frame else {
                    continue;
                };
                let message: serde_json::Value = serde_json::from_str(&text).unwrap();
                if message.get(0).and_then(|value| value.as_str()) != Some("EVENT") {
                    continue;
                }
                let event: Event =
                    serde_json::from_value(message.get(2).cloned().unwrap()).unwrap();
                let gift = UnwrappedGift::from_gift_wrap(&wallet_keys, &event).unwrap();
                let payload: serde_json::Value = serde_json::from_str(&gift.rumor.content).unwrap();
                match payload.get("action").and_then(|value| value.as_str()) {
                    Some("dapp_ready") => {}
                    Some("sign_message_request") => {
                        assert_eq!(payload["message"].as_str(), Some(wallet_line.as_str()));
                        let sequence = payload["sequence"].as_u64().unwrap();
                        let response = serde_json::json!({
                            "action": "sign_message_response",
                            "sequence": sequence,
                            "time": unix_now(),
                            "signature": signature,
                            "publicKey": public_hex,
                            "address": "bchtest:qtest",
                            "scheme": "bitcoin_signed_message",
                            "path": "receive",
                            "addressIndex": child_index,
                        });
                        send_gift(&mut ws, &wallet_keys, dapp_public, &response)
                            .await
                            .unwrap();
                        break;
                    }
                    Some("ping") => {
                        send_gift(
                            &mut ws,
                            &wallet_keys,
                            dapp_public,
                            &serde_json::json!({"action": "pong", "time": unix_now()}),
                        )
                        .await
                        .unwrap();
                    }
                    _ => {}
                }
            }
        });
        let job = Arc::new(Mutex::new(Job::new(
            JobStatus::Connecting {
                wallet: "Saved Wallet".to_string(),
            },
            PAGE,
        )));
        let sessions = Sessions::default();
        let finish = Finish::Voucher {
            id: txid,
            until,
            network,
            raw: vec![vec![0xaa]],
        };
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            run_session_with(
                &job,
                &credentials,
                &line,
                finish,
                &pool,
                &relay_at(addr),
                Some(saved),
                Some(&sessions),
                true,
            ),
        )
        .await
        .expect("session finishes")
        .expect("session succeeds");
        wallet.await.expect("wallet task");
        relay.abort();
        assert_eq!(sent(&result), txid);
        let (_, announce) = pool.submitted.lock().await.take().unwrap();
        match announce {
            Announce::Visitor(Some(voucher)) => {
                assert_eq!(
                    voucher.key_hash(network, bitcoin::BlockHash::all_zeros(), &txid),
                    Some(key_hash)
                );
            }
            _ => panic!("expected a visitor voucher"),
        }
    }

    #[tokio::test]
    async fn finished_sessions_do_not_block_new_ones() {
        let sessions = Sessions::default();
        for index in 0..MAX_SESSIONS {
            let job = Arc::new(Mutex::new(Job::new(
                JobStatus::Failed {
                    reason: "done".to_string(),
                },
                PAGE,
            )));
            assert!(sessions.add(format!("done-{index}"), job).await);
        }
        let job = Arc::new(Mutex::new(Job::new(
            JobStatus::Pairing {
                uri: "u".to_string(),
                qr: String::new(),
            },
            PAGE,
        )));
        assert!(sessions.add("new".to_string(), job).await);
        assert!(sessions.get("new").await.is_some());
        assert!(sessions.get("done-0").await.is_none());

        let live = Sessions::default();
        for index in 0..MAX_SESSIONS {
            let job = Arc::new(Mutex::new(Job::new(
                JobStatus::Pairing {
                    uri: "u".to_string(),
                    qr: String::new(),
                },
                PAGE,
            )));
            assert!(live.add(format!("live-{index}"), job).await);
        }
        let over = Arc::new(Mutex::new(Job::new(
            JobStatus::Pairing {
                uri: "u".to_string(),
                qr: String::new(),
            },
            PAGE,
        )));
        assert!(!live.add("over".to_string(), over).await);
    }

    #[tokio::test]
    async fn stale_sessions_are_pruned() {
        let sessions = Sessions::default();
        let job = Arc::new(Mutex::new(Job::new(
            JobStatus::Failed {
                reason: "old".to_string(),
            },
            PAGE,
        )));
        job.lock().await.changed = Instant::now()
            .checked_sub(SESSION_LIFETIME + Duration::from_secs(1))
            .unwrap();
        assert!(sessions.add("old".to_string(), job).await);
        assert!(sessions.get("old").await.is_none());
    }

    #[test]
    fn parse_paths_checks_network_and_bounds_list() {
        let receive = branch_xpub(bitcoin::NetworkKind::Test, [7; 32], 0);
        let main = branch_xpub(bitcoin::NetworkKind::Main, [8; 32], 0);
        let paths = vec![
            serde_json::json!({"name": "receive", "xpub": &receive}),
            serde_json::json!({"name": "missing"}),
            serde_json::json!({"name": "bad", "xpub": "nope"}),
        ];
        let parsed = parse_paths(
            &serde_json::json!({"paths": paths}),
            BitcoinCashNetwork::Chipnet,
        )
        .unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].0, "receive");
        let many: Vec<_> = (0..MAX_PATHS + 4)
            .map(|index| serde_json::json!({"name": format!("extra-{index}"), "xpub": &receive}))
            .collect();
        let parsed = parse_paths(
            &serde_json::json!({"paths": many}),
            BitcoinCashNetwork::Chipnet,
        )
        .unwrap();
        assert_eq!(parsed.len(), MAX_PATHS);
        let mainnet = serde_json::json!({"paths": [{"name": "receive", "xpub": &main}]});
        assert!(parse_paths(&mainnet, BitcoinCashNetwork::Chipnet).is_err());
        assert!(parse_paths(&mainnet, BitcoinCashNetwork::Mainnet).is_ok());
        assert!(
            parse_paths(&serde_json::json!({}), BitcoinCashNetwork::Chipnet)
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn a_claim_ticket_is_checked_and_submitted() {
        let txid = Txid::from_byte_array([0x44; 32]);
        let claim = Claim {
            id: txid,
            fee: 1_000,
            size: 200,
            expiry: 1_234,
        };
        let network = BitcoinCashNetwork::Chipnet;
        let genesis = bitcoin::BlockHash::all_zeros();
        let line = voucher::ticket_text(network, genesis, Purpose::Note, &claim);
        let key = bitcoin::PrivateKey::from_slice(&[0x5e; 32], bitcoin::NetworkKind::Test).unwrap();
        let digest = signed_msg_hash(&line);
        let message = bitcoin::secp256k1::Message::from_digest(digest.to_byte_array());
        let signature = BASE64_STANDARD.encode(
            MessageSignature::new(
                Secp256k1::new().sign_ecdsa_recoverable(&message, &key.inner),
                true,
            )
            .serialize(),
        );
        let pool = fake_pool(None, txid);
        let finish = Finish::Claim {
            claim,
            purpose: Purpose::Note,
            network,
            genesis,
            raw: vec![vec![0xbb]],
        };
        let status = apply_finish(finish, &signature, &pool).await.unwrap();
        assert_eq!(sent(&status), txid);
        let (raw, announce) = pool.submitted.lock().await.take().unwrap();
        assert_eq!(raw, vec![vec![0xbb]]);
        match announce {
            Announce::With(note) => {
                assert!(note.is_signed(network, genesis));
                assert_eq!(note.purpose, Purpose::Note);
            }
            _ => panic!("expected a claim note"),
        }
    }

    /// A pool that takes nothing.
    struct RefusingPool(Refused);

    impl Pool for RefusingPool {
        async fn worth(&self, keys: &[KeyHash]) -> Option<Vec<u64>> {
            Some(vec![42; keys.len()])
        }

        async fn submit(
            &self,
            _raw: Vec<Vec<u8>>,
            _announce: Announce,
        ) -> Result<Submitted, Refused> {
            Err(self.0.clone())
        }
    }

    /// A signature in the form a wallet gives it.
    const SIGNATURE: &str =
        "H/mzy5+5Fm+EooCaer1daNEoxZIySWMG5z0nltbDsTQkXLtxnEbYsx50nq6Jn82QZkuEPAeOX8AiOmb2sIdSs7M=";

    /// The other one may be on its way in private.
    #[tokio::test]
    async fn a_visitor_does_not_read_which_transaction_spends_the_coin() {
        let fixture = fixture();
        let other = format!("{} won the same-block draw", Txid::from_byte_array([7; 32]));
        let pool = RefusingPool(Refused::Held(other));
        let status = apply_finish(voucher_finish(&fixture), SIGNATURE, &pool).await;
        let Ok(JobStatus::Told(Outcome::Refused(refused))) = status else {
            panic!("{status:?}");
        };
        let without_name = "another transaction here spends the same coin";
        assert_eq!(refused, Refused::Held(without_name.to_string()));
    }

    /// The node keeps it with its ticket, so the signing did not fail.
    #[tokio::test]
    async fn a_signed_transaction_without_a_verdict_waits() {
        let fixture = fixture();
        let pool = RefusingPool(Refused::NoVerdict {
            reason: "the tip moved".to_string(),
            kept: true,
        });
        let status = apply_finish(voucher_finish(&fixture), SIGNATURE, &pool).await;
        let Ok(JobStatus::Told(Outcome::Waits { id, reason })) = status else {
            panic!("{status:?}");
        };
        assert_eq!(
            (id, reason.as_deref()),
            (fixture.txid, Some("the tip moved"))
        );
    }

    #[tokio::test]
    async fn a_wallet_without_hdwalletv1_is_refused() {
        let fixture = fixture();
        let pool = fake_pool(None, fixture.txid);
        let result = run_against_wallet(
            &fixture,
            &pool,
            |mut ws, wallet_keys, dapp_public, secret| async move {
                let ready = wallet_ready(
                    &wallet_keys,
                    Some(&secret),
                    serde_json::json!(["other"]),
                    serde_json::json!([]),
                    serde_json::json!({"sign_message": {}}),
                );
                send_gift(&mut ws, &wallet_keys, dapp_public, &ready)
                    .await
                    .unwrap();
                tokio::time::sleep(Duration::from_millis(100)).await;
            },
        )
        .await;
        assert!(
            result
                .unwrap_err()
                .contains("does not offer the WizardConnect HD wallet protocol")
        );
    }

    #[tokio::test]
    async fn a_wallet_without_message_signing_is_refused() {
        let fixture = fixture();
        let pool = fake_pool(None, fixture.txid);
        let result = run_against_wallet(
            &fixture,
            &pool,
            |mut ws, wallet_keys, dapp_public, secret| async move {
                let ready = wallet_ready(
                    &wallet_keys,
                    Some(&secret),
                    serde_json::json!([PROTOCOL]),
                    serde_json::json!([]),
                    serde_json::json!({}),
                );
                send_gift(&mut ws, &wallet_keys, dapp_public, &ready)
                    .await
                    .unwrap();
                tokio::time::sleep(Duration::from_millis(100)).await;
            },
        )
        .await;
        assert!(
            result
                .unwrap_err()
                .contains("does not offer WizardConnect message signing")
        );
    }

    #[tokio::test]
    async fn a_wallet_on_another_network_is_refused() {
        let fixture = fixture();
        let pool = fake_pool(None, fixture.txid);
        let main = branch_xpub(bitcoin::NetworkKind::Main, [0x55; 32], 0);
        let result = run_against_wallet(
            &fixture,
            &pool,
            |mut ws, wallet_keys, dapp_public, secret| async move {
                let ready = full_ready(&wallet_keys, &secret, &main, &main);
                send_gift(&mut ws, &wallet_keys, dapp_public, &ready)
                    .await
                    .unwrap();
                tokio::time::sleep(Duration::from_millis(100)).await;
            },
        )
        .await;
        assert!(result.unwrap_err().contains("another network"));
    }

    #[tokio::test]
    async fn a_wallet_without_share_work_is_refused() {
        let fixture = fixture();
        let pool = fake_pool(Some([0x99; 20]), fixture.txid);
        let receive = branch_xpub(bitcoin::NetworkKind::Test, [0x66; 32], 0);
        let change = branch_xpub(bitcoin::NetworkKind::Test, [0x66; 32], 1);
        let result = run_against_wallet(
            &fixture,
            &pool,
            |mut ws, wallet_keys, dapp_public, secret| async move {
                let ready = full_ready(&wallet_keys, &secret, &receive, &change);
                send_gift(&mut ws, &wallet_keys, dapp_public, &ready)
                    .await
                    .unwrap();
                tokio::time::sleep(Duration::from_millis(100)).await;
            },
        )
        .await;
        assert!(result.unwrap_err().contains("No address with share work"));
    }

    #[tokio::test]
    async fn a_wallet_signature_refusal_is_reported() {
        let fixture = fixture();
        let pool = fake_pool(None, fixture.txid);
        let receive = branch_xpub(bitcoin::NetworkKind::Test, [0x67; 32], 0);
        let change = branch_xpub(bitcoin::NetworkKind::Test, [0x67; 32], 1);
        let result = run_against_wallet(
            &fixture,
            &pool,
            |mut ws, wallet_keys, dapp_public, secret| async move {
                let ready = full_ready(&wallet_keys, &secret, &receive, &change);
                send_gift(&mut ws, &wallet_keys, dapp_public, &ready)
                    .await
                    .unwrap();
                reply_to_sign_request(&mut ws, &wallet_keys, dapp_public, |request| {
                    serde_json::json!({
                        "action": "sign_message_response",
                        "sequence": request["sequence"],
                        "time": unix_now(),
                        "error": "User rejected",
                        "errorCode": "user_rejected",
                    })
                })
                .await;
            },
        )
        .await;
        assert!(
            result
                .unwrap_err()
                .contains("The wallet did not sign: User rejected")
        );
    }

    #[tokio::test]
    async fn a_wallet_disconnect_is_reported() {
        let fixture = fixture();
        let pool = fake_pool(None, fixture.txid);
        let receive = branch_xpub(bitcoin::NetworkKind::Test, [0x68; 32], 0);
        let change = branch_xpub(bitcoin::NetworkKind::Test, [0x68; 32], 1);
        let result = run_against_wallet(
            &fixture,
            &pool,
            |mut ws, wallet_keys, dapp_public, secret| async move {
                let ready = full_ready(&wallet_keys, &secret, &receive, &change);
                send_gift(&mut ws, &wallet_keys, dapp_public, &ready)
                    .await
                    .unwrap();
                reply_to_sign_request(&mut ws, &wallet_keys, dapp_public, |_| {
                    serde_json::json!({
                        "action": "disconnect",
                        "reason": "user_disconnect",
                        "message": "User closed the wallet",
                        "time": unix_now(),
                    })
                })
                .await;
            },
        )
        .await;
        assert!(
            result
                .unwrap_err()
                .contains("The wallet disconnected (user_disconnect): User closed the wallet")
        );
    }

    #[tokio::test]
    async fn a_relay_subscription_refusal_is_reported() {
        let fixture = fixture();
        let pool = fake_pool(None, fixture.txid);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let relay = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let frame = ws.next().await.unwrap().unwrap();
            let WsMessage::Text(text) = frame else {
                panic!("expected a text frame");
            };
            let message: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert_eq!(message[0], "REQ");
            let subscription = message[1].as_str().unwrap();
            let closed = serde_json::json!(["CLOSED", subscription, "blocked"]).to_string();
            ws.send(WsMessage::Text(closed.into())).await.unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
        });
        let job = Arc::new(Mutex::new(Job::new(
            JobStatus::Pairing {
                uri: "wiz://?p=q&s=q".to_string(),
                qr: String::new(),
            },
            PAGE,
        )));
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            run_session(
                &job,
                &fixture.credentials,
                &fixture.line,
                voucher_finish(&fixture),
                &pool,
                &relay_at(addr),
            ),
        )
        .await
        .expect("session finishes");
        relay.abort();
        assert!(
            result
                .unwrap_err()
                .contains("refused the subscription: blocked")
        );
    }

    #[test]
    fn a_status_page_has_no_script_and_refreshes_only_while_live() {
        let site = crate::api::dashboard::pages::Site {
            network: "Bitcoin Cash chipnet".to_string(),
            badge: "chipnet".to_string(),
            auth: false,
            sv2_port: None,
            sv2_pubkey: None,
        };
        let uri = "wiz://?p=q&s=q".to_string();
        let job = Job::new(
            JobStatus::Pairing {
                uri: uri.clone(),
                qr: qr_svg(&uri),
            },
            PAGE,
        );
        let page = job_page(&site, &job).into_string();
        assert!(page.contains("wiz://?p=q&amp;s=q"));
        assert!(page.contains("<svg"));
        assert!(page.contains("http-equiv=\"refresh\""));
        assert!(!page.contains("<script"));
        let done = Job::new(
            JobStatus::Failed {
                reason: "no shares".to_string(),
            },
            PAGE,
        );
        let page = job_page(&site, &done).into_string();
        assert!(!page.contains("http-equiv=\"refresh\""));
        assert!(page.contains("no shares"));
        let connecting = Job::new(
            JobStatus::Connecting {
                wallet: "Test wallet".to_string(),
            },
            PAGE,
        );
        let page = job_page(&site, &connecting).into_string();
        assert!(page.contains("Test wallet"));
        assert!(page.contains("Waiting for the wallet"));
        assert!(!page.contains("<script"));
        let signing = Job::new(
            JobStatus::Signing {
                wallet: "Test wallet".to_string(),
                address: "bchtest:qtest".to_string(),
            },
            PAGE,
        );
        let page = job_page(&site, &signing).into_string();
        assert!(page.contains("bchtest:qtest"));
        assert!(page.contains("Approve the signature request"));
        assert!(!page.contains("<script"));
    }
}
