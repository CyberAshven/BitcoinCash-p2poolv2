# Adapter: Miningcore

> Beside a node: read [Before you start](#before-you-start). Native peer:
> the whole page, after the [spec sections](../README.md#milestones).
> [Find your page](../README.md#find-your-page).

Scope: where each part of the share chain fits in
[Miningcore](https://github.com/oliverw/miningcore), the C# pool, for an
operator who wants an existing Miningcore pool to join the share chain
natively. It maps the specification in [../spec](../spec) onto Miningcore's
classes; it does not repeat the rules.

Miningcore references are to `oliverw/miningcore` at `master`
(`a553f62301`). Paths are under `src/Miningcore/`.

## Before you start

- The upstream repository is archived (read-only since 2023). Work in your
  own fork.
- A modified fork, or a closed one, and how a pool keeps up when the
  share-chain rules change: [Keeping up with rule changes](../README.md#keeping-up-with-rule-changes)
  and [Private and modified forks](../README.md#private-and-modified-forks).
  Beside a node, a rule change is a node upgrade; your pool's code does not
  change.
- It targets `net6.0` (`Miningcore.csproj`), which is out of support. Move
  the fork to a supported .NET first, as a separate change.
- It is MIT licensed. This fork, as distributed, is AGPL-3.0; files from
  upstream P2Poolv2 keep their MIT OR Apache-2.0 notices (see the License
  section of the repository README).
- Joining natively is the large option. Running a P2Poolv2 node beside
  Miningcore and connecting to it over Stratum V2 is much smaller; see
  [../README.md](../README.md#two-ways-to-join). On that route Miningcore's
  Stratum V2 client MUST implement the extensions of its role: `0x0001` and
  `0x4D4D` on every Mining connection, `0x0002` when machines share a
  channel, and, if it declares its own jobs, `0x5052`, plus `0x4C54` in
  Full-Template mode ([../bch-sv2-extensions.md](../bch-sv2-extensions.md)).

## What changes and what stays

| Miningcore part | With the share chain |
|---|---|
| Stratum server, vardiff, banning (`Stratum/`, `VarDiff/`, `Banning/`) | Unchanged. These are local policy ([09](../spec/09-limits-and-anti-spam.md#3-your-stratum-server-local-policy)). |
| Block templates from BCHN (`BitcoinJobManagerBase`) | Unchanged source. Jobs are also rebuilt when the share chain tip changes. |
| Coinbase construction (`BitcoinJob`) | Replaced: outputs, scriptSig, sequence and lock time follow [06](../spec/06-coinbase-and-commitments.md). |
| Share validation (`BitcoinJob.ProcessShareInternal`) | Extended: a hash meeting the share or weak target becomes a share chain share. |
| Share recording and statistics (`Mining/ShareRecorder.cs`) | Unchanged; stratum shares still feed hashrate and statistics. |
| Payments (`Payments/`) | Off for share chain pools. Miners are paid in the coinbase; Miningcore's balances would pay them twice. |
| New: share chain peer | A hosted service that owns the P2P connections, the share store, sync, validation and the PPLNS window ([01](../spec/01-transport-and-handshake.md) to [08](../spec/08-sync-and-relay.md)). |

## 1. The share chain service

Add a long-running service that implements milestones M0 and M1 of
[../README.md](../README.md#milestones): it connects to peers, syncs,
validates and keeps the best tip and the PPLNS window.

- Register it like `ShareRelay`: a `BackgroundService` in
  `AutofacModule.Load` and in `Program.ConfigureBackgroundServices`.
- Expose to the rest of Miningcore:
  - the current best tip and its share target, weak target and difficulty
    band ([04](../spec/04-difficulty.md));
  - the coinbase outputs for the next share
    ([06](../spec/06-coinbase-and-commitments.md),
    [07](../spec/07-pplns-accounting.md));
  - an observable that fires when the tip changes;
  - with each job, a snapshot of every share-chain input its coinbase
    commits to (the parent, uncles, targets and band, weak fields, time
    range), so that a submission for an older job builds its share from
    that job's snapshot, never from the current tip. A share built on the
    current tip would not match the commitment in the coinbase the miner
    hashed;
  - a method that takes a solved share and stores and relays it
    ([08](../spec/08-sync-and-relay.md)).
- The transport is libp2p with Noise and yamux
  ([01](../spec/01-transport-and-handshake.md)). If no suitable libp2p
  implementation exists for your .NET version, the peer MAY run as a
  separate local process in another language, with Miningcore talking to it
  over a local interface. It is still your implementation of this
  specification; it only lives outside the Miningcore process.

## 2. Jobs and the coinbase

Files: `Blockchain/Bitcoin/BitcoinJob.cs`, `BitcoinJobManager.cs`,
`BitcoinJobManagerBase.cs`, `BitcoinPool.cs`.

- `BitcoinJob.CreateOutputTransaction()` (protected virtual) adds optional
  coin-specific outputs and then pays the rest to the pool address. For the
  share chain, replace it entirely: the output list, its order, the padding
  output and the final commitment output are fixed by
  [06](../spec/06-coinbase-and-commitments.md). Do not append share chain
  outputs to Miningcore's list.
- `BitcoinJob.BuildCoinbase()` and `GenerateScriptSigInitial()` (protected
  virtual) build coinb1 and coinb2. Override them for the scriptSig layout,
  coinbase tag, sequence, version and lock time of
  [06](../spec/06-coinbase-and-commitments.md).
- Extranonce: Miningcore reserves 8 bytes (`BitcoinConstants.ExtranoncePlaceHolderLength`),
  4 for extranonce1 and 4 for extranonce2. Use the extranonce size and
  position [06](../spec/06-coinbase-and-commitments.md) requires, and change
  `BitcoinExtraNonceProvider` to match.
- Per-miner coinbase: the share commitment covers the miner's payout
  address and share owner ([06](../spec/06-coinbase-and-commitments.md)), so
  coinb2 differs between miners. Miningcore builds one coinb2 per job for
  every connection (`jobParams` in `BitcoinJob.Init`); it MUST build one per
  distinct set of per-miner commitment fields (the payout address, the
  share owner and the payout level, fields 16, 17 and 12 of
  [06](../spec/06-coinbase-and-commitments.md) section 7), and send each
  connection the job for its own set. Two miners with one payout address
  but different share owners need different coinb2.
- `BitcoinJobManager.CreateJob()` is private and returns `new()`. Change it
  (or subclass `BitcoinJobManagerBase<TJob>` and update the
  `ctx.Resolve<BitcoinJobManager>` call in `BitcoinPool.SetupJobManager`) to
  create your job type.
- `BitcoinJobManagerBase.SetupJobUpdates()` (protected virtual) merges the
  job refresh triggers. Add the share chain tip observable, with
  `Force = true`, so miners switch to the new parent within one job update.
- Addresses: miners log in with a CashAddr. Convert with
  `BitcoinUtils.BCashAddressToDestination(address, network)`. Do not use
  `BitcoinJobManagerBase.AddressToDestination`: in the `BCash` branch it
  decodes the pool's address and ignores its argument.

## 3. Submissions

File: `Blockchain/Bitcoin/BitcoinJob.cs`.

- `ProcessShareInternal()` (protected virtual) serializes the coinbase,
  hashes the header and computes the achieved difficulty, then keeps only
  the session difficulty in `Share.Difficulty`. Override it to keep the
  header hash, the full 80-byte header, the coinbase and the job's merkle
  branch.
- `ProcessShareInternal` rejects a non-block submission below the session
  difficulty before it returns. A hash that meets the share or weak target
  but sits below the session difficulty therefore never reaches the tier
  sort. Two changes are both required:
  - cap the vardiff ceiling so each miner's session difficulty stays at or
    below the chain target of its jobs
    ([09](../spec/09-limits-and-anti-spam.md), section 3); a miner never
    submits hashes below its session difficulty, so nothing else recovers
    them;
  - sort the tiers before that rejection, so a submitted hash that meets a
    chain target is kept even when it falls below the session difficulty
    (for example just after a difficulty change).
- Sort each submission that passes by the tiers in
  [09](../spec/09-limits-and-anti-spam.md#1-two-kinds-of-share):
  - header hash meets the Bitcoin Cash target: submit the block as now
    (`SubmitBlockAsync`), and also hand it to the share chain service;
  - meets the share target: build the share
    ([03](../spec/03-share-format.md)) and hand it to the service;
  - meets the weak target on a job at the minimum: build a weak share
    ([03](../spec/03-share-format.md), milestone M3);
  - otherwise: a stratum share only, recorded as now.
- Duplicate and stale checks stay as they are (`BitcoinJob.RegisterSubmit`,
  job lookup in `BitcoinJobManager.SubmitShareAsync`).

## 4. Payments

- Turn payment processing off for share chain pools
  (`paymentProcessing.enabled: false` in the pool). Miners are paid by the
  coinbase outputs of every block the share chain finds; crediting
  Miningcore balances too would pay them twice.
- `rewardRecipients` (the pool fee in Miningcore) credits balances and has
  no effect without payment processing. Take the pool fee through the
  share's fee fields instead ([06](../spec/06-coinbase-and-commitments.md),
  [07](../spec/07-pplns-accounting.md)); it is capped at 10%.
- `PPS` and `PPBS` exist in Miningcore's `PayoutScheme` enum but have no
  implementation; do not select them.

## 5. Configuration

Pool-level options live in `BitcoinPoolConfigExtra`, read with
`SafeExtensionDataAs<T>()`. Add a `p2poolv2` object there. A sketch of a
chipnet pool (the `p2poolv2` keys are your fork's to define):

```json
{
  "id": "bch-sharechain",
  "enabled": true,
  "coin": "bitcoin-cash",
  "address": "bchtest:q...",
  "addressType": "BCash",
  "blockRefreshInterval": 500,
  "jobRebroadcastTimeout": 10,
  "ports": {
    "3333": {
      "listenAddress": "0.0.0.0",
      "difficulty": 8,
      "varDiff": { "minDiff": 4, "targetTime": 5, "retargetTime": 90, "variancePercent": 30 }
    }
  },
  "daemons": [
    { "host": "127.0.0.1", "port": 48334, "user": "user", "password": "password",
      "zmqBlockNotifySocket": "tcp://127.0.0.1:28332" }
  ],
  "paymentProcessing": { "enabled": false },
  "p2poolv2": {
    "network": "chipnet",
    "listen": "/ip4/0.0.0.0/tcp/6886",
    "dialPeers": [],
    "dataDir": "/var/lib/miningcore/sharechain",
    "feeAddress": "bchtest:q...",
    "feePercent": 1.0
  }
}
```

The chipnet P2P port 6886 and mainnet port 6884 come from
[01](../spec/01-transport-and-handshake.md). The BCHN RPC port is your
node's. Miningcore has no Bitcoin Cash example configuration; the
`"addressType": "BCash"` spelling relies on Newtonsoft's enum parsing.

## 6. Checklist

- [ ] Fork builds on a supported .NET, tests pass.
- [ ] Share chain service syncs chipnet and agrees with a reference node on
      the best tip (M0, M1).
- [ ] Coinbase built by the fork equals, byte for byte, the coinbase a
      reference node rebuilds for the same parent and miner (M2).
- [ ] A share mined through the fork is accepted by a reference node, and
      the miner appears in the reference node's next coinbase outputs.
- [ ] Payment processing is off; pool fee comes from the share's fee
      fields.
- [ ] Jobs refresh on a new share chain tip.
- [ ] Limits in [09](../spec/09-limits-and-anti-spam.md#4-peer-limits-what-a-compatible-peer-must-enforce)
      enforced (M4).
- [ ] With Stratum V2, merge-mined CashTokens or a Template Provider: the
      [SV2 extensions](../conformance.md#bch-sv2-extensions) checks.
- [ ] [../conformance.md](../conformance.md) complete.
