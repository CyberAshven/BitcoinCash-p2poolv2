# The BCH Stratum V2 extensions are mandatory

Standard Stratum V2 cannot pay a P2Pool share or carry a Bitcoin Cash
block. Two extensions this project maintains close those gaps, and every
implementation in the roles below MUST implement them. They are part of
the protocol a Bitcoin Cash P2Poolv2 integration speaks, not options.

| Id | Name | Closes this gap | Full specification |
|---|---|---|---|
| `0x5052` | Requested Payout Outputs | A Job Declaration client cannot build P2Pool's coinbase: the PPLNS outputs and the share commitment change with every share, about every 10 seconds | [sv2-payout-extension.md](../architecture/sv2-payout-extension.md) |
| `0x4C54` | Large templates | Standard SV2 stops at 65,535 transactions per declaration and 16 MiB per message; a Bitcoin Cash block may be 32 MB at the ABLA floor, and more later | [sv2-large-templates-extension.md](../architecture/sv2-large-templates-extension.md) |

Source of truth: commit `c5de8a81` (branch `alpha`). The ids are
`PAYOUT_OUTPUTS_EXTENSION` (`lib/stratum/sv2/payout_outputs.rs`) and
`LARGE_TEMPLATES_EXTENSION` (`lib/stratum/sv2/large_templates.rs`), with
`lib/` for `p2poolv2_lib/src/`. Where this page and the code disagree, the
code is right.

## Why they are ours to keep

Neither has an equivalent in the sv2-spec registry, and none is coming:

- `0x5052` was proposed upstream as `0x0004` (sv2-spec PR #249) and closed
  unmerged on 2026-11-04. The registry's own payout extension, `0x0003`
  (sv2-spec PR #203), has the pool publish weights for one pool-controlled
  output. P2Pool has no operator and pays every payee directly, puts the
  share commitment last, needs 128-bit weights and changes the split every
  share; adopting `0x0003` would take four share-chain rule changes
  ([Why not extension 0x0003](../architecture/sv2-payout-extension.md#why-not-extension-0x0003)).
- `0x4C54` fixes limits a Bitcoin block never reaches, so Bitcoin pools have
  no reason to carry it.

Both ids sit in the private range `0x4000` to `0x7fff`. This repository is
their only specification. Copy the message layouts from the pages linked
above, not from an sv2-spec draft.

## Who MUST implement what

Find your role, then implement every extension its row names. A role that
names none does not touch them.

| Your implementation | `0x5052` | `0x4C54` |
|---|---|---|
| **A. Pool beside a node, declaring jobs** (Job Declaration client, Coinbase-Only) | MUST ask for it and use it for every job | Not granted in this mode: a Coinbase-Only declaration sends a merkle path, not the transactions |
| **A. Pool beside a node, declaring jobs** (Job Declaration client, Full-Template) | MUST ask for it and use it for every job | MUST ask for it, and page any template past 65,535 transactions or one 16 MiB reply |
| **A. Pool beside a node, mining channels only** (one extended channel per payout address, no Job Declaration) | Not used: the node builds the coinbase | Not used: the node fetches its own templates |
| **B. Native peer that serves SV2 Job Declaration** | MUST grant it to every Job Declaration connection that asks, while it serves mining, with answers byte for byte equal to the reference node's, `VerifyPayoutOutputs` included | MUST grant it to every Full-Template Job Declaration connection that asks |
| **Any implementation that takes templates from an SV2 Template Provider** | Not used | MUST ask for it before `CoinbaseOutputConstraints` and take pushed templates, full and delta |
| **Any implementation that takes templates by `getblocktemplate`** | Not used | Not used on that path |

"A" and "B" are the two ways to join in
[README.md](README.md#two-ways-to-join): "A" runs a P2Poolv2 node beside
the pool, "B" implements the share chain itself. The last two rows apply to
either.

### Why each MUST holds

- **A Job Declaration client without `0x5052` cannot be paid.** The node
  refuses any declared coinbase that is not exactly the PPLNS set
  (`DeclareMiningJob.Error`, or `SetCustomMiningJob.Error`
  `invalid-custom-job` with `invalid-pplns-outputs` in the node's log), and
  nothing in standard SV2 tells the client that set. `POST /jd_prepare`
  returns the same bytes over the REST API, for Pickaxe. A new integration
  MUST use `0x5052`: it runs on the Noise-encrypted Job Declaration
  connection, needs no REST credentials, and pushes `PayoutOutputsStale`
  when the share chain moves
  ([bch-job-declaration.md](../bch-job-declaration.md#read-only-preparation-for-an-external-declarator)).
- **A Full-Template client without `0x4C54` cannot declare a large BCH
  block.** It logs why and mines that template solo, so its miners make no
  shares on it.
- **A native peer without them strands its clients.** Its Job Declaration
  clients face the two failures above. `0x5052` answers must match the
  reference byte for byte because every node on a share chain writes the
  same bytes for the same request; a client checks one node against another
  with `VerifyPayoutOutputs`, and a mismatch moves it to its next pool.
- **A Template Distribution client without `0x4C54` loses large
  templates.** A provider announces them, then answers
  `RequestTransactionData` with `template-too-large`.

### What mandatory does not mean

- **It is not a share-chain rule.** Neither extension changes which shares
  are valid or how the coinbase is built. A peer that leaves them out still
  agrees with every other peer on the share chain (M0 to M4); its SV2
  clients are what fail.
- **The reference node does not refuse clients that skip them.** It grants
  what a client asks for and answers `RequestExtensions.Error` when it
  grants nothing; a client without them mines on with standard SV2 and hits
  the failures above. The obligation is on the implementation, checked by
  [conformance.md](conformance.md#bch-sv2-extensions).
- **A provider may ignore `RequestExtensions`.** The SV2 extensions
  negotiation allows it (bchn-sv2-bridge does). A Template Distribution
  client MUST ask, then waits a bounded time and continues with standard
  Template Distribution; it does not refuse the provider.

## Negotiating them

Both use the extensions negotiation, extension type `0x0001`, message
`RequestExtensions` (`0x00`): `request_id U16 | requested_extensions
SEQ0_64K[U16]`, little endian, channel bit clear.

| Connection | When to ask | What to list | What the reference grants (`negotiate_extensions`, `lib/stratum/sv2/server.rs`) |
|---|---|---|---|
| Job Declaration, Coinbase-Only | Right after `SetupConnection.Success` | `0x5052` | `0x5052`, when its listener also serves mining |
| Job Declaration, Full-Template | Right after `SetupConnection.Success` | `0x5052` and `0x4C54` in one request | Both (`grant_large_templates`, `lib/stratum/sv2/session.rs`) |
| Template Distribution (protocol 2) | After `SetupConnection.Success`, before `CoinbaseOutputConstraints` | `0x4C54` | The reference node is the client here (`negotiate_large_templates`, `lib/stratum/sv2/template_distribution.rs`) |
| Mining | Never, for these two | Neither; `0x0002` and `0x4D4D` are optional there ([miner-options.md](../miner-options.md#stratum-v2)) | Neither `0x5052` nor `0x4C54` |

A message of either extension on a connection that did not negotiate it
closes the connection.

## The messages at a glance

The layouts, bounds and error codes are in the full specifications; this
is a map, not a substitute.

`0x5052`, on the Job Declaration connection:

| Type | Message | Direction |
|---|---|---|
| `0x00` | `RequestPayoutOutputs` | client to pool |
| `0x01` | `RequestPayoutOutputs.Success` | pool to client |
| `0x02` | `RequestPayoutOutputs.Error` | pool to client |
| `0x03` | `PayoutOutputsStale` | pool to client |
| `0x04` | `VerifyPayoutOutputs` | client to pool |
| `0x05` | `VerifyPayoutOutputs.Success` | pool to client |
| `0x06` | `VerifyPayoutOutputs.Error` | pool to client |

`0x4C54`:

| Type | Message | Direction | Connection |
|---|---|---|---|
| `0x01` | `DeclareMiningJob.Transactions` | client to node | Job Declaration, Full-Template |
| `0x02` | `ProvideMissingTransactions.Positions` | node to client | Job Declaration, Full-Template |
| `0x03` | `RequestTransactionData.Transactions` | provider to client | Template Distribution |
| `0x04` | `RequestTransactionData.Kept` | provider to client | Template Distribution |

## The client loop for one declared job

For role A with Job Declaration, in order:

1. `SetupConnection` on the Job Declaration connection, then
   `RequestExtensions` for `0x5052` (and `0x4C54` in Full-Template).
2. `AllocateMiningJobToken` with the whole mining identity as
   `user_identifier`: payout CashAddr and worker, `p2p=` with the share
   address, and any `donation=`. The Mining channel that installs the job
   uses the same identity.
3. `RequestPayoutOutputs` with the token, the template's height, previous
   hash, nBits and `coinbase_tx_value_remaining`, the scriptSig head (at
   most 23 bytes, starting with the height push), and the operator name and
   node version for the coinbase tag.
4. Build the coinbase from the answer exactly: its outputs in its order,
   its version, sequence and lock time, and `coinbase_prefix` followed
   directly by the extranonce.
5. Full-Template: send `DeclareMiningJob.Transactions` pages first when the
   template has more than 65,535 transactions, then `DeclareMiningJob`, and
   answer missing-transaction requests in either form, partially when a
   reply does not fit one frame.
6. `SetCustomMiningJob` on the Mining connection with the token.
7. On `PayoutOutputsStale`, keep hashing the installed job, allocate a new
   token and go back to step 3. `stale-payout-outputs` is not a reason to
   fail over.

Optionally, before or while hashing, send `VerifyPayoutOutputs` to a second
node and compare its answer byte for byte.

## Known limit

`coinbase_tx_outputs` is a `B0_64K` field, so a declared job carries at
most 65,535 bytes of outputs, about 1,900 P2PKH payees. Past that,
`RequestPayoutOutputs` answers `payout-outputs-too-large` and the client
fails over to its next pool. Lifting the limit needs a share-chain rule;
none is set
([Known limit](../architecture/sv2-payout-extension.md#known-limit)).
