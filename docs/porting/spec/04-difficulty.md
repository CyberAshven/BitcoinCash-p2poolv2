# 04 Difficulty

> Native peer only: section 04 of 09.
> Previous: [03 Share format](03-share-format.md).
> Next: [05 Validation](05-validation.md).
> Running a node beside your pool? You do not need this page:
> [Find your page](../README.md#find-your-page).

Scope: the share target on the Bitcoin Cash share chain. This covers
targets, the compact nBits form and work; the share-target ASERT anchored at
each share's parent, with its clamp; the difficulty band that lets a share be
harder than its minimum; the weak target controller; and, kept separate, the
Bitcoin Cash block nBits ASERT that P2Pool uses to check the embedded header
of a token share. The field layouts these rules read are in
[03](03-share-format.md). Where in validation each check runs is in
[05](05-validation.md). How work is summed for fork choice and PPLNS credit
is in [05](05-validation.md) and [07](07-pplns-accounting.md).

Source of truth: commit `b486e74f` (branch `alpha`). All paths are relative to the repository root; `lib/` stands for `p2poolv2_lib/src/`.

All arithmetic in this section is integer arithmetic. A port MUST NOT use
floating point in any rule below. The only floating-point code in this area
is `anchor_target_for_network_hashrate` (`lib/pool_difficulty.rs:207`), and
it runs in sim builds only.

## 1. Targets, compact form and work

### 1.1 Targets and proof of work

A target `T` is an unsigned 256-bit integer, and a lower target is harder.
A hash `h` (32 bytes, internal order) meets `T` when the hash, read as a
little-endian 256-bit integer, is at most `T` (rust-bitcoin
`Target::is_met_by`, `src/pow.rs:224`). Section [03](03-share-format.md#5-embedded-bitcoin-cash-header-and-proof-of-work)
says which hash is compared.

### 1.2 Compact decode

Every compact field of a share header (`wanted_bits`, `asert_bits`, `bits`)
is decoded with rust-bitcoin 0.32.102 `Target::from_compact`
(`src/pow.rs:176`). A port MUST decode exactly this way:

```text
decode_compact(c: u32) -> u256:
    e = c >> 24
    if e <= 3:
        mant  = (c & 0x00FFFFFF) >> (8 * (3 - e))
        shift = 0
    else:
        mant  = c & 0x00FFFFFF
        shift = 8 * (e - 3)          # u32
    if mant > 0x007FFFFF:
        return 0                     # "negative": the target is zero
    return (mant << (shift & 0xFF)) mod 2^256
```

The code differs from BCHN's `arith_uint256::SetCompact` on non-canonical
input:

| Input | This decoder | BCHN `SetCompact` |
|---|---|---|
| Sign bit set (`mant > 0x7FFFFF` after the `e <= 3` shift) | target 0, no error | negative flag; callers refuse it |
| `e <= 3` and bit `0x800000` set, e.g. `0x01800000` | `0x80`: the sign test runs after the shift | 0, flagged negative |
| `e > 34` | the shift wraps modulo 256 (`U256::wrapping_shl`, `src/pow.rs:857`) | overflow flag |
| Mantissa 0 | target 0 | 0 |

A target of 0 can never be met. It still flows through the rules: work
(1.4) treats it as the hardest target, and the band (section 3) refuses a
share whose `bits` decode to it. From share version 2 on the band check also
refuses every form this decoder reads differently from BCHN, in `bits` and
in `wanted_bits`, as not canonical (1.5).

### 1.3 Compact encode

Every compact value the share chain computes, including the ASERT result,
is encoded with `Target::to_compact_lossy` (`src/pow.rs:203`), the standard
`GetCompact`. The encoding truncates: it never rounds up.

```text
encode_compact(t: u256) -> u32:
    size = (bit_length(t) + 7) / 8
    if size <= 3:
        compact = (low_64_bits(t) << (8 * (3 - size))) mod 2^32
    else:
        compact = low_32_bits(t >> (8 * (size - 3)))
    if compact & 0x00800000:
        compact = compact >> 8
        size = size + 1
    return compact | (size << 24)
```

### 1.4 Work

`work(T) = floor(2^256 / (T + 1))`, with three special cases. A port MUST
produce these values (`Target::to_work`, `src/pow.rs:235`; `U256::inverse`,
`src/pow.rs:630`):

| `T` | `work(T)` |
|---|---|
| 0 | `2^256 - 1` |
| 1 | `2^256 - 1` (not `2^255`) |
| `2^256 - 1` | 1 |
| otherwise | `(NOT T) / (T + 1) + 1`, which equals `floor(2^256 / (T + 1))` |

`target_work` (`lib/shares/weak.rs:303`) is `work(T)` saturated to
`2^128 - 1`. A share's work is `work(decode_compact(bits))`
(`ShareHeader::get_work`, `lib/shares/share_block/mod.rs:264`). The
`difficulty` method (`src/pow.rs:261`) is for display only. At the chain
ceiling `0x1c384bd7` it reads about 4.55 against mainnet's
`0x1d00ffff`.

### 1.5 Exact compact values or decoded targets

Some rules compare the 32-bit compact values themselves, and others compare
the decoded 256-bit targets. A port MUST use the same kind of comparison
in each place:

| Comparison | Kind | Source |
|---|---|---|
| `asert_bits` equals the ASERT result | compact `u32` equality | `validate_with_pool_difficulty`, `lib/shares/validation/mod.rs:2241` (the check at line 2257) |
| A weak share's `bits` equals its `asert_bits` | compact `u32` equality | `validate_weak_share_header_for_target`, `lib/shares/validation/weak_shares.rs:500` |
| Is a share mined at its minimum (`is_at_minimum`) | compact `u32` equality | `lib/shares/weak.rs:323` |
| Band bounds, `wanted_bits` signals | decoded 256-bit targets | section 3 |
| `bits` and `wanted_bits` are canonical, from share version 2 on | decode, encode again, compare as `u32` | `is_canonical_compact`, `lib/shares/canonical_compact.rs:38`; section 3.3 |
| Weak target, asking | exact 256-bit targets, never compact | section 4 |
| Proof of work | decoded target | 1.1 |

Because of the first row, `asert_bits` is always a canonical encoder output,
and so is every anchor ASERT reads. In a share that follows version 1,
`bits` and `wanted_bits` are only compared by value, so a non-canonical form
with the same value (`0x1d004000` decodes to the same target as
`0x1c400000`) passes the band. It is not "at the minimum", though, under the
second and third rows.

In a share that follows version 2 or newer, `bits` and `wanted_bits` MUST
each be canonical:

```text
is_canonical(c: u32) -> bool:
    t = decode_compact(c)                      # 1.2
    return t != 0 and encode_compact(t) == c   # 1.3
```

A form that passes is one BCHN's `SetCompact` reads without its negative or
overflow flag, written the one way `GetCompact` writes it. The rule refuses a
set sign bit (`0x1c800000`), the shifted sign bit of `0x01800000`, exponents
above the target's size (`0x2300ffff`), a zero target (`0x00000000`), and a
target written one byte off (`0x1d004000` for `0x1c400000`, `0x1e000080` for
`0x1d008000`). Value equality and `u32` equality then agree, so a share whose
`bits` equals its minimum by value is at the minimum.

### 1.6 Vectors

Each row is asserted by a reference test and published for porters in
`docs/porting/vectors/difficulty.json`. The compact rows are under
`compact`, named by the compact value's 8 hex digits, and each is asserted by
`difficulty_vector_compact_<name>` (`lib/pool_difficulty.rs:1348` to
`:1582`): `Target::from_compact` gives the decoded target,
`Target::to_compact_lossy` the re-encoded value, and `is_canonical_compact`
the `canonical` flag (1.5). The work rows are under
`work`, asserted by `difficulty_vector_work_<name>` through `target_work`
(`lib/shares/weak.rs:1355` to `:1382`).

| Compact | Decoded target | Re-encoded | Canonical |
|---|---|---|---|
| `0x1c384bd7` | `0x384bd7 << 200` | `0x1c384bd7` | yes |
| `0x1d00ffff` | `0xffff << 208` | `0x1d00ffff` | yes |
| `0x1c400000` | `0x400000 << 200` (`2^222`) | `0x1c400000` | yes |
| `0x1d004000` | `0x4000 << 208` (`2^222`) | `0x1c400000` | no |
| `0x04923456` | 0 (sign bit) | - | no |
| `0x01003456` | 0 | - | no |
| `0x01123456` | `0x12` | `0x01120000` | no |
| `0x02123456` | `0x1234` | `0x02123400` | no |
| `0x03123456` | `0x123456` | `0x03123456` | yes |
| `0x04123456` | `0x12345600` | `0x04123456` | yes |
| `0x01800000` | `0x80` | `0x02008000` | no |
| `0x05009234` | `0x92340000` | `0x05009234` | yes |
| `0x1d008000` | `0x8000 << 208` (`2^223`) | `0x1d008000` | yes |
| `0x1e000080` | `0x80 << 216` (`2^223`) | `0x1d008000` | no |
| `0x00000000` | 0 | - | no |

| Target | `work` |
|---|---|
| `decode(0x1c384bd7)` | 19,530,814,924 |
| `decode(0x1c400000)` | 17,179,869,183 |
| `decode(0x1d00ffff)` | 4,295,032,833 |
| `decode(0x1b4188f5)` | 4,295,033,593,023 |

## 2. Share-target ASERT

### 2.1 Constants

| Name | Value | Source |
|---|---|---|
| `IDEAL_BLOCK_TIME` | 10 seconds | `lib/sim_overrides.rs:16`, read through `ideal_block_time` (line 82) |
| `HALFLIFE` | 600 seconds | `lib/sim_overrides.rs:19`, read through `half_life` (line 100) |
| `RADIX` | 65536 (`2^16`) | `lib/pool_difficulty.rs:39` |
| Cubic coefficients | `195766423245049`, `971821376`, `5127`, rounding term `2^47` | `asert_target_with_easy_clamp`, `lib/pool_difficulty.rs:123` |
| Chain ceiling (easiest share target) | `0x1c384bd7` (`MINI_ANCHOR_TARGET`) | `lib/shares/bch_genesis.rs:35`; `target_ceiling`, line 141 |
| `BCH_ASERT_ANCHOR_TAG` | `"asert-parent"` | `lib/pool_difficulty.rs:43` |

A sim build (`cfg(feature = "sim")`) may set another ideal time. It then
scales the half-life as `600 * ideal / 10`, and it may set another genesis
target and ceiling (`lib/sim_overrides.rs:82`, `:100`, `:181`). Production
always uses 10, 600 and `0x1c384bd7`.

`0x1b4188f5` (`MAX_TARGET_CONSENSUS`, `lib/pool_difficulty.rs:36`) and
`0x1b384bd7` (`MAX_POOL_TARGET`, `lib/shares/share_block/mod.rs:47`) are the
Bitcoin chain's clamp and ceiling. They do not apply to the production
Bitcoin Cash chain. They appear below only because some reference test
vectors use them.

### 2.2 Inputs: the parent anchor

Bitcoin Cash anchors ASERT at the parent of the share being validated
(`PoolDifficulty::target_from_parent`, `lib/pool_difficulty.rs:388`). The
parent is identified by `prev_share_blockhash`:

| Input | Value | Source |
|---|---|---|
| `anchor` | the parent's `asert_bits` (its minimum, not its own `bits`) | `ShareHeader::minimum_bits`, `lib/shares/share_block/mod.rs:284`; `AsertParent::from_header`, `lib/pool_difficulty.rs:274` |
| `td` (time delta) | `parent.time - grandparent.time`, as a signed 64-bit value. When the parent is the genesis share, which has no parent, `grandparent.time` is the genesis share's own time, so `td = 0` | `get_asert_parent`, `lib/shares/chain/chain_store_handle.rs:553` |
| `hd` (height delta) | 0 | `lib/pool_difficulty.rs:394` |
| `halflife`, `ideal` | 600, 10 | 2.1 |
| `easy_clamp` | `target_ceiling(genesis.bits)` = `0x1c384bd7` | `PoolDifficulty::target_ceiling`, `lib/pool_difficulty.rs:433` |

`td` can be negative. A parent's time only has to be above the median time
past of its ancestors ([05](05-validation.md)), so it can be earlier than
the grandparent's time.

### 2.3 Algorithm

This is `asert_target_with_easy_clamp` (`lib/pool_difficulty.rs:123`).
`/` on signed values truncates toward zero. `>>` on a signed value is an
arithmetic (flooring) shift. `next` needs at least 512 bits.

```text
share_asert(anchor: u32, td: i64, hd: i64, halflife: u32, ideal: u32,
            easy_clamp: u32) -> u32:
    max = decode_compact(easy_clamp)

    # Step 1: 16.16 fixed-point exponent, computed in i128
    num      = (td - ideal * (hd + 1)) * 65536
    exponent = trunc(num / halflife)               # toward zero, then i64

    # Step 2: integer and fractional parts
    shifts = exponent >> 16                        # floor
    rem    = exponent - shifts * 65536             # 0 .. 65535

    # Step 3: cubic approximation of 65536 * 2^(rem / 65536)
    poly   = 195766423245049 * rem
           + 971821376 * rem^2
           + 5127 * rem^3
           + 2^47                                  # i128
    factor = (poly >> 48) + 65536                  # 65536 .. 131071

    # Step 4: scale the anchor (u512)
    next = decode_compact(anchor) * factor

    # Step 5: apply the integer shifts
    if shifts >= 0:
        if shifts > 512 - bit_length(next):
            return easy_clamp                      # the u32, unchanged
        next = next << shifts
    else:
        next = next >> (-shifts)                   # a shift of 512 or more gives 0

    # Step 6: drop the fixed point
    next = next >> 16

    # Step 7: clamp
    if next > max: next = max
    if next == 0:  next = 1

    # Step 8
    return encode_compact(next)                    # truncating, 1.3
```

On Bitcoin Cash, the share's minimum is:

```text
asert_bits(child) = share_asert(parent.asert_bits,
                                parent.time - grandparent.time, 0,
                                600, 10, 0x1c384bd7)
```

`calculate_target_clamped` (`lib/pool_difficulty.rs:416`) clamps the result
to the ceiling a second time. On Bitcoin Cash that changes nothing, because
Step 7 has already clamped to the same ceiling.

Notes for implementers:

- The early return in Step 5 returns `easy_clamp` itself. That value is
  canonical, so it equals what Steps 6 to 8 would produce after clamping to
  `max`. A port that uses a wider integer and clamps instead gets the same
  answer.
- With `hd = 0`, an on-schedule parent (`td = 10`) gives `exponent = 0` and
  `factor = 65536`, so the anchor is returned unchanged.
- The truncating division in Step 1 matters. For `td = 0` the exponent is
  `trunc(-655360 / 600) = -1092`, whereas floor would give `-1093`.

### 2.4 The ceiling and the minimum target

- Easiest: the result is never easier than `0x1c384bd7`. This target
  ceiling is the chain's difficulty floor. A chain that falls behind
  schedule stops at the ceiling. The next share then starts from the
  ceiling rather than from the schedule, so time the chain spent at the
  ceiling is not carried forward (`target_from_parent`,
  `lib/pool_difficulty.rs:388`).
- Hardest: the result is never below target 1 (Step 7).
- There is no floor at the Bitcoin Cash block's own target. A share target
  can be harder than the block it commits to, for example on chipnet's
  minimum-difficulty blocks (comment on `calculate_target_clamped`,
  `lib/pool_difficulty.rs:416`).
- The operator setting `minimum_difficulty` applies to the stratum side
  only. It is not part of this rule ([09](09-limits-and-anti-spam.md)).

### 2.5 What a share must carry

A share MUST carry `asert_bits` equal, as a `u32`, to the result of 2.3
from its parent. If it does not, it is invalid (`validate_with_pool_difficulty`,
`lib/shares/validation/mod.rs:2245`). A weak share MUST meet the same
condition from its own parent (`lib/shares/validation/weak_shares.rs:518`).
The share's own `bits` may be harder than `asert_bits`, within the band
(section 3). Its proof of work is checked against `decode_compact(bits)`.

### 2.6 Vectors

These vectors are asserted by reference unit tests in
`lib/pool_difficulty.rs`. `clamp` is the `easy_clamp` passed in. The tests
that call `asert_calculate_target` get it from `asert_easy_clamp` (line 68),
which returns `0x1b4188f5` for these anchors.

| Test (line) | anchor | td | hd | clamp | Result |
|---|---|---|---|---|---|
| `test_asert_on_schedule_returns_anchor_target` (525) | `0x1b4188f5` | 10 | 0 | `0x1b4188f5` | `0x1b4188f5` |
| `test_asert_on_schedule_height_1` (535) | `0x1b4188f5` | 20 | 1 | `0x1b4188f5` | `0x1b4188f5` |
| `test_asert_on_schedule_height_60` (543) | `0x1b4188f5` | 610 | 60 | `0x1b4188f5` | `0x1b4188f5` |
| `test_asert_on_schedule_below_max_anchor` (551) | `0x1a4188f5` | 10 | 0 | `0x1b4188f5` | `0x1a4188f5` |
| `test_asert_large_positive_time_delta_clamps_to_max` (864) | `0x1b4188f5` | 72393399 | 3033 | `0x1b4188f5` | `0x1b4188f5` |
| `parent_anchor_keeps_the_parent_target_when_the_parent_is_on_schedule` (1048) | `0x1a4188f5` | 10 | 0 | `0x1b384bd7` | `0x1a4188f5` |
| `parent_anchor_clamps_a_slow_mini_parent_to_the_mini_ceiling` (1107) | `0x1c2a0000` | 4000 | 0 | `0x1c384bd7` | `0x1c384bd7` |

Other tests in the same file pin properties rather than values:

- `parent_anchor_doubles_the_target_after_a_half_life_late_parent` (1066):
  anchor `0x1a4188f5` with `td = 610` gives a result in
  `(2T - 2T/1024, 2T]`, where `T = decode(0x1a4188f5)`.
- `parent_anchor_gives_the_first_share_the_genesis_anchor_target` (1092):
  the first share's minimum is the same under both anchor rules.
- `public_asert_with_production_constants_is_the_parent_anchor_rule` (1129):
  the public function with production constants is the Bitcoin Cash rule.

The following vectors use `hd = 0`, halflife 600, ideal 10 and clamp
`0x1c384bd7`, the Bitcoin Cash rule's arguments. They are published for
porters in `docs/porting/vectors/difficulty.json` under
`share_asert.vectors`, named `anchor_<anchor>_td_<td>` (`td_minus_<n>` for a
negative `td`). Each Result is asserted by `difficulty_vector_asert_<name>`
(`lib/pool_difficulty.rs:1619` to `:2020`), which runs the vector through the
Bitcoin Cash parent-anchor rule, `PoolDifficulty::calculate_target_clamped`
with `Chain::BitcoinCash`; `difficulty_vector_asert_constants_are_the_bitcoin_cash_rules`
(`:1600`) checks the shared arguments against the production constants and
the chain's ceiling, and the `td = 0` test (`:1642`) also checks that the
first share after each network's genesis share gets `0x1c37a6cc`. The
exponent, shifts, rem and factor columns are the intermediate values of 2.3
for debugging a port; the code does not expose them and no test asserts
them.

| anchor | td | exponent | shifts | rem | factor | Result |
|---|---|---|---|---|---|---|
| `0x1c384bd7` | 10 | 0 | 0 | 0 | 65536 | `0x1c384bd7` |
| `0x1c384bd7` | 0 | -1092 | -1 | 64444 | 129571 | `0x1c37a6cc` (first share on every network) |
| `0x1c384bd7` | 1 | -983 | -1 | 64553 | 129720 | `0x1c37b72e` |
| `0x1c384bd7` | 9 | -109 | -1 | 65427 | 130922 | `0x1c383b58` |
| `0x1c384bd7` | 11 | 109 | 0 | 109 | 65612 | `0x1c384bd7` (clamped) |
| `0x1c384bd7` | 610 | 65536 | 1 | 0 | 65536 | `0x1c384bd7` (clamped) |
| `0x1c384bd7` | -120 | -14199 | -1 | 51337 | 112805 | `0x1c307351` |
| `0x1c384bd7` | -590 | -65536 | -1 | 0 | 65536 | `0x1c1c25eb` |
| `0x1c2a0000` | 1 | -983 | -1 | 64553 | 129720 | `0x1c299118` |
| `0x1c2a0000` | -120 | -14199 | -1 | 51337 | 112805 | `0x1c242589` |
| `0x1c2a0000` | 4000 | 435814 | 6 | 42598 | 102836 | `0x1c384bd7` (clamped) |
| `0x1a4188f5` | 0 | -1092 | -1 | 64444 | 129571 | `0x1a40c8d4` |
| `0x1a4188f5` | 310 | 32768 | 0 | 32768 | 92674 | `0x1a5cac2d` |
| `0x1a4188f5` | -290 | -32768 | -1 | 32768 | 92674 | `0x1a2e5616` |
| `0x1a4188f5` | 610 | 65536 | 1 | 0 | 65536 | `0x1b008311` |
| `0x1a4188f5` | 3600 | 392123 | 5 | 64443 | 129569 | `0x1b103224` |
| `0x1b4188f5` | 1 | -983 | -1 | 64553 | 129720 | `0x1b40dbe7` |

## 3. Difficulty band

A share may be mined at a target harder than its minimum `T_asert`
(`asert_bits`), down to `T_asert * 1024 / band_cap`. The band cap `C`
follows the parent's signal, one step per share.

### 3.1 Constants

| Name | Value | Source |
|---|---|---|
| `BAND_CAP_UNIT` | 1024 (a cap of 1) | `lib/shares/band.rs:43` |
| `BAND_CAP_MAX_MULTIPLE` (`C_MAX`) | 64 | `lib/shares/band.rs:46` |
| `BAND_CAP_MAX` | 65536 (64 x 1024) | `lib/shares/band.rs:49` |
| `GENESIS_BAND_CAP` | 1024 | `lib/shares/band.rs:52` |
| `BAND_STEP_DIVISOR` | 512 | `lib/shares/band.rs:57` |
| `BCH_BAND_RULE_TAG` | `"band-c64"` | `lib/shares/band.rs:61` |

### 3.2 Next band cap

These are `next_band_cap` (`lib/shares/band.rs:124`), `work_multiple`
(line 140) and `parent_wanted_more` (line 162). Inputs are the parent's
`asert_bits`, `wanted_bits` and `band_cap`. Use u64 for the cap and u512 for
the target products.

```text
wanted_more(p) =
    decode(p.wanted_bits) * p.band_cap < decode(p.asert_bits) * 1024

work_multiple(p) =
    r = work(decode(p.wanted_bits)) / work(decode(p.asert_bits))   # floor
    u = (r > 64) ? 64 : r
    return max(u, 1)

next_band_cap(p) =
    c = p.band_cap                                                 # u64
    if wanted_more(p):
        n = c + c * work_multiple(p) / 512                         # saturating add
    else:
        n = c - c / 512
    return clamp(n, 1024, 65536)
```

### 3.3 The band check

This is `check_share_band` (`lib/shares/band.rs:250`), run on every Bitcoin
Cash share and weak share after the `asert_bits` check of 2.5. The checks
run in this order, and the first failure decides the error:

| # | Condition that MUST hold | Error |
|---|---|---|
| 0 | From share version 2 on: `is_canonical(bits)`, then `is_canonical(wanted_bits)` (1.5) | `NonCanonicalBits`, `NonCanonicalWantedBits` |
| 1 | `weak_ratio == next_weak_ratio(parent.weak_ratio, parent.weak_count, parent.weak_asking)` (4.3) | `WeakRatio` |
| 2 | `band_cap == next_band_cap(parent)` | `BandCap` |
| 3 | `decode(bits) <= decode(asert_bits)` | `EasierThanMinimum` |
| 4 | `decode(bits) * band_cap >= decode(asert_bits) * 1024`, in u512, using the share's own `band_cap` | `HarderThanCap` |

The version is the one in the share's own header, so a node that syncs the
chain after the switch judges older shares as they were judged then. Beyond
its form `wanted_bits` is never checked against anything. It only feeds the
next share's cap (3.2) and the asking signal (4.4).

### 3.4 Job targets (node policy, not consensus)

To mine at `m / 1024` times the minimum's work, a node SHOULD do the
following (`heavier_job_band`, `lib/shares/band.rs:324`):

- Set `bits = target_at_multiple(asert_bits, clamp(m, 1024, band_cap))`.
- Set `wanted_bits` to the harder of `target_at_multiple(asert_bits, m)` and
  `bits` when `m` exceeds the cap. Otherwise set it to `bits`.

`target_at_multiple` (line 341) works as follows:

1. It takes `ceil(T_asert * 1024 / m)`.
2. `compact_at_or_above` (line 350) then picks the easiest compact value
   whose decoded target is at least that. This is the truncating encoder's
   output, moved one mantissa step up when encoding lost precision.
3. `next_compact_up` (line 363) carries a mantissa of `0x7fffff` into the
   exponent as `0x008000`.

The resulting target always stays inside the band.

### 3.5 Vectors

These are asserted by unit tests in `lib/shares/band.rs`. Test constants
(line 442):

- `MINIMUM = 0x1c400000`
- `MINIMUM/2 = 0x1c200000`
- `MINIMUM/4 = 0x1c100000`
- `MINIMUM/8 = 0x1c080000`
- `FAR_HARDER = 0x1b008000`
- `FAR_EASIER = 0x1e010000`

In every case the parent's `asert_bits` is `MINIMUM`.

| Test (line) | Parent `band_cap` | Parent `wanted_bits` | Expected |
|---|---|---|---|
| `a_genesis_parent_gives_a_band_of_one` (416) | 1024 | `MINIMUM` | 1024 |
| `a_parent_that_wanted_no_more_pulls_the_cap_down_one_step` (431) | 2048 | `MINIMUM/2` | 2044 |
| `a_parent_that_wanted_more_pushes_the_cap_up_by_the_work_it_wanted` (447) | 4096 | `MINIMUM/8` | 4160 (`u = 8`) |
| `a_parent_held_at_the_minimum_counts_the_work_it_wanted` (464) | 1024 | `MINIMUM/2` | 1028 (`u = 2`) |
| `the_work_multiple_is_at_most_c_max` (481) | 2048 | `FAR_HARDER` | 2304 (`u = 64`) |
| `the_work_multiple_rounds_down` (497) | 2048 | `0x1c199999` (2/5) | 2056 (`u = 2`) |
| `the_cap_stops_at_c_max` (515) | 65536 | harder | 65536 |
| `the_cap_never_falls_below_one` (530) | 1024 | `MINIMUM` | 1024 |
| `a_minority_wanting_thirty_times_the_work_opens_a_band_of_one` (549) | 1024 | `0x1c022222` (1/30) | 1084, then 1066 after nine shares that wanted no more |
| `a_parent_that_wanted_an_easier_target_did_not_want_more` (807) | 4096 | easier than its target | 4088 |

The next table checks shares against a parent with cap 4104, so the share's
cap is 4096 and `asert_bits = MINIMUM`:

| Test (line) | Share `bits` | Result |
|---|---|---|
| `a_share_at_the_minimum_is_inside_the_band` (588) | `MINIMUM` | valid |
| `a_share_at_the_cap_is_inside_the_band` (615) | `MINIMUM/4` | valid |
| `a_share_one_compact_step_past_the_cap_is_refused` (640) | `0x1c0fffff` | `HarderThanCap` |
| `a_share_twice_past_the_cap_is_refused` (672) | `MINIMUM/8` | `HarderThanCap` |
| `a_share_easier_than_the_minimum_is_refused` (704) | `0x1c400001` | `EasierThanMinimum` |
| `a_band_cap_off_its_step_is_refused` (735) | declares `band_cap` 4104 | `BandCap { declared: 4104, expected: 4096 }` |
| `wanted_bits_easier_than_the_share_are_inside_the_band` (768) | `MINIMUM`, wanted easier | valid |
| `a_weak_ratio_one_step_from_the_parents_is_inside_the_band` (352) | parent ratio 256000 carrying 33 | ratio 255000 valid |
| `a_weak_ratio_off_its_step_is_refused` (373) | another ratio | `WeakRatio { expected: 255000 }` |

Job policy, `heavier_job_band(MINIMUM, 4096, m)` (lines 1051 to 1085):

| `m` | `bits` | `wanted_bits` |
|---|---|---|
| 1024 | `MINIMUM` | `MINIMUM` |
| 2048 | `MINIMUM/2` | `MINIMUM/2` |
| 8192 | `MINIMUM/4` | `MINIMUM/8` |

`next_compact_up(0x1c7fffff) = 0x1d008000`
(`a_compact_step_up_carries_into_the_exponent`, line 1114).

## 4. Weak target controller

A weak share is a proof of work that misses its own share target but meets
an easier weak target set by its parent. Shares carry weak shares so that
small miners are credited ([03](03-share-format.md#7-weak-share),
[07](07-pplns-accounting.md)).

### 4.1 Constants and the rule tag

`BCH_WEAK_SHARE_RULE_TAG = "weak4-640-100-48-256-320-64-4096-64-32-summary"`
(`lib/shares/weak.rs:149`). After the form `weak4`, its numeric segments
are:

| Segment | Constant | Value | Source |
|---|---|---|---|
| 640 | `WEAK_CAP` | 640 weak shares per share | `lib/shares/weak.rs:92` |
| 100 | `INCLUDER_CUT` | 100 basis points | line 122 |
| 48 | `WEAK_DEPTH` | 48 shares | line 118 |
| 256 | `WEAK_RATIO_MAX_MULTIPLE` (`R_MAX`) | 256, so `WEAK_RATIO_MAX = 262144` | lines 60, 63 |
| 320 | `WEAK_FILL_MAX` | 320 | line 105 |
| 64 | `WEAK_ASK_DIVISOR` | 64 | line 109 |
| 4096 | `WEAK_RATIO_ASK_MAX_MULTIPLE` (`R_ASK_MAX`) | 4096, so `WEAK_RATIO_ASK_MAX = 4194304` | lines 67, 70 |
| 64 | `WEAK_IDLE_CAP` | 64 | line 97 |
| 32 | `GENESIS_WEAK_RATIO_MULTIPLE` | 32, so `GENESIS_WEAK_RATIO = 32768` | lines 75, 83 |

Constants that are not in the tag:

| Constant | Value | Source |
|---|---|---|
| `WEAK_RATIO_UNIT` | 1024 | line 56 |
| `WEAK_RATIO_STEP_DIVISOR` | 256 | line 86 |
| `WEAK_FILL` | 32 | line 101 |
| `WEAK_BYTES` | 983,040 | line 112 |
| `MAX_WEAK_SCRIPT_SIG_BYTES` | 100 | line 129 |

### 4.2 Weak target

This is `weak_target` (`lib/shares/weak.rs:277`) and `parent_weak_target`
(line 297). The weak target that weak shares mined on parent `P` must meet
is:

```text
weak_target(P) =
    r       = clamp(P.weak_ratio, 1024, 4194304)
    minimum = decode(P.asert_bits)                 # P's minimum, not its bits
    scaled  = minimum * r / 1024                   # u512, floor
    capped  = min(scaled, decode(ceiling))         # ceiling = 0x1c384bd7
    return max(capped, minimum)                    # exact 256-bit, not compact
```

The ceiling is the validator's `target_ceiling`, which production nodes set
to `target_ceiling(genesis.bits)` (`with_target_ceiling`,
`lib/shares/validation/mod.rs:1106`; `lib/node/actor.rs:700`).

### 4.3 Next weak ratio

This is `next_weak_ratio` (`lib/shares/weak.rs:233`). Each share's
`weak_ratio` MUST equal this function applied to its parent's header
(row 1 of 3.3). The genesis share carries 32768.

```text
next_weak_ratio(r, count, asking):          # r: u32; count, asking: u16; math in u64
    step  = r / 256
    asked = count <= 320 and asking * 64 > count
    if asked:
        n = min(r + step, 4194304)
    else if count > 32 or r > 262144:
        n = r - step
    else if count < 32:
        n = min(r + step, 262144)
    else:
        n = r
    return max(n, 1024)
```

### 4.4 Asking

A weak share asks for an easier weak target when
`decode(header.wanted_bits) > weak_target(parent)` (`weak_share_asks`,
`lib/shares/weak.rs:263`). The comparison is strictly greater, on exact
256-bit values. A share's `weak_asking` MUST equal the number of weak
shares it carries that ask ([05](05-validation.md)).

### 4.5 How many weak shares a share may carry

```text
weak_cap_for_asking(asking) = clamp(saturating(asking * 64) - 1, 64, 640)
weak_count_allowed(count, asking) = count <= weak_cap_for_asking(asking)
```

These are at `lib/shares/weak.rs:173` and `:166`. A header for which
`weak_count_allowed(weak_count, weak_asking)` is false does not decode
([03](03-share-format.md#32-decode-time-refusals)). `keep_within_asks`
(line 186) is the producer's policy for choosing which weak shares to drop,
and is not a rule.

### 4.6 Weak share proof of work

A weak share `W` on parent `P` MUST satisfy all of the following
(`validate_weak_share_header_for_target`,
`lib/shares/validation/weak_shares.rs:500`; `validate_weak_share_alone`,
line 557; `validate_weak_share_proof_of_work`, line 591):

1. `decode(W.bits) <= decode(ceiling)`.
2. `P` is not the all-zero hash, i.e. `W` is mined on a real share.
3. `W.asert_bits` equals, as a `u32`, the value 2.3 gives from `P`.
4. `W.bits == W.asert_bits` as `u32`: weak shares come only from jobs mined
   at the minimum.
5. `check_share_band(W, P)` passes (3.3).
6. `pow_hash(W) <= weak_target(P)`.
7. `pow_hash(W) > decode(W.bits)`. A hash that meets its own bits is a full
   share and MUST travel as one.

The remaining weak share rules (version, time, coinbase) are in
[05](05-validation.md). In sim builds conditions 6 and 7 always pass
(`pow_meets`, `pow_misses`, `lib/sim_overrides.rs:208`, `:227`).

Weak shares exist only in the gap between the two targets of conditions 6
and 7: `decode(W.asert_bits) < pow_hash <= weak_target(P)`. When the
parent's minimum is at the ceiling, `weak_target(P)` equals the ceiling.
If the child's minimum is also the ceiling, the gap is empty and no weak
share can exist, whatever the ratio.

### 4.7 Weak work and the includer part

- The credit each weak share earns is `weak_work(P) =
  target_work(weak_target(P))`, saturated to `2^128 - 1`
  (`lib/shares/weak.rs:315`).
- A share counts as mined at the minimum when `bits == asert_bits` as
  `u32` (`is_at_minimum`, line 323).
- The carrying share earns `includer_part(x) = x * 100 / 10000`, rounded
  down (line 330).
- How these enter the PPLNS window is in [07](07-pplns-accounting.md).

### 4.8 Vectors

These are asserted by unit tests in `lib/shares/weak.rs`. The test minimum
is `0x1c400000` (line 761).

| Test (line) | Call | Expected |
|---|---|---|
| `a_parent_carrying_more_than_the_fill_lowers_the_ratio_one_step` (818) | `next_weak_ratio(256000, 33, 0)` | 255000 |
| `a_parent_carrying_fewer_than_the_fill_raises_the_ratio_one_step` (823) | `next_weak_ratio(256000, 31, 0)` | 257000 |
| `a_parent_carrying_exactly_the_fill_keeps_the_ratio` (828) | `next_weak_ratio(256000, 32, 0)` | 256000 |
| `a_genesis_parent_carrying_none_raises_the_ratio_from_32` (836) | `next_weak_ratio(32768, 0, 0)` | 32896 |
| `without_asks_the_ratio_never_rises_past_r_max` (939) | `next_weak_ratio(262143, 0, 0)` | 262144 |
| `the_ratio_never_falls_below_one` (944) | `next_weak_ratio(1024, 640, 0)` | 1024 |
| `a_ratio_below_one_from_a_parent_without_one_steps_to_one` (952) | `next_weak_ratio(0, 0, 0)` | 1024 |
| `asked_the_ratio_rises_past_r_max` (961) | `next_weak_ratio(262144, 40, 1)` | 263168 |
| `asked_the_ratio_stops_at_the_ask_maximum` (969) | `next_weak_ratio(4194304, 40, 40)`; `(4194303, 40, 40)` | 4194304; 4194304 |
| `asks_do_not_lift_the_ratio_once_a_share_carries_more_than_the_fill_maximum` (981) | `next_weak_ratio(102400, 320, 320)`; `(102400, 321, 321)` | 102800; 102000 |
| `asks_of_one_weak_share_in_the_divisor_do_not_count_and_one_more_does` (993) | `next_weak_ratio(102400, 128, 2)`; `(102400, 128, 3)` | 102000; 102800 |
| `asked_below_the_fill_the_ratio_rises_as_it_would_without_asks` (999) | `next_weak_ratio(102400, 8, 1)` | 102800 |
| `a_ratio_above_r_max_comes_down_once_nobody_asks` (1004) | `next_weak_ratio(307200, 0, 0)`; `(307200, 32, 0)` | 306000; 306000 |
| `the_asking_weak_shares_bound_how_many_a_share_carries` (847) | `weak_cap_for_asking(0, 1, 2, 10, 11, MAX)` | 64, 64, 127, 639, 640, 640 |
| same | `weak_count_allowed`: `(64,0)`, `(65,1)`, `(65,2)`, `(128,2)`, `(641,641)` | true, false, true, false, false |
| `the_weak_target_follows_a_ratio_above_r_max` (1014) | `weak_target(0x1c400000, 4194304, 0x2000ffff)`; also with ratio `u32::MAX` | `decode(0x1e040000)` for both |
| `the_weak_target_is_the_minimum_times_the_ratio` (1046) | `weak_target(0x1c400000, 4096, 0x1e00ffff)` | `decode(0x1d010000)` |
| `the_weak_target_stops_at_the_ceiling` (1060) | `weak_target(0x1c100000, 262144, 0x1c384bd7)` | `decode(0x1c384bd7)` |
| `the_weak_target_is_never_harder_than_the_minimum` (1072) | `weak_target(0x1e0377ae, 262144, 0x1c384bd7)` | `decode(0x1e0377ae)` |
| `a_weak_share_asks_when_its_wanted_bits_are_easier_than_the_weak_target` (1030) | weak target `decode(0x1d010000)`; `wanted_bits` `0x1d010001`, `0x1d010000`, `0x1c400000` | asks, does not, does not |
| `at_a_ratio_of_one_the_weak_work_is_the_minimums_work` (1084) | ratio 1024 | `weak_work = work(decode(0x1c400000))` |
| `the_includer_part_is_one_percent_rounded_down` (1099) | `includer_part(1000)`, `(99)`, `(100)` | 10, 0, 1 |

On the production chain the genesis share has `weak_ratio` 32768 and
carries no weak shares, so the first share after it (height 1) MUST have
`next_weak_ratio(32768, 0, 0)` = 32896. The share at height 2 has 33024 if
the first share carried no weak shares. These are published under
`weak_ratio` in `docs/porting/vectors/difficulty.json` and asserted by
`difficulty_vector_weak_ratio_genesis`,
`difficulty_vector_weak_ratio_first_share` and
`difficulty_vector_weak_ratio_second_share_after_first_carried_none`
(`lib/shares/weak.rs:1393`, `:1414`, `:1425`), from the genesis shares
`lib/shares/bch_genesis.rs` builds.

## 5. Bitcoin Cash block nBits ASERT (separate rule)

`lib/shares/bch_asert.rs` reimplements BCHN's aserti3-2d for Bitcoin Cash
blocks, including the CHIP-2025-03 tick arithmetic. It is not the share
target, and a port MUST NOT mix the two up. It is used only for these
checks:

- The format check of a token share's embedded Bitcoin Cash header
  (`validate_token_share_asert`, `lib/shares/validation/mod.rs:1065`). It
  applies only on Bitcoin Cash, only to shares with a token commitment, and
  only on mainnet and chipnet ([05](05-validation.md),
  [06](06-coinbase-and-commitments.md)).
- The stratum job check (`template_meets_token_asert`,
  `lib/stratum/work/notify.rs:468`).

BCHN remains the authority on block validity.

### 5.1 How it differs from the share ASERT

| | Share-target ASERT (section 2) | Block nBits ASERT (`bch_asert.rs`) |
|---|---|---|
| Purpose | consensus share target `asert_bits` | band check of an embedded block header's nBits |
| Anchor | the parent share, re-anchored every share | fixed: mainnet block 661,647, bits `0x1804dafe`, parent time 1,605,447,844; chipnet block 16,844, bits `0x1d00ffff`, parent time 1,605,451,779 (`BchAsert::MAINNET`, `CHIPNET`, lines 513, 492) |
| Half-life | 600 s | mainnet 172,800 s; chipnet 3,600 s |
| Spacing | 10 s | 600 ticks, with an interval ratio for one-minute blocks (CHIP-2025-03) |
| Integer width | u512 product | u256 (BCHN `arith_uint256`) |
| Overflow on left shift | returns the share ceiling | returns the proof-of-work limit `2^224 - 1` |
| Clamp | ceiling `0x1c384bd7` | proof-of-work limit (`bch_pow_limit`, line 450; `BCH_POW_LIMIT_BITS = 0x1d00ffff`, line 455) |
| Out-of-range input | none refused | refuses a span from `2^47` on or below `600 - 2^47`, a zero reference or one above the limit, a negative tick delta, and intervals that do not divide 600 (`calculate_asert`, line 722) |
| Compact decode | rust-bitcoin `from_compact` (1.2) | BCHN `SetCompact`, refusing negative, overflowing or zero values (`set_compact`, line 798) |
| Compact encode | `to_compact_lossy` | BCHN `GetCompact` (`get_compact`, line 819), the same algorithm |
| Result | exact `u32` equality required | a band around the computed value |
| Networks | all | mainnet and chipnet; regtest and scalenet have none (`for_network`, line 550) |

The exponent arithmetic is the same: truncating division, a flooring shift
and the same cubic. Shifting by `shifts - 16` in one step, as
`calculate_asert` does, gives the same bits as the share rule's shift
followed by `>> 16`.

### 5.2 The header band

This is `check_header_bits` (`lib/shares/bch_asert.rs:624`). The header's
own time stands in for its parent's time.

- Mainnet: the header passes when `computed / 2 <= target` and
  `target * 100 <= computed * 105`. The limits are `MAINNET_HARD_DIVISOR`
  and `MAINNET_EASY` (lines 466, 439).
- Chipnet: the header passes when `computed / 8 <= target <= computed * 8`
  (lines 469, 444), or when nBits is exactly `0x1d00ffff`.
- On both, the target MUST NOT exceed the proof-of-work limit.

### 5.3 Vectors

These are asserted in `lib/shares/bch_asert/tests.rs`.

- `every_specification_vector_matches` (line 66): the aserti3-2d
  specification's vector runs in `lib/shares/bch_asert/aserti3-2d/`.
- `mainnet_band_is_half_to_one_point_zero_five` (line 298): at the anchor
  height + 1, on schedule:
  - `0x1804dafe`, `0x18026d7f` and `0x18051924` pass;
  - `0x18026d7e` fails as too hard;
  - `0x18051925` fails as too easy;
  - `0x1d00ffff` fails.
- `test_network_easy_edge_is_exactly_eight_times` (line 465): chipnet at
  height anchor + 10,001, dated `anchor_parent_time + 600`, computes 1.
  - `set_compact(0x01080000) = 8` passes.
  - `set_compact(0x01090000) = 9` fails as too easy.
- `compact_round_trips_as_bchn_does` (line 1049):
  - `0x1804dafe`, `0x1d00ffff`, `0x01010000`, `0x1a2b3c4d` and `0x03008000`
    round-trip;
  - `get_compact(2^224 - 1) = 0x1d00ffff`;
  - `set_compact(0x04800001)` and `set_compact(0x04000000)` are refused.

## Open questions

### Settled

- Compact forms BCHN would refuse (`0x01800000`, exponents above 34) in
  `bits` and `wanted_bits`: a share that follows version 2 or newer MUST be
  refused for them (3.3). In a share that follows version 1 a port MUST
  decode them as in 1.2 and accept them. There a share whose `bits` equals its minimum by value but not by
  encoding passes the band but is not "at the minimum" (1.5). A port MUST
  write canonical forms; `asert_bits` always is (2.5).
- `wanted_bits` with the sign bit set, in a share that follows version 1,
  decodes to target 0, counts as wanting `C_MAX`, and moves the next cap up
  by the largest step. A port MUST apply it so. A share that follows version
  2 or newer MUST be refused for it.
- No rule bounds the ASERT interval `td` beyond the median-time-past and
  future-time limits of [05](05-validation.md). A port MUST NOT add one; a
  share dated before its parent may lower the target by more than one
  usual step (590 s before its parent halves it, 2.6).
- The vectors of 1.6, 2.6 and 4.8 are pinned by the `difficulty_vector_`
  tests in `lib/pool_difficulty.rs` and `lib/shares/weak.rs` against
  [difficulty.json](../vectors/difficulty.json). The intermediate ASERT
  columns of 2.6 (exponent, shifts, rem, factor) are informative; the
  Result column is authoritative.
- The block nBits ASERT of a token share needs no pinned switch from share
  version 2 on: the interval comes from the known header of the block the
  share builds on ([05](05-validation.md) A11 and V9). Shares that follow
  version 1 are also checked by the pins at the header gate, and mainnet's
  one-minute switch (median time past 1810382400, 2027-05-15) has none, so
  a version 1 token share built after it is refused.
