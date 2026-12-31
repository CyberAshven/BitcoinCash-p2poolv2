# Pool size limits

> Ported from upstream P2Poolv2's documentation:
> `architecture/pool_scalability_limits.adoc` ("Pool Size Constraints") in
> [p2poolv2/docs](https://github.com/p2poolv2/docs) at commit `623e4c1`,
> Copyright 2024-2026 P2Poolv2 Developers, MIT or Apache-2.0. Upstream's page
> is a title with no text yet; this page states the Bitcoin Cash situation.
> See the [port map](../upstream-port-map.md).

Upstream's requirement is a pool of up to a thousand nodes, each serving
thousands of ASIC miners, without running into coinbase size limits
([Requirements](../requirements.md#payouts)). Every miner with a share in the
PPLNS window is owed part of each block, so the question is how many payees a
coinbase can carry, and who has to handle that coinbase.

## What does not limit it on Bitcoin Cash

- **Block space.** Since May 2024 the block size limit follows ABLA
  ([CHIP-2023-04](https://gitlab.com/0353F40E/ebaa/-/blob/main/README.md)): a
  32 MB floor on mainnet that grows with use. BCHN also refuses blocks over
  2,000 MB (`MAX_CONSENSUS_BLOCK_SIZE` in `src/consensus/consensus.h`), a
  guard of its own rather than part of ABLA. A coinbase with a thousand P2PKH
  payouts is about 34 KB, a small part of even the floor.
- **Fees.** At BCHN's default minimum relay fee of 1 satoshi per byte, the
  space a thousand payouts take would otherwise hold about 34,000 satoshis
  of fees. Upstream's concern that block space is too expensive for many
  payouts does not hold here.

P2Poolv2 never sets block limits of its own: it takes its templates from BCHN,
which applies ABLA, and only governs what it builds itself.

## What does limit the coinbase

| Limit | Size | Kind |
|---|---|---|
| A Bitcoin Cash transaction, coinbase included | 1,000,000 bytes (`MAX_TX_SIZE` in BCHN's `src/consensus/consensus.h`, checked for coinbases too in `src/consensus/tx_check.cpp`), about 29,000 P2PKH payouts | Bitcoin Cash consensus. The 100 KB standard transaction size is BCHN's node policy (Knuth has none below 1 MB) and does not apply to a coinbase, which is never relayed alone. |
| A share body: its share transactions plus the Bitcoin Cash coinbase it carries | 1,204,800 bytes (`BCH_SHARE_BODY_SIZE_LIMIT`): a coinbase of up to 1,000,000 bytes beside 200 KiB of share transactions, so it never binds before the transaction limit above | Share-chain rule (this project's own; can be changed with a new protocol tag) |
| A coinbase in Stratum V2 messages: the extended job's prefix and suffix, Job Declaration, `SubmitSolution` to a Template Provider | 65,535 bytes per field, about 1,900 P2PKH payouts | Stratum V2 protocol. A larger coinbase is refused for that extended channel with a clear error; SV1 and SV2 standard channels keep working. A block the provider cannot take goes to BCHN over RPC instead. |
| What a Stratum V1 device accepts in `coinb1` and `coinb2` | One device measured, on 2026-12-31: an Avalon Nano 3 mines a coinbase of 6,144 bytes, about 165 payouts, and takes a job of 6,145 without an error but never mines it. Upstream reports stock Antminer firmware takes "just over a dozen outputs" (discussion [#668](https://github.com/p2poolv2/p2poolv2/discussions/668): an OCEAN block with 16 payouts in a 784-byte coinbase); P2Pool v1 warned that S9s may crash near 226 payees. OCEAN's own gateway sends each device no more than a set length: 755 bytes unless it knows the device (older Antminer stock firmware, the S19), 2,250 to an S21 and, as a careful guess, to Braiins firmware, 6,500 to a Whatsminer or Bitaxe (`src/datum_stratum.c` and `src/datum_coinbaser.c` of [datum_gateway](https://github.com/OCEAN-xyz/datum_gateway) at `64add012`). | Device firmware. Every Stratum V1 device hashes the whole coinbase, also behind an SV2 translator; Stratum V2 standard channels never see it. |
| A token covenant that checks a merge-mining proof | The covenant hashes the whole Bitcoin Cash coinbase in the VM, and a stack element is at most 10,000 bytes since May 2025 ([CHIP-2021-05 VM limits](https://upgradespecs.bitcoincashnode.org/2025-05-15-upgrade/)), so such a coinbase must stay under 10,000 bytes. | Bitcoin Cash VM limits, for shares that merge-mine tokens ([Auxiliary work proofs](../bch-auxpow.md)) |

The P2PKH counts assume 34 bytes per payout and leave room for the rest of the
coinbase; they are arithmetic, not measurements.

## The hybrid payout

Plan decision 14 ([bch-plan.md](../bch-plan.md)): a share that merge-mines
no tokens pays every payee directly within the 1,000,000-byte transaction
limit, about 29,400 P2PKH payees; a share that merge-mines tokens keeps its
coinbase within 3,072 bytes, about 79, so the token covenant can still hash
it in the VM. Past a share's limit, payees go smallest first, and the rest
go to one covenant payout tree output, whose keyless transactions pay each
of them exactly. It is a share-chain rule, carried in the protocol strings
as `payout-hybrid-t3072-f500-r1to3-z8-cov1`; the full rule is on
[Hybrid payouts on Bitcoin Cash](../architecture/bch-hybrid-payouts.md).

### A share's own limit

A device that cannot read the coinbase does not say so. The Avalon Nano 3
keeps mining its last short job, so every share it finds is late, and a pool
of such devices stands still: on 2026-12-31 the chipnet share chain stopped
for 39 minutes when a load test brought the payout list to about 240 miners.

From share version 3 on a miner names the longest coinbase its device can
read, with `max-coinbase=` in its login
([Miner options](../miner-options.md#coinbase-length)). While the coinbase is
shorter, nothing changes. Once it is longer, the node gives that miner a job
whose share sets a limit in its header
([The coinbase limit](validation.md#the-coinbase-limit-bitcoin-cash)). The
smallest payees are still paid directly as far as the limit goes, and the
others through the payout tree, which every node knows how to pay out.

Every payee is paid what it earned either way, less its part of the tree's
network fee, and waits for the tree's transactions. The fee is 34 satoshis for
its own output and an equal part of the 900 or so for the rest of the
transaction: 46 satoshis each with 75 payees in the tree (measured on regtest),
up to about 480 when there are only two. The payees there are the largest, so
the fee is a small part of their payment. Any miner may set any limit, down to
500 bytes, on a block it finds. It gains nothing by that and costs the others
that fee, as a token share does. A payment that would not stay above dust at
three times today's fee, about 700 satoshis in a large tree and 2,000 in one of
two payees, goes to the largest payee instead
([Remainder and dust](../architecture/bch-hybrid-payouts.md#35-remainder-and-dust));
the lower a limit, the sooner a small payee is in the tree.

What other stock firmware accepts over Stratum V1 is not yet measured here.

## Other limits on pool size

- **Share interval and uncles.** The share chain targets one share every 10
  seconds. A share that reaches peers late becomes an uncle, which earns 90%
  of its difficulty, so latency costs miners a little but does not lose work.
- **Small miners' variance.** A miner too small to have a share in most
  windows would be paid rarely. The band, weak shares and payout levels
  serve them ([Small miners](../small-miners.md)), and shares can be sold
  for BCH ([Selling shares](../payouts/selling-shares.md)).
- **Node resources.** Each node keeps the share headers forever (about 1 KB a
  share, 3.1 GB a year) and block bodies for about 28 days,
  mostly coinbases, which grow with the number of payees
  ([Requirements](../requirements.md#disk), [Pruning](../architecture/pruning.md)).
  Memory and CPU have not been measured.
