# SV2 extension 0x4C54: BCH large templates

Extension `0x4C54` ("LT") lets a Bitcoin Cash block of any size the block
size limit allows, and a coinbase of any size the chain allows, travel over
Stratum V2: on Job Declaration, on a Mining connection that sets its own
jobs, and from a Template Provider. It changes no share-chain rule and no
standard SV2 message. The pool side is `stratum::sv2::large_templates` and
the Template Distribution client is `stratum::sv2::template_distribution`.

The extension is specified by
[CHIP-2026-12 Stratum V2 for Bitcoin Cash](https://github.com/CyberAshven/CHIP-BitcoinCash-StratumV2)
(version 0.0.1), section "Large Templates and Large Coinbases (0x4C54)".
P2Poolv2 is its reference for the Job Declaration Server, Template
Distribution client and Mining server roles. Other pool software MUST
implement it in those roles
([The BCH P2Pool Stratum V2 extensions are mandatory](../porting/bch-sv2-extensions.md)).

## Serving Bitcoin Cash

A P2Pool node on Bitcoin Cash serves a connection only once it negotiated
`0x4C54` (CHIP-2026-12 Serving Bitcoin Cash):

- A Job Declaration connection, in either mode, and a Mining connection
  that selects its own work (`REQUIRES_WORK_SELECTION`) must ask for
  `0x4C54` in `RequestExtensions` right after `SetupConnection.Success`.
  One that asks without it gets `RequestExtensions.Error` with
  `required_extensions = [0x4C54]` and is closed after the answer. One that
  sends `AllocateMiningJobToken` or `SetCustomMiningJob` before any
  `RequestExtensions` gets the same error, with request id 0, and is
  closed. The refusal is final for that connection; the client reconnects
  and asks.
- As a Template Distribution client the node asks every provider for
  `0x4C54`. A provider that answers without it, refuses it, or does not
  answer within the wait fails the connection with an error that names
  `0x4C54`, and the node reconnects with its usual backoff. It never goes
  on in standard Template Distribution by its own choice.
- Each refusal logs a warning. For a client it names the address, the
  role (Full-Template or Coinbase-Only Job Declaration, or work-selection
  Mining) and what the client sent: extensions without `0x4C54`, no
  extension, or a message before `RequestExtensions`. For a provider it
  names the address and its answer. There is no setting to serve or take
  templates without `0x4C54` (CHIP-2026-12 Backward Compatibility, rule 4).
  A config that still sets `sv2_backward_compatible` loads, and the node
  warns at start that the key is ignored.
- A frame of `0x4C54` (wire `0x4C54` or `0xCC54`), `0x5052` or `0x4D4D` on
  a connection that was not granted that extension closes the connection
  (Handshake Rules, rule 5).

## Why

Standard Stratum V2 was sized for Bitcoin:

- `DeclareMiningJob.wtxid_list` is a `SEQ0_64K`: at most 65,535
  transactions.
- `ProvideMissingTransactions.unknown_tx_position_list` is
  `SEQ0_64K[U16]`: no position above 65,535 can be named.
- Every SV2 message has a `U24` length, so one
  `ProvideMissingTransactions.Success` or `RequestTransactionData.Success`
  carries at most `2^24 - 1` bytes.

A Bitcoin Cash block may be 32 MB, the floor of its adaptive block size
limit (ABLA), and larger as ABLA raises it. With typical BCH transactions
65,535 of them come to about 20 MB, and one reply tops out at about
16 MiB: both below the 32 MB floor. ASICs are not affected; they only hash
the 80-byte header.

## Job Declaration

### Negotiation

- The client asks for `0x4C54` with `RequestExtensions` (`0x0001`) right
  after `SetupConnection.Success`, together with `0x5052`
  ([requested payout outputs](sv2-payout-extension.md)) when it wants both.
- A P2Pool node grants it in both modes (Job Declaration Mode Granting
  Rules). On Full-Template (`DECLARE_TX_DATA` set) it enables `0x01`,
  `0x02`, `0x05` and `0x0A`, and multi-chunk `0x5052` `0x07` replies. On
  Coinbase-Only it enables only `0x0A` and multi-chunk `0x5052` `0x07`
  replies: a P2Pool coinbase pays its miners directly and can pass the
  65,535 bytes a core coinbase field carries. `0x01`, `0x02` or `0x05` on a
  Coinbase-Only connection closes it.
- The node answers `RequestExtensions.Success` with the extensions it
  grants, and `RequestExtensions.Error` only when it grants none of them,
  as `0x0001` requires.
- The extension's Job Declaration messages have the channel bit clear,
  little-endian fields, and `extension_type` `0x4C54` in the frame header.
  One with the channel bit set closes the connection.

### Messages

**`0x01` `DeclareMiningJob.Transactions`** (client to node)

```
request_id U32 | txid_list SEQ0_64K[U256]
```

- Zero or more pages, each sent **before** the `DeclareMiningJob` with the
  same `request_id`, each with at most 65,535 ids.
- The declared list is every page in the order sent, then
  `DeclareMiningJob.wtxid_list`; the core `DeclareMiningJob` ends it. A
  template of at most 65,535 transactions sends no page, so its declaration
  is byte for byte standard.
- On Bitcoin Cash the ids are txids in the template's CTOR order, as in the
  core message.

**`0x02` `ProvideMissingTransactions.Positions`** (node to client)

```
request_id U32 | unknown_tx_position_list SEQ0_64K[U32]
```

The core `ProvideMissingTransactions` with `U32` positions, which index the
whole declared list, pages first, from 0, without the coinbase. The client
answers with the core `ProvideMissingTransactions.Success`.

**`0x05` `DeclareMiningJob.CoinbaseSuffix`** (client to node, Full-Template)

```
request_id U32 | coinbase_tx_suffix_chunk B0_16M
```

Chunks of the declared coinbase suffix, before the `DeclareMiningJob` with
the same `request_id`. The node rebuilds `coinbase_tx_suffix` from the
chunks followed by `DeclareMiningJob.coinbase_tx_suffix`.

**`0x0A` `AllocateMiningJobToken.CoinbaseOutputs`** (node to client, either mode)

```
request_id U32 | coinbase_tx_outputs_chunk B0_16M
```

Chunks of the coinbase outputs, before the `AllocateMiningJobToken.Success`
with the same `request_id`. The client rebuilds `coinbase_tx_outputs` from
the chunks followed by the Success's field. Outputs of at most 65,535 bytes
send no chunk.

### Chunking rules

The pages and chunks of `0x4C54`, and `0x5052` `0x07`
([requested payout outputs](sv2-payout-extension.md)), follow CHIP-2026-12
Chunking Rules (`large_templates::split_chunks`, `ChunkSequences`):

- A field of at most 65,535 bytes (65,535 txids for `0x01`) sends no chunk,
  so the exchange is byte for byte core Stratum V2. A longer one sends
  chunks as large as one frame takes until at most 65,535 bytes are left,
  and those go in the core message, which may carry none. Every chunk but
  the last is at least 65,535 bytes, and every `0x01` page but the last
  holds exactly 65,535 txids.
- A page or chunk must hold something: an empty one closes the connection.
- A sequence may have at most `max(16, ceil(floor(size_limit / min_tx_size)
  / 65535) + 1)` pages for `0x01`, or `max(16, ceil(max_coinbase_size /
  65535) + 1)` chunks for a coinbase field. Past it the connection closes.
- The rebuilt size is checked against `max_coinbase_size` before anything
  is read, and past it the connection closes.
- A chunk for a key whose ending message already came (the last 64 keys of
  each sequence kind) closes the connection.
- Open sequences per connection: eight request ids for `0x01` and `0x05`
  together, eight for `0x06`, and a new key past them closes the
  connection.

### Rules

1. **Partial replies.** When the requested transactions do not all fit one
   frame, the client's `ProvideMissingTransactions.Success` carries the
   longest prefix of the requested list that fits, and the node asks for
   the rest with another request. BCH caps a transaction at 1,000,000
   bytes (BCHN `consensus.h` `MAX_TX_SIZE`), so every reply holds at least
   one transaction and the exchange always moves on. Without the
   extension, a reply must hold the whole request.
2. **One request at a time.** The node has at most one outstanding
   missing-transactions request per declaration, so each Success answers
   the latest request.
3. **Either request form.** The core `U16` request stays valid while every
   position fits a `U16`; past that the node uses `0x02`. Batches hold at
   most 65,535 positions.
4. **Bounds on the node.** A declaration lists at most `size_limit / 65`
   transactions. 65 bytes is BCH's smallest transaction since Upgrade 9
   (BCHN `MIN_TX_SIZE_UPGRADE9`), and `size_limit` is the block size limit
   of the template the token was allocated against (BCHN's `sizelimit`,
   ABLA's limit). Pages past that bound, or for a `request_id` that already
   has its `DeclareMiningJob`, close the connection.
5. **Bounds on the client.** The client keeps the template's transactions
   for its replies, bounded by the template's own size limit.

### How a P2Pool node answers

- `Sv2Connection::grant_large_templates` grants the extension to a Job
  Declaration connection in either mode, or a Mining connection, on a
  Bitcoin Cash node, next to `0x5052` in one `RequestExtensions.Success`.
- It buffers pages and suffix chunks by `request_id`, for at most eight
  request ids per connection, bounded by `size_limit / 65` ids at the
  published template's size limit and by its `max_coinbase_size`.
  `DeclareMiningJob` takes them, whatever its answer, and the rebuilt
  coinbase is checked against the token's template before it is read.
- `AllocateMiningJobToken.Success` carries the job's payout outputs. Past
  65,535 bytes they go first in `0x0A` chunks; a connection without
  `0x4C54` gets an error instead.
- The node holds no transactions of its own, so it asks for all of them in
  order, a batch of at most 65,535 at a time: the core request while the
  batch's positions fit a `U16`, `0x02` past that. Each transaction must
  match its declared id. The complete list is sorted into CTOR and the
  token is ready, as for a standard declaration.
- A declaration's revealed transactions may not pass its own template's
  size limit. Declared transaction memory for all connections is bounded
  by two blocks at the published template's size limit, and at least
  64 MiB, so it follows ABLA
  ([Full-Template](../bch-job-declaration.md#full-template)).

Without the extension a Bitcoin Cash node serves no Job Declaration
connection. A client that cannot declare a template within the standard
limits logs why and mines that template solo; it never sends a malformed
message.

## Mining

A Mining connection negotiates `0x4C54` like a Job Declaration one; one
that selects its own work must. The two messages have the channel bit set,
so their wire `extension_type` is `0xCC54`:

```
0x06 SetCustomMiningJob.CoinbaseOutputs   (client to node): channel_id U32 | request_id U32 | coinbase_tx_outputs_chunk B0_16M
0x07 NewExtendedMiningJob.CoinbaseSuffix  (node to client): channel_id U32 | job_id U32     | coinbase_tx_suffix_chunk B0_16M
```

- `0x06` chunks come before the `SetCustomMiningJob` with the same channel
  and request id; the outputs are the chunks followed by
  `SetCustomMiningJob.coinbase_tx_outputs`, the `CompactSize` count first.
  The node checks their size against what the declared template's
  `max_coinbase_size` leaves for outputs before it reads them. A `0x06` for
  a standard channel, without the channel bit, or on a connection that does
  not select its own work closes the connection. The job's whole coinbase
  is then checked against `max_coinbase_size` (`coinbase-too-large`) and
  its `ntime` against the Faster Blocks future limit.
- `0x07` chunks go to an extended channel before the `NewExtendedMiningJob`
  with the same channel and job id, when the coinbase suffix is more than
  65,535 bytes. A standard channel never gets them; its `NewMiningJob`
  carries only the merkle root. Without `0x4C54`, which a Mining
  connection that does not select its own work need not ask for, an
  extended channel whose coinbase suffix passes 65,535 bytes is closed with
  `coinbase-too-large`, as before.
- The coinbase prefix stays in its core `B0_64K` field: there is no chunk
  message for it, and a P2Pool prefix is far shorter.

## Template Distribution

Standard Template Distribution has the same limits: one
`RequestTransactionData.Success` lists at most 65,535 transactions in one
`U24` frame. With the extension a Template Provider pushes every
template's transactions in pages, and a template that shares transactions
with the last one pushed comes as a delta. Only the block size limit then
bounds a template, each transaction travels once per connection, and the
client never has to ask.

### Negotiation

- After `SetupConnection.Success` for protocol 2 (Template Distribution)
  and before `CoinbaseOutputConstraints`, the client sends
  `RequestExtensions` (`0x0001`, `0x00`:
  `request_id U16 | requested_extensions SEQ0_64K[U16]`) listing `0x4C54`.
  A P2Pool node uses request id 1.
- The provider answers `RequestExtensions.Success` (`0x01`:
  `request_id U16 | supported_extensions SEQ0_64K[U16]`) listing `0x4C54`
  when it implements it, or `RequestExtensions.Error` (`0x02`:
  `request_id U16 | unsupported_extensions SEQ0_64K[U16] |
  required_extensions SEQ0_64K[U16]`).
- A provider may ignore `RequestExtensions`. The client waits a bounded
  time. A P2Pool node then fails the connection with an error that names
  `0x4C54`, and logs a warning with the provider's address and its answer.
- Without the extension a template too large for
  `RequestTransactionData.Success` is still announced, and a request for
  its transactions gets `RequestTransactionData.Error` `template-too-large`
  (Knuth #804).

### Messages

Extension type `0x4C54`, channel bit clear:

```
0x03 RequestTransactionData.Transactions (provider to client): template_id U64 | transaction_list SEQ0_64K[B0_16M]
0x04 RequestTransactionData.Kept         (provider to client): template_id U64 | base_template_id U64 | kept B0_16M
0x08 SubmitSolution.CoinbaseTx           (client to provider): template_id U64 | coinbase_tx_chunk B0_16M
0x09 TemplateLimits                      (provider to client): template_id U64 | block_size_limit U64 | max_tx_size U64 | max_coinbase_size U64 | min_tx_size U32
```

- `0x03` is one page of a template's transactions, in order: at most
  65,535 that fit one frame. A BCH transaction is at most 1,000,000 bytes,
  so every page holds at least one, and an empty page closes the
  connection.
- `0x04` is a bitmap over the base template's transactions, in block order
  without the coinbase. Bit `i` is `(kept[i / 8] >> (i % 8)) & 1`, least
  significant first, and is 1 when the base's `i`-th transaction is also in
  this template. It is exactly `ceil(base_count / 8)` bytes, and the unused
  high bits of its last byte are 0.
- `0x08` chunks carry a winning coinbase of more than 65,535 bytes before
  the core `SubmitSolution` with the same template id, which carries the
  rest. The whole coinbase is bounded by the template's
  `max_coinbase_size`.
- `0x09` is a fixed 36-byte payload with the template's consensus bounds.
  A provider that granted `0x4C54` sends it for every template, after
  `NewTemplate` (and its `SetNewPrevHash` when sent together) and before any
  `0x03` or `0x04` for it.

### Push

Only on a connection that negotiated `0x4C54`. A template's transactions
follow its `NewTemplate`, and the `SetNewPrevHash` that activates it when
one comes with it, and arrive before the next `NewTemplate`:

- **Full:** zero or more `0x03` pages, then the core
  `RequestTransactionData.Success` (`excess_data` empty, `transaction_list`
  the remaining transactions, possibly none). The list is every page in
  order, then the Success's list. The first template on a connection, and
  the one after a push the provider gave up, come in full.
- **Delta:** a `0x04` `Kept` against the base, then zero or more `0x03`
  pages of added transactions, then the core Success with the rest of
  them. The list is the base's kept transactions and the added ones,
  sorted by txid ascending (CTOR).
- **Base:** the last template whose transactions the provider pushed on
  this connection, full or delta. Both sides track it, and a delta names no
  other.
- **Integrity:** the client computes the coinbase merkle path (position 0)
  of a placeholder coinbase followed by the list, and checks it equals
  `NewTemplate.merkle_path`. A mismatch means the list is wrong: the client
  drops it, logs it and reconnects.
- **Backpressure:** the provider never makes other clients or the template
  flow wait on one slow client. It makes pages as the connection's bounded
  output queue drains. When a push cannot keep up before the next template
  is ready, the provider gives it up and pushes the next template in full.
  The client sees a `NewTemplate` before the previous template's Success,
  drops that partial list, and expects a full push next.
- A client that negotiated the extension may still send the core
  `RequestTransactionData`. The provider answers with the full list as
  `0x03` pages and the core Success, or the usual error codes, without
  changing the base. `SubmitSolution` is unchanged.

### How a P2Pool node takes it

- `template_distribution::negotiate_large_templates` asks after
  `SetupConnection.Success` and sends nothing else until the answer. It
  waits twice the time `SetupConnection` took to be answered, at least
  250 ms and at most the 10-second setup timeout, and keeps messages that
  arrive meanwhile. A Success that lists `0x4C54` puts the connection in
  push mode. An Error, a Success without it, or no answer leaves it
  standard; a late answer is ignored with one warning.
- A provider that does not answer in time (bchn-sv2-bridge ignores the
  request, which the specification allows) is remembered by address while
  the node runs, and later connections to it skip `RequestExtensions`. A
  provider that answered is asked again on every connection. A provider
  that closes the connection on the request is an ordinary provider error,
  and the node reconnects with its usual backoff.
- In push mode the node sends no `RequestTransactionData` and keeps two
  lists: the base and the template being received, both of shared
  references, so a delta's kept transactions and the published template
  are not copies.
- A complete list is checked against the template's merkle path before it
  becomes the base, whether or not the template is still wanted.
- A failed check, a malformed message, a page or Success for a template
  other than the one announced, a `Kept` after pages or against anything
  but the base, or a bitmap of the wrong size ends the connection; the node
  logs the reason and reconnects with its usual backoff. A `NewTemplate`
  before the previous Success drops that partial list and the base with
  it, so a `Kept` before the next full push ends the connection.
- `0x09` must be exactly 36 bytes, name the latest `NewTemplate`, come
  before that template's pages or `Kept`, and carry valid bounds: none
  zero, neither `max_tx_size` nor `max_coinbase_size` above
  `block_size_limit`, and `min_tx_size` above neither. Anything else ends
  the connection. The template is then checked against those bounds: its
  block against `block_size_limit` and each transaction against
  `max_tx_size`, in place of the Node API's limit. A template with no
  `0x09` (an earlier provider build) falls back to the block size limit
  the node reports for its parent and Bitcoin Cash's 1,000,000-byte
  transaction limit.
- Each published template is then checked as before: CTOR and the rest of
  `validate_bch`.
- A block found on a provided template goes back with `SubmitSolution`.
  Its coinbase goes in `0x08` chunks first when it is more than 65,535
  bytes, up to the template's `max_coinbase_size` (from its `0x09`, or
  1,000,000 bytes without one). A coinbase past that, or past 65,535 bytes
  on a connection without `0x4C54`, goes to the node over RPC instead. So does
  a block with [out-of-band transactions](../out-of-band/design.md#template-sources),
  which the provider does not know.
- A provider has to keep a template after it sent a newer one. New transactions
  wait up to a minute for the miners' next job
  ([Stratum](../stratum.md)), so with a template every 30 seconds a job can be
  about 90 seconds old. `SubmitSolution` has no reply: a block on a template
  the provider has forgotten is lost without a word. Keep all templates on the
  current block, or at least those of the last two minutes.
- The coinbase output bytes the node asks the provider to keep free in
  `CoinbaseOutputConstraints` stay the core 65,535: a one-minute chipnet
  block can be smaller than a coinbase at the transaction limit, and a
  larger coinbase still goes out whenever the template leaves room for it,
  which the job builder checks.
