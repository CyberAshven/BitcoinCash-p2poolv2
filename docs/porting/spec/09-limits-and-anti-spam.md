# 09 Limits and anti-spam

> Native peer only: section 09 of 09.
> Previous: [08 Sync and relay](08-sync-and-relay.md).
> Running a node beside your pool? You do not need this page:
> [Find your page](../README.md#find-your-page).

Scope: how a pool that joins the share chain keeps miners and peers from
flooding it, which limits a compatible peer MUST enforce, and which ones the
reference implementation adds as local policy. This is the section a public
pool operator asks about first: "what stops many miners sending many
low-difficulty shares?"

Source of truth: commit `9f4db6f8` (branch `alpha`). All paths are relative
to the repository root; `lib/` stands for `p2poolv2_lib/src/`.

## 1. Two kinds of share

A pool that joins the share chain handles two different things that are
both called shares. Keeping them apart is what keeps spam local.

| | Stratum share (pseudo-share) | Share chain share |
|---|---|---|
| Target | The miner's session difficulty, set by your vardiff | The network-wide share target (section 04), or the weak target for weak shares |
| Rate | Whatever your vardiff aims for, per miner | About one share every 10 seconds for the whole share chain, set by ASERT |
| Leaves your server | Never | Yes: stored, relayed to every peer, included in the chain |
| Used for | Hashrate display, vardiff, your local statistics and banning | PPLNS payouts in every coinbase on the network |

A submission is sorted into the highest tier its hash meets
(`lib/stratum/message_handlers/submit.rs`, `handle_submit`,
`emit_share_chain_share` and `emit_weak_share`):

1. Meets the Bitcoin Cash block target: the block is submitted to the
   Bitcoin Cash node, and the submission is also a share.
2. Meets the share target: becomes a share block, is stored and relayed.
3. Misses the share target but meets the weak target (only on jobs at the
   minimum share difficulty): becomes a weak share and is relayed.
4. Meets only the session difficulty: counted locally. It MUST NOT be
   relayed and it earns nothing on the share chain.

The diagram in
[small-miners-design.md](../../sharechain/small-miners-design.md) shows the
same tiers.

A peer MUST NOT relay anything that does not meet a share or weak target.
Stratum shares therefore cannot spam the network, however many miners send
them.

## 2. Why spamming low-difficulty shares does not pay

PPLNS credits each share with its exact work, `2^256 / (T + 1)` for target
`T` (section 07; `lib/accounting/payout/sharechain_pplns/pplns_window.rs`,
`WeightUnit::ExactWork`). Two shares at difficulty 5 weigh as much as one at
difficulty 10, to within the rounding of that division. A miner earns in proportion to hashes, not to
submissions, so splitting work into more, easier shares gains nothing.

The share target also has a floor: it is never easier than
`MINI_ANCHOR_TARGET = 0x1c384bd7`, difficulty about 4.55
(`lib/shares/bch_genesis.rs`). Every share on the chain costs at least that
much proof of work, and every weak share costs at least the weak target's
(section 04).

## 3. Your stratum server: local policy

None of this is consensus. A peer sees only shares that meet a share
target, so each pool MAY run its own stratum policy. Use your pool
software's existing vardiff, banning and connection limits; the reference
values below are what the P2Poolv2 node uses, for comparison.

| Control | Reference behaviour | Source |
|---|---|---|
| Vardiff target | About 0.3 submissions per second per session (one per 3.3 s); no change while the rate ratio stays between 0.15 and 0.4 | `lib/stratum/difficulty_adjuster/mod.rs` (`TARGET_DRR`) |
| Retarget | After 72 submissions or 240 s, and at least 30 s after the first | same file |
| Bounds | At least `minimum_difficulty` and at least 1, at most `maximum_difficulty` (default 2^32) and at most the session ceiling | `apply_difficulty_constraints` in the same file |
| Session ceiling | On a job heavier than the minimum: the job's share difficulty. On a job at the minimum (`bits == asert_bits`), and on a channel that keeps a declared job: the weak target's difficulty, or the difficulty at which the miner submits 32 hashes a second if that is higher, at most the share difficulty. The share difficulty for a miner the node does not know yet: up to 30 s after the session's first accepted share, or up to 120 s after it opened when none was accepted by then. The share and weak difficulties are rounded down, the one for 32 hashes a second up; at least 1. An operator's `minimum_difficulty` above the ceiling is ignored: it is stratum policy, and the chain's own easiest target is `0x1c384bd7` (section 04) | `session_ceiling_difficulty`, `lib/stratum/work/prepared_notify.rs`; `Session::settled_hashrate`, `lib/stratum/session.rs` |
| Target of a submission | The one its job was given out at. A hash that misses it and meets the easier one the channel has now is accepted, and the job has that target and its difficulty from then on: `SetTarget` is for later jobs, but some clients go by it at once and hand in every hash that meets it | `Channel::credit`, `lib/stratum/sv2/mining.rs` |
| Duplicates | Rejected per job, by block hash. Only a hash that meets the channel target, or the network, share or weak target, is remembered, and only while the channel remembers its job; one below them all is answered `difficulty-too-low` every time | `MiningChannels::submit`, `lib/stratum/sv2/mining.rs`; `JobTracker::add_share`, `lib/stratum/work/tracker/mod.rs` |
| Connections | `max_connections`, default 90% of the file descriptor limit, shared by every Stratum V2 connection | `lib/stratum/server.rs` |
| Stratum V2 | At most 32 channels per connection, 32 jobs per channel, 10 s Noise handshake | `lib/stratum/sv2/mining.rs`, `lib/stratum/sv2/noise.rs` |
| Stratum V2 idle connections | Closed after 900 s without work, counted from connecting and then from the last work message: a share submission, a custom job, a Job Declaration message, or a message of the `0x5052` or `0x4C54` extension. Setting up, the extensions negotiation and opening, updating or closing channels are not work | `IDLE_TIMEOUT` and `is_work`, `lib/stratum/sv2/server.rs` |
| Stratum V2 clients that do not read | Closed when a message that the node sends is not taken within 30 s; the messages that came in the same read as the one being answered are still handled | `WRITE_TIMEOUT` and `answer_in_turn`, `lib/stratum/sv2/server.rs` |
| Submit rate limit, miner bans | None | Not implemented |

The reference node takes miners over Stratum V2 only. Its Stratum V1 code
(8 KiB line limit, `lib/stratum/server/sv1.rs`; 900 s from connecting to the
first share, authorized or not, and between shares,
`lib/stratum/session_timeout.rs`) is built only with the
`stratum-v1` feature, for tests, and no release enables it. Another
implementation that serves Stratum V1 to its own miners sets its own limits
there.

Operator note: while the share chain is small and sits at its floor, a
large miner's session difficulty is held near the share difficulty (about
4.55) or lower, so it submits very often. That load stays on your stratum
server and your vardiff; only a hash that meets a chain target reaches peers.
The reference node answers such a submission in 12 to 15 microseconds of
processor time, however many miners the block pays
([requirements.md](../../requirements.md), "Memory and CPU"). To stay that
cheap:

- Look a submitted hash up in constant time, remember only hashes that can
  earn a credit, and drop a job with its hashes when its channel does.
- Keep the merkle root a standard channel was given with its job, and check
  its submissions against that. Hashing a coinbase that pays thousands of
  miners costs more than the rest of the check.
- Build the coinbase transaction only for a hash that meets a chain target.

A pool MUST NOT raise a miner's session difficulty above the share chain's
target for that miner's jobs: the weak target's difficulty on a job at the
minimum (`bits == asert_bits`), else the job's share difficulty. A miner
submits only hashes at or above its session difficulty, so the shares and
weak shares between the two are never submitted and the miner loses their
credit. Full shares do not make up for it: one from a job at the minimum is
credited at the weak work too (section 07), so a miner held at four times
the weak difficulty is paid a quarter of its work. Tier sorting (section 1)
then forwards every submission that meets a chain target; the rest are
stratum shares only.

On a job at the minimum a pool MAY go above the weak difficulty, up to the
share difficulty, in the two cases where the reference node does, because a
large device at the weak difficulty submits thousands of hashes a second:

- The pool does not know the miner's hashrate yet. A declared rate does not
  settle it: a proxy may declare the same one for every device. The reference
  node measures each payout address over ten minutes, and takes a miner that
  has handed in nothing two minutes after it connected for a slow one.
- The miner would submit more than 32 hashes a second. The weak target steers
  at up to 320 weak shares every 10 seconds (`WEAK_FILL_MAX`, section 04),
  the same 32 a second for the whole chain, so the case ends when the weak
  target has followed the miner's hashrate.

## 4. Peer limits: what a compatible peer MUST enforce

These protect the share chain network and every peer on it. A peer that
skips them can be flooded by others; a peer that sends past them is
disconnected by reference nodes.

### 4.1 Before buffering or relaying a received share

A received share MUST pass these checks before it is buffered, stored or
relayed (`lib/node/p2p_message_handlers/receivers/share_blocks.rs`,
`handle_share_block`; `lib/shares/validation/mod.rs`,
`validate_header_on_arrival`). Section 05 has the complete ordered list.

1. Not already stored.
2. Timestamp at most 120 s in the future.
3. Payout address, payout cuts and scripts valid; at most 3 uncles.
4. Declared target no easier than the floor.
5. The proof of work (the embedded Bitcoin Cash header hash) meets the
   declared target.
6. The coinbase proof binds the header to that proof of work (section 06).
7. Size limits: share transactions (share coinbase included) at most
   200 KiB, Bitcoin Cash coinbase at most 1,000,000 bytes, at most 640 weak
   shares and 960 KiB of them. The 3,072-byte limit of a token share's
   coinbase (section 06) is NOT an arrival check: it is chain-context rule
   C6 of [05](05-validation.md), which runs only inside the full-validation
   zone, marks the share Invalid and disconnects nobody. A port that
   enforces it on arrival disconnects honest peers and refuses bodies that
   reference nodes store below that zone.
8. The body matches the header; no coinbase after transaction index 0.

This is a summary; [05](05-validation.md) has the complete ordered list,
including the carried Bitcoin Cash header check that runs first. A share
pushed to us as a request that fails any of these is an error from the
sending peer, which is disconnected (`run_peer_service`,
`lib/service/mod.rs`). A share that fails them after we fetched it with
`GetData` is only logged and dropped (`lib/node/response_worker.rs`), and
asked of another peer. A copy that fails them never ends a fetch
([08](08-sync-and-relay.md), section 5.3). A
share more than 120 s in the future is not invalid: it is dropped and its
sender kept, unless it also fails checks 3 to 6, which disconnect as above
(`drop_share_ahead_of_clock`, `lib/node/p2p_message_handlers/receivers/share_blocks.rs`).
A share that names an unknown parent or uncle is dropped, not buffered
without bound, unless this node asked for it because a stored share needs
it; it then waits in the same bounded buffer (section 08).

A share is relayed once, when its body is first stored, its parent is not
invalid and the local chain is current. Relay happens before full
validation, as with BIP152 compact blocks; full validation follows and
marks the share invalid without relaying anything further.

### 4.2 Message and buffer bounds

| Limit | Value | Source |
|---|---|---|
| Message size | 2,144 KiB, checked from the length header before allocating | `lib/node/messages.rs`, `MAX_P2P_MESSAGE_SIZE` |
| Headers per batch | 600 plus one height | section 02 |
| Uncles per share | 3 | section 03 |
| Carried Bitcoin Cash headers | 1 to 128 per message that carries them; a sender carries nothing for a share whose path exceeds 100 headers, adds a weak share's path only in the room the shares' own leave, and keeps a share's message within the message size (08) | `lib/shares/bch_carried_headers.rs`, `MAX_CARRIED_BCH_HEADERS`, `MAX_PATH_HEADERS`; section 02 |
| Pending shares waiting for a parent | 1,024 shares or 32 MiB, each for at most 600 s, oldest evicted first | `lib/node/p2p_message_handlers/receivers/block_receiver.rs` |
| Shares asked for by hash because a stored share needs them | At most 640 parents of weak shares when a share is stored; besides, each hash at most once every 60 s and 1,024 hashes in that time (08, section 8) | `lib/node/p2p_message_handlers/receivers/block_receiver/needed_shares.rs` |
| Weak share fetches | 16 per peer, 512 in flight in total, 10 s timeout | `lib/node/weak_share_fetch.rs` |
| Weak share fills | 64 in progress, 8 per peer, 10 s timeout | `lib/node/weak_share_fill.rs` |
| Weak share relay rate | 192 per second per peer, bursts of 1,280 | `lib/shares/weak_pool.rs` |
| Share transactions | Pool of 1,000 transactions or 4 MiB; each at most 50 KiB; 10 per second from all peers together, bursts of 100 (one shared bucket, `PEER_TRANSACTIONS_PER_SECOND`); 1 per second from all visitors of the node's dashboard together, bursts of 20 (`VISITOR_TRANSACTIONS_PER_SECOND`); at most 64 KiB selected into one local share (`MAX_SHARE_TRANSACTION_BYTES`, local policy) | `lib/shares/transaction_pool.rs` |
| Out-of-band notes (message version 3) | 256 notes or ids a message; 512 signature checks per peer at once, then 10 a second; 256 notes waiting, 4 notes', 16 envelopes' and 1 paid relayer's payloads under way, 1 of each per peer; per share key, notes lost in a week up to two for each weak share's worth of work, half of them at most for others (08, section 12a) | `lib/out_of_band/notes/book.rs`, `lib/out_of_band/ledger.rs` |
| Block fetches | 16 in flight per peer, 10 s timeout; at most 1,000 blocks every peer failed, each asked of every peer again once a minute (08, section 5.3) | `lib/node/request_response_handler/block_fetcher/mod.rs` |

A peer MUST bound every queue and buffer it keeps per peer and in total.
The exact values above are the reference node's; a compatible peer MAY use
smaller ones, but it then drops traffic that reference nodes accept.

### 4.3 Rate limits and disconnects

- Every inbound request from a peer passes a per-peer rate limiter,
  `max_requests_per_second` (sample value 100), with a queue of
  `max(rate, 16)` requests. A peer whose request waits more than 2 s for
  the limiter, or finds the queue full, is disconnected
  (`lib/service/mod.rs`, `READY_TIMEOUT`, `MIN_PEER_CHANNEL_CAPACITY`).
- A request that fails (for example a share failing section 4.1) closes
  the connection to that peer.
- A peer that relays an invalid weak share, or a share whose weak share
  list is malformed (wrong count, a duplicate, a prefilled weak share that
  is unlisted or sent twice), is disconnected. A list that cannot be filled
  in time or does not match the header's weak root is not a disconnect: the
  whole share is fetched instead ([08](08-sync-and-relay.md)).
- Shares that fail later checks (needing the parent or full validation)
  are dropped or marked invalid without disconnecting, since an honest
  peer can relay a share before validating it.
- A peer at fault about out-of-band payloads (a note, request or offer with a bad signature,
  bytes that are not the payload it announced, three payloads in a row
  undelivered) stays connected. Its out-of-band messages are ignored for a
  day ([08](08-sync-and-relay.md) section 12a.5).
- Connections: 10 pending incoming and 10 pending outgoing, 128
  established incoming, 50 established outgoing, 2 per peer (sample
  configuration, `config.sample.toml`). Idle connections close after
  600 s (`lib/node/mod.rs`, `IDLE_CONNECTION_TIMEOUT_SECS`); three reported
  ping failures close a connection (`lib/node/connection_tracker.rs`,
  `PING_FAILURE_THRESHOLD`).
- Outgoing peers are spread over different IPv4 /16 and IPv6 /32 ranges.

## 5. Known gaps in the reference implementation

These are worth knowing before relying on the reference node's behaviour,
and worth doing better in a new implementation:

- There is no peer score and no automatic ban. The only ban is the manual
  `[network] blocked_ips` list and its runtime API
  (`lib/node/connection_tracker.rs`).
- The configuration declares `max_workbase_per_second`,
  `max_userworkbase_per_second`, `max_miningshare_per_second`,
  `max_inventory_per_second` and `max_transaction_per_second`
  (`p2poolv2_config/src/lib.rs`), but only `max_requests_per_second` is
  enforced; the other five are read only by tests and simulations.
  [known-attacks.md](../../known-attacks.md) describes them as per-peer
  caps, which overstates what the code does.
- The stratum server has no per-address or per-miner submission limit and
  never bans a miner. `StratumErrorCode` mentions disconnecting misbehaving
  miners (`lib/stratum/error.rs`), but no code does it.

## Open questions

### Still open

- The load of the weak share worker when every miner of a large public pool
  finds weak shares at once, as on a new share chain, is not measured
  ([requirements.md](../../requirements.md), "Memory and CPU", lists what is).
  One check costs 0.08 ms with 1,000 miners in the window and 1.0 ms with
  10,000, and the reference node makes it once for each weak share, not again
  in the share that carries it
  ([network-sim.md](../../simulation/network-sim.md), "What a node pays to
  check a share").
