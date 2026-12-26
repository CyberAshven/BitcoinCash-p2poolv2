// SPDX-FileCopyrightText: 2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Boundary tests and VM cost measurements for Option 2 on-chain switch activation
//! (`activate_switch` and Function 25) in the standard BCH 2026 VM.
mod test_utils;

use libauth::{
    AuthenticationProgramCommon, Input, Output, TransactionCommon, create_virtual_machine_bch_2026,
    encode_data_push, encode_transaction_bch,
};
use p2poolv2_safa::{self as safa, BigInt, Funding, GenesisOptions, Outpoint, State, Vault};
use test_utils::{headers::CHIPNET_AROUND_ACTIVATION, *};

const CHIPNET_SWITCH: u32 = 332_450;
const CHIPNET_ACTIVATION_TIME: u32 = 1_794_744_000;
const CHIPNET_UNLOCK_TIME: u32 = CHIPNET_ACTIVATION_TIME + safa::SWITCH_CONFIRM_SECONDS;
const CHIPNET_MAX_TIME: u32 = CHIPNET_ACTIVATION_TIME + safa::SWITCH_MAX_FUTURE_SECONDS;
const EASY_TEST_BITS: u32 = 0x207f_ffff;

/// Test parameters mirroring chipnet's switch rules on regtest (`bchreg`) with
/// `pow_limit_override` and a nearby anchor so real header PoW can be mined on CPU.
fn easy_regtest_params() -> safa::NetworkParameters {
    safa::NetworkParameters {
        anchor_height: 332_430,
        anchor_parent_time: CHIPNET_ACTIVATION_TIME - 10 * 600,
        anchor_bits: EASY_TEST_BITS,
        half_life: 172_800,
        pow_limit_override: Some(safa::max_token_target()),
        allow_pow_limit: false,
        cash_address_prefix: "bchreg",
        ..safa::network_parameters("chipnet").unwrap()
    }
}

/// Real chipnet block times for 332,439..=332,450 (matching `CHIPNET_AROUND_ACTIVATION`).
fn chipnet_switch_times() -> [u32; 12] {
    let mut times = [0_u32; 12];
    for (index, (_, time, _)) in CHIPNET_AROUND_ACTIVATION[..12].iter().enumerate() {
        times[index] = *time;
    }
    times
}

/// Build 12 valid consecutive headers for `S-11..=S` using real PoW under `parameters`.
fn make_switch_headers(
    parameters: &safa::NetworkParameters,
    switch_height: u32,
    times: [u32; 12],
    nbits: u32,
) -> Vec<u8> {
    let target = safa::decode_header_bits_with_limit(nbits, &parameters.pow_limit())
        .expect("valid test nBits");
    let mut prev_hash = [0x42_u8; 32];
    let mut out = Vec::with_capacity(safa::SWITCH_PROOF_BYTES);
    for (index, time) in times.into_iter().enumerate() {
        let height = switch_height - 11 + index as u32;
        assert!(
            safa::asert_band_ok_with_switch(parameters, nbits, time, height, 0).unwrap(),
            "test header {index} (height {height}, time {time}, nbits {nbits:#x}) must pass pre-switch ASERT"
        );
        let mut header = vec![0_u8; 80];
        header[0..4].copy_from_slice(&0x2000_0000_u32.to_le_bytes());
        header[4..36].copy_from_slice(&prev_hash);
        header[36..68].copy_from_slice(&safa::hash256(&[index as u8]));
        header[68..72].copy_from_slice(&time.to_le_bytes());
        header[72..76].copy_from_slice(&nbits.to_le_bytes());
        mine_existing_header(&mut header, &target);
        prev_hash.copy_from_slice(&safa::hash256(&header));
        out.extend_from_slice(&header);
    }
    out
}

fn easy_unpinned_vault(
    params: &safa::NetworkParameters,
    state_height: u32,
    switch_height: u32,
) -> (safa::Covenant, Vault) {
    let cov = safa::create_covenant_for(
        "regtest",
        params,
        4,
        safa::Emission::BITCOIN_ON_FOUR_THREADS,
    )
    .unwrap();
    let vault = Vault {
        category: category(),
        value: 2_000_000,
        token_amount: safa::Emission::BITCOIN_ON_FOUR_THREADS.supply_per_thread,
        commitment: safa::encode_state(&State {
            thread: 0,
            height: state_height,
            target_bits: 0x2000_ffff,
            switch_height,
            ref_bits: None,
        })
        .unwrap(),
    };
    (cov, vault)
}

#[allow(clippy::too_many_arguments)]
fn raw_activate_tx(
    covenant: &safa::Covenant,
    vault: &Vault,
    next_commitment: Vec<u8>,
    next_value: u64,
    next_tokens: u64,
    headers: &[u8],
    locktime: u32,
    sequence: u32,
) -> (TransactionCommon, Vec<Output>) {
    let funding = Output {
        locking_bytecode: vec![0x51],
        value_satoshis: 10_000,
        token: None,
    };
    let mut unlocking = Vec::with_capacity(headers.len() + covenant.redeem_script.len() + 10);
    unlocking.extend_from_slice(&encode_data_push(headers));
    unlocking.extend_from_slice(&encode_data_push(&covenant.redeem_script));
    let tx = TransactionCommon {
        version: 2,
        locktime,
        inputs: vec![
            Input {
                outpoint_transaction_hash: safa::hash256(b"vault"),
                outpoint_index: 0,
                sequence_number: sequence,
                unlocking_bytecode: unlocking,
            },
            Input {
                outpoint_transaction_hash: safa::hash256(b"caller"),
                outpoint_index: 0,
                sequence_number: 0xffff_ffff,
                unlocking_bytecode: vec![],
            },
        ],
        outputs: vec![
            Output {
                locking_bytecode: covenant.locking_bytecode.clone(),
                value_satoshis: next_value,
                token: Some(safa::Token {
                    category: vault.category.clone(),
                    amount: next_tokens,
                    nft: Some(safa::Nft {
                        capability: safa::NonFungibleTokenCapability::Mutable,
                        commitment: next_commitment,
                    }),
                }),
            },
            Output {
                locking_bytecode: p2pkh(0x88),
                value_satoshis: 6_000,
                token: None,
            },
        ],
    };
    let sources = vec![safa::vault_source_output(covenant, vault), funding];
    (tx, sources)
}

fn eval_activate(
    tx: &TransactionCommon,
    sources: &[Output],
) -> Result<(usize, u64, u64, u64, u64), String> {
    safa::verify_transaction(tx, sources)?;
    let state = create_virtual_machine_bch_2026(Some(true)).evaluate(
        &AuthenticationProgramCommon {
            input_index: 0,
            transaction: tx.clone(),
            source_outputs: sources.to_vec(),
        },
        None,
    );
    if let Some(error) = state.error {
        return Err(error);
    }
    Ok((
        tx.inputs[0].unlocking_bytecode.len(),
        state.metrics.operation_cost as u64,
        state.metrics.maximum_operation_cost as u64,
        state.metrics.hash_digest_iterations as u64,
        state.metrics.maximum_hash_digest_iterations as u64,
    ))
}

#[test]
fn valid_activate_switch_and_exact_cost_measurements() {
    let params = easy_regtest_params();
    let real_chipnet =
        safa::create_covenant("chipnet", 4, safa::Emission::BITCOIN_ON_FOUR_THREADS).unwrap();
    let real_mainnet =
        safa::create_covenant("mainnet", 4, safa::Emission::BITCOIN_ON_FOUR_THREADS).unwrap();
    let mainnet_params = safa::network_parameters("mainnet").unwrap();
    assert_eq!(mainnet_params.min_switch_height, 998_000);
    assert_eq!(mainnet_params.default_switch_height(), 0);
    let (cov, vault) = easy_unpinned_vault(&params, CHIPNET_SWITCH, 0);
    let headers = make_switch_headers(
        &params,
        CHIPNET_SWITCH,
        chipnet_switch_times(),
        EASY_TEST_BITS,
    );
    let built = safa::build_activate_switch_for(
        &cov,
        &params,
        &Outpoint {
            txid: safa::hash256(b"vault"),
            vout: 0,
        },
        &vault,
        &Funding {
            txid: safa::hash256(b"caller"),
            vout: 0,
            value_satoshis: 10_000,
            locking_bytecode: vec![0x51],
        },
        &p2pkh(0x88),
        &headers,
        CHIPNET_SWITCH,
        1,
    )
    .expect("build_activate_switch_for");
    assert_eq!(built.transaction.locktime, CHIPNET_UNLOCK_TIME);
    let metrics =
        eval_activate(&built.transaction, &built.source_outputs).expect("activate passes");
    let tx_bytes = encode_transaction_bch(&built.transaction).len();
    eprintln!(
        "Option 2 metrics: chipnet_redeem={} B (fee_k={}), mainnet_redeem={} B (fee_k={}), test_redeem={} B, activate_tx={} B (unlock={} B), op_cost={}/{}, hash_iters={}/{}",
        real_chipnet.redeem_script.len(),
        real_chipnet.fee_k,
        real_mainnet.redeem_script.len(),
        real_mainnet.fee_k,
        cov.redeem_script.len(),
        tx_bytes,
        metrics.0,
        metrics.1,
        metrics.2,
        metrics.3,
        metrics.4
    );
    assert_eq!(real_chipnet.redeem_script.len(), 1_679);
    assert_eq!(real_chipnet.fee_k, 2_264);
    assert_eq!(real_mainnet.redeem_script.len(), 1_677);
    assert_eq!(real_mainnet.fee_k, 2_262);
    assert_eq!(cov.redeem_script.len(), 1_689);
    assert_eq!(tx_bytes, 2_887);
    assert_eq!(metrics.0, 2_655);
    assert!(metrics.1 <= metrics.2);
    assert!(metrics.3 <= metrics.4);
    assert_eq!(safa::STATE_BYTES, 16);
    assert_eq!(
        safa::decode_state(&built.next_state).unwrap().switch_height,
        CHIPNET_SWITCH
    );
}

#[test]
fn activate_switch_accepts_out_of_order_timestamps_with_exact_mtp_crossing() {
    let params = easy_regtest_params();
    let t = CHIPNET_ACTIVATION_TIME;
    // Deliberately unsorted: H_0 < T, H_11 >= T, exactly 5 of H_1..=H_10 >= T.
    let times = [
        t - 1,
        t + 50,
        t - 30,
        t + 10,
        t - 5,
        t,
        t - 1,
        t + 20,
        t - 10,
        t + 100,
        t - 20,
        t,
    ];
    let headers = make_switch_headers(&params, CHIPNET_SWITCH, times, EASY_TEST_BITS);
    let (cov, vault) = easy_unpinned_vault(&params, CHIPNET_SWITCH - 5, 0);
    let mut next = vault.commitment.clone();
    next[12..16].copy_from_slice(&CHIPNET_SWITCH.to_le_bytes());
    let (tx, sources) = raw_activate_tx(
        &cov,
        &vault,
        next,
        vault.value,
        vault.token_amount,
        &headers,
        CHIPNET_UNLOCK_TIME,
        0xffff_fffe,
    );
    eval_activate(&tx, &sources).expect("unsorted valid MTP crossing must pass");
}

#[test]
fn activate_switch_boundaries_fail_on_outside_and_pass_on_inside() {
    let params = easy_regtest_params();
    let t = CHIPNET_ACTIVATION_TIME;
    let base_times = [t - 1, t - 1, t - 1, t - 1, t - 1, t - 1, t, t, t, t, t, t];
    let headers = make_switch_headers(&params, CHIPNET_SWITCH, base_times, EASY_TEST_BITS);
    let (cov, vault) = easy_unpinned_vault(&params, CHIPNET_SWITCH, 0);
    let mut next = vault.commitment.clone();
    next[12..16].copy_from_slice(&CHIPNET_SWITCH.to_le_bytes());

    // Exact +0 and +1 satoshi pass; -1 satoshi and -1 token fail.
    let (tx_plus0, s) = raw_activate_tx(
        &cov,
        &vault,
        next.clone(),
        vault.value,
        vault.token_amount,
        &headers,
        CHIPNET_UNLOCK_TIME,
        0xffff_fffe,
    );
    eval_activate(&tx_plus0, &s).expect("+0 sat allowed");
    let (tx_plus1, s) = raw_activate_tx(
        &cov,
        &vault,
        next.clone(),
        vault.value + 1,
        vault.token_amount,
        &headers,
        CHIPNET_UNLOCK_TIME,
        0xffff_fffe,
    );
    eval_activate(&tx_plus1, &s).expect("+1 sat allowed");
    let (tx_minus1, s) = raw_activate_tx(
        &cov,
        &vault,
        next.clone(),
        vault.value - 1,
        vault.token_amount,
        &headers,
        CHIPNET_UNLOCK_TIME,
        0xffff_fffe,
    );
    assert!(eval_activate(&tx_minus1, &s).is_err());
    let (tx_tok_minus1, s) = raw_activate_tx(
        &cov,
        &vault,
        next.clone(),
        vault.value,
        vault.token_amount - 1,
        &headers,
        CHIPNET_UNLOCK_TIME,
        0xffff_fffe,
    );
    assert!(eval_activate(&tx_tok_minus1, &s).is_err());

    // state_height == S + 1 refused (whereas state_height == S passed above).
    let (_, vault_future) = easy_unpinned_vault(&params, CHIPNET_SWITCH + 1, 0);
    let mut next_future = vault_future.commitment.clone();
    next_future[12..16].copy_from_slice(&CHIPNET_SWITCH.to_le_bytes());
    let (tx, s) = raw_activate_tx(
        &cov,
        &vault_future,
        next_future,
        vault_future.value,
        vault_future.token_amount,
        &headers,
        CHIPNET_UNLOCK_TIME,
        0xffff_fffe,
    );
    assert!(eval_activate(&tx, &s).is_err());

    // Repeat activation (in_switch != 0) refused.
    let (_, vault_active) = easy_unpinned_vault(&params, CHIPNET_SWITCH, CHIPNET_SWITCH);
    let mut next_repeat = vault_active.commitment.clone();
    next_repeat[12..16].copy_from_slice(&(CHIPNET_SWITCH + 1).to_le_bytes());
    let (tx, s) = raw_activate_tx(
        &cov,
        &vault_active,
        next_repeat,
        vault_active.value,
        vault_active.token_amount,
        &headers,
        CHIPNET_UNLOCK_TIME,
        0xffff_fffe,
    );
    assert!(eval_activate(&tx, &s).is_err());

    // S == MIN_SWITCH_HEIGHT - 1 refused.
    let (_, vault_low) = easy_unpinned_vault(&params, CHIPNET_SWITCH - 10, 0);
    let mut next_low = vault_low.commitment.clone();
    next_low[12..16].copy_from_slice(&(CHIPNET_SWITCH - 1).to_le_bytes());
    let low_headers = make_switch_headers(&params, CHIPNET_SWITCH - 1, base_times, EASY_TEST_BITS);
    let (tx, s) = raw_activate_tx(
        &cov,
        &vault_low,
        next_low,
        vault_low.value,
        vault_low.token_amount,
        &low_headers,
        CHIPNET_UNLOCK_TIME,
        0xffff_fffe,
    );
    assert!(eval_activate(&tx, &s).is_err());

    // Time-domain CLTV boundary: T + 14,399 fails; T + 14,400 passes; final sequence fails.
    let (tx, s) = raw_activate_tx(
        &cov,
        &vault,
        next.clone(),
        vault.value,
        vault.token_amount,
        &headers,
        CHIPNET_UNLOCK_TIME - 1,
        0xffff_fffe,
    );
    assert!(eval_activate(&tx, &s).is_err());
    let (tx, s) = raw_activate_tx(
        &cov,
        &vault,
        next.clone(),
        vault.value,
        vault.token_amount,
        &headers,
        CHIPNET_UNLOCK_TIME,
        0xffff_ffff,
    );
    assert!(eval_activate(&tx, &s).is_err());
    // Height-domain locktime is rejected by time-domain CLTV.
    let (tx, s) = raw_activate_tx(
        &cov,
        &vault,
        next.clone(),
        vault.value,
        vault.token_amount,
        &headers,
        CHIPNET_SWITCH + 10,
        0xffff_fffe,
    );
    assert!(eval_activate(&tx, &s).is_err());

    // Future timestamp cap: H_6.time and H_11.time == T + 86,400 pass; T + 86,401 fail.
    for idx in [6_usize, 11_usize] {
        let mut ok_future_times = base_times;
        ok_future_times[idx] = CHIPNET_MAX_TIME;
        let ok_future =
            make_switch_headers(&params, CHIPNET_SWITCH, ok_future_times, EASY_TEST_BITS);
        safa::validate_switch_headers(&params, &ok_future, CHIPNET_SWITCH)
            .expect("T + 86,400 must pass");
        let (tx, s) = raw_activate_tx(
            &cov,
            &vault,
            next.clone(),
            vault.value,
            vault.token_amount,
            &ok_future,
            CHIPNET_UNLOCK_TIME,
            0xffff_fffe,
        );
        eval_activate(&tx, &s).expect("H_i.time == T + 86,400 must pass");

        let mut bad_future_times = base_times;
        bad_future_times[idx] = CHIPNET_MAX_TIME + 1;
        let bad_future =
            make_switch_headers(&params, CHIPNET_SWITCH, bad_future_times, EASY_TEST_BITS);
        assert!(safa::validate_switch_headers(&params, &bad_future, CHIPNET_SWITCH).is_err());
        let (tx, s) = raw_activate_tx(
            &cov,
            &vault,
            next.clone(),
            vault.value,
            vault.token_amount,
            &bad_future,
            CHIPNET_UNLOCK_TIME,
            0xffff_fffe,
        );
        assert!(
            eval_activate(&tx, &s).is_err(),
            "H_{idx}.time == T + 86,401 must fail"
        );
    }

    // S == 499,999,999 passes; S == 500,000,000 is refused.
    let hi_params = safa::NetworkParameters {
        anchor_height: 499_999_980,
        anchor_parent_time: t - 19 * 600,
        min_switch_height: 499_999_999,
        ..params.clone()
    };
    let (hi_cov, vault_hi) = easy_unpinned_vault(&hi_params, 499_999_999, 0);
    let mut next_hi = vault_hi.commitment.clone();
    next_hi[12..16].copy_from_slice(&499_999_999_u32.to_le_bytes());
    let hi_headers = make_switch_headers(&hi_params, 499_999_999, base_times, EASY_TEST_BITS);
    let (tx, s) = raw_activate_tx(
        &hi_cov,
        &vault_hi,
        next_hi,
        vault_hi.value,
        vault_hi.token_amount,
        &hi_headers,
        CHIPNET_UNLOCK_TIME,
        0xffff_fffe,
    );
    eval_activate(&tx, &s).expect("S = 499,999,999 must pass");
    let mut next_over = vault_hi.commitment.clone();
    next_over[12..16].copy_from_slice(&500_000_000_u32.to_le_bytes());
    let over_headers = make_switch_headers(&hi_params, 500_000_000, base_times, EASY_TEST_BITS);
    assert!(safa::validate_switch_headers(&hi_params, &over_headers, 500_000_000).is_err());
    let (tx, s) = raw_activate_tx(
        &hi_cov,
        &vault_hi,
        next_over,
        vault_hi.value,
        vault_hi.token_amount,
        &over_headers,
        CHIPNET_UNLOCK_TIME,
        0xffff_fffe,
    );
    assert!(eval_activate(&tx, &s).is_err());

    // Headers length 959 and 961 refused.
    let (tx, s) = raw_activate_tx(
        &cov,
        &vault,
        next.clone(),
        vault.value,
        vault.token_amount,
        &headers[..959],
        CHIPNET_UNLOCK_TIME,
        0xffff_fffe,
    );
    assert!(eval_activate(&tx, &s).is_err());
    let mut h961 = headers.clone();
    h961.push(0);
    let (tx, s) = raw_activate_tx(
        &cov,
        &vault,
        next.clone(),
        vault.value,
        vault.token_amount,
        &h961,
        CHIPNET_UNLOCK_TIME,
        0xffff_fffe,
    );
    assert!(eval_activate(&tx, &s).is_err());

    // Exact MTP crossing edges: H_0 == T, H_11 == T - 1, cnt == 4, cnt == 6 all fail.
    for bad_times in [
        [t, t - 1, t - 1, t - 1, t - 1, t - 1, t, t, t, t, t, t],
        [
            t - 1,
            t - 1,
            t - 1,
            t - 1,
            t - 1,
            t - 1,
            t,
            t,
            t,
            t,
            t,
            t - 1,
        ],
        [
            t - 1,
            t - 1,
            t - 1,
            t - 1,
            t - 1,
            t - 1,
            t - 1,
            t,
            t,
            t,
            t,
            t,
        ],
        [t - 1, t - 1, t - 1, t - 1, t - 1, t, t, t, t, t, t, t],
    ] {
        let bad = make_switch_headers(&params, CHIPNET_SWITCH, bad_times, EASY_TEST_BITS);
        assert!(safa::validate_switch_headers(&params, &bad, CHIPNET_SWITCH).is_err());
        let (tx, s) = raw_activate_tx(
            &cov,
            &vault,
            next.clone(),
            vault.value,
            vault.token_amount,
            &bad,
            CHIPNET_UNLOCK_TIME,
            0xffff_fffe,
        );
        assert!(eval_activate(&tx, &s).is_err());
    }

    // Broken prevBlockHash at each link 1..=11 refused.
    for link in 1..12 {
        let mut bad = headers.clone();
        bad[link * 80 + 4] ^= 0xff;
        let (tx, s) = raw_activate_tx(
            &cov,
            &vault,
            next.clone(),
            vault.value,
            vault.token_amount,
            &bad,
            CHIPNET_UNLOCK_TIME,
            0xffff_fffe,
        );
        assert!(eval_activate(&tx, &s).is_err(), "link {link} must fail");
    }

    // Failed PoW deterministically refused (search until hash > target).
    let target = safa::decode_header_bits_with_limit(EASY_TEST_BITS, &params.pow_limit()).unwrap();
    let mut bad_pow = headers.clone();
    let mut bad_nonce = 0_u32;
    loop {
        bad_pow[76..80].copy_from_slice(&bad_nonce.to_le_bytes());
        if BigInt::from_bytes_le(&safa::hash256(&bad_pow[..80]))
            .cmp(&target)
            .is_gt()
        {
            break;
        }
        bad_nonce = bad_nonce.checked_add(1).expect("bad_pow grind budget");
    }
    let (tx, s) = raw_activate_tx(
        &cov,
        &vault,
        next.clone(),
        vault.value,
        vault.token_amount,
        &bad_pow,
        CHIPNET_UNLOCK_TIME,
        0xffff_fffe,
    );
    assert!(eval_activate(&tx, &s).is_err());

    // Failed pre-switch ASERT band (passes PoW under pow_limit_override, fails narrow band).
    let narrow_params = safa::NetworkParameters {
        pow_limit_override: Some(safa::max_token_target()),
        cash_address_prefix: "bchreg",
        ..safa::network_parameters("mainnet").unwrap()
    };
    let (narrow_cov, narrow_vault) = easy_unpinned_vault(&narrow_params, 998_000, 0);
    let mut bad_band_headers = Vec::with_capacity(safa::SWITCH_PROOF_BYTES);
    let mut prev = [0x11_u8; 32];
    for time in base_times {
        let mut h = vec![0_u8; 80];
        h[0..4].copy_from_slice(&0x2000_0000_u32.to_le_bytes());
        h[4..36].copy_from_slice(&prev);
        h[68..72].copy_from_slice(&time.to_le_bytes());
        h[72..76].copy_from_slice(&EASY_TEST_BITS.to_le_bytes());
        mine_existing_header(&mut h, &safa::max_token_target());
        prev.copy_from_slice(&safa::hash256(&h));
        bad_band_headers.extend_from_slice(&h);
    }
    let mut narrow_next = narrow_vault.commitment.clone();
    narrow_next[12..16].copy_from_slice(&998_000_u32.to_le_bytes());
    let (tx, s) = raw_activate_tx(
        &narrow_cov,
        &narrow_vault,
        narrow_next,
        narrow_vault.value,
        narrow_vault.token_amount,
        &bad_band_headers,
        narrow_params.switch_activation_time + safa::SWITCH_CONFIRM_SECONDS,
        0xffff_fffe,
    );
    assert!(safa::validate_switch_headers(&narrow_params, &bad_band_headers, 998_000).is_err());
    assert!(eval_activate(&tx, &s).is_err());

    // Mutated thread, state_height, or target_bits during activation cannot pass as activate_switch.
    for offset in [0, 4, 8] {
        let mut mutated = next.clone();
        mutated[offset] ^= 0x01;
        let (tx, s) = raw_activate_tx(
            &cov,
            &vault,
            mutated,
            vault.value,
            vault.token_amount,
            &headers,
            CHIPNET_UNLOCK_TIME,
            0xffff_fffe,
        );
        assert!(eval_activate(&tx, &s).is_err());
    }
}

#[test]
fn activate_switch_works_at_input_index_one_and_with_two_vaults() {
    let params = easy_regtest_params();
    let t = CHIPNET_ACTIVATION_TIME;
    let times = [t - 1, t - 1, t - 1, t - 1, t - 1, t - 1, t, t, t, t, t, t];
    let headers = make_switch_headers(&params, CHIPNET_SWITCH, times, EASY_TEST_BITS);
    let (cov, vault0) = easy_unpinned_vault(&params, CHIPNET_SWITCH, 0);
    let vault1 = Vault {
        commitment: safa::encode_state(&State {
            thread: 1,
            height: CHIPNET_SWITCH,
            target_bits: 0x2000_ffff,
            switch_height: 0,
            ref_bits: None,
        })
        .unwrap(),
        ..vault0.clone()
    };
    let mut next0 = vault0.commitment.clone();
    next0[12..16].copy_from_slice(&CHIPNET_SWITCH.to_le_bytes());
    let mut next1 = vault1.commitment.clone();
    next1[12..16].copy_from_slice(&CHIPNET_SWITCH.to_le_bytes());
    let mut unlock = Vec::with_capacity(headers.len() + cov.redeem_script.len() + 10);
    unlock.extend_from_slice(&encode_data_push(&headers));
    unlock.extend_from_slice(&encode_data_push(&cov.redeem_script));

    let tx_idx1 = TransactionCommon {
        version: 2,
        locktime: CHIPNET_UNLOCK_TIME,
        inputs: vec![
            Input {
                outpoint_transaction_hash: safa::hash256(b"funding"),
                outpoint_index: 0,
                sequence_number: 0xffff_ffff,
                unlocking_bytecode: vec![],
            },
            Input {
                outpoint_transaction_hash: safa::hash256(b"vault0"),
                outpoint_index: 0,
                sequence_number: 0xffff_fffe,
                unlocking_bytecode: unlock.clone(),
            },
        ],
        outputs: vec![
            Output {
                locking_bytecode: p2pkh(0x88),
                value_satoshis: 6_000,
                token: None,
            },
            Output {
                locking_bytecode: cov.locking_bytecode.clone(),
                value_satoshis: vault0.value,
                token: Some(safa::Token {
                    category: vault0.category.clone(),
                    amount: vault0.token_amount,
                    nft: Some(safa::Nft {
                        capability: safa::NonFungibleTokenCapability::Mutable,
                        commitment: next0.clone(),
                    }),
                }),
            },
        ],
    };
    let sources_idx1 = vec![
        Output {
            locking_bytecode: vec![0x51],
            value_satoshis: 10_000,
            token: None,
        },
        safa::vault_source_output(&cov, &vault0),
    ];
    safa::verify_transaction(&tx_idx1, &sources_idx1).expect("OP_INPUTINDEX == 1 must pass");

    let tx_two = TransactionCommon {
        version: 2,
        locktime: CHIPNET_UNLOCK_TIME,
        inputs: vec![
            Input {
                outpoint_transaction_hash: safa::hash256(b"vault0"),
                outpoint_index: 0,
                sequence_number: 0xffff_fffe,
                unlocking_bytecode: unlock.clone(),
            },
            Input {
                outpoint_transaction_hash: safa::hash256(b"vault1"),
                outpoint_index: 1,
                sequence_number: 0xffff_fffe,
                unlocking_bytecode: unlock,
            },
            Input {
                outpoint_transaction_hash: safa::hash256(b"funding"),
                outpoint_index: 0,
                sequence_number: 0xffff_ffff,
                unlocking_bytecode: vec![],
            },
        ],
        outputs: vec![
            Output {
                locking_bytecode: cov.locking_bytecode.clone(),
                value_satoshis: vault0.value,
                token: Some(safa::Token {
                    category: vault0.category.clone(),
                    amount: vault0.token_amount,
                    nft: Some(safa::Nft {
                        capability: safa::NonFungibleTokenCapability::Mutable,
                        commitment: next0,
                    }),
                }),
            },
            Output {
                locking_bytecode: cov.locking_bytecode.clone(),
                value_satoshis: vault1.value,
                token: Some(safa::Token {
                    category: vault1.category.clone(),
                    amount: vault1.token_amount,
                    nft: Some(safa::Nft {
                        capability: safa::NonFungibleTokenCapability::Mutable,
                        commitment: next1,
                    }),
                }),
            },
            Output {
                locking_bytecode: p2pkh(0x88),
                value_satoshis: 4_000,
                token: None,
            },
        ],
    };
    let sources_two = vec![
        safa::vault_source_output(&cov, &vault0),
        safa::vault_source_output(&cov, &vault1),
        Output {
            locking_bytecode: vec![0x51],
            value_satoshis: 10_000,
            token: None,
        },
    ];
    safa::verify_transaction(&tx_two, &sources_two).expect("two vaults in one tx must pass");
}

#[test]
fn activate_switch_handles_high_bit_unix_timestamps() {
    let t = 0x8000_0100_u32;
    let params = safa::NetworkParameters {
        anchor_parent_time: t - 10 * 600,
        switch_activation_time: t,
        ..easy_regtest_params()
    };
    let (cov, vault) = easy_unpinned_vault(&params, CHIPNET_SWITCH, 0);
    let mut next = vault.commitment.clone();
    next[12..16].copy_from_slice(&CHIPNET_SWITCH.to_le_bytes());
    let ok_times = [
        t - 1,
        t - 1,
        t - 1,
        t - 1,
        t - 1,
        t - 1,
        t,
        t,
        t,
        t,
        t,
        t + safa::SWITCH_MAX_FUTURE_SECONDS,
    ];
    let ok_headers = make_switch_headers(&params, CHIPNET_SWITCH, ok_times, EASY_TEST_BITS);
    let (tx, s) = raw_activate_tx(
        &cov,
        &vault,
        next.clone(),
        vault.value,
        vault.token_amount,
        &ok_headers,
        t + safa::SWITCH_CONFIRM_SECONDS,
        0xffff_fffe,
    );
    eval_activate(&tx, &s).expect("high-bit timestamp at T + 86,400 must pass");

    let mut bad_times = ok_times;
    bad_times[11] = t + safa::SWITCH_MAX_FUTURE_SECONDS + 1;
    let bad_headers = make_switch_headers(&params, CHIPNET_SWITCH, bad_times, EASY_TEST_BITS);
    let (tx, s) = raw_activate_tx(
        &cov,
        &vault,
        next,
        vault.value,
        vault.token_amount,
        &bad_headers,
        t + safa::SWITCH_CONFIRM_SECONDS,
        0xffff_fffe,
    );
    assert!(eval_activate(&tx, &s).is_err());
}

#[test]
fn constructor_and_builder_guards_refuse_invalid_inputs() {
    let reg = easy_regtest_params();
    let (cov, vault) = easy_unpinned_vault(&reg, CHIPNET_SWITCH, 0);
    let t = CHIPNET_ACTIVATION_TIME;
    let headers = make_switch_headers(
        &reg,
        CHIPNET_SWITCH,
        [t - 1, t - 1, t - 1, t - 1, t - 1, t - 1, t, t, t, t, t, t],
        EASY_TEST_BITS,
    );
    let vault_out = Outpoint {
        txid: safa::hash256(b"vault"),
        vout: 0,
    };
    let caller_fund = Funding {
        txid: safa::hash256(b"caller"),
        vout: 0,
        value_satoshis: 10_000,
        locking_bytecode: vec![0x51],
    };

    // pow_limit_override refused on mainnet and chipnet.
    for net in ["mainnet", "chipnet"] {
        let mut p = safa::network_parameters(net).unwrap();
        p.pow_limit_override = Some(safa::max_token_target());
        assert!(
            safa::create_covenant_for(net, &p, 4, safa::Emission::BITCOIN_ON_FOUR_THREADS).is_err(),
            "{net} must reject pow_limit_override in create_covenant_for"
        );
        let real_cov =
            safa::create_covenant(net, 4, safa::Emission::BITCOIN_ON_FOUR_THREADS).unwrap();
        assert!(
            safa::build_activate_switch_for(
                &real_cov,
                &p,
                &vault_out,
                &vault,
                &caller_fund,
                &p2pkh(0x88),
                &headers,
                CHIPNET_SWITCH,
                1,
            )
            .is_err(),
            "{net} must reject pow_limit_override in build_activate_switch_for"
        );
    }

    // library_source guards: interval mismatch, anchor overflow, zero pow_limit, activation < threshold.
    let mismatch = safa::NetworkParameters {
        interval_switch: Some(safa::IntervalSwitch {
            height: 332_450,
            interval: 120,
        }),
        switch_interval: 60,
        ..reg.clone()
    };
    assert!(safa::compile_library_for(&mismatch, "OP_1").is_err());

    let anchor_overflow = safa::NetworkParameters {
        anchor_height: u32::MAX,
        min_switch_height: u32::MAX,
        ..reg.clone()
    };
    assert!(safa::compile_library_for(&anchor_overflow, "OP_1").is_err());

    let zero_limit = safa::NetworkParameters {
        pow_limit_override: Some(BigInt::from_u64(0)),
        ..reg.clone()
    };
    assert!(safa::compile_library_for(&zero_limit, "OP_1").is_err());

    let low_activation = safa::NetworkParameters {
        switch_activation_time: safa::LOCKTIME_THRESHOLD - 1,
        ..reg.clone()
    };
    assert!(safa::compile_library_for(&low_activation, "OP_1").is_err());

    // build_activate_switch_for guards: duplicate outpoint, thread out of range, Market economics.
    let dup_fund = Funding {
        txid: vault_out.txid.clone(),
        vout: vault_out.vout,
        ..caller_fund.clone()
    };
    assert!(
        safa::build_activate_switch_for(
            &cov,
            &reg,
            &vault_out,
            &vault,
            &dup_fund,
            &p2pkh(0x88),
            &headers,
            CHIPNET_SWITCH,
            1,
        )
        .is_err()
    );
    let mut bad_thread = vault.clone();
    bad_thread.commitment = safa::encode_state(&State {
        thread: 4,
        height: CHIPNET_SWITCH,
        target_bits: 0x2000_ffff,
        switch_height: 0,
        ref_bits: None,
    })
    .unwrap();
    assert!(
        safa::build_activate_switch_for(
            &cov,
            &reg,
            &vault_out,
            &bad_thread,
            &caller_fund,
            &p2pkh(0x88),
            &headers,
            CHIPNET_SWITCH,
            1,
        )
        .is_err()
    );
    let market_cov = safa::Covenant {
        economics: safa::Economics::Market {
            virtual_sats: 1_000_000,
        },
        ..cov.clone()
    };
    assert!(
        safa::build_activate_switch_for(
            &market_cov,
            &reg,
            &vault_out,
            &vault,
            &caller_fund,
            &p2pkh(0x88),
            &headers,
            CHIPNET_SWITCH,
            1,
        )
        .is_err()
    );

    // build_genesis refuses unknown networks; build_genesis_with_switch validates switch_height.
    let gen_opts = GenesisOptions {
        funding: caller_fund,
        change_locking_bytecode: p2pkh(0x88),
        seed_sats: 10_000,
        start_height: 100,
        target_bits: 0x1d00_ffff,
        fee_rate: 1,
    };
    assert!(safa::build_genesis(&cov, &gen_opts).is_err());
    let mainnet_cov =
        safa::create_covenant("mainnet", 4, safa::Emission::BITCOIN_ON_FOUR_THREADS).unwrap();
    assert!(safa::build_genesis_with_switch(&mainnet_cov, &gen_opts, 997_999).is_err());
    assert!(
        safa::build_genesis_with_switch(&mainnet_cov, &gen_opts, safa::LOCKTIME_THRESHOLD).is_err()
    );
    let chipnet_cov =
        safa::create_covenant("chipnet", 4, safa::Emission::BITCOIN_ON_FOUR_THREADS).unwrap();
    let chipnet_gen_opts = GenesisOptions {
        funding: Funding {
            value_satoshis: 100_000,
            ..gen_opts.funding.clone()
        },
        ..gen_opts
    };
    assert!(safa::build_genesis_with_switch(&chipnet_cov, &chipnet_gen_opts, 0).is_err());
    assert!(safa::build_genesis_with_switch(&chipnet_cov, &chipnet_gen_opts, 332_451).is_err());
    assert!(safa::build_genesis_with_switch(&chipnet_cov, &chipnet_gen_opts, 332_450).is_ok());
}

#[test]
fn claims_at_switch_minus_one_switch_and_switch_plus_one() {
    // Use a mainnet-like narrow band so 10x easier post-switch block fails when unpinned (0).
    let switch_height = 1_000_000_u32;
    let activation_time = 1_810_382_400_u32;
    let params = safa::NetworkParameters {
        interval_switch: None,
        switch_activation_time: activation_time,
        min_switch_height: 998_000,
        switch_interval: 60,
        pow_limit_override: Some(safa::max_token_target()),
        cash_address_prefix: "bchreg",
        ..safa::network_parameters("mainnet").unwrap()
    };
    let cov = safa::create_covenant_for(
        "regtest",
        &params,
        4,
        safa::Emission::BITCOIN_ON_FOUR_THREADS,
    )
    .unwrap();
    let on_schedule = |parent_height: u32, sw: u32| -> u32 {
        let parent_ticks = params.ticks_with_switch(parent_height, sw);
        (i64::from(params.anchor_parent_time) + parent_ticks as i64
            - i64::from(params.anchor_height) * 600
            + 600) as u32
    };
    let anchor_target = safa::set_compact(params.anchor_bits).unwrap();
    let fast_target = anchor_target.mul(&BigInt::from_u64(10));
    let fast_bits = safa::get_compact(&fast_target);

    let make_claim_at = |state_height: u32, h: u32, t: u32, nbits: u32, sw: u32| {
        let vault = Vault {
            category: category(),
            value: 2_000_000,
            token_amount: safa::Emission::BITCOIN_ON_FOUR_THREADS.supply_per_thread,
            commitment: safa::encode_state(&State {
                thread: 0,
                height: state_height,
                target_bits: 0x2000_ffff,
                switch_height: sw,
                ref_bits: None,
            })
            .unwrap(),
        };
        let leaf =
            safa::claim_leaf_for(&cov, &params, &vault, &p2pkh(0x12), None, h, None).unwrap();
        let cb = make_coinbase(
            h,
            &safa::commitment_output(&leaf.leaf_hash, 0, 0),
            &[(312_500_000, p2pkh(0x12))],
            None,
        );
        let header = mine_header(
            &safa::hash256(&cb.coinbase),
            t,
            nbits,
            &safa::expand_token_target(leaf.target_bits).unwrap(),
        );
        let proof = safa::encode_proof(&safa::Proof {
            header,
            height: 0,
            salt: 0,
            aux_branch: vec![],
            head: cb.head,
            tail: cb.tail,
            coinbase_branch: vec![],
        })
        .unwrap();
        safa::build_claim_for(
            &cov,
            &params,
            &Outpoint {
                txid: safa::hash256(b"v"),
                vout: 0,
            },
            &vault,
            &p2pkh(0x12),
            None,
            None,
            &proof,
            safa::ClaimBuildOptions {
                fee_sats: (cov.fee_k + proof.len()) as u64,
                output_sats: 800,
                min_vault_sats: 800,
            },
            None,
        )
        .unwrap()
    };

    // S - 1: identical ticks, lock_height, band, and full VM claim for switch_height = 0 and S.
    let h_before = switch_height - 1;
    let t_before = on_schedule(h_before - 1, 0);
    assert_eq!(
        params.ticks_with_switch(h_before, 0),
        params.ticks_with_switch(h_before, switch_height)
    );
    assert_eq!(
        params.lock_height_with_switch(h_before, 0),
        params.lock_height_with_switch(h_before, switch_height)
    );
    assert!(
        safa::asert_band_ok_with_switch(&params, params.anchor_bits, t_before, h_before, 0)
            .unwrap()
    );
    assert!(
        safa::asert_band_ok_with_switch(
            &params,
            params.anchor_bits,
            t_before,
            h_before,
            switch_height
        )
        .unwrap()
    );
    accepts(&make_claim_at(
        h_before - 1,
        h_before,
        t_before,
        params.anchor_bits,
        0,
    ));
    accepts(&make_claim_at(
        h_before - 1,
        h_before,
        t_before,
        params.anchor_bits,
        switch_height,
    ));

    // S: identical ticks, lock_height, band, and full VM claim for switch_height = 0 and S.
    let t_switch = on_schedule(switch_height - 1, 0);
    assert_eq!(
        params.ticks_with_switch(switch_height, 0),
        params.ticks_with_switch(switch_height, switch_height)
    );
    assert_eq!(
        params.lock_height_with_switch(switch_height, 0),
        params.lock_height_with_switch(switch_height, switch_height)
    );
    assert!(
        safa::asert_band_ok_with_switch(&params, params.anchor_bits, t_switch, switch_height, 0)
            .unwrap()
    );
    assert!(
        safa::asert_band_ok_with_switch(
            &params,
            params.anchor_bits,
            t_switch,
            switch_height,
            switch_height
        )
        .unwrap()
    );
    accepts(&make_claim_at(
        switch_height - 1,
        switch_height,
        t_switch,
        params.anchor_bits,
        0,
    ));
    accepts(&make_claim_at(
        switch_height - 1,
        switch_height,
        t_switch,
        params.anchor_bits,
        switch_height,
    ));

    // S + 1: 10x easier target fails when switch_height = 0 and passes when switch_height = S.
    let h_after = switch_height + 1;
    let t_after = on_schedule(switch_height, switch_height);
    assert!(!safa::asert_band_ok_with_switch(&params, fast_bits, t_after, h_after, 0).unwrap());
    assert!(
        safa::asert_band_ok_with_switch(&params, fast_bits, t_after, h_after, switch_height)
            .unwrap()
    );
    refuses(&make_claim_at(
        switch_height,
        h_after,
        t_after,
        fast_bits,
        0,
    ));
    accepts(&make_claim_at(
        switch_height,
        h_after,
        t_after,
        fast_bits,
        switch_height,
    ));

    // A claim trying to mutate switch_height (0 -> S) is refused.
    let mut bad_claim = make_claim_at(switch_height, h_after, t_after, fast_bits, switch_height);
    let mut in_c = bad_claim.source_outputs[0]
        .token
        .as_ref()
        .unwrap()
        .nft
        .as_ref()
        .unwrap()
        .commitment
        .clone();
    in_c[12..16].copy_from_slice(&0_u32.to_le_bytes());
    *commitment_mut(&mut bad_claim.source_outputs[0]) = in_c;
    refuses(&bad_claim);

    // A top-up trying to mutate switch_height (0 -> S) is refused.
    let mut top = top_up(&bad_claim.source_outputs[0], 100);
    top.transaction.inputs[0].unlocking_bytecode = safa::top_up_unlocking_bytecode(&cov);
    top.source_outputs[0].locking_bytecode = cov.locking_bytecode.clone();
    top.transaction.outputs[0].locking_bytecode = cov.locking_bytecode.clone();
    commitment_mut(&mut top.transaction.outputs[0])[12..16]
        .copy_from_slice(&switch_height.to_le_bytes());
    refuses(&top);
}

const MAINNET_BAND_TRUE_S: u32 = 1_000_000;
const MAINNET_BAND_T: u32 = 1_810_382_400;

/// Regtest parameters with the exact mainnet ASERT band (/2 to x1.05),
/// half-life (172,800 ticks), and activation timestamp, using a CPU-minable
/// anchor target (0x1f400000) well below `max_token_target()` so no PoW clamp hides effects.
fn mainnet_band_regtest_params() -> safa::NetworkParameters {
    safa::NetworkParameters {
        anchor_height: 990_000,
        anchor_parent_time: MAINNET_BAND_T - (MAINNET_BAND_TRUE_S - 990_000) * 600,
        anchor_bits: 0x1f40_0000,
        half_life: 172_800,
        allow_pow_limit: false,
        hard_divisor: 2,
        easy_numerator: 105,
        easy_denominator: 100,
        interval_switch: None,
        switch_activation_time: MAINNET_BAND_T,
        min_switch_height: 998_000,
        switch_interval: 60,
        pow_limit_override: Some(safa::max_token_target()),
        cash_address_prefix: "bchreg",
    }
}

/// Build 12 forged consecutive headers for `forged_s - 11..=forged_s` at the
/// minimum-work timestamps (`H_0..H_5 = T - 1`, `H_6..H_11 = T + 86,400`) and
/// the easiest `nBits` inside the pre-switch ASERT band.
fn make_forged_headers_at_easy_edge(params: &safa::NetworkParameters, forged_s: u32) -> Vec<u8> {
    let t = params.switch_activation_time;
    let mut prev_hash = [0x99_u8; 32];
    let mut out = Vec::with_capacity(safa::SWITCH_PROOF_BYTES);
    for index in 0..12_usize {
        let height = forged_s - 11 + index as u32;
        let time = if index < 6 {
            t - 1
        } else {
            t + safa::SWITCH_MAX_FUTURE_SECONDS
        };
        let computed = safa::asert_target_with_switch(params, height, time, 0)
            .unwrap()
            .expect("height above anchor");
        let easy = computed
            .mul(&BigInt::from_u64(u64::from(params.easy_numerator)))
            .div_mod(&BigInt::from_u64(u64::from(params.easy_denominator)))
            .0;
        let nbits = safa::get_compact(&easy);
        assert!(
            safa::asert_band_ok_with_switch(params, nbits, time, height, 0).unwrap(),
            "forged header {index} at height {height} must pass pre-switch band"
        );
        let target = safa::set_compact(nbits).expect("valid forged nBits");
        let mut header = vec![0_u8; 80];
        header[0..4].copy_from_slice(&0x2000_0000_u32.to_le_bytes());
        header[4..36].copy_from_slice(&prev_hash);
        header[36..68].copy_from_slice(&safa::hash256(&[0xfa, index as u8]));
        header[68..72].copy_from_slice(&time.to_le_bytes());
        header[72..76].copy_from_slice(&nbits.to_le_bytes());
        mine_existing_header(&mut header, &target);
        prev_hash.copy_from_slice(&safa::hash256(&header));
        out.extend_from_slice(&header);
    }
    out
}

fn build_claim_with_header_rule(
    cov: &safa::Covenant,
    params: &safa::NetworkParameters,
    vault: &Vault,
    h: u32,
    t_hdr: u32,
    nbits: u32,
    require_above_header_nbits: bool,
) -> safa::BuiltClaim {
    let leaf = safa::claim_leaf_for(cov, params, vault, &p2pkh(0x12), None, h, None).unwrap();
    let cb = make_coinbase(
        h,
        &safa::commitment_output(&leaf.leaf_hash, 0, 0),
        &[(312_500_000, p2pkh(0x12))],
        None,
    );
    let token_target = safa::expand_token_target(leaf.target_bits).unwrap();
    let header_target = safa::set_compact(nbits).unwrap();
    if require_above_header_nbits {
        assert!(
            token_target.cmp(&header_target).is_gt(),
            "token_target must be easier than header_target to prove hash > header.nBits"
        );
    }
    let mut header = vec![0_u8; 80];
    header[0..4].copy_from_slice(&0x2000_0000_u32.to_le_bytes());
    header[4..36].copy_from_slice(&[0x55; 32]);
    header[36..68].copy_from_slice(&safa::hash256(&cb.coinbase));
    header[68..72].copy_from_slice(&t_hdr.to_le_bytes());
    header[72..76].copy_from_slice(&nbits.to_le_bytes());
    let mut nonce = 0_u32;
    while nonce < (1 << 24) {
        header[76..80].copy_from_slice(&nonce.to_le_bytes());
        let digest = BigInt::from_bytes_le(&safa::hash256(&header));
        let meets_token = digest.cmp(&token_target).is_le();
        let above_nbits = !require_above_header_nbits || digest.cmp(&header_target).is_gt();
        if meets_token && above_nbits {
            break;
        }
        nonce += 1;
    }
    assert!(nonce < (1 << 24), "claim test mining exceeded its budget");
    let proof = safa::encode_proof(&safa::Proof {
        header,
        height: 0,
        salt: 0,
        aux_branch: vec![],
        head: cb.head,
        tail: cb.tail,
        coinbase_branch: vec![],
    })
    .unwrap();
    safa::build_claim_for(
        cov,
        params,
        &Outpoint {
            txid: safa::hash256(b"vault"),
            vout: 0,
        },
        vault,
        &p2pkh(0x12),
        None,
        None,
        &proof,
        safa::ClaimBuildOptions {
            fee_sats: (cov.fee_k + proof.len()) as u64,
            output_sats: 800,
            min_vault_sats: 800,
        },
        None,
    )
    .unwrap()
}

#[test]
fn forged_activation_above_true_switch_freezes_real_miners_and_lets_attacker_claim_alone() {
    let params = mainnet_band_regtest_params();
    let true_s = MAINNET_BAND_TRUE_S;
    let t = MAINNET_BAND_T;
    let forged_s = true_s + 40;
    let (cov, mut vault_pre) = easy_unpinned_vault(&params, true_s - 1, 0);
    // Start token target above the post-switch 1-minute header target so standalone
    // mining can demonstrably produce hash <= T_claim and hash > SetCompact(header.nBits).
    vault_pre.commitment = safa::encode_state(&State {
        thread: 0,
        height: true_s - 1,
        target_bits: 0x207f_ffff,
        switch_height: 0,
        ref_bits: None,
    })
    .unwrap();

    // First execute a real pre-switch claim at true_s so the vault is freshly claimed.
    let pre_nbits = safa::get_compact(
        &safa::asert_target_with_switch(&params, true_s, t - 600, 0)
            .unwrap()
            .unwrap(),
    );
    let pre_claim =
        build_claim_with_header_rule(&cov, &params, &vault_pre, true_s, t, pre_nbits, false);
    accepts(&pre_claim);
    let fresh_out = &pre_claim.transaction.outputs[0];
    let fresh_vault = Vault {
        category: fresh_out.token.as_ref().unwrap().category.clone(),
        value: fresh_out.value_satoshis,
        token_amount: fresh_out.token.as_ref().unwrap().amount,
        commitment: fresh_out
            .token
            .as_ref()
            .unwrap()
            .nft
            .as_ref()
            .unwrap()
            .commitment
            .clone(),
    };
    assert_eq!(
        safa::decode_state(&fresh_vault.commitment).unwrap().height,
        true_s
    );
    assert_eq!(
        safa::decode_state(&fresh_vault.commitment)
            .unwrap()
            .switch_height,
        0
    );

    // Activate that freshly claimed vault at forged_s = true_s + 40.
    let forged_headers = make_forged_headers_at_easy_edge(&params, forged_s);
    let built_act = safa::build_activate_switch_for(
        &cov,
        &params,
        &Outpoint {
            txid: safa::hash256(b"fresh"),
            vout: 0,
        },
        &fresh_vault,
        &Funding {
            txid: safa::hash256(b"attacker"),
            vout: 0,
            value_satoshis: 10_000,
            locking_bytecode: vec![0x51],
        },
        &p2pkh(0x88),
        &forged_headers,
        forged_s,
        1,
    )
    .expect("forged activation at true_s + 40 must build");
    eval_activate(&built_act.transaction, &built_act.source_outputs)
        .expect("forged activation at true_s + 40 must pass VM");
    let forged_vault = Vault {
        commitment: built_act.next_state.clone(),
        ..fresh_vault.clone()
    };
    let mut honest_commitment = fresh_vault.commitment.clone();
    honest_commitment[12..16].copy_from_slice(&true_s.to_le_bytes());
    let honest_vault = Vault {
        commitment: honest_commitment,
        ..fresh_vault
    };

    // At later block h_later = true_s + 60, a real BCH header passes on the honest pin
    // and fails on the forged pin.
    let h_later = true_s + 60;
    let t_parent = t + 59 * 60;
    let t_hdr = t + 60 * 60;
    let real_nbits = safa::get_compact(
        &safa::asert_target_with_switch(&params, h_later, t_parent, true_s)
            .unwrap()
            .unwrap(),
    );
    accepts(&build_claim_with_header_rule(
        &cov,
        &params,
        &honest_vault,
        h_later,
        t_hdr,
        real_nbits,
        false,
    ));
    refuses(&build_claim_with_header_rule(
        &cov,
        &params,
        &forged_vault,
        h_later,
        t_hdr,
        real_nbits,
        false,
    ));

    // A standalone SAFA-only attacker sets header.nBits to the contract's expected target
    // and mines only to T_claim (hash > SetCompact(expected_nbits)).
    let expected_nbits = safa::get_compact(
        &safa::asert_target_with_switch(&params, h_later, t_hdr, forged_s)
            .unwrap()
            .unwrap(),
    );
    let attacker_claim = build_claim_with_header_rule(
        &cov,
        &params,
        &forged_vault,
        h_later,
        t_hdr,
        expected_nbits,
        true,
    );
    accepts(&attacker_claim);
    assert_eq!(
        attacker_claim.transaction.locktime,
        params.lock_height_with_switch(h_later, true_s) + 36
    );
}

#[test]
fn wrong_pin_above_true_switch_boundary_at_d_22_and_d_23() {
    let params = mainnet_band_regtest_params();
    let true_s = MAINNET_BAND_TRUE_S;
    let t = MAINNET_BAND_T;
    let h = true_s + 100;
    let t_parent = t + 99 * 60;
    let t_hdr = t + 100 * 60;
    let real_nbits = safa::get_compact(
        &safa::asert_target_with_switch(&params, h, t_parent, true_s)
            .unwrap()
            .unwrap(),
    );
    assert!(
        safa::asert_band_ok_with_switch(&params, real_nbits, t_parent, h, true_s + 22).unwrap()
    );
    assert!(
        !safa::asert_band_ok_with_switch(&params, real_nbits, t_parent, h, true_s + 23).unwrap()
    );

    for (d, real_header_passes) in [(22_u32, true), (23_u32, false)] {
        let forged_s = true_s + d;
        let (cov, vault) = easy_unpinned_vault(&params, true_s, 0);
        let forged_headers = make_forged_headers_at_easy_edge(&params, forged_s);
        let built_act = safa::build_activate_switch_for(
            &cov,
            &params,
            &Outpoint {
                txid: safa::hash256(b"vault"),
                vout: 0,
            },
            &vault,
            &Funding {
                txid: safa::hash256(b"attacker"),
                vout: 0,
                value_satoshis: 10_000,
                locking_bytecode: vec![0x51],
            },
            &p2pkh(0x88),
            &forged_headers,
            forged_s,
            1,
        )
        .unwrap();
        eval_activate(&built_act.transaction, &built_act.source_outputs)
            .expect("both D=22 and D=23 forged activations pass");
        let pinned_vault = Vault {
            commitment: built_act.next_state,
            ..vault
        };
        let claim =
            build_claim_with_header_rule(&cov, &params, &pinned_vault, h, t_hdr, real_nbits, false);
        if real_header_passes {
            accepts(&claim);
        } else {
            refuses(&claim);
        }
    }
}

#[test]
fn forged_activation_below_true_switch_on_dormant_thread_boundary_and_takeover() {
    let params = mainnet_band_regtest_params();
    let true_s = MAINNET_BAND_TRUE_S;
    let t = MAINNET_BAND_T;
    let h = true_s + 100;
    let t_parent = t + 99 * 60;
    let t_hdr = t + 100 * 60;
    let real_nbits = safa::get_compact(
        &safa::asert_target_with_switch(&params, h, t_parent, true_s)
            .unwrap()
            .unwrap(),
    );

    // Hard-edge /2 boundary below true_s: zero skew (-320 in, -321 out), +60s skew (-319 in, -320 out).
    assert!(
        safa::asert_band_ok_with_switch(&params, real_nbits, t_parent, h, true_s - 320).unwrap()
    );
    assert!(
        !safa::asert_band_ok_with_switch(&params, real_nbits, t_parent, h, true_s - 321).unwrap()
    );
    assert!(safa::asert_band_ok_with_switch(&params, real_nbits, t_hdr, h, true_s - 319).unwrap());
    assert!(!safa::asert_band_ok_with_switch(&params, real_nbits, t_hdr, h, true_s - 320).unwrap());

    // Dormant vault claimed 400 blocks before true_s; forge switch at true_s - 321.
    let forged_s = true_s - 321;
    let (cov, vault) = easy_unpinned_vault(&params, true_s - 400, 0);
    let forged_headers = make_forged_headers_at_easy_edge(&params, forged_s);
    let anchor_target = safa::set_compact(params.anchor_bits).unwrap();
    for hdr in forged_headers.as_chunks::<80>().0 {
        let hdr_bits = u32::from_le_bytes(hdr[72..76].try_into().unwrap());
        assert!(
            safa::set_compact(hdr_bits)
                .unwrap()
                .cmp(&anchor_target)
                .is_gt(),
            "forged dormant header target must be strictly easier than anchor target"
        );
    }
    let built_act = safa::build_activate_switch_for(
        &cov,
        &params,
        &Outpoint {
            txid: safa::hash256(b"dormant"),
            vout: 0,
        },
        &vault,
        &Funding {
            txid: safa::hash256(b"attacker"),
            vout: 0,
            value_satoshis: 10_000,
            locking_bytecode: vec![0x51],
        },
        &p2pkh(0x88),
        &forged_headers,
        forged_s,
        1,
    )
    .unwrap();
    eval_activate(&built_act.transaction, &built_act.source_outputs)
        .expect("forged dormant activation at true_s - 321 must pass");
    let forged_vault = Vault {
        commitment: built_act.next_state,
        ..vault
    };

    // Real BCH header refused; standalone SAFA-only header with expected nBits accepted immediately.
    refuses(&build_claim_with_header_rule(
        &cov,
        &params,
        &forged_vault,
        h,
        t_hdr,
        real_nbits,
        false,
    ));
    let expected_nbits = safa::get_compact(
        &safa::asert_target_with_switch(&params, h, t_hdr, forged_s)
            .unwrap()
            .unwrap(),
    );
    let attacker_claim =
        build_claim_with_header_rule(&cov, &params, &forged_vault, h, t_hdr, expected_nbits, true);
    accepts(&attacker_claim);
    assert!(attacker_claim.transaction.locktime < params.lock_height_with_switch(h, true_s));
}
