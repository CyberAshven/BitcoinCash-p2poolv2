# Merge-Mined Token Difficulty Adjustment Analysis (SAFA)

This page is the study and decision record behind the difficulty adjustment
algorithm (DAA) and node-decoupling design for the experimental merge-mined
SAFA AuxPoW covenant (`p2poolv2_safa`, [README](../../p2poolv2_safa/README.md))
and future merge-mined tokens on Bitcoin Cash P2Poolv2. It sits beside the
share-chain study ([bch-daa-analysis.md](bch-daa-analysis.md)), which covers
the share chain's own 10-second ASERT target; this page covers the separate
per-thread target inside a token covenant.

Every number on this page comes from a bit-exact integer simulation matching
`p2poolv2_safa/src/targets.rs` and Function 6 of `p2poolv2_safa/safa.cash`
(4 threads, `ideal = 2,400` ticks = 40 minutes per thread, 10 minutes
aggregate across 4 threads, CHIP-2025-03 1-minute blocks at 60 ticks/block
unless noted). These are simulation estimates from the model described under
[Method](#method), not measurements of a live network.

> **Status note:** The decisions below (`SplitCap-ASERT`, `leaf_target <= T_claim`,
> and removing built-in SAFA mode from `p2poolv2_lib`) are **implemented** in
> `p2poolv2_safa/safa.cash` and `p2poolv2_lib`. The compiled chipnet covenant
> is `1,394` bytes (`K = 1,975`), and the smallest last-era claim runs at
> `208,294 / 1,336,800` op-cost (`15.6%` of limit).

## In short

- **`SAFA-linear` (current v3 draft) drifts 15.2% slow and rewards hopping.**
  In steady state it averages `0.848x` of the intended claim rate (47.2-minute
  mean wait instead of 40.0), swings `4.05` bits (`16.6x` target range) under
  a 10x switch-miner, and gives that switch-miner a **`1.354x` efficiency
  advantage** over honest miners.
- **Asymmetric ASERT drifts 33.6% slow.** Using a 4-hour half-life when
  hardening and a 12-hour half-life when easing (`Asym-ASERT 4h/12h`) cuts
  steady-state emission to **`0.664x`** (60.1-minute mean wait) through
  Jensen's inequality. Symmetric half-lives avoid this completely.
- **Uncapped per-claim ASERT equals anchored ASERT.** By telescoping products,
  `PerClaim-ASERT (2d, cap 14d)` produces the exact same 14-day idle outage
  burst as `Anchored-ASERT (2d)` (`+349.0` vs `+348.9` claims in 24 hours;
  `+484.2` vs `+483.6` over 6 days). `Anchored-ASERT (6h)` dumps **`+501.0`**
  excess claims in 24 hours under private 1-minute chaining (vs `+108.0` under
  honest 600-tick CLTV pacing).
- **BCH mainnet's 2-day half-life is too slow for a token vault.** A 24-hour
  100x spike extracts **`+328.3` to `+329.0` excess claims**, and recovering
  from a permanent 100x hashrate crash takes **13 to 14 days** (`319.5` to
  `337.6` hours), even without a step cap. Capping `dt` at 2 days also limits
  single-step easing to about `1.98x` (`29.3` minutes to first claim after a
  14-day outage vs `1.2` minutes uncapped).
- **`SplitCap-ASERT (HL = 6h, state cap = 1d)` wins across all scenarios.**
  It keeps exact `1.000x` steady-state emission (`40.0m` mean wait, `143.43/d`
  across 4 rational threads, `0.999` min/max balance), cuts jitter nearly 3x
  (`0.276` vs `0.774`), makes switch-mining (`0.881x`) and opportunistic hopping
  (`0.580x`) lose money, adapts up to a 100x spike in `6.90h` (`+60.5` excess),
  recovers from a 100x crash in `40.1h`, wakes up in `1.0m` after a 14-day
  outage, and caps the outage burst at **`+34.0` claims** even under private
  1-minute chaining (`+33.0` under honest 600-tick CLTV pacing).
- **Built-in SAFA mode should be removed from P2Pool.** Making `safa.cash`
  accept `leaf_target <= T_claim` (while always writing `T_next` to the next
  vault state) lets `p2poolv2_lib` stay 100% generic for a 1,000-token future,
  with zero per-token DAA code inside the node, and fixes a coupling bug in
  `notify.rs` where one SAFA vault at `state_height >= template.height` drops
  every other merge-mined token on that template.

## Recommendations and decisions

| # | Area | Decision | Status |
|---|---|---|---|
| 1 | Token DAA | Adopt **`SplitCap-ASERT (HL = 6h, state cap = 1d)`**: uncapped `T_claim` for live claims, `min(dt, 86,400)` when computing `T_next` stored in the vault state. | Implemented |
| 2 | Covenant structure | **Keep a single covenant.** One `safa.cash` P2SH32 redeem script (`1,394` bytes, `K = 1,975`), one 12-byte NFT commitment per thread vault, one UTXO per thread. Extracts Function 23 (the cubic `2^x`) shared by Function 6 and Function 24, and drops the 4-week DAA fallback and `ref_bits`. | Implemented |
| 3 | Race-free generic leaves | Pass 4-byte `leaf_target_bits` in the claim unlock. Covenant verifies `expand(leaf_target_bits) <= T_claim` and `HASH256(header) <= expand(leaf_target_bits)`, builds the leaf with `leaf_target_bits`, and always writes `T_next` (never `leaf_target_bits`) to the next state. | Implemented |
| 4 | P2Pool decoupling | Remove built-in `safa` mode (`SafaThread`, `SafaJson`, `safa_claim_target_bits`, `TokenSet::at_height`) from `p2poolv2_lib/src/stratum/work/merge_tokens.rs`. Keep P2Pool strictly generic (`category`, `lock_hash`, `state_hash`, `target_bits`, `max_height`). | Implemented |
| 5 | Time basis (CHIP-2025-03) | Keep height-derived ticks via the pinned switch block (600 ticks/block before, 60 after), not header timestamps or time-domain `nLockTime`. | In force in `p2poolv2_safa` |

**Runner-up alternatives.** If tighter spike defense matters more than a small
increase in steady-state noise, `PerClaim-ASERT (4h, cap 2d)` /
`SplitCap-ASERT (4h, state 1d)` lowers 100x spike excess to `+41.0` claims and
crash recovery to `26.5h` (`StdLg2 = 0.345`). If smoother steady-state
difficulty is preferred and slower crash recovery is acceptable,
`SplitCap-ASERT (12h, state 2d)` lowers jitter to `0.191` and `MercAdv` to
`0.776x`, at `+112.5` spike excess and `78.9h` crash recovery.
`SplitCap-ASERT (6h, state 1d)` gives the best overall balance.

**Why height-derived ticks instead of time-domain `nLockTime`.** Three
constraints rule out wall-clock header timestamps and time-mode `nLockTime`
for this covenant:

1. The coinbase leaf commits `target_bits` before hashing starts; miners roll
   the header timestamp while hashing, so a time-derived target would break
   the leaf commitment unless a committed timestamp were added to the
   merge-mining format (breaking plug-only compatibility).
2. A transaction has only one `nLockTime` domain. Height mode proves the chain
   has reached the coinbase's BIP34 height (enforcing one claim per height and
   blocking future-height claims). Switching to time mode drops that guarantee.
3. Every top-up creates a new vault UTXO, which resets relative locktime (CSV)
   age; anyone could top up with 1 satoshi (plus relay fee) to freeze easing.

Converting BIP34 height to ticks via the pinned switch block matches what
CHIP-2025-03 height locks already mean (units of 600 ticks) and keeps the DAA
immune to miner-chosen timestamps.

## Single-covenant architecture and P2Pool decoupling

The selected design **remains a single covenant**: one P2SH32 redeem script
compiled from `p2poolv2_safa/safa.cash`, one UTXO per thread vault, and the
same 12-byte mutable NFT commitment:

```text
off  len  field
0    4    thread        u32 LE, fixed at genesis
4    4    state_height  u32 LE, coinbase height of last claim
8    4    target_bits   u32 LE, stored vault target (from T_next)
```

No second contract, sidecar state UTXO, or new P2Pool message is needed. The
covenant already carries BCHN's fixed-point cubic `2^x` (Function 6) for the
BCH header ASERT check, so switching the token DAA reuses that same function
and leaves script size roughly flat (~1,410 bytes).

### `SplitCap-ASERT` formulas

With `threads` in `2..=63`, `ideal = threads * 600` ticks (`2,400` for 4
threads), `half_life = 21,600` ticks (6 hours), `state_cap = 86,400` ticks
(1 day), and `dt = ticks(H) - ticks(state_height)`:

```text
T_claim = asert_scale(expand(state_target_bits), dt - ideal, half_life)
T_next  = asert_scale(expand(state_target_bits), min(dt, state_cap) - ideal, half_life)
```

- Whenever `dt <= 86,400` ticks (all normal operation), `T_claim == T_next`, so
  Function 6 only runs once.
- When `dt > 86,400` ticks (after a long outage or extreme crash), `T_claim`
  continues easing uncapped so the vault wakes up immediately when miners
  return, while `T_next` caps the stored state jump to `1d` so the vault
  cannot hand back weeks of missed emission.
- `T_next` is encoded to canonical token bits (`encode_token_target`, clamped
  to `[1, 0x7fffff << 232]`) and written to the next vault state.

### Race-free generic leaves and removing built-in SAFA mode

Today, `p2poolv2_lib/src/stratum/work/merge_tokens.rs` embeds `SafaThread`,
`SafaJson`, `safa_claim_target_bits`, and `TokenSet::at_height`. That couples
P2Pool to one specific token contract's DAA, does not scale to 1,000 future
token designs, and causes a real bug in `p2poolv2_lib/src/stratum/work/notify.rs`
(lines 437-446): if any single SAFA vault has `state_height >= template.height`,
`at_height` returns an error and **every** merge-mined token on that template
is dropped.

With `leaf_target_bits` (4 bytes) passed in the claim unlock:

1. The covenant computes `T_claim` and `T_next` from the vault's state and `H`.
2. It verifies `leaf_target = expand(leaf_target_bits) <= T_claim` and
   `HASH256(header) <= leaf_target`.
3. It rebuilds the 169-byte merge-mining leaf using `leaf_target_bits`.
4. It writes `encode(T_next)` -- **never** `leaf_target_bits` -- to the next
   vault state.

Because `T_claim(H)` is monotonic non-decreasing in `H`, a token file written
by the external claimer that is one or more blocks behind the chain tip always
carries a slightly harder target (`leaf_target <= T_claim(H)`) and still
claims cleanly on-chain with zero race window. The external claimer simply
updates `{state_hash, target_bits}` in the generic token file on each claim
and new block tip.

Separately, `MAX_TOKEN_LEAVES = 16` in `p2poolv2_lib/src/shares/auxpow.rs`
(line 40) is the agreed merge-mining v2 per-coinbase tree limit (not a limit
on how many distinct token contracts exist across the ecosystem). A
`merge-tokens.d/` drop-in directory can be added later as an operator
ergonomic improvement if one node tracks many independent claimers.

## Method

### Exact integer arithmetic

The simulator implements the exact integer primitives of
`p2poolv2_safa/src/targets.rs` and `p2poolv2_safa/safa.cash` (Function 6) with
13 startup self-test assertions covering:

- `expand_token_target` (`3 <= exp <= 32`, `0 < mantissa < 0x800000`),
- `encode_token_target` matching BCH VM `OP_BIN2NUM` minimal signed byte length
  (clamped to `[1, 0x7fffff << 232]`, compact bits `0x207fffff`),
- `trunc_div` truncating toward zero (matching Rust, C++, and BCH `OP_DIV`),
- `asert_scale` using the exact cubic fixed-point polynomial
  (`195766423245049 * f + 971821376 * f^2 + 5127 * f^3 + 2^47 >> 48`),
  arithmetic floor shift for the integer part, and `[1, 0x7fffff << 232]`
  clamp (with `anchor_interval == next_interval`),
- `safa_linear_bits` matching `p2poolv2_lib::safa_claim_target_bits` test
  vectors (`0x03000100 -> 0x03000080`, `0x04008000 -> 0x03400000`,
  `0x207fffff -> 0x203fffff`).

### The 14 candidates compared

All candidates target `threads = 4`, `ideal = 2,400` ticks (40 minutes per
thread, 10 minutes across 4 threads), starting from equilibrium compact target
`0x1b010000` (`D_eq = 2^256 / (T_eq + 1)`, baseline `1x` hashrate
`H_1x = D_eq / 2400`).

| Candidate | Claim target rule | State update rule |
|---|---|---|
| `SAFA-linear` | `T * (floor(min(dt, 172800) * 5000 / 2400) + 5000) / 10000` | Stores encoded claim target |
| `Anchored-ASERT (6h)` | `T_0 * 2^((ticks - ticks_0 - (claims + 1) * 2400) / 6h)` | Uncapped schedule (anchor fixed) |
| `Anchored-ASERT (2d)` | `T_0 * 2^((ticks - ticks_0 - (claims + 1) * 2400) / 2d)` | Uncapped schedule (anchor fixed) |
| `PerClaim-ASERT (1h, cap 6h)` | `encode(T * 2^((min(dt, 6h) - 2400) / 1h))` | Stores encoded claim target |
| `PerClaim-ASERT (4h, cap 2d)` | `encode(T * 2^((min(dt, 2d) - 2400) / 4h))` | Stores encoded claim target |
| `PerClaim-ASERT (6h, cap 2d)` | `encode(T * 2^((min(dt, 2d) - 2400) / 6h))` | Stores encoded claim target |
| `PerClaim-ASERT (12h, cap 2d)` | `encode(T * 2^((min(dt, 2d) - 2400) / 12h))` | Stores encoded claim target |
| `PerClaim-ASERT (2d, cap 2d)` | `encode(T * 2^((min(dt, 2d) - 2400) / 2d))` | Stores encoded claim target |
| `PerClaim-ASERT (2d, cap 14d)` | `encode(T * 2^((min(dt, 14d) - 2400) / 2d))` | Stores encoded claim target |
| `SplitCap-ASERT (6h, state 1d)` | `T * 2^((dt - 2400) / 6h)` (uncapped) | `encode(T * 2^((min(dt, 1d) - 2400) / 6h))` |
| `SplitCap-ASERT (12h, state 2d)` | `T * 2^((dt - 2400) / 12h)` (uncapped) | `encode(T * 2^((min(dt, 2d) - 2400) / 12h))` |
| `SplitCap-ASERT (2d, state 2d)` | `T * 2^((dt - 2400) / 2d)` (uncapped) | `encode(T * 2^((min(dt, 2d) - 2400) / 2d))` |
| `Asym-ASERT (4h/12h, cap 2d)` | `PerClaim` with `HL = 4h` if `dt < 2400`, else `HL = 12h` | Stores encoded claim target |
| `CW-144 (2017 BCH ref)` | Historical BCH 2017 SMA-144 (144-claim work / clamped span `[72, 288] * ideal`) | 144-entry sliding window; **cannot fit in a 40-byte CashTokens NFT** |

### Mining model and scenarios

Every scenario uses Common Random Numbers (CRN): the same pre-generated
exponential BCH block wall times (`dt_wall ~ Exp(mean = 60s)`, advancing
`ticks += 60` per block) and claim uniforms are replayed identically across
every DAA. On each block a claim succeeds with probability
`1 - exp(-h_mult * H_1x * dt_wall * (T_claim + 1) / 2^256)` (equivalently
`h_mult * (dt_wall / 2400) * ((T_claim + 1) / (T_eq + 1)) > -ln(1 - u)`).
Each thread accepts at most one claim per block.

| Scenario | Seeds x Horizon | Hashrate / attacker profile |
|---|---|---|
| **S1: Steady state** | 20 x 30 days | Constant `1x` (ideal = `1,080` claims/30d). Measures rate ratio, wait distribution, target jitter, and bias. |
| **S2: 100x spike & drop** | 20 x 7 days | Day 0-1 `1x`, Day 1-2 `100x`, Day 2-7 `1x` (ideal spike = `36`, 7d = `252`). |
| **S3: Hashwar switch-miner** | 15 x 14 days | Honest `1x` always on; mercenary `10x` switches ON at `T >= 1.25 * T_eq` (`D <= 0.80x`) and OFF at `T <= 0.80 * T_eq` (`D >= 1.25x`). |
| **S4: Difficulty hopping** | 15 x 14 days | Honest `0.2x` background; `5x` hopper stays OFF until `T >= trigger * T_state` (tests triggers `{1.25x, 1.5x, 2.0x, 4.0x}`), turns ON until one claim lands, then turns OFF. |
| **S5: 14-day idle outage** | 20 x 21 days | Day 0-1 `1x`, Day 1-15 `0x`, Day 15-21 `1x` (ideal post-return 24h = `36`, 6d = `216`). |
| **S6: Permanent 100x crash** | 20 x 30 days | Starts in `100x` equilibrium; Day 0-1 `100x`, Day 1-30 drops permanently to `1x` (ideal Days 1-15 = `540`). |
| **S7a: 4-thread rational** | 10 x 14 days | 4 independent vaults (`ideal = 2,400` each), `4x` total hashrate always pointed at `argmax_i T_claim_i(H)` (uniform tie-break; ideal agg = `144/d`). |
| **S7b: Pacing comparison** | 20 x S2 & S5 | Compares `1m-chain` (max 1 claim/block = 40x cap, private chaining), `1m-CLTV` (1-min blocks, public settlement at `height % 10 == 0` = 4x cap), and `10m` (600s blocks = 4x cap). |

The full run took 49.8 seconds in Python 3.13 stdlib only.

## Results

![Five-dimension DAA trade-off scorecard](safa-daa/scorecard.svg)

### Scenario 1: Steady-state accuracy, variance and drift

Constant `1x` hashrate (20 seeds x 30 days, ideal = `1,080` claims/30d,
40.0-minute mean wait):

| DAA | Rate ratio | Mean claims/30d | Mean wait (m) | P95 (m) | P99 (m) | Max (m) | Std log2(T) | Mean log2(T) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `SAFA-linear` | **0.848** | 915.5 | 47.2 | 124.0 | 176.9 | 399.0 | 0.774 | **-0.390** |
| `Anchored-ASERT (6h)` | 0.999 | 1,078.9 | 40.0 | 118.0 | 171.0 | 357.0 | 0.277 | +0.015 |
| `Anchored-ASERT (2d)` | 0.996 | 1,075.8 | 40.1 | 120.0 | 177.0 | 425.0 | 0.093 | +0.033 |
| `PerClaim-ASERT (1h, cap 6h)` | 0.999 | 1,079.2 | 40.0 | 105.9 | 144.0 | 234.0 | 0.707 | -0.119 |
| `PerClaim-ASERT (4h, cap 2d)` | 1.000 | 1,079.7 | 40.0 | 117.0 | 169.1 | 307.0 | 0.345 | +0.007 |
| `PerClaim-ASERT (6h, cap 2d)` | 1.000 | 1,079.8 | 40.0 | 118.0 | 172.0 | 357.0 | 0.276 | +0.015 |
| `PerClaim-ASERT (12h, cap 2d)` | 1.000 | 1,079.5 | 40.0 | 119.0 | 176.0 | 425.0 | 0.191 | +0.033 |
| `PerClaim-ASERT (2d, cap 2d)` | 0.997 | 1,077.2 | 40.1 | 120.0 | 177.0 | 425.0 | 0.093 | +0.035 |
| `PerClaim-ASERT (2d, cap 14d)` | 0.997 | 1,077.2 | 40.1 | 120.0 | 177.0 | 425.0 | 0.093 | +0.035 |
| **`SplitCap-ASERT (6h, state 1d)`** | **1.000** | **1,079.8** | **40.0** | **118.0** | **172.0** | **357.0** | **0.276** | **+0.015** |
| `SplitCap-ASERT (12h, state 2d)` | 1.000 | 1,079.5 | 40.0 | 119.0 | 176.0 | 425.0 | 0.191 | +0.033 |
| `SplitCap-ASERT (2d, state 2d)` | 0.997 | 1,077.2 | 40.1 | 120.0 | 177.0 | 425.0 | 0.093 | +0.035 |
| `Asym-ASERT (4h/12h, cap 2d)` | **0.664** | 717.5 | 60.1 | 175.0 | 270.0 | 720.0 | 0.291 | **-0.593** |
| `CW-144 (2017 BCH ref)` | 1.001 | 1,081.5 | 39.9 | 120.5 | 178.0 | 425.0 | 0.109 | +0.043 |

**Why unbiased DAAs sit at `+0.035` `Mean log2(T)`:** a vault accepts at most
one claim per BCH block. With exponential 1-minute blocks, a static `T_eq`
vault wins with expected probability
`E[1 - exp(-dt_wall / 2400)] = 1 - 1 / (1 + 60 / 2400) = 1 / 41`, yielding
`1,053.7` claims/30d instead of `1,080` (-2.44%; verified directly on the 20
CRN seeds: `1,047.95` static hits/seed). Every unbiased DAA naturally eases
by `log2(41 / 40) = +0.0356` bits to hold the exact `1.000x` claim rate.

**Why `SAFA-linear` and `Asym-ASERT` run slow (Jensen's inequality):**
`SAFA-linear` multiplies `T` by `0.5 + 0.5 * X`. Because `ln` is strictly
concave, `E[ln(0.5 + 0.5 * X)] < ln(E[0.5 + 0.5 * X]) = 0` for exponential
waits `X`, so the multiplicative random walk drifts harder until mean wait
stretches to 47.2 minutes (`0.848x`). `Asym-ASERT (4h/12h)` magnifies that
effect by hardening three times faster than it eases (`0.664x`, 60.1m avg).
(`PerClaim-ASERT 1h` keeps `0.999x` rate; its `-0.119` `Mean log2(T)` reflects
log-normal variance `-sigma^2 / 2` offset by `+0.036` censoring.)

### Scenario 2: 24-hour 100x hashrate spike and abrupt departure

Day 0-1 at `1x`, Day 1-2 at `100x`, Day 2-7 at `1x` (ideal spike = `36`,
7-day total = `252`):

![24-hour 100x hashrate spike and abrupt departure](safa-daa/spike-100x.svg)

| DAA | Spike excess | Adapt up (h) | Reached % | Max post stall (h) | Recover down (h) | Rec % | 7d ratio |
|---|---:|---:|---:|---:|---:|---:|---:|
| `SAFA-linear` | +3.2 | 0.77 | 100% | 14.4 | 21.8 | 100% | 0.777 |
| `Anchored-ASERT (6h)` | +60.4 | 6.97 | 100% | 17.0 | 39.1 | 100% | 0.995 |
| `Anchored-ASERT (2d)` | **+328.3** | never | 0% | 23.8 | never | 0% | 1.656 |
| `PerClaim-ASERT (1h, cap 6h)` | +10.9 | 0.98 | 100% | 7.1 | 9.9 | 100% | 0.984 |
| `PerClaim-ASERT (4h, cap 2d)` | +41.0 | 4.39 | 100% | 14.3 | 27.6 | 100% | 0.996 |
| `PerClaim-ASERT (6h, cap 2d)` | +60.5 | 6.90 | 100% | 17.2 | 39.2 | 100% | 0.996 |
| `PerClaim-ASERT (12h, cap 2d)` | +112.5 | 14.24 | 100% | 23.8 | 73.3 | 100% | 1.003 |
| `PerClaim-ASERT (2d, cap 2d)` | **+329.0** | never | 0% | 23.8 | never | 0% | 1.659 |
| `PerClaim-ASERT (2d, cap 14d)` | **+329.0** | never | 0% | 23.8 | never | 0% | 1.659 |
| **`SplitCap-ASERT (6h, state 1d)`** | **+60.5** | **6.90** | **100%** | **17.2** | **39.4** | **100%** | **0.994** |
| `SplitCap-ASERT (12h, state 2d)` | +112.5 | 14.24 | 100% | 23.8 | 73.3 | 100% | 1.003 |
| `SplitCap-ASERT (2d, state 2d)` | **+329.0** | never | 0% | 23.8 | never | 0% | 1.659 |
| `Asym-ASERT (4h/12h, cap 2d)` | +34.0 | 4.41 | 100% | 32.3 | 89.7 | 100% | 0.566 |
| `CW-144 (2017 BCH ref)` | **+281.3** | never | 0% | **54.2** | never | 0% | 1.424 |

### Scenario 3: Hashwar switch-miner oscillation

Honest `1x` always on; mercenary `10x` switches ON at `T >= 1.25 * T_eq`
(`D <= 0.80x`) and OFF at `T <= 0.80 * T_eq` (`D >= 1.25x`). `MercAdv > 1.0`
means switch-mining earns more claims per hash than staying honest.

![Hashwar switch-miner oscillation](safa-daa/hashwar-switch.svg)

| DAA | MercAdv | Merc ON % | Honest claims/d | Max honest stall (h) | Osc. amp (log2) |
|---|---:|---:|---:|---:|---:|
| `SAFA-linear` | **1.354** | 1.8% | 25.05 | 4.86 | **4.05** |
| `Anchored-ASERT (6h)` | 0.860 | 1.2% | 32.58 | 4.22 | 1.21 |
| `Anchored-ASERT (2d)` | N/A | 0.0% | 35.95 | 4.02 | 0.31 |
| `PerClaim-ASERT (1h, cap 6h)` | **1.164** | 3.5% | 25.52 | 4.74 | 3.30 |
| `PerClaim-ASERT (4h, cap 2d)` | 0.903 | 1.7% | 31.15 | 4.47 | 1.48 |
| `PerClaim-ASERT (6h, cap 2d)` | 0.881 | 1.2% | 32.49 | 4.25 | 1.20 |
| `PerClaim-ASERT (12h, cap 2d)` | 0.776 | 0.6% | 34.52 | 4.32 | 0.87 |
| `PerClaim-ASERT (2d, cap 2d)` | N/A | 0.0% | 35.97 | 4.07 | 0.32 |
| `PerClaim-ASERT (2d, cap 14d)` | N/A | 0.0% | 35.97 | 4.07 | 0.32 |
| **`SplitCap-ASERT (6h, state 1d)`** | **0.881** | **1.2%** | **32.49** | **4.25** | **1.20** |
| `SplitCap-ASERT (12h, state 2d)` | 0.776 | 0.6% | 34.52 | 4.32 | 0.87 |
| `SplitCap-ASERT (2d, state 2d)` | N/A | 0.0% | 35.98 | 4.07 | 0.32 |
| `Asym-ASERT (4h/12h, cap 2d)` | N/A | 0.0% | 24.32 | 6.54 | 1.49 |
| `CW-144 (2017 BCH ref)` | 0.775 | 0.1% | 35.91 | 4.13 | 0.37 |

In this scenario `CW-144` rarely crosses the `0.80x` switch-on trigger because
its 144-claim (~4-day) window absorbs normal noise; its classic failure shows
up under step changes in Scenarios 2 and 6.

### Scenario 4: Opportunistic difficulty hopping

Honest `0.2x` background always on; `5x` hopper waits until
`T_claim >= trigger * T_state` across triggers `{1.25x, 1.5x, 2.0x, 4.0x}`,
mines until one claim lands, then turns off.

| DAA | Best HopperAdv | Best trigger | Hopper ON % | Total rate ratio |
|---|---:|---:|---:|---:|
| `SAFA-linear` | 0.847 | 1.25x | 3.14% | 0.923 |
| `Anchored-ASERT (6h)` | 0.565 | 1.25x | 0.19% | 0.956 |
| `Anchored-ASERT (2d)` | N/A | - | 0.00% | 0.670 |
| `PerClaim-ASERT (1h, cap 6h)` | 0.811 | 1.25x | 2.68% | 0.993 |
| `PerClaim-ASERT (4h, cap 2d)` | 0.602 | 1.25x | 0.42% | 0.972 |
| `PerClaim-ASERT (6h, cap 2d)` | 0.580 | 1.25x | 0.20% | 0.957 |
| `PerClaim-ASERT (12h, cap 2d)` | 0.493 | 1.5x | 0.01% | 0.915 |
| `PerClaim-ASERT (2d, cap 2d)` | N/A | - | 0.00% | 0.671 |
| `PerClaim-ASERT (2d, cap 14d)` | N/A | - | 0.00% | 0.671 |
| **`SplitCap-ASERT (6h, state 1d)`** | **0.580** | **1.25x** | **0.20%** | **0.957** |
| `SplitCap-ASERT (12h, state 2d)` | 0.493 | 1.5x | 0.01% | 0.915 |
| `SplitCap-ASERT (2d, state 2d)` | N/A | - | 0.00% | 0.671 |
| `Asym-ASERT (4h/12h, cap 2d)` | 0.588 | 1.5x | 0.01% | 0.623 |
| `CW-144 (2017 BCH ref)` | N/A | - | 0.00% | 0.602 |

### Scenario 5: 14-day total idle outage and return

Day 0-1 at `1x`, Day 1-15 at `0x`, Day 15-21 at `1x` (ideal post-return
24 hours = `36`, 6 days = `216`):

![14-day total idle outage recovery](safa-daa/outage-14d.svg)

| DAA | 24h claims | 24h excess | 6d excess | First wait (m) | Restabilize (h) | Restab % |
|---|---:|---:|---:|---:|---:|---:|
| `SAFA-linear` | 37.4 | +1.4 | -26.0 | 2.3 | 0.5 | 100% |
| `Anchored-ASERT (6h)` | **537.0** | **+501.0** | **+502.2** | 1.0 | 14.2 | 100% |
| `Anchored-ASERT (2d)` | 384.9 | **+348.9** | **+483.6** | 1.2 | 57.8 | 100% |
| `PerClaim-ASERT (1h, cap 6h)` | 44.3 | +8.3 | +7.9 | 1.9 | 1.1 | 100% |
| `PerClaim-ASERT (4h, cap 2d)` | 106.5 | +70.5 | +69.9 | 1.1 | 5.2 | 100% |
| `PerClaim-ASERT (6h, cap 2d)` | 106.0 | +70.0 | +69.9 | 1.1 | 7.7 | 100% |
| `PerClaim-ASERT (12h, cap 2d)` | 98.8 | +62.8 | +69.1 | 3.5 | 11.9 | 100% |
| `PerClaim-ASERT (2d, cap 2d)` | 61.0 | +25.0 | +59.1 | **29.3** | 0.5 | 100% |
| `PerClaim-ASERT (2d, cap 14d)` | 385.0 | **+349.0** | **+484.2** | 1.2 | 58.0 | 100% |
| **`SplitCap-ASERT (6h, state 1d)`** | **70.0** | **+34.0** | **+33.9** | **1.0** | **6.2** | **100%** |
| `SplitCap-ASERT (12h, state 2d)` | 98.8 | +62.8 | +69.1 | 1.0 | 11.9 | 100% |
| `SplitCap-ASERT (2d, state 2d)` | 61.9 | +25.9 | +59.9 | 1.2 | 0.5 | 100% |
| `Asym-ASERT (4h/12h, cap 2d)` | 51.2 | +15.2 | -44.0 | 5.5 | 3.7 | 100% |
| `CW-144 (2017 BCH ref)` | 78.7 | +42.7 | +98.4 | 53.7 | 0.0 | 100% |

**Telescoping equivalence (why uncapped per-claim ASERT equals anchored ASERT):**
without a cap on `dt`, successive updates satisfy:

```text
T_n = T_0 * prod_{i=1..n} 2^((dt_i - ideal) / HL)
    = T_0 * 2^(((ticks_n - ticks_0) - n * ideal) / HL)
```

which is the anchored schedule verbatim (up to compact rounding). The table
confirms this empirically: `PerClaim-ASERT (2d, cap 14d)` matches
`Anchored-ASERT (2d)` to within 0.6 claims over 6 days (`+484.2` vs `+483.6`).
`SplitCap-ASERT (6h, state 1d)` breaks that telescoping debt by capping
`T_next` at `1d`, cutting the burst from `+501.0` (`Anchored-6h`) and `+70.0`
(`PerClaim 6h/2d`) down to **`+34.0` claims** (~0.06% of one 52,500-claim
halving era), while keeping `T_claim` uncapped so the first post-outage claim
still lands in `1.0` minute.

### Scenario 6: Permanent 100x hashrate crash

Starts at `100x` equilibrium (`+6.64` bits), Day 0-1 at `100x`, then drops
permanently to `1x` for Days 1-30 (ideal Days 1-15 = `540` claims):

![Permanent 100x hashrate crash](safa-daa/crash-100x.svg)

| DAA | First wait (h) | Reached % | Max stall (h) | Recover to 2x (h) | Rec % | Claims Days 1-15 |
|---|---:|---:|---:|---:|---:|---:|
| `SAFA-linear` | 11.8 | 100% | 12.6 | 19.4 | 100% | 403.8 |
| `Anchored-ASERT (6h)` | 15.4 | 100% | 17.3 | 39.4 | 100% | 444.7 |
| `Anchored-ASERT (2d)` | 41.8 | 100% | 59.2 | **319.5** | 100% | 87.4 |
| `PerClaim-ASERT (1h, cap 6h)` | 5.8 | 100% | 6.1 | 8.1 | 100% | 492.4 |
| `PerClaim-ASERT (4h, cap 2d)` | 12.0 | 100% | 13.7 | 26.5 | 100% | 464.8 |
| `PerClaim-ASERT (6h, cap 2d)` | 15.3 | 100% | 17.2 | 39.4 | 100% | 445.2 |
| `PerClaim-ASERT (12h, cap 2d)` | 22.0 | 100% | 26.8 | 78.9 | 100% | 385.9 |
| `PerClaim-ASERT (2d, cap 2d)` | 42.3 | 100% | 62.1 | **337.6** | 100% | 75.2 |
| `PerClaim-ASERT (2d, cap 14d)` | 41.8 | 100% | 59.2 | **319.2** | 100% | 87.6 |
| **`SplitCap-ASERT (6h, state 1d)`** | **15.3** | **100%** | **17.2** | **40.1** | **100%** | **444.5** |
| `SplitCap-ASERT (12h, state 2d)` | 22.0 | 100% | 26.8 | 78.9 | 100% | 385.9 |
| `SplitCap-ASERT (2d, state 2d)` | 41.8 | 100% | 59.5 | **335.4** | 100% | 77.0 |
| `Asym-ASERT (4h/12h, cap 2d)` | 24.6 | 100% | 30.4 | 90.6 | 100% | 261.1 |
| `CW-144 (2017 BCH ref)` | **66.3** | 100% | **128.5** | **never** | 0% | **9.4** |

Note why `HL = 2d` takes ~13-14 days regardless of the cap: even uncapped,
`log2(100) * 48h = 319h`. At `HL = 6h`, the same recovery takes `40.1h`.

### Scenario 7a: 4-thread rational miner allocation

Four independent vaults (`ideal = 2,400` ticks each), `4x` total hashrate
always pointed at `argmax_i T_claim_i(H)` (10 seeds x 14 days, ideal
aggregate = `144.0` claims/day):

| DAA | Aggregate claims/d | Thread min/max balance | Agg. P99 gap (m) | Agg. max gap (m) |
|---|---:|---:|---:|---:|
| `SAFA-linear` | 137.35 | 0.994 | 44.0 | 90.0 |
| `Anchored-ASERT (2d)` | 140.47 | 0.998 | 46.0 | 103.0 |
| `PerClaim-ASERT (4h, cap 2d)` | 143.56 | 0.999 | 44.0 | 83.0 |
| `PerClaim-ASERT (6h, cap 2d)` | 143.43 | 0.999 | 44.0 | 103.0 |
| `PerClaim-ASERT (12h, cap 2d)` | 143.01 | 0.999 | 44.0 | 103.0 |
| **`SplitCap-ASERT (6h, state 1d)`** | **143.43** | **0.999** | **44.0** | **103.0** |
| `SplitCap-ASERT (12h, state 2d)` | 143.01 | 0.999 | 44.0 | 103.0 |

### Scenario 7b: 1-minute private chaining vs 600-tick CLTV pacing vs 10-minute blocks

Excess claims over the `36/day` baseline in S2 (24h 100x spike) and S5
(first 24h after 14-day idle outage), comparing:

- `1m-chain`: 1-minute blocks, up to 1 claim per block (40x theoretical cap =
  `1,440/day`), modeling a miner chaining claims privately;
- `1m-CLTV`: 1-minute blocks, honest public state advancing only at 600-tick
  CLTV boundaries (`height % 10 == 0`, 4x cap = `144/day`, max `+108` excess);
- `10m`: 10-minute blocks (600 ticks/block, 4x cap = `144/day`).

| DAA | S2: 1m-chain | S2: 1m-CLTV | S2: 10m | S5: 1m-chain | S5: 1m-CLTV | S5: 10m |
|---|---:|---:|---:|---:|---:|---:|
| `SAFA-linear` | +3.2 | +3.6 | +4.2 | +1.4 | +2.4 | +2.0 |
| `Anchored-ASERT (6h)` | +60.4 | +56.2 | +54.0 | **+501.0** | +108.0 | +108.0 |
| `Anchored-ASERT (2d)` | **+328.3** | +108.0 | +99.9 | **+348.9** | +108.0 | +102.2 |
| `PerClaim-ASERT (4h, cap 2d)` | +41.0 | +39.2 | +38.2 | +70.5 | +68.8 | +68.1 |
| `PerClaim-ASERT (6h, cap 2d)` | +60.5 | +56.3 | +54.1 | +70.0 | +66.0 | +63.7 |
| `PerClaim-ASERT (12h, cap 2d)` | +112.5 | +90.7 | +80.5 | +62.8 | +54.7 | +48.6 |
| `PerClaim-ASERT (2d, cap 2d)` | **+329.0** | +108.0 | +99.9 | +25.0 | +16.1 | +11.6 |
| **`SplitCap-ASERT (6h, state 1d)`** | **+60.5** | **+56.3** | **+54.1** | **+34.0** | **+33.0** | **+32.0** |
| `SplitCap-ASERT (12h, state 2d)` | +112.5 | +90.7 | +80.5 | +62.8 | +54.7 | +48.7 |
| `SplitCap-ASERT (2d, state 2d)` | **+329.0** | +108.0 | +99.9 | +25.9 | +16.5 | +12.2 |
| `CW-144 (2017 BCH ref)` | **+281.3** | +108.0 | +99.0 | +42.7 | +22.2 | +15.4 |

Under honest 600-tick CLTV pacing (`1m-CLTV`), `Anchored-ASERT` and `CW-144`
hit the `+108.0` ceiling; under private 1-minute chaining (`1m-chain`),
`Anchored-ASERT (6h)` spikes to **`+501.0`** in 24 hours. `SplitCap-ASERT
(6h, state 1d)` behaves nearly identically across all three pacing modes
(`+34.0` / `+33.0` / `+32.0` in S5; `+60.5` / `+56.3` / `+54.1` in S2).

## Limits of this analysis

- **Fixed block spacing in ticks.** Each simulated BCH block advances `ticks`
  by exactly 60 (post-CHIP-2025-03 chipnet and future mainnet), with wall time
  drawn independently from `Exp(60s)`. Real blocks follow BCH's ASERT feedback
  loop, so extreme timestamp variance can slightly correlate block times with
  wall time.
- **No propagation delay, orphans, or reorgs.** In practice, competing claims
  for the same `(thread, height)` lose to the first block mined; only one
  claim wins per thread per height.
- **Stylized adversaries.** Real switch-miners respond to token market prices,
  not only fixed `0.80x` / `1.25x` difficulty ratios; the S3 and S4 scenarios
  bracket hopping incentives rather than forecast them.
- **Single-seed trajectories.** The line plots show seed 0 for visual clarity;
  all summary tables average 10 to 20 Common-Random-Numbers seeds.
- **Measured contract cost.** Implemented in `p2poolv2_safa/safa.cash` and
  measured in `libauth-rs` BCH 2026 VM (chipnet, 4 threads, Bitcoin's
  emission): redeem script `1,394` bytes (`-18` bytes vs v3 linear's
  `1,412` and `-65` bytes vs `1,459` with the 4-week fallback), `K = 1,975`,
  smallest last-era claim `208,294 / 1,336,800` op-cost (`15.6%`), deepest
  claim `155 / 1,524` hash iterations (`10.2%`).
- **Reproducibility.** Per repository language rules (`AGENTS.md`), no Python
  scripts were committed to the repository. The simulation and SVG generator
  ran offline using Python 3.13 stdlib against the exact integer constants of
  `p2poolv2_safa/src/targets.rs` and `p2poolv2_safa/safa.cash`.

## Related covenant design decisions

Following community feedback on future BCH fee markets, fractional satoshis,
and the 4-week DAA fallback, three additional covenant simplifications are
implemented alongside `SplitCap-ASERT`:

- **Drop the 4-week DAA fallback and `ref_bits`.** Under `aserti3-2d`, real
  headers stay inside Function 7's band even after outages or hashrate crashes.
  After a block-interval speedup, the fallback's `+10%` easy edge rejects real
  headers anyway; if BCH ever replaces ASERT outright, a 4-week wait limits
  emission to roughly one claim per thread every four weeks (~4,000 years per
  era), while a shorter wait would allow `>> 4` (16x harder per claim) to reach
  BTC-level difficulty in about two claims. Removing it shrinks vault state
  from 16 bytes to 12 bytes (`[thread4 | height4 | target_bits4]`).
- **Keep vault-funded single-input claims (`OP_TXINPUTCOUNT == 1`).** Miners
  do not fund claim inputs; the vault pays its own claim fees and output dust
  from its seed and top-ups.
- **Separate consensus upper bounds from 2026 relay policy floors.** Hardcoded
  2026 policy minimums are removed from `safa.cash` while upper drain caps
  remain unchanged: `0 <= fee <= 3S`, `0 <= share_sats <= 800`, no hardcoded
  vault output floor (`>= 0` by consensus), and top-ups use strict
  `OP_OUTPUTVALUE > OP_UTXOVALUE` (`TOP_UP_MIN_SATS = 1`, replacing an
  arbitrary 8,000-satoshi constant). Every top-up must push the full ~1,394-byte
  redeem script (~1,650-byte transaction), so the network's live relay fee
  scales spam cost dynamically with `minrelaytxfee` and fractional satoshis.
  Under TXv5 (`https://github.com/bitjson/bch-txv5`), `OP_UTXOVALUE` and
  `OP_OUTPUTVALUE` return truncated whole satoshis (while
  `OP_UTXOVALUEPRECISE` and `OP_OUTPUTVALUEPRECISE` expose exact units):
  strict `>` prevents sub-satoshi shaving on top-ups, and the `3S` claim cap
  holds to within a few satoshis. Current builders (`build_claim*`) keep safe
  2026 relay defaults (`fee_rate` 1..=3, `output_sats = 800`,
  `min_vault_sats = 800`).
