// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Help, as `/dashboard/help` shows it, with this app's settings and the
//! settings builder added.

use crate::app::ctx;
use crate::connect::{self, Choices, Device, JdMode, Network, Node, Route, Templates};
use crate::layout::{Crumb, dashboard_crumb};
use crate::route::Tab;
use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use leptos::task::spawn_local;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::JsFuture;
use web_sys::HtmlDocument;

/// How long a Copy button says what it did.
const COPIED_SHOWN_MS: u32 = 3_000;

/// The share address prefix and the payout address prefix this badge's
/// network uses, each with its trailing colon, or `None` when the badge
/// names none of the four Bitcoin Cash networks, so an unknown badge
/// renders the bare placeholder rather than a prefix from the wrong
/// network.
fn network_prefixes(badge: &str) -> Option<(&'static str, &'static str)> {
    match badge {
        "mainnet" => Some(("p2pool:", "bitcoincash:")),
        "chipnet" => Some(("tp2pool:", "bchtest:")),
        "regtest" => Some(("rp2pool:", "bchreg:")),
        "scalenet" => Some(("sp2pool:", "bchtest:")),
        _ => None,
    }
}

#[component]
pub fn HelpPage() -> impl IntoView {
    ctx().frame.set(
        "Help",
        Tab::Help,
        vec![dashboard_crumb(), Crumb::here("Help")],
    );
    // The host this page was loaded from: a miner on the same network
    // reaches the node at it. A page with no hostname (`file:`, a sandboxed
    // frame) falls back to the placeholder.
    let host = window()
        .location()
        .hostname()
        .ok()
        .filter(|hostname| !hostname.is_empty())
        .unwrap_or_else(|| "<this node>".to_string());
    let site = ctx().site;
    // The SV2 port arrives with `/network`: miners connect over Stratum V2
    // only, and a Stratum V1 device through the translator below.
    let sv2 = move || {
        let port = site
            .get()
            .and_then(|site| site.sv2_port)
            .map_or_else(|| "<sv2 port>".to_string(), |port| port.to_string());
        format!("{host}:{port}")
    };
    // The authority key arrives with `/network` too: the bullet shows the
    // node's status word when it is absent, while the Pickaxe command keeps
    // a runnable placeholder instead.
    let pubkey = move || {
        site.get()
            .and_then(|site| site.sv2_pubkey)
            .unwrap_or_else(|| "Not configured".to_string())
    };
    let upstream_key = move || {
        site.get()
            .and_then(|site| site.sv2_pubkey)
            .unwrap_or_else(|| "<SV2 authority pubkey>".to_string())
    };
    // The share and payout address prefixes come from the badge once
    // `/network` answers, so an unknown badge renders the bare placeholder
    // rather than a prefix from the wrong network.
    let p2p_prefix = move || {
        site.get()
            .and_then(|site| network_prefixes(&site.badge))
            .map_or("", |(share, _)| share)
    };
    let payout_example = move || {
        site.get()
            .and_then(|site| network_prefixes(&site.badge))
            .map_or("", |(_, payout)| payout)
    };
    let network = move || {
        site.get().map_or_else(
            || "<network>".to_string(),
            |site| {
                if network_prefixes(&site.badge).is_some() {
                    site.badge
                } else {
                    "<network>".to_string()
                }
            },
        )
    };
    // The rates this p2pool v2 node reports, under the explanation.
    // Nothing while `/network` has not answered or the node sends neither
    // cut, so the page does not guess 0%.
    let site_cuts = move || {
        site.get()
            .as_ref()
            .and_then(|site| {
                let notes = site.cut_notes();
                if notes.is_empty() { None } else { Some(notes) }
            })
            .map(|notes| {
                view! {
                    <p>"This p2pool v2 node"</p>
                    {notes.into_iter().map(|note| view! { <p>{note}</p> }).collect_view()}
                }
            })
    };
    view! {
        <div class="panel">
            <div class="banner-warn" role="status">
                "P2Poolv2 is alpha software, mine at your own risk!"
            </div>
            <SettingsBuilder/>
            <div class="help-section">
                <h3>"Derive your share chain address"</h3>
                <p>
                    "A share chain address owns the shares your miner produces on this pool."
                    <br/>
                    "It is a separate address from your payout address: a found block pays "
                    "the payout address, while the shares the address owns can be sold."
                </p>
                <p>
                    "Make it from a fresh P2PKH receiving address of a wallet you control, on "
                    "this node's network, not from your payout address. The command takes an "
                    "address, never a private key."
                </p>
                <ul>
                    <li>
                        "Command: "
                        <code>"p2poolv2_cli bch-share-address --network <network> <P2PKH address>"</code>
                        <br/>
                        // The receiving address carries the CashAddr prefix of
                        // the network, as a payout address does; its `qq...`
                        // stem is the one the share address keeps.
                        "Example: "
                        <code>
                            "p2poolv2_cli bch-share-address --network "
                            {network}
                            " "
                            {payout_example}
                            "qq..."
                        </code>
                    </li>
                </ul>
                <p>
                    "p2poolv2_cli available at "
                    <a href="https://github.com/CyberAshven/BitcoinCash-p2poolv2">
                        "https://github.com/CyberAshven/BitcoinCash-p2poolv2"
                    </a>
                </p>
            </div>
            <div class="help-section">
                <h3>"Connect a miner"</h3>
                <p>"Stratum V2: point the miner at this node's SV2 port and pin its authority key."</p>
                <ul>
                    <li>"Host: " <code>{sv2.clone()}</code></li>
                    <li>
                        "User: " <code>"<payout address>.<worker>"</code> ", e.g. " <code>
                            {payout_example} "qz....bitaxe"
                        </code>
                    </li>
                    <li>
                        "Password: " <code>"p2p=<share chain address>"</code> ", e.g. " <code>
                            "p2p="
                            {p2p_prefix}
                            "qq..."
                        </code>
                        <br/>
                        "Options: " <code>"min-payout=<sats>"</code>
                        " and " <code>"fee-tolerance=<%>"</code> " after a comma in the password."
                        <br/>
                        "Example: " <code>
                            "p2p="
                            {p2p_prefix}
                            "qq...,min-payout=10000"
                        </code>
                    </li>
                    <li>
                        "If miner config has no password field: "
                        <code>"<payout address>.<worker>,p2p=<share chain address>"</code>
                        <br/>
                        "Example: " <code>
                            {payout_example} "qz....bitaxe,p2p=" {p2p_prefix} "qq..."
                        </code>
                    </li>
                    <li>"SV2 Authority Pubkey: " <code>{pubkey}</code></li>
                </ul>
                <p>
                    "Stratum V1: SV1 devices can mine through an SV2 translator such as "
                    <a href="https://github.com/CyberAshven/pickaxe-miner">"Pickaxe"</a> "."
                </p>
                <p>"Launch Pickaxe:"</p>
                <code>
                    "pickaxe stratum-v2 serve \\"
                    <br/>
                    "--sv1-listen <your IP>:<port> \\"
                    <br/>
                    "--upstream " {sv2} " \\"
                    <br/>
                    "--upstream-key " {upstream_key} " \\"
                    <br/>
                    "--upstream-user <payout address>.<worker>,p2p=<share chain address>"
                </code>
                <p>
                    "A source build is the same command with " <code>"pickaxe_miner"</code>
                    " in place of " <code>"pickaxe"</code> "."
                </p>
                <p>"Point your SV1 miner at " <code>"sv1-listen IP:port"</code></p>
            </div>
            <div class="help-section">
                <h3>"Donation and fee"</h3>
                <p>
                    "A block this p2pool v2 node finds has two different cuts "
                    "before the PPLNS split. The donation belongs to the software. "
                    "The fee belongs to the operator of this p2pool v2 node."
                </p>
                <ul>
                    <li>
                        <b>"Donation"</b>
                        ": the software's cut, paid to the project's built-in address "
                        <code>"bitcoincash:qze95tc2dqrnltvxfa5yhunwx5952f34fvw4g6365k"</code>
                        " (the same key on mainnet, chipnet and regtest). Peers reject "
                        "a share that pays any other donation address, so an operator "
                        "cannot point it at themselves. Unset means " <code>"1%"</code>
                        ". " <code>"donation = 0"</code>
                        " turns it off on that p2pool v2 node. A miner may choose their "
                        "own rate with " <code>"donation=<percent>"</code>
                        " (0 to 10 in steps of 0.5); without it, this p2pool v2 node's rate applies."
                    </li>
                    <li>
                        <b>"Fee"</b>
                        ": the operator of this p2pool v2 node, paid to the address "
                        "they set with " <code>"fee_address"</code>
                        ". With no fee address, this p2pool v2 node takes no fee. "
                        "The rate comes from " <code>"fee"</code>
                        " and defaults to " <code>"1%"</code>
                        " when only the address is written. It is taken from what "
                        "the donation leaves, so the two never overlap."
                    </li>
                </ul>
                <p>
                    "Each cut is capped at 10% of the reward; peers reject "
                    "shares above that."
                </p>
                {site_cuts}
            </div>
            <div class="help-section">
                <h3>"Pages"</h3>
                <ul>
                    <li>
                        <a href="#/">"Dashboard"</a>
                        ": hashrate, found blocks and the newest shares."
                    </li>
                    <li>
                        <a href="#/shares">"Shares"</a>
                        ": the confirmed share chain, newest first."
                    </li>
                    <li><a href="#/blocks">"Blocks"</a> ": every block the pool found."</li>
                    <li>
                        <a href="#/miners">"Miners"</a>
                        ": the miners on this node and their workers."
                    </li>
                    <li>
                        <a href="#/peers">"Peers"</a>
                        ": the peers connected to this node, longest uptime first."
                    </li>
                    <li>
                        "Search: a payout or share chain address opens the miner, a share hash opens the share."
                    </li>
                    <li>
                        <a href="#/settings">"Settings"</a>
                        ": the node this app reads, and its API login."
                    </li>
                </ul>
            </div>
            <div class="help-section">
                <h3>"API endpoints"</h3>
                <p>"The same data as JSON, for explorers and your own frontend:"</p>
                <ul>
                    <li>
                        <code>"/chain_info"</code> ", " <code>"/shares"</code> ", "
                        <code>"/share?hash="</code> ", " <code>"/share_headers"</code>
                    </li>
                    <li>
                        <code>"/miner?address="</code>
                        ": a miner's shares and its part of the next payout"
                    </li>
                    <li>
                        <code>"/pplns_shares"</code> ", " <code>"/candidates"</code> ", "
                        <code>"/dag"</code> ", " <code>"/transaction"</code>
                    </li>
                    <li>
                        <code>"/hashrate"</code> ", " <code>"/found_blocks"</code> ", "
                        <code>"/miners"</code> ", " <code>"/network"</code> ", "
                        <code>"/peers"</code>
                    </li>
                    <li>
                        <code>"/metrics"</code> " (Prometheus), " <code>"/blocked_ips"</code>
                        ", " <code>"/jd_prepare"</code> " and " <code>"/share_transaction"</code>
                        ": always behind the API login"
                    </li>
                </ul>
            </div>
            <div class="help-section">
                <h3>"About this dashboard"</h3>
                <p>
                    "This dashboard is Rust compiled to WebAssembly. It reads the node's JSON API, "
                    "takes new shares live from its /ws feed, and lets you zoom the hashrate chart. "
                    "It uses the stylesheets of the pages the node renders itself, so both look the same."
                </p>
            </div>
        </div>
    }
}

/// The settings builder: the miner picks its device and who builds the
/// template, types its addresses, and gets the settings for its way of
/// connecting, with this node's host, port and key filled in. Everything is
/// worked out in the browser (`connect::plan`); nothing typed here is sent.
#[component]
fn SettingsBuilder() -> impl IntoView {
    let site = ctx().site;
    // The host this page was loaded from, as in the help text below; `None`
    // keeps the placeholder.
    let host = window()
        .location()
        .hostname()
        .ok()
        .filter(|hostname| !hostname.is_empty());
    let device = RwSignal::new(Device::Sv2);
    let templates = RwSignal::new(Templates::ThisInstance);
    let via_pickaxe = RwSignal::new(false);
    let jd_mode = RwSignal::new(JdMode::CoinbaseOnly);
    let payout = RwSignal::new(String::new());
    let share_owner = RwSignal::new(String::new());
    let worker = RwSignal::new("rig1".to_string());
    let pickaxe_host = RwSignal::new(String::new());
    let knuth_host = RwSignal::new(String::new());
    let plan = Memo::new(move |_| {
        let node = site.with(|site| Node {
            host: host.clone(),
            sv2_port: site.as_ref().and_then(|site| site.sv2_port),
            authority_key: site.as_ref().and_then(|site| site.sv2_pubkey.clone()),
            network: site
                .as_ref()
                .and_then(|site| Network::from_badge(&site.badge)),
        });
        let choices = Choices {
            device: device.get(),
            templates: templates.get(),
            via_pickaxe: via_pickaxe.get(),
            jd_mode: jd_mode.get(),
            payout: payout.get(),
            share_owner: share_owner.get(),
            worker: worker.get(),
            pickaxe_host: pickaxe_host.get(),
            knuth_host: knuth_host.get(),
        };
        connect::plan(&choices, &node)
    });
    // The share address gets a full-width line under the address fields, so it
    // never breaks, and its own memo, so its Copy button keeps its state while
    // other fields change.
    let share_shown = Memo::new(move |_| plan.with(|plan| plan.share_address.clone()));
    let uses_pickaxe = move || plan.with(|plan| plan.route.uses_pickaxe());
    // Pickaxe's line under the chosen template source: a box to tick where
    // it is optional (an SV2 device on Knuth), ticked and greyed where the
    // device or the node needs it.
    let pickaxe_line = move |source: Templates| {
        move || {
            let required = Route::pickaxe_is_required(device.get(), source);
            let optional = Route::pickaxe_is_optional(device.get(), source);
            (templates.get() == source && (required || optional)).then(|| {
                view! {
                    <label class="builder-pickaxe">
                        <input
                            type="checkbox"
                            prop:checked=move || required || via_pickaxe.get()
                            prop:disabled=required
                            on:change=move |event| via_pickaxe.set(event_target_checked(&event))
                        />
                        {if required {
                            "Through Pickaxe (required)"
                        } else {
                            "Through Pickaxe (optional)"
                        }}
                    </label>
                }
            })
        }
    };
    view! {
        <div class="help-section">
            <h3>"Build your miner's settings"</h3>
            <p>
                "Either way your miner mines at this public P2Pool instance. Pick what your "
                "mining device speaks and who builds the block template, type your addresses "
                "and copy the settings. Nothing you type here leaves your browser. More cases "
                "are in "
                <a href="https://github.com/CyberAshven/BitcoinCash-p2poolv2/blob/main/docs/connecting-a-miner.md">
                    "Connecting a miner"
                </a> "."
            </p>
            <div class="grid">
                <fieldset>
                    <legend>"Your mining device speaks"</legend>
                    {radio("builder-device", device, Device::Sv2, "Stratum V2")}
                    {radio("builder-device", device, Device::Sv1, "Stratum V1 only")}
                </fieldset>
                <fieldset>
                    <legend>"Who builds the block template"</legend>
                    {radio(
                        "builder-templates",
                        templates,
                        Templates::ThisInstance,
                        "This public P2Pool instance (no node of my own)",
                    )}
                    {pickaxe_line(Templates::ThisInstance)}
                    {radio(
                        "builder-templates",
                        templates,
                        Templates::Knuth,
                        "SV2-compatible node (e.g. Knuth)",
                    )}
                    {pickaxe_line(Templates::Knuth)}
                    {radio(
                        "builder-templates",
                        templates,
                        Templates::OtherNode,
                        "Non-SV2-compatible node (e.g. BCHN, BCHD)",
                    )}
                    {pickaxe_line(Templates::OtherNode)}
                </fieldset>
            </div>
            {move || {
                (templates.get() != Templates::ThisInstance)
                    .then(|| {
                        view! {
                            <fieldset>
                                <legend>"Job Declaration mode"</legend>
                                {radio(
                                    "builder-mode",
                                    jd_mode,
                                    JdMode::CoinbaseOnly,
                                    "Coinbase-Only: your transactions stay on your node",
                                )}
                                {radio(
                                    "builder-mode",
                                    jd_mode,
                                    JdMode::FullTemplate,
                                    "Full-Template: this instance checks the whole block",
                                )}
                            </fieldset>
                        }
                    })
            }}
            <div class="grid">
                <div>
                    {text_field(
                        "builder-payout",
                        "Payout address",
                        "where your part of each block goes",
                        payout,
                    )}
                </div>
                <div>
                    {text_field(
                        "builder-share",
                        "Share owner",
                        "a P2PKH address of your own wallet",
                        share_owner,
                    )}
                </div>
                <div>{text_field("builder-worker", "Worker name", "rig1", worker)}</div>
            </div>
            {move || {
                share_shown
                    .get()
                    .map(|address| {
                        view! {
                            <CopyBlock block=connect::Block {
                                title: "Your share address".to_string(),
                                body: address,
                            }/>
                        }
                    })
            }}
            <div class="grid">
                {move || {
                    uses_pickaxe()
                        .then(|| {
                            view! {
                                <div>
                                    {text_field(
                                        "builder-pickaxe",
                                        "Pickaxe computer's LAN address",
                                        "192.168.1.20",
                                        pickaxe_host,
                                    )}
                                </div>
                            }
                        })
                }}
                {move || {
                    (templates.get() == Templates::Knuth)
                        .then(|| {
                            view! {
                                <div>
                                    {text_field(
                                        "builder-knuth",
                                        "Knuth computer's LAN address",
                                        "192.168.1.30",
                                        knuth_host,
                                    )}
                                </div>
                            }
                        })
                }}
            </div>
            {move || {
                let plan = plan.get();
                view! {
                    <p>
                        <strong>{plan.path}</strong>
                    </p>
                    {plan
                        .problems
                        .into_iter()
                        .map(|problem| view! { <p class="banner-warn" role="alert">{problem}</p> })
                        .collect_view()}
                    {plan
                        .blocks
                        .into_iter()
                        .map(|block| view! { <CopyBlock block=block/> })
                        .collect_view()}
                    {plan.notes.into_iter().map(|note| view! { <p>{note}</p> }).collect_view()}
                }
            }}
        </div>
    }
}

/// What the last press of a block's Copy button did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Copied {
    Not,
    Yes,
    /// The browser refused both ways of copying, so the text is left
    /// selected for Ctrl+C.
    Selected,
}

/// One block of settings under its title, with a button that copies it.
#[component]
fn CopyBlock(block: connect::Block) -> impl IntoView {
    let code = NodeRef::<leptos::html::Code>::new();
    let copied = RwSignal::new(Copied::Not);
    let text = block.body.clone();
    view! {
        <p>
            {block.title} ":"
            <button
                type="button"
                class="outline secondary copy-button"
                on:click=move |_| copy(&text, code, copied)
            >
                {move || match copied.get() {
                    Copied::Not => "Copy",
                    Copied::Yes => "Copied",
                    Copied::Selected => "Selected: press Ctrl+C",
                }}
            </button>
            <br/>
            <code class="copy-block" node_ref=code>{block.body}</code>
        </p>
    }
}

/// Copy `text`, the contents of `code`. The Clipboard API exists only on
/// pages served over HTTPS or from localhost; a node's page opened over
/// plain HTTP from another computer of the LAN copies by selecting the code
/// element instead. Both run inside the click, as browsers require.
fn copy(text: &str, code: NodeRef<leptos::html::Code>, copied: RwSignal<Copied>) {
    let window = window();
    if window.is_secure_context() {
        let written = JsFuture::from(window.navigator().clipboard().write_text(text));
        spawn_local(async move {
            let done = match written.await {
                Ok(_) => Copied::Yes,
                Err(_) => select_and_copy(code),
            };
            show_copied(copied, done).await;
        });
    } else {
        let done = select_and_copy(code);
        spawn_local(show_copied(copied, done));
    }
}

/// Select the text of `code` and copy the selection.
fn select_and_copy(code: NodeRef<leptos::html::Code>) -> Copied {
    let Some(element) = code.get_untracked() else {
        return Copied::Not;
    };
    let Ok(Some(selection)) = window().get_selection() else {
        return Copied::Not;
    };
    if selection.select_all_children(&element).is_err() {
        return Copied::Not;
    }
    let copied = document()
        .dyn_into::<HtmlDocument>()
        .ok()
        .and_then(|document| document.exec_command("copy").ok())
        .unwrap_or(false);
    if copied {
        Copied::Yes
    } else {
        Copied::Selected
    }
}

/// Show `done` on the button for a few seconds. The block may be gone by
/// then, when the miner changed a choice.
async fn show_copied(copied: RwSignal<Copied>, done: Copied) {
    if copied.try_set(done).is_some() {
        return;
    }
    TimeoutFuture::new(COPIED_SHOWN_MS).await;
    copied.try_set(Copied::Not);
}

/// One radio button of a group that sets `signal` to `value`.
fn radio<T>(name: &'static str, signal: RwSignal<T>, value: T, label: &'static str) -> impl IntoView
where
    T: Copy + PartialEq + Send + Sync + 'static,
{
    view! {
        <label>
            <input
                type="radio"
                name=name
                prop:checked=move || signal.get() == value
                on:change=move |_| signal.set(value)
            />
            {label}
        </label>
    }
}

/// A labelled text box bound to `value`, with browser help turned off since
/// it holds addresses and host names.
fn text_field(
    id: &'static str,
    label: &'static str,
    placeholder: &'static str,
    value: RwSignal<String>,
) -> impl IntoView {
    view! {
        <label for=id>{label}</label>
        <input
            id=id
            type="text"
            autocomplete="off"
            autocapitalize="off"
            spellcheck="false"
            placeholder=placeholder
            bind:value=value
        />
    }
}
