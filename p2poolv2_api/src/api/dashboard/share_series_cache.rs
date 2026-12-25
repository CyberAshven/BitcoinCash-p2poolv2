// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The sharechain tab's shares, kept in memory between requests.
//!
//! Walking the confirmed chain back over a month's window reads about 2,600
//! pages of 100 shares from the store, and the overview refreshes every 30
//! seconds while `/sharechain` answers anyone a public node lets in. The
//! cache keeps the walk's result and brings it up to the confirmed tip on
//! each read: nothing to read when the tip has not moved, only the new
//! heights when it has, only the replaced heights after a shallow
//! reorganisation, and a fresh walk after a deep one or when a read reaches
//! back further than the cache holds.

#[cfg(test)]
mod tests;

use super::{SHARE_SERIES_MAX, SeriesSource, ShareSeriesItem, WalkEnd, share_series};
use bitcoin::BlockHash;
use p2poolv2_lib::store::hashrate_samples::RETENTION_SECS;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tokio::sync::Mutex as AsyncMutex;
use tokio::task::{JoinError, spawn_blocking};

/// The trailing hour the difficulty, uncle and weak lines look back over.
const TRAILING_SECS: u64 = 3600;

/// How much older than retention and its trailing hour a share may be and
/// still be kept: room for chart samples that lag the newest share, as the
/// sampler ticks once a minute and a share may be dated ahead of the clock.
/// A read reaching back past what eviction keeps walks the store again.
const EVICTION_SLACK_SECS: u64 = 3600;

/// How many of the newest confirmed heights the cache remembers the hashes
/// of. A reorganisation that replaces no more than this many heights is
/// patched in place; a deeper one rebuilds the cache.
pub(crate) const REORG_DEPTH: u32 = 64;

/// Heights read per page when bringing the cache up to the tip.
const APPEND_PAGE: u32 = 100;

/// The sharechain tab's shares for every window up to the widest one asked
/// for so far, shared by the dashboard and `/sharechain`.
///
/// Requests read it one at a time, store reads included
/// ([`ShareSeriesCache::read_in_turn`]): concurrent requests on a cold cache
/// wait for one walk instead of each walking the store. They wait for their
/// turn, an async lock, before they take a blocking thread, and take none of
/// the API's read slots ([`crate::api::store_read`]): a waiting request would
/// keep either from every other reader.
///
/// The lock on the series is taken after the turn and only by the task that
/// has it, and the store reads under it take none of the API's locks, so the
/// two cannot deadlock. Never hold it across an `.await`.
#[derive(Default)]
pub(crate) struct ShareSeriesCache {
    turn: Arc<AsyncMutex<()>>,
    series: Mutex<Series>,
}

impl ShareSeriesCache {
    fn lock(&self) -> MutexGuard<'_, Series> {
        // A panic while holding this lock leaves plain data behind, still
        // usable; the next read checks it against the tip anyway.
        self.series.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Run `read` over the shares the sharechain tab needs ([`Self::read`])
    /// on a blocking thread, once every read before it has ended.
    ///
    /// The turn belongs to that task, not to the request: a read whose client
    /// has gone keeps it until its shares are in the cache.
    pub(crate) async fn read_in_turn<R: Send + 'static>(
        self: Arc<Self>,
        source: Arc<impl SeriesSource + Send + Sync + 'static>,
        window_secs: u64,
        oldest_sample: Option<u64>,
        read: impl FnOnce(&[ShareSeriesItem]) -> R + Send + 'static,
    ) -> Result<R, JoinError> {
        let turn = Arc::clone(&self.turn).lock_owned().await;
        spawn_blocking(move || {
            let _turn = turn;
            self.read(source.as_ref(), window_secs, oldest_sample, read)
        })
        .await
    }

    /// Run `read` over the shares the sharechain tab needs, oldest first:
    /// every cached share from the cutoff on, and the one share before it,
    /// which holds the height line where the chart starts with no share.
    ///
    /// The cutoff is `window_secs` plus the trailing hour back from the
    /// newest share, or the trailing hour before `oldest_sample` (the time
    /// of the chart's first sample) when that is earlier: the samples are
    /// timed by the sampler, not by the shares, and can lag them. Brings
    /// the cache up to `source`'s confirmed tip first.
    fn read<R>(
        &self,
        source: &dyn SeriesSource,
        window_secs: u64,
        oldest_sample: Option<u64>,
        read: impl FnOnce(&[ShareSeriesItem]) -> R,
    ) -> R {
        let reach = Reach {
            window_secs,
            oldest_sample,
        };
        let mut series = self.lock();
        match source.tip_height() {
            Some(tip) => series.refresh(source, tip, reach),
            None => *series = Series::default(),
        }
        let cutoff = series.cutoff(reach);
        read(series.window(cutoff))
    }
}

/// How far back one read needs shares.
#[derive(Clone, Copy)]
struct Reach {
    window_secs: u64,
    oldest_sample: Option<u64>,
}

/// What the cache holds.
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
    /// The earliest time from which `items` hold every share a walk would,
    /// with the share before it: a read whose cutoff is at or after this is
    /// served from memory. An absolute time, so a reorganisation that lowers
    /// `tip_time` moves the cutoffs earlier than it and forces a walk.
    /// `u64::MAX` when nothing is covered.
    covered_from: u64,
}

impl Default for Series {
    fn default() -> Self {
        Self {
            items: VecDeque::new(),
            recent: VecDeque::new(),
            tip_time: 0,
            covered_from: u64::MAX,
        }
    }
}

impl Series {
    /// Where a read of `reach` starts: its window plus the trailing hour
    /// back from the newest share, or the trailing hour before its oldest
    /// sample when that is earlier.
    fn cutoff(&self, reach: Reach) -> u64 {
        let by_window = self
            .tip_time
            .saturating_sub(reach.window_secs.saturating_add(TRAILING_SECS));
        reach.oldest_sample.map_or(by_window, |oldest| {
            by_window.min(oldest.saturating_sub(TRAILING_SECS))
        })
    }

    fn covers(&self, reach: Reach) -> bool {
        self.covered_from <= self.cutoff(reach)
    }

    /// Bring the cache up to confirmed height `tip`, covering `reach`:
    /// patch it from the highest height whose share it still holds, or walk
    /// the store again when there is none, the gap is too long, the read
    /// reaches back past the cache, or a read fails.
    fn refresh(&mut self, source: &dyn SeriesSource, tip: u32, reach: Reach) {
        let patched = match self.fork_point(source, tip) {
            Some((fork, fork_hash))
                if self.covers(reach) && tip.saturating_sub(fork) <= SHARE_SERIES_MAX =>
            {
                self.advance(source, fork, fork_hash, tip)
            }
            _ => false,
        };
        if !patched || !self.covers(reach) {
            self.rebuild(source, tip, reach);
        }
    }

    /// The highest remembered height, at or below `tip`, whose confirmed
    /// share is still the one the cache holds, with its hash. `None` when
    /// none is: the cache is empty or a reorganisation replaced every
    /// remembered height.
    fn fork_point(&self, source: &dyn SeriesSource, tip: u32) -> Option<(u32, BlockHash)> {
        self.recent
            .iter()
            .rev()
            .filter(|(height, _)| *height <= tip)
            .find(|(height, hash)| source.confirmed_at(*height) == Some(*hash))
            .copied()
    }

    /// Drop the shares above `fork` and read heights `fork + 1` to `tip`.
    /// Returns false when a read fails or the store reorganised below the
    /// new heights while they were read, leaving the cache for a rebuild.
    ///
    /// The new heights' hashes are read before their shares, and the fork's
    /// hash is checked again after them: a reorganisation above the fork in
    /// between shows as a mismatch on the next read rather than as stale
    /// shares under a current hash, and one at or below the fork fails this
    /// read instead of keeping the replaced shares under the new ones.
    fn advance(
        &mut self,
        source: &dyn SeriesSource,
        fork: u32,
        fork_hash: BlockHash,
        tip: u32,
    ) -> bool {
        self.drop_above(fork);
        if fork == tip {
            return true;
        }
        let first_remembered = tip.saturating_sub(REORG_DEPTH - 1).max(fork + 1);
        let Some(hashes) = read_hashes(source, first_remembered, tip) else {
            return false;
        };
        if !self.read_heights(source, fork + 1, tip) || source.confirmed_at(fork) != Some(fork_hash)
        {
            return false;
        }
        self.recent.extend(hashes);
        let excess = self.recent.len().saturating_sub(REORG_DEPTH as usize);
        self.recent.drain(..excess);
        self.evict();
        true
    }

    /// Insert the confirmed shares from `lowest` to `tip`, a page at a time.
    /// Returns false when a page read fails or misses a height.
    fn read_heights(&mut self, source: &dyn SeriesSource, lowest: u32, tip: u32) -> bool {
        (lowest..=tip)
            .step_by(APPEND_PAGE as usize)
            .all(|page_lowest| {
                let page_highest = page_lowest.saturating_add(APPEND_PAGE - 1).min(tip);
                match source.page(page_lowest, page_highest) {
                    Some(page) if page.len() == (page_highest - page_lowest + 1) as usize => {
                        page.into_iter().for_each(|item| self.insert(item));
                        true
                    }
                    _ => false,
                }
            })
    }

    /// Walk the store again from `tip` back far enough for `reach`. When
    /// the reach's oldest sample lies before the window the walk measured,
    /// walk once more, back to that sample's trailing hour.
    fn rebuild(&mut self, source: &dyn SeriesSource, tip: u32, reach: Reach) {
        let end = self.walk(source, tip, reach.window_secs);
        if end == WalkEnd::Window && !self.covers(reach) {
            let wider = self
                .tip_time
                .saturating_sub(self.cutoff(reach))
                .saturating_sub(TRAILING_SECS);
            self.walk(source, tip, wider);
        }
    }

    /// Replace the cache with a walk from `tip` over `window_secs` and its
    /// trailing hour. A failed read leaves the walk's shares to serve this
    /// request with nothing remembered or covered, so the next read walks
    /// again.
    fn walk(&mut self, source: &dyn SeriesSource, tip: u32, window_secs: u64) -> WalkEnd {
        let recent = read_hashes(source, tip.saturating_sub(REORG_DEPTH - 1), tip);
        let (items, end) = share_series(source, tip, window_secs);
        self.tip_time = items
            .iter()
            .map(|item| u64::from(item.time))
            .max()
            .unwrap_or(0);
        self.items = VecDeque::from(items);
        self.covered_from = match end {
            WalkEnd::Window => self
                .tip_time
                .saturating_sub(window_secs.saturating_add(TRAILING_SECS)),
            WalkEnd::Genesis | WalkEnd::Ceiling => 0,
            WalkEnd::Failed => u64::MAX,
        };
        self.recent = match (end, recent) {
            (WalkEnd::Failed, _) | (_, None) => VecDeque::new(),
            (_, Some(recent)) => recent,
        };
        end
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

    /// Drop shares older than retention, its trailing hour and the slack,
    /// keeping the newest of them: it holds the height line where the
    /// oldest window starts. Then trim to the count ceiling, oldest first;
    /// a walk stops at the same count, so the trimmed cache still matches
    /// one.
    fn evict(&mut self) {
        let horizon = self
            .tip_time
            .saturating_sub(RETENTION_SECS + TRAILING_SECS + EVICTION_SLACK_SECS);
        let held = self.items.len();
        while self
            .items
            .get(1)
            .is_some_and(|next| u64::from(next.time) < horizon)
        {
            self.items.pop_front();
        }
        if self.items.len() < held {
            self.covered_from = self.covered_from.max(horizon);
        }
        let excess = self.items.len().saturating_sub(SHARE_SERIES_MAX as usize);
        self.items.drain(..excess);
    }

    /// The shares from `cutoff` on, and the one share before it.
    fn window(&mut self, cutoff: u64) -> &[ShareSeriesItem] {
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
