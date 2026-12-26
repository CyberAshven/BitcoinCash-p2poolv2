# Lab results

What toorik2's regtest lab proved for the envelope path, with the measured
numbers. Everything on this page but the sections on
[the lab in Rust](#the-lab-in-rust), [the runs on
chipnet](#on-chipnet-24-december-2026) and [blocks as large as
mainnet's](#in-blocks-as-large-as-mainnets) comes from
[gitlab.com/layer1-cash-group/bch-relay-envelope](https://gitlab.com/layer1-cash-group/bch-relay-envelope)
at `main` `dddc9e9` (11 December 2026) unless it says otherwise. Run it again
before relying on a number, and update this page with the new commit.

| Commit | Date | What it added |
|---|---|---|
| `25b38b6` | 9 Dec 2026 | The design note, the lab and its first 21 experiments, on BCHN v29.2.0 |
| `26bf448` | 10 Dec 2026 | Knuth beside BCHN |
| `e4e1ed7` | 10 Dec 2026 | Knuth alone, on k-nuth/kth#1169, with BCHN as referee |
| `f878935` | 10 Dec 2026 | Packages (experiment 22), a conflict with a double-spend proof (experiment 23), one-minute blocks, `cost_bar.py` |
| `dddc9e9` | 11 Dec 2026 | `commit_probe.py` (a commit that burns its price, the data limit, `SIGHASH_UTXOS`), Knuth alone on 1.11.0, `PROPOSAL.md` marked superseded |

It is lab code in Python, written to test the rules, not something a miner
should run. It has run on regtest and loopback only: not on chipnet or
mainnet. Its experiments that still match the design run in this repository
in Rust.

## The lab in Rust

`cargo out-of-band-lab run` starts three throwaway BCHN regtest nodes in the
lab's row (builder, relay, far), loopback only, with
`-acceptnonstdtxn=0`, cookie authentication and random ports, runs the node's
own out-of-band service on the builder with its proposals checked on the
relay, prints a report and removes the nodes. It takes `--bitcoind PATH` (or
`BITCOIND_BIN`, or `bitcoind` on `PATH`), `--output FILE` for JSON and
`--upgrade-2027` for one-minute blocks on a BCHN build that has them; the
report says which block interval the node used.

| Experiment | What must happen |
|---|---|
| `refused_op_return_mined_and_propagated` | A 1,000-byte data output, refused by all three nodes, is mined and reaches far |
| `dust_and_oversized_payloads` | The same for a 1-satoshi output and a transaction of 102,489 bytes |
| `proposal_fee_and_script_boundaries` | A failing script is refused; a proposal claiming the exact fee passes and one satoshi more is `bad-cb-amount` |
| `package_all_or_nothing` | A parent paying nothing and a child paying for both are mined together, and the next template on that tip holds them at once; a child first, an overspending child and a parent already held are refused |
| `envelope_commit_burn_and_deadlines` | The burned output never becomes a coin; bytes in time are mined, bytes a block late refused |
| `same_block_rival_envelopes_draw` | The draw's winner displaces the held loser; a rival committed a block later is refused |
| `reorg_reholds_mined_payload` | A two-block reorg undoes a mined payload; the service holds it again and it is mined again |
| `public_spend_dsproof_relay_to_shop` | A payment drops the held payload, and far has the double-spend proof (`getdsproofscore` 0) |
| `payment_first_envelope_dsproof_relay` | The same when the payment comes before the envelope's bytes |
| `sighash_utxos_refused_and_no_dsproof` | A P2PKH input signed with `SIGHASH_UTXOS` is refused, though valid; a double spend signed so leaves the payment at score 1 |

On 22 December 2026 all ten passed in three runs of three on BCHN v29.2.0
with ten-minute blocks, and in one run of one on a BCHN v29.2.1 build with
one-minute blocks (`--upgrade-2027`, 1,000 blocks to mature a coinbase). The
102,489-byte payload took 6 ms to check, and the proof reached far 113 to
282 ms after the service saw the payment.

`cargo out-of-band-lab cost-bar` prints the bar for the lab's five
transaction profiles with ten-minute and one-minute blocks, from the
service's own formula. It replaces `cost_bar.py`.

The same rules run as integration tests against one node
(`p2poolv2_tests/src/out_of_band_regtest_test.rs`), some of them with two pool
nodes that pass each other transactions, and the nightly run does both on
BCHN.

Not ported: chunks, which the design dropped; the offline cases and fuzz runs,
whose rules the service's unit tests cover one step either side of each
limit; and the Knuth runs, which wait for a Knuth with block proposals.

## On chipnet (24 December 2026)

Five transactions that a BCHN v29.2.1 node with its default policy refuses to
relay, each sent another way, were mined by the pool in blocks 388,927 and
388,940. Two pool nodes of the release build of `b992500d` ran on one host
over the public chipnet, with BCHN behind them for templates and block
proposals, and one ASIC of about 1.7 TH/s mined on the first. Both were test
nodes with keys of their own.

| Transaction | Bytes | What BCHN says | Way in | Fee (sats) | Block |
|---|---|---|---|---|---|
| Output of one satoshi | 219 | `dust` | Fast: the key of the node announces it | 4,674,988 | 388,927 |
| Document and the child that pays for it | 60,185 | `oversize-op-return` | Private: another miner checks it and announces it with their own key | 4,677,754 | 388,927 |
| Proof checked in script | 108,887 | `tx-size` | The page of a public node, by a miner without a node: a line signed in the wallet that owns their shares | 4,910,683 | 388,940 |
| Data output of 5 kB | 5,000 | `oversize-op-return` | The same page, by someone without shares: an output pays the relayer 5,000 sats | 4,372,594 | 388,927 |
| Data output of 120 kB | 120,000 | `tx-size` | The same page, by someone without shares: an envelope | 10,768,230 | 388,927 |

Transaction ids, in the same order:

- `b204acd9d18236602e0460cf712aec3ece8b8f5275457d3070a57f28f22dcd26`
- `3ea51d8972aba9faa581fcf4e794dc8ff88555bb143be4e51a0fd9383931ed95`, `c12052b7b8aba89cb879f46ffda5bbde577d3c397248c77346f566f7f1fc9812`
- `6f31cd0fca237d7131f7193f2f78194adc0550dd8717498eb865d4a36ed51a08`
- `0b8bcdd022afb9f382949c6ae9d0833f188d0e5d76a9cd36233b64a58c44184b`
- `19e5c97d36dc834e95f20e3e835f4e80bc0820e0323b839f752a1dcf6e583d96`

The commit of the envelope is `8cd36676dfa16d8b9cccaab0712adba6ce0dbfa60137412d05a78841d14fd018`,
243 bytes, and burns 120,000 sats. The fees are 1.5 times the least the node
asked for. The two blocks are 199,050 and 198,260 bytes, of the 200,000 a
chipnet block may have. A Knuth node that took no part has both in its chain,
with every one of these transactions.

It took three runs that day. Each of the first two found a fault that regtest
had not shown, since the blocks there were never small or full:

- The first mined none of them. Each was counted at 3,000 SigChecks, the most
  consensus allows a transaction, and a chipnet block may run 1,418.
- The second (`a1d24584`) mined four of five, in blocks 388,831 and 388,856.
  The fifth, of 108,887 bytes and paying 45 satoshis a byte, stayed out of
  seven blocks its node found in 34 minutes: public transactions at about one
  satoshi a byte had taken the room.
- The third is the one above. The node's cheapest transactions now make way
  for one that pays more.

On 25 December 2026 the build that went into `alpha` (`05c44045`) mined five
more in blocks 389,638 and 389,642, with the same two nodes and the same ASIC.
It was a check of what had changed since the third run: the room for the pool's
coinbase, the fee of each transaction of a package, and the time a check may
take. A Knuth node that took no part has these too.

| Way in | Bytes | Fee (sats) | Block | Transaction ids |
|---|---|---|---|---|
| Fast | 219 | 5,010,511 | 389,638 | `a14582a222a285f4cd0f3e752e62b1ed15beb9f3841c7209d690f996e32e32b4` |
| Private, a package of three | 60,370 | 4,713,793 | 389,638 | `6c17d95524c1fb0359e21416ccd4c4874471b1d789fd3d2e01b4665a186cc29b`, `6b665359cd02d0434aba4abf03505305d1f3b210a034f20fd742c2c8e607bc52`, `ba38995f666bfd5a0846f45030e6a4c2c3b55c637920b9b8458f8bcd4ddd1f6c` |
| A line signed in a wallet | 108,887 | 4,977,112 | 389,642 | `75e6ce60d97b2dd4a341ea861cc1bf2f2005d7d1771cf1dbd0b6cd0e31901748` |
| Paying a relayer | 5,000 | 4,361,932 | 389,638 | `ed6251be63e26f835cee99ad30d763d29c942ec8d376c1654b07e08e97926f56` |
| An envelope | 120,000 | 10,073,056 | 389,638 | `e0af11d4cd0d1a49db089af64ecad961ce1b654995adb1590a04ec028ba298a2` |

## In blocks as large as mainnet's

A mainnet block may have 32,000,000 bytes and run 226,950 SigChecks today, and
never less than 3,200,000 and 22,695 once blocks come every minute. A chipnet
block has 200,000 and 1,418. The regtest tests fill a block of each size with
public transactions, and in each the cheapest make way for a held one that
pays more, and BCHN takes the block.

Measured on 24 December 2026 with a release build on BCHN v29.2.0, on a
desktop computer of 8 cores, with 146,779 public transactions of 218 bytes in
the template and a held one of 900,106 bytes, for which 4,124 of them made way:

| Step | Time |
|---|---|
| The node's template goes out as it is | 1 ms |
| From the transaction handed in to the jobs with it, the node's two checks included | 2.8 s |
| The next template on the same tip goes out with it | 0.5 s |
| BCHN takes the block | 2.2 s |

## The setup

Three BCHN v29.2.0 nodes in a row (builder, relay, far), loopback only, all
with mainnet relay policy (`-acceptnonstdtxn=0`). The watcher is a script
beside the builder and runs its proposal checks on the relay node. The
9 December runs used 12 threads of an AMD EPYC 9645; the 10 December runs
(experiments 22 and 23, and the 2027 rules) an Intel i9-13900H.

Lab caps: payloads up to 1 MB, an expiry at most 1,000 blocks ahead, 500
inputs, 8 MB of held payloads, 8 MB waiting and 8 MB without a verdict, 20
payloads, one second of check time and 10,000 coin lookups per template.

## The envelope

This is the lab's envelope, with chunks. The design keeps only its commit
([Design](design.md#2-envelope-anyone-always-paid)), so the block space, the
"public a block early" and the same-list-for-every-watcher points below
describe the lab, not the design.

- **Commit transaction.** Output 0 is a data output: a 4-byte tag, the
  payload's txid, its size, the number of chunks, and an expiry height.
  Outputs 1 to n pay to P2SH32 of `OP_HASH256 <hash of chunk i> OP_EQUAL`,
  each holding the fee for its reveal. The sender's inputs sign all of it.
- **Reveal transactions.** One per chunk output. The unlocking script is the
  chunk, up to 9,950 bytes, and the redeem script. Since May 2026 a standard
  unlocking script may be 10,000 bytes, so the 974,144-byte payload below
  fits in 99 transactions, and a full megabyte in 102.
- Nobody can alter a note, because it is inside a signed transaction. Chunk
  *i* is whatever spends output *i*, and every possible spend of that output
  carries the right bytes, so a chunk cannot be swapped by racing.
- No fee is claimed anywhere. The watcher looks up the payload's inputs and
  subtracts.

| Payload | Envelope | Carriage fee paid |
|---|---|---|
| 1,102 bytes | 2 transactions, 1,496 bytes | 1,646 sat |
| 974,144 bytes | 99 transactions, 988,700 bytes | 1,040,732 sat |

A refused transaction uses about twice its size in block space, and is mined
one block after its envelope at the earliest.

## Proven on BCHN

- A transaction with a 1,000-byte data output is refused by all three nodes
  (`oversize-op-return`). Its envelope is relayed as standard and reached the
  builder, two hops away, after 4.3 s.
- The watcher rebuilds the payload byte for byte and computes the fee
  exactly. A proposal of coinbase plus payload is accepted; one satoshi more
  in the coinbase fails with `bad-cb-amount`.
- Added to the builder's template, checked as a whole block and mined: all
  three nodes accept the block.
- A 974,144-byte payload (100 inputs, each at 96% of the consensus hash
  limit), five times: 99 of 99 envelope transactions relayed, payload rebuilt
  and mined each time, checked alone in 137 to 139 ms on one thread.
- Wrong envelopes are ignored: a note naming another txid, bytes that are no
  transaction, an expired note, a note too far ahead.
- Refused by rule before any script runs: P2PKH inputs (the lab's default),
  more inputs than the cap, a fee under the bar. A check slower than the cap
  is refused after its timed proposal.
- A payload naming a coin it cannot unlock fails at the proposal
  (`blk-bad-inputs`).
- A standard spend of a held payload's coin drops the payload at the next
  template. Two payloads on one coin in different blocks: the earlier holds,
  though the later pays twice the fee.
- A node cut off mid-run gives no verdict, and the watcher then adds nothing
  and drops nothing. A watcher that starts later reads the chain back and
  finds the envelope. After a reorg the watcher puts the payload back in its
  next template; no node takes it back into its mempool.
- `getblocktemplatelight` with a payload in `additional_txs`: accepted, but
  the node does not check the scripts of what it is given. That is why the
  watcher is off for `rpc_light`.

The same watcher code runs on a fake chain in `offline/checks.py` (186
cases). `offline/fuzz.py` ran 600 random runs of 70 blocks with reorgs,
rivals, cancellations and failing nodes and found nothing.
`offline/sweep.py` puts 157 faults into the watcher one at a time; the cases
catch every one. These counts are from `25b38b6`. At `f878935` the 186 cases
pass again (re-run 11 December); the fuzz and sweep runs were not repeated,
and no offline case covers packages or double-spend proofs.

## Packages (experiment 22)

Two refused transactions (each with a 1,000-byte data output), the second
spending the first, in one envelope, parent first: 2,214 bytes.

- The fee is counted over both (1,200,000 sat). One block proposal checks
  both, and both are mined in the same block. A parent that pays nothing with
  a child that pays for both works the same way.
- A child that spends more than its parent gives it is refused by the node
  (`bad-txns-in-belowout`), so the parent is not mined either: all or
  nothing.
- The child first, or the child alone, is refused: its input does not exist
  yet.
- A package whose parent is already held waits for the parent's coin. Only the
  parent is mined, and no fee is counted twice.

Note: `PROPOSAL.md` said "No chains of payloads". Experiment 22 shows that a
chain works inside one envelope, and that a package whose parent is held on
its own waits for the parent to be mined. `PROPOSAL.md` is now marked
superseded by [Design](design.md) (`dddc9e9`).

## A conflict with a public payment (experiment 23)

The watcher takes P2PKH coins and publishes a double-spend proof when one of
them is spent in public. It holds a payload paid from a wallet coin, and the
job it hands out holds it. Then a shop is paid from the same coin, at another
node.

- The watcher saw the payment at its own node 4.6 s later (it polls the
  mempool every 5 ms; the rest is regtest's relay delay). It dropped the
  payload and built a proof from the two signed transactions.
- Its node took the proof as a peer message (`dsproof-beta`), although one of
  the two spends is non-standard, and the shop's node had it 0.1 s after the
  watcher saw the payment. There `getdsproofscore` for the payment is 0.
- Payment first: the payload is refused, and the proof is published all the
  same. The shop's node had it 0.2 s later.
- **The gap:** the next template left the payload out, but a block found on
  the job handed out before still carried it. Every node accepted that block,
  and the shop's payment left the mempool. So "the public mempool wins" holds
  only for jobs made after the conflict. Hence the clean-jobs and live
  mempool rules in [Design](design.md#protecting-0-conf).
- A P2PKH input signed with `SIGHASH_UTXOS`: see
  [The commit and SIGHASH_UTXOS](#the-commit-and-sighash_utxos-11-december).

Both experiments ran under today's rules (BCHN v29.2.0) and under the 2027
rules with one-minute blocks (BCHN v29.2.1 preview).

## The commit and SIGHASH_UTXOS (11 December)

`commit_probe.py`: two BCHN nodes with mainnet relay policy, on v29.2.0 and
again on v29.2.1 (preview) with the 2027 rules active. Same answers on both.

- **A commit that burns its price is standard.** A 240-byte commit with 44
  bytes of data (tag, txid, size, expiry), 100,000 sat in its data output and
  a 1,000 sat fee: accepted by both nodes, relayed, mined by the other node.
  The burned output never enters the UTXO set. BCHN puts no value check on
  data outputs.
- **The 223-byte limit is a total over all data outputs.** A commit listing 5
  or 6 txids passes (175 and 207 script bytes); 7 or 25 do not. One hash over
  a whole package passes (47). A 220-byte push passes, 221 does not. Two data
  outputs of 100 bytes pass, two of 150 do not.
- **`SIGHASH_UTXOS` and double-spend proofs.** Two spends of one P2PKH coin,
  the second sent to a node that holds the first:

| Signed with `SIGHASH_UTXOS` | Proof made | `getdsproofscore` of the first spend |
|---|---|---|
| Neither (control) | Yes, on both nodes | 0 |
| The first spend | No ("not properly signed") | 0: the node warns anyway |
| The second spend | No | 1: full confidence, no warning |

So a double spend signed with `SIGHASH_UTXOS` raises no alarm, which is why
held transactions must not sign P2PKH inputs that way.

## Knuth

**Beside BCHN** (Knuth master `19b1008`, 1.9.0):

- Knuth relays envelopes both ways, and takes every block that holds a refused
  transaction, the megabyte one included: Knuth's tip 143 ms after the relaying
  node had it, against 127 ms for a BCHN node with one script thread.
- Knuth answered the watcher's block and coin lookups, gave a template holding
  the envelope, and took the block built on it.
- Knuth's own mempool takes what BCHN's refuses (a 1,000-byte data output, a
  1-satoshi output, a megabyte of hash-heavy inputs).
- Knuth 1.9.0 answers no block proposals, so the checks still went to BCHN.

**Alone,** built from k-nuth/kth#1169 (head `9e43cae8`, on master `19b1008b`),
with a BCHN v29.2.0 referee that is handed every block and every proposal but
that the watcher never asks:

- Knuth took all 1,454 blocks, and the referee agreed on every one.
- 54 block proposals: Knuth and the referee gave the same verdict on all 54.
- Envelopes in one piece and in chunks out of order were found, checked by
  Knuth, mined and accepted by the referee. The five payloads the rules refuse
  were refused.
- A transaction with 2 MB of hashing in one input (over the relay limit, under
  the consensus limit) and a 974,154-byte payload were held, mined and accepted
  by the referee. Knuth's proposal for the megabyte block took about 101 ms;
  the referee's about 20 ms.
- A public spend of a held transaction's coin: the watcher drops it (Knuth's
  coin lookup shows the coin spent within 1 ms). A block from a job handed out
  before the spend still carries the held transaction, and both nodes accept
  it: the same clean-jobs gap.
- Of 76 consensus edge cases, Knuth and the referee differ on 3: transactions
  of 63 and 64 bytes, which Knuth takes and BCHN refuses (k-nuth/kth#1128;
  Knuth then mined a block holding a 64-byte transaction that the referee
  refused), and the operation-cost limit one step out, fixed in Knuth 1.11.0
  (k-nuth/kth#1174), which came after #1169's base.
- Run again on Knuth 1.11.0 (`5af8c1da`) with #1169 merged (`dddc9e9`):
  1,454 of 1,455 blocks and 54 of 54 proposals agree as before, and 2 of the
  76 edge cases differ instead of 3. The operation-cost limit now agrees; the
  63- and 64-byte transactions still differ, and Knuth again mined the 64-byte
  one into a block the referee refused (k-nuth/kth#1128, open).

kth#1169's own tests, as the PR reports them: 8 proposal test cases (17,399
assertions), every limit one step either side; on regtest 25 of 28 proposals
got the same answer from kth and BCHN 29.2.0, the 3 differences, by the PR's
account, coming from the nodes' own rules. (Of the lab's own 3 differences
above, one was a Knuth bug.)

## Cost of a slow transaction

A block that reaches the next miner later is more likely to be orphaned. The
model, from the Faster Blocks CHIP, is orphan chance = 1 - e^(-delay/interval),
an upper bound.

**Delay per hop** = round trip + size / bandwidth + size x check time per
byte. The lab takes a 115 ms round trip (0xB10C's Bitcoin figures, not a BCH
measurement), 100 Mbit/s, two hops and a margin of three.

| Payload | Check on one core | Delay per hop | Expected loss per hop |
|---|---|---|---|
| 1 kB, refused for its format only | under 4 ms | 0.12 s | 62,000 sat |
| 100 kB, hash-heavy | 13 ms (scaled from the megabyte, not measured) | 0.14 s | 71,000 sat |
| 100 kB, worst case in bitjson's tables | 0.19 to 0.37 s | 0.31 to 0.49 s | 160,000 to 260,000 sat |
| 1 MB, hash-heavy as measured | 0.13 s | 0.33 s | 170,000 sat |
| 1 MB, worst case in bitjson's tables | 1.9 to 3.7 s | 2.1 to 3.9 s | 1.1 to 2.0 million sat |

**The bar** = ordinary fee + margin x hops x expected loss per hop. That adds
about 0.004 BCH for a small payload, 0.01 BCH for the megabyte measured here,
and up to 0.12 BCH for the worst megabyte, which a one-second cap refuses
outright.

**Measured spread of the megabyte block**, median of five, on 9 December
(AMD EPYC). On the i9 on 10 December the far node had it at +185 ms, and
at +190 ms under the 2027 rules.

| Downstream nodes | Tip at the relay node | Tip at the far node |
|---|---|---|
| Stock | +133 ms (129 to 136) | +264 ms (259 to 266) |
| Patched to unwrap envelopes (`unwrap.patch`, 100 lines, lab only) | +116 ms (114 to 119) | +117 ms (115 to 119) |

On stock nodes each hop adds its own whole check. A node that keeps the
payloads of envelopes it has seen rebuilds the block without asking, so every
node checks at the same time and the bar needs no hops term.

**One-minute blocks** (`cost_bar.py`):

- The value at risk per millisecond does not change: a block pays a tenth of
  the subsidy ten times as often, 521 sat per ms. So the bar in satoshis does
  not change. Measured under the 2027 rules: the megabyte checked in 104 to
  107 ms (102 to 104 under today's rules on the same machine), the block was
  the far node's tip +190 ms after the builder had it, and the bar for the
  megabyte was 1,904,695 sat (1,895,652 under today's rules).
- The linear bar overcharges by up to 3% with one-minute blocks, the safe
  side.
- The chance per hop grows tenfold: for the worst megabyte 0.65% with
  ten-minute blocks and 6.3% with one-minute blocks; for the measured megabyte
  0.05% and 0.54%. So the check-time cap per template (one second in the lab,
  about 2% per hop with one-minute blocks) matters more than before.
- An envelope waits one block: about 10 minutes today, about 1 minute after
  May 2027.
- The bar prices the subsidy only. `python3 cost_bar.py 5` prices a busy hour
  with 5 BCH of fees per ten minutes: 1,354 sat per ms at risk.

## Who includes

Confirmed chunked envelopes are the same list for every watcher, because their
bytes are on chain. (A commit alone carries only a txid, so it does not tell a
watcher that never got the bytes whether the payload was valid.) So anyone
running one can note for each block which valid payloads above a stated bar
were pending and whether the block included them. Over many blocks that
estimates the share of hashrate that includes. The wait it predicts, counted
from the block that confirmed the envelope:

| Hashrate that includes | Half of payloads confirm within | 95% within |
|---|---|---|
| 1% | 69 blocks | 299 blocks |
| 5% | 14 blocks | 59 blocks |
| 20% | 4 blocks | 14 blocks |

This is the quote on the "Get a transaction mined" page.

## Known limits of the envelope path

From the design note's Limits section, for the lab's chunked envelope. Each
one is either answered in [Design](design.md) or listed there as open. With
the design's commit-only envelope, the payload is not public until its bytes
are handed to pool nodes after the commit confirms, the block space is the
transaction plus a commit of about 240 bytes, the store-griefing amounts were
computed for chunks, and "an envelope without a tag" applies to chunks only.

- **The payload is public** from the moment the envelope is broadcast, and the
  chain links it to the coins that paid for the envelope.
- **Front-running.** Where someone else can build a rival spend of the same
  coin (a contract whose spend can be copied, a shared coin), they can envelope
  their own payload once they see the first. In the lab's rule the higher fee
  holds inside one block: a fee auction the mempool does not have. Design
  forbids that ranking; the replacement rule is open.
- **Cancelling.** Anyone who can spend one of the payload's coins with a
  standard transaction cancels it. A held payload's fee is a promise until it
  is mined.
- **Unconfirmed payments from coins that are not P2PKH.** An attacker confirms
  an envelope spending a coin back to their own address, then pays a shop with that coin.
  Watchers drop the payload when their node sees the payment, but a job handed
  out before still holds it. Chance per attempt about v x g / T (share of
  hashrate watching, times the gap until jobs are replaced, over the block
  interval): with 5% watching, a 10-second gap and one-minute blocks, 0.8%;
  with half the hashrate watching, 8%. Clean jobs and a live mempool feed
  shrink g.
- **Reorgs.** Nodes do not take a refused transaction back into their mempool
  after a reorg, so until it is mined again the payer can cancel it. One
  confirmation of a payment made by payload is worth less than one of an
  ordinary payment.
- **Store griefing.** Someone with enough coins can fill a watcher's store with
  payloads that state a high fee per byte and cancel them before they are
  mined, about 0.08 BCH of carriage each time. Keeping a template free of
  payloads for a few seconds costs about 0.004 BCH a round.
- **Relay policy.** Filtering the envelope's tag takes one line; an envelope
  without a tag is data in unlocking scripts, so the lasting way to stop
  envelopes is to limit that data again.
- **Not tested:** the cap on block size on nodes, a payload with many
  signatures, the worst cases of bitjson's tables on this machine, a full
  mempool, more than four nodes (the Knuth-beside run had four), node software
  other than BCHN and Knuth.

## Running it again

From a clone of the lab repository. It needs BCHN v29.2.0 with the wallet
built in. The Knuth-beside run (`knuth_lab.py`) works with Knuth master; the
Knuth-alone run needs a `kth` binary built from k-nuth/kth#1169.
Scan the clone with the supply-chain guard first.

```
export BITCOIND=/path/to/bitcoind LAB_ROOT=/some/empty/dir
python3 envelope_lab.py start
python3 envelope_lab.py run              # about eight minutes; writes $LAB_ROOT/results.json
python3 check_results.py $LAB_ROOT/results.json evidence/results-final-patched.json
python3 envelope_lab.py clean

python3 cost_bar.py                      # the bar for ten-minute and one-minute blocks
python3 commit_probe.py                  # the commit, the data limit, SIGHASH_UTXOS
python3 offline/checks.py                # the watcher's rules on a fake chain, no nodes

export KTH=/path/to/kth
python3 knuth_lab.py start && python3 knuth_lab.py run && python3 knuth_lab.py clean   # Knuth beside BCHN
python3 knuth_only_lab.py run            # Knuth alone, BCHN as referee; empties $LAB_ROOT,
                                         # then writes its JSON beside it
```

Under the 2027 rules: BCHN v29.2.1 or later, and
`LAB_SETUP_BLOCKS=1100 LAB_EXTRA_ARGS="-upgrade2027activationtime=$(( $(date +%s) - 86400 ))"`.
