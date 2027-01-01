# Share validation

> Ported from upstream P2Poolv2's documentation: `architecture/validation.adoc`
> in [p2poolv2/docs](https://github.com/p2poolv2/docs) at commit `623e4c1`,
> Copyright 2024-2026 P2Poolv2 Developers, MIT or Apache-2.0. Adapted to
> Bitcoin Cash by this fork; see the [port map](../upstream-port-map.md).

A share claims a proof of work and is paid for it. Every node validates every
share it adds to its share chain, so that no proof of work is paid twice:
without these checks a node could reuse one proof of work in several shares
and collect several payouts for the same work. Nodes also check each share's
transactions and timestamp, which makes the share chain's transactions
verifiable.

These are share-chain rules. BCHN never sees them, and none of them changes
what Bitcoin Cash accepts as a block. The code is
`p2poolv2_lib/src/shares/validation/mod.rs`; the order in which a node runs
the checks is in
[Share processing pipeline](../architecture/share-processing-pipeline.md).
Each check below is stated briefly; the linked page holds the rule.

## The proof of work meets the share difficulty

A share's declared target must equal the target ASERT computes from its
ancestors, and its hash must meet it; on Bitcoin Cash that is its declared
minimum, and its own target may be harder within the difficulty band below.
On Bitcoin Cash the share chain's ASERT is BCH's own integer formula
(aserti3-2d), anchored at each share's parent rather than at genesis (plan
decision 12; see [Share difficulty: ASERT](../difficulty_adjustment/asert.md)).
A target may never be easier than the chain's ceiling: `MAX_POOL_TARGET` on
Bitcoin, and on Bitcoin Cash the former mini chain's ceiling, 256 times
easier.

### The difficulty band (Bitcoin Cash)

A Bitcoin Cash share may be harder than its minimum, up to its band cap `C`,
never easier ([Share chain redesign](small-miners-design.md#2-difficulty-band);
`shares/band.rs`). Its header carries, committed:

- `asert_bits`, the share's minimum `T_asert`, which must equal the target
  ASERT computes from the parent; the next share's ASERT is anchored at it;
- `band_cap`, `C` in units of 1/1024, which must equal one step from the
  parent's (`next_band_cap`), between 1 and 64;
- `wanted_bits`, a signal only: a share is never refused for it.

The share's own target `T` must satisfy `T_asert / C <= T <= T_asert`,
compared exactly on the 256-bit targets (the lower bound as
`T * band_cap >= T_asert * 1024`), and its hash must meet `T`. Its weight in
the window and its work in fork choice are its exact work,
`2^256 / (T + 1)`.

The header also carries the weak ratio `weak_ratio`, which must equal one
step from the parent's (`next_weak_ratio` in `shares/weak.rs`; 32 at
genesis; [the step](small-miners-design.md#6-weak-shares-that-follow-the-asks)).
Full validation, header sync and block receipt check the band and the weak
ratio from the parent's header alone. From share version 2 on they also
refuse a share whose `bits` or `wanted_bits` is not the canonical compact form
of a target above zero (`shares/canonical_compact.rs`). Version 1 takes other
forms: one target could be written in several ways, and a `wanted_bits` with
the sign bit set read as the hardest target there is and moved the next cap
up by the largest step. Bitcoin shares carry neither, and
their target must equal the computed one.

### The payout level (Bitcoin Cash)

A Bitcoin Cash share header carries `payout_level`, its miner's level `k`,
one byte committed under tag `0x25`. A header outside 1 to 7 does not
decode, so header sync, block receipt and the store all refuse it before any
other check. Which level a miner uses is its own and its node's choice; the
coinbase rebuild below checks the draw it leads to
([Share chain redesign](small-miners-design.md#4-payout-levels)). Bitcoin
shares carry no level.

### The coinbase limit (Bitcoin Cash)

A Stratum V1 device takes the whole coinbase of a job and has little room for
it, while the coinbase grows by 34 bytes with every miner it pays. From share
version 3 on a share may therefore say how long its own coinbase may be, and
the payees that do not fit are paid through the payout tree, as in a token
share ([Pool size](pool-size.md#a-shares-own-limit)).

The limit is a code from 0 to 31 in the same byte as the payout level: the
level takes the low three bits, the code the five above. Code 0 is no limit,
the normal case, and leaves the byte what it is in version 2. Code `c` above 0
is `(4 + (c - 1) % 4) * 125 * 2^((c - 1) / 4)` bytes, divisions rounded down:
500, 625, 750, 875, 1,000, 1,250 and so on up to 96,000
(`shares/coinbase_limit.rs`). A share of version 1 or 2 with a code above 0
does not decode, as before version 3 existed.

Every share may set any limit, or none. A node checks only that the coinbase
is the one the limit leads to.

Share headers carry everything needed to check the target, but only once all
of a header's ancestors are known. During the first sync a node therefore
checks proof of work in order, after the headers have arrived; in normal
operation it waits for any missing ancestor.

## Timestamp limits

ASERT sets difficulty from share times and heights, so miners must not be
able to move timestamps to make their shares easier. A share's time must be
later than the median of its 11 ancestors' times (`MTP_WINDOW`) and at most
120 seconds ahead of the node's clock (`MAX_FUTURE_TIME_SECS`). Header sync
applies the same limits. A share too far ahead is refused for now, never
marked invalid: the verdict depends on the clock of the node, so the share is
accepted when offered again once its time has come. The peer that sent it
stays connected, since its clock may only run a little fast, unless the
share also fails another header check or its proof-of-work binding. Keep
the node's clock synced ([Requirements](../requirements.md#the-p2poolv2-node)).

## One proof of work, one share

No two shares can use the same Bitcoin Cash proof of work. Each share commits
to its header fields inside the Bitcoin Cash coinbase that the hashed header
commits to, so a header with proof of work fits only the share header it
commits to. See [Share commitments](share-commitments.md).

## Token shares pass the ASERT header check

A Bitcoin Cash share whose merge-mining commitment is not the exact empty
one is a token share. Its Bitcoin Cash header's nBits must be within the
band agreed with Pickaxe around what BCH's aserti3-2d gives at the
coinbase's height: from half to 1.05 times the computed target on mainnet,
from an eighth to 8 times, or the proof-of-work limit, on chipnet. Full
validation runs this check with the ticks of the known block the share builds
on. A token share of version 1 is also checked on arrival, by the network's
pinned switch heights; one of version 2 or newer is not, since only the known
block says whether the network has switched to one-minute blocks. A node
builds no token job its peers would refuse.
Regtest skips it, and no-token shares are never checked: BCHN alone judges
their blocks. See
[Auxiliary work proofs](../bch-auxpow.md#the-asert-header-check).

## The body matches the header

The share block hash covers the header and not the body, so a peer could pair
a valid header with an altered body. Before it stores a share, a node checks
the body against the header using the share alone:

1. Each non-coinbase share transaction appears once, and together they give
   the share transaction root the header's coinbase proof carries. Repeats
   are refused because a merkle tree pairs the last node of an odd level
   with itself, so a repeated last transaction leaves the root unchanged
   (CVE-2012-2459). On Bitcoin Cash none of them carries witness data
   (`validate_body_matches_header`): txid must equal wtxid, so a
   witness-stuffed copy cannot replace a stored transaction.
2. The share coinbase is exactly the one the header implies.
3. The Bitcoin Cash coinbase has the transaction id the coinbase proof gives,
   and carries no witness.
4. On Bitcoin Cash, the carried weak shares are the ones the header commits:
   as many as its weak count, no proof-of-work hash twice, and the merkle
   root of their whole encodings, hashed with their summary, equal to its
   weak root. A body served after the weak shares were pruned carries that
   merkle root and the summary instead, and passes when the two hash to the
   weak root ([Pruning](../architecture/pruning.md), "Weak Shares").

A separate rule needs no context and is not a bad-copy check: no share
transaction after index 0 may be coinbase-shaped
(`validate_coinbase_only_at_index_zero`). It runs on arrival and in both
validation tiers, so a share that breaks it is Invalid at any depth,
including below the payout depth.

A body that fails is a bad copy, not a bad share: the node discards it and
goes on fetching the share, from another peer if the one it asked sent the bad
copy. A bad copy never ends a fetch. Once a body passes, the proof of
work fixes it, and any later failure rejects the share. That holds only
because the header fixes every part of the body a later check reads, each
carried weak share's every byte and their summary included
([Share commitments](share-commitments.md)).

## Uncles follow the rules

Uncles are paid, so they pass the same checks as every share, plus:

- a share names at most 3 uncles (`MAX_UNCLES`);
- each uncle is at most 3 shares below the share that names it
  (`MAX_UNCLES_DEPTH`);
- an uncle may have only one nephew on a chain: a share may not name an
  uncle that one of its ancestors already names. Without this, an uncle
  named twice would be paid twice. On Bitcoin Cash this rule is tagged
  `uncle-once` in the protocol strings;
- on Bitcoin Cash, in the payout zone, each uncle passes the coinbase check
  it would face as a share: its window anchored at its own parent and paid
  by its own bitcoin header, rebuilt into the coinbase it carries. A share
  naming an uncle whose coinbase does not match is invalid. A node never
  reads the uncle's stored status for this, since when a node marks a share
  `Invalid` depends on that node, and two nodes would judge the nephew
  differently. The check reads the uncle's header, coinbase and merkle
  branch, not its share transactions: the commitment takes their root from
  the uncle's coinbase proof. This rule is tagged `uncle-coinbase`.

How uncles are paid is on [PPLNS accounting](pplns-accounting.md#uncles).

On Bitcoin uncles also count when a node picks the best chain: a chain's
work is the work of its shares plus the work of every uncle they name, each
uncle counted once (from upstream P2Poolv2, commit 604fe3ce). On Bitcoin
Cash a chain's work is its own shares' work only (`own-work`). Counting
uncle work let a fork mined in private name the public chain's shares as
uncles and gain their whole work at every height, while the share chain's
ASERT made the fork's own shares as light as its hashrate was small, so a
fraction of a percent of all hashrate outgrew the public chain within the
reorg limit. Uncles are paid all the same. Neither rule makes a share valid
or invalid.

A node checks a share's uncles against the rules above before it organises
the header, in header sync and block receipt too: on Bitcoin the header
adds its uncles' work as soon as it is organised, and on either chain a
header that breaks the rules must not become a candidate.

On Bitcoin Cash, in the payout zone, full validation also holds an uncle's
header to the rules it would face as a share and that need the store, where
the share or the uncle follows version 2 or newer: the share-version vote and,
for an uncle of version 2 or newer, the token check against its own known block
(`validate_uncle_headers`). During header sync an uncle arrives before the share that names it, since nodes send
headers height by height and an uncle is lower than its nephew.

## Weak shares follow the rules (Bitcoin Cash)

A Bitcoin Cash share may carry weak shares: easier proofs of work on jobs at
the minimum, each known by its proof-of-work hash
([Share chain redesign](small-miners-design.md#3-weak-shares);
`shares/weak.rs`, `shares/validation/weak_shares.rs`). A carried weak share
must:

1. be on a job at the minimum: its `bits` is its parent's `T_asert`;
2. meet its parent's weak target, `min(T_asert(parent) * R(parent),
   ceiling)`, and miss its own `bits`;
3. have a coinbase that, rebuilt as the node would build a share's on that
   parent, folds up its branch to its header's merkle root;
4. pass every header rule a full share passes but the share target, its
   time at most 120 seconds after its carrier's;
5. have a parent 1 to 48 shares below the carrier (`WEAK_DEPTH`), and a
   proof-of-work hash that no share, uncle or weak share credited on the
   carrier's chain has.

A share carries at most 640 weak shares (`WEAK_CAP`) in 960 KiB
(`WEAK_BYTES`), and more than 64 (`WEAK_IDLE_CAP`) only while more than one
in 64 of them ask; its header commits their ratio, count, asking count and
root under tag `0x26`. A header breaking the cap does not decode, wherever a
header is read. Full validation checks rules 1, 2, 4 and 5 with the share's
other parallel checks, and rule 3 with its own coinbase check. Weak work
does not count in fork choice, so header sync does not read weak shares. A
node checks a weak share a peer relays against rules 1 to 4 before it keeps
or relays it. Apart from the time limit, those rules read only the weak share
and what its parent and its BCH prev fix, so a node remembers that a weak
share passed them and does not check it again inside the share that carries it
(`shares/validation/weak_shares/passed.rs`). BCHN never sees weak shares.

## Bitcoin Cash payouts follow the PPLNS window

Every Bitcoin Cash coinbase a share carries must pay the share chain's PPLNS
window. The node rebuilds the whole coinbase from its own copy of the window,
anchored at the share's parent, and compares it with the coinbase the share
carries. The rebuild covers:

- the donation and the operator fee, each at most 10,000 basis points, and
  on Bitcoin Cash each at most 10% (1,000 basis points) with no combined
  cap. Only the rates are checked: the donation pays whatever address the
  share header carries, which each node sets in `donation_address`, as on
  upstream P2Poolv2 (`donation-any-address`, 2026-12-17; before it every
  Bitcoin Cash donation had to pay one built-in key);
- the window itself ([PPLNS accounting](pplns-accounting.md));
- who is paid: on Bitcoin Cash the holder of each share's payout right
  ([Trading shares for BCH](../atomic-swap/bch-share-trading.md#payout-rights));
- the payout level draw
  ([Coinbase payouts](../payouts/coinbase.md#payout-levels));
- output 0, the merge-mining v2 commitment, rebuilt byte for byte from
  `pool_merge_mining` on a pool-built token share, `bch_coinbase` on a Job
  Declaration share, or the exact empty commitment; only its format is
  checked, never the tokens behind it
  ([Auxiliary work proofs](../bch-auxpow.md));
- no SegWit: a Bitcoin Cash coinbase that carries a BIP141 witness
  commitment output is invalid;
- how the payouts become outputs: the hybrid payout of plan decision 14,
  every payee paid directly within the share's coinbase limit (1,000,000
  bytes, 3,072 for a token share, or the share's own when that is lower:
  [The coinbase limit](#the-coinbase-limit-bitcoin-cash)) and the rest
  through one payout tree
  output, whose tree the node rebuilds too; payee, donation and fee scripts
  must be P2PKH, P2SH20 or P2SH32
  ([Hybrid payouts](../architecture/bch-hybrid-payouts.md)).

A share whose coinbase pays anyone a different amount is invalid.

Payouts from the share chain are Bitcoin Cash coinbase outputs. Bitcoin Cash
itself makes them spendable after 60,000 ticks (CHIP-2025-03): 100
ten-minute blocks, or 1,000 one-minute blocks once a network switches
(`BCH_COINBASE_MATURITY_TICKS`, `p2poolv2_lib/src/shares/bch_asert.rs`); the
share chain adds no wait of its own to them.

## Share transactions are valid

Every share transaction, the share coinbase included, must be valid in the
value it spends, its scripts and the outputs it spends. As on Bitcoin Cash,
nodes check for double spends and for inputs worth at least the outputs, so
no one creates share units from nothing. On Bitcoin Cash, scripts, outputs
and finality follow [Share transactions](transactions.md#rules), and:

- a share coinbase output can be spent once it is 100 shares deep, and no
  output once the coinbase it descends from is more than 121,063 shares
  deep (`BCH_PAYOUT_DEPTH`; [Spending share outputs](spending-outputs.md));
- a share holds at most 100 transactions (`TXS_COUNT_LIMIT`) and 200 KiB of
  share transactions (`BLOCK_TXS_SIZE_LIMIT`), and the Bitcoin Cash coinbase
  it carries is at most 1,000,000 bytes, BCH's `MAX_TX_SIZE`
  (`BCH_SHARE_BODY_SIZE_LIMIT`, 1,204,800 bytes in all);
- the share transactions execute at most 3,000 SigChecks each
  (`MAX_TX_SIGCHECKS`, BCH consensus) and 1,452 in all
  (`BCH_MAX_SHARE_SIGCHECKS`: 200 KiB at BCH's one SigCheck per 141 bytes).
  Each accepted input runs exactly one signature check; outputs and the
  coinbase count none. This replaced Bitcoin's BIP141 sigop cost.

## Share versions follow a vote

Every Bitcoin Cash share says which share-chain rule version it follows and
which version its node desires (the newest it implements). This lets a later
rule change activate on the live chain by a vote of the miners' work, as P2Pool
v1 did, instead of a flag day on a fresh chain (lessons V17;
`shares/share_version.rs`):

- A share's version is its parent's, or one more than its parent's when at
  least 60% of the work in the vote span desires that version or a newer
  one. The vote span is the oldest tenth of the 25,920 shares (three days)
  below the parent: the shares from 23,328 to 25,920 below it. A switch
  needs a parent at least 25,920 shares high. Work is each share's own,
  from its share target; uncles are not counted.
- A version is never lowered, a share may not desire a version older than
  its own, and a node refuses a share following a version newer than it
  implements: its operator must upgrade.
- A node produces the next version only once 95% of the vote span's work
  desires it (node policy, not a rule), so the switch comes after nearly
  everyone has upgraded.

The version is part of the share header and of the share commitment, so the
proof of work binds it, and of the Job Declaration token. Bitcoin shares
carry no version.

A share chain starts at version 1. Version 2 is the first a vote can switch
to, and changes three rules:

1. the window's main chain is paid only with more than half of the window's
   work ([Mining on the current chain](current-chain.md));
2. `bits` and `wanted_bits` are canonical compact targets
   ([The difficulty band](#the-difficulty-band-bitcoin-cash));
3. a token share is checked by the known block it builds on, not by pinned
   switch heights ([Token shares](#token-shares-pass-the-asert-header-check)).

Version 3 adds one rule to those: a share may limit the length of its own
coinbase ([The coinbase limit](#the-coinbase-limit-bitcoin-cash)). Version 4
adds another: a share may carry transactions that their owner signed as a line
of text ([Moving shares by signing a line of text](signed-lines.md)). A chain
moves up one version at a time. A desire for version 4 counts as one for
versions 2 and 3 too, so a chain at version 1 whose miners desire 4 passes
through both on the way.

Every share, uncle and weak share is held to the rules of the version in its
own header, whenever it is checked. Bitcoin Cash nodes see none of this: a
version 2 block is an ordinary Bitcoin Cash block.

For a share of version 2 or newer the vote is checked before the share is
stored, relayed or served, in header sync and block receipt as well as in
full validation. A node disconnects a peer that pushes it a share of a
version it does not implement, so a node that passed on a share switching
without the votes would lose every peer still on the old version. A version 1
share is checked in full validation only, as nodes without version 2 do, so
both agree on which shares they store until the vote carries.

Operators vote by upgrading: a node's shares desire the newest version its
binary implements, with nothing to configure. The upgrade watch
(`node/upgrade_watch.rs`) tells an operator who has not upgraded, without
changing what the node validates. It counts the votes of the newest 2,592
shares and of the vote span every minute, and reports a stage:
`available` (some recent work desires a newer version), `expected` (60% of
recent work does: the switch can come in about three days), `imminent` (60%
of the vote span does: the switch can come at any share) or `behind` (a
share following a newer version arrived in the last hour and was refused).
The stage shows as a banner on every dashboard page, as one log line per
change, and at `/share_version`. A rule the vote activates keeps the
protocol string, so nodes on both versions peer while it runs; a test pins
the rule tag per share version (`RULE_TAG_BY_SHARE_VERSION`).

## Mining on the current chain

A coinbase pays a share only if the Bitcoin Cash block the share builds on
sits on the paying share's chain, or one block off it, and the paying share's
BCH prev sizes the window. While the paying share's own chain holds less than
half of the window's work, the coinbase also pays the work on the window's
main chain, the chain with the most of that work on it; from share version 2
on only when that is more than half. Genesis is never paid; when a
window pays no entry at all, the block pays the paying share itself with its
own address and cuts. A share that builds on the all-zero hash without being
the chain's first share is invalid; a share whose window places work on a
BCH block the node does not know yet waits, `Recoverable`. See
[Mining on the current chain](current-chain.md).

## Bitcoin Cash blocks are not validated

Nodes do not validate the contents of the Bitcoin Cash block a share builds
on. They check the proof of work in the header the share carries, and they
check the Bitcoin Cash coinbase in full: each share carries the coinbase and
its merkle branch, so a node can check the share commitment and compare the
payouts with its own window. Validating whole blocks would slow share relay,
raise the uncle rate, and so lower the number of nodes the pool can serve.

What does get checked against BCHN:

- a node's own templates come from its own BCHN, or from a Template Provider
  it chose, and are checked before use (canonical transaction order, no
  witness data, target and bits);
- a miner's declared Full-Template job is checked by the node's BCHN as a
  block proposal before any share is accepted on it; a Coinbase-Only job
  hides its transactions and cannot be
  ([Job Declaration](../bch-job-declaration.md)).

A found block that turns out invalid is rejected by BCHN and every other
Bitcoin Cash node, and its finder loses the block. Its share earns nothing
either: a coinbase pays a share that found a block only when the paying
chain holds that block
([A share that found a block](current-chain.md#a-share-that-found-a-block)).
[Known attacks](../known-attacks.md) covers the withholding that remains.

## How deep validation goes

Shares within `BCH_PAYOUT_DEPTH` (121,063 shares) of the tip are fully validated:
every share a coinbase near the tip can pay. Deeper shares, met while a new
node syncs, get every check above except the payout, uncle-body and share
transaction checks (`is_within_payout_depth`, `validate_below_pplns_depth`).
The coinbase-at-index-0 rule is the exception among transaction rules: it
runs at every depth.

A check that cannot be decided is never a verdict. A share whose parent or
uncle has not arrived waits for it. A share whose PPLNS window reaches below
what this node still holds is dropped without a verdict, because another
node holding more may judge it valid.
