// SPDX-FileCopyrightText: 2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Public-data-only claim and genesis transaction construction.

use libauth::{
    ResolvedTransactionCommon, create_virtual_machine_bch_2026, encode_data_push,
    encode_transaction_bch,
};

use crate::{
    BigInt, Covenant, Economics, Input, LOCKTIME_THRESHOLD, Leaf, MAX_FEE_RATE,
    MAX_PAYOUT_SCRIPT_BYTES, MAX_SPLIT_BPS, MAX_UNLOCKING_BYTES, MIN_FEE_RATE, NetworkParameters,
    Nft, NonFungibleTokenCapability, OUTPUT_SATS, Output, Proof, SWITCH_CONFIRM_SECONDS,
    SWITCH_MAX_FUTURE_SECONDS, SWITCH_PROOF_BYTES, SWITCH_PROOF_HEADERS, Shares, SplitCommitment,
    State, Token, TransactionCommon, asert_band_ok_with_switch, claim_target_bits, coinbase_height,
    decode_header_bits_with_limit, decode_proof, decode_state_for, encode_state,
    expand_token_target, hash256, leaf_hash, legacy_claim_target_bits, network_parameters,
    next_state_target_bits, read_uint32, split_ext, split_preimage,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Vault {
    /// Token category in display order, as a transaction identifier is shown.
    pub category: Vec<u8>,
    pub value: u64,
    pub token_amount: u64,
    pub commitment: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Split {
    pub donation_bps: u16,
    pub donation_locking_bytecode: Vec<u8>,
    pub fee_bps: u16,
    pub fee_locking_bytecode: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outpoint {
    pub txid: Vec<u8>,
    pub vout: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaimLeaf {
    pub state: State,
    pub height_delta: u32,
    /// The ticks from the state's block to the coinbase's, by the pinned
    /// switch: what the target eases by.
    pub tick_delta: u64,
    pub target_bits: u32,
    pub next_target_bits: u32,
    pub preimage: Vec<u8>,
    pub payout_hash: Vec<u8>,
    pub leaf: Leaf,
    pub leaf_hash: Vec<u8>,
}

/// Build the height-dependent token leaf for a vault and payout commitment,
/// using the claim's maximum allowed target (`T_claim`).
pub fn claim_leaf(
    covenant: &Covenant,
    vault: &Vault,
    payout: &[u8],
    split: Option<&Split>,
    height: u32,
) -> Result<ClaimLeaf, String> {
    claim_leaf_with_target(covenant, vault, payout, split, height, None)
}

/// Build the token leaf for a vault and payout commitment, optionally binding
/// a canonical `leaf_target_bits` at or harder than the claim target. The
/// retired market covenant requires exact target equality and refuses an
/// override.
pub fn claim_leaf_with_target(
    covenant: &Covenant,
    vault: &Vault,
    payout: &[u8],
    split: Option<&Split>,
    height: u32,
    leaf_target_bits: Option<u32>,
) -> Result<ClaimLeaf, String> {
    claim_leaf_for(
        covenant,
        &network_parameters(&covenant.network)?,
        vault,
        payout,
        split,
        height,
        leaf_target_bits,
    )
}

/// [`claim_leaf_with_target`] for explicit `parameters`, such as a regtest
/// deployment compiled with [`crate::create_covenant_for`].
pub fn claim_leaf_for(
    covenant: &Covenant,
    parameters: &NetworkParameters,
    vault: &Vault,
    payout: &[u8],
    split: Option<&Split>,
    height: u32,
    leaf_target_bits: Option<u32>,
) -> Result<ClaimLeaf, String> {
    let state = decode_state_for(&covenant.economics, &vault.commitment)?;
    if height >= LOCKTIME_THRESHOLD {
        return Err("the height must be a block height".into());
    }
    if state.height >= height {
        return Err("the coinbase is not newer than the thread state".into());
    }
    if payout.len() > MAX_PAYOUT_SCRIPT_BYTES
        || split.is_some_and(|split| {
            split.donation_locking_bytecode.len() > MAX_PAYOUT_SCRIPT_BYTES
                || split.fee_locking_bytecode.len() > MAX_PAYOUT_SCRIPT_BYTES
        })
    {
        return Err(
            "claim outputs pay scripts of at most 35 bytes: P2PKH, P2SH20 or P2SH32".into(),
        );
    }
    let height_delta = height - state.height;
    let switch_height = match covenant.economics {
        Economics::Halving(_) => state.switch_height,
        Economics::Market { .. } => parameters.default_switch_height(),
    };
    let tick_delta = parameters
        .tick_delta_with_switch(state.height, height, switch_height)
        .ok_or("the coinbase is not newer than the thread state")?;
    let (claim_bits, next_target_bits) = match covenant.economics {
        Economics::Halving(_) => (
            claim_target_bits(state.target_bits, tick_delta, covenant.threads)?,
            next_state_target_bits(state.target_bits, tick_delta, covenant.threads)?,
        ),
        Economics::Market { .. } => {
            let bits = legacy_claim_target_bits(state.target_bits, tick_delta, covenant.threads)?;
            (bits, bits)
        }
    };
    let target_bits = match (covenant.economics, leaf_target_bits) {
        (_, None) => claim_bits,
        (Economics::Halving(_), Some(bits)) => {
            let leaf_target = expand_token_target(bits)?;
            let claim_target = expand_token_target(claim_bits)?;
            if leaf_target.cmp(&claim_target).is_gt() {
                return Err("leaf_target_bits is easier than the claim target".into());
            }
            bits
        }
        (Economics::Market { .. }, Some(_)) => {
            return Err("the retired market covenant does not accept leaf_target_bits".into());
        }
    };
    let preimage = match split {
        None => Vec::with_capacity(0),
        Some(split) => split_preimage(&SplitCommitment {
            donation_bps: split.donation_bps,
            donation_hash: if split.donation_bps == 0 {
                vec![0; 32]
            } else {
                hash256(&split.donation_locking_bytecode)
            },
            fee_bps: split.fee_bps,
            fee_hash: if split.fee_bps == 0 {
                vec![0; 32]
            } else {
                hash256(&split.fee_locking_bytecode)
            },
        })?,
    };
    let payout_hash = hash256(payout);
    let leaf = Leaf {
        category: vault.category.iter().rev().copied().collect(),
        lock_hash: covenant.lock_hash.clone(),
        state_hash: hash256(&vault.commitment),
        payout_hash: payout_hash.clone(),
        target_bits,
        ext: split_ext(&preimage),
    };
    let leaf_hash = leaf_hash(&leaf)?;
    Ok(ClaimLeaf {
        state,
        height_delta,
        tick_delta,
        target_bits,
        next_target_bits,
        preimage,
        payout_hash,
        leaf,
        leaf_hash,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaimPlan {
    pub proof: Vec<u8>,
    pub parts: Proof,
    pub height: u32,
    pub height_delta: u32,
    pub target_bits: u32,
    pub next_target_bits: u32,
    pub leaf: Leaf,
    pub leaf_hash: Vec<u8>,
    pub preimage: Vec<u8>,
    pub payout_hash: Vec<u8>,
    pub reward: u64,
    pub shares: Shares,
    pub outputs: Vec<Output>,
    pub next_state: Vec<u8>,
    pub size_bound: usize,
}

fn fungible_output(vault: &Vault, amount: u64, script: &[u8]) -> Output {
    Output {
        locking_bytecode: script.to_vec(),
        value_satoshis: OUTPUT_SATS,
        token: Some(Token {
            category: vault.category.clone(),
            amount,
            nft: None,
        }),
    }
}

/// Plan all outputs, state fields, and fee bounds for one claim.
pub fn plan_claim(
    covenant: &Covenant,
    vault: &Vault,
    payout: &[u8],
    split: Option<&Split>,
    proof: &[u8],
) -> Result<ClaimPlan, String> {
    plan_claim_with_leaf_target(covenant, vault, payout, split, None, proof)
}

/// [`plan_claim`] with an optional canonical `leaf_target_bits` at or harder
/// than the claim target.
pub fn plan_claim_with_leaf_target(
    covenant: &Covenant,
    vault: &Vault,
    payout: &[u8],
    split: Option<&Split>,
    leaf_target_bits: Option<u32>,
    proof: &[u8],
) -> Result<ClaimPlan, String> {
    plan_claim_for(
        covenant,
        &network_parameters(&covenant.network)?,
        vault,
        payout,
        split,
        leaf_target_bits,
        proof,
    )
}

/// [`plan_claim_with_leaf_target`] for explicit `parameters`.
pub fn plan_claim_for(
    covenant: &Covenant,
    parameters: &NetworkParameters,
    vault: &Vault,
    payout: &[u8],
    split: Option<&Split>,
    leaf_target_bits: Option<u32>,
    proof: &[u8],
) -> Result<ClaimPlan, String> {
    let parts = decode_proof(proof)?;
    let height = coinbase_height(&parts.head)?;
    let info = claim_leaf_for(
        covenant,
        parameters,
        vault,
        payout,
        split,
        height,
        leaf_target_bits,
    )?;
    let reward = covenant.economics.reward(vault.token_amount);
    if reward == 0 {
        // A market vault could buy tokens back; a vault of this covenant
        // only ever loses them, so its emission is over for good.
        return Err(match covenant.economics {
            Economics::Market { .. } => "the vault has too few tokens for a reward",
            Economics::Halving(_) => "the thread's emission is over: its reward has halved to 0",
        }
        .into());
    }
    let shares = match split {
        None => Shares {
            miner: reward,
            donation: 0,
            fee: 0,
        },
        Some(split) => {
            if split.donation_bps > MAX_SPLIT_BPS || split.fee_bps > MAX_SPLIT_BPS {
                return Err("a split slot is not canonical".into());
            }
            covenant.economics.shares(
                reward,
                split.donation_bps,
                split.fee_bps,
                vault.value,
                vault.token_amount,
            )
        }
    };
    let mut outputs = Vec::with_capacity(3);
    if shares.miner > 0 {
        outputs.push(fungible_output(vault, shares.miner, payout));
    }
    if let Some(split) = split {
        if shares.donation > 0 {
            outputs.push(fungible_output(
                vault,
                shares.donation,
                &split.donation_locking_bytecode,
            ));
        }
        if shares.fee > 0 {
            outputs.push(fungible_output(
                vault,
                shares.fee,
                &split.fee_locking_bytecode,
            ));
        }
    }
    let next_state = encode_state(&State {
        thread: info.state.thread,
        height,
        target_bits: info.next_target_bits,
        switch_height: match covenant.economics {
            Economics::Halving(_) => info.state.switch_height,
            Economics::Market { .. } => 0,
        },
        ref_bits: match covenant.economics {
            Economics::Halving(_) => None,
            Economics::Market { .. } => Some(read_uint32(&parts.header, 72)),
        },
    })?;
    let size_bound = covenant
        .fee_k
        .checked_add(proof.len())
        .ok_or("claim size overflow")?;
    Ok(ClaimPlan {
        proof: proof.to_vec(),
        parts,
        height,
        height_delta: info.height_delta,
        target_bits: info.target_bits,
        next_target_bits: info.next_target_bits,
        leaf: info.leaf,
        leaf_hash: info.leaf_hash,
        preimage: info.preimage,
        payout_hash: info.payout_hash,
        reward,
        shares,
        outputs,
        next_state,
        size_bound,
    })
}

/// A top-up unlocks with the redeem script alone.
pub fn top_up_unlocking_bytecode(covenant: &Covenant) -> Vec<u8> {
    encode_data_push(&covenant.redeem_script)
}

/// Build the claim arguments and redeem push, enforcing the relay limit.
/// This covenant takes `[split, payout_hash, leaf_bits, proof]`; the retired
/// market covenant takes three arguments without `leaf_bits`.
pub fn claim_unlocking_bytecode(
    covenant: &Covenant,
    preimage: &[u8],
    payout_hash: &[u8],
    leaf_target_bits: u32,
    proof: &[u8],
) -> Result<Vec<u8>, String> {
    let mut unlocking = Vec::with_capacity(
        preimage.len() + payout_hash.len() + proof.len() + covenant.redeem_script.len() + 17,
    );
    unlocking.extend_from_slice(&encode_data_push(preimage));
    unlocking.extend_from_slice(&encode_data_push(payout_hash));
    if matches!(covenant.economics, Economics::Halving(_)) {
        unlocking.extend_from_slice(&encode_data_push(&leaf_target_bits.to_le_bytes()));
    }
    unlocking.extend_from_slice(&encode_data_push(proof));
    unlocking.extend_from_slice(&encode_data_push(&covenant.redeem_script));
    if unlocking.len() > MAX_UNLOCKING_BYTES {
        return Err("the claim exceeds the 10,000-byte unlocking limit".into());
    }
    Ok(unlocking)
}

/// The actual vault output used as the claim's source output in the VM.
pub fn vault_source_output(covenant: &Covenant, vault: &Vault) -> Output {
    Output {
        locking_bytecode: covenant.locking_bytecode.clone(),
        value_satoshis: vault.value,
        token: Some(Token {
            category: vault.category.clone(),
            amount: vault.token_amount,
            nft: Some(Nft {
                capability: NonFungibleTokenCapability::Mutable,
                commitment: vault.commitment.clone(),
            }),
        }),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuiltClaim {
    pub plan: ClaimPlan,
    pub fee: u64,
    pub size: usize,
    pub transaction: TransactionCommon,
    pub source_outputs: Vec<Output>,
}

/// Construct a complete unsigned claim; the covenant requires no signature.
#[allow(clippy::too_many_arguments)]
pub fn build_claim(
    covenant: &Covenant,
    outpoint: &Outpoint,
    vault: &Vault,
    payout: &[u8],
    split: Option<&Split>,
    proof: &[u8],
    fee_rate: u32,
    locktime: Option<u32>,
) -> Result<BuiltClaim, String> {
    build_claim_with_leaf_target(
        covenant, outpoint, vault, payout, split, None, proof, fee_rate, locktime,
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClaimBuildOptions {
    pub fee_sats: u64,
    pub output_sats: u64,
    pub min_vault_sats: u64,
}

/// [`build_claim`] with an optional canonical `leaf_target_bits` at or harder
/// than the claim target. Uses the 2026 relay defaults (`fee_rate` 1..=3,
/// 800 satoshis per share output, and at least 800 satoshis kept in the
/// vault).
#[allow(clippy::too_many_arguments)]
pub fn build_claim_with_leaf_target(
    covenant: &Covenant,
    outpoint: &Outpoint,
    vault: &Vault,
    payout: &[u8],
    split: Option<&Split>,
    leaf_target_bits: Option<u32>,
    proof: &[u8],
    fee_rate: u32,
    locktime: Option<u32>,
) -> Result<BuiltClaim, String> {
    if !(MIN_FEE_RATE..=MAX_FEE_RATE).contains(&fee_rate) {
        return Err("fee_rate must be 1, 2 or 3 satoshis per byte".into());
    }
    let size_bound = covenant
        .fee_k
        .checked_add(proof.len())
        .ok_or("claim size overflow")?;
    let fee_sats = u64::try_from(size_bound)
        .map_err(|_| "claim fee overflow")?
        .checked_mul(u64::from(fee_rate))
        .ok_or("claim fee overflow")?;
    build_claim_with_options(
        covenant,
        outpoint,
        vault,
        payout,
        split,
        leaf_target_bits,
        proof,
        ClaimBuildOptions {
            fee_sats,
            output_sats: OUTPUT_SATS,
            min_vault_sats: OUTPUT_SATS,
        },
        locktime,
    )
}

/// [`build_claim_with_leaf_target`] with explicit satoshi amounts for fee,
/// share outputs, and the surviving vault floor (this covenant permits
/// `0 <= fee_sats <= 3 * size_bound`, `0 <= output_sats <= 800`, and
/// `min_vault_sats >= 0`; the retired market covenant keeps its 2026 floors).
#[allow(clippy::too_many_arguments)]
pub fn build_claim_with_options(
    covenant: &Covenant,
    outpoint: &Outpoint,
    vault: &Vault,
    payout: &[u8],
    split: Option<&Split>,
    leaf_target_bits: Option<u32>,
    proof: &[u8],
    options: ClaimBuildOptions,
    locktime: Option<u32>,
) -> Result<BuiltClaim, String> {
    build_claim_for(
        covenant,
        &network_parameters(&covenant.network)?,
        outpoint,
        vault,
        payout,
        split,
        leaf_target_bits,
        proof,
        options,
        locktime,
    )
}

/// [`build_claim_with_options`] for explicit `parameters`.
#[allow(clippy::too_many_arguments)]
pub fn build_claim_for(
    covenant: &Covenant,
    parameters: &NetworkParameters,
    outpoint: &Outpoint,
    vault: &Vault,
    payout: &[u8],
    split: Option<&Split>,
    leaf_target_bits: Option<u32>,
    proof: &[u8],
    options: ClaimBuildOptions,
    locktime: Option<u32>,
) -> Result<BuiltClaim, String> {
    if outpoint.txid.len() != 32 {
        return Err("outpoint.txid must be 32 bytes".into());
    }
    if options.output_sats > OUTPUT_SATS {
        return Err("output_sats must be at most 800 satoshis".into());
    }
    let mut plan = plan_claim_for(
        covenant,
        parameters,
        vault,
        payout,
        split,
        leaf_target_bits,
        proof,
    )?;
    let size_bound = u64::try_from(plan.size_bound).map_err(|_| "claim fee overflow")?;
    let max_fee = size_bound
        .checked_mul(u64::from(MAX_FEE_RATE))
        .ok_or("claim fee overflow")?;
    match covenant.economics {
        Economics::Halving(_) => {
            if options.fee_sats > max_fee {
                return Err("fee_sats must be at most 3 * size_bound".into());
            }
        }
        Economics::Market { .. } => {
            if options.fee_sats < size_bound || options.fee_sats > max_fee {
                return Err("fee_sats must be between size_bound and 3 * size_bound".into());
            }
            if options.output_sats != OUTPUT_SATS {
                return Err(
                    "the retired market covenant requires 800 satoshis per share output".into(),
                );
            }
            if options.min_vault_sats < OUTPUT_SATS {
                return Err(
                    "the retired market covenant requires at least 800 satoshis in the vault"
                        .into(),
                );
            }
        }
    }
    for output in &mut plan.outputs {
        output.value_satoshis = options.output_sats;
    }
    let fee = options.fee_sats;
    let paid = options
        .output_sats
        .checked_mul(plan.outputs.len() as u64)
        .ok_or("claim outputs overflow")?;
    let vault_value = vault
        .value
        .checked_sub(fee)
        .and_then(|value| value.checked_sub(paid))
        .filter(|value| *value >= options.min_vault_sats)
        .ok_or_else(|| {
            if options.min_vault_sats == OUTPUT_SATS {
                "the vault cannot pay the claim fee and outputs and keep 800 satoshis".into()
            } else {
                format!(
                    "the vault cannot pay the claim fee and outputs and keep {} satoshis",
                    options.min_vault_sats
                )
            }
        })?;
    // The covenant locks a claim to its coinbase block's ticks in the
    // 600-tick units of a lock height, rounded up (Function 21).
    let switch_height = match covenant.economics {
        Economics::Halving(_) => {
            decode_state_for(&covenant.economics, &vault.commitment)?.switch_height
        }
        Economics::Market { .. } => parameters.default_switch_height(),
    };
    let lock_height = parameters.lock_height_with_switch(plan.height, switch_height);
    let locktime = locktime.unwrap_or(lock_height);
    if locktime < lock_height || locktime >= LOCKTIME_THRESHOLD {
        return Err(format!(
            "the locktime must be a lock height at or above {lock_height}, the coinbase block's"
        ));
    }
    let source_outputs = vec![vault_source_output(covenant, vault)];
    let mut outputs = Vec::with_capacity(1 + plan.outputs.len());
    outputs.push(Output {
        locking_bytecode: covenant.locking_bytecode.clone(),
        value_satoshis: vault_value,
        token: Some(Token {
            category: vault.category.clone(),
            amount: vault.token_amount - plan.reward,
            nft: Some(Nft {
                capability: NonFungibleTokenCapability::Mutable,
                commitment: plan.next_state.clone(),
            }),
        }),
    });
    outputs.extend_from_slice(&plan.outputs);
    let transaction = TransactionCommon {
        version: 2,
        locktime,
        inputs: vec![Input {
            outpoint_transaction_hash: outpoint.txid.clone(),
            outpoint_index: outpoint.vout,
            sequence_number: 0xfffffffe,
            unlocking_bytecode: claim_unlocking_bytecode(
                covenant,
                &plan.preimage,
                &plan.payout_hash,
                plan.target_bits,
                proof,
            )?,
        }],
        outputs,
    };
    let size = encode_transaction_bch(&transaction).len();
    Ok(BuiltClaim {
        plan,
        fee,
        size,
        transaction,
        source_outputs,
    })
}

/// Verify a resolved transaction with BCH 2026 standard relay rules enabled.
pub fn verify_transaction(
    transaction: &TransactionCommon,
    source_outputs: &[Output],
) -> Result<(), String> {
    create_virtual_machine_bch_2026(Some(true)).verify(&ResolvedTransactionCommon {
        transaction: transaction.clone(),
        source_outputs: source_outputs.to_vec(),
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Funding {
    pub txid: Vec<u8>,
    pub vout: u32,
    pub value_satoshis: u64,
    pub locking_bytecode: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GenesisOptions {
    pub funding: Funding,
    pub change_locking_bytecode: Vec<u8>,
    pub seed_sats: u64,
    pub start_height: u32,
    pub target_bits: u32,
    pub fee_rate: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuiltGenesis {
    pub transaction: TransactionCommon,
    pub fee: u64,
    pub size: usize,
    pub vaults: Vec<Output>,
}

/// Prepare genesis vaults and change without signing or creating a minting baton.
/// Initializes `switch_height` to the network's default pinned switch (332,450 on
/// chipnet, 0 on mainnet).
pub fn build_genesis(
    covenant: &Covenant,
    options: &GenesisOptions,
) -> Result<BuiltGenesis, String> {
    let switch_height = network_parameters(&covenant.network)?.default_switch_height();
    build_genesis_with_switch(covenant, options, switch_height)
}

/// [`build_genesis`] with an explicit initial `switch_height` (0 = unpinned).
pub fn build_genesis_with_switch(
    covenant: &Covenant,
    options: &GenesisOptions,
    switch_height: u32,
) -> Result<BuiltGenesis, String> {
    if options.funding.vout != 0 {
        return Err("the funding output must be output 0 of its transaction".into());
    }
    if options.funding.txid.len() != 32 {
        return Err("funding.txid must be 32 bytes".into());
    }
    let emission = covenant
        .economics
        .emission()
        .ok_or("genesis creates vaults of this covenant only, never of the retired market one")?;
    emission.check(covenant.threads)?;
    if options.seed_sats < 10_000 {
        return Err("seed_sats must be at least 10,000 satoshis per thread".into());
    }
    if options.fee_rate == 0 {
        return Err("fee_rate must be positive".into());
    }
    if switch_height >= LOCKTIME_THRESHOLD {
        return Err("switch_height must remain a block height".into());
    }
    if let Ok(parameters) = network_parameters(&covenant.network) {
        if let Some(known) = parameters.interval_switch {
            if switch_height != known.height {
                return Err(format!(
                    "switch_height must be {} on {} (0 or any other value is refused)",
                    known.height, covenant.network
                ));
            }
        } else if switch_height != 0 && switch_height < parameters.min_switch_height {
            return Err("switch_height is below min_switch_height".into());
        }
    }
    let mut vaults = Vec::with_capacity(covenant.threads as usize);
    for thread in 0..covenant.threads {
        vaults.push(Output {
            locking_bytecode: covenant.locking_bytecode.clone(),
            value_satoshis: options.seed_sats,
            token: Some(Token {
                category: options.funding.txid.clone(),
                amount: emission.supply_per_thread,
                nft: Some(Nft {
                    capability: NonFungibleTokenCapability::Mutable,
                    commitment: encode_state(&State {
                        thread,
                        height: options.start_height,
                        target_bits: options.target_bits,
                        switch_height,
                        ref_bits: None,
                    })?,
                }),
            }),
        });
    }
    let mut outputs = Vec::with_capacity(vaults.len() + 1);
    outputs.extend_from_slice(&vaults);
    outputs.push(Output {
        locking_bytecode: options.change_locking_bytecode.clone(),
        value_satoshis: 0,
        token: None,
    });
    let mut transaction = TransactionCommon {
        version: 2,
        locktime: 0,
        inputs: vec![Input {
            outpoint_transaction_hash: options.funding.txid.clone(),
            outpoint_index: 0,
            sequence_number: 0xffffffff,
            unlocking_bytecode: Vec::with_capacity(0),
        }],
        outputs,
    };
    // Worst-case P2PKH ECDSA signature and public-key pushes add 108 bytes.
    let size = encode_transaction_bch(&transaction)
        .len()
        .checked_add(108)
        .ok_or("genesis size overflow")?;
    let fee = (size as u64)
        .checked_mul(u64::from(options.fee_rate))
        .ok_or("genesis fee overflow")?;
    let seeded = options
        .seed_sats
        .checked_mul(u64::from(covenant.threads))
        .ok_or("genesis seed overflow")?;
    let change = options
        .funding
        .value_satoshis
        .checked_sub(seeded)
        .and_then(|value| value.checked_sub(fee))
        .filter(|value| *value >= 546)
        .ok_or("the funding output cannot pay the vaults, fee and change")?;
    transaction
        .outputs
        .last_mut()
        .ok_or("genesis has no change output")?
        .value_satoshis = change;
    Ok(BuiltGenesis {
        transaction,
        fee,
        size,
        vaults,
    })
}

/// Unlocking bytecode for `activate_switch`: `[headers_960, redeem_script]`.
pub fn activate_switch_unlocking_bytecode(
    covenant: &Covenant,
    headers: &[u8],
) -> Result<Vec<u8>, String> {
    if headers.len() != SWITCH_PROOF_BYTES {
        return Err(format!(
            "switch proof must be {SWITCH_PROOF_BYTES} bytes ({SWITCH_PROOF_HEADERS} headers)"
        ));
    }
    let mut unlocking = Vec::with_capacity(headers.len() + covenant.redeem_script.len() + 10);
    unlocking.extend_from_slice(&encode_data_push(headers));
    unlocking.extend_from_slice(&encode_data_push(&covenant.redeem_script));
    if unlocking.len() > MAX_UNLOCKING_BYTES {
        return Err("the switch activation exceeds the 10,000-byte unlocking limit".into());
    }
    Ok(unlocking)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuiltActivateSwitch {
    pub transaction: TransactionCommon,
    pub source_outputs: Vec<Output>,
    pub fee: u64,
    pub size: usize,
    pub switch_height: u32,
    pub next_state: Vec<u8>,
}

/// Validate 12 consecutive pre-switch headers (`S-11..=S`) against `parameters`.
pub fn validate_switch_headers(
    parameters: &NetworkParameters,
    headers: &[u8],
    switch_height: u32,
) -> Result<(), String> {
    if headers.len() != SWITCH_PROOF_BYTES {
        return Err(format!(
            "switch proof must be {SWITCH_PROOF_BYTES} bytes ({SWITCH_PROOF_HEADERS} headers)"
        ));
    }
    if switch_height < parameters.min_switch_height {
        return Err("switch_height is below min_switch_height".into());
    }
    if switch_height >= LOCKTIME_THRESHOLD {
        return Err("switch_height must remain a block height".into());
    }
    let limit = parameters.pow_limit();
    if limit.is_negative() || limit.is_zero() {
        return Err("pow_limit must be positive".into());
    }
    let activation = parameters.switch_activation_time;
    if activation < LOCKTIME_THRESHOLD {
        return Err("switch_activation_time must be a Unix timestamp (>= 500,000,000)".into());
    }
    let max_time = activation
        .checked_add(SWITCH_MAX_FUTURE_SECONDS)
        .ok_or("switch_activation_time plus max future window overflows u32")?;
    let mut prev_hash: Option<Vec<u8>> = None;
    let mut middle_ge_count = 0_usize;
    for (index, header) in headers.as_chunks::<80>().0.iter().enumerate() {
        let height = switch_height - 11 + index as u32;
        if let Some(expected) = &prev_hash
            && &header[4..36] != expected.as_slice()
        {
            return Err(format!("header {index} prevBlockHash mismatch"));
        }
        let nbits = read_uint32(header, 72);
        let time = read_uint32(header, 68);
        if time > max_time {
            return Err(format!(
                "header {index} timestamp exceeds activation max future window"
            ));
        }
        let target = decode_header_bits_with_limit(nbits, &limit)
            .ok_or_else(|| format!("header {index} has invalid nBits"))?;
        let digest = hash256(header);
        if BigInt::from_bytes_le(&digest).cmp(&target).is_gt() {
            return Err(format!("header {index} does not meet its PoW target"));
        }
        if !asert_band_ok_with_switch(parameters, nbits, time, height, 0)? {
            return Err(format!("header {index} fails pre-switch ASERT band"));
        }
        if index == 0 && time >= activation {
            return Err("header 0 timestamp must be below activation time".into());
        }
        if index == SWITCH_PROOF_HEADERS - 1 && time < activation {
            return Err("header 11 timestamp must be at or above activation time".into());
        }
        if (1..SWITCH_PROOF_HEADERS - 1).contains(&index) && time >= activation {
            middle_ge_count += 1;
        }
        prev_hash = Some(digest);
    }
    if middle_ge_count != 5 {
        return Err(format!(
            "expected exactly 5 of headers 1..=10 at or above activation time, got {middle_ge_count}"
        ));
    }
    Ok(())
}

/// Build a permissionless `activate_switch` transaction funded externally by `funding`.
#[allow(clippy::too_many_arguments)]
pub fn build_activate_switch(
    covenant: &Covenant,
    vault_outpoint: &Outpoint,
    vault: &Vault,
    funding: &Funding,
    change_locking_bytecode: &[u8],
    headers: &[u8],
    switch_height: u32,
    fee_rate: u32,
) -> Result<BuiltActivateSwitch, String> {
    build_activate_switch_for(
        covenant,
        &network_parameters(&covenant.network)?,
        vault_outpoint,
        vault,
        funding,
        change_locking_bytecode,
        headers,
        switch_height,
        fee_rate,
    )
}

/// [`build_activate_switch`] for explicit `parameters`.
#[allow(clippy::too_many_arguments)]
pub fn build_activate_switch_for(
    covenant: &Covenant,
    parameters: &NetworkParameters,
    vault_outpoint: &Outpoint,
    vault: &Vault,
    funding: &Funding,
    change_locking_bytecode: &[u8],
    headers: &[u8],
    switch_height: u32,
    fee_rate: u32,
) -> Result<BuiltActivateSwitch, String> {
    if parameters.pow_limit_override.is_some()
        && (covenant.network == "mainnet"
            || covenant.network == "chipnet"
            || parameters.cash_address_prefix != "bchreg")
    {
        return Err(
            "pow_limit_override is allowed only on regtest (network not mainnet/chipnet, prefix bchreg)"
                .into(),
        );
    }
    if matches!(covenant.economics, Economics::Market { .. }) {
        return Err("activate_switch is not supported on the retired market covenant".into());
    }
    if vault_outpoint.txid.len() != 32 || funding.txid.len() != 32 {
        return Err("outpoint txid must be 32 bytes".into());
    }
    if vault_outpoint.txid == funding.txid && vault_outpoint.vout == funding.vout {
        return Err("funding outpoint must differ from the vault outpoint".into());
    }
    if fee_rate == 0 {
        return Err("fee_rate must be positive".into());
    }
    let state = decode_state_for(&covenant.economics, &vault.commitment)?;
    if state.thread >= covenant.threads {
        return Err("vault thread is out of range for this covenant".into());
    }
    if state.switch_height != 0 {
        return Err("switch_height is already activated on this vault".into());
    }
    if switch_height < state.height {
        return Err("switch_height must be at or above state_height".into());
    }
    validate_switch_headers(parameters, headers, switch_height)?;
    let locktime = parameters
        .switch_activation_time
        .checked_add(SWITCH_CONFIRM_SECONDS)
        .ok_or("switch_activation_time plus confirm window overflows u32")?;
    let next_state = encode_state(&State {
        switch_height,
        ..state
    })?;
    let unlocking = activate_switch_unlocking_bytecode(covenant, headers)?;
    let source_outputs = vec![
        vault_source_output(covenant, vault),
        Output {
            locking_bytecode: funding.locking_bytecode.clone(),
            value_satoshis: funding.value_satoshis,
            token: None,
        },
    ];
    let mut transaction = TransactionCommon {
        version: 2,
        locktime,
        inputs: vec![
            Input {
                outpoint_transaction_hash: vault_outpoint.txid.clone(),
                outpoint_index: vault_outpoint.vout,
                sequence_number: 0xffff_fffe,
                unlocking_bytecode: unlocking,
            },
            Input {
                outpoint_transaction_hash: funding.txid.clone(),
                outpoint_index: funding.vout,
                sequence_number: 0xffff_ffff,
                unlocking_bytecode: Vec::new(),
            },
        ],
        outputs: vec![
            Output {
                locking_bytecode: covenant.locking_bytecode.clone(),
                value_satoshis: vault.value,
                token: Some(Token {
                    category: vault.category.clone(),
                    amount: vault.token_amount,
                    nft: Some(Nft {
                        capability: NonFungibleTokenCapability::Mutable,
                        commitment: next_state.clone(),
                    }),
                }),
            },
            Output {
                locking_bytecode: change_locking_bytecode.to_vec(),
                value_satoshis: 0,
                token: None,
            },
        ],
    };
    let size = encode_transaction_bch(&transaction)
        .len()
        .checked_add(108)
        .ok_or("switch activation size overflow")?;
    let fee = (size as u64)
        .checked_mul(u64::from(fee_rate))
        .ok_or("switch activation fee overflow")?;
    let change = funding
        .value_satoshis
        .checked_sub(fee)
        .filter(|value| *value >= 546)
        .ok_or("the funding output cannot pay the switch activation fee and change")?;
    transaction.outputs[1].value_satoshis = change;
    Ok(BuiltActivateSwitch {
        transaction,
        source_outputs,
        fee,
        size,
        switch_height,
        next_state,
    })
}
