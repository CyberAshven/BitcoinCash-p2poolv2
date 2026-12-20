# The BCH P2Pool Stratum V2 extensions are mandatory

> Every route: beside a node and native peer alike.
> [Find your page](README.md#find-your-page).

Standard Stratum V2 cannot pay a P2Pool share, carry a Bitcoin Cash block,
or show a miner the CashTokens merge-mined for them. A P2Pool node on
Bitcoin Cash speaks five Stratum V2 extensions to close those gaps. Every
implementation MUST implement each one its role uses: they are part of the
protocol a Bitcoin Cash P2Poolv2 integration speaks, not options.

| Id | Name | Whose | What it is for | Full specification |
|---|---|---|---|---|
| `0x0001` | Extensions negotiation | sv2-spec | How every extension below is asked for and granted | [Negotiation](#negotiation-0x0001) below |
| `0x0002` | Worker-specific hashrate tracking | sv2-spec | Names the machine behind each share on one extended channel | [miner-options.md](../miner-options.md#worker-names-on-one-channel-0x0002) |
| `0x4D4D` | Merge-mining disclosure ("MM") | BCH: Pickaxe's format, maintained here | Shows a miner the CashToken leaves in each job and proves each token win, so the miner checks the split and claims the win | [bch-auxpow.md](../bch-auxpow.md#disclosure-to-miners) |
| `0x4C54` | Large templates ("LT") | BCH, maintained here | Carries a Bitcoin Cash block past 65,535 transactions and one 16 MiB message | [sv2-large-templates-extension.md](../architecture/sv2-large-templates-extension.md) |
| `0x5052` | Requested payout outputs | BCH, maintained here | Gives a Job Declaration client the exact PPLNS outputs and share commitment for each job | [sv2-payout-extension.md](../architecture/sv2-payout-extension.md) |

Source of truth: commit `c5de8a81` (branch `alpha`), `lib/` for
`p2poolv2_lib/src/`:

| Id | Symbol | File |
|---|---|---|
| `0x0001` | `EXTENSIONS_NEGOTIATION` | `lib/stratum/merge_disclosure.rs` |
| `0x0002` | `WORKER_TRACKING_EXTENSION` | `lib/stratum/sv2/mining.rs` |
| `0x4D4D` | `MERGE_DISCLOSURE_EXTENSION` | `lib/stratum/merge_disclosure.rs` |
| `0x4C54` | `LARGE_TEMPLATES_EXTENSION` | `lib/stratum/sv2/large_templates.rs` |
| `0x5052` | `PAYOUT_OUTPUTS_EXTENSION` | `lib/stratum/sv2/payout_outputs.rs` |

What the reference grants is `negotiate_extensions`
(`lib/stratum/sv2/server.rs`). Where this page and the code disagree, the
code is right.

## Why the BCH three are ours to keep

None of `0x4D4D`, `0x4C54` and `0x5052` has an equivalent in the sv2-spec
registry, and none is coming:

- `0x5052` was proposed upstream as `0x0004` (sv2-spec PR #249) and closed
  unmerged on 2026-11-04. The registry's own payout extension, `0x0003`
  (sv2-spec PR #203), has the pool publish weights for one pool-controlled
  output. P2Pool has no operator and pays every payee directly, puts the
  share commitment last, needs 128-bit weights and changes the split every
  share; adopting `0x0003` would take four share-chain rule changes
  ([Why not extension 0x0003](../architecture/sv2-payout-extension.md#why-not-extension-0x0003)).
- `0x4C54` fixes limits a Bitcoin block never reaches, so Bitcoin pools have
  no reason to carry it.
- `0x4D4D` discloses CashTokens merge-mined in the coinbase's output 0,
  which exists only on Bitcoin Cash. Its byte formats are Pickaxe's
  (pickaxe-miner PR #70 at `a92fef7`), so miners and tools work at both
  kinds of pool.

All three ids sit in the private range `0x4000` to `0x7fff`. This
repository is their only specification for P2Pool. Copy the message
layouts from the pages linked above, not from an sv2-spec draft.

## Who MUST implement what

Find every row that describes your implementation; most match more than
one. Implement each extension those rows mark MUST.

"A" and "B" are the two ways to join in
[README.md](README.md#two-ways-to-join): "A" runs a P2Poolv2 node beside
the pool, "B" implements the share chain itself.

| Your implementation | `0x0001` | `0x0002` | `0x4D4D` | `0x4C54` | `0x5052` |
|---|---|---|---|---|---|
| **A. Mining channels on the node** (the pool, a proxy or a translator opens channels for its miners) | MUST | MUST when several machines share one extended channel | MUST, and pass each job's leaves and each win's proof on to the miner it names | MUST on extended channels, whose coinbase suffix can pass 65,535 bytes (`0x07` chunks); MUST on a connection that sets its own jobs (`0x06` chunks), which the reference refuses without it | Not on a Mining connection |
| **A. Job Declaration client, Coinbase-Only** | MUST | (Mining connection row) | (Mining connection row) | MUST: a P2Pool coinbase can pass 65,535 bytes, so its outputs come in `0x0A` and `0x5052` `0x07` chunks; the reference refuses the connection without it. `0x01`, `0x02` and `0x05` close a Coinbase-Only connection | MUST, for every job |
| **A. Job Declaration client, Full-Template** | MUST | (Mining connection row) | (Mining connection row); a declared token root MUST carry its leaves as `CTMD` in `DeclareMiningJob.excess_data` | MUST, paging any template past 65,535 transactions or one 16 MiB reply (`0x01`, `0x02`), sending a coinbase suffix past 65,535 bytes in `0x05` chunks and taking `0x0A` chunks; the reference refuses the connection without it | MUST, for every job |
| **B. Native peer serving SV2 mining channels** | MUST | MUST grant on a Mining connection that asks before its first channel message | MUST grant on every connection with mining channels that asks; on a node that merge-mines tokens, MUST send `JobLeaves` and `WinProof` | MUST grant; MUST send `0x07` to extended channels whose suffix passes 65,535 bytes, take `0x06`, and require it on a connection that sets its own jobs | Not on a Mining connection |
| **B. Native peer serving SV2 Job Declaration** | MUST | Not on this connection | Not on this connection; MUST check declared `CTMD` leaves | MUST grant in both modes and require it; take `0x01` and `0x05`, send `0x02` and `0x0A` | MUST grant to every connection that asks while it serves mining, with answers byte for byte equal to the reference node's, `VerifyPayoutOutputs` included, and `0x07` chunks before any answer past 65,535 bytes |
| **B. Native peer serving Stratum V1** that merge-mines tokens | (SV1 has none) | (SV1 has none) | MUST answer `pickaxe-merge` in `mining.configure` and send `pickaxe.merge_leaves` and `pickaxe.merge_proof` | (SV1 has none) | (SV1 has none) |
| **Any implementation taking templates from an SV2 Template Provider** | MUST | Not used | Not used | MUST ask, before `CoinbaseOutputConstraints`; take pushed templates, full and delta; check each `0x09` `TemplateLimits` and use its bounds; send a winning coinbase past 65,535 bytes in `0x08` chunks | Not used |
| **Any implementation taking templates by `getblocktemplate`** | Not on that path | Not on that path | Not on that path | Not on that path | Not on that path |

### Why each MUST holds

- **`0x0001`**: every other extension is asked for through it. Without it,
  a client cannot use any of the four, and a server cannot grant them.
- **`0x0002`**: on a shared extended channel, a share without a worker
  name counts as the channel's own worker. Without the names, the
  dashboard, `/miners` and Prometheus show the machines behind a proxy as
  one worker, and cannot show which of them stopped.
- **`0x4D4D`**: a merge-mined CashToken pays from the leaves in output 0,
  and a win is claimed with its `AuxProof`. Without the disclosure a miner
  cannot check before hashing that their leaves pay them, with only the
  donation and fee they agreed to, and cannot claim their own wins; they
  must trust the operator's logs. A peer that merge-mines tokens and does
  not disclose leaves its miners blind.
- **`0x4C54`**: Bitcoin Cash blocks pass 65,535 transactions and P2Pool
  coinbases pass 65,535 bytes, the limits of the core Stratum V2 fields. A
  P2Pool node serves Bitcoin Cash (CHIP-2026-12 Serving Bitcoin Cash): a
  Job Declaration connection, or a Mining connection that sets its own
  jobs, that does not negotiate `0x4C54` gets `RequestExtensions.Error`
  with `required_extensions = [0x4C54]` and is closed. A Template
  Distribution client without it only gets large templates announced; a
  request for their transactions gets `template-too-large`.
- **`0x5052`**: the node refuses any declared coinbase that is not exactly
  the PPLNS set (`DeclareMiningJob.Error`, or `SetCustomMiningJob.Error`
  `invalid-custom-job` with `invalid-pplns-outputs` in the node's log), and
  nothing in standard SV2 tells a client that set. `POST /jd_prepare`
  returns the same bytes over the REST API, for Pickaxe. A new integration
  MUST use `0x5052`: it runs on the Noise-encrypted Job Declaration
  connection, needs no REST credentials, and pushes `PayoutOutputsStale`
  when the share chain moves
  ([bch-job-declaration.md](../bch-job-declaration.md#read-only-preparation-for-an-external-declarator)).
- **A native peer's answers must match the reference.** Every node on a
  share chain writes the same `0x5052` bytes for the same request; a client
  checks one node against another with `VerifyPayoutOutputs`, and a
  mismatch moves it to its next pool.

### What mandatory does not mean

- **It is not a share-chain rule.** No extension changes which shares are
  valid or how the coinbase is built. A peer that leaves them out still
  agrees with every other peer on the share chain (M0 to M4); its miners
  and SV2 clients are what fail. Token shares themselves, their root's
  format and their ASERT check, are share-chain rules, in
  [05](spec/05-validation.md) and [06](spec/06-coinbase-and-commitments.md).
- **The reference node refuses only connections without `0x4C54`.** It
  grants what a client asks for and answers `RequestExtensions.Error` when
  it grants nothing. A Job Declaration connection, or a Mining connection
  that sets its own jobs, without `0x4C54` is refused and closed; any other
  client without an extension mines on with standard SV2 and hits the
  failures above. The obligation is on the implementation, checked by
  [conformance.md](conformance.md#bch-sv2-extensions).
- **A provider that does not grant `0x4C54` is not used.** A Template
  Distribution client MUST ask, waits `clamp(2 * setup_rtt, 250 ms, 10 s)`
  for the answer, and fails the connection with an error that names
  `0x4C54` when the provider refuses, leaves it out or does not answer. It
  never goes on in standard Template Distribution by its own choice.
- **The reference has no setting to serve without `0x4C54`.** It logs a
  warning for each refusal that names the client's address, its role and
  what it sent (extensions without `0x4C54`, no extension, or a message
  before `RequestExtensions`), and for a provider its address and its
  answer, so the operator can see why the connection was closed. An old
  config that still sets `sv2_backward_compatible` loads, and the node
  warns at start that the key is ignored.
- **A node that merge-mines no token still grants `0x4D4D`.** No job then
  commits a root, so no `JobLeaves` or `WinProof` follows; a client that
  asked loses nothing.

## Negotiation (`0x0001`)

Every extension is asked for with the extensions negotiation, extension
type `0x0001`, channel bit clear, little endian:

```text
RequestExtensions         (0x00): request_id U16 | requested_extensions SEQ0_64K[U16]
RequestExtensions.Success (0x01): request_id U16 | supported_extensions SEQ0_64K[U16]
RequestExtensions.Error   (0x02): request_id U16 | unsupported_extensions SEQ0_64K[U16]
                                  | required_extensions SEQ0_64K[U16]
```

- Ask after `SetupConnection.Success`, in one request listing everything
  the connection needs. The reference closes a connection that asks before
  `SetupConnection`, or whose request does not decode as exactly one
  `RequestExtensions`.
- The answer lists what is granted, and leaves the rest out.
  `RequestExtensions.Error` comes only when nothing asked for is granted.
- A message of an extension the connection did not negotiate closes the
  connection.

| Connection | When to ask | What to list | What the reference grants |
|---|---|---|---|
| Mining | Right after `SetupConnection.Success`, before the first channel message | `0x4D4D` and `0x4C54`, and `0x0002` when several machines share an extended channel | `0x4D4D` on any connection with mining channels; `0x4C54`, required on a connection that sets its own jobs; `0x0002` only before the first channel message |
| Job Declaration, Coinbase-Only | Right after `SetupConnection.Success` | `0x5052` and `0x4C54` | Both; `0x4C54` is required, `0x5052` granted when the listener also serves mining |
| Job Declaration, Full-Template | Right after `SetupConnection.Success` | `0x5052` and `0x4C54` | Both; `0x4C54` is required (`grant_large_templates`, `lib/stratum/sv2/session.rs`) |
| Template Distribution (protocol 2) | After `SetupConnection.Success`, before `CoinbaseOutputConstraints` | `0x4C54` | The reference node is the client here (`negotiate_large_templates`, `lib/stratum/sv2/template_distribution.rs`) |

## The messages at a glance

The layouts, bounds and error codes are in the full specifications; this
is a map, not a substitute.

`0x0002`, Mining connection: no message of its own. A TLV field ends each
`SubmitSharesExtended`: extension type `0x0002` (`U16`), field type `0x01`
(`U8`), length (`U16`), and the worker name, at most 32 bytes of printable
ASCII (`0x20` to `0x7E`), the byte rule of `STR0_255`. Any other byte closes
the connection.

`0x4D4D`, Mining connection, channel bit **set**, node to client:

```text
JobLeaves (0x00): channel u32 | job u32 | output 0 (53) | u16 n | CTMD (n)
                  | each leaf's aux branch, in CTMD order (32 x h, leaf to root)
WinProof  (0x01): channel u32 | job u32 | category (32) | u16 n | AuxProof v2 (n)
                  | u8 m (0 or 69) | the split preimage (m)
```

`JobLeaves` follows each job that commits a token root, on standard and
extended channels; `WinProof` follows the acknowledgement of each share
that wins a token. On Stratum V1 the same bytes travel as hex in
`pickaxe.merge_leaves` and `pickaxe.merge_proof`, after `pickaxe-merge` is
granted in `mining.configure`.

`0x4C54`, channel bit clear except on Mining (wire `0xCC54`):

| Type | Message | Direction | Connection |
|---|---|---|---|
| `0x01` | `DeclareMiningJob.Transactions` | client to node | Job Declaration, Full-Template |
| `0x02` | `ProvideMissingTransactions.Positions` | node to client | Job Declaration, Full-Template |
| `0x03` | `RequestTransactionData.Transactions` | provider to client | Template Distribution |
| `0x04` | `RequestTransactionData.Kept` | provider to client | Template Distribution |
| `0x05` | `DeclareMiningJob.CoinbaseSuffix` | client to node | Job Declaration, Full-Template |
| `0x06` | `SetCustomMiningJob.CoinbaseOutputs` | client to node | Mining, channel bit set |
| `0x07` | `NewExtendedMiningJob.CoinbaseSuffix` | node to client | Mining, channel bit set |
| `0x08` | `SubmitSolution.CoinbaseTx` | client to provider | Template Distribution |
| `0x09` | `TemplateLimits` | provider to client | Template Distribution |
| `0x0A` | `AllocateMiningJobToken.CoinbaseOutputs` | node to client | Job Declaration, either mode |

Every chunked message follows the CHIP-2026-12 Chunking Rules
([sv2-large-templates-extension.md](../architecture/sv2-large-templates-extension.md#chunking-rules)).

`0x5052`, Job Declaration connection, channel bit clear:

| Type | Message | Direction |
|---|---|---|
| `0x00` | `RequestPayoutOutputs` | client to pool |
| `0x01` | `RequestPayoutOutputs.Success` | pool to client |
| `0x02` | `RequestPayoutOutputs.Error` | pool to client |
| `0x03` | `PayoutOutputsStale` | pool to client |
| `0x04` | `VerifyPayoutOutputs` | client to pool |
| `0x05` | `VerifyPayoutOutputs.Success` | pool to client |
| `0x06` | `VerifyPayoutOutputs.Error` | pool to client |
| `0x07` | `PayoutOutputs.Chunk` | pool to client, before `0x01` or `0x05`, only when `0x4C54` is granted too |

## The client loop for one declared job

For role A with Job Declaration, in order:

1. Mining connection: `SetupConnection`, then `RequestExtensions` for
   `0x4D4D` and `0x4C54` (and `0x0002` when machines share a channel), then
   open the extended channel that negotiates `REQUIRES_WORK_SELECTION`.
2. Job Declaration connection: `SetupConnection`, then `RequestExtensions`
   for `0x5052` and `0x4C54`, in either mode. A node that refuses
   Coinbase-Only answers `SetupConnection.Error` with
   `unsupported-feature-flags` and `flags = 0x00000001`, then closes; the
   client may set up a new connection in Full-Template mode.
3. `AllocateMiningJobToken` with the whole mining identity as
   `user_identifier`: payout CashAddr and worker, `p2p=` with the share
   address, and any `donation=`. The Mining channel that installs the job
   uses the same identity.
4. `RequestPayoutOutputs` with the token, the template's height, previous
   hash, nBits and `coinbase_tx_value_remaining`, the scriptSig head (at
   most 23 bytes, starting with the height push), and the operator name and
   node version for the coinbase tag.
5. Build the coinbase from the answer exactly: its outputs in its order,
   its version, sequence and lock time, and `coinbase_prefix` followed
   directly by the extranonce.
6. Full-Template: send `DeclareMiningJob.Transactions` pages first when the
   template has more than 65,535 transactions, and
   `DeclareMiningJob.CoinbaseSuffix` chunks when the coinbase suffix passes
   65,535 bytes, then `DeclareMiningJob`, with
   any token root's leaves as `CTMD` in `excess_data`, and answer
   missing-transaction requests in either form, partially when a reply does
   not fit one frame.
7. `SetCustomMiningJob` on the Mining connection with the token, after
   `SetCustomMiningJob.CoinbaseOutputs` chunks when the outputs pass 65,535
   bytes. Tag each share with its worker name when `0x0002` was granted.
8. On `PayoutOutputsStale`, keep hashing the installed job, allocate a new
   token and go back to step 4. `stale-payout-outputs` is not a reason to
   fail over.

Optionally, before or while hashing, send `VerifyPayoutOutputs` to a second
node and compare its answer byte for byte.

## Outputs past 65,535 bytes

`coinbase_tx_outputs` is a `B0_64K` field, so one core message carries at
most 65,535 bytes of outputs, about 1,900 P2PKH payees. Past that, the
outputs travel in chunks on a connection that negotiated `0x4C54`:
`0x5052` `0x07` and `0x4C54` `0x0A` to the client, `0x4C54` `0x05` and
`0x06` back, up to the active `max_coinbase_size`. Without `0x4C54`,
`RequestPayoutOutputs` answers `payout-outputs-too-large` and the client
fails over to its next pool
([Outputs past 65,535 bytes](../architecture/sv2-payout-extension.md#outputs-past-65535-bytes)).
