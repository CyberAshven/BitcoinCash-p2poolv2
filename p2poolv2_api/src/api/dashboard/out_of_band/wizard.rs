// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! WizardConnect in Rust: a server-side dapp session that pairs with a BCH
//! wallet over the WizardConnect Nostr relay, derives the wallet's addresses
//! from its `hdwalletv1` xpubs, asks the wallet to sign the ticket line with
//! `sign_message_request`, checks the recovered key has share work, and
//! submits the transaction with the existing out-of-band service. For a
//! miner's login ([`login`]) it ends once it has the addresses.
//!
//! The browser connects to no relay and runs no script. The node renders the
//! pairing URI and QR, and the status page reloads itself until the wallet
//! answers.

pub(crate) use super::connector::JobStatus;
use super::connector::{
    ICON_URL, Job, Sessions as StatusSessions, WalletRelay, random_bytes, send, status_page_for,
    token, unix_now,
};
#[cfg(test)]
use super::connector::{job_page, relay_at};
use super::login;
use super::{FORM, PAGE, Way, told};
use crate::api::dashboard::DashboardState;
use crate::api::dashboard::pages::HELP;
use crate::api::endpoints::out_of_band::OutOfBand;
use crate::api::server::WebOptions;
use axum::Extension;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Uri};
use axum::response::Response;
use base64::Engine;
use bitcoin::Txid;
use bitcoin::bip32::{ChildNumber, Xpub};
use bitcoin::consensus::serialize;
use bitcoin::hashes::{Hash, hash160};
use bitcoin::secp256k1::Secp256k1;
use bitcoin::sign_message::{MessageSignature, signed_msg_hash};
use futures::StreamExt;
use nostr::nips::nip59::{GiftWrapBuilder, UnwrappedGift};
use nostr::prelude::{
    Event, EventBuilder, FinalizeEvent, FinalizeUnsignedEvent, Keys, Kind, PublicKey, Tag,
    Timestamp, UnsignedEvent,
};
use p2poolv2_lib::address::bch_share::BchShareAddress;
use p2poolv2_lib::config::BitcoinCashNetwork;
use p2poolv2_lib::node::relay_socket::RelaySocket;
use p2poolv2_lib::out_of_band::note::{Claim, KeyHash, Purpose, SignedClaim};
use p2poolv2_lib::out_of_band::notes::{Announce, NotesHandle, NotesStatus, Submitted};
use p2poolv2_lib::out_of_band::payload::Payload;
use p2poolv2_lib::out_of_band::service::Refused;
use p2poolv2_lib::out_of_band::voucher::{self, Voucher};
use qrcodegen::{QrCode, QrCodeEcc};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::time::{Instant, timeout, timeout_at};
use tokio_tungstenite::tungstenite::{Error as WsError, Message as WsMessage};
use tracing::debug;

/// The relays of a `wiz://` URI that names none. A wallet uses both, so this
/// node needs only one of them.
const RELAY_URLS: [&str; 2] = [
    "wss://relay.riften.net:443",
    "wss://relay.cauldron.quest:443",
];

/// The protocol selected with an `hdwalletv1` wallet.
const PROTOCOL: &str = "hdwalletv1";

/// The path of a wallet's addresses for payments from others.
const RECEIVE_PATH: &str = "receive";

/// The protocol's reason for a pairing that one side ends by choice.
const USER_DISCONNECT: &str = "user_disconnect";

/// How many addresses to derive on each chain-level xpub to look for share
/// work. WizardConnect's `hdwalletv1` sends the receive/change chain xpub
/// (`m/44'/145'/0'/0` and `/1`), so each normal child index is an address.
const ADDRESSES_PER_PATH: u32 = 100;

/// Why a wallet that connected cannot sign a ticket.
pub(super) const NO_SHARE_WORK: &str = "No address with share work in the last week was found in this wallet. A share counts from about 17 minutes after it was found. Check that the wallet is the one that owns your p2pool: share address, or go back and sign the line by copy and paste.";

/// How long a pairing or signing request may wait for the wallet.
const PAIRING_WAIT: Duration = Duration::from_secs(10 * 60);
const SIGNING_WAIT: Duration = Duration::from_secs(5 * 60);

/// The most xpub paths to read from one wallet handshake.
const MAX_PATHS: usize = 16;

/// How often to ping the wallet while waiting for it.
const PING_INTERVAL: Duration = Duration::from_secs(20);

/// How long the relay may take to confirm the last message of a connection.
const LAST_WORD_WAIT: Duration = Duration::from_secs(5);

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

/// What a wallet is connected for.
#[derive(Debug, Clone)]
pub(super) enum Errand {
    /// Its signature of `line`, with which a transaction goes to the pool.
    Ticket { line: String, finish: Finish },
    /// The addresses of a miner's login.
    Login(BitcoinCashNetwork),
}

impl Errand {
    pub(super) fn network(&self) -> BitcoinCashNetwork {
        match self {
            Self::Ticket { finish, .. } => finish.network(),
            Self::Login(network) => *network,
        }
    }

    pub(super) fn needs_signature(&self) -> bool {
        matches!(self, Self::Ticket { .. })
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

    /// Whether `secret` is this one, in hex.
    fn is_secret(&self, secret: &serde_json::Value) -> bool {
        secret
            .as_str()
            .is_some_and(|secret| secret.eq_ignore_ascii_case(&hex::encode(self.secret)))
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

/// A pairing: what this node made for it and, once it answered, the wallet.
/// An operator's is kept in memory, so the next ticket does not need a QR
/// code.
#[derive(Debug, Clone)]
struct Pairing {
    credentials: Credentials,
    wallet: Option<Wallet>,
}

impl Pairing {
    /// One that no wallet has answered yet.
    fn new() -> Self {
        Self {
            credentials: Credentials::random(),
            wallet: None,
        }
    }

    /// Whether `other` is this pairing, at whatever stage.
    fn is(&self, other: &Self) -> bool {
        self.credentials.keys.public_key() == other.credentials.keys.public_key()
    }

    /// The protocol message in `gift`, if it is from this pairing's wallet and
    /// not a replay. The first wallet that names the secret becomes that wallet.
    fn accept(&mut self, gift: &UnwrappedGift) -> Option<serde_json::Value> {
        if gift.rumor.kind != Kind::Custom(14) || gift.rumor.pubkey != gift.sender {
            return None;
        }
        let message: serde_json::Value = serde_json::from_str(&gift.rumor.content).ok()?;
        let time = envelope_time(&message)?;
        let is_ready = message["action"] == "wallet_ready";
        if is_ready && message["public_key"] != gift.sender.to_hex() {
            return None;
        }
        let is_from_the_wallet = match &self.wallet {
            Some(wallet) => gift.sender == wallet.key && time >= wallet.read_to,
            // The pairing secret is checked only while unpaired, before the
            // wallet's relay key is pinned.
            None => {
                is_ready
                    && self.credentials.is_secret(&message["secret"])
                    && time >= unix_now().saturating_sub(CLOCK_SKEW)
            }
        };
        if !is_from_the_wallet {
            return None;
        }
        let wallet = self.wallet.get_or_insert_with(|| Wallet {
            key: gift.sender,
            name: "wallet".to_string(),
            paths: Vec::new(),
            read_to: time,
        });
        wallet.read_to = time;
        Some(message)
    }
}

/// A wallet that answered a pairing.
#[derive(Debug, Clone)]
struct Wallet {
    /// Its key on the relay.
    key: PublicKey,
    name: String,
    /// The paths it shares, with the xpub of each.
    paths: Vec<(String, Xpub)>,
    /// When it sent the newest message read so far, by its own clock. A later
    /// one is news however long it lay at the relay: the wallet may have ended
    /// the pairing while no session listened.
    read_to: u64,
}

/// The status sessions and optional paired wallet for this node's
/// WizardConnect connector.
#[derive(Clone, Default)]
pub(crate) struct Sessions {
    jobs: StatusSessions,
    paired: Arc<Mutex<Option<Pairing>>>,
}

impl Sessions {
    fn jobs(&self) -> &StatusSessions {
        &self.jobs
    }

    async fn saved(&self) -> Option<Pairing> {
        self.paired.lock().await.clone()
    }

    /// Keep `pairing` for the operator's next ticket. Returns false when no
    /// wallet answered it, another is kept already, or it `was_kept` and a
    /// session beside this one has dropped it.
    async fn keep(&self, pairing: &Pairing, was_kept: bool) -> bool {
        let mut paired = self.paired.lock().await;
        let has_room = match paired.as_ref() {
            Some(kept) => kept.is(pairing),
            None => !was_kept,
        };
        let is_kept = has_room && pairing.wallet.is_some();
        if is_kept {
            *paired = Some(pairing.clone());
        }
        is_kept
    }

    /// Drop `pairing`, if it is the one kept.
    async fn forget(&self, pairing: &Pairing) {
        self.paired.lock().await.take_if(|kept| kept.is(pairing));
    }

    #[cfg(test)]
    pub(crate) async fn get(&self, token: &str) -> Option<Job> {
        self.jobs.get(token).await
    }

    /// Keep a wallet that an operator signed a ticket with.
    #[cfg(test)]
    pub(crate) async fn keep_for_test(&self) {
        let pairing = Pairing {
            credentials: Credentials::random(),
            wallet: Some(Wallet {
                key: Keys::generate().public_key(),
                name: "The operator's wallet".to_string(),
                paths: Vec::new(),
                read_to: unix_now(),
            }),
        };
        assert!(self.keep(&pairing, false).await);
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
    let errand = Errand::Ticket { line, finish };
    spawn_session(out_of_band, token(), errand, FORM, true).await
}

/// What the node knows of the pool, once it has counted the shares of the
/// last week. Before that, nobody seems to own any.
async fn counted_status(out_of_band: &OutOfBand) -> Result<NotesStatus, String> {
    let status = out_of_band
        .notes
        .status()
        .await
        .ok_or_else(|| "The out-of-band service has stopped.".to_string())?;
    if !status.work_counted {
        return Err(
            "This node is still counting the shares of the last week. That takes a few minutes after its start, and longer in a pool that finds few shares."
                .to_string(),
        );
    }
    Ok(status)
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
    let status = counted_status(out_of_band).await?;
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
    let errand = Errand::Ticket { line, finish };
    spawn_session(out_of_band, token(), errand, PAGE, false).await
}

/// Start a WizardConnect session that reads the addresses of a miner's login.
/// Returns the session token.
pub(crate) async fn start_login(
    out_of_band: &OutOfBand,
    network: BitcoinCashNetwork,
) -> Result<String, String> {
    let errand = prepare_login(out_of_band, network).await?;
    spawn_session(out_of_band, token(), errand, HELP, false).await
}

/// What a connector needs to read the addresses of a miner's login. A node
/// that has not counted the shares would name a new owner for a miner who has
/// some.
pub(super) async fn prepare_login(
    out_of_band: &OutOfBand,
    network: BitcoinCashNetwork,
) -> Result<Errand, String> {
    counted_status(out_of_band)
        .await
        .map_err(|reason| format!("{reason} You can type the two addresses in instead."))?;
    Ok(Errand::Login(network))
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
    let errand = Errand::Ticket { line, finish };
    spawn_session(out_of_band, token(), errand, PAGE, false).await
}

/// What a connector needs to ask the wallet to sign a visitor's voucher line.
pub(super) async fn prepare_visitor(
    out_of_band: &OutOfBand,
    transactions: &str,
    network: BitcoinCashNetwork,
) -> Result<(String, Finish), String> {
    let payload = parse_payload(transactions)?;
    let status = counted_status(out_of_band).await?;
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
    errand: Errand,
    back: &'static str,
    reuse: bool,
) -> Result<String, String> {
    let saved = if reuse {
        out_of_band.wizard.saved().await
    } else {
        None
    };
    let pairing = saved.unwrap_or_else(Pairing::new);
    let initial = match &pairing.wallet {
        Some(wallet) => JobStatus::Connecting {
            wallet: wallet.name.clone(),
        },
        None => {
            let uri = pairing.credentials.uri();
            let qr = qr_svg(&qr_uri(&uri));
            JobStatus::Pairing { uri, qr }
        }
    };
    let job = Arc::new(Mutex::new(Job::new(initial, back)));
    let shown = job.clone();
    let notes = out_of_band.notes.clone();
    let keep = reuse.then(|| out_of_band.wizard.clone());
    let relays = RELAY_URLS.map(|url| WalletRelay {
        url: url.to_string(),
        proxy: out_of_band.wallet_relay_proxy.clone(),
    });
    let work = async move {
        run_session(&shown, pairing, errand, &notes, &relays, keep.as_ref()).await;
    };
    let sessions = out_of_band.wizard.jobs();
    sessions.start(token.clone(), job, reuse, work).await?;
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

    /// The place in `keys` of the one with the most share work in the last
    /// week, if any has some.
    async fn most_worth(&self, keys: &[KeyHash]) -> Result<Option<usize>, String> {
        let worths = self
            .worth(keys)
            .await
            .ok_or_else(|| "The out-of-band service has stopped.".to_string())?;
        let with_work = worths.iter().enumerate().filter(|(_, worth)| **worth > 0);
        Ok(with_work
            .max_by_key(|(_, worth)| **worth)
            .map(|(place, _)| place))
    }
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

/// The node's part of the handshake.
fn dapp_ready() -> serde_json::Value {
    serde_json::json!({
        "action": "dapp_ready",
        "supported_protocols": [PROTOCOL],
        "selected_protocol": PROTOCOL,
        "wallet_discovered": true,
        "dapp_name": "P2Poolv2",
        "dapp_icon": ICON_URL,
        "time": unix_now(),
    })
}

/// The number of a new request. A wallet answers by it, and two sessions may
/// share the wallet, so no number is used twice.
fn next_sequence() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let by_the_clock = ((unix_now() % 1_000_000_000) + 1) * 2;
    NEXT.fetch_max(by_the_clock, Ordering::Relaxed);
    NEXT.fetch_add(2, Ordering::Relaxed)
}

/// The end that the wallet gave the pairing with `disconnect`.
fn left(disconnect: &serde_json::Value) -> Stop {
    let reason = disconnect["reason"].as_str().unwrap_or(USER_DISCONNECT);
    let detail = disconnect["message"]
        .as_str()
        .map(|message| format!(": {}", message.trim_end_matches('.')))
        .unwrap_or_default();
    Stop::Left(format!(
        "The wallet disconnected ({reason}){detail}. Start again to connect it anew."
    ))
}

/// The signature a wallet is asked for.
struct Asked {
    /// The key that owns the shares, and where the wallet finds it.
    key: KeyHash,
    path: String,
    address_index: u32,
    /// Names the request. It stays the same when the request is sent again.
    sequence: u64,
    until: Instant,
}

impl Asked {
    /// The `sign_message_request` for `line`.
    fn request(&self, line: &str) -> serde_json::Value {
        serde_json::json!({
            "action": "sign_message_request",
            "sequence": self.sequence,
            "time": unix_now(),
            "message": line,
            "userPrompt": "Sign the P2Pool ticket for your transaction",
            "path": self.path,
            "addressIndex": self.address_index,
            "scheme": "bitcoin_signed_message",
        })
    }

    /// Takes the request back.
    fn cancel(&self) -> serde_json::Value {
        serde_json::json!({
            "action": "sign_cancel",
            "sequence": self.sequence,
            "reason": "The P2Pool session timed out",
            "time": unix_now(),
        })
    }

    /// The signature of `line` in the wallet's `response`, by the key that was
    /// asked for it.
    fn signature<'a>(&self, line: &str, response: &'a serde_json::Value) -> Result<&'a str, Stop> {
        if let Some(error) = response["error"].as_str() {
            let advice = if response["errorCode"] == "already_answered" {
                " Start again to ask for a new signature."
            } else {
                ""
            };
            return Err(Stop::Failed(format!(
                "The wallet did not sign: {error}{advice}"
            )));
        }
        let signature = response["signature"]
            .as_str()
            .ok_or_else(|| Stop::unfit("The wallet sent no signature."))?;
        let public_key = response["publicKey"]
            .as_str()
            .ok_or_else(|| Stop::unfit("The wallet sent no public key."))?;
        verify_response(line, signature, public_key, &self.key).map_err(Stop::unfit)?;
        Ok(signature)
    }
}

/// Why a session ended without a signature, and what that says of its pairing.
#[derive(Debug)]
pub(super) enum Stop {
    /// This try failed, and the pairing is as good as before.
    Failed(String),
    /// The pairing is of no use here. The wallet is told so, with the
    /// protocol's `code`.
    Unfit { code: &'static str, reason: String },
    /// The wallet ended the pairing.
    Left(String),
}

impl Stop {
    pub(super) fn unfit(reason: impl Into<String>) -> Self {
        Self::Unfit {
            code: USER_DISCONNECT,
            reason: reason.into(),
        }
    }

    pub(super) fn into_reason(self) -> String {
        match self {
            Self::Failed(reason) | Self::Unfit { reason, .. } | Self::Left(reason) => reason,
        }
    }
}

impl From<String> for Stop {
    fn from(reason: String) -> Self {
        Self::Failed(reason)
    }
}

/// Run a session to its end, show that end on its page, and end the pairing at
/// the wallet too, unless `keep` holds it for the operator's next ticket.
async fn run_session<P: Pool>(
    job: &Mutex<Job>,
    pairing: Pairing,
    errand: Errand,
    pool: &P,
    relays: &[WalletRelay],
    keep: Option<&Sessions>,
) {
    let was_kept = pairing.wallet.is_some();
    let mut connection = match Connection::open(relays, pairing).await {
        Ok(connection) => connection,
        Err(reason) => {
            job.lock().await.show(JobStatus::Failed { reason });
            return;
        }
    };
    let ended = connection.run(job, errand, pool).await;
    let is_good = matches!(ended, Ok(_) | Err(Stop::Failed(_)));
    let is_kept = match keep {
        Some(sessions) if is_good => sessions.keep(&connection.pairing, was_kept).await,
        Some(sessions) => {
            sessions.forget(&connection.pairing).await;
            false
        }
        None => false,
    };
    let (status, goodbye) = match ended {
        Ok(status) => {
            let done = "This connection has done its work.";
            (status, Some((USER_DISCONNECT, done.to_string())))
        }
        Err(Stop::Failed(reason)) => {
            let status = JobStatus::Failed {
                reason: reason.clone(),
            };
            (status, Some((USER_DISCONNECT, reason)))
        }
        Err(Stop::Unfit { code, reason }) => {
            let status = JobStatus::Failed {
                reason: reason.clone(),
            };
            (status, Some((code, reason)))
        }
        Err(Stop::Left(reason)) => (JobStatus::Failed { reason }, None),
    };
    job.lock().await.show(status);
    if let Some((code, message)) = goodbye
        && connection.pairing.wallet.is_some()
        && !is_kept
    {
        let disconnect = serde_json::json!({
            "action": "disconnect",
            "reason": code,
            "message": message,
            "time": unix_now(),
        });
        connection.send_last(&disconnect).await;
    }
}

/// This node's end of a pairing, connected to the relay.
struct Connection {
    ws: RelaySocket,
    pairing: Pairing,
    subscription: String,
    ping_due: Instant,
    /// How far this node had read a wallet it knew before it connected.
    read_before: Option<u64>,
}

impl Connection {
    /// Connect to one of `relays` and subscribe to what is sent to `pairing`.
    async fn open(relays: &[WalletRelay], pairing: Pairing) -> Result<Self, String> {
        let mut ws = first_reached(relays)
            .await
            .map_err(|error| format!("Could not reach the WizardConnect relay: {error}"))?;
        let subscription = format!("p2pool-{}", token());
        // NIP-59 randomizes the gift wrap's created_at, so a relay-side `since`
        // filter would drop live messages. The envelope's own `time` is the
        // replay cutoff, with CLOCK_SKEW tolerance for the wallet's clock.
        let filter = serde_json::json!({
            "kinds": [1059],
            "#p": [pairing.credentials.keys.public_key().to_hex()],
        });
        let request = serde_json::json!(["REQ", subscription, filter]).to_string();
        send(&mut ws, request)
            .await
            .map_err(|error| format!("Could not subscribe on the WizardConnect relay: {error}"))?;
        Ok(Self {
            ws,
            read_before: pairing.wallet.as_ref().map(|wallet| wallet.read_to),
            pairing,
            subscription,
            ping_due: Instant::now() + PING_INTERVAL,
        })
    }

    /// Pair with the wallet, or find it again, and do the `errand` with it.
    async fn run<P: Pool>(
        &mut self,
        job: &Mutex<Job>,
        errand: Errand,
        pool: &P,
    ) -> Result<JobStatus, Stop> {
        if self.pairing.wallet.is_some() {
            self.send(&dapp_ready()).await?;
        } else {
            self.pair(job, &errand).await?;
        }
        match errand {
            Errand::Ticket { line, finish } => self.sign(job, &line, finish, pool).await,
            Errand::Login(network) => self.login(network, pool).await,
        }
    }

    /// Wait until the wallet has shared the xpubs of its paths.
    async fn pair(&mut self, job: &Mutex<Job>, errand: &Errand) -> Result<(), Stop> {
        let until = Instant::now() + PAIRING_WAIT;
        while let Some(message) = self.next(until).await? {
            if message["action"] == "wallet_ready" && self.greet(job, &message, errand).await? {
                return Ok(());
            }
        }
        self.wallet()?;
        Err(Stop::unfit(
            "The wallet did not share any usable public keys. Update the wallet, or go back and do it by copy and paste.",
        ))
    }

    /// Learn from the wallet's `ready` who it is, and answer it. Returns whether
    /// it shared the xpubs of its paths.
    async fn greet(
        &mut self,
        job: &Mutex<Job>,
        ready: &serde_json::Value,
        errand: &Errand,
    ) -> Result<bool, Stop> {
        let offers_protocol = ready["supported_protocols"]
            .as_array()
            .is_some_and(|protocols| protocols.iter().any(|protocol| protocol == PROTOCOL));
        if !offers_protocol {
            return Err(Stop::Unfit {
                code: "protocol_mismatch",
                reason: "This wallet does not offer the WizardConnect HD wallet protocol."
                    .to_string(),
            });
        }
        let session = ready["session"]
            .get(PROTOCOL)
            .ok_or_else(|| Stop::unfit("The wallet sent no hdwalletv1 session data."))?;
        if errand.needs_signature() && !offers_message_signing(session) {
            return Err(Stop::unfit(
                "This wallet does not offer WizardConnect message signing (sign_message). Update the wallet, or go back and sign the line by copy and paste.",
            ));
        }
        let paths = parse_paths(session, errand.network()).map_err(Stop::unfit)?;
        // Some wallets send wallet_ready twice, with empty
        // xpubs first; wait for a later ready to carry them.
        let has_paths = !paths.is_empty();
        if let Some(wallet) = &mut self.pairing.wallet {
            wallet.paths = paths;
            if let Some(name) = ready["wallet_name"].as_str() {
                wallet.name = name.to_string();
            }
        }
        let wallet = self.wallet()?.name.clone();
        job.lock().await.show(JobStatus::Connecting { wallet });
        self.send(&dapp_ready()).await?;
        Ok(has_paths)
    }

    /// Have the wallet's share address sign `line`, and hand the transaction to
    /// the pool.
    async fn sign<P: Pool>(
        &mut self,
        job: &Mutex<Job>,
        line: &str,
        finish: Finish,
        pool: &P,
    ) -> Result<JobStatus, Stop> {
        let asked = self.ask(job, line, finish.network(), pool).await?;
        while let Some(message) = self.next(asked.until).await? {
            if message["action"] == "wallet_ready" {
                // The wallet reconnected while the request was open:
                // re-send it with a fresh time and the same sequence.
                self.send(&dapp_ready()).await?;
                self.send(&asked.request(line)).await?;
            }
            if message["action"] == "sign_message_response" && message["sequence"] == asked.sequence
            {
                let signature = asked.signature(line, &message)?;
                return Ok(apply_finish(finish, signature, pool).await?);
            }
        }
        self.send_last(&asked.cancel()).await;
        Err(self.unanswered())
    }

    /// Find the wallet's address with share work and ask for its signature of
    /// `line`.
    async fn ask<P: Pool>(
        &mut self,
        job: &Mutex<Job>,
        line: &str,
        network: BitcoinCashNetwork,
        pool: &P,
    ) -> Result<Asked, Stop> {
        let wallet = self.wallet()?;
        let address = find_share_address(&wallet.paths, pool).await?;
        job.lock().await.show(JobStatus::Signing {
            wallet: wallet.name.clone(),
            address: BchShareAddress::new(network.share_network(), address.key).encode(),
        });
        let asked = Asked {
            key: address.key,
            path: address.path.to_string(),
            address_index: address.index,
            sequence: next_sequence(),
            until: Instant::now() + SIGNING_WAIT,
        };
        self.send(&asked.request(line)).await?;
        Ok(asked)
    }

    /// The miner's login that the wallet's addresses make.
    async fn login<P: Pool>(
        &self,
        network: BitcoinCashNetwork,
        pool: &P,
    ) -> Result<JobStatus, Stop> {
        let addresses = addresses(&self.wallet()?.paths);
        let receiving: Vec<KeyHash> = addresses
            .iter()
            .filter(|address| address.path == RECEIVE_PATH)
            .map(|address| address.key)
            .collect();
        Ok(login::from_wallet(&keys_of(&addresses), &receiving, network, pool).await?)
    }

    /// The end of a request that waited in vain. A wallet that was known before
    /// and said nothing since, not even to a ping, may have lost the pairing.
    fn unanswered(&self) -> Stop {
        let reason = "The wallet did not answer the signing request in time. Open the wallet, check its WizardConnect connection, and try again.";
        let read_to = self.pairing.wallet.as_ref().map(|wallet| wallet.read_to);
        if self.read_before == read_to {
            Stop::unfit(reason)
        } else {
            Stop::Failed(reason.to_string())
        }
    }

    /// The wallet, once it has answered.
    fn wallet(&self) -> Result<&Wallet, Stop> {
        self.pairing.wallet.as_ref().ok_or_else(|| {
            Stop::Failed("The wallet did not answer in time. Open the wallet, check its WizardConnect connection, and try again.".to_string())
        })
    }

    /// The wallet's next message, or `None` when there is none until `until`.
    /// The two sides ping each other meanwhile.
    async fn next(&mut self, until: Instant) -> Result<Option<serde_json::Value>, Stop> {
        while Instant::now() < until {
            let wake = self.ping().await?.min(until);
            if let Ok(frame) = timeout_at(wake, self.ws.next()).await
                && let Some(message) = self.read(frame).await?
            {
                return Ok(Some(message));
            }
        }
        Ok(None)
    }

    /// Ping the wallet if that is due. Returns when it is due next.
    async fn ping(&mut self) -> Result<Instant, Stop> {
        let now = Instant::now();
        if now >= self.ping_due {
            self.ping_due = now + PING_INTERVAL;
            if self.pairing.wallet.is_some() {
                let ping = serde_json::json!({"action": "ping", "time": unix_now()});
                self.send(&ping).await?;
            }
        }
        Ok(self.ping_due)
    }

    /// What `frame` brings from the wallet, apart from a ping, which is
    /// answered.
    async fn read(
        &mut self,
        frame: Option<Result<WsMessage, WsError>>,
    ) -> Result<Option<serde_json::Value>, Stop> {
        let frame = frame
            .ok_or_else(|| "The WizardConnect relay closed the connection.".to_string())?
            .map_err(|error| format!("The WizardConnect relay connection failed: {error}"))?;
        let WsMessage::Text(text) = frame else {
            return Ok(None);
        };
        let Ok(message) = serde_json::from_str::<serde_json::Value>(&text) else {
            return Ok(None);
        };
        if message[0] == "CLOSED" && message[1] == self.subscription {
            let reason = message[2]
                .as_str()
                .unwrap_or("the relay refused the subscription");
            return Err(Stop::Failed(format!(
                "The WizardConnect relay refused the subscription: {reason}"
            )));
        }
        let gift = (message[0] == "EVENT")
            .then(|| self.open_gift(&message[2]))
            .flatten();
        let Some(message) = gift.and_then(|gift| self.pairing.accept(&gift)) else {
            return Ok(None);
        };
        match message["action"].as_str() {
            Some("disconnect") => Err(left(&message)),
            Some("ping") => {
                let pong = serde_json::json!({"action": "pong", "time": unix_now()});
                self.send(&pong).await?;
                Ok(None)
            }
            _ => Ok(Some(message)),
        }
    }

    /// The gift in the relay's `event`, if this pairing can open it.
    fn open_gift(&self, event: &serde_json::Value) -> Option<UnwrappedGift> {
        let event: Event = serde_json::from_value(event.clone()).ok()?;
        UnwrappedGift::from_gift_wrap(&self.pairing.credentials.keys, &event)
            .inspect_err(|error| debug!("Dropping unreadable WizardConnect gift wrap: {error}"))
            .ok()
    }

    /// Publish `message` to the wallet. Returns the event's id, which the
    /// relay's receipt names.
    async fn send(&mut self, message: &serde_json::Value) -> Result<String, Stop> {
        let wallet = self.wallet()?.key;
        let keys = &self.pairing.credentials.keys;
        Ok(send_gift(&mut self.ws, keys, wallet, message).await?)
    }

    /// Send the last `message` on this connection and stay until the relay has
    /// it: what is still on its way when a connection closes is lost.
    async fn send_last(&mut self, message: &serde_json::Value) {
        let sent = timeout(LAST_WORD_WAIT, async {
            let id = self.send(message).await?;
            self.receipt(&id).await
        });
        match sent.await {
            Ok(Ok(())) => {}
            Ok(Err(stop)) => debug!("The last WizardConnect message was lost: {stop:?}"),
            Err(_) => debug!("The WizardConnect relay did not confirm the last message"),
        }
    }

    /// Wait until the relay confirms the event `id`.
    async fn receipt(&mut self, id: &str) -> Result<(), Stop> {
        while let Some(frame) = self.ws.next().await {
            let frame = frame.map_err(|error| error.to_string())?;
            if is_receipt(&frame, id) {
                return Ok(());
            }
        }
        Err(Stop::Failed("the relay closed the connection".to_string()))
    }
}

/// A connection to the first of `relays` that can be reached.
async fn first_reached(relays: &[WalletRelay]) -> Result<RelaySocket, String> {
    let mut reached = Err("no relay is known".to_string());
    for relay in relays {
        if reached.is_err() {
            reached = relay.connect().await;
        }
    }
    reached
}

/// An address of a wallet: its key, and where the wallet finds it.
struct WalletAddress<'a> {
    key: KeyHash,
    path: &'a str,
    index: u32,
}

/// The first addresses of each of `paths`. Each xpub is the chain-level node
/// WizardConnect shares; children `0..ADDRESSES_PER_PATH` are the unhardened
/// address indices, hashed as compressed public keys like `bch_htlc`.
fn addresses(paths: &[(String, Xpub)]) -> Vec<WalletAddress<'_>> {
    let secp = Secp256k1::verification_only();
    let mut addresses = Vec::with_capacity(paths.len() * ADDRESSES_PER_PATH as usize);
    for (path, xpub) in paths {
        for index in 0..ADDRESSES_PER_PATH {
            if let Ok(derived) = xpub.derive_pub(&secp, &[ChildNumber::Normal { index }]) {
                let key = hash160::Hash::hash(&derived.public_key.serialize()).to_byte_array();
                addresses.push(WalletAddress { key, path, index });
            }
        }
    }
    addresses
}

fn keys_of(addresses: &[WalletAddress]) -> Vec<KeyHash> {
    addresses.iter().map(|address| address.key).collect()
}

/// The address of `paths` with the most share work in the last week.
async fn find_share_address<'a, P: Pool>(
    paths: &'a [(String, Xpub)],
    pool: &P,
) -> Result<WalletAddress<'a>, Stop> {
    let mut addresses = addresses(paths);
    let place = pool
        .most_worth(&keys_of(&addresses))
        .await?
        .ok_or_else(|| Stop::unfit(NO_SHARE_WORK))?;
    Ok(addresses.swap_remove(place))
}

/// One WizardConnect protocol message in a NIP-59 gift wrap.
fn wrap(keys: &Keys, receiver: PublicKey, message: &serde_json::Value) -> Result<Event, String> {
    let content = serde_json::to_string(message).map_err(|error| error.to_string())?;
    let rumor: UnsignedEvent = EventBuilder::new(Kind::Custom(14), content)
        .tag(Tag::public_key(receiver))
        .custom_created_at(Timestamp::now())
        .finalize_unsigned(keys.public_key());
    GiftWrapBuilder::new(receiver, rumor)
        .finalize(keys)
        .map_err(|error| error.to_string())
}

/// Publish one WizardConnect protocol message. Returns the event's id, which
/// the relay's receipt names.
async fn send_gift(
    ws: &mut RelaySocket,
    keys: &Keys,
    receiver: PublicKey,
    message: &serde_json::Value,
) -> Result<String, String> {
    let wrapped = wrap(keys, receiver, message)?;
    let frame = serde_json::to_string(&serde_json::json!(["EVENT", wrapped]))
        .map_err(|error| error.to_string())?;
    send(ws, frame)
        .await
        .map_err(|error| format!("Could not send to the WizardConnect relay: {error}"))?;
    Ok(wrapped.id.to_hex())
}

/// Whether `frame` is the relay's answer to the event `id`.
fn is_receipt(frame: &WsMessage, id: &str) -> bool {
    let WsMessage::Text(text) = frame else {
        return false;
    };
    serde_json::from_str::<serde_json::Value>(text)
        .is_ok_and(|message| message[0] == "OK" && message[1] == id)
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
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    let sessions = dashboard
        .app
        .out_of_band
        .as_ref()
        .map(|out| out.wizard.jobs());
    status_page_for(&dashboard, &web, &uri, &headers, sessions, &token).await
}

#[cfg(test)]
mod tests {
    use super::super::Outcome;
    use super::super::login::assert_login;
    use super::*;
    use crate::api::dashboard::reload::Reload;
    use base64::prelude::BASE64_STANDARD;
    use bitcoin::bip32::{ChildNumber, Xpriv, Xpub};
    use bitcoin::hashes::Hash;
    use bitcoin::sign_message::MessageSignature;
    use futures::SinkExt;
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

    /// Why `status` says that the session failed.
    fn failure(status: JobStatus) -> String {
        match status {
            JobStatus::Failed { reason } => reason,
            other => panic!("did not fail: {other:?}"),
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

    /// A page that shows the code to scan.
    fn pairing_job() -> Arc<Mutex<Job>> {
        let status = JobStatus::Pairing {
            uri: "wiz://?p=q&s=q".to_string(),
            qr: String::new(),
        };
        Arc::new(Mutex::new(Job::new(status, PAGE)))
    }

    /// The pairing of an operator whose wallet has the key `wallet` and was
    /// last heard at `read_to`.
    fn saved_pairing(wallet: &Keys, seed: [u8; 32], read_to: u64) -> Pairing {
        let receive = branch_xpub(bitcoin::NetworkKind::Test, seed, 0);
        Pairing {
            credentials: Credentials::random(),
            wallet: Some(Wallet {
                key: wallet.public_key(),
                name: "Saved Wallet".to_string(),
                paths: vec![("receive".to_string(), receive.parse().unwrap())],
                read_to,
            }),
        }
    }

    struct Fixture {
        pairing: Pairing,
        job: Arc<Mutex<Job>>,
        errand: Errand,
        txid: Txid,
    }

    fn fixture() -> Fixture {
        let txid = Txid::from_byte_array([0x22; 32]);
        let genesis = bitcoin::BlockHash::all_zeros();
        let line = voucher::text(BitcoinCashNetwork::Chipnet, genesis, &txid, UNTIL);
        Fixture {
            pairing: Pairing::new(),
            job: pairing_job(),
            errand: Errand::Ticket {
                line,
                finish: voucher_finish(txid),
            },
            txid,
        }
    }

    /// The block that a visitor's line ends with.
    const UNTIL: u32 = 123_456;

    fn voucher_finish(id: Txid) -> Finish {
        Finish::Voucher {
            id,
            until: UNTIL,
            network: BitcoinCashNetwork::Chipnet,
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

    /// Run the fixture's pairing against the wallet `wallet_keys`, and return
    /// what its page shows at the end.
    async fn run_against_wallet<F, Fut>(
        fixture: &Fixture,
        pool: &FakePool,
        keep: Option<&Sessions>,
        wallet_keys: Keys,
        wallet: F,
    ) -> JobStatus
    where
        F: FnOnce(RelaySocket, Keys, PublicKey, String) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let relay = tokio::spawn(test_relay(listener));
        let dapp_public = fixture.pairing.credentials.keys.public_key();
        let secret = hex::encode(fixture.pairing.credentials.secret);
        let wallet_task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let (ws, _) = connect_async(format!("ws://{addr}")).await.unwrap();
            wallet(ws, wallet_keys, dapp_public, secret).await;
        });
        run_session(
            &fixture.job,
            fixture.pairing.clone(),
            fixture.errand.clone(),
            pool,
            &[relay_at(addr)],
            keep,
        )
        .await;
        wallet_task.await.expect("wallet task");
        relay.abort();
        fixture.job.lock().await.status.clone()
    }

    /// The next message this node sends the wallet.
    async fn next_message(ws: &mut RelaySocket, wallet_keys: &Keys) -> serde_json::Value {
        loop {
            let frame = ws.next().await.expect("frame").expect("ws");
            let WsMessage::Text(text) = frame else {
                continue;
            };
            let message: serde_json::Value = serde_json::from_str(&text).unwrap();
            if message[0] != "EVENT" {
                continue;
            }
            let event: Event = serde_json::from_value(message[2].clone()).unwrap();
            let gift = UnwrappedGift::from_gift_wrap(wallet_keys, &event).unwrap();
            return serde_json::from_str(&gift.rumor.content).unwrap();
        }
    }

    /// Read on until this node sends the wallet a message with `action`.
    async fn wait_for(ws: &mut RelaySocket, wallet_keys: &Keys, action: &str) -> serde_json::Value {
        loop {
            let message = next_message(ws, wallet_keys).await;
            if message["action"] == action {
                return message;
            }
        }
    }

    /// The wallet's answer to `request` when its user does not sign.
    fn rejection(request: &serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "action": "sign_message_response",
            "sequence": request["sequence"],
            "time": unix_now(),
            "error": "User rejected",
            "errorCode": "user_rejected",
        })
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
                                        let receipt =
                                            serde_json::json!(["OK", event["id"], true, ""])
                                                .to_string();
                                        let _ = dapp.send(WsMessage::Text(receipt.into())).await;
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

        let pairing = Pairing::new();
        let dapp_public = pairing.credentials.keys.public_key();
        let wallet_keys = Keys::generate();
        let job = pairing_job();
        let page = job.clone();
        let pool = fake_pool(Some(key_hash), txid);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let relay = tokio::spawn(test_relay(listener));
        let wallet_secret = hex::encode_upper(pairing.credentials.secret);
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
            let ready = wait_for(&mut ws, &wallet_keys, "dapp_ready").await;
            assert_eq!(ready["dapp_icon"], ICON_URL);
            assert_eq!(ready["selected_protocol"], PROTOCOL);
            send_gift(&mut ws, &wallet_keys, dapp_public, &full_ready)
                .await
                .unwrap();
            let request = wait_for(&mut ws, &wallet_keys, "sign_message_request").await;
            assert_eq!(request["message"], wallet_line);
            assert_eq!(request["path"], "receive");
            assert_eq!(request["addressIndex"], child_index);
            assert_eq!(request["scheme"], "bitcoin_signed_message");
            let response = serde_json::json!({
                "action": "sign_message_response",
                "sequence": request["sequence"],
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
            //* The visitor's page shows the result before the wallet hears that
            //* the connection is over.
            wait_for(&mut ws, &wallet_keys, "disconnect").await;
            assert_eq!(sent(page.lock().await.status()), txid);
        });
        let finish = Finish::Voucher {
            id: txid,
            until,
            network,
            raw: vec![vec![0xaa]],
        };
        let relays = [relay_at(addr)];
        let errand = Errand::Ticket { line, finish };
        run_session(&job, pairing, errand, &pool, &relays, None).await;
        wallet.await.expect("wallet task");
        relay.abort();
        assert_eq!(sent(job.lock().await.status()), txid);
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
        let receive_xpub = Xpub::from_priv(&secp, &receive);
        let change_xpub = Xpub::from_priv(&secp, &change);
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
        let wallet_keys = Keys::generate();
        let saved = Pairing {
            credentials: Credentials::random(),
            wallet: Some(Wallet {
                key: wallet_keys.public_key(),
                name: "Saved Wallet".to_string(),
                paths: vec![
                    ("receive".to_string(), receive_xpub),
                    ("change".to_string(), change_xpub),
                ],
                read_to: 1_700_000_000,
            }),
        };
        let dapp_public = saved.credentials.keys.public_key();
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
            let request = wait_for(&mut ws, &wallet_keys, "sign_message_request").await;
            assert_eq!(request["message"], wallet_line);
            let response = serde_json::json!({
                "action": "sign_message_response",
                "sequence": request["sequence"],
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
        assert!(sessions.keep(&saved, false).await);
        let relays = [relay_at(addr)];
        let keep = Some(&sessions);
        let errand = Errand::Ticket { line, finish };
        run_session(&job, saved, errand, &pool, &relays, keep).await;
        wallet.await.expect("wallet task");
        relay.abort();
        assert_eq!(sent(job.lock().await.status()), txid);
        let kept = sessions.saved().await.unwrap().wallet.unwrap();
        assert!(kept.read_to > 1_700_000_000);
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
        let status = apply_finish(voucher_finish(fixture.txid), SIGNATURE, &pool).await;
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
        let status = apply_finish(voucher_finish(fixture.txid), SIGNATURE, &pool).await;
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
        let status = run_against_wallet(
            &fixture,
            &pool,
            None,
            Keys::generate(),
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
        assert!(failure(status).contains("does not offer the WizardConnect HD wallet protocol"));
    }

    #[tokio::test]
    async fn a_wallet_without_message_signing_is_refused() {
        let fixture = fixture();
        let pool = fake_pool(None, fixture.txid);
        let status = run_against_wallet(
            &fixture,
            &pool,
            None,
            Keys::generate(),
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
        assert!(failure(status).contains("does not offer WizardConnect message signing"));
    }

    /// A miner needs a wallet that shows its addresses, not one that signs. It
    /// is asked for nothing else and let go.
    #[tokio::test]
    async fn a_wallet_that_signs_no_messages_fills_in_a_login() {
        let mut fixture = fixture();
        fixture.errand = Errand::Login(BitcoinCashNetwork::Chipnet);
        let receive = branch_xpub(bitcoin::NetworkKind::Test, [0x56; 32], 0);
        let change = branch_xpub(bitcoin::NetworkKind::Test, [0x56; 32], 1);
        let paths = [
            ("change".to_string(), change.parse().unwrap()),
            ("receive".to_string(), receive.parse().unwrap()),
        ];
        let keys = keys_of(&addresses(&paths));
        let (first_for_change, first_for_payments) = (keys[0], keys[100]);
        let pool = fake_pool(Some(first_for_change), fixture.txid);
        let status = run_against_wallet(
            &fixture,
            &pool,
            None,
            Keys::generate(),
            |mut ws, wallet_keys, dapp_public, secret| async move {
                let ready = wallet_ready(
                    &wallet_keys,
                    Some(&secret),
                    serde_json::json!([PROTOCOL]),
                    serde_json::json!([
                        {"name": "change", "xpub": change},
                        {"name": "receive", "xpub": receive},
                    ]),
                    serde_json::json!({}),
                );
                send_gift(&mut ws, &wallet_keys, dapp_public, &ready)
                    .await
                    .unwrap();
                wait_for(&mut ws, &wallet_keys, "dapp_ready").await;
                let next = next_message(&mut ws, &wallet_keys).await;
                assert_eq!(next["action"], "disconnect");
            },
        )
        .await;
        //* The key that has shares keeps them.
        assert_login(&status, first_for_change, first_for_payments);
    }

    #[tokio::test]
    async fn a_wallet_on_another_network_is_refused() {
        let fixture = fixture();
        let pool = fake_pool(None, fixture.txid);
        let main = branch_xpub(bitcoin::NetworkKind::Main, [0x55; 32], 0);
        let status = run_against_wallet(
            &fixture,
            &pool,
            None,
            Keys::generate(),
            |mut ws, wallet_keys, dapp_public, secret| async move {
                let ready = full_ready(&wallet_keys, &secret, &main, &main);
                send_gift(&mut ws, &wallet_keys, dapp_public, &ready)
                    .await
                    .unwrap();
                tokio::time::sleep(Duration::from_millis(100)).await;
            },
        )
        .await;
        assert!(failure(status).contains("another network"));
    }

    #[tokio::test]
    async fn an_operators_wallet_without_share_work_is_refused_and_not_kept() {
        let fixture = fixture();
        let pool = fake_pool(Some([0x99; 20]), fixture.txid);
        let receive = branch_xpub(bitcoin::NetworkKind::Test, [0x66; 32], 0);
        let change = branch_xpub(bitcoin::NetworkKind::Test, [0x66; 32], 1);
        let sessions = Sessions::default();
        let status = run_against_wallet(
            &fixture,
            &pool,
            Some(&sessions),
            Keys::generate(),
            |mut ws, wallet_keys, dapp_public, secret| async move {
                let ready = full_ready(&wallet_keys, &secret, &receive, &change);
                send_gift(&mut ws, &wallet_keys, dapp_public, &ready)
                    .await
                    .unwrap();
                wait_for(&mut ws, &wallet_keys, "disconnect").await;
            },
        )
        .await;
        let reason = failure(status);
        assert!(reason.contains("No address with share work"), "{reason}");
        assert!(reason.contains("about 17 minutes after"), "{reason}");
        assert!(sessions.saved().await.is_none());
    }

    /// The user may decline one ticket and sign the next.
    #[tokio::test]
    async fn a_wallet_signature_refusal_is_reported_and_keeps_the_pairing() {
        let fixture = fixture();
        let pool = fake_pool(None, fixture.txid);
        let receive = branch_xpub(bitcoin::NetworkKind::Test, [0x67; 32], 0);
        let change = branch_xpub(bitcoin::NetworkKind::Test, [0x67; 32], 1);
        let sessions = Sessions::default();
        let status = run_against_wallet(
            &fixture,
            &pool,
            Some(&sessions),
            Keys::generate(),
            |mut ws, wallet_keys, dapp_public, secret| async move {
                let ready = full_ready(&wallet_keys, &secret, &receive, &change);
                send_gift(&mut ws, &wallet_keys, dapp_public, &ready)
                    .await
                    .unwrap();
                let request = wait_for(&mut ws, &wallet_keys, "sign_message_request").await;
                send_gift(&mut ws, &wallet_keys, dapp_public, &rejection(&request))
                    .await
                    .unwrap();
            },
        )
        .await;
        assert!(failure(status).contains("The wallet did not sign: User rejected"));
        assert!(sessions.saved().await.is_some());
    }

    /// An operator may have two tickets open, each with a wallet of its own.
    #[tokio::test]
    async fn a_pairing_leaves_another_one_that_is_kept_alone() {
        let [first, second] =
            [[0x6c; 32], [0x6d; 32]].map(|seed| saved_pairing(&Keys::generate(), seed, unix_now()));
        let sessions = Sessions::default();
        assert!(sessions.keep(&first, false).await);
        assert!(!sessions.keep(&second, false).await);
        sessions.forget(&second).await;
        let kept = sessions.saved().await.expect("the first is kept");
        assert!(kept.is(&first));
        sessions.forget(&first).await;
        assert!(sessions.saved().await.is_none());
    }

    /// An operator's other tab has dropped the pairing meanwhile, and the next
    /// ticket would wait for the wallet in vain.
    #[tokio::test]
    async fn a_pairing_that_another_session_dropped_is_not_kept_again() {
        let wallet_keys = Keys::generate();
        let mut fixture = fixture();
        fixture.pairing = saved_pairing(&wallet_keys, [0x6e; 32], unix_now() - 60);
        let pool = fake_pool(None, fixture.txid);
        let sessions = Sessions::default();
        let status = run_against_wallet(
            &fixture,
            &pool,
            Some(&sessions),
            wallet_keys,
            |mut ws, wallet_keys, dapp_public, _| async move {
                let request = wait_for(&mut ws, &wallet_keys, "sign_message_request").await;
                send_gift(&mut ws, &wallet_keys, dapp_public, &rejection(&request))
                    .await
                    .unwrap();
                wait_for(&mut ws, &wallet_keys, "disconnect").await;
            },
        )
        .await;
        assert!(failure(status).contains("The wallet did not sign: User rejected"));
        assert!(sessions.saved().await.is_none());
    }

    /// Two sessions may ask the same wallet within one second, and each has to
    /// know its own answer.
    #[test]
    fn no_two_requests_have_the_same_number() {
        let numbers: Vec<u64> = (0..3).map(|_| next_sequence()).collect();
        assert!(numbers.is_sorted_by(|one, next| one < next), "{numbers:?}");
        assert!(numbers.iter().all(|number| number % 2 == 0));
        assert!(numbers[2] < 1 << 31, "{numbers:?}");
    }

    /// A wallet uses both relays, so one of them can be down.
    #[tokio::test]
    async fn the_next_relay_serves_while_one_is_down() {
        let down = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let down_at = relay_at(down.local_addr().unwrap());
        drop(down);
        let none = Connection::open(&[down_at.clone(), down_at.clone()], Pairing::new()).await;
        let reason = none.err().expect("both are down");
        assert!(
            reason.starts_with("Could not reach the WizardConnect relay"),
            "{reason}"
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relays = [down_at, relay_at(listener.local_addr().unwrap())];
        let pairing = Pairing::new();
        let node = pairing.credentials.keys.public_key().to_hex();
        let relay = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let frame = ws.next().await.unwrap().unwrap();
            serde_json::from_str::<serde_json::Value>(frame.to_text().unwrap()).unwrap()
        });
        let connection = Connection::open(&relays, pairing).await;
        assert!(connection.is_ok(), "{:?}", connection.err());
        let request = relay.await.unwrap();
        assert_eq!(request[0], "REQ");
        assert_eq!(request[2]["#p"][0], node);
    }

    #[tokio::test]
    async fn a_wallet_disconnect_is_reported() {
        let fixture = fixture();
        let pool = fake_pool(None, fixture.txid);
        let receive = branch_xpub(bitcoin::NetworkKind::Test, [0x68; 32], 0);
        let change = branch_xpub(bitcoin::NetworkKind::Test, [0x68; 32], 1);
        let status = run_against_wallet(
            &fixture,
            &pool,
            None,
            Keys::generate(),
            |mut ws, wallet_keys, dapp_public, secret| async move {
                let ready = full_ready(&wallet_keys, &secret, &receive, &change);
                send_gift(&mut ws, &wallet_keys, dapp_public, &ready)
                    .await
                    .unwrap();
                wait_for(&mut ws, &wallet_keys, "sign_message_request").await;
                let disconnect = serde_json::json!({
                    "action": "disconnect",
                    "reason": "user_disconnect",
                    "message": "User closed the wallet",
                    "time": unix_now(),
                });
                send_gift(&mut ws, &wallet_keys, dapp_public, &disconnect)
                    .await
                    .unwrap();
            },
        )
        .await;
        assert!(
            failure(status)
                .contains("The wallet disconnected (user_disconnect): User closed the wallet")
        );
    }

    /// The wallet's message waits at the relay until this node looks again.
    #[tokio::test]
    async fn a_pairing_that_the_wallet_ended_meanwhile_is_dropped() {
        let wallet_keys = Keys::generate();
        let two_days_ago = unix_now() - 2 * 24 * 60 * 60;
        let mut fixture = fixture();
        fixture.pairing = saved_pairing(&wallet_keys, [0x69; 32], two_days_ago);
        let sessions = Sessions::default();
        assert!(sessions.keep(&fixture.pairing, false).await);
        let pool = fake_pool(None, fixture.txid);
        let status = run_against_wallet(
            &fixture,
            &pool,
            Some(&sessions),
            wallet_keys,
            move |mut ws, wallet_keys, dapp_public, _| async move {
                let disconnect = serde_json::json!({
                    "action": "disconnect",
                    "reason": "user_disconnect",
                    "time": two_days_ago + 1,
                });
                send_gift(&mut ws, &wallet_keys, dapp_public, &disconnect)
                    .await
                    .unwrap();
            },
        )
        .await;
        assert!(failure(status).contains("The wallet disconnected (user_disconnect)"));
        assert!(sessions.saved().await.is_none());
    }

    /// It may have lost the pairing, and the next ticket needs a code then.
    #[tokio::test]
    async fn a_silent_wallets_pairing_is_dropped() {
        let wallet_keys = Keys::generate();
        let mut fixture = fixture();
        fixture.pairing = saved_pairing(&wallet_keys, [0x6a; 32], unix_now() - 60);
        let sessions = Sessions::default();
        assert!(sessions.keep(&fixture.pairing, false).await);
        let pool = fake_pool(None, fixture.txid);
        let status = run_against_wallet(
            &fixture,
            &pool,
            Some(&sessions),
            wallet_keys,
            |mut ws, wallet_keys, _, _| async move {
                let request = wait_for(&mut ws, &wallet_keys, "sign_message_request").await;
                tokio::time::pause();
                tokio::time::advance(SIGNING_WAIT).await;
                tokio::time::resume();
                let cancel = wait_for(&mut ws, &wallet_keys, "sign_cancel").await;
                assert_eq!(cancel["sequence"], request["sequence"]);
                wait_for(&mut ws, &wallet_keys, "disconnect").await;
            },
        )
        .await;
        assert!(failure(status).contains("did not answer the signing request in time"));
        assert!(sessions.saved().await.is_none());
    }

    /// Its user was away. The next ticket reaches it without a new code.
    #[tokio::test]
    async fn a_wallet_that_answers_without_signing_keeps_its_pairing() {
        let wallet_keys = Keys::generate();
        let mut fixture = fixture();
        fixture.pairing = saved_pairing(&wallet_keys, [0x6b; 32], unix_now() - 60);
        let sessions = Sessions::default();
        assert!(sessions.keep(&fixture.pairing, false).await);
        let pool = fake_pool(None, fixture.txid);
        let status = run_against_wallet(
            &fixture,
            &pool,
            Some(&sessions),
            wallet_keys,
            |mut ws, wallet_keys, dapp_public, _| async move {
                wait_for(&mut ws, &wallet_keys, "sign_message_request").await;
                let ping = serde_json::json!({"action": "ping", "time": unix_now()});
                send_gift(&mut ws, &wallet_keys, dapp_public, &ping)
                    .await
                    .unwrap();
                wait_for(&mut ws, &wallet_keys, "pong").await;
                tokio::time::pause();
                tokio::time::advance(SIGNING_WAIT).await;
                tokio::time::resume();
                wait_for(&mut ws, &wallet_keys, "sign_cancel").await;
            },
        )
        .await;
        assert!(failure(status).contains("did not answer the signing request in time"));
        assert!(sessions.saved().await.is_some());
    }

    /// What is still on its way when a connection closes is lost.
    #[tokio::test]
    async fn the_last_message_waits_for_the_relays_receipt() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let relay = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let _subscription = ws.next().await.unwrap().unwrap();
            let frame = ws.next().await.unwrap().unwrap();
            let message: serde_json::Value =
                serde_json::from_str(frame.to_text().unwrap()).unwrap();
            let before_the_receipt =
                tokio::time::timeout(Duration::from_millis(100), ws.next()).await;
            assert!(before_the_receipt.is_err(), "{before_the_receipt:?}");
            let receipt = serde_json::json!(["OK", message[1]["id"], true, ""]).to_string();
            ws.send(WsMessage::Text(receipt.into())).await.unwrap();
        });
        let pairing = saved_pairing(&Keys::generate(), [0x6c; 32], unix_now());
        let mut connection = Connection::open(&[relay_at(addr)], pairing).await.unwrap();
        let message = serde_json::json!({"action": "disconnect"});
        connection.send_last(&message).await;
        drop(connection);
        relay.await.unwrap();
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
        run_session(
            &fixture.job,
            fixture.pairing.clone(),
            fixture.errand.clone(),
            &pool,
            &[relay_at(addr)],
            None,
        )
        .await;
        relay.abort();
        let status = fixture.job.lock().await.status.clone();
        assert!(failure(status).contains("refused the subscription: blocked"));
    }

    #[test]
    fn a_status_page_has_no_script_and_refreshes_only_while_live() {
        let site = crate::api::dashboard::pages::Site {
            network: "Bitcoin Cash chipnet".to_string(),
            badge: "chipnet".to_string(),
            ..Default::default()
        };
        //* The page names its address, or Chromium would not load it again
        //* after "Skip to the content", which adds `#content`.
        let look_again = Reload::in_place(
            2,
            &Uri::from_static("/dashboard/transaction/wizard/deadbeef"),
            &HeaderMap::new(),
        );
        let uri = "wiz://?p=q&s=q".to_string();
        let job = Job::new(
            JobStatus::Pairing {
                uri: uri.clone(),
                qr: qr_svg(&uri),
            },
            PAGE,
        );
        let page = job_page(&site, &job, &look_again).into_string();
        assert!(page.contains("<a href=\"wiz://?p=q&amp;s=q\" target=\"wallet\">"));
        assert!(page.contains("<iframe name=\"wallet\" hidden>"));
        assert!(page.contains("<svg"));
        assert!(page.contains(
            "http-equiv=\"refresh\" content=\"2; url=/dashboard/transaction/wizard/deadbeef\""
        ));
        assert!(!page.contains("<script"));
        let done = Job::new(
            JobStatus::Failed {
                reason: "no shares".to_string(),
            },
            PAGE,
        );
        let page = job_page(&site, &done, &look_again).into_string();
        assert!(!page.contains("http-equiv=\"refresh\""));
        assert!(page.contains("no shares"));
        let connecting = Job::new(
            JobStatus::Connecting {
                wallet: "Test wallet".to_string(),
            },
            PAGE,
        );
        let page = job_page(&site, &connecting, &look_again).into_string();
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
        let page = job_page(&site, &signing, &look_again).into_string();
        assert!(page.contains("bchtest:qtest"));
        assert!(page.contains("Approve the signature request"));
        assert!(!page.contains("<script"));
    }
}
