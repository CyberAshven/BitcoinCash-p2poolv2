[![Rust CI](https://github.com/CyberAshven/BitcoinCash-p2poolv2/actions/workflows/rust.yml/badge.svg?branch=alpha)](https://github.com/CyberAshven/BitcoinCash-p2poolv2/actions/workflows/rust.yml)
[![Docs](https://github.com/CyberAshven/BitcoinCash-p2poolv2/actions/workflows/docs.yml/badge.svg?branch=alpha)](https://github.com/CyberAshven/BitcoinCash-p2poolv2/actions/workflows/docs.yml)
[![License: AGPL-3.0](https://img.shields.io/badge/license-AGPL--3.0-blue.svg)](#license)
[![Sponsor with BCH](https://img.shields.io/badge/sponsor-BCH-0ac18e.svg)](#sponsor)

# P2Poolv2 for Bitcoin Cash

**Mission:** Replace pool operators with miners

P2Poolv2 for Bitcoin Cash is a peer-to-peer Bitcoin Cash mining pool where
miners coordinate directly and verify their rewards without a pool operator.

1. Share chain with uncles: all your work is accounted for.
2. Every miner paid in the coinbase: no custody, nothing to sign before a
   miner owns its payout.
3. Share trading: sell a share's payout for BCH with a hash time locked
   contract.
4. Your node, or none: mine with BCHN, BCHD or Knuth building your own
   templates, or with no node at all at a public P2Pool instance.

## Ways to mine

A P2Pool node speaks Stratum V2. What sits between your devices and
the node depends on what they speak and who builds the block template:

- **Stratum V2 devices, no node of your own:** straight to the P2Pool node.
- **Stratum V1 devices:** through a translator proxy on your side that takes
  their Stratum V1 connections and opens Stratum V2 channels to the node:
  [Pickaxe](https://github.com/CyberAshven/pickaxe-miner), built on the
  Stratum V2 reference implementation's crates, or the reference
  implementation's own Translator Proxy.
- **Your own Knuth builds the templates:** Knuth speaks Stratum V2 natively,
  so it needs no Pickaxe:
  - Stratum V2 devices connect straight to Knuth, encrypted with Noise
    under Knuth's own authority key.
  - You choose the transactions: Knuth builds every template from your own
    mempool and declares each job to the P2Pool node with Job Declaration.
  - Coinbase-Only, Knuth's default, keeps your transactions on your side:
    the P2Pool node sees only the coinbase. Full-Template sends them too.
  - While the P2Pool node cannot be reached, Knuth keeps mining and its
    blocks pay your own address (`sv2.mining.address`).
  - Beside a P2Pool node it is also a Template Provider
    (`template_source = "sv2"`) that pushes each new template over
    Stratum V2.
  - Stratum V1 devices need only a translator proxy in front of Knuth.
- **Your own BCHN or BCHD builds the templates:** they speak no Stratum V2,
  so Pickaxe reads the node and declares the jobs.
- **A P2Pool node of your own:** it takes templates from BCHN or BCHD over
  RPC, or over Stratum V2 from a Template Provider: Knuth,
  [bchn-sv2-bridge](https://github.com/danhaus93-ops/bchn-sv2-bridge) or
  Pickaxe (`pickaxe stratum-v2 serve --tp-listen`).

The Help page of a P2Pool node's dashboard has a settings generator: pick
what your device speaks and who builds the block template (that node, your
Knuth, or your BCHN or BCHD), type your addresses, and it prints the
settings with the node's host, port and authority key filled in, each block
one click away from being copied. The node keeps nothing of what is typed
there.

The same settings by hand, from
[docs/connecting-a-miner.md](docs/connecting-a-miner.md):

```sh
# SV2 device, no node of your own
#   URL:  stratum2+tcp://<node>:3336/<authority key>
#   User: <payout address>.<worker>,p2p=<share address>

# SV1 device through Pickaxe, no node of your own
pickaxe stratum-v2 serve --sv1-listen <Pickaxe computer>:3333 \
  --upstream <node>:3336 --upstream-key <authority key> \
  --upstream-user <payout address>.<worker>,p2p=<share address>

# SV1 device through Pickaxe to your Knuth (Knuth declares the jobs)
pickaxe stratum-v2 serve --sv1-listen <Pickaxe computer>:3333 \
  --upstream <Knuth computer>:8442 --upstream-key <Knuth key> \
  --upstream-user <worker>

# Your BCHN or BCHD: Pickaxe declares the jobs
pickaxe stratum-v2 serve --sv1-listen <Pickaxe computer>:3333 \
  --upstream <node>:3336 --upstream-key <authority key> \
  --upstream-user <payout address>.<worker>,p2p=<share address> \
  --job-declaration coinbase
```

Knuth settings for Job Declaration are in
[docs/connecting-a-miner.md](docs/connecting-a-miner.md#knuth), and a P2Pool
node of your own beside BCHN, BCHD or Knuth in
[docs/bch-quickstart.md](docs/bch-quickstart.md).

Status: **alpha.** The pool runs on chipnet; mainnet has not started, and
starts after the 2027-05-15 12:00 UTC one-minute block upgrade (median
time past 1810382400). Try it on regtest or chipnet first.

## One node on every network

A node serves peers on all of these at once, under one peer ID. Time until two
nodes were connected, on the real networks:

| IPv4 | IPv6 | Tor | I2P | Yggdrasil | Freedom Names |
|---|---|---|---|---|---|
| 0.5 s | 0.5 s | 6.2 s | 25.6 s | 0.2 s | 0.3 s |

It finds peers through DNS, Nostr, addresses built into it, other peers and
the peers it saved, and each way works without the others. See
[the results and what was not tested](docs/network-results.md), and
[settings to copy](docs/private-networking.md).

## Decisions in short

The full list, with reasons, is in [docs/bch-plan.md](docs/bch-plan.md),
"Decisions so far".

- **Payouts in the coinbase,** no ledger and no custody. PPLNS over a
  window of three Bitcoin Cash blocks of work (by the paying block's own
  difficulty), at most 120,960 shares; a share counts once 100 shares
  deep. Uncles are paid 9/10 of their difficulty.

- **One share chain.** Its share target ceiling, difficulty about 4.5,
  is the former mini chain's, so small miners still find shares. A big
  miner gets shares up to 64 times harder (the difficulty band), so it
  makes fewer of them and the minimum stays low for everyone else.

- **Mainnet and chipnet run the same rules;** only the network setting
  differs. Share-chain rules never fork Bitcoin Cash itself.

- **Donation and fee.** Each node donates 1% of the blocks it finds to
  the project by default (`donation`, 0 opts out); a public pool may add
  its own `fee` (1% unless set). The share chain caps each at 10%.

- **Bitcoin Cash rules:** CashAddr payouts, P2PKH share owners,
  canonical transaction order, BCH's ASERT anchored at each share's
  parent for share difficulty.

- **Stratum V2 only:** Noise encryption, standard and extended
  channels, both Job Declaration modes, templates from a Template
  Provider. The node serves no Stratum V1 on any network: older
  firmware mines through a translator on the miners' own network.

- **Share trading on Bitcoin Cash:** a share's payout right can be sold
  for BCH through a hash time locked contract. No Lightning.

- **All code is Rust,** including the dashboard; CSS and HTML for
  styling only.

## Quick start with BCHN

The full guide is [docs/bch-quickstart.md](docs/bch-quickstart.md);
hardware, disk and ports are in
[docs/requirements.md](docs/requirements.md).

1.  Run BCHN, synced, with in `bitcoin.conf`:

    ```ini
    server=1
    rpcuser=p2pool
    rpcpassword=<a long random password>
    zmqpubhashblock=tcp://127.0.0.1:28332
    percentblockmaxsize=100
    ```

    `percentblockmaxsize=100` lets BCHN fill blocks to the limit (its
    mainnet default is 50%): when the mempool holds more than half a
    block, your blocks carry more fees, and the node drops the cheapest
    transactions to fit its coinbase.

    On regtest add `allowunconnectedmining=1`: BCHN serves no templates
    without peers otherwise.

2.  Make a share address from a P2PKH receiving address of your own
    wallet, ideally not your payout address. The command takes an
    address, never a key:

    ```shell
    p2poolv2_cli bch-share-address --network chipnet bchtest:qq...
    # tp2pool:qq...
    ```

3.  Copy `config.sample.toml`, a Bitcoin Cash chipnet node, and set
    under `[stratum]` your own addresses (and the network, for mainnet):

    ```toml
    bitcoin_cash_network = "chipnet"     # or "mainnet", "scalenet", "regtest"
    miner_address = "tp2pool:qq..."      # optional: owns every share this node mines
    bootstrap_address = "bchtest:qq..."
    zmqpubhashblock = "tcp://127.0.0.1:28332"
    ```

    Point `[bitcoinrpc]` at BCHN (`http://127.0.0.1:48332` on chipnet,
    `8332` on mainnet). The node finds share chain peers through its
    network's DNS seed and Nostr; `[network] dial_peers` adds peers of
    your own. It serves peers over IPv4, IPv6, Tor, I2P and Yggdrasil at
    once ([Private networking](docs/private-networking.md)).
    `config-bitcoin.sample.toml` is upstream's Bitcoin sample.

4.  Run `p2poolv2 --config config.toml` and open
    <http://127.0.0.1:46884/dashboard>, which says from the first second
    whether the node is in order. Point miners at its Stratum V2 port,
    3336.

## Install a release

Download the archive for your platform (Linux x64 or ARM64, Apple
Silicon macOS, or Windows x64) and `config.sample.toml` from the
[releases
page](https://github.com/CyberAshven/BitcoinCash-p2poolv2/releases), and
check the archive against its `.sha256` file. On Linux and macOS the
installer does both:

```shell
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/CyberAshven/BitcoinCash-p2poolv2/releases/download/v0.0.1-alpha/p2poolv2_node-installer.sh | sh
curl --proto '=https' --tlsv1.2 -LsSf -o config.toml https://github.com/CyberAshven/BitcoinCash-p2poolv2/releases/download/v0.0.1-alpha/config.sample.toml
```

The installer puts `p2poolv2` and `p2poolv2_cli` in your PATH and prints
where. The `v0.0.1-alpha` release is refreshed in place until the beta,
so download it again to update. The node logs its version with the commit
it was built from, such as `P2Poolv2 0.0.1-alpha+0123456789ab`, and its
share chain line, at start; peers on the same share chain log the same
line. A peer whose dial fails with a Noise `decrypt error` most likely runs
other share-chain rules: compare those two lines.

Every release also carries `SHA256SUMS.txt`, which lists the checksum of
each release file, and `SHA256SUMS.txt.sigstore.json`, its signature. The
`release-sign.yml` workflow on `main` signs it without a stored key, so
the signature proves which workflow made it. To check the signature, run
this next to the downloaded files:

```shell
cosign verify-blob SHA256SUMS.txt --bundle SHA256SUMS.txt.sigstore.json --certificate-identity https://github.com/CyberAshven/BitcoinCash-p2poolv2/.github/workflows/release-sign.yml@refs/heads/main --certificate-oidc-issuer https://token.actions.githubusercontent.com
```

Then check your archive against the signed list:

```shell
sha256sum -c --ignore-missing SHA256SUMS.txt
```

As an alternative to cosign, check the GitHub attestation of your
archive. The attestation covers each file listed in `SHA256SUMS.txt`, not
the list itself, so name the archive you downloaded in place of
`<archive>`:

```shell
gh attestation verify <archive> --repo CyberAshven/BitcoinCash-p2poolv2 --cert-identity https://github.com/CyberAshven/BitcoinCash-p2poolv2/.github/workflows/release-sign.yml@refs/heads/main --deny-self-hosted-runners
```

`--cert-identity` accepts only the signing workflow on `main`, and
`--deny-self-hosted-runners` rejects an attestation made outside a
GitHub-hosted runner.

The release also carries `release.json`, which names the share-chain
store format of the release.

## Docker

The image is `ghcr.io/cyberashven/bitcoincash-p2poolv2` (`latest` or a
release tag, Linux amd64 and arm64). Its default config is
[config-docker.sample.toml](config-docker.sample.toml), a regtest node.

[docker/README.adoc](docker/README.adoc) runs BCHN and a node together
with Docker Compose, on regtest, chipnet or mainnet. On regtest the
stack also mines, with a CPU miner written in Rust:

```shell
just setup-dev
cd docker
docker compose up -d --build
```

[ansible/README.adoc](ansible/README.adoc) deploys nodes, nginx,
Prometheus and Grafana to Debian and Ubuntu hosts.

## Mining

Every option, with examples, is in
[docs/miner-options.md](docs/miner-options.md).

Stratum V2: miners connect to `<node>:<sv2_port>` with `user_identity`
set to `<payout CashAddr>.<worker>,p2p=<share address>` and pin the
node's authority public key (set the authority keys on the node for
Noise).

Miners connect over Stratum V2 only, on every network: Stratum V1 is
plain text and leaves the miner no say in the block, so the node has no
Stratum V1 port. Stratum V1 devices mine through a translator on the
miner's side, such as [Pickaxe](https://github.com/CyberAshven/pickaxe-miner).

How often a small miner finds shares and gets paid on the share chain
is in [docs/small-miners.md](docs/small-miners.md).

## Dashboards

- **Built-in dashboard:** every node serves
  `http://<api hostname>:<api port>/dashboard`,
  rendered in Rust with no scripts: whether the node is in order and
  how far its sync has come, from the first second it runs, then pool,
  node and network hashrate, found blocks, the newest shares, per-miner
  pages
  (`/dashboard/miner?address=` takes a payout or share address),
  "Give shares away", which moves shares to another address with a
  signature from your own wallet
  ([signed lines](docs/sharechain/signed-lines.md)), and
  "Get a transaction mined" for transactions that nodes do not pass on
  ([docs/out-of-band](docs/out-of-band/README.md)). With
  `auth_user` set it asks for the API login; set
  `public_dashboard = true` for a public node, where visitors can use
  both pages too.

- **Your own frontend:** `web_root` under `[api]` serves a static build
  that reads the JSON API. `p2poolv2_web` is one, in Rust compiled to
  WebAssembly; see [p2poolv2_web/README.md](p2poolv2_web/README.md).

- **Grafana:** the dashboards in `prometheus/grafana/` read the node's
  `/metrics`. Found blocks link to a Bitcoin Cash explorer for the
  node's network. Run them with
  `docker compose -f docker/docker-compose.metrics.yml up -d` or the
  Ansible `monitoring_p2poolv2` role.

## Terminal UI

`p2poolv2_tui` is a terminal UI for a Bitcoin Cash node and the BCHN it
mines on, ported from upstream's [PDM](https://github.com/p2poolv2/pdm):
BCHN's chain, peers and mempool, the node's shares, miners, found blocks
and peers with a live feed, and an editor for the node's `config.toml`.
Point it at that file and it reads the API, BCHN and the network from
it:

```shell
cargo build --release -p p2poolv2_tui
./target/release/p2poolv2_tui --config config.toml
```

See [p2poolv2_tui/README.md](./p2poolv2_tui/README.md).

## Share trading

A share's coinbase output on the share chain carries the right to its
PPLNS payouts. A miner can sell that right for BCH, and a market maker
can buy it, through a hash time locked contract on each chain, signed
offline with `p2poolv2_cli bch-trade`. Nodes relay and mine share
transactions, and each block pays every window share's weight to whoever
holds its right. See
[docs/atomic-swap/bch-share-trading.md](docs/atomic-swap/bch-share-trading.md).

## Run as a systemd service

Use [p2poolv2@.service](./p2poolv2@.service), one instance per network:

1.  Point the service file at your binaries (`which p2poolv2`).

2.  Create a `p2poolv2` user and group.

3.  Create `/var/lib/p2poolv2`, `/var/log/p2poolv2` and `/etc/p2poolv2/`
    for that user, with one config per instance.

```shell
sudo systemctl daemon-reload
sudo systemctl enable --now p2poolv2@chipnet
```

## Build from source

MSRV 1.89, Rust 2024 edition.

1.  Install Rust from [rustup](https://rustup.rs/) and
    [just](https://github.com/casey/just?tab=readme-ov-file#installation),
    and what RocksDB and the TLS library are compiled with. On Debian or
    Ubuntu, as in `docker/p2poolv2/Dockerfile`:
    `sudo apt-get install build-essential clang cmake git`

2.  `git clone https://github.com/CyberAshven/BitcoinCash-p2poolv2.git`

3.  `just build-release`

`just test` runs the tests; `just preflight` adds lint and format
checks.

## Documentation

- The docs site is built with
  [mdBook](https://rust-lang.github.io/mdBook/) from [docs/](docs/):
  `mdbook build docs` writes it to `target/book`.

- [website/](website/README.md) is the landing page, HTML and CSS only,
  styled by the dashboard's own stylesheets, fonts and logo. The `Docs`
  workflow publishes it to GitHub Pages with the book under `docs/`,
  once the repository variable `DOCS_PAGES` is `true`.

- [Running on Bitcoin Cash](docs/bch-quickstart.md),
  [requirements](docs/requirements.md), [miner
  options](docs/miner-options.md), [small miners](docs/small-miners.md),
  [known attacks and threat model](docs/known-attacks.md).

- [Plan and decisions](docs/bch-plan.md), [design
  checks](docs/bch-design.md), [Job
  Declaration](docs/bch-job-declaration.md),
  [architecture](docs/architecture/).

- [API](p2poolv2_api/README.md) and [CLI](p2poolv2_cli/README.md).

- [Developer tools](docs/tooling.md) and [simulation](docs/simulation/):
  `cargo sim nightly` runs a swarm of nodes with simulated hashrate to
  check P2P sync and the share DAG.

- [AGENTS.md](AGENTS.md) for contributors and coding agents.

## Sponsor

P2Poolv2 for Bitcoin Cash is free, open-source software. Donations keep
its development going. Send BCH, or CashTokens, to the project's
donation address. The sample configs set it as `donation_address`, so a
node that keeps them donates 1% of each share's part there; an operator may
change or remove it, and a miner may choose their own donation (see
[miner options](docs/miner-options.md)):

- BCH: `bitcoincash:qq7zv4hntp8rfx55eryvtwu2znhn8j33c5arwcggwq`

- CashTokens-aware, the same key:
  `bitcoincash:zq7zv4hntp8rfx55eryvtwu2znhn8j33c56faxxw3n`

The landing page's [donate
section](https://cyberashven.github.io/BitcoinCash-p2poolv2/#donate)
shows both with QR codes and Open in wallet links, and GitHub's Sponsor
button ([.github/FUNDING.yml](.github/FUNDING.yml)) links there.

## License

The fork, as distributed, is licensed under the GNU Affero General
Public License, version 3 or later (AGPL-3.0-or-later, [LICENSE](LICENSE)):
see decision 13 in [docs/bch-plan.md](docs/bch-plan.md). Every crate's
`Cargo.toml` says so, and the fork's own files carry the
`AGPL-3.0-or-later` SPDX header.

Files that come from upstream P2Poolv2, or hold code its contributors
gave under upstream's terms, keep their notices: either the Apache
License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE)) or the MIT
license ([LICENSE-MIT](LICENSE-MIT)), at your option. Their SPDX header
says `MIT OR Apache-2.0`.

`p2poolv2_tui`, ported from upstream's PDM, is AGPL-3.0-or-later as PDM
is ([p2poolv2_tui/LICENSE](p2poolv2_tui/LICENSE)).
