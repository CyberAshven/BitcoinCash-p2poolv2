// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The markup of the node's status ([`crate::api::node_status`]): a row of
//! tiles on top of the overview, with a sentence for each one that needs
//! somebody, and the page that stands in for every other while the node is
//! starting.

use super::{Site, Tab, fmt_clock, fmt_duration, layout};
use crate::api::dashboard::reload::{Loading, Reload};
use crate::api::node_status::{Check, Level, NodeStatus, StartStage};
use maud::{Html, html};

/// The status dot's class and what it says to who cannot see its colour.
fn dot(level: Level) -> (&'static str, &'static str) {
    match level {
        Level::Good => ("ok", "in order"),
        Level::Notice => ("warn", "worth a look"),
        Level::Urgent => ("err", "out of order"),
    }
}

fn tile(check: &Check) -> Html {
    let finding = &check.finding;
    let (class, meaning) = dot(finding.level);
    html! {
        div.stat-item {
            div.k {
                span class=(format!("status-dot {class}")) role="img" aria-label=(meaning) title=(meaning) {}
                (check.label)
            }
            div.v { (finding.value) }
            @if !finding.detail.is_empty() { div.d { (finding.detail) } }
            @if let Some(progress) = finding.progress {
                progress max="1" value=(format!("{progress:.3}")) aria-label=(check.label) {}
            }
        }
    }
}

/// What a check that is not good has to say, if anything.
fn advice(check: &Check) -> Html {
    let is_urgent = check.finding.level == Level::Urgent;
    html! {
        @if let Some(message) = &check.finding.message {
            p.verdict.bad[is_urgent].wait[!is_urgent] role=(if is_urgent { "alert" } else { "status" }) {
                strong { (check.label) ": " } (message)
            }
        }
    }
}

fn checks(status: &NodeStatus) -> Html {
    html! {
        div.stat-list { @for check in &status.checks { (tile(check)) } }
        @for check in &status.checks { (advice(check)) }
    }
}

/// The note of the panel's heading. Its time says how old the page is, where a
/// browser keeps showing one that the node no longer answers for.
fn about(status: &NodeStatus) -> Html {
    html! {
        span.panel-note {
            "P2Pool " (status.version) ", up " (fmt_duration(status.uptime_secs))
            " \u{b7} as of " (fmt_clock(status.as_of))
        }
    }
}

/// The overview's panel: on top while a check is not good, else below the chart.
pub(crate) fn panel(status: &NodeStatus) -> Html {
    html! {
        div.panel.node-status {
            h2 { "Node status " (about(status)) }
            (checks(status))
        }
    }
}

/// The page a node answers every page's address with while it is starting.
/// `look_again` asks for the same address, so the page that was asked for
/// opens by itself once the node is up.
pub(crate) fn starting(site: &Site, status: &NodeStatus, look_again: Reload) -> Html {
    let doing = match status.stage.stage {
        StartStage::OpeningStore => "It is opening its store and checking the share chain in it.",
        StartStage::WaitingForBitcoinNode => {
            "It waits for the node below to answer and to have the whole chain, and then goes on by \
             itself. The first sync of a new node takes hours, or days on a slow disk."
        }
        StartStage::StartingServices | StartStage::Running => {
            "It is reading the newest block headers from the node below, which takes a minute or more \
             on the first start, and then connects to its peers."
        }
    };
    let body = html! {
        div.panel.node-status {
            h2 { "This node is starting " (about(status)) }
            p.panel-lead { (doing) }
            (checks(status))
            p.hint { "This page looks again every " (look_again.seconds()) " seconds." }
        }
    };
    layout(
        site,
        "Starting",
        Tab::None,
        &[],
        &Loading {
            reload: Some(look_again),
            ..Loading::default()
        },
        body,
    )
}

#[cfg(test)]
mod tests;
