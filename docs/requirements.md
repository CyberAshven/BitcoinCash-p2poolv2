# Requirements

Two parts: what a machine needs to run a Bitcoin Cash P2Poolv2 node, and the
design requirements P2Poolv2 sets itself, with this fork's status on each.

## Running a node

A node is Bitcoin Cash Node (BCHN) plus the P2Poolv2 node, on one machine or
a trusted LAN. Mainnet and chipnet run the same P2Poolv2 rules; regtest is
for development.

### Bitcoin Cash Node

- Mainnet: BCHN 29.2.0 or later, from [bitcoincashnode.org](https://bitcoincashnode.org).
- Chipnet: a node with the one-minute blocks chipnet runs since 2026-11-15
  (CHIP-2025-03): the BCHN team's chipnet-only 29.2.1 preview
  ([download](https://download.bitcoincashnode.org/misc/builds/upgrade2027_temp/),
  checksums in the two signed lists there), or Knuth. BCHN 29.2.0 turns its
  RPC off on chipnet, and started with `-expire=0` it refuses every chipnet
  block from 332,451: do not use it there.
  The Docker stack pins the release tarball by SHA-256
  (`docker/bchn/Dockerfile`).
- Synced to the network the pool mines: BCHN refuses `getblocktemplate`
  during initial block download ("Bitcoin is downloading blocks...") and,
  unless `allowunconnectedmining=1` (regtest only), without peers ("Bitcoin
  is not connected!").
- `bitcoin.conf` as in [the quickstart](bch-quickstart.md#1-run-bitcoin-cash-node),
  with a long random `rpcpassword`. P2Poolv2 logs in with a user and
  password; it cannot read BCHN's `.cookie` file yet.
- No wallet (`disablewallet=1` is fine) and no `txindex`. Pruning is fine.
- `percentblockmaxsize=100` recommended (the mainnet default is 50%), so
  full mempools fill your blocks and pay their fees
  ([why](bch-quickstart.md#1-run-bitcoin-cash-node)). When BCHN's template
  leaves too little room for the pool's coinbase, the node drops BCHN's
  cheapest transactions until it fits. Light templates
  (`template_source = "rpc_light"`) cannot be trimmed, as BCHN keeps their
  transactions: with them, leave room with `-blockmaxsize` instead
  ([Light templates](bch-quickstart.md#light-templates)).

### The P2Poolv2 node

- Linux (x64 or ARM64), macOS (Apple Silicon) or Windows x64, from the
  [releases](https://github.com/CyberAshven/BitcoinCash-p2poolv2/releases),
  the Docker image `ghcr.io/cyberashven/bitcoincash-p2poolv2`, or built with
  Rust 1.89 or later.
- A stable clock (NTP): shares more than 120 seconds in the future are
  rejected, and share difficulty follows share timestamps.
- An always-on connection. A share is about 1 KB, one every 10 seconds;
  latency matters more than bandwidth, because a share that reaches peers
  late becomes an uncle.

### Disk

| What | Size |
|---|---|
| BCHN mainnet, full | about 218 GB of blocks (Blockchair, October 2026), plus the UTXO set |
| BCHN mainnet, pruned | the prune target (the Docker stack keeps 10 GB) plus the UTXO set |
| BCHN chipnet | a small fraction of mainnet; the Docker stack prunes to 2 GB |
| P2Poolv2 share chain, kept forever | about 1 KB a share, 3.1 GB a year |
| P2Poolv2 block bodies, pruned | the last 242,534 shares (`BCH_PRUNE_DEPTH` plus `PRUNE_INTERVAL`, about 28 days), mostly coinbases: from about 0.1 GB with ten miners to about 8 GB with a thousand |

Share chain figures: [architecture/pruning.md](architecture/pruning.md),
"Growth of Data Kept Forever" (Bitcoin Cash shares are slightly smaller: a
20-byte P2PKH owner instead of a 32-byte Taproot key). Use an SSD: BCHN and
RocksDB do many small random reads.

### Memory and CPU

The P2Poolv2 node keeps the shares of its PPLNS window (at most 120,960) and
RocksDB's caches in memory. The size of that on a full window is not measured
yet.

What its miners add, measured with `cargo stratum-load` (see
[tooling.md](tooling.md)) on an 8-core Ryzen 7 8845HS, one regtest node with
an empty block template, one connection and one standard channel a miner, plain
text:

| Miners | Submissions a second | Node CPU | Node memory |
|---|---|---|---|
| 1,000, a share every 10 s | 300 | 0.04 of a core | 63 MiB after two jobs a miner |
| 5,000, a share every 10 s | 1,500 | 0.15 of a core | 206 MiB after two jobs a miner |
| 10,000, a share every 10 s | 3,001 | 0.25 of a core | 428 MiB after four jobs a miner |
| 10,000, more than one share a second | 3,000 | 0.97 of a core | 984 MiB with every channel at its 32 jobs |
| 1, as fast as the node answers | 24,982 | 0.35 of a core | 40 MiB |
| 100, as fast as the node answers | 245,607 | 3.46 cores | 49 MiB |

So plan about 100 KB of memory a miner, and CPU only for a node that serves
thousands. A miner's vardiff settles at about 18 submissions a minute. The
last two rows are what a new share chain at its floor does to a node: a miner
whose difficulty is held down to the chain's submits as fast as it hashes, and
a submission costs the node about 14 microseconds.

The computer ran other work at the same time, so CPU is the node's own
processor time. Not measured: extended channels, encrypted connections, the
weak share worker, coinbases with more than about 140 payees (building one
job takes longer the more it pays), and mainnet-size templates.

### Ports

| Port | Service | Who connects | Open to |
|---|---|---|---|
| 3336 | Stratum V2 (`sv2_port`, required) | miners, SV1 translators such as Pickaxe, proxies, Job Declaration clients | LAN without authority keys; with Noise keys, as you choose |
| 6884 / 6886 | Share chain P2P (`[network] listen_address`): mainnet / chipnet | other P2Poolv2 nodes | the internet, so others can dial you; set `external_address` behind NAT |
| 46884 | API and dashboard (`[api] port`) | you, Prometheus, a reverse proxy | localhost or a reverse proxy; `public_dashboard` for a public node |
| 8332 / 48332 / 18443 | BCHN RPC: mainnet / chipnet / regtest | the P2Poolv2 node | localhost only |
| 8333 / 48333 / 18444 | BCHN P2P: mainnet / chipnet / regtest | Bitcoin Cash peers; the P2Poolv2 node with `node_p2p_address` | the internet (outbound is enough) |
| 28332 | BCHN ZMQ `hashblock` | the P2Poolv2 node | localhost only |
| 9050, 9051 | Tor SOCKS and control port (optional: `tor_proxy`, `tor_control`) | the P2Poolv2 node | localhost only |
| 7656 | I2P router SAM bridge (optional: `i2p_sam`) | the P2Poolv2 node | localhost only |
| 9090, 3000 | Prometheus, Grafana (optional) | you | localhost or a reverse proxy |

Mainnet and chipnet each have a P2Poolv2 DNS seed, which a node uses by
default ([P2P network](p2p-network.md#dns-seeds)). A node also finds peers
in `[network] dial_peers` and through Nostr
([P2P network](p2p-network.md#finding-peers-through-nostr)).

## Design requirements

Upstream P2Poolv2's requirements (its docs, `requirements.adoc`), checked
against this fork. "Met" means implemented and tested on regtest or chipnet;
mainnet has not started.

### Functional

| Requirement | Bitcoin Cash fork |
|---|---|
| **Nakamoto consensus.** The share chain uses proof of work and most-work fork choice; nodes converge. | Met. One share chain per network, from its own genesis share. |
| **Reward for all work.** Stale shares are paid, not orphaned. | Met. An uncle is paid 9/10 of its difficulty and its nephew 1/10. |
| **No centralized operator.** No service is needed for accounting or payouts. | Met. Every node builds and checks the same coinbase. |
| **Permissionless mining.** Anyone joins without permission. | Met. |
| **Trustless joins.** A new node follows the most-work valid chain, trusting no one. | Met. Headers sync from genesis with full difficulty checks. |
| **Sovereign templates.** Every node builds its own templates. | Met. The node's own BCHN or a Stratum V2 Template Provider; miners can declare their own jobs (Job Declaration, both modes). |
| **Mining on the current chain.** A coinbase pays only work on the BCH chain its block extends, give or take one block. | Built, not yet run on chipnet: upstream's design (`architecture/mine-on-bitcoin-chain.md`) with an aserti3-2d header check; see [Mining on the current chain](sharechain/current-chain.md). |
| **Precise hashrate reporting.** Miners see their hashrate from Stratum shares. | Met. The dashboard, `/miner` and Prometheus metrics. |

### Payouts

| Requirement | Bitcoin Cash fork |
|---|---|
| **Unilateral exits.** Nobody holds payouts or must sign before miners own them. | Met. Payouts are coinbase outputs to miners' own CashAddr scripts, spendable once Bitcoin Cash's coinbase maturity has passed, about 17 hours. |
| **Payout commitment at template time.** The work commits to the payouts. | Met. The job's coinbase is the payout; the share commits to it. |
| **Deterministic, verifiable payouts.** Payouts follow from the share chain and every node checks them. | Met. Validators rebuild each share's coinbase: window, donation, fee and payout rights to traded shares. |
| **Scalability.** Thousands of miners without hitting coinbase size limits. | Met with limits, not yet run at scale. A coinbase pays every miner directly up to the 1,000,000-byte transaction limit, about 29,400 P2PKH payees (3,072 bytes on a share that merge-mines tokens), and the rest through a covenant payout tree (plan decision 14). An SV2 extended channel takes about 1,900 P2PKH payouts; stock ASIC firmware limits are not yet measured on BCH hardware. See [Pool size limits](sharechain/pool-size.md). |
| **Small miner support.** Small miners can spend their earnings without third parties. | Met with limits. The share chain's easy target ceiling and the work-sized window keep payouts above dust ([small-miners.md](small-miners.md)); shares can be sold for BCH through a hash time locked contract ([atomic-swap/bch-share-trading.md](atomic-swap/bch-share-trading.md)). |

### Bitcoin Cash additions

From the fork's plan ([bch-plan.md](bch-plan.md), "Decisions so far").

| Requirement | Status |
|---|---|
| Mainnet and chipnet run the same rules; only the network switch differs. | Met. |
| 1% donation by default, optional operator fee (1% when only its address is set), at most 10% each (no combined cap), enforced by the share chain. | Met. |
| CashAddr payouts, P2PKH share owners, canonical transaction order. | Met. |
| Stratum V2 first, with Noise encryption, both Job Declaration modes and Template Distribution. | Met; interoperability with independent clients is still being tested. |
| All code Rust. | Met. |
