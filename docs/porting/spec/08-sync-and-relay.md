# 08 Sync and relay

> Native peer only: section 08 of 09.
> Previous: [07 PPLNS accounting](07-pplns-accounting.md).
> Next: [09 Limits and anti-spam](09-limits-and-anti-spam.md).
> Running a node beside your pool? You do not need this page:
> [Find your page](../README.md#find-your-page).

Scope: how a peer that joins the share chain catches up (header sync, then
share block fetch), when it counts itself as current, how new shares,
weak shares and share transactions travel between peers once it is, and
what it does with a share whose parent, uncles, weak shares or payout
outputs it does not have yet. Message layouts are in
[02-wire-messages.md](02-wire-messages.md); the checks a share must pass
are in [05-validation.md](05-validation.md); the limits are summarised in
[09-limits-and-anti-spam.md](09-limits-and-anti-spam.md).

Source of truth: commit `9e04d7f3` (branch `alpha`). All paths are relative
to the repository root; `lib/` stands for `p2poolv2_lib/src/`.

## 1. Terms and what is protocol

| Term | Meaning |
|---|---|
| Header | A share header ([03-share-format.md](03-share-format.md)). Header sync moves headers only. |
| Body | The whole share block: header, Bitcoin Cash coinbase, coinbase merkle branch, share transactions, carried weak shares. |
| Candidate chain | The most-work chain of headers the node knows, bodies or not. Header sync extends it. |
| Confirmed chain | The candidate chain as far as every body is stored and fully validated ([05-validation.md](05-validation.md)). The handshake and "current" read its tip. |
| Servable | A share the node knows whose status is not `Pending` and not `Invalid` (`lib/store/block_tx_metadata.rs:65`, `Status`). |
| Share-chain peer | A connected peer that sent this node a `Handshake` and is not connected only through a Kademlia lookup (`lib/request_response_handler`: `lib/node/request_response_handler/mod.rs:361`, `is_share_chain_peer`). Shares, weak shares, share transactions and announcements go only to these (`lib/node/mod.rs:1088`, `share_chain_peers`). |
| Push | Sending a share, weak share or transaction whole, as a request the receiver answers with `Ack`. |
| Announce | Sending only hashes in an `Inventory`; the receiver fetches what it lacks. |

Every message in this section is a request on its own request-response
stream and gets exactly one response ([01-transport-and-handshake.md](01-transport-and-handshake.md),
[02-wire-messages.md](02-wire-messages.md)). Pushes (`ShareBlock`,
`ShareWithWeakHashes`, `ShareWithoutPayouts`, `WeakShare`, `Transaction`,
`Inventory`, `Handshake`) are answered with `Ack` before the receiver
processes them (`lib/node/p2p_message_handlers/mod.rs:58`, `handle_request`).

Each section marks what is **protocol**, which a peer MUST do to
interoperate with reference nodes, and what is **reference policy**, which
a compatible peer MAY do differently. Reference policy values are the ones
a peer should copy unless it has a reason not to: reference nodes are
tuned against each other.

## 2. When a node is current

A node is **current** when the `time` field of its confirmed tip header is
at most 300 seconds behind its local wall clock (`lib/shares/chain/chain_store_handle.rs:58`,
`MAX_TIP_AGE_SECS`; `:70`, `is_tip_current`; `:543`, `is_current`). A tip
time in the future counts as current. A node with no confirmed chain, or a
store read failure, is not current. The confirmed tip is used, not the
candidate tip, so a node whose headers are synced but whose bodies are not
is still catching up.

Being current is reference policy, but it decides several behaviours a
peer sees:

| Behaviour | Current | Not current | Source |
|---|---|---|---|
| Relay a share received from a peer | Yes, once (section 7) | No | `lib/node/p2p_message_handlers/receivers/block_receiver.rs:664`, `should_relay` |
| Relay a share this node mined | Yes | Yes | `lib/node/validation_worker.rs:423`, `validate_and_emit` (`:529`) |
| Ask a peer for headers of an unknown parent, uncle or announced hash | Yes | No | `lib/node/p2p_message_handlers/receivers/request_missing_blocks.rs:24`, `request_headers_for_missing_blocks` |
| Fetch bodies from the peer that sent the headers | Preferred | Round robin | `lib/node/p2p_message_handlers/receivers/share_headers.rs:772`, `trigger_block_fetch` |
| Sync retry timer (section 4.6) | Off | Every 60 s | `lib/node/actor.rs:1114` |
| Stratum accepts miners (section 13) | Yes | Waits | `lib/stratum/server.rs:381`, `wait_for_chain_sync` |

Weak shares and share transactions are relayed whether or not the node is
current.

A new share chain, or one where no share was found for five minutes, is not
current anywhere. It becomes current again only when a new share is
confirmed, which is why the first node of a chain must accept miners
without waiting (section 13).

## 3. Starting sync: the handshake

On every new connection that is not a Kademlia lookup, each side sends
`Handshake` with its confirmed tip height and hash
(`lib/node/mod.rs:1382`, and `:1362` when upgrading a lookup-only peer;
`lib/node/p2p_message_handlers/senders/handshake.rs:21`,
`build_handshake_message`; layout in [01-transport-and-handshake.md](01-transport-and-handshake.md)).
A node whose store has no confirmed tip sends no `Handshake` at all
(`get_chain_tip` fails and the error is only logged); every reference node
holds the genesis share, so in practice this does not arise.

On receiving a `Handshake` (`lib/node/p2p_message_handlers/receivers/handshake.rs:45`,
`handle_handshake`), a node:

1. Answers `Ack`.
2. Marks the sender a share-chain peer (`lib/node/request_response_handler/mod.rs:498`).
   If the connection is only this node's own Kademlia lookup, it stops
   here: no sync (`:508`). On the peer's first handshake it sends its block
   fetcher every share-chain peer (`:520`; section 5.2).
3. Does nothing more if the peer's tip hash equals its own confirmed tip
   hash (`handshake.rs:93`).
4. Does nothing more if it holds the peer's tip with status `BlockValid`
   (`handshake.rs:98`): it already has the peer's whole chain.
5. Otherwise sends that peer `GetShareHeaders` with a locator built at
   depth 0 (section 4.1), and header sync with that peer begins
   (`handshake.rs:117`).

Heights are never compared. A node ahead of a tip it does not hold still
asks, because it may be on a lighter fork. This is reference policy; any
peer MUST answer a `GetShareHeaders` it receives (section 4.3).

Every connected peer whose tip differs starts its own header sync. The
reference node processes all `ShareHeaders` responses one at a time on a
single queue of 1,024 (`lib/node/response_worker.rs:35`,
`RESPONSE_WORKER_CHANNEL_CAPACITY`; `:104`, `run`), which keeps each peer's
pages in order. A response arriving at a full queue is dropped; the sync
retry (section 4.6) recovers.

```text
New node N                                              Peer P
    |---- TCP, Noise, protocol string (01) --------------->|
    |---- Handshake(N tip height, N tip hash) ------------>|
    |<--- Handshake(P tip height, P tip hash) -------------|
    |<--- Ack                                         Ack ->|
    |  P's tip unknown at N, or not BlockValid              |
    |---- GetShareHeaders(locator, stop=0, resume=none) -->|
    |<--- ShareHeaders(600 headers) -----------------------|
    |  check, organise into candidate chain                 |
    |---- GetShareHeaders([last], stop=0, resume=last) --->|
    |<--- ShareHeaders(600 headers) -----------------------|
    |                    ...                                |
    |<--- ShareHeaders(fewer than 600) --------------------|
    |  header sync with P done: fetch missing bodies (5)    |
    |---- GetData::Block(h1) ----------------------------->|  up to 16 in
    |---- GetData::Block(h2) ----------------------------->|  flight per peer
    |<--- ShareBlock(h1) ----------------------------------|
    |  gate, buffer or store, validate, confirm (6)         |
```

## 4. Header sync

### 4.1 Locator

A locator is a list of share hashes, newest first, that tells the server
what the requester already has (`lib/shares/chain/chain_store_handle.rs:1150`,
`build_locator`). The reference node builds it as follows (reference
policy; any list of known hashes, newest first, works with a reference
server):

1. `T` is the higher of the candidate tip height and the confirmed tip
   height. With no tip at all the locator is empty. With `T = 0` it is
   `[genesis]`.
2. `s = max(T - depth, 0)`. `depth` is 0 for a normal request and larger
   for a retry (section 4.4).
3. Heights: `s, s-1, ..., s-10` (eleven heights, step 1), then the step
   doubles before each further height: `s-12, s-16, s-24, s-40, ...`,
   stopping at 0. Height 0 is always the last entry.
4. Each height maps to the candidate chain's share at that height, or the
   confirmed chain's if the candidate chain has none there. A height with
   neither is left out.

The `stop` hash is always all zeros (no stop) and `resume_after` is absent
(`lib/node/p2p_message_handlers/senders/getheaders.rs:28`,
`build_getheaders_message`).

### 4.2 Batch size

`MAX_HEADERS_IN_RESPONSE` is 600 (`lib/node/p2p_message_handlers/mod.rs:55`).
It is sized so 600 worst-case headers and their branches fit the message
cap ([09-limits-and-anti-spam.md](09-limits-and-anti-spam.md), section 4.2).
A decoder accepts up to `MAX_HEADERS_IN_RESPONSE + MAX_BLOCKS_PER_HEIGHT`,
620, headers and as many distinct branches (`lib/node/messages.rs:44`,
`MAX_SHARE_HEADER_BATCH_LENGTH`; `lib/store/dag_store.rs:45`,
`MAX_BLOCKS_PER_HEIGHT`), the slack a protocol 1.0.0 server may overshoot
by. Bitcoin Cash peers speak 1.1.0 only (`lib/node/behaviour/request_response.rs:166`)
and a 1.1.0 server never overshoots.

### 4.3 Serving `GetShareHeaders` (protocol 1.1.0)

A server MUST answer every `GetShareHeaders` with one `ShareHeaders`
(`lib/node/p2p_message_handlers/receivers/getheaders.rs:31`,
`handle_getheaders`; `lib/store/dag_store.rs:273`, `get_headers_after`):

1. **Start.** If `resume_after` is present and servable here, start at its
   height, after it in the within-height order (`lib/store/dag_store.rs:299`,
   `resolve_page_start`; `:324`, `servable_height`). Otherwise find the
   first locator hash, in list order, that is servable here
   (`lib/store/dag_store.rs:246`, `first_known_for_locator`); at height
   `h` the page starts at height `max(h - 3, 0) + 1`, so fork shares near
   the match get their parents (`:315`, using `MAX_UNCLES_DEPTH` = 3,
   `lib/store/dag_store.rs:19`). If no locator hash is servable, the answer
   is the genesis header alone.
2. **Walk.** Heights ascending from the start, up to and including
   `min(start + 600, top confirmed height)`; at each height every servable
   share, in a fixed total order of their hashes (`lib/store/mod.rs:1010`,
   `get_blockhashes_from_height`; `:1063`, `servable_blockhashes_sorted`).
   There is no per-height cap. The reference order sorts the hashes as
   32-byte strings in internal byte order, byte 0 first (the derived `Ord`
   of `BlockHash`): neither numeric value order nor display order. The
   order only has to be one the server itself uses again when
   it resolves `resume_after`.
3. **Stop** after exactly 600 headers, even inside a height, or right
   after serving the `stop` hash. A server with no confirmed chain sends an
   empty batch.
4. **Content.** Each header with the coinbase merkle branch its coinbase
   proof is checked against, branches deduplicated in a table, plus the
   Bitcoin Cash headers the requester may need to place the shares' BCH
   prevs (a header carries no weak shares, so their paths come with the
   bodies, section 5.4) ([02-wire-messages.md](02-wire-messages.md),
   [06-coinbase-and-commitments.md](06-coinbase-and-commitments.md)).

A server MUST NOT send a page shorter than 600 while it has more headers
to serve below its confirmed top: the requester treats a short page as the
end of sync with that server (section 4.5). A server serves only up to its
own confirmed tip, so headers it holds only on its candidate chain are not
served.

Every share's parent is at the height below it, so pages arrive in
topological order: a parent is earlier in the same page or in a previous
one.

### 4.4 Processing a `ShareHeaders` page

The requester processes each page in order
(`lib/node/p2p_message_handlers/receivers/share_headers.rs:216`,
`handle_share_headers`):

1. Learn the carried Bitcoin Cash headers first
   (`lib/node/p2p_message_handlers/receivers/bch_headers.rs:25`,
   `learn_carried_bch_headers`). A carried header that fails its check
   fails the page.
2. An empty page ends header sync with that peer: go to body fetch
   (section 5).
3. Check the whole page in memory before storing any of it
   (`share_headers.rs:501`, `validate_dag_connectivity_and_difficulty`):
   - every parent outside the page (an anchor) is known here, else
     `MissingExternalParents` (`:670`, `find_chain_anchors`);
   - for each header in page order: the arrival checks and the coinbase
     proof against the page's branch for it; its parent earlier in the
     page or known here, else `MissingParentInBatch`; its timestamp
     against up to 11 ancestors (`:611`, `collect_ancestor_times`); its
     minimum bits equal to the ASERT target from its parent; the
     difficulty band against its parent's band fields; every uncle it
     names earlier in the page or known here, else `MissingUncle`
     (`:643`, `check_uncles_known`). The rules themselves are in
     [04-difficulty.md](04-difficulty.md) and
     [05-validation.md](05-validation.md);
   - the best anchor's chain work plus the page's work is at least one
     share at the easiest target (`:718`, `validate_cumulative_work`;
     `lib/shares/share_block/mod.rs:52`, `MIN_CUMULATIVE_CHAIN_WORK_MULTIPLIER` = 1).
4. On a **missing parent, anchor or uncle** (retryable), send the same
   peer a new `GetShareHeaders` whose locator starts 100 heights below the
   lowest anchor height of the page (`share_headers.rs:40`,
   `DEEP_LOCATOR_DEPTH`; `:95`, `retry_depth`): `depth = candidate tip
   height - max(lowest anchor height - 100, 0)`.
5. On **any other failure**, drop the page and stop syncing with that peer
   for now. The reference node does not disconnect it: the page was a
   response, and responses bypass the per-peer service
   (`lib/node/response_worker.rs:104`). The sync retry (section 4.6) asks
   again later.
6. Store each header's branch, then for each header in page order check
   its uncles and its version against the vote
   ([05-validation.md](05-validation.md) H9) and organise it into
   the candidate chain (`share_headers.rs:360`, `organise_headers`). A
   failure stops the page there; headers before it stay organised.
7. Continue or stop (section 4.5).

### 4.5 Continue or stop

- **Page of 600 or more headers:** send the same peer `GetShareHeaders`
  with `locator = [last header's hash]`, `stop` all zeros,
  `resume_after = last header's hash` (`share_headers.rs:812`,
  `request_next_headers`).
- **Page of fewer than 600:** header sync with that peer is done. Fetch
  the missing bodies (section 5), scanning from the height of the last
  confirmed ancestor of the page's first header, so fork shares at or
  below the confirmed tip are included (`share_headers.rs:736`,
  `trigger_or_request`; `lib/shares/chain/chain_store_handle.rs:1323`,
  `find_fork_point_height`).
- **Refused branch or deep-split stop (reference policy):** when organising
  a batch (in either the `Ok` or `Err` path) hits a trusted-share or
  reorg-floor refusal (`lib/store/mod.rs:731`, `header_sync_refusal`), the
  node stops paging headers from that peer, marks it refused until
  disconnect (`SwarmSend::PeerBranchRefused`, `lib/node/actor.rs:1174`),
  excludes it from block fetching, and asks the next non-refused peer
  immediately while behind (`actor.rs:1636`, `request_headers_from_next_peer`).
  A second share at a trusted height is no such hit while its own parent is
  not refused (`is_uncle_beside_trusted_share`): honest peers serve it as an
  uncle of the trusted chain. A share on top of it is one.
  If organising pauses the node on a deep split
  (`DeepSplitStage::Stopped`), header sync emits `SwarmSend::DeepSplitStopped`,
  drains the block fetcher, and suppresses `candidate_changed` signaling.

Protocol: a requester MUST keep asking while pages are full and MUST
accept any number of shares at one height. Each one costs proof of work at
the share target, so a flood of siblings only slows sync in proportion.

### 4.6 Sync retry

While the node is not current (and not paused on a deep split), every 60
seconds it sends a depth-0 `GetShareHeaders` to one non-refused share-chain
peer (`lib/node/actor.rs:1114`, `SYNC_RETRY_INTERVAL`; `:1605`,
`on_sync_retry_tick`). The timer restarts whenever a `GetShareHeaders` is
sent through the swarm channel (unless dropped because the peer is refused
or the node is stopped on a deep split); the requests the handshake handler
and the retry tick itself send directly do not restart it, and a tick is
skipped if the confirmed tip changed since the previous tick (`:1660`,
`confirmed_tip_progressed`). This rescues a dropped page, a peer that went
away, a rejected page or a dropped body. Reference policy.

## 5. Share block fetch

### 5.1 What to fetch

After header sync with a peer ends, the node lists every share it knows a
header of but holds no body for, at heights from
`max(min(fork height, confirmed height + 1), prune floor)` up to the
candidate tip, plus any uncle those headers name that lacks a body
(`lib/store/organise/candidate.rs:226`, `get_candidate_blocks_missing_data`;
`:354`, `missing_data_scan_start`). The prune floor is
`candidate tip height - prune depth` (`lib/store/prune_blocks.rs:52`,
`prune_height_for_tip`; `BCH_PRUNE_DEPTH`,
`lib/accounting/payout/sharechain_pplns/pplns_window.rs:436`): bodies
below it are never fetched, and a peer MUST NOT require them.

Separately, when a body is stored, the parents of its carried weak shares
whose bodies the node lacks are queued at once, with no preferred peer, and
then the shares those are mined on (section 8).

### 5.2 Who to ask and how many

Reference policy (`lib/node/request_response_handler/block_fetcher/mod.rs`):

| Rule | Value | Source |
|---|---|---|
| Request | `GetData::Block(hash)`, one hash per request | `dispatch_pending_requests`, `:602` |
| Preferred peer | While current: the peer whose headers or share named the hash. While not current, for a carried weak share's parent (section 8), or for a retry (section 5.3): none | `share_headers.rs:772`; `handle_fetch_blocks`, `block_fetcher/mod.rs:369`; `queue_blocks`, `:402` |
| Without a preferred peer, or when it is full | Round robin over the peers in the fetcher, skipping full ones, refused peers, and peers that failed the hash (section 5.3) | `peer_selector.rs:103`, `select_peer_for_block`; `:81`, `select_peer_excluding` |
| Peers in the fetcher | Every non-refused share-chain peer, sent to the fetcher whenever one sends its first handshake or stops being lookup only, so round robin covers peers whose header sync has not ended; also any non-refused peer whose header page or share led to a fetch; refused peers are removed until disconnect (`handle_peer_refused`, `:343`), and a deep-split stop drains queues and halts dispatch (`handle_deep_split_stopped`, `:350`) | `handle_peers_updated`, `:325`; `handle_fetch_blocks`, `:369`; `handle_peer_removed`, `:534`; `lib/node/request_response_handler/mod.rs:343`, `update_block_fetcher_peers` |
| In flight per peer | 16 | `MAX_IN_FLIGHT_PER_PEER`, `:27` |
| Timeout | 10 s, checked every 5 s | `REQUEST_TIMEOUT`, `:34`; `TICK_INTERVAL`, `:37` |
| Batch | Hashes are queued in batches of 1,000; the next batch starts when the current one has no request pending or in flight | `FETCH_BATCH_SIZE`, `:47`; `refill_pending_from_backlog`, `:593` |
| Duplicates | A hash already queued or in flight is not queued again | `queue_blocks`, `:419` |
| Parked | At most 1,000 hashes every peer failed, each asked of every peer again after 60 s | `MAX_PARKED_BLOCKS`, `:60`; `PARKED_RETRY_INTERVAL`, `:54` |

### 5.3 Completion and retry

- A request completes when the share is already stored, or when a copy of
  it is taken: one that passes the arrival gate (section 6, step 2),
  requested or pushed, from any peer
  (`lib/node/p2p_message_handlers/receivers/share_blocks.rs:213`,
  `clear_block_fetch`; `block_fetcher/mod.rs:427`,
  `handle_block_request_completed`).
- A copy that is **not taken** completes nothing. It fails the gate, or its
  time is ahead of the local clock (section 6, step 2), or it carries only
  the summary of its weak shares inside the payout depth (section 6,
  step 3), or a Bitcoin Cash header sent with it fails its check (rule A1 of
  [05-validation.md](05-validation.md)). Such a copy says nothing about the
  share: anyone who has the header can make one. A node that ended its
  request on it could be kept from fetching a share by one peer that sends
  bad copies of it.
- A request that times out goes to the front of the queue with no
  preferred peer, so round robin picks the next peer
  (`block_fetcher/mod.rs:675`, `retry_timed_out_requests`; `:706`,
  `requeue_for_retry`).
- A peer **fails** a hash when the request is in flight to it and it
  answers `NotFound(Block)`, sends a copy that is not taken, or disconnects
  (`lib/node/p2p_message_handlers/mod.rs:458` and `:481`,
  `handle_response`; `share_blocks.rs:222`, `report_block_not_delivered`;
  `block_fetcher/mod.rs:444`, `handle_block_not_delivered`; `:519`,
  `remove_peer_and_retry_its_blocks`).
  From any other peer, a `NotFound` or a copy that is not taken changes
  nothing: a late answer to a request that already timed out, or a copy
  pushed by a peer that was never asked. The hash goes to the front of the
  queue with no preferred peer and is never sent again to a peer that
  failed it, so each peer is asked at most once (`:469`,
  `retry_from_other_peers`).
- When every peer in the fetcher has failed it, the hash is **parked**
  (`:484`, `park`). Every 60 s, checked every 5 s, each parked hash goes
  back to the front of the queue with its failed peers forgotten, so every
  peer is asked once more (`:503`, `requeue_parked_blocks`). This is what
  fetches it on a node that is current and hears no new headers, so runs
  no scan. A peer that sent headers it has no bodies for therefore costs
  each other peer one `GetData` and one `NotFound` per hash a minute, not a
  stream of requests; where every peer's copy fails, a round costs one body
  from each. At most 1,000 hashes are parked; past that, the hash is dropped
  until the next scan. A scan, or a stored body's weak share, naming a
  parked hash queues it again at once, and its body arriving by any path
  ends it.

All of this is reference policy. A port SHOULD likewise ask another peer
for a hash one peer failed, and ask again later when every peer has: a node
that waits for its next header sync can stall on one missing body for as
long as no new header arrives. It SHOULD NOT end a request on a copy it
does not take.

### 5.4 Serving `GetData::Block`

A server MUST answer `GetData::Block(hash)` with `ShareBlock` carrying the
whole stored share and the Bitcoin Cash headers a receiver may need to
place the BCH prevs of the share and of each weak share it carries
(section 7.3), or `NotFound(Block(hash))` if it has no body
(`lib/node/p2p_message_handlers/receivers/getdata.rs:27`,
`handle_getdata_block`). The share may be on any branch and need not be
confirmed. A share served this way always has its coinbase with every
output. Its weak shares are whole, except that a body below the payout
depth may carry only the summary of its weak shares
(`pruned_weak_shares`, `lib/store/share_store.rs:408`) once the server has
pruned them; a receiver MUST accept both forms ([03-share-format.md](03-share-format.md)).

`GetShareBlocks` is answered with an `Inventory` of up to 500 block hashes
(`lib/node/p2p_message_handlers/receivers/getblocks.rs:18`, `MAX_BLOCKS`)
but the reference node never sends it; a new peer need not send it either.

## 6. Receiving a share body

Every share body, whether pushed, fetched, or rebuilt from a compact
relay (sections 9 and 10), goes through the same path
(`lib/node/p2p_message_handlers/receivers/share_blocks.rs:48`,
`handle_share_block`).

1. **Already stored.** If the body is stored and not confirmed, queue it
   for full validation again; otherwise ignore it (`:70`). This is the only
   way a share whose check ended without a verdict is checked again.
2. **Arrival gate.** Proof of work, coinbase proof, size, body matching
   header, no coinbase after index 0 (`:147`, `validate_arrival_gates`;
   [09-limits-and-anti-spam.md](09-limits-and-anti-spam.md), section 4.1;
   [05-validation.md](05-validation.md)). A body that fails the gate is
   never stored and ends no fetch, so its hash stays fetchable.
   - Pushed as a request: the request fails and the reference node
     disconnects the sender (`lib/service/mod.rs:122`, `run_peer_service`).
   - Received as a `GetData` response: dropped, no disconnect, and the
     share is asked of another peer (section 5.3).
   - Only its time is ahead of the local clock: dropped, and the sender
     kept (`:250`, `drop_share_ahead_of_clock`). If it was the asked peer,
     another one is asked.
3. **Block receiver** (`lib/node/p2p_message_handlers/receivers/block_receiver.rs:884`,
   `process_share_block_at`):
   - already `BlockValid` or `Invalid` here: ignore;
   - its height known and below the prune floor: drop (`:931`);
   - it carries only a weak share summary but is within the payout depth
     of the candidate tip: drop this copy (`:914`; `:457`,
     `below_payout_depth`). A whole copy that already waits in the buffer
     (section 8) stays there, and if the asked peer sent the pruned one,
     another peer is asked for a whole one (section 5.3);
   - parent or an uncle has no stored body (and is above the prune floor):
     buffer it if every one of them is at least known as a header or is
     itself buffered, or if this node asked for it because a stored share
     needs it; otherwise drop it (section 8);
   - otherwise run the header checks that need the parent: ASERT minimum,
     difficulty band, timestamps, uncle rules, the Bitcoin Cash prev is
     a known header, and the share-version vote (`:598`,
     `validate_header_before_storing`; `:616`, `validate_bch_prev_known`). Failure drops the body without a verdict;
   - store the body and organise its header in one write, relay it if
     section 7 allows, ask for the missing parents of its carried weak
     shares (section 8), queue it for full validation, then retry every
     buffered descendant it unblocks (`:795`, `store_and_emit_validation`;
     `:973`, `drive_descendants`).

Full validation follows and either marks the share `BlockValid` or
`Invalid` ([05-validation.md](05-validation.md)); a full-validation
verdict never disconnects anyone.

## 7. Steady-state relay of new shares

### 7.1 Push, once, before full validation

Protocol: new shares are **pushed** whole to peers, not announced. The
reference node never sends a block `Inventory`
(`lib/node/p2p_message_handlers/senders/inventory.rs:22`,
`send_block_inventory`, has no caller outside tests). It still answers one:
an `Inventory(BlockHashes)` naming a hash it lacks, while current, makes it
send the announcer `GetShareHeaders` (`lib/node/p2p_message_handlers/receivers/inventory.rs:50`).

A share received from a peer is relayed exactly once, at the moment its
body is first stored, when all of these hold
(`block_receiver.rs:664`, `should_relay`):

- its body was not stored before (a second copy is never relayed);
- its parent is not `Invalid` here;
- the node is current.

The relay happens after the header checks of section 6 and **before full
validation**, as BIP152 high-bandwidth compact blocks do. Full validation
then marks the share; nothing is relayed again
(`lib/node/validation_worker.rs:423`, `validate_and_emit`). A share this
node mined is relayed once, after its own full validation, whether or not
the node is current (`validation_worker.rs:529`).

A compatible peer SHOULD relay at the same point. Relaying only after full
validation is allowed but adds a validation delay per hop and raises the
stale rate. A peer MUST NOT relay a share that failed the arrival gate.

### 7.2 To whom

The relay goes to every share-chain peer not already known to have the
share (`lib/node/p2p_message_handlers/senders/share_block.rs:178`,
`send_share_block_broadcast`; `lib/node/actor.rs:1462`). A peer is known
to have a share once it sent it to this node (as a push, a response or a
block `Inventory`) or this node sent it to that peer; the reference node
remembers the last 100 such hashes per peer
(`lib/node/request_response_handler/mod.rs:450`, `record_peer_knowledge`;
`lib/node/request_response_handler/peer_block_knowledge.rs:11`,
`MAX_KNOWN_BLOCKS_PER_PEER`). Reference policy; the effect a peer can rely
on is that the sender of a share does not get it back from the next hop.

### 7.3 Which message

The relaying node chooses the message for each share
(`share_block.rs:223`, `relay_message`). The compact forms are used only
for a share whose owner is a Bitcoin Cash P2PKH (`carries_band`,
`lib/shares/share_block/mod.rs:286`), which every Bitcoin Cash share is;
any other share goes as `ShareBlock`:

| Share | Message |
|---|---|
| Coinbase outputs take at least 50,000 bytes (`RELAY_WITHOUT_PAYOUTS_MIN_BYTES`, `share_block.rs:67`) | `ShareWithoutPayouts` (section 10) |
| Smaller outputs, carries weak shares | `ShareWithWeakHashes` (section 9) |
| Smaller outputs, no weak shares | `ShareBlock` |

The output size is the sum of the serialized sizes of the coinbase's
outputs (`share_block.rs:250`, `coinbase_output_bytes`). Both compact forms
list every carried weak share by proof-of-work hash and also send whole
the ones peers may lack: those this node's weak pool took less than 400 ms
ago, and those it does not hold (`share_block.rs:43`,
`PREFILL_WEAK_SHARE_MILLIS` = 2 x `WEAK_ANNOUNCE_INTERVAL`; `:95`,
`weak_shares_to_prefill`). Each relay also carries the Bitcoin Cash
headers the BCH prevs of the share and of its weak shares may need
(`share_block.rs:131`, `queue_share_block_broadcast`).

The sender picks those headers per share (`required_path`,
`lib/shares/bch_carried_headers.rs:65`): walk back from the share's BCH
prev until a header that is on the sender's own BCHN best chain and is at
or below the BCH prev of the share's parent (any header, when the parent's
BCH prev is unknown). The headers walked over, oldest first, are the path;
the one the walk stops at is not included. If the path would exceed
`MAX_PATH_HEADERS` (100), or the walk leaves the headers the sender knows,
the share carries none. A message that carries a share's body
(`ShareBlock`, `ShareWithWeakHashes`, `ShareWithoutPayouts`) also walks
the same way for each weak share in that body, from the weak share's BCH
prev and the BCH prev of its own parent, once for each distinct pair of
parent and BCH prev (`ChainStoreHandle::carried_bch_headers`,
`lib/shares/chain/chain_store_handle.rs:797`). A receiver checks each
carried weak share's BCH prev (V14 and section 7.2.1 of
[05](05-validation.md)), and a block that lost an orphan race with weak
shares but no share mined on it reaches a node that never had it in no
other message. A `ShareHeaders` page carries only its shares' own paths.

A message's table starts with the union of its shares' paths,
deduplicated, sorted by (height, hash) and cut to the message's room by
dropping the newest; a later message carries the rest. Each weak share's
path is then added whole if its new headers fit the room left, and left
out whole otherwise, so weak shares never push out a share's own headers.
The table goes oldest first, by (height, hash) (`merge_for_message`,
`lib/shares/bch_carried_headers.rs:128`). A `ShareHeaders` page has room
for `MAX_CARRIED_BCH_HEADERS` (128). A share's body has room for 128 too,
or fewer when more would take its `ShareBlock` message over
`MAX_P2P_MESSAGE_SIZE` (`carried_header_room`,
`lib/node/messages.rs:1294`): the largest Bitcoin Cash share has room for
88. A relay takes the room of the whole share for every form; a compact
form of a share that large leaves its coinbase outputs out and is smaller.
This is reference policy; a receiver checks only rule A1 of
[05](05-validation.md).

The 50,000-byte threshold and the 400 ms prefill window are reference
policy: a receiver MUST accept all three messages for any share, and the
choice between them never changes the share. Sync and `GetData::Block`
always send `ShareBlock` with every coinbase output (section 5.4).

### 7.4 Receiving a pushed share

For `ShareBlock`, `ShareWithWeakHashes` and `ShareWithoutPayouts` alike
(`lib/node/p2p_message_handlers/mod.rs:159`, `:198`, `:240`):

1. Answer `Ack`.
2. Learn the carried Bitcoin Cash headers; a bad one fails the request.
3. Complete the share if it came compact (sections 9 and 10), then handle
   the body as in section 6.
4. If the share's parent or an uncle has no header here and the node is
   current, send the sender `GetShareHeaders` with a depth-0 locator
   (`request_missing_blocks.rs:24`).

```text
Miner's node A                Node B                          Node C
   | share s mined, fully       |                                |
   | validated                  |                                |
   |-- ShareWithWeakHashes(s) ->|                                |
   |<-------------------- Ack --|                                |
   |                            | gate (6), fill weak shares (9) |
   |                            | parent stored: header checks   |
   |                            | store s; current, first copy:  |
   |                            |-- ShareWithWeakHashes(s) ----->|
   |                            |   (not back to A: A sent it)   |
   |                            | full validation of s           |
   |                            |   -> BlockValid or Invalid,    |
   |                            |      nothing relayed again     |
```

## 8. Unknown parents and uncles

A share's parent and uncles are its named ancestors. A peer MUST bound
what it keeps for shares whose ancestors it lacks; the reference node:

- **Drops** a body that names any ancestor it does not know even as a
  header, and has not buffered either (`block_receiver.rs:505`,
  `ancestors_known`; `:942`). Buffering it would let cheap fake parents
  crowd out honest shares. While current, the push handler then asks the
  sender for headers (section 7.4, step 4); the share comes back through
  header sync and block fetch. A body asked for because a stored share needs
  it is the exception (below).
- **Buffers** a body whose ancestors are all known as headers or buffered,
  but not all stored as bodies (`:949`, `add_to_pending`), and releases it
  when they arrive (`:973`, `drive_descendants`).

| Pending buffer | Value | Source |
|---|---|---|
| Blocks | 1,024 | `block_receiver.rs:42`, `MAX_PENDING_BLOCKS` |
| Bytes (consensus encoding) | 32 MiB; a single body larger than that is not buffered | `:53`, `MAX_PENDING_BYTES`; `:320` |
| Age | 600 s, checked when the next body arrives | `:58`, `PENDING_BLOCK_TTL`; `:379`, `expire_pending` |
| Over a bound | Oldest evicted first | `:360`, `evict_overflow` |

The buffer is shared by all peers, since peer identities are free. An
honest body evicted or expired while its header is on the candidate chain
is fetched again by the next missing-body scan (section 5.1).

During header sync, a missing parent or uncle is answered with a deeper
locator (section 4.4, step 4). A weak share whose parent is unknown is held
(section 11.4).

A stored body's carried weak shares name parents too, on any branch, and
the body's checks read them ([05-validation.md](05-validation.md) section
7.2.1): each parent's header and, to rebuild the payouts of a weak share,
the bodies of the shares from its parent down to the confirmed chain. Once a
body is stored, the reference node asks for each such parent it holds no
body of, by hash, round robin over the peers in the block fetcher
(`block_receiver.rs:688`, `request_missing_weak_parents`;
`lib/node/request_response_handler/block_fetcher/mod.rs:87`,
`FetchFromAnyPeer`). Header sync never serves an `Invalid` share (section
4.3), yet a weak share mined on one may pass before the share's body is
checked and be carried by honest nodes; `GetData::Block` serves it whatever
its status (section 5.4). A peer SHOULD fetch such parents, or it cannot
check the carrier.

The parent may be the top of a branch the peer never saw, as after two
halves of the pool met again through a third node: header sync asks from the
peer's own tip, so it need not bring that branch. The reference node
therefore buffers a body it asked for this way whether or not it knows the
body's own parent and uncles, and asks by hash for each of those it holds no
body of (`block_receiver.rs:769`, `process_needed_share`; `:523`,
`missing_bodies`). It walks down the branch like this until it meets a share
it has stored, then stores the branch from there up. A peer SHOULD walk down
in the same way: one that drops the parent for want of the share below it can
never check the carrier, and its confirmed chain ends there.

An answer can be lost, refused or evicted, and a restart empties the buffer.
So when a check of a stored share, or the payout window, cannot read a share
because the reference node has not stored it, the failure names that share and
the node asks for it again (`:724`, `request_missing_shares`). The walk and
these repeats ask for each hash at most once every 60 s, and for at most 1,024
hashes in that time
(`lib/node/p2p_message_handlers/receivers/block_receiver/needed_shares.rs:14`,
`MAX_NEEDED_SHARES`). The parents asked for when a body is stored, at most
640 for each body (`WEAK_CAP`), do not wait for that limit.

## 9. Shares relayed with weak shares by hash

`ShareWithWeakHashes` carries the share with no weak shares in its body,
the list of the carried weak shares' proof-of-work hashes in carried order,
and some of them whole ("prefilled") (`lib/node/messages.rs:611`; layout in
[02-wire-messages.md](02-wire-messages.md)). Decoding refuses one whose
body holds weak shares or a weak share summary (`messages.rs:696`) or that
lists more than `WEAK_CAP` = 640 hashes (`lib/shares/weak.rs:92`).

The receiver (`lib/node/p2p_message_handlers/receivers/share_with_weak_hashes.rs:60`,
`handle_share_with_weak_hashes`):

1. If the share is stored, or fails the arrival checks or coinbase proof,
   handles it as a plain body (section 6), which drops or rejects it.
2. **Protocol:** refuses the request, and so disconnects the sender,
   unless the list holds exactly the header's `weak_count` hashes, none
   twice, and every prefilled weak share is listed and prefilled once
   (`:264`, `check_weak_hashes_listed`). An honest sender lists the body
   it stored, which its header binds.
3. Fills each listed hash from its weak pool (only weak shares that passed
   their checks), then empty slots from the prefilled ones (`:305`,
   `fill_slots`). Prefilled weak shares that filled a slot are also checked
   as relayed weak shares (section 11.4) (`:331`, `check_as_relayed`).
4. If every slot is filled, completes the share (step 7).
5. Otherwise asks the sender `GetCarriedWeakShares(share hash, missing
   hashes)` (`:163`) and waits for `CarriedWeakShares` from that peer
   only, for at most 10 s, in the fill book (`lib/node/weak_share_fill.rs`):

   | Fill book | Value | Source |
   |---|---|---|
   | Wait | 10 s | `weak_share_fill.rs:30`, `WEAK_FILL_TIMEOUT` |
   | Shares waiting, all peers | 64 | `:34`, `MAX_WEAK_FILLS` |
   | Shares waiting on one peer | 8 | `:38`, `MAX_WEAK_FILLS_PER_PEER` |
   | Other relayers remembered per share | 8 | `:42`, `MAX_OTHER_RELAYERS` |

   A share already waiting is not asked for again; its new relayer is
   remembered. With the book full, the share is fetched whole at once. An
   answer from any other peer, a late one, or a second one is dropped
   (`:110`, `answer`).
6. After the answer or the timeout, puts the weak shares that fill empty
   slots in and checks them as relayed weak shares.
7. **Complete** (`:359`, `complete_share`): with a slot still empty, or
   with weak shares that do not rebuild the header's weak root
   (`check_weak_shares_match_header`), the share is not complete. It is
   fetched whole through the block fetcher (section 5), from the first
   other peer that relayed it meanwhile, else from the sender (`:192`;
   `:401`, `fetch_share_whole`). It is never stored or marked invalid on
   this path. A complete share goes to section 6; if that rejects it, the
   sender is disconnected, and the first other peer that relayed the share
   meanwhile is asked for it whole (`:213`), since its own relay was dropped
   for the one that waited.

A server answers `GetCarriedWeakShares(share hash, hashes)` with
`CarriedWeakShares(share hash, weak shares)`: those of the stored share's
carried weak shares whose proof-of-work hashes were asked for, in carried
order, or none when it has no body (`:226`,
`handle_get_carried_weak_shares`). It MUST always answer.

```text
Sender S                                   Receiver R
   |-- ShareWithWeakHashes(s, hashes, prefill) -->|
   |<------------------------------------- Ack ---|
   |                  list ok? else disconnect S  |
   |                  fill from weak pool, prefill|
   |<-- GetCarriedWeakShares(s, missing) ---------|  only if some missing
   |--- CarriedWeakShares(s, weak shares) ------->|  within 10 s
   |                  weak root matches?          |
   |                    yes: handle body (6)      |
   |                    no, or timeout:           |
   |<-- GetData::Block(s) ------------------------|  or to another relayer
   |--- ShareBlock(s) whole --------------------->|
```

## 10. Shares relayed without payouts

A share whose coinbase outputs take at least 50,000 bytes (about 1,400
P2PKH payees) is relayed as `ShareWithoutPayouts`: a `ShareWithWeakHashes`
whose Bitcoin Cash coinbase has no outputs, plus the outputs' total in
satoshis, the sum saturating at `2^64 - 1` (`lib/node/messages.rs:749`;
`:743`, `ShareWithoutPayouts::new`). Decoding refuses one whose share
header is not a Bitcoin Cash header carrying band fields, or whose
coinbase has any output (`messages.rs:804`, `:809`).

Every node rebuilds a share's coinbase from its own PPLNS window to
validate it ([06-coinbase-and-commitments.md](06-coinbase-and-commitments.md),
[07-pplns-accounting.md](07-pplns-accounting.md)), so the outputs need not
travel. The receiver
(`lib/node/p2p_message_handlers/receivers/share_without_payouts.rs:200`,
`handle_share_without_payouts`):

1. If the share is stored, or fails the arrival checks or coinbase proof,
   handles it as a plain body (section 6).
2. Rebuilds the outputs from the PPLNS window anchored at the share's
   parent, the header and the carried total, and keeps the coinbase input
   as sent (`lib/shares/validation/mod.rs:2265`,
   `rebuild_coinbase_without_payouts`).
3. **Protocol:** goes on only if the rebuilt coinbase's txid equals the
   txid the header's coinbase proof gives (`validation/mod.rs:2262`). The
   proof of work commits to that txid, so the rebuilt coinbase is the
   coinbase the miner hashed.
4. On success, continues with the weak hash list as in section 9.
5. If it cannot rebuild (parent or window not here yet, window still
   loading, txid mismatch) or keeps no window, fetches the share whole from
   the sender through the block fetcher (`share_without_payouts.rs:233`,
   `:259`). It never disconnects the sender for this: the sender may have
   relayed the share before validating it (section 7.1), and only the
   whole share shows whether its coinbase pays the window.

```text
Sender S                                   Receiver R
   |-- ShareWithoutPayouts(s, total) -------->|
   |<----------------------------------- Ack -|
   |              rebuild outputs from window |
   |              txid == coinbase proof txid?|
   |                yes: fill weak shares (9) |
   |                no, or cannot rebuild:    |
   |<-- GetData::Block(s) --------------------|
   |--- ShareBlock(s) whole ----------------->|
```

## 11. Weak share gossip

Weak shares ([03-share-format.md](03-share-format.md),
[04-difficulty.md](04-difficulty.md)) travel ahead of the share that
carries them, so that a share relayed by hash finds them already in the
receiver's weak pool.

### 11.1 Weak shares this node found: push

A weak share this node's miners found is checked like any other, pooled,
and pushed whole as `WeakShare` to every share-chain peer
(`lib/node/actor.rs:583`, `plan_weak_share_relay`; `:1380`,
`send_local_weak_share`). Each peer answers `Ack`.

### 11.2 Weak shares from peers: announce

A weak share received from a peer that passes its checks is announced by
hash, not pushed again (`lib/node/actor.rs:583`). Every 200 ms the node
sends each share-chain peer one `Inventory(WeakShareHashes)` with up to
640 queued hashes, leaving out the hashes that peer itself sent this node,
and sends nothing to a peer left with an empty list (`actor.rs:488`,
`WEAK_ANNOUNCE_INTERVAL`; `:548`, `flush`; `:1398`,
`flush_weak_announcements`, called at `:1294`). At most 122,880 hashes wait;
the oldest is dropped past that (`:481`, `MAX_PENDING_WEAK_ANNOUNCEMENTS`). With no
share-chain peer, hashes wait for the next interval. Interval and batch
are reference policy; a receiver MUST accept any inventory and SHOULD
expect at most 640 hashes in it.

### 11.3 Fetching announced weak shares

On `Inventory(WeakShareHashes)` the receiver answers `Ack`, keeps the
first 640 hashes and drops the rest (`lib/node/p2p_message_handlers/receivers/inventory.rs:74`,
`forward_weak_share_hashes`). A hash its pool already accepted, or one it
holds waiting for a parent, is not fetched. Each other hash is fetched
with `GetData::WeakShare(hash)` from one announcer at a time
(`lib/node/weak_share_fetch.rs`):

| Fetch book | Value | Source |
|---|---|---|
| Fetches in flight per peer | 16 | `weak_share_fetch.rs:28`, `MAX_WEAK_FETCHES_PER_PEER` |
| Fetches in flight, all peers | 512 | `:34`, `MAX_WEAK_FETCHES_IN_FLIGHT` |
| Timeout before the next announcer is asked | 10 s, checked every 1 s | `:47`, `WEAK_FETCH_TIMEOUT`; `lib/node/weak_share_worker.rs:82`, `HELD_RELEASE_INTERVAL` |
| Further announcers remembered per hash | 8 | `:22`, `MAX_ANNOUNCERS_PER_HASH` |
| Hashes waiting to be asked | 122,880 (`MAX_POOL_WEAK_SHARES`); further new hashes ignored | `:41`, `MAX_WANTED_WEAK_SHARES` |
| Held hashes not fetched again | 30,720, oldest forgotten first | `:54`, `MAX_HELD_FETCHES` |

The next remembered announcer is asked when the first answers `NotFound`,
times out, sends a body that fails its consensus check, or is over its
rate (`:208`, `not_found`; `:219`, `invalid`; `:233`, `rate_limited`;
`:298`, `poll`). A hash whose first announcer has no free slot is asked of
a later announcer that has one (`:330`, `ask_a_free_announcer`).

A server answers `GetData::WeakShare(hash)` with `WeakShare` if the hash is
in its weak pool, else `NotFound(WeakShare(hash))` (`lib/node/p2p_message_handlers/receivers/getdata.rs:91`,
`handle_getdata_weak_share`). A weak share held for its parent, or expired,
is `NotFound`. It MUST always answer.

### 11.4 Checking a received weak share

A weak share that arrives pushed or fetched is handled once
(`lib/node/p2p_message_handlers/mod.rs:376`, `handle_weak_share`;
`lib/node/weak_share_worker.rs:301`, `handle`):

1. **Admit** (`lib/shares/weak_pool.rs:867`, `admit`). Drop it if its
   proof-of-work hash already passed its checks here. Drop it if its peer
   is over the per-peer rate: a token bucket of 192 weak shares a second
   with bursts of 1,280 (`weak_pool.rs:72`, `PEER_WEAK_SHARES_PER_SECOND`;
   `:74`, `PEER_WEAK_SHARE_BURST`; `:711`, `take_peer_token`; up to 1,024
   peers remembered, `:77`, `MAX_PEER_ALLOWANCES`). This node's own weak
   shares are not rate limited.
2. **Invalid parent.** A parent this node holds as `Invalid`: refuse it
   unchecked. The hash is not remembered, no other announcer is asked and
   the peer stays connected: it may have taken the weak share before it
   found the parent invalid (`weak_share_worker.rs:387`,
   `parent_height`; `:402`, `refuse_on_invalid_parent`). Node
   policy, as for a share on an `Invalid` parent (section 7.1): a share
   carrying such a weak share is valid
   ([05-validation.md](05-validation.md) section 7.2.2).
3. **Too deep.** Parent height `p` and confirmed tip height `t` with
   `p + 48 <= t`: drop, before any other check (`weak_share_worker.rs:378`,
   `too_deep`; `weak_pool.rs:104`, `can_be_carried`; `WEAK_DEPTH`,
   `lib/shares/weak.rs:118`).
4. **Unknown parent.** Hold it unchecked (`weak_share_worker.rs:415`,
   `hold`). For the first weak share waiting on that parent, ask the sender
   for headers as in section 7.4, step 4, at most once per peer per
   second. Held weak shares are bounded to 30,720 and 45 MiB, the source
   holding the most bytes losing its oldest first, and each is dropped
   after 480 s (`WEAK_DEPTH` share periods) (`weak_pool.rs:87`,
   `MAX_HELD_WEAK_SHARES`; `:91`, `MAX_HELD_WEAK_SHARE_BYTES`; `:97`,
   `max_held_millis`). Every second, held weak shares whose parent arrived
   are checked as new, or refused as in step 2 when the parent is `Invalid`
   (`weak_share_worker.rs:458`, `release_held`).
5. **Check** every weak share rule ([05-validation.md](05-validation.md))
   (`weak_share_worker.rs:516`, `check_and_pool`):
   - consensus failure: refuse, do not remember the hash (so an altered
     copy relayed first cannot keep the real one out), ask the next
     announcer, and disconnect the peer that sent it (`:570`,
     `drop_peer_of_invalid_weak_share`). This is protocol: an honest peer
     never relays a weak share that fails these checks;
   - cannot finish yet: hold it and check again later;
   - pass: pool it, remember the hash as seen, and queue it for relay:
     push if this node found it, announce otherwise (`weak_pool.rs:905`,
     `insert`).

A parent is relayed before its body is checked (section 7.1), so a weak
share on it may pass step 2 and be pooled before the parent is found
`Invalid`. When the node next picks weak shares for a share of its own, it
drops from the pool those whose parent it now holds as `Invalid`
(`weak_pool.rs:986`, `select_for_share`).

| Weak pool | Value | Source |
|---|---|---|
| Pooled weak shares | 122,880; a full pool takes a new one only in place of one on an older parent | `weak_pool.rs:58`, `MAX_POOL_WEAK_SHARES` |
| Hashes remembered as seen | 983,040 | `:61`, `MAX_SEEN_WEAK_SHARES` |
| Queue into the checker | 10,240; a full queue drops the weak share | `weak_share_worker.rs:70`, `WEAK_SHARE_EVENT_CHANNEL_CAPACITY` |
| Queue of fetch events | 256 | `:76`, `WEAK_FETCH_EVENT_CHANNEL_CAPACITY` |
| Queue of weak shares to relay | 5,120; a full queue skips the relay, the weak share stays pooled | `weak_pool.rs:81`, `WEAK_RELAY_CHANNEL_CAPACITY` |

```text
Node A (miner found w)        Node B                         Node C
   |-- WeakShare(w) ---------->|                                |
   |<------------------- Ack --|                                |
   |                           | admit, depth, check, pool      |
   |                           | next 200 ms tick:              |
   |                           |-- Inventory(WeakShareHashes) ->|
   |                           |<------------------------- Ack -|
   |                           |<-- GetData::WeakShare(w) ------|
   |                           |--- WeakShare(w) -------------->|
   |                           |                admit, check,   |
   |                           |                pool, announce  |
```

## 12. Share transactions

Share transactions ([03-share-format.md](03-share-format.md),
[05-validation.md](05-validation.md)) are pushed, not announced:

- A transaction the local pool accepts, from the node's API or a peer, is
  sent as `Transaction` to every share-chain peer except the one it came
  from (`lib/node/actor.rs:1353`, `on_relay_transaction`). Each peer answers
  `Ack` (`lib/node/p2p_message_handlers/mod.rs:343`,
  `handle_share_transaction`).
- The receiver offers it to its pool (`lib/shares/transaction_pool.rs:503`,
  `submit`). A transaction already in the pool is not relayed again, which
  ends the relay (`:512`). One the pool refuses is dropped without
  penalising the peer: it may only have lost a race.
- Pool bounds (reference policy): 1,000 transactions, 4 MiB, 50 KiB each,
  three hours (`transaction_pool.rs:47`, `:49`, `:51`, `:53`). Peers'
  transactions share one token bucket of 10 a second with bursts of 100,
  for all peers together (`:63`, `PEER_TRANSACTIONS_PER_SECOND`; `:65`,
  `PEER_TRANSACTION_BURST`; `:281`). Those that visitors of its dashboard
  send share another one of 1 a second with bursts of 20
  (`VISITOR_TRANSACTIONS_PER_SECOND`, `VISITOR_TRANSACTION_BURST`). A copy of a
  pool transaction and one that spends the same output take no token. The relay
  queue holds 256 (`:71`).
- `Inventory(TransactionHashes)` is acknowledged and ignored
  (`inventory.rs:55`). `GetData::Txid` is answered with `NotFound` of the
  same txid (`lib/node/p2p_message_handlers/mod.rs:112`;
  `receivers/getdata.rs:64`, `handle_getdata_txid`); a peer MUST NOT send it
  expecting a transaction.

Share transactions inside a share travel with the share body; sync does
not fetch them separately.

## 12a. Out-of-band payloads

Only between nodes on message version 3 ([02](02-wire-messages.md) section
6.16), and none of it touches a share or a coinbase: a port that stays at
message version 1 skips this section. It is how nodes pass on Bitcoin Cash
transactions that consensus allows and default relay refuses, so that every
node can put them in its own templates. The reasons are in
[out-of-band/design.md](../../out-of-band/design.md); the code is
`lib/out_of_band/notes.rs`, `lib/out_of_band/notes/book.rs` and, for section
12a.6, `book/private.rs` and `book/relay.rs` beside it. Values are the
reference node's policy unless a MUST says otherwise.

A payload is announced in one of two ways. A **note** is a claim signed with
a share key. An **envelope** is a commit transaction in the newest Bitcoin
Cash block that names the payload and burns a price for it
([why](../../out-of-band/design.md#2-envelope-anyone-always-paid)). The
commit's output 0 is an `OP_RETURN` script of 49 bytes, whose value is the
price:

| Bytes | Field |
|---|---|
| `6a` | `OP_RETURN` |
| `04 50313934` | the tag, `P194` |
| `20`, then 32 | the payload's id, in internal byte order |
| `04`, then 4 | the payload's size, little endian |
| `04`, then 4 | the expiry: the last height it may be mined at, little endian |

The expiry MUST be above the height of the commit's block and at most 1,000
above it. Commits in one block that name the same id and size are one, with the
highest price and the latest expiry among them. By default a node takes a commit
that burns 1,000 satoshis for each 1,000 bytes it names, rounded up, and of one
block's commits those that burn most, up to 8,000,000 bytes in all.

### 12a.1 What a node offers

A node MUST offer its peers only payloads that it holds and that passed its
own checks: the rules of its out-of-band service, its bar, and a block
proposal on its Bitcoin Cash node. So a payload that fails stops at the
first node, and a peer answers for what it announces. It MUST serve the
bytes of a payload it offers from the moment it announces it, and stops when
the payload is mined, loses a coin or expires. An envelope's payload is
offered until the next block only, unless a note announces it too.

| When | What is sent | To |
|---|---|---|
| The node takes a payload | `Notes` with its note, or `Inventory` with its id for an envelope's | Every peer that takes these messages, except those that announced it the same way |
| A peer's handshake gives message version 3 | `GetNotes`; and `Inventory` of the envelopes' payloads it holds, if any | That peer |
| The node first knows both the template and the last week's share work | `GetNotes` | Every such peer |
| A work count gives a key work whose note was dropped when it had none (does not move the 10-minute round) | `GetNotes` | The first peer that sent that note |
| Every 10 minutes | `GetNotes` | The peer asked longest ago |

`GetNotes` waits until the node can judge a note, so a syncing node asks for
none. The answer lists the 256 notes that claim the highest fees. A note
passes from node to node unchanged: it carries no hop count and names no
sender but its key.

### 12a.2 What a node takes

A note is dropped without an answer or a penalty unless it passes these
checks, the cheapest first:

1. Its purpose is a note.
2. Its expiry is the next block's height or later, and at most 1,000 blocks
   above the tip (`MAX_EXPIRY_AHEAD`).
3. Its size is at least 65 bytes, and no more than the node can hold and its
   next block has room for.
4. Its claimed fee reaches the node's bar for that size.
5. The payload was not refused before, for every way in or for this one, and
   is not held already.
6. Its key has allowance left (12a.4).
7. The peer has signature checks left: 512 at once, then 10 a second.
8. The signature is the key's. A bad one is the peer's fault (12a.5).

An id in `Inventory` is taken when a commit in the newest block names it and
burns the node's price. An id may come before the node has that block, so it
keeps up to 256 ids from each peer until the next block, and drops those
that block's commits do not name. So who sends an id before the commit is in a
block SHOULD send it again every few seconds until the node asks for the bytes.

One payload may be announced by the notes of up to five keys and by an
envelope. Each is judged by itself: one key's false claim does not keep out
the payload another key announced truly.

### 12a.3 Fetching

The node asks a peer that announced the payload for its bytes with
`GetPayload`, each time from the offset it has reached, one request after
another. It fetches on the connection it already has with that peer, over
TCP, Tor or I2P alike: a note names no address to fetch from.

A question takes none of the places below. When the first peer asked has not
answered after 3 s the next one is asked too, up to three at a time, and the
first that delivers a part sends the rest. Peers that left fewest requests
unanswered come first, then those this node dialed.

| Fetching | Value | Source in `lib/out_of_band/notes/book.rs` |
|---|---|---|
| Notes' payloads being fetched or waiting for their check | 4 | `MAX_NOTE_FETCHES` |
| Envelopes' payloads, the same | 16 | `MAX_ENVELOPE_FETCHES` |
| At one time from one peer | 1 for a note, 1 for an envelope | `fetch_next` |
| Time for one `GetPayload` | 15 s | `CHUNK_DEADLINE` |
| Time for a whole payload | 60 s, and 1 s for each 32 KiB | `FETCH_DEADLINE`, `FETCH_BYTES_PER_SECOND` |
| Notes waiting to be fetched | 256; past that the lowest claimed fee is dropped, first of the keys with more notes waiting than allowance left | `MAX_QUEUED_NOTES` |
| Peers asked at one time for one payload | 3, 3 s apart | `MAX_ASKED`, `ASK_NEXT` |
| Checks at one time | 1 | `check_next` |

Envelopes go first, by the amount burned, because their bytes are late after
the next block; then notes, by claimed fee. When a peer does not deliver,
the next one that announced the payload is asked. When none is left, the
payload waits 120 s for another peer to announce it.

### 12a.4 A key's work and its allowance

A note counts only if its key found shares. The work of a key is counted in
weak shares' worth over the 60,480 share heights that end 100 below the
confirmed tip, weak shares and uncles included, by the `miner_address` in
each header, whoever holds the payout right since (`ShareWork`,
`lib/out_of_band/work.rs`). A weak share counts 1, and so does a share or an
uncle whose `bits` equal its `asert_bits`. A heavier one counts its own work
divided by the weak work on its parent, rounded down, and at least 1. Nodes on
the same chain count the same.

A key may send any number of notes whose payloads are mined. It loses one of
an allowance of two for each weak share's worth when a note of its made the
node work for nothing: the payload lost a coin to another spend, broke one
of the node's rules, is larger than a block may be, missed its bar once
measured, or was never delivered.
Notes under way never outnumber what is left. A payload the
public mempool or a block had already costs one, unless it was mined after
its note came, which costs nothing. A false claim, one whose payload
is no valid transaction, has another size or pays less than claimed, pauses
the key for a week. Lost notes count for a week too.

A lost coin, a broken rule, an invalid transaction or a payload that is public
already may be this node's own lag, so the payload is checked once more after
the next block before its key pays.

A package is mined, or public, when its last transactions are: those that no
other of its transactions spends. One of which only another part is public
lost a coin.

The bytes may hash to the id and still be no payload: the txids of a package
joined, 32 bytes each, or transactions whose id names a child before its parent.
Then only the keys whose notes gave exactly that size made a false claim, and
the payload is still fetched for the others. Bytes that do not hash to the id,
such as a package's transactions joined in another order, say nothing of a key:
they are the fault of the peer that sent them (12a.5).

The count is each node's own, in memory, and never sent (`Ledger`,
`lib/out_of_band/ledger.rs`).

### 12a.5 A peer at fault

A peer is at fault when it sends a note with a bad signature, bytes that do
not hash to the payload's id, or another part of a payload than it was asked
for, or when it leaves three payloads in a row undelivered. The node then
ignores its `OutOfBand` messages for a day. It SHOULD NOT disconnect it for
this, and the reference node does not: they go on exchanging shares.

A payload is undelivered when no answer comes in time, or a `Payload` that gives
another size than the one announced. `NotFound` is nobody's fault: it costs
neither the peer nor the key, and the payload is dropped unless another peer
announced it too.

```text
Node A (took payload p)        Node B                         Node C
   |-- Notes(note of p) ------>|                                |
   |<------------------- Ack --|                                |
   |                           | bar, key, signature            |
   |<-- GetPayload(p, 0) ------|                                |
   |--- Payload(p, 0) -------->|                                |
   |<-- GetPayload(p, 262144) -|                                |
   |--- Payload(p, 262144) --->|                                |
   |                           | hash, rules, proposal, bar     |
   |                           |-- Notes(note of p) ----------->|
```

### 12a.6 Announcing for others

A node with a dedicated relayer key may announce another's payload with a note of
its own, so that the pool does not learn where the payload came from. A node
without a relayer key sends no offer and announces nothing for others. It tells its
peers with an `Offer` ([02](02-wire-messages.md) section 6.16) whether it does
that for miners (a **swap**), for anyone whose payload pays its price, or both.
What a payload pays is the sum of all its outputs to the script in the offer. A
node sends its offer when a peer's handshake gives message version 3. It MUST
NOT count an offer whose signature does not cover the peer id of the connection
it came on; that peer is at fault (12a.5).

The node that wants a payload announced, the **asker**:

1. Checks the payload with its own service, but does not hold it, puts it in
   no template and offers it to nobody.
2. Picks one peer whose offer fits, whose key has allowance left (12a.4) and
   is not its own relayer key.
3. Sends it `Swap` with the claim (purpose 1) signed by the miner's wallet
   or by its node's relayer key, or `Relay` with the unsigned claim when the
   payload pays the peer's price. From then on it MUST serve the bytes to that
   peer, and answer every other peer `NotFound`.
4. Counts the payload as announced once the peer's note came and the payload
   passed its own checks again, like any payload announced to it. It then
   offers it on like any other. One that only the asker's own bar or a payload
   it holds keeps out counts as announced too, since the pool has it.

The peer asked, the **relayer**, treats the request like a note (12a.2), with
the purpose and the source the request gives, and against the key that signed
the request (the key its message signature recovers). When the payload passes, it signs a note with its own key, with
the expiry of the request at most, and announces it to its peers, the asker
included. When that note expires it SHOULD NOT sign another, which would show
that it was asked for. Otherwise it answers `Declined`. A relayer MUST NOT send the request
or anything that names the asker to anyone.

```text
Node A (asker)                 Node B (relayer)               Node C
   |<-- Offer(swaps) ---------|                                |
   |-- Swap(claim of p) ----->|                                |
   |<------------------ Ack --|                                |
   |                          | bar, key, signature            |
   |<-- GetPayload(p, 0) -----|                                |
   |--- Payload(p, 0) ------->|                                |
   |                          | hash, rules, proposal, bar     |
   |<-- Notes(note of p) -----|-- Notes(note of p) ----------->|
```

| Announcing for others | Value | Source |
|---|---|---|
| What a relayer takes on in all | Half of what its key may lose in a week, less what it lost for others in that week and what is under way for them | `room_for_others`, `book/relay.rs` |
| Of that, for payment | Half | `room_for_others` |
| Under way for one asking key | What that key has left (12a.4) | `may_swap` |
| Paid payloads fetched or waiting for their check | 1, and 1 for each peer | `MAX_PAID_FETCHES`, `may_be_paid` |
| Wait after a paid payload was checked for nothing | 60 times as long as the check took | `PAID_REST` |
| Time a relayer has | 5 min, and 1 s for each 32 KiB | `RELAYER_DEADLINE`, `book/private.rs` |
| Relayers asked to announce one payload | 3 against a request, and 3 for payment | `MAX_TOLD` |
| Asked again when its note came but no peer delivered the payload | Once | `repeated`, `Errand` |
| Not asked again after it declined, or announced nothing in time | 1 h, 24 h | `DECLINED_SPAN`, `SILENT_SPAN` |
| Payloads an asker has out at one time | 100, and as many bytes together as its largest payload may have | `MAX_ERRANDS` |
| Expiry of a request | 995 blocks ahead, five more than a note of the relayer's own | `REQUEST_BLOCKS` |

What a swap costs falls on the key that signed the request, at this relayer
only: a false claim, a lost coin and the rest as for a note (12a.4). A lost
coin after the relayer announced the payload costs its own key one too, with
every node that took its note. A paid request has no key: a payload that does
not pay the price it was sent for, or is not as claimed, puts the peer at
fault (12a.5).

Among the peers that fit, the reference node takes one it asked before with
this payload, then one it dialed itself, then draws: the draw gives each key
odds by its work and stays the same for a week of chain height
(`next_relayer`, `book/private.rs`). So an asker's payloads go to one miner and
not to all in turn, and more keys for the same work change nothing.

## 13. Stratum: waiting for sync

With `[stratum] wait_for_chain_sync = true`, the default
(`p2poolv2_config/src/lib.rs:2269`, `default_wait_for_chain_sync`), the
stratum server does not open its ports until the node is current, checking
once a second (`lib/stratum/server.rs:381`, `wait_for_chain_sync`; `:386`,
`CHAIN_CURRENT_TIMEOUT`). It checks only at start: if the node later stops
being current, connected miners stay and new ones are still accepted.
With `false` the ports open at once. The first node of a new share chain
MUST run with `false` (its genesis is older than five minutes, so it never
becomes current without mining), and so must a node on regtest
([bch-quickstart.md](../../bch-quickstart.md)). The shipped
`config.sample.toml` sets `false`.

This is local policy, but a porter SHOULD keep it: a pool that serves
miners while not current builds shares on an old tip, which peers then
treat as stale or as uncles.

## 14. Timers and bounds

The bounds a peer enforces against others are in
[09-limits-and-anti-spam.md](09-limits-and-anti-spam.md), section 4.2. The
timers of this section:

| Timer | Value | Source | Kind |
|---|---|---|---|
| Current if confirmed tip is at most | 300 s old | `chain_store_handle.rs:58` | Policy |
| Sync retry while not current | 60 s | `actor.rs:1114` | Policy |
| Block request timeout | 10 s (equal to the libp2p request timeout, `REQUEST_TIMEOUT_SECS` in `lib/node/behaviour/mod.rs`) | `block_fetcher/mod.rs:34` | Policy |
| Parked block retry | 60 s, checked every 5 s | `block_fetcher/mod.rs:53` | Policy |
| Share that a check lacks, asked for again | 60 s after the last time, when a check or the payout window names it | `block_receiver/needed_shares.rs:39` | Policy |
| Weak share fetch timeout | 10 s | `weak_share_fetch.rs:47` | Policy |
| Weak share fill wait | 10 s | `weak_share_fill.rs:30` | Policy |
| Weak share announce interval | 200 ms | `actor.rs:488` | Policy |
| Prefill window | 400 ms | `share_block.rs:43` | Policy |
| Pending body age | 600 s | `block_receiver.rs:58` | Policy |
| Held weak share age | 480 s | `weak_pool.rs:97` | Policy |
| Stratum sync check | 1 s | `server.rs:386` | Policy |
| Out-of-band notes asked for | 10 min, one peer at a time | `ASK_EVERY`, `lib/out_of_band/notes/book.rs` | Policy |
| Out-of-band payload timeout | 15 s a request; 60 s and 1 s for each 32 KiB in all | `CHUNK_DEADLINE`, `FETCH_DEADLINE`, same file | Policy |
| Out-of-band messages of a peer at fault ignored | 24 h | `SHUN_SPAN`, same file | Policy |
| Relayer's time to announce a payload | 5 min, and 1 s for each 32 KiB | `RELAYER_DEADLINE`, `lib/out_of_band/notes/book/private.rs` | Policy |

What a compatible peer MUST do to interoperate:

- Answer every request with exactly one response (`Ack`, the data, or
  `NotFound` where one exists).
- Serve `GetShareHeaders` as in section 4.3: full pages of 600 until its
  confirmed top, `resume_after` honoured, no per-height cap.
- Keep asking while pages are full; accept any number of shares per
  height.
- Serve `GetData::Block`, `GetData::WeakShare` and `GetCarriedWeakShares`
  whole, as in sections 5.4, 11.3 and 9.
- Accept `ShareBlock`, `ShareWithWeakHashes` and `ShareWithoutPayouts`
  for any share, and complete a compact one by filling or rebuilding it,
  or by fetching it whole, never by marking it invalid.
- Relay a share received from a peer at most once, and not one that
  failed the arrival gate.
- List exactly `weak_count` distinct weak share hashes in a compact relay,
  prefilling only listed ones.
- Not relay a weak share that fails its checks.
- On message version 3, answer every `OutOfBand` request, and offer only
  payloads that it holds and that passed its own checks (section 12a).

## Open questions

### Settled

- A server MUST serve headers up to its confirmed tip, as the reference
  does (`lib/store/mod.rs:1010`). Serving candidate headers above it is not
  defined, and a server SHOULD NOT; a peer whose bodies lag its headers
  therefore serves fewer headers than it holds.
- A `ShareHeaders` page that fails a non-retryable check, or a fetched body
  that fails the arrival gate: a port MAY disconnect the peer. The
  reference does not, because responses bypass the per-peer service.
  Validity is unaffected.
- A client MUST NOT send a `resume_after` it received from one server to
  another: the within-height order is each server's own. The reference
  client never does.
- A port MUST NOT send `GetData::Txid` or a `NotFound` as a request. It MAY
  answer either with `NotFound`. The reference node answers `GetData::Txid`
  with `NotFound` of that txid and a `NotFound` with `Ack`, so the sender's
  stream closes at once instead of at its request timeout
  ([02-wire-messages.md](02-wire-messages.md), section 7).

### Still open

- A `WeakShare` push carries no Bitcoin Cash headers, and no message asks a
  peer, or a node its BCHN, for a header by hash. A node that never had the
  block a relayed weak share builds on cannot pool that weak share; it
  learns the block only from a share message that carries the weak share
  (section 7.3). Carrying headers on `WeakShare` would be a wire change.
