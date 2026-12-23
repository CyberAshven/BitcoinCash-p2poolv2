# Out-of-band submission of non-standard transactions

How a Bitcoin Cash transaction that consensus allows, but that default relay
refuses, can still reach P2Pool miners who are willing to mine it, and be
mined for its own fee.

"Out of band" means outside default relay. The payment stays in band: the
only thing a sender pays is the transaction's own fee, and on this pool PPLNS
splits it across the window like any other fee.

This is design and code, tracked in
[issue #194](https://github.com/CyberAshven/BitcoinCash-p2poolv2/issues/194).
The out-of-band service is built into the node: a transaction handed to it is
checked, priced and mined, and so is one whose envelope commit is in the
newest block. Pool nodes tell each other about both, by a note signed with a
share key or by the envelope's commit, so what one node takes can be mined by
all of them. The note is signed with the sender's own key (**Fast**, below)
or with another miner's (**Private**, or paid relaying). A sender without a
node hands a transaction to the pool from the command line; whoever runs one
does it on the dashboard's page "Get a transaction mined". Getting P2Pool
running on mainnet stays first. Nothing here is a consensus change or a share-chain rule.

## Who does what, in plain words

Two groups take part. **Senders** have an unusual transaction they want in a
block. **Miners in the pool**, with a Bitaxe or a big machine, put it in the
blocks they work on and share its fee.

### Senders

| Who you are | What you do | What it costs you | When it is mined |
|---|---|---|---|
| You mine in the pool, even with one Bitaxe | Press **Private** (the default): another miner checks your transaction and announces it with their own key (below) | Your miner's electricity, and your miner earns pool payouts anyway | In the next block the pool finds |
| An app that sends these often (an oracle, a DEX, a liquidity service) | Buy one Bitaxe (about $100) and you are in the row above, for years | About $100 once, then electricity | In the next block the pool finds |
| You do not mine, but you are in a hurry | Pay a miner who relays for others to send the note for you | Their relay fee, paid through an output of your transaction, so only if it is mined; up to about what the envelope would cost you extra | In the next block the pool finds |
| You do not mine, or you mine and want privacy | Send it as an envelope: a small commit naming your transaction; once it confirms, your wallet hands the transaction to a few pool nodes before the next block; then go offline | The envelope's price, burned (each node sets it by your transaction's size), and twice the usual minimum fee on the transaction itself | One block later (about a minute once blocks are one minute) |
| You just bought a Bitaxe | Plug it into your own node; until it finds its first weak share, use the envelope or a paid relayer | Nothing extra once it has found one, about a day on average | Your own node's blocks carry it from the start; the whole pool's once you have notes |
| You find a block yourself | Put it in your own block | Nothing | When you find the block |

In every row the sender also pays the transaction's own fee. That fee goes to
the pool and is shared among its miners like any other fee.

Mining is the best way in, because the same small miner does four things at
once: it earns BCH from the pool, it gives its owner the fast way in, it helps
secure Bitcoin Cash, and it makes its owner a member of the pool rather than a
customer of one.

**The order, for a miner:**

1. Build your own transaction.
2. Connect your Bitaxe to your own P2Pool node.
3. Your node sends the note to the pool.
4. Whoever finds the next block mines it: usually another pool miner, but it
   may be your own Bitaxe too. Either way the pool shares the fee.

**A Bitaxe buys access, not luck.** You do not have to find the block
yourself. Your note reaches every node in the pool, and whichever pool miner
finds the next block includes your transaction. So how soon it is mined
depends on the size of the whole pool, not on your Bitaxe. Your Bitaxe can
also find the block itself, rarely, like a lottery ticket. Connect it to your
own P2Pool node: that node's template holds your transaction from the start,
so a block your Bitaxe finds carries it. Build your own transaction, mine your
own transaction. The fee is still
shared by the pool, as with any block. "The next block the pool finds" waits,
counted in Bitcoin Cash blocks (from [Lab results](lab.md#who-includes)):

| Pool's share of all BCH hashrate | Half are mined within | 95% are mined within |
|---|---|---|
| 1% | 69 blocks | 299 blocks |
| 5% | 14 blocks | 59 blocks |
| 20% | 4 blocks | 14 blocks |

With one-minute blocks, 14 blocks is about a quarter of an hour.

**How the fees grow the pool.** Only blocks from miners who run the out-of-band
service can carry these transactions, so their fees are extra income other
pools do not get. That feeds itself:

1. These fees make the pool pay more than other pools.
2. More hashrate joins the pool.
3. The pool finds blocks more often, so these transactions are mined sooner.
4. More apps send them, and buy a Bitaxe to do it.
5. More fees, and the circle goes round again.

A sender in a hurry can pay a higher fee. The bar is only the floor that
covers the miner's risk; everything above it is profit shared by the pool.
That is also why the dashboard shows what the whole pool earned with these
fees, not one node's tally.

**What a Bitaxe gets you.** The aim is that anyone who sends these more than
now and then buys one. Two routes exist: **Fast**, a note signed by a miner,
for miners only and free; and the **envelope**, for anyone, always paid. A
Bitaxe owner has both:

| | Bitaxe owner | No miner |
|---|---|---|
| Fast: free, next pool block | Yes | No |
| Private without paying: another miner signs your note (relay swap) | Yes | No |
| The envelope, when wanted | Yes | Yes, the only route of their own |
| Half the minimum fee an envelope transaction pays | Yes | No |
| Held first when a node is full | Yes | No |
| Pool payouts | Yes | No |
| Can find the block themselves | Yes, rarely | No |
| Income from relaying others' transactions | Yes, if switched on | No |

Fast, relay swap, the lower minimum and being held first are on by default;
relaying for others for money is a switch. Each node sets the envelope's
higher minimum, twice the usual by default, and that extra goes to the pool.
Miners have the privilege: with a weak share in the last week you send as
many transactions as you like, and every one that gets mined costs you
nothing. Only failures count: a transaction that loses a race for a coin
(an input spent first) uses your allowance, about two for each weak share
your Bitaxe found in the last week, about 18 at today's numbers. If your
Bitaxe loses its connection you lose nothing; its shares stay in the week.
A new Bitaxe gets Fast once it finds its first weak share, about a day after
you plug it in. Keys cost nothing to make, so a key with no work gets
nothing; otherwise it would be free spam.

**Private and Fast, in plain words.** A miner gets two buttons, both free.

- **Private** (the default): your node asks another miner, picked at random
  among the miners it is connected to. That miner's node checks your
  transaction and announces it with its own key, so the pool sees that
  miner's note and not yours. Your node does the same for others in return.
  The miner it asked knows that it came from you, and sees the transaction a
  few seconds before the rest of the pool. If you lie about the fee, or your
  transaction breaks a rule, nothing is announced, and that miner takes
  nothing more from your key for a week. A lost race uses your allowance.
- **Fast**: your node signs the note with your own mining key, if you choose
  it, and announces it at once. When no other miner takes a Private one, your
  node says so; try again later, or use the envelope.

Private needs no Tor: the pool gets the transaction from the other miner, not
from you.

Only miners get either button.

**The math: when a Bitaxe pays for itself.** Assuming a Bitaxe costs about
$100 and about $1.60 a month in power (partly or wholly paid back by its pool
payouts), and BCH at $500 as an example:

| Your transaction | The envelope costs you more than Fast, each time | A Bitaxe has paid for itself after |
|---|---|---|
| Small (1 kB) | about 0.0036 BCH, $1.81 | about 55 transactions |
| Large (1 MB) | about 0.029 BCH, $14.73 | about 7 transactions |

Someone who sends a small one every week, or a large one now and then, is
better off with a Bitaxe within a year. Someone who sends a few a year is
better off with the envelope, and pays the pool more for it. A Bitaxe owner
who also relays for others can ask up to about what the envelope would cost
the sender extra, $1.81 for a small one and $14.73 for a large one each
time, if people ask. The full table, with the
assumptions, is in [Design](design.md#the-numbers).

**Two fees.** The transaction's own fee buys inclusion: more miners take it,
and it is held ahead when space runs short. It goes to the pool. The
envelope's price only buys entry, as a guard against spam, and is burned:
nobody gets it, so no miner can send envelopes for free in his own blocks.
Burning adds no bytes; the price sits in the commit's data output, which is
there anyway. To get mined sooner, raise the transaction's own fee. No fee
ever buys replacing a payment that is already public.

**Big contracts are welcome.** A transaction is never refused for being big
or slow to check, up to Bitcoin Cash's 1 MB limit. Bitcoin Cash already
limits how slow a valid transaction can be, and the lab's near-worst
megabyte checked in about 140 ms. A heavy transaction pays more, and if a
block is full it waits for the next one.

**Privacy.** Mining keys carry no names. With Private, the default, another
miner signs, and only that miner knows that the transaction came from you.
Fast signs with your share key. That is not your payout key, but your
shares carry both addresses, so it ties the transaction to your payout
address too. The envelope carries no mining key at all; its price is paid
from coins that did not come from your mining payouts. Whatever the route,
the transaction's own inputs still show whose coins it spends, as with any
transaction. And whatever the route, every pool node has your transaction
while it waits for a pool block, and anyone can run one: a trade that must
not be seen before it is mined is exposed for that long.

**Why the envelope is only a commit.** toorik2's lab put a whole second copy
of the transaction on chain, so that nothing had to be handed over and every
out-of-band service read the same payloads from the chain. That stores it
twice, so the envelope here is just a small commit, about 240 bytes, and the
transaction itself goes to a pool node. Of those bytes, 44 are data: what ties
the price to one transaction. This matters more over time: fees can rise, and
transactions will grow (post-quantum signatures are often kilobytes each).

### Miners in the pool

| What the miner's node does | Why |
|---|---|
| Checks every such transaction with its Bitcoin Cash node before using it | A transaction the network would reject never goes into a block, so the miner never loses a block over one |
| Takes it only if the fee is worth the extra work and the slightly slower block | The fee has to pay for the risk; the node works out the price itself |
| Never refuses a valid transaction that pays, however big or slow | If a block is full, it waits for the next one; big contracts are customers |
| Puts it in the blocks it works on | Whichever pool miner finds the block, the fee is shared across the pool |
| Never lets it replace a payment that is already public | Shops that accept payments before they confirm stay safe |
| Lets the operator pick Balanced, Max earnings, Careful or Off | One switch, on by default; no need to understand the numbers |

### When someone tries to cheat

| Who | What happens |
|---|---|
| Someone sends a flood of notes from a miner | Each note needs real mining work, so the flood costs electricity, and that work also helps the pool |
| Someone sends a flood of envelopes | Each envelope burns its price whether the transaction inside is good or not, and no miner gets it back |
| Someone commits several versions of a spend and reveals the one that hurts | The bytes must arrive before the next block or the commit is void; two in the same block are settled by a draw, and each try burns the full price |
| Someone sends a transaction the network would reject | The check catches it and it never reaches a block; a miner who claimed a false fee loses its notes for a while, and one that lost an honest race (an input spent first) loses only that note |
| Someone asks other miners to pass on junk | The other miner's node checks before it signs, so nothing reaches the pool, and that miner takes nothing more from the asker for a week |
| A miner takes relay swaps and never sends them | The asker sees nothing in the pool, asks another miner and leaves that one alone for a day |
| Someone asks another miner to sign for a fee he will not pay | The other miner's check finds the real fee; nothing is announced, and that miner takes nothing more from the asker for a week |
| Someone with no miner asks for a relay swap | Refused: only a mining key with recent work can ask |
| A big miner splits his work across many keys | Notes and relay picks follow work, not keys, so he gains nothing |
| A miner names an envelope transaction in a note to dodge the higher minimum | Nothing changes: a transaction keeps the route by which a node first saw it |
| Someone tries to swap a payment for a different one | The first one seen wins, and for payments to ordinary addresses a warning goes out to shops |

## Pages

| Page | What it holds |
|---|---|
| [Design](design.md) | Every rule decided so far, with the reason for each, and what is still open |
| [Lab results](lab.md) | What toorik2's regtest lab proved, with the measured numbers, and how to run it again |
| [Build plan](build-plan.md) | The work in order, as checklists. Done items link their evidence |

## Status on 23 December 2026

- The design is settled in the issue body and in the
  [reply of 10 December](https://github.com/CyberAshven/BitcoinCash-p2poolv2/issues/194#issuecomment-7615998354).
  [Design](design.md) carries all of it, plus the rules the lab added on
  10 December.
- toorik2's lab proves the out-of-band service on regtest, with a chunked
  envelope: on BCHN, on Knuth beside BCHN, and on Knuth alone. It covers
  packages of refused transactions, a conflict with a public payment (the
  sidecar publishes the double-spend proof), and one-minute blocks. See
  [Lab results](lab.md).
- Knuth can check block proposals in draft
  [k-nuth/kth#1169](https://github.com/k-nuth/kth/pull/1169), so the sidecar
  can run beside Knuth with no BCHN.
- The out-of-band service is in `p2poolv2_lib/src/out_of_band/`, on by default
  with `template_source = "rpc"` or `"sv2"`. One setting, `preset` under
  `[out_of_band]`, chooses between Balanced, Max earnings, Careful and Off
  ([Design](design.md#operator-experience), `config.sample.toml`). The operator hands it a transaction at
  `POST /out_of_band` on the API. It checks the rules that need no script,
  proves the transaction by a block proposal, prices it by the bar, holds it
  and puts it in templates, and drops it with clean jobs when the public
  mempool spends one of its coins (BCHN's `rawtx` feed and a coin lookup on
  every template). A BCHN regtest test mines a refused transaction this way
  (`p2poolv2_tests/src/out_of_band_regtest_test.rs`).
  `POST /out_of_band/quote` runs the same checks and holds nothing: it answers
  the fee the transaction pays and the least the node takes it for, by a note
  and in an envelope.
- A reorg that undoes a block that mined a held transaction holds it again at
  once, for blocks BCHN has not finalized: 6,000 ticks deep (10 ten-minute or
  100 one-minute blocks, `-maxreorgticks`) and known for two hours
  (`-finalizationdelay`), whichever is later.
- A transaction that passed but finds the held store full waits, as does one
  pushed out of it or dropped for a spent coin; it is held once there is room
  or the coin is back. One the node gave no verdict on is checked again with
  the next template. Each store keeps 8 MB.
- P2PKH coins are taken by default, with double-spend proofs; only inputs
  signed with `SIGHASH_UTXOS` are refused (maintainer, 17 December).
- When a public payment spends a P2PKH coin a held or waiting transaction
  spends, the service builds the double-spend proof from the two spends and
  sends it to its node as a peer over `[stratum] node_p2p_address`, as
  `dsproof-beta` unless `double_spend_proof_message` says otherwise; the node
  checks it and relays it. On BCHN regtest, `getdsproof` returns the proof
  byte for byte.
- Envelopes: the service reads the commits in each new block (output 0,
  `OP_RETURN` with tag `P194`, the txid or package hash, the size and an
  expiry height), takes those burning at least the node's price for their
  size, highest burn first up to a cap on claimed bytes a block, and takes
  the bytes they name until the next block, at the envelope's bar; a
  payload leaves once its expiry passes. Between rival envelopes on one coin,
  the earlier commit block holds, and inside one block the lowest double
  SHA-256 of the confirming block hash and payload id wins, dropping a held
  loser with clean jobs once the winner passes every check. Envelope bytes
  that conflict with the live mempool (cached between templates) or a template
  verify both P2PKH signatures locally and send the double-spend proof even
  when the payload is refused as a lost race or sits unchecked. On BCHN
  regtest a mined commit lets its refused transaction in and the next block
  mines it, same-block rivals settle by the draw, and a conflicting envelope
  puts the proof on BCHN byte for byte.
- Between pool nodes: nodes on P2P message version 2 pass on the notes and the
  envelope bytes they took, and only those. A note counts while its key found
  shares in the last week, 100 shares deep, weak shares and uncles included.
  A key may lose two notes for each weak share's worth of that work, and a
  false claim pauses it for a week. With `share_key_path` set the node signs
  the note of a transaction handed to it with `"announce": "fast"`;
  `p2poolv2_cli out-of-band sign-note` signs one where the key is kept, for
  `"note"`. On BCHN regtest, a note's transaction and an envelope's each go
  from the pool node they were handed to into a block of another one's work.
  The bytes and the limits are in the porting specification
  ([02](../porting/spec/02-wire-messages.md) section 6.16,
  [08](../porting/spec/08-sync-and-relay.md) section 12a).
- Private: `"announce": "private"` hands the transaction to another miner, who
  checks it and announces it with his own key. Nodes with a share key do this
  for each other unless `relay_swap` is off. On BCHN regtest, a transaction
  sent this way is mined in a block of another node's work, and only the
  relayer saw who asked.
- Relaying for others: with `relay_price` and `relay_address` set, a node
  announces a stranger's transaction that pays that price through an output.
- From the command line, without a node: `p2poolv2_cli out-of-band commit`
  prints the output script of an envelope's commit, `offers` lists the relayers
  and their prices, and `send` finds pool nodes and hands them a transaction,
  as an envelope, with a note signed elsewhere, or to a paid relayer
  ([p2poolv2_cli](../../p2poolv2_cli/README.md#out-of-band)). `--proxy`
  sends it all through Tor, names included.
- On the dashboard: "Get a transaction mined" (`/dashboard/transaction`) checks
  a pasted transaction, says what it has to pay, and sends it by the button
  pressed; the overview, the web app and the terminal app show the extra fees
  the pool earned. `GET /out_of_band/mined` answers that figure to anyone who
  can read the dashboard.
- What is left is in [Build plan](build-plan.md).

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
toorik2's repository and is pinned here by commit. Its port to Rust is
`cargo out-of-band-lab` in `p2poolv2_tools`
([Lab results](lab.md#the-lab-in-rust)) and the integration tests in
`p2poolv2_tests/src/out_of_band_regtest_test.rs`.

## Where the source material lives

- Issue #194 body and the reply of 10 December: the design as agreed with the
  maintainer.
- The envelope design note and lab:
  [gitlab.com/layer1-cash-group/bch-relay-envelope](https://gitlab.com/layer1-cash-group/bch-relay-envelope),
  `main` at `dddc9e9` (11 December 2026). Its `PROPOSAL.md` is the
  envelope design note of 9 December; its `README.md` has the newer results.
  toorik2's GitHub account is suspended, so the old
  `github.com/toorik2/bch-relay-envelope` link no longer works.
- Knuth proposal mode: draft [k-nuth/kth#1169](https://github.com/k-nuth/kth/pull/1169),
  head `9e43cae8`, tracked in [k-nuth/kth#1127](https://github.com/k-nuth/kth/issues/1127).

## Credits

- The design and its rules: CyberAshven, on #194.
- The envelope carrier, the out-of-band service, the lab, the cost model and
  the Knuth runs: toorik2.
- Knuth proposal mode: k-nuth/kth#1169, in review with the Knuth maintainer.
