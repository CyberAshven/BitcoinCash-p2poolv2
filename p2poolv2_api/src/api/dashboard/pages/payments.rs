// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The markup of what the pool's blocks paid ([`super::super::payments`]).

use super::{Paging, ago_cell, block_href, fmt_count, fmt_sats, miner_link, pager, percent};
use bitcoin::Txid;
use maud::{Html, html};
use p2poolv2_lib::store::found_block::FoundBlock;

/// What a block paid: all of it in numbers, and one page of the payees.
pub(crate) struct PaidView {
    /// The transaction that pays.
    pub(crate) coinbase_txid: Txid,
    /// Satoshis it pays in all.
    pub(crate) total: u64,
    pub(crate) payees: usize,
    /// How many of them it leaves to a payout tree.
    pub(crate) through_tree: usize,
    /// Whether one of them may be a payout tree whose miners this node does not
    /// know.
    pub(crate) lacks_tree: bool,
    /// The addresses on this page and the satoshis each gets.
    pub(crate) rows: Vec<(String, u64)>,
    pub(crate) paging: Paging,
}

/// Whom a block paid. `None` once the node has pruned the share it is in;
/// `block_page` is the address of the page it stands on.
pub(super) fn paid_panel(paid: Option<&PaidView>, block_page: &str) -> Html {
    let Some(paid) = paid else {
        return html! {
            div.panel {
                h2 { "Payments" }
                p.panel-lead {
                    "This node no longer has the share that carries the block, so it cannot say whom the block "
                    "paid. A block explorer can: the payments are in the block's first transaction."
                }
            }
        };
    };
    html! {
        div.panel {
            h2 {
                "Payments "
                span.panel-note {
                    (fmt_sats(paid.total)) " to " (fmt_count(paid.payees as u64))
                    @if paid.payees == 1 { " address" } @else { " addresses" }
                }
            }
            p.panel-lead {
                "The block's first transaction, its coinbase, pays these addresses directly: nobody holds the money "
                "in between. It can be spent about 17 hours after the block."
                @if paid.through_tree > 0 {
                    " " (fmt_count(paid.through_tree as u64)) " of the payments do not fit into it. The pool's nodes "
                    "send them on in further transactions once it can be spent, and the fees of these come off "
                    "the amounts."
                }
                @if paid.lacks_tree {
                    " One of the addresses may stand for more miners, paid in further transactions once it can be "
                    "spent. This node does not know whom these pay."
                }
            }
            div.table-x {
                table.table.stacked {
                    thead { tr { th { "Paid to" } th { "Amount" } th { "Part of the block" } } }
                    tbody {
                        @for (payee, sats) in &paid.rows {
                            tr {
                                td { (miner_link(payee)) }
                                td.mono data-label="Amount" { (fmt_sats(*sats)) }
                                td.mono data-label="Part" { (percent(*sats as f64 / paid.total as f64)) }
                            }
                        }
                    }
                }
            }
            (pager(block_page, paid.paging))
        }
    }
}

/// What each of the pool's newest `blocks` paid a miner, in satoshis; `None`
/// where this node cannot tell.
pub(super) fn received_panel(now: u64, blocks: &[(FoundBlock, Option<u64>)]) -> Html {
    let total = blocks.iter().filter_map(|(_, sats)| *sats).sum();
    let unpaid = blocks.iter().any(|(_, sats)| *sats == Some(0));
    let unknown = blocks.iter().any(|(_, sats)| sats.is_none());
    html! {
        div.panel {
            h2 {
                "Payments "
                span.panel-note {
                    (fmt_sats(total)) " from the pool's last "
                    @if blocks.len() == 1 { "block" } @else { (blocks.len()) " blocks" }
                }
            }
            p.panel-lead {
                "Each block pays its miners itself, and a payment can be spent about 17 hours later."
                @if unpaid {
                    " A block pays nothing to an address that had no shares in its window, or whose slice was "
                    "below its payout level and lost the draw."
                }
                @if unknown {
                    " Where it says \"not known\", the block may pay miners in further transactions, and this node "
                    "does not know whom these pay."
                }
            }
            div.table-x {
                table.table.stacked {
                    thead { tr { th { "Block" } th { "Paid" } th { "Found" } } }
                    tbody {
                        @for (block, sats) in blocks {
                            tr {
                                td { a href=(block_href(&block.bitcoin_blockhash.to_string())) { (block.bitcoin_height) } }
                                td.mono data-label="Paid" {
                                    @match sats {
                                        Some(0) => "nothing",
                                        Some(sats) => (fmt_sats(*sats)),
                                        None => "not known",
                                    }
                                }
                                (ago_cell(now, u64::from(block.bitcoin_time)))
                            }
                        }
                    }
                }
            }
        }
    }
}
