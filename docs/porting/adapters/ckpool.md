# Adapter: CKPool

> Beside a node: read [Before you start](#before-you-start) and
> [section 8](#8-the-alternative-ckpool-beside-a-node). Native peer: the
> whole page, after the [spec sections](../README.md#milestones).
> [Find your page](../README.md#find-your-page).

Scope: where each part of the share chain fits in CKPool, the C pool, for
an operator who wants a CKPool-based Bitcoin Cash pool to join the share
chain natively. It maps the specification in [../spec](../spec) onto
CKPool's functions; it does not repeat the rules.

CKPool references are to the Bitcoin Cash fork
[skaisser/ckpool](https://github.com/skaisser/ckpool) (its README calls it
EloPool) at commit `11692101`. Paths are under `src/`. Other CKPool forks
share most function names; check the lines against your own tree.

## Before you start

- A modified fork, or a closed one, and how a pool keeps up when the
  share-chain rules change: [Keeping up with rule changes](../README.md#keeping-up-with-rule-changes)
  and [Private and modified forks](../README.md#private-and-modified-forks).
  Beside a node, a rule change is a node upgrade; your pool's code does not
  change.
- CKPool is GPLv3 (`COPYING`, and the header of every source file). Code
  you add inside CKPool, and any library you link into it, become part of a
  GPLv3 program: whoever distributes the binary must offer its source under
  GPLv3. MIT and Apache-2.0 libraries can be linked. A share chain peer that
  runs as a separate process and talks to CKPool over a socket is normally a
  separate program and keeps its own license. GPLv3 asks nothing of a pool
  that is run but not distributed. If the peer reuses code from this
  repository, see the License section of [../../../README.md](../../../README.md):
  the fork as distributed is AGPL-3.0, upstream P2Poolv2 files are MIT or
  Apache-2.0.
- Process model. The README describes CKPool as multi-process, but in this
  tree the generator, stratifier and connector are threads of one process:
  `prepare_child` (`ckpool.c:1543`) opens a unix socket for each and starts
  it with `create_pthread`, called for all three at `ckpool.c:1913` to
  `1915`.
  - Each has a unix socket in `socket_dir`, by default `/tmp/<name>/`
    (`ckpool.c:1740`), named after it (`name_process_sockname`,
    `ckpool.c:1021`): `generator`, `stratifier`, `connector`, and
    `listener` for the main thread.
  - A message is a 4-byte little-endian length and the payload, one
    connection per message (`_recv_unix_msg`, `libckpool.c:1042`;
    `unix_receiver`, `ckpool.c:271`). Payloads are text commands such as
    `update`, or JSON when they start with `{` (`stratum_loop`,
    `stratifier.c:4543`).
  - Inside the stratifier, work runs on message queues (`create_ckmsgq`,
    `ckpool.c:182`): one `updater` thread builds jobs, and `sprocessor`
    threads (half the CPU count, `stratifier.c:8786`) check submissions
    concurrently.
- Modes. CKPool has pool mode (default: the whole coinbase pays
  `btcaddress`), solo mode (`-B`, `btcsolo`: each user's coinbase pays that
  user), and proxy, passthrough, node, redirector and trusted-remote modes
  for its own multi-server setups (`long_options`, `ckpool.c:1553`). A share
  chain build uses none of these as they are; see sections 2 and 5.
- This fork has no Stratum V2: no SV2 framing, Noise or Job Declaration
  code anywhere in `src/`.
- Joining natively is the large option. Running a P2Poolv2 node beside
  CKPool is much smaller; see [section 8](#8-the-alternative-ckpool-beside-a-node)
  and [../README.md](../README.md#two-ways-to-join).

## What changes and what stays

| CKPool part | With the share chain |
|---|---|
| Connector: sockets, line reading, 1024-byte line cap (`connector.c`) | Unchanged. |
| Template source: `getblocktemplate` (`gen_gbtbase`, `bitcoin.c:141`; `generator_getbase`, `generator.c:880`) | Unchanged source. Jobs are also rebuilt when the share chain tip changes. |
| Coinbase construction (`generate_coinbase`, `__generate_userwb`) | Replaced: scriptSig, outputs, output order, sequence and lock time follow [06](../spec/06-coinbase-and-commitments.md). |
| Per-user coinb2 (solo mode's `userwbs`) | Reused for every miner, without solo payouts. |
| Submit path (`parse_submit`, `submission_diff`) | Extended: a hash meeting the share or weak target becomes a share chain share. |
| Block submit (`test_blocksolve`, `process_block`, `local_block_submit`) | Kept; buffers resized; the block is also a share. |
| Vardiff (`add_submit`), banning of invalid streaks | Unchanged, local policy ([09](../spec/09-limits-and-anti-spam.md#3-your-stratum-server-local-policy)); the cap moves from network to share difficulty. |
| Pool mode payout to `btcaddress`, `poolfee`, `donation`, share logs used for off-chain payouts | Off. Miners are paid in the coinbase. |
| Address checks (`validate_address`, `cashaddr_decode_simple`) | Fixed: checksum and network prefix. |
| New: share chain peer | A process or thread that owns the P2P connections, the share store, sync, validation and the PPLNS window ([01](../spec/01-transport-and-handshake.md) to [08](../spec/08-sync-and-relay.md)). |

## 1. The share chain peer

Build the peer first, and have it reach milestones M0 and M1 of
[../README.md](../README.md#milestones) before CKPool is changed at all. It
connects to peers, syncs, validates, and keeps the best tip and the PPLNS
window.

Two placements:

- **Separate process (recommended).** The peer runs beside CKPool and
  talks to it over a unix socket in `socket_dir`, in CKPool's own message
  format (length-prefixed, one connection per message, JSON payloads). It
  can be written in any language, which is what makes libp2p practical
  (section 7). It keeps its own license and its own crash domain.
- **Fourth thread inside CKPool.** Add a `sharechain` `proc_instance_t`
  started with `prepare_child` next to the other three. It gets a socket
  and a receiver thread for free. Any library it links is under GPLv3
  terms, and a fault in it takes the pool down.

Either way the peer and the stratifier exchange three messages:

| Direction | Message | Content |
|---|---|---|
| Stratifier to peer | job request | The template fields and the per-miner inputs that [06](../spec/06-coinbase-and-commitments.md) says the outputs and the commitment depend on (the template's coinbase value and the miner's payout address and share owner among them). The answer is the share chain context for the job: parent, uncles, share target, weak target, band, and the coinbase outputs for that miner ([04](../spec/04-difficulty.md), [06](../spec/06-coinbase-and-commitments.md), [07](../spec/07-pplns-accounting.md)). |
| Stratifier to peer | share | The 80-byte header, the coinbase, the merkle branch, the job's context id, and which tier the hash met ([03](../spec/03-share-format.md)). |
| Peer to stratifier | tip changed | A text command on the `stratifier` socket (section 4). |

The unix socket reader accepts any length up to 2 GiB and allocates it
before reading (`libckpool.c:1062`). That is acceptable for a local socket
owned by CKPool's group (`ckpool.c:1033`). It MUST NOT be reused for P2P
input; peer messages are checked against the limits of
[09](../spec/09-limits-and-anti-spam.md#4-peer-limits-what-a-compatible-peer-must-enforce)
before anything is allocated.

New settings go in `parse_config` (`ckpool.c:1431`), for example the peer's
socket path, the network, the fee address and fee. The keys are the
fork's to define. The P2P ports come from
[01](../spec/01-transport-and-handshake.md).

## 2. Jobs and the coinbase

Files: `stratifier.c`, `stratifier.h` (`workbase_t`), `libckpool.c`.

How CKPool builds a job today:

- `block_update` (`stratifier.c:1496`) runs on the `updater` queue. It
  fetches a template with `generator_getbase`, calls `generate_coinbase`,
  then `add_base`, then sends `mining.notify`.
- `generate_coinbase` (`stratifier.c:529`) writes coinb1: the fixed
  transaction header, then a scriptSig of height, the template's
  `coinbaseaux` flags, a timestamp, a nanosecond randomiser and the push
  length of extranonce1 plus extranonce2. Coinb2 starts with the rest of
  the scriptSig (the `btcsig` tag), then the sequence, the output count
  and the first output value;
  coinb3 holds the fee or donation output, a witness commitment output if
  the template has one, and the lock time. In pool mode the pool address
  and coinb3 are appended to coinb2 (`stratifier.c:667`). In solo mode
  coinb3 is kept and `__generate_userwb` (`stratifier.c:1016`) builds one
  coinb2 per user: base coinb2, that user's output script, coinb3.
- `__user_notify` (`stratifier.c:6517`) and `stratum_broadcast_updates`
  (`stratifier.c:6547`) send each client the coinb2 of its own user;
  `__user_coinb2` (`stratifier.c:5955`) picks it again when a submission
  is checked.

What changes:

- Replace the output list. The outputs, their order, the padding output
  and the final commitment output are fixed by
  [06](../spec/06-coinbase-and-commitments.md); the values come from the
  PPLNS window of [07](../spec/07-pplns-accounting.md). Do not keep
  CKPool's pool address, fee, donation or witness outputs in front of them
  or after them: a peer refuses any extra output.
- Replace the scriptSig and the extranonce position with the layout of
  [06](../spec/06-coinbase-and-commitments.md). CKPool's flags, timestamp,
  randomiser and `btcsig` placement are its own. The extranonce sizes
  (`nonce1length`, default 4; `nonce2length`, default 8; `ckpool.c:1782`)
  MUST give the lengths 06 requires.
- Per-miner coinb2. The share commitment covers the miner's payout address
  and share owner ([06](../spec/06-coinbase-and-commitments.md)), so coinb2
  differs between miners. Reuse the solo-mode path (`userwbs`,
  `__generate_userwb`, `__user_notify`, `stratum_broadcast_updates`,
  `__user_coinb2`) for every miner, but key each coinb2 by everything the
  commitment and outputs depend on for that miner, not by username alone.
  The path is switched on by `ckp->btcsolo` in `add_base`
  (`stratifier.c:1136`), `block_update` (`stratifier.c:1543`),
  `__user_coinb2` (`stratifier.c:5960`), `parse_authorise`
  (`stratifier.c:5674`) and `update_client` (`stratifier.c:6589`); a share
  chain mode needs its own flag at each of those.
- Keep the share chain context on the job. Add to `workbase_t` the context
  the peer returned: parent, uncles, share target, weak target, and whether
  the share target is at the floor. CKPool keeps old workbases for 10
  minutes (`add_base`, `stratifier.c:1121`) and accepts submissions on them
  until the Bitcoin Cash block changes, so a share MUST be built from the
  context of the submission's own job, never from the current tip.
- Integer values only. `generate_coinbase` computes the fee and donation in
  `double` (`stratifier.c:607`, `614`). Every output value MUST be computed
  in integers exactly as [07](../spec/07-pplns-accounting.md) does, or the
  coinbase differs from the one peers rebuild.
- Buffer sizes. A share coinbase can hold many outputs, up to the coinbase
  limit in [09](../spec/09-limits-and-anti-spam.md#41-before-buffering-or-relaying-a-received-share).
  CKPool's buffers assume a few outputs, and each of these MUST be sized
  from the coinbase actually built:
  - `wb->coinb1bin`, 128 bytes, and `wb->coinb2bin`, 512 bytes
    (`stratifier.c:539`, `578`);
  - `coinbase = alloca(1024)` in `submission_diff` (`stratifier.c:5991`);
  - `hexcoinbase[1024]` in `process_block`, and `gbt_block`, allocated at
    1024 bytes and filled with `strcat` before it is grown
    (`stratifier.c:2068`, `2074`).
- Addresses. Miners log in with a CashAddr. `cashaddr_decode_simple`
  (`cashaddr_simple.c:79`) does not verify the checksum (`polymod`,
  `cashaddr_simple.c:30`, is never called), and `validate_address`
  (`bitcoin.c:35`) accepts any of `bitcoincash:`, `bchtest:` and `bchreg:`
  on any network. Both MUST be fixed before a payout address goes into a
  share: verify the checksum and require the prefix of the pool's network.
  The username is the text before the first `.` or `_`
  (`generate_user`, `stratifier.c:5432`). The share address and other
  options of [../../miner-options.md](../../miner-options.md#options) have
  to be parsed from the password, which `parse_authorise` keeps only up to
  64 characters (`stratifier.c:5610`); parse them before it truncates.
- Keep the one-time coinbase check (`generator_checktxn`,
  `stratifier.c:695`) as a startup sanity test of the new layout. It only
  checks that the node can decode the transaction.

## 3. Submissions

Files: `stratifier.c`, `libckpool.c`.

- `parse_submit` (`stratifier.c:6136`) checks the parameters, finds the
  workbase, marks the submission stale if the Bitcoin Cash block changed
  since its job (`stratifier.c:6264`), checks ntime, and then
  `new_share` (`stratifier.c:6328`) rejects duplicates.
- `submission_diff` (`stratifier.c:5976`) rebuilds the coinbase, the merkle
  root and the 80-byte header, hashes it, and converts the hash to a
  `double` difficulty (`diff_from_target`, `stratifier.c:6045`). It calls
  `test_blocksolve` (`stratifier.c:5882`) before the stale, ntime and
  duplicate checks.
- `test_blocksolve` submits anything at or above 99.9% of the network
  difficulty (`stratifier.c:5897`), using `process_block` and
  `local_block_submit` (`stratifier.c:2063`, `2100`), which calls
  `generator_submitblock` (`generator.c:348`) and then `submit_block`
  (`bitcoin.c:336`). BCHN makes the exact check. Keep this path.

Add the tiers of
[09](../spec/09-limits-and-anti-spam.md#1-two-kinds-of-share) in
`parse_submit`, for every submission that is not invalid, before the
`sdiff >= ckp->mindiff` gate that guards `new_share`
(`stratifier.c:6327`): a hash that meets a share-chain target but sits below
`mindiff` never reaches `new_share`, so sorting after it would drop it.
Sorting first does not make a miner submit hashes below its session
difficulty, so the session ceiling below is required as well.

- Keep the header, coinbase and merkle branch. `submission_diff` has all
  three (`data`/`swap`, `coinbase`, `wb->merklebin`) but returns only the
  hash and difficulty; return the rest as well.
- Compare the hash with the job's share target and weak target as 256-bit
  integers ([04](../spec/04-difficulty.md)), never through a `double`
  difficulty. `fulltest` (`libckpool.c:1872`) does this compare for
  little-endian 32-byte values.
- Sort into the tiers:
  - meets the Bitcoin Cash target: the block goes to BCHN as now, and the
    submission is also handed to the peer as a share;
  - meets the share target: build the share
    ([03](../spec/03-share-format.md)) and hand it to the peer;
  - meets the weak target on a job whose share target is at the floor:
    build a weak share ([03](../spec/03-share-format.md), milestone M3);
  - otherwise: a stratum share only, recorded as now.
- Hand-off is concurrent: `parse_submit` runs on several `sprocessor`
  threads. Queue shares to the peer through a bounded `ckmsgq` rather than
  calling it inline.
- Time. `parse_submit` accepts ntime up to 7000 s past the job's
  (`stratifier.c:6299`). Peers reject a share more than 120 s in the future
  ([09](../spec/09-limits-and-anti-spam.md#41-before-buffering-or-relaying-a-received-share));
  check the timestamp rules of [05](../spec/05-validation.md) before a
  submission becomes a share.
- Staleness. CKPool's stale flag is about the Bitcoin Cash block only.
  Work on an earlier share chain parent is not stale for Bitcoin Cash;
  what it becomes is decided by [05](../spec/05-validation.md) and
  [07](../spec/07-pplns-accounting.md).
- This fork accepts submissions below the session difficulty down to
  `mindiff` (`stratifier.c:6327`). The tiers depend only on the hash, so
  they MUST be sorted before that gate (above). Keep each miner's session
  difficulty at or below the chain target of its jobs
  ([09](../spec/09-limits-and-anti-spam.md), section 3), or hashes that meet
  it are never submitted.

## 4. Share chain tip changes

- CKPool rebuilds work in three ways: the `update` command on the
  stratifier socket (`stratum_loop`, `stratifier.c:4662`), which
  `notifier.c` sends; the `blockupdate` poller
  (`stratifier.c:4705`); and ZMQ `hashblock` (`zmqnotify`,
  `stratifier.c:8591`). Each ends in `update_base` (`stratifier.c:2295`),
  which queues `block_update`.
- When the share chain tip changes, the peer sends a command on the
  stratifier socket. Plain `update` works: it calls
  `update_base(sdata, GEN_PRIORITY)`. It also fetches a new template each
  time, about every 10 seconds; a separate command that rebuilds coinbases
  from the cached template avoids that RPC call.
- `add_base` sets `new_block` only when the previous Bitcoin Cash block
  changes, so a share chain tip change sends `mining.notify` with
  `clean_jobs` false. Miners finish their current work, which ends as an
  uncle or an orphan
  ([../../architecture/sv2-payout-extension.md](../../architecture/sv2-payout-extension.md)).
  Whether to send `clean_jobs` true on a tip change is local policy.

## 5. Payouts

- Pool mode pays the whole coinbase to `btcaddress`, less the `poolfee` or
  `donation` output (`generate_coinbase`, `stratifier.c:600` to `630`).
  CKPool itself pays nobody; operators pay from the share logs
  (`--log-shares`, written in `parse_submit`, `stratifier.c:6393`) with
  their own tools. This tree has no payout code: the `ckdb` calls are
  declared in `ckpool.h:371` and defined nowhere. Any such external payout
  MUST stop for a share chain pool. Miners are paid by the coinbase outputs
  of every block the share chain finds; paying them from logs as well pays
  them twice.
- Solo mode pays the finder the whole block. Its per-user coinb2 is reused
  (section 2); its payout is not.
- `poolfee`, `pooladdress` and `donation` are replaced by the share's fee
  and donation fields ([06](../spec/06-coinbase-and-commitments.md),
  [07](../spec/07-pplns-accounting.md)), each capped at 10%.
- The share logs MAY stay for statistics.

## 6. Vardiff and the stratum server

- Vardiff, the connection cap and the invalid-share disconnects stay as
  they are: they are local policy
  ([09](../spec/09-limits-and-anti-spam.md#3-your-stratum-server-local-policy)).
  [../../difficulty_adjustment/ckpool.md](../../difficulty_adjustment/ckpool.md)
  explains CKPool's vardiff.
- `add_submit` (`stratifier.c:5733`) caps the new difficulty at the network
  difficulty (`stratifier.c:5838`). It SHOULD cap at the job's share
  difficulty instead, as the reference does, so a miner's submissions
  reach the share target. When the share target is at the floor, the cap
  SHOULD give way to the weak target (M3).
- Password difficulty (`d=`, `diff=`) and `mindiff_overrides` stay; with
  the cap above they never hold a miner above the share difficulty.

## 7. libp2p from C

The transport is libp2p: TCP, Noise, Yamux, Identify, Ping, Kademlia and a
request-response protocol ([01](../spec/01-transport-and-handshake.md)
says which of these a peer needs). There is no mature libp2p for C.

| Option | Status | Fit for CKPool |
|---|---|---|
| Sidecar in Rust with rust-libp2p | The library the reference node uses, with the same features (`libp2p` in the workspace `Cargo.toml`: `tcp`, `noise`, `yamux`, `identify`, `kad`, `ping`, `request-response`) | Lowest risk: the same library as the reference node, and CKPool only speaks its own unix socket format. Still test against a reference node. |
| Sidecar in another language with a libp2p (Go, JavaScript, ...) | Widely used libraries; check that the one you pick has Noise, Yamux and a way to carry the request-response protocol of [01](../spec/01-transport-and-handshake.md) | Good, after an interoperability test against a reference node. |
| [cpp-libp2p](https://github.com/libp2p/cpp-libp2p) linked in | C++20 (`CMakeLists.txt`), built with vcpkg; its tree has Noise, TLS, Yamux, mplex, TCP, QUIC, Identify, Ping and Kademlia, but no generic request-response module, so that is written over raw streams. Its README still lists only Plaintext and SECIO. | Possible as the fourth thread, behind an `extern "C"` shim. It brings a C++ runtime, Boost and its own event loop into a C program built with autotools. Check interoperability with rust-libp2p's Noise and Yamux first. |
| [Pier-Two/c-libp2p](https://github.com/Pier-Two/c-libp2p) linked in | C11, MIT. Its README says it is still in active development; no release tags. Its tree has TCP, QUIC, Noise, multistream-select, Yamux, mplex, Identify, Ping and Gossipsub; no Kademlia module was found. | Not yet. Check what it lacks against [01](../spec/01-transport-and-handshake.md), then interoperability. |

A sidecar is still your implementation of this specification; it only
lives outside the CKPool process.

## 8. The alternative: CKPool beside a node

The first column of [../README.md](../README.md#two-ways-to-join) is to
keep CKPool and run a P2Poolv2 node beside it. What this fork offers
toward it:

- **Stratum V2 channels or Job Declaration.** The usual route: the pool
  opens one Stratum V2 channel per payout address on the node, or declares
  jobs through Job Declaration
  ([../../miner-options.md](../../miner-options.md#stratum-v2),
  [../../bch-job-declaration.md](../../bch-job-declaration.md)).
  Either way the client MUST implement the Stratum V2 extensions of its
  role: `0x0001` and `0x4D4D` on every Mining connection, `0x0002` when
  machines share a channel, and for Job Declaration `0x5052`, plus `0x4C54`
  in Full-Template mode
  ([../bch-sv2-extensions.md](../bch-sv2-extensions.md)). This fork has no Stratum V2 code, so this means writing an
  SV2 client (Noise, binary framing, extended channels) in CKPool or beside
  it. That is still smaller than the native port, and carries no consensus
  risk.
- **Point miners at the node.** CKPool leaves the payout path. Miners use
  the node's Stratum V2 port, or a Stratum V1 translator on their own
  network ([../../miner-options.md](../../miner-options.md#stratum-v1-devices-through-stratum-v2)).
- **CKPool proxy mode.** With `-u` (`userproxy`, which also sets proxy
  mode, `ckpool.c:1706`), CKPool opens one upstream Stratum V1 connection
  per user with that user's name and password (`check_global_user`,
  `stratifier.c:5466`; `parse_globaluser`, `generator.c:3169`), so each
  miner keeps its own payout address. A node serves Stratum V1 only on a
  test network and only when its operator turns it on; a mainnet node
  serves Stratum V2 alone ([../../miner-options.md](../../miner-options.md#stratum-v1)).
  So this works at most on chipnet, and has not been tested.

## 9. Checklist

- [ ] M0, M1: the peer, alone, syncs chipnet and agrees with a reference
      node on the best tip and on every share's validity. CKPool is not
      changed yet.
- [ ] Payout addresses: CashAddr checksum and network prefix checked;
      share address and options read from the full password.
- [ ] M2: coinbase built by CKPool for a miner equals, byte for byte, the
      coinbase a reference node rebuilds for the same parent and miner.
- [ ] M2: coinbase buffers sized from the built coinbase; a coinbase with
      many outputs submits a block BCHN accepts on regtest or chipnet.
- [ ] M2: tiers sorted by integer target compare; a share mined through
      CKPool is accepted by a reference node, and the miner appears in the
      reference node's next coinbase outputs.
- [ ] M2: jobs refresh on a new share chain tip, and a late submission on
      an older job builds its share from that job's context.
- [ ] M2: pool-mode payout, `poolfee`, `donation` and log-based payouts
      off; the fee comes from the share's fee fields.
- [ ] M3: weak shares on jobs at the floor are accepted and credited by a
      reference node; vardiff ceiling gives way to the weak target.
- [ ] M4: limits in
      [09](../spec/09-limits-and-anti-spam.md#4-peer-limits-what-a-compatible-peer-must-enforce)
      enforced by the peer; the queue from CKPool to the peer is bounded.
- [ ] With Stratum V2, merge-mined CashTokens or a Template Provider: the
      [SV2 extensions](../conformance.md#bch-sv2-extensions) checks.
- [ ] [../conformance.md](../conformance.md) complete.
