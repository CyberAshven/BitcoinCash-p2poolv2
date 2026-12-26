// SPDX-FileCopyrightText: 2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Complete spends and attacks, enforced by the standard BCH 2026 VM.
mod test_utils;

use libauth::{Input, NonFungibleTokenCapability, Output, Token};
use p2poolv2_safa::{self as safa, Outpoint, Shares, State, Vault};
use test_utils::{
    headers::{CHIPNET_AROUND_ACTIVATION, MAINNET_PAIRS},
    *,
};

#[test]
fn claim_without_split_pays_whole_reward() {
    let scenario = default_scenario();
    let claim = &scenario.claim;
    accepts(claim);
    assert_eq!(claim.transaction.outputs.len(), 2);
    assert_eq!(token(&claim.transaction.outputs[1]).amount, 1_000_000);
    assert_eq!(claim.transaction.outputs[1].value_satoshis, 800);
    assert_eq!(
        token(&claim.transaction.outputs[0]).amount,
        scenario.vault.token_amount - 1_000_000
    );
    assert_eq!(
        claim.transaction.outputs[0].value_satoshis,
        scenario.vault.value - claim.fee - 800
    );
    assert_eq!(claim.fee, claim.plan.size_bound as u64);
    assert!(claim.size <= claim.plan.size_bound);
    assert_eq!(
        safa::decode_state(
            &token(&claim.transaction.outputs[0])
                .nft
                .as_ref()
                .unwrap()
                .commitment
        )
        .unwrap(),
        State {
            thread: 1,
            height: block_height(),
            target_bits: claim.plan.target_bits,
            switch_height: 332_450,
            ref_bits: None
        }
    );
}
#[test]
fn golden_split_claim_pays_pickaxe_amounts_and_scripts() {
    let scenario = scenario(ScenarioOptions {
        covenant: covenant(),
        split: Some(split()),
        ..Default::default()
    })
    .unwrap();
    let claim = &scenario.claim;
    accepts(claim);
    assert_eq!(claim.transaction.outputs.len(), 4);
    assert_eq!(token(&claim.transaction.outputs[1]).amount, 980100);
    assert_eq!(claim.transaction.outputs[1].value_satoshis, 800);
    assert_eq!(claim.transaction.outputs[1].locking_bytecode, p2pkh(0x12));
    assert_eq!(token(&claim.transaction.outputs[2]).amount, 10000);
    assert_eq!(claim.transaction.outputs[2].value_satoshis, 800);
    assert_eq!(claim.transaction.outputs[2].locking_bytecode, p2pkh(0xd0));
    assert_eq!(token(&claim.transaction.outputs[3]).amount, 9900);
    assert_eq!(claim.transaction.outputs[3].value_satoshis, 800);
    assert_eq!(claim.transaction.outputs[3].locking_bytecode, p2pkh(0xfe));
    assert!(claim.size <= claim.plan.size_bound);
}
#[test]
fn whole_donation_still_binds_payout_hash() {
    let mut donation = split();
    donation.donation_bps = 10000;
    donation.fee_bps = 0;
    donation.fee_locking_bytecode.clear();
    let scenario = scenario(ScenarioOptions {
        covenant: covenant(),
        split: Some(donation),
        ..Default::default()
    })
    .unwrap();
    accepts(&scenario.claim);
    assert_eq!(scenario.claim.transaction.outputs.len(), 2);
    assert_eq!(
        token(&scenario.claim.transaction.outputs[1]).amount,
        1_000_000
    );
    let mut changed = scenario.claim.clone();
    set_unlock(
        &mut changed,
        &scenario.covenant,
        &scenario.claim.plan.preimage,
        &safa::hash256(&p2pkh(0x99)),
        scenario.claim.plan.target_bits,
        &scenario.proof,
    );
    refuses(&changed);
}
#[test]
fn small_donation_is_paid_and_the_fee_counts_after_it() {
    // With no market there is no price to call a share too small: 0.99%
    // of the reward is paid, and the fee is taken from what it left.
    let mut small = split();
    small.donation_bps = 99;
    small.fee_bps = 200;
    let scenario = scenario(ScenarioOptions {
        split: Some(small),
        ..Default::default()
    })
    .unwrap();
    accepts(&scenario.claim);
    assert_eq!(
        scenario.claim.plan.shares,
        Shares {
            miner: 970298,
            donation: 9900,
            fee: 19802
        }
    );
    assert_eq!(scenario.claim.transaction.outputs.len(), 4);
    assert_eq!(
        scenario.claim.transaction.outputs[2].locking_bytecode,
        p2pkh(0xd0)
    );
    let mut kept = scenario.claim.clone();
    kept.transaction.outputs.remove(2);
    token_mut(&mut kept.transaction.outputs[1]).amount += 9900;
    kept.transaction.outputs[0].value_satoshis += 800;
    refuses(&kept);
    let mut grown = scenario.claim.clone();
    token_mut(&mut grown.transaction.outputs[1]).amount -= 1;
    token_mut(&mut grown.transaction.outputs[3]).amount += 1;
    refuses(&grown);
}

macro_rules! claim_attack {
    ($name:ident,$edit:expr) => {
        #[test]
        fn $name() {
            let mut claim = default_scenario().claim;
            $edit(&mut claim);
            refuses(&claim);
        }
    };
}
claim_attack!(
    miner_cannot_receive_extra_token,
    |claim: &mut safa::BuiltClaim| {
        token_mut(&mut claim.transaction.outputs[0]).amount -= 1;
        token_mut(&mut claim.transaction.outputs[1]).amount += 1;
    }
);
claim_attack!(
    miner_cannot_receive_extra_satoshi,
    |claim: &mut safa::BuiltClaim| {
        claim.transaction.outputs[0].value_satoshis -= 1;
        claim.transaction.outputs[1].value_satoshis += 1;
    }
);
claim_attack!(claim_cannot_add_output, |claim: &mut safa::BuiltClaim| {
    claim.transaction.outputs.push(Output {
        locking_bytecode: vec![0x6a, b'x'],
        value_satoshis: 0,
        token: None,
    })
});
claim_attack!(
    claim_cannot_add_sponsor_input,
    |claim: &mut safa::BuiltClaim| {
        claim.source_outputs.push(Output {
            locking_bytecode: vec![0x51],
            value_satoshis: 100000,
            token: None,
        });
        claim.transaction.inputs.push(Input {
            outpoint_transaction_hash: safa::hash256(b"sponsor"),
            outpoint_index: 0,
            sequence_number: 0xffff_fffe,
            unlocking_bytecode: vec![],
        });
    }
);
claim_attack!(
    vault_cannot_move_to_another_lock,
    |claim: &mut safa::BuiltClaim| claim.transaction.outputs[0].locking_bytecode = p2pkh(0x99)
);
claim_attack!(
    vault_nft_cannot_become_immutable,
    |claim: &mut safa::BuiltClaim| token_mut(&mut claim.transaction.outputs[0])
        .nft
        .as_mut()
        .unwrap()
        .capability = NonFungibleTokenCapability::None
);
claim_attack!(
    vault_nft_cannot_move_to_miner,
    |claim: &mut safa::BuiltClaim| {
        let first = claim.transaction.outputs[0].token.take();
        let second = claim.transaction.outputs[1].token.take();
        claim.transaction.outputs[0].token = second;
        claim.transaction.outputs[1].token = first;
    }
);
claim_attack!(
    proof_cannot_claim_another_thread,
    |claim: &mut safa::BuiltClaim| {
        *commitment_mut(&mut claim.source_outputs[0]) = safa::encode_state(&State {
            thread: 2,
            height: block_height() - 10,
            target_bits: 0x2000_ffff,
            switch_height: 332_450,
            ref_bits: None,
        })
        .unwrap();
        commitment_mut(&mut claim.transaction.outputs[0])[0] = 2;
    }
);
claim_attack!(
    proof_cannot_claim_another_category,
    |claim: &mut safa::BuiltClaim| {
        let foreign = safa::hash256(b"another category");
        token_mut(&mut claim.source_outputs[0]).category = foreign.clone();
        token_mut(&mut claim.transaction.outputs[0]).category = foreign.clone();
        token_mut(&mut claim.transaction.outputs[1]).category = foreign;
    }
);
claim_attack!(
    next_state_thread_cannot_change,
    |claim: &mut safa::BuiltClaim| commitment_mut(&mut claim.transaction.outputs[0])[0] ^= 1
);
claim_attack!(
    next_state_height_cannot_change,
    |claim: &mut safa::BuiltClaim| commitment_mut(&mut claim.transaction.outputs[0])[4] ^= 1
);
claim_attack!(
    next_state_target_cannot_change,
    |claim: &mut safa::BuiltClaim| commitment_mut(&mut claim.transaction.outputs[0])[8] ^= 1
);
claim_attack!(twenty_byte_state_refused, |claim: &mut safa::BuiltClaim| {
    commitment_mut(&mut claim.source_outputs[0]).extend_from_slice(&block_bits().to_le_bytes());
    commitment_mut(&mut claim.transaction.outputs[0])
        .extend_from_slice(&block_bits().to_le_bytes());
});
claim_attack!(twelve_byte_state_refused, |claim: &mut safa::BuiltClaim| {
    commitment_mut(&mut claim.source_outputs[0]).truncate(12);
    commitment_mut(&mut claim.transaction.outputs[0]).truncate(12);
});
claim_attack!(
    cltv_refuses_early_locktime,
    |claim: &mut safa::BuiltClaim| claim.transaction.locktime = block_height() - 1
);
claim_attack!(
    cltv_refuses_time_locktime,
    |claim: &mut safa::BuiltClaim| claim.transaction.locktime = 1700000000
);
claim_attack!(
    cltv_refuses_final_sequence,
    |claim: &mut safa::BuiltClaim| claim.transaction.inputs[0].sequence_number = u32::MAX
);

#[test]
fn theft_cannot_redirect_miner_even_with_matching_payout_hash() {
    let scenario = scenario(ScenarioOptions {
        split: Some(split()),
        ..Default::default()
    })
    .unwrap();
    let mut changed = scenario.claim.clone();
    changed.transaction.outputs[1].locking_bytecode = p2pkh(0x99);
    refuses(&changed);
    set_unlock(
        &mut changed,
        &scenario.covenant,
        &scenario.claim.plan.preimage,
        &safa::hash256(&p2pkh(0x99)),
        scenario.claim.plan.target_bits,
        &scenario.proof,
    );
    refuses(&changed);
}
macro_rules! split_attack {
    ($name:ident,$edit:expr) => {
        #[test]
        fn $name() {
            let mut split = split();
            split.fee_bps = 200;
            let mut claim = scenario(ScenarioOptions {
                covenant: covenant(),
                split: Some(split),
                ..Default::default()
            })
            .unwrap()
            .claim;
            accepts(&claim);
            $edit(&mut claim);
            refuses(&claim);
        }
    };
}
split_attack!(
    donation_cannot_be_redirected,
    |claim: &mut safa::BuiltClaim| claim.transaction.outputs[2].locking_bytecode = p2pkh(0x99)
);
split_attack!(
    donation_and_fee_cannot_swap,
    |claim: &mut safa::BuiltClaim| claim.transaction.outputs.swap(2, 3)
);
split_attack!(
    miner_cannot_keep_donation,
    |claim: &mut safa::BuiltClaim| {
        let donation = token(&claim.transaction.outputs[2]).amount;
        token_mut(&mut claim.transaction.outputs[1]).amount += donation;
        claim.transaction.outputs.remove(2);
        claim.transaction.outputs[0].value_satoshis += 800;
    }
);
split_attack!(
    fee_token_cannot_move_to_donation,
    |claim: &mut safa::BuiltClaim| {
        token_mut(&mut claim.transaction.outputs[2]).amount += 1;
        token_mut(&mut claim.transaction.outputs[3]).amount -= 1;
    }
);
split_attack!(
    donation_cannot_get_801_satoshis,
    |claim: &mut safa::BuiltClaim| {
        claim.transaction.outputs[2].value_satoshis += 1;
        claim.transaction.outputs[0].value_satoshis -= 1;
    }
);
split_attack!(
    fee_cannot_use_foreign_tokens,
    |claim: &mut safa::BuiltClaim| token_mut(&mut claim.transaction.outputs[3]).category =
        safa::hash256(b"foreign tokens")
);
#[test]
fn split_preimage_cannot_be_withheld() {
    let scenario = scenario(ScenarioOptions {
        covenant: covenant(),
        split: Some(split()),
        ..Default::default()
    })
    .unwrap();
    let mut changed = scenario.claim.clone();
    set_unlock(
        &mut changed,
        &scenario.covenant,
        &[],
        &scenario.claim.plan.payout_hash,
        scenario.claim.plan.target_bits,
        &scenario.proof,
    );
    refuses(&changed);
}
#[test]
fn split_preimage_cannot_be_rewritten() {
    let mut split = split();
    split.fee_bps = 200;
    let scenario = scenario(ScenarioOptions {
        covenant: covenant(),
        split: Some(split),
        ..Default::default()
    })
    .unwrap();
    let mut changed = scenario.claim.clone();
    changed.transaction.outputs[2].locking_bytecode = p2pkh(0x99);
    let preimage = safa::split_preimage(&safa::SplitCommitment {
        donation_bps: 100,
        donation_hash: safa::hash256(&p2pkh(0x99)),
        fee_bps: 200,
        fee_hash: safa::hash256(&p2pkh(0xfe)),
    })
    .unwrap();
    set_unlock(
        &mut changed,
        &scenario.covenant,
        &preimage,
        &scenario.claim.plan.payout_hash,
        scenario.claim.plan.target_bits,
        &scenario.proof,
    );
    refuses(&changed);
}

#[test]
fn bitcoin_nbits_refused_even_with_token_work() {
    refuses(
        &scenario(ScenarioOptions {
            bits: 0x1703_0ecd,
            ..Default::default()
        })
        .unwrap()
        .claim,
    );
}
#[test]
fn almost_pow_limit_is_not_allowance() {
    refuses(
        &scenario(ScenarioOptions {
            bits: 0x1d00_fffe,
            ..Default::default()
        })
        .unwrap()
        .claim,
    );
}
#[test]
fn chipnet_minimum_difficulty_is_allowed() {
    accepts(
        &scenario(ScenarioOptions {
            bits: 0x1d00_ffff,
            ..Default::default()
        })
        .unwrap()
        .claim,
    );
}
/// A claim on one of the real chipnet blocks around the one-minute
/// activation, with its height, time and nBits.
fn chipnet_block_claim(covenant: safa::Covenant, height: u32) -> ScenarioOptions {
    let (height, time, bits) = CHIPNET_AROUND_ACTIVATION
        .into_iter()
        .find(|block| block.0 == height)
        .unwrap();
    let mut options = ScenarioOptions {
        covenant,
        height,
        time,
        bits,
        ..Default::default()
    };
    options.state.height = height - 10;
    options
}
macro_rules! chipnet_claim {
    ($name:ident,$covenant:expr,$height:expr,$locktime:expr,$accepted:expr) => {
        #[test]
        fn $name() {
            let claim = scenario(ScenarioOptions {
                locktime: $locktime,
                ..chipnet_block_claim($covenant, $height)
            })
            .unwrap()
            .claim;
            if $accepted {
                accepts(&claim);
            } else {
                refuses(&claim);
            }
        }
    };
}
// A whole claim on the last ten-minute chipnet block and on one-minute
// blocks that carry ASERT's own nBits, locked as the builder locks it: the
// band counts the parent's ticks, so they pass.
chipnet_claim!(
    claim_on_the_last_ten_minute_chipnet_block_passes,
    covenant(),
    332_450,
    None,
    true
);
chipnet_claim!(
    claim_on_the_first_asert_one_minute_chipnet_block_passes,
    covenant(),
    332_452,
    None,
    true
);
chipnet_claim!(
    claim_on_a_later_one_minute_chipnet_block_passes,
    covenant(),
    332_460,
    None,
    true
);
// The covenant deployed on chipnet on 2026-10-29 counts every block as ten
// minutes: it locks a claim to its coinbase's block height and eases the
// target by the blocks since the state. With the lock and leaf it expects,
// it takes a claim on the last ten-minute block and on a minimum-difficulty
// block after it, and refuses one on blocks 332,452 and 332,460, whose
// nBits it finds more than eight times too easy: the band is the only
// check those claims fail.
macro_rules! deployed_claim {
    ($name:ident,$height:expr,$accepted:expr) => {
        #[test]
        fn $name() {
            let mut options = chipnet_block_claim(deployed_covenant(), $height);
            options.state.switch_height = 0;
            options.state.ref_bits = Some(options.bits);
            // Ten blocks since the state, each eased as a ten-minute block,
            // in the leaf and in the next state.
            let blocks = $height - options.state.height;
            let target_bits = safa::legacy_claim_target_bits(
                options.state.target_bits,
                600 * u64::from(blocks),
                options.covenant.threads,
            )
            .unwrap();
            let options = ScenarioOptions {
                locktime: Some($height),
                leaf_target_bits: Some(target_bits),
                ..options
            };
            let mut claim = scenario(options).unwrap().claim;
            let mut next_state = claim.plan.next_state.clone();
            next_state[8..12].copy_from_slice(&target_bits.to_le_bytes());
            *commitment_mut(&mut claim.transaction.outputs[0]) = next_state;
            if $accepted {
                accepts(&claim);
            } else {
                refuses(&claim);
            }
        }
    };
}
deployed_claim!(
    deployed_covenant_takes_a_claim_on_the_last_ten_minute_block,
    332_450,
    true
);
deployed_claim!(
    deployed_covenant_takes_a_minimum_difficulty_claim_after_the_switch,
    332_451,
    true
);
deployed_claim!(
    deployed_covenant_refuses_a_claim_on_the_first_asert_one_minute_block,
    332_452,
    false
);
deployed_claim!(
    deployed_covenant_refuses_a_claim_on_a_later_one_minute_block,
    332_460,
    false
);
/// A claim is locked to its coinbase block's ticks in the 600-tick units of
/// a lock height, rounded up: block 332,460 is ten one-minute blocks past
/// the switch, one unit, so its lock height is 332,451. A later lock, such
/// as the block height, passes too; one unit early does not.
#[test]
fn claim_on_a_one_minute_block_locks_to_its_ticks() {
    let claim = scenario(chipnet_block_claim(covenant(), 332_460))
        .unwrap()
        .claim;
    assert_eq!(claim.transaction.locktime, 332_451);
    accepts(&claim);
    let mut later = claim.clone();
    later.transaction.locktime = 332_460;
    accepts(&later);
    let mut early = claim;
    early.transaction.locktime = 332_450;
    refuses(&early);
}
/// The next block starts another unit: block 332,461 locks to 332,452, and
/// block 332,460's lock is too early for it.
#[test]
fn claim_on_the_next_units_first_block_needs_the_next_lock_height() {
    let options = ScenarioOptions {
        height: 332_461,
        ..chipnet_block_claim(covenant(), 332_460)
    };
    let claim = scenario(options).unwrap().claim;
    assert_eq!(claim.transaction.locktime, 332_452);
    accepts(&claim);
    let mut early = claim;
    early.transaction.locktime = 332_451;
    refuses(&early);
}
#[test]
fn builder_refuses_a_lock_below_the_coinbase_blocks() {
    let error = scenario(ScenarioOptions {
        locktime: Some(332_450),
        ..chipnet_block_claim(covenant(), 332_460)
    })
    .err()
    .unwrap();
    assert!(error.contains("at or above 332451"), "{error}");
}
macro_rules! out_of_band_after_four_weeks_refused {
    ($name:ident,$delta:expr,$bits:expr) => {
        #[test]
        fn $name() {
            let mut options = ScenarioOptions {
                bits: $bits,
                ..Default::default()
            };
            options.state.height = block_height() - $delta;
            let scenario = scenario(options).unwrap();
            refuses(&scenario.claim);
        }
    };
}
out_of_band_after_four_weeks_refused!(
    fallback_dropped_exact_sixteenth_after_4032_refused,
    4032,
    0x1b04_04cb
);
out_of_band_after_four_weeks_refused!(
    fallback_dropped_reference_after_4032_refused,
    4032,
    0x1b40_4cb0
);
out_of_band_after_four_weeks_refused!(
    fallback_dropped_sixteenth_at_4031_refused,
    4031,
    0x1b04_04cb
);
out_of_band_after_four_weeks_refused!(
    fallback_dropped_reference_at_4031_refused,
    4031,
    0x1b40_4cb0
);
out_of_band_after_four_weeks_refused!(fallback_dropped_below_sixteenth_refused, 4032, 0x1b04_04ca);
out_of_band_after_four_weeks_refused!(fallback_dropped_after_100000_refused, 100000, 0x1b40_4cb0);
#[test]
fn fallback_cases_fail_normal_band() {
    assert!(!safa::asert_band_ok("chipnet", 0x1b40_4cb0, block_time(), block_height()).unwrap());
    assert!(!safa::asert_band_ok("chipnet", 0x1b04_04cb, block_time(), block_height()).unwrap());
    assert!(!safa::asert_band_ok("chipnet", 0x1b04_04ca, block_time(), block_height()).unwrap());
}

macro_rules! mainnet_claim {
    ($name:ident,$bits:expr,$accepted:expr) => {
        #[test]
        fn $name() {
            let pair = MAINNET_PAIRS[8];
            let mut options = ScenarioOptions {
                covenant: safa::create_covenant("mainnet", 4, TEST_EMISSION).unwrap(),
                height: pair.0 + 1,
                time: header_time(pair.2),
                bits: $bits,
                ..Default::default()
            };
            options.state.height = pair.0 - 9;
            options.state.switch_height = 0;
            let scenario = scenario(options).unwrap();
            if $accepted {
                accepts(&scenario.claim);
            } else {
                refuses(&scenario.claim);
            }
        }
    };
}
mainnet_claim!(mainnet_claim_real_nbits, 0x1802_3101, true);
mainnet_claim!(mainnet_claim_refuses_pow_limit, 0x1d00_ffff, false);
mainnet_claim!(mainnet_claim_refuses_bitcoin_nbits, 0x1703_0ecd, false);
#[test]
fn reused_height_refused() {
    refuses(&raw_claim(
        block_height(),
        block_height(),
        block_bits(),
        block_height(),
        p2pkh(0x12),
    ));
}
#[test]
fn older_height_refused() {
    refuses(&raw_claim(
        block_height() + 5,
        block_height(),
        block_bits(),
        block_height(),
        p2pkh(0x12),
    ));
}
#[test]
fn one_newer_height_passes() {
    accepts(&raw_claim(
        block_height() - 1,
        block_height(),
        block_bits(),
        block_height(),
        p2pkh(0x12),
    ));
}
#[test]
fn claimed_proof_cannot_replay_and_successor_claim_passes() {
    let first = default_scenario();
    accepts(&first.claim);
    let vault = first.claim.transaction.outputs[0].clone();
    let commitment = &token(&vault).nft.as_ref().unwrap().commitment;
    let next = scenario(ScenarioOptions {
        state: safa::decode_state(commitment).unwrap(),
        value: vault.value_satoshis,
        token_amount: token(&vault).amount,
        height: block_height() + 1,
        time: block_time() + 600,
        ..Default::default()
    })
    .unwrap();
    accepts(&next.claim);
    let mut replay = first.claim.clone();
    replay.source_outputs = vec![vault.clone()];
    token_mut(&mut replay.transaction.outputs[0]).amount = token(&vault).amount - 1_000_000;
    replay.transaction.outputs[0].value_satoshis = vault.value_satoshis - first.claim.fee - 800;
    refuses(&replay);
}
#[test]
fn cltv_allows_later_height() {
    let mut claim = default_scenario().claim;
    claim.transaction.locktime = block_height() + 100;
    accepts(&claim);
}
#[test]
fn time_domain_coinbase_height_refused_even_if_asert_passes() {
    let height = 500_000_001;
    assert!(safa::asert_band_ok("chipnet", 0x0101_0000, block_time(), height).unwrap());
    refuses(&raw_claim(
        block_height() - 10,
        height,
        0x0101_0000,
        height,
        p2pkh(0x12),
    ));
}
#[test]
fn default_builder_keeps_800_while_covenant_permits_zero_vault_and_outputs() {
    let sizing = default_scenario();
    let exact = sizing.claim.fee + 1600;
    let scenario = scenario(ScenarioOptions {
        value: exact,
        ..Default::default()
    })
    .unwrap();
    assert_eq!(scenario.claim.transaction.outputs[0].value_satoshis, 800);
    accepts(&scenario.claim);
    // The default builder keeps the 2026 relay safety floor.
    assert!(
        test_utils::scenario(ScenarioOptions {
            value: exact - 1,
            ..Default::default()
        })
        .is_err()
    );
    // The covenant accepts 799 satoshis (still above 2026 dust of 744) and
    // 0 satoshis in the surviving vault, 0-satoshi share outputs, and
    // 0-satoshi claim fee under consensus rules (while 2026 relay policy
    // enforces dust).
    let mut below_default = scenario.claim.clone();
    below_default.transaction.outputs[0].value_satoshis = 799;
    accepts(&below_default);

    let zero_vault = Vault {
        value: 0,
        ..scenario.vault.clone()
    };
    let outpoint = Outpoint {
        txid: safa::hash256(b"vault outpoint"),
        vout: 0,
    };
    let zero_claim = safa::build_claim_with_options(
        &scenario.covenant,
        &outpoint,
        &zero_vault,
        &p2pkh(0x12),
        None,
        None,
        &scenario.proof,
        safa::ClaimBuildOptions {
            fee_sats: 0,
            output_sats: 0,
            min_vault_sats: 0,
        },
        None,
    )
    .unwrap();
    assert_eq!(zero_claim.transaction.outputs[0].value_satoshis, 0);
    assert_eq!(zero_claim.transaction.outputs[1].value_satoshis, 0);
    assert!(nonstandard(&zero_claim).is_ok());
    assert!(
        safa::verify_transaction(&zero_claim.transaction, &zero_claim.source_outputs)
            .unwrap_err()
            .contains("dust")
    );

    // Mixed share output values (0, 800, 1) accumulate exact paid satoshis;
    // one extra satoshi taken from the vault or given to an output fails.
    let split_scenario = test_utils::scenario(ScenarioOptions {
        split: Some(split()),
        ..Default::default()
    })
    .unwrap();
    let mut mixed = split_scenario.claim.clone();
    mixed.transaction.outputs[1].value_satoshis = 0;
    mixed.transaction.outputs[2].value_satoshis = 800;
    mixed.transaction.outputs[3].value_satoshis = 1;
    mixed.transaction.outputs[0].value_satoshis = split_scenario.vault.value - mixed.fee - 801;
    assert!(nonstandard(&mixed).is_ok());

    let mut over_miner = mixed.clone();
    over_miner.transaction.outputs[1].value_satoshis = 801;
    over_miner.transaction.outputs[0].value_satoshis -= 801;
    assert!(nonstandard(&over_miner).is_err());

    let mut shaved = mixed.clone();
    shaved.transaction.outputs[2].value_satoshis = 799;
    shaved.transaction.outputs[0].value_satoshis += 1;
    assert!(nonstandard(&shaved).is_ok());
}
#[test]
fn payout_script_length_35_is_maximum() {
    let payout = [&[0xaa, 0x20][..], &[0x42; 32], &[0x87]].concat();
    assert_eq!(payout.len(), 35);
    let control = raw_claim(
        block_height() - 10,
        block_height(),
        block_bits(),
        block_height(),
        payout,
    );
    accepts(&control);
    assert!(nonstandard(&control).is_ok());
    let long = vec![0x51; 36];
    assert!(
        nonstandard(&raw_claim(
            block_height() - 10,
            block_height(),
            block_bits(),
            block_height(),
            long.clone()
        ))
        .is_err()
    );
    assert!(
        scenario(ScenarioOptions {
            payout: long.clone(),
            ..Default::default()
        })
        .is_err()
    );
    let mut split = split();
    split.donation_locking_bytecode = long;
    assert!(
        scenario(ScenarioOptions {
            split: Some(split),
            ..Default::default()
        })
        .is_err()
    );
}
#[test]
fn claim_fee_rate_one() {
    accepts(&default_scenario().claim);
}
#[test]
fn claim_fee_rate_two() {
    accepts(
        &scenario(ScenarioOptions {
            fee_rate: 2,
            ..Default::default()
        })
        .unwrap()
        .claim,
    );
}
#[test]
fn claim_fee_rate_three() {
    accepts(
        &scenario(ScenarioOptions {
            fee_rate: 3,
            ..Default::default()
        })
        .unwrap()
        .claim,
    );
}
#[test]
fn fee_zero_accepted_and_negative_fee_refused() {
    let scenario = default_scenario();
    let mut zero_fee = scenario.claim.clone();
    zero_fee.transaction.outputs[0].value_satoshis = scenario.vault.value - 800;
    accepts(&zero_fee);
    let mut negative_fee = zero_fee.clone();
    negative_fee.transaction.outputs[0].value_satoshis += 1;
    refuses(&negative_fee);
    // Exact 3 * size_bound accepted; 3 * size_bound + 1 refused.
    let mut max_fee = scenario.claim.clone();
    let max_sats = 3 * scenario.claim.plan.size_bound as u64;
    max_fee.transaction.outputs[0].value_satoshis = scenario.vault.value - 800 - max_sats;
    accepts(&max_fee);
    let mut over_max = max_fee.clone();
    over_max.transaction.outputs[0].value_satoshis -= 1;
    refuses(&over_max);
}
#[test]
fn fee_over_three_times_bound_refused() {
    let mut claim = scenario(ScenarioOptions {
        fee_rate: 3,
        ..Default::default()
    })
    .unwrap()
    .claim;
    claim.transaction.outputs[0].value_satoshis -= 1;
    refuses(&claim);
}
#[test]
fn fee_rate_four_refused_by_builder() {
    assert!(
        scenario(ScenarioOptions {
            fee_rate: 4,
            ..Default::default()
        })
        .is_err()
    );
}
#[test]
fn thread_63_claims_last_thread_and_eases_target() {
    let mut options = ScenarioOptions {
        covenant: safa::create_covenant("chipnet", 63, TEST_EMISSION).unwrap(),
        ..Default::default()
    };
    options.state.thread = 62;
    options.state.height = block_height() - 288;
    let scenario = scenario(options).unwrap();
    assert!(
        safa::expand_token_target(scenario.claim.plan.target_bits)
            .unwrap()
            .cmp(&safa::expand_token_target(0x2000_ffff).unwrap())
            .is_gt()
    );
    accepts(&scenario.claim);
}
#[test]
fn two_threads_back_to_back_claim_hardens_target() {
    let mut options = ScenarioOptions {
        covenant: safa::create_covenant("chipnet", 2, TEST_EMISSION).unwrap(),
        ..Default::default()
    };
    options.state.thread = 0;
    options.state.height = block_height() - 1;
    options.state.target_bits = 0x1f00_ffff;
    let scenario = scenario(options).unwrap();
    accepts(&scenario.claim);
    let expected = safa::claim_target_bits(0x1f00_ffff, 600, 2).unwrap();
    assert_eq!(scenario.claim.plan.target_bits, expected);
    assert_eq!(scenario.claim.plan.next_target_bits, expected);
    assert!(
        safa::expand_token_target(expected)
            .unwrap()
            .cmp(&safa::expand_token_target(0x1f00_ffff).unwrap())
            .is_lt()
    );
}
#[test]
fn chipnet_one_thread_refused() {
    assert!(safa::create_covenant("chipnet", 1, TEST_EMISSION).is_err());
}
#[test]
fn mainnet_one_thread_refused() {
    assert!(safa::create_covenant("mainnet", 1, TEST_EMISSION).is_err());
}
#[test]
fn chipnet_64_threads_refused() {
    assert!(safa::create_covenant("chipnet", 64, TEST_EMISSION).is_err());
}
#[test]
fn chipnet_288_threads_refused() {
    assert!(safa::create_covenant("chipnet", 288, TEST_EMISSION).is_err());
}
#[test]
fn mainnet_64_threads_refused() {
    assert!(safa::create_covenant("mainnet", 64, TEST_EMISSION).is_err());
}
macro_rules! easing_case {
    ($name:ident,$delta:expr) => {
        #[test]
        fn $name() {
            let mut options = ScenarioOptions::default();
            options.state.height = block_height() - $delta;
            options.state.target_bits = 0x1f00_ffff;
            let scenario = scenario(options).unwrap();
            accepts(&scenario.claim);
            let ticks = 600 * u64::from($delta);
            assert_eq!(
                scenario.claim.plan.target_bits,
                safa::claim_target_bits(0x1f00_ffff, ticks, 4).unwrap()
            );
            assert_eq!(
                scenario.claim.plan.next_target_bits,
                safa::next_state_target_bits(0x1f00_ffff, ticks, 4).unwrap()
            );
        }
    };
}
easing_case!(target_eases_after_one, 1u32);
easing_case!(target_eases_after_four, 4u32);
easing_case!(target_eases_after_100, 100u32);
easing_case!(target_eases_after_144, 144u32);
easing_case!(target_eases_after_145, 145u32);
/// A claim on a chipnet header at `height`, dated a minute a block from
/// block 332,460 and carrying the nBits ASERT gives it there, on a state at
/// `state_height`.
fn one_minute_claim(state_height: u32, height: u32) -> ScenarioOptions {
    let (_, time_332_460, _) = CHIPNET_AROUND_ACTIVATION[21];
    let time = (i64::from(time_332_460) + 60 * (i64::from(height) - 332_460)) as u32;
    let bits = safa::get_compact(
        &safa::asert_target("chipnet", height, time)
            .unwrap()
            .unwrap(),
    );
    let mut options = ScenarioOptions {
        height,
        time,
        bits,
        ..Default::default()
    };
    options.state.height = state_height;
    options
}
/// After chipnet's switch SplitCap-ASERT uses ticks, 60 a block: the claim
/// target is uncapped while the next state caps `dt` at 86,400 ticks (1 day).
macro_rules! easing_after_switch {
    ($name:ident,$state_height:expr,$height:expr,$ticks:expr) => {
        #[test]
        fn $name() {
            let chipnet = safa::network_parameters("chipnet").unwrap();
            assert_eq!(chipnet.tick_delta($state_height, $height), Some($ticks));
            let mut options = one_minute_claim($state_height, $height);
            options.state.target_bits = 0x1f00_ffff;
            let scenario = scenario(options).unwrap();
            accepts(&scenario.claim);
            let ticks: u64 = $ticks;
            assert_eq!(
                scenario.claim.plan.target_bits,
                safa::claim_target_bits(0x1f00_ffff, ticks, 4).unwrap()
            );
            assert_eq!(
                scenario.claim.plan.next_target_bits,
                safa::next_state_target_bits(0x1f00_ffff, ticks, 4).unwrap()
            );
        }
    };
}
easing_after_switch!(target_eases_one_minute_block_after, 332_450, 332_451, 60);
easing_after_switch!(
    target_eases_ten_one_minute_blocks_after,
    332_450,
    332_460,
    600
);
easing_after_switch!(
    target_holds_after_threads_times_600_ticks,
    332_450,
    332_490,
    2_400
);
easing_after_switch!(
    target_eases_across_the_switch,
    332_440,
    332_460,
    10 * 600 + 10 * 60
);
easing_after_switch!(
    target_next_state_caps_at_86400_ticks,
    332_450,
    333_890,
    86_400
);
easing_after_switch!(
    target_next_state_caps_one_minute_beyond_86400,
    332_450,
    333_891,
    86_460
);
/// A leaf eased by blocks instead of ticks, as the retired covenant did, is
/// refused: one one-minute block is not a ten-minute block's easing.
#[test]
fn leaf_eased_by_blocks_after_the_switch_is_refused() {
    let mut options = one_minute_claim(332_450, 332_451);
    options.leaf_target_bits = Some(safa::claim_target_bits(0x2000_ffff, 600, 4).unwrap());
    assert_ne!(
        options.leaf_target_bits,
        Some(safa::claim_target_bits(0x2000_ffff, 60, 4).unwrap())
    );
    refuses(&scenario(options).unwrap().claim);
}
macro_rules! token_asert_vm_case {
    ($name:ident,$bits:expr,$dt:expr,$threads:expr) => {
        #[test]
        fn $name() {
            let caller = FunctionCaller::new("chipnet");
            let target = safa::expand_token_target($bits).unwrap();
            let result = ok(caller.call(
                24,
                &[
                    big_numeric(&target),
                    numeric($dt),
                    numeric(i64::from($threads) * 600),
                ],
            ));
            let expected = safa::claim_target_bits($bits, $dt as u64, $threads).unwrap();
            assert_eq!(result[0], uint32(expected));
        }
    };
}
token_asert_vm_case!(token_asert_vm_dt_60, 0x1f00_ffff, 60, 4);
token_asert_vm_case!(token_asert_vm_dt_600, 0x1f00_ffff, 600, 4);
token_asert_vm_case!(token_asert_vm_dt_2340, 0x1f00_ffff, 2_340, 4);
token_asert_vm_case!(token_asert_vm_dt_2400, 0x1f00_ffff, 2_400, 4);
token_asert_vm_case!(token_asert_vm_dt_2460, 0x1f00_ffff, 2_460, 4);
token_asert_vm_case!(token_asert_vm_dt_86399, 0x1f00_ffff, 86_399, 4);
token_asert_vm_case!(token_asert_vm_dt_86400, 0x1f00_ffff, 86_400, 4);
token_asert_vm_case!(token_asert_vm_dt_86401, 0x1f00_ffff, 86_401, 4);
token_asert_vm_case!(token_asert_vm_dt_14d, 0x1c00_ffff, 14 * 86_400, 4);
token_asert_vm_case!(token_asert_vm_hard_clamp, 0x0300_0001, 0, 63);
token_asert_vm_case!(token_asert_vm_easy_clamp, 0x207f_ffff, 86_400, 2);

#[test]
fn leaf_target_exact_and_plus_one_boundary() {
    let exact = default_scenario();
    accepts(&exact.claim);
    let plus_one = exact.claim.plan.target_bits + 1;
    assert!(safa::expand_token_target(plus_one).is_ok());
    refuses(
        &scenario(ScenarioOptions {
            leaf_target_bits: Some(plus_one),
            ..Default::default()
        })
        .unwrap()
        .claim,
    );
}
#[test]
fn stale_harder_leaf_target_accepted_but_next_state_keeps_t_next() {
    let harder = safa::claim_target_bits(0x2000_ffff, 600, 4).unwrap();
    let built = scenario(ScenarioOptions {
        leaf_target_bits: Some(harder),
        ..Default::default()
    })
    .unwrap();
    assert!(
        safa::expand_token_target(harder)
            .unwrap()
            .cmp(&safa::expand_token_target(built.claim.plan.next_target_bits).unwrap())
            .is_lt()
    );
    accepts(&built.claim);
    let mut wrong_state = built.claim.clone();
    let mut state = wrong_state.plan.next_state.clone();
    state[8..12].copy_from_slice(&harder.to_le_bytes());
    *commitment_mut(&mut wrong_state.transaction.outputs[0]) = state;
    refuses(&wrong_state);
}
#[test]
fn outage_above_state_cap_uses_uncapped_claim_and_capped_next_state() {
    let mut at_cap = ScenarioOptions::default();
    at_cap.state.height = block_height() - 144;
    at_cap.state.target_bits = 0x1f00_ffff;
    let built_at_cap = scenario(at_cap).unwrap();
    assert_eq!(
        built_at_cap.claim.plan.target_bits,
        built_at_cap.claim.plan.next_target_bits
    );
    accepts(&built_at_cap.claim);

    let mut options = ScenarioOptions::default();
    options.state.height = block_height() - 145;
    options.state.target_bits = 0x1f00_ffff;
    let built = scenario(options).unwrap();
    let claim_bits = safa::claim_target_bits(0x1f00_ffff, 145 * 600, 4).unwrap();
    let next_bits = safa::next_state_target_bits(0x1f00_ffff, 145 * 600, 4).unwrap();
    assert_ne!(claim_bits, next_bits);
    assert_eq!(built.claim.plan.target_bits, claim_bits);
    assert_eq!(built.claim.plan.next_target_bits, next_bits);
    accepts(&built.claim);
    let mut uncapped_state = built.claim.clone();
    let mut state = uncapped_state.plan.next_state.clone();
    state[8..12].copy_from_slice(&claim_bits.to_le_bytes());
    *commitment_mut(&mut uncapped_state.transaction.outputs[0]) = state;
    refuses(&uncapped_state);
}
#[test]
fn noncanonical_and_five_byte_leaf_bits_are_refused() {
    let built = default_scenario();
    let mut noncanonical = built.claim.clone();
    set_unlock_raw_leaf_bits(
        &mut noncanonical,
        &built.covenant,
        &built.claim.plan.preimage,
        &built.claim.plan.payout_hash,
        &0x2080_0000u32.to_le_bytes(),
        &built.proof,
    );
    refuses(&noncanonical);
    let mut five_byte = built.claim.clone();
    let mut extended = built.claim.plan.target_bits.to_le_bytes().to_vec();
    extended.push(0);
    set_unlock_raw_leaf_bits(
        &mut five_byte,
        &built.covenant,
        &built.claim.plan.preimage,
        &built.claim.plan.payout_hash,
        &extended,
        &built.proof,
    );
    refuses(&five_byte);
}
#[test]
fn header_meeting_t_claim_but_above_leaf_target_is_refused() {
    let harder = 0x2000_0100;
    let mut options = ScenarioOptions::default();
    let vault = Vault {
        category: options.category.clone(),
        value: options.value,
        token_amount: options.token_amount,
        commitment: safa::encode_state(&options.state).unwrap(),
    };
    let mut leaf = safa::claim_leaf(
        &options.covenant,
        &vault,
        &options.payout,
        options.split.as_ref(),
        options.height,
    )
    .unwrap();
    let t_claim = safa::expand_token_target(leaf.target_bits).unwrap();
    let leaf_target = safa::expand_token_target(harder).unwrap();
    assert!(leaf_target.cmp(&t_claim).is_lt());
    leaf.leaf.target_bits = harder;
    leaf.target_bits = harder;
    leaf.leaf_hash = safa::leaf_hash(&leaf.leaf).unwrap();
    let leaves = vec![
        safa::TreeLeaf {
            category: leaf.leaf.category.clone(),
            hash: leaf.leaf_hash.clone(),
        },
        safa::TreeLeaf {
            category: vec![0x30; 32],
            hash: safa::hash256(&[0xa0, 0]),
        },
    ];
    let tree = safa::build_tree(&leaves).unwrap();
    let coinbase = make_coinbase(
        options.height,
        &safa::commitment_output(&tree.root, tree.height, tree.salt),
        &options.payouts,
        None,
    );
    let coinbase_branch = vec![safa::hash256(&[0xbb, 0])];
    let root = safa::coinbase_merkle_root(&coinbase.coinbase, &coinbase_branch);
    let mut header = [
        &0x2000_0000u32.to_le_bytes()[..],
        &[0x55; 32],
        &root,
        &options.time.to_le_bytes(),
        &options.bits.to_le_bytes(),
        &[0; 4],
    ]
    .concat();
    let nonce = (0u32..)
        .find(|nonce| {
            header[76..80].copy_from_slice(&nonce.to_le_bytes());
            let hash = safa::BigInt::from_bytes_le(&safa::hash256(&header));
            hash.cmp(&leaf_target).is_gt() && hash.cmp(&t_claim).is_le()
        })
        .unwrap();
    header[76..80].copy_from_slice(&nonce.to_le_bytes());
    let proof = safa::encode_proof(&safa::Proof {
        header,
        height: tree.height,
        salt: tree.salt,
        aux_branch: tree.branches[0].clone(),
        head: coinbase.head,
        tail: coinbase.tail,
        coinbase_branch,
    })
    .unwrap();
    options.leaf_target_bits = Some(harder);
    let mut claim = safa::build_claim(
        &options.covenant,
        &Outpoint {
            txid: safa::hash256(b"vault outpoint"),
            vout: 0,
        },
        &vault,
        &options.payout,
        None,
        &proof,
        1,
        None,
    )
    .unwrap();
    let preimage = claim.plan.preimage.clone();
    let payout_hash = claim.plan.payout_hash.clone();
    set_unlock(
        &mut claim,
        &options.covenant,
        &preimage,
        &payout_hash,
        harder,
        &proof,
    );
    refuses(&claim);
}
/// After chipnet's switch the 4-week fallback is gone, so out-of-band
/// headers remain refused at 4,032, 40,319, and 40,320 one-minute blocks.
macro_rules! fallback_after_switch_refused {
    ($name:ident,$height:expr) => {
        #[test]
        fn $name() {
            let mut options = ScenarioOptions {
                height: $height,
                bits: 0x1b04_04cb,
                ..Default::default()
            };
            options.state.height = 332_450;
            assert!(!safa::asert_band_ok("chipnet", 0x1b04_04cb, options.time, $height).unwrap());
            let claim = scenario(options).unwrap().claim;
            refuses(&claim);
        }
    };
}
fallback_after_switch_refused!(fallback_dropped_40320_one_minute_blocks_after, 372_770);
fallback_after_switch_refused!(fallback_dropped_40319_one_minute_blocks_after, 372_769);
fallback_after_switch_refused!(fallback_dropped_4032_one_minute_blocks_after, 336_482);
#[test]
fn leaf_cannot_claim_easier_target() {
    refuses(
        &scenario(ScenarioOptions {
            leaf_target_bits: Some(0x207f_ffff),
            ..Default::default()
        })
        .unwrap()
        .claim,
    );
}
#[test]
fn top_up_of_1_satoshi_keeps_the_claim_proof() {
    assert_eq!(safa::TOP_UP_MIN_SATS, 1);
    let scenario = default_scenario();
    let vault = &scenario.claim.source_outputs[0];
    let valid = top_up(vault, safa::TOP_UP_MIN_SATS);
    accepts(&valid);
    let topped = &valid.transaction.outputs[0];
    let claim = safa::build_claim(
        &scenario.covenant,
        &Outpoint {
            txid: safa::hash256(b"topped-up vault"),
            vout: 0,
        },
        &Vault {
            category: category(),
            value: topped.value_satoshis,
            token_amount: token(topped).amount,
            commitment: token(topped).nft.as_ref().unwrap().commitment.clone(),
        },
        &p2pkh(0x12),
        None,
        &scenario.proof,
        1,
        None,
    )
    .unwrap();
    accepts(&claim);
}
#[test]
fn top_up_of_0_satoshis_is_refused() {
    let vault = &default_scenario().claim.source_outputs[0];
    refuses(&top_up(vault, safa::TOP_UP_MIN_SATS - 1));
}
#[test]
fn top_up_cannot_take_satoshis() {
    let vault = &default_scenario().claim.source_outputs[0];
    let mut taking = top_up(vault, safa::TOP_UP_MIN_SATS);
    taking.transaction.outputs[0].value_satoshis = vault.value_satoshis - 1;
    refuses(&taking);
}
#[test]
fn top_up_cannot_take_a_token() {
    let vault = &default_scenario().claim.source_outputs[0];
    let mut taking = top_up(vault, safa::TOP_UP_MIN_SATS);
    token_mut(&mut taking.transaction.outputs[0]).amount -= 1;
    taking.transaction.outputs[1].token = Some(Token {
        category: token(vault).category.clone(),
        amount: 1,
        nft: None,
    });
    refuses(&taking);
}
#[test]
fn top_up_cannot_add_a_token() {
    // The vault's tokens set its reward, so nobody may change them but a claim.
    let vault = &default_scenario().claim.source_outputs[0];
    let mut adding = top_up(vault, safa::TOP_UP_MIN_SATS);
    adding.source_outputs[1].token = Some(Token {
        category: token(vault).category.clone(),
        amount: 1,
        nft: None,
    });
    token_mut(&mut adding.transaction.outputs[0]).amount += 1;
    refuses(&adding);
}
#[test]
fn top_up_cannot_move_the_vault() {
    let vault = &default_scenario().claim.source_outputs[0];
    let mut moving = top_up(vault, safa::TOP_UP_MIN_SATS);
    moving.transaction.outputs[0].locking_bytecode = p2pkh(0x99);
    refuses(&moving);
}
#[test]
fn top_up_at_nonzero_input_index_checks_its_own_output() {
    let scenario = default_scenario();
    let vault = scenario.claim.source_outputs[0].clone();
    let sponsor = Output {
        locking_bytecode: vec![0x51],
        value_satoshis: 100_000,
        token: None,
    };
    let build = |added: u64| {
        let mut vault_out = vault.clone();
        vault_out.value_satoshis += added;
        let change = Output {
            locking_bytecode: vec![0x51],
            value_satoshis: sponsor.value_satoshis - added - 1_000,
            token: None,
        };
        let tx = safa::TransactionCommon {
            version: 2,
            locktime: 0,
            inputs: vec![
                Input {
                    outpoint_transaction_hash: vec![0x22; 32],
                    outpoint_index: 0,
                    sequence_number: 0xffff_ffff,
                    unlocking_bytecode: vec![],
                },
                Input {
                    outpoint_transaction_hash: vec![0x11; 32],
                    outpoint_index: 0,
                    sequence_number: 0xffff_ffff,
                    unlocking_bytecode: safa::top_up_unlocking_bytecode(&scenario.covenant),
                },
            ],
            outputs: vec![change, vault_out],
        };
        (tx, vec![sponsor.clone(), vault.clone()])
    };
    let (ok_tx, ok_src) = build(safa::TOP_UP_MIN_SATS);
    safa::verify_transaction(&ok_tx, &ok_src).unwrap();
    let (zero_tx, zero_src) = build(0);
    assert!(safa::verify_transaction(&zero_tx, &zero_src).is_err());
}
#[test]
fn extreme_tick_delta_clamps_without_overflow() {
    let caller = FunctionCaller::new("chipnet");
    let max_dt = 499_999_998_i64 * 600;
    let easy_target = safa::expand_token_target(0x1f00_ffff).unwrap();
    let easy_bits = ok(caller.call(
        24,
        &[big_numeric(&easy_target), numeric(max_dt), numeric(2_400)],
    ));
    assert_eq!(easy_bits[0], uint32(0x207f_ffff));
    let hard_scaled = ok(caller.call(
        23,
        &[
            big_numeric(&safa::expand_token_target(0x1d00_ffff).unwrap()),
            numeric(-max_dt),
            numeric(21_600),
        ],
    ));
    assert_eq!(stack_number(&hard_scaled[0]), number(0));
    let hard_bits = ok(caller.call(
        24,
        &[big_numeric(&easy_target), numeric(-max_dt), numeric(2_400)],
    ));
    assert_eq!(hard_bits[0], uint32(0x0300_0001));
}
#[test]
fn claim_after_the_last_halving_is_refused() {
    // Era 1 of the test emission pays 500,000; once the first reward is
    // shifted out the covenant and the builder both refuse.
    let half = TEST_EMISSION.supply_per_thread / 2;
    let era_one = scenario(ScenarioOptions {
        token_amount: half,
        ..Default::default()
    })
    .unwrap();
    accepts(&era_one.claim);
    assert_eq!(era_one.claim.plan.reward, 500_000);
    let before_line = scenario(ScenarioOptions {
        token_amount: half + 1,
        ..Default::default()
    })
    .unwrap();
    assert_eq!(before_line.claim.plan.reward, 1_000_000);
    accepts(&before_line.claim);
    let last = TEST_EMISSION.supply_per_thread >> 20;
    assert_eq!(TEST_EMISSION.reward(last + 1), 1);
    assert_eq!(TEST_EMISSION.reward(last), 0);
    let final_era = scenario(ScenarioOptions {
        token_amount: last + 1,
        ..Default::default()
    })
    .unwrap();
    assert_eq!(final_era.claim.plan.reward, 1);
    accepts(&final_era.claim);
    let ended = scenario(ScenarioOptions {
        token_amount: last,
        ..Default::default()
    });
    assert!(ended.is_err());
}
#[test]
fn bitcoin_emission_last_era_fits_the_smallest_claim() {
    // 32 halvings, the most a claim runs: 50 tokens shifted to 1.
    let emission = Emission::BITCOIN_ON_FOUR_THREADS;
    let last = emission.supply_per_thread >> 33;
    let options = |token_amount| ScenarioOptions {
        covenant: safa::create_covenant("chipnet", 4, emission).unwrap(),
        token_amount,
        coinbase_depth: 0,
        ..Default::default()
    };
    let final_era = scenario(options(last + 1)).unwrap();
    assert_eq!(final_era.claim.plan.reward, 1);
    accepts(&final_era.claim);
    let first_era = scenario(options(emission.supply_per_thread)).unwrap();
    assert_eq!(first_era.claim.plan.reward, 5_000_000_000);
    accepts(&first_era.claim);
    assert!(scenario(options(last)).is_err());
}
#[test]
fn claim_cannot_pay_the_previous_era_reward() {
    let mut claim = scenario(ScenarioOptions {
        token_amount: TEST_EMISSION.supply_per_thread / 2,
        ..Default::default()
    })
    .unwrap()
    .claim;
    accepts(&claim);
    token_mut(&mut claim.transaction.outputs[1]).amount += 500_000;
    token_mut(&mut claim.transaction.outputs[0]).amount -= 500_000;
    refuses(&claim);
}
#[test]
fn deepest_proof_passes() {
    accepts(
        &scenario(ScenarioOptions {
            aux_height: Some(16),
            coinbase_depth: 25,
            split: Some(split()),
            ..Default::default()
        })
        .unwrap()
        .claim,
    );
}
#[test]
fn full_10000_byte_unlock_passes() {
    let scenario = full_unlock(10000).unwrap();
    assert_eq!(
        scenario.claim.transaction.inputs[0]
            .unlocking_bytecode
            .len(),
        10000
    );
    // The largest coinbase a claim carries at the deepest branches.
    let proof = safa::decode_proof(&scenario.proof).unwrap();
    assert_eq!(proof.head.len() + 53 + proof.tail.len(), 6857);
    accepts(&scenario.claim);
}
#[test]
fn unlocking_10001_bytes_refused() {
    assert!(full_unlock(10001).is_err());
}
#[test]
fn metrics_empty_branches() {
    let scenario = scenario(ScenarioOptions {
        other_tokens: 0,
        coinbase_depth: 0,
        ..Default::default()
    })
    .unwrap();
    metrics(&scenario.claim, (1911, 153_659, 1_561_600, 45, 976));
    assert!(scenario.covenant.redeem_script.len() < 1700);
}
#[test]
fn metrics_split() {
    metrics(
        &scenario(ScenarioOptions {
            covenant: covenant(),
            split: Some(split()),
            ..Default::default()
        })
        .unwrap()
        .claim,
        (2045, 168_632, 1_668_800, 58, 1043),
    );
}
#[test]
fn metrics_deepest() {
    metrics(
        &scenario(ScenarioOptions {
            aux_height: Some(16),
            coinbase_depth: 25,
            split: Some(split()),
            ..Default::default()
        })
        .unwrap()
        .claim,
        (3293, 293_101, 2_667_200, 160, 1667),
    );
}
#[test]
fn metrics_full_unlock() {
    metrics(
        &full_unlock(10000).unwrap().claim,
        (10000, 400_453, 8_032_800, 265, 5020),
    );
}
#[test]
fn metrics_bitcoin_emission_first_and_last_era() {
    // Era 0 halves nothing; the last era, 32 halvings, costs the most,
    // and the smallest claim in it uses the largest share of the limit.
    let emission = Emission::BITCOIN_ON_FOUR_THREADS;
    let options = |token_amount| ScenarioOptions {
        covenant: safa::create_covenant("chipnet", 4, emission).unwrap(),
        token_amount,
        coinbase_depth: 0,
        ..Default::default()
    };
    metrics(
        &scenario(options(emission.supply_per_thread)).unwrap().claim,
        (1947, 154_531, 1_590_400, 47, 994),
    );
    metrics(
        &scenario(options((emission.supply_per_thread >> 33) + 1))
            .unwrap()
            .claim,
        (1947, 225_695, 1_590_400, 47, 994),
    );
    // The smallest claim, no other token, in the last era.
    metrics(
        &scenario(ScenarioOptions {
            other_tokens: 0,
            ..options((emission.supply_per_thread >> 33) + 1)
        })
        .unwrap()
        .claim,
        (1915, 224_873, 1_564_800, 45, 978),
    );
}
