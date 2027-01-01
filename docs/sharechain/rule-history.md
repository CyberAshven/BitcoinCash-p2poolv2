# Share-chain rule history

The code describes each Bitcoin Cash share-chain rule as it is now. This
page keeps the history: which protocol string segment, store format,
constant, genesis share or job token layout changed, when, and in which
pull request. `CHANGELOG.md` lists the same changes from an operator's side.
The Bitcoin share chain follows upstream P2Poolv2 and is not listed here.

Until the mainnet share chain starts, every rule change is a flag day: the
rule goes into share version 1, every node upgrades together, and the share
chain starts anew from a fresh store. From that start on, a new rule is a new
share version that the miners vote in, first on chipnet and then on mainnet
under the same number ([Share versions](#share-versions)).

On a flag day operators delete only the store directory: `payout_trees/`
beside it keeps a copy of every payout tree still waiting, which the node
puts back into the fresh store (`node/payout_tree_folder.rs`). A
`[network] trusted_share` in the config goes as well, since the new chain has
another share at its height. Before deleting the store, check
that the folder holds a `<coinbase txid>.tree` file for every tree the old
node lists at `/payout_trees` as not executed, then stop the node and check
that its log shows no `Failed to save the payout tree` line after that check.
A copy that failed is only logged, so keep the old store until such a tree
is executed.

Dates are when the rule was made; the PR column names the pull request that
brought it to `alpha`.

Other pool software follows these changes through the versions of the
porting specification: [Porting spec versions](#porting-spec-versions).

## The protocol string

A Bitcoin Cash node's libp2p protocol string is

```text
/p2pool/<network>/<genesis tag>/<rule tag>/<message tag>/1.0.0
```

for the Noise prologue and Identify; request-response offers it ending in
`/1.1.0` only on Bitcoin Cash (a Bitcoin node also offers `/1.0.0`), and Kademlia's ends in `/kad/1.0.0`. The genesis
tag is the first eight hex characters of the genesis share's hash. The rule
tag joins one segment per share-chain rule (`share_chain_rule_tag` in
`p2poolv2_lib/src/node/behaviour/request_response.rs`), each built from the
rule's own constants, so changing a rule changes the string. The message tag
(`BCH_MESSAGES_TAG`) is fixed at `messages-by-handshake`: nodes agree on
their P2P messages through the message version in their handshake
(`BCH_MESSAGE_VERSION`), so a message change no longer changes the string.
Nodes whose strings differ fail the handshake instead of rejecting each
other's shares.

## How a change reaches the network

| Change | How | Old and new nodes |
| --- | --- | --- |
| A share-chain rule, until the mainnet share chain starts | A flag day: the rule goes into share version 1, with a new rule tag segment and a new store format, and the share chain starts anew | Stop peering at once; every node upgrades together |
| A share-chain rule, from that start on | The share-version vote, first on chipnet and then on mainnet: `MAX_SUPPORTED_SHARE_VERSION` rises; the rule tag stays (a test pins the tag for each share version) | Keep peering while the vote runs; shares switch at 60% of the vote span's work, nodes produce the new version at 95%, and nodes still on the old version then fall behind. The upgrade watch (`node::upgrade_watch`, `/share_version`, the dashboard banner) tells their operators in stages. |
| A P2P message | `BCH_MESSAGE_VERSION` rises; the new message goes only to peers whose handshake gave that version | Keep peering for good |
| Retiring old messages | `BCH_MIN_MESSAGE_VERSION` rises | Peers below it are disconnected |

Either kind of share-chain rule change gives the porting specification a
new version ([Porting spec versions](#porting-spec-versions)); a message
version does too.

Upstream P2Poolv2's process (`docs/C4.md` section 2.8 in
[p2poolv2/p2poolv2](https://github.com/p2poolv2/p2poolv2)) asks the same
after its first mainnet release: a consensus change merges disabled on
mainnet with an activation mechanism such as miner signalling, after at
least 30 days active on a test network. Before mainnet it allows a share
chain reset instead, which is what the flag days here are. On Bitcoin
Cash the share-version vote is that signalling, and its header fields
(`version`, `desired_version`) are already in every share.

The rule tag's segments today, in order:

| Segment | Rule | Constant |
| --- | --- | --- |
| `pplns-k3-m100` | PPLNS window of three blocks of work, 100-share maturity | `BCH_PPLNS_WINDOW_BLOCKS`, `BCH_COINBASE_MATURITY` |
| `asert-parent` | share ASERT anchored at each share's parent | `BCH_ASERT_ANCHOR_TAG` |
| `trade-htlc` | share transaction rules and the share-trading contract | `BCH_SHARE_TRADE_RULE_TAG` |
| `payout-holder` | each share paid to the holder of its payout right | `BCH_PAYOUT_HOLDER_RULE_TAG` |
| `payout-hybrid-t3072-f500-r1to3-z8-cov1` | hybrid payouts and the payout tree | `bch_payout_rule_tag()` |
| `cuts-per-share` | donation and fee off each share's own weight | `BCH_PER_SHARE_CUTS_RULE_TAG` |
| `uncle-once` | an uncle has one nephew on a chain | `BCH_UNCLE_ONCE_RULE_TAG` |
| `uncle-coinbase` | each uncle is judged by its own coinbase check, not stored status | `BCH_UNCLE_COINBASE_RULE_TAG` |
| `body-1000000-204800` | share body limit | `BCH_SHARE_BODY_RULE_TAG` |
| `payee-p2pkh-p2sh20-p2sh32` | payout scripts | `BCH_PAYOUT_SCRIPT_RULE_TAG` |
| `merkle32` | coinbase merkle branch length | `bch_merkle_rule_tag()` |
| `depths-m100` | depths from the 100-share maturity | `bch_depth_rule_tag()` |
| `sigchecks3000-1452` | SigChecks per transaction and per share | `bch_sig_checks_rule_tag()` |
| `no-segwit` | no witness commitment in a coinbase | `BCH_NO_SEGWIT_RULE_TAG` |
| `weight-work` | shares weighted by exact work | `BCH_WORK_WEIGHT_RULE_TAG` |
| `mm2-roots-asert8-ticks-prev` | merge-mining format v2 and the token ASERT check, by the ticks of the known block a share builds on | `BCH_MERGE_MINING_RULE_TAG` |
| `version-vote` | the share-version vote | `BCH_SHARE_VERSION_RULE_TAG` |
| `bch-prev-1off-ticks` | mining on the current Bitcoin Cash chain | `BCH_CURRENT_CHAIN_RULE_TAG` |
| `main-chain-majority` | pay the window's main chain when the paying chain holds less than half of the window's work and the main chain more than half | `BCH_MAIN_CHAIN_RULE_TAG` |
| `genesis-unpaid` | genesis is never paid; a window paying no entry pays the paying share alone | `BCH_GENESIS_UNPAID_RULE_TAG` |
| `band-c64` | the difficulty band | `BCH_BAND_RULE_TAG` |
| `levels-546x2-k1` | payout levels | `BCH_PAYOUT_LEVELS_RULE_TAG` |
| `weak4-640-100-48-256-320-64-4096-64-32-summary` | weak shares | `BCH_WEAK_SHARE_RULE_TAG` |
| `own-work` | chain work counts each share's own work only | `BCH_OWN_WORK_RULE_TAG` |
| `found-block-on-chain` | a share that found a block is paid only on a chain holding the block | `BCH_FOUND_BLOCK_RULE_TAG` |
| `donation-any-address` | a donation may pay any payout address; peers check only its rate | `BCH_DONATION_ANY_ADDRESS_RULE_TAG` |
| `canonical-targets` | `bits` and `wanted_bits` are canonical compact targets | `BCH_CANONICAL_TARGETS_RULE_TAG` |
| `coinbase-limit` | a share may limit the length of its own coinbase | `BCH_COINBASE_LIMIT_RULE_TAG` |
| `signed-lines` | a share may carry transactions that their owner signed as a line of text | `BCH_SIGNED_LINES_RULE_TAG` |

The message tag today is `messages-by-handshake`, with message version 3.

## Rule segments

The weak-share segment has its own table below.

| Date | Segment | Change | PR |
| --- | --- | --- | --- |
| 2026-10-18 | `pplns-k3-m100` | The PPLNS window is sized by the paying block's difficulty, behind a 100-share maturity. | v0.0.1-alpha, 2026-10-19 refresh |
| 2026-10-19 | `asert-parent` | Share ASERT is anchored at each share's parent instead of genesis. | v0.0.1-alpha, 2026-10-22 refresh |
| 2026-10-22 | `trade-htlc` | Share transactions may spend the share-trading contract; outputs must be P2PKH or P2SH32 above dust; a share transaction must be final at its share's height. | #20 |
| 2026-10-22 | `payout-holder` | A share's weight is paid to the holder of its payout right, not always to its miner. | #26 |
| 2026-10-23 | `payout-cap11` | At most 11 payout outputs in a coinbase, the rest paid to one payee drawn by weight. Replaced by the hybrid payout a day later. | #30 |
| 2026-10-23 | `uncle-once` | An uncle may have only one nephew on a chain. | #32 |
| 2026-10-24 | rule batch | `payout-hybrid-t3072-f500-r1to3-z8-cov1` replaces `payout-cap11`, and `body-1000000-204800`, `payee-p2pkh-p2sh20-p2sh32`, `merkle32`, `depths-m100`, `sigchecks3000-1452`, `no-segwit`, `weight-work`, `mm2-roots-asert` and `version-vote` are added. The donation and fee caps become 10% each. | #33 |
| 2026-10-29 | `cuts-per-share` | Donation and fee come off each share's own weight; added after the hybrid payout. | #33 |
| 2026-10-29 | `mm2-roots-asert8` | The test networks' ASERT band for token shares widens to an eighth to 8 times the computed target; its easy side was 1.05. | #33 |
| 2026-10-30 | `bch-prev-1off` | Mining on the current chain: shares carry the Bitcoin Cash headers a peer needs, and a share is paid only for work on the paying share's BCH chain or one block off it. | #37 |
| 2026-11-05 | `genesis-last-resort` | The genesis share is paid only when nothing else in the window is. | #68 |
| 2026-11-09 | `band-c64` | One share chain per network, the former mini chain, and the difficulty band in each share header. | #82 |
| 2026-11-09 | `levels-546x2` | Payout levels: each share header carries its miner's level, and a payee below its level is paid by a draw. | #83 |
| 2026-11-09 | `weak-64-500-6` | Weak shares. | #84 |
| 2026-11-12 | `levels-546x2-k1` | Payout level 0 is not valid: its 546 satoshis fell below dust in the payout tree. | #102 |
| 2026-11-15 | `bch-prev-1off-ticks`, `mm2-roots-asert8-ticks` | Each known BCH header carries its CHIP-2025-03 ticks and next interval, worked out from its own branch; the required nBits, the window sizing and the token ASERT band follow them. Before, each node learned one-minute blocks while running, so two nodes could require different nBits of one header. | #136 |
| 2026-12-04 | `own-work` | A share's chain work counts its own work only, not the work of the uncles it names, which upstream `604fe3ce` counts; uncles are still paid. Counting it let a private fork of light shares, naming the public chain's shares as uncles, outgrow the public chain with a fraction of a percent of the hashrate. | #234 |
| 2026-12-05 | `found-block-on-chain` | A share whose hash meets the nBits Bitcoin Cash requires after its BCH prev found a block, and a coinbase pays it, as a share or an uncle, only when the paying chain holds that block. A withheld, invalid or orphaned block's share earns nothing, so Coinbase-Only Job Declaration is open to every miner. | #245 |
| 2026-12-17 | `donation-any-address` | The donation address is a node setting (`donation_address`), as on upstream P2Poolv2, and peers check only the rate: at most 10% each for the node and for a miner. Before, every node required one built-in donation key, so changing the address needed a flag day. A node without `donation_address` donates nothing and refuses a miner's `donation=` above 0. The rule is looser than the one before it, so a store validated under the old rule needs no reset. | #327 |
| 2026-12-17 | `main-chain-half`, `genesis-unpaid`, `uncle-coinbase` | Main-chain fallback when the paying chain holds less than half of window work; genesis is never paid and a window paying no entry pays the paying share alone (`genesis-unpaid` replaces `genesis-last-resort`); each uncle is judged by its own coinbase check instead of stored status (#262). | #314 |
| 2027-01-01 | `mm2-roots-asert8-ticks-prev`, `main-chain-majority`, `canonical-targets`, `coinbase-limit`, `signed-lines` | One share version until mainnet: what share versions 2 to 4 brought ([Share versions](#share-versions)) holds for every share from the first one on, and the rules below them are gone. The first segment replaces `mm2-roots-asert8-ticks`, the second `main-chain-half`, and the other three are new. | #457 |

## Weak-share segment

| Date | Segment | Change | PR |
| --- | --- | --- | --- |
| 2026-11-09 | `weak-64-500-6` | Weak shares: at most 64 a share, a 500 basis point includer cut, a depth of 6. | #84 |
| 2026-11-12 | `weak2-64-500-6` | The weak root commits each carried weak share's whole encoding, not only its proof-of-work hash, which had let a relaying peer alter a weak share and get an honest share marked invalid. | #91 |
| 2026-11-12 | `weak2-64-100-48-256` | Study #85: the includer cut falls to 100 basis points, the depth rises to 48, and `R_MAX` falls from 4096 to 256 and joins the segment. | #98 |
| 2026-11-12 | `weak3-64-100-48-256` | A carried weak share is held to its carrier's time, not each node's clock. | #103 |
| 2026-11-15 | `weak4-640-100-48-256-320-64-4096` | The weak ratio follows the weak shares that ask: headers count them (`weak_asking`), `wanted_bits` may be easier than the share's target, and a share may carry 640 weak shares in 960 KiB. The segment gains `WEAK_FILL_MAX`, `WEAK_ASK_DIVISOR` and `R_ASK_MAX`. | #118 |
| 2026-11-16 | `weak4-640-100-48-256-320-64-4096-64-32` | Before any node ran `weak4`: more than 64 weak shares a share only while more than one in 64 of them ask (`WEAK_IDLE_CAP`), and a genesis weak ratio of 32. | #118 |
| 2026-11-16 | `weak4-640-100-48-256-320-64-4096-64-32-summary` | The weak root also commits the summary of the carried weak shares, so a node can prune whole weak shares and serve their summary. | #129 |

## Message segment

Not a share-chain rule: shares and stores are the same either side of it,
but nodes that cannot read each other's messages must not peer.

| Date | Segment | Change | PR |
| --- | --- | --- | --- |
| 2026-11-15 | `weak-by-hash` | A new share lists the weak shares it carries by hash (`ShareWithWeakHashes`), and a peer asks for the ones it lacks (`GetCarriedWeakShares`, `CarriedWeakShares`). | #121 |
| 2026-11-16 | `without-payouts` | A new share with large coinbase outputs is relayed without them (`ShareWithoutPayouts`). | #131 |
| 2026-11-18 | `headers-resume` | Upstream's request-response protocol 1.1.0: a header request carries the last header the requester got (`resume_after`), and the answer serves every share at a height, paging inside a height, where 1.0.0 cuts each height at 20 shares. The segment keeps Bitcoin Cash nodes on 1.1.0 with each other. | #152 |
| 2026-12-12 | `messages-by-handshake` | The last message flag day. The tag stops naming the messages: each node gives its message version in its handshake (message type 17, `HANDSHAKE_WITH_MESSAGE_VERSION`), and version 1 is the set `weak-by-hash/without-payouts/headers-resume` named. Later message changes raise the version and keep old and new nodes peering. | #303 |

Since then a message change raises the message version
(`BCH_MESSAGE_VERSION`) and leaves the string alone:

| Date | Message version | Change | PR |
| --- | --- | --- | --- |
| 2026-12-22 | 2 | `OutOfBand` (message type 18): notes and the bytes of [out-of-band](../out-of-band/README.md) payloads, and what nodes do for each other to announce them, sent only to peers on version 2. The share chain needs none of it: a node on version 1 keeps peering and misses no share. | #297 |
| 2026-12-30 | 3 | The line a claim signs names the base chain and the genesis tag, so a note holds on one share chain only. Nodes on version 3 trade `OutOfBand` with each other and not with version 2, which reads the new signatures as bad. Shares and everything else pass as before. | #400 |

## Store format

`STORE_FORMAT_VERSION` in `p2poolv2_lib/src/store/mod.rs`. A node refuses a
store of another format at start-up; delete the store directory and restart
to resync. Before format 1 a store had no version: earlier rule changes
needed a new store all the same, and #32 added a byte to each stored output.

| Format | Date | What changed | PR |
| --- | --- | --- | --- |
| 1 | 2026-10-30 | Chain work counts the work of each uncle a share names (upstream `604fe3ce`). | #37 |
| 2 | 2026-11-05 | Genesis is paid only as the last resort; a chain's first hours were validated under the old rule. | #68 |
| 3 | 2026-11-09 | One share chain, and headers carry the difficulty band. | #82 |
| 4 | 2026-11-09 | Headers carry a payout level. | #83 |
| 5 | 2026-11-09 | Headers carry a weak ratio and commit weak shares; the store keeps weak shares and their summary. | #84 |
| 6 | 2026-11-12 | The weak root commits whole weak shares. | #91 |
| 7 | 2026-11-12 | Weak-share constants of study #85. | #98 |
| 8 | 2026-11-12 | Payout level 0 is not valid. | #102 |
| 9 | 2026-11-12 | A carried weak share is held to its carrier's time. | #103 |
| 10 | 2026-11-15 | Headers count the weak shares that ask, and the weak ratio follows them. | #118 |
| 11 | 2026-11-16 | The weak root commits the summary; `WeakSummaries` keeps the leaf root beside it, and whole weak shares are pruned one payout depth below the confirmed tip. | #129 |
| 12 | 2026-11-16 | Known BCH headers carry their CHIP-2025-03 ticks and next interval. | #136 |
| 13 | 2026-12-04 | Bitcoin Cash chain work counts each share's own work only. | #234 |
| 14 | 2026-12-10 | A share that found a block is paid only on a chain holding the block (`found-block-on-chain`). The flag day itself, on 2026-12-05, kept format 13, so a store validated under the old payout rule was not refused; format 14 refuses it. | #245 |
| 15 | 2026-12-17 | Main-chain fallback (`main-chain-half`), genesis never paid (`genesis-unpaid`), and uncle coinbase validation (`uncle-coinbase`). | #314 |
| 16 | 2027-01-01 | One share version: the rules of share versions 2 to 4 are part of version 1, and the share chain starts anew with them. | #457 |

## Constants

| Constant | Was | Now | Date | PR |
| --- | --- | --- | --- | --- |
| `INCLUDER_CUT` | 500 basis points | 100 basis points | 2026-11-12 | #98 |
| `WEAK_DEPTH` | 6 shares | 48 shares | 2026-11-12 | #98 |
| `WEAK_RATIO_MAX_MULTIPLE` (`R_MAX`) | 4096 | 256 | 2026-11-12 | #98 |
| `WEAK_CAP` | 64 | 640, more than `WEAK_IDLE_CAP` (64) only while asks open it | 2026-11-15 | #118 |
| `WEAK_BYTES` | 96 KiB | 960 KiB | 2026-11-15 | #118 |
| `MAX_P2P_MESSAGE_SIZE` | 1,280 KiB | 2,144 KiB: up by the 864 KiB `WEAK_BYTES` gained | 2026-11-15 | #118 |
| `GENESIS_WEAK_RATIO_MULTIPLE` | `R_MAX` (4096, then 256) | 32 | 2026-11-16 | #118 |
| `BCH_PRUNE_DEPTH` | 2 x `BCH_PAYOUT_DEPTH` | 2 x `BCH_PAYOUT_DEPTH` + `WEAK_DEPTH`, so a syncing node fetches the summaries its payouts read | 2026-11-16 | #132 |

## Share versions

Until the mainnet share chain starts there is one share version. Version 1 is
every rule of the segments above, on every network, and a new rule goes into
it by a flag day. So mainnet starts with the rules chipnet has run, under the
same number, and no rule is kept for a chain that nobody has to stay
compatible with. From that start on a vote activates each new rule as the
next version, 2 and then 3: first on chipnet, then on mainnet under the same
number. The maintainer decided this on 2027-01-01.

| Version | Since | Rules | PR |
| --- | --- | --- | --- |
| 1 | 2026-10-24 | Every rule of the segments above. | #33, then each flag day |

A chain switches to a voted version at the first share that 60% of the vote
span's work allows, so each chain has its own switch height.

Between 2026-12-23 and 2027-01-01 three sets of rules were written as
versions 2 to 4, for the vote. They are part of version 1 now, and the
numbers are free again:

| Version then | Written | Rules it brought | Segment today | PR |
| --- | --- | --- | --- | --- |
| 2 | 2026-12-23 | A window's main chain is paid only when it holds more than half of the window's work ([#325](https://github.com/CyberAshven/BitcoinCash-p2poolv2/issues/325)). `bits` and `wanted_bits` are canonical compact targets ([#261](https://github.com/CyberAshven/BitcoinCash-p2poolv2/issues/261)). A token share is checked by the known block it builds on, not by pinned switch heights ([#260](https://github.com/CyberAshven/BitcoinCash-p2poolv2/issues/260)). | `main-chain-majority`, `canonical-targets`, `mm2-roots-asert8-ticks-prev` | #349 |
| 3 | 2026-12-31 | A share may limit the length of its own coinbase, for a miner whose device cannot read a longer one; the payees past the limit are paid through the payout tree ([#428](https://github.com/CyberAshven/BitcoinCash-p2poolv2/issues/428)). The limit takes the five free bits of the payout level's byte. | `coinbase-limit` | [#432](https://github.com/CyberAshven/BitcoinCash-p2poolv2/pull/432) |
| 4 | 2027-01-01 | A share may carry transactions that their owner signed as a line of text in a wallet: to give shares away, to lock them in the trade contract, to claim them or to take them back ([signed lines](signed-lines.md), [#175](https://github.com/CyberAshven/BitcoinCash-p2poolv2/issues/175)). Each output of such a transaction keeps the root height of the input in its own place. | `signed-lines` | [#441](https://github.com/CyberAshven/BitcoinCash-p2poolv2/pull/441), [#452](https://github.com/CyberAshven/BitcoinCash-p2poolv2/pull/452) |

## Genesis shares

The genesis share's hash names the share chain in every protocol string.
The pinned hashes (`bch_genesis` tests) changed with these flag days:

| Date | Why | PR |
| --- | --- | --- |
| 2026-11-09 | The share header gained the band, the payout level and the weak ratio and weak shares; the merged chain keeps the mini chain's anchor. | #82, #83, #84 |
| 2026-11-12 | The genesis weak ratio is `R_MAX`, which fell from 4096 to 256. | #98 |
| 2026-11-12 | The genesis share's payout level is the lowest valid one, 1. | #102 |
| 2026-11-15 | The header gained `weak_asking`. | #118 |
| 2026-11-16 | The genesis weak ratio is 32, not `R_MAX`. | #118 |

## Job Declaration token layout

`BCH_JOB_TOKEN_VERSION` in `p2poolv2_lib/src/shares/share_commitment.rs`.

| Layout | Change | Date | PR |
| --- | --- | --- | --- |
| 2 | The share version follows the fee. | 2026-10-24 | #33 |
| 3 | The band cap follows the share version. | 2026-11-09 | #82 |
| 4 | The payout level follows the band cap. | 2026-11-09 | #83 |
| 5 | The weak ratio follows the payout level. | 2026-11-09 | #84 |

## Porting spec versions

Other pool software implements the share chain from
[docs/porting/](../porting/README.md). Each change a port must follow gives
that specification a new version: a git tag `sharechain-spec-N` on the
`alpha` commit where the specification, its vectors and the code agree. That
is a change to the protocol string (a flag day), a new share version (a
rule the vote activates, which keeps the string), or a new message version
(which keeps it too). The last column says what a port changes to move to the
version from the one before
([Keeping up with rule changes](../porting/README.md#keeping-up-with-rule-changes)).

| Version | Date | Protocol string and store | What a port changes |
| --- | --- | --- | --- |
| `sharechain-spec-1` | 2026-12-12 | 23 rule tag segments: the list above without `uncle-coinbase`, `main-chain-half` and `donation-any-address`, and with `genesis-last-resort` in place of `genesis-unpaid`; message tag `messages-by-handshake`; message version 1; share version 1; store format 14; job token layout 5 | First version: sections 01 to 09, `bch-sv2-extensions.md` and every vector. |
| `sharechain-spec-2` | 2026-12-17 | The rule tag gains `donation-any-address` (24 rule segments); message version 1; share version 1; store format 14; job token layout 5 | Append `/donation-any-address` to the rule tag ([01](../porting/spec/01-transport-and-handshake.md) section 2.4), and stop requiring the built-in donation key: a donation may pay any payout address ([03](../porting/spec/03-share-format.md) section 2.4, [05](../porting/spec/05-validation.md) A5, [06](../porting/spec/06-coinbase-and-commitments.md) section 9, [07](../porting/spec/07-pplns-accounting.md) section 7). The vectors are unchanged. |
| `sharechain-spec-3` | 2026-12-17 | Adds `uncle-coinbase` and `main-chain-half`, replaces `genesis-last-resort` with `genesis-unpaid` (26 rule segments); store format 15; rest unchanged | Section 01 rule tags; section 05 C2 (`PaysNoEntry`) and C7b (`uncle-coinbase`); section 06 window error handling and the share transaction root the coinbase rebuild takes; section 07 step 4 main-chain fallback, step 6 `genesis-unpaid`, and `pplns.json` vectors `bch_main_chain_fallback` and `bch_paying_share_alone`. |
| `sharechain-spec-4` | 2026-12-23 | Protocol string, store format 15, message version 1 and job token layout 5 unchanged; share version 2, activated by the vote | Implement version 2 beside version 1 and set `desired_version` to 2: canonical `bits` and `wanted_bits` ([04](../porting/spec/04-difficulty.md) sections 1.5 and 3.3, `canonical` in `difficulty.json`); the majority main chain ([07](../porting/spec/07-pplns-accounting.md) section 6 step 4, `bch_main_chain_by_share_version` in `pplns.json`); token shares by their known BCH prev ([05](../porting/spec/05-validation.md) A11, V9). From version 2 on, and not below it: check the vote before storing, relaying or serving a share (R10, H9) and check uncle headers (V11b). The genesis share keeps `desired_version` 1 ([03](../porting/spec/03-share-format.md) section 9). |
| `sharechain-spec-5` | 2026-12-25 | Message version 2; the protocol string, store format, share versions and the rest unchanged | Nothing the share chain needs: a port may stay on message version 1. To take part in out-of-band payloads, give message version 2 and implement message type 18 ([02](../porting/spec/02-wire-messages.md) sections 6.9a and 6.16, [08](../porting/spec/08-sync-and-relay.md) section 12a). New vectors: the version 2 handshake, eleven `out_of_band_` frames and five payloads that must fail in `wire.json`, and signed claims and offers in `out_of_band.json`. |
| `sharechain-spec-6` | 2026-12-31 | Message version 3; the protocol string, store format, share versions and the rest unchanged | Nothing the share chain needs: a port may stay on message version 1. To take part in out-of-band payloads, give message version 3, trade message type 18 only with peers on version 3 or newer, and make and read claims in their one form: 135 bytes, signed as a wallet signs a message, over a line that names the base chain, the network and the genesis tag ([02](../porting/spec/02-wire-messages.md) sections 6.9a and 6.16, [08](../porting/spec/08-sync-and-relay.md) section 12a). The claims with a share key's Schnorr signature are gone, since 2026-12-28 and without a message version of their own. New vectors: the version 3 handshake in `wire.json`, and every claim in `out_of_band.json`. |
| `sharechain-spec-7` | 2026-12-31 | Protocol string, store format 15, message version 3 and job token layout 5 unchanged; share version 3, activated by the vote | Implement version 3 beside versions 1 and 2 and set `desired_version` to 3: from version 3 on the payout level's byte holds a coinbase limit in its five high bits, in the header, in the commitment and in the job token ([03](../porting/spec/03-share-format.md) section 2.3, [06](../porting/spec/06-coinbase-and-commitments.md) sections 4.2, 7 and 11), and the coinbase keeps the lower of that limit and its split's own ([05](../porting/spec/05-validation.md) C6). Below version 3 a byte above 7 is refused, as before. New vector: `bch_coinbase_limits` in `coinbase.json`. |
| `sharechain-spec-8` | 2027-01-01 | Protocol string, store format 15, message version 3 and job token layout 5 unchanged; share version 4, activated by the vote | Implement version 4 beside versions 1 to 3 and set `desired_version` to 4: from version 4 on a share may carry transactions signed as a line of text. [Signed lines](signed-lines.md) has their forms, the line a node writes for each, the digest and the checks ([05](../porting/spec/05-validation.md) V16). Each output of one takes the root height of the input in its own place, in a share of any version ([05](../porting/spec/05-validation.md) section 7.4.1). Below version 4 such a transaction makes its share invalid, as before. New vectors: `message_spends.json`. Not new, but not written down before: a transaction may spend an output of an earlier transaction of its share, never one of a later transaction ([05](../porting/spec/05-validation.md) section 7.5). |
| `sharechain-spec-9` | 2027-01-01 | Flag day: 29 rule tag segments, with `mm2-roots-asert8-ticks-prev` in place of `mm2-roots-asert8-ticks`, `main-chain-majority` in place of `main-chain-half`, and `canonical-targets`, `coinbase-limit` and `signed-lines` at the end; store format 16; share version 1 alone; message version 3 and job token layout 5 unchanged | No rule that `sharechain-spec-8` did not have. Apply what share versions 2 to 4 brought to every share of version 1, take out the rules below them, and produce shares of version 1 that desire 1. Change the rule tag ([01](../porting/spec/01-transport-and-handshake.md) section 2.4). The vote stays as it was, and its check comes for every share before it is stored, relayed or served ([05](../porting/spec/05-validation.md) R10, H9), as the header checks of every uncle do before its nephew is valid (V11b). Vectors: in `pplns.json` `bch_main_chain_majority` replaces `bch_main_chain_by_share_version`, and `bch_main_chain_fallback` names the new segment; `bch_coinbase_limits` in `coinbase.json` has no versions any more. |
