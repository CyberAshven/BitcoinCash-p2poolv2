// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The shares page, as `/dashboard/shares` shows it: the whole confirmed
//! share chain, newest first, `PAGE_SIZE` heights to a page, uncles under
//! the share that includes them. Its live switch (stored as `p2pool.live`,
//! off until turned on) leads page 1 with the `/ws` feed's newest shares and
//! re-fetches the page on the app's 30-second tick.

use super::overview::{share_hashes, share_rows, shares_table};
use crate::api::{ChainInfo, Share, Shares};
use crate::app::{Ctx, ctx, flip, stored_opt_in_flag};
use crate::layout::{Crumb, ErrorPage, dashboard_crumb, loading, pager};
use crate::route::{PAGE_SIZE, Paging, Route, Tab};
use leptos::prelude::*;
use serde::de::DeserializeOwned;
use std::cmp::Reverse;
use std::collections::HashSet;

/// A resource's value once it loaded, without copying the value.
fn loaded<T: 'static, R>(
    resource: &LocalResource<Result<T, String>>,
    read: impl FnOnce(&T) -> R,
) -> Option<R> {
    resource.with(|value| match value {
        Some(Ok(value)) => Some(read(value)),
        _ => None,
    })
}

/// The empty-state text before any chain exists. A page that missed the
/// chain says so in the page body's [empty_state] instead.
const NO_CHAIN_YET: &str =
    "No confirmed shares yet. Point a miner at this node's stratum port to get started.";

/// A resource that fetches `path` once, again when the connection changes,
/// and -- while the live switch is on -- on the app's 30-second tick, the
/// way [crate::app::polled] does. The tick is read inside the initializer
/// exactly where [crate::app::fetched] reads the connection, so its
/// dependency is tracked there: a page with the switch off loads once, a
/// page with it on refetches every tick and at once when the switch flips.
fn fetched_live<T>(
    live: RwSignal<bool>,
    path: impl Fn() -> String + Send + Sync + 'static,
) -> LocalResource<Result<T, String>>
where
    T: DeserializeOwned + 'static,
{
    let Ctx {
        connection, tick, ..
    } = ctx();
    LocalResource::new(move || {
        //* Join the 30-second tick only while the switch is on.
        if live.get() {
            tick.get();
        }
        let connection = connection.get();
        let path = path();
        async move { connection.get::<T>(&path).await }
    })
}

/// One page of the confirmed share chain, newest first, each share followed
/// by the uncles it includes, exactly as the node's `/dashboard/shares`
/// serves them. The window comes from `/shares`, whose `to` height is
/// inclusive: `to` down to `to - PAGE_SIZE + 1`, clamped to the chain the
/// node has.
///
/// The live switch in the heading stores itself as `p2pool.live`, off on a
/// first visit. On, the chain and blocks resources re-fetch on the app's
/// 30-second tick, the page follows each chain resolution to its window,
/// and page 1 leads with the `/ws` feed; off, the page loads once, as it
/// did before the switch existed.
#[component]
pub fn SharesPage(page: usize) -> impl IntoView {
    let context = ctx();
    context.frame.set(
        "Shares",
        Tab::None,
        vec![dashboard_crumb(), Crumb::here("Shares")],
    );
    let connection = context.connection;
    let recent = context.recent;
    //* The stored switch: [stored_opt_in_flag] reads only "1" as on, so a
    //* first visit finds it off.
    let live = RwSignal::new(stored_opt_in_flag("p2pool.live"));
    let chain = fetched_live::<ChainInfo>(live, || "/chain_info".into());
    // The fetch depends on `chain`, but a fetcher that waits on it forever
    // would hold this resource's own worker, which must stay free to re-run
    // once `chain` resolves. So while the tip is unknown it answers at once
    // with `None`, and the render below still shows the loading panel until
    // the real page arrives. The window is `to` down from the clamped tip.
    let page_shares: LocalResource<Result<Option<Shares>, String>> =
        LocalResource::new(move || {
            //* Follow the connection and the chain, and only those: while
            //* the switch is on, fetched_live joins the tick and each of
            //* its resolutions lands here once, where ticking here too
            //* would fetch the same window twice per tick.
            let connection = connection.get();
            let tip = loaded(&chain, |info| info.chain_tip_height).flatten();
            async move {
                let Some(tip) = tip else {
                    return Ok(None);
                };
                let skipped = Paging::of(page, tip as usize + 1).skipped();
                let to = tip.saturating_sub(u32::try_from(skipped).unwrap_or(u32::MAX));
                let shares = connection
                    .get::<Shares>(&format!("/shares?to={to}&num={PAGE_SIZE}"))
                    .await?;
                Ok(Some(shares))
            }
        });
    let membership = LocalResource::new(move || {
        //* Follow `page_shares` and `live`; `page_shares` already advances
        //* once per live tick via `chain`, so ticking here too would fetch
        //* `/found_block_shares` twice per tick.
        let connection = connection.get();
        let page_hashes = loaded(&page_shares, |shares| {
            shares
                .as_ref()
                .map(|shares| share_hashes(&shares.shares))
                .unwrap_or_default()
        })
        .unwrap_or_default();
        let feed_hashes = if live.get() && page == 1 {
            recent.with_untracked(|shares| share_hashes(shares))
        } else {
            Vec::new()
        };
        let mut seen = HashSet::with_capacity(page_hashes.len() + feed_hashes.len());
        let mut hashes = Vec::with_capacity(page_hashes.len() + feed_hashes.len());
        for hash in page_hashes.into_iter().chain(feed_hashes) {
            if seen.insert(hash.clone()) {
                hashes.push(hash);
            }
        }
        async move { connection.found_block_shares(&hashes).await }
    });
    let found = Memo::new(move |_| loaded(&membership, |found| found.clone()).unwrap_or_default());
    //* A failed request takes the whole page: the node's error page owns
    //* the frame title, so it replaces the panel instead of nesting in
    //* it. The memo notifies only when a request crosses into or out of
    //* failure, so the heading -- and the switch's keyboard focus --
    //* survives polls, feed shares and the switch itself.
    let failure: Memo<Option<String>> = Memo::new(move |_| match chain.get() {
        Some(Err(message)) => Some(message),
        _ => match page_shares.get() {
            Some(Err(message)) => Some(message),
            _ => None,
        },
    });
    move || match failure.get() {
        Some(message) => view! { <ErrorPage message=message /> }.into_any(),
        None => {
            //* Keep the tip note and the list in closures of their own:
            //* each rebuilds where it reads, never the heading the switch
            //* lives in.
            let tip_note = move || {
                let polled_tip = loaded(&chain, |info| info.chain_tip_height).flatten();
                let tip = with_feed(page, live, recent, |feed| page_tip(polled_tip, feed));
                view! {
                    <span class="panel-note">
                        "newest first, uncles under the share that includes them"
                        {tip.map(|tip| format!(" \u{b7} tip {tip}"))}
                    </span>
                }
                .into_any()
            };
            let body = move || {
                //* Read the feed only when it feeds this page: with the
                //* switch off or past page 1 it reads as empty, so a new
                //* share must not re-render the table.
                with_feed(page, live, recent, |feed| match chain.get() {
                    //* A request failure leaves through the outer match
                    //* above; until that swap it reads as still loading.
                    None | Some(Err(_)) => loading(),
                    Some(Ok(_)) => {
                        let polled_tip = loaded(&chain, |info| info.chain_tip_height).flatten();
                        match page_tip(polled_tip, feed) {
                            None => empty_state(NO_CHAIN_YET),
                            Some(tip) => match page_shares.get() {
                                None | Some(Ok(None)) | Some(Err(_)) => loading(),
                                Some(Ok(Some(page_of_shares))) => {
                                    shares_body(page, tip, feed, found, page_of_shares.shares)
                                }
                            },
                        }
                    }
                })
            };
            shares_shell(live, tip_note, body)
        }
    }
}

/// The empty-state line under the heading, with `text`.
fn empty_state(text: &str) -> AnyView {
    view! { <p class="empty-state">{text}</p> }.into_any()
}

/// The `/ws` feed read only when it feeds this page: `read` sees the feed
/// on page 1 with the switch on, and an empty slice otherwise, so a new
/// share never re-renders a page that does not show it.
fn with_feed<R>(
    page: usize,
    live: RwSignal<bool>,
    recent: RwSignal<Vec<Share>>,
    read: impl FnOnce(&[Share]) -> R,
) -> R {
    if live.get() && page == 1 {
        recent.with(|shares| read(shares))
    } else {
        read(&[])
    }
}

/// The tip the heading note and the pager share.
fn page_tip(polled: Option<u32>, feed: &[Share]) -> Option<u32> {
    //* Whichever side knows the taller chain leads the tip: the feed
    //* moves it between polls, the poll settles it.
    polled.max(feed.first().map(|share| share.height))
}

/// The panel that holds the page: its heading carries the tip note and
/// the live switch, `body` shows the list. It is built once per view,
/// outside the closures that rebuild on each change, so the switch under
/// the keyboard is never recreated.
fn shares_shell(live: RwSignal<bool>, tip_note: impl IntoView, body: impl IntoView) -> AnyView {
    view! {
        <div class="panel">
            <h2 class="hashrate-head">
                "Shares"
                {tip_note}
                <span class="range-group">
                    <button
                        class="live-switch"
                        type="button"
                        role="switch"
                        aria-checked=move || live.get().to_string()
                        on:click=flip(live, "p2pool.live")
                    >
                        <span class="live-switch-track" aria-hidden="true"></span>
                        "live"
                    </button>
                </span>
            </h2>
            {body}
        </div>
    }
    .into_any()
}

/// The list under the heading: the page's table of [merge_live]'s rows --
/// the feed's leading shares over the fetched window -- with the pager
/// under it, or the empty line when the page holds no shares.
fn shares_body(
    page: usize,
    tip: u32,
    recent: &[Share],
    found: Memo<HashSet<String>>,
    page_shares: Vec<Share>,
) -> AnyView {
    //* Merge the feed above the window, then expand every share's uncles
    //* under it, off or on alike.
    let merged = merge_live(page_shares, recent);
    let rows = found.with(|found| share_rows(&merged, found));
    let paging = Paging::of(page, tip as usize + 1);
    if rows.is_empty() {
        empty_state("No shares on this page.")
    } else {
        view! {
            {shares_table(rows)}
            {pager(paging.page, paging.pages, |page| Route::Shares { page })}
        }
        .into_any()
    }
}

/// `fetched`, the page's window from `/shares`, led by the `/ws` feed's
/// shares above it, newest first.
///
/// Page 1's window tops out at the chain tip, so a feed share strictly
/// above the window's top is newer than the fetch holds: the feed sees a
/// share as `/ws` confirms it, the window as its fetch last ran. Inside
/// the window the fetched rows stay the authority -- a feed row at or below
/// the top is a duplicate, or a copy of a share a reorg has since replaced
/// -- so it is dropped and the next poll settles it.
fn merge_live(mut fetched: Vec<Share>, feed: &[Share]) -> Vec<Share> {
    //* Order the window newest first first: its top is the boundary a feed
    //* share must be above to lead.
    fetched.sort_by_key(|share| Reverse(share.height));
    let top = fetched.first().map(|share| share.height);
    //* Lead with the feed's newer shares, then the window, and sort the two
    //* newest-first lists into one.
    let mut merged = Vec::with_capacity(fetched.len() + feed.len());
    merged.extend(
        feed.iter()
            .filter(|share| top.is_none_or(|top| share.height > top))
            .cloned(),
    );
    merged.extend(fetched);
    merged.sort_by_key(|share| Reverse(share.height));
    merged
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

    fn heights_and_hashes(shares: &[Share]) -> Vec<(u32, &str)> {
        shares
            .iter()
            .map(|row| (row.height, row.blockhash.as_str()))
            .collect()
    }

    #[test]
    fn merge_live_leads_with_the_feeds_shares_above_the_window() {
        let merged = merge_live(
            vec![share(30, "w"), share(29, "v")],
            &[share(32, "c"), share(31, "b")],
        );
        assert_eq!(
            heights_and_hashes(&merged),
            vec![(32, "c"), (31, "b"), (30, "w"), (29, "v")]
        );
    }

    #[test]
    fn merge_live_drops_feed_shares_the_window_already_holds() {
        let merged = merge_live(vec![share(30, "w"), share(29, "v")], &[share(29, "v")]);
        assert_eq!(heights_and_hashes(&merged), vec![(30, "w"), (29, "v")]);
    }

    #[test]
    fn merge_live_keeps_the_fetched_copy_of_a_reorged_tip() {
        let merged = merge_live(vec![share(30, "w")], &[share(30, "x")]);
        assert_eq!(heights_and_hashes(&merged), vec![(30, "w")]);
    }

    #[test]
    fn merge_live_orders_an_unsorted_window_newest_first() {
        let merged = merge_live(vec![share(29, "v"), share(30, "w")], &[]);
        assert_eq!(heights_and_hashes(&merged), vec![(30, "w"), (29, "v")]);
    }

    #[test]
    fn merge_live_keeps_the_feed_when_the_window_is_empty() {
        let merged = merge_live(Vec::new(), &[share(5, "s")]);
        assert_eq!(heights_and_hashes(&merged), vec![(5, "s")]);
    }
}
