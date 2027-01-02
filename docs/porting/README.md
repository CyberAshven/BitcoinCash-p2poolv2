# Porting the share chain to other pool software

This folder specifies the Bitcoin Cash P2Poolv2 share chain well enough to
implement a compatible peer in any language and inside any pool software:
Miningcore (C#), NOMP-style pools (JavaScript), CKPool (C), or a pool
written from scratch. It is written so that each section can be implemented
and checked on its own, in order, without reading the Rust code first.

The Rust code in this repository is the reference implementation. Where this
folder and the code disagree, the code is right and this folder has a bug.
Every rule cites the file and line it comes from.

## Start here

Answer one question first: does your pool need the share chain **inside**
its own process?

- **No (most pools).** Run a P2Poolv2 node beside the pool and connect to it
  over Stratum V2. Read [Two ways to join](#two-ways-to-join),
  [bch-sv2-extensions.md](bch-sv2-extensions.md), and "Before you start" in
  your pool's adapter ([Sections](#sections)). Skip `spec/` and `vectors/`.
- **Yes.** Implement the share chain in your pool. Read
  [for-agents.md](for-agents.md), then `spec/` one [milestone](#milestones)
  at a time, checking each against [vectors/](vectors/README.md) and
  [conformance.md](conformance.md), then your pool's adapter. Read
  [bch-sv2-extensions.md](bch-sv2-extensions.md) too if your peer serves
  Stratum V2, discloses merge-mined CashTokens to Stratum V1 miners, or
  takes templates from a Template Provider.

### Find your page

| Your pool | Route | Read, in this order |
|---|---|---|
| Miningcore, or a modified Miningcore | Beside a node | [bch-sv2-extensions.md](bch-sv2-extensions.md); "Before you start" in [adapters/miningcore.md](adapters/miningcore.md); [Keeping up with rule changes](#keeping-up-with-rule-changes) |
| CKPool, or a modified CKPool | Beside a node | [bch-sv2-extensions.md](bch-sv2-extensions.md); "Before you start" and section 8 of [adapters/ckpool.md](adapters/ckpool.md); [Keeping up with rule changes](#keeping-up-with-rule-changes) |
| Another pool in C or C++ | Beside a node | [bch-sv2-extensions.md](bch-sv2-extensions.md); [adapters/c-cpp.md](adapters/c-cpp.md); [Keeping up with rule changes](#keeping-up-with-rule-changes) |
| A closed-source or private pool | Beside a node | The row of the pool it is based on, then [Private and modified forks](#private-and-modified-forks) |
| Any pool that needs the share chain in its own process | Native peer | [for-agents.md](for-agents.md); then [Milestones](#milestones), one at a time; [Keeping up with rule changes](#keeping-up-with-rule-changes) before you ship |

"Beside a node" keeps your stratum server, vardiff, banning and website.
With Job Declaration it keeps your own templates from BCHN too: the pool
asks the node for the exact payout outputs (`0x5052`) and declares its jobs
on them ([bch-job-declaration.md](../bch-job-declaration.md)).

Either way, the Stratum V2 extensions a P2Pool node speaks are mandatory
wherever they apply: `0x0001` (negotiation), `0x0002` (worker names),
`0x4D4D` (CashTokens merge-mining disclosure), `0x4C54` (large templates)
and `0x5052` (payout outputs). [bch-sv2-extensions.md](bch-sv2-extensions.md)
says which role needs which.

What is in this folder:

| Path | Purpose |
|---|---|
| `README.md` | This page: which page you need, the two ways to join, milestones, the section list, keeping up with rule changes |
| `for-agents.md` | Reading order, values to copy, what not to copy |
| `bch-sv2-extensions.md` | The five mandatory Stratum V2 extensions, and which role implements which |
| `adapters/` | Where the pieces go in Miningcore, CKPool, or another C or C++ pool |
| `spec/` | The share chain rules, sections 01 to 09 (the native path only) |
| `vectors/` | Test data a native port must reproduce |
| `conformance.md` | Checklist per milestone, and for the extensions |

[for-agents.md](for-agents.md) is written for a person or a coding tool
doing the port: what to read first, what to copy verbatim, and when running
a node beside the pool is the better port.

## Two ways to join

| | Run a P2Poolv2 node beside your pool | Native peer (this specification) |
|---|---|---|
| What you build | A Stratum V2 client in your pool that opens one channel per payout address on a local node, or a Job Declaration client, with the mandatory Stratum V2 extensions of its role ([bch-sv2-extensions.md](bch-sv2-extensions.md)) | The whole share chain: transport, messages, sync, difficulty, validation, PPLNS, coinbase construction; and the mandatory Stratum V2 extensions if the peer serves Stratum V2 or takes templates from a Template Provider |
| Consensus risk | None: the node applies every rule | Every rule must match byte for byte, or peers reject your shares |
| Effort | Small to medium | Large |
| Your stratum, vardiff, banning, website | Kept | Kept |
| Reference | [miner-options.md](../miner-options.md#stratum-v2), [bch-job-declaration.md](../bch-job-declaration.md), [bch-sv2-extensions.md](bch-sv2-extensions.md) | This folder |

An operator who only wants their pool's miners to be paid by the share chain
should start with the first column. The rest of this folder is for those who
need the share chain inside their own software.

## Milestones

Implement in this order. Each milestone is useful on its own and can be
checked against a reference node on chipnet before moving on.

| Milestone | Result | Sections |
|---|---|---|
| M0 Follower | Connects, syncs headers and shares, checks proof of work, follows the best chain. Mines nothing. | [01](spec/01-transport-and-handshake.md), [02](spec/02-wire-messages.md), [03](spec/03-share-format.md), [08](spec/08-sync-and-relay.md), and the fork choice of [05](spec/05-validation.md#8-fork-choice) section 8 |
| M1 Validator | Applies every consensus rule and agrees with reference nodes on validity and on the best tip. | [04](spec/04-difficulty.md), [05](spec/05-validation.md), [07](spec/07-pplns-accounting.md), [06](spec/06-coinbase-and-commitments.md) (rebuild and compare) |
| M2 Producer | Builds share-paying coinbases, turns stratum submissions that meet the share target into shares, relays them. | [06](spec/06-coinbase-and-commitments.md), [09](spec/09-limits-and-anti-spam.md) |
| M3 Weak shares | Produces, relays and credits weak shares for small miners. | [04](spec/04-difficulty.md), [07](spec/07-pplns-accounting.md), [08](spec/08-sync-and-relay.md) |
| M4 Hardened | Enforces every size, rate and buffer limit. | [09](spec/09-limits-and-anti-spam.md) |
| SV2 extensions | Speaks `0x0001`, `0x0002`, `0x4D4D`, `0x4C54` and `0x5052` in every role that needs them. Required wherever the pool or peer speaks Stratum V2, and for `pickaxe-merge` on Stratum V1; independent of M0 to M4. | [bch-sv2-extensions.md](bch-sv2-extensions.md) |

[conformance.md](conformance.md) lists what to check at each milestone.

## Sections

| File | Contents |
|---|---|
| [spec/01-transport-and-handshake.md](spec/01-transport-and-handshake.md) | libp2p stack, protocol strings, ports, seeds, the application handshake |
| [spec/02-wire-messages.md](spec/02-wire-messages.md) | Framing, every message type and its byte layout, limits |
| [spec/03-share-format.md](spec/03-share-format.md) | Share header, share block, weak share, hashing, genesis |
| [spec/04-difficulty.md](spec/04-difficulty.md) | ASERT share target, difficulty band, weak target, work |
| [spec/05-validation.md](spec/05-validation.md) | Ordered validation rules, fork choice, confirmation |
| [spec/06-coinbase-and-commitments.md](spec/06-coinbase-and-commitments.md) | Coinbase layout, output order, share commitment, coinbase proof |
| [spec/07-pplns-accounting.md](spec/07-pplns-accounting.md) | PPLNS window, work weighting, uncle and weak share credit |
| [spec/08-sync-and-relay.md](spec/08-sync-and-relay.md) | Header sync, block fetch, relay rules, weak share flows |
| [spec/09-limits-and-anti-spam.md](spec/09-limits-and-anti-spam.md) | Stratum versus share chain shares, every limit, operator guidance |
| [for-agents.md](for-agents.md) | Reading order, values to copy, what not to copy |
| [bch-sv2-extensions.md](bch-sv2-extensions.md) | The mandatory Stratum V2 extensions `0x0001`, `0x0002`, `0x4D4D`, `0x4C54` and `0x5052`: which role implements which |
| [adapters/miningcore.md](adapters/miningcore.md) | Where each part fits in Miningcore (C#) |
| [adapters/ckpool.md](adapters/ckpool.md) | Where each part fits in CKPool (C) |
| [adapters/c-cpp.md](adapters/c-cpp.md) | A pool written in C or C++ that is not CKPool |
| [conformance.md](conformance.md) | Checklist per milestone |
| [vectors/](vectors/README.md) | Machine-readable test vectors, checked by the reference tests |

## Conventions

- MUST, MUST NOT, SHOULD and MAY are used as in RFC 2119.
- Source references are `path:line` at the commit named at the top of each
  section. Line numbers drift; search for the named symbol when they do.
- Integers are little-endian unless a section says otherwise. CompactSize is
  Bitcoin's variable-length integer.
- Hashes are written in internal byte order unless marked "display order"
  (reversed, as block explorers show them).
- Each section ends with "Open questions", in two parts. "Settled" says how
  a port MUST or MAY behave where the code leaves a choice, usually by
  matching the reference node. "Still open" lists what is not decided yet,
  each with its tracking issue; treat those as unknown, not as permission
  to choose.

## Checking an implementation

Start with the test vectors in [vectors/](vectors/README.md): JSON files of
inputs and expected bytes for message frames, genesis shares, compact
targets and ASERT, a complete Bitcoin Cash coinbase with its share
commitment and coinbase proof, and an end-to-end PPLNS window. The
reference implementation's tests load the same files, so they always match
the code. Reproduce them first; they find an encoding or arithmetic bug
long before a live node does. Then:

1. Run a reference node on chipnet (see [bch-quickstart.md](../bch-quickstart.md))
   next to yours.
2. Sync both and compare the best share tip hash and height after every new
   share.
3. For each share, rebuild the coinbase from your own PPLNS window and
   compare it byte for byte with the coinbase in the share.
4. Feed both nodes the same invalid shares (wrong target, wrong commitment,
   wrong output order) and check both reject them.
5. Only then mine on chipnet, and check the reference node accepts your
   shares and pays your miners in its own coinbases.

## Keeping up with rule changes

The share chain is in alpha and its rules still change.
[rule-history.md](../sharechain/rule-history.md) lists every change and
how each kind reaches the network. There are three kinds:

- **A flag day.** The rule tag in the protocol string
  ([01](spec/01-transport-and-handshake.md) section 2) changes, so a peer
  still on the old rules fails the handshake with every upgraded node
  instead of forking silently. Until mainnet starts every rule change goes
  this way: the rule becomes part of share version 1, and chipnet starts its
  share chain anew.
- **The share-version vote.** From the mainnet start on, a rule ships as
  share version `n + 1` and the protocol string stays the same, on chipnet
  first and on mainnet later under the same number. Old and new nodes keep
  peering while the vote runs; shares switch once 60% of the work about three
  days back desires the new version, and upgraded nodes start producing it at
  95%. Operators vote by upgrading, nothing else: a node's vote is the newest
  version its binary implements. `sharechain-spec-4`, `-7` and `-8` were
  written as share versions 2, 3 and 4 for this vote; `sharechain-spec-9`
  made their rules part of version 1.
- **A message version.** A new P2P message raises the message version in
  the handshake ([02](spec/02-wire-messages.md) section 6.9a), and a node
  sends it only to peers that read it. Old and new nodes keep peering for
  good.

How much of a change reaches your code depends on the route:

| What changed | Beside a node | Native peer |
|---|---|---|
| A rule, by flag day | Upgrade the node, delete its share-chain store, restart. Your pool's code does not change. | Change what the version's row in [Porting spec versions](../sharechain/rule-history.md#porting-spec-versions) lists, pass its vectors and conformance checks, and upgrade the same day as the other nodes. |
| A rule, by the share-version vote | Upgrade the node within the three days the vote takes; the upgrade watch below says when. Your pool's code does not change. | Implement the new version's rules beside the old ones, raise your newest version (your shares' `desired_version`), and ship before the switch. Section [05](spec/05-validation.md) rule V7 is the vote. |
| A P2P message (message version) | Nothing urgent: the node keeps peering. Upgrade when convenient. | Optional until the minimum message version reaches yours; then implement the messages the row lists. |
| A Stratum V2 extension | Change your client as [bch-sv2-extensions.md](bch-sv2-extensions.md) and the CHANGELOG say. Extensions change far less often than share-chain rules. | The same, if your peer speaks Stratum V2. |
| The store format | Delete the node's share-chain store and restart. | Nothing: your store is your own. |

So the route beside a node is also the one that keeps up most easily.

### Noticing you are behind

- **A reference node tells you.** Its upgrade watch reads the votes in the
  share chain and shows a banner at the top of every dashboard page, logs
  each change once, and answers `/share_version` (JSON, for a status page
  or a package health check) in stages:

  | `stage` | Means |
  |---|---|
  | `none` | Nothing to do |
  | `available` | Some recent work runs a newer share version; upgrade when convenient |
  | `expected` | At least 60% of recent work runs it; upgrade within about three days |
  | `imminent` | The vote span supports it; the switch can come at any share |
  | `behind` | Shares of the newer version arrive and this node refuses them; it no longer follows the pool |

- **A native peer** reads the same signal from the shares it validates:
  each header's `desired_version` is its miner's vote. A port SHOULD warn
  its operator as the reference node does once work desiring a version
  newer than its own appears, and MUST refuse a share whose `version` is
  newer than it implements ([05](spec/05-validation.md), V7).
- A reference node logs its protocol string at start
  (`P2P protocol string: ...`). A native peer whose string differs from a
  current node's is on an older or newer rule set (a flag day); it shows
  as failed handshakes and no share-chain peers.
- A node refuses a share-chain store of another format at start-up; that
  is the store format changing, not a fault.
- Watch [rule-history.md](../sharechain/rule-history.md), the CHANGELOG
  (its Breaking list) and the
  [releases page](https://github.com/CyberAshven/BitcoinCash-p2poolv2/releases).

### Spec versions

Each change a port must follow gives this specification a new version: a
flag day, a new share version or a new message version. The version is a
git tag `sharechain-spec-N` on the `alpha` commit where the specification,
the vectors and the code agree.
[Porting spec versions](../sharechain/rule-history.md#porting-spec-versions)
lists each version, its protocol string, and what a port changes to move to
it from the one before. A native port should:

1. Say which version it implements.
2. Run the vectors from that tag in its own CI. On moving to the next
   version, a failing vector shows what changed in bytes or arithmetic; the
   version's row lists the rest.
3. Run [conformance.md](conformance.md) against a reference node built from
   that tag.

A section's "Source of truth" commit is where its `path:line` citations
were last checked; it can be older than the tag. The rules a section states
are the tag's. Where they and the code at the tag disagree, the code is
right and the section has a bug.

### Private and modified forks

- Nothing has to be shared with this project. Every check is made from
  outside: the vectors, then your node or pool next to a reference node on
  chipnet ([conformance.md](conformance.md)). A closed-source port is
  checked the same way.
- The adapters cite upstream Miningcore at `a553f62301` and the CKPool fork
  `skaisser/ckpool` at `11692101`. In a modified fork the line numbers will
  not match; search the function and class names. List your own changes to
  coinbase building, share submission and payouts before you start: that
  is where the share chain goes, and where it will conflict with them.
- License. This repository, as distributed, is AGPL-3.0; files from
  upstream P2Poolv2 keep MIT or Apache-2.0 (the License section of the
  [repository README](../../README.md#license)). AGPL-3.0 asks a modified
  program that users reach over a network to offer those users its source.
  A pool that must stay closed should run the node beside it, or write its
  port from these pages rather than copy this repository's AGPL-3.0 code.
  This is not legal advice.
