# Build plan

The order in which to build the one design in [Design](design.md). These are
steps toward it, not versions of it: no step adds a route the design does not
have. Tick an item in the same pull request that does it, and link the PR,
commit or evidence. No step changes a share-chain rule, so none needs a
share-chain restart.

Rough size, an estimate and not a measurement: the out-of-band service is about
three to four weeks for one focused developer; everything is about two to three
months.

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
      [reply](https://github.com/CyberAshven/BitcoinCash-p2poolv2/issues/194#issuecomment-7615998354))
- [x] Checked in code that `ShareBlock` carries no template transactions, so no
      share-chain rule is needed. (`p2poolv2_lib/src/shares/share_block/mod.rs`)
- [x] Envelope carrier and out-of-band service proven on BCHN regtest: 21
      experiments, 186 offline cases, 600 fuzz runs, 157 faults caught.
      (toorik2, `25b38b6`)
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
      possible, so the out-of-band service must refuse it). Confirmed: a double
      spend signed that way makes no proof and leaves the payment at score 1.
      (`commit_probe.py`, `dddc9e9`)
- [x] toorik2's review of the design at `c42bb8a1`: burned commit price,
      bytes deadline, same-block draw, one commit per transaction, package
      hash, one-week lookback for slots, and the stale-job finding, all taken
      into [Design](design.md). (lab `dddc9e9`)
- [x] Lab: two payloads on one coin in the same block, settled by the draw.
      (PR #297: `same_block_rival_envelopes_draw` in `cargo out-of-band-lab`.)
- [x] toorik2's `PROPOSAL.md` brought in line with [Design](design.md): two
      ways in (share-key ticket and envelope, no coin bond), packages allowed,
      no fee ranking inside a block. Marked superseded, pointing here.
      (`dddc9e9`)
- [x] P2PKH by default: the out-of-band service takes P2PKH coins and sends
      proofs, refusing only inputs signed with `SIGHASH_UTXOS` (maintainer, 17
      December).
- [ ] Settle the other [open questions](design.md#open-questions): lost races
      per weak share, the deadline for a blind note's bytes.
- [ ] Simulator: lost races per weak share over a one-week lookback (starting
      point: about two), and how long a new Bitaxe waits for its first; the
      share of weeks with none at 10 and 100 times today's hashrate.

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

## The out-of-band service

Checks a refused transaction, prices it and puts it in this node's templates.
It can be built and tested with transactions handed straight to the node
(the "Get a tx mined" page or an RPC) before any message goes between pool
nodes. The repository is Rust only, so this is a port of the lab, not a copy.

Taking transactions in:

- [x] An out-of-band service module in `p2poolv2_lib`, fed by block
      notifications (ZMQ `hashblock`,
      `p2poolv2_lib/src/stratum/zmq_listener.rs`, or the node P2P listener,
      `p2poolv2_lib/src/stratum/node_p2p_listener.rs`).
      (`p2poolv2_lib/src/out_of_band/`, PR #297: it takes the templates the
      relay makes on each block notification.)
- [x] Take a transaction handed to this node; match its txid. (`POST
      /out_of_band` on the API, PR #297)
- [x] Read envelope commits from blocks (tag, txid or package hash, size,
      expiry; the lab's format without chunks; one per transaction) and match
      them to the bytes handed in. The price is the value burned in the data
      output; fetch in order of the amount burned, with a cap on claimed bytes
      per block; a commit whose bytes miss the next block is void.
      (`p2poolv2_lib/src/out_of_band/envelope.rs`, PR #297: output 0 is
      `OP_RETURN` and four pushes, tag `P194`, id, size and expiry, 49 bytes
      of script; the price is 1 sat per claimed byte by default
      (`envelope_price_per_kb`), the cap 8 MB a block
      (`envelope_max_claimed_bytes_per_block`), the expiry at most 1,000
      blocks ahead as in the lab; only the tip's commits are open, so bytes
      after the next block are refused; a payload leaves every store once its
      expiry passes, and a later commit may put the expiry off, never bring it
      forward; bytes go in at `POST /out_of_band` with `"envelope": true`;
      BCHN regtest test `node_regtest_out_of_band_takes_envelope_bytes_after_their_commit`.)
- [x] Reorgs: forget what a removed block brought, and hold again at once the
      payloads it had mined. The service reads every block since the last one
      it saw and keeps what each block mined until BCHN finalizes the block:
      6,000 ticks deep (10 ten-minute or 100 one-minute blocks) and known for
      two hours. (PR #297)
- [x] The held store with a cap (8 MB by default), ordered by fee per byte;
      a full store pushes out only payloads paying less per byte. (PR #297)
- [x] Stores with caps for payloads waiting and without a verdict, 8 MB
      each. Waiting: passed every check but not held (the store full of
      payloads paying as much per byte or more, pushed out by one paying
      more, or a coin found spent, remembered until that spend is final in
      case a reorg brings the coin back); the lowest fee per byte is
      forgotten. Without a verdict: checked again with the next template;
      the oldest is forgotten. Second looks after a new block or when a hold
      ends take only free room, and a template costs at most one look
      without an answer. (PR #297)

Judging a payload:

- [x] Rules without script: input count cap, inputs confirmed or in the same
      package, unspent counting the mempool, fee = inputs minus outputs.
      (PR #297)
- [x] Refuse P2PKH inputs signed with `SIGHASH_UTXOS`. (PR #297)
- [x] On Knuth: refuse transactions under 65 bytes until k-nuth/kth#1128 is
      fixed. (PR #297: refused on every node, as Bitcoin Cash consensus
      requires.)
- [x] The bar from size and measured check time; settings for hops, margin and
      round trip. (PR #297)
- [x] Proposal of coinbase plus payload through `validate_block_proposal`
      (`bitcoindrpc/src/lib.rs`), timed; the time goes into the bar, with no
      cap per transaction. Preferably on a second node from
      `[[submit_nodes]]`. (PR #297: on the first submit node when there is
      one.)
- [x] Packages: parent first, fee over the whole package, one proposal, all or
      nothing, at most 25 transactions. (PR #297)
- [x] Two payloads on one coin handed to one node: the first seen holds.
      (PR #297)
- [x] Two payloads on one coin: the earlier block holds; inside one block,
      the lowest hash of (confirming block hash, txid) among rivals whose bytes
      arrived in time and passed every check.
      (`envelope::draw_key` and `Commit::beats`, PR #297: double SHA-256 of
      the 32-byte internal confirming block hash and 32-byte internal payload
      id, compared byte by byte, lower wins; a rival displaces a held loser
      only after passing every check including the bar, dropping the loser
      with clean jobs and forgetting it; a later commit extending expiry keeps
      the original confirming block and height; BCHN regtest test
      `node_regtest_out_of_band_settles_same_block_rivals_by_draw`.)

Templates:

- [x] Insert held payloads into `BlockTemplate.transactions`
      (`p2poolv2_lib/src/stratum/work/block_template.rs`) in canonical txid
      order; raise `coinbasevalue`; keep size, check time and SigChecks under
      one block's room with the largest coinbase. What does not fit waits for
      the next block. (PR #297)
- [x] Publish the plain template at once and the one with payloads when its
      checks are back, beside `relay_templates_learning_prevs`
      (`p2poolv2_lib/src/node/bch_header_feeder.rs`), which already alters and
      republishes templates. (PR #297: a template that comes while a check
      runs goes out plain at once.)
- [x] Whole-block proposal whenever the held set or the tip changes; on
      failure, find and drop the payload that fails. (PR #297)
- [x] On for `template_source = "rpc"` and `"sv2"`, off for `"rpc_light"`
      (`p2poolv2_lib/src/stratum/work/gbt.rs`). (PR #297)

Protecting 0-conf:

- [x] A live mempool feed: subscribe to the node's transaction feed (BCHN ZMQ
      `hashtx`/`rawtx`), since the node hears only `hashblock` today.
      (PR #297: `rawtx`, set by `zmqpubrawtx`; held coins are also looked up
      on every template.)
- [x] Drop a held payload as soon as a public spend of its coin appears, and
      replace live jobs at once with `clean_jobs`
      (`p2poolv2_lib/src/stratum/work/notify.rs`). (PR #297)
- [x] Remove the jobs that carry a dropped payload from the job tracker. Today
      a job lives 15 to 30 minutes and a share for it is still submitted as a
      block (`p2poolv2_lib/src/stratum/work/tracker/mod.rs`,
      `p2poolv2_lib/src/stratum/message_handlers/submit.rs`). (PR #297)
- [x] Build the double-spend proof from both spends and send it to the node as
      a peer, with the message name taken from the node, not hard-coded. No
      node gives the name, so it is the `double_spend_proof_message` setting,
      default `dsproof-beta` (`p2poolv2_lib/src/out_of_band/proof.rs`;
      BCHN regtest test `dsproof_regtest`). (PR #297)
- [x] Do the same when a newly read envelope commit names a transaction that
      conflicts with the mempool.
      (PR #297: commits carry no inputs or signatures, so proofs fire as soon
      as the envelope bytes arrive or while they sit unchecked; the service
      caches live `PublicSpend` transactions (`RecentSpends`, 4 MB), checks
      every conflicting input across held, waiting, unchecked and lost-race
      paths, and verifies both P2PKH signatures locally
      (`proof::verify_p2pkh_spend`) before sending; BCHN regtest test
      `dsproof_regtest_an_envelope_conflicting_with_the_mempool_sends_a_proof`.)

Evidence:

- [x] Port the lab's experiments to Rust: integration tests and a regtest
      harness in `p2poolv2_tools`, following
      `.agents/skills/bch-e2e-evidence`. (PR #297: `cargo out-of-band-lab`,
      ten experiments on three BCHN nodes, 10 of 10 with ten-minute blocks on
      BCHN 29.2.0 and with one-minute blocks on a BCHN 29.2.1 build; eight
      integration tests on one node; both in the nightly run, BCHN only until
      Knuth has block proposals. [What each proves](lab.md#the-lab-in-rust).)
- [x] Every rule tested one step either side of its limit (input cap, block
      check-time room, package size, expiry, bytes deadline, 65 bytes).
      (PR #297: `rules`, `template`, `payload`, `envelope` and `service`
      tests; also the block size limit, SigChecks, the payload count, the
      price, the claimed-bytes cap and the finalization depth.)
- [x] Config documented in `docs/miner-options.md`; CHANGELOG entry.
      (`[out_of_band]`, PR #297)

## Notes and envelopes between pool nodes

A new message between pool peers, on the links the node already has. The
pattern to follow is `on_relay_transaction` (`p2poolv2_lib/src/node/actor.rs`).
Peers already negotiate request-response versions
(`SUPPORTED_PROTOCOL_VERSIONS`,
`p2poolv2_lib/src/node/behaviour/request_response.rs`).

- [ ] Canonical bytes of the announcement: version, txid, claimed fee, claimed
      size, expiry, ticket. Two implementations must sign and verify the same
      bytes.
- [ ] Ticket check: signature by a `miner_address` key with work in the last
      week of shares (60,480) below the fixed depth (the 100-share maturity
      point), weak shares included, bought payout rights excluded.
- [ ] Any number of notes per key with work in the last week; a local
      ledger of each key's lost races, allowed up to about two per weak share
      in the last week (from research), then Fast pauses. Per listener, with
      a bounded queue ordered by claimed fee.
- [ ] An announcement lives to its own expiry once accepted.
- [ ] Fetch on the same connection, with a size cap and a timeout; no fetch URL.
- [ ] Split penalty: a false txid or fee claim costs the signing key Fast for
      a week; a failure only because an input was spent
      (`bad-txns-inputs-missingorspent`) uses one of the key's allowance; any
      other failure counts as a false claim.
- [ ] Relay an accepted transaction to pool peers; never one that failed.
- [ ] Message tag or protocol-version bump, so old nodes ignore it.
- [ ] Tor and I2P: fetch and ban on the overlay the announcement used; no
      clearnet retry; I2P timeouts never apply to share relay.
- [ ] Envelope: the wallet finds pool nodes from the pool's DNS seeds and
      sends a transaction's bytes only once its commit confirms, to a few pool
      nodes at once, over Tor where it can; accept them before the next block
      if the commit burns at least the node's price and the bytes hash to the
      committed txid; pass them to pool peers.
- [ ] Relay for others: announce other people's transactions with the
      miner's own key; check the transaction pays the relay price through an output
      before announcing.
- [ ] A higher bar for transactions that came in an envelope: twice the bar by
      default, set per node. A transaction keeps the route by which this
      node first saw it.
- [ ] Relay swap: a swap request (txid, claimed fee, claimed size) signed
      with a share key that has work in the last week, sent to a relayer
      picked at random weighted by work; the relayer signs the
      note blind, marked "bytes follow"; the sender's node sends the bytes
      to a few pool nodes once it sees the note, over Tor when it has it; a local ledger per
      key (outstanding swaps up to the key's remaining allowance, relayers that relay back
      served first); timeout, then another relayer, then Private again later
      or the envelope, Fast only if the miner picks it; a note whose bytes
      never come is void after a short deadline; drop relayers that never
      announce. On by default; Private is the default
      button.
- [ ] Accept the bytes of a "bytes follow" note from any peer, only for a
      live note and only if they hash to its txid.
- [ ] A blind relayer shifts a false-claim penalty, any failure but a lost
      race, and a lost race's use of the allowance, to the asker by showing
      the asker's signed swap request.
- [ ] At the same fee, hold note transactions before envelope transactions
      when a block's room is full.
- [ ] Miners have the privilege: any number of notes whose transactions are
      mined; about two lost races per weak share in the last week; no fixed
      floor per key, which splitting work across keys would multiply.

## Operator experience

- [ ] One switch, "Earn extra fees from special transactions", on by default.
- [ ] Presets Balanced (default), Max earnings, Careful, Off; the node works out
      the numbers; raw values under Advanced.
- [ ] 0-conf protections shown as always on, not as settings.
- [ ] Dashboard figures. Decide first: pool-wide earnings, or a per-node tally
      (see the proposed change in [Design](design.md#operator-experience)).
- [ ] "Get a tx mined" page: paste, quote from the inclusion estimate, ticket
      picked for the sender; a miner sees whether he has Fast and his
      allowance left.
- [ ] On that page a miner gets two buttons: Private (relay swap, the
      default) and Fast (own key, if he picks it); the envelope is there too,
      its price paid from coins that are not mining payouts.
- [ ] A new miner sees when his first notes should come (his first weak
      share), and meanwhile the envelope or a paid relayer.
- [ ] The inclusion estimate from the pool's own blocks: which of them carried
      the held transactions this node relayed.
- [ ] The page shows a sender what his envelopes cost more than Fast and after
      how many more a Bitaxe pays for itself, with the steps to set one up.
- [ ] "Relay for others" switch and price; relayers' prices listed next to the
      envelope's on the page; relay income on the dashboard.
- [ ] TUI, StartOS preset field and action, later AxeOS and pickaxe.
