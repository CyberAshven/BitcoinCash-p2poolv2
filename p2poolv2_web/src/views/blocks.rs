// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The found blocks list and one found block, as `/dashboard/blocks` and
//! `/dashboard/block/<hash>` show them.

use crate::api::FoundBlock;
use crate::app::{ctx, fetched};
use crate::format::{UNKNOWN, fmt_ago, fmt_effort, fmt_effort_avg, fmt_utc, short};
use crate::layout::{
    Crumb, ErrorPage, ago_cell, dashboard_crumb, loading, miner_link, pager, share_link, stat,
};
use crate::route::{Paging, Route, Tab, block_href, looks_like_hash, share_href};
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

/// The windows the Blocks headings' effort note averages over: how many
/// of the newest finds each one covers, and what it is called there.
const EFFORT_WINDOWS: [(usize, &str); 3] = [(10, "10b"), (50, "50b"), (100, "100b")];

/// One find's effort as the ratio its Effort column shows: the kept
/// work over the kept network difficulty, and `None` when the find
/// predates effort snapshots or carries no positive difficulty to
/// divide by.
fn effort_ratio(block: &FoundBlock) -> Option<f64> {
    let effort = block.effort.as_ref()?;
    let difficulty = effort
        .network_difficulty
        .filter(|difficulty| *difficulty > 0.0)?;
    Some(effort.work / difficulty)
}

/// The mean of the per-block efforts the table's Effort column shows.
///
/// Each block contributes its work over its network difficulty exactly
/// as `fmt_effort` prints that row, blocks without a snapshot are
/// skipped, and a window with none left reads as `None` so the caller
/// prints the dash.
pub fn effort_average(blocks: &[FoundBlock]) -> Option<f64> {
    let (total, count) = blocks
        .iter()
        .filter_map(effort_ratio)
        .fold((0.0, 0usize), |(total, count), ratio| {
            (total + ratio, count + 1)
        });
    (count > 0).then(|| total / count as f64)
}

/// The Blocks headings' effort note: the windows' label and mean, then
/// the mean over every find, each pair separated by a middle dot behind
/// "Effort avg:". A window the pool has not reached yet is left out, so
/// a young pool never prints identical figures; the all-find window
/// always shows, and reads as the dash when no find in the list carries
/// an effort snapshot.
pub fn effort_avg_note(blocks: &[FoundBlock]) -> String {
    let mut parts = Vec::with_capacity(EFFORT_WINDOWS.len() + 1);
    for (window, label) in EFFORT_WINDOWS {
        if blocks.len() >= window {
            parts.push(format!(
                "{label} {}",
                fmt_effort_avg(effort_average(&blocks[..window]))
            ));
        }
    }
    parts.push(format!("all {}", fmt_effort_avg(effort_average(blocks))));
    format!(" \u{b7} Effort avg: {}", parts.join(" \u{b7} "))
}

#[component]
pub fn BlocksPage(page: usize) -> impl IntoView {
    ctx().frame.set(
        "Blocks",
        Tab::Blocks,
        vec![dashboard_crumb(), Crumb::here("Blocks")],
    );
    let blocks = fetched::<Vec<FoundBlock>>(|| "/found_blocks".into());
    move || match blocks.get() {
        None => view! {
            <div class="panel">
                <h2>"Blocks"</h2>
                {loading()}
            </div>
        }
        .into_any(),
        Some(Err(message)) => view! { <ErrorPage message=message /> }.into_any(),
        Some(Ok(all)) => {
            let paging = Paging::of(page, all.len());
            let total = all.len();
            let shown = paging.slice(&all).to_vec();
            view! {
                <div class="panel">
                    <h2>
                        "Blocks"
                        <span class="panel-note">{format!("{total} in all{}", effort_avg_note(&all))}</span>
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
    let blocks = fetched::<Vec<FoundBlock>>(|| "/found_blocks".into());
    (move || match blocks.get() {
        None => loading(),
        Some(Err(message)) => view! { <ErrorPage message=message /> }.into_any(),
        Some(Ok(all)) => {
            let Some(block) = all
                .into_iter()
                .find(|block| block.bitcoin_blockhash.eq_ignore_ascii_case(&hash))
            else {
                let message = format!("The pool has not found a block with hash {hash}.");
                return view! { <ErrorPage message=message /> }.into_any();
            };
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
    use crate::api::FoundBlockEffort;

    /// A found block carrying `effort` (None is a pre-snapshot find).
    fn find(effort: Option<FoundBlockEffort>) -> FoundBlock {
        FoundBlock {
            bitcoin_height: 1,
            bitcoin_blockhash: "bb".to_string(),
            share_blockhash: "ss".to_string(),
            bitcoin_time: 0,
            miner_bitcoin_address: "bchtest:q".to_string(),
            effort,
            coinbase_tag: None,
        }
    }

    /// A quarter effort: work 1 over difficulty 4.
    fn quarter_effort() -> Option<FoundBlockEffort> {
        Some(FoundBlockEffort {
            work: 1.0,
            network_difficulty: Some(4.0),
        })
    }

    #[test]
    fn test_effort_average_is_none_when_no_find_carries_a_snapshot() {
        let blocks = vec![find(None), find(None)];
        assert_eq!(effort_average(&blocks), None);
    }

    #[test]
    fn test_effort_average_is_the_mean_of_the_effort_column_values() {
        let three_quarters = Some(FoundBlockEffort {
            work: 3.0,
            network_difficulty: Some(4.0),
        });
        let blocks = vec![find(quarter_effort()), find(None), find(three_quarters)];
        assert_eq!(effort_average(&blocks), Some(0.5));
    }

    #[test]
    fn test_effort_average_skips_a_find_without_a_positive_difficulty() {
        let no_difficulty = Some(FoundBlockEffort {
            work: 9.0,
            network_difficulty: None,
        });
        let zero_difficulty = Some(FoundBlockEffort {
            work: 9.0,
            network_difficulty: Some(0.0),
        });
        let blocks = vec![
            find(quarter_effort()),
            find(no_difficulty),
            find(zero_difficulty),
        ];
        assert_eq!(effort_average(&blocks), Some(0.25));
    }

    #[test]
    fn test_effort_avg_note_omits_windows_the_pool_has_not_reached() {
        let blocks = vec![
            find(quarter_effort()),
            find(quarter_effort()),
            find(quarter_effort()),
        ];
        assert_eq!(effort_avg_note(&blocks), " \u{b7} Effort avg: all 25%");
    }

    #[test]
    fn test_effort_avg_note_reads_a_snapshotless_list_as_the_dash() {
        let blocks = vec![find(None), find(None), find(None)];
        assert_eq!(
            effort_avg_note(&blocks),
            format!(" \u{b7} Effort avg: all {UNKNOWN}")
        );
    }

    #[test]
    fn test_effort_avg_note_adds_the_ten_find_window_at_ten_finds() {
        let half = Some(FoundBlockEffort {
            work: 1.0,
            network_difficulty: Some(2.0),
        });
        let blocks = vec![find(half); 10];
        assert_eq!(
            effort_avg_note(&blocks),
            " \u{b7} Effort avg: 10b 50% \u{b7} all 50%"
        );
    }

    #[test]
    fn test_effort_avg_note_adds_the_fifty_find_window_at_fifty_finds() {
        let half = Some(FoundBlockEffort {
            work: 1.0,
            network_difficulty: Some(2.0),
        });
        let blocks = vec![find(half); 50];
        assert_eq!(
            effort_avg_note(&blocks),
            " \u{b7} Effort avg: 10b 50% \u{b7} 50b 50% \u{b7} all 50%"
        );
    }

    #[test]
    fn test_effort_avg_note_prints_every_window_at_a_hundred_finds() {
        let half = Some(FoundBlockEffort {
            work: 1.0,
            network_difficulty: Some(2.0),
        });
        let blocks = vec![find(half); 100];
        assert_eq!(
            effort_avg_note(&blocks),
            " \u{b7} Effort avg: 10b 50% \u{b7} 50b 50% \u{b7} 100b 50% \u{b7} all 50%"
        );
    }
}
