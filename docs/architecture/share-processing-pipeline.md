---
name: Share Processing Pipeline
description: Documents the data flow for processing shares from stratum submission through storage and organisation
---

**The architecture files are LLM generated. The goal is make it easier
for new comers to the code base and other LLMs to quickly understand
the design and remain consistent with the design choices.**

# Share Processing Pipeline

This document describes the data flow for processing shares in p2pool-v2.

## Overview

The share processing pipeline is designed to:
1. Offload CPU-intensive work from the main swarm event loop
2. Serialize database writes via StoreWriter on a dedicated OS thread
3. Decouple candidate chain building from confirmed chain promotion
4. Validate blocks before organisation and relay
5. Cascade validation to dependents (children/nephews) when holes are filled

## Data Flow Diagram

```
+-------------------+          +---------------------+
|  Stratum Server   |          |  P2P Peer Network   |
|  (miner submit)   |          |  (share blocks)     |
+--------+----------+          +----------+----------+
         |                                |
         | Emission (mpsc)                | handle_share_block
         v                                v
+------------------------+     +---------------------------+
| EmissionWorker         |     | Share Block Handler       |
| (tokio task)           |     | (p2p message handler)     |
|                        |     |                           |
| - handle_stratum_share |     | - Stores share block      |
|   stores share,        |     | - Checks missing deps     |
|   organises header     |     |   (parent, uncles)        |
| - Sends ValidateShare  |     | - If deps missing:        |
|   Block to validation  |     |   sends FetchBlocks,      |
|                        |     |   defers validation       |
+---+----------+---------+     | - If deps present:        |
    |          |               |   checks the header,      |
    |          |               |   relays it to peers,     |
    |          |               |   sends ValidateBlock     |
    |          |               +----------+----------------+
    |          |                          |
    |          | validation_tx            | validation_tx
    |          | (mpsc, cap 8192)         | (mpsc, cap 8192)
    |          v                          v
    |   +------------------------------------------+
    |   | ValidationWorker (tokio task)            |
    |   |                                          |
    |   | - Receives ValidateBlock events          |
    |   | - Spawns capped concurrent tasks         |
    |   |   (semaphore = available CPUs)           |
    |   | - Peer block already BlockValid or       |
    |   |   Invalid: dropped, nothing emitted      |
    |   | - validate_share_block():                |
    |   |   returns Ok early if already BlockValid |
    |   |   validates uncles in store              |
    |   | - On success:                            |
    |   |   sends Block to organise                |
    |   |   broadcasts a locally mined share       |
    |   | - On Consensus failure:                  |
    |   |   sends InvalidBlock to organise         |
    |   | - On Recoverable failure:                |
    |   |   nothing (see "Retrying a block that    |
    |   |   failed without a verdict" below)       |
    |   +----+-----------------+-------------------+
    |        |                 |
    |        | organise_tx     | swarm_tx
    v        v                 v
+-------------------+       +-----------------+
| OrganiseWorker    |       |   NodeActor     |
| (tokio task)      |       |                 |
|                   |       | - Receives      |
| Two event types,  |       |   SwarmSend::   |
| and one signal:   |       |   Inv/Broadcast |
| Block(ShareBlock):|       | - Relays inv to |
|   skip if already |       |   peers via     |
|   BlockValid;     |       |   peer knowledge|
|   organise_block  |       +-----------------+
|   -> confirmed    |
|   promotion       |
|                   |
| InvalidBlock(hash)|
|   mark_invalid,   |
|   then catch the  |
|   confirmed chain |
|   up              |
|                   |
| Candidate changed |
| signal (Notify):  |
|   organise_block  |
|   after header    |
|   sync moved the  |
|   candidate chain |
|                   |
| Fatal errors      |
| stop the node     |
+--------+----------+
         | WriteCommand::OrganiseBlock
         | (via StoreHandle oneshot pattern)
         v
+-------------------------------------+
| StoreWriter (dedicated OS thread)   |
|                                     |
| - Receives WriteCommands via        |
|   std::sync::mpsc (unbounded)       |
| - Processes sequentially            |
| - OrganiseHeader: calls             |
|   Store::organise_header() with     |
|   WriteBatch (atomic candidate      |
|   chain update)                     |
| - OrganiseBlock: calls              |
|   Store::organise_block() with      |
|   WriteBatch (atomic confirmed      |
|   chain promotion)                  |
+--------+----------------------------+
         |
         v
+--------------------------------------+
|      Store (RocksDB)                 |
|                                      |
| - organise_header()                  |
|   - extend candidates or reorg       |
|   - forward walk for children        |
| - organise_block()                   |
|   - extend confirmed or reorg        |
|   - reads committed candidate state  |
+--------------------------------------+
```

## Two-Event Model

The organisation pipeline processes two event types and a signal; headers are
organised outside it:

### Header organisation is not an organise event

Candidate chain updates do not go through the organise worker. Callers invoke
`ChainStoreHandle::organise_header` directly and await it: `handle_share_headers`
during header sync, and `add_share_block_and_organise_header` on the block
paths. Both reach `WriteCommand::OrganiseHeader` on the StoreWriter thread, so
header and block writes are already serialised there without a second queue.

Routing headers through the worker would buy nothing. It would not change
ordering, and it would not unblock anything in `pending_blocks` -- those blocks
wait on a parent reaching `BlockValid`, which no arriving header supplies.

Header sync does tell the worker when a batch changed the candidate chain, by
raising the candidate changed signal once per batch (below). The headers
themselves are already organised by then.

### Retrying a block that failed without a verdict

A `Recoverable` or `StoreAccess` validation failure leaves the block at
`HeaderValid`, never `Invalid`. Three things validate it again. On re-delivery
`handle_share_block` re-sends `ValidationEvent::ValidateBlockHash` for any block
already in the store that is not yet confirmed (`share_blocks.rs`), and that
handler serves both peer broadcasts and `GetData` responses. When a block
arrives on top of it, the organise worker re-drives it
(`redrive_stranded_parent`), and through each block checked again the one below
it. After a restart `seed_revalidation` does the same for the candidate chain.
A candidate reorg never re-validates, and the block fetcher will not re-request
the body since `share_block_exists` is true. A delivery that arrives during the
check is noted and queues the block once more if the check ends without a
verdict (`CheckQueue`, under "Validation Worker").

A check that could not read a share because this node has not stored it names
that share (`ValidationError::into_missing_shares`), and so does an update of
the payout window (`WindowError::MissingShares`). The validation worker and the
organise worker report the names to the BlockReceiver
(`report_missing_shares`), which asks the peers for those shares, each at most
once a minute (`request_missing_shares`). A check names the shares it came to,
which may not be all it needs: the check of the carried weak shares stops at
the first parent it cannot read. The next check then names the next one.

A payout check that ends without a verdict also updates the payout window
again (`update_pplns_window`). A failed update leaves the window empty. No
payout check passes without a window, so nothing is promoted, and the update
that follows a promotion never comes.

The BlockReceiver's ancestry gate (below) makes the common causes unreachable,
but not all of them: `collect_recent_ancestry` walks `MAX_UNCLES_DEPTH` of
ancestry, and an uncle's `expected_height` may be absent. Until a check gets
what it lacks, such a block stalls, and in the PPLNS zone a stalled candidate
stops confirmation at its height.

### Shares relayed without their payouts

A new Bitcoin Cash share whose coinbase outputs take at least
`RELAY_WITHOUT_PAYOUTS_MIN_BYTES` (50,000) is broadcast as
`Message::ShareWithoutPayouts`: its coinbase without the outputs, plus their
total (`send_share_block_broadcast`); a smaller one goes whole, and the
constant's comment gives the arithmetic. `handle_share_without_payouts`
(`receivers/share_without_payouts.rs`) rebuilds the outputs from the PPLNS
window at the share's parent (`rebuild_coinbase_paying_window`, through
`CoinbaseRebuilder` on the blocking pool) and goes on only when the coinbase
txid is the one the coinbase proof gives. A stored share, or one failing the
header or coinbase proof check, goes to `handle_share_block` as it came. A
share it cannot rebuild is never stored and costs no peer its connection: the
block fetcher fetches it whole. The `p2p_share_rebuild_*` metrics count the
rebuilds and whole fetches. Header sync and `GetData::Block` send coinbases
whole.

### Shares relayed with their weak shares by hash

A relayed share lists its weak shares by proof-of-work hash
(`ShareWithWeakHashes`, also inside `ShareWithoutPayouts`) and sends whole
only those a peer may lack (`weak_shares_to_prefill`: taken by the weak pool
less than `PREFILL_WEAK_SHARE_MILLIS`, 400 ms, ago, or not held).
`handle_share_with_weak_hashes` (`receivers/share_with_weak_hashes.rs`)
refuses the peer, as for a bad copy, unless the list holds exactly
`weak_count` hashes, each once, and the prefill only listed ones. It fills
the list from the weak pool (`WeakPool::pooled_weak_shares`) and the
prefilled ones, asks the sender for the rest (`GetCarriedWeakShares`,
answered with `CarriedWeakShares`), and passes the gap-fillers to the weak
share worker. The share waits up to `WEAK_FILL_TIMEOUT` (10 s) in the fill
book (`node/weak_share_fill.rs`: 64 waits, 8 a peer), then must match its
header's weak root (`check_weak_shares_match_header`) and goes to
`handle_share_block`. One not filled in time, or not matching, is never
stored: the block fetcher fetches it whole. If `handle_share_block` refuses
the completed share, another peer that relayed it meanwhile is asked for it
whole, as its relay was dropped for the one that waited. Header sync and
`GetData::Block` send weak shares whole.

### BlockReceiver ancestry gate

`process_share_block` holds a block in `pending` until its parent and every
uncle either has its **block body** stored or sits below `prune_height`
(`candidate tip - PRUNE_DEPTH`), checked by
`ChainStoreHandle::all_block_and_uncle_data_available`. `drive_descendants`
re-checks and releases buffered blocks each time one commits.

Gating on bodies rather than header status is what makes ancestry data an
induction: every ancestor down to the prune boundary has its body, so the
Outputs CF holds the transactions of every block a descendant may spend from.
Header status would not give this -- header sync marks a whole range
`HeaderValid` via `organise_header` before any body is fetched, so a child
could otherwise be validated while its parent's transactions are still missing,
and `collect_spent_outputs` would fail on a block that is perfectly valid.

Blocks below `prune_height` are exempt because their bodies are never fetched;
requiring one would stall the chain permanently at the boundary. Spends cannot
reach below it either: `min_coinbase_root_height` caps them one payout depth
back (`PAYOUT_DEPTH`) while bodies are retained for two (`PRUNE_DEPTH`). A
block spending below it, which only a proof-of-work-only verdict can accept,
is stored with an unknown coinbase root on its outputs
([Missing Input at Write Time](pruning.md#missing-input-at-write-time)).

Only a block whose parent and uncles are known (stored, or waiting in
`pending`; `BlockReceiver::ancestors_known`) is buffered; any other is
dropped, and the node asks the sender for the missing headers
(`request_headers_for_missing_blocks`). The buffer is bounded globally,
since peer identities are free (`PendingLimits`): `MAX_PENDING_BLOCKS`
(1,024) blocks, `MAX_PENDING_BYTES` (32 MiB), oldest evicted first, and a
block older than `PENDING_BLOCK_TTL` (10 minutes) dropped on the next
arrival. An honest block evicted while on the candidate chain is fetched
again by the block fetcher. Upstream's `receive_block.puml` still shows an
unbounded buffer.

One kind of block waits with an unknown parent or uncle: a share this node
asked for by hash because a stored share needs it (`needed_shares`), as a rule
the parent of a weak share it carries. That weak share may be mined on a
branch this node never saw, and its check rebuilds the payouts from the bodies
of that branch down to the confirmed chain. So `process_needed_share` buffers
the share and asks for those of its parent and uncles that are neither stored
nor waiting (`missing_bodies`), and each of those does the same when it
arrives, until one is found whose parent is stored. The branch is then stored
from there up. Dropping the share instead would leave the share that carries
the weak share without a verdict, and stop confirmation there.

### Relay after the header check

A share from a peer is relayed once its header checks out and it is stored,
before its body is validated (`BlockReceiver::store_and_emit_validation`), as
BIP152 high-bandwidth compact blocks are. The header check is what header
sync applies, plus the body binding ([Share validation](../sharechain/validation.md)):
the admission gate in `handle_share_block` (proof of work, the coinbase
proof, `validate_body_matches_header` with the weak root, size and payout
script checks), then `validate_header_before_storing` in the BlockReceiver
once parent and uncles are stored (ASERT minimum from the parent's header,
the difficulty band, timestamps, uncle rules, a known Bitcoin Cash prev). The
parent need only be header-checked. Full validation (payouts, share
transactions, carried weak shares, the version vote) follows.

A share is relayed once (`BlockReceiver::should_relay`): when its body is
first stored, not when it or its parent is `Invalid`, and only while the
chain is current. The validation worker broadcasts only shares this node
mined, as upstream does (p2poolv2#573). Mining (`get_mining_base`), uncles
(`find_uncles`) and confirmation still take only `BlockValid` shares.

There is no peer score. A failure at receipt (the gate, or a weak-hash list
that does not match the header) disconnects the peer; a full validation
verdict never does, since the sender may only have forwarded the share. Each
relayed share carries proof of work in the band bound to its header and
body, so relaying invalid bodies costs as much work as mining valid ones,
and each is relayed once, then marked `Invalid`.

### Candidate changed signal (`CandidateChangedSignal`)
- **Purpose**: Confirm a candidate branch whose blocks are already `BlockValid`
- **Raised by**: `handle_share_headers`, once per batch in which any
  `organise_header` call changed the candidate chain, including a batch cut
  short by a rejected header.
- **Not an organise channel event**: it is a shared `tokio::sync::Notify`.
  `notify_one` never blocks the ResponseWorker, and a signal raised while the
  worker is busy is kept as one stored permit, so it is never lost and repeated
  changes collapse into one pass. An event sent with `try_send` could be dropped
  on a full channel, and a full channel can hold only events that never run
  `organise_block`: duplicates of `BlockValid` blocks are skipped first.
- **Behavior**: the worker waits on the signal and the channel together, taking
  a pending signal first (it holds one permit, so it cannot starve the
  channel). It runs `organise_block`, then drains the blocks buffered at each
  newly confirmed height (the same follow-up as a buffered block)
- **Why**: a header-only reorg can move the candidate chain back onto a fork
  this node validated earlier. Its blocks are `BlockValid`, so no block event
  follows for them (peer duplicates are dropped before validation), and the
  confirmed chain would wait for the next unrelated block event.

### OrganiseEvent::InvalidBlock(BlockHash)
- **Purpose**: Record that a block failed pre-context validation
- **Sent by**: the ValidationWorker, on a `Consensus` failure from
  `validate_share_block` / `validate_below_pplns_depth`
- **Behavior**: `mark_invalid` (which rebuilds the candidate chain from the
  invalid block's parent onto the best surviving branch), then `organise_block`
  to catch the confirmed chain up
- **Why**: the block's header may already be on the candidate chain. Left
  `HeaderValid`, it stops `contiguous_candidates_with_block_data` at its height
  and confirmation stalls there, with nothing to re-fetch or re-queue it.

### OrganiseEvent::Block(ShareBlock)
- **Purpose**: Promote candidates to confirmed
- **Called by**: `Store::organise_block(batch)`
- **Behavior**: Reads the committed candidate and confirmed chain state from
  RocksDB, then extends or reorgs the confirmed chain if conditions are met.
- **Does NOT**: Modify the candidate chain

The events and the signal all concern the confirmed chain only. The candidate
chain is maintained outside the worker, by the direct `organise_header` calls
described above.

## Key Components

### EmissionWorker (`node/emission_worker.rs`)
- Runs in dedicated tokio task, spawned by NodeActor
- Receives `Emission` from stratum server via `EmissionReceiver`
- Drops a found share that can never be an uncle: its parent is more than
  `MAX_UNCLES_DEPTH` below the mining base
  (`ChainStoreHandle::is_beyond_uncle_depth_of_mining_base`). A block built on
  base B can reference a share as an uncle only if the share's parent is at
  most `MAX_UNCLES_DEPTH` below B (`validate_uncle_positions`; `find_uncles`
  selects from the same depth), so such a share would only be stored,
  validated and relayed to become an orphan. A stuck miner replaying an old
  job produces exactly these. Stratum is unaware of the rule: it has already
  submitted any block that met the node target and credited the miner. Measured
  against the mining base, not the candidate tip, so fresh work is never
  dropped while a body-withholding chain leads the candidate chain. A failed
  read keeps the share. A stale share whose header meets its own block target
  is always stored, so every block the pool finds stays on record in the share
  chain. `get_mining_base` does not log; only job building warns when blocks
  stored above the confirmed tip are not yet validated, as that would otherwise
  repeat for every share while validation runs behind block download.
- Calls `handle_stratum_share()` which builds the share, stores it, and
  organises its header onto the candidate chain
- On success: sends
  `ValidationEvent::ValidateShareBlock(share_block)` straight to the
  ValidationWorker (avoiding a redundant store read). The ValidationWorker
  emits `OrganiseEvent::Block` for confirmed promotion and broadcasts to peers
  after validation succeeds, and `OrganiseEvent::InvalidBlock` when validation
  fails with `FailureKind::Consensus`.
- On a stop it takes no more shares, stores those that are still in its channel
  and ends ([Shutdown](async-flow.md))

### handle_stratum_share (`shares/handle_stratum_share.rs`)
- Async function that processes emissions. An `Emission` always carries a
  share commitment and its coinbase proof; only P2Poolv2 mode emits.
- Builds `ShareBlock`: the share coinbase, then the job's share
  transactions (`Emission::share_transactions`, empty on Bitcoin and for
  declared jobs; on Bitcoin Cash drawn by `ShareTransactionPool::select_for_share`
  when the job was built and fixed by its witness root, see
  [Share trading](../atomic-swap/bch-share-trading.md))
- Persists it and organises its header onto the candidate chain in one
  atomic write via `ChainStoreHandle::add_share_block_and_organise_header()`,
  and returns the `ShareBlock`

### PplnsShareWorker (`accounting/payout/simple_pplns/share_worker.rs`)
- Hydrapool mode only; hydrapool shares never become an `Emission`
- Spawned by `build_node`, independent of NodeActor
- `handle_submit` queues a `SimplePplnsShare` only when its hash meets the
  session difficulty it is credited at; `ignore_difficulty` does not bypass
  this. Stratum V2 channels (Bitcoin Cash fork) go through the same
  `emit_pool_share`, with the job's channel target as that difficulty
- Stores each share via `ChainStoreHandle::add_pplns_share()`; a failed write
  is logged and the worker continues
- Stops when the stratum server drops its senders on shutdown

Locally-mined blocks are not validated or marked `BlockValid` here. Like peer
blocks, they are enqueued for validation (see EmissionWorker), and the organise
worker's `validate_mark_promote` marks them `BlockValid` after chain-context
validation, just before confirmation.

#### Two addresses, two chains

A `ShareHeader` carries `miner_bitcoin_address` (a `bitcoin::Address`,
receiving the PPLNS payout from a found block's coinbase) and `miner_address`
(a `p2poolv2_address::Address`, owning the share coinbase output). They are
never derived from one another, and every stage below treats them separately:

- `build_sharechain_coinbase_transaction` pays `miner_address`, so the share
  coinbase depends on it.
- `validate_body_matches_header` rejects a block whose share coinbase is not
  the one its header implies, so output 0 must pay the header's
  `miner_address`.
- The PPLNS window, `append_proportional_distribution` and
  `validate_bitcoin_payout` use `miner_bitcoin_address` only, except that on
  Bitcoin Cash a share whose payout right another key holds pays that key
  hash's P2PKH address ([payout rights](payout-distribution.md#bitcoin-cash-payout-rights)).

`ShareCommitment::hash()` digests `miner_address` directly, together with
`share_witness_root`, the BIP141 witness root of the share's non-coinbase
transactions. The share coinbase carries the bitcoin weak block hash, so it is
unique per share and cannot be in the commitment; with its payee and the
witness root bound, it follows from the header. See
`docs/architecture/address-format.md`.

### OrganiseWorker (`node/organise_worker.rs`)
- Runs in dedicated tokio task, spawned by NodeActor
- Receives `OrganiseEvent` via bounded mpsc channel (capacity 512)
- On startup, before the first event, the worker runs `seed_revalidation`
  and then one `organise_block` pass.
  - `seed_revalidation` re-drives candidate blocks stored with their bodies
    but left `HeaderValid` by a restart. The scan starts above the candidate
    chain's fork point with the confirmed chain, not at confirmed tip + 1:
    after a reorg onto a fork below the confirmed tip a stranded block can sit
    at or below the tip, and a shorter fork with more work lies wholly below
    it. The fork point walk (`find_fork_point_height`) starts from the
    candidate block at the lower of the two tips, so it ends at once when the
    candidate chain extends the confirmed tip. It sends the lowest
    `REVALIDATION_WINDOW` (512) blocks; the rest of a longer run follows in
    further windows (below).
  - The `organise_block` pass confirms `BlockValid` candidates left behind by a
    restart between `mark_block_valid` and `promote_block`: validation and
    organise both skip `BlockValid` blocks, so no later event would retry them.
- Matches on event type:
  - `Block(share_block)`: skips duplicates already marked `BlockValid`;
    otherwise gated on its parent's validation state before any chain-context
    validation runs (see "Parent-gated block processing" under Organisation
    Logic). A re-buffered block already `BlockValid` goes straight to
    promotion during drain.
  - `InvalidBlock(blockhash)`: marks the block `Invalid` and advances the
    confirmed chain; no validation or promotion runs for it
- Also waits on the candidate changed signal (taken before channel events):
  runs `organise_block` and drains the newly confirmed heights; no block is
  validated or promoted for it
- After each event, while a stranded run longer than one window is being
  re-validated, `continue_revalidation` runs `seed_revalidation` again for the
  next window, once every block of the last one is validated, `Invalid` or off
  the candidate chain and the validation channel has room for a whole window.
  A window that the channel took only in part ends at the last block sent.
  The first scan that finds less than a whole window is the last.
  - Until then a block that arrives above the window stays in the store, where
    a later window finds it if it is on the candidate chain. It is not
    buffered, which would push blocks of the window out of `pending_blocks`,
    and its parent is not re-driven: that starts a walk down the run, one
    validation per height. In a node that is still syncing every arrival would
    start one, the walks would pile up in the validation queue, and none would
    get down a long run to the confirmed tip. The block re-drives the window's
    lowest block instead, which may have lacked something that has arrived since
    it was checked.
  - Blocks that arrive faster than they are checked would keep the validation
    channel full. The next window would then wait for the end of the download.
- After each event (and after the startup pass) sends miners new work
  (`NotifyCmd::NewNotify`) when the mining base has moved since the last
  work sent (`notify_if_mining_base_moved`), and either the new base is a
  recent share (`ChainStoreHandle::is_share_recent`) or the confirmed chain
  has caught up with the candidate tip.
  - The mining base can move while the confirmed chain does not: while a
    header-only chain leads the candidate chain, this node's own shares become
    `BlockValid` and move the base. Without new work, miners would keep building
    on the old base, and once it falls more than `MAX_UNCLES_DEPTH` behind,
    the `EmissionWorker` drops their shares as never referenceable.
  - The caught-up case covers the end of a sync on a quiet chain, whose last
    share may be old. During a sync neither holds, so the backlog does not
    refresh jobs for every block.
- Error handling reacts to the validation failure kind (`FailureKind`):
  - `Consensus` (a rule broken with all data present): mark the block `Invalid`
    and continue; confirmation can then advance onto a valid sibling.
  - `StoreAccess` (the store read itself failed, or data whose absence can only
    mean corruption is gone) and `StoreError::ChannelClosed`: both fatal --
    return `Err(OrganiseError)`, triggering node shutdown. No verdict a
    peer-supplied block can provoke may be classified this way, or any peer
    could shut the node down: a prevout that is missing or outside the payout
    window is `Consensus`, and an ancestor header or PPLNS anchor this node
    cannot resolve locally is `Recoverable`.
  - `Recoverable` (data the check needs is unavailable, so the block cannot be
    judged now -- a pre-context dependency that can still arrive, a missing
    ancestor header, or an unresolvable PPLNS anchor): leave the block for a
    later retry; never `Invalid`, never fatal.
  - Channel close (all senders dropped) is clean shutdown

### NodeActor (`node/actor.rs`)
- Creates organise channel and spawns OrganiseWorker
- Monitors OrganiseWorker's `JoinHandle` in `tokio::select!` loop
  - Fatal error or panic triggers node shutdown via `stopping_tx`
- Spawns EmissionWorker with `organise_tx`
- Handles `SwarmSend::Broadcast` to send shares to all peers

### FoundBlockVerifier (`node/found_block_verifier.rs`)
- Bitcoin Cash only; a supervised worker apart from validation and
  organisation, so node latency cannot delay share confirmation.
- Confirmation records shares and uncles meeting their own claimed BCH
  targets as unverified candidates. The verifier asks the node for the block
  hash at each candidate's height and records a match in
  `AcceptedFoundBlocks` (via StoreWriter); otherwise it retries until the
  node's block at that height is final, 6,000 ticks deep (BCHN's
  `-maxreorgticks`), then records it in `LostFoundBlocks` and never asks
  again, across restarts too. A local `submitblock` verdict of `accepted` or
  a valid `duplicate` is recorded too; inconclusive ones are not.
- A check the node does not answer within 5 seconds ends the round; the
  next round goes on from the following candidate. An outage is logged once
  as a warning, and once more when the node answers again.
- A newly recorded acceptance resets runtime effort once, except for
  historical candidates and those seen while syncing. Neither acceptance nor
  its absence changes share validity or payouts.

### StoreWriter (`store/writer/mod.rs`)
- Runs on dedicated OS thread via `tokio::task::spawn_blocking`
- Receives `WriteCommand` variants via `std::sync::mpsc` (unbounded)
- Processes commands sequentially with `WriteBatch` for atomicity
- `WriteCommand::OrganiseHeader` calls `Store::organise_header()` with a single batch for atomic candidate chain updates
- `WriteCommand::OrganiseBlock` calls `Store::organise_block()` with a single batch for atomic confirmed chain promotion
- `WriteCommand::RecordAcceptedFoundBlock` serializes acceptance writes and
  reports whether a block is new, so effort resets once

### ChainStoreHandle (`shares/chain/chain_store_handle.rs`)
- Wraps `StoreHandle` with chain-level logic (height calculation, chain work)
- Async writes (e.g. `add_share`, `organise_header`, `organise_block`) go through serialized write channel
- Synchronous reads go directly through `Arc<Store>`

## Channel Configuration

| Channel | Type | Capacity | Purpose |
|---------|------|----------|---------|
| emissions_rx | tokio mpsc | 1000 | Stratum server -> EmissionWorker (P2Poolv2 mode) |
| pplns_shares_rx | tokio mpsc | 1000 | Stratum server -> PplnsShareWorker (Hydrapool mode) |
| validation_tx/rx | tokio mpsc | 8192 | Share handlers -> ValidationWorker |
| organise_tx/rx | tokio mpsc with a byte budget | 512 events, 64 MiB | ValidationWorker/EmissionWorker -> OrganiseWorker |
| swarm_tx/rx | tokio mpsc | 100 | ValidationWorker/EmissionWorker -> NodeActor |
| block_fetcher_tx/rx | tokio mpsc | 8192 | Share handlers -> BlockFetcher |
| write_tx/rx | std::sync mpsc | unbounded | StoreHandle -> StoreWriter (serialized writes) |

The organise channel and the organise worker's `pending_blocks` buffer both
hold whole `ShareBlock`s, each bounded at `BLOCK_TXS_SIZE_LIMIT` (200 KB, the
share transactions and the bitcoin coinbase together) by `handle_share_block`, so their capacities set the worst-case memory of the
organise path -- 512 + 1024 entries, rather than the 8192 + 16384 they held
before, which allowed several GB of bodies in flight. The channel is pure
backpressure between the parallel validation tasks and the serial organise
worker, so a deeper queue buys no throughput and only widens the zone-tiering
window. `PENDING_BLOCKS_CAPACITY` is sized at twice the channel because a child
can sit a full channel ahead of its parent.

This fork also bounds both by bytes (`ShareBlock::encoded_size`), since a
Bitcoin Cash body may reach `BCH_SHARE_BODY_SIZE_LIMIT` (a 1,000,000-byte
coinbase plus 200 KiB of share transactions): the organise path holds at
most 192 MiB of bodies, where the counts alone would allow about 620 MB and
1.2 GB:

| | Count | Bytes | Past a bound |
|---|---|---|---|
| Organise channel | 512 events (`ORGANISE_CHANNEL_CAPACITY`) | 64 MiB (`ORGANISE_CHANNEL_BYTES`) | the sender waits (backpressure) |
| `pending_blocks` | 1,024 blocks (`PENDING_BLOCKS_CAPACITY`) | 128 MiB (`PENDING_BLOCKS_BYTES`) | the oldest blocks are evicted |

A sender takes one semaphore permit per byte, returned on receipt
(`organise_worker/channel.rs`); a block larger than the budget takes all of
it, and `InvalidBlock` takes none. Honest shares (about 35 KB at 1,000
payees) meet the count bounds first. An evicted block
(`organise_worker/pending_buffer.rs`) stays stored and `HeaderValid`, and is
re-validated as a stranded parent when a descendant arrives
(`redrive_stranded_parent`) or at the next start.

## BlockHeight Column Family Key Schema

The `BlockHeight` CF (`"block_height"`) stores three distinct namespaces in a single column family, distinguished by key format:

| Key Format | Value | Purpose | Defined in |
|---|---|---|---|
| `h:` + `{height BE u32}` | `Vec<BlockHash>` (merge append) | All blocks at a given height | `share_store.rs` |
| `{height BE u32}` + `:c` | Single `BlockHash` | Candidate chain index | `organise/mod.rs` |
| `{height BE u32}` + `:f` | Single `BlockHash` | Confirmed chain index | `organise/mod.rs` |
| `meta:top_candidate_height` | `u32` | Top candidate height tracker | `organise/mod.rs` |
| `meta:top_confirmed_height` | `u32` | Top confirmed height tracker | `organise/mod.rs` |

All values use Bitcoin consensus serialization.

**Height-to-blocks index** (`h:{height}`): Written via RocksDB merge operator to atomically append blockhashes. Used by `get_blockhashes_for_height()` to find all blocks stored at a given height.

**Candidate/confirmed chain indexes** (`{height}:c`, `{height}:f`): Map a single height to its chain-selected blockhash. The `:c` and `:f` suffixes share the same 4-byte height prefix, so range queries filter by `key.ends_with(suffix)` to avoid cross-contamination.

**Metadata keys** (`meta:*`): Singleton keys that track the current top height of each chain. These are string keys that don't collide with the height-prefixed keys because `meta` is not a valid 4-byte BE height prefix.

Constants (`organise/mod.rs`):
```rust
const CANDIDATE_SUFFIX: &str = ":c";
const CONFIRMED_SUFFIX: &str = ":f";
const TOP_CANDIDATE_KEY: &str = "meta:top_candidate_height";
const TOP_CONFIRMED_KEY: &str = "meta:top_confirmed_height";
```

## Organisation Logic

### Store::organise_header (candidate chain)

`organise_header` processes a share header through three paths, checked in order:

1. **Extend candidate chain** (`extends_chain`): If the header's `prev_share_blockhash` matches the top candidate (or top confirmed as fallback), height is consecutive, and chain work is greater, it appends to the candidate index via `append_to_candidates`.

2. **Reorg candidate chain** (`should_reorg_candidate` / `reorg_candidate`): If the header has more cumulative work than the current top candidate but doesn't extend it, the candidate chain is replaced:
   - `get_branch_to_chain` walks backward from the new share to find the branch point (the first ancestor already on the candidate or confirmed chain)
   - `get_candidates_chain` fetches the old candidate entries from the branch point to the top
   - Old entries are deleted and reorged-out shares have their membership cleared to `ChainMembership::None` (so `is_candidate()` stays correct for future branch point lookups). Their `Status` is left untouched: status records validation only, so a reorged-out block stays `BlockValid`
   - New branch entries are written and their membership set to `ChainMembership::Candidate`
   - Top candidate height is set once at the end

3. **No-op**: Header doesn't extend or outwork the current candidate chain.

### Store::organise_block (confirmed promotion)

`organise_block` reads the committed candidate and confirmed chain state and checks:

1. **Extend confirmed chain** (`should_extend_confirmed`): If the candidate chain extends the confirmed chain at the next height with the same prefix, promote all candidates to confirmed.

2. **Reorg confirmed chain** (`should_reorg_confirmed`): If the candidate chain has more work than the confirmed chain, replace the confirmed chain with the candidate chain.

3. **No-op**: No promotion conditions met.

Confirmation only ever follows the candidate chain; there is no forward-by-height
fallback. A block that could not yet reorg the candidate chain (for example a
locally-mined block whose parent is not yet validated) is not chased by height --
it advances only once the candidate chain incorporates it and its parent is
`BlockValid` (see "Parent-gated block processing").

All writes go into a single `WriteBatch` for atomicity.

**Validated-only promotion**: inside the PPLNS zone, promotion accepts only
*validated* blocks. `contiguous_candidates_with_block_data` (the candidate-chain
scan) gates on `Store::is_candidate_and_block_valid`, which requires both
`Candidate` membership and `BlockValid` status -- rejecting `HeaderValid`
(PoW-valid but not chain-context validated), `Pending`, and `Invalid` blocks. So
an unvalidated or rejected block is never promoted, even when its body is stored.
The organise worker's `validate_mark_promote` marks a block `BlockValid` after
chain-context validation and *before* it calls `organise_block`, so the block is
already validated by the time this promotion path sees it.

**Prevout checks at confirmation**: `BlockValid` is not sufficient on its own.
Two of the prevout rules -- is the spent output's source on the confirmed chain,
and is the output already spent -- are answered relative to whichever branch this
node has confirmed, and a reorg changes both answers. `validate_prevouts` at
ingest therefore does not judge them at all; it enforces only what the block
itself fixes (the output exists, its coinbase root is within `PAYOUT_DEPTH`,
a coinbase output is mature at this block's height, and no output is spent twice
within the block), so its verdicts stay true under any reorg. Deciding the other
two at ingest would mark a fork block `Invalid` for spending an output the
winning branch also spent -- the ordinary situation when the same transaction
appears on both sides of a fork -- and `reorg_branch_has_invalid` would then bar
that fork forever, however much work it accumulated. So `extend_confirmed` and
`reorg_confirmed` check each block's prevouts as they promote it, against the
confirmed state *the batch itself is building* -- a `WriteBatch` is opaque to
reads, so the deltas are carried in a `ConfirmationOverlay` (blocks leaving the
confirmed chain, the spends they release, and the spends applied so far in this
batch). Only the leading run that passes is confirmed; the first block that fails
is marked `Invalid`, which rebuilds the candidate chain from its parent. On a
reorg the re-check and the work comparison both run *before* the rewind, so a
fork whose surviving prefix no longer outweighs the confirmed chain leaves it
untouched rather than regressing the tip. Coinbase maturity needs no re-check: it
is measured at ingest against the block's own height (parent height + 1), which
is fixed by chain position and so is reorg-invariant.

### Parent-gated block processing

`OrganiseEvent::Block`s arrive in validation-completion order, not parent-child
order (the validation worker runs one task per block). To validate each block
exactly once with all its dependencies present, `process_share_block` gates a
block on its parent's state (`parent_state`) *before* any chain-context
validation:

- **Parent `Invalid`** -- the block is invalid by descent; drop it.
- **Parent metadata `Unknown`** -- drop it; it re-arrives when its parent does.
- **Parent `Pending`** (stored but not yet `BlockValid`) -- buffer the block in
  `pending_blocks`, keyed by the parent's height. This is the only wait-and-retry
  state, and the decision is a cheap metadata read, not a validation attempt.
  (A block above the window of a long re-validation is left in the store
  instead, see "OrganiseWorker".)
- **Parent `Valid`** (`BlockValid` or `Confirmed`) -- run `validate_mark_promote`.
  Because the parent is validated, every dependency the checks need is present, so
  a failure is classified by `FailureKind` and handled as above (Consensus ->
  Invalid, StoreAccess -> fatal, Recoverable -> retry).

Deferral is driven purely by *parent validation state*, not by the block's height
relative to the confirmed tip. There is no forward-by-height scan chasing children
of the confirmed tip -- the removed `try_fallback_confirmation`.

When a block becomes `BlockValid` (or is promoted), `drain_pending_blocks`
re-attempts the blocks buffered under that height and walks contiguously upward,
stopping as soon as a height advances nothing. The parent height is only an index
for locating a validated parent's waiting children; a re-attempted block whose
parent is still `Pending` cheaply re-buffers. This keeps a full sync linear rather
than quadratic. The BlockReceiver buffers separately and by pointer, releasing
blocks through `drive_descendants` as each ancestor commits (see "Dependency
handling").

### WriteBatch stale-read pattern

Within a single `WriteBatch`, reads from the DB return pre-batch (committed) state. The reorg logic avoids this by using direct batch helpers (`set_top_candidate_height`, `put_candidate_entry`, `delete_candidate_entry`) that write without validating against DB state, and setting the final top height once rather than incrementing/decrementing per entry.

## Validation Worker

### ValidationWorker (`node/validation_worker.rs`)
- Runs in dedicated tokio task, spawned by NodeActor
- Receives `ValidationEvent::ValidateBlockHash(BlockHash)` (peer blocks) or
  `ValidationEvent::ValidateShareBlock(ShareBlock)` (locally mined, already in
  hand) via bounded mpsc channel (capacity 8192)
- Checks each block once at a time (`CheckQueue`), since peers relay a share
  to every peer: a block is queued once, in first-arrival order, in a queue
  bounded like the channel (when full, the worker stops receiving and senders
  wait). A delivery of a queued block keeps its place; one during its check
  is noted and queues it once more if the check ends `Recoverable`, on a
  store failure or without reading the block; one after the check is checked
  again
- Spawns capped concurrent validation tasks (semaphore sized to available CPUs)
- Checks with the node's one `ShareValidator`, as the organise worker and the
  weak share worker do. The validator remembers which weak shares passed
  (`PassedWeakShares`), so one that the weak share worker checked on arrival
  is not checked again inside the share that carries it
- Each task:
  1. Reads the share block from the chain store, unless the event carried it
  2. Picks the validation tier from `check_pplns_zone` (see "PPLNS zone
     tiering"), then calls `validate_share_block()` or
     `validate_below_pplns_depth()`. Both return Ok early if the block already
     has `BlockValid` status
  3. On success: sends `OrganiseEvent::Block` always. Sends
     `SwarmSend::BroadcastBlock` for locally mined blocks only; the
     BlockReceiver already relayed peer blocks after the header check, while
     `is_current()` (see "Relay after the header check"). The task holds its semaphore
     permit through the broadcast, so the permits also bound how many
     validated blocks can wait on `swarm_tx`; the node actor loop always
     drains `swarm_tx` without blocking, so that wait is ordinary
     backpressure and always completes
  4. On failure, branches on `FailureKind` (see the error-handling list under
     the Two-Event Model)

### Dependency handling
Dependencies are resolved *before* validation, not after it. The BlockReceiver
holds a block in `pending` until its ancestry is available (see "BlockReceiver
ancestry gate") and `drive_descendants` releases buffered blocks as each
ancestor commits. Separately, the organise worker buffers blocks whose parent
is not yet `BlockValid` in `pending_blocks`, draining them by height as
confirmation advances.

There is no cascade back through the validation channel: a block that reaches
the validation worker and fails is not re-enqueued by anything but a delivery
of it (see "Retrying a block that failed without a verdict").

### PPLNS zone tiering

`is_in_pplns_zone(H, tip) = H > tip - PAYOUT_DEPTH` splits blocks
into two tiers, and `check_pplns_zone` is called independently by the
validation worker (choosing full content validation vs PoW-only) and by the
organise worker (choosing whether `validate_with_chain_context` runs).

**The tip is the candidate tip, deliberately.** Measuring against the confirmed
tip would break initial sync: with the candidate chain at the network tip and
the confirmed chain still near genesis, `H > 0.saturating_sub(W)` puts *every*
block in the zone, demanding full validation of the whole chain -- which is
what the two-window design exists to avoid, and is not even possible, since
bodies are only fetched within `PRUNE_DEPTH` of the candidate tip. The same
applies to a long candidate fork that may later be reorged onto the confirmed
chain: those blocks belong to the candidate chain and must be tiered against
it.

**Blocks below the zone never get their coinbase validated, and that is
sound.** The PPLNS window credits each share by the miner *bitcoin* address
and difficulty in its *header*, which PoW validation already covers. A share's
coinbase only matters if that share won a bitcoin block, and a block more than
one payout depth (~14.7 days at one share per 10s) below the tip has long since had any
such block settled on the bitcoin chain. This is the same trade as Bitcoin
Core's `assumevalid`: old blocks are accepted on accumulated work rather than
re-verified.

**Because the tip moves between the two reads, a block can change tier
mid-flight.** Exposure is `gap / 10s` per boundary block, where `gap` is the
stage-1 to stage-2 latency. In steady state it is zero -- blocks are validated
at `H ~ candidate_tip`, a full payout depth above the boundary. It is systematic only
for a node chronically ~1 payout depth behind and syncing at roughly the network
rate, whose frontier sits on the boundary. The organise channel bounds that
gap: it is deliberately shallow (512) so a queued block waits behind at most a
few hundred others rather than thousands.

In that regime the tip only advances, so the flip is always in-zone ->
below-zone: full content validation ran, chain context is skipped, and the
block is marked `BlockValid`. That is exactly the treatment the design gives
every below-zone block, and it is sound for the reason above.

The reverse flip -- below-zone at stage 1, in-zone at stage 2 -- is the case
with real consequence: the block skipped merkle root, coinbase structure and
script/value/sigop checks, yet would be marked `BlockValid`. It needs the
candidate tip to *shorten* across the boundary, which `write_branch_as_candidates`
does on a reorg onto a shorter branch and `set_top_candidate_height_after_rebuild`
does when an invalidation leaves nothing above the confirmed tip.

It is closed by recording the tier rather than re-deriving it: the validation
worker reports which tier it ran as `content_validated` on
`OrganiseEvent::Block`, the organise worker carries that through its pending
buffer, and `validate_mark_promote` runs the skipped content checks before the
chain-context ones when a block arrives in the zone without them. The forward
flip needs no handling, so the two tiers stay asymmetric: `content_validated`
governs only whether content validation still owes a run, while the live
`check_pplns_zone` read continues to govern whether chain context applies.

### Payout (coinbase) validation
Chain-context validation (`validate_bitcoin_payout` in
`shares/validation/mod.rs`) reconstructs the expected coinbase from the PPLNS
window and checks it against the share's bitcoin merkle root. Success is what
transitions a block from `HeaderValid` to `BlockValid`.

The distribution is the one described in `payout-distribution.md`: skip the
shares not yet mature for the paying share (`COINBASE_MATURITY`, with the first
`COINBASE_MATURITY` shares of the chain always mature), then pay the next
`PPLNS_WINDOW_SHARES` (120,960) shares, each weighted by its share difficulty.
Both counts are fixed share counts with no node-local setting and no bitcoin
difficulty in them. Every node must pay the same window, so they are network
constants rather than config.

On Bitcoin Cash the window holds `BCH_PPLNS_WINDOW_BLOCKS` blocks' worth of
work instead, from the share's BCH prev, and pays only work on that prev's
chain or one block off it (`sharechain_pplns/bch_eligibility.rs`; rules in
[PPLNS accounting](../sharechain/pplns-accounting.md) and
[Current chain](../sharechain/current-chain.md)). The notifier passes its
template's bits and prev (`PayingBlock`), the validator the share header's.
While that chain holds less than half of the window's work, the window also
pays the work on its main chain, the chain most of that work is on
(`main_chain_tip`), so a reorg that orphans every block the window was mined
on leaves it someone to pay. Work on a BCH block not known yet is
`Recoverable` (`UnknownBchPrev`); a window paying no entry (`PaysNoEntry`: at
height 1 where only genesis is present, or when every other entry found a block
no paid chain holds) pays the paying share itself with its own payout address
and cuts (`paying_share_alone_weights`), never the genesis NUMS key.

The window is anchored on the share's declared `prev_share_blockhash`, not the
live confirmed tip, via `PplnsWindow::get_distribution_from_start_hash`. The
work-building path (notify) anchors the coinbase it hands to miners on the same
`prev`, so producer and validator compute the identical distribution for the
same parent -- closing a race where a confirmation advancing between reads made
a mined share's coinbase inconsistent with its declared parent.

Resolving the window walks parent pointers back to a confirmed ancestor and:
- follows `prev_share_blockhash` with no status or membership filter, stopping at
  the first ancestor already inside the cached confirmed window. The blocks it
  steps through are validated in practice because chain-context validation is
  parent-gated, not because the walk itself checks;
- returns an `Err` -- rather than a bootstrap or empty distribution -- on a
  store failure or an unresolvable anchor, so a transient read error cannot
  silently misdirect the reward. An empty window is an error too: the share
  chain mode never pays the node-local bootstrap address.

### Header proof-of-work binding

A share header's proof of work is over its `bitcoin_header` alone. The share
fields are bound to it only through the `ShareCommitment` hash in the bitcoin
coinbase. Without checking that binding, one bitcoin header -- and any real
bitcoin block header meets every share target -- replays under unlimited share
fields, each credited the work its declared `bits` claim.

The rule: every field of `ShareHeader` is fixed by the proof of work, because
`block_hash` covers every field and a free field would give one proof of work
many share hashes. Each field is the bitcoin header itself, digested into the
`ShareCommitment` (the bitcoin address's network class included), fixed by the
coinbase tail (`bitcoin_height`, through the locktime), or the
`coinbase_proof`, whose coinbase txid the bitcoin merkle root fixes. Data the
proof of work fixes but a header cannot check -- the coinbase value, aux
flags, extranonce, nanosecond timestamp and BIP141 witness commitment -- is
not in the header: the `ShareBlock` carries the bitcoin coinbase itself, and
payout validation divides that coinbase's own output total.
`coinbase_proof.rs` has one test per header field.

The binding is checkable from the header alone because of where the
commitment sits. The bitcoin coinbase ends with
`[padding output][OP_RETURN OP_PUSHBYTES_32 <commitment> output][locktime]`
(`stratum/work/coinbase.rs`). The commitment output comes after the BIP141
witness commitment, whose pattern it does not match. The zero-padding output
makes everything before the commitment output a whole number of SHA256 blocks.

`ShareHeader.coinbase_proof` (`shares/coinbase_proof.rs`) carries the SHA256
midstate of that prefix, its length, and `share_witness_root`. A verifier:

1. rebuilds the commitment from the header fields and `share_witness_root`;
2. resumes SHA256 from the midstate over the commitment output and locktime,
   and hashes again, giving the coinbase txid;
3. folds the coinbase merkle branch, giving the bitcoin merkle root, and
   requires it to match the bitcoin header.

No body, store or PPLNS read is needed. The merkle root is fixed by the proof
of work, so a forged proof would need a SHA256 collision. Nothing is exempt:
the genesis share, whose coinbase predates the share chain, has no proof, but
it is built locally and never verified.

`validate_coinbase_proof` runs:

- at header sync, per header, before anything is stored;
- at the block admission gate in `handle_share_block`, before buffering;
- in `validate_share_block` and `validate_below_pplns_depth`.

The block body is not in the block hash, so it is checked against the header
before it is stored. `validate_body_matches_header` runs at the admission gate
and again in both validation paths, reading only the block itself:

1. the non-coinbase transactions each appear once and have the proof's
   `share_witness_root` (a repeated trailing transaction keeps a merkle root,
   CVE-2012-2459);
2. the share coinbase is the one the header implies
   (`build_sharechain_coinbase_for_witness_root`);
3. the bitcoin coinbase has the txid the proof gives
   (`CoinbaseProof::coinbase_txid_for`) and no witness, which a txid does not
   cover.

A failure at the gate is a bad copy of the block, not a bad block: it is never
stored, so the hash stays fetchable, and it never ends a fetch: the block
fetcher asks another peer when the asked one sent it, and ignores it from any
other (`BlockFetcherEvent::BlockNotDelivered`). After the gate the body is the
one the proof of work fixes, and a later failure is the miner's.
`validate_bitcoin_payout` reads the aux flags, extranonce, nanosecond
timestamp, pool signature and witness commitment back out of the bitcoin
coinbase
(`parse_bitcoin_coinbase_fields`), rebuilds the coinbase from the PPLNS window,
and requires the two to be equal. The pool signature is read rather than taken
from this node's config because it is only a tag: nodes configured with
different signatures must agree on every block. It holds the
[coinbase tag](../stratum.md#the-coinbase-tag) of the node that built the
coinbase, read as opaque bytes of any length, so the tag is not a share-chain
rule.

The coinbase merkle branch travels separately from the header, because shares
mined on one template share a branch:

- in a `ShareBlock` body as `template_merkle_branches`;
- in a `ShareHeaders` response (`ShareHeaderBatch`) as a per-message table of
  distinct branches, with each header naming its branch by index. The table
  never spans messages, so dropped or retried responses cannot strand a
  header.

Header sync stores each header's branch, so a node can serve headers it holds
without bodies. A batch also leaves out each header's bitcoin merkle root when
the proof and branch give it back; the receiver derives it, and a forged proof
derives a root whose header fails proof of work. `MAX_HEADERS_IN_RESPONSE`
(600) is sized so the worst case still fits `MAX_P2P_MESSAGE_SIZE`: a distinct
16-deep branch per header with its root included.

### Header timestamps

Header sync applies the timestamp rules
([Timestamp limits](../sharechain/validation.md#timestamp-limits)) to every
header before organising it (`validate_dag_connectivity_and_difficulty` in
`receivers/share_headers.rs`, `ShareValidator::validate_header_timestamp`),
because the parent-anchored ASERT takes each header's target from its
parent's time, below the full-validation zone too. Ancestor times come from
the batch, else the store. A batch with a bad timestamp is refused whole,
without a retry. Block receipt applies the same check before storing
(`BlockReceiver::validate_timestamp`). Both call `check_median_time_past` and
`check_not_too_far_in_future`; a time too far ahead fails there as
`Recoverable` too, for the reason the next section gives.

### Future-time bound on arrival

A share whose `time` is more than `MAX_FUTURE_TIME_SECS` (120 s) ahead of the
local clock is refused when it arrives, by `check_not_too_far_in_future`
inside `validate_header_on_arrival`:

- at header sync, per header, before the batch is organised;
- at the block admission gate in `handle_share_block`, before buffering.

The refusal is `Recoverable`, never a reason to mark the share Invalid. The
verdict depends on the local clock, so nodes whose clocks differ must not
record different permanent verdicts, and the share is accepted when it is
offered again once its time has come. Checking on arrival rather than only at
organise matters because ASERT takes a child's target from its parent's time:
a stored far-future share would let its descendants be mined at the easiest
pool target. `validate_timestamp` still applies the bound at organise, also as
`Recoverable` (the block is re-buffered); that is reachable only if the local
clock moves backwards after arrival.

At the admission gate the share is dropped and its sender kept
(`drop_share_ahead_of_clock`), since an honest peer whose clock runs a
little fast relays such shares. The sender is kept only when the share
passes every other arrival header rule
(`ShareValidator::validate_header_on_arrival_ignoring_clock`) and its
coinbase proof; otherwise it is refused, and a pushing peer disconnected,
as for any other bad share, so being ahead never spares a share without
proof of work. The body checks are skipped: the body is not kept, and a
share relayed by hash or without its payouts reaches the gate unfilled.
Nothing is stored or marked for the dropped share, so once its time has
come it is fetched and accepted like any new share.

### Header sync paging and protocol versions

The request-response protocol is versioned (`ProtocolVersion` in
`node/behaviour/request_response.rs`). A node registers `1.1.0` and `1.0.0`,
newest first. Every request opens its own stream and multistream-select
negotiates the version for that stream, so two current nodes speak 1.1.0 and a
current node falls back to 1.0.0 with a v0.18 peer. The codec reads and writes
each message in its stream's version; only `GetShareHeaders` differs. The Noise
prologue and Identify use `network_prologue()`, frozen at the v0.18 string, so
old and new nodes still connect. Share chain isolation comes from the chain and
genesis segments of these strings, not from the version.

On Bitcoin Cash the strings also carry the rule and message tags. The
message tag gained `headers-resume` with 1.1.0, so a Bitcoin Cash node from
before it fails the Noise handshake with a current one instead of falling
back to 1.0.0; Bitcoin Cash nodes always speak 1.1.0 to each other and 1.0.0
is left for a Bitcoin node talking to upstream's. Since 2026-12-12 the
message tag is fixed (`messages-by-handshake`) and message changes go by
the message version in the handshake (`BCH_MESSAGE_VERSION`); 1.1.0 is part
of message version 1.

A server answers `GetShareHeaders` by the version it arrived on:

- **1.0.0** (`get_headers_for_locator`): from `MAX_UNCLES_DEPTH` heights below
  the first known locator hash, whole heights, each truncated to the 20
  smallest hashes (`MAX_BLOCKS_PER_HEIGHT`). A v0.18 receiver expects this.
  At a height with more than 20 blocks the chain block can sort out while its
  child is served, so such a receiver cannot sync past that height.
- **1.1.0** (`get_headers_after`): every block that is not `Pending` or
  `Invalid`, heights ascending and hashes ascending within a height, with no
  per-height cap. A page stops at exactly `MAX_HEADERS_IN_RESPONSE`, even
  inside a height. The request's `resume_after` (the last header of the
  previous page) continues right after it; a resume point the server does not
  know or no longer serves falls back to the locator.

The receiver keeps asking while pages are full and fetches bodies after a short
or empty page. It accepts any number of blocks at a height; each one is proof
of work at pool difficulty, so serving them all costs an attacker real work and
only slows sync in proportion. A sibling that arrives at an already paged
height is picked up by the deeper-locator retry when its child shows up.

### Uncle selection vs uncle acceptance

These are deliberately different rules, and the asymmetry is intentional.

**Acceptance** (`validate_uncles`, `validate_uncle_positions`) is a pure
function of chain shape: count, no duplicates, and the structural position
rules (an uncle is below the nephew, within `MAX_UNCLES_DEPTH`, not on the
nephew's own ancestry, and not already an uncle of one of the nephew's
ancestors). It deliberately does **not** consult mutable per-node state.

The last rule is upstream's "an uncle may have only one nephew"
(`architecture/validation.adoc`; the wiki's "Uncle Blocks" rule 4), checked
on the nephew's own ancestry from the headers `collect_recent_ancestry`
walks: within `MAX_UNCLES_DEPTH`, only the parent and grandparent can have
named the uncle. Siblings on different branches may each name it, as only
one can stay on the chain. Without the rule the payout window paid such an
uncle twice and both nephews a bonus. It applies on both chains; on Bitcoin
Cash it is part of the `uncle-once` protocol tag.

Whether an uncle's block body is stored is exactly that kind of state, so it is
checked separately (`validate_uncle_bodies_present`) and only for blocks inside
the PPLNS zone. Below the zone a block is validated on PoW alone -- its own
transactions are never read -- so requiring its uncles' transactions would hold
it to a stricter standard than the block itself. Tiering it is also what keeps
this in step with the BlockReceiver's admission gate, which exempts uncles below
`prune_height` because those bodies are never fetched: an uncle sits at most
`MAX_UNCLES_DEPTH` below its nephew, so a nephew with an exempt uncle is a full
payout depth below the zone boundary and never reaches the check. Requiring the body
in both tiers left such a block admitted, stored, and permanently
unvalidatable. An earlier rule -- "an uncle must not be on the confirmed
chain" -- was removed for exactly this reason after it deadlocked nodes in the
sim (SYNC_ISSUES, August 15th): two nodes at different confirmation heights
disagreed about the same block, and the nephew that would have healed the split
was the one being rejected.

For the same reason, acceptance does not reject a nephew whose uncle this node
holds as `Invalid`. `Invalid` is a consensus verdict, but *when* a node reaches
it depends on validation progress, which differs across nodes and lags far
behind header sync during catchup. A node that had not yet validated the uncle
would accept the nephew while a node that had would reject it, and since
`Invalid` is terminal, that split is permanent. The rule would also make payouts
*less* consistent, not more: the distribution is derived from chain shape, so
nodes agree as long as they agree on which blocks are in the chain.

What acceptance does check, on Bitcoin Cash in the payout zone, is the uncle's
own coinbase (`validate_uncle_coinbases`): each uncle must pass the coinbase
check it would face as a share, its window anchored at its own parent and paid
by its own bitcoin header. That check is a pure function of the uncle and its
ancestors, so every node that can run it reaches the same verdict, and the
nephew takes the uncle's verdict kind: `Consensus` for a coinbase that does not
match, `Recoverable` for a missing header or read, `Unresolvable` for a window
below what the node holds. Without it, a share could name an uncle whose
coinbase lies and the window would pay the uncle and the nephew's bonus for a
share no node accepts (#262).

`validate_uncle_headers` does the same for the uncle's header where the
nephew or the uncle follows version 2 or newer: the share-version vote and,
for an uncle of version 2 or newer, the token check against its own known BCH
prev. The header gate cannot decide either without a store.

For a share of version 2 or newer the vote also runs before its header is
organised (`organise_headers`) and before its block is stored and relayed
(`validate_header_before_storing`): a node on version 1 disconnects a peer
that pushes it a version 2 share, so a share the vote refuses must not leave
this node.

Both checks start at version 2 (`ShareVersion::follows_a_voted_version`), as
nodes on version 1 alone do neither. They store a share claiming version 0,
mark it `Invalid` once they have its body, and still accept a version 1
nephew naming it as an uncle. Refusing either earlier would split upgraded
nodes from them before any vote carries.

**Selection** (`Store::find_uncles`) is node-local policy and carries none of
that risk, so it is stricter: candidates must be `BlockValid`, skipping
`HeaderValid`, `Invalid` and `Pending`. Every node validates our produced share the
same way regardless of what we chose, so declining to reference a block we
judged invalid cannot diverge anything. Upstream takes `HeaderValid`
candidates too; this fork does not, because shares are relayed after the
header check (see "Relay after the header check"), before any node has
checked the body. An honest sibling is validated within milliseconds, so it
is named one job later at most, well within `MAX_UNCLES_DEPTH`.

The cost of the gap this leaves is bounded, because an uncle contributes
**nothing to chain state**. `put_confirmed_entry` applies `add_spends_for_block`
only for the block being confirmed, never for its uncles, and an uncle's outputs
are unspendable anyway since `recheck_block_prevouts_with_overlay` requires the
source txid to be confirmed before any spender of it can be confirmed. Referencing an uncle only pays PPLNS weight
(`UNCLE_SCALED_WEIGHT`, plus the nephew's `NEPHEW_SCALED_BONUS`). So the worst
case is that a peer's nephew credits a block we consider invalid -- for work
that was really done, since the block passed PoW at pool difficulty and was
rejected over its contents.

Closing that gap safely would need invalidation to cascade: `mark_invalid`
would also invalidate the block's nephews via the `Uncles` index, so every node
converges on the same verdict whenever it learns. That makes invalidation
recursive over the DAG and needs its own bounding; it is not implemented.

## Files

- `p2poolv2_lib/src/node/emission_worker.rs`
- `p2poolv2_lib/src/node/validation_worker.rs` (ValidationWorker)
- `p2poolv2_lib/src/node/organise_worker.rs`
- `p2poolv2_lib/src/node/actor.rs`
- `p2poolv2_lib/src/node/request_response_handler/block_fetcher.rs` (BlockFetcher)
- `p2poolv2_lib/src/node/p2p_message_handlers/receivers/share_blocks.rs` (handle_share_block, dependency fetching)
- `p2poolv2_lib/src/node/p2p_message_handlers/receivers/share_without_payouts.rs` (shares relayed without their coinbase outputs, rebuilt from the PPLNS window)
- `p2poolv2_lib/src/node/p2p_message_handlers/receivers/share_with_weak_hashes.rs` (shares relayed with weak shares by hash, and the answer to `GetCarriedWeakShares`)
- `p2poolv2_lib/src/node/weak_share_fill.rs` (shares waiting for the weak shares their sender was asked for)
- `p2poolv2_lib/src/shares/handle_stratum_share.rs`
- `p2poolv2_lib/src/shares/validation/mod.rs` (validate_share_block, validate_uncles, validate_bitcoin_payout)
- `p2poolv2_lib/src/accounting/payout/sharechain_pplns/pplns_window.rs` (PplnsWindow, get_distribution_from_start_hash, prev-anchored payout walk)
- `p2poolv2_lib/src/shares/chain/chain_store_handle.rs`
- `p2poolv2_lib/src/store/writer/mod.rs` (StoreWriter + WriteCommand)
- `p2poolv2_lib/src/store/writer/handle.rs` (StoreHandle)
- `p2poolv2_lib/src/store/organise/mod.rs` (candidate/confirmed index management)
- `p2poolv2_lib/src/store/organise/candidate.rs` (get_candidate_blocks_missing_data)
- `p2poolv2_lib/src/store/organise/organise_header.rs` (Store::organise_header, candidate chain logic)
- `p2poolv2_lib/src/store/organise/organise_block.rs` (Store::organise_block, confirmed promotion)
