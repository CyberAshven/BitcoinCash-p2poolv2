// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The status page and session store shared by the out-of-band wallet
//! connectors. The browser only polls this page; each connector task talks to
//! its relay and updates the job in memory.

use super::login::HELP;
use super::{Outcome, answer};
use crate::api::auth::is_operator;
use crate::api::dashboard::pages::out_of_band::{Filled, TITLE};
use crate::api::dashboard::{DashboardState, connector_redirect, error_page, html, site};
use crate::api::error::ApiError;
use crate::api::server::WebOptions;
use axum::http::{HeaderMap, header};
use axum::response::{IntoResponse, Response};
use maud::{Html, html};
use p2poolv2_lib::config::BitcoinCashNetwork;
use p2poolv2_lib::node::relay_socket::{self, RelaySocket};
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tokio::time::timeout;
use tracing::warn;

/// The CAIP-2 chain id for `network`, as the wallet connectors carry it.
pub(super) fn chain_id(network: BitcoinCashNetwork) -> &'static str {
    match network {
        BitcoinCashNetwork::Mainnet => "bch:bitcoincash",
        BitcoinCashNetwork::Regtest => "bch:bchreg",
        BitcoinCashNetwork::Chipnet | BitcoinCashNetwork::Scalenet => "bch:bchtest",
    }
}

/// The Bitcoin network class a cash address on `network` uses.
pub(super) fn wanted_network_class(network: BitcoinCashNetwork) -> bitcoin::Network {
    match network {
        BitcoinCashNetwork::Mainnet => bitcoin::Network::Bitcoin,
        BitcoinCashNetwork::Regtest => bitcoin::Network::Regtest,
        BitcoinCashNetwork::Chipnet | BitcoinCashNetwork::Scalenet => bitcoin::Network::Testnet,
    }
}

/// Cryptographically random bytes from the operating system.
pub(super) fn random_bytes<const N: usize>() -> [u8; N] {
    let mut bytes = [0u8; N];
    getrandom::fill(&mut bytes).expect("the operating system random source");
    bytes
}

/// Seconds since the Unix epoch.
pub(super) fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// The token a status page URL carries: 32 hex characters from fresh bytes.
pub(super) fn token() -> String {
    hex::encode(random_bytes::<16>())
}

/// How long a relay may take to answer a connection. Through Tor it takes
/// several seconds.
const RELAY_WAIT: Duration = Duration::from_secs(30);

/// A relay where a wallet and this node meet, and the Tor proxy this node
/// reaches it through, if any.
#[derive(Debug, Clone)]
pub(super) struct WalletRelay {
    pub(super) url: String,
    pub(super) proxy: Option<String>,
}

impl WalletRelay {
    /// A connection to it, or why there is none, for the page. The page does
    /// not get the error of the proxy, which names the proxy's address.
    pub(super) async fn connect(&self) -> Result<RelaySocket, String> {
        let connection = relay_socket::connect(&self.url, self.proxy.as_deref());
        let reached = timeout(RELAY_WAIT, connection)
            .await
            .unwrap_or_else(|_| Err(format!("no answer in {} s", RELAY_WAIT.as_secs())));
        if self.proxy.is_none() {
            return reached;
        }
        reached.map_err(|error| {
            warn!("No wallet can connect while its relay is out of reach through Tor: {error}");
            "this node's Tor proxy did not connect to it".to_string()
        })
    }
}

/// The relay a test runs on `address`, reached directly.
#[cfg(test)]
pub(super) fn relay_at(address: std::net::SocketAddr) -> WalletRelay {
    WalletRelay {
        url: format!("ws://{address}"),
        proxy: None,
    }
}

/// How long a finished or stale session stays in memory.
pub(super) const SESSION_LIFETIME: Duration = Duration::from_secs(30 * 60);

/// The most live wallet sessions one node keeps at once.
pub(super) const MAX_SESSIONS: usize = 64;

/// Which connector a status page belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Connector {
    Wizard,
    WalletConnect,
    CashConnect,
}

impl Connector {
    fn pairing_hint(self) -> &'static str {
        match self {
            Self::Wizard => "Open this link in a WizardConnect wallet, or scan the code:",
            Self::WalletConnect => "Open this link in a WalletConnect wallet, or scan the code:",
            Self::CashConnect => "Open this link in a CashConnect wallet, or scan the code:",
        }
    }

    /// Its name in the address of a page.
    pub(super) fn path(self) -> &'static str {
        match self {
            Self::Wizard => "wizard",
            Self::WalletConnect => "walletconnect",
            Self::CashConnect => "cashconnect",
        }
    }
}

/// What the status page shows.
#[derive(Debug, Clone)]
pub(crate) enum JobStatus {
    /// Show `uri` and its QR; waiting for a wallet to scan it.
    Pairing { uri: String, qr: String },
    /// The wallet connected and its addresses are being read.
    Connecting { wallet: String },
    /// The wallet is being asked to sign the line with `address`.
    Signing { wallet: String, address: String },
    /// The wallet is connected and the signature is not there yet, with a note
    /// about why: it can be checked but not used for a ticket, or an earlier
    /// request has to be answered first.
    Waiting { wallet: String, note: String },
    /// The wallet signed, and this is what came of the transaction.
    Told(Outcome),
    /// The wallet's addresses for a miner's login: the one that owns the
    /// shares, and the one that is paid.
    Login { owner: String, payout: String },
    /// The session stopped with `reason`.
    Failed { reason: String },
}

/// One session's state and when it was last changed.
#[derive(Debug, Clone)]
pub(crate) struct Job {
    pub(super) status: JobStatus,
    /// The page `Back` returns to.
    pub(super) back: &'static str,
    connector: Connector,
    pub(super) changed: Instant,
}

impl Job {
    pub(super) fn new(status: JobStatus, back: &'static str) -> Self {
        Self::with_connector(Connector::Wizard, status, back)
    }

    pub(super) fn with_connector(
        connector: Connector,
        status: JobStatus,
        back: &'static str,
    ) -> Self {
        Self {
            status,
            back,
            connector,
            changed: Instant::now(),
        }
    }

    /// Put `status` on the session's page.
    pub(super) fn show(&mut self, status: JobStatus) {
        self.status = status;
        self.changed = Instant::now();
    }

    pub(super) fn is_live(&self) -> bool {
        matches!(
            self.status,
            JobStatus::Pairing { .. }
                | JobStatus::Connecting { .. }
                | JobStatus::Signing { .. }
                | JobStatus::Waiting { .. }
        )
    }

    pub(crate) fn status(&self) -> &JobStatus {
        &self.status
    }

    pub(crate) fn back(&self) -> &'static str {
        self.back
    }
}

/// The sessions one connector is running, by their unguessable token.
#[derive(Clone, Default)]
pub(crate) struct Sessions {
    jobs: Arc<Mutex<HashMap<String, Arc<Mutex<Job>>>>>,
}

impl Sessions {
    /// Keep `job` under `token` unless too many live sessions are waiting.
    pub(super) async fn add(&self, token: String, job: Arc<Mutex<Job>>) -> bool {
        let mut jobs = self.jobs.lock().await;
        let now = Instant::now();
        jobs.retain(|_, job| {
            job.try_lock().map_or(true, |job| {
                now.duration_since(job.changed) < SESSION_LIFETIME
            })
        });
        if jobs.len() >= MAX_SESSIONS {
            jobs.retain(|_, job| job.try_lock().map_or(true, |job| job.is_live()));
        }
        if jobs.len() >= MAX_SESSIONS {
            return false;
        }
        jobs.insert(token, job);
        true
    }

    /// The job under `token`, if it exists and is not stale.
    pub(crate) async fn get(&self, token: &str) -> Option<Job> {
        let mut jobs = self.jobs.lock().await;
        let now = Instant::now();
        jobs.retain(|_, job| {
            job.try_lock().map_or(true, |job| {
                now.duration_since(job.changed) < SESSION_LIFETIME
            })
        });
        let job = jobs.get(token)?.lock().await.clone();
        (Instant::now().duration_since(job.changed) < SESSION_LIFETIME).then_some(job)
    }

    #[cfg(test)]
    pub(crate) async fn insert_for_test(
        &self,
        token: String,
        status: JobStatus,
        back: &'static str,
    ) {
        let job = Arc::new(Mutex::new(Job::new(status, back)));
        self.add(token, job).await;
    }

    /// How the session under `token` ended, once it has.
    #[cfg(test)]
    pub(crate) async fn end_of(&self, token: &str) -> JobStatus {
        let ended = async {
            loop {
                let job = self.get(token).await.unwrap();
                if !job.is_live() {
                    return job.status;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        timeout(Duration::from_secs(5), ended)
            .await
            .expect("the session goes on")
    }
}

/// The name of the page at `path`, which a session leads back to.
fn page_name(path: &str) -> &'static str {
    if path == HELP { "Help" } else { TITLE }
}

/// The status page body for a connector session.
pub(crate) fn job_page(site: &crate::api::dashboard::pages::Site, job: &Job) -> Html {
    let body = html! {
        div.panel.transaction {
            h2 { "Wallet connection" }
            @match job.status() {
                JobStatus::Pairing { uri, qr } => {
                    p { (job.connector.pairing_hint()) }
                    p { a href=(uri) { (uri) } }
                    div { (Html::from_already_escaped(qr.clone())) }
                    p.form-note { "Waiting for the wallet to connect..." }
                }
                JobStatus::Connecting { wallet } => {
                    p { "Connected to " strong { (wallet) } ". Reading its addresses..." }
                    p.form-note { "Waiting for the wallet..." }
                }
                JobStatus::Signing { wallet, address } => {
                    p { "Connected to " strong { (wallet) } " with share address " code { (address) } "." }
                    p { "Approve the signature request in the wallet." }
                    p.form-note { "Waiting for the signature..." }
                }
                JobStatus::Waiting { wallet, note } => {
                    p { "Connected to " strong { (wallet) } "." }
                    p { (note) }
                    p.form-note { "Waiting for the signature..." }
                }
                //* Another page tells it: `status_page_for`.
                JobStatus::Told(_) | JobStatus::Login { .. } => {}
                JobStatus::Failed { reason } => {
                    div.verdict.bad role="status" {
                        strong { "The wallet connection ended without a result. " }
                        (reason)
                    }
                }
            }
            p { a href=(job.back()) { "Back to " (page_name(job.back())) } }
        }
    };
    crate::api::dashboard::pages::layout(
        site,
        "Wallet connection",
        crate::api::dashboard::pages::Tab::None,
        &[
            crate::api::dashboard::pages::Crumb {
                label: "Dashboard".to_string(),
                href: Some("/dashboard".to_string()),
            },
            crate::api::dashboard::pages::Crumb {
                label: "Wallet connection".to_string(),
                href: None,
            },
        ],
        job.is_live().then_some(2),
        None,
        None,
        "",
        body,
    )
}

/// The status page for a connector session token. Once the wallet has signed,
/// it is the page that a pasted signature leads to, and once the wallet has
/// shown its addresses, the form they are for.
pub(super) async fn status_page_for(
    state: &Arc<DashboardState>,
    web: &WebOptions,
    headers: &HeaderMap,
    sessions: Option<&Sessions>,
    token: &str,
) -> Response {
    let app = &state.app;
    let job = match sessions {
        Some(sessions) => sessions.get(token).await,
        None => None,
    };
    match job {
        Some(Job {
            status: JobStatus::Told(outcome),
            ..
        }) => {
            let is_operator = is_operator(app, web, headers);
            answer(state, web, is_operator, Filled::default(), Some(outcome)).await
        }
        Some(Job {
            status: JobStatus::Login { owner, payout },
            ..
        }) => connector_redirect(&format!("{HELP}?owner={owner}&payout={payout}")),
        Some(job) => {
            let page = job_page(&site(app), &job);
            let mut response = html(page).into_response();
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, header::HeaderValue::from_static("no-store"));
            response
        }
        None => error_page(
            app,
            ApiError::NotFound(
                "This wallet connection expired or does not exist. Go back and connect the wallet again."
                    .to_string(),
            ),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chains_cover_every_network() {
        assert_eq!(chain_id(BitcoinCashNetwork::Mainnet), "bch:bitcoincash");
        assert_eq!(chain_id(BitcoinCashNetwork::Regtest), "bch:bchreg");
        assert_eq!(chain_id(BitcoinCashNetwork::Chipnet), "bch:bchtest");
        assert_eq!(chain_id(BitcoinCashNetwork::Scalenet), "bch:bchtest");
        assert_eq!(
            wanted_network_class(BitcoinCashNetwork::Mainnet),
            bitcoin::Network::Bitcoin
        );
        assert_eq!(
            wanted_network_class(BitcoinCashNetwork::Regtest),
            bitcoin::Network::Regtest
        );
        assert_eq!(
            wanted_network_class(BitcoinCashNetwork::Chipnet),
            bitcoin::Network::Testnet
        );
        assert_eq!(
            wanted_network_class(BitcoinCashNetwork::Scalenet),
            bitcoin::Network::Testnet
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_relay_that_takes_the_connection_and_says_nothing_is_given_up() {
        let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay = relay_at(silent.local_addr().unwrap());
        let reached = relay.connect().await;
        assert_eq!(reached.err().as_deref(), Some("no answer in 30 s"));
    }
}
