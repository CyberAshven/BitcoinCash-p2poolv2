# Test vectors

Machine-readable vectors for the [porting specification](../README.md). Each
file names the commit it was produced at (`source_commit`) and describes its
fields. The reference implementation's tests read these files and compare
every value with what the code computes, so a vector here cannot disagree
with the code: a change to an encoding or a formula fails those tests until
the vectors and the specification are updated together. A port runs the
vectors of the spec version it implements (`sharechain-spec-N`,
[../README.md](../README.md#spec-versions)); a vector that fails after moving
to the next version shows what changed.

| File | Contents | Section | Checked by |
|---|---|---|---|
| [wire.json](wire.json) | Whole message frames (length, checksum, payload) and payloads that MUST fail to decode | [02 section 11](../spec/02-wire-messages.md#11-test-vectors) | `wire_vector_*` in `p2poolv2_lib/src/node/messages/tests.rs` |
| [out_of_band.json](out_of_band.json) | Signed claims for out-of-band notes, with the bytes signed, their digest and the key's hash, and claims that MUST fail to decode; optional, for a port on message version 3 | [02 section 6.16](../spec/02-wire-messages.md) | `claim_vector_*` in `p2poolv2_lib/src/out_of_band/note/tests.rs` |
| [genesis.json](genesis.json) | Genesis share hash and protocol genesis tag for every network; the full chipnet genesis header bytes | [03 section 9](../spec/03-share-format.md), [01](../spec/01-transport-and-handshake.md) | `genesis_vector_*` in `p2poolv2_lib/src/shares/bch_genesis.rs` and `p2poolv2_lib/src/node/behaviour/request_response.rs` |
| [difficulty.json](difficulty.json) | Compact target decode and re-encode, work, share-target ASERT, weak ratio steps | [04](../spec/04-difficulty.md) sections 1.6, 2.6, 4.8 | `difficulty_vector_*` in `p2poolv2_lib/src/pool_difficulty.rs` and `p2poolv2_lib/src/shares/weak.rs` |
| [coinbase.json](coinbase.json) | A complete Bitcoin Cash coinbase, its share commitment preimage and hash, its coinbase proof and merkle root; the coinbase limits a share may set, with the payees each pays directly | [06](../spec/06-coinbase-and-commitments.md) sections 12, 13 | `*_porting_vector` tests in `p2poolv2_lib/src/stratum/work/coinbase.rs`, `shares/share_commitment.rs`, `shares/coinbase_proof.rs`; `coinbase_limit_vector_*` in `shares/coinbase_limit/tests.rs` |
| [pplns.json](pplns.json) | Five share headers in, PPLNS weights, a payout-level draw and coinbase outputs out; the difficulty of a paying block at its limits | [07 sections 3.2, 13](../spec/07-pplns-accounting.md) | `test_bch_window_end_to_end_matches_the_porting_vector` and `test_block_difficulties_match_the_porting_vector` in `p2poolv2_lib/src/accounting/payout/sharechain_pplns/pplns_window.rs` |
| [message_spends.json](message_spends.json) | Share transactions signed as a line of text, accepted and refused, with their lines, their digests and the root height of each output they make; for share version 4, which no node asks for yet | [signed-lines.md](../../sharechain/signed-lines.md) | `p2poolv2_lib/src/shares/bch_message_spend/tests.rs`, `p2poolv2_lib/src/store/transaction_store/tests.rs` and `p2poolv2_cli/src/commands/bch_trade/line/tests.rs` |

Hashes are in display order where a field says so, and internal order
otherwise; each file's field notes say which.

What the vectors do not cover is listed in each section's "Open questions":
for example, the PPLNS vector uses an all-zero paying prev, so Bitcoin Cash
chain eligibility and payout-right trades are checked only against a
running reference node.
