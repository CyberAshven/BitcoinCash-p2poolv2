// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The app: its state, the page the URL fragment names, and the live share
//! feed. All numbers come from the node's API; the browser only formats and
//! draws them.

use crate::api::{self, Connection, Share, Shares, Site};
use crate::format::url_decode;
use crate::layout::{Footer, Header, PageFrame, Trail};
use crate::route::{PAGE_SIZE, Route};
use crate::views::{
    BlockPage, BlocksPage, HelpPage, MinerPage, MinersPage, OverviewPage, PayoutsPage, PeersPage,
    SearchPage, SettingsPage, SharePage, SharesPage,
};
use futures::{SinkExt, StreamExt, channel::oneshot};
use gloo_net::websocket::{Message, futures::WebSocket};
use leptos::prelude::*;
use leptos::task::{spawn_local, spawn_local_scoped_with_cancellation};
use std::cmp::Reverse;
use std::future::Future;
use std::time::Duration;

/// Time between polls of the REST endpoints; its own interval, not the
/// node's (which no longer meta-refreshes).
const REFRESH: Duration = Duration::from_secs(30);

/// Time between polls of the chart endpoints. The node samples its hashrate
/// history once a minute, so polling the charts faster only downloads the
/// same samples twice.
const CHART_REFRESH: Duration = Duration::from_secs(60);

/// How long the live feed waits before it retries after a failed connection.
const RECONNECT: Duration = Duration::from_secs(5);

/// A socket open at least this long was healthy: its close is a brief drop to
/// reopen at once, not a failed connection attempt to report as offline.
const HEALTHY_CONNECTION: Duration = Duration::from_millis(1000);

/// A socket open at least this long was steady: its close starts a fresh run
/// of immediate reopens.
const STEADY_CONNECTION: Duration = Duration::from_secs(60);

/// How many healthy closes in a row may reopen at once before the feed shows
/// Offline and waits RECONNECT, so a node that accepts the socket and drops
/// it just after a second cannot hold the header on Live.
const MAX_QUICK_REOPENS: u32 = 2;

/// The state of the `/ws` share feed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Feed {
    Connecting,
    Live,
    Offline,
    /// The node refused the credentials; the socket never opened.
    Unauthorized,
}

/// What every view reads.
#[derive(Clone, Copy)]
pub struct Ctx {
    pub connection: RwSignal<Connection>,
    pub route: RwSignal<Route>,
    /// Bumped on a timer; resources that refresh read it.
    pub tick: RwSignal<u64>,
    /// Bumped on a slower timer; chart resources that refresh read it.
    pub chart_tick: RwSignal<u64>,
    /// Unix seconds, updated every second, for ages.
    pub clock: RwSignal<u64>,
    /// The newest page of the confirmed share chain, newest first, at most
    /// [`PAGE_SIZE`] shares: seeded from `/shares` and kept current by `/ws`.
    pub recent: RwSignal<Vec<Share>>,
    pub live: RwSignal<Feed>,
    /// The chain the node mines, once `/network` answered.
    pub site: RwSignal<Option<Site>>,
    pub frame: PageFrame,
}

pub fn ctx() -> Ctx {
    expect_context::<Ctx>()
}

/// Unix seconds now, from the browser's clock.
fn unix_now() -> u64 {
    let milliseconds = window()
        .performance()
        .map(|performance| performance.time_origin() + performance.now())
        .unwrap_or_default();
    (milliseconds / 1000.0) as u64
}

/// Monotonic milliseconds from the browser, for measuring a socket's life.
fn monotonic_millis() -> f64 {
    window()
        .performance()
        .map(|performance| performance.now())
        .unwrap_or_default()
}

/// Waits for `duration`, with the browser's timer.
pub async fn pause(duration: Duration) {
    let (done, over) = oneshot::channel();
    set_timeout(
        move || {
            let _ = done.send(());
        },
        duration,
    );
    let _ = over.await;
}

/// The browser's local storage, when it is available.
pub fn local_storage() -> Option<web_sys::Storage> {
    window().local_storage().ok()?
}

/// The browser's session storage, when it is available.
pub fn session_storage() -> Option<web_sys::Storage> {
    window().session_storage().ok()?
}

/// `key`'s stored value, or `None` when it was never stored (or storage is
/// unavailable).
pub fn stored(storage: Option<web_sys::Storage>, key: &str) -> Option<String> {
    storage?.get_item(key).ok()?
}

/// Save `value` under `key`; a refused write is logged, not fatal.
pub fn store(storage: Option<web_sys::Storage>, key: &str, value: &str) {
    if let Some(storage) = storage
        && storage.set_item(key, value).is_err()
    {
        leptos::logging::warn!("Could not save {key} in browser storage");
    }
}

/// A stored on/off flag under `key`: only the exact string `"0"` reads as
/// off, so a missing key (the first visit) shows the value.
pub fn stored_flag(key: &str) -> bool {
    stored(local_storage(), key).as_deref() != Some("0")
}

/// A stored opt-in flag under `key`: on only when it was stored as `"1"`,
/// so a missing key (the first visit) keeps the default off -- the network
/// series, opt-in on every dashboard.
pub fn stored_opt_in_flag(key: &str) -> bool {
    stored(local_storage(), key).as_deref() == Some("1")
}

/// The click handler that flips a stored boolean signal: write `signal`
/// and the `"1"`/`"0"` it reads back from `key`, so the next visit keeps
/// the choice. `"1"`/`"0"` suits both flags: [stored_flag] reads only `"0"`
/// as off, and [stored_opt_in_flag] reads only `"1"` as on.
pub fn flip(
    signal: RwSignal<bool>,
    key: &'static str,
) -> impl FnMut(web_sys::MouseEvent) + 'static {
    move |_| {
        let next = !signal.get_untracked();
        signal.set(next);
        let stored_value = if next { "1" } else { "0" };
        store(local_storage(), key, stored_value);
    }
}

/// Initial connection: `?api=` in the page URL, then the saved base, then the
/// page's own origin (the node serving the app from `web_root`). A saved
/// login goes only to the address it was saved with, so a link with `?api=`
/// cannot send it elsewhere.
fn initial_connection() -> Connection {
    let location = window().location();
    let origin = location.origin().unwrap_or_default();
    let from_query = location.search().ok().and_then(|search| {
        search
            .trim_start_matches('?')
            .split('&')
            .find_map(|pair| pair.strip_prefix("api=").map(url_decode))
    });
    let base = from_query
        .or_else(|| stored(local_storage(), "p2pool.api"))
        .unwrap_or(origin);
    Connection::with_saved_login(&base, saved_login())
}

/// The login saved in this tab, with the address it was saved for. It lives
/// only in session storage, so it is gone when the tab closes. All tabs share
/// `p2pool.api`, so another tab can change that address, but not this one.
fn saved_login() -> Option<Connection> {
    Connection::from_storage(&stored(session_storage(), "p2pool.login")?)
}

/// Save `connection` and use it: the address for the next visit, the login
/// for this tab only. Address, user and password are one entry, so a refused
/// write cannot leave a password beside another address.
pub fn save_connection(connection: Connection) {
    store(local_storage(), "p2pool.api", &connection.base);
    store(session_storage(), "p2pool.login", &connection.to_storage());
    ctx().connection.set(connection);
}

/// The page the location's fragment names.
fn current_route() -> Route {
    Route::parse(&window().location().hash().unwrap_or_default())
}

/// Open `route` in place of the current page, so the back button skips the
/// page that redirected.
pub fn replace_route(route: &Route) {
    if window().location().replace(&route.href()).is_err() {
        leptos::logging::warn!("Could not open {}", route.href());
    }
}

/// Open `route` as a new history entry.
pub fn open_route(route: &Route) {
    if window().location().set_hash(&route.href()).is_err() {
        leptos::logging::warn!("Could not open {}", route.href());
    }
}

/// A resource that fetches `path` again when the connection changes or the
/// app's 30-second timer ticks.
pub fn polled<T>(
    path: impl Fn() -> String + Send + Sync + 'static,
) -> LocalResource<Result<T, String>>
where
    T: serde::de::DeserializeOwned + 'static,
{
    polled_on(ctx().tick, path)
}

/// A resource that fetches `path` again when the connection changes or
/// `timer` ticks.
pub fn polled_on<T>(
    timer: RwSignal<u64>,
    path: impl Fn() -> String + Send + Sync + 'static,
) -> LocalResource<Result<T, String>>
where
    T: serde::de::DeserializeOwned + 'static,
{
    let connection = ctx().connection;
    LocalResource::new(move || {
        timer.track();
        let connection = connection.get();
        let path = path();
        async move { connection.get::<T>(&path).await }
    })
}

/// A resource that fetches `path` again when the connection changes or
/// `timer` ticks, but only while `active` is true. It holds `None` and
/// sends no request while inactive; becoming active fetches at once.
pub fn polled_when<T>(
    timer: RwSignal<u64>,
    active: impl Fn() -> bool + Send + Sync + 'static,
    path: impl Fn() -> String + Send + Sync + 'static,
) -> LocalResource<Option<Result<T, String>>>
where
    T: serde::de::DeserializeOwned + 'static,
{
    let connection = ctx().connection;
    LocalResource::new(move || {
        let request = if active() {
            timer.track();
            let connection = connection.get();
            let path = path();
            Some((connection, path))
        } else {
            None
        };
        async move {
            match request {
                Some((connection, path)) => Some(connection.get::<T>(&path).await),
                None => None,
            }
        }
    })
}

/// A resource that fetches `path` again when the connection changes or the
/// timer ticks, keeping the node's 404 and 503 answers as `Ok(Err(message))`
/// so the caller can show its empty state. Every other failure stays
/// `Err(message)`.
pub fn polled_soft<T>(
    path: impl Fn() -> String + Send + Sync + 'static,
) -> LocalResource<Result<Result<T, String>, String>>
where
    T: serde::de::DeserializeOwned + 'static,
{
    let Ctx {
        connection, tick, ..
    } = ctx();
    LocalResource::new(move || {
        tick.track();
        let connection = connection.get();
        let path = path();
        async move { connection.get_soft::<T>(&path).await }
    })
}

/// A resource that fetches `path` once, and again when the connection
/// changes: for pages the node renders once too.
pub fn fetched<T>(
    path: impl Fn() -> String + Send + Sync + 'static,
) -> LocalResource<Result<T, String>>
where
    T: serde::de::DeserializeOwned + 'static,
{
    let connection = ctx().connection;
    LocalResource::new(move || {
        let connection = connection.get();
        let path = path();
        async move { connection.get::<T>(&path).await }
    })
}

#[component]
pub fn App() -> impl IntoView {
    let ctx = Ctx {
        connection: RwSignal::new(initial_connection()),
        route: RwSignal::new(current_route()),
        tick: RwSignal::new(0),
        chart_tick: RwSignal::new(0),
        clock: RwSignal::new(unix_now()),
        recent: RwSignal::new(Vec::with_capacity(PAGE_SIZE)),
        live: RwSignal::new(Feed::Connecting),
        site: RwSignal::new(None),
        frame: PageFrame::default(),
    };
    provide_context(ctx);
    set_interval(move || ctx.tick.update(|tick| *tick += 1), REFRESH);
    set_interval(
        move || ctx.chart_tick.update(|tick| *tick += 1),
        CHART_REFRESH,
    );
    set_interval(move || ctx.clock.set(unix_now()), Duration::from_secs(1));
    // Links change the fragment; a new page starts at the top, as a new
    // document from the node does.
    let _listener = window_event_listener(leptos::ev::hashchange, move |_| {
        ctx.route.set(current_route());
        window().scroll_to_with_x_and_y(0.0, 0.0);
    });
    start_live_feed(ctx);
    load_site(ctx);
    keep_title(ctx);

    view! {
        <Header />
        <main class="container">
            <Trail />
            {move || match ctx.route.get() {
                Route::Dashboard { page: _ } => view! { <OverviewPage /> }.into_any(),
                Route::Shares { page } => view! { <SharesPage page=page /> }.into_any(),
                Route::Blocks { page } => view! { <BlocksPage page=page /> }.into_any(),
                Route::Block(hash) => view! { <BlockPage hash=hash /> }.into_any(),
                Route::Miners { page } => view! { <MinersPage page=page /> }.into_any(),
                Route::Miner { address, page } => {
                    view! { <MinerPage address=address page=page /> }.into_any()
                }
                Route::Share(hash) => view! { <SharePage hash=hash /> }.into_any(),
                Route::Payouts { page } => view! { <PayoutsPage page=page /> }.into_any(),
                Route::Peers => view! { <PeersPage /> }.into_any(),
                Route::Help => view! { <HelpPage /> }.into_any(),
                Route::Settings => view! { <SettingsPage /> }.into_any(),
                Route::Search(text) => view! { <SearchPage text=text /> }.into_any(),
            }}
        </main>
        <Footer />
    }
}

/// Ask the node which chain it mines, again when the connection changes.
fn load_site(ctx: Ctx) {
    Effect::new(move |_| {
        let connection = ctx.connection.get();
        spawn_local(async move {
            ctx.site.set(connection.get::<Site>("/network").await.ok());
        });
    });
}

/// Name the browser tab as the node names its pages.
fn keep_title(ctx: Ctx) {
    Effect::new(move |_| {
        let badge = ctx
            .site
            .with(|site| site.as_ref().map(|site| site.badge.clone()))
            .unwrap_or_default();
        let title = format!("{} \u{b7} P2Pool v2 \u{b7} {badge}", ctx.frame.title.get());
        document().set_title(title.trim_end_matches([' ', '\u{b7}']));
    });
}

/// Put a live share at the top of `shares`. A share replaces any at its
/// height or above, as a reorg would, and the list keeps [`PAGE_SIZE`]
/// shares at most.
pub fn push_live_share(shares: &mut Vec<Share>, share: Share) {
    shares.retain(|kept| kept.height < share.height);
    shares.insert(0, share);
    shares.truncate(PAGE_SIZE);
}

/// Why the feed is down: the node still refuses these credentials on an
/// authenticated route, or the socket failed for another reason. Skipped
/// when there is no password to refuse (a public node then opens `/ws` bare).
async fn feed_outage(connection: &Connection) -> Feed {
    if connection.refused("/metrics").await {
        return Feed::Unauthorized;
    }
    Feed::Offline
}

/// True while the app still uses the connection a feed run started for. A
/// run for an older connection must not write the header state or the recent
/// shares after a new connection has taken over.
fn feed_is_current(connection: &RwSignal<Connection>, watched: &Connection) -> bool {
    connection.with_untracked(|now| now == watched)
}

/// True when a socket that did open stayed up long enough that its close
/// means the node or a proxy dropped a healthy feed, not that connecting
/// failed. A healthy close is reopened without showing the feed as offline.
fn was_healthy(was_open: bool, open_for: Duration) -> bool {
    was_open && open_for >= HEALTHY_CONNECTION
}

/// Counts the healthy closes that reopened at once in a row.
#[derive(Debug, Default)]
struct QuickReopens(u32);

impl QuickReopens {
    /// True when a socket that closed may reopen at once without showing the
    /// feed as offline. A steady socket clears the count; a socket that
    /// reached MAX_QUICK_REOPENS or was not healthy resets it for after the
    /// outage wait.
    fn allow(&mut self, was_open: bool, open_for: Duration) -> bool {
        if open_for >= STEADY_CONNECTION {
            self.0 = 0;
        }
        if was_healthy(was_open, open_for) && self.0 < MAX_QUICK_REOPENS {
            self.0 += 1;
            true
        } else {
            self.0 = 0;
            false
        }
    }
}

/// Run `feed` for the connection the app uses now, and start it over whenever
/// the connection changes. The previous run is cancelled.
fn for_each_connection<F, Fut>(connection: RwSignal<Connection>, feed: F)
where
    F: Fn(Connection) -> Fut + 'static,
    Fut: Future<Output = ()> + 'static,
{
    Effect::new(move |_| {
        let current = connection.get();
        spawn_local_scoped_with_cancellation(feed(current));
    });
}

/// Keep `recent` filled: seed it from `/shares`, then add `/ws` share
/// events. Reopens at once when a healthy socket is closed by the node or a
/// proxy, retries after a delay when connecting fails, and starts over when
/// the connection changes.
fn start_live_feed(ctx: Ctx) {
    let Ctx {
        connection,
        recent,
        live,
        ..
    } = ctx;
    for_each_connection(connection, move |current| {
        let watched = current.clone();
        let still_current = move || feed_is_current(&connection, &watched);
        async move {
            if still_current() {
                live.set(Feed::Connecting);
            }
            if let Ok(seed) = current
                .get::<Shares>(&format!("/shares?num={PAGE_SIZE}"))
                .await
                && still_current()
            {
                let mut shares = seed.shares;
                shares.sort_by_key(|share| Reverse(share.height));
                shares.truncate(PAGE_SIZE);
                recent.set(shares);
            }
            let mut quick_reopens = QuickReopens::default();
            while still_current() {
                let opened_at = monotonic_millis();
                let mut was_open = false;
                if let Ok(socket) = WebSocket::open(&current.websocket_url()) {
                    let (mut sink, mut stream) = socket.split();
                    if sink
                        .send(Message::Text(api::SUBSCRIBE_SHARES.into()))
                        .await
                        .is_ok()
                    {
                        was_open = true;
                        if still_current() {
                            live.set(Feed::Live);
                        }
                        let mut open = true;
                        while open && still_current() {
                            match stream.next().await {
                                Some(Ok(Message::Text(text))) => {
                                    if still_current()
                                        && let Some(share) = api::parse_share_event(&text)
                                    {
                                        recent.update(|shares| push_live_share(shares, share));
                                    }
                                }
                                Some(Ok(Message::Bytes(_))) => {}
                                Some(Err(_)) | None => open = false,
                            }
                        }
                    }
                }
                if !still_current() {
                    break;
                }
                let open_for =
                    Duration::from_millis((monotonic_millis() - opened_at).max(0.0) as u64);
                // A healthy feed was closed by the node or a proxy, as a
                // reverse proxy config reload does with close 1001. Reopen
                // at once and keep the header showing live, a bounded number
                // of times in a row; a failed connection or a socket that
                // keeps dropping shows the feed as offline and waits
                // RECONNECT.
                if quick_reopens.allow(was_open, open_for) {
                    continue;
                }
                let outage = feed_outage(&current).await;
                if still_current() {
                    live.set(outage);
                }
                pause(RECONNECT).await;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn share(height: u32, blockhash: &str) -> Share {
        Share {
            blockhash: blockhash.to_string(),
            height,
            miner_bitcoin_address: String::new(),
            miner_address: String::new(),
            timestamp: 0,
            bits: 0x1d00_ffff,
            uncles: Vec::new(),
            weak_count: 0,
        }
    }

    #[test]
    fn test_a_live_share_goes_on_top() {
        let mut shares = vec![share(2, "b"), share(1, "a")];
        push_live_share(&mut shares, share(3, "c"));
        assert_eq!(shares[0].blockhash, "c");
        assert_eq!(shares.len(), 3);
    }

    #[test]
    fn test_a_reorged_share_replaces_its_height_and_above() {
        let mut shares = vec![share(3, "c"), share(2, "b"), share(1, "a")];
        push_live_share(&mut shares, share(2, "x"));
        assert_eq!(
            shares
                .iter()
                .map(|kept| kept.blockhash.as_str())
                .collect::<Vec<_>>(),
            vec!["x", "a"]
        );
    }

    #[test]
    fn test_the_live_list_keeps_one_page() {
        let mut shares: Vec<Share> = (0..PAGE_SIZE as u32)
            .rev()
            .map(|height| share(height, "s"))
            .collect();
        push_live_share(&mut shares, share(PAGE_SIZE as u32, "new"));
        assert_eq!(shares.len(), PAGE_SIZE);
        assert_eq!(shares[0].blockhash, "new");
    }

    #[test]
    fn test_a_failed_connection_is_not_healthy() {
        assert!(!was_healthy(false, Duration::from_secs(10)));
    }

    #[test]
    fn test_a_connection_closed_at_once_is_not_healthy() {
        assert!(!was_healthy(true, Duration::from_millis(100)));
    }

    #[test]
    fn test_a_connection_closed_just_before_healthy_is_not_healthy() {
        assert!(!was_healthy(
            true,
            HEALTHY_CONNECTION - Duration::from_millis(1)
        ));
    }

    #[test]
    fn test_a_long_lived_connection_is_healthy() {
        assert!(was_healthy(true, HEALTHY_CONNECTION));
    }

    #[test]
    fn test_a_connection_closed_just_after_healthy_is_healthy() {
        assert!(was_healthy(
            true,
            HEALTHY_CONNECTION + Duration::from_millis(1)
        ));
    }

    #[test]
    fn test_healthy_closes_reopen_at_once_up_to_the_cap() {
        let mut quick_reopens = QuickReopens::default();
        let open_for = HEALTHY_CONNECTION + Duration::from_millis(1);
        for _ in 0..MAX_QUICK_REOPENS {
            assert!(quick_reopens.allow(true, open_for));
        }
        assert!(!quick_reopens.allow(true, open_for));
    }

    #[test]
    fn test_a_socket_just_under_steady_does_not_clear_the_quick_reopen_count() {
        let mut quick_reopens = QuickReopens::default();
        let drop_after = HEALTHY_CONNECTION + Duration::from_millis(1);
        assert!(quick_reopens.allow(true, drop_after));
        assert!(quick_reopens.allow(true, drop_after));
        assert!(!quick_reopens.allow(true, STEADY_CONNECTION - Duration::from_millis(1)));
    }

    #[test]
    fn test_a_steady_socket_clears_the_quick_reopen_count() {
        let mut quick_reopens = QuickReopens::default();
        let drop_after = HEALTHY_CONNECTION + Duration::from_millis(1);
        assert!(quick_reopens.allow(true, drop_after));
        assert!(quick_reopens.allow(true, drop_after));
        assert!(quick_reopens.allow(true, STEADY_CONNECTION));
        assert!(quick_reopens.allow(true, drop_after));
        assert!(!quick_reopens.allow(true, drop_after));
    }

    struct DropCounter(RwSignal<u32>);

    impl Drop for DropCounter {
        fn drop(&mut self) {
            self.0.update(|count| *count += 1);
        }
    }

    #[test]
    fn test_changing_the_connection_cancels_the_old_feed_run() {
        let _ = any_spawner::Executor::init_futures_executor();
        let owner = Owner::new();
        let connection = RwSignal::new(Connection {
            base: "https://pool.example".into(),
            user: String::new(),
            password: String::new(),
        });
        let started = RwSignal::new(0u32);
        let cancelled = RwSignal::new(0u32);
        owner.with(|| {
            for_each_connection(connection, move |_current| async move {
                let _guard = DropCounter(cancelled);
                started.update(|count| *count += 1);
                std::future::pending::<()>().await;
            });
            any_spawner::Executor::poll_local();
            assert_eq!(started.get_untracked(), 1);
            assert_eq!(cancelled.get_untracked(), 0);
            connection.set(Connection {
                base: "https://pool.example".into(),
                user: "admin".into(),
                password: "pw".into(),
            });
            any_spawner::Executor::poll_local();
            assert_eq!(started.get_untracked(), 2);
            assert_eq!(cancelled.get_untracked(), 1);
        });
    }

    #[test]
    fn test_a_feed_run_is_stale_once_the_connection_changes() {
        let connection = RwSignal::new(Connection {
            base: "https://pool.example".into(),
            user: String::new(),
            password: String::new(),
        });
        let watched = connection.get_untracked();
        assert!(feed_is_current(&connection, &watched));
        connection.set(Connection {
            base: "https://pool.example".into(),
            user: "admin".into(),
            password: "pw".into(),
        });
        assert!(!feed_is_current(&connection, &watched));
    }
}
