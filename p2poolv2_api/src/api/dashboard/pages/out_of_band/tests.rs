// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::super::tests::site;
use super::visitor::tests::visitors_pages;
use super::*;
use bitcoin::BlockHash;
use bitcoin::hashes::Hash;
use p2poolv2_lib::out_of_band::envelope::Note;
use p2poolv2_lib::out_of_band::notes::{KeyStatus, RelayingStatus};
use p2poolv2_lib::out_of_band::service::{OutOfBandStatus, Quote};
use p2poolv2_lib::store::mined_payload::{EarnedPayload, MinedPayload};

/// What both pages with a line to sign say of the lines that move shares.
pub(super) const NAMES_WHAT_MOVES_SHARES: &str = "A line that says <code>give</code>, \
    <code>lock</code>, <code>claim</code> or <code>take back</code> there can move your shares";

/// A share key that may announce.
fn key() -> KeyStatus {
    KeyStatus {
        key_hash: "11".repeat(20),
        worth: 9,
        lost: 0,
        allowance_left: 18,
        paused_seconds: None,
    }
}

/// What the notes report of a node with this share `key`.
fn notes_of(key: KeyStatus) -> NotesStatus {
    NotesStatus {
        work_counted: true,
        relayer_key: Some(key),
        ..NotesStatus::default()
    }
}

/// What the overview and "Get a transaction mined" show of a node that sent
/// one transaction in each way a sender can tell apart.
pub(crate) fn extra_fees() -> ExtraFees {
    let errand = |state: ErrandState| ErrandStatus {
        id: Txid::all_zeros(),
        size: 12_345,
        fee: (state != ErrandState::Quoting).then_some(25_000),
        state,
        told: Vec::new(),
    };
    let relayer = |price_sats: Option<u64>| RelayerStatus {
        key_hash: "22".repeat(20),
        worth: 9,
        swaps: price_sats.is_none(),
        price_sats,
        address: price_sats.map(|_| "bchtest:qrelayer".to_string()),
        price: None,
    };
    let mined = MinedPayload {
        id: Txid::all_zeros(),
        fee: 1_250_000,
        size: 400_000,
        taken_at: 960_000,
        mined_at: 960_004,
        block: BlockHash::all_zeros(),
    };
    ExtraFees {
        income: PoolIncome {
            payloads: 1,
            fees: 1_250_000,
            latest: vec![EarnedPayload {
                mined,
                pool_blocks: 1,
            }],
        },
        service: Some(OutOfBandStatus {
            held: 2,
            largest_fee: 30_000,
            ..OutOfBandStatus::default()
        }),
        notes: Some(NotesStatus {
            peers: 4,
            next_height: 960_005,
            relayers: vec![relayer(None), relayer(Some(20_000))],
            sent_through_relayers: vec![
                errand(ErrandState::Quoting),
                errand(ErrandState::Waiting),
                errand(ErrandState::Asked {
                    relayer: "22".repeat(20),
                }),
                errand(ErrandState::Announced { expiry: 960_990 }),
                errand(ErrandState::Stopped {
                    reason: "a coin it spends is spent".to_string(),
                }),
            ],
            relaying: Some(RelayingStatus {
                swaps: true,
                price_sats: Some(20_000),
                address: Some("bchtest:qown".to_string()),
                room: 9,
                paid_room: 4,
                under_way: 0,
                lost: 0,
                paid_mined: 1,
                income_sats: 20_000,
            }),
            ..notes_of(key())
        }),
    }
}

/// A transaction of 12,345 bytes that has to pay 15,200 satoshis and pays
/// `fee`.
fn checked(fee: u64) -> Outcome {
    Outcome::Checked(Checked {
        quote: Quote {
            id: Txid::all_zeros(),
            txids: vec![Txid::all_zeros()],
            size: 12_345,
            fee,
            check_ms: 14,
            bar: 15_200,
            envelope_bar: 30_400,
            envelope_burn: 12_345,
        },
        commit: Some(Note {
            id: Txid::all_zeros(),
            size: 12_345,
            expiry: 960_995,
        }),
        pays_a_miner: false,
    })
}

/// What the service says of a transaction sent `way`: where it is, and why the
/// pool was not told, if it was not.
fn sent(way: Way, placed: Placed, not_announced: Option<&str>) -> Outcome {
    Outcome::Sent {
        way: Some(way),
        submitted: Submitted {
            accepted: Accepted {
                id: Txid::all_zeros(),
                txids: vec![Txid::all_zeros()],
                size: 12_345,
                fee: 25_000,
                bar: 15_200,
                pool_bar: 15_200,
                check_ms: 14,
                placed,
            },
            not_announced: not_announced.map(str::to_string),
        },
    }
}

/// What the operator reads after `outcome`.
fn view(outcome: Option<Outcome>) -> TransactionView {
    TransactionView {
        site: site(),
        pool_block_every: Some(11_400.0),
        extra_fees: Some(extra_fees()),
        max_inputs: 500,
        network: Some(BitcoinCashNetwork::Chipnet),
        genesis: Some(bitcoin::BlockHash::all_zeros()),
        reader: Reader::Operator { is_public: false },
        filled: Filled {
            transactions: "0200".to_string(),
            ..Filled::default()
        },
        outcome,
    }
}

fn page(view: &TransactionView) -> String {
    transaction(view).into_string()
}

/// The operator's page after `outcome`, once `change` was made to what the
/// notes report.
fn page_with(change: impl FnOnce(&mut NotesStatus), outcome: Outcome) -> String {
    let mut view = view(Some(outcome));
    change(view.extra_fees.as_mut().unwrap().notes.as_mut().unwrap());
    page(&view)
}

/// "Get a transaction mined" in each state that draws something of its own.
pub(crate) fn transaction_pages() -> Vec<String> {
    let refused = Outcome::Refused(Refused::NotRelayed("no miner took it".to_string()));
    let mut pages = vec![
        page(&view(Some(checked(35_000)))),
        page(&view(Some(checked(15_199)))),
        page(&view(Some(sent(Way::Fast, Placed::Held, None)))),
        page(&view(Some(refused))),
        page(&TransactionView {
            reader: Reader::Operator { is_public: true },
            ..view(None)
        }),
        page(&TransactionView {
            extra_fees: None,
            ..view(None)
        }),
    ];
    pages.extend(visitors_pages());
    pages
}

/// The browser goes to the part of the page the form's address names, and
/// what came of the check starts there.
#[test]
fn the_form_leads_to_its_answer() {
    let page = page(&view(Some(checked(15_200))));
    assert!(page.contains(r##"action="/dashboard/transaction/send#answer""##));
    let (_, from_the_button) = page.split_once(r#"id="answer""#).unwrap();
    assert!(from_the_button.contains("It pays enough."));
    assert!(!from_the_button.contains("<textarea"));
}

#[test]
fn what_pays_the_least_it_must_can_be_sent() {
    let page = page(&view(Some(checked(15_200))));
    assert!(page.contains("It pays enough."));
    assert!(page.contains(r#"value="private">"#));
    assert!(page.contains(r#"value="fast">"#));
    assert!(page.contains(r#"value="local">"#));
    assert!(page.contains("<details><summary>Other ways"));
}

#[test]
fn what_pays_a_satoshi_too_little_cannot_be_sent() {
    let page = page(&view(Some(checked(15_199))));
    assert!(page.contains("It needs at least 1 sat more."));
    assert!(!page.contains(r#"name="way""#));
}

#[test]
fn the_answer_says_how_many_blocks_the_last_ones_needed() {
    let mut view = view(Some(checked(15_200)));
    let latest = &mut view.extra_fees.as_mut().unwrap().income.latest;
    let slower = EarnedPayload {
        pool_blocks: 2,
        ..latest[0].clone()
    };
    latest.push(slower);
    assert!(page(&view).contains("lately needed 1.5 of them for one like this"));
}

#[test]
fn the_answer_of_a_pool_that_mined_none_yet_names_no_number() {
    let mut view = view(Some(checked(15_200)));
    view.extra_fees.as_mut().unwrap().income = PoolIncome::default();
    let page = page(&view);
    assert!(page.contains("usually one of the next has it"));
    assert!(!page.contains("lately needed"));
}

/// Sending from a node uses the miner's wallet signature, never a key on the
/// node: no relayer key is needed and both ways stay open.
#[test]
fn a_node_without_a_relayer_key_still_offers_wallet_sending() {
    let page = page_with(|notes| notes.relayer_key = None, checked(15_200));
    assert!(page.contains(r#"value="private">"#));
    assert!(page.contains(r#"value="fast">"#));
    assert!(!page.contains(r#"value="private" disabled>"#));
    assert!(!page.contains("Your mining key"));
    // The lines the wallet signs name the whole claim.
    let claim = Claim {
        id: Txid::all_zeros(),
        fee: 15_200,
        size: 12_345,
        expiry: 960_995,
    };
    assert!(page.contains(&voucher::ticket_text(
        BitcoinCashNetwork::Chipnet,
        bitcoin::BlockHash::all_zeros(),
        Purpose::Note,
        &claim
    )));
    assert!(page.contains(&voucher::ticket_text(
        BitcoinCashNetwork::Chipnet,
        bitcoin::BlockHash::all_zeros(),
        Purpose::Swap,
        &claim
    )));
    assert!(page.contains("name=\"signature_fast\""));
    assert!(page.contains("name=\"signature_private\""));
    assert!(page.contains("name=\"wizard\" value=\"fast\""));
    assert!(page.contains("name=\"wizard\" value=\"private\""));
    assert!(page.contains("name=\"walletconnect\" value=\"fast\""));
    assert!(page.contains("name=\"walletconnect\" value=\"private\""));
    assert!(page.contains("name=\"cashconnect\" value=\"fast\""));
    assert!(page.contains("name=\"cashconnect\" value=\"private\""));
    assert!(page.contains("Sign with WizardConnect"));
    assert!(page.contains("Sign with WalletConnect"));
    assert!(page.contains("Sign with CashConnect"));
    assert!(!page.contains("<details open><summary>Other ways"));
}

/// The same key signs the lines that move shares, in the same wallet window.
#[test]
fn a_miner_reads_which_lines_move_shares() {
    let page = page(&view(Some(checked(15_200))));
    assert!(page.contains(NAMES_WHAT_MOVES_SHARES));
}

/// Without a template there is no expiry to sign, so neither signed way is
/// open; the other ways still are.
#[test]
fn a_node_without_a_template_has_no_line_to_sign() {
    let Outcome::Checked(checked) = checked(15_200) else {
        unreachable!();
    };
    let page = page(&view(Some(Outcome::Checked(Checked {
        commit: None,
        ..checked
    }))));
    assert!(page.contains(r#"value="fast" disabled>"#));
    assert!(page.contains(r#"value="private" disabled>"#));
    assert!(page.contains("This node has no template yet"));
    assert!(page.contains("<details open><summary>Other ways"));
}

/// The relayer key is separate: with one, the operator still sends with the
/// wallet signature, and the relayer status names its key.
#[test]
fn a_relayer_key_is_only_for_relaying_for_others() {
    let mut view = view(Some(checked(15_200)));
    view.reader = Reader::Operator { is_public: true };
    let notes = view.extra_fees.as_mut().unwrap().notes.as_mut().unwrap();
    notes.relayer_key = Some(key());
    notes.relaying = Some(RelayingStatus {
        swaps: true,
        price_sats: None,
        address: None,
        room: 9,
        paid_room: 0,
        under_way: 0,
        lost: 0,
        paid_mined: 0,
        income_sats: 0,
    });
    let page = page(&view);
    assert!(page.contains("Relayer key"));
    assert!(page.contains("Your relayer key announces what they send"));
    assert!(page.contains("relayer_key_path"));
    // The operator's own ways still show the signing lines.
    assert!(page.contains("name=\"signature_fast\""));
    assert!(page.contains("name=\"signature_private\""));
}

#[test]
fn a_key_with_a_share_and_a_miss_left_may_announce() {
    let notes = notes_of(KeyStatus {
        worth: 1,
        allowance_left: 1,
        ..key()
    });
    assert_eq!(relayer_key_trouble(&notes), None);
}

#[test]
fn a_key_without_shares_may_not_announce() {
    let notes = notes_of(KeyStatus { worth: 0, ..key() });
    let trouble = relayer_key_trouble(&notes).unwrap();
    assert!(trouble.contains("Yours has no share that counts now."));
}

/// Until then no key has any.
#[test]
fn a_key_waits_until_the_week_is_counted() {
    let notes = NotesStatus {
        work_counted: false,
        ..notes_of(KeyStatus { worth: 0, ..key() })
    };
    let trouble = relayer_key_trouble(&notes).unwrap();
    assert!(trouble.contains("This node still counts the shares of the last week."));
}

#[test]
fn a_paused_key_says_for_how_long() {
    let notes = notes_of(KeyStatus {
        paused_seconds: Some(5_400),
        ..key()
    });
    let trouble = relayer_key_trouble(&notes).unwrap();
    assert!(trouble.contains("paused for 1h 30m"));
}

#[test]
fn a_key_without_a_miss_left_may_not_announce() {
    let notes = notes_of(KeyStatus {
        allowance_left: 0,
        ..key()
    });
    let trouble = relayer_key_trouble(&notes).unwrap();
    assert!(trouble.contains("no misses left this week"));
}

#[test]
fn without_a_miner_who_swaps_only_the_private_way_is_closed() {
    let page = page_with(
        |notes| notes.relayers.retain(|relayer| !relayer.swaps),
        checked(15_200),
    );
    assert!(page.contains(r#"value="private" disabled>"#));
    assert!(page.contains("does so right now. Try again later."));
    assert!(page.contains(r#"value="fast">"#));
}

#[test]
fn a_transaction_that_pays_a_miner_can_be_sent_to_them() {
    let Outcome::Checked(checked) = checked(15_200) else {
        unreachable!()
    };
    let page = page(&view(Some(Outcome::Checked(Checked {
        pays_a_miner: true,
        ..checked
    }))));
    assert!(page.contains(r#"value="paid">"#));
    assert!(!page.contains("It pays none of these yet"));
}

#[test]
fn a_transaction_that_pays_no_miner_sees_what_they_ask() {
    let page = page(&view(Some(checked(15_200))));
    assert!(page.contains(r#"value="paid" disabled>"#));
    assert!(page.contains("It pays none of these yet"));
    assert!(page.contains("<td>20,000 sats</td><td class=\"mono whole-hash\""));
    assert!(page.contains(">bchtest:qrelayer</td>"));
}

#[test]
fn without_a_miner_for_hire_the_paid_way_has_no_price_list() {
    let page = page_with(
        |notes| notes.relayers.retain(|relayer| relayer.swaps),
        checked(15_200),
    );
    assert!(page.contains(r#"value="paid" disabled>"#));
    assert!(!page.contains("Pay it to"));
}

#[test]
fn an_envelope_opens_at_its_own_least_fee() {
    let page = page(&view(Some(checked(30_400))));
    let script = Note {
        id: Txid::all_zeros(),
        size: 12_345,
        expiry: 960_995,
    }
    .script();
    assert!(page.contains(r#"value="envelope">"#));
    assert!(page.contains(&hex::encode(script)));
    assert!(page.contains("good until block 960995"));
}

#[test]
fn an_envelope_is_closed_a_satoshi_under_its_least_fee() {
    let page = page(&view(Some(checked(30_399))));
    assert!(page.contains(r#"value="envelope" disabled>"#));
    assert!(page.contains("This way it must pay at least 30,400 sats."));
    assert!(!page.contains("good until block"));
}

#[test]
fn an_envelope_says_what_it_costs_more_than_a_mining_key() {
    let page = page(&view(Some(checked(30_400))));
    // It burns 12,345 satoshis, and the transaction pays 15,200 more.
    assert!(page.contains("at least 27,545 sats more than with a mining key"));
}

#[test]
fn an_envelope_waits_for_the_first_template() {
    let Outcome::Checked(checked) = checked(30_400) else {
        unreachable!()
    };
    let page = page(&view(Some(Outcome::Checked(Checked {
        commit: None,
        ..checked
    }))));
    assert!(page.contains(r#"value="envelope" disabled>"#));
}

#[test]
fn a_node_that_cannot_say_which_ways_are_open_asks_for_another_check() {
    let mut view = view(Some(checked(15_200)));
    view.extra_fees.as_mut().unwrap().notes = None;
    let page = page(&view);
    assert!(page.contains("This node is busy checking."));
    assert!(!page.contains(r#"name="way""#));
}

#[test]
fn a_service_in_a_check_does_not_keep_the_operator_from_sending() {
    let mut view = view(Some(checked(15_200)));
    view.extra_fees.as_mut().unwrap().service = None;
    let page = page(&view);
    assert!(page.contains(r#"value="private">"#));
    assert!(page.contains("This node is busy with a check"));
}

#[test]
fn what_another_miner_announces_can_be_followed() {
    let page = page(&view(Some(sent(Way::Private, Placed::WithRelayer, None))));
    assert!(page.contains("On its way through another miner."));
    assert!(page.contains(r#"<a href="/dashboard/transaction/send">Look again</a>"#));
}

/// How far a transaction is that waits for a miner, `told` of whom know it.
fn waiting_for_a_miner(told: Vec<String>) -> String {
    how_far(&ErrandStatus {
        id: Txid::all_zeros(),
        size: 12_345,
        fee: Some(25_000),
        state: ErrandState::Waiting,
        told,
    })
}

#[test]
fn what_no_miner_was_asked_for_waits_for_one() {
    let expected = "Waits for a miner to ask, or for the next block";
    assert_eq!(waiting_for_a_miner(Vec::new()), expected);
}

#[test]
fn what_a_miner_was_asked_for_waits_for_another() {
    let expected = "Waits for another miner to ask, or for the next block. Asked so far: 1";
    assert_eq!(waiting_for_a_miner(vec!["22".repeat(20)]), expected);
}

/// The link to what became of the transaction of [`sent`].
fn look_again_link() -> String {
    let id = Txid::all_zeros();
    format!(r##"<a href="/dashboard/transaction/send?id={id}#answer">Look again</a>"##)
}

#[test]
fn what_finds_no_room_waits() {
    let page = page(&view(Some(sent(Way::Fast, Placed::Waiting, None))));
    assert!(page.contains("It waits for room."));
    assert!(page.contains(&look_again_link()));
}

/// Only what the pool was told of can be asked for.
#[test]
fn what_finds_no_room_and_stays_here_cannot_be_looked_at_again() {
    let page = page(&view(Some(sent(Way::Local, Placed::Waiting, None))));
    assert!(page.contains("It waits for room."));
    assert!(!page.contains("Look again"));
}

#[test]
fn what_waits_for_its_check_says_why() {
    let outcome = Outcome::Waits {
        id: Txid::all_zeros(),
        reason: Some("it waits for its check".to_string()),
    };
    let page = page(&view(Some(outcome)));
    assert!(page.contains("It waits for its turn."));
    assert!(page.contains("It waits for its check. It is kept until then."));
    assert!(page.contains(&look_again_link()));
}

#[test]
fn what_is_not_known_says_how_long_one_is() {
    let page = page(&view(Some(Outcome::Unknown)));
    assert!(page.contains("This node does not know it."));
    assert!(page.contains("for about 990 blocks"));
}

#[test]
fn what_the_pool_was_not_told_of_says_why() {
    let outcome = sent(Way::Fast, Placed::Held, Some("no template yet"));
    let page = page(&view(Some(outcome)));
    assert!(page.contains("Only this node has it."));
    assert!(page.contains("The pool was not told. No template yet. It is mined when a miner"));
    assert!(page.contains("If the node restarts before that, send it again."));
}

#[test]
fn what_is_kept_here_is_not_said_to_be_with_the_pool() {
    let page = page(&view(Some(sent(Way::Local, Placed::Held, None))));
    assert!(page.contains("This node keeps it."));
    assert!(page.contains("If the node restarts before that, send it again."));
    assert!(!page.contains("The pool has it."));
    assert!(!page.contains("Look again"));
}

#[test]
fn what_is_announced_to_no_peer_waits_for_one() {
    let outcome = sent(Way::Fast, Placed::Held, None);
    let page = page_with(|notes| notes.peers = 0, outcome);
    assert!(page.contains("Only this node has it for now."));
    assert!(page.contains(&look_again_link()));
}

#[test]
fn what_is_announced_to_one_peer_is_with_the_pool() {
    let outcome = sent(Way::Fast, Placed::Held, None);
    let page = page_with(|notes| notes.peers = 1, outcome);
    assert!(page.contains("The pool has it."));
    assert!(page.contains(&look_again_link()));
}

#[test]
fn a_mined_transaction_names_its_block() {
    let answer = refused_answer(&Refused::AlreadyPublic {
        reason: "in the chain".to_string(),
        mined_at: Some(960_001),
    });
    assert!(answer.into_string().contains("It is in block 960001."));
}

#[test]
fn a_transaction_the_network_has_needs_no_help() {
    let answer = refused_answer(&Refused::AlreadyPublic {
        reason: "in the mempool".to_string(),
        mined_at: None,
    });
    assert!(answer.into_string().contains("It needs no help."));
}

#[test]
fn a_transaction_that_pays_too_little_says_both_amounts() {
    let answer = refused_answer(&Refused::UnderBar { fee: 1, bar: 2_000 });
    let expected = "It pays 1 sat and must pay at least 2,000 sats. Give it a little on top";
    assert!(answer.into_string().contains(expected));
}

#[test]
fn an_unchecked_transaction_that_is_kept_need_not_be_sent_again() {
    let answer = refused_answer(&Refused::NoVerdict {
        reason: "no template yet".to_string(),
        kept: true,
    });
    assert!(answer.into_string().contains("checks it again by itself"));
}

#[test]
fn an_unchecked_transaction_that_is_not_kept_is_sent_again() {
    let answer = refused_answer(&Refused::NoVerdict {
        reason: "no template yet".to_string(),
        kept: false,
    });
    assert!(answer.into_string().contains("Try again in a minute."));
}

#[test]
fn a_reason_becomes_a_sentence() {
    assert_eq!(sentence("a coin is spent"), "A coin is spent.");
}

#[test]
fn a_reason_that_ends_in_a_stop_gets_no_second_one() {
    assert_eq!(sentence("a coin is spent."), "A coin is spent.");
}

#[test]
fn the_operator_of_a_node_that_is_not_public_reads_nothing_of_visitors() {
    let page = page(&view(None));
    assert!(!page.contains("What can visitors of this node send?"));
}

/// The operator's page of a public node, once `change` was made to what it
/// announces for others.
fn public_page_with(change: impl FnOnce(&mut Option<RelayingStatus>)) -> String {
    let mut view = view(None);
    view.reader = Reader::Operator { is_public: true };
    let notes = view.extra_fees.as_mut().unwrap().notes.as_mut().unwrap();
    change(&mut notes.relaying);
    page(&view)
}

#[test]
fn a_node_that_cannot_say_what_it_announces_says_nothing_of_visitors() {
    let mut view = view(None);
    view.reader = Reader::Operator { is_public: true };
    view.extra_fees.as_mut().unwrap().notes = None;
    assert!(!page(&view).contains("What can visitors of this node send?"));
}

#[test]
fn the_operator_of_a_public_node_reads_what_visitors_can_send() {
    let page = public_page_with(|_| {});
    assert!(page.contains("What can visitors of this node send?"));
    assert!(page.contains("sends for free, with a signature"));
    assert!(page.contains("does not mine pays you 20,000 sats."));
}

#[test]
fn the_operator_without_a_price_reads_how_to_set_one() {
    let page = public_page_with(|relaying| relaying.as_mut().unwrap().price_sats = None);
    assert!(page.contains("<code>relay_price</code>"));
    assert!(!page.contains("pays you"));
}

#[test]
fn the_operator_whose_key_announces_for_no_one_reads_of_envelopes_only() {
    let page = public_page_with(|relaying| *relaying = None);
    assert!(page.contains("does not mine needs an envelope"));
    assert!(!page.contains("sends for free"));
    assert!(!page.contains("Your mining key announces what they send"));
}

#[test]
fn a_node_with_the_service_off_says_so_and_takes_nothing() {
    let page = page(&TransactionView {
        extra_fees: None,
        ..view(None)
    });
    assert!(page.contains("its out-of-band service is off"));
    assert!(!page.contains("<textarea"));
}

#[test]
fn what_was_pasted_stays_text() {
    let page = page(&TransactionView {
        filled: Filled {
            transactions: "</textarea><b>".to_string(),
            ..Filled::default()
        },
        ..view(None)
    });
    assert!(page.contains("&lt;/textarea&gt;&lt;b&gt;</textarea>"));
}

#[test]
fn the_overview_shows_the_operator_what_waits() {
    let panel = overview_panel(&extra_fees()).into_string();
    assert!(panel.contains("0.0125 BCH"));
    assert!(panel.contains("Waiting for a block"));
    assert!(panel.contains("30,000 sats"));
}

#[test]
fn the_overview_shows_a_visitor_only_what_was_earned() {
    let panel = overview_panel(&ExtraFees {
        service: None,
        notes: None,
        ..extra_fees()
    })
    .into_string();
    assert!(panel.contains("0.0125 BCH"));
    assert!(!panel.contains("Waiting for a block"));
}
