// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The work each share key did in the last week: what a ticket stands on.
//!
//! Counted in weak shares' worth over the [`WORK_SPAN`] share heights that
//! end [`WORK_DEPTH`] below the tip, so every node on the same share chain
//! counts the same. A weak share is worth one, and so is a share or an
//! uncle at the minimum; a heavier share is worth as many weak shares as
//! its own work holds. The work belongs to the key that did it, the
//! `miner_address` in each header, whoever holds the payout right since.

use crate::accounting::payout::sharechain_pplns::pplns_window::BCH_COINBASE_MATURITY;
use crate::out_of_band::note::KeyHash;
#[cfg(test)]
#[mockall_double::double]
use crate::shares::chain::chain_store_handle::ChainStoreHandle;
#[cfg(not(test))]
use crate::shares::chain::chain_store_handle::ChainStoreHandle;
use crate::shares::share_block::ShareHeader;
use crate::shares::weak::{is_at_minimum, target_work, weak_work};
use crate::store::writer::StoreError;
use bitcoin::{BlockHash, CompactTarget, Target};
use p2poolv2_wallet::share_owner::ShareOwner;
use std::collections::HashMap;

/// How many share heights a ticket looks back over: a week at one share
/// every ten seconds.
pub const WORK_SPAN: u32 = 60_480;

/// How far below the tip that week ends: the maturity a share's payout
/// waits for, deep enough that nodes agree on the shares above it.
pub const WORK_DEPTH: u32 = BCH_COINBASE_MATURITY as u32;

/// Heights read from the store at a time.
const HEIGHTS_READ: u32 = 2_000;

/// The heights counted, first and last, with the share at the last.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Counted {
    from: u32,
    to: u32,
    to_hash: BlockHash,
}

/// How a height's shares change the count.
#[derive(Clone, Copy)]
enum Change {
    Add,
    Remove,
}

/// Each share key's work in the last week, kept up to date with the
/// confirmed share chain by [`Self::refresh`].
#[derive(Debug, Clone)]
pub struct ShareWork {
    /// The share chain's easiest target, which bounds weak targets.
    ceiling: CompactTarget,
    worth: HashMap<KeyHash, u64>,
    counted: Option<Counted>,
}

impl ShareWork {
    /// No work counted yet, on a share chain whose easiest target is
    /// `ceiling`.
    pub fn new(ceiling: CompactTarget) -> Self {
        Self {
            ceiling,
            worth: HashMap::new(),
            counted: None,
        }
    }

    /// The weak shares' worth of work `key` did in the week.
    pub fn worth(&self, key: &KeyHash) -> u64 {
        self.worth.get(key).copied().unwrap_or(0)
    }

    /// Every key with work in the week, and its worth.
    pub fn keys(&self) -> impl Iterator<Item = (&KeyHash, u64)> {
        self.worth.iter().map(|(key, &worth)| (key, worth))
    }

    /// Whether any share has been counted: not before the chain is
    /// [`WORK_DEPTH`] deep.
    pub fn is_ready(&self) -> bool {
        self.counted.is_some()
    }

    /// Count up to `chain`'s tip: read the heights that came into the week
    /// and the ones that left it, or the whole week the first time and when
    /// a reorg replaced the shares counted last. After an error the count
    /// stays as it was.
    pub fn refresh(&mut self, chain: &ChainStoreHandle) -> Result<(), StoreError> {
        let Some(to) = chain
            .get_tip_height()?
            .and_then(|tip| tip.checked_sub(WORK_DEPTH))
            .filter(|&to| to > 0)
        else {
            self.worth.clear();
            self.counted = None;
            return Ok(());
        };
        // The genesis share is nobody's work.
        let from = to.saturating_sub(WORK_SPAN - 1).max(1);
        let to_hash = chain.get_confirmed_at_height(to)?;
        let mut next = self.clone();
        let counted = match self.counted {
            Some(counted)
                if counted.to <= to
                    && counted.to >= from
                    && chain.get_confirmed_at_height(counted.to)? == counted.to_hash =>
            {
                counted
            }
            _ => {
                next.worth.clear();
                Counted {
                    from,
                    to: from - 1,
                    to_hash,
                }
            }
        };
        if counted.to < to {
            next.count(chain, counted.to + 1, to, Change::Add)?;
        }
        if counted.from < from {
            next.count(chain, counted.from, from - 1, Change::Remove)?;
        }
        next.worth.retain(|_, worth| *worth > 0);
        next.counted = Some(Counted { from, to, to_hash });
        *self = next;
        Ok(())
    }

    /// Add or remove the work of the shares at heights `from` to `to`.
    fn count(
        &mut self,
        chain: &ChainStoreHandle,
        from: u32,
        to: u32,
        change: Change,
    ) -> Result<(), StoreError> {
        let mut first = from;
        while first <= to {
            let last = to.min(first.saturating_add(HEIGHTS_READ - 1));
            self.count_heights(chain, first, last, change)?;
            first = last + 1;
        }
        Ok(())
    }

    fn count_heights(
        &mut self,
        chain: &ChainStoreHandle,
        from: u32,
        to: u32,
        change: Change,
    ) -> Result<(), StoreError> {
        // One height more: the parent of the first share.
        let confirmed = chain.get_confirmed_headers_in_range(from.saturating_sub(1), to)?;
        let uncles: Vec<BlockHash> = confirmed
            .iter()
            .filter(|share| share.height >= from)
            .flat_map(|share| share.header.uncles.iter().copied())
            .collect();
        let carriers: Vec<BlockHash> = confirmed
            .iter()
            .filter(|share| share.height >= from && share.header.weak_count > 0)
            .map(|share| share.blockhash)
            .collect();
        let uncle_headers = if uncles.is_empty() {
            Vec::new()
        } else {
            chain.get_share_headers(&uncles)?
        };
        let summaries = if carriers.is_empty() {
            HashMap::new()
        } else {
            chain.get_weak_summaries(&carriers)?
        };
        let parents: HashMap<BlockHash, &ShareHeader> = confirmed
            .iter()
            .map(|share| (share.blockhash, &share.header))
            .chain(uncle_headers.iter().map(|(hash, header)| (*hash, header)))
            .collect();
        let full_shares = confirmed
            .iter()
            .filter(|share| share.height >= from)
            .map(|share| &share.header)
            .chain(uncle_headers.iter().map(|(_, header)| header));
        for header in full_shares {
            let worth = self.share_worth(chain, header, &parents)?;
            self.change(&header.miner_address, worth, change);
        }
        for group in summaries.values().flat_map(|summary| &summary.groups) {
            self.change(&group.share_owner, u64::from(group.count), change);
        }
        Ok(())
    }

    /// How many weak shares `header`'s own work is worth, at least one.
    fn share_worth(
        &self,
        chain: &ChainStoreHandle,
        header: &ShareHeader,
        parents: &HashMap<BlockHash, &ShareHeader>,
    ) -> Result<u64, StoreError> {
        if is_at_minimum(header) {
            return Ok(1);
        }
        let read;
        let parent = match parents.get(&header.prev_share_blockhash) {
            Some(parent) => parent,
            None => {
                read = chain.get_share_headers(&[header.prev_share_blockhash])?;
                match read.first() {
                    Some((_, parent)) => parent,
                    None => return Ok(1),
                }
            }
        };
        let weak = weak_work(parent, self.ceiling).max(1);
        let own = target_work(Target::from_compact(header.bits));
        Ok(u64::try_from(own / weak).unwrap_or(u64::MAX).max(1))
    }

    fn change(&mut self, owner: &ShareOwner, by: u64, change: Change) {
        // A Bitcoin share has no key a note could be signed with.
        let ShareOwner::CashP2pkh(key) = owner else {
            return;
        };
        let worth = self.worth.entry(*key).or_default();
        *worth = match change {
            Change::Add => worth.saturating_add(by),
            Change::Remove => worth.saturating_sub(by),
        };
    }

    /// A count that says `worth`, for tests of what reads it.
    #[cfg(test)]
    pub fn of(worth: impl IntoIterator<Item = (KeyHash, u64)>) -> Self {
        use bitcoin::hashes::Hash;
        Self {
            ceiling: CompactTarget::from_consensus(0x1d00_ffff),
            worth: worth.into_iter().collect(),
            counted: Some(Counted {
                from: 1,
                to: 1,
                to_hash: BlockHash::all_zeros(),
            }),
        }
    }
}

#[cfg(test)]
mod tests;
