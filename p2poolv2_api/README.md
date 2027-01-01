# p2poolv2_api

HTTP API server for P2Pool v2. Built with [Axum](https://docs.rs/axum)
and exposes pool state over a REST-like JSON interface.

## Starting the server

The API server is started automatically by the main `p2poolv2` node
process. It binds to the hostname and port specified in the `[api]`
section of the configuration file.

It speaks HTTP/1.1 and serves a limited number of connections at once, one
for every twenty files the node may open, and never more than the 3,276 for
65,536 files. Further clients wait until a connection closes. A connection
closes when the head of the next request is not complete 35 seconds after the
last answer, so a client whose requests are further apart has to connect
again. A WebSocket stays open.

## Authentication

All REST endpoints are protected by optional HTTP Basic authentication.
When `auth_user` and `auth_token` are set in the `[api]` config
section, every request must include a valid `Authorization: Basic
<base64(user:password)>` header. If no credentials are configured,
all endpoints are accessible without authentication.

On a public node (`public_dashboard`) anyone reads the dashboard and the
share chain routes. The node's own routes answer only the login:
`/metrics`, `/blocked_ips`, `/jd_prepare`, `/share_transaction`,
`/out_of_band`, `/out_of_band/quote`, `/signin` and
`/dashboard/transaction/send`. While no login is configured they answer
nobody (`403`), since nobody can show that the node is theirs. Where only
its operator reaches a node, `public_dashboard` stays off and no login is
needed for anything.

A page or JSON answered to the login says `Cache-Control: private`, so a cache
in front of the node does not keep it for the next visitor.

A browser adds the login it keeps to whatever a website makes it send to the
node. So the routes that change something refuse a request that the browser
says comes from another site (`403`). Programs and scripts are not affected.
With `cors_allowed` other sites may call the API, but not with that login.

The WebSocket endpoint (`/ws`) uses a query parameter for
authentication instead of the `Authorization` header. Pass
`?token=<base64(user:password)>` when connecting. Make sure the token
value is URL-encoded (percent-encoded) so that characters like `+`,
`/`, and `=` are transmitted correctly. If no credentials are
configured on the server, the token parameter is not required.

Use the `p2poolv2_cli gen-auth` command to generate a salted HMAC
token suitable for the config file.

A `401` carries `WWW-Authenticate: Basic`, so that a browser shows its login
prompt, when a person opened the address in a browser (the request accepts
`text/html`) and when the request carried a wrong login. Any other request
gets the bare `401`, and so does one marked with `X-Requested-With`: the WASM
dashboard's probes stay silent and drive their own `unauthorized` indicator.

## Endpoints

- [GET /dashboard](#get-dashboard) -- Monitoring dashboard (no auth required)
- [GET /health](#get-health) -- Liveness check
- [GET /node_status](#get-node_status) -- Whether the node and what it depends on are in order
- [GET /metrics](#get-metrics) -- Pool metrics in Prometheus format
- [GET /chain_info](#get-chain_info) -- Share chain state
- [GET /shares](#get-shares) -- Confirmed shares by height range
- [GET /candidates](#get-candidates) -- Candidate shares by height range
- [GET /share](#get-share) -- Look up a share by hash or height
- [GET /share_headers](#get-share_headers) -- Raw share headers by height range
- [GET /miner](#get-miner) -- One miner's shares and weight in the PPLNS window
- [GET /payouts](#get-payouts) -- Every payee in the PPLNS window and its expected payout
- [GET /share_address](#get-share_address) -- The share address of a wallet's address, and a miner's login (Bitcoin Cash)
- [GET /share_utxos](#get-share_utxos) -- Share outputs and the payout rights on them (Bitcoin Cash)
- [GET /hashrate](#get-hashrate) -- Hashrate history as JSON
- [GET /kpi](#get-kpi) -- Overview KPI tiles as fixed-size scalars
- [GET /found_blocks](#get-found_blocks) -- Bitcoin blocks found by the pool
- [GET /found_blocks/summary](#get-found_blockssummary) -- One page of found blocks with effort averages and optional window aggregates
- [GET /found_block](#get-found_block) -- One found block by Bitcoin block hash
- [GET /found_block_shares](#get-found_block_shares) -- Which shares carry an accepted found block
- [GET /payout_trees](#get-payout_trees) -- Payout trees of found blocks (Bitcoin Cash)
- [GET /payout_tree](#get-payout_tree) -- One payout tree with its transactions (Bitcoin Cash)
- [POST /share_transaction](#post-share_transaction) -- Submit a signed share transaction (Bitcoin Cash)
- [POST /out_of_band](#post-out_of_band) -- Hand in a transaction default relay refuses (Bitcoin Cash)
- [POST /out_of_band/quote](#post-out_of_bandquote) -- What such a transaction pays and has to pay (Bitcoin Cash)
- [GET /out_of_band](#get-out_of_band) -- What the out-of-band service holds and trades (Bitcoin Cash)
- [GET /out_of_band/mined](#get-out_of_bandmined) -- What the pool earned with these transactions (Bitcoin Cash)
- [GET /peers](#get-peers) -- Connected peers
- [GET /pplns_shares](#get-pplns_shares) -- PPLNS accounting data
- [WebSocket /ws](#websocket-ws) -- Real-time event subscriptions

### GET /dashboard

The dashboard, rendered by the node in HTML without scripts: the overview,
and pages for blocks, miners, payouts, shares and help under `/dashboard/`. The
overview, a miner's page, and the first page of the shares, the blocks, the
peers and the payouts reload themselves every 10 seconds unless the address says
`auto=off`. The dashboard opens with the API login, or to anyone with
`[api] public_dashboard = true`.

The overview's address says what its chart shows:

- `chart=` is `sharechain` for the shares and `blocks` for who found the
  Bitcoin Cash blocks; without it, the hashrate.
- `range=` (`1h`, `24h`, `1w`, `1m`) is how much time it covers.
- `until=<unix seconds>` is the moment it ends at, which is now without it.

The Blocks chart counts the network's blocks from the headers the node keeps,
about two months of them on a new node. For a time before that it estimates
the total, and says so.

`/dashboard/transaction` is "Get a transaction mined": what the pool earned
with out-of-band transactions, and a form that sends one (`docs/out-of-band/`).

- **The operator's form** checks a signed transaction, says what it has to pay
  and sends it with the node's own key or through another miner. It is at
  `/dashboard/transaction/send`, always behind the login, and it takes nothing
  that another web page sends.
- **A visitor of a public node** gets a form without a login, which posts to
  `/dashboard/transaction`: `transactions` in hex, and with a miner's signature
  `signature` (base64) and `until`, the height the signed line ends at. The node
  looks at a transaction only when that signature, a payment to `relay_address`
  or an envelope answers for it. It takes 2.5 MB at most from 16 visitors at a
  time. A login that comes along changes nothing. 403 on a node that is not
  public.
- **What became of it:** either page with `?id=<the id it gave>` says so without
  another check, for about 990 blocks.

The overview opens with the node's status ([GET /node_status](#get-node_status)).

`/dashboard/give` is "Give shares away", on a Bitcoin Cash node: it moves shares
to another address with a line of text signed in the owner's wallet
(`docs/sharechain/signed-lines.md`). Whoever reads the dashboard may use it,
because that signature is all that moves a share.

- **The list:** `?from=<address>` shows the shares of an address that can move,
  the newest first and 100 on a page. `newest=<height>` starts lower, and `all=1`
  ticks every box. A link can tick no single share and never says who gets them,
  because whoever made it could have chosen both.
- **The form** posts `from`, `to` and one `share=<txid>:<vout>` for each share,
  and gets the line to sign. With the wallet's `signature` (base64) too, the
  transaction goes to this node's pool, and the answer leads to `?sent=<txid>`,
  which says what became of it. A 400 says what to change. The node takes 16 KiB
  at most, and nothing that another website sends (403).
- **Before share version 4** the page shows the shares and writes no line.
- **Its own limit:** visitors together send one transaction a second on average
  and 20 at once. That holds back neither peers nor `POST /share_transaction`.
  What the pool refuses because the share is in another waiting transaction does
  not count. Somebody who moves more than ten shares of their own to and fro all
  the time can still use the limit up; others then send from another node's page.

The Help page (`/dashboard/help`) builds the settings for a miner
(`docs/connecting-a-miner.md`). Its form is a `POST` to the same address, so
no address a miner types ends up in a URL or a proxy's log. The node keeps
nothing of it, and it answers a browser only when the form was sent from its
own page (`403` otherwise): another site could fill the form in with a payout
address of its own. What the operator set for every miner is left out of the
form: the share owner on a node with a `miner_address`, and Coinbase-Only on
one with `sv2_coinbase_only = false`.

Two buttons above the form post to `/dashboard/help/connect/wizard` and
`/dashboard/help/connect/walletconnect`, which read the miner's two addresses
from a wallet ([Connecting a miner](../docs/connecting-a-miner.md#the-two-addresses)).
The page of that connection, under `/dashboard/transaction/`, then is the Help
page with the form filled in. Whoever reads the dashboard may press them, but no
other website may send them: that gets a 403. A 400 says why no wallet can be
connected: the out-of-band service is off, or the node has not counted the
shares of the last week yet. A node without that service, or with a
`miner_address`, shows no such buttons.

Every page carries a Content-Security-Policy that lets the browser run no
script and load nothing but the node's own stylesheets, fonts and logos
(`src/api/dashboard/page_headers.rs`). A frontend under `web_root` gets no
such header.

`/robots.txt` asks search engines to read the front page and the help, and
nothing else. The node answers it itself, also when `web_root` holds one.

### GET /health

Returns `"OK"`. Useful for liveness checks. While the node is starting it
answers `503`, as every route but the dashboard and `/node_status` does.

### GET /node_status

Whether the node, and what it depends on, is in order: what the dashboard's
"Node status" shows. It opens as `/dashboard` does, and it answers from the
first second, while the node still waits for its Bitcoin Cash node.

```json
{"level":"notice","version":"0.0.1-alpha+eedf90039000","as_of":1798538347,
 "uptime_secs":2092,"stage":"running","stage_since":1798536255,
 "checks":[
   {"name":"bitcoin_node","label":"BCH node","level":"good","value":"Synced",
    "detail":"BCHN 29.2.1, block 395858, 8 peers","message":null,"progress":null},
   {"name":"share_chain","label":"Share chain","level":"notice",
    "value":"Syncing, 55.1%","detail":"height 54206 of 98251",
    "message":"This node catches up by itself.","progress":0.5517}],
 "bitcoin_node":{"software":"BCHN 29.2.1","blocks":395858,"headers":395858,
   "initial_block_download":false,"verification_progress":0.9999,"connections":8,
   "clock_ahead_secs":0,"unanswered_since":null},
 "share_chain":{"height":54206,"grew_at":1798538347,"newest_share_time":1798096250,
   "header_height":98251,"current":false,"stopped_by_split":false},
 "peers":{"connected":1,"outgoing":1,"incoming":0},
 "mining":{"port_open":true,"work_height":395859}}
```

| Field | Meaning |
|---|---|
| `level` | The worst of the checks: `good`, `notice` (worth a look, or it passes) or `urgent` (somebody has to act) |
| `as_of` | When the node put this together. This and every other time is in unix seconds |
| `stage` | `opening_store`, `waiting_for_bitcoin_node`, `starting_services` or `running`, since `stage_since` |
| `checks` | What the dashboard shows, in its order: `name` is fixed, `value` and `detail` are for people and may change. `clock` is there only when the clock is wrong. `message` says what to do, and `progress` runs from 0 to 1 |
| `bitcoin_node` | What `[bitcoinrpc]` answered last, asked every 10 seconds; a field the node does not give is `null` |
| `share_chain`, `peers`, `mining` | Left out until the node runs. `grew_at` is when the share chain last grew, by a share or, until the headers reach the present, by a header: a sync that adds nothing for 10 minutes is `Stuck` |

A program watches `level`, or the `name` and `level` of a check. What the
Bitcoin Cash node said about an error, and its own warnings, are in `message`
only for the operator: whoever sent the API login, or anyone on a node that
is not public.

### GET /metrics

Returns pool metrics in Prometheus/Grafana exposition format. Includes
the current coinbase reward distribution when a job is active.

### GET /chain_info

Returns which share chain the node is on, and its state.

**Response fields:**

| Field                      | Type            | Description                                 |
|----------------------------|-----------------|---------------------------------------------|
| `base_chain`               | `string`        | The chain the pool mines: `bch` or `btc`    |
| `network`                  | `string`        | The network of that chain, such as `mainnet` or `chipnet`. Bitcoin's main network is `bitcoin` |
| `genesis_blockhash`        | `string\|null`  | Blockhash of the genesis share              |
| `genesis_tag`              | `string\|null`  | Its first eight characters, which name the share chain in protocol strings and signed lines |
| `rule_tag`                 | `string\|null`  | The share-chain rules beyond upstream's, one segment for each; `null` on Bitcoin |
| `protocol_string`          | `string\|null`  | What two nodes must have in common to connect |
| `chain_tip_height`         | `number\|null`  | Height of the confirmed chain tip           |
| `total_work`               | `string`        | Total accumulated work (hex)                |
| `chain_tip_blockhash`      | `string\|null`  | Blockhash of the confirmed chain tip        |
| `top_candidate_height`     | `number\|null`  | Height of the highest candidate share       |
| `top_candidate_blockhash`  | `string\|null`  | Blockhash of the highest candidate share    |

A share address does not say which pool it is for: every pool on one network
spells it alike. The fields up to `protocol_string` do
(`docs/architecture/address-format.md`, "Which pool a share is on").

### GET /shares

Returns confirmed shares and their uncles blockhashes for a height range.

**Query parameters:**

| Parameter | Type     | Default    | Description                                       |
|-----------|----------|------------|---------------------------------------------------|
| `to`      | `number` | chain tip  | Height to query up to (inclusive)                  |
| `num`     | `number` | 10         | Number of shares going back from `to` (max 100)   |

**Response fields:**

| Field         | Type     | Description                  |
|---------------|----------|------------------------------|
| `from_height` | `number` | Start of the returned range  |
| `to_height`   | `number` | End of the returned range    |
| `shares`      | `array`  | List of share objects        |

Each share object contains: `blockhash`, `prev_blockhash`, `height`,
`miner_address`, `timestamp`, `bits`, and an `uncles` array of uncle
objects (each with `blockhash`, `prev_blockhash`, `miner_address`,
`timestamp`, `height`).

### GET /candidates

Returns candidate (unconfirmed) shares and their uncle blockhashes for
a height range. Same query parameters and response shape as `/shares`,
but operates on the candidate chain.

### GET /share

Look up a single share by blockhash or by height.

**Query parameters (exactly one required):**

| Parameter | Type      | Description                                      |
|-----------|-----------|--------------------------------------------------|
| `hash`    | `string`  | Full blockhash of the share                      |
| `height`  | `number`  | Height to look up (returns all shares at height) |
| `full`    | `boolean` | Include full transaction list (default false)     |

**Response:** JSON array of share detail objects. Each object includes:

| Field                       | Type            | Description                               |
|-----------------------------|-----------------|-------------------------------------------|
| `blockhash`                 | `string`        | Share blockhash                           |
| `height`                    | `number\|null`  | Share height                              |
| `status`                    | `string`        | Validation status of the share            |
| `parent`                    | `string`        | Parent share blockhash                    |
| `uncles`                    | `array`         | Uncle blockhashes                         |
| `miner_address`             | `string`        | Miner bitcoin address                     |
| `merkle_root`               | `string`        | Share merkle root                         |
| `bits`                      | `string`        | Compact target (hex)                      |
| `time`                      | `string`        | Human-readable timestamp                  |
| `bitcoin_header`            | `object`        | Embedded Bitcoin block header             |
| `template_merkle_branches_count` | `number`   | Depth of the template merkle branch path  |
| `transactions`              | `array\|null`   | Transaction IDs (only when `full=true`)   |

### GET /share_headers

Returns raw share headers for a confirmed height range, ordered
ascending by height. Unlike `/shares`, this returns the raw
`ShareHeader` structure and can optionally include share block
transactions.

**Query parameters:**

| Parameter                  | Type      | Default    | Description                                           |
|----------------------------|-----------|------------|-------------------------------------------------------|
| `to`                       | `number`  | chain tip  | Height to query up to (inclusive)                      |
| `num`                      | `number`  | 10         | Number of headers going back from `to` (max 100)      |
| `share_block_transactions` | `boolean` | false      | Include share block transactions in the response       |

**Response fields:**

| Field         | Type     | Description                           |
|---------------|----------|---------------------------------------|
| `from_height` | `number` | Start of the returned range           |
| `to_height`   | `number` | End of the returned range             |
| `headers`     | `array`  | List of share header entry objects    |

Each header entry contains the flattened `ShareHeader` fields and an
optional `transactions` array (present only when
`share_block_transactions=true`).

### GET /miner

Returns one miner's shares and weight in the share chain PPLNS window, so
a share chain explorer or miner software can show a miner's standing
without indexing the chain itself.

The window is the one the next share this node mines would pay: anchored
on the share it mines on, minus the shares not yet mature for payout, then
`PPLNS_WINDOW_SHARES` shares (see
`docs/architecture/payout-distribution.md`). It is walked and weighted by
the same `PplnsWindow` code that builds and validates coinbases, so the
numbers are the payout's own.

The node walks that window once per anchor, off the async runtime, and
records every miner's credits; every request until it starts mining on a
new share reads that snapshot, whatever address it asks about. So these
requests hold the window's lock, which job creation also takes, at most once
per share chain tip, however many arrive. `/share_utxos` makes a snapshot of
its own in the same way.

**Query parameters:**

| Parameter | Type     | Default | Description                                         |
|-----------|----------|---------|-----------------------------------------------------|
| `address` | `string` | --      | Payout address or share chain address (required)    |
| `limit`   | `number` | 100     | Max shares listed, newest first (1-100)             |

`address` is either of the two addresses a share header carries; neither
is derived from the other:

- **Payout address** (`miner_bitcoin_address`), which receives the
  coinbase payout. On Bitcoin Cash a CashAddr for the node's network, with
  or without its `bitcoincash:`, `bchtest:` or `bchreg:` prefix. On Bitcoin
  a Bitcoin address for the node's network.
- **Share chain address** (`miner_address`), which owns the share. On
  Bitcoin Cash `p2pool:`, `tp2pool:` or `rp2pool:`; on Bitcoin the bech32m
  `p2pool1`, `tp2pool1`, `sp2pool1` or `rp2pool1` form. Its shares' weight
  is paid to the payout address each share names, shown per share.

An address with nothing in the window gets zero counts and an empty
`shares` list, not an error.

**Response fields:**

| Field             | Type     | Description                                                       |
|-------------------|----------|-------------------------------------------------------------------|
| `address`         | `string` | The queried address as this node spells it (CashAddr with prefix) |
| `address_type`    | `string` | `payout` or `share`                                               |
| `anchor`          | `string` | Share the window is anchored on (the share this node mines on)    |
| `anchor_height`   | `number` | Height of the anchor                                              |
| `window`          | `object` | `newest_height`, `oldest_height`, `share_count` and `weight` of the whole window, and `weight_scale`, the unit of every weight in the response |
| `share_count`     | `number` | Window shares that pay this address. On Bitcoin Cash one that is a block which lost its race, or was mined more than a block off the chain, pays nobody and is only in `window.share_count` |
| `uncle_count`     | `number` | Uncles this address mined that window shares include              |
| `weak_share_count` | `number` | Weak shares this address mined that window shares carry (Bitcoin Cash) |
| `weight`          | `string` | This address's summed weight, after each share's own donation and fee on Bitcoin Cash |
| `share_fraction`  | `number` | `share_count` / `window.share_count`: its share of the window     |
| `payout_fraction` | `number` | `weight` / `window.weight`: its fraction of the next block's PPLNS payout |
| `coinbase_value`  | `number` | Coinbase value of the current template in satoshis, or `null` without a template |
| `payout_level`, `payout_level_satoshis` | `number` | Bitcoin Cash: the level its slice of a block is drawn at, and the smallest payment at that level. A share chain address has the level of the payout address its newest entry pays. `null` on Bitcoin, with nothing in the window, and when that payout address receives a donation or fee, which is never drawn |
| `paid_by_draw`    | `bool`   | Bitcoin Cash: whether a draw decides about its payment in the next block. That is so when its slice is below the level and others have slices below it at that level too; alone there, every block pays it the slice. `false` without a template |
| `expected_income_a_month` | `number` | Estimated satoshis a month from its own weight, if it keeps the hashrate it had in the window and the chain its difficulty. `null` without a template or a pool hashrate |
| `expected_payments_a_month` | `number` | Estimated payments a month at `payout_level`, at most one a block. A slice below the level wins as often as its part of what one win pays: the pot of all such slices at that level, shared out in payments of at least the level, or whole when it holds less. The coinbase draws the whole slice of a payout address, so a share chain address has the payments of the payout address that gives its level, also when others mine to it. `null` without a level, a template or a pool hashrate |
| `monthly_swing`   | `number` | Estimated distance of a month's income from its mean, as a fraction of it, from its credits and its payments a month |
| `hashrate`, `recent_window` | `number`, `array` | Its hashrate on this node in hashes a second, and the submissions behind it: how many, over how many seconds. `null` when it does not mine here |
| `shares`          | `array`  | Shares and uncles it earns weight from, newest first, at most `limit` |

Each `shares` entry has `blockhash`, `height` (an uncle is credited at the
height of the share that includes it), `nephew` (that share's blockhash, or
`null` for a window share), `difficulty`, `weight`, `payout_fraction` (what it
adds to the one above), `payout_address`, `weak_count` (weak shares it carries)
and `weak_shares` (weak shares the entry stands for, 0 for a share or an uncle).

Weights are in the payout's scaled units: a share earns 10 times its base
weight plus 1 times the base weight of each uncle it includes, an uncle 9
times its own. The base weight, reported as `difficulty`, is the share's
integer difficulty on Bitcoin and its exact work, `2^256 / (target + 1)`,
on Bitcoin Cash (about 2^32 times its difficulty), so shares of nearby
small difficulties are weighed exactly. Weights and difficulties are
decimal strings because a window's total exceeds what a JSON number
carries exactly in most clients.

On Bitcoin Cash each share pays its own donation and fee out of its own
weight. As soon as one share in the window sets a donation or fee, every
weight in the response, the window's included, is in units of `1 / 10^8` of
the units above, as in the payout calculation; `difficulty` is never scaled.
`window.weight_scale` says which applies: `100000000` then, `1` otherwise.
Divide a weight by it before comparing it with one from another response, or
use `payout_fraction`, which does not depend on the unit.

Payout addresses that lock with the same script are one payee, as in the
coinbase, whichever network class a share names the script under.

`payout_fraction` is a fraction of the PPLNS payout. On Bitcoin that is the
coinbase less the donation and fee set in the header of the share that finds
the block. On Bitcoin Cash it is the whole coinbase, because the donations
and fees are already taken off the weights. It is an estimate: the window
moves with every share.

**Example** (Bitcoin Cash chipnet, payout address without its prefix):

```sh
curl -u user:password 'http://127.0.0.1:46884/miner?address=qze95tc2dqrnltvxfa5yhunwx5952f34fv28vandn2&limit=2'
```

```json
{
  "address": "bchtest:qze95tc2dqrnltvxfa5yhunwx5952f34fv28vandn2",
  "address_type": "payout",
  "anchor": "0d745ddc7a...daf4",
  "anchor_height": 113512,
  "window": {
    "newest_height": 113413,
    "oldest_height": 112719,
    "share_count": 695,
    "weight": "98191732741895254",
    "weight_scale": 1
  },
  "share_count": 8,
  "uncle_count": 2,
  "weak_share_count": 40,
  "weight": "1010136042252263",
  "share_fraction": 0.011510791366906475,
  "payout_fraction": 0.010287383815778928,
  "coinbase_value": 250041305,
  "payout_level": 5,
  "payout_level_satoshis": 17472,
  "paid_by_draw": false,
  "expected_payments_a_month": 441.1745852183273,
  "expected_income_a_month": 1134820536.0531526,
  "hashrate": null,
  "recent_window": null,
  "monthly_swing": 0.048178812337561314,
  "shares": [
    {
      "blockhash": "9910d8b6f5...f35b",
      "height": 113327,
      "nephew": "bc4dbffba9...92cf",
      "difficulty": "8182823716061",
      "weight": "73645413444549",
      "payout_fraction": 0.0007500164360897043,
      "payout_address": "bchtest:qze95tc2dqrnltvxfa5yhunwx5952f34fv28vandn2",
      "weak_count": 0,
      "weak_shares": 0
    },
    {
      "blockhash": "d8369dad66...2a0b",
      "height": 113326,
      "nephew": null,
      "difficulty": "8182823716061",
      "weight": "81828237160610",
      "payout_fraction": 0.0008333515956552269,
      "payout_address": "bchtest:qze95tc2dqrnltvxfa5yhunwx5952f34fv28vandn2",
      "weak_count": 0,
      "weak_shares": 0
    }
  ]
}
```

The first entry is an uncle the miner found, included by the share at height
113327. The window starts 99 shares below the anchor, because a share is paid
from 100 shares deep on (`BCH_COINBASE_MATURITY`; 6,048 on Bitcoin). In a chain
younger than that it starts at the anchor.

Querying a share chain address, for example
`?address=tp2pool:qq3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyga4duy5w2`, returns the
same shape with `"address_type": "share"`, and each share's
`payout_address` is whatever payout address that share named.

**Errors:**

- `400` -- `address` missing, malformed or for another network, or
  `limit` out of range:
  `{"error": "Invalid address 'bitcoincash:qq...': not a share address (...) nor a payout address (...)"}`
- `404` -- the node has no share chain yet.
- `503` -- the node's PPLNS window is not loaded yet, it reads a share or a
  Bitcoin Cash header this node has not received yet, or the anchor is
  deeper than its window cache reaches.

### GET /payouts

Every payout address the current PPLNS window credits, whether or not it
mines on this node, with what it would earn if a block were found now. On
Bitcoin Cash the donation and fee recipients are listed too, with the weight
the shares in the window give them.

**Parameters:** `page` (optional, default 1). A page has 25 payees; a page
past the end returns the last one.

| Field            | Type     | Description                                                      |
|------------------|----------|------------------------------------------------------------------|
| `anchor`, `anchor_height`, `window` | | As in `/miner`                                     |
| `coinbase_value` | `number` | Coinbase value of the current template in satoshis, or `null` without a template |
| `total`          | `number` | Payees on all pages                                              |
| `page`, `pages`, `page_size` | `number` | The page returned, how many there are, and the most payees on one |
| `payees`         | `array`  | This page's payees, highest weight first, then by address        |

Each `payees` entry has `address`, `weight` and `payout_fraction` (as in
`/miner`), `payout_level` and `payout_level_satoshis` (as there),
`expected_payout_satoshis` (`payout_fraction` of `coinbase_value`) and
`expected_income_a_month` (if the payee keeps the hashrate it had in the window
and the chain its difficulty). The expected amounts are `null` without
a template, the monthly one also without a pool hashrate. They are averages: a
payee whose slice is below its payout level is paid by a draw.

**Errors:** `404` when the node does not pay from the share chain window or
has no share chain yet, `503` as for `/miner`.

### GET /share_address

Returns the share address of a wallet's address, and with a payout address
the login of a miner whose shares it is to own. Bitcoin Cash only: `404` on a
Bitcoin node.

A share address and a wallet's P2PKH address name the same key and differ in
the prefix and the checksum alone, so the answer reads neither the store nor
the share chain. The form on `/dashboard/help` gives the same answer without
scripts and can read the addresses from a connected wallet, and
`p2poolv2_cli bch-share-address` converts an address offline.

**Query parameters:**

| Parameter | Type     | Description                                          |
|-----------|----------|------------------------------------------------------|
| `owner`   | `string` | The address that is to own the shares (required): a P2PKH CashAddr of the miner's own wallet, with or without its prefix, or a share address |
| `payout`  | `string` | The address a found block pays, of any type P2Pool pays. With it the answer has a `login` |
| `worker`  | `string` | The worker name in that login                        |

The owner is never filled in from the payout address.

**Response fields:**

| Field            | Type           | Description                                      |
|------------------|----------------|--------------------------------------------------|
| `network`        | `string`       | The Bitcoin Cash network the addresses are for   |
| `share_address`  | `string`       | The owner's key as the share chain spells it     |
| `wallet_address` | `string`       | The same key as its wallet spells it             |
| `login`          | `object\|null` | `user`, `password`, `user_identity` and `short_password` |
| `notes`          | `array`        | What to know about these addresses, as sentences |

`user_identity` is `user` and `password` in one line, for a miner without a
password field and for a Stratum V2 channel. `short_password` is `p2p=self`
when the payout address has the owner's key, otherwise `null`.

The login is for a node that takes the owner from it. One whose operator set
`miner_address` refuses any other owner
([Miner options](../docs/miner-options.md#options)).

An address that cannot be used gets `400`, with the reason in `error`.

### GET /share_utxos

Returns share chain outputs and the payout rights on them, for wallets,
explorers and order books. It only reads; `POST /share_transaction` hands in a
transaction that spends them. Bitcoin Cash only: `404` on a Bitcoin node.

An output holds share units, which its script spends. The payout right of a
share sits on one output at a time and decides whom a found block pays for
that share (`docs/atomic-swap/bch-share-trading.md`, "Payout rights").

**Query parameters (either `address` or `outpoint`):**

| Parameter  | Type     | Default   | Description                                 |
|------------|----------|-----------|---------------------------------------------|
| `address`  | `string` | --        | Who holds the rights: a share address, or the P2PKH CashAddr of the same key |
| `outpoint` | `string` | --        | One output, as `<txid>:<vout>`              |
| `to`       | `number` | chain tip | With `address`: list shares up to this height (inclusive) |
| `limit`    | `number` | 100       | With `address`: the most shares listed (1-100) |

An address is looked up by the payout rights it holds, on every share that a
found block can still pay. An output without a right, such as the change of a
sale, is found by its outpoint alone, since the node keeps no list of outputs
by script.

Whoever runs the node can tell which addresses are asked for together. A
wallet that keeps its addresses apart asks its own node.

For the next page, ask again with `to` one below the last `share_height`. The
pages fit together while `chain_tip_blockhash` stays the same.

**Response fields:**

| Field                 | Type     | Description                                 |
|-----------------------|----------|---------------------------------------------|
| `fork`                | `object` | Which share chain this is: the fields of [`/chain_info`](#get-chain_info) up to `protocol_string` |
| `chain_tip_blockhash` | `string` | The confirmed tip the rights are read at    |
| `chain_tip_height`    | `number` | Its height                                  |
| `total`               | `number` | The rights the address holds, on every page together; 1 for an outpoint |
| `outputs`             | `array`  | The outputs those rights sit on, newest share first |

Each output:

| Field                    | Type           | Description                               |
|--------------------------|----------------|-------------------------------------------|
| `outpoint`               | `string`       | `<txid>:<vout>`                           |
| `height`                 | `number`       | Height of the confirmed share that carries it |
| `units`                  | `number`       | The share units in it; a share mines 100,000,000 |
| `script_pubkey`          | `string`       | The script that spends it (hex)           |
| `coinbase_root_height`   | `number\|null` | Height of the oldest share the units were mined in; `null` when the node does not know it |
| `first_spendable_height` | `number\|null` | The first share that may spend it, for an output a miner was paid with; `null` for any other |
| `last_spendable_height`  | `number\|null` | The last share that may spend it before it expires. A sale does not extend it. `null` without a known root: no share may spend it |
| `spent`                  | `boolean`      | Whether a confirmed share has spent it    |
| `spendable`              | `boolean`      | Whether the next share could carry a transaction that spends it |
| `htlc_locked`            | `boolean`      | Whether it is locked in a sale: its script is P2SH32, which on the share chain only the trading contract can spend |
| `payout_right`           | `object\|null` | The payout right on it                    |

The payout right:

| Field             | Type      | Description                                     |
|-------------------|-----------|-------------------------------------------------|
| `share_hash`      | `string`  | The share whose payout it is                    |
| `share_height`    | `number`  | Height of that share                            |
| `owner`           | `string`  | Share address of the miner of that share        |
| `holder`          | `string`  | Share address of who holds the right now        |
| `payout_address`  | `string`  | The address a found block pays for the share    |
| `share_work`      | `string`  | The share's own work as the payout window weighs it: its exact work, or its parent's weak work when it was mined at the minimum difficulty (decimal) |
| `paid_by_window`  | `boolean` | Whether a block found by the next share would pay for it. False while the share is immature, once the window has moved past it, and when its Bitcoin Cash block [is not on the chain](../docs/sharechain/current-chain.md) |

`share_work` is not yet what the holder is credited with. The payout takes the
share's own donation and fee off it, also after a sale, and adds a part of the
work of the uncles and weak shares it carries. [`/miner`](#get-miner) with the
`payout_address` lists the result as `weight`, and `share_work` as
`difficulty`. The two are in different units: a share with nothing taken off or
added has a `weight` of 10 times its `share_work`, times `window.weight_scale`.

`paid_by_window` takes the next block to build on the same Bitcoin Cash block
as the tip share's. A new Bitcoin Cash block can change it before the next
share does.

A right can sit on a spent output: the transaction that spent it had no output
to move the right to. Its holder is still paid.

Uncles and weak shares are paid too, but have no output on the share chain, so
they are not listed. [`/miner`](#get-miner) counts them.

The three heights have the names the Electrum server gives them. What a share
is worth is not in the answer: it depends on the blocks the pool will find.

**Errors:**

- `400` -- neither `address` nor `outpoint`, or both; one that is malformed or
  for another network; `limit` out of range.
- `404` -- no confirmed share on this node has the outpoint, or the node has
  no payout rights. A node prunes shares long after their outputs expired, and
  during its first sync it does not have all of them yet.
- `503` -- as for `/miner`, or the share chain changed while it was read or is
  still loading. Ask again.

### GET /hashrate

The node's hashrate history as JSON: the same once-a-minute samples (kept
for 30 days, and persisted in the store across restarts) the
server-rendered `/dashboard` draws. Values are hashes per second, `null`
where unknown at that time.

| Parameter | Default | Range | Meaning |
|---|---|---|---|
| `window` | 3600 | 60..=2592000 | Seconds of history, ending at the newest sample |

- `pool_hashrate`: share chain work of the newest confirmed shares over
  their time span; the same on every node.
- `local_hashrate`: this node's accepted submissions in the trailing ten
  minutes over that window's span (p2poolv1's local hash rate); `null`
  before the first share since the node started. The difference from
  `pool_hashrate` is the other nodes' work plus shares older than the
  ten-minute window.
- `network_hashrate`: template difficulty × 2^32 / `block_interval_secs`.
- `block_interval_secs`: seconds between Bitcoin Cash blocks now, 600 or 60
  after a network's switch to one-minute blocks.

The top-level values are the newest sample (read live before the first one).

```json
{"window_secs":3600,"sample_interval_secs":60,"pool_hashrate":7.7e9,"local_hashrate":7.5e9,
 "network_hashrate":5.8e14,
 "history":[{"time":1792672402,"pool_hashrate":7.6e9,"local_hashrate":null,"network_hashrate":5.8e14}]}
```

### GET /kpi

The overview's KPI tiles as fixed-size scalars, so the WASM dashboard can
poll one small response instead of the hashrate history, miner list,
chain info and found-block summary. Values use the same fallbacks the
overview uses. Public like `/hashrate`.

- `hashrate.pool_hashrate`: current pool rate, else the newest sample
  that has one.
- `hashrate.local_hashrate`: `{value, sample_time, window_secs}`. `value`
  is the newest sample's local rate, or the live ten-minute window read
  before the first sample. `sample_time` is that sample's unix time, or
  `null` for the live pre-sample read; the browser drops the value once
  the page clock is more than `window_secs` past it.
- `hashrate.network_hashrate`: current network rate, else the newest
  sample that has one.
- `hashrate.share_difficulty`: current pool share difficulty, `null`
  until the first notify is built.
- `hashrate.work_since_last_block`: confirmed share work since the last
  accepted block find.
- `hashrate.network_difficulty`: the live tracker difficulty, else
  `network_difficulty_from_hashrate`; used for the block effort.
- `hashrate.network_difficulty_from_hashrate`: the difficulty implied by
  the displayed network rate and block interval; used for the network
  card.
- `hashrate.block_interval_secs`: seconds between Bitcoin Cash blocks now,
  as `/hashrate` reports it; the Blocks chart's distribution scales its
  window with it.
- `miners`: `miners_online`, `workers_online`,
  `accepted_shares_total` and `rejected_shares_total`.
- `chain.tip_height`: confirmed share-chain tip height.
- `blocks`: `total` accepted found blocks and `last_bitcoin_time`, the
  newest one's header time (`null` when none).

```json
{"hashrate":{"pool_hashrate":7.7e9,
  "local_hashrate":{"value":7.5e9,"sample_time":1792672402,"window_secs":600},
  "network_hashrate":5.8e14,"share_difficulty":5000.0,
  "work_since_last_block":4000.0,"network_difficulty":8.1e7,
  "network_difficulty_from_hashrate":8.1e7,"block_interval_secs":600.0},
 "miners":{"miners_online":2,"workers_online":3,
  "accepted_shares_total":312,"rejected_shares_total":4},
 "chain":{"tip_height":1249},
 "blocks":{"total":3,"last_bitcoin_time":1792675942}}
```

### GET /found_blocks

Bitcoin blocks found by the pool, newest first. `/metrics` exposes the
newest 100 of them as `found_block_time_seconds`.

| Parameter | Default | Range | Meaning |
|---|---|---|---|
| `num` | 100 | 1..=100 | Number of most recent found blocks |

[/found_blocks/summary](#get-found_blockssummary) counts them all and pages
through the older ones.

```json
[{"bitcoin_height":289001,"bitcoin_blockhash":"0000...","share_blockhash":"47fb...",
  "bitcoin_time":1792675942,"miner_bitcoin_address":"bchtest:qr...",
  "coinbase_tag":"P2Poolv2 | Operator | BCHN 29.2.1 | ab3x"}]
```

`coinbase_tag` is the coinbase tag of the share that carried the block,
read from the share body in the node's store; it is `null` when that
body has been pruned. Another program can put any bytes into a tag: each one
that is no printable ASCII reads as `?`. The WASM dashboard reads it from
`/found_blocks/summary` and `/found_block`, so opening a block page or
the Blocks chart's donut never fires a `/share?hash=` lookup per block.

Only blocks in the node's best chain are listed. A block a Bitcoin Cash
reorganisation took out of it moves to `/orphaned_blocks`.

### GET /found_blocks/summary

One page of accepted found blocks, newest first, with effort averages and
optional chart and tag aggregates over a recent window. The row shape and
`coinbase_tag` are the same as `/found_blocks`.

| Parameter | Default | Range | Meaning |
|---|---|---|---|
| `num` | 5 | 1..=100 | Rows in this page |
| `offset` | 0 | any | Newest rows to skip |
| `window` | none | 1..=31536000 seconds | Seconds before now for `window` |

Invalid values answer `400`. `total` is the number of accepted found blocks
in all, not just the page. `effort_averages` holds `newest_10`,
`newest_50`, `newest_100` and `all`: the mean of each find's work over its
network difficulty, skipping finds without a positive difficulty, or `null`
when no find in that slice qualifies. The node works them out again when the
finds change. While one request does that, the others get the averages from
before, or `null` when there are none yet.

`window` is present only when the request named one. Its `seconds` echoes
the query, `chart_blocks` lists `{bitcoin_height, bitcoin_time}` for accepted
blocks within `now - seconds <= bitcoin_time <= now` (future-dated blocks
excluded), and `tag_counts` counts exact coinbase tags in the same window,
newest find first, with `tag: null` for finds whose share carries no tag.

```json
{"total":3716,
 "blocks":[{"bitcoin_height":289001,"bitcoin_blockhash":"0000...","share_blockhash":"47fb...",
   "bitcoin_time":1792675942,"miner_bitcoin_address":"bchtest:qr...","effort":null,
   "coinbase_tag":"P2Poolv2 | Operator | BCHN 29.2.1 | ab3x"}],
 "effort_averages":{"newest_10":1.25,"newest_50":0.98,"newest_100":0.91,"all":0.93},
 "window":{"seconds":3600,
   "chart_blocks":[{"bitcoin_height":289001,"bitcoin_time":1792675942}],
   "tag_counts":[{"tag":"P2Poolv2 | Operator | BCHN 29.2.1 | ab3x","count":1},
     {"tag":null,"count":2}]}}
```

### GET /found_block

One accepted found block by its Bitcoin block hash, in the same row shape as
`/found_blocks`. `hash` is required and must be a 64-hex-character Bitcoin
block hash; a missing or malformed value answers `400`, and a hash that is
not an accepted found block answers `404`. A block reorganised out of the
best chain is not returned.

### GET /found_block_shares

Which of the comma-separated `hashes` (share block hashes) carry a Bitcoin
Cash block the node accepted and BCHN still has in its best chain. The answer
is a JSON array of the matching share hashes in input order. Missing,
candidate, orphaned and unknown shares are left out.

| Parameter | Default | Range | Meaning |
|---|---|---|---|
| `hashes` | none | at most 100 hashes | Comma-separated share block hashes |

A missing or blank `hashes` answers `[]`. An empty segment, a malformed hash,
more than 100 hashes or an oversized query answers `400`.

### GET /orphaned_blocks

Blocks found by the pool that the node accepted and a Bitcoin Cash
reorganisation later took out of its best chain, newest first, in the same
form as `/found_blocks`. `/metrics` exposes the newest 100 of them as
`orphaned_block_time_seconds`. The node checks each accepted block again
whenever its best block changes, until it has finalized the block's height;
a block it reorganises back to returns to `/found_blocks`.

### GET /payout_trees

Bitcoin Cash only: the payout trees this node keeps for found blocks whose
coinbase pays some payees through a tree
(`docs/architecture/bch-hybrid-payouts.md`), newest block first. Each entry
has `coinbase_txid`, `root_vout`, `bitcoin_blockhash`, `bitcoin_height`,
`share_blockhash`, `value` (satoshis the tree holds), `payee_count` and
`executed` (this node has seen every node transaction settle and stopped
broadcasting).

### GET /payout_tree

One tree in full, by `coinbase_txid`: the summary fields above,
`execution_fee_rate` (1 sat/byte, the rate every node executes at),
`payees` (`address`, or the script in hex when it has none; `script_hex`;
`amount` before the payee's share of the fee) and `variants`: for each fee
rate the root accepts (1, 2 and 3 sat/byte), the `total_fee` and the node
`transactions` (`txid` and raw `hex`, root first, each before its children).
After the coinbase has 100 confirmations, anyone can broadcast them with
`sendrawtransaction`; save a copy to pay out without P2Pool.

```sh
curl -u user:password 'http://127.0.0.1:46884/payout_tree?coinbase_txid=4f1c...'
```

### POST /share_transaction

Bitcoin Cash: hand a signed share transaction to this node, such as a
`p2poolv2_cli bch-trade` lock, claim or refund. The node checks it against
the confirmed share chain under every share-chain rule, adds it to its share
transaction pool, relays it to its peers and mines it in the shares it
builds (`docs/atomic-swap/bch-share-trading.md`, "Share transactions on the
network"). Always behind the login, also on a node whose share chain pages
are public. `p2poolv2_cli transactions submit` calls it.

**Request:** `{"hex": "<consensus-serialized transaction>"}`, at most 50 KiB
of transaction.

**Response:** `{"txid": "...", "status": "accepted"}`, or `"already_in_pool"`
when the node had it. A transaction that breaks a rule gets 400 with the
rule in `error`; a Bitcoin node, which keeps no pool, answers 503.

### POST /out_of_band

Bitcoin Cash: hand this node a transaction, or a package of them, that
consensus allows but default relay refuses. The node's out-of-band service
checks it, prices it and mines it in the node's templates for its own fee
(`docs/out-of-band/`). Always behind the login, also on a node whose share
chain pages are public: sending signs a ticket line in the miner's wallet, so
the node holds no miner key.

**Request:**

| Field          | Type       | Description                                         |
|----------------|------------|-----------------------------------------------------|
| `transactions` | `[string]` | Signed transactions, consensus serialized, in hex, parent first: one, or a package of up to 25 |
| `announce`     | `string`   | `"fast"`: announce at once with a ticket the miner's wallet signed (needs `signature` and `expiry`). `"private"`: have another miner check it and announce it with their relayer key, against a request the miner's wallet signed (needs `signature` and `expiry`). `"paid"`: have the miner announce it whom it pays in one of its outputs |
| `signature`    | `string`   | With `fast` or `private`: the base64 wallet signature of the ticket line. The line names the network, the transaction id, the quoted fee and size, and `expiry`; sign the line for the quoted fee and size, as `/out_of_band/quote` returns them |
| `expiry`       | `u32`      | With `fast` or `private`: the last height on the signed line |
| `note`         | `string`   | Tell the pool with an externally signed claim, in hex, as `p2poolv2_cli out-of-band sign-note` prints it, or have another miner do it against this request, as `sign-note --private` prints it |
| `envelope`     | `bool`     | It came in an envelope: a commit in the newest block names it |

Give at most one of `announce`, `note` and `envelope`; `signature` and
`expiry` go only with `fast` or `private`. With none of them the transaction
stays on this node.

**Response:** `id` (the txid, or the package's hash), `txids`, `size`, `fee`,
`bar` (the least it had to pay for this node to take it), `pool_bar` (the least
the pool takes it for), `check_ms` and `placed`: `"held"`,
`"waiting"` while the store is full of transactions that pay as much per byte
or more, or `"with_relayer"` when another miner is to announce it and this node
does not hold it. `not_announced`, when present, says why the pool was not told of a
transaction the node took. A refused transaction gets 400 with the reason in
`error`. 503 means no verdict yet: the node keeps the transaction and checks
it again with the next template, unless `error` says to send it again. A node
without the service answers 503 too.

### POST /out_of_band/quote

Runs the checks of `POST /out_of_band` and holds nothing. Behind the login,
like the submission.

**Request:** `{"transactions": ["<hex>", ...]}`, as above.

**Response:** `id`, `txids`, `size`, `fee`, `check_ms`, `bar` (the least the
pool takes it for, handed in here or announced by a note), `envelope_bar` (the
same when it comes in an envelope) and `envelope_burn` (the least the
envelope's commit burns). A transaction no miner can take gets 400 with the
reason, whatever it pays; one that pays too little gets its figures. Each bar
is this node's, or that of a node with the default settings when that is
higher. It moves with the check time and the block reward, so pay a little
more.

### GET /out_of_band

What the service holds: `held`, `held_bytes`, `held_fees`, `largest_fee`,
`in_work` (in the jobs miners have now), `waiting`, `waiting_bytes` and
`largest_waiting_fee` (those that wait for room), `unchecked` and
`unchecked_bytes` (no verdict yet). Behind the login, like the submission.

Under `notes`, what the node trades with the pool:

| Field | Description |
|---|---|
| `peers` | Connected pool nodes that take these messages |
| `queued`, `under_way`, `live` | Transactions noted by others that wait, are being fetched or checked, and are offered to the pool |
| `next_height` | The height of the next block |
| `work_counted` | Whether the node has counted the shares of the last week. Until then, for some minutes after it starts, no note counts |
| `relayer_key` | With a dedicated relayer key (`relayer_key_path`): its `key_hash`, the `worth` of its work in the last week in weak shares, the notes it `lost`, the `allowance_left`, and `paused_seconds` while a false claim pauses it |
| `relayers` | The connected miners who would announce for others now: `key_hash`, `worth`, `swaps` (for free, for a miner), and `price_sats` with the `address` to pay it to |
| `sent_through_relayers` | The transactions other miners are to announce for this node: `id`, `size`, `fee`, `state`, and the key hashes of the miners `told` of it |
| `relaying` | What this node announces for others: `swaps`, `price_sats`, `address`, the `room` left this week and the `paid_room` of it for those who pay, `under_way`, `lost`, and since the start the paid ones mined (`paid_mined`) and what they paid (`income_sats`) |

Under `pool`, what `GET /out_of_band/mined` answers. The node reads that from
its store at most twice a minute.

### GET /out_of_band/mined

What the pool's blocks earned with these transactions, as far as this node saw:
`payloads` (how many), `fees` (in all, in satoshis) and `latest`, the newest 20
with their `id`, `fee`, `size`, `taken_at` (the height of the next block when
this node took it), `mined_at`, `block`, and `pool_blocks`: how many of the
pool's blocks could have mined it, up to the one that did. A block that a
reorganisation takes off the chain no longer counts. It is a share chain route,
open to anyone on a public node. 503 on a node without the service.

### GET /peers

Returns the list of currently connected peers.

**Response:** JSON array of objects with `peer_id`, `ip`, `address` (the
connection's multiaddr), `direction`, `connected_secs`, `version` (what the
peer calls itself, one word of at most 64 characters) and `latency_ms`.

**Authentication:** When auth is configured, this needs the API login
unless `public_dashboard` is set. On a public node, a request without the
login gets each peer with `ip` null and `address` empty, and so does every
request when no login is configured; the dashboard's peer tables follow the
same rule.

### GET /pplns_shares

Returns PPLNS (Pay Per Last N Shares) accounting data with optional
time filtering.

**Query parameters:**

| Parameter    | Type     | Default       | Description                                  |
|--------------|----------|---------------|----------------------------------------------|
| `limit`      | `number` | 100           | Max shares to return (1-1000)                |
| `start_time` | `string` | epoch (0)     | RFC 3339 timestamp for range start           |
| `end_time`   | `string` | current time  | RFC 3339 timestamp for range end             |

A time before 1970 is refused with HTTP 400.

### WebSocket /ws

Real-time push notifications for share chain events, new shares, and
peer connectivity changes. Clients subscribe to topics and receive
JSON messages as events occur.

**Authentication:** When auth is configured, pass credentials as a
query parameter: `ws://host:port/ws?token=<base64(user:password)>`.
A public node (`public_dashboard`) accepts the connection with no token;
any other node without a token, or a bad token on any node, returns
HTTP 401.

**Subscription protocol:**

Clients send JSON messages to subscribe or unsubscribe from topics:

```json
{"action": "subscribe", "topic": "shares"}
{"action": "subscribe", "topic": "peers"}
{"action": "unsubscribe", "topic": "shares"}
```

**Available topics:**

| Topic    | Description                                      |
|----------|--------------------------------------------------|
| `shares` | New confirmed shares (includes uncle blockhashes)|
| `peers`  | Peer connection and disconnection events         |

Chain state information is available via the `/chain_info` REST
endpoint. Clients can derive chain tip updates from share events.

**Server-to-client messages:**

Events are delivered as JSON with `topic` and `data` fields:

```json
{"topic": "Share", "data": {"blockhash": "00000...", "prev_blockhash": "00000...", "height": 42, "miner_address": "02aa...", "timestamp": 1700000000, "bits": "1d00ffff", "uncles": [<json uncle info>]}}
{"topic": "Peer", "data": {"peer_id": "12D3KooW...", "status": "Connected"}}
```

Note: Share events in the WebSocket stream carry uncle blockhashes
(strings), not full uncle objects. Use previously received Uncle
events to look up full details for each blockhash. The REST
`/shares` and `/candidates` endpoints return full uncle objects.

**Example with websocat (no auth):**

```sh
# Connect and subscribe to shares
websocat ws://127.0.0.1:46884/ws
> {"action": "subscribe", "topic": "shares"}
< {"topic":"Share","data":{"blockhash":"00000...","height":42,...}}
```

**Example with websocat (with auth):**

```sh
# Encode credentials as base64
TOKEN=$(echo -n "admin:mypassword" | base64)

# Connect with token
websocat "ws://127.0.0.1:46884/ws?token=${TOKEN}"
> {"action": "subscribe", "topic": "peers"}
< {"topic":"Peer","data":{"peer_id":"12D3KooW...","status":"Connected"}}
```

**Example subscribing to multiple topics:**

```sh
websocat ws://127.0.0.1:46884/ws
> {"action": "subscribe", "topic": "shares"}
> {"action": "subscribe", "topic": "peers"}
```

## Error responses

All endpoints return errors as JSON with an `error` field:

```json
{"error": "description of the problem"}
```

HTTP status codes used:

- `400` -- Bad request (invalid parameters)
- `404` -- Resource not found
- `401` -- Unauthorized (missing or invalid credentials); the Basic
  challenge follows only the conditions in
  [Authentication](#authentication)
- `403` -- One of the node's own routes, on a public node with no login
  configured ([Authentication](#authentication))
- `500` -- Internal server error; the node's log has the reason
- `503` -- Not ready yet (for example the PPLNS window is still loading), or
  busy: the node answers at most four requests that read its store at a
  time, and this one waited two seconds for its turn. `Retry-After` gives
  the seconds to wait before asking again

## CLI access

The `p2poolv2_cli` crate provides convenience command-line access to
these API endpoints. It reads the same config file as the node to
determine the API address and credentials.

Available CLI commands:

| Command         | API Endpoint      | Description                                     |
|-----------------|-------------------|-------------------------------------------------|
| `info`          | `/chain_info`     | Display chain state information                 |
| `shares`        | `/share_headers`  | Dump share headers (optionally with transactions)|
| `candidates`    | `/candidates`     | List candidate shares in a height range         |
| `share`         | `/share`          | Look up a share by hash or height               |
| `pplns-shares`  | `/pplns_shares`   | Get PPLNS accounting shares                     |
| `peers-info`    | `/peers`          | Show connected peers                            |
| `gen-auth`      | (local)           | Generate API auth credentials                   |

Example usage:

```sh
p2poolv2_cli --config config.toml info
p2poolv2_cli --config config.toml shares --num 20
p2poolv2_cli --config config.toml shares --num 5 --share-block-transactions
p2poolv2_cli --config config.toml share --height 42
```
