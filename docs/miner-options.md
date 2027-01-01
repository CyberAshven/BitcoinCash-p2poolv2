# Miner options

Everything a miner sets to mine on a P2Poolv2 Bitcoin Cash node, and the
node settings miners notice. Miners connect over Stratum V2 only, on every
network: the node has no Stratum V1 port, and a Stratum V1 device mines
through a translator on the miner's side
([Stratum V1 devices through Stratum V2](#stratum-v1-devices-through-stratum-v2)).
Stratum V1 sends logins, payout addresses and jobs in plain text, and its
miners build no templates of their own; Stratum V2 encrypts with the Noise
handshake and lets a miner choose its own transactions
([Job Declaration](bch-job-declaration.md)).

A miner needs two addresses, on two different chains:

- a **payout address**: a CashAddr on the node's Bitcoin Cash network
  (`bitcoincash:`, `bchtest:` on chipnet, `bchreg:` on regtest). Every block
  the pool finds pays it in the coinbase.
- a **share address**: `p2pool:`, `tp2pool:`, `sp2pool:` or `rp2pool:`. It
  owns the miner's shares, which can be sold for BCH
  ([share trading](atomic-swap/bch-share-trading.md)). Make it from a P2PKH
  receiving address of a wallet you control, ideally not the payout address
  (the command takes an address, never a private key):

  ```sh
  p2poolv2_cli bch-share-address --network chipnet bchtest:qq...
  # tp2pool:qq...
  ```

  The form on a node's `/dashboard/help` does the same and writes out the
  whole login. It can take both addresses from a wallet connected over
  WizardConnect or WalletConnect
  ([The two addresses](connecting-a-miner.md#the-two-addresses)).

  If the node sets `miner_address`, that address owns every share and miners
  need none.

## Stratum V2

| Field | Value |
|---|---|
| Endpoint | `<node>:<sv2_port>` (required; the samples use 3336) |
| Authority public key | the node's `sv2_authority_public_key`, when it requires the Noise handshake |
| `user_identity` | `<payout CashAddr>.<worker>`, then options after a comma ([User identity](#user-identity), [Options](#options)) |

- Standard (header-only) and extended channels, up to 32 per connection, and
  Job Declaration in both modes
  ([bch-job-declaration.md](bch-job-declaration.md)). Each channel mines
  with its own identity's share address, donation and payout level.
- Out-of-band held transactions are inserted into the node's template, so
  standard channels carry them. Job Declaration clients build their own
  template: Coinbase-Only blocks do not carry them, and Full-Template clients
  need the out-of-band service on their side. A node taking templates from a
  provider (`template_source = "sv2"`) still adds held transactions, but the
  provider's transactions do not make way for them; `rpc_light` turns the
  service off.
- With Job Declaration, give `AllocateMiningJobToken.user_identifier` the
  channel's `donation=`, or leave it out of both: otherwise the channel
  refuses the custom job with `donation-mismatch`. The token carries the
  payout level its `user_identifier` chooses (or the node's), which the node
  does not lower. A bad option there closes the connection (the protocol has
  no error reply), with the reason in the node's log.
- A client of the requested payout outputs extension gives `user_identifier`
  the channel's whole identity
  ([Payout outputs on the Job Declaration connection](bch-job-declaration.md#payout-outputs-on-the-job-declaration-connection)).
- A channel starts at the difficulty its `nominal_hash_rate` calls for
  (within the node's bounds, or `start_difficulty` when the rate is 0),
  capped by its `max_target`; vardiff and `UpdateChannel` move it after
  that, aiming at one share every 3.3 seconds. It never goes above the
  difficulty from which the job pays, which would discard hashes the miner is
  paid for: a channel above that gets a `SetTarget` before the job
  ([The difficulty cap](stratum.md#the-difficulty-cap)).
- A header that meets the network target goes to the node as a block
  whatever the channel target.
- A refused channel gets `OpenMiningChannel.Error` with
  `invalid-user-identity` (unreadable payout address),
  `invalid-share-address` (bad or conflicting `p2p=`),
  `share-address-required` (no `p2p=` and no `miner_address`),
  `invalid-donation`, `invalid-payout-level` or `invalid-max-coinbase` (a bad
  option, or one on a node that cannot honour it), or `coinbase-too-large` (an extended channel
  whose coinbase does not fit an extended job; a standard channel mines it).
- An open extended channel whose coinbase grows past what an extended job
  carries gets `CloseChannel` with reason `coinbase-too-large` and is
  closed, unless its miner mines a job it declared on the current parent
  (see [Stratum](stratum.md)).
- `version_rolling_allowed` is set when `version_mask` is not 0 (default
  `1fffe000`, BIP 320's general purpose bits).
- Without authority keys SV2 is plaintext, which the specification allows
  only between local roles: keep it on localhost or a trusted LAN. Remote
  miners pin the operator's authority public key.
- Proxies that append `.<worker>` to the whole identity are handled: the
  share address ends at its first dot. Behind one, put `p2p=` last; a suffix
  after `donation=` makes it unreadable and the channel is refused.
- `RequestExtensions` gets `RequestExtensions.Success` naming what the node
  grants (on a Mining connection, `0x4D4D` and `0x0002`), or
  `RequestExtensions.Error` listing them all when it grants none.

### Worker names on one channel (`0x0002`)

A proxy with many machines on one extended channel can name the machine
behind each share with Worker-Specific Hashrate Tracking (`0x0002`). Other
pool software MUST use it in that case
([The BCH P2Pool Stratum V2 extensions are mandatory](porting/bch-sv2-extensions.md)):

- Ask with `RequestExtensions` right after `SetupConnection.Success`, before
  opening a channel, as the extensions negotiation (`0x0001`) orders; a later
  request is not granted. The node never requires it.
- End each `SubmitSharesExtended` with a TLV field: extension type `0x0002`
  (`U16`), field type `0x01` (`U8`), length (`U16`) and the name, at most 32
  bytes of printable ASCII (`0x20` to `0x7E`), the byte rule of `STR0_255`.
  The header is little-endian, as every SV2 field; the
  extension's own example prints it big-endian.
- The dashboard, `/miners` and Prometheus list each name as a worker of the
  channel's payout address until the channel closes. The channel's payout
  address and share owner still own every share; names never leave the node.
- A share without a name counts as the channel's own worker. A name over 32
  bytes refuses the share with `invalid-share`; a byte outside printable
  ASCII closes the connection, as the extension requires. Other TLV fields
  and trailing partial fields are ignored, as are all TLV fields on a
  connection that did not ask.
- A channel takes at most 1,024 names; later new names count as the
  channel's own worker.

### User identity

- Before the first dot: the payout address, a P2PKH, P2SH or P2SH32 CashAddr
  for the node's network. The prefix may be left out (`qq...` is read as
  `bitcoincash:qq...` on mainnet); the checksum must still match it. A
  token-aware CashAddr (`z...`, `r...`) is paid like its plain `q...` or
  `p...` form.
- The dashboard, `/metrics` and the store know a miner by its address in
  full: prefix, lower case, plain form. Every spelling is one miner.
- After the first dot: the worker name, optional.
- Options follow after a comma, space, tab or semicolon:
  `bchtest:qq....rig1,donation=0.5,p2p=tp2pool:qq...`.
- At most 128 characters, not counting the options.

### Options

`key=value` pairs separated by commas, spaces, tabs or semicolons, in any
order, after the worker name. Keys are case insensitive. Unknown keys, such
as Pickaxe's `pickaxe-donation=`, are ignored (noted in the debug log); only
a bad value of a known key is refused. The Stratum V1 difficulty options
`d=` and `th=` are unknown keys here: a channel's difficulty comes from its
`nominal_hash_rate`.

| Option | Effect |
|---|---|
| `p2p=<share address>` | The share address that owns this miner's shares. Needed unless the node sets `miner_address`. `p2p=self` stands for the payout address's own key. |
| `donation=<percent>` | Your own P2Pool donation, 0 to 10 in steps of 0.5. Without it the node's `donation` applies, 1% by default. See [Donation](#donation). |
| `min-payout=<satoshis>` | The smallest payment you want, in whole satoshis: your payout level becomes the smallest level at or above it, at most level 7 (69,888 satoshis). See [Payout level](#payout-level). |
| `fee-tolerance=<percent>` | The most of a payment you accept to spend when spending it, 0 to 100 with at most two decimals: your payout level becomes the smallest level whose spend costs at most that share. `min-payout=` wins if both are given. |
| `max-coinbase=<bytes>` | The longest coinbase your device can read. See [Coinbase length](#coinbase-length). |

Rules:

- `p2p=` must be a share address for the node's network: `p2pool:` on
  mainnet, `tp2pool:` on chipnet, `sp2pool:` on scalenet, `rp2pool:` on
  regtest.
- `p2p=self`, in any case, is for firmware that cuts a password short. The
  payout address then has to be a P2PKH address (`q...`) of your own wallet.
  Never use it with an exchange's deposit address: the exchange would own your
  shares ([address format](architecture/address-format.md#p2pself)).
- If the node sets `miner_address`, leave `p2p=` out or send that address;
  another refuses the channel with `invalid-share-address`.
- Without `p2p=` and `miner_address`, the channel is refused with
  `share-address-required`.
- A worker suffix after the share address (`p2p=tp2pool:qq....rig1`) is
  ignored.
- A cut share address fails its checksum and is refused; it never pays
  someone else.

### Donation

Each share you earn records the fraction of its BCH payouts that goes to the
node's `donation_address`, the P2Pool project's Bitcoin Cash address in the
sample configs. `donation=` sets it:

- 0 to 10 in steps of 0.5 (`0`, `0.5`, `1`, `1.5` ... `10`), at most two decimals
  (`1.50` is 1.5), no `%` sign.
- It applies only to your shares' part of each reward. The node's `donation`
  is only the default for miners who choose none and never overrides yours.
  The operator's fee is taken from what the donation leaves; each has its own
  10% cap ([Payout distribution](architecture/payout-distribution.md)).
- On a node that merge-mines tokens, your choice and the operator's fee also
  apply to each token win
  ([Auxiliary work proofs](bch-auxpow.md#merge-mining-tokens-on-a-public-node)).
  A client that negotiates extension `0x4D4D` is sent its leaves and win
  proofs.
- Pickaxe's own donation key is Pickaxe's; P2Pool ignores it.
- A value off the 0.5 steps, above 10, empty or unreadable refuses the
  channel with `invalid-donation`; the node never falls back to its own
  donation.
- A node with no `donation_address` refuses `donation=` above 0 with
  `invalid-donation`; `donation=0` is always accepted.
- The node's operator chooses the address. To be sure where your donation
  goes, mine on your own node.
- A Bitcoin node refuses an identity that carries `donation=`.

### Payout level

Each share you earn records your payout level `k`, from 1 to 7: the smallest
payment you want, `546 * 2^k` satoshis.

| Level | 0 | 1 | 2 | 3 | 4 | 5 | 6 | 7 |
|---|---|---|---|---|---|---|---|---|
| Satoshis | 546 | 1,092 | 2,184 | 4,368 | 8,736 | 17,472 | 34,944 | 69,888 |

When a block pays you less than your level, your slice is pooled with the
other miners' at that level and paid by a draw in the same block: fewer,
larger payments, nothing held or owed, and on average what you earned
([Coinbase payouts](payouts/coinbase.md#payout-levels)).

- `min-payout=10000` gives level 5 (17,472). Any whole number of satoshis is
  accepted; above 69,888 it is level 7.
- `fee-tolerance=1` asks that spending cost at most 1%. With the node's
  `spend_cost` of 148 satoshis (a P2PKH input at 1 sat/byte) that is level 5:
  0.85% of 17,472, where level 4 would be 1.7% of 8,736. A tolerance no level
  meets gives level 7.
- Without either option, the node's `payout_level` applies, level 5 by
  default.
- The node lowers your level when you would expect fewer than 3 payments a
  month at it (from your hashrate, the pool's and the block reward), and logs
  a warning once per channel. That is node policy, not a share-chain rule.
- An empty, signed, fractional or unreadable `min-payout=`, or a
  `fee-tolerance=` above 100 or with more than two decimals, refuses the
  channel with `invalid-payout-level`.
- A Bitcoin node refuses an identity that carries either option.

### Coinbase length

A Stratum V1 device gets the whole coinbase of each job, also behind a
translator, and its firmware has little room for it. The coinbase pays every
miner directly and grows by 34 bytes with each. A device that cannot read it
often gives no error: it goes on with an old job, and soon none of its work
counts. The node notices a miner that still hands in work on an old job two
minutes after the chain moved on. It logs a warning with the size of the
newest coinbase, and the Miners page shows the same under the worker. Each
mining channel is watched on its own. When several of them have one worker
name, the note stays until the last one has caught up or closed. A channel
whose device is gone closes with its connection, which the node ends after 15
minutes without work. Several devices that a proxy puts on one channel look
like one miner: as long as one of them follows the jobs, the node does not
notice another that does not.

`max-coinbase=` names the longest coinbase the device can read, in bytes:

- Your limit is the largest of 500, 750, 2,000, 6,000, 16,000 and 64,000
  bytes that is not above your number: 6,000 for 6144. From 1,000,000 on, no
  coinbase is longer, and you get no limit.
- As long as the coinbase is within your limit, your jobs are everybody's.
- Once it is longer, your jobs carry a coinbase within your limit. It pays the
  smallest miners directly and the others through one more transaction, the
  payout tree ([Coinbase payouts](payouts/coinbase.md)). Everybody is paid
  what they earned, less a small network fee in the tree, and so are you.
- A number below 500, an empty or unreadable one refuses the channel with
  `invalid-max-coinbase`.
- It works from share version 3 on, which the share chain's miners vote in
  ([Share versions](sharechain/validation.md#share-versions-follow-a-vote)).
  Until then you get the whole coinbase, and the node logs one warning when it
  is longer than your limit.
- A Bitcoin node refuses an identity that carries it.

| Device | `max-coinbase=` | Known from |
|---|---|---|
| Avalon Nano 3 | 6144 | Measured on 2026-12-31: 6,144 bytes are mined, 6,145 are not |
| Antminer S21; Braiins OS, where it is a guess | 2250 | What OCEAN's gateway sends them, not measured here |
| Whatsminer, Bitaxe | 6500 | The same |
| Antminer S19 on stock firmware, or a device you do not know | 750 | The same |
| Stratum V2 standard channels | leave it out | The device never sees the coinbase |

For `donation=`, `min-payout=`, `fee-tolerance=` and `max-coinbase=`, the same
value twice is accepted and two different values are refused.

### Examples

Chipnet, own share address:

```
bchtest:qr3rryn6ugv8qpk82ccaqzk4ras92vpluvr2yclquu.rig1,p2p=tp2pool:qq...
```

Mainnet, an identity shared with Pickaxe that donates 0.5% to P2Pool:

```
bitcoincash:qq....rig1,pickaxe-donation=0,donation=0.5,p2p=p2pool:qq...
```

Mainnet, prefix left out, payments of at least 10,000 satoshis:

```
qq....s21,min-payout=10000,p2p=p2pool:qq...
```

A node whose operator set `miner_address` (every share belongs to the node):

```
bitcoincash:qq....bitaxe
```

## Stratum V1 devices through Stratum V2

Stratum V1 devices, such as most ASICs on stock firmware and many small
miners, can mine on a node that serves only Stratum V2 through a translator
on the miner's side: it takes the devices' Stratum V1 connections and opens
Stratum V2 channels to the node.
[Pickaxe](https://github.com/CyberAshven/pickaxe-miner) is one such
translator, and the Stratum V2 reference implementation's translator proxy
is another.

With Pickaxe:

```sh
pickaxe stratum-v2 serve \
  --sv1-listen <your IP>:<port> \
  --upstream <node>:<sv2_port> \
  --upstream-key <SV2 authority pubkey> \
  --upstream-user <payout CashAddr>.<worker>,p2p=<share address>
```

- `--upstream-user` is the Stratum V2 user identity, with the options above
  ([User identity](#user-identity), [Options](#options)).
- `--upstream-key` pins the node's authority public key.
- On chipnet the command needs `--chipnet` as well.
- A source build runs the same command with `pickaxe_miner` in place of
  `pickaxe`.
- Point the Stratum V1 device at `stratum+tcp://<your IP>:<port>`.

The node's dashboard Help page shows this command with the node's own host,
port and key, and builds it with your addresses in it. Stratum V1 is plain
text, so keep the translator on the devices' own network.

## Node settings miners notice

Set by the operator under `[stratum]` (see `config.sample.toml`):

| Setting | Effect on miners |
|---|---|
| `sv2_port` | Where miners connect, over Stratum V2. The node refuses the Stratum V1 settings (`port`, `tls_port`, `tls_cert_path`, `tls_key_path`) on every network. |
| `start_difficulty` | A channel's difficulty when its `nominal_hash_rate` is 0. |
| `minimum_difficulty`, `maximum_difficulty` | Bounds for a channel's starting difficulty, `UpdateChannel` and vardiff. Public nodes should set `maximum_difficulty`. The difficulty from which a job pays its miner caps both ([The difficulty cap](stratum.md#the-difficulty-cap)): a `minimum_difficulty` above it is not applied, with a warning logged once. |
| `miner_address` | Owns every share; `p2p=` becomes optional and must match. |
| `version_mask` | Version bits miners may roll. |
| `sv2_authority_public_key`, `sv2_authority_secret_key` | Turn on the Noise handshake for SV2. |
| `max_connections` | Concurrent Stratum V2 connections. |
| `wait_for_chain_sync` | When true, Stratum opens only once the share chain is current. |
| `donation_address` | Where donations go; any payout address of the network. Without it the node donates nothing and refuses a miner's `donation=` above 0. |
| `donation` | The donation of miners whose identity chooses none: 1% by default once `donation_address` is set. |
| `fee_address`, `fee` | The operator's fee, taken from what the donation leaves: 1% once `fee_address` is set, unless `fee` says otherwise; at most 10%. |
| `payout_level` | The payout level of miners whose identity chooses none, 1 to 7: level 5 (17,472 satoshis) by default. |
| `spend_cost` | What spending one payment costs, in satoshis, for `fee-tolerance=` and the node's level policy: 148 by default. |

Set by the operator under `[out_of_band]`:

| Setting | Effect on miners |
|---|---|
| `preset` | `balanced` by default: the node mines transactions that consensus allows but default relay refuses, for their own fee, which PPLNS splits like any other fee ([out-of-band](out-of-band/README.md)). `max_earnings` takes them for lower fees and puts more of them in a block, `careful` asks for higher fees and puts fewer in, `off` takes none ([what each asks](out-of-band/design.md#operator-experience)). Off with `template_source = "rpc_light"` too. |
| `zmqpubrawtx` | The node's raw transaction feed. When a public payment spends a coin a held transaction spends, the node drops it, sends new jobs without it and forgets the jobs that held it: at once with the feed, at the next template without it. |
| `max_payloads`, `max_check_ms` | How many held transactions one job carries, and how much check time they may add to a block, at most, in place of the preset's: 20 and one second with `balanced`, 50 and two seconds with `max_earnings`, 5 and a quarter of a second with `careful`. A transaction that takes longer by itself goes into a block alone. |
| `max_held_bytes`, `max_inputs` | Bytes of held transactions (8 MB), and inputs of a transaction, or of a package in all (500), at most. |
| `max_waiting_bytes`, `max_unchecked_bytes` | Bytes of transactions that passed but wait for room, and of those the checking node gave no verdict on yet, 8 MB each. A waiting transaction is held once there is room; one without a verdict is checked again with the next template, and one that takes longer than 10 seconds to check is refused. Those that lost a coin to a public spend are remembered beside them, up to `max_held_bytes`, in case a reorg brings it back. |
| `ordinary_fee_per_kb`, `round_trip_ms`, `bandwidth_mbit`, `hops`, `margin` | The bar: the least fee a transaction pays, its cost in orphan risk to every miner in the window, times the margin. The margin is the preset's unless it is set: 3 with `balanced`, 1.5 with `max_earnings`, 10 with `careful`. |
| `envelope_price_per_kb`, `envelope_max_claimed_bytes_per_block` | Envelopes: a commit in a block names a transaction, its size and an expiry height, and burns its price; the node takes the transaction's bytes only before the next block, and drops it once the expiry passes. The least a commit burns, per 1,000 bytes it claims (1,000 satoshis, the ordinary fee), and the bytes one block's commits may claim in all, highest burn first (8 MB). |
| `double_spend_proof_message` | When a public payment spends a P2PKH coin a transaction the node holds spends, the node sends its Bitcoin Cash node the double-spend proof of the two over `[stratum] node_p2p_address`, so the payment's receiver is warned, as when a block found on an earlier job carries the held one. The P2P message is `dsproof-beta` by default, the name BCHN, Knuth and Flowee use. Without `node_p2p_address` no proof is sent. |
| `relayer_key_path` | Optional. A file for a dedicated relayer key, for a node operator who chooses to announce transactions for other miners. This is the opt-in relayer role, never the miner's wallet key: sending from this node's own page signs a ticket line in the miner's wallet and needs no key here. On the first start with this path the node makes a new 32-byte secret key in the file (`chmod 600`) and logs its share address; point a miner's `p2p=` at that share address so the key owns shares in the last week. An existing file must hold exactly 32 raw bytes, never a wallet key export or other text. The relayer key signs this node's offers and the notes it announces for others, and earns their room from the shares of its own share address. It is a hot key: it can spend those shares and signs as that mining identity, so let only the node read the file. The node never sends the key; offers, notes and requests carry only a public key or a recovered key hash and a signature. Without it the node announces nothing for other miners, sends no offers, and still takes and passes on the pool's transactions and sends for its operator with a wallet signature. |
| `relay_swap` | On by default, and works once `relayer_key_path` is set. The node announces transactions for other miners with its relayer key, as theirs may for you: only for miners with shares in the last week, only what the node checked itself, and with at most half of what the relayer key may lose in a week. Another miner's node asks for it with a request the miner's wallet signed; on a [public node's page](out-of-band/README.md#mining-on-a-node-that-is-not-yours) a miner without a node signs a line in the wallet that owns the shares. Turning it off does not stop you from sending your own from this node with your wallet signature. |
| `relay_price`, `relay_address` | The node announces anyone's transaction whose outputs to this address come to at least this many satoshis, from another node or from a visitor of a public node's page. Off by default (0). You are paid when the transaction is mined, by the coinbase of whichever pool block mines it. A price needs `relay_address` and `relayer_key_path`, and is no smaller than an output that nodes relay (546 satoshis to most addresses): the node does not start otherwise. |

Each block's coinbase pays the miners in the PPLNS window directly; the
outputs can be spent about 17 hours later (1,000 one-minute or 100 ten-minute
Bitcoin Cash blocks). What a small miner can
expect: [small-miners.md](small-miners.md).
