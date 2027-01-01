// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! "Get a transaction mined" as a visitor of a public node sees it: a form
//! without a login, and what sending takes for each kind of sender
//! (`docs/out-of-band/design.md`, "Which way in"). Whoever mines comes first:
//! for them it is free.

use super::{
    Filled, GUIDE, TransactionView, answer, commit_script, fmt_count, fmt_sats, ids,
    lines_that_move_shares, paste_box, question, sentence, stat, verdict, warning,
};
use crate::api::dashboard::out_of_band::visit::Terms;
use crate::api::dashboard::out_of_band::{FORM, Outcome, PAGE, Unpaid, commit_at};
use maud::{Html, html};
use p2poolv2_lib::out_of_band::bar::Route;
use p2poolv2_lib::out_of_band::notes::book::OWN_NOTE_BLOCKS;
use p2poolv2_lib::out_of_band::payload::Payload;
use p2poolv2_lib::out_of_band::voucher;
use std::time::Duration;

/// The sizes the list of least fees shows, in bytes.
const SIZES: [u64; 4] = [1_000, 10_000, 100_000, 1_000_000];

/// What a check takes longer in the examples of what that costs.
const SLOWER: Duration = Duration::from_millis(10);

/// The form, what came of the last one sent, and what sending takes. This
/// node cannot say that without `terms`.
pub(super) fn form(view: &TransactionView, terms: Option<&Terms>) -> Html {
    let Filled {
        transactions,
        voucher,
        ..
    } = &view.filled;
    let unpaid = match &view.outcome {
        Some(Outcome::Unpaid(unpaid)) => Some(&unpaid.payload),
        _ => None,
    };
    html! {
        form.transaction-form method="post" action=(PAGE) {
            (paste_box(transactions, view.max_inputs))
            @if let Some((signature, until)) = voucher {
                input type="hidden" name="signature" value=(signature);
                input type="hidden" name="until" value=(until);
            }
            button.btn-primary[unpaid.is_none()].outline[unpaid.is_some()] type="submit" { "Send it" }
            @if let Some(outcome) = &view.outcome { (answer(view, outcome)) }
            @if let Some(terms) = terms {
                (ways(terms, unpaid))
            } @else {
                p.form-note { "This node is busy. Open this page again in a moment to see what sending takes." }
            }
            @if view.site.auth {
                p.form-note { "Is this node yours? " a href=(FORM) { "Sign in" } }
            }
        }
    }
}

/// Why this node did not look at what a visitor sent.
pub(super) fn unpaid_answer(unpaid: &Unpaid) -> Html {
    let reason = sentence(&unpaid.reason);
    let verdict = if unpaid.is_signed {
        verdict(
            "bad",
            "The signature does not count.",
            html! { (reason) " Sign the line below, or send it another way." },
        )
    } else {
        verdict(
            "wait",
            "It is not sent yet.",
            html! { "Something has to answer for it first: choose below what does. " (reason) },
        )
    };
    html! {
        (verdict)
        (ids(unpaid.payload.txids()))
    }
}

/// What sending takes, for each kind of sender: for `unpaid`, once a visitor
/// sent that with nothing behind it.
fn ways(terms: &Terms, unpaid: Option<&Payload>) -> Html {
    html! {
        @if let Some(payload) = unpaid { (least_fee(terms, payload)) }
        p { strong { "What sending takes" } }
        (mining(terms, unpaid))
        (paying(terms, unpaid.is_some()))
        (envelope(terms, unpaid))
        (own_node())
        @if unpaid.is_none() { (least_fees(terms)) }
    }
}

/// Why this node's key announces nothing for a visitor now, if it has no `room`
/// for one or does not know yet.
fn if_closed(terms: &Terms, room: u64) -> Html {
    html! {
        @if !terms.work_counted {
            p { (warning("Not right now: this node still counts the shares of the last week. Try again in a few minutes.")) }
        } @else if room == 0 {
            p { (warning("Not right now: this node announces as much for others as its relayer key may. Try again later.")) }
        }
    }
}

/// The way in for someone who mines: a signature.
fn mining(terms: &Terms, unpaid: Option<&Payload>) -> Html {
    let Some(relaying) = terms.relaying.as_ref().filter(|relaying| relaying.swaps) else {
        return html! {
            details {
                summary { "You mine in this pool: free on another node" }
                p {
                    "This node announces nothing for other miners. Open this page on another public node of "
                    "the pool, or on a P2Pool node of your own."
                }
            }
        };
    };
    html! {
        details open[unpaid.is_some()] {
            summary { "You mine in this pool: free" }
            (if_closed(terms, relaying.room))
            @if let Some(payload) = unpaid {
                (signing(terms, payload))
            } @else {
                p {
                    "Send it from here first. This node then shows a line to sign in your wallet, and your "
                    "shares answer for the transaction. A small miner is enough, on this node or any other of "
                    "the pool: a Bitaxe finds a share in about a day, and each counts from about 17 minutes "
                    "after it was found, for a week."
                }
            }
        }
    }
}

/// The line that vouches for `payload`, and the field for its signature.
fn signing(terms: &Terms, payload: &Payload) -> Html {
    let until = commit_at(payload, terms.next_height).expiry;
    let line = voucher::text(terms.network, terms.genesis, &payload.id(), until);
    html! {
        p {
            "1. Sign this line in your wallet with the address your shares belong to: the one after "
            code { "p2p=" } " in the settings of your miner. Your wallet shows it with "
            code { (terms.network.cashaddr_prefix()) ":" } " in front and another ending. Electron Cash signs "
            "under \"Tools\", \"Sign/verify message\"."
        }
        p.form-note { span.mono { (line) } }
        p { "2. Paste the signature and send it." }
        label for="signature" { "The signature" }
        input #signature type="text" name="signature" autocomplete="off" autocapitalize="off" spellcheck="false";
        input type="hidden" name="until" value=(until);
        button.btn-primary type="submit" { "Send it with the signature" }
        button.outline type="submit" name="wizard" value="1" { "Sign with WizardConnect" }
        button.outline type="submit" name="walletconnect" value="1" { "Sign with WalletConnect" }
        button.outline type="submit" name="cashconnect" value="1" { "Sign with CashConnect" }
        p.form-note {
            "The signature moves no coins and is good for this transaction only. If the transaction fails its "
            "check, that is one of the misses your shares allow at this node in a week. Without " code { "p2p=" }
            " in your miner, the shares belong to the node it mines on, and only its operator sends for free. "
            (lines_that_move_shares())
        }
    }
}

/// The way in for someone who pays this node. Once `is_known`, the transaction
/// was sent without the payment.
fn paying(terms: &Terms, is_known: bool) -> Html {
    let relaying = terms.relaying.as_ref();
    let price = relaying.and_then(|relaying| {
        let address = relaying.address.as_deref()?;
        Some((relaying.price_sats?, address, relaying.paid_room))
    });
    let Some((sats, address, room)) = price else {
        return html! {};
    };
    html! {
        details {
            summary { "You do not mine: " (fmt_sats(sats)) " to this node" }
            (if_closed(terms, room))
            p {
                @if is_known {
                    "Give it an output of at least " (fmt_sats(sats)) " to this address, sign it again and "
                    "paste the new one above."
                } @else {
                    "Give the transaction an output of at least " (fmt_sats(sats)) " to this address before "
                    "you sign it, and send it from here."
                }
                " This node then announces it with its relayer key. The output comes on top of the fee, "
                "and is paid only if the transaction is mined."
            }
            p.form-note { span.mono { (address) } }
        }
    }
}

/// The way in for someone who neither mines nor pays this node.
fn envelope(terms: &Terms, unpaid: Option<&Payload>) -> Html {
    html! {
        details {
            summary { "You do not mine: an envelope, at about twice the fee" }
            p {
                "An envelope is a small transaction of your own that goes first and names this one. Once a "
                "block has it, send this one from here before the next block comes. It asks nobody, and "
                "works on every node of the pool that takes transactions here."
            }
            @if let Some(payload) = unpaid {
                (commit_script(&commit_at(payload, terms.next_height), terms.bar.least_burn(payload.size())))
                p {
                    "This one must then pay at least "
                    (fmt_sats(terms.bar.least_fee(payload.size(), Duration::ZERO, Route::Envelope)))
                    ", and about " (fmt_sats(slower(terms, payload.size(), Route::Envelope)))
                    " more for every " (SLOWER.as_millis()) " milliseconds its check takes. Give it "
                    "enough before you send the envelope: if you sign it again, it needs a new one."
                }
            } @else {
                p {
                    "It burns at least " (fmt_sats(terms.bar.least_burn(SIZES[0]))) " for every "
                    (fmt_count(SIZES[0])) " bytes of this one, which are gone either way. Send this one from "
                    "here first to see what its envelope says."
                }
            }
        }
    }
}

/// The way in for someone who has a node of the pool.
fn own_node() -> Html {
    html! {
        details {
            summary { "You run a P2Pool node: send it from there" }
            p {
                "Open this page on your own node and sign the line it shows in the wallet that owns your "
                "shares, as above. The node never holds your key. Another miner can announce it for you, so "
                "that the pool does not learn who sent it. " a href=(GUIDE) { "The guide" } " says how."
            }
        }
    }
}

/// What `payload` must pay, as far as that is known before its check.
fn least_fee(terms: &Terms, payload: &Payload) -> Html {
    let size = payload.size();
    html! {
        div.stat-list {
            (stat("It must pay at least", html! { (fmt_sats(terms.bar.least_fee(size, Duration::ZERO, Route::Note))) }))
            (stat("Size", html! { (fmt_count(size)) " bytes" }))
        }
        p.form-note {
            "Its check adds about " (fmt_sats(slower(terms, size, Route::Note))) " for every "
            (SLOWER.as_millis()) " milliseconds it takes, so give it a little on top."
        }
    }
}

/// What a transaction must pay by its size, for someone who builds one.
fn least_fees(terms: &Terms) -> Html {
    html! {
        details {
            summary { "What fee it needs" }
            div.table-x {
                table.table {
                    thead { tr { th { "Size" } th { "At least" } } }
                    tbody {
                        @for size in SIZES {
                            tr {
                                td { (fmt_count(size)) " bytes" }
                                td { (fmt_sats(terms.bar.least_fee(size, Duration::ZERO, Route::Note))) }
                            }
                        }
                    }
                }
            }
            p {
                "Its check adds about " (fmt_sats(slower(terms, SIZES[0], Route::Note))) " for every "
                (SLOWER.as_millis()) " milliseconds it takes. If yours pays too little, this node says how much "
                "it must pay."
            }
        }
    }
}

/// How much more a transaction of `size` bytes that comes by `route` must pay
/// when its check takes [`SLOWER`] longer.
fn slower(terms: &Terms, size: u64, route: Route) -> u64 {
    let least = |check_time| terms.bar.least_fee(size, check_time, route);
    least(SLOWER) - least(Duration::ZERO)
}

/// What visitors ask beside what everyone does.
pub(super) fn questions() -> Html {
    html! {
        (question("Why does something have to answer for it?", html! {
            "Because a stranger could keep this node busy: each check takes its time, and a transaction that "
            "fails pays for nothing. Shares, a payment to this node and an envelope all cost something."
        }))
        (question("Who sees it before it is mined?", html! {
            "Every node of the pool, and anyone can run one. They do not learn who sent it. This node does: it "
            "sees the address you connect from, and the one you sign with. If that matters, use Tor, or a "
            "P2Pool node of your own."
        }))
        (question("How do I see that it is mined?", html! {
            "Your wallet and any block explorer show it once it is, and this page lists the newest under "
            "\"Mined by the pool\". Once it is sent, \"Look again\" says how it stands. Keep that link: this node "
            "answers it for about " (OWN_NOTE_BLOCKS) " blocks."
        }))
        (question("I send these often. What is the best way?", html! {
            "Mine. A Bitaxe or another small miner in this pool makes sending free. With a P2Pool node of your "
            "own you sign the same line in your wallet there, with no key on the node, and can send in "
            "private. " a href=(GUIDE) { "The numbers" } "."
        }))
    }
}

#[cfg(test)]
pub(crate) mod tests;
