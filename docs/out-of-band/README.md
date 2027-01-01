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
all of them. The note is signed with a ticket from the sender's wallet
(**Fast**, below) or with another miner's relayer key (**Private**, or paid
relaying). Senders use the page
"Get a transaction mined" on a node's dashboard: on their own node, or without
a login on a public node of someone else. The command line does it too.
Getting P2Pool running on mainnet stays first. Nothing here is a consensus
change or a share-chain rule.

## Who does what, in plain words

Two groups take part. **Senders** have an unusual transaction they want in a
block. **Miners in the pool**, with a Bitaxe or a big machine, put it in the
blocks they work on and share its fee.

### Senders

Everyone uses the same page, "Get a transaction mined" on the dashboard of a
P2Pool node. What sending takes depends on who you are, and mining in the pool
is always the better side to be on. One Bitaxe is enough:

| Who you are | What you do | What it costs you |
|---|---|---|
| You mine on your own P2Pool node | Open the page on your node, sign the line it shows in the wallet that owns your shares, and send it **Private** (the default) or **Fast** ([below](#private-and-fast)) | Nothing more: your miner earns pool payouts anyway |
| You mine on someone else's P2Pool node, with or without a Bitcoin Cash node of your own | Open the page on a public node of the pool. It shows a line to sign in your wallet, with the address that owns your shares ([below](#mining-on-a-node-that-is-not-yours)) | Nothing more |
| You do not mine | Open the page on a public node. Pay its operator through an output of your transaction, or use an **envelope**: a small transaction of your own that goes first and names this one | The operator's price, paid only if your transaction is mined. Or the envelope's price, which is burned, and twice the usual minimum fee |
| You send these often: an oracle, a DEX, a liquidity service | Buy one Bitaxe (about $100), and you are in the first or the second row for years | About $100 once, then electricity |
| You just bought a Bitaxe | Connect it. Until it finds its first weak share, do as someone who does not mine | Nothing more once it has found one: 18 hours on average with the pool at 10% of the hashrate, about an hour at 1% |
| You run a public node | The first row, once you sign in. Visitors use the same page without a login, signing their own lines in their wallets | Nothing more |
| You find a block yourself | Nothing: your own node's blocks carry your transaction, from the start with **Fast**, and with **Private** once another miner has announced it | Nothing |

In every row the sender also pays the transaction's own fee. That fee goes to
the pool and is shared among its miners like any other fee. The transaction is
mined in the next pool block whose miner works on a template that holds it.
One that came in an envelope can be mined a block after it: about a minute
once blocks are one minute.

Mining is the best way in, because the same small miner does four things at
once: it earns BCH from the pool, it gives its owner the fast way in, it helps
secure Bitcoin Cash, and it makes its owner a member of the pool rather than a
customer of one.

**The order, for a miner:**

1. Build your own transaction.
2. Connect your Bitaxe to your own P2Pool node.
3. Your node sends a note to the pool, or with Private asks another miner to
   send theirs.
4. A pool miner working on a template that holds it mines it if they find
   the next block: usually another pool miner, but it may be your own Bitaxe
   too. Either way the pool shares the fee. Miners that build their own
   template are covered [below](#miners-that-build-their-own-templates).

**A Bitaxe buys access, not luck.** You do not have to find the block
yourself. The note reaches every node in the pool, and a pool miner working
on a template that holds your transaction mines it if they find the next
block. So how soon it is mined depends on the size of the whole pool, not on
your Bitaxe. Your Bitaxe can also find the block itself, rarely, like a
lottery ticket. Connect it to your own P2Pool node: its template holds your
transaction, from the start with Fast and with Private once another miner has
announced it, so a block your Bitaxe finds carries it. Build your own
transaction, mine your own transaction. The fee is still shared by the pool,
as with any block. "The next block the pool finds" waits, counted in Bitcoin
Cash blocks (from [Lab results](lab.md#who-includes)):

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
now and then buys one. Two routes exist: a note signed by a miner, which is
free for miners; and the envelope, for anyone, always paid.

| | Your miner on your own P2Pool node | Your miner on someone else's | No miner |
|---|---|---|---|
| Sending is free | Yes: sign a line in your wallet | Yes: sign a line in your wallet | No |
| The pool does not learn who sent it | Yes, with Private | Yes; only the node you send it from does | Yes; only the node you send it from does |
| Half the minimum fee of a transaction in an envelope | Yes | Yes | Only when you pay a node's operator |
| Goes first when a block is full, at the same fee for each byte | Yes | Yes | Only when you pay a node's operator |
| Pool payouts | Yes | Yes | No |
| Can find a block themselves | Yes, rarely | Yes, rarely | No |
| Income from announcing for others | Yes, with a relayer key switched on | No | No |

Fast and Private need only a wallet signature; no key is stored on your node
([below](#private-and-fast)). Announcing for other miners is an opt-in relayer
role with a dedicated relayer key, and a price for paid relaying is a switch.
Each node sets the envelope's higher minimum, twice the usual by default, and
that extra goes to the pool.
Miners have the privilege: with a weak share in the last week you send as
many transactions as you like, and every one that gets mined costs you
nothing. Only failures count: a transaction that loses a race for a coin
(an input spent first) uses your allowance, about two for each weak share
your Bitaxe found in the last week, about 18 at today's numbers. If your
Bitaxe loses its connection you lose nothing; its shares stay in the week.
A new Bitaxe gets Fast once it finds its first weak share: on average 18 hours
after you plug it in with the pool at 10% of the hashrate, about an hour with
the pool at 1%. Keys cost nothing to make, so a key with no work gets
nothing; otherwise it would be free spam.

#### Private and Fast

The ticket is the miner's share key: it counts while it found shares in the
last week. Your wallet holds it, because your share address (`p2pool:`) is a
receiving address of your wallet. The node never needs the private key and
never asks you to export it. Instead the page shows a line that names the
transaction, its fee and size, and the last block, and you sign that line in
your wallet with the address your shares belong to. The signature moves no
coins and is good for one transaction and one way only. The node reads the
share address from the signature, checks that it found shares in the last
week, and passes the wallet-signed ticket on.

A miner with a P2Pool node of their own gets two ways on its page, once the
page has checked the transaction and found that it pays enough. Both are free
and both are for miners only, and neither needs a key on the node.

- **Private** (the default): sign the private line in your wallet. Your node
  asks another miner, picked at random among the miners connected to it. That
  miner's node checks your transaction and announces it with its own relayer
  key, so the pool sees that miner's note and not yours. The miner it asked knows that
  it came from you, and sees the transaction before the rest of the pool. When
  they decline or do not answer, your node asks another, three at most. Then it
  says that no miner took it; try again later, or use the envelope. Your node
  checks the transaction before it asks anyone. If you lie about the fee, or
  the network would reject your transaction, nothing is announced, and that
  miner takes nothing more from your key for a week. A lost race uses your
  allowance, and so does a transaction that breaks a rule of their node or pays
  less than its minimum.
- **Fast**: sign the fast line in your wallet. Your node announces the
  wallet-signed ticket at once, so every node of the pool sees which share key
  sent it.

**Relaying for other miners is opt-in.** A node announces Private requests, or
transactions from visitors of its public page, only when its operator sets
`relayer_key_path` and leaves `relay_swap` on. On the first start with that
path the node makes a new 32-byte secret key in the file (`chmod 600`) and logs
its share address; point a miner's `p2p=` at that share address so the key owns
shares in the last week. An existing file must hold exactly 32 raw bytes, never
a wallet key export or other text. That key is not the miner's wallet key, never
your payout key or a wallet seed: it can spend the shares of its own share address and signs as
that mining identity, so let only the node read the file and keep it out of
backups and repositories. The node never sends the key; offers and notes carry
only a public key or recovered key hash and a signature. A node without
`relayer_key_path` still sends from its own page with wallet signatures and
still takes and passes on the pool's transactions.

Private needs no Tor: the pool gets the transaction from the other miner, not
from you.

#### Mining on a node that is not yours

Your shares belong to the address you gave your miner after `p2p=`, and your
own wallet has its key. So your wallet can answer for a transaction, and you
need neither a node nor a login:

1. Open "Get a transaction mined" on a public node of the pool: the one you
   mine on, or another. Paste the signed transaction and press "Send it".
2. The page shows one line: `P2Pool BCH mainnet (<genesis tag>): my shares
   vouch for <transaction id> until block <height>`. Sign it in your wallet with that address. The
   wallet shows the address with `bitcoincash:` in front and another ending;
   what is between is the same. Electron Cash signs under "Tools",
   "Sign/verify message".
   Or press "Sign with WizardConnect" or "Sign with WalletConnect": the page
   shows a pairing link and QR for a WizardConnect or WalletConnect HD wallet,
   which returns the signature of the same line. The connection is for this one
   transaction and ends in your wallet too. "Sign with CashConnect" pairs a
   CashConnect wallet and checks its template signature, but CashConnect v1
   signs with a sandboxed CashConnect key that does not own shares, so it
   cannot finish a ticket yet. Copying the signature by hand stays as the
   fallback.
3. Paste the signature and press "Send it with the signature".
4. The page says when the pool has it. Keep its link "Look again": for about 990
   blocks it tells whether the transaction is mined.

This works as Private does. The node looks whether your key found shares in the
last week, checks the transaction, and announces it with its dedicated relayer
key. The pool does not learn who sent it. That node does: it sees the address
you sign with and the one you connect from.

The signature moves no coins. It is good for one look at one transaction, so
nobody can do much with a copy of it. A transaction that fails its check costs
your shares one of the misses they allow at that node in a week, and nothing at
any other.

Read the line before you sign it, on any page. A line that says `give`, `lock`,
`claim` or `take back` after the colon, where this one says `my shares`, can
move your shares
([Moving shares by signing a line of text](../sharechain/signed-lines.md)). No
page needs one to send a transaction.

Two things to know. Without `p2p=` in your miner, your shares belong to the
node it mines on, and only its operator sends for free with their signature
there. And a node announces for others only if its operator sets a dedicated
relayer key in `relayer_key_path` and leaves `relay_swap` on; the page says so
when it does not.

#### What it costs, and who sees it

**The math: when a Bitaxe pays for itself.** Assuming a Bitaxe costs about
$100 and about $1.60 a month in power (partly or wholly paid back by its pool
payouts), and BCH at $500 as an example:

| Your transaction | The envelope costs you more than Fast, each time | A Bitaxe has paid for itself after |
|---|---|---|
| Small (1 kB) | about 0.0036 BCH, $1.81 | about 55 transactions |
| Large (1 MB) | about 0.029 BCH, $14.73 | about 7 transactions |

Someone who sends a small one every week is better off with a Bitaxe after
about a year, and someone who sends a large one now and then after about seven
of them. Someone who sends a few a year is
better off with the envelope, and pays the pool more for it. A Bitaxe owner
who also relays for others can ask up to about what the envelope would cost
the sender extra, $1.81 for a small one and $14.73 for a large one each
time, if people ask. The full table, with the
assumptions, is in [Design](design.md#the-numbers).

**Two fees.** The transaction's own fee buys inclusion: more miners take it,
and it is held ahead when space runs short. It goes to the pool. The
envelope's price only buys entry, as a guard against spam, and is burned:
nobody gets it, so no miner can send envelopes for free in their own blocks.
Burning adds no bytes; the price sits in the commit's data output, which is
there anyway. To get mined sooner, raise the transaction's own fee. No fee
ever buys replacing a payment that is already public.

**Big contracts are welcome.** A transaction is not refused for being slow to
check, nor for its size up to Bitcoin Cash's 1 MB limit, as long as a block can
hold it. Bitcoin Cash already limits how slow a valid transaction can be: a
megabyte with heavy hashing checked in about 140 ms in the lab, and the worst
megabyte is put at up to 3.7 seconds. A heavy transaction pays more. Only what
a node cannot check within 10 seconds is refused, such as a package of several
of those worst megabytes. When public transactions fill a block, the cheapest
of them make way for yours if it pays more than they do together; otherwise it
waits for the next block. On mainnet a block holds 32 MB now, and at least 3.2
MB once it has one-minute blocks. On chipnet a whole block holds only 200 kB,
and nothing larger can be mined there at all.

What is refused, whatever it pays: more than 500 inputs in all, more than 25
transactions in a package, a coin that is neither in a block nor from the same
package, and an input of an ordinary address (P2PKH) signed with
`SIGHASH_UTXOS`, for which no double-spend proof can be made.

**Privacy.** Mining keys carry no names. With Private, the default, another
miner signs, and only the miners your node asked know that the transaction
came from you: one, or up to three when the first ones decline or do not
answer. A signature from your wallet on a public node is seen only by the node
you hand it to, which then announces the transaction with its relayer key.
Fast carries your wallet-signed ticket to every node of the pool, so they see
which share key sent it. Unless the share address was made from your payout
address, that is not your payout key, but your shares carry both addresses
anyway, so it ties the transaction to your payout address too. The envelope
carries no mining key at all; its price is paid from coins that did not come
from your mining payouts. Whatever the route,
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
| Does not refuse a valid transaction that pays for being slow (the check has 10 seconds), or for being big while a block can hold it | If a block is full, it waits for the next one; big contracts are customers |
| Puts it in the node's template | A miner working on that template mines it if they find a block, and the fee is shared across the pool |
| Never lets it replace a payment that is already public | Shops that accept payments before they confirm stay safe |
| Lets the operator pick Balanced, Max earnings, Careful or Off | One switch, on by default; no need to understand the numbers |

#### Miners that build their own templates

The service inserts held transactions into the node's template. Standard
miners take jobs from that template: Stratum V2 standard channels, and
Stratum V1 devices through a translator. A block they find carries the
transaction. A Stratum V2 Job Declaration miner builds its own block instead,
so held transactions reach its blocks only if it puts them there:

- **Coinbase-Only** (`sv2_coinbase_only = true`, the default): the miner
  declares only its coinbase and keeps its transactions private. Its blocks
  do not carry out-of-band transactions.
- **Full-Template**: the miner declares the whole template and reveals its
  transactions to the node. It needs the out-of-band service on its side to
  include held transactions; the pool node does not add them to the declared
  template.

A P2Pool node that takes templates from an SV2 Template Provider
(`template_source = "sv2"`) still adds held transactions to its template. The
provider names neither the fees nor the SigChecks of its transactions, so
they do not make way for a held one. With `template_source = "rpc_light"` the
node holds no transactions and the service is off.

### When someone tries to cheat

| Who | What happens |
|---|---|
| Someone sends a flood of notes from a miner | Each note needs real mining work, so the flood costs electricity, and that work also helps the pool |
| Someone sends a flood of envelopes | Each envelope burns its price whether the transaction inside is good or not, and no miner gets it back |
| Someone commits several versions of a spend and reveals the one that hurts | The bytes must arrive before the next block or the commit is void; two in the same block are settled by a draw, and each try burns the full price |
| Someone sends a transaction the network would reject | The check catches it and it never reaches a block; a miner who claimed a false fee loses its notes for a while, and one that lost an honest race (an input spent first) loses only that note |
| Someone asks other miners to pass on junk | The other miner's node checks before it signs, so nothing reaches the pool, and that miner takes nothing more from the asker for a week |
| A miner takes relay swaps and never sends them | The asker sees nothing in the pool, asks another miner and leaves that one alone for a day |
| Someone asks another miner to sign for a fee that is not paid | The other miner's check finds the real fee; nothing is announced, and that miner takes nothing more from the asker for a week |
| Someone with no miner asks for a relay swap | Refused: only a mining key with recent work can ask |
| Strangers flood the page of a public node | The node checks nothing until something answers for it: a miner's signature, a payment to the node or a confirmed envelope. Each of these has a limit of its own, so visitors cannot crowd out the other pool nodes |
| Someone copies a miner's signature | It holds for one transaction, and buys one look at it. So a copy does what the miner asked for, or costs that miner one of the misses of that week at the node it is handed to |
| A big miner splits the work across many keys | Notes and relay picks follow work, not keys, so it gains nothing |
| A miner names an envelope transaction in a note to dodge the higher minimum | It is that miner's note like any other then: a node that refused the transaction at the higher minimum looks at it again and takes it at the usual one, and a failure uses the miner's allowance. One that a node holds already keeps the route by which it came |
| Someone tries to swap a payment for a different one | The first one seen wins, and for payments to ordinary addresses a warning goes out to shops |

## Pages

| Page | What it holds |
|---|---|
| [Design](design.md) | Every rule decided so far, with the reason for each, and what is still open |
| [Lab results](lab.md) | What toorik2's regtest lab proved, with the measured numbers, and how to run it again |
| [Build plan](build-plan.md) | The work in order, as checklists. Done items link their evidence |

## Status on 25 December 2026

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
  the fee the transaction pays and the least the pool takes it for, by a note
  and in an envelope: the minimum of this node, or the default one where that
  is higher.
- After a new block the miners first get work without the held transactions,
  because the node has to check those against it. They follow with the job on
  the next share, some ten seconds later, or at once when they add 1% to what
  the block pays ([Stratum](../stratum.md)).
- A reorg that undoes a block that mined a held transaction holds it again at
  once, for blocks BCHN has not finalized: 6,000 ticks deep (10 ten-minute or
  100 one-minute blocks, `-maxreorgticks`) and known for two hours
  (`-finalizationdelay`), whichever is later. It is mined again once a block
  holds the coins it spends.
- A transaction that passed but finds the held store full waits, as does one
  pushed out of it; it is held once there is room. One dropped for a spent coin
  is remembered apart from those, and held again if a reorg brings the coin
  back. One the node gave no verdict on is checked again with the next
  template, and one it cannot check in 10 seconds is refused. Each store keeps
  8 MB. What no store has room for is not kept, and its sender is told to send
  it again.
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
- Between pool nodes: nodes on P2P message version 3 pass on the notes and the
  envelope bytes they took, and only those. A note counts while its key found
  shares in the last week, 100 shares deep, weak shares and uncles included.
  A key may lose two notes for each weak share's worth of that work, and a
  false claim pauses it for a week. A note or request is signed by the miner's
  wallet or by a node's dedicated relayer key; the node holds no miner key. On BCHN regtest, a note's transaction and an envelope's each go
  from the pool node they were handed to into a block of another one's work.
  The bytes and the limits are in the porting specification
  ([02](../porting/spec/02-wire-messages.md) section 6.16,
  [08](../porting/spec/08-sync-and-relay.md) section 12a).
- Private: `"announce": "private"` hands the transaction to another miner,
  who checks it and announces it with their own relayer key, against a
  wallet-signed request. Nodes with a dedicated relayer key (`relayer_key_path`)
  do this for each other unless `relay_swap` is off. On BCHN regtest, a
  transaction sent this way is mined in a block of another node's work, and
  only the relayer saw who asked.
- Relaying for others: with `relay_price`, `relay_address` and
  `relayer_key_path` set, a node announces a stranger's transaction whose
  outputs to that address come to that price. With a price but no address or
  no relayer key the node does not start.
- From the command line, without a node: `p2poolv2_cli out-of-band commit`
  prints the output script of an envelope's commit, `offers` lists the relayers
  and their prices, and `send` finds pool nodes and hands them a transaction,
  as an envelope (start it before you send the commit), with a note signed
  elsewhere, or to a paid relayer
  ([p2poolv2_cli](../../p2poolv2_cli/README.md#out-of-band)). `--proxy`
  sends it all through Tor, names included, and also finds the nodes that
  announce an onion address on Nostr.
- On the dashboard: "Get a transaction mined" (`/dashboard/transaction`) checks
  a pasted transaction, says what it has to pay, shows the lines for Fast and
  Private to sign in the miner's wallet, and sends it by the button pressed.
  The Fast, Private and public visitor forms also have "Sign with
  WizardConnect" and "Sign with WalletConnect" buttons that pair a wallet over
  its relay, ask it to sign the same line, and send it; manual signing stays as
  the fallback. WizardConnect's `hdwalletv1` shares the chain-level receive and
  change xpubs (`m/44'/145'/0'/0` and `/1`), so the node derives normal child
  addresses 0-99 on each path, hashes their compressed public keys, and
  matches one with share work in the last week. WalletConnect HD answers
  `bch_getAddresses` and `bch_signMessage` over a pure-Rust WalletConnect v2
  session, and its relay keeps a request while the wallet is offline.
  Cashonize shares only the address its user picks while pairing. That has to
  be the one that owns the shares, and an address without coins is in the list
  only once its option "Hide zero balances" is off. A
  visitor's connection ends after its one signature, in the wallet too. An
  operator's pairing stays in memory for later tickets, also when the wallet
  refuses one of them, until the node stops, the relay refuses the pairing, or
  the wallet ends it, does not answer or owns no shares here. A WalletConnect
  or CashConnect pairing ends after a week at the latest. A CashConnect wallet
  is not told of that end, nor that the node has stopped, and shows the
  connection until its user removes it. Several tickets over one WalletConnect
  pairing go to the wallet one after the other, and one that has waited for 25
  minutes gives up. WizardConnect wallets use two relays, and the node takes
  the second when it cannot reach the first. Of each kind the node keeps 64
  connections at once, eight of them for the operator's tickets; when no place
  is left, one makes room whose page has shown how it ended, or else one that
  no wallet has answered and whose page nobody has looked at for a minute, and
  last one that ended more than a minute ago and whose page nobody has looked
  at since. A node that hides its IP address reaches the wallets'
  relays through Tor ([P2P network](../p2p-network.md#onion-peers)). The form for
  a miner's login on the help page connects a wallet the same way, asks for its
  addresses and no signature, and ends the connection
  ([Connecting a miner](../connecting-a-miner.md#the-two-addresses)). "Sign with
  CashConnect" pairs a CashConnect v1 wallet over its Nostr kind 5001 channel
  (`bch-cc-v1:`) and runs the P2Pool template's `signTicket` action, but
  CashConnect signs template actions with a sandboxed CashConnect key derived
  from its identity key and the dapp URL, not with the share-owning key, and
  v1 has no share-key message-signing request. The node verifies that signature
  and reports why it cannot claim share work; WalletConnect HD, WizardConnect
  or the copy/paste line is still needed to finish a ticket.
  On a public node (`public_dashboard`) anyone sends from it without a login:
  a miner with a line signed in the wallet, someone else with the node's price
  or an envelope. A link on it tells later what became of a transaction. The
  overview, the web app and the terminal app
  show the extra fees the pool earned, and `GET /out_of_band/mined` answers
  that figure to anyone who can read the dashboard.
- On chipnet, 24 December 2026: five transactions that BCHN refuses to relay,
  one sent each way (Fast, Private, a line signed in a wallet, paying a
  relayer, an envelope), were mined by the pool in blocks 388,927 and 388,940,
  and Knuth has the same blocks. The build that went into `alpha` mined five
  more on 25 December, in blocks 389,638 and 389,642
  ([Lab results](lab.md#on-chipnet-24-december-2026)).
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
