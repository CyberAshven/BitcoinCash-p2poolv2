// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use bitcoin::consensus::Encodable;
use bitcoin::hashes::{Hash, sha256d};
use libp2p::futures::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use libp2p::request_response::{Codec, OutboundFailure};
use std::io;

use crate::accounting::payout::coinbase_budget::bch_payout_rule_tag;
use crate::accounting::payout::payout_levels::BCH_PAYOUT_LEVELS_RULE_TAG;
use crate::accounting::payout::sharechain_pplns::payout_rights::BCH_PAYOUT_HOLDER_RULE_TAG;
use crate::accounting::payout::sharechain_pplns::pplns_window::{
    BCH_COINBASE_MATURITY, BCH_FOUND_BLOCK_RULE_TAG, BCH_GENESIS_UNPAID_RULE_TAG,
    BCH_MAIN_CHAIN_RULE_TAG, BCH_PER_SHARE_CUTS_RULE_TAG, BCH_PPLNS_WINDOW_BLOCKS,
    BCH_WORK_WEIGHT_RULE_TAG, bch_depth_rule_tag,
};
use crate::config::Chain;
use crate::node::messages::{MAX_P2P_MESSAGE_SIZE, Message, RawMessage};
use crate::pool_difficulty::BCH_ASERT_ANCHOR_TAG;
use crate::shares::band::BCH_BAND_RULE_TAG;
use crate::shares::bch_headers::BCH_CURRENT_CHAIN_RULE_TAG;
use crate::shares::bch_message_spend::BCH_SIGNED_LINES_RULE_TAG;
use crate::shares::bch_script::BCH_SHARE_TRADE_RULE_TAG;
use crate::shares::canonical_compact::BCH_CANONICAL_TARGETS_RULE_TAG;
use crate::shares::coinbase_limit::BCH_COINBASE_LIMIT_RULE_TAG;
use crate::shares::coinbase_proof::bch_merkle_rule_tag;
use crate::shares::merge_mining::BCH_MERGE_MINING_RULE_TAG;
use crate::shares::share_version::BCH_SHARE_VERSION_RULE_TAG;
use crate::shares::validation::{
    BCH_DONATION_ANY_ADDRESS_RULE_TAG, BCH_NO_SEGWIT_RULE_TAG, BCH_PAYOUT_SCRIPT_RULE_TAG,
    BCH_SHARE_BODY_RULE_TAG, BCH_UNCLE_COINBASE_RULE_TAG, BCH_UNCLE_ONCE_RULE_TAG,
    bch_sig_checks_rule_tag,
};
use crate::shares::weak::BCH_WEAK_SHARE_RULE_TAG;
use crate::store::organise::organise_header::BCH_OWN_WORK_RULE_TAG;
use bitcoin::BlockHash;

/// Hex characters of the share chain genesis hash carried in the protocol
/// string. Eight is ample: this separates share chains that were never meant
/// to meet, it is not a security boundary, and the Noise handshake the string
/// feeds provides the cryptographic part.
const GENESIS_TAG_LEN: usize = 8;

/// Short, stable tag identifying the share chain a node is built for.
///
/// A share chain is reset by re-anchoring its genesis, which changes this tag
/// without anyone having to remember to bump a version. Two nodes built for
/// different chains therefore cannot derive the same protocol string.
pub fn genesis_tag(genesis_hash: BlockHash) -> String {
    let mut tag = genesis_hash.to_string();
    tag.truncate(GENESIS_TAG_LEN);
    tag
}

/// Tag naming the share chain rules a Bitcoin Cash node enforces beyond
/// upstream's, or `None` on Bitcoin, whose protocol strings stay upstream's.
///
/// One segment per rule, each built from the rule's own constants, so
/// changing a rule changes the tag without anyone having to remember a
/// version bump, as re-anchoring genesis does for `genesis_tag`. A node on
/// other rules would rebuild other coinbases or refuse shares this node
/// accepts, so the two must not peer: their protocol strings differ and the
/// handshake fails. Each constant's own documentation says what its rule is.
///
/// Until mainnet starts, every rule change is a flag day: it changes this
/// tag, and each share chain starts anew. From then on a new rule is the next
/// share version (`shares::share_version`), and this tag stays, so nodes of
/// both versions keep peering while the vote runs.
/// `docs/sharechain/rule-history.md` lists the segments and when each
/// changed.
pub fn share_chain_rule_tag(chain: Chain) -> Option<String> {
    match chain {
        Chain::Bitcoin => None,
        Chain::BitcoinCash => Some(format!(
            "pplns-k{BCH_PPLNS_WINDOW_BLOCKS}-m{BCH_COINBASE_MATURITY}/{BCH_ASERT_ANCHOR_TAG}/{BCH_SHARE_TRADE_RULE_TAG}/{BCH_PAYOUT_HOLDER_RULE_TAG}/{}/{BCH_PER_SHARE_CUTS_RULE_TAG}/{BCH_UNCLE_ONCE_RULE_TAG}/{BCH_UNCLE_COINBASE_RULE_TAG}/{BCH_SHARE_BODY_RULE_TAG}/{BCH_PAYOUT_SCRIPT_RULE_TAG}/{}/{}/{}/{BCH_NO_SEGWIT_RULE_TAG}/{BCH_WORK_WEIGHT_RULE_TAG}/{BCH_MERGE_MINING_RULE_TAG}/{BCH_SHARE_VERSION_RULE_TAG}/{BCH_CURRENT_CHAIN_RULE_TAG}/{BCH_MAIN_CHAIN_RULE_TAG}/{BCH_GENESIS_UNPAID_RULE_TAG}/{BCH_BAND_RULE_TAG}/{BCH_PAYOUT_LEVELS_RULE_TAG}/{BCH_WEAK_SHARE_RULE_TAG}/{BCH_OWN_WORK_RULE_TAG}/{BCH_FOUND_BLOCK_RULE_TAG}/{BCH_DONATION_ANY_ADDRESS_RULE_TAG}/{BCH_CANONICAL_TARGETS_RULE_TAG}/{BCH_COINBASE_LIMIT_RULE_TAG}/{BCH_SIGNED_LINES_RULE_TAG}",
            bch_payout_rule_tag(),
            bch_merkle_rule_tag(),
            bch_depth_rule_tag(),
            bch_sig_checks_rule_tag(),
        )),
    }
}

/// The message segment of a Bitcoin Cash node's protocol strings, after the
/// rule tag. It names how the nodes agree on their P2P messages, and it does
/// not change when the messages do.
///
/// Until 2026-12-12 this segment named the messages themselves
/// (`weak-by-hash/without-payouts/headers-resume`), so every message change
/// was a flag day: a new segment, and old and new nodes stopped peering.
/// Each node now gives its message version in its handshake
/// (`messages::BCH_MESSAGE_VERSION`, message type
/// `HANDSHAKE_WITH_MESSAGE_VERSION`), and a newer node sends a newer message
/// only to a peer whose handshake gave a version that reads it. Message
/// version 1 is the set the old segment named. Moving to this segment was
/// the last message flag day; `docs/sharechain/rule-history.md` lists it.
///
/// Not a share-chain rule: shares and stores are the same either side.
const BCH_MESSAGES_TAG: &str = "messages-by-handshake";

/// The share chain part of every protocol string: the genesis tag, followed
/// on Bitcoin Cash by the rule tag and the message tag.
fn share_chain_segment(chain: Chain, genesis_hash: BlockHash) -> String {
    match share_chain_rule_tag(chain) {
        Some(rule_tag) => format!(
            "{}/{rule_tag}/{BCH_MESSAGES_TAG}",
            genesis_tag(genesis_hash)
        ),
        None => genesis_tag(genesis_hash),
    }
}

/// Version of the request-response protocol negotiated on a stream.
///
/// The version selects how version-dependent messages are serialized and how
/// a request is served, so a node can keep talking to peers that only know an
/// older version.
///
/// The version is independent of share chain isolation. A chain reset
/// re-anchors genesis, which changes the genesis tag in every protocol string
/// (see [`network_prologue`]); it does not need, and must not rely on, a
/// version bump.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtocolVersion {
    /// Original protocol. Header responses truncate each height to
    /// `MAX_BLOCKS_PER_HEIGHT` blocks.
    V1_0,
    /// Header responses serve every block at a height and page with a resume
    /// point inside a height.
    V1_1,
}

impl ProtocolVersion {
    /// Version segment of the protocol string.
    fn as_str(self) -> &'static str {
        match self {
            ProtocolVersion::V1_0 => "1.0.0",
            ProtocolVersion::V1_1 => "1.1.0",
        }
    }
}

/// Request-response versions this node supports, most preferred first.
///
/// Outbound streams offer the versions in this order and multistream-select
/// takes the first one the remote accepts, so two current nodes negotiate the
/// newest version and a current node falls back to 1.0.0 with an older peer.
pub const SUPPORTED_PROTOCOL_VERSIONS: [ProtocolVersion; 2] =
    [ProtocolVersion::V1_1, ProtocolVersion::V1_0];

/// Request-response versions a node on `chain` offers, most preferred first.
///
/// A Bitcoin node offers [`SUPPORTED_PROTOCOL_VERSIONS`], as upstream does.
/// A Bitcoin Cash node offers 1.1.0 alone: message version 1
/// ([`BCH_MESSAGES_TAG`]) includes 1.1.0 (`headers-resume`), so every peer
/// that can negotiate with it speaks 1.1.0, and 1.0.0 would never be picked. With one version
/// offered, an outbound stream settles on it without waiting for the peer's
/// answer (multistream-select `V1Lazy`, [`substream_negotiation`]), so a
/// relayed share leaves with the stream's first bytes, not one round trip
/// later.
pub fn protocol_versions(chain: Chain) -> &'static [ProtocolVersion] {
    match chain {
        Chain::Bitcoin => &SUPPORTED_PROTOCOL_VERSIONS,
        Chain::BitcoinCash => &[ProtocolVersion::V1_1],
    }
}

/// How a node on `chain` negotiates the protocol of a new stream, when it
/// overrides libp2p's default (`V1`, which waits one round trip for the peer
/// to accept before the first byte of the request).
///
/// A Bitcoin Cash node uses `V1Lazy`: on a stream that offers one protocol
/// (each of its protocols does, [`protocol_versions`]) the proposal and the
/// request go out together, and a peer that refuses the protocol is seen
/// when the answer is read. Every share relay, weak share and request then
/// saves one round trip per hop, which on a Tor or home link is most of the
/// hop. A Bitcoin node keeps upstream's default.
pub fn substream_negotiation(chain: Chain) -> Option<libp2p::core::upgrade::Version> {
    match chain {
        Chain::Bitcoin => None,
        Chain::BitcoinCash => Some(libp2p::core::upgrade::Version::V1Lazy),
    }
}

/// Build the network identifier for a bitcoin network and share chain.
///
/// Used as the Noise prologue and the Identify protocol version. Network
/// isolation is enforced through the network and share chain segments: nodes
/// on different networks, on share chains with different genesis blocks, or
/// on Bitcoin Cash with different rules or messages derive different
/// prologues and therefore fail the Noise handshake. The same segments are
/// carried by [`request_response_protocol_string`] and
/// [`kad_protocol_string`], so such nodes also fail to negotiate any shared
/// protocol. Centralizing construction here keeps the segments consistent
/// across the Noise prologue, Identify, request-response and Kademlia.
///
/// The string keeps its `1.0.0` suffix and does not follow the
/// request-response protocol version. Noise requires byte-identical
/// prologues, so changing it would stop old and new nodes from connecting at
/// all and leave nothing to negotiate a version over. On Bitcoin it is the
/// string v0.18 nodes use; on Bitcoin Cash the rule tag in its share chain
/// segment is what keeps nodes on different rules apart.
pub fn network_prologue(
    network: bitcoin::Network,
    chain: Chain,
    genesis_hash: BlockHash,
) -> String {
    format!(
        "/p2pool/{}/{}/1.0.0",
        network.to_core_arg(),
        share_chain_segment(chain, genesis_hash)
    )
}

/// Build the request-response protocol string for a bitcoin network, share
/// chain and protocol version.
///
/// Carries the same network and share chain segments as
/// [`network_prologue`], so nodes on different networks, or on share chains
/// with different genesis blocks or rules, fail to negotiate a stream
/// whatever version they support. Only the last segment varies with
/// `version`. The 1.0.0 string equals the one v0.18 nodes offer.
///
/// The network and share chain segments are not strictly required for 1.1.0,
/// since the Noise prologue already isolates chains, but 1.0.0 needs them for
/// compatibility and keeping them helps debugging.
pub fn request_response_protocol_string(
    network: bitcoin::Network,
    chain: Chain,
    genesis_hash: BlockHash,
    version: ProtocolVersion,
) -> String {
    format!(
        "/p2pool/{}/{}/{}",
        network.to_core_arg(),
        share_chain_segment(chain, genesis_hash),
        version.as_str()
    )
}

/// Build the Kademlia protocol string for a bitcoin network and share chain.
///
/// Kademlia uses a distinct protocol name from [`network_prologue`] but shares
/// the same network and share chain segments, so it is derived here to keep
/// both in step.
pub fn kad_protocol_string(
    network: bitcoin::Network,
    chain: Chain,
    genesis_hash: BlockHash,
) -> String {
    format!(
        "/p2pool/{}/{}/kad/1.0.0",
        network.to_core_arg(),
        share_chain_segment(chain, genesis_hash)
    )
}

// Protocol name for our request-response protocol
#[derive(Debug, Clone)]
pub struct P2PoolRequestResponseProtocol {
    name: String,
    version: ProtocolVersion,
}

impl P2PoolRequestResponseProtocol {
    /// Protocol for `version` on the given network and share chain.
    pub fn new(
        network: bitcoin::Network,
        chain: Chain,
        genesis_hash: BlockHash,
        version: ProtocolVersion,
    ) -> Self {
        Self {
            name: request_response_protocol_string(network, chain, genesis_hash, version),
            version,
        }
    }

    /// Version this protocol negotiates.
    pub fn version(&self) -> ProtocolVersion {
        self.version
    }
}

impl AsRef<str> for P2PoolRequestResponseProtocol {
    fn as_ref(&self) -> &str {
        &self.name
    }
}

// Consensus codec implementation using RawMessage for request-response protocols
#[derive(Clone)]
pub struct ConsensusCodec;

impl ConsensusCodec {
    /// Read one framed message, decoding the payload in the layout of the
    /// stream's protocol `version`. A payload with bytes left over after the
    /// message is rejected as `InvalidData`, so each message has exactly one
    /// accepted wire encoding.
    async fn read_message<T>(&self, version: ProtocolVersion, io: &mut T) -> io::Result<Message>
    where
        T: AsyncRead + Unpin + Send,
    {
        // Read header: payload_len (4) + checksum (4) = 8 bytes
        let mut header_bytes = [0u8; 8];
        io.read_exact(&mut header_bytes).await?;

        // Parse payload length and checksum from header
        let payload_len = u32::from_le_bytes([
            header_bytes[0],
            header_bytes[1],
            header_bytes[2],
            header_bytes[3],
        ]);
        let expected_checksum = [
            header_bytes[4],
            header_bytes[5],
            header_bytes[6],
            header_bytes[7],
        ];

        // Reject an oversized advertised length before allocating, so a
        // malicious peer cannot trigger a multi-gigabyte allocation / OOM.
        let payload_len = payload_len as usize;
        if payload_len > MAX_P2P_MESSAGE_SIZE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Payload length exceeds maximum message size",
            ));
        }

        // Read exactly payload_len bytes
        let mut payload_bytes = vec![0u8; payload_len];
        io.read_exact(&mut payload_bytes).await?;

        // Verify the payload checksum before decoding
        let hash = sha256d::Hash::hash(&payload_bytes);
        let actual_checksum = [hash[0], hash[1], hash[2], hash[3]];
        if actual_checksum != expected_checksum {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Checksum mismatch",
            ));
        }

        let mut payload = &payload_bytes[..];
        let message = Message::consensus_decode_with_version(version, &mut payload)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        if !payload.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Trailing bytes after P2P message",
            ));
        }

        Ok(message)
    }

    /// Write one framed message, encoding the payload in the layout of the
    /// stream's protocol `version`.
    async fn write_message<T>(
        &self,
        version: ProtocolVersion,
        io: &mut T,
        msg: Message,
    ) -> io::Result<()>
    where
        T: AsyncWrite + Unpin + Send,
    {
        let raw_msg = RawMessage::new_with_version(version, msg);
        let mut bytes = Vec::new();
        raw_msg
            .consensus_encode(&mut bytes)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        io.write_all(&bytes).await
    }
}

impl Codec for ConsensusCodec {
    type Protocol = P2PoolRequestResponseProtocol;
    type Request = Message;
    type Response = Message;

    async fn read_request<T>(
        &mut self,
        protocol: &Self::Protocol,
        io: &mut T,
    ) -> io::Result<Self::Request>
    where
        T: AsyncRead + Unpin + Send,
    {
        self.read_message(protocol.version(), io).await
    }

    async fn read_response<T>(
        &mut self,
        protocol: &Self::Protocol,
        io: &mut T,
    ) -> io::Result<Self::Response>
    where
        T: AsyncRead + Unpin + Send,
    {
        self.read_message(protocol.version(), io).await
    }

    async fn write_request<T>(
        &mut self,
        protocol: &Self::Protocol,
        io: &mut T,
        req: Self::Request,
    ) -> io::Result<()>
    where
        T: AsyncWrite + Unpin + Send,
    {
        self.write_message(protocol.version(), io, req).await
    }

    async fn write_response<T>(
        &mut self,
        protocol: &Self::Protocol,
        io: &mut T,
        res: Self::Response,
    ) -> io::Result<()>
    where
        T: AsyncWrite + Unpin + Send,
    {
        self.write_message(protocol.version(), io, res).await
    }
}

// Helper type aliases for the request-response behavior
pub type RequestResponseBehaviour = libp2p::request_response::Behaviour<ConsensusCodec>;
pub type RequestResponseEvent = libp2p::request_response::Event<Message, Message>;

// Error type for request-response failures
#[derive(Debug, thiserror::Error)]
pub enum RequestResponseError {
    #[error("Outbound request failed: {0}")]
    OutboundFailure(#[from] OutboundFailure),

    #[error("IO error: {0}")]
    Io(#[from] io::Error),
}

#[cfg(test)]
mod tests {
    use super::{
        BCH_MESSAGES_TAG, ConsensusCodec, GENESIS_TAG_LEN, P2PoolRequestResponseProtocol,
        ProtocolVersion, SUPPORTED_PROTOCOL_VERSIONS, kad_protocol_string, network_prologue,
        protocol_versions, request_response_protocol_string, share_chain_rule_tag,
        substream_negotiation,
    };
    use crate::config::Chain;
    use crate::node::messages::{GetShareHeaders, Message, RawMessage, ShareHeaderBatch};
    use crate::shares::bch_genesis;
    use crate::shares::share_block::ShareBlock;
    use crate::shares::share_version::MAX_SUPPORTED_SHARE_VERSION;
    use crate::test_utils::TestShareBlockBuilder;
    use bitcoin::consensus::{Decodable, Encodable};
    use bitcoin::hashes::{Hash, sha256d};
    use bitcoin::{BlockHash, Network, TxMerkleNode};
    use libp2p::futures::io::Cursor;
    use libp2p::request_response::Codec;
    use p2poolv2_wallet::bch_share::BchShareNetwork;
    use std::io::ErrorKind;
    use std::str::FromStr;

    /// A Bitcoin Cash protocol string without its message tag: the rule
    /// tests below take the rule segments off it one flag day at a time.
    fn rules_only(protocol_string: String) -> String {
        protocol_string.replace(&format!("/{BCH_MESSAGES_TAG}/"), "/")
    }

    /// The prologue must stay byte-identical to the string v0.18 nodes use,
    /// or the Noise handshake between old and new nodes fails.
    #[test]
    fn test_network_prologue_carries_network_and_genesis_tag() {
        let genesis_hash = ShareBlock::build_genesis_for_network(bitcoin::Network::Signet)
            .unwrap()
            .block_hash();
        let expected_tag = &genesis_hash.to_string()[..GENESIS_TAG_LEN];

        assert_eq!(
            network_prologue(bitcoin::Network::Signet, Chain::Bitcoin, genesis_hash),
            format!("/p2pool/signet/{expected_tag}/1.0.0")
        );
    }

    /// The isolation property a chain reset relies on: re-anchoring genesis
    /// changes the prologue even though the bitcoin network is unchanged, so
    /// nodes on the old chain cannot connect to new ones.
    #[test]
    fn test_network_prologue_differs_when_genesis_differs_on_same_network() {
        let genesis_hash = ShareBlock::build_genesis_for_network(bitcoin::Network::Testnet4)
            .unwrap()
            .block_hash();
        let other_genesis_hash = ShareBlock::build_genesis_for_network(bitcoin::Network::Signet)
            .unwrap()
            .block_hash();
        assert_ne!(genesis_hash, other_genesis_hash);

        assert_ne!(
            network_prologue(bitcoin::Network::Testnet4, Chain::Bitcoin, genesis_hash),
            network_prologue(
                bitcoin::Network::Testnet4,
                Chain::Bitcoin,
                other_genesis_hash
            )
        );
    }

    /// Kademlia negotiates a distinct protocol name, but must isolate on the
    /// same genesis so a peer cannot join the DHT of a chain it is not on.
    #[test]
    fn test_kad_protocol_string_is_distinct_but_carries_same_genesis_tag() {
        let genesis_hash = ShareBlock::build_genesis_for_network(bitcoin::Network::Signet)
            .unwrap()
            .block_hash();
        let expected_tag = &genesis_hash.to_string()[..GENESIS_TAG_LEN];

        let kad = kad_protocol_string(bitcoin::Network::Signet, Chain::Bitcoin, genesis_hash);
        assert_eq!(kad, format!("/p2pool/signet/{expected_tag}/kad/1.0.0"));
        assert_ne!(
            kad,
            network_prologue(bitcoin::Network::Signet, Chain::Bitcoin, genesis_hash)
        );
    }

    /// A Bitcoin Cash node names its payout rule after the genesis tag. The
    /// string feeds the Noise prologue, Identify and request-response, so a
    /// peer on another rule fails the handshake.
    #[test]
    fn test_bitcoin_cash_protocol_string_carries_the_payout_rule() {
        let genesis_hash = bch_genesis::build(BchShareNetwork::Chipnet)
            .unwrap()
            .block_hash();
        let expected_tag = &genesis_hash.to_string()[..GENESIS_TAG_LEN];

        assert_eq!(
            network_prologue(bitcoin::Network::Testnet, Chain::BitcoinCash, genesis_hash),
            format!(
                "/p2pool/test/{expected_tag}/pplns-k3-m100/asert-parent/trade-htlc/payout-holder/payout-hybrid-t3072-f500-r1to3-z8-cov1/cuts-per-share/uncle-once/uncle-coinbase/body-1000000-204800/payee-p2pkh-p2sh20-p2sh32/merkle32/depths-m100/sigchecks3000-1452/no-segwit/weight-work/mm2-roots-asert8-ticks-prev/version-vote/bch-prev-1off-ticks/main-chain-majority/genesis-unpaid/band-c64/levels-546x2-k1/weak4-640-100-48-256-320-64-4096-64-32-summary/own-work/found-block-on-chain/donation-any-address/canonical-targets/coinbase-limit/signed-lines/messages-by-handshake/1.0.0"
            )
        );
    }

    /// The flag day of the one share version: what share versions 2 to 4 had
    /// brought are rules of every share. A node from before it starts its
    /// share chain under the older rules, so the new string differs and the
    /// two cannot negotiate.
    #[test]
    fn test_bitcoin_cash_protocol_string_differs_from_the_string_before_the_one_share_version() {
        let genesis_hash = bch_genesis::build(BchShareNetwork::Chipnet)
            .unwrap()
            .block_hash();
        let expected_tag = &genesis_hash.to_string()[..GENESIS_TAG_LEN];
        let before = format!(
            "/p2pool/test/{expected_tag}/pplns-k3-m100/asert-parent/trade-htlc/payout-holder/payout-hybrid-t3072-f500-r1to3-z8-cov1/cuts-per-share/uncle-once/uncle-coinbase/body-1000000-204800/payee-p2pkh-p2sh20-p2sh32/merkle32/depths-m100/sigchecks3000-1452/no-segwit/weight-work/mm2-roots-asert8-ticks/version-vote/bch-prev-1off-ticks/main-chain-half/genesis-unpaid/band-c64/levels-546x2-k1/weak4-640-100-48-256-320-64-4096-64-32-summary/own-work/found-block-on-chain/donation-any-address/messages-by-handshake/1.0.0"
        );

        let current = network_prologue(Network::Testnet, Chain::BitcoinCash, genesis_hash);

        assert_ne!(current, before);
        assert_eq!(
            current
                .replace("/mm2-roots-asert8-ticks-prev/", "/mm2-roots-asert8-ticks/")
                .replace("/main-chain-majority/", "/main-chain-half/")
                .replace("/canonical-targets/coinbase-limit/signed-lines/", "/"),
            before
        );
    }

    /// The reorg-safe payouts and uncle coinbase flag day adds `uncle-coinbase`
    /// and the main-chain rule and replaces `genesis-last-resort` with
    /// `genesis-unpaid`, so old and new nodes cannot negotiate.
    #[test]
    fn test_bitcoin_cash_protocol_string_differs_from_the_string_before_reorg_safe_rules() {
        let genesis_hash = bch_genesis::build(BchShareNetwork::Chipnet)
            .unwrap()
            .block_hash();
        let current = network_prologue(Network::Testnet, Chain::BitcoinCash, genesis_hash);
        let before = current
            .replace("/uncle-once/uncle-coinbase/", "/uncle-once/")
            .replace(
                "/bch-prev-1off-ticks/main-chain-majority/genesis-unpaid/",
                "/bch-prev-1off-ticks/genesis-last-resort/",
            );
        assert_ne!(current, before);
        assert!(before.contains("/bch-prev-1off-ticks/genesis-last-resort/band-c64/"));
    }

    /// The message segment names the handshake that carries each node's
    /// message version, and it stays put when the messages change. The
    /// string differs from the one before it, which named the messages
    /// (`weak-by-hash/without-payouts/headers-resume`), so this last message
    /// flag day keeps old and new nodes apart; and from a string with no
    /// message segment, which a node before `weak-by-hash` derived.
    #[test]
    fn test_bitcoin_cash_protocol_string_names_the_message_handshake() {
        let genesis_hash = bch_genesis::build(BchShareNetwork::Chipnet)
            .unwrap()
            .block_hash();
        let current = network_prologue(bitcoin::Network::Testnet, Chain::BitcoinCash, genesis_hash);
        assert!(
            current.ends_with(
                "/own-work/found-block-on-chain/donation-any-address/canonical-targets/coinbase-limit/signed-lines/messages-by-handshake/1.0.0"
            ),
            "{current}"
        );
        let before = current.replace(
            "/messages-by-handshake/",
            "/weak-by-hash/without-payouts/headers-resume/",
        );
        assert_ne!(current, before);
        assert_ne!(current, rules_only(current.clone()));
        let kad = kad_protocol_string(bitcoin::Network::Testnet, Chain::BitcoinCash, genesis_hash);
        assert!(kad.ends_with("/messages-by-handshake/kad/1.0.0"), "{kad}");
    }

    /// Each share version this build implements, with the rule tag its nodes
    /// peer under. A version that activates by the share-version vote
    /// (`shares::share_version`) must keep the rule tag of the version before
    /// it, so nodes on both keep peering while the vote runs: add its row
    /// with the same tag. The array's length follows
    /// `MAX_SUPPORTED_SHARE_VERSION`, so raising it without a row does not
    /// compile. A flag day changes every row's tag at once, on purpose.
    const RULE_TAG_BY_SHARE_VERSION: [(u32, &str); MAX_SUPPORTED_SHARE_VERSION as usize] = [(
        1,
        "pplns-k3-m100/asert-parent/trade-htlc/payout-holder/payout-hybrid-t3072-f500-r1to3-z8-cov1/cuts-per-share/uncle-once/uncle-coinbase/body-1000000-204800/payee-p2pkh-p2sh20-p2sh32/merkle32/depths-m100/sigchecks3000-1452/no-segwit/weight-work/mm2-roots-asert8-ticks-prev/version-vote/bch-prev-1off-ticks/main-chain-majority/genesis-unpaid/band-c64/levels-546x2-k1/weak4-640-100-48-256-320-64-4096-64-32-summary/own-work/found-block-on-chain/donation-any-address/canonical-targets/coinbase-limit/signed-lines",
    )];

    #[test]
    fn a_share_version_from_the_vote_keeps_the_rule_tag() {
        let rule_tag = share_chain_rule_tag(Chain::BitcoinCash).unwrap();
        for (index, (version, pinned)) in RULE_TAG_BY_SHARE_VERSION.iter().enumerate() {
            assert_eq!(*version, index as u32 + 1, "rows run from version 1");
            assert_eq!(
                *pinned, rule_tag,
                "share version {version} peers under another rule tag: a version the vote \
                 activates must not change the protocol string, or its nodes and the older \
                 ones stop peering while the vote runs"
            );
        }
    }

    /// On Bitcoin Cash both request-response versions carry the prologue's
    /// rule and message tags: 1.0.0 is the prologue itself and 1.1.0 differs
    /// only in its last segment.
    #[test]
    fn test_bitcoin_cash_request_response_protocols_carry_the_share_chain_segment() {
        let genesis_hash = bch_genesis::build(BchShareNetwork::Chipnet)
            .unwrap()
            .block_hash();
        let prologue =
            network_prologue(bitcoin::Network::Testnet, Chain::BitcoinCash, genesis_hash);
        let share_chain_part = prologue.strip_suffix("/1.0.0").unwrap();

        assert_eq!(
            request_response_protocol_string(
                bitcoin::Network::Testnet,
                Chain::BitcoinCash,
                genesis_hash,
                ProtocolVersion::V1_0
            ),
            prologue
        );
        assert_eq!(
            request_response_protocol_string(
                bitcoin::Network::Testnet,
                Chain::BitcoinCash,
                genesis_hash,
                ProtocolVersion::V1_1
            ),
            format!("{share_chain_part}/1.1.0")
        );
    }

    /// A Bitcoin Cash node offers one version and sends a request with the
    /// stream's protocol proposal, so a relay waits no round trip for the
    /// peer's answer.
    #[test]
    fn a_bitcoin_cash_node_offers_1_1_0_alone_and_negotiates_lazily() {
        assert_eq!(
            protocol_versions(Chain::BitcoinCash),
            [ProtocolVersion::V1_1]
        );
        assert_eq!(
            substream_negotiation(Chain::BitcoinCash),
            Some(libp2p::core::upgrade::Version::V1Lazy)
        );
    }

    /// A Bitcoin node offers both versions and negotiates as upstream does.
    #[test]
    fn a_bitcoin_node_keeps_upstreams_versions_and_negotiation() {
        assert_eq!(
            protocol_versions(Chain::Bitcoin),
            SUPPORTED_PROTOCOL_VERSIONS
        );
        assert_eq!(substream_negotiation(Chain::Bitcoin), None);
    }

    /// Bitcoin shares carry no weak shares, so a Bitcoin node's messages did
    /// not change and its protocol strings stay upstream's.
    #[test]
    fn test_bitcoin_protocol_string_has_no_message_tag() {
        let genesis_hash = ShareBlock::build_genesis_for_network(bitcoin::Network::Signet)
            .unwrap()
            .block_hash();

        assert!(
            !network_prologue(bitcoin::Network::Signet, Chain::Bitcoin, genesis_hash)
                .contains(BCH_MESSAGES_TAG)
        );
        assert!(
            !kad_protocol_string(bitcoin::Network::Signet, Chain::Bitcoin, genesis_hash)
                .contains(BCH_MESSAGES_TAG)
        );
    }

    /// A chipnet node from before the parent anchor derived
    /// `/p2pool/test/<genesis tag>/pplns-k3-m100/1.0.0` from the same
    /// genesis. It computes other ASERT targets, so the new string differs
    /// and the two cannot negotiate.
    #[test]
    fn test_bitcoin_cash_protocol_string_differs_from_the_genesis_anchor_string() {
        let genesis_hash = bch_genesis::build(BchShareNetwork::Chipnet)
            .unwrap()
            .block_hash();
        let expected_tag = &genesis_hash.to_string()[..GENESIS_TAG_LEN];
        let genesis_anchor_string = format!("/p2pool/test/{expected_tag}/pplns-k3-m100/1.0.0");

        assert_ne!(
            network_prologue(bitcoin::Network::Testnet, Chain::BitcoinCash, genesis_hash),
            genesis_anchor_string
        );
    }

    /// A chipnet node from before the share-trading rules derived
    /// `/p2pool/test/<genesis tag>/pplns-k3-m100/asert-parent/1.0.0`. It
    /// rejects contract spends and accepts dust outputs, so the new string
    /// differs and the two cannot negotiate.
    #[test]
    fn test_bitcoin_cash_protocol_string_differs_from_the_string_before_share_trading() {
        let genesis_hash = bch_genesis::build(BchShareNetwork::Chipnet)
            .unwrap()
            .block_hash();
        let expected_tag = &genesis_hash.to_string()[..GENESIS_TAG_LEN];
        let before_trading_string =
            format!("/p2pool/test/{expected_tag}/pplns-k3-m100/asert-parent/1.0.0");

        assert_ne!(
            network_prologue(bitcoin::Network::Testnet, Chain::BitcoinCash, genesis_hash),
            before_trading_string
        );
    }

    /// A chipnet node from before the coinbase budget derived
    /// `/p2pool/test/<genesis tag>/pplns-k3-m100/asert-parent/trade-htlc/payout-holder/1.0.0`.
    /// It pays every payee, so it builds another coinbase for any window
    /// past the cap; the new string differs and the two cannot negotiate.
    #[test]
    fn test_bitcoin_cash_protocol_string_differs_from_the_string_before_the_coinbase_budget() {
        let genesis_hash = bch_genesis::build(BchShareNetwork::Chipnet)
            .unwrap()
            .block_hash();
        let expected_tag = &genesis_hash.to_string()[..GENESIS_TAG_LEN];
        let before_budget_string = format!(
            "/p2pool/test/{expected_tag}/pplns-k3-m100/asert-parent/trade-htlc/payout-holder/1.0.0"
        );

        assert_ne!(
            network_prologue(bitcoin::Network::Testnet, Chain::BitcoinCash, genesis_hash),
            before_budget_string
        );
    }

    /// A chipnet node from before the found-block rule derived the string
    /// ending `.../own-work/1.0.0`. It pays the share of a block that is not
    /// on the paying chain, a block withheld, invalid or orphaned, so it
    /// builds other coinbases; the new string differs and the two cannot
    /// negotiate.
    #[test]
    fn test_bitcoin_cash_protocol_string_differs_from_the_string_before_the_found_block_rule() {
        let genesis_hash = bch_genesis::build(BchShareNetwork::Chipnet)
            .unwrap()
            .block_hash();
        let current = rules_only(network_prologue(
            bitcoin::Network::Testnet,
            Chain::BitcoinCash,
            genesis_hash,
        ));
        let before = current.replace(
            "/own-work/found-block-on-chain/donation-any-address/canonical-targets/coinbase-limit/signed-lines/",
            "/own-work/",
        );

        assert_ne!(current, before, "found block flag day");
        assert!(
            current.ends_with("/own-work/found-block-on-chain/donation-any-address/canonical-targets/coinbase-limit/signed-lines/1.0.0"),
            "{current}"
        );
        assert!(before.ends_with("/own-work/1.0.0"), "{before}");
    }

    /// A chipnet node from before `donation-any-address` derived the string
    /// ending `.../found-block-on-chain/1.0.0`. It refuses a share whose
    /// donation pays any key but its one built-in key, so the new string
    /// differs and the two cannot negotiate.
    #[test]
    fn test_bitcoin_cash_protocol_string_differs_from_the_string_before_donation_any_address() {
        let genesis_hash = bch_genesis::build(BchShareNetwork::Chipnet)
            .unwrap()
            .block_hash();
        let current = rules_only(network_prologue(
            bitcoin::Network::Testnet,
            Chain::BitcoinCash,
            genesis_hash,
        ));
        let before = current.replace(
            "/found-block-on-chain/donation-any-address/canonical-targets/coinbase-limit/signed-lines/",
            "/found-block-on-chain/",
        );

        assert_ne!(current, before, "donation any address flag day");
        assert!(
            current.ends_with("/own-work/found-block-on-chain/donation-any-address/canonical-targets/coinbase-limit/signed-lines/1.0.0"),
            "{current}"
        );
        assert!(
            before.ends_with("/own-work/found-block-on-chain/1.0.0"),
            "{before}"
        );
    }

    /// A chipnet node from before mining on the current chain derived the
    /// string ending `.../version-vote/1.0.0`. It cannot read share messages
    /// carrying Bitcoin Cash headers, so the new string differs and the two
    /// cannot negotiate.
    #[test]
    fn test_bitcoin_cash_protocol_string_differs_from_the_string_before_the_current_chain_rule() {
        let genesis_hash = bch_genesis::build(BchShareNetwork::Chipnet)
            .unwrap()
            .block_hash();
        let current = rules_only(network_prologue(
            bitcoin::Network::Testnet,
            Chain::BitcoinCash,
            genesis_hash,
        ));
        let before = current.replace(
            "/bch-prev-1off-ticks/main-chain-majority/genesis-unpaid/band-c64/levels-546x2-k1/weak4-640-100-48-256-320-64-4096-64-32-summary/own-work/found-block-on-chain/donation-any-address/canonical-targets/coinbase-limit/signed-lines/",
            "/",
        );

        assert_ne!(current, before);
        assert!(before.ends_with("/version-vote/1.0.0"), "{before}");
    }

    /// A chipnet node from before the genesis share became the payee of last
    /// resort derived the string ending `.../bch-prev-1off/1.0.0`. It pays
    /// genesis beside mined work while genesis is in the window, so the new
    /// string differs and the two cannot negotiate.
    #[test]
    fn test_bitcoin_cash_protocol_string_differs_from_the_string_before_genesis_last_resort() {
        let genesis_hash = bch_genesis::build(BchShareNetwork::Chipnet)
            .unwrap()
            .block_hash();
        let current = rules_only(network_prologue(
            bitcoin::Network::Testnet,
            Chain::BitcoinCash,
            genesis_hash,
        ));
        let before = current.replace(
            "/main-chain-majority/genesis-unpaid/band-c64/levels-546x2-k1/weak4-640-100-48-256-320-64-4096-64-32-summary/own-work/found-block-on-chain/donation-any-address/canonical-targets/coinbase-limit/signed-lines/",
            "/",
        );

        assert_ne!(current, before);
        assert!(before.ends_with("/bch-prev-1off-ticks/1.0.0"), "{before}");
    }

    /// A chipnet node from before the difficulty band derived the string
    /// ending `.../genesis-last-resort/1.0.0`. It cannot read a header with a
    /// band and refuses every heavier share, so the new string differs and
    /// the two cannot negotiate.
    #[test]
    fn test_bitcoin_cash_protocol_string_differs_from_the_string_before_the_band() {
        let genesis_hash = bch_genesis::build(BchShareNetwork::Chipnet)
            .unwrap()
            .block_hash();
        let current = rules_only(network_prologue(
            bitcoin::Network::Testnet,
            Chain::BitcoinCash,
            genesis_hash,
        ));
        let before = current.replace(
            "/main-chain-majority/genesis-unpaid/band-c64/levels-546x2-k1/weak4-640-100-48-256-320-64-4096-64-32-summary/own-work/found-block-on-chain/donation-any-address/canonical-targets/coinbase-limit/signed-lines/",
            "/genesis-last-resort/",
        );

        assert_ne!(current, before);
        assert!(before.ends_with("/genesis-last-resort/1.0.0"), "{before}");
    }

    /// A chipnet node from before payout levels derived the string ending
    /// `.../band-c64/1.0.0`. It cannot read a header with a payout level and
    /// pays every payee its exact slice, so the new string differs and the
    /// two cannot negotiate.
    #[test]
    fn test_bitcoin_cash_protocol_string_differs_from_the_string_before_payout_levels() {
        let genesis_hash = bch_genesis::build(BchShareNetwork::Chipnet)
            .unwrap()
            .block_hash();
        let current = rules_only(network_prologue(
            bitcoin::Network::Testnet,
            Chain::BitcoinCash,
            genesis_hash,
        ));
        let before = current.replace(
            "/levels-546x2-k1/weak4-640-100-48-256-320-64-4096-64-32-summary/own-work/found-block-on-chain/donation-any-address/canonical-targets/coinbase-limit/signed-lines/",
            "/",
        );

        assert_ne!(current, before);
        assert!(before.ends_with("/band-c64/1.0.0"), "{before}");
    }

    /// A chipnet node from before weak shares derived the string ending
    /// `.../levels-546x2/1.0.0`. It cannot read a header with a weak ratio and
    /// carried weak shares, nor the weak share message, and credits shares at
    /// their own work, so the new string differs and the two cannot negotiate.
    #[test]
    fn test_bitcoin_cash_protocol_string_differs_from_the_string_before_weak_shares() {
        let genesis_hash = bch_genesis::build(BchShareNetwork::Chipnet)
            .unwrap()
            .block_hash();
        let current = rules_only(network_prologue(
            bitcoin::Network::Testnet,
            Chain::BitcoinCash,
            genesis_hash,
        ));
        let before = current.replace(
            "/levels-546x2-k1/weak4-640-100-48-256-320-64-4096-64-32-summary/own-work/found-block-on-chain/donation-any-address/canonical-targets/coinbase-limit/signed-lines/",
            "/levels-546x2/",
        );

        assert_ne!(current, before);
        assert!(before.ends_with("/levels-546x2/1.0.0"), "{before}");
    }

    /// A chipnet node from before the weak root bound whole weak shares
    /// derived the string ending `.../levels-546x2/weak-64-500-6/1.0.0`. Its
    /// weak root covers only the carried weak shares' proof-of-work hashes,
    /// so it refuses every share carrying weak shares under the new root:
    /// the new string differs and the two cannot negotiate.
    #[test]
    fn test_bitcoin_cash_protocol_string_differs_from_the_string_before_the_whole_weak_share_root()
    {
        let genesis_hash = bch_genesis::build(BchShareNetwork::Chipnet)
            .unwrap()
            .block_hash();
        let current = rules_only(network_prologue(
            bitcoin::Network::Testnet,
            Chain::BitcoinCash,
            genesis_hash,
        ));
        let before = current.replace(
            "/levels-546x2-k1/weak4-640-100-48-256-320-64-4096-64-32-summary/own-work/found-block-on-chain/donation-any-address/canonical-targets/coinbase-limit/signed-lines/",
            "/levels-546x2/weak-64-500-6/",
        );

        assert_ne!(current, before);
        assert!(
            before.ends_with("/levels-546x2/weak-64-500-6/1.0.0"),
            "{before}"
        );
    }

    /// A chipnet node from before study #85's constants derived the string
    /// ending `.../levels-546x2/weak2-64-500-6/1.0.0`. It takes a 5% includer
    /// cut, lets weak shares wait 6 shares and starts from a genesis whose
    /// weak ratio is 4096, so it credits weak shares differently and the two
    /// cannot negotiate.
    #[test]
    fn test_bitcoin_cash_protocol_string_differs_from_the_string_before_the_study_constants() {
        let genesis_hash = bch_genesis::build(BchShareNetwork::Chipnet)
            .unwrap()
            .block_hash();
        let current = rules_only(network_prologue(
            bitcoin::Network::Testnet,
            Chain::BitcoinCash,
            genesis_hash,
        ));
        let before = current.replace(
            "/levels-546x2-k1/weak4-640-100-48-256-320-64-4096-64-32-summary/own-work/found-block-on-chain/donation-any-address/canonical-targets/coinbase-limit/signed-lines/",
            "/levels-546x2/weak2-64-500-6/",
        );

        assert_ne!(current, before);
        assert!(
            before.ends_with("/levels-546x2/weak2-64-500-6/1.0.0"),
            "{before}"
        );
    }

    /// Each known Bitcoin Cash header carries its ticks and next interval from its own branch, and token shares' ASERT band
    /// follows them. A node on `bch-prev-1off` and `mm2-roots-asert8` learned
    /// one-minute blocks while running and could require other nBits, so the
    /// new string differs and the two cannot negotiate.
    #[test]
    fn test_bitcoin_cash_protocol_string_carries_the_tick_rules() {
        let genesis_hash = bch_genesis::build(BchShareNetwork::Chipnet)
            .unwrap()
            .block_hash();
        let current = network_prologue(bitcoin::Network::Testnet, Chain::BitcoinCash, genesis_hash);
        let before = current
            .replace("/bch-prev-1off-ticks/", "/bch-prev-1off/")
            .replace("/mm2-roots-asert8-ticks-prev/", "/mm2-roots-asert8/");

        assert_ne!(current, before, "tick rules flag day");
        assert!(
            current.contains("/mm2-roots-asert8-ticks-prev/version-vote/bch-prev-1off-ticks/"),
            "{current}"
        );
    }

    /// A carried weak share is held to its carrier's time. A
    /// node on `weak2` judges it by its own clock, so the new string differs
    /// and the two cannot negotiate.
    #[test]
    fn test_bitcoin_cash_protocol_string_carries_the_carried_weak_time_rule() {
        let genesis_hash = bch_genesis::build(BchShareNetwork::Chipnet)
            .unwrap()
            .block_hash();
        let current = rules_only(network_prologue(
            bitcoin::Network::Testnet,
            Chain::BitcoinCash,
            genesis_hash,
        ));
        let before = current.replace(
            "/weak4-640-100-48-256-320-64-4096-64-32-summary/own-work/found-block-on-chain/donation-any-address/canonical-targets/coinbase-limit/signed-lines/",
            "/weak2-64-100-48-256/",
        );

        assert_ne!(current, before, "carried weak time flag day");
        assert!(
            current.ends_with(
                "/levels-546x2-k1/weak4-640-100-48-256-320-64-4096-64-32-summary/own-work/found-block-on-chain/donation-any-address/canonical-targets/coinbase-limit/signed-lines/1.0.0"
            ),
            "{current}"
        );
    }

    /// A chipnet node from before the weak ratio followed the asks derived
    /// the string ending `.../levels-546x2-k1/weak3-64-100-48-256/1.0.0`. It
    /// cannot read a header that counts its asking weak shares, refuses a
    /// share wanting a target easier than its own and steps the weak ratio
    /// without the asks, so the new string differs and the two cannot
    /// negotiate.
    #[test]
    fn test_bitcoin_cash_protocol_string_differs_from_the_string_before_the_asks() {
        let genesis_hash = bch_genesis::build(BchShareNetwork::Chipnet)
            .unwrap()
            .block_hash();
        let current = rules_only(network_prologue(
            bitcoin::Network::Testnet,
            Chain::BitcoinCash,
            genesis_hash,
        ));
        let before = current.replace(
            "/weak4-640-100-48-256-320-64-4096-64-32-summary/own-work/found-block-on-chain/donation-any-address/canonical-targets/coinbase-limit/signed-lines/",
            "/weak3-64-100-48-256/",
        );

        assert_ne!(current, before, "weak asks flag day");
        assert!(
            before.ends_with("/levels-546x2-k1/weak3-64-100-48-256/1.0.0"),
            "{before}"
        );
    }

    /// A node from before the weak root committed the weak shares' summary
    /// derived the string ending `.../weak4-640-100-48-256-320-64-4096-64-32/1.0.0`.
    /// It computes another root for every share carrying weak shares and
    /// cannot read a body served with its weak shares pruned, so the new
    /// string differs and the two cannot negotiate.
    #[test]
    fn test_bitcoin_cash_protocol_string_differs_from_the_string_before_the_weak_summary() {
        let genesis_hash = bch_genesis::build(BchShareNetwork::Chipnet)
            .unwrap()
            .block_hash();
        let current = rules_only(network_prologue(
            bitcoin::Network::Testnet,
            Chain::BitcoinCash,
            genesis_hash,
        ));
        let before = current.replace(
            "/weak4-640-100-48-256-320-64-4096-64-32-summary/own-work/found-block-on-chain/donation-any-address/canonical-targets/coinbase-limit/signed-lines/",
            "/weak4-640-100-48-256-320-64-4096-64-32/",
        );

        assert_ne!(current, before, "weak summary flag day");
        assert!(
            before.ends_with("/levels-546x2-k1/weak4-640-100-48-256-320-64-4096-64-32/1.0.0"),
            "{before}"
        );
    }

    /// A node from before the chain work rule derived the string ending
    /// `.../weak4-640-100-48-256-320-64-4096-64-32-summary/1.0.0`. It counts
    /// the uncles a share names in its chain work and picks another
    /// candidate tip whenever a branch names more uncles, so the new string
    /// differs and the two cannot negotiate.
    #[test]
    fn test_bitcoin_cash_protocol_string_differs_from_the_string_before_own_work() {
        let genesis_hash = bch_genesis::build(BchShareNetwork::Chipnet)
            .unwrap()
            .block_hash();
        let current = rules_only(network_prologue(
            bitcoin::Network::Testnet,
            Chain::BitcoinCash,
            genesis_hash,
        ));
        let before = current.replace("/own-work/found-block-on-chain/donation-any-address/canonical-targets/coinbase-limit/signed-lines/", "/");

        assert_ne!(current, before, "own work flag day");
        assert!(
            before.ends_with("/weak4-640-100-48-256-320-64-4096-64-32-summary/1.0.0"),
            "{before}"
        );
    }

    /// A Bitcoin Cash payout level starts at the lowest. A
    /// node on `levels-546x2` still accepts level 0, so the new string differs
    /// and the two cannot negotiate.
    #[test]
    fn test_bitcoin_cash_protocol_string_carries_the_level_floor() {
        let genesis_hash = bch_genesis::build(BchShareNetwork::Chipnet)
            .unwrap()
            .block_hash();
        let current = rules_only(network_prologue(
            bitcoin::Network::Testnet,
            Chain::BitcoinCash,
            genesis_hash,
        ));
        let before = current.replace("/levels-546x2-k1/", "/levels-546x2/");

        assert_ne!(current, before, "level floor flag day");
        assert!(
            current.contains("levels-546x2-k1"),
            "protocol string holds levels-546x2-k1: {current}"
        );
        assert!(
            before.ends_with(
                "/levels-546x2/weak4-640-100-48-256-320-64-4096-64-32-summary/own-work/found-block-on-chain/donation-any-address/canonical-targets/coinbase-limit/signed-lines/1.0.0"
            ),
            "{before}"
        );
    }

    /// A chipnet node from before the one-nephew uncle rule derived
    /// `.../trade-htlc/payout-holder/payout-hybrid-t3072-f500-r1to3-z8-cov1/1.0.0`. It accepts a share
    /// naming an uncle an ancestor already names, so the new string differs
    /// and the two cannot negotiate.
    #[test]
    fn test_bitcoin_cash_protocol_string_differs_from_the_string_before_uncle_once() {
        let genesis_hash = bch_genesis::build(BchShareNetwork::Chipnet)
            .unwrap()
            .block_hash();
        let expected_tag = &genesis_hash.to_string()[..GENESIS_TAG_LEN];
        let before_uncle_once_string = format!(
            "/p2pool/test/{expected_tag}/pplns-k3-m100/asert-parent/trade-htlc/payout-holder/payout-hybrid-t3072-f500-r1to3-z8-cov1/1.0.0"
        );

        assert_ne!(
            network_prologue(bitcoin::Network::Testnet, Chain::BitcoinCash, genesis_hash),
            before_uncle_once_string
        );
    }

    /// A chipnet node from before the 2026-10-24 rule batch derived
    /// `.../payout-holder/payout-cap11/uncle-once/1.0.0`. It runs none of
    /// the batch's rules, so the new string differs and the two cannot
    /// negotiate; the batch also starts a fresh share chain.
    #[test]
    fn test_bitcoin_cash_protocol_string_differs_from_the_string_before_the_rule_batch() {
        let genesis_hash = bch_genesis::build(BchShareNetwork::Chipnet)
            .unwrap()
            .block_hash();
        let expected_tag = &genesis_hash.to_string()[..GENESIS_TAG_LEN];
        let before_batch_string = format!(
            "/p2pool/test/{expected_tag}/pplns-k3-m100/asert-parent/trade-htlc/payout-holder/payout-cap11/uncle-once/1.0.0"
        );
        let string = network_prologue(bitcoin::Network::Testnet, Chain::BitcoinCash, genesis_hash);
        assert_ne!(string, before_batch_string);
        assert!(!string.contains("payout-cap11"));
    }

    /// The batch's tag as first pushed had neither per-share cuts nor the
    /// test networks' x8 ASERT easy side (`.../payout-hybrid-.../uncle-once/
    /// .../mm2-roots-asert/version-vote`). A node on it takes the cuts off
    /// the whole coinbase and refuses chipnet token shares dated a few
    /// minutes before their parent, so the final tag differs from it.
    #[test]
    fn test_bitcoin_cash_protocol_string_differs_from_the_batch_before_its_review_fixes() {
        let genesis_hash = bch_genesis::build(BchShareNetwork::Chipnet)
            .unwrap()
            .block_hash();
        let expected_tag = &genesis_hash.to_string()[..GENESIS_TAG_LEN];
        let before_fixes_string = format!(
            "/p2pool/test/{expected_tag}/pplns-k3-m100/asert-parent/trade-htlc/payout-holder/payout-hybrid-t3072-f500-r1to3-z8-cov1/uncle-once/body-1000000-204800/payee-p2pkh-p2sh20-p2sh32/merkle32/depths-m100/sigchecks3000-1452/no-segwit/weight-work/mm2-roots-asert/version-vote/1.0.0"
        );
        let string = network_prologue(bitcoin::Network::Testnet, Chain::BitcoinCash, genesis_hash);
        assert_ne!(string, before_fixes_string);
        assert!(string.contains("/cuts-per-share/"));
        assert!(string.contains("/mm2-roots-asert8-ticks-prev/"));
    }

    /// The isolation the window rule relies on: a chipnet node from before
    /// the rule derived `/p2pool/test/<genesis tag>/1.0.0` from the same
    /// genesis. The new string differs, so the two cannot negotiate and never
    /// exchange shares the other would reject.
    #[test]
    fn test_bitcoin_cash_protocol_string_differs_from_the_fixed_window_string() {
        let genesis_hash = bch_genesis::build(BchShareNetwork::Chipnet)
            .unwrap()
            .block_hash();
        let expected_tag = &genesis_hash.to_string()[..GENESIS_TAG_LEN];
        let fixed_window_string = format!("/p2pool/test/{expected_tag}/1.0.0");

        assert_ne!(
            network_prologue(bitcoin::Network::Testnet, Chain::BitcoinCash, genesis_hash),
            fixed_window_string
        );
    }

    /// Kademlia carries the same payout rule, so a fixed-window node cannot
    /// join a sized-window node's DHT either.
    #[test]
    fn test_bitcoin_cash_kad_protocol_string_carries_the_payout_rule() {
        let genesis_hash = bch_genesis::build(BchShareNetwork::Chipnet)
            .unwrap()
            .block_hash();
        let expected_tag = &genesis_hash.to_string()[..GENESIS_TAG_LEN];

        assert_eq!(
            kad_protocol_string(bitcoin::Network::Testnet, Chain::BitcoinCash, genesis_hash),
            format!(
                "/p2pool/test/{expected_tag}/pplns-k3-m100/asert-parent/trade-htlc/payout-holder/payout-hybrid-t3072-f500-r1to3-z8-cov1/cuts-per-share/uncle-once/uncle-coinbase/body-1000000-204800/payee-p2pkh-p2sh20-p2sh32/merkle32/depths-m100/sigchecks3000-1452/no-segwit/weight-work/mm2-roots-asert8-ticks-prev/version-vote/bch-prev-1off-ticks/main-chain-majority/genesis-unpaid/band-c64/levels-546x2-k1/weak4-640-100-48-256-320-64-4096-64-32-summary/own-work/found-block-on-chain/donation-any-address/canonical-targets/coinbase-limit/signed-lines/messages-by-handshake/kad/1.0.0"
            )
        );
    }

    /// A v0.18 node offers exactly this string for request-response, so the
    /// 1.0.0 protocol must keep it for the two to negotiate a stream.
    #[test]
    fn test_v1_0_request_response_protocol_matches_legacy_string() {
        let genesis_hash = ShareBlock::build_genesis_for_network(bitcoin::Network::Signet)
            .unwrap()
            .block_hash();
        let expected_tag = &genesis_hash.to_string()[..GENESIS_TAG_LEN];

        assert_eq!(
            request_response_protocol_string(
                bitcoin::Network::Signet,
                Chain::Bitcoin,
                genesis_hash,
                ProtocolVersion::V1_0
            ),
            format!("/p2pool/signet/{expected_tag}/1.0.0")
        );
    }

    #[test]
    fn test_v1_1_request_response_protocol_carries_version() {
        let genesis_hash = ShareBlock::build_genesis_for_network(bitcoin::Network::Signet)
            .unwrap()
            .block_hash();
        let expected_tag = &genesis_hash.to_string()[..GENESIS_TAG_LEN];

        assert_eq!(
            request_response_protocol_string(
                bitcoin::Network::Signet,
                Chain::Bitcoin,
                genesis_hash,
                ProtocolVersion::V1_1
            ),
            format!("/p2pool/signet/{expected_tag}/1.1.0")
        );
    }

    /// On a 1.0.0 stream the codec writes the legacy request layout, so the
    /// resume point is not carried, and the reading side records the 1.0.0
    /// stream on the decoded request.
    #[tokio::test]
    async fn test_codec_v1_0_stream_drops_resume_point_and_records_version() {
        let genesis_hash = ShareBlock::build_genesis_for_network(bitcoin::Network::Signet)
            .unwrap()
            .block_hash();
        let protocol = P2PoolRequestResponseProtocol::new(
            bitcoin::Network::Signet,
            Chain::Bitcoin,
            genesis_hash,
            ProtocolVersion::V1_0,
        );
        let locator_hash =
            BlockHash::from_str("0000000086704a35f17580d06f76d4c02d2b1f68774800675fb45f0411205bb5")
                .unwrap();
        let request = GetShareHeaders::new(
            vec![locator_hash],
            BlockHash::all_zeros(),
            Some(
                BlockHash::from_str(
                    "a3fbd2a0e62c42446e4e6d18dab3a479ebc84c279757450e019eafc89dfc1a62",
                )
                .unwrap(),
            ),
        );
        let mut codec = ConsensusCodec;
        let mut stream = Cursor::new(Vec::new());

        codec
            .write_request(&protocol, &mut stream, Message::GetShareHeaders(request))
            .await
            .unwrap();
        stream.set_position(0);
        let decoded = codec.read_request(&protocol, &mut stream).await.unwrap();

        assert_eq!(
            decoded,
            Message::GetShareHeaders(GetShareHeaders {
                locator: vec![locator_hash],
                stop: BlockHash::all_zeros(),
                resume_after: None,
                protocol_version: ProtocolVersion::V1_0,
            })
        );
    }

    /// On a 1.1.0 stream the resume point survives the round trip.
    #[tokio::test]
    async fn test_codec_v1_1_stream_carries_resume_point() {
        let genesis_hash = ShareBlock::build_genesis_for_network(bitcoin::Network::Signet)
            .unwrap()
            .block_hash();
        let protocol = P2PoolRequestResponseProtocol::new(
            bitcoin::Network::Signet,
            Chain::Bitcoin,
            genesis_hash,
            ProtocolVersion::V1_1,
        );
        let locator_hash =
            BlockHash::from_str("0000000086704a35f17580d06f76d4c02d2b1f68774800675fb45f0411205bb5")
                .unwrap();
        let request = GetShareHeaders::new(
            vec![locator_hash],
            BlockHash::all_zeros(),
            Some(
                BlockHash::from_str(
                    "a3fbd2a0e62c42446e4e6d18dab3a479ebc84c279757450e019eafc89dfc1a62",
                )
                .unwrap(),
            ),
        );
        let message = Message::GetShareHeaders(request);
        let mut codec = ConsensusCodec;
        let mut stream = Cursor::new(Vec::new());

        codec
            .write_request(&protocol, &mut stream, message.clone())
            .await
            .unwrap();
        stream.set_position(0);
        let decoded = codec.read_request(&protocol, &mut stream).await.unwrap();

        assert_eq!(decoded, message);
    }

    #[tokio::test]
    async fn test_valid_message_decodes_on_both_framed_paths() {
        let genesis_hash = ShareBlock::build_genesis_for_network(bitcoin::Network::Signet)
            .unwrap()
            .block_hash();
        let protocol = P2PoolRequestResponseProtocol::new(
            bitcoin::Network::Signet,
            Chain::Bitcoin,
            genesis_hash,
            ProtocolVersion::V1_1,
        );
        let message = Message::Ack;
        let mut codec = ConsensusCodec;
        let mut stream = Cursor::new(Vec::new());

        codec
            .write_request(&protocol, &mut stream, message.clone())
            .await
            .unwrap();
        stream.set_position(0);
        let decoded = codec.read_request(&protocol, &mut stream).await.unwrap();
        assert_eq!(decoded, message);

        let raw = RawMessage::new(message.clone());
        let mut encoded = Vec::new();
        raw.consensus_encode(&mut encoded).unwrap();
        let decoded = RawMessage::consensus_decode(&mut &encoded[..]).unwrap();
        assert_eq!(decoded.into_payload(), message);
    }

    /// A frame whose checksum covers a valid message plus an extra byte is
    /// rejected instead of decoding the message and ignoring the byte.
    #[tokio::test]
    async fn test_codec_rejects_trailing_payload_bytes() {
        let genesis_hash = ShareBlock::build_genesis_for_network(bitcoin::Network::Signet)
            .unwrap()
            .block_hash();
        let protocol = P2PoolRequestResponseProtocol::new(
            bitcoin::Network::Signet,
            Chain::Bitcoin,
            genesis_hash,
            ProtocolVersion::V1_1,
        );
        let mut codec = ConsensusCodec;
        let mut stream = Cursor::new(Vec::new());

        codec
            .write_request(&protocol, &mut stream, Message::Ack)
            .await
            .unwrap();

        let mut frame = stream.into_inner();
        frame.push(0xff);
        let payload_len = (frame.len() - 8) as u32;
        frame[..4].copy_from_slice(&payload_len.to_le_bytes());
        let checksum = sha256d::Hash::hash(&frame[8..]);
        frame[4..8].copy_from_slice(&checksum[..4]);

        let error = codec
            .read_request(&protocol, &mut Cursor::new(frame))
            .await
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
        assert_eq!(error.to_string(), "Trailing bytes after P2P message");
    }

    /// A `ShareHeaders` response, decoded through a size-limited reader,
    /// consumes its whole payload, so the trailing-byte check accepts it.
    #[tokio::test]
    async fn test_codec_share_headers_response_round_trips() {
        let genesis_hash = ShareBlock::build_genesis_for_network(bitcoin::Network::Signet)
            .unwrap()
            .block_hash();
        let protocol = P2PoolRequestResponseProtocol::new(
            bitcoin::Network::Signet,
            Chain::Bitcoin,
            genesis_hash,
            ProtocolVersion::V1_1,
        );
        let first = TestShareBlockBuilder::new().nonce(1).build().header;
        let second = TestShareBlockBuilder::new().nonce(2).build().header;
        let branch = vec![
            TxMerkleNode::from_byte_array([0x42; 32]),
            TxMerkleNode::from_byte_array([0x43; 32]),
        ];
        let message = Message::ShareHeaders(ShareHeaderBatch::from_headers_with_branches(vec![
            (first, branch),
            (second, Vec::new()),
        ]));
        let mut codec = ConsensusCodec;
        let mut stream = Cursor::new(Vec::new());

        codec
            .write_response(&protocol, &mut stream, message.clone())
            .await
            .unwrap();
        stream.set_position(0);
        let decoded = codec.read_response(&protocol, &mut stream).await.unwrap();

        assert_eq!(decoded, message);
    }

    /// A `ShareBlock` response consumes its whole payload, so the
    /// trailing-byte check accepts it.
    #[tokio::test]
    async fn test_codec_share_block_response_round_trips() {
        let genesis_hash = ShareBlock::build_genesis_for_network(bitcoin::Network::Signet)
            .unwrap()
            .block_hash();
        let protocol = P2PoolRequestResponseProtocol::new(
            bitcoin::Network::Signet,
            Chain::Bitcoin,
            genesis_hash,
            ProtocolVersion::V1_1,
        );
        let message = Message::ShareBlock(TestShareBlockBuilder::new().build(), Vec::new());
        let mut codec = ConsensusCodec;
        let mut stream = Cursor::new(Vec::new());

        codec
            .write_response(&protocol, &mut stream, message.clone())
            .await
            .unwrap();
        stream.set_position(0);
        let decoded = codec.read_response(&protocol, &mut stream).await.unwrap();

        assert_eq!(decoded, message);
    }

    /// The genesis vectors of `docs/porting/spec/03-share-format.md`
    /// section 9.2, as published for porters. The `genesis_vector_` tests
    /// here check each network's genesis tag, the protocol string's share
    /// chain segment.
    const GENESIS_VECTORS: &str = include_str!("../../../../docs/porting/vectors/genesis.json");

    #[test]
    fn genesis_vector_mainnet_tag() {
        let vectors: serde_json::Value = serde_json::from_str(GENESIS_VECTORS).unwrap();
        let genesis_hash = bch_genesis::build(BchShareNetwork::Mainnet)
            .unwrap()
            .block_hash();
        assert_eq!(
            vectors["networks"]["mainnet"]["genesis_tag"],
            super::genesis_tag(genesis_hash)
        );
    }

    #[test]
    fn genesis_vector_chipnet_tag() {
        let vectors: serde_json::Value = serde_json::from_str(GENESIS_VECTORS).unwrap();
        let genesis_hash = bch_genesis::build(BchShareNetwork::Chipnet)
            .unwrap()
            .block_hash();
        assert_eq!(
            vectors["networks"]["chipnet"]["genesis_tag"],
            super::genesis_tag(genesis_hash)
        );
    }

    #[test]
    fn genesis_vector_regtest_tag() {
        let vectors: serde_json::Value = serde_json::from_str(GENESIS_VECTORS).unwrap();
        let genesis_hash = bch_genesis::build(BchShareNetwork::Regtest)
            .unwrap()
            .block_hash();
        assert_eq!(
            vectors["networks"]["regtest"]["genesis_tag"],
            super::genesis_tag(genesis_hash)
        );
    }

    #[test]
    fn genesis_vector_scalenet_tag() {
        let vectors: serde_json::Value = serde_json::from_str(GENESIS_VECTORS).unwrap();
        let genesis_hash = bch_genesis::build(BchShareNetwork::Scalenet)
            .unwrap()
            .block_hash();
        assert_eq!(
            vectors["networks"]["scalenet"]["genesis_tag"],
            super::genesis_tag(genesis_hash)
        );
    }
}
