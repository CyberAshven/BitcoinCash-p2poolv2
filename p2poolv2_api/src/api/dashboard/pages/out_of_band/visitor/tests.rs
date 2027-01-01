// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::super::super::tests::site;
use super::super::tests::{NAMES_WHAT_MOVES_SHARES, extra_fees};
use super::super::{ExtraFees, Reader, transaction};
use super::*;
use bitcoin::hashes::Hash;
use p2poolv2_lib::config::BitcoinCashNetwork;
use p2poolv2_lib::out_of_band::bar::{BarSettings, PoolBar};
use p2poolv2_lib::out_of_band::envelope::{EnvelopeSettings, Note};
use p2poolv2_lib::out_of_band::notes::{RelayingStatus, Submitted};
use p2poolv2_lib::out_of_band::service::{Accepted, Placed, Refused};

/// The height of the next block, and where a line signed before it ends.
const NEXT: u32 = 960_005;
const UNTIL: u32 = 960_995;

/// What a node asks that announces for whoever mines, and for 20,000 satoshis
/// for anyone else.
fn terms() -> Terms {
    Terms {
        network: BitcoinCashNetwork::Chipnet,
        genesis: bitcoin::BlockHash::all_zeros(),
        next_height: NEXT,
        bar: PoolBar {
            bar: BarSettings::default(),
            envelope: EnvelopeSettings::default(),
            reward: 312_500_000,
            interval: Duration::from_secs(600),
        },
        has_peers: true,
        work_counted: true,
        relaying: Some(RelayingStatus {
            swaps: true,
            price_sats: Some(20_000),
            address: Some("bchtest:qown".to_string()),
            room: 9,
            paid_room: 4,
            under_way: 0,
            lost: 0,
            paid_mined: 0,
            income_sats: 0,
        }),
    }
}

/// [`terms`], once `change` was made to what the node announces for others.
fn terms_with(change: impl FnOnce(&mut RelayingStatus)) -> Terms {
    let mut terms = terms();
    change(terms.relaying.as_mut().unwrap());
    terms
}

/// A transaction of 85 bytes.
fn payload() -> Payload {
    let spent = "01".repeat(32);
    let script = "51".repeat(25);
    let transaction =
        format!("0200000001{spent}0000000000ffffffff01e80300000000000019{script}00000000");
    Payload::from_joined(&hex::decode(transaction).unwrap()).unwrap()
}

/// What came of [`payload`] with nothing behind it.
fn unpaid(is_signed: bool) -> Outcome {
    Outcome::Unpaid(Unpaid {
        payload: payload(),
        is_signed,
        reason: "no envelope in the newest block names it and burns enough".to_string(),
    })
}

/// What came of [`payload`] while this node had no time for it.
fn waits() -> Outcome {
    Outcome::Waits {
        id: payload().id(),
        reason: None,
    }
}

/// The link to what became of [`payload`].
fn look_again_link() -> String {
    let id = payload().id();
    format!(r##"<a href="/dashboard/transaction?id={id}#answer">Look again</a>"##)
}

/// What came of [`payload`] once this node announced it.
fn sent() -> Outcome {
    Outcome::Sent {
        way: None,
        submitted: Submitted {
            accepted: Accepted {
                id: payload().id(),
                txids: payload().txids().to_vec(),
                size: payload().size(),
                fee: 400_000,
                bar: 370_000,
                pool_bar: 370_000,
                check_ms: 1,
                placed: Placed::Held,
            },
            not_announced: None,
        },
    }
}

/// What a visitor reads after `outcome` on a node with `terms`.
fn view(terms: Option<Terms>, outcome: Option<Outcome>) -> TransactionView {
    TransactionView {
        site: site(),
        pool_block_every: Some(11_400.0),
        extra_fees: Some(ExtraFees {
            service: None,
            notes: None,
            ..extra_fees()
        }),
        max_inputs: 500,
        network: Some(BitcoinCashNetwork::Chipnet),
        genesis: Some(bitcoin::BlockHash::all_zeros()),
        reader: Reader::Visitor(terms.map(Box::new)),
        filled: Filled {
            transactions: "0200".to_string(),
            voucher: None,
            ..Filled::default()
        },
        outcome,
    }
}

fn page(terms: Terms, outcome: Option<Outcome>) -> String {
    transaction(&view(Some(terms), outcome)).into_string()
}

/// The page in each state that draws something of its own for a visitor.
pub(crate) fn visitors_pages() -> Vec<String> {
    vec![
        page(terms(), None),
        page(terms_with(|relaying| relaying.room = 0), None),
        page(terms_with(|relaying| relaying.swaps = false), None),
        page(terms(), Some(unpaid(false))),
        page(terms(), Some(unpaid(true))),
        page(terms(), Some(sent())),
        page(terms(), Some(waits())),
        page(terms(), Some(Outcome::Unknown)),
        transaction(&view(None, None)).into_string(),
    ]
}

#[test]
fn whoever_mines_reads_their_way_first() {
    let page = page(terms(), None);
    let ways: Vec<&str> = page
        .split("<summary>")
        .skip(1)
        .filter_map(|rest| rest.split("</summary>").next())
        .take(5)
        .collect();
    let expected = [
        "You mine in this pool: free",
        "You do not mine: 20,000 sats to this node",
        "You do not mine: an envelope, at about twice the fee",
        "You run a P2Pool node: send it from there",
        "What fee it needs",
    ];
    assert_eq!(ways, expected);
}

#[test]
fn a_visitor_sends_without_a_login() {
    let page = page(terms(), None);
    assert!(page.contains(
        r##"<form class="transaction-form" method="post" action="/dashboard/transaction#answer">"##
    ));
    assert!(page.contains("<textarea"));
    assert!(!page.contains(r#"name="way""#));
}

#[test]
fn the_operator_can_sign_in_from_the_visitors_page() {
    let page = page(terms(), None);
    assert!(page.contains(r#"<a href="/dashboard/transaction/send">Sign in</a>"#));
}

#[test]
fn a_node_without_a_login_has_nothing_to_sign_in_to() {
    let mut view = view(Some(terms()), None);
    view.site.auth = false;
    let page = transaction(&view).into_string();
    assert!(!page.contains("/dashboard/transaction/send"));
}

#[test]
fn what_nothing_answers_for_gets_a_line_to_sign() {
    let page = page(terms(), Some(unpaid(false)));
    let line = voucher::text(
        BitcoinCashNetwork::Chipnet,
        bitcoin::BlockHash::all_zeros(),
        &payload().id(),
        UNTIL,
    );
    assert!(page.contains("It is not sent yet."));
    assert!(page.contains(&line));
    assert!(page.contains(r#"name="signature""#));
    assert!(page.contains(r#"<input type="hidden" name="until" value="960995">"#));
    assert!(page.contains("<code>bchtest:</code>"));
}

/// A public node may be anybody's, so its visitors read it before they sign.
#[test]
fn a_visitor_reads_which_lines_move_shares() {
    let page = page(terms(), Some(unpaid(false)));
    assert!(page.contains(NAMES_WHAT_MOVES_SHARES));
}

#[test]
fn nobody_is_asked_to_sign_before_the_transaction_is_known() {
    let page = page(terms(), None);
    assert!(!page.contains(r#"name="signature""#));
    assert!(!page.contains("vouch for"));
}

#[test]
fn a_signature_that_does_not_count_says_why() {
    let page = page(terms(), Some(unpaid(true)));
    assert!(page.contains("The signature does not count."));
    assert!(page.contains("No envelope in the newest block names it and burns enough."));
    // A new one is asked for, and the old one is gone.
    assert!(page.contains(r#"name="signature" autocomplete"#));
}

#[test]
fn a_known_transaction_reads_its_own_least_fee() {
    let page = page(terms(), Some(unpaid(false)));
    let least = terms()
        .bar
        .least_fee(payload().size(), Duration::ZERO, Route::Note);
    assert!(page.contains("It must pay at least"));
    assert!(page.contains(&fmt_sats(least)));
    assert!(page.contains("85 bytes"));
    assert!(!page.contains("What fee it needs"));
}

#[test]
fn a_known_transaction_reads_what_its_envelope_says() {
    let page = page(terms(), Some(unpaid(false)));
    let commit = Note {
        id: payload().id(),
        size: 85,
        expiry: UNTIL,
    };
    assert!(page.contains(&hex::encode(commit.script())));
    let burn = terms().bar.least_burn(85);
    assert!(page.contains(&format!("holds at least {}", fmt_sats(burn))));
}

/// How long its check takes shows only once the envelope is paid for, and what
/// it pays cannot be raised then.
#[test]
fn a_known_transaction_reads_what_a_slow_check_costs_in_an_envelope() {
    let page = page(terms(), Some(unpaid(false)));
    let least = |millis| {
        let check_time = Duration::from_millis(millis);
        terms().bar.least_fee(85, check_time, Route::Envelope)
    };
    let more = fmt_sats(least(10) - least(0));
    assert!(page.contains(&format!("and about {more} more for every 10 milliseconds")));
}

#[test]
fn a_known_transaction_that_does_not_pay_is_signed_again() {
    let page = page(terms(), Some(unpaid(false)));
    assert!(page.contains("to this address, sign it again and paste the new one above."));
}

#[test]
fn a_node_that_announces_nothing_for_others_offers_envelopes() {
    let page = page(
        Terms {
            relaying: None,
            ..terms()
        },
        None,
    );
    assert!(page.contains("an envelope, at about twice the fee"));
    assert!(page.contains("You mine in this pool: free on another node</summary>"));
    assert!(!page.contains("to this node</summary>"));
}

#[test]
fn a_node_that_announces_for_no_miner_offers_no_signature() {
    let page = page(
        terms_with(|relaying| relaying.swaps = false),
        Some(unpaid(false)),
    );
    assert!(page.contains("You mine in this pool: free on another node</summary>"));
    assert!(!page.contains(r#"name="signature""#));
    assert!(page.contains("20,000 sats to this node"));
}

#[test]
fn a_node_without_a_price_takes_no_payment() {
    let page = page(
        terms_with(|relaying| {
            relaying.price_sats = None;
            relaying.address = None;
        }),
        None,
    );
    assert!(page.contains("You mine in this pool: free</summary>"));
    assert!(!page.contains("to this node</summary>"));
}

#[test]
fn a_node_with_room_for_one_more_miner_is_open() {
    let page = page(terms_with(|relaying| relaying.room = 1), None);
    assert!(!page.contains("Not right now"));
}

#[test]
fn a_node_without_room_for_a_miner_says_so() {
    let page = page(terms_with(|relaying| relaying.room = 0), None);
    assert_eq!(page.matches("Not right now").count(), 1);
}

#[test]
fn a_node_with_room_for_one_more_payment_is_open() {
    let page = page(terms_with(|relaying| relaying.paid_room = 1), None);
    assert!(!page.contains("Not right now"));
}

#[test]
fn a_node_without_room_for_a_payment_says_so() {
    let page = page(terms_with(|relaying| relaying.paid_room = 0), None);
    assert_eq!(page.matches("Not right now").count(), 1);
}

#[test]
fn a_node_that_still_counts_the_week_is_closed_to_who_mines_and_who_pays() {
    let terms = Terms {
        work_counted: false,
        ..terms_with(|relaying| {
            relaying.room = 0;
            relaying.paid_room = 0;
        })
    };
    let page = page(terms, None);
    let counting = "Not right now: this node still counts the shares of the last week.";
    assert_eq!(page.matches(counting).count(), 2);
    assert_eq!(page.matches("Not right now").count(), 2);
}

#[test]
fn a_busy_node_takes_transactions_and_says_no_terms() {
    let page = transaction(&view(None, None)).into_string();
    assert!(page.contains("<textarea"));
    assert!(page.contains("This node is busy."));
    assert!(!page.contains("You mine in this pool"));
}

#[test]
fn what_waits_for_its_turn_is_sent_again_with_its_signature() {
    let mut view = view(Some(terms()), Some(waits()));
    view.filled.voucher = Some(("SGVsbG8=".to_string(), 960_900));
    let page = transaction(&view).into_string();
    assert!(page.contains("It waits for its turn."));
    assert!(page.contains(&look_again_link()));
    assert!(page.contains(r#"<input type="hidden" name="signature" value="SGVsbG8=">"#));
    assert!(page.contains(r#"<input type="hidden" name="until" value="960900">"#));
}

#[test]
fn a_signature_stays_text() {
    let mut view = view(Some(terms()), Some(waits()));
    view.filled.voucher = Some((r#""><b>"#.to_string(), 960_900));
    let page = transaction(&view).into_string();
    assert!(page.contains(r#"value="&quot;&gt;&lt;b&gt;""#));
}

#[test]
fn what_this_node_announced_is_with_the_pool() {
    let page = page(terms(), Some(sent()));
    assert!(page.contains("The pool has it."));
    assert!(page.contains(&look_again_link()));
}

#[test]
fn what_a_node_without_a_peer_announced_waits_for_one() {
    let page = page(
        Terms {
            has_peers: false,
            ..terms()
        },
        Some(sent()),
    );
    assert!(page.contains("Only this node has it for now."));
}

#[test]
fn what_an_envelope_does_not_answer_for_twice_says_so() {
    let refused = Refused::Envelope("an envelope buys one look".to_string());
    let page = page(terms(), Some(Outcome::Refused(refused)));
    assert!(page.contains("Its envelope does not count."));
    assert!(page.contains("An envelope buys one look."));
}

#[test]
fn a_visitor_reads_nothing_of_what_waits_here() {
    let page = page(terms(), None);
    assert!(page.contains("Extra fees the pool earned"));
    assert!(!page.contains("Waiting for a block"));
    assert!(!page.contains("Sent through other miners"));
    assert!(!page.contains("Your mining key"));
}
