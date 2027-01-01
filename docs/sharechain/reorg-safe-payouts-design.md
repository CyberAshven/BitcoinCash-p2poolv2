# Payouts that survive a deep reorg, and the uncle payout check

The design for three share-chain rule changes on Bitcoin Cash
([issue #313](https://github.com/CyberAshven/BitcoinCash-p2poolv2/issues/313)),
from a review of the rules at `dd7fd69a`:

1. the main chain of a window, so a deep Bitcoin Cash reorg cannot stop the
   share chain;
2. the genesis key is never paid, so no block reward goes to a key no one
   holds;
3. the uncle payout check, so a share cannot earn a bonus for an uncle whose
   coinbase is wrong ([#262](https://github.com/CyberAshven/BitcoinCash-p2poolv2/issues/262)).

Status: in force from the 2026-12-17 flag day (store format 15, porting
specification `sharechain-spec-3`). Since the flag day of 2027-01-01 the main
chain also needs more than half of the window's work. The rule pages
([Mining on the current chain](current-chain.md),
[PPLNS accounting](pplns-accounting.md), [Share validation](validation.md))
describe the rules as they are, and [Rule history](rule-history.md) dates
them. This page keeps the reasoning, the model and the plan as carried out.

## The problems

**A deep reorg stops the share chain.** A block pays a window share only for
work on its own BCH chain, give or take one block (`bch-prev-1off-ticks`,
[Mining on the current chain](current-chain.md)). A reorg that orphans every
block the window was mined on leaves a new share with no one to pay. Such a
window is refused (`WindowError::NothingEligible`, a Consensus verdict), and
the job builder withdraws work it cannot pay, so every node refuses every
new share and the tip never moves. Shares carry the version vote, so a vote
cannot fix it; only a flag day restarts the chain. On one-minute blocks the
depth is the window (3 blocks of work, so 3 divided by the pool's share of
the hashrate, in blocks) plus the maturity skip (100 shares, about 17
blocks) plus 2: about 49 blocks for a pool at 10%, about 22 for a pool with
nearly all the hashrate, as on chipnet. BCHN follows reorgs up to 100
one-minute blocks (`-maxreorgticks` 6000).

**The genesis key is paid when nothing else is.** The genesis share pays
the key `02ac493f...4d2d` with P2PKH (`shares::bch_genesis`). The last
resort rule (`genesis-last-resort`) pays it whenever the window pays no one
else: the share at height 1 always, and any window whose other work is off
the paying chain. No derivation of that key is published, so nothing proves
that no one holds it; paying it is either a burn or a gift.

**A status-based uncle rule splits the chain.** A stored `Invalid` depends on
the node: the prevout re-check at confirmation runs against its own
confirmed branch, and whether a share got the payout check at all depends on
its own candidate tip. A rule that makes a nephew invalid when its uncle is
stored `Invalid` would split the chain
([Share processing pipeline](../architecture/share-processing-pipeline.md),
uncle acceptance). The uncle must be judged by a check every node can
repeat.

## Rule 1: the main chain of a window

An *entry* of a window is a window share, an uncle it names, or a weak share
it carries. The *work* of an entry is its exact work
(`2^256 / (target + 1)`), counted at its own BCH prev, before the uncle
split and before cuts. A chain ending at a known BCH block *pays* a BCH prev
when that prev is on the chain or its parent is, as `PayingChain::pays`
decides today, walked down to the lowest height the window needs. The work
*on* a chain is the work of the entries whose BCH prev it pays. An entry on
the all-zero hash, the genesis share, is on no chain.

A block pays the work on its own chain, the chain ending at its BCH prev, as
today. When that is less than half of the work of the window, it also pays
the work on the window's *main chain*: of the chains ending at the BCH prev of an
entry, the one with the most work on it; on a tie, the one with the higher
tip, then the one whose tip hash is smaller in internal byte order. That was
the rule of 2026-12-17. Since 2027-01-01
([rule history](rule-history.md#rule-segments)) the main chain is paid only
when it holds more than half of the window's work, which closes the case of
three or more chains described below.

A share whose bitcoin header found a block is paid only when that block is
on the paying block's own chain or, when the main chain is paid, on the main
chain (`found-block-on-chain`, extended).

What it does:

- In normal operation the paying block's own chain holds nearly all the
  window's work, so nothing changes, orphan races included.
- A hostile fork is paid by honest blocks only when the paying chain holds
  less than half of the window's work and the fork holds more of it than any
  other chain. With the window's work on two chains that takes more than
  half: miners with that majority could already rewrite the share chain
  itself (fork choice is by work), so the rule asks nothing the share chain
  does not already assume. In this first form the main chain was a plurality,
  not a majority: with the work split over three or more chains, as when a
  reorg splits honest work and a hostile fork sits beside it, the fork with
  the most work was paid below half. A hostile block pays its own fork and the
  honest main chain too, which costs honest miners nothing.
- A share mined on an old block is no longer invalid for paying no one: it
  pays the main chain. Today such a share is already valid while its window
  holds work on its block or the block after it, up to about the window's
  depth, so this only lifts that limit. Mining on an old block earns what
  mining on the current one earns and finds no block the chain keeps: it is
  sabotage, like withholding a found block, which no pool rule stops.
- After a deep reorg, the first blocks on the new chain pay the old branch
  and the new chain together until the new chain holds half of the window;
  from then on the old branch is not paid.
- A window with any entry off genesis always has a chain to pay, so
  `NothingEligible` and its Consensus verdict go away. Rule 1 picks the BCH
  prevs a block pays; an entry on one of them can still go unpaid when it
  found a block no paid chain holds. When no entry is left to pay, Rule 2
  pays the paying share alone, so the job builder never withdraws work.

Finding the main chain takes one walk of the BCH block tree under the
window. For a block `c`, let `w(c)` be the work on it and `s(c)` that work
plus the work on its children. The work on the chain ending at `t` is
`A(t)`, with `A(c) = s(c)` for a block at the lowest height and
`A(c) = A(parent(c)) + s(c) - w(c)` above it. It is only needed when the own
chain holds less than half of the work.

Expected pay after a reorg that orphans every block a window was mined on
(equal-work shares 10 s apart, one-minute blocks, 100-share skip, window of
3 blocks of work; "owed" is what the old branch's shares would still have
earned with no reorg; nothing is burned in any row):

| Pool share of BCH | Rule | Old-branch shares paid of owed | First new-chain shares, extra |
| --- | --- | --- | --- |
| 10% | today | chain halts | chain halts |
| 10% | old window until the new chain matures | 1.68 of 3.17 blocks (53%) | +1.49 blocks |
| 10% | new-chain work pays the gap | 0 (0%) | +3.17 blocks |
| 10% | own chain or the window's main chain | 2.80 of 3.17 (88%) | +0.38 blocks |
| 1% | main chain | 1.29 of 1.67 (77%) | +0.38 |
| 30% | main chain | 6.14 of 6.52 (94%) | +0.39 |
| 100% | main chain | 17.83 of 18.25 (98%) | +0.42 |

## Rule 2: the genesis key is never paid

It replaces `genesis-last-resort`. The genesis share keeps its place and its
work in the window, like a share off the chain, and earns nothing. A window
that pays no entry at all pays the paying share itself, as its only window
share: its own payout address, its own cuts. That happens for the share at
height 1, whose window holds genesis alone, and for a window whose every
other entry found a block that no paid chain holds.

## Rule 3: the uncle payout check

In the payout zone, a share is valid only if every uncle it names passes the
coinbase check that uncle would face as a share: the window anchored at the
uncle's parent, sized and paid by the uncle's own bitcoin header, rebuilt
into a coinbase and compared with the coinbase the uncle carries.

| Outcome for an uncle | Verdict for the nephew |
| --- | --- |
| Coinbase does not match | Consensus |
| A BCH header is missing, or a store read fails | Recoverable |
| The uncle's window reaches below what the node holds | Unresolvable (no verdict) |

Stored status is never read. Uncles credit no carried weak shares (an
uncle entry has no weak entries), so the coinbase check is the whole check
the uncle's pay rests on. Honest uncle selection (`find_uncles`) already
picks only `BlockValid` uncles, so an honest miner never trips it. It costs
one extra window rebuild per uncle named, up to 3 per share. No cache: an
uncle has one nephew on a chain (`uncle-once`), so it is checked about once.

## What is not changed

The one-minute switch. The window is sized from the nBits Bitcoin Cash
requires after the paying share's BCH prev, so at the first one-minute block
it shrinks 10 times, and the shares in it lose (30 - 3) / 2 = 13.5
one-minute block rewards, 45% of what the old window owed them. That
figure assumes equal-work shares, a steady pool hashrate and a window bounded
by its work target; a window its share cap (120,960 shares) already bounds
shrinks less. The chain is built for one-minute blocks, and chipnet started
its chain after its switch. Starting the mainnet pool after the mainnet
switch (2027-05-15 12:00 UTC, median time past 1810382400) is a launch plan,
not a rule: no code checks the date, and a chain started before it accepts
the one-time loss. There is no transition rule.

## How it ships

One flag day, like every rule change during the alpha: new rule tag
segments (`main-chain-half` after `bch-prev-1off-ticks`,
`genesis-unpaid` in place of `genesis-last-resort`, `uncle-coinbase` after
`uncle-once`), store format 15, a fresh share-chain store, a
[Rule history](rule-history.md) entry and the next porting specification
version, `sharechain-spec-3`.

## Plan

| Step | Work | State |
| --- | --- | --- |
| 1 | Issue #313, this design, the draft pull request | Done |
| 2 | Rule 1 in `pplns_window.rs` and `bch_eligibility.rs` | Done |
| 3 | Rule 2: genesis never paid; a window paying no entry pays the paying share; `NothingEligible` removed | Done |
| 4 | Rule 3: the uncle coinbase check and its verdicts | Done |
| 5 | Rule tags, store format, CHANGELOG, rule pages, porting spec and vectors | Done |
| 6 | Mainnet start after the switch: docs, and an activation height if wanted | Done |
| 7 | Evidence: a forced deep reorg on regtest before and after (`p2poolv2_tests/src/deep_reorg_regtest_test.rs`); tests, clippy, fmt | Done |
| 8 | Review, merge into `alpha`, tag the merge commit `sharechain-spec-3` | Done |
