// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;
use crate::api::dashboard::history::Sample;
use crate::api::dashboard::pages::sharechain_series;
use bitcoin::hashes::Hash;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::oneshot;

/// A confirmed chain held in memory, one share per height from genesis, that
/// counts its page reads and can be extended or reorganised between reads.
struct FakeChain {
    shares: Mutex<Vec<(BlockHash, ShareSeriesItem)>>,
    page_reads: AtomicUsize,
    /// How many of the next page reads come back one height short, as a
    /// store range scan that stops at an iterator error does.
    short_pages: AtomicUsize,
    /// A reorganisation, `(from_height, branch)`, the next page read
    /// applies before it reads: the store reorganising while the cache
    /// reads it.
    reorganise_on_page: Mutex<Option<(u32, u8)>>,
}

fn share_hash(height: u32, branch: u8) -> BlockHash {
    let mut bytes = [0u8; 32];
    bytes[..4].copy_from_slice(&height.to_le_bytes());
    bytes[4] = branch;
    BlockHash::from_byte_array(bytes)
}

fn share_item(height: u32, time: u32) -> ShareSeriesItem {
    let uncle_times = if height.is_multiple_of(7) {
        vec![time.saturating_sub(5)]
    } else {
        Vec::new()
    };
    ShareSeriesItem {
        time,
        height,
        difficulty: 1000.0 + f64::from(height),
        uncle_times,
        weak_count: (height % 3) as u16,
    }
}

impl FakeChain {
    /// Heights 0 to `tip`, `interval` seconds apart, the newest at
    /// `newest_time`.
    fn new(tip: u32, interval: u32, newest_time: u32) -> Self {
        let mut shares = Vec::with_capacity(tip as usize + 1);
        for height in 0..=tip {
            let time = newest_time - (tip - height) * interval;
            shares.push((share_hash(height, 0), share_item(height, time)));
        }
        Self {
            shares: Mutex::new(shares),
            page_reads: AtomicUsize::new(0),
            short_pages: AtomicUsize::new(0),
            reorganise_on_page: Mutex::new(None),
        }
    }

    fn pages(&self) -> usize {
        self.page_reads.load(Ordering::SeqCst)
    }

    /// Add `count` shares on top, `interval` seconds apart.
    fn extend(&self, count: u32, interval: u32) {
        let mut shares = self.shares.lock().unwrap();
        for _ in 0..count {
            let (_, newest) = shares.last().expect("a chain to extend");
            let height = newest.height + 1;
            let time = newest.time + interval;
            shares.push((share_hash(height, 0), share_item(height, time)));
        }
    }

    /// Replace every share from `from_height` up with one from branch
    /// `branch`, a second later, so both its hash and its time change.
    fn reorganise(&self, from_height: u32, branch: u8) {
        let mut shares = self.shares.lock().unwrap();
        for (hash, item) in shares.iter_mut().skip(from_height as usize) {
            *hash = share_hash(item.height, branch);
            item.time += 1;
        }
    }
}

impl SeriesSource for FakeChain {
    fn tip_height(&self) -> Option<u32> {
        let shares = self.shares.lock().unwrap();
        shares.last().map(|(_, item)| item.height)
    }

    fn confirmed_at(&self, height: u32) -> Option<BlockHash> {
        let shares = self.shares.lock().unwrap();
        shares.get(height as usize).map(|(hash, _)| *hash)
    }

    fn page(&self, lowest: u32, highest: u32) -> Option<Vec<ShareSeriesItem>> {
        self.page_reads.fetch_add(1, Ordering::SeqCst);
        let pending = self.reorganise_on_page.lock().unwrap().take();
        if let Some((from_height, branch)) = pending {
            self.reorganise(from_height, branch);
        }
        let shares = self.shares.lock().unwrap();
        let mut page = Vec::with_capacity((highest - lowest + 1) as usize);
        for (_, item) in shares
            .iter()
            .rev()
            .filter(|(_, item)| item.height >= lowest && item.height <= highest)
        {
            page.push(item.clone());
        }
        let left = self.short_pages.load(Ordering::SeqCst);
        let short = left > 0;
        if short {
            self.short_pages.store(left - 1, Ordering::SeqCst);
        }
        if short {
            page.pop();
        }
        Some(page)
    }
}

/// What identifies a share in a series: its height and time.
fn keys(items: &[ShareSeriesItem]) -> Vec<(u32, u32)> {
    items.iter().map(|item| (item.height, item.time)).collect()
}

/// The shares an uncached walk gives for `window_secs`, cut the way the
/// cache cuts them: from the window plus its trailing hour back from the
/// newest share, and the one share before that.
fn uncached_window(chain: &FakeChain, window_secs: u64) -> Vec<ShareSeriesItem> {
    let tip = chain.tip_height().expect("a chain with a tip");
    let (walked, _) = share_series(chain, tip, window_secs);
    let newest = walked
        .iter()
        .map(|item| u64::from(item.time))
        .max()
        .unwrap_or(0);
    let cutoff = newest.saturating_sub(window_secs + TRAILING_SECS);
    let start = walked
        .partition_point(|item| u64::from(item.time) < cutoff)
        .saturating_sub(1);
    walked[start..].to_vec()
}

/// A sample a minute across the window, ending at the chain's newest share.
fn minute_samples(chain: &FakeChain, window_secs: u64) -> Vec<Sample> {
    let newest = {
        let shares = chain.shares.lock().unwrap();
        shares
            .last()
            .map(|(_, item)| u64::from(item.time))
            .unwrap_or(0)
    };
    samples_between(newest - window_secs, newest)
}

/// A sample a minute from `oldest` to `newest`.
fn samples_between(oldest: u64, newest: u64) -> Vec<Sample> {
    let mut samples = Vec::with_capacity(((newest - oldest) / 60) as usize + 1);
    let mut time = oldest;
    while time <= newest {
        samples.push(Sample {
            time,
            pool: None,
            local: None,
            network: None,
            miners: None,
            workers: None,
        });
        time += 60;
    }
    samples
}

/// The cache and an uncached walk give the same shares and the same chart
/// lines for `window_secs`.
fn assert_matches_uncached(cache: &ShareSeriesCache, chain: &FakeChain, window_secs: u64) {
    let cached = cache.read(chain, window_secs, None, <[ShareSeriesItem]>::to_vec);
    let uncached = uncached_window(chain, window_secs);
    assert_eq!(keys(&cached), keys(&uncached), "window {window_secs}");
    let samples = minute_samples(chain, window_secs);
    assert_eq!(
        sharechain_series(&cached, &samples),
        sharechain_series(&uncached, &samples),
        "chart lines for window {window_secs}"
    );
}

const NOW: u32 = 1_800_000_000;

#[test]
fn a_cache_hit_reads_no_pages_and_returns_the_same_series() {
    let chain = FakeChain::new(2_000, 10, NOW);
    let cache = ShareSeriesCache::default();
    let first = cache.read(&chain, 3600, None, keys);
    let pages_after_first = chain.pages();
    assert!(pages_after_first > 0, "a cold cache walks the store");
    let second = cache.read(&chain, 3600, None, keys);
    assert_eq!(chain.pages(), pages_after_first, "a hit reads no page");
    assert_eq!(first, second);
}

#[test]
fn a_tip_advance_reads_only_the_new_heights() {
    let chain = FakeChain::new(2_000, 10, NOW);
    let cache = ShareSeriesCache::default();
    cache.read(&chain, 3600, None, keys);
    let pages_before = chain.pages();
    chain.extend(6, 10);
    let series = cache.read(&chain, 3600, None, keys);
    assert_eq!(chain.pages(), pages_before + 1, "one page for six heights");
    assert_eq!(series.last(), Some(&(2_006, NOW + 60)));
    assert_matches_uncached(&cache, &chain, 3600);
}

#[test]
fn a_tip_advance_past_one_page_reads_it_in_pages() {
    let chain = FakeChain::new(2_000, 10, NOW);
    let cache = ShareSeriesCache::default();
    cache.read(&chain, 3600, None, keys);
    let pages_before = chain.pages();
    chain.extend(APPEND_PAGE + 1, 10);
    cache.read(&chain, 3600, None, keys);
    assert_eq!(chain.pages(), pages_before + 2);
    assert_matches_uncached(&cache, &chain, 3600);
}

#[test]
fn a_shallow_reorganisation_replaces_only_the_reorganised_heights() {
    let chain = FakeChain::new(2_000, 10, NOW);
    let cache = ShareSeriesCache::default();
    cache.read(&chain, 3600, None, keys);
    let pages_before = chain.pages();
    chain.reorganise(1_998, 1);
    chain.extend(2, 10);
    let series = cache.read(&chain, 3600, None, keys);
    assert_eq!(chain.pages(), pages_before + 1, "one page from the fork up");
    let top: Vec<(u32, u32)> = series.iter().rev().take(5).rev().copied().collect();
    assert_eq!(
        top,
        vec![
            (1_998, NOW - 20 + 1),
            (1_999, NOW - 10 + 1),
            (2_000, NOW + 1),
            (2_001, NOW + 11),
            (2_002, NOW + 21),
        ],
        "the reorganised heights carry the new branch's times, once each"
    );
    assert_matches_uncached(&cache, &chain, 3600);
}

#[test]
fn a_reorganisation_to_a_shorter_chain_drops_the_heights_above_its_tip() {
    let chain = FakeChain::new(2_000, 10, NOW);
    let cache = ShareSeriesCache::default();
    cache.read(&chain, 3600, None, keys);
    chain.shares.lock().unwrap().truncate(1_999);
    let series = cache.read(&chain, 3600, None, keys);
    assert_eq!(series.last(), Some(&(1_998, NOW - 20)));
    assert_matches_uncached(&cache, &chain, 3600);
}

#[test]
fn a_reorganisation_deeper_than_the_remembered_heights_rebuilds() {
    let chain = FakeChain::new(2_000, 10, NOW);
    let cache = ShareSeriesCache::default();
    cache.read(&chain, 3600, None, keys);
    chain.reorganise(2_000 - REORG_DEPTH, 1);
    let pages_before = chain.pages();
    cache.read(&chain, 3600, None, keys);
    let rebuild_pages = chain.pages() - pages_before;
    let walk_pages_before = chain.pages();
    share_series(&chain, 2_000, 3600);
    let walk_pages = chain.pages() - walk_pages_before;
    assert_eq!(
        rebuild_pages, walk_pages,
        "a deep reorganisation walks again"
    );
    assert_matches_uncached(&cache, &chain, 3600);
}

#[test]
fn a_reorganisation_one_height_inside_the_remembered_ones_is_patched() {
    let chain = FakeChain::new(2_000, 10, NOW);
    let cache = ShareSeriesCache::default();
    cache.read(&chain, 3600, None, keys);
    chain.reorganise(2_000 - REORG_DEPTH + 2, 1);
    let pages_before = chain.pages();
    cache.read(&chain, 3600, None, keys);
    assert_eq!(chain.pages(), pages_before + 1, "patched from the fork");
    assert_matches_uncached(&cache, &chain, 3600);
}

#[test]
fn eviction_drops_shares_older_than_retention_but_keeps_the_newest_of_them() {
    let interval = 3600;
    let tip = (RETENTION_SECS / u64::from(interval)) as u32 + 48;
    let chain = FakeChain::new(tip, interval, NOW);
    let cache = ShareSeriesCache::default();
    cache.read(&chain, RETENTION_SECS, None, keys);
    let oldest_before = cache.lock().items[0].time;
    let horizon_before = u64::from(NOW) - (RETENTION_SECS + TRAILING_SECS + EVICTION_SLACK_SECS);
    assert!(
        u64::from(oldest_before) < horizon_before,
        "the walk reads past the horizon before eviction"
    );
    chain.extend(24, interval);
    cache.read(&chain, RETENTION_SECS, None, keys);
    let newest = u64::from(NOW + 24 * interval);
    let horizon = newest - (RETENTION_SECS + TRAILING_SECS + EVICTION_SLACK_SECS);
    {
        let series = cache.lock();
        assert!(
            u64::from(series.items[0].time) < horizon,
            "the newest share before the horizon is kept"
        );
        assert!(
            u64::from(series.items[1].time) >= horizon,
            "only one share before the horizon is kept"
        );
    }
    let pages_before = chain.pages();
    cache.read(&chain, RETENTION_SECS, None, keys);
    assert_eq!(
        chain.pages(),
        pages_before,
        "an evicted cache covers retention"
    );
    assert_matches_uncached(&cache, &chain, RETENTION_SECS);
}

#[test]
fn a_page_missing_a_height_is_not_kept_and_the_next_read_walks_again() {
    let chain = FakeChain::new(2_000, 10, NOW);
    let cache = ShareSeriesCache::default();
    chain.short_pages.store(1, Ordering::SeqCst);
    cache.read(&chain, 3600, None, keys);
    let pages_after_short = chain.pages();
    cache.read(&chain, 3600, None, keys);
    assert!(
        chain.pages() > pages_after_short,
        "a walk cut short by a missing height is walked again"
    );
    assert_matches_uncached(&cache, &chain, 3600);
}

#[test]
fn a_page_missing_a_height_on_a_tip_advance_rebuilds() {
    let chain = FakeChain::new(2_000, 10, NOW);
    let cache = ShareSeriesCache::default();
    cache.read(&chain, 3600, None, keys);
    chain.extend(6, 10);
    chain.short_pages.store(1, Ordering::SeqCst);
    cache.read(&chain, 3600, None, keys);
    assert_matches_uncached(&cache, &chain, 3600);
}

#[test]
fn a_reorganisation_to_an_earlier_tip_time_walks_back_far_enough() {
    // A window whose cutoff the first walk's pages end just past: heights
    // 1301 to 2000 cover NOW - 6989, the cutoff before the reorganisation.
    let window_secs = 3_389;
    let chain = FakeChain::new(2_000, 10, NOW);
    let cache = ShareSeriesCache::default();
    cache.read(&chain, window_secs, None, keys);
    {
        // A branch with more work ending on earlier times: heights 1999 to
        // 2001 at NOW - 19, NOW - 18 and NOW - 17.
        let mut shares = chain.shares.lock().unwrap();
        shares.truncate(1_999);
        shares.push((share_hash(1_999, 1), share_item(1_999, NOW - 19)));
        shares.push((share_hash(2_000, 1), share_item(2_000, NOW - 18)));
        shares.push((share_hash(2_001, 1), share_item(2_001, NOW - 17)));
    }
    assert_matches_uncached(&cache, &chain, window_secs);
}

#[test]
fn a_reorganisation_below_the_fork_while_reading_is_not_mixed_in() {
    let chain = FakeChain::new(2_000, 10, NOW);
    let cache = ShareSeriesCache::default();
    cache.read(&chain, 3600, None, keys);
    chain.extend(1, 10);
    // The store replaces heights 1998 up while the cache reads height 2001.
    *chain.reorganise_on_page.lock().unwrap() = Some((1_998, 1));
    let series = cache.read(&chain, 3600, None, keys);
    assert_eq!(
        series,
        keys(&uncached_window(&chain, 3600)),
        "the read serves the reorganised chain, not old shares under new ones"
    );
    assert_matches_uncached(&cache, &chain, 3600);
}

#[test]
fn samples_that_lag_the_newest_share_get_their_whole_trailing_hour() {
    let window_secs = 3600;
    let chain = FakeChain::new(2_000, 10, NOW);
    let cache = ShareSeriesCache::default();
    // The sampler's newest sample is 59 seconds behind the newest share.
    let newest_sample = u64::from(NOW) - 59;
    let samples = samples_between(newest_sample - window_secs, newest_sample);
    let oldest_sample = samples.first().map(|sample| sample.time);
    let cached = cache.read(&chain, window_secs, oldest_sample, |shares| {
        sharechain_series(shares, &samples)
    });
    let (walked, _) = share_series(&chain, 2_000, 3 * window_secs);
    assert_eq!(cached, sharechain_series(&walked, &samples));
    let pages = chain.pages();
    cache.read(&chain, window_secs, oldest_sample, keys);
    assert_eq!(chain.pages(), pages, "the widened cache is then a hit");
}

#[test]
fn samples_far_older_than_the_window_widen_the_walk() {
    let window_secs = 3600;
    // 4,000 shares 30 seconds apart: 33 hours of chain.
    let chain = FakeChain::new(4_000, 30, NOW);
    let cache = ShareSeriesCache::default();
    // A gap in the samples: the chart's first sample is a day old.
    let oldest = u64::from(NOW) - 86_400 + 3600;
    let samples = samples_between(oldest, oldest + window_secs);
    let cached = cache.read(&chain, window_secs, Some(oldest), |shares| {
        sharechain_series(shares, &samples)
    });
    let (walked, _) = share_series(&chain, 4_000, 86_400);
    let lines = sharechain_series(&walked, &samples);
    assert!(
        !lines.0.is_empty(),
        "the day-old samples have shares under them"
    );
    assert_eq!(cached, lines);
}

/// A chain a month and two days long, a share every ten minutes, with an
/// empty cache over it.
fn month_chain() -> (FakeChain, ShareSeriesCache) {
    let interval = 600;
    let tip = ((RETENTION_SECS + 2 * 86_400) / u64::from(interval)) as u32;
    (
        FakeChain::new(tip, interval, NOW),
        ShareSeriesCache::default(),
    )
}

#[test]
fn each_wider_dashboard_range_walks_further_and_matches_the_uncached_walk() {
    let (chain, cache) = month_chain();

    let before = chain.pages();
    cache.read(&chain, 3_600, None, keys);
    let hour_pages = chain.pages() - before;
    assert!(hour_pages > 0, "the 1h range walks the store");
    assert_matches_uncached(&cache, &chain, 3_600);

    let before = chain.pages();
    cache.read(&chain, 86_400, None, keys);
    let day_pages = chain.pages() - before;
    assert!(day_pages > hour_pages, "the 24h range walks further");
    assert_matches_uncached(&cache, &chain, 86_400);

    let before = chain.pages();
    cache.read(&chain, 604_800, None, keys);
    let week_pages = chain.pages() - before;
    assert!(week_pages > day_pages, "the 1w range walks further");
    assert_matches_uncached(&cache, &chain, 604_800);

    let before = chain.pages();
    cache.read(&chain, RETENTION_SECS, None, keys);
    let month_pages = chain.pages() - before;
    assert!(month_pages > week_pages, "the 1m range walks further");
    assert_matches_uncached(&cache, &chain, RETENTION_SECS);
}

#[test]
fn after_the_widest_range_every_narrower_range_is_a_hit() {
    let (chain, cache) = month_chain();
    cache.read(&chain, RETENTION_SECS, None, keys);
    let pages = chain.pages();

    let week = cache.read(&chain, 604_800, None, keys);
    let day = cache.read(&chain, 86_400, None, keys);
    let hour = cache.read(&chain, 3_600, None, keys);
    assert_eq!(chain.pages(), pages, "narrower ranges read no pages");

    assert_eq!(week, keys(&uncached_window(&chain, 604_800)));
    assert_eq!(day, keys(&uncached_window(&chain, 86_400)));
    assert_eq!(hour, keys(&uncached_window(&chain, 3_600)));
}

/// A request that waits for a read to end holds no blocking thread, so
/// however many ask for a chart at once, the API's other store reads go on.
/// The client that started the read has gone here, which ends neither the
/// read nor its turn. It has one of the two threads.
#[test]
fn a_request_waiting_for_its_turn_holds_no_blocking_thread() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .max_blocking_threads(2)
        .build()
        .unwrap();
    runtime.block_on(async {
        let chain = Arc::new(FakeChain::new(10, 10, NOW));
        let cache = Arc::new(ShareSeriesCache::default());
        let (started, running) = oneshot::channel();
        let (end, ended) = std::sync::mpsc::channel::<()>();
        let first = tokio::spawn(Arc::clone(&cache).read_in_turn(
            Arc::clone(&chain),
            3600,
            None,
            move |shares| {
                started.send(()).unwrap();
                ended.recv().unwrap();
                shares.len()
            },
        ));
        running.await.unwrap();
        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());

        let second =
            tokio::spawn(cache.read_in_turn(chain, 3600, None, <[ShareSeriesItem]>::to_vec));
        tokio::task::yield_now().await;
        let other_read =
            tokio::time::timeout(Duration::from_secs(2), tokio::task::spawn_blocking(|| ())).await;

        end.send(()).unwrap();
        assert!(other_read.is_ok(), "a waiting chart request holds a thread");
        assert_eq!(second.await.unwrap().unwrap().len(), 11);
    });
}

#[test]
fn a_chain_without_a_tip_reads_as_empty() {
    let chain = FakeChain::new(10, 10, NOW);
    let cache = ShareSeriesCache::default();
    assert_eq!(cache.read(&chain, 3600, None, keys).len(), 11);
    chain.shares.lock().unwrap().clear();
    assert!(cache.read(&chain, 3600, None, keys).is_empty());
}
