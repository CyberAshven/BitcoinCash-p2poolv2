# P2Pool v2 CLI

Command-line utility for querying a P2Pool v2 node or its database
directly.

## Modes

### API mode (requires a running node)

Query the node's HTTP API. Requires a config file with the API section
(`hostname`, `port`, and optional auth credentials).

```sh
p2poolv2_cli --config /path/to/config.toml <command>
```

You can also use an environment variable to provide the config:

```sh
P2POOL_CONFIG=/path/to/config.toml p2poolv2_cli <command>
```

### Direct database mode (offline)

Query the RocksDB database directly without a running node. Pass
`--db-path` pointing to the store directory:

```sh
p2poolv2_cli --db-path /path/to/store.db <command>
```

All commands except `peers` work in this mode.

## Commands

### info

Display chain state (tip height, total work, candidate info, share count).

```sh
p2poolv2_cli info
```

### shares

Display confirmed shares and their uncles for a height range.

```sh
p2poolv2_cli shares                 # last 10 shares up to chain tip
p2poolv2_cli shares --num 20        # last 20 shares
p2poolv2_cli shares --to 500 --num 5  # 5 shares ending at height 500
p2poolv2_cli shares --num 5 --share-block-transactions  # include transactions (API mode)
```

Use `--dot` with `--db-path` to output shares as a Graphviz DOT DAG:

```sh
p2poolv2_cli --db-path /path/to/store.db shares --num 20 --dot
```

### candidates

Display candidate shares and their uncles for a height range.

```sh
p2poolv2_cli candidates             # last 10 candidates
p2poolv2_cli candidates --num 20    # last 20 candidates
p2poolv2_cli candidates --to 500 --num 5
```

Use `--dot` with `--db-path` to output candidates as a Graphviz DOT DAG:

```sh
p2poolv2_cli --db-path /path/to/store.db candidates --num 20 --dot
```

### share

Look up a single share by blockhash or height.

```sh
p2poolv2_cli share --hash <blockhash>
p2poolv2_cli share --height 42
p2poolv2_cli share --height 42 --full   # include transaction list
```

### pplns-shares

Query PPLNS shares with optional time filtering.

```sh
p2poolv2_cli pplns-shares --limit 50
p2poolv2_cli pplns-shares --limit 100 --start-time 1700000000 --end-time 1700100000
```

### peers

Peer management commands. Requires a running node (`--config`).

```sh
p2poolv2_cli peers info              # list connected peers
p2poolv2_cli peers blocked           # list blocked IPs
p2poolv2_cli peers block 1.2.3.4     # block an IP address
p2poolv2_cli peers unblock 1.2.3.4   # unblock an IP address
```

### db

Database maintenance commands. Requires `--db-path` and the node must
be stopped (RocksDB does not support concurrent access).

```sh
p2poolv2_cli --db-path /path/to/store.db db cleanup-dense-heights
p2poolv2_cli --db-path /path/to/store.db db version
```

#### cleanup-dense-heights

Walk the height index and invalidate excess HeaderValid blocks at
heights with more than 20 blocks. Retains Confirmed, Candidate, and
BlockValid blocks, plus HeaderValid blocks that are referenced as
uncles by other blocks.

#### version

Print the store format version the store records and the one this
binary writes. The store is opened read-only, as it is on disk, and an
older or newer format is reported, not refused: a node refuses to start
on a store whose format differs from the one it writes.

```text
Store format version: 12
Binary store format version: 12
```

### bch-share-address

Print a Bitcoin Cash share-chain address from a P2PKH CashAddr. This
command needs no running node, config file or private key.

Choose a fresh P2PKH receiving address in a wallet whose key you control.
Replace the example address below with that address:

```sh
p2poolv2_cli bch-share-address --network mainnet bitcoincash:qr6m7j9njldwwzlg9v7v53unlr4jkmx6eylep8ekg2
```

The command also reads a CashAddr from stdin when no address argument is
given. Networks are `mainnet` (or `main`), `chipnet`, `scalenet` and
`regtest`. The input must include its network prefix. The result uses
`p2pool:`, `tp2pool:`, `sp2pool:` or `rp2pool:`, respectively. It keeps
the same P2PKH key hash and recomputes the checksum.

Use the result as `[stratum] miner_address`, or add it to a miner's user
identity as `,p2p=<share-address>`. This address owns share-chain outputs,
so its key must be able to sign share spends. Select it separately from the
BCH payout address used in the Stratum username.

BCH payouts accept P2PKH, P2SH20 and P2SH32 CashAddr, including their
token-aware forms. Share ownership accepts only P2PKH; `bch-share-address` rejects
P2SH input. The `address` command encodes Taproot keys for the retained
Bitcoin mode. Use `bch-share-address` for BCH.

See [the command implementation](src/commands/bch_share_address.rs) and
[BCH share trading](../docs/atomic-swap/bch-share-trading.md).

### bch-trade

Trade Bitcoin Cash shares for BCH. Builds the contracts and signs the
lock, claim and refund transactions on either chain offline; does not
require a running node or config file, and never broadcasts. The protocol,
timeouts and failure cases are in `docs/atomic-swap/bch-share-trading.md`.

Every command takes `--chain share` or `--chain bch` and `--network
mainnet|chipnet|regtest`. Share-chain addresses are share addresses
(`p2pool:`, `tp2pool:`, `rp2pool:`, from `bch-share-address`) and Bitcoin
Cash addresses P2PKH CashAddr, so an address meant for one chain is refused
on the other.

```sh
# Seller: hash the secret (pick it with e.g. `openssl rand -hex 32`).
p2poolv2_cli bch-trade secret-hash --secret-file secret.hex

# Both: build each contract from the agreed terms and compare.
p2poolv2_cli bch-trade contract --chain share --network chipnet   --secret-hash <hash> --claim-address tp2pool:q<buyer>   --refund-address tp2pool:q<seller> --refund-height <share height>
p2poolv2_cli bch-trade contract --chain bch --network chipnet   --secret-hash <hash> --claim-address bchtest:q<seller>   --refund-address bchtest:q<buyer> --refund-height <bch height>
p2poolv2_cli bch-trade inspect --chain bch --network chipnet --redeem-script <hex>

# Lock coins into a contract (the seller on the share chain, the buyer on
# Bitcoin Cash, who can also pay the printed P2SH32 address from a wallet).
p2poolv2_cli bch-trade lock --chain share --network chipnet   --redeem-script <hex> --coin <txid>:<vout>:<units> --amount <units>   --change-address tp2pool:q<seller> --wif-file seller.wif

# Claim with the secret, read it from a counterparty's claim, or refund.
p2poolv2_cli bch-trade claim --chain bch --network chipnet --redeem-script <hex>   --coin <txid>:0:<sats> --to bchtest:q<seller> --wif-file seller.wif --secret-file secret.hex
p2poolv2_cli bch-trade extract-secret --redeem-script <hex> --transaction <claim hex>
p2poolv2_cli bch-trade refund --chain share --network chipnet --redeem-script <hex>   --coin <txid>:0:<units> --to tp2pool:q<seller> --wif-file seller.wif
```

Keys are WIF exports from the owner's wallet, read from `--wif-file` or a
hidden prompt and never taken on the command line; the secret is read the
same way. A mainnet key is refused on chipnet or regtest and the other way
round. Fees default to 1 satoshi per byte on Bitcoin Cash and 0 on the
share chain (`--fee-rate`). Outputs below BCHN's dust threshold (546 for
P2PKH, 576 for a contract) are refused. `transactions submit` hands a
share-chain transaction to a node, which relays and mines it.

`bch-trade line` does the share chain's part without the key: the owner's
wallet signs a line of text with "Sign message"
(`docs/sharechain/signed-lines.md`). The share chain accepts such a transaction
from share version 4 on, which its miners vote in by upgrading their nodes. The
line names each share by its height, so `--coin` takes that too: `outpoint`,
`units` and `coinbase_root_height` of `GET /share_utxos`, with colons between
them. To give shares away the command is not needed: the dashboard of a node has
the page "Give shares away" for that (`/dashboard/give`).

```sh
# Prints the line and the address to sign it with.
p2poolv2_cli bch-trade line give --network chipnet \
  --coin <txid>:<vout>:<units>:<height> \
  --from tp2pool:q<owner> --to tp2pool:q<new owner>

# The same with the wallet's signature: prints the transaction.
p2poolv2_cli bch-trade line give --network chipnet \
  --coin <txid>:<vout>:<units>:<height> \
  --from tp2pool:q<owner> --to tp2pool:q<new owner> --signature <base64>
```

`lock`, `claim` and `take-back` take the contract as `--redeem-script`, and
`claim` the secret as above. `lock` refuses a contract whose way back opens
after a share has expired. `--coin` repeats for more shares, `--fee` burns
share units, and `--genesis` names a share chain other than the network's own.

### out-of-band

Get a transaction that default relay refuses mined by the pool
([out-of-band](../docs/out-of-band/README.md)). None of these commands needs a
running node of your own or a config file. A transaction is given in hex, a
package parent first; without an argument they are read from stdin, one a
line.

| Command | What it does | Sends anything |
|---|---|---|
| `commit` | Prints the output an envelope's commit needs | No |
| `offers` | Lists the pool miners that announce for others, and their prices | Asks pool nodes |
| `send` | Hands a transaction to pool nodes: an envelope, with a note, or for pay | Yes |
| `sign-note` | Signs the note that announces a transaction, or with `--private` the request that another miner does | No |

**An envelope, for anyone.** First make the commit:

```sh
p2poolv2_cli out-of-band commit --expiry 332600 <transaction hex>
```

It prints the payload's `id`, `size` and `expiry`, the `script` of the commit's
first output, and `usual_burn_sats`, what that output burns at the price nodes
ask by default. It refuses what nodes take in no envelope: more than 500 inputs
or 8,000,000 bytes. It does not know how large a block may be: a node also
refuses a transaction that its next block has no room for, which on chipnet is
one of more than about 198,000 bytes. The transaction in the envelope must pay
enough too, twice the usual minimum by default. When a node refuses it, what
the commit burned is gone. This command does not know that minimum. The page
"Get a transaction mined" of a public node shows it, and so does
`POST /out_of_band/quote` on a node of your own (`envelope_bar`). Then prepare
the commit in your wallet: an ordinary transaction whose first output pays
`usual_burn_sats` to the script. Before you send it, start:

```sh
p2poolv2_cli out-of-band send --network chipnet <transaction hex>
```

It finds pool nodes by the pool's DNS seeds, or takes those given with
`--node`, such as `/ip4/203.0.113.5/tcp/6886` (6884 on mainnet). It tells up
to 16 of them the id, again every ten seconds, and hands each the bytes when it
asks for them, which it does once it has the commit's block. It ends when three
nodes have them, or after an hour (`--wait <seconds>`). So send the commit now,
and leave this running: the bytes are late after the block that follows the
commit's, and what the commit burned is gone either way.

Any node it tells can ask for the bytes at once. Nobody can change a signed
transaction. But if somebody else can spend the same coins, as with some
contracts, start it only when your wallet shows the commit in a block.

**A miner who announces it for pay.** No commit, no wait for a block:

```sh
p2poolv2_cli out-of-band offers --network chipnet
p2poolv2_cli out-of-band send --network chipnet --paid 5000 --expiry 332600 \
  --node <a node from the list> <transaction hex>
```

`offers` shows for each node whether it announces `for_miners` and, under
`for_pay`, its price and the address one of your transaction's outputs must pay
it to. Give `--node` the address as it is printed there, with the node's id at
its end: another node behind the same name would not announce it. `--paid` is
the fee your transaction pays the pool. The command ends once
the node announced the transaction, and with an error when none did.

`--proxy <host>:<port>` sends all of it through a SOCKS5 proxy such as Tor, the
names of the seeds included. After the seeds the command goes to nodes that
announce an onion address on Nostr: these need no Tor exit, and most exits
refuse the ports pool nodes listen on (6884, on chipnet 6886). Anyone can
announce a node there. To go to one you know, name it:
`--node /onion3/<56 characters>:6884`.

**A note, where the key is kept.** A miner's own node sends with a wallet
signature and holds no key; a node that announces for other miners uses its own
dedicated `[out_of_band] relayer_key_path` key, a 32-byte file the node makes
itself on first start. `sign-note` is for an owner who keeps a share key
offline. `p2poolv2_cli out-of-band sign-note --private` signs a share-key
request for another miner to announce instead.

```sh
p2poolv2_cli out-of-band sign-note --network chipnet --fee 5000 --expiry 332600 \
  --key-file share.key <transaction hex>
```

It prints the payload's `id`, `size`, `fee` and `expiry`, the
`share_address` of the key, and the `note` in hex. Hand the note with the
transaction to a node's API:

```sh
curl -X POST http://127.0.0.1:46884/out_of_band -H 'Content-Type: application/json' \
  -d '{"transactions": ["<transaction hex>"], "note": "<note hex>"}'
```

`--fee` is what the transactions pay in all: if they pay less, the pool
ignores the key's notes for a week. `--expiry` is the last height they may be
mined at, at most 1,000 blocks ahead. Give a package parent first; without a
transaction argument they are read from stdin, one a line. With `--private` it
signs a request instead: the node hands it to another miner, who announces the
transaction with a note of their own. `send --note` takes either to pool nodes
without a node of your own. The key is the 32 raw bytes of the share key that
belongs to the share address your shares are owned by, read from `--key-file`
or from a hidden prompt as 64 hex characters, and never taken on the command
line. It counts once it found shares in the last week. That is a hot key: it
can spend those shares, so use a share address made from its own key, never
your payout address key or a wallet seed, and keep the file readable only by
you. The key stays on the machine you run the command on; a note or request
carries only the share key public key and a signature.

### gen-auth

Generate API authentication credentials. Does not require a running
node or config file.

```sh
p2poolv2_cli gen-auth myuser           # auto-generate password
p2poolv2_cli gen-auth myuser mypass    # use provided password
```

No credential is printed. The `auth_user` and `auth_token` lines for
the `[api]` section of `config.toml` are written to a new file,
`api-credentials.toml` by default (`--credentials-file` to choose
another). An auto-generated password is written to a new file,
`api-password.txt` by default (`--password-file` to choose another).
Both are readable only by their owner on Unix, and an existing file is
never overwritten: the command refuses before writing anything.

## Viewing DOT output

The `--dot` flag (available on `shares` and `candidates` in `--db-path`
mode) outputs a Graphviz DOT digraph. Confirmed shares are green and
uncle blocks are orange. Each node shows the truncated blockhash,
height, miner address, difficulty, and timestamp.

### View interactively with xdot

```sh
xdot <(p2poolv2_cli --db-path /path/to/store.db shares --num 20 --dot)
```

### Render to PNG

```sh
p2poolv2_cli --db-path /path/to/store.db shares --num 20 --dot | dot -Tpng -o shares.png
```

### Render to SVG

```sh
p2poolv2_cli --db-path /path/to/store.db shares --num 20 --dot | dot -Tsvg -o shares.svg
```

## Formatting output with jq

Commands output JSON by default. When `--dot` is used, output is
Graphviz DOT instead. Use `jq` to extract fields or build tables from
JSON output.

### Shares as a tab-separated table

```sh
p2poolv2_cli shares --num 5 \
| jq -r '.shares[] | [.height, .blockhash[:8], .miner_pubkey[:8], .difficulty] | @tsv'
```

### Shares table with column headers

```sh
p2poolv2_cli shares --num 5 \
  | jq -r '["Height","Hash","Miner","Difficulty"], (.shares[] | [.height, .blockhash[:8], .miner_pubkey[:8], .difficulty]) | @tsv' \
  | column -t
```

### List uncle blockhashes for a share

```sh
p2poolv2_cli share --height 42 \
  | jq -r '.[0].uncles[]'
```

### Filter shares by miner pubkey

```sh
p2poolv2_cli shares --num 100 \
  | jq '.shares[] | select(.miner_pubkey | startswith("02aabb"))'
```

### Candidate heights only

```sh
p2poolv2_cli candidates --num 20 \
  | jq -r '.shares[].height'
```

### Peer IDs as a plain list

```sh
p2poolv2_cli peers info \
  | jq -r '.[].peer_id'
```
