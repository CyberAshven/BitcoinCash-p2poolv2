// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The markup of whom the pool's next block pays, as `GET /payouts` answers it.

use super::{
    Crumb, Paging, Site, Tab, count_of, dashboard_crumb, fmt_estimated_sats, fmt_sats, layout,
    miner_link, old_figures_note, optional, pager, percent,
};
use crate::api::dashboard::reload::Loading;
use crate::api::endpoints::miner::{PayoutRow, PayoutsResponse};
use maud::{Html, html};

/// Payees on the overview's card.
const CARD_PAYEES: usize = 5;

/// The overview's card: the payees with the largest payouts. `None` while the
/// node cannot tell, which its page gives the reason for.
pub(super) fn payouts_card(payouts: Option<&PayoutsResponse>) -> Html {
    html! {
        div.panel {
            h2 { "Payouts " span.panel-note { "if the block being mined is found" } }
            @if let Some(payouts) = payouts {
                (payees(payouts, CARD_PAYEES))
            } @else {
                p.empty-state { "This node cannot say yet whom the next block pays." }
            }
            div.panel-more.payout-more {
                @if let Some(payouts) = payouts { span { (totals(payouts)) } }
                a href="/dashboard/payouts" { "All payees \u{2192}" }
            }
        }
    }
}

/// One page of all the payees, under [`old_figures_note`] if it `is_old`.
pub(crate) fn payouts(
    site: &Site,
    payouts: &PayoutsResponse,
    is_old: bool,
    loading: &Loading,
) -> Html {
    let paging = Paging {
        page: payouts.page,
        pages: payouts.pages,
    };
    let body = html! {
        div.panel {
            h2 { "Payouts " span.panel-note { "if a block were found now" } }
            @if is_old { (old_figures_note()) }
            p.panel-lead {
                "The pool's next block pays for the work of all of these, whoever finds it. A payout below the "
                "payee's level goes into a draw: it comes less often but is larger, and it is the same on average."
            }
            (payees(payouts, payouts.page_size))
            div.panel-more.payout-more { span { (totals(payouts)) } }
            (pager("/dashboard/payouts", paging))
        }
    };
    layout(
        site,
        "Payouts",
        Tab::None,
        &[dashboard_crumb(), Crumb::here("Payouts")],
        loading,
        body,
    )
}

/// The first `most` payees of the page. A chain has none until its first
/// shares are old enough to count.
fn payees(payouts: &PayoutsResponse, most: usize) -> Html {
    html! {
        @if payouts.total == 0 {
            p.empty-state {
                "This node knows of no share that counts yet. A share counts after about 17 minutes, "
                "and until the first one does, a block pays its finder alone."
            }
        } @else {
            (template_note(payouts))
            (payouts_table(payouts.payees.iter().take(most)))
        }
    }
}

fn template_note(payouts: &PayoutsResponse) -> Html {
    html! {
        @if payouts.coinbase_value.is_none() {
            p.payout-note { "No block template yet, so expected payouts are not shown." }
        }
    }
}

fn payouts_table<'a>(payees: impl Iterator<Item = &'a PayoutRow>) -> Html {
    html! {
        div.table-x {
            table.table.stacked {
                thead {
                    tr {
                        th { "Payee" } th { "Part of the payout" } th { "Level" }
                        th { "Expected payout" } th { "Expected a month" }
                    }
                }
                tbody {
                    @for row in payees {
                        tr {
                            td { (miner_link(&row.address)) }
                            td.mono data-label="Part" { (percent(row.payout_fraction)) }
                            td.mono data-label="Level" {
                                @if let (Some(level), Some(satoshis)) = (row.payout_level, row.payout_level_satoshis) {
                                    (level) " (" (fmt_sats(satoshis)) ")"
                                } @else { "\u{2014}" }
                            }
                            td.mono data-label="Payout" {
                                (optional(row.expected_payout_satoshis, |sats| fmt_sats(sats as u64)))
                            }
                            td.mono data-label="A month" {
                                (optional(row.expected_income_a_month, fmt_estimated_sats))
                            }
                        }
                    }
                }
            }
        }
    }
}

/// How many payees and shares the window has, and what the block pays in all.
fn totals(payouts: &PayoutsResponse) -> Html {
    html! {
        (count_of(payouts.total as u64, "payee"))
        " in the window \u{b7} " (count_of(payouts.window.share_count as u64, "share"))
        @if let Some(coinbase_value) = payouts.coinbase_value {
            " \u{b7} total " (fmt_sats(coinbase_value))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::endpoints::miner::WindowSummary;

    /// A coinbase of 1,000,000 satoshis: 99 % to a miner whose level is 5, 1 % to
    /// a donation address, which has no level.
    #[test]
    fn a_payee_has_its_amounts_and_a_donation_address_no_level() {
        let table = payouts_table(
            [
                PayoutRow {
                    address: "bchtest:qminer".to_string(),
                    weight: "990".to_string(),
                    payout_fraction: 0.99,
                    payout_level: Some(5),
                    payout_level_satoshis: Some(17_472),
                    expected_payout_satoshis: Some(990_000.0),
                    expected_income_a_month: Some(123_456_789.0),
                },
                PayoutRow {
                    address: "bchtest:qdonation".to_string(),
                    weight: "10".to_string(),
                    payout_fraction: 0.01,
                    payout_level: None,
                    payout_level_satoshis: None,
                    expected_payout_satoshis: Some(10_000.0),
                    expected_income_a_month: None,
                },
            ]
            .iter(),
        )
        .into_string();

        assert!(table.contains(
            "<td class=\"mono\" data-label=\"Part\">99.00%</td>\
             <td class=\"mono\" data-label=\"Level\">5 (17,472 sats)</td>\
             <td class=\"mono\" data-label=\"Payout\">990,000 sats</td>\
             <td class=\"mono\" data-label=\"A month\">1.23 BCH</td>"
        ));
        assert!(table.contains(
            "<td class=\"mono\" data-label=\"Part\">1.00%</td>\
             <td class=\"mono\" data-label=\"Level\">\u{2014}</td>\
             <td class=\"mono\" data-label=\"Payout\">10,000 sats</td>\
             <td class=\"mono\" data-label=\"A month\">\u{2014}</td>"
        ));
    }

    /// Six payees on the page, and a node without a template: the card has the
    /// five largest and says why their amounts are missing.
    #[test]
    fn the_card_has_the_five_largest_payees_and_the_way_to_all_of_them() {
        let payees = (1..=6).map(|rank| PayoutRow {
            address: format!("bchtest:qpayee{rank}"),
            weight: "1".to_string(),
            payout_fraction: 1.0 / 6.0,
            payout_level: Some(5),
            payout_level_satoshis: Some(17_472),
            expected_payout_satoshis: None,
            expected_income_a_month: None,
        });
        let payouts = PayoutsResponse {
            anchor: "00".repeat(32),
            anchor_height: 200,
            window: WindowSummary {
                newest_height: Some(100),
                oldest_height: Some(1),
                share_count: 1_100,
                weight: "6".to_string(),
                weight_scale: 1,
            },
            coinbase_value: None,
            total: 6,
            page: 1,
            pages: 1,
            page_size: 25,
            payees: payees.collect(),
        };

        let card = payouts_card(Some(&payouts)).into_string();

        assert!(card.contains("title=\"bchtest:qpayee5\""));
        assert!(!card.contains("qpayee6"));
        assert!(card.contains("No block template yet, so expected payouts are not shown."));
        assert!(card.contains("6 payees in the window \u{b7} 1,100 shares<"));
        assert!(card.contains("<a href=\"/dashboard/payouts\">"));
    }

    #[test]
    fn a_new_share_chain_pays_nobody_yet() {
        let payouts = PayoutsResponse {
            anchor: "00".repeat(32),
            anchor_height: 0,
            window: WindowSummary {
                newest_height: Some(0),
                oldest_height: Some(0),
                share_count: 1,
                weight: "0".to_string(),
                weight_scale: 1,
            },
            coinbase_value: None,
            total: 0,
            page: 1,
            pages: 1,
            page_size: 25,
            payees: Vec::new(),
        };

        let card = payouts_card(Some(&payouts)).into_string();

        assert!(card.contains("This node knows of no share that counts yet."));
        assert!(!card.contains("<table"));
    }

    #[test]
    fn a_node_that_cannot_tell_says_so_on_the_card() {
        let card = payouts_card(None).into_string();

        assert!(card.contains("This node cannot say yet whom the next block pays."));
        assert!(card.contains("<a href=\"/dashboard/payouts\">"));
    }
}
