# 01 Transport and handshake

> Native peer only: section 01 of 09.
> Next: [02 Wire messages](02-wire-messages.md).
> Running a node beside your pool? You do not need this page:
> [Find your page](../README.md#find-your-page).

Scope: how a peer reaches a Bitcoin Cash share chain node and is accepted as
a share-chain peer. This covers the libp2p stack, the protocol strings that
keep nodes on other networks, genesis shares, rules or messages apart, the
default ports and seeds, the application `Handshake` message, and the
connection limits a joining peer meets. The bytes of each message are in
[02](02-wire-messages.md); what a node does with a peer's tip after the
handshake is in [08](08-sync-and-relay.md).

Source of truth: commit `64dc1805` (branch `alpha`). All paths are relative
to the repository root; `lib/` stands for `p2poolv2_lib/src/`.

## 1. The stack

A share chain node is a libp2p node. A compatible peer MUST speak every
layer below with the identifiers given; libp2p implementations exist for C,
C++, C#, JavaScript and other languages, and none of these layers is
specific to P2Poolv2 except the protocol strings of section 2.

| Layer | Identifier | Settings | Source |
|---|---|---|---|
| Transport | TCP over IPv4 or IPv6 | `TCP_NODELAY` on | `lib/node/mod.rs:546`, `TcpConfig::default().nodelay(true)` |
| Upgrade negotiation | multistream-select `/multistream/1.0.0` | Version 1 (the dialer waits for each confirmation) for the security and multiplexer upgrades | `lib/node/mod.rs:327`, `upgrade(Version::V1)` |
| Security | `/noise` | `Noise_XX_25519_ChaChaPoly_SHA256` with the libp2p handshake payload; the prologue is the network prologue of section 2.5 | `lib/node/mod.rs:325`, `noise::Config::new(..).with_prologue(..)` |
| Multiplexer | `/yamux/1.0.0` | At most 512 streams per connection; a 1 GiB receive window per connection, reading after close, and data frames split at 16 KiB | `lib/node/mod.rs:329`; `yamux_config` and `YAMUX_MAX_STREAMS` in `lib/node/behaviour/mod.rs` |
| Connection timeout | | Dial, security and multiplexer upgrade together within `dial_timeout_secs` (default and sample value 10 s), for outbound and inbound connections | `lib/node/mod.rs:602`, `SwarmBuilder::with_connection_timeout(..)`; `config.sample.toml:125` |
| Identity | libp2p peer ID | ed25519 key pair, kept across restarts unless `ephemeral_node_key` | `lib/node/node_key.rs:7`, `:38`, `Keypair::generate_ed25519` |
| Connection limits | (no wire protocol) | Section 8 | `lib/node/behaviour/mod.rs:131`-`137`, `connection_limits` |
| Kademlia | `<prefix>/kad/1.0.0` (section 2.5) | Server mode, in-memory store, 60 s query timeout; used only to find peers | `lib/node/behaviour/mod.rs:115`-`124`, `KADEMLIA_QUERY_TIMEOUT_SECS` |
| Identify | `/ipfs/id/1.0.0`, `/ipfs/id/push/1.0.0` | Protocol version is the network prologue; agent version `p2poolv2/<crate version>+<commit>` (`VERSION`, `lib/lib.rs`); only the addresses the node announces, never its listen addresses, with changes pushed; an exchange every 5 min; answers of 100 peers cached | `lib/node/behaviour/mod.rs:126`-`129`; `identify_config`, `IDENTIFY_INTERVAL_SECS` and `IDENTIFY_CACHE_SIZE` there |
| Ping | `/ipfs/ping/1.0.0` | Every 30 s, 20 s timeout | `lib/node/behaviour/mod.rs:28`, `PING_INTERVAL_SECS`; `ping_config` and `PING_TIMEOUT_SECS` there |
| Request-response | `<prefix>/1.1.0` (section 2.5) | One request and one response per stream; 10 s timeout; 100 concurrent streams per connection | `lib/node/behaviour/mod.rs:193`-`205`; `request_response_config`, `REQUEST_TIMEOUT_SECS` and `MAX_CONCURRENT_REQUEST_STREAMS` there |

There is no gossip protocol: no gossipsub and no floodsub. A node relays a
share, a weak share or a share transaction by sending a request-response
request to each peer, which answers `Ack` ([02](02-wire-messages.md)).

Library versions at this commit (`Cargo.lock`): libp2p 0.57.1,
libp2p-noise 0.47.0, libp2p-yamux 0.48.0 with yamux 0.14.1,
libp2p-request-response 0.30.0, libp2p-identify 0.48.0, libp2p-ping 0.48.0,
libp2p-kad 0.49.0, multistream-select 0.14.0.

The timeouts and limits below are set in the reference node's code, not
taken from libp2p defaults, so a libp2p upgrade cannot change them
silently. Each keeps the value the node already ran with: the Ping
interval was already set, and the rest are the libp2p 0.57.1 defaults they
replaced. The functions and constants are in `lib/node/behaviour/mod.rs`;
a test there pins each built configuration
(`test_request_response_config_is_pinned`, `test_ping_config_is_pinned`,
`test_identify_config_is_pinned`, `test_yamux_config_is_pinned`), so a
change to any value fails the tests until this table changes with it.

| Setting | Value | Set by |
|---|---|---|
| Request-response timeout, request and response together | 10 s | `REQUEST_TIMEOUT_SECS`, `request_response_config` |
| Request-response streams open at once on one connection, inbound and outbound | 100 | `MAX_CONCURRENT_REQUEST_STREAMS`, `request_response_config` |
| Ping interval | 30 s | `PING_INTERVAL_SECS`, `ping_config` |
| Ping timeout | 20 s | `PING_TIMEOUT_SECS`, `ping_config` |
| Identify interval | 5 min | `IDENTIFY_INTERVAL_SECS`, `identify_config` |
| Identify cache | 100 peers | `IDENTIFY_CACHE_SIZE`, `identify_config` |
| Yamux streams on one connection | 512 | `YAMUX_MAX_STREAMS`, `yamux_config` |
| Yamux receive window, all streams of one connection together | 1 GiB (1073741824 bytes) | yamux default, pinned by `test_yamux_config_is_pinned` |
| Yamux reading after the remote closes its side | on | yamux default, pinned by `test_yamux_config_is_pinned` |
| Yamux data frame size when splitting a send | 16 KiB (16384 bytes) | yamux default, pinned by `test_yamux_config_is_pinned` |

libp2p-yamux 0.48.0 can set only the stream count, so the last three are
the yamux 0.14.1 defaults; their test fails if an upgrade changes them. The
Identify interval stays below the 600 s idle timeout (section 7), which the
build checks.

A node SHOULD use an ed25519 identity key. The reference node only creates
ed25519 keys; whether it verifies other key types in the Noise payload
depends on the libp2p features it is built with (see Open questions).

Dialing through Tor or I2P, DNS names in `dial_peers`, `onlynet`,
`blocked_ips` and the outgoing peer target are local policy: they decide whom a node dials,
not what crosses the wire, and a compatible peer MAY implement any of them
or none ([p2p-network.md](../../p2p-network.md) describes them).

## 2. Protocol strings

Every protocol string a Bitcoin Cash node offers carries the network, the
share chain's genesis, one tag per share-chain rule and one tag for the P2P
messages. Two nodes whose strings differ in any byte cannot connect (Noise)
or cannot open a stream (request-response, Kademlia). A peer on other rules
therefore fails at the transport instead of exchanging shares the other side
would reject ([rule-history.md](../../sharechain/rule-history.md)).

### 2.1 Layout

```text
<prefix>    = "/p2pool/" network "/" genesis_tag "/" rule_tag "/" message_tag
prologue    = <prefix> "/1.0.0"
req-resp    = <prefix> "/1.1.0"
kademlia    = <prefix> "/kad/1.0.0"
```

All parts are ASCII. There is no trailing newline or terminator; the Noise
prologue is exactly these bytes (`lib/node/mod.rs:325`,
`network_protocol.as_bytes()`).

Built by `network_prologue` (`lib/node/behaviour/request_response.rs:201`),
`request_response_protocol_string` (`:225`) and `kad_protocol_string`
(`:244`), all through `share_chain_segment` (`:101`).

### 2.2 Network segment

The network segment is the Bitcoin network name of the Bitcoin Cash
network's legacy class (`BitcoinCashNetwork::legacy_network`,
`p2poolv2_config/src/lib.rs:339`; `Network::to_core_arg` in rust-bitcoin
0.32), whatever the `[stratum] network` key says
(`StratumConfig::effective_network`, `p2poolv2_config/src/lib.rs:831`).

| `bitcoin_cash_network` | Network segment | Default P2P port |
|---|---|---|
| `mainnet` | `main` | 6884 |
| `chipnet` | `test` | 6886 |
| `scalenet` | `test` | 6884 |
| `regtest` | `regtest` | 6884 |

Chipnet and scalenet share the segment `test`; their genesis tags differ.

### 2.3 Genesis tag

The genesis tag is the first 8 characters of the share chain's genesis
share hash written in display order (byte-reversed, lowercase hex, as
explorers show hashes): `GENESIS_TAG_LEN = 8` and `genesis_tag`
(`lib/node/behaviour/request_response.rs:48`, `:48`). The genesis share is
`bch_genesis::build` for the network (`lib/shares/bch_genesis.rs:66`;
[03](03-share-format.md)). It is the share genesis, not the Bitcoin Cash
genesis block.

| Network | Genesis share hash (display order) | Genesis tag | Source |
|---|---|---|---|
| mainnet | `e51d6c0a6a7a83abcfcdbf08617c2f5c395fafde2e0fa24dd4a87accf72bd093` | `e51d6c0a` | `lib/shares/bch_genesis.rs:271`, `mainnet_mini_genesis_hash_is_pinned` |
| chipnet | `ebfe6801d28d5b0222d99a38f1c133bbcc3019318ee02f60c289d05f8877f26e` | `ebfe6801` | `lib/shares/bch_genesis.rs:280`, `chipnet_mini_genesis_hash_is_pinned` |
| regtest | `08a272275a0de2efd36299bcd94cfe60c7f0c34777483624cdfbdac575024c02` | `08a27227` | `lib/shares/bch_genesis.rs:289`, `regtest_mini_genesis_hash_is_pinned` |
| scalenet | `a957263308346e9e0bba8ed01eda37f2efa1f1c8aab1be8a4e856dcce5ac94a4` | `a9572633` | `lib/shares/bch_genesis.rs:308`, `scalenet_mini_genesis_hash_is_pinned` |

A peer MUST compute the genesis share itself ([03](03-share-format.md)) or
copy the pinned hash ([vectors/genesis.json](../vectors/genesis.json) has
all four hashes and tags); it MUST NOT use the Bitcoin Cash genesis block hash.

### 2.4 Rule tag and message tag

The rule tag is 29 segments joined by `/`, in this order
(`share_chain_rule_tag`, `lib/node/behaviour/request_response.rs:69`-`79`).
Each segment is built from the constants of its rule, so a rule change
changes the string.

| # | Segment | Symbol | Source |
|---|---|---|---|
| 1 | `pplns-k3-m100` | `pplns-k{BCH_PPLNS_WINDOW_BLOCKS}-m{BCH_COINBASE_MATURITY}` | `lib/accounting/payout/sharechain_pplns/pplns_window.rs:129`, `:233` |
| 2 | `asert-parent` | `BCH_ASERT_ANCHOR_TAG` | `lib/pool_difficulty.rs:43` |
| 3 | `trade-htlc` | `BCH_SHARE_TRADE_RULE_TAG` | `lib/shares/bch_script.rs:81` |
| 4 | `payout-holder` | `BCH_PAYOUT_HOLDER_RULE_TAG` | `lib/accounting/payout/sharechain_pplns/payout_rights.rs:35` |
| 5 | `payout-hybrid-t3072-f500-r1to3-z8-cov1` | `bch_payout_rule_tag()` | `lib/accounting/payout/coinbase_budget.rs:108` |
| 6 | `cuts-per-share` | `BCH_PER_SHARE_CUTS_RULE_TAG` | `lib/accounting/payout/sharechain_pplns/pplns_window.rs:558` |
| 7 | `uncle-once` | `BCH_UNCLE_ONCE_RULE_TAG` | `lib/shares/validation/mod.rs:224` |
| 8 | `uncle-coinbase` | `BCH_UNCLE_COINBASE_RULE_TAG` | `lib/shares/validation/mod.rs:229` |
| 9 | `body-1000000-204800` | `BCH_SHARE_BODY_RULE_TAG` | `lib/shares/validation/mod.rs:255` |
| 10 | `payee-p2pkh-p2sh20-p2sh32` | `BCH_PAYOUT_SCRIPT_RULE_TAG` | `lib/shares/validation/mod.rs:260` |
| 11 | `merkle32` | `bch_merkle_rule_tag()` | `lib/shares/coinbase_proof.rs:51` |
| 12 | `depths-m100` | `bch_depth_rule_tag()` | `lib/accounting/payout/sharechain_pplns/pplns_window.rs:270` |
| 13 | `sigchecks3000-1452` | `bch_sig_checks_rule_tag()` | `lib/shares/validation/mod.rs:296` |
| 14 | `no-segwit` | `BCH_NO_SEGWIT_RULE_TAG` | `lib/shares/validation/mod.rs:305` |
| 15 | `weight-work` | `BCH_WORK_WEIGHT_RULE_TAG` | `lib/accounting/payout/sharechain_pplns/pplns_window.rs:551` |
| 16 | `mm2-roots-asert8-ticks-prev` | `BCH_MERGE_MINING_RULE_TAG` | `lib/shares/merge_mining.rs:45` |
| 17 | `version-vote` | `BCH_SHARE_VERSION_RULE_TAG` | `lib/shares/share_version.rs:88` |
| 18 | `bch-prev-1off-ticks` | `BCH_CURRENT_CHAIN_RULE_TAG` | `lib/shares/bch_headers.rs:65` |
| 19 | `main-chain-majority` | `BCH_MAIN_CHAIN_RULE_TAG` | `lib/accounting/payout/sharechain_pplns/pplns_window.rs:568` |
| 20 | `genesis-unpaid` | `BCH_GENESIS_UNPAID_RULE_TAG` | `lib/accounting/payout/sharechain_pplns/pplns_window.rs:574` |
| 21 | `band-c64` | `BCH_BAND_RULE_TAG` | `lib/shares/band.rs:61` |
| 22 | `levels-546x2-k1` | `BCH_PAYOUT_LEVELS_RULE_TAG` | `lib/accounting/payout/payout_levels.rs:50` |
| 23 | `weak4-640-100-48-256-320-64-4096-64-32-summary` | `BCH_WEAK_SHARE_RULE_TAG` | `lib/shares/weak.rs:149` |
| 24 | `own-work` | `BCH_OWN_WORK_RULE_TAG` | `lib/store/organise/organise_header.rs:21` |
| 25 | `found-block-on-chain` | `BCH_FOUND_BLOCK_RULE_TAG` | `lib/accounting/payout/sharechain_pplns/pplns_window.rs:582` |
| 26 | `donation-any-address` | `BCH_DONATION_ANY_ADDRESS_RULE_TAG` | `lib/shares/validation/mod.rs:267` |
| 27 | `canonical-targets` | `BCH_CANONICAL_TARGETS_RULE_TAG` | `lib/shares/canonical_compact.rs:33` |
| 28 | `coinbase-limit` | `BCH_COINBASE_LIMIT_RULE_TAG` | `lib/shares/coinbase_limit.rs:30` |
| 29 | `signed-lines` | `BCH_SIGNED_LINES_RULE_TAG` | `lib/shares/bch_message_spend.rs:73` |

The four computed segments (5, 11, 12, 13) evaluate to the values shown at
this commit; `test_bitcoin_cash_protocol_string_carries_the_payout_rule`
(`lib/node/behaviour/request_response.rs:537`) pins the whole string.

The message tag is `messages-by-handshake` (`BCH_MESSAGES_TAG` in
`lib/node/behaviour/request_response.rs`). It is fixed: it says that the
nodes agree on their P2P messages through the message version in their
handshake (section 6.1, [02](02-wire-messages.md) section 6.9a), so a
message change does not change the string and old and new nodes keep
peering. Until 2026-12-12 the tag named the messages themselves
(`weak-by-hash/without-payouts/headers-resume`), and each message change was
a flag day; moving to `messages-by-handshake` was the last one.

A peer MUST copy the segments as strings. Deriving a segment from a
constant is only safe when the constant and the format are copied exactly.

### 2.5 The strings

| Use | String | Source |
|---|---|---|
| Noise prologue | `<prefix>/1.0.0` | `network_prologue`, `lib/node/behaviour/request_response.rs:201`; `lib/node/mod.rs:487`, `:325` |
| Identify protocol version | `<prefix>/1.0.0` (the prologue) | `lib/node/behaviour/mod.rs:127` |
| Request-response | `<prefix>/1.1.0` | `request_response_protocol_string`, `lib/node/behaviour/request_response.rs:225`; `protocol_versions`, `:159` |
| Kademlia | `<prefix>/kad/1.0.0` | `kad_protocol_string`, `lib/node/behaviour/request_response.rs:244` |

The prologue's `1.0.0` is fixed. It does not follow the request-response
version, because Noise needs byte-identical prologues and a change would
stop old and new nodes from connecting at all
(`lib/node/behaviour/request_response.rs:215`-`219`).

A Bitcoin Cash node offers request-response version 1.1.0 only
(`protocol_versions`, `lib/node/behaviour/request_response.rs:159`). It
neither offers nor accepts `<prefix>/1.0.0` as a request-response protocol.
A compatible peer MUST offer and accept `<prefix>/1.1.0`, and MUST use the
1.1.0 message layouts of [02](02-wire-messages.md).

The chipnet prologue at this commit, 554 bytes (genesis tag from section
2.3, the rest from the test at `lib/node/behaviour/request_response.rs:571`):

```text
/p2pool/test/ebfe6801/pplns-k3-m100/asert-parent/trade-htlc/payout-holder/payout-hybrid-t3072-f500-r1to3-z8-cov1/cuts-per-share/uncle-once/uncle-coinbase/body-1000000-204800/payee-p2pkh-p2sh20-p2sh32/merkle32/depths-m100/sigchecks3000-1452/no-segwit/weight-work/mm2-roots-asert8-ticks-prev/version-vote/bch-prev-1off-ticks/main-chain-majority/genesis-unpaid/band-c64/levels-546x2-k1/weak4-640-100-48-256-320-64-4096-64-32-summary/own-work/found-block-on-chain/donation-any-address/canonical-targets/coinbase-limit/signed-lines/messages-by-handshake/1.0.0
```

The request-response string is the same with `/1.1.0` at the end, and the
Kademlia string the same with `/kad/1.0.0`
(`test_bitcoin_cash_kad_protocol_string_carries_the_payout_rule`,
`lib/node/behaviour/request_response.rs:1218`).

### 2.6 Matching

- A peer MUST use, as its Noise prologue, the exact prologue bytes of the
  network and rule set it follows. A prologue that differs in any byte makes
  the Noise handshake fail, and no connection is established.
- A peer MUST NOT accept a request-response stream whose protocol string is
  not exactly its own request-response string.
- The Identify protocol version is informational. The reference node logs
  the remote's value and does not compare it
  (`lib/node/mod.rs:1542`-`1545`, `handle_identify_event`); the Noise
  prologue is the check.
- Until mainnet starts, each rule change is a flag day: a new segment, a new
  string, and a fresh store
  ([rule-history.md](../../sharechain/rule-history.md)). From then on a rule
  change comes by the share-version vote ([05](05-validation.md), V7): it
  keeps the string, and nodes on both versions keep peering while the vote
  runs.
- Message changes do not change the string: nodes agree on messages through
  the message version in their handshake (section 6.1).

## 3. Ports, addresses and seeds

### 3.1 Ports

`BitcoinCashNetwork::default_p2p_port` (`p2poolv2_config/src/lib.rs:290`):
6886 on chipnet, 6884 on mainnet, regtest and scalenet. A node MAY listen on
any port; the default is what seeds, the sample configuration
(`config.sample.toml:13`) and onion services use. Peers are written as
libp2p multiaddresses, for example `/ip4/203.0.113.1/tcp/6886`,
`/dns4/pool.example.com/tcp/6886`, `/onion3/<address>:6886` or
`/garlic32/<address>`. An I2P address has no port: the reference node
speaks SAM 3.1, as Bitcoin Core does, and the 52 base32 characters are the
SHA-256 of the destination (`lib/node/i2p.rs`). A `/ip6/` address in
`200::/7` is a Yggdrasil address, which only a node on Yggdrasil can dial
(`lib/node/yggdrasil.rs`). Over an onion, I2P or Yggdrasil connection the
libp2p stack of section 1 runs unchanged. A node can have an address on each
of these networks under one peer ID.

### 3.2 DNS seeds

A seed is a host name whose A and AAAA records list long-running nodes on
the network's default port, or on the port written as `host:port`
(`lib/node/dns_seeds.rs`).

| Network | Built-in seeds | Source |
|---|---|---|
| chipnet | `p2poolv2-chipnet.realbitcoin.cash`, port 6886 | `lib/node/dns_seeds.rs:69`, `BITCOIN_CASH_CHIPNET_SEED_HOSTNAMES` |
| mainnet | `p2poolv2.realbitcoin.cash`, port 6884 | `lib/node/dns_seeds.rs:64`, `BITCOIN_CASH_MAINNET_SEED_HOSTNAMES` |
| regtest, scalenet | none | `lib/node/dns_seeds.rs:151`-`154`, `dns_seeds_for_bitcoin_cash` |

The reference node takes at most 16 addresses from one seed
(`MAX_ADDRESSES_PER_SEED`, `lib/node/dns_seeds.rs:48`), gives each lookup
10 s (`DNS_SEED_LOOKUP_TIMEOUT_SECS`, `:36`), and asks the seeds at start
when it has no `dial_peers`, or 10 s in when none of them connected
(`DNS_SEED_FALLBACK_DELAY_SECS`, `:40`). It looks all seeds up at once, with
the hickory resolver configured from `/etc/resolv.conf`, and dials each
seed's addresses as that seed answers (`dial_dns_seeds_with`, `:277`). While
it has no peer it asks again every 10 minutes (`ASK_SEEDS_EVERY`), and from a
minute after its start dials the seed nodes at addresses built into it
(`lib/node/fixed_seeds.rs`).
`[network] dns_seed_hosts` replaces the built-in list. A compatible peer MAY
use the same seeds.

### 3.3 Nostr announcements

Reachable reference nodes also announce their addresses on Nostr relays
(`lib/node/nostr_seeds.rs`). A compatible peer MAY read or publish them; it
is not needed to connect.

| Item | Value | Source |
|---|---|---|
| Event kind | 30078 (NIP-78 app data) | `APP_DATA_KIND`, `lib/node/nostr_seeds.rs:71` |
| `d` tag | `p2poolv2/bch-<network>/<hex>`, `<hex>` the first 8 bytes (16 hex characters) of SHA-256 of the network prologue | `announcement_tag`, `lib/node/nostr_seeds.rs:218`; network name `bitcoin_cash_name`, `:767` |
| Proof of work | 16 bits (NIP-13) | `MIN_POW_BITS`, `:76` |
| Lifetime | 3 hours (NIP-40 `expiration`), republished every hour | `ANNOUNCEMENT_LIFETIME`, `:80`; `ANNOUNCE_EVERY`, `:83` |
| Signing key | Derived from the node's ed25519 key | `NOSTR_KEY_TAG`, `:118`; `nostr_keys` |
| Default relays | `wss://nos.lol`, `wss://relay.primal.net`, `wss://relay.nostr.net`, `wss://relay.snort.social`, `wss://nostr.bitcoiner.social`, `wss://relay.nostrcheck.me` | `DEFAULT_NOSTR_RELAYS`, `p2poolv2_config/src/lib.rs:1986` |

For the chipnet prologue of section 2.5 the `d` tag works out to
`p2poolv2/bch-chipnet/6d8b20f42915854a`. Each announced address ends in
`/p2p/<peer ID>`; the Noise handshake then decides whether the peer is on
the same network and rules. An announcement can list several addresses of one
peer, on several networks: a reader uses the ones it can reach.

### 3.4 Kademlia and Identify

After the first Identify exchange, the reference node starts a Kademlia
bootstrap (`attempt_kademlia_bootstrap`, `lib/node/mod.rs:1580`). It adds
each peer's reachable Identify `listenAddrs` to Kademlia and to its book
of candidate peers (`lib/node/mod.rs:1548`-`1566`). In its own Identify
messages it lists there only the addresses it announces: `external_address`,
the onion, I2P and Yggdrasil addresses it has, and unless `onion_only` or
`proxy_clearnet` a
public address of its host or the one its peers see. It never lists what it
listens on (`with_hide_listen_addrs`, `identify_config`), such as a private
address or `0.0.0.0`. Kademlia is used for routing only; the node stores no
records in it. A compatible peer SHOULD support Identify, which is how
reference nodes learn the addresses it can be dialed at, and MAY support
Kademlia.

## 4. Connection sequence

1. The dialer opens a TCP connection.
2. Both sides negotiate `/noise` with multistream-select and run the Noise
   XX handshake with the network prologue. The handshake payload carries
   each side's libp2p identity key and signature, which give the peer ID.
   A prologue mismatch fails here.
3. Both sides negotiate `/yamux/1.0.0` and run Yamux over the Noise channel.
   Steps 2 and 3 MUST finish within the remote's upgrade timeout (30 s on a
   reference node with the sample configuration).
4. The connection is established. The libp2p `connection_limits`
   behaviour enforces the connection limits (section 8;
   `lib/node/behaviour/mod.rs:82`), and the reference node checks its
   `blocked_ips` list (`ConnectionTracker::handle_established`,
   `lib/node/connection_tracker.rs:175`); a refused or blocked connection is
   closed.
5. Each side opens Identify and Ping streams, and Kademlia streams as its
   queries need them.
6. Each side sends the application `Handshake` (section 6) on a
   request-response stream.

## 5. Request-response streams

- Each request-response exchange uses a new Yamux stream: the requester
  writes one framed request ([02](02-wire-messages.md)) and closes its
  writing side; the responder reads it, writes one framed response and
  closes. A stream never carries a second request (libp2p-request-response
  0.30.0, `handler.rs`, `on_fully_negotiated_inbound` and
  `on_fully_negotiated_outbound`).
- The reference Bitcoin Cash node negotiates each outbound stream with
  multistream-select "V1 lazy": it sends its protocol proposal and the
  request together, without waiting for the remote's confirmation
  (`substream_negotiation`, `lib/node/behaviour/request_response.rs:176`-`181`;
  `lib/node/mod.rs:596`-`599`). A compatible peer MUST accept a request that
  arrives in the same flight as the protocol proposal. It MAY negotiate its
  own outbound streams either way.
- A request and its response MUST complete within 10 s
  (`REQUEST_TIMEOUT_SECS`, set in `request_response_config`,
  `lib/node/behaviour/mod.rs`). A slower exchange fails on the side that
  timed out.
- The reference node runs at most 100 request-response streams at once on a
  connection (`MAX_CONCURRENT_REQUEST_STREAMS`, same place); a further
  inbound stream is dropped.
- Every request is answered by exactly one response message. Messages that
  carry no answer of their own are answered with `Ack`
  ([02](02-wire-messages.md), section 7).

## 6. The application handshake

### 6.1 What is sent

When a connection to a peer is established, the reference node sends that
peer a `Handshake` request carrying the height and hash of its confirmed
share chain tip and, on Bitcoin Cash, its message version
(`BCH_MESSAGE_VERSION`, 3 today; [02](02-wire-messages.md) section 6.9a:
discriminant 17, then height u32 little-endian, the 32-byte hash, and the
version u32 little-endian. A Bitcoin node sends discriminant 8 without the
version) (`build_handshake_message`,
`lib/node/p2p_message_handlers/senders/handshake.rs:21`; sent at
`lib/node/mod.rs:1386`). Both sides do this; neither waits for the other.
The receiver answers `Ack` (`handle_handshake`,
`lib/node/p2p_message_handlers/receivers/handshake.rs:52`-`73`).

The reference node sends no further `Handshake` on a second connection to a
peer it is already connected to (`lib/node/mod.rs:1343`-`1369`), except when
that peer was so far reached only through a Kademlia lookup and the new
connection is not a lookup: it then clears the lookup-only mark and sends
its `Handshake` (`:1354`-`1367`). It also sends
none on an outbound connection opened by its own Kademlia lookup while its
outgoing peer target is on, and answers a `Handshake` on such a connection
with `Ack` without starting a sync (`lib/node/mod.rs:1370`-`1376`;
`dispatch_request`, `lib/node/request_response_handler/mod.rs:480`-`502`).
An inbound connection is never a lookup, so a peer that dials a reference
node always receives its `Handshake`.

A compatible peer:

- MUST send a `Handshake` to each peer it wants share-chain traffic from,
  once per peer, after the connection is established. The reference node
  relays shares, weak shares and share transactions only to peers that have
  sent it a `Handshake` and are not lookup-only (`is_share_chain_peer`,
  `lib/node/request_response_handler/mod.rs:344`; `share_chain_peers`,
  `lib/node/mod.rs:1087`).
- MUST answer a received `Handshake` with `Ack` within the request timeout.
- On Bitcoin Cash, MUST send the handshake with its message version (17),
  and MUST follow the message version rules of [02](02-wire-messages.md)
  section 6.9a: send a peer only the messages of the peer's version, and
  treat a peer as `BCH_MIN_MESSAGE_VERSION` until its handshake arrives. The
  reference node disconnects a peer whose version is below
  `BCH_MIN_MESSAGE_VERSION`. A peer MAY give version 1: versions 2 and 3 add only
  the out-of-band messages, which the share chain does not need.
- MUST put in `tip_hash` the hash of the share it considers its confirmed
  tip, and in `tip_height` that share's height. A reference node whose
  store has no confirmed tip sends no `Handshake` (it always holds genesis,
  so this does not arise) (`build_handshake_message`,
  `lib/node/p2p_message_handlers/senders/handshake.rs:25`-`31`).

### 6.2 What the receiver does

The reference node, on a `Handshake` (`handle_handshake`,
`lib/node/p2p_message_handlers/receivers/handshake.rs:45`):

1. Answers `Ack`.
2. If `tip_hash` equals its own confirmed tip hash, does nothing more.
3. If it stores `tip_hash` as a share whose body and ancestors are validated
   (`BlockValid`), does nothing more.
4. Otherwise sends the peer a `GetShareHeaders` request built from its own
   locator ([08](08-sync-and-relay.md)).

`tip_height` is read only for logging; the decision depends on the hash.
Any `tip_hash` is accepted, including an unknown hash or all zeros.

The reference node does not require a `Handshake` before it serves other
requests: `GetShareHeaders`, `GetData` and the other requests of
[02](02-wire-messages.md) are answered whether or not the peer has sent one
(`dispatch_request`, `lib/node/request_response_handler/mod.rs:470`). Only
outbound relay depends on it.

### 6.3 What makes joining fail

| Cause | Where it fails | Result at the reference node |
|---|---|---|
| Prologue differs in any byte (other network, genesis, rule or message tag) | Noise handshake | No connection |
| Connection setup (TCP, Noise plus Yamux) slower than `dial_timeout_secs` | Connection timeout | No connection |
| IP in `blocked_ips` | Connection established | Disconnected at once (`lib/node/mod.rs:1335`-`1342`) |
| Over a connection limit (section 8) | Connection established | Connection refused |
| Request-response string differs, for example a peer offering only `/1.0.0` | Stream negotiation | The request fails as unsupported; no share-chain traffic on that connection |
| `Handshake` payload fails to decode | Inbound stream | Stream dropped without a response; failure counted and logged; peer stays connected (`lib/node/request_response_handler/mod.rs:223`-`234`) |
| No `Ack` to the reference node's `Handshake` within 10 s | Outbound request | Failure counted and logged; the handshake is not resent; peer stays connected (`lib/node/request_response_handler/mod.rs:210`-`222`) |
| Peer never sends a `Handshake` | | Peer is served but receives no relayed shares, weak shares or transactions |
| Handling the `Handshake` fails (store error, or the follow-up request cannot be queued) | Request handler | Peer disconnected (`run_peer_service`, `lib/service/mod.rs:133`-`138`) |
| Requests faster than the per-peer rate limit | Request queue | Peer disconnected ([09](09-limits-and-anti-spam.md), section 4.3) |

## 7. Liveness

| Item | Value | Source |
|---|---|---|
| Ping interval | 30 s | `PING_INTERVAL_SECS`, `lib/node/behaviour/mod.rs:28` |
| Ping timeout | 20 s | `PING_TIMEOUT_SECS`, `lib/node/behaviour/mod.rs` |
| Connection closed after | 3 reported ping failures | `PING_FAILURE_THRESHOLD`, `lib/node/connection_tracker.rs:22`; `handle_ping_event`, `lib/node/mod.rs:1633`-`1673` |
| Ping not supported | Logged; not counted, connection kept | `lib/node/mod.rs:1641`-`1649` |
| Idle connection closed after | 600 s with no stream in use | `IDLE_CONNECTION_TIMEOUT_SECS`, `lib/node/mod.rs:175` |
| Identify interval | 5 min | `IDENTIFY_INTERVAL_SECS`, `lib/node/behaviour/mod.rs` |

A compatible peer SHOULD answer Ping and SHOULD support Identify. A peer
without Ping is not disconnected for it. The reference node's comment on
`IDLE_CONNECTION_TIMEOUT_SECS` relies on the 5-minute Identify exchange to
keep a quiet but healthy connection open.

## 8. Connection limits a joining peer meets

The reference node applies libp2p's connection limits before any other
behaviour sees a connection (`P2PoolBehaviour`, `limits` field first,
`lib/node/behaviour/mod.rs:71`-`87`, `:131`-`137`). These are configuration
values; the table gives the sample configuration, which equals
`NetworkConfig::default` (`p2poolv2_config/src/lib.rs:2172`-`2221`).

| Limit | Sample value | Effect on a joining peer | Source |
|---|---|---|---|
| `max_pending_incoming` | 10 | Inbound connections still in the upgrade | `config.sample.toml:100` |
| `max_pending_outgoing` | 10 | The node's own dials in progress | `config.sample.toml:101` |
| `max_established_incoming` | 128 | Inbound connections; a full node refuses new inbound peers | `config.sample.toml:105` |
| `max_established_outgoing` | 50 | Outbound connections | `config.sample.toml:106` |
| `max_established_per_peer` | 2 | Connections to one peer ID; two lets simultaneous dials both survive | `config.sample.toml:118`; `p2poolv2_config/src/lib.rs:2184`-`2189` |
| `dial_timeout_secs` | 10 | Connection setup timeout, outbound and inbound | `config.sample.toml:125`; `p2poolv2_config/src/lib.rs:2196` |
| `max_requests_per_second` | 100 | Per-peer inbound request rate ([09](09-limits-and-anti-spam.md)) | `config.sample.toml:124` |
| `target_outgoing_peers` | 16 | Outbound peers the node keeps; each is some node's inbound peer | `p2poolv2_config/src/lib.rs:2168`-`2170` |

A peer SHOULD keep one connection to each reference node and SHOULD NOT
open more than two, the sample per-peer limit. Connections in excess of a
limit are refused, not queued.

## Open questions

### Settled

- A port SHOULD use the reference values for the request timeout (10 s),
  concurrent request-response streams (100), the Ping timeout (20 s), the
  Identify interval (5 min) and the Yamux settings (section 1). The
  reference node sets each in code, with a test pinning it, so a libp2p
  upgrade cannot change them silently
  ([#264](https://github.com/CyberAshven/BitcoinCash-p2poolv2/issues/264)).
- A port MUST use an ed25519 node identity key. Other key types depend on
  the libp2p features a reference node was built with.
- A port MUST send its `Handshake` before any request on a connection.
  The reference node serves requests without one today, but relays shares
  only to peers that sent it.
- The 600 s idle timeout is local policy; a port MAY close idle connections
  sooner or later.
