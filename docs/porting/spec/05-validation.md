# 05 Validation

> Native peer only: section 05 of 09.
> Previous: [04 Difficulty](04-difficulty.md).
> Next: [06 Coinbase and commitments](06-coinbase-and-commitments.md).
> Running a node beside your pool? You do not need this page:
> [Find your page](../README.md#find-your-page).

Scope: every check a share received from a peer goes through, in the order
the reference node runs them, with the exact comparison and the outcome of
each failure; then how a node picks its best chain, how it reorganises, when
a share is confirmed and mature, and how an invalid share affects the shares
built on it. Decoding is in [03-share-format.md](03-share-format.md), targets
and work in [04-difficulty.md](04-difficulty.md), the coinbase rebuild in
[06-coinbase-and-commitments.md](06-coinbase-and-commitments.md), the PPLNS
window in [07-pplns-accounting.md](07-pplns-accounting.md), message flows in
[08-sync-and-relay.md](08-sync-and-relay.md), and buffer and rate limits in
[09-limits-and-anti-spam.md](09-limits-and-anti-spam.md).

Source of truth: commit `b526d31d` (branch `alpha`). All paths are relative to the repository root; `lib/` stands for `p2poolv2_lib/src/`.

## 1. Outcomes and states

### 1.1 Outcomes

Every rule below ends in one of these outcomes. A compatible peer MUST
produce the same outcome for the same share, because the outcome decides
what it stores, relays, builds on and pays.

| Outcome | Meaning |
|---|---|
| Disconnect | The share is not stored. If it arrived as a pushed message (a request: `ShareBlock`, `ShareWithWeakHashes`, `ShareWithoutPayouts`), the sending peer is disconnected. |
| Drop | The share is not stored and no verdict is recorded. Nobody is disconnected. The hash stays fetchable. |
| Refetch | The copy is discarded and the share is asked for whole through the block fetcher (section 08). |
| Buffer | The share waits for a missing parent or uncle (section 5) or for its parent to be validated (section 7.3). |
| Retry | No verdict now (`Recoverable`). The share keeps its status and is checked again later. |
| No verdict | The check can never be decided on this node (`Unresolvable`): the data it needs is gone. The share keeps its status. |
| Invalid | The share is marked `Invalid`, permanently (section 11). |
| Fatal | A local store fault. The reference node stops. Never caused by peer data. |

"Disconnect" applies only to pushed messages. A request that fails is
answered by closing the connection (`lib/service/mod.rs:122`,
`run_peer_service`). A share that arrives as the response to this node's own
`GetData` request goes through the same checks, but a failure is only logged
(`lib/node/response_worker.rs:104`, `ResponseWorker::run`), and a message
that does not decode is logged as an inbound failure
(`lib/node/request_response_handler/mod.rs:228`). A compatible peer MUST NOT
disconnect for a failure this section marks Drop, Retry, No verdict or
Invalid, since an honest peer relays a share before it validates it.

### 1.2 Failure kinds

Validation errors carry a kind (`lib/shares/validation/mod.rs:112`,
`FailureKind`), which sets the outcome once a share is stored:

| Kind | Meaning | Outcome in full validation |
|---|---|---|
| `Consensus` | A rule is broken with every input present. | Invalid |
| `Recoverable` | An input can still arrive (a header, a parent, a BCH header) or the local clock is behind the share. | Retry |
| `Unresolvable` | An input is gone for good on this node (a PPLNS anchor below its retained window). | No verdict |
| `StoreAccess` | The local store failed. | Fatal (logged only in the validation worker) |

A verdict MUST NOT depend on the local clock or on what this node happens
to retain. Rules that do are `Recoverable` or `Unresolvable`, never
`Consensus`.

### 1.3 Share status and chain membership

A stored share has a status and, separately, a chain membership
(`lib/store/block_tx_metadata.rs:65`, `Status`):

- `HeaderValid`: the header passed the header checks (section 5 or 6) and
  is organised. Every header from a peer starts here.
- `BlockValid`: full validation passed (section 7).
- `Invalid`: a `Consensus` failure. Terminal.
- `Pending`: not used for shares from peers.

Membership is `None`, `Candidate` or `Confirmed` (section 8). Status records
validation only; a reorganisation changes membership, never status.

### 1.4 Comparisons used throughout

- A target is decoded from compact bits as Bitcoin does. A hash meets a
  target when the hash, read as a 256-bit little-endian integer, is less
  than or equal to the target (`lib/sim_overrides.rs:208`, `pow_meets`,
  production arm `Target::is_met_by`). A hash misses a target when it is
  greater (`lib/sim_overrides.rs:227`, `pow_misses`).
- "Easier" means a numerically larger target.
- Work of a target `T` is `floor(2^256 / (T + 1))` (section 04).
- The easiest share target on the Bitcoin Cash chain is
  `MINI_ANCHOR_TARGET = 0x1c384bd7` (`lib/shares/bch_genesis.rs:36`; the
  validator's ceiling, `target_ceiling`, `lib/shares/bch_genesis.rs:143`).
- "Header hash" is the share's proof-of-work hash: the double SHA-256 of the
  80-byte Bitcoin Cash header it carries.

## 2. Stage order

A share received from a peer passes these stages in order:

1. Decode (section 3).
2. On arrival, before buffering: carried BCH headers, then the admission
   gate (section 4).
3. Once its parent and uncles are known: the header check before storing
   (section 5). Passing it stores the share, organises its header (fork
   choice, section 8) and relays it (section 08).
4. Full validation: content checks (section 7.2), the parent gate
   (section 7.3), chain-context checks (section 7.4), then confirmation
   checks (section 7.5).

Headers that arrive in a header sync batch, without bodies, take the path in
section 6 instead of sections 4 and 5. A share this node mined skips
sections 4 and 5, but full validation runs the admission gate again
(`lib/shares/validation/mod.rs:2475`), so it is held to the same rules.

## 3. Decoding

A message that does not decode is not a share. These limits are decoding
rules (section 03); the reference node discards the message without a
disconnect (section 1.1). A compatible peer MUST refuse to decode:

| Rule | Source |
|---|---|
| More than `MAX_UNCLES` (3) uncles in a header | `lib/shares/share_block/mod.rs:478` |
| A payout level outside 1 to 7, or a coinbase limit in a share of version 1 or 2 | `read_payout_level_byte`, `lib/shares/coinbase_limit.rs` |
| `weak_count > WEAK_CAP` (640), `weak_asking > weak_count`, or a count that `weak_count_allowed` refuses | `lib/shares/share_block/mod.rs:524`, `:528`, `:533` |
| A body carrying more than 640 weak shares | `lib/shares/share_block/mod.rs:995` |
| A coinbase merkle branch longer than its maximum | `lib/shares/share_block/mod.rs:985`, `:1098` |
| A declared or token-root header without a cash share owner; a pool token root written as the empty commitment | `lib/shares/share_block/mod.rs:492`, `:590` |

## 4. On arrival, before buffering

Entry points: the request dispatcher for pushed shares
(`lib/node/p2p_message_handlers/mod.rs:159`, `Message::ShareBlock`; `:198`
and `:240` for the two compact forms) and `handle_response` for fetched ones
(`lib/node/p2p_message_handlers/mod.rs:450`). Both reach
`handle_share_block` (`lib/node/p2p_message_handlers/receivers/share_blocks.rs:48`).
A pushed share is acknowledged with `Ack` before any check.

These checks read only the message and, for rule A2, whether the hash is
stored. A compatible peer MUST run them, in this order, before it buffers,
stores or relays the share.

| # | Check | Exact comparison | Source | Outcome |
|---|---|---|---|---|
| A1 | Carried BCH headers | Each carried header not already known whose parent is known must link to it, have `time <= max_time` (below), nBits equal to the value `required_bits` gives (below), and a hash meeting its own nBits, which must decode under BCHN's `SetCompact` (not negative, not overflowing, not zero) and be no easier than the network's proof-of-work limit (`2^224 - 1`, or `2^255 - 1` on regtest). Headers whose parent is unknown are skipped. Headers before a failing one are kept. | `lib/node/p2p_message_handlers/receivers/bch_headers.rs:25`, `learn_carried_bch_headers`; `lib/shares/bch_carried_headers.rs:168`, `accept_carried`; `lib/shares/bch_headers.rs:412`, `BchHeaderRules::check` (`:420`, `:427`, `:435`) | Disconnect; the share is not looked at |
| A2 | Already stored | The share's hash has a stored body. | `share_blocks.rs:70` | No further check. If not confirmed, it is queued for full validation again (`:72`). This is one of three retries of a `Recoverable` verdict; the organise worker also re-validates on its own (section 7.2). |
| A3 | Not too far in the future | Refused when `time > now + MAX_FUTURE_TIME_SECS` (120), `now` the local clock in seconds. | `lib/shares/validation/mod.rs:2395`, `:529` `check_not_too_far_in_future`, `:233`; `drop_share_ahead_of_clock` in `share_blocks.rs` | Drop, once the share passes A4 to A12: rules A4 to A11 again without the clock (`validate_header_on_arrival_ignoring_clock`), then A12. A13 to A15 are not run for it. A share that also fails one of A4 to A12 gets that rule's Disconnect. Kind `Recoverable`: never Invalid; accepted when offered again in time. |
| A4 | Share owner | A Bitcoin Cash share owner is a 20-byte P2PKH hash (`ShareOwner::CashP2pkh`). | `mod.rs:2403`, `:1782` `validate_miner_address` | Disconnect |
| A5 | Donation and fee | `donation <= 10000` and `fee <= 10000` basis points; on Bitcoin Cash each `<= MAX_BITCOIN_CASH_CUT` (1000). A missing field counts as 0. The donation address is not checked beyond A6 (`donation-any-address`; before that segment it had to be one built-in P2PKH). | `mod.rs:2404`, `:1806` `validate_payout_cuts` (`:1809`, `:1817`) | Disconnect |
| A6 | Payout scripts | The payout address, and the donation and fee addresses when present (whatever their cut), are P2PKH, P2SH20 or P2SH32. | `mod.rs:2405`, `:1832` `validate_payout_scripts` | Disconnect |
| A7 | Uncle count | Refused when `uncles > MAX_UNCLES` (3). Already a decoding rule. | `mod.rs:2406`, `:219` | Disconnect |
| A8 | Target ceiling | Refused when `Target(bits) > Target(0x1c384bd7)`. `bits` is the share's own target, not `asert_bits`. | `mod.rs:2414` to `:2420` | Disconnect |
| A9 | Proof of work | The header hash meets `Target(bits)`. | `mod.rs:2422` to `:2427` | Disconnect |
| A10 | Share version alone | `version <= MAX_SUPPORTED_SHARE_VERSION` (4) and `desired_version >= version`. | `mod.rs:2430`; `lib/shares/share_version.rs:284` `check_share_version_alone` | Disconnect |
| A11 | Token share ASERT format, version 1 | Only for a share that follows version 1, whose merge-mining commitment is not the exact empty one, and not on regtest or scalenet (`BchAsert::for_network`, `lib/shares/bch_asert.rs:556`): the BCH header's nBits must lie in the band around aserti3-2d's value at the coinbase's height. With no store at hand, the BCH prev's ticks come from the network's pinned switch heights. A token share of version 2 or newer passes here unchecked: V9 checks it. | `mod.rs:2441`, `:1155` `validate_token_share_asert` | Disconnect |
| A12 | Coinbase proof | The proof binds the header to its proof of work (section 06). | `share_blocks.rs:165`; `mod.rs:2155` `validate_coinbase_proof` | Disconnect |
| A13 | Size | Carried weak shares: count `<= WEAK_CAP` (640) and encoded bytes `<= WEAK_BYTES` (983040). Bitcoin Cash: the sum of the share transactions' serialized sizes, share coinbase included, `<= BLOCK_TXS_SIZE_LIMIT` (204800); the BCH coinbase's serialized size `<= BCH_MAX_TX_SIZE` (1000000). | `share_blocks.rs:173`; `mod.rs:2259` `validate_block_size`; `lib/shares/validation/weak_shares.rs:404` `check_weak_shares_size` | Disconnect |
| A14 | Body matches header | In order: at least one transaction; the non-coinbase share transactions have no repeated wtxid; their witness root equals the proof's `share_witness_root`; on Bitcoin Cash none carries witness data; the share coinbase equals the one rebuilt from `miner_address`, the header hash and that root; the BCH coinbase's txid equals the one the proof gives; the BCH coinbase carries no witness; the weak shares match the header (A14w). | `share_blocks.rs:184`; `mod.rs:2164` `validate_body_matches_header` (`:2169`, `:2175`, `:2186`, `:2196`, `:2222`, `:2238`, `:2246`, `:2256`) | Disconnect (a bad copy: the hash stays fetchable) |
| A14w | Weak shares match header | Whole form: exactly `weak_count` weak shares, no proof-of-work hash twice, and `weak_root(weak shares) == header.weak_root`. Pruned form: no whole weak shares beside it, `weak_count > 0`, the summary holds `weak_count` hashes, its groups count `weak_count`, no hash twice, and the pruned root equals `weak_root`. | `weak_shares.rs:312` `check_weak_shares_match_header` (`:314`, `:322`, `:330`, `:341`); `:361` | Disconnect |
| A15 | One coinbase | No transaction after index 0 is coinbase-shaped. | `share_blocks.rs:197`; `mod.rs:602` `validate_coinbase_only_at_index_zero` | Disconnect |

`required_bits` for rule A1 (`lib/shares/bch_headers.rs:312`,
`BchHeaderRules::required_bits`) depends on the network:

- Mainnet: the aserti3-2d value after the parent (`BchAsert::next_bits`).
- Chipnet: the same, except that a header dated more than
  `2 * next_interval` seconds after its parent (20 minutes on ten-minute
  blocks, 2 minutes on one-minute blocks; `min_difficulty_gap`,
  `lib/shares/bch_asert.rs:136`) MUST carry exactly `0x1d00ffff`, the
  proof-of-work limit, and the aserti3-2d value is refused. This is the test
  network minimum-difficulty rule; a port that omits it refuses honest
  chipnet headers and disconnects the peers that send them.
- Regtest: exactly the parent's nBits (`BitsRule::Parent`).
- Scalenet: not checked (`BitsRule::Unchecked`).

`max_time` for rule A1 (`lib/shares/bch_headers.rs:387`,
`BchHeaderRules::max_time_on`; `lib/shares/bch_asert.rs:441`,
`max_block_time`) is BCHN's `MaxTime` for a block on the parent, at `now`,
the local clock in seconds, with `mtp` the parent's median time past (the
median of the parent and its ten ancestors, or as many as the node holds):

- While the parent's `next_interval` is 600 (before CHIP-2025-03):
  `now + 7200`.
- Once it is below 600, when `mtp > now + 720`:
  `min(now + 7200, mtp + 1)`, the transition floor.
- Otherwise: `now + 720`.

The limit moves with the clock, so a header refused for its time is not
invalid: it passes when offered again once `now` catches up.

After A15 the share goes to the block receiver (section 5). Afterwards, for
a pushed share, the node asks the sender for the headers of any named parent
or uncle it does not hold (`lib/node/p2p_message_handlers/mod.rs:190`,
`request_headers_for_missing_blocks`). A share that A3 drops never reaches
the block receiver, but its request succeeds, so for a pushed one the node
still asks for those headers.

The two compact relay forms run A2, A3 to A11 and A12 first, and send a
share failing any of them on to `handle_share_block` as it came, so it gets
the outcome above. Their own preconditions (section 08 has the flows):

| Check | Source | Outcome |
|---|---|---|
| `ShareWithWeakHashes` lists exactly `weak_count` hashes, none twice, and prefills only listed hashes, each once | `lib/node/p2p_message_handlers/receivers/share_with_weak_hashes.rs:264` `check_weak_hashes_listed` | Disconnect |
| The listed weak shares cannot all be filled in time, or the filled set fails A14w | `share_with_weak_hashes.rs:372`, `:378` `complete_share` | Refetch |
| A share completed after waiting fails `handle_share_block` | `share_with_weak_hashes.rs:193` to `:216` | Disconnect |
| `ShareWithoutPayouts`: the coinbase rebuilt from the PPLNS window must have the txid the proof gives | `lib/node/p2p_message_handlers/receivers/share_without_payouts.rs:200`; `mod.rs:2303` `rebuild_coinbase_without_payouts` | Refetch on any failure |

## 5. Once the parent and uncles are known

The block receiver (`lib/node/p2p_message_handlers/receivers/block_receiver.rs:886`,
`process_share_block_at`) holds a share until its named ancestors are
available, checks its header against them, then stores it. None of these
failures disconnects the sender or marks the share Invalid: a peer may
forward a share before it can check it.

| # | Check | Exact comparison | Source | Outcome |
|---|---|---|---|---|
| R1 | Already decided | Stored status is `BlockValid` or `Invalid`. | `block_receiver.rs:899` to `:908` | Drop |
| R2 | Below the prune height | Known height `< candidate_tip - prune_depth`, with `prune_depth = 2 * 121063 + 48 = 242174`. | `block_receiver.rs:915`, `:933`; `lib/store/prune_blocks.rs:52` `prune_height_for_tip`; `lib/accounting/payout/sharechain_pplns/pplns_window.rs:321` | Drop |
| R3 | Pruned weak shares in the payout zone | A body in pruned form is stored only for a share at least one payout depth below the candidate tip (`!(height > tip - 121063)`); otherwise, or when height or tip is unknown, it is dropped. | `block_receiver.rs:916`, `:457` `below_payout_depth` | Drop this copy; a whole one is still fetched ([08](08-sync-and-relay.md) section 5.3) |
| R4 | Ancestry ready | For the parent (unless the share is genesis) and every uncle: if at or above the prune height, its body is stored, and so is the body of each uncle it names that is at or above the prune height. | `block_receiver.rs:938`, `:477` `ancestry_ready`; `lib/store/organise/confirmed.rs:46` `all_block_and_uncle_data_available` | Not ready, and every named ancestor has a stored header or is itself buffered, or this node asked for the share because a stored share needs it ([08](08-sync-and-relay.md) section 8): Buffer (bounds in section 09). Otherwise: Drop. |
| R5 | ASERT minimum | `minimum_bits == calculate_target_clamped(parent)`: on Bitcoin Cash `asert_bits` must equal the share ASERT target computed from the stored parent (section 04), exactly, as compact bits. | `block_receiver.rs:549` `validate_asert` (`:556`) | Drop |
| R6 | Difficulty band | Against the parent's header: from share version 2 on `bits` and `wanted_bits` are canonical ([04](04-difficulty.md) section 1.5); `weak_ratio == next_weak_ratio(parent)`; `band_cap == next_band_cap(parent)`; `T <= T_asert`; `T * band_cap >= T_asert * 1024`, all as exact integers (`T = Target(bits)`, `T_asert = Target(asert_bits)`). | `block_receiver.rs:565`; `lib/shares/band.rs:250` `check_share_band` (`:257`, `:262`, `:267`, `:272`) | Drop |
| R7 | Timestamp | `time > now + 120` fails (kind `Recoverable`). Median time past: take the times of up to `MTP_WINDOW` (11) ancestors, starting at the parent and following parent pointers, stopping at genesis; sort ascending; `median = sorted[n / 2]` (integer division, so the upper middle value when `n` is even); require `time > median`. | `block_receiver.rs:644` `validate_timestamp`; `mod.rs:2600` `validate_header_timestamp`, `:378` `check_median_time_past` (`:386`, `:387`), `:412` `stored_ancestor_times` | Drop |
| R8 | Uncles | Section 5.1. | `block_receiver.rs:604`; `mod.rs:2513` `validate_uncles` | Drop |
| R9 | Known BCH prev | The BCH header's previous block hash is not all zeros and is a known BCH header (section 08). | `block_receiver.rs:618` `validate_bch_prev_known` | Drop (a later copy carrying the header is accepted) |
| R10 | Version vote | V7 on the share's header, for a share of version 2 or newer (Bitcoin Cash only). A version 1 peer disconnects a node that pushes it a share of a version it does not implement, so a share the vote refuses MUST NOT be stored, relayed or served. A share of version 1 or 0 MUST NOT be dropped here: nodes that implement version 1 alone store it, and V7 refuses it at validation. | `block_receiver.rs:607`; `mod.rs:2533` `validate_share_version` | Drop |

R5 to R10 run in that order (`block_receiver.rs:598`,
`validate_header_before_storing`). A share that passes is stored and its
header organised in one atomic write (section 8), relayed when section 08's
relay rule allows, and queued for full validation
(`block_receiver.rs:797`, `store_and_emit_validation`); the parents
of its carried weak shares that the node has no header of are asked for by
hash ([08](08-sync-and-relay.md) section 8). Buffered descendants are then
re-checked (`block_receiver.rs:975`,
`drive_descendants`).

### 5.1 Uncle rules

Run before a header is organised (sections 5 and 6) and again in full
validation (`lib/shares/validation/mod.rs:2513`, `validate_uncles`;
`:1338`, `validate_uncle_positions`). A share MUST satisfy, in order:

1. `uncles.len() <= 3` (`:2518`).
2. No uncle hash twice (`:2526`).
3. The parent has a stored header with a height; otherwise `Recoverable`
   (`:1361` to `:1373`). Nephew height is parent height + 1.
4. For each uncle in header order, all of the following before the next
   uncle is looked at. Its stored header and height: missing is
   `Recoverable` (`:1379` to `:1391`). Then `uncle_height < nephew_height` (`:1393`) and
   `nephew_height - uncle_height <= MAX_UNCLES_DEPTH` (3) (`:1398`).
5. No uncle is one of the nephew's 3 nearest ancestors (parent,
   grandparent, great-grandparent) (`:1403`; `:1427`,
   `collect_recent_ancestry`).
6. No uncle is named as an uncle by one of those 3 ancestors (`:1408`;
   protocol tag `uncle-once`, `:226`).

Rules 4 to 6 are checked uncle by uncle, so with uncles `[U1, U2]` where
`U1` is too deep and `U2` is unknown the verdict is `Consensus`, not
`Recoverable`. Their failures are `Consensus`. The uncle's own status is not read: a share
naming an uncle this node holds as `Invalid` is not refused for it.

## 6. Header sync batches

Headers in a `ShareHeaders` response
(`lib/node/p2p_message_handlers/receivers/share_headers.rs:216`,
`handle_share_headers`) are checked without their bodies, so the candidate
chain can move before any body arrives. Carried BCH headers are learned
first (rule A1). Then every parent and uncle the batch names that is not
in the batch itself MUST be stored (`find_chain_anchors`,
`share_headers.rs:676`); if one is missing the headers are re-requested as
in H3 before any header is checked. Then each header, in batch order
(`share_headers.rs:507`, `validate_dag_connectivity_and_difficulty`):

| # | Check | Source | Outcome |
|---|---|---|---|
| H1 | Rules A3 to A11 | `share_headers.rs:529` | Batch refused |
| H2 | Coinbase proof against the batch's branch for the header | `:530` | Batch refused |
| H3 | Parent earlier in the batch or stored | `:533` | Re-request headers from 100 heights below the lowest anchor (`:111`, `DEEP_LOCATOR_DEPTH`) |
| H4 | Timestamp, as R7, ancestors from the batch and the store | `:545` | Batch refused |
| H5 | ASERT minimum, as R5 | `:556` | Batch refused |
| H6 | Band, as R6 | `:563` | Batch refused |
| H7 | Every uncle earlier in the batch or stored | `:575`, `:649` `check_uncles_known` | Re-request, as H3 |
| H8 | The best anchor's chain work plus the batch's work `>=` one share at the ceiling's work | `:441`, `:724` `validate_cumulative_work` | Batch refused |
| H9 | Uncle rules (section 5.1), then for a header of version 2 or newer the version vote (V7), header by header just before it is organised | `share_headers.rs:369`, `:372` | Stop; earlier headers stay organised |

Header sync does not require the BCH prev to be known (R9): share headers,
and so fork choice, never wait on BCH headers. A refused batch is a response,
so nobody is disconnected (section 1.1).

## 7. Full validation

### 7.1 Tier

A share is in the full-validation zone when
`height > candidate_tip_height - BCH_PAYOUT_DEPTH`, with
`BCH_PAYOUT_DEPTH = 100 + 120960 + 3 = 121063` and saturating subtraction
(`lib/accounting/payout/sharechain_pplns/pplns_window.rs:338`,
`is_within_payout_depth`; `:263`). A share whose height or the tip is not
known yet counts as in the zone (`lib/shares/validation/mod.rs:564`,
`check_pplns_zone`). The tip is the candidate tip, not the confirmed one.

### 7.2 Content checks

Run in parallel per share by the validation worker
(`lib/node/validation_worker.rs:423`, `validate_and_emit`). A share already
`BlockValid` or `Invalid` read by hash is skipped (`:433`).

In the zone (`lib/shares/validation/mod.rs:2445`, `validate_share_block`),
in order:

| # | Check | Exact comparison | Source | Kind on failure |
|---|---|---|---|---|
| V0 | Already `BlockValid` | Pass without checking. | `mod.rs:2458` | n/a |
| V1 | Weak shares whole | A body in pruned form is never judged inside the zone. | `mod.rs:2464` | `Unresolvable` |
| V2 | Rules A3 to A11 | As section 4. | `mod.rs:2475` | as there (A3 `Recoverable`, rest `Consensus`) |
| V3 | Coinbase proof | As A12. | `mod.rs:2476` | `Consensus` |
| V4 | Body matches header | As A14. | `mod.rs:2477` | `Consensus` |
| V5 | One coinbase | As A15. | `mod.rs:2478` | `Consensus` |
| V6 | Difficulty | A4 to A6 again; the stored parent (missing: `Recoverable`); R5; R6; the header hash meets `Target(bits)`. | `mod.rs:2479`, `:2340` `validate_with_pool_difficulty` (`:2350`, `:2363`, `:2370`, `:2382`) | `Consensus` |
| V7 | Version vote | Rule A10, then `version == parent.version`, or `version == parent.version + 1` and `parent_height >= 25920` and the work desiring `version` or newer in the vote span is at least 60% of the span's work: `(supporting >> k) * 100 >= (total >> k) * 60` with `k = max(0, bits(total) - 248)` so neither product overflows 256 bits (`k` is 0 for any real span), and an empty span supporting nothing. The span is the 2592 shares from 23328 below the parent downward (stopping at genesis); each share counts the work of its own `bits` for its `desired_version`. | `mod.rs:2480`, `:2533` `validate_share_version`; `lib/shares/share_version.rs:302` `check_share_version`, `:200` `supports`; `lib/shares/chain/chain_store_handle.rs:1035` `tally_share_version_votes` | `Consensus` (missing ancestry: `Recoverable`) |
| V8 | Known BCH prev | All-zero BCH prev: valid only when `prev_share_blockhash` is all zeros too (genesis), else `Consensus`. Unknown BCH prev: `Recoverable`. | `mod.rs:2483`, `:1088` `validate_bch_prev_known` | see comparison |
| V9 | Token share ASERT format | As A11 for a share of any version, with the known BCH prev's ticks and interval instead of the pins. For version 2 and newer it is the only check. | `mod.rs:2484` | `Consensus` |
| V10 | Uncles | Section 5.1. | `mod.rs:2485` | `Consensus` / `Recoverable` |
| V11 | Uncle bodies | Every uncle's body is stored. | `mod.rs:2486`, `:1232` `validate_uncle_bodies_present` | `Recoverable` |
| V11b | Uncle headers | Where the share or the uncle follows version 2 or newer, the uncle's own header: V7, and for an uncle of version 2 or newer V8 and V9. Between version 1 shares nothing is checked: nodes that implement version 1 alone accept a nephew whose uncle claims version 0, so refusing it would split the chain. A version 1 uncle's token header passed A11 before any node stored it and is not checked again. The uncle's stored status is not read. Uncle not stored: `Recoverable`. | `mod.rs:2487`, `:1267` `validate_uncle_headers` | the uncle's own kind |
| V12 | Size | As A13. | `mod.rs:2488` | `Consensus` |
| V13 | Transaction count | Refused when `transactions.len() > TXS_COUNT_LIMIT` (100), share coinbase included. | `mod.rs:2489`, `:1455` | `Consensus` |
| V14 | Carried weak shares | Section 7.2.1. | `mod.rs:2490`; `weak_shares.rs:910` `validate_carried_weak_headers` | `Consensus` / `Recoverable` |
| V15 | Share transactions, structure | Per transaction, in block order: txid not seen before in the block; at least one output; a non-coinbase has at least one input and no outpoint twice; each output `<= MAX_MONEY`; output total does not overflow and is `<= MAX_MONEY`. | `mod.rs:2491`, `:1719` `validate_transactions` | `Consensus` |
| V16 | Share transactions, spends | For each non-coinbase transaction: every prevout is stored (missing: `Consensus`); the Bitcoin Cash script and output rules hold ([transactions.md](../../sharechain/transactions.md)); inputs do not overflow, are `<= MAX_MONEY`, and `inputs >= outputs`. Then SigChecks: each transaction `<= 3000`, all together `<= 1452`; the coinbase counts none. | `mod.rs:1480` `validate_scripts_values_and_sigops`, `:1553`, `:1616`, `:1653` (`:1679`), `:313` `check_bch_sig_checks` (`:318`, `:326`) | `Consensus` |

From share version 4 on (`BCH_SHARE_VERSION_4`, `lib/shares/share_version.rs`)
V16 takes one more form of spend: a transaction that its owner signed as a line
of text in a wallet. [signed-lines.md](../../sharechain/signed-lines.md) has the
four forms, the line a node writes for each, the digest and the checks
(`lib/shares/bch_message_spend.rs`), and
[message_spends.json](../vectors/message_spends.json) the vectors. Each input
counts one SigCheck. In a share of an older version the transaction is refused
with the kind `Consensus`, as any other script. Its outputs take their root
height (section 7.4.1) from the input of their own place and not the lowest one,
whatever the version of the share around it.

Below the zone (`mod.rs:2494`, `validate_below_pplns_depth`) only V0, V3,
V4, V5, V6, V7, V10, V12 and V13 run. Bodies below the zone were accepted
on proof of work and header rules alone; their transactions and payouts are
never checked, nor is the ASERT format of a token share of version 2 or
newer there (V9), which decides no payout a share near the tip can make.

Outcomes (`lib/node/validation_worker.rs:468` to `:506`): `Consensus`
reports the share to the organise worker, which marks it Invalid (section
11). `Recoverable` and `Unresolvable` leave it `HeaderValid`. It is checked
again when a peer delivers it again (rule A2), when a child arrives on top
of it while its body is stored (`redrive_stranded_parent`,
`lib/node/organise_worker.rs:766`), or at start-up for the stranded run on
the candidate chain (`seed_revalidation`, `organise_worker.rs:625`), in
windows of 512 shares from the lowest one up (`continue_revalidation`,
`:681`). The node does not ask peers for it, but it does for the shares the
check could not read ([08](08-sync-and-relay.md) section 8). On success the
share goes to the organise worker (section 7.3).

#### 7.2.1 Carried weak shares

For each carried weak share, in carried order (the first failure is the
verdict; `weak_shares.rs:910`):

1. `weak.time <= carrier.time + 120` (`lib/shares/validation/mod.rs:347`,
   `check_carried_weak_time`). Both are chain data, so this is `Consensus`.
2. Rules that need no store (`weak_shares.rs:598`,
   `validate_weak_share_alone`): the chain is Bitcoin Cash; A4, A5, A6;
   `uncles <= 3`; `Target(bits) <= Target(0x1c384bd7)`; A10; A11; the weak
   share's coinbase proof against its own merkle branch.
3. Its parent is not all zeros (`weak_shares.rs:550`).
4. `asert_bits == calculate_target_clamped(parent)` (`:559`) and
   `bits == asert_bits` (`:566`): weak shares come only from jobs at the
   minimum.
5. Band against its parent, as R6 (`:576`).
6. Its proof-of-work hash meets the parent's weak target and misses
   `Target(bits)` (`:632`, `validate_weak_share_proof_of_work`; weak target
   in section 04).
7. V7, V8 and V9 for the weak share's header (`:583` to `:587`).
8. Median time past against its parent's ancestors, as R7 (`:588`). The
   future limit against the local clock is not applied here.

Then for the carrier:

9. `header.weak_asking` equals the number of carried weak shares that ask
   for an easier weak target, and the count is allowed for that many asks
   (`weak_shares.rs:430`, `:447`; section 04).
10. Each weak share's parent is 1 to `WEAK_DEPTH` (48) shares below the
    carrier: `depth = carrier_height - parent_height`, refused when
    `depth == 0 || depth > 48` (`weak_shares.rs:834`).
11. No carried proof-of-work hash is carried by any of the carrier's 47
    nearest ancestors (`weak_shares.rs:843`, `:858`).

A missing parent, ancestor or stored weak summary is `Recoverable`.

Items 2 to 8, and the coinbase check C8 of section 7.4, read only the weak
share's own bytes and what its parent and its BCH prev fix. A node MAY
therefore remember that a weak share passed them and skip them when it meets
the same weak share again. The reference node does, so a weak share it checked
on arrival costs the share that carries it two lookups
(`lib/shares/validation/weak_shares/passed.rs`). The key MUST cover every byte
of the weak share, as its leaf in the weak root does (SHA-256d of its whole
encoding): the proof-of-work hash alone does not bind the scriptSig, coinbase
value and merkle branch a sender claims. Items 1 and 9 to 11 depend on the
carrier and are checked for each one. A failure is not remembered.

#### 7.2.2 Weak shares relayed on their own

A weak share that arrives alone, not inside a carrier
([08](08-sync-and-relay.md)), is checked by `validate_relayed_weak_share`
(`weak_shares.rs:757`), in this order:

1. Items 2 to 8 of section 7.2.1 (`validate_weak_share_header`,
   `weak_shares.rs:509`).
2. Its time is at most 120 s ahead of the local clock
   (`check_relayed_weak_time`, `lib/shares/validation/mod.rs:363`). Failing
   this is `Recoverable`: the weak share is early, not invalid, and is held
   and checked again. Item 1 of 7.2.1 (against a carrier's time) cannot apply
   yet.
3. Its coinbase is rebuilt from the PPLNS window anchored at its parent and
   checked against its merkle root and the size limit
   (`validate_weak_share_coinbase`; [06](06-coinbase-and-commitments.md)
   section 10).

Items 9 to 11 belong to a carrier; the weak pool applies the depth and
carried-once rules against its best chain when it picks weak shares to carry.

None of these rules reads the parent's status, and an `Invalid` share keeps
its header and height (section 11), so a weak share mined on one passes
them. The reference node still neither pools nor carries it
([08](08-sync-and-relay.md) section 11.4). That is node policy: a share
carrying such a weak share is judged by section 7.2.1 alone.

### 7.3 Parent gate

The organise worker validates a share in chain context only once its parent
is validated (`lib/node/organise_worker.rs:555`, `process_share_block`;
`:1001`, `parent_state`):

| Parent | Outcome |
|---|---|
| `Invalid` | Drop. The share stays `HeaderValid` (invalid by descent, section 11). |
| No metadata or no height | Drop; the share comes back with a later delivery. |
| `HeaderValid` with its body stored | The parent's validation is started again; the share is buffered. |
| Otherwise not yet valid | Buffer under the parent's height. |
| `BlockValid`, or on the confirmed chain | Chain-context checks (section 7.4). |

A share above the window of a longer re-validation (section 7.2) is not
buffered behind its parent. It stays in the store, where a later window finds
it if it is on the candidate chain.

### 7.4 Chain-context checks

In the zone only. Below the zone the share is marked `BlockValid` without
them (`lib/node/organise_worker.rs:849`). If the candidate tip shortened so
that a share content-checked below the zone is now inside it, section 7.2
runs first (`:857` to `:869`). Order
(`lib/shares/validation/mod.rs:2615`, `validate_with_chain_context`):

| # | Check | Exact comparison | Source | Kind on failure |
|---|---|---|---|---|
| C1 | Timestamp | `time > now + 120`: `Recoverable`. Median time past as R7: `Consensus`. | `mod.rs:2621`, `:2577` `validate_timestamp` | see comparison |
| C2 | PPLNS window | The window anchored at `prev_share_blockhash`, sized from the share's own BCH header (section 07). Anchor below the retained window: `Unresolvable`. Unknown BCH header or unread ancestry: `Recoverable`. When the window pays no entry (`PaysNoEntry`), coinbase reconstruction uses `paying_share_alone_weights` for the share's own payout address and cuts (fallback in `window_error_verdict`: `Recoverable`). | `mod.rs:1905` `checked_bitcoin_payout`, `:493` `window_error_verdict` | see comparison |
| C3 | Coinbase value | The BCH coinbase's output total does not overflow and is `<= MAX_MONEY`. | `mod.rs:1937`, `:477` | `Consensus` |
| C4 | Expected outputs | Payouts for that value from the window, donation, fee and split (section 06, 07). An empty window is an error. | `mod.rs:1940`, `:2133` | `Consensus` |
| C5 | Coinbase rebuild | The rebuilt coinbase (section 06) equals the carried one byte for byte. The rebuild refuses a SegWit witness commitment, a malformed coinbase, a declared coinbase shorter than its prefix, and a malformed pool merge-mining commitment. | `mod.rs:1964`, `:2046` `rebuild_bitcoin_coinbase`, `:1123` | `Consensus` |
| C6 | Coinbase size limit | The rebuilt coinbase fits its split's limit (1,000,000 bytes, or 3,072 and a one-byte output count for a token share), and the share's own `coinbase_limit` when that is lower (share version 3 or newer). | `mod.rs:1973`, `check_bch_coinbase_limit` | `Consensus` |
| C7 | Merkle root | The merkle root folded from the rebuilt coinbase's txid and the share's branch equals the BCH header's merkle root. | `mod.rs:1982` | `Consensus` |
| C7b | Uncle coinbases | Each uncle the share names, read from the store, passes C2 to C7 as a share: its window anchored at its own `prev_share_blockhash`, sized and paid by its own BCH header (`uncle-coinbase`). No stored status is read, nor the uncle's share transactions: C5 takes their root from the uncle's coinbase proof (section 06). Uncle not in the store: `Recoverable`. | `mod.rs:2623`, `:2013` `validate_uncle_coinbases`, `:1905` `checked_bitcoin_payout` | the uncle's own kind |
| C8 | Weak share coinbases | Each carried weak share's coinbase, rebuilt from its scriptSig, value and header on the window at its own parent, folds to its header's merkle root, within its coinbase limit. | `mod.rs:2624`; `weak_shares.rs:935`, `:664` (`:682`), `:705` | as C2 to C7 |
| C9 | Prevouts | Section 7.4.1. | `mod.rs:2625`, `:2657` `validate_prevouts` | `Consensus` |

Outcomes (`lib/node/organise_worker.rs:873` to `:944`): `Consensus` marks
the share Invalid; `Recoverable` buffers it for another try when its
parent's height drains, and the node asks peers for the shares the check
could not read ([08](08-sync-and-relay.md) section 8); `Unresolvable` drops
it with no verdict;
`StoreAccess` is fatal. On success the share is marked `BlockValid`
(`:948`) and promotion is attempted (`:964`, section 8.3).

#### 7.4.1 Prevouts fixed by the share

`spending_height` is the parent's height + 1. A compatible peer MUST check,
in order (`lib/shares/validation/mod.rs:2657`;
`lib/store/transaction_store.rs:429`, `check_prevouts`):

1. No outpoint is spent twice in the share (`mod.rs:2662`).
2. Every non-coinbase transaction is final at `spending_height`
   (`mod.rs:1636`, `validate_bitcoin_cash_finality`).
3. Each outpoint exists in a stored output (`transaction_store.rs:449`).
4. The output's coinbase root height is known (`:457`).
5. `coinbase_root_height >= spending_height - 121063` (saturating;
   refused when `<`, `:462`): outputs expire one payout depth after the
   coinbase they descend from.
6. A coinbase output: `spending_height - coinbase_root_height >= 100`
   (refused when `<`, `:472`).

These answers depend only on the share and its ancestry, so they hold on any
branch.

The transaction that makes an output sets its coinbase root height
(`transaction_store.rs:693`, `add_sharechain_txs`; `:752`,
`coinbase_roots_of_outputs`):

- A share coinbase: every output has the height of its share.
- A transaction signed as a line
  ([signed-lines.md](../../sharechain/signed-lines.md#the-rule)) with as many
  outputs as inputs: output `i` has the root height of the output that input `i`
  spends. The transaction alone decides this, not the version of its share.
- Any other transaction: every output has the lowest root height of the outputs
  its inputs spend.

The root height of an output that is not stored is unknown. Spent in a signed
line, it leaves the output of its own place unknown; spent in any other
transaction, it leaves every output unknown. A stored output of unknown height
passes it on in the same way. Point 3 refuses a spend of an output that is not
stored, and point 4 one of an output whose height is unknown.

A port MUST keep the same heights. Points 5 and 6 compare them, and from share
version 4 on a signed line names them: with another height a port writes another
line, and refuses a share that every other node accepts.

### 7.5 At confirmation

Two spend rules depend on which branch is confirmed and are checked only
while a share is being confirmed, against the confirmed state that batch
builds (`lib/store/transaction_store.rs:1427`,
`recheck_block_prevouts_with_overlay`; `:1488`, `confirmable_prefix`):

- every source transaction this node holds a block for is on the confirmed
  chain, counting blocks the batch removes and confirms. A source made by an
  earlier transaction of the same share counts as confirmed. One made by a
  later transaction does not, so such a share fails here
  (`lib/shares/share_block/share_transaction.rs:84`,
  `extract_spending_prevouts`);
- no outpoint is already spent on the confirmed chain or earlier in the
  batch.

Shares are checked in confirmation order. The leading run that passes is
confirmed and nothing above the first failure is confirmed. The first that
fails is marked Invalid, except on the reorganisation path when the passing
prefix does not outweigh the confirmed tip (section 9.2) (`lib/store/organise/confirmed.rs:629`, `extend_confirmed`;
`:218`, `reorg_confirmed`).

## 8. Fork choice

### 8.1 Chain work

When a header is organised, its chain work is fixed as
`parent.chain_work + work(Target(bits))`
(`lib/store/organise/organise_header.rs:346`, `initialise_new_header`,
`:371`; `lib/shares/share_block/mod.rs:273`, `get_work`). On Bitcoin Cash
the uncles a share names add nothing (`organise_header.rs:394`,
`uncle_chain_work`; `ChainWorkRule::OwnWork`, protocol tag `own-work`,
`:21`). Weak shares add nothing. `bits` is the share's own target, so a
share mined harder within its band adds more work than its minimum.
Uncles and weak shares are still paid (section 07).

### 8.2 Candidate chain

The candidate chain is the best chain of headers, with or without bodies.
Each organised header (`lib/store/organise/organise_header.rs:60`,
`Store::organise_header`):

1. Is ignored if the node is paused on a deep split (node-local policy
   below; `:71`), or if the header is `Confirmed` or `Invalid` (`:98`).
2. Extends the candidate chain if there is no candidate tip yet, or if its
   parent is the candidate tip, its height is the tip's + 1, and
   `chain_work > tip.chain_work`
   (`lib/store/organise/candidate.rs:501`, `should_extend_candidates`).
3. Otherwise replaces the candidate chain if it reaches more configured
   trusted shares than the candidate tip, or at equal count if
   `chain_work > tip.chain_work` and it is not the tip
   (`candidate.rs:529`, `should_reorg_candidate`), unless:
   - its branch, walked back to the first candidate or confirmed ancestor,
     contains an `Invalid` share (`organise_header.rs:206`;
     `candidate.rs:568`);
   - it conflicts with a configured trusted share (`organise_header.rs:193`;
     `candidate.rs:1302`, `branch_conflicts_with_trusted_shares`);
   - that branch point is below the reorg floor,
     `confirmed_tip_height - 121063`, when the floor is above 0 and the
     branch does not reach more configured trusted shares than the
     confirmed chain (`organise_header.rs:218`; `candidate.rs:615`;
     `lib/store/prune_blocks.rs:117`);
   - the reorg, or one to its parent, was refused before for the floor
     (`organise_header.rs:180`; `candidate.rs:668`).
4. Otherwise changes nothing.

After an extension or reorganisation the tip walks forward through stored
children: at each height it takes the child whose parent pointer is the tip,
whose status is `HeaderValid` or `BlockValid`, whose hash does not conflict
with a configured trusted share at that height, and whose chain work is the
greatest (`candidate.rs:1648`, `extend_candidates_with_children`; `:1699`,
`pick_best_child`).

All comparisons are strict. With equal work the header organised first stays
the tip, and in the forward walk the first child in the stored child list
wins (`candidate.rs:1730`). See Open questions.

**Node-local policy (not a share-chain, wire, or store rule).** Operators
may enforce optional trusted share checkpoints (currently built in for
chipnet only, with mainnet to follow after launch and `None` on scalenet
and regtest, plus optional `[network] trusted_share = "HEIGHT:HASH"` on any
network). A branch that disagrees with a checkpoint is refused without being
marked `Invalid`, and startup refuses when either the confirmed or
candidate chain disagrees (`lib/node/trusted_share.rs:297`, `:315`,
`verify_store_trusted_shares`). When a node is
behind (`!is_current()`) and sees two valid branches splitting more than
`max_reorg_depth` below the better tip where the weaker branch has at least
half of the work since the split (with no configured trusted share above
the split resolving it), it enters `DeepSplitStage::Stopped`
(`candidate.rs:1101`, `detect_and_stop_deep_split`): `organise_header`,
`organise_block`, `promote_block`, and `mark_invalid` return early, queued
organise work is cleared, Stratum work is withdrawn, and `/jd_prepare`
returns HTTP 503 until the operator configures `trusted_share`. On a
running node refusing a heavier fork below the reorg floor, the store
records `DeepSplitStage::Refused` without pausing mining or progression.

### 8.3 Confirmed chain

The confirmed chain follows the candidate chain and never leads it
(`lib/store/organise/organise_block.rs:21`, `Store::organise_block`; returns
early while stopped on a deep split, `:25`). From confirmed tip + 1 it takes
the contiguous run of candidates where each share at or above the prune
height is a candidate, `BlockValid` and has its body stored, and each share
below it is a candidate (`organise_block.rs:98`,
`contiguous_candidates_with_block_data`). Then:

- Extend, when the first of them is a child of the confirmed tip at the next
  height and every share in the run at or above the prune height, and its
  uncles there, have bodies (`confirmed.rs:580`).
- Reorganise, when the last of them has `chain_work > confirmed_tip.chain_work`
  (or reaches more configured trusted shares than the confirmed tip, local
  policy) and they do not extend the tip (`confirmed.rs:156`, `:173`),
  subject to section 9.2.

### 8.4 Mining base

A node builds its next share on the `BlockValid` descendant of the confirmed
tip with the greatest matched trusted share count (local policy) and then
chain work, ties to the smallest hash compared as 32 bytes in internal order,
byte 0 first (the derived `Ord` of `BlockHash`,
`lib/store/dag_store.rs:680`; not the display order), skipping any block
and subtree that conflicts with a configured trusted share at its height,
or on the confirmed tip when none exists
(`lib/shares/chain/chain_store_handle.rs:1221`, `get_mining_base`;
`lib/store/dag_store.rs:638`, `find_best_block_valid_descendant`, `:680`).
This can differ from the candidate tip while a header-only branch leads.
It is local policy for producers (M2); every node validates the result the
same way.

## 9. Reorganisation

### 9.1 Candidate reorganisation

The old candidates from the branch point up lose their candidate membership;
the new branch is written as candidates; the tip is set once at the end;
statuses are not touched, so a reorganised-out `BlockValid` share stays
`BlockValid` (`lib/store/organise/candidate.rs:1393`, `reorg_candidate`;
`:1542`, `:1563`). Any stored refused-reorg memory and any `Refused`
deep-split status are cleared (`:1399`, `:687`; `Stopped` is never
cleared). Header sync tells the organise worker when a batch moved the
candidate chain (unless paused on a deep split), so a branch already
validated can be confirmed without a new block event
(`share_headers.rs:286` to `:290`).

### 9.2 Confirmed reorganisation

`lib/store/organise/confirmed.rs:218`, `reorg_confirmed`, walks from the
candidate tip back to the first confirmed share (the fork point). It skips
the reorganisation, leaving the confirmed chain unchanged, when:

1. a share on the branch at or above the prune height, or one of its uncles
   there, lacks a body (`:243`);
2. a share the reorganisation would newly confirm, at or above the prune
   height, is not `BlockValid` (`:249`, `:104`);
3. after the confirmation re-check (section 7.5), the last share that passes
   has `chain_work <= confirmed_tip.chain_work` and does not reach more
   configured trusted shares than the confirmed tip (`:275`).

Otherwise it removes the old confirmed shares above the fork point (their
spends with them), confirms the passing run, and marks the first failing
share Invalid.

### 9.3 Depth limit

No reorganisation forks more than `BCH_PAYOUT_DEPTH` (121,063) shares below
the confirmed tip (section 8.2). A compatible peer MUST apply the same
limit: a deeper fork could need outputs a pruned node no longer has, and
nodes would split on it. A node whose local `trusted_share` policy accepts
a branch reaching more configured trusted shares than its confirmed chain
bypasses the floor only for that branch (section 8.2).

## 10. Confirmation and maturity

- `BCH_COINBASE_MATURITY` is 100 shares
  (`lib/accounting/payout/sharechain_pplns/pplns_window.rs:233`). A share
  coinbase output is spendable once
  `spending_height - coinbase_root_height >= 100` (section 7.4.1). A found
  block pays a share at height `h` from a paying share at height `p` only
  when `p - h >= 100`, or when `h < 100` (the chain's first 100 shares;
  section 07).
- `BCH_PAYOUT_DEPTH = 121063` (`pplns_window.rs:263`) is maturity plus the
  window cap plus `MAX_UNCLES_DEPTH`. It sets output expiry (section 7.4.1),
  the full-validation zone (section 7.1) and the reorg floor (section 9.3).
  Protocol tag `depths-m100` (`:270`).
- A confirmed share is final: `mark_invalid` does nothing to a share on the
  confirmed chain (`lib/store/share_store.rs:700`, `:712`). Confirmation can
  still be reorganised under section 9.2.
- Coinbase outputs on Bitcoin Cash itself mature after BCHN's 100 blocks;
  the share chain adds no wait to them.

## 11. How invalidity propagates

Marking a share Invalid (`lib/store/share_store.rs:700`, `mark_invalid`;
returns early while stopped on a deep split, `:706`) sets its status to
`Invalid` and its membership to `None`. If it was a candidate, it and every
candidate above it leave the candidate chain, which is rebuilt from its
parent through the best remaining child, never the invalid share
(`lib/store/organise/candidate.rs:1430`,
`reorg_candidate_after_invalidation`). The confirmed chain is then advanced
onto the rebuilt chain (`lib/node/organise_worker.rs:479`).

Effect on other shares:

| Share | Effect | Source |
|---|---|---|
| The invalid share, delivered again | Dropped by R1 and by the validation worker's verdict check. | `block_receiver.rs:886`; `validation_worker.rs:433` |
| Its descendants | Not marked Invalid. Never validated to `BlockValid` (parent gate drops them), never candidates (a reorg through an Invalid share is refused, and the forward walk cannot pass it), never relayed by this node. They stay `HeaderValid`. | `organise_worker.rs:555`; `organise_header.rs:206`; `block_receiver.rs:666` `should_relay` |
| Shares naming it as an uncle | Unaffected. The uncle rules never read the uncle's status, and the window credits it. | `mod.rs:1237`; [share-processing-pipeline.md](../../architecture/share-processing-pipeline.md), "Uncle selection vs uncle acceptance" |
| Weak shares mined on it, and shares carrying them | Unaffected: the weak share rules never read the parent's status (section 7.2.1). The reference node neither pools nor carries such a weak share (node policy), and fetches the share by hash when it holds a carrier of one and lacks its body. | `weak_share_worker.rs:387` `parent_height`; `weak_pool.rs:986` `select_for_share`; `block_receiver.rs:690` `request_missing_weak_parents` |
| Confirmed shares | Never marked Invalid. | `share_store.rs:712` |

A compatible peer MUST NOT build on, select as an uncle, or confirm a share
that is `Invalid` or descends from one, and MUST NOT let a branch through an
`Invalid` share become its candidate chain. The reference node only selects
`BlockValid` shares as uncles and skips any block conflicting with a
configured trusted share at its height (`lib/store/dag_store.rs:539`,
`find_uncles`), which is local policy.

## Open questions

### Settled

- Equal-work candidate tips. Extension and reorganisation need strictly
  more work, and the forward walk keeps the first child stored, so two
  compatible nodes MAY hold different equal-work candidate tips until a
  later share breaks the tie. [conformance.md](../conformance.md) compares
  the candidate tip's chain work and the mining base (section 8.4), whose
  tie-break is deterministic; it does not compare equal-work tip hashes.
- A pushed share dated more than 120 s ahead: the verdict is
  `Recoverable`, and the reference node drops the share and keeps the
  sender, since an honest peer whose clock runs a little fast relays such
  shares ([#265](https://github.com/CyberAshven/BitcoinCash-p2poolv2/issues/265)).
  A port SHOULD NOT disconnect a peer for this alone, and MUST accept the
  share when it is offered again in time. A share that is ahead and also
  fails another of A4 to A12 gets that rule's Disconnect, so being ahead
  never spares a share without proof of work. A port SHOULD keep its clock
  synchronised (NTP) so its own shares are not refused.
- Fetched shares that fail section 4, and messages that do not decode: a
  port MAY disconnect the sender. Validity is unaffected.
- Re-validating a `HeaderValid` share left by a `Recoverable` or
  `Unresolvable` verdict: any trigger a port uses is compatible, since the
  verdict depends only on the share and the chain, not on when it runs.
- Descendants of an `Invalid` share: a port MAY mark them Invalid. The
  reference leaves them `HeaderValid` and serves them in header sync, but
  never confirms them, because confirmation needs a confirmed parent.
- Weak shares mined on an `Invalid` share: carrying one is valid, and a
  port MUST accept a share that does. Pooling and carrying one is node
  policy. A port SHOULD refuse to, as the reference does: honest nodes
  carrying it make every peer that never saw the parent fetch it by hash
  ([08](08-sync-and-relay.md) section 8), since header sync never serves an
  `Invalid` share; a peer that cannot get it finds the carrier, and every
  share whose window holds it, `Recoverable` for about the payout depth.
- A nephew is judged by its uncles' own coinbase checks (C7b), never by
  an uncle's stored status: whether a node holds a share as `Invalid`
  depends on its validation progress and confirmed branch, so a status
  rule would split nodes. Before C7b, nephews of an uncle whose coinbase
  lied kept the bonus they earned for it ([#262](https://github.com/CyberAshven/BitcoinCash-p2poolv2/issues/262)).
- The mainnet one-minute switch and token shares: a token share of version 2
  or newer is judged by the known header of the block it builds on (V9), so no
  release has to pin the switch. A version 1 token share is also judged by
  the pins (A11). Mainnet has none, so there a version 1 token share built
  after the switch gets A11's Disconnect, and a port MUST NOT send one.
