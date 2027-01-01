// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! One share, as `/dashboard/share/<hash>` shows it.

use crate::api::ShareDetail;
use crate::app::{ctx, fetched};
use crate::format::{UNKNOWN, fmt_weak_ratio, short, url_component, weak_difficulty};
use crate::layout::{Crumb, ErrorPage, dashboard_crumb, loading, miner_link, share_link, stat};
use crate::route::{Route, Tab, looks_like_hash, miner_href};
use leptos::prelude::*;

/// The trail to a share, through its miner once the share is known.
fn share_trail(hash: &str, owner: Option<&str>) -> Vec<Crumb> {
    let mut trail = vec![
        dashboard_crumb(),
        Crumb::link("Miners", Route::Miners { page: 1 }.href()),
    ];
    if let Some(owner) = owner {
        trail.push(Crumb::link(short(owner), miner_href(owner)));
    }
    trail.push(Crumb::here(format!("Share {}", short(hash))));
    trail
}

fn share_view(share: ShareDetail, is_block: bool) -> impl IntoView {
    let header = share.bitcoin_header;
    let owner = share.miner_bitcoin_address;
    let height = share
        .height
        .map_or_else(|| UNKNOWN.to_string(), |height| height.to_string());
    let uncles = if share.uncles.is_empty() {
        view! { <p class="empty-state">"This share includes no uncles."</p> }.into_any()
    } else {
        let rows = share
            .uncles
            .iter()
            .map(|uncle| view! { <tr><td>{share_link(uncle)}</td></tr> })
            .collect_view();
        view! {
            <div class="table-x">
                <table class="table">
                    <thead>
                        <tr>
                            <th>"Uncle"</th>
                        </tr>
                    </thead>
                    <tbody>{rows}</tbody>
                </table>
            </div>
        }
        .into_any()
    };
    // The weak-share details only render for a share that carries weak
    // shares: four stat rows and a panel between the share panel and the
    // uncles, as the node's page does. Nothing renders when the count is 0.
    let carries_weak = share.weak_count > 0;
    let weak_stats = carries_weak.then(|| {
        view! {
            {stat("Weak shares", view! { {share.weak_count.to_string()} }.into_any())}
            {stat(
                "Weak shares asking",
                view! { {share.weak_asking.to_string()} }.into_any(),
            )}
            {stat(
                "Weak ratio",
                view! { {fmt_weak_ratio(share.weak_ratio)} }.into_any(),
            )}
            {stat(
                "Weak root",
                view! { <span class="mono">{share.weak_root}</span> }.into_any(),
            )}
        }
        .into_any()
    });
    let weak_panel = carries_weak.then(|| {
        let body = if let Some(summary) = share
            .weak_summary
            .as_ref()
            .filter(|_| share.weak_shares.is_empty())
        {
            let rows = summary
                .groups
                .iter()
                .map(|group| {
                    view! {
                        <tr>
                            <td>{miner_link(&group.miner_bitcoin_address)}</td>
                            <td>{group.count.to_string()}</td>
                            <td>{group.payout_level.to_string()}</td>
                        </tr>
                    }
                })
                .collect_view();
            view! {
                <p class="empty-state">
                    "The whole weak shares were pruned one payout depth below the tip. Their summary, which the payouts read, is kept:"
                </p>
                <div class="table-x">
                    <table class="table">
                        <thead>
                            <tr>
                                <th>"Miner"</th>
                                <th>"Weak shares"</th>
                                <th>"Level"</th>
                            </tr>
                        </thead>
                        <tbody>{rows}</tbody>
                    </table>
                </div>
            }
            .into_any()
        } else if share.weak_shares.is_empty() {
            view! {
                <p class="empty-state">
                    {format!(
                        "The carried weak share bodies were pruned. Only the count of {} is kept.",
                        share.weak_count
                    )}
                </p>
            }
            .into_any()
        } else {
            let rows = share
                .weak_shares
                .iter()
                .map(|weak| {
                    view! {
                        <tr>
                            <td class="mono">{weak.pow_hash.clone()}</td>
                            <td>{miner_link(&weak.miner_bitcoin_address)}</td>
                            <td>{weak.time.clone()}</td>
                            <td class="mono">{weak_difficulty(&weak.pow_hash)}</td>
                        </tr>
                    }
                })
                .collect_view();
            view! {
                <div class="table-x">
                    <table class="table">
                        <thead>
                            <tr>
                                <th>"PoW hash"</th>
                                <th>"Miner"</th>
                                <th>"Time"</th>
                                <th>"Difficulty reached"</th>
                            </tr>
                        </thead>
                        <tbody>{rows}</tbody>
                    </table>
                </div>
            }
            .into_any()
        };
        view! {
            <div class="panel">
                <h2>
                    "Weak shares"
                    <span class="panel-note">{format!("{} carried", share.weak_count)}</span>
                </h2>
                {body}
            </div>
        }
        .into_any()
    });
    view! {
        <a class="back-link" href=miner_href(&owner)>
            {format!("\u{2190} Miner {}", short(&owner))}
        </a>
        <div class="panel">
            <h2>
                "Share"
                {is_block.then(|| view! { " " <span class="badge-block">"found a block"</span> })}
                {carries_weak
                    .then(|| {
                        view! {
                            " "
                            <span class="badge-weak">{format!("{} weak", share.weak_count)}</span>
                        }
                    })}
                <span class="panel-note">
                    {format!("{} \u{b7} {}", share.validation_status, share.chain)}
                </span>
            </h2>
            <div class="stat-list dynamic">
                {stat("Hash", view! { <span class="mono">{share.blockhash}</span> }.into_any())}
                {stat("Height", view! { {height} }.into_any())}
                {stat("Parent", share_link(&share.parent).into_any())}
                {stat("Payout address", miner_link(&owner).into_any())}
                {stat("Share chain address", miner_link(&share.miner_address).into_any())}
                {stat("Share bits", view! { <span class="mono">{share.bits}</span> }.into_any())}
                {stat("Time", view! { {share.time} }.into_any())}
                {weak_stats}
            </div>
        </div>
        {weak_panel}
        <div class="panel">
            <h2>
                "Uncles"
                <span class="panel-note">{format!("{} included", share.uncles.len())}</span>
            </h2>
            {uncles}
        </div>
        <div class="panel">
            <h2>"Bitcoin Cash header"</h2>
            <div class="stat-list dynamic">
                {stat(
                    "Block hash",
                    view! { <span class="mono">{header.block_hash}</span> }.into_any(),
                )}
                {stat(
                    "Previous block",
                    view! { <span class="mono">{header.prev_blockhash}</span> }.into_any(),
                )}
                {stat(
                    "Merkle root",
                    view! { <span class="mono">{header.merkle_root}</span> }.into_any(),
                )}
                {stat("Time", view! { {header.time} }.into_any())}
                {stat("Bits", view! { <span class="mono">{header.bits}</span> }.into_any())}
                {stat("Nonce", view! { <span class="mono">{header.nonce}</span> }.into_any())}
                {stat(
                    "Version",
                    view! { <span class="mono">{format!("{:#x}", header.version)}</span> }
                        .into_any(),
                )}
            </div>
        </div>
    }
}

#[component]
pub fn SharePage(hash: String) -> impl IntoView {
    if !looks_like_hash(&hash) {
        return view! { <ErrorPage message=format!("Not a share hash: {hash}") /> }.into_any();
    }
    let frame = ctx().frame;
    let title = format!("Share {}", short(&hash));
    frame.set(title.clone(), Tab::Miners, share_trail(&hash, None));
    let path = format!("/share?hash={}", url_component(&hash));
    let detail = fetched::<Vec<ShareDetail>>(move || path.clone());
    let connection = ctx().connection;
    //* A share that found a block is one the node's accepted finds name.
    let is_block = LocalResource::new(move || {
        let connection = connection.get();
        let blockhash = detail.with(|value| match value {
            Some(Ok(details)) => details.first().map(|share| share.blockhash.clone()),
            _ => None,
        });
        async move {
            let Some(blockhash) = blockhash else {
                return false;
            };
            connection
                .found_block_shares(&[blockhash])
                .await
                .is_ok_and(|found| !found.is_empty())
        }
    });
    (move || match detail.get() {
        None => view! { <div class="panel">{loading()}</div> }.into_any(),
        Some(Err(message)) => view! { <ErrorPage message=message /> }.into_any(),
        Some(Ok(details)) => match details.into_iter().next() {
            None => {
                let message = format!("No share has hash {hash}.");
                view! { <ErrorPage message=message /> }.into_any()
            }
            Some(share) => {
                frame.set(
                    title.clone(),
                    Tab::Miners,
                    share_trail(&hash, Some(&share.miner_bitcoin_address)),
                );
                share_view(share, is_block.get().unwrap_or(false)).into_any()
            }
        },
    })
    .into_any()
}
