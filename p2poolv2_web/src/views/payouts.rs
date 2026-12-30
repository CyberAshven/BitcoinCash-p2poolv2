// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The payouts card and page, as the overview's Payouts preview and the
//! full `/payouts` page show them: every payout address the current PPLNS
//! window credits, including donation and fee recipients, with its share of
//! the window, payout level and expected payout if a block were found now.

use crate::api::{PayoutRow, Payouts};
use crate::app::{ctx, polled_soft};
use crate::format::{UNKNOWN, fmt_bch, fmt_share};
use crate::layout::{Crumb, ErrorPage, dashboard_crumb, loading, miner_link, pager};
use crate::route::{Route, Tab};
use leptos::prelude::*;

/// Payees the overview's Payouts card previews: the biggest [`PAYOUT_TOP`]
/// of them, the rest on the payouts page.
const PAYOUT_TOP: usize = 5;

/// The overview card's heading note.
const PREVIEW_NOTE: &str = "if the block being mined is found";

/// The full page's heading note.
const PAGE_NOTE: &str = "if a block were found now";

/// What the panel says when the window credits nobody.
pub const NO_PAYEES_YET: &str = "No payees in the current PPLNS window yet.";

/// What the panel says when the node has no block template yet: the rows
/// still show their share and level, the expected amounts are dashes.
pub const NO_TEMPLATE_YET: &str = "No block template yet, so expected payouts are not shown.";

/// The overview card's empty state when the payouts feed did not answer.
const PREVIEW_UNAVAILABLE: &str = "Payout preview unavailable: the node\u{2019}s payouts feed did not answer. The rest of the dashboard is unaffected.";

/// The empty state when the node serves no payouts list at all (its binary
/// predates the endpoint) and sent no message of its own.
const NOT_SERVED: &str = "This node does not serve the PPLNS payouts list yet.";

/// The empty-state text for a node that cannot list the window's payees:
/// the endpoint's own 404/503 message when it sent one, the fallback for a
/// node whose binary predates the endpoint.
pub fn payouts_empty_message(message: &str) -> String {
    if message.trim().is_empty() {
        NOT_SERVED.to_string()
    } else {
        message.to_string()
    }
}

/// The card's or page's footer line: how many payees the window credits,
/// how many shares it covers (when the node reports it) and the template's
/// coinbase total, or that there is no template yet.
pub fn payout_footer(
    total: usize,
    share_count: Option<usize>,
    coinbase_value: Option<u64>,
) -> String {
    let mut parts = Vec::with_capacity(3);
    let noun = if total == 1 { "payee" } else { "payees" };
    parts.push(format!("{total} {noun} in the window"));
    if let Some(share_count) = share_count {
        parts.push(format!("{share_count} shares"));
    }
    let coinbase = match coinbase_value {
        None => "no block template yet".to_string(),
        Some(sats) => format!("total {} BCH", fmt_bch(sats as f64)),
    };
    parts.push(coinbase);
    parts.join(" \u{b7} ")
}

/// A payee's Level cell: the payout level `k` with the smallest payment at
/// it when the node reports one, a dash when it has no level (Bitcoin, or a
/// donation or fee recipient, which is never drawn).
fn payout_level_text(level: Option<u8>, satoshis: Option<u64>) -> String {
    match (level, satoshis) {
        (None, _) => UNKNOWN.to_string(),
        (Some(level), Some(satoshis)) => format!("{level} ({satoshis} sats)"),
        (Some(level), None) => level.to_string(),
    }
}

/// The overview preview's rows: the biggest [`PAYOUT_TOP`] payees of the
/// first page, which the endpoint already sorted by weight.
fn preview_rows(rows: Vec<PayoutRow>) -> Vec<PayoutRow> {
    rows.into_iter().take(PAYOUT_TOP).collect()
}

/// The Payouts table's rows: the payee, its share of the window's weight,
/// its payout level, the expected payout in BCH if a block were found now
/// and the expected income a month. Without a template the expected payout
/// is a dash; on Bitcoin, where there are no payout levels, the level is a
/// dash too.
pub fn payout_rows(rows: Vec<PayoutRow>) -> impl IntoView {
    rows.into_iter()
        .map(|row| {
            let share = row
                .payout_fraction
                .map(fmt_share)
                .unwrap_or_else(|| UNKNOWN.to_string());
            let level = payout_level_text(row.payout_level, row.payout_level_satoshis);
            let expected = row
                .expected_payout_satoshis
                .map(fmt_bch)
                .unwrap_or_else(|| UNKNOWN.to_string());
            let monthly = row
                .expected_income_a_month
                .map(fmt_bch)
                .unwrap_or_else(|| UNKNOWN.to_string());
            view! {
                <tr>
                    <td>{miner_link(&row.address)}</td>
                    <td class="mono">{share}</td>
                    <td class="mono">{level}</td>
                    <td class="mono">{expected}</td>
                    <td class="mono">{monthly}</td>
                </tr>
            }
        })
        .collect_view()
}

/// The Payouts table itself: the rows. Shared by the overview's preview
/// and the full payouts page so the two never drift.
pub fn payout_table(rows: Vec<PayoutRow>) -> impl IntoView {
    view! {
        <div class="table-wrap">
            <table class="table">
                <thead>
                    <tr>
                        <th>"Payee"</th>
                        <th>"Share"</th>
                        <th>"Level"</th>
                        <th>"Expected payout (BCH)"</th>
                        <th>"Expected / month (BCH)"</th>
                    </tr>
                </thead>
                <tbody>{payout_rows(rows)}</tbody>
            </table>
        </div>
    }
}

/// The overview's Payouts card: the five biggest payees in the current
/// PPLNS window by expected payout if the block being mined is found,
/// linking to the full payouts page. `preview` is the `/payouts?page=1`
/// resource's value -- `None` while loading, `Ok(Err(message))` when the
/// node has no window to anchor (404/503), `Err(_)` when the feed did not
/// answer, and rows with no template when the node has no job yet -- and
/// each renders its own empty state instead of failing the page.
pub fn payouts_panel(preview: Option<Result<Result<Payouts, String>, String>>) -> AnyView {
    let body = match preview {
        None => loading(),
        Some(Err(_)) => empty_state(PREVIEW_UNAVAILABLE),
        Some(Ok(Err(message))) => empty_state(&payouts_empty_message(&message)),
        Some(Ok(Ok(data))) if data.payees.is_empty() => empty_state(NO_PAYEES_YET),
        Some(Ok(Ok(data))) => {
            let no_template = data.coinbase_value.is_none().then(|| {
                view! { <p class="payout-note">{NO_TEMPLATE_YET}</p> }
            });
            let footer = payout_footer(data.total, data.window.share_count, data.coinbase_value);
            view! {
                {no_template}
                {payout_table(preview_rows(data.payees))}
                <div class="panel-more payout-more">
                    <span>{footer}</span>
                    <a href=Route::Payouts { page: 1 }.href()>"All payees \u{2192}"</a>
                </div>
            }
            .into_any()
        }
    };
    view! {
        <div class="panel">
            <h2>"Payouts" <span class="panel-note">{PREVIEW_NOTE}</span></h2>
            {body}
        </div>
    }
    .into_any()
}

/// The empty-state line under the heading, with `text`.
fn empty_state(text: &str) -> AnyView {
    view! { <p class="empty-state">{text.to_string()}</p> }.into_any()
}

/// The panel before the payouts feed answered.
fn loading_panel() -> AnyView {
    view! {
        <div class="panel">
            <h2>"Payouts"</h2>
            {loading()}
        </div>
    }
    .into_any()
}

/// The full payouts page: every payee the current PPLNS window credits,
/// paged 25 to a page, with its share of the window, payout level and
/// expected payout if a block were found now. The overview's Payouts card
/// previews the top five and links here.
#[component]
pub fn PayoutsPage(page: usize) -> impl IntoView {
    let context = ctx();
    context.frame.set(
        "Payouts",
        Tab::None,
        vec![dashboard_crumb(), Crumb::here("Payouts")],
    );
    let payouts = polled_soft::<Payouts>(move || format!("/payouts?page={page}"));
    move || match payouts.get() {
        None => loading_panel(),
        Some(Err(message)) => view! { <ErrorPage message=message /> }.into_any(),
        Some(Ok(Err(message))) => {
            let message = payouts_empty_message(&message);
            view! {
                <div class="panel">
                    <h2>"Payouts" <span class="panel-note">{PAGE_NOTE}</span></h2>
                    <p class="empty-state">{message}</p>
                </div>
            }
            .into_any()
        }
        Some(Ok(Ok(data))) => {
            let body = if data.payees.is_empty() {
                empty_state(NO_PAYEES_YET)
            } else {
                let no_template = data.coinbase_value.is_none().then(|| {
                    view! { <p class="payout-note">{NO_TEMPLATE_YET}</p> }
                });
                let footer =
                    payout_footer(data.total, data.window.share_count, data.coinbase_value);
                let page = data.page;
                let pages = data.pages;
                view! {
                    {no_template}
                    {payout_table(data.payees)}
                    <div class="panel-more payout-more">
                        <span>{footer}</span>
                    </div>
                    {pager(page, pages, |page| Route::Payouts { page })}
                }
                .into_any()
            };
            view! {
                <div class="panel">
                    <h2>"Payouts" <span class="panel-note">{PAGE_NOTE}</span></h2>
                    {body}
                </div>
            }
            .into_any()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_payout_footer_states_payees_shares_and_coinbase() {
        assert_eq!(
            payout_footer(3, Some(30), Some(312_500_000)),
            "3 payees in the window \u{b7} 30 shares \u{b7} total 3.1250 BCH"
        );
    }

    #[test]
    fn test_payout_footer_says_when_there_is_no_template() {
        assert_eq!(
            payout_footer(1, Some(30), None),
            "1 payee in the window \u{b7} 30 shares \u{b7} no block template yet"
        );
    }

    #[test]
    fn test_payout_footer_omits_the_share_count_when_absent() {
        assert_eq!(
            payout_footer(1, None, Some(312_500_000)),
            "1 payee in the window \u{b7} total 3.1250 BCH"
        );
    }

    #[test]
    fn test_payout_level_prints_the_level_and_its_satoshis() {
        assert_eq!(payout_level_text(Some(5), Some(17_472)), "5 (17472 sats)");
        assert_eq!(payout_level_text(Some(5), None), "5");
    }

    #[test]
    fn test_payout_level_is_a_dash_when_never_drawn() {
        assert_eq!(payout_level_text(None, None), UNKNOWN);
        assert_eq!(payout_level_text(None, Some(17_472)), UNKNOWN);
    }

    #[test]
    fn test_payouts_empty_message_prefers_the_nodes_message() {
        assert_eq!(
            payouts_empty_message("No PPLNS window yet"),
            "No PPLNS window yet"
        );
    }

    #[test]
    fn test_payouts_empty_message_falls_back_when_the_message_is_empty() {
        assert_eq!(payouts_empty_message(""), NOT_SERVED);
        assert_eq!(payouts_empty_message("   "), NOT_SERVED);
    }

    #[test]
    fn test_the_preview_keeps_the_five_biggest_payees() {
        let preview = preview_rows(vec![
            PayoutRow {
                address: "a".to_string(),
                payout_fraction: Some(0.1),
                payout_level: Some(1),
                payout_level_satoshis: Some(1_092),
                expected_payout_satoshis: Some(1_000.0),
                expected_income_a_month: Some(1_000.0),
            },
            PayoutRow {
                address: "b".to_string(),
                payout_fraction: Some(0.1),
                payout_level: Some(1),
                payout_level_satoshis: Some(1_092),
                expected_payout_satoshis: Some(1_000.0),
                expected_income_a_month: Some(1_000.0),
            },
            PayoutRow {
                address: "c".to_string(),
                payout_fraction: Some(0.1),
                payout_level: Some(1),
                payout_level_satoshis: Some(1_092),
                expected_payout_satoshis: Some(1_000.0),
                expected_income_a_month: Some(1_000.0),
            },
            PayoutRow {
                address: "d".to_string(),
                payout_fraction: Some(0.1),
                payout_level: Some(1),
                payout_level_satoshis: Some(1_092),
                expected_payout_satoshis: Some(1_000.0),
                expected_income_a_month: Some(1_000.0),
            },
            PayoutRow {
                address: "e".to_string(),
                payout_fraction: Some(0.1),
                payout_level: Some(1),
                payout_level_satoshis: Some(1_092),
                expected_payout_satoshis: Some(1_000.0),
                expected_income_a_month: Some(1_000.0),
            },
            PayoutRow {
                address: "f".to_string(),
                payout_fraction: Some(0.1),
                payout_level: Some(1),
                payout_level_satoshis: Some(1_092),
                expected_payout_satoshis: Some(1_000.0),
                expected_income_a_month: Some(1_000.0),
            },
        ]);
        assert_eq!(preview.len(), PAYOUT_TOP);
        assert_eq!(preview.first().map(|row| row.address.as_str()), Some("a"));
        assert_eq!(preview.last().map(|row| row.address.as_str()), Some("e"));
    }
}
