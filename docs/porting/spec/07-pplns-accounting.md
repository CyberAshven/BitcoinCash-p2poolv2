# 07 PPLNS accounting

> Native peer only: section 07 of 09.
> Previous: [06 Coinbase and commitments](06-coinbase-and-commitments.md).
> Next: [08 Sync and relay](08-sync-and-relay.md).
> Running a node beside your pool? You do not need this page:
> [Find your page](../README.md#find-your-page).

Scope: how a Bitcoin Cash share chain node turns the shares behind a
paying share into PPLNS weights and then into satoshi amounts: the window
bounds, the weight of each share, uncle and weak-share credit, the
Bitcoin Cash chain eligibility rule, per-share donation and fee cuts,
aggregation by payout script, and the payout level draw. Every node MUST
compute the same integers, because every validator rebuilds the coinbase
from them and compares it byte for byte
([06-coinbase-and-commitments.md](06-coinbase-and-commitments.md),
section 9).

Source of truth: commit `b486e74f` (branch `alpha`). All paths are relative
to the repository root; `lib/` stands for `p2poolv2_lib/src/`.

All arithmetic in this section is on unsigned integers. "u128" means a
128-bit unsigned integer, "u256" and "u512" wider ones. "saturating" means
the result is clamped to the type's maximum instead of wrapping; "checked"
means overflow is an error. Divisions round down unless stated.

## 1. Inputs

A window is computed for one paying share S, the share whose coinbase it
pays. Its inputs (`validate_bitcoin_payout`,
`lib/shares/validation/mod.rs:1788`; `PayingBlock`,
`lib/accounting/payout/sharechain_pplns/pplns_window.rs:115`):

| Input | Source |
|---|---|
| anchor A | `S.prev_share_blockhash` |
| paying bits | the `bits` of S's Bitcoin Cash header (the producer: the template's bits, which the header then carries) |
| paying prev | the `prev_blockhash` of S's Bitcoin Cash header |
| network | Bitcoin Cash mainnet, chipnet, scalenet or regtest; mainnet maps to difficulty class "main", chipnet and scalenet to "test", regtest to "regtest" (`legacy_network`, `p2poolv2_config/src/lib.rs:337`) |

The window walks the share chain backwards from A along
`prev_share_blockhash` links. The walk follows the chain shape only, not
any node's local validation state
(`collect_candidate_headers`, `lib/accounting/payout/sharechain_pplns/pplns_window.rs:2324`).

## 2. Constants

| Constant | Value | Citation |
|---|---|---|
| `PPLNS_WINDOW_SHARES` | 120,960 shares | `lib/accounting/payout/sharechain_pplns/pplns_window.rs:64` |
| `BCH_PPLNS_WINDOW_BLOCKS` | 3 | `lib/accounting/payout/sharechain_pplns/pplns_window.rs:87` |
| `MIN_SIZING_BLOCK_DIFFICULTY` | 1 | `lib/accounting/payout/sharechain_pplns/pplns_window.rs:99` |
| `BCH_COINBASE_MATURITY` | 100 shares | `lib/accounting/payout/sharechain_pplns/pplns_window.rs:184` |
| `DIFFICULTY_SCALE` | 10 | `lib/accounting/payout/sharechain_pplns/pplns_window.rs:404` |
| `UNCLE_SCALED_WEIGHT` | 9 | `lib/accounting/payout/sharechain_pplns/pplns_window.rs:407` |
| `NEPHEW_SCALED_BONUS` | 1 | `lib/accounting/payout/sharechain_pplns/pplns_window.rs:410` |
| `MAX_UNCLES` | 3 per share | `lib/shares/validation/mod.rs:194` |
| `MAX_UNCLES_DEPTH` | 3 | `lib/store/dag_store.rs:19` |
| `INCLUDER_CUT` | 100 basis points | `lib/shares/weak.rs:122` |
| `WEAK_RATIO_UNIT` | 1,024 | `lib/shares/weak.rs:56` |
| `WEAK_RATIO_ASK_MAX` | 4,096 × 1,024 | `lib/shares/weak.rs:70` |
| weak ceiling (mainline Bitcoin Cash chain) | compact `0x1c384bd7` | `MINI_ANCHOR_TARGET`, `lib/shares/bch_genesis.rs:35`; `target_ceiling`, `:141` |
| `MAX_BITCOIN_CASH_CUT` | 1,000 basis points, each of donation and fee | `p2poolv2_config/src/lib.rs:95` |
| `PAYOUT_LEVEL_FLOOR` | 546 satoshis | `lib/accounting/payout/payout_levels.rs:40` |
| `MIN_PAYOUT_LEVEL`, `MAX_PAYOUT_LEVEL` | 1, 7 | `p2poolv2_config/src/lib.rs:109`, `:102` |

`PPLNS_WINDOW_SHARES` is 80 in simulation builds
(`lib/accounting/payout/sharechain_pplns/pplns_window.rs:66`); that value
is not part of the protocol. The uncle limits are checked during
validation ([05-validation.md](05-validation.md)); this section only uses
the uncles a valid header names.

Rule tags in the protocol string that name these rules: `weight-work`
(`BCH_WORK_WEIGHT_RULE_TAG`, `pplns_window.rs:502`), `cuts-per-share`
(`:509`), `main-chain-half` (`:519`), `genesis-unpaid` (`:525`),
`found-block-on-chain` (`:533`), `levels-546x2-k1`
(`BCH_PAYOUT_LEVELS_RULE_TAG`, `lib/accounting/payout/payout_levels.rs:50`)
and `payout-holder` (`BCH_PAYOUT_HOLDER_RULE_TAG`,
`lib/accounting/payout/sharechain_pplns/payout_rights.rs:35`).

## 3. Work and difficulty

### 3.1 Exact work

The work of a target T is `floor(2^256 / (T + 1))`, saturated to u128
(`work_to_u128`, `lib/accounting/payout/sharechain_pplns/pplns_window.rs:563`;
`target_work`, `lib/shares/weak.rs:303`). T is the 256-bit target decoded
from compact bits as Bitcoin decodes them. The reference implementation
computes it as `(~T / (T + 1)) + 1` in 256 bits, which is the same value
for every target that is not 0, 1 or the maximum.

A Bitcoin Cash share's base weight is the exact work of its own `bits`
(`WeightUnit::ExactWork`, `base_weight`,
`lib/accounting/payout/sharechain_pplns/pplns_window.rs:2236`). Integer
difficulty is NOT used for weights: on the mini chain, a `0x1c384bd7`
share (integer difficulty 4) and a `0x1c333300` share (integer difficulty
5) weigh about 0.91 to 1, not 4 to 5.

### 3.2 Difficulty of the paying block

`block_difficulty(bits) = floor(MAX_TARGET / T(bits))`, in 256 bits,
saturated to u128 (`bitcoin_block_difficulty`,
`lib/accounting/payout/sharechain_pplns/pplns_window.rs:109`), where
MAX_TARGET is `0xffff × 2^208` for the main and test classes and
`0x7fffff × 2^232` for regtest. Bits that decode to a target of 0 have the
difficulty 2^128 - 1, as a target of 1 has. The `block_difficulty` rows of
[pplns.json](../vectors/pplns.json) hold both.

`ONE_WORK` is the work of MAX_TARGET (`difficulty_one_work`,
`lib/accounting/payout/sharechain_pplns/pplns_window.rs:575`):
`0x1_0001_0001` for the main and test classes, 2 for regtest.

## 4. The window

### 4.1 Sizing

```text
D = block_difficulty(paying bits)                                  # claimed
if header rules apply and paying_prev != 0:
    P = the known Bitcoin Cash header paying_prev                  # else UnknownBchPrev
    b = sizing_bits(P)                                             # 04-difficulty.md
    if b exists: D = block_difficulty(b)
work_target = NONE                                if D <= 1
            = sat_mul(sat_mul(D, 3), ONE_WORK)    otherwise
```

Citations: `sizing_difficulty`,
`lib/accounting/payout/sharechain_pplns/pplns_window.rs:1859`;
`paying_bch_prev`, `:1834`; `work_target`, `:2210`;
`BchHeaderRules::sizing_bits`, `lib/shares/bch_headers.rs:357`. A network
whose header rules do not check nBits (scalenet) has no sizing bits and
uses the claimed difficulty. With `work_target` NONE only the share cap
bounds the window. "Header rules apply" means the node runs with its
network's Bitcoin Cash header rules, which every Bitcoin Cash node MUST do
(`with_bch_header_rules`, `pplns_window.rs:1467`).

### 4.2 Which shares are in the window

Index the walk from the anchor: entry 0 is A itself, entry 1 its parent,
and so on. With H the height of A, the paying height is `P_h = H + 1`
(`paying_height`, `lib/accounting/payout/sharechain_pplns/pplns_window.rs:2427`).

```text
skip = min(100 - 1, max(0, P_h - 100))          # immature_share_count, :2405
window = []
work = 0
i = skip
while (work_target is NONE or work < work_target)
      and len(window) < 120960
      and entry i exists:
    window.append(entry i)
    work = sat_add(work, entry_work(entry i))
    i = i + 1
```

(`walk_window_entries`,
`lib/accounting/payout/sharechain_pplns/pplns_window.rs:2463`.)

- The anchor is included in the walk and counts towards the skip.
- The first window share has height `P_h − 1 − skip`. At `P_h` ≥ 199
  that is `P_h − 100`: the 99 shares directly below S are immature. The
  first 100 shares of the chain (heights 0 to 99) are never skipped.
- The share whose work reaches `work_target` is included; the walk stops
  after it. So a window holds at least one share when any share is left
  after the skip.
- If the walk runs out of shares because it reached the chain's first
  share (height 0), the window is what was collected. If it runs out
  because the implementation no longer has older shares, the window MUST
  NOT be computed (`InsufficientEntries`; `walk_window`, `:2249`).

`entry_work(e)` is the sum, saturating, of e's credited weight, every
uncle's credited weight (paid or not), and the work of every weak credit
group e carries (`ConfirmedEntry::work`, `:475`; `weak_entries_work`,
`lib/accounting/payout/sharechain_pplns/pplns_window/weak_credit.rs:295`).
It bounds the walk only; it is not the credit.

### 4.3 Credited weight

The credited weight of a share or uncle h (`credited_weight`,
`lib/accounting/payout/sharechain_pplns/pplns_window/weak_credit.rs:167`):

```text
if at_minimum(h) and h has a parent and weak_work(parent) is defined:
    cw(h) = weak_work(parent)
else:
    cw(h) = work(h.bits)
```

- `at_minimum(h)`: h carries a band and `h.bits == h.asert_bits`
  (`is_at_minimum`, `lib/shares/weak.rs:323`).
- `weak_work(p)` is defined when p carries a band (every Bitcoin Cash
  share does): `target_work(weak_target(p.asert_bits, p.weak_ratio,
  CEILING))` (`weak_work`, `lib/shares/weak.rs:315`; `child_weak_work`,
  `weak_credit.rs:71`).
- `weak_target(min, ratio, ceiling)` (`lib/shares/weak.rs:277`):

```text
r = clamp(ratio, 1024, 4096 * 1024)
x = T(min) * r / 1024                 # in 512 bits
x = min(x, T(ceiling))
x = max(x, T(min))
return x
```

A parent whose header is not stored is a read failure, not a fallback
(`resolve_parent_weak_works`, `weak_credit.rs:123`). The first share of
the chain has no parent and is credited at its own work.

## 5. Credits

Each window share e, in walk order, produces credits
(`for_each_credit`, `lib/accounting/payout/sharechain_pplns/pplns_window.rs:2535`;
`credit_weak_entries`, `weak_credit.rs:264`). `pays` and `pays_share` are
defined in section 6.

```text
nephew_bonus = 0
for j, u in enumerate(e.uncles):                      # header order
    if pays_share(u):
        emit(payee = u.miner_bitcoin_address, w = sat_mul(cw(u), 9),
             cuts = cuts(u), level = u.payout_level, place = 1 + j)
        nephew_bonus = sat_add(nephew_bonus, sat_mul(cw(u), 1))
includer_bonus = 0
for k, g in enumerate(e.weak_groups):                 # see 5.2
    if pays(g.bch_prev):
        scaled = sat_mul(g.work, 10)
        inc = sat_mul(scaled, 100) / 10000            # includer_part, weak.rs:330
        emit(payee = g.payout_address, w = scaled - inc,
             cuts = cuts(g), level = g.payout_level,
             place = 1 + len(e.uncles) + k)
        includer_bonus = sat_add(includer_bonus, inc)
if pays_share(e):
    emit(payee = share_payee(e),
         w = sat_add(sat_add(sat_mul(cw(e), 10), nephew_bonus), includer_bonus),
         cuts = cuts(e), level = e.payout_level, place = 0)
```

### 5.1 Uncles

An uncle earns `9 × cw(u)` for its own miner, and the share that names it
earns `1 × cw(u)` on top of its own `10 × cw(e)`. Uncle credit is paid even
when the nephew itself is not paid; the nephew bonus is then lost. An
uncle's weight always goes to the uncle's own `miner_bitcoin_address`: an
uncle's coinbase output is never on the chain, so its payout right never
moves. An uncle named by two nephews would be credited twice; validation
forbids that shape ([05-validation.md](05-validation.md)).

An uncle whose header the store does not hold is skipped: it earns no
credit and gives no nephew bonus (`resolve_uncle_entries`,
`lib/accounting/payout/sharechain_pplns/pplns_window.rs:3268-3270`). On a
validated chain this does not happen, because validation requires every
uncle's metadata to be stored before it accepts the nephew
(`validate_uncle_positions`, `lib/shares/validation/mod.rs:1289-1295`,
a recoverable error otherwise).

### 5.2 Weak shares

The weak shares a share carries are grouped (`WeakSummary::of`,
`lib/shares/weak.rs:626`): two weak shares are in the same group when they
have the same parent, payout address, share owner, donation address,
donation, fee address, fee, payout level and Bitcoin Cash prev
(`WeakCreditGroup::holds`, `lib/shares/weak.rs:582`). Groups are in the
order each first appears in the carried list. A group's work is
`weak_work(group.parent) × count` (`weak_entries`, `weak_credit.rs:183`;
0 if the parent's weak work is not defined).

Of a weak group's scaled credit, 1% (rounded down) goes to the carrying
share as `includer_bonus` and the rest to the weak shares' payee. The
includer part is only paid when the carrying share is paid. Weak credits
themselves are paid whether or not the carrying share is.

### 5.3 The share's payee

`share_payee(e)` is the holder of e's payout right when that holder is
not e's own owner, as the P2PKH script of the holder's key hash; otherwise
e's `miner_bitcoin_address` (`share_payee`,
`lib/accounting/payout/sharechain_pplns/pplns_window.rs:782`;
`transferred_payees`, `:2151`).

Payout rights (`lib/accounting/payout/sharechain_pplns/payout_rights.rs`,
module doc): each share's right starts on output 0 of its share-chain
coinbase, held by its `miner_address`. A share-chain transaction that
spends an output carrying a right through input i moves the right to its
output i. A P2PKH output makes its key hash the holder; any other output
keeps the current holder. If the transaction has no output i, the right
stays where it is, frozen (`apply_transaction`, `payout_rights.rs:180`).
Rights are taken after applying every share-chain transaction of every
share up to and including the anchor, in chain order. The share-chain
coinbase is defined by `build_sharechain_coinbase_for_witness_root`
(`lib/shares/transactions/coinbase.rs:66`); the trading flow is in
[bch-share-trading.md](../../atomic-swap/bch-share-trading.md).

## 6. Bitcoin Cash chain eligibility

A Bitcoin Cash block pays the work that was done on its own chain, give or
take one block, and while that is less than half of the window's work, also
the work on the window's main chain, which from share version 2 on must hold
more than half of it (`paid_bch_prevs`,
`lib/accounting/payout/sharechain_pplns/pplns_window.rs:1897`;
`lib/accounting/payout/sharechain_pplns/bch_eligibility.rs`). This applies
when header rules apply and the paying prev is not all zeros; otherwise
`pays` and `pays_share` are always true (`paying_bch_prev`, `pplns_window.rs:1834`).

1. Collect the `bch_prev` of every window share, every uncle and every
   weak group, except the all-zero hash, with the work at each: the sum of
   the base weights (section 4) of the shares and uncles on it and the
   `work` of the weak groups on it, saturating. Each prev MUST be a known
   Bitcoin Cash header; otherwise the window fails with `UnknownBchPrev`.
2. Walk the paying chain from the paying prev down through parents to
   the lowest height `min(height(prev) - 1)` over the collected prevs,
   saturating at 0, or to the paying prev's own height when no prev was
   collected, as when the window holds genesis alone
   (`PayingChain::walk`, `bch_eligibility.rs:71`). A block
   not known exactly at that lowest height ends the walk normally: its
   known child names it, so the chain still holds its hash. A block not
   known above that height leaves the chain short and fails the window
   with `UnknownBchPrev` (`PayingChain::missing`, `bch_eligibility.rs:105`;
   `pplns_window.rs:1949`).
3. A chain pays a prev at height h with parent q when the chain's block at
   h is the prev, or the chain's block at h - 1 is q (`PayingChain::pays`,
   `bch_eligibility.rs:123`). The paid set starts as the prevs the paying
   chain pays. `own` is the work at those prevs, `total` the work at all
   collected prevs.
4. If `2 * own < total` (saturating), find the window's main chain
   (`main_chain_tip`, `bch_eligibility.rs:160`; `main_chain`,
   `pplns_window.rs:2004`). For every collected prev t, the work on the
   chain ending at t, walked down to the same lowest height, is the work
   at the collected prevs that chain pays (step 3). The main chain ends at
   the t with the most work on it; on a tie, the t at the greater height;
   then the t whose 32 hash bytes, in internal (wire) order, compare
   smaller byte by byte. Walk it as in step 2, with the same failures. Let
   `main` be the work at the prevs it pays (step 3). When the paying share
   follows version 1, add those prevs to the paid set. When it follows
   version 2 or newer, add them only if `2 * main > total` (saturating);
   otherwise no main chain is paid, and step 5 does not count it either
   (`pplns_window.rs:1979`). The version is the paying share's own; the
   versions of the shares in the window do not matter.
5. A share or uncle is an unpaid finder when its Bitcoin Cash header hash
   meets the nBits Bitcoin Cash requires of a block on its prev (or its own
   bits where nBits is not checked), and neither the paying chain nor the
   main chain, when step 4 paid one, holds that block at
   `height(prev) + 1` (`found_block`, `bch_eligibility.rs:258`;
   `finders_off_chain`, `pplns_window.rs:2037`).
6. `pays(prev)`: prev is in the paid set. The genesis share (the only share
   building on the all-zero prev) is never paid (`pays`,
   `pplns_window.rs:800`).
7. `pays_share(x)`: `pays(x.bch_prev)` and x is not an unpaid finder
   (`pays_share`, `pplns_window.rs:809`). Weak groups use `pays` only.

The work on each chain in step 4 can be found in one pass over the block
tree under the collected prevs: with `w(c)` the work at block c and `s(c)`
that plus the work at its children, the work on the chain ending at c is
`s(c)` at the lowest height and `A(parent(c)) + s(c) - w(c)` above it.
Any method giving the same numbers is conforming.

If the window walked at least one share and the total weight after
section 7 is 0, the window signals `PaysNoEntry` (`require_paid`,
`pplns_window.rs:822`). With step 4 that happens when the window holds
genesis alone (share height 1), when every share and uncle on a paid prev is
an unpaid finder with no weak group beside them, or, from share version 2
on, when no work is on the paying chain and no chain holds more than half of
the window's work. In that case,
payouts use `paying_share_alone_weights` (`pplns_window.rs:1041`): one
credit of weight `DIFFICULTY_SCALE` split by `ShareCuts` between `S`'s own
payout address and its own `donation` and `fee`, aggregated by script with
no payout level draw.

## 7. Per-share cuts

Each credit carries the donation and fee of the header that earned it:
the share's own for its credit, the uncle's for an uncle credit, the weak
group's for a weak credit (`cuts_of`,
`lib/accounting/payout/sharechain_pplns/pplns_window.rs:1493`). A cut
exists only when its address is present and its basis points are above 0.

For a credit of weight w with donation d and fee f in basis points (0 when
the cut does not exist), add, checked (`ShareCuts::credit`,
`lib/accounting/payout/sharechain_pplns/pplns_window.rs:985`):

```text
if donation cut exists: W[donation address] += w * d * 10000
if fee cut exists:      W[fee address]      += w * f * (10000 - d)
                        W[payee]            += w * (10000 - d) * (10000 - f)
```

The three parts sum to `w × 10^8`, so nothing is rounded before the
coinbase split. The fee comes off what the donation leaves. d and f MUST
each be at most 1,000 (`validate_payout_cuts`,
`lib/shares/validation/mod.rs:1707`; there is no combined cap). The
donation address is whatever the share header carries; since the
`donation-any-address` rule tag segment (2026-12-17) any payout address is
valid.

If no credit in the window carries any cut, every W is divided by 10^8
afterwards; the division is exact (`distribution_for_resolved`,
`pplns_window.rs:1707-1711`). Otherwise the weights stay in units of
10^-8. Either scale gives the same amounts in section 10.

The paying share's own donation and fee do not cut the coinbase on
Bitcoin Cash (`build_pplns_outputs`,
`lib/accounting/payout/payout_distribution.rs:177`).

## 8. Payout levels per payee

Each credit sets a level candidate for its payee key: (walk position p of
the window share, place, level), where place is 0 for the share's own
credit, `1 + j` for its j-th uncle and `1 + uncles + k` for its k-th weak
group. A payee's level is that of its newest candidate, the least
(p, place) pair (`NewestLevel`, `pplns_window.rs:883`; `PayeeLevels::note`,
`:925`).

The recipient of any donation or fee cut in the window is never drawn
(`note_cuts`, `pplns_window.rs:935`), whatever other credits it has.

## 9. Aggregation by payout script

Sum the weights of all payee keys with weight > 0 that lock to the same
script, checked (`collect_distribution`,
`lib/accounting/payout/sharechain_pplns/pplns_window.rs:2664`). For each
script:

- weight: the sum;
- level: the level of the newest candidate over all its keys, unless any
  of its keys is never drawn, in which case it has no level;
- name: the address with the least text, which does not affect any
  output.

Two addresses with the same script but a different network class, for
example, are one payee.

## 10. Amounts and the payout level draw

### 10.1 Pro-rata amounts

With V the coinbase value
([06-coinbase-and-commitments.md](06-coinbase-and-commitments.md),
section 5) and `total = Σ weight` (checked u128; 0 is an error)
(`canonical_payees`, `lib/accounting/payout/coinbase_budget.rs:278`):

```text
amount(p) = (V * weight(p)) / total            # u256 product, then floor
sort payees by (weight ascending, script bytes ascending)
last payee += V - Σ amount                     # the remainder, < number of payees
```

### 10.2 The draw

Group payees that have a level k and `amount < L(k)`, where
`L(k) = 546 << min(k, 7)` (`level_amount`,
`lib/accounting/payout/payout_levels.rs:65`). For each level k with a
group (`draw_payout_levels`, `lib/accounting/payout/coinbase_budget.rs:328`):

1. Order the group by script bytes.
2. `seed = u64_le(SHA256("p2pool-payout-level" || A || k)[0..8])`, where A
   is the anchor's 32 bytes as the header serializes `prev_share_blockhash`
   and k is one byte (`draw_seed`, `payout_levels.rs:145`).
3. `winnings = draw_group(amounts, L(k), seed)` (`payout_levels.rs:171`):

```text
S = Σ amounts
if S == 0: everyone wins 0
n = S / L
if n == 0:
    winner(seed mod S) wins S
else:
    D = S / n
    first = seed mod D
    winner(first) wins S - n*D
    for j in 0..n-1: winner(first + j*D) wins D
winner(x) = the first payee whose running total of amounts exceeds x
```

4. Each group member's amount is replaced by its winnings.

Then remove every drawn payee whose amount is now 0. Payees that were
not drawn keep their amounts, even 0. The canonical order is NOT
recomputed after the draw. The remaining list, in that order, is what
[06-coinbase-and-commitments.md](06-coinbase-and-commitments.md) section
4.2 splits into direct and tree outputs.

## 11. Complete algorithm

```text
function pplns_payees(S, V):
    A  = S.prev_share_blockhash
    D, work_target = size(S.bitcoin_header.bits, S.bitcoin_header.prev_blockhash)   # 4.1
    entries = ancestors of A, A first                                            # 4.2
    window  = walk(entries, skip(height(A) + 1), work_target, 120960)            # may fail
    paid    = eligibility(window, S.bitcoin_header.prev_blockhash)                # 6, may fail
    rights  = payout rights after A                                              # 5.3
    W = map script-key -> u128 (all 0)
    levels = {}; never_drawn = {}
    any_cut = false
    for p, e in enumerate(window):
        for each credit c of e (section 5, using paid and rights):
            any_cut |= c.cuts not empty
            note level (p, c.place, c.level) for c.payee
            mark c.cuts recipients never_drawn
            apply_cuts(c, W)                                                     # 7, checked
    if eligibility applies and len(window) > 0 and Σ W == 0:
        P = paying_share_alone_weights(S.payout, S.donation, S.fee)               # 6, by script
        return pro_rata(P, V) in canonical order                                 # 10.1, no draw
    if not any_cut: for k in W: W[k] = W[k] / 10^8
    P = aggregate W by script (weight > 0)                                       # 9
    if P empty: fail
    amounts = pro_rata(P, V)                                                     # 10.1
    draw(amounts, levels, A)                                                     # 10.2
    return amounts in canonical order
```

`size`, `walk`, `eligibility` and the credits are sections 4 to 6. All
weight additions inside a credit are saturating; the cut additions in
section 7 and the aggregation in section 9 are checked. An empty weight map
is an error (`build_pplns_outputs`,
`lib/accounting/payout/payout_distribution.rs:172`).

## 12. Error outcomes

| Error | Meaning | Verdict on the share | Citation |
|---|---|---|---|
| `InsufficientEntries` | the walk ran past the shares this node keeps, short of the chain start | unresolvable: dropped without a verdict | `window_error_verdict`, `lib/shares/validation/mod.rs:468` |
| `RightsHistoryTooShallow` | the anchor forks deeper than the payout-rights undo history | unresolvable | same |
| `ReadFailure` | a store read failed, a parent's weak work is missing, or a cut sum overflowed | recoverable: retry later | same |
| `UnknownBchPrev` | a Bitcoin Cash header the window needs is not known yet | recoverable | same |
| `PaysNoEntry` | the window walked shares and paid none (genesis alone or only unpaid finders) | coinbase pays paying share alone (`paying_share_alone_weights`; fallback `recoverable`) | same |

[05-validation.md](05-validation.md) defines the three verdicts.

## 13. Test vectors

### 13.1 End-to-end window

The `bch_window_end_to_end` vector of [pplns.json](../vectors/pplns.json)
runs one Bitcoin Cash mainnet window through the calls a validator makes:
`PplnsWindow::update` loads the headers, `get_weights_from_start_hash`
walks the window, and `build_pplns_outputs` splits the coinbase. It is
checked by name by `test_bch_window_end_to_end_matches_the_porting_vector`
(`lib/accounting/payout/sharechain_pplns/pplns_window.rs:8062`). The JSON
holds every header's full encoding and hash, so a port can feed the
headers through its own decoder ([03-share-format.md](03-share-format.md))
and compare each step.

Five headers, with W1 = work(`0x1c1c25eb`) = 39,061,640,436 and the
mainnet weak ceiling `0x1c384bd7`:

| Share | Height | Parent | Payee | bits / asert_bits | weak_ratio | Level | Credited weight |
|---|---|---|---|---|---|---|---|
| share_zero | 0 | none | miner_e | `0x1c1c25eb` / `0x1c1c25eb` | 32,768 | 1 | 39,061,640,436: at its minimum but with no parent, so its own work |
| share_one | 1 | share_zero | miner_b, donation 100 bp, fee 200 bp (P2SH32) | `0x1c0e12f5` / `0x1c1c25eb` | 2,048 | 1 | 78,123,323,222: heavier than its minimum, its own work |
| uncle | (1) | share_zero | miner_c | `0x1c1c25eb` / `0x1c1c25eb` | 32,768 | 7 | 19,530,814,924: share_zero's weak work, capped at the ceiling |
| share_two | 2 | share_one, names uncle | miner_a | `0x1c1c25eb` / `0x1c1c25eb` | 32,768 | 1 | 19,530,820,218: share_one's weak work, 2 × its minimum target |
| share_three | 3 | share_two (anchor) | miner_d | `0x1c1c25eb` / `0x1c384bd7` | 32,768 | 7 | 39,061,640,436: heavier than its minimum, its own work |

The paying block has bits `0x1c199980` (difficulty 10) and an all-zero
prev, so the window is sized by the claimed difficulty and section 6 does
not apply. `work_target` = 3 × 10 × `0x1_0001_0001` = 128,850,984,990. The
paying height is 4, so the skip is 0. Entry work: share_three
39,061,640,436; share_two 19,530,820,218 + 19,530,814,924 (its uncle);
share_one 78,123,323,222, which brings the sum to 156,246,598,800 and
reaches the target. The window is share_three, share_two and share_one;
share_zero is left out.

Weights, in units of 10^-8 since share_one carries cuts (section 7):

| Payee | Credit | Weight | Level |
|---|---|---|---|
| miner_d | 10 × 39,061,640,436 | 39,061,640,436,000,000,000 | 7 |
| miner_a | 10 × 19,530,820,218 + 1 × 19,530,814,924 | 21,483,901,710,400,000,000 | 1 |
| miner_c | 9 × 19,530,814,924 | 17,577,733,431,600,000,000 | 7 |
| miner_b | w = 10 × 78,123,323,222; w × 9,900 × 9,800 | 75,795,248,189,984,400,000 | 1 |
| donation | w × 100 × 10,000 | 781,233,232,220,000,000 | never drawn |
| fee | w × 200 × 9,900 | 1,546,841,799,795,600,000 | never drawn |

With a coinbase value of 200,000 satoshis the pro-rata amounts in
canonical order are donation 1,000, fee 1,980, miner_c 22,499, miner_a
27,499, miner_d 49,999 and miner_b 97,020, plus the remainder 3 to
miner_b. miner_c and miner_d are below `L(7)` = 69,888, so they are drawn:
in script order [miner_c, miner_d], pot 72,498, n = 1, D = 72,498, seed
17,339,891,015,339,432,707, first = seed mod D = 991, which falls in
miner_c's range. miner_c wins 72,498 and miner_d, at 0, is removed. The
coinbase pays, in order:

| Output | Script | Value |
|---|---|---|
| donation | `76a914b25a2f0a68073fad864f684bf26e350b4526354b88ac` | 1,000 |
| fee | `aa20` + 32 bytes of `33` + `87` | 1,980 |
| miner_c | `76a9147dd65592d0ab2fe0d0257d571abf032cd9db93dc88ac` | 72,498 |
| miner_a | `76a914751e76e8199196d454941c45d1b3a323f1433bd688ac` | 27,499 |
| miner_b | `76a91406afd46bcdfd22ef94ac122aa11f241244a37ecc88ac` | 97,023 |

### 13.2 Main-chain fallback (`bch_main_chain_fallback`)

Checked by name by `test_bch_main_chain_fallback_matches_the_porting_vector`
(`pplns_window.rs`). Five regtest shares `s0..s4` with `s0` on the all-zero
hash (genesis), `s1..s3` on fork `f3` (`f2 -> c1 -> c0`), and `s4` on `c2`
(`c1 -> c0`), paid by a block on `c2` of difficulty 2. The paying chain
holds 2 of 8 non-genesis window work (less than half), so section 6 step 4
adds main chain `f3` (work 6): `s1..s4` each earn weight `20` and `50,000`
satoshis of a `200,000`-satoshi coinbase, while `s0` stays unpaid.

### 13.3 Main chain by share version (`bch_main_chain_by_share_version`)

Checked by name by
`test_bch_main_chain_by_share_version_matches_the_porting_vector`
(`pplns_window.rs`). One regtest window split over three chains, `c3`
(`c2 -> c1`), `f3` (`f2 -> c1`) and `g3` (`g2 -> c1`), paid by a block on
`c3`. At anchor `t4` the paying chain holds 1 of 4 equal shares, `f3` 2 and
`g3` 1: a paying share of version 1 pays three payees, one of version 2 only
the payee on `c3`, since 2 of 4 is not more than half. At anchor `t5` `f3`
holds 3 of 5 and both versions pay the same four payees.

### 13.4 Paying share alone (`bch_paying_share_alone`)

Checked by name by `test_bch_paying_share_alone_matches_the_porting_vector`
(`pplns_window.rs`). Height-1 share `paying_share` built on genesis `s0`,
carrying a 100 bp donation and 200 bp fee. Because `s0` earns nothing, the
window signals `PaysNoEntry`, and `paying_share_alone_weights` splits
`DIFFICULTY_SCALE` (10) in `10^-8` units into donation `10,000,000`, fee
`19,800,000`, and `miner_a` `970,200,000` with no draw (`2,000`, `3,960`, and
`194,040` satoshis out of `200,000`).

### 13.5 Unit tests

From the unit tests (`pplns_window.rs` is
`lib/accounting/payout/sharechain_pplns/pplns_window.rs`):

| Test | Input | Expected | Citation |
|---|---|---|---|
| maturity skip | paying height 1,000 | skip 99 | `test_bch_window_matures_shares_after_one_hundred_shares`, `pplns_window.rs:6541` |
| maturity skip | paying height 150 | skip 50 | `test_bch_window_keeps_the_first_hundred_shares_mature`, `pplns_window.rs:6554` |
| skip across candidates | maturity 3, cap 2, anchor at height 5 | pays heights 3 and 2 | `test_distribution_skip_spans_candidate_and_confirmed_entries`, `pplns_window.rs:5375` |
| one-difficulty work | main, test; regtest | `0x1_0001_0001`; 2 | `test_difficulty_one_work_per_network`, `pplns_window.rs:6398` |
| work target | D = 1,000; D = 1 | `3000 × 0x1_0001_0001`; NONE | `test_bch_work_target_is_in_units_of_work`, `pplns_window.rs:6407` |
| exact work | bits `0x1c384bd7` and `0x1c333300` | integer difficulty 4 and 5; work ratio in 0.90..0.92 | `test_bch_window_weighs_shares_by_exact_work`, `pplns_window.rs:6366` |
| uncle weighting | nephew d_n, uncle d_u | uncle `9·d_u`; nephew `10·d_n + d_u` | `test_uncle_weighting`, `pplns_window.rs:3985` |
| cuts | share cw 2 (donation 1,000, fee 1,000, right sold to a buyer), uncle cw 3 (fee 500) | donation 230,000,000; share fee 207,000,000; buyer 1,863,000,000; uncle fee 135,000,000; uncle payee 2,565,000,000; total 50 × 10^8 | `test_bch_transferred_share_and_uncle_keep_their_own_cuts`, `pplns_window.rs:6568` |
| aggregation | keys [81, 19] with one script | one payee of weight 100 | `test_bch_cut_payees_aggregate_by_script`, `pplns_window.rs:6639` |
| weak work | minimum `0x1c400000`, ratio 4 × 1,024, ceiling `0x1e00ffff` | `weak_work = (minimum_work + 1) / 4 − 1`; a share at the minimum is credited `weak_work × 10` | `lib/accounting/payout/sharechain_pplns/pplns_window/weak_credit/tests.rs:33-103` |
| includer cut | one carried weak share, scaled credit s | weak payee `s − s/100`; carrier `s + s/100` | `weak_credit/tests.rs:173-256` |
| levels | k = 0, 1, 5, 7, 8 | 546; 1,092; 17,472; 69,888; 69,888 | `lib/accounting/payout/payout_levels.rs:236-247` |
| draw | [1000, 1500, 2500], L 8,736, seed 1,000 | [0, 5000, 0] | `payout_levels.rs:301` |
| draw | same, L 8,736, seed 4,999 | [0, 0, 5000] | `payout_levels.rs:308` |
| draw | same, L 4,368, seed 999 | [5000, 0, 0] | `payout_levels.rs:318` |
| draw | same, L 2,184, seed 1,200 | [0, 2500, 2500] | `payout_levels.rs:327` |
| draw | [4000, 1000], L 2,184, seed 100 | [5000, 0] | `payout_levels.rs:336` |
| draw | [1000, 1500, 2501], L 2,184, seed 7 | [2501, 0, 2500] | `payout_levels.rs:345` |
| draw | [0, 5000, 0], L 2,184, seed 0 | [0, 5000, 0] | `payout_levels.rs:354` |
| draw | [0, 0], L 546, seed 12,345 | [0, 0] | `payout_levels.rs:361` |
| pro rata | weights {1,000, 1,000,000}, V 100,000 | 99 and 99,901 | `lib/accounting/payout/coinbase_budget/tests.rs:352` |
| canonical order | weights {p1: 30, p2: 10, p3: 20}, V 600 | p2, p3, p1 | `lib/accounting/payout/coinbase_budget/tests.rs:309` |

Checking one vector by hand: in the cuts test the share's weight is
`2 × 10 + 3 × 1 = 23` and the uncle's `3 × 9 = 27`. Then
`23 × 1000 × 10^4 = 230,000,000`, `23 × 1000 × 9000 = 207,000,000`,
`23 × 9000 × 9000 = 1,863,000,000`, `27 × 500 × 10^4 = 135,000,000` and
`27 × 10^4 × 9500 = 2,565,000,000`.

## Open questions

### Settled

- `ShareCuts::credit` overflow is reported as a `ReadFailure`, so the share
  is retried rather than rejected. A port MUST treat it the same way. It
  needs a credit above about 3.4 x 10^30, which no real window reaches.
- Integer width: a port MUST compute credits and window work in u128 with
  the saturating additions specified here. Another width could disagree
  with reference nodes where a sum saturates.
- `sizing_bits` (ASERT on mainnet and chipnet, the parent's bits on
  regtest, none on scalenet) is specified in [04](04-difficulty.md).

### Still open

- The `bch_window_end_to_end` vector of [pplns.json](../vectors/pplns.json),
  checked by `test_bch_window_end_to_end_matches_the_porting_vector`
  (section 13.1), runs without Bitcoin Cash header rules on an all-zero
  paying prev. No vector pins the chain eligibility of section 6, payout
  right transfers or carried weak shares end to end yet.
