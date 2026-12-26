// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The pool of Bitcoin Cash weak shares waiting for a share to carry them
//! (`docs/sharechain/small-miners-design.md`, part 3, "How a share carries
//! them").
//!
//! A node takes weak shares from its own miners and from peers, checks
//! each before it relays it (`ShareValidator::validate_weak_share`), keeps
//! it until its parent falls more than `WEAK_DEPTH` below the tip, and fills
//! its own shares from it, oldest parent first so none expire, leaving out
//! those the best chain already carries. One whose carrier becomes an uncle
//! is offered again. Node policy, not a share-chain rule: a share may carry
//! any valid weak shares, and a node may carry none.
//!
//! A weak share mined on a share this node holds as `Invalid` is neither
//! pooled nor carried, as a full share on one is not relayed: the weak share
//! worker refuses it, and a pooled one whose parent is found `Invalid` later
//! is dropped when the next share picks its weak shares. Honest nodes then do
//! not spread a weak share that a node which never saw its parent cannot
//! check.
//!
//! Each weak share is known by its proof-of-work hash. A hash that passed
//! its checks is not taken again from anyone; a copy that failed them keeps
//! no other copy out. Weak shares from peers are rate limited per peer.
//!
//! A weak share whose parent this node does not have yet is held apart,
//! unchecked, until the parent arrives; it is then checked and treated as
//! new. One whose check could not finish yet is held too, and checked again
//! once the confirmed tip moves. A held weak share is dropped when the parent
//! arrives too deep for any share to carry it, when it has waited
//! `WEAK_DEPTH` share periods, or to keep the held weak shares within
//! [`MAX_HELD_WEAK_SHARES`] and [`MAX_HELD_WEAK_SHARE_BYTES`]: then the
//! source holding the most bytes loses its oldest, so a peer that floods the
//! held weak shares pushes out only its own.
//!
//! Locking: the pool's state sits behind one mutex, held only for in-memory
//! work. It is never held across an await, a store read or another lock.

use crate::shares::chain::chain_store_handle::ChainStoreHandle;
use crate::shares::share_block::is_terminal_blockhash;
use crate::shares::weak::{WEAK_BYTES, WEAK_CAP, WEAK_DEPTH, WEAK_FILL, WeakShare};
use crate::sim_overrides::ideal_block_time;
use crate::store::block_tx_metadata::Status;
use bitcoin::BlockHash;
use libp2p::PeerId;
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fmt::Write;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;
use tracing::debug;

/// Most weak shares the pool holds: four full shares' worth on each of the
/// `WEAK_DEPTH` parents a weak share may build on, 122,880.
pub const MAX_POOL_WEAK_SHARES: usize = 4 * WEAK_CAP * WEAK_DEPTH as usize;
/// Proof-of-work hashes the pool remembers having seen, so a weak share
/// relayed by several peers is checked once.
pub const MAX_SEEN_WEAK_SHARES: usize = 8 * MAX_POOL_WEAK_SHARES;
/// Weak shares the pool, and hashes the seen set, make room for when the
/// node starts: the most they held when a share carried 64 weak shares,
/// which is more than they hold while a share carries `WEAK_FILL` (32).
/// They grow from there, up to [`MAX_POOL_WEAK_SHARES`] and
/// [`MAX_SEEN_WEAK_SHARES`], only while the asks open the weak shares a
/// share carries towards `WEAK_FILL_MAX`.
const INITIAL_POOL_CAPACITY: usize = 8 * WEAK_FILL as usize * WEAK_DEPTH as usize;
/// Average weak shares a second the pool takes from one peer: three times
/// what a full pool makes, at most `WEAK_CAP` per share, 64 a second at
/// 10-second shares.
pub const PEER_WEAK_SHARES_PER_SECOND: u64 = 3 * WEAK_CAP as u64 / 10;
/// Most weak shares the pool takes from one peer in one burst.
pub const PEER_WEAK_SHARE_BURST: u64 = 2 * WEAK_CAP as u64;
/// Most peers whose weak share rate the pool remembers, far more than a node
/// connects to at once.
pub const MAX_PEER_ALLOWANCES: usize = 1024;
/// Accepted weak shares waiting for the node actor to relay them: eight
/// full shares' worth, so the weak shares of one parent, released together
/// once it arrives, do not fill it.
pub const WEAK_RELAY_CHANNEL_CAPACITY: usize = 8 * WEAK_CAP;
/// Milli-tokens in one token of a peer's rate limiter.
const MILLIS_PER_TOKEN: u64 = 1_000;
/// Most weak shares the pool holds while it waits for their parents: one
/// full share's worth on each of the `WEAK_DEPTH` parents a weak share may
/// build on.
pub const MAX_HELD_WEAK_SHARES: usize = WEAK_CAP * WEAK_DEPTH as usize;
/// Most bytes of weak shares, as encoded, the pool holds while it waits for
/// their parents: one share's `WEAK_BYTES` on each of the `WEAK_DEPTH`
/// parents, 45 MiB.
pub const MAX_HELD_WEAK_SHARE_BYTES: usize = WEAK_BYTES * WEAK_DEPTH as usize;

/// How long the pool holds a weak share whose parent it does not have, in
/// milliseconds: `WEAK_DEPTH` share periods. A parent that arrives later
/// would be too deep, by then, for a share on the tip to carry the weak
/// share.
pub fn max_held_millis() -> u64 {
    u64::from(WEAK_DEPTH) * u64::from(ideal_block_time()) * 1_000
}

/// Whether a weak share mined on a parent at `parent_height` can still be
/// carried by the next share on a tip at `tip_height`: its parent at most
/// `WEAK_DEPTH` below that share.
pub fn can_be_carried(parent_height: u32, tip_height: u32) -> bool {
    parent_height.saturating_add(WEAK_DEPTH) > tip_height
}

/// Where a weak share came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WeakShareSource {
    /// One of this node's own miners. Not rate limited.
    Local,
    /// A peer relayed it. Rate limited, and not relayed back to it.
    Peer(PeerId),
}

impl WeakShareSource {
    /// The peer that relayed the weak share, `None` for this node's own.
    pub fn peer(self) -> Option<PeerId> {
        match self {
            WeakShareSource::Local => None,
            WeakShareSource::Peer(peer) => Some(peer),
        }
    }
}

/// A weak share the pool accepted, for the node actor to send to every peer
/// but `source`.
#[derive(Debug, Clone)]
pub struct RelayWeakShare {
    pub weak_share: WeakShare,
    pub source: Option<PeerId>,
}

pub type WeakRelayReceiver = mpsc::Receiver<RelayWeakShare>;

/// What holding a weak share whose parent is unknown did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoldOutcome {
    /// Held, the first on its parent: the parent is worth asking for.
    NewParent,
    /// Held beside others waiting for the same parent.
    WaitingParent,
    /// Not held: the same weak share is already held, or it alone is larger
    /// than the held bytes allow.
    NotHeld,
}

/// A held weak share whose parent arrived, to be checked as new.
#[derive(Debug, Clone)]
pub struct ReleasedWeakShare {
    pub weak_share: WeakShare,
    pub source: WeakShareSource,
    /// Height of the parent that arrived.
    pub parent_height: u32,
    /// When it was first held, which a weak share held again for a retry
    /// keeps, so [`max_held_millis`] bounds all its waiting.
    pub held_at_millis: u64,
}

/// Why the pool did not take a weak share: the `reason` label of
/// `weak_shares_refused_total`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WeakShareRefusal {
    /// Its proof-of-work hash was seen before, usually from another peer.
    Duplicate,
    /// Its peer sent weak shares faster than [`PEER_WEAK_SHARES_PER_SECOND`].
    RateLimited,
    /// It broke a share-chain rule.
    Invalid,
    /// It could not be checked: data the check needs was missing, or a store
    /// read failed.
    Unchecked,
    /// The pool was full of weak shares on parents no older than its own.
    PoolFull,
    /// Its parent was too deep for a share on the tip to carry it.
    TooDeep,
    /// Its parent did not arrive while it was held, or held weak shares
    /// newer than it filled the room for them.
    UnknownParent,
    /// Its parent is a share this node holds as `Invalid`: refused on
    /// arrival, or dropped from the pool once its parent was found invalid.
    InvalidParent,
}

impl WeakShareRefusal {
    /// Every reason, in the order the exposition lists them.
    pub const ALL: [WeakShareRefusal; 8] = [
        WeakShareRefusal::Duplicate,
        WeakShareRefusal::RateLimited,
        WeakShareRefusal::Invalid,
        WeakShareRefusal::Unchecked,
        WeakShareRefusal::PoolFull,
        WeakShareRefusal::TooDeep,
        WeakShareRefusal::UnknownParent,
        WeakShareRefusal::InvalidParent,
    ];

    /// The reason as its metric label.
    pub fn label(self) -> &'static str {
        match self {
            WeakShareRefusal::Duplicate => "duplicate",
            WeakShareRefusal::RateLimited => "rate_limited",
            WeakShareRefusal::Invalid => "invalid",
            WeakShareRefusal::Unchecked => "unchecked",
            WeakShareRefusal::PoolFull => "pool_full",
            WeakShareRefusal::TooDeep => "too_deep",
            WeakShareRefusal::UnknownParent => "unknown_parent",
            WeakShareRefusal::InvalidParent => "invalid_parent",
        }
    }
}

/// Weak shares the pool did not take since the node started, by reason.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WeakShareRefusals {
    pub duplicate: u64,
    pub rate_limited: u64,
    pub invalid: u64,
    pub unchecked: u64,
    pub pool_full: u64,
    pub too_deep: u64,
    pub unknown_parent: u64,
    pub invalid_parent: u64,
}

impl WeakShareRefusals {
    /// Count one weak share refused for `refusal`.
    fn count(&mut self, refusal: WeakShareRefusal) {
        match refusal {
            WeakShareRefusal::Duplicate => self.duplicate += 1,
            WeakShareRefusal::RateLimited => self.rate_limited += 1,
            WeakShareRefusal::Invalid => self.invalid += 1,
            WeakShareRefusal::Unchecked => self.unchecked += 1,
            WeakShareRefusal::PoolFull => self.pool_full += 1,
            WeakShareRefusal::TooDeep => self.too_deep += 1,
            WeakShareRefusal::UnknownParent => self.unknown_parent += 1,
            WeakShareRefusal::InvalidParent => self.invalid_parent += 1,
        }
    }

    /// Weak shares refused for `refusal`.
    pub fn of(&self, refusal: WeakShareRefusal) -> u64 {
        match refusal {
            WeakShareRefusal::Duplicate => self.duplicate,
            WeakShareRefusal::RateLimited => self.rate_limited,
            WeakShareRefusal::Invalid => self.invalid,
            WeakShareRefusal::Unchecked => self.unchecked,
            WeakShareRefusal::PoolFull => self.pool_full,
            WeakShareRefusal::TooDeep => self.too_deep,
            WeakShareRefusal::UnknownParent => self.unknown_parent,
            WeakShareRefusal::InvalidParent => self.invalid_parent,
        }
    }
}

/// What the pool has done since the node started.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WeakPoolCounts {
    /// Weak shares this node's own miners found that passed the checks.
    pub found: u64,
    /// Weak shares from peers that passed the checks.
    pub received: u64,
    /// Weak shares queued for relay to every peer but the one that sent
    /// them.
    pub relayed: u64,
    /// Weak shares dropped from the pool, once too deep to carry, that the
    /// best chain carried.
    pub carried: u64,
    /// Weak shares whose parent fell more than `WEAK_DEPTH` below the tip
    /// before any share on the best chain carried them.
    pub expired: u64,
    /// Weak shares the pool did not take, by reason. A weak share dropped
    /// on a full worker queue, before the pool sees it, is not counted.
    pub refused: WeakShareRefusals,
    /// Weak shares of shares relayed by hash (`ShareWithWeakHashes`) that
    /// this node filled from the pool.
    pub filled_from_pool: u64,
    /// Weak shares of shares relayed by hash that the pool lacked and the
    /// sender sent.
    pub fetched_for_shares: u64,
    /// Shares relayed by hash whose weak shares could not all be filled,
    /// asked for whole instead.
    pub fills_fetched_whole: u64,
    /// Weak shares the sender of a share relayed by hash sent whole
    /// (prefilled) that filled a weak share the pool lacked.
    pub prefilled_for_shares: u64,
    /// Prefilled weak shares the pool already had, sent for nothing.
    pub prefilled_unused: u64,
}

/// What the pool has done since the node started and what it holds now:
/// the weak pool's series of `/metrics`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WeakPoolStats {
    pub counts: WeakPoolCounts,
    /// Weak shares waiting in the pool for a share to carry them.
    pub pooled: usize,
    /// Weak shares held, unchecked, until their parent arrives.
    pub held: usize,
}

impl WeakPoolStats {
    /// Render as Prometheus exposition text. The counters reset when the
    /// node restarts, which `rate()` handles; the refusal reasons are a fixed
    /// set, so the series stay bounded.
    pub fn exposition(&self) -> String {
        let counts = &self.counts;
        let series: [(&str, &str, &str, u64); 11] = [
            (
                "weak_shares_found_total",
                "counter",
                "Weak shares this node's miners found that passed the checks",
                counts.found,
            ),
            (
                "weak_shares_received_total",
                "counter",
                "Weak shares from peers that passed the checks",
                counts.received,
            ),
            (
                "weak_shares_relayed_total",
                "counter",
                "Weak shares queued for relay to every peer but the one that sent them",
                counts.relayed,
            ),
            (
                "weak_shares_expired_total",
                "counter",
                "Weak shares dropped from the pool because no share could carry them any more",
                counts.expired,
            ),
            (
                "weak_shares_filled_from_pool_total",
                "counter",
                "Weak shares of shares relayed by hash that this node filled from its weak pool",
                counts.filled_from_pool,
            ),
            (
                "weak_shares_fetched_for_shares_total",
                "counter",
                "Weak shares of shares relayed by hash that this node fetched from the sender",
                counts.fetched_for_shares,
            ),
            (
                "weak_share_fills_fetched_whole_total",
                "counter",
                "Shares relayed by hash whose weak shares could not all be filled, asked for whole instead",
                counts.fills_fetched_whole,
            ),
            (
                "weak_shares_prefilled_total",
                "counter",
                "Weak shares a sender prefilled in a share relayed by hash that filled one the weak pool lacked",
                counts.prefilled_for_shares,
            ),
            (
                "weak_shares_prefilled_unused_total",
                "counter",
                "Weak shares a sender prefilled in a share relayed by hash that the weak pool already had",
                counts.prefilled_unused,
            ),
            (
                "weak_pool_size",
                "gauge",
                "Weak shares waiting in the pool for a share to carry them",
                self.pooled as u64,
            ),
            (
                "weak_pool_waiting_for_parent",
                "gauge",
                "Weak shares held, unchecked, until their parent arrives",
                self.held as u64,
            ),
        ];
        let mut exposition =
            String::with_capacity((series.len() + WeakShareRefusal::ALL.len()) * 160);
        for (name, kind, help, value) in series {
            // Writing to a String cannot fail.
            let _ = writeln!(exposition, "# HELP {name} {help}");
            let _ = writeln!(exposition, "# TYPE {name} {kind}");
            let _ = writeln!(exposition, "{name} {value}");
        }
        let _ = writeln!(
            exposition,
            "# HELP weak_shares_refused_total Weak shares the pool did not take, by reason"
        );
        let _ = writeln!(exposition, "# TYPE weak_shares_refused_total counter");
        for refusal in WeakShareRefusal::ALL {
            let _ = writeln!(
                exposition,
                "weak_shares_refused_total{{reason=\"{}\"}} {}",
                refusal.label(),
                counts.refused.of(refusal)
            );
        }
        exposition
    }
}

/// A weak share waiting in the pool.
struct PooledWeakShare {
    weak_share: WeakShare,
    /// Height of the share it is mined on.
    parent_height: u32,
    /// Arrival order, which breaks ties between equal parent heights.
    sequence: u64,
    /// When it was pooled, in milliseconds since the epoch: the first this
    /// node could relay or announce it. A share relayed soon after sends it
    /// whole, as its peers may not have it yet.
    pooled_at_millis: u64,
    /// Whether the best chain carried it when a share was last built: it is
    /// then not offered, but kept, in case the share carrying it becomes an
    /// uncle and it must be carried again.
    carried_on_best_chain: bool,
}

/// A weak share waiting for its parent, or to be checked again.
struct HeldWeakShare {
    weak_share: WeakShare,
    /// Cached proof-of-work hash of `weak_share`, indexed in `held_pow_counts`.
    pow_hash: BlockHash,
    source: WeakShareSource,
    held_at_millis: u64,
    /// Its encoded size, which [`MAX_HELD_WEAK_SHARE_BYTES`] bounds.
    bytes: usize,
    /// For a weak share whose check could not finish, the confirmed tip it
    /// failed at: it is checked again once the tip is past it. `None` for one
    /// waiting only for its parent.
    retry_above_tip: Option<u32>,
}

/// The held weak shares from one source: their keys in `held`, oldest
/// first, and their encoded bytes.
#[derive(Default)]
struct HeldBySource {
    keys: VecDeque<u64>,
    bytes: usize,
}

/// A peer's token bucket, in milli-tokens.
struct PeerAllowance {
    tokens: u64,
    updated_at_millis: u64,
}

struct WeakPoolState {
    pooled: HashMap<BlockHash, PooledWeakShare>,
    seen: HashSet<BlockHash>,
    seen_order: VecDeque<BlockHash>,
    allowances: HashMap<PeerId, PeerAllowance>,
    next_sequence: u64,
    /// Weak shares waiting for their parent, by the order they were held:
    /// the first is the oldest.
    held: BTreeMap<u64, HeldWeakShare>,
    /// Count of held weak shares per proof-of-work hash, because two distinct
    /// held weak shares may share one hash.
    held_pow_counts: HashMap<BlockHash, usize>,
    /// Monotonic count of removals from `held`, so callers can skip scanning
    /// held fetches when nothing has been dropped.
    held_drops: u64,
    /// The keys of `held`, by the parent each waits for.
    held_by_parent: HashMap<BlockHash, Vec<u64>>,
    /// The keys of `held`, by the source each came from.
    held_by_source: HashMap<WeakShareSource, HeldBySource>,
    /// Encoded bytes of the weak shares in `held`.
    held_bytes: usize,
    /// No weak share in `held` was first held before this, in milliseconds:
    /// the earliest `held_at_millis` at the last look for expired ones, or of
    /// any held since. `u64::MAX` with none held. While it is within
    /// [`max_held_millis`] none has expired, so [`Self::expire_held`] does
    /// not look at every held weak share on each one a peer sends.
    earliest_held_at_millis: u64,
    next_held_key: u64,
    counts: WeakPoolCounts,
}

impl WeakPoolState {
    fn new() -> Self {
        Self {
            pooled: HashMap::with_capacity(INITIAL_POOL_CAPACITY),
            seen: HashSet::with_capacity(8 * INITIAL_POOL_CAPACITY),
            seen_order: VecDeque::with_capacity(8 * INITIAL_POOL_CAPACITY),
            allowances: HashMap::with_capacity(16),
            next_sequence: 0,
            held: BTreeMap::new(),
            held_pow_counts: HashMap::new(),
            held_drops: 0,
            held_by_parent: HashMap::with_capacity(MAX_HELD_WEAK_SHARES),
            held_by_source: HashMap::with_capacity(16),
            held_bytes: 0,
            earliest_held_at_millis: u64::MAX,
            next_held_key: 0,
            counts: WeakPoolCounts::default(),
        }
    }

    /// Hold `weak_share`, first held at `held_at_millis`, until its parent
    /// has a height and, with `retry_above_tip`, the confirmed tip is past
    /// that height. While the count or the bytes held pass their bounds, the
    /// source holding the most bytes loses its oldest held weak share.
    fn hold(
        &mut self,
        weak_share: WeakShare,
        source: WeakShareSource,
        held_at_millis: u64,
        retry_above_tip: Option<u32>,
    ) -> HoldOutcome {
        let parent = weak_share.header.prev_share_blockhash;
        let already_held = self.held_by_parent.get(&parent).is_some_and(|keys| {
            keys.iter()
                .filter_map(|key| self.held.get(key))
                .any(|held| held.weak_share == weak_share)
        });
        if already_held {
            self.counts.refused.count(WeakShareRefusal::Duplicate);
            return HoldOutcome::NotHeld;
        }
        let bytes = weak_share.encoded_size();
        if bytes > MAX_HELD_WEAK_SHARE_BYTES {
            self.counts.refused.count(WeakShareRefusal::UnknownParent);
            return HoldOutcome::NotHeld;
        }
        while !self.held.is_empty()
            && (self.held.len() >= MAX_HELD_WEAK_SHARES
                || self.held_bytes + bytes > MAX_HELD_WEAK_SHARE_BYTES)
        {
            if !self.drop_from_largest_source() {
                break;
            }
        }
        let pow_hash = weak_share.pow_hash();
        let key = self.next_held_key;
        self.next_held_key += 1;
        self.held.insert(
            key,
            HeldWeakShare {
                weak_share,
                pow_hash,
                source,
                held_at_millis,
                bytes,
                retry_above_tip,
            },
        );
        *self.held_pow_counts.entry(pow_hash).or_insert(0) += 1;
        self.held_bytes += bytes;
        self.earliest_held_at_millis = self.earliest_held_at_millis.min(held_at_millis);
        let from_source = self.held_by_source.entry(source).or_default();
        from_source.keys.push_back(key);
        from_source.bytes += bytes;
        let keys = self.held_by_parent.entry(parent).or_default();
        keys.push(key);
        if keys.len() == 1 {
            HoldOutcome::NewParent
        } else {
            HoldOutcome::WaitingParent
        }
    }

    /// Take the held weak share at `key` out of the held ones and their
    /// indexes by parent and by source.
    fn take_held(&mut self, key: u64) -> Option<HeldWeakShare> {
        let held = self.held.remove(&key)?;
        if let std::collections::hash_map::Entry::Occupied(mut entry) =
            self.held_pow_counts.entry(held.pow_hash)
        {
            if *entry.get() <= 1 {
                entry.remove();
            } else {
                *entry.get_mut() -= 1;
            }
        }
        self.held_drops = self.held_drops.wrapping_add(1);
        self.held_bytes -= held.bytes;
        let parent = held.weak_share.header.prev_share_blockhash;
        if let Some(keys) = self.held_by_parent.get_mut(&parent) {
            keys.retain(|held_key| *held_key != key);
            if keys.is_empty() {
                self.held_by_parent.remove(&parent);
            }
        }
        if let Some(from_source) = self.held_by_source.get_mut(&held.source) {
            from_source.keys.retain(|held_key| *held_key != key);
            from_source.bytes -= held.bytes;
            if from_source.keys.is_empty() {
                self.held_by_source.remove(&held.source);
            }
        }
        Some(held)
    }

    /// Drop the oldest held weak share of the source holding the most
    /// bytes, as one whose parent never arrived; between sources holding as
    /// many, the one whose oldest is older. A peer that floods the held weak
    /// shares so pushes out only its own. Returns whether one was dropped.
    fn drop_from_largest_source(&mut self) -> bool {
        let oldest = self
            .held_by_source
            .values()
            .filter_map(|from_source| {
                let oldest = *from_source.keys.front()?;
                Some((from_source.bytes, Reverse(oldest)))
            })
            .max()
            .map(|(_, Reverse(oldest))| oldest);
        let Some(oldest) = oldest else {
            return false;
        };
        if self.take_held(oldest).is_none() {
            return false;
        }
        self.counts.refused.count(WeakShareRefusal::UnknownParent);
        true
    }

    /// Drop the held weak shares first held longer than [`max_held_millis`]
    /// before `now_millis`. A weak share held again for a retry keeps its
    /// first time, so every held one is looked at, not only the oldest key.
    ///
    /// They are looked at only once the earliest could have expired
    /// (`earliest_held_at_millis`): up to [`MAX_HELD_WEAK_SHARES`] are held,
    /// and a peer sending weak shares on parents this node does not have
    /// would otherwise make the pool walk them all for each one.
    fn expire_held(&mut self, now_millis: u64) {
        let max_held = max_held_millis();
        if now_millis.saturating_sub(self.earliest_held_at_millis) <= max_held {
            return;
        }
        let expired: Vec<u64> = self
            .held
            .iter()
            .filter(|(_, held)| now_millis.saturating_sub(held.held_at_millis) > max_held)
            .map(|(key, _)| *key)
            .collect();
        for key in expired {
            if self.take_held(key).is_some() {
                self.counts.refused.count(WeakShareRefusal::UnknownParent);
            }
        }
        self.earliest_held_at_millis = self
            .held
            .values()
            .map(|held| held.held_at_millis)
            .min()
            .unwrap_or(u64::MAX);
    }

    /// Take the held weak shares whose parent has a height in
    /// `parent_heights`, and whose retry, if any, waits for a tip below
    /// `tip_height`: those a share on that tip can still carry, to be
    /// checked, while the rest are dropped as too deep, and any whose proof
    /// of work passed meanwhile as a duplicate.
    fn release_held(
        &mut self,
        parent_heights: &HashMap<BlockHash, u32>,
        tip_height: u32,
    ) -> Vec<ReleasedWeakShare> {
        let ready: Vec<(u64, u32)> = parent_heights
            .iter()
            .filter_map(|(parent, parent_height)| {
                Some((self.held_by_parent.get(parent)?, *parent_height))
            })
            .flat_map(|(keys, parent_height)| keys.iter().map(move |key| (*key, parent_height)))
            .filter(|(key, _)| {
                self.held.get(key).is_some_and(|held| {
                    held.retry_above_tip
                        .is_none_or(|retry_tip| tip_height > retry_tip)
                })
            })
            .collect();
        let mut released = Vec::with_capacity(ready.len());
        for (key, parent_height) in ready {
            if let Some(held) = self.take_held(key) {
                if self.seen.contains(&held.pow_hash) {
                    self.counts.refused.count(WeakShareRefusal::Duplicate);
                } else if can_be_carried(parent_height, tip_height) {
                    released.push(ReleasedWeakShare {
                        weak_share: held.weak_share,
                        source: held.source,
                        parent_height,
                        held_at_millis: held.held_at_millis,
                    });
                } else {
                    self.counts.refused.count(WeakShareRefusal::TooDeep);
                }
            }
        }
        released
    }

    /// Remember `pow_hash` as seen, forgetting the oldest beyond the bound.
    fn mark_seen(&mut self, pow_hash: BlockHash) -> bool {
        if !self.seen.insert(pow_hash) {
            return false;
        }
        self.seen_order.push_back(pow_hash);
        if self.seen_order.len() > MAX_SEEN_WEAK_SHARES
            && let Some(oldest) = self.seen_order.pop_front()
        {
            self.seen.remove(&oldest);
        }
        true
    }

    /// Take one token from `peer`'s bucket, refilled at
    /// [`PEER_WEAK_SHARES_PER_SECOND`] up to [`PEER_WEAK_SHARE_BURST`]. A
    /// peer not remembered yet, with [`MAX_PEER_ALLOWANCES`] remembered, first
    /// makes the pool forget some ([`Self::forget_allowances`]).
    fn take_peer_token(&mut self, peer: PeerId, now_millis: u64) -> bool {
        let full = PEER_WEAK_SHARE_BURST * MILLIS_PER_TOKEN;
        if self.allowances.len() >= MAX_PEER_ALLOWANCES && !self.allowances.contains_key(&peer) {
            self.forget_allowances(now_millis);
        }
        let allowance = self.allowances.entry(peer).or_insert(PeerAllowance {
            tokens: full,
            updated_at_millis: now_millis,
        });
        let elapsed = now_millis.saturating_sub(allowance.updated_at_millis);
        allowance.tokens = allowance
            .tokens
            .saturating_add(elapsed.saturating_mul(PEER_WEAK_SHARES_PER_SECOND))
            .min(full);
        allowance.updated_at_millis = now_millis;
        if allowance.tokens < MILLIS_PER_TOKEN {
            return false;
        }
        allowance.tokens -= MILLIS_PER_TOKEN;
        true
    }

    /// Make room for one more peer's allowance below [`MAX_PEER_ALLOWANCES`]:
    /// forget every allowance that has refilled by `now_millis`, which its
    /// peer would get back the same if it came again, and then, while still
    /// at the bound, the ones updated longest ago. A peer forgotten that way
    /// gets a full burst again; that takes more peers sending weak shares at
    /// once than a node connects to.
    fn forget_allowances(&mut self, now_millis: u64) {
        let full = PEER_WEAK_SHARE_BURST * MILLIS_PER_TOKEN;
        self.allowances.retain(|_, allowance| {
            let elapsed = now_millis.saturating_sub(allowance.updated_at_millis);
            allowance
                .tokens
                .saturating_add(elapsed.saturating_mul(PEER_WEAK_SHARES_PER_SECOND))
                < full
        });
        let excess = (self.allowances.len() + 1).saturating_sub(MAX_PEER_ALLOWANCES);
        if excess > 0 {
            let mut by_update: Vec<(u64, PeerId)> = self
                .allowances
                .iter()
                .map(|(peer, allowance)| (allowance.updated_at_millis, *peer))
                .collect();
            by_update.sort_by_key(|(updated_at_millis, _)| *updated_at_millis);
            for (_, peer) in by_update.into_iter().take(excess) {
                self.allowances.remove(&peer);
            }
        }
    }

    /// Drop the weak shares whose parent is below `min_parent_height`: the
    /// only way a pooled weak share leaves the pool but for room.
    fn expire_below(&mut self, min_parent_height: u32) {
        let expired: Vec<BlockHash> = self
            .pooled
            .iter()
            .filter(|(_, pooled)| pooled.parent_height < min_parent_height)
            .map(|(pow_hash, _)| *pow_hash)
            .collect();
        for pow_hash in expired {
            self.drop_pooled(&pow_hash);
        }
    }

    /// Drop the pooled weak share with `pow_hash`, counted as carried when
    /// the best chain carried it when the last share was built, otherwise as
    /// expired.
    fn drop_pooled(&mut self, pow_hash: &BlockHash) {
        if let Some(pooled) = self.pooled.remove(pow_hash) {
            if pooled.carried_on_best_chain {
                self.counts.carried += 1;
            } else {
                self.counts.expired += 1;
            }
        }
    }

    /// The parents of the pooled weak shares, each once.
    fn pooled_parents(&self) -> Vec<BlockHash> {
        let parents: HashSet<BlockHash> = self
            .pooled
            .values()
            .map(|pooled| pooled.weak_share.header.prev_share_blockhash)
            .collect();
        parents.into_iter().collect()
    }

    /// Drop the pooled weak shares mined on any of `invalid_parents`,
    /// counted as refused for [`WeakShareRefusal::InvalidParent`].
    fn drop_on_invalid_parents(&mut self, invalid_parents: &HashSet<BlockHash>) {
        if invalid_parents.is_empty() {
            return;
        }
        let pooled_before = self.pooled.len();
        self.pooled.retain(|_, pooled| {
            !invalid_parents.contains(&pooled.weak_share.header.prev_share_blockhash)
        });
        self.counts.refused.invalid_parent += (pooled_before - self.pooled.len()) as u64;
    }

    /// Mark the pooled weak shares the best chain carries, and only those:
    /// one whose carrier left the best chain is offered again.
    fn mark_carried(&mut self, carried: &HashSet<BlockHash>) {
        for (pow_hash, pooled) in self.pooled.iter_mut() {
            pooled.carried_on_best_chain = carried.contains(pow_hash);
        }
    }

    /// The pooled weak shares mined on parents up to `max_parent_height`
    /// that the best chain does not carry, oldest parent first, then in
    /// arrival order.
    fn oldest_first(&self, max_parent_height: u32) -> Vec<&PooledWeakShare> {
        let mut candidates: Vec<&PooledWeakShare> = self
            .pooled
            .values()
            .filter(|pooled| {
                pooled.parent_height <= max_parent_height && !pooled.carried_on_best_chain
            })
            .collect();
        candidates.sort_by_key(|pooled| (pooled.parent_height, pooled.sequence));
        candidates
    }
}

/// The shared, bounded pool of weak shares. Cloning shares the pool.
#[derive(Clone)]
pub struct WeakPool {
    state: Arc<Mutex<WeakPoolState>>,
    chain_store_handle: ChainStoreHandle,
    relay_tx: mpsc::Sender<RelayWeakShare>,
}

impl WeakPool {
    /// An empty pool reading `chain_store_handle`, and the receiver of the
    /// weak shares it accepts, for the node actor to relay.
    pub fn new(chain_store_handle: ChainStoreHandle) -> (Self, WeakRelayReceiver) {
        let (relay_tx, relay_rx) = mpsc::channel(WEAK_RELAY_CHANNEL_CAPACITY);
        let pool = Self {
            state: Arc::new(Mutex::new(WeakPoolState::new())),
            chain_store_handle,
            relay_tx,
        };
        (pool, relay_rx)
    }

    fn lock(&self) -> MutexGuard<'_, WeakPoolState> {
        self.state.lock().expect("weak pool lock poisoned")
    }

    /// Whether to check the weak share with `pow_hash`: one whose proof of
    /// work has not passed its checks before, from a peer within its rate.
    /// Only a weak share that passes is remembered as seen ([`Self::insert`]):
    /// a copy that fails, such as one a peer altered and relayed first, never
    /// keeps the real one out. A weak share not admitted is counted as
    /// refused, a duplicate or over its peer's rate.
    pub fn admit(&self, pow_hash: BlockHash, source: WeakShareSource) -> bool {
        self.admit_at(pow_hash, source, now_millis())
    }

    /// [`Self::admit`] at `now_millis`, milliseconds since the epoch, for the
    /// peer's rate.
    pub(crate) fn admit_at(
        &self,
        pow_hash: BlockHash,
        source: WeakShareSource,
        now_millis: u64,
    ) -> bool {
        let mut state = self.lock();
        if state.seen.contains(&pow_hash) {
            state.counts.refused.count(WeakShareRefusal::Duplicate);
            return false;
        }
        if let Some(peer) = source.peer()
            && !state.take_peer_token(peer, now_millis)
        {
            debug!("Peer {peer} is over its weak share rate, dropping {pow_hash}");
            state.counts.refused.count(WeakShareRefusal::RateLimited);
            return false;
        }
        true
    }

    /// Count a weak share the worker did not pool, for `refusal`.
    pub fn refuse(&self, refusal: WeakShareRefusal) {
        self.lock().counts.refused.count(refusal);
    }

    /// Keep a weak share that passed its checks, mined on a share at
    /// `parent_height`, and queue it for relay to every peer but its source.
    /// Its proof of work is remembered as seen, so no copy of it is checked
    /// again; one already seen is a duplicate and is not kept twice. A full
    /// pool keeps it only in place of a weak share on an older parent, which
    /// would expire first.
    pub fn insert(&self, weak_share: WeakShare, parent_height: u32, source: WeakShareSource) {
        self.insert_at(weak_share, parent_height, source, now_millis());
    }

    /// [`Self::insert`] at `now_millis`, milliseconds since the epoch, the
    /// time it is remembered as pooled at.
    pub(crate) fn insert_at(
        &self,
        weak_share: WeakShare,
        parent_height: u32,
        source: WeakShareSource,
        now_millis: u64,
    ) {
        let pow_hash = weak_share.pow_hash();
        {
            let mut state = self.lock();
            if state.seen.contains(&pow_hash) {
                state.counts.refused.count(WeakShareRefusal::Duplicate);
                return;
            }
            if state.pooled.len() >= MAX_POOL_WEAK_SHARES {
                let oldest = state
                    .pooled
                    .iter()
                    .min_by_key(|(_, pooled)| (pooled.parent_height, pooled.sequence))
                    .map(|(hash, pooled)| (*hash, pooled.parent_height));
                match oldest {
                    Some((oldest_hash, oldest_height)) if oldest_height < parent_height => {
                        state.drop_pooled(&oldest_hash);
                    }
                    _ => {
                        debug!("Weak pool full, dropping weak share {pow_hash}");
                        state.counts.refused.count(WeakShareRefusal::PoolFull);
                        return;
                    }
                }
            }
            state.mark_seen(pow_hash);
            let sequence = state.next_sequence;
            state.next_sequence += 1;
            match source {
                WeakShareSource::Local => state.counts.found += 1,
                WeakShareSource::Peer(_) => state.counts.received += 1,
            }
            state.pooled.insert(
                pow_hash,
                PooledWeakShare {
                    weak_share: weak_share.clone(),
                    parent_height,
                    sequence,
                    pooled_at_millis: now_millis,
                    carried_on_best_chain: false,
                },
            );
        }
        let relay = RelayWeakShare {
            weak_share,
            source: source.peer(),
        };
        if self.relay_tx.try_send(relay).is_err() {
            debug!("Weak share relay queue full, not relaying {pow_hash}");
        } else {
            self.lock().counts.relayed += 1;
        }
    }

    /// The weak shares a share built on `mining_base`, at
    /// `mining_base_height`, may carry: each mined on a parent at most
    /// `WEAK_DEPTH` below that share and below it, and none carried by the
    /// mining base or its ancestors that could have carried it. Oldest parent
    /// first, so none expire; the job builder keeps the first that fit
    /// `WEAK_CAP` and `WEAK_BYTES`.
    ///
    /// Drops the weak shares that expired, and those mined on a share this
    /// node has since found `Invalid` (the worker refuses one whose parent
    /// is already `Invalid`, but a parent is relayed before its body is
    /// checked, so a weak share on it may pass first). Those the chain ending
    /// at the mining base, the best chain, carries are left out but kept
    /// until they expire, so they are offered again if their carrier becomes
    /// an uncle. A store read that fails leaves the share carrying none,
    /// which is always valid.
    pub fn select_for_share(
        &self,
        mining_base: BlockHash,
        mining_base_height: u32,
    ) -> Vec<WeakShare> {
        let carrier_height = mining_base_height + 1;
        let min_parent_height = carrier_height.saturating_sub(WEAK_DEPTH);
        let parents = {
            let mut state = self.lock();
            state.expire_below(min_parent_height);
            state.pooled_parents()
        };
        if parents.is_empty() {
            return Vec::new();
        }
        let invalid_parents = match invalid_among(&parents, &self.chain_store_handle) {
            Ok(invalid_parents) => invalid_parents,
            Err(error) => {
                debug!("No weak shares for a share on {mining_base}: {error}");
                return Vec::new();
            }
        };
        let carried = match carried_by_chain(mining_base, &self.chain_store_handle) {
            Ok(carried) => carried,
            Err(error) => {
                debug!("No weak shares for a share on {mining_base}: {error}");
                return Vec::new();
            }
        };
        let mut state = self.lock();
        state.drop_on_invalid_parents(&invalid_parents);
        state.mark_carried(&carried);
        state
            .oldest_first(mining_base_height)
            .into_iter()
            .filter(|pooled| crate::sim_overrides::carries_weak_share(&pooled.weak_share))
            .take(2 * WEAK_CAP)
            .map(|pooled| pooled.weak_share.clone())
            .collect()
    }

    /// What the pool has done since the node started.
    pub fn counts(&self) -> WeakPoolCounts {
        self.lock().counts
    }

    /// What the pool has done since the node started and how many weak
    /// shares it holds, read under one lock.
    pub fn stats(&self) -> WeakPoolStats {
        let state = self.lock();
        WeakPoolStats {
            counts: state.counts,
            pooled: state.pooled.len(),
            held: state.held.len(),
        }
    }

    /// Hold `weak_share`, whose parent this node does not have, unchecked
    /// until the parent arrives ([`Self::release_held`]). The held weak
    /// shares stay within [`MAX_HELD_WEAK_SHARES`] and
    /// [`MAX_HELD_WEAK_SHARE_BYTES`], the source holding the most bytes
    /// losing its oldest first, and each waits at most [`max_held_millis`].
    /// [`HoldOutcome::NewParent`] says no other held weak share waits for its
    /// parent yet.
    pub fn hold(&self, weak_share: WeakShare, source: WeakShareSource) -> HoldOutcome {
        let now = now_millis();
        let mut state = self.lock();
        state.expire_held(now);
        state.hold(weak_share, source, now, None)
    }

    /// Hold `weak_share`, whose check could not finish yet (a `Recoverable`
    /// failure), to check it again once its parent has a height and the
    /// confirmed tip is past `tip_height`, or at the next release without
    /// one. It keeps `held_at_millis`, when it was first held, so
    /// [`max_held_millis`] bounds all its waiting, within the same bounds as
    /// [`Self::hold`].
    pub fn hold_for_retry(
        &self,
        weak_share: WeakShare,
        source: WeakShareSource,
        held_at_millis: u64,
        tip_height: Option<u32>,
    ) -> HoldOutcome {
        let mut state = self.lock();
        state.expire_held(now_millis());
        state.hold(weak_share, source, held_at_millis, tip_height)
    }

    /// The parents the held weak shares wait for, after dropping the ones
    /// held longer than [`max_held_millis`].
    pub fn held_parents(&self) -> Vec<BlockHash> {
        let mut state = self.lock();
        state.expire_held(now_millis());
        state.held_by_parent.keys().copied().collect()
    }

    /// Take the held weak shares whose parent arrived, at the height
    /// `parent_heights` gives it, to be checked as new: those a share on a
    /// confirmed tip at `tip_height` can still carry, and, of those held for
    /// a retry, the ones whose tip it is past. Those too deep are dropped, and
    /// those whose proof of work passed meanwhile as duplicates.
    pub fn release_held(
        &self,
        parent_heights: &HashMap<BlockHash, u32>,
        tip_height: u32,
    ) -> Vec<ReleasedWeakShare> {
        self.lock().release_held(parent_heights, tip_height)
    }

    /// Weak shares held until their parent arrives.
    pub fn held_len(&self) -> usize {
        self.lock().held.len()
    }

    /// Weak shares waiting in the pool.
    pub fn len(&self) -> usize {
        self.lock().pooled.len()
    }

    pub fn is_empty(&self) -> bool {
        self.lock().pooled.is_empty()
    }

    /// Whether `pow_hash` already passed its checks.
    ///
    /// A fetch skips a hash the pool has seen: a second copy would be a
    /// duplicate, and asking for it would open a stream for nothing.
    pub fn has_seen(&self, pow_hash: &BlockHash) -> bool {
        self.lock().seen.contains(pow_hash)
    }

    /// The weak share still in the pool under `pow_hash`.
    ///
    /// Cloning out of `pooled` is what a peer is served. A share the best
    /// chain already carries stays in `pooled` until it expires, so a peer
    /// that missed it can still fetch it. One that is only held, or that
    /// [`Self::select_for_share`] dropped because its parent fell below
    /// `WEAK_DEPTH`, is not returned.
    pub fn pooled_weak_share(&self, pow_hash: &BlockHash) -> Option<WeakShare> {
        self.lock()
            .pooled
            .get(pow_hash)
            .map(|pooled| pooled.weak_share.clone())
    }

    /// The weak shares still in the pool under `pow_hashes`, in that order,
    /// `None` for each the pool does not hold, read under one lock: what a
    /// share relayed by hash is filled from. Only pooled weak shares, which
    /// passed their checks, fill a share; one that is only held is fetched
    /// from the sender, so the body is the one the miner committed.
    pub fn pooled_weak_shares(&self, pow_hashes: &[BlockHash]) -> Vec<Option<WeakShare>> {
        let state = self.lock();
        pow_hashes
            .iter()
            .map(|pow_hash| {
                state
                    .pooled
                    .get(pow_hash)
                    .map(|pooled| pooled.weak_share.clone())
            })
            .collect()
    }

    /// When the pool took each of `pow_hashes`, in milliseconds since the
    /// epoch, in that order, `None` for each it does not hold: a share about
    /// to be relayed sends the young ones and the missing ones whole.
    pub fn pooled_at_millis(&self, pow_hashes: &[BlockHash]) -> Vec<Option<u64>> {
        let state = self.lock();
        pow_hashes
            .iter()
            .map(|pow_hash| {
                state
                    .pooled
                    .get(pow_hash)
                    .map(|pooled| pooled.pooled_at_millis)
            })
            .collect()
    }

    /// Count `from_pool` weak shares of a share relayed by hash filled from
    /// the pool, and `fetched` the sender sent.
    pub fn count_fill(&self, from_pool: usize, fetched: usize) {
        let mut state = self.lock();
        state.counts.filled_from_pool += from_pool as u64;
        state.counts.fetched_for_shares += fetched as u64;
    }

    /// Count `used` prefilled weak shares that filled a share relayed by
    /// hash, and `unused` the pool already had.
    pub fn count_prefilled(&self, used: usize, unused: usize) {
        let mut state = self.lock();
        state.counts.prefilled_for_shares += used as u64;
        state.counts.prefilled_unused += unused as u64;
    }

    /// Count a share relayed by hash that was asked for whole instead.
    pub fn count_fill_fetched_whole(&self) {
        self.lock().counts.fills_fetched_whole += 1;
    }

    /// Whether a weak share with `pow_hash` is held, waiting for its parent
    /// or for another check. The fetch book uses this to tell a hold that
    /// expired from one that is still waiting, so it does not ask for a
    /// second copy of a share this node already has in hand.
    pub fn holds(&self, pow_hash: &BlockHash) -> bool {
        self.lock().held_pow_counts.contains_key(pow_hash)
    }

    /// Monotonic count of removals from the held weak shares.
    pub(crate) fn held_drops(&self) -> u64 {
        self.lock().held_drops
    }

    /// Run `retain` with the held proof-of-work hash counts under one lock if
    /// at least one held weak share was removed since `seen_drops` was last
    /// updated. `retain` runs while the pool mutex is held, so it must stay
    /// in memory and must not call back into `WeakPool`.
    pub(crate) fn retain_if_held_dropped(
        &self,
        seen_drops: &mut u64,
        retain: impl FnOnce(&HashMap<BlockHash, usize>),
    ) {
        let state = self.lock();
        if state.held_drops == *seen_drops {
            return;
        }
        *seen_drops = state.held_drops;
        retain(&state.held_pow_counts);
    }
}

/// The proof-of-work hashes of the weak shares that `mining_base` and the
/// `WEAK_DEPTH - 2` shares below it carry: every share of the best chain
/// that could already carry a weak share a share on `mining_base` may carry.
fn carried_by_chain(
    mining_base: BlockHash,
    chain_store_handle: &ChainStoreHandle,
) -> Result<HashSet<BlockHash>, crate::store::writer::StoreError> {
    let ancestor_count = WEAK_DEPTH as usize - 1;
    let mut carriers = Vec::with_capacity(ancestor_count);
    let mut current = mining_base;
    let mut steps = 0;
    while steps < ancestor_count && !is_terminal_blockhash(&current) {
        let header = chain_store_handle.get_share_header(&current)?;
        if header.weak_count > 0 {
            carriers.push(current);
        }
        current = header.prev_share_blockhash;
        steps += 1;
    }
    if carriers.is_empty() {
        return Ok(HashSet::new());
    }
    Ok(chain_store_handle
        .get_weak_summaries(&carriers)?
        .into_values()
        .flat_map(|summary| summary.pow_hashes)
        .collect())
}

/// Those of `parents` this node holds as `Invalid`. A parent not stored is
/// not among them.
fn invalid_among(
    parents: &[BlockHash],
    chain_store_handle: &ChainStoreHandle,
) -> Result<HashSet<BlockHash>, crate::store::writer::StoreError> {
    Ok(chain_store_handle
        .get_block_metadata_batch(parents)?
        .into_iter()
        .filter(|(_, metadata)| metadata.status == Status::Invalid)
        .map(|(parent, _)| parent)
        .collect())
}

/// Milliseconds since the epoch, 0 before it.
pub(crate) fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests;
