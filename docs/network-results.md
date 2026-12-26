# Results: one node on every network

One pool node serves peers over IPv4, IPv6, Tor, I2P and Yggdrasil at once,
and finds them in several ways. Each was run on the real network, up to
25 December 2026. Settings to copy are in
[Private networking](private-networking.md).

## Networks

| Network | Runs that worked | Connected after | Proof |
|---|---|---|---|
| IPv4 | 8 of 8 | 0.5 s | [by hand](#run-it-again), chipnet |
| IPv6 | 8 of 8 | 0.5 s | [by hand](#run-it-again), chipnet, through a NAT64 gateway |
| Tor | 11 of 11 | 6.2 s | [run](https://github.com/CyberAshven/BitcoinCash-p2poolv2/actions/runs/51768570070), [all runs](https://github.com/CyberAshven/BitcoinCash-p2poolv2/actions/workflows/tor-e2e.yml) |
| I2P | 9 of 11 | 25.6 s | [run](https://github.com/CyberAshven/BitcoinCash-p2poolv2/actions/runs/51768570068), [all runs](https://github.com/CyberAshven/BitcoinCash-p2poolv2/actions/workflows/i2p-e2e.yml) |
| Yggdrasil | 1 of 1, a new check | 0.2 s | [run](https://github.com/CyberAshven/BitcoinCash-p2poolv2/actions/runs/51768570125), [all runs](https://github.com/CyberAshven/BitcoinCash-p2poolv2/actions/workflows/yggdrasil-e2e.yml) |
| Freedom Names (`.fn`) | 1 of 1, a new check | 0.3 s | [run](https://github.com/CyberAshven/BitcoinCash-p2poolv2/actions/runs/51768570194), [all runs](https://github.com/CyberAshven/BitcoinCash-p2poolv2/actions/workflows/freedom-names-e2e.yml) |

The time runs from the start of the node that dials until it is connected: the
median of the runs by hand, or that of the linked run. In the two I2P runs that
failed, the I2P router did not come up, once for a folder it could not write
to and once because no server gave it a first list of routers. No pool node was
started.

The runs on GitHub show more than a connection:

- **Nothing went another way.** Firewall counters show that the dialing node
  sent its packets over Tor, I2P or Yggdrasil alone and asked no DNS server.
- **Tor and I2P addresses stay.** After a restart the node has the same
  address, and its peer is back after 14 s (Tor) and 129 s (I2P).
- **Yggdrasil may stop.** The nodes have the same share chain again 13 s after
  it comes back.
- **A `.fn` name needs no single server.** The name server that published it is
  off, and another one answers.

## Finding peers

Each way alone on chipnet, with all the others off:

| Way | First peer after | Runs that worked |
|---|---|---|
| DNS seed | 0.5 s | 19 of 19 |
| Peers saved from the last run | 0.7 s | 11 of 11 |
| Another peer, which tells of its own | 1.1 s | 3 of 3 |
| Nostr, asked through Tor | 15.6 s | 3 of 3 |
| Address built into the node | 60.7 s, as it waits a minute for the other ways | 3 of 3 |
| All off | no peer, as it should be | 3 of 3 |

The six Nostr relays built into the node have different operators. Each took an
announcement and gave it back, and five of them did so through Tor too.

## All at once

One chipnet node listened on IPv4 and IPv6, had a Tor and an I2P address, and
announced itself on Nostr through Tor after 15 s. A peer that connected to it
was told its Tor address and none of the IP addresses it listens on. Three
runs, each the same.

A chipnet pool in daily use was visited at its Tor address after 14.8 s, at its
I2P address after 52 s and at its Yggdrasil address after 1.7 s, once the
visitor's Yggdrasil had found the way there (5.2 s). A node that had only Nostr,
and asked the relays through Tor, found that pool after 15.3 s. Another program
on the pool's computer listens on IPv6 too: with the firewall of
[recipe 6](private-networking.md#6-add-yggdrasil) its port did not answer from
Yggdrasil.

## Not tested

- Mainnet: no share chain runs there yet.
- A visitor from the internet over IPv6 without a gateway.
- Many peers or miners at once over Tor, I2P or Yggdrasil. These runs had two
  or three nodes.
- Connections kept for days. These runs took minutes.

## Run it again

<details>
<summary>The checks on GitHub</summary>

They run for every change to that part of the code, and every week once they
are on `main`. To start one, open "all runs" above and press "Run workflow",
or:

```sh
gh workflow run tor-e2e.yml   # i2p-e2e.yml, yggdrasil-e2e.yml, freedom-names-e2e.yml, nostr-e2e.yml
```

The runs linked above used build `92500170`.

</details>

<details>
<summary>By hand on chipnet</summary>

Give a chipnet node an empty folder, no `dial_peers`, and these lines under
`[network]`:

| Way | Settings |
|---|---|
| DNS seed, any network | `fixed_seeds = false`, `nostr_relays = []` |
| DNS seed over IPv4 or IPv6 alone | the same and `onlynet = ["ipv4"]` or `["ipv6"]` |
| Peers saved from the last run | `dns_seed = false`, `fixed_seeds = false`, `nostr_relays = []`, in the folder of a run before |
| Another peer | the same, in an empty folder, with that one peer in `dial_peers` |
| Nostr, asked through Tor | `dns_seed = false`, `fixed_seeds = false`, `tor_proxy = "127.0.0.1:9050"` |
| Address built into the node | `dns_seed = false`, `fixed_seeds = true`, `nostr_relays = []` |

The time runs from `Node started` in the log until
`curl -s http://127.0.0.1:46884/peers` shows a peer. The public seed node has
an IPv4 address only, so IPv6 needs a network with DNS64 and NAT64. These runs
used build `4e68ba6a`, and the visits over Yggdrasil and Nostr `39c3b798`.

To check that the built-in relays still take an announcement and give it back,
with Tor on its default port 9050:

```sh
cargo nextest run -p p2poolv2_lib --run-ignored only live_relays
```

</details>
