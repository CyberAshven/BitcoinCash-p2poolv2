# Moving shares by signing a line of text

> **Not in force.** The rule and its tools are built. No node asks for share
> version 4 yet, and below it a share with such a transaction is invalid, as
> it always was.

A share belongs to a key of the miner's own Bitcoin Cash wallet. To give the
share away or to sell it, that key signs a
[share transaction](transactions.md), and no wallet does that: wallets sign
Bitcoin Cash transactions. So the miner has to take the key out of the wallet
([Trading shares for BCH](../atomic-swap/bch-share-trading.md#tools)).

Every wallet signs a line of text, though. From share version 4 on, a share
may carry a transaction whose owner signed one line that says in plain words
what the transaction does. Whatever signature was valid before stays valid.

## The lines

```text
P2Pool BCH mainnet (e51d6c0a): give 3 of my shares to p2pool:q..., fee 0 of 300000000 share units, digest <64 hex>
P2Pool BCH mainnet (e51d6c0a): lock 3 of my shares for p2pool:q... to claim with the secret whose SHA256 is <64 hex>, or for me to take back above share height 67280, fee 0 of 300000000 share units, digest <64 hex>
P2Pool BCH mainnet (e51d6c0a): claim 3 of the shares locked for me, fee 0 of 300000000 share units, digest <64 hex>
P2Pool BCH mainnet (e51d6c0a): take back 3 of the shares I locked, fee 0 of 300000000 share units, digest <64 hex>
```

Every line begins with the network and the genesis tag of the share chain it
is for. The number of shares is the number of outputs spent, also when it is
one. The fee is the share units the transaction burns, out of all it spends.

Each node writes the line itself from the transaction and looks which key
signed it. A page that shows a wallet another line than the true one gets a
signature that is worth nothing.

A wallet signs the line as it signs any message: SHA256d of the length and
text of `Bitcoin Signed Message:\n`, then the length and text of the line, each
length as a CompactSize. All four lines are ASCII, and none ends in a line
break.

## The rule

A transaction in a share of version 4 or newer is signed as a line when the
unlocking script of its first input is one of these, with pushes only and each
in its shortest form:

| Action | Every output spent | First unlocking script | Every output made |
|---|---|---|---|
| give | the signer's P2PKH | `<signature>` | one P2PKH share address |
| lock | the signer's P2PKH | `<signature> <contract>` | the contract's P2SH32 |
| claim | the contract's P2SH32 | `<signature> <secret> OP_1 <contract>` | the claim key's own P2PKH |
| take back | the contract's P2SH32 | `<signature> OP_0 <contract>` | the refund key's own P2PKH |

`<signature>` has 65 bytes. `<contract>` is the redeem script of the
[trade contract](../atomic-swap/bch-share-trading.md#the-contract), byte for
byte. None of these scripts was valid before, so none can be read two ways, and
a transaction in any other form is checked as in the versions before.

It is valid when all of this holds:

1. Every other input has an empty unlocking script, and no input has a witness.
2. It has as many outputs as inputs. All outputs spent have one locking script,
   and all outputs made have one, those of the table.
3. The transaction version is 2. The lock time is 0 and every sequence
   `0xffffffff`; to take back, the lock time is the contract's refund height and
   every sequence `0xfffffffe`.
4. In a lock, the contract gives the shares back to the signer's own key. In a
   claim, the secret has 32 bytes and hashes to the contract's hash.
5. The signature's first byte is 31 to 34, a key in short form, and its S is in
   the lower half. The key it recovers for the line is the owner: the key of the
   P2PKH spent, the claim key or the refund key.

Everything else stays: dust, inputs of at least the outputs, finality, the
100-share maturity, expiry, and one SigCheck for each input
([Share transactions](transactions.md#rules)).

The digest in the line is SHA256d of the genesis share's hash (32 bytes, as
hashed), the fork id that transaction signatures use (0, four bytes, little
endian) and the transaction with empty unlocking scripts. It is written in the
order SHA256d gives it, not reversed like a transaction id. It names the share
chain and every output exactly, where the words give eight digits and a number.
Pools that split from one share chain and want such lines to hold on one side
only change the fork id, which does the same for transaction signatures.

## Why so few forms

A share's payout goes from input `i` to output `i`, whatever units the two hold
([Payout rights](../atomic-swap/bch-share-trading.md#payout-rights)). A line
that named only units could say "546 units to them, the rest back to me" while
they get the whole payout. With one output for each input and all of them to one
address, "3 of my shares" is the whole truth. It also rules out a merge that
freezes payouts.

A lock's output shows only a hash, so the unlocking script brings the contract
along, and the line says what is in it. Without that, a dishonest page could
have the seller lock shares in a contract whose way back goes to somebody else.

## What it does not protect from

- From version 4 on, a signature of a text can move shares. Who signs a text
  without reading it can lose shares, as with a transaction.
- The line of a lock is about 370 characters long. A wallet that shows only the
  start of it shows the buyer, but perhaps not the secret's hash and the way
  back.

## Making one

`p2poolv2_cli bch-trade line give`, `lock`, `claim` and `take-back` print the
line, and with the wallet's signature the transaction
([command](../../p2poolv2_cli/README.md#bch-trade)). They need no key and no
node. Any wallet with "Sign message" will do, when it can sign with the key of
the share address.

Code: `p2poolv2_lib/src/shares/bch_message_spend.rs`. The
[test vectors](../porting/vectors/README.md) `message_spends.json` were made
with Electron Cash's own code: accepted and refused transactions with their
lines.
