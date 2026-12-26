// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The weak shares this node has already checked.
//!
//! A weak share is checked when it arrives, and the share that carries it is
//! checked with every weak share in its body. The rules both checks apply
//! read only the weak share's own bytes and what its parent and its Bitcoin
//! Cash prev fix, so the second check gives what the first gave.
//! [`PassedWeakShares`] remembers the passes, as a Bitcoin node remembers the
//! scripts it ran for its mempool, and a weak share this node knows costs the
//! share that carries it two lookups.
//!
//! A pass is remembered by [`WeakShare::committed_hash`], the hash of every
//! byte of the weak share: the same proof of work with another coinbase
//! value, scriptSig or merkle branch is checked on its own. Only passes are
//! remembered, because a check may fail for data this node does not have yet.
//!
//! [`WeakShare::committed_hash`]: crate::shares::weak::WeakShare::committed_hash

use crate::shares::weak::WEAK_CAP;
use bitcoin::hashes::sha256d;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, MutexGuard};

/// Which checks of one weak share passed.
#[derive(Default)]
struct PassedChecks {
    /// Whether the weak share asks for an easier weak target
    /// (`shares::weak::weak_share_asks`), known once its header rules passed.
    asks: Option<bool>,
    /// Its rebuilt coinbase pays the window anchored at its parent.
    pays_window: bool,
}

/// The passed checks by weak share, and the weak shares in the order they
/// were first remembered, oldest first.
struct Passes {
    checks: HashMap<sha256d::Hash, PassedChecks>,
    order: VecDeque<sha256d::Hash>,
}

/// The weak shares whose checks passed on this node, at most `capacity` of
/// them. The oldest is forgotten first, and is then checked again.
///
/// The workers that check weak shares share it through their one validator.
/// Its lock is held for one lookup or one note, and no other lock is taken
/// while it is held.
pub(crate) struct PassedWeakShares {
    passes: Mutex<Passes>,
    capacity: usize,
}

impl PassedWeakShares {
    /// Room for one share's weak shares at first; it grows with what the
    /// node checks, up to `capacity`.
    pub(crate) fn with_capacity(capacity: usize) -> Self {
        Self {
            passes: Mutex::new(Passes {
                checks: HashMap::with_capacity(WEAK_CAP.min(capacity)),
                order: VecDeque::with_capacity(WEAK_CAP.min(capacity)),
            }),
            capacity,
        }
    }

    /// Whether the weak share asks for an easier weak target, when its header
    /// rules passed before.
    pub(super) fn asks(&self, committed_hash: &sha256d::Hash) -> Option<bool> {
        self.passes().checks.get(committed_hash)?.asks
    }

    /// Whether the weak share's coinbase passed before.
    pub(super) fn pays_window(&self, committed_hash: &sha256d::Hash) -> bool {
        self.passes()
            .checks
            .get(committed_hash)
            .is_some_and(|checks| checks.pays_window)
    }

    /// Note that the weak share passed its header rules, and whether it asks.
    pub(super) fn header_passed(&self, committed_hash: sha256d::Hash, asks: bool) {
        self.note(committed_hash, |checks| checks.asks = Some(asks));
    }

    /// Note that the weak share's coinbase pays its window.
    pub(super) fn coinbase_passed(&self, committed_hash: sha256d::Hash) {
        self.note(committed_hash, |checks| checks.pays_window = true);
    }

    fn note(&self, committed_hash: sha256d::Hash, passed: impl FnOnce(&mut PassedChecks)) {
        let mut passes = self.passes();
        let Passes { checks, order } = &mut *passes;
        match checks.entry(committed_hash) {
            Entry::Occupied(mut known) => passed(known.get_mut()),
            Entry::Vacant(new) => {
                passed(new.insert(PassedChecks::default()));
                order.push_back(committed_hash);
                if order.len() > self.capacity
                    && let Some(oldest) = order.pop_front()
                {
                    checks.remove(&oldest);
                }
            }
        }
    }

    fn passes(&self) -> MutexGuard<'_, Passes> {
        self.passes
            .lock()
            .expect("passed weak shares lock poisoned")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitcoin::hashes::Hash;

    fn hash(byte: u8) -> sha256d::Hash {
        sha256d::Hash::from_byte_array([byte; 32])
    }

    /// The two checks run in two workers, so each is noted on its own.
    #[test]
    fn a_passed_header_says_nothing_about_the_coinbase() {
        let passed = PassedWeakShares::with_capacity(2);

        passed.header_passed(hash(1), true);

        assert_eq!(passed.asks(&hash(1)), Some(true));
        assert!(!passed.pays_window(&hash(1)));
    }

    #[test]
    fn a_passed_coinbase_says_nothing_about_the_header() {
        let passed = PassedWeakShares::with_capacity(2);

        passed.coinbase_passed(hash(1));

        assert_eq!(passed.asks(&hash(1)), None);
        assert!(passed.pays_window(&hash(1)));
    }

    #[test]
    fn a_full_memory_forgets_only_its_oldest_weak_share() {
        let passed = PassedWeakShares::with_capacity(2);

        passed.coinbase_passed(hash(1));
        passed.coinbase_passed(hash(2));
        passed.coinbase_passed(hash(3));

        assert!(!passed.pays_window(&hash(1)));
        assert!(passed.pays_window(&hash(2)));
        assert!(passed.pays_window(&hash(3)));
    }

    /// The second check of a weak share takes no second place.
    #[test]
    fn a_weak_share_noted_twice_takes_one_place() {
        let passed = PassedWeakShares::with_capacity(2);

        passed.header_passed(hash(1), false);
        passed.coinbase_passed(hash(1));
        passed.coinbase_passed(hash(2));

        assert_eq!(passed.asks(&hash(1)), Some(false));
        assert!(passed.pays_window(&hash(1)));
        assert!(passed.pays_window(&hash(2)));
    }
}
