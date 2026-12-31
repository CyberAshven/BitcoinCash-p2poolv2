// SPDX-FileCopyrightText: 2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Public pool win parsing and offline tSAFA claim verification.
mod test_utils;

use libauth::{Nft, NonFungibleTokenCapability, Output, Token, decode_transaction_bch};
use p2poolv2_safa::claimer::config::VaultPoint;
use p2poolv2_safa::claimer::wins::{
    ClaimError, build_win_claim, candidates, parse_win, resolve_script, resolve_split,
};
use p2poolv2_safa::{SplitCommitment, Vault, hash256, split_preimage, verify_transaction};
use serde_json::{Value, json};
use test_utils::{TEST_EMISSION, covenant, deployed_covenant, retired_covenant};

const LIVE_WIN: &[u8] = include_bytes!("../test_data/tsafa-live-win-2026-12-31.jsonl");
const SECOND_WIN: &[u8] = include_bytes!("../test_data/tsafa-live-win-2026-12-31-second.jsonl");
const THREAD_1_WIN: &[u8] = include_bytes!("../test_data/tsafa-live-win-2026-12-31-thread-1.jsonl");
const CATEGORY_WIRE: &str = "83a740e51c79e5a11f072e26034f88acd037af2424fb73f19c32a90c7c224569";
const CATEGORY_DISPLAY: &str = "6945227c0ca9329cf173fb2424af37d0ac884f03262e071fa1e5791ce540a783";
const PAYOUT_SCRIPT: &str = "76a9146cd7cc80aa9be16ec5e11c4d5e87a2aae8c5603a88ac";
const DONATION_SCRIPT: &str = "76a914480a613c3e4791e526f068aae413f6393f82fde288ac";
const FEE_SCRIPT: &str = "76a914f3534dc3d8ddb774576045cb2e8d2568abb15ad788ac";
const GENESIS_TXID: &str = "134a4d7f189d841f1104a9ff6838400e301c20638d7251eb75ca3bff98c9b7b9";
const FIRST_CLAIM_TXID: &str = "a85e6e7ab92b834ec3a48ab377714410b134da94a21cdc6fdd1c43ca4d31e5a8";
const TOP_UP_TXID: &str = "a337032f5f51f3ec5a25911fd199ad8874f77cae15dce905ad9969215b92ca91";

// The retired deployment of 2026-10-29 and a win mined for its thread 3.
const RETIRED_WIN: &[u8] = include_bytes!("../test_data/tsafa-live-win.jsonl");
const RETIRED_CATEGORY_WIRE: &str =
    "fe00873edd1d64852faa9dcea2c9b16e9041a8fdf1a353314ba4a0d94e2d641e";
const RETIRED_CATEGORY_DISPLAY: &str =
    "1e642d4ed9a0a44b3153a3f1fda841906eb1c9a2ce9daa2f85641ddd3e8700fe";
const RETIRED_PAYOUT_SCRIPT: &str = "76a914c40a24bf5b3cfe561cf36afea1b59fe61383e80688ac";
const RETIRED_DONATION_SCRIPT: &str = "76a914b25a2f0a68073fad864f684bf26e350b4526354b88ac";
const RETIRED_GENESIS_TXID: &str =
    "8c5ecd6d4ce039490c233c9399cc1e591720218fd9712dc8c00edc172a06c471";

#[test]
fn parses_live_win_height_from_bip34_coinbase() {
    let win = parse_win(LIVE_WIN, CATEGORY_WIRE).unwrap().unwrap();
    assert_eq!(win.height().unwrap(), 398_155);
    assert_eq!(win.channel, 1);
    assert_eq!(win.job, 18);
    assert_eq!(win.time, 1_798_675_530);
    assert_eq!(win.target_bits.as_deref(), Some("1d00f9af"));
}

#[test]
fn ignores_other_category_before_parsing_proof() {
    let line = json!({"category": "11".repeat(32), "proof": "invalid"});
    assert!(
        parse_win(&serde_json::to_vec(&line).unwrap(), CATEGORY_WIRE)
            .unwrap()
            .is_none()
    );
}

#[test]
fn rejects_malformed_json_win_line() {
    assert!(parse_win(b"{broken", CATEGORY_WIRE).is_err());
}

#[test]
fn rejects_malformed_proof_win_line() {
    let mut line: Value = serde_json::from_slice(LIVE_WIN).unwrap();
    line["proof"] = json!("43544d5002");
    assert!(parse_win(&serde_json::to_vec(&line).unwrap(), CATEGORY_WIRE).is_err());
}

#[test]
fn accepts_wins_without_sv2_channel() {
    let mut line: Value = serde_json::from_slice(LIVE_WIN).unwrap();
    line.as_object_mut().unwrap().remove("channel");
    line["job"] = json!("cpu-job");
    let win = parse_win(&serde_json::to_vec(&line).unwrap(), CATEGORY_WIRE)
        .unwrap()
        .unwrap();
    assert_eq!(win.channel, Value::Null);
    assert_eq!(win.job, "cpu-job");
}

#[test]
fn normalizes_hex_before_calculating_win_identity() {
    let original = parse_win(LIVE_WIN, CATEGORY_WIRE).unwrap().unwrap();
    let mut line: Value = serde_json::from_slice(LIVE_WIN).unwrap();
    line["proof"] = json!(original.proof.to_uppercase());
    line["category"] = json!(original.category.to_uppercase());
    line["payout_hash"] = json!(original.payout_hash.to_uppercase());
    let normalized = parse_win(&serde_json::to_vec(&line).unwrap(), CATEGORY_WIRE)
        .unwrap()
        .unwrap();
    assert_eq!(normalized.id(), original.id());
}

#[test]
fn selects_oldest_coinbase_height_first() {
    let current = parse_win(LIVE_WIN, CATEGORY_WIRE).unwrap().unwrap();
    let mut older = current.clone();
    let fixture: Value =
        serde_json::from_str(include_str!("../test_data/tsafa-chipnet-claim.json")).unwrap();
    older.proof = fixture["proof"].as_str().unwrap().to_owned();
    let selected = candidates(&[current, older], 329_000, 398_155, &[], &[]);
    assert_eq!(selected.len(), 2);
    assert_eq!(selected[0].height().unwrap(), 329_001);
    assert_eq!(selected[1].height().unwrap(), 398_155);
}

#[test]
fn excludes_win_at_current_state_height() {
    let win = parse_win(LIVE_WIN, CATEGORY_WIRE).unwrap().unwrap();
    assert!(candidates(&[win], 398_155, 398_160, &[], &[]).is_empty());
}

#[test]
fn defers_win_above_tip_height() {
    let win = parse_win(LIVE_WIN, CATEGORY_WIRE).unwrap().unwrap();
    assert!(candidates(&[win], 398_126, 398_154, &[], &[]).is_empty());
}

#[test]
fn never_selects_dropped_win_again() {
    let win = parse_win(LIVE_WIN, CATEGORY_WIRE).unwrap().unwrap();
    let dropped = vec![win.id()];
    assert!(candidates(&[win], 398_126, 398_155, &[], &dropped).is_empty());
}

#[test]
fn never_selects_claimed_win_again() {
    let win = parse_win(LIVE_WIN, CATEGORY_WIRE).unwrap().unwrap();
    let claimed = vec![win.id()];
    assert!(candidates(&[win], 398_126, 398_155, &claimed, &[]).is_empty());
}

#[test]
fn rotation_duplicates_are_selected_only_once() {
    let win = parse_win(LIVE_WIN, CATEGORY_WIRE).unwrap().unwrap();
    assert_eq!(
        candidates(&[win.clone(), win], 398_126, 398_155, &[], &[]).len(),
        1
    );
}

#[test]
fn resolves_payout_script_by_hash256() {
    let win = parse_win(LIVE_WIN, CATEGORY_WIRE).unwrap().unwrap();
    assert_eq!(
        resolve_script(
            &hex::decode(win.payout_hash).unwrap(),
            &[DONATION_SCRIPT.into(), PAYOUT_SCRIPT.into()]
        )
        .unwrap(),
        PAYOUT_SCRIPT
    );
}

#[test]
fn unknown_payout_script_is_skippable() {
    let win = parse_win(LIVE_WIN, CATEGORY_WIRE).unwrap().unwrap();
    assert!(matches!(
        resolve_script(
            &hex::decode(win.payout_hash).unwrap(),
            &[DONATION_SCRIPT.into()]
        ),
        Err(ClaimError::Unresolved(_))
    ));
}

#[test]
fn resolves_live_donation_and_fee_split() {
    let win = parse_win(LIVE_WIN, CATEGORY_WIRE).unwrap().unwrap();
    let split = resolve_split(&win.split, &[DONATION_SCRIPT.into(), FEE_SCRIPT.into()]).unwrap();
    assert_eq!(split["donation_bps"], 100);
    assert_eq!(split["donation_script"], DONATION_SCRIPT);
    assert_eq!(split["fee_bps"], 100);
    assert_eq!(split["fee_script"], FEE_SCRIPT);
}

#[test]
fn resolves_a_donation_with_a_zero_fee_slot() {
    let preimage = split_preimage(&SplitCommitment {
        donation_bps: 100,
        donation_hash: hash256(&hex::decode(DONATION_SCRIPT).unwrap()),
        fee_bps: 0,
        fee_hash: vec![0; 32],
    })
    .unwrap();
    let split = resolve_split(&hex::encode(preimage), &[DONATION_SCRIPT.into()]).unwrap();
    assert_eq!(split["donation_bps"], 100);
    assert_eq!(split["donation_script"], DONATION_SCRIPT);
    assert_eq!(split["fee_bps"], 0);
    assert_eq!(split["fee_script"], "");
}

#[test]
fn resolves_both_nonzero_split_slots_by_hash256() {
    let preimage = split_preimage(&SplitCommitment {
        donation_bps: 100,
        donation_hash: hash256(&hex::decode(DONATION_SCRIPT).unwrap()),
        fee_bps: 200,
        fee_hash: hash256(&hex::decode(PAYOUT_SCRIPT).unwrap()),
    })
    .unwrap();
    let split = resolve_split(
        &hex::encode(preimage),
        &[PAYOUT_SCRIPT.into(), DONATION_SCRIPT.into()],
    )
    .unwrap();
    assert_eq!(split["donation_script"], DONATION_SCRIPT);
    assert_eq!(split["fee_script"], PAYOUT_SCRIPT);
    assert_eq!(split["fee_bps"], 200);
}

#[test]
fn unresolvable_donation_split_is_skippable() {
    let win = parse_win(LIVE_WIN, CATEGORY_WIRE).unwrap().unwrap();
    assert!(matches!(
        resolve_split(&win.split, &[]),
        Err(ClaimError::Unresolved(_))
    ));
}

#[test]
fn absent_split_requires_no_scripts() {
    assert_eq!(resolve_split("", &[]).unwrap(), Value::Null);
}

/// The first claim of the chipnet deployment, as Knuth and BCHN accepted it
/// in block 398,211: what the claimer builds from the pool's win is the
/// transaction on the chain.
#[test]
fn real_pool_win_builds_the_claim_that_is_on_chipnet() {
    let win = parse_win(LIVE_WIN, CATEGORY_WIRE).unwrap().unwrap();
    let deployment = json!({
        "network": "chipnet", "threads": 4, "supply_per_thread": "525000000000000", "first_reward": "5000000000",
        "category": CATEGORY_DISPLAY,
    });
    let vault = Vault {
        category: hex::decode(CATEGORY_DISPLAY).unwrap(),
        value: 2_000_000,
        token_amount: 525_000_000_000_000,
        commitment: hex::decode("000000002e130600ffff001d").unwrap(),
    };
    let claim = build_win_claim(
        &deployed_covenant(),
        &deployment,
        &win,
        &VaultPoint {
            txid: GENESIS_TXID.into(),
            vout: 0,
        },
        &vault,
        &[PAYOUT_SCRIPT.into()],
        &[DONATION_SCRIPT.into(), FEE_SCRIPT.into()],
        1,
    )
    .unwrap();
    assert_eq!(claim["coinbase_height"], 398_155);
    assert_eq!(claim["txid"], FIRST_CLAIM_TXID);
    assert_eq!(claim["size"], 2_357);
    assert_eq!(claim["size_bound"], 2_448);
    assert_eq!(claim["fee_sats"], "2448");
    assert_eq!(claim["target_bits"], "1d00f9af");
    assert_eq!(claim["next_target_bits"], "1d00faa5");
    assert_eq!(claim["next_state"], "000000004b130600a5fa001d");
    assert_eq!(claim["reward"], "5000000000");
    assert_eq!(claim["shares"]["miner"], "4900500000");
    assert_eq!(claim["shares"]["donation"], "50000000");
    assert_eq!(claim["shares"]["fee"], "49500000");
    let transaction =
        decode_transaction_bch(&hex::decode(claim["hex"].as_str().unwrap()).unwrap()).unwrap();
    assert_eq!(transaction.locktime, 339_021);
    assert_eq!(transaction.inputs[0].outpoint_index, 0);
    assert_eq!(transaction.outputs.len(), 4);
    assert_eq!(transaction.outputs[0].value_satoshis, 1_995_152);
    assert_eq!(
        transaction.outputs[0].token.as_ref().unwrap().amount,
        524_995_000_000_000
    );
    assert_eq!(
        transaction.outputs[1].locking_bytecode,
        hex::decode(PAYOUT_SCRIPT).unwrap()
    );
    assert_eq!(
        transaction.outputs[2].locking_bytecode,
        hex::decode(DONATION_SCRIPT).unwrap()
    );
    assert_eq!(
        transaction.outputs[3].locking_bytecode,
        hex::decode(FEE_SCRIPT).unwrap()
    );
}

/// The top-up of thread 0's vault as it is in block 398,285: the covenant
/// lets anyone add satoshis and keeps the tokens and the state.
#[test]
fn the_top_up_that_is_on_chipnet_passes_the_covenant() {
    let record: Value = serde_json::from_str(include_str!(
        "../test_data/tsafa-chipnet-top-up-2026-12-31.json"
    ))
    .unwrap();
    let encoded = hex::decode(record["transaction"].as_str().unwrap()).unwrap();
    assert_eq!(encoded.len(), 1_725);
    let mut transaction_hash = hash256(&encoded);
    transaction_hash.reverse();
    assert_eq!(hex::encode(transaction_hash), TOP_UP_TXID);
    let transaction = decode_transaction_bch(&encoded).unwrap();
    let covenant = deployed_covenant();
    let vault = Output {
        locking_bytecode: covenant.locking_bytecode.clone(),
        value_satoshis: 1_995_152,
        token: Some(Token {
            category: hex::decode(CATEGORY_DISPLAY).unwrap(),
            amount: 524_995_000_000_000,
            nft: Some(Nft {
                capability: NonFungibleTokenCapability::Mutable,
                commitment: hex::decode("000000004b130600a5fa001d").unwrap(),
            }),
        }),
    };
    let coin = Output {
        locking_bytecode: hex::decode("76a914fab42c8a34f9b7f5a2964f7f049d5e8293e30d0c88ac")
            .unwrap(),
        value_satoshis: 2_809_426_449,
        token: None,
    };
    verify_transaction(&transaction, &[vault.clone(), coin]).unwrap();
    assert_eq!(
        hex::encode(&transaction.inputs[0].outpoint_transaction_hash),
        FIRST_CLAIM_TXID
    );
    assert_eq!(transaction.inputs[0].outpoint_index, 0);
    assert_eq!(transaction.outputs[0].value_satoshis, 2_495_152);
    assert_eq!(
        transaction.outputs[0].locking_bytecode,
        vault.locking_bytecode
    );
    assert_eq!(transaction.outputs[0].token, vault.token);
}

/// The second claim of thread 0, in the chain after the top-up: its win was
/// mined before the top-up, and the claim spends the topped-up vault.
#[test]
fn a_win_from_before_the_top_up_builds_the_second_claim_on_chipnet() {
    let win = parse_win(SECOND_WIN, CATEGORY_WIRE).unwrap().unwrap();
    let deployment = json!({
        "network": "chipnet", "threads": 4, "supply_per_thread": "525000000000000", "first_reward": "5000000000",
        "category": CATEGORY_DISPLAY,
    });
    let vault = Vault {
        category: hex::decode(CATEGORY_DISPLAY).unwrap(),
        value: 2_495_152,
        token_amount: 524_995_000_000_000,
        commitment: hex::decode("000000004b130600a5fa001d").unwrap(),
    };
    let claim = build_win_claim(
        &deployed_covenant(),
        &deployment,
        &win,
        &VaultPoint {
            txid: TOP_UP_TXID.into(),
            vout: 0,
        },
        &vault,
        &[PAYOUT_SCRIPT.into()],
        &[DONATION_SCRIPT.into(), FEE_SCRIPT.into()],
        1,
    )
    .unwrap();
    assert_eq!(claim["coinbase_height"], 398_285);
    assert_eq!(
        claim["txid"],
        "bcb42dc219d4eec7215e01493e02a848e5c1b72286982cf19021c89c636a28fa"
    );
    assert_eq!(claim["size"], 2_453);
    assert_eq!(claim["size_bound"], 2_544);
    assert_eq!(claim["fee_sats"], "2544");
    assert_eq!(claim["target_bits"], "1d012616");
    assert_eq!(claim["next_target_bits"], "1d012a13");
    assert_eq!(claim["next_state"], "00000000cd130600132a011d");
    assert_eq!(claim["reward"], "5000000000");
    let transaction =
        decode_transaction_bch(&hex::decode(claim["hex"].as_str().unwrap()).unwrap()).unwrap();
    assert_eq!(transaction.outputs.len(), 4);
    assert_eq!(transaction.outputs[0].value_satoshis, 2_490_208);
    assert_eq!(
        transaction.outputs[0].token.as_ref().unwrap().amount,
        524_990_000_000_000
    );
}

/// The first claim of thread 1: another vault of the same genesis, with its
/// own state and its own target.
#[test]
fn a_win_of_thread_1_builds_its_first_claim_on_chipnet() {
    let win = parse_win(THREAD_1_WIN, CATEGORY_WIRE).unwrap().unwrap();
    let deployment = json!({
        "network": "chipnet", "threads": 4, "supply_per_thread": "525000000000000", "first_reward": "5000000000",
        "category": CATEGORY_DISPLAY,
    });
    let vault = Vault {
        category: hex::decode(CATEGORY_DISPLAY).unwrap(),
        value: 2_000_000,
        token_amount: 525_000_000_000_000,
        commitment: hex::decode("010000002e130600ffff001d").unwrap(),
    };
    let claim = build_win_claim(
        &deployed_covenant(),
        &deployment,
        &win,
        &VaultPoint {
            txid: GENESIS_TXID.into(),
            vout: 1,
        },
        &vault,
        &[PAYOUT_SCRIPT.into()],
        &[DONATION_SCRIPT.into(), FEE_SCRIPT.into()],
        1,
    )
    .unwrap();
    assert_eq!(claim["coinbase_height"], 398_283);
    assert_eq!(
        claim["txid"],
        "4ef7085af7784a4f1a50ab4e900a05ebfa3fbd3496f2f59312ca8a44da3a0ac6"
    );
    assert_eq!(claim["size"], 2_453);
    assert_eq!(claim["size_bound"], 2_544);
    assert_eq!(claim["fee_sats"], "2544");
    assert_eq!(claim["target_bits"], "1d013d97");
    assert_eq!(claim["next_target_bits"], "1d0140aa");
    assert_eq!(claim["next_state"], "01000000cb130600aa40011d");
    assert_eq!(claim["reward"], "5000000000");
    let transaction =
        decode_transaction_bch(&hex::decode(claim["hex"].as_str().unwrap()).unwrap()).unwrap();
    assert_eq!(transaction.inputs[0].outpoint_index, 1);
    assert_eq!(transaction.outputs[0].value_satoshis, 1_995_056);
    assert_eq!(
        transaction.outputs[0].token.as_ref().unwrap().amount,
        524_995_000_000_000
    );
}

/// A win commits to the `lock_hash` it was mined for. The tests' covenant
/// differs from the deployed one in its emission constants alone, and with
/// them in its `lock_hash`: the live win claims no vault of it.
#[test]
fn a_win_cannot_claim_a_vault_of_a_covenant_with_another_lock_hash() {
    let win = parse_win(LIVE_WIN, CATEGORY_WIRE).unwrap().unwrap();
    let deployment = json!({
        "network": "chipnet", "threads": 4,
        "supply_per_thread": TEST_EMISSION.supply_per_thread.to_string(),
        "first_reward": TEST_EMISSION.first_reward.to_string(),
        "category": CATEGORY_DISPLAY,
    });
    let vault = Vault {
        category: hex::decode(CATEGORY_DISPLAY).unwrap(),
        value: 2_000_000,
        token_amount: TEST_EMISSION.supply_per_thread,
        commitment: hex::decode("000000002e130600ffff001d").unwrap(),
    };
    assert_ne!(covenant().lock_hash, deployed_covenant().lock_hash);
    let refused = build_win_claim(
        &covenant(),
        &deployment,
        &win,
        &VaultPoint {
            txid: GENESIS_TXID.into(),
            vout: 0,
        },
        &vault,
        &[PAYOUT_SCRIPT.into()],
        &[DONATION_SCRIPT.into(), FEE_SCRIPT.into()],
        1,
    );
    let Err(ClaimError::Invalid(message)) = refused else {
        panic!("the win was taken: {refused:?}");
    };
    assert!(
        message.starts_with("the covenant refuses this claim"),
        "{message}"
    );
}

/// The retired deployment of 2026-10-29 has another `lock_hash`, a longer
/// state and another target rule. A win mined for it claims no vault of the
/// covenant `safa.cash` compiles to now.
#[test]
fn a_win_of_the_retired_deployment_cannot_claim_a_vault_of_this_covenant() {
    let win = parse_win(RETIRED_WIN, RETIRED_CATEGORY_WIRE)
        .unwrap()
        .unwrap();
    let deployment = json!({
        "network": "chipnet", "threads": 4, "supply_per_thread": "525000000000000", "first_reward": "5000000000",
        "category": RETIRED_CATEGORY_DISPLAY,
    });
    let vault = Vault {
        category: hex::decode(RETIRED_CATEGORY_DISPLAY).unwrap(),
        value: 2_000_000,
        token_amount: 525_000_000_000_000,
        commitment: hex::decode("0300000011090500ffff001d").unwrap(),
    };
    assert_ne!(retired_covenant().lock_hash, deployed_covenant().lock_hash);
    let refused = build_win_claim(
        &deployed_covenant(),
        &deployment,
        &win,
        &VaultPoint {
            txid: RETIRED_GENESIS_TXID.into(),
            vout: 3,
        },
        &vault,
        &[RETIRED_PAYOUT_SCRIPT.into()],
        &[RETIRED_DONATION_SCRIPT.into()],
        1,
    );
    let Err(ClaimError::Invalid(message)) = refused else {
        panic!("the win was taken: {refused:?}");
    };
    assert!(
        message.starts_with("the covenant refuses this claim"),
        "{message}"
    );
}

#[test]
fn real_win_against_another_thread_state_is_invalid() {
    let win = parse_win(LIVE_WIN, CATEGORY_WIRE).unwrap().unwrap();
    let deployment = json!({
        "network": "chipnet", "threads": 4, "supply_per_thread": "525000000000000", "first_reward": "5000000000",
        "category": CATEGORY_DISPLAY,
    });
    let vault = Vault {
        category: hex::decode(CATEGORY_DISPLAY).unwrap(),
        value: 2_000_000,
        token_amount: 525_000_000_000_000,
        commitment: hex::decode("020000002e130600ffff001d").unwrap(),
    };
    let refused = build_win_claim(
        &deployed_covenant(),
        &deployment,
        &win,
        &VaultPoint {
            txid: GENESIS_TXID.into(),
            vout: 2,
        },
        &vault,
        &[PAYOUT_SCRIPT.into()],
        &[DONATION_SCRIPT.into(), FEE_SCRIPT.into()],
        1,
    );
    let Err(ClaimError::Invalid(message)) = refused else {
        panic!("the win was taken: {refused:?}");
    };
    assert!(
        message.starts_with("the covenant refuses this claim"),
        "{message}"
    );
}

#[test]
fn real_win_against_another_state_of_the_same_thread_is_invalid() {
    let win = parse_win(LIVE_WIN, CATEGORY_WIRE).unwrap().unwrap();
    let deployment = json!({
        "network": "chipnet", "threads": 4, "supply_per_thread": "525000000000000", "first_reward": "5000000000",
        "category": CATEGORY_DISPLAY,
    });
    let vault = Vault {
        category: hex::decode(CATEGORY_DISPLAY).unwrap(),
        value: 2_000_000,
        token_amount: 525_000_000_000_000,
        commitment: hex::decode("000000002f130600ffff001d").unwrap(),
    };
    let refused = build_win_claim(
        &deployed_covenant(),
        &deployment,
        &win,
        &VaultPoint {
            txid: GENESIS_TXID.into(),
            vout: 0,
        },
        &vault,
        &[PAYOUT_SCRIPT.into()],
        &[DONATION_SCRIPT.into(), FEE_SCRIPT.into()],
        1,
    );
    let Err(ClaimError::Invalid(message)) = refused else {
        panic!("the win was taken: {refused:?}");
    };
    assert!(
        message.starts_with("the covenant refuses this claim"),
        "{message}"
    );
}

/// A top-up moves the vault to another outpoint with more satoshis and leaves
/// its state alone, so a win from before it still claims.
#[test]
fn real_win_can_claim_a_topped_up_vault_with_the_same_commitment() {
    let win = parse_win(LIVE_WIN, CATEGORY_WIRE).unwrap().unwrap();
    let deployment = json!({
        "network": "chipnet", "threads": 4, "supply_per_thread": "525000000000000", "first_reward": "5000000000",
        "category": CATEGORY_DISPLAY,
    });
    let vault = Vault {
        category: hex::decode(CATEGORY_DISPLAY).unwrap(),
        value: 3_000_000,
        token_amount: 525_000_000_000_000,
        commitment: hex::decode("000000002e130600ffff001d").unwrap(),
    };
    let claim = build_win_claim(
        &deployed_covenant(),
        &deployment,
        &win,
        &VaultPoint {
            txid: "aa".repeat(32),
            vout: 0,
        },
        &vault,
        &[PAYOUT_SCRIPT.into()],
        &[DONATION_SCRIPT.into(), FEE_SCRIPT.into()],
        1,
    )
    .unwrap();
    let transaction =
        decode_transaction_bch(&hex::decode(claim["hex"].as_str().unwrap()).unwrap()).unwrap();
    assert_eq!(transaction.inputs[0].outpoint_index, 0);
    assert_eq!(
        transaction.inputs[0].outpoint_transaction_hash,
        vec![0xaa; 32]
    );
    assert_eq!(claim["next_state"], "000000004b130600a5fa001d");
    assert_ne!(claim["txid"], FIRST_CLAIM_TXID);
}

#[test]
fn underfunded_vault_still_drops_a_win_committed_to_another_state() {
    let win = parse_win(LIVE_WIN, CATEGORY_WIRE).unwrap().unwrap();
    let deployment = json!({
        "network":"chipnet", "threads":4, "supply_per_thread": "525000000000000", "first_reward": "5000000000",
        "category":CATEGORY_DISPLAY,
    });
    let vault = Vault {
        category: hex::decode(CATEGORY_DISPLAY).unwrap(),
        value: 800,
        token_amount: 525_000_000_000_000,
        commitment: hex::decode("000000002f130600ffff001d").unwrap(),
    };
    let error = build_win_claim(
        &deployed_covenant(),
        &deployment,
        &win,
        &VaultPoint {
            txid: GENESIS_TXID.into(),
            vout: 0,
        },
        &vault,
        &[PAYOUT_SCRIPT.into()],
        &[DONATION_SCRIPT.into(), FEE_SCRIPT.into()],
        1,
    )
    .unwrap_err();
    assert!(matches!(error, ClaimError::Invalid(reason) if reason.contains("proof commitment")));
}

/// A vault of the retired covenant could get tokens back in a trade, so a win
/// waited for it, but only a win committed to the vault's state.
#[test]
fn depleted_token_reserve_still_drops_a_win_committed_to_another_state() {
    let win = parse_win(RETIRED_WIN, RETIRED_CATEGORY_WIRE)
        .unwrap()
        .unwrap();
    let deployment = json!({
        "network":"chipnet", "threads":4, "supply_per_thread": "525000000000000", "first_reward": "5000000000",
        "category":RETIRED_CATEGORY_DISPLAY,
    });
    let vault = Vault {
        category: hex::decode(RETIRED_CATEGORY_DISPLAY).unwrap(),
        value: 2_000_000,
        token_amount: 0,
        commitment: hex::decode("0300000012090500ffff001dba7d451a").unwrap(),
    };
    let error = build_win_claim(
        &retired_covenant(),
        &deployment,
        &win,
        &VaultPoint {
            txid: RETIRED_GENESIS_TXID.into(),
            vout: 3,
        },
        &vault,
        &[RETIRED_PAYOUT_SCRIPT.into()],
        &[RETIRED_DONATION_SCRIPT.into()],
        1,
    )
    .unwrap_err();
    assert!(matches!(error, ClaimError::Invalid(reason) if reason.contains("proof commitment")));
}

/// Nothing puts tokens back into a vault of the covenant on the chain. Its
/// emission is over once they are gone, so the claimer drops the win instead
/// of waiting.
#[test]
fn a_vault_without_tokens_drops_a_win_committed_to_its_state() {
    let win = parse_win(LIVE_WIN, CATEGORY_WIRE).unwrap().unwrap();
    let deployment = json!({
        "network":"chipnet", "threads":4, "supply_per_thread": "525000000000000", "first_reward": "5000000000",
        "category":CATEGORY_DISPLAY,
    });
    let vault = Vault {
        category: hex::decode(CATEGORY_DISPLAY).unwrap(),
        value: 2_000_000,
        token_amount: 0,
        commitment: hex::decode("000000002e130600ffff001d").unwrap(),
    };
    let error = build_win_claim(
        &deployed_covenant(),
        &deployment,
        &win,
        &VaultPoint {
            txid: GENESIS_TXID.into(),
            vout: 0,
        },
        &vault,
        &[PAYOUT_SCRIPT.into()],
        &[DONATION_SCRIPT.into(), FEE_SCRIPT.into()],
        1,
    )
    .unwrap_err();
    assert!(matches!(error, ClaimError::Invalid(reason) if reason.contains("emission is over")));
}
