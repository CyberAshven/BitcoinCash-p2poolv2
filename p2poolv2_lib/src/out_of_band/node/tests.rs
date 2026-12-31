// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;
use serde_json::json;

#[test]
fn gettxout_null_is_a_spent_or_unknown_coin() {
    assert_eq!(coin_from_gettxout(&serde_json::Value::Null), Ok(None));
}

#[test]
fn gettxout_gives_the_value_in_satoshis_the_script_and_confirmations() {
    let answer = json!({
        "bestblock": "00",
        "confirmations": 3,
        "value": 12.34567891,
        "scriptPubKey": {"hex": "76a914070707070707070707070707070707070707070788ac"},
        "coinbase": false,
    });
    let coin = coin_from_gettxout(&answer).unwrap().unwrap();
    assert_eq!(coin.value, 1_234_567_891);
    assert_eq!(coin.confirmations, 3);
    assert!(coin.script_pubkey.is_p2pkh());
}

#[test]
fn every_satoshi_amount_survives_the_bch_float() {
    for satoshis_in in [0u64, 1, 546, 99_999_999, 100_000_001, 2_099_999_997_690_000] {
        let answer = json!({
            "confirmations": 1,
            "value": satoshis_in as f64 / 100_000_000.0,
            "scriptPubKey": {"hex": "51"},
        });
        assert_eq!(
            coin_from_gettxout(&answer).unwrap().unwrap().value,
            satoshis_in
        );
    }
}

#[test]
fn gettxout_without_a_field_is_an_error() {
    assert!(
        coin_from_gettxout(&json!({"confirmations": 1, "scriptPubKey": {"hex": "51"}})).is_err()
    );
    assert!(coin_from_gettxout(&json!({"confirmations": 1, "value": 1.0})).is_err());
    assert!(coin_from_gettxout(&json!({"value": 1.0, "scriptPubKey": {"hex": "51"}})).is_err());
    assert!(
        coin_from_gettxout(
            &json!({"confirmations": 1, "value": -1.0, "scriptPubKey": {"hex": "51"}})
        )
        .is_err()
    );
}

fn hash(byte: u8) -> BlockHash {
    BlockHash::from_str(&format!("{byte:02x}").repeat(32)).unwrap()
}

#[test]
fn getblock_gives_the_txids_previous_block_height_and_whether_it_is_active() {
    let txid = "03".repeat(32);
    let answer = json!({
        "tx": [txid],
        "previousblockhash": "01".repeat(32),
        "height": 103,
        "confirmations": 1,
        "mediantime": 1_810_382_400,
    });
    let block = chain_block_from_answer(hash(2), &answer, true).unwrap();
    assert_eq!(block.txids, vec![Txid::from_str(&txid).unwrap()]);
    assert_eq!(block.previous, Some(hash(1)));
    assert_eq!(block.height, 103);
    assert!(block.active);
    assert_eq!(block.median_time_past, Some(1_810_382_400));
    // BCHN 29.2.0 gives no ticks.
    assert_eq!(block.ticks, None);
}

#[test]
fn a_node_with_one_minute_blocks_gives_the_block_ticks() {
    // BCHN with CHIP-2025-03 and Knuth; Knuth gives no median time past.
    let answer = json!({
        "previousblockhash": "01".repeat(32),
        "height": 332_451,
        "confirmations": 1,
        "ticks": 199_470_060,
    });
    let block = chain_block_from_answer(hash(2), &answer, false).unwrap();
    assert_eq!(block.ticks, Some(199_470_060));
    assert_eq!(block.median_time_past, None);
}

/// The service counts the ticks itself where the node gives none, so a
/// block with impossible ones is still read.
#[test]
fn a_block_with_impossible_ticks_is_read_without_them() {
    let mut answer = json!({
        "previousblockhash": "01".repeat(32),
        "height": 332_451,
        "confirmations": 1,
        "ticks": 199_470_600,
    });
    let block = chain_block_from_answer(hash(2), &answer, false).unwrap();
    assert_eq!(block.ticks, Some(199_470_600));
    answer["ticks"] = json!(199_470_601);
    let block = chain_block_from_answer(hash(2), &answer, false).unwrap();
    assert_eq!((block.height, block.ticks), (332_451, None));
    answer["ticks"] = json!(332_451);
    let block = chain_block_from_answer(hash(2), &answer, false).unwrap();
    assert_eq!(block.ticks, Some(332_451));
    answer["ticks"] = json!(332_450);
    let block = chain_block_from_answer(hash(2), &answer, false).unwrap();
    assert_eq!((block.height, block.ticks), (332_451, None));
}

#[test]
fn a_header_has_no_txids_and_needs_none() {
    let answer = json!({
        "previousblockhash": "01".repeat(32),
        "height": 7,
        "confirmations": 1,
    });
    assert!(
        chain_block_from_answer(hash(2), &answer, false)
            .unwrap()
            .txids
            .is_empty()
    );
    assert!(chain_block_from_answer(hash(2), &answer, true).is_err());
}

#[test]
fn a_block_off_the_active_chain_has_confirmations_minus_one() {
    for (confirmations, active) in [(-1, false), (0, true), (1, true)] {
        let answer = json!({
            "tx": [],
            "previousblockhash": "01".repeat(32),
            "height": 7,
            "confirmations": confirmations,
        });
        assert_eq!(
            chain_block_from_answer(hash(2), &answer, true)
                .unwrap()
                .active,
            active,
            "{confirmations}"
        );
    }
}

#[test]
fn the_genesis_block_has_no_previous_block() {
    let answer = json!({"tx": [], "height": 0, "confirmations": 9});
    assert_eq!(
        chain_block_from_answer(hash(2), &answer, true)
            .unwrap()
            .previous,
        None
    );
}

#[test]
fn getblock_without_a_field_or_with_a_bad_one_is_an_error() {
    let good = json!({
        "tx": [],
        "previousblockhash": "01".repeat(32),
        "height": 7,
        "confirmations": 1,
    });
    for field in ["tx", "height", "confirmations"] {
        let mut answer = good.clone();
        answer.as_object_mut().unwrap().remove(field);
        assert!(
            chain_block_from_answer(hash(2), &answer, true).is_err(),
            "{field}"
        );
    }
    let mut answer = good.clone();
    answer["previousblockhash"] = json!("zz");
    assert!(chain_block_from_answer(hash(2), &answer, true).is_err());
    let mut answer = good.clone();
    answer["tx"] = json!(["zz"]);
    assert!(chain_block_from_answer(hash(2), &answer, true).is_err());
    for field in ["ticks", "mediantime"] {
        let mut answer = good.clone();
        answer[field] = json!("soon");
        assert!(
            chain_block_from_answer(hash(2), &answer, true).is_err(),
            "{field}"
        );
    }
}

#[test]
fn getblock_at_verbosity_zero_gives_the_block_transactions() {
    use crate::out_of_band::proposal::proposal_block;
    use crate::out_of_band::test_support::{coin, template, tx};
    use bitcoin::hashes::Hash;
    let payload = tx(&[coin(1, 0)], &[1_000]);
    let block = proposal_block(&template(&[]), vec![payload.clone()], 1_000).unwrap();
    let hash = block.block_hash();
    let answer = json!(hex::encode(bitcoin::consensus::serialize(&block)));
    let transactions = transactions_from_raw_block(hash, &answer).unwrap();
    assert_eq!(transactions.len(), 2);
    assert!(transactions[0].is_coinbase());
    assert_eq!(transactions[1], payload);

    // Another block's bytes, bytes that are no block, and no bytes.
    assert!(transactions_from_raw_block(BlockHash::all_zeros(), &answer).is_err());
    assert!(transactions_from_raw_block(hash, &json!("00")).is_err());
    assert!(transactions_from_raw_block(hash, &json!("zz")).is_err());
    assert!(transactions_from_raw_block(hash, &json!({"hex": "00"})).is_err());
}

/// `answer`, after `delay`.
async fn after<T>(delay: Duration, answer: T) -> T {
    tokio::time::sleep(delay).await;
    answer
}

const MOMENT: Duration = Duration::from_millis(1);

/// The verdict of a node that is busy for `busy` before it gets to a check
/// of a whole block, which takes it `takes`.
async fn verdict_after(busy: Duration, takes: Duration) -> Verdict {
    let question = after(busy, Ok(()));
    time_check(question, after(takes, Ok(())), WHOLE_BLOCK_TIMEOUT).await
}

/// A block it connects may keep the node busy for seconds, which says nothing
/// of the check that waits for it.
#[tokio::test(start_paused = true)]
async fn a_check_is_timed_from_when_the_node_gets_to_it() {
    let takes = Duration::from_secs(1);
    let verdict = verdict_after(PROPOSAL_TIMEOUT - MOMENT, takes).await;
    assert!(
        matches!(verdict, Verdict::Valid(took) if (takes..takes + 2 * MOMENT).contains(&took)),
        "{verdict:?}"
    );
    let verdict = verdict_after(PROPOSAL_TIMEOUT + MOMENT, takes).await;
    assert!(matches!(verdict, Verdict::NoVerdict(_)), "{verdict:?}");
}

#[tokio::test(start_paused = true)]
async fn a_check_past_its_limit_is_too_slow() {
    let limit = WHOLE_BLOCK_TIMEOUT;
    let verdict = verdict_after(Duration::ZERO, limit - MOMENT).await;
    assert!(matches!(verdict, Verdict::Valid(_)), "{verdict:?}");
    let verdict = verdict_after(Duration::ZERO, limit + MOMENT).await;
    assert_eq!(verdict, Verdict::TooSlow);
}

fn rpc_error(code: i32) -> BitcoindRpcError {
    BitcoindRpcError::RpcError {
        code,
        message: "why".to_string(),
    }
}

/// One that was not reached or is still starting does not. An error to the
/// question alone is an answer.
#[tokio::test]
async fn a_node_is_asked_for_a_check_once_it_answers_anything() {
    let unreached = BitcoindRpcError::Transport {
        message: "refused".to_string(),
    };
    let (starting, no_such_method) = (rpc_error(-28), rpc_error(-32601));
    for (error, is_checked) in [
        (unreached, false),
        (starting, false),
        (no_such_method, true),
    ] {
        let question = after(Duration::ZERO, Err::<(), _>(error));
        let check = after(Duration::ZERO, Ok(()));
        match time_check(question, check, PROPOSAL_TIMEOUT).await {
            Verdict::Valid(_) => assert!(is_checked),
            Verdict::NoVerdict(_) => assert!(!is_checked),
            other => panic!("{other:?}"),
        }
    }
}

/// A payload is dropped for what the node says of it, never for what it says
/// of the call.
#[tokio::test]
async fn only_an_answer_about_the_block_is_a_verdict() {
    let rejected = |reason: &str| BitcoindRpcError::ProposalRejected {
        reason: reason.to_string(),
    };
    let busy = BitcoindRpcError::HttpError {
        status_code: 503,
        message: "Work queue depth exceeded".to_string(),
    };
    for (error, is_verdict) in [
        (rejected("bad-cb-amount"), true),
        // `Block decode failed`.
        (rpc_error(-22), true),
        (rejected("inconclusive-not-best-prevblk"), false),
        // It checks no proposals.
        (rpc_error(-8), false),
        (rpc_error(-28), false),
        (busy, false),
        (BitcoindRpcError::Other("why".to_string()), false),
    ] {
        let said = error.to_string();
        let question = after(Duration::ZERO, Ok(()));
        let check = after(Duration::ZERO, Err(error));
        match time_check(question, check, PROPOSAL_TIMEOUT).await {
            Verdict::Invalid(_) => assert!(is_verdict, "{said}"),
            Verdict::NoVerdict(_) => assert!(!is_verdict, "{said}"),
            other => panic!("{said}: {other:?}"),
        }
    }
}
