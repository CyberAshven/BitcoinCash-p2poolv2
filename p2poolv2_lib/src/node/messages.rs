// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::node::behaviour::request_response::ProtocolVersion;
use crate::node::p2p_message_handlers::MAX_HEADERS_IN_RESPONSE;
use crate::shares::bch_carried_headers::MAX_CARRIED_BCH_HEADERS;
use crate::shares::coinbase_proof::MAX_COINBASE_MERKLE_BRANCH_LENGTH;
use crate::shares::share_block::{ShareBlock, ShareHeader, Txids};
use crate::shares::weak::{WEAK_CAP, WeakShare};
use crate::store::dag_store::MAX_BLOCKS_PER_HEIGHT;
use bitcoin::block::Header;
use bitcoin::consensus::{Decodable, Encodable, encode};
use bitcoin::hashes::{Hash, sha256d};
use bitcoin::io::{Read, Write};
use bitcoin::{BlockHash, Transaction, TxMerkleNode, Txid, VarInt};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt::Display;

pub mod out_of_band;

use out_of_band::OutOfBandMessage;

/// Largest P2P message payload this node will decode, in bytes.
///
/// The codec rejects a larger advertised length before allocating, so this
/// bounds the memory one peer message can pin -- including responses queued for
/// the response worker. Sized for P2Pool's own messages rather than bitcoin's
/// 5 MB block-relay limit. The largest legitimate messages are a Bitcoin Cash
/// `ShareBlock`, whose body holds a 1,000,000-byte coinbase and 200 KiB of
/// share transactions (`BCH_SHARE_BODY_SIZE_LIMIT`, 1,204,800 bytes) and up
/// to `WEAK_BYTES` (960 KiB) of weak shares beside its header and coinbase
/// merkle branch, and a `ShareHeaders` batch of `MAX_HEADERS_IN_RESPONSE`
/// plus up to one height of overshoot (~1 MB of worst-case headers and
/// branches). 2,144 KiB holds either, the share with a few KB to spare;
/// `test_full_share_headers_response_fits_max_message_size` and
/// `test_largest_bch_share_block_fits_max_message_size` guard the margin.
pub const MAX_P2P_MESSAGE_SIZE: usize = 2_144 * 1024;

/// Most headers, and most distinct branches, a `ShareHeaderBatch` may carry:
/// a full response plus the one dense height the sender completes past it.
/// An honest batch never has more branches than headers.
pub(crate) const MAX_SHARE_HEADER_BATCH_LENGTH: usize =
    MAX_HEADERS_IN_RESPONSE + MAX_BLOCKS_PER_HEIGHT;

/// Message type discriminants for determining the message type
/// We use a single byte integer instead of bitcoin's 12 byte string
mod message_discriminants {
    pub const INVENTORY: u8 = 0;
    pub const NOT_FOUND: u8 = 1;
    pub const GET_SHARE_HEADERS: u8 = 2;
    pub const GET_SHARE_BLOCKS: u8 = 3;
    pub const SHARE_HEADERS: u8 = 4;
    pub const SHARE_BLOCK: u8 = 5;
    pub const GET_DATA: u8 = 6;
    pub const TRANSACTION: u8 = 7;
    pub const HANDSHAKE: u8 = 8;
    pub const ACK: u8 = 9;
    /// `SHARE_HEADERS` preceded by the Bitcoin Cash headers it carries.
    /// Sent only when it carries some, so Bitcoin messages are unchanged.
    pub const SHARE_HEADERS_WITH_BCH: u8 = 10;
    /// `SHARE_BLOCK` preceded by the Bitcoin Cash headers it carries.
    pub const SHARE_BLOCK_WITH_BCH: u8 = 11;
    /// A Bitcoin Cash weak share (`shares::weak`), pushed to every peer
    /// once checked.
    pub const WEAK_SHARE: u8 = 12;
    /// A new share relayed with the weak shares it carries listed by
    /// proof-of-work hash (`ShareWithWeakHashes`), preceded by the Bitcoin
    /// Cash headers it carries, which may be none.
    pub const SHARE_WITH_WEAK_HASHES: u8 = 13;
    /// Ask for weak shares a share carries, by the share's hash and their
    /// proof-of-work hashes.
    pub const GET_CARRIED_WEAK_SHARES: u8 = 14;
    /// The weak shares a `GET_CARRIED_WEAK_SHARES` asked for.
    pub const CARRIED_WEAK_SHARES: u8 = 15;
    /// A new Bitcoin Cash share relayed without the outputs of its Bitcoin
    /// Cash coinbase and with the weak shares it carries listed by
    /// proof-of-work hash (`ShareWithoutPayouts`), preceded by the Bitcoin
    /// Cash headers it carries, which may be none.
    pub const SHARE_WITHOUT_PAYOUTS: u8 = 16;
    /// `HANDSHAKE` followed by the sender's message version
    /// ([`super::BCH_MESSAGE_VERSION`]). A Bitcoin Cash node sends it; a
    /// Bitcoin node keeps upstream's `HANDSHAKE`.
    pub const HANDSHAKE_WITH_MESSAGE_VERSION: u8 = 17;
    /// Message version 2: out-of-band payloads (`messages::out_of_band`).
    pub const OUT_OF_BAND: u8 = 18;
}

/// The version of the P2P messages this Bitcoin Cash node reads and sends,
/// carried in its handshake (`HANDSHAKE_WITH_MESSAGE_VERSION`).
///
/// Version 1 is every message this file defines but `OutOfBand`: shares
/// relayed with their weak shares by hash (`ShareWithWeakHashes`,
/// `GetCarriedWeakShares`, `CarriedWeakShares`), without their payouts
/// (`ShareWithoutPayouts`), and upstream's request-response protocol 1.1.0
/// (`headers-resume`). Before it the same set was named by a message tag in
/// the protocol string, so changing a message was a flag day.
///
/// Version 2 added `OutOfBand`: notes and the payloads they and envelopes
/// name. Version 3 ([`OUT_OF_BAND_MESSAGE_VERSION`]) signs its claims with
/// the base chain and the genesis tag in the line, which a version 2 node
/// takes for a bad signature.
///
/// A later message change raises this version instead, and nodes on both
/// keep peering: the new node sends the new message only to a peer whose
/// handshake gave a version at least as high, and treats a peer as
/// [`BCH_MIN_MESSAGE_VERSION`] until its handshake arrives. Every node keeps
/// reading the messages of every version from the minimum up, but for the
/// out-of-band messages of version 2, which only version 2 nodes trade.
pub const BCH_MESSAGE_VERSION: u32 = 3;

/// The first message version with `Message::OutOfBand` as this node signs
/// and checks it. It is sent only to a peer whose handshake gave this
/// version or a later one.
pub const OUT_OF_BAND_MESSAGE_VERSION: u32 = 3;

/// The oldest message version this node still talks to. A peer whose
/// handshake gives an older one is disconnected. Raising it retires the old
/// messages; it is the one message change that makes old nodes stop peering,
/// so it waits until they are gone.
pub const BCH_MIN_MESSAGE_VERSION: u32 = 1;

/// InventoryMessage discriminants to determine the type of inventory message
mod inventory_discriminants {
    pub const BLOCK_HASHES: u8 = 0;
    pub const TRANSACTION_HASHES: u8 = 1;
    /// Proof-of-work hashes of weak shares the sender has pooled.
    pub const WEAK_SHARE_HASHES: u8 = 2;
}

/// GetData discriminants to determine the type of get data message
mod getdata_discriminants {
    pub const BLOCK: u8 = 0;
    pub const TXID: u8 = 1;
    /// Ask for the weak share with this proof-of-work hash.
    pub const WEAK_SHARE: u8 = 2;
}

/// P2P network messages, encoded using bitcoin consensus_encode
#[derive(Debug, Clone, PartialEq, Eq)]
// Boxing the large variants would ripple through every match site and every
// consensus encode/decode impl for marginal benefit.
#[allow(clippy::large_enum_variant)]
pub enum Message {
    Inventory(InventoryMessage),
    NotFound(GetData),
    GetShareHeaders(GetShareHeaders),
    GetShareBlocks(Vec<BlockHash>, BlockHash),
    ShareHeaders(ShareHeaderBatch),
    /// A share block with the Bitcoin Cash headers a receiver needs to place
    /// its BCH prev (`shares::bch_carried_headers`); empty on Bitcoin.
    ShareBlock(ShareBlock, Vec<Header>),
    GetData(GetData),
    Transaction(bitcoin::Transaction),
    Handshake(HandshakeData),
    /// A checked Bitcoin Cash weak share (`shares::weak`), relayed to every
    /// peer but the one it came from; answered with `Ack`.
    WeakShare(WeakShare),
    /// A new share relayed to peers with the weak shares it carries listed
    /// by proof-of-work hash, the ones the peer probably lacks also sent
    /// whole, and the Bitcoin Cash headers it carries; answered with `Ack`.
    /// The peer fills the weak shares from its weak pool and the whole ones,
    /// and asks for the rest with `GetCarriedWeakShares`.
    ShareWithWeakHashes(ShareWithWeakHashes, Vec<Header>),
    /// `ShareWithWeakHashes` with no outputs in the share's Bitcoin Cash
    /// coinbase, for a share whose outputs are large enough that leaving
    /// them out pays for a rebuild (`RELAY_WITHOUT_PAYOUTS_MIN_BYTES`);
    /// answered with `Ack`. The peer rebuilds the outputs from its PPLNS
    /// window, then fills the weak shares as for `ShareWithWeakHashes`.
    ShareWithoutPayouts(ShareWithoutPayouts, Vec<Header>),
    /// Ask the peer that relayed the share with this hash for the weak
    /// shares it carries with these proof-of-work hashes.
    GetCarriedWeakShares(BlockHash, Vec<BlockHash>),
    /// The answer to `GetCarriedWeakShares`: the share's hash and the weak
    /// shares asked for that it carries, none when the sender does not have
    /// the share's body.
    CarriedWeakShares(BlockHash, Vec<WeakShare>),
    /// Out-of-band payloads and the notes that announce them
    /// (`crate::out_of_band`). Only between peers of message version
    /// [`OUT_OF_BAND_MESSAGE_VERSION`] or later.
    OutOfBand(OutOfBandMessage),
    /// Acknowledgment response for request-response messages that
    /// sometimes do not need to send a meaningful return payload
    /// (e.g. Handshake, Inventory). This is a stop gap solution to
    /// avoiding timeout errors from libp2p and timeouts filling up
    /// queues. Ideally we need to build our own stream protocol for
    /// libp2p. Something, we don't want to take on now.
    Ack,
}

/// Request for the share headers that follow a block locator.
///
/// The wire layout depends on the protocol version of the stream that carries
/// it: 1.0.0 encodes only `locator` and `stop`; 1.1.0 also encodes
/// `resume_after`. See [`Message::consensus_encode_with_version`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GetShareHeaders {
    /// Block locator, newest first.
    pub locator: Vec<BlockHash>,
    /// Hash to stop serving at; all zeros for no stop.
    pub stop: BlockHash,
    /// Header after which to resume serving, in the order the server serves
    /// headers within a height. Carried only on 1.1.0 and dropped when
    /// encoding for 1.0.0, whose servers do not understand it.
    pub resume_after: Option<BlockHash>,
    /// Protocol version of the stream the request arrived on, so the server
    /// can answer in a form the requester understands. Set when decoding and
    /// never encoded. A locally built request carries the newest version.
    pub protocol_version: ProtocolVersion,
}

impl GetShareHeaders {
    /// Request the headers after `locator`, up to `stop`. A `resume_after`
    /// asks a 1.1.0 server to continue right after that header, even inside a
    /// height; pass `None` to start from the locator.
    pub fn new(locator: Vec<BlockHash>, stop: BlockHash, resume_after: Option<BlockHash>) -> Self {
        Self {
            locator,
            stop,
            resume_after,
            protocol_version: ProtocolVersion::V1_1,
        }
    }

    /// Encode the fields `version` carries on the wire.
    fn consensus_encode_with_version<W: Write + ?Sized>(
        &self,
        version: ProtocolVersion,
        w: &mut W,
    ) -> Result<usize, bitcoin::io::Error> {
        let mut len = self.locator.consensus_encode(w)?;
        len += self.stop.consensus_encode(w)?;
        match version {
            ProtocolVersion::V1_0 => {}
            ProtocolVersion::V1_1 => len += encode_optional_blockhash(&self.resume_after, w)?,
        }
        Ok(len)
    }

    /// Decode the fields `version` carries and record `version` as the
    /// stream's protocol version.
    fn consensus_decode_with_version<R: Read + ?Sized>(
        version: ProtocolVersion,
        r: &mut R,
    ) -> Result<Self, encode::Error> {
        let locator = Vec::<BlockHash>::consensus_decode(r)?;
        let stop = BlockHash::consensus_decode(r)?;
        let resume_after = match version {
            ProtocolVersion::V1_0 => None,
            ProtocolVersion::V1_1 => decode_optional_blockhash(r)?,
        };
        Ok(Self {
            locator,
            stop,
            resume_after,
            protocol_version: version,
        })
    }
}

/// Encode an optional hash as a presence byte (0 or 1) followed by the hash
/// when present.
fn encode_optional_blockhash<W: Write + ?Sized>(
    blockhash: &Option<BlockHash>,
    w: &mut W,
) -> Result<usize, bitcoin::io::Error> {
    match blockhash {
        None => 0u8.consensus_encode(w),
        Some(hash) => {
            let len = 1u8.consensus_encode(w)?;
            Ok(len + hash.consensus_encode(w)?)
        }
    }
}

/// Decode an optional hash written by [`encode_optional_blockhash`].
/// Rejects any presence byte other than 0 or 1.
fn decode_optional_blockhash<R: Read + ?Sized>(
    r: &mut R,
) -> Result<Option<BlockHash>, encode::Error> {
    match u8::consensus_decode(r)? {
        0 => Ok(None),
        1 => Ok(Some(BlockHash::consensus_decode(r)?)),
        _ => Err(encode::Error::ParseFailed(
            "Invalid optional blockhash presence byte",
        )),
    }
}

/// Handshake data exchanged when a connection is established.
/// Both peers send their confirmed tip height and hash so each
/// side can determine whether it needs to fetch headers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandshakeData {
    pub tip_height: u32,
    pub tip_hash: BlockHash,
    /// The sender's message version ([`BCH_MESSAGE_VERSION`]) on Bitcoin
    /// Cash; `None` on Bitcoin, whose handshake stays upstream's.
    pub message_version: Option<u32>,
}

/// A complete P2P network message with protocol framing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawMessage {
    /// The actual message payload
    pub payload: Message,
    /// Length of the payload in bytes
    pub payload_len: u32,
    /// Checksum: first 4 bytes of SHA256d(payload)
    pub checksum: [u8; 4],
    /// Protocol version the payload is encoded for; `payload_len` and
    /// `checksum` are computed over that encoding.
    pub protocol_version: ProtocolVersion,
}

impl RawMessage {
    /// Create a new RawMessage from a Message, encoded for the newest
    /// protocol version.
    /// Automatically computes payload_len and checksum
    pub fn new(payload: Message) -> Self {
        Self::new_with_version(ProtocolVersion::V1_1, payload)
    }

    /// Create a new RawMessage from a Message encoded for `protocol_version`.
    /// Automatically computes payload_len and checksum over that encoding.
    pub fn new_with_version(protocol_version: ProtocolVersion, payload: Message) -> Self {
        // Encode payload to calculate length and checksum
        let mut engine = sha256d::Hash::engine();
        let payload_len = payload
            .consensus_encode_with_version(protocol_version, &mut engine)
            .expect("engine doesn't error");
        let payload_len = u32::try_from(payload_len).expect("payload length fits in u32");

        // Get checksum from hash
        let hash = sha256d::Hash::from_engine(engine);
        let checksum = [hash[0], hash[1], hash[2], hash[3]];

        Self {
            payload,
            payload_len,
            checksum,
            protocol_version,
        }
    }

    /// Consume RawMessage and return the inner payload
    pub fn into_payload(self) -> Message {
        self.payload
    }

    /// Get reference to the payload
    pub fn payload(&self) -> &Message {
        &self.payload
    }
}

impl Display for RawMessage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "RawMessage({})", self.payload)
    }
}

impl Message {
    /// Returns the variant name as a static string slice.
    ///
    /// We need to avoid allocation for debug logging, when we don't
    /// want to clone message.
    pub fn message_type(&self) -> &'static str {
        match self {
            Message::Inventory(_) => "Inventory",
            Message::NotFound(_) => "NotFound",
            Message::GetShareHeaders(_) => "GetShareHeaders",
            Message::GetShareBlocks(_, _) => "GetShareBlocks",
            Message::ShareHeaders(_) => "ShareHeaders",
            Message::ShareBlock(..) => "ShareBlock",
            Message::GetData(_) => "GetData",
            Message::Transaction(_) => "Transaction",
            Message::Handshake(_) => "Handshake",
            Message::WeakShare(_) => "WeakShare",
            Message::ShareWithWeakHashes(..) => "ShareWithWeakHashes",
            Message::ShareWithoutPayouts(..) => "ShareWithoutPayouts",
            Message::GetCarriedWeakShares(..) => "GetCarriedWeakShares",
            Message::CarriedWeakShares(..) => "CarriedWeakShares",
            Message::OutOfBand(message) => message.message_type(),
            Message::Ack => "Ack",
        }
    }

    /// Size of the message's consensus encoding, the payload a `RawMessage`
    /// frames, measured without allocating.
    pub fn encoded_size(&self) -> usize {
        self.consensus_encode(&mut bitcoin::io::sink())
            .unwrap_or(usize::MAX)
    }
}

impl Display for Message {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message_type())
    }
}

/// A `ShareHeaders` response: headers, each with the coinbase merkle branch
/// its `CoinbaseProof` is checked against.
///
/// Each header leaves out its bitcoin merkle root when its proof and branch
/// give it back, which they do for every share but genesis: the receiver
/// derives the root, and a forged proof derives a root whose bitcoin header
/// fails its proof-of-work check.
///
/// Shares mined on one block template share a branch, so each distinct branch
/// is sent once in `branches` and every header names its branch by index. The
/// table belongs to this message alone: a header never refers to another
/// message's table, so dropped, reordered or retried responses cannot leave a
/// header without its branch. Decoding rejects an index outside the table, so
/// `branch` never fails on a decoded batch.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ShareHeaderBatch {
    headers: Vec<ShareHeader>,
    /// Index into `branches` for the header at the same position.
    branch_indexes: Vec<u16>,
    branches: Vec<Vec<TxMerkleNode>>,
    /// Bitcoin Cash headers a receiver needs to place the shares' BCH prevs,
    /// oldest first (`shares::bch_carried_headers`); empty on Bitcoin.
    bch_headers: Vec<Header>,
}

impl ShareHeaderBatch {
    /// Build a batch from headers and their coinbase merkle branches,
    /// storing each distinct branch once.
    pub fn from_headers_with_branches(entries: Vec<(ShareHeader, Vec<TxMerkleNode>)>) -> Self {
        let mut headers = Vec::with_capacity(entries.len());
        let mut branch_indexes = Vec::with_capacity(entries.len());
        let mut branches: Vec<Vec<TxMerkleNode>> = Vec::new();
        let mut index_of_branch: HashMap<Vec<TxMerkleNode>, u16> =
            HashMap::with_capacity(entries.len());
        for (header, branch) in entries {
            let index = match index_of_branch.get(&branch) {
                Some(index) => *index,
                None => {
                    let index = branches.len() as u16;
                    index_of_branch.insert(branch.clone(), index);
                    branches.push(branch);
                    index
                }
            };
            headers.push(header);
            branch_indexes.push(index);
        }
        Self {
            headers,
            branch_indexes,
            branches,
            bch_headers: Vec::new(),
        }
    }

    /// This batch carrying `bch_headers`.
    pub fn with_bch_headers(mut self, bch_headers: Vec<Header>) -> Self {
        self.bch_headers = bch_headers;
        self
    }

    /// The Bitcoin Cash headers carried, oldest first.
    pub fn bch_headers(&self) -> &[Header] {
        &self.bch_headers
    }

    /// The headers, in message order.
    pub fn headers(&self) -> &[ShareHeader] {
        &self.headers
    }

    /// The coinbase merkle branch of the header at `position`.
    pub fn branch(&self, position: usize) -> &[TxMerkleNode] {
        &self.branches[self.branch_indexes[position] as usize]
    }

    /// Number of distinct branches carried.
    pub fn branch_count(&self) -> usize {
        self.branches.len()
    }

    /// Each header's hash with its branch, for storing the branches of
    /// headers held without their bodies.
    pub fn blockhashes_with_branches(&self) -> Vec<(BlockHash, Vec<TxMerkleNode>)> {
        self.headers
            .iter()
            .enumerate()
            .map(|(position, header)| (header.block_hash(), self.branch(position).to_vec()))
            .collect()
    }

    pub fn len(&self) -> usize {
        self.headers.len()
    }

    pub fn is_empty(&self) -> bool {
        self.headers.is_empty()
    }
}

impl Encodable for ShareHeaderBatch {
    #[inline]
    fn consensus_encode<W: Write + ?Sized>(&self, w: &mut W) -> Result<usize, bitcoin::io::Error> {
        let mut len = VarInt::from(self.branches.len()).consensus_encode(w)?;
        for branch in &self.branches {
            len += VarInt::from(branch.len()).consensus_encode(w)?;
            for node in branch {
                len += node.consensus_encode(w)?;
            }
        }
        len += VarInt::from(self.headers.len()).consensus_encode(w)?;
        for (header, branch_index) in self.headers.iter().zip(&self.branch_indexes) {
            let branch = &self.branches[*branch_index as usize];
            let root_is_derivable = header.coinbase_proof.merkle_root(header, branch).ok()
                == Some(header.bitcoin_header.merkle_root);
            len += branch_index.consensus_encode(w)?;
            len += (!root_is_derivable).consensus_encode(w)?;
            len += header.consensus_encode_with(w, !root_is_derivable)?;
        }
        Ok(len)
    }
}

impl Decodable for ShareHeaderBatch {
    #[inline]
    fn consensus_decode_from_finite_reader<R: Read + ?Sized>(
        r: &mut R,
    ) -> Result<Self, encode::Error> {
        // The reader is bounded by MAX_P2P_MESSAGE_SIZE, but an empty branch
        // costs one byte there and a Vec here, so both counts are capped
        // before anything is allocated.
        let branch_count = VarInt::consensus_decode(r)?.0 as usize;
        if branch_count > MAX_SHARE_HEADER_BATCH_LENGTH {
            return Err(encode::Error::ParseFailed(
                "Share header batch has too many branches",
            ));
        }
        let mut branches = Vec::with_capacity(branch_count);
        for _ in 0..branch_count {
            let node_count = VarInt::consensus_decode(r)?.0 as usize;
            if node_count > MAX_COINBASE_MERKLE_BRANCH_LENGTH {
                return Err(encode::Error::ParseFailed(
                    "Coinbase merkle branch too long",
                ));
            }
            let mut branch = Vec::with_capacity(node_count);
            for _ in 0..node_count {
                branch.push(TxMerkleNode::consensus_decode(r)?);
            }
            branches.push(branch);
        }
        let header_count = VarInt::consensus_decode(r)?.0 as usize;
        if header_count > MAX_SHARE_HEADER_BATCH_LENGTH {
            return Err(encode::Error::ParseFailed(
                "Share header batch has too many headers",
            ));
        }
        let mut headers = Vec::with_capacity(header_count);
        let mut branch_indexes = Vec::with_capacity(header_count);
        for _ in 0..header_count {
            let branch_index = u16::consensus_decode(r)?;
            let branch: &Vec<TxMerkleNode> =
                branches
                    .get(branch_index as usize)
                    .ok_or(encode::Error::ParseFailed(
                        "Share header names a branch outside the batch",
                    ))?;
            let includes_bitcoin_merkle_root = bool::consensus_decode(r)?;
            let mut header = ShareHeader::consensus_decode_with(r, includes_bitcoin_merkle_root)?;
            if !includes_bitcoin_merkle_root {
                header.bitcoin_header.merkle_root = header
                    .coinbase_proof
                    .merkle_root(&header, branch)
                    .map_err(|_| {
                        encode::Error::ParseFailed("Cannot derive share header bitcoin merkle root")
                    })?;
            }
            headers.push(header);
            branch_indexes.push(branch_index);
        }
        Ok(Self {
            headers,
            branch_indexes,
            branches,
            bch_headers: Vec::new(),
        })
    }

    #[inline]
    fn consensus_decode<R: Read + ?Sized>(r: &mut R) -> Result<Self, encode::Error> {
        Self::consensus_decode_from_finite_reader(&mut r.take(MAX_P2P_MESSAGE_SIZE as u64))
    }
}

/// A share block whose carried weak shares are listed by proof-of-work hash
/// instead of sent whole: how a node relays a new Bitcoin Cash share's weak
/// shares (`Message::ShareWithWeakHashes`, and inside
/// [`ShareWithoutPayouts`] for a share with large payouts).
///
/// Its peers have most of those weak shares already, from the weak share
/// gossip, so the share message no longer grows with every weak share it
/// carries. The few a peer probably lacks, the ones still spreading, also go
/// whole beside the list (`prefilled`, as BIP152's prefilled transactions),
/// so the peer need not ask for them. A P2P message, not a share-chain rule:
/// the share, its header and its weak root are the same, and the receiver
/// rebuilds the body and checks it exactly as a share sent whole.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShareWithWeakHashes {
    /// The share, with no weak shares in its body.
    share_block: ShareBlock,
    /// The proof-of-work hashes of the weak shares it carries, in the order
    /// carried, prefilled ones included.
    weak_hashes: Vec<BlockHash>,
    /// Some of those weak shares whole, in the order carried: the ones the
    /// sender judged its peers likely to lack.
    prefilled: Vec<WeakShare>,
}

impl ShareWithWeakHashes {
    /// `share_block` with its weak shares listed by proof-of-work hash, none
    /// of them prefilled.
    pub fn new(share_block: ShareBlock) -> Self {
        Self::prefilling(share_block, |_| false)
    }

    /// `share_block` with its weak shares listed by proof-of-work hash, and
    /// those `prefill` picks also sent whole.
    pub fn prefilling(mut share_block: ShareBlock, prefill: impl Fn(&WeakShare) -> bool) -> Self {
        let weak_shares = std::mem::take(&mut share_block.weak_shares);
        let weak_hashes = weak_shares.iter().map(WeakShare::pow_hash).collect();
        Self {
            share_block,
            weak_hashes,
            prefilled: weak_shares.into_iter().filter(prefill).collect(),
        }
    }

    /// The share's hash, its header's.
    pub fn block_hash(&self) -> BlockHash {
        self.share_block.block_hash()
    }

    /// The share, with no weak shares in its body.
    pub fn share_block(&self) -> &ShareBlock {
        &self.share_block
    }

    /// The proof-of-work hashes of the weak shares it carries, in order.
    pub fn weak_hashes(&self) -> &[BlockHash] {
        &self.weak_hashes
    }

    /// The weak shares sent whole beside the list.
    pub fn prefilled(&self) -> &[WeakShare] {
        &self.prefilled
    }

    /// Take the weak shares sent whole, leaving none.
    pub fn take_prefilled(&mut self) -> Vec<WeakShare> {
        std::mem::take(&mut self.prefilled)
    }

    /// The share with `weak_shares` in its body, which the caller filled in
    /// the order of [`Self::weak_hashes`].
    pub fn with_weak_shares(self, weak_shares: Vec<WeakShare>) -> ShareBlock {
        ShareBlock {
            weak_shares,
            ..self.share_block
        }
    }

    /// The share with no weak shares in its body.
    pub fn into_unfilled(self) -> ShareBlock {
        self.share_block
    }
}

impl Encodable for ShareWithWeakHashes {
    fn consensus_encode<W: Write + ?Sized>(&self, w: &mut W) -> Result<usize, bitcoin::io::Error> {
        let mut len = self.share_block.consensus_encode(w)?;
        len += encode_weak_hashes(&self.weak_hashes, w)?;
        len += VarInt::from(self.prefilled.len()).consensus_encode(w)?;
        for weak_share in &self.prefilled {
            len += weak_share.consensus_encode(w)?;
        }
        Ok(len)
    }
}

impl Decodable for ShareWithWeakHashes {
    fn consensus_decode<R: Read + ?Sized>(r: &mut R) -> Result<Self, encode::Error> {
        let share_block = ShareBlock::consensus_decode(r)?;
        if !share_block.weak_shares.is_empty() || share_block.pruned_weak_shares.is_some() {
            return Err(encode::Error::ParseFailed(
                "A share with weak hashes carries weak shares in its body",
            ));
        }
        Ok(Self {
            share_block,
            weak_hashes: decode_weak_hashes(r)?,
            prefilled: decode_whole_weak_shares(r)?,
        })
    }
}

/// A Bitcoin Cash share relayed without the outputs of its Bitcoin Cash
/// coinbase: how a node relays a new share whose outputs take at least
/// `RELAY_WITHOUT_PAYOUTS_MIN_BYTES` (`Message::ShareWithoutPayouts`).
///
/// Every node rebuilds a share's coinbase from its own PPLNS window to
/// validate it, so a relayed share can leave the outputs out: output 0 comes
/// from the header's merge-mining fields, the payouts and the payout tree
/// from the window anchored at the share's parent, and the commitment and
/// locktime from the header. The payouts are one output per payee and most
/// of a large share's bytes, so the message no longer grows with them. The
/// coinbase keeps its input, whose scriptSig holds what the header cannot
/// give (aux flags, extranonce, nanosecond timestamp and pool signature),
/// and the message keeps the outputs' total, which the payouts divide: what
/// a weak share carries of its coinbase, and what a P2Pool v1 share carried
/// in place of its generation transaction. Its weak shares are listed by
/// hash as in [`ShareWithWeakHashes`].
///
/// A P2P message, not a share-chain rule: the share, its header and its
/// coinbase are the same, and the receiver goes on only with a rebuilt
/// coinbase whose txid is the one the header's coinbase proof gives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShareWithoutPayouts {
    /// The share with its weak shares listed by hash and no outputs in its
    /// Bitcoin Cash coinbase.
    share: ShareWithWeakHashes,
    /// The total of the coinbase's outputs in satoshis.
    coinbase_value: u64,
}

impl ShareWithoutPayouts {
    /// `share` with the outputs of its Bitcoin Cash coinbase left out and
    /// their total kept. A total past `u64::MAX` is kept as `u64::MAX`: no
    /// coinbase paying that much is valid, and its rebuild fails, so the
    /// receiver asks for the share whole.
    pub fn new(mut share: ShareWithWeakHashes) -> Self {
        let coinbase = &mut share.share_block.bitcoin_coinbase;
        let coinbase_value = coinbase
            .output
            .iter()
            .map(|output| output.value.to_sat())
            .fold(0, u64::saturating_add);
        coinbase.output = Vec::new();
        Self {
            share,
            coinbase_value,
        }
    }

    /// The share's hash, its header's.
    pub fn block_hash(&self) -> BlockHash {
        self.share.block_hash()
    }

    /// The share as sent: no weak shares in its body and no outputs in its
    /// Bitcoin Cash coinbase.
    pub fn share_block(&self) -> &ShareBlock {
        self.share.share_block()
    }

    /// The total of the coinbase's outputs in satoshis.
    pub fn coinbase_value(&self) -> u64 {
        self.coinbase_value
    }

    /// The weak shares sent whole beside the list of hashes.
    pub fn prefilled(&self) -> &[WeakShare] {
        self.share.prefilled()
    }

    /// The share with `coinbase`, its rebuilt Bitcoin Cash coinbase, in its
    /// body, and its weak shares still listed by hash.
    pub fn with_coinbase(mut self, coinbase: Transaction) -> ShareWithWeakHashes {
        self.share.share_block.bitcoin_coinbase = coinbase;
        self.share
    }

    /// The share as sent, with no weak shares and no coinbase outputs in its
    /// body.
    pub fn into_share_block(self) -> ShareBlock {
        self.share.into_unfilled()
    }
}

impl Encodable for ShareWithoutPayouts {
    fn consensus_encode<W: Write + ?Sized>(&self, w: &mut W) -> Result<usize, bitcoin::io::Error> {
        let mut len = self.share.consensus_encode(w)?;
        len += self.coinbase_value.consensus_encode(w)?;
        Ok(len)
    }
}

impl Decodable for ShareWithoutPayouts {
    fn consensus_decode<R: Read + ?Sized>(r: &mut R) -> Result<Self, encode::Error> {
        let share = ShareWithWeakHashes::consensus_decode(r)?;
        let share_block = share.share_block();
        if !share_block.header.carries_band() {
            return Err(encode::Error::ParseFailed(
                "A share without payouts needs a Bitcoin Cash share header",
            ));
        }
        if !share_block.bitcoin_coinbase.output.is_empty() {
            return Err(encode::Error::ParseFailed(
                "A share without payouts carries coinbase outputs",
            ));
        }
        Ok(Self {
            share,
            coinbase_value: u64::consensus_decode(r)?,
        })
    }
}

/// Write weak share proof-of-work hashes: a count, then each hash.
fn encode_weak_hashes<W: Write + ?Sized>(
    hashes: &[BlockHash],
    w: &mut W,
) -> Result<usize, bitcoin::io::Error> {
    let mut len = VarInt::from(hashes.len()).consensus_encode(w)?;
    for hash in hashes {
        len += hash.consensus_encode(w)?;
    }
    Ok(len)
}

/// Read weak share proof-of-work hashes, refusing more than one share may
/// carry (`WEAK_CAP`) before allocating.
fn decode_weak_hashes<R: Read + ?Sized>(r: &mut R) -> Result<Vec<BlockHash>, encode::Error> {
    let count = VarInt::consensus_decode(r)?.0 as usize;
    if count > WEAK_CAP {
        return Err(encode::Error::ParseFailed(
            "More weak share hashes than a share carries",
        ));
    }
    let mut hashes = Vec::with_capacity(count);
    for _ in 0..count {
        hashes.push(BlockHash::consensus_decode(r)?);
    }
    Ok(hashes)
}

/// Write carried Bitcoin Cash headers: a count, then each 80-byte header.
fn encode_bch_headers<W: Write + ?Sized>(
    headers: &[Header],
    w: &mut W,
) -> Result<usize, bitcoin::io::Error> {
    let mut len = VarInt::from(headers.len()).consensus_encode(w)?;
    for header in headers {
        len += header.consensus_encode(w)?;
    }
    Ok(len)
}

/// Read carried Bitcoin Cash headers, refusing more than
/// `MAX_CARRIED_BCH_HEADERS` before allocating, and an empty list, which a
/// sender writes with the plain discriminant instead.
fn decode_bch_headers<R: Read + ?Sized>(r: &mut R) -> Result<Vec<Header>, encode::Error> {
    let count = VarInt::consensus_decode(r)?.0 as usize;
    if count == 0 || count > MAX_CARRIED_BCH_HEADERS {
        return Err(encode::Error::ParseFailed(
            "Bitcoin Cash header count outside 1 to 128",
        ));
    }
    let mut headers = Vec::with_capacity(count);
    for _ in 0..count {
        headers.push(Header::consensus_decode(r)?);
    }
    Ok(headers)
}

/// Read carried Bitcoin Cash headers that may be none, as a share without
/// payouts has them, refusing more than `MAX_CARRIED_BCH_HEADERS` before
/// allocating.
fn decode_optional_bch_headers<R: Read + ?Sized>(r: &mut R) -> Result<Vec<Header>, encode::Error> {
    let count = VarInt::consensus_decode(r)?.0 as usize;
    if count > MAX_CARRIED_BCH_HEADERS {
        return Err(encode::Error::ParseFailed(
            "Bitcoin Cash header count above 128",
        ));
    }
    let mut headers = Vec::with_capacity(count);
    for _ in 0..count {
        headers.push(Header::consensus_decode(r)?);
    }
    Ok(headers)
}

/// Read whole weak shares, the prefilled ones of a share with weak hashes or
/// a `CarriedWeakShares` answer, refusing more than one share may carry
/// (`WEAK_CAP`) before allocating.
fn decode_whole_weak_shares<R: Read + ?Sized>(r: &mut R) -> Result<Vec<WeakShare>, encode::Error> {
    let count = VarInt::consensus_decode(r)?.0 as usize;
    if count > WEAK_CAP {
        return Err(encode::Error::ParseFailed(
            "More weak shares than a share carries",
        ));
    }
    let mut weak_shares = Vec::with_capacity(count);
    for _ in 0..count {
        weak_shares.push(WeakShare::consensus_decode(r)?);
    }
    Ok(weak_shares)
}

impl Message {
    /// Encode the message in the layout `version` uses on the wire.
    ///
    /// Only `GetShareHeaders` differs between versions today; every other
    /// message encodes the same for all versions.
    pub fn consensus_encode_with_version<W: Write + ?Sized>(
        &self,
        version: ProtocolVersion,
        w: &mut W,
    ) -> Result<usize, bitcoin::io::Error> {
        use message_discriminants::*;
        match self {
            Message::Inventory(inv) => {
                let mut len = INVENTORY.consensus_encode(w)?;
                len += inv.consensus_encode(w)?;
                Ok(len)
            }
            Message::NotFound(get_data) => {
                let mut len = NOT_FOUND.consensus_encode(w)?;
                len += get_data.consensus_encode(w)?;
                Ok(len)
            }
            Message::GetShareHeaders(request) => {
                let mut len = GET_SHARE_HEADERS.consensus_encode(w)?;
                len += request.consensus_encode_with_version(version, w)?;
                Ok(len)
            }
            Message::GetShareBlocks(hashes, stop) => {
                let mut len = GET_SHARE_BLOCKS.consensus_encode(w)?;
                len += hashes.consensus_encode(w)?;
                len += stop.consensus_encode(w)?;
                Ok(len)
            }
            Message::ShareHeaders(headers) if headers.bch_headers.is_empty() => {
                let mut len = SHARE_HEADERS.consensus_encode(w)?;
                len += headers.consensus_encode(w)?;
                Ok(len)
            }
            Message::ShareHeaders(headers) => {
                let mut len = SHARE_HEADERS_WITH_BCH.consensus_encode(w)?;
                len += encode_bch_headers(&headers.bch_headers, w)?;
                len += headers.consensus_encode(w)?;
                Ok(len)
            }
            Message::ShareBlock(block, bch_headers) if bch_headers.is_empty() => {
                let mut len = SHARE_BLOCK.consensus_encode(w)?;
                len += block.consensus_encode(w)?;
                Ok(len)
            }
            Message::ShareBlock(block, bch_headers) => {
                let mut len = SHARE_BLOCK_WITH_BCH.consensus_encode(w)?;
                len += encode_bch_headers(bch_headers, w)?;
                len += block.consensus_encode(w)?;
                Ok(len)
            }
            Message::GetData(data) => {
                let mut len = GET_DATA.consensus_encode(w)?;
                len += data.consensus_encode(w)?;
                Ok(len)
            }
            Message::Transaction(tx) => {
                let mut len = TRANSACTION.consensus_encode(w)?;
                len += tx.consensus_encode(w)?;
                Ok(len)
            }
            Message::Handshake(handshake_data) => {
                let mut len = match handshake_data.message_version {
                    Some(_) => HANDSHAKE_WITH_MESSAGE_VERSION.consensus_encode(w)?,
                    None => HANDSHAKE.consensus_encode(w)?,
                };
                len += handshake_data.tip_height.consensus_encode(w)?;
                len += handshake_data.tip_hash.consensus_encode(w)?;
                if let Some(message_version) = handshake_data.message_version {
                    len += message_version.consensus_encode(w)?;
                }
                Ok(len)
            }
            Message::WeakShare(weak_share) => {
                let mut len = WEAK_SHARE.consensus_encode(w)?;
                len += weak_share.consensus_encode(w)?;
                Ok(len)
            }
            Message::ShareWithWeakHashes(share, bch_headers) => {
                let mut len = SHARE_WITH_WEAK_HASHES.consensus_encode(w)?;
                len += encode_bch_headers(bch_headers, w)?;
                len += share.consensus_encode(w)?;
                Ok(len)
            }
            Message::ShareWithoutPayouts(share, bch_headers) => {
                let mut len = SHARE_WITHOUT_PAYOUTS.consensus_encode(w)?;
                len += encode_bch_headers(bch_headers, w)?;
                len += share.consensus_encode(w)?;
                Ok(len)
            }
            Message::GetCarriedWeakShares(share_hash, weak_hashes) => {
                let mut len = GET_CARRIED_WEAK_SHARES.consensus_encode(w)?;
                len += share_hash.consensus_encode(w)?;
                len += encode_weak_hashes(weak_hashes, w)?;
                Ok(len)
            }
            Message::CarriedWeakShares(share_hash, weak_shares) => {
                let mut len = CARRIED_WEAK_SHARES.consensus_encode(w)?;
                len += share_hash.consensus_encode(w)?;
                len += VarInt::from(weak_shares.len()).consensus_encode(w)?;
                for weak_share in weak_shares {
                    len += weak_share.consensus_encode(w)?;
                }
                Ok(len)
            }
            Message::OutOfBand(message) => {
                let mut len = OUT_OF_BAND.consensus_encode(w)?;
                len += message.consensus_encode(w)?;
                Ok(len)
            }
            Message::Ack => {
                let len = ACK.consensus_encode(w)?;
                Ok(len)
            }
        }
    }

    /// Decode a message in the layout `version` uses on the wire. A decoded
    /// `GetShareHeaders` records `version` as its stream's protocol version.
    pub fn consensus_decode_with_version<R: Read + ?Sized>(
        version: ProtocolVersion,
        r: &mut R,
    ) -> Result<Self, encode::Error> {
        use message_discriminants::*;
        let disc = u8::consensus_decode(r)?;
        match disc {
            INVENTORY => Ok(Message::Inventory(InventoryMessage::consensus_decode(r)?)),
            NOT_FOUND => Ok(Message::NotFound(GetData::consensus_decode(r)?)),
            GET_SHARE_HEADERS => Ok(Message::GetShareHeaders(
                GetShareHeaders::consensus_decode_with_version(version, r)?,
            )),
            GET_SHARE_BLOCKS => Ok(Message::GetShareBlocks(
                Vec::<BlockHash>::consensus_decode(r)?,
                BlockHash::consensus_decode(r)?,
            )),
            SHARE_HEADERS => Ok(Message::ShareHeaders(ShareHeaderBatch::consensus_decode(
                r,
            )?)),
            SHARE_HEADERS_WITH_BCH => {
                let bch_headers = decode_bch_headers(r)?;
                Ok(Message::ShareHeaders(
                    ShareHeaderBatch::consensus_decode(r)?.with_bch_headers(bch_headers),
                ))
            }
            SHARE_BLOCK => Ok(Message::ShareBlock(
                ShareBlock::consensus_decode(r)?,
                Vec::new(),
            )),
            SHARE_BLOCK_WITH_BCH => {
                let bch_headers = decode_bch_headers(r)?;
                Ok(Message::ShareBlock(
                    ShareBlock::consensus_decode(r)?,
                    bch_headers,
                ))
            }
            GET_DATA => Ok(Message::GetData(GetData::consensus_decode(r)?)),
            TRANSACTION => Ok(Message::Transaction(
                bitcoin::Transaction::consensus_decode(r)?,
            )),
            HANDSHAKE => Ok(Message::Handshake(HandshakeData {
                tip_height: u32::consensus_decode(r)?,
                tip_hash: BlockHash::consensus_decode(r)?,
                message_version: None,
            })),
            HANDSHAKE_WITH_MESSAGE_VERSION => Ok(Message::Handshake(HandshakeData {
                tip_height: u32::consensus_decode(r)?,
                tip_hash: BlockHash::consensus_decode(r)?,
                message_version: Some(u32::consensus_decode(r)?),
            })),
            WEAK_SHARE => Ok(Message::WeakShare(WeakShare::consensus_decode(r)?)),
            SHARE_WITH_WEAK_HASHES => {
                let bch_headers = decode_optional_bch_headers(r)?;
                Ok(Message::ShareWithWeakHashes(
                    ShareWithWeakHashes::consensus_decode(r)?,
                    bch_headers,
                ))
            }
            SHARE_WITHOUT_PAYOUTS => {
                let bch_headers = decode_optional_bch_headers(r)?;
                Ok(Message::ShareWithoutPayouts(
                    ShareWithoutPayouts::consensus_decode(r)?,
                    bch_headers,
                ))
            }
            GET_CARRIED_WEAK_SHARES => Ok(Message::GetCarriedWeakShares(
                BlockHash::consensus_decode(r)?,
                decode_weak_hashes(r)?,
            )),
            CARRIED_WEAK_SHARES => Ok(Message::CarriedWeakShares(
                BlockHash::consensus_decode(r)?,
                decode_whole_weak_shares(r)?,
            )),
            OUT_OF_BAND => Ok(Message::OutOfBand(OutOfBandMessage::consensus_decode(r)?)),
            ACK => Ok(Message::Ack),
            _ => Err(encode::Error::ParseFailed("Invalid Message discriminant")),
        }
    }
}

/// Encodes for the newest protocol version. Streams encode for their
/// negotiated version through [`Message::consensus_encode_with_version`].
impl Encodable for Message {
    fn consensus_encode<W: Write + ?Sized>(&self, w: &mut W) -> Result<usize, bitcoin::io::Error> {
        self.consensus_encode_with_version(ProtocolVersion::V1_1, w)
    }
}

/// Decodes the newest protocol version's layout. Streams decode their
/// negotiated version through [`Message::consensus_decode_with_version`].
impl Decodable for Message {
    fn consensus_decode<R: Read + ?Sized>(r: &mut R) -> Result<Self, encode::Error> {
        Self::consensus_decode_with_version(ProtocolVersion::V1_1, r)
    }
}

impl Encodable for RawMessage {
    fn consensus_encode<W: Write + ?Sized>(&self, w: &mut W) -> Result<usize, bitcoin::io::Error> {
        let mut len = 0;
        len += self.payload_len.consensus_encode(w)?;
        len += self.checksum.consensus_encode(w)?;
        len += self
            .payload
            .consensus_encode_with_version(self.protocol_version, w)?;
        Ok(len)
    }
}

/// Decodes the newest protocol version's layout. A payload with bytes left
/// over after the message is rejected with `ParseFailed`.
impl Decodable for RawMessage {
    fn consensus_decode<R: Read + ?Sized>(r: &mut R) -> Result<Self, encode::Error> {
        // Read header
        let payload_len: u32 = Decodable::consensus_decode(r)?;
        let expected_checksum: [u8; 4] = Decodable::consensus_decode(r)?;

        // Reject an oversized advertised length before allocating, so a
        // malicious peer cannot trigger a multi-gigabyte allocation / OOM.
        if payload_len as usize > MAX_P2P_MESSAGE_SIZE {
            return Err(encode::Error::ParseFailed(
                "Payload length exceeds maximum message size",
            ));
        }

        // Read payload into buffer
        let mut payload_bytes = vec![0u8; payload_len as usize];
        r.read_exact(&mut payload_bytes)?;

        // Verify checksum
        let hash = sha256d::Hash::hash(&payload_bytes);
        let actual_checksum = [hash[0], hash[1], hash[2], hash[3]];
        if actual_checksum != expected_checksum {
            return Err(encode::Error::ParseFailed("Checksum mismatch"));
        }

        let mut payload_reader = &payload_bytes[..];
        let payload = Message::consensus_decode(&mut payload_reader)?;
        if !payload_reader.is_empty() {
            return Err(encode::Error::ParseFailed(
                "Trailing bytes after P2P message",
            ));
        }

        Ok(RawMessage {
            payload_len,
            checksum: expected_checksum,
            payload,
            protocol_version: ProtocolVersion::V1_1,
        })
    }
}

/// The inventory message used to tell a peer what we have in our inventory.
/// The message can be used to tell the peer about share headers, blocks, or transactions that this peer has.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InventoryMessage {
    BlockHashes(Vec<BlockHash>),
    TransactionHashes(Txids),
    /// Proof-of-work hashes of weak shares the sender has in its pool.
    /// A peer fetches each one it does not already have, once.
    WeakShareHashes(Vec<BlockHash>),
}

impl Encodable for InventoryMessage {
    fn consensus_encode<W: Write + ?Sized>(&self, w: &mut W) -> Result<usize, bitcoin::io::Error> {
        use inventory_discriminants::*;
        match self {
            InventoryMessage::BlockHashes(hashes) => {
                let mut len = BLOCK_HASHES.consensus_encode(w)?;
                len += hashes.consensus_encode(w)?;
                Ok(len)
            }
            InventoryMessage::TransactionHashes(txids) => {
                let mut len = TRANSACTION_HASHES.consensus_encode(w)?;
                len += txids.consensus_encode(w)?;
                Ok(len)
            }
            InventoryMessage::WeakShareHashes(hashes) => {
                let mut len = WEAK_SHARE_HASHES.consensus_encode(w)?;
                len += hashes.consensus_encode(w)?;
                Ok(len)
            }
        }
    }
}

impl Decodable for InventoryMessage {
    fn consensus_decode<R: Read + ?Sized>(r: &mut R) -> Result<Self, encode::Error> {
        use inventory_discriminants::*;
        let disc = u8::consensus_decode(r)?;
        match disc {
            BLOCK_HASHES => Ok(InventoryMessage::BlockHashes(
                Vec::<BlockHash>::consensus_decode(r)?,
            )),
            TRANSACTION_HASHES => Ok(InventoryMessage::TransactionHashes(
                Txids::consensus_decode(r)?,
            )),
            WEAK_SHARE_HASHES => Ok(InventoryMessage::WeakShareHashes(
                Vec::<BlockHash>::consensus_decode(r)?,
            )),
            _ => Err(encode::Error::ParseFailed(
                "Invalid InventoryMessage discriminant",
            )),
        }
    }
}

/// Message for requesting data from peers
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum GetData {
    Block(BlockHash),
    Txid(Txid),
    /// The weak share whose proof-of-work hash is this.
    WeakShare(BlockHash),
}

impl Encodable for GetData {
    fn consensus_encode<W: Write + ?Sized>(&self, w: &mut W) -> Result<usize, bitcoin::io::Error> {
        use getdata_discriminants::*;
        match self {
            GetData::Block(hash) => {
                let mut len = BLOCK.consensus_encode(w)?;
                len += hash.consensus_encode(w)?;
                Ok(len)
            }
            GetData::Txid(txid) => {
                let mut len = TXID.consensus_encode(w)?;
                len += txid.consensus_encode(w)?;
                Ok(len)
            }
            GetData::WeakShare(hash) => {
                let mut len = WEAK_SHARE.consensus_encode(w)?;
                len += hash.consensus_encode(w)?;
                Ok(len)
            }
        }
    }
}

impl Decodable for GetData {
    fn consensus_decode<R: Read + ?Sized>(r: &mut R) -> Result<Self, encode::Error> {
        use getdata_discriminants::*;
        let disc = u8::consensus_decode(r)?;
        match disc {
            BLOCK => Ok(GetData::Block(BlockHash::consensus_decode(r)?)),
            TXID => Ok(GetData::Txid(Txid::consensus_decode(r)?)),
            WEAK_SHARE => Ok(GetData::WeakShare(BlockHash::consensus_decode(r)?)),
            _ => Err(encode::Error::ParseFailed("Invalid GetData discriminant")),
        }
    }
}

/// How many Bitcoin Cash headers a `ShareBlock` message of `share_block`
/// carries without going over `MAX_P2P_MESSAGE_SIZE`: all
/// `MAX_CARRIED_BCH_HEADERS`, or fewer beside a body near the cap (the
/// largest Bitcoin Cash share leaves room for about 88). A share relayed in
/// a compact form is smaller: it goes as `ShareWithoutPayouts` once its
/// coinbase outputs reach `RELAY_WITHOUT_PAYOUTS_MIN_BYTES`, and as
/// `ShareWithWeakHashes` only below that, far under the cap.
pub fn carried_header_room(share_block: &ShareBlock) -> usize {
    let framing = 1 + VarInt::from(MAX_CARRIED_BCH_HEADERS).size();
    let free =
        MAX_P2P_MESSAGE_SIZE.saturating_sub(share_block.encoded_size().saturating_add(framing));
    (free / Header::SIZE).min(MAX_CARRIED_BCH_HEADERS)
}

#[cfg(test)]
mod tests;
