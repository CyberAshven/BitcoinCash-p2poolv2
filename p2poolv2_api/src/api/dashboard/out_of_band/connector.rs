// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The status page and session store shared by the out-of-band wallet
//! connectors. The browser only polls this page; each connector task talks to
//! its relay and updates the job in memory.

use super::{Outcome, PAGE, answer};
use crate::api::auth::is_operator;
use crate::api::dashboard::miner_settings::Choices;
use crate::api::dashboard::pages::HELP;
use crate::api::dashboard::pages::out_of_band::{Filled, TITLE};
use crate::api::dashboard::reload::{Loading, Reload};
use crate::api::dashboard::{DashboardState, error_page, html, settings_page, site};
use crate::api::error::ApiError;
use crate::api::server::WebOptions;
use axum::http::{HeaderMap, Uri, header};
use axum::response::{IntoResponse, Redirect, Response};
use futures::SinkExt;
use maud::{Html, html};
use p2poolv2_lib::auth::password_to_hmac;
use p2poolv2_lib::config::BitcoinCashNetwork;
use p2poolv2_lib::node::relay_socket::{self, RelaySocket};
use serde::Deserialize;
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use subtle::ConstantTimeEq;
use tokio::sync::Mutex;
use tokio::task::AbortHandle;
use tokio::time::{Instant, timeout};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tracing::warn;

/// The CAIP-2 chain id for `network`, as WalletConnect carries it.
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

/// The cookie by which a status page knows the browser that began its session.
const COOKIE: &str = "wallet-connection";

/// Seconds a browser keeps it. This node forgets every session sooner.
const COOKIE_SECONDS: u32 = 24 * 60 * 60;

/// The cookie of the browser that began the session under `token`, as the
/// browser sends it. Nobody can work it out from the address of the page.
pub(crate) fn cookie(token: &str) -> String {
    static KEY: LazyLock<String> = LazyLock::new(|| hex::encode(random_bytes::<32>()));
    let proof = password_to_hmac(&KEY, token).expect("a key of any length makes an HMAC");
    format!("{COOKIE}={proof}")
}

/// Whether `headers` are those of the browser that began the session under
/// `token`.
fn is_its_browser(headers: &HeaderMap, token: &str) -> bool {
    let cookie = cookie(token);
    headers
        .get_all(header::COOKIE)
        .iter()
        .flat_map(|line| line.as_bytes().split(|byte| *byte == b';'))
        .any(|pair| pair.trim_ascii().ct_eq(cookie.as_bytes()).into())
}

/// Send the browser that began the session under `token` to its status page,
/// which opens in no other one.
pub(super) fn open_page(connector: Connector, token: &str) -> Response {
    let page = format!("{PAGE}/{}/{token}", connector.path());
    let cookie = format!(
        "{}; Path={page}; Max-Age={COOKIE_SECONDS}; HttpOnly; SameSite=Lax",
        cookie(token)
    );
    ([(header::SET_COOKIE, cookie)], Redirect::to(&page)).into_response()
}

/// Seconds between two looks of the status page at a session that is live.
const LOOK_AGAIN_SECONDS: u32 = 2;

/// How long a relay may take to answer a connection. Through Tor it takes
/// several seconds.
const RELAY_WAIT: Duration = Duration::from_secs(30);

/// How long a relay may take to take a message.
const SEND_WAIT: Duration = Duration::from_secs(15);

/// The picture a wallet shows beside this node's name.
pub(super) const ICON_URL: &str = "https://raw.githubusercontent.com/CyberAshven/BitcoinCash-p2poolv2/main/packaging/umbrel/bch-p2pool/icon.png";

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

/// Send `text` to the relay behind `socket`. One that stops reading is given
/// up.
pub(super) async fn send(socket: &mut RelaySocket, text: String) -> Result<(), String> {
    timeout(SEND_WAIT, socket.send(WsMessage::Text(text.into())))
        .await
        .map_err(|_| format!("it did not read for {} s", SEND_WAIT.as_secs()))?
        .map_err(|error| error.to_string())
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

/// How many of them only the operator can start, whatever visitors do.
const OPERATOR_SESSIONS: usize = 8;

/// How long a session keeps its place while nobody looks at its page. One that
/// waits for a wallet loads itself anew every two seconds, but not on a phone
/// whose user is in the wallet.
const UNSEEN_WAIT: Duration = Duration::from_secs(60);

/// How many messages of a wallet may wait to be read, each of at most
/// 256 KiB.
pub(super) const UNREAD_MESSAGES: usize = 16;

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
    /// A wallet has taken the link, which is good for one try, and its user has
    /// not accepted the connection yet.
    Asked,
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
                | JobStatus::Asked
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

/// One session: its job, and the task that does it.
struct Session {
    job: Arc<Mutex<Job>>,
    work: AbortHandle,
    is_operators: bool,
    /// When somebody last looked at its page.
    seen: Instant,
}

/// Why a session can make room for a new one. The first of these goes first.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Spare {
    /// It has ended, and its page has shown how.
    Shown,
    /// No wallet has answered it, and nobody looks at its page any more.
    Left,
    /// It has ended, and nobody came to see how.
    Unseen,
}

impl Session {
    fn is_stale(&self, now: Instant) -> bool {
        self.job
            .try_lock()
            .is_ok_and(|job| now.duration_since(job.changed) >= SESSION_LIFETIME)
    }

    /// Why it can make room now, if it can, and since when it was quiet.
    fn spare(&self, now: Instant) -> Option<(Spare, Instant)> {
        let job = self.job.try_lock().ok()?;
        let quiet_since = self.seen.max(job.changed);
        let is_quiet = now.duration_since(quiet_since) >= UNSEEN_WAIT;
        let why = match job.status {
            JobStatus::Pairing { .. } => is_quiet.then_some(Spare::Left),
            _ if job.is_live() => None,
            _ if self.seen > job.changed => Some(Spare::Shown),
            _ => is_quiet.then_some(Spare::Unseen),
        };
        why.map(|why| (why, quiet_since))
    }
}

/// The sessions one connector is running, by their unguessable token.
#[derive(Clone, Default)]
pub(crate) struct Sessions {
    sessions: Arc<Mutex<HashMap<String, Session>>>,
}

impl Sessions {
    /// Do `work`, which shows how it goes on `job`, and keep the job under
    /// `token` for its page. Refused while too many live sessions are waiting.
    pub(super) async fn start(
        &self,
        token: String,
        job: Arc<Mutex<Job>>,
        is_operators: bool,
        work: impl Future<Output = ()> + Send + 'static,
    ) -> Result<(), String> {
        let mut sessions = self.sessions.lock().await;
        let now = Instant::now();
        let places = if is_operators {
            MAX_SESSIONS
        } else {
            MAX_SESSIONS - OPERATOR_SESSIONS
        };
        sessions.retain(|_, session| !session.is_stale(now));
        if sessions.len() >= places && !make_room(&mut sessions, is_operators, now) {
            return Err(
                "Too many wallet connections are waiting. Try again in a few minutes.".to_string(),
            );
        }
        let session = Session {
            job,
            work: tokio::spawn(work).abort_handle(),
            is_operators,
            seen: now,
        };
        sessions.insert(token, session);
        Ok(())
    }

    /// The job under `token`, if it exists and is not stale. Who asks for it
    /// looks at its page.
    pub(crate) async fn get(&self, token: &str) -> Option<Job> {
        let mut sessions = self.sessions.lock().await;
        let now = Instant::now();
        sessions.retain(|_, session| !session.is_stale(now));
        let session = sessions.get_mut(token)?;
        session.seen = now;
        let job = session.job.lock().await.clone();
        (now.duration_since(job.changed) < SESSION_LIFETIME).then_some(job)
    }

    #[cfg(test)]
    pub(crate) async fn insert_for_test(
        &self,
        token: String,
        status: JobStatus,
        back: &'static str,
    ) {
        let job = Arc::new(Mutex::new(Job::new(status, back)));
        self.start(token, job, true, async {}).await.unwrap();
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

/// End the session that can best be spared, if there is one. A visitor's cannot
/// push out an operator's.
fn make_room(sessions: &mut HashMap<String, Session>, is_operators: bool, now: Instant) -> bool {
    let most_spare = sessions
        .iter()
        .filter(|(_, session)| is_operators || !session.is_operators)
        .filter_map(|(token, session)| Some((session.spare(now)?, token)))
        .min()
        .map(|(_, token)| token.clone());
    let ended = most_spare.and_then(|token| sessions.remove(&token));
    if let Some(session) = &ended {
        session.work.abort();
    }
    ended.is_some()
}

/// The name of the page at `path`, which a session leads back to.
fn page_name(path: &str) -> &'static str {
    if path == HELP { "Help" } else { TITLE }
}

/// The status page body for a connector session. It loads again with
/// `look_again` while the session is live.
pub(crate) fn job_page(
    site: &crate::api::dashboard::pages::Site,
    job: &Job,
    look_again: &Reload,
) -> Html {
    let body = html! {
        div.panel.transaction {
            h2 { "Wallet connection" }
            @match job.status() {
                JobStatus::Pairing { uri, qr } => {
                    p { (job.connector.pairing_hint()) }
                    //* A click that leads away from a page ends its reloads in Chromium and WebKit,
                    //* also when all it opens is a wallet. So it leads into a frame.
                    p { a href=(uri) target="wallet" { (uri) } }
                    iframe name="wallet" hidden {}
                    div { (Html::from_already_escaped(qr.clone())) }
                    p.form-note { "Waiting for the wallet to connect..." }
                }
                JobStatus::Asked => {
                    p { "Accept the connection in the wallet. If you have declined it, go back and connect again: a link is good for one try." }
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
        &Loading {
            reload: job.is_live().then(|| look_again.clone()),
            ..Loading::default()
        },
        body,
    )
}

fn kept_by_no_cache(page: Response) -> Response {
    ([(header::CACHE_CONTROL, "no-store")], page).into_response()
}

/// The status page for a connector session token, which `uri` and `headers`
/// asked for. Once the wallet has signed, it is the page that a pasted
/// signature leads to, and once the wallet has shown its addresses, the help
/// page with them in its form: an address of the help page that fills the form
/// in would work for other sites too, with addresses of theirs.
///
/// So would the address of this page, which anybody can pass on once their own
/// wallet has filled the form in. It opens only in the browser that began the
/// session, and the answer to any other one does not say that there is one.
pub(super) async fn status_page_for(
    state: &Arc<DashboardState>,
    web: &WebOptions,
    uri: &Uri,
    headers: &HeaderMap,
    sessions: Option<&Sessions>,
    token: &str,
) -> Response {
    let app = &state.app;
    let job = match sessions {
        Some(sessions) if is_its_browser(headers, token) => sessions.get(token).await,
        _ => None,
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
        }) => {
            let choices = Choices {
                payout,
                share_owner: owner,
                ..Choices::default()
            };
            kept_by_no_cache(settings_page(app, headers, &choices).await)
        }
        Some(job) => {
            let look_again = Reload::in_place(LOOK_AGAIN_SECONDS, uri, headers);
            kept_by_no_cache(html(job_page(&site(app), &job, &look_again)))
        }
        None => kept_by_no_cache(error_page(
            app,
            ApiError::NotFound(
                "This wallet connection expired or does not exist in this browser. Go back and connect the wallet again. The browser has to accept this node's cookie, which shows that the connection is its own."
                    .to_string(),
            ),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::super::PAGE;
    use super::*;
    use axum::http::HeaderValue;
    use std::future::pending;
    use tokio::sync::oneshot;

    /// The most sessions that visitors can have at once.
    const VISITOR_SESSIONS: usize = MAX_SESSIONS - OPERATOR_SESSIONS;

    /// A browser sends the cookies of every program at this node's name along,
    /// whatever its port.
    #[test]
    fn a_browser_is_known_by_the_cookie_of_its_session() {
        let session = token();
        let knows = |lines: &[&[u8]]| {
            let mut headers = HeaderMap::new();
            for line in lines {
                headers.append(header::COOKIE, HeaderValue::from_bytes(line).unwrap());
            }
            is_its_browser(&headers, &session)
        };
        let own = cookie(&session);
        let among_others = [b"name=\xe9; ", own.as_bytes(), b"; theme=dark"].concat();
        assert!(knows(&[own.as_bytes()]));
        assert!(knows(&[&among_others]));
        assert!(knows(&[b"theme=dark", own.as_bytes()]));

        assert!(!knows(&[]));
        assert!(!knows(&[cookie(&token()).as_bytes()]));
        assert!(!knows(&[&own.as_bytes()[..own.len() - 1]]));
        let from_the_link = format!("{COOKIE}={session}");
        assert!(!knows(&[from_the_link.as_bytes()]));
    }

    fn job(status: JobStatus) -> Arc<Mutex<Job>> {
        Arc::new(Mutex::new(Job::new(status, PAGE)))
    }

    fn code() -> JobStatus {
        JobStatus::Pairing {
            uri: "u".to_string(),
            qr: String::new(),
        }
    }

    /// Start a session under `token` that waits for a wallet. Returns whether
    /// there was a place for it.
    async fn pair(sessions: &Sessions, token: &str, is_operators: bool) -> bool {
        let token = token.to_string();
        let started = sessions.start(token, job(code()), is_operators, pending());
        started.await.is_ok()
    }

    /// Give every place that visitors can have to one, `visitor-0` and so on.
    async fn full_of_visitors() -> Sessions {
        let sessions = Sessions::default();
        for index in 0..VISITOR_SESSIONS {
            assert!(pair(&sessions, &format!("visitor-{index}"), false).await);
        }
        sessions
    }

    fn failed() -> JobStatus {
        JobStatus::Failed {
            reason: "done".to_string(),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn finished_sessions_do_not_block_new_ones() {
        let sessions = Sessions::default();
        for index in 0..VISITOR_SESSIONS {
            let started = sessions.start(format!("done-{index}"), job(failed()), false, async {});
            assert!(started.await.is_ok());
        }
        tokio::time::advance(UNSEEN_WAIT - Duration::from_millis(1)).await;
        assert!(!pair(&sessions, "too-early", false).await);
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(pair(&sessions, "new", false).await);
        assert!(sessions.get("new").await.is_some());
        assert!(sessions.get("done-0").await.is_none());
        assert!(sessions.get("done-1").await.is_some(), "one is enough");
    }

    /// Put `status` on the page of the session under `token`.
    async fn show(sessions: &Sessions, token: &str, status: JobStatus) {
        let job = sessions.sessions.lock().await[token].job.clone();
        job.lock().await.show(status);
    }

    /// Put the end of the session under `token` on its page.
    async fn end(sessions: &Sessions, token: &str) {
        show(sessions, token, failed()).await;
    }

    /// Its user would not hear whether the pool has the transaction.
    #[tokio::test(start_paused = true)]
    async fn a_page_shows_the_end_before_it_makes_room() {
        let sessions = full_of_visitors().await;
        end(&sessions, "visitor-3").await;
        assert!(!pair(&sessions, "too-early", false).await);
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(sessions.get("visitor-3").await.is_some());
        assert!(pair(&sessions, "new", false).await);
        assert!(sessions.get("visitor-3").await.is_none());
    }

    /// Its user has a minute to come back from the wallet.
    #[tokio::test(start_paused = true)]
    async fn an_end_waits_for_somebody_to_look() {
        let sessions = full_of_visitors().await;
        tokio::time::advance(UNSEEN_WAIT).await;
        for index in 1..VISITOR_SESSIONS {
            assert!(sessions.get(&format!("visitor-{index}")).await.is_some());
        }
        end(&sessions, "visitor-0").await;
        assert!(!pair(&sessions, "too-early", false).await);
        tokio::time::advance(UNSEEN_WAIT).await;
        assert!(pair(&sessions, "new", false).await);
    }

    /// A ticket that waited for an earlier one gets its code late.
    #[tokio::test(start_paused = true)]
    async fn a_new_code_has_a_minute_of_its_own() {
        let sessions = full_of_visitors().await;
        tokio::time::advance(UNSEEN_WAIT).await;
        for index in 1..VISITOR_SESSIONS {
            assert!(sessions.get(&format!("visitor-{index}")).await.is_some());
        }
        show(&sessions, "visitor-0", code()).await;
        assert!(!pair(&sessions, "too-early", false).await);
        tokio::time::advance(UNSEEN_WAIT).await;
        assert!(pair(&sessions, "new", false).await);
    }

    #[tokio::test(start_paused = true)]
    async fn a_session_that_is_changing_keeps_its_place() {
        let sessions = full_of_visitors().await;
        tokio::time::advance(UNSEEN_WAIT).await;
        for index in 1..VISITOR_SESSIONS {
            assert!(sessions.get(&format!("visitor-{index}")).await.is_some());
        }
        let job = sessions.sessions.lock().await["visitor-0"].job.clone();
        let changing = job.lock().await;
        assert!(!pair(&sessions, "too-early", false).await);
        drop(changing);
        assert!(pair(&sessions, "new", false).await);
        assert!(sessions.get("visitor-0").await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn an_end_that_nobody_has_seen_makes_room_last() {
        let sessions = full_of_visitors().await;
        end(&sessions, "visitor-0").await;
        end(&sessions, "visitor-1").await;
        tokio::time::advance(UNSEEN_WAIT).await;
        assert!(sessions.get("visitor-1").await.is_some());
        assert!(pair(&sessions, "new-0", false).await);
        assert!(sessions.get("visitor-1").await.is_none());
        for index in 1..VISITOR_SESSIONS - 1 {
            assert!(pair(&sessions, &format!("new-{index}"), false).await);
        }
        let left = sessions.sessions.lock().await;
        assert!(left.contains_key("visitor-0"));
        assert_eq!(left.len(), VISITOR_SESSIONS);
        drop(left);
        assert!(pair(&sessions, "one-more", false).await);
        assert!(sessions.get("visitor-0").await.is_none());
    }

    /// It would read that its connection does not exist, and send the
    /// transaction again.
    #[tokio::test(start_paused = true)]
    async fn a_visitor_leaves_an_operators_result_alone() {
        let sessions = Sessions::default();
        assert!(pair(&sessions, "operator", true).await);
        end(&sessions, "operator").await;
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(sessions.get("operator").await.is_some());
        for index in 1..VISITOR_SESSIONS {
            assert!(pair(&sessions, &format!("visitor-{index}"), false).await);
        }
        assert!(!pair(&sessions, "one-visitor-more", false).await);
        assert!(sessions.get("operator").await.is_some());
    }

    #[tokio::test]
    async fn stale_sessions_are_pruned() {
        let sessions = Sessions::default();
        let old = job(failed());
        old.lock().await.changed = Instant::now()
            .checked_sub(SESSION_LIFETIME + Duration::from_secs(1))
            .unwrap();
        let started = sessions.start("old".to_string(), old, false, async {});
        assert!(started.await.is_ok());
        assert!(sessions.get("old").await.is_none());
    }

    #[tokio::test]
    async fn visitors_leave_the_operator_some_places() {
        let sessions = full_of_visitors().await;
        assert!(!pair(&sessions, "one-visitor-more", false).await);
        for index in 0..OPERATOR_SESSIONS {
            assert!(pair(&sessions, &format!("operator-{index}"), true).await);
        }
        assert!(!pair(&sessions, "one-operator-more", true).await);
    }

    #[tokio::test(start_paused = true)]
    async fn a_page_makes_room_once_nobody_looks_at_it() {
        let sessions = full_of_visitors().await;
        tokio::time::advance(UNSEEN_WAIT - Duration::from_millis(1)).await;
        assert!(!pair(&sessions, "too-early", false).await);
        tokio::time::advance(Duration::from_millis(1)).await;
        for index in 1..VISITOR_SESSIONS {
            assert!(sessions.get(&format!("visitor-{index}")).await.is_some());
        }
        assert!(pair(&sessions, "new", false).await);
        assert!(sessions.get("visitor-0").await.is_none());
        assert!(sessions.get("new").await.is_some());
        assert!(!pair(&sessions, "all-are-looked-at", false).await);
    }

    #[tokio::test(start_paused = true)]
    async fn the_page_left_for_the_longest_time_goes_first() {
        let sessions = full_of_visitors().await;
        tokio::time::advance(Duration::from_secs(1)).await;
        for index in 0..VISITOR_SESSIONS {
            let is_left_first = index == 7;
            if !is_left_first {
                assert!(sessions.get(&format!("visitor-{index}")).await.is_some());
            }
        }
        tokio::time::advance(UNSEEN_WAIT).await;
        assert!(pair(&sessions, "new", false).await);
        assert!(sessions.get("visitor-7").await.is_none());
        assert!(sessions.get("visitor-8").await.is_some());
    }

    /// Its connection to the relay would stay open for up to ten minutes.
    #[tokio::test(start_paused = true)]
    async fn a_session_that_makes_room_ends_its_work() {
        let sessions = Sessions::default();
        let (works, ended) = oneshot::channel::<()>();
        let work = async move {
            pending::<()>().await;
            drop(works);
        };
        let started = sessions.start("left".to_string(), job(code()), false, work);
        assert!(started.await.is_ok());
        tokio::time::advance(UNSEEN_WAIT).await;
        for index in 0..VISITOR_SESSIONS {
            assert!(pair(&sessions, &format!("visitor-{index}"), false).await);
        }
        assert!(sessions.get("left").await.is_none());
        let ended = timeout(Duration::from_secs(1), ended).await;
        assert!(ended.expect("the work goes on").is_err());
    }

    /// Its user may have left the browser to answer in the wallet.
    #[tokio::test(start_paused = true)]
    async fn a_session_with_a_wallet_keeps_its_place() {
        let signing = JobStatus::Signing {
            wallet: "wallet".to_string(),
            address: "address".to_string(),
        };
        for status in [JobStatus::Asked, signing] {
            let sessions = Sessions::default();
            for index in 0..VISITOR_SESSIONS {
                let (token, job) = (format!("wallet-{index}"), job(status.clone()));
                let started = sessions.start(token, job, false, pending());
                assert!(started.await.is_ok());
            }
            tokio::time::advance(UNSEEN_WAIT).await;
            assert!(!pair(&sessions, "new", false).await);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_visitor_pushes_out_no_operator() {
        let sessions = Sessions::default();
        for index in 0..MAX_SESSIONS {
            assert!(pair(&sessions, &format!("operator-{index}"), true).await);
        }
        tokio::time::advance(UNSEEN_WAIT).await;
        assert!(!pair(&sessions, "visitor", false).await);
        assert!(pair(&sessions, "operator", true).await);
    }

    /// It would hold the connection, and its place, for as long as it likes.
    #[tokio::test]
    async fn a_relay_that_stops_reading_is_given_up() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay = relay_at(listener.local_addr().unwrap());
        let silent = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
            pending::<()>().await;
            drop(socket);
        });
        let mut socket = relay.connect().await.unwrap();
        tokio::time::pause();
        let message = "m".repeat(1 << 20);
        let mut sent = Ok(());
        let mut taken = 0;
        while sent.is_ok() && taken < 100 {
            sent = send(&mut socket, message.clone()).await;
            taken += 1;
        }
        silent.abort();
        assert_eq!(sent.err().as_deref(), Some("it did not read for 15 s"));
    }

    /// Wallets load it from the `main` branch of this repository.
    #[test]
    fn the_picture_for_wallets_is_in_the_repository() {
        let (_, picture) = ICON_URL.split_once("/main/").unwrap();
        let repository = concat!(env!("CARGO_MANIFEST_DIR"), "/..");
        assert!(std::path::Path::new(repository).join(picture).is_file());
    }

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
