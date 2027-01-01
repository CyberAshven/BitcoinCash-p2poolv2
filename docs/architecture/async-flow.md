**The architecture files are LLM generated. The goal is make it easier
for new comers to the code base and other LLMs to quickly understand
the design and remain consistent with the design choices.**

# Async Flow and Concurrency Model

## Start-Up

`build_node` (`p2poolv2_node/src/lib.rs`) opens the API's port before anything
it may have to wait for, so an operator sees what a start is waiting for:

1. **Bitcoin node watcher** (`node/bitcoin_node_watch.rs`) -- one task asks the
   node in `[bitcoinrpc]` how it is every 10 seconds, for as long as P2Pool
   runs, and publishes the answer on a `watch` channel. The start waits on that
   channel for the first answer, and the dashboard reads the newest one: no page
   and no request asks the node how it is.
2. **API server** (`ApiServer::open`) -- binds the port and serves
   `starting.rs`: pages with the node's status, `/node_status`, and `503` for
   the rest. `build_node` publishes each stage it enters on a second `watch`
   channel.
3. **The store**, opened and checked before the wait: a store that this
   version cannot use ends the start at once, not after hours of syncing.
4. **The checks and the sync** (`preflight.rs`) -- whatever the node answers
   is waited out. A refused login and another chain need somebody, who may put
   them right at that node, so the page keeps saying what to do and the log
   repeats it as an error every minute; an exit would end both.
5. **The actor and stratum**, as below.
6. **`ApiServer::serve_node`** -- hands the running server the full router. The
   listener takes the newest router from a `watch` channel for each request, so
   the port never closes in between.

## The Node Actor Loop

`NodeActor::run` (`node/actor.rs`) owns the libp2p `Swarm` and is the only
task that polls it or calls it. It is a **non-blocking dispatcher**:

> Every `select!` arm body is a short synchronous handler. It either calls the
> `Swarm` directly (the loop owns it) or hands work to a worker through a
> bounded channel with `try_send`. No arm body awaits.

The arms:

| Source | Handler | What it does |
|---|---|---|
| `swarm.select_next_some()` | `Node::handle_swarm_event` | Connection lifecycle, identify/ping/kademlia, request-response dispatch |
| `swarm_rx` (outbound ops) | `on_swarm_send` | Executes `SwarmSend` from workers: `send_request`, `send_response`, block broadcast, disconnect |
| `command_rx` (control plane) | `on_command` | `GetPeers`, `SendToPeer`, `BlockIp`, `Shutdown`, ... answered on oneshot replies |
| `workers.join_next_with_id()` | `on_worker_exit` | Supervision: a fatal error or panic in any worker stops the node |
| `share_transaction_relay` (Bitcoin Cash) | `on_relay_transaction` | Sends a share transaction the pool accepted to every connected peer but its source, as `Transaction` requests |
| reconnect / sync-retry / kademlia intervals | inline / `on_sync_retry_tick` | Periodic swarm maintenance. The sync retry (60s, only while not current) is skipped while the confirmed tip keeps moving: during body sync each retry reply re-runs the missing-block scan on the ResponseWorker and stalls block responses, and every case the retry rescues (rejected batch, dead peer, dropped body, drained fetcher) stops the confirmed tip anyway |

The invariant is enforced by types: `handle_swarm_event` and the
request-response handlers are plain `fn`s, so an `.await` on a channel send
inside them does not compile. Code on the loop sends on the swarm through the
`RequestSender` trait (`send_request`, `disconnect_peer`) and builds messages
with the synchronous `build_handshake_message` / `build_getheaders_message`.
A non-async `#[test]` calling `dispatch_response` guards this.

**Why it matters.** The loop is the sole consumer of `swarm_tx`. If an arm
awaited a send on `swarm_tx` while the channel was full, nothing would drain
it and the node would stop answering P2P traffic and commands entirely -- the
2026-09-19 deadlock. With synchronous arms the loop drains `swarm_tx` every
iteration, so producers sending on it see bounded backpressure that always
completes.

**What may still run inline.** Driver-owned state (`connection_tracker`,
`peer_reconnector`, peer block knowledge) is updated in place; it has a single
owner and needs no lock. Three low-frequency handlers read the store on the
loop: the handshake on connection, the sync-retry locator, and
`Command::GetPplnsShares`. They are infrequent, so the read is accepted; if
profiling ever shows loop stalls, move them to `spawn_blocking` or a worker.

**Shutdown.** The miners go first. `NodeRunner::run` stops the Stratum server
and waits until their connections have ended, each after the share it has
handed in, for up to 5s (`let_connections_end`). Only then it sends
`Command::Shutdown`.

Every exit breaks the loop with a `StopReason` and runs one teardown,
`shut_down`: it stops the per-peer services, lets the EmissionWorker store the
shares that are still in its channel, for up to 5s (`store_last_shares`), stops
all workers, and only then answers `Command::Shutdown`, or, for a fatal stop
(worker failure, closed command channel), signals `stopping_tx`, which the node
binary treats as an error exit. A share that is only stored is checked at the
next start if it is on the candidate chain (`seed_revalidation`). A sibling of
it stays unchecked, so no share names it as an uncle. The other workers are
cancelled at their current await point; durable effects go through the
StoreWriter's atomic batches and in-memory state is rebuilt on restart, so
there is nothing to clean up.

A worker that is computing goes on to its next await point, and a send to a
worker that is gone fails at once. So each one ends before those it sends to:
the ResponseWorker, the EmissionWorker, the OrganiseWorker, the BlockReceiver,
then the others together (`stop_first`). The OrganiseWorker and the
ValidationWorker send to each other, so the checks of shares can find the
OrganiseWorker gone. They take that as the stop, not as a fault
(`hand_to_organise_worker`).

## Workers and Channels

Heavy work runs on dedicated tasks, all spawned into the actor's `JoinSet`
except the per-peer services, which the request-response handler holds in one
of its own, and the StoreWriter thread:

- **ResponseWorker** -- runs `handle_response` for inbound responses
  (`ShareHeaders` can mean up to `MAX_HEADERS_IN_RESPONSE` (600)
  `organise_header` calls). One task, FIFO, so each peer's header batches
  stay in order.
- **Per-peer service tasks** -- Tower stack (rate limit, inactivity) running
  inbound request handlers; one per connected peer.
- **BlockReceiver** -- persists received share blocks, resolves dependencies,
  queues validation.
- **BlockFetcher** -- distributes `GetData` requests across peers with timeouts.
  A block a peer answers `NotFound` for, sends a copy of that this node
  cannot use, or had in flight when it disconnected, is asked of another
  peer; one every peer failed is asked again a minute later.
- **ValidationWorker** -- context-free validation, one spawned task per block,
  concurrency capped by a semaphore sized to the CPU count. Each block is
  checked once at a time: the loop keeps the blocks it has received and not
  finished checking, in a queue bounded like its channel, and tasks report
  their end back on an unbounded channel, one message per task, so the loop
  alone owns that state and no task waits on it.
- **OrganiseWorker** -- serial candidate-to-confirmed promotion.
- **Weak share header check helpers** (Bitcoin Cash) -- the header checks of
  the weak shares a share carries run in its validation task on the calling
  thread plus scoped helper threads (`utils/parallel.rs`), at most one fewer
  than the CPUs across the node; a caller that finds none free checks alone.
  The verdict is the first failing weak share's in carried order.
- **FoundBlockVerifier** -- on Bitcoin Cash, checks candidate block hashes
  against BCHN's chain independently of share confirmation. RPC failures
  defer accounting and do not stop share processing. Positive acceptance is
  persisted through StoreWriter before resetting runtime block effort.
- **EmissionWorker** -- turns stratum shares into share blocks (P2Poolv2
  mode).
- **PplnsShareWorker** -- stores hydrapool PPLNS shares that met their session
  difficulty; spawned by `build_node`, outside the actor.
- **StoreWriter** -- serializes all RocksDB writes on a `spawn_blocking` thread.
- **Electrum supervisor** -- runs the optional Electrum wallet server
  (`p2poolv2_electrum`); spawned by `build_node`, outside the actor, only
  when `[electrum] enabled = true`. See below.

Every channel is bounded, and every edge has an explicit policy:

| From -> To | Capacity | Policy on full |
|---|---|---|
| Actor -> per-peer service | max(rps, 16) | `try_send`; disconnect the peer |
| Actor -> ResponseWorker | 1024 | `try_send`; warn and drop (header sync re-requests, fetcher times out) |
| Actor -> BlockFetcher (`PeerRemoved`, `PeersUpdated`) | 8192 | `try_send`; warn (in-flight requests time out; the next handshake sends the peers again) |
| Workers / services -> Actor (`swarm_tx`) | 100 | awaited send; bounded because the actor always drains |
| ResponseWorker -> BlockReceiver | 8192 | awaited send |
| BlockReceiver -> ValidationWorker | 8192 | awaited send |
| BlockReceiver -> BlockFetcher | 8192 | awaited send |
| ValidationWorker, OrganiseWorker -> BlockReceiver (shares a check or the payout window lacks) | 8192 | `try_send`; drop (the next check that lacks them names them again) |
| EmissionWorker -> ValidationWorker | 8192 | awaited send |
| Stratum connection -> PplnsShareWorker | 1000 | awaited send (enqueue only) |
| ValidationWorker -> OrganiseWorker | 512 | awaited send, holding the validation permit |
| Validation task -> ValidationWorker loop (check finished) | unbounded, one message per task | send never blocks; bounded by the tasks, which the permits bound |
| OrganiseWorker -> ValidationWorker (stranded re-drive, re-validation windows) | 8192 | `try_send`; skip (next arrival re-drives); a window after the first waits for room for all of it |
| ResponseWorker -> OrganiseWorker (candidate changed signal) | 1 stored permit (`Notify`) | `notify_one`, never blocks; repeats collapse into one permit, never lost |
| Share transaction pool -> Actor (relay, Bitcoin Cash) | 256 | `try_send`; drop the relay (the transaction stays in the pool and is mined) |
| OrganiseWorker (`Share`), actor (`Peer`) -> monitoring broadcast (API `/ws` clients, Electrum tip watcher) | 256 | `broadcast` send, never blocks; a receiver that falls behind gets `Lagged` and skips ahead |

**The cycle rule.** The channel graph must have no cycle of awaited sends.
Where a cycle is unavoidable, at least one edge in it is non-blocking:

- `swarm_tx` <-> actor: the actor never awaits; it drains `swarm_tx` and
  hands inbound work out with `try_send`.
- Validation <-> Organise: validation awaits `organise_tx`; organise reaches
  validation only through `try_send`.
- BlockReceiver <-> Validation and Organise: the block receiver awaits
  `validation_tx`, and validation awaits `organise_tx`; both workers reach the
  block receiver only through `try_send` (`report_missing_shares`).

**Validation permits.** A validation task holds its semaphore permit until it
finishes, including the broadcast send on `swarm_tx`. The permit therefore also
bounds how many validated blocks can wait on a full `swarm_tx`. Releasing it
before the broadcast would let tasks pile up without limit, so do not.

When adding a channel, add it to this table with its capacity and policy, and
check that it does not close a cycle of awaited sends.

## A Stop During the Start

`build_node` returns once every worker runs. Until then it can wait for hours:
for the Bitcoin node to sync, for an answer that does not come, for the first
walk of the headers. So `unless_stopped` (`p2poolv2_node/src/signal.rs`) races
the whole start against the `ShutdownReason` channel and drops it where it
waits. A signal ends it with exit code 0, a worker that has failed with 1.

A step of the start therefore must not need a later one to leave the store
whole. The genesis share is one command to the store writer, which writes what
it was sent before it ends. The header walk stores chunks from which the next
start goes on, and the first round of that start indexes the headers that were
left out. Once the node has started, `NodeRunner::run` listens to the same
channel and shuts the workers down in order.

## Electrum Server Supervision

The Electrum server is the one task whose failure does not stop the node.
Every other worker failure is fatal (actor supervision above, and the
`ShutdownReason::Error` sends in `build_node`), because those tasks are the
node's job. Electrum is opt-in, read-only and not needed for mining, so
`start_electrum_server` runs it under its own supervisor:

- `supervise` loops `run_server`. A returned error (bind failure, or
  `MAX_CONSECUTIVE_ACCEPT_ERRORS` accept failures in a row) is logged and
  the listener is rebound after a backoff of 1s doubling to 60s, reset once
  an instance has run longer than 60s. It retries for as long as the node
  runs and never sends a `ShutdownReason`.
- `run_server` runs each connection as a task in a `JoinSet`, capped by a
  `max_connections` semaphore. A panicking connection task is logged and
  reaped; the server keeps running. Release builds are `panic = "abort"`,
  so this containment only applies to non-release builds.
- Shutdown is one `CancellationToken`, created in `build_node` and held by
  `NodeRunner`. Each server instance gets a child token and each connection
  a child of that, so one `cancel()` in `stop_all` reaches the backoff wait,
  the accept loop and every open connection. The server drains connections
  for up to 5s before aborting them, and `stop_all` waits up to
  `ELECTRUM_SHUTDOWN_TIMEOUT` (10s) for the supervisor task.

Electrum methods read the store through `ChainStoreHandle`, on a
`spawn_blocking` thread per request line, so RocksDB reads never run on the
tokio workers shared with P2P and stratum (WALLET_API_PLAN.md section 5.3).

The one channel into the node is the monitoring broadcast, which drives
`blockchain.headers.subscribe`:

- Each server instance runs one tip watcher (`tip.rs`), subscribed to the
  broadcast, under the instance's connection token. It stops with the
  instance and a restarted instance starts it again from a fresh tip read.
  `run_server` awaits that first read before it signals readiness and
  accepts connections, so a subscribe to a current node never finds the
  tip channel empty. If that read fails the instance returns the error and
  the supervisor restarts it with backoff; a later read failure in the
  watcher is logged and retried on the next event.
- The watcher coalesces: on each wake-up it discards every event already
  queued and reads the confirmed tip once, so a sync burst of thousands of
  `Share` events costs one read. `Lagged` is handled the same way, since
  only the latest tip matters. It publishes on a `watch` channel, only when
  the node is current and the tip changed.
- Connections hold a `watch` receiver and a `Session` (`session.rs`) with
  what the client subscribed to. A subscribe is answered from the watched
  tip, and every later change is pushed from it, so a client never receives
  a tip older than one it already has. The session moves to the blocking
  thread with each request line and back. The connection's `select!` is
  biased so a pending tip change is written before the next request is
  read.

## RocksDB Reads in Request Handlers

Request handlers (`getheaders`, `getblocks`, `getdata_block`) call
`ChainStoreHandle` methods that read RocksDB synchronously on the tokio
thread. These do NOT need `spawn_blocking` because:

1. RocksDB checks memtable then block cache before touching disk
2. At P2Pool scale, the working set of recent shares and headers fits
   comfortably in the block cache and OS page cache
3. Reads complete in single-digit microseconds in the common case
4. `spawn_blocking` overhead (thread scheduling, context switch, future
   wakeup) would cost more than the reads themselves

Write operations correctly use async channels to the StoreWriter thread
because they involve compaction-visible mutations and batch commits.

This rule covers the P2P request path. The REST API follows the
Electrum pattern instead: API traffic must never leave shares waiting
to be processed, and its handlers include range scans of up to 1000
rows. API store reads, and the JSON serialisation of their responses,
go through `run_store_read` (`p2poolv2_api/src/api/store_read.rs`), and
the dashboard's pages use the same slots:

- The read runs on a `spawn_blocking` thread, so it never holds a
  tokio worker.
- At most `MAX_CONCURRENT_STORE_READS` (4) run at once. This bounds the
  CPU, block cache and disk the API takes from the StoreWriter. The
  slot moves into the blocking task, so it is held until the read
  returns even if the client has gone.
- A request that waits more than `STORE_READ_WAIT` (2s) for a slot gets
  503 with `Retry-After`. `/metrics` leaves out its store-backed
  series instead, and `/health` does not read the store at all.
  `/node_status` takes a slot for the share chain's heights; the overview
  reads them in the slot it has.
- Four readers take no slot, because each already lets one read at a
  time reach the store, and a request waiting for its turn there would
  keep a slot from every other reader: the PPLNS window behind `/miner`,
  `/miners`, `/payouts` and `/jd_prepare` (`MinerWindowSource`), the
  sharechain chart's shares (`ShareSeriesCache`, behind `/sharechain` and the
  overview's sharechain tab), what out-of-band transactions brought in
  (`/out_of_band/mined`), and the once-a-minute sampler of the hashrate
  history. They run on blocking threads too. A request waits for its turn
  on an async lock, before it takes a thread, and the lock moves into the
  blocking task as a slot does: a read whose client has gone still serves
  the next request.
- `/miner`, `/miners` and `/jd_prepare` look up the share the node mines
  on in place, as job creation does. That walks the validated shares above
  the confirmed tip, of which there are many only while confirmation lags.
  `/share_transaction` looks up the outputs a transaction spends: single
  keys, as the request handlers above read them.

## BCH Storage and Memory Budget (2026-10-30)

These are planning estimates, not disk or cache measurements, in decimal
bytes, at one stored share per 10 seconds. The BCH payout window holds at
most 120,960 shares, about two weeks. Bodies are kept for `BCH_PRUNE_DEPTH`,
242,174 shares, about 28 days, plus the prune interval and background-task
lag; headers and merkle branches remain after body pruning
([pruning](pruning.md)).

A share stores its BCH coinbase, coinbase merkle branch and share-chain
transactions, not the BCH template's transactions: `BitcoinTxids` has no
production writer, so upstream's 7.7 GB of template txids and 2 GB of
deduplicated bodies do not apply (`store/share_store.rs`,
`store/prune_blocks.rs`). The coinbase is the part that varies. A no-token
coinbase with `N` direct P2PKH payees takes at most `367 + 34 * N` bytes
(`accounting/payout/coinbase_budget.rs`); token shares cap it at 3,072
bytes and no-token coinbases may reach 1,000,000
([coinbase limit](bch-hybrid-payouts.md#33-the-coinbase-limit-c)).

| Coinbase scenario | Bytes per coinbase | 242,174 retained coinbases |
|---|---|---|
| 10 direct P2PKH payees | at most 707 | 0.17 GB |
| 100 direct P2PKH payees | at most 3,767 | 0.91 GB |
| 1,000 direct P2PKH payees | at most 34,367 | 8.32 GB |
| Token-share limit | 3,072 | 0.74 GB |
| No-token limit | 1,000,000 | 242.13 GB |

Share transactions may add another 204,800 bytes a share
(`shares/validation/mod.rs`). Filling both allowances on every retained
share gives 291.71 GB of raw transaction bytes, before headers, branches,
keys, transaction indexes, payout-tree data, forks, RocksDB overhead and
pruning lag, so it is not an on-disk upper bound. Header and branch data,
kept forever, grows by an estimated 3.7-4.2 GB per year for 32 MB to 1 GB
templates ([pruning appendix](pruning.md#appendix-growth-of-data-kept-forever)).

BCHN holds full BCH block data separately. At 600 seconds per block, two
weeks hold about 2,016 blocks: 64.51 GB at 32 MB, 258.05 GB at 128 MB and
2.02 TB at 1 GB if every block were full. Mainnet's 32 MB ABLA floor is not a fixed
block-size cap
([ABLA specification](https://gitlab.com/0353F40E/ebaa/-/blob/main/README.md#configuration-constants)):
size a deployment from the actual template size and BCHN's pruning
settings.

Serialized byte counts do not predict heap use or cache hit rates. A
large template also occupies memory in RPC decoding and job construction.
Measure those paths and old-share reads under the intended load before
assuming the working set fits in memory.

## When to Revisit

- If the share chain grows large enough to exceed available memory
- If RocksDB compaction stalls become measurable under load
- If peer counts increase significantly beyond current expectations
