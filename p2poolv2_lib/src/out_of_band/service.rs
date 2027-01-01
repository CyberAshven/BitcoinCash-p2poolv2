// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The out-of-band service: a task between the template relay and the notifier.
//!
//! Every template passes through at once, so miners never wait on a check: a
//! template that comes while the node checks a proposal is passed on plain
//! at once and filled once the check ends. When payloads are held, the
//! service then sends the same template with them in, once a proposal of the
//! whole block has passed. It checks again only when the tip or the payloads
//! change, or when the node's public transactions leave less for a payload
//! whose SigChecks only the check could tell; on a Template Provider's
//! template, which does not say what they leave, every time for such a one. A
//! template that needs no new check goes out with the payloads in it, not
//! plain first.
//!
//! A payload is taken from [`OutOfBandCmd::Submit`]: it must be a payload,
//! spend no coin a held one spends, pass the checks that need no script,
//! pass a proposal of a coinbase plus itself on the latest template's
//! parent, and pay at least the bar for its size and measured check time.
//!
//! The public mempool wins. A held payload is dropped as soon as a coin it
//! spends is spent elsewhere: from the node's transaction feed
//! ([`OutOfBandCmd::PublicSpend`]), from a template that holds the public
//! spend, or from a coin lookup on every template. A block found on a job
//! handed out earlier would still carry the payload, so when a payload that
//! may be in live work is dropped, the template goes out as
//! [`NotifyCmd::Drop`]: clean jobs, and the jobs holding it forgotten. Only
//! the jobs of a payload that is all public itself stay: they are good.
//! When the coin is P2PKH, the service also sends the node the
//! double-spend proof of the payload and the public spend, so that the
//! payment's receiver is warned; the node never makes one for a
//! transaction it refuses. A payload refused because the payment came
//! first gets the same proof.
//!
//! A payload whose check takes longer than [`PROPOSAL_TIMEOUT`] is refused.
//! When the node gives no answer at all, the service asks it for no other
//! check for three times as long as it waited, and passes templates and
//! commands on meanwhile.
//!
//! A payload may also come in an envelope ([`Route::Envelope`]): a commit
//! in the newest block names it, its size and an expiry height, and burns
//! at least the node's price for that size ([`envelope`]). Its bytes must
//! match the commit and arrive before the next block, when the commits of
//! that block replace those of the one before. It leaves every store once
//! the next block's height is past its expiry; a later commit for it may
//! put the expiry off, never bring it forward. A commit that gives its id
//! another size is no commit for it, and changes nothing.
//!
//! A payload announced by a note ([`Route::Note`]) comes with the note's
//! claim: its size must be exact and its fee no more than the payload pays,
//! and the payload leaves every store once its expiry is past.
//!
//! What becomes of each payload goes out as a [`Settled`] event, and what
//! the next block asks of one as a [`Tip`], to the task that trades notes
//! with the pool ([`crate::out_of_band::notes`]).
//!
//! A payload leaves the store when a block on the active chain mines it. A
//! package is mined once a block holds the last of it: with only a parent of
//! it in a block, or in the public mempool, it has lost a race, since it can
//! no longer be mined as it is.
//!
//! The service reads every block since the last one it saw, not only the
//! tip, and keeps what each block mined until BCHN would finalize the block:
//! [`BCHN_FINALIZATION_TICKS`] deep (10 ten-minute or 100 one-minute
//! blocks) and seen at least [`FINALIZATION_DELAY`] ago. When a reorg takes
//! one of those blocks off the active chain, its payloads are held again at
//! once, and then dropped as usual if the new chain spends their coins. One
//! whose coin went back into the mempool with its transaction goes into no
//! template until a block holds that transaction again.

use crate::config::BitcoinCashNetwork;
use crate::out_of_band::bar::{BarSettings, PoolBar, Route};
use crate::out_of_band::envelope::{self, Commit, EnvelopeSettings};
use crate::out_of_band::held::{HeldPayload, HeldSet, HoldError};
use crate::out_of_band::kept::{
    CheckTimes, DEFAULT_MAX_CHECK_TIMES, DEFAULT_MAX_RECENT_SPEND_BYTES, RecentSpends, Spent,
    Unchecked, UncheckedSet, Waiting, WaitingSet,
};
use crate::out_of_band::node::{
    ChainBlock, OutOfBandNode, PROPOSAL_TIMEOUT, Verdict, WHOLE_BLOCK_TIMEOUT,
};
use crate::out_of_band::note::Claim;
use crate::out_of_band::payload::{Payload, PayloadError};
use crate::out_of_band::proof::{DoubleSpendProof, ProofError, verify_p2pkh_spend};
use crate::out_of_band::proposal::proposal_block;
use crate::out_of_band::rules::{self, Coin, Refusal};
use crate::out_of_band::template::{Filled, Room, largest_payload, with_payloads};
use crate::shares::bch_asert::{BCHN_FINALIZATION_TICKS, TickSchedule};
use crate::store::mined_payload::MinedPayload;
use crate::stratum::work::block_template::BlockTemplate;
use crate::stratum::work::notify::{NotifyCmd, NotifyReceiver, NotifySender};
use crate::stratum::work::tracker::CoinbaseSize;
use bitcoin::{Block, BlockHash, OutPoint, Transaction, Txid};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fmt;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;
use tracing::{debug, info, warn};

/// Commands the service's handle can queue.
const COMMAND_CAPACITY: usize = 1_024;

/// Coins the service remembers sending a double-spend proof for, so that
/// each gets one. A node keeps one proof per coin and ignores the rest.
const MAX_PROVEN_COINS: usize = 1_000;

/// Outputs, and then inputs, of each transaction of a payload looked up to
/// tell whether it is itself in the chain or the public mempool, when its
/// coins are spent.
const MAX_OWN_COINS_LOOKED_UP: usize = 8;

/// How many tips one after another the service leaves unread when the node
/// cannot give a block, before it goes on from the newest one it can read.
/// The next tip it can read leads back to them, and to what they mined.
const MAX_UNREAD_TIPS: u32 = 3;

/// How many times one template is filled again after a payload in it is
/// found to fail, before the plain template is left to stand.
const MAX_REFILLS: usize = 3;

/// How many times as long as the service waited for a check without an answer
/// it asks the node for no other. Each holds up this service, and the node's
/// main lock too if the node is still at it.
const REST_FACTOR: u64 = 3;

/// The service's settings.
#[derive(Debug, Clone)]
pub struct OutOfBandSettings {
    /// The bar's settings.
    pub bar: BarSettings,
    /// One block's room for payloads.
    pub room: Room,
    /// The most inputs a payload may have.
    pub max_inputs: usize,
    /// Bytes of payloads held at most, and of those remembered for a spent
    /// coin.
    pub max_held_bytes: u64,
    /// Bytes of payloads that passed but wait for room, at most.
    pub max_waiting_bytes: u64,
    /// Bytes of payloads without a verdict, at most.
    pub max_unchecked_bytes: u64,
    /// The chain, for the block interval the bar is worked out over.
    pub network: BitcoinCashNetwork,
    /// What envelopes must burn, and how many bytes one block's commits
    /// may claim.
    pub envelope: EnvelopeSettings,
    /// The pool's coinbase, as the notifier builds it.
    pub coinbase_size: CoinbaseSize,
}

/// A payload the service holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Accepted {
    /// The payload's id: its txid, or the package hash.
    pub id: Txid,
    /// Its transactions' txids, parent first.
    pub txids: Vec<Txid>,
    /// Its size in bytes.
    pub size: u64,
    /// Its fee in satoshis.
    pub fee: u64,
    /// The bar it cleared, in satoshis.
    pub bar: u64,
    /// The least fee the whole pool takes it for ([`PoolBar`]), in satoshis:
    /// more than the bar on a node that asks less than most.
    pub pool_bar: u64,
    /// How long its proposal took, in milliseconds.
    pub check_ms: u64,
    /// Whether it is held, or waits for room.
    pub placed: Placed,
}

/// What a payload pays, and what the pool asks of it in the next block for
/// each way in: the answer to a check that holds nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Quote {
    /// The payload's id: its txid, or the package hash.
    pub id: Txid,
    /// Its transactions' txids, parent first.
    pub txids: Vec<Txid>,
    /// Its size in bytes.
    pub size: u64,
    /// Its fee in satoshis.
    pub fee: u64,
    /// How long its proposal took, in milliseconds.
    pub check_ms: u64,
    /// The least fee the whole pool takes it for ([`PoolBar`]), handed in
    /// here or announced by a note, in satoshis.
    pub bar: u64,
    /// The same for a payload that comes in an envelope.
    pub envelope_bar: u64,
    /// The least the envelope's commit burns for its size, in satoshis, for
    /// the whole pool to take it.
    pub envelope_burn: u64,
}

/// Where a payload that passed every check went.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Placed {
    /// Held: it goes into templates.
    Held,
    /// Waiting: the store is full of payloads paying as much per byte or
    /// more. It is held once there is room.
    Waiting,
    /// Not here: it goes to another miner, who announces it to the pool.
    WithRelayer,
}

/// Why the service did not take a payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "refused", content = "reason", rename_all = "snake_case")]
pub enum Refused {
    /// The bytes are not a payload.
    NotAPayload(String),
    /// It, or a coin it spends, is held already.
    Held(String),
    /// Refused before its proposal ([`rules::Refusal`]).
    Rules(String),
    /// A coin it spends is spent first: a lost race.
    LostRace(String),
    /// The node found it invalid, or its outputs are worth more than its
    /// inputs.
    Invalid(String),
    /// It came with a note whose claim is not true of it: another size, or
    /// a fee higher than it pays.
    FalseClaim(String),
    /// It needs no miner any more: it is in the chain or the public mempool
    /// itself.
    AlreadyPublic {
        reason: String,
        /// The height of the block it is in, if it is known to be in one.
        #[serde(skip_serializing_if = "Option::is_none")]
        mined_at: Option<u32>,
    },
    /// Its fee is under the bar.
    UnderBar { fee: u64, bar: u64 },
    /// It came in an envelope, but no open commit names it, or the commit
    /// claims another size.
    Envelope(String),
    /// No verdict yet: no template, or the node did not answer. A payload
    /// that is `kept` is checked again with the next template; one that is
    /// not has to be sent again.
    NoVerdict { reason: String, kept: bool },
    /// It was to be announced by another miner, and cannot be.
    NotRelayed(String),
    /// A visitor of this node's page handed it in, and nothing stands behind
    /// it: no envelope in the newest block, no share key with work, and not this
    /// node's price.
    Unpaid(String),
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAPayload(reason) => write!(f, "not a payload: {reason}"),
            Self::Held(reason) => write!(f, "held already: {reason}"),
            Self::Rules(reason) => write!(f, "refused: {reason}"),
            Self::LostRace(reason) => write!(f, "lost race: {reason}"),
            Self::Invalid(reason) => write!(f, "invalid: {reason}"),
            Self::FalseClaim(reason) => write!(f, "false claim: {reason}"),
            Self::AlreadyPublic { reason, .. } => write!(f, "needs no miner: {reason}"),
            Self::UnderBar { fee, bar } => {
                write!(f, "fee {fee} sat is under the bar of {bar} sat")
            }
            Self::NoVerdict { reason, kept: true } => write!(
                f,
                "no verdict yet: {reason}; kept and checked again with the next template"
            ),
            Self::NoVerdict {
                reason,
                kept: false,
            } => write!(f, "no verdict yet: {reason}; not kept, send it again"),
            Self::Envelope(reason) => write!(f, "envelope: {reason}"),
            Self::NotRelayed(reason) => write!(f, "no other miner announces it: {reason}"),
            Self::Unpaid(reason) => write!(f, "nothing stands behind it: {reason}"),
        }
    }
}

impl std::error::Error for Refused {}

impl From<PayloadError> for Refused {
    fn from(error: PayloadError) -> Self {
        Self::NotAPayload(error.to_string())
    }
}

impl Refused {
    /// No verdict, before it is known whether the payload is kept.
    pub(crate) fn no_verdict(reason: impl fmt::Display) -> Self {
        Self::NoVerdict {
            reason: reason.to_string(),
            kept: false,
        }
    }

    /// No verdict: the service is gone.
    pub(crate) fn stopped() -> Self {
        Self::no_verdict("the out-of-band service has stopped")
    }

    /// This refusal as a visitor of this node's page reads it. It does not
    /// name what else is here: that may be on its way in private.
    pub fn for_visitors(self) -> Self {
        match self {
            Self::Held(_) => {
                Self::Held("another transaction here spends the same coin".to_string())
            }
            refused => refused,
        }
    }

    /// Whether it says something of the payload itself, not of how it came or
    /// of this node.
    pub(crate) fn is_of_payload(&self) -> bool {
        match self {
            Self::Held(_)
            | Self::Rules(_)
            | Self::LostRace(_)
            | Self::Invalid(_)
            | Self::AlreadyPublic { .. }
            | Self::UnderBar { .. } => true,
            Self::NotAPayload(_)
            | Self::FalseClaim(_)
            | Self::Envelope(_)
            | Self::NoVerdict { .. }
            | Self::NotRelayed(_)
            | Self::Unpaid(_) => false,
        }
    }

    /// No commit in the newest block names the payload `id`.
    pub(crate) fn no_commit(id: Txid) -> Self {
        Self::Envelope(format!(
            "no commit in the newest block names {id}; the bytes come after the commit confirms and before the next block"
        ))
    }
}

/// What became of a payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fate {
    /// It passed every check and is held, or waits for room.
    Accepted(Accepted),
    /// It was refused, or has no verdict yet.
    Refused(Refused),
    /// It was accepted, and then a coin it spends was spent first.
    LostRace,
    /// A block on the active chain mined it.
    Mined { height: u32 },
    /// It is no longer kept, for no fault of its own: it expired, was
    /// pushed out of a full store, or an envelope with priority took its
    /// coin.
    Gone,
}

/// The news that a payload met its [`Fate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settled {
    /// The payload's id.
    pub id: Txid,
    /// What became of it.
    pub fate: Fate,
}

/// What the next block asks of a payload, from the newest template.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tip {
    /// The height of the next block.
    pub next_height: u32,
    /// What it is worth, in satoshis: the template's coinbase value.
    pub reward: u64,
    /// How long it takes on average.
    pub interval: Duration,
    /// The largest payload it has room for, in bytes.
    pub largest_payload: u64,
    /// The envelope commits of the block before it, open for their
    /// payloads' bytes until it is found.
    pub commits: Vec<Commit>,
}

/// Where the service tells of its payloads and its tip.
#[derive(Debug, Clone)]
pub struct News {
    /// What becomes of each payload, in the order it happens. Unbounded,
    /// since a payload whose end is missed would be offered to peers for
    /// good; each event is small and there are at most a few per payload.
    pub settled: mpsc::UnboundedSender<Settled>,
    /// The newest tip; `None` until the first template and while there is
    /// none.
    pub tip: watch::Sender<Option<Tip>>,
    /// Every payload a block mined, to be kept in the store.
    pub mined: mpsc::UnboundedSender<MinedPayload>,
}

/// What the service holds, for the API and the dashboard.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct OutOfBandStatus {
    /// Payloads held.
    pub held: usize,
    /// Their bytes.
    pub held_bytes: u64,
    /// Their fees in all, in satoshis.
    pub held_fees: u64,
    /// The largest fee among them.
    pub largest_fee: u64,
    /// Payloads in the work of the miners. The newest may still wait for the
    /// next job (`stratum/work/notify/refresh.rs`).
    pub in_work: usize,
    /// Payloads that passed and wait for room. Those remembered for a spent
    /// coin, in case a reorg brings it back, are not counted.
    pub waiting: usize,
    /// Their bytes.
    pub waiting_bytes: u64,
    /// The largest fee among them.
    pub largest_waiting_fee: u64,
    /// Payloads the node gave no verdict on yet.
    pub unchecked: usize,
    /// Their bytes.
    pub unchecked_bytes: u64,
}

/// A command for the service.
#[derive(Debug)]
pub enum OutOfBandCmd {
    /// Check and hold a payload, with its note's claim if it came with one.
    /// The answer also goes out as [`Settled`].
    Submit {
        payload: Payload,
        route: Route,
        claim: Option<Claim>,
        /// Whether this node is to announce it for someone who handed it in:
        /// then it pays what the whole pool asks ([`PoolBar`]). One that only
        /// this node would take is refused, since holding it would keep out a
        /// better paid version that others take too.
        is_for_pool: bool,
        reply: Option<oneshot::Sender<Result<Accepted, Refused>>>,
    },
    /// Check a payload and say what it pays and what it needs to pay,
    /// without holding it.
    Quote {
        payload: Payload,
        reply: oneshot::Sender<Result<Quote, Refused>>,
    },
    /// A transaction the node has just taken, spending coins.
    PublicSpend(Transaction),
    /// Report what is held.
    Status {
        reply: oneshot::Sender<OutOfBandStatus>,
    },
}

/// A handle to the service.
#[derive(Debug, Clone)]
pub struct OutOfBandHandle {
    commands: mpsc::Sender<OutOfBandCmd>,
}

impl OutOfBandHandle {
    /// A handle and the receiver [`run_out_of_band`] reads.
    pub fn new() -> (Self, mpsc::Receiver<OutOfBandCmd>) {
        let (commands, receiver) = mpsc::channel(COMMAND_CAPACITY);
        (Self { commands }, receiver)
    }

    /// Check and hold `raw`, one serialized transaction each, parent first.
    pub async fn submit(&self, raw: Vec<Vec<u8>>, route: Route) -> Result<Accepted, Refused> {
        let payload = Payload::from_raw(&raw)?;
        let (reply, answer) = oneshot::channel();
        self.commands
            .send(OutOfBandCmd::Submit {
                payload,
                route,
                claim: None,
                is_for_pool: false,
                reply: Some(reply),
            })
            .await
            .map_err(|_| Refused::stopped())?;
        answer.await.map_err(|_| Refused::stopped())?
    }

    /// Have `payload` checked and held, with its note's `claim` if it came
    /// with one. If `is_for_pool`, it pays what the whole pool asks. The
    /// answer comes as [`Settled`]. Returns false once the service has
    /// stopped.
    pub async fn submit_for_news(
        &self,
        payload: Payload,
        route: Route,
        claim: Option<Claim>,
        is_for_pool: bool,
    ) -> bool {
        self.commands
            .send(OutOfBandCmd::Submit {
                payload,
                route,
                claim,
                is_for_pool,
                reply: None,
            })
            .await
            .is_ok()
    }

    /// Check `payload` and say what it pays and what it needs to pay,
    /// without holding it.
    pub async fn quote(&self, payload: Payload) -> Result<Quote, Refused> {
        let (reply, answer) = oneshot::channel();
        self.commands
            .send(OutOfBandCmd::Quote { payload, reply })
            .await
            .map_err(|_| Refused::stopped())?;
        answer.await.map_err(|_| Refused::stopped())?
    }

    /// Tell the service the node has taken `transaction`. Drops the news
    /// when the service is busy: the next template's coin lookup finds the
    /// spends too.
    pub fn public_spend(&self, transaction: Transaction) {
        if let Err(error) = self
            .commands
            .try_send(OutOfBandCmd::PublicSpend(transaction))
        {
            debug!("OutOfBand busy, a public spend waits for the next template: {error}");
        }
    }

    /// What the service holds; `None` once it has stopped.
    pub async fn status(&self) -> Option<OutOfBandStatus> {
        let (reply, answer) = oneshot::channel();
        self.commands
            .send(OutOfBandCmd::Status { reply })
            .await
            .ok()?;
        answer.await.ok()
    }
}

/// How long BCHN has known a block's header before it may finalize the
/// block (`-finalizationdelay`). With one-minute blocks this, not the
/// depth, is what finalizes: two hours is about 120 blocks.
pub const FINALIZATION_DELAY: Duration = Duration::from_secs(7_200);

/// The most blocks read back from a new tip to the last block read: two
/// hours of the shortest interval CHIP-2025-03 allows, six seconds.
const MAX_BLOCKS_READ: usize = 1_200;

/// A block of the active chain the service has read.
#[derive(Debug, Clone)]
struct ChainEntry {
    hash: BlockHash,
    height: u32,
    /// Its ticks: the node's where it gives them, otherwise counted from
    /// its parent's.
    ticks: i64,
    /// The ticks of the block after it.
    next_interval: i64,
    /// When the service first read it; BCHN saw its header no later.
    seen: Instant,
}

impl ChainEntry {
    /// Whether BCHN has finalized this block, with its tip at `tip_ticks`:
    /// deep enough and known long enough. A reorg can no longer undo it.
    fn is_final(&self, tip_ticks: i64, now: Instant) -> bool {
        tip_ticks - self.ticks >= BCHN_FINALIZATION_TICKS
            && now.duration_since(self.seen) >= FINALIZATION_DELAY
    }
}

/// A payload a block on the active chain mined, kept while a reorg could
/// still undo it.
#[derive(Debug, Clone)]
struct Mined {
    block: ChainEntry,
    payload: HeldPayload,
}

/// Whether a transaction is public, as far as the node's coins tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    /// In the chain, at this height, or in the public mempool.
    Public(Option<u32>),
    /// In neither.
    Nowhere,
    /// They do not tell.
    Unknown,
}

/// A payload that lost a coin to a public spend, of which others are still to
/// hear.
struct Beaten {
    payload: Payload,
    /// Whether that ended its stay here, so that its fate is to be told too.
    is_dropped: bool,
}

/// A whole block with payloads the node found valid.
struct Checked {
    /// The block's parent.
    parent: String,
    /// Its payloads, in priority order.
    included: Vec<Txid>,
    /// The SigChecks its other transactions left for them: they run no more.
    /// The least that may have been left on a Template Provider's template.
    sig_checks_left: u64,
}

impl Checked {
    /// Whether that check stands for `filled`, made from `plain`, too: the
    /// same payloads on the same parent, and as many SigChecks left for them
    /// where their own count does not show that they fit. What is left on a
    /// Template Provider's template is not known, so there it never stands
    /// for one that was tried.
    fn covers(&self, plain: &BlockTemplate, filled: &Filled) -> bool {
        self.parent == plain.previousblockhash
            && self.included == filled.included
            && (filled.tried.is_none()
                || (plain.provided.is_none() && filled.sig_checks_left >= self.sig_checks_left))
    }
}

/// The service's state.
pub struct OutOfBand {
    node: Arc<dyn OutOfBandNode>,
    settings: OutOfBandSettings,
    held: HeldSet,
    /// The latest template as it came, without payloads.
    latest: Option<Arc<BlockTemplate>>,
    /// The payloads that may be in live jobs: every one sent in work since
    /// the jobs were last cleaned. A template on the same parent does not
    /// clean jobs, so the earlier jobs, and their payloads, stay live.
    in_work: HashSet<Txid>,
    /// The last whole block with payloads the node found valid.
    checked: Option<Checked>,
    /// The template whose filled form miners have, as it came, and the
    /// payloads in it.
    filled: Option<(Arc<BlockTemplate>, Vec<Txid>)>,
    output: NotifySender,
    /// The relay's templates, read while a proposal runs so that a template
    /// is passed on at once even then. Set by [`run_out_of_band`].
    input: Option<NotifyReceiver>,
    /// The newest template passed on plain while a proposal ran, to be
    /// filled once the proposal ends.
    waiting: Option<Arc<BlockTemplate>>,
    /// Whether the relay or the notifier has stopped.
    stopped: bool,
    /// The blocks of the active chain read so far, oldest first, back to
    /// the newest one BCHN has finalized.
    chain: VecDeque<ChainEntry>,
    /// What those blocks mined.
    mined: Vec<Mined>,
    /// How many of the newest tips could not be read, one after another.
    unread_tips: u32,
    /// Payloads that passed but are not held.
    waiting_payloads: WaitingSet,
    /// Payloads the node gave no verdict on.
    unchecked: UncheckedSet,
    /// Whether kept payloads get another look with the next template: a
    /// hold ended, or a look found no answer.
    looks_due: bool,
    /// Where double-spend proofs go; `None` sends none.
    proofs: Option<mpsc::Sender<DoubleSpendProof>>,
    /// The coins proofs were sent for, oldest first.
    proven: VecDeque<OutPoint>,
    /// The commits of the newest block read, by what each names: open for
    /// their payloads' bytes until the next block.
    commits: BTreeMap<(Txid, u32), Commit>,
    /// The block those are of; `None` while the node has not given it.
    commits_of: Option<BlockHash>,
    /// The commit each payload kept here came in, for its expiry.
    envelopes: HashMap<Txid, Commit>,
    /// The claim of each payload kept here that came with a note, for its
    /// fee while it has no verdict and for its expiry.
    claims: HashMap<Txid, Claim>,
    /// Where payloads' fates and the tip go; `None` tells nobody.
    news: Option<News>,
    /// The held payloads whose coins were all found in blocks since the tip
    /// last moved. The others wait: a reorg may have put the transaction of a
    /// coin back into the mempool, and that one may make way for a payload.
    confirmed: HashSet<Txid>,
    /// Which transaction of the latest template spends each coin, by its
    /// index; read once somebody asks.
    template_spends: Option<HashMap<OutPoint, usize>>,
    /// Recent public mempool transactions, so envelope bytes arriving
    /// between template refreshes still find their conflicting payment.
    recent_spends: RecentSpends,
    /// How long the node took over each transaction at its first look.
    check_times: CheckTimes,
    /// The payloads others are still to hear of, first beaten first.
    beaten: VecDeque<Beaten>,
    /// Until when the node is asked for no check ([`REST_FACTOR`]).
    rest_until: Instant,
}

impl OutOfBand {
    /// A service asking `node`, sending templates to `output`.
    pub fn new(
        node: Arc<dyn OutOfBandNode>,
        settings: OutOfBandSettings,
        output: NotifySender,
    ) -> Self {
        let held = HeldSet::new(settings.max_held_bytes);
        // One block can spend the coins of all that is held.
        let waiting_payloads = WaitingSet::new(settings.max_waiting_bytes, settings.max_held_bytes);
        let unchecked = UncheckedSet::new(settings.max_unchecked_bytes);
        Self {
            node,
            settings,
            held,
            latest: None,
            in_work: HashSet::new(),
            checked: None,
            filled: None,
            output,
            input: None,
            waiting: None,
            stopped: false,
            chain: VecDeque::new(),
            mined: Vec::new(),
            unread_tips: 0,
            waiting_payloads,
            unchecked,
            looks_due: false,
            confirmed: HashSet::new(),
            template_spends: None,
            proofs: None,
            proven: VecDeque::new(),
            commits: BTreeMap::new(),
            commits_of: None,
            envelopes: HashMap::new(),
            claims: HashMap::new(),
            news: None,
            recent_spends: RecentSpends::new(DEFAULT_MAX_RECENT_SPEND_BYTES),
            check_times: CheckTimes::new(DEFAULT_MAX_CHECK_TIMES),
            beaten: VecDeque::new(),
            rest_until: Instant::now(),
        }
    }

    /// Send double-spend proofs to `proofs`.
    pub fn send_proofs_to(&mut self, proofs: mpsc::Sender<DoubleSpendProof>) {
        self.proofs = Some(proofs);
    }

    /// Tell `news` what becomes of each payload, and of each new tip.
    pub fn send_news_to(&mut self, news: News) {
        self.news = Some(news);
    }

    /// Tell that the payload `id` met `fate`.
    fn settle(&self, id: Txid, fate: Fate) {
        if let Some(news) = &self.news {
            // The notes task may have stopped; the service goes on alone.
            let _ = news.settled.send(Settled { id, fate });
        }
    }

    /// Tell of the tip the latest template builds on.
    fn tell_tip(&self) {
        if let Some(news) = &self.news {
            news.tip
                .send_replace(self.latest.as_ref().map(|template| Tip {
                    next_height: template.height,
                    reward: template.coinbasevalue,
                    interval: block_interval(self.settings.network, template.mintime),
                    largest_payload: largest_payload(template, self.settings.coinbase_size.get()),
                    commits: self.commits.values().copied().collect(),
                }));
        }
    }

    /// Where `payload`, a coin of which is spent, is public as a whole, with
    /// the height of the block that completed it if all of it is known to be
    /// in the chain. Its last transactions stand on all the others, so one of
    /// them that is nowhere ends the search.
    async fn place_of_all(&mut self, payload: &Payload) -> Place {
        let mut places = Vec::new();
        for leaf in payload.leaves() {
            let transaction = &payload.transactions()[leaf];
            match self.place_of(transaction, payload.txids()[leaf]).await {
                Place::Nowhere => return Place::Nowhere,
                place => places.push(place),
            }
        }
        let is_told = places.iter().any(|place| *place != Place::Unknown);
        if !is_told && self.first_public(payload).await.is_none() {
            return Place::Unknown;
        }
        let heights: Option<Vec<u32>> = places
            .into_iter()
            .map(|place| match place {
                Place::Public(height) => height,
                Place::Nowhere | Place::Unknown => None,
            })
            .collect();
        Place::Public(heights.and_then(|heights| heights.into_iter().max()))
    }

    /// The first transaction of `payload` that is public itself.
    async fn first_public(&mut self, payload: &Payload) -> Option<Txid> {
        for (transaction, txid) in payload.transactions().iter().zip(payload.txids()) {
            if matches!(self.place_of(transaction, *txid).await, Place::Public(_)) {
                return Some(*txid);
            }
        }
        None
    }

    /// Where `transaction` is public. Its outputs among the node's coins tell
    /// the block; that the node has just taken it does not, since the block
    /// may have come before that news.
    async fn place_of(&mut self, transaction: &Transaction, txid: Txid) -> Place {
        let spendable = transaction
            .output
            .iter()
            .enumerate()
            .filter(|(_, output)| !output.script_pubkey.is_op_return())
            .take(MAX_OWN_COINS_LOOKED_UP);
        let mut are_told = false;
        for (vout, _) in spendable {
            match self.node.coin(OutPoint::new(txid, vout as u32)).await {
                Ok(Some(coin)) => {
                    // The next block is one above a coin with one confirmation.
                    let next_height = self.latest.as_ref().map(|template| template.height);
                    let mined_at = next_height
                        .filter(|_| coin.confirmations > 0)
                        .and_then(|height| height.checked_sub(coin.confirmations));
                    return Place::Public(mined_at);
                }
                Ok(None) => are_told = true,
                Err(_) => {
                    are_told = false;
                    break;
                }
            }
        }
        if self.is_public(transaction, &txid) {
            return Place::Public(None);
        }
        if are_told || self.spends_a_coin_left(transaction).await {
            return Place::Nowhere;
        }
        Place::Unknown
    }

    /// Whether the node still has a coin that `transaction` spends, so that
    /// neither a block nor the mempool can hold it.
    async fn spends_a_coin_left(&self, transaction: &Transaction) -> bool {
        for input in transaction.input.iter().take(MAX_OWN_COINS_LOOKED_UP) {
            if matches!(self.node.coin(input.previous_output).await, Ok(Some(_))) {
                return true;
            }
        }
        false
    }

    /// Whether the node's feed or the latest template has `transaction`.
    fn is_public(&mut self, transaction: &Transaction, txid: &Txid) -> bool {
        if self.recent_spends.contains(txid) {
            return true;
        }
        let Some(input) = transaction.input.first() else {
            return false;
        };
        let Some(&index) = self.template_spends().get(&input.previous_output) else {
            return false;
        };
        self.latest
            .as_ref()
            .and_then(|latest| latest.transactions.get(index))
            .is_some_and(|public| public.txid == txid.to_string())
    }

    /// Whether the node's feed or the latest template has every transaction
    /// of `payload`. The jobs that hold it are good then: nothing else can
    /// spend its coins. While only a part of it is public, a payment can
    /// still spend the coins of the rest.
    fn is_all_public(&mut self, payload: &Payload) -> bool {
        // Another spend in the feed settles it without reading the template.
        let is_beaten = payload.spends().any(|coin| {
            let spender = self.recent_spends.spender(&coin);
            spender.is_some_and(|txid| !payload.contains(&txid))
        });
        !is_beaten
            && payload
                .transactions()
                .iter()
                .zip(payload.txids())
                .all(|(transaction, txid)| self.is_public(transaction, txid))
    }

    /// Send the double-spend proofs of the payloads that lost a coin, and
    /// tell what became of those dropped for it. Both ask the node, so the
    /// jobs that held them are gone by now, and a newer template leaves the
    /// rest of them for later.
    async fn tell_beaten(&mut self) {
        while let Some(beaten) = self.beaten.pop_front() {
            self.send_proofs(&beaten.payload).await;
            if beaten.is_dropped {
                self.settle_beaten(&beaten.payload).await;
            }
            if self.is_behind() {
                return;
            }
        }
    }

    /// Tell what became of `payload`, dropped for a spent coin: it lost a
    /// race, unless it is itself what spent the coin.
    async fn settle_beaten(&mut self, payload: &Payload) {
        let id = payload.id();
        // Since then a reorg may have brought the coin back, or a block may
        // have mined it.
        let is_told = self.passed_already(&id).is_some() || self.refuse_mined(&id).is_err();
        if self.news.is_none() || is_told {
            return;
        }
        if !matches!(self.place_of_all(payload).await, Place::Public(_)) {
            self.settle(id, Fate::LostRace);
        } else if !self.waiting_payloads.contains(&id) {
            // Forgotten here, it would not be seen when it is mined.
            self.settle(id, Fate::Gone);
        }
    }

    /// Send a double-spend proof for every coin of `payload` that is spent in
    /// public too, as far as the node's feed or the latest template tells.
    async fn send_proofs(&mut self, payload: &Payload) {
        if self.proofs.is_none() {
            return;
        }
        for coin in payload.spends() {
            self.prove(payload, coin).await;
        }
    }

    /// Send the proof that `payload` and a spend of `coin` the node has taken
    /// spend the same coin, when one can be made: the coin is P2PKH and still
    /// in the chain's coins (a mined spend needs no warning), and neither
    /// signature sets `SIGHASH_UTXOS`. One proof per coin.
    async fn prove(&mut self, payload: &Payload, coin: OutPoint) {
        let Some(proofs) = self.proofs.clone() else {
            return;
        };
        if self.proven.contains(&coin) {
            return;
        }
        let public = self
            .recent_spends
            .spending(&coin)
            .cloned()
            .or_else(|| self.template_spender(coin));
        let Some(public) = &public else {
            return;
        };
        let Some(ours) = payload.transactions().iter().find(|transaction| {
            transaction
                .input
                .iter()
                .any(|input| input.previous_output == coin)
        }) else {
            return;
        };
        let found_coin = match self.node.confirmed_coin(coin).await {
            Ok(Some(found)) => found,
            Ok(None) => {
                debug!("No double-spend proof for {coin}: its spend is mined");
                return;
            }
            Err(error) => {
                warn!("No double-spend proof for {coin}: cannot look it up: {error}");
                return;
            }
        };
        if !found_coin.script_pubkey.is_p2pkh() {
            return;
        }
        if let Err(error) =
            verify_p2pkh_spend(ours, coin, found_coin.value, &found_coin.script_pubkey)
        {
            info!(
                "No double-spend proof for {coin}: payload {} did not verify: {error}",
                payload.id()
            );
            return;
        }
        if let Err(error) =
            verify_p2pkh_spend(public, coin, found_coin.value, &found_coin.script_pubkey)
        {
            info!(
                "No double-spend proof for {coin}: public spend {} did not verify: {error}",
                public.compute_txid()
            );
            return;
        }
        match DoubleSpendProof::build(coin, &found_coin.script_pubkey, ours, public) {
            Ok(proof) => {
                self.proven.push_back(coin);
                if self.proven.len() > MAX_PROVEN_COINS {
                    self.proven.pop_front();
                }
                info!(
                    "Sending double-spend proof {} for {coin}: payload {} and public {}",
                    proof.id(),
                    payload.id(),
                    public.compute_txid()
                );
                if let Err(error) = proofs.try_send(proof) {
                    warn!("Double-spend proof for {coin} not sent: {error}");
                }
            }
            Err(ProofError::NotP2pkh | ProofError::SameTransaction) => {}
            Err(error) => info!("No double-spend proof for {coin}: {error}"),
        }
    }

    /// Which transaction of the latest template spends each coin, by its
    /// index. The first question has the whole template read, the others none
    /// of it.
    fn template_spends(&mut self) -> &HashMap<OutPoint, usize> {
        let transactions = self
            .latest
            .as_ref()
            .map_or(&[][..], |latest| &latest.transactions);
        self.template_spends.get_or_insert_with(|| {
            let mut spends = HashMap::new();
            for (index, transaction) in transactions.iter().enumerate() {
                if let Ok(decoded) = Transaction::try_from(transaction) {
                    let coins = decoded.input.iter().map(|input| input.previous_output);
                    spends.extend(coins.map(|coin| (coin, index)));
                }
            }
            spends
        })
    }

    /// The transaction in the latest template that spends `coin`.
    fn template_spender(&mut self, coin: OutPoint) -> Option<Transaction> {
        let index = *self.template_spends().get(&coin)?;
        Transaction::try_from(self.latest.as_ref()?.transactions.get(index)?).ok()
    }

    /// Handle `command`. Returns false once the notifier has stopped.
    pub async fn on_command(&mut self, command: OutOfBandCmd) -> bool {
        match command {
            OutOfBandCmd::Submit {
                payload,
                route,
                claim,
                is_for_pool,
                reply,
            } => {
                let id = payload.id();
                let outcome = self.submit(payload, route, claim, is_for_pool).await;
                // Sending a held payload again changes nothing about it.
                let is_news = reply.is_none() || !matches!(&outcome, Err(Refused::Held(_)));
                if is_news {
                    self.settle(
                        id,
                        match &outcome {
                            Ok(accepted) => Fate::Accepted(accepted.clone()),
                            Err(refused) => Fate::Refused(refused.clone()),
                        },
                    );
                }
                let listening = match &outcome {
                    Ok(_) => self.fill_and_publish().await,
                    Err(_) => true,
                };
                if let Some(reply) = reply {
                    let _ = reply.send(outcome);
                }
                listening
            }
            OutOfBandCmd::Quote { payload, reply } => {
                let _ = reply.send(self.quote(&payload).await);
                true
            }
            OutOfBandCmd::PublicSpend(public) => {
                let coins: HashSet<OutPoint> = public
                    .input
                    .iter()
                    .map(|input| input.previous_output)
                    .collect();
                self.recent_spends.record(public);
                let mut removed = self.held.remove_spending(&coins);
                if !self.after_removal(&removed).await {
                    return false;
                }
                let has_room = !removed.is_empty();
                removed.extend(self.waiting_payloads.remove_spending(&coins));
                for payload in &removed {
                    info!(
                        "Dropped payload {}: a coin it spends was spent in public",
                        payload.payload.id()
                    );
                }
                // These lost another coin before, or have no verdict yet.
                let remembered = self.waiting_payloads.spending(&coins);
                let unchecked = self.unchecked.spending(&coins);
                let beaten: Vec<Beaten> = remembered
                    .map(|waiting| &waiting.payload.payload)
                    .chain(unchecked.map(|unchecked| &unchecked.payload))
                    .map(|payload| Beaten {
                        payload: payload.clone(),
                        is_dropped: false,
                    })
                    .collect();
                self.remember_spent(removed, &coins);
                self.beaten.extend(beaten);
                self.tell_beaten().await;
                !has_room || self.fill_and_publish().await
            }
            OutOfBandCmd::Status { reply } => {
                let _ = reply.send(self.status());
                true
            }
        }
    }

    /// Pass on `command` from the relay, then fill a new template. Returns
    /// false once the notifier has stopped.
    pub async fn on_template_command(&mut self, command: NotifyCmd) -> bool {
        match command {
            NotifyCmd::SendToAll { template } => self.on_template(template, false).await,
            NotifyCmd::Withdraw => {
                self.latest = None;
                self.in_work.clear();
                self.checked = None;
                self.tell_tip();
                self.output.send(NotifyCmd::Withdraw).await.is_ok()
            }
            other => self.output.send(other).await.is_ok(),
        }
    }

    fn status(&self) -> OutOfBandStatus {
        let payloads = self.held.by_priority();
        let waiting: Vec<&HeldPayload> = self.waiting_payloads.for_room().collect();
        OutOfBandStatus {
            held: payloads.len(),
            held_bytes: self.held.bytes(),
            held_fees: payloads.iter().map(|held| held.fee).sum(),
            largest_fee: payloads.iter().map(|held| held.fee).max().unwrap_or(0),
            in_work: self.in_work.len(),
            waiting: waiting.len(),
            waiting_bytes: waiting.iter().map(|held| held.payload.size()).sum(),
            largest_waiting_fee: waiting.iter().map(|held| held.fee).max().unwrap_or(0),
            unchecked: self.unchecked.len(),
            unchecked_bytes: self.unchecked.bytes(),
        }
    }

    /// Take `template`, the relay's newest. `passed_on` says it already
    /// went out plain while a proposal ran, so it goes out again only to
    /// drop payloads from live jobs.
    async fn on_template(&mut self, template: Arc<BlockTemplate>, passed_on: bool) -> bool {
        let new_tip = self
            .latest
            .as_ref()
            .is_none_or(|latest| latest.previousblockhash != template.previousblockhash);
        // It takes the place of what the miners have, filled or not.
        self.filled = None;
        // Work on the old parent is lost, so the miners get the new one
        // before the node is asked anything.
        if new_tip && !passed_on {
            let plain = NotifyCmd::SendToAll {
                template: Arc::clone(&template),
            };
            if self.output.send(plain).await.is_err() {
                return false;
            }
        }
        let passed_on = passed_on || new_tip;
        let tip = BlockHash::from_str(&template.previousblockhash)
            .inspect_err(|error| warn!("Template parent is not a block hash: {error}"))
            .ok();
        let tip_height = template.height.saturating_sub(1);
        let mut removed = Vec::new();
        if new_tip {
            if let Some(tip) = tip {
                removed.extend(self.follow_chain(tip).await);
                self.expire(template.height);
            }
            self.open_commits(tip, tip_height).await;
            // Jobs on another parent can no longer make a block on the tip.
            self.in_work.clear();
            self.checked = None;
            self.confirmed.clear();
        }
        // It may hold the payment that took a coin of a held payload.
        self.latest = Some(Arc::clone(&template));
        self.template_spends = None;
        removed.extend(self.drop_spent().await);
        self.tell_tip();
        let dropped = self.dropped_from_work(&removed);
        self.looks_due |= !removed.is_empty();
        // With the payloads that passed on this tip already it needs no
        // check, so it goes out with them in the plain one's place.
        let mut is_filled = false;
        if !passed_on
            && dropped.is_empty()
            && let Some(filled) = self.checked_already(&template)
        {
            is_filled = true;
            if !self.send_filled(&template, filled).await {
                return false;
            }
        } else {
            let sent = if !dropped.is_empty() {
                Some(NotifyCmd::Drop { template, dropped })
            } else if passed_on {
                None
            } else {
                Some(NotifyCmd::SendToAll { template })
            };
            if let Some(sent) = sent
                && self.output.send(sent).await.is_err()
            {
                return false;
            }
        }
        // The template is out, so the rest may take the node a while.
        if !new_tip && self.commits_of != tip {
            // It could not give the block with the template before.
            self.open_commits(tip, tip_height).await;
            self.tell_tip();
        }
        self.tell_beaten().await;
        if new_tip || self.looks_due {
            self.second_looks().await;
        } else if is_filled {
            return true;
        }
        self.fill_and_publish().await
    }

    /// Follow the active chain to `tip`: hold again what blocks a reorg
    /// took off it had mined, then stop holding what the new blocks mined.
    /// Returns the payloads pushed out of a full store to make room.
    ///
    /// With nothing held and nothing mined only the headers are read, to
    /// keep the chain without fetching blocks.
    async fn follow_chain(&mut self, tip: BlockHash) -> Vec<HeldPayload> {
        // What became final since the last tip can no longer be undone.
        self.forget_final(Instant::now());
        let txids =
            !self.held.is_empty() || !self.mined.is_empty() || !self.waiting_payloads.is_empty();
        let oldest = self.chain.front().map(|entry| entry.height);
        // The new blocks, newest first, back to one already read.
        let mut new_blocks: Vec<(BlockHash, ChainBlock)> = Vec::new();
        let mut fork = None;
        let mut next = Some(tip);
        while let Some(hash) = next {
            if let Some(at) = self.chain.iter().position(|entry| entry.hash == hash) {
                fork = Some(at);
                break;
            }
            let read_enough = match (oldest, new_blocks.last()) {
                // Nothing read yet: the tip alone.
                (None, Some(_)) => true,
                // The next block would be below every block read.
                (Some(oldest), Some((_, last))) => last.height <= oldest,
                _ => false,
            };
            if read_enough || new_blocks.len() >= MAX_BLOCKS_READ {
                break;
            }
            match self.node.block(hash, txids).await {
                Ok(block) => {
                    next = block.previous;
                    new_blocks.push((hash, block));
                }
                Err(error) => {
                    warn!("Cannot read block {hash} for mined payloads: {error}");
                    if !self.chain.is_empty() && self.unread_tips < MAX_UNREAD_TIPS {
                        self.unread_tips += 1;
                        return Vec::new();
                    }
                    break;
                }
            }
        }
        self.unread_tips = 0;
        let undone = match fork {
            Some(at) => self
                .chain
                .split_off(at + 1)
                .into_iter()
                .map(|entry| entry.hash)
                .collect(),
            None => self.undone_without_fork().await,
        };
        let pushed = self.hold_again(&undone);
        let schedule = TickSchedule::for_network(self.settings.network);
        let now = Instant::now();
        for (hash, block) in new_blocks.into_iter().rev() {
            let ticks = block.ticks.unwrap_or_else(|| match self.chain.back() {
                Some(parent) if block.previous == Some(parent.hash) => {
                    parent.ticks + parent.next_interval
                }
                _ => schedule.ticks(block.height),
            });
            let next_interval = block.median_time_past.map_or_else(
                || schedule.interval_after(block.height),
                |median_time_past| schedule.interval_reached(median_time_past),
            );
            let entry = ChainEntry {
                hash,
                height: block.height,
                ticks,
                next_interval,
                seen: now,
            };
            let txids: HashSet<Txid> = block.txids.into_iter().collect();
            let mut mined = self.held.remove_mined(&txids);
            // One waiting for room may be mined by another node.
            mined.extend(self.waiting_payloads.remove_mined(&txids));
            for payload in mined {
                let id = payload.payload.id();
                info!("Payload {id} was mined in {hash}");
                self.settle(
                    id,
                    Fate::Mined {
                        height: block.height,
                    },
                );
                // The rest of a package whose parent came into a block before
                // it may have been sent once more alone: its fee counts there.
                let is_whole = payload
                    .payload
                    .txids()
                    .iter()
                    .all(|txid| txids.contains(txid));
                if let Some(news) = self.news.as_ref().filter(|_| is_whole) {
                    let _ = news.mined.send(MinedPayload {
                        id,
                        fee: payload.fee,
                        size: payload.payload.size(),
                        taken_at: payload.taken_at,
                        mined_at: block.height,
                        block: hash,
                    });
                }
                self.mined.push(Mined {
                    block: entry.clone(),
                    payload,
                });
            }
            self.chain.push_back(entry);
        }
        self.forget_final(now);
        pushed
    }

    /// Forget the blocks BCHN has finalized under the newest block read,
    /// and what they mined, keeping the newest block.
    fn forget_final(&mut self, now: Instant) {
        let Some(tip_ticks) = self.chain.back().map(|entry| entry.ticks) else {
            return;
        };
        self.mined
            .retain(|mined| !mined.block.is_final(tip_ticks, now));
        while self.chain.len() > 1
            && self
                .chain
                .front()
                .is_some_and(|entry| entry.is_final(tip_ticks, now))
        {
            self.chain.pop_front();
        }
    }

    /// The blocks that mined a payload and are no longer on the active
    /// chain, when the new tip does not build on any block read: a reorg
    /// deeper than every block read, or a block the node could not give.
    /// The node is asked about each such block. The chain read so far is
    /// dropped, and a block still on the active chain takes the node's
    /// ticks for it, or the ones its height gives.
    async fn undone_without_fork(&mut self) -> HashSet<BlockHash> {
        self.chain.clear();
        let schedule = TickSchedule::for_network(self.settings.network);
        let mut undone = HashSet::new();
        for mined in &mut self.mined {
            match self.node.block(mined.block.hash, false).await {
                Ok(block) if !block.active => {
                    undone.insert(mined.block.hash);
                }
                Ok(block) => {
                    mined.block.ticks = block
                        .ticks
                        .unwrap_or_else(|| schedule.ticks(mined.block.height));
                }
                Err(error) => warn!(
                    "Cannot read block {} for a reorg: {error}",
                    mined.block.hash
                ),
            }
        }
        undone
    }

    /// Hold again the payloads the `undone` blocks had mined. Returns the
    /// payloads pushed out of a full store to make room, and any held
    /// envelope payloads beaten by a re-held envelope.
    fn hold_again(&mut self, undone: &HashSet<BlockHash>) -> Vec<HeldPayload> {
        let mut pushed = Vec::new();
        let (again, kept): (Vec<Mined>, Vec<Mined>) = std::mem::take(&mut self.mined)
            .into_iter()
            .partition(|mined| undone.contains(&mined.block.hash));
        self.mined = kept;
        for mined in again {
            let id = mined.payload.payload.id();
            let commit = (mined.payload.route == Route::Envelope)
                .then(|| self.envelopes.get(&id).copied())
                .flatten();
            if commit.is_some()
                && let Ok(held_losers) = self.beats_held(&mined.payload.payload, commit)
                && !held_losers.is_empty()
                && mined.payload.payload.size() <= self.held.max_bytes()
            {
                let losers = self.drop_held_losers(id, &held_losers);
                pushed.extend(losers);
            }
            match self.held.hold(mined.payload.clone()) {
                Ok(out) => {
                    info!(
                        "Holding payload {id} again: a reorg undid block {}",
                        mined.block.hash
                    );
                    for payload in &out {
                        self.wait(payload.clone(), None);
                    }
                    pushed.extend(out);
                }
                Err(HoldError::Full) => {
                    info!(
                        "Payload {id} waits: a reorg undid block {}, and the store is full of payloads paying as much per byte or more",
                        mined.block.hash
                    );
                    self.wait(mined.payload, None);
                }
                Err(error) => {
                    warn!("Cannot hold payload {id} again after a reorg: {error}");
                    self.forget_envelope_if_unused(&id);
                    self.settle(id, Fate::Gone);
                }
            }
            // The last news of it was the block that is undone.
            if let Some(accepted) = self.kept_already(&id) {
                self.settle(id, Fate::Accepted(accepted));
            }
        }
        pushed
    }

    /// Drop every held payload a coin of which the node no longer has
    /// unspent, counting its mempool, and note which of the others spend
    /// coins of blocks alone. Returns the dropped ones.
    async fn drop_spent(&mut self) -> Vec<HeldPayload> {
        let mut spent = HashSet::new();
        let mut confirmed = std::mem::take(&mut self.confirmed);
        for held in self.held.by_priority() {
            // They are all looked up again for the newer one.
            if self.is_behind() {
                break;
            }
            let id = held.payload.id();
            let mut is_confirmed = true;
            for coin in held.payload.external_inputs() {
                match self.node.coin(coin).await {
                    Ok(Some(found)) => is_confirmed &= found.confirmations > 0,
                    Ok(None) if self.keeps_transaction_of(&coin) => is_confirmed = false,
                    Ok(None) => {
                        spent.insert(coin);
                        break;
                    }
                    Err(error) => {
                        warn!("Cannot look up {coin} for a held payload: {error}");
                        is_confirmed = confirmed.contains(&id);
                        break;
                    }
                }
            }
            if is_confirmed {
                confirmed.insert(id);
            } else {
                confirmed.remove(&id);
            }
        }
        let removed = self.held.remove_spending(&spent);
        confirmed.retain(|id| self.held.get(id).is_some());
        self.confirmed = confirmed;
        for payload in &removed {
            info!(
                "Dropped held payload {}: a coin it spends is spent",
                payload.payload.id()
            );
        }
        self.remember_spent(removed.clone(), &spent);
        removed
    }

    /// Whether the transaction that makes `coin` is in a payload that is
    /// still to be mined here, as when a reorg undid its block: the coin
    /// comes back with it.
    fn keeps_transaction_of(&self, coin: &OutPoint) -> bool {
        self.held.holding(&coin.txid).is_some()
            || self
                .waiting_payloads
                .for_room()
                .any(|waiting| waiting.payload.contains(&coin.txid))
    }

    /// Whether the relay sent something newer, read during a check or still
    /// to be read. A run of lookups stops for it, so that no template waits
    /// for more than one payload's.
    fn is_behind(&self) -> bool {
        self.waiting.is_some() || self.input.as_ref().is_some_and(|input| !input.is_empty())
    }

    /// Keep `removed`, dropped because one of `coins` was spent, as
    /// waiting: remembered while a reorg could bring the coin back. What
    /// became of them is still to be told ([`Self::tell_beaten`]).
    fn remember_spent(&mut self, removed: Vec<HeldPayload>, coins: &HashSet<OutPoint>) {
        for held in removed {
            let spent = held.payload.spends().find(|coin| coins.contains(coin));
            self.beaten.push_back(Beaten {
                payload: held.payload.clone(),
                is_dropped: true,
            });
            self.wait(held, spent);
        }
    }

    /// Keep `payload` as waiting; with `spent`, the coin found spent, it
    /// is remembered until that spend could no longer be undone. Returns
    /// whether there is room to keep it.
    fn wait(&mut self, payload: HeldPayload, spent: Option<OutPoint>) -> bool {
        let id = payload.payload.id();
        let spent = spent.map(|coin| Spent {
            coin,
            ticks: self.chain.back().map_or(0, |entry| entry.ticks),
            at: Instant::now(),
        });
        let forgotten = self.waiting_payloads.keep(Waiting {
            payload,
            spent,
            looked_at: None,
        });
        for forgotten in &forgotten {
            // What became of one that lost a coin is told by itself.
            let is_beaten =
                |beaten: &Beaten| beaten.is_dropped && beaten.payload.id() == *forgotten;
            if !self.beaten.iter().any(is_beaten) {
                self.settle(*forgotten, Fate::Gone);
            }
            info!("Forgot waiting payload {forgotten}: the waiting store is full");
        }
        !forgotten.contains(&id)
    }

    /// Whether the spend `spent` could no longer be undone: BCHN has
    /// finalized every block since it was found, as for a mined payload.
    fn spend_is_final(&self, spent: &Spent, now: Instant) -> bool {
        self.chain.back().is_some_and(|tip| {
            tip.ticks - spent.ticks >= BCHN_FINALIZATION_TICKS
                && now.duration_since(spent.at) >= FINALIZATION_DELAY
        })
    }

    /// The txids of `removed` payloads that may be in live jobs, which
    /// then no longer count as in work: the jobs holding them are about to
    /// be forgotten. The jobs of one that is all public itself stay.
    fn dropped_from_work(&mut self, removed: &[HeldPayload]) -> Vec<Txid> {
        let mut dropped = Vec::new();
        for held in removed {
            let id = held.payload.id();
            if !self.in_work.remove(&id) {
                continue;
            }
            if self.is_all_public(&held.payload) {
                info!("Payload {id} is public itself, so the jobs that hold it stay");
            } else {
                dropped.extend(held.payload.txids().iter().copied());
            }
        }
        dropped
    }

    /// After `removed` left the store: if any may be in live jobs, send
    /// the newest template plain with clean jobs. Returns false once the
    /// notifier has stopped.
    async fn after_removal(&mut self, removed: &[HeldPayload]) -> bool {
        if !removed.is_empty() {
            self.looks_due = true;
        }
        let dropped = self.dropped_from_work(removed);
        if dropped.is_empty() {
            return true;
        }
        // One that came during a check is with the miners already, and the
        // one before it may be on an old tip.
        let Some(template) = self.waiting.clone().or_else(|| self.latest.clone()) else {
            return true;
        };
        self.checked = None;
        self.filled = None;
        self.output
            .send(NotifyCmd::Drop { template, dropped })
            .await
            .is_ok()
    }

    /// Check and hold `payload`. One that came in an envelope must match an
    /// open commit, and keeps that commit's expiry and draw priority; one
    /// that came with a note must be the size its `claim` says, and keeps
    /// the claim's expiry. If `is_for_pool`, it pays what the pool asks.
    async fn submit(
        &mut self,
        payload: Payload,
        route: Route,
        claim: Option<Claim>,
        is_for_pool: bool,
    ) -> Result<Accepted, Refused> {
        let id = payload.id();
        let commit = match route {
            Route::Envelope => Some(self.open_commit(&payload)?),
            Route::Local | Route::Note => None,
        };
        if let Some(claim) = claim {
            if u64::from(claim.size) != payload.size() {
                return Err(Refused::FalseClaim(format!(
                    "the note claims {} bytes, the payload has {}",
                    claim.size,
                    payload.size()
                )));
            }
            if let Some(kept) = self.kept_already(&id) {
                if kept.fee < claim.fee {
                    return Err(false_fee(&claim, kept.fee));
                }
                return Ok(kept);
            }
        }
        if let Some(commit) = commit
            && let Some(kept) = self.kept_for_envelope(&id, is_for_pool)
        {
            // Its price is burned: it is kept for as long as that paid for.
            if kept.is_ok()
                && let Some(claim) = self.claims.get_mut(&id)
            {
                claim.expiry = claim.expiry.max(commit.note.expiry);
            }
            return kept;
        }
        self.refuse_mined(&id)?;
        if let Some(claim) = claim {
            self.claims.insert(id, claim);
        }
        let outcome = self.take(payload, route, commit, is_for_pool).await;
        self.forget_claim_if_unused(&id);
        outcome
    }

    /// What `payload` pays and the pool asks of it on the newest template. A
    /// payload kept already is not checked again, and none is kept for it.
    async fn quote(&mut self, payload: &Payload) -> Result<Quote, Refused> {
        let id = payload.id();
        self.refuse_mined(&id)?;
        let template = self.newest_template()?;
        let passed = self
            .passed_already(&id)
            .map(|(held, _)| (held.fee, held.check_time));
        let (fee, check_time) = match passed {
            Some(passed) => passed,
            None => match self.look(payload, &template).await {
                Ok((fees, check_time)) => (fees.iter().sum(), check_time),
                Err(refused) => return Err(self.unless_public_itself(payload, refused).await),
            },
        };
        let size = payload.size();
        let pool = self.pool_bar(&template);
        Ok(Quote {
            id,
            txids: payload.txids().to_vec(),
            size,
            fee,
            check_ms: check_time.as_millis() as u64,
            bar: pool.least_fee(size, check_time, Route::Local),
            envelope_bar: pool.least_fee(size, check_time, Route::Envelope),
            envelope_burn: pool.least_burn(size),
        })
    }

    /// Refuse the payload `id` if a block on the active chain mined it.
    fn refuse_mined(&self, id: &Txid) -> Result<(), Refused> {
        match self
            .mined
            .iter()
            .find(|mined| mined.payload.payload.id() == *id)
        {
            Some(mined) => Err(Refused::AlreadyPublic {
                reason: format!("{id} was mined in {}", mined.block.hash),
                mined_at: Some(mined.block.height),
            }),
            None => Ok(()),
        }
    }

    /// The payload `id`, if it is held or waits for room, and which of them.
    fn passed_already(&self, id: &Txid) -> Option<(&HeldPayload, Placed)> {
        if let Some(held) = self.held.get(id) {
            return Some((held, Placed::Held));
        }
        self.waiting_payloads
            .get(id)
            .filter(|waiting| waiting.spent.is_none())
            .map(|waiting| (&waiting.payload, Placed::Waiting))
    }

    /// The payload `id` as accepted, if it is held or waits for room: a
    /// note for it asks for no further check.
    fn kept_already(&self, id: &Txid) -> Option<Accepted> {
        let (held, placed) = self.passed_already(id)?;
        Some(self.accepted(held, placed, held.route))
    }

    /// The payload `id` as accepted in an envelope, if it is held or waits
    /// for room whichever way it came first; refused if it does not pay what
    /// an envelope's asks, the pool's if it `is_for_pool`.
    fn kept_for_envelope(&self, id: &Txid, is_for_pool: bool) -> Option<Result<Accepted, Refused>> {
        let (held, placed) = self.passed_already(id)?;
        let accepted = self.accepted(held, placed, Route::Envelope);
        let (fee, bar) = if is_for_pool {
            (accepted.fee, accepted.pool_bar)
        } else {
            (accepted.fee, accepted.bar)
        };
        Some(if fee < bar {
            Err(Refused::UnderBar { fee, bar })
        } else {
            Ok(accepted)
        })
    }

    /// `held` as the service answers for it when it comes by `route`, priced
    /// on the newest template.
    fn accepted(&self, held: &HeldPayload, placed: Placed, route: Route) -> Accepted {
        let (payload, check_time) = (&held.payload, held.check_time);
        let (bar, pool_bar) = self.latest.as_ref().map_or((0, 0), |template| {
            let pool = self.pool_bar(template);
            (
                self.bar(payload, check_time, template, route),
                pool.least_fee(payload.size(), check_time, route),
            )
        });
        Accepted {
            id: payload.id(),
            txids: payload.txids().to_vec(),
            size: payload.size(),
            fee: held.fee,
            bar,
            pool_bar,
            check_ms: check_time.as_millis() as u64,
            placed,
        }
    }

    /// Forget the claim for `id` unless the payload is kept with a note's
    /// route or remembered as mined.
    fn forget_claim_if_unused(&mut self, id: &Txid) {
        let is_mined = self
            .mined
            .iter()
            .any(|mined| mined.payload.payload.id() == *id);
        if self.route_of(id) != Some(Route::Note) && !is_mined {
            self.claims.remove(id);
        }
    }

    /// Check whether `payload` (with `commit` if it came by envelope) can
    /// replace every conflicting held payload. Returns the held losers to
    /// drop if all are beaten, or refuses with the first unbeaten conflict.
    fn beats_held(&self, payload: &Payload, commit: Option<Commit>) -> Result<Vec<Txid>, Refused> {
        let own_id = payload.id();
        if self.held.get(&own_id).is_some() {
            return Err(Refused::Held(HoldError::AlreadyHeld(own_id).to_string()));
        }
        let conflicting = self.held.conflicting(payload);
        for conflict_id in &conflicting {
            let Some(conflict) = self.held.get(conflict_id) else {
                continue;
            };
            let beaten = matches!(
                (commit, conflict.route, self.envelopes.get(conflict_id)),
                (Some(incoming_commit), Route::Envelope, Some(held_commit))
                    if incoming_commit.beats(held_commit)
            );
            if !beaten {
                let fallback = self
                    .held
                    .check(payload)
                    .err()
                    .map(|error| error.to_string())
                    .unwrap_or_else(|| format!("{conflict_id} is held already"));
                return Err(self.conflict_refusal(commit, *conflict_id, conflict.route, fallback));
            }
        }
        Ok(conflicting)
    }

    /// Check whether `payload` (with `commit` if it came by envelope) can
    /// replace every conflicting unspent waiting payload. Returns the
    /// waiting losers to drop if all are beaten.
    fn beats_waiting(
        &self,
        payload: &Payload,
        commit: Option<Commit>,
    ) -> Result<Vec<Txid>, Refused> {
        let conflicting = self.waiting_payloads.conflicting_unspent(payload);
        for conflict_id in &conflicting {
            let Some(conflict) = self.waiting_payloads.get(conflict_id) else {
                continue;
            };
            let beaten = matches!(
                (commit, conflict.payload.route, self.envelopes.get(conflict_id)),
                (Some(incoming_commit), Route::Envelope, Some(waiting_commit))
                    if incoming_commit.beats(waiting_commit)
            );
            if !beaten {
                let fallback = format!("{conflict_id} waits already for the same coin");
                return Err(self.conflict_refusal(
                    commit,
                    *conflict_id,
                    conflict.payload.route,
                    fallback,
                ));
            }
        }
        Ok(conflicting)
    }

    /// Describe why `conflict_id` blocks an incoming payload.
    fn conflict_refusal(
        &self,
        incoming: Option<Commit>,
        conflict_id: Txid,
        conflict_route: Route,
        fallback: String,
    ) -> Refused {
        if let (Some(incoming_commit), Route::Envelope, Some(existing_commit)) =
            (incoming, conflict_route, self.envelopes.get(&conflict_id))
        {
            if incoming_commit.block == existing_commit.block {
                return Refused::Held(format!("{conflict_id} won the same-block draw"));
            }
            if existing_commit.height < incoming_commit.height {
                return Refused::Held(format!("{conflict_id} was committed in an earlier block"));
            }
        }
        Refused::Held(fallback)
    }

    /// Whether every unbeaten conflict of `payload` in `self.held` is an
    /// envelope whose commit beats `commit`.
    fn beaten_by_held_envelopes(&self, payload: &Payload, commit: Option<Commit>) -> bool {
        let Some(incoming_commit) = commit else {
            return false;
        };
        let conflicting = self.held.conflicting(payload);
        if conflicting.is_empty() {
            return false;
        }
        conflicting.iter().all(|conflict_id| {
            let Some(conflict) = self.held.get(conflict_id) else {
                return false;
            };
            if conflict.route != Route::Envelope {
                return false;
            }
            let Some(held_commit) = self.envelopes.get(conflict_id) else {
                return false;
            };
            incoming_commit.beats(held_commit) || held_commit.beats(&incoming_commit)
        })
    }

    /// Remove `loser_ids` from `self.held` without putting them into
    /// `waiting_payloads`, forgetting their envelopes if unused.
    fn drop_held_losers(&mut self, winner: Txid, loser_ids: &[Txid]) -> Vec<HeldPayload> {
        let mut dropped = Vec::with_capacity(loser_ids.len());
        for loser_id in loser_ids {
            if let Some(loser) = self.held.remove(loser_id) {
                info!("Dropped held payload {loser_id}: beaten by envelope {winner}");
                self.settle(*loser_id, Fate::Gone);
                self.forget_envelope_if_unused(loser_id);
                dropped.push(loser);
            }
        }
        dropped
    }

    /// Forget the envelope commit for `id` when `id` is neither kept by
    /// envelope nor remembered as mined.
    fn forget_envelope_if_unused(&mut self, id: &Txid) {
        let is_mined = self
            .mined
            .iter()
            .any(|mined| mined.payload.payload.id() == *id);
        if self.route_of(id) != Some(Route::Envelope) && !is_mined {
            self.envelopes.remove(id);
        }
    }

    /// The open commit naming `payload`, by its id and its size.
    fn open_commit(&self, payload: &Payload) -> Result<Commit, Refused> {
        let id = payload.id();
        let mut other_size = None;
        for commit in self
            .commits
            .range((id, 0)..=(id, u32::MAX))
            .map(|(_, commit)| commit)
        {
            if u64::from(commit.note.size) == payload.size() {
                return Ok(*commit);
            }
            other_size = Some(commit.note.size);
        }
        Err(match other_size {
            Some(size) => Refused::Envelope(format!(
                "its commit claims {size} bytes, it has {}",
                payload.size()
            )),
            None if self.commits_of.is_none() => {
                Refused::no_verdict("this node could not read the newest block yet")
            }
            None => Refused::no_commit(id),
        })
    }

    /// The route by which the payload `id` is kept here, if it is.
    fn route_of(&self, id: &Txid) -> Option<Route> {
        self.held
            .get(id)
            .map(|held| held.route)
            .or_else(|| {
                self.waiting_payloads
                    .get(id)
                    .map(|waiting| waiting.payload.route)
            })
            .or_else(|| self.unchecked.get(id).map(|unchecked| unchecked.route))
    }

    /// Read the commits of `tip`, at `height`: they replace those of the
    /// block before, whose payloads' bytes are late now. A commit for a
    /// payload already here puts its expiry off, never brings it forward.
    async fn open_commits(&mut self, tip: Option<BlockHash>, height: u32) {
        self.commits.clear();
        self.commits_of = None;
        let Some(tip) = tip else {
            return;
        };
        let transactions = match self.node.block_transactions(tip).await {
            Ok(transactions) => transactions,
            Err(error) => {
                warn!("Cannot read block {tip} for envelope commits: {error}");
                return;
            }
        };
        self.commits_of = Some(tip);
        self.recent_spends.remove_mined(&transactions);
        for commit in envelope::read_commits(&transactions, tip, height, &self.settings.envelope) {
            if let Some(kept) = self.envelopes.get_mut(&commit.note.id)
                && kept.named() == commit.named()
            {
                // Keep the original confirming block and height so an
                // expiry-extending commit does not forfeit earlier priority.
                kept.note.expiry = kept.note.expiry.max(commit.note.expiry);
            }
            self.commits.insert(commit.named(), commit);
        }
        if !self.commits.is_empty() {
            info!(
                "Block {tip} has {} envelope commits open until the next block",
                self.commits.len()
            );
        }
    }

    /// Forget the payloads that came in an envelope or with a note whose
    /// expiry is before `next_height`, the height of the next block, from
    /// every store, and the envelopes and claims of payloads no longer kept
    /// or mined.
    fn expire(&mut self, next_height: u32) {
        let mined: HashSet<Txid> = self
            .mined
            .iter()
            .map(|mined| mined.payload.payload.id())
            .collect();
        let mut expired = Vec::new();
        let kept: HashSet<Txid> = self
            .envelopes
            .keys()
            .filter(|id| self.route_of(id) == Some(Route::Envelope))
            .copied()
            .collect();
        // A mined payload keeps its envelope, expired or not, in case a
        // reorg holds it again.
        self.envelopes.retain(|id, commit| {
            let is_kept = kept.contains(id);
            if is_kept && commit.note.expiry < next_height {
                expired.push((*id, commit.note.expiry));
                return false;
            }
            is_kept || mined.contains(id)
        });
        let kept: HashSet<Txid> = self
            .claims
            .keys()
            .filter(|id| self.route_of(id) == Some(Route::Note))
            .copied()
            .collect();
        self.claims.retain(|id, claim| {
            let is_kept = kept.contains(id);
            if is_kept && claim.expiry < next_height {
                expired.push((*id, claim.expiry));
                return false;
            }
            is_kept || mined.contains(id)
        });
        for (id, expiry) in expired {
            if self.held.remove(&id).is_some() {
                // Its room may hold a waiting payload.
                self.looks_due = true;
            }
            self.waiting_payloads.remove(&id);
            self.unchecked.remove(&id);
            self.settle(id, Fate::Gone);
            info!("Forgot payload {id}: it expired at height {expiry}");
        }
    }

    /// Check and hold `payload`.
    async fn take(
        &mut self,
        payload: Payload,
        route: Route,
        commit: Option<Commit>,
        is_for_pool: bool,
    ) -> Result<Accepted, Refused> {
        let id = payload.id();
        // One kept without a verdict keeps the route it came by first, so a
        // note naming an envelope's payload does not lower its bar.
        let (route, commit) = match self.unchecked.get(&id).map(|unchecked| unchecked.route) {
            Some(Route::Envelope) => (
                Route::Envelope,
                commit.or_else(|| self.envelopes.get(&id).copied()),
            ),
            Some(first) => (first, commit),
            None => (route, commit),
        };
        // Anyone can name a coin. Whoever hands a payload in here is told that
        // another one spends it only once the look showed that they can, too:
        // placing it finds the rival.
        if !is_for_pool {
            self.beats_held(&payload, commit)?;
            self.beats_waiting(&payload, commit)?;
        }
        if let Some(waiting) = self.waiting_payloads.get(&id) {
            let refused = match waiting.spent {
                Some(spent) => Refused::LostRace(format!(
                    "{} is spent; kept in case a reorg brings it back",
                    spent.coin
                )),
                None => Refused::Held(format!("{id} waits already for room")),
            };
            return Err(self.unless_public_itself(&payload, refused).await);
        }
        let seen = match self.unchecked.get(&id) {
            Some(unchecked) => unchecked.seen,
            None => self.held.next_seen(),
        };
        let looked = self
            .first_look(payload.clone(), route, seen, is_for_pool)
            .await;
        match looked {
            Ok(checked) => {
                self.unchecked.remove(&id);
                self.place(checked, commit).await
            }
            Err(Refused::NoVerdict { reason, .. }) => {
                let kept = self.keep_unchecked(Unchecked {
                    payload,
                    route,
                    is_for_pool,
                    seen,
                    tries: 0,
                });
                if kept
                    && let Some(commit) = commit
                    && self.route_of(&id) == Some(Route::Envelope)
                {
                    self.envelopes.insert(id, commit);
                }
                Err(Refused::NoVerdict { reason, kept })
            }
            Err(refused) => {
                self.unchecked.remove(&id);
                self.forget_envelope_if_unused(&id);
                // The payment came first: the payload is refused, and the
                // proof warns the payment's receiver all the same, since
                // the payload may have gone to other miners too.
                Err(self.settle_lost_race(&payload, refused).await)
            }
        }
    }

    /// `refused` as it stands for `payload`, whose first look it ended: for
    /// a lost race, whether the payload itself is what spent the coin, and
    /// if not, the double-spend proof is sent.
    async fn settle_lost_race(&mut self, payload: &Payload, refused: Refused) -> Refused {
        let refused = self.unless_public_itself(payload, refused).await;
        if matches!(refused, Refused::LostRace(_)) {
            self.send_proofs(payload).await;
        }
        refused
    }

    /// `refused` as it stands for `payload`: no race is lost to the payload
    /// itself, and one lost to a part of it says so.
    async fn unless_public_itself(&mut self, payload: &Payload, refused: Refused) -> Refused {
        if !matches!(refused, Refused::LostRace(_)) {
            return refused;
        }
        match self.place_of_all(payload).await {
            Place::Public(mined_at) => Refused::AlreadyPublic {
                reason: format!("{} is in the chain or the public mempool", payload.id()),
                mined_at,
            },
            Place::Nowhere if payload.txids().len() > 1 => match self.first_public(payload).await {
                Some(txid) => Refused::LostRace(format!(
                    "its transaction {txid} is public already: once a block holds it, send the rest alone"
                )),
                None => refused,
            },
            Place::Nowhere | Place::Unknown => refused,
        }
    }

    /// Keep `unchecked` for a look with the next template. Returns whether
    /// it is kept.
    fn keep_unchecked(&mut self, unchecked: Unchecked) -> bool {
        let id = unchecked.payload.id();
        self.looks_due = true;
        let forgotten = self.unchecked.keep(unchecked);
        for forgotten in &forgotten {
            if *forgotten != id {
                self.settle(*forgotten, Fate::Gone);
                info!("Forgot payload {forgotten} without a verdict: the store is full");
            }
        }
        !forgotten.contains(&id)
    }

    /// The first look at `payload`: its coins, the rules, its proposal and
    /// the bar, the pool's if it `is_for_pool`. Returns it ready to hold.
    async fn first_look(
        &mut self,
        payload: Payload,
        route: Route,
        seen: u64,
        is_for_pool: bool,
    ) -> Result<HeldPayload, Refused> {
        let template = self.newest_template()?;
        let (fees, check_time) = self.look(&payload, &template).await?;
        let fee = fees.iter().sum();
        let bar = if is_for_pool {
            self.pool_bar(&template)
                .least_fee(payload.size(), check_time, route)
        } else {
            self.bar(&payload, check_time, &template, route)
        };
        if fee < bar {
            return Err(Refused::UnderBar { fee, bar });
        }
        Ok(HeldPayload {
            payload,
            fee,
            fees,
            route,
            check_time,
            seen,
            taken_at: template.height,
            sig_checks_over: 0,
        })
    }

    /// The newest template: without one there is no verdict on anything.
    fn newest_template(&self) -> Result<Arc<BlockTemplate>, Refused> {
        self.latest
            .clone()
            .ok_or_else(|| Refused::no_verdict("no template yet"))
    }

    /// Check `payload` alone: its size, its coins, the rules, its note's
    /// claim if it came with one, and a proposal of it on the parent of
    /// `template`. Returns what each of its transactions pays and how long
    /// the proposal took.
    async fn look(
        &mut self,
        payload: &Payload,
        template: &BlockTemplate,
    ) -> Result<(Vec<u64>, Duration), Refused> {
        let most = largest_payload(template, self.settings.coinbase_size.get());
        if payload.size() > most {
            return Err(Refused::Rules(format!(
                "it is {} bytes, and a block has room for {most} now",
                payload.size()
            )));
        }
        let fees = self.judge(payload).await?;
        let fee = fees.iter().sum();
        if let Some(claim) = self.claims.get(&payload.id())
            && fee < claim.fee
        {
            return Err(false_fee(claim, fee));
        }
        let claim = template.subsidy().saturating_add(fee);
        let block = proposal_block(template, payload.transactions().to_vec(), claim)
            .map_err(Refused::no_verdict)?;
        match self.propose(&block, PROPOSAL_TIMEOUT).await {
            Verdict::Valid(measured) => Ok((fees, self.check_times.of(payload, measured))),
            Verdict::Invalid(reason) if reason.contains("inputs-missingorspent") => {
                Err(Refused::LostRace(reason))
            }
            Verdict::Invalid(reason) => Err(Refused::Invalid(reason)),
            Verdict::NoVerdict(reason) => Err(Refused::no_verdict(reason)),
            Verdict::TooSlow => {
                // The node may still finish it and be through the next one at
                // once. Other nodes will not.
                self.check_times.of(payload, PROPOSAL_TIMEOUT);
                Err(Refused::Rules(format!(
                    "the node did not get through its check in {} seconds",
                    PROPOSAL_TIMEOUT.as_secs()
                )))
            }
        }
    }

    /// Look up `payload`'s coins and apply the rules that need no script.
    /// Returns what each of its transactions pays.
    async fn judge(&self, payload: &Payload) -> Result<Vec<u64>, Refused> {
        // Each input costs a question to the node.
        rules::check_input_count(payload, self.settings.max_inputs)
            .map_err(|refusal| Refused::Rules(refusal.to_string()))?;
        let mut coins: HashMap<OutPoint, Option<Coin>> = HashMap::new();
        for coin in payload.external_inputs() {
            let found =
                self.node.coin(coin).await.map_err(|error| {
                    Refused::no_verdict(format!("cannot look up {coin}: {error}"))
                })?;
            coins.insert(coin, found);
        }
        rules::judge(payload, &coins, self.settings.max_inputs).map_err(|refusal| {
            let reason = refusal.to_string();
            match refusal {
                Refusal::MissingOrSpent(_) => Refused::LostRace(reason),
                Refusal::OutputsOverInputs => Refused::Invalid(reason),
                Refusal::TooManyInputs { .. }
                | Refusal::Unconfirmed(_)
                | Refusal::SighashUtxos { .. } => Refused::Rules(reason),
            }
        })
    }

    /// The bar `payload` must pay on `template`.
    fn bar(
        &self,
        payload: &Payload,
        check_time: Duration,
        template: &BlockTemplate,
        route: Route,
    ) -> u64 {
        self.settings.bar.bar(
            payload.size(),
            check_time,
            template.coinbasevalue,
            block_interval(self.settings.network, template.mintime),
            route,
        )
    }

    /// What the whole pool asks of a payload on `template`.
    fn pool_bar(&self, template: &BlockTemplate) -> PoolBar {
        PoolBar {
            bar: self.settings.bar.clone(),
            envelope: self.settings.envelope,
            reward: template.coinbasevalue,
            interval: block_interval(self.settings.network, template.mintime),
        }
    }

    /// Hold `held`, a payload that passed its first look, dropping any
    /// conflicting envelope rivals it beats (with clean jobs if in work),
    /// pushing out payloads paying less per byte, which then wait; or keep
    /// it waiting when the store is full of payloads paying as much or more.
    async fn place(
        &mut self,
        held: HeldPayload,
        commit: Option<Commit>,
    ) -> Result<Accepted, Refused> {
        let id = held.payload.id();
        let size = held.payload.size();
        if size > self.held.max_bytes() {
            return Err(Refused::Held(
                HoldError::LargerThanStore {
                    size,
                    cap: self.held.max_bytes(),
                }
                .to_string(),
            ));
        }
        let held_losers = self.beats_held(&held.payload, commit)?;
        let waiting_losers = self.beats_waiting(&held.payload, commit)?;
        let mut accepted = self.accepted(&held, Placed::Held, held.route);
        let dropped_losers = self.drop_held_losers(id, &held_losers);
        for loser_id in &waiting_losers {
            if self.waiting_payloads.remove(loser_id).is_some() {
                self.settle(*loser_id, Fate::Gone);
                info!("Forgot waiting payload {loser_id}: beaten by envelope {id}");
                self.forget_envelope_if_unused(loser_id);
            }
        }
        match self.held.hold(held.clone()) {
            Ok(pushed) => {
                self.confirmed.insert(id);
                if let Some(commit) = commit {
                    self.envelopes.insert(id, commit);
                }
                info!(
                    "Holding payload {} ({} bytes, fee {} sat, bar {} sat, checked in {} ms)",
                    accepted.id, accepted.size, accepted.fee, accepted.bar, accepted.check_ms
                );
                for payload in &pushed {
                    info!(
                        "Payload {} pushed out of the full store by one paying more per byte; it waits",
                        payload.payload.id()
                    );
                    self.wait(payload.clone(), None);
                }
                let mut removed = Vec::with_capacity(dropped_losers.len() + pushed.len());
                removed.extend(dropped_losers);
                removed.extend(pushed);
                self.after_removal(&removed).await;
                Ok(accepted)
            }
            Err(HoldError::Full) => {
                if let Some(commit) = commit {
                    self.envelopes.insert(id, commit);
                }
                let is_kept = self.wait(held, None);
                self.after_removal(&dropped_losers).await;
                if !is_kept {
                    self.forget_envelope_if_unused(&id);
                    return Err(Refused::no_verdict(
                        "there is no room for it: what is here pays as much per byte or more",
                    ));
                }
                info!(
                    "Payload {} waits: the store is full of payloads paying as much per byte or more",
                    accepted.id
                );
                accepted.placed = Placed::Waiting;
                Ok(accepted)
            }
            Err(error) => Err(Refused::Held(error.to_string())),
        }
    }

    /// Second looks at the kept payloads, after a new block or a reorg and
    /// when a hold has ended. Waiting payloads go first, first seen first,
    /// and take only free room: a second look pushes nothing out. One
    /// remembered for a spent coin is looked at again only once a lookup,
    /// one for each new tip, finds the coin unspent. Payloads without a
    /// verdict go last, placed as at a first look. If the node does not
    /// answer, the pass ends and the next template starts another, so a
    /// template costs at most one look without an answer. It ends for a newer
    /// template too, which goes on with it.
    async fn second_looks(&mut self) {
        self.looks_due = false;
        let Some(template) = self.latest.clone() else {
            return;
        };
        let tip = template.previousblockhash.clone();
        let now = Instant::now();
        for id in self.waiting_payloads.in_look_order() {
            if self.is_behind() {
                self.looks_due = true;
                return;
            }
            let Some(waiting) = self.waiting_payloads.get(&id).cloned() else {
                continue;
            };
            let commit = (waiting.payload.route == Route::Envelope)
                .then(|| self.envelopes.get(&id).copied())
                .flatten();
            let held_losers = match self.beats_held(&waiting.payload.payload, commit) {
                Ok(losers) => losers,
                Err(_) => {
                    if self.held.get(&id).is_some() {
                        self.waiting_payloads.remove(&id);
                        self.forget_envelope_if_unused(&id);
                    } else if self.beaten_by_held_envelopes(&waiting.payload.payload, commit) {
                        self.forget_waiting(&id);
                    }
                    continue;
                }
            };
            if let Some(spent) = waiting.spent {
                if self.spend_is_final(&spent, now) {
                    self.forget_waiting(&id);
                    info!("Forgot payload {id}: the spend of {} is final", spent.coin);
                    continue;
                }
                if waiting.looked_at.as_deref() == Some(tip.as_str()) {
                    continue;
                }
                self.waiting_payloads.note_look(&id, &tip);
                match self.node.coin(spent.coin).await {
                    Ok(Some(_)) => {}
                    Ok(None) => continue,
                    Err(error) => {
                        debug!("No answer on {} for a waiting payload: {error}", spent.coin);
                        self.looks_due = true;
                        return;
                    }
                }
            }
            let freed: u64 = held_losers
                .iter()
                .filter_map(|loser_id| self.held.get(loser_id))
                .map(|loser| loser.payload.size())
                .sum();
            if self
                .held
                .bytes()
                .saturating_sub(freed)
                .saturating_add(waiting.payload.payload.size())
                > self.held.max_bytes()
            {
                continue;
            }
            let fee: u64 = match self.judge(&waiting.payload.payload).await {
                Ok(fees) => fees.iter().sum(),
                Err(Refused::NoVerdict { reason, .. }) => {
                    debug!("No answer for waiting payload {id}: {reason}");
                    self.looks_due = true;
                    return;
                }
                Err(Refused::LostRace(reason)) => {
                    debug!("Waiting payload {id} cannot be mined: {reason}");
                    if waiting.spent.is_none()
                        && let Some(coin) = self.spent_coin(&waiting.payload.payload).await
                    {
                        self.remember_spent(vec![waiting.payload], &HashSet::from([coin]));
                        self.waiting_payloads.note_look(&id, &tip);
                        self.tell_beaten().await;
                    }
                    continue;
                }
                // It passed the rules before, so a reorg put the transaction
                // of a coin back into the mempool.
                Err(Refused::Rules(reason)) => {
                    debug!("Waiting payload {id} waits for a block: {reason}");
                    continue;
                }
                Err(refused) => {
                    self.forget_waiting(&id);
                    info!("Forgot waiting payload {id}: {refused}");
                    continue;
                }
            };
            let bar = self.bar(
                &waiting.payload.payload,
                waiting.payload.check_time,
                &template,
                waiting.payload.route,
            );
            if fee < bar {
                self.forget_waiting(&id);
                info!("Forgot waiting payload {id}: fee {fee} sat is under the bar of {bar} sat");
                continue;
            }
            let Ok(held_losers) = self.beats_held(&waiting.payload.payload, commit) else {
                continue;
            };
            let freed: u64 = held_losers
                .iter()
                .filter_map(|loser_id| self.held.get(loser_id))
                .map(|loser| loser.payload.size())
                .sum();
            if self
                .held
                .bytes()
                .saturating_sub(freed)
                .saturating_add(waiting.payload.payload.size())
                > self.held.max_bytes()
            {
                continue;
            }
            let Some(waiting) = self.waiting_payloads.remove(&id) else {
                continue;
            };
            let dropped_losers = self.drop_held_losers(id, &held_losers);
            match self.held.hold(HeldPayload {
                fee,
                ..waiting.payload
            }) {
                Ok(_) => {
                    self.confirmed.insert(id);
                    info!("Holding payload {id} after waiting");
                    if !dropped_losers.is_empty() {
                        self.after_removal(&dropped_losers).await;
                    }
                }
                Err(error) => {
                    self.forget_envelope_if_unused(&id);
                    self.settle(id, Fate::Gone);
                    info!("Forgot waiting payload {id}: {error}");
                    if !dropped_losers.is_empty() {
                        self.after_removal(&dropped_losers).await;
                    }
                }
            }
        }
        for id in self.unchecked.in_look_order() {
            if self.is_behind() {
                self.looks_due = true;
                return;
            }
            let Some(unchecked) = self.unchecked.get(&id).cloned() else {
                continue;
            };
            let commit = (unchecked.route == Route::Envelope)
                .then(|| self.envelopes.get(&id).copied())
                .flatten();
            // As on its first look, one handed in here meets its rival after
            // the check.
            let conflict = if unchecked.is_for_pool {
                None
            } else {
                self.beats_held(&unchecked.payload, commit)
                    .and_then(|_| self.beats_waiting(&unchecked.payload, commit))
                    .err()
            };
            let kept_already = self.held.get(&id).is_some() || self.waiting_payloads.contains(&id);
            if conflict.is_some() || kept_already {
                self.unchecked.remove(&id);
                self.forget_envelope_if_unused(&id);
                if let Some(conflict) = conflict
                    && !kept_already
                {
                    self.settle(id, Fate::Refused(conflict));
                }
                continue;
            }
            let payload_for_proof = unchecked.payload.clone();
            let looked = self
                .first_look(
                    unchecked.payload,
                    unchecked.route,
                    unchecked.seen,
                    unchecked.is_for_pool,
                )
                .await;
            match looked {
                Ok(checked) => {
                    self.unchecked.remove(&id);
                    match self.place(checked, commit).await {
                        Ok(accepted) => self.settle(id, Fate::Accepted(accepted)),
                        Err(refused) => {
                            self.forget_envelope_if_unused(&id);
                            info!("Forgot payload {id} after its check: {refused}");
                            self.settle(id, Fate::Refused(refused));
                        }
                    }
                }
                Err(Refused::NoVerdict { reason, .. }) => {
                    if let Some(unchecked) = self.unchecked.get_mut(&id) {
                        unchecked.tries += 1;
                    }
                    debug!("Still no verdict on payload {id}: {reason}");
                    self.looks_due = true;
                    return;
                }
                Err(refused) => {
                    self.unchecked.remove(&id);
                    self.forget_envelope_if_unused(&id);
                    let refused = self.settle_lost_race(&payload_for_proof, refused).await;
                    info!("Payload {id} refused after waiting for a verdict: {refused}");
                    self.settle(id, Fate::Refused(refused));
                }
            }
        }
    }

    /// Stop keeping the waiting payload `id`.
    fn forget_waiting(&mut self, id: &Txid) {
        self.waiting_payloads.remove(id);
        self.forget_envelope_if_unused(id);
        self.settle(*id, Fate::Gone);
    }

    /// The first of `payload`'s coins that is spent: the node does not have
    /// it, and it does not come back with a payload kept here.
    async fn spent_coin(&self, payload: &Payload) -> Option<OutPoint> {
        for coin in payload.external_inputs() {
            let is_gone = matches!(self.node.coin(coin).await, Ok(None));
            if is_gone && !self.keeps_transaction_of(&coin) {
                return Some(coin);
            }
        }
        None
    }

    /// Send the latest template with the held payloads in it, once a
    /// proposal of the whole block passes. A payload the template's own
    /// transactions conflict with is dropped; a payload that fails is found
    /// by checking each alone, and dropped. When none fails alone, the one
    /// that was tried runs too many SigChecks beside the others: it waits
    /// for a block with more of them left. Returns false once the notifier
    /// has stopped.
    async fn fill_and_publish(&mut self) -> bool {
        for _ in 0..MAX_REFILLS {
            // A newer template came while the node checked: fill that one.
            if self.waiting.is_some() {
                return !self.stopped;
            }
            let Some(plain) = self.latest.clone() else {
                return true;
            };
            if self.held.is_empty() {
                return true;
            }
            let Some(filled) = with_payloads(&plain, &self.ready(), self.room()) else {
                return true;
            };
            if !filled.conflicting.is_empty() {
                let mut removed = Vec::new();
                for id in &filled.conflicting {
                    if let Some(payload) = self.held.remove(id) {
                        info!(
                            "Dropped held payload {id}: the node's template holds a public spend of its coins"
                        );
                        removed.push(payload);
                    }
                }
                if !self.after_removal(&removed).await {
                    return false;
                }
                let spends = self.template_spends();
                let coins: HashSet<OutPoint> = removed
                    .iter()
                    .flat_map(|held| held.payload.spends())
                    .filter(|coin| spends.contains_key(coin))
                    .collect();
                self.remember_spent(removed, &coins);
                self.tell_beaten().await;
                continue;
            }
            let is_out = self.filled.as_ref().is_some_and(|(template, included)| {
                Arc::ptr_eq(template, &plain) && *included == filled.included
            });
            if filled.included.is_empty() || is_out {
                return true;
            }
            let is_checked = self
                .checked
                .as_ref()
                .is_some_and(|checked| checked.covers(&plain, &filled));
            if !is_checked {
                match self.check_whole_block(&filled.template).await {
                    Verdict::Valid(_) => {
                        self.checked = Some(Checked {
                            parent: plain.previousblockhash.clone(),
                            included: filled.included.clone(),
                            sig_checks_left: filled.sig_checks_left,
                        });
                    }
                    Verdict::Invalid(reason) => {
                        if filled.tried.is_none() {
                            warn!("A template with held payloads is invalid: {reason}");
                        }
                        match self.drop_failing(&plain, &filled.included).await {
                            Failing::Dropped => {}
                            Failing::None => {
                                let Some((id, left)) = filled.tried else {
                                    return true;
                                };
                                info!(
                                    "Payload {id} waits: it runs more than the {left} SigChecks a block had left for it"
                                );
                                self.held.did_not_fit(&id, left);
                            }
                            Failing::Unknown => return !self.stopped,
                        }
                        continue;
                    }
                    Verdict::NoVerdict(reason) => {
                        debug!("No verdict on a template with held payloads: {reason}");
                        return true;
                    }
                    Verdict::TooSlow => {
                        warn!(
                            "No verdict on a template with held payloads within {} seconds",
                            WHOLE_BLOCK_TIMEOUT.as_secs()
                        );
                        self.rest_after(WHOLE_BLOCK_TIMEOUT);
                        return !self.stopped;
                    }
                }
            }
            let still_latest = self
                .latest
                .as_ref()
                .is_some_and(|latest| Arc::ptr_eq(latest, &plain));
            if self.waiting.is_some() || !still_latest {
                return !self.stopped;
            }
            return self.send_filled(&plain, filled).await;
        }
        true
    }

    /// The held payloads a template can take now, by priority.
    fn ready(&self) -> Vec<&HeldPayload> {
        let mut ready = self.held.by_priority();
        ready.retain(|held| self.confirmed.contains(&held.payload.id()));
        ready
    }

    /// The room of the next template, with that of the pool's coinbase.
    fn room(&self) -> Room {
        Room {
            coinbase: self.settings.coinbase_size.get(),
            ..self.settings.room
        }
    }

    /// `plain` with the held payloads in it, if the last check stands for it
    /// already.
    fn checked_already(&self, plain: &BlockTemplate) -> Option<Filled> {
        let checked = self.checked.as_ref()?;
        let filled = with_payloads(plain, &self.ready(), self.room())?;
        (filled.conflicting.is_empty() && checked.covers(plain, &filled)).then_some(filled)
    }

    /// Send the template of `filled`, made from `plain`. Its payloads count as
    /// in work from here on, also while the notifier lets the template wait for
    /// the next job. Returns false once the notifier has stopped.
    async fn send_filled(&mut self, plain: &Arc<BlockTemplate>, filled: Filled) -> bool {
        self.in_work.extend(filled.included.iter().copied());
        self.filled = Some((Arc::clone(plain), filled.included));
        self.output
            .send(NotifyCmd::SendToAll {
                template: Arc::new(filled.template),
            })
            .await
            .is_ok()
    }

    /// Ask for no check for a while, after one took `lost` and gave no
    /// answer.
    fn rest_after(&mut self, lost: Duration) {
        let rest = Duration::from_secs(REST_FACTOR * lost.as_secs());
        self.rest_until = Instant::now() + rest;
    }

    /// The verdict on anything while the node is asked for no check.
    fn no_verdict_yet(&self) -> Option<Verdict> {
        (Instant::now() < self.rest_until).then(|| {
            Verdict::NoVerdict("the node gave the last check no answer in time".to_string())
        })
    }

    /// Ask the node to check `block`, which may take `within`. When it gives
    /// no answer, it is asked for no other check for a while.
    async fn propose(&mut self, block: &Block, within: Duration) -> Verdict {
        if let Some(verdict) = self.no_verdict_yet() {
            return verdict;
        }
        let asked = Instant::now();
        let verdict = self.run_check(block, within).await;
        if matches!(verdict, Verdict::NoVerdict(_)) {
            self.rest_after(asked.elapsed());
        }
        verdict
    }

    /// Have the node check `block`. Every template the relay sends meanwhile
    /// is passed on plain at once, so miners never wait on a check; the
    /// newest is filled once the check ends.
    async fn run_check(&mut self, block: &Block, within: Duration) -> Verdict {
        let node = Arc::clone(&self.node);
        let check = node.propose(block, within);
        tokio::pin!(check);
        loop {
            let Some(input) = self.input.as_mut() else {
                return check.await;
            };
            let command = tokio::select! {
                verdict = &mut check => return verdict,
                command = input.recv() => command,
            };
            match command {
                Some(command) => self.pass_on(command).await,
                None => {
                    self.input = None;
                    self.stopped = true;
                }
            }
        }
    }

    /// Pass on `command`, which came from the relay while a proposal ran.
    async fn pass_on(&mut self, command: NotifyCmd) {
        let sent = match command {
            NotifyCmd::SendToAll { template } => {
                self.waiting = Some(Arc::clone(&template));
                NotifyCmd::SendToAll { template }
            }
            NotifyCmd::Withdraw => {
                self.waiting = None;
                self.latest = None;
                self.in_work.clear();
                self.checked = None;
                self.tell_tip();
                NotifyCmd::Withdraw
            }
            other => other,
        };
        if self.output.send(sent).await.is_err() {
            self.stopped = true;
        }
    }

    /// A proposal of `template` as a whole, its coinbase claiming the
    /// template's whole coinbase value: the subsidy and every fee it lists.
    async fn check_whole_block(&mut self, template: &BlockTemplate) -> Verdict {
        if let Some(verdict) = self.no_verdict_yet() {
            return verdict;
        }
        let transactions = match template.decode_transactions() {
            Ok(transactions) => transactions,
            Err(error) => return Verdict::NoVerdict(error.to_string()),
        };
        match proposal_block(template, transactions, template.coinbasevalue) {
            Ok(block) => self.propose(&block, WHOLE_BLOCK_TIMEOUT).await,
            Err(error) => Verdict::NoVerdict(error.to_string()),
        }
    }

    /// Check each of `included` alone on `plain`'s parent and drop those
    /// the node finds invalid.
    async fn drop_failing(&mut self, plain: &BlockTemplate, included: &[Txid]) -> Failing {
        let mut removed = Vec::new();
        let mut found = Failing::None;
        for id in included {
            let Some(held) = self
                .held
                .by_priority()
                .into_iter()
                .find(|held| held.payload.id() == *id)
            else {
                continue;
            };
            let claim = plain.subsidy().saturating_add(held.fee);
            let Ok(block) = proposal_block(plain, held.payload.transactions().to_vec(), claim)
            else {
                continue;
            };
            match self.propose(&block, PROPOSAL_TIMEOUT).await {
                Verdict::Valid(_) => {}
                Verdict::Invalid(reason) => {
                    if let Some(payload) = self.held.remove(id) {
                        info!("Dropped held payload {id}: {reason}");
                        self.settle(*id, Fate::Gone);
                        removed.push(payload);
                    }
                }
                Verdict::NoVerdict(_) => found = Failing::Unknown,
                Verdict::TooSlow => {
                    self.rest_after(PROPOSAL_TIMEOUT);
                    found = Failing::Unknown;
                }
            }
        }
        if !removed.is_empty() {
            found = Failing::Dropped;
        }
        self.after_removal(&removed).await;
        found
    }
}

/// What the checks of a block's payloads, each alone, found.
enum Failing {
    /// Some fail, and were dropped.
    Dropped,
    /// None fails.
    None,
    /// The node gave no verdict on some, and none of the others fails.
    Unknown,
}

/// The refusal of a payload that pays `fee`, less than `claim` says.
fn false_fee(claim: &Claim, fee: u64) -> Refused {
    Refused::FalseClaim(format!(
        "the note claims a fee of {} sat, the payload pays {fee}",
        claim.fee
    ))
}

/// How long the block of a template whose `mintime` is `mintime` takes on
/// `network`. `mintime` is the parent's median time past plus one, which
/// sets the block's interval (CHIP-2025-03), so a switch set by time, such
/// as mainnet's, counts before any block is pinned to it.
fn block_interval(network: BitcoinCashNetwork, mintime: u32) -> Duration {
    let median_time_past = i64::from(mintime) - 1;
    let ticks = TickSchedule::for_network(network).interval_reached(median_time_past);
    Duration::from_secs(u64::try_from(ticks).unwrap_or(600).max(1))
}

/// Run the service between `input`, the relay's templates, and `output`,
/// the notifier, taking `commands` from its handles, sending double-spend
/// proofs to `proofs` and what becomes of payloads to `news`, until the
/// relay or the notifier stops.
pub async fn run_out_of_band(
    node: Arc<dyn OutOfBandNode>,
    settings: OutOfBandSettings,
    input: NotifyReceiver,
    output: NotifySender,
    mut commands: mpsc::Receiver<OutOfBandCmd>,
    proofs: Option<mpsc::Sender<DoubleSpendProof>>,
    news: Option<News>,
) {
    /// What the service's loop waits for.
    enum Event {
        Template(Option<NotifyCmd>),
        Command(Option<OutOfBandCmd>),
    }

    let mut service = OutOfBand::new(node, settings, output);
    service.input = Some(input);
    if let Some(proofs) = proofs {
        service.send_proofs_to(proofs);
    }
    if let Some(news) = news {
        service.send_news_to(news);
    }
    let mut taking_commands = true;
    loop {
        if service.stopped {
            return;
        }
        if let Some(template) = service.waiting.take() {
            if !service.on_template(template, true).await {
                return;
            }
            continue;
        }
        let Some(input) = service.input.as_mut() else {
            return;
        };
        let event = tokio::select! {
            command = input.recv() => Event::Template(command),
            command = commands.recv(), if taking_commands => Event::Command(command),
        };
        let listening = match event {
            Event::Template(Some(command)) => service.on_template_command(command).await,
            Event::Template(None) => false,
            Event::Command(Some(command)) => service.on_command(command).await,
            Event::Command(None) => {
                taking_commands = false;
                true
            }
        };
        if !listening {
            return;
        }
    }
}

#[cfg(test)]
mod tests;
