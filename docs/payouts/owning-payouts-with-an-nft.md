# Owning payouts with an NFT (design)

Could a miner own, move and sell share value with an ordinary Bitcoin Cash
wallet, using CashTokens and covenants, instead of managing share-chain keys
([issue #175](https://github.com/CyberAshven/BitcoinCash-p2poolv2/issues/175))?

Yes, by putting the token on the payout and not on the share. A miner's
payout address may already be a P2SH32 script, so it can be a **payout
vault**: a 40-byte covenant that pays only the holder of one NFT. Bitcoin
Cash enforces who owns it, any CashTokens wallet can hold or sell the NFT,
and the share chain does not change. A token for each share does not work,
for the reasons below.

Status: a design with a tested script. No tool here creates a vault or
sweeps one yet, and nothing about today's addresses or trades changes.

## What a miner owns today

| | Bitcoin Cash payout | Share |
|---|---|---|
| Address | `miner_bitcoin_address`: P2PKH, P2SH20 or P2SH32 | `miner_address`: P2PKH, written `p2pool:` |
| Paid by | the coinbase of every block the pool finds | the share's coinbase: one unit and the **payout right** |
| Spent on | Bitcoin Cash | the share chain, for 121,063 shares from the root share |
| Worth | the money itself | the payouts left while the share is in the window |

- **Owning a share needs no second wallet.** `p2poolv2_cli bch-share-address`
  writes the P2PKH address of any Bitcoin Cash wallet as a share address. It
  is the same key, and the command takes no private key.
- **Selling one does.** A share transaction is signed by
  `p2poolv2_cli bch-trade` with an exported key, because no wallet builds
  share transactions ([Trading shares for BCH](../atomic-swap/bch-share-trading.md)).
- **Upstream's answer is a wallet in its CLI,** with descriptors on BDK and an
  Electrum server of its own. BDK signs Bitcoin's digests for Bitcoin's
  scripts; a Bitcoin Cash share is P2PKH signed with `SIGHASH_FORKID`. The
  descriptor idea carries over, the library does not, and the miner still
  gives the key to a second program.

## Why not an NFT for each share

1. **Bitcoin Cash cannot tell a real share from a false one.** A covenant can
   check a share's proof of work, but not that its coinbase pays the window,
   which takes up to 120,960 earlier shares, or that the share chain kept it.
   Whoever mints the NFT would have to be trusted.
2. **The other way round costs every node.** The share chain could pay the
   holder of a Bitcoin Cash NFT, but then a share would be valid or not by who
   holds a coin on another chain. Every node would have to follow each NFT and
   agree on the block to read it at, and a Bitcoin Cash reorg would change
   payouts already committed.
3. **Two claims could exist.** The payout right moves on the share chain. An
   NFT that does not move with it is a receipt.
4. **A share is worth too little for too short.** A share is worth about its
   part of a block, 5.2 million satoshis times the pool's part of Bitcoin
   Cash's hashrate, and is paid over three pool blocks:

   | Pool | A share is worth | It is paid out in about |
   |---|---:|---:|
   | 0.01% of Bitcoin Cash | 520 sat | 2 weeks (the window's cap) |
   | 0.1% | 5,200 sat | 2 days |
   | 1% | 52,000 sat | 5 hours |
   | 10% | 520,000 sat | 30 minutes |

   Minting takes a transaction of a few hundred bytes and about 700 satoshis
   of dust for each of 8,640 shares a day. In a small pool that is more than
   the share, and in a large one the NFT is worth nothing by the afternoon.

## The payout vault

The miner mints one NFT and mines to an address made from its category.

```text
 pool's coinbase --pays--> vault (P2SH32) --\
                                             >-- sweep: input 0 spends the NFT,
 wallet: the NFT (P2PKH) -------------------/          output 0 keeps it
                                                       the rest goes anywhere
```

Redeem script, 40 bytes, for the 32-byte category in the byte order the
opcodes use (the genesis outpoint's transaction hash as serialized):

```text
<category> OP_DUP
OP_0 OP_UTXOTOKENCATEGORY   OP_EQUALVERIFY    input 0 spends the NFT
OP_0 OP_OUTPUTTOKENCATEGORY OP_EQUAL          output 0 receives it

20 <32-byte category> 76 00 ce 88 00 d1 87
```

- **One owner.** The NFT must be immutable: a mutable or minting one carries a
  capability byte, so its category does not match. The category's genesis
  transaction must create that one NFT and nothing else. An immutable NFT and
  a fungible token of the same category look the same to the script, so a
  genesis that also made fungible tokens would make as many owners. Only one
  transaction can ever create a category, so checking it once is enough.
- **The NFT cannot be lost in a sweep.** Without the second check, a sweep
  that forgot the NFT would burn it and lock every later payout.
- **The wallet signs one ordinary input,** the NFT's. The vault's inputs carry
  the script and no signature, so an application can fill them in and ask any
  wallet for the rest. Each adds 82 bytes to a sweep, against 141 for a P2PKH
  payout.
- **Nothing is held by anyone else.** The node operator sees a payout address
  like any other.

### Setting it up

1. Mint the NFT in any CashTokens wallet: immutable, one, no fungible tokens.
2. Make the vault's address from the category: the P2SH32 CashAddr of the
   script above.
3. Mine with that payout address and a share address nobody has the key to,
   `p2p=` the share address of `HASH160(category)`.

Step 3 stops the miner from selling the same income twice. A share pays
`miner_bitcoin_address` for as long as its payout right stays with
`miner_address`; if the miner kept that key, it could sell the NFT and then
move the rights on the share chain. A category is 32 bytes and a public key
33 or 65, so no key hashes to that address, and a buyer can recompute it from
the category. The units those shares earn are lost, and they are worth
nothing. On a node that sets its own `miner_address` the operator owns the
shares, and a vault is not safe to sell.

### Moving, selling, borrowing

The NFT is what is owned. Moving it moves every payout in the vault not yet
swept, and every one still to come from shares mined to it, in one ordinary
transaction with no share-chain step. It can be sold wherever CashTokens NFTs
are sold, for BCH in one transaction and without the hours of time locks a
trade between two chains needs, or be locked as collateral by a contract that
returns it. The seller then starts a new vault for new work.

A buyer checks four things: the genesis transaction, the script against the
address, `p2p=` in the shares mined to it, and the value, which is the coins
already in the vault plus what its shares still have in the window. Income
stops when the miner stops. The first part is certain, the second is an
estimate, so a vault is easiest to price a few days after its last share.

### Expiry and redemption

Nothing in a vault expires. The shares behind it leave the window within two
weeks, and what they were paid stays as coins on Bitcoin Cash until the NFT's
holder sweeps it. A payout can be spent once its coinbase matures, 60,000
ticks after the block.

## Wallets that connect

| | What it is | For a sweep | For a share transaction |
|---|---|---|---|
| WalletConnect for Bitcoin Cash ([wc2-bch-bcr](https://github.com/mainnet-pat/wc2-bch-bcr)) | A page sends a transaction and the outputs it spends; the wallet signs the inputs left empty. Names Cashonize, Paytaca and Zapit | Should fit; its page does not say what a wallet does with inputs already filled in | Not without changes in the wallet |
| [WizardConnect](https://docs.riftenlabs.com/wizardconnect/) | The same request over encrypted Nostr messages, with the wallet's xpubs, so the page can find its coins | Fits: it names the inputs to sign | Refused: it signs with `SIGHASH_UTXOS` only, which the share chain does not accept |
| [XO](https://stack.xo.cash/) | Templates that tell a wallet how to build an application's transactions | A vault would make a small template | "For learning and exploration only" until its release |

None of them needs a private key to leave the wallet. Read on 2026-12-23;
no wallet was tried with a vault.

Signing share transactions through them is not recommended even with
`SIGHASH_UTXOS` added. Share units look like satoshis, so the wallet would
show one share as 1 BCH, and it cannot tell a share from a coin. A page could
ask for a "share transfer" that spends the miner's own BCH from the same key.
The vault keeps wallets on the chain they understand.

## Compared

| | Share trade (built) | Payout vault (this design) | NFT for each share | Wallet in the CLI (upstream) |
|---|---|---|---|---|
| Owner's keys | Exported to a command | Stay in the wallet | Stay in the wallet | Imported into the CLI |
| Enforced by | Both chains | Bitcoin Cash | The minter, or a new share rule | The share chain |
| Share-chain change | None | None | None if trusted, large if not | None |
| Unit of sale | One share's right | All income of one address | One share | One share's output |
| Buyer waits | About 17 minutes to 48 hours | One confirmation | One confirmation | Not built |
| Extra cost | A few hundred bytes on each chain | One mint, then less for each payout | A mint for each share | None |
| Weak point | Four transactions, two time locks | Income depends on the miner going on | Trust, dust, expiry | A second wallet to keep safe |

## Security, economics and consensus

- **Consensus:** no share-chain rule, protocol tag or store changes. The pool
  pays P2SH32 today.
- **Lost NFT:** whoever loses it loses the vault, as with a key. A miner can
  move to a new address for new work at any time.
- **Privacy:** all payouts to a vault share one address, as with any fixed
  payout address, and the NFT links them to its holder.
- **Small payouts:** levels and the draw work as for any payee. A sweep takes
  many payouts at once and costs less for each than P2PKH.
- **A stolen signature:** `ANYONECANPAY` on the NFT's input would let others
  add inputs. Wallets sign with `SIGHASH_ALL`, which covers them.

## Tested

`shares/bch_payout_vault_tests.rs` runs the script in this repository's
machine and in libauth's BCH 2026 VM, which agree: the holder sweeps and may
hand the NFT on in the same transaction; no NFT, another category, a mutable
NFT and a sweep that burns it are refused; a fungible token of the category
opens the vault, which is why the genesis is checked.

On BCHN 29.2.0 regtest on 2026-12-23, with standardness rules on, a block's
coinbase paid a vault. BCHN refused to spend it alone, beside another coin,
and in a sweep that burned the NFT (`mandatory-script-verify-flag-failed`).
The holder swept it in 335 bytes, signed with
`SIGHASH_ALL | SIGHASH_FORKID | SIGHASH_UTXOS`; the NFT then moved to a second
address, whose holder swept the next payout. Not tested: a pool node paying a
vault end to end, wallets, and any marketplace.

## What building it would take

One command to print a vault's address and share address from a category, and
one page that finds a vault's coins and asks a connected wallet to sign the
sweep. Neither touches the node.
