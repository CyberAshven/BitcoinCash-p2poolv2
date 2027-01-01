**The architecture files are LLM generated. The goal is make it easier
for new comers to the code base and other LLMs to quickly understand
the design and remain consistent with the design choices.**

# Metrics and Prometheus exposition

How P2Poolv2 exposes operational metrics to Prometheus/Grafana, where
each metric's data comes from, and the Grafana panel recommended for
each one.

## Model: pull-based exposition

Metrics are pull-based. Prometheus scrapes `GET /metrics` on the API
server (`p2poolv2_api/src/api/server.rs`), which returns a plain-text
Prometheus exposition. There is no push path; every value is either
accumulated in the metrics actor or computed live at scrape time.

The response is assembled from two kinds of source:

1. **Accumulated state** in the `MetricsActor`
   (`p2poolv2_lib/src/accounting/stats/metrics.rs`). Counters and gauges
   updated as shares are submitted and blocks are found. The actor owns
   a `PoolMetrics` struct; `PoolMetrics::get_exposition()`
   (`accounting/stats/prom.rs`) renders it to exposition text. This
   state is periodically persisted to `pool/pool_stats.json` under the
   log dir (`pool_local_stats.rs`) and reloaded on restart.

2. **Live scrape-time reads** added in the `/metrics` handler. These
   pull from other subsystems that already hold the data, so nothing
   needs to be duplicated into the metrics actor. Currently the coinbase
   reward distribution and the network difficulty are read live from the
   `JobTracker` (latest job template), the found bitcoin blocks and
   confirmed chain work are read from the store, the P2P health
   counters are read from the node actor (`NodeHandle::get_p2p_health`),
   the weak pool's counters from the pool itself
   (`NodeHandle::weak_pool_stats`), the weak ratio and band cap from
   the confirmed tip's header, and the node's checks are those of
   `GET /node_status` (`node_status.rs`).

```
mining.submit ---> MetricsActor (accumulated counters/gauges) --.
organise/confirm -> MetricsActor (effort, weak shares carried) -|
                                                                 |
JobTracker (latest job template) --- live read at scrape -------+--> GET /metrics
confirmed chain work (get_total_work) --- live read at scrape --|
FoundBlocks CF (get_latest_found_blocks) --- live read ---------|
node actor (Command::GetP2pHealth) --- live read at scrape -----|
weak pool (NodeHandle::weak_pool_stats) --- live read at scrape |
confirmed tip header (R and C) --- live read at scrape ---------|
                                                                 |
PplnsWindow (planned) --- live read at scrape ------------------'
```

## Cardinality rules

Prometheus creates one time series per unique label set. To keep the
series count bounded:

- **Never** put an unbounded, high-churn value (per-share hash, per-job
  id) in a label.
- Address- and worker-labeled series (`user_shares_valid_total`,
  `worker_*`, `coinbase_output`, and the planned
  `pplns_hashrate_distribution`) are bounded by the number of pool
  participants. Acceptable, but watch the active worker count.
- An SV2 extended channel that negotiated Worker-Specific Hashrate Tracking
  (`0x0002`) adds one worker per machine its shares name, at most 1,024 per
  channel (`MAX_WORKER_NAMES_PER_CHANNEL` in `stratum/sv2/mining.rs`); a
  new name past that counts as the channel's own worker. The names are
  local to this node, like every worker name.
- Block hashes are exposed only through `found_block_time_seconds`,
  `found_block_effort` and `orphaned_block_time_seconds`, each with at most
  100 series per scrape (`MAX_FOUND_BLOCK_METRICS`). Grafana can link each
  displayed block to a block explorer.

## Metric reference

### Share accounting (existing)

| Metric | Type | Source | Notes |
|---|---|---|---|
| `shares_accepted_total` | counter | actor | Accepted share count |
| `accepted_difficulty_total` | counter | actor | Sum of accepted share difficulty |
| `shares_rejected_total` | counter | actor | Submissions the node refused, for any reason: below the channel's target, stale, duplicate, or with a wrong job, time or version |
| `stale_shares_dropped_total` | counter | actor (emission worker) | Found shares dropped before reaching the share chain (see below) |
| `best_share` / `best_share_ever` | gauge | actor | Highest true difficulty (session / all-time) |
| `pool_difficulty` | gauge | scrape-time fill from job tracker | Current pool share difficulty (the newest prepared notify's ASERT target); 0.0 until the first notify |
| `start_time_seconds` / `last_update_seconds` | gauge | actor | Unix timestamps |
| `user_shares_valid_total{payout_address}` | counter | actor | Per-user valid shares (scaled by 2^32) |
| `worker_shares_valid_total{payout_address,workername}` | counter | actor | Per-worker valid shares |
| `worker_best_share*{payout_address,workername}` | gauge | actor | Per-worker best difficulty |
| `worker_last_share_at{payout_address,workername}` | gauge | actor | Per-worker last submission timestamp |

`stale_shares_dropped_total` counts found shares the emission worker drops
because no future block can reference them as uncles: the share's parent is
more than `MAX_UNCLES_DEPTH` below the mining base
(`ChainStoreHandle::is_beyond_uncle_depth_of_mining_base`). Stratum has already
accepted, credited and (if it met the block target) submitted these shares; a
stale share that meets its target block difficulty is stored and not counted.
Runtime-only, reset on restart. A steady rise means a miner is working on an old
job; restart that miner.

**Grafana:** *Stale shares dropped* on the private node dashboard, plotting
`increase(stale_shares_dropped_total[5m])` next to *Rejection Rate*. Zero is
normal; an occasional drop is a share that lost a race; a sustained non-zero
rate is a stuck miner.

### Coinbase reward distribution (existing) -- pool item #3

| Metric | Type | Source |
|---|---|---|
| `coinbase_output{index,address}` | gauge | live read of latest job coinbase |
| `coinbase_total` | gauge | live read of latest job template |

Emitted by `parse_coinbase::get_distribution()` at scrape time. Value is
per-output satoshis of the current job's coinbase.

**Grafana:** Pie chart, one slice per `address`. This is the intended
payout distribution for the next block. Compare visually with
`pplns_hashrate_distribution` (planned) to confirm payouts track
contributed work.

### Blocks found (Release 1) -- pool item #1

| Metric | Type | Source |
|---|---|---|
| `found_blocks_total` | counter | live read of `AcceptedFoundBlocks` CF |
| `found_block_time_seconds{blockhash,height,miner,network}` | gauge | live read of `AcceptedFoundBlocks` CF |
| `found_block_effort{blockhash,height,miner,network}` | gauge | join of `AcceptedFoundBlocks` with `AcceptedBlockEffort` CF |
| `orphaned_blocks_total` | counter | live read of `OrphanedFoundBlocks` CF |
| `orphaned_block_time_seconds{blockhash,height,miner,network}` | gauge | live read of `OrphanedFoundBlocks` CF |

Before PR #33 these were `bitcoin_blocks_found_total` and
`bitcoin_block_found_time_seconds`, and the per-user and per-worker series
were labelled `btcaddress` instead of `payout_address`. The dashboards in
`prometheus/grafana/` use the new names.

Only blocks the node accepted count (`store/found_block.rs`, store schema
14 and 14a). Confirmation records shares and uncles meeting their own
claimed BCH targets in `FoundBlocks` as unverified candidates, which the
API and these metrics leave out. A candidate becomes a find when a local
`submitblock` answers `accepted` or a valid `duplicate`, or when a
background worker (`node/found_block_verifier.rs`) finds the node's block
hash at the claimed height matching. Inconclusive, rejected and failed
submissions establish nothing, RPC failures only defer the check, and a
duplicate acceptance adds no find, so nodes can report different counts
while verification catches up. An accepted find is never deleted by a share
chain reorg.

**Orphaned blocks.** A Bitcoin Cash reorganisation can still take an
accepted block out of the node's best chain, more often with one-minute
blocks than with ten-minute ones. The same worker checks
every accepted block again each time the node's best block changes
(`getbestblockhash`), with `getblockhash` at the block's height, until the
node has finalized that height: 6,000 ticks below its tip
(`BCHN_FINALIZATION_TICKS`, ten ten-minute or a hundred one-minute blocks).
A block the node's chain no longer holds moves from `AcceptedFoundBlocks`
to `OrphanedFoundBlocks` under the same key, so `found_blocks_total` falls
by one and `orphaned_blocks_total` rises by one, and moves back if the node
reorganises to it again. RPC failures only defer a check. While the best
block is unchanged a round costs one `getbestblockhash`. The pool's orphan
rate is `orphaned_blocks_total / (orphaned_blocks_total +
found_blocks_total)`. An orphaned block keeps its effort snapshot and
still ends its round for `work_since_last_block`, as the live counter reset
when the node accepted it; nobody was paid by it, since a coinbase that is
not in the best chain never matures.

- **Recent blocks.** Each scrape exposes gauges for the latest 100
  entries by Bitcoin Cash height. The store counts all keys for
  `found_blocks_total` and decodes only the entries it returns.
  The limit affects the Grafana table and leaves the full history in
  the store, which `/found_blocks/summary` and the dashboard's blocks
  page read.
  `orphaned_block_time_seconds` keeps the same limit, and
  `orphaned_blocks_total` counts every orphan.

The stratum submit handler still submits the block on a local find; what
each node answered is counted in `found_block_submissions_total` (below).

**Grafana:**
- *Blocks found*: Stat of `found_blocks_total` (instant).
- *Found blocks table*: a Table panel over
  `found_block_time_seconds * 1000` (Instant query, Format =
  Table, value unit `dateTimeAsIso`). The `network` label is the node's
  `stratum.network` in bitcoin core names; a Bitcoin Cash node derives it
  from `bitcoin_cash_network`: `main` on mainnet, `test` on chipnet,
  `regtest` on regtest. The query maps it to an `explorer` label with
  `label_replace`: `https://blockchair.com/bitcoin-cash` for `main` (or
  `mainnet`) and `https://chipnet.imaginary.cash` for `test` (or
  `chipnet`). A data link on the `blockhash` field points at
  `${__data.fields.explorer}/block/${__value.raw}`; the `explorer` and
  `network` columns are hidden with a field override (not removed by the
  organize transform, which would make them unavailable to the link).
  Regtest has no public explorer, so its links do not resolve. The
  `miner` label is shown as "Payout address".

### Pool-wide sharechain hashrate (Release 2) -- pool item #2

| Metric | Type | Source |
|---|---|---|
| `sharechain_work_total` | counter | live read of `get_total_work()` |

The cumulative confirmed-chain work at the tip, read live from the store
(`ChainStoreHandle::get_total_work`) and converted from the 256-bit
`bitcoin::Work` to an f64 (`work_to_f64` in `server.rs`). Chain work is
measured in expected hashes, so pool hashrate is just
`rate(sharechain_work_total[window])` -- no scaling factor.

Why the confirmed-chain work and not a per-share accumulator:

- **Reorg-safe.** The value always reflects the canonical confirmed
  tip, so a reorg to a higher-work tip is naturally accounted for; there
  is no double-counting from re-promoted blocks.
- **Restart-safe and node-consistent.** `chain_work` is persisted in
  block metadata and is deterministic from the chain (like Bitcoin's
  chainwork), so it survives restarts and agrees across nodes. It also
  survives pruning, since the tip metadata carries the cumulative scalar
  rather than re-summing shares.
- **Named uncle work on Bitcoin only.** On Bitcoin `chain_work` sums the
  work of the main-chain shares and of every uncle they name, each uncle
  once, and undercounts total pool hashrate by the orphan rate: a share no
  nephew names adds nothing. On Bitcoin Cash it sums the main-chain shares
  only (`own-work`) and undercounts by the stale rate, uncles included.
  This mirrors how Bitcoin network hashrate is estimated from chainwork and
  is the accepted trade-off for reorg-safety.

**Only emitted while the chain is current** (`ChainStoreHandle::is_current`
-- confirmed tip within `MAX_TIP_AGE_SECS` = 300s of now). During sync the
confirmed tip advances by the whole backlog in a short wall-clock window,
which would make `rate()` report replay speed as an inflated hashrate.
Suppressing the sample during sync leaves a gap instead; because the 300s
threshold matches Prometheus's default staleness, `rate()` does not bridge
the sync jump when work resumes. A quiet pool (no shares for >5 min) also
gaps out, which is the honest reading -- no recent work, no hashrate.

**Grafana:** Time series of `rate(sharechain_work_total[5m])` and
`rate(sharechain_work_total[1h])` (hashes/s), matching the 5m/1h pair
on the node hashrate panel.
This measures the whole pool (every node sees the full confirmed chain),
not just locally connected miners. Expect gaps during sync and idle
periods.

### Block effort (Release 1 + 2) -- pool item #5

| Metric | Type | Source |
|---|---|---|
| `work_since_last_block` | gauge | actor (organise/confirm path) |
| `network_difficulty` | gauge | live read of latest prepared template |

`work_since_last_block` accumulates the pool difficulty of each confirmed
sharechain share (via `MetricsMessage::RecordConfirmedShare` from the
organise worker's `record_confirmed_block`) and resets
(`MetricsMessage::ResetBlockEffort`) after a newly recorded accepted pool
block: a positive local submission verdict or the background verifier's
matching chain hash, so blocks found by other nodes' miners count too. A
share merely meeting its claimed BCH target never resets effort, and a
duplicate acceptance resets it only once. This makes it a pool "round luck"
metric (>100% means the pool is overdue for a block). No counter is
persisted: `ChainStoreHandle::work_since_last_block` reads the work from the
share chain, its chain work at the confirmed tip less that at the share of
the last accepted find (or genesis). The node reads it at startup, so work
already done survives a restart, and the verifier after each find it
records. A find has no share when its hash met a minimum-difficulty target and
was too weak for one, which is ordinary on chipnet. The work then counts from
the height the share chain had just after that find reset the counter, kept
beside its effort snapshot (store schema 14b).
A find without a share from before this height was kept is passed over when a
find at a greater Bitcoin Cash height has a share or a kept height. When it
is the newest find, the counter starts at zero with a warning, and in a
running node it goes on as counted: counting back past that find would
overstate the effort. Uncles are excluded so it tracks the
same confirmed-chain work basis as `sharechain_work_total`.
`network_difficulty` is the
mainnet-relative difficulty (`difficulty_float`) of the chain difficulty in
force for the latest prepared template's parent when its BCH header is known
(`ChainStoreHandle::chain_difficulty_for_prev`, the parent's required nBits
under `BchHeaderRules::sizing_bits`), so a minimum-difficulty template on
chipnet does not read as difficulty 1; elsewhere it falls back to the
template's `bits`. Both use the same units as the accumulated share
difficulty. The
numerator and denominator are emitted separately so the effort formula
lives in Grafana.

Accumulation is **skipped while syncing** (`is_current` is false): during
sync `record_confirmed_block` replays the whole backlog and `work_since_last_block`
never resets (no real bitcoin block is found during replay), so it would
balloon to the entire chain's work and report an absurd effort. Only
real-time confirmed shares count. Once the chain is current again the
acceptance verifier reads the work from the share chain, so what was mined
while the node was off or syncing counts too, from the last find on. A
candidate verified long after it was found cannot erase current-round effort
for the same reason.

**Grafana:** Gauge or Bar gauge of
`work_since_last_block / network_difficulty`. Values around 1.0 (100%)
are expected luck; higher means the pool is running "unlucky" on the
current block.

**Effort of a found block.** `found_block_effort{blockhash,height,miner,network}`
is the work the share chain gained from the pool block before it to the
block's own share, over the difficulty of the header that claimed the block
(its own nBits, the units of `network_difficulty`). Near 1.0 is expected
luck; `* 100` is the percent the dashboards' blocks tables show, and
`/found_blocks` carries it as `effort`. The work is the difference of the two
shares' chain work, read with the block (`Store::found_block_effort`), so
a node that was off or syncing when the block was found tells the same as the
others, and nothing the live counter missed can enter it. An orphaned block
counts as a block before, on the nodes that saw it accepted; the first find
counts from the genesis share. A block whose share is not in the share chain
(one below the pool's difficulty, which only its finder's node knows) has the
work of the effort reset at its submission (`AcceptedBlockEffort`, store schema
14b). The block after it counts from the height the share chain had at that
reset. Where that height is unknown or not below its own share, it has the work
of its own reset too. A block without that work has no line, never a zero, and
`effort: null`.

**Effort on `/found_blocks` and the node's pages.** Both re-derive the effort
denominator at read time (`ChainStoreHandle::effort_inputs`) rather than
using the block's own nBits, which on a test network that allows
minimum-difficulty blocks can be the proof-of-work limit (difficulty 1)
while ASERT requires far more of the height; a formula over that pair reads
as millions of percent. So `effort.network_difficulty` is the **chain
difficulty in force**: the required nBits of the found block's bitcoin prev
under `BchHeaderRules::sizing_bits` (ASERT without the minimum-difficulty
allowance), computed from the share header's `bitcoin_header.prev_blockhash`
and this node's BCH header store. A find whose share never entered the
share chain (a below-pool-difficulty share) has no share header, so the
denominator then comes from the found block's own header's bitcoin prev --
the header feeder keeps near-tip headers independently of shares. Where
the chain still cannot be determined
(Bitcoin node, scalenet, unknown prev header) it falls back to the block's
own nBits.

The correction is a read-time annotation; the
`found_block_effort` gauge is unchanged. The live `network_difficulty`
and effort denominator use the same chain-difficulty lookup through
`ChainStoreHandle::chain_difficulty_for_prev`, so live effort and
`/found_blocks` agree during a minimum-difficulty template.

### Found block submissions

| Metric | Type | Source |
|---|---|---|
| `found_block_submissions_total{node,outcome}` | counter | `MetricsActor`, from `stratum/block_submit.rs` |
| `found_block_submit_retries_total{node}` | counter | `MetricsActor`, from `stratum/block_submit.rs` |

Counted when this node's miners find a block and it goes to a BCHN node with
`submitblock`. `node` is `primary` for `[bitcoinrpc]` and `extra1`, `extra2`
and on for the `[[submit_nodes]]` entries in file order; it never carries a
URL, which may hold credentials. `outcome` is `accepted`, `duplicate` (the
node already had the valid block), `inconclusive` (stored without a verdict,
for example after losing a first-seen race at the same height), `rejected`
(a reject reason) or `failed` (no answer within the two-minute retry window,
or the request itself refused, such as a wrong password). Retries count the
attempts sent again after a connection error, time-out or busy node.
Runtime-only: the counters reset on restart. A block sent to a Template
Provider is counted only at the extra nodes; the provider's RPC fallback and
the simulation count nothing.

**Grafana / alerting:**
- *A found block not taken*: `increase(found_block_submissions_total{node="primary",outcome=~"rejected|failed"}[1h]) > 0`.
- *A flaky BCHN connection*: `increase(found_block_submit_retries_total[1d]) > 0`.

### P2P health

| Metric | Type | Source |
|---|---|---|
| `p2p_connected_peers` | gauge | live read of node connection tracker |
| `p2p_outgoing_peers` | gauge | live read of node outgoing peer target |
| `p2p_incoming_peers` | gauge | connected peers less outgoing peers |
| `p2p_outgoing_target_dials_total` | counter | node outgoing peer target |
| `p2p_connections_total` | counter | node connection tracker |
| `p2p_ping_failures_total` | counter | node connection tracker |
| `p2p_connections_closed_unresponsive_total` | counter | node connection tracker |
| `p2p_connections_refused_total` | counter | node connection tracker |
| `p2p_outbound_failures_total` | counter | node request-response handler |
| `p2p_inbound_failures_total` | counter | node request-response handler |
| `p2p_responses_dropped_total` | counter | node request-response handler |
| `p2p_response_queue_depth` | gauge | live read of response worker queue |
| `p2p_share_relay_messages_total` | counter | node actor, at each share broadcast |
| `p2p_share_relay_bytes_total` | counter | node actor, at each share broadcast |
| `p2p_share_relay_whole_bytes_total` | counter | node actor, at each share broadcast |
| `p2p_share_relay_prefilled_weak_shares_total` | counter | node actor, at each share broadcast |
| `p2p_share_rebuilds_total` | counter | node, at each share relayed without payouts it rebuilt |
| `p2p_share_rebuilds_fetched_whole_total` | counter | node, at each share relayed without payouts it fetched whole |
| `p2p_share_rebuild_microseconds_total` | counter | node, time spent rebuilding those coinbases |
| `p2p_share_rebuild_max_microseconds` | gauge | node, longest single rebuild since start |

The counters are plain integers kept where their events happen and updated
on the node actor loop. They are **not** sent to the `MetricsActor`: every
`MetricsHandle` call awaits a reply, and the node actor loop must never await
(see `async-flow.md`). The `/metrics` handler asks the node for a
`P2pHealth` snapshot (`node/p2p_health.rs`) with a 1 s timeout and appends
its exposition; if the node does not answer, the P2P series are omitted from
that scrape. The counters are runtime-only and reset on restart, which
`rate()` and `increase()` handle. There are no labels: peer ids are
unbounded and churn.

`p2p_connections_closed_unresponsive_total` counts connections closed after
`PING_FAILURE_THRESHOLD` consecutive ping failures -- a connection that
negotiated but could not exchange messages (the 2026-09-17 fork).

`p2p_connections_refused_total` counts connections, incoming and outgoing,
that the connection limits (`max_established_*`, `max_pending_*`) refused. A
peer that dials again while connected, or more peers than
`max_established_incoming`, shows here. Before #160 each such refusal also
lost requests without an outcome.

`p2p_outgoing_peers` counts connected peers with at least one outgoing
connection and `p2p_incoming_peers` the rest of `p2p_connected_peers`.
`p2p_outgoing_target_dials_total` counts dials started because the node had
fewer outgoing peers than `[network] target_outgoing_peers`
(`node/outgoing_peer_target.rs`; see `docs/p2p-network.md`).

The share relay counters count the share messages a node sends its peers
when it relays a new share, one a peer, and their encoded payload bytes.
`p2p_share_relay_whole_bytes_total` counts what the same messages would
take with every weak share whole, and
`p2p_share_relay_prefilled_weak_shares_total` the weak shares sent whole
beside the hashes
([relay by hash](share-processing-pipeline.md#shares-relayed-with-their-weak-shares-by-hash)).
The rebuild series cover shares relayed without their payouts
([relay without payouts](share-processing-pipeline.md#shares-relayed-without-their-payouts)).
Answers to block requests in sync are not counted.

**Grafana / alerting:**
- *P2P is up but broken* -- the signature of the 2026-09-17 incident:
  `rate(p2p_outbound_failures_total[5m]) > 0 and p2p_connected_peers > 0`
  sustained for 10 minutes.
- *Below the outgoing target*: `p2p_outgoing_peers` under
  `target_outgoing_peers` for an hour while
  `rate(p2p_outgoing_target_dials_total[5m]) > 0`: the node knows peers but
  reaches too few of them.
- *Unresponsive connections*: `increase(p2p_connections_closed_unresponsive_total[1h])`
  as a stat; occasional closes are recovery working, a steady rate means a
  flaky link.
- *Response backlog*: `p2p_response_queue_depth` and
  `rate(p2p_responses_dropped_total[5m])`; drops during catch-up mean the
  response worker is falling behind.
- *Bytes a relayed share message*:
  `rate(p2p_share_relay_bytes_total[5m]) / rate(p2p_share_relay_messages_total[5m])`,
  beside the same with `p2p_share_relay_whole_bytes_total`.

### Node checks

| Metric | Type | Source |
|---|---|---|
| `node_check_level{check}` | gauge | the checks of `GET /node_status`, made at scrape time |

`check` is `bitcoin_node`, `share_chain`, `peers` or `mining`, and `clock`
only while the clock is wrong. The value is 0 (good), 1 (notice: it passes,
or is worth a look) or 2 (urgent: somebody has to act); the dashboard says
what to do. While the node starts, and so while it waits for its Bitcoin Cash
node, `/metrics` answers 503 and there is no series.

**Grafana / alerting:**
- *Somebody has to act*: `max by (instance) (node_check_level) == 2`.
- *Down, or still starting*: `absent(node_check_level)` for 5 minutes. It fires
  only when no node at all has the series, so with several nodes make one rule
  for each: `absent(node_check_level{instance="..."})`.

### Weak shares (Bitcoin Cash)

Weak shares are easier proofs of work that later shares carry
([Weak shares](../sharechain/small-miners-design.md#3-weak-shares)). A
node checks them in the weak share worker (`node/weak_share_worker.rs`),
keeps the ones that pass in its weak pool (`shares/weak_pool.rs`), relays
them, and fills its own shares from the pool. Sources: the weak pool, read
at scrape time, except the two `carried` counters (the actor) and the two
`sharechain_*` gauges (the confirmed tip header).

| Metric | Type | Counts |
|---|---|---|
| `weak_shares_found_total` | counter | found by this node's miners and passed |
| `weak_shares_received_total` | counter | from peers and passed |
| `weak_shares_relayed_total` | counter | queued for relay to every peer but the sender |
| `weak_shares_carried_by_node_total` | counter | carried by shares this node's miners found (stratum submit path) |
| `weak_shares_carried_on_chain_total` | counter | carried by confirmed shares, any node's (organise worker), only while current |
| `weak_shares_expired_total` | counter | dropped uncarried: parent more than `WEAK_DEPTH` below the tip, or room made in a full pool for a newer parent |
| `weak_shares_refused_total{reason}` | counter | not taken, by reason (below) |
| `weak_pool_size` | gauge | waiting in the pool for a carrier |
| `weak_pool_waiting_for_parent` | gauge | held unchecked until their parent arrives |
| `weak_shares_filled_from_pool_total` | counter | of shares relayed by hash, filled from the pool |
| `weak_shares_prefilled_total` | counter | prefilled by the sender and filling a gap |
| `weak_shares_prefilled_unused_total` | counter | prefilled but already in the pool |
| `weak_shares_fetched_for_shares_total` | counter | lacking, not prefilled, then sent on `GetCarriedWeakShares` |
| `weak_share_fills_fetched_whole_total` | counter | shares relayed by hash not filled (no answer in 10 s, too few, or not rebuilding the weak root), fetched whole |
| `sharechain_weak_ratio` | gauge | the tip's weak ratio `R`: weak target over the minimum |
| `sharechain_band_cap` | gauge | the tip's band cap `C`: how many times harder than the minimum a share may be |

`reason` is one of a fixed set, so the series stay bounded:

| Reason | A weak share that |
|---|---|
| `duplicate` | had a proof of work that already passed, or was already held |
| `rate_limited` | came from a peer sending faster than its rate |
| `invalid` | broke a share-chain rule |
| `unchecked` | could not be checked: a store read failed, or needed data can no longer arrive |
| `pool_full` | found the pool full of weak shares on parents no older than its own |
| `too_deep` | had a parent too deep for a share on the tip to carry it |
| `unknown_parent` | did not get its parent, or a pending check, within `WEAK_DEPTH` share periods, or was the oldest held when room was needed |
| `invalid_parent` | was mined on a share this node holds as `Invalid`: refused unchecked, or dropped from the pool when the parent was found invalid after it was pooled |

A weak share dropped on a full worker queue is not counted. All these
counters are runtime-only and reset on restart. Bitcoin and Hydrapool nodes
keep no weak pool: they omit the pool's series, and their carried counters
stay at zero. The two `sharechain_*` gauges are omitted while the tip is not
a Bitcoin Cash share.

**Grafana / alerting:**
- *Weak share flow*: `rate()` of the found, received, relayed and carried
  counters over 5 minutes.
- *Weak shares that missed their carrier*:
  `rate(weak_shares_expired_total[1h]) / rate(weak_shares_received_total[1h])`.
- *Refusals*: `sum by (reason) (rate(weak_shares_refused_total[5m]))`;
  `invalid` or a jump in `rate_limited` points at a misbehaving peer.
- *Difficulty state*: `R` and `C` as stats; `R` falls while shares carry
  more than half the cap of weak shares, and `C` grows while heavy miners
  are held back by it.
- *Weak shares of relayed shares*: `rate()` of the filled-from-pool,
  prefilled and fetched counters; fetches are round trips, unused prefills
  are waste, and a rise in `weak_share_fills_fetched_whole_total` means a
  peer that does not answer.

### Unknown pool blocks (Bitcoin Cash)

Emitted at scrape time from `p2poolv2_lib::node::unknown_pool_blocks::current()`
when `cash_network` is set (`GET /unknown_pool_blocks` exposes the full JSON
snapshot and recent block list):

| Metric | Type | Labels | Meaning |
|---|---|---|---|
| `unknown_pool_blocks_recent` | gauge | `group` (`same_line`, `other_line`, `no_tag`) | Unknown pool blocks inside the trailing 14 days of BCH chain time |
| `unknown_pool_blocks_total` | counter | `group` (`same_line`, `other_line`, `no_tag`) | Distinct unknown pool blocks detected since process start |
| `unknown_pool_blocks_alarm` | gauge | none | `1` when two or more unknown pool blocks appeared within 14 days, else `0` |

## Planned metrics (later releases)

These are documented here so the design is visible; they are not yet
emitted.

### Miner hashrate distribution from PPLNS (Release 3) -- pool item #4

`pplns_hashrate_distribution{address}` (gauge): each miner's weighted
difficulty over the PPLNS window, read live from `PplnsWindow` at scrape
time. Grafana renders it as a pie chart that cross-checks against the
coinbase distribution.

## Adding a metric

- If the value is naturally accumulated as shares/blocks are processed,
  add it to `PoolMetrics`, update it via a `MetricsMessage`, and render
  it in `get_exposition()`. Remember to persist it in
  `pool_local_stats.rs` (both the `FilteredPoolMetrics` serializer and
  `PoolMetrics::load_existing`) if it must survive restarts.
- If the value already lives in another subsystem, read it live in the
  `/metrics` handler instead of duplicating it into the actor.
- Keep label sets bounded. Document the new metric in this file with its
  type, source, and Grafana panel.
- Follow Prometheus naming conventions:
  - Counters (monotonic) end in `_total` as the trailing token
    (`sharechain_work_total`, not `sharechain_total_work`).
  - Use base-unit suffixes: `_seconds` for times/timestamps
    (`found_block_time_seconds`), `_bytes` for sizes.
  - `_count`, `_sum`, `_bucket` are reserved for histogram/summary
    components -- do not use them on plain counters or gauges.
  - `_info` is for info metrics whose value is always `1` and whose data
    lives in labels; do not use it for a gauge that carries a real value.
  - Gauges take no `_total` suffix.
