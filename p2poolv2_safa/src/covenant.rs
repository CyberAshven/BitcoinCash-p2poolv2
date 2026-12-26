// SPDX-FileCopyrightText: 2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Compile the checked covenant source for one deployment.

use std::collections::BTreeMap;

use libauth::{
    AuthenticationProgramCommon, BytecodeGenerationResult, CompilationData, CompilerConfiguration,
    big_int_to_vm_number, create_compiler_bch, create_virtual_machine_bch_2026, encode_data_push,
    locking_bytecode_to_cash_address,
};

use crate::{
    BigInt, CLAIM_FIXED_BYTES, Input, LEGACY_CLAIM_FIXED_BYTES, LOCKTIME_THRESHOLD,
    MARKET_REWARD_DIVISOR, MAX_THREADS, MIN_THREADS, Output, SWITCH_CONFIRM_SECONDS,
    SWITCH_MAX_FUTURE_SECONDS, SWITCH_PROOF_HEADERS, Shares, TOKEN_ASERT_HALF_LIFE_TICKS,
    TOKEN_STATE_CAP_TICKS, TransactionCommon, hash256, market_split_shares, max_token_target,
    pow_limit, set_compact, split_shares,
};

pub const SOURCE: &str = include_str!("../safa.cash");
const MAIN_MARKER: &str = "// == main ==";
/// `OP_INVOKE`, which runs a function `OP_DEFINE` stored (BCH 2026).
const OP_INVOKE: u8 = 0x8a;

/// The interval, in ticks (seconds of target time), of every Bitcoin Cash
/// block before a network's first interval switch, and of the ASERT anchor
/// block on every network: 600 (CHIP-2025-03).
pub const BCH_BLOCK_SPACING: u32 = 600;

/// A switch of a network's block interval pinned to a block (CHIP-2025-03):
/// every block after `height` has `interval` ticks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IntervalSwitch {
    /// The last block with the old interval.
    pub height: u32,
    /// The interval, in ticks, of every block after it.
    pub interval: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetworkParameters {
    pub anchor_height: u32,
    pub anchor_bits: u32,
    pub anchor_parent_time: u32,
    pub half_life: u32,
    pub allow_pow_limit: bool,
    pub hard_divisor: u32,
    pub easy_numerator: u32,
    pub easy_denominator: u32,
    /// Optional known switch height used as the default initial `switch_height`
    /// at genesis and by helper methods that do not take an explicit vault switch.
    pub interval_switch: Option<IntervalSwitch>,
    /// Median-time-past activation timestamp enforced by `activate_switch` (CHIP-2025-03).
    pub switch_activation_time: u32,
    /// Lowest block height accepted by `activate_switch`.
    pub min_switch_height: u32,
    /// Block interval in ticks after `switch_height` is activated.
    pub switch_interval: u32,
    /// Optional test-only proof-of-work limit override (`None` -> BCH `2^224 - 1`).
    pub pow_limit_override: Option<BigInt>,
    pub cash_address_prefix: &'static str,
}

impl NetworkParameters {
    /// The proof-of-work limit used by Function 5, Function 6, and header checks.
    pub fn pow_limit(&self) -> BigInt {
        self.pow_limit_override.clone().unwrap_or_else(pow_limit)
    }

    /// The default switch height when no explicit vault state is passed.
    pub fn default_switch_height(&self) -> u32 {
        self.interval_switch.map_or(0, |switch| switch.height)
    }

    /// The switch the covenant uses when no explicit vault state is supplied.
    pub fn switch_constants(&self) -> IntervalSwitch {
        self.interval_switch.unwrap_or(IntervalSwitch {
            height: self.anchor_height,
            interval: BCH_BLOCK_SPACING,
        })
    }

    /// The ticks of the block at `height` under `switch_height` (0 = unpinned
    /// 600 ticks/block; > 0 = 600 up to `switch_height`, then `self.switch_interval`).
    pub fn ticks_with_switch(&self, height: u32, switch_height: u32) -> u64 {
        if switch_height == 0 {
            u64::from(BCH_BLOCK_SPACING) * u64::from(height)
        } else {
            let before_switch = height.min(switch_height);
            u64::from(BCH_BLOCK_SPACING) * u64::from(before_switch)
                + u64::from(self.switch_interval) * u64::from(height - before_switch)
        }
    }

    /// The ticks of the block at `height` by the network's default pinned switch.
    pub fn ticks(&self, height: u32) -> u64 {
        self.ticks_with_switch(height, self.default_switch_height())
    }

    /// The lock height of a claim on a coinbase at `height` under `switch_height`.
    pub fn lock_height_with_switch(&self, height: u32, switch_height: u32) -> u32 {
        u32::try_from(
            self.ticks_with_switch(height, switch_height)
                .div_ceil(u64::from(BCH_BLOCK_SPACING)),
        )
        .unwrap_or(u32::MAX)
    }

    /// The lock height of a claim on a coinbase at `height` by the default switch.
    pub fn lock_height(&self, height: u32) -> u32 {
        self.lock_height_with_switch(height, self.default_switch_height())
    }

    /// The ticks from `state_height` to `height` under `switch_height`.
    /// `None` unless `height` is strictly above `state_height`.
    pub fn tick_delta_with_switch(
        &self,
        state_height: u32,
        height: u32,
        switch_height: u32,
    ) -> Option<u64> {
        (height > state_height).then(|| {
            self.ticks_with_switch(height, switch_height)
                - self.ticks_with_switch(state_height, switch_height)
        })
    }

    /// The ticks from `state_height` to `height` by the default switch.
    pub fn tick_delta(&self, state_height: u32, height: u32) -> Option<u64> {
        self.tick_delta_with_switch(state_height, height, self.default_switch_height())
    }

    /// The highest coinbase height whose claim is final in the block after `tip`
    /// under `switch_height`.
    pub fn last_claimable_height_with_switch(&self, tip: u32, switch_height: u32) -> u32 {
        if switch_height == 0 {
            return tip;
        }
        let spacing = u64::from(BCH_BLOCK_SPACING);
        let final_lock = (self
            .ticks_with_switch(tip.saturating_add(1), switch_height)
            .saturating_sub(1))
            / spacing;
        let switch = u64::from(switch_height);
        let height = if final_lock <= switch {
            final_lock
        } else {
            switch + (final_lock - switch) * (spacing / u64::from(self.switch_interval))
        };
        u32::try_from(height).unwrap_or(u32::MAX)
    }

    /// The highest claimable coinbase height by the default switch.
    pub fn last_claimable_height(&self, tip: u32) -> u32 {
        self.last_claimable_height_with_switch(tip, self.default_switch_height())
    }
}

/// Per-network parameters fixed in the covenant's source template.
pub fn network_parameters(network: &str) -> Result<NetworkParameters, String> {
    match network {
        // One-minute blocks from median time past 1,810,382,400 (2027-05-15
        // 12:00 UTC). The block that reaches it is not known yet, so mainnet
        // vaults start with switch_height = 0 and activate on chain via
        // activate_switch once MTP passes 1,810,382,400 + 14,400.
        "mainnet" => Ok(NetworkParameters {
            anchor_height: 661_647,
            anchor_bits: 0x1804dafe,
            anchor_parent_time: 1_605_447_844,
            half_life: 172_800,
            allow_pow_limit: false,
            hard_divisor: 2,
            easy_numerator: 105,
            easy_denominator: 100,
            interval_switch: None,
            switch_activation_time: 1_810_382_400,
            min_switch_height: 998_000,
            switch_interval: 60,
            pow_limit_override: None,
            cash_address_prefix: "bitcoincash",
        }),
        // One-minute blocks after block 332,450, whose median time past was
        // the first at or after 1,794,744,000 (2026-11-15 12:00 UTC).
        "chipnet" => Ok(NetworkParameters {
            anchor_height: 16_844,
            anchor_bits: 0x1d00ffff,
            anchor_parent_time: 1_605_451_779,
            half_life: 3_600,
            allow_pow_limit: true,
            hard_divisor: 8,
            easy_numerator: 8,
            easy_denominator: 1,
            interval_switch: Some(IntervalSwitch {
                height: 332_450,
                interval: 60,
            }),
            switch_activation_time: 1_794_744_000,
            min_switch_height: 332_450,
            switch_interval: 60,
            pow_limit_override: None,
            cash_address_prefix: "bchtest",
        }),
        _ => Err(format!("unknown network {network}: mainnet or chipnet")),
    }
}

/// A thread's emission, compiled into its covenant: Bitcoin's schedule,
/// counted by the thread's own claims instead of by blocks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Emission {
    /// Fungible tokens each vault holds at genesis.
    pub supply_per_thread: u64,
    /// A claim's reward while its vault holds more than half of
    /// `supply_per_thread`.
    pub first_reward: u64,
}

impl Emission {
    /// Bitcoin's numbers on four threads: 50 tokens (at 8 decimals) a claim
    /// and 21,000,000 in all, so 210,000 claims across the threads reach
    /// each halving. The chipnet tSAFA deployments use it.
    pub const BITCOIN_ON_FOUR_THREADS: Emission = Emission {
        supply_per_thread: 525_000_000_000_000,
        first_reward: 5_000_000_000,
    };

    /// The reward of a claim on a vault holding `tokens`, as the covenant's
    /// Function 18 computes it: `first_reward` while the vault holds more
    /// than half its genesis supply, halved each time what it holds halves
    /// again. Only claims lower a vault's tokens, so a thread nobody claims
    /// keeps its reward. 0 once `first_reward` is shifted out: the emission
    /// is over and the covenant refuses the claim.
    pub fn reward(&self, tokens: u64) -> u64 {
        let mut half = self.supply_per_thread >> 1;
        let mut reward = self.first_reward;
        while reward > 0 && tokens <= half {
            half >>= 1;
            reward >>= 1;
        }
        reward
    }

    /// Refuse an emission whose reward could reach a vault's last tokens or
    /// whose supply would not fit a category.
    pub fn check(&self, threads: u32) -> Result<(), String> {
        if self.first_reward == 0 {
            return Err("first_reward must be at least 1".into());
        }
        // Era n pays first_reward >> n while the vault holds more than
        // supply >> (n + 1), which is at least first_reward >> n, so a
        // claim always leaves tokens in its vault.
        if self.supply_per_thread / 2 < self.first_reward {
            return Err("supply_per_thread must be at least twice first_reward".into());
        }
        if u128::from(self.supply_per_thread) * u128::from(threads) > i64::MAX as u128 {
            return Err("supply_per_thread times threads must fit the 2^63 - 1 token limit".into());
        }
        Ok(())
    }
}

/// What a deployment's claims pay, as compiled into its covenant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Economics {
    /// This `safa.cash`: Bitcoin's schedule counted by claims, no market,
    /// and a top-up as the only other spend.
    Halving(Emission),
    /// The retired market covenant of the 2026-10-29 chipnet deployment:
    /// each claim pays 1/420,000 of its vault, and a split share worth under
    /// 1,000 satoshis at the vault's AMM price (`virtual_sats` its virtual
    /// reserve) stays with the miner. Only read back from that deployment's
    /// recorded redeem script, so its real wins still replay; never compiled.
    Market { virtual_sats: u64 },
}

impl Economics {
    /// The reward of a claim on a vault holding `tokens`; 0 refuses it.
    pub fn reward(&self, tokens: u64) -> u64 {
        match self {
            Economics::Halving(emission) => emission.reward(tokens),
            Economics::Market { .. } => tokens / MARKET_REWARD_DIVISOR,
        }
    }

    /// The shares of `reward` for a split, on a vault holding `value`
    /// satoshis and `tokens` tokens before the claim.
    pub fn shares(
        &self,
        reward: u64,
        donation_bps: u16,
        fee_bps: u16,
        value: u64,
        tokens: u64,
    ) -> Shares {
        match self {
            Economics::Halving(_) => split_shares(reward, donation_bps, fee_bps),
            Economics::Market { virtual_sats } => market_split_shares(
                reward,
                donation_bps,
                fee_bps,
                u128::from(value) + u128::from(*virtual_sats),
                tokens,
            ),
        }
    }

    /// The emission, for a deployment of this `safa.cash`.
    pub fn emission(&self) -> Option<Emission> {
        match self {
            Economics::Halving(emission) => Some(*emission),
            Economics::Market { .. } => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Covenant {
    pub network: String,
    pub threads: u32,
    pub economics: Economics,
    pub fee_k: usize,
    pub redeem_script: Vec<u8>,
    pub locking_bytecode: Vec<u8>,
    pub lock_hash: Vec<u8>,
}

/// Compile CashAssembly using libauth-rs's BCH compiler and BCH 2026 VM.
pub fn compile_cash_asm(text: &str) -> Result<Vec<u8>, String> {
    let compiler = create_compiler_bch(CompilerConfiguration {
        scripts: BTreeMap::from([("lock".into(), text.into())]),
        vm: Some(create_virtual_machine_bch_2026(Some(false))),
        ..Default::default()
    });
    match compiler.generate_bytecode(&CompilationData::default(), "lock") {
        BytecodeGenerationResult::Success { bytecode } => Ok(bytecode),
        BytecodeGenerationResult::Error(error) => {
            Err(format!("CashAssembly compilation failed: {error:?}"))
        }
    }
}

fn substitute(text: &str, values: &[(&str, String)]) -> Result<String, String> {
    let mut replaced = text.to_string();
    for (name, value) in values {
        replaced = replaced.replace(&format!("{{{{{name}}}}}"), value);
    }
    if replaced.contains("{{") {
        return Err("unresolved covenant parameter".into());
    }
    Ok(replaced)
}

fn library_source(parameters: &NetworkParameters) -> Result<String, String> {
    let switch_interval = parameters.switch_interval;
    if !BCH_BLOCK_SPACING.is_multiple_of(switch_interval) {
        return Err(format!(
            "block interval {switch_interval} does not divide {BCH_BLOCK_SPACING}"
        ));
    }
    if let Some(switch) = parameters.interval_switch {
        if !BCH_BLOCK_SPACING.is_multiple_of(switch.interval) {
            return Err(format!(
                "block interval {} does not divide {BCH_BLOCK_SPACING}",
                switch.interval
            ));
        }
        if switch.interval != switch_interval {
            return Err(format!(
                "interval_switch interval {} does not match switch_interval {switch_interval}",
                switch.interval
            ));
        }
    }
    let min_allowed = parameters
        .anchor_height
        .checked_add(SWITCH_PROOF_HEADERS as u32)
        .ok_or("anchor_height plus switch proof header count overflows u32")?;
    if parameters.min_switch_height < min_allowed {
        return Err("min_switch_height must be at least 12 blocks after anchor_height".into());
    }
    if parameters.min_switch_height >= LOCKTIME_THRESHOLD {
        return Err("min_switch_height must remain a block height".into());
    }
    let pow_limit = parameters.pow_limit();
    if pow_limit.is_negative() || pow_limit.is_zero() {
        return Err("pow_limit must be positive".into());
    }
    if parameters.switch_activation_time < LOCKTIME_THRESHOLD {
        return Err("switch_activation_time must be a Unix timestamp (>= 500,000,000)".into());
    }
    let switch_max_time = parameters
        .switch_activation_time
        .checked_add(SWITCH_MAX_FUTURE_SECONDS)
        .ok_or("switch_activation_time plus max future window overflows u32")?;
    parameters
        .switch_activation_time
        .checked_add(SWITCH_CONFIRM_SECONDS)
        .ok_or("switch_activation_time plus confirm window overflows u32")?;
    let (library, _) = SOURCE
        .split_once(MAIN_MARKER)
        .ok_or("safa.cash has no main marker")?;
    substitute(
        library,
        &[
            ("POW_LIMIT", pow_limit.to_string()),
            (
                "ALLOW_POW_LIMIT",
                u8::from(parameters.allow_pow_limit).to_string(),
            ),
            (
                "ANCHOR_TICKS",
                (u64::from(parameters.anchor_height) * u64::from(BCH_BLOCK_SPACING)).to_string(),
            ),
            (
                "ANCHOR_PARENT_TIME",
                parameters.anchor_parent_time.to_string(),
            ),
            (
                "ANCHOR_TARGET",
                set_compact(parameters.anchor_bits)
                    .ok_or("invalid ASERT anchor")?
                    .to_string(),
            ),
            ("HALF_LIFE", parameters.half_life.to_string()),
            ("ANCHOR_INTERVAL", BCH_BLOCK_SPACING.to_string()),
            ("SWITCH_INTERVAL", switch_interval.to_string()),
            (
                "SWITCH_ACTIVATION_TIME",
                parameters.switch_activation_time.to_string(),
            ),
            ("SWITCH_MAX_TIME", switch_max_time.to_string()),
            ("HARD_DIVISOR", parameters.hard_divisor.to_string()),
            ("EASY_NUMERATOR", parameters.easy_numerator.to_string()),
            ("EASY_DENOMINATOR", parameters.easy_denominator.to_string()),
            (
                "TOKEN_ASERT_HALF_LIFE",
                TOKEN_ASERT_HALF_LIFE_TICKS.to_string(),
            ),
            ("MAX_TOKEN_TARGET", max_token_target().to_string()),
        ],
    )
}

/// Compile the covenant's reusable functions followed by a CashASM body.
pub fn compile_library(network: &str, body: &str) -> Result<Vec<u8>, String> {
    compile_library_for(&network_parameters(network)?, body)
}

/// [`compile_library`] for `parameters`, such as a network's with another
/// pinned switch.
pub fn compile_library_for(parameters: &NetworkParameters, body: &str) -> Result<Vec<u8>, String> {
    compile_cash_asm(&format!("{}\n{body}", library_source(parameters)?))
}

/// Run one of the covenant's functions alone in the BCH 2026 VM: the
/// `library` ([`compile_library`] with an empty body), then `arguments`
/// pushed in order and function `identifier` invoked. Returns the stack the
/// function leaves, or the VM's error when it fails.
pub fn evaluate_function(
    library: &[u8],
    identifier: u64,
    arguments: &[Vec<u8>],
) -> Result<Vec<Vec<u8>>, String> {
    let mut script = library.to_vec();
    for argument in arguments {
        script.extend(encode_data_push(argument));
    }
    script.extend(encode_data_push(&big_int_to_vm_number(&BigInt::from_u64(
        identifier,
    ))));
    script.push(OP_INVOKE);
    let state = create_virtual_machine_bch_2026(Some(false)).evaluate(
        &AuthenticationProgramCommon {
            input_index: 0,
            transaction: TransactionCommon {
                version: 2,
                locktime: 0,
                inputs: vec![Input {
                    outpoint_transaction_hash: vec![0; 32],
                    outpoint_index: 0,
                    sequence_number: 0,
                    unlocking_bytecode: Vec::new(),
                }],
                outputs: vec![Output {
                    locking_bytecode: [&[0x6a][..], &[0; 29]].concat(),
                    value_satoshis: 0,
                    token: None,
                }],
            },
            source_outputs: vec![Output {
                locking_bytecode: script,
                value_satoshis: 0,
                token: None,
            }],
        },
        None,
    );
    match state.error {
        // A function may leave several items; only a whole spend must leave one.
        Some(error) if !error.contains("unexpected number of items on the stack") => Err(error),
        _ => Ok(state.stack),
    }
}

fn push_prefix_length(length: usize) -> usize {
    match length {
        0..=75 => 1,
        76..=255 => 2,
        256..=65_535 => 3,
        _ => 5,
    }
}

/// Compile a deployment, iterating until its size-dependent fee constant settles.
pub fn create_covenant(
    network: &str,
    threads: u32,
    emission: Emission,
) -> Result<Covenant, String> {
    create_covenant_for(network, &network_parameters(network)?, threads, emission)
}

/// [`create_covenant`] for explicit `parameters`, such as a regtest deployment
/// with its own ASERT anchor and pinned interval switch.
pub fn create_covenant_for(
    network: &str,
    parameters: &NetworkParameters,
    threads: u32,
    emission: Emission,
) -> Result<Covenant, String> {
    if parameters.pow_limit_override.is_some()
        && (network == "mainnet"
            || network == "chipnet"
            || parameters.cash_address_prefix != "bchreg")
    {
        return Err(
            "pow_limit_override is allowed only on regtest (network not mainnet/chipnet, prefix bchreg)"
                .into(),
        );
    }
    let library = library_source(parameters)?;
    let switch_unlock_time = parameters
        .switch_activation_time
        .checked_add(SWITCH_CONFIRM_SECONDS)
        .ok_or("switch_activation_time plus confirm window overflows u32")?;
    if !(MIN_THREADS..=MAX_THREADS).contains(&threads) {
        return Err(format!(
            "threads must be an integer from {MIN_THREADS} to {MAX_THREADS}"
        ));
    }
    emission.check(threads)?;
    let (_, main) = SOURCE
        .split_once(MAIN_MARKER)
        .ok_or("safa.cash has no main marker")?;
    let mut fee_k = CLAIM_FIXED_BYTES + 3 + 2_000;
    for _round in 0..8 {
        let main = substitute(
            main,
            &[
                (
                    "MIN_SWITCH_HEIGHT",
                    parameters.min_switch_height.to_string(),
                ),
                ("SWITCH_UNLOCK_TIME", switch_unlock_time.to_string()),
                ("FEE_K", fee_k.to_string()),
                // The easing divides by threads x 600 ticks (`claim_target_bits`).
                (
                    "THREAD_TICKS",
                    (u64::from(threads) * u64::from(BCH_BLOCK_SPACING)).to_string(),
                ),
                ("HALF_SUPPLY", (emission.supply_per_thread >> 1).to_string()),
                ("FIRST_REWARD", emission.first_reward.to_string()),
                ("TOKEN_STATE_CAP_TICKS", TOKEN_STATE_CAP_TICKS.to_string()),
            ],
        )?;
        let redeem_script = compile_cash_asm(&format!("{library}\n{main}"))?;
        let economics = Economics::Halving(emission);
        let next = fee_constant(economics, &redeem_script);
        if next == fee_k {
            return Ok(covenant_from_redeem_script(
                network,
                threads,
                economics,
                redeem_script,
            ));
        }
        fee_k = next;
    }
    Err("the fee constant did not converge".into())
}

/// The fee constant K a redeem script was compiled with: the claim's fixed
/// bytes, the script and its push.
fn fee_constant(economics: Economics, redeem_script: &[u8]) -> usize {
    let fixed = match economics {
        Economics::Halving(_) => CLAIM_FIXED_BYTES,
        Economics::Market { .. } => LEGACY_CLAIM_FIXED_BYTES,
    };
    fixed + push_prefix_length(redeem_script.len()) + redeem_script.len()
}

/// The covenant of a deployment from its redeem script, as
/// [`create_covenant`] compiled it for these parameters. Vaults on chain stay
/// locked to the script they were created with, whatever `safa.cash` says
/// later, so a recorded deployment is read back this way.
pub fn covenant_from_redeem_script(
    network: &str,
    threads: u32,
    economics: Economics,
    redeem_script: Vec<u8>,
) -> Covenant {
    let mut locking_bytecode = Vec::with_capacity(35);
    locking_bytecode.extend_from_slice(&[0xaa, 0x20]);
    locking_bytecode.extend_from_slice(&hash256(&redeem_script));
    locking_bytecode.push(0x87);
    Covenant {
        network: network.into(),
        threads,
        economics,
        fee_k: fee_constant(economics, &redeem_script),
        redeem_script,
        lock_hash: hash256(&locking_bytecode),
        locking_bytecode,
    }
}

impl Covenant {
    /// NFT commitment width enforced by this covenant: 16 bytes for both the
    /// current covenant and the retired market covenant.
    pub fn state_len(&self) -> usize {
        match self.economics {
            Economics::Halving(_) => crate::STATE_BYTES,
            Economics::Market { .. } => crate::LEGACY_STATE_BYTES,
        }
    }
}

/// Encode the token-aware P2SH32 vault address for this deployment.
pub fn vault_address(covenant: &Covenant) -> Result<String, String> {
    let parameters = network_parameters(&covenant.network)?;
    locking_bytecode_to_cash_address(
        Some(parameters.cash_address_prefix),
        &covenant.locking_bytecode,
        Some(true),
    )
    .map(|result| result.address)
}
