# How to read this, and what to copy

This page is for a person or a coding agent putting the share chain into
other pool software. Read it before any other page in this folder.

The sections are the protocol. They are the same for CKPool (C), Miningcore
(C#), a pool written in C or C++, and a pool written in any other language.
An adapter only says where those rules sit in one codebase. Implementing an
adapter without the sections misses the bytes.

Source of truth: commit `5e6be0b6` (branch `alpha`). Where a sentence and
the code disagree, the code is right and the sentence is a bug. Line numbers
drift; search the symbol named next to them. Pin the port to a spec version
(`sharechain-spec-N`, [README.md](README.md#spec-versions)): build the
reference node and take the vectors from that tag.

## Read in this order

1. This page.
2. [README.md](README.md), and stop at the milestone you are building.
3. The sections that milestone names, in the order the table lists them.
4. [conformance.md](conformance.md) for that milestone. Do the checks against
   a reference node on chipnet before the next milestone.
5. The adapter for the pool, after the sections:
   - [adapters/miningcore.md](adapters/miningcore.md) for Miningcore (C#)
   - [adapters/ckpool.md](adapters/ckpool.md) for CKPool (C)
   - [adapters/c-cpp.md](adapters/c-cpp.md) for a pool written in C or C++
     that is not CKPool
6. [bch-sv2-extensions.md](bch-sv2-extensions.md) whenever the work touches
   Stratum V2 (mining channels, Job Declaration or a Template Provider) or
   merge-mined CashTokens. Its five extensions are mandatory in the roles
   it lists.

Do not start by opening the Rust tree and translating files. The Rust is
the reference for a check, not a file-by-file map.

## The better port

If the pool only needs its miners paid by the share chain, do not port the
protocol. Run this repository's node beside the pool and connect over
Stratum V2 or Job Declaration. That is the first column of
[README.md](README.md#two-ways-to-join). CKPool, Miningcore, and a C or C++
pool all keep their own stratum server, vardiff, and banning. The share
chain cannot fork, because the reference node applies every rule.

That route still speaks the mandatory Stratum V2 extensions
([bch-sv2-extensions.md](bch-sv2-extensions.md)): `0x0001` to negotiate,
`0x4D4D` on every Mining connection so miners see their CashToken leaves
and wins, `0x0002` when machines share a channel, and for Job Declaration
`0x5052`, plus `0x4C54` in Full-Template mode. Without `0x5052` no declared
job is paid; without `0x4C54` a large Bitcoin Cash template cannot be
declared.

Port sections 01 to 08 only when the share chain has to live inside the
pool process. That is the large option. A wrong byte gets the peer's shares
rejected.

## What to copy

Copy these values. Do not re-derive them from a paraphrase.

| Copy | Symbol | Value |
|---|---|---|
| Share interval | `sim_overrides::IDEAL_BLOCK_TIME` | 10 seconds |
| Share ASERT half-life | `sim_overrides::HALFLIFE` | 600 seconds |
| ASERT fixed-point radix | `pool_difficulty::RADIX` | 65536 |
| Cubic coefficients | `asert_target_with_easy_clamp` | `195766423245049`, `971821376`, `5127`, and the `1 << 47` bias, then `>> 48`, then `+ 65536` |
| Easiest share target | `bch_genesis::MINI_ANCHOR_TARGET` | `0x1c384bd7` |
| PPLNS window | `BCH_PPLNS_WINDOW_BLOCKS` | 3 Bitcoin Cash blocks of work |
| Window cap | `PPLNS_WINDOW_SHARES` | 120960 shares |
| Maturity | `BCH_COINBASE_MATURITY` | 100 shares |
| Uncle scale | `DIFFICULTY_SCALE`, `UNCLE_SCALED_WEIGHT`, `NEPHEW_SCALED_BONUS` | 10, 9, 1 |
| Uncles | `MAX_UNCLES`, `MAX_UNCLES_DEPTH` | 3, 3 |
| Band | `BAND_CAP_UNIT`, `BAND_CAP_MAX_MULTIPLE`, `BAND_STEP_DIVISOR` | 1024, 64, 512 |
| Weak shares | `BCH_WEAK_SHARE_RULE_TAG` and the constants it is built from | see section 04 |
| Message cap | `MAX_P2P_MESSAGE_SIZE` | 2144 KiB |
| Header batch | `MAX_HEADERS_IN_RESPONSE` | 600 |
| Coinbase outputs omitted on relay | `RELAY_WITHOUT_PAYOUTS_MIN_BYTES` | 50000 |
| Future time | `MAX_FUTURE_TIME_SECS` | 120 |
| Median time | `MTP_WINDOW` | 11 |
| Cash share owner | `CASH_P2PKH_TAG`, hash length | `0x20`, 20 bytes |
| Payout level | `MIN_PAYOUT_LEVEL` to `MAX_PAYOUT_LEVEL` | 1 to 7 |
| SV2 extensions negotiation | `EXTENSIONS_NEGOTIATION` | `0x0001` |
| SV2 worker names | `WORKER_TRACKING_EXTENSION` | `0x0002` |
| SV2 merge-mining disclosure | `MERGE_DISCLOSURE_EXTENSION` | `0x4D4D` |
| SV2 large templates extension | `LARGE_TEMPLATES_EXTENSION` | `0x4C54` |
| SV2 payout outputs extension | `PAYOUT_OUTPUTS_EXTENSION` | `0x5052` |
| Verify anchor depth | `MAX_VERIFY_ANCHOR_DEPTH` | 100 shares |
| Message version, and the oldest still read | `BCH_MESSAGE_VERSION`, `BCH_MIN_MESSAGE_VERSION` | 3, 1 |
| Handshake with the message version | `HANDSHAKE_WITH_MESSAGE_VERSION` | message type 17 |
| Message tag (fixed) | `BCH_MESSAGES_TAG` | `messages-by-handshake` |
| Out-of-band claim (optional, message version 3) | `CLAIM_VERSION`, `CLAIM_BYTES` | 1, 50 bytes; the signature is over a line of text (02, section 6.16) |
| Share version vote | `SHARE_VERSION_VOTE_DEPTH`, `SHARE_VERSION_VOTE_SPAN`, `SHARE_VERSION_ACTIVATION_PERCENT` | 25920, 2592, 60 |
| Share versions | `BCH_SHARE_VERSION`, `MAX_SUPPORTED_SHARE_VERSION` | 1, 4 |

Also copy the outputs of these tests, and require the same outputs before
writing the next section. The inputs are the arguments in each test; the
expected values are the `assert_eq!` lines.

| Check | Tests |
|---|---|
| Share target, parent anchor | `lib/pool_difficulty.rs`, the parent-anchor tests |
| Bitcoin Cash header nBits (not the share target) | `lib/shares/bch_asert.rs` and `bch_asert/tests.rs` |
| Band step | `lib/shares/band.rs` |
| Weak ratio step | `lib/shares/weak.rs` |
| Message bytes | `lib/node/messages/tests.rs`, the `wire_vector_*` tests: every frame of [02](spec/02-wire-messages.md) section 11, also in [vectors/wire.json](vectors/wire.json) |
| Out-of-band claims (optional, message version 3) | `lib/out_of_band/note/tests.rs`, the `claim_vector_*` tests, also in [vectors/out_of_band.json](vectors/out_of_band.json) |
| Share transactions signed as a line of text (share version 4) | `lib/shares/bch_message_spend/tests.rs`, one test for each transaction in [vectors/message_spends.json](vectors/message_spends.json) |
| Protocol string changes when a rule tag changes | `lib/node/behaviour/request_response.rs` |

The share genesis is `shares/bch_genesis.rs`, `build`. Copy the header bytes
and the hash from a reference node at height 0, or from that function. The
protocol string uses the first 8 hex characters of that hash in display
order (`genesis_tag`). Do not substitute the Bitcoin Cash genesis hash; the
tests that name a Bitcoin Cash genesis hash are checking the anchor block,
not the share genesis.

## What to write from the sections

Write these from sections 01 to 08. Match the reference on chipnet after
each milestone. Do not translate a Rust file into a same-named C file.

- The libp2p connection: TCP, Noise, Yamux, Identify, Ping, Kademlia, and
  this request-response codec. Section 01 names the stack. It does not
  restate the Noise paper.
- Bitcoin consensus encoding: little-endian integers, CompactSize lengths,
  the message framing in section 02, the share header in section 03.
- The share ASERT in section 04, integer only, no floating point.
- Validation outcomes in section 05: disconnect, drop, or mark invalid.
- The coinbase and the commitment in section 06, compared byte for byte.
- The PPLNS window in section 07, including the 9/10 uncle split and exact
  work `2^256 / (target + 1)`.
- Header sync and relay in section 08.

## What not to copy

- The store, the tokio tasks, metrics, and logs.
- Stratum vardiff, bans, and connection caps. Those are local policy.
  Section 09 says which peer limits a compatible peer must enforce.
- Anything under a sim build, except the test vectors above.
- The Bitcoin arm of a `match` on `Chain`. This folder is the Bitcoin Cash
  share chain.
- A sentence under "Still open". That is unknown. It is not a choice. The
  "Settled" lists are rules: follow them.
- An sv2-spec draft of a payout or large-template extension. `0x0003`,
  `0x0004` and the drafts before them are not what P2Pool speaks; `0x4D4D`,
  `0x4C54` and `0x5052` are specified only in this repository
  ([bch-sv2-extensions.md](bch-sv2-extensions.md#why-the-bch-three-are-ours-to-keep)).

## If a coding agent is doing the port

- One milestone, then the checks in [conformance.md](conformance.md), then
  the next milestone. Do not generate all eight modules and hope they meet.
- Put the symbol name in a comment beside each copied constant, so a later
  reader can search when the line number has moved.
- When a sentence and the code disagree, follow the code. Fix the sentence
  in a separate change and name the symbol you followed.
- Do not "correct" a share that a reference node accepted.
- The adapter is a map of seams. The sections are the rules.
