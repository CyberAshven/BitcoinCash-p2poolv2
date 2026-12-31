# Share ownership: what was weighed

[Issue #175](https://github.com/CyberAshven/BitcoinCash-p2poolv2/issues/175)
asks whether Bitcoin Cash offers a better way to own, keep and sell shares than
a separate share key: a token, a covenant, or the wallet a miner already has.
This page holds the answers, with upstream's wallet beside them. Checked on
1 January 2027, upstream at commit `b71e2b48`.

## In short

- **The wallet a miner already has owns the shares.** A share address holds the
  same 20-byte key hash as an address of that wallet, so there is nothing to
  install, to mint or to keep apart.
- **Moving a share is the step that is missing.** Its key signs a share
  transaction, and no wallet does that, so today the key has to leave the
  wallet. The proposal is that the wallet signs one line of text instead
  ([#441](https://github.com/CyberAshven/BitcoinCash-p2poolv2/pull/441)). That
  is a new share-chain rule. It is written, it is not in force, and it goes in
  only when the maintainer agrees to it.
- **A share is not made into a token.** A token on Bitcoin Cash can prove
  neither that its share is real nor that it is the only claim to it, and it is
  still there when the share has expired.

## What there is

| Question | Answer | More |
|---|---|---|
| Who owns a share? | The key named by `p2p=`, as a 20-byte key hash. Mining needs the hash, not the key | [Address format](../architecture/address-format.md#bitcoin-cash) |
| What is owned? | Two things on one output: share units, which are all alike, and one payout right, which decides who is paid for this share | [Payout rights](../atomic-swap/bch-share-trading.md#payout-rights) |
| How does it move? | By a share transaction that the key signs. The right goes from input `i` to output `i` | [Share transactions](transactions.md) |
| How is it sold? | By an atomic swap for BCH: one contract on both chains, under one secret | [The trade](../atomic-swap/bch-share-trading.md#the-trade-step-by-step) |
| When does it expire? | The right earns while its share is in the window, three Bitcoin Cash blocks of work. The units can be spent until 121,063 shares after their root | [Spending outputs](spending-outputs.md#what-expiry-means-on-bitcoin-cash) |
| How is it redeemed? | There is nothing to redeem. Each block that the pool finds pays the holder of the right directly | [Payout distribution](../architecture/payout-distribution.md) |

Upstream's model is the root of this one, and its pages are ported here with
the differences marked ([port map](../upstream-port-map.md)). There a share
belongs to a Taproot key, and its units themselves are meant to earn. Paying a
new owner was planned there and not built when the pages were ported.

## The ways compared

| | Own wallet signs a line (#441) | Upstream's command-line wallet | A token for each share |
|---|---|---|---|
| The key | stays in the wallet | is given to the program for each session | stays in the wallet |
| To install | nothing | the program | nothing |
| Trust needed to own a share | none | in the computer that is given the key | in an issuer, or in a proof that Bitcoin Cash cannot check |
| Two claims to one share | ruled out by the share chain | ruled out by the share chain | possible |
| After expiry | the share chain refuses the output | the share chain refuses the output | the token is still there and worth nothing |
| New share-chain rules | one, by vote | none | several, and they would read Bitcoin Cash transactions |
| BCH spent for each share | none | none | 747 satoshis locked up at least, and a fee |

## Upstream's wallet

Upstream builds a wallet into its command line with BDK
(`p2poolv2_wallet/src/wallet.rs`, `bdk_wallet` 3.2). At `b71e2b48` it creates,
opens and saves a wallet. Finding a wallet's outputs, the commands and
watch-only wallets are open there (#741, #740, #649), and nothing signs yet.
What that way would mean on Bitcoin Cash:

- **Taproot.** It refuses every descriptor that is not Taproot, because
  upstream's share addresses hold a Taproot key. Bitcoin Cash has none. A
  `pkh()` descriptor would fit our share addresses.
- **Signatures.** BDK signs with Bitcoin's signature hashes. A share transaction
  here needs `SIGHASH_FORKID`, so it would take a signer of our own
  (`shares/bch_sighash.rs` computes the hash).
- **Order.** BDK picks the inputs itself and shuffles inputs and outputs unless
  it is told not to. Here a payout right goes from input `i` to output `i`: in
  another order it can stay with the change, and a merge freezes the rights of
  the other inputs. BDK also does not know that share outputs expire.
- **The key is handed over.** The miner imports a seed, an extended key or a
  single key for each session. That is the step this work wants to remove.

The way stays open. A signature by the key itself remains valid whatever becomes
of the signed lines, `p2poolv2_cli bch-trade` makes such signatures today, and a
descriptor wallet could be added without a change of the rules.

## Tokens on Bitcoin Cash

An NFT carries up to 128 bytes (40 before May 2026), enough to name a share.
What is missing is the tie to the share chain:

- **Is the share real?** A script sees its own transaction and what it is shown.
  It can check the proof of work of a share header. It cannot see whether that
  share is on the chain the pool follows, or whether its payout right has moved
  since.
- **Is it the only claim?** The share is still on the share chain, where its key
  can sell it again. To rule that out, every node would have to follow the token
  on Bitcoin Cash before it accepts a share. Nodes see Bitcoin Cash blocks at
  different moments and lose some in a reorganization, so two of them could
  disagree about a share. An issuer who holds the shares instead takes them out
  of the miner's hands.
- **Does it end?** No token burns itself. A share's window passes in about 30
  minutes in a pool with 10% of the hashrate and 5 hours at 1%
  ([PPLNS accounting](pplns-accounting.md#maturity-the-window-and-the-trading-window)),
  and its token could still be sold afterwards.
- **What does it cost?** A pool mines 8,640 shares a day. An output with a
  32-byte commitment has to hold 747 satoshis, three times its 101 bytes and the
  148 of an input, before any fee. All miners together earn 450 BCH a day, so an
  average share is worth about 52,000 satoshis in a pool with 1% of the
  hashrate, 5,200 at 0.1% and 520 at 0.01%.

One design with an NFT was written here in December 2026 and taken out again
([#353](https://github.com/CyberAshven/BitcoinCash-p2poolv2/pull/353)), because
miners would have given up the ownership of their shares for it.

A market for something that all looks alike, or that loses value by itself,
belongs above the share chain, with somebody who buys shares through the swap.

## Covenants and opcodes

- **Selling: built.** The swap contract holds the share on one chain and the BCH
  on the other. Script decides who gets them, and when they go back.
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
  instead takes one more rule. It would serve contracts that buy shares, and
  owners whose keys have to hold against quantum computers.

## Wallets that connect

| Way | What came out |
|---|---|
| "Sign message", copied by hand | Works with every wallet that has it for the right key |
| WizardConnect | Works with Electron Cash 4.4.5, tried with a real wallet |
| WalletConnect | Works with Cashonize 0.18.0, tried with a real wallet. It shares the one address its user picks |
| CashConnect v1 | Connects, but signs with a key of its own, which owns no shares |
| [XO](https://stack.xo.cash/) | Not usable yet. Its authors offer the code "for learning and exploration only" and name no wallet that supports it |
| A share transaction shown as a Bitcoin Cash transaction | Not done. The wallet would show one share as 1 BCH and get its user used to approving such payments |

OPTN and Paytaca have not been tried with a real wallet. What each connection
does is in [Out-of-band transactions](../out-of-band/README.md).

## Security, economics, consensus

**Security.** Mining needs no key at a node. With the signed line the key stays
in the wallet when shares move, too, and a page cannot do anything else than
what the wallet shows, because every node writes the line itself; what its words
leave out is listed in #441. Two things stay with the miner: to read that line,
and to ask a node they trust what a share is worth. An address at an exchange
must not own shares, because the exchange has its key.

**Economics.** A share is worth the payouts it can still expect: at first about
the block reward times the share's difficulty over the block's, then less in a
straight line until its window has passed
([Pricing a share](../payouts/selling-shares.md#pricing-a-share-an-open-question)).
So two shares are seldom worth the same. That is why no price is part of the
rules: the units stay equal, and the right beside them is what is bought and
sold. Selling is for small pools, because in one with 10% of the hashrate a
share has paid within the hour. For the same reason a share is poor collateral.

**Consensus.** A signed line is one more way to unlock an output that exists
already. It would come by vote, as a share version of its own, and every older
share stays valid. A node that does not know it refuses such a share, so all
nodes have to update before the vote is through. Tokens would make the validity
of a share depend on transactions of another chain, which nothing does today.

## Still open

- The maintainer's yes or no to the rule in #441.
- OPTN and Paytaca with a real wallet, before that rule is switched on.
- Paying a sold share to a contract.
- A place where sellers and buyers meet. None is designed.
