# Connecting a miner

A miner joins a P2Pool node in one of five ways. Two questions pick the way:
does the device speak Stratum V2 or only Stratum V1, and who builds the block
template, the P2Pool node or a node of the miner's own.

| | The P2Pool node builds the template | Your own node builds the template |
|---|---|---|
| **Stratum V2 device** | 1. Straight to the P2Pool node<br>2. Through Pickaxe | 4. Through your Knuth (recommended)<br>5. Through Pickaxe with your node's templates |
| **Stratum V1 device** | 3. Through Pickaxe | 5. Through Pickaxe with your node's templates |

The Help page of the node's interactive dashboard (`p2poolv2_web`) has a
settings builder. It asks the same two questions plus the miner's addresses,
and prints the settings for the matching way with that node's host, port and
authority key filled in. It runs in the browser: nothing typed there is sent to
the node.

## The two addresses

Every way needs both, in the Stratum V2 user identity
`<payout address>.<worker>,p2p=<share address>`
([Miner options](miner-options.md#stratum-v2)).

- The **payout address** is where the miner's part of each block goes. Any
  CashAddr of the node's network: P2PKH, P2SH or P2SH32.
- The **share address** owns the miner's shares on the share chain. It is a P2PKH
  key hash of the miner's own wallet under the share prefix (`p2pool:`,
  `tp2pool:`, `sp2pool:`, `rp2pool:`). The miner picks the key: a fresh
  receiving address of a wallet whose keys they hold, not the payout address
  and never an exchange deposit address. `p2poolv2_cli bch-share-address`
  converts such an address ([Running P2Poolv2 on Bitcoin Cash](bch-quickstart.md#2-get-your-share-address)),
  and so does the settings builder. Neither ever fills it in from the payout
  address ([Share chain address format](architecture/address-format.md)).

## Who builds the template

When the P2Pool node builds the template (ways 1 to 3), it picks the
transactions and the miner only hashes. This needs no node on the miner's
side.

When the miner's own node builds it (ways 4 and 5), the node picks the
transactions and declares the job to the P2Pool node with Stratum V2 Job
Declaration. The P2Pool node checks that the coinbase pays the share chain's
PPLNS outputs and credits the shares
([Job Declaration](bch-job-declaration.md)). The miner's node broadcasts any
block it finds. Declarations come in two modes:

- **Full-Template** sends the transactions too, so the P2Pool node checks the
  whole block. Every P2Pool node takes it.
- **Coinbase-Only** keeps the transactions on the miner's side. A declarator
  whose block the node can't see could withhold it, so a P2Pool node takes
  Coinbase-Only only from the addresses in its `sv2_coinbase_only_from`
  (by default only its own computer). At someone else's node, the operator
  adds the miner's address first.

## 1. Stratum V2 device, straight to the P2Pool node

The device needs no other software:

```
URL:  stratum2+tcp://<node>:<sv2_port>/<authority key>
User: <payout address>.<worker>,p2p=<share address>
```

Firmware that asks for host, port and key separately takes the same three
values. The authority key is the one the node's Help page shows. Pinning it
stops anyone between the device and the node from taking the work.

## 2. Stratum V2 device, through Pickaxe

Possible, but it adds nothing to way 1 unless Pickaxe is already running for
other devices. Pickaxe's own key is on its dashboard (`i`, Connection info).

```sh
pickaxe stratum-v2 serve --listen <Pickaxe computer>:3336 \
  --upstream <node>:<sv2_port> --upstream-key <authority key> \
  --upstream-user <payout address>.<worker>,p2p=<share address>
```

The device connects to `stratum2+tcp://<Pickaxe computer>:3336/<Pickaxe key>`.

## 3. Stratum V1 device, through Pickaxe

A Stratum V1 device always goes through a translator on its own network.
Pickaxe takes its Stratum V1 connection and mines at the node over Stratum V2
([Stratum V1 devices through Stratum V2](miner-options.md#stratum-v1-devices-through-stratum-v2)):

```sh
pickaxe stratum-v2 serve --sv1-listen <Pickaxe computer>:3333 \
  --upstream <node>:<sv2_port> --upstream-key <authority key> \
  --upstream-user <payout address>.<worker>,p2p=<share address>
```

The device connects to `stratum+tcp://<Pickaxe computer>:3333` with user
`<payout address>.<worker>`; Pickaxe mines under `--upstream-user`.

## 4. Stratum V2 device, through your Knuth

The best way for a miner with a node: the devices mine on the miner's own
Knuth, which builds the template and declares it to the P2Pool node. One
P2Pool port serves both of Knuth's connections, so both addresses and both
keys are the P2Pool node's. The settings are those of Knuth's `docs/sv2.md`
(its Mining Protocol server and Job Declaration client, k-nuth/kth#817, #832
and #834):

```ini
sv2.enabled                        = true
sv2.bind                           = <Knuth computer>
sv2.port                           = 8442
sv2.noise                          = true
sv2.mining.enabled                 = true
sv2.mining.address                 = <payout address>
sv2.jd.enabled                     = true
sv2.jd.mining_address              = <node>:<sv2_port>
sv2.jd.mining_authority_public_key = <authority key>
sv2.jd.jds_address                 = <node>:<sv2_port>
sv2.jd.jds_authority_public_key    = <authority key>
sv2.jd.user_identity               = <payout address>.<worker>,p2p=<share address>
sv2.jd.mode                        = full-template
```

`sv2.mining.address` is where blocks pay while the P2Pool node can't be
reached. Knuth prints its own authority key when it starts, and the devices
connect to `stratum2+tcp://<Knuth computer>:8442/<Knuth key>`. `coinbase-only`
is Knuth's default mode, for a P2Pool node that lists the Knuth computer's
address.

## 5. Through Pickaxe with your node's templates

Pickaxe takes the templates from the miner's node and declares them itself
(`--job-declaration`, Pickaxe's
[job-declaration.md](https://github.com/CyberAshven/pickaxe-miner/blob/dev/docs/job-declaration.md)).
It serves Stratum V1 devices on `--sv1-listen` and Stratum V2 devices on
`--listen`, as in ways 2 and 3:

```sh
pickaxe stratum-v2 serve --sv1-listen <Pickaxe computer>:3333 \
  --upstream <node>:<sv2_port> --upstream-key <authority key> \
  --upstream-user <payout address>.<worker>,p2p=<share address> \
  --job-declaration full
```

- **BCHN or BCHD:** save the node in Pickaxe's setup (`pickaxe`) first, as for
  solo mining. Pickaxe finds a local BCHN by its cookie.
- **Knuth:** Knuth serves its templates to Pickaxe as a Template Provider.
  Add `--template-provider sv2tp://127.0.0.1:8442` with Knuth on the same
  computer (`sv2.enabled = true`), or
  `sv2tp://<Knuth computer>:8442/<Knuth key>` with `sv2.noise = true` on
  another one.

`--job-declaration coinbase` is the Coinbase-Only mode. With no
`--p2pool-prepare-api`, Pickaxe asks the P2Pool node for the payout outputs on
the Job Declaration connection itself (`0x5052`,
[P2Pool payouts for standard SV2 Job Declaration clients](architecture/sv2-payout-extension.md)),
so it needs no API login on the node.
