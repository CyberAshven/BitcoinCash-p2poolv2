# Stratum server and vardiff

> Ported from upstream P2Poolv2's documentation: `stratum.adoc` and
> `pool_difficulty_adjustment.adoc` in
> [p2poolv2/docs](https://github.com/p2poolv2/docs) at commit `623e4c1`,
> Copyright 2024-2026 P2Poolv2 Developers, MIT or Apache-2.0. Adapted to
> Bitcoin Cash by this fork; see the [port map](upstream-port-map.md).

Each P2Poolv2 node has its own Stratum server. It turns Bitcoin Cash block
templates into work for the mining rigs and keeps each rig at a target share
rate.

The server follows CKPool's parameters: one share about every 3.3 seconds
per rig, and CKPool's vardiff algorithm, which years of use have tested. It
is written in Rust in `p2poolv2_lib/src/stratum/`. Miners connect over
Stratum V2 only, on `sv2_port`, which every node requires. The node refuses
the Stratum V1 settings (`port`, `tls_port`, `tls_cert_path`,
`tls_key_path`) on every chain and network, test networks included, and
names the setting to remove.

Why Stratum V2 only: Stratum V1 sends logins, payout addresses and jobs in
plain text, so anyone on the path can read or change where a miner's work
pays; Stratum V2 encrypts with the Noise handshake against the operator's
pinned authority key. Stratum V1 also gives the miner no say in the block's
transactions, which Stratum V2's Job Declaration does
([bch-job-declaration.md](bch-job-declaration.md)). A Stratum V1 device
mines through a translator on its own network, such as Pickaxe
([Stratum V1 devices through Stratum V2](miner-options.md#stratum-v1-devices-through-stratum-v2)).

The Stratum V1 server code inherited from upstream (`stratum/server/sv1.rs`,
`stratum/message_handlers/`, `stratum/tls.rs`) is still in the tree, built
only with the `p2poolv2_lib` feature `stratum-v1`. No release build, image
or package enables it; the `--all-features` CI jobs build and test it so it
does not rot, and so a fix upstream makes there can still be ported. The
pool logic both protocols share lives outside it, in `stratum/pool_share.rs`
(a submitted header becomes a block, a share-chain share or a weak share)
and `stratum/share_address.rs` (whose share address a session mines for).

## Components

```text
BCHN or Template Provider --templates----------> Template fetcher --> Job builder
Share chain ---------------payouts, tip--------> Job builder
Job builder <--------------difficulty----------> Vardiff
Job builder ---------------SV2 jobs------------> Miners
Miners --------------------new share-----------> Share validator
Share validator -----------pool shares---------> Share chain
Share validator -----------blocks--------------> BCHN or Template Provider
```

**Template fetcher.** Asks BCHN for a template with `getblocktemplate`
(without Bitcoin's SegWit rules) when BCHN announces a block over ZMQ
(`zmqpubhashblock`), right after this node submits a block, and otherwise
every 10 seconds (`GBT_POLL_INTERVAL` in `p2poolv2_node/src/lib.rs`), so new
transactions make it into the work. When the node refuses a template (for
example while its connected chain catches up with a newly received block),
the fetcher retries with doubling waits from 500 ms (500 ms, 1 s, 2 s, 4 s)
within a 10 second window before returning to the regular 10 second poll
interval, so a busy or unreachable node is not flooded. It asks again the same way
when a block was announced and the template still builds on the old parent
(Knuth announces a block before its templates do); the regular poll then stays
ten seconds after the announcement.

A template that only brings new transactions does not make a job of its own at
once. Some devices lose time to every new job: an Avalon Nano 3 hands in
nothing for a second after each. The next share, some ten seconds later,
gives the miners a job with the newest template anyway, so the transactions
wait for it, for at most a minute (`stratum/work/notify/refresh.rs`). A new
block, new nBits, or a template worth 1% more than the miners' job goes out at
once.

- With `node_p2p_address` it also fetches one when BCHN announces a block on
  its P2P port, as jtoomim's p2pool did (`stratum/node_p2p_listener.rs`):
  the node connects as a peer that relays no transactions, answers pings
  and reconnects after errors. That works with any Bitcoin Cash node,
  including BCHD and Knuth, which have no ZMQ.
- With `template_source = "rpc_light"` it asks for `getblocktemplatelight`
  (the transactions' merkle branch instead of the transactions) and falls
  back to `getblocktemplate` (`stratum/work/gbt.rs`).
- With `template_source = "sv2"` templates come from a Stratum V2 Template
  Provider, checked as BCHN's are; BCHN still gives the height each builds
  on (`stratum/sv2/template_distribution.rs`).

Setup: [Running P2Poolv2 on Bitcoin Cash](bch-quickstart.md).

**Minimum-difficulty mark (test networks).** On chipnet a block dated more
than twice its parent's next interval after the parent (2 minutes after a
one-minute block, 20 after a ten-minute one) must carry the proof-of-work
limit's nBits, `1d00ffff`, and a block dated up to that mark must carry
ASERT's; anything else is `bad-diffbits`. The template relay
(`relay_templates_learning_prevs` in `node/bch_header_feeder.rs`) bounds
each template by its parent's mark (`BchHeaderRules::min_difficulty_mark`):
a job with ASERT's nBits carries a time no later than the mark, one with the
limit's a time after it, and a share dated on the wrong side is refused
(`invalid-ntime`) instead of becoming a
block the node refuses. A second after the mark, while the latest template
still carries ASERT's nBits, the relay switches it itself: the same
template, with the limit's nBits from `BchHeaderRules::required_bits` (the
header check's), their target, and `mintime` and `curtime` past the mark
(`BlockTemplate::past_min_difficulty_mark`), published as a new template.
New nBits on the same parent give SV2 channels a `SetNewPrevHash`, so
miners move to the easier work at once with either
template source; a Template Provider cannot be asked for a template. A
block on a switched provider template goes to the node over RPC, since
`SubmitSolution` carries no nBits. With getblocktemplate the relay also
asks the node for a template, which replaces the switched one, and a
template that arrives with ASERT's nBits after the mark, from a node or
provider whose clock is behind, is switched before it is published.
Mainnet has no such rule; regtest never retargets, and scalenet's nBits are
not checked here, so none of them is bounded or switched.

**Job builder.** Turns each template into a mining job whose coinbase pays
miners by the PPLNS window, after the donation and the operator fee. It also
carries the merge-mining commitment as output 0
([Auxiliary work proofs](bch-auxpow.md#merge-mining-tokens-on-a-public-node)),
a padding output and the share commitment, and every job commits to the
share chain tip ([Share commitments](sharechain/share-commitments.md)). A
coinbase scriptSig is at most 100 bytes (`MAX_COINBASE_SCRIPTSIG_SIZE` in
BCHN's `src/consensus/consensus.h`), and it names the pool, the operator,
the node and the share chain ([The coinbase tag](#the-coinbase-tag)). The coinbase pays every miner directly
within 1,000,000 bytes, or 3,072 on a job that merge-mines tokens, and the
rest through a payout tree ([Coinbase payouts](payouts/coinbase.md)). A miner
whose device cannot read a long coinbase names a shorter limit
([Coinbase length](miner-options.md#coinbase-length)).

An
[SV2 extended job](https://stratumprotocol.org/specification/05-mining-protocol/)
carries its coinbase prefix and suffix as `B0_64K` fields of at most 65,535
bytes, about 1,922 P2PKH payouts. A channel whose first job is larger gets
`OpenMiningChannelError` with `coinbase-too-large`. An open extended
channel whose coinbase grows past the limit gets `CloseChannel` with
reason `coinbase-too-large` and is closed, so its device stops hashing its
last job and learns why; its firmware can open a standard channel, or an
extended one again once a coinbase fits. A channel whose miner mines a job
it declared on the parent of the template keeps it, and only the job the
pool builds is skipped for it. Standard channels get a merkle root and keep working. These are
transport limits, not payout limits. Job Declaration has the same field
limit, and a found block too large for `SubmitSolution` goes to BCHN over
RPC. See [Pool size limits](sharechain/pool-size.md).

**Vardiff.** Keeps each miner at about one share every 3.33 seconds
(`TARGET_DRR` 0.3 in `stratum/difficulty_adjuster/mod.rs`), within
`minimum_difficulty` and `maximum_difficulty`. It follows CKPool's algorithm
and waits for enough shares, or enough time, before changing difficulty, so
it does not overreact to luck. See
[Difficulty adjustment in CKPool](difficulty_adjustment/ckpool.md).

**Difficulty cap.** Vardiff never gives a miner a difficulty above the one
from which its job pays, which would cost it part of its pay
([The difficulty cap](#the-difficulty-cap)).

**Share validator.** Checks every submitted share against the miner's
current difficulty and rejects duplicates. Then:

- a share that meets the **pool target** goes to the share chain, which
  stores it and relays it to peers;
- a share that also meets the **Bitcoin Cash target** is a block, submitted
  straight away: `submitblock` to BCHN, `submitblocklight` (header and
  coinbase) to the node that made a light template, or back to the Template
  Provider whose template it used.

Shares below the pool target still count towards the miner's measured
hashrate and vardiff, but do not enter the share chain.

**Found blocks** (`stratum/block_submit.rs`). A block never depends on one
RPC call. BCHN gets it again after a connection error, a time-out (30
seconds per attempt) or a busy node (HTTP 503), with waits doubling from half
a second to 10 seconds, for up to two minutes. BCHN's answer is final: `null`
(accepted), `duplicate` (BCHN already has it), `inconclusive` (stored without
a verdict, for example because another block at this height came first) or a
reject reason. Every `[[submit_nodes]]` node also gets the block, with its
own retries, even when it went to a Template Provider. Results are counted in
`found_block_submissions_total{node,outcome}` and retries in
`found_block_submit_retries_total{node}` ([Metrics](architecture/metrics.md)).
The Template Provider's RPC fallback and the simulation retry the same way
but count nothing.

Version rolling: the node offers the BIP 320 general-purpose bits
(`version_mask = "1fffe000"`), which ASIC firmware rolls on Bitcoin Cash as
on Bitcoin.

## The coinbase tag

Every coinbase a node builds names P2Pool v2, the operator, the node and
the share chain in one data push of its scriptSig, the fifth, after the
height, the aux flags, the extranonce and the nanosecond time:

```text
P2Poolv2 0x0F <operator> 0x0F <node> 0x0F <chain>
```

The byte 0x0F separates the lines, as DATUM separates its primary and
secondary tags, so explorers that read DATUM tags split the push at 0x0F,
show line 1, the operator, and group every P2Pool v2 block as one pool.
Every line is always written, so the positions are fixed: [0] `P2Poolv2`,
[1] operator, [2] node, [3] chain. This node always fills line 1, with the
configured `pool_signature` when it names an operator, with `Unknown` when
`pool_signature` is `Unknown` or a name is left out by the rules, and on
Bitcoin Cash with the name it generated on its first start and kept beside
the store when none is named; line 2 may be empty; line 3 is always
there. Later versions may add lines after the chain line, and a parser
ignores the lines it does not know.

| Line | Comes from | Example |
|---|---|---|
| [0] | The software; never configured | `P2Poolv2` |
| [1] operator | `[stratum] pool_signature`. Unset, empty or `P2Poolv2` (the old default) names no operator and a Bitcoin Cash node writes the name it generated on its first start (see "The operator line" below); `Unknown` keeps the line `Unknown`, and a name the rules leave out gives `Unknown`, so the node line never stands in its place | `CyberAshven` |
| [2] node | The node software and version from the `subversion` of `getnetworkinfo` on the `[bitcoinrpc]` node, read at start, then `[stratum] node_label` after a space | `BCHN 29.2.1 node1` |
| [3] chain | Computed from the share chain; never configured | `q7x2k8` |

Four tags, with `q7x2k8` as an example chain line (each node logs its own
tag at start as `Coinbase tag: ...`, with ` | ` for 0x0F):

| Case | Tag |
|---|---|
| Full | `P2Poolv2 0x0F CyberAshven 0x0F BCHN 29.2.1 node1 0x0F q7x2k8` |
| No `pool_signature` | `P2Poolv2 0x0F GoldenHarbor 0x0F BCHN 29.2.1 node1 0x0F q7x2k8` |
| `pool_signature = "Unknown"`, or a name left out | `P2Poolv2 0x0F Unknown 0x0F BCHN 29.2.1 node1 0x0F q7x2k8` |
| No node line | `P2Poolv2 0x0F CyberAshven 0x0F 0x0F q7x2k8` |

**The node line.** The first user agent of the subversion (BIP 14), without
its parenthesised comments, named as operators know it:
`/Bitcoin Cash Node:29.2.1(EB32.0)/` becomes `BCHN 29.2.1`, `/Knuth:1.7.0/`
becomes `Knuth 1.7.0` and `/bchd:0.22.4/` becomes `BCHD 0.22.4`. Other
software keeps its own name and version. The label follows after a space.
Software that does not fit beside the label keeps its version and has its
name cut (`/Flowee:2025.10.1/` beside an 8-character label is
`Flow 2025.10.1`). A node without `getnetworkinfo`, or a software line that
breaks the name rules in another way, leaves the software out, with a
warning, and the node line is the label alone, or `Unknown` without one.

**The chain line.** Six characters of the CashAddr alphabet
`qpzry9x8gf2tvdw0s3jn54khce6mua7l`, five bits a character, most
significant first, in two parts:

- the family, 4 characters: the first 20 bits of SHA-256 over the genesis
  share hash (its 32 bytes in the order the share chain serializes them).
  Every fork of a share chain keeps it, so explorers group forks by the
  first four characters;
- the fork, 2 characters: the first 10 bits of SHA-256 over the P2P
  protocol string the node connects with, the one it logs at start as
  `P2P protocol string: ...`. A share chain that splits off with other
  rules, or another implementation, gets another fork part.

For example, `q7x2k8` could be an original chain, `q7x2m3` a rule fork of
it and `t9dw4c` an unrelated chain. Every node on one share chain writes the
same line. A rule change that also re-pins the genesis share, as the flag
days of this project usually do, changes the family too. The node logs its
own line at start as `Share chain line: ...`, so an operator can check that
a node runs the chain a release announcement names.

**The operator line.** `[stratum] pool_signature` sets it. Unset, empty or
`P2Poolv2`, the old default, names no operator, and a Bitcoin Cash node then
generates a name the first time one is needed: two words joined, letters
only, such as `GoldenHarbor`, picked at random out of lists of five hundred
words each. The pick draws on nothing the node holds, so the name says
nothing about its keys or its peer identity. The name is kept in the file
`operator_name` beside the store (where `p2p_node_key` and `p2p_peers.json`
sit too), so the tag carries the same operator across restarts and
explorers can tell the blocks of one node from those of another. A
`pool_signature` that names an operator wins and the file is left alone;
removing the setting later brings the generated name back. A generated name
is made within the name rules below: an adjective of at most 10 letters and
a noun of at most 9, so it is never 20 characters and never reads as an
address. At 19 characters at most it also fits whole beside the longest
node line, where the operator line has its floor of 24, so it is never cut
or left out of the tag.

To stay unattributed, set `pool_signature = "Unknown"`. It is a name like
any other, fitted by the same rules, and the operator line is then
`Unknown`, byte for byte the line every node that names no operator wrote
before names were generated, and no name is generated or kept. `Unknown` is also what a configured name the rules
refuse gives. A node on the Bitcoin chain generates no name: its operator
line is `pool_signature` as configured, or `Unknown`.

**The name rules.** No address or email goes on chain. The node line is at
most 23 characters and `node_label` at most 8; the node software takes what
the label and the space before it leave. The operator line takes what the
node line and the chain line leave of the 64 bytes of the tag, so it is the
last line cut and never has fewer than 24 characters: 36 beside
`BCHN 29.2.1`, 40 beside `Unknown`. A longer node software name or version,
or a label, takes room from the operator line, never from the node line. A
name holds only letters, digits, spaces, `.`, `_` and `-`, which keeps out
`@`, `:` and `/`: no emails, no `bitcoincash:` or `bchtest:` addresses and
no URLs. A word of 20 characters or more made only of base58, hex or
CashAddr characters is kept out too, as it reads as an address pasted
without its prefix.

A name never stops the node, and the tag is always written. Blanks (the
ASCII space, tab and line breaks) and slashes at the ends of
`pool_signature` and `node_label` are dropped, so `/MyPool/`, as many pools
write their name in a coinbase, is `MyPool`; other whitespace, such as a
no-break space, is a character the rules refuse. A
name longer than its line is cut to fit (beside the longest node line,
`This Pool Name Is Too Long` becomes `This Pool Name Is Too Lo`), and a name
that still breaks a rule after the cut is left out: an operator line left
out is `Unknown`, a label left out leaves the software alone on the node
line. Each is logged at start as a warning
(`Coinbase tag: pool_signature ...`).

**One set of rules.** The rules are the crate `p2poolv2_coinbase_tag`,
which has no dependency. A Job Declaration client of `0x5052` or
`/jd_prepare` sends names, and the node writes its tag with this crate, so
the client carries no copy of the rules. A client that writes its own tag
fills it with the same code, and copies the chain line from the jobs of the
node, never computing it.
`p2poolv2_coinbase_tag/coinbase-tag-examples.tsv` lists inputs and the exact
tag, chain line or check result each must give, with several share chains,
`Unknown`, cut names and names left out. The crate tests against it, and
programs in other languages that read or write tags, such as explorers, keep
a copy, byte for byte, and test against that.

**The 100-byte scriptSig.** The tag gets what the largest of every other
push leaves (`MAX_COINBASE_TAG_BYTES` in `stratum/work/coinbase_tag.rs`):

| Push | Bytes at most |
|---|---|
| Height: a four-byte script number from 8,388,608 up to the 500,000,000 a lock time allows | 5 |
| Aux flags: BCHD pushes `/bchd/`; BCHN and Knuth send none, one zero byte | 8 |
| Extranonce, enonce1 and enonce2 | 13 |
| Nanosecond time | 9 |
| Tag push opcode | 1 |
| Tag: `P2Poolv2`, three separators, the operator and node lines in 47 (the node line at most 23) and the chain line of 6 | 64 |
| Total | 100 |

Merge mining adds nothing to the scriptSig: its commitment is output 0. A
declared job writes the height and its own tag in a prefix of at most 88
bytes, 70 with the longest tag, then the 12-byte extranonce.

**Not a share-chain rule.** Validation reads the push from the coinbase of
each share and rebuilds the coinbase with it as it is, so nodes with other
tags, and older nodes with a plain signature, accept the shares of one
another.

**Declared jobs.** A Stratum V2 Job Declaration client builds the template,
so the operator and node lines of the tag in its scriptSig prefix are its
own. A client of `0x5052` or `/jd_prepare` sends its operator name and its
node's subversion, and the node writes the tag into the prefix it answers
with these same rules, so no client or node software carries them
([Requested payout outputs](architecture/sv2-payout-extension.md#rules)).
The share lands on this share chain, and explorers attribute its block to
it when the prefix carries, after the height push, a data push that
starts with the `P2Poolv2` line and has the chain line of this node, with
every line under the name rules. The chain line is in the tag of every job
the node sends. A job without such a tag is accepted all the same, as the
tag is not a share-chain rule; the reason is logged as a warning the first
time on a channel
([Job Declaration](bch-job-declaration.md#rules-a-declared-job-must-meet)).

## The difficulty cap

A device hands in only the hashes that meet its own difficulty. One set above
the difficulty from which its job pays throws away part of the miner's pay,
so the node never goes above that, whatever vardiff, `minimum_difficulty` or
the channel's `nominal_hash_rate` ask for (`session_ceiling_difficulty` in
`stratum/work/prepared_notify.rs`):

| The channel's job | Capped at |
|---|---|
| Heavier than the minimum ([the difficulty band](sharechain/small-miners-design.md#2-difficulty-band)) | The share difficulty of that job: it pays for full shares alone |
| At the minimum, as every job a miner declares is | The weak difficulty. Such a job pays for [weak shares](sharechain/small-miners-design.md#3-weak-shares) too, and credits a full share with no more than a weak one, so a miner at four times the weak difficulty is paid a quarter of its work |

Two miners on a job at the minimum are capped higher, though never above its
share difficulty, because a large device at the weak difficulty would flood
the node:

- One the node does not know yet, at the share difficulty. The node knows a
  miner 30 seconds after the first share it accepted on the channel, or two
  minutes after the channel opened when it accepted none by then. That miner
  is too slow for the difficulty it was given, or does not hash yet: one that
  hands in 32 hashes a second at a weak target 256 times easier than the
  minimum finds about 15 shares in two minutes. The node knows it until the
  channel closes.
- One whose devices together would hand in more than 32 hashes a second at
  the weak difficulty, where they hand in 32. The weak target aims at no more
  than that for the whole share chain, 320 weak shares every 10 seconds while
  enough miners ask, so this holds only until the weak target has caught up
  with the miner.

The hashrate is the one the node measured for the payout address in the last
ten minutes. The declared `nominal_hash_rate` does not count here, because a
proxy may declare the same rate for every device behind it. All channels with
one payout address therefore have the same cap, a small device beside a large
one too.

A device larger than the whole pool can still hand in more than 32 hashes a
second for a while: up to ten minutes when it joins an address that is mining
already, since the measure is of both, and about half a minute, until vardiff
begins to raise its difficulty, when it starts to hash later than two minutes
after it connected. The cap is for honest devices. A hostile client sends what
it likes, and the node has no limit on submissions.

The node lowers a channel above the cap with a `SetTarget` before the job,
for a declared job before its `SetCustomMiningJob.Success`. While a channel
keeps a job it declared, the pool's own jobs do not raise its cap. A
`SetTarget` is for later jobs, but some clients go by it at once and end the
connection when the pool then refuses their shares. So a hash that misses the
target of its job and meets the easier one its channel has now is accepted
too, and it eases the job: from then on every hash on that job counts at the
easier difficulty. Such a client hands in every hash that meets the easier
target, and with some of them counted at the harder one as well the node would
measure up to twice its hashrate and cap it too high.

The share difficulty and the weak difficulty are rounded down to a whole
number, so that no target is harder than the one that pays, and the difficulty
for 32 hashes a second is rounded up. P2Pool v1, which had no weak shares,
capped at the share difficulty
([What P2Pool v1 knew about Bitcoin Cash](p2pool-v1-bch-lessons.md), V8).

## The pool difficulty

The share chain's own target is set by ASERT. Upstream chose it after
simulations of several difficulty algorithms against oscillating hashrate,
a sudden 90% drop and noisy hashrate
([methodology](https://github.com/p2poolv2/pool_difficulty_adjustment_analysis/blob/6e6ce1a8ac50e0257a9839a9744fc3e52b0f3ecd/daa_evaluation.md),
[results](https://github.com/p2poolv2/pool_difficulty_adjustment_analysis/blob/6e6ce1a8ac50e0257a9839a9744fc3e52b0f3ecd/daa_simulation_report.md)),
with a 10-second target interval, uncles at most 3 deep and PPLNS
accounting. Upstream says those simulations were run with LLMs; they are
modelled results, not measurements on a live pool.

ASERT is also Bitcoin Cash's own block difficulty algorithm since November
2020 ([aserti3-2d](https://upgradespecs.bitcoincashnode.org/2020-11-15-asert/)).
This fork computes share targets with BCH's integer formula, a 10-second
interval and a 600-second half-life, anchored at each share's parent rather
than at genesis. Why: [Share difficulty: ASERT](difficulty_adjustment/asert.md).

## Miner options

The user identity, its `p2p=` and other options, and the Stratum V2
settings are on [Miner options](miner-options.md).
