// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What somebody who is new to the pool asks, answered on the Help page of a
//! Bitcoin Cash node. The rules behind the answers are in
//! `docs/small-miners.md`, and the numbers are the rules' own constants.

use super::out_of_band::question;
use super::{SHARE_OWNER_ID, Site};
use maud::{Html, html};
use p2poolv2_lib::accounting::payout::sharechain_pplns::pplns_window::{
    BCH_COINBASE_MATURITY, BCH_PPLNS_WINDOW_BLOCKS, PPLNS_WINDOW_SHARES,
};
use p2poolv2_lib::sim_overrides::ideal_block_time;

pub(super) fn section(site: &Site) -> Html {
    let share_secs = ideal_block_time() as usize;
    let minutes_until_paid = (BCH_COINBASE_MATURITY * share_secs).div_ceil(60);
    let longest_window_days = PPLNS_WINDOW_SHARES * share_secs / 86_400;
    html! {
        div.help-section.questions #questions {
            h2 { "Questions" }
            (question("What is P2Pool?", html! {
                "A mining pool run by its miners. They run its nodes, all of which keep the same list of who "
                "did how much work, and the blocks the pool finds pay the miners directly. This page comes "
                "from one of those nodes."
            }))
            (question("Is my miner working?", html! {
                "Yes, once " a href="/dashboard/miners" { "Miners" } " lists it with a hashrate, about a "
                "minute after it connects. If it does not connect, check its host, port and key; if the pool "
                "rejects it, its user. All devices behind one Pickaxe are one worker here; Pickaxe's own "
                "screen lists each, and says what is wrong with it. A small miner's first share can take "
                "hours, and until then its part of the next block is 0%."
            }))
            (question("When am I paid, and how much?", html! {
                "When the pool finds a block. The block pays the miners by the work they did lately, small "
                "parts by a draw, see below. Your miner's page shows your part of the next one. New work "
                "starts to count after about " (minutes_until_paid) " minutes, and a payment can be spent "
                "after about 17 hours, like all newly mined coins."
            }))
            (question("What is a share, and what is the window?", html! {
                "A share is a proof of your miner's work: a result that falls short of a block but is rare "
                "enough to count. The shares of all miners form the share chain, about one every "
                (share_secs) " seconds. The window is the part of that chain the next block pays for: the "
                "work of about " (BCH_PPLNS_WINDOW_BLOCKS) " blocks, at most " (longest_window_days) " days."
            }))
            (question("What are uncles and weak shares?", html! {
                "An uncle is a share that came a moment too late for a place in the chain; it counts for nine "
                "tenths. A weak share is a smaller proof that another share carries along, so the work of a "
                "small miner counts much sooner."
            }))
            (question("What is the payout draw?", html! {
                "Spending a tiny payment costs a good part of it. So parts below a miner's payout level go "
                "into a pot with those of the others at the same level, and a draw in the same block pays it "
                "out: in payments of at least that level, or in one when the pot is smaller. Your chance is "
                "as large as your part, so in the long run you get what you earned. Your miner's page shows "
                "your level, and " code { "min-payout" } " in its user changes it."
            }))
            (question("Who holds my money?", html! {
                "Nobody. A block pays the miners itself, in its first transaction, and every node of the pool "
                "checks the amounts. What you rely on this node for is to put your address on your miner's "
                "work. You can check that: every other node of the pool shows the same shares for your address."
                @if site.miner_terms.share_owner.is_some() {
                    " On this node, though, " a href=(format!("#{SHARE_OWNER_ID}")) { "the operator owns the shares" }
                    " and can sell them, and blocks then pay the buyer."
                }
            }))
        }
    }
}
