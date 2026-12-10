// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The sharechain tab's shares, kept in memory between requests.
//!
//! Walking the confirmed chain back over a month's window reads about 2,600
//! pages of 100 shares from the store, and the overview refreshes every 30
//! seconds while `/sharechain` answers anyone a public node lets in. The
//! cache keeps the walk's result and brings it up to the confirmed tip on
//! each read: nothing to read when the tip has not moved, only the new
//! heights when it has, only the replaced heights after a shallow
//! reorganisation, and a fresh walk after a deep one or when a wider window
//! is asked for than the cache holds.

#[cfg(test)]
mod tests;

use super::{SHARE_SERIES_MAX, SeriesSource, ShareSeriesItem, WalkEnd, share_series};
use bitcoin::BlockHash;
use p2poolv2_lib::store::hashrate_samples::RETENTION_SECS;
use std::collections::VecDeque;
use std::sync::{Mutex, MutexGuard, PoisonError};

/// The trailing hour the difficulty, uncle and weak lines look back over.
const TRAILING_SECS: u64 = 3600;

/// How many of the newest confirmed heights the cache remembers the hashes
/// of. A reorganisation that replaces no more than this many heights is
/// patched in place; a deeper one rebuilds the cache.
pub(crate) const REORG_DEPTH: u32 = 64;

/// Heights read per page when bringing the cache up to the tip.
const APPEND_PAGE: u32 = 100;

/// The sharechain tab's shares for every window up to the widest one asked
/// for so far, shared by the dashboard and `/sharechain`.
///
/// One lock guards it, held for a whole [`ShareSeriesCache::read`], store
/// reads included: concurrent requests on a cold cache wait for one walk
/// instead of each walking the store. It is the only lock taken on this
/// path, and the store reads under it take none of the API's locks, so it
/// cannot deadlock. Never hold it across an `.await`: call `read` from a
/// blocking thread.
#[derive(Default)]
pub(crate) struct ShareSeriesCache {
    series: Mutex<Series>,
}

impl ShareSeriesCache {
    fn lock(&self) -> MutexGuard<'_, Series> {
        // A panic while holding this lock leaves plain data behind, still
        // usable; the next read checks it against the tip anyway.
        self.series.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Run `read` over the shares the sharechain tab needs for
    /// `window_secs`, oldest first: every cached share from the window plus
    /// its trailing hour back from the newest share, and the one share
    /// before that, which holds the height line where the window starts
    /// with no share. Brings the cache up to `source`'s confirmed tip first.
    pub(crate) fn read<R>(
        &self,
        source: &dyn SeriesSource,
        window_secs: u64,
        read: impl FnOnce(&[ShareSeriesItem]) -> R,
    ) -> R {
        let mut series = self.lock();
        match source.tip_height() {
            Some(tip) => series.refresh(source, tip, window_secs),
            None => *series = Series::default(),
        }
        read(series.window(window_secs))
    }
}

/// What the cache holds.
#[derive(Default)]
struct Series {
    /// Shares oldest first by (time, height): every confirmed height from
    /// the walk's oldest up to the cached tip.
    items: VecDeque<ShareSeriesItem>,
    /// The confirmed hashes of the newest heights, oldest first and
    /// contiguous, ending at the cached tip; at most [`REORG_DEPTH`] of
    /// them. Empty when there is nothing to build on, so the next read
    /// rebuilds.
    recent: VecDeque<(u32, BlockHash)>,
    /// The newest share time among `items`: what windows are measured back
    /// from, as the walk measures them.
    tip_time: u64,
    /// The widest window `items` cover. `u64::MAX` once nothing older could
    /// be added: the walk reached genesis or the count ceiling, or eviction
    /// dropped shares older than retention.
    covered_secs: u64,
}

impl Series {
    /// Bring the cache up to confirmed height `tip`, wide enough for
    /// `window_secs`: patch it from the highest height whose share it still
    /// holds, or walk the store again when there is none, the gap is too
    /// long, the window is wider than the cache or a read fails.
    fn refresh(&mut self, source: &dyn SeriesSource, tip: u32, window_secs: u64) {
        let patched = match self.fork_point(source, tip) {
            Some(fork)
                if window_secs <= self.covered_secs
                    && tip.saturating_sub(fork) <= SHARE_SERIES_MAX =>
            {
                self.advance(source, fork, tip)
            }
            _ => false,
        };
        if !patched {
            self.rebuild(source, tip, window_secs);
        }
    }

    /// The highest remembered height, at or below `tip`, whose confirmed
    /// share is still the one the cache holds. `None` when none is: the
    /// cache is empty or a reorganisation replaced every remembered height.
    fn fork_point(&self, source: &dyn SeriesSource, tip: u32) -> Option<u32> {
        self.recent
            .iter()
            .rev()
            .filter(|(height, _)| *height <= tip)
            .find(|(height, hash)| source.confirmed_at(*height) == Some(*hash))
            .map(|(height, _)| *height)
    }

    /// Drop the shares above `fork` and read heights `fork + 1` to `tip`.
    /// Returns false when a read fails, leaving the cache for a rebuild.
    ///
    /// The new heights' hashes are read before their shares: a
    /// reorganisation in between then shows as a mismatch on the next read
    /// rather than as stale shares under a current hash.
    fn advance(&mut self, source: &dyn SeriesSource, fork: u32, tip: u32) -> bool {
        self.drop_above(fork);
        if fork == tip {
            return true;
        }
        let first_remembered = tip.saturating_sub(REORG_DEPTH - 1).max(fork + 1);
        let Some(hashes) = read_hashes(source, first_remembered, tip) else {
            return false;
        };
        let read_all = self.read_heights(source, fork + 1, tip);
        self.recent.extend(hashes);
        let excess = self.recent.len().saturating_sub(REORG_DEPTH as usize);
        self.recent.drain(..excess);
        self.evict();
        read_all
    }

    /// Insert the confirmed shares from `lowest` to `tip`, a page at a time.
    /// Returns false when a page read fails.
    fn read_heights(&mut self, source: &dyn SeriesSource, lowest: u32, tip: u32) -> bool {
        (lowest..=tip)
            .step_by(APPEND_PAGE as usize)
            .all(|page_lowest| {
                let page_highest = page_lowest.saturating_add(APPEND_PAGE - 1).min(tip);
                match source.page(page_lowest, page_highest) {
                    Some(page) => {
                        page.into_iter().for_each(|item| self.insert(item));
                        true
                    }
                    None => false,
                }
            })
    }

    /// Walk the store again from `tip` over `window_secs` and its trailing
    /// hour. A failed read leaves the walk's shares to serve this request
    /// with nothing remembered, so the next read walks again.
    fn rebuild(&mut self, source: &dyn SeriesSource, tip: u32, window_secs: u64) {
        let recent = read_hashes(source, tip.saturating_sub(REORG_DEPTH - 1), tip);
        let (items, end) = share_series(source, tip, window_secs);
        self.tip_time = items
            .iter()
            .map(|item| u64::from(item.time))
            .max()
            .unwrap_or(0);
        self.items = VecDeque::from(items);
        self.covered_secs = match end {
            WalkEnd::Window => window_secs,
            WalkEnd::Genesis | WalkEnd::Ceiling => u64::MAX,
            WalkEnd::Failed => 0,
        };
        self.recent = match (end, recent) {
            (WalkEnd::Failed, _) | (_, None) => VecDeque::new(),
            (_, Some(recent)) => recent,
        };
    }

    /// Forget the shares and hashes above `fork`.
    fn drop_above(&mut self, fork: u32) {
        let holds_above = self
            .recent
            .back()
            .is_some_and(|(cached_tip, _)| *cached_tip > fork);
        if holds_above {
            self.items.retain(|item| item.height <= fork);
            self.recent.retain(|(height, _)| *height <= fork);
            self.tip_time = self
                .items
                .iter()
                .map(|item| u64::from(item.time))
                .max()
                .unwrap_or(0);
        }
    }

    /// Insert one share in (time, height) order. A new share almost always
    /// goes last, so this is a push in the common case.
    fn insert(&mut self, item: ShareSeriesItem) {
        self.tip_time = self.tip_time.max(u64::from(item.time));
        let key = (item.time, item.height);
        let position = self
            .items
            .partition_point(|held| (held.time, held.height) <= key);
        self.items.insert(position, item);
    }

    /// Drop shares older than retention plus the trailing hour, then down to
    /// the count ceiling, oldest first. Anything dropped could never be
    /// asked for again, so the cache then covers every window.
    fn evict(&mut self) {
        let horizon = self.tip_time.saturating_sub(RETENTION_SECS + TRAILING_SECS);
        let held = self.items.len();
        while self
            .items
            .front()
            .is_some_and(|front| u64::from(front.time) < horizon)
        {
            self.items.pop_front();
        }
        let excess = self.items.len().saturating_sub(SHARE_SERIES_MAX as usize);
        self.items.drain(..excess);
        if self.items.len() < held {
            self.covered_secs = u64::MAX;
        }
    }

    /// The shares for `window_secs`: from the window plus its trailing hour
    /// back from the newest share, and the one share before that.
    fn window(&mut self, window_secs: u64) -> &[ShareSeriesItem] {
        let cutoff = self
            .tip_time
            .saturating_sub(window_secs.saturating_add(TRAILING_SECS));
        let items = self.items.make_contiguous();
        let start = items
            .partition_point(|item| u64::from(item.time) < cutoff)
            .saturating_sub(1);
        &items[start..]
    }
}

/// The confirmed hashes from `lowest` to `highest`, oldest first; `None`
/// when any read fails.
fn read_hashes(
    source: &dyn SeriesSource,
    lowest: u32,
    highest: u32,
) -> Option<VecDeque<(u32, BlockHash)>> {
    (lowest..=highest)
        .map(|height| source.confirmed_at(height).map(|hash| (height, hash)))
        .collect()
}
