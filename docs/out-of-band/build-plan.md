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
- [x] Settle the other open question the build needs: lost races per weak
      share. (Two.)
- [x] Simulator: lost races per weak share over a one-week lookback, how long
      a new Bitaxe waits for its first, and the time it has none at 10 and 100
      times today's hashrate. (PR #297, `cargo payout-sim --scenario ticket`
      and `ticket-load`: 18 hours, 2.4% and 52%, with the pool at 10%.)

## A run on chipnet

- [x] Five transactions that BCHN refuses to relay, one sent each way the
      design has (Fast, Private, a line signed in a wallet, paying a relayer,
      an envelope), mined by the pool on chipnet and in the chains of BCHN and
      Knuth.
      (PR #297, 24 December 2026, and once more with the final build on
      25 December:
      [Lab results](lab.md#on-chipnet-24-december-2026). It ran with the
      service itself, on a BCHN with its default policy, so the trial planned
      here with `-acceptnonstdtxn=1` was not needed.)
- [x] A full block of chipnet's size, one of mainnet's floor with one-minute
      blocks (3.2 MB) and one of 32 MB of small transactions, on regtest.
      (PR #297: [Lab results](lab.md#in-blocks-as-large-as-mainnets).)

## The out-of-band service

Checks a refused transaction, prices it and puts it in this node's templates.
It can be built and tested with transactions handed straight to the node
(the "Get a transaction mined" page or an RPC) before any message goes between pool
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
      payloads paying as much per byte or more, or pushed out by one paying
      more); the lowest fee per byte is forgotten. Beside them, with a cap of
      their own: those with a coin found spent, remembered until that spend is
      final in case a reorg brings the coin back; the one spent first is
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
      cap per transaction but the 10 seconds a check has. Preferably on a
      second node from `[[submit_nodes]]`. (PR #297: on the first submit node
      when there is one; tests `a_check_is_timed_from_when_the_node_gets_to_it`
      and
      `a_payload_whose_check_takes_too_long_is_refused_and_not_tried_again`.)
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
      the next block. (PR #297: SigChecks are counted at the most a
      transaction's bytes allow, and one transaction of each template may go
      over what is left. In a full block the node's cheapest transactions make
      way for a payload that pays more than they do together. The regtest
      tests run in blocks as small as chipnet's, 200 kB, and the full one also
      at mainnet's 3.2 MB with one-minute blocks and its 32 MB of today.)
- [x] Publish the plain template at once and the one with payloads when its
      checks are back, beside `relay_templates_learning_prevs`
      (`p2poolv2_lib/src/node/bch_header_feeder.rs`), which already alters and
      republishes templates. (PR #297: a template that comes while a check
      runs goes out plain at once; one that needs no new check goes out with
      the payloads in it, not plain first.)
- [x] Whole-block proposal whenever the held set or the tip changes; on
      failure, find and drop the payload that fails. (PR #297: also when a
      payload went over the SigChecks left and a new template leaves fewer, or
      does not say how many.)
- [x] On for `template_source = "rpc"` and `"sv2"`, off for `"rpc_light"`
      (`p2poolv2_lib/src/stratum/work/gbt.rs`). (PR #297: a Template Provider
      names neither fees nor SigChecks, so a payload checked alone claims its
      own fee and no subsidy, none of the provider's transactions makes way,
      and the room it leaves to the coinbase stays free.)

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
      BCHN 29.2.0 and with one-minute blocks on a BCHN 29.2.1 build; 17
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

A new message between pool peers, on the links the node already has: type 18,
`OutOfBand`, of P2P message version 2, and 3 since PR #400. The bytes and the
rules are in the porting specification
([02](../porting/spec/02-wire-messages.md) section 6.16,
[08](../porting/spec/08-sync-and-relay.md) section 12a). In
`p2poolv2_lib/src/out_of_band/`, `notes/book.rs` holds the rules and does no
I/O, and `notes.rs` runs it between the swarm and the service. Tests named
below are in that directory unless a file is given.

- [x] Canonical bytes of the announcement: version, txid, claimed fee, claimed
      size, expiry, ticket. Two implementations must sign and verify the same
      bytes. (PR #297: `note.rs`, tests
      `the_signed_bytes_are_the_documented_layout` and
      `the_digest_is_the_documented_one`; vectors for other implementations in
      `docs/porting/vectors/out_of_band.json`.)
- [x] Ticket check: signature by a `miner_address` key with work in the last
      week of shares (60,480) below the fixed depth (the 100-share maturity
      point), weak shares included, bought payout rights excluded. (PR #297:
      `work.rs`, tests `a_share_counts_at_the_fixed_depth`,
      `a_share_counts_for_the_whole_week_and_no_longer` and
      `uncles_and_weak_shares_count_to_their_finders`.)
- [x] Any number of notes per key with work in the last week; a local
      ledger of each key's lost races, allowed up to about two per weak share
      in the last week (from research), then Fast pauses. Per listener, with
      a bounded queue ordered by claimed fee. (PR #297: `ledger.rs`, tests
      `a_key_may_lose_two_notes_for_each_share`,
      `notes_under_way_never_pass_the_allowance`,
      `the_queue_keeps_the_notes_that_pay_most` and
      `one_key_does_not_push_out_the_notes_of_others`. The simulator
      confirms two, see [Research](#research).)
- [x] An announcement lives to its own expiry once accepted. (PR #297: tests
      `a_live_note_leaves_at_its_expiry` and
      `a_notes_payload_leaves_after_its_expiry`.)
- [x] Fetch on the same connection, with a size cap and a timeout; no fetch
      URL. (PR #297: tests `a_large_payload_comes_in_chunks`,
      `a_silent_peer_is_given_up_on` and
      `a_slow_drip_ends_with_the_whole_deadline`.)
- [x] Split penalty: a false txid or fee claim costs the signing key Fast for
      a week; a failure only because an input was spent
      (`bad-txns-inputs-missingorspent`) uses one of the key's allowance; any
      other failure counts as a false claim. (PR #297: tests
      `a_refused_payload_costs_its_key_what_it_is_to_blame_for` and
      `a_false_claim_leaves_the_payload_to_the_next_key`. What only the
      listener's own settings refuse, and a payload no peer delivers, use one
      of the allowance; `a_payload_that_came_too_early_is_looked_at_again`
      before its key pays.)
- [x] Relay an accepted transaction to pool peers; never one that failed. (PR
      #297: test `a_payload_that_passes_goes_on_to_the_other_peers`; over real
      connections, `test_a_note_brings_its_payload_from_node_to_node` in
      `p2poolv2_tests/src/out_of_band_notes_test.rs`; mined by another pool
      node on BCHN regtest,
      `node_regtest_out_of_band_another_pool_node_mines_what_one_announces`.)
- [x] Message tag or protocol-version bump, so old nodes ignore it. (PR #297:
      message version 2, sent only to peers whose handshake gives it, so the
      protocol string stays; porting specification `sharechain-spec-5`.)
- [x] Tor and I2P: fetch and ban on the overlay the announcement used; no
      clearnet retry; I2P timeouts never apply to share relay. (PR #297: the
      bytes are asked for on the connection the note came on, and a note names
      no address; a peer at fault is known by its peer id and no address is
      banned; the fetch deadlines are the notes' own. Not run over a real Tor
      or I2P network yet.)
- [x] Envelope, between pool nodes: accept a transaction's bytes before the
      next block if the commit burns at least the node's price and the bytes
      hash to the committed txid; pass them to pool peers. (PR #297: tests
      `an_envelope_goes_through_the_pool_by_its_id` and
      `an_envelope_ends_with_the_next_block`;
      `test_an_envelopes_bytes_travel_from_node_to_node` over real
      connections, and the BCHN regtest test above.)
- [x] Envelope, the wallet's side: find pool nodes from the pool's DNS seeds
      and send a transaction's bytes only once its commit confirms, to a few
      pool nodes at once, over Tor where it can. (PR #297:
      `p2poolv2_cli out-of-band commit` and `send`, on
      `p2poolv2_lib/src/node/one_shot_sender.rs`. It offers the id to three
      nodes, and each asks for the bytes once it has seen the commit confirm;
      through a proxy the seeds are asked for by name, so nothing is looked up
      outside it, and nodes that announce an onion address on Nostr follow.
      Tests `seeds_go_by_name_through_a_proxy`,
      `through_tor_announced_onion_addresses_follow_the_seeds`,
      `a_sender_waits_for_the_node_to_announce` and
      `what_is_sent_goes_to_as_many_nodes_as_it_needs`.)
- [x] Relay for others: announce other people's transactions with the
      miner's own key; check the transaction pays the relay price through an
      output before announcing. (PR #297: `relay_price` and `relay_address`,
      `notes/book/relay.rs`; tests `a_payload_that_pays_is_announced`,
      `a_payload_that_pays_less_is_not_checked`,
      `a_look_for_nothing_is_paid_for_with_a_rest` and
      `a_quarter_of_the_allowance_is_for_payment`.)
- [x] A higher bar for transactions that came in an envelope: twice the bar by
      default, set per node. A transaction keeps the route by which this
      node first saw it. (PR #297: `envelope_surcharge_percent`, tests
      `an_envelope_pays_twice_the_bar_by_default`,
      `a_payload_handed_in_first_keeps_its_route_and_has_no_expiry` and
      `a_payload_without_a_verdict_keeps_its_first_route`.)
- [x] Relay swap: a swap request (id, claimed fee, size, expiry) signed with a
      share key that has work in the last week, sent to a relayer picked at
      random weighted by work; the relayer fetches the bytes from the asker,
      checks them and announces them with an ordinary note of their own; a
      deadline, then another relayer, at most three; relayers that never
      announce are left alone. On by default. (PR #297:
      `notes/book/private.rs` and `notes/book/relay.rs`; tests
      `a_payload_goes_to_one_other_miner`, `three_miners_learn_of_a_payload`,
      `each_week_has_its_miner` and `a_payload_is_announced_for_another_miner`;
      over real connections
      `test_another_node_announces_a_private_payload`, and on BCHN regtest
      `node_regtest_out_of_band_another_node_mines_a_private_transaction`.)
- [x] What a request costs falls on the asker's key at that relayer, and what
      a node relays is bounded by half of its own key's allowance. (PR #297:
      tests `a_swap_uses_the_allowance_of_the_key_that_asked` and
      `half_of_the_allowance_is_for_others`. This replaces two items of the blind relayer: bytes from any peer for a
      "bytes follow" note, and showing the asker's request to the pool. The
      relayer checks first, so neither is needed; see
      [Relay swap](design.md#relay-swap).)
- [x] At the same fee, hold note transactions before envelope transactions
      when a block's room is full. (PR #297: test
      `templates_take_the_highest_fee_per_byte_first_then_notes_then_first_seen`.)
- [x] Miners have the privilege: any number of notes whose transactions are
      mined; about two lost races per weak share in the last week; no fixed
      floor per key, which splitting work across keys would multiply. (PR
      #297: a mined note costs nothing, `a_live_payload_leaves_with_its_fate`;
      a key with no share in the week has nothing to lose,
      `a_note_needs_a_key_with_something_left`.)

## Operator experience

- [x] One switch, "Earn extra fees from special transactions", on by default.
      (PR #297: `[out_of_band] preset`, a field of the terminal app's config
      editor and of both Umbrel apps.)
- [x] Presets Balanced (default), Max earnings, Careful, Off; the node works out
      the numbers; raw values under Advanced. (PR #297: tests
      `the_max_earnings_preset_takes_more_for_less`,
      `the_careful_preset_takes_less_for_more`,
      `a_value_set_by_hand_replaces_the_presets` and
      `a_quote_asks_the_default_bar_of_a_node_that_takes_less`.)
- [x] 0-conf protections shown as always on, not as settings. (PR #297: the
      page's "Can it be taken back or replaced?"; no setting exists.)
- [x] Dashboard figures: what the pool earned, not a per-node tally (see
      [Design](design.md#operator-experience)). (PR #297:
      `p2poolv2_lib/src/store/mined_payload.rs`; tests
      `a_payload_counts_once_its_block_is_the_pools` and
      `a_payload_no_longer_counts_once_its_block_is_orphaned`.)
- [x] "Get a transaction mined" page: paste, quote, the way in picked for the
      sender; a miner sees whether they have Fast and the allowance left. (PR
      #297: `p2poolv2_api/src/api/dashboard/out_of_band.rs`; tests
      `what_pays_the_least_it_must_can_be_sent`,
      `what_pays_a_satoshi_too_little_cannot_be_sent` and
      `a_form_sent_from_another_site_is_refused`.)
- [x] On that page a miner gets two buttons: Private (relay swap, the
      default) and Fast (own key, if they pick it); the envelope is there too,
      its price paid from coins that are not mining payouts. (PR #297: tests
      `a_node_without_a_mining_key_offers_the_other_ways` and
      `an_envelope_opens_at_its_own_least_fee`.)
- [x] A new miner sees when the first notes should come (the first weak
      share), and meanwhile the envelope or a paid relayer. (PR #297: test
      `a_key_without_shares_may_not_announce`.)
- [x] The inclusion estimate from the pool's own blocks: how many of them it
      needed for the last of these transactions. (PR #297: test
      `the_answer_says_how_many_blocks_the_last_ones_needed`.)
- [x] The page shows a sender what an envelope costs more than Fast, and links
      the table of when a Bitaxe has paid for itself. (PR #297: test
      `an_envelope_says_what_it_costs_more_than_a_mining_key`.)
- [x] A public node's page takes transactions from visitors, without a login:
      from a miner who has no P2Pool node, for a line signed in the wallet that
      owns the shares; from anyone else, for the node's price or an envelope.
      See [Sending from a public node](design.md#sending-from-a-public-node).
      (PR #297: `out_of_band/voucher.rs`, `notes/book/relay.rs` and
      `p2poolv2_api/src/api/dashboard/out_of_band/visit.rs`; tests
      `a_wallets_signature_gives_the_key_it_was_made_with`,
      `a_miner_has_a_payload_announced_for_a_signature`,
      `a_visitors_payload_that_pays_is_announced_with_this_nodes_key` and
      `the_login_makes_no_operator_of_a_visitor`; on BCHN regtest,
      `node_regtest_out_of_band_a_wallets_signature_gets_a_transaction_mined`.)
- [x] Whoever sent a transaction can look later what became of it, without
      another check. (PR #297: `NotesHandle::look`; tests in
      `notes/book/tests/look.rs` and
      `what_is_being_checked_says_so_to_whoever_looks`.)
- [x] On a public node without a login nobody is the operator: the API routes
      that send with the node's own key answer nobody. (PR #297: tests
      `a_public_node_without_a_login_has_no_operator` and
      `nobody_sends_through_the_api_of_a_public_node_without_a_login`.)
- [x] Visitors cost the node little: nothing is checked before something answers
      for it, one signature buys one look, and visitors wait in places of their
      own. (PR #297: tests
      `what_nothing_answers_for_gets_a_line_to_sign_and_no_check`,
      `a_signature_buys_one_look`,
      `miners_who_wait_keep_no_note_from_being_fetched`,
      `after_a_look_for_nothing_the_next_visitor_waits` and
      `a_visitor_more_than_there_is_room_for_is_turned_away`.)
- [x] The page and the guide count for each kind of sender, whoever mines first:
      a miner on their own P2Pool node, a miner on someone else's, someone who
      does not mine, and the operator of a public node. (PR #297: test
      `whoever_mines_reads_their_way_first`; [the guide](README.md#senders).)
- [x] The nginx role passes a transaction of 1 MB on, and adds no login where
      the node sends with its own mining key. (PR #297: both templates run with
      nginx 1.26.3.)
- [x] "Relay for others" switch and price; relayers' prices listed on the
      page; relay income next to the extra fees. (PR #297: test
      `a_transaction_that_pays_no_miner_sees_what_they_ask`.)
- [x] The terminal app, the web app, and one preset field in a package. (PR
      #297: the terminal app's Overview and config editor, the web app's
      overview, the Umbrel apps' setting. This repository has no StartOS
      package of the pool. `GET /out_of_band/mined` is there for AxeOS and
      Pickaxe.)
