# Private networking: Tor, I2P and Nostr

A P2Poolv2 node finds other nodes and talks to them over the internet by
default. It can also reach them over Tor and I2P, so peers never see its IP
address, and it can find peers through Nostr relays when it has no list of
its own. This page gives settings to copy for each case. The details behind
every setting are in [P2P network of miners](p2p-network.md).

All settings go in the `[network]` section of the node's `config.toml`.
Restart the node after changing them.

## What each one does

| | What it gives you | What you run |
|---|---|---|
| **Nostr** | Finds peers with no `dial_peers` and no DNS seed: reachable nodes publish their address on public Nostr relays, and a node short of peers reads them. On by default. | Nothing |
| **Tor** | Peers reach your node at an `.onion` address, even behind NAT or a firewall, and need not learn your IP. With `onlynet = ["onion"]` your node never shows its IP to anyone. | `tor` |
| **I2P** | The same over the I2P network: peers reach you at a `.b32.i2p` address (`/garlic32/...`). | `i2pd` (or Java I2P) |

You can run any mix: a node can take IPv4, Tor and I2P peers at once, and
announce all its addresses on Nostr.

## Recipes

### 1. Just mine (the default)

Set nothing. The node dials the peers in `dial_peers` and the DNS seeds, and
while it has fewer than 8 peers it asks six public Nostr relays for others.
If your node has a public IP address and port 6884 (6886 on chipnet) is
open, tell the node, so it announces itself and others can dial in:

```toml
external_address = "/ip4/203.0.113.7/tcp/6884"
```

### 2. Reachable over Tor, even behind NAT

Install Tor and open its control port, so the node can make itself an onion
service. On Debian or Ubuntu:

```sh
sudo apt install tor
printf 'ControlPort 9051\nCookieAuthentication 1\n' | sudo tee -a /etc/tor/torrc
sudo usermod -aG debian-tor "$USER"   # so the node can read Tor's cookie
sudo systemctl restart tor
```

Log out and in again for the group to apply. Nothing changes in
`config.toml`: `listen_onion` is on by default, so the node asks Tor for an
onion service at start, keeps its key in `onion_v3_private_key` beside the
store, and keeps the same address after a restart. It also dials onion peers
through Tor's SOCKS port 9050 from then on, and announces the onion address on
Nostr.

A password is safer than the cookie (the cookie is sent to whatever answers
on port 9051). Make one with `tor --hash-password <password>`, put
`HashedControlPassword <hash>` in the torrc, and in `config.toml`:

```toml
tor_password = "<password>"
```

### 3. Never show your IP: Tor only

```toml
listen_address = "/ip4/127.0.0.1/tcp/6884"
tor_proxy = "127.0.0.1:9050"
onlynet = ["onion"]
dial_timeout_secs = 60
```

The node dials only onion peers, resolves no host name, skips DNS seeds, and
reaches its Nostr relays through Tor, so a relay sees a Tor exit. It
announces only its onion address. Listening on `127.0.0.1` means only Tor
reaches it. `dial_peers` entries must be onion addresses, for example
`"/onion3/<56 characters>:6884"`.

Your node's IP can still leak elsewhere:

- **Your BCHN node.** BCHN broadcasts the blocks your pool finds. Run it over
  Tor too (`onlynet=onion` and `proxy=127.0.0.1:9050` in `bitcoin.conf`), or
  the block's first relay shows where it came from.
- **RPC and ZMQ.** Keep BCHN on the same machine (`127.0.0.1`) or on your LAN.
  An RPC connection to BCHN across the internet shows both ends' addresses.
- **A Template Provider** elsewhere: reach it through Tor with
  `template_provider_proxy = "127.0.0.1:9050"` in `[stratum]`.

A node that was reachable by IP before needs a new identity, or old peers can
link its IP to its onion address: delete `p2p_node_key` and `p2p_peers.json`
beside the store before switching.

### 4. Add I2P

Install an I2P router. i2pd's SAM bridge, which the node uses, is on by
default at `127.0.0.1:7656`:

```sh
sudo apt install i2pd
```

Then in `config.toml`:

```toml
i2p_sam = "127.0.0.1:7656"
dial_timeout_secs = 60
```

The node opens an I2P session, keeps its key in `i2p_private_key` beside the
store (so the address stays across restarts), has the router forward
inbound I2P streams to its listen port, and announces `/garlic32/<address>`
to peers and on Nostr. A new router needs a few minutes to join the I2P
network before the first session opens. After a restart the node waits 6
seconds before it opens the session again with its saved key, so the router
has let go of the old one. `listen_i2p = false` dials I2P peers without
accepting any.

With Java I2P, turn on "SAM application bridge" in its client configuration
first; it is off by default there.

### 5. I2P only, or Tor and I2P only

```toml
listen_address = "/ip4/127.0.0.1/tcp/6884"
i2p_sam = "127.0.0.1:7656"
onlynet = ["i2p"]
dial_timeout_secs = 60
```

An I2P-only node reaches no Nostr relay unless it also has Tor: add
`tor_proxy = "127.0.0.1:9050"` and it reads and announces on Nostr through
Tor. Without Tor, give it I2P peers in `dial_peers`; it keeps the peers it
learns in `p2p_peers.json` for the next start.

For both networks and no clearnet:

```toml
listen_address = "/ip4/127.0.0.1/tcp/6884"
tor_proxy = "127.0.0.1:9050"
i2p_sam = "127.0.0.1:7656"
onlynet = ["onion", "i2p"]
dial_timeout_secs = 60
```

### 6. Your own Nostr relays

```toml
nostr_relays = ["wss://relay.example.org", "wss://nos.lol"]
nostr_announce = true      # false: only look, never announce
```

An empty list (`nostr_relays = []`) keeps the node off Nostr.

## Is it working?

Look for these lines in the node's log:

| Log line | Meaning |
|---|---|
| `This node is reachable over Tor at /onion3/...` | Tor made the onion service |
| `This node is reachable over I2P at /garlic32/...` | The I2P session is open and forwarding |
| `Announcing ... on 6 Nostr relays` / `Announced this node on N of 6 Nostr relays` | Nostr announcements go out |
| `N peers connected, asking 6 Nostr relays for more` / `Dialing N peers announced on Nostr` | Nostr lookups |

The API lists connected peers and the address each came in on:
`curl -s http://127.0.0.1:46884/peers`. An `/onion3/` or `/garlic32/`
address there is a peer over Tor or I2P.

| Symptom | Cause |
|---|---|
| No onion address in the log | Tor's control port is off, or the node cannot read the cookie (add the user to `debian-tor`, or use `tor_password`). Set `level = "debug"` under `[logging]` to see each try. |
| No I2P address in the log | No SAM bridge at `i2p_sam`, or the router is still joining the network (wait a few minutes). |
| I2P or onion peers never connect | `dial_timeout_secs` too low: set 60 or more. |
| `Nostr is off: this node opens no clearnet connection ...` | An onion- or I2P-only node without `tor_proxy`: add it, or use `dial_peers`. |
| `Not announcing on Nostr: without a Tor proxy ...` | `onion_only = true` and no Tor: the relays would see your IP beside your onion or I2P address. Set `tor_proxy`, or let the node make its onion service. |

## Questions

**Is Nostr discovery private?** It is public by design. An announcement says
"a P2Pool node on this network is at this address", which the node gives to
anyone who dials it anyway. Encrypted Nostr messages (NIP-44, NIP-17
private messages, NIP-59 gift wraps) are for content meant for one reader;
an announcement is meant for every reader, so they would hide nothing. What
needs hiding is your IP from the relay, so a node with a Tor proxy that
announces no IP address reaches its relays through Tor. A node that only
reads tells its relays that it is a P2Pool node, nothing more.

**Can a relay lie?** It can drop an announcement but not forge one: each is
signed with a key derived from the node's identity. A node also checks the
peer on connecting: the Noise handshake proves the peer ID, and a node on
other rules fails it.

**Post-quantum?** Nostr signs with secp256k1 Schnorr, which a large quantum
computer could forge. A forged announcement could only point nodes at wrong
addresses; the connection's own handshake still checks the peer, and a node
dials at most 8 announced peers per lookup. Bitcoin Cash, Tor's onion
services and I2P use classical keys too today.

**Other networks?** A node's Yggdrasil address counts as routable, and
`.fn` names from Freedom Names work through a resolver that asks a Freedom
Names node ([P2P network of miners](p2p-network.md#dns-seeds)).
