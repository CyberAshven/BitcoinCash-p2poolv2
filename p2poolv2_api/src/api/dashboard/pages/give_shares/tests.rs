// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::super::tests::site;
use super::*;
use crate::api::endpoints::share_utxos::PayoutRight;
use axum::http::{HeaderMap, Uri};

/// Height of the next share on the chain of these pages.
const NEXT: u32 = 5_000;

const OWNER: &str = "tp2pool:qowner";
const RECEIVER: &str = "tp2pool:qreceiver";

/// A share of difficulty 1,000 mined at `height`, which found blocks pay.
pub(crate) fn share_output(height: u32) -> ShareOutput {
    ShareOutput {
        outpoint: format!("{height:064x}:0"),
        height,
        units: 100_000_000,
        script_pubkey: "76a9".to_string(),
        coinbase_root_height: Some(height),
        first_spendable_height: Some(height + 100),
        last_spendable_height: Some(height + 121_063),
        spent: false,
        spendable: true,
        htlc_locked: false,
        payout_right: Some(PayoutRight {
            share_hash: format!("{height:064x}"),
            share_height: height,
            owner: OWNER.to_string(),
            holder: OWNER.to_string(),
            payout_address: "bchtest:qowner".to_string(),
            share_work: "4294967296000".to_string(),
            paid_by_window: true,
        }),
    }
}

/// A list of these `shares` with nothing ticked and nothing after it.
fn choice(shares: Vec<ShareOutput>) -> Choice {
    Choice {
        total: shares.len(),
        shares,
        older: None,
        newest: NEXT - 100,
        next_height: NEXT,
        ticked: HashSet::new(),
        to: String::new(),
        version_without_lines: None,
    }
}

fn signing() -> Signing {
    Signing {
        heights: vec![4_900, 4_899],
        shares: vec![share_output(4_900).outpoint, share_output(4_899).outpoint],
        to: RECEIVER.to_string(),
        to_in_a_wallet: "bchtest:qreceiver".to_string(),
        sign_with: "bchtest:qowner".to_string(),
        line: "P2Pool BCH chipnet (ebfe6801): give 2 of my shares".to_string(),
        signature: String::new(),
        newest: Some(NEXT - 100),
    }
}

/// Two shares given away, with `shares_above` on top of the one that did it.
fn carried(shares_above: u32) -> Sent {
    Sent::Carried {
        share: format!("{NEXT:064x}"),
        height: NEXT,
        shares_above,
        moved: Some((2, RECEIVER.to_string())),
    }
}

fn waits() -> Sent {
    let page = Uri::from_static("/dashboard/give?sent=00");
    Sent::Waits(Reload::in_place(10, &page, &HeaderMap::new()))
}

fn view(step: Step) -> GiveView {
    GiveView {
        site: site(),
        from: OWNER.to_string(),
        trouble: None,
        step,
    }
}

fn page(step: Step) -> String {
    give_shares(&view(step)).into_string()
}

/// A share that is for sale already.
fn locked(height: u32) -> ShareOutput {
    ShareOutput {
        htlc_locked: true,
        ..share_output(height)
    }
}

/// One page of each kind, for the style guard.
pub(crate) fn give_share_pages() -> Vec<String> {
    let list = Choice {
        older: Some(4_800),
        ..choice(vec![share_output(4_900), locked(4_899)])
    };
    let not_yet = Choice {
        version_without_lines: Some(3),
        ..choice(vec![share_output(4_900)])
    };
    let refused = GiveView {
        trouble: Some("the signature is wrong".to_string()),
        ..view(Step::Sign(signing()))
    };
    vec![
        page(Step::Ask),
        page(Step::Choose(list)),
        page(Step::Choose(not_yet)),
        page(Step::Choose(choice(Vec::new()))),
        page(Step::Sign(signing())),
        give_shares(&refused).into_string(),
        page(Step::Sent(waits())),
        page(Step::Sent(Sent::Unknown)),
        page(Step::Sent(carried(3))),
    ]
}

#[test]
fn a_share_that_cannot_move_has_a_reason_and_no_box() {
    let shares = vec![locked(4_900), share_output(4_899)];
    let free = shares[1].outpoint.clone();
    let page = page(Step::Choose(choice(shares)));
    assert!(page.contains("<td>locked for a sale</td>"), "{page}");
    assert_eq!(page.matches(r#"name="share""#).count(), 1);
    assert!(page.contains(&format!(r#"name="share" value="{free}""#)));
}

#[test]
fn a_share_is_listed_with_its_height_and_its_difficulty() {
    let unpaid = ShareOutput {
        payout_right: share_output(4_900).payout_right.map(|right| PayoutRight {
            paid_by_window: false,
            ..right
        }),
        ..share_output(4_900)
    };
    let listed = page(Step::Choose(choice(vec![share_output(4_900)])));
    assert!(listed.contains("<td>4900</td>"), "{listed}");
    assert!(
        listed.contains(r#"<td class="mono">1.00k</td>"#),
        "{listed}"
    );
    assert!(listed.contains("<td>yes</td>"), "{listed}");
    assert!(page(Step::Choose(choice(vec![unpaid]))).contains("<td>no</td>"));
}

/// The line names the height the units go by, which a merge can lower. The
/// link opens the share that the payout is for.
#[test]
fn the_height_is_the_one_the_line_names() {
    let merged = ShareOutput {
        coinbase_root_height: Some(4_321),
        ..share_output(4_900)
    };
    let hash = share_output(4_900).payout_right.unwrap().share_hash;
    let page = page(Step::Choose(choice(vec![merged])));
    assert!(page.contains("<td>4321</td>"), "{page}");
    assert!(page.contains(&share_href(&hash)));
}

#[test]
fn the_list_says_how_long_a_share_can_move() {
    let until = |last: u32| ShareOutput {
        last_spendable_height: Some(last),
        ..share_output(4_900)
    };
    let time_for = |shares: u64| fmt_duration(shares * u64::from(ideal_block_time()));
    let last_chance = page(Step::Choose(choice(vec![until(NEXT)])));
    assert!(last_chance.contains(&format!("<td>{}</td>", time_for(1))));
    let an_hour = page(Step::Choose(choice(vec![until(NEXT + 359)])));
    assert!(an_hour.contains(&format!("<td>{}</td>", time_for(360))));
}

#[test]
fn older_shares_start_where_this_page_ends() {
    let shares = || vec![share_output(4_900)];
    assert!(!page(Step::Choose(choice(shares()))).contains("Older shares"));
    let page = page(Step::Choose(Choice {
        older: Some(4_800),
        ..choice(shares())
    }));
    assert!(page.contains(&format!("{PAGE}?from={OWNER}&amp;newest=4800\"")));
    assert!(page.contains("Older shares"));
}

/// Firefox keeps ticks over a reload and puts them into the same rows, where
/// other shares may be by then.
#[test]
fn a_reload_ticks_nothing() {
    let page = page(Step::Choose(choice(vec![share_output(4_900)])));
    let form = format!(r#"method="post" action="{PAGE}" autocomplete="off">"#);
    assert!(page.contains(&form), "{page}");
}

/// What was ticked and where the list was go along until the line is signed.
#[test]
fn the_form_with_the_signature_repeats_the_choice() {
    let page = page(Step::Sign(signing()));
    let ticked = |height| {
        let outpoint = share_output(height).outpoint;
        format!(r#"type="hidden" name="share" value="{outpoint}""#)
    };
    let first = page.find(&ticked(4_900)).unwrap();
    assert!(first < page.find(&ticked(4_899)).unwrap());
    assert!(page.contains(&format!(r#"name="to" value="{RECEIVER}""#)));
    assert!(page.contains(r#"name="newest" value="4900""#));
    assert!(page.contains("height 4900, 4899"));
}

/// As many shares on top as a buyer waits for before the coins go.
#[test]
fn a_gift_counts_once_100_shares_are_on_top() {
    assert!(page(Step::Sent(carried(99))).contains("Count on it once"));
    assert!(!page(Step::Sent(carried(100))).contains("Count on it once"));
}

/// An output can move without the payout of its share, and the receiver's list
/// has only those that brought it along.
#[test]
fn a_gift_leads_to_the_list_of_who_got_it() {
    let page = page(Step::Sent(carried(3)));
    let list = format!(r#"href="{PAGE}?from={RECEIVER}""#);
    assert!(page.contains(&list), "{page}");
}

/// On a phone the address fills its lines, and a period after it would begin
/// the next one.
#[test]
fn nothing_follows_the_address_of_who_got_it() {
    let page = page(Step::Sent(carried(3)));
    assert!(page.contains(&format!("{RECEIVER}</code><br>")), "{page}");
}

/// Other nodes may have it still, and a signature has no end.
#[test]
fn a_gift_this_node_does_not_know_can_still_happen() {
    let page = page(Step::Sent(Sent::Unknown));
    assert!(page.contains("another node can still carry the gift out"));
    assert!(page.contains("give one of them to another address of your own"));
}

/// The page can be asked for any share transaction, a sale for example.
#[test]
fn of_another_transaction_the_page_says_only_where_it_is() {
    let page = page(Step::Sent(Sent::Carried {
        share: format!("{NEXT:064x}"),
        height: NEXT,
        shares_above: 3,
        moved: None,
    }));
    assert!(page.contains("share 5000"));
    assert!(!page.contains("It moved"));
}
