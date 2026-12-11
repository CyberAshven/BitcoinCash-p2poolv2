# Build plan

The order in which to build the one design in [Design](design.md). These are
steps toward it, not versions of it: no step adds a route the design does not
have. Tick an item in the same pull request that does it, and link the PR,
commit or evidence. No step changes a share-chain rule, so none needs a
share-chain restart.

Rough size, an estimate and not a measurement: the watcher is about three to
four weeks for one focused developer; everything is about two to three months.

## Before you write code

- All code is Rust, as `AGENTS.md` requires. The Python lab is the reference
  for what must happen, not code to translate line by line. Do not add
  Python, JavaScript or shell tools.
- The lab's experiments become Rust integration tests, and its regtest harness
  becomes a tool in `p2poolv2_tools`.
- Before each push: `cargo fmt --check`, `cargo clippy --workspace
  --all-targets -- -D warnings` and `cargo nextest run --workspace`, all clean.
- Test every limit one step either side of it.
- If a change could make two nodes disagree about a share or a coinbase, stop:
  it has become a share-chain rule, and it needs the maintainer's agreement
  first (`.agents/skills/bch-share-chain-rules`).

## Research

- [x] Design settled on #194: share-key ticket first, the 11 ticket rules,
      the 0-conf rules, money, operator experience.
      ([issue body](https://github.com/CyberAshven/BitcoinCash-p2poolv2/issues/194),
      [reply](https://github.com/CyberAshven/BitcoinCash-p2poolv2/issues/194#issuecomment-7583179385))
- [x] Checked in code that `ShareBlock` carries no template transactions, so no
      share-chain rule is needed. (`p2poolv2_lib/src/shares/share_block/mod.rs`)
- [x] Envelope carrier and watcher proven on BCHN regtest: 21 experiments, 186
      offline cases, 600 fuzz runs, 157 faults caught. (toorik2, `25b38b6`)
- [x] Knuth beside BCHN relays envelopes and accepts their blocks. (`26bf448`)
- [x] Knuth alone on k-nuth/kth#1169: 1,454 blocks and 54 of 54 proposals agree
      with a BCHN referee. (`e4e1ed7`)
- [x] A package of two refused transactions: all or nothing. (experiment 22,
      `f878935`)
- [x] A conflict with a public payment: the sidecar's double-spend proof is
      taken and relayed by BCHN. (experiment 23, `f878935`)
- [x] Cost bar under one-minute blocks: same bar in satoshis. (`cost_bar.py`,
      `f878935`)
- [x] Knuth proposal mode drafted: k-nuth/kth#1169, head `9e43cae8`.
- [ ] k-nuth/kth#1169 merged, or redesigned by the Knuth maintainer.
- [ ] k-nuth/kth#1128 fixed (Knuth accepts transactions under 65 bytes).
- [x] Knuth-alone lab run again on Knuth 1.11.0 or later: the operation-cost
      difference is gone; the 63- and 64-byte one (#1128) remains. (`dddc9e9`)
- [x] Lab: a P2PKH input signed with `SIGHASH_UTXOS` (expected: no proof is
      possible, so the watcher must refuse it). Confirmed: a double spend signed
      that way makes no proof and leaves the payment at score 1.
      (`commit_probe.py`, `dddc9e9`)
- [ ] Lab: two payloads on one coin in the same block under the no-auction rule.
- [x] toorik2's `PROPOSAL.md` brought in line with [Design](design.md): two
      ways in (share-key ticket and envelope, no coin bond), packages allowed,
      no fee ranking inside a block. Marked superseded, pointing here.
      (`dddc9e9`)
- [ ] Settle the [open questions](design.md#open-questions): same-block
      conflicts, P2PKH by default, slots per share.
- [ ] Simulator: how many announcement slots one share buys, and whether a
      Bitaxe on weak shares gets enough of them (goal: one Bitaxe holds at
      least two at the pool's size).

## A chipnet trial with no new code

BCHN's `-acceptnonstdtxn` ("Relay and mine non-standard transactions") is
allowed on test chains, chipnet included, and refused on mainnet. A P2Pool
node whose BCHN has it on takes refused transactions into its mempool, and the
node's normal template mines them. First-seen, no replacement and BCHN's own
double-spend proofs then come for free. There is no ticket and no bar, which
is fine where coins are worthless.

- [ ] Set `acceptnonstdtxn=1` on the BCHN behind one chipnet P2Pool node (a
      restart).
- [ ] Connect two or more such nodes with `addnode`.
- [ ] Send a valid non-standard transaction (for example one over 100 kB) and
      record the P2Pool block that includes it.
- [ ] Post the txid and block on #194.

## The watcher

Checks a refused transaction, prices it and puts it in this node's templates.
It can be built and tested with transactions handed straight to the node
(the "Get a tx mined" page or an RPC) before any message goes between pool
nodes. The repository is Rust only, so this is a port of the lab, not a copy.

Taking transactions in:

- [ ] A watcher module in `p2poolv2_lib`, fed by block notifications (ZMQ
      `hashblock`, `p2poolv2_lib/src/stratum/zmq_listener.rs`, or the node P2P
      listener, `p2poolv2_lib/src/stratum/node_p2p_listener.rs`).
- [ ] Take a transaction handed to this node; match its txid.
- [ ] Read envelope commits from blocks (tag, txid, size, expiry; the lab's
      format without chunks) and match them to the bytes handed in.
- [ ] Reorgs: forget what a removed block brought, and read back payloads it
      had mined.
- [ ] Stores with caps: held, waiting, without a verdict; ordered by fee per
      byte.

Judging a payload:

- [ ] Rules without script: input count cap, inputs confirmed or in the same
      package, unspent counting the mempool, fee = inputs minus outputs.
- [ ] Refuse P2PKH inputs signed with `SIGHASH_UTXOS`.
- [ ] On Knuth: refuse transactions under 65 bytes until k-nuth/kth#1128 is
      fixed.
- [ ] The bar from size and measured check time; settings for hops, margin and
      round trip.
- [ ] Proposal of coinbase plus payload through `validate_block_proposal`
      (`bitcoindrpc/src/lib.rs`), timed, with a check-time cap. Preferably on
      a second node from `[[submit_nodes]]`.
- [ ] Packages: parent first, fee over the whole package, one proposal, all or
      nothing, at most 25 transactions.
- [ ] Two payloads on one coin: the earlier block holds; inside one block, no
      fee ranking (the rule settled in research).

Templates:

- [ ] Insert held payloads into `BlockTemplate.transactions`
      (`p2poolv2_lib/src/stratum/work/block_template.rs`) in canonical txid
      order; raise `coinbasevalue`; keep size and SigChecks under the limits
      with the largest coinbase.
- [ ] Publish the plain template at once and the one with payloads when its
      checks are back, beside `relay_templates_learning_prevs`
      (`p2poolv2_lib/src/node/bch_header_feeder.rs`), which already alters and
      republishes templates.
- [ ] Whole-block proposal whenever the held set or the tip changes; on
      failure, find and drop the payload that fails.
- [ ] On for `template_source = "rpc"` and `"sv2"`, off for `"rpc_light"`
      (`p2poolv2_lib/src/stratum/work/gbt.rs`).

Protecting 0-conf:

- [ ] A live mempool feed: subscribe to the node's transaction feed (BCHN ZMQ
      `hashtx`/`rawtx`), since the node hears only `hashblock` today.
- [ ] Drop a held payload as soon as a public spend of its coin appears, and
      replace live jobs at once with `clean_jobs`
      (`p2poolv2_lib/src/stratum/work/notify.rs`).
- [ ] Build the double-spend proof from both spends and send it to the node as
      a peer, with the message name taken from the node, not hard-coded.
- [ ] Do the same when a newly read envelope commit names a transaction that
      conflicts with the mempool.

Evidence:

- [ ] Port the lab's experiments to Rust: integration tests and a regtest
      harness in `p2poolv2_tools`, following
      `.agents/skills/bch-e2e-evidence`.
- [ ] Every rule tested one step either side of its limit (input cap, check
      time cap, package size, expiry, 65 bytes).
- [ ] Config documented in `docs/miner-options.md`; CHANGELOG entry.

## Notes and envelopes between pool nodes

A new message between pool peers, on the links the node already has. The
pattern to follow is `on_relay_transaction` (`p2poolv2_lib/src/node/actor.rs`).
Peers already negotiate request-response versions
(`SUPPORTED_PROTOCOL_VERSIONS`,
`p2poolv2_lib/src/node/behaviour/request_response.rs`).

- [ ] Canonical bytes of the announcement: version, txid, claimed fee, claimed
      size, expiry, ticket. Two implementations must sign and verify the same
      bytes.
- [ ] Ticket check: signature by a `miner_address` key with work in the window at
      the fixed depth (the 100-share maturity point), weak shares included,
      bought payout rights excluded.
- [ ] Slots per share (from research), per listener, with a bounded queue
      ordered by claimed fee.
- [ ] An announcement lives to its own expiry once accepted.
- [ ] Fetch on the same connection, with a size cap and a timeout; no fetch URL.
- [ ] Split penalty: a false txid or fee claim costs the signing key its slots
      for a full window; a consensus failure costs only that note's slot.
- [ ] Relay an accepted transaction to pool peers; never one that failed.
- [ ] Message tag or protocol-version bump, so old nodes ignore it.
- [ ] Tor and I2P: fetch and ban on the overlay the announcement used; no
      clearnet retry; I2P timeouts never apply to share relay.
- [ ] Envelope: the wallet sends a transaction's bytes only once its commit
      confirms, to a few pool nodes at once, over Tor where it can; accept
      them if the commit's fee meets the node's price and the bytes hash to
      the committed txid; pass them to pool peers.
- [ ] Relay for others: announce other people's transactions with spare
      slots; check the transaction pays the relay price through an output
      before announcing.
- [ ] A higher bar for transactions that came in an envelope: twice the bar by
      default, set per node. A transaction any accepted note names counts as
      a note transaction.
- [ ] Relay swap: a swap request (txid, claimed fee, claimed size) signed
      with a share key that has work in the window; the relayer signs the
      note blind, marked "bytes follow"; the sender's node sends the bytes
      to a few pool nodes once it sees the note, over Tor when it has it; a local ledger per
      key (outstanding swaps up to the key's slots, relayers that relay back
      served first); timeout, then another relayer, then offer Fast; drop
      relayers that never announce. On by default; Private is the default
      button.
- [ ] Accept the bytes of a "bytes follow" note from any peer, only for a
      live note and only if they hash to its txid.
- [ ] A relayer shifts a false-claim penalty to the asker by showing the
      asker's signed swap request.
- [ ] At the same fee, hold note transactions before envelope transactions
      when caps are reached.
- [ ] Slots per unit of work set so one Bitaxe holds at least two; no fixed
      floor per key, which splitting work across keys would multiply.

## Operator experience

- [ ] One switch, "Earn extra fees from special transactions", on by default.
- [ ] Presets Balanced (default), Max earnings, Careful, Off; the node works out
      the numbers; raw values under Advanced.
- [ ] 0-conf protections shown as always on, not as settings.
- [ ] Dashboard figures. Decide first: pool-wide earnings, or a per-node tally
      (see the proposed change in [Design](design.md#operator-experience)).
- [ ] "Get a tx mined" page: paste, quote from the inclusion estimate, ticket
      picked for the sender, free slots for a miner.
- [ ] On that page a miner gets two buttons: Private (relay swap, the
      default) and Fast (own key, when no relayer answers); the envelope is there too, its fee paid from coins that are not
      mining payouts.
- [ ] The page shows a sender what his envelopes cost more than Fast and after
      how many more a Bitaxe pays for itself, with the steps to set one up.
- [ ] "Relay for others" switch and price; relayers' prices listed next to the
      envelope's on the page; relay income on the dashboard.
- [ ] TUI, StartOS preset field and action, later AxeOS and pickaxe.

## Later: inside the node

- [ ] A watcher inside BCHN or Knuth that keeps the transactions it has
      checked for rebuilding blocks, so each adds one check, not one per hop
      (the lab's `unwrap.patch` shows the effect).
