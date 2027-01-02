# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

Share-chain rule changes on Bitcoin Cash, listed under Breaking, are flag
days: every node upgrades together and starts from a fresh share-chain store
(delete the store directory and restart; keep `payout_trees/` beside it,
which carries the payout trees still waiting). Before deleting the store,
check that `payout_trees/` holds a `<coinbase txid>.tree` file for every tree
the old node lists at `/payout_trees` as not executed, then stop the node and
check that its log shows no `Failed to save the payout tree` line after that
check. A missing file or such a line means a copy failed, so keep the old
store until that tree is executed. Each changes a segment of the Bitcoin Cash
protocol string, so nodes on different rules do not peer. Bitcoin Cash
consensus is unchanged: the pool's blocks are ordinary Bitcoin Cash blocks.
`docs/sharechain/rule-history.md` lists every segment, store format and
genesis re-pin.

### Added

- A share may limit the length of its own coinbase, for a
  miner whose device cannot read a longer one (#428). A Stratum V1 device
  takes the whole coinbase of a job, and an Avalon Nano 3 silently skips one
  of more than 6,144 bytes, about 165 miners; a pool of such devices stands
  still once the payout list is longer. A miner names what it can read with
  `max-coinbase=<bytes>` in its login. Its jobs then pay the smallest miners
  directly as far as they fit and the others through the payout tree, as a
  token share does; everybody is paid what it earned. While the coinbase is
  shorter than that, and for miners without the option, nothing changes.
  - It is a share-chain rule (`coinbase-limit`, under Breaking). The limit
    takes the five free bits of the header's payout level byte, so a share
    without one encodes as before. `docs/porting/` has the rule and its
    vectors.
  - A Job Declaration client sets it with the same option in its
    `AllocateMiningJobToken` identity.
- The node says when a miner works on an old job (#428). A device that cannot
  read a job goes on with the last one it could, and nothing showed it: its
  work was accepted for a while, soon counted for nothing and was then
  refused, and the figure for refused shares stayed at 0. Two minutes after
  the chain moved on the node logs a warning, and the Miners page and
  `/miners` (`on_old_jobs`) show it with the worker until it takes up a new
  job. Where `max-coinbase=` can help, they name the size of the newest
  coinbase. `shares_rejected_total` now counts every refused submission, not only
  one below the miner's difficulty.
- What wallets need to show and own shares, stage 1 of #175. No share-chain
  rule or store format change:
  - `GET /chain_info` says which share chain the node is on: `base_chain`,
    `network`, `genesis_tag`, `rule_tag` and `protocol_string` beside
    `genesis_blockhash`. A share address names the network and not the pool.
  - `GET /share_utxos` lists the share outputs that carry an address's payout
    rights, or shows one output by its outpoint: its units, when it can be
    spent, whether it is spent or locked in a sale, who holds the right, the
    address a found block pays, the share's work and whether the window pays
    for it now.
  - `GET /share_address` gives the share address of a wallet's address and the
    miner's login, and so does the settings builder on `/dashboard/help`, which
    runs no script. The builder can also read the addresses from a wallet
    connected over WizardConnect or WalletConnect, on a node whose out-of-band
    service is on.
  - `p2p=self` on Bitcoin Cash stands for the share address of the payout
    address's own key, for firmware that cuts a password short. The payout
    address has to be P2PKH, and leaving `p2p=` out never means it.
- The line a miner signs for an out-of-band transaction names the share
  chain (part of #175): `P2Pool BCH <network> (<genesis tag>): ...`, so a
  signature for one pool is worth nothing on another with the same share key.
  P2P message version 3: nodes on it trade out-of-band messages only with each
  other. Nodes on version 2 keep peering and pass on shares as before, but
  need the update to see out-of-band transactions again. A line signed before
  the update has to be signed again. `p2poolv2_cli out-of-band sign-note` takes
  `--genesis` for another share chain. No share-chain rule or store format
  change.
- The owner of shares moves them by signing a line of text in
  their own wallet, stage 2 of #175. No Bitcoin Cash wallet signs a share
  transaction, so until now the key had to leave the wallet. Many wallets sign a
  message, though, and that is enough now. The line begins like this:
  `P2Pool BCH mainnet (e51d6c0a): give 3 of my shares to p2pool:q...`
  Its signature gives shares away, locks them for a buyer, claims them or takes
  them back. The line names every share by its height, and each keeps that
  height when it moves.
  `p2poolv2_cli bch-trade line` prints the line to sign and, with the wallet's
  signature, the transaction (`docs/sharechain/signed-lines.md`).
  - It is a share-chain rule (`signed-lines`, under Breaking).
  - A signature of a text can move shares. Read a line before you sign it. The
    pages that show a line to sign for an out-of-band transaction name the
    words of the lines that move shares.
  - `docs/porting/` has the rule and its vectors.
- "Give shares away", a page of the dashboard (`/dashboard/give`, part of #175):
  tick shares, name who gets them, sign the line that the node writes in your own
  wallet, and paste the signature. It runs no script and never sees a key. The
  miner page and the help lead to it. On a public node it needs no login, because
  the signature is all that moves a share; visitors together may send one
  transaction a second, 20 at once. A wallet cannot be connected to it yet.
- The WASM dashboard polls its overview panels on the 30-second timer and
  its visible chart tab on a 60-second timer, so hidden chart resources are
  not fetched. `/sharechain` is polled only on the Sharechain tab,
  `/hashrate` only on the Hashrate tab, and the chart's found-block window
  aggregates are polled separately from the Blocks panel; `GET /kpi` also
  reports `block_interval_secs` so the Blocks donut does not need
  `/hashrate`. KPI tiles and panels still refresh every 30 seconds. No
  share-chain rule or store schema change.
- The WASM dashboard's overview KPI tiles read one small `GET /kpi`
  response of fixed-size scalars (hashrate, miner counts, chain tip and
  found-block totals) instead of deriving them from `/hashrate`, `/miners`,
  `/chain_info` and `/found_blocks/summary`, and the overview stops polling
  `/miners` and `/chain_info`. Values keep the overview's fallbacks, and the
  local rate carries its sample time and window so the browser can age it.
  Public like `/hashrate`. No share-chain rule or store schema change.
- The WASM dashboard no longer downloads the full found-block history on
  every poll. `GET /found_blocks/summary` returns one page of found blocks
  with the effort averages and optional chart and tag counts for a window,
  `GET /found_block?hash=` returns one accepted found block, and
  `GET /found_block_shares?hashes=` answers which shares carry an accepted
  find. `/found_blocks` keeps its array shape for the TUI and older callers.
  The node reads the blocks of the page and the window and each block's
  coinbase tag once, and works the averages out once per find. No share-chain
  rule or store schema change.
- The WASM dashboard shows what each payee in the PPLNS window would earn if
  a block were found now: a Payouts card with the five biggest payees and a
  page with all of them, from the new `GET /payouts?page=`. Donation and fee
  recipients are listed as payees. No share-chain rule or store schema
  change.
- On Bitcoin Cash `/miner` now takes each share's own donation and fee off
  its weight, as the payout does, so `payout_fraction` (also shown for the
  miners in `/miners`) and the expected income match what a miner is paid.
  Weights in a window with such a cut are in units of `1 / 10^8` of the
  earlier ones, and an address that receives a donation or fee has no payout
  level, because it is never drawn. `weight_scale` in `window`, new in `/miner`
  and `/payouts`, says which unit applies: `100000000` with such a cut, `1`
  without.
- Per-job credit target simulation tables in `p2poolv2_payout_sim` (part of
  #374): adds `credit-target`, `credit-target-budget`,
  `credit-target-refusing`, and `credit-target-weak-depth`, a
  `--credit-target` option on `payout-sim run`, and `ClassWeakOutcome` so
  non-carrying shares are counted directly when estimating includer cuts.
  Compares today's single weak target, adopted asks (v4), and per-job credit
  targets across miner mixes, scale, `INCLUDER_CUT`, share races, and
  `WEAK_DEPTH`. No share-chain rule, P2P message, or store format change.
- A closer look at the overview's chart, without a script: a click on it opens
  the next shorter range around that moment, from a month down to an hour, and
  links under it lead to the time before and after. There, Hour, Day, Week and
  Month show less or more around the same moment, and Now leads back. The time
  is part of the page's address (`until=<unix seconds>` beside `range=`), so a
  link to it can be sent on; the node keeps its samples for 30 days. A page
  that shows the past does not reload.
- The WASM dashboard's Blocks chart on the node's own overview: who found the
  Bitcoin Cash blocks of the time on show, by operator and by node software.
  The node counts the network's blocks from its own headers. The WASM
  dashboard estimates them, and its note now says so. Both say what the inner
  ring shows. On a phone, both list the operators and their node software
  under the ring, where the names beside it were too small to read, and the
  lines to the names no longer run into each other. The crate `p2poolv2_chart`
  counts the blocks and lays out the ring for both.
- A click on a hash or an address on a block's, a share's or a miner's page
  selects all of it, to copy, unless it is a link.
- The node's pages by keyboard and by screen reader: a link or a button shows a
  clear ring when the keyboard is on it, in both dashboards, the first stop of
  a page that reloads turns the reload off, and the overview's chart is read
  out in a few sentences instead of its eighty tooltips. In a high-contrast
  mode the charts keep the colours that tell their lines apart.
- Node status on the dashboard: whether the Bitcoin Cash node, the share chain,
  the P2Pool peers and mining are in order, how far a sync has come or that it
  is stuck, whether the clock is wrong, and what to do about it. The overview
  opens with it as soon as one of them needs a look, and has it below the chart
  while all is well.
  `GET /node_status` gives the same as JSON. The dashboard is there from the
  first second: while the node waits for its Bitcoin Cash node to answer or to
  sync, every page shows that status and loads again every 5 seconds, and
  every other route, `/health` included, answers `503 Service Unavailable`
  until the node is up, as nothing answered before.
- The settings builder of the WASM dashboard is on the node's own Help page
  too, without a script: the form goes to the node, which keeps nothing of it
  and answers only a form sent from its own page. It goes by the node's own
  config, so that the page never shows settings the node refuses: a node with a
  `miner_address` asks for no share owner and shows no `p2p=`, and one with
  `sv2_coinbase_only = false` offers only Full-Template.
- The overview's Pool hashrate card on the node's own pages shows the node's fee
  and donation, as the WASM dashboard's does.
- The node's pages carry a Content-Security-Policy that lets a browser run no
  script, load nothing from elsewhere, send forms to this node only and show
  no page in another site's frame, with `X-Content-Type-Options`,
  `Referrer-Policy: same-origin` and `X-Frame-Options`.
- Whom the pool pays, on the node's own pages: a Payouts card and a page with
  every payee of the next block, from the same calculation as `GET /payouts`;
  on a found block's page the payments it made, read from its coinbase; and on
  a miner's page what the pool's ten newest blocks paid to that address. Where
  a block may pay through a payout tree that this node does not have, both say
  so. A block that lost its race keeps its page, which says that it paid
  nobody.
- What each share of a miner adds to its next payout, in satoshis, on the
  node's own pages. They listed two weights of 14 and 15 digits instead, in two
  different units. `GET /miner` gives `coinbase_value` and each share's
  `payout_fraction` for it. Where a draw decides about a slice below the
  miner's payout level the page says so, and that this is an average.
  `GET /miner` says it as `paid_by_draw`: a miner alone at its level is paid
  its slice by every block.
- The node's Help page answers what a new miner asks: whether the miner works,
  when it is paid and how much, what shares, the window, uncles, weak shares
  and the payout draw are, and who holds the money. The overview of a node
  without a miner, and the Miners page, lead to the settings builder.
- The shares, the blocks, the payouts, the peers and a miner's page reload like
  the overview, with the same button to turn that off. What came since the last
  load lights up on the overview for a moment.
- `node_check_level` in the Prometheus metrics gives the checks of
  `/node_status`, 0 for good to 2 for urgent. The deployment page shows two ways
  to be told of trouble, and how to put nginx or Caddy in front of a node.
- The Ansible nginx role keeps each address of the overview for a second, so the
  node draws it once a second at most for each kind of browser, however many
  visitors have it open. Whoever is signed in gets their own.
- The node serves `/robots.txt`: search engines may read the front page and the
  help, not the miners' pages nor the chart's endless links. A `robots.txt` in
  `web_root` is not served any more. Every page has a short description, which
  messengers show under a link.
- Deep share-chain split stop and refused-fork alerts (part of #374): a node
  that is behind and sees two valid branches splitting more than
  `max_reorg_depth` below the better tip, where the weaker branch has at least
  half of the exact 256-bit work accumulated since the split (in either
  arrival order, unless a configured trusted share sits above the split), stops
  choosing, withdraws mining work (including `503 Service Unavailable` from
  `/jd_prepare`), pauses sync retries, and shows height, work, work since the
  split, and time of both tips in `GET /trusted_share` and an urgent dashboard
  banner asking for `[network] trusted_share`. A running node refusing a
  heavier fork below the reorg floor reports the fork in the same banner and
  JSON field without pausing mining. Header sync stops paging a peer whose
  branch was refused and asks other connected peers instead, clearing the
  refusal when that peer disconnects. No share-chain rule, P2P message, or
  store format change.
- Trusted share checkpoints on Bitcoin Cash (part of #374): each release can
  pin a recent confirmed share (`BUILTIN_TRUSTED_SHARE_CHIPNET`; none now,
  because chipnet's share chain has just started anew and no share of it is
  old enough), operators can set `[network] trusted_share =
  "HEIGHT:HASH"`, and both apply during header organisation without skipping
  validation or marking conflicting shares invalid. Startup stops if an
  existing store disagrees with a trusted share, logs and banners warn a
  syncing node when its newest trusted share is older than 14 days,
  `GET /trusted_share` plus the dashboard overview and help page show a
  confirmed share at least 8,640 shares below the tip to copy, and the
  release workflow refuses a built-in share older than 7 days. No
  share-chain rule, P2P message, or store format change.
- Unknown pool block watch on Bitcoin Cash (part of #374): inspects recent
  best-chain blocks (two blocks below the tip, skipping minimum-difficulty
  blocks on chipnet and scalenet) for the two mandatory pool coinbase outputs
  (merge-mining v2 commitment in output 0 and 32-byte share commitment in the
  last output), grouping unknown blocks by their optional coinbase chain line
  tag (`same_line`, `other_line`, `no_tag`). One unknown block within 14 days
  of chain time is listed; two or more raise an alarm through logs,
  `GET /unknown_pool_blocks`, Prometheus metrics (`unknown_pool_blocks_recent`,
  `unknown_pool_blocks_total`, `unknown_pool_blocks_alarm`), and a dashboard
  banner. No share-chain rule, P2P message, or store format change.
- tSAFA runs on chipnet since 2026-12-31 with the current SAFA covenant
  (#402). `p2poolv2_safa/README.md` has its genesis, its parameters and its
  claims. The tests replay the pool's wins of the first three claims, one of
  them from a topped-up vault, and build the transactions that are on the
  chain.

### Breaking

- One share version until mainnet (flag day, store format 16, #457). Share
  version 1 is every rule of the Bitcoin Cash share chain, on chipnet today and
  on mainnet from its first share. The rules written as versions 2, 3 and 4 for
  a vote are part of it, and the rules they replaced are gone from the code.
  Until mainnet starts a new rule goes into version 1, and chipnet's share
  chain starts anew. From then on a new rule is version 2, then 3, by the
  share-version vote: on chipnet first, on mainnet later under the same number.
  What now holds for every share:
  - A block pays the window's main chain only when that chain holds more than
    half of the window's work. With the work split over three or more chains, a
    fork that most of the pool did not mine on is no longer paid by another
    chain's block (`main-chain-majority` replaces `main-chain-half`, #325).
  - Its `bits` and `wanted_bits` are canonical compact targets
    (`canonical-targets`, #261).
  - A token share is checked by the block it builds on instead of a switch
    height pinned in the release. So token shares keep working on mainnet after
    the 2027-05-15 switch to one-minute blocks without another release, and a
    mainnet pool can hand out token jobs from its first share on
    (`mm2-roots-asert8-ticks-prev`, #260).
  - It may limit the length of its coinbase (`coinbase-limit`), and it may
    carry transactions that a wallet signed as a line of text (`signed-lines`);
    both are under Added.
  - It is checked against the share-version vote before it is stored, relayed
    or served, and full validation checks the version and the token header of
    every uncle it names.

  All nodes of a pool upgrade together. Stop the node, delete only the store
  directory as above, take a `[network] trusted_share` of the old chain out of
  the config, and start the new version. Shares of the old chain, chipnet test
  shares, are gone with it. `docs/porting/` has the rules as
  `sharechain-spec-9`.
- Bitcoin Cash reorg-safe payouts and uncle coinbase verification (flag day,
  store format 15, #313):
  - When the work a block's own BCH chain pays (on that chain or one block
    off it) is less than half of the PPLNS window's work, the window also
    pays the window's main chain (most window work, higher tip, smaller
    internal hash on ties), so a deep BCH reorg does not stop the share chain
    (`main-chain-half`).
  - The genesis share (`02ac493f...4d2d`) is never paid; a window that pays no
    entry at all pays the paying share alone with its own payout address and
    cuts instead of burning coins or rejecting the share (`genesis-unpaid`,
    replacing `genesis-last-resort`).
  - Every uncle named in a share's payout zone is judged by rebuilding the
    coinbase check that uncle would face as a share, never by stored status
    (`uncle-coinbase`, #262). The check takes the share transaction root from
    the uncle's coinbase proof, so it does not read the uncle's share
    transactions.
- The Bitcoin Cash donation address is an ordinary node setting, as on
  upstream P2Poolv2. `donation_address` takes any payout address of the
  network, and peers check only the donation rate, not where it goes; the
  rule tag gains `donation-any-address`, so every node upgrades together.
  The built-in donation address is gone: a node with no `donation_address`
  donates nothing and refuses a miner's `donation=` above 0. A `donation`
  above 0 without an address is ignored with a warning at start, so older
  configs still start. Set `donation_address` to keep donating; the sample configs and packages set the project address,
  `bitcoincash:qq7zv4hntp8rfx55eryvtwu2znhn8j33c5arwcggwq` on mainnet. The
  new rule only allows more, so stores need no resync.
- Miners connect over Stratum V2 only, on every chain and network, test
  networks included. The config refuses `port`, `tls_port`, `tls_cert_path`
  and `tls_key_path` and names the one to remove; `sv2_port` is required.
  Stratum V1 devices mine through a translator on their own network, such as
  Pickaxe. The Stratum V1 server code builds only with the new `p2poolv2_lib`
  feature `stratum-v1`, for tests; no release enables it. The `/network`
  endpoint no longer sends `stratum_port`, and the dashboard Help page no
  longer prints a Stratum V1 URL. Docker: remove `P2POOL_STRATUM__PORT` from
  an older `.env`; Ansible: remove `stratum_port` (the playbook stops on it).
- Bitcoin Cash P2P messages are agreed through the handshake. The message
  tag of the protocol string is now the fixed `messages-by-handshake`, and
  each node gives its message version in its handshake (message type 17,
  version 1: the messages `weak-by-hash/without-payouts/headers-resume`
  named). This is the last message flag day: nodes before it and after it do
  not peer, so every node upgrades together. Shares and stores are
  unchanged; no resync. Later message changes raise the message version and
  keep old and new nodes peering.
- A Bitcoin Cash share whose hash meets the nBits Bitcoin Cash requires
  after its BCH prev found a block, and a coinbase pays it, as a share or an
  uncle, only when the paying chain holds that block. A withheld, invalid or
  orphaned block's share earns nothing (`found-block-on-chain`, #245).
- Store format 14: a share-chain store validated before
  `found-block-on-chain` is refused at start-up. The flag day kept format
  13, so such a store was not refused; delete the store directory and
  restart to resync.
- Coinbase-Only Job Declaration is open to every client.
  `[stratum] sv2_coinbase_only` (default `true`) replaces
  `sv2_coinbase_only_from`, which is no longer read; `false` refuses the
  mode. Bitcoin and Hydrapool nodes refuse it (#245).
- A Bitcoin Cash share's chain work counts its own work only, not the work
  of the uncles it names; uncles are still paid 9/10. Counting uncle work
  let a private fork of light shares, naming the public chain's shares as
  uncles, outgrow the public chain with a fraction of a percent of the
  hashrate (`own-work`, store format 13, #234).
- Shares follow Bitcoin Cash's one-minute blocks (CHIP-2025-03) as BCHN does:
  each known BCH header carries its ticks and next interval, and the nBits a
  header must carry, the payout window and the token ASERT band follow them
  (`bch-prev-1off-ticks`, `mm2-roots-asert8-ticks`, store format 12, #136).
- Chipnet switched to one-minute blocks after block 332,450; mainnet,
  testnet, scalenet and regtest switch at median time past 1810382400
  (2027-05-15 12:00 UTC), as in BCHN (#136).
- The weak root also commits the summary of the weak shares a share carries,
  so whole weak shares are pruned one payout depth below the tip and served
  as their summary (segment suffix `-summary`, store format 11, #129).
- Weak shares follow the asks: while more than one in 64 of the weak shares
  a share carries ask for an easier target, the weak ratio rises (up to 4096)
  and a share may carry up to 640 of them; a new chain starts at a weak ratio
  of 32 (`weak4-640-100-48-256-320-64-4096-64-32`, store format 10, #118).
- A carried weak share is held to its carrier's time, not each node's clock,
  so nodes whose clocks differ agree on every share (`weak3-64-100-48-256`,
  store format 9, #103).
- Payout level 0 is no longer valid, as its 546 satoshis fell below dust in
  the payout tree: levels are 1 to 7, and `payout_level = 0` is refused
  (`levels-546x2-k1`, store format 8, #102).
- Weak-share constants from study #85: `WEAK_DEPTH` 6 to 48 shares,
  `INCLUDER_CUT` 5% to 1%, `R_MAX` 4096 to 256 (`weak2-64-100-48-256`, store
  format 7, #98).
- A share's weak root commits each carried weak share's whole encoding, so a
  relaying peer can no longer alter one and get an honest share marked
  invalid (`weak2-64-500-6`, store format 6, #91).
- Weak shares (issue #79): a share carries easier proofs of work on jobs at
  the minimum, and the PPLNS window credits every such proof at the weak
  work, less a cut for the carrying share (`weak-64-500-6`, store format 5,
  #84).
- Payout levels (issue #79): each share header carries its miner's payout
  level, and a payee below `546 * 2^k` satoshis is paid by a draw among the
  slices at its level (`levels-546x2`, store format 4, #83).
- One share chain per network, the former mini chain, with a difficulty
  band: a share may be up to 64 times harder than the minimum, and the next
  share's ASERT anchors at the minimum (`band-c64`, store format 3, #82).
- The genesis share is paid only when nothing else in the window is; it had
  taken a part of every block found in a chain's first hours
  (`genesis-last-resort`, store format 2, #68).
- Mining on the current chain (V16): share messages carry the BCH headers a
  peer needs, and a coinbase pays a share only for work on the paying share's
  BCH chain or one block off it (`bch-prev-1off`, #37).
- Chain work counts the work of each uncle a share names (upstream
  `604fe3ce`), and the store records its format: an older store is refused at
  start-up (store format 1, #37).
- Hybrid payouts replace the 11-payout cap of #30: a share pays its payees
  directly in the coinbase (a token share within 3,072 bytes) and the rest
  through a P2SH32 payout tree (`payout-hybrid-t3072-f500-r1to3-z8-cov1`, #33).
- The donation and operator fee come off each window share's own weight and
  are paid as ordinary payees (`cuts-per-share`, #33). Each has its own 10%
  cap, where the two shared one (#33).
- A share body may hold a 1,000,000-byte coinbase beside 200 KiB of share
  transactions, and payout scripts must be P2PKH, P2SH20 or P2SH32
  (`body-1000000-204800`, `payee-p2pkh-p2sh20-p2sh32`, #33).
- Coinbase merkle branches may have 32 levels, up from 25, and a
  `ShareHeaders` response carries at most 600 headers (`merkle32`, #33).
- Depths come from Bitcoin Cash's 100-share maturity: the payout depth is
  121,063 shares instead of 127,008 (`depths-m100`, #33).
- Share transactions are budgeted by SigChecks, at most 3,000 a transaction
  and 1,452 a share (`sigchecks3000-1452`, #33).
- A coinbase with a SegWit witness commitment makes its share invalid
  (`no-segwit`, #33).
- Shares and uncles are weighted by exact work, not rounded-down difficulty
  (`weight-work`, #33).
- Merge-mining common format v2: every coinbase carries the `CTMM` commitment
  as output 0, and a token share's nBits must sit in the ASERT band, an
  eighth to 8 times the target on test networks (`mm2-roots-asert8`, #33).
- Share-version vote (V17): each share header carries its rule version and
  the version its node desires, so a later rule change can activate on the
  live chain (`version-vote`, #33).
- An uncle may have only one nephew on a chain, and header sync applies the
  timestamp rules of full validation (`uncle-once`, Bitcoin too, #32).
- A coinbase pays each window share's weight to the holder of its payout
  right, so a sold share pays its buyer (`payout-holder`, #26).
- Share transactions may spend the share-trading contract, their outputs
  must be P2PKH or P2SH32 above dust, and they must be final at the share's
  height (`trade-htlc`, #20).

### Added

- SAFA v2 (`p2poolv2_safa`): real-node BCHN regtest integration tests (`bchn_regtest`, ignored by default) covering `bchn-test:29.2.0` and `bchn-mr2184-test:local` (CHIP-2025-03 600-to-60 tick switch, ASERT band edges, tick-counted CLTV, SplitCap-ASERT, real P2Pool-format `CTMM v2` coinbases, top-ups, dry vault, halving boundary, and mainnet-scale 2,100-tx mempool and 4.82 MB block scans); a line-by-line review by an AI agent (`p2poolv2_safa/REVIEW.md`, not an independent outside audit); custom-parameter builders (`create_covenant_for`, `claim_leaf_for`, `plan_claim_for`, `build_claim_for`); exact integer BCH amount formatting in `safa genesis`; and raw binary block scanning, `getmempoolentry.spentby` O(1) chained-spend lookup, mempool delta caching, and bounded concurrent raw-transaction fetches in the claimer.
- `cargo asic-split`: one Stratum V1 ASIC mines for many miners in turn, each
  with a Stratum V2 connection, a payout address and a share address of its
  own, so that a share chain can be tested with many miners of chosen sizes
  that really mine ([docs/tooling.md](docs/tooling.md)).
- One node serves peers on every network at once, under one peer ID: IPv4,
  IPv6, Tor, I2P and Yggdrasil. No share-chain rule or wire change.
  - `[network] listen_address` and `external_address` take one address or a
    list, in an environment variable separated by commas. An IPv6 address the
    host cannot use is skipped with a warning when the list has an IPv4 one.
    All external addresses are announced to peers
    and on Nostr, and the onion, I2P and Yggdrasil addresses beside them.
    Without `external_address` the node announces the public addresses of its
    host while the host has them, and the first IPv4 and first IPv6 address
    peers see it come from.
  - A peer is dialed at all its addresses together, one in each network group,
    and the first connection is kept. A dial used to try one of them.
  - Yggdrasil (`200::/7`) needs no setting: a host on it dials and announces
    Yggdrasil addresses, also when Yggdrasil starts after the node. `onlynet`
    takes `"yggdrasil"`.
  - `[network] freedom_names_dns` names a Freedom Names node that answers for
    `.fn` names in `dial_peers` and `dns_seed_hosts`, without a change to
    `/etc/resolv.conf`.
- Peers are found while DNS or the Nostr relays fail. A node that still has no
  peer a minute after its start dials the seed nodes at addresses built into
  it (`fixed_seeds`, `fixed_seed_addresses`), DNS seeds are asked again every
  10 minutes while it has none, and an offline node no longer forgets the
  peers it has reached. A pool with `dns_seed_hosts` of its own never dials
  the built-in addresses unless `fixed_seeds = true`. `docs/p2p-network.md`
  lists every way and its setting.
- CI runs two nodes that find each other over the real Yggdrasil network
  (`yggdrasil-e2e.yml`) and by a `.fn` name published on the real Freedom
  Names network (`freedom-names-e2e.yml`), as it does for Tor, I2P and Nostr.
  `docs/network-results.md` lists what was run on each network, and what was
  not tested.
- The out-of-band service on Bitcoin Cash: a transaction that consensus
  allows but default relay refuses can be handed to the node
  (`POST /out_of_band` on the API, one transaction or a package of up to 25,
  parent first) and is mined in the node's templates for its own fee, which
  PPLNS splits like any other. Each is checked without script (500 inputs at
  most, inputs confirmed or in the package, unspent counting the mempool, no
  P2PKH input signed with `SIGHASH_UTXOS`), then by a block proposal that
  proves it valid and its fee real, and must pay the bar: an ordinary fee
  plus three times its expected cost in orphan risk over two hops, from its
  size and measured check time. Held transactions go into templates in
  canonical order within one block's room (20 transactions and one second of
  check time by default, a slower one alone), beside the pool's own coinbase,
  and a whole-block proposal runs whenever the tip or the held set changes.
  When public transactions fill the block, the cheapest of them make way for a
  held one that pays more than they do together; a Template Provider's never
  do, since it does not say what they pay. SigChecks are counted at the most
  a transaction's bytes allow, and one transaction of each template may go
  over what is left, where the proposal decides, again whenever a template
  leaves fewer, so blocks as small as chipnet's take them too. The plain
  template goes out at once and the filled one when its check is back, or at
  once when no new check is needed. The public mempool wins: a held
  transaction whose coin is spent elsewhere, seen on BCHN's `rawtx` feed
  (`zmqpubrawtx`), on a coin lookup at every template or in a template, is
  dropped, new jobs without it go out at once and the job tracker forgets
  the jobs that held it. First seen holds; no replacement. A held
  transaction leaves the store when a block mines it; a reorg that undoes
  that block before BCHN finalizes it (6,000 ticks deep, 10 ten-minute or
  100 one-minute blocks, and known for two hours) holds it again at once.
  The bar's block interval follows the one-minute switch by median time
  past. A transaction that passed every check but finds the store full of
  ones paying as much per byte or more, or is pushed out by one paying more,
  waits (8 MB, `max_waiting_bytes`) and is held once there is room; `POST
  /out_of_band` answers `placed: "waiting"` for it. One dropped for a spent
  coin is remembered beside those, up to `max_held_bytes`, and held again when
  a reorg brings the coin back. One the node gave no verdict on is kept (8 MB,
  `max_unchecked_bytes`) and checked again with the next template, at most one
  unanswered check per template and none for three times as long as the node
  gave no answer; one it cannot check in 10 seconds is refused. When a
  public payment spends a P2PKH coin a held or waiting transaction spends,
  the double-spend proof of the two goes to the node as a peer over
  `[stratum] node_p2p_address` (`double_spend_proof_message`, default
  `dsproof-beta`), so the payment's receiver is warned. Envelopes: the
  node reads the commits in each new block (output 0, `OP_RETURN` with tag
  `P194`, the txid or package hash, the size and an expiry height, burning
  at least `envelope_price_per_kb` for the size, up to
  `envelope_max_claimed_bytes_per_block` a block, highest burn first) and
  takes the bytes they name at `POST /out_of_band` with `"envelope": true`
  until the next block, at the envelope's bar, dropping them once the
  expiry passes. Between rival envelopes on one coin, the earlier commit block
  holds, and inside one block the lowest double SHA-256 of the confirming
  block hash and payload id wins, dropping a held loser with clean jobs once
  the winner passes every check. Recent public spends are cached (4 MB) and
  both P2PKH signatures are verified locally before any proof is sent, so
  envelope bytes conflicting with the mempool send proofs on every conflicting
  input even when refused as a lost race or sitting unchecked. On by
  default with
  `template_source = "rpc"` or `"sv2"`, off with `"rpc_light"`. One setting
  chooses what a node takes, `[out_of_band] preset`: `balanced` (the
  default), `max_earnings` (lower fees, more in a block), `careful` (higher
  fees, fewer) or `off`. No share-chain rule changes. `GET /out_of_band`
  shows what is held, and `POST /out_of_band/quote` checks a transaction and
  answers its fee and the least the node takes it for, by a note and in an
  envelope, without holding it. Design and remaining work:
  `docs/out-of-band/`.
- `cargo out-of-band-lab`: the out-of-band service's experiments on three
  throwaway BCHN regtest nodes, with ten-minute or one-minute blocks, and the
  cost bar for both (`docs/out-of-band/lab.md`). The nightly run includes it.
- Pool nodes tell each other about out-of-band transactions, so one handed to
  one node can be mined in the blocks of all of them. A note names the
  transaction, its fee, its size and the last height it may be mined at,
  proving a share key that found shares in the last week (60,480 share
  heights, 100 deep, weak shares and uncles included). A miner's own page
  signs a ticket line in the wallet that owns their shares, and a node signs
  for the opt-in relayer role with its own dedicated key: the node holds no
  miner key and asks for no wallet key export. An envelope needs no note: its commit in
  the newest block speaks for the bytes until the next one. A node offers its
  peers only what it checked itself, and they fetch it in parts on the
  connection they already have. A key may lose two notes for each weak share's
  worth of work in the week, and a false claim pauses it for a week. A peer
  that sends a bad signature, wrong bytes or nothing three times in a row is
  not listened to about these transactions for a day, while shares go on.
  `GET /out_of_band` shows the peers, what is queued and offered and the
  relayer key's allowance. P2P message version 2 (`OutOfBand`, type 18), sent
  only to peers that read it: nodes on version 1 keep peering, and no
  share-chain rule changes (porting specification 02 section 6.16 and 08
  section 12a, `sharechain-spec-5`).
- Another miner can announce an out-of-band transaction, so that the pool does
  not learn who sent it: `"announce": "private"` with a wallet signature on
  `POST /out_of_band`, or a request signed elsewhere with `out-of-band
  sign-note --private`. The node checks the transaction, asks one connected
  miner at a time, drawn by work, and lends that one the bytes; the miner's
  node checks it too and announces it with its dedicated relayer key. Three
  miners learn of it at most, and what the request costs falls on the key
  that asked. Announcing for others is an opt-in relayer role with a dedicated
  key (`[out_of_band] relayer_key_path`, a node-made 32-byte secret key file
  with mode 600, never a wallet key export or the miner's wallet key; free swaps
  need `relay_swap` and use at most half of the relayer key's allowance). With
  `relay_price` and `relay_address` a node also announces
  anyone's transaction that pays that price in one of its outputs
  (`"announce": "paid"`). `GET /out_of_band` shows who announces for others,
  what was sent out and what this node relays and earned.
- "Get a transaction mined", a page of the dashboard
  (`/dashboard/transaction`) for transactions that nodes do not pass on: paste
  one, see what it has to pay and how soon the pool usually mines one, sign
  the ticket line in the miner's wallet, and send it fast, through another
  miner, through a miner it pays, or as an envelope. The node holds no miner
  key. A link there tells later what became of it. A form sent from another
  web page is refused.
- WizardConnect in Rust on "Get a transaction mined": a "Sign with WizardConnect"
  button on the operator Fast and Private forms and on the public visitor form
  starts a server-side WizardConnect session. The node renders the `wiz://`
  pairing link and QR as Rust HTML with no script, pairs over the WizardConnect
  Nostr relay, derives addresses from the wallet's `hdwalletv1` xpubs, finds
  one with share work in the last week, asks the wallet to sign the ticket line
  with `sign_message_request`, verifies the recovered key, and submits through
  the existing out-of-band service. Manual copy/paste signing stays as the
  fallback.
- WalletConnect HD in Rust on "Get a transaction mined": "Sign with
  WalletConnect" buttons on the operator Fast and Private forms and on the
  public visitor form start a server-side WalletConnect v2 session. The node
  renders the `wc:` pairing URI and QR as Rust HTML with no script, connects to
  the WalletConnect relay directly (X25519/HKDF session keys,
  ChaCha20-Poly1305 envelopes, EdDSA relay JWT), reads `bch_getAddresses`, asks
  `bch_signMessage` for the ticket line, verifies the recovered share key, and
  submits through the existing out-of-band service. Operator sessions keep the
  paired session in memory for later tickets, so the QR is not needed again;
  the relay keeps a request while the wallet is offline. Manual copy/paste
  signing stays as the fallback.
- CashConnect v1 (Nostr) in Rust on "Get a transaction mined": "Sign with
  CashConnect" buttons and `bch-cc-v1:` pairing. The node speaks CashConnect's
  kind 5001 channel with AES-256-GCM/gzip extended-JSON envelopes and the
  `sessionProposal`/`sessionCreate` handshake, keeps a paired session in memory
  for operator tickets, and asks the P2Pool template's `signTicket` action for
  a BCH Schnorr signature over the ticket line. Ticket signing is not complete
  on CashConnect v1: the wallet signs template actions with a sandboxed
  CashConnect key derived from its identity key and the dapp URL, not with the
  key that owns the P2Pool share address, and v1 has no share-key
  message-signing request. The node verifies the signature and refuses the
  ticket with that explanation instead of claiming it was accepted.
- On a public node (`public_dashboard`) visitors send from that page without a
  login. A miner without a P2Pool node signs a line in the wallet that owns
  their shares, and the node announces the transaction with its dedicated
  relayer key, for free (`relay_swap`); someone who does not mine pays the node through an output
  (`relay_price`), or uses an envelope. The node checks nothing before one of
  these answers for the transaction, and visitors wait in places of their own.
  On a public node without a login, the API routes that sign with the node's
  relayer key answer nobody (403).
- The nginx role passes requests of up to 3 MB
  (`p2poolv2_nginx_max_body_size`), and no longer adds the API login to
  requests for `/out_of_band`, `/out_of_band/quote` and
  `/dashboard/transaction`, which sign for the operator's miner.
- The nginx role gives one visitor at most 20 connections at a time
  (`p2poolv2_nginx_connections_each`) and answers further ones with 429. All
  visitors share the places of the node's web port, so one of them could keep
  the others out. For this and for the rate limit, all addresses of an IPv6 /64
  are one visitor now: a single host can have them all and got past the rate
  limit with a new address for each request.
- What the pool earned with out-of-band transactions, on the dashboard's
  overview, in the web app and in the terminal app. The node keeps in its
  store each of them that it saw mined, and counts those in the pool's blocks.
  The store gets a column family for them at the first start, after which an
  earlier version cannot open it;
  `GET /out_of_band/mined` answers the sum and the newest 20 to anyone who can
  read the dashboard. Both Umbrel apps and the terminal app's config editor
  have the preset as a field.
- `p2poolv2_cli out-of-band commit`, `offers` and `send`: an envelope's commit
  output, the miners that announce for others with their prices, and handing a
  transaction to pool nodes without a node of one's own, over a SOCKS5 proxy
  if wanted.
- Stratum V2 follows CHIP-2026-12 for large templates and large coinbases
  (`0x4C54`). Job Declaration takes `DeclareMiningJob.CoinbaseSuffix` (`0x05`)
  and sends `AllocateMiningJobToken.CoinbaseOutputs` (`0x0A`); Mining takes
  `SetCustomMiningJob.CoinbaseOutputs` (`0x06`) and sends
  `NewExtendedMiningJob.CoinbaseSuffix` (`0x07`) to extended channels; the
  Template Distribution client sends `SubmitSolution.CoinbaseTx` (`0x08`) and
  checks and uses `TemplateLimits` (`0x09`). Requested payout outputs past
  65,535 bytes go in `0x5052` `PayoutOutputs.Chunk` (`0x07`) when `0x4C54` is
  granted too, and get `payout-outputs-too-large` without it. Every chunk
  sequence follows the CHIP Chunking Rules, with the page and chunk caps and
  the `max_coinbase_size` check before anything is allocated.
- I2P peers on the share chain: with `[network] i2p_sam` set to an I2P
  router's SAM bridge, the node dials `/garlic32/<address>` peers through it,
  as Bitcoin Core's `-i2psam`, and with `listen_i2p` (on by default) accepts
  them: the router forwards inbound streams to `listen_address`, the key stays
  in `i2p_private_key` beside the store, and the address is advertised through
  Identify and on Nostr. `onlynet` takes `"i2p"`; an I2P-only node opens no
  clearnet connection and announces only its I2P address. Nostr
  announcements carry I2P addresses, read only by nodes with `i2p_sam`.
  Without it, I2P addresses are ignored. CI runs two nodes over the real I2P
  network (`i2p-e2e.yml`) and two that find each other through a Nostr relay
  (`nostr-e2e.yml`). `docs/private-networking.md` gives settings to copy for
  Tor, I2P and Nostr.
- `sv2_cpu_miner` in `p2poolv2_tools` (`cargo sv2-cpu-miner`): a Stratum V2
  CPU miner for regtest and test networks, plain text or Noise, with a cap
  on submissions a minute. The Docker regtest stack and its CI mine with it
  (`docker/sv2-cpu-miner/Dockerfile`) instead of mujina, a Stratum V1 miner.
- An upgrade watch on Bitcoin Cash nodes. Upgrading the node is its vote in
  the share-version vote; the watch tells operators who have not upgraded,
  in stages (`available`, `expected`, `imminent`, `behind`), as a banner at
  the top of every dashboard page, one log line per change, and the new
  `/share_version` endpoint for status pages and package health checks. It
  reads the store only and changes nothing the node validates or mines.
- A test pins the rule tag for each share version, so a rule the vote
  activates cannot change the protocol string and split the nodes mid-vote.
- Porting docs are easier to navigate and say how a port keeps up with rule
  changes. `docs/porting/README.md` gains "Find your page" (by pool:
  Miningcore, CKPool, C or C++, closed or modified forks) and "Keeping up
  with rule changes": what a flag day means beside a node and for a native
  peer, how to notice a pool is behind, spec version tags
  (`sharechain-spec-N`), and private and modified forks.
  `docs/sharechain/rule-history.md` lists the spec versions and what a port
  changes for each. Every spec, adapter and checklist page says which route
  it is for, and the book's sidebar puts the native peer specification in
  its own part.
- An optional Stratum V1 listener over TLS (`stratum+ssl://`):
  `[stratum] tls_port`, `tls_cert_path` and `tls_key_path`, all three or
  none. The certificate pair is checked at start, read again every minute
  and served renewed without a restart; each handshake has 10 seconds and
  shares `max_connections`, and a closing connection sends close_notify.
  Every Stratum V1 write is now flushed. On Bitcoin Cash it is for test
  networks only, as `port` is: a mainnet node refuses `tls_port`, and it
  must differ from `sv2_port`. Stratum V2 keeps its Noise encryption
  (upstream `p2poolv2` #831, #854, #870; `rcgen` 0.14.10 for the tests).
- Multi-node `sim` integration tests exercising partition heals, concurrent
  mining convergence, late joiners, restarts, and stale shares beyond uncle
  depth (upstream `p2poolv2` #833, #836, #837).
- Prometheus `stale_shares_dropped_total` counter tracking found shares
  dropped beyond `MAX_UNCLES_DEPTH` below the mining base (upstream
  `p2poolv2` #834).
- The coinbase tag: every coinbase a node builds names P2Pool v2, the
  operator, the node and the share chain in its signature push,
  `P2Poolv2 0x0F <operator> 0x0F <node> 0x0F <chain>`, separated by 0x0F as
  DATUM separates its tags, so explorers group every P2Pool v2 block as one
  pool and show who built the template. The operator line is
  `[stratum] pool_signature`. The node line is the node software and
  version from `getnetworkinfo` (`BCHN 29.2.1`, `Knuth 1.7.0`,
  `BCHD 0.22.4`), then the new `[stratum] node_label`. The chain line is six
  CashAddr characters: four from SHA-256 of the genesis share hash (the
  family, kept by every fork), two from SHA-256 of the P2P protocol string
  (the fork). Every line is always written, so the positions stay fixed;
  parsers ignore lines after the chain line. A node without
  `getnetworkinfo`, or node software outside the name rules, gets the label
  alone, or `Unknown` without one, and a warning, and the node starts. The tag fits the 100-byte
  scriptSig at the largest of every other push; it is not a share-chain
  rule (`docs/stratum.md`, "The coinbase tag").
- `/found_blocks?num=N` returns the N most recent found blocks (1 to 100),
  read newest first from the end of the store without walking the rest, from
  upstream `64934868` and `9afcdeff`. The response stays a bare array.
- Orphaned pool blocks are tracked. A block BCHN accepted is checked again
  each time BCHN's best block changes, until BCHN finalizes its height
  (6,000 ticks); a block a Bitcoin Cash reorganisation takes out of BCHN's
  best chain leaves the found blocks for the new `/orphaned_blocks` list and
  the `orphaned_blocks_total` and `orphaned_block_time_seconds` metrics, and
  comes back if BCHN reorganises to it again. `found_blocks_total` and
  `/found_blocks` now hold only blocks in BCHN's best chain. Effort is
  unchanged: an orphaned find still ends its round. New store column family
  `orphaned_found_blocks`, created on start; no share-chain rule change.
- API server resolves hostnames and binds every resolved address (including
  IPv6 literals) on one shared port, `p2poolv2_cli` brackets IPv6 literals in
  API URLs, and `Config::load` rejects `api.port = 0` (upstream `p2poolv2` #829).
- `p2poolv2_cli --db-path <store> db version` prints the store format version
  a store records and the one the binary writes. It opens the store
  read-only as it is on disk and reports an older or newer store instead of
  refusing it, from upstream `1bc752a6`.
- The node logs the full path of its store directory when it opens the
  store, from upstream `4b3edbc1`.
- Onion peers: with `[network] tor_proxy`, the node dials
  `/onion3/<address>:<port>` peers through a Tor SOCKS5 proxy, as
  `-onion` does in Bitcoin Cash Node, and learns onion addresses from peers. Without
  it, onion addresses are ignored.
- Private Node Grafana dashboard adds a *Stale shares dropped* panel, and Pool
  Grafana dashboards add *Latest Coinbase: All Outputs* alongside *Latest
  Coinbase: Top 25 Outputs* in BCH (upstream `p2poolv2` #832, #834).
- Onion services set up by hand: `external_address` may be the address of the
  service, `/onion3/<address>:6884`. With `[network] onion_only`, the node announces
  only that address: no address from what peers observe or from its listen
  addresses, no listen addresses in Identify, and no Nostr announcement
  while it reaches the relays directly.
- Onion services through the Tor control port, on by default as
  `-listenonion` in Bitcoin Cash Node: with Tor running, the node makes
  itself `/onion3/<address>:6884` through `[network] tor_control`
  (`127.0.0.1:9051`). It logs in with `tor_password` (`HASHEDPASSWORD`, the
  stronger choice), with no password, or with the cookie file of Tor
  (`COOKIE`); `SAFECOOKIE` is not used, since its HMAC keys are constant
  strings. It keeps the key in `onion_v3_private_key` beside the store, and
  advertises the address through Identify and Nostr while Tor keeps the
  service. Without a `tor_proxy` it then dials onion peers through
  `127.0.0.1:9050`. `listen_onion = false` turns it off; with no Tor running
  the node retries quietly.
- Onion-only mode and no clearnet leaks: `[network] onlynet` (`-onlynet` in
  Bitcoin Cash Node, for example `["onion"]`) limits the networks the node
  dials, and `proxy_clearnet` (`-proxy`) sends IPv4, IPv6 and host-name
  dials through `tor_proxy` too, names unresolved. A node that opens no
  clearnet connection of its own skips DNS seeds, resolves no names and
  reaches its Nostr relays through Tor; Nostr announcements of onion
  addresses are dialed through Tor. An `onlynet` without `"ipv4"` and
  `"ipv6"` also announces only onion addresses, as `onion_only` does, since
  Bitcoin Cash Node advertises no address on a network it does not reach;
  such a node announces its onion address on Nostr, through Tor. `"onion"`
  in `onlynet` needs `tor_proxy` or `listen_onion`: without `tor_proxy`,
  onion peers and the relays are reached through `127.0.0.1:9050` once the
  control port has made the onion service, and an `onlynet` without onion
  makes no onion service. With `proxy_clearnet` the node takes no address
  from what peers observe, as `-proxy` sets `-discover=0`.
- `/metrics` counts the connections the connection limits refused,
  incoming and outgoing (`p2p_connections_refused_total`); the node had
  ignored refused incoming connections.
- Bitcoin Cash DNS seeds: a node takes the seeds of its
  `bitcoin_cash_network` (mainnet and chipnet have one seed node each,
  `p2poolv2.realbitcoin.cash:6884` and
  `p2poolv2-chipnet.realbitcoin.cash:6886`; #266), and
  `[network] dns_seed_hosts` replaces the built-in list; an entry may name
  its own port as `host:port`. `dns_seed` is no longer forced off on Bitcoin
  Cash.
- The dashboard, server-rendered and WASM, gains a Sharechain chart tab
  (served as JSON at `/sharechain`), income tiles and weak share detail on
  the miner pages. The miner report shows each share's weak count; payouts
  are unchanged (#146).
- A node keeps its peer ID across restarts: its libp2p key is kept in
  `p2p_node_key` beside the store, or at `[network] node_key_path`;
  `ephemeral_node_key = true` makes a new one at every start (#142).
- Peer discovery through Nostr: a node with an `external_address` announces
  it on public Nostr relays every hour, and a node with fewer than 8 peers
  dials the newest announcements for its network and rules (#143).
- `[network] nostr_relays` (six public relays by default; empty turns Nostr
  off) and `nostr_announce` (default true). `dial_peers` is no longer
  required (#143).
- A restarted node remembers its peers: they are saved to `p2p_peers.json`
  beside the store, and the ones it held over outgoing connections are
  dialed first on the next start (#144).
- A node keeps at least 16 outgoing peers (`[network] target_outgoing_peers`),
  at most one per IPv4 /16 or IPv6 /32; the sample configs raise
  `max_established_incoming` from 50 to 128 (#122).
- `store.keep_whole_weak_shares = true` keeps whole weak shares below the
  payout depth, for an archive (#129).
- `template_provider_proxy`: a Stratum V2 Template Provider behind Tor or
  I2P, reached only through a SOCKS5 proxy, each connection on its own Tor
  circuit (#133).
- Both Umbrel apps run Prometheus and Grafana on the Bitcoin Cash dashboards,
  Grafana on port 3342 (`bch-p2pool`) or 3343 (`bch-p2pool-external`) (#139).
- The terminal UI's System tab starts, stops and restarts the
  `p2poolv2@<instance>` systemd user service, from upstream's PDM through
  `b7d97c34` (#138).
- Share relay metrics (`p2p_share_relay_*`) and weak share fill metrics
  (`weak_shares_filled_from_pool_total` and others) (#121).
- Weak share metrics on `/metrics`: found, relayed, carried, expired and
  refused by reason, the pool's size, and the tip's weak ratio and band cap
  (#90).
- The dashboard's miner page and `/miner` show a miner's expected income and
  payments a month and its monthly swing (#90).
- Miners choose a payout level at login with `min-payout=<satoshis>` or
  `fee-tolerance=<percent>`; without either the node's `[stratum]
  payout_level` applies, level 5 by default (#83).
- Payout simulator tables for the small-miners design (`scale`,
  `scale-levers`, `band-step`, `window-cap`, `storage`, `r-max-mixes`,
  `weak-asks-*`) and a limits study in `docs/simulation/network-sim.md`
  (#98, #100, #107, #116, #117, #119, #124).
- The network and payout simulators model one-minute Bitcoin Cash blocks
  (#135, #140).
- Payout simulator tables `includer-cut-budget`, what the 1% includer cut
  moves between miners at both ends of the weak budget, and
  `share-count-limit`, what more credited shares alone would do for a small
  miner at Bitcoin's hashrate; both answers are in
  `docs/sharechain/small-miners-design.md` (#294).
- `docs/simulation/network-sim.md` compares the simulators with a day of the
  live chipnet share chain: the share interval and the uncle rate at normal
  difficulty agree (#294).
- Payout simulator table `selfish-mining`: SM1 and the stubborn strategies
  against the share chain's fork choice and uncle rules, checked against
  Eyal and Sirer (#222).
- Payout simulator table `selfish-mdp`: the best selfish-mining attack, a
  Markov decision process checked against Sapirshtein et al. and played on
  the share tree. Under the share chain's rules withholding pays from 13% of
  the pool's hashrate. `selfish-mining` gives `gamma` only to a tie
  published right after an honest share, and both tables add a proposed
  rule set where an uncle must be a sibling of one of the nephew's three
  nearest ancestors (#231).
- A test loads the dashboard in headless Chrome and follows every link a
  visitor could; CI keeps a screenshot of each page (#108).
- Stratum V2 Worker-Specific Hashrate Tracking (`0x0002`): a proxy can name
  the machine behind each share, shown as a worker of the channel's payout
  address (#77).
- The Stratum V2 Template Provider client asks for the large templates
  extension `0x4C54`, so it takes any template the block size limit allows
  (#76).
- BCHD support: templates ask for `coinbasevalue`, a node that does not
  report `initialblockdownload` is asked for a template instead, and BCHD's
  network names pass the start check (#73).
- Regtest tests of the per-share donation against BCHN, run nightly (#67).
- `VerifyPayoutOutputs` (`0x04` in extension `0x5052`): a Job Declaration
  client can ask a second node to recompute its payout outputs (#57).
- Extension `0x5052`, Requested Payout Outputs: a standard SV2 Job
  Declaration client gets a job's exact coinbase outputs on its Job
  Declaration connection, without `/jd_prepare` (#47).
- Full-Template Job Declaration of any template the Bitcoin Cash block size
  limit allows, through the Bitcoin Cash extension `0x4C54` (#63).
- Electrum `blockchain.transaction.get` and `blockchain.block.header` for the
  share chain, ported from upstream, with Bitcoin Cash depths (#54, #56).
- `node_p2p_address`: hear new blocks on the Bitcoin Cash node's P2P port,
  for nodes without ZMQ such as BCHD and Knuth (#42).
- `template_source = "rpc_light"`: light templates from BCHN
  (`getblocktemplatelight`, `submitblocklight`), with full templates as the
  fallback (#41).
- Payouts to P2SH32 addresses, which contracts and CashTokens covenants use
  (#37).
- A cargo-fuzz harness for the P2P message decoder: a 60-second run on pushes
  and pull requests and an hour nightly (#37).
- `cargo safa claimer` follows a SAFA vault and verifies each claim in the
  BCH 2026 VM before broadcasting; the tSAFA test token is deployed on
  chipnet (#37).
- Offline PHOTON payout studies and the `p2poolv2_photon_payout` prototype
  (`cargo photon-payout-sim`, `photon-lean-measure`, `photon-payout-measure`),
  with no node integration (#37).
- Merge-mined tokens: `[stratum] merge_mining_tokens` names a JSON file of
  tokens, and each pool-built job commits its miner's leaves, with the
  donation and the node's fee in each win's split (#33).
- SAFA vaults in the token file: a job's leaf takes the claim target the
  covenant computes at the job's height (#33).
- Leaf and win disclosure in Pickaxe's formats: SV2 extension `0x4D4D`, SV1
  `pickaxe-merge`, and JSON line logs beside the token file (#33).
- A Full-Template declaration whose output 0 is a token root discloses its
  leaves in `excess_data`, each paying the channel's miner (#33).
- A Sponsor button, and a donate section on the landing page with the
  donation address and its QR codes (#33).
- Each miner chooses its own donation with `donation=<percent>` (0 to 10, in
  steps of 0.5) in its username, SV2 identity or SV1 password; the node's
  `donation` is the default. See `docs/miner-options.md` (#33).
- Bitcoin Cash scalenet (`bitcoin_cash_network = "scalenet"`), with its own
  share chain (#33).
- Token-aware CashAddr payout addresses (`z...`, `r...`) are accepted wherever
  a payout address is read (#33).
- A Bitcoin Cash node refuses to start unless its node is on
  `bitcoin_cash_network`, checked by chain name and a block only Bitcoin Cash
  has (#33).
- A landing page in `website/`, ported from upstream's website, in HTML and
  CSS only (#33).
- `p2poolv2_tui`, a terminal UI for a Bitcoin Cash node and its BCHN, ported
  from upstream's PDM (#29).
- An Umbrel community app store in `packaging/umbrel`: `bch-p2pool` on the
  official Bitcoin Cash Node app, `bch-p2pool-external` on a BCHN elsewhere
  (#33).
- Bitcoin Cash share trading: a miner sells share units for BCH with a hash
  time locked contract on each chain, built and signed offline by
  `p2poolv2_cli bch-trade` (#20).
- A share transaction pool: nodes check, relay and mine signed share
  transactions, handed in by `POST /share_transaction` or `p2poolv2_cli
  transactions submit` (#26).
- Block bodies are pruned below `PRUNE_DEPTH + PRUNE_INTERVAL`; headers are
  kept for header sync (from upstream, #19).
- Built-in DNS seeds and `network.dns_seed` (from upstream), always off on
  Bitcoin Cash, which has no seeds (#19).
- The `pplns-compare` feature of `p2poolv2_sim` (#19).
- `/miners` serves this node's miners and workers as JSON, and `/network`
  names the chain the node mines (#25).
- A docs site built with mdBook from `docs/`, with upstream's documentation
  pages ported and adapted to Bitcoin Cash (#31, #33).
- Docker: a BCHN 29.2.0 image and a regtest stack that mines through the
  pool (#31).
- Ansible: Bitcoin Cash config keys and a `monitoring_p2poolv2` role (#31).
- `docs/out-of-band/`: out-of-band submission of non-standard transactions
  (#194). The design settled with the maintainer, toorik2's envelope lab
  results (BCHN, Knuth beside BCHN, Knuth alone on k-nuth/kth#1169,
  packages, a sidecar double-spend proof, one-minute blocks), and a build
  plan as checklists. Docs only; no code, no share-chain rule.

### Changed

- `/found_blocks` without `num` lists the newest 100 found blocks. It listed
  every one. `/found_blocks/summary` counts them all and pages through the
  older ones.
- The overview reloads every 10 seconds, about once per share, where it took
  30. A reload leaves you where you have scrolled to, and the search box leads
  to a page of its own that does not reload while you type. The node's status
  says when the page was drawn. A page that should have loaded again half a
  minute ago says so, with a link that does, unless the browser shows an error
  page of its own or, in Safari's engine, still waits for an answer.
- The links that change the overview's chart come back to the chart, where they
  used to lead to the top of the page. Chromium keeps the old page on the screen
  until the new one is whole, so that the top does not flash by.
- Behind the Ansible nginx role, a page asked for while the node restarts, or
  too often, says so and loads again every 5 seconds. It used to end on
  nginx's own error page and stay there. It goes out as a `503`, because
  Cloudflare puts a page of its own in the place of a `502` or `504`.
- A node waits at start for a Bitcoin Cash node that cannot be reached, that is
  still loading, that refuses its login or its address, whose release is too old
  for its network, for which BCHN switches its RPC off, or that is on another
  chain. It starts nothing that mines meanwhile, `/health` stays at `503`, and
  the dashboard and the log say what is wrong and what to do. It used to exit,
  and under systemd the unit had failed for good after half a minute. What
  P2Pool's own settings make impossible still ends the start. Asked to stop, it
  stops at once, also while that node leaves a question open.
- A found block's effort is the work in the share chain since the pool block
  before it, so a node that was off when it was found tells the same as the
  others. It was the node's own count at the moment it heard of the block:
  four nodes told 77, 79, 82 and 84 % for one block, and the second of two
  blocks heard of together had 0 %. The live effort counts the work done while
  the node was off, too.
- The overview, `/hashrate` and the totals of `/miners` take five numbers from
  the node's metrics, and a miner's page the one miner it shows, where they took
  a copy of what the node knows of every miner.
- The node's pages read only the found blocks they show, where they read all of
  them each time. They measure effort against the chain difficulty, as
  `/found_blocks` does, so a minimum-difficulty block on a test network no
  longer shows millions of percent. The overview and the blocks page show the
  average effort of the last 10, 50 and 100 finds and of all of them, and a
  block's page shows its coinbase tag.
- `/miner`, `/payouts` and the miner's page in both dashboards give the expected
  payout and income also while no miner is connected to the node. They reckon
  with the difficulty the chain asks for, not with a test network's difficulty
  of 1 for a late block, at which a page promised a billion BCH a month. The
  node's own pages write small figures as `<0.01%` and estimates with three
  digits, and on a test network they no longer call a low average effort luck.
- A share's page says how it stands in words, "confirmed" or "uncle", and an
  uncle's page leads to the share that includes it.
- The log names the dashboard's address at start, and the README, the quickstart
  and the Docker pages give it.
- A template that only brings new transactions waits for the job on the next
  share, for at most a minute, and no longer makes a job of its own every ten
  seconds. An Avalon Nano 3 hands in nothing for a second after each new job;
  on the live chipnet pool these jobs took about 9% of its time. A new block,
  new nBits or a template worth 1% more still goes out at once.
- The node hears the `hashblock` and `rawtx` feeds of its Bitcoin Cash node
  with its own code instead of libzmq 4.3.4, a C++ library that every build
  compiled. The config stays as it is: `tcp://HOST:PORT`, or `ipc://PATH` on
  Unix. Any other address ends the start; libzmq also took some that cannot
  work, such as one with port 0, and `ipc://@NAME`, a socket without a file.
  The log now says when a feed stands and warns once for each outage; before,
  a wrong address or a node without ZeroMQ went unnoticed. 16 packages are gone
  from `Cargo.lock`.
- The node is built from 387 outside packages, before this and the change above
  it was 426. The helpers of its tests are no longer compiled into it, the lock
  that keeps a second node off the node key and the peer book comes from the
  standard library, and RocksDB is built with the two compressions a store can
  hold, LZ4 and Snappy. The help texts of the programs have no colours any
  more. A build needs a C++ compiler, clang, CMake and git from the system and
  no `-dev` packages. `docs/dependency-upgrades.md` says when a package may
  come in, and a test holds it in place.
- Release builds check the integer arithmetic of the workspace crates for
  overflow (`overflow-checks = true`); dependencies keep the release default.
  With `panic = "abort"` an overflow stops the node instead of going on with a
  wrong payout, fee or share weight, so arithmetic on a value from a peer, a
  miner or an API caller must be bounded, checked or saturating.
- `onlynet = ["ipv6"]` no longer covers Yggdrasil addresses (`200::/7`), which
  are a network of their own: add `"yggdrasil"` to dial them. A host that is
  not on Yggdrasil no longer keeps or dials them.
- The store has a new table, `mined_payloads`. An update keeps the store, and
  the store format stays 15, but the release of 23 December 2026 (`b21ee7cc`)
  and older ones do not open a store that this version has opened. They stop
  with `Column families not opened: mined_payloads`. To go back, use a copy of
  the store from before the update, or start with an empty store and keep
  `payout_trees/`.
- The node refuses to start with half a login under `[api]`: `auth_user`
  without `auth_token`, `auth_token` without `auth_user`, an empty one, or a
  token not in the form `p2poolv2_cli gen-auth` prints. Such a node had no
  login at all, which left its own routes open to whoever reached it.
- A node that lists no IP address in `external_address` announces itself on
  Nostr only through a Tor proxy, and without one not at all, so no relay sees
  its IP beside its onion, I2P or Yggdrasil address. Before, only a node
  without clearnet connections did. An `onion_only` node that dials IP peers
  directly now announces itself too. Look-ups go to the relays directly when
  none answers through Tor, except on a node that opens no clearnet
  connection of its own.
- Five of the six public Nostr relays built into the node take announcements
  through Tor, where two did. `relay.snort.social`, `nostr.bitcoiner.social`
  and `relay.nostrcheck.me` replace `nostr.oxtr.dev`, which refuses the
  announcements, and `nostr.mom` and `offchain.pub`, whose operators run
  another relay of the list.
- A node tells its peers only the addresses it announces, no longer the ones
  it listens on. It used to send every peer the private and IPv6 addresses of
  its host through Identify, also beside an onion `external_address`, unless
  `onion_only` was set.
- Docker Compose: the node listens on IPv6 beside IPv4. Take
  `P2POOL_P2P_HOST=0.0.0.0` out of an older `.env` for that; with it the node
  listens on that one address, as before.
- `/metrics` lists the newest 100 found blocks and the newest 100 orphaned
  ones instead of every one, so a scrape does not grow with the age of the
  pool. `found_blocks_total` and `orphaned_blocks_total` still count all of
  them, and `/found_blocks` still lists them. From upstream p2poolv2; the
  orphaned blocks are this fork's.
- A dial that fails is logged at debug level, no longer as an error. A node
  tries many addresses it learned from other nodes, so a healthy one filled
  its log with them. The node still warns of a peer from `dial_peers` that it
  cannot reach, now with the cause, and of a peer that seems to run other
  share-chain rules. From upstream p2poolv2.
- The fork's licence is recorded where tools read it: a root `LICENSE`
  holds the AGPL-3.0 text, every crate's `Cargo.toml` and the Docker images
  say `AGPL-3.0-or-later`, and the fork's own source files carry the
  `AGPL-3.0-or-later` SPDX header. Files from upstream P2Poolv2, and files
  holding code its contributors gave under upstream's terms, keep
  `MIT OR Apache-2.0` with `LICENSE-MIT` and `LICENSE-APACHE`. The README
  always said AGPL-3.0; the root licence file had gone with upstream's
  relicence merge.
- A Job Declaration connection in either mode, or a Mining connection that
  sets its own jobs, must negotiate `0x4C54` (CHIP-2026-12 Serving Bitcoin
  Cash): one that does not gets `RequestExtensions.Error` requiring it and is
  closed. Coinbase-Only connections are granted `0x4C54` for `0x0A` and
  chunked `0x5052` replies. A Template Provider that does not grant `0x4C54`
  is no longer used. There is no setting to serve them without it: each
  refusal logs a warning that names the client's address, its role and what
  it sent (extensions without `0x4C54`, no extension, or a message before
  `RequestExtensions`), and a refused Template Provider is logged with its
  address and its answer. A config that still sets `[stratum]
  sv2_backward_compatible` loads, and the node warns at start that the key is
  ignored.
- Every `STR0_255` the node receives, and the `0x0002` worker name, must be
  printable ASCII (`0x20` to `0x7E`); any other byte closes the connection.
  A worker name that is not UTF-8 used to refuse the share only.
- Covenant payout tree fee rates are counted per 1,000 bytes (1,000, 2,000
  and 3,000), as CHIP-2026-12 states them. The trees, their transactions and
  the payout rule tag are byte for byte the same; `/payout_trees` reports
  `fee_rate` and `execution_fee_rate` in satoshis per 1,000 bytes.
- The share ntime limit and the carried BCH header time check follow the
  Faster Blocks future time limit (CHIP-2025-03): two hours ahead before
  one-minute blocks, twelve minutes after, with the transition floor.
- The node's version names the commit it was built from:
  `0.0.1-alpha+0123456789ab`, from `p2poolv2_lib/build.rs` (`git rev-parse`,
  or `P2POOL_GIT_COMMIT` where `.git` is absent, as in the Docker image,
  whose CI builds pass the commit). Peers see it in Identify's agent
  version and the dashboard's peer list, Electrum clients in
  `server.version`, a Template Provider in `SetupConnection.firmware`, and
  the node logs it at start with its share chain line. Every build of a
  release refreshed on one tag had called itself `0.0.1-alpha`.
- A connection that fails with a Noise `decrypt error`, the only sign that
  two nodes hash different P2P protocol strings into the handshake, is
  logged with a hint that the peer may run other share-chain rules.
- The CLI `gen-auth` command refuses a user name containing a colon, which
  basic authentication cannot carry, before it writes any file. From
  upstream p2poolv2.
- The minimum supported Rust version is 1.89, which `aes` 0.9.4, pulled in
  by `snow`, already needed.
- The config refuses stratum difficulties that cannot work together: a
  zero `start_difficulty`, `minimum_difficulty` or `maximum_difficulty`, a
  minimum above the maximum, and a start below the minimum or above the
  maximum. An unset `maximum_difficulty` is checked as its default, 2^32.
  The node and the sim stop at start with a message naming the setting.
  Taken from upstream p2poolv2, with the default maximum added here.
- The libp2p timeouts and limits a compatible peer must match are set in
  code, with a test pinning each built configuration: the request-response
  timeout (10 s) and concurrent streams per connection (100), the Ping
  interval (30 s) and timeout (20 s), the Identify interval (5 minutes) and
  cache (100 peers), and Yamux's 512 streams per connection. The Yamux
  receive window (1 GiB), reading after close and 16 KiB frames, which
  libp2p-yamux cannot set, are pinned by the same test, and the build fails
  if the Identify interval reaches the 600-second idle timeout. Every value
  is the one the node already ran with, so nothing changes on the wire; a
  libp2p upgrade can no longer move them silently. The porting spec lists
  them (section 01). No share-chain rule change (#264).
- A Bitcoin Cash node whose `pool_signature` names no operator (unset,
  empty or the old default `P2Poolv2`) writes a generated operator name in
  the coinbase tag instead of `Unknown`: two words joined, such as
  `GoldenHarbor`, picked at random on the first start and kept in the file
  `operator_name` beside the store, so explorers can tell the blocks of one
  node from those of another. `pool_signature = "Unknown"` keeps the line
  `Unknown`, byte for byte as before, and generates no name. Every
  generated name is at most 19 letters, so the coinbase name rules never cut
  it or read it as an address. The tag stays within its 64 bytes and is not
  a share-chain rule, so peers accept shares whatever their operator line.
  The Bitcoin chain is unchanged (`docs/stratum.md`, "The operator line").
- `mode = "hydrapool"` is refused at startup on every chain, Bitcoin too, not
  only on Bitcoin Cash. Hydrapool's code stays as upstream has it, but no
  configuration turns it on; nodes run the share chain only.
- A Bitcoin Cash template too full for the pool's coinbase is trimmed
  instead of withdrawn: the node drops BCHN's transactions with the lowest
  fee per byte, never one a kept transaction spends, until the coinbase
  fits with 1,000 bytes to spare, and pays the window on the coinbase value
  less the dropped fees. BCHN may now run with `-percentblockmaxsize=100`.
  Template Provider and light templates are not trimmed. No share-chain
  rule change (#300).
- The README, quickstart and requirements recommend
  `percentblockmaxsize=100` for BCHN, with regtest measurements of a full
  mempool at 50% and 100%; the Docker stack's mainnet and chipnet BCHN
  configs set it.
- A P2P frame whose payload has bytes left over after its message is
  refused, by the request-response codec and by `RawMessage`, so each
  message has one accepted encoding. Nodes never sent such bytes, and the
  porting spec already told senders not to, so the protocol string is
  unchanged. No share-chain rule change (upstream `p2poolv2` #864).
- DNS seeds are looked up in parallel, with the resolver `/dns`
  `dial_peers` use (hickory, configured from `/etc/resolv.conf`) instead of
  getaddrinfo, and each seed's addresses are dialed as it answers, so a slow
  or unreachable seed no longer delays finding peers. A `host:port` seed
  entry keeps its port (upstream `p2poolv2` #855).
- `dial_timeout_secs` is the only connection setup timeout, for dials and
  inbound upgrades alike. libp2p's own 10-second timeout used to cut every
  dial at 10 seconds whatever the setting; the default and
  `config.sample.toml` are now 10, so a node on the defaults behaves as
  before, and a node behind Tor can raise it (upstream `p2poolv2` #850).
- The stale-tip retry asks the share-chain peers in turn, in peer-id order
  starting after the node's own id, instead of a peer picked from the clock
  that could repeat (upstream `p2poolv2` #847).
- The log lines for a closed peer connection say why it closed: an active
  close, a keep-alive timeout or the kind of I/O error (upstream `p2poolv2`
  #858).
- The Docker stack can build BCHN from the BCHN team's chipnet-only 29.2.1
  preview (`BCHN_VERSION`, `BCHN_DOWNLOAD` and both checksums, commented in
  `docker/.env.sample`). BCHN 29.2.0 cannot follow chipnet's one-minute
  blocks: its RPC is off there since 2026-11-15, and with `-expire=0` it
  refuses every block from 332,451. `docs/requirements.md` says which node to
  run on chipnet.
- A Bitcoin Cash node offers request-response 1.1.0 alone, the only
  version its peers can pick, and sends each request together with its
  stream's protocol proposal (multistream-select `V1Lazy`), so a relayed
  share no longer waits one round trip for the peer to accept the protocol
  first. Who can peer with whom is unchanged, and Bitcoin nodes keep
  upstream's negotiation. No share-chain rule change (#243).
- CI builds less twice. The dashboard pictures come from the workspace test
  build instead of a second build of `p2poolv2_api` on its own; coverage and
  the covenant job build with line tables only; and the pure-Rust crates the
  libauth VM checks signatures and hashes with are optimised in dev and test
  builds, which the covenant tests spent most of their time in. `run-swarm`
  starts a prebuilt sim node from `SIM_BIN`, as `failures` does, so a swarm
  workflow can build it once for all its runs (#239).
- A failed RPC request to the node logs the method and every cause under
  the request error (refused, closed before answering, timed out), and
  `BitcoindRpcError::Transport` carries the same text (#241).
- Coverage leaves out the `*_regtest_test.rs` tests, in CI, Codecov and the
  justfile. They need a regtest node, run in the nightly and e2e jobs rather
  than the coverage job, and so say nothing about coverage (#229).
- The payout tree and per-share donation regtest tests run on Knuth first
  and on BCHN second, and mine their own blocks over `submitblock`; the
  nightly Knuth row builds k-nuth/kth master e48d8496, which carries
  k-nuth/kth#1131 (#227).
- A Bitcoin Cash node requires `[stratum] sv2_port` and refuses to start
  without it; Stratum V1 on `[stratum] port` is optional and off in the
  samples, Docker, Ansible and Umbrel configs. A node that keeps Stratum V1
  on logs a warning, as it is plain text, and the dashboard's Help page shows
  Stratum V1 only then. A config with only `port` must add `sv2_port` (3336
  in the samples). Bitcoin, as upstream, needs `port` or `sv2_port`. The
  Umbrel apps publish Stratum V2 on 3345 and 3346; their Stratum V1 ports
  stay published for an operator who turns it on (#223).
- Bitcoin Cash mainnet serves Stratum V2 alone: a mainnet node refuses to
  start with `[stratum] port` set. Chipnet, scalenet and regtest keep
  Stratum V1 as an opt-in for test miners, with a warning that calls it
  legacy. The mainnet Umbrel app no longer publishes 3340; the external node
  app keeps 3341 for chipnet (#230).
- A Bitcoin Cash node refuses `mode = "hydrapool"` at startup: it runs the
  share chain only. Hydrapool, upstream's standalone pool mode, stays for
  Bitcoin (#224).
- Chipnet has a share-chain P2P port of its own, 6886; mainnet, regtest and
  scalenet keep 6884, so one host runs a mainnet and a chipnet node on their
  defaults. Built-in and `dns_seed_hosts` seeds and the virtual port of the
  onion service follow the network, and `config.sample.toml` (chipnet)
  listens on 6886. A chipnet node on 6884 keeps working with its peers'
  `dial_peers` naming that port; peers it reaches through seeds or Tor dial
  6886.
- `pool_signature` is the operator line of the coinbase tag and, with the
  new `node_label`, follows the coinbase name rules: an operator line of
  what the node and chain lines leave of the 64-byte tag, never fewer than
  24 characters (the 16-byte limit is gone), a label of at most 8, only
  letters, digits, spaces, `.`, `_` and `-`, and no word of 20 or more
  characters made only of base58, hex or CashAddr characters, so no address,
  email or URL goes on chain. A name never stops the node: one too long is
  cut to fit, one that still breaks a rule is left out, each with a warning
  at start, and the node software keeps its version when its name is cut.
  The node line is fitted first, so the operator line is the last line cut.
  Blanks (the ASCII space, tab and line breaks) and slashes at the ends of
  a name are dropped (`/MyPool/` is `MyPool`); a `pool_signature` with `/`
  inside or `:`, written before, is now left out. Unset, empty, `P2Poolv2`
  (the old default) or left out, the operator line is `Unknown`.
- The coinbase tag rules are the crate `p2poolv2_coinbase_tag`, with no
  dependency, for the Job Declaration clients that mine on a node to fill
  their tag with the same code. `coinbase-tag-examples.tsv` in it gives the
  exact tag, chain line or check result for a list of inputs, for programs
  in other languages to test against.
- A declared Stratum V2 job is checked for a coinbase tag in its scriptSig
  prefix, after the height push: a push with the `P2Poolv2` line, operator
  and node lines of its own under the name rules, and the chain line of the
  node, which the tag of every job the node sends shows. A job without one
  is accepted all the same, as the tag is not a share-chain rule; the
  reason, that explorers will not attribute its blocks to the share chain,
  is logged as a warning the first time on a channel.
- The node writes the coinbase tag of a job declared on `0x5052` or
  `/jd_prepare`. `RequestPayoutOutputs` and `VerifyPayoutOutputs` carry
  `coinbase_script_head` (at most 23 bytes), `operator_name` and
  `node_subversion` in place of `coinbase_prefix`, and their success
  replies end with `coinbase_prefix`: the head, then the push of the tag
  fitted from those names with the node's chain line, a name cut or left
  out but never refused. `/jd_prepare` takes schema version 2 only, with
  `script_head`, `operator_name` and `node_subversion`, and answers
  `script_prefix` (#238).
- `/metrics` finds the coinbase outputs after the coinbase tag at whatever
  length the tag has, and `start_api_server` no longer takes the pool
  signature.
- A Bitcoin node stops mining on a block template that marks required (`!`
  prefix) a rule P2Poolv2 does not implement, and logs an error naming the
  rule, instead of building blocks that may be invalid (from upstream).
- Stratum rejects a share whose extranonce2 is not the 8 bytes announced in
  `mining.subscribe`, and a coinbase with bytes left over after decoding, so
  a miner can no longer shift which coinbase bytes are read as nSequence and
  nLockTime (from upstream).
- Connections Kademlia opens for a lookup close once no query needs them, so
  `target_outgoing_peers` and its /16 rule set a node's outgoing peers; the
  peer stays in the routing table. A lookup only discovers addresses: no
  handshake, no sync, and share-chain traffic goes only to peers that sent a
  handshake. A peer the node fails to dial and has no connection to leaves
  the routing table (#154).
- At a chipnet minimum-difficulty mark P2Pool switches its jobs to the
  limit's nBits itself, also with a Template Provider, without waiting for a
  new template; mainnet and regtest are unchanged (#156).
- The header rules of the weak shares a share carries are checked on several
  cores, one fewer than the node's CPUs; the verdict is unchanged (#127).
- A new share with 50,000 bytes or more of coinbase outputs is relayed
  without them, and peers rebuild them from their PPLNS window (message
  segment `without-payouts`; nodes restart together, no store change, #131).
- A new share lists the weak shares it carries by hash, sending whole only
  the ones peers probably lack (message segment `weak-by-hash`; nodes restart
  together, no store change, #121).
- A share a peer sent is relayed once its header checks out, before its body
  is validated, and uncles come only from fully validated shares (#128).
- A Stratum V2 Job Declaration client stays on the pool as the share chain
  moves: declared jobs and job tokens are kept per connection, and a tip
  change answers `stale-chain-tip` or `template-unavailable` (#115).
- The Docker image runs the node as `p2pool` (uid 1000); a `p2poolv2_data`
  volume from an earlier image must be removed or given to uid 1000 (#109).
- The Umbrel apps' dashboards move from ports 46890 and 46891 to 36890 and
  36891, out of the 40000 to 49999 range umbrelOS 2.0 keeps for Umbrel
  Machines (#137).
- A node's default never gives a miner more than the minimum's work over the
  ceiling's, so in a pool too small for 10-second shares at the ceiling every
  miner mines at the minimum (#94).
- A node lowers a miner's payout level when it would expect fewer than 3
  payments a month at it (#83).
- A node gives a miner that would make more than 4 shares per pool block, or
  300 a month, a target up to `C` times harder, so big miners make fewer,
  heavier shares (#82).
- The weak pool remembers at most 1,024 peers' rate limits, a flood of held
  weak shares pushes out its sender's own first, and unknown parents are
  asked for at most once a second (#90, #113).
- Weak shares are checked more cheaply: one whose parent is too deep is
  dropped first, and window weights are cached per parent and BCH block
  (#90).
- The PPLNS window finds a payee's key with one lookup instead of a scan, so
  large windows load in seconds instead of minutes (#101).
- A Bitcoin Cash node writes upstream's script history index only while it
  serves Electrum (#88).
- Coinbase-Only Job Declaration is taken only from `[stratum]
  sv2_coinbase_only_from`, by default this computer; `["0.0.0.0/0", "::/0"]`
  restores the old behaviour (#64).
- `public_dashboard` also opens `GET /peers` and a tokenless `/ws` (#55).
- A node withdraws mining work after 60 seconds without a template from its
  node or its Template Provider, so miners can fail over (#69, #71).
- The configs, packaging, terminal UI and docs offer only P2Pool mode;
  Hydrapool's code stays as upstream has it (#53).
- The SAFA tools refuse a one-thread deployment (#48).
- A node remembers candidate reorgs it refused for depth, so a repeat costs
  a lookup (#39).
- A share naming a parent or uncle the node has no header for is dropped and
  its headers fetched, instead of buffered (#38).
- A Bitcoin Cash node learns its node's headers, for up to 5 minutes, before
  it dials peers (#38).
- A peer's share body is stored only once its BCH prev is known; share
  headers never wait (#37).
- A share counts as a found block only once BCHN accepts it (#37).
- The Template Provider reserves 0 SigChecks for the coinbase instead of
  1,922 sigops (#37).
- A job that does not fit BCHN's block size limit withdraws work instead of
  stopping the node (#37).
- A declared token job must pass the token-share ASERT band before BCHN
  checks it (`invalid-token-asert`, #37).
- The SAFA covenant counts CHIP-2025-03 ticks for its band, claim lock and
  target easing. Chipnet has a new tSAFA deployment with it (#402), and
  mainnet's activation block is not pinned yet (#141).
- Node-local one-minute changes: payout trees spend 60,000 ticks after their
  block, the found-block verifier counts 6,000, and `/hashrate` reports
  `block_interval_secs` (#136).
- A new store learns its BCH tip region first, in chunks of 2,000 headers,
  and a walk that stops is finished in later rounds (#136).
- Synced with upstream P2Poolv2 through `75c4d7ea`: header sync serves every
  share at a height and pages inside one, in place of #74's order (message
  segment `headers-resume`, nodes restart together; testnet5 left out, #152).
- Synced with upstream P2Poolv2 through `fdbf85df` (v0.18.0 and the
  Whatsminer change): host names in `dial_peers`, and a `d=` or `th=`
  difficulty that `mining.suggest_difficulty` no longer overrides; testnet5
  is left out (#120, #134).
- Synced with upstream through `c2287b28` (v0.17.0): Electrum header and
  script-hash subscriptions, libp2p 0.57, the coverage gate and the nix crane
  build; testnet5 is left out (#88).
- Merged upstream main `c0c70cdb` with git: an Electrum server for the share
  chain, Ansible installs from source and a nix devShell (#37).
- Synced with upstream through `61810c56` (v0.16.2); the fork keeps version
  `0.0.1-alpha` (#19).
- `network.dial_peers` is optional, Hydrapool shares go to their own PPLNS
  worker, Bitcoin genesis shares load from `.dat` files, and the sim build
  compiles short depths (from upstream, #19).
- A found block's payout tree is kept before the block is submitted and
  stays open until every transaction is confirmed; a tail too small for its
  fee goes to the largest payee (#33).
- Stratum V2 extended channels refuse a coinbase prefix or suffix over 65,535
  bytes; standard channels and Stratum V1 carry the whole coinbase (#33).
- Share transactions are ranked by the share units they burn per byte, and a
  full pool evicts only for a transaction that outranks the lowest (#30, #33).
- The SAFA covenant tool is Rust (`p2poolv2_safa`, `cargo safa`), on the BCH
  2026 VM of libauth-rs, and verifies merge-mining format v2 with the token
  rules agreed with Pickaxe (#33).
- `p2poolv2_netsim` treats the hybrid payout as the Bitcoin Cash payout rule
  (#33).
- The organise channel and pending buffer are bounded in bytes, 64 and 128
  MiB, as well as by count (#33).
- Bitcoin Cash defaults: a 1% donation instead of 1.5%, and a 1% operator
  fee when `fee_address` is set without `fee` (#33).
- Prometheus names drop Bitcoin: `found_blocks_total`,
  `found_block_time_seconds` and the `payout_address` label. Dashboards of
  your own need the same renames (#33).
- Miners are keyed by the canonical text of their payout script, so every
  spelling of one CashAddr is one miner (#33).
- `bch-trade` signs with Bitcoin Cash Schnorr instead of ECDSA (#33).
- `config.sample.toml` is a Bitcoin Cash chipnet node; upstream's Bitcoin
  sample is `config-bitcoin.sample.toml` (#33).
- The developer tools are Rust (`p2poolv2_tools`: `cargo sim`, `cargo
  mock-bitcoind` and the log analysers); see `docs/tooling.md` (#33).
- The sim swarm and its nightly run Bitcoin Cash against BCHN (#33).
- The candidate chain refuses a reorg forking more than `PAYOUT_DEPTH` below
  the confirmed tip (#32).
- Stratum `maximum_difficulty` defaults to 2^32, and a session's difficulty
  is at least 1 (#32).
- The Docker stacks run BCHN on regtest, chipnet or mainnet, and the Ansible
  role installs this fork's release (#31).
- The Grafana dashboards link found blocks to Bitcoin Cash explorers and
  show amounts in BCH (#31).
- The sample configs offer BIP 320's version rolling mask, `1fffe000` (#31).
- README rewritten for the Bitcoin Cash fork (#31).
- The Rust/WASM dashboard looks and behaves like the node's own and takes
  its stylesheets from the node's assets (#25).
- Docs: a payout is spendable 60,000 ticks after its block, about 17 hours:
  1,000 one-minute blocks on chipnet, and 100 ten-minute blocks on mainnet
  until its switch on 2027-05-15. The quickstart, the miner options and
  requirements pages, the website and the design pages said 100 blocks, a
  tenth of the wait on chipnet. Chipnet's difficulty-1 rule is no longer
  called a 20-minute rule: the gap is twice the block interval, 2 minutes
  after a one-minute block.

### Removed

- A third of `dashboard.css`: the styles of the JavaScript dashboard, which left
  the repository in October. A test names every style that no page wears.
- The JMeter Stratum V1 load test (`load-tests/jmeter-testing/`) and its
  `jmeter-bench` driver.
- The Umbrel external app's Stratum V1 port 3341.
- The `bch_share_chain` setting: a config that still sets it is refused at
  start-up, and the Docker, Umbrel and Ansible store folders are named after
  the network alone (#82).
- The Node SAFA tool `tools/safa-auxpow` and its v1 regtest harness, replaced
  by `p2poolv2_safa` (#33).
- The decoded copy of every template transaction kept for Stratum V2 (#33).
- The `store.background_task_frequency_hours` option (from upstream);
  configs that set it still load (#19).
- The `[sim] coinbase_maturity` option (#19).

### Fixed

- The WASM dashboard's live indicator no longer turns offline after signing
  in from Settings: the live feed for the previous connection is cancelled,
  and it cannot write the header state or recent shares after a new
  connection takes over.
- The WASM dashboard's live feed reopens at once, at most two reopens in a
  row, when the node or a reverse proxy closes a healthy socket (reverse
  proxy config reloads close WebSockets with 1001 Going Away), so the
  indicator stays live through a reload instead of flapping offline and
  back. A socket that keeps dropping shows the feed as offline and retries
  after five seconds.
- Stratum V2: a client has 30 seconds to take a message that the node sends.
  After that its connection ends, and the shares and solutions that came with
  the message being answered are still taken.
- Stratum V2: the payout outputs of a job token are built outside the job
  registry's lock, and the answer to one message is written before the
  connection's next message is handled. When 4,096 job tokens are given out,
  a further client gets one and the connection that holds the most gives one
  up. Transactions for a declaration whose token is gone are answered with
  `DeclareMiningJob.Error`, and the connection stays open.
- The node's own pages mark a share as a block only when BCHN accepted that
  block, as the WASM dashboard does. They marked every share whose header met
  the target it claims: at a test network's minimum difficulty, nearly every
  share.
- On a phone, the dashboard's search is back: a rule meant for the Admin link
  hid it.
- The terminal UI's Blocks tab asks for the newest 100 blocks, where it asked
  for every one. It refuses an answer of more than 4 MiB, so it would have
  shown an error for good from about 9,600 found blocks on.
- On a phone, the tables of the node's pages and its lists of miners and workers
  show every column: a row takes a few lines, where it broke each hash into four
  pieces and hid the last columns past the edge. On a laptop, a shortened hash
  or address in them no longer drops its last letter onto a second line. In both
  dashboards, a page of shares or of peers is as long as its table, which used
  to scroll in a box of its own, and the list of miners has no gaps between its
  rows. In a wide window the column heads of a list stay in sight.
- A shortened address keeps its prefix and two letters more, in both dashboards:
  `bitcoincash:qr...verfuy`. It kept ten characters, which on mainnet left every
  address beginning with `bitcoincas`.
- "Get a transaction mined" shows the line to sign, the field for its signature
  and the wallets' buttons below the button they belong to. The browser had
  squeezed them into columns beside it, because their paragraph stood inside
  another, and on the visitors' form the buttons touched each other.
- A miner's page in the WASM dashboard shows the base weight of a share under
  that name. It was called difficulty, which every other page writes as `11.1k`.
  In both dashboards the page's amounts read like those of the other pages:
  `17,472 sats` or `0.0125 BCH`, where it wrote `1250000 satoshis`.
- Both dashboards keep a margin on every screen: between a tablet's width and a
  large monitor's their panels touched the window's edges. On a laptop the
  overview's five figures stand in one row, where the fifth stood alone in a
  second. On a phone they stand in pairs, and the menu bar takes a quarter
  less of the screen.
- An address under `/dashboard` that has no page answers with a page that says
  so, where the answer was empty, and one that ends in a slash leads to the
  page without it. A search for what is neither an address nor a hash says that
  in plain words.
- The search and the lookup of a miner on the node's own pages take what people
  paste: the user from a miner's settings, an address in capitals, broken into
  two lines or in a payment link. They called these mistyped. The search takes
  the height of a share or of one of the pool's blocks, too.
- The overview of both dashboards said "3 rejected of 10 shares" for 10 accepted
  and 3 rejected. It says how many were accepted and how many rejected.
- The tooltips of the overview's chart, in both dashboards, name the moment
  under the pointer. They named the one before it, 18 minutes earlier on a
  day's chart, and never the newest. A tooltip also stays inside the chart.
- On a phone, the overview's chart can be read, in both dashboards: its numbers
  are 9 to 14 pixels tall and stand in the plot, which takes the whole width,
  the chips under its tabs wrap instead of making the page wider. On the node's
  own pages a tap shows the values in WebKit too, with a button for a closer
  look.
- Firefox no longer stands still on the overview's chart. Now and then a load
  took it several seconds: each strip of the chart reached back through `:has()`
  to the marks it lights up, and Firefox weighed those 160 rules again for each
  part of the page that was still coming in.
- WebKit, Safari's engine, loads a third of the data as one of the node's pages
  loads again. It asks for the stylesheets and the logo every time and got them
  whole, twice the data of the page itself, and WebKit's test build crashed as
  it read them again, in about one reload of seventy. The node tells such a
  browser now that the copy it has is still the right one. The pages' links to
  these files change by themselves with each file, where a number had to be
  raised by hand.
- A miner's share address goes into its user identity, after a comma:
  `<payout address>.<worker>,p2p=<share address>`. The Help page of both
  dashboards, the sample configs, the Umbrel packages and the guides named the
  password, which Stratum V2 does not have, so a miner set up that way was
  refused for want of a share address. The Help page shows `fee-tolerance=` with
  `<percent>`, because a `%` in its value is refused.
- The Help page, its settings builder, the sample configs and the guides say
  that a Bitaxe cannot mine at a node without a Stratum V2 authority key,
  because its firmware always encrypts, and the settings for a Knuth of one's
  own that Knuth serves miners only in a version after v1.11.0. The settings no
  longer put a host name where Pickaxe and Knuth listen: both read an IP address
  only.
- The Pool hashrate card of both dashboards says that its figure comes from the
  last 120 shares, about 20 minutes, not the last hour, and the field to look up
  a miner no longer shows chipnet addresses on every network.
- The lines of the overview's chart stop where the node was off, and no tooltip
  names a value from another time there. They joined the last sample before with
  the first one after, as if the node had watched all along. The share chain's
  chart covers that time, as the node has its shares. "Last hour" is an hour,
  where it was the newest 60 samples, and the newest block stands on the chart.
- The lines of a day's, a week's and a month's chart keep their shape from one
  load to the next, where every point moved a little once a minute. The hashrate
  axis has lines at 2 and 5 of each power of ten, and the share chain's heights
  are written in full, where `109k` stood for hours.
- "Wallet connection" goes on waiting for the signature after a tap on its link.
  In Chromium and in Safari's engine that tap had ended the page's reloads, so
  the wallet signed, the node sent the transaction, and the page never said so.
- In both dashboards, the button of a search stands beside its field, where it
  was a bar across the page. The tiles of a share and of a miner are as wide as
  their values need, with none broken over two lines from 768 pixels up. The
  words that explain a figure are smaller than the figure, the cells of a
  table's row stand on one line, and the rings, underlines and circles that were
  blue are green.
- The pages can be printed: their letters are dark on paper, where they came out
  a pale grey.
- The pages look right in more browsers: with a browser's letters set larger, in
  Firefox 115, which Mozilla still keeps up for Windows 7 and 8 and old Macs, in
  Safari before 15.4, and in Tor Browser at its safest level, which draws no SVG
  and printed the text of every tooltip of the chart.
- While a first start reads the block headers, every page says so.
- A store that cannot be opened ends the start with one line in the log that
  says why, where the node panicked and the log held nothing.
- `/payouts` and `/miner` name no payee before the first share of a share chain.
  They gave the address of the genesis share the whole of the next block, which
  no block pays.
- The figures a small miner plans with, in `/miner`, `/payouts` and both
  dashboards:
  - The expected income a month goes by the miner's own hashrate in the payout
    window. It was the miner's part of a window of the last hours, or days, at
    the pool's hashrate of the last 20 minutes: up to 3.8 times too much when
    chipnet's pool had grown fourfold, and 38 to 68 % of the truth for three
    hours when most of it had left.
  - The payments a month count the pot that the draw shares out, not the payout
    level alone. A miner told to expect 1.5 payments in 30 blocks had 17.
  - The monthly swing has the luck of the pool's blocks in it once, where it had
    it twice for a miner that the draw pays, up to 41 % too much.
  - While the genesis share is in the window, up to two weeks after a share chain
    starts, its fixed time no longer counts as the start of the window. It made
    the swing 11,026 % in a chain's first minutes.
- The node's pages of a miner and of the payouts say when the newest share is
  old, as in a first sync, during which they name parts and incomes many times
  too high.
- A weak share's difficulty on a share's page is the one its hash reached, in
  both dashboards. It was that of a whole share, which it fell short of.
- `/metrics` names the finder of a block by the address that every page and
  route shows, `bitcoincash:` or `bchtest:`. It gave the old format, which the
  lookup of a miner refuses. Queries that name a finder need the new one.
- The menu of the node's own pages stands still from one page to the next. In a
  window of 1,024 to 1,920 pixels it moved by up to 463 of them.
- "Check it" and "Send it" on "Get a transaction mined" lead to their answer,
  which was below the edge of a phone's screen.
- The Pickaxe command on the Help page names chipnet on a chipnet node: without
  `--chipnet` Pickaxe took it for mainnet, and showed every miner with a refused
  donation channel. The page says that all devices behind one Pickaxe are one
  worker and, first of all, what P2Pool is.
- In the ring of the Blocks chart, a slice that is all of it has no line across.
- `cargo safa claimer` works beside a BCHD node, as the pool does. It refused
  one at the start, because BCHD calls the networks `mainnet` and `chipnet`
  where BCHN and Knuth say `main` and `chip`, and it would have stopped at the
  first move of the vault, because BCHD 0.22.4 has no `getmempoolentry`. On
  chipnet it takes a later BCHD: 0.22.4 does not know the one-minute blocks.
- "Sign with WizardConnect" and "Sign with WalletConnect" say what became of
  the transaction, as a pasted signature does. One whose check takes longer,
  which the node keeps and checks again, was called a signing that did not
  complete, and one that the pool was not told of was called handed to the
  pool.
- A WizardConnect or WalletConnect connection of the dashboard ends in the
  wallet too. A visitor's wallet went on showing the finished connection as
  active: WizardConnect got no goodbye, or one that was cut off, and
  WalletConnect no deleted session. An operator's pairing is kept for later
  tickets only while it is of use. It goes when the wallet ends it, does not
  answer or owns no shares here; before, every further ticket waited five
  minutes for such a wallet until the node was restarted. It stays when the
  wallet refuses one request, for which WalletConnect had to pair again. A
  WalletConnect session on another network, or without the methods the node
  needs, is refused at the wallet too, not on the page alone.
- A WalletConnect wallet that sends faster than the node reads no longer fills
  the node's memory: at most 16 of its messages wait, and the rest are dropped.
- An operator's WalletConnect pairing works for later tickets as well. The
  relay takes messages for a session only from the two that made it, and the
  node logged in as somebody new for every ticket, so the relay refused the
  second one (`Topic(NotParticipant)`). A pairing that the relay refuses is
  dropped, and the next ticket pairs again. Two tickets at once go to the
  wallet one after the other, because the relay hands an answer to the newest
  connection alone; the page of the second says so.
- The node confirms a message of the WalletConnect relay with the id as the
  relay sent it. It gave the relay's number back as text.
- A wallet whose first shares are only minutes old is told when they count:
  about 17 minutes after they were found.
- Wallet connections that nobody finishes no longer keep others from connecting
  a wallet. The node keeps 64 of each kind, and one that no wallet answers held
  its place for ten minutes, so 64 presses of a button closed the way for
  everybody, the operator too. Eight places are now for the operator's
  transactions alone. When none is left, a connection makes room whose page has
  shown how it ended, or else one that no wallet has answered and whose page
  nobody has looked at for a minute, and last one that ended more than a minute
  ago and whose page nobody has looked at since. Somebody who answers as a
  wallet, or keeps the pages loaded, can still take the places of other
  visitors.
- WizardConnect works while one of its two relays is down. Wallets use
  `relay.riften.net` and `relay.cauldron.quest`, and the node knew only the
  first.
- CashConnect wallets can pair with the node. It named the network as
  WalletConnect does (`bch:bitcoincash`), while CashConnect takes the address
  prefix alone, so Cashonize refused every pairing and asked for a wallet on
  another network. Once a wallet has asked, the page says that the link is used
  up. It went on showing a link that did nothing after the user had declined it.
- Every CashConnect pairing of an operator has a key of its own. All their links
  named the same one, and such a link holds no secret. So somebody who had read
  that key at the relay could pair before the operator's wallet did. One message
  of theirs with a time ahead also made the node ignore the operator's wallet
  until that time.
- A CashConnect wallet hears when a ticket ends its connection. It went on
  showing P2Poolv2 as connected. The operator's pairing stays when the user
  refuses one request, as it does with the other two.
- Two tickets of an operator over one WizardConnect pairing no longer get in
  each other's way. Two requests of the same second had the same number, so one
  of them failed, and a ticket that ended later could keep a pairing that the
  other one had just dropped. Over CashConnect, it could drop the wallet that a
  newer ticket had paired.
- A ticket that waits for an earlier one over the same WalletConnect pairing
  shows a pairing code of its own as soon as that pairing is gone. Only the
  first in the line did, and the others waited for its wallet too. After 25
  minutes it gives up with the reason on its page; it could wait until the page
  was gone, and still ask the wallet later.
- A WalletConnect pairing is dropped when the relay refuses to hand out its
  messages, for which every later ticket failed for up to a week. It stays when
  the relay only has too much to do.
- A wallet's relay that stops reading is given up after 15 seconds, and a
  WalletConnect or CashConnect relay that sends without end no longer fills the
  node's memory.
- Wallets show the picture of P2Poolv2 beside its name.
- A node that syncs no longer drops honest peers over an uncle at the height of
  a trusted share. The node refuses that uncle, and every honest peer serves it.
  When a page of headers ended with it, or held it and brought nothing new, the
  node took the peer for one on a refused branch and asked it for no more
  headers and shares until the connection closed. In a first sync with two
  peers that hit the slower one. A share on top of the uncle still counts
  against a peer. No share-chain rule, message or store change.
- A node whose API port an outgoing connection of the same computer holds waits
  for it for up to 70 seconds, and no longer ends right after its start with
  `Address already in use`. It still ends when the port is taken after that, and
  at once when a server answers on it. The Electrum server waits in the same
  way and goes on trying after that. The default ports of both, 46884 and 50001,
  lie in the range from which Linux takes the ports of outgoing connections.
- `nix build` can build the node again. The flake handed the crates Rust and
  Cargo files and the genesis blocks only, so the build stopped at the first
  other file that a crate includes. It hands over all committed files now, and a
  workflow builds the package every week and when the flake changes.
- `/miner` and `/payouts` count payout addresses that lock with one script as
  one payee, as the coinbase does. A hand-made share can name a script under
  another network class; `/payouts` then listed the same address twice, each
  with a part of its weight, and `/miner` found only one part of it.
- `/miner` asked by a share address no longer gives a payout level, payments a
  month and the swing of the draw to a miner whose payout address receives a
  donation or fee. Such an address is never drawn. The share address now gives
  the level of the payout address its newest entry pays.
- `/miner` asked by a share address gives the payments a month, and the draw's
  part of the monthly swing, of the payout address its newest entry pays. The
  coinbase draws that address as a whole, so two share addresses that mine to one
  payout address each showed too few payments and too large a swing. Income and
  `payout_fraction` stay those of the share address.
- `/payouts` spells and sorts the payees once for each new share instead of on
  every request.
- A Knuth or BCHD node that lacks the block by which P2Pool knows its Bitcoin
  Cash network is refused with the explanation that a BCHN node got. Before, the
  operator saw only the node's bare error, "block height out of range".
- On a phone the dashboard no longer runs off the side: the time range buttons
  of the chart go to a line of their own, the search field gives way, and a long
  value such as the trusted share breaks.
- A node that is stopped in the middle of its work no longer fills the end of
  its log with errors about a closed channel, such as `Failed to send block to
  BlockReceiver` or, up to once for each processor thread, `Failed to send
  validated block to organise worker`. Nothing was wrong: all parts of the node
  ended in one moment, and the busy ones found the others gone. Each worker now
  ends before the ones it hands its work to, and a check of a share that
  finishes later is dropped without an error. A failure during the stop is
  logged, which it was not.
- A share that a miner finds while the node stops is no longer lost without a
  word. The node first ended the worker that stores shares and told the miners
  last, so for a moment it took shares that it had no use for. Now the miners'
  connections end first, each after the share it has handed in, and the node
  stores the shares that still wait before it stops. The next start checks those
  that are on its share chain. A second share with the same parent is stored
  too, but it does not count when the stop came before its check. Each of the
  two waits ends after five seconds at most. The log says when that was too
  short, and when a share could not be stored any more.
- A node restarted in the middle of its first share-chain sync now finishes it.
  With more than 512 shares stored but not yet validated, it confirmed 512 of
  them after every start and then hardly any, and its log filled with
  `Pending block buffer full`. The rest was left to the shares that arrive on
  top, each of which had the stored ones checked again from the top down, one
  at a time: during a sync these walks pile up, and none got down thousands of
  shares to the confirmed tip. The node now validates such a run in windows of
  512 from the confirmed tip up, and a share that arrives above the window waits
  in the store for its turn. On a chipnet store with 23,723 such shares the old
  node stood still for 50 minutes; the new one was in sync after five. No
  share-chain rule, message or store change.
- A declared job whose template `bits` differ from the current template's on
  the same parent now gets `stale-chain-tip`. Chipnet switches to
  minimum-difficulty `bits` without a new parent. Before, a job with the new
  `bits` on a token from before the switch got `invalid-custom-job`, which made
  a Job Declaration client treat it as a bad job and reconnect. A job that kept
  its own old `bits` was accepted and took the channel back to them; it is now
  refused as stale too. Mainnet `bits` depend on the parent alone, so nothing
  changes there. No share-chain rule, message or store change.
- `/pplns_shares` refuses a `start_time` or `end_time` before 1970 with a 400
  that says so. Such an `end_time` became a number near 2^64 whose microseconds
  overflowed: the query read the wrong range, and with the overflow checks now
  on in release builds it would have stopped the node.
- The number of removed jobs is counted while they are removed. It was the
  difference of the job count before and after, and jobs that arrived in
  between made it too small or took it below zero.
- The difficulty of a paying block whose `bits` decode to a target of zero is
  defined: 2^128 - 1, as for a target of one. No accepted share changes, and no
  message or store.
- `start_gbt` no longer waits up to the full 10 second poll interval after the
  node briefly refuses `getblocktemplate` on a new block (for example Knuth
  answering `-32603` while its connected chain catches up with its headers).
  Transient template refusals now retry with doubling waits from 500 ms
  (500 ms, 1 s, 2 s, 4 s) within a 10 second window before falling back to
  the regular poll interval so a busy or unreachable node is not flooded;
  work withdrawal after 60 seconds without a template is unchanged. No
  share-chain rule, message or store change.
- After a block announcement the node asks again within half a second when the
  template it gets still builds on the old parent, up to four times in ten
  seconds. Knuth announces a block before its templates build on it, so the
  pool took the old template for the new one and kept its miners on the old
  parent until the next poll, up to ten seconds. No share-chain rule, message
  or store change.
- One failed `getblockheader` call for a new template's parent no longer takes
  mining work away from every miner (#370). The Bitcoin Cash template relay
  now retries learning the parent header up to four times with doubling waits
  (100 ms, 200 ms, 400 ms) within a two-second budget before giving up; a
  node that stays unreachable or fails every attempt still leads to work
  withdrawal so miners never mine on an unknown parent. No share-chain rule,
  message or store change.
- A broken answer of a Bitcoin Cash node about a block no longer brings
  P2Pool's own numbers out of range (#397). A height that does not fit 32 bits
  is refused. `ticks` that no block at that height can have, outside 1 to 600
  for each block up to it, are logged as an error and taken as not reported, so
  mining goes on. A new store no longer takes ticks below the ASERT anchor's
  from its node: no nBits judge those, and counted down they fell below zero,
  which the store cannot read back. No share-chain rule, message or store
  change.
- Live block effort on chipnet no longer reports millions of percent when a
  template carries minimum-difficulty `bits`. The live network difficulty
  now uses the chain difficulty in force from the template parent's header
  (the same ASERT requirement `/found_blocks` already uses), falling back to
  template `bits` when it cannot be resolved. Dashboard, `/hashrate` and
  `/metrics` all read the corrected value. No share-chain rule or wire
  change.
- The pool effort is restored after a restart even when a found block has no
  share. On chipnet a block at minimum difficulty can have a hash that is
  enough for the block and too weak for a share. One such block made every
  start begin at zero. The node now keeps the height the share chain had when a
  found block reset the effort, and counts from there when that block has no
  share. A block without a share that was found before this change is passed
  over when a later one has its share or its height; while it is the newest,
  the effort starts at zero with a warning. No share-chain rule or message
  change. The store holds one small entry more for each block that resets the
  effort, which an older version does not read.
- A miner on a job at the minimum is paid for all of its work. Such a job
  credits a full share with no more than a weak share, and a device keeps to
  itself every hash below its own difficulty. The node allowed that
  difficulty up to the share difficulty, so the weak shares in between were
  never handed in and never paid. The loss hit miners that find more than the
  0.3 weak shares a second vardiff aims at, in pools that find many blocks:
  at a tenth of Bitcoin Cash with one-minute blocks, the largest miner at the
  minimum was paid about 18% of its work while the weak ratio stood at 256,
  the most without asks. The node now holds such a miner at the weak
  difficulty, or where it hands in 32 hashes a second if that is higher, as
  soon as it knows the hashrate of the miner; until then the share difficulty
  stays the limit, so a large device that connects does not flood the node
  ([stratum.md](docs/stratum.md#the-difficulty-cap)). No share-chain rule or
  wire change.
- A hash that misses the target of its job and meets the easier one its
  channel got since is accepted, and the job counts at the easier difficulty
  from then on. Clients that go by a new target at once, Pickaxe among them so
  far, had such shares refused and ended the connection after a few of them.
- A job a miner declared makes weak shares. A hash on it that missed the
  share target and met the weak target was only counted, while its full
  shares were credited as weak ones, so Job Declaration paid a miner for one
  part in `R` of its work, `R` being the weak ratio: 35 to 88 in most pools,
  and up to 256. The channel is also held where a declared job pays, not
  where the heavier job of the pool does. Peers take these weak shares
  without an update. No share-chain rule or wire change.
- A node checks a weak share once. It used to check it on arrival and again,
  in full, inside the share that carries it, one after the other and with the
  PPLNS window locked. It now remembers the weak shares that passed, so a
  share with hundreds of them joins the best chain sooner. Measured in two
  private pools of twelve nodes and 870 payees that ran side by side for 45
  minutes: the median time from the finder's best chain to another node's fell
  from 136 ms to 90 ms, for shares with 400 to 640 weak shares from 227 ms to
  121 ms, and the nodes used 17% less processor time
  ([network-sim.md](docs/simulation/network-sim.md), "What a node pays to
  check a share"). No share-chain rule or wire change.
- The weak share worker no longer hashes and scans every held weak share once
  per tracked fetch on each event. Held weak shares now cache their
  proof-of-work hash in a counted index, `retain_holds` runs under one lock
  only after a hold has been removed, and forgetting expired holds runs in a
  single linear pass instead of scanning the hold queue once per expired
  hash. In a release build with 20,000 held weak shares, `dispatch_fetches`
  drops from 37.38 s per call to 1.43 microseconds when no hold left and
  1.83 ms to 2.25 ms after holds drop. No share-chain rule or wire change.
- Off regtest, a node no longer dials unconfigured non-routable IP addresses
  reported by peers. Non-routable addresses configured in `dial_peers` or
  `fixed_seed_addresses` (when fixed seeds are enabled), and regtest nodes,
  keep working. IPv4 and IPv6 globality checks now reject `192.0.0.0/24`,
  `fec0::/10`, `2001:0::/32`, `2001:2::/48`, `2001:10::/28`, `2001:20::/28`,
  `3fff::/20`, `5f00::/16`, `::ffff:0:0:0/96`, and `64:ff9b:1::/48`, check
  the embedded IPv4 in `64:ff9b::/96` and `2002::/16`, and enforce exact
  `::/96` and `::ffff:0:0/96` bounds.
- With `proxy_clearnet = true` and no `external_address`, a node no longer
  advertises its host's routable listen addresses through Identify, Kademlia
  or Nostr.
- A node could stop confirming shares for good when a share carried a weak
  share mined on a branch the node had never seen, as when two halves of the
  pool meet again through a third node. It asked its peers for the weak
  share's parent, dropped the answer when it did not know the share below that
  one either, and never asked again, so the carrying share could not be
  checked and confirmation ended there, also after a restart. It now keeps
  the answer and asks for the shares below it, down to one it has stored. A
  check or a payout window that still lacks shares names them, and the node
  asks for those again, each at most once a minute. The API answers 503, not
  500, while the payout window lacks one. No share-chain rule or wire change.
- A damaged copy of a share no longer ends the search for the good one. When
  the peer a node asked for a share sends a copy it cannot use (a body that
  does not match the header, one pruned inside the payout depth, one that
  comes with a bad Bitcoin Cash header, or a share timed ahead of the node's
  clock), the node asks another peer at once. A bad copy from a peer it did
  not ask changes nothing. Either one used to mark the request as done, and
  the share stayed without its body until the next missing-body scan. Node
  policy only: no share-chain rule or wire change. From upstream p2poolv2,
  where a bad copy from the asked peer ends the request; asking another peer
  is this fork's.
- The share chain Electrum server closes the connection when it cannot read
  the history of an address a wallet watches. Electrum has no message for
  such an error, and the wallet went on with an old balance. From upstream
  p2poolv2.
- When a worker opens a second connection, its best share of the session
  stays. It went back to zero, though the worker had never stopped mining.
  From upstream p2poolv2.
- `p2poolv2_cli info` with `--db-path` prints the genesis share's hash; it
  printed `null`. From upstream p2poolv2.
- `p2poolv2_cli shares`, `candidates` and `dag` with `--dot` and no
  `--db-path` stop with an error that names the missing option. They printed
  JSON, which no DOT program reads. From upstream p2poolv2.
- The Admin button asks for the login again instead of showing a bare 401
  error. So does every other page that needs the login when a person opens it
  in a browser. Scripts and the web app get the bare 401 as before.
- The Ansible example gave mainnet the API port of chipnet, 46886; it is
  46884.
- A node that listens on `127.0.0.1` only no longer announces the public
  address its peers see it come from, where nobody gets in.
- Stopping a node while a miner's connection was closing could end it with a
  crash (exit code 139 in a container) instead of in order.
- Through Tor, pool nodes are found by their onion addresses too. Most of
  Tor's exits refuse the ports pool nodes listen on, 6884 and 6886, and an
  onion address needs no exit. `p2poolv2_cli out-of-band send` and `offers`
  with `--proxy` also go to nodes that announce one on Nostr, and a node dials
  the onion address of a peer beside its IP address.
- Memory and CPU of a node with many miners, or with one that submits fast
  (#267). No share-chain rule or wire change.
  - A Stratum V2 channel's job leaves the node's job table when the channel
    drops it, closes or loses its connection. Each stayed 15 to 30 minutes,
    long after its channel stopped taking work on it. With 10,000 miners and
    95 jobs a miner the node used 5,373 MiB and grew with every job; it now
    stops at 984 MiB.
  - Miners' jobs on one template share its payouts instead of holding a copy
    of the coinbase text each, about 68 KB a job with a thousand payees.
  - The duplicate check looks a hash up instead of searching a list, and
    remembers only hashes that can earn something. A miner sending 6,799
    submissions a second cost 112 microseconds for each, more the longer it
    went on. A hash below every target is answered `difficulty-too-low` again
    when it is repeated, not `duplicate-share`.
  - The coinbase is no longer put together for every submission and every
    job. A job hashes it once, in place, and only a hash that meets a chain
    target needs the whole of it. A submission cost 333 microseconds on a
    block paying about 920 miners and 2,138 on one paying about 8,000; it
    costs 12 to 15 now whatever the block pays. With 10,000 miners on the
    larger block the node answered 63% of their submissions, sent the last
    miner a new job 42 s late and used 7,537 MiB. It answers all of them now,
    takes 2.1 s and 1,065 MiB.
  - While a new share chain's blocks pay each miner alone, a miner's job no
    longer hashes the whole template and every weak share again. On a full
    15.9 MB block a new job took 25 s to reach the last of 10,000 miners, and
    575 of them lost their connection. It takes 0.4 s now and none do.
- A Bitcoin Cash template is trimmed when it has no room for a miner paid
  alone. When the PPLNS window pays no entry, each miner's coinbase pays that
  miner alone and can be 128 bytes larger than the node's own. Only the
  node's was measured, so on a template filled closer than that a miner with
  a larger coinbase got no job from it. BCHN always leaves 1,000 bytes, so
  its templates were not affected. Node policy only: no share-chain rule or
  wire change (#326).
- A Stratum V2 connection that sends no work for 900 s is closed, counted
  from connecting and then from its last work message: a share submission,
  a custom job, a Job Declaration message, or a payout outputs or large
  templates extension message. Before, a client that connected and stayed
  silent, or only set up and opened channels, held its place under
  `max_connections` until it closed, and enough of them refused every new
  miner. The Stratum V1 code built for tests (`stratum-v1`) now times out
  an authorized session that never submits a share 900 s after it
  connected, as upstream's #873 asks.
- A share body a peer answered `NotFound` for, or had in flight when it
  disconnected, is asked of the node's other peers at once. It used to wait
  for the next missing-body scan, which runs only when a header sync ends,
  so a node that was current and heard no new headers never fetched it. A
  body every peer has failed is asked of every peer again a minute later,
  with at most 1,000 waiting. The block fetcher also spreads requests over
  every share-chain peer from its handshake on, not only over peers whose
  header sync had ended. A `GetData` for a transaction id is answered with
  `NotFound`, and a `NotFound` sent as a request with `Ack`, so the sender
  no longer waits for its request timeout. Node policy only: no share-chain
  rule or wire change (#263).
- A `getdifficulty` reply that is not a number returns an error instead of
  panicking, which stopped the node at start. From upstream p2poolv2.
- An address listed more than once in `dial_peers` gets one reconnect and
  one backoff instead of one for each entry, which started duplicate dials.
  From upstream p2poolv2.
- `best_share_ever` in the pool stats is kept across restarts; it was
  saved but reset to zero on load. Same change as upstream p2poolv2 pull
  request 925.
- The sim prints a config load error on stderr; before, it exited with
  nothing printed, because logging was not set up yet. From upstream
  p2poolv2.
- A candidate chain reorg from the confirmed chain removed the candidate
  index entries of the confirmed blocks it passed. When an invalid share
  then left no candidate above the confirmed tip, the top candidate pointed
  at an empty height and reading it failed. Confirmed blocks now keep
  their entries. Tests from upstream p2poolv2 pull request 944, which our
  earlier fix for stale candidate marks already covered in part.
- A peer that pushes a share dated more than 120 seconds ahead of this
  node's clock is no longer disconnected. The share is dropped, as before,
  and accepted when offered again once its time has come; an honest peer
  whose clock runs a little fast keeps its connection. A share that is
  ahead and also fails another header check, its proof of work or its
  coinbase proof still disconnects its sender. This holds for a share sent
  whole, by hash or without its payouts. No share-chain rule change: the
  share's verdict stays `Recoverable` (#265).
- Stratum V1, Stratum TLS, Stratum V2 and Electrum listen on every address
  their configured hostname resolves to, on one port, as the API already
  did. A hostname such as `localhost` that resolves to both `::1` and
  `127.0.0.1` used to get a listener on the first address only, so miners
  and wallets on the other address family could not connect. An address
  that fails to bind is logged and skipped; the server stops only when none
  binds (upstream `p2poolv2` #903; Stratum V2 is this fork's own).
- A node that runs out of open files no longer fills its disk with one line.
  Every accept on the Stratum V2 port then fails at once while the miner that
  asked keeps waiting, and the node tried again without a pause: 1.4 GB of
  `Stratum V2 accept failed` in 14 seconds. It now waits 100 ms after a failed
  accept, as the Electrum server did, and takes the miner once files are free
  again. The compose files for Docker and Umbrel set the limit to 65,536 files,
  as the systemd units do: Docker 29 and later give a container 1,024. No
  share-chain rule, message or store change.
- The node's Docker image writes debug lines only when it is told to. It set
  `RUST_LOG=debug`, which wins over `level` under `[logging]` in the config, so
  a node started from the image alone wrote 3.0 GB to its console while it
  synced 108,750 shares, and the same lines to its log file. The `level` of the config
  counts now, `info` unless somebody changed it. `RUST_LOG` still wins where it
  is set, as in `docker/.env.sample` and in the Umbrel packages.
- `network.max_requests_per_second = 0` is refused when the config loads. It
  used to pass, and the per-peer rate limiter then panicked on the first
  peer connection (upstream `p2poolv2` #895).
- A log file that cannot be opened stops the node with an error on stderr
  instead of a panic (upstream `p2poolv2` #902).
- `just setup-dev` runs under dash, the `sh` of Debian and Ubuntu, which has
  no `pipefail`. The README lists the native build dependencies and
  cargo-nextest (upstream `p2poolv2` #888).
- A payout tree whose inner node transactions had every output spent was
  never marked executed, and was broadcast again on every new tip for ever:
  BCHN and Knuth answer "missing inputs" (-25) for a confirmed transaction
  once all its outputs are spent, not "already in chain" (-27). That is
  every three-level tree, whose middle nodes its leaves spend in the same
  block, and any node whose payees spend their outputs at once. The
  executor now also settles a tree whose coinbase output is spent on chain
  and whose node transactions all answer -27 or -25, none accepted or
  refused. No money was at risk.
- A flag day lost every payout tree still waiting to be executed: the trees
  lived only in the share-chain store, which every node deletes, and no node
  validates the old found share again, so the coins stayed locked to their
  payees until someone rebuilt the payee list. The executor now also keeps a
  copy of each pending tree in `payout_trees/`, in the directory holding the
  store, and at start-up puts every copy the store lacks back into it.
  Delete only the store directory on a flag day.
- The share-trade guide's chipnet example set the buyer's BCH refund at the
  block height plus 72. Since one-minute blocks a lock height counts
  ten-minute units, so that refund opened months later, and the seller could
  take the shares back and still claim the BCH. The example now uses the lock
  height, and `bch-trade contract` and `inspect` print `valid_from_height`,
  the first block the refund is valid in.
- Sim builds relay each share with the Bitcoin Cash headers it carries, as
  production nodes do. They sent none, so in a sim swarm the first share on
  a new Bitcoin Cash block was dropped by nodes that did not know that block
  yet (#242).
- A share message carries the Bitcoin Cash headers its weak shares' BCH
  prevs need, not only the share's own. A weak share mined on a block that
  lost an orphan race, when no share was mined on that block, used to leave
  every node that never had the block unable to check the share carrying it
  (`Recoverable` on every retry) until the payout window moved past it. A
  weak share's headers take only the room the share's own leave, and a
  share's message now keeps within the message size cap: the largest share
  carries at most 88 headers. No share-chain rule or wire change.
- On regtest, BCH headers carried with shares are checked against regtest's
  proof-of-work limit, 2^255 - 1 as in BCHN, not mainnet's. Every carried
  regtest header used to fail, so the node refused the message and the share
  waited for header sync. No change on any other network (#240).
- A block candidate whose height BCHN has finalized under another block is
  recorded as lost in the new `lost_found_blocks` column family, created on
  start, and is no longer a candidate. It used to be skipped only until the
  next restart, so each restart asked BCHN about every such candidate again:
  564 on the chipnet pool, 85 seconds of RPC calls and an INFO line each,
  with new candidates waiting behind them. A check BCHN does not
  answer within 5 seconds now ends the round, where every candidate in it
  waited out the time-out in turn, and an outage is logged once when it
  starts and once when BCHN answers again, where the chipnet pool logged a
  warning every 5 seconds (130 in one day). No share-chain rule change (#229).
- The dashboard Help page no longer tells miners to make their share chain
  address from their payout address: `p2poolv2_cli bch-share-address` takes
  a fresh P2PKH receiving address, not the payout address, as its own help
  says (#228).
- An SV2 extended channel whose coinbase grows past the 65,535 bytes an
  extended job carries (about 1,900 P2PKH payouts) is closed with
  `CloseChannel` and reason `coinbase-too-large`. The node used to skip its
  jobs without a word, so a device with only extended channels kept
  hashing its last job. A channel whose miner mines a job it declared on the
  current parent stays open. No share-chain rule changes (#220).
- Share coinbase is stored and looked up at transaction index 0 without a
  redundant `Transactions` CF entry, and non-coinbase share transactions
  carrying witness data are rejected on Bitcoin Cash admission (upstream
  `p2poolv2` #820).
- A share more than 120 seconds ahead of the local clock is no longer marked
  invalid for good. The verdict depends on the clock of each node, so the
  share is refused for now and accepted when offered again once its time has
  come; the share chain rules are unchanged. The check also runs as a share
  arrives, before it is buffered, and `validate_header_minimum_difficulty`
  is now `validate_header_on_arrival` (upstream `e6a297aa`, `9f1ebed8`).
- A declared Stratum V2 job is no longer refused as `invalid-template` when
  the node behind the pool checks no block proposals. Knuth answers every
  proposal "only template mode is supported", and the pool took that for a
  verdict on the block, so a pool on Knuth refused every declared job. Such
  a node now gets `template-unavailable` and a warning that Job Declaration
  needs a node that checks proposals, such as BCHN. Every refused
  declaration is now logged at warn with the reason from the node; it was
  debug only.
- Partition-heal and header-lead stalls: `ValidationWorker` and
  `OrganiseWorker` skip already-decided `BlockValid`/`Invalid` duplicates,
  `ResponseWorker` wakes `OrganiseWorker` via a `Notify` signal when header
  sync changes the candidate chain, startup revalidation scans from the
  candidate fork point and runs an initial confirmation pass, and
  `PplnsWindow::find_start_index` searches `confirmed_entries` in O(1) via an
  internal hash index (upstream `p2poolv2` #833).
- `EmissionWorker` drops found shares whose parent is more than
  `MAX_UNCLES_DEPTH` below the mining base (unless the header meets its target
  block difficulty), preventing stuck-miner floods from polluting the share
  chain (upstream `p2poolv2` #834).
- `OrganiseWorker` notifies miners when the mining base moves onto a recent
  share even while a header-only chain leads the candidate tip (upstream
  `p2poolv2` #836).
- A bad `[stratum]` setting, such as a `pool_signature` over 16 bytes, no
  longer makes the node panic after it has opened its store and waited for
  its Bitcoin node. The node now refuses to start at once and logs the
  reason as an error.
- A node that starts while its Bitcoin node says "syncing" for a moment goes
  on within seconds. It asked again only after 300 seconds, so one such
  answer, which a synced Knuth gives now and then, left a restarted pool
  without work for five minutes. It now asks again after 1, 2, 4 seconds and
  so on, and every ten seconds during a long sync.
- A node that is asked to stop while it starts no longer waits for its Bitcoin
  node first. A stop that came while the share store opened was lost: the node
  waited on for a Bitcoin node that was still syncing, and only killing it
  helped. While the Bitcoin node left a question open, a stop could take half a
  minute and end with exit code 1, and during the first walk of that node's
  headers it could take five minutes.
- On a node more than 2,000 blocks behind its Bitcoin node, as a new one is,
  blocks could stay out of the index of the best chain for good: when the first
  block template arrived before the first round of learning the headers, or when
  that learning stopped more than once. The node could then send a peer an old
  share on an orphaned block without the headers that place it. The first round
  after a start now checks the last 58 days of the index and closes such a gap.
- A read-only store open (`p2poolv2_cli --db-path`, `verify_chain`) opens
  every column family with its own options. It had reopened them with
  default options, without the merge operators of the height, child, txid
  and uncle indexes, so a read of a value not yet merged failed and, for
  example, a height read as holding no shares; and it left out the hashrate
  history and effort snapshots, which it now reads. It refuses a store with
  a column family this build does not know, or without one it uses, instead
  of leaving it out; the node creates missing ones when it starts. From
  upstream `abcbbbe9`.
- Block template fetcher (`start_gbt`) stops the node cleanly when the node
  rejects `getblocktemplate` with `RPC_INVALID_PARAMETER` (`-8`) or serves a
  template requiring an unsupported `!rule`, while keeping Bitcoin Cash
  light-template fallbacks (`BCHD`, `Knuth`) non-fatal (upstream `p2poolv2`
  #835).
- A Bitcoin Cash window no longer pays from a paying chain cut short by a
  header the node lacks. The walk from the paying block's prev stopped at
  the first unknown header and paid only the shares above it, so a node
  missing a header in the middle built or checked a different coinbase than
  a node with every header, and called the other's share invalid. On
  chipnet a node restarted while its BCH node caught up refused its peer's
  next share and fell 1,000 shares behind. The window now waits for the
  header, as it does for an unknown share prev.
- Requests to a peer no longer vanish after the connection limits refuse a
  connection to it. Request-response recorded the refused connection and
  routed some requests there, which got no answer, timeout or failure; the
  limits are now asked first. In the sim swarm, restarted nodes lost 13% to
  87% of their requests and fell behind.
- Ansible role sets execute traversal (`u=rwX,g=rX,o=rX`) on installed
  dashboard directories (upstream `p2poolv2` #840).
- Chipnet blocks are no longer lost as `bad-diffbits` at the
  minimum-difficulty mark: a share's time must suit its job's nBits, and a
  new template is fetched a second after the mark (#155).
- An SV1 miner's first job on a new previous block is always sent with
  `clean_jobs`, even when a second template replaced the clean one (#153).
- The sim swarm's nodes connect again: since #142 they all read one node key
  from their shared run directory and refused to dial each other. Each now
  takes a new peer ID at every start and stays off Nostr (#151).
- Two nodes whose stores share a directory no longer take one peer ID from the
  shared `p2p_node_key` and never connect, or load each other's peers from
  `p2p_peers.json`: a node holds `p2p_node_key.lock` and `p2p_peers.json.lock`
  while it runs, and a second node on either file stops at start with what to
  set. Since #142 and #144 a swarm or a host with two nodes in one directory
  mined separate chains without a word (#157).
- Templates from a node without long polling, such as Knuth, parse again: a
  missing `longpollid` reads as empty (#123).
- Requests to the Bitcoin Cash node time out after 30 seconds without data,
  or 10 to connect, so a dead connection no longer freezes templates (#114).
- A syncing node no longer marks an honest share invalid over a weak share
  paid from shares it never fetched: the body prune depth adds `WEAK_DEPTH`
  (#132).
- A weak share carried by a share that becomes an uncle is carried again
  (#90).
- A weak share's proof of work is remembered only once it passes its checks,
  so an altered copy cannot keep the real one out (#90).
- A weak share whose parent is unknown is held while the parent's headers
  are fetched, instead of dropped (#90).
- A new node syncs a share chain with more than 20 shares at one height
  (#74).
- CTOR sorting hashes each transaction once (#70).
- RPC calls no longer fail on a connection BCHN just closed (#59).
- A job a miner declares over Stratum V2 no longer becomes the node's latest
  job (#58).
- A Stratum V2 share for a job on the BCH block a new tip just replaced is
  credited again (#65).
- The Job Declaration server handles `PushSolution`: it rebuilds the block
  and submits it, instead of closing the connection (#62).
- `config.sample.toml` sets `wait_for_chain_sync = false`, so the first node
  of a new share chain opens its Stratum port (#61).
- The sim harness runs on Windows (#52).
- A node no longer stops when a share transaction's stored rows are missing
  (#50).
- A Hydrapool-mode node starts again after the share-chain genesis changes
  (#51).
- `safa claimer` no longer stops for good when chipnet replaces the block it
  last checked while the vault is unspent (#46).
- The node's Docker image builds again (#43).
- A candidate reorg no longer takes confirmed shares off the confirmed chain
  (#40).
- The Apple Silicon macOS release build runs on `macos-15` (#72).
- A block spending an output the node does not hold is stored with
  `CoinbaseRoot::Unknown` instead of stalling the node; the stored output
  format changed (#32).
- The SAFA covenant's chipnet ASERT band is an eighth to 8 times the computed
  target, so backwards timestamp skew passes; deployments refuse 64 or more
  threads (#33).
- A miner's stratum difficulty never goes above the share difficulty of its
  job (#33).
- A found block no longer depends on one RPC call: it is sent again for up
  to two minutes, and `[[submit_nodes]]` lists extra nodes it also goes to
  (#33).

### Security

- A node that hides its IP address reaches the relays of the dashboard's
  wallet connections through Tor. "Sign with WizardConnect", "Sign with
  WalletConnect" and "Sign with CashConnect" connected to them directly, also
  with `onion_only`, `proxy_clearnet` or an `onlynet` without clearnet, so the
  relay saw the node's IP address beside the key that the page had just shown
  to a visitor. `docs/p2p-network.md` has the rule.
- The secret in a WizardConnect pairing link is random. It was the first eight
  bytes of the private key that the node makes for one connection, so the link
  showed a quarter of that key. No key of a wallet or of shares was involved.
- A visitor who signs in a connected wallet no longer reads the id of another
  transaction that spends the same coin. The page keeps it from a visitor who
  pastes the signature, because that transaction may be on its way in private.
- A link can no longer take the operator's API login out of the web app
  (`p2poolv2_web`). `?api=` in the page URL chooses the node the app reads,
  and the app sent the login saved in that tab to whatever address stood
  there: in the header of every request and in the `/ws` URL. With two nodes
  open in two tabs, a reload could send the password of the first node to the
  second. A saved login now goes only to the API URL it was saved with. Sign
  in once more under Settings after the update. The pages under `/dashboard`
  were not affected.
- Answers to a request with a login say `Cache-Control: private`, so that a
  cache in front of a node keeps none of them, and so does the Help page, which
  shows the host name its visitor asked by. It repeats no name with characters
  that a host name cannot have.
- When the node cannot answer, the reason goes to its log, and the visitor gets
  a plain sentence. An error or a warning of the Bitcoin Cash node stands in its
  own words for the operator alone.
- The dashboard's error pages no longer repeat the words of the address that was
  asked for. Anybody can make a link, and the page showed its words as the
  node's own.
- The page of a wallet connection opens only in the browser that began it, which
  the node knows by a cookie for that one page. Whoever connected a wallet of
  their own could pass the address of that page on, and who followed it found
  the settings builder filled in with somebody else's addresses. A browser that
  takes no cookies connects no wallet; the addresses can be typed in there.
- A byte of a coinbase tag that is no printable ASCII reads as `?` in the log,
  the API and both dashboards. Another program can write any bytes there, among
  them some that turn the direction of a text or steer a terminal.
- A peer's version is shown up to its first space and with at most 64
  characters.
- Reading the API can no longer hold up share processing. The REST API and
  the dashboard's pages read the store on threads of their own, at most four
  reads at a time. They used to read on the threads that check shares, so
  many large requests to a public node could make shares wait. A request that
  waits more than two seconds for its turn gets `503` with `Retry-After`,
  `/metrics` leaves out its store series instead, `/health` always answers,
  and an overview page left open keeps refreshing. `/miner`, `/miners` and
  the sharechain chart are read one at a time, and such a read goes on when
  its client hangs up, so asking again starts no second one. From upstream
  p2poolv2, extended to the pages and endpoints only this fork has.
- Visitors of the web port (API and dashboard) can no longer take the open
  files that the miners, the peers and the share store need. It had no limit:
  on a node that may open 1,024 files, about 920 open connections left the
  next miner without an answer. It now takes at most one connection for every
  twenty files, and never more than the 3,276 for 65,536 files. More visitors
  wait until a connection closes, and the log says once a minute that the port
  is full. A connection whose next request has not arrived after 35 seconds
  closes, and so does one whose request stops half way; both used to stay
  open. A WebSocket and an answer in progress are not cut.
- The node raises its limit of open files to 65,536 when it starts, or as far
  as the system lets it, and logs the number. A shell and a plain `docker run`
  start it with 1,024, which allowed at most 921 miners. Such a node now takes
  up to 58,982; set `max_connections` in `[stratum]` if its memory allows fewer.
- On a public node (`public_dashboard`) with no login configured, the node's
  own routes answered everyone: `/metrics`, `/blocked_ips`, with which a
  stranger could cut off its peers, `/jd_prepare` and `/share_transaction`.
  They answer nobody there now (`403`), as `/out_of_band` did already. To use
  them, set a login (`p2poolv2_cli gen-auth`). A node that only you reach
  needs none: leave `public_dashboard` off, and everything is open to you.
- An address that names a second host behind the first is never dialed. The
  node judged the first and connected to the last, so an address from a peer
  or a Nostr announcement got past `blocked_ips` and the refusal of private
  addresses.
- The operator's routes that change something refuse what another website
  makes the operator's browser send (`403`), as the dashboard's form did
  already, unless `cors_allowed` is on. Programs and scripts are not affected.
- The Ansible nginx role added the node's login to visitors' requests, which
  made each of them its operator. It adds none now. The instance behind nginx
  is public by default instead, so visitors still read the dashboard, and you
  sign in with its Admin button. Prometheus logs in with the instance's
  `api_auth_user` and `api_auth_pass`, and the playbook stops when a public
  instance has no login for it. Run the playbook again to deploy it.
- Updated `snow` to 0.10.3 for RUSTSEC-2026-0626, in the workspace and the
  fuzz crate lockfiles. From upstream p2poolv2.
- The Docker sample serves the API on `127.0.0.1` instead of every address
  of the host, and the node warns at start when its API answers other
  computers with no login, on every network but regtest. With no login every
  route is open, `/blocked_ips` included.
- Updated `curve25519-dalek` to `5.1.0` (upstream `p2poolv2` #838).
- A miner could leave nodes that missed one of its shares unable to check
  the share chain for about the payout depth: a share whose body fails is
  relayed before its body is checked, weak shares mined on it passed and
  were carried, and a node that never saw it could not fetch it, so every
  share carrying such a weak share, and every share whose window held one,
  stayed `Recoverable`. A node now refuses and drops weak shares on a share
  it holds as `Invalid`, and asks its peers for a carried weak share's
  parent when it has no header of it. No share-chain rule change.
- `p2poolv2_cli gen-auth` prints no credential: the `auth_user` and
  `auth_token` lines go to a new owner-only file, `api-credentials.toml` by
  default (`--credentials-file`), and an existing file stops the run before
  anything is written. `/pplns_shares` no longer sizes its result from the
  requested limit. Unit tests left inline in the config and TUI crates moved
  to their own files, which CodeQL skips.
- `libz-sys` 1.1.33 closes RUSTSEC-2026-0544, a heap overflow in zlib's
  `gz_vacate` that RocksDB links. `chrono`, declared unmaintained
  (RUSTSEC-2026-0543), is replaced by `time`; timestamps print as before,
  and the CLI now sends `/pplns_shares` time filters as
  `2025-10-17T19:40:00Z` instead of `+00:00` (#145).
- `/metrics` escapes its label values, so a worker name or payout address
  can no longer break the scrape or add samples (#78).
- The Docker stack's chipnet and mainnet BCHN make a random RPC password on
  first start instead of shipping `p2pool` (#33).
- Cleared three cargo-deny advisories: tokio 1.54.1, zstd-sys 2.1.2, and
  crypto-bigint ignored until k256 0.14 (#33).
- The buffer of blocks waiting for their parent is bounded: 1,024 blocks,
  32 MiB, 10 minutes each (#32).
- A huge requested difficulty no longer overflows the difficulty adjuster
  (#32).
- Updated `rustls-webpki` to 0.103.16 (from upstream, #19).
- A public node (`public_dashboard`) no longer shows its peers' IP
  addresses and ports to visitors: `/peers` and the dashboard's peer tables
  leave them out unless the request carries the API login, and leave them
  out for everyone when no login is set. A home node behind NAT that only
  dials the seed was published by the seed's dashboard.

## [v0.0.1-alpha] - 2026-10-18, refreshed 2026-10-19 and 2026-10-22

First alpha of P2Poolv2 for Bitcoin Cash, synced with upstream P2Poolv2
through `2dabcdd2`. Alpha software: run it on chipnet or regtest first.
The pre-release is refreshed in place with `main` until the beta. The
2026-10-19 and 2026-10-22 refreshes change share-chain rules (the payout
window and the ASERT anchor, under Changed): nodes start from a new store.

### Added

- Bitcoin Cash: `stratum.chain = "bitcoin-cash"` with `bitcoin_cash_network`
  mines from BCHN templates, pays CashAddr scripts, records P2PKH share owners
  and starts from a main or mini Bitcoin Cash genesis. See `docs/bch-plan.md`
  and `docs/bch-design.md`.
- Bitcoin Cash donation: 1.5% of each block a node finds goes to the P2Poolv2
  donation address by default. `donation` raises or lowers it and 0 opts out;
  `fee_address` and `fee` remain the operator's own cut.
- `p2poolv2_cli bch-share-address` prints the Bitcoin Cash share address for a
  P2PKH CashAddr.
- A local Stratum V2 listener (`sv2_port`) with both Job Declaration modes,
  standard and extended channels, and optional Noise encryption.
- Bitcoin Cash share transfers are checked by a Bitcoin Cash interpreter
  (P2PKH with `SIGHASH_FORKID` ECDSA or Schnorr).
- `docs/architecture/payout-distribution.md` describes the whole payout
  scheme, including the maturity window.
- The Template Distribution client and a template refresh after a found
  block (2026-10-19).
- `GET /miner?address=...` returns one miner's shares, weight and part of
  the next payout from the PPLNS window (2026-10-19).
- The dashboard is rendered in Rust by the node, without scripts, building
  on the design in PR #8 by CashDragon0 (2026-10-22).
- `[api] web_root` serves a self-hosted frontend, and `public_dashboard`
  opens the dashboard and read-only routes for a public node (2026-10-22).
- The Rust/WASM dashboard (`p2poolv2_web`) with `/hashrate` and
  `/found_blocks`, and `/jd_prepare` for external SV2 job declarators
  (2026-10-22).

### Removed

- The JavaScript dashboard (`p2poolv2_api/static`), its `dashboard.tar.gz`
  release archive and `P2POOL_STATIC_DIR`.

### Fixed

- A Stratum V2 channel starts at the difficulty its declared
  `nominal_hash_rate` settles on (#21).
- A Bitcoin Cash share address in `p2p=` ends at its first dot, so the SV2
  translator's `.<worker>` suffix no longer gets a channel refused (#17).
- A share header with a donation or fee above 10,000 basis points no longer
  panics the validating node; such shares are rejected.
- Stratum usernames on a Bitcoin Cash node accept CashAddr payout addresses.
- Bitcoin Cash nodes derive `stratum.network` from `bitcoin_cash_network`, so
  nodes on one network no longer split over a leftover Bitcoin value.
- Stratum V2: Full-Template declarations are matched per connection,
  `coinbase_outputs` is a counted output list, and the listener accepts host
  names and stops the node when it cannot bind.
- Bitcoin Cash shares mined from a BCHN template are no longer rejected by
  every node because of BCHN's empty `coinbaseaux` flags string.
- A young Bitcoin Cash mini share chain can be synced over header batches.

### Changed

- On Bitcoin Cash, share difficulty anchors ASERT at each share's parent
  instead of genesis, so an outage no longer leaves shares at the easiest
  difficulty; Bitcoin keeps the genesis anchor (`asert-parent`, 2026-10-22).
- The Bitcoin Cash PPLNS window is sized by the paying block's difficulty
  behind a 100-share maturity (`pplns-k3-m100`, 2026-10-19).
- On Bitcoin Cash, peers reject shares whose donation plus fee exceed 10%, or
  whose donation pays another address.
- A found block's coinbase now pays only shares that are mature for it. The
  PPLNS walk skips the shares less than `COINBASE_MATURITY` (6,048) below the
  paying share, the same depth spending a share coinbase needs, then pays the
  next `PPLNS_WINDOW_SHARES`. The first `COINBASE_MATURITY` shares of the chain
  are always mature for payout, so a young chain pays its shares and the paid
  set never shrinks; spending them still needs the full depth. This is a
  consensus change and needs a chain reset.
- Share chain outputs now expire at `PAYOUT_DEPTH` (`COINBASE_MATURITY +
  PPLNS_WINDOW_SHARES`, 127,008) instead of `PPLNS_WINDOW_SHARES`, so an output
  stays spendable for a full window after it matures. This is a consensus
  change.
- The full-validation zone, the PPLNS window cache and `PRUNE_DEPTH` grow with
  the maturity skip: the zone is `PAYOUT_DEPTH`, the cache holds
  `PAYOUT_DEPTH` plus its 1% buffer, and `PRUNE_DEPTH` is `2 * PAYOUT_DEPTH`
  (254,016). Nodes retain about 5% more block bodies. No store migration is
  needed.

## [v0.15.3] - 2026-09-21

### Changed

- Relicensed from AGPL-3.0-or-later to the dual license `MIT OR Apache-2.0`.
  `LICENSE` is replaced by `LICENSE-MIT` and `LICENSE-APACHE`, and every source
  file now carries an SPDX header instead of the GPL notice. Downstream users
  may take the project under either license at their option.

### Fixed

- Block fetching no longer degrades to quadratic time on a large initial sync.
  Duplicate detection across the pending and backlog queues used nested linear
  scans, so fetching the whole chain could spend a long time enqueuing before it
  dispatched a single request. It now uses a hash-set membership index and
  begins requesting block bodies immediately, while the queues keep their
  request order.
- `p2poolv2_cli db cleanup-dense-heights` now collapses a dense height to its
  real chain block. It invalidates off-chain `BlockValid` siblings (shares this
  node mined onto a losing fork), not only `HeaderValid` ones, and processes
  heights top-down so flood siblings that merely reference each other as uncles
  are removed as well; genuine uncles referenced by a served block are kept.
  Previously such heights stayed dense and could still stop peers syncing past
  them.

### Security

- Updated `rustls` to 0.23.45, resolving RUSTSEC-2026-0285: version 0.23.43 could
  accept a TLS 1.3 handshake message packed into the same record as a preceding
  key-changing message, contrary to RFC 8446 section 5.1. The handshake
  transcript remains authenticated, so this could not alter or complete a
  handshake.

## [v0.15.2] - 2026-09-06

### Fixed

- Increase docker action timeout on github

### Removed

- x86_64 macOS (Intel) release binaries
- linux/arm/v7 docker images

## [v0.15.1] - 2026-09-06

### Breaking

- Environment variable overrides now use `__` between a config section and its
  key: `P2POOL_STORE__PATH`, not `P2POOL_STORE_PATH`. A single underscore could
  not address a field whose own name contains one, so
  `P2POOL_STORE_PPLNS_TTL_DAYS` resolved to `store.pplns.ttl.days` and was
  silently discarded. Operators setting any `P2POOL_*` override must add the
  second underscore. `P2POOL_CONFIG` and `P2POOL_STATIC_DIR` are unaffected;
  they are read directly rather than through the config crate.
- RocksDB engine moves from 10.4.2 to 11.8.1 with the `rocksdb` 0.25 upgrade,
  and libp2p moves from 0.53 to 0.56. Both are format-relevant and land
  together with the planned chain reset.
- docker-compose now requires `NETWORK` in `.env` and refuses to start without
  it. It selects bitcoind's config file and p2poolv2's share chain and store
  directory, so one value keeps them on the same chain. It overrides `network`
  in a mounted `config.toml`, which is ignored under compose.
- The libp2p protocol strings now carry the share chain genesis hash as well as
  the bitcoin network: `/p2pool/<network>/<genesis prefix>/1.0.0`, used for the
  request-response protocol, Kademlia, Identify and the Noise prologue. Nodes on
  different share chains no longer negotiate a protocol, so a node on an older
  release cannot connect to one on this release. The genesis hash is derived in
  code rather than taken from config, so a chain cannot be joined by mistyping a
  network name.
- The testnet4 share chain genesis moves to bitcoin block
  `0000000000a57b6dd9b7340a2e2cbb7069a0ccdf28f3db69070ea89d7287444b` at height
  151197, resetting that share chain. Existing testnet4 stores are on the old
  chain and must be deleted.

### Added

- `cargo-deny` in CI, checking advisories, licences, duplicate versions and
  source registries, with a `deny.toml` policy and `just deny`. Licence, ban
  and source violations block; advisories run non-blocking with a daily
  schedule, so a newly published advisory does not stop an unrelated merge.
- Dependabot for cargo, GitHub Actions and Docker base images, weekly.
  Semver-compatible cargo updates arrive as one grouped PR. Majors are left to
  Dependabot except for libp2p, rocksdb and bitcoinconsensus, and bitcoin is
  also held at minor because 0.32 to 0.33 changes consensus serialization.
- Known-answer tests for `password_to_hmac` and `build_basic_auth_header`,
  pinning the values that operator `auth_token` config depends on.
- Characterisation tests for environment-variable overrides, including the
  exact keys docker-compose sets.
- Startup check that the genesis this node is built for matches the one the
  store was built on. A store holding another share chain now fails with
  `GenesisMismatch` naming both hashes and telling the operator to delete the
  store directory, instead of quietly keeping two chains in one database and
  serving the heavier old one to peers on the new chain. The check reads the
  share header, which pruning never removes.

### Changed

- Dependencies updated across the tree. Packages with known advisories drop
  from 25 to 3, and the lockfile from 574 packages to 542. The three that
  remain are blocked upstream in libp2p and are recorded in `deny.toml` with
  the conditions for removing them.
- `reqwest` 0.13 changes what `default-tls` means, so TLS moves from OpenSSL to
  rustls. `openssl`, `openssl-sys`, `native-tls` and `hyper-tls` leave the tree
  entirely. Certificate trust is unchanged: `rustls-platform-verifier` still
  uses the platform trust store.
- Container base images move to Debian 13 (trixie) for both build and runtime
  stages, and the runtime image now installs `ca-certificates`, which rustls
  requires when constructing an HTTPS client.
- CI lint runs `cargo clippy --workspace --all-targets --all-features
  -- -D warnings`, matching what AGENTS.md already required.
- GitHub Actions in `rust.yml` are pinned by commit SHA, as `docker.yml`
  already did.
- The node logs its P2P protocol string at startup, so an operator can see which
  share chain a node will peer on.
- CI runs coverage through `cargo nextest`, pins the remaining action hashes,
  builds on a newer Rust docker image, and skips the codecov upload on
  dependabot PRs, where the token is not available.

### Removed

- `void` and `rust_decimal` dependencies. libp2p 0.55 replaced `void::Void`
  with `std::convert::Infallible`, and `rust_decimal` had no references in any
  source file.

### Fixed

- `P2POOL_NETWORK_LISTEN_ADDRESS` in docker-compose silently did nothing,
  because it could not reach a field whose name contains an underscore. It now
  applies, with the same default the shipped config already used.
- docker-compose hardcoded the bitcoind endpoint to `127.0.0.1`, contradicting
  the `http://bitcoind:38332` in the shipped config. It is now passed through
  only when set, so platforms that inject it (Umbrel and similar) can, while
  everyone else keeps the value from their `config.toml`. Neither this nor the
  chain override had any effect before, because both named a `bitcoin` config
  section that does not exist.
- `publish = false` had no effect on eight of the nine crates. Workspace
  package keys apply only where a member opts in, so those crates were
  publishable despite the workspace declaring otherwise.
- `OutgoingConnectionError` logged every failed outbound connection twice.

## [v0.14.1] - 2026-09-04

### Fixed

- Docker image build to handle new p2poolv2_address crate.

## [v0.14.0] - 2026-09-04

### Added

- Share chain addresses: a new `p2poolv2_address` crate encoding a taproot
  output key as bech32m under a P2Poolv2 human readable part (`p2pool`,
  `tp2pool`, `sp2pool`, `rp2pool`). Witness version 1 only; testnet3 is
  unsupported.
- `ShareHeader.miner_address`, the share chain owner of a share's coinbase
  output, alongside the existing `miner_bitcoin_address` that receives the
  bitcoin payout. The two are never derived from one another. It is stored as
  the taproot witness program an address encodes, not as the address, because
  an address also names a network and the network is not consensus data.
- `p2p=<address>` in the stratum password, naming the share chain address for
  a miner's shares. Combines with the existing `d=` and `th=` hints.
- Any well formed P2TR share chain address is accepted, including one whose
  output key is not a curve point. Bitcoin lets anyone pay to such an output
  and it is unspendable at the owner's own cost, while rejecting it would have
  put an elliptic curve operation on every share header decode.
- Optional `[stratum] miner_address`. When set it owns every share the pool
  mines, so miners need no password change; a miner sending a different
  address is rejected.
- Prometheus pool metrics and Grafana dashboards for the pool, node, and
  users, with provisioning and import-ready public variants.
- Pool-wide block fund tracking, with effort reset only on a pool-wide
  block find rather than on every bitcoin block.
- Grafana dashboard setup instructions in the README.
- `p2poolv2_cli address`, which encodes a taproot output key as a share chain
  address. It takes the `witness_program` field of `bitcoin-cli
  getaddressinfo` on stdin or as an argument, applies no tweak because the
  wallet already did, and checks the key is a curve point so a typo cannot
  produce an address whose shares nobody can spend. It needs no running node
  and no config file, and it never sees a private key.
- A security policy file.

### Changed

- **BREAKING (consensus):** share chain restart on all networks. `ShareHeader`
  gained `miner_address` and the share coinbase now pays it, so every share
  block hash changes, genesis included. The commitment hash embedded in the
  bitcoin coinbase scriptSig changes with it. `miner_address` is encoded as a
  witness version byte, a length byte and the program, rather than as an
  address string. An address string would have carried the human readable
  part, which names a network and is covered by `block_hash`, so one owner
  could be spelled four ways and each spelling would have been a distinct
  share block carrying the same proof of work. The version travels in the
  encoding, so accepting a further witness version later is a policy change
  rather than a format break, and validation rejects anything but P2TR.
- **BREAKING (consensus):** the share coinbase carries the weak block hash in
  its scriptSig, and is no longer covered by the share commitment. Every share
  a miner produced was previously byte identical -- null prevout, empty
  scriptSig, and a payout derived only from the address -- so one miner's
  shares all shared a txid and their share units collided on a single
  outpoint. A miner with ten thousand shares held one. The weak block hash is
  unique per share by construction, because `prev_share_blockhash` is in the
  commitment, so a replay under a different parent changes the commitment, the
  bitcoin coinbase, and therefore the hash.

  This required the commitment to stop covering the coinbase, which would
  otherwise be circular: the commitment is fixed before the miner hashes,
  while the weak block hash exists only afterwards. `ShareCommitment` drops
  `merkle_root` and gains `non_coinbase_root`, the merkle root over the share
  transactions excluding the coinbase, which is all zeros while share blocks
  carry nothing else. It also now digests `miner_address` directly: that used
  to be committed only through the coinbase that pays it, so with the coinbase
  outside the commitment it is the sole binding between a share's owner and
  its proof of work.

  `ShareHeader` is unchanged in shape. `merkle_root` keeps bitcoin's meaning,
  the root over all share transactions with the coinbase at leaf zero, and is
  computed at assembly from the final coinbase rather than copied from the
  commitment. `validate_share_coinbase` rebuilds the coinbase from the header
  and compares, which proves it is the canonical one rather than merely well
  shaped.
- **BREAKING (stratum):** in p2poolv2 mode, authorize is rejected unless a
  share chain address is available, either from `[stratum] miner_address` or
  from `p2p=<address>` in the miner's password. Hydrapool mode is unaffected,
  and rejects `miner_address` at startup.
- In p2poolv2 mode, config parsing rejects a network that has no share chain
  human readable part, and a configured `miner_address` is re-checked against
  the pool's network when a miner authorizes. Without the startup check the
  node ran and rejected every authorize forever, for a reason no miner could
  fix.
- **BREAKING (JSON API):** `miner_address` on the `/share`, `/shares`,
  `/share_headers`, `/candidates` and `/dag` endpoints, in `db-query` output
  and in WebSocket `Share` events now carries the share chain address. The bitcoin payout
  address moved to a new `miner_bitcoin_address` field. The key kept its name
  and changed meaning, so consumers must be updated rather than warned by a
  missing field.
- Share chain addresses are parsed with the same segwit decoder bitcoin uses
  for its own addresses, minus the restriction on the human readable part, so
  the BIP350 pairing of witness version to checksum applies: version 0
  requires bech32 and later versions bech32m. The 90 character segwit limit
  applies too.
- `db-query` renders a share chain owner as its witness program hex when no
  `--config` is given, since without one there is no network to choose a
  human readable part with. Pass `--config` to see the address form; the API
  and the WebSocket feed always have the configured network and always render
  the address.
- The dashboard shows both addresses, truncated client side.
- The `share_sync` test fixture is regenerated from a live signet node, with
  bitcoin headers carrying real proof of work mined under the two-address
  commitment and the per-share coinbase.
- `impl Encodable for ShareCommitment` is removed. It was a second, unused
  definition of the commitment byte layout that had already drifted from the
  one `hash()` uses, so it could only ever produce a digest no peer would
  reconstruct.
- The notify path no longer computes a share merkle root. The commitment does
  not cover the coinbase, so there is nothing per-miner left to compute there;
  the root was previously recomputed for every miner on every notify despite
  being constant for the life of a session.
- **BREAKING (JSON API):** the `status` field is renamed to
  `validation_status` on the `/share` and `/dag` endpoints and in
  `db-query` output; read the sibling `chain` field for chain position.
- Block metadata `Status` now tracks validation state only, with chain
  position moved to a separate `chain` field.
- `ValidationError` carries a failure kind (`Consensus`, `StoreAccess`,
  `Recoverable`) so a transient store failure no longer shuts the node down.
- Ingest-time prevout validation no longer judges whether a prevout's source
  is confirmed or whether the prevout is already spent. Both answers change
  with a reorg, so recording them as a permanent `Invalid` barred a
  higher-work fork from ever being adopted when the same transaction appeared
  on both sides of the fork. Confirmation re-checks them with the reorg
  overlay applied, and marks the block `Invalid` there.
- A template that cannot be prepared now stops the notifier, which shuts the
  node down, instead of being logged and skipped. The watch channel hands its
  last value to every connected and newly connecting miner, so skipping left
  the pool hashing a previousblockhash bitcoin had moved past, with nothing to
  age the job out.
- An empty sharechain PPLNS window and a zero PPLNS total difficulty are both
  errors rather than fallbacks onto the bootstrap address, so they reach the
  notifier and shut the node down. Paying a whole coinbase to one address at
  the moment the payout data is known to be wrong is worse than stopping.
  Neither is a bootstrapping state: genesis is on the confirmed index, so a new
  chain has it in the window, and the total difficulty is at least 1 on every
  network unless `difficulty_multiplier` is configured below 1.0, which
  truncates to zero when cast.
- Every block a promotion confirms is now reported at its own height, instead
  of only the block that triggered the promotion being reported at the new
  confirmed tip's height. A promotion confirms a whole prefix whenever
  confirmation was stalled and then catches up, and the rest of that prefix was
  missing from the share feed and from the pool effort numerator entirely.
- The mining base search keeps a validated block it has already found when it
  hits its search bound, instead of discarding it and falling back to the
  confirmed tip. Discarding it defeated the search in the case it exists for: a
  subtree above the confirmed tip large enough to exhaust the budget, which a
  peer can produce cheaply at minimum pool difficulty.
- The organise worker's pending buffer no longer holds one entry per delivery
  of the same block. A stored `HeaderValid` block is re-validated and
  re-emitted every time a peer sends it, so replaying one observed share filled
  the buffer and started dropping live blocks -- which are already stored with
  their bodies, so nothing re-requests them and confirmation stops at their
  height.
- The DoS gate now checks the header's merkle root against the transactions
  carried with the block. A block's identity is its header hash, so a peer
  could attach arbitrary transactions -- up to the 200 KB size limit, and even
  in reply to a block requested by hash -- and have them buffered and stored
  under a hash that said nothing about them.
- Uncle block bodies are required only for blocks inside the PPLNS zone. The
  BlockReceiver admits a block whose uncle sits below `prune_height`, because
  those bodies are never fetched, but validation required them in both tiers --
  so such a block was stored and then failed validation forever on data nothing
  would request. Uncle acceptance is now a pure function of chain shape, with
  body presence checked separately which runs during block validation in pplns
  zone
- A failed `mark_invalid` is no longer reported as an invalidation. The batch
  is dropped uncommitted, so the block keeps its `HeaderValid` status and
  candidate membership and confirmation still stops at its height; both the
  chain-context path and the `InvalidBlock` event path acted as though the
  candidate chain had been rebuilt. The block is now re-buffered for a retry
  where it is available, the confirmed-chain follow-up is skipped where it is
  not, and a closed store writer channel is fatal rather than logged.
- The validation tier is recorded on `OrganiseEvent::Block` instead of being
  re-derived by the organise worker. Both stages read `check_pplns_zone`
  independently and the candidate tip can shorten between them, so a block
  tiered below the PPLNS zone at stage 1 could be marked `BlockValid` back
  inside the zone with its merkle root, coinbase, witness commitment and
  scripts never checked. Those checks now run before promotion when that flip
  happens.
- `ValidationError` gains a fourth failure kind, `Unresolvable`: a check that
  needs data this node no longer retains and that no retry can decide. The
  organise worker drops such a block without recording a verdict, rather than
  buffering it. A PPLNS anchor deeper than the retained window is the first
  case; it was `Recoverable`, which buffered the share under a parent height
  that drains never revisit, so the entry held its slot until the buffer began
  dropping live blocks.
- `difficulty_multiplier` is validated at config parse: it must be a finite
  whole number of at least 1. Every consumer reads it through an `as u128`
  cast, so a smaller value truncated to zero and a fractional one silently
  rounded down, changing the payout window for the whole pool.
- Invalidating the last candidate above the confirmed tip now leaves the
  candidate top at the confirmed tip instead of deleting it. An absent top
  candidate height means the candidate chain has never been written, which
  stopped `organise_block` from promoting and let any header become the
  candidate tip with no parent, contiguity or work check.
- Coinbase maturity is measured from the stored `coinbase_root_height` to the
  spending block's own height, so the verdict no longer depends on which
  branch this node has confirmed. `check_prevouts_and_find_coinbase` is now
  `check_prevouts` and enforces existence, the payout window, and maturity in
  one batch read; `find_immature_coinbase_prevout` is removed.
- PPLNS payout is anchored on `prev_share_blockhash` instead of the live tip.
- The PPLNS window scan is bounded relative to its anchor.
- The PPLNS window retains an extra 1% of shares.
- Uncle selection requires at least `HeaderValid` status and excludes
  ancestors, nephews, and blocks beyond `MAX_UNCLES_DEPTH`.
- The mining base is loaded from confirmed tip descendants rather than the
  confirmed tip itself.
- The organise worker's pending block buffer capacity is reduced to bound
  memory use.
- The fallback confirmation path is removed.
- The unused `OrganiseEvent::Header` variant is removed; header
  organisation was already a direct store call.
- CI runs the workspace test suite both with and without the `sim` feature.
- The share blockhash is computed once per stratum submit, and the
  extranonce only when an emission needs it.

### Fixed

- Reject blocks whose transactions exceed `BLOCK_TXS_SIZE_LIMIT` before
  buffering them.
- Buffer a block until its parent and uncle bodies are available, so
  validation no longer fails on missing ancestor transactions.
- Re-check prevouts when extending and when reorging the confirmed chain,
  using an in-batch overlay so blocks in the same batch are visible.
- Use parent height plus one when checking coinbase maturity.
- Reorg the candidate chain onto the best surviving branch when a block is
  invalidated, instead of stalling confirmation at its height.
- Stop adding `Invalid` blocks to the candidate chain or confirming them.
- Mark a block `BlockValid` only once its parent is `BlockValid`.
- Mark prune-window blocks `BlockValid` so confirmation can pass them.
- Set the candidate top correctly on reorg.
- Drain descendants of every removed block on reorg, not just the tip.
- Re-buffer and retry a block that failed with a recoverable error instead
  of leaving the chain stalled.
- Validate share timestamps against chain structure.
- Remove a TOCTOU race between reading the chain tip and its height.
- Propagate errors when building the output distribution instead of
  falling back to a default.
- Fix a flaky tip-currency test that depended on a one-second clock tick.
- Store a locally mined block and organise its header atomically, matching
  the received-share path and fixing a sync failure under the sped-up
  nightly simulation.
- Record a miner's share even when it misses pool difficulty, fixing
  under-reported per-miner hashrate as pool difficulty rose.
- Publish self-contained multi-arch release manifests, with cleanup of
  per-arch temporary tags on both success and failure.

## [v0.13.0] - 2026-07-14

### Added

- Network isolation for P2P: the bitcoin network name is now embedded
  in the libp2p protocol strings (request-response, Kademlia, and
  Identify) and in the Noise handshake prologue. Nodes on different
  networks (main, testnet4, signet, regtest) derive different protocol
  strings and fail to negotiate. This results in so cross-network
  connections being dropped during the Noise handshake before any
  P2Poolv2 messages are exchanged or peer slots are allocated.

- Ansible deployment: Add playbook and roles to deploy P2Poolv2 nodes.
  Supports multiple instances (e.g. mainnet + testnet4) on the same
  host with per-instance configs, systemd services, and data
  directories. Includes nginx reverse proxy role with rate limiting,
  WebSocket support, Let's Encrypt certificates, and optional Grafana
  proxy. Credentials managed via ansible-vault. See ansible/README.adoc
  for setup instructions.

- Pruning support: Add two-zone block body validation, PPLNS zone and
  Prune Zone. Full block bodies are required for PPLNS zone at sync
  time. We fetch and retain only headers in the prune zone. All blocks
  below the prune zone will be deleted in a future PR. See wiki page
  on Pruning and/or the LLM architecture docs in docs/architecture for
  more details.
  - Block bodies are only fetched within PRUNE_DEPTH of the candidate
    tip. Blocks below this are validated header-only with PoW at sync
    time.
  - `validate_below_pplns_depth`: lightweight validation for
    prune-zone blocks, including PoW, uncles check, block size, tx
    count.
  - `coinbase_root_height` stored in StoredTxOut: tracks oldest
    coinbase ancestor. Outputs deeper than PPLNS_DEPTH from tip are
    unspendable.
  - Confirmation pipeline promotes prune-zone blocks without body
    data.  SpendsIndex skipped for these blocks as outputs are
    unspendable anyway.
  - `verify_chain` tool respects prune boundary. There are no body
    checks below it.
  - Constants: `PPLNS_DEPTH=120960`, `PRUNE_DEPTH=241920`,
    `PRUNE_INTERVAL=360`.

- ShareBlock relay: blocks are now pushed directly as full ShareBlocks
  instead of the Inv-then-fetch protocol, reducing propagation latency.
  Blocks are relayed on validation and broadcast only when the chain is
  current.

- Kademlia peer discovery with periodic bootstrap. libp2p identity is
  now configured from the node key, routable IPv6 address detection is
  improved, and the node advertises its external address to peers.

- Local block validation: locally mined blocks are enqueued for
  validation before being broadcast, matching the same path as
  remotely received blocks. Blocks are always broadcast after
  successful validation.

- Simulation framework: no-PoW share emitter, sim_overrides module,
  separate sim binary crate, log-based metrics with target rate
  auto-detect, nightly integration test, and simulation runbook.

- TLA+ pruning specification with two-window (Spend and Prune) model
  and blockchain transaction specs.

- Build script that embeds the git version; version is printed in info
  log on startup.

- Docker image builds for release tags. Podman-specific commands added
  to docker compose setup.

- Nightly sim script with configurable dial fanout, lagging node
  detection, and clean starts between runs.

### Changed

- RocksDB bloom filters enabled for column families using point
  queries, improving read performance.

- Limit transient dependencies to only those required, reducing
  compile times and binary size.

- PPLNS window rebuild no longer evicts the cache, avoiding redundant
  recalculations during sync.

- Candidates with available body are now preferred when selecting
  uncles.

- Do not candidatize a block that is already confirmed. Update
  candidates when a local block is confirmed.

- Use fresh timestamp when building work instead of reusing stale
  values.

- Send getheaders when a received block has a missing parent, resuming
  sync without waiting for the next periodic retry.

- Refactor node main into separate build and runner functions. Move
  sim to a separate binary crate with sim_overrides module localising
  pool difficulty, payout distribution, genesis, PoW, and emission
  overrides.

- Remove network parameter from Emission Worker.

- Use Bitcoin Core 31.0 for regtest in sim.

- Docker compose uses net mode host to avoid NAT issues.

- Run docker checks and builds only on release branches.

- Use debug logging level for nightly runs.

### Fixed

- Block receiver no longer early-returns on pending blocks, which
  could cause missed block processing.

- Sim uncle rate metric no longer over-counts under reorg churn by
  counting distinct blocks instead of all appearances.

- Do not advertise observed address with ephemeral source port to
  peers, which caused unreachable address entries in peer routing
  tables.

- Reject inbound messages whose advertised payload length exceeds the
  maximum message size before allocating the payload buffer. Closes a
  DoS/OOM vector where a malicious peer could advertise a large length
  prefix to exhaust memory.

## [v0.12.0] - 2026-06-12

### Changed

- PPLNS payout implementation is selected based on pool mode from
  stratum config. Simple PPLNS uses shares stored in rocksdb for
  hydrapool standalone PPLNS mode. Sharechain PPLNS uses shares from
  rocksdb stored for the chain DAG.

## [v0.11.2] - 2026-06-12

### Fixed

- Fix high-hashrate miners causing 90%+ rejection rate for
  low-hashrate miners in Hydrapool (standalone PPLNS) mode. The share
  chain ASERT difficulty acts as a global floor for all shares. When a
  powerful miner (e.g. Antminer S21 at 200TH) joined a pool of
  NerdAxe miners (~30TH total), ASERT raised the pool difficulty to
  match the combined hashrate, making it impossible for low-hashrate
  miners to produce shares meeting the pool target. In Hydrapool mode
  the ASERT pool difficulty check on submitted shares is now skipped,
  so per-worker vardiff is the sole difficulty control.

### Added

- Pool operating mode config field (`mode` in `[stratum]` section).
  Defaults to `p2poolv2` (full share chain with ASERT enforcement).
  Set to `hydrapool` for standalone PPLNS pools where the ASERT pool
  difficulty check is skipped and the share commitment is omitted from
  the coinbase to save space.

## [v0.11.0] - 2026-05-25

### Fixed

- Fix confirmed chain divergence during sync. Blocks are now confirmed
  strictly in candidate chain order instead of by block body arrival
  order. The candidate chain resolves historical forks via cumulative
  work (ASERT breaks equal-work ties at the next height through
  different parent timestamps), and the confirmed chain follows it.
  Previously, `build_direct_candidates` confirmed whichever block body
  arrived first at each height, which could diverge from the peer's
  confirmed chain, causing PPLNS distribution mismatches and merkle
  root validation failures.

- Add uncle body availability check before block confirmation. Both
  `should_extend_confirmed` and `reorg_confirmed` now verify that all
  uncle bodies referenced by candidate blocks are available in the
  store before promoting them. This prevents missing uncle data in the
  PPLNS window which caused incorrect payout distributions.

- Add fallback confirmation path. When the candidate chain cannot be
  advanced (e.g. stuck on a fork with missing block data), any block
  at confirmed_height + 1 that is a child of the confirmed tip with
  all block and uncle data available can be confirmed. This allows
  locally mined blocks to advance the confirmed chain.

- Trigger confirmed chain advancement when blocks are buffered by the
  organise worker. After a candidate chain reorg, the block at
  `confirmed_tip + 1` may already have its body stored but no
  OrganiseEvent was sent for it. The organise worker now calls
  organise_block when buffering blocks to pick up such blocks.

- Downgrade uncle-on-confirmed-chain validation log from error to
  debug. This validation failure is expected during sync when the
  confirmed chain has not yet settled and is harmless because the
  block body is still stored and confirmed via the candidate chain
  path.

- Cap the candidate chain scan in `find_promotable_candidates` to
  `FETCH_BATCH_SIZE` entries beyond the confirmed tip. Previously
  scanned the entire gap to the candidate tip (up to 50k+ entries),
  causing ~25ms delays per call during sync.

## [v0.10.15] - 2026-05-19

### Fixed

- Gracefully handle bad submit responses from broken ASICs

## [v0.10.15] - 2026-05-17

### Fixed

- Fix worker stats reset on reconnect. We used to replace existing
  worker entries, resetting `shares_valid_total` to zero. Changed to
  preserve accumulated stats across reconnections.

- Add grace period for stats persistence. Inactive workers are kept
  for 6 hours and users for 3 days before being removed from stats,
  allowing reconnections to preserve accumulated history.

## [v0.10.14] - 2026-05-16

### Fixed

- Fix user and worker `shares_valid_total` Prometheus counter overflow.
  The TWO32 multiplication used saturating_mul on u64, capping at
  u64::MAX for users with accumulated difficulty above ~4.29 billion.
  Switched to f64 arithmetic which handles the full range correctly.

## [v0.10.13] - 2026-05-15

### Changed

- Use precomputed merkle branches in share validation instead of
  re-parsing all transaction IDs from hex on every mining.submit.
  The branches are computed once when the block template arrives and
  reused across all miners, eliminating ~30% CPU overhead from hex
  parsing and full merkle tree rebuilds. Submit latency reduced by
  ~33% average and ~51% at p99, throughput increased ~40%.

- Parameterize JMeter stratum test plan so host, port, thread count,
  ramp-up, duration and submit delay can be overridden from the
  command line via JMeter properties.

### Added

- Standalone JMeter load generator script (run_remote_load.sh) for
  driving stratum traffic against a remote server without needing a
  local build or mock-bitcoind.

## [v0.10.12] - 2026-05-14

### Added

- Max stratum connections limit to prevent resource exhaustion from
  too many concurrent miner connections.

- Support for `extranonce.subscribe` stratum extension, allowing
  miners to request extranonce updates.

- Support for user-provided start difficulty with d and th params in
  password field.

- Per-user share valid total prometheus metric for tracking individual
  miner contribution rates.

- Test coverage for max connections limit, empty authorize requests,
  non-hex nonce in submit params, NotSubscribed and InvalidJobId
  stratum error paths.

### Changed

- Stratum error handling refactored to use a dedicated
  `StratumErrorCode` module with a minimal set of error codes,
  replacing the ckpool/blitzpool codes that were not used in
  production. Validation failures now pass the error reason in the
  response message.

- Set coinbase locktime and sequence per BIP54 and rename coinbase
  builder functions for clarity.

- Use Vec for share duplicate detection instead of HashMap.

- Feature gate hydrapool PPLNS share storage so it is only compiled
  when the hydrapool pplns storage feature is enabled.

- Use non-blocking compact console logging and quieter info-level
  logging to reduce log noise.

- Use debug log level for max connections reached events.

- Use share count for all users with non-zero shares in metrics.

- Simplify finding height from coinbase and remove extract height
  from coinbase dead code.

- Update mainnet genesis block.

### Fixed

- Remove unwraps from submit param parsing and diff validator to
  prevent panics on malformed miner input.

- Check for none version masks to avoid panics when version rolling
  is not configured.

- Fix docker signet bootstrap script.

- Fix typos across the codebase.

## [v0.10.11] - 2026-05-09

### Changed

- Share header sync now uses height-based DAG walking instead of
  confirmed-chain walk + uncle reference chasing. The sender collects
  ALL valid blocks at each height from the height index, producing a
  complete topologically sorted subgraph. This fixes sync failures
  caused by missing fork block ancestors that the old approach never
  included.

- Locator matching relaxed from confirmed-only to any valid block
  status (HeaderValid, Candidate, Confirmed, BlockValid). This
  prevents follow-up batch failures when the last header in a batch
  was a fork block.

- Receiver supports multiple chain anchors per batch, allowing
  height-based batches with blocks from different branches to
  validate correctly.

### Fixed

- Fork block ancestors missing from header sync response. The old
  confirmed-chain walk + `collect_uncle_chain` missed fork blocks whose
  `prev_share_blockhash` pointed to non-confirmed blocks, causing
  "parent not in batch or store" errors during testnet4 sync.

- Out-of-order header arrival no longer creates phantom entries at
  height 1 in the height index. `initialise_new_header` now returns an
  error when the parent is missing instead of silently defaulting.

- Missing external parents in a share headers batch now trigger a
  retry with a deeper locator instead of dropping the batch.
  HeaderSyncError enum distinguishes retryable errors (missing
  parent/uncle) from non-retryable errors (ASERT mismatch,
  insufficient work). Retry depth is computed from the lowest anchor
  height in the failed batch.

- `build_locator` and `send_getheaders` accept a depth parameter so
  the retry locator can start further back than the confirmed tip.

## [v0.10.10] - 2026-05-06

### Fixed

- Locator response now starts the confirmed chain walk from
  `anchor_height` - `MAX_UNCLES_DEPTH`, ensuring uncle blocks
  referenced by shares near the anchor are included in header
  batches. Previously the walk started at anchor_height + 1, causing
  "Declared uncle not delivered in batch and not in store" errors that
  broke sync between nodes.

- Block fetcher now dispatches body requests to the announcing peer
  (the inv/headers source) when the chain is current. Previously
  round-robin selection often picked a peer that hadn't received the
  body yet, resulting in NotFound responses and 2-7 second lag on
  non-mining nodes.

- Node now retries header sync every 60 seconds when the confirmed
  tip is stale (older than 300 seconds). Previously a single failed
  sync attempt during handshake left the node permanently stuck with
  no recovery path.

- Locator response now chases transitive uncle references
  (uncle-of-uncle chains) so the receiver has all declared uncle
  bodies available. Previously only direct uncles of confirmed blocks
  were included, causing "Declared uncle not delivered in batch"
  errors when an uncle itself referenced another uncle.

## [v0.10.9] - 2026-05-02

### Fixed

- Ignore verify_chain binary from cargo dist release binaries

## [v0.10.8] - 2026-05-02

### Changed

- Streamline header organisation by simplifying the candidate chain
  extension path and removing redundant lookups during header sync.

- Block fetcher now fetches missing blocks in batches instead of
  one at a time, reducing round-trips during sync.

- Buffer out-of-order blocks in the BlockReceiver actor until their
  parent and uncle dependencies are ready, then validate ASERT
  difficulty and commit atomically. Cascading descendants are driven
  iteratively when ancestors arrive.

- Remove `schedule_dependents` from the organise worker.
  `drain_pending_blocks` and the normal block pipeline already handle
  chain advancement, so scheduling dependents caused 40% redundant
  validation work during sync.

- Refactor `get_candidate_blocks_missing_data` into smaller functions
  for readability: `missing_data_scan_start` and
  `scan_heights_for_missing_blocks`.

### Fixed

- Use confirmed tip (not candidate) in `is_current()` to fix slow
  initial sync. The candidate tip is always recent during sync (each
  newly-received header has a fresh timestamp), which prevented inv
  suppression. Using the confirmed tip correctly identifies the node
  as not-current during initial sync, allowing bulk header-first sync
  to run in batches of 2000 instead of one block per inv message.

- BlockReceiver now checks uncle block bodies via `share_block_exists`
  and fetches missing uncles, preventing confirmation stalls when uncle
  bodies were never retrieved.

## [v0.10.7] - 2026-04-28

### Fixed

- Increase `MAX_TIP_AGE_SECS` from 60s to 300s to prevent chain stall
  where inventory messages were ignored after sync. The chance of a
  60s gap is about 1 in 400. At 5min we have a 1 in trillion chance
  now.

## [v0.10.6] - 2026-04-24

### Fixed

- Fix uncle sync errors by skipping uncles when looking for anchor
  and committing new headers so new branch lookups can see them.

- Respond to getdata block for all known blocks, not just confirmed
  ones.

- Update locator handling to use confirmed chain only and remove
  pre-seeding headers when handling headers messages.

- Initialise new header only if it doesn't exist, avoiding
  overwrites during sync.

- Include uncles when building block fetch list during sync.

- Clear block fetcher for any received block to avoid stale
  in-flight requests.

- Include details in Message::NotFound response.

### Changed

- Follow candidate chain for payout distribution.

- Change the testnet4 genesis to today. This is our testnet4 daa
  anchor. Genesis timestamps are now in genesis data.

- Stop clamping asert daa to bitcoin difficulty.

- Refactor extend and reorg candidate functions for clarity.

- Dashboard: show chain tip and height in page title, show
  difficulty, and fix layout for mobile.

### Added

- Add `debug_tools/share_latency.py` for computing share propagation and
  confirmation latencies across nodes from log files. Supports glob
  patterns, per-pair and aggregate statistics, and --include-uncles flag
  to separately track uncle vs confirmed chain latencies.

## [v0.10.5] - 2026-04-20

### Fixed

- Fix shared headers to always include uncles at chain boundary. This
  bug was causing sync to fail when this corner case was reached.

- Send getheaders in response to Inv blockhash for proper sync. We do
  not immediately send ShareBlock now, instead we let getheaders and
  headers sync drive the chain sync.

- Don't emit BlockFetch for ancestors on BlockReceive, reducing
  redundant fetches. Related to the fix in the previous point.

- Fallback to confirmed tip only on NotFound, propagating real store
  errors instead of silently masking them.

### Changed

- Per-peer rate limiting with dedicated service tasks. Each connected
  peer now gets its own spawned task with an independent rate limiter,
  so one flooding peer cannot block requests from others. Requests are
  forwarded via bounded channels with two-tier overload protection:
  channel full (instant disconnect) and rate limit timeout (sustained
  flood disconnect). Peer service tasks are spawned on connection and
  cleaned up on disconnect.

- Raise default max_requests_per_second from 1 to 100 to match sample
  config and support legitimate sync traffic.

- Remove rate limit window config option. The rate limit config uses
  per second semantics, so the window option was unnecessary.

- Check candidate chain (not just confirmed) for is_current

- Send Inv messages with peer block knowledge for protocol correctness

- Remove bitcoin transactions from ShareBlock to reduce message
  size. We will deal with building bitcoin blocks for submitting from
  other pool peers in a later version.

- Ignore Request ShareBlock messages during sync. This avoids block
  fetch storms during initial sync from both sides of the chain,
  genesis and tip.

- Clean up unused peer id from ShareBlockReceived as we don't respond
  to share block received to the same peer now.

## [v0.10.4] - 2026-04-18

## Added

- cargo dist artefact for dashboard static files

## [v0.10.3] - 2026-04-18

- Dashboard: add favicon
- Dashboard: switch to pico dark mode
- Dashboard: add P2Poolv2 logo in nav bar with mission tagline
- Dashboard: add link to p2poolv2.org landing page
- Dashboard: change logout to link style for consistency
- Dashboard: show difficulty alongside bits in share details

## [v0.10.2] - 2026-04-18

- Add testnet4 genesis block

## [v0.10.1] - 2026-04-16

### Changed

- Update version in Cargo.toml

## [v0.10.0] - 2026-04-16

### Added

- Input value sufficiency validation: non-coinbase share transactions
  are rejected if total input value is less than total output value,
  and total input value must not exceed `Amount::MAX_MONEY`
  
- Sigop cost validation: share blocks are rejected when the aggregate
  BIP141 sigop cost exceeds `MAX_BLOCK_SIGOPS_COST` (80000), using
  `Transaction::total_sigop_cost` with the collected spent outputs

- BIP141 witness commitment on the share coinbase: the coinbase now
  carries a second output containing `SHA256d(witness_root ||
  reserved_value)` over wtxids of the share transactions (coinbase
  wtxid replaced with all-zeros per BIP141), and the coinbase input
  carries the 32-byte witness reserved value on its witness stack

- `validate_share_witness_commitment` validator recomputes the
  witness root and compares it against the embedded commitment

- `StoredTxIn` wrapper persists TxIn witness data in the Inputs CF
  (bitcoin's `TxIn::consensus_encode` does not include witness, since
  BIP144 serializes witnesses at the Transaction level)

### Changed

- **Breaking database change**: the Inputs CF now stores TxIn bytes
  followed by the witness encoding via `StoredTxIn`. Existing
  databases populated by earlier versions cannot be read; users must
  resync from genesis. `rm -rf store.db` and then start again.

- `create_coinbase_transaction` now takes the other share
  transactions so it can compute the BIP141 witness commitment

- `validate_share_coinbase` expects two coinbase outputs (payout +
  witness commitment) instead of one

- `validate_scripts` refactored to `validate_scripts_values_and_sigops`
  which collects spent outputs once per transaction and runs script,
  value, and sigop validation in a single pass

### Fixed

- `test_three_nodes_share_sync` ignored: the
  `test_data/share_sync/share_blocks.json` fixture predates the
  BIP141 share coinbase format and needs regeneration

## [v0.9.1] - 2026-04-13

### Changed

- Updated version in Cargo.toml
- Updated release notes to sync with version

## [v0.9.0] - 2026-04-13

### Added

- Coinbase maturity validation: prevouts spending coinbase outputs are
  rejected unless the containing block is at least 6048 blocks deep
  (70% of blocks-per-day at 10s block time)

- StoredTxOut struct marking outputs with `is_coinbase` flag in Outputs
  CF

- Batch txid-to-blockhash lookups via `get_blockhashes_for_all_txids`

- Updated setup instructions to use prebuilt binaries

### Changed

- Replaced `is_missing_any_prevout` with
  `check_prevouts_and_find_coinbase` combining existence check and
  coinbase detection in a single batch read

- Optimised `are_all_txids_confirmed` to use two batch calls instead
  of per-txid individual lookups

- Deduplicate blockhashes before looking up metadata

## [v0.8.0] - 2026-04-12

### Added

- Sharechain PPLNS accounting with running payout distribution,
  reorg handling, fork buffer, and u128 difficulty (#402, #422, #425,
  #426, #429, #430, #433, #434)
- Share validation pipeline: context-free checks, header validation
  during sync, script validation via libbitcoinconsensus, coinbase
  commitment verification, coinbase payout validation, timestamp
  validation, and transaction prevout spend validation (#414, #417,
  #418, #419, #443, #454, #455, #468, #469)
- WebSocket API support and simple dashboard (#399, #400)
- Batch queries for API requests and API request tracing (#445, #453)
- Donation fees in share commitment with required pairing of
  donation/amount config (#438, #439)
- Prepared notify params as first step toward remote mode (#406, #407)
- Solo mode stratum support (#408)

### Changed

- Switched to address-based identification instead of pubkey (#403)
- Improved header and block storage layout (#415)
- Shared PPLNS window with notifier and validation workers (#436)
- Simplified uncles emissions and payout distribution trait (#401, #428)
- Optimised address map and payout distribution collection (#431)
- Changed coinbase nsecs to u64 and network magic (#456, #435)
- Extracted height computation and subsidy calculation (#442)
- Send notify when chain is extended (#421)
- Build system switched to just; brought back jmeter load testing
  (#471, #472)

### Fixed

- Write atomicity during sync (#466)
- Chain sync reliability and block fetching on reconnects (#459, #463)
- Wait for parent share blocks during normal runs (#464)
- Connection health monitoring improvements (#460)
- Docker setup fixes (#470)
- Task failure handling in main.rs (#437)
- Integration test compatibility with validation (#457)

### Removed

- Unused build_notify and extraneous config files (#440, #458)

## [v0.7.0] - 2026-01-24

### Changed

- Performance Optimizations - Replaced JobTracker actor pattern with
  optimized sync primitives, added TCP nodelay, preallocated hashmaps,
  implemented lazy transaction deserialization, and reused HTTP
  clients for Bitcoin RPC calls

- Graceful Shutdown & Signal Handling - Implemented proper exit signal
  handlers with cross-platform support (Unix + Windows), added
  shutdown reason tracking for correct exit codes, and automatic
  metrics saving on shutdown

- Storage Layer Enhancements - Added new database indexes (uncles,
  transactions, candidates/confirmed, spends tracking), implemented
  RocksDB merge operators for thread-safe updates, and reorganized
  store module architecture

- TLA+ Formal Specification - Created formal specifications for share
  chain candidate/confirmation/reorg logic, added fairness properties,
  and documented uncle chain handling

- Share Chain & Reorg Support - Implemented chain reorganization
  support, added uncle block handling with work contribution to
  chain_work, and improved share commitment mechanism linking miner
  shares to Bitcoin coinbase

- Stratum Protocol Improvements - Added duplicate share detection,
  configurable difficulty handling for testing, optional address
  validation, and two-strike policy for authorization failures

- Metrics & Monitoring Fixes - Fixed user/worker counting, improved
  Prometheus exposition for accepted/rejected shares, added coinbase
  reward split metrics, and filtered inactive users from reporting

- Standalone/Hydrapool Mode - Added support for running without chain
  maintenance, optional accounting bypass for 100% donation mode, and
  configurable miner pubkey coinbase building

## Pre v0.7.0

We used tags like hydrapool.v0.x.0 and we didn't keep a changelog.

[Unreleased]: https://github.com/p2poolv2/p2poolv2/compare/v0.15.2...HEAD
[v0.15.2]: https://github.com/p2poolv2/p2poolv2/compare/v0.15.1...v0.15.2
[v0.15.1]: https://github.com/p2poolv2/p2poolv2/compare/v0.14.1...v0.15.1
[v0.14.1]: https://github.com/p2poolv2/p2poolv2/compare/v0.14.0...v0.14.1
[v0.14.0]: https://github.com/p2poolv2/p2poolv2/compare/v0.13.0...v0.14.0
[v0.13.0]: https://github.com/p2poolv2/p2poolv2/compare/v0.12.0...v0.13.0
[v0.12.0]: https://github.com/p2poolv2/p2poolv2/compare/v0.11.2...v0.12.0
[v0.11.2]: https://github.com/p2poolv2/p2poolv2/compare/v0.11.0...v0.11.2
[v0.11.0]: https://github.com/p2poolv2/p2poolv2/compare/v0.10.15...v0.11.0
[v0.10.15]: https://github.com/p2poolv2/p2poolv2/compare/v0.10.14...v0.10.15
[v0.10.14]: https://github.com/p2poolv2/p2poolv2/compare/v0.10.13...v0.10.14
[v0.10.13]: https://github.com/p2poolv2/p2poolv2/compare/v0.10.12...v0.10.13
[v0.10.12]: https://github.com/p2poolv2/p2poolv2/compare/v0.10.11...v0.10.12
[v0.10.11]: https://github.com/p2poolv2/p2poolv2/compare/v0.10.10...v0.10.11
[v0.10.10]: https://github.com/p2poolv2/p2poolv2/compare/v0.10.9...v0.10.10
[v0.10.9]: https://github.com/p2poolv2/p2poolv2/compare/v0.10.8...v0.10.9
[v0.10.8]: https://github.com/p2poolv2/p2poolv2/compare/v0.10.7...v0.10.8
[v0.10.7]: https://github.com/p2poolv2/p2poolv2/compare/v0.10.6...v0.10.7
[v0.10.6]: https://github.com/p2poolv2/p2poolv2/compare/v0.10.5...v0.10.6
[v0.10.5]: https://github.com/p2poolv2/p2poolv2/compare/v0.10.4...v0.10.5
[v0.10.4]: https://github.com/p2poolv2/p2poolv2/compare/v0.10.3...v0.10.4
[v0.10.3]: https://github.com/p2poolv2/p2poolv2/compare/v0.10.2...v0.10.3
[v0.10.2]: https://github.com/p2poolv2/p2poolv2/compare/v0.10.1...v0.10.2
[v0.10.1]: https://github.com/p2poolv2/p2poolv2/compare/v0.10.0...v0.10.1
[v0.10.0]: https://github.com/p2poolv2/p2poolv2/compare/v0.9.1...v0.10.0
[v0.9.1]: https://github.com/p2poolv2/p2poolv2/compare/v0.9.0...v0.9.1
[v0.9.0]: https://github.com/p2poolv2/p2poolv2/compare/v0.8.0...v0.9.0
[v0.8.0]: https://github.com/p2poolv2/p2poolv2/compare/v0.7.0...v0.8.0
[v0.7.0]: https://github.com/p2poolv2/p2poolv2/compare/v0.1.0...v0.7.0
