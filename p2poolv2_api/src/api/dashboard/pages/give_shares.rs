// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The markup of "Give shares away" ([`crate::api::dashboard::give_shares`]),
//! one step after the other: whose shares, which of them and for whom, the
//! line to sign, and what became of it.

use super::out_of_band::{sentence, verdict};
use super::{
    Crumb, Site, Tab, count_of, dashboard_crumb, fmt_difficulty, fmt_duration, layout,
    payout_prefix, share_href, share_link, share_prefix, url_component,
};
use crate::api::dashboard::give_shares::{PAGE, SHARES_A_PAGE};
use crate::api::dashboard::reload::{Loading, Reload};
use crate::api::endpoints::share_utxos::ShareOutput;
use maud::{Html, html};
use p2poolv2_lib::sim_overrides::ideal_block_time;
use std::collections::HashSet;

pub(crate) const TITLE: &str = "Give shares away";

/// How to sell shares without trusting the buyer.
const TRADE_GUIDE: &str = "https://github.com/CyberAshven/BitcoinCash-p2poolv2/blob/main/docs/atomic-swap/bch-share-trading.md";

/// Shares on top of the one with the gift before anyone should count on it.
const SHARES_TO_COUNT_ON: u32 = 100;

/// When a share can move, for the middle of a sentence.
const DEEP_ENOUGH: &str = "once 100 shares are on top of it, after about 17 minutes";

/// Hashes that one share of difficulty 1 takes on average.
const HASHES_AT_DIFFICULTY_1: f64 = 4_294_967_296.0;

/// Everything the page shows.
pub(crate) struct GiveView {
    pub(crate) site: Site,
    /// The address that owns the shares, as it was typed.
    pub(crate) from: String,
    /// What has to change before it goes on.
    pub(crate) trouble: Option<String>,
    pub(crate) step: Step,
}

/// How far the visitor is.
pub(crate) enum Step {
    /// Whose shares?
    Ask,
    /// Which of them, and who gets them?
    Choose(Choice),
    /// The line is written and has to be signed.
    Sign(Signing),
    /// This node took the signed line.
    Sent(Sent),
}

/// The shares to choose from.
pub(crate) struct Choice {
    /// How many shares the address has, listed or not.
    pub(crate) total: usize,
    pub(crate) shares: Vec<ShareOutput>,
    /// Height of the newest share on the next page, if there is one.
    pub(crate) older: Option<u32>,
    /// The height from which this page lists them, so that they are the same
    /// ones when the form comes back.
    pub(crate) newest: u32,
    /// Height of the share that could carry the gift.
    pub(crate) next_height: u32,
    /// The outputs of the shares ticked.
    pub(crate) ticked: HashSet<String>,
    /// The address that gets them, as it was typed.
    pub(crate) to: String,
    /// The version of the share chain while it takes no signed lines yet.
    pub(crate) version_without_lines: Option<u32>,
}

/// The line to sign, and what it is made of.
pub(crate) struct Signing {
    /// Heights of the shares, as the line names them.
    pub(crate) heights: Vec<u32>,
    /// Their outputs, in the same order.
    pub(crate) shares: Vec<String>,
    /// Share address of who gets them, as the line names it.
    pub(crate) to: String,
    /// The same address, as a wallet shows it.
    pub(crate) to_in_a_wallet: String,
    /// The address to sign with, as a wallet shows it.
    pub(crate) sign_with: String,
    pub(crate) line: String,
    /// The signature that came back, kept after a bad one.
    pub(crate) signature: String,
    /// Where the list was, for the way back to it.
    pub(crate) newest: Option<u32>,
}

/// What became of a signed line.
pub(crate) enum Sent {
    /// This node has it, and no share carries it yet: the page looks again.
    Waits(Reload),
    /// This node knows no such transaction.
    Unknown,
    /// A confirmed share carries it.
    Carried {
        share: String,
        height: u32,
        shares_above: u32,
        /// How many shares it moved, and the share address of who has them
        /// now. `None` when no signed line moved them there.
        moved: Option<(usize, String)>,
    },
}

pub(crate) fn give_shares(view: &GiveView) -> Html {
    let reload = match &view.step {
        Step::Sent(Sent::Waits(look_again)) => Some(look_again.clone()),
        _ => None,
    };
    let body = html! {
        div.panel.transaction {
            h2 { (TITLE) }
            @if matches!(view.step, Step::Ask | Step::Choose(_)) { (what_it_is()) }
            @if let Some(trouble) = &view.trouble {
                div.verdict.bad role="alert" { (sentence(trouble)) }
            }
            @match &view.step {
                Step::Ask => (whose(view)),
                Step::Choose(choice) => { (whose(view)) (choose(view, choice)) }
                Step::Sign(signing) => (sign(view, signing)),
                Step::Sent(sent) => (sent_answer(sent)),
            }
        }
    };
    layout(
        &view.site,
        TITLE,
        Tab::None,
        &[dashboard_crumb(), Crumb::here(TITLE)],
        &Loading {
            reload,
            ..Loading::default()
        },
        body,
    )
}

fn what_it_is() -> Html {
    html! {
        p {
            "A share belongs to an address of its miner's own wallet, and the blocks the pool finds pay that "
            "miner for it. Here you give shares to another address, for example to somebody who buys them or "
            "to a new wallet of your own. From then on the blocks pay that address."
        }
        p {
            "This node writes one line of text that says what happens, and your wallet signs it. Your key "
            "stays in the wallet and no coins move. Any wallet that signs messages can do it, for example "
            "Electron Cash."
        }
        p.form-note {
            "A gift cannot be taken back, and this page does not collect a payment for it. To sell shares to "
            "somebody you do not trust, use the " a href=(TRADE_GUIDE) { "trade contract" } "."
        }
    }
}

/// The form that asks whose shares to list.
fn whose(view: &GiveView) -> Html {
    let is_first = matches!(view.step, Step::Ask);
    html! {
        form.transaction-form method="get" action=(PAGE) {
            label for="give-from" { "Address that owns the shares" }
            input #give-from type="text" name="from" required autocomplete="off"
                autocapitalize="off" spellcheck="false"
                placeholder={ (share_prefix(&view.site.badge)) "qq... or " (payout_prefix(&view.site.badge)) "qq..." }
                value=(view.from);
            button.btn-primary[is_first].outline[!is_first] type="submit" { "Show its shares" }
        }
    }
}

/// Where the shares of `owner` are listed.
pub(super) fn give_href(owner: &str) -> String {
    format!("{PAGE}?from={}", url_component(owner))
}

/// Where the shares of `owner` are listed from the height `newest` down.
fn list_href(owner: &str, newest: u32) -> String {
    format!("{}&newest={newest}", give_href(owner))
}

fn choose(view: &GiveView, choice: &Choice) -> Html {
    let can_give = choice.version_without_lines.is_none() && !choice.shares.is_empty();
    html! {
        @if let Some(version) = choice.version_without_lines { (not_yet(version)) }
        @if choice.shares.is_empty() {
            p.empty-state {
                "This address has no share to give away. It has " (count_of(choice.total as u64, "share"))
                " in all, and one can move " (DEEP_ENOUGH) "."
            }
        } @else if can_give {
            //* Or Firefox ticks the same rows again after a reload, and by then
            //* they may be other shares.
            form.transaction-form method="post" action=(PAGE) autocomplete="off" {
                input type="hidden" name="from" value=(view.from);
                input type="hidden" name="newest" value=(choice.newest);
                (shares_table(view, choice, true))
                label for="give-to" { "Address that gets them" }
                input #give-to type="text" name="to" required autocomplete="off"
                    autocapitalize="off" spellcheck="false"
                    placeholder={ (share_prefix(&view.site.badge)) "qq... or " (payout_prefix(&view.site.badge)) "qq..." }
                    value=(choice.to);
                p.form-note {
                    "The blocks pay this address in Bitcoin Cash from then on, so it has to be a receiving "
                    "address of the other wallet. The share chain address made from one will do too."
                }
                button.btn-primary type="submit" { "Write the line to sign" }
            }
        } @else {
            div.transaction-form { (shares_table(view, choice, false)) }
        }
        @if let Some(older) = choice.older {
            nav.more-row aria-label="Pages" {
                a.outline.more-btn role="button" href=(list_href(&view.from, older)) rel="next" { "Older shares" }
            }
        }
    }
}

/// Why nothing can be given away on a share chain at `version`.
fn not_yet(version: u32) -> Html {
    verdict(
        "wait",
        "Not yet.",
        html! {
            "The share chain takes signed lines from share version 4 on, and it is at version " (version)
            ". It moves on by itself about three days after nearly all of the pool's work comes from nodes "
            "that are up to date. Until then this page only shows the shares."
        },
    )
}

/// The shares of one page, with a box to tick if they can be given away.
fn shares_table(view: &GiveView, choice: &Choice, has_boxes: bool) -> Html {
    let here = list_href(&view.from, choice.newest);
    html! {
        p.form-note {
            "This address has " (count_of(choice.total as u64, "share")) " in all. The newest are not listed: "
            "one can move " (DEEP_ENOUGH) "."
            @if has_boxes {
                " One line gives away up to " (SHARES_A_PAGE) " shares of this page. "
                a href={ (here) "&all=1" } { "Tick all" } " · " a href=(here) { "Untick all" }
            }
        }
        div.table-x {
            table.table.shares-to-give {
                thead {
                    tr {
                        @if has_boxes { th { "Give" } }
                        th { "Height" } th { "Paid now" } th { "Can move for" } th { "Difficulty" } th { "Share" }
                    }
                }
                tbody { @for share in &choice.shares { (share_row(share, choice, has_boxes)) } }
            }
        }
        p.form-note {
            "Paid now says whether a block found now pays for the share. One that is too old for that earns "
            "nothing, unless the difficulty of Bitcoin Cash rises and the blocks reach back to it."
        }
    }
}

fn share_row(share: &ShareOutput, choice: &Choice, has_boxes: bool) -> Html {
    let obstacle = share.height_to_move(choice.next_height).err();
    let height = share
        .coinbase_root_height
        .map_or_else(|| "—".to_string(), |height| height.to_string());
    let right = share.payout_right.as_ref();
    html! {
        tr {
            @if has_boxes {
                td {
                    @if obstacle.is_none() {
                        input type="checkbox" name="share" value=(share.outpoint)
                            aria-label={ "The share at height " (height) }
                            checked[choice.ticked.contains(&share.outpoint)];
                    }
                }
            }
            td { (height) }
            td { @if right.is_some_and(|right| right.paid_by_window) { "yes" } @else { "no" } }
            td {
                @if let Some(obstacle) = obstacle { (obstacle) }
                @else if let Some(last) = share.last_spendable_height { (time_left(last, choice.next_height)) }
            }
            td.mono { @if let Some(right) = right { (difficulty_of(&right.share_work)) } }
            td { @if let Some(right) = right { (share_link(&right.share_hash)) } }
        }
    }
}

/// The difficulty of a share with this `work`, a decimal number of hashes.
fn difficulty_of(work: &str) -> String {
    work.parse::<f64>().map_or_else(
        |_| "—".to_string(),
        |work| fmt_difficulty(work / HASHES_AT_DIFFICULTY_1),
    )
}

/// How long it takes until the share at the height `last` is found, when the
/// next one is at `next_height`.
fn time_left(last: u32, next_height: u32) -> String {
    let shares = u64::from(last.saturating_sub(next_height)) + 1;
    fmt_duration(shares * u64::from(ideal_block_time()))
}

fn sign(view: &GiveView, signing: &Signing) -> Html {
    let heights: Vec<String> = signing.heights.iter().map(u32::to_string).collect();
    html! {
        form.transaction-form method="post" action=(PAGE) {
            input type="hidden" name="from" value=(view.from);
            input type="hidden" name="to" value=(signing.to);
            @if let Some(newest) = signing.newest { input type="hidden" name="newest" value=(newest); }
            @for share in &signing.shares { input type="hidden" name="share" value=(share); }
            p { strong { "1. Sign this line in your wallet" } }
            p.line-to-sign.mono { (signing.line) }
            p { "Sign it with this address: " code { (signing.sign_with) } }
            p {
                "In Electron Cash that is \"Sign/Verify Message\" in the \"Tools\" menu: paste the line and the "
                "address, then press \"Sign\"."
            }
            p {
                "Read the line in the wallet first, down to its end: a wallet may show a long line only in part. "
                "It has to name what you ticked, height " (heights.join(", ")) ", and give "
                (count_of(signing.heights.len() as u64, "share")) " to this address: " code { (signing.to) }
            }
            p { "A wallet writes that address like this: " code { (signing.to_in_a_wallet) } }
            p { strong { "2. Paste the signature" } }
            label for="give-signature" { "What the wallet shows after it signed" }
            input #give-signature type="text" name="signature" required autocomplete="off"
                autocapitalize="off" spellcheck="false" value=(signing.signature);
            button.btn-primary type="submit" { "Give them away" }
            p.form-note {
                "It costs nothing and cannot be taken back. "
                a href=(give_href(&view.from)) { "Choose again" }
            }
        }
    }
}

fn sent_answer(sent: &Sent) -> Html {
    match sent {
        Sent::Waits(_) => verdict(
            "wait",
            "Signed and sent.",
            html! {
                "It waits for the next share. The pool finds one about every " (ideal_block_time())
                " seconds, and this page looks again by itself."
            },
        ),
        Sent::Unknown => verdict(
            "wait",
            "This node does not know it.",
            html! {
                "It was not sent here, or this node dropped it: after a restart, after three hours without a "
                "share that took it, or because its pool was full. Or one of the shares moved another way first, "
                "and the gift is void. " a href=(PAGE) { "Look at the shares again" } " to see which are still "
                "there. As long as all of them are, another node can still carry the gift out. To call it off, "
                "give one of them to another address of your own."
            },
        ),
        Sent::Carried {
            share,
            height,
            shares_above,
            moved,
        } => verdict(
            "good",
            "Done.",
            html! {
                @if let Some((count, receiver)) = moved {
                    "It moved " (count_of(*count as u64, "share")) " to " code { (receiver) } br;
                    a href=(give_href(receiver)) { "The list of that address" } " shows which shares blocks pay for."
                    br;
                }
                "It is in " a href=(share_href(share)) { "share " (height) } ", with "
                (count_of(u64::from(*shares_above), "share")) " on top of it. "
                @if *shares_above < SHARES_TO_COUNT_ON {
                    "Count on it once there are " (SHARES_TO_COUNT_ON) ", after about 17 minutes: until then the "
                    "share chain can still take another way."
                }
            },
        ),
    }
}

#[cfg(test)]
pub(crate) mod tests;
