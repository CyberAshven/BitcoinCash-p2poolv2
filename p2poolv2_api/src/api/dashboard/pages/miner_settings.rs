// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The markup of the Help page's settings builder
//! ([`crate::api::dashboard::miner_settings`]): the form, and under it the
//! settings for what was sent.
//!
//! A field that a choice makes pointless is hidden by the stylesheet
//! (`.settings-form` in `pages.css`), which reads the choices as they stand in
//! the browser. One that hides nothing shows them all, and the answer is the
//! same: it leaves out what the choices do not call for.

use super::{HELP, SHARE_OWNER_ID, Site, badge_network, miner_href};
use crate::api::dashboard::miner_settings::{
    Block, Body, Choices, Device, Instance, JdMode, Problem, Settings, Templates, settings,
};
use crate::api::server::MinerTerms;
use maud::{Html, html};
use p2poolv2_lib::config::BitcoinCashNetwork;

/// Between two steps of the path the work takes: a right arrow.
const STEP: &str = " \u{2192} ";

/// The place of the settings on the page, where sending the form leads.
const ANSWER_ID: &str = "your-settings";

/// Longest worker name and longest address the form takes: a username has at
/// most 128 characters.
const MAX_WORKER_LENGTH: &str = "50";
const MAX_FIELD_LENGTH: &str = "128";

/// The builder at a node reached at `host`, with the settings for `asked` when
/// the form was sent. Nothing on a node that mines no Bitcoin Cash.
pub(super) fn builder(site: &Site, host: &str, asked: Option<&Choices>) -> Html {
    let Some(network) = badge_network(&site.badge) else {
        return html! {};
    };
    let answer = asked.map(|choices| {
        let instance = Instance {
            network: BitcoinCashNetwork::from_share_network(network),
            host: host.to_string(),
            sv2_port: super::sv2_port(site),
            authority_key: site.sv2_pubkey.clone(),
            owns_the_shares: site.miner_terms.share_owner.is_some(),
            takes_coinbase_only: site.miner_terms.takes_coinbase_only,
        };
        settings(choices, &instance)
    });
    let untouched = Choices::default();
    let problems = answer.as_ref().map_or(&[][..], |answer| &answer.problems);
    html! {
        div.help-section #settings {
            h2 { "Build your miner's settings" }
            p {
                "Your miner mines at this public P2Pool instance. Pick what your mining device "
                "speaks and who builds the block template. "
                @if site.miner_terms.share_owner.is_none() {
                    "Then type two addresses of your own wallet: blocks pay the first, and the second "
                    "owns your shares, which can be sold. "
                } @else {
                    "Then type the address that blocks pay. "
                }
                "More cases are in "
                a href="https://github.com/CyberAshven/BitcoinCash-p2poolv2/blob/main/docs/connecting-a-miner.md" {
                    "Connecting a miner"
                } "."
            }
            @if site.connects_wallets && site.miner_terms.share_owner.is_none() { (from_wallet()) }
            (form(asked.unwrap_or(&untouched), &site.miner_terms, problems))
            @if let Some(answer) = &answer { (settings_to_copy(answer)) }
        }
    }
}

/// The buttons that fill the form's two addresses in from a wallet
/// ([`crate::api::dashboard::out_of_band::login`]).
fn from_wallet() -> Html {
    html! {
        details.from-wallet {
            summary { "Fill in the two addresses from your wallet" }
            p {
                "This node reads the wallet's addresses once, picks one to own the shares and one "
                "for the payouts, and ends the connection. If it finds shares of yours in the pool, "
                "the address that has them stays the owner. Check in your wallet that both "
                "addresses are yours."
            }
            p {
                "With WizardConnect this node learns every address of the wallet, later ones too. "
                "With WalletConnect it learns the ones the wallet names. If it should know only "
                "two, type them in."
            }
            form.sign-with method="post" {
                button.outline type="submit" formaction=(format!("{HELP}/connect/wizard")) {
                    "Fill in with WizardConnect"
                }
                button.outline type="submit" formaction=(format!("{HELP}/connect/walletconnect")) {
                    "Fill in with WalletConnect"
                }
            }
        }
    }
}

/// The form, filled in with `choices`, with a mark on each field that
/// `problems` are about. It asks for nothing that `terms`, the operator's,
/// leave no choice about.
fn form(choices: &Choices, terms: &MinerTerms, problems: &[Problem]) -> Html {
    let source = choices.templates;
    let field = |name, value, label, max_length, example| {
        let is_wrong = problems.iter().any(|problem| problem.field == Some(name));
        field(name, value, label, max_length, example, is_wrong)
    };
    html! {
        form.settings-form method="post" action=(format!("{HELP}#{ANSWER_ID}")) autocomplete="off" {
            div.grid {
                fieldset {
                    legend { "Your mining device speaks" }
                    (radio("device", "sv2", choices.device == Device::Sv2,
                        "Stratum V2 (a Bitaxe from firmware 2.14 on)"))
                    (radio("device", "sv1", choices.device == Device::Sv1,
                        "Stratum V1 only (most other miners)"))
                }
                fieldset {
                    legend { "Who builds the block template" }
                    (radio("templates", "this_instance", source == Templates::ThisInstance,
                        "This public P2Pool instance (no node of my own)"))
                    (radio("templates", "knuth", source == Templates::Knuth,
                        "My SV2-compatible node (e.g. Knuth)"))
                    label.pickaxe-choice {
                        input type="checkbox" name="via_pickaxe" value="true" checked[choices.via_pickaxe];
                        "Through Pickaxe (optional)"
                    }
                    (radio("templates", "other_node", source == Templates::OtherNode,
                        "My non-SV2-compatible node (e.g. BCHN, BCHD)"))
                }
            }
            fieldset.jd-choice {
                legend { "Job Declaration mode" }
                @if terms.takes_coinbase_only {
                    (radio("jd_mode", "coinbase_only", choices.jd_mode == JdMode::CoinbaseOnly,
                        "Coinbase-Only: your transactions stay on your node"))
                    (radio("jd_mode", "full_template", choices.jd_mode == JdMode::FullTemplate,
                        "Full-Template: this instance checks the whole block"))
                } @else {
                    (radio("jd_mode", "full_template", true,
                        "Full-Template, the only one here: this instance checks the whole block"))
                }
            }
            div.fields {
                (field("payout", &choices.payout, "Payout address", MAX_FIELD_LENGTH,
                    "where your part of each block goes"))
                @if terms.share_owner.is_none() {
                    (field("share_owner", &choices.share_owner, "Share owner", MAX_FIELD_LENGTH,
                        "a fresh address of your own wallet"))
                }
                (field("worker", &choices.worker, "Worker name", MAX_WORKER_LENGTH, "rig1"))
                div.pickaxe-host {
                    (field("pickaxe_host", &choices.pickaxe_host, "Pickaxe computer's LAN address",
                        MAX_FIELD_LENGTH, "192.168.1.20"))
                }
                div.knuth-host {
                    (field("knuth_host", &choices.knuth_host, "Knuth computer's LAN address",
                        MAX_FIELD_LENGTH, "192.168.1.30"))
                }
            }
            @if terms.share_owner.is_some() {
                p {
                    "There is no share owner to type: "
                    a href=(format!("#{SHARE_OWNER_ID}")) { "the operator of this node set one" }
                    " for every miner."
                }
            }
            button.btn-primary type="submit" { "Show the settings" }
            p.form-note {
                "This node keeps nothing of what you type. When your miner connects, it sends your "
                "addresses and the worker name here anyway. Any field may stay empty: the settings then "
                "have a placeholder there."
            }
        }
    }
}

fn radio(name: &str, value: &str, is_chosen: bool, label: &str) -> Html {
    html! {
        label { input type="radio" name=(name) value=(value) checked[is_chosen]; (label) }
    }
}

/// A labelled text box, with the browser's help turned off since it holds
/// addresses and host names. One that is wrong points to the problem named
/// after it.
fn field(
    name: &str,
    value: &str,
    label: &str,
    max_length: &str,
    example: &str,
    is_wrong: bool,
) -> Html {
    html! {
        label {
            (label)
            input type="text" name=(name) value=(value) placeholder=(example) maxlength=(max_length)
                autocomplete="off" autocapitalize="off" spellcheck="false"
                aria-invalid=[is_wrong.then_some("true")]
                aria-describedby=[is_wrong.then(|| problem_id(name))];
        }
    }
}

fn problem_id(field: &str) -> String {
    format!("{field}-problem")
}

fn settings_to_copy(settings: &Settings) -> Html {
    html! {
        div.settings-answer #(ANSWER_ID) {
            h3 { "Your settings" }
            p.changed-since role="status" { "You changed a choice: press Show the settings again." }
            p { strong { (settings.path.join(STEP)) } }
            @for problem in &settings.problems {
                p.verdict.bad role="alert" id=[problem.field.map(problem_id)] { (problem.text) }
            }
            @if let Some(address) = &settings.share_address {
                (block_to_copy("Your share address", address))
            }
            @for Block { title, body } in &settings.blocks {
                @match body {
                    Body::Text(text) => (block_to_copy(title, text)),
                    Body::Fields(fields) => (fields_to_copy(title, fields)),
                }
            }
            p.form-note {
                "Click a box to select all of it, or on a phone hold your finger on it. After a change "
                "in the form, press the button again."
            }
            @for note in &settings.notes { p { (note) } }
            @if let Some(address) = &settings.payout_address {
                p {
                    a href=(miner_href(address)) { "Your miner's page" }
                    " shows its hashrate about a minute after it connects. Its first share can take hours."
                }
            }
        }
    }
}

/// `text` in a box that one click selects as a whole.
pub(super) fn block_to_copy(title: &str, text: &str) -> Html {
    html! {
        p { (title) ":" br; code.copy-block.copy-whole { (text) } }
    }
}

/// The fields of a device's settings page, each value in a box of its own.
fn fields_to_copy(title: &str, fields: &[(&str, String)]) -> Html {
    html! {
        p { (title) ":" }
        dl.fields-to-copy {
            @for (name, value) in fields {
                dt { (name) }
                dd { code.copy-block.copy-whole { (value) } }
            }
        }
    }
}
