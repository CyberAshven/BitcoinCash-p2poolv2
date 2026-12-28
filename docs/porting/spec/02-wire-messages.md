# 02 Wire messages

> Native peer only: section 02 of 09.
> Previous: [01 Transport and handshake](01-transport-and-handshake.md).
> Next: [03 Share format](03-share-format.md).
> Running a node beside your pool? You do not need this page:
> [Find your page](../README.md#find-your-page).

Scope: the bytes on a request-response stream between two Bitcoin Cash
share chain nodes. This covers the frame around each message, the
encoding rules, every message type with its discriminant and byte layout,
which message answers which, the size and count limits checked while
decoding, and what a node does with a frame it cannot decode. The stream
itself and the protocol string that selects it are in
[01](01-transport-and-handshake.md). The share header, share block, weak
share and share transaction inside these messages are in
[03](03-share-format.md); when each message is sent is in
[08](08-sync-and-relay.md).

Source of truth: commit `1c4d225c` (branch `alpha`). All paths are relative
to the repository root; `lib/` stands for `p2poolv2_lib/src/`.

## 1. Encoding

Messages use Bitcoin consensus encoding, as implemented by rust-bitcoin
0.32 (`Encodable` and `Decodable`; `lib/node/messages.rs:136`, "P2P network
messages, encoded using bitcoin consensus_encode"). It is not bincode,
protobuf or JSON. The `serde` derive on `GetData`
(`lib/node/messages.rs:1240`) is for the local API and never reaches the
wire.

| Type in this section | Encoding |
|---|---|
| u8, u16, u32, u64 | Fixed width, little-endian |
| CompactSize | Bitcoin's variable-length integer: 1 byte below `0xfd`, else `0xfd` + u16, `0xfe` + u32, `0xff` + u64, all little-endian. The shortest form is required: rust-bitcoin rejects a longer one (`NonMinimalVarInt`) |
| Hash | 32 bytes in internal byte order (the reverse of the display order explorers show) |
| Flag | 1 byte. Senders write `0x00` or `0x01`. The reference decoder reads any non-zero byte as true (rust-bitcoin `read_bool`) |
| Presence byte | 1 byte, exactly `0x00` (absent) or `0x01` (present); any other value is a decoding error (`decode_optional_blockhash`, `lib/node/messages.rs:275`-`285`) |
| BCH header | The 80-byte Bitcoin Cash block header |
| Transaction | Bitcoin Cash transaction serialization: version, inputs, outputs, lock time, no witness data |
| List of X | CompactSize count, then each X |

A sender MUST write every CompactSize in its shortest form and every flag as
`0x00` or `0x01`. A transaction MUST be written without the BIP144 witness
marker; the reference decoder (rust-bitcoin `Transaction` decoding) would
accept the witness form, but Bitcoin Cash has none.

## 2. Framing

Each request and each response is one frame. A stream carries exactly one
frame in each direction ([01](01-transport-and-handshake.md), section 5).

| Offset | Size | Type | Field |
|---|---|---|---|
| 0 | 4 | u32 LE | `payload_len`: length of the payload in bytes |
| 4 | 4 | bytes | `checksum`: the first 4 bytes of SHA-256d (SHA-256 applied twice) of the payload |
| 8 | `payload_len` | bytes | Payload: one message, section 4 onwards |

There is no network magic and no command string; the first payload byte is
the message discriminant. Built by `RawMessage::new_with_version` and its
encoder (`lib/node/messages.rs:323`-`341`, `:1127`-`1137`); read by
`ConsensusCodec::read_message`
(`lib/node/behaviour/request_response.rs:298`-`355`).

A receiver MUST, in this order:

1. Read the 8-byte header.
2. Refuse the frame if `payload_len` exceeds `MAX_P2P_MESSAGE_SIZE`,
   2,195,456 bytes (2,144 KiB), before allocating or reading the payload
   (`lib/node/messages.rs:39`; check at
   `lib/node/behaviour/request_response.rs:323`-`328`).
3. Read exactly `payload_len` bytes.
4. Refuse the frame if the checksum does not match
   (`lib/node/behaviour/request_response.rs:335`-`342`).
5. Decode the payload as in this section, refusing it on any decoding error
   or failed decoding check (`:345`-`346`).
6. Refuse the frame if any payload byte is left over after the message
   (`:347`-`352`).

A sender MUST NOT send a frame whose payload is larger than
`MAX_P2P_MESSAGE_SIZE`. The reference encoder does not check this on send
(`ConsensusCodec::write_message`, `:359`-`374`); its messages stay under
the limit by construction (section 10).

A sender MUST NOT add bytes after the message. A receiver MUST refuse a
payload with bytes left over (step 6), so each message has exactly one
accepted encoding. `RawMessage`'s decoder refuses it too
(`lib/node/messages.rs:1166`-`1172`). Before upstream P2Poolv2 #864 the
reference decoder ignored such bytes; it never sent any.

### 2.1 Failure handling

| Failure | Reference behaviour | Source |
|---|---|---|
| Inbound request: oversize length, short read, bad checksum, decoding error or bytes left over | The stream is dropped with no response. The failure is counted and logged. The peer stays connected | libp2p-request-response 0.30.0 `on_fully_negotiated_inbound`; `RequestResponseEvent::InboundFailure`, `lib/node/request_response_handler/mod.rs:223`-`234` |
| Outbound request: the response fails the same checks | The request fails. The failure is counted and logged. The peer stays connected; retries are up to the caller ([08](08-sync-and-relay.md)) | `RequestResponseEvent::OutboundFailure`, `lib/node/request_response_handler/mod.rs:210`-`222` |
| A request that decodes, but its handler fails (for example a share failing the checks of [09](09-limits-and-anti-spam.md), section 4.1) | The peer is disconnected | `run_peer_service`, `lib/service/mod.rs:133`-`138` |

A compatible peer MUST NOT treat a frame it cannot decode as a valid
message. It MAY disconnect the sender; the reference node does not.

## 3. Protocol version

Bitcoin Cash nodes negotiate request-response version 1.1.0 only
([01](01-transport-and-handshake.md), section 2.5). The version changes only
the layout of `GetShareHeaders` (`Message::consensus_encode_with_version`,
`lib/node/messages.rs:908`-`916`). A compatible peer MUST encode and decode
`GetShareHeaders` in its 1.1.0 layout (section 6.3). The 1.0.0 layout, which
leaves out the resume point, is used only between Bitcoin nodes.

## 4. Message discriminants

The payload's first byte selects the message (`message_discriminants`,
`lib/node/messages.rs:49`-`88`). A byte not in this table is a decoding
error (`lib/node/messages.rs:1106`, "Invalid Message discriminant").

| Value | Message | Kind | The reference node answers it with | The reference node sends it |
|---|---|---|---|---|
| 0 | `Inventory` | Request; also the response to `GetShareBlocks` | `Ack` | Weak share hashes only |
| 1 | `NotFound` | Response to `GetData` | `Ack`, when one is sent as a request (section 7) | Yes |
| 2 | `GetShareHeaders` | Request | `ShareHeaders` (4) or `ShareHeadersWithBch` (10) | Yes |
| 3 | `GetShareBlocks` | Request | `Inventory` with block hashes | No |
| 4 | `ShareHeaders` | Response to `GetShareHeaders` | | Yes |
| 5 | `ShareBlock` | Request (relay) or response to `GetData` | `Ack` | Yes |
| 6 | `GetData` | Request | `ShareBlock`, `ShareBlockWithBch`, `WeakShare` or `NotFound` | Yes |
| 7 | `Transaction` | Request | `Ack` | Yes |
| 8 | `Handshake` | Request | `Ack` | Yes |
| 9 | `Ack` | Response | | Yes |
| 10 | `ShareHeadersWithBch` | Response to `GetShareHeaders` | | Yes |
| 11 | `ShareBlockWithBch` | Request (relay) or response to `GetData` | `Ack` | Yes |
| 12 | `WeakShare` | Request (push) or response to `GetData` | `Ack` | Yes |
| 13 | `ShareWithWeakHashes` | Request | `Ack` | Yes |
| 14 | `GetCarriedWeakShares` | Request | `CarriedWeakShares` | Yes |
| 15 | `CarriedWeakShares` | Response to `GetCarriedWeakShares` | | Yes |
| 16 | `ShareWithoutPayouts` | Request | `Ack` | Yes |
| 17 | `HandshakeWithMessageVersion` | Request | `Ack` | Yes: a Bitcoin Cash node's only handshake |
| 18 | `OutOfBand` | Request or response, by its kind (section 6.16) | `OutOfBand`, or `Ack` for a kind that asks for nothing | To a peer on message version 2 or newer, while it runs the out-of-band service |

Values 10 and 11 are the same messages as 4 and 5 with carried Bitcoin Cash
headers in front; a sender uses them only when it carries at least one
header (`lib/node/messages.rs:941`-`962`).

## 5. Shared fields

### 5.1 `GetData` body

| Offset | Size | Type | Field |
|---|---|---|---|
| 0 | 1 | u8 | Kind: 0 share block, 1 transaction id, 2 weak share |
| 1 | 32 | Hash | Share hash (kind 0), txid (kind 1), or the weak share's proof-of-work hash (kind 2) |

Any other kind is a decoding error (`getdata_discriminants`,
`lib/node/messages.rs:129`-`134`; decoder `:1270`-`1280`). The proof-of-work
hash of a weak share is the hash of the Bitcoin Cash header it carries
(`WeakShare::pow_hash`, `lib/shares/weak.rs:362`).

### 5.2 `Inventory` body

| Offset | Size | Type | Field |
|---|---|---|---|
| 0 | 1 | u8 | Kind: 0 share hashes, 1 transaction ids, 2 weak share proof-of-work hashes |
| 1 | var | List of Hash | The hashes |

Any other kind is a decoding error (`inventory_discriminants`,
`lib/node/messages.rs:121`-`126`; decoder `:1217`-`1235`). No count limit
applies at decoding beyond the frame size. A receiver of kind 2 uses at
most the first 640 hashes (`WEAK_CAP`; `forward_weak_share_hashes`,
`lib/node/p2p_message_handlers/receivers/inventory.rs:74`-`79`).

### 5.3 Carried Bitcoin Cash headers

Some messages start with the Bitcoin Cash headers a receiver needs to place
the Bitcoin Cash previous blocks of the shares and of the weak shares in
their bodies, oldest first (`shares::bch_carried_headers`;
[08](08-sync-and-relay.md)).

| Form | Layout | Count allowed | Source |
|---|---|---|---|
| Required list (discriminants 10, 11) | CompactSize n, then n BCH headers | 1 to 128 | `decode_bch_headers`, `lib/node/messages.rs:860`-`872` |
| Optional list (discriminants 13, 16) | CompactSize n, then n BCH headers | 0 to 128 | `decode_optional_bch_headers`, `lib/node/messages.rs:877`-`889` |

The count is checked before any header is read. 128 is
`MAX_CARRIED_BCH_HEADERS` (`lib/shares/bch_carried_headers.rs:58`). A
reference sender also keeps a share's message within the payload size
(section 10): the largest Bitcoin Cash share carries at most 88 headers
(`carried_header_room`, `lib/node/messages.rs:1290`).

### 5.4 Share block, share header, weak share

`ShareBlock`, `ShareHeader` and `WeakShare` are encoded as in
[03](03-share-format.md) (`ShareBlock` encoder and decoder,
`lib/shares/share_block/mod.rs:902`-`1011`). Two parts of that encoding
matter for the messages below:

- A share header can be written without the 32-byte merkle root of the
  Bitcoin Cash header it embeds, the field between that header's previous
  block hash and its time (`ShareHeader::consensus_encode_with`,
  `lib/shares/share_block/mod.rs:408`, `:436`). Only `ShareHeaders` uses
  this form (section 6.5).
- A Bitcoin Cash share body ends with its weak shares: CompactSize n (at
  most 640), then n weak shares. When n is 0 and the header commits weak
  shares (`weak_count` above 0), one more byte follows: `0x00` when the
  body leaves them out (a share relayed with weak hashes), `0x01` when
  their pruned form follows. Any other byte is a decoding error
  (`WEAK_SHARES_LEFT_OUT`, `WEAK_SHARES_PRUNED`,
  `lib/shares/share_block/mod.rs:929`-`939`, `:945`-`950`, `:992`-`999`).

## 6. Messages

Offsets are from the start of the payload. "var" marks a field whose size
depends on its content; the offsets after it shift accordingly.

### 6.1 `Inventory` (0)

| Offset | Size | Type | Field |
|---|---|---|---|
| 0 | 1 | u8 | `0x00` |
| 1 | var | Inventory body | Section 5.2 |

The reference node answers `Ack`. On share hashes it asks for headers of
those it lacks; on weak share hashes it fetches the ones it lacks; it
ignores transaction ids (`handle_inventory`,
`lib/node/p2p_message_handlers/receivers/inventory.rs:31`). It sends only
the weak share kind.

### 6.2 `NotFound` (1)

| Offset | Size | Type | Field |
|---|---|---|---|
| 0 | 1 | u8 | `0x01` |
| 1 | 33 | `GetData` body | The item asked for and not held (section 5.1) |

The answer to a `GetData` for a share or weak share the responder does not
hold, and to every `GetData` for a transaction id (`handle_getdata_block`,
`handle_getdata_txid`, `handle_getdata_weak_share`,
`lib/node/p2p_message_handlers/receivers/getdata.rs:27`, `:64`, `:91`).

### 6.3 `GetShareHeaders` (2)

| Offset | Size | Type | Field |
|---|---|---|---|
| 0 | 1 | u8 | `0x02` |
| 1 | var | List of Hash | `locator`: share hashes, newest first |
| var | 32 | Hash | `stop`: last hash to serve; all zeros for none |
| var | 1 | Presence byte | `resume_after` present |
| var | 0 or 32 | Hash | `resume_after`: the last header the requester received, when present |

Source: `GetShareHeaders::consensus_encode_with_version` and its decoder
(`lib/node/messages.rs:223`-`255`). Under 1.0.0 the presence byte and hash
are absent. The locator has no count limit at decoding beyond the frame
size. The answer is `ShareHeaders` or `ShareHeadersWithBch`, with at most
`MAX_HEADERS_IN_RESPONSE` (600) headers on 1.1.0 (`handle_getheaders`,
`lib/node/p2p_message_handlers/receivers/getheaders.rs:31`;
`lib/node/p2p_message_handlers/mod.rs:55`). The answer can have no headers.
How a server walks the locator and pages is in [08](08-sync-and-relay.md).

### 6.4 `GetShareBlocks` (3)

| Offset | Size | Type | Field |
|---|---|---|---|
| 0 | 1 | u8 | `0x03` |
| 1 | var | List of Hash | Locator |
| var | 32 | Hash | Stop hash |

The reference node answers with `Inventory` of kind 0 holding at most 500
share hashes (`MAX_BLOCKS`, `handle_getblocks`,
`lib/node/p2p_message_handlers/receivers/getblocks.rs:18`, `:24`). It never
sends this request, and it ignores an `Inventory` that arrives as a
response (`handle_response`, `lib/node/p2p_message_handlers/mod.rs:494`).

### 6.5 `ShareHeaders` (4) and `ShareHeadersWithBch` (10)

| Offset | Size | Type | Field |
|---|---|---|---|
| 0 | 1 | u8 | `0x04`, or `0x0a` when Bitcoin Cash headers are carried |
| 1 | var | Required BCH header list | Only with `0x0a` (section 5.3) |
| var | var | Share header batch | Below |

The share header batch (`ShareHeaderBatch`, encoder and decoder
`lib/node/messages.rs:500`-`592`):

| Field | Size | Type | Notes |
|---|---|---|---|
| `branch_count` | var | CompactSize | At most 620 |
| For each branch: `node_count` | var | CompactSize | At most 32 (`MAX_COINBASE_MERKLE_BRANCH_LENGTH`) |
| For each branch: nodes | 32 each | Hash | The coinbase merkle branch |
| `header_count` | var | CompactSize | At most 620 |
| For each header: `branch_index` | 2 | u16 LE | Index into the branch table; MUST be below `branch_count` |
| For each header: `has_root` | 1 | Flag | 0: the header's Bitcoin Cash merkle root is left out and derived; non-zero: it is included |
| For each header: header | var | Share header | [03](03-share-format.md), without the 32-byte merkle root when `has_root` is 0 |

620 is `MAX_SHARE_HEADER_BATCH_LENGTH`, `MAX_HEADERS_IN_RESPONSE` (600)
plus `MAX_BLOCKS_PER_HEIGHT` (20) (`lib/node/messages.rs:44`-`45`;
`lib/store/dag_store.rs:45`). Both counts are checked before anything is
allocated (`lib/node/messages.rs:531`-`556`).

Each header's branch is the coinbase merkle branch its coinbase proof is
checked against ([06](06-coinbase-and-commitments.md)). Shares mined on one
block template share a branch, which the table carries once.

Encoder rules (`ShareHeaderBatch::from_headers_with_branches`,
`lib/node/messages.rs:428`-`453`; encoder `:500`-`521`):

- Branches are listed in the order each first appears among the headers,
  each distinct branch once.
- `has_root` is 0, and the merkle root left out, exactly when the merkle
  root derived from the header's coinbase proof and its branch
  ([06](06-coinbase-and-commitments.md)) equals the header's merkle root.
  Otherwise `has_root` is 1 and the root is written. For every share but
  genesis the root is derivable.

Decoder rules (`lib/node/messages.rs:558`-`578`):

- A `branch_index` not below `branch_count` is a decoding error.
- With `has_root` 0, the receiver derives the merkle root from the coinbase
  proof and the branch and puts it in the header; a failed derivation is a
  decoding error. A sender that forges the proof makes the receiver derive
  a different root, so the embedded header then fails its proof-of-work
  check (`test_share_header_batch_forged_proof_derives_a_different_root`,
  `lib/node/messages/tests.rs:1087`).
- The share header decoder applies its own limits, for example at most 3
  uncles and at most 640 weak shares ([03](03-share-format.md);
  `lib/shares/share_block/mod.rs:460`-`530`).

### 6.6 `ShareBlock` (5) and `ShareBlockWithBch` (11)

| Offset | Size | Type | Field |
|---|---|---|---|
| 0 | 1 | u8 | `0x05`, or `0x0b` when Bitcoin Cash headers are carried |
| 1 | var | Required BCH header list | Only with `0x0b` (section 5.3) |
| var | var | Share block | [03](03-share-format.md), whole |

As a request this relays a new share; the reference node answers `Ack`
before it handles the share (`handle_request`,
`lib/node/p2p_message_handlers/mod.rs:159`-`197`). As the answer to
`GetData` kind 0 it carries the share asked for, with every coinbase output
and its weak shares whole, except that a body below the payout depth whose
weak shares the server has pruned carries their summary instead
(`handle_getdata_block`,
`lib/node/p2p_message_handlers/receivers/getdata.rs:27`;
`lib/store/share_store.rs:408`). A receiver MUST accept both forms.

### 6.7 `GetData` (6)

| Offset | Size | Type | Field |
|---|---|---|---|
| 0 | 1 | u8 | `0x06` |
| 1 | 33 | `GetData` body | Section 5.1 |

Answers: kind 0 with `ShareBlock`/`ShareBlockWithBch` or `NotFound`; kind 2
with `WeakShare` or `NotFound`. Kind 1 always gets `NotFound` of kind 1 from
the reference node: share transactions are pushed, never served by id
(section 7).

### 6.8 `Transaction` (7)

| Offset | Size | Type | Field |
|---|---|---|---|
| 0 | 1 | u8 | `0x07` |
| 1 | var | Transaction | A share transaction ([03](03-share-format.md)) |

The reference node answers `Ack`, then offers the transaction to its share
transaction pool; a refusal is not held against the peer
(`handle_share_transaction`, `lib/node/p2p_message_handlers/mod.rs:343`).

### 6.9 `Handshake` (8)

| Offset | Size | Type | Field |
|---|---|---|---|
| 0 | 1 | u8 | `0x08` |
| 1 | 4 | u32 LE | `tip_height`: height of the sender's confirmed tip |
| 5 | 32 | Hash | `tip_hash`: hash of the sender's confirmed tip |

37 bytes in all (`HandshakeData` in `lib/node/messages.rs`; encoder and
decoder under `HANDSHAKE`). Answered with `Ack`. Its use is in
[01](01-transport-and-handshake.md), section 6. A Bitcoin Cash node sends
`HandshakeWithMessageVersion` (17) instead and reads both; type 8 stays for
Bitcoin nodes, whose handshake is upstream's.

### 6.9a `HandshakeWithMessageVersion` (17)

| Offset | Size | Type | Field |
|---|---|---|---|
| 0 | 1 | u8 | `0x11` |
| 1 | 4 | u32 LE | `tip_height`: height of the sender's confirmed tip |
| 5 | 32 | Hash | `tip_hash`: hash of the sender's confirmed tip |
| 37 | 4 | u32 LE | `message_version`: the newest message version the sender reads and sends |

41 bytes in all (`HANDSHAKE_WITH_MESSAGE_VERSION` in `lib/node/messages.rs`;
`HandshakeData::message_version`). Answered with `Ack`. The layout is fixed
for good: a later message version changes the value, never the layout.

| Message version | Messages |
|---|---|
| 1 | Types 0 to 17 of this section, `GetShareHeaders` in its 1.1.0 layout |
| 2 (`BCH_MESSAGE_VERSION`) | Version 1 and type 18, `OutOfBand` (section 6.16) |

Everything the share chain needs is in version 1. A port MAY give version 1
in its handshake and leave type 18 out: it is then never sent one, and
misses no share, weak share or share transaction.

The rules that let nodes on different message versions keep peering:

- A node MUST send a message added in version `n` only to a peer whose
  handshake gave a version of at least `n`. Until a peer's handshake
  arrives, it MUST treat the peer as `BCH_MIN_MESSAGE_VERSION`.
- A node MUST keep reading the messages of every version from
  `BCH_MIN_MESSAGE_VERSION` to its own.
- A node disconnects a peer whose handshake gives a version below
  `BCH_MIN_MESSAGE_VERSION` (1 today), after the `Ack`
  (`handle_handshake`, `lib/node/p2p_message_handlers/receivers/handshake.rs`).
  A peer giving a newer version than its own keeps peering.

Before message versions, the protocol string named the messages
(`weak-by-hash/without-payouts/headers-resume`) and each message change was
a flag day; [01](01-transport-and-handshake.md) section 2.4 has the segment
that replaced it.

### 6.10 `Ack` (9)

| Offset | Size | Type | Field |
|---|---|---|---|
| 0 | 1 | u8 | `0x09` |

One byte. The response to every request that has no answer of its own
(`Message::Ack`, `lib/node/messages.rs:179`-`185`).

### 6.11 `WeakShare` (12)

| Offset | Size | Type | Field |
|---|---|---|---|
| 0 | 1 | u8 | `0x0c` |
| 1 | var | Weak share | [03](03-share-format.md) |

As a request it pushes a checked weak share; the reference node answers
`Ack` and queues it for its weak share worker (`handle_weak_share`,
`lib/node/p2p_message_handlers/mod.rs:376`). As the answer to `GetData`
kind 2 it carries the weak share asked for.

### 6.12 `ShareWithWeakHashes` (13)

| Offset | Size | Type | Field |
|---|---|---|---|
| 0 | 1 | u8 | `0x0d` |
| 1 | var | Optional BCH header list | Section 5.3, always present, count may be 0 |
| var | var | Share block | [03](03-share-format.md), with a weak share count of 0 and, when the header's `weak_count` is above 0, the byte `0x00` (section 5.4) |
| var | var | List of Hash | `weak_hashes`: proof-of-work hashes of every weak share the share carries, in the order carried; at most 640 |
| var | var | CompactSize | `prefilled` count, at most 640 |
| var | var | Weak shares | `prefilled`: some of those weak shares whole, in the order carried |

Encoder `lib/node/messages.rs:677`-`687`, `:990`-`995`; decoder
`:689`-`703`, `:1082`-`1088`. Decoding fails when the share block carries
weak shares or their pruned form, or when either count exceeds `WEAK_CAP`
(640, `lib/shares/weak.rs:92`); counts are checked before anything is
allocated (`decode_weak_hashes`, `decode_whole_weak_shares`,
`lib/node/messages.rs:831`-`843`, `:894`-`906`).

After decoding, the reference node also requires that the list has exactly
the header's `weak_count` hashes, none twice, and that every prefilled weak
share is listed and appears once (`check_weak_hashes_listed`,
`lib/node/p2p_message_handlers/receivers/share_with_weak_hashes.rs:264`).
Filling the list is in [08](08-sync-and-relay.md). Answered with `Ack`.

### 6.13 `GetCarriedWeakShares` (14)

| Offset | Size | Type | Field |
|---|---|---|---|
| 0 | 1 | u8 | `0x0e` |
| 1 | 32 | Hash | Hash of the share that carries the weak shares |
| 33 | var | List of Hash | Proof-of-work hashes of the weak shares wanted; at most 640 |

Encoder `lib/node/messages.rs:1002`-`1007`; decoder `:1096`-`1099`. Answered
with `CarriedWeakShares` (`handle_get_carried_weak_shares`,
`lib/node/p2p_message_handlers/receivers/share_with_weak_hashes.rs:226`).

### 6.14 `CarriedWeakShares` (15)

| Offset | Size | Type | Field |
|---|---|---|---|
| 0 | 1 | u8 | `0x0f` |
| 1 | 32 | Hash | Hash of the share, as in the request |
| 33 | var | CompactSize | Count, at most 640 |
| var | var | Weak shares | Each weak share asked for that the share carries |

Encoder `lib/node/messages.rs:1008`-`1021`; decoder `:1100`-`1103`. The
reference node returns the carried weak shares whose proof-of-work hashes
were asked for, in the order the share carries them, and none when it does
not hold the share's body
(`lib/node/p2p_message_handlers/receivers/share_with_weak_hashes.rs:233`-`243`).

### 6.15 `ShareWithoutPayouts` (16)

| Offset | Size | Type | Field |
|---|---|---|---|
| 0 | 1 | u8 | `0x10` |
| 1 | var | Optional BCH header list | Section 5.3, count may be 0 |
| var | var | Share with weak hashes | The fields of section 6.12 after the header list, with a coinbase of no outputs |
| var | 8 | u64 LE | `coinbase_value`: total of the removed outputs in satoshis |

Encoder `lib/node/messages.rs:788`-`794`, `:996`-`1001`; decoder
`:796`-`815`, `:1089`-`1095`. The coinbase keeps its version, input and
lock time, and its output list is written as a count of 0. A sender
computes `coinbase_value` as the sum of the output values, held at
`2^64 - 1` if it overflows (`ShareWithoutPayouts::new`, `:739`-`751`).

Decoding fails when the share header has no difficulty band (its owner is
not a Bitcoin Cash P2PKH share owner, `ShareHeader::carries_band`,
`lib/shares/share_block/mod.rs:278`), when the coinbase has any output, and
in every case of section 6.12. The receiver rebuilds the outputs from its
PPLNS window and accepts the share only when the rebuilt coinbase gives the
txid the header's coinbase proof commits to
([06](06-coinbase-and-commitments.md), [08](08-sync-and-relay.md)).
Answered with `Ack`.

### 6.16 `OutOfBand` (18)

Message version 2 only (section 6.9a). These messages pass on transactions
that Bitcoin Cash consensus allows and default relay refuses, and the notes
that announce them ([out-of-band](../../out-of-band/README.md)). They change
no share and no coinbase, so a port MAY leave them out by staying at message
version 1. When each is sent, and what a node takes, is in
[08](08-sync-and-relay.md) section 12a. Code: `OutOfBandMessage`,
`lib/node/messages/out_of_band.rs`.

| Offset | Size | Type | Field |
|---|---|---|---|
| 0 | 1 | u8 | `0x12` |
| 1 | 1 | u8 | `kind`, below; any other value is a decoding error |
| 2 | var | | Body, by `kind` |

| Kind | Name | Body | Answered with |
|---|---|---|---|
| 0 | `GetNotes` | None | `Notes` |
| 1 | `Notes` | List of signed claims, at most 256 | `Ack` |
| 2 | `Inventory` | List of payload ids (Hash), at most 256 | `Ack` |
| 3 | `GetPayload` | Payload id (Hash), `offset` (u32 LE) | `Payload` or `NotFound` |
| 4 | `Payload` | Payload id (Hash), `size` of the whole payload (u32 LE), `offset` (u32 LE), CompactSize length, at most 262,144, then that many bytes | `Ack`, when one is sent as a request |
| 5 | `NotFound` | Payload id (Hash) | `Ack`, when one is sent as a request |
| 6 | `Offer` | One signed offer, below | `Ack` |
| 7 | `Swap` | One signed claim, purpose 1 | `Ack` |
| 8 | `Relay` | Payload id (Hash), claimed fee (u64 LE), claimed size (u32 LE), expiry (u32 LE) | `Ack` |
| 9 | `Declined` | Payload id (Hash) | `Ack` |

An answer that is one of these is a whole message too, starting with `0x12`.
Counts and lengths above the limits are decoding errors, checked before
anything is allocated.

**Payload.** One to 25 Bitcoin Cash transactions, each parent before its
children, serialized one after another with nothing between them, and no
witness data (`Payload`, `lib/out_of_band/payload.rs`). Its id is the txid
when there is one, and for a package the SHA-256d of the txids joined in
that order, each in internal byte order.

A `Payload` message holds the payload's bytes from `offset`: exactly the
smaller of 262,144 and `size - offset` of them. A requester MUST refuse
another length, or another `offset` than it asked for. A node answers
`NotFound` for a payload it does not offer, and for an `offset` at or past
the payload's end (`Shelf::chunk`, `lib/out_of_band/shelf.rs`).

**Signed claim.** What a share key signs, or a miner's wallet signs as a
ticket for the miner's own node, to announce a payload (`SignedClaim`,
`lib/out_of_band/note.rs`):

| Offset | Size | Type | Field |
|---|---|---|---|
| 0 | 1 | u8 | `version`: 1, signed with a share key; 2, signed in a wallet |
| 1 | 1 | u8 | `purpose`: 0, a note; 1, a request to another miner to announce the payload with a note of their own |
| 2 | 32 | Hash | Payload id |
| 34 | 8 | u64 LE | Claimed fee, in satoshis |
| 42 | 4 | u32 LE | Claimed size, in bytes |
| 46 | 4 | u32 LE | Expiry: the last height the payload may be mined at |
| 50 | 33 or 65 | bytes | Version 1 only: the share key's public key, SEC1: 33 bytes when the first is `0x02` or `0x03`, 65 when it is `0x04` |
| 83 or 115 | 64 | bytes | Version 1 only: signature, Bitcoin Cash Schnorr (the May 2019 upgrade's) over the digest below, with no hash type byte |
| 50 | 65 | bytes | Version 2 only: a wallet's message signature of the line below, in Bitcoin's signed-message format, header byte 27 to 34 |
| 115 | 20 | bytes | Version 2 only: HASH160 of the key the signature recovers |

Version 1 is 147 or 179 bytes and version 2 is 135 bytes. Another version,
an unknown purpose, or a public key or wallet signature header that starts
with another byte is a decoding error. The version 1 digest
(`Claim::digest`) is a single SHA-256:

```text
SHA-256( SHA-256(tag) || SHA-256(tag) || genesis || bytes 0 to 49 of the claim )
```

`tag` is the ASCII text `p2poolv2/out-of-band/claim`, and `genesis` the hash
of the share chain's genesis share
([01](01-transport-and-handshake.md) section 2.3) in internal byte order. A
claim is thus good on one network only, and is never the signature of a
transaction. The signer is known by the HASH160 of the public key as
written, which is the `miner_address` in the headers of the shares it found
([03](03-share-format.md)).

A version 2 claim is what a miner's wallet signs for their own node's page
or API, so the node holds no key of the miner. The text is UTF-8, with the
network's name, the purpose's words, and every field of the claim:

```text
P2Pool <network>: my shares vouch for <id>, fee <fee> sat, size <size> bytes, until block <expiry>
P2Pool <network>: my shares ask another miner to announce <id>, fee <fee> sat, size <size> bytes, until block <expiry>
```

The first line is for purpose 0 and the second for purpose 1. The signature
is over Bitcoin's signed-message hash of that line (`signed_msg_hash`). To
check it, recover the public key from the signature and the line, take its
HASH160 as the key's identity, and compare it with the version 2 key hash.
A signature of another line recovers another key, with no work in the share
chain. A wallet-signed claim carries no share key or key of its own; its
signer is the key the signature recovers, which must have work in the last
week like any other. The node signs with a key its operator gives it only
for the opt-in relayer role, never with the miner's wallet key.

The purpose is inside the signed bytes or line, so a request is never a
note. A receiver MUST take a claim in `Notes` only with purpose 0 and one in
`Swap` only with purpose 1.

The decoder does not check the signature. The receiver does, and holds a bad
one against the peer that sent it ([08](08-sync-and-relay.md) section 12a).

**Signed offer.** What a node does for others with its share key
(`SignedOffer`, `lib/out_of_band/offer.rs`):

| Size | Type | Field |
|---|---|---|
| 1 | u8 | `version`, 1 |
| 1 | u8 | `flags`: 1, it announces payloads for miners against a signed request; 2, it announces payloads that pay it; 3, both. Any other bit is a decoding error |
| 8 | u64 LE | With flag 2 only: the price in satoshis, at least 1 |
| 1 | u8 | With flag 2 only: the length of the locking script the price is paid to |
| 23, 25 or 35 | bytes | With flag 2 only: that script, one a Bitcoin Cash address stands for: P2SH20, P2PKH or P2SH32. Any other is a decoding error |
| 33 or 65 | bytes | The share key's public key, as in a claim |
| 64 | bytes | Signature, as in a claim, over the digest below |

The digest (`Offer::digest`) covers the libp2p peer id of the node that
makes the offer (its multihash bytes), so no other node can pass it on as its
own:

```text
SHA-256( SHA-256(tag) || SHA-256(tag) || genesis || the bytes before the public key || peer id )
```

`tag` is here the ASCII text `p2poolv2/out-of-band/offer`. An offer with
neither flag takes back an earlier one.

A node on message version 2 that does not run the out-of-band service MUST
still answer (`OutOfBandMessage::answer_without_service`): `GetNotes` with a
`Notes` of none, `GetPayload` with `NotFound`, `Swap` and `Relay` with
`Declined`, and the rest with `Ack`.

## 7. Requests and responses

Every request gets exactly one response on its stream. The reference node
answers as in section 4. It answers `GetData` kind 1 (transaction id) with
`NotFound` of kind 1 (`lib/node/p2p_message_handlers/mod.rs:112`-`114`), and a
`NotFound` sent as a request with `Ack` (`:97`-`99`), so neither leaves the
requester waiting for its request timeout. It sends no response, and closes
the stream, for any message that is not a request: `ShareHeaders`,
`ShareHeadersWithBch`, `Ack`, `CarriedWeakShares` (`:311`-`314`). An
`OutOfBand` message always gets one (section 6.16).

The requester then sees its request fail. A compatible peer MUST NOT send
`GetData` kind 1, a `NotFound`, or any of these as requests.

A node handles a response only for a request it made on that stream. The
reference node hands a `WeakShare` or `NotFound` of kind 2 to its weak share
fetcher, a `CarriedWeakShares` to the share waiting for it, an `OutOfBand` to
its out-of-band notes, and the rest to `handle_response` (`dispatch_response`,
`lib/node/request_response_handler/mod.rs:571`-`645`;
`lib/node/p2p_message_handlers/mod.rs:423`-`499`), which ignores message
types it does not expect.

## 8. Choosing the share message

A Bitcoin Cash node relaying a new share picks the message by
`relay_message` (`lib/node/p2p_message_handlers/senders/share_block.rs:223`-`246`):

1. If the coinbase outputs take at least `RELAY_WITHOUT_PAYOUTS_MIN_BYTES`
   (50,000 bytes, `:67`), measured as the sum of each output's serialized
   size without the output count (`coinbase_output_bytes`, `:250`):
   `ShareWithoutPayouts`.
2. Otherwise, if the share carries weak shares: `ShareWithWeakHashes`.
3. Otherwise: `ShareBlock`, or `ShareBlockWithBch` with carried headers.

Answers to `GetData` always use `ShareBlock`/`ShareBlockWithBch` with every
coinbase output; their weak shares are whole or, below the payout depth,
pruned to their summary (section 6.6).
Which weak shares go in `prefilled` is in [08](08-sync-and-relay.md). A
compatible peer MUST accept all four forms; it MAY relay any share as
`ShareBlock`/`ShareBlockWithBch` if the message fits the frame limit.

## 9. Canonical form

A message decoded and encoded again by the reference node gives the same
bytes when the sender followed every MUST of this section and the encoder
rules of section 6.5. The reference decoder also accepts some forms its
encoder never writes:

- a flag byte other than `0x00` or `0x01`;
- `has_root` set to 1 for a header whose root is derivable;
- a branch table in another order, with repeated or unused branches.

A compatible peer MUST NOT send these. Re-encoding them gives different
bytes, which changes nothing in the shares: share hashes and commitments
cover the share's own encoding ([03](03-share-format.md)), not the message.

Bytes after the message are not among these forms: the reference decoder
refuses them (section 2, step 6).

## 10. Limits

| Limit | Value | Checked | Source |
|---|---|---|---|
| Payload size | 2,195,456 bytes (2,144 KiB) | From the frame header, before allocating | `MAX_P2P_MESSAGE_SIZE`, `lib/node/messages.rs:39` |
| Headers per `GetShareHeaders` answer | 600 | By the server | `MAX_HEADERS_IN_RESPONSE`, `lib/node/p2p_message_handlers/mod.rs:55` |
| Shares per height in a 1.0.0 answer | 20 | By the server | `MAX_BLOCKS_PER_HEIGHT`, `lib/store/dag_store.rs:45` |
| Headers, and branches, in a decoded batch | 620 | At decoding, before allocating | `MAX_SHARE_HEADER_BATCH_LENGTH`, `lib/node/messages.rs:44` |
| Nodes in one batch branch | 32 | At decoding | `MAX_COINBASE_MERKLE_BRANCH_LENGTH`, `lib/shares/coinbase_proof.rs:46` |
| Carried BCH headers | 1 to 128 (required list), 0 to 128 (optional list) | At decoding, before allocating | `MAX_CARRIED_BCH_HEADERS`, `lib/shares/bch_carried_headers.rs:58` |
| Weak shares or weak hashes in one message part | 640 | At decoding, before allocating | `WEAK_CAP`, `lib/shares/weak.rs:92` |
| Weak share inventory used | First 640 hashes | On receipt | `lib/node/p2p_message_handlers/receivers/inventory.rs:79` |
| Notes, or payload ids, in one `OutOfBand` message | 256 | At decoding, before allocating | `MAX_NOTES_PER_MESSAGE`, `lib/node/messages/out_of_band.rs` |
| Payload bytes in one `OutOfBand` message | 262,144 (256 KiB) | At decoding, before allocating | `CHUNK_BYTES`, `lib/out_of_band/shelf.rs` |
| Share hashes per `GetShareBlocks` answer | 500 | By the server | `MAX_BLOCKS`, `lib/node/p2p_message_handlers/receivers/getblocks.rs:18` |
| Coinbase outputs omitted on relay from | 50,000 bytes | By the sender | `RELAY_WITHOUT_PAYOUTS_MIN_BYTES`, `lib/node/p2p_message_handlers/senders/share_block.rs:67` |

The frame limit is sized for the two largest legitimate messages: a Bitcoin
Cash `ShareBlock` with a 1,000,000-byte coinbase, 200 KiB of share
transactions (`BCH_SHARE_BODY_SIZE_LIMIT`, 1,204,800 bytes,
`lib/shares/validation/mod.rs:249`) and up to `WEAK_BYTES` (983,040 bytes,
960 KiB, `lib/shares/weak.rs:112`) of weak shares; and a full
`ShareHeaders` answer of 620 worst-case headers
(`lib/node/messages.rs:25`-`38`). The tests
`test_largest_bch_share_block_fits_max_message_size` and
`test_full_share_headers_response_fits_max_message_size`
(`lib/node/messages/tests.rs:134`, `:89`) guard the margin. Carried
Bitcoin Cash headers take what the share leaves:
`test_largest_bch_share_block_with_its_carried_header_room_fits_max_message_size`
(`:1908`).

Lists without a count limit of their own (locators, `Inventory` hashes,
share transactions in a share block) are bounded only by the frame size.
Per-peer rates, queues and buffers are in
[09](09-limits-and-anti-spam.md).

## 11. Test vectors

Every vector in this section is asserted by a reference test and published
for porters in `docs/porting/vectors/wire.json` (field names are described
in the file). The frame vectors are under `frames`, by the name in the first
column; each is asserted by `wire_vector_<name>` in
`lib/node/messages/tests.rs` (`:1167` to `:1601`), which builds the message
from the file's `inputs`, frames it with `RawMessage`, checks the frame
bytes against `frame_hex` and decodes them back to the same message. The
must-fail vectors are under `must_fail`; each is asserted by
`wire_vector_must_fail_<name>` (`:1620` to `:1899`), which checks the
decoder refuses the bytes for the reason given. Hashes in the inputs are in
display order, as the tests write them; on the wire they are reversed.

A Bitcoin Cash node offers protocol version 1.1.0 alone (`protocol_versions`,
`lib/node/behaviour/request_response.rs:159`-`164`), so on Bitcoin Cash the
`GetShareHeaders` resume presence byte is always on the wire. The 1.0.0
vector below is Bitcoin only.

Inputs:

- `H5` = `0000000086704a35f17580d06f76d4c02d2b1f68774800675fb45f0411205bb5`
- `H6` = `0000000086704a35f17580d06f76d4c02d2b1f68774800675fb45f0411205bb6`
- `H7` = `0000000086704a35f17580d06f76d4c02d2b1f68774800675fb45f0411205bb7`
- `R` = `a3fbd2a0e62c42446e4e6d18dab3a479ebc84c279757450e019eafc89dfc1a62`
- `T` (txid) = `d2528fc2d7a4f95ace97860f157c895b6098667df0e43912b027cfe58edf304e`
- `W7` = the hash whose first internal byte is 7 and the rest 0
  (`weak_share_hash(7)`, `lib/node/messages/tests.rs:423`); in display
  order, as `wire.json` writes it, 31 zero bytes then `07`
- `Z` = 32 zero bytes

Each vector is a whole frame: `payload_len`, checksum, payload. The
parentheses give the older round-trip test that uses the same inputs.

| Name in `frames` | Message (older round-trip test) | Frame hex |
|---|---|---|
| `inventory_share_hashes_h5` | `Inventory` share hashes `[H5]` (`test_raw_message_roundtrip`, `:20`) | `23000000` `ad90a5de` `000001b55b2011045fb45f67004877681f2b2dc0d4766fd08075f1354a708600000000` |
| `not_found_share_zero` | `NotFound` share `Z` (`test_raw_message_checksum_verification`, `:41`; `test_message_not_found_roundtrip`, `:207`) | `22000000` `0d1a5e67` `01000000000000000000000000000000000000000000000000000000000000000000` |
| `get_share_headers_v1_1_with_resume` | `GetShareHeaders` 1.1.0, locator `[H5, H6]`, stop `H7`, resume `R` (`:217`) | `83000000` `9749ca79` `0202b55b2011045fb45f67004877681f2b2dc0d4766fd08075f1354a708600000000b65b2011045fb45f67004877681f2b2dc0d4766fd08075f1354a708600000000b75b2011045fb45f67004877681f2b2dc0d4766fd08075f1354a70860000000001621afc9dc8af9e010e455797274cc8eb79a4b3da186d4e6e44422ce6a0d2fba3` |
| `get_share_headers_v1_1_without_resume` | `GetShareHeaders` 1.1.0, locator `[H5]`, stop `Z`, no resume (`:248`) | `43000000` `e195cb15` `0201b55b2011045fb45f67004877681f2b2dc0d4766fd08075f1354a708600000000` + 32 zero bytes + `00` |
| `get_share_headers_v1_0_bitcoin_only` | `GetShareHeaders` 1.0.0, locator `[H5]`, stop `H7` (`:270`; Bitcoin only, never sent on Bitcoin Cash) | `42000000` `0a5d82ae` `0201b55b2011045fb45f67004877681f2b2dc0d4766fd08075f1354a708600000000b75b2011045fb45f67004877681f2b2dc0d4766fd08075f1354a708600000000` |
| `get_share_blocks_h5_stop_zero` | `GetShareBlocks` `[H5]`, stop `Z` (`:353`) | `42000000` `da569d46` `0301b55b2011045fb45f67004877681f2b2dc0d4766fd08075f1354a708600000000` + 32 zero bytes |
| `get_data_share_h5` | `GetData` share `H5` (`:397`) | `22000000` `4c5f576e` `0600b55b2011045fb45f67004877681f2b2dc0d4766fd08075f1354a708600000000` |
| `get_data_txid_t` | `GetData` txid `T` (`:411`) | `22000000` `ff4f0da2` `06014e30df8ee5cf27b01239e4f07d6698605b897c150f8697ce5af9a4d7c28f52d2` |
| `get_data_weak_share_w7` | `GetData` weak share `W7` (`:457`) | `22000000` `75f84083` `060207` + 31 zero bytes |
| `inventory_weak_share_hashes_none` | `Inventory` weak share hashes, none (`:430`, count 0) | `03000000` `5107749a` `000200` |
| `inventory_weak_share_hashes_zero_hash` | `Inventory` weak share hashes `[Z]` (`:430`, count 1) | `23000000` `4063e901` `000201` + 32 zero bytes |
| `handshake_height_42_tip_h5` | `Handshake` height 42, tip `H5` (`:594`) | `25000000` `02fcf3af` `082a000000b55b2011045fb45f67004877681f2b2dc0d4766fd08075f1354a708600000000` |
| `handshake_height_0_tip_zero` | `Handshake` height 0, tip `Z` (`:619`) | `25000000` `58d4943c` `0800000000` + 32 zero bytes |
| `handshake_message_version_1_height_42_tip_h5` | `HandshakeWithMessageVersion` version 1, height 42, tip `H5` | `29000000` `dcd847a2` `112a000000b55b2011045fb45f67004877681f2b2dc0d4766fd08075f1354a70860000000001000000` |
| `handshake_message_version_2_height_42_tip_h5` | `HandshakeWithMessageVersion` version 2, height 42, tip `H5` (what a Bitcoin Cash node sends) | `29000000` `68f5abae` `112a000000b55b2011045fb45f67004877681f2b2dc0d4766fd08075f1354a70860000000002000000` |
| `ack` | `Ack` (`:641`) | `01000000` `2ad16b18` `09` |
| `out_of_band_get_notes` | `OutOfBand` `GetNotes` | `02000000` `a10d5233` `1200` |
| `out_of_band_notes_none` | `OutOfBand` `Notes`, none | `03000000` `f7df2229` `120100` |
| `out_of_band_notes_one` | `OutOfBand` `Notes`, one: the claim `chipnet_note_compressed_key`, below | `96000000` `b77dbcb5` `120101` + the 147 bytes of its `encoded` |
| `out_of_band_notes_wallet_one` | `OutOfBand` `Notes`, one: the wallet-signed claim `chipnet_wallet_note`, below | `8a000000` `d082efbb` `120101` + the 135 bytes of its `encoded` |
| `out_of_band_inventory_t` | `OutOfBand` `Inventory` `[T]` | `23000000` `e7b64618` `1202014e30df8ee5cf27b01239e4f07d6698605b897c150f8697ce5af9a4d7c28f52d2` |
| `out_of_band_get_payload_t_offset_262144` | `OutOfBand` `GetPayload` `T`, offset 262,144 | `26000000` `380f6381` `12034e30df8ee5cf27b01239e4f07d6698605b897c150f8697ce5af9a4d7c28f52d200000400` |
| `out_of_band_payload_t_offset_262144` | `OutOfBand` `Payload` `T`, size 262,149, offset 262,144, its last 5 bytes `0102030405` | `30000000` `c0fc87bb` `12044e30df8ee5cf27b01239e4f07d6698605b897c150f8697ce5af9a4d7c28f52d20500040000000400050102030405` |
| `out_of_band_not_found_t` | `OutOfBand` `NotFound` `T` | `22000000` `734b53db` `12054e30df8ee5cf27b01239e4f07d6698605b897c150f8697ce5af9a4d7c28f52d2` |
| `out_of_band_offer` | `OutOfBand` `Offer`: `mainnet_offer_for_miners_and_for_pay`, below | `a7000000` `58e98622` `1206` + the 165 bytes of its `encoded` |
| `out_of_band_swap` | `OutOfBand` `Swap`: the claim `chipnet_request_compressed_key`, below | `95000000` `f3dfbce6` `1207` + the 147 bytes of its `encoded` |
| `out_of_band_relay_t` | `OutOfBand` `Relay` `T`, fee 1,904,695, size 974,144, expiry 332,600 | `32000000` `28616e33` `12084e30df8ee5cf27b01239e4f07d6698605b897c150f8697ce5af9a4d7c28f52d237101d000000000040dd0e0038130500` |
| `out_of_band_declined_t` | `OutOfBand` `Declined` `T` | `22000000` `9fe3a239` `12094e30df8ee5cf27b01239e4f07d6698605b897c150f8697ce5af9a4d7c28f52d2` |

Payloads that MUST fail to decode. The first column names the entry in
`must_fail`; each named entry is asserted by `wire_vector_must_fail_<name>`.
The last column gives the older test of the same rule. Payload entries are
decoded as protocol version 1.1.0.

| Name in `must_fail` | Payload or frame | Why | Older test |
|---|---|---|---|
| `frame_payload_len_one_above_limit` | Frame header `01802100` + any checksum (the vector uses `00000000`) | `payload_len` 2,195,457 is one above the limit | `test_raw_message_rejects_oversized_payload_len`, `:194` |
| `frame_ack_checksum_bit_flipped` | Any frame with one checksum bit flipped; the vector is the `Ack` frame `01000000` `2bd16b18` `09` | Checksum mismatch | `:41` |
| `frame_ack_trailing_byte` | The `Ack` frame with one byte, `ff`, after its payload, `payload_len` and checksum covering both: `02000000` `0134fc0b` `09ff` | Bytes left over after the message (section 2, step 6) | `test_raw_message_rejects_trailing_payload_bytes`, `:60`; `test_codec_rejects_trailing_payload_bytes`, `lib/node/behaviour/request_response.rs:1390` |
| `inventory_unknown_kind`, `get_data_unknown_kind` | `Inventory` body `03` (payload `0003`), or `GetData` body `03` (payload `0603`) | Unknown kind | `test_inventory_and_getdata_discriminant_3_fails_decode`, `lib/node/messages/tests.rs:472` |
| `get_share_headers_resume_presence_byte_2` | `0200` + 32 zero bytes + `02` | `GetShareHeaders` presence byte 2 | `test_get_share_headers_v1_1_rejects_invalid_resume_presence_byte`, `:334` |
| `share_block_with_bch_no_headers`, `share_block_with_bch_129_headers` | `0b00`, or `0b81` + 129 x 80 bytes | Required BCH header list of 0 or of 129 headers | `test_carried_bch_header_count_outside_one_to_the_cap_is_rejected`, `:747` |
| `get_carried_weak_shares_641_hashes`, `carried_weak_shares_641_weak_shares` | `0e` + hash + CompactSize 641 (`fd8102`) + 641 hashes; the same with `0f` | More than 640 weak hashes or weak shares | `test_carried_weak_shares_request_and_answer_round_trip`, `:979` |
| `share_headers_621_branches` | `04` + CompactSize 621 (`fd6d02`) + 621 empty branches (`00` each) + header count `00` | Branch table above 620 | `test_share_header_batch_decode_rejects_branch_table_over_limit`, `:1031` (620 accepted, `:1045`) |
| `share_headers_branch_index_outside_table` | `04` `00` `01` `0000`: 0 branches and one header naming branch 0. The decoder reads the branch index before the header, so it refuses the batch before any header byte | Branch index outside the table | `test_share_header_batch_decode_rejects_branch_index_outside_table`, `:1013` |
| `out_of_band_unknown_kind` | `12ff` | `OutOfBand` kind 255 (section 6.16) | |
| `out_of_band_257_notes`, `out_of_band_257_ids` | `1201` or `1202` + CompactSize 257 (`fd0101`) + 257 x 147, or 257 x 32, zero bytes | More than 256 notes or ids | |
| `out_of_band_payload_one_byte_over` | `1204` + `T` + size 262,145 + offset 0 + CompactSize 262,145 (`fe01000400`) + 262,145 zero bytes | More than 262,144 payload bytes | |
| `out_of_band_note_unknown_purpose` | `12010101ff` + 145 zero bytes | Claim purpose 255 | |
| (none) | `ShareWithoutPayouts` whose coinbase has outputs, whose share carries weak shares whole, or whose header is not a Bitcoin Cash one | Section 6.15 | `test_share_without_payouts_decode_refuses_malformed_shares`, `:877` |

The `ShareWithoutPayouts` row has no entry in `wire.json`: its bytes contain
a whole share built by `TestShareBlockBuilder`, as the next paragraph
explains.

Signed claims and offers (section 6.16) have vectors of their own in
[out_of_band.json](../vectors/out_of_band.json): three whole claims, two
notes, with either form of public key and for chipnet and mainnet, and a
request; two whole offers, without and with a price; and five claims and four
offers that MUST fail to decode. Each whole one comes with the share key, the
signed bytes, the digest, the key hash and the signature. The entries are
asserted by `claim_vector_<name>` and `claim_vector_must_fail_<name>` in
`lib/out_of_band/note/tests.rs`, and by `offer_vector_<name>` and
`offer_vector_must_fail_<name>` in `lib/out_of_band/offer/tests.rs`.

Messages that contain a share header or share block (4, 5, 10 to 13, 15,
16) have no hex here: their test inputs come from `TestShareBlockBuilder`,
whose bytes depend on [03](03-share-format.md). Two size relations from
those tests check the framing around them:

- A `ShareHeadersWithBch` with two carried headers is 161 bytes longer than
  the same `ShareHeaders` without them: one CompactSize byte and 2 x 80
  bytes (`lib/node/messages/tests.rs:724`).
- A batch whose root is not derivable is 64 bytes longer than one whose
  root is: one more 32-byte branch node and the 32-byte root (`:1078`).

## Open questions

### Settled

- Bytes after a message inside its frame: a port MUST NOT send them, and
  MUST refuse a frame that has them, as the reference decoder does
  (section 2, step 6).
- A message that does not decode: a port MAY disconnect the sender. The
  reference node does not; validity is unaffected either way, because a
  message that does not decode carries no share.
- `GetShareBlocks`, `Inventory` of kinds 0 and 1, and `GetData` kind 1 are
  legacy: a port MUST NOT send them and MAY ignore them. The reference node
  never sends them.
- Frame size: a port MUST NOT send a frame above the limit of section 2.
  Every share valid under [06](06-coinbase-and-commitments.md) and
  [09](09-limits-and-anti-spam.md) fits, with margin
  (`test_largest_bch_share_block_fits_max_message_size`); a share that
  would not fit is invalid before it is sent.

### Still open

- Messages that carry a share header or share block (4, 5, 10 to 13, 15,
  16) have no byte vectors in section 11 or
  [wire.json](../vectors/wire.json); their share bytes are pinned by
  [genesis.json](../vectors/genesis.json) and
  [coinbase.json](../vectors/coinbase.json). The other vectors are pinned by
  the `wire_vector_` tests in `lib/node/messages/tests.rs`.
