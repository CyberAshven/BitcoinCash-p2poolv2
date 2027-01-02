# Known attacks and threat model

Well-studied attacks on mining pools, and how they apply to P2Poolv2 on
Bitcoin Cash. Adapted from upstream's draft "Handling Known Attacks" (its
docs, `handling_known_attacks.adoc`). Status is one of **mitigated**,
**partial** or **open**; nothing here is a proof, and mainnet has not
started.

At stake are the miners' payouts, the share chain's agreement (a node that
rebuilds a different coinbase forks off) and traded shares
([Trading shares for BCH](atomic-swap/bch-share-trading.md)). P2Poolv2 never
forks Bitcoin Cash: its blocks are ordinary BCH blocks.

## Attacks on the reward scheme

| Attack | Status | Why |
|---|---|---|
| **Pool hopping:** join early in a round, leave late (Rosenfeld 2011, [arXiv:1112.4980](https://arxiv.org/abs/1112.4980)) | mitigated | PPLNS, with a window of `K = 3` blocks of work at the paying block's difficulty (plan decision 11), so share difficulty changes do not bring timing back. |
| **Block withholding:** submit shares, discard block-grade hashes (Rosenfeld 2011, section 6.2) | open | A share carries its coinbase and merkle branch, not the block's transactions, so only the finder's node, or a Coinbase-Only declarator, can broadcast the block. A share whose block never reaches the chain earns nothing (`found-block-on-chain`, [A share that found a block](sharechain/current-chain.md#a-share-that-found-a-block)), so publishing a winning share and withholding its block gains nothing over discarding it. Discarding block-grade hashes still costs the pool the block, at the cost of the withholder's own reward. A block-finder bonus was deferred (decision 11): it costs a large withholder little. The dashboard's effort panel shows a pool finding fewer blocks than its work predicts. |
| **Miner's dilemma, pool infiltration:** mine inside a victim pool and withhold there (Eyal 2015, [arXiv:1411.7099](https://arxiv.org/abs/1411.7099)) | open | As block withholding. |
| **Fork after withholding (FAW), power adjusting withholding (PAW):** release a found block only when a competitor appears (Kwon et al., CCS 2017, [arXiv:1708.09790](https://arxiv.org/abs/1708.09790)), or shift hashrate between infiltration and own mining (Gao et al., CCS 2019) | open | A late block-grade share earns only if its block ends up on the chain (`found-block-on-chain`), then 9/10 if it is an uncle. Cutting uncle credit for block-grade shares stale when peers first saw them would also cost honest orphans, and needs modelling first. Per-address hashrate in Grafana helps spot PAW. |

## Attacks on the share chain

**Selfish mining** (Eyal and Sirer 2013, [arXiv:1311.0243](https://arxiv.org/abs/1311.0243);
Sapirshtein et al., [arXiv:1507.06183](https://arxiv.org/abs/1507.06183)):
withholding shares to orphan honest ones. Ten-second shares give latency more
weight. **Partial:** an orphaned honest share is still paid 9/10 as an
uncle, but on Bitcoin Cash its work does not count in fork choice: a share's
chain work is its own work only (#234). Upstream, since commit 604fe3ce, an
uncle's work counts in its nephew's chain work, and a withheld share may name
the public honest shares it races as uncles. Their work then counts for the
attacker's chain, while the honest chain cannot name shares it has not seen.
The payout simulator's `selfish-mdp` table finds the best attack, a Markov
decision process in the manner of Sapirshtein et al., checked against their
table 2 and played on the share tree (`p2poolv2_payout_sim/README.md`,
"Selfish mining, the best attack"). Under Bitcoin Cash's rule withholding
pays from 21% of the pool's hashrate when a part `gamma` 0.5 of the honest
hashrate takes the attacker's side of a tie (24% at `gamma` 0), and an
attacker at 30% gains 9.5% at `gamma` 0.5; under Bitcoin's rules, 25% (33%)
and 9.0%. With uncle work in fork choice it pays from 13% whatever `gamma`,
and an attacker at 30% gains 26%. A proposed uncle rule, that an uncle be a
sibling of one of the nephew's three nearest ancestors, cuts that gain to
17% but leaves the threshold at 13%. The model leaves out latency; on slow
and Tor-like links counting uncle work gave honest nodes no fewer stale
shares (#234). The SM1 and stubborn strategies of the `selfish-mining`
table are far from this optimum.

**Rewriting the share chain from a private fork:** a fork mined in private
that outgrows the public chain replaces it above the fork point, down to the
deepest reorg a node makes (121,063 shares, about 14 days). **Partial on
Bitcoin Cash:** a share's chain work counts its own work only (#234), so the
fork has to do the work itself and needs more than half the pool's hashrate.
While the pool is a small share of Bitcoin Cash's hashrate, that is cheap:
with 1 PH/s in the pool, a miner with 1% of Bitcoin Cash's hashrate needs
about 8 hours to redo 14 days of pool work. What is at risk is unpaid work
worth about three blocks, 0.94 BCH at one-minute blocks; coins already paid
are safe. Upstream, since commit 604fe3ce, a share's chain work also counts
the work of the uncles it names, and a fork's share may name public shares
one to three heights below it, whatever its difficulty. The share chain's
ASERT gives a miner mining alone easier shares, one every 10 seconds, and
each still adds a whole public share's work by naming one, so the fork gains
at every height whatever its own hashrate: 0.39% of the hashrate is enough
within the reorg limit at 10-second shares. Reported to upstream privately.

A running node refuses a heavier branch that forks more than 121,063 shares
below its confirmed tip and raises the `Refused` banner. That limit alone
does not protect a new node syncing from genesis, a node switched off for
more than 14 days, or any node while the share chain is younger than 14 days
(where `reorg_floor_for_tip` is 0); on proof of work alone, all three follow
the hidden branch. Three defenses address this (#374):

- **Unknown pool block alarm (#377):** watches the local Bitcoin Cash node
  for pool blocks whose share this node does not hold, and alarms from two
  unknown blocks within 14 days.
- **Trusted share checkpoints (#378):** chipnet releases carry a built-in
  share hash (none in the first 7 days after its share chain starts anew;
  mainnet will add one after launch; scalenet and regtest have `None`; the
  release workflow refuses a built-in hash older than 7 days), and operators
  on any network can set `[network] trusted_share = "HEIGHT:HASH"`
  from a node they trust. It protects new nodes, old-tip nodes, and young
  chains without skipping validation.
- **Deep-split stop (#379):** a node that is behind (`!is_current()`), sees
  two valid branches splitting more than `max_reorg_depth` below the better
  tip where the weaker branch has at least half the work since the split,
  and has no configured `trusted_share` above the split resolving it stops
  instead of choosing. It withdraws mining work, returns HTTP 503 on
  `/jd_prepare`, stops paging headers and fetching blocks from refused peers
  until disconnect, shows height, work, work since split, and time of both
  tips, and asks for `trusted_share`. The stop needs at least one honest
  peer and does not cover chains younger than 14 days; eclipsed nodes and
  young chains rely on `trusted_share`.

**Share withholding and timestamp games** (Chang, SecureComm 2020): timing
submissions, or skewing timestamps to lower the share difficulty.
**Partial:** full validation, header sync and block receipt all require a
share's time to be after the median of its 11 ancestors and at most 120
seconds in the future. The share chain's ASERT is anchored at each share's
parent (decision 12), which makes these rules matter more; integer
fixed-point aserti3 gives every node the same target.

**Stubborn mining, eclipse and partitioning** (Nayak et al. 2016,
[eprint 2015/796](https://eprint.iacr.org/2015/796); Heilman et al. 2015,
[eprint 2015/263](https://eprint.iacr.org/2015/263); Apostolaki et al. 2017,
[arXiv:1605.07524](https://arxiv.org/abs/1605.07524)): isolating nodes on a
stale tip, or splitting the network by routing. **Partial:** nodes cap
connections (`max_established_*`, `max_connections`), block addresses at run
time (`/blocked_ips`), and ask peers for headers on a stale tip. Outgoing
peers are spread over IPv4 /16 and IPv6 /32 groups, and saved anchors are
redialed first after a restart ([Outgoing peers](p2p-network.md#outgoing-peers)).
A new node finds peers through DNS seeds, Nostr relays of different operators
and built-in addresses, but mainnet and chipnet have one seed node each, so
list several `dial_peers` on different networks. There
is no alert when the tip stops; the Grafana node dashboard shows the peer
count in red at zero.

### Resource exhaustion

**Partial.**

- Message rates are capped per peer (`max_*_per_second`).
- The web port (API and dashboard) takes its connections from the same number
  of open files as the miners, the peers and the share store. It takes at most
  one for every twenty files the node may open, and never more than 3,276, the
  number for the 65,536 files that the node asks the system for when it
  starts. Further clients wait in the system's queue until a connection
  closes. A connection closes when the head of a request is not complete 35
  seconds after the connection opened or the last answer left, or when a
  request's body stands still that long. A WebSocket and a request being
  answered keep their place, and so does a client that does not read its
  answer. All visitors share the limit, so one of them can still keep the
  others off the web port, though not the miners and peers off the node. The
  container's health check asks the same port and fails then as well. Docker
  only shows that, but a supervisor that restarts unhealthy containers would
  cut off the miners.
- Shares whose parent is unknown wait in memory, at most 1,024 blocks and
  32 MiB, each for at most 10 minutes, oldest out first. At the low share
  target ceiling they are cheap, so a flood can push out honest shares
  waiting for a parent.
- Validated shares wait for the organise worker in a queue of at most
  512 shares and 64 MiB (validation waits for room); those whose parent is
  not yet validated wait in a buffer of at most 1,024 shares and 128 MiB,
  oldest evicted first. An evicted share stays stored and is re-validated
  when a share arrives on top of it.
- The share-transaction pool holds at most 1,000 transactions and 4 MiB,
  ranked by share units burned per byte, then arrival (decision 15). A full
  pool evicts the lowest only for one that outranks it; a conflicting spend
  is refused (first seen wins).
- Visitors of a public node send share transactions from its page "Give shares
  away", one a second and 20 at once for all of them together. A conflicting
  spend does not count, so one share is not enough to hold the others off.
  Somebody who moves a few shares of their own to and fro all the time still can,
  on several nodes at once. Peers have a limit of their own, and
  `POST /share_transaction` on one's own node has none.
- Vardiff sums saturate, and `maximum_difficulty` defaults to 2^32, so a
  very large `d=` cannot overflow.

## Attacks on miners

**Stratum hijacking and eavesdropping** (Recabarren and Carbunar, PETS
2017, [arXiv:1703.06545](https://arxiv.org/abs/1703.06545)) on plaintext
Stratum V1. **Mitigated for Stratum V2:** Noise encryption under the
operator's authority key, which miners pin (`sv2_authority_public_key`).
**Removed for Stratum V1:** the node serves no Stratum V1 and refuses its
settings. Stratum V1 devices reach the node through a translator on their
own LAN, such as Pickaxe, so their plaintext stays on that LAN.

**Coinbase size and stock firmware.** Upstream reports that stock Antminer
firmware accepts only about a dozen outputs, and many tiny addresses could
push small miners out of a capped coinbase (the "rich list" attack).
**Open** for firmware: of Bitcoin Cash hardware only an Avalon Nano 3 is
measured, which mined on a coinbase of 143 outputs (4,719 bytes); Stratum
V2 standard channels hash headers only and avoid any firmware limit. The
rich list attack finds no capped set: the coinbase pays every miner directly
up to 1,000,000 bytes (3,072 on a share that merge-mines tokens; plan
decision 14), smallest first, and pays those past the limit exactly through
a covenant payout tree ([Coinbase payout rule](architecture/bch-hybrid-payouts.md)).
Why there is no firmware cap: [Pool size limits](sharechain/pool-size.md)
and [the Bitcoin assumptions audit](bch-btc-assumptions-audit.md), A1 and M1.

## Bitcoin Cash chain risks

**A made-up or hostile BCH chain** fed to a node through its templates.
**Mitigated, and in use on chipnet:** shares carry the BCH headers they
build on, every node checks them (aserti3-2d and chipnet's difficulty-1 rule),
and a coinbase pays only work on its block's BCH chain, give or take one
block ([Mining on the current chain](sharechain/current-chain.md)). A hostile
fork is paid for at most its first two block intervals, and BCHN finalizes
blocks ten deep. Still run your own BCHN, or a Template Provider you trust,
well connected: your templates choose the chain your coinbases pay.

**Share-chain reorgs and traded shares.** **Partial:** payouts skip the
newest 100 shares, so a block's payout differs between forks only when they
split deeper than that, and moving payout rights are undone on reorgs. A
block spending an output the node never fetched is stored with an unknown
coinbase root instead of stalling a syncing node
([Pruning](architecture/pruning.md#missing-input-at-write-time)).

## For operators

- Keep BCHN's RPC and ZMQ on localhost.
- Set `maximum_difficulty` on a public node.
- Use Stratum V2 with authority keys for miners outside your LAN.
- List several `dial_peers`, and watch the peer count and the share chain
  tip in Grafana.
- Keep the clock in sync.
- Ensure the active trusted share is younger than 14 days when starting a
  new node or bringing back a node that was offline longer than 14 days:
  check `GET /trusted_share`, use a release younger than 7 days on networks
  that carry a built-in hash (a release may ship a hash up to 7 days old),
  or set `[network] trusted_share` from a node you trust. Watch the
  unknown-pool-block and deep-split banners on the dashboard.
- Put a rate-limiting reverse proxy in front of a public API
  (`public_dashboard = true`); the Ansible nginx role does this. It also holds a
  slow upload until it is complete, so nobody can keep the 16 places for
  visitors who send a transaction busy that way. Only the proxy can tell the
  visitors apart and limit the connections of each (`limit_conn` in nginx, 20
  in the role, where all addresses of an IPv6 /64 are one visitor). Someone
  with more than 160 IPv4 addresses or IPv6 /64s can still fill the web port.
- Set the API login (`p2poolv2_cli gen-auth`) also on a node whose API listens on
  localhost only. A web page open in a browser on the same machine can point a
  name of its own at that address (DNS rebinding), and without a login the
  node cannot tell the page from its operator.
- Never let a proxy add the API login to requests. It makes everyone who reaches
  it the operator, who can block the node's peers (`/blocked_ips`) and use the
  node's out-of-band service (`/out_of_band`). `public_dashboard = true` opens the dashboard
  to visitors without a login.
- On a public node with no login the routes of its operator answer nobody, so
  strangers cannot use them and neither can you. Set a login to use them.
