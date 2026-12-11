# Design

Every rule settled for out-of-band submission of non-standard transactions,
with its reason. The [decision log](#decision-log) at the end says when each
one was settled and where.

Words used here:

- **Refused transaction:** valid under consensus, refused by default relay
  policy. Examples: an `OP_RETURN` over the relay limit, a dust output, a
  transaction over 100 kB, a script that policy refuses because it is slow to
  check.
- **Watcher** (or sidecar): the code beside a mining node that finds refused
  transactions, checks them and adds them to the node's templates.
- **Bar:** the least fee a watcher asks for a transaction. It covers what
  including the transaction costs the miner.
- **Payload:** a refused transaction carried in an envelope.

## Goal and limits

- A refused transaction that pays well should reach every P2Pool miner who is
  willing to mine it, not only a big pool's private desk.
- It covers anything consensus allows and relay refuses, if the fee clears
  the bar. It never covers what consensus forbids: no miner can put that in a
  block.
- Not a consensus change, not a soft fork, not a share-chain rule, and not a
  change to BCHN's default policy.
- P2Pool running on mainnet comes first.

## Principles

- **Keep it simple. Do not build a second network.** No channels and no
  separate gossip network. Notes and envelope bytes travel between pool nodes
  on the links they already have.
- **One design.** This page is the design as it will run. The
  [Build plan](build-plan.md) only says in what order to build it; there are
  no interim routes.
- **Consensus is the only shared rule.** Peers never check a share's Bitcoin
  Cash transactions (see [Why no share-chain rule](#why-no-share-chain-rule)),
  so what a node puts in its own template is its own business. Each
  operator's bar is also their content policy. There is no shared filter, and
  limits are per listener, never global.
- **The fee is the only payment.** No payment to the builder, no payment to
  listeners, no forfeitable bond.
- **0-conf stays safe.** First-seen holds, there is no replace-by-fee, and
  double-spend proofs are sent. Without these the layer would be
  replace-by-fee again and would kill 0-conf.

## Ways in

Every way in ends in the same checks and the same fee-ordered template. A
plain-words table of who does what is in the [overview](README.md#who-does-what-in-plain-words).

### 1. P2Pool miner: share-key ticket (Fast; the original idea)

Anyone who sends non-standard transactions joins P2Pool as a miner, of any
size. A Bitaxe or an Avalon is the cheap way in for someone who sends them
often; it is an example, not a limit. An app that needs the next block, such
as an oracle, a DEX or a liquidity service, buys one Bitaxe (about $100) and
has the fast way in for years, paid for in electricity, as long as the Bitaxe
keeps work in the window (see slots per share under
[Open questions](#open-questions)).

- The announcement is signed with the sender's share key (the `p2pool:`
  share-owner address).
- The listener checks that the key has shares in the current PPLNS window.
  Every node holds the same window, so they agree without an extra lookup.
- Live announcements are limited in proportion to that work, for example a
  few per share. More hashrate gives more slots, but only by mining real
  shares for the pool.

The ticket is both the entry barrier and the incentive. The shares that buy
slots also earn PPLNS and secure the chain, so a regular sender's miner pays
him back. Mining stays the best way in.

An ASIC owner is not a griefer here. Every slot costs a real share, so a
spammer either burns electricity until he stops, or keeps going and is now a
full-time miner securing the chain and paying the pool. By the time the attack
is large, it has become mining. His announcements still have to clear each
listener's bar.

The order: build your own transaction, connect your miner to your own node,
your node sends the note, and whoever finds the next block mines it, usually
another pool miner but possibly your own Bitaxe.

Build your own transaction, mine your own transaction: a miner connected to
his own node works on a template that holds his transaction from the start,
so any block his miner finds carries it, even a Bitaxe's rare one. A miner on
someone else's node gets it there only once that node accepts the note. The
fee is still shared across the window. But being a miner alone is not enough to reach other miners' blocks: a share
carries no template transactions, so a transaction in your own template is
mined only in blocks you find. The announcement is what puts it in everyone
else's.

### 2. Envelope: anyone, always paid

A small commit transaction on chain, and the transaction's bytes handed to a
pool node.

- The commit is an ordinary standard transaction. Its data output holds a tag,
  the transaction's txid, its size and an expiry height (the commit format of
  toorik2's lab, [Lab results](lab.md#the-envelope), without the chunks).
- The sender pays the commit's fee up front. Each node sets the least fee it
  asks, from the transaction's size and check cost.
- Once the commit confirms, the sender's wallet sends the transaction's bytes
  to a few pool nodes at once, and they pass them on. Tor, where the wallet
  has it, hides where they came from; without it the envelope still works.
  Before that, nobody has the bytes, so nobody can race them. The bytes must
  hash to the committed txid, so no node can swap them. The sender can go
  offline once they are out, about a minute after the commit with one-minute
  blocks.
- About 240 bytes on chain: some 44 bytes of data in an ordinary commit
  transaction, measured on BCHN v29.2.0 and v29.2.1
  ([Lab results](lab.md#the-commit-and-sighash_utxos-11-december)).
- The fee is paid whether the transaction is valid or not, so miners are
  never made to check for free. A miner pays no commit fee in blocks it finds
  itself, so it can make other watchers check for free, up to the space of
  its own blocks.
- No mining key is involved.
- The wait is one block, for the commit to confirm: an unconfirmed fee could
  be spent elsewhere.
- The commit's fee goes to whoever mines the commit, usually another pool. For
  P2Pool it is a spam cost, not income; P2Pool earns the transaction's own
  fee.

**Why only a commit.** toorik2's lab carried the whole transaction inside the
envelope, in chunk transactions after the commit. That stores it twice: once
in the chunks, once when it is mined. The chunks were not there to prove that
the sender paid (the commit's outputs did that). They put the bytes where
every node already relays them, so nothing had to be handed over, the sender
could go offline at once, and every watcher, even one started later, read the
same payloads from the chain. Storing it twice is the price of that. Today it
looks small, at about 1 sat per byte, but fees in fiat terms can rise and
these transactions will grow (post-quantum signatures are often kilobytes
each, and covenants that carry proofs can be larger). So the design keeps the
commit and drops the chunks. The lab's chunked envelope remains the evidence
that the watcher, packages and double-spend proofs work.

### 3. Your own block

Anyone can put anything consensus-valid into a block they find. That needs no
ticket and is not part of this design.

### Which way in

Two routes:

- **Fast:** a note signed with a share key. Miners only, no extra fee, the
  next block the pool finds.
- **Envelope:** anyone, always pays its fee, one block later.

- A miner has two buttons, both free. **Private** (the default):
  [relay swap](#relay-swap), another miner signs the note blind and the
  transaction reaches the pool over Tor. **Fast**: his node signs with his own
  key, for when no relayer answers. Nobody sees the
  transaction before the pool does either way. The envelope is for
  non-miners.
- A sender with no miner pays a miner to relay the note (Fast), or uses the
  envelope.
- On either route, a sender who wants it sooner raises the transaction's own
  fee (see [Two fees](#two-fees)).

### Making mining the better deal

The aim: anyone who sends these transactions more than now and then buys a
Bitaxe. On its own, Fast saves only about one block and the envelope's fee,
and a note signed with your own key is less private than an envelope, so a
sender who cares only about his own transactions would pick the envelope. Six
node policies change that. None is a share-chain rule, and the transaction's
own fee stays the only payment to the pool.

1. **Relay swap: Private by default, and free.** Another miner, picked at
   random, signs the note without seeing the transaction, and the transaction
   reaches the pool over Tor; in return the sender's node signs one for
   someone else. Nothing ties it to the sender and nobody sees it early. No
   new addresses, nothing to manage. See [Relay swap](#relay-swap).
2. **Relay income.** A miner announces other people's transactions with his
   spare slots, for a price. The sender pays him through an output of the
   transaction itself, so he is paid only if it is mined: no trust, no
   channel. The node has a "Relay for others" switch and a price, and the
   "Get a tx mined" page lists relayers' prices next to the envelope's. A
   relayer that passes on junk loses his own slots, so he checks first; his
   node's watcher does that anyway. This is not a payment to the block
   builder: the relayer carries no orphan risk and is paid for his slot
   whoever finds the block. A non-miner who uses a relayer clears the
   ordinary bar instead of the envelope's higher one, so a relayer can ask up
   to about one bar.
3. **Miner discount.** A transaction that came in an envelope must clear twice
   the bar of one that came with a note (a 100% surcharge by default, set by
   each node). The extra is part of the transaction's own fee, so it goes to
   the pool. It is a price per route, not an auction. A transaction that any
   accepted note names counts as a note transaction.
4. **Notes first.** At the same fee, a transaction that came with a note is
   held before one that came in an envelope when a node's caps on count,
   check time or space are reached.
5. **A Bitaxe holds slots.** Slots per unit of work are set so that one
   Bitaxe on weak shares holds at least two at the pool's size, so $100 buys
   access that does not come and go. Not a fixed floor per key: a large miner
   could multiply a floor by splitting his work across many keys.
6. **Show the sender the math.** The "Get a tx mined" page tells a sender who
   uses envelopes what they have cost him more than Fast, and after how many
   more a Bitaxe would have paid for itself, with the steps to set one up on
   his own node.

So a miner gets free, fast and private notes, priority, a lower bar, pool
payouts, the occasional block of his own, and relay income. A non-miner pays
the envelope's fee and twice the bar, or pays a miner to relay; either way
miners are paid. A node that sets the surcharge too high sends non-miners to
watchers outside the pool, so each node finds the level. As fees and
transactions grow, so does the gap, and the reason to mine grows with it.

#### Relay swap

The relayer signs without seeing the transaction, and the transaction reaches
the pool over Tor. One hop: no channels and no routing of our own.

1. The sender's node sends a relayer, picked at random among those that relay,
   a swap request: the txid, the claimed fee and the claimed size, signed with
   the sender's share key. Not the transaction.
2. The relayer signs the note blind and announces it. The note says the bytes
   follow from elsewhere.
3. When the sender's node sees that note in the pool, it sends the
   transaction over Tor to a few pool nodes at once, which pass it on as
   usual.
4. Every node checks it as usual. The bytes must hash to the txid, so nobody
   can swap them.

- **Nobody sees it early.** The relayer has only the txid, so there is nothing
  to race. The transaction reaches the pool the way any payment does.
- **Nothing ties it to the sender.** The note carries the relayer's key, and
  the bytes arrive over Tor, not from the sender's node. Only the one random
  relayer knows which key asked for which txid, and it never sees the
  contents.
- **The relayer carries no risk from a liar.** If the claimed fee or size is
  false, the relayer shows the sender's signed request and the sender's key
  loses its slots instead (see [Ticket rules](#ticket-rules)). Honest senders
  are never exposed. An honest race costs the relayer that note's slot, and
  it stops serving askers whose transactions keep failing or whose bytes
  never come.
- **Only miners can ask.** The request needs a share key with work in the
  window, so non-miners get no free route and the reason to buy a Bitaxe
  stays.
- Each node keeps its own ledger per share key: a key may have as many swaps
  outstanding as its own slots, and a node serves first the keys that have
  relayed for it. The ledger is local and never shared, so it needs no rule.
- Every note still uses one slot of the key that signs it, so the number of
  notes in the pool is still bounded by the work in the window.
- No answer, or no note seen in the pool within a timeout: the node asks
  another relayer, and after a few tries offers Fast instead. Bytes that never
  arrive: the note expires. A relayer that takes requests and never announces
  is dropped from the node's list.
- **Without Tor it still works.** The relayer still sees only the txid, so
  nobody sees the transaction early. The bytes then come from the sender's
  own node, so his direct peers could guess it is his; Tor closes that. Tor
  is a privacy extra, not a requirement.
- It needs a node: a Bitaxe on someone else's node signs with its owner's key (Fast),
  or its owner runs a node of his own (the StartOS package).

#### The numbers

Assumptions: a Bitaxe costs about $100 and draws about 15 W, about 11 kWh a
month or $1.60 at $0.15 per kWh, partly or wholly paid back by its pool
payouts. BCH at $500, as an example only. The bar from
[Lab results](lab.md#cost-of-a-slow-transaction): 360,000 sat for a 1 kB
transaction refused for its format, 1,904,695 sat for the measured megabyte.
The envelope's own fee, set by each node, is taken here as what carrying the
whole transaction cost in the lab: about 1,650 sat for 1 kB and 1,040,732 sat
for 1 MB.

| Transaction | Surcharge | The envelope costs more than Fast by | At $500 per BCH | A Bitaxe has paid for itself after |
|---|---|---|---|---|
| 1 kB | 50% | 181,650 sat | $0.91 | about 110 transactions |
| 1 kB | 100% (the default) | 361,650 sat | $1.81 | about 55 |
| 1 MB | 50% | about 1,993,000 sat | $9.96 | about 10 |
| 1 MB | 100% (the default) | about 2,945,000 sat | $14.73 | about 7 |

A relayer can ask up to about one bar per transaction: about 360,000 sat
($1.80) for a small one and 1.9 million sat ($9.50) for the megabyte. How
often depends on demand, so no income is promised.

The envelope stays the right choice for a sender of a few transactions a
year, for one with no node, and for a time-sensitive trade that no relayer
should see first.

#### Scenarios

| Who | What happens |
|---|---|
| A Bitaxe owner with his own node sends one | Private, the default: another miner signs blind, the transaction goes out over Tor, the next pool block mines it; free, not tied to him, nobody sees it early |
| No relayer answers | His node tries another relayer, then offers Fast (his own key) |
| His node has no Tor | Private still works and nobody sees it early; his direct peers could guess the transaction is his |
| He sends a time-sensitive trade | Either button: nobody sees it before the pool does |
| He lied about the fee in his request | The relayer shows his signed request; his key loses its slots, not the relayer's |
| His bytes never arrive after the note | The note expires; the relayer stops serving him |
| His Bitaxe stops | Notes already sent live to their expiry; he gets no new slots once its work leaves the window |
| A Bitaxe on someone else's node | Signs notes with its owner's key, or its owner runs a node for relay swap |
| A non-miner now and then | The envelope: its fee and twice the bar |
| A non-miner often | The page shows what the envelope cost him and when a Bitaxe pays off; or he pays a relayer up to about one bar |
| Someone asks relayers to pass on junk | Each relayer's check catches it before signing; it costs a check, not a slot, and he is dropped |
| A relayed transaction loses an honest race | The relayer loses that note's slot only |
| A relayer lies about a fee | It cannot gain: it computes the fee from the inputs itself, and a false claim costs its key all its slots for a window |
| A relayer takes swaps and never announces | The asker sees no note, tries another and drops it |
| A big miner splits his work across many keys | Slots follow work and there is no floor per key, so he gains nothing |
| A non-miner tries to ask for a swap | Refused: a swap request needs a share key with work in the window |

### Dropped ideas

**Coin bond.** toorik2 proposed signing the announcement with the key of an unspent coin, one
live announcement per coin ("add a coin to the stamp", `PROPOSAL.md`). It was
dropped on 11 Dec 2026. It is a rate limit, not a price: a coin behind a
transaction that fails the consensus check pays miners nothing, so it is the
one way in where miners can be made to check for free. The only sender it
served, one with no miner who wants the next block, can buy a Bitaxe, pay a
miner to announce, or wait one block for an envelope. It also ties the announcement to
the sender's coin.

**Hash stamp.** A separate hash stamp (Hashcash, Nostr NIP-13) is not used. A stamp a phone can
make costs an ASIC nothing. Shares are the same proof of work, and they also
pay the pool.

### Ticket rules

- Slots follow the key that did the work: the `miner_address` in each share
  header, weak shares included. Bought payout rights do not count, or slots
  could be bought without mining.
- The window is checked at a fixed depth, such as the 100-share maturity
  point, so every listener reaches the same answer.
- An announcement made while the key had work in the window stays valid until
  its own expiry, even if that work later leaves. Small miners drift in and out.
- Penalties are split. A note whose txid or fee claim is false costs the
  signing key all its slots for a full window; the signer computes the fee
  from the inputs itself, so only a liar pays. A transaction that fails the
  consensus check costs only that note's slot, because an honest race on a
  shared coin can fail it. Without the split, no one would relay for others.
- A relayer that signed blind shifts a false-claim penalty to the asker by
  showing the asker's signed swap request for the same txid, fee and size;
  that key loses its slots instead. Anyone can check the request's signature
  and the key's work in the window.
- The bytes of a note marked "bytes follow" are accepted from any peer, only
  for a txid with a live note and only if they hash to it. Unasked-for bytes
  are ignored, so this opens no spam route.
- A miner may announce other people's transactions with his slots, for free or
  for a price. That is the relayer market, and it pays small miners (see
  [Making mining the better deal](#making-mining-the-better-deal)).
- The miner's node is online anyway and serves the bytes, so the miner path
  does not need the sender to stay reachable.
- Privacy: a share-key signature links the transaction to that mining
  identity and the payout address in its shares. Private, the default (relay
  swap), has another miner sign blind instead. Otherwise a sender who cares uses the
  envelope, which carries no mining key, or a paid relayer.
- Slot limits are per listener. A sender can spread announcements across
  listeners, but each queue stays bounded.
- When a transaction carried in an envelope conflicts with the mempool, the
  sidecar sends the double-spend proof as soon as it reads the envelope.
- Announcements between pool peers are a new message. They need a message tag
  or a protocol-version bump, not a share-chain rule change.

## What a watcher does

Whatever way a transaction came in:

1. **Find it.** From an announcement that clears the bar (fetch on the same
   connection, with a size cap and a timeout; for a relay-swap note, the
   bytes from any peer), or from an envelope: its commit confirmed in a block
   and its bytes from any peer.
2. **Rebuild and match.** The bytes must hash to the announced or noted txid.
3. **Rules that need no script.** Input count cap. Inputs confirmed or inside
   the same package. Unspent, counting the mempool. The fee is inputs minus
   outputs; an announced fee that turns out lower is a lie.
4. **The bar.** The fee must cover the transaction's cost to the miner:
   `fee >= ordinary fee + margin x hops x expected loss per hop`, where the
   expected loss comes from the delay the transaction adds to a block's spread
   (size and measured check time). The lab's numbers and settings are in
   [Lab results](lab.md#cost-of-a-slow-transaction).
5. **Consensus check.** A block proposal (BIP 22/23) of a coinbase plus the
   transaction, with the coinbase claiming subsidy plus the fee. One call
   proves the transaction valid and the fee real. Time the call; refuse a
   transaction whose check is longer than a template may add. A high fee never
   overrides consensus, SigChecks or the check-time cap.
6. **Hold it** and add it to templates by fee, highest first, within caps: a
   count, total check time, room under the block size limit, and SigChecks.
   Insert in canonical (txid) order and raise the coinbase value.
7. **Check the whole block** with a proposal whenever the held set or the tip
   has changed. If it fails, find and drop the transaction that fails.
8. **Relay** an accepted transaction to pool peers, so whichever node finds the
   block can include it. Never relay one that failed any check.

### Packages

- Announce the txids in parent-to-child order. An envelope carries them in
  that order.
- The fee is checked for the whole package against total size and check time.
  A cheap parent can ride on a child that pays well.
- One block proposal with the whole package is the validity check.
- All or nothing, with caps on count and bytes. The lab caps a package at 25
  transactions.

### Template sources

- `template_source = "rpc"` and `"sv2"`: the node holds the template's
  transactions, so the watcher can insert and check.
- `template_source = "rpc_light"`: off. The node holds no transactions, so the
  whole block cannot be checked, and BCHN does not check the scripts of
  `additional_txs`.
- Coinbase-Only Job Declaration miners build their own blocks and do not carry
  these transactions. Full-Template Job Declaration clients need the watcher on
  their side.
- Publish the plain template at once and the one with held transactions when
  its checks are back, so miners never wait on a check.

### Unusual scripts

The watcher never asks why relay refused a transaction, only whether it is
valid and whether it pays. Price by size and measured check time, with a hard
cap per transaction: a transaction too slow to check is dropped whatever it
pays.

## Protecting 0-conf

These are on in every preset and are shown to operators as "Protects 0-conf",
not as settings. Nothing outside a watcher can enforce them: a greedy watcher
earns more by ignoring them. That is why they ship on, and why no preset turns
them off.

- **The public mempool always wins** a conflict, whichever arrived first. A
  held transaction is dropped as soon as a conflicting one appears there.
  Otherwise a transaction sent only to miners is a double-spend against 0-conf
  that no proof can show.
- **No replacement.** A held transaction is never swapped for a higher-fee one
  that spends the same coins.
- **No fee auction inside a block.** Between two refused transactions on the
  same coin, the one first seen (the earlier block, for envelopes) holds,
  whatever the later one pays. Two that arrive in the same block are not
  ranked by fee: that would be replace-by-fee for the length of one block, and
  a public payload's spend can be copied and outbid. The mechanism is still to
  settle with toorik2 (see [Open questions](#open-questions)); the proposal is
  that neither is held.
- **Clean jobs.** Dropping a held transaction is not enough, because a block
  found on a job handed out earlier still carries it (shown in the lab). When a
  held transaction is dropped, the watcher replaces its live jobs at once with
  `clean_jobs`.
- **Follow the mempool live.** The node hears only `hashblock` over ZMQ today,
  and its P2P listener asks for no transactions. A public spend must be seen
  when it arrives, not at the next template: subscribe to the node's
  transaction feed (BCHN ZMQ `hashtx`/`rawtx`) or check held inputs on every
  mempool change.
- **The sidecar builds and sends the double-spend proof.** A node refuses a
  non-standard transaction before its double-spend path, so it never makes the
  proof. The sidecar holds both spends, builds the proof and sends it to peers
  in the network's double-spend proof message: wire name `dsproof-beta` in
  BCHN and Knuth today. Take the name from the node; do not hard-code it. BCHN
  has RPCs to read proofs and none to submit one.
- **Proofs cover P2PKH coins only.** For other coins the mempool-wins rule
  still holds, but merchants get no warning.
- **Refuse P2PKH inputs signed with `SIGHASH_UTXOS`.** As BCHN's code reads, no
  proof can be made for them.

## Money

- The transaction's own in-band fee is the only payment. It enlarges the
  coinbase, and PPLNS splits it across the window. Finding the block does not
  make the fee the finder's.
- Pool nodes pass an accepted transaction to each other. Hoarding is the worse
  deal for every member: if every node has it, every pool block can carry it.
- Paid big transactions are welcome, slow or not. The bar is only the orphan
  cost; everything above it is profit for the window.
- No forfeitable bond, and no payment to whoever builds the block. Proving a
  cheat in script is heavy, and if cheats paid miners, miners would gain from
  cheats. Blacklisting is the penalty.
- A sender may still pay one miner directly through an output of the
  transaction. That is allowed but invisible to the window, and only that
  miner will include the transaction. Watchers rank by in-band fee only.
- A relay fee to the miner who announces is the same kind of output, but that
  miner is paid whoever finds the block, because every watcher includes the
  transaction on its in-band fee.

### Two fees

| Fee | Who pays | What it buys | Who gets it |
|---|---|---|---|
| The transaction's own fee | Everyone, on both routes | Inclusion: more watchers whose bar it clears, and a place ahead when caps are reached | The pool, through PPLNS |
| The envelope's fee | Envelope users | Entry: the anti-spam ticket | Whoever mines the envelope, usually another pool |
| A relay fee, if any | A sender who uses a relayer | The relayer's slot | The relayer, through an output of the transaction |

A sender who wants it sooner raises the transaction's own fee. That never
buys replacing a public payment, beating another payload on the same coin, or
passing the consensus check or the check-time cap. Raising the envelope's fee
buys almost nothing: at most the envelope confirms a little sooner.

## Why no share-chain rule

`ShareBlock` (`p2poolv2_lib/src/shares/share_block/mod.rs`) carries the share
header, share-chain transactions, the coinbase merkle branch, the Bitcoin Cash
coinbase and the carried weak shares. It does not carry the Bitcoin Cash
template's transactions. Peers rebuild and check the coinbase, and the merkle
branch proves the coinbase is in the block; what else is in the block they
never see. So nodes cannot disagree about a share because of these
transactions, and no share-level cap or fee floor is needed.

The one cost others carry: a block stuffed with slow transactions spreads more
slowly and is more likely to be orphaned, and an orphan costs the whole
window. The bar and the check-time cap are how a watcher protects its own
blocks. It is the same freedom any solo miner has today.

## Operator experience

Approved by the maintainer on 10 December. Most operators never change a
setting, so the default is the design. It should be generous, and it should
speak in money.

- **One switch, on by default:** "Earn extra fees from special transactions".
- **The dashboard shows earnings:** extra fees earned, paying transactions
  waiting and the biggest fee among them.
- **Presets, not numbers:** Balanced (the default: anything that pays above
  its cost), Max earnings (smaller margin, bigger queue, higher check-time
  cap), Careful (several times the cost, small cap), Off. The node works out
  the numbers itself from measured check time, block propagation and the
  current subsidy. Raw values sit under Advanced.
- **Always on, shown as such:** the consensus check, first-seen with the public
  mempool winning, no replacement, double-spend proofs ("Protects 0-conf").
- **For senders, a "Get a tx mined" page:** paste the raw transaction, get a
  quote ("needs at least X BCH; about Y% of the pool's hashrate takes it at
  this fee"), and the page picks the way in: share key if you mine, otherwise
  an envelope, or a miner who relays it for a price. A miner gets two
  buttons: Private (relay swap, the default: free, not tied to his key,
  nobody sees it early) and Fast (his own key, when no relayer answers). The envelope is there too (its fee paid from coins that are not mining
  payouts). A non-miner sees what his envelopes have cost him
  and when a Bitaxe would pay off. A miner also sees his free slots. The Y%
  can be estimated from the chain: confirmed envelope commits are the same list for
  everyone, so a watcher can count which blocks included the valid ones
  ([Lab results](lab.md#who-includes)).
- **Relay swap:** on by default for a node with a share key, so Private
  always finds relayers; a node relays one note for another miner for each
  one relayed for it.
- **Relay for others:** a switch and a price. The dashboard shows relay
  income next to the extra fees earned.
- **Where it lives:** the P2Pool dashboard and TUI, the StartOS package as one
  preset field plus a "Get a tx mined" action, and later a read-only "extra
  fees earned" figure in AxeOS and pickaxe.

Proposed change, not yet decided: show the pool-wide figure, not a per-node
"you would have earned" tally. A node's own switch changes only the blocks it
finds, so its own gain from watching scales with the square of its share of
the pool (toorik2's arithmetic: q x s^2 x F for a pool with share q of BCH, a
node with share s of the pool and a fee F). For a tiny node that tally is near
zero and would push operators to turn the switch off. What keeps default-on
working is that watching costs next to nothing, so the dashboard should show
what the pool earns together.

## Nodes

- **BCHN:** proposal checks work today. A proposal check holds the node's main
  lock, so checks belong on a second node: one of the operator's
  `[[submit_nodes]]` can do it.
- **Knuth:** proposal checks need draft
  [k-nuth/kth#1169](https://github.com/k-nuth/kth/pull/1169). Knuth accepts
  transactions of 63 and 64 bytes, which BCHN refuses
  ([k-nuth/kth#1128](https://github.com/k-nuth/kth/issues/1128)). Until that is
  fixed, a watcher on Knuth alone refuses transactions under 65 bytes itself.
  Knuth's own mempool takes what BCHN refuses, so a miner on Knuth can also be
  handed such a transaction directly.
- **BCHD and Flowee:** not tested.
- **A watcher inside BCHN or Knuth** is a later step the issue expects. A node
  that keeps the transactions it has checked rebuilds a block carrying them
  without asking, so each adds one check, not one per hop (the lab's
  `unwrap.patch` shows the effect on block spread).

## Open questions

- **Same-block conflicts.** What replaces fee ranking when two payloads on one
  coin confirm in the same block. Proposed: neither is held, and the coin is
  free for a later envelope. Anyone who can spend the coin can already cancel
  a payload with a standard spend, so this adds no new power.
- **P2PKH payloads by default.** The maintainer's design takes P2PKH coins and
  sends proofs. toorik2's lab refuses P2PKH inputs by default, so no payload
  ever touches a coin that proofs protect; it also tested the proof path.
  Which one ships as the default.
- **Slots per share,** and whether a Bitaxe on weak shares gets enough of them.
  The goal is at least two for one Bitaxe at the pool's size (see
  [Making mining the better deal](#making-mining-the-better-deal)). Needs
  numbers from the simulator.
- **Canonical bytes** for the signed announcement and the swap request.
- **Relay swap details:** how much credit a new key starts with, the timeout
  before asking another relayer.
- **Fast and private together,** later and only if senders ask. The node
  could mine each share under a new share key and payout address from the
  same wallet, and sign each note with a key used once. No spam cost: slots
  still come from real shares, split across keys. The costs: a new key counts
  only after its share is 100 shares deep (about 17 minutes); payouts split
  across many addresses, more of them below the payout levels and paid by the
  draw; merging those coins later links them again; about 34 coinbase bytes
  per extra payee; and at most one private note per share in the window. Peers
  can still see that the keys' shares come from one node.
- **How long** a held transaction may sit in templates, and how many odd
  transactions one node checks per template.
- **A cost that does not move with load.** The lab times each check on the
  wall clock. A real watcher should price by the VM's operation cost and
  SigChecks instead; a proposal returns only yes or a reason today.
- **What would prove the design wrong:** operators turn the watcher off rather
  than run it; honest announcements cannot beat spam without a ticket that
  costs more than the fee; fetches become the denial-of-service path; included
  transactions produce blocks other nodes are slow to accept.

## Decision log

| Date | Where | What was settled |
|---|---|---|
| 9 Dec 2026 | toorik2's design note | The envelope carrier, the watcher, the bar formula |
| 10 Dec 2026 | #194 body and reply | Three ways in; share-key ticket as the default; hash stamp dropped; coin bond from the transaction's own input |
| 10 Dec 2026 | #194 body and reply | ASIC owners are not griefers; share ticket ahead of a bond; the 11 ticket rules |
| 10 Dec 2026 | #194 body and reply | Packages; price by check time with a cap; public mempool wins; no replacement; first-seen and double-spend proofs required; proof name taken from the node |
| 10 Dec 2026 | #194 body and reply | No forfeitable bond, no builder payment, fees only; paid big transactions welcome |
| 10 Dec 2026 | #194 body and reply | Operator experience: one switch, presets, always-on protections, "Get a tx mined" |
| 10 Dec 2026 | Code check | No share-chain rule needed: `ShareBlock` carries no template transactions |
| 10 Dec 2026 | toorik2's lab, `f878935` | Clean jobs needed; packages and the proof path work; one-minute blocks keep the bar |
| 11 Dec 2026 | Maintainer | Privacy: a Private button; rotating share keys left for later |
| 11 Dec 2026 | Maintainer | The envelope stores the payload twice, so the envelope is only its commit, with the bytes handed to a node; a miner uses the envelope only for Private |
| 11 Dec 2026 | Maintainer | Blind relay swap: the relayer signs from the txid only and the bytes reach the pool over Tor, so nobody sees a transaction early; Private becomes the default; a false claim is charged to the asker's signed request; envelope bytes go out only once the commit confirms |
| 11 Dec 2026 | Maintainer | Simplified: two buttons for a miner, Fast (own key, the default, nobody sees it first) and Private (relay swap, free); no separate "Sign it myself", no second hop |
| 11 Dec 2026 | Maintainer | One final design: no interim routes and no phases in the design; the chunked envelope is lab evidence only |
| 11 Dec 2026 | Maintainer | Push senders to a Bitaxe: relay swap makes Fast private and free; split penalty; envelope transactions clear twice the bar by default; the page shows the sender the math |
| 11 Dec 2026 | Maintainer | Two routes, Fast and envelope, and two fees. Mining made the better deal: relay income through an output, a higher bar for envelope transactions, notes held first, slots so one Bitaxe holds at least two |
| 11 Dec 2026 | Maintainer | Coin bond dropped: a sender with no miner pays a miner to announce, or uses an envelope; two ways in |
| 11 Dec 2026 | Maintainer | No fee auction inside a block; clean jobs; live mempool feed; refuse `SIGHASH_UTXOS` P2PKH inputs; Knuth refuses under 65 bytes until #1128; keep it simple, no second network |
