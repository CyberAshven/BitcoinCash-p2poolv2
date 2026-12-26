# SAFA AuxPoW covenant (merge-mining common format v2)

This is a merge-mined variant of [2qx's SAFA draft](https://bitcoincashresearch.org/t/safas-a-sha256-asic-minable-automated-token-market/2123):
a token whose threads are mined by any SHA-256 work that meets the token's
target, proved with the merge-mining common format v2 that BCH P2Pool and
Pickaxe agreed (Pickaxe PR #70, `docs/merge-mining.md`, and
[`docs/bch-auxpow.md`](../docs/bch-auxpow.md)). It is a reference
covenant, not the author's token; tSAFA was deployed on chipnet below with
an earlier covenant, from before chipnet's one-minute blocks. A focused
independent review found the ASERT-band and thread-count issues fixed
below; a complete independent review remains open.

Unlike the draft, the vaults hold no market. A vault's tokens leave only
as claim rewards, on a halving schedule; with Bitcoin's constants that is
50 tokens a claim, halved after every 52,500 claims of a thread (210,000
across four threads). The halvings are counted by the tokens claimed, so a
thread nobody mines keeps its reward. A vault's satoshis pay its claims'
fees and the dust of their token outputs, and anyone can add more with a
[top-up](#top-ups); no other spend takes satoshis out of a vault. The
2026-10-29 chipnet deployment kept the draft's market.

The crate compiles the covenant and runs it in the Bitcoin Cash 2026 VM of
[libauth-rs](https://github.com/mainnet-pat/libauth-rs), a Rust port of
`@bitauth/libauth` 3.1.0-next.8, pinned to commit `be3ed16396c9`. It
replaced the Node tool `tools/safa-auxpow` on 2026-10-29, after both printed
the same bytes for every command over the fixtures
([`docs/tooling.md`](../docs/tooling.md)).

```sh
cargo nextest run -p p2poolv2_safa
cargo safa params deployment.json
```

| File | What it is |
|---|---|
| `safa.cash` | The covenant in CashASM, with per-deployment placeholders |
| `src/covenant.rs` | Network parameters and pinned block-interval switch; compiles a deployment and finds its fee constant K |
| `src/targets.rs` | Token targets, BCHN's compact nBits and aserti3-2d with CHIP-2025-03's ticks, the bands and the DAA |
| `src/codec.rs` | Thread state, leaves, slots, trees, output 0, splits and `AuxProof` v2 |
| `src/transaction.rs` | Leaves, claims and the genesis as transactions, and the VM check |
| `src/cli.rs`, `src/main.rs` | The `safa` command line; it never signs |
| `src/claimer/` | Operator-side chain following, win journal and verified claim broadcasts |
| `tests/` | The tests, all in libauth-rs's standard BCH 2026 VM |
| `test_data/` | The tSAFA fixtures, the recorded command cases, and the record and live wins of the 2026-10-29 chipnet deployment |

## Threads and their state

A deployment has 2 to 63 `threads` vaults. Compilation and the genesis
command reject 1, and 64 or more. A thread takes at most one claim per
block; with SplitCap-ASERT's 6-hour half-life (below), a claim one
ten-minute block after the last hardens the target by about 5.6% (with 4
threads, `ideal = 2,400` ticks) and a claim one one-minute block after it
by about 7.2%. Each vault is
a P2SH32 output of the covenant holding fungible tokens, satoshis, and one
mutable NFT of the token category whose 16-byte commitment is the thread's
state:

```text
off len field
0   4   thread         u32 LE, fixed at genesis
4   4   state_height   u32 LE, the coinbase height of the last claim
8   4   target_bits    u32 LE, the token's canonical compact target
12  4   switch_height  u32 LE, 0 while unpinned (600 ticks/block) or last 600-tick block
```

Every spend returns the vault to the output with its own index: the same
locking bytecode, category and mutable capability, and a 16-byte state.
No minting NFT exists, so no thread can be added after genesis.

## Proposal: on-chain switch proof (Option 2)

This draft branch extends the 12-byte, 1,394-byte covenant with a permissionless one-time `activate_switch` spend (Function 25) that pins `switch_height` on chain once median time past crosses `T + 14,400`.

### Risk: any unactivated mainnet thread can be frozen and taken over

Every unactivated mainnet thread is exposed, not only dormant ones. A forged pin at `S_forged = S_true + D` above the true switch block `S_true` always satisfies `S_forged >= state_height`, even for a thread claimed one block before the switch. It adds `540 * D` ticks, shifting the expected target harder than real Bitcoin Cash blocks. Mainnet's easy edge is `x1.05`, so real blocks are refused forever from `D = 23` onward (`2^(540 * 23 / 172,800) = 1.0511 > 1.05`; `D = 22` gives `1.0488 <= 1.05`; at `D = 40`, even a block 2 hours ahead of its parent fails).

Dormant threads are also exposed to forged pins below `S_true`, where mainnet's `/2` hard edge rejects real blocks from `D = -321` at zero header-vs-parent skew (`2.0043 > 2.0`; `D = -320` gives `2.0000 <= 2.0`) and from `D = -320` at on-schedule `+60 s` skew (`2.0005 > 2.0`; `D = -319` gives `1.9962 <= 2.0`).

Who can do it and for how much: any SHA-256 miner or hashrate renter. With 6 timestamps at `T - 1` and 6 at `T + 86,400` and targets at the `x1.05` easy edge of the pre-switch band, targets depend only on height and timestamp, and `H_0.prevBlockHash` and every `merkleRoot` are unconstrained. The attacker can mine the 960-byte proof weeks ahead and reuse the same 960 bytes on every thread, even in one transaction. Both honest and forged activations become final at the same moment (`CLTV(T + 14,400)`), turning each vault into a race.

| Forged `S_forged - S_true` (`D`) | Effect on real BCH merge-miners | Forging cost (real BCH blocks of work) | Notes |
| --- | --- | --- | --- |
| `+22` | Still accepted (`1.0488 <= 1.05`) | `10.14` | Inside easy edge |
| `+23` | Refused at on-schedule spacing (`1.0511 > 1.05`) | `10.16` | About `31.8 BCH` at `3.125 BCH`/block; slow block `>= 257 s` can slip in |
| `+40` | Refused even at 2-hour future timestamp limit | `10.59` | Standalone claims wait `36` lock units (`360` one-minute blocks = `6 h`) |
| `+100` | Refused permanently | `12.23` | Pre-minable; same 960 B hits all threads |
| `+300` | Refused permanently | `19.79` | Pre-minable; same 960 B hits all threads |
| `-321` | Refused permanently (`/2` hard edge) | `4.44` | Dormant thread (`state_height <= S_true - 321`); cost halves every 288 blocks |
| `-1,440` | Refused permanently | `0.30` | Dormant 10 days below `S_true` |
| `-2,880` | Refused permanently | `0.0094` | Dormant 20 days below `S_true` |
| `-5,205` to `-5,700` (`min_switch_height = 998,000`) | Refused permanently | `0.000035` to `0.000011` | Projected `S_true` from block `974,000` is `1,003,534` (`D = -5,534`, `0.000016` blocks); within reach of one small home miner |

What the attacker gains: this is not only damage. Honest BCH merge-miners are shut out permanently because real BCH headers carry `nBits` outside the shifted band. On claims, `safa.cash` checks `HASH256(header) <= expand(leaf_bits)` (Function 13) and checks only that the 4-byte `header.nBits` field sits in Function 7's band; it never checks `HASH256(header) <= SetCompact(header.nBits)`. After pinning a wrong `switch_height`, the attacker mines standalone SAFA-only headers with `header.nBits` set to the contract's expected target and grinds only to `T_claim`, taking the remaining emission alone as SplitCap-ASERT eases (unless another miner also runs a standalone forged-`nBits` SAFA miner). At `D = +40`, `CLTV` adds `36` lock units (`360` one-minute blocks, 6 hours behind tip); at `D <= -321`, `CLTV` falls below the real tip so claims pass immediately.

### Ways out and their price

1. Deploy mainnet after May 2027 with the known switch block height compiled in (as in PR #365 / Option 1): waits until after 2027-05-15 (or redeploys cleanly after), with zero activation attack surface, 12-byte state, 1,392-byte mainnet redeem script, and 7,142-byte max coinbase.
2. Require a longer header proof in `activate_switch` (for example 50 to 100 consecutive headers): adds 80 bytes and about 43,000 op-cost per header (100 headers plus redeem script is about 9,680 bytes, near the 10,000-byte relay limit), scaling active-thread forging cost about 8x (`D = +40` from about 10.6 to about 85 real blocks), while dormant threads near `min_switch_height` remain cheap because exponential halving every 288 blocks outweighs linear header count, and pre-mining plus racing at `CLTV` remain.
3. Add a challenge window where a proof with strictly more cumulative work replaces a provisional switch: widens state commitment (about 24 to 32+ bytes) and script (about 250 to 400 bytes), delays post-switch claims across the full challenge window, requires active watchers, and still needs a longer header chain or normalized work rule because 12 headers at the hard `/2` edge can carry more raw work than 12 honest on-schedule headers.

### What the contract can and cannot see

The covenant verifies twelve consecutive 80-byte headers `H_0..H_11` for heights `S - 11..=S` linked by `prevBlockHash`, full proof of work (`HASH256(H_i) <= SetCompact(H_i.nBits)`), the pre-switch ASERT band on every header (`F7(..., 0)`), a future timestamp cap (`H_i.time <= T + 86,400` for every header), and the exact median-time-past crossing without sorting: `MTP(S - 1) < T <= MTP(S)` holds if and only if `H_0.time < T`, `H_11.time >= T`, and exactly 5 of `H_1..H_10` have `time >= T`. It also enforces `S >= MIN_SWITCH_HEIGHT` (`998,000` on mainnet), `S < 500,000,000`, `S >= state_height`, one-time transition `0 -> S`, unchanged `thread`, `state_height`, `target_bits`, token amount, `output_value >= input_value` (caller pays the activation fee externally, so even a dry vault can activate), and time-domain `CLTV(T + 14,400)`.

The covenant cannot verify chain ancestry from `H_0` back to genesis, nor can it distinguish Bitcoin Cash from another SHA-256 chain that shares the same ASERT anchor, such as eCash (`XEC`), which shares the November 15, 2020 ASERT anchor (`661,647`) roughly 1,900 blocks behind BCH.

### Exact cost delta versus the 1,394-byte covenant

| Metric | 12-byte PR 1 covenant | Option 2 draft | Delta |
| --- | --- | --- | --- |
| Chipnet redeem script | 1,394 B | 1,679 B | +285 B |
| Chipnet `fee_k` | 1,975 | 2,264 | +289 B |
| Mainnet redeem script | 1,392 B (estimate; 2 B smaller than chipnet) | 1,677 B | +285 B |
| Mainnet `fee_k` | 1,973 | 2,262 | +289 B |
| NFT state commitment | 12 B | 16 B | +4 B |
| Max coinbase in 10,000 B unlock (`h=16, d=25`) | 7,142 B | 6,857 B | -285 B |
| Claim `empty_branches` unlock / op-cost / hash-iters | 1,626 B / 137,080 / 40 | 1,911 B / 153,659 / 45 | +285 B / +16,579 / +5 |
| Claim `deepest` unlock / op-cost / hash-iters | 3,008 B / 276,521 / 155 | 3,293 B / 293,101 / 160 | +285 B / +16,580 / +5 |
| Claim `full_unlock` op-cost / hash-iters | 388,347 / 264 | 400,453 / 265 | +12,106 / +1 |
| One-time `activate_switch` tx (test parameters, caller-funded) | none | 2,887 B (2,655 B unlock, 523,209 / 2,156,800 op-cost = 24.3%, 64 / 1,348 hash-iters = 4.7%) | new one-time tx |

The one-time `activate_switch` transaction size and VM costs above were measured under regtest test parameters (`pow_limit_override = Some(max_token_target())`, nearby anchor `332,430`), whose redeem script is 1,689 bytes (10 bytes larger than production chipnet's 1,679 bytes and 12 bytes larger than production mainnet's 1,677 bytes).

Pickaxe and external claimers must widen the commitment parser from 12 to 16 bytes, read `switch_height` from bytes `12..16` for tick and lock calculations, and update to the new `safa.cash` `lock_hash`.

### Claims at block `S - 1`, block `S`, and block `S + 1`

- Block `S - 1` (last block before the switch): identical ticks, lock height, and ASERT band whether `switch_height` is `0` or `S`. Claims pass before and after activation.
- Block `S` (the switch block itself): identical ticks, lock height, and ASERT band whether `switch_height` is `0` or `S`. A claim mined on block `S` during the wait until `MTP` passes `T + 14,400` sets `state_height = S` and does not block activation because `activate_switch` requires `S >= state_height`, not `S > state_height`.
- Block `S + 1` (first one-minute block): fails before activation under the narrow mainnet `/2..x1.05` band (the 10x easier one-minute target is outside the ten-minute band) and uses ten-minute ticks for CLTV and easing. Once `activate_switch` confirms after `MTP` passes `T + 14,400` (`CLTV(T + 14,400)` satisfied), `switch_height` becomes `S` permanently and claims on `S + 1` and later blocks pass.

## The claim

A claim spends exactly one input, the vault, with four unlocking pushes
before the redeem script: the split preimage (69 bytes, or empty for none),
`payout_hash` (32 bytes), `leaf_bits` (4-byte canonical compact target
committed in the leaf), and the proof (canonical `AuxProof` v2:
`"CTMP" 02 | header | h | salt | aux_branch | cb_head | cb_tail | d |
cb_branch`, `h ≤ 16`, `d ≤ 25`, nothing trailing). The covenant:

1. reads the BIP34 height `H` from the fixed-shape coinbase head (a minimal,
   positive push of 1 to 5 bytes), requires `H < 500,000,000` and runs
   `<L> OP_CHECKLOCKTIMEVERIFY` with `L` the lock height of block `H`, so
   the coinbase cannot claim a height the chain has not reached. A Bitcoin
   Cash lock height counts units of 600 ticks (CHIP-2025-03): a transaction
   locked to `L` is final in the first block whose ticks pass `600 × L`.
   `L` is block `H`'s ticks in those units, rounded up, by the pinned
   switch: `H` itself up to the switch block, and one more unit for every
   ten one-minute blocks after it. A claim is therefore never final in its
   coinbase's own block or before it, and is final at most ten one-minute
   blocks after it. It requires `state_height < H`, so a height is never
   reused;
2. adjusts the state's target using **SplitCap-ASERT** (Functions 23 and 24,
   reusing Function 6's fixed-point cubic `2^x`,
   [DAA analysis](../docs/difficulty_adjustment/safa-daa-analysis.md)): with
   `dt` the ticks from block `state_height` to block `H` by the pinned
   switch, `ideal = threads × 600` ticks and `half_life = 21,600` ticks
   (6 hours), `T_claim` scales the expanded state target by
   `2^((dt − ideal) / half_life)` (uncapped `dt`), while `T_next` caps `dt`
   at `86,400` ticks (1 day). Both clamp to `[1, 0x7fffff << 232]` and
   round down to canonical token bits (`3 ≤ exp ≤ 32`,
   `0 < mantissa < 0x800000`). When `dt ≤ 86,400`, `T_claim == T_next` and
   Function 24 runs once. It verifies `leaf_bits` is 4 canonical bytes
   with `expand(leaf_bits) ≤ expand(T_claim)`;
3. rebuilds the 169-byte leaf from introspection: the category (wire
   order), `HASH256` of the vault's locking bytecode, `HASH256` of its
   current commitment, `payout_hash`, `leaf_bits` and `ext`
   (zero, or `SHA256` of the revealed split preimage, checked canonical);
4. finds the slot `u32le(SHA256(02 ‖ salt ‖ category)[0..4]) mod 2^h`,
   folds the aux branch with `SHA256(01 ‖ left ‖ right)`, rebuilds the
   53-byte output 0 `OP_RETURN "CTMM" 02 root h salt`, hashes
   `cb_head ‖ output 0 ‖ cb_tail` (a tail of at least 4 bytes), folds the
   coinbase branch at index 0 to the header's merkle root, and requires
   `HASH256(header)`, read as an unsigned number, to be at most
   `expand(leaf_bits)`. The header's own nBits never set the token's target;
5. checks the header's nBits against BCH's aserti3-2d at `H`, as BCHN's
   `CalculateASERT` computes it with CHIP-2025-03's ticks (a truncating
   division for the exponent, a flooring shift for its integer part, BCHN's
   cubic, the ratio of the anchor block's 600-tick interval to the header's,
   then the clamps), the header's time standing in for its parent's:
   - the parent's ticks and the header's interval come from the network's
     switch to shorter blocks, pinned to the block it follows as P2Pool's
     header gate pins it (`TickSchedule` in `p2poolv2_lib`): a block has 600
     ticks up to the switch block and the switch's interval after it, and a
     header is one of the shorter blocks once its parent is the switch block
     or a later one. Chipnet: after block 332,450, 60 ticks, so a one-minute
     header's target is ten times easier. Mainnet switches at median time
     past 1,810,382,400 (2027-05-15); its block is not known, so none is
     pinned and every block counts 600 ticks
     ([one-minute blocks](#one-minute-blocks-chip-2025-03) below);
   - mainnet: `computed / 2 ≤ target ≤ computed × 1.05`;
   - chipnet: `computed / 8 ≤ target ≤ computed × 8`, or nBits exactly
     the proof-of-work limit's `0x1d00ffff`;
   - anchors and half-lives from BCHN's chain parameters: mainnet 661,647 /
     `0x1804dafe` / 1,605,447,844 / 172,800 s; chipnet 16,844 / `0x1d00ffff`
     / 1,605,451,779 / 3,600 s. Chipnet needs the wider easy side because
     the header's timestamp may precede its parent's by hours; two hours
     span two chipnet half-lives. Mainnet keeps its original band.
     The 4-week DAA-change fallback is removed (see
     [Design decisions](#design-decisions-policy-vs-consensus));
6. writes the next state: the same thread, `H` and `T_next` (never
   `leaf_bits`);
7. pays the reward of the vault's era (Function 18): with `supply` and
   `first_reward` the deployment's constants, a vault holding `T` tokens
   with `supply >> (n + 1) < T ≤ supply >> n` is in era `n` and pays
   `R = first_reward >> n`; the vault keeps the rest. When `R` reaches 0
   the thread's emission is over and every claim is refused. The eras are
   counted by the tokens the claims took, not by blocks or time: a thread
   that nobody claims stays in its era. The split follows
   `docs/merge-mining.md`: `d = ⌊R × d_bps / 10000⌋`,
   `f = ⌊(R − d) × f_bps / 10000⌋`, and the miner takes `R − d − f`. A
   share of 0 has no output;
8. requires exactly the outputs vault, miner, donation and fee, each of the
   last three only when above 0, each with `0` to `800` satoshis of fungible
   tokens of the vault's category (no NFT, amount at least 1) to a script
   of at most 35 bytes (P2PKH, P2SH20 or P2SH32, as K assumes) whose
   `HASH256` is `payout_hash`, `d_hash` or `f_hash`; the covenant sums the
   exact satoshis paid across those outputs and subtracts them from the
   vault's cash (current builders default to 800 satoshis per share output);
9. pays the claim's fee from the vault's own cash: `0` to `3S` satoshis
   (there is no other input), with no hardcoded satoshi floor on the
   surviving vault (current builders default to `1..=3` sat/byte and keep
   at least 800 satoshis in the vault for 2026 relay policy). `S = K + |proof|`,
   with `K = 585 + redeem script length` (`CLAIM_FIXED_BYTES = 582` plus the
   3-byte push prefix; the retired market covenant used `577`): the most
   bytes the claim has besides the proof (version, input, outpoint, a
   3-byte unlocking length, sequence, output count, the 104-byte vault
   output, three 87-byte token outputs to scripts of at most 35 bytes, lock
   time, the split, payout, 4-byte `leaf_bits` and proof push overheads,
   the redeem script and its push) plus the 53-byte commitment output the
   proof leaves out, as agreed. The claim's real size is always below `S`,
   so 1 sat/byte relays.

Work jobs and donation work carry `ext = 0`: their leaves pay one script
(the donation's or the operator's) as the miner, with no split.

## Top-ups

A spend that leaves the state and the vault's tokens unchanged, and strictly
increases the vault's satoshis (`OP_OUTPUTVALUE > OP_UTXOVALUE`, at least 1
whole satoshi, `TOP_UP_MIN_SATS`), is a top-up. It is how a vault gets the
satoshis its claims pay as fees: the deployer seeds each vault at genesis,
and the pool, its miners or the token's holders top it up. Any other inputs
and outputs are free. A top-up replaces the vault's outpoint but not its
state, so a proof mined for that state still claims afterwards. Every
top-up must push the full ~1,679-byte redeem script (~1,935-byte
transaction), so the live relay fee on that transaction scales spam cost
with the network's minimum relay fee and fractional satoshis.

The draft's market is gone: there is no spend that takes satoshis out of a
vault for tokens, so a vault never holds more than its seed and top-ups
less what its claims have paid, and a bug in a trade rule cannot drain
it.

**Cost.** At 1 sat/byte a claim with a 3,000-byte coinbase pays about
5,000 satoshis of fee (`S`, with the redeem script below), and each of its
one to three token outputs carries 800 satoshis of dust: 5,800 to 7,400
satoshis out of the vault. At one claim every ten minutes across the
threads, which is what the DAA aims at, that is 3.0 to 3.9 BCH a year
from seeds and top-ups, and 12 to 16 BCH for the 210,000 claims of the
first era.

## Design decisions (policy vs consensus)

- **Vault-funded single-input claims.** `OP_TXINPUTCOUNT == 1` stays: the
  vault pays its own claim fees and output dust from its seed and top-ups;
  miners do not fund claim inputs.
- **No hardcoded 2026 relay floors.** The covenant keeps upper drain caps
  (`0 <= fee <= 3S`, `0 <= share_sats <= 800`) and drops the 2026 policy
  minimums (fee floor `S`, exact `800` per share output, `800`-satoshi
  vault floor, and the arbitrary `8,000`-satoshi top-up minimum). Today's
  BCHN mempool enforces `minrelaytxfee` (1,000 sat/kB) and dust limits
  (645 to 756 satoshis); future lower-fee clients and fractional satoshis
  work without a covenant upgrade. Under TXv5
  (`https://github.com/bitjson/bch-txv5`), `OP_UTXOVALUE` and
  `OP_OUTPUTVALUE` return truncated whole satoshis (while
  `OP_UTXOVALUEPRECISE` and `OP_OUTPUTVALUEPRECISE` expose exact units).
  Strict `OP_GREATERTHAN` on top-ups keeps a top-up gaining at least 1
  whole satoshi under truncation, and the `3S` claim cap holds to within
  a few satoshis. Current builders keep 2026 relay defaults (`fee_rate`
  1 to 3, `output_sats = 800`, `min_vault_sats = 800`).
- **No 4-week DAA fallback or `ref_bits`.** Real headers stay inside
  Function 7's band under `aserti3-2d` even after outages or hashrate
  crashes. After a block-interval speedup the fallback's +10% easy side
  rejects real headers anyway; if BCH ever replaces ASERT outright, a
  4-week wait throttles emission to roughly one claim per thread every four
  weeks (~4,000 years per era), while a shorter wait lets `>> 4` (16x
  harder per claim) reach BTC difficulty in about two claims. Dropping it
  and `ref_bits` in the 12-byte PR 1 design shrank the state from 16 to 12 bytes and trimmed the script
  by 65 bytes (Option 2 widens it back to 16 bytes to carry `switch_height`).
- **CHIP-2025-03 ticks.** Lock heights, target intervals, and DAA deltas
  count ticks via the pinned switch block (600 ticks/block before, 60 after),
  matching CHIP-2025-03's 600-tick height-lock units.

## Measured size and cost

Measured by `tests/claims.rs` in the standard VM (chipnet, 4 threads), and
the tests pin them. The first four claims use the tests' small emission
(420,000,000,000 tokens a thread, a first reward of 1,000,000) in its
first era; the last three use Bitcoin's (below):

| Claim | Unlocking bytes | Op-cost / limit | Hash iterations / limit |
|---|---|---|---|
| `h` 0, `d` 0, no split | 1,911 | 153,659 / 1,561,600 | 45 / 976 |
| `h` 1, `d` 1, split | 2,045 | 168,632 / 1,668,800 | 58 / 1,043 |
| `h` 16, `d` 25, split | 3,293 | 293,101 / 2,667,200 | 160 / 1,667 |
| `h` 16, `d` 25, split, 10,000-byte unlock | 10,000 | 400,453 / 8,032,800 | 265 / 5,020 |
| Bitcoin's emission, first era, `h` 1, `d` 0 | 1,947 | 154,531 / 1,590,400 | 47 / 994 |
| Bitcoin's emission, last era, `h` 1, `d` 0 | 1,947 | 225,695 / 1,590,400 | 47 / 994 |
| Bitcoin's emission, last era, `h` 0, `d` 0 | 1,915 | 224,873 / 1,564,800 | 45 / 978 |

Function 18 halves once for each era, so a claim in the last era, 32
halvings in, costs about 71,164 more than one in the first. On this Option 2
branch, the redeem script is 1,679 bytes on chipnet (K 2,264) and 1,677 bytes
on mainnet (K 2,262) with 4 threads and Bitcoin's emission. The largest
coinbase a claim can carry is the 10,000-byte unlocking limit less the
redeem script, the other pushes and the proof's other parts: 6,857 bytes at
the deepest branches (`h` 16, `d` 25), measured. P2Pool's token shares keep
the coinbase within 3,072 bytes.

Dropping the 4-week fallback, `ref_bits`, and hardcoded 2026 policy floors
saves 65 bytes versus the prior SplitCap-ASERT build (1,459 bytes, K 2,044)
and makes the script 18 bytes smaller than the no-market linear covenant
(1,412 bytes, K 1,992), while reusing Function 23's fixed-point cubic
`2^x`.

## What the tests check

- **Golden vectors** (`tests/vectors.rs`), the ones `p2poolv2_lib` checks
  (Pickaxe PR #70; a test pins them to its test sources): leaf A and B, the
  two-token root `5b61ecfe…1c38d0`, output 0 and the empty commitment, the
  224-byte proof (its BIP34 height 325,909, its coinbase txid, and that it
  verifies for token A and for no other state hash), the split preimage,
  `ext` and leaf `c4027136…033e41`, every split share in the table and
  the 1,000,000-reward claim (980,100 / 10,000 / 9,900). Each runs in the
  covenant's own VM functions.
- **Emission** (`tests/vectors.rs`): Function 18 in the VM against the
  Rust model one token either side of every era line, for Bitcoin's
  emission, the tests' and a one-token reward; each era halves the reward;
  era 0 of Bitcoin's emission takes 52,500 claims a thread; a first reward
  above half the supply is refused.
- **ASERT** (`tests/asert.rs`): all 14,000 aserti3-2d specification vectors
  (BCHN's QA runs vendored in `p2poolv2_lib`), the 9 mainnet and 9 chipnet
  real header pairs, chipnet block 329,001's nBits with a timestamp two
  hours before its parent, the exact x8 and x8 + 1 boundaries, unchanged
  mainnet edges, invalid nBits, heights below the anchor, Bitcoin nBits
  and legacy fallback-band Rust checks (kept for the retired 2026-10-29
  market covenant). For one-minute blocks: CHIP-2025-03's 45 ASERT
  vectors and 10 end-to-end rows (vendored in `p2poolv2_lib`), the real
  chipnet blocks 332,439 to 332,460 around the activation (each passes the
  band at its own time and carries the nBits Function 6 computes from its
  parent), the band's edges on a one-minute block, a mainnet covenant with
  a switch pinned, and the covenant deployed on 2026-10-29 run on the same
  blocks: it refuses every one after 332,451 that is not a
  minimum-difficulty block.
- **Against P2Pool's header gate** (`p2poolv2_lib`,
  `shares/bch_asert/tests.rs`): the compiled Function 7 in the VM, the Rust
  model and `BchAsert::check_header_bits` without a known parent give one
  verdict around both edges of both networks' bands, on those 22 chipnet
  blocks dated from two hours before to two hours after their own time, and
  on a mainnet with a switch pinned in both; and the covenant's parameters
  are the gate's, pinned switch included. The covenant's lock heights, run
  in the VM, are checked against the schedule's own rule for when a lock
  height is final.
- **Claims and attacks** (`tests/claims.rs`): whole claims with and without
  a split, a whole donation, a dropped donation, the deepest proof and a
  10,000-byte unlock, on chipnet and mainnet. Refused: redirected payouts
  (with or without a matching `payout_hash`), extra tokens, satoshis,
  outputs or inputs, a changed vault, another thread or category, every
  kind of wrong split, a hidden or rewritten split, Bitcoin nBits, a reused
  or older height, a replayed proof, lock times below `H` or in the time
  domain, a time-domain coinbase height, a negative fee or fee above `3S`,
  a share output above 800 satoshis, a 36-byte payout script, a wrong
  next state, a wrong-width state, an easier target in the leaf, out-of-band
  headers after 4,032 and 40,320 blocks (fallback dropped), a claim paying
  the previous era's reward and any claim after the last halving; and the
  VM cost above. Under non-standard consensus checks, 0-satoshi fee,
  0-satoshi share outputs, 0-satoshi surviving vault, and mixed (0, 800,
  1) share outputs pass, while the default builder still keeps 800
  satoshis per output and in the vault and BCH 2026 relay policy rejects
  dust. A top-up of 1 satoshi passes and the state's proof still claims
  after it; 0 satoshis, a top-up that takes satoshis or tokens, adds
  tokens or moves the vault are refused. Whole claims
  on chipnet's blocks 332,450, 332,452 and 332,460 pass; the covenant
  deployed on 2026-10-29 takes the first and refuses the other two. A
  claim on block 332,460 locks to 332,451, passes with a later lock and is
  refused one unit early; block 332,461 needs 332,452. After the switch the
  target eases by ticks: one, ten and forty one-minute blocks after the
  state, across the switch, at the 86,400-tick next-state cap and far past it,
  and a leaf eased by blocks instead is refused.
- **Lock heights** (`tests/lock.rs`): Function 21 and the Rust model on
  heights around chipnet's switch and far past it: the block's ticks in
  600-tick units, rounded up; final after the coinbase's block and within
  ten blocks of it, with every wait from one to ten occurring; the block
  height itself on mainnet; what locking to the block height cost (the
  table below); and the highest coinbase height the claimer may try at a
  tip.
- **Command line** (`tests/cli.rs`, `tests/fixture.rs`): every command,
  the recorded cases (`test_data/parity/cases.json`), thread-count refusals
  and byte-for-byte fixture reproduction. The cases were what the Node tool
  printed; they carry the covenant's bytes, so the Rust CLI regenerated
  them when the covenant began to count ticks, as their notes say, and they
  now hold the tool to its own recorded output
  ([fixtures](#fixtures-and-the-covenants-bytes)). The printed claim and both four-thread and 63-thread
  genesis transactions are decoded and checked in the standard VM. Genesis
  uses an `OP_1` funding-script stand-in for the owner's signed input.
- **Against P2Pool's Rust side**, checked once by hand on 2026-10-24: for a
  claim the covenant accepts (chipnet, three tokens, a split),
  `p2poolv2_cli bch-auxpow verify --network chipnet` accepts its proof with
  the `token` JSON `leaf` prints and refuses it with another state hash,
  and `p2poolv2_cli bch-auxpow build` gives the same root, `h` and salt.

## Command line

Every command reads JSON files of at most 1 MiB and prints JSON. Amounts
are whole numbers (strings for large values), scripts and hashes are hex,
txids and the category are in display order, and bits are eight hex digits.
`cargo safa` runs the `safa` binary.

```sh
cargo safa params  deployment.json            # the covenant, K and the vault address
cargo safa leaf    deployment.json job.json   # a miner's leaf at one height (also: work)
cargo safa claim   deployment.json claim.json # a verified, complete claim transaction
cargo safa unlock  deployment.json claim.json # only that claim's unlocking bytecode
cargo safa verify  deployment.json claim.json # checks that claim in the VM
cargo safa genesis genesis.json               # an unsigned chipnet genesis
cargo safa claimer claimer.json               # follow a vault and claim pool wins
```

`deployment.json` is what `genesis` prints as `deployment`:
`{"network":"chipnet","threads":4,"supply_per_thread":"525000000000000","first_reward":"5000000000","category":"<txid>"}`.
`supply_per_thread` is each vault's tokens at genesis and `first_reward`
the reward of era 0, at most half the supply. A deployment with
`virtual_sats` belongs to the retired market covenant and is refused.

`leaf` takes `{"vault_commitment","height","payout_script","split","leaf_target_bits"}`, where
`split` and `leaf_target_bits` (8 hex digits, at or harder than `T_claim`)
are optional; `split` is `{"donation_bps","donation_script","fee_bps","fee_script"}`.
Its `token` object is the JSON that `p2poolv2_cli bch-auxpow build` and
`verify` read. The target adjusts with height, so a miner asks for the
leaf of the height it mines; `height_delta`, `tick_delta` and
`next_target_bits` report the span and the next-state target.

`claim` takes `{"outpoint":{"txid","vout"},"vault":{"value_sats","token_amount","commitment"},"payout_script","split","leaf_target_bits","proof","fee_rate","fee_sats","output_sats","min_vault_sats","locktime"}`
(`leaf_target_bits` defaults to `T_claim`; `fee_rate` 1 to 3, default 1;
optional `fee_sats`, `output_sats`, and `min_vault_sats` override the 2026
relay defaults for non-standard/future-policy checks; `locktime` defaults
to the coinbase block's lock height, which is the lowest the covenant
takes: the block height while blocks are ten minutes, see
[one-minute blocks](#one-minute-blocks-chip-2025-03)). It refuses a claim
the covenant or BCH 2026 standard relay rules would refuse. The
transaction needs no signature; whoever broadcasts it decides when.

## Claimer

`cargo safa claimer claimer.json` runs separately from P2Pool. It follows
one vault, reads the pool's public wins log, resolves the recipients, and
uses the same claim builder and complete BCH 2026 VM verification as
`safa claim` before sending anything. It needs no signing key. The pool
and its miners can keep running their existing software.

```json
{
  "deployment": "deployment.json",
  "vault": {
    "txid": "<genesis txid>",
    "vout": 3
  },
  "token_file": "merge-tokens.json",
  "wins_log": "merge-tokens.wins.jsonl",
  "payout_scripts": ["76a914c40a24bf5b3cfe561cf36afea1b59fe61383e80688ac"],
  "split_scripts": ["76a914b25a2f0a68073fad864f684bf26e350b4526354b88ac"],
  "p2pool_config": "config.toml",
  "fee_rate": 1,
  "delay_seconds": [10, 120],
  "poll_seconds": 5,
  "journal": "claimer-journal.json"
}
```

The example selects thread 3, genesis output 3. All paths are relative to
`claimer.json`. Configurations and token files are limited to 1 MiB.
`deployment.json` supplies the network, thread count, emission and
category in **display order**, as in the deployment section below. The
pool's token file and wins log use **hashed (wire) order** for categories;
the claimer reverses the deployment category when matching them.

Use exactly one RPC source. `p2pool_config` reads only `[bitcoinrpc]`
`url`, `username` and `password` from the existing P2Pool TOML. Alternatively,
replace it with:

```json
"rpc": {
  "url": "http://127.0.0.1:48332",
  "username": "operator",
  "password_file": "rpc-password.txt"
}
```

The password file contains one line; a trailing newline is allowed.
Passwords are never printed or stored in the journal. RPC URLs cannot
contain embedded credentials. The RPC node's network must match the
deployment. Use a node with historical block data and `txindex` when
starting from an already-spent vault: BCHN's
[`getrawtransaction`](https://docs.bitcoincashnode.org/doc/json-rpc/getrawtransaction/)
needs that index for a historical transaction without its block hash.

`payout_scripts` lists miners' locking bytecodes, matched by `HASH256` against each win's `payout_hash`. `split_scripts` lists both the `donation_address` and the operator `fee_address` locking bytecodes named by the 69-byte split preimage (fetch each with BCHN's `getaddressinfo <address>`, field `scriptPubKey`). A zero-rate split slot needs no script. Unknown recipients are logged and skipped permanently; add all intended scripts before running. Other token categories and malformed lines are ignored, with malformed lines logged.

One P2Pool node's `merge-tokens.json` allows at most one entry per token category, and all threads of a SAFA deployment share one category. A single P2Pool node therefore mines one thread of a deployment at a time. To mine another thread, run a separate P2Pool node and token file or switch the entry's `state_hash` to that thread's commitment hash, with one claimer process and journal per vault.

Each pass checks `gettxout(txid, vout, true)`, including mempool spends.
Every vault must have the deployment's category, a mutable NFT, the exact
covenant locking bytecode and the same thread (the commitment's first
four bytes, little endian). A spent vault is followed through mempool
transactions or blocks since the saved scan height, always to output 0.
This follows Pickaxe's claims and top-ups too; a top-up moves the outpoint
without changing the commitment. An unseen spender is polled
again. The mempool and block scan is practical for chipnet; scanning the
larger mainnet mempool and blocks costs more.

Only proof coinbase heights `H` above the current state height whose
claim is final in the next block are considered, oldest height first: at or
below the chain tip while blocks are ten minutes, and up to nine blocks
below it on one-minute blocks, where a claim's lock height opens one to ten
blocks after its coinbase's block. The leaf binds
`HASH256` of the exact 16-byte commitment. A proof for another state fails
the builder or VM and is journaled as dropped, never retried. Wins made
obsolete by a newer state are dropped too. A win's random delay is chosen
once, measured from its logged Unix time and saved across restarts. An
older valid win keeps its place until its delay expires. Defaults are
10 to 120 seconds, a 5-second poll and 1 sat/byte; fee rates must be 1 to 3.
A vault that temporarily lacks the satoshis for a claim's fee defers its
win until a top-up adds enough; this does not drop a same-state proof. A
win on a thread whose emission is over is dropped.

The claimer saves a prepared transaction before `sendrawtransaction`.
Success immediately moves its vault to the claim's output 0 and atomically
updates only the matching token entry's generic `state_hash` and
`target_bits` (the next height's `T_claim`), without waiting for
confirmation. Legacy entries carrying a `safa` object are refused. Every
externally observed commitment change also updates those fields. Other
tokens and fields are preserved. Writes use a flushed
temporary file in the same directory and atomic replacement, so P2Pool's
mtime reload never reads a partial file. A stable token-file sidecar lock
serializes updates from claimers for different categories. A rejection triggers chain
following on the next pass. An uncertain send is looked up after restart;
any retry is the same locally verified transaction, never another claim
against that pending input.

The atomic journal stores the current vault and commitment, pinned thread,
block scan cursor, wins byte offset, queued wins and delays, claimed and
dropped identities, and pending transaction IDs and raw transactions. It
is bound to the deployment and configured starting vault. One broadcaster
can hold its journal lock at a time. Complete log lines advance the offset;
a shrinking log resets it to zero after rotation, and win identities
prevent duplicate claims. Each pass reads up to 8 MiB, draining an oversized
malformed line to its next newline if needed; the journal has a
64 MiB safety limit. Keep the journal across ordinary restarts. The block
scan anchor only guards the search for a confirmed spender of the vault.
While the vault is unspent, or its spender is in the mempool, a reorg just
moves the anchor to the current tip. When the vault is spent and its
spender is not in the mempool, a changed anchor stops claims until the
operator reviews the reorg and starts a fresh journal from a verified
current vault.

Every event is one JSON line on stdout: vault following, state writes,
skipped/dropped wins, built claims, broadcasts and rejections. Built claim
events include the verified transaction. `--once` makes one pass and sends
at most one claim, useful for scheduled runs. `--dry-run` prints verified
claims without broadcasting or changing the token file or journal; it
still reads the configured node to follow the actual vault. Combine both
flags for an inspection pass.

Mainnet uses the same command and code. Supply a mainnet `deployment.json`
and corresponding vault, token file, recipients, node and fresh journal
in the config; no chipnet deployment or outpoint is built into the claimer.
The unchanged public live-win fixture `test_data/tsafa-live-win.jsonl`
is exercised offline in nextest against the covenant deployed on chipnet on
2026-10-29, read back from its recorded redeem script
([fixtures](#fixtures-and-the-covenants-bytes)).

## One-minute blocks (CHIP-2025-03)

Bitcoin Cash counts block time in ticks: a block's ticks are the sum of the
target intervals of the blocks up to it, 600 a block until a network
switches to shorter blocks. ASERT reads the parent's ticks less the
anchor's and the new block's interval, and makes a one-minute block's
target ten times easier. Chipnet switched after block 332,450 (2026-11-15);
mainnet switches at median time past 1,810,382,400 (2027-05-15 12:00 UTC).

A covenant sees one header, so it cannot work out a median time past. It
is compiled with the switch pinned to its block, the same pin P2Pool's
header gate uses for a share that follows share version 1, and its band
is the gate's, number for number (`p2poolv2_lib` compares them in the VM).
From share version 2 on P2Pool takes the ticks from the known block a token
share builds on instead. Both count the same ticks while the covenant's pin
is the block the network switched after, so a token share P2Pool accepts then
passes the covenant's band. A covenant compiled without the pin refuses such
a share after the switch.

What follows from compiling the pin in:

- **A deployed covenant keeps the pins it was compiled with (12-byte PR 1 design).** A switch
  that happens after a deployment is not in it: from that block its ASERT
  target is ten times too hard, mainnet's band (×1.05 on the easy side)
  refuses every real header, and even the retired covenant's fallback band
  (`ref × 1.1`) did not admit a tenfold easier target either. A covenant
  without `activate_switch` has to be deployed
  after the network's switch block is known and pinned.
- **Mainnet has no pin yet**, here or in P2Pool's gate, because its switch
  block does not exist yet. Under the 12-byte PR 1 design, a mainnet covenant compiled today counts every
  block as ten minutes and stops accepting claims at the switch (whereas this Option 2 draft starts unpinned at `0` and switches via `activate_switch`). `genesis`
  refuses mainnet. Pinning the block takes a new covenant here and the same
  pin in P2Pool, in one change; a test fails if one side pins a switch the
  other does not. In P2Pool the pin changes the verdict only on token shares
  of share version 1, which makes it a share-chain rule change while a chain
  still follows that version.
- **The 2026-10-29 chipnet deployment** has the covenant from before:
  every block ten minutes. It accepts chipnet's real blocks up to 332,451
  and, after that, only minimum-difficulty blocks (nBits `1d00ffff`):

  | Chipnet block | nBits | Its ASERT at the block's own time | | This covenant's | |
  |---|---|---|---|---|---|
  | 332,450 | `1a1a55f5` | `1a1a7bb5` | accepts | `1a1a7bb5` | accepts |
  | 332,451 | `1d00ffff` | `1a185477` | accepts (limit) | `1b00f34c` | accepts |
  | 332,452 | `1b00f080` | `1a15f05a` | refuses | `1b00f370` | accepts |
  | 332,453 | `1b00f0a4` | `1a13b68c` | refuses | `1b00f2b0` | accepts |
  | 332,455 | `1b00f2e0` | `1a0fc310` | refuses | `1b00eee2` | accepts |
  | 332,460 | `1b00ebf4` | `1a095266` | refuses | `1b00ed99` | accepts |

  Its target falls behind by 540 seconds a block, a factor of two every
  6.7 blocks on chipnet's one-hour half-life. `cargo safa` now compiles
  another covenant for the same parameters (another address), so it no
  longer serves those vaults; chipnet needs a new deployment.

**The lock time** counts ticks too. CHIP-2025-03 makes a transaction with
lock height `L` final in the first block whose ticks pass `600 × L`. The
claim used to run `<H> OP_CHECKLOCKTIMEVERIFY` with the coinbase's block
height. After a switch, block heights run ahead of ticks / 600, so such a
claim on a coinbase at height `H` above the switch block `S` is not final
before block `S + 10 × (H − S) + 1`: nine more blocks of waiting for every
block past the switch, without bound. The claim now locks to block `H`'s
ticks in 600-tick units, rounded up (Function 21), from the same pin:

| Coinbase at chipnet block | Locked to its height: lock, first block it is final in | | Locked to its ticks: lock, first block | |
|---|---|---|---|---|
| 332,450 | 332,450 | 332,451 | 332,450 | 332,451 |
| 332,451 | 332,451 | 332,461 | 332,451 | 332,461 |
| 332,452 | 332,452 | 332,471 | 332,451 | 332,461 |
| 332,460 | 332,460 | 332,551 | 332,451 | 332,461 |
| 332,461 | 332,461 | 332,561 | 332,452 | 332,471 |
| 333,800 | 333,800 | 345,951 | 332,585 | 333,801 |
| 340,000 | 340,000 | 407,951 | 333,205 | 340,001 |

Rounding up keeps a claim out of its coinbase's own block and every block
before it; the wait is one to ten one-minute blocks, depending on where the
block falls in its 600-tick unit (rounding down would let a claim in up to
nine blocks before its coinbase's block). The builder sets this lock
height, and the claimer tries a win once that lock is final in the next
block, by the same pin. P2Pool's tests check the covenant's lock heights
against its own rule for when a lock height is final
(`TickSchedule::first_block_after_lock_height`).

**The easing** counts ticks as well. The SAFA draft eased the target by
the blocks since the last claim, capped at 288. Counted in blocks, a
one-minute block would ease the target as much as a ten-minute one, so
claims, and the token's emission, would run ten times faster in wall time.
The easing now counts the ticks from the state's block to the coinbase's,
by the same pin (the 4-week fallback has been removed):

| | Ten-minute blocks | One-minute blocks, counted in blocks (before) | One-minute blocks, counted in ticks (now) |
|---|---|---|---|
| Scale of a claim one block after the last, 4 threads | ×0.944 | ×0.944 | ×0.928 |
| Target holds still at one claim per thread every | 4 blocks, 40 minutes | 4 blocks, 4 minutes | 40 blocks, 40 minutes |
| Next-state cap reached after | 144 blocks, 1 day | 144 blocks, 2.4 hours | 1,440 blocks, 1 day |

While blocks are ten minutes a block is 600 ticks and every target is
the draft's, integer for integer: the regenerated fixtures before
chipnet's switch keep their targets. P2Pool's token jobs ease the leaf
target the same way, counting by the network's pins
(`stratum::work::merge_tokens`).

**The emission** keeps its pace too. Its eras count claims, and the
easing above sets how often a thread is claimed: one claim every ten
minutes across the threads on either block interval, so an era of 52,500
claims a thread lasts about four years at that pace, as Bitcoin Cash's own
halving keeps 210,000 ten-minute blocks' worth of ticks under CHIP-2025-03
(BCHN merge request 2184). A token mined less often halves later, never
sooner.

The current covenant carries chipnet's pin, so a new chipnet deployment
counts ticks from its first claim. A mainnet deployment waits for its
switch block.

A thread still takes one claim per block: a height is never claimed
twice. That rule is what stops a proof being replayed; the rate of claims
is the easing's to set, and it now hardens a claim one minute after the
last more than one ten minutes after it.

## Fixtures and the covenant's bytes

Every change to `safa.cash` or to a network's parameters changes the
redeem script, and with it the address, `lock_hash`, every leaf and every
proof. Three kinds of fixture pin those bytes:

| Fixture | What it is | When the covenant changes |
|---|---|---|
| `tsafa-chipnet-fixture.json`, `tsafa-chipnet-claim.json`, `tsafa-chipnet-claim-result.json`, `parity/cases.json` | Synthetic: a placeholder category, a proof mined in the test at an easy token target, and what the commands print | Regenerated offline: `cargo test -p p2poolv2_safa --test fixture -- --ignored regenerate_recorded_fixtures`, then review the difference |
| `tsafa-chipnet-deployed-2026-10-29.json` | The record of the deployment made on chipnet that day: its parameters and redeem script | Never: it is history. The tests read the deployed covenant back from it |
| `tsafa-live-win.jsonl`, `tsafa-live-win-second.jsonl` | Two wins the live pool mined for that deployment at height 330,015, at the real token difficulty | Cannot be regenerated: they need a pool mining a deployed token |

The tests that replay the live wins (`tests/claimer_win.rs`, the claimer's
runtime tests) check the deployed covenant, not the one `safa.cash`
compiles to now; one test shows the same win cannot claim a vault of the
current covenant. On a new chipnet deployment, record its deployment file
beside the old one and new live wins from its pool, with the constants the
tests keep beside them (category, genesis txid, the claimed vault's state
and the claim's txid), and point those tests at the new record. Until then
no test replays a real win against the current covenant; whole claims on
real chipnet blocks are covered with proofs mined in the tests.

The synthetic fixtures were what the retired Node tool printed, byte for
byte. They now record what the Rust CLI prints; parity with the Node tool
ended with the covenant it compiled.

## Chipnet tSAFA deployment

Deployed on 2026-10-29 with the owner's approval, with the covenant as it
was then, which counts every block as ten minutes
([one-minute blocks](#one-minute-blocks-chip-2025-03)) and keeps the
draft's market. It is retired: the current tools refuse its
`deployment.json`, and only the tests read it back from its record.
`genesis` still refuses mainnet until the covenant has an independent
review, mainnet's switch block is pinned and the owner approves.

| | |
|---|---|
| Genesis txid | `8c5ecd6d4ce039490c233c9399cc1e591720218fd9712dc8c00edc172a06c471` (607 bytes, 609-satoshi fee) |
| Category | `1e642d4ed9a0a44b3153a3f1fda841906eb1c9a2ce9daa2f85641ddd3e8700fe` |
| Vaults | genesis outputs 0 to 3, threads 0 to 3, at `bchtest:rwhk4prfungulj3qwcdfcvf8khjk94nmw9t262mju2gevuae7n0qwnf98a02d` |
| First state | start height 330,001, target bits `1d00ffff`, reference bits `1a457dba` (thread 0's commitment: `0000000011090500ffff001dba7d451a`) |

`deployment.json`:

```json
{"network":"chipnet","threads":4,"virtual_sats":"84000000000","category":"1e642d4ed9a0a44b3153a3f1fda841906eb1c9a2ce9daa2f85641ddd3e8700fe"}
```

Its covenant is recorded in
`test_data/tsafa-chipnet-deployed-2026-10-29.json` (1,364-byte redeem
script, K 1,944). The genesis was built with `cargo safa genesis`, signed by
the owner's chipnet BCHN wallet and accepted by its `testmempoolaccept`
before broadcast. The owner kept PHOTON's emission: each claim pays
1/420,000 of its vault's remaining tokens, and its market priced shares
against 84,000,000,000 virtual satoshis.

The rest of this section prepares the next chipnet deployment, with the
current covenant.

**Parameters.** 4 threads; 525,000,000,000,000 base units per
thread (21,000,000 tSAFA at 8 decimals in all) and a first reward of
5,000,000,000 units (50 tSAFA), Bitcoin's emission
(`Emission::BITCOIN_ON_FOUR_THREADS`): each era is 52,500 claims a thread,
210,000 across the four, and the reward halves 32 times to 1 unit before
the emission ends with at most 61,118 units left in each vault;
2,000,000 satoshis seeded per thread; initial target bits `1d00ffff`
(difficulty 1; SplitCap-ASERT hardens it by about 5.6% per claim on
ten-minute blocks and 7.2% for claims a one-minute block apart).

`test_data/tsafa-chipnet-fixture.json` holds what `cargo safa params`
prints for these parameters, with a placeholder funding outpoint (txid
`11` × 32, output 0, which would be the category), so Pickaxe can check the
redeem script, K, locking bytecode and `lock_hash` before any funding; the
tests check it reproduces byte for byte. The covenant does not depend on
the category, so the real funding txid changes only the leaves.

For these parameters on this Option 2 branch, the covenant has a 1,679-byte
redeem script (K 2,264), `lock_hash` `0d4c682f65c6b9514473fc667c784685c7cc5d60e53977b28162679c521f06e0`
and the address `bchtest:rwxwtftu83jy0v9enu8redv2e6pyyhmzk5ncu3t95ykcs50eev0z2l4f792xm`,
with chipnet's one-minute switch initialized at genesis (`332,450`). On the
12-byte PR 1 branch (`feat/safa-chipnet-mainnet-readiness`), the chipnet
covenant is 1,394 bytes (K 1,975), `lock_hash` `7ed57cc7...8bc1e7`, and
`bchtest:rwapxylmr6gxqh8z65gpysrnrux2g2vr9gdekwg8n23kszf7vpdnxkhv8q40l`. Use the regenerated fixture
before any genesis: a deployed covenant cannot be replaced. Proofs built for another `lock_hash`
must be rebuilt and mined again, because the leaf, root, coinbase and
header commitment all change.

The supplied Pickaxe synthetic claim was rebuilt for this `lock_hash`,
preserving its deployment, outpoint, vault, split, branches and coinbase
head and tail (with the retired trailing `ref_bits` bytes stripped from
its state commitment). Its original proof fails the covenant. The
rebuilt input is [`test_data/tsafa-chipnet-claim.json`](test_data/tsafa-chipnet-claim.json);
[`test_data/tsafa-chipnet-claim-result.json`](test_data/tsafa-chipnet-claim-result.json)
records the original proof and rebuilt leaf, root and transaction. Copy
the fixture's `deployment` object to `deployment.json`, then run:

```sh
cargo safa claim deployment.json p2poolv2_safa/test_data/tsafa-chipnet-claim.json
```

The command verifies the complete transaction in the standard BCH 2026 VM:
txid `ae3a73faf7b18db3de9088ac71b009b58c5239348fe612a4622448390fd3df8c`,
2,429 bytes, a 2,520-satoshi fee within a 2,520-byte size bound, height
329,001 and target `20011f5e` (`next_target_bits` `20011f5e`). Its 5,000,000,000-unit reward pays
4,900,500,000 to the miner, 50,000,000 to the donation and 49,500,000 to
the fee recipient. This is an offline VM check; it was not broadcast or
accepted by BCHN.

**Funds.** One chipnet UTXO that is **output 0** of its transaction, worth
at least 8,001,139 satoshis: 4 × 2,000,000 for the vaults, a 593-satoshi
genesis fee at 1 sat/byte (593 bytes, estimated with the largest P2PKH
signature, a 73-byte ECDSA one, and its key) and 546 satoshis of change.
0.081 tBCH (8,100,000 satoshis) leaves 99,407 in change. Its txid becomes
the token category. Each claim then costs its vault `S` (2,264 plus the
proof, so about 5,000 satoshis for a 3,000-byte coinbase) plus 800
satoshis per token output: about 270 to 345 claims per thread, a week or
so at the DAA's pace, before the seed runs out, estimated, unless someone
[tops the vault up](#top-ups).

**Keys.** Only the owner's own chipnet wallet key for that one UTXO, used
once to sign the genesis input in the owner's BCHN wallet. The covenant has
no key, no admin and no minting baton; after genesis nobody holds any power
over the vaults beyond the covenant's rules.

**Steps for the owner** (BCHN chipnet RPC):

1. Make the output-0 UTXO with a self-send whose change goes second: `createrawtransaction '[]' '{"<own address>":0.081}'`, then `fundrawtransaction <hex> '{"changePosition":1}'` (take its `hex` field), `signrawtransactionwithwallet <hex>` (check `complete` is `true` and take its `hex` field), and `sendrawtransaction <hex>`. Confirm it in a block or mempool, then note the txid, output 0's `scriptPubKey.hex` from `gettxout <txid> 0`, a change address `scriptPubKey` from `getaddressinfo <change address>`, and the current tip height from `getblockcount`.
2. Write `genesis.json`:

   ```json
   {
     "network": "chipnet", "threads": 4,
     "supply_per_thread": "525000000000000", "first_reward": "5000000000",
     "seed_sats": "2000000",
     "start_height": 0, "target_bits": "1d00ffff",
     "funding": { "txid": "<txid>", "vout": 0, "value_sats": "8100000", "script": "<scriptPubKey>" },
     "change_script": "<a P2PKH scriptPubKey of the owner's wallet>",
     "fee_rate": 1
   }
   ```

   with `start_height` the tip height.
3. `cargo safa genesis genesis.json` prints the unsigned genesis, the vault address, each thread's state (`commitment`) and the `signrawtransactionwithwallet` call (with the funding output as `prevtxs`). Check that all four printed chipnet thread states carry `switch_height` `332450` (trailing commitment bytes `a2120500`, never `00000000`; `build_genesis_with_switch` refuses `0` or any other value on chipnet). Review the outputs.
4. Sign with that call, check `complete` is `true`, and extract its `hex` field. Broadcasting it with `sendrawtransaction <hex>` is the owner's decision.
5. Publish the printed `deployment` object. Miners and pools then ask `cargo safa leaf` for each height they mine, and claim with `cargo safa claim`.
6. To merge-mine one thread on P2Pool, save the printed `deployment` object as `deployment.json` and run `cargo safa params deployment.json` to read `lock_hash`. Write `merge-tokens.json` with `{"tokens":[{"category":"<category reversed to wire byte order>","lock_hash":"<lock_hash>","state_hash":"<HASH256 of the chosen thread's commitment>","target_bits":"1d00ffff"}]}`. Do not paste the `token` object from `cargo safa leaf` verbatim into `merge-tokens.json`: `p2poolv2` rejects unknown fields (`unknown field payout_hash, expected one of category, lock_hash, state_hash, target_bits, max_height`).
7. Configure `claimer.json` for that thread (`vault.vout` equal to the thread index, `payout_scripts` and `split_scripts` from `getaddressinfo <address>` field `scriptPubKey`, covering both `donation_address` and `fee_address`). Run `cargo safa claimer --once claimer.json` before starting mining so the claimer updates `target_bits` to `T_claim` for the next block height; `state_written` is emitted only when `state_hash` or `target_bits` actually changes. If constructing a manual top-up with BCHN's `signrawtransactionwithwallet`, include the vault's `tokenData` object in `prevtxs` for input 0.

Operators can use the claimer above for pool wins. A live end-to-end rehearsal of `safa`, `p2poolv2`, `sv2_cpu_miner`, and `safa claimer` has been run on private BCHN MR 2184 regtest (recorded below); a live chipnet deployment and broadcast remain separate operator steps.

## Changes from the v1 variant

The v1 variant (in `tools/safa-auxpow`'s history, up to commit `34deb329`)
verified the whole coinbase with the `fabe6d6d` output and Namecoin slots,
kept an 80-byte baton with a recipient hash, timestamp and nonce, bound the
claim to a Unix-time lock and a CSV block age on a version-2 transaction,
and allowed a sponsor input with a 1,500-satoshi vault contribution. All of
that is gone: the leaf binds the payout and the state, the coinbase height
binds the time, and the vault pays its own fee.

## Open

- Mainnet 2027-05-15 faster-blocks activation is still governed by median time past (`upgrade2027ActivationTime = 1810382400`) in BCHN `master` and Knuth, not a pinned block height. A covenant compiled without that switch block height stops accepting post-switch blocks at that block.
- An independent outside security audit of the covenant has not been performed. A line-by-line review by an AI agent is recorded in [`REVIEW.md`](REVIEW.md).
- Who funds the vaults. Claims pay their fees from the vault, about 3.0 to 3.9 BCH a year across the threads at the DAA pace, so a token lives on its seed and on top-ups; a vault without satoshis for a claim fee waits for a top-up. The seed and the emission constants are a proposal for a test token.
- The residual risks in `docs/merge-mining.md`: any SHA-256 work with a header that passes these format checks can mine a token, and eCash headers share the BCH ASERT anchor, so only the height bound stops them.

## Regtest evidence and reproduction

Run the v2 real-node suite against local Docker images `bchn-test:29.2.0` and `bchn-mr2184-test:local` (every container binds `127.0.0.1` only and is removed on drop):

```sh
cargo nextest run --locked -p p2poolv2_safa --test bchn_regtest --run-ignored only --no-capture
```

All five ignored tests passed on the Option 2 branch on 2026-12-26 in 31.26 s (the first four also ran on the 1,394-byte, `fee_k` 1,975 PR 1 covenant):

- `chipnet_exact_covenant_on_bchn_29_2_0` (1.97 s on `bchn-test:29.2.0` for PR 1; passed on Option 2) and `chipnet_exact_covenant_on_bchn_mr2184` (passed on `bchn-mr2184-test:local` for Option 2): compiled the exact chipnet `safa.cash` (1,394 bytes / `fee_k` 1,975 on PR 1; 1,679 bytes / `fee_k` 2,264 / `lock_hash` `0d4c682f...06e0` on Option 2), deployed and mined genesis, mined real P2Pool-format `CTMM v2` coinbase blocks via `submitblock`, rejected lock height `L - 1`, rejected final sequence with CLTV, rejected wrong-thread spends and altered thread bytes, accepted and mined split claims, rejected top-ups of `+0` sat, `-1` sat, and `-1` token, accepted and mined a `+1` sat top-up followed by a claim using the pre-top-up proof, rejected a dry 1,000-satoshi vault claim (`64: dust`) until a `+20,000` satoshi top-up and then mined the claim, and exercised a halving boundary (`1,000 -> 750 -> 500`, rejecting era-0 reward `250`, accepting era-1 reward `125`).
- `asert_band_and_600_to_60_switch_on_bchn_mr2184` (passed on `bchn-mr2184-test:local` on Option 2 with `-upgrade2027activationtime=1700000000`, `S_reg = 121`, `ticks = 72,600`): verified pre-switch and post-switch ASERT band edges on both sides of the hard and easy limits, refused `powLimit` when `allow_pow_limit = false`, refused the 10x harder pre-switch formula after the switch, rejected a post-switch claim at `h_post + 8` (`64: bad-txns-nonfinal`) and mined it at `h_post + 9` into `h_post + 10` (`h_post = 142`, `ticks = 73,860`, `lock_height = 124`), and rejected a SplitCap-ASERT block-counted target while mining the tick-counted target.
- `activate_switch_on_bchn_mr2184` (passed on `bchn-mr2184-test:local` with `-upgrade2027activationtime=1700000000`, `pow_limit_override = Some(max_token_target())`, `S_reg = 127`): deployed unpinned genesis (`switch_height = 0`), mined a pre-switch claim before `S_reg`, mined a claim on `S_reg` itself (`state_height == S_reg`), rejected a post-switch tick-locked claim before activation (`Locktime requirement not satisfied`), rejected premature `activate_switch` while `MTP <= T + 14,400` (`64: bad-txns-nonfinal`), rejected `locktime = T + 14,399` (`Locktime requirement not satisfied`), rejected future header timestamp (`H_11.time = T + 86,401`, `OP_VERIFY`), rejected bad MTP (`H_11.time = T - 1`, `OP_VERIFY`), broken `prevBlockHash` (`OP_EQUALVERIFY`), and failed PoW (`OP_VERIFY`), accepted and mined `activate_switch` using 12 real unmodified `getblockheader(..., false)` headers after `MTP > T + 14,400` (`6ab232bf...e826b`), rejected repeat `activate_switch` (`OP_EQUALVERIFY`), and mined a post-switch 1-minute claim (`2cf63044...9e6f8`).
- `claimer_mainnet_scale_large_mempool_and_full_blocks` (passed on Option 2 on `bchn-test:29.2.0` with `-blockmaxsize=8000000 -maxmempool=300`, 2,100 standard 70-output background transactions in the mempool and mined into a 4,819,507-byte block with 2,103 transactions): baseline sequential verbose `getrawtransaction(txid, true)` scanned 2,100 mempool transactions in 6,740.4 ms (48,731,490 bytes JSON); the new cold raw-hex bounded-batch scan finished in 1,074.0 ms (4,815,300 bytes raw, 2,100 RPCs); a warm poll with 0 new transactions finished in 7.4 ms (0 `getrawtransaction` calls, 0 `getblock` calls); a chained unconfirmed spend resolved via `getmempoolentry.spentby` in 5.82 ms (1 `getmempoolentry`, 1 `getrawtransaction`, 0 list or block calls); verbose `getblock(hash, 2)` on the 4.82 MB block took 5,557.5 ms (48,789,372 bytes JSON); raw binary `getblock(hash, 0)` followed both vault hops in that block in 706.9 ms (1 `getblock` call, 0 mempool list calls).

Live end-to-end rehearsal on private BCHN MR 2184 regtest (2026-12-26, unmodified `safa`, `p2poolv2`, `p2poolv2_cli`, and `sv2_cpu_miner` binaries built at `4152cb7d`, spare `127.0.0.1` ports only, container and data deleted after the run):

- Setup and negative checks: funding transaction `0d17d15469cf7e99f8157c5b68a0d525a10c6512e2d9984ac81b6c48ac00e78e` (`0.081` at `vout: 0`, tip height `111`); `safa genesis` compiled the 1,394-byte chipnet covenant (`fee_k` 1,975, `lock_hash` `7ed57cc76673c556222810f4d5794d4a835443810aa79e5901f958904b8bc1e7`, `category` wire `8ee700ac486c1bc84a98d9e212650ca125d5a0685b7c15f8997ecf6954d1170d`, `target_bits` `203fffff` for CPU mining); BCHN signed the printed `sign_with` call verbatim (`complete: true`) and mined genesis `150be712ee5f75f8ab774648c30fc307f8eeb5f115041ad450545ca2a041d034` (585 bytes, 4 vaults of `2,000,000` satoshis and `525,000,000,000,000` tokens each). Pasting `safa leaf`'s `token` object verbatim into `merge-tokens.json` caused `p2poolv2` to shut down with `unknown field payout_hash, expected one of category, lock_hash, state_hash, target_bits, max_height`. Pointing `safa claimer --once` with `p2pool_config` directly at raw BCHN regtest parsed `[bitcoinrpc]` cleanly and refused with `RPC network does not match the deployment`.
- Five live scenarios on fresh genesis vaults 2 and 3 (every claim 2,293 bytes, fee 2,384 satoshis, dust 3 x 800 satoshis, recipient outputs `4,900,500,000` miner, `50,000,000` donation, `49,500,000` fee verified by `gettxout`):
  - First win on thread 2: `9d566f3ed130a9dc3f66827bb01d492b01428b997564e764556ba6050db9f868` (height 157, vault `524,995,000,000,000` tokens, `1,995,216` satoshis).
  - Second win on thread 2 after automatic `p2poolv2` mtime reload of `merge-tokens.json`: `c424c50be88e77582dca4f857a38837560320f1afde4a298ee5e58908bdb2035` (height 159, `524,990,000,000,000` tokens, `1,990,432` satoshis).
  - Live `+10,000`-satoshi top-up on thread 2 (`22ec43736de8b17712886a43edcb0939e1b10b469b744920df32d2104f686511`, 1,725 bytes, vault `2,000,432` satoshis, unchanged commitment) followed by `vault_followed` and third win spending that outpoint: `2f9d01ff9a9311ec47b632eb7528236db29d0f4ad992741c9a388c9f933af549` (height 162, `524,985,000,000,000` tokens, `1,995,648` satoshis).
  - Claimer restart mid-delay (`delay_seconds: [15, 15]`, win `1de6dc4a84faeace...` saved in journal with `pending: 0` and future ready timestamp before `SIGTERM`, restarted process broadcast once with no duplicate): `8dcba96c77299bd8e60cf2c6f4e1d90c0f269a80faac585690f8168699b1a067` (height 164, `524,980,000,000,000` tokens, `1,990,864` satoshis).
  - Separate thread-3 claimer (`vout: 3`) after switching `merge-tokens.json` to thread 3: dropped 4 earlier thread-2 wins from the shared wins log via VM checks, then claimed `fdc3f0139242e5d8f376cdf4f666bdf60011490019439dee3b861ec1d597703a` (height 166, `524,995,000,000,000` tokens, `1,995,216` satoshis), leaving thread 2 untouched at `524,980,000,000,000`.
- Exact counts across the final run (ending at tip height 167): thread-2 claimer recorded `4` broadcasts, `0` rejections, `0` dropped wins, `0` skipped wins, journal `claimed: 4 / dropped: 0 / pending: 0`; thread-3 claimer recorded `1` broadcast, `0` rejections, `4` dropped wins (the earlier thread-2 wins), `0` skipped wins, journal `claimed: 1 / dropped: 4 / pending: 0`; `p2poolv2` logged `14` `Merge-mining 1 token(s)` load/reload lines. In the initial discovery pass before fixing the script event name (`broadcast` instead of `claim_sent`), thread 0 also completed 9 chained live claims (heights 138 to 154, ending at `b3fdeeebb385fb04b066e4ea5e172adcf5bc52144653cacffda2f443442daa56`, `524,955,000,000,000` tokens).
- What the two test-only regtest adapters left untested: because `safa` intentionally refuses regtest without production-code changes, a loopback RPC proxy rewrote only `getblockchaininfo.chain` from `regtest` to `chip`, and a win-log bridge rewrote only header bytes `72..76` (`nBits`) from `0x207fffff` to `0x1d00ffff` and re-ground the 4-byte nonce to meet `target_bits`. Those adapters leave untested the unmodified live chipnet `chain == "chip"` check without a proxy, real chipnet block headers with `nBits <= 0x1d00ffff` from BCHN without rewriting `nBits`, and real chipnet P2P relay.

Historical **v1** evidence: on 2026-10-17 two isolated BCHN 29.2.0 nodes accepted P2Pool Job Declaration blocks carrying v1 SAFA work, and a v1 withdrawal (`d1d879194e1ca5df8a2dad35ebdf6436841b903a29ad6a3e484beb47d05c79be`, block `4aa8b6848906eba9df5d8293e08e00a047812f43b1003c569a3fdafbeda46d2e`) was rejected one block before its relative age matured and accepted after it; BCHN rejected a changed merkle sibling. The harness (`live-regtest.mjs`) and its fixture are in `tools/safa-auxpow` history at `34deb329`.
