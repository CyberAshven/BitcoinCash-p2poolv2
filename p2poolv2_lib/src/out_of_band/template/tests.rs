// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;
use crate::out_of_band::bar::Route;
use crate::out_of_band::test_support::{
    coin, held, p2pkh_unlock, small_template, template, tx, tx_of_size, tx_with,
};
use crate::stratum::work::block_template::LightJob;
use bitcoin::ScriptBuf;

fn txids(template: &BlockTemplate) -> Vec<String> {
    template
        .transactions
        .iter()
        .map(|transaction| transaction.txid.clone())
        .collect()
}

#[test]
fn payloads_go_in_canonical_order_and_raise_the_coinbase_value() {
    let mempool = vec![
        (tx(&[coin(1, 0)], &[1_000]), 500),
        (tx(&[coin(2, 0)], &[1_000]), 700),
    ];
    let base = template(&mempool);
    let first = held(vec![tx(&[coin(3, 0)], &[1_000])], 40_000, Route::Note, 0);
    let second = held(
        vec![tx(&[coin(4, 0)], &[1_000])],
        30_000,
        Route::Envelope,
        1,
    );
    let filled = with_payloads(&base, &[&first, &second], Room::default()).unwrap();

    assert_eq!(
        filled.included,
        vec![first.payload.id(), second.payload.id()]
    );
    assert!(filled.conflicting.is_empty());
    assert_eq!(filled.template.coinbasevalue, base.coinbasevalue + 70_000);
    assert_eq!(filled.template.transactions.len(), 4);
    assert!(filled.template.validate_bch().is_ok());
    let order = txids(&filled.template);
    let mut sorted = order.clone();
    sorted.sort();
    assert_eq!(order, sorted);
}

/// A parent that pays 1,000 and its two children, which pay 2,000 and 5,000.
fn parent_with_two_children() -> HeldPayload {
    let parent = tx(&[coin(1, 0)], &[3_000, 6_000]);
    let child = |vout: u32| tx(&[OutPoint::new(parent.compute_txid(), vout)], &[1_000]);
    let transactions = vec![parent.clone(), child(0), child(1)];
    HeldPayload {
        fees: vec![1_000, 2_000, 5_000],
        ..held(transactions, 8_000, Route::Note, 0)
    }
}

#[test]
fn each_transaction_of_a_package_is_listed_with_its_own_fee() {
    let package = parent_with_two_children();
    let filled = with_payloads(&template(&[]), &[&package], Room::default()).unwrap();
    let listed = |txid: &Txid| {
        let mut entries = filled.template.transactions.iter();
        entries
            .find(|entry| entry.txid == txid.to_string())
            .unwrap()
    };
    let fees: Vec<u64> = package
        .payload
        .txids()
        .iter()
        .map(|txid| listed(txid).fee)
        .collect();
    assert_eq!(fees, package.fees);
}

/// The notifier takes the cheapest out of a block that the pool's coinbase
/// does not fit, and no node checks the block again after that. A coinbase
/// that still claimed the fee of a child taken out would make it invalid.
#[test]
fn a_package_that_loses_a_child_to_a_large_coinbase_claims_only_what_is_left() {
    let package = parent_with_two_children();
    let base = template(&[]);
    let filled = with_payloads(&base, &[&package], Room::default()).unwrap();
    let fees_without = |bytes: u64| {
        let trimmed = filled.template.without_cheapest_transactions(bytes);
        trimmed.unwrap().coinbasevalue - base.coinbasevalue
    };
    let child = package.payload.transactions()[1].total_size() as u64;
    assert_eq!(fees_without(1), 6_000);
    assert_eq!(fees_without(child), 6_000);
    // Both children are gone, and the parent alone is left.
    assert_eq!(fees_without(child + 1), 1_000);
}

#[test]
fn a_payload_spending_a_template_coin_conflicts_and_stays_out() {
    let public = tx(&[coin(1, 0)], &[1_000]);
    let base = template(&[(public, 500)]);
    let rival = held(vec![tx(&[coin(1, 0)], &[900])], 90_000, Route::Note, 0);
    let other = held(vec![tx(&[coin(2, 0)], &[900])], 1_000, Route::Note, 1);
    let filled = with_payloads(&base, &[&rival, &other], Room::default()).unwrap();
    assert_eq!(filled.conflicting, vec![rival.payload.id()]);
    assert_eq!(filled.included, vec![other.payload.id()]);
    assert_eq!(filled.template.coinbasevalue, base.coinbasevalue + 1_000);
}

#[test]
fn a_payload_the_template_already_holds_conflicts() {
    let mined = tx(&[coin(1, 0)], &[1_000]);
    let base = template(&[(mined.clone(), 500)]);
    let again = held(vec![mined], 500, Route::Note, 0);
    let filled = with_payloads(&base, &[&again], Room::default()).unwrap();
    assert_eq!(filled.conflicting, vec![again.payload.id()]);
    assert!(filled.included.is_empty());
    assert_eq!(filled.template.transactions.len(), 1);
    assert_eq!(filled.template.coinbasevalue, base.coinbasevalue);
}

#[test]
fn the_payload_count_takes_its_cap_and_leaves_one_more_waiting() {
    let payloads: Vec<HeldPayload> = (1..=3)
        .map(|seed| {
            held(
                vec![tx(&[coin(seed, 0)], &[1_000])],
                1_000,
                Route::Note,
                seed.into(),
            )
        })
        .collect();
    let refs: Vec<&HeldPayload> = payloads.iter().collect();
    let room = Room {
        max_payloads: 2,
        ..Room::default()
    };
    let filled = with_payloads(&template(&[]), &refs, room).unwrap();
    assert_eq!(filled.included.len(), 2);
    let room = Room {
        max_payloads: 3,
        ..Room::default()
    };
    assert_eq!(
        with_payloads(&template(&[]), &refs, room)
            .unwrap()
            .included
            .len(),
        3
    );
}

#[test]
fn check_time_takes_its_room_and_one_more_waits() {
    let mut first = held(vec![tx(&[coin(1, 0)], &[1_000])], 1_000, Route::Note, 0);
    let mut second = held(vec![tx(&[coin(2, 0)], &[1_000])], 900, Route::Note, 1);
    first.check_time = Duration::from_millis(600);
    second.check_time = Duration::from_millis(400);
    let room = Room {
        max_check_time: Duration::from_millis(1_000),
        ..Room::default()
    };
    assert_eq!(
        with_payloads(&template(&[]), &[&first, &second], room)
            .unwrap()
            .included
            .len(),
        2
    );
    second.check_time = Duration::from_millis(401);
    assert_eq!(
        with_payloads(&template(&[]), &[&first, &second], room)
            .unwrap()
            .included,
        vec![first.payload.id()]
    );
}

/// Two payloads, the first of which takes longer to check than the room
/// allows in all.
fn one_too_slow(fee_of_the_slow: u64) -> [HeldPayload; 2] {
    let mut slow = held(
        vec![tx(&[coin(1, 0)], &[1_000])],
        fee_of_the_slow,
        Route::Note,
        0,
    );
    slow.check_time = DEFAULT_MAX_CHECK_TIME + Duration::from_millis(1);
    let fast = held(vec![tx(&[coin(2, 0)], &[1_000])], 1_000, Route::Note, 1);
    [slow, fast]
}

#[test]
fn a_payload_slower_than_the_limit_goes_in_alone() {
    let [slow, fast] = one_too_slow(2_000);
    let filled = with_payloads(&template(&[]), &[&slow, &fast], Room::default()).unwrap();
    assert_eq!(filled.included, vec![slow.payload.id()]);
}

#[test]
fn a_payload_slower_than_the_limit_waits_behind_a_better_paid_one() {
    let [slow, fast] = one_too_slow(500);
    let filled = with_payloads(&template(&[]), &[&fast, &slow], Room::default()).unwrap();
    assert_eq!(filled.included, vec![fast.payload.id()]);
}

#[test]
fn the_block_size_limit_takes_a_payload_that_fits_exactly_and_not_one_byte_more() {
    let payload = held(
        vec![tx_with(
            &[coin(1, 0)],
            &ScriptBuf::from_bytes(vec![0x51; 40]),
            &[1_000],
            200,
        )],
        1_000,
        Route::Note,
        0,
    );
    let mut base = template(&[]);
    // Header, the coinbase's room, a one-byte transaction count and the
    // payload: exactly the limit.
    let exact = Header::SIZE as u64 + COINBASE_RESERVE + 1 + payload.payload.size();
    base.sizelimit = exact;
    assert_eq!(
        with_payloads(&base, &[&payload], Room::default())
            .unwrap()
            .included
            .len(),
        1
    );
    base.sizelimit = exact - 1;
    assert!(with_payloads(&base, &[&payload], Room::default()).is_none());
}

/// A block that `transactions` fill but for `spare` bytes.
fn full_template(transactions: &[(Transaction, u64)], spare: u64) -> BlockTemplate {
    let mut full = template(transactions);
    let size: u64 = full
        .transactions
        .iter()
        .map(TemplateTransaction::size)
        .sum();
    full.sizelimit = Header::SIZE as u64 + COINBASE_RESERVE + 1 + size + spare;
    full
}

/// Three public transactions of the same size, paying 100, 300 and 200.
fn three_public() -> [(Transaction, u64); 3] {
    [(1, 100), (2, 300), (3, 200)].map(|(seed, fee)| (tx(&[coin(seed, 0)], &[1_000]), fee))
}

/// A payload as large as each of [`three_public`], paying `fee`.
fn as_large(seed: u8, fee: u64) -> HeldPayload {
    let transactions = vec![tx(&[coin(seed, 0)], &[1_000])];
    held(transactions, fee, Route::Note, seed.into())
}

/// Whether `filled` still has `transaction`.
fn has(filled: &Filled, transaction: &Transaction) -> bool {
    txids(&filled.template).contains(&transaction.compute_txid().to_string())
}

#[test]
fn a_full_block_takes_a_payload_in_place_of_what_pays_one_satoshi_less() {
    let public = three_public();
    let base = full_template(&public, 0);
    assert!(with_payloads(&base, &[&as_large(4, 100)], Room::default()).is_none());
    let payload = as_large(4, 101);
    let filled = with_payloads(&base, &[&payload], Room::default()).unwrap();
    assert_eq!(filled.included, vec![payload.payload.id()]);
    assert_eq!(filled.template.coinbasevalue, base.coinbasevalue + 1);
    assert_eq!(filled.template.transactions.len(), 3);
    assert!(!has(&filled, &public[0].0));
    assert!(has(&filled, &public[1].0) && has(&filled, &public[2].0));
    assert!(filled.template.validate_bch().is_ok());
}

#[test]
fn public_transactions_make_way_only_for_the_bytes_that_are_missing() {
    let public = three_public();
    let payload = as_large(4, 301);
    let size = payload.payload.size();
    let left = |spare: u64| {
        let base = full_template(&public, spare);
        let filled = with_payloads(&base, &[&payload], Room::default()).unwrap();
        let fees = filled.template.coinbasevalue - 312_500_000;
        (filled.template.transactions.len(), fees)
    };
    assert_eq!(left(size), (4, 600 + 301));
    assert_eq!(left(size - 1), (3, 500 + 301));
    // One byte more than one of them has takes the two cheapest: 300.
    let mut larger = held(
        vec![tx_with(&[coin(4, 0)], &p2pkh_unlock(0x41), &[1_000], 1)],
        301,
        Route::Note,
        0,
    );
    assert!(larger.payload.size() > size && larger.payload.size() <= 2 * size);
    let base = full_template(&public, 0);
    let filled = with_payloads(&base, &[&larger], Room::default()).unwrap();
    assert_eq!(filled.template.transactions.len(), 2);
    assert_eq!(filled.template.coinbasevalue, base.coinbasevalue + 1);
    larger.fee = 300;
    assert!(with_payloads(&base, &[&larger], Room::default()).is_none());
}

#[test]
fn each_payload_has_to_beat_the_cheapest_that_are_left() {
    let public = three_public();
    let base = full_template(&public, 0);
    let payloads = [as_large(4, 500), as_large(5, 201), as_large(6, 200)];
    let refs: Vec<&HeldPayload> = payloads.iter().collect();
    let filled = with_payloads(&base, &refs, Room::default()).unwrap();
    let taken = [payloads[0].payload.id(), payloads[1].payload.id()];
    assert_eq!(filled.included, taken);
    assert_eq!(filled.template.coinbasevalue, 312_500_000 + 300 + 701);
}

#[test]
fn a_public_parent_does_not_make_way_before_its_child() {
    let parent = tx(&[coin(1, 0)], &[1_000]);
    let child = tx(&[OutPoint::new(parent.compute_txid(), 0)], &[900]);
    let other = tx(&[coin(2, 0)], &[1_000]);
    let base = full_template(
        &[
            (parent.clone(), 0),
            (child.clone(), 1_000),
            (other.clone(), 50),
        ],
        0,
    );
    let filled = with_payloads(&base, &[&as_large(4, 900)], Room::default()).unwrap();
    assert!(has(&filled, &parent) && has(&filled, &child));
    assert!(!has(&filled, &other));
}

#[test]
fn a_payload_conflicts_with_a_public_transaction_that_makes_way_too() {
    let public = three_public();
    let base = full_template(&public, 0);
    let payload = as_large(4, 5_000);
    let rival = held(vec![tx(&[coin(1, 0)], &[900])], 4_000, Route::Note, 1);
    let filled = with_payloads(&base, &[&payload, &rival], Room::default()).unwrap();
    assert!(!has(&filled, &public[0].0));
    assert_eq!(filled.included, vec![payload.payload.id()]);
    assert_eq!(filled.conflicting, vec![rival.payload.id()]);
}

#[test]
fn what_makes_way_leaves_its_sig_checks_too() {
    let mut base = full_template(&three_public(), 0);
    base.sigoplimit = 3;
    let payload = as_large(4, 101);
    let filled = with_payloads(&base, &[&payload], Room::default()).unwrap();
    assert_eq!(filled.sig_checks_left, 1);
    assert_eq!(filled.tried, Some((payload.payload.id(), 1)));
    // One SigCheck that is not enough: it waits, and nothing makes way.
    let mut over = payload;
    over.sig_checks_over = 1;
    assert!(with_payloads(&base, &[&over], Room::default()).is_none());
}

/// One payload of a template may be tried with fewer SigChecks than its bytes
/// allow. The next needs all of its own from what makes way for it.
#[test]
fn behind_a_tried_payload_another_goes_in_once_enough_sig_checks_make_way() {
    for (freed, are_in) in [(3, 1), (4, 2)] {
        let mut base = full_template(&three_public(), 0);
        base.sigoplimit = 2 + u64::from(freed);
        for transaction in &mut base.transactions {
            if transaction.fee == 200 {
                transaction.sigops = freed;
            }
        }
        let [first, second] = [as_large(4, 500), as_large(5, 400)];
        let filled = with_payloads(&base, &[&first, &second], Room::default()).unwrap();
        assert_eq!(filled.included.len(), are_in, "{freed}");
        assert_eq!(filled.tried, Some((first.payload.id(), 1)));
    }
}

/// [`Room`] beside a pool coinbase of `coinbase` bytes.
fn beside(coinbase: u64) -> Room {
    Room {
        coinbase,
        ..Room::default()
    }
}

/// Three public transactions of 2,000 bytes, paying 100, 300 and 200, in a
/// block they fill but for the 1,000 bytes the node leaves for a coinbase.
fn full_of_large_ones() -> BlockTemplate {
    let public = [(1, 100), (2, 300), (3, 200)].map(|(seed, fee)| (tx_of_size(seed, 2_000), fee));
    full_template(&public, 0)
}

/// Such a payload, paying `fee`.
fn large_one(fee: u64) -> HeldPayload {
    held(vec![tx_of_size(4, 2_000)], fee, Route::Note, 0)
}

/// The block has room for this coinbase, so without a payload all three stay.
#[test]
fn a_payload_beside_a_coinbase_that_fits_pays_for_all_that_makes_way() {
    let base = full_of_large_ones();
    assert!(with_payloads(&base, &[&large_one(300)], beside(1_000)).is_none());
    let filled = with_payloads(&base, &[&large_one(301)], beside(1_000)).unwrap();
    assert_eq!(filled.template.coinbasevalue, base.coinbasevalue + 1);
    assert_eq!(filled.template.transactions.len(), 2);
}

/// One byte more, and the notifier takes the cheapest out for the coinbase
/// with or without a payload. The payload has to beat the one after it.
#[test]
fn a_payload_does_not_pay_for_what_the_coinbase_pushes_out_in_any_case() {
    let base = full_of_large_ones();
    let without = base.without_cheapest_transactions(1 + TRIMMED_TEMPLATE_SPARE);
    assert_eq!(without.unwrap().coinbasevalue, base.coinbasevalue - 100);
    assert!(with_payloads(&base, &[&large_one(200)], beside(1_001)).is_none());
    let filled = with_payloads(&base, &[&large_one(201)], beside(1_001)).unwrap();
    assert_eq!(
        filled.template.coinbasevalue,
        base.coinbasevalue - 100 - 200 + 201
    );
    assert_eq!(filled.template.transactions.len(), 2);
}

/// A Template Provider's template: no fee and no SigChecks listed.
fn provided(transactions: &[(Transaction, u64)]) -> BlockTemplate {
    let mut provided = template(transactions);
    for transaction in &mut provided.transactions {
        transaction.fee = 0;
        transaction.sigops = 0;
    }
    provided.provided = Some(ProvidedTemplate::disconnected());
    provided
}

#[test]
fn a_providers_transactions_never_make_way_and_its_coinbase_room_stays_free() {
    let payload = as_large(4, 1_000_000);
    let mut base = provided(&three_public());
    let size: u64 = base
        .transactions
        .iter()
        .map(TemplateTransaction::size)
        .sum();
    let room = Header::SIZE as u64 + 65_535 + 1;
    base.sizelimit = room + size + payload.payload.size();
    let filled = with_payloads(&base, &[&payload], Room::default()).unwrap();
    assert_eq!(filled.template.transactions.len(), 4);
    assert_eq!(
        filled.template.coinbasevalue,
        base.coinbasevalue + 1_000_000
    );
    // Still a provider's: the coinbase drops none of its transactions.
    assert!(filled.template.without_cheapest_transactions(1).is_none());
    base.sizelimit -= 1;
    assert!(with_payloads(&base, &[&payload], Room::default()).is_none());
    base.sizelimit = 200_000;
    // The provider left enough for a coinbase of 64,535 bytes and 1,000 more.
    assert_eq!(largest_payload(&base, 64_535), 200_000 - room);
    assert_eq!(largest_payload(&base, 64_536), 200_000 - room - 1);
}

#[test]
fn a_providers_transactions_count_the_most_sig_checks_their_bytes_allow() {
    let mut base = provided(&three_public()[..1]);
    let payload = as_large(4, 1_000);
    let filled = |base: &BlockTemplate| with_payloads(base, &[&payload], Room::default()).unwrap();
    base.sigoplimit = 8;
    assert_eq!(
        (filled(&base).sig_checks_left, filled(&base).tried),
        (4, None)
    );
    base.sigoplimit = 7;
    assert_eq!(filled(&base).tried, Some((payload.payload.id(), 3)));
    // Counted out, one payload is tried still: the count may be too high.
    base.sigoplimit = 4;
    assert_eq!(filled(&base).tried, Some((payload.payload.id(), 1)));
}

/// `count` inputs, each with an unlocking script of `length` bytes.
fn with_scripts(count: u32, length: usize) -> Transaction {
    let coins: Vec<OutPoint> = (0..count).map(|vout| coin(9, vout)).collect();
    tx_with(
        &coins,
        &ScriptBuf::from_bytes(vec![0x51; length]),
        &[1_000],
        0,
    )
}

#[test]
fn an_input_allows_as_many_sig_checks_as_its_bytes_pay_for() {
    // 41 bytes and the script's, 800 each, against 26,000 a SigCheck.
    for (length, most) in [(0, 1), (23, 1), (24, 2), (56, 2), (57, 3), (10_000, 308)] {
        assert_eq!(most_sig_checks(&with_scripts(1, length)), most, "{length}");
    }
    assert_eq!(p2pkh_unlock(0x41).len(), 100);
    assert_eq!(most_sig_checks(&tx(&[coin(1, 0)], &[1_000])), 4);
    // A transaction runs 3,000 at most, whatever its inputs allow.
    assert_eq!(most_sig_checks(&with_scripts(9, 10_000)), 2_772);
    assert_eq!(most_sig_checks(&with_scripts(10, 10_000)), 3_000);
}

/// Two payments, and a template with one public transaction and
/// `sig_checks` for them.
fn two_payments(sig_checks: u64) -> (BlockTemplate, [HeldPayload; 2]) {
    let mut base = template(&[(tx(&[coin(1, 0)], &[1_000]), 500)]);
    base.sigoplimit = 1 + sig_checks;
    let payment = |seed: u8| {
        let transactions = vec![tx(&[coin(seed, 0)], &[1_000])];
        held(transactions, 1_000, Route::Note, seed.into())
    };
    (base, [payment(2), payment(3)])
}

#[test]
fn payloads_that_fit_the_sig_checks_left_whatever_they_run_are_not_tried() {
    let (base, [first, second]) = two_payments(8);
    let filled = with_payloads(&base, &[&first, &second], Room::default()).unwrap();
    assert_eq!(filled.included.len(), 2);
    assert_eq!((filled.sig_checks_left, filled.tried), (8, None));
}

#[test]
fn a_payload_that_may_run_one_more_sig_check_than_is_left_is_tried() {
    let (base, [first, second]) = two_payments(7);
    let filled = with_payloads(&base, &[&first, &second], Room::default()).unwrap();
    assert_eq!(filled.included.len(), 2);
    assert_eq!(filled.sig_checks_left, 7);
    assert_eq!(filled.tried, Some((second.payload.id(), 3)));
}

#[test]
fn a_template_tries_one_payload_and_those_after_it_wait() {
    let (base, [first, second]) = two_payments(3);
    let filled = with_payloads(&base, &[&first, &second], Room::default()).unwrap();
    assert_eq!(filled.included, vec![first.payload.id()]);
    assert_eq!(filled.tried, Some((first.payload.id(), 3)));
}

#[test]
fn a_block_with_no_sig_checks_left_takes_no_payload() {
    let (base, [first, second]) = two_payments(0);
    assert!(with_payloads(&base, &[&first, &second], Room::default()).is_none());
}

#[test]
fn a_payload_that_did_not_fit_is_tried_again_with_one_more_sig_check() {
    let (base, [mut first, second]) = two_payments(3);
    first.sig_checks_over = 3;
    let filled = with_payloads(&base, &[&first, &second], Room::default()).unwrap();
    assert_eq!(filled.included, vec![second.payload.id()]);
    first.sig_checks_over = 2;
    let filled = with_payloads(&base, &[&first, &second], Room::default()).unwrap();
    assert_eq!(filled.included, vec![first.payload.id()]);
}

#[test]
fn a_block_as_small_as_chipnets_takes_a_full_package_without_trying_it() {
    let mut package = vec![tx(&[coin(2, 0)], &[1_000])];
    for _ in 1..25 {
        let parent = OutPoint::new(package.last().unwrap().compute_txid(), 0);
        package.push(tx(&[parent], &[1_000]));
    }
    let package = held(package, 90_000, Route::Note, 0);
    let base = small_template(&[(tx(&[coin(1, 0)], &[1_000]), 500)]);
    let filled = with_payloads(&base, &[&package], Room::default()).unwrap();
    assert_eq!(filled.included, vec![package.payload.id()]);
    assert_eq!((filled.sig_checks_left, filled.tried), (1_417, None));
    // Its SigChecks as the template lists them.
    let listed: u32 = filled
        .template
        .transactions
        .iter()
        .map(|tx| tx.sigops)
        .sum();
    assert_eq!(listed, 1 + 25 * 4);
}

/// What a block can hold it takes, and [`largest_payload`] says how much.
#[test]
fn the_largest_payload_goes_into_an_empty_block_and_not_with_one_byte_more() {
    // Before the first job the pool's coinbase is not known, and the node's
    // 1,000 bytes are left free. Then it is the coinbase and 1,000 bytes.
    for (coinbase, most) in [(0, 198_919), (2_370, 196_549)] {
        let base = small_template(&[]);
        let is_in = |size: usize| {
            let payload = held(vec![tx_of_size(1, size)], 1_000, Route::Note, 0);
            with_payloads(&base, &[&payload], beside(coinbase)).is_some()
        };
        assert_eq!(largest_payload(&base, coinbase), most as u64);
        assert!(is_in(most) && !is_in(most + 1), "{coinbase}");
    }
}

#[test]
fn a_light_template_is_left_alone() {
    let mut base = template(&[]);
    base.light = Some(LightJob {
        job_id: "job".to_string(),
        merkle_branch: Vec::new(),
        mining_block_size_limit: 32_000_000,
    });
    let payload = held(vec![tx(&[coin(1, 0)], &[1_000])], 1_000, Route::Note, 0);
    assert!(with_payloads(&base, &[&payload], Room::default()).is_none());
}

#[test]
fn nothing_held_leaves_the_template_alone() {
    assert!(with_payloads(&template(&[]), &[], Room::default()).is_none());
}
