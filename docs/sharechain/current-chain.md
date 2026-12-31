# Mining on the current chain

> Ported from upstream P2Poolv2's documentation:
> `architecture/bitcoin_chain_validation.adoc` in
> [p2poolv2/docs](https://github.com/p2poolv2/docs) at commit `623e4c1`,
> Copyright 2024-2026 P2Poolv2 Developers, MIT or Apache-2.0. Adapted to
> Bitcoin Cash by this fork; see the [port map](../upstream-port-map.md).

Upstream designed this defense for Bitcoin; this fork builds it for Bitcoin
Cash ([Requirements](../requirements.md#functional)). It is a share-chain
rule, carried in the protocol strings as `bch-prev-1off-ticks` (known headers
carry their one-minute-block ticks, see
[One-minute blocks](#one-minute-blocks)); earlier segments are in
[Rule history](rule-history.md). The parts:

- the header check (`p2poolv2_lib/src/shares/bch_headers.rs`), which
  requires each header's exact aserti3-2d nBits from its known parent;
- the store of known headers (`p2poolv2_lib/src/store/bch_headers.rs`),
  which a worker fills from the node's own BCHN
  (`p2poolv2_lib/src/node/bch_header_feeder.rs`): every 5 seconds it walks
  back from BCHN's best block to a known header, a new node first learns
  about 58 days of headers counted in ticks (8,400 ten-minute or 84,000
  one-minute blocks, stored in chunks from the tip down, before the node
  dials peers), and each new template's previous block is learned before
  jobs are built on it;
- carried headers (`p2poolv2_lib/src/shares/bch_carried_headers.rs`): share
  messages carry the BCH headers a receiver needs, for each share and each
  weak share in a share's body;
- the known BCH prev: a node stores a peer's share body only once it knows
  the share's BCH prev, and a share in the payout zone with an unknown BCH
  prev is `Recoverable` until its header arrives. Share headers, and so fork
  choice, never wait on it;
- the payout rule
  (`p2poolv2_lib/src/accounting/payout/sharechain_pplns/bch_eligibility.rs`),
  which also pays a share that found a block only when the paying chain
  holds that block (`found-block-on-chain`, see
  [A share that found a block](#a-share-that-found-a-block)).

This page explains the attack, the design, and what it needs on Bitcoin
Cash. The full design, with its formal model and this fork's deviations, is
[Mine on the current Bitcoin chain](../architecture/mine-on-bitcoin-chain.md).

## The hostile fork attack

A hostile fork starts when a group of miners splits from the Bitcoin Cash
chain and mines its own branch. If those miners also run P2Poolv2, they can
point each share's header at a block on their fork. Unless a rule withholds
payment for such shares, they join the share chain like any other and gain
PPLNS weight.

The attack then pays twice. When an honest share finds a Bitcoin Cash block,
its coinbase pays every share in its window, the fork's shares included. The
fork's miners earn BCH on the main chain for work that attacks it, and keep
whatever their fork earns. P2Poolv2 would subsidize the attack.

```text
Bitcoin Cash:  100 <- 101 <- 102 <- 103 <- 104 <- 105 (found by share S)
                       ^
Hostile fork:          +---- H102 <- H103 <- H104

Share chain:   1  <- 2  <- 3    <- 4  <- 5    <- 6  <- 7    <- S
builds on:     101   102   H102    103   H103    104   H104    104

Without the rule, S's coinbase pays shares 3, 5 and 7 for hostile work.
```

## The defense

A coinbase pays a share only for work on the Bitcoin Cash chain that the paying
block extends, give or take one block. Work on a made-up block earns nothing,
work on a block that lost an orphan race still earns, and miners on a hostile
fork earn on the main chain for at most the fork's first two blocks.

Every share names the block it builds on: the previous block hash in its
Bitcoin Cash header, here called the share's **BCH prev**. The design has
three parts:

- **Payout rule.** A coinbase pays a share in its window only if that share's
  BCH prev is on the paying share's chain (the chain ending at the paying
  share's own BCH prev) or one block off it. Every node rebuilds every
  coinbase, so this is a share validity rule.
- **Carried headers.** A share carries the Bitcoin Cash headers a receiver
  needs to place its BCH prev: none when it builds on the same block as its
  parent, one after a new block, and the path back to the fork point after a
  reorg. They travel beside the share header, and the proof of work already
  commits to them through the BCH prev. A share's body also brings the
  headers each weak share it carries needs, as far as the message has room
  after the share's own: a weak share may be mined on a block that lost an
  orphan race, with no share on it, and a node that never had that block
  learns it from no other message. Which headers travel is node behaviour,
  not a rule.
- **Known BCH prev.** A node accepts a share only once it knows the header of
  the share's BCH prev; until then it waits for the headers. A share on a
  made-up block never gets a header, so no node accepts it.

| BCH prev, relative to the paying chain | Paid | Examples |
|---|---|---|
| On it | yes | ordinary shares |
| One block off it | yes | a block that lost an orphan race; a hostile fork's first block |
| Two or more blocks off it | no | a hostile fork's later blocks |
| Unknown | never in a window | the node never accepts the share |

Eligibility is measured from the paying share's BCH prev, never from a node's
own BCHN tip, so every node that knows the same headers rebuilds the same
coinbase. A node that lacks a header inside the paying chain
(above the lowest BCH prev the window needs) does not pay from the shorter
chain it can see: it waits for the header and checks the share again later
(`UnknownBchPrev`, recoverable), since a short chain would pay fewer shares
than a node with every header pays. An ineligible share keeps its place in the window and earns
nothing. An ineligible uncle earns nothing and its nephew no bonus for it.

On Bitcoin Cash the paying share's BCH prev also sizes the window. The window
holds three expected blocks' worth of work
([PPLNS accounting](pplns-accounting.md)), and one block's worth is the
difficulty Bitcoin Cash requires of the block after the paying share's BCH
prev, which every node computes from that known header. Before this rule it
was the nBits the paying share's header claims, which only a found block has
to get right. The test networks' minimum-difficulty rule is left out, so a late
chipnet block does not shrink the window.

When the work the paying share's own chain pays (on that chain or one block
off it) is less than half of the window's work, the coinbase also pays the
work on the window's **main chain**: of the chains ending at the BCH prev of
a window share, uncle or weak share, the one with the most of the window's
work on it (on a tie the higher tip, then the tip whose hash is smaller in
internal byte order). An entry's work is its base weight at its own BCH prev,
before the uncle split and cuts. After a Bitcoin Cash reorg that orphans
every block the window was mined on, the new chain's first blocks so pay the
work done before it rather than no one, until the new chain holds half of the
window. In share version 1 the main chain is the one with the most work, not
necessarily more than half: with the window's work on two chains a hostile fork is paid this
way only with a majority that could rewrite the share chain itself, but with
the work split over three or more chains the fork with the most work is paid
below half. A share built on an old block pays the main chain too, and is
valid: mining on an old block earns what mining on the current one earns and
finds no block the chain keeps. Design and numbers: [Payouts that survive a
deep reorg](reorg-safe-payouts-design.md).

**From share version 2 on the main chain needs a majority.** A paying share
that follows version 2 pays the main chain only when that chain holds more
than half of the window's work; exactly half is not enough. Otherwise it
pays its own chain alone, or itself when nothing in the window is on its own
chain. So a fork that most of the pool did not mine on is never paid by
another chain's block, however many chains the work is split over. With the
work on two chains both versions pay the same: a paying chain with less than
half leaves the other more than half. The cost falls on a rare case: after a
deep reorg that also splits the old work over three or more chains, none
with a majority, the old work is not paid by the new chain. Only the paying
share's version picks the rule. The vote that moves the chain to version 2
is under [Share validation](validation.md#share-versions-follow-a-vote).

The chain's first share, genesis, builds on the all-zero hash, mines nothing, and
names a NUMS key (`shares::bch_genesis`) whose derivation is not published.
Genesis is never paid (`genesis-unpaid`): it keeps its place and its work in
the window, like a share off the chain, and earns nothing. Any other share
whose BCH prev is the all-zero hash is invalid. A window that still pays no
entry at all pays the paying share itself, with its own payout address and
cuts. That happens for the share at height 1, whose window holds genesis
alone, and for a window whose every other entry found a block no paid chain
holds. Nothing is burned and no share is refused for it. Since such a block
pays the miner of the share that carries it, the job builder gives each
payout address its own coinbase.

## A share that found a block

A share found a block when its hash meets the nBits Bitcoin Cash requires of
a block on its BCH prev. That block sits one height above the share's BCH
prev, and a coinbase pays the share only if the paying chain holds it there
(`found-block-on-chain`):

| The block the share found | Paid | When |
|---|---|---|
| On the paying chain | yes | it was broadcast, valid, and the paying block builds on it |
| Beside a block on the paying chain, or beside the paying block | no | it lost an orphan race |
| Never on any chain | no | it was withheld, or its transactions made it invalid |

The nBits are the ones the header check requires after the share's known BCH
prev, not the ones in the share's own header. Bitcoin Cash checks only a
found block's nBits, so a miner who writes harder nBits, which its hash
misses, makes the block invalid without escaping the rule.

The share keeps its place and its work in the window and earns nothing, like
a share off the chain. An uncle whose block is not on the chain earns nothing,
and its nephew no bonus for it. A coinbase built on the found block's own BCH
prev, before the found block reaches it, leaves the finder out; such a block
would compete with the found one. Every block built after the found block
pays its share. Weak shares never find a block on mainnet: a weak share
misses its own share target, the minimum, which is far easier there than
Bitcoin Cash's.

Without the rule a share earned whether or not its block ever reached the
chain. A miner on its own node could publish a winning share and never
broadcast the block, and a Coinbase-Only Job Declaration client, the only
one able to broadcast its block (SV2 specification 6.3.1), could withhold
it or make it invalid with transactions the node never sees, and still be
credited. With the rule each loses that share's credit on every node, which
leaves them where a miner who never sends a winning share is: no pool can
stop that, and it costs the withholder its own reward. So a node takes
Coinbase-Only from every miner ([Job Declaration](../bch-job-declaration.md#coinbase-only-for-every-miner)).

## Why not reject stale work instead

Tying share validity to the local node's tip fails: nodes see new blocks at
different times and their share chains would split; a reorg would invalidate
honest shares mined on the losing block; a share mined just before a new
block looks the same as one mined on an old block on purpose; and accepting
shares within a few blocks of the tip pays a hostile fork for those blocks.
The payout rule moves the decision from accepting a share to paying it, so all
nodes hold the same shares.

## What Bitcoin Cash needs

Each node checks carried headers itself, without asking BCHN:

- **The header links** to a header the node already knows.
- **Its hash meets its bits, and its bits are exactly what Bitcoin Cash
  requires.** Upstream checks Bitcoin's 2,016-block retarget with
  rust-bitcoin. Bitcoin Cash sets every block's bits with aserti3-2d, from a
  fixed anchor block and the parent's height and timestamp, with a two-day
  half-life on mainnet
  ([specification](https://upgradespecs.bitcoincashnode.org/2020-11-15-asert/)).
  On chipnet and the other test networks, a block whose time is more than
  twice its interval after its parent's (20 minutes for a ten-minute block,
  2 for a one-minute block) uses the minimum difficulty. This fork checks it
  with its own Rust aserti3-2d validator and each network's anchor, the same
  integer formula the share chain uses for its own targets
  ([Share difficulty: ASERT](../difficulty_adjustment/asert.md)). Scalenet
  has no anchor here, so its headers are checked for links, proof of work and
  time only, and its windows are sized by the claimed nBits.
- **Its timestamp** is no later than the latest time BCHN allows a block on
  its parent at the node's clock (`max_block_time`). Before CHIP-2025-03
  that is two hours ahead (`MAX_FUTURE_BLOCK_TIME` in BCHN's `src/chain.h`).
  Once the parent has a one-minute next interval it is twelve minutes
  ahead, except while the parent's median time past is itself more than
  twelve minutes ahead (blocks dated up to two hours ahead before
  activation can push it there): then it is one second past that median,
  at most two hours ahead, so the chain can move on. Under aserti3-2d every
  block's bits depend on timestamps, so without this limit a fake branch
  could pick times that ease its bits. A header refused for its time is
  not marked bad: node clocks differ, and it passes once the clock catches
  up, as in BCHN.

A header that passes cost a full block of real proof of work. Upstream's
design keeps about 8,400 headers; this fork's node keeps about 58 days,
counted in ticks (above), and adds the carried headers that pass.

BCHN's finalization helps but does not replace the rule. By default BCHN
refuses a reorg deeper than 6,000 ticks (`-maxreorgticks`, 10 ten-minute or
100 one-minute blocks), and finalizes a block only once it has known the
block's header for two hours (`-finalizationdelay`), so with one-minute blocks
about 120 blocks stay open to a reorg. That limits how long a hostile fork can
stay competitive for the node's own BCHN. It says nothing about which block a
peer's share builds on. The node uses the same depth,
`BCHN_FINALIZATION_TICKS` (`lib/shares/bch_asert.rs`), to stop rechecking a
found pool block and for how long the out-of-band service remembers what a
block mined.

## One-minute blocks

Bitcoin Cash moves to one-minute blocks with CHIP-2025-03: chipnet on
2026-11-15 (block 332,450 is its last ten-minute block), mainnet, testnet,
scalenet and regtest at median time past 1810382400 (2027-05-15 12:00 UTC).
A block's **ticks** are the sum of the target intervals up to it. ASERT
counts ticks from its anchor and gives a one-minute block a target ten times
easier, and the test networks' minimum-difficulty gap is twice the new
block's interval.

Each known header carries its ticks and the interval of a block built on it,
as BCHN keeps them in its block index:

- its ticks are its parent's ticks plus its parent's next interval;
- its next interval is 60 once its own median time past (it and its ten
  ancestors) has reached the network's activation time, else 600. The
  networks' switches are a list of timed switches, each an interval the CHIP
  allows.

A header gets them when it becomes known: from the node's own BCHN, or from a
peer after the header check, from its known parent and ancestors. So every
node that knows a branch gives its blocks the same values, and the nBits it
requires of a header, the nBits that size a window and a token share's ASERT
band follow the branch, also across a reorg onto a branch that switched at
another block. Where fewer than ten ancestors are known, as for the oldest
headers of a new store, the network's pinned activation block answers by
height (chipnet's is 332,450, and the tests check that the median-time-past
rule switches there); mainnet's has no pin, as its switch block does not
exist yet.

Token shares follow the known headers too. A token share that follows share
version 2 is checked with the ticks of the block it builds on, once that
block is known, and with no pin, so the mainnet switch needs no new release.
In version 1 the header gate, which reads no store, also checks a token share
by the pins and refuses one built after an unpinned switch. A mainnet share
chain starts at version 1 and can move to version 2 only 25,920 shares, about
three days, after its first share; until then its nodes hand out jobs without
tokens after the switch.

The Bitcoin Cash mainnet share chain is planned to start after the
2027-05-15 12:00 UTC switch (`median time past 1810382400`), so that no
mainnet share chain crosses it. This is a launch plan; no code checks the
date. Crossing the switch cuts the work that sizes the PPLNS window 10 times
in one block. For equal-work shares, a steady pool and a window bounded by
that work rather than its share cap, the shares in the pre-switch window
lose about 45% of what it owed them (13.5 one-minute block rewards)
([Reorg-safe payouts design](reorg-safe-payouts-design.md#what-is-not-changed)).

The node's own BCHN reports `ticks`, `target_time` and `next_target_time`
for its blocks. A new store's first walk counts ticks down from the tip's
reported ticks, once they fit the walked blocks' heights and nBits;
everywhere else the reports only cross-check P2Pool's own values, and a
disagreement is logged as an error, never followed. Reported ticks that no
block at that height can have, outside 1 to 600 for each block up to it, are
logged and count as not reported. The values live in the store (format 12)
rather than being learned from BCHN while running, so nodes that started at
different times, restarted or reorged cannot require different nBits of one
header and split the share chain.

## What it costs

- A hostile fork earns for about two block intervals of its hashrate each time
  it starts.
- Header-only work one block off the paying chain earns, at the cost of a
  full block of proof of work.
- Shares on the second block of a losing two-block orphan race earn nothing;
  such races are rare.
- A share whose own block loses an orphan race earns nothing in later
  payouts. Two P2Pool blocks at one height are rare on mainnet. On a test
  network's minimum-difficulty blocks, and on regtest, where nearly every
  share meets the target, a share mined before the node's template moves on
  to a block just found finds a competing block and earns nothing.
- Payout variance rises during a fork war.

Still run your own BCHN, or a Template Provider you trust, and keep it well
connected ([Known attacks](../known-attacks.md)): your templates choose the
chain your shares and coinbases pay.
