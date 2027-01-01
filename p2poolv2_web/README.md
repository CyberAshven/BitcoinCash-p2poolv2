# p2poolv2_web

An interactive dashboard for a P2Poolv2 node, written in Rust with
[Leptos](https://leptos.dev) (client-side rendering) and compiled to
WebAssembly. There is no hand-written JavaScript; the only JavaScript is the
loader `wasm-bindgen` generates.

It looks and reads like the dashboard the node renders itself
(`/dashboard`): the same header, menu bar, search box, trail and footer, the
same KPI cards, panels, tables, pager and miners grid, and the same pages:
Dashboard, Blocks, Miners and Help, with block, miner, share and payouts
pages behind them. On top of that it takes new shares live from `/ws`, polls
the overview's panels on a 30-second timer, its visible chart tab on a
60-second timer, and its hashrate chart zooms (scroll, drag to select,
double-click to reset) and shows the values under the cursor. A
Settings page holds the API URL and login. Pages are addressed by the URL
fragment (`#/miners`, `#/miner?address=...`), so every page is a link that
works on any static server and never collides with the node's API paths.

The shares page carries a **live** switch in its card heading, stored as
`p2pool.live` (off on a first visit): on, page 1 leads with the shares the
`/ws` feed confirmed above the fetched window and the page re-fetches on the
30-second timer; off, the page loads once, as before the switch existed. The
switch is a `role="switch"` button whose styles live in `pages.css`, beside
`.head-switch`.

The overview carries a **Payouts** card between Shares and Peers saying
what each payee in the current PPLNS window would earn **if the block
being mined is found**. It previews the five biggest payees by expected
payout and links to the full Payouts page (`#/payouts`), which lists every
payee the window credits, 25 to a page with the usual pager. The table is
`Payee | Share | Level | Expected payout (BCH) | Expected / month (BCH)`:
the payee links to its miner page, Share is its fraction of the window's
weight, Level is the Bitcoin Cash payout level `k` with its `546 * 2^k`
satoshis (a dash on Bitcoin, where there are no levels), and the expected
payout is the payee's fraction of the current template's coinbase value.
The footer states the payee count, the window's share count and the
template's coinbase total. The table values are post-cut: on Bitcoin Cash
each share's own donation and fee are already taken off its weight, and
donation and fee recipients are listed as payees.

Both read the node's public `GET /payouts?page=N` endpoint. A node without
a share chain PPLNS window (or without a share chain tip to anchor it)
answers 404, and a node whose window has not loaded yet answers 503; both
render the panel's empty state with the node's message instead of failing
the page. Without a block template the rows still show their share and
level, the expected payout and monthly columns show a dash, and a note
says no block template is available yet. A node whose binary predates the
endpoint degrades to the same empty state.

## One stylesheet source

The app has no stylesheet of its own. `index.html` has trunk bundle the
node's own assets from `p2poolv2_api/src/api/dashboard/assets/`:
`pico.min.css`, CashDragon0's `dashboard.css` and `pages.css`, in the order
the node serves them; the Ubuntu fonts next to them, where `dashboard.css`'s
`url()`s find them; and the Bitcoin Cash logos. The views use the markup and
class names of `p2poolv2_api/src/api/dashboard/pages.rs`, and `src/format.rs`
formats numbers, times and hashes exactly as the pages do. The Blocks chart
comes from `p2poolv2_chart`, which counts the blocks and lays out the ring for
both dashboards; `src/donut.rs` only writes its markup. Anything the app
needs that the pages do not, such as the chart's zoom selection, goes into
`pages.css`, never into a file here.

`p2poolv2_api/src/api/dashboard/style_guard.rs` fails the workspace tests
when the two could drift apart: a `.css` file anywhere else in the
repository, a class either dashboard uses with no selector in the three
stylesheets, a computed class or inline style in these views, an
`index.html` link outside the assets directory, a stylesheet `url()` the
bundle cannot resolve, or formatting that differs from the pages'.

## Data

Everything comes from the node's JSON API. Numbers are computed in the node,
not the browser:

| Endpoint | Used for |
|---|---|
| `/network` | the chain badge, footer and tab title |
| `/kpi` | the overview's KPI tiles: hashrate, miner counts, chain tip, block totals and the block interval |
| `/hashrate?window=` | the hashrate chart, from the node's once-a-minute history (the same one `/dashboard` draws), polled on the 60-second chart timer only while the Hashrate tab is shown |
| `/sharechain?window=` | the sharechain chart, polled on the 60-second chart timer only while the Sharechain tab is shown |
| `/chain_info` | share chain height on the Shares page |
| `/shares?num=`, `/ws` (topic `shares`) | the first page of recent shares, then live updates |
| `/shares?to=&num=` | older pages of shares, and the newest 500 shares a miner's hashrate is estimated from |
| `/found_blocks/summary?num=&offset=&window=` | overview and Blocks pages: one page of found blocks, effort averages, chart window points and the window's coinbase tag counts, which the Blocks chart's donut draws. The overview polls its panel without `window` every 30 seconds and the window's data separately on the 60-second chart timer, while the visible tab needs it |
| `/found_block?hash=` | block pages, with the coinbase tag their tag line shows, and search |
| `/found_block_shares?hashes=` | the block badge on shares, in batches of at most 100 share hashes |
| `/out_of_band/mined` | the overview's "Extra fees" panel, shown while the node runs the out-of-band service; its link opens the node's own page "Get a transaction mined" |
| `/miners?page=`, `/miners?address=` | the miners on this node with their workers, and the Miners page's online counts |
| `/miner?address=` | a miner's window shares and payout fraction |
| `/payouts?page=` | the overview's Payouts preview card and the Payouts page: every payee in the current PPLNS window with its share, payout level and expected payout |
| `/share?hash=` | share pages, search |

Memory stays bounded: the live share list keeps one page (25 shares), and
the chart keeps at most a day of samples (1,440) and draws at most 240
points per line, as the node's chart does.

## Build

```bash
rustup target add wasm32-unknown-unknown
cargo install trunk --locked
cd p2poolv2_web
trunk build --release
```

The assets land in `p2poolv2_web/dist`, built to be served from `/`.

## Serve from the node

Point the node's `web_root` at the built directory and restart it:

```toml
[api]
web_root = "/path/to/p2poolv2_web/dist"
```

The app is then at `http://<api hostname>:<api port>/`; the node serves the
folder for every path its API does not use. With `public_dashboard = true`
the app and the share chain routes it reads open without a login. Otherwise
the API calls need the credentials from `auth_user` and `auth_token`. Enter
them under **Settings**; the API URL is remembered in local storage, the
login only for the browser tab. The app sends a saved login only to the API
URL it was saved with.

## Serve it elsewhere

Any static file server works. Build for its path, for example
`trunk build --release --public-url /p2pool/`, and set the node's API URL in
Settings or with `?api=https://node.example:46884` in the page URL. An address
from the page URL opens without a login unless this tab saved one for it. The
node must then allow the page's origin: set `cors_allowed = true` under `[api]`.

## Develop

`trunk serve --config Trunk.dev.toml` serves on http://127.0.0.1:8080/ and
proxies the API paths to a node on `127.0.0.1:46884`, so no CORS setup is
needed. Unit tests for the formatting, routing, chart geometry and API
parsing run natively with `cargo nextest run -p p2poolv2_web`.
