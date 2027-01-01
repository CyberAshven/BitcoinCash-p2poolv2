# Conformance checklist

> Native peer: every milestone, in order. Beside a node: only
> [BCH SV2 extensions](#bch-sv2-extensions).
> [Find your page](README.md#find-your-page).

What an implementation of this specification checks at each milestone of
[README.md](README.md#milestones). Run every check against a reference
P2Poolv2 node on chipnet, built from the spec version you implement
(`sharechain-spec-N`, [README.md](README.md#spec-versions)). None of the
checks needs your source code: a closed-source port runs them the same way.

There is no automated conformance suite that drives a foreign node yet.
Reproduce the vectors in [vectors/](vectors/README.md) first: the reference
implementation's tests check every value in them, and they are the quickest
way to find an encoding or arithmetic bug.

## M0 Follower

- [ ] Opens a connection to a reference node and completes the Noise
      handshake with the protocol string of
      [01](spec/01-transport-and-handshake.md). A deliberately wrong rule
      tag or genesis prefix fails the handshake.
- [ ] Sends and answers the application `Handshake` message. On Bitcoin
      Cash it sends `HandshakeWithMessageVersion` (17) with its message
      version, reproduces the handshake vector of that version
      (`handshake_message_version_1_height_42_tip_h5` or
      `handshake_message_version_3_height_42_tip_h5`), sends each peer only
      the messages of that peer's version, and keeps peering with a peer that
      gives a newer version ([02](spec/02-wire-messages.md) section 6.9a).
- [ ] Encodes and decodes every message of [02](spec/02-wire-messages.md)
      in its message version, and reproduces their test vectors in section
      11. Every message it
      sends is in canonical form (02 section 9); re-encoding a canonical
      message gives the same bytes. The reference decoder also accepts some
      non-canonical input, which does not round-trip.
- [ ] Rejects a message whose length header exceeds the maximum without
      allocating it.
- [ ] Rejects a frame whose payload has bytes left over after the message
      (02 section 2, step 6).
- [ ] Syncs share headers from genesis with `GetShareHeaders`, then the
      share blocks ([08](spec/08-sync-and-relay.md)).
- [ ] Computes every share hash exactly as the reference node
      ([03](spec/03-share-format.md)).
- [ ] Checks every share's proof of work against its declared target.
- [ ] After sync, its candidate tip's height and chain work, and its
      mining base, equal the reference node's, and stay equal for at least
      100 new shares. Equal-work tips may differ by hash until a later share
      breaks the tie ([05](spec/05-validation.md), Open questions).

## M1 Validator

- [ ] Reproduces every ASERT, band and weak target vector in
      [04](spec/04-difficulty.md), including compact nBits round trips.
- [ ] Applies every rule of [05](spec/05-validation.md) in order, with the
      same outcome (drop, disconnect, mark invalid) as the reference node.
- [ ] Builds the PPLNS window of [07](spec/07-pplns-accounting.md) for
      every share and gets the same payout weights.
- [ ] Rebuilds each received share's coinbase
      ([06](spec/06-coinbase-and-commitments.md)) and gets the exact bytes
      in the share.
- [ ] Verifies each share's commitment and coinbase proof.
- [ ] Given the same crafted invalid shares as a reference node (target too
      easy, outside the band, wrong timestamp, too many uncles, wrong output
      order, wrong commitment, oversized coinbase), rejects each one.
- [ ] Accepts and refuses the transactions of
      [vectors/message_spends.json](vectors/message_spends.json) as the file
      says: those signed as a line from share version 4 on and not before, the
      `ordinary` one in a share of any version. Gets the root height of every
      output that an accepted or ordinary one makes
      ([05](spec/05-validation.md) V16 and section 7.4.1).
- [ ] Chooses the same tip as the reference node, compared as above,
      through at least one share chain reorganisation.

## M2 Producer

- [ ] Builds a coinbase for its own miner that a reference node accepts.
- [ ] Turns only submissions meeting the share target into shares
      ([09](spec/09-limits-and-anti-spam.md#1-two-kinds-of-share)); stratum
      shares never leave the pool.
- [ ] Relays a new share once, and its shares appear on the reference
      node's chain.
- [ ] Its miners appear, with the right weights, in the coinbase outputs of
      later shares made by the reference node.
- [ ] A Bitcoin Cash block found through it pays the PPLNS window and is
      accepted by BCHN.
- [ ] Rebuilds jobs when the share chain tip changes.
- [ ] Pool fee and donation, if any, stay within the caps of
      [07](spec/07-pplns-accounting.md).

## M3 Weak shares

- [ ] Produces weak shares on jobs at the minimum share difficulty, and the
      reference node accepts and credits them.
- [ ] Carries weak shares in its own shares, with the right weak root and
      count.
- [ ] Fetches and fills weak shares as in [08](spec/08-sync-and-relay.md).
- [ ] Applies the weak target controller of [04](spec/04-difficulty.md)
      with the same result as the reference node.

## M4 Hardened

- [ ] Enforces every limit in
      [09](spec/09-limits-and-anti-spam.md#4-peer-limits-what-a-compatible-peer-must-enforce):
      message sizes, counts, buffers, in-flight requests, rate limits.
- [ ] Disconnects peers in the cases section 09 lists, and only those.
- [ ] Keeps running under a peer that floods valid-looking but invalid
      shares, unknown-parent shares, oversized messages and slow reads.
- [ ] Runs on chipnet for a week next to a reference node without
      diverging.

## Out-of-band payloads (optional)

For a port that gives message version 3. One that stays on version 1 skips
this and loses no share.

- [ ] Reproduces the `out_of_band_` frames of
      [vectors/wire.json](vectors/wire.json), and the signed bytes, digest
      and key hash of each claim in
      [vectors/out_of_band.json](vectors/out_of_band.json); refuses every
      entry of both that must fail ([02](spec/02-wire-messages.md) section
      6.16).
- [ ] Without the service behind them, still answers these messages as 02
      section 6.16 says.
- [ ] Offers its peers only payloads it holds and checked itself, with a
      block proposal on its Bitcoin Cash node
      ([08](spec/08-sync-and-relay.md) section 12a).
- [ ] A note its own node signs with a share key that found shares in the
      last week brings its payload into the reference node's templates, and
      the other way round.
- [ ] Goes on exchanging shares with a peer that sends a bad note or bytes
      that are not the payload's.

## BCH SV2 extensions

All five Stratum V2 extensions (`0x0001`, `0x0002`, `0x4D4D`, `0x4C54`,
`0x5052`) are mandatory for every role that
[bch-sv2-extensions.md](bch-sv2-extensions.md#who-must-implement-what)
names, whatever milestone the share chain work has reached. Run the
`0x4D4D` checks against a reference node that merge-mines at least one
token on chipnet or regtest (`[stratum] merge_mining_tokens`).

Mining channel client (role A: pool, proxy or translator):

- [ ] Sends `RequestExtensions` after `SetupConnection.Success` and before
      the first channel message, listing `0x4D4D` and `0x4C54`, and
      `0x0002` when machines share an extended channel; the reference node
      grants them all.
- [ ] Rebuilds a coinbase suffix past 65,535 bytes from
      `NewExtendedMiningJob.CoinbaseSuffix` chunks followed by the core
      suffix, and drops partial chunks when `SetNewPrevHash` or another
      job arrives first.
- [ ] Takes each `JobLeaves`, checks before hashing that every leaf pays
      the miner's payout script (`HASH256`) with only the agreed donation
      and fee as its split, and that the leaves rebuild output 0's root;
      passes the leaves on to the miner (as `JobLeaves` again, or as
      `pickaxe.merge_leaves` to a Stratum V1 miner that asked for
      `pickaxe-merge`).
- [ ] Takes each `WinProof` and delivers it to the miner whose share won.
- [ ] With `0x0002`, ends each `SubmitSharesExtended` with the worker-name
      TLV, and the reference node's `/miners` lists each name.

Job Declaration client (role A):

- [ ] Sends `RequestExtensions` right after `SetupConnection.Success`
      listing `0x5052` and `0x4C54`, in either mode, and gets both granted
      by a reference node.
- [ ] Rebuilds payout outputs past 65,535 bytes from `0x5052`
      `PayoutOutputs.Chunk` and `0x4C54` `0x0A` chunks, and sends them on
      in `SetCustomMiningJob.CoinbaseOutputs` (and, in Full-Template,
      `DeclareMiningJob.CoinbaseSuffix`) chunks.
- [ ] On `SetupConnection.Error` `unsupported-feature-flags` with
      `flags = 0x00000001`, opens a new connection in Full-Template mode
      and sends no second `SetupConnection` on the refused one.
- [ ] Builds each declared coinbase from `RequestPayoutOutputs.Success`
      alone: outputs and order, version, sequence, lock time, and
      `coinbase_prefix` directly before the extranonce. The reference node
      installs the job, and the miner appears in its later coinbases.
- [ ] On `PayoutOutputsStale` keeps hashing, allocates a new token and asks
      again; does not fail over on `stale-payout-outputs`.
- [ ] Checks the last output against the share commitment it computes
      locally, and compares a `VerifyPayoutOutputs` answer from a second
      reference node byte for byte.
- [ ] Full-Template: declares a chipnet or regtest template of more than
      65,535 transactions with `DeclareMiningJob.Transactions` pages,
      answers `ProvideMissingTransactions.Positions` with partial replies,
      and the reference node installs the job.

- [ ] Full-Template with a token root at output 0: carries its leaves as
      one canonical `CTMD` in `DeclareMiningJob.excess_data`, and the
      reference node accepts the declaration.

Native peer serving mining channels (role B):

- [ ] Answers `RequestExtensions` as the reference node does: grants
      `0x4D4D` on any connection with mining channels, `0x0002` only before
      the first channel message, and `RequestExtensions.Error` only when it
      grants nothing; closes a connection that asks before
      `SetupConnection`.
- [ ] On a node that merge-mines tokens, sends `JobLeaves` after each job
      that commits a root and `WinProof` after each winning share, on the
      channel bit, byte for byte as the reference node for the same job.
- [ ] Serving Stratum V1 too: answers `pickaxe-merge` in
      `mining.configure` (`true` only when it merge-mines tokens) and sends
      `pickaxe.merge_leaves` and `pickaxe.merge_proof`.
- [ ] Credits each worker-name TLV to its name, and a share without one to
      the channel's own worker; closes the connection on a name byte
      outside printable ASCII.
- [ ] Grants `0x4C54`, sends `NewExtendedMiningJob.CoinbaseSuffix` chunks
      to extended channels whose suffix passes 65,535 bytes, takes
      `SetCustomMiningJob.CoinbaseOutputs` chunks, and refuses a connection
      that sets its own jobs without `0x4C54`.

Native peer serving Job Declaration (role B):

- [ ] Grants `0x5052` to every Job Declaration connection that asks while
      it serves mining, and `0x4C54` in both modes; refuses a connection
      that does not ask for `0x4C54` with `RequestExtensions.Error`
      requiring it, and closes it.
- [ ] Sends `0x5052` `PayoutOutputs.Chunk` and `0x4C54` `0x0A` chunks for
      outputs past 65,535 bytes when `0x4C54` is granted, and
      `payout-outputs-too-large` without it.
- [ ] Follows the CHIP-2026-12 Chunking Rules for `0x01` and `0x05`:
      closes on an empty chunk, a sequence past its cap, a rebuilt size
      past `max_coinbase_size`, a chunk after its `DeclareMiningJob`, and a
      ninth open `request_id`.
- [ ] For the same token, identity and template, its
      `RequestPayoutOutputs.Success` and `VerifyPayoutOutputs.Success`
      payloads equal a reference node's byte for byte, and each answers the
      other's `VerifyPayoutOutputs` with the same bytes.
- [ ] Sends `PayoutOutputsStale` when its anchor share or Bitcoin Cash tip
      changes, and answers every error code of the full specification in
      the same cases as the reference node.
- [ ] Takes a declaration of more than 65,535 transactions and asks for
      missing positions with `0x02` once they pass a `U16`.
- [ ] Refuses declared `CTMD` leaves that are missing, trailing, do not
      rebuild output 0's root, or do not pay the channel's miner with the
      job's split, with the reference node's error code.

Template Distribution client (any role):

- [ ] Asks a Template Provider for `0x4C54` before
      `CoinbaseOutputConstraints`; after a bounded wait without an answer,
      or on a refusal, fails the connection with an error that names
      `0x4C54`, and logs the provider's address and its answer.
- [ ] Checks every `TemplateLimits` (`0x09`) and uses its bounds; closes on
      a zero limit, inconsistent limits, a `template_id` that is not the
      latest, or a `0x09` after the push started.
- [ ] Sends a winning coinbase past 65,535 bytes in
      `SubmitSolution.CoinbaseTx` chunks before `SubmitSolution`.
- [ ] In push mode, rebuilds full and delta templates, checks each list
      against `NewTemplate.merkle_path`, and on a mismatch drops the list
      and reconnects.
