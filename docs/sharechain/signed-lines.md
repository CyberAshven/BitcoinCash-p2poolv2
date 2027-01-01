# Moving shares by signing a line of text

> **From share version 4 on.** Every upgraded node asks for that version, and
> the [vote](validation.md#share-versions-follow-a-vote) switches the chain about
> three days after nearly all of its work comes from such nodes. Below version 4
> a share with such a transaction is invalid, as it always was.

A share belongs to a key of the miner's own Bitcoin Cash wallet. To give the
share away or to sell it, that key signs a
[share transaction](transactions.md), and no wallet does that: wallets sign
Bitcoin Cash transactions. So the miner has to take the key out of the wallet
([Trading shares for BCH](../atomic-swap/bch-share-trading.md#tools)).

Many wallets sign a line of text, though. From share version 4 on, a share
may carry a transaction whose owner signed one line that says in plain words
what the transaction does. Whatever signature was valid before stays valid.

## The lines

```text
P2Pool BCH mainnet (e51d6c0a): give 3 of my shares to p2pool:q..., fee 0 of 300000000 share units, height 4100, 4250, 4175, digest <64 hex>
P2Pool BCH mainnet (e51d6c0a): lock 3 of my shares for p2pool:q... to claim with the secret whose SHA256 is <64 hex>, or for me to take back above share height 67280, fee 0 of 300000000 share units, height 4100, 4250, 4175, digest <64 hex>
P2Pool BCH mainnet (e51d6c0a): claim 3 of the shares locked for me, fee 0 of 300000000 share units, height 4100, 4250, 4175, digest <64 hex>
P2Pool BCH mainnet (e51d6c0a): take back 3 of the shares I locked, fee 0 of 300000000 share units, height 4100, 4250, 4175, digest <64 hex>
```

- **The network** is `mainnet`, `chipnet`, `regtest` or `scalenet`. The genesis
  tag after it is the first eight digits of the genesis share's hash, as the
  hash is displayed.
- **The number of shares** is the number of outputs spent, also when it is one.
- **The address** in a gift or a lock is the receiver's
  [share address](../architecture/address-format.md#bitcoin-cash) with its
  prefix: `p2pool:`, on chipnet `tp2pool:`, on regtest `rp2pool:` and on
  scalenet `sp2pool:`.
- **The hash of the secret** is written in the order SHA256 gives it, not
  reversed.
- **The fee** is the share units the transaction burns, out of all it spends. A
  share is mined with 100,000,000 of them.
- **The heights** name each share, in the order of the inputs: its
  [root height](spending-outputs.md), the height of the share whose coinbase its
  units came from. For a share that never moved, that is its own height. The
  word is `height` for one share and for many.

Only the digest stands behind the heights. Whoever builds the transaction
decides how many shares it names, and a wallet may show only the start of a
line. In this order more shares never push the receiver or the way back out of
sight.

Every node writes the line itself, from the transaction and from what it has
stored of the shares it spends, and looks which key signed it. A page that shows
a wallet another line than the true one gets a signature that is worth nothing.

A wallet signs the line as it signs any message: SHA256d of the length and
text of `Bitcoin Signed Message:\n`, then the length and text of the line, each
length as a CompactSize. All four lines are ASCII, and none ends in a line
break.

## The rule

A transaction is signed as a line when the unlocking script of its first input
is one of these, with pushes only and each in its shortest form. For a gift, its
first output has to pay a share address too.

| Action | Every output spent | First unlocking script | Every output made |
|---|---|---|---|
| give | the signer's P2PKH | `<signature>` | one P2PKH share address |
| lock | the signer's P2PKH | `<signature> <contract>` | the contract's P2SH32 |
| claim | the contract's P2SH32 | `<signature> <secret> OP_1 <contract>` | the claim key's own P2PKH |
| take back | the contract's P2SH32 | `<signature> OP_0 <contract>` | the refund key's own P2PKH |

`<signature>` has 65 bytes and `<secret>` 32. `<contract>` is the redeem script
of the [trade contract](../atomic-swap/bch-share-trading.md#the-contract), byte
for byte, with a refund height from 17 to 499,999,999. None of these scripts was
valid before, so none can be read two ways, and a transaction in any other form
is checked as in the versions before.

In a share of version 4 or newer it is valid when all of this holds:

1. Every other input has an empty unlocking script, and no input has a witness.
2. It has as many outputs as inputs. All outputs spent have one locking script,
   and all outputs made have one, those of the table.
3. Output `i` holds no more units than the output that input `i` spends.
4. The transaction version is 2. The lock time is 0 and every sequence
   `0xffffffff`; to take back, the lock time is the contract's refund height and
   every sequence `0xfffffffe`.
5. In a lock, the contract gives the shares back to the signer's own key. In a
   claim, the secret hashes to the contract's hash.
6. The root height of every output spent is known, and the line names it.
7. The signature's first byte is 31 to 34, a key in short form, and its S is in
   the lower half. The key it recovers for the line is the owner: the key of the
   P2PKH spent, the claim key or the refund key.

Everything else stays: dust, finality, the 100-share maturity, expiry, and one
SigCheck for each input ([Share transactions](transactions.md#rules)).

**The outputs it makes:** output `i` keeps the root height of the output that
input `i` spends, where any other transaction gives all its outputs the
[lowest one](spending-outputs.md#merging-outputs). The transaction alone decides
which of the two it is: it is signed as a line and has as many outputs as
inputs. The version of the share around it does not count, so an output has one
root height wherever it is read.

**The digest** in the line is SHA256d of the genesis share's hash (32 bytes, as
hashed), the fork id that transaction signatures use (0, four bytes, little
endian) and the transaction with empty unlocking scripts. It is written in the
order SHA256d gives it, not reversed like a transaction id. It names the share
chain and every output exactly, where the words give eight digits and heights.
Pools that split from one share chain and want such lines to hold on one side
only change the fork id, which does the same for transaction signatures.

## Why so few forms

A share's payout goes from input `i` to output `i`, whatever units the two hold
([Payout rights](../atomic-swap/bch-share-trading.md#payout-rights)). A line
that named only units could say "546 units to them, the rest back to me" while
they get the whole payout. With one output for each input and all of them to one
address, whole shares move, and nothing else does. It also rules out a merge
that freezes payouts.

Shares are not alike. Found blocks pay a newer one for longer, and it expires
later. "3 of my shares" would fit the three newest as well as the three oldest,
and a dishonest page could put in the others, so the line names each one by its
height. That only holds when a share keeps its height on the way. After an
ordinary merge, three shares locked and taken back would all go by the height
of the oldest and expire with it, so here each output keeps the height of its
own input. And no output holds more units than its input, or the units of an old
share could live on under the height of a newer one.

A lock's output shows only a hash, so the unlocking script brings the contract
along, and the line says what is in it. Without that, a dishonest page could
have the seller lock shares in a contract whose way back goes to somebody else.

## What it does not protect from

- **A signature of a text can move shares** from version 4 on. Who signs a text
  without reading it can lose shares, as with a transaction. A line that moves
  shares goes on after the genesis tag with `give`, `lock`, `claim` or `take
  back`. The lines that the [out-of-band service](../out-of-band/README.md) asks
  for go on with `my shares` there and move nothing. Its pages name the four
  words also before the switch, because a line signed by then moves shares as
  soon as the chain is at version 4.
- **The words do not say what a share is worth.** They name neither the work
  behind it nor whether it still carries its payout right. An output made with a
  transaction signature goes by the lowest height that went in, and may carry no
  right at all. `GET /share_utxos` of a node you trust tells all of it for each
  output ([API](../../p2poolv2_api/README.md#get-share_utxos)).
- **In a sale the seller picks the secret,** so the seller compares its hash in
  the line with their own. A buyer who already knew the secret could claim the
  shares without paying.
- **A long line may be cut off.** The receiver ends at about character 105. In
  a lock the hash, the way back and the fee follow, up to about character 300.
  Then come the heights. A wallet that does not show all of them does not show
  which shares go, and a dishonest page could put in newer ones than the owner
  has in mind. In the window of Electron Cash 4.4.5 a gift of nine shares fits
  even when the heights have seven digits, and of a lock of one share all but
  the digest. The rest comes with scrolling. Other wallets were not looked at.
- **A way back can come too late.** A share can be spent up to 121,063 shares
  after its root height ([expiry](spending-outputs.md)). When the way back opens
  after that and the buyer does not claim, nobody gets the share. The rule takes
  such a lock, as it takes one signed by a key, because it harms nobody but the
  signer. The command below refuses to make one.
- **A signed line has no end.** Whoever has the signed transaction can hand it
  in while the shares are unspent and not expired. Giving one of its shares to
  another address of your own makes it worthless.

## Making one

`p2poolv2_cli bch-trade line give`, `lock`, `claim` and `take-back` print the
line, and with the wallet's signature the transaction
([command](../../p2poolv2_cli/README.md#bch-trade)). They need no key and no
node. A share is named by its output, its units and its root height, which
`GET /share_utxos` gives as `outpoint`, `units` and `coinbase_root_height`.
`p2poolv2_cli transactions submit` hands the finished transaction to a node,
with that node's login.

To give shares away there is also a page on every node's dashboard, "Give shares
away" (`/dashboard/give`, [API](../../p2poolv2_api/README.md#get-dashboard)). It
lists the shares of an address, writes the line for those that are ticked, and
takes the wallet's signature. Then it hands the transaction to the node's own
pool. A public node asks no login for it, since the signature is all that moves a
share. Locks, claims and ways back are made with the command.

The Bitcoin Cash half of a sale still takes a key in a file, for `bch-trade
claim` and `bch-trade refund` with `--chain bch`. The key of a fresh address is
enough: it only receives the price or gets it back.

Any wallet with "Sign message" will do, when it can sign with the key of the
share address. That key has to be in short form, as in nearly every wallet. One
in long form, from an old paper wallet or a seed of Electrum 1, still moves its
shares with a transaction signature.

Code: `p2poolv2_lib/src/shares/bch_message_spend.rs`. The
[test vectors](../porting/vectors/README.md) `message_spends.json` were made
with Electron Cash's own code: accepted and refused transactions with their
lines, and the root height of every output that an accepted one makes. They have
no case for a witness, an output below dust, an unknown root height or an output
spent twice.
