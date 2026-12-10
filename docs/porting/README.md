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

Either way, the Stratum V2 extensions a P2Pool node speaks are mandatory
wherever they apply: `0x0001` (negotiation), `0x0002` (worker names),
`0x4D4D` (CashTokens merge-mining disclosure), `0x4C54` (large templates)
and `0x5052` (payout outputs). [bch-sv2-extensions.md](bch-sv2-extensions.md)
says which role needs which.

What is in this folder:

| Path | Purpose |
|---|---|
| `README.md` | This page: the two ways to join, milestones, the section list |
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

The rules change by version: [rule-history.md](../sharechain/rule-history.md)
lists each change, and the protocol string (section 01) names the active
rule set, so a peer on an older or newer rule set fails the handshake rather
than forking silently.
