# 06 Coinbase and commitments

> Native peer only: section 06 of 09.
> Previous: [05 Validation](05-validation.md).
> Next: [07 PPLNS accounting](07-pplns-accounting.md).
> Running a node beside your pool? You do not need this page:
> [Find your page](../README.md#find-your-page).

Scope: the byte-exact Bitcoin Cash coinbase that pays a share's PPLNS
window, the share commitment it ends with, the coinbase proof and merkle
branch that tie a share header to the Bitcoin Cash block header, and how a
peer rebuilds the coinbase when a share is relayed without its payout
outputs. Every node on the share chain MUST build the same coinbase from
the same inputs: a validator rebuilds it and compares it whole, so one byte
of difference makes the share invalid. How the weights and amounts are
computed is in [07-pplns-accounting.md](07-pplns-accounting.md); this
section takes the canonical payee list as input.

Source of truth: commit `4ed23c0c` (branch `alpha`). All paths are relative
to the repository root; `lib/` stands for `p2poolv2_lib/src/`.

## 1. Overview

A share-paying coinbase is an ordinary Bitcoin Cash coinbase transaction
with a fixed field order. Serialized, it looks like this:

```text
version | 1 input (null prevout, scriptSig, sequence) | output count |
  out 0: CTMM merge-mining record        (zero value, 53 bytes)
  out 1..k: direct PPLNS payees          (canonical order)
  out k+1: payout tree root              (P2SH32, only when payees overflow)
  out k+2: padding                       (zero-value OP_RETURN, 11..74 bytes)
  out k+3: share commitment              (zero-value OP_RETURN, 43 bytes)
| lock time
\__________ prefix: a whole number of 64-byte SHA256 blocks __________/ \_ tail: 47 bytes _/
```

The padding output exists so that everything before the commitment output
is a multiple of 64 bytes. A peer can then check that a share header's
commitment ends a coinbase from a SHA256 midstate of the prefix, the
commitment hash and the lock time, without seeing the payouts (section 8).

The builder is `build_coinbase` (`lib/stratum/work/coinbase.rs:359`). The
job producer calls it from `lib/stratum/work/prepared_notify.rs:1558`; the
validator calls it from `rebuild_bitcoin_coinbase`
(`lib/shares/validation/mod.rs:1976`). A declared (miner-built) job uses
`build_declared_coinbase` (`lib/stratum/work/coinbase.rs:433`), which shares
the same output layout.

## 2. Transaction fields

| Field | Value | Citation |
|---|---|---|
| version | 2 (`02000000`) | `Version::TWO` at `lib/shares/validation/mod.rs:2020` and `lib/stratum/work/coinbase.rs:449` |
| input count | 1 | `build_coinbase`, `lib/stratum/work/coinbase.rs:413` |
| prevout | txid 32 zero bytes, index `0xffffffff` | `lib/stratum/work/coinbase.rs:397-405` |
| sequence | `0xfffffffe` (`feffffff`) | `BIP54_COINBASE_SEQUENCE`, `lib/stratum/work/coinbase.rs:40` |
| lock time | Bitcoin Cash height − 1, as a 4-byte little-endian block height | `lib/stratum/work/coinbase.rs:382` |
| witness | none; Bitcoin Cash has no SegWit | `validate_no_bch_witness_commitment`, `lib/shares/validation/mod.rs:1062` |

A peer MUST serialize the coinbase in the legacy (non-witness) format. The
height is the Bitcoin Cash block height the share header carries
(`bitcoin_height`, see [03-share-format.md](03-share-format.md)). A height
below 1 cannot produce a lock time and the build MUST fail
(`lib/stratum/work/coinbase.rs:382`, `lib/shares/coinbase_proof.rs:217-228`).

A Bitcoin Cash coinbase MUST NOT carry a BIP141 witness commitment output
(`validate_no_bch_witness_commitment`, `lib/shares/validation/mod.rs:1062`).

## 3. The scriptSig

### 3.1 Pool-built jobs

A coinbase built by a node for its own Stratum miners has a scriptSig of
exactly five data pushes, in this order (`build_coinbase`,
`lib/stratum/work/coinbase.rs:378-384`):

| # | Item | Encoding | Size |
|---|---|---|---|
| 1 | BIP34 height | minimal script number push (`push_int`), e.g. `02 fa01` for 506 | 4 bytes on mainnet heights |
| 2 | aux flags | one push of the template's `coinbaseaux.flags` bytes; an empty or absent value becomes the 1-byte push `01 00` | `parse_flags`, `lib/stratum/work/block_template.rs:605` |
| 3 | extranonce | `0c` then 12 bytes: extranonce1 (4) then extranonce2 (8) | `EXTRANONCE1_SIZE` `lib/stratum/session.rs:24`, `EXTRANONCE2_SIZE` `lib/stratum/session.rs:26` |
| 4 | nanosecond timestamp | `08` then a u64 little-endian | `lib/stratum/work/coinbase.rs:401` |
| 5 | pool signature | one push of the coinbase tag, at most 64 bytes; an empty tag is pushed as `00` | `MAX_COINBASE_TAG_BYTES`, `p2poolv2_coinbase_tag/src/lib.rs:59` |

Pushes 2 to 5 use the plain length-prefixed form for their length (opcode
`0x01`..`0x4b`, or `0x00` for empty). Only the aux flags can be longer
than 75 bytes; such a push uses `OP_PUSHDATA1` (`4c <length>`), as any
minimal data push does. A 1-byte value is NOT turned into
`OP_1`..`OP_16`: the empty flags push is `01 00`, not `00`. Before a miner
fills in its extranonce, the 12 bytes hold the placeholder
`EXTRANONCE_SEPARATOR`, twelve `0x01` bytes
(`lib/stratum/work/coinbase.rs:30`), which the Stratum job split looks for.

Bitcoin Cash limits a coinbase scriptSig to 100 bytes. The tag budget
`SCRIPT_SIG_TAG_ROOM` is 100 − 5 − 8 − 13 − 9 − 1 = 64 bytes
(`lib/stratum/work/coinbase_tag.rs:66`).

The coinbase tag (pool signature) is `P2Poolv2`, then lines separated by
`0x0F`: operator, node, and a 6-character share chain ID
(`COINBASE_TAG_MARKER` `p2poolv2_coinbase_tag/src/lib.rs:49`,
`COINBASE_TAG_SEPARATOR` `p2poolv2_coinbase_tag/src/lib.rs:53`,
`ShareChainId` `lib/stratum/work/coinbase_tag.rs:113`). Examples are in
`p2poolv2_coinbase_tag/coinbase-tag-examples.tsv`. The tag is not
consensus: a validator reads it back from the carried coinbase (section
9). A compatible node SHOULD write a tag in this format so pools and block
explorers can attribute blocks; it MAY write any bytes that fit.

### 3.2 Declared jobs

A share built from a Job Declaration (a miner-built template) carries a
declared coinbase in its header (`BchCoinbase`,
`lib/shares/bch_coinbase.rs:17`):

- `prefix`: the raw scriptSig bytes before the extranonce, at most 88
  bytes. It MUST begin with the canonical BIP34 height push for the share's
  height (`BchCoinbase::validate`, `lib/shares/bch_coinbase.rs:26-38`).
- `merge_mining`: the declared CTMM commitment (section 4.1). It MUST pass
  the format checks of section 4.1 (`MergeMiningCommitment::validate`,
  `lib/shares/merge_mining.rs:98`).

`BchCoinbase::validate` also requires the height to be at least 1 and
height − 1 to be below 500,000,000, a valid block-height lock time: the
lock time the coinbase carries (`lib/shares/bch_coinbase.rs:27-31`).

The scriptSig of a declared coinbase is exactly `prefix || extranonce`,
where the extranonce is 12 bytes (`build_declared_coinbase`,
`lib/stratum/work/coinbase.rs:417-447`). 88 + 12 = 100, Bitcoin Cash's
scriptSig limit. Everything else (version, sequence, lock time, outputs)
is the same as for a pool-built job.

`BchCoinbase` is serialized as a CompactSize length (one byte, since the
prefix is at most 88), the prefix bytes, then the 37-byte merge-mining
encoding (`lib/shares/bch_coinbase.rs:41-63`). A decoder MUST reject a
length above 88.

## 4. Outputs

The outputs MUST appear in this order. Bitcoin Cash sets no rule on output
order inside a transaction, so this order is the share chain's
(`lib/stratum/work/coinbase.rs:346-347`).

| Position | Output | Value | Script | Serialized size |
|---|---|---|---|---|
| 0 | CTMM merge-mining record | 0 | `6a 2a` + 42-byte payload | 53 |
| 1..k | direct payees | PPLNS amount | payee script (P2PKH, P2SH20 or P2SH32) | 34, 32 or 44 |
| k+1 | payout tree root, only if some payees go to the tree | tree value | P2SH32 `aa 20 <hash> 87` | 44 |
| k+2 | padding | 0 | `6a` + push of n zero bytes, 0 ≤ n ≤ 63 | 11 + n |
| k+3 | share commitment | 0 | `6a 20` + 32-byte commitment hash | 43 |

There is no separate donation or fee output on Bitcoin Cash. Donation and
operator fee recipients are payees like any other: they are credited in
the PPLNS weights ([07-pplns-accounting.md](07-pplns-accounting.md),
section 8) and take their place in the canonical order
(`append_hybrid_distribution` doc, `lib/accounting/payout/coinbase_budget.rs:216-218`;
`build_pplns_outputs`, `lib/accounting/payout/payout_distribution.rs:177`).

The builder MUST fail when there are no direct payout outputs
(`lib/stratum/work/coinbase.rs:362-366`): the check is on the direct
payees only, so a tree output alone does not satisfy it. A real payee list
always leaves at least one direct payee (the budget is at least 2,705 bytes
and one output at most 44), so this fails only when the payee list itself
is empty.

### 4.1 Output 0: the CTMM merge-mining record

Every Bitcoin Cash share coinbase carries this record at output 0, even
when no token is merge-mined (`place_merge_mining_output`,
`lib/stratum/work/coinbase.rs:341`; the validator always passes it on
Bitcoin Cash, `lib/shares/validation/mod.rs:2018`).

| Offset in output | Bytes | Value |
|---|---|---|
| 0 | 8 | value 0 |
| 8 | 1 | script length `2c` (44) |
| 9 | 1 | `6a` OP_RETURN |
| 10 | 1 | `2a` push 42 |
| 11 | 4 | `CTMM` (`43 54 4d 4d`), `MERGE_MINING_MAGIC`, `lib/shares/merge_mining.rs:48` |
| 15 | 1 | `02`, `MERGE_MINING_VERSION`, `lib/shares/merge_mining.rs:51` |
| 16 | 32 | aux tree root, as hashed (never byte-reversed) |
| 48 | 1 | tree height `h`, at most 16 (`MAX_MERGE_MINING_TREE_HEIGHT`, `lib/shares/merge_mining.rs:54`) |
| 49 | 4 | salt, u32 little-endian |

Sizes: `MERGE_MINING_PAYLOAD_LENGTH` 42 (`lib/shares/merge_mining.rs:58`),
`MERGE_MINING_OUTPUT_LENGTH` 53 (`lib/shares/merge_mining.rs:66`); payload
layout in `payload`, `lib/shares/merge_mining.rs:110`.

Which commitment is used (`merge_mining_commitment`,
`lib/shares/share_block/mod.rs:372`): the declared coinbase's if the header
has one, else the header's `pool_merge_mining` if present, else the exact
empty commitment (root all zeros, `h` = 0, salt 0). A commitment MUST have
`h` ≤ 16, and a zero root is allowed only as the exact empty commitment
(`validate`, `lib/shares/merge_mining.rs:99`).

The empty record serializes as:

```text
0000000000000000 2c 6a2a 43544d4d 02
0000000000000000000000000000000000000000000000000000000000000000 00 00000000
```

A share whose commitment is not empty is a token share
(`share_has_token_commitment`, `lib/shares/share_block/mod.rs:406`). That
changes its coinbase size limit (section 11).

### 4.2 Direct payees and the straddle rule

The payees arrive in canonical order with their amounts
([07-pplns-accounting.md](07-pplns-accounting.md), sections 10 and 11):
ascending weight, ties broken by locking script bytes, after the payout
level draw has removed payees that won nothing.

Each payee's output size is 8 + CompactSize(script length) + script length
(`output_size_for_script_length`, `lib/shares/bch_script.rs:256`): 34 for
P2PKH, 32 for P2SH20, 44 for P2SH32.

How many payees are paid directly (`direct_payee_count`,
`lib/accounting/payout/coinbase_budget.rs:393`):

```text
budget = coinbase_limit - 367                 # BCH_COINBASE_BYTES_BESIDE_PAYOUTS
total  = sum of every payee's output size
if total <= budget + 44:                      # 44 = TREE_OUTPUT_BYTES
    direct = all payees
else:
    direct = the longest prefix (in canonical order) whose sizes sum to <= budget
tree = the remaining payees
```

The first payee that does not fit (the straddler) and every payee after it
go to the tree, even when a later, smaller output would fit the bytes left.

`BCH_COINBASE_BYTES_BESIDE_PAYOUTS` is 51 + 100 + 2 + 53 + 44 + 74 + 43 =
367 (`lib/accounting/payout/coinbase_budget.rs:86`): fixed fields with a
one-byte output count (51), the largest scriptSig (100), two more
output-count bytes past 253 outputs (2), the CTMM record (53), the tree
output (44), the largest padding (74) and the commitment (43).
`coinbase_limit` is the share's limit from section 11: its kind's, or from
share version 3 on the one its header sets when that is lower.

Direct outputs are paid as they are, even below the dust threshold:
Bitcoin Cash consensus accepts any coinbase output value. A payee whose
amount rounded to 0 and was never drawn also gets a 0-value output
(`direct_payouts_below_dust_are_paid_as_they_are`,
`lib/accounting/payout/coinbase_budget/tests.rs:441`).

### 4.3 The payout tree output

When the tree payee list is not empty, the coinbase carries the tree's
root output right after the direct payees (`build_coinbase`,
`lib/stratum/work/coinbase.rs:406`). Section 6 defines the tree.

If building the tree fails with "insufficient value" (the tail cannot pay
its own fee at the highest rate, 3,000 satoshis per 1,000 bytes, and leave
its last payee above dust), there is
no tree output. Instead, the whole tail is paid as one direct output, to
the last (largest) tail payee, for the sum of the tail amounts, placed
where the tree output would have been (`append_hybrid_distribution`,
`lib/accounting/payout/coinbase_budget.rs:248-255`).

### 4.4 Padding and commitment outputs

The commitment output is the last output (`commitment_output`,
`lib/stratum/work/coinbase.rs:189`):

```text
0000000000000000 22 6a20 <32-byte commitment hash>
```

The hash bytes are the SHA256 output in hash order, not reversed. The
padding output sits just before it (`padding_output`,
`lib/stratum/work/coinbase.rs:214`): value 0 and script
`6a <n> <n zero bytes>`; for n = 0 the push is `00`, so the script is
`6a00`. Either way the output is 11 + n bytes.

Compute n as follows (`append_commitment_outputs`,
`lib/stratum/work/coinbase.rs:260`):

1. Build the coinbase with a padding output of n = 0 and the commitment
   output.
2. `L = serialized_size − 47`, where 47 is `COMMITMENT_TAIL_LENGTH` = 43 +
   4 bytes of lock time (`lib/stratum/work/coinbase.rs:52`).
3. `n = (64 − L mod 64) mod 64` (`padding_to_block_boundary`,
   `lib/stratum/work/coinbase.rs:243`).
4. Replace the padding with n zero bytes. The output count and the script
   length byte do not change, so the prefix grows by exactly n and becomes
   a multiple of 64 (`SHA256_BLOCK_SIZE`, `lib/stratum/work/coinbase.rs:56`).

## 5. Amounts, rounding, remainder and dust

The full algorithm is in [07-pplns-accounting.md](07-pplns-accounting.md),
sections 10 and 11. The rules that shape the coinbase are:

- The amount split is the coinbase's whole value. A validator uses the sum
  of the outputs of the coinbase the share carries
  (`bitcoin_coinbase_value`, `lib/shares/validation/mod.rs:475`), which
  MUST NOT exceed `MAX_MONEY`. A producer uses the template's
  `coinbasevalue` (`lib/stratum/work/notify.rs:96`).
- Each payee gets `floor(value × weight / total_weight)`, computed in 256
  bits. The remainder goes to the last payee in canonical order, the one
  with the largest weight (`canonical_payees`,
  `lib/accounting/payout/coinbase_budget.rs:297`).
- Payees below their payout level are then paid by a draw; a drawn payee
  that wins 0 gets no output (`draw_payout_levels`,
  `lib/accounting/payout/coinbase_budget.rs:347`).
- Dust is only handled in the tree: tree payees whose net amount at
  3,000 satoshis per 1,000 bytes is below dust are merged into the last
  tree payee (section
  6.3). Direct outputs are never merged.

The dust threshold for a script of length s is
`3 × ((8 + CompactSize(s) + s + 148) × 1000 / 1000)` satoshis
(`dust_threshold_for_script_length`, `lib/shares/bch_script.rs:249`;
`DUST_RELAY_FEE_PER_KILOBYTE` 1000 at `lib/shares/bch_script.rs:107`,
`DUST_SPENDING_INPUT_SIZE` 148 at `:110`, `DUST_FEE_MULTIPLE` 3 at `:113`).
That is 546 for P2PKH, 540 for P2SH20 and 576 for P2SH32.

## 6. The payout tree

The tree pays the payees that do not fit the coinbase. Each node is a
P2SH32 output whose redeem script fixes the one transaction that may spend
it. A peer MUST build the same tree, because the root's script hash is in
the coinbase. The design is in
[bch-hybrid-payouts.md](../../architecture/bch-hybrid-payouts.md),
section 5.

### 6.1 Constants

| Constant | Value | Citation |
|---|---|---|
| fan-out | 500 outputs per node | `BCH_PAYOUT_TREE_FAN_OUT`, `lib/accounting/payout/payout_tree.rs:51` |
| fee rate unit | satoshis per 1,000 bytes, as BCHN's `-minrelaytxfee` | `FEE_RATE_BYTES`, `lib/accounting/payout/payout_tree.rs:55` |
| fee rates | 1,000, 2,000 and 3,000 (1, 2 and 3 satoshis per byte) | `BCH_TREE_FEE_RATES`, `lib/accounting/payout/payout_tree.rs:59` |
| node tx version | 2 | `NODE_TRANSACTION_VERSION`, `lib/shares/bch_payout_covenant.rs:70` |
| node tx lock time | 0 | `NODE_LOCK_TIME`, `lib/shares/bch_payout_covenant.rs:73` |
| node input sequence | `0xffffffff` | `NODE_SEQUENCE`, `lib/shares/bch_payout_covenant.rs:76` |
| filler | 8 zero bytes per node output | `FILLER_BYTES_PER_OUTPUT`, `lib/shares/bch_payout_covenant.rs:85` |
| covenant version | 1 | `NODE_COVENANT_VERSION`, `lib/shares/bch_payout_covenant.rs:90` |
| rule tag | `payout-hybrid-t3072-f500-r1to3-z8-cov1` | `bch_payout_rule_tag`, `lib/accounting/payout/coinbase_budget.rs:112` |

### 6.2 Shape

Split the tree payees, in canonical order, into chunks of 500; each chunk
is a node. If more than one node results, split the nodes the same way,
and repeat until one root remains. Nodes are numbered root first, then
each lower level in order (`TreeShape::for_payees`,
`lib/accounting/payout/payout_tree.rs:145`). 500 payees give one node; 501
give a root and two nodes; 250,001 give 1 + 2 + 501 nodes
(`lib/accounting/payout/payout_tree/tests.rs:107-132`).

### 6.3 Dust merging

Before building, with R = 3,000 (`merge_dust_payees`,
`lib/accounting/payout/payout_tree.rs:437`):

1. Compute the shape and each node transaction's serialized size from a
   placeholder transaction: zero values, zero hashes, the root with three
   hashes and every other node with one (`node_sizes`,
   `lib/accounting/payout/payout_tree.rs:383`).
2. `shared = ceil(R × (Σ node sizes − Σ payee output sizes) / (1000 × payee_count))`
   (`shared_fee`, `lib/accounting/payout/payout_tree.rs:418`).
3. `net(p) = max(0, p.amount − (ceil(R × output_size(p) / 1000) + shared))`
   (`net_amount`, `lib/accounting/payout/payout_tree.rs:427`).
4. Every payee except the last whose `net < dust(p)` is removed and its
   amount added to the last payee. If any was removed, go back to step 1
   with the new list.
5. If none was removed and the last payee's `net < dust`, fail with
   "insufficient value" (section 4.3 handles it).

### 6.4 Node values and outputs

The tree value V is the sum of the tree payees' amounts before merging
(`PayoutTree::build`, `lib/accounting/payout/payout_tree.rs:255`). For each
fee rate R in [1000, 2000, 3000], build every node from the last to the root
(`build_variant`, `lib/accounting/payout/payout_tree.rs:467`):

- A payee output pays `net(p)` at rate R, to the payee's script.
- A child-node output pays that child's node value, to the child's P2SH32
  script.
- A non-root node's value is Σ its outputs + ceil(R × its size / 1000).
- The root's value is V. Its fee is V − Σ its outputs, which MUST be at
  least ceil(R × root size / 1000) when the tree has more than one node.

Every rate is a whole number of satoshis per byte, so each `ceil` above
divides exactly and the fees are R / 1000 satoshis for every byte; the
rounding up decides only under a later rule with a rate that is not a
multiple of 1,000 (`fee_for`, `lib/accounting/payout/payout_tree.rs:412`).

Each node's covenant commits to one output hash (`outputs_hash`,
`lib/shares/bch_payout_covenant.rs:294`):

```text
acc = empty
for each output in order:
    acc = SHA256(acc || value as 8-byte LE || scriptnum(len(script)) || script)
```

`scriptnum` is the minimal Script number encoding, one byte for every
payout script. The root's covenant accepts three hashes, the root outputs
at rates 1,000, 2,000 and 3,000 in that order; every other node accepts one.

### 6.5 Node covenant and root output

The redeem script (`redeem_script`, `lib/shares/bch_payout_covenant.rs:195`),
with V the node value, k the output count, Z = 8k the filler length and H
the allowed hashes:

```text
OP_0 <Z> OP_NUM2BIN OP_EQUALVERIFY
OP_TXVERSION OP_2 OP_NUMEQUALVERIFY
OP_TXLOCKTIME OP_0 OP_NUMEQUALVERIFY
OP_TXINPUTCOUNT OP_1 OP_NUMEQUALVERIFY
OP_0 OP_INPUTSEQUENCENUMBER <05 ffffffff00> OP_NUMEQUALVERIFY
OP_0 OP_UTXOVALUE OP_8 OP_NUM2BIN <V as 8-byte LE> OP_EQUALVERIFY
OP_TXOUTPUTCOUNT <k> OP_NUMEQUALVERIFY
OP_0 OP_0 OP_BEGIN
  OP_DUP OP_OUTPUTTOKENCATEGORY OP_0 OP_EQUALVERIFY
  OP_DUP OP_OUTPUTVALUE OP_8 OP_NUM2BIN
  OP_OVER OP_OUTPUTBYTECODE OP_SIZE OP_SWAP OP_CAT
  OP_CAT
  OP_ROT OP_SWAP OP_CAT OP_SHA256
  OP_SWAP OP_1ADD
  OP_DUP <k> OP_NUMEQUAL
OP_UNTIL OP_DROP
one hash:    <H> OP_EQUAL
root (3):    OP_DUP <H1> OP_EQUAL OP_OVER <H2> OP_EQUAL OP_BOOLOR OP_SWAP <H3> OP_EQUAL OP_BOOLOR
```

Numbers `<Z>` and `<k>` are pushed as `OP_0`, `OP_1`..`OP_16`, or a
minimal Script number push (`push_number`,
`lib/shares/bch_payout_covenant.rs:315`). Data is pushed minimally
(`push_data`, `lib/shares/bch_payout_covenant.rs:328`). Opcode bytes are
listed at `lib/shares/bch_payout_covenant.rs:92-123`.

The node output script is P2SH32: `aa 20 <HASH256(redeem script)> 87`
(`script_hash`, `lib/shares/bch_payout_covenant.rs:257`; `p2sh32_script`,
`lib/shares/bch_htlc.rs:260`). The coinbase's tree output is the root's:
value V, 44 bytes in all (`root_output`,
`lib/accounting/payout/payout_tree.rs:298`;
`the_root_output_is_p2sh32_and_holds_the_tree_value`,
`lib/accounting/payout/payout_tree/tests.rs:404`).

A node is spent by a version-2 transaction with one input (sequence
`0xffffffff`, unlocking bytecode `<Z zero bytes> <redeem script>`, both
pushed minimally), the node's outputs, and lock time 0 (`node_transaction`,
`lib/accounting/payout/payout_tree.rs:359`).

## 7. The share commitment

The commitment output carries the single SHA256 of the bytes below, in
order (`ShareCommitment::hash`, `lib/shares/share_commitment.rs:518`;
`commitment_digest`, `lib/shares/share_commitment.rs:334`). All integers
are little-endian; "CompactSize vector" means a CompactSize count then the
items. Field meanings are in [03-share-format.md](03-share-format.md).

| # | Field | Encoding | Citation |
|---|---|---|---|
| 1 | `prev_share_blockhash` | 32 bytes | `build_commitment_prefix`, `lib/shares/share_commitment.rs:276` |
| 2 | `uncles` | CompactSize vector of 32-byte hashes | same |
| 3 | `bits` (share target) | u32 | same |
| 4 | `time` | u32 | `lib/shares/share_commitment.rs:345` |
| 5 | `donation_address` | optional address string, see below | `build_commitment_suffix`, `lib/shares/share_commitment.rs:302` |
| 6 | `donation` | u16, 0 when absent | same |
| 7 | `fee_address` | optional address string | same |
| 8 | `fee` | u16, 0 when absent | same |
| 9 | `share_witness_root` | 32 bytes | same |
| 10 | share version | `22`, version u32, desired version u32 | `append_share_version`, `lib/shares/share_commitment.rs:166`; `lib/shares/share_version.rs:141` |
| 11 | band | `24`, `wanted_bits` u32, `band_cap` u32, `asert_bits` u32 | `append_band`, `lib/shares/share_commitment.rs:179` |
| 12 | payout level | `25`, one u8: the level, and from share version 3 on the coinbase limit above it, the header's byte ([03](03-share-format.md) section 2.3) | `append_payout_level`, `lib/shares/share_commitment.rs:203` |
| 13 | weak shares | `26`, `weak_ratio` u32, `weak_count` u16, `weak_asking` u16, `weak_root` 32 bytes | `append_weak_shares`, `lib/shares/share_commitment.rs:220` |
| 14 | declared coinbase, only if present | `21`, then the `BchCoinbase` encoding (section 3.2) | `lib/shares/share_commitment.rs:534-537` |
| 15 | pool-built token root, only if present | `23`, then root (32), `h` (u8), salt (u32) | `append_pool_merge_mining`, `lib/shares/share_commitment.rs:148` |
| 16 | `miner_bitcoin_address` | network class u8 (0 main, 1 test, 2 regtest), then the script as a CompactSize byte vector | `encode_address`, `lib/shares/share_block/mod.rs:221` |
| 17 | `miner_address` (share owner) | `20 14` then the 20-byte key hash | `consensus_encode`, `p2poolv2_wallet/src/share_owner.rs:70` |

Fields 10 to 13 are present when the share owner is a Bitcoin Cash P2PKH
owner, which is every Bitcoin Cash share (`lib/shares/share_commitment.rs:514-532`).

Optional addresses (fields 5 and 7) are encoded by
`encode_optional_address` (`lib/shares/share_commitment.rs:622`): one byte
`00` for absent, or `01` followed by the address TEXT as a CompactSize
length and its UTF-8 bytes. The text is the address's display form
(`PayoutAddress` `Display`, `p2poolv2_wallet/src/payout_address.rs:278`):

- P2PKH and P2SH20: legacy base58check, with the mainnet version bytes for
  network class 0 and the testnet version bytes for classes 1 and 2
  (`1...`/`3...` on mainnet, `m...`/`n...`/`2...` otherwise);
- P2SH32: CashAddr with prefix `bitcoincash`, `bchtest` or `bchreg`
  (`payout_prefix`, `p2poolv2_wallet/src/payout_address.rs:83`).

A port MUST reproduce this text exactly. Hashing the CashAddr form of a
P2PKH donation address gives a different commitment.

`share_witness_root` is the Bitcoin-style merkle root over a zero leaf
followed by the txid of each non-coinbase share-chain transaction in block
order (on Bitcoin Cash the wtxid equals the txid). With no share
transactions it is 32 zero bytes (`compute_witness_root`,
`lib/shares/transactions/coinbase.rs:135`). The commitment covers this
root, not the share-chain coinbase, because the share-chain coinbase
carries the block hash, which does not exist until the work is done.

The body check recomputes the root from the share body and requires the
root the coinbase proof carries (`validate_body_matches_header`,
`lib/shares/validation/mod.rs:2094`).
`from_share_block` (`lib/shares/share_commitment.rs:577`) computes the root
from a body. The coinbase rebuild (05 C5) and header-only checks take the
root from the coinbase proof (`from_share_header_and_root`,
`lib/shares/share_commitment.rs:589`), so an uncle's coinbase is checked
without its share transactions (05 C7b).

## 8. Coinbase proof and merkle branch

The share header carries a `CoinbaseProof`
(`lib/shares/coinbase_proof.rs`), encoded as (`lib/shares/coinbase_proof.rs:241`):

| Field | Bytes | Meaning |
|---|---|---|
| `midstate` | 32 | SHA256 state after the coinbase prefix: the eight 32-bit words H0..H7, each big-endian |
| `prefix_length` | 4 (u32 LE) | bytes hashed into the midstate; a positive multiple of 64 |
| `share_witness_root` | 32 | as in section 7 |

The midstate word order follows the SHA256 engine used
(`HashEngine::midstate` in `bitcoin_hashes` 0.14, which writes each state
word big-endian). A port MUST serialize and resume the state the same
way.

Building the proof (`from_coinbase`, `lib/shares/coinbase_proof.rs:119`):
`prefix_length = len(serialized coinbase) − 47`; it MUST be positive and a
multiple of 64; `midstate` is the SHA256 state after those bytes.

Verifying (`verify`, `lib/shares/coinbase_proof.rs:150`; `merkle_root`,
`:162`; `coinbase_txid`, `:209`):

1. If the header has a declared coinbase, the owner MUST be a Bitcoin Cash
   P2PKH owner and the declared coinbase MUST pass `validate` (section
   3.2). The pool-built token root MUST pass its format checks
   (`check_pool_merge_mining`).
2. The template merkle branch MUST have at most 32 entries
   (`MAX_COINBASE_MERKLE_BRANCH_LENGTH`, `lib/shares/coinbase_proof.rs:46`).
3. `prefix_length` MUST be a positive multiple of 64. A zero prefix would
   let a 64-byte inner merkle node pose as the coinbase.
4. Compute the commitment hash C from the header and the proof's
   `share_witness_root` (section 7).
5. Resume SHA256 from `midstate` with `prefix_length` bytes already
   processed, feed the 43-byte commitment output
   (`0000000000000000 22 6a20 C`) and the 4-byte lock time (height − 1),
   finalize, and SHA256 the result again. That is the coinbase txid.
6. Fold the branch: `cur = txid; for b in branch: cur = SHA256d(cur || b)`
   (`compute_merkle_root_from_branches`, `lib/stratum/work/gbt.rs:524`).
   Each branch entry is the right-hand sibling.
7. `cur` MUST equal the Bitcoin Cash header's `merkle_root`.

Together with the proof of work on the Bitcoin Cash header, this binds the
share header to the Bitcoin Cash block without the payout outputs.

## 9. Rebuilding and validating a coinbase

A validator MUST rebuild the coinbase from the share header, the PPLNS
window and a few bytes read from the carried coinbase, then compare the
whole transaction (`validate_bitcoin_payout`,
`lib/shares/validation/mod.rs:1817`):

1. Compute the window weights anchored at `prev_share_blockhash`, for the
   paying block given by the share's Bitcoin Cash header (its `bits` and
   `prev_blockhash`) and the share's version ([07-pplns-accounting.md](07-pplns-accounting.md)).
2. `value` = the sum of the carried coinbase's output values.
3. Compute the payees, the direct/tree split and the tree for `value`,
   at the share's coinbase limit (section 11).
4. Compute the commitment hash from the share block (section 7).
5. Rebuild the coinbase (`rebuild_bitcoin_coinbase`,
   `lib/shares/validation/mod.rs:1976`):
   - declared job: scriptSig = `prefix || (carried scriptSig after the
     prefix)`, which MUST be exactly 12 bytes;
   - pool-built job: read pushes 2 to 5 of the carried scriptSig as opaque
     data (aux flags, extranonce of any length, nanosecond timestamp, which
     MUST be 8 bytes, and pool signature) and rebuild with them
     (`parse_bitcoin_coinbase_fields`, `lib/stratum/work/coinbase.rs:603`).
     Items 2 to 5 MUST be data pushes. The first item, the height, is
     skipped by the parse (`lib/stratum/work/coinbase.rs:620`), since
     `push_int` writes heights 1 to 16 as `OP_1`..`OP_16`; it is checked
     by the byte comparison in step 6.
6. The rebuilt coinbase MUST equal the carried one byte for byte. Extra
   scriptSig items, different push encodings, extra outputs or a different
   padding all fail here.
7. The rebuilt coinbase MUST pass the size limit (section 11).
8. `SHA256d` merkle fold of the rebuilt txid with the share's template
   branch MUST equal the Bitcoin Cash header's `merkle_root`.

Window errors are classified by `window_error_verdict`
(`lib/shares/validation/mod.rs:491`): a window this node cannot resolve
yet (missing entries, too-shallow payout-rights history) is not a
consensus failure; a missing Bitcoin Cash header or a read failure is
recoverable; when the window pays no entry (`PaysNoEntry`), coinbase
reconstruction pays the paying share alone (`paying_share_alone_weights`).
See [05-validation.md](05-validation.md) and [07-pplns-accounting.md](07-pplns-accounting.md).

Payout-related header checks that run before the rebuild
(`validate_payout_cuts`, `lib/shares/validation/mod.rs:1736`;
`validate_payout_scripts`, `:1762`):

- `donation` and `fee` MUST each be at most 1,000 basis points
  (`MAX_BITCOIN_CASH_CUT`, `p2poolv2_config/src/lib.rs:97`); there is no
  combined cap.
- The donation address may be any address the next rule allows; only its
  rate is checked (`donation-any-address`, 2026-12-17). Before that rule
  tag segment it had to be one built-in P2PKH.
- The payout, donation and fee addresses, when present, MUST be P2PKH,
  P2SH20 or P2SH32 (`is_bch_payout_script`,
  `lib/shares/bch_script.rs:472`).

## 10. Relay without payouts

A Bitcoin Cash share whose coinbase outputs are large is relayed without
them (`relay_message`,
`lib/node/p2p_message_handlers/senders/share_block.rs:223`):

- Trigger: the share carries a band (every Bitcoin Cash share) and the sum
  of its coinbase outputs' serialized sizes, not counting the output-count
  CompactSize, is at least `RELAY_WITHOUT_PAYOUTS_MIN_BYTES` = 50,000
  (`lib/node/p2p_message_handlers/senders/share_block.rs:67`;
  `coinbase_output_bytes`, `:250`).
- What is omitted: every coinbase output, including the CTMM record, the
  tree output, the padding and the commitment. The message is
  `ShareWithoutPayouts` (`lib/node/messages.rs:730`): a `ShareWithWeakHashes`
  (the share with its weak shares listed by hash, `lib/node/messages.rs:581`)
  whose Bitcoin Cash coinbase has an empty output list, then the coinbase
  value as a u64, the saturating sum of the omitted outputs
  (`lib/node/messages.rs:740-746`). A decoder MUST reject a header
  without a band or a coinbase that still has outputs
  (`lib/node/messages.rs:770`). The wire format is in
  [08-sync-and-relay.md](08-sync-and-relay.md).
- Rebuilding: the receiver rebuilds the coinbase from its own window for
  the carried value, exactly as in section 9 steps 1 to 5, but with the
  commitment taken from the header and the proof's `share_witness_root`
  (`rebuild_coinbase_without_payouts`, `lib/shares/validation/mod.rs:2233`;
  `rebuild_coinbase_paying_window`,
  `lib/shares/validation/weak_shares.rs:705`). The rebuilt coinbase MUST
  pass the size limit, and its txid MUST equal the txid the header's
  coinbase proof gives (section 8, steps 4 and 5).
- On failure the receiver fetches the share whole instead and does not
  disconnect the peer
  (`handle_share_without_payouts`,
  `lib/node/p2p_message_handlers/receivers/share_without_payouts.rs:200`).
  Sync always sends shares whole.

Weak shares never carry outputs; their coinbase is rebuilt the same way
from the carried scriptSig and value, and checked against the weak header's
merkle root (`validate_weak_share_coinbase`,
`lib/shares/validation/weak_shares.rs:664`).

## 11. Size limits

| Limit | Value | Applies to | Citation |
|---|---|---|---|
| coinbase, no-token share | 1,000,000 bytes | `total_size` of the coinbase | `BCH_MAX_TX_SIZE`, `lib/accounting/payout/coinbase_budget.rs:64` |
| coinbase, token share | 3,072 bytes | same | `BCH_TOKEN_SHARE_COINBASE_LIMIT`, `lib/accounting/payout/coinbase_budget.rs:74` |
| coinbase, share with a `coinbase_limit` | 500 to 96,000 bytes, when lower than the limit above for its kind of share | same | `PayoutSplit::within`, `lib/accounting/payout/coinbase_budget.rs`; `CoinbaseLimit::bytes`, `lib/shares/coinbase_limit.rs` |
| token share output count | fewer than 253 | outputs | `MAX_TOKEN_SHARE_COINBASE_OUTPUTS`, `lib/accounting/payout/coinbase_budget.rs:97` |
| bytes beside payouts | 367 | budget in section 4.2 | `BCH_COINBASE_BYTES_BESIDE_PAYOUTS`, `lib/accounting/payout/coinbase_budget.rs:86` |
| scriptSig, pool-built | 100 bytes (Bitcoin Cash consensus) | | `lib/stratum/work/coinbase_tag.rs:66` |
| declared prefix | 88 bytes | | `lib/shares/bch_coinbase.rs:34` |
| coinbase tag | 64 bytes | | `MAX_COINBASE_TAG_BYTES`, `p2poolv2_coinbase_tag/src/lib.rs:59` |
| template merkle branch | 32 entries | | `MAX_COINBASE_MERKLE_BRANCH_LENGTH`, `lib/shares/coinbase_proof.rs:46` |
| share transactions | 204,800 bytes | the share's own transactions, share coinbase at index 0 included; the Bitcoin Cash coinbase is counted separately | `BLOCK_TXS_SIZE_LIMIT`, `lib/shares/validation/mod.rs:242` |
| share body | 1,204,800 bytes | | `BCH_SHARE_BODY_SIZE_LIMIT`, `lib/shares/validation/mod.rs:249` |

A share is a token share when its merge-mining commitment is not empty
(`split_for_share`, `lib/accounting/payout/coinbase_budget.rs:183`;
`bch_split_for_commitment`, `:175`). The coinbase limit check is
`check_bch_coinbase_limit` (`lib/stratum/work/coinbase.rs:109`); the body
check is `validate_block_size` (`lib/shares/validation/mod.rs:2189`, rule
tag `body-1000000-204800` at `:255`). The 367-byte reserve means only a
scriptSig over 100 bytes can push a correctly split coinbase over its
limit.

## 12. Worked layout

This example is checked: the bytes below are the `bch_worked_layout_coinbase`
vector of [coinbase.json](../vectors/coinbase.json), which
`test_bch_worked_layout_coinbase_matches_the_porting_vector`
(`lib/stratum/work/coinbase.rs:1807`) builds with `build_coinbase` exactly
as the job producer calls it, and rebuilds from the fields the validator
reads back. It is a pool-built job at height 506 with no template flags,
tag `P2Poolv2` (the tag the scriptSig test uses,
`lib/stratum/work/coinbase.rs:894-906`), extranonce1 `f0e1d2c3`,
extranonce2 `0011223344556677`, nanoseconds 1,700,000,000,123,456,789, the
exact empty CTMM record, one P2PKH payee (the key hash of `PUBKEY_2G`,
312,500,000 satoshis) and the commitment hash of the `bch_share_commitment`
vector (section 13):

```text
02000000                                   version 2
01                                         1 input
0000000000000000000000000000000000000000000000000000000000000000 ffffffff
24                                         scriptSig, 36 bytes:
  02 fa01                                    height 506
  01 00                                      aux flags (none from template)
  0c f0e1d2c3 0011223344556677               extranonce1, extranonce2
  08 15cd853dfe9c9717                        nanoseconds, u64 LE
  08 5032506f6f6c7632                        "P2Poolv2"
feffffff                                   sequence
04                                         4 outputs
0000000000000000 2c 6a2a 43544d4d 02 <32 zero bytes> 00 00000000     CTMM, empty (53)
205fa01200000000 19 76a914 06afd46bcdfd22ef94ac122aa11f241244a37ecc 88ac   payee (34)
0000000000000000 0d 6a0b 0000000000000000000000                     padding n = 11 (22)
0000000000000000 22 6a20 93e397a28aa185f73685805446272506be1a3cc399071f6c7579ce8081e802b5   commitment (43)
f9010000                                   lock time 505
```

With n = 0 the coinbase is 228 bytes, so L = 228 − 47 = 181 and
n = (64 − 181 mod 64) mod 64 = 11. The final coinbase is 239 bytes and its
prefix is 192 bytes, three SHA256 blocks. The scriptSig offsets match the
test: height at [0..3], flags at [3..5], `0c` at [5], extranonce at
[6..18], `08` at [18], tag length at [27], tag at [28..36]. Its txid is
`c95a75f4f1da2dc2121fc997113971342c07662905199d779fbf23d7d3f90a3a` (RPC
display order).

The coinbase proof of this coinbase (section 8, the
`bch_worked_layout_coinbase_proof` vector, checked by
`bch_coinbase_proof_of_the_worked_layout_matches_the_porting_vector`,
`lib/shares/coinbase_proof.rs:579`) has `prefix_length` 192 and midstate
`1c814dc2ab33f1171c5640b7cdfce7cd4e2ed2e41e5d11b5c1b7fb0dd068d9d2`
(H0..H7, each word big-endian). Resuming SHA256 from it with the 43-byte
commitment output and `f9010000` gives the txid above.

## 13. Test vectors

Machine-readable vectors are in [coinbase.json](../vectors/coinbase.json).
Each entry is checked by name by a unit test, so the file cannot drift from
the code. The first three entries chain: the coinbase ends with the commitment
hash, and the proof is taken from the coinbase.

| Vector | Input | Expected | Pinning test |
|---|---|---|---|
| `bch_share_commitment` | a Bitcoin Cash P2PKH owner with one uncle, a P2PKH donation (100), a P2SH32 fee (50), a band, payout level 3 and two carried weak shares | the 334-byte preimage and its SHA256 `93e397a2...81e802b5` | `bch_share_commitment_preimage_and_hash_match_the_porting_vector`, `lib/shares/share_commitment.rs:1364` |
| `bch_worked_layout_coinbase` | section 12 | the 239-byte coinbase, scriptSig, CTMM output, padding 11, prefix 192, txid | `test_bch_worked_layout_coinbase_matches_the_porting_vector`, `lib/stratum/work/coinbase.rs:1807` |
| `bch_worked_layout_coinbase_proof` | that coinbase, share witness root 0, a made-up 2-entry branch | midstate, the 72-byte proof encoding, the txid the proof resumes to, merkle root `3841ac70...c8f881e6` | `bch_coinbase_proof_of_the_worked_layout_matches_the_porting_vector`, `lib/shares/coinbase_proof.rs:579` |
| `bch_coinbase_limits` | every code of the header's coinbase limit; level bytes of share versions 1, 2 and 3; payee counts | the limit in bytes, the header byte, the bytes a decoder must refuse, and how many payees are paid directly | `coinbase_limit_vector_*`, `lib/shares/coinbase_limit/tests.rs` |

The commitment preimage of `bch_share_commitment`, by field of the table
in section 7 (fields 14 and 15 are absent):

```text
 1 prev_share_blockhash  b45b2011045fb45f67004877681f2b2dc0d4766fd08075f1354a708600000000
 2 uncles                01 5c4b3a291807f6e5d4c3b2a1908f7e6d5c4b3a291807f6e5d4c3b2a100000000
 3 bits                  eb251c1c
 4 time                  00f15365
 5 donation_address      01 22 "1HG3KDvUYZRGDFJTjUJPBToxiNjGm3BvyX"
 6 donation              6400
 7 fee_address           01 49 "bitcoincash:pvenxvenxvenxvenxvenxvenxvenxvenxvenxvenxvenxvenxvenxqjtayq6y"
 8 fee                   3200
 9 share_witness_root    <32 zero bytes>
10 share version         22 01000000 01000000
11 band                  24 eb251c1c 00080000 d74b381c
12 payout level          25 03
13 weak shares           26 00800000 0200 0100 <32 bytes of 55>
16 miner_bitcoin_address 00 19 76a914751e76e8199196d454941c45d1b3a323f1433bd688ac
17 miner_address         20 14 751e76e8199196d454941c45d1b3a323f1433bd6
```

The donation address is the P2PKH text of the example key
`b25a2f0a68073fad864f684bf26e350b4526354b` (`EXAMPLE_DONATION_PUBKEY_HASH`
in the tests); the fee address is a P2SH32 address,
so its text is CashAddr.

From the other unit tests:

| Test | Input | Expected | Citation |
|---|---|---|---|
| padding | L = 0, 1, 63, 64, 65 | n = 0, 63, 1, 0, 63 | `test_padding_to_block_boundary`, `lib/stratum/work/coinbase.rs:1485` |
| scriptSig layout | height 506, flags `[0x00]`, tag `P2Poolv2` | 36 bytes; `02 fa01 01 00 0c ... 08 ... 08 P2Poolv2` | `lib/stratum/work/coinbase.rs:894-906` |
| budgets | | 367; 3,072 − 367 = 2,705; 1,000,000 − 367 = 999,633 | `the_payout_budgets_follow_from_the_limits`, `lib/accounting/payout/coinbase_budget/tests.rs:88` |
| rule tag | | `payout-hybrid-t3072-f500-r1to3-z8-cov1` | `lib/accounting/payout/coinbase_budget/tests.rs:98` |
| straddle | sizes [2705, 100], limit 3,072 | 1 direct | `lib/accounting/payout/coinbase_budget/tests.rs:350` |
| straddle | sizes [2706, 100], limit 3,072 | 0 direct | `lib/accounting/payout/coinbase_budget/tests.rs:359` |
| straddle | sizes [2680, 34, 20, 40], limit 3,072 | 1 direct | `lib/accounting/payout/coinbase_budget/tests.rs:369` |
| token share | 79 P2PKH payees | 79 direct, no tree | `lib/accounting/payout/coinbase_budget/tests.rs:214` |
| token share | 80 P2PKH payees (2,720 bytes ≤ 2,749) | 80 direct, no tree | `lib/accounting/payout/coinbase_budget/tests.rs:224` |
| token share | 81 P2PKH payees | 79 direct, 2 in the tree | `lib/accounting/payout/coinbase_budget/tests.rs:234` |
| token share | 73 P2PKH + 13 P2SH20 | 79 direct (2,674 bytes), 7 in the tree | `lib/accounting/payout/coinbase_budget/tests.rs:381` |
| no-token share | 29,400 / 29,402 P2PKH payees | all direct | `lib/accounting/payout/coinbase_budget/tests.rs:309`, `:318` |
| below-dust direct | weights {1,000, 1,000,000}, value 100,000 | outputs 99 and 99,901 | `lib/accounting/payout/coinbase_budget/tests.rs:441` |
| tree shape | 1, 500, 501 payees | 1, 1, 3 nodes; 501 gives outputs 2, 500, 1 | `lib/accounting/payout/payout_tree/tests.rs:101-119` |
| tree root output | | P2SH32, 35-byte script, 44-byte output | `lib/accounting/payout/payout_tree/tests.rs:404` |
| dust merge | 8 payees after merging | last payee holds 1,000,000 + 300 + 600 | `lib/accounting/payout/payout_tree/tests.rs:225` |

## Open questions

### Settled

- A zero-value coinbase. If the coinbase value is 0, or every payee is
  drawn to 0 and no cut recipient is left, there are no direct payout
  outputs, `build_coinbase` fails (`lib/stratum/work/coinbase.rs:372`), and
  the share is invalid. A port MUST do the same. It cannot happen on
  mainnet, chipnet or scalenet before the block subsidy ends (about 2140);
  on regtest, whose subsidy halves every 150 blocks, it can after about
  4,950 blocks when the template has no fees.
- The donation and fee addresses are committed as address text, the miner
  payout address as a network class and a script. A port MUST commit them
  exactly so; moving to the script form would change the commitment and is
  a share-chain rule change.
- The aux flags push of a pool-built job is not limited by a share-chain
  rule; a scriptSig over 100 bytes makes a block Bitcoin Cash rejects. A
  port MUST NOT build such a job and MUST NOT add a share-chain rule for it,
  which would refuse shares reference nodes accept.

### Still open

- The vectors in [coinbase.json](../vectors/coinbase.json), checked by
  `test_bch_worked_layout_coinbase_matches_the_porting_vector`,
  `bch_share_commitment_preimage_and_hash_match_the_porting_vector` and
  `bch_coinbase_proof_of_the_worked_layout_matches_the_porting_vector`
  (section 13), cover one payee and no payout tree. No vector yet pins a
  coinbase with a tree output, a declared (Job Declaration) coinbase or a
  non-empty CTMM record.
