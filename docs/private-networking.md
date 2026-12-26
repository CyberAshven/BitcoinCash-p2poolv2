# Private networking: Tor, I2P, Yggdrasil and Nostr

A P2Poolv2 node finds other nodes and talks to them over the internet by
default. It can also reach them over Tor, I2P and Yggdrasil, so peers never
see its IP address, and it can find peers through Nostr relays when it has no
list of its own. This page gives settings to copy for each case. The details
behind every setting are in [P2P network of miners](p2p-network.md).

All settings go in the `[network]` section of the node's `config.toml`.
Restart the node after changing them.

## What each one does

| | What it gives you | What you run |
|---|---|---|
| **Nostr** | Finds peers with no `dial_peers` and no DNS seed: reachable nodes publish their address on public Nostr relays, and a node short of peers reads them. On by default. | Nothing |
| **Tor** | Peers reach your node at an `.onion` address, even behind NAT or a firewall, and need not learn your IP. With `onlynet = ["onion"]` your node never shows its IP to anyone. | `tor` |
| **I2P** | The same over the I2P network: peers reach you at a `.b32.i2p` address (`/garlic32/...`). | `i2pd` (or Java I2P) |
| **Yggdrasil** | Peers reach your node at an IPv6 address that comes from a key (`200::/7`), even behind NAT, and do not learn your IP. The Yggdrasil peers you connect through do. | `yggdrasil` |
| **Freedom Names** | `.fn` host names in `dial_peers` and `dns_seed_hosts`, which no registrar can take away. | `freedom-names` |

You can run any mix: a node takes IPv4, IPv6, Tor, I2P and Yggdrasil peers at
once, and announces all its addresses on Nostr
([Every network at once](#7-every-network-at-once)).

## Recipes

### 1. Just mine (the default)

Set nothing. The node dials the peers in `dial_peers` and the DNS seeds, and
while it has fewer than 8 peers it asks six public Nostr relays for others.
If your node has a public IP address and port 6884 (6886 on chipnet) is
open, tell the node, so it announces itself and others can dial in:

```toml
external_address = "/ip4/203.0.113.7/tcp/6884"
```

For IPv4 and IPv6 together, give a list each:

```toml
listen_address = ["/ip4/0.0.0.0/tcp/6884", "/ip6/::/tcp/6884"]
external_address = ["/ip4/203.0.113.7/tcp/6884", "/ip6/2001:db8::7/tcp/6884"]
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

### 6. Add Yggdrasil

[Yggdrasil](https://yggdrasil-network.github.io/) gives the computer an IPv6
address that works behind NAT. On Debian 13 or Ubuntu 26.04:

```sh
sudo apt install yggdrasil
sudo sh -c 'yggdrasil -genconf > /etc/yggdrasil/yggdrasil.conf'
sudo chown root:yggdrasil /etc/yggdrasil/yggdrasil.conf
sudo chmod 640 /etc/yggdrasil/yggdrasil.conf   # it holds your private key
```

In that file, name two or three
[public peers](https://github.com/yggdrasil-network/public-peers) near you,
which carry your traffic into the network, and give the interface a name, so
that the firewall rules below can use it:

```
Peers: ["tls://peer-one.example.org:443", "tls://peer-two.example.net:443"]
IfName: ygg0
```

Yggdrasil has no firewall of its own. Without one, every computer on it
reaches each program of yours that listens on IPv6, so let only the P2P port
in (6886 on chipnet). These rules concern Yggdrasil alone and leave every
other network of the computer as it is. They load before Yggdrasil starts,
and it does not start without them. They judge a packet before Docker forwards
it to a container, so the ports Docker publishes stay closed too:

```sh
sudo tee /etc/yggdrasil/firewall.nft > /dev/null <<'END'
table inet yggdrasil
delete table inet yggdrasil
table inet yggdrasil {
  chain incoming {
    type filter hook prerouting priority dstnat - 10; policy accept;
    iifname != "ygg0" accept
    ct state established,related accept
    icmpv6 type echo-request accept
    tcp dport 6884 accept
    drop
  }
}
END
printf '[Service]\nExecStartPre=+/usr/sbin/nft -f /etc/yggdrasil/firewall.nft\n' |
  sudo systemctl edit --stdin yggdrasil
sudo systemctl enable --now yggdrasil
```

If the computer already has a firewall that drops what it has no rule for,
such as `ufw` when it is enabled, open the P2P port in that one too:
`sudo ufw allow in on ygg0 to any port 6884 proto tcp`.

Then have the node listen on IPv6 too, in `config.toml`:

```toml
listen_address = ["/ip4/0.0.0.0/tcp/6884", "/ip6/::/tcp/6884"]
```

There is no other setting: the node sees that the computer is on Yggdrasil,
dials the Yggdrasil addresses of peers, and announces its own to peers, and on
Nostr through Tor (recipe 2) or beside an IP address in `external_address`.
Every program on the computer has the same Yggdrasil address, so it links your
pool node to whatever else you run there.

For a node that opens no other connection, listen on the Yggdrasil address
alone, which `sudo yggdrasil -useconffile /etc/yggdrasil/yggdrasil.conf
-address` prints:

```toml
listen_address = "/ip6/200:1234:5678:9abc:def0:1234:5678:9abc/tcp/6884"
onlynet = ["yggdrasil"]
```

Yggdrasil must run before such a node starts. The node reaches Nostr relays
only with a `tor_proxy`; without one, give it Yggdrasil peers in `dial_peers`.

### 7. Every network at once

Set up Tor's control port (recipe 2), an I2P router (4) and Yggdrasil (6),
then:

```toml
listen_address = ["/ip4/0.0.0.0/tcp/6884", "/ip6/::/tcp/6884"]
i2p_sam = "127.0.0.1:7656"
dial_timeout_secs = 60
```

The node has one identity and an address on each network. It announces all of
them, dials a peer at all the addresses it can reach at once, and keeps the
first connection, so it finds peers while any one of the networks works. A
network that is not there is left out, and joins when its router comes up.

This is for reach, not for hiding: whoever sees the list knows that the IP,
onion, I2P and Yggdrasil addresses are one node. To hide the IP use recipe 3
or 5.

### 8. Freedom Names

[Freedom Names](https://github.com/FreedomNames/FreedomNames) gives host names
in `.fn` that belong to whoever has their key. With its program running on the
same computer, its DNS server answers on port 8053:

```toml
freedom_names_dns = "127.0.0.1:8053"
dial_peers = ["/dns/pool.<key>.fn/tcp/6884"]
```

Only `.fn` names are looked up there, and `/etc/resolv.conf` stays as it is.
`dns_seed_hosts` takes `.fn` names too. It replaces the seeds built into the
node, by name and by address; `fixed_seeds = true` keeps the addresses.

To give your own node a name, which others then list in their `dial_peers`:

```sh
freedom-names freedom keygen pool
freedom-names freedom set pool A 203.0.113.7      # or AAAA and an IPv6 or Yggdrasil address
freedom-names freedom publish pool
```

The key in `~/.freedom/keys` is the name: keep a copy. A published record
lapses after 7 days, so publish it again before then, also when the address
stays the same.

### 9. Your own Nostr relays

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
| `This host is on Yggdrasil: the node dials Yggdrasil peers too` | The computer has a Yggdrasil address |
| `This node is reachable over Yggdrasil at /ip6/2...` | The node listens on it and announces it |
| `Added routable listen address as external: ...` | The computer has a public IP address, which the node announces |
| `Announcing ... on 6 Nostr relays` / `Announced this node on N of 6 Nostr relays` | Nostr announcements go out |
| `N peers connected, asking 6 Nostr relays for more` / `Dialing N peers announced on Nostr` | Nostr lookups |

The API lists connected peers and the address each came in on:
`curl -s http://127.0.0.1:46884/peers`. An `/onion3/` or `/garlic32/`
address there is a peer over Tor or I2P, and an `/ip6/` address whose first
block has three digits, such as `/ip6/201:...`, one over Yggdrasil.

| Symptom | Cause |
|---|---|
| No onion address in the log | Tor's control port is off, or the node cannot read the cookie (add the user to `debian-tor`, or use `tor_password`). Set `level = "debug"` under `[logging]` to see each try. |
| No I2P address in the log | No SAM bridge at `i2p_sam`, or the router is still joining the network (wait a few minutes). |
| No Yggdrasil address in the log | The node does not listen on IPv6 (recipe 6), Yggdrasil is not running (`ip -6 addr show dev ygg0` shows its address), or `onion_only`, `proxy_clearnet` or an `onlynet` without `"yggdrasil"` leaves it out. |
| `Not listening on /ip6/..., only on IPv4` | The computer has no IPv6, or another program has the port. |
| A `.fn` peer never connects | Ask its name server: `dig @127.0.0.1 -p 8053 <name>.fn`. No answer: Freedom Names is not running, has no peers yet, or the record lapsed. |
| I2P or onion peers never connect | `dial_timeout_secs` too low: set 60 or more. |
| `Nostr is off: this node opens no clearnet connection ...` | An onion- or I2P-only node without `tor_proxy`: add it, or use `dial_peers`. |
| `Not announcing on Nostr ...` | No IP address in `external_address` and no Tor: the relays would see your IP beside your onion, I2P or Yggdrasil address. Set `tor_proxy`, let the node make its onion service (recipe 2), or list your public IP address if it is no secret. |

## Questions

**Is Nostr discovery private?** It is public by design. An announcement says
"a P2Pool node on this network is at this address", which the node gives to
anyone who dials it anyway. Encrypted Nostr messages (NIP-44, NIP-17
private messages, NIP-59 gift wraps) are for content meant for one reader;
an announcement is meant for every reader, so they would hide nothing. What
needs hiding is your IP from the relay, so a node that lists no IP address in
`external_address` announces itself only through Tor. A node that only reads
tells its relays that it is a P2Pool node, nothing more.

**Can a relay lie?** It can drop an announcement but not forge one: each is
signed with a key derived from the node's identity. A node also checks the
peer on connecting: the Noise handshake proves the peer ID, and a node on
other rules fails it.

**Post-quantum?** Nostr signs with secp256k1 Schnorr, which a large quantum
computer could forge. A forged announcement could only point nodes at wrong
addresses; the connection's own handshake still checks the peer, and a node
dials at most 8 announced peers per lookup. Bitcoin Cash, Tor's onion
services and I2P use classical keys too today.

**Does the node need Nostr or DNS?** No. A node that was connected once keeps
the peers it met in `p2p_peers.json` and dials them after a restart. A new one
without `dial_peers`, DNS or a relay dials the addresses built into it after a
minute ([Finding peers](p2p-network.md#finding-peers)).
