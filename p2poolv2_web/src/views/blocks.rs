// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The found blocks list and one found block, as `/dashboard/blocks` and
//! `/dashboard/block/<hash>` show them.

use crate::api::{FoundBlock, FoundBlockEffortAverages, FoundBlockSummary};
use crate::app::ctx;
use crate::format::{UNKNOWN, fmt_ago, fmt_effort, fmt_effort_avg, fmt_utc, short, url_component};
use crate::layout::{
    Crumb, ErrorPage, ago_cell, dashboard_crumb, loading, miner_link, pager, share_link, stat,
};
use crate::route::{PAGE_SIZE, Paging, Route, Tab, block_href, looks_like_hash, share_href};
use leptos::prelude::*;

/// The found blocks table of the overview and the blocks page.
pub fn blocks_table(blocks: Vec<FoundBlock>) -> impl IntoView {
    let rows = blocks
        .into_iter()
        .map(|block| {
            let href = block_href(&block.bitcoin_blockhash);
            let effort = block.effort.as_ref().map_or_else(
                || UNKNOWN.to_string(),
                |effort| fmt_effort(Some(effort.work), effort.network_difficulty),
            );
            view! {
                <tr>
                    <td>
                        <a href=href.clone()>{block.bitcoin_height}</a>
                    </td>
                    <td>
                        <a class="addr" href=href title=block.bitcoin_blockhash.clone()>
                            {short(&block.bitcoin_blockhash)}
                        </a>
                    </td>
                    <td>{share_link(&block.share_blockhash)}</td>
                    <td>{miner_link(&block.miner_bitcoin_address)}</td>
                    <td>{effort}</td>
                    {ago_cell(block.bitcoin_time)}
                </tr>
            }
        })
        .collect_view();
    view! {
        <div class="table-x">
            <table class="table">
                <thead>
                    <tr>
                        <th>"Height"</th>
                        <th>"Block hash"</th>
                        <th>"Share"</th>
                        <th>"Found by"</th>
                        <th>"Effort"</th>
                        <th>"Found"</th>
                    </tr>
                </thead>
                <tbody>{rows}</tbody>
            </table>
        </div>
    }
}

/// What the overview and the blocks page say before the first block.
pub const NO_BLOCKS_YET: &str = "The pool has not found a Bitcoin Cash block yet. Keep mining.";

/// The Blocks headings' effort note: the windows' label and mean, then
/// the mean over every find, each pair separated by a middle dot behind
/// "Effort avg:". A window the pool has not reached yet (`total` finds
/// short) is left out, so a young pool never prints identical figures;
/// the all-find window always shows, and reads as the dash when no find
/// carries an effort snapshot.
pub fn effort_avg_note(total: usize, averages: &FoundBlockEffortAverages) -> String {
    let mut parts = Vec::with_capacity(4);
    if total >= 10 {
        parts.push(format!("10b {}", fmt_effort_avg(averages.newest_10)));
    }
    if total >= 50 {
        parts.push(format!("50b {}", fmt_effort_avg(averages.newest_50)));
    }
    if total >= 100 {
        parts.push(format!("100b {}", fmt_effort_avg(averages.newest_100)));
    }
    parts.push(format!("all {}", fmt_effort_avg(averages.all)));
    format!(" \u{b7} Effort avg: {}", parts.join(" \u{b7} "))
}

/// The offset of `page` in `/found_blocks/summary`.
fn page_offset(page: usize) -> u32 {
    u32::try_from(page.saturating_sub(1).saturating_mul(PAGE_SIZE)).unwrap_or(u32::MAX)
}

#[component]
pub fn BlocksPage(page: usize) -> impl IntoView {
    ctx().frame.set(
        "Blocks",
        Tab::Blocks,
        vec![dashboard_crumb(), Crumb::here("Blocks")],
    );
    let connection = ctx().connection;
    let blocks = LocalResource::new(move || {
        let connection = connection.get();
        async move {
            let offset = page_offset(page);
            let summary = connection
                .get::<FoundBlockSummary>(&format!(
                    "/found_blocks/summary?num={PAGE_SIZE}&offset={offset}"
                ))
                .await?;
            let paging = Paging::of(page, summary.total);
            if paging.page == page {
                Ok((summary, paging))
            } else {
                let offset = u32::try_from(paging.skipped()).unwrap_or(u32::MAX);
                connection
                    .get::<FoundBlockSummary>(&format!(
                        "/found_blocks/summary?num={PAGE_SIZE}&offset={offset}"
                    ))
                    .await
                    .map(|summary| {
                        let paging = Paging::of(paging.page, summary.total);
                        (summary, paging)
                    })
            }
        }
    });
    move || match blocks.get() {
        None => view! {
            <div class="panel">
                <h2>"Blocks"</h2>
                {loading()}
            </div>
        }
        .into_any(),
        Some(Err(message)) => view! { <ErrorPage message=message /> }.into_any(),
        Some(Ok((summary, paging))) => {
            let total = summary.total;
            let shown = summary.blocks;
            view! {
                <div class="panel">
                    <h2>
                        "Blocks"
                        <span class="panel-note">
                            {format!(
                                "{total} in all{}",
                                effort_avg_note(total, &summary.effort_averages)
                            )}
                        </span>
                    </h2>
                    {if shown.is_empty() {
                        view! { <p class="empty-state">{NO_BLOCKS_YET}</p> }.into_any()
                    } else {
                        view! {
                            {blocks_table(shown)}
                            {pager(paging.page, paging.pages, |page| Route::Blocks { page })}
                        }
                        .into_any()
                    }}
                </div>
            }
            .into_any()
        }
    }
}

#[component]
pub fn BlockPage(hash: String) -> impl IntoView {
    if !looks_like_hash(&hash) {
        return view! { <ErrorPage message=format!("Not a block hash: {hash}") /> }.into_any();
    }
    let context = ctx();
    let label = format!("Block {}", short(&hash));
    context.frame.set(
        label.clone(),
        Tab::Blocks,
        vec![
            dashboard_crumb(),
            Crumb::link("Blocks", Route::Blocks { page: 1 }.href()),
            Crumb::here(label),
        ],
    );
    let clock = context.clock;
    let connection = context.connection;
    let path = format!("/found_block?hash={}", url_component(&hash));
    let block = LocalResource::new(move || {
        let connection = connection.get();
        let path = path.clone();
        let hash = hash.clone();
        async move {
            connection
                .get_checked::<FoundBlock>(&path)
                .await
                .map_err(|error| {
                    if error.is_not_found() {
                        format!("The pool has not found a block with hash {hash}.")
                    } else {
                        error.message
                    }
                })
        }
    });
    (move || match block.get() {
        None => loading(),
        Some(Err(message)) => view! { <ErrorPage message=message /> }.into_any(),
        Some(Ok(block)) => {
            let title = format!("Block {}", block.bitcoin_height);
            context.frame.set(
                title.clone(),
                Tab::Blocks,
                vec![
                    dashboard_crumb(),
                    Crumb::link("Blocks", Route::Blocks { page: 1 }.href()),
                    Crumb::here(title),
                ],
            );
            let time = block.bitcoin_time;
            view! {
                <a class="back-link" href=Route::Blocks { page: 1 }.href()>
                    "\u{2190} All found blocks"
                </a>
                <div class="panel">
                    <h2>
                        {format!("Block {}", block.bitcoin_height)}
                        <span class="panel-note">"found by the pool"</span>
                    </h2>
                    <div class="stat-list dynamic">
                        {stat("Height", view! { {block.bitcoin_height} }.into_any())}
                        {stat(
                            "Found",
                            view! { {move || fmt_ago(clock.get(), time)} }.into_any(),
                        )}
                        {stat("Time", view! { {fmt_utc(time)} }.into_any())}
                        {stat("Found by", miner_link(&block.miner_bitcoin_address).into_any())}
                        {stat(
                            "Coinbase tag",
                            view! {
                                <span class="mono">
                                    {block
                                        .coinbase_tag
                                        .as_deref()
                                        .unwrap_or(UNKNOWN)
                                        .to_string()}
                                </span>
                            }
                            .into_any(),
                        )}
                    </div>
                </div>
                <div class="panel">
                    <h2>"Hashes"</h2>
                    <div class="stat-list dynamic">
                        {stat(
                            "Block hash",
                            view! { <span class="mono">{block.bitcoin_blockhash.clone()}</span> }
                                .into_any(),
                        )}
                        {stat(
                            "Share carrying it",
                            view! {
                                <a class="addr" href=share_href(&block.share_blockhash)>
                                    {block.share_blockhash.clone()}
                                </a>
                            }
                                .into_any(),
                        )}
                    </div>
                </div>
            }
            .into_any()
        }
    })
    .into_any()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Effort averages with the given window values.
    fn averages(
        newest_10: Option<f64>,
        newest_50: Option<f64>,
        newest_100: Option<f64>,
        all: Option<f64>,
    ) -> FoundBlockEffortAverages {
        FoundBlockEffortAverages {
            newest_10,
            newest_50,
            newest_100,
            all,
        }
    }

    #[test]
    fn test_effort_avg_note_omits_windows_the_pool_has_not_reached() {
        let averages = averages(Some(0.25), Some(0.25), Some(0.25), Some(0.25));
        assert_eq!(effort_avg_note(3, &averages), " \u{b7} Effort avg: all 25%");
    }

    #[test]
    fn test_effort_avg_note_reads_a_snapshotless_list_as_the_dash() {
        let averages = averages(None, None, None, None);
        assert_eq!(
            effort_avg_note(3, &averages),
            format!(" \u{b7} Effort avg: all {UNKNOWN}")
        );
    }

    #[test]
    fn test_effort_avg_note_adds_the_ten_find_window_at_ten_finds() {
        let averages = averages(Some(0.5), Some(0.5), Some(0.5), Some(0.5));
        assert_eq!(
            effort_avg_note(10, &averages),
            " \u{b7} Effort avg: 10b 50% \u{b7} all 50%"
        );
    }

    #[test]
    fn test_effort_avg_note_adds_the_fifty_find_window_at_fifty_finds() {
        let averages = averages(Some(0.5), Some(0.5), Some(0.5), Some(0.5));
        assert_eq!(
            effort_avg_note(50, &averages),
            " \u{b7} Effort avg: 10b 50% \u{b7} 50b 50% \u{b7} all 50%"
        );
    }

    #[test]
    fn test_effort_avg_note_prints_every_window_at_a_hundred_finds() {
        let averages = averages(Some(0.5), Some(0.5), Some(0.5), Some(0.5));
        assert_eq!(
            effort_avg_note(100, &averages),
            " \u{b7} Effort avg: 10b 50% \u{b7} 50b 50% \u{b7} 100b 50% \u{b7} all 50%"
        );
    }

    #[test]
    fn test_page_offset_clamps_to_u32_max() {
        assert_eq!(page_offset(0), 0);
        assert_eq!(page_offset(1), 0);
        assert_eq!(page_offset(2), PAGE_SIZE as u32);
        assert_eq!(page_offset(usize::MAX), u32::MAX);
    }
}
