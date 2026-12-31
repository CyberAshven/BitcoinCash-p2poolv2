// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Out-of-band submission of non-standard transactions: the out-of-band
//! service.
//!
//! A refused transaction is valid under consensus but refused by default
//! relay policy: an oversized `OP_RETURN`, a dust output, a transaction over
//! 100 kB, a script policy finds slow to check. The pool's Bitcoin Cash
//! node never takes one into its mempool, so it never reaches a template.
//! The service takes such a transaction (or a package of them, parent
//! first), checks it, prices it, and puts it into this node's templates for
//! its own fee, which PPLNS then splits across the window like any other
//! fee.
//!
//! The design, with the reason for every rule, is `docs/out-of-band/`. In
//! short:
//!
//! - [`payload`]: what a payload is: one transaction or a package of at most
//!   [`payload::MAX_PACKAGE_TRANSACTIONS`], parent first, each at least
//!   [`payload::MIN_TRANSACTION_SIZE`] bytes.
//! - [`rules`]: the checks that need no script: an input cap, inputs
//!   confirmed or inside the package, unspent counting the mempool, the fee
//!   from the coins, and no P2PKH input signed with `SIGHASH_UTXOS` (no
//!   double-spend proof can be made for it).
//! - [`bar`]: the least fee a payload must pay: the ordinary fee plus what
//!   the delay it adds to a block's spread may cost in orphans.
//! - [`proposal`]: the consensus check, a block proposal of a coinbase plus
//!   the payload, or of a whole template with every held payload.
//! - [`held`]: the payloads that passed, first seen first, ordered by fee per
//!   byte, with a cap on what is kept.
//! - [`kept`]: payloads kept for another look: those that passed but are not
//!   held (waiting), and those the node gave no verdict on.
//! - [`note`]: the bytes a share key signs to announce a payload to the
//!   pool, and [`work`] the work that key must have done in the last week.
//! - [`offer`]: what a node does for others with its dedicated relayer key: announce
//!   their payloads with notes of its own.
//! - [`voucher`]: what a miner signs in a wallet to have a node that is not
//!   its own do so.
//! - [`ledger`]: what each key's notes have cost this node.
//! - [`notes`]: the task that trades notes and payloads with the pool, and
//!   [`shelf`] the payloads it offers.
//! - [`template`]: a template with the held payloads inserted in canonical
//!   order, within one block's room.
//! - [`envelope`]: envelope commits read from each block, which name a
//!   payload and burn its price; its bytes must arrive before the next
//!   block.
//! - [`proof`]: the double-spend proof sent to the node when a public
//!   payment spends a P2PKH coin a payload spends, since the node never
//!   makes one for a transaction it refuses.
//!
//! Nothing here is a share-chain rule: a share carries no template
//! transactions, so no share is judged by what its block would hold.

pub mod bar;
pub mod envelope;
pub mod held;
pub mod kept;
pub mod ledger;
pub mod mempool_feed;
pub mod node;
pub mod note;
pub mod notes;
pub mod offer;
pub mod payload;
pub mod proof;
pub mod proposal;
pub mod rules;
pub mod service;
pub mod shelf;
pub mod template;
pub mod voucher;
pub mod work;

#[cfg(test)]
pub(crate) mod test_support;

/// The ways in to a running service, for the API.
#[derive(Debug, Clone)]
pub struct OutOfBandHandles {
    /// The most inputs the service takes in one payload.
    pub max_inputs: usize,
    /// The service alone: what is sent here stays on this node.
    pub service: service::OutOfBandHandle,
    /// The service and then the pool: what is sent here is announced.
    pub notes: notes::NotesHandle,
    /// The Tor proxy through which this node reaches the relays that miners'
    /// wallets use, or `None` to reach them directly
    /// ([`crate::node::relay_socket::wallet_relay_proxy`]).
    pub wallet_relay_proxy: Option<String>,
}
