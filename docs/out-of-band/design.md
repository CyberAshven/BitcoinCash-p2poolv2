# Design

Every rule settled for out-of-band submission of non-standard transactions,
with its reason. The [decision log](#decision-log) at the end says when each
one was settled and where.

Words used here:

- **Refused transaction:** valid under consensus, refused by default relay
  policy. Examples: an `OP_RETURN` over the relay limit, a dust output, a
  transaction over 100 kB, a script that policy refuses because it is slow to
  check.
- **Out-of-band service** (or sidecar; the watcher in toorik2's lab): the code
  beside a mining node that finds refused transactions, checks them and adds
  them to the node's templates.
- **Bar:** the least fee an out-of-band service asks for a transaction. It
  covers what including the transaction costs the miner.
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
  on the links they already have. The one new link is a sender who hands a
  transaction to a few pool nodes from the command line: in an envelope, with
  a note or a request signed elsewhere, or for a relayer's price. The command
  finds them the way a new pool node does, from the pool's DNS seeds, unless
  the sender names them.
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
keeps finding shares. There is no limit on how many it sends, only on how
many fail.

- The announcement proves the sender's share key (the `p2pool:` share-owner
  address). A miner's own node asks the wallet that holds that key to sign a
  line naming the claim, and passes the wallet-signed ticket on. The node holds
  no miner key and never asks for a wallet key export. Where a key is kept
  offline, `p2poolv2_cli out-of-band sign-note` can still sign a share-key
  claim there from a 32-byte raw key file or a hidden hex prompt.
- The listener checks that the key found shares in the last week of the share
  chain (60,480 shares at 10 seconds). Every node keeps about 14 days of
  shares, weak shares included, so they agree without an extra lookup.
- Miners have the privilege: a key with work in the last week may send any
  number of notes. A note whose transaction is mined costs nothing; it paid
  its fee to the pool. Only failures are limited, because only a failed note
  makes nodes check for nothing. A false claim costs the key Fast for a
  week. A lost race (an input spent first) uses the key's allowance: about
  two for each weak share's worth in the last week. A Bitaxe finds about 9
  weak shares a week at today's hashrate with the pool at 10%, so about 18
  lost races a week; when they are used up, Fast pauses until it mines more.
  The [payout simulator](../../p2poolv2_payout_sim/README.md#share-key-ticket)
  has the numbers here and why it is two.
  More hashrate gives a larger allowance, but only by mining real shares for
  the pool.
- A Bitaxe that loses its connection loses nothing: its shares stay in the
  week, and it starts from zero only after a whole week without a share.
- Why a week and not the payout window: with one-minute blocks the window is
  about 30 minutes at 10% of hashrate, and a Bitaxe has work in it only about
  3% of the time.

The ticket is both the entry barrier and the incentive. The shares that buy
Fast also earn PPLNS and secure the chain, so a regular sender's miner pays
for itself. Mining stays the best way in.

An ASIC owner is not a griefer here. Every failure they may cause costs a real
share, so a spammer either burns electricity and stops, or keeps going
and is now a full-time miner securing the chain and paying the pool. By the time the attack
is large, it has become mining. The announcements still have to clear each
listener's bar.

The order: build your own transaction, connect your miner to your own node,
your node sends the note, and a miner working on a template that holds it
mines it if they find the next block, usually another pool miner but possibly
your own Bitaxe.

Build your own transaction, mine your own transaction: a miner connected to
their own node works on a template that holds their transaction from the start,
so any block they find carries it, even a Bitaxe's rare one. A Job Declaration
miner that builds its own template puts it there itself (see
[Template sources](#template-sources)). A miner on someone else's node gets
it there only once that node accepts the note. The fee is still shared across
the window. But being a miner alone is not enough to reach other miners'
blocks: a share carries no template transactions, so a transaction in your own
template is mined only in blocks you find. The announcement is what puts it in
everyone else's.

### 2. Envelope: anyone, always paid

A small commit transaction on chain, and the transaction's bytes handed to a
pool node.

- The commit is an ordinary standard transaction. Its data output holds a tag,
  the transaction's txid, its size and an expiry height (the commit format of
  toorik2's lab, [Lab results](lab.md#the-envelope), without the chunks). A
  package is named by one hash over its txids in parent-to-child order, plus
  the total size: the same 44 bytes of data as a single transaction, where
  a list of txids would fit only six.
- One commit per transaction. The data limit, 223 bytes, is a total over all
  data outputs, so several commits in one transaction would share it.
- A commit names its payload by txid and size together. Commits in one block
  that name the same are one, with the highest burn and the latest expiry
  among them; one that gives the txid another size stands beside them. So
  nobody voids an envelope by burning more for its txid under a false size or
  a short expiry.
- **The price is burned.** The sender puts the price in the data output's
  value, so nobody gets it, not even a miner who mines their own commits. It
  adds no bytes: the data output is there anyway, and the commit was 240
  bytes with 0 or with 100,000 sat burned; the burned output never enters the
  coin set ([Lab results](lab.md#the-commit-and-sighash_utxos-11-december)).
  Each node sets the least it asks from the claimed size; the check cost is
  not known until the bytes arrive. Out-of-band services fetch in order of the
  amount burned, with a cap on the claimed bytes they fetch per block.
- Once the commit confirms, the sender's wallet sends the transaction's bytes
  to a few pool nodes at once, and they pass them on. Tor, where the wallet
  has it, hides where they came from; without it the envelope still works.
  Before that, nobody has the bytes, so nobody can race them. The bytes must
  hash to the committed txid, so no node can swap them. A sender whose coins
  nobody else can spend has no race to fear: `p2poolv2_cli out-of-band send`
  is best started before the commit, and hands the bytes to the nodes as soon
  as they ask.
- **The bytes must arrive before the next block.** After that the commit is
  void. Without a deadline a commit would be a free option: commit several
  versions of a spend and reveal later whichever hurts someone else. The
  sender can go offline once the bytes are out, about a minute after the
  commit with one-minute blocks.
- About 240 bytes on chain: some 44 bytes of data in an ordinary commit
  transaction, measured on BCHN v29.2.0 and v29.2.1.
- The price is paid whether the transaction is valid or not, so miners are
  never made to check for free.
- No mining key is involved.
- The wait is one block, for the commit to confirm: an unconfirmed payment
  could be spent elsewhere.
- For P2Pool the price is a spam cost, not income; P2Pool earns the
  transaction's own fee. The commit's small ordinary fee goes to whoever mines
  it.

**Why only a commit.** toorik2's lab carried the whole transaction inside the
envelope, in chunk transactions after the commit. That stores it twice: once
in the chunks, once when it is mined. The chunks were not there to prove that
the sender paid (the commit's outputs did that). They put the bytes where
every node already relays them, so nothing had to be handed over, the sender
could go offline at once, and every out-of-band service, even one started
later, read the same payloads from the chain. Storing it twice is the price of
that. Today it looks small, at about 1 sat per byte, but fees in fiat terms can
rise and these transactions will grow (post-quantum signatures are often
kilobytes each, and covenants that carry proofs can be larger). So the design
keeps the commit and drops the chunks. The lab's chunked envelope remains the
evidence that the out-of-band service, packages and double-spend proofs work.

### 3. Your own block

Anyone can put anything consensus-valid into a block they find. That needs no
ticket and is not part of this design.

### Which way in

Two routes:

- **Fast:** a note whose ticket is signed in the miner's wallet, or by a share
  key kept offline. Miners only, no extra fee, the next block the pool finds.
- **Envelope:** anyone, always pays its fee, one block later.

What a sender does depends on where they stand. The page and the documents
count for each of these people, and put mining first:

| The sender | Where to send | What answers for the transaction |
|---|---|---|
| Mines on their own P2Pool node | That node's page: Private or Fast | A ticket line signed in the wallet that owns their shares |
| Mines on someone else's P2Pool node, with or without a Bitcoin Cash node of their own | The page of a public node, without a login | A line signed in the wallet that owns their shares |
| Does not mine | The same page, without a login | An output that pays the node's operator, or an envelope |
| Runs a public node | The same page, signed in: the first row | Their wallet signature for their own sends, and a dedicated relayer key for visitors |

- A miner with their own node has two ways, both free. **Private** (the
  default): [relay swap](#relay-swap), another miner checks the transaction and
  announces it with their own relayer key, against a request the miner's wallet
  signed. **Fast**: the node passes on the wallet-signed ticket and announces
  it at once. The node holds no miner key, and nobody outside the pool sees the
  transaction before the pool does either way.
- **A miner on someone else's node** gets the same from the page of a
  [public node](#sending-from-a-public-node), for a signature from their wallet.
- **Pool nodes do see it while it waits.** Anyone can run a pool node, and the
  bytes sit there until the pool finds a block: a median of 14 blocks at 5% of
  hashrate, 69 at 1%. A trade that cannot be seen that long before it is mined
  is exposed on every route here.
- **A new miner waits for a first weak share.** A key counts once it has a
  weak share in the last week, 100 shares deep (about 17 minutes). With the
  pool at 10%, a new Bitaxe's first counts after 18 hours on average today and
  after two days at ten times today's hashrate; with the pool at 1%, after
  about an hour. Until then their own node's template
  carries their transaction from the start, and the envelope or a paid relayer
  reaches the rest of the pool. Nothing for new keys: keys cost nothing to
  make, so a free allowance would be free spam.
- A sender with no miner pays a miner to announce it, on that miner's page or
  through another node, or uses the envelope.
- On either route, a sender who wants it sooner raises the transaction's own
  fee (see [Two fees](#two-fees)).

### Making mining the better deal

The aim: anyone who sends these transactions more than now and then buys a
Bitaxe. On its own, Fast saves only about one block and the envelope's fee,
and a note signed with your own key is less private than an envelope, so a
sender who cares only about their own transactions would pick the envelope. Six
node policies change that. None is a share-chain rule, and the transaction's
own fee stays the only payment to the pool.

1. **Relay swap: Private by default, and free.** Another miner, picked at
   random, checks the transaction and announces it with their own key; in return
   the sender's node does the same for others. The pool sees that miner's
   note, not the sender's. No new addresses, nothing to manage. See
   [Relay swap](#relay-swap).
2. **Relay income.** A miner announces other people's transactions with their
   own key, for a price. The sender pays through an output of the
   transaction itself, so only if it is mined: no trust, no
   channel. The miner switches it on with a price and an address (`relay_price`,
   where 0 is off, and `relay_address`), and the "Get a transaction mined"
   page lists relayers' prices next to the envelope's. A paid relayer sees the
   transaction, and a relayer that passes
   on junk loses Fast for a week, so the relayer's node checks it first, payment
   included ([Paid relaying](#paid-relaying)). This is not a payment to the block builder: the relayer carries
   no orphan risk and is paid for the note whoever finds the block. A non-miner
   who uses a relayer pays neither the commit price nor the envelope's higher
   bar, so a relayer can ask up to about what the envelope would cost
   extra.
3. **Miner discount.** A transaction that came in an envelope must clear twice
   the bar of one that came with a note (a 100% surcharge by default, set by
   each node). The extra is part of the transaction's own fee, so it goes to
   the pool. It is a price per route, not an auction. A transaction that a node
   holds keeps the route by which that node first saw it, so a note that names
   it does not lower its bar. One that a node refused, because it pays less
   than an envelope has to, can still come with a note, at a note's bar.
4. **Notes first.** At the same fee per byte, a transaction that came with a
   note goes in before one that came in an envelope when a block's room for
   count, check time or space is full.
5. **A Bitaxe sends without limit.** Any number of notes whose transactions
   are mined; only lost races use an allowance, about two for each weak
   share's worth found in the last week, so $100 covers about 18 lost races a
   week at today's numbers (see the
   [share-key ticket](#1-p2pool-miner-share-key-ticket-fast-the-original-idea)).
   At ten times today's hashrate, or with the pool at 30%, a Bitaxe finds
   3.7 a week and has none about 2.4% of the time, so the page shows a
   miner whether they have Fast rather than promising it. No fixed floor per
   key: a large miner could multiply a floor by splitting the work across
   many keys.
6. **Show the sender the math.** The "Get a transaction mined" page tells a
   sender what the envelope costs more than a note for the transaction at hand,
   and links [the table](README.md#senders) of when a Bitaxe has paid for
   itself.

So a miner gets free, fast and private notes, priority, a lower bar, pool
payouts, the occasional block of their own, and relay income. A non-miner pays
the envelope's fee and twice the bar, or pays a miner to relay; either way
miners are paid. A node that sets the surcharge too high sends non-miners to
out-of-band services outside the pool, so each node finds the level. As fees
and transactions grow, so does the gap, and the reason to mine grows with it.

#### Relay swap

Another miner announces the transaction as their own. One hop: no channels and
no routing of our own.

1. The sender's node checks the transaction first, with the same checks as any
   other. It neither holds it nor mines it: a block with it from the sender's
   node would name the sender.
2. The node picks one relayer among the miners it is connected to and sends
   that one a **swap request**: the claim a note makes (id, fee, size, expiry),
   signed in the miner's wallet or by the node's relayer key for the request
   purpose, for another purpose. It lends
   the relayer the bytes: they are fetched on that connection, and the node
   gives them to nobody else.
3. The relayer's node checks the transaction as it checks any other, holds it,
   signs an ordinary note with its own key and announces it to the pool. Or it
   declines, and the sender's node asks another.
4. The note comes back to the sender's node like any note, and its page says
   that the pool has the transaction, and until which block. From here it is in
   the sender's templates too, like every other node's.

- **What the pool learns.** The note carries the relayer's key and the bytes
  come from the relayer. Everyone else learns only that the relayer, or a miner
  connected to that node, sent it.
- **What the relayer learns.** Who asked: the sender's key and node. They see
  the transaction a few seconds before the rest of the pool, and since the
  request is signed they can prove who asked. That is one miner picked at
  random, or up to three when the first ones decline. A sender who wants no
  miner to know uses the envelope.
- **What an outsider learns.** Nothing. Links between pool nodes are
  encrypted. Someone who watches the wire sees that bytes move from one node to
  the other.
- **The relayer signs only what they have checked.** So nothing false reaches the
  pool under their name, and the pool needs no rule about whom to blame. What
  goes wrong between the two is settled there: a false claim ends swaps and
  notes for the asker's key at this relayer for a week, a lost race uses its
  allowance.
- **Only miners can ask.** The request needs a share key with work in the last
  week, so non-miners get no free route and the reason to buy a Bitaxe stays.
- **Relaying never costs a miner their own Fast.** A node takes swaps for at
  most half of its key's weekly allowance. When a relayed transaction loses a
  race after it was announced, that loss is the relayer's in the eyes of the
  pool, and it comes out of that half.
- **Picking.** By chance, with odds by work, so splitting work across many keys
  to be picked more often gains nothing. The pick holds for a week: a sender
  whose node asks the same miner again shows the transactions to one miner
  and not to all of them in turn. A miner that this node already asked comes
  first, then one whose connection this node opened itself, since a stranger
  who wants to be picked can open connections to it.
- **No answer.** A relayer gets five minutes, and a second more for each
  32 KiB. One that declines is left alone for an hour, one that stays silent
  for a day. After three the node stops and says so; the sender can ask again
  later, use the envelope, or pick Fast, which carries their wallet-signed
  ticket. The node never picks Fast by itself. A sender who pays a relayer instead may
  show it to up to three more.
- **Which nodes relay.** Only a node whose operator opts in with a dedicated
  relayer key in `relayer_key_path`, unless it turns `relay_swap` off. The node
  makes a new 32-byte secret key in that file on the first opt-in (mode 600)
  and logs its share address; it never reads a wallet key export or asks for a
  wallet key.
  That key is never the miner's wallet key. A node tells its peers by a signed
  offer.
  The offer names the relayer key, so a peer learns which key a node relays
  with; a node without `relayer_key_path` sends none and announces nothing for
  others.
- A miner with their own node signs the request in their wallet like any other
  line ([Private and Fast](README.md#private-and-fast)). A miner without one
  signs in their wallet at a public node instead
  ([Sending from a public node](#sending-from-a-public-node)). Where a share
  key is kept away from every node, `p2poolv2_cli out-of-band sign-note
  --private` signs a request there from a 32-byte key file.

**Why the relayer checks.** Until 23 December the design had the relayer sign blind,
from the id alone, with the bytes following over Tor. Building it showed what
that costs. A blind signer has to clear their name each time something fails, by
showing the pool the asker's signed request, so an honest lost race would have
told the whole pool who the sender was. Every node would have had to take
bytes from strangers for notes nobody had checked. And without Tor the bytes
would have come from the sender's own node, in sight of all its peers. Now one
miner sees the transaction a few seconds early, and the pool never learns who
asked, with or without Tor.

#### Paid relaying

For a sender without a miner of their own, or one who wants no wait for a commit.
The sender hands a relayer the transaction with a plain, unsigned request, and
an output of the transaction pays the relayer's price.

- A relayer offers it by setting `relay_price`, in satoshis per transaction,
  and `relay_address`. The price is off by default and is part of the signed
  offer.
- The transaction pays in its outputs to that address, which come to at least
  the price together. No mined transaction, no payment: the relayer trusts
  nobody and needs no channel.
- The relayer's node fetches the bytes, looks for the output, then checks the
  transaction as any other, holds it and announces it with its own key.
- Nobody signs for it, so a relayer who checks for nothing has nobody to charge.
  A relayer takes one such transaction at a time, and after a check that
  brought nothing waits 60 times as long as it took before the next. That is
  at most a sixtieth of the time.
- Paid relaying uses at most half of what a node relays at all, so it never
  crowds out swaps.
- It is best effort: a busy or slow relayer declines, and the sender asks the
  next one or commits to an envelope.
- `p2poolv2_cli out-of-band offers` lists the relayers and their prices, and
  `send --paid` hands one the transaction. A pool node does the same with
  `"announce": "paid"`.

#### Sending from a public node

The page of a public node (`public_dashboard`) takes a transaction from anyone,
without a login. The node announces it with its dedicated relayer key, as it
does for a peer. A miner on their own node signs a ticket line that names the
fee, size and purpose, and the node passes that wallet-signed ticket
on without holding any miner key; the public page's visitor line stays as
below, and the node re-signs it with its relayer key so the pool does not learn
the visitor's key. Nothing between nodes changes.

A check costs the node time, and a stranger who sends rubbish pays for nothing.
So the node checks nothing until something answers for the transaction, and it
says what can:

- **A signature, for a miner.** Their shares belong to a share address, which
  is a receiving address of their own wallet
  ([address format](../architecture/address-format.md)). No wallet signs a
  note, but wallets sign a line of text, so the page gives them one: `P2Pool BCH
  <network> (<genesis_tag>): my shares vouch for <id> until block <height>`. The node reads the
  key from the signature. From there it is a peer's swap request: the key needs
  work in the last week and something left of its allowance, and a lost race
  uses that up at this node.
- **A payment, for anyone.** An output to `relay_address` of at least
  `relay_price`, as for [paid relaying](#paid-relaying).
- **An envelope, for anyone.** Its commit is in the newest block and names the
  transaction.

- **One signature buys one look.** It names the transaction, the base chain,
  the network, the genesis tag and the last block, so a copy of it is good for
  nothing else. After a look that came to nothing, a line for a later block
  buys another. The line gives no fee, so it can claim nothing false, and costs
  the key one of its allowance and never a week. The tag names a pool and
  proves none: it is 32 bits, and a pool that split off has the same one. On
  such a pool the line counts too, for the same transaction and no other.
- **Visitors have places of their own:** four who mine and four who pay, apart
  from the places of peers. So a crowd on a web page does not hold up the
  pool's nodes, and those who pay do not hold up those who mine. After a check
  of a paid one that came to nothing, the next waits 60 times as long as it
  took.
- **The bounds are those of relaying:** half of the node's own allowance for
  others, and half of that for pay. When that is used up, the page says so.
- **The page** reads 2.5 MB at most, for 16 visitors at a time, and waits 30
  seconds for a slow one.
- **What this node learns:** the address the visitor connects from and the
  share address they sign with. The pool learns neither.
- **Which nodes take what.** A visitor signature needs `relay_swap`, on by
  default, and a payment needs `relay_price`; both need the node to have a
  dedicated relayer key in `relayer_key_path`. Envelopes need neither. A node
  whose dashboard is not public takes nothing without its login. One that has
  no login set takes whoever reaches its API for the operator.
- **Only a login makes someone the operator.** On a public node that has none,
  nobody can show that the node is theirs. There everyone sends as a visitor,
  and the API routes that send with the node's relayer key answer nobody.
- **The outcome** is on the same page. "Look again" asks for it by the
  transaction's id, for about 990 blocks, and costs no check. It says nothing of
  a transaction that another miner is to announce for this node. The node keeps
  no accounts and no list of its visitors.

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

A relayer can ask up to about what the envelope would cost the sender extra,
the 100% rows above: about 361,650 sat ($1.81) for a small transaction and
2,945,000 sat ($14.73) for the megabyte. How often depends on demand, so no
income is promised.

The envelope stays the right choice for a sender of a few transactions a
year, for one with no node, and for one who wants no miner to know who sent it.

#### Scenarios

| Who | What happens |
|---|---|
| A Bitaxe owner with their own node sends one | Private, the default: another miner checks it and announces it with their own relayer key, and the next pool block mines it; free, and the pool does not learn who sent it |
| No relayer takes it | The sender's node tries up to three, then stops and says so: Private again later, the envelope, or Fast (their wallet-signed ticket), if the sender picks it |
| The sender's node has no Tor | Private works the same: the bytes come to the pool from the relayer |
| The transaction is a time-sensitive trade | Either button: nobody outside the pool sees it first, but pool nodes hold it until a pool block, a median of 14 blocks at 5% of hashrate; a trade that cannot be seen that long is exposed |
| The sender lied about the fee in the request | The relayer's check finds out and nothing is announced; that relayer takes no swap or note from the sender's key for a week |
| The sender's node goes away before the relayer has the bytes | Nothing is announced; a node keeps these requests in memory only, so the transaction has to be handed in again |
| The sender's Bitaxe stops | Notes already sent live to their expiry; Fast is gone once its last share is a week old |
| The Bitaxe loses its connection for a night | Nothing lost: its shares stay in the week and the notes go on |
| The Bitaxe mined one day, then stopped | Fast for a week, any number of notes that get mined, and 2 or 3 lost races allowed; then nothing until it mines again |
| A miner sends valid transactions and spends their inputs elsewhere first | Each lost race uses the key's allowance, two per weak share; then Fast pauses until the key has more shares. With 1% of the pool's work a key can lose 341 an hour at today's hashrate and the pool at 10%, which keeps a node's check busy 1.2% of the time with a hash-heavy megabyte each, 9.5% with transactions that take a second each, and about 35% with the slowest megabyte in the lab's table, 3.7 seconds; meanwhile only other notes wait |
| The Bitaxe is new | No Fast until its first weak share counts, 18 hours on average today with the pool at 10%; meanwhile the sender's own node mines it in any block it finds, and the envelope or a paid relayer reaches the rest |
| A Bitaxe on someone else's node | Its owner opens the page of a public node, signs one line in their wallet, and that node announces the transaction with its own key; free, and the pool does not learn who sent it |
| The Bitaxe was given no share address | The node it mines on owns its shares and takes no other share address, so its owner has no key that answers for them: mine on a node that leaves `miner_address` unset, with your own address after `p2p=`, or send as someone who does not mine |
| Someone copies the signature | It holds for one transaction and one look: the copy does what the miner asked for, or uses one of that miner's allowance at the node it is handed to |
| Strangers flood the page of a public node | Nothing is checked before something answers for it; visitors wait in places of their own |
| A non-miner now and then | The page of a public node: its operator's price, or the envelope with its fee and twice the bar |
| A non-miner often | The page shows what an envelope costs and links the table of when a Bitaxe pays off; or a relayer announces it for up to about what the envelope would cost extra |
| Someone asks relayers to pass on junk | The relayer checks before signing, so nothing reaches the pool; it is a false claim, and the asker's key loses swaps and Fast at that relayer for a week |
| A relayed transaction loses an honest race | An input was spent first: it uses one of the asker's allowance at the relayer, and one of the relayer's in the pool if it was announced already |
| A relayer lies about a fee | It cannot gain: it computes the fee from the inputs itself, and a false claim costs its key Fast for a week |
| A relayer takes swaps and never announces | The asker sees no note within the deadline, asks another and leaves this one alone for a day |
| A relayer uses what the request showed, or tells someone | The relayer sees it seconds before every other pool node does; without an announcement, more than five minutes before, until the node asks the next one. A trade that must not be seen while it waits is exposed on every route here |
| A big miner splits the work across many keys | The allowance and relayer picks follow work and there is no floor per key, so it gains nothing |
| A miner names an envelope transaction in a note to lower its bar | At a node that holds it nothing changes: it keeps the route by which that node first saw it. A node that refused it, because it pays less than an envelope has to, checks it again at a note's bar |
| A reorg undoes the block that mined the transaction | Out-of-band services hold it again at once; payees wait a few more blocks |
| A non-miner tries to ask for a swap | Refused: a swap request needs a share key with work in the last week |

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

- Fast follows the key that did the work: the `miner_address` in each share
  header, weak shares included. Bought payout rights do not count, or Fast
  could be bought without mining.
- Work is counted over the last week of shares (60,480 share heights), below
  a fixed depth, the 100-share maturity point, so every listener reaches the
  same answer. Uncles count too. Nodes keep whole weak shares for about 14
  days, so the week is always there.
- An announcement made while the key had work in the last week stays valid
  until its own expiry at every node that took it, even if that work later
  ages out. A node that hears of it only after that does not take it.
- A key may send any number of notes. A note whose transaction is mined, or
  is still waiting for room, costs nothing.
- Penalties are split. A note whose size or fee claim is false costs the
  signing key Fast for a week. A transaction that fails only because an
  input was already spent (`bad-txns-inputs-missingorspent`) uses one of the
  key's allowance, about two per weak share in the last week: that is an
  honest race on a shared coin, and the allowance stops a key from making
  nodes check for free by racing itself. Any other
  consensus failure counts as a false claim; a signer who saw the
  transaction checked it first, so only a liar pays. Without the split, no
  one would relay for others.
- What one listener does not take although it is valid (more inputs than its
  cap, a fee under its bar once the check is timed) and a payload that no peer
  delivers use one of the allowance too. That is no lie, since a signer cannot
  know every node's settings, but it made the listener work for nothing. A
  note for more bytes than the next block has room for is not looked at, and
  costs nothing.
- A coin that seems spent, a rule that seems broken or a transaction that is
  public already may only mean that the listener is a block behind the signer.
  It looks once more after the next block before the key pays. A transaction
  mined after its note came costs nothing.
- A relayer answers for the notes it signs, like any signer, so it checks a
  transaction before it signs. What a swap request costs, it costs the
  asker's key, and only at that relayer.
- Bytes come only from a peer that announced them or asked for the relay, and
  only if they hash to the id. Unasked-for bytes are ignored.
- A miner may announce other people's transactions with their key, for free or
  for a price. That is the relayer market, and it pays small miners (see
  [Making mining the better deal](#making-mining-the-better-deal)).
- The miner's node is online anyway and serves the bytes, so the miner path
  does not need the sender to stay reachable.
- Privacy: Fast carries a wallet-signed ticket that proves the share key. It is not the payout address's key
  unless the miner made the share address from it (the code never derives one
  from the other), but every share header carries both, so a share-key
  signature links the transaction to that mining identity and its payout
  address. Private, the default (relay swap), has
  another miner sign instead, and only the miners it asks, at most three,
  learn who asked. A sender
  who wants no miner to know uses the envelope, which carries no mining key.
- Each listener counts a key's lost races itself, in a local ledger that
  needs no shared rule. Each listener's queue stays bounded and ordered by
  fee: past 256 notes the one with the lowest claimed fee is dropped. A
  block's room still limits what goes in, so a paying transaction waits: a
  node holds up to 8 MB of them, lets another 8 MB wait, and past that forgets
  the one that pays least per byte. One that neither has room for is not kept,
  and its sender is told to send it again. Those that lost a coin to a public
  spend are remembered apart, up to as many bytes as are held, in case a reorg
  brings the coin back. They take no room from those that can be mined.
- When a transaction that came in an envelope conflicts with the mempool, the
  sidecar sends the double-spend proof as soon as it has the transaction's
  bytes. The commit alone names no coin.
- Announcements between pool peers are a new message, type 18 of P2P message
  version 2. A node sends it only to peers that give version 2 in their
  handshake, so older nodes never see it and keep peering. It is not a
  share-chain rule change. See [Between pool nodes](#between-pool-nodes).

## What the out-of-band service does

Whatever way a transaction came in:

1. **Find it.** From an announcement that clears the bar (fetch on the same
   connection, with a size cap and a timeout), or from an envelope: its
   commit confirmed in a block,
   burning at least the node's price for the claimed size, and its bytes from
   any peer before the next block, fetched in order of the amount burned.
2. **Rebuild and match.** The bytes must hash to the announced or noted txid.
3. **Rules that need no script.** Input count cap, before any coin is looked
   up. Inputs confirmed or inside the same package. Unspent, counting the
   mempool. The fee is inputs minus outputs, for each transaction of a
   package; an announced fee that turns out lower is a lie.
4. **The bar.** The fee must cover the transaction's cost to the miner:
   `fee >= ordinary fee + margin x hops x expected loss per hop`, where the
   expected loss comes from the delay the transaction adds to a block's spread
   (size and measured check time). The loss is counted on the block's whole
   reward, the template's coinbase value: an orphan loses its fees as well as
   the subsidy. The lab's numbers and settings are in
   [Lab results](lab.md#cost-of-a-slow-transaction).
5. **Consensus check.** A block proposal (BIP 22/23) of a coinbase plus the
   transaction, with the coinbase claiming subsidy plus the fee. The subsidy
   is the template's coinbase value less the fees it lists. One call
   proves the transaction valid and the fee real. A Template Provider does not
   say what its transactions pay, so on its template the coinbase claims the
   transaction's own fee alone, and the check of the whole block (step 7)
   proves it. Time the call: the time goes
   into the bar. The first check of a transaction counts, since a node keeps the
   signatures it found good and is faster at the next. Which transaction of a
   package was the slow one is not known, so each stands for the time of the
   whole check. A high fee never overrides consensus.
6. **Hold it** and add it to templates by fee per byte, highest first, within
   one block's room: a count, total check time, the block size limit, and
   SigChecks. When the node's own transactions fill the block, the cheapest of
   them make way for a held one that pays more than they do together, as they
   would for one the node relayed. The parent of a transaction that stays never
   makes way, and one that conflicts with a held transaction wins even when it
   makes way. What does not fit waits for the next block; a valid transaction
   that pays is not refused for being slow while the node can check it at all
   (see [Unusual scripts](#unusual-scripts)), or for being big while a block
   can hold it. One that takes longer to check than a whole block's room for
   it goes in alone. Insert in canonical (txid) order, and the coinbase value
   gains the fees that came and loses those that went.

   The pool's coinbase has room too: as many bytes as it took in the last
   jobs, and 1,000 to spare. What it pushes out of a full block goes in any
   case, so no held transaction has to pay for that. If it grows past its room
   after all, the job gives up its cheapest transactions, held ones too, and
   claims the fees of those left. So each transaction of a package is listed
   with the fee it pays itself.

   A held transaction whose coin a reorg put back into the mempool waits until
   a block holds that coin again. Until then the transaction it spends from
   may make way for another, and the block would not be valid. The same goes
   for one that spends a coin of another held transaction, when a reorg undoes
   that one's block: the coin is gone until that one is mined again, which is
   no lost race.

   No node tells how many SigChecks a transaction runs, so it is counted at
   the most its bytes allow: one for each 32.5 bytes of an input, which is
   what BCH's VM limits leave room for, and 3,000 at most. That is often far
   too many. It can be more than a whole small block has: on chipnet (200 kB
   and 1,418 SigChecks) for one transaction, on mainnet once it has one-minute
   blocks (3.2 MB at least, and about 22,700) for a package of eight or more.
   So one transaction of each template may go over what is left, and the check
   of the whole block decides.
7. **Check the whole block** with a proposal whenever the tip or the held
   transactions in it have changed. When one of them went over the SigChecks
   left, check again as soon as a new template leaves fewer, and on a Template
   Provider's template each time, since it does not say what its own run. If
   the check fails, find and drop the transaction that fails alone. If none
   does, the one that went over the SigChecks left stays held and waits for a
   block with more of them.
8. **Relay** an accepted transaction to pool peers, so whichever node finds the
   block can include it. One handed in without saying how to announce it stays
   on this node. Never relay one that failed any check.

### Packages

- A note and an envelope's commit both name the package by one hash over its
  txids in parent-to-child order, plus the total
  size: double SHA-256 over the 32-byte txids joined parent first, each in
  its internal byte order (the reverse of how it is displayed). A single
  transaction is named by its txid.
- The fee is checked for the whole package against total size and check time.
  A cheap parent can ride on a child that pays well.
- One block proposal with the whole package is the validity check.
- All or nothing, with caps on count and bytes: at most 25 transactions, as in
  the lab, each of up to 1,000,000 bytes, and 8 MB in all by default
  (`max_held_bytes`).
- A package is mined once the chain holds its last transactions, those that no
  other in it spends. When only another part of it is public, it can no longer
  be mined as a whole and counts as a lost race. Once a block holds that part,
  the sender hands in the rest alone.

### Between pool nodes

How nodes pass payloads to each other, and why. The bytes, the limits and the
order of a node's checks are in the porting specification
([02](../porting/spec/02-wire-messages.md) section 6.16,
[08](../porting/spec/08-sync-and-relay.md) section 12a).

- **A node offers only what it took itself.** Its own service checked the
  payload first: rules, block proposal, bar. So a payload that fails stops at
  the first node, and an honest node can answer for everything it announces.
- **The cheapest checks come first.** A listener drops a note for its expiry,
  its size, its claimed fee or its key's allowance before it checks the
  signature, and checks only so many signatures for one peer. It fetches
  nothing before the signature holds.
- **The listener fetches the bytes,** in parts of at most 256 KiB, on the
  connection it already has with a peer that announced them. A note names no
  address to fetch from, so nobody can point the pool's nodes at someone
  else, and a peer on Tor or I2P is asked over Tor or I2P.
- **Whoever is at fault pays.** A peer that sends a note with a bad signature,
  bytes that are not the payload's, or nothing three times in a row is not
  listened to about payloads for a day. Its shares still count: the
  connection stays, and its address is not banned, since many peers can share
  one address behind Tor or I2P. A key pays for what it signed
  ([Ticket rules](#ticket-rules)).
- **One false announcement does not keep a payload out.** The notes of up to
  five keys and an envelope may announce the same payload. Each is judged by
  itself, and a payload that one peer does not deliver is asked of the next.
- **Envelopes first, by the amount burned,** because their bytes are late after
  the next block; then notes, by claimed fee. Each kind has fetches of its
  own, so slow notes do not hold up an envelope. The service checks one
  payload of the pool's at a time, and the operator's own do not wait behind
  them.
- **Nodes ask for what they missed.** A node asks a peer for its notes when the
  peer joins, and one peer every ten minutes after that. A note dropped because
  its key had no counted work yet is asked of the first peer that sent it once
  more when the next count, every 30 seconds, gives the key work, and
  forgotten if it still has none, so a miner's first ticket is not left for
  the ten-minute round; that round keeps its own ten-minute clock, and these
  questions do not put it off.
- **The relayer key is a dedicated key the node makes for itself**
  (`relayer_key_path`), a 32-byte secret key in a file only its owner can read;
  the node logs the share address that goes with it. It never reads a wallet
  key export or asks for a wallet key. Sending from the node's own page uses the
  miner's wallet signature, not this key; a node without `relayer_key_path` still takes
  the pool's payloads and passes them on, and still sends for its operator with
  a wallet ticket. A note the node signs as a relayer ends 990 blocks ahead,
  ten short of the limit since other nodes may be behind it. While the
  transaction is still held, the note is signed again, but not one signed for
  another miner.
- **A node remembers for about 990 blocks why it gave a payload up,** so it can
  answer whoever asks again without another check.

**Known limits.**

- A miner with enough work in the week can announce payloads that its own
  peers deliver slowly or not at all, and so hold up other notes at the nodes
  it connects to. Each one uses its allowance, and three in a row end the
  listening to that peer. Envelopes are not held up.
- Those who pay a relayer wait for one another: it takes one such payload at a
  time, so a stranger whose bytes come slowly holds up the next one until the
  time for a fetch is over. Miners' requests, notes and envelopes do not wait
  behind them.
- What a key lost is kept in memory. After a restart, somebody can send a node
  old notes that are still open, and each costs its key one more at that node.
- The transactions a node holds are kept in memory too. After a restart it asks
  its peers for their notes and fetches those transactions again. One that it
  alone held has to be handed in again, and an envelope from before the newest
  block stays with the nodes that have it.

### Template sources

- `template_source = "rpc"` and `"sv2"`: the node holds the template's
  transactions, so the out-of-band service can insert and check. With `"sv2"`
  the Template Provider names neither the fees nor the SigChecks of its
  transactions. So none of them makes way for a held one, their SigChecks are
  counted at the most their bytes allow too, and the room the provider was
  asked to leave to the coinbase stays free.
- `template_source = "rpc_light"`: off. The node holds no transactions, so the
  whole block cannot be checked, and BCHN does not check the scripts of
  `additional_txs`.
- Coinbase-Only Job Declaration miners build their own blocks and do not carry
  these transactions. Full-Template Job Declaration clients need the
  out-of-band service on their side.
- Publish the plain template at once and the one with held transactions when
  its checks are back, so miners never wait on a check. After a new block it
  goes out before the node is asked about any coin. When the same held
  transactions passed on the same tip before, the new template goes out with
  them at once and not plain first, unless it needs a check for one that went
  over the SigChecks left (step 7). On chipnet that decides whether they are
  mined: two minutes after a block anyone may mine the next one at the lowest
  difficulty, and a miner finds it on the first job.

### Unusual scripts

The out-of-band service never asks why relay refused a transaction, only
whether it is valid and whether it pays. Price by size and measured check time;
no cap per transaction but the time the node has for a check, 10 seconds. BCH's
VM limits already bound a valid transaction's script work by its size: the
lab's hash-heavy transaction of 974,144 bytes checked in 137 to 139 ms, and the
slowest megabyte in its table takes 1.9 to 3.7 seconds. So on a machine like
the lab's only a package of several such megabytes gets there. A heavy
transaction pays more, and if a block's room is full it waits for the next one.
Covenants and large contracts are customers, not a risk to refuse.

What the node is not through in that time is refused, and not tried again with
each template. A check holds the node's main lock, so no template comes
meanwhile, and the node keeps the signatures it found good but not whole
scripts, so the next check takes as long. The time counts from when the node
has answered another question, which waits for the same lock: a node that is
busy, with a new block for example, has given no verdict, and the transaction
is checked again later. A whole block has 20 seconds. After a check without an
answer the service asks for none for three times as long as it waited for it,
and passes templates on meanwhile.

## Protecting 0-conf

These are on in every preset, and no setting changes them. The page "Get a
transaction mined" says so in plain words: a public payment wins, and no fee
replaces a transaction. Two of them need a connection to the node that is not
set by default: double-spend proofs go out only with `node_p2p_address` under
`[stratum]`, and only with `zmqpubrawtx` under `[out_of_band]` is a public
spend seen at once and not with the next template. Nothing outside an
out-of-band service can enforce them: a greedy one earns more by ignoring them.
That is why they ship on, and why no preset turns them off.

- **The public mempool always wins** a conflict, whichever arrived first. A
  held transaction is dropped as soon as a conflicting one appears there.
  Otherwise a transaction sent only to miners is a double-spend against 0-conf
  that no proof can show.
- **No replacement.** A held transaction is never swapped for a higher-fee one
  that spends the same coins.
- **No fee auction inside a block.** Between two refused transactions on the
  same coin, the one first seen holds, whatever the later one pays. For
  envelopes that is the one whose commit confirmed in the earlier block: with
  the one-block deadline, its bytes were out before the later commit
  confirmed. Two whose commits confirm in the same block are settled by a
  draw: the one with the lowest hash of the confirming block's hash and its
  txid holds. A rival counts only if its bytes arrived in time and it passed
  every check, the bar included. No fee enters, so it is not an auction, and
  every out-of-band service reaches the same answer. Not txid order: senders
  can grind txids. A griefer who commits a rival every block wins only some
  draws and pays the full price each time.
- **Clean jobs.** Dropping a held transaction is not enough, because a block
  found on a job handed out earlier still carries it (shown in the lab). When a
  held transaction is dropped, the out-of-band service replaces its live jobs
  at once with `clean_jobs`, and removes the jobs that carry it from the job
  tracker. A miner may still send a share for one of its channel's newest 32
  jobs, about two minutes of work, and the node submits it as a block if it
  meets the network target (`stratum/sv2/mining.rs`). Without the removal a rig
  that ignores `clean_jobs` could still get a dropped transaction mined; with
  it, a share for such a job is refused as stale. The new jobs go out before
  the node is asked what became of the transaction, and are always made from
  the newest template.
- **Reorgs.** A reorg can undo a block that mined a held transaction, and then
  a public spend could win again. Out-of-band services hold such a transaction
  again at once, and mine it once a block holds the coins it spends. Payees of
  these transactions should wait a few more blocks.
- **Follow the mempool live.** With `zmqpubrawtx` set under `[out_of_band]` the
  service reads its node's feed of raw transactions (BCHN `-zmqpubrawtx`) and
  drops a held transaction as soon as a public one spends its coin. When that
  is the held transaction itself, as in each block that mines one, its jobs
  stay: they are good. A package's stay once all of it is public; until then a
  payment can still take the coins of the rest. The feed is not set by default;
  without it the service looks up the held coins at every template, so a public
  spend is found with the next one.
- **The sidecar builds and sends the double-spend proof.** A node refuses a
  non-standard transaction before its double-spend path, so it never makes the
  proof. The sidecar holds both spends, builds the proof and sends it to peers
  in the network's double-spend proof message: wire name `dsproof-beta` in
  BCHN, Knuth and Flowee today. No node tells a peer the name, by RPC or
  P2P, so it is a setting (`double_spend_proof_message`, default
  `dsproof-beta`), not a constant in the code. BCHN has RPCs to read proofs
  and none to submit one, so the service sends each proof to its own node as
  a peer, on a short connection of its own, and the node relays it. It does so
  whether it learned of the payment from the feed, from a template or from a
  coin it found spent, and for each coin the two share that a proof can be made
  for.
- **Take P2PKH coins and send proofs.** A payload may spend P2PKH coins by
  default, and the sidecar sends the double-spend proof when one conflicts
  with a public payment. Proofs cover P2PKH coins only. For other coins the
  mempool-wins rule still holds, but merchants get no warning.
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
  miner will include the transaction. Out-of-band services rank by in-band fee
  only.
- A relay fee to the miner who announces is the same kind of output, but that
  miner is paid whoever finds the block, because every out-of-band service
  includes the transaction on its in-band fee.

### Two fees

| Fee | Who pays | What it buys | Who gets it |
|---|---|---|---|
| The transaction's own fee | Everyone, on both routes | Inclusion: more out-of-band services whose bar it clears, and a place ahead when caps are reached | The pool, through PPLNS |
| The commit's price | Envelope users | Entry: the anti-spam ticket | Nobody: it is burned |
| A relay fee, if any | A sender who uses a relayer | The relayer's note | The relayer, through an output of the transaction |

A sender who wants it sooner raises the transaction's own fee. That never
buys replacing a public payment, beating another payload on the same coin, or
passing the consensus check. Burning more than the price buys only an
earlier fetch when many commits arrive at once.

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
window. The bar and the block's room for check time are how an out-of-band
service protects its own blocks. It is the same freedom any solo miner has
today.

## Operator experience

Approved by the maintainer on 10 December. Most operators never change a
setting, so the default is the design. It should be generous, and it should
speak in money.

- **One switch, on by default:** "Earn extra fees from special transactions".
  It is `preset` under `[out_of_band]`.
- **Presets, not numbers.** The node works out the bar itself, from the check
  time it measured, the block propagation and the current block reward. A
  preset says how many times that cost a transaction has to pay, and how much
  room a block gives them:

  | Preset | Margin of the bar | Transactions in a block | Check time in a block | Least fee, 1 kB | Least fee, 1 MB |
  |---|---|---|---|---|---|
  | Max earnings | 1.5 | 50 | 2 s | 0.0019 BCH | 0.015 BCH |
  | **Balanced** (default) | 3 | 20 | 1 s | 0.0037 BCH | 0.020 BCH |
  | Careful | 10 | 5 | 0.25 s | 0.0124 BCH | 0.044 BCH |
  | Off | | | | | |

  The least fees are the lab's cost bar (`cargo out-of-band-lab cost-bar
  --margin`) for a transaction refused for its form only and for the lab's
  hash-heavy megabyte. Balanced has the lab's numbers. The other two are a
  choice to both sides of it, not a measurement. A raw value set by hand
  replaces the preset's.
- **Max earnings does not lower what the pool asks.** A note reaches nodes with
  every preset, and most have the default. So a quote names the bar of the
  default settings when this node's own is lower. Careful nodes ask more than
  that; what clears the default bar is not mined in their blocks.
- **The dashboard shows earnings:** what the pool earned with these
  transactions and how many it mined, and to the operator what waits for a
  block and the largest fee among it.
- **The figure is the whole pool's,** not a per-node "you would have earned"
  tally. A node's own switch changes only the blocks it finds, so its own gain
  from watching scales with the square of its share of the pool (toorik2's
  arithmetic: q x s^2 x F for a pool with share q of BCH, a node with share s
  of the pool and a fee F). For a tiny node that tally is near zero and would
  push operators to turn the switch off. What keeps default-on working is that
  watching costs next to nothing, so the dashboard shows what the pool earns
  together. Each node keeps what it saw mined and counts a transaction while
  its block is one of the pool's; a block that a reorg takes off the chain no
  longer counts. The figure is what these transactions paid. In a full block
  it leaves out what the public ones that made way would have.
- **Always on:** the consensus check, first seen with the public mempool
  winning, and no replacement. There is no setting for any of them, and the
  page says so of the last two. Double-spend proofs go out only when
  `node_p2p_address` is set under `[stratum]`, which it is not by default.
- **For senders, a "Get a transaction mined" page** on the dashboard:
  1. Paste the signed transaction and press "Check it". The node runs its
     checks and holds nothing.
  2. The answer: what it pays, the least it must pay, and how much is missing.
     If it pays enough, how often the pool finds a block now, and how many of
     its blocks the pool needed for the last transactions like it. That is the
     estimate of who includes, from the pool's own blocks: a commit names only
     a txid, so commits alone cannot show who included what.
  3. The ways in, each with what it costs and who learns what. A miner has two
     buttons: Private (the default: free, and only the miners it asks, at most
     three, learn who sent it) and Fast (their wallet-signed ticket, if they
     pick it). Both forms also take a WizardConnect or WalletConnect HD
     signature in place of a pasted one; the WalletConnect session is kept in
     memory between tickets. CashConnect pairing and its template action are
     implemented too, but CashConnect v1 signs with a sandboxed key that cannot
     answer for a share address. Behind
     them:
     pay a miner who announces for a price, with their prices and addresses;
     keep it on this node; and the envelope, with the script of its commit and
     what it costs more than a mining key. A way that is closed says why: no
     miner who does it now, no template to sign against, or after sending, the
     key behind the wallet signature has no share in the last week.
  4. After sending, where it is, with a link that tells later what became of it;
     and how far another miner is with each transaction sent through one.

  On a public node a visitor gets the page without the login: one button,
  "Send it", and below it what sending takes for each kind of sender, whoever
  mines first ([Sending from a public node](#sending-from-a-public-node)). What
  the node sends for itself stays behind the login, because it signs for the
  operator's miner with no relayer in between.
- **Relay swap:** on by default for a node with a dedicated relayer key, so that Private
  finds relayers. What a node relays is bounded by half of its relayer key's weekly
  allowance, and nobody keeps a tally of who relayed for whom.
- **Relay for others:** a price and an address (`relay_price`, where 0 is off,
  and `relay_address`). With a price set, the page shows the operator what
  relaying earned next to the extra fees.
- **Where it lives:** the P2Pool dashboard; the web app and the terminal app,
  which show the extra fees; the terminal app's config editor and the Umbrel
  apps, where the preset is one field. `GET /out_of_band/mined` answers the
  pool's figure to anyone who can read the dashboard, for other programs such
  as AxeOS or Pickaxe to show.

## Nodes

- **BCHN:** proposal checks work today. A proposal check holds the node's main
  lock, so checks belong on a second node: one of the operator's
  `[[submit_nodes]]` can do it.
- **Knuth:** proposal checks need draft
  [k-nuth/kth#1169](https://github.com/k-nuth/kth/pull/1169). Knuth accepts
  transactions of 63 and 64 bytes, which BCHN refuses
  ([k-nuth/kth#1128](https://github.com/k-nuth/kth/issues/1128)). Until that is
  fixed, an out-of-band service on Knuth alone refuses transactions under 65
  bytes itself. Knuth's own mempool takes what BCHN refuses, so a miner on
  Knuth can also be handed such a transaction directly.
- **BCHD and Flowee:** not tested.
- **An out-of-band service inside BCHN or Knuth** is not planned. The issue
  suggests it, and the lab's `unwrap.patch` helped because stock nodes had
  relayed the chunks. With the envelope only a commit, nodes outside the pool
  never see the bytes, so the bar keeps its hops term either way.

## Open questions

- **The week at higher hashrate.** With the pool at 10% and one-minute
  blocks, a Bitaxe has no weak share in the last week 0.01% of the time today
  and 2.4% at ten times today's hashrate, but 52% at 100 times and 78% at
  Bitcoin's (`cargo payout-sim --scenario ticket`). So the
  week holds to about ten times today's hashrate. Past that, a Bitaxe's pay
  fails too (46% of months without a payment at Bitcoin's hashrate), and
  Fast follows whatever fixes small-miner pay, because it is counted in weak
  shares. A longer lookback was turned down: a week is how long a penalty or
  a mistake should last, and four weeks is too long if something goes wrong.
- **Fast and private together,** later and only if senders ask. The node
  could mine each share under a new share key and payout address from the
  same wallet, and sign each note with a key used once. No spam cost: the
  allowance still comes from real shares, split across keys. The costs: a new key counts
  only after its share is 100 shares deep (about 17 minutes); payouts split
  across many addresses, more of them below the payout levels and paid by the
  draw; merging those coins later links them again; about 34 coinbase bytes
  per extra payee; and at most one private note per share in the last week. Peers
  can still see that the keys' shares come from one node.
- **How long** a held transaction may sit in templates, and how many odd
  transactions one node checks per template.
- **A cost that does not move with load.** The service times each check on the
  wall clock, as the lab did, so a busy node asks more. Pricing by the VM's
  operation cost and SigChecks would be better; a proposal returns only yes or
  a reason today.
- **What would prove the design wrong:** operators turn the out-of-band service
  off rather than run it; honest announcements cannot beat spam without a
  ticket that costs more than the fee; fetches become the denial-of-service
  path; included transactions produce blocks other nodes are slow to accept.

## Decision log

| Date | Where | What was settled |
|---|---|---|
| 9 Dec 2026 | toorik2's design note | The envelope carrier, the watcher, the bar formula |
| 10 Dec 2026 | #194 body and reply | Three ways in; share-key ticket as the default; hash stamp dropped; coin bond from the transaction's own input |
| 10 Dec 2026 | #194 body and reply | ASIC owners are not griefers; share ticket ahead of a bond; the 11 ticket rules |
| 10 Dec 2026 | #194 body and reply | Packages; price by check time with a cap; public mempool wins; no replacement; first-seen and double-spend proofs required; proof name taken from the node |
| 10 Dec 2026 | #194 body and reply | No forfeitable bond, no builder payment, fees only; paid big transactions welcome |
| 10 Dec 2026 | #194 body and reply | Operator experience: one switch, presets, always-on protections, "Get a transaction mined" |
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
| 11 Dec 2026 | toorik2's review, lab `dddc9e9` | The commit's price is burned (no extra bytes); bytes before the next block or the commit is void; same-block conflicts settled by a draw; one commit per transaction; a package named by one hash; slots over a one-week lookback, about two per weak share; a blind relayer's failures other than a lost race go to the asker; a transaction keeps its first route; relayers picked by work; jobs holding a dropped transaction removed; held again after a reorg; no watcher inside the node |
| 11 Dec 2026 | Maintainer | No check-time cap per transaction: a valid transaction that pays is never refused, only made to wait for room in a block |
| 11 Dec 2026 | Maintainer | Slots are a weekly total: each note numbered, a number used once a week, a number used twice costs the key its slots; a lost connection loses nothing; the week holds to about ten times today's hashrate |
| 11 Dec 2026 | Maintainer | Miners have the privilege: any number of notes whose transactions are mined; only lost races use an allowance, about two per weak share in the last week; note numbers dropped; the week stays, as four weeks is too long if something goes wrong |
| 17 Dec 2026 | Maintainer | P2PKH payloads by default: the watcher takes P2PKH coins and sends double-spend proofs, refusing only P2PKH inputs signed with `SIGHASH_UTXOS`; toorik2's lab default of refusing every P2PKH input is not taken |
| 17 Dec 2026 | Watcher build, PR #297 | The bar's block reward is the template's coinbase value, subsidy and fees; a proposal's subsidy is that value less the listed fees; a package is named by double SHA-256 over its txids, parent first, in internal byte order |
| 17 Dec 2026 | Maintainer | Named the out-of-band service in code and docs (`out_of_band::service`, `OutOfBand`), the same name as the `[out_of_band]` settings and the `/out_of_band` API; "watcher" stays only for toorik2's lab and the rows above |
| 17 Dec 2026 | Build, PR #297 | Reorgs: mined payloads are kept for 10 blocks, BCHN's default `-maxreorgdepth`, because BCHN finalizes a block with 10 on top and refuses a reorg that would replace it |
| 18 Dec 2026 | Maintainer, PR #297 | Reorg depth in ticks, not blocks: with one-minute blocks BCHN finalizes 6,000 ticks deep (`-maxreorgticks`, 100 one-minute blocks, BCHN MR !2184) and only once it has known the header for two hours, so mined payloads are kept until both hold; the 17 Dec row's 10 blocks held only for ten-minute blocks |
| 18 Dec 2026 | Build, PR #297 | Waiting and no-verdict stores as in the lab, 8 MB each; a transaction with no verdict is kept and checked again with the next template instead of being sent back; one spending a coin a held transaction spends is still refused at once, before any proposal, where the lab kept it waiting: first seen holds, and a refusal costs the node nothing |
| 18 Dec 2026 | Build, PR #297 | Double-spend proofs: no node gives the message name, by RPC or P2P, so it is a setting defaulting to `dsproof-beta` (BCHN, Knuth and Flowee); each proof goes to the service's own node over `node_p2p_address` on a connection of its own, ended by a ping and its pong; a proof is made only when the confirmed coin is P2PKH, as BCHN scores a peer that sends a proof it finds invalid; one proof per coin; none once the public spend is mined |
| 19 Dec 2026 | Build, PR #297 | Envelope commits: output 0 of the commit is `OP_RETURN` and four minimal pushes, tag `P194` (the lab's), the id (txid, or the package hash), the size and the expiry height, both four bytes little endian: 44 bytes of data, 49 of script, for a single transaction and a package alike (the lab's one-push probe of a package, 47 bytes, also carried a count, which the size and the hash make unneeded). The node's price defaults to the ordinary fee, 1 sat per claimed byte, so the bytes are paid for once more, as the lab's chunks paid to carry them; the claimed bytes per block are capped at 8 MB, the store the bytes go to first; the expiry is after the commit's block and at most 1,000 blocks ahead, as in the lab. Only the tip's commits are open, so bytes after the next block find none. A second commit for a payload already here may put its expiry off, never bring it forward, as in the lab |
| 20 Dec 2026 | Build, PR #297 | Rival envelopes: an earlier commit block beats a later one, and within one block the lowest double SHA-256 of the confirming block hash and the payload id (both 32 bytes in internal byte order, compared byte by byte) wins; a rival counts only once its bytes arrive on time and pass every check including the bar; a displaced loser is dropped with clean jobs and forgotten, not kept waiting; a later commit extending expiry keeps the original confirming block and height |
| 20 Dec 2026 | Build, PR #297 | Envelope mempool proofs: commits carry no inputs or signatures, so proofs fire when the envelope bytes arrive (or while unchecked). The service caches recent public spends from the live feed (4 MB, cleared as blocks mine them) so conflicts between template refreshes still find the payment, checks every conflicting input, and verifies both P2PKH signatures locally before sending so a forged payload cannot score the node |
| 22 Dec 2026 | Build, PR #297 | An envelope's commit names its payload by id and size together: commits in one block that name the same are one, with the highest burn and the latest expiry, and one with another size stands beside them, so a false commit voids nobody's envelope |
| 22 Dec 2026 | Build, PR #297 | A note is a signed claim of 135 bytes: version 1, purpose, id, fee, size, expiry, a 65-byte message signature and the recovered key hash. The signature covers the signed line with the network, so a note holds on one network and is never a transaction's signature. Type 18 of P2P message version 2, so nodes on version 1 keep peering and no flag day is needed |
| 22 Dec 2026 | Build, PR #297 | Between pool nodes: a node offers only what its own service took; the listener fetches in parts on the connection it has; a peer at fault is not listened to about payloads for a day, with no disconnection and no address ban. Work is counted over the 60,480 share heights that end 100 below the tip, uncles and weak shares included. The allowance is two for each weak share's worth, used by a lost race, by what only the listener's own settings refuse and by a payload no peer delivers, after one more look at the next block. The node signs with its dedicated relayer key (`relayer_key_path`), or the note is signed elsewhere (`p2poolv2_cli out-of-band sign-note`) |
| 23 Dec 2026 | Build, PR #297 | Relay swap: the relayer checks before signing, in place of the blind relayer of 11 Dec. The asker lends the bytes on the connection the two have; the relayer's note is an ordinary one. No "bytes follow" notes, no bytes from strangers, no showing of the request to the pool and no Tor needed. A blind relayer would have had to name the asker to the whole pool on every failure, an honest lost race included. The cost: one miner sees the transaction seconds before the pool, and knows who asked |
| 23 Dec 2026 | Build, PR #297 | The swap request is the signed claim of a note with purpose 1, so the same code signs and checks both. A relayer has five minutes and a second for each 32 KiB; three relayers at most; no starting credit and no tally between nodes: swaps are bounded by half of the relayer's own allowance and by what the asker's key has left. The relayer is drawn by work and kept for a week |
| 23 Dec 2026 | Build, PR #297 | Paid relaying: an unsigned request, and an output of the transaction to the relayer's address of at least the price. One at a time, and after a check for nothing the next waits 60 times as long as it took, since there is no key to charge. At most half of what a node relays |
| 23 Dec 2026 | Build, PR #297 | A payload handed to a node stays on that node unless the request says how to announce it: fast, private, paid, a note or request signed elsewhere, or an envelope. The page picks Private for a miner |
| 23 Dec 2026 | Maintainer | The page is called "Get a transaction mined", and what a user reads says "transaction", never "tx" |
| 23 Dec 2026 | Maintainer | A public node's page takes transactions from its visitors, not only from its operator. The page and the documents count for each kind of user: a miner on their own P2Pool node, a miner on someone else's, someone who does not mine, and whoever runs the public node. Mining is the favoured way for all of them |
| 23 Dec 2026 | Build, PR #297 | A miner without a node signs a line of text in the wallet that owns their shares, in the format wallets have for messages, and the public node announces the transaction with its own key. So no message between nodes changes, no key leaves the wallet and no account is needed. One signature buys one look. Visitors wait in places of their own, those who mine apart from those who pay. No new setting: `relay_swap` and `relay_price` say what a node does for visitors too |
| 23 Dec 2026 | Build, PR #297 | The figure operators see is what the whole pool earned, kept in the store, not a per-node tally. What a node holds is shown to its operator only |
| 23 Dec 2026 | Build, PR #297 | `preset` replaces the unreleased `enabled`: `balanced` (the lab's numbers), `max_earnings`, `careful`, `off`; `margin`, `max_payloads` and `max_check_ms` set by hand replace the preset's. A quote asks the default settings' bar when this node's is lower, since most nodes ask that |
| 23 Dec 2026 | Build, PR #297 | Notes, after a review: asking a peer takes no fetch place and up to three are asked three seconds apart, so one silent peer holds up nobody; a payload that is already public costs its key one, unless it was mined after the note came; bytes that hash to the id and are no payload blame only the keys that gave that size, and bytes that do not hash to it only the peer that sent them; a payload that the node calls invalid is looked at once more after the next block, since the node may be a block behind |
| 24 Dec 2026 | Build, PR #297 | Two lost notes for each weak share stand, from the payout simulator (`ticket`, `ticket-load`): one would hold back 12% of the notes of a Bitaxe that sends ten a week and loses one in ten at ten times today's hashrate, two 4.6%, four 2.5%, and four lets an attacker cost nodes twice as much |
| 24 Dec 2026 | Build, PR #297 | After a review of the service: a package is mined once the chain holds its last transactions, and one that is public in part is a lost race; the first check of a transaction sets its price, since a node is faster at the next; one that takes longer than a block's whole check time goes into a block alone; a transaction dropped for a spent coin is kept for a reorg, but no longer shown as waiting |
| 24 Dec 2026 | Build, PR #297 | After a review of the public page: "Look again" tells what became of a transaction, from what a node remembers for about 990 blocks, and is silent about one that another miner is to announce for this node; a signature for a transaction that a block had already costs the visitor's key one, like a note; on a public node without a login the API routes that send with the node's key answer nobody (403, before the body is read); what the pool earned is read from the store at most twice a minute |
| 24 Dec 2026 | Build, PR #297 | After a second review: an envelope for a transaction that a node holds already has the node announce it and keep it until the envelope's expiry, where it was refused with its price burned; `send` tells up to 16 nodes at once of an envelope's transaction, and again every ten seconds, since a node forgets an id that its next block does not name; `commit` refuses what nodes take in no envelope; whoever hands in a transaction that spends the same coin as one held here is told so only after its check, and a visitor never which one it is; "Look again" also knows what only this node has, and an envelope's transaction after the next block; a package that is mined in two blocks adds nothing to what the pool earned, since the rest may have been sent once more alone |
| 24 Dec 2026 | Build, PR #297 | From the first run on chipnet: each transaction was counted at 3,000 SigChecks, the most consensus allows one, and a chipnet block may run 1,418 in all, so no template ever took one there. It is now counted at the most its bytes allow, one transaction of each template may go over what is left, and the check of the whole block decides. A template whose held transactions passed already goes out with them at once, and one that is larger than a block may be is refused in plain words |
| 24 Dec 2026 | Build, PR #297 | From the second run on chipnet: public transactions at about one satoshi a byte took 97 to 198 kB of its 200 kB blocks, and a held one of 108,887 bytes that paid 45 a byte stayed out of seven blocks its node found in 34 minutes, since held ones took only the room the node's own left. The node's cheapest transactions now make way for a held one that pays more than they do together. A public transaction that conflicts with a held one wins even when it makes way |
| 24 Dec 2026 | Build, PR #297 | A Template Provider names neither the fees nor the SigChecks of its transactions. The check of a transaction alone took those fees for subsidy, so a node on a provider would have called every transaction invalid once a public one paid a fee. The check claims the transaction's own fee alone now. None of the provider's transactions makes way, their SigChecks are counted at the most their bytes allow, and the room it leaves to the coinbase stays free |
| 24 Dec 2026 | Build, PR #297 | From the third run on chipnet, which mined all five: a node that follows the live feed is told each transaction of a new block, so every pool block with a held transaction in it looked like a public spend of that one's coin, and the jobs that held it were thrown away. The jobs stay now when the public transaction is the held one itself |
| 28 Dec 2026 | Own-node sending | Own-node sending uses a message signature over the ticket, as the public page does: the signed claim carries the signer's message signature and recovered key hash, with the purpose, fee, size and expiry in the signed line. The node holds no miner key and asks for no wallet key export. A node signs and relays for other miners only as an opt-in relayer role with a dedicated key (`relayer_key_path`), never the miner's wallet key |
| 28 Dec 2026 | Relayer key | The relayer key is a node-owned 32-byte secret key file (`relayer_key_path`, mode 600), made on the first opt-in and logged with its share address. The node never reads a wallet key export for it. It is a dedicated hot key for announcing for others, never a wallet or payout key |
| 25 Dec 2026 | Build, PR #297 | After the last review, so that no block is lost over a held transaction: each transaction of a package is listed with its own fee, since a job that the coinbase does not fit gives up its cheapest ones; a template leaves room for the pool's coinbase, and no held transaction pays for what that pushes out; on a Template Provider's template one that went over the SigChecks left is checked each time; one whose coin a reorg put back into the mempool waits for the block that holds it again; after a new block the plain template goes out before the node is asked anything |
| 25 Dec 2026 | Build, PR #297 | From the check of those changes: a transaction that the node cannot check in 10 seconds is refused, where it was checked again with each template and held up the node and the others every time; a node that gives no answer is left alone for three times as long; clean jobs are always on the newest block, and go out before the node is asked anything; a package's jobs stay only once all of it is public; transactions that lost a coin take no room from those that wait; a payment's proof goes out however the node learned of the payment; and one that spends a coin of another held one waits when a reorg undoes that one's block |
| 30 Dec 2026 | Build, part of #175 | The line a wallet signs names the base chain and the first eight characters of the genesis share hash: `P2Pool BCH chipnet (<genesis tag>): ...`. A share key is a key of the normal wallet, so the same one can own shares on two pools of one network, and a line that names only the network held on both. P2P message version 3: a version 2 node takes the new signatures for bad ones and stops listening for a day, so the two trade nothing out of band and keep peering for shares |
