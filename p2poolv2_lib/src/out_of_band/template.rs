// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! A template with the held payloads in it.
//!
//! Payloads go in by priority ([`HeldPayload::cmp_priority`]) while they fit
//! one block's room: a count, a total check time, the block size limit
//! less the coinbase's room, and the block's SigChecks. In a block the
//! node's own transactions fill, the cheapest of them make way for a payload
//! that pays more than they do together, as they would for one the node
//! relayed. For what the pool's coinbase pushes out in any case no payload
//! has to pay. A payload that does not fit waits for the next block, however
//! big it is while a block can hold it. One that takes longer to check than
//! the whole room allows goes in alone, once none pays better; one whose
//! check takes longer than [`PROPOSAL_TIMEOUT`] is not held at all. The
//! template's transactions and the payloads' are then listed in canonical
//! order, and the coinbase value grows by the payloads' fees less those of
//! the transactions that made way.
//!
//! [`PROPOSAL_TIMEOUT`]: crate::out_of_band::node::PROPOSAL_TIMEOUT
//!
//! How many SigChecks a payload runs no node tells, so it is counted at the
//! most its bytes allow ([`most_sig_checks`]), often far too many. One
//! payload of a template may therefore go over what is left: it takes all
//! of that, and the node's check of the whole block tells whether it fits
//! ([`Filled::tried`]).

use crate::out_of_band::held::HeldPayload;
use crate::out_of_band::payload::Payload;
use crate::out_of_band::proposal::ctor_key;
use crate::shares::bch_script::MAX_TX_SIGCHECKS;
use crate::stratum::sv2::ProvidedTemplate;
use crate::stratum::work::block_template::{
    BlockTemplate, TRIMMED_TEMPLATE_SPARE, TemplateTransaction,
};
use bitcoin::block::Header;
use bitcoin::consensus::encode::{VarInt, serialize_hex};
use bitcoin::{OutPoint, Transaction, Txid};
use std::collections::HashSet;
use std::time::Duration;
use tracing::debug;

/// Bytes of an input beside its unlocking script that count towards what its
/// scripts may cost: BCHN's `INPUT_SCRIPT_SIZE_FIXED_CREDIT`
/// (`src/script/vm_limits.h`, as the next two).
const INPUT_BYTES_BESIDE_SCRIPT: u64 = 41;

/// Operation cost each of those bytes and the script's allows: BCHN's
/// `OP_COST_BUDGET_PER_INPUT_BYTE`.
const OPERATION_COST_PER_INPUT_BYTE: u64 = 800;

/// Operation cost of one SigCheck: BCHN's `SIG_CHECK_COST_FACTOR`.
const OPERATION_COST_PER_SIG_CHECK: u64 = 26_000;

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
    /// Bytes of the pool's coinbase
    /// ([`CoinbaseSize`](crate::stratum::work::tracker::CoinbaseSize)).
    pub coinbase: u64,
}

impl Default for Room {
    fn default() -> Self {
        Self {
            max_payloads: DEFAULT_MAX_PAYLOADS,
            max_check_time: DEFAULT_MAX_CHECK_TIME,
            coinbase: 0,
        }
    }
}

/// The most SigChecks `transaction` can run. Since the May 2025 upgrade the
/// bytes of an input bound what its scripts may cost, and each SigCheck costs
/// a part of that; a transaction runs at most [`MAX_TX_SIGCHECKS`].
fn most_sig_checks(transaction: &Transaction) -> u64 {
    let of_inputs: u64 = transaction
        .input
        .iter()
        .map(|input| {
            let bytes = input.script_sig.len() as u64 + INPUT_BYTES_BESIDE_SCRIPT;
            bytes * OPERATION_COST_PER_INPUT_BYTE / OPERATION_COST_PER_SIG_CHECK
        })
        .sum();
    of_inputs.min(MAX_TX_SIGCHECKS as u64)
}

/// The largest payload a block on `template`'s parent can hold beside a
/// `coinbase` of so many bytes: the block size limit less the header, the
/// coinbase's room and one byte, the count of a payload's few transactions.
pub fn largest_payload(template: &BlockTemplate, coinbase: u64) -> u64 {
    template
        .sizelimit
        .saturating_sub(empty_block_size(template, coinbase) + 1)
}

/// Bytes of a block on `template` before any transaction and their count:
/// the header and the coinbase's room. That is what the node left free,
/// [`COINBASE_RESERVE`] or what a Template Provider was asked for, or the
/// pool's `coinbase` and the bytes to spare of a template trimmed for it
/// ([`TRIMMED_TEMPLATE_SPARE`]), whichever is more.
fn empty_block_size(template: &BlockTemplate, coinbase: u64) -> u64 {
    let left_free = template
        .provided
        .as_ref()
        .map_or(COINBASE_RESERVE, ProvidedTemplate::coinbase_room);
    Header::SIZE as u64 + left_free.max(coinbase + TRIMMED_TEMPLATE_SPARE)
}

/// The node's own transactions of a template, public ones all.
struct Public<'a> {
    template: &'a BlockTemplate,
    txids: HashSet<Txid>,
    /// The coins they spend.
    coins: HashSet<OutPoint>,
    /// Their bytes.
    size: u64,
    /// The SigChecks they leave for payloads.
    sig_checks_left: u64,
    /// Their indexes, cheapest first, worked out once a payload needs room.
    /// Empty when none of them ever makes way.
    cheapest: Option<Vec<usize>>,
    /// How many of `cheapest` made way for payloads.
    gone: usize,
}

/// The transactions that make way for one payload.
#[derive(Default)]
struct Way {
    count: usize,
    size: u64,
    fees: u64,
    sig_checks: u64,
}

impl<'a> Public<'a> {
    fn of(template: &'a BlockTemplate) -> Self {
        let mut public = Self {
            template,
            txids: HashSet::new(),
            coins: HashSet::new(),
            size: 0,
            sig_checks_left: 0,
            cheapest: None,
            gone: 0,
        };
        // A Template Provider tells no SigChecks, so its transactions are
        // counted at the most their bytes allow, as a payload's are.
        let is_provided = template.provided.is_some();
        let mut sig_checks: u64 = 0;
        for transaction in &template.transactions {
            if let Ok(txid) = transaction.txid.parse::<Txid>() {
                public.txids.insert(txid);
            }
            let mut listed = u64::from(transaction.sigops);
            if let Ok(decoded) = Transaction::try_from(transaction) {
                if is_provided {
                    listed = most_sig_checks(&decoded);
                }
                let spent = decoded.input.iter().map(|input| input.previous_output);
                public.coins.extend(spent);
            }
            sig_checks += listed;
            public.size += transaction.size();
        }
        public.sig_checks_left = template.sigoplimit.saturating_sub(sig_checks);
        public
    }

    /// Whether one of them is in `payload` or spends a coin that it spends.
    fn conflicts_with(&self, payload: &Payload) -> bool {
        payload.txids().iter().any(|txid| self.txids.contains(txid))
            || payload.spends().any(|coin| self.coins.contains(&coin))
    }

    /// The cheapest of those left that free `bytes`, or `None` when they pay
    /// `fee` or more together, or are not enough.
    fn way(&mut self, bytes: u64, fee: u64) -> Option<Way> {
        let mut way = Way::default();
        if bytes == 0 {
            return Some(way);
        }
        let template = self.template;
        let cheapest = self
            .cheapest
            .get_or_insert_with(|| template.cheapest_first().unwrap_or_default());
        while way.size < bytes {
            let index = *cheapest.get(self.gone + way.count)?;
            let transaction = &template.transactions[index];
            way.count += 1;
            way.size += transaction.size();
            way.fees = way.fees.saturating_add(transaction.fee);
            way.sig_checks += u64::from(transaction.sigops);
        }
        (way.fees < fee).then_some(way)
    }

    /// The template without those that made way.
    fn left(&self) -> BlockTemplate {
        let gone = &self.cheapest.as_deref().unwrap_or_default()[..self.gone];
        self.template.without_transactions(gone)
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
    /// The SigChecks the template's own transactions, those that did not
    /// make way, leave for payloads.
    pub sig_checks_left: u64,
    /// The payload of `included` that may run more SigChecks than were left
    /// for it, and how many those were. Only the node's check of the whole
    /// block tells whether it fits.
    pub tried: Option<(Txid, u64)>,
}

/// `template` with as many of `held` (in priority order) as fit `room`, or
/// `None` for a template the service does not change: a light template,
/// whose transactions the node keeps, or one where no payload fits.
///
/// A Template Provider's template with payloads goes to the node over RPC
/// when a block is found on it, never back to the provider, which does not
/// know them. None of its own transactions makes way, since the provider
/// does not say what they pay.
pub fn with_payloads(
    template: &BlockTemplate,
    held: &[&HeldPayload],
    room: Room,
) -> Option<Filled> {
    if template.light.is_some() {
        return None;
    }
    let mut public = Public::of(template);
    let mut size = empty_block_size(template, room.coinbase) + public.size;
    let mut count = template.transactions.len();
    // Of a block the pool's coinbase does not fit, the notifier would drop
    // the cheapest for it in any case, so no payload has to pay for those.
    let needed = size + VarInt(count as u64 + 1).size() as u64;
    let missing = needed.saturating_sub(template.sizelimit);
    if missing > TRIMMED_TEMPLATE_SPARE {
        let way = public.way(missing, u64::MAX)?;
        public.gone = way.count;
        public.sig_checks_left += way.sig_checks;
        count -= way.count;
        size -= way.size;
    }
    let mut sig_checks_left = public.sig_checks_left;
    let mut left = sig_checks_left;
    let mut tried = None;
    // A Template Provider's transactions are often counted far too high, so
    // one payload is tried even when that count takes up the whole block.
    let least_left = u64::from(template.provided.is_some());
    let mut included = Vec::new();
    let mut conflicting = Vec::new();
    let mut check_time = Duration::ZERO;
    let mut fees: u64 = 0;
    let mut added: Vec<TemplateTransaction> = Vec::new();
    for payload in held {
        let id = payload.payload.id();
        // Those that made way count too: the public mempool wins.
        if public.conflicts_with(&payload.payload) {
            conflicting.push(id);
            continue;
        }
        let new_check_time = check_time + payload.check_time;
        let is_too_slow = !included.is_empty() && new_check_time > room.max_check_time;
        if included.len() >= room.max_payloads || is_too_slow {
            continue;
        }
        let new_count = count + payload.payload.transactions().len();
        // The header, the coinbase's room and every transaction; the bytes
        // of their count, with the coinbase, come on top.
        let new_size = size + payload.payload.size();
        let needed = new_size + VarInt(new_count as u64 + 1).size() as u64;
        let Some(way) = public.way(needed.saturating_sub(template.sizelimit), payload.fee) else {
            continue;
        };
        let sig_checks: u64 = payload
            .payload
            .transactions()
            .iter()
            .map(most_sig_checks)
            .sum();
        let left_for_it = left + way.sig_checks;
        // One that may run more is tried with what is left, unless that was
        // too little before.
        let is_tried = sig_checks > left_for_it;
        let tried_with = left_for_it.max(least_left);
        if is_tried && (tried.is_some() || tried_with <= payload.sig_checks_over) {
            continue;
        }
        let Some(new_fees) = fees.checked_add(payload.fee) else {
            continue;
        };
        public.gone += way.count;
        count = new_count - way.count;
        size = new_size - way.size;
        sig_checks_left += way.sig_checks;
        if is_tried {
            tried = Some((id, tried_with));
        }
        // One that is tried leaves nothing.
        left = left_for_it.saturating_sub(sig_checks);
        check_time = new_check_time;
        fees = new_fees;
        included.push(id);
        // Each is listed with its own fee, so a template that loses some to
        // a large coinbase still claims the fees of those left, no more.
        for (index, (transaction, txid)) in payload
            .payload
            .transactions()
            .iter()
            .zip(payload.payload.txids())
            .enumerate()
        {
            added.push(TemplateTransaction {
                data: serialize_hex(transaction),
                txid: txid.to_string(),
                hash: txid.to_string(),
                depends: Vec::new(),
                fee: payload.fees.get(index).copied().unwrap_or_default(),
                sigops: most_sig_checks(transaction) as u32,
                weight: 0,
            });
        }
    }
    if included.is_empty() && conflicting.is_empty() {
        return None;
    }
    let mut filled = public.left();
    if public.gone > 0 {
        debug!(
            "{} of the node's {} transactions, paying {} sat, make way for the pool's coinbase or held payloads that pay more",
            public.gone,
            template.transactions.len(),
            template.coinbasevalue - filled.coinbasevalue
        );
    }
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
        filled.provided = template.provided.as_ref().map(ProvidedTemplate::changed);
    }
    Some(Filled {
        template: filled,
        included,
        conflicting,
        sig_checks_left,
        tried,
    })
}

#[cfg(test)]
mod tests;
