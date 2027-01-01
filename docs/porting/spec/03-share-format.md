# 03 Share format

> Native peer only: section 03 of 09.
> Previous: [02 Wire messages](02-wire-messages.md).
> Next: [04 Difficulty](04-difficulty.md).
> Running a node beside your pool? You do not need this page:
> [Find your page](../README.md#find-your-page).

Scope: the byte layout of a Bitcoin Cash share header, share block and weak
share; how the share hash is computed; the Bitcoin Cash header a share
embeds and how its proof of work is read; payout address, share owner,
payout level and payout cut encodings; uncle limits; and the genesis share.
It does not cover how the target values are computed (section
[04](04-difficulty.md)), the order in which rules are checked
([05](05-validation.md)), the coinbase, share commitment and coinbase proof
([06](06-coinbase-and-commitments.md)), or the relay forms of a share and
the header batch that leaves out a field ([02](02-wire-messages.md),
[08](08-sync-and-relay.md)).

Source of truth: commit `b526d31d` (branch `alpha`). All paths are relative
to the repository root; `lib/` stands for `p2poolv2_lib/src/`.

## 1. Encoding primitives

Every structure in this section is a plain concatenation of the fields
below, in the order given, with no padding and no length prefix of its own
unless a table says so. This is Bitcoin consensus encoding as rust-bitcoin
0.32.102 writes it (the version in `Cargo.lock`).

| Notation | Encoding |
|---|---|
| `u8` | 1 byte |
| `u16` | 2 bytes, little-endian |
| `u32` | 4 bytes, little-endian |
| `i32` | 4 bytes, little-endian, two's complement |
| `u64` | 8 bytes, little-endian |
| `bool` | 1 byte. A writer MUST write `0x00` (false) or `0x01` (true). The reference reader takes any non-zero byte as true (rust-bitcoin `read_bool`, `src/consensus/encode.rs:310`) |
| `CompactSize` | Bitcoin's variable-length integer. A non-minimal encoding is a decode error |
| `hash32` | 32 bytes in internal byte order (as hashed, not reversed) |
| `compact` | A `u32` holding a target in Bitcoin's nBits form (section [04](04-difficulty.md#1-targets-compact-form-and-work)) |
| `bytes` | `CompactSize` length, then that many bytes |
| `tx` | A transaction in Bitcoin serialization: version `i32`, inputs, outputs, locktime `u32`. rust-bitcoin writes the BIP144 extended form (marker `0x00`, flag `0x01`, witnesses) only when an input carries a witness or the transaction has no inputs. Every transaction in a valid Bitcoin Cash share carries no witness, so it is in the legacy form |

A hash written in "display order" is the 32 bytes reversed, as block
explorers and the reference node's logs show them.

The share hash is computed over the reference node's own re-encoding of a
decoded header (section 4), not over the bytes received. Two fields decode
leniently and re-encode canonically: `bool` (any non-zero byte) and the
payout address network class (section 2.1). A peer MUST write both
canonically, or reference nodes compute a different hash for its header than
it does.

## 2. Addresses, owner, level and cuts

### 2.1 Payout address

A payout address is the locking script a coinbase output pays, with a
network class (`PayoutAddress`, `p2poolv2_wallet/src/payout_address.rs:44`;
`encode_address`, `lib/shares/share_block/mod.rs:221`).

| Size | Type | Field |
|---|---|---|
| 1 | `u8` | Network class: `0` main, `1` test, `2` regtest (`ADDRESS_NETWORK_MAIN`, `ADDRESS_NETWORK_TEST`, `ADDRESS_NETWORK_REGTEST`, `lib/shares/share_block/mod.rs:213`) |
| var | `bytes` | Locking script |

An optional payout address (donation, fee) is a `bool` present flag followed
by a payout address when the flag is true (`encode_optional_address`,
`lib/shares/share_block/mod.rs:250`).

Decoding (`decode_address`, `lib/shares/share_block/mod.rs:236`) refuses a
class other than 0, 1 or 2, and a script that is neither P2SH32
(`OP_HASH256 <32 bytes> OP_EQUAL`, 35 bytes) nor a script rust-bitcoin's
`Address::from_script` accepts (P2PKH, P2SH, witness programs)
(`PayoutAddress::from_script`, `p2poolv2_wallet/src/payout_address.rs:136`).
On Bitcoin Cash every named payout, donation and fee address MUST further be
P2PKH, P2SH20 or P2SH32 (`validate_payout_scripts`,
`lib/shares/validation/mod.rs:1832`; `is_bch_payout_script`,
`lib/shares/bch_script.rs:484`).

The class is re-derived on decode, so only one class per script is
canonical. A writer MUST use:

| Script | Mainnet | Chipnet, scalenet, testnet | Regtest |
|---|---|---|---|
| P2PKH, P2SH20 | `0` | `1` | `1` |
| P2SH32 | `0` | `1` | `2` |

P2PKH and P2SH have Base58 forms that cannot tell testnet from regtest, so the
reference reads both as class `1` (`address_class`,
`p2poolv2_wallet/src/payout_address.rs:71`). A header written with class `2`
and a P2PKH script decodes, but hashes as if it carried class `1`. P2SH32 keeps
the class it was built with (`network_class`,
`p2poolv2_wallet/src/payout_address.rs:61`). The class is part of the share
hash and the share commitment, not of the script any output pays.

### 2.2 Share owner

The share owner is the key that owns the share's share-coinbase output
(`ShareOwner::CashP2pkh`, `p2poolv2_wallet/src/share_owner.rs:41`;
`consensus_encode`, same file line 70).

| Size | Type | Value |
|---|---|---|
| 1 | `u8` | `0x20` (`CASH_P2PKH_TAG`, `p2poolv2_wallet/src/share_owner.rs:30`) |
| 1 | `u8` | `0x14`, the hash length, 20 (`CASH_P2PKH_HASH_LENGTH`, line 33). Any other value is a decode error |
| 20 | bytes | HASH160 of the owner's public key |

`0x20` lies outside witness versions 0 to 16, which a Bitcoin share owner
(taproot witness program: version, length, program) starts with. A Bitcoin
Cash share MUST carry a `CashP2pkh` owner (`validate_miner_address`,
`lib/shares/validation/mod.rs:1782`). The text form is CashAddr under the
prefixes `p2pool`, `tp2pool`, `sp2pool` and `rp2pool`
([address-format.md](../../architecture/address-format.md#bitcoin-cash));
the prefix is not encoded.

### 2.3 Payout level and coinbase limit

One `u8` holds both. In a share of version 1 or 2 it is the payout level
alone. From share version 3 on (`BCH_SHARE_VERSION_3`,
`lib/shares/share_version.rs`) the level is its low three bits and the code of
the coinbase limit its five high bits:
`byte = payout_level | coinbase_limit << 3` (`payout_level_byte` and
`read_payout_level_byte`, `lib/shares/coinbase_limit.rs`).

`payout_level` is `k`, from `MIN_PAYOUT_LEVEL = 1` to
`MAX_PAYOUT_LEVEL = 7` (`p2poolv2_config/src/lib.rs:111` and `:104`). A header
outside that range does not decode, nor does one of version 1 or 2 whose byte
is above 7 (`checked_payout_level`,
`lib/shares/share_block/mod.rs:644`). Level `k` stands for
`546 * 2^k` satoshis (`level_amount`,
`lib/accounting/payout/payout_levels.rs:65`); how it is paid is in
[07](07-pplns-accounting.md). The genesis share carries level 1
(`GENESIS_PAYOUT_LEVEL`, `lib/accounting/payout/payout_levels.rs:57`).

`coinbase_limit` is a code from 0 to 31. Code 0 sets no limit. Code `c` above
0 limits the share's coinbase to
`(4 + (c - 1) mod 4) * 125 * 2^floor((c - 1) / 4)` bytes
(`CoinbaseLimit::bytes`):

| Codes | Bytes |
|---|---|
| 1 to 4 | 500, 625, 750, 875 |
| 5 to 8 | 1,000, 1,250, 1,500, 1,750 |
| 9 to 12 | 2,000, 2,500, 3,000, 3,500 |
| 13 to 16 | 4,000, 5,000, 6,000, 7,000 |
| 17 to 20 | 8,000, 10,000, 12,000, 14,000 |
| 21 to 24 | 16,000, 20,000, 24,000, 28,000 |
| 25 to 28 | 32,000, 40,000, 48,000, 56,000 |
| 29 to 31 | 64,000, 80,000, 96,000 |

Every code is valid in any share of version 3 or newer. What it does to the
coinbase is in [06](06-coinbase-and-commitments.md) sections 4.2 and 11.

### 2.4 Payout cuts

`donation` and `fee` are each a `u16` in basis points. The encoding writes an
absent cut as `0`, and a decoded `0` reads as absent
(`lib/shares/share_block/mod.rs:455` and `:568`). A Bitcoin Cash share MUST
satisfy (`validate_payout_cuts`, `lib/shares/validation/mod.rs:1806`):

- each of `donation` and `fee` at most `MAX_BASIS_POINTS = 10000`
  (`p2poolv2_config/src/lib.rs:38`) and at most
  `MAX_BITCOIN_CASH_CUT = 1000` (`p2poolv2_config/src/lib.rs:97`), each on
  its own.

The donation address may be any payout script the share's payout rules
allow ([05](05-validation.md) A6); only its rate is checked. Each node sets
it in its own `donation_address`, as on upstream P2Poolv2. Before the
`donation-any-address` rule tag segment (2026-12-17) a donation above 0 had
to pay the P2PKH of one built-in key,
`b25a2f0a68073fad864f684bf26e350b4526354b`; the vectors still use that key
as their example donation address.

How the cuts are applied to a coinbase is in [07](07-pplns-accounting.md).

## 3. Share header

### 3.1 Layout

The canonical header encoding, in serialization order
(`ShareHeader::consensus_encode_with` with the merkle root included,
`lib/shares/share_block/mod.rs:418`; decoder at line 470; struct at
line 84).

| # | Size | Type | Field | Notes |
|---|---|---|---|---|
| 1 | 32 | `hash32` | `prev_share_blockhash` | Parent share hash. All zeros only in the genesis share (`is_terminal_blockhash`, line 66) |
| 2 | var | `CompactSize` + `hash32` each | `uncles` | Count at most 3 (`MAX_UNCLES`); a larger count is a decode error before any hash is read (line 477) |
| 3 | var | payout address | `miner_bitcoin_address` | Section 2.1. Where the miner's coinbase share is paid |
| 4 | 0 or 1 | `u8` | header form tag | Absent on a plain header. `0x21` (`DECLARED_BCH_HEADER_TAG`, line 55): a declared coinbase follows field 31. `0x23` (`POOL_TOKEN_ROOT_BCH_HEADER_TAG`, line 61): a token root follows field 31. A writer emits `0x21` when it has a declared coinbase, else `0x23` when it has a token root (line 427) |
| 5 | 22 | share owner | `miner_address` | Section 2.2, starting with `0x20`. After a `0x21` or `0x23` tag the owner MUST be a cash owner (line 492) |
| 6 | 4 | `u32` | `share_version.version` | Rule version the share follows. A chain starts at 1 (`BCH_SHARE_VERSION`, `lib/shares/share_version.rs:48`); a vote can move it to 2 (`BCH_SHARE_VERSION_2`), from there to 3 (`BCH_SHARE_VERSION_3`) and then to 4 (`BCH_SHARE_VERSION_4`; [05](05-validation.md) section 7.2, V7) |
| 7 | 4 | `u32` | `share_version.desired_version` | Newest version the share's node implements, its vote. 4 today (`MAX_SUPPORTED_SHARE_VERSION`) |
| 8 | 4 | `compact` | `wanted_bits` | Target the share's node wanted; a signal only, but a canonical compact target from share version 2 on (section [04](04-difficulty.md#3-difficulty-band)) |
| 9 | 4 | `u32` | `band_cap` | Band cap `C` in units of 1/1024 |
| 10 | 4 | `compact` | `asert_bits` | The share's minimum target `T_asert` |
| 11 | 1 | `u8` | `payout_level`, `coinbase_limit` | Level 1 to 7 in the low three bits; from share version 3 on the coinbase limit's code, 0 to 31, in the five above (section 2.3) |
| 12 | 4 | `u32` | `weak_ratio` | Weak ratio `R` in units of 1/1024 |
| 13 | 2 | `u16` | `weak_count` | Weak shares the body carries. Decode error above `WEAK_CAP = 640` or when `weak_count_allowed` fails (lines 524 and 533) |
| 14 | 2 | `u16` | `weak_asking` | Carried weak shares that ask. Decode error above `weak_count` (line 528) |
| 15 | 32 | `hash32` | `weak_root` | Section 7.3. All zeros when `weak_count` is 0 |
| 16 | 4 | `i32` | `bitcoin_header.version` | Fields 16 to 21 are the 80-byte Bitcoin Cash block header, in its own order (section 5) |
| 17 | 32 | `hash32` | `bitcoin_header.prev_blockhash` | |
| 18 | 32 | `hash32` | `bitcoin_header.merkle_root` | Left out in a header batch, where the receiver derives it ([02](02-wire-messages.md)) |
| 19 | 4 | `u32` | `bitcoin_header.time` | |
| 20 | 4 | `compact` | `bitcoin_header.bits` | nBits of the Bitcoin Cash block |
| 21 | 4 | `u32` | `bitcoin_header.nonce` | |
| 22 | 4 | `compact` | `bits` | The share's own target `T` |
| 23 | 4 | `u32` | `time` | Share timestamp, Unix seconds, set by the miner |
| 24 | var | optional payout address | `donation_address` | Section 2.1 |
| 25 | 2 | `u16` | `donation` | Section 2.4 |
| 26 | var | optional payout address | `fee_address` | |
| 27 | 2 | `u16` | `fee` | |
| 28 | 8 | `u64` | `bitcoin_height` | Height of the Bitcoin Cash block being mined (from the block template) |
| 29 | 32 | bytes | `coinbase_proof.midstate` | Coinbase proof, 68 bytes in all (`CoinbaseProof`, `lib/shares/coinbase_proof.rs:81`; encoder line 241). Meaning in [06](06-coinbase-and-commitments.md) |
| 30 | 4 | `u32` | `coinbase_proof.prefix_length` | |
| 31 | 32 | `hash32` | `coinbase_proof.share_witness_root` | Share transaction root |
| 32a | var | declared coinbase | `bch_coinbase` | Only after tag `0x21`. `u8` length at most 88, that many scriptSig prefix bytes, then a 37-byte merge-mining commitment (`BchCoinbase`, `lib/shares/bch_coinbase.rs:17`; decoder line 50) |
| 32b | 37 | merge-mining commitment | `pool_merge_mining` | Only after tag `0x23`. MUST NOT be the empty commitment (line 590) |

Fields 6 to 15 are present only when the owner is a cash owner
(`carries_band`, line 287), which every Bitcoin Cash share is. A Bitcoin
share omits them. Unlike the share commitment
([06](06-coinbase-and-commitments.md)), the header has no tag bytes before
fields 8, 11 or 12: the tags `0x24`, `0x25` and `0x26` that
[share-commitments.md](../../sharechain/share-commitments.md) names are in
the commitment preimage only.

A merge-mining commitment is 37 bytes: `root` (32 bytes, as hashed), `h`
(`u8`, at most 16) and `salt` (`u32`) (`MergeMiningCommitment`,
`lib/shares/merge_mining.rs:70`; encoder line 179). The decoder refuses
`h > 16` and a zero root unless `h = 0` and `salt = 0`, the exact empty
commitment (`validate`, line 99). A declared prefix MUST start with the
BIP34 push of `bitcoin_height` (`BchCoinbase::validate`,
`lib/shares/bch_coinbase.rs:26`); that check runs in the coinbase proof
([06](06-coinbase-and-commitments.md)), not at decode.

### 3.2 Decode-time refusals

A reader MUST refuse a header, as a decode error, when (all in
`consensus_decode_with`, `lib/shares/share_block/mod.rs:470`, unless cited):

1. the uncle count is above 3;
2. a payout address has an unknown class or an unrecognised script;
3. the owner tag is neither a cash owner tag `0x20` (after an optional `0x21`
   or `0x23`) nor a witness version, or the cash hash length is not 20;
4. `payout_level` is 0 or above 7;
5. `weak_count > 640`, `weak_asking > weak_count`, or
   `weak_count_allowed(weak_count, weak_asking)` is false (section
   [04](04-difficulty.md#45-how-many-weak-shares-a-share-may-carry));
6. a declared prefix is longer than 88 bytes, or a merge-mining commitment
   fails its format check;
7. a `0x23` header carries the empty commitment.

Every other rule (targets, band, cuts, version, uncles' positions, proof)
is a validation rule ([05](05-validation.md)).

### 3.3 Offsets of a plain header

For a plain header (no form tag) with a P2PKH payout address, no uncles,
no donation and no fee address, every field has a fixed offset and the
header is 313 bytes. This is the layout of every genesis share. Field values
shown are the chipnet genesis share's (section 9).

| Offset | Size | Field | Chipnet genesis bytes (hex) |
|---|---|---|---|
| 0 | 32 | `prev_share_blockhash` | 32 x `00` |
| 32 | 1 | uncle count | `00` |
| 33 | 1 | payout class | `01` |
| 34 | 1 | script length | `19` |
| 35 | 25 | payout script | `76a91436b2f44bc0f1b83fbcf874c3bcb33a76849aadda88ac` |
| 60 | 1 | owner tag | `20` |
| 61 | 1 | owner hash length | `14` |
| 62 | 20 | owner hash | `36b2f44bc0f1b83fbcf874c3bcb33a76849aadda` |
| 82 | 4 | `version` | `01000000` |
| 86 | 4 | `desired_version` | `01000000` |
| 90 | 4 | `wanted_bits` | `d74b381c` |
| 94 | 4 | `band_cap` | `00040000` |
| 98 | 4 | `asert_bits` | `d74b381c` |
| 102 | 1 | `payout_level` | `01` |
| 103 | 4 | `weak_ratio` | `00800000` |
| 107 | 2 | `weak_count` | `0000` |
| 109 | 2 | `weak_asking` | `0000` |
| 111 | 32 | `weak_root` | 32 x `00` |
| 143 | 80 | Bitcoin Cash header | chipnet genesis block header |
| 223 | 4 | `bits` | `d74b381c` |
| 227 | 4 | `time` | `30aae869` |
| 231 | 1 | donation address flag | `00` |
| 232 | 2 | `donation` | `0000` |
| 234 | 1 | fee address flag | `00` |
| 235 | 2 | `fee` | `0000` |
| 237 | 8 | `bitcoin_height` | `0000000000000000` |
| 245 | 32 | `midstate` | 32 x `00` |
| 277 | 4 | `prefix_length` | `00000000` |
| 281 | 32 | `share_witness_root` | 32 x `00` |

Each uncle adds 32 bytes after offset 32. A present donation or fee address
with a P2PKH script adds 27 bytes (class, length, 25-byte script) after its
flag; a P2SH20 script adds 25, a P2SH32 script 37.

## 4. Share hash

The share hash, `block_hash` (`lib/shares/share_block/mod.rs:343`), is:

```text
share_hash = SHA256(SHA256(canonical header encoding))
```

over the full encoding of section 3.1, merkle root included, and nothing
else. It is a double SHA-256, stored and compared in internal byte order,
and shown in display order (reversed). A share's parent link
(`prev_share_blockhash`), its uncles and every share reference on the wire
use it.

- The body (transactions, merkle branch, Bitcoin Cash coinbase, weak
  shares) is not hashed. The header binds it through the coinbase proof and
  the weak root ([06](06-coinbase-and-commitments.md), section 7.3).
- The share hash is not the proof of work. The proof of work is the hash of
  the embedded Bitcoin Cash header (section 5).
- A header batch leaves out field 18 on the wire; the hash is still computed
  over the full encoding, after the receiver derives the merkle root
  ([02](02-wire-messages.md)).
- The reference node hashes its own re-encoding of a decoded header. A port
  SHOULD do the same, so that a non-canonical encoding a peer sends hashes
  as it does on reference nodes.

## 5. Embedded Bitcoin Cash header and proof of work

Fields 16 to 21 are the 80-byte Bitcoin Cash block header the miner hashed,
in Bitcoin's order: version, previous block hash, merkle root, time, nBits,
nonce.

```text
pow_hash = SHA256(SHA256(80-byte Bitcoin Cash header))
```

`pow_hash` read as a 256-bit unsigned integer from its 32 bytes in
little-endian order (internal byte order) meets target `T` when
`pow_hash <= T` (rust-bitcoin `Target::is_met_by`, `src/pow.rs:224`;
`pow_meets`, `lib/sim_overrides.rs:208`).

| Proof | Target it must meet | Where |
|---|---|---|
| Share | `T = bits` decoded (field 22) | [04](04-difficulty.md), [05](05-validation.md) |
| Weak share | Its parent's weak target, while missing its own `bits` | [04](04-difficulty.md#4-weak-target-controller) |
| Bitcoin Cash block candidate | Its own `bitcoin_header.bits` (`meets_bitcoin_difficulty`, `lib/shares/share_block/mod.rs:353`) | Not evidence that BCHN accepted the block |

The merkle root ties the Bitcoin Cash coinbase, and through it the share
commitment, to the proof of work ([06](06-coinbase-and-commitments.md)).
`bitcoin_height` is the height of the block being mined; the coinbase
locktime is `bitcoin_height - 1` (`CoinbaseProof::coinbase_txid`,
`lib/shares/coinbase_proof.rs:209`). A weak share is identified by its
`pow_hash` (`WeakShare::pow_hash`, `lib/shares/weak.rs:362`), and one
`pow_hash` is credited once, as a share or as a weak share.

In a sim build `pow_meets` always passes and `pow_misses` always passes
(`lib/sim_overrides.rs:208`, `:227`). Production checks the real hash.

## 6. Share block

### 6.1 Layout

(`Encodable for ShareBlock`, `lib/shares/share_block/mod.rs:917`; decoder
line 970; struct line 685.)

| # | Size | Type | Field | Notes |
|---|---|---|---|---|
| 1 | var | share header | `header` | Section 3.1, merkle root included |
| 2 | var | `CompactSize` + `tx` each | `transactions` | The share coinbase first, then share transactions |
| 3 | var | `CompactSize` + `hash32` each | `template_merkle_branches` | Coinbase merkle branch to the Bitcoin Cash merkle root. Count at most 32 on Bitcoin Cash (`MAX_COINBASE_MERKLE_BRANCH_LENGTH`, `lib/shares/coinbase_proof.rs:46`; checked at line 985) |
| 4 | var | `tx` | `bitcoin_coinbase` | The Bitcoin Cash coinbase the miner hashed |
| 5 | var | `CompactSize` + weak share each | `weak_shares` | Present on Bitcoin Cash shares. Count at most 640 (`WEAK_CAP`, line 995) |
| 6 | 0, 1 or more | `u8` + pruned weak shares | left-out weak shares | Present only when field 5's count is 0 and the header's `weak_count > 0`: `0x00` the body leaves them out (a share relayed with weak hashes), `0x01` followed by pruned weak shares (section 7.5). Any other byte is a decode error (`WEAK_SHARES_LEFT_OUT`, `WEAK_SHARES_PRUNED`, lines 960 and 965) |

A Bitcoin Cash share whose header commits no weak shares (`weak_count` 0)
ends with field 5, which is then the single byte `0x00` (a CompactSize count
of 0); field 6 is absent.

### 6.2 Share coinbase

`transactions[0]` is fully determined by the header
(`build_sharechain_coinbase_for_witness_root`,
`lib/shares/transactions/coinbase.rs:66`), and a share whose first
transaction differs from it is refused (`validate_body_matches_header`,
`lib/shares/validation/mod.rs:2164`). For a cash owner:

| Field | Value |
|---|---|
| version | `2` (`i32`) |
| input count | `1` |
| prevout | 32 zero bytes, index `0xffffffff` |
| scriptSig | `bytes`: `0x21` then `0x20` and the 32-byte `pow_hash` in internal order (one 32-byte push) |
| sequence | `0xffffffff` |
| output count | `1` |
| value | `100000000` (`u64`; `SHARE_VALUE`, one share unit, line 13) |
| script | `bytes`: the owner's P2PKH, `76a914 <owner hash> 88ac` |
| locktime | `0` |

There is no witness and no witness-commitment output on Bitcoin Cash.

### 6.3 Body limits

These are validation rules ([05](05-validation.md), [09](09-limits-and-anti-spam.md));
they are listed here because they bound the layout:

| Limit | Value | Source |
|---|---|---|
| Transactions, coinbase included | at most 100 | `TXS_COUNT_LIMIT`, `lib/shares/validation/mod.rs:273` |
| A coinbase-shaped transaction | only at index 0 | `validate_coinbase_only_at_index_zero`, line 602 |
| Share transactions' total size | at most 204,800 bytes | `BLOCK_TXS_SIZE_LIMIT`, line 244; `validate_block_size`, line 2259 |
| Bitcoin Cash coinbase size | at most 1,000,000 bytes | `BCH_MAX_TX_SIZE`, `lib/accounting/payout/coinbase_budget.rs:64` |
| Witness data | none, on any share transaction or the Bitcoin Cash coinbase | `validate_body_matches_header`, line 2164 |
| Weak shares' encoded bytes | at most 983,040 (960 KiB) | `WEAK_BYTES`, `lib/shares/weak.rs:112`; `check_weak_shares_size`, `lib/shares/validation/weak_shares.rs:404` |

## 7. Weak share

### 7.1 Layout

A weak share is the header the miner hashed plus the parts of its Bitcoin
Cash coinbase a node cannot rebuild (`WeakShare`, `lib/shares/weak.rs:342`;
encoder line 387, decoder line 403).

| # | Size | Type | Field | Notes |
|---|---|---|---|---|
| 1 | var | share header | `header` | Section 3.1, merkle root included. MUST be a cash-owner header (line 408) |
| 2 | var | `bytes` | `coinbase_script_sig` | At most 100 bytes (`MAX_WEAK_SCRIPT_SIG_BYTES`, line 129) |
| 3 | 8 | `u64` | `coinbase_value` | Total output value of the coinbase, satoshis |
| 4 | var | `CompactSize` + `hash32` each | `merkle_branch` | At most 32 entries |

The payout outputs are not carried; every node rebuilds them from the PPLNS
window anchored at the weak share's parent ([06](06-coinbase-and-commitments.md),
[07](07-pplns-accounting.md)).

### 7.2 Identity and committed hash

| Name | Definition | Source |
|---|---|---|
| `pow_hash` | Hash of the embedded Bitcoin Cash header (section 5). The weak share's identity | `WeakShare::pow_hash`, `lib/shares/weak.rs:362` |
| `committed_hash` | `SHA256(SHA256(whole weak share encoding))` | `WeakShare::committed_hash`, line 372 |

### 7.3 Weak root

(`weak_leaf_root`, `lib/shares/weak.rs:450`; `weak_root`, line 471;
`weak_root_of`, line 480.)

```text
if no weak shares:  weak_root = 32 zero bytes
else:
  leaf_root    = merkle_root(committed_hash of each weak share, in carried order)
  summary_hash = SHA256(SHA256(encoding of the weak summary, section 7.4))
  weak_root    = SHA256(SHA256(leaf_root || summary_hash))
```

`merkle_root` is Bitcoin's transaction merkle tree: a single leaf is its own
root; on each level, pairs are hashed as `SHA256(SHA256(left || right))` and
an odd last node is paired with itself. Because of that pairing, a body
whose weak shares repeat a `pow_hash` is refused before the root is compared
(`check_weak_shares_match_header`, `lib/shares/validation/weak_shares.rs:312`).

### 7.4 Weak summary

The summary is what the PPLNS window and the carried-once rule read
(`WeakSummary`, `lib/shares/weak.rs:619`; encoder line 690).

| Size | Type | Field |
|---|---|---|
| var | `CompactSize` + `hash32` each | `pow_hashes`, one per carried weak share, in carried order |
| var | `CompactSize` + credit group each | `groups`, in the order each group first appears |

A credit group (`WeakCreditGroup`, line 556; encoder line 644):

| Size | Type | Field |
|---|---|---|
| 32 | `hash32` | `parent`, the weak share's `prev_share_blockhash` |
| var | payout address | `payout_address` |
| 22 | share owner | `share_owner` |
| var | optional payout address | `donation_address` |
| 2 | `u16` | `donation` (0 for none) |
| var | optional payout address | `fee_address` |
| 2 | `u16` | `fee` (0 for none) |
| 1 | `u8` | `payout_level`, 1 to 7 |
| 32 | `hash32` | `bch_prev`, the weak share's `bitcoin_header.prev_blockhash` |
| 4 | `u32` | `count` |

Grouping (`WeakSummary::of`, line 626): walk the weak shares in carried
order; a weak share joins the first existing group whose nine fields
(`parent` to `bch_prev`) all equal its header's, adding 1 to `count`;
otherwise it opens a new group with `count = 1` at the end. The decoder
refuses more than 640 `pow_hashes` or more groups than `pow_hashes`
(line 710).

### 7.5 Pruned weak shares

A body whose weak shares a node pruned carries, after the `0x01` byte of
section 6.1 field 6 (`PrunedWeakShares`, `lib/shares/weak.rs:501`; encoder
line 523):

| Size | Type | Field |
|---|---|---|
| 32 | `hash32` | `leaf_root` |
| var | weak summary | `summary` (section 7.4) |

It matches its header when `SHA256(SHA256(leaf_root || SHA256(SHA256(summary))))`
equals `weak_root`, `summary.pow_hashes` has exactly `weak_count` distinct
entries and the group counts add up to `weak_count`
(`check_pruned_weak_shares_match_header`,
`lib/shares/validation/weak_shares.rs:361`).

## 8. Uncles

| Rule | Value | Source |
|---|---|---|
| Uncles a header names | at most 3; checked at decode, on arrival and in full validation | `MAX_UNCLES`, `lib/shares/validation/mod.rs:219`; `lib/shares/share_block/mod.rs:477` |
| Repeats | none in one header | `validate_uncles`, `lib/shares/validation/mod.rs:2513` |
| Height | below the nephew, and at most 3 below it (`nephew_height - uncle_height <= 3`, nephew height = parent height + 1) | `MAX_UNCLES_DEPTH`, `lib/store/dag_store.rs:19`; `validate_uncle_positions`, `lib/shares/validation/mod.rs:1338` |
| Ancestry | not one of the nephew's 3 nearest ancestors | same |
| One nephew (`uncle-once`) | not already named by one of those 3 ancestors | same; `BCH_UNCLE_ONCE_RULE_TAG`, line 226 |

The list is encoded in header order (section 3.1, field 2); nothing in the
format sorts it. How uncles are credited is in [07](07-pplns-accounting.md);
on Bitcoin Cash they add no work to fork choice ([05](05-validation.md)).

## 9. Genesis share

### 9.1 Construction

Every node builds the genesis share locally (`build`,
`lib/shares/bch_genesis.rs:67`); it is never received or verified. Its
fields on Bitcoin Cash:

| Field | Value | Source |
|---|---|---|
| `prev_share_blockhash` | 32 zero bytes | line 80 |
| `uncles` | none | |
| NUMS key | `02ac493f2130ca56cb5c3a559860cef9a84f90b5a85dfe4ec6e6067eeee17f4d2d` (the regtest genesis entry's key, used on every Bitcoin Cash network) | `REGTEST_GENESIS_DATA`, `lib/shares/genesis/mod.rs:60` |
| owner hash and payout key hash | HASH160 of the key: `36b2f44bc0f1b83fbcf874c3bcb33a76849aadda` | `nums_pubkey_hash`, `lib/shares/bch_genesis.rs:179` |
| `miner_bitcoin_address` | P2PKH of that hash; class `0` on mainnet, `1` on chipnet, regtest and scalenet | `payout_network`, line 170; section 2.1 |
| `miner_address` | cash owner, same hash | line 74 |
| Bitcoin Cash header | the network's BCHN genesis block header (`anchor_block`) | line 127 |
| `bitcoin_height` | 0 | line 91 |
| `time` | `1776855600` (2026-04-22 11:00 UTC) on every network | `genesis_timestamp`, `lib/sim_overrides.rs:129` |
| `bits`, `asert_bits`, `wanted_bits` | `0x1c384bd7` (`MINI_ANCHOR_TARGET`) | `lib/shares/bch_genesis.rs:36`; `bch_anchor_target`, `lib/sim_overrides.rs:181` |
| `share_version` | version 1, desired 1, whatever a build implements | `ShareVersion::GENESIS`, `lib/shares/share_version.rs:123` |
| `band_cap` | 1024 (`GENESIS_BAND_CAP`) | `lib/shares/band.rs:52` |
| `payout_level` | 1 | section 2.3 |
| `weak_ratio` | 32768 (`GENESIS_WEAK_RATIO`, 32 x 1024) | `lib/shares/weak.rs:83` |
| `weak_count`, `weak_asking`, `weak_root` | 0, 0, zeros | |
| donation, fee | none | |
| `coinbase_proof` | all zeros, prefix length 0; it never verifies and is never checked | line 94 |
| `transactions` | one share coinbase (section 6.2) whose scriptSig pushes the anchor block's hash | line 75 |
| `template_merkle_branches` | none | |
| `bitcoin_coinbase` | the anchor block's coinbase | line 108 |
| `weak_shares` | none | |

The anchor blocks (`anchor_block`, `lib/shares/bch_genesis.rs:127`):

| Network | Anchor | `time` | nBits | nonce | Anchor hash (display order) |
|---|---|---|---|---|---|
| Mainnet | Bitcoin genesis block | 1231006505 | `0x1d00ffff` | 2083236893 | `000000000019d6689c085ae165831e934ff763ae46a2a6c172b3f1b60a8ce26f` |
| Chipnet | BCHN `CChipNetParams` genesis | 1597811185 | `0x1d00ffff` | 114152193 | `000000001dd410c49a788668ce26751718cc797474d3152a5fc073dd44fd9f7b` |
| Scalenet | BCHN `CScaleNetParams` genesis | 1598282438 | `0x1d00ffff` | 2727663012 | `00000000e6453dc2dfe1ffa19023f86002eb11dbb8e87d0291a4599f0430be52` |
| Regtest | regtest genesis block | 1296688602 | `0x207fffff` | 2 | `0f9188f13cb7b2c71f2a335e3a4fc328bf5beb436012afca590b1a11466e2206` |

All four have version 1, a zero previous hash and the merkle root
`3ba3edfd7a7b12b27ac72c3e67768f617fc81bc3888a51323a9fb8aa4b1e5e4a`
(internal order) of the 2009 genesis coinbase. The anchor hashes are
pinned by the tests at `lib/shares/bch_genesis.rs:201` to `:225`.

### 9.2 Genesis hashes and the genesis tag

| Network | Genesis share hash (display order) | Genesis tag | Pinned by |
|---|---|---|---|
| Mainnet | `e51d6c0a6a7a83abcfcdbf08617c2f5c395fafde2e0fa24dd4a87accf72bd093` | `e51d6c0a` | `mainnet_mini_genesis_hash_is_pinned`, `lib/shares/bch_genesis.rs:273` |
| Chipnet | `ebfe6801d28d5b0222d99a38f1c133bbcc3019318ee02f60c289d05f8877f26e` | `ebfe6801` | `chipnet_mini_genesis_hash_is_pinned`, line 282 |
| Regtest | `08a272275a0de2efd36299bcd94cfe60c7f0c34777483624cdfbdac575024c02` | `08a27227` | `regtest_mini_genesis_hash_is_pinned`, line 291 |
| Scalenet | `a957263308346e9e0bba8ed01eda37f2efa1f1c8aab1be8a4e856dcce5ac94a4` | `a9572633` | `scalenet_mini_genesis_hash_is_pinned`, line 310 |

The same four hashes and tags, and the chipnet header bytes below, are
published for porters in `docs/porting/vectors/genesis.json`. Each hash is
asserted against it by `genesis_vector_<network>_share_hash`
(`lib/shares/bch_genesis.rs:330` to `:360`), each tag by
`genesis_vector_<network>_tag` (`lib/node/behaviour/request_response.rs:1501`
to `:1537`), and the header bytes by `genesis_vector_chipnet_header_bytes`
(`lib/shares/bch_genesis.rs:372`).

The genesis tag in the protocol string is the first 8 hex characters of the
genesis share hash in display order (`genesis_tag`,
`lib/node/behaviour/request_response.rs:48`; `GENESIS_TAG_LEN = 8`,
line 41; [01](01-transport-and-handshake.md)). It is not the Bitcoin Cash
genesis hash.

The full chipnet genesis header, 313 bytes (section 3.3 gives the field
boundaries):

```text
0000000000000000000000000000000000000000000000000000000000000000
00011976a91436b2f44bc0f1b83fbcf874c3bcb33a76849aadda88ac201436b2
f44bc0f1b83fbcf874c3bcb33a76849aadda0100000001000000d74b381c0004
0000d74b381c0100800000000000000000000000000000000000000000000000
0000000000000000000000000000000100000000000000000000000000000000
000000000000000000000000000000000000003ba3edfd7a7b12b27ac72c3e67
768f617fc81bc3888a51323a9fb8aa4b1e5e4af1a93c5fffff001d01d3cd06d7
4b381c30aae86900000000000000000000000000000000000000000000000000
0000000000000000000000000000000000000000000000000000000000000000
00000000000000000000000000000000000000000000000000
```

The mainnet header differs only in the payout class byte at offset 33
(`00`) and the anchor header at offset 143; the regtest and scalenet headers
only in the anchor header. Hashing these bytes as in section 4 gives the
pinned hashes above, which checks a port's header encoder end to end.

### 9.3 Sim builds

A sim build (`cfg(feature = "sim")`) may replace the genesis time with the
sim's launch time and the genesis target with one derived from its
configured network hashrate, whose ceiling is then `MAX_POOL_TARGET =
0x1b384bd7` (`genesis_timestamp`, `bch_anchor_target`,
`lib/sim_overrides.rs:129` and `:181`; `target_ceiling`,
`lib/shares/bch_genesis.rs:143`). Production values are those of
section 9.1. A sim chain has a different genesis hash and never peers with
production nodes.

## 10. Constants

| Constant | Value | Source |
|---|---|---|
| `CASH_P2PKH_TAG` | `0x20` | `p2poolv2_wallet/src/share_owner.rs:30` |
| `CASH_P2PKH_HASH_LENGTH` | 20 | `p2poolv2_wallet/src/share_owner.rs:33` |
| `DECLARED_BCH_HEADER_TAG` | `0x21` | `lib/shares/share_block/mod.rs:55` |
| `POOL_TOKEN_ROOT_BCH_HEADER_TAG` | `0x23` | `lib/shares/share_block/mod.rs:61` |
| `ADDRESS_NETWORK_MAIN`, `_TEST`, `_REGTEST` | 0, 1, 2 | `lib/shares/share_block/mod.rs:213` |
| `MIN_PAYOUT_LEVEL`, `MAX_PAYOUT_LEVEL` | 1, 7 | `p2poolv2_config/src/lib.rs:111`, `:104` |
| `MAX_BASIS_POINTS` | 10000 | `p2poolv2_config/src/lib.rs:38` |
| `MAX_BITCOIN_CASH_CUT` | 1000 | `p2poolv2_config/src/lib.rs:97` |
| `MAX_UNCLES` | 3 | `lib/shares/validation/mod.rs:219` |
| `MAX_UNCLES_DEPTH` | 3 | `lib/store/dag_store.rs:19` |
| `MAX_COINBASE_MERKLE_BRANCH_LENGTH` | 32 | `lib/shares/coinbase_proof.rs:46` |
| `WEAK_CAP` | 640 | `lib/shares/weak.rs:92` |
| `WEAK_BYTES` | 983,040 (960 KiB) | `lib/shares/weak.rs:112` |
| `MAX_WEAK_SCRIPT_SIG_BYTES` | 100 | `lib/shares/weak.rs:129` |
| Declared prefix maximum | 88 bytes | `lib/shares/bch_coinbase.rs:34`, `:55` |
| `MAX_MERGE_MINING_TREE_HEIGHT` | 16 | `lib/shares/merge_mining.rs:54` |
| `SHARE_VALUE` | 1 share unit, 100,000,000 base units | `lib/shares/transactions/coinbase.rs:13` |
| `MINI_ANCHOR_TARGET` | `0x1c384bd7` | `lib/shares/bch_genesis.rs:36` |
| `GENESIS_TAG_LEN` | 8 | `lib/node/behaviour/request_response.rs:41` |

## Open questions

### Settled

- A non-canonical `bool` byte, and a P2PKH or P2SH payout address written
  with class `2`: a port MUST accept them and hash their canonical
  re-encoding, as the reference reader does; refusing them would reject
  shares reference nodes accept. A port MUST write canonical forms.
- `donation > 0` with no donation address (or `fee > 0` with no fee
  address): the header is valid, and the PPLNS window takes no cut for it;
  the share's whole credit stays with its payee (`cuts_of`,
  `lib/accounting/payout/sharechain_pplns/pplns_window.rs:1724`). A port
  MUST do the same.
- `bits` and `wanted_bits` in non-canonical compact form: in a share that
  follows version 1 a port MUST accept them, compare them by decoded value
  where [04](04-difficulty.md) compares targets, and by exact `u32` where
  it compares encodings. In a share that follows version 2 or newer a port
  MUST refuse them, at the band check ([04](04-difficulty.md) section 3.3).
  The header still decodes: the refusal is a validation outcome, not a
  decoding error. A port MUST write canonical forms in every version.
