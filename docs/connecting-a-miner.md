# Connecting a miner

A miner mines at a public P2Pool instance, a P2Pool node that someone else
runs, in one of two setups:

- **The public instance builds the block template**, from its operator's
  node. The miner has no node of their own, and the devices only hash.
- **The miner's own node builds it** and declares each job to the public
  instance with Stratum V2 Job Declaration. That node either speaks Stratum V2
  (Knuth) or doesn't (BCHN, BCHD).

| Who builds the block template | Stratum V2 device | Stratum V1 device |
|---|---|---|
| The public P2Pool instance (no node of my own) | Straight to the instance, or through Pickaxe (optional) | Through Pickaxe to the instance (required) |
| Your SV2-compatible node (e.g. Knuth) | Straight to Knuth, or through Pickaxe to Knuth (optional) | Through Pickaxe to Knuth (required) |
| Your non-SV2-compatible node (e.g. BCHN, BCHD) | Through Pickaxe, which declares the jobs (required) | Through Pickaxe, which declares the jobs (required) |

[Pickaxe](#pickaxe) is a miner manager and an SV2-to-SV1 translator. It sits
in front of whatever the devices mine at, the instance or Knuth. A Stratum V1
device needs it, and a Stratum V2 device may use it too. Only with BCHN or
BCHD, which speak no Stratum V2, does Pickaxe read the node and declare the
jobs itself.

Running a P2Pool node of your own beside your own node is not one of these:
see [Running P2Poolv2 on Bitcoin Cash](bch-quickstart.md). Its devices then
connect to your P2Pool node as to a public instance that builds the template.

The Help page of the instance's dashboard (`/dashboard/help`) has a settings
builder for every cell of the table:

- a Stratum V2 device straight to the instance, with no node of the miner's
  own;
- a Stratum V2 device on the miner's Knuth, with Pickaxe optional;
- a Stratum V2 device through Pickaxe, with the miner's BCHN or BCHD;
- a Stratum V1 device through Pickaxe, with no node of the miner's own or
  with the miner's own node: Knuth, BCHN or BCHD.

It asks for the miner's addresses too, and prints the settings with the
instance's host, port and authority key filled in. One click selects a command,
a config file or a single value to copy; on a phone, a long touch. The instance
puts the settings together and keeps nothing of what is typed; the miner sends
it the same addresses when it connects. A field left empty leaves a placeholder
in the settings. If the instance sets `miner_address`, the page asks for no
share owner and leaves `p2p=` out.

The WASM dashboard (`p2poolv2_web`) has the same builder, which runs in the
browser and sends nothing, but does not know whether the instance sets
`miner_address`. A Stratum V2 device through Pickaxe straight to the instance
is set up by hand, as [Pickaxe](#pickaxe) describes.

## The two addresses

Every setup needs both, in the Stratum V2 user identity
`<payout address>.<worker>,p2p=<share address>`
([Miner options](miner-options.md#stratum-v2)). With your own node, that node
or Pickaxe sends the identity to the instance.

- The **payout address** is where the miner's part of each block goes. Any
  CashAddr of the instance's network: P2PKH, P2SH or P2SH32.
- The **share address** owns the miner's shares on the share chain. It is a P2PKH
  key hash of the miner's own wallet under the share prefix (`p2pool:`,
  `tp2pool:`, `sp2pool:`, `rp2pool:`). The miner picks the key: a fresh
  receiving address of a wallet whose keys they hold, not the payout address
  and never an exchange deposit address. `p2poolv2_cli bch-share-address`
  converts such an address ([Running P2Poolv2 on Bitcoin Cash](bch-quickstart.md#2-get-your-share-address)),
  and so does the settings builder on `/dashboard/help`, which runs no script
  and sends the addresses to the instance. Neither fills it in from the payout
  address ([Share chain address format](architecture/address-format.md)).

The builder's buttons "Fill in with WizardConnect" and "Fill in with
WalletConnect" read both addresses from the miner's wallet instead. The
instance asks the wallet for its addresses and for no signature, and then ends
the connection. The page that shows them opens only in the browser whose button
was pressed, which the instance knows by a cookie. An address with shares in
the pool in the last week stays their owner; otherwise the wallet's first
receiving address is paid and its second owns the shares. A share counts for
this about 17 minutes after it was found, so a miner whose first shares are
newer types the two addresses in. After a start the instance connects no wallet
here until it has counted the week. That takes a few minutes, and longer in a
pool that finds few shares; the two addresses can be typed in at any time. A
wallet that names one address gets it for both; Cashonize names the one its
user picks while pairing over WalletConnect. With WizardConnect the instance
learns every receiving and change address of the wallet, later ones too, so on
an instance that should not know them the two addresses are better typed in.
The buttons are there while the instance's out-of-band service is on, and not
at an instance that sets `miner_address`.

Firmware that cuts a password short can send `p2p=self`, which stands for the
payout address's own key ([Miner options](miner-options.md#options)).

## The public instance builds the template

The instance picks the transactions, from its operator's node. The miner
needs no node.

### Stratum V2 device

The device needs no other software:

```
URL:  stratum2+tcp://<instance>:<sv2_port>/<authority key>
User: <payout address>.<worker>,p2p=<share address>
```

Firmware that asks for host, port and key separately takes the same three
values. The authority key is the one the instance's Help page shows. Pinning it
stops anyone between the device and the instance from taking the work. A Bitaxe
always encrypts, so it cannot mine at an instance without a key.

### Stratum V1 device

Pickaxe, on the miner's own network, translates between the device's Stratum
V1 and the instance's Stratum V2
([Stratum V1 devices through Stratum V2](miner-options.md#stratum-v1-devices-through-stratum-v2)):

```sh
pickaxe stratum-v2 serve --sv1-listen <Pickaxe computer>:3333 \
  --upstream <instance>:<sv2_port> --upstream-key <authority key> \
  --upstream-user <payout address>.<worker>,p2p=<share address>
```

The device connects to `stratum+tcp://<Pickaxe computer>:3333` with user
`<payout address>.<worker>`; Pickaxe mines under `--upstream-user`. Pickaxe
listens at an IP address, not at a name: `0.0.0.0` is every address of its
computer. At a chipnet instance the command needs `--chipnet` as well: Pickaxe
is on mainnet unless told otherwise.

## Your node builds the template

The miner's node picks the transactions, and each job is declared to the
public instance with Stratum V2 Job Declaration. The instance checks that the
coinbase pays the share chain's PPLNS outputs and credits the shares
([Job Declaration](bch-job-declaration.md)). The miner's side broadcasts any
block it finds. Declarations come in two modes:

- **Coinbase-Only** keeps the transactions on the miner's side: the instance
  sees only the coinbase. A share that found a block is paid only once that
  block is on the chain, so a withheld or invalid block earns nothing
  ([A share that found a block](sharechain/current-chain.md#a-share-that-found-a-block)),
  and an instance takes Coinbase-Only from every miner unless its operator set
  `sv2_coinbase_only = false`. It is the builder's default; the Help page of an
  instance that refuses it does not offer it.
- **Full-Template** sends the transactions too, so the instance checks the
  whole block.

Job Declaration needs the instance's authority key: an instance without one
is out of reach of this setup.

### Knuth

Knuth builds the template, declares it to the instance, and serves the
devices. One instance port serves both of Knuth's Job Declaration
connections, so both addresses and both keys are the instance's. The settings
are those of Knuth's `docs/sv2.md` (its Mining Protocol server and Job
Declaration client, k-nuth/kth#817, #832 and #834). Knuth v1.11.0 has neither
yet: it knows only the first three settings and ignores the others.

```ini
sv2.enabled                        = true
sv2.bind                           = <Knuth computer>
sv2.port                           = 8442
sv2.noise                          = true
sv2.mining.enabled                 = true
sv2.mining.address                 = <payout address>
sv2.jd.enabled                     = true
sv2.jd.mining_address              = <instance>:<sv2_port>
sv2.jd.mining_authority_public_key = <authority key>
sv2.jd.jds_address                 = <instance>:<sv2_port>
sv2.jd.jds_authority_public_key    = <authority key>
sv2.jd.user_identity               = <payout address>.<worker>,p2p=<share address>
sv2.jd.mode                        = coinbase-only
```

`sv2.bind` is an IP address too. `sv2.mining.address` is where blocks pay while
the instance can't be reached. `coinbase-only` is Knuth's default mode, and
`full-template` sends the transactions too. Knuth prints its own authority key
when it starts.

A Stratum V2 device connects to `stratum2+tcp://<Knuth computer>:8442/<Knuth key>`
with its worker name as the user.

A Stratum V1 device goes through Pickaxe, which translates and mines at Knuth.
Knuth still declares the jobs:

```sh
pickaxe stratum-v2 serve --sv1-listen <Pickaxe computer>:3333 \
  --upstream <Knuth computer>:8442 --upstream-key <Knuth key> \
  --upstream-user <worker>
```

With Knuth on Pickaxe's computer, `sv2.bind` and the upstream are
`127.0.0.1`.

### BCHN or BCHD

These speak no Stratum V2, so Pickaxe reads the node and declares the jobs
itself (`--job-declaration`, Pickaxe's
[job-declaration.md](https://github.com/CyberAshven/pickaxe-miner/blob/dev/docs/job-declaration.md)).
Save the node in Pickaxe's setup (`pickaxe`) first, as for solo mining.
Pickaxe finds a local BCHN by its cookie. Stratum V1 devices connect on
`--sv1-listen`, Stratum V2 devices on `--listen`:

```sh
pickaxe stratum-v2 serve --sv1-listen <Pickaxe computer>:3333 \
  --upstream <instance>:<sv2_port> --upstream-key <authority key> \
  --upstream-user <payout address>.<worker>,p2p=<share address> \
  --job-declaration coinbase
```

`--job-declaration full` is the Full-Template mode. With no
`--p2pool-prepare-api`, Pickaxe asks the instance for the payout outputs on
the Job Declaration connection itself (`0x5052`,
[P2Pool payouts for standard SV2 Job Declaration clients](architecture/sv2-payout-extension.md)),
so it needs no API login on the instance.

## Pickaxe

Pickaxe manages the devices on the miner's network and translates for the
Stratum V1 ones. It needs the authority key of whatever it mines at: the
instance's, or Knuth's.

- **Required** for Stratum V1 devices, and with BCHN or BCHD.
- **Optional** for Stratum V2 devices, in front of the instance or Knuth. The
  command is the Stratum V1 one with `--listen <Pickaxe computer>:3336` in
  place of `--sv1-listen`. The device then connects to
  `stratum2+tcp://<Pickaxe computer>:3336/<Pickaxe key>`. Pickaxe's own key is
  on its dashboard (`i`, Connection info).
