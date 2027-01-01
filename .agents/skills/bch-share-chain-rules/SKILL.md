---
name: bch-share-chain-rules
description: Use when a change could make two P2Pool nodes disagree -- which shares or share headers are valid, how chain work or fork choice is counted, what a share coinbase or the Bitcoin Cash block's coinbase pays (PPLNS window, weights, cuts, donation, genesis), the share header or message format, or the share-version vote -- and when reviewing such a change. Covers naming it, the plain-words explanation, the agreement before merge, the protocol tag, the store format and the rollout. Do NOT use for Bitcoin Cash's own rules, which this project never changes (bch-not-btc).
---

# Share-chain rule changes

P2Pool's share-chain rules decide which shares a node accepts and how the
coinbase of a found Bitcoin Cash block is split. Every node must apply the
same rules, or the share chain splits and miners are paid differently by
different nodes. The Bitcoin Cash node never sees these rules, except
through the coinbase of the block P2Pool builds.

## Is it a rule change?

It is if two nodes, one with the change and one without, could disagree
about the same share or the same coinbase. Examples:

- share and header validation (`docs/sharechain/validation.md`);
- chain work, uncle rules, fork choice;
- the PPLNS window, weights, cuts, donation, the genesis payout;
- the share header, share messages, merkle commitments;
- what goes into the Bitcoin Cash coinbase.

It is not if only what a node sends, asks for, logs or stores locally
changes. Sync serving, RPC fallbacks, metrics and performance work are not
rule changes. Example: answering header requests with the confirmed share
first at a crowded height changed what is sent, not what is valid.

## Naming

The text says "share-chain rules", never "consensus" alone. "Bitcoin Cash
consensus" means Bitcoin Cash's own rules, which this project never
changes. Each rule change says plainly that the Bitcoin Cash node does not
see it, or what it sees in the coinbase.

## Agreement before merge

The PR explains the change in plain words before it is merged, and the
fork's maintainer agrees to it:

- what changes, in one or two sentences a miner would follow;
- what the Bitcoin Cash node sees (usually nothing, or the coinbase);
- what could go wrong, and for whom;
- who must upgrade, and whether the chain restarts.

A reviewer's or another agent's agreement does not replace the
maintainer's. A change to what goes into the Bitcoin Cash coinbase needs
the same agreement even when no share-chain rule moves.

## How it ships

The correct rule is preferred over a compatibility shim. Which way a rule
change goes depends on one thing, whether the mainnet share chain has started
(the maintainer's decision of 2027-01-01):

1. **Until mainnet starts, a flag day.** The new rule goes into share version
   1 and the old one leaves the code. It gets a new rule tag segment in the
   protocol string, so old and new nodes no longer negotiate, every node
   upgrades together, and chipnet starts its share chain anew. Keep no old
   rule for compatibility: there is no chain that needs it, and mainnet is to
   start with the rules chipnet runs, under the same number.
2. **From the mainnet start on, the share-version vote**
   (`shares/share_version.rs`), on chipnet first and on mainnet later under
   the same number. The new rules become share version `n + 1`,
   `MAX_SUPPORTED_SHARE_VERSION` rises, and the old rules stay for shares of
   the old version. Nodes on both versions keep peering while the vote runs,
   so the rule tag does not change (`RULE_TAG_BY_SHARE_VERSION` pins it per
   version). A share switches only when 60% of the work in the vote span,
   about three days below its parent, desires the new version; a node produces
   it at 95%. Operators vote by upgrading; the upgrade watch
   (`node/upgrade_watch.rs`, `/share_version`, the dashboard banner) tells the
   ones who have not. A flag day is then an exception the maintainer approves
   case by case, for a change the vote cannot carry, such as a share encoding
   old nodes cannot read.

A new P2P message is neither: it raises `BCH_MESSAGE_VERSION`
(`node/messages.rs`) and goes only to peers whose handshake gave that version.

A rule that differs by share version has to reach every place that builds or
judges a share, with the version of the right share: the window of the paying
block, the prepared jobs, the key that credits a weak share, the token check,
the share transaction pool, and both receivers, which check the vote before
they store or relay. #349, #432 and #452 each did that, and #457 took it out
again, so their diffs list the places.

For a flag day:

- A `pub const BCH_..._RULE_TAG: &str` sits beside the rule it names. It is
  added to `share_chain_rule_tag` in `node/behaviour/request_response.rs`,
  and that function's doc comment says what the rule is and why it is a
  flag day.
- A test there shows the new string differs from the one before
  (`test_bitcoin_cash_protocol_string_differs_from_the_string_before_...`).
- If a node could not sync the existing chain under the new rule, or a
  store holds data validated under the old one, `STORE_FORMAT_VERSION` in
  `store/mod.rs` rises, with a dated line in its doc comment, and the
  `OutdatedStore` message says what changed. Old stores are then refused
  at start-up and the chain is synced from scratch.
- Everything pinned to the old chain goes. `BUILTIN_TRUSTED_SHARE_CHIPNET`
  becomes `None` and `CHIPNET_SHARE_CHAIN_STARTED` the new date
  (`p2poolv2_config/src/lib.rs`): with the old share built in, every node
  stops at its height, days after the start. A test compares the share's
  `store_format` with `STORE_FORMAT_VERSION`. The upgrade notes tell operators
  to take their own `[network] trusted_share` out.
- Chipnet and mainnet keep the same rules.
- The upgrade notes tell operators to delete only the store directory:
  `payout_trees/` beside it carries the payout trees still waiting into the
  new store (`node/payout_tree_folder.rs`).

## Evidence and docs

- A run before and after the change, on regtest or in the sim, measures
  the difference it makes (bch-e2e-evidence). Example: the genesis
  last-resort rule was shown by the share of blocks that paid the genesis
  key, before and after.
- The rule's page under `docs/sharechain/` and the CHANGELOG entry say
  that share-chain rules change and how nodes upgrade.
- The porting specification under `docs/porting/spec/` changes in the same
  pull request: the section that states the rule, its `path:line`
  citations, its Open questions, and the vectors in `docs/porting/vectors/`
  when bytes or arithmetic change. Other pool software implements the
  share chain from that specification, so a rule it does not state is a
  rule their nodes break. "Share-chain docs stay current" in AGENTS.md has
  the checklist; the `Share-chain docs` workflow enforces it per pull
  request.
- A change to the protocol string, a new share version or a new message
  version adds a row to "Porting spec versions" in `rule-history.md` (the
  next `sharechain-spec-N` and what a port changes), and the merge commit
  is tagged with that name. A share version the vote activates keeps the
  rule tag: add its row to `RULE_TAG_BY_SHARE_VERSION` in
  `node/behaviour/request_response.rs` with the same tag. Pools that run their own
  software pin a spec version; without the row they cannot tell what to
  change.
- This holds for changes that are not rule changes too, whenever they
  change what a compatible peer must match: a message limit, a disconnect,
  sync or relay behaviour a peer relies on.
