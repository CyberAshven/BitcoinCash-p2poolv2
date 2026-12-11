# Out-of-band submission of non-standard transactions

How a Bitcoin Cash transaction that consensus allows, but that default relay
refuses, can still reach P2Pool miners who are willing to mine it, and be
mined for its own fee.

"Out of band" means outside default relay. The payment stays in band: the
only thing a sender pays is the transaction's own fee, and on this pool PPLNS
splits it across the window like any other fee.

This is research and design, tracked in
[issue #194](https://github.com/CyberAshven/BitcoinCash-p2poolv2/issues/194).
Nothing here is built into the node yet, and getting P2Pool running on
mainnet stays first. Nothing here is a consensus change or a share-chain rule.

## Pages

| Page | What it holds |
|---|---|
| [Design](design.md) | Every rule decided so far, with the reason for each, and what is still open |
| [Lab results](lab.md) | What toorik2's regtest lab proved, with the measured numbers, and how to run it again |
| [Build plan](build-plan.md) | The work in order, as checklists. Done items link their evidence |

## Status on 11 December 2026

- The design is settled in the issue body and in the
  [reply of 10 December](https://github.com/CyberAshven/BitcoinCash-p2poolv2/issues/194#issuecomment-7583179385).
  [Design](design.md) carries all of it, plus the rules the lab added on
  10 December.
- toorik2's lab proves the envelope path on regtest: on BCHN, on Knuth beside
  BCHN, and on Knuth alone. It covers packages of refused transactions, a
  conflict with a public payment (the sidecar publishes the double-spend
  proof), and one-minute blocks. See [Lab results](lab.md).
- Knuth can check block proposals in draft
  [k-nuth/kth#1169](https://github.com/k-nuth/kth/pull/1169), so the sidecar
  can run beside Knuth with no BCHN.
- Nothing is in this repository's code yet. The first step that adds code
  is [Build plan](build-plan.md), phase 1.

## Picking up this work

Written so that anyone, a person or an agent, can continue from this
directory alone, without the conversations that produced it.

1. Read [Design](design.md) top to bottom. The decisions there are the
   maintainer's. Do not reopen one without asking on #194.
2. Read [Lab results](lab.md) for what is proven and what is only design.
3. Take the first unticked item in [Build plan](build-plan.md). Each item
   names the code it touches.
4. Keep these pages current in the same pull request as the change:
   - tick the item in [Build plan](build-plan.md) and link the PR or commit;
   - if a rule changes, change it in [Design](design.md) and add a line to
     its decision log;
   - if a lab number changes, update [Lab results](lab.md) with the new
     commit.
5. If a change ever lets two nodes disagree about a share or a coinbase, it
   has become a share-chain rule. Stop and follow
   `.agents/skills/bch-share-chain-rules`. Nothing in the plan needs one.

The repository allows only Rust (see `AGENTS.md`), so the Python lab stays in
toorik2's repository and is pinned here by commit. Its port to Rust belongs in
`p2poolv2_tools` and in the integration tests (build plan, phase 1).

## Where the source material lives

- Issue #194 body and the reply of 10 December: the design as agreed with the
  maintainer.
- The envelope design note and lab:
  [gitlab.com/layer1-cash-group/bch-relay-envelope](https://gitlab.com/layer1-cash-group/bch-relay-envelope),
  `main` at `f878935` (10 December 2026). Its `PROPOSAL.md` is the
  envelope design note of 9 December; its `README.md` has the newer results.
  toorik2's GitHub account is suspended, so the old
  `github.com/toorik2/bch-relay-envelope` link no longer works.
- Knuth proposal mode: draft [k-nuth/kth#1169](https://github.com/k-nuth/kth/pull/1169),
  head `9e43cae8`, tracked in [k-nuth/kth#1127](https://github.com/k-nuth/kth/issues/1127).

## Credits

- The design and its rules: CyberAshven, on #194.
- The envelope carrier, the watcher, the lab, the cost model and the Knuth
  runs: toorik2.
- Knuth proposal mode: k-nuth/kth#1169, in review with the Knuth maintainer.
