# Adapter: a pool written in C or C++

> Beside a node: read [Before you start](#before-you-start). Native peer:
> the whole page, after the [spec sections](../README.md#milestones).
> [Find your page](../README.md#find-your-page).

Scope: where the share chain fits in a mining pool written in C or C++
that is not CKPool (for CKPool, see [ckpool.md](ckpool.md)). Every pool has
the same few components; this page names them, says which section of
[../spec](../spec) replaces or extends each, and lists the library choices
with their real status. It does not repeat the rules.

Reference symbols are at commit `5e6be0b6`; `lib/` stands for
`p2poolv2_lib/src/`.

## Before you start

- A modified fork, or a closed one, and how a pool keeps up when the
  share-chain rules change: [Keeping up with rule changes](../README.md#keeping-up-with-rule-changes)
  and [Private and modified forks](../README.md#private-and-modified-forks).
  Beside a node, a rule change is a node upgrade; your pool's code does not
  change.
- If the pool only needs its miners paid by the share chain, run a
  P2Poolv2 node beside it instead
  ([../README.md](../README.md#two-ways-to-join)). The pool then needs a
  Stratum V2 client with one channel per payout address, or a Job
  Declaration client ([../../miner-options.md](../../miner-options.md#stratum-v2),
  [../../bch-job-declaration.md](../../bch-job-declaration.md)), not the
  protocol. That client MUST implement the Stratum V2 extensions of its
  role: `0x0001` and `0x4D4D` on every Mining connection, `0x0002` when
  machines share a channel, and for Job Declaration `0x5052`, plus `0x4C54`
  in Full-Template mode
  ([../bch-sv2-extensions.md](../bch-sv2-extensions.md)).
- A native peer that serves Stratum V2, discloses merge-mined CashTokens to
  Stratum V1 miners, or takes templates from a Template Provider MUST
  implement the extensions of those roles too.
- Build the share chain peer first, to M0 and M1 of
  [../README.md](../README.md#milestones), before touching the pool.
- Check the license of everything you link. A GPL pool can link MIT and
  Apache-2.0 code; an MIT pool that links AGPL code is distributed under
  AGPL terms.

## The seams

| Pool component | What it does | With the share chain |
|---|---|---|
| Stratum front end | Connections, subscribe, authorize, notify, line limits | Unchanged. The login also carries the share address and options ([../../miner-options.md](../../miner-options.md#options)); each miner gets its own job. |
| Template source | `getblocktemplate` from BCHN, block notifications | Unchanged. Jobs are also rebuilt when the share chain tip changes. |
| Coinbase builder | scriptSig, extranonce space, outputs | Replaced by [06](../spec/06-coinbase-and-commitments.md), with values from [07](../spec/07-pplns-accounting.md). One coinb2 per miner, because the commitment covers the miner's payout address and share owner. |
| Submit path | Rebuild header, hash, compare to session difficulty, reject duplicates and stale work | Extended: sort into the tiers of [09](../spec/09-limits-and-anti-spam.md#1-two-kinds-of-share); a hash meeting the share or weak target becomes a share ([03](../spec/03-share-format.md), [04](../spec/04-difficulty.md)). Build it from the job's own share chain context, not the current tip. |
| Block submit | `submitblock` when the hash meets the network target | Kept. The block is also a share. Buffers hold a coinbase up to the limit in [09](../spec/09-limits-and-anti-spam.md#41-before-buffering-or-relaying-a-received-share). |
| Accounting and payouts | Balances, PPLNS or PPS, payment runs | Off. Miners are paid in the coinbase of every block the share chain finds ([07](../spec/07-pplns-accounting.md)); paying balances too pays twice. The pool fee is the share's fee field, capped at 10%. |
| Vardiff, bans, connection caps | Local policy | Unchanged ([09](../spec/09-limits-and-anti-spam.md#3-your-stratum-server-local-policy)). Cap session difficulty where the job pays: at the weak difficulty on a job at the minimum, else at the job's share difficulty. |
| New: share chain peer | | Transport, messages, sync, validation, fork choice, PPLNS window ([01](../spec/01-transport-and-handshake.md) to [08](../spec/08-sync-and-relay.md)), limits ([09](../spec/09-limits-and-anti-spam.md#4-peer-limits-what-a-compatible-peer-must-enforce)). |

The interface between the pool and the peer is small whatever the
language: a job request (template fields and miner inputs in, share chain
context and coinbase outputs out), a share hand-off (header, coinbase,
merkle branch, job context id), and a tip-changed event.

## 1. Libraries

| Need | Options | Status |
|---|---|---|
| libp2p: TCP, Noise, Yamux, Identify, Ping, Kademlia, request-response ([01](../spec/01-transport-and-handshake.md)) | [cpp-libp2p](https://github.com/libp2p/cpp-libp2p) | C++20, vcpkg, Apache-2.0 and MIT. Its tree has Noise, TLS, Yamux, mplex, TCP, QUIC, Identify, Ping, Kademlia and Gossipsub, but no generic request-response module; write that over streams. Its README is out of date (it lists only Plaintext and SECIO). Pulls in Boost, BoringSSL and protobuf. Check interoperability with a reference node before relying on it. |
| | [Pier-Two/c-libp2p](https://github.com/Pier-Two/c-libp2p) | C11, MIT, "still in active development" by its README, no release tags. Has TCP, QUIC, Noise, multistream-select, Yamux, mplex, Identify, Ping, Gossipsub; no Kademlia module was found. Check it against 01. |
| | A sidecar process using rust-libp2p, the library the reference node uses | Lowest risk. The pool talks to it over a local socket. |
| Node identity | ed25519, as the reference generates it (`lib/node/node_key.rs`) | Comes with the libp2p library; check that it verifies an ed25519 remote key. |
| SHA-256d | Any SHA-256: OpenSSL, libsodium, Bitcoin Core's `crypto/sha256.cpp` (MIT), the pool's own | Pools already have one. |
| secp256k1 | Needed to validate share transactions: the reference checks ECDSA and Bitcoin Cash Schnorr signatures (`lib/shares/bch_script.rs`, `verify_ecdsa`, `verify_schnorr`). Bitcoin Cash Schnorr is not BIP340 (`lib/shares/bch_schnorr.rs`). | Upstream `bitcoin-core/secp256k1` (MIT) has ECDSA and BIP340 only. BCHN's copy of libsecp256k1 has the Bitcoin Cash Schnorr module (`src/secp256k1/src/modules/schnorr`, named in `bch_schnorr.rs`). Whether your milestone needs it follows from [05](../spec/05-validation.md). |
| 128- and 256-bit integers | Bitcoin Core's `arith_uint256` (C++, MIT), GMP, `unsigned __int128` / `__int128`, or a small hand-written type | See section 2. |
| Consensus encoding | Bitcoin Core's `serialize.h` style (C++, MIT); Knuth (MIT); libbitcoin (AGPL-3.0, Bitcoin rather than Bitcoin Cash) | Little-endian integers and CompactSize ([02](../spec/02-wire-messages.md), [03](../spec/03-share-format.md)). A hand-written reader is short; see section 3 for what it must check. |

## 2. Integer arithmetic

No floating point anywhere in consensus code. A `double` difficulty, as
most pools use for vardiff and display, is fine for those and wrong for
shares.

- Targets are 256-bit. Compare a hash with a target as 256-bit integers.
- Exact work is `2^256 / (T + 1)` ([07](../spec/07-pplns-accounting.md)).
  `2^256` does not fit in 256 bits; Bitcoin Core's `GetBlockProof`
  computes the same value as `(~T / (T + 1)) + 1`.
- Sums of work over a PPLNS window pass 64 bits. Use the width 07 uses.
  `unsigned __int128` is a GCC and Clang extension; MSVC does not have it.
- Share ASERT ([04](../spec/04-difficulty.md)) is fixed-point. The
  reference computes it with signed 128-bit intermediates and an
  arithmetic right shift of a possibly negative 64-bit exponent
  (`lib/pool_difficulty.rs`, `asert_target_with_easy_clamp`). In C,
  right-shifting a negative signed integer is implementation-defined; C++20
  defines it as arithmetic. Signed overflow is undefined in both. Write the
  shifts so the result matches the reference on every compiler, and
  reproduce every vector in 04.
- Compact `nBits` encode and decode MUST round-trip as the reference does
  (sign bit, overflow, normalisation). Bitcoin Core's `SetCompact` and
  `GetCompact` are a known-good model.
- Payout splits use the integer division and remainder rules of 07,
  exactly.

## 3. Parsing untrusted peer messages

Every byte from a peer is hostile until checked. The limits are in
[09](../spec/09-limits-and-anti-spam.md#4-peer-limits-what-a-compatible-peer-must-enforce)
and [02](../spec/02-wire-messages.md).

- Check the message length from its header against the maximum (2,144 KiB)
  before allocating anything.
- For every CompactSize count, check it against the bytes left in the
  message and against the field's own cap (headers per batch, uncles,
  transactions) before `reserve`, `resize` or `malloc`. `count * size`
  can overflow `size_t`; check that too.
- Whether non-canonical CompactSize encodings are rejected is set by 02;
  follow it.
- Bound every per-peer and total queue (pending shares, fetches, weak
  share fills) at the values of 09, and evict as 09 says (pending shares:
  oldest first).
- No recursion on peer data, no unchecked `memcpy`, no fixed-size stack
  buffers sized for "normal" inputs. Coinbases can reach 1,000,000 bytes.
- Fuzz every decoder (libFuzzer or AFL++) under AddressSanitizer and
  UndefinedBehaviorSanitizer. Check the round-trip property of
  [../conformance.md](../conformance.md): re-encoding a decoded message
  gives the same bytes.
- Do not reuse the pool's local IPC readers for peer input; they usually
  trust their sender.

## 4. Threading

- Run the peer on its own event loop (Boost.Asio for cpp-libp2p, or the
  sidecar's runtime). Do not run it on the stratum threads.
- Give each job an immutable snapshot of the share chain context it was
  built from (reference-counted, never changed after creation). Submit
  threads read it without locks; a tip change makes a new snapshot.
- Hand shares from submit threads to the peer through a bounded queue.
  When the queue is full, the share is lost locally; that is better than
  blocking the stratum server.
- Keep one writer for the share store. Do not hold a lock across network
  I/O or an RPC to BCHN.
- A tip change posts an event to the job builder, which rebuilds jobs; the
  peer does not build jobs itself.

## 5. Testing against a reference node

Follow [../conformance.md](../conformance.md), one milestone at a time.

1. Reproduce the test vectors the reference's unit tests give
   ([What to copy](../for-agents.md#what-to-copy)): share target, nBits, band,
   weak ratio, message round trips. These find encoding and arithmetic
   bugs fastest.
2. Run a reference node on chipnet next to yours. Compare the best tip
   hash and height after every share.
3. Rebuild every received share's coinbase and compare it byte for byte.
4. Feed both nodes the same invalid shares and check both reject them the
   same way.
5. Only then mine through the pool on chipnet, and check the reference
   node accepts the shares and pays the pool's miners in its coinbases.
6. Run the M4 checks with the fuzzers and sanitizers on, and keep them in
   CI.
