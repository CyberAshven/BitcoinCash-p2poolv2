# Share ownership: what was weighed

[Issue #175](https://github.com/CyberAshven/BitcoinCash-p2poolv2/issues/175)
asks whether Bitcoin Cash offers a better way to own, keep and sell shares than
a separate share key: a token, a covenant, or the wallet a miner already has.
This page holds the answers, with upstream's wallet beside them. Checked on 1
January 2027, upstream at commit `b71e2b48`.

## In short

- **The wallet a miner already has owns the shares.** A share address holds the
  same 20-byte key hash as an address of that wallet, so there is no wallet to
  install and nothing to mint.
- **Moving a share is the step that is missing.** Its key signs a share
  transaction, and no wallet does that, so today the key has to leave the
  wallet. From share version 4 on, the wallet can sign one line of text instead
  ([Moving shares by signing a line of text](signed-lines.md)). That is a new
  share-chain rule, which the [vote](validation.md#share-versions-follow-a-vote)
  switches on.
- **A share is not made into a token.** Beside a share that its key still owns,
  a token can prove neither that the share is real nor that it is the only
  claim to it, and it is still there when the share has expired. It can be the
  only claim only when no key can move the share any more, and then the miner
  does not own it.

## What there is

| Question | Answer | More |
|---|---|---|
| Who owns a share? | The key that the miner's login names with `p2p=`, as a 20-byte key hash. On a node with a `miner_address` that one owns every share. Mining needs the hash, not the key | [Address format](../architecture/address-format.md#bitcoin-cash) |
| What is owned? | Two things on one output: share units, which are all alike, and one payout right, which decides who is paid for this share | [Payout rights](../atomic-swap/bch-share-trading.md#payout-rights) |
| How does it move? | By a share transaction that the key signs. The right goes from input `i` to output `i` | [Share transactions](transactions.md) |
| How is it sold? | By an atomic swap for BCH: one contract on both chains, under one secret | [The trade](../atomic-swap/bch-share-trading.md#the-trade-step-by-step) |
| When does it expire? | The right earns while its share is in the window, three Bitcoin Cash blocks of work. The units can be spent until 121,063 shares after their root, about 14 days | [Spending outputs](spending-outputs.md#what-expiry-means-on-bitcoin-cash) |
| How is it redeemed? | There is nothing to redeem. From 100 shares after it on, the blocks the pool finds pay the miner's payout address, or the new holder once the right has moved. Amounts below the payout level are drawn by lot | [Payout levels](../payouts/coinbase.md#payout-levels) |

Upstream's model is the root of this one, and its pages are ported here with
the differences marked ([port map](../upstream-port-map.md)). There a share
belongs to a Taproot key, and its units themselves are meant to earn. Paying a
new owner was planned there and not built when the pages were ported.

## The ways compared

| | Own wallet [signs a line](signed-lines.md) | Upstream's command-line wallet | A token beside each share |
|---|---|---|---|
| The key | stays in the wallet when shares move. The BCH half of a sale still takes one | is given to the program for each session | stays in the wallet |
| What it takes | a command that writes the line and sees no key, and a node with its login | the program and a node | a wallet that knows tokens |
| Trust beyond the node that mines | none | in the computer that is given the key | in an issuer, or in a proof that Bitcoin Cash cannot check |
| Two claims to one share | ruled out by the share chain | ruled out by the share chain | possible |
| After 121,063 shares | the share chain refuses the output | the share chain refuses the output | the token is still there |
| New share-chain rules | one, by vote | none | several, and they would read Bitcoin Cash transactions |
| BCH spent for each share | none | none | 747 satoshis locked up with a 32-byte commitment, and a fee |

## Upstream's wallet

Upstream builds a wallet into its command line with BDK
(`p2poolv2_wallet/src/wallet.rs`, `bdk_wallet` 3.2). At `b71e2b48` it creates,
opens and saves a wallet. Finding a wallet's outputs, the commands and
watch-only wallets are open there (#741, #740, #649), and nothing signs yet.
What that way would mean on Bitcoin Cash:

- **Taproot.** It refuses every descriptor that is not Taproot, because
  upstream's share addresses hold a Taproot key. Bitcoin Cash has none. A
  `pkh()` descriptor would fit our share addresses.
- **Signatures.** BDK signs with Bitcoin's signature hashes. A share
  transaction here needs `SIGHASH_FORKID`, so it would take a signer of our own
  (`shares/bch_sighash.rs` computes the hash).
- **Order.** BDK picks the inputs itself and shuffles inputs and outputs unless
  it is told not to. Here a payout right goes from input `i` to output `i`: in
  another order it can stay with the change, and a merge freezes the rights of
  the other inputs. BDK also does not know that share outputs expire.
- **The key is handed over.** The miner imports a seed, an extended key or a
  single key for each session. That is the step this work wants to remove.

The way stays open. A signature by the key itself remains valid whatever
becomes of the signed lines, `p2poolv2_cli bch-trade` makes such signatures
today, and a descriptor wallet could be added without a change of the rules.

## Tokens on Bitcoin Cash

An NFT carries up to 128 bytes (40 before May 2026), enough to name a share.
Beside a share that its key still owns, the tie to the share chain is missing:

- **Is the share real?** A script sees its own transaction and what it is
  shown. It can check the proof of work of a share header. It cannot see
  whether that share is on the chain the pool follows, or whether its payout
  right has moved since.
- **Is it the only claim?** The share is still on the share chain, where its
  key can sell it again. To rule that out, every node would have to follow the
  token before it accepts a share. It would need all transactions of the
  Bitcoin Cash blocks that shares are built on, where their headers are enough
  today. An issuer who holds the shares instead takes them out of the miner's
  hands.
- **Does it end?** No token burns itself. A right earns for about 30 minutes in
  a pool with 10% of the hashrate and 5 hours at 1%, with the one-minute blocks
  that mainnet gets on 15 May 2027 and ten times as long before ([PPLNS
  accounting](pplns-accounting.md#maturity-the-window-and-the-trading-window)).
  After that the share can still be moved until it is about 14 days old, and
  the token for ever.
- **What does it cost?** A pool mines 8,640 shares a day. An output with a
  32-byte commitment has to hold 747 satoshis, three times its 101 bytes and
  the 148 of an input, before any fee. All miners together earn 450 BCH a day,
  so an average share is worth about 52,000 satoshis in a pool with 1% of the
  hashrate, 5,200 at 0.1% and 520 at 0.01%.

A token can be the only claim when the share's payout address is a contract
that pays whoever holds the token, and no key can move the share any more. The
rules allow that, but then the miner does not own the share. One such design
with an NFT was written here in December 2026 and taken out again
([#353](https://github.com/CyberAshven/BitcoinCash-p2poolv2/pull/353)), because
miners would have given up the ownership of their shares for it.

A market for something that all looks alike, or that loses value by itself,
belongs above the share chain, with somebody who buys shares through the swap.

## Covenants and opcodes

- **Selling: built.** The swap contract holds the share on one chain and the
  BCH on the other. Script decides who gets them, and when they go back.
- **Paying many: built.** Payees that do not fit into a coinbase are paid
  through a covenant ([Hybrid payouts](../architecture/bch-hybrid-payouts.md)).
- **Owning a share: no.** On the share chain only two kinds of output can be
  spent, that of a key and that of the swap contract, and an interpreter of its
  own checks them. Open covenants would put the whole Bitcoin Cash script
  machine into the rules of every node and every port, for something a key does
  already. A covenant on Bitcoin Cash does not see the share chain, as said
  above.
- **A contract that owns shares: later, if somebody needs it.** A right that
  moves to a contract stays with its former holder today. To pay the contract
  instead takes one more rule, and a second one before it could pass the share
  on. That would serve contracts that buy shares, and owners whose keys have to
  hold against quantum computers.

## Wallets that connect

These were tried for reading an address and for signing the tickets of the
[out-of-band service](../out-of-band/README.md). None of the connections moves
a share yet.

| Way | What came out |
|---|---|
| "Sign message", copied by hand | Works with Electron Cash 4.4.5. Other wallets have it too and were not tried |
| WizardConnect | Works with Electron Cash 4.4.5 and its plugin 0.2.0, tried with a real wallet |
| WalletConnect | Works with Cashonize 0.18.0, tried with a real wallet. It shares the one address its user picks |
| CashConnect v1 | Connects, but signs with a key of its own, which owns no shares |
| [XO](https://stack.xo.cash/) | Not usable yet. Its authors offer the code "for learning and exploration only" and name no wallet that supports it |
| A share transaction shown as a Bitcoin Cash transaction | Not done. The wallet would show one share as 1 BCH and get its user used to approving such payments |

OPTN and Paytaca have not been tried with a real wallet.

## Security, economics, consensus

**Security.** Mining needs no key at a node. The node writes the owner into
each share, so who mines on somebody else's node looks up a share of theirs on
another one. An address at an exchange must not own shares, because the
exchange has its key.

With the signed line the key stays in the wallet when shares move, too, and a
page cannot do anything else than what the whole line says, because every node
writes the line itself. The price is that a signed text can move shares from
then on. Such a signature has no end date, and a wallet that cuts a long line
off shows less than it signs. What the words leave out is listed
[there](signed-lines.md#what-it-does-not-protect-from). Two things stay with the
miner: to read the whole line, and to ask a node they trust what a share is
worth.

A sale has a second half on Bitcoin Cash. The seller claims the BCH there, and
the buyer takes it back when the sale fails. Both still give the program a key
for it, for which the key of a fresh address will do.

**Economics.** A share is worth the payouts it can still expect: at first about
the block reward times the share's difficulty over the block's, then less in a
straight line until its window has passed ([Pricing a
share](../payouts/selling-shares.md#pricing-a-share-an-open-question)). So two
shares are seldom worth the same. That is why no price is part of the rules:
the units stay equal, and the right beside them is what is bought and sold.
Selling is for small pools: with one-minute blocks, a share in a pool with 10%
of the hashrate has paid within the hour. For the same reason a share is poor
collateral.

In a small pool a single share brings less than the default payout level of
17,472 satoshis, at 0.1% of the hashrate about 5,200 from all blocks together.
So who buys one share mostly gets nothing and sometimes a whole payment. Who
holds many is paid like a miner with as much work.

**Consensus.** A signed line is one more way to unlock an output that exists
already. It would come by vote, as a share version of its own, and every older
share stays valid. A node that does not know it refuses such a share, so all
nodes have to update before the vote is through. A token beside a share that
its key still owns would make the validity of a share depend on transactions of
another chain, which nothing does today.

## Still open

- Switching the rule for signed lines on. That is a change of its own, after
  which the shares vote.
- OPTN and Paytaca with a real wallet, before that.
- A page on which the connected wallet moves shares, for the visitors of a
  public node too. Today a command writes the line, and only a node's own login
  hands in the transaction.
- The BCH half of a sale out of the wallet, without a key for the program.
- Paying a sold share to a contract.
- A place where sellers and buyers meet. None is designed.
