// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! A template with the held payloads in it.
//!
//! Payloads go in by priority ([`HeldPayload::cmp_priority`]) while they fit
//! one block's room: a count, a total check time, the block size limit
//! less what BCHN keeps for the coinbase, and the block's SigChecks. A
//! payload that does not fit waits for the next block; it is never
//! refused for being big or slow. One that takes longer to check than the
//! whole room allows goes in alone, once none pays better. The template's
//! transactions and the payloads' are then listed in canonical order, and
//! the coinbase value grows by the payloads' fees.

use crate::out_of_band::held::HeldPayload;
use crate::out_of_band::proposal::ctor_key;
use crate::stratum::work::block_template::{BlockTemplate, TemplateTransaction};
use bitcoin::block::Header;
use bitcoin::consensus::encode::{VarInt, serialize_hex};
use bitcoin::{OutPoint, Transaction, Txid};
use std::collections::HashSet;
use std::time::Duration;

/// SigChecks one transaction may hold under consensus. A payload's own
/// count is not known before it runs, so it is counted at this bound.
pub const MAX_TRANSACTION_SIGCHECKS: u64 = 3_000;

/// Bytes BCHN keeps free in its own template for the coinbase. A pool
/// coinbase that needs more trims the template's cheapest transactions
/// (`BlockTemplate::without_cheapest_transactions`).
pub const COINBASE_RESERVE: u64 = 1_000;

/// Payloads one template holds at most, as in the lab.
pub const DEFAULT_MAX_PAYLOADS: usize = 20;

/// Check time the payloads of one template may take in all, as in the lab:
/// with one-minute blocks about a 2% orphan chance per hop.
pub const DEFAULT_MAX_CHECK_TIME: Duration = Duration::from_secs(1);

/// One block's room for payloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Room {
    /// How many payloads.
    pub max_payloads: usize,
    /// Their check time in all; a payload over it alone goes in alone.
    pub max_check_time: Duration,
}

impl Default for Room {
    fn default() -> Self {
        Self {
            max_payloads: DEFAULT_MAX_PAYLOADS,
            max_check_time: DEFAULT_MAX_CHECK_TIME,
        }
    }
}

/// What [`with_payloads`] did with a template.
#[derive(Debug, Clone)]
pub struct Filled {
    /// The template with the payloads in it.
    pub template: BlockTemplate,
    /// The ids of the payloads it holds, in priority order.
    pub included: Vec<Txid>,
    /// The ids of the payloads that conflict with the template: it spends a
    /// coin they spend, or holds one of their transactions. The node's
    /// mempool has the public spend, and the public mempool wins.
    pub conflicting: Vec<Txid>,
}

/// `template` with as many of `held` (in priority order) as fit `room`, or
/// `None` for a template the service does not change: a light template,
/// whose transactions the node keeps, or one where no payload fits.
///
/// A Template Provider's template with payloads goes to the node over RPC
/// when a block is found on it, never back to the provider, which does not
/// know them.
pub fn with_payloads(
    template: &BlockTemplate,
    held: &[&HeldPayload],
    room: Room,
) -> Option<Filled> {
    if template.light.is_some() {
        return None;
    }
    let mut template_txids: HashSet<Txid> = HashSet::new();
    let mut template_coins: HashSet<OutPoint> = HashSet::new();
    let mut size = Header::SIZE as u64 + COINBASE_RESERVE;
    let mut sigchecks: u64 = 0;
    for transaction in &template.transactions {
        if let Ok(txid) = transaction.txid.parse::<Txid>() {
            template_txids.insert(txid);
        }
        if let Ok(decoded) = Transaction::try_from(transaction) {
            template_coins.extend(decoded.input.iter().map(|input| input.previous_output));
        }
        size += transaction.data.len() as u64 / 2;
        sigchecks += u64::from(transaction.sigops);
    }
    let mut count = template.transactions.len() as u64;
    let mut included = Vec::new();
    let mut conflicting = Vec::new();
    let mut check_time = Duration::ZERO;
    let mut fees: u64 = 0;
    let mut added: Vec<TemplateTransaction> = Vec::new();
    for payload in held {
        let id = payload.payload.id();
        if payload
            .payload
            .txids()
            .iter()
            .any(|txid| template_txids.contains(txid))
            || payload
                .payload
                .spends()
                .any(|coin| template_coins.contains(&coin))
        {
            conflicting.push(id);
            continue;
        }
        if included.len() >= room.max_payloads {
            continue;
        }
        let transactions = payload.payload.transactions().len() as u64;
        let new_count = count + transactions;
        // The header, the coinbase's room and every transaction; the
        // transaction count's own bytes are added in the check below.
        let new_size = size + payload.payload.size();
        let new_sigchecks = sigchecks + transactions * MAX_TRANSACTION_SIGCHECKS;
        let new_check_time = check_time + payload.check_time;
        let is_too_slow = !included.is_empty() && new_check_time > room.max_check_time;
        if new_size + VarInt(new_count + 1).size() as u64 > template.sizelimit
            || new_sigchecks > template.sigoplimit
            || is_too_slow
        {
            continue;
        }
        let Some(new_fees) = fees.checked_add(payload.fee) else {
            continue;
        };
        count = new_count;
        size = new_size;
        sigchecks = new_sigchecks;
        check_time = new_check_time;
        fees = new_fees;
        included.push(id);
        for (transaction, txid) in payload
            .payload
            .transactions()
            .iter()
            .zip(payload.payload.txids())
        {
            added.push(TemplateTransaction {
                data: serialize_hex(transaction),
                txid: txid.to_string(),
                hash: txid.to_string(),
                depends: Vec::new(),
                fee: 0,
                sigops: MAX_TRANSACTION_SIGCHECKS as u32,
                weight: 0,
            });
        }
        // The package's fee is counted once, on its last transaction:
        // trimming drops a transaction no other one spends, so the child
        // and the fee go together.
        if let Some(last) = added.last_mut() {
            last.fee = payload.fee;
        }
    }
    if included.is_empty() && conflicting.is_empty() {
        return None;
    }
    let mut filled = template.clone();
    if !included.is_empty() {
        filled.transactions.extend(added);
        filled.transactions.sort_by_cached_key(|transaction| {
            match transaction.txid.parse::<Txid>() {
                Ok(txid) => ctor_key(&txid),
                Err(_) => [0xff; 32],
            }
        });
        for transaction in &mut filled.transactions {
            transaction.depends.clear();
        }
        filled.coinbasevalue = filled.coinbasevalue.saturating_add(fees);
        filled.provided = None;
    }
    Some(Filled {
        template: filled,
        included,
        conflicting,
    })
}

#[cfg(test)]
mod tests;
