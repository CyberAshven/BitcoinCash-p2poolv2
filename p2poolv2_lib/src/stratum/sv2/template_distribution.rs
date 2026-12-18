// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Stratum V2 Template Distribution client: block templates from a Template
//! Provider instead of the node's `getblocktemplate`.
//!
//! The node connects to the configured provider, through a SOCKS5 proxy
//! when one is configured (a provider behind Tor or I2P, `super::socks5`)
//! and over Noise when the provider's authority key is pinned, sets up the
//! Template Distribution Protocol, asks for the large templates extension
//! and declares in
//! `CoinbaseOutputConstraints` the most coinbase output bytes it can ever
//! add. The provider then sends `NewTemplate` and `SetNewPrevHash`, and the
//! node asks for each template's transactions with `RequestTransactionData`,
//! unless the provider pushes them. Once a template's parent and transactions
//! are both known it becomes a [`BlockTemplate`], passes the checks a BCHN
//! template passes (CTOR, no witness data, target and bits), and goes to the
//! notifier exactly as a template fetched over RPC does. SV1 and SV2 jobs,
//! share emission and PPLNS payouts therefore do not change.
//!
//! Standard Template Distribution limits a template to what one
//! `RequestTransactionData.Success` carries: 65,535 transactions in one
//! 16 MiB frame, which Bitcoin Cash's block size limit (a 32 MB floor per
//! ten-minute block that ABLA raises with no fixed maximum) outgrows. So
//! after `SetupConnection.Success` the node asks for the large templates
//! extension (`0x4C54`, `super::large_templates`). A provider that grants it
//! pushes every template's transactions after its `NewTemplate`, and the node
//! asks for none. A push is full (pages of up to 65,535 transactions, then
//! the core `Success` with the rest) or a delta on the base, the last
//! template whose transactions arrived complete (a bitmap of the base's
//! transactions it keeps, then the added ones; the list is both in CTOR).
//! Only the block size limit then bounds a template. Each complete list is
//! checked against the template's merkle path before it becomes the base;
//! a list that fails, or a push out of order, ends the connection and the
//! node reconnects, as for any malformed message. A `NewTemplate` before the
//! previous template's `Success` means the provider gave that push up: its
//! transactions and the base are dropped, and the next push is full. A
//! provider that refuses the extension is asked for each template's
//! transactions as before. So is one that does not answer within twice the
//! `SetupConnection` round trip ([`extensions_wait`]), which the
//! specification allows; while the node runs, it is not asked again.
//!
//! A block found on a provided template goes back with `SubmitSolution`.
//! The protocol has no reply to it, so whenever the provider cannot take the
//! solution (its connection is gone, or the coinbase does not fit the
//! message) the block goes to the node over RPC instead.
//!
//! The coinbase is the share chain's: version 2, input sequence `0xfffffffe`
//! and lock time height - 1, which peers check when they validate a share. A
//! provider's own values for these fields are only logged; Bitcoin Cash
//! accepts any. The provider's `coinbase_prefix` is checked: it must be the
//! minimal BIP34 height push this coinbase starts with, written as the push
//! (the specification's form) or as the pushed bytes alone (the form
//! bchn-sv2-bridge sends, which checks submissions against the push). The
//! height comes from the node over RPC, as the parent's height plus one, so a
//! provider on another chain than the node's gets no work mined.
//!
//! The protocol carries no block size limit either. BCHN decides it: the same
//! `getblockheader` call reports the limit for a block on the parent
//! (`ablastate.nextblocksizelimit`): a floor of 32 MB per ten-minute block,
//! scaled by the block's interval after CHIP-2025-03 (3.2 MB per one-minute
//! block, `block_size_floor`), that ABLA raises with no fixed maximum.
//! Templates are checked against that, never a fixed size.
//!
//! Only Bitcoin Cash templates are mapped: a provider that requires coinbase
//! outputs (a Bitcoin provider's segwit commitment) is refused.

use super::ctor_key;
use super::large_templates::{
    CHAIN_MAX_TX_SIZE, ConsensusBounds, LARGE_TEMPLATES_EXTENSION, MAX_CORE_FIELD,
    REQUEST_TRANSACTION_DATA_KEPT, REQUEST_TRANSACTION_DATA_TRANSACTIONS,
    RequestTransactionDataKept, RequestTransactionDataTransactions, SUBMIT_SOLUTION_COINBASE_TX,
    SubmitSolutionCoinbaseTx, TEMPLATE_LIMITS, TEMPLATE_LIMITS_SIZE, TemplateLimits, chunk_frames,
    kept_entries, large_templates_frame,
};
use super::noise::NoiseTransport;
use super::payout_outputs::PAYOUT_OUTPUTS_EXTENSION;
use super::printable::{check_printable, printable_lossy};
use super::session::{Sv2Message, decode_plain_frames, encode_extension_frame, encode_frame};
use super::socks5;
use crate::config::{BitcoinCashNetwork, TemplateProvider};
use crate::shares::bch_asert::{BCH_BLOCK_SPACING, TickSchedule};
use crate::stratum::block_submit::submit_block;
use crate::stratum::merge_disclosure::{
    EXTENSIONS_NEGOTIATION, MERGE_DISCLOSURE_EXTENSION, REQUEST_EXTENSIONS,
    REQUEST_EXTENSIONS_ERROR, REQUEST_EXTENSIONS_SUCCESS, extensions_payload, requested_extensions,
};
use crate::stratum::work::block_template::{BlockTemplate, TemplateTransaction};
use crate::stratum::work::error::WorkError;
use crate::stratum::work::gbt::{
    LOST_CONTACT_AFTER, build_merkle_branches_for_template, compute_merkle_branches,
};
use crate::stratum::work::notify::{NotifyCmd, NotifySender};
use crate::utils::time_provider::{SystemTimeProvider, TimeProvider};
use binary_sv2::{B016M, B064K, Deserialize, Seq064K};
use bitcoin::blockdata::script::Builder;
use bitcoin::consensus::{deserialize, serialize};
use bitcoin::hashes::Hash;
use bitcoin::{Block, BlockHash, Target, Transaction};
use bitcoindrpc::{BitcoinRpcConfig, BitcoindRpcClient, BlockHeaderSummary};
use codec_sv2::Decoder;
use common_messages_sv2::{
    MESSAGE_TYPE_RECONNECT, MESSAGE_TYPE_SETUP_CONNECTION, MESSAGE_TYPE_SETUP_CONNECTION_ERROR,
    MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS, Protocol, Reconnect, SetupConnection,
    SetupConnectionError,
};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use template_distribution_sv2::{
    CoinbaseOutputConstraints, MESSAGE_TYPE_COINBASE_OUTPUT_CONSTRAINTS, MESSAGE_TYPE_NEW_TEMPLATE,
    MESSAGE_TYPE_REQUEST_TRANSACTION_DATA, MESSAGE_TYPE_REQUEST_TRANSACTION_DATA_ERROR,
    MESSAGE_TYPE_REQUEST_TRANSACTION_DATA_SUCCESS, MESSAGE_TYPE_SET_NEW_PREV_HASH,
    MESSAGE_TYPE_SUBMIT_SOLUTION, NewTemplate, RequestTransactionData, RequestTransactionDataError,
    RequestTransactionDataSuccess, SetNewPrevHash, SubmitSolution,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::mpsc;
use tokio::time::{Instant, sleep, sleep_until, timeout};
use tracing::{debug, error, info, warn};

/// Template Distribution Protocol version this client speaks.
const PROTOCOL_VERSION: u16 = 2;

/// Largest coinbase `SubmitSolution` carries by itself: its `coinbase_tx` is
/// a B0_64K. On a connection that negotiated the large templates extension a
/// larger one goes in `SubmitSolution.CoinbaseTx` chunks first, up to the
/// template's `max_coinbase_size`. The coinbase output bytes the node asks
/// the provider to keep free stay this size: a one-minute chipnet block can
/// be smaller than a coinbase at Bitcoin Cash's transaction limit, and a
/// larger coinbase still goes out whenever the template leaves room for it,
/// which the job builder checks (`BlockTemplate::validate_bch_block_size`).
const MAX_SUBMITTED_COINBASE: u32 = 65_535;

/// Coinbase bytes outside its outputs when its script is the 100 bytes a
/// provider must assume: version 4, input count 1, previous output 36,
/// script length 1, script 100, sequence 4 and lock time 4.
const COINBASE_WITHOUT_OUTPUTS: u32 = 150;

/// Bytes of the largest output count the coinbase can need, a CompactSize.
/// The provider accounts for it itself, so it is not part of the reserve.
const OUTPUT_COUNT_SIZE: u32 = 3;

/// `coinbase_output_max_additional_size`: every output byte of the largest
/// coinbase `SubmitSolution` can carry. The PPLNS payouts grow with the
/// miners in the window, so the node declares this bound once instead of a
/// size that a later template could outgrow.
pub(crate) const COINBASE_OUTPUT_RESERVE: u32 =
    MAX_SUBMITTED_COINBASE - COINBASE_WITHOUT_OUTPUTS - OUTPUT_COUNT_SIZE;

/// BCH SigChecks reserve, carried in the protocol's legacy-named
/// `coinbase_output_max_additional_sigops` field. A coinbase executes no
/// scripts, so its SigChecks count is zero regardless of its outputs.
/// See <https://upgradespecs.bitcoincashnode.org/2020-05-15-sigchecks/#counting-rule>.
pub(crate) const COINBASE_OUTPUT_SIGCHECKS: u16 = 0;

/// Block bytes per SigCheck a Bitcoin Cash block may use.
const BYTES_PER_SIGCHECK: u32 = 141;

/// Block header bytes plus the largest transaction count CompactSize.
const HEADER_AND_COUNT_SIZE: u32 = 80 + 9;

/// Templates kept while they wait for their transactions or their
/// `SetNewPrevHash`. Template ids only grow, so the oldest go first.
const MAX_PENDING_TEMPLATES: usize = 16;

/// Found blocks queued for one provider connection.
const SOLUTION_QUEUE: usize = 16;

/// How long a provider the node connects to directly has to accept the
/// connection and to answer the handshake and `SetupConnection`, and the
/// longest the node waits for its answer to `RequestExtensions`
/// ([`extensions_wait`]). A provider behind a proxy gets longer ([`Route`]).
const SETUP_TIMEOUT: Duration = Duration::from_secs(10);

/// How the node reaches a provider, which decides how long the connection
/// may take to open and how long each setup answer may take.
///
/// A Tor circuit to an onion service, and far more so an I2P tunnel, is
/// built when the connection opens, and every answer then crosses several
/// relays. The times are the ones Knuth's Job Declaration client allows its
/// pools on the same links.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Route {
    /// A TCP connection to the provider's address.
    Direct,
    /// Through the SOCKS5 proxy, to anything but an I2P name: Tor.
    Proxy,
    /// Through the SOCKS5 proxy, to an I2P name.
    I2p,
}

impl Route {
    fn of(provider: &TemplateProvider) -> Self {
        match &provider.proxy {
            None => Self::Direct,
            Some(_)
                if socks5::split_host_port(&provider.address)
                    .is_ok_and(|(host, _)| socks5::is_i2p_host(host)) =>
            {
                Self::I2p
            }
            Some(_) => Self::Proxy,
        }
    }

    /// How long opening the connection may take: until the provider, or
    /// the proxy on its behalf, accepts it.
    fn dial_timeout(self) -> Duration {
        match self {
            Self::Direct => SETUP_TIMEOUT,
            Self::Proxy => Duration::from_secs(20),
            Self::I2p => Duration::from_secs(90),
        }
    }

    /// How long the provider has to answer the Noise handshake and
    /// `SetupConnection`, and the longest wait for its answer to
    /// `RequestExtensions`.
    fn reply_timeout(self) -> Duration {
        match self {
            Self::Direct => SETUP_TIMEOUT,
            Self::Proxy => Duration::from_secs(15),
            Self::I2p => Duration::from_secs(45),
        }
    }
}

/// The shortest wait for the answer to `RequestExtensions`, however fast
/// `SetupConnection` was answered.
const MIN_EXTENSIONS_WAIT: Duration = Duration::from_millis(250);

/// The request id of the one `RequestExtensions` this client sends on a
/// connection.
const EXTENSIONS_REQUEST_ID: u16 = 1;

/// First wait before reconnecting to the provider; it doubles up to
/// [`MAX_RECONNECT_DELAY`] while connections keep failing.
const RECONNECT_DELAY: Duration = Duration::from_secs(1);
const MAX_RECONNECT_DELAY: Duration = Duration::from_secs(30);

/// A provider can hear of a block a moment before the node does, so the
/// parent's height is asked for this many times, this far apart.
const HEIGHT_ATTEMPTS: u32 = 10;
const HEIGHT_RETRY_DELAY: Duration = Duration::from_millis(500);

/// Bytes read from the provider socket at a time.
const READ_BUFFER_SIZE: usize = 64 * 1024;

/// A block found on a provided template, on its way back to the provider.
#[derive(Debug)]
pub(crate) struct Solution {
    template_id: u64,
    /// Height of the block, the provided template's.
    height: u64,
    /// The template's `max_coinbase_size`: from its `TemplateLimits`, or
    /// Bitcoin Cash's transaction limit when the provider sent none.
    max_coinbase_size: u64,
    block: Block,
}

/// A template that came from a Template Provider, and the way back to the
/// provider connection that sent it.
#[derive(Debug, Clone)]
pub struct ProvidedTemplate {
    template_id: u64,
    height: u64,
    solutions: mpsc::Sender<Solution>,
    /// The consensus bounds the provider sent for this template in
    /// `TemplateLimits` (`0x09`), when it sent them.
    bounds: Option<ConsensusBounds>,
}

impl ProvidedTemplate {
    /// The bounds of this template's `TemplateLimits`, when the provider
    /// sent one.
    pub(crate) fn bounds(&self) -> Option<ConsensusBounds> {
        self.bounds
    }

    /// Queue `block` for the provider connection that sent this template.
    ///
    /// Gives the block back when that connection has closed or its queue is
    /// full, so the caller can submit it over RPC instead.
    #[cfg_attr(feature = "sim", allow(dead_code))]
    pub(crate) fn submit(&self, block: Block) -> Result<(), Block> {
        self.solutions
            .try_send(Solution {
                template_id: self.template_id,
                height: self.height,
                max_coinbase_size: self
                    .bounds
                    .map_or(CHAIN_MAX_TX_SIZE, |bounds| bounds.max_coinbase_size),
                block,
            })
            .map_err(|refused| refused.into_inner().block)
    }
}

/// The provider's latest `SetNewPrevHash`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ProviderTip {
    template_id: u64,
    prev_hash: BlockHash,
    header_timestamp: u32,
    bits: u32,
    /// Little-endian, as the message carries it.
    target: [u8; 32],
}

/// A `NewTemplate` kept until it can be mined.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AnnouncedTemplate {
    template_id: u64,
    future: bool,
    version: u32,
    coinbase_tx_version: u32,
    coinbase_prefix: Vec<u8>,
    coinbase_tx_input_sequence: u32,
    coinbase_value: u64,
    coinbase_outputs_count: u32,
    coinbase_outputs: Vec<u8>,
    coinbase_tx_locktime: u32,
    merkle_path: Vec<[u8; 32]>,
    /// `None` until `RequestTransactionData.Success` arrives, or the
    /// provider's push of them is complete. A pushed list shares its
    /// transactions with the push base ([`TransactionPush`]).
    transactions: Option<Vec<Arc<Transaction>>>,
    /// The consensus bounds of the template's `TemplateLimits` (`0x09`),
    /// when the provider sent one.
    bounds: Option<ConsensusBounds>,
}

impl AnnouncedTemplate {
    fn from_message(message: &NewTemplate<'_>) -> Self {
        let merkle_path = message
            .merkle_path
            .iter()
            .map(|branch| {
                let mut bytes = [0u8; 32];
                bytes.copy_from_slice(branch.as_bytes());
                bytes
            })
            .collect::<Vec<_>>();
        // A template with no merkle path has no transactions to ask for.
        let transactions = merkle_path.is_empty().then(Vec::new);
        Self {
            template_id: message.template_id,
            future: message.future_template,
            version: message.version,
            coinbase_tx_version: message.coinbase_tx_version,
            coinbase_prefix: message.coinbase_prefix.as_bytes().to_vec(),
            coinbase_tx_input_sequence: message.coinbase_tx_input_sequence,
            coinbase_value: message.coinbase_tx_value_remaining,
            coinbase_outputs_count: message.coinbase_tx_outputs_count,
            coinbase_outputs: message.coinbase_tx_outputs.as_bytes().to_vec(),
            coinbase_tx_locktime: message.coinbase_tx_locktime,
            merkle_path,
            transactions,
            bounds: None,
        }
    }
}

/// A template whose parent and transactions are both known.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ReadyTemplate {
    announced: AnnouncedTemplate,
    tip: ProviderTip,
}

/// What handling one provider message asks the connection to do.
#[derive(Debug, PartialEq, Eq)]
enum SessionAction {
    /// Send this unencrypted frame to the provider.
    Send(Vec<u8>),
    /// Map this template and hand it to the notifier.
    Ready(Box<ReadyTemplate>),
    /// The provider's `Reconnect`: an empty host or a zero port mean its own.
    Reconnect { host: String, port: u16 },
}

/// How a template's push has begun.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PushForm {
    /// Nothing has arrived yet, so a `Kept` may still start a delta.
    Unstarted,
    /// Pages of the whole list.
    Full,
    /// The base's kept transactions, then pages of the added ones.
    Delta,
}

/// A template's transactions while the provider pushes them.
#[derive(Debug)]
struct PartialPush {
    template_id: u64,
    /// The template's merkle path, which the complete list must give.
    merkle_path: Vec<[u8; 32]>,
    form: PushForm,
    /// The transactions so far: a delta's kept ones first, then every page
    /// in order.
    transactions: Vec<Arc<Transaction>>,
}

/// A template's complete pushed transactions, in block order.
#[derive(Debug)]
struct PushedTransactions {
    template_id: u64,
    transactions: Vec<Arc<Transaction>>,
}

/// What a connection that negotiated the large templates extension
/// (`0x4C54`) keeps of the transactions its provider pushes: the base a
/// delta builds on and the template being received, nothing more.
#[derive(Debug, Default)]
struct TransactionPush {
    /// The last template whose transactions arrived complete, full or
    /// delta: the list a `Kept` bitmap is over.
    base: Option<PushedTransactions>,
    /// The template whose transactions are arriving.
    receiving: Option<PartialPush>,
}

impl TransactionPush {
    /// Expect the transactions of `announced`, which follow its
    /// `NewTemplate`.
    ///
    /// A push still arriving was given up by the provider, which sends
    /// nothing more for it and pushes the next template in full: its
    /// transactions are dropped, and the base with them.
    fn announce(&mut self, announced: &AnnouncedTemplate) {
        if let Some(abandoned) = self.receiving.take() {
            info!(
                "Template Provider gave up the push of template {}; template {} comes in full",
                abandoned.template_id, announced.template_id
            );
            self.base = None;
        }
        self.receiving = Some(PartialPush {
            template_id: announced.template_id,
            merkle_path: announced.merkle_path.clone(),
            form: PushForm::Unstarted,
            transactions: Vec::new(),
        });
    }

    /// The push of `template_id`, which must be the one arriving.
    fn arriving(&mut self, template_id: u64) -> Result<&mut PartialPush, String> {
        self.receiving
            .as_mut()
            .filter(|receiving| receiving.template_id == template_id)
            .ok_or_else(|| {
                format!("transactions for template {template_id}, which is not being pushed")
            })
    }

    /// Start a delta with the base's transactions that `message` keeps. It
    /// must come first in the push and name the base.
    fn on_kept(&mut self, message: &RequestTransactionDataKept<'_>) -> Result<(), String> {
        let template_id = message.template_id;
        let base_template_id = message.base_template_id;
        let base = match self.base.as_ref() {
            Some(base) if base.template_id == base_template_id => &base.transactions,
            _ => {
                return Err(format!(
                    "template {template_id} is a delta on template {base_template_id}, which is not the base"
                ));
            }
        };
        let kept = kept_entries(base, message.kept.as_bytes())?;
        let receiving = self.arriving(template_id)?;
        if receiving.form != PushForm::Unstarted {
            return Err(format!("Kept for template {template_id} after its pages"));
        }
        receiving.transactions = kept;
        receiving.form = PushForm::Delta;
        Ok(())
    }

    /// Check that `TemplateLimits` for `template_id` comes in its place:
    /// for the template being pushed, before any of its pages or its
    /// `Kept`.
    fn limits_in_place(&mut self, template_id: u64) -> Result<(), String> {
        let receiving = self.arriving(template_id)?;
        if receiving.form != PushForm::Unstarted {
            return Err(format!(
                "TemplateLimits for template {template_id} after its transactions started"
            ));
        }
        Ok(())
    }

    /// Add a page of the arriving template's transactions. An empty page
    /// is an error: the `Success` that ends a push carries what is left.
    fn on_page(&mut self, message: &RequestTransactionDataTransactions<'_>) -> Result<(), String> {
        if message.transaction_list.is_empty() {
            return Err(format!(
                "empty transaction page for template {}",
                message.template_id
            ));
        }
        let receiving = self.arriving(message.template_id)?;
        receiving
            .transactions
            .extend(decode_transactions(&message.transaction_list)?);
        if receiving.form == PushForm::Unstarted {
            receiving.form = PushForm::Full;
        }
        Ok(())
    }

    /// End the arriving template's push with the transactions of its
    /// `RequestTransactionData.Success`, check the complete list against the
    /// template's merkle path, and make it the base.
    ///
    /// Returns the list. A Success for another template, or a list that does
    /// not give the merkle path, is an error.
    fn complete(
        &mut self,
        message: &RequestTransactionDataSuccess<'_>,
    ) -> Result<Vec<Arc<Transaction>>, String> {
        let template_id = message.template_id;
        let Some(mut receiving) = self
            .receiving
            .take()
            .filter(|receiving| receiving.template_id == template_id)
        else {
            return Err(format!(
                "RequestTransactionData.Success for template {template_id}, which is not being pushed"
            ));
        };
        receiving
            .transactions
            .extend(decode_transactions(&message.transaction_list)?);
        if receiving.form == PushForm::Delta {
            receiving
                .transactions
                .sort_by_cached_key(|transaction| ctor_key(transaction));
        }
        if !gives_merkle_path(&receiving.transactions, &receiving.merkle_path) {
            return Err(format!(
                "the transactions pushed for template {template_id} do not give its merkle path"
            ));
        }
        let transactions = receiving.transactions.clone();
        self.base = Some(PushedTransactions {
            template_id,
            transactions: receiving.transactions,
        });
        Ok(transactions)
    }
}

/// The Template Distribution state of one provider connection, without I/O.
#[derive(Default)]
struct ProviderSession {
    tip: Option<ProviderTip>,
    pending: BTreeMap<u64, AnnouncedTemplate>,
    /// Set when the connection negotiated the large templates extension: the
    /// provider then pushes every template's transactions.
    push: Option<TransactionPush>,
    /// The provider did not answer `RequestExtensions` in time, so an answer
    /// may still come; the first is logged and ignored.
    extensions_unanswered: bool,
    /// The template id of the latest `NewTemplate`, which a
    /// `TemplateLimits` must name.
    latest_announced: Option<u64>,
}

impl ProviderSession {
    /// The session of a connection that negotiated the large templates
    /// extension (`0x4C54`): the provider pushes every template's
    /// transactions, so none are asked for.
    fn with_large_templates() -> Self {
        Self {
            push: Some(TransactionPush::default()),
            ..Self::default()
        }
    }

    /// The session of a connection whose provider did not answer
    /// `RequestExtensions` in time. The connection is standard: an answer
    /// that comes later is ignored, as the extensions specification says,
    /// with one warning.
    fn with_unanswered_extensions() -> Self {
        Self {
            extensions_unanswered: true,
            ..Self::default()
        }
    }

    /// Handle one message from the provider: a base protocol message goes to
    /// [`Self::on_message`], a large templates message to
    /// [`Self::on_large_templates`] when this connection negotiated the
    /// extension, and a message of an extension this connection did not
    /// negotiate is ignored. A late answer to `RequestExtensions` is ignored
    /// too, with a warning the first time.
    fn dispatch(&mut self, message: Sv2Message) -> Result<Vec<SessionAction>, String> {
        let Sv2Message {
            extension_type,
            message_type,
            mut payload,
            channel_message,
        } = message;
        match extension_type {
            0 => self.on_message(message_type, &mut payload),
            LARGE_TEMPLATES_EXTENSION if self.push.is_some() => {
                if channel_message {
                    return Err(format!(
                        "large templates message type {message_type} with the channel bit set"
                    ));
                }
                self.on_large_templates(message_type, &mut payload)?;
                Ok(Vec::new())
            }
            // CHIP-2026-12 Handshake Rules, rule 5: a frame of an extension
            // the connection was not granted ends it. Template Distribution
            // grants only `0x4C54`.
            LARGE_TEMPLATES_EXTENSION | PAYOUT_OUTPUTS_EXTENSION | MERGE_DISCLOSURE_EXTENSION => {
                Err(format!(
                    "a message of extension {extension_type:#06x}, which this connection was not granted"
                ))
            }
            EXTENSIONS_NEGOTIATION
                if self.extensions_unanswered
                    && matches!(
                        message_type,
                        REQUEST_EXTENSIONS_SUCCESS | REQUEST_EXTENSIONS_ERROR
                    ) =>
            {
                self.extensions_unanswered = false;
                warn!(
                    "Template Provider answered RequestExtensions after the wait; ignoring the answer, the connection stays standard"
                );
                Ok(Vec::new())
            }
            other => {
                debug!("Ignoring a Template Provider message of extension {other:#06x}");
                Ok(Vec::new())
            }
        }
    }

    /// Handle one message from the provider.
    ///
    /// A malformed message is an error, which ends the connection. Messages
    /// this client does not use are ignored. On a connection that negotiated
    /// large templates, `RequestTransactionData.Success` ends a template's
    /// push ([`TransactionPush::complete`]), and a push that does not give
    /// the template's merkle path is an error too.
    fn on_message(
        &mut self,
        message_type: u8,
        payload: &mut [u8],
    ) -> Result<Vec<SessionAction>, String> {
        match message_type {
            MESSAGE_TYPE_NEW_TEMPLATE => {
                let message =
                    NewTemplate::from_bytes(payload).map_err(|error| format!("{error:?}"))?;
                self.on_new_template(&message)
            }
            MESSAGE_TYPE_SET_NEW_PREV_HASH => {
                let message =
                    SetNewPrevHash::from_bytes(payload).map_err(|error| format!("{error:?}"))?;
                Ok(self.on_set_new_prev_hash(&message))
            }
            MESSAGE_TYPE_REQUEST_TRANSACTION_DATA_SUCCESS => {
                let message = RequestTransactionDataSuccess::from_bytes(payload)
                    .map_err(|error| format!("{error:?}"))?;
                match self.push.as_mut() {
                    Some(push) => {
                        let transactions = push.complete(&message)?;
                        Ok(self.on_pushed(message.template_id, transactions))
                    }
                    None => Ok(self.on_transactions(&message)),
                }
            }
            MESSAGE_TYPE_REQUEST_TRANSACTION_DATA_ERROR => {
                let message = RequestTransactionDataError::from_bytes(payload)
                    .map_err(|error| format!("{error:?}"))?;
                check_printable(
                    "RequestTransactionData.Error.error_code",
                    message.error_code.as_bytes(),
                )?;
                self.on_transaction_error(&message);
                Ok(Vec::new())
            }
            MESSAGE_TYPE_RECONNECT => {
                let message =
                    Reconnect::from_bytes(payload).map_err(|error| format!("{error:?}"))?;
                check_printable("Reconnect.new_host", message.new_host.as_bytes())?;
                Ok(vec![SessionAction::Reconnect {
                    host: message.new_host.as_utf8_or_hex(),
                    port: message.new_port,
                }])
            }
            other => {
                debug!("Ignoring Template Distribution message type {other:#04x}");
                Ok(Vec::new())
            }
        }
    }

    /// Keep the template and ask for its transactions, unless the provider
    /// pushes them: then they follow this message.
    ///
    /// A template for the current parent is refused before any
    /// `SetNewPrevHash`, which it would relate to. Its pushed transactions
    /// still arrive, and still become the base.
    fn on_new_template(&mut self, message: &NewTemplate<'_>) -> Result<Vec<SessionAction>, String> {
        let announced = AnnouncedTemplate::from_message(message);
        self.latest_announced = Some(announced.template_id);
        if let Some(push) = self.push.as_mut() {
            push.announce(&announced);
        }
        if !announced.future && self.tip.is_none() {
            warn!(
                "Template Provider sent current template {} before any SetNewPrevHash",
                announced.template_id
            );
            return Ok(Vec::new());
        }
        let template_id = announced.template_id;
        let needs_transactions = announced.transactions.is_none() && self.push.is_none();
        self.pending.insert(template_id, announced);
        while self.pending.len() > MAX_PENDING_TEMPLATES {
            self.pending.pop_first();
        }
        let mut actions = Vec::with_capacity(1);
        if needs_transactions {
            actions.push(SessionAction::Send(encode_frame(
                RequestTransactionData { template_id },
                MESSAGE_TYPE_REQUEST_TRANSACTION_DATA,
            )?));
        }
        actions.extend(self.take_ready(template_id));
        Ok(actions)
    }

    /// Move to the new parent. Templates for the old one, and future
    /// templates this message did not activate, can no longer be mined.
    fn on_set_new_prev_hash(&mut self, message: &SetNewPrevHash<'_>) -> Vec<SessionAction> {
        let mut prev_hash = [0u8; 32];
        prev_hash.copy_from_slice(message.prev_hash.as_bytes());
        let mut target = [0u8; 32];
        target.copy_from_slice(message.target.as_bytes());
        let tip = ProviderTip {
            template_id: message.template_id,
            prev_hash: BlockHash::from_byte_array(prev_hash),
            header_timestamp: message.ntime_start,
            bits: message.n_bits,
            target,
        };
        self.tip = Some(tip);
        self.pending
            .retain(|template_id, _| *template_id == tip.template_id);
        if self.pending.is_empty() {
            warn!(
                "Template Provider activated template {}, which it never announced",
                tip.template_id
            );
        }
        self.take_ready(tip.template_id).into_iter().collect()
    }

    fn on_transactions(
        &mut self,
        message: &RequestTransactionDataSuccess<'_>,
    ) -> Vec<SessionAction> {
        let template_id = message.template_id;
        let Some(announced) = self.pending.get_mut(&template_id) else {
            debug!("Transactions for Template Provider template {template_id}, no longer pending");
            return Vec::new();
        };
        match decode_transactions(&message.transaction_list) {
            Ok(transactions) => {
                announced.transactions = Some(transactions);
                self.take_ready(template_id).into_iter().collect()
            }
            Err(decode_error) => {
                error!(
                    "Template Provider template {template_id} has a malformed transaction: {decode_error}"
                );
                self.pending.remove(&template_id);
                Vec::new()
            }
        }
    }

    fn on_transaction_error(&mut self, message: &RequestTransactionDataError<'_>) {
        warn!(
            "Template Provider refused transactions for template {}: {}",
            message.template_id,
            message.error_code.as_utf8_or_hex()
        );
        self.pending.remove(&message.template_id);
    }

    /// Handle one large templates (`0x4C54`) message on a connection that
    /// negotiated the extension: the `TemplateLimits` of the latest
    /// template, a page of the pushed template's transactions, or the `Kept`
    /// that starts a delta. Another message of the extension, a malformed
    /// one or one out of the push's order is an error, which ends the
    /// connection.
    fn on_large_templates(&mut self, message_type: u8, payload: &mut [u8]) -> Result<(), String> {
        if message_type == TEMPLATE_LIMITS {
            return self.on_template_limits(payload);
        }
        let push = self
            .push
            .as_mut()
            .ok_or("large templates message without the extension")?;
        match message_type {
            REQUEST_TRANSACTION_DATA_TRANSACTIONS => {
                let message = RequestTransactionDataTransactions::from_bytes(payload)
                    .map_err(|error| format!("{error:?}"))?;
                push.on_page(&message)
            }
            REQUEST_TRANSACTION_DATA_KEPT => {
                let message = RequestTransactionDataKept::from_bytes(payload)
                    .map_err(|error| format!("{error:?}"))?;
                push.on_kept(&message)
            }
            other => Err(format!(
                "unsupported large templates message type {other:#04x}"
            )),
        }
    }

    /// Take `TemplateLimits` (`0x09`): the consensus bounds of the latest
    /// template, which the template is checked against and its block and
    /// coinbase are bounded by in place of the Node API's (CHIP-2026-12
    /// `0x09` rules 3 and 4).
    ///
    /// It must be the fixed 36-byte payload, name the latest `NewTemplate`,
    /// come before that template's pages or `Kept`, and carry valid bounds
    /// ([`ConsensusBounds::from_template_limits`]); anything else is an
    /// error, which ends the connection.
    fn on_template_limits(&mut self, payload: &mut [u8]) -> Result<(), String> {
        if payload.len() != TEMPLATE_LIMITS_SIZE {
            return Err(format!(
                "TemplateLimits of {} bytes, not {TEMPLATE_LIMITS_SIZE}",
                payload.len()
            ));
        }
        let limits = TemplateLimits::from_bytes(payload).map_err(|error| format!("{error:?}"))?;
        let template_id = limits.template_id;
        if self.latest_announced != Some(template_id) {
            return Err(format!(
                "TemplateLimits for template {template_id}, which is not the latest announced"
            ));
        }
        if let Some(push) = self.push.as_mut() {
            push.limits_in_place(template_id)?;
        }
        let bounds = ConsensusBounds::from_template_limits(&limits)?;
        if let Some(announced) = self.pending.get_mut(&template_id) {
            announced.bounds = Some(bounds);
        }
        debug!(
            "Template Provider template {template_id}: block size limit {}, largest transaction {}, largest coinbase {}, smallest transaction {}",
            bounds.block_size_limit,
            bounds.max_tx_size,
            bounds.max_coinbase_size,
            bounds.min_tx_size
        );
        Ok(())
    }

    /// Give a pushed template its complete transactions, already checked
    /// against its merkle path, and the template, if it can be mined now.
    fn on_pushed(
        &mut self,
        template_id: u64,
        transactions: Vec<Arc<Transaction>>,
    ) -> Vec<SessionAction> {
        let Some(announced) = self.pending.get_mut(&template_id) else {
            debug!(
                "Pushed transactions for Template Provider template {template_id}, no longer pending"
            );
            return Vec::new();
        };
        announced.transactions = Some(transactions);
        self.take_ready(template_id).into_iter().collect()
    }

    /// The template, if it can be mined now: its transactions are known and
    /// it is either the template the latest `SetNewPrevHash` activated or a
    /// template for the current parent. Older pending templates go with it.
    fn take_ready(&mut self, template_id: u64) -> Option<SessionAction> {
        let tip = self.tip?;
        let announced = self.pending.get(&template_id)?;
        let active = !announced.future || tip.template_id == template_id;
        if !active || announced.transactions.is_none() {
            return None;
        }
        let announced = self.pending.remove(&template_id)?;
        self.pending
            .retain(|pending_id, _| *pending_id > template_id);
        Some(SessionAction::Ready(Box::new(ReadyTemplate {
            announced,
            tip,
        })))
    }
}

/// The transactions of a `RequestTransactionData.Success` or of a pushed
/// page, each serialized as Bitcoin Cash serializes it.
fn decode_transactions(
    transaction_list: &Seq064K<'_, B016M<'_>>,
) -> Result<Vec<Arc<Transaction>>, String> {
    transaction_list
        .iter()
        .map(|raw| {
            deserialize::<Transaction>(raw.as_bytes())
                .map(Arc::new)
                .map_err(|decode_error| decode_error.to_string())
        })
        .collect()
}

/// Whether `transactions`, in block order after a placeholder coinbase, give
/// `merkle_path`: the coinbase's merkle path at position 0, as a
/// `NewTemplate` carries it.
fn gives_merkle_path(transactions: &[Arc<Transaction>], merkle_path: &[[u8; 32]]) -> bool {
    let txids = transactions
        .iter()
        .map(|transaction| transaction.compute_txid().to_raw_hash())
        .collect();
    compute_merkle_branches(txids)
        .iter()
        .map(|branch| branch.to_byte_array())
        .eq(merkle_path.iter().copied())
}

/// The floor of the network's adaptive block size limit (ABLA) for a block
/// of `interval` ticks: 32 MB on mainnet and regtest, 2 MB on chipnet, 256
/// MB on scalenet (`nDefaultConsensusBlockSize` in BCHN's
/// `src/chainparams.cpp`) for a ten-minute block. CHIP-2025-03 scales the
/// limit, floor included, by the block's interval: a one-minute block's
/// floor is a tenth. The limit never goes below it, so a block within the
/// floor is never too large.
fn block_size_floor(network: BitcoinCashNetwork, interval: i64) -> u64 {
    let ten_minute_floor: u64 = match network {
        BitcoinCashNetwork::Mainnet | BitcoinCashNetwork::Regtest => 32_000_000,
        BitcoinCashNetwork::Chipnet => 2_000_000,
        BitcoinCashNetwork::Scalenet => 256_000_000,
    };
    ten_minute_floor * interval.clamp(1, BCH_BLOCK_SPACING) as u64 / BCH_BLOCK_SPACING as u64
}

/// The interval, in ticks, of a block at `height`: `parent_next_interval`,
/// the parent's `next_target_time` as the node reports it with the parent,
/// or, from a node that reports none, the network's pins by height.
fn block_interval(
    network: BitcoinCashNetwork,
    height: u64,
    parent_next_interval: Option<i64>,
) -> i64 {
    parent_next_interval.unwrap_or_else(|| {
        height
            .checked_sub(1)
            .and_then(|parent| u32::try_from(parent).ok())
            .map_or(BCH_BLOCK_SPACING, |parent| {
                TickSchedule::for_network(network).interval_after(parent)
            })
    })
}

/// Block size limit a provided template at `height` is checked against.
///
/// `reported` is the latest limit BCHN reported for a block on a template's
/// parent (`ablastate.nextblocksizelimit`), the same limit its own
/// `getblocktemplate` reports as `sizelimit`. BCHN manages the limit, so it is
/// used whatever its size. Only while BCHN has reported none, because it is
/// unreachable or keeps no ABLA state, does the network's floor stand in,
/// scaled to the new block's interval: the parent's next interval as the
/// node reports it (`parent_next_interval`), else by the pins.
fn template_size_limit(
    reported: Option<u64>,
    network: BitcoinCashNetwork,
    height: u64,
    parent_next_interval: Option<i64>,
) -> u64 {
    reported.unwrap_or_else(|| {
        block_size_floor(
            network,
            block_interval(network, height, parent_next_interval),
        )
    })
}

/// The scriptSig start of every coinbase this pool builds at `height`: the
/// minimal BIP34 height push.
fn height_push(height: u64) -> Result<Vec<u8>, WorkError> {
    let height = i64::try_from(height).map_err(|_| WorkError {
        message: format!("block height {height} does not fit a script number"),
    })?;
    Ok(Builder::new().push_int(height).into_script().into_bytes())
}

/// Whether a coinbase starting with `push` satisfies the provider's
/// `prefix`: as the specification writes it, or as the pushed bytes that
/// bchn-sv2-bridge sends and expects behind their length.
fn prefix_matches_height_push(prefix: &[u8], push: &[u8]) -> bool {
    let length_prefixed = u8::try_from(prefix.len())
        .is_ok_and(|length| push.split_first() == Some((&length, prefix)));
    prefix == push || length_prefixed
}

/// Build the [`BlockTemplate`] for `ready` at `height` and check it as a BCHN
/// template is checked, against the block size limit `size_limit`: the
/// node's, unless the provider sent the template's `TemplateLimits`, whose
/// bounds then apply instead, its largest transaction included.
///
/// `now` (seconds since the epoch) refreshes the time of a template that came
/// after its `SetNewPrevHash`. `solutions` is the queue of the connection
/// the template came on.
fn provided_block_template(
    ready: ReadyTemplate,
    height: u64,
    size_limit: u64,
    now: u32,
    solutions: mpsc::Sender<Solution>,
) -> Result<BlockTemplate, WorkError> {
    let template_id = ready.announced.template_id;
    let invalid = |message: &str| WorkError {
        message: format!("Template Provider template {template_id}: {message}"),
    };
    let announced = ready.announced;
    let tip = ready.tip;
    let bounds = announced.bounds;
    let size_limit = bounds.map_or(size_limit, |bounds| bounds.block_size_limit);
    if announced.coinbase_outputs_count != 0 || !announced.coinbase_outputs.is_empty() {
        return Err(invalid(
            "requires coinbase outputs, which a Bitcoin Cash share chain coinbase cannot carry",
        ));
    }
    if !prefix_matches_height_push(&announced.coinbase_prefix, &height_push(height)?) {
        return Err(invalid(&format!(
            "coinbase prefix {} is not the height push for height {height}",
            hex::encode(&announced.coinbase_prefix)
        )));
    }
    if announced.coinbase_tx_version != 2
        || announced.coinbase_tx_input_sequence != 0xffff_fffe
        || u64::from(announced.coinbase_tx_locktime) + 1 != height
    {
        debug!(
            "Template Provider template {} asks for coinbase version {}, sequence {:#x} and lock time {}; the share chain coinbase keeps version 2, sequence 0xfffffffe and lock time height - 1",
            template_id,
            announced.coinbase_tx_version,
            announced.coinbase_tx_input_sequence,
            announced.coinbase_tx_locktime
        );
    }
    let transactions = announced.transactions.unwrap_or_default();
    let max_tx_size = bounds.map_or(CHAIN_MAX_TX_SIZE, |bounds| bounds.max_tx_size);
    if let Some(oversized) = transactions
        .iter()
        .find(|transaction| transaction.total_size() as u64 > max_tx_size)
    {
        return Err(invalid(&format!(
            "transaction {} of {} bytes is past the {max_tx_size}-byte transaction limit",
            oversized.compute_txid(),
            oversized.total_size()
        )));
    }
    let transaction_bytes = transactions
        .iter()
        .map(|transaction| transaction.total_size() as u64)
        .sum::<u64>();
    if transaction_bytes + u64::from(HEADER_AND_COUNT_SIZE) + u64::from(MAX_SUBMITTED_COINBASE)
        > size_limit
    {
        return Err(invalid("transactions leave no room for the coinbase"));
    }
    let target = Target::from_le_bytes(tip.target);
    let template = BlockTemplate {
        version: announced.version as i32,
        rules: Vec::new(),
        vbavailable: HashMap::with_capacity(0),
        vbrequired: 0,
        previousblockhash: tip.prev_hash.to_string(),
        transactions: transactions
            .iter()
            .map(|transaction| TemplateTransaction {
                data: hex::encode(serialize(transaction.as_ref())),
                txid: transaction.compute_txid().to_string(),
                hash: transaction.compute_txid().to_string(),
                depends: Vec::new(),
                fee: 0,
                sigops: 0,
                weight: 0,
            })
            .collect(),
        coinbaseaux: HashMap::with_capacity(0),
        coinbasevalue: announced.coinbase_value,
        longpollid: template_id.to_string(),
        target: hex::encode(target.to_be_bytes()),
        mintime: tip.header_timestamp,
        mutable: Vec::new(),
        noncerange: "00000000ffffffff".to_string(),
        sigoplimit: size_limit / u64::from(BYTES_PER_SIGCHECK),
        sizelimit: size_limit,
        weightlimit: 0,
        curtime: tip.header_timestamp.max(now),
        bits: format!("{:08x}", tip.bits),
        height: u32::try_from(height).map_err(|_| invalid("height does not fit 32 bits"))?,
        default_witness_commitment: None,
        provided: Some(ProvidedTemplate {
            template_id,
            height,
            solutions,
            bounds,
        }),
        light: None,
        min_difficulty_mark: None,
    };
    template.validate_bch()?;
    let branches = build_merkle_branches_for_template(&template)?
        .into_iter()
        .map(|branch| branch.to_byte_array())
        .collect::<Vec<_>>();
    if branches != announced.merkle_path {
        return Err(invalid("merkle path does not match its transactions"));
    }
    Ok(template)
}

/// The `SetupConnection` for the Template Distribution Protocol.
fn setup_connection_frame(provider: &TemplateProvider) -> Result<Vec<u8>, String> {
    let (host, port) = provider
        .address
        .rsplit_once(':')
        .and_then(|(host, port)| Some((host, port.parse::<u16>().ok()?)))
        .ok_or("template provider address is not HOST:PORT")?;
    // `STR0_255` is printable ASCII: a host name outside it goes out with
    // `?` in place of each other byte.
    let host = printable_lossy(host);
    encode_frame(
        SetupConnection {
            protocol: Protocol::TemplateDistributionProtocol,
            min_version: PROTOCOL_VERSION,
            max_version: PROTOCOL_VERSION,
            flags: 0,
            endpoint_host: host
                .as_str()
                .try_into()
                .map_err(|error| format!("endpoint host: {error:?}"))?,
            endpoint_port: port,
            vendor: "p2poolv2"
                .try_into()
                .map_err(|error| format!("vendor: {error:?}"))?,
            hardware_version: ""
                .try_into()
                .map_err(|error| format!("hardware version: {error:?}"))?,
            firmware: crate::VERSION
                .try_into()
                .map_err(|error| format!("firmware: {error:?}"))?,
            device_id: ""
                .try_into()
                .map_err(|error| format!("device id: {error:?}"))?,
        },
        MESSAGE_TYPE_SETUP_CONNECTION,
    )
}

/// Reserve bytes for the largest PPLNS coinbase and zero BCH SigChecks.
fn coinbase_output_constraints_frame() -> Result<Vec<u8>, String> {
    encode_frame(
        CoinbaseOutputConstraints {
            coinbase_output_max_additional_size: COINBASE_OUTPUT_RESERVE,
            coinbase_output_max_additional_sigops: COINBASE_OUTPUT_SIGCHECKS,
        },
        MESSAGE_TYPE_COINBASE_OUTPUT_CONSTRAINTS,
    )
}

/// The frames that send `solution`: `SubmitSolution`, preceded by
/// `SubmitSolution.CoinbaseTx` (`0x08`) chunks when the coinbase is more than
/// the 65,535 bytes the core message carries and the connection negotiated
/// the large templates extension (`large_templates`). `None` when the
/// coinbase cannot go to the provider: past 65,535 bytes without the
/// extension, or past the template's `max_coinbase_size`.
fn submit_solution_frames(solution: &Solution, large_templates: bool) -> Option<Vec<Vec<u8>>> {
    let coinbase = serialize(solution.block.txdata.first()?);
    if coinbase.len() > MAX_CORE_FIELD
        && (!large_templates || coinbase.len() as u64 > solution.max_coinbase_size)
    {
        return None;
    }
    let template_id = solution.template_id;
    let (mut frames, tail) = chunk_frames(&coinbase, 8, |chunk| {
        large_templates_frame(
            SUBMIT_SOLUTION_COINBASE_TX,
            false,
            SubmitSolutionCoinbaseTx {
                template_id,
                coinbase_tx_chunk: chunk,
            },
        )
    })
    .ok()?;
    frames.push(
        encode_frame(
            SubmitSolution {
                template_id,
                version: solution.block.header.version.to_consensus() as u32,
                ntime: solution.block.header.time,
                nonce: solution.block.header.nonce,
                coinbase_tx: B064K::new(tail).ok()?,
            },
            MESSAGE_TYPE_SUBMIT_SOLUTION,
        )
        .ok()?,
    );
    Some(frames)
}

/// Frames to and from the provider, encrypted when its key is pinned.
enum Transport {
    Plain { decoder: Decoder, inbox: Vec<u8> },
    Noise(Box<NoiseTransport>),
}

impl Transport {
    /// Complete messages in `incoming`, of the base protocol and of any
    /// extension: the session tells which it takes
    /// ([`ProviderSession::dispatch`]).
    fn decode(&mut self, incoming: &[u8]) -> Result<Vec<Sv2Message>, String> {
        match self {
            Transport::Plain { decoder, inbox } => decode_plain_frames(decoder, inbox, incoming),
            Transport::Noise(noise) => noise.decode(incoming),
        }
    }

    /// Bytes to write for one unencrypted frame.
    fn wire(&mut self, frame: Vec<u8>) -> Result<Vec<u8>, String> {
        match self {
            Transport::Plain { .. } => Ok(frame),
            Transport::Noise(noise) => noise.encrypt(frame),
        }
    }
}

/// Why a provider connection ended.
#[derive(Debug, PartialEq, Eq)]
enum ConnectionEnd {
    /// The notifier is gone, so the node is stopping.
    NotifierClosed,
    /// The provider sent `Reconnect`: the next connection goes there.
    Redirected(TemplateProvider),
    /// Anything else: the client reconnects.
    Failed(String),
}

/// Start the task that takes templates from `provider` and sends them to
/// the notifier, in place of `start_gbt`.
///
/// The task keeps reconnecting while the node runs, waiting longer after
/// each failed connection up to [`MAX_RECONNECT_DELAY`]. Miners keep the
/// last template meanwhile, until no connection has published a template
/// for [`LOST_CONTACT_AFTER`]: then mining work is withdrawn, as it is when
/// `getblocktemplate` fails that long, and the next template brings it
/// back. It ends when the notifier's receiver is dropped. `bitcoin_config`
/// is the node templates are checked against and blocks fall back to.
///
/// A provider must grant the large templates extension (`0x4C54`): one that
/// refuses it or does not answer is a failed connection, with an error that
/// names the extension (CHIP-2026-12 Serving Bitcoin Cash, rule 4). Only
/// `backward_compatible` (the `sv2_backward_compatible` setting) lets a
/// connection go on without it, with a warning.
pub async fn start_template_provider(
    provider: TemplateProvider,
    bitcoin_config: BitcoinRpcConfig,
    notify_tx: NotifySender,
    backward_compatible: bool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let bitcoind = BitcoindRpcClient::new(
        &bitcoin_config.url,
        &bitcoin_config.username,
        &bitcoin_config.password,
    )
    .map_err(|error| WorkError {
        message: format!("Failed to create the bitcoind client: {error}"),
    })?;
    info!(
        "Taking block templates from the Stratum V2 Template Provider at {} ({}{})",
        provider.address,
        if provider.authority_public_key.is_some() {
            "Noise, pinned authority key"
        } else {
            "unencrypted, loopback"
        },
        match &provider.proxy {
            Some(proxy) => format!(", through the SOCKS5 proxy at {proxy}"),
            None => String::new(),
        }
    );
    if backward_compatible {
        warn!(
            "sv2_backward_compatible is set: a Template Provider that does not grant the large templates extension (0x4C54) is served standard Template Distribution, on which templates with more than 65,535 transactions, replies larger than 16,777,215 bytes and coinbase fields of more than 65,535 bytes fail"
        );
    }
    tokio::spawn(async move {
        keep_connected(
            &provider,
            &bitcoind,
            &notify_tx,
            LOST_CONTACT_AFTER,
            backward_compatible,
        )
        .await;
    });
    Ok(())
}

/// Run provider connections one after another until the notifier is gone.
///
/// A `Reconnect` sends the next connection to the address it names, after
/// [`RECONNECT_DELAY`]; any other end of a connection returns to the
/// configured provider, which may redirect again.
///
/// Once `lost_contact_after` has passed since the last connection that
/// published a template ended, with no connection publishing since, mining
/// work is withdrawn ([`NotifyCmd::Withdraw`]), once. A provider sends
/// templates only when they change, so an open connection keeps the work
/// however quiet it is.
///
/// With `backward_compatible`, the addresses of providers that ignored
/// `RequestExtensions` are kept while the client runs: later connections to
/// them do not ask ([`open_connection`]).
async fn keep_connected(
    provider: &TemplateProvider,
    bitcoind: &BitcoindRpcClient,
    notify_tx: &NotifySender,
    lost_contact_after: Duration,
    backward_compatible: bool,
) {
    let mut target = provider.clone();
    let mut delay = RECONNECT_DELAY;
    let mut lost_since: Option<Instant> = None;
    let mut withdrawn = false;
    let mut silent_providers = HashSet::with_capacity(1);
    loop {
        let (end, published) = serve_provider(
            &target,
            bitcoind,
            notify_tx,
            &mut silent_providers,
            backward_compatible,
        )
        .await;
        if published {
            lost_since = None;
            withdrawn = false;
        }
        let pause = match end {
            ConnectionEnd::NotifierClosed => {
                info!("Notifier closed, stopping the Template Provider client");
                return;
            }
            ConnectionEnd::Redirected(next) => {
                info!(
                    "Template Provider at {} redirected the node to {}",
                    target.address, next.address
                );
                target = next;
                delay = RECONNECT_DELAY;
                RECONNECT_DELAY
            }
            ConnectionEnd::Failed(reason) => {
                if published {
                    delay = RECONNECT_DELAY;
                }
                warn!(
                    "Template Provider connection to {} ended: {reason}; reconnecting to {} in {}s",
                    target.address,
                    provider.address,
                    delay.as_secs()
                );
                target = provider.clone();
                let pause = delay;
                delay = (delay * 2).min(MAX_RECONNECT_DELAY);
                pause
            }
        };
        let withdraw_at = *lost_since.get_or_insert_with(Instant::now) + lost_contact_after;
        let reconnect_at = Instant::now() + pause;
        if !withdrawn && withdraw_at <= reconnect_at {
            sleep_until(withdraw_at).await;
            warn!(
                "No Template Provider connection has published a template for {} seconds; withdrawing mining work",
                lost_contact_after.as_secs()
            );
            if notify_tx.send(NotifyCmd::Withdraw).await.is_err() {
                info!("Notifier closed, stopping the Template Provider client");
                return;
            }
            withdrawn = true;
        }
        sleep_until(reconnect_at).await;
    }
}

/// Serve one provider connection until it ends.
///
/// Returns why it ended and whether it published a template. Solutions
/// still queued for it then go to the node over RPC. `silent_providers` is
/// the client's list of providers not to ask for extensions, and
/// `backward_compatible` lets a connection go on without `0x4C54`
/// ([`open_connection`]).
async fn serve_provider(
    provider: &TemplateProvider,
    bitcoind: &BitcoindRpcClient,
    notify_tx: &NotifySender,
    silent_providers: &mut HashSet<String>,
    backward_compatible: bool,
) -> (ConnectionEnd, bool) {
    let (solutions_tx, mut solutions_rx) = mpsc::channel(SOLUTION_QUEUE);
    let (end, published) =
        match open_connection(provider, silent_providers, backward_compatible).await {
            Ok((transport, stream, session, early_messages)) => {
                let (mut reader, writer) = stream.into_split();
                let mut connection = ProviderConnection {
                    provider,
                    bitcoind,
                    notify_tx,
                    transport,
                    writer,
                    session,
                    parent: None,
                    reported_size_limit: None,
                    found_block: None,
                    solutions_tx,
                    published: false,
                };
                let end = connection
                    .run(&mut reader, &mut solutions_rx, early_messages)
                    .await;
                (end, connection.published)
            }
            Err(reason) => (ConnectionEnd::Failed(reason), false),
        };
    solutions_rx.close();
    while let Ok(solution) = solutions_rx.try_recv() {
        submit_block(&solution.block, bitcoind).await;
    }
    (end, published)
}

/// Connect, run the Noise handshake when the key is pinned, set up the
/// Template Distribution Protocol, ask for the large templates extension
/// ([`negotiate_large_templates`]) and declare the coinbase output
/// constraints.
///
/// A provider that does not grant the extension, by refusing it or by not
/// answering within the wait, fails the connection with an error naming
/// `0x4C54`, and the client connects again later (CHIP-2026-12 Serving
/// Bitcoin Cash, rule 4): a Bitcoin Cash template may need it, so the node
/// never goes on in standard Template Distribution by its own choice.
///
/// Only with `backward_compatible` does such a connection go on standard,
/// with a warning that names what fails on it. Then a provider in
/// `silent_providers` is not asked: it ignored `RequestExtensions` before.
/// One that ignores it now joins them.
///
/// Also returns the connection's session, which takes pushed transactions
/// when the provider granted the extension, and any messages that arrived
/// with the setup reply or while the node waited for the extension's answer.
async fn open_connection(
    provider: &TemplateProvider,
    silent_providers: &mut HashSet<String>,
    backward_compatible: bool,
) -> Result<(Transport, TcpStream, ProviderSession, Vec<Sv2Message>), String> {
    let route = Route::of(provider);
    let mut stream = timeout(route.dial_timeout(), dial(provider))
        .await
        .map_err(|_| "connect timed out".to_string())??;
    if let Err(nodelay_error) = stream.set_nodelay(true) {
        debug!("Failed to set TCP_NODELAY for the Template Provider: {nodelay_error}");
    }
    let mut transport = match provider.authority_public_key {
        Some(key) => Transport::Noise(Box::new(
            NoiseTransport::connect(&mut stream, key, route.reply_timeout()).await?,
        )),
        None => Transport::Plain {
            decoder: Decoder::new(),
            inbox: Vec::with_capacity(READ_BUFFER_SIZE),
        },
    };
    let setup = transport.wire(setup_connection_frame(provider)?)?;
    let setup_sent = Instant::now();
    stream
        .write_all(&setup)
        .await
        .map_err(|error| format!("write: {error}"))?;
    let mut early_messages = timeout(
        route.reply_timeout(),
        read_setup_reply(&mut stream, &mut transport),
    )
    .await
    .map_err(|_| "no SetupConnection reply".to_string())??;
    let wait = extensions_wait(setup_sent.elapsed(), route.reply_timeout());
    let answer = if backward_compatible && silent_providers.contains(&provider.address) {
        ExtensionAnswer::NotAsked
    } else {
        negotiate_large_templates(&mut stream, &mut transport, &mut early_messages, wait).await?
    };
    if !backward_compatible && answer != ExtensionAnswer::Granted {
        return Err(match answer {
            ExtensionAnswer::Unanswered => format!(
                "the Template Provider did not answer the request for the large templates extension (0x4C54) within {} ms; Bitcoin Cash templates need it (sv2_backward_compatible = true serves without it while the provider catches up)",
                wait.as_millis()
            ),
            _ => "the Template Provider did not grant the large templates extension (0x4C54); Bitcoin Cash templates need it (sv2_backward_compatible = true serves without it while the provider catches up)".to_string(),
        });
    }
    match answer {
        ExtensionAnswer::Granted => info!(
            "Template Provider at {} granted the large templates extension (0x4C54); it pushes each template's transactions",
            provider.address
        ),
        ExtensionAnswer::Refused => warn!(
            "Template Provider at {} did not grant the large templates extension (0x4C54); serving backward-compatibly, asking for each template's transactions: templates with more than 65,535 transactions, replies larger than 16,777,215 bytes and coinbase fields of more than 65,535 bytes fail on this connection",
            provider.address
        ),
        ExtensionAnswer::Unanswered => {
            warn!(
                "Template Provider at {} did not answer RequestExtensions within {} ms; serving backward-compatibly, asking for each template's transactions, and not asking it for extensions again: templates with more than 65,535 transactions, replies larger than 16,777,215 bytes and coinbase fields of more than 65,535 bytes fail on this connection",
                provider.address,
                wait.as_millis()
            );
            silent_providers.insert(provider.address.clone());
        }
        ExtensionAnswer::NotAsked => warn!(
            "Template Provider at {} did not answer RequestExtensions on an earlier connection; serving backward-compatibly, asking for each template's transactions: templates with more than 65,535 transactions, replies larger than 16,777,215 bytes and coinbase fields of more than 65,535 bytes fail on this connection",
            provider.address
        ),
    }
    let constraints = transport.wire(coinbase_output_constraints_frame()?)?;
    stream
        .write_all(&constraints)
        .await
        .map_err(|error| format!("write: {error}"))?;
    info!(
        "Template Provider at {} set up; reserved {COINBASE_OUTPUT_RESERVE} coinbase output bytes and {COINBASE_OUTPUT_SIGCHECKS} BCH SigChecks",
        provider.address
    );
    let session = match answer {
        ExtensionAnswer::Granted => ProviderSession::with_large_templates(),
        ExtensionAnswer::Unanswered => ProviderSession::with_unanswered_extensions(),
        ExtensionAnswer::Refused | ExtensionAnswer::NotAsked => ProviderSession::default(),
    };
    Ok((transport, stream, session, early_messages))
}

/// Open the byte stream to `provider`: a TCP connection to its address, or,
/// when a proxy is configured, a SOCKS5 `CONNECT` through the proxy, which
/// is given the provider's name unresolved (`super::socks5`). Nothing is
/// dialed directly when a proxy is configured, whatever the proxy answers.
async fn dial(provider: &TemplateProvider) -> Result<TcpStream, String> {
    match &provider.proxy {
        Some(proxy) => socks5::connect(proxy, &provider.address).await,
        None => TcpStream::connect(&provider.address)
            .await
            .map_err(|error| format!("connect: {error}")),
    }
}

/// Read until the provider answers `SetupConnection`, and return the
/// messages that came after the answer. No extension is negotiated yet, so
/// a frame of one is left out.
async fn read_setup_reply(
    stream: &mut TcpStream,
    transport: &mut Transport,
) -> Result<Vec<Sv2Message>, String> {
    let mut buffer = vec![0u8; 4096];
    let mut messages = Vec::new();
    while messages.is_empty() {
        let count = stream
            .read(&mut buffer)
            .await
            .map_err(|error| format!("read: {error}"))?;
        if count == 0 {
            return Err("closed before answering SetupConnection".to_string());
        }
        messages = transport
            .decode(&buffer[..count])?
            .into_iter()
            .filter(|message| {
                let base = message.extension_type == 0;
                if !base {
                    debug!(
                        "Ignoring a Template Provider message of extension {:#06x}",
                        message.extension_type
                    );
                }
                base
            })
            .collect();
    }
    let Sv2Message {
        message_type,
        mut payload,
        ..
    } = messages.remove(0);
    match message_type {
        MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS => Ok(messages),
        MESSAGE_TYPE_SETUP_CONNECTION_ERROR => {
            let refusal = SetupConnectionError::from_bytes(&mut payload)
                .map_err(|error| format!("{error:?}"))?;
            check_printable(
                "SetupConnection.Error.error_code",
                refusal.error_code.as_bytes(),
            )?;
            Err(format!(
                "SetupConnection refused: {}",
                refusal.error_code.as_utf8_or_hex()
            ))
        }
        other => Err(format!(
            "expected a SetupConnection reply, got message type {other:#04x}"
        )),
    }
}

/// What a provider answered when asked for the large templates extension
/// (`0x4C54`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExtensionAnswer {
    /// `RequestExtensions.Success` listing the extension.
    Granted,
    /// `RequestExtensions.Error`, or a Success without the extension.
    Refused,
    /// No answer in time: a provider may ignore `RequestExtensions`
    /// (bchn-sv2-bridge does).
    Unanswered,
    /// Not asked: the provider did not answer on an earlier connection.
    NotAsked,
}

/// How long to wait for the answer to `RequestExtensions`: twice the round
/// trip `SetupConnection` took, the strategy the extensions negotiation
/// specification suggests, at least [`MIN_EXTENSIONS_WAIT`] and at most
/// `longest`, the reply time of the provider's [`Route`]. The specification
/// lets a provider ignore the request, and the node sends nothing else
/// until the answer, so this wait is what a silent provider costs the
/// connection.
fn extensions_wait(setup_round_trip: Duration, longest: Duration) -> Duration {
    setup_round_trip
        .saturating_mul(2)
        .clamp(MIN_EXTENSIONS_WAIT, longest)
}

/// `RequestExtensions` asking for the large templates extension.
fn request_large_templates_frame() -> Result<Vec<u8>, String> {
    encode_extension_frame(
        EXTENSIONS_NEGOTIATION,
        REQUEST_EXTENSIONS,
        false,
        &extensions_payload(EXTENSIONS_REQUEST_ID, &[LARGE_TEMPLATES_EXTENSION]),
    )
}

/// Ask the provider for the large templates extension (`0x4C54`) and wait
/// up to `wait` for its answer.
///
/// Messages that arrive meanwhile, before or after the answer, are added to
/// `early_messages` in order. Without an answer in time the connection
/// stays standard, and an answer that comes later is ignored
/// ([`ProviderSession::with_unanswered_extensions`]).
async fn negotiate_large_templates(
    stream: &mut TcpStream,
    transport: &mut Transport,
    early_messages: &mut Vec<Sv2Message>,
    wait: Duration,
) -> Result<ExtensionAnswer, String> {
    let request = transport.wire(request_large_templates_frame()?)?;
    stream
        .write_all(&request)
        .await
        .map_err(|error| format!("write: {error}"))?;
    timeout(
        wait,
        read_extensions_reply(stream, transport, early_messages),
    )
    .await
    .unwrap_or(Ok(ExtensionAnswer::Unanswered))
}

/// Read until the provider answers `RequestExtensions`, adding every other
/// message to `early_messages`.
async fn read_extensions_reply(
    stream: &mut TcpStream,
    transport: &mut Transport,
    early_messages: &mut Vec<Sv2Message>,
) -> Result<ExtensionAnswer, String> {
    let mut buffer = vec![0u8; 4096];
    loop {
        let count = stream
            .read(&mut buffer)
            .await
            .map_err(|error| format!("read: {error}"))?;
        if count == 0 {
            return Err("closed before answering RequestExtensions".to_string());
        }
        let mut answer = None;
        for message in transport.decode(&buffer[..count])? {
            match extension_answer(&message)? {
                Some(answered) if answer.is_none() => answer = Some(answered),
                _ => early_messages.push(message),
            }
        }
        if let Some(answer) = answer {
            return Ok(answer);
        }
    }
}

/// The answer `message` gives to this client's `RequestExtensions`, or
/// `None` when it is another message.
fn extension_answer(message: &Sv2Message) -> Result<Option<ExtensionAnswer>, String> {
    if message.extension_type != EXTENSIONS_NEGOTIATION {
        return Ok(None);
    }
    match message.message_type {
        REQUEST_EXTENSIONS_SUCCESS => {
            let (request_id, granted) = requested_extensions(&message.payload)
                .ok_or("malformed RequestExtensions.Success")?;
            let listed =
                request_id == EXTENSIONS_REQUEST_ID && granted.contains(&LARGE_TEMPLATES_EXTENSION);
            Ok(Some(if listed {
                ExtensionAnswer::Granted
            } else {
                ExtensionAnswer::Refused
            }))
        }
        REQUEST_EXTENSIONS_ERROR => Ok(Some(ExtensionAnswer::Refused)),
        _ => Ok(None),
    }
}

/// The parent the provider's current templates build on.
#[derive(Clone, Copy, Debug)]
struct ParentBlock {
    hash: BlockHash,
    /// Height of a block on the parent.
    height: u64,
    /// Block size limit for a block on the parent (`template_size_limit`).
    size_limit: u64,
}

/// One set-up provider connection.
struct ProviderConnection<'a> {
    provider: &'a TemplateProvider,
    bitcoind: &'a BitcoindRpcClient,
    notify_tx: &'a NotifySender,
    transport: Transport,
    writer: OwnedWriteHalf,
    session: ProviderSession,
    /// The parent of the latest published template.
    parent: Option<ParentBlock>,
    /// The latest block size limit the node reported for a parent.
    reported_size_limit: Option<u64>,
    /// The last block this node sent the provider, and the height of a
    /// block on it: when the provider names it as the parent, the height is
    /// known without asking the node, which may not have the block yet.
    found_block: Option<(BlockHash, u64)>,
    /// Given to every template published from this connection.
    solutions_tx: mpsc::Sender<Solution>,
    /// Whether a template from this connection reached the notifier.
    published: bool,
}

impl ProviderConnection<'_> {
    /// Exchange templates and solutions until the connection ends,
    /// starting with `early_messages`.
    async fn run(
        &mut self,
        reader: &mut OwnedReadHalf,
        solutions_rx: &mut mpsc::Receiver<Solution>,
        early_messages: Vec<Sv2Message>,
    ) -> ConnectionEnd {
        let mut end = self.handle_messages(early_messages).await.err();
        let mut buffer = vec![0u8; READ_BUFFER_SIZE];
        while end.is_none() {
            tokio::select! {
                read = reader.read(&mut buffer) => {
                    end = match read {
                        Ok(0) => Some(ConnectionEnd::Failed("closed by the provider".to_string())),
                        Err(read_error) => Some(ConnectionEnd::Failed(format!("read: {read_error}"))),
                        Ok(count) => match self.transport.decode(&buffer[..count]) {
                            Ok(messages) => self.handle_messages(messages).await.err(),
                            Err(reason) => Some(ConnectionEnd::Failed(reason)),
                        },
                    };
                }
                Some(solution) = solutions_rx.recv() => {
                    end = self.send_solution(solution).await.err();
                }
            }
        }
        end.unwrap_or_else(|| ConnectionEnd::Failed("ended".to_string()))
    }

    /// Answer the provider and publish the templates `messages` make ready.
    async fn handle_messages(&mut self, messages: Vec<Sv2Message>) -> Result<(), ConnectionEnd> {
        for message in messages {
            let actions = self
                .session
                .dispatch(message)
                .map_err(|reason| ConnectionEnd::Failed(format!("malformed message: {reason}")))?;
            for action in actions {
                match action {
                    SessionAction::Send(frame) => self.write_frame(frame).await?,
                    SessionAction::Ready(ready) => self.publish(*ready).await?,
                    SessionAction::Reconnect { host, port } => {
                        return Err(match self.provider.redirected(&host, port) {
                            Ok(next) => ConnectionEnd::Redirected(next),
                            Err(refused) => ConnectionEnd::Failed(refused.message),
                        });
                    }
                }
            }
        }
        Ok(())
    }

    async fn write_frame(&mut self, frame: Vec<u8>) -> Result<(), ConnectionEnd> {
        let wire = self.transport.wire(frame).map_err(ConnectionEnd::Failed)?;
        self.writer
            .write_all(&wire)
            .await
            .map_err(|error| ConnectionEnd::Failed(format!("write: {error}")))
    }

    /// Make `hash`, with a block on it at `height`, the parent of the
    /// templates that follow, keeping `reported`, the size limit the node
    /// reported for a block on it, when there is one. `next_interval` is the
    /// interval of a block on it, as the node reports it.
    fn enter_parent(
        &mut self,
        hash: BlockHash,
        height: u64,
        reported: Option<u64>,
        next_interval: Option<i64>,
    ) -> ParentBlock {
        if reported.is_some() {
            self.reported_size_limit = reported;
        }
        let size_limit = template_size_limit(
            self.reported_size_limit,
            self.provider.network,
            height,
            next_interval,
        );
        if self.reported_size_limit.is_none() {
            warn!(
                "The node reported no block size limit for parent {hash}; checking its templates against the network's {size_limit}-byte floor"
            );
        } else {
            debug!("Template Provider parent {hash}: block size limit {size_limit} bytes");
        }
        let parent = ParentBlock {
            hash,
            height,
            size_limit,
        };
        self.parent = Some(parent);
        parent
    }

    /// Map `ready` and send it to the notifier. A template that fails the
    /// checks is logged and skipped; the provider's next one may pass.
    async fn publish(&mut self, ready: ReadyTemplate) -> Result<(), ConnectionEnd> {
        let prev_hash = ready.tip.prev_hash;
        let parent = match (self.parent, self.found_block) {
            (Some(known), _) if known.hash == prev_hash => known,
            // The successor of a block this node found: the node may not
            // have that block yet, so it is not asked, and the last limit it
            // reported stands. ABLA moves the limit by a small fraction a
            // block.
            (_, Some((found, height))) if found == prev_hash => {
                self.enter_parent(prev_hash, height, None, None)
            }
            _ => match lookup_parent(self.bitcoind, prev_hash).await {
                Ok(summary) => self.enter_parent(
                    prev_hash,
                    summary.height + 1,
                    summary.next_block_size_limit,
                    summary.next_target_time,
                ),
                Err(reason) => {
                    error!("Template Provider template on parent {prev_hash} skipped: {reason}");
                    return Ok(());
                }
            },
        };
        let height = parent.height;
        let template_id = ready.announced.template_id;
        let now = SystemTimeProvider.seconds_since_epoch() as u32;
        match provided_block_template(
            ready,
            height,
            parent.size_limit,
            now,
            self.solutions_tx.clone(),
        ) {
            Ok(template) => {
                info!(
                    "Template Provider template {template_id} at height {height} with {} transactions",
                    template.transactions.len()
                );
                self.notify_tx
                    .send(NotifyCmd::SendToAll {
                        template: Arc::new(template),
                    })
                    .await
                    .map_err(|_| ConnectionEnd::NotifierClosed)?;
                self.published = true;
            }
            Err(invalid) => error!("{invalid}"),
        }
        Ok(())
    }

    /// Send `solution` to the provider, or to the node over RPC when it
    /// cannot go to the provider. A write that fails ends the connection.
    ///
    /// After the solution the coinbase output constraints are declared
    /// again. The specification lets a client send them at any time, and a
    /// provider that answers them with a fresh template (bchn-sv2-bridge
    /// does) announces the block's successor at once instead of at its next
    /// tip poll, so miners leave the old parent before they find a
    /// same-height sibling. Template Distribution has no message that asks
    /// for a template.
    async fn send_solution(&mut self, solution: Solution) -> Result<(), ConnectionEnd> {
        let block_hash = solution.block.block_hash();
        let Some(frames) = submit_solution_frames(&solution, self.session.push.is_some()) else {
            warn!("Block {block_hash} does not fit SubmitSolution; submitting it over RPC");
            submit_block(&solution.block, self.bitcoind).await;
            return Ok(());
        };
        let mut written = Ok(());
        for frame in frames {
            written = self.write_frame(frame).await;
            if written.is_err() {
                break;
            }
        }
        match written {
            Ok(()) => {
                info!(
                    "Sent block {block_hash} to the Template Provider for template {}",
                    solution.template_id
                );
                self.found_block = Some((block_hash, solution.height + 1));
                let constraints =
                    coinbase_output_constraints_frame().map_err(ConnectionEnd::Failed)?;
                self.write_frame(constraints).await
            }
            Err(failed) => {
                warn!(
                    "Block {block_hash} could not reach the Template Provider; submitting it over RPC"
                );
                submit_block(&solution.block, self.bitcoind).await;
                Err(failed)
            }
        }
    }
}

/// Height of `prev_hash` on the node and the size limit for a block on it,
/// retried while the node catches up.
async fn lookup_parent(
    bitcoind: &BitcoindRpcClient,
    prev_hash: BlockHash,
) -> Result<BlockHeaderSummary, String> {
    let hash = prev_hash.to_string();
    let mut result = bitcoind.get_block_header_summary(&hash).await;
    let mut attempt = 1;
    while result.is_err() && attempt < HEIGHT_ATTEMPTS {
        sleep(HEIGHT_RETRY_DELAY).await;
        result = bitcoind.get_block_header_summary(&hash).await;
        attempt += 1;
    }
    result.map_err(|error| format!("the node does not know the parent: {error}"))
}

#[cfg(test)]
mod tests;
