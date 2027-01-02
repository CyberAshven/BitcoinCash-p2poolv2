// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The coinbase tag this node writes, and the check of the tag in a job a
//! miner declares (`docs/stratum.md`, "The coinbase tag").
//!
//! The tag is the signature push of the coinbase scriptSig, after the
//! height, the aux flags, the extranonce and the nanosecond time pushes:
//! `P2Poolv2 0x0F <operator> 0x0F <node> 0x0F <chain>`. Every line is
//! written, so each keeps its position: explorers that read DATUM tags
//! split the push at 0x0F and show line 1, the operator. The name rules and
//! the lines are in `p2poolv2_coinbase_tag`, shared with the clients that
//! mine on this node; here are the chain line this node computes, the room
//! of the tag in the scriptSig, the tag it writes into the prefix of a job
//! declared on `0x5052` or `/jd_prepare`, and the check of declared jobs.
//! A name never stops the node: it is cut to fit or left out, with a
//! warning, and the operator and node lines are `Unknown` rather than empty.

use crate::config::coinbase_tag::{
    CASHADDR_CHARACTERS, COINBASE_TAG_MARKER, COINBASE_TAG_SEPARATOR, SHARE_CHAIN_FAMILY_LENGTH,
    TagName, TagNames, check_coinbase_tag, coinbase_tag, fit_coinbase_tag, starts_with_marker_line,
};
pub use crate::config::coinbase_tag::{MAX_COINBASE_TAG_BYTES, SHARE_CHAIN_ID_LENGTH};
use crate::config::{Chain, Parsed, StratumConfig};
use crate::node::behaviour::request_response::network_prologue;
use crate::stratum::session::{EXTRANONCE1_SIZE, EXTRANONCE2_SIZE};
use crate::stratum::sv2::printable::printable_lossy;
use crate::stratum::work::coinbase::MAX_COINBASE_SCRIPT_SIG_BYTES;
use bitcoin::BlockHash;
use bitcoin::hashes::{Hash, sha256};
use bitcoin::script::{Builder, Instruction, PushBytesBuf, Script};
use bitcoindrpc::{BitcoinRpcConfig, BitcoindRpcClient};
use std::fmt;
use std::time::Duration;
use tracing::{debug, info, warn};

/// The largest height push: a height from 8,388,608 up to the 500,000,000
/// that a lock time of the height less one allows is a four-byte script
/// number.
const MAX_HEIGHT_PUSH_BYTES: usize = 1 + 4;

/// The largest aux flags push from a Bitcoin Cash node P2Pool runs on. BCHD
/// sends the flags as the script that pushes `/bchd/`, 7 bytes; BCHN sends
/// empty flags and Knuth none, either pushed as one zero byte.
const MAX_AUX_FLAGS_PUSH_BYTES: usize = 1 + 1 + "/bchd/".len();

/// The extranonce push: enonce1, then enonce2.
const EXTRANONCE_PUSH_BYTES: usize = 1 + EXTRANONCE1_SIZE + EXTRANONCE2_SIZE;

/// The nanosecond time push.
const NSECS_PUSH_BYTES: usize = 1 + 8;

/// The opcode of the tag push: one byte for up to 75 bytes of data.
const TAG_PUSH_OPCODE_BYTES: usize = 1;

/// What the 100-byte scriptSig limit of Bitcoin Cash leaves the coinbase
/// tag beside the largest of every other push: 64 bytes, the
/// `MAX_COINBASE_TAG_BYTES` of the shared tag rules.
///
/// The scriptSig this node builds holds the height (at most 5 bytes), the
/// aux flags (8), the extranonce (13), the nanosecond time (9) and the
/// opcode of the tag push (1): 36 bytes. Merge mining adds nothing to the
/// scriptSig, as its commitment is output 0. A declared job writes the
/// height and its own tag in a prefix of at most 88 bytes, then the 12-byte
/// extranonce, so a tag within this limit fits there too.
const SCRIPT_SIG_TAG_ROOM: usize = MAX_COINBASE_SCRIPT_SIG_BYTES
    - MAX_HEIGHT_PUSH_BYTES
    - MAX_AUX_FLAGS_PUSH_BYTES
    - EXTRANONCE_PUSH_BYTES
    - NSECS_PUSH_BYTES
    - TAG_PUSH_OPCODE_BYTES;

// The shared tag rules fill the room the scriptSig of this node leaves.
const _: () = assert!(SCRIPT_SIG_TAG_ROOM == MAX_COINBASE_TAG_BYTES);

/// The most bytes of the scriptSig prefix a declared job writes before its
/// 12-byte extranonce, as `BchCoinbase` holds it: 88.
const MAX_DECLARED_PREFIX_BYTES: usize =
    MAX_COINBASE_SCRIPT_SIG_BYTES - EXTRANONCE1_SIZE - EXTRANONCE2_SIZE;

/// The most bytes of the scriptSig head a client of the requested payout
/// outputs (`0x5052`) or `/jd_prepare` sends: what a declared prefix leaves
/// beside the push of the largest coinbase tag, 23. The node writes the tag
/// after it ([`declared_coinbase_prefix`]).
pub const MAX_SCRIPT_HEAD_BYTES: usize =
    MAX_DECLARED_PREFIX_BYTES - TAG_PUSH_OPCODE_BYTES - MAX_COINBASE_TAG_BYTES;

// The head holds the height and the largest aux flags of a node P2Pool runs
// on, and is the 23 bytes the extension documents.
const _: () = assert!(MAX_HEIGHT_PUSH_BYTES + MAX_AUX_FLAGS_PUSH_BYTES <= MAX_SCRIPT_HEAD_BYTES);
const _: () = assert!(MAX_SCRIPT_HEAD_BYTES == 23);

/// How long the node has to answer `getnetworkinfo` at start.
const NETWORK_INFO_TIMEOUT: Duration = Duration::from_secs(10);

/// The chain line of the coinbase tag: six CashAddr characters, five bits
/// a character, most significant first, in two parts.
///
/// - The family, 4 characters: the first 20 bits of SHA-256 over the
///   genesis share hash, its 32 bytes in the order the share chain
///   serializes them. Every fork of a share chain keeps it, so explorers
///   group forks by it.
/// - The fork, 2 characters: the first 10 bits of SHA-256 over the P2P
///   protocol string the node connects with and logs at start
///   (`network_prologue`). A share chain that splits off with other rules,
///   or another implementation, gets another.
///
/// Every node on one share chain writes the same line. It is computed,
/// never configured. A rule change that also re-pins the genesis share, as
/// the Bitcoin Cash flag days of this project usually do, changes the
/// family too.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShareChainId([u8; SHARE_CHAIN_ID_LENGTH]);

impl ShareChainId {
    /// The ID of the share chain with `genesis_hash` on `network` and
    /// `chain`, from the same protocol string the node connects with.
    pub fn new(network: bitcoin::Network, chain: Chain, genesis_hash: BlockHash) -> Self {
        Self::from_parts(
            genesis_hash,
            &network_prologue(network, chain, genesis_hash),
        )
    }

    /// The ID of the genesis share hash and the protocol string `protocol`.
    fn from_parts(genesis_hash: BlockHash, protocol: &str) -> Self {
        let family = sha256::Hash::hash(genesis_hash.as_byte_array()).to_byte_array();
        let fork = sha256::Hash::hash(protocol.as_bytes()).to_byte_array();
        Self::from_digest_starts([family[0], family[1], family[2]], [fork[0], fork[1]])
    }

    /// The ID of the first 20 bits of `family`, the first three bytes of the
    /// genesis digest, and the first 10 bits of `fork`, the first two bytes
    /// of the protocol digest.
    pub(crate) fn from_digest_starts(family: [u8; 3], fork: [u8; 2]) -> Self {
        let family_bits = (u32::from(family[0]) << 12)
            | (u32::from(family[1]) << 4)
            | (u32::from(family[2]) >> 4);
        let fork_bits = (u32::from(fork[0]) << 2) | (u32::from(fork[1]) >> 6);
        let mut characters = [0u8; SHARE_CHAIN_ID_LENGTH];
        let (family_characters, fork_characters) =
            characters.split_at_mut(SHARE_CHAIN_FAMILY_LENGTH);
        write_cashaddr_characters(family_characters, family_bits);
        write_cashaddr_characters(fork_characters, fork_bits);
        Self(characters)
    }

    /// The chain line, as ASCII bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// The family part, the first four characters, as ASCII bytes.
    pub fn family(&self) -> &[u8] {
        &self.0[..SHARE_CHAIN_FAMILY_LENGTH]
    }
}

/// Write the low `5 * characters.len()` bits of `bits` into `characters`,
/// five bits a CashAddr character, most significant first.
fn write_cashaddr_characters(characters: &mut [u8], bits: u32) {
    let count = characters.len();
    for (position, character) in characters.iter_mut().enumerate() {
        let shift = 5 * (count - 1 - position);
        *character = CASHADDR_CHARACTERS[((bits >> shift) & 0x1f) as usize];
    }
}

impl fmt::Display for ShareChainId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&String::from_utf8_lossy(&self.0))
    }
}

/// The coinbase tag of this node: the signature push of every coinbase it
/// builds, and the share chain its chain line names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeCoinbaseTag {
    bytes: Vec<u8>,
    share_chain_id: ShareChainId,
}

impl NodeCoinbaseTag {
    /// The tag with `operator` and `node_line`, which passed the name
    /// rules, and the chain line of `share_chain_id`. Every line is written,
    /// empty or not.
    pub fn new(operator: &str, node_line: &str, share_chain_id: ShareChainId) -> Self {
        Self {
            bytes: coinbase_tag(operator, node_line, share_chain_id.as_bytes()),
            share_chain_id,
        }
    }

    /// The bytes of the signature push.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The share chain the chain line names.
    pub fn share_chain_id(&self) -> ShareChainId {
        self.share_chain_id
    }
}

/// The lines of a raw tag joined by ` | `, as the log prints them: the
/// separator byte that DATUM parsers split on becomes the readable join, so
/// a tag read out of a stored coinbase reads the same as this node's own.
///
/// Another program can put any bytes into a tag. Each byte that is no
/// printable ASCII reads as `?`: a page or a terminal could take it for a
/// change of direction or hide it, and the name rules allow none of them.
pub fn tag_text(tag_bytes: &[u8]) -> String {
    tag_bytes
        .split(|byte| *byte == COINBASE_TAG_SEPARATOR)
        .map(printable_lossy)
        .collect::<Vec<_>>()
        .join(" | ")
}

/// The lines joined by ` | `, for the log.
impl fmt::Display for NodeCoinbaseTag {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&tag_text(&self.bytes))
    }
}

/// The `subversion` the node in `bitcoinrpc` reports, or why there is none:
/// a node without `getnetworkinfo`, an answer without a subversion, or no
/// answer within `NETWORK_INFO_TIMEOUT`.
async fn read_subversion(bitcoinrpc: &BitcoinRpcConfig) -> Result<String, String> {
    let client =
        BitcoindRpcClient::new(&bitcoinrpc.url, &bitcoinrpc.username, &bitcoinrpc.password)
            .map_err(|error| format!("no RPC client for the node: {error}"))?;
    match tokio::time::timeout(NETWORK_INFO_TIMEOUT, client.getnetworkinfo()).await {
        Ok(Ok(info)) => info
            .subversion
            .ok_or_else(|| "the node answers getnetworkinfo without a subversion".to_string()),
        Ok(Err(error)) if error.is_method_not_found() => {
            Err("the node has no getnetworkinfo".to_string())
        }
        Ok(Err(error)) => Err(format!("getnetworkinfo failed: {error}")),
        Err(_) => Err(format!(
            "the node did not answer getnetworkinfo within {NETWORK_INFO_TIMEOUT:?}"
        )),
    }
}

/// The coinbase tag of this node, built once at start by the shared tag
/// rules (`fit_coinbase_tag`): `pool_signature` and `node_label` from
/// `stratum`, the node software from `getnetworkinfo` on the node in
/// `bitcoinrpc`, and the chain line `share_chain_id`. The node line is
/// fitted first and the operator line takes the room it leaves.
///
/// Nothing here stops the start, and the tag is always written. A name the
/// config gives is cut to fit or left out by the name rules, and a node
/// without `getnetworkinfo`, or a software line that breaks the name rules
/// in another way than length, leaves the software out of the node line;
/// each with a warning.
pub async fn coinbase_tag_for_node(
    stratum: &StratumConfig<Parsed>,
    bitcoinrpc: &BitcoinRpcConfig,
    share_chain_id: ShareChainId,
) -> NodeCoinbaseTag {
    let subversion = read_subversion(bitcoinrpc)
        .await
        .map_err(|reason| warn!("The coinbase tag names no node software: {reason}"))
        .ok();
    let fitted = fit_coinbase_tag(
        stratum.coinbase_tag_names(subversion.as_deref()),
        share_chain_id.as_bytes(),
    );
    for change in &fitted.changes {
        let change_text = &change.change;
        match change.name {
            TagName::Operator => warn!("Coinbase tag: pool_signature {change_text}"),
            TagName::NodeLabel => warn!("Coinbase tag: node_label {change_text}"),
            TagName::NodeSoftware => {
                warn!("The coinbase tag names no node software: {change_text}")
            }
        }
    }
    let tag = NodeCoinbaseTag {
        bytes: fitted.bytes,
        share_chain_id,
    };
    info!("Coinbase tag: {tag}");
    tag
}

/// Check the coinbase tag of a job a miner declares, in `script_prefix`,
/// its scriptSig before the extranonce. A declarator builds the template,
/// so the operator and node lines are its own, but the share lands on this
/// share chain: explorers attribute its block to this share chain when,
/// after the height push, a data push starts with the `P2Poolv2` line and
/// every such push is a tag whose chain line is `share_chain_id`.
///
/// The tag is not a share chain rule and the job is accepted either way;
/// the error says why explorers will not attribute the block, for a
/// warning.
pub(crate) fn check_declared_coinbase_tag(
    script_prefix: &[u8],
    share_chain_id: ShareChainId,
) -> Result<(), String> {
    let mut tags = Script::from_bytes(script_prefix)
        .instructions()
        .skip(1)
        .filter_map(|instruction| match instruction {
            Ok(Instruction::PushBytes(bytes)) => Some(bytes.as_bytes()),
            _ => None,
        })
        .filter(|bytes| starts_with_marker_line(bytes))
        .peekable();
    if tags.peek().is_none() {
        return Err(format!(
            "its scriptSig prefix has no push that starts with the {COINBASE_TAG_MARKER} line"
        ));
    }
    tags.try_for_each(|tag| check_coinbase_tag(tag, share_chain_id.as_bytes()))
}

/// The scriptSig prefix of a job declared on the requested payout outputs
/// (`0x5052`) or `/jd_prepare`: `script_head`, the height push and any push
/// of the client's node, then one push of the coinbase tag this node fits
/// from `operator_name` and `node_subversion` by the shared tag rules
/// (`fit_coinbase_tag`), with the chain line of `share_chain_id`. An empty
/// name is none.
///
/// Every node on one share chain writes the same bytes for the same head and
/// names, so the client carries no tag rules. A name is never refused: one
/// that breaks the name rules is cut or left out, and an empty line is
/// `Unknown`. A head longer than [`MAX_SCRIPT_HEAD_BYTES`] is an error.
/// Whether the head starts with the height push is checked with the rest of
/// the declared prefix (`BchCoinbase::validate`).
pub fn declared_coinbase_prefix(
    script_head: &[u8],
    operator_name: &str,
    node_subversion: &str,
    share_chain_id: ShareChainId,
) -> Result<Vec<u8>, String> {
    if script_head.len() > MAX_SCRIPT_HEAD_BYTES {
        return Err(format!(
            "its scriptSig head is {} bytes, more than {MAX_SCRIPT_HEAD_BYTES}",
            script_head.len()
        ));
    }
    let names = TagNames {
        operator: Some(operator_name).filter(|name| !name.is_empty()),
        subversion: Some(node_subversion).filter(|name| !name.is_empty()),
        node_label: None,
    };
    let fitted = fit_coinbase_tag(names, share_chain_id.as_bytes());
    for change in &fitted.changes {
        debug!(
            "Coinbase tag of a declared job: {:?} {}",
            change.name, change.change
        );
    }
    let tag = PushBytesBuf::try_from(fitted.bytes)
        .map_err(|_| "the coinbase tag does not fit one push".to_string())?;
    let mut prefix = script_head.to_vec();
    prefix.extend_from_slice(Builder::new().push_slice(tag).as_bytes());
    Ok(prefix)
}

#[cfg(test)]
mod tests;
