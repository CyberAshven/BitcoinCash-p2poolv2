// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What this node knows of the pool's notes and envelopes, and what to do
//! about each: the rules of [`crate::out_of_band::notes`], with no I/O.
//!
//! Events go in through the `on_` functions and [`NoteBook::advance`]; what
//! to do comes out of [`NoteBook::take_actions`].
//!
//! A payload goes through [`Stage`]s: announced and queued, asked for,
//! fetched chunk by chunk from the first peer that sends some, checked by the
//! service, then live: offered to the pool until it is mined, spent or
//! expired.
//!
//! Who pays when something fails:
//!
//! - A peer whose bytes are not the payload it announced, or whose note has
//!   a bad signature, is not listened to for [`SHUN_SPAN`]. An honest node
//!   announces only what it holds and checked. Three payloads in a row left
//!   undelivered do the same. The share chain's own messages with that peer
//!   go on.
//! - A key that signed a false claim (the bytes are no valid transaction, are
//!   not the size the note says, or pay less) is paused for a week.
//! - Any other failure that made this node work for nothing uses one of the
//!   key's allowance ([`Ledger`]): a lost race, a payload that is public
//!   already, a rule or a bar this node applies, and a payload no peer
//!   delivers.
//! - A peer that has the payload no longer costs nobody: asking for a payload
//!   takes none of the room to fetch one, so its answer holds up nothing.
//!
//! A failure that may be a peer's or this node's own gets a second chance
//! before the key pays ([`Doubt`]): another peer may deliver the payload, and
//! the next block may confirm a coin this node does not know yet, bring the
//! height a transaction waits for, or show that what was public already was
//! mined after its note came. Whoever handed the payload in here hears of the
//! first look and does not wait for the second.
//!
//! Why a payload was given up is remembered for a while ([`NoteBook::look`]),
//! for whoever handed it in and asks later.
//!
//! One payload may be announced by the notes of several keys and by the
//! commit of an envelope. Each is judged by itself ([`Barred`]). The envelope
//! goes first, since its bytes are late after the next block, and a live
//! payload whose first announcement ends goes on with the next.
//!
//! A peer may also ask this node to announce a payload with its own key, and
//! so may a visitor of its page ([`relay`]). This node may ask a peer the same
//! ([`private`]).

use crate::config::BitcoinCashNetwork;
use crate::node::messages::out_of_band::{MAX_NOTES_PER_MESSAGE, OutOfBandMessage};
use crate::out_of_band::bar::{BarSettings, PoolBar, Route};
use crate::out_of_band::envelope::{Commit, EnvelopeSettings, MAX_EXPIRY_AHEAD};
use crate::out_of_band::ledger::{Allowance, Ledger};
use crate::out_of_band::note::{Claim, KeyHash, Purpose, SignedClaim};
use crate::out_of_band::notes::{Announce, KeyStatus, NotesStatus, Submitted};
use crate::out_of_band::offer::{Offer, SignedOffer};
use crate::out_of_band::payload::{BytesError, MIN_TRANSACTION_SIZE, Payload};
use crate::out_of_band::service::{Accepted, Fate, Refused, Settled, Tip};
use crate::out_of_band::shelf::{CHUNK_BYTES, Chunk, Shelf};
use crate::out_of_band::work::ShareWork;
use crate::shares::bch_trade::TradeKey;
use crate::utils::token_bucket::TokenBucket;
use bitcoin::{BlockHash, Txid};
use libp2p::PeerId;
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::hash::Hash;
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::time::Instant;
use tracing::{debug, info, warn};

mod private;
mod relay;

use private::{Against, Errands};
use relay::{MAX_VISITORS, Relay, Relaying};

/// Payloads announced by notes that are fetched, or wait for their check,
/// at one time.
pub const MAX_NOTE_FETCHES: usize = 4;

/// The same for envelopes, whose bytes are late after the next block: they
/// have room of their own, which no slow note takes up.
pub const MAX_ENVELOPE_FETCHES: usize = 16;

/// The same for payloads whose sender pays this node to announce them.
const MAX_PAID_FETCHES: usize = 1;

/// Peers asked for the first bytes of one payload at one time. The first
/// that sends some serves the rest.
const MAX_ASKED: usize = 3;

/// How long one of them has before the next is asked as well.
const ASK_NEXT: Duration = Duration::from_secs(3);

/// Notes waiting to be fetched, highest claimed fee first.
pub const MAX_QUEUED_NOTES: usize = 256;

/// Notes for one payload by different keys: a false claim of one key does
/// not keep out the payload another key announced truly.
const MAX_WANTS: usize = 5;

/// Payload ids kept from one peer before this node has the block that holds
/// their commits.
const MAX_EARLY_IDS: usize = MAX_NOTES_PER_MESSAGE;

/// Note signatures checked for one peer at once: twice what it sends when
/// it joins.
const SIGNATURE_BURST: u64 = 2 * MAX_NOTES_PER_MESSAGE as u64;

/// Note signatures checked for one peer in a second after that. An honest
/// peer sends one note for each payload it had checked itself.
const SIGNATURES_PER_SECOND: u64 = 10;

/// Refused payloads remembered, so none is fetched twice, and as many
/// reasons for whoever asks.
const MAX_REFUSED: usize = 10_000;

/// How long a peer has for one chunk: a request's ten seconds, and some.
pub const CHUNK_DEADLINE: Duration = Duration::from_secs(15);

/// How long a peer has for a whole payload, before what its size adds.
const FETCH_DEADLINE: Duration = Duration::from_secs(60);

/// What a payload's size adds to that: a second for each 32 KiB, which Tor
/// and I2P keep up with.
const FETCH_BYTES_PER_SECOND: u64 = 32 * 1024;

/// How long a payload that no peer delivered waits for another peer to
/// announce it. A node that took it tells every peer, once it has fetched
/// and checked it itself.
const SOURCE_WAIT: Duration = Duration::from_secs(120);

/// Payloads in a row a peer leaves undelivered before it is at fault.
const MAX_STALLS: u32 = 3;

/// How long a peer at fault is not listened to.
pub const SHUN_SPAN: Duration = Duration::from_secs(24 * 60 * 60);

/// Peers at fault remembered.
const MAX_SHUNNED: usize = 1_000;

/// How often one peer is asked for the notes it holds: a note missed while
/// a peer was away, or before this node knew who has work, comes this way.
pub const ASK_EVERY: Duration = Duration::from_secs(10 * 60);

/// Keys without work whose announcements this node remembers, to ask their
/// peer for its notes once more when the next count gives the key work. As
/// many as one peer sends notes in one message.
const MAX_WORKLESS_KEYS: usize = MAX_NOTES_PER_MESSAGE;

/// How many blocks ahead this node signs its own notes: ten fewer than
/// others take, since their tip may be behind this node's.
pub const OWN_NOTE_BLOCKS: u32 = MAX_EXPIRY_AHEAD - 10;

/// Why a node that has no share key signs nothing.
const NO_KEY: &str = "this node has no relayer key ([out_of_band] relayer_key_path)";

/// Why no key has any work yet.
const NOT_COUNTED: &str = "this node has not counted the shares of the last week yet";

/// Why a payload that lost a race is given up.
const SPENT_FIRST: &str = "a coin it spends was spent first";

/// The settings of the note book.
#[derive(Debug, Clone)]
pub struct NotesSettings {
    /// The share chain's genesis hash, which every claim is signed under.
    pub genesis: BlockHash,
    /// The bar a note's claimed fee is held against before its payload is
    /// fetched.
    pub bar: BarSettings,
    /// What this node asks of envelopes.
    pub envelope: EnvelopeSettings,
    /// The largest payload the service can hold.
    pub max_payload_bytes: u64,
    /// What this node does for others with its key, if it has one.
    pub offer: Offer,
    /// The network, for the addresses in the status.
    pub network: BitcoinCashNetwork,
}

/// What to do next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Send a message to a peer.
    Send(PeerId, OutOfBandMessage),
    /// Have the service check a payload, `after` a while.
    Check {
        payload: Payload,
        route: Route,
        claim: Option<Claim>,
        /// Whether it pays what the whole pool asks, since this node is to
        /// announce it for whoever handed it in.
        is_for_pool: bool,
        after: Duration,
    },
    /// Have the service work out what a payload pays, without holding it.
    Quote(Payload),
}

/// Why this node wants a payload, or offers one.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Want {
    /// The operator sent it, to announce with this node's own key.
    Own,
    /// The operator sent it with a note signed elsewhere.
    Given(SignedClaim),
    /// A peer sent this note for it.
    Note(SignedClaim),
    /// A peer, or a visitor of this node's page, asked this node to announce
    /// it.
    Relay(Relay),
    /// A commit in the newest block names it.
    Envelope(Commit),
}

impl Want {
    /// How the service prices the payload.
    fn route(&self) -> Route {
        match self {
            Self::Own | Self::Given(_) => Route::Local,
            Self::Note(_) | Self::Relay(_) => Route::Note,
            Self::Envelope(_) => Route::Envelope,
        }
    }

    /// The note a peer sent.
    fn peer_note(&self) -> Option<&SignedClaim> {
        match self {
            Self::Note(note) => Some(note),
            _ => None,
        }
    }

    /// What a peer says of it, with a note or a request.
    fn peer_claim(&self) -> Option<&Claim> {
        match self {
            Self::Note(note) => Some(&note.claim),
            Self::Relay(relay) => Some(&relay.claim),
            _ => None,
        }
    }

    /// The key that answers for what a peer says of it.
    fn peer_key(&self) -> Option<KeyHash> {
        match self {
            Self::Note(note) => Some(note.key_hash()),
            Self::Relay(relay) => relay.key,
            _ => None,
        }
    }

    /// Whether a visitor of this node's page handed it in, to announce with
    /// this node's own key.
    fn is_visitors(&self) -> bool {
        matches!(self, Self::Relay(relay) if relay.peer.is_none())
    }

    /// Whether a peer sent a note or a request for it.
    fn is_of_peer(&self) -> bool {
        self.peer_claim().is_some() && !self.is_visitors()
    }

    /// The size it gives the payload.
    fn size(&self) -> Option<u32> {
        match self {
            Self::Own => None,
            Self::Given(note) | Self::Note(note) => Some(note.claim.size),
            Self::Relay(relay) => Some(relay.claim.size),
            Self::Envelope(commit) => Some(commit.note.size),
        }
    }

    /// What is worked on first: envelopes by the amount burned, since their
    /// bytes are late after the next block, then what a share key answers
    /// for by claimed fee, then paid requests as they come, since nothing
    /// stands behind what those claim.
    fn rank(&self) -> (u8, Reverse<u64>) {
        match self {
            Self::Own | Self::Given(_) => (0, Reverse(0)),
            Self::Envelope(commit) => (1, Reverse(commit.burned)),
            Self::Note(note) => (2, Reverse(note.claim.fee)),
            // It claims no fee, and someone waits for the answer.
            Self::Relay(relay) if relay.lane() == Lane::Miner => (2, Reverse(u64::MAX)),
            Self::Relay(relay) if relay.key.is_some() => (2, Reverse(relay.claim.fee)),
            Self::Relay(_) => (3, Reverse(0)),
        }
    }

    /// The room it is fetched in.
    fn lane(&self) -> Lane {
        match self {
            Self::Envelope(_) => Lane::Envelope,
            Self::Relay(relay) => relay.lane(),
            _ => Lane::Note,
        }
    }
}

/// The room a payload is fetched in, or waits for its check in. Each kind has
/// its own, which no slow payload of another takes up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Lane {
    Note,
    Envelope,
    /// A peer's that pays this node.
    Paid,
    /// A visitor's whose share key vouches for it: its bytes came with it.
    Miner,
    /// A visitor's that pays this node: its bytes came with it.
    Visitor,
}

/// How many kinds there are.
const LANES: usize = Lane::Visitor as usize + 1;

impl Lane {
    /// Payloads fetched in it, or waiting for their check, at one time.
    fn room(self) -> usize {
        match self {
            Self::Note => MAX_NOTE_FETCHES,
            Self::Envelope => MAX_ENVELOPE_FETCHES,
            Self::Paid => MAX_PAID_FETCHES,
            Self::Miner | Self::Visitor => MAX_VISITORS,
        }
    }
}

/// Which announcements of a payload are refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Barred {
    /// All of them: it needs no miner, or can have none.
    All,
    /// Every note, and every request for one. An envelope asks for more, and
    /// may win a coin that a note cannot.
    Notes,
    /// Those that give it this size: what has it is no payload.
    Size(u32),
    /// Those of one key, which claimed what is not true of it.
    Key(KeyHash),
    /// Its envelope, until the next block: another commit gets its own look.
    Envelope,
    /// The peers' requests to announce it for pay, which no key answers for.
    Paid,
    /// What a visitor signed with this key, up to the height it was signed
    /// for: one voucher buys one look, whoever hands it in.
    Voucher(KeyHash),
}

impl Barred {
    fn covers(self, want: &Want) -> bool {
        match self {
            Self::All => true,
            Self::Notes => !matches!(want, Want::Envelope(_)),
            Self::Size(size) => want.size() == Some(size),
            Self::Key(key) => want.peer_key() == Some(key),
            Self::Envelope => matches!(want, Want::Envelope(_)),
            Self::Paid => want.lane() == Lane::Paid,
            Self::Voucher(key) => want.is_visitors() && want.peer_key() == Some(key),
        }
    }
}

/// A peer that serves a payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Source {
    peer: PeerId,
    /// The payload's size by the note this peer sent: notes may differ, and
    /// a peer answers for its own. `None` for one that sent the id alone.
    size: Option<u32>,
    /// Whether it asked this node to announce the payload and has not seen
    /// it announced.
    asks: bool,
}

/// Something went wrong with a payload that may not be its key's doing. The
/// key pays only if the payload is not taken after all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Doubt {
    /// No peer delivered it. Another may announce it until then.
    Undelivered { until: Instant },
    /// It was refused, and the peer that took it may be a block ahead: a
    /// coin it spends may confirm in that block, or a transaction in it wait
    /// for its height. So it is checked once more when the next block is at
    /// this height.
    TooEarly { next_height: u32 },
}

/// A payload being fetched, whose first bytes are here.
#[derive(Debug)]
struct Fetch {
    peer: PeerId,
    /// The size of the whole payload.
    size: u32,
    bytes: Vec<u8>,
    /// When the rest was first asked for.
    started: Instant,
    /// When the chunk under way was asked for; `None` while the rest waits
    /// for room.
    asked: Option<Instant>,
}

impl Fetch {
    /// Whether the peer is too slow: with this chunk, or with the whole.
    fn is_late(&self, now: Instant) -> bool {
        self.asked.is_some_and(|asked| {
            now.duration_since(asked) >= CHUNK_DEADLINE
                || now.duration_since(self.started) >= FETCH_DEADLINE + time_to_send(self.size)
        })
    }
}

/// How long `size` bytes may take on their way.
fn time_to_send(size: u32) -> Duration {
    Duration::from_secs(u64::from(size).div_ceil(FETCH_BYTES_PER_SECOND))
}

/// How far a payload has come.
#[derive(Debug)]
enum Stage {
    /// Waiting to be asked for.
    Queued,
    /// These peers were asked for its first bytes, each at that time.
    Asked(Vec<(PeerId, Instant)>),
    /// Its bytes are coming.
    Fetching(Fetch),
    /// Its bytes are here, waiting for the service's check.
    Fetched(Payload),
    /// The service is checking it.
    Checking(Payload),
    /// The service has no verdict yet and checks it again.
    Unsettled(Payload),
    /// The service took it, and it is on the shelf.
    Live(Accepted),
}

/// Where the answer to a submission goes.
type Reply = oneshot::Sender<Result<Submitted, Refused>>;

/// A payload's place in the order of work, lowest first: what its first want
/// comes to ([`Want::rank`]), then its arrival.
type Rank = (u8, Reverse<u64>, u64);

/// A payload this node wants, checks or offers.
#[derive(Debug)]
struct Entry {
    /// Why, first come first. The first one is worked on.
    wants: VecDeque<Want>,
    /// Its place in the order of arrival.
    seen: u64,
    /// The height of the next block when it arrived.
    came_at: u32,
    /// The peers that serve it.
    sources: Vec<Source>,
    stage: Stage,
    /// The key whose allowance the work is held against, from the first
    /// fetch until the payload is taken or given up.
    begun: Option<KeyHash>,
    /// What went wrong so far.
    doubt: Option<Doubt>,
    /// Who handed it to this node and waits for the outcome.
    replies: Vec<Reply>,
}

impl Entry {
    fn add_source(&mut self, source: Source) {
        match self
            .sources
            .iter_mut()
            .find(|known| known.peer == source.peer)
        {
            Some(known) => {
                known.size = known.size.or(source.size);
                known.asks &= source.asks;
            }
            None => self.sources.push(source),
        }
    }

    /// Add `want`, to be worked on before those of a later class
    /// ([`Want::rank`]). A check under way is for the first of them.
    fn add_want(&mut self, want: Want) {
        let judged = usize::from(matches!(
            self.stage,
            Stage::Checking(_) | Stage::Unsettled(_)
        ));
        let class = want.rank().0;
        let place = self
            .wants
            .iter()
            .enumerate()
            .skip(judged)
            .find(|(_, known)| known.rank().0 > class)
            .map_or(self.wants.len(), |(place, _)| place);
        self.wants.insert(place, want);
    }

    /// Whether one more key may answer for it: `key` does not yet, and there
    /// is room. A key's first claim is the one it is held to.
    fn has_room_for(&self, key: &KeyHash) -> bool {
        let keys: Vec<KeyHash> = self.wants.iter().filter_map(Want::peer_key).collect();
        keys.len() < MAX_WANTS && !keys.contains(key)
    }

    fn is_served_by(&self, peer: PeerId) -> bool {
        self.sources.iter().any(|source| source.peer == peer)
    }

    /// The room it is fetched in.
    fn lane(&self) -> Lane {
        self.wants.front().map_or(Lane::Note, Want::lane)
    }

    /// Whether it is worked on as an envelope's payload.
    fn is_envelope(&self) -> bool {
        self.lane() == Lane::Envelope
    }

    /// Whether the peer was asked for its first bytes.
    fn is_asked_of(&self, peer: PeerId) -> bool {
        matches!(&self.stage, Stage::Asked(asked) if asked.iter().any(|(asked, _)| *asked == peer))
    }

    /// Whether its bytes are coming from `peer`.
    fn is_fetched_from(&self, peer: PeerId) -> bool {
        matches!(&self.stage, Stage::Fetching(fetch) if fetch.peer == peer)
    }

    /// Whether it waits for another look, with the next block at
    /// `next_height`. An envelope is late then, so it does not wait with a
    /// note that came too early.
    fn is_early(&self, next_height: u32) -> bool {
        matches!(self.doubt, Some(Doubt::TooEarly { next_height: at }) if next_height < at)
            && !self.is_envelope()
    }

    /// Whether another peer may be asked for its first bytes at `now`, with
    /// the next block at `next_height`.
    fn may_ask(&self, next_height: u32, now: Instant) -> bool {
        match &self.stage {
            Stage::Queued => !self.is_early(next_height),
            Stage::Asked(asked) => {
                asked.len() < MAX_ASKED
                    && asked
                        .iter()
                        .all(|(_, at)| now.duration_since(*at) >= ASK_NEXT)
            }
            _ => false,
        }
    }

    /// Whether no peer serves it any more, nor may another announce it yet.
    fn is_given_up(&self, now: Instant) -> bool {
        let is_waiting = matches!(self.doubt, Some(Doubt::Undelivered { until }) if now < until);
        matches!(self.stage, Stage::Queued) && self.sources.is_empty() && !is_waiting
    }

    /// The peers that have not answered in time, at `now`.
    fn late_peers(&self, now: Instant) -> Vec<PeerId> {
        match &self.stage {
            Stage::Asked(asked) => asked
                .iter()
                .filter(|(_, at)| now.duration_since(*at) >= CHUNK_DEADLINE)
                .map(|(peer, _)| *peer)
                .collect(),
            Stage::Fetching(fetch) if fetch.is_late(now) => vec![fetch.peer],
            _ => Vec::new(),
        }
    }

    /// Whether the rest of it waits for room.
    fn is_paused(&self) -> bool {
        matches!(&self.stage, Stage::Fetching(fetch) if fetch.asked.is_none())
    }

    /// Whether a peer is sending the rest of it.
    fn is_coming(&self) -> bool {
        matches!(&self.stage, Stage::Fetching(fetch) if fetch.asked.is_some())
    }

    /// Whether all its bytes are here.
    fn is_here(&self) -> bool {
        !matches!(
            self.stage,
            Stage::Queued | Stage::Asked(_) | Stage::Fetching(_)
        )
    }

    /// Whether the service has yet to judge it, its bytes being here, with
    /// the next block at `next_height`. The operator's own takes no room.
    fn is_to_check(&self, next_height: u32) -> bool {
        matches!(self.stage, Stage::Fetched(_) | Stage::Checking(_))
            && !matches!(self.wants.front(), Some(Want::Own | Want::Given(_)))
            && !self.is_early(next_height)
    }

    /// Its place in the order of work.
    fn rank(&self) -> Rank {
        let (class, value) = self.wants.front().map_or((u8::MAX, Reverse(0)), Want::rank);
        (class, value, self.seen)
    }

    /// What to say to whoever asks about it, with the next block at
    /// `next_height`.
    fn report(&self, next_height: u32) -> Result<Submitted, Refused> {
        let reason = match &self.stage {
            Stage::Live(accepted) => return Ok(Submitted::announced(accepted.clone())),
            Stage::Unsettled(_) => "it waits for the node's verdict already",
            _ if self.is_early(next_height) => "this node looks at it again after the next block",
            Stage::Fetched(_) | Stage::Checking(_) => "it waits for its check",
            Stage::Queued | Stage::Asked(_) | Stage::Fetching(_) => {
                "the pool told this node of it, and a peer is to send it"
            }
        };
        Err(Refused::NoVerdict {
            reason: reason.to_string(),
            kept: self.is_here(),
        })
    }

    fn answer(&mut self, outcome: &Result<Submitted, Refused>) {
        for reply in self.replies.drain(..) {
            // Whoever asked may have gone.
            let _ = reply.send(outcome.clone());
        }
    }
}

/// A peer that takes these messages.
#[derive(Debug, Clone)]
struct Peer {
    joined: Instant,
    /// Whether this node dialed it, rather than the other way round. Anyone
    /// can dial this node, any number of times.
    is_dialed: bool,
    /// What it does for others, and with which key.
    offer: Option<SignedOffer>,
    /// Payloads it left undelivered since the last it delivered.
    stalls: u32,
    /// Payloads it had announced and no longer had, since then.
    misses: u32,
    /// When it was last asked for its notes.
    asked: Option<Instant>,
    /// The signatures that may be checked for it.
    signatures: TokenBucket,
}

impl Peer {
    fn new(is_dialed: bool, now: Instant) -> Self {
        Self {
            joined: now,
            is_dialed,
            offer: None,
            stalls: 0,
            misses: 0,
            asked: None,
            signatures: TokenBucket::full(SIGNATURES_PER_SECOND, SIGNATURE_BURST, 0),
        }
    }

    /// Whether the signature of one more of its notes may be checked.
    fn may_check(&mut self, now: Instant) -> bool {
        let millis = now.duration_since(self.joined).as_millis();
        self.signatures
            .try_take(u64::try_from(millis).unwrap_or(u64::MAX))
    }
}

/// The pool's notes and envelopes as this node knows them.
pub struct NoteBook {
    settings: NotesSettings,
    /// The key this node signs its own notes with.
    key: Option<TradeKey>,
    /// This node's offer to its peers, once it knows its peer id.
    offer: Option<SignedOffer>,
    shelf: Shelf,
    tip: Option<Tip>,
    /// The commits of the newest block, by what each names.
    commits: BTreeMap<(Txid, u32), Commit>,
    work: ShareWork,
    ledger: Ledger,
    peers: HashMap<PeerId, Peer>,
    /// Peers not listened to, until when.
    shunned: HashMap<PeerId, Instant>,
    entries: HashMap<Txid, Entry>,
    /// Payloads not to fetch, for whom, and the last height that holds for.
    refused: HashMap<(Txid, Barred), u32>,
    /// What to say of payloads that are no longer offered here, and the last
    /// height that is remembered for: why one was given up, or that this node
    /// still keeps it.
    outcomes: HashMap<Txid, (Result<Submitted, Refused>, u32)>,
    /// The ids each peer sent that no known commit names yet.
    early: HashMap<PeerId, Vec<Txid>>,
    /// The first peer to ask again about each key whose note came before
    /// its work was counted, one entry for each key.
    workless: VecDeque<(KeyHash, PeerId)>,
    arrivals: u64,
    /// The announced payload the service is checking.
    checking: Option<Txid>,
    /// When a peer was last asked for its notes.
    asked: Option<Instant>,
    /// What others asked this node to announce.
    relaying: Relaying,
    /// What this node asks others to announce.
    errands: Errands,
    actions: Vec<Action>,
}

impl NoteBook {
    /// An empty book, which offers its payloads on `shelf` and signs its own
    /// notes with `key`, if it has one, for work counted under `work`.
    pub fn new(
        settings: NotesSettings,
        key: Option<TradeKey>,
        shelf: Shelf,
        work: ShareWork,
    ) -> Self {
        let errands = Errands::new(key.as_ref(), settings.genesis);
        Self {
            settings,
            key,
            offer: None,
            shelf,
            tip: None,
            commits: BTreeMap::new(),
            work,
            ledger: Ledger::default(),
            peers: HashMap::new(),
            shunned: HashMap::new(),
            entries: HashMap::new(),
            refused: HashMap::new(),
            outcomes: HashMap::new(),
            early: HashMap::new(),
            workless: VecDeque::with_capacity(MAX_WORKLESS_KEYS),
            arrivals: 0,
            checking: None,
            asked: None,
            relaying: Relaying::default(),
            errands,
            actions: Vec::new(),
        }
    }

    /// Other nodes know this one as `peer`, which its offer is signed for.
    pub fn set_peer_id(&mut self, peer: PeerId) {
        let offer = &self.settings.offer;
        self.offer = match &self.key {
            Some(key) if !offer.is_empty() => {
                offer.clone().sign(key, self.settings.genesis, &peer).ok()
            }
            _ => None,
        };
    }

    /// The hash of the key this node signs its own notes with.
    fn relayer_key(&self) -> Option<KeyHash> {
        self.key.as_ref().map(TradeKey::pubkey_hash)
    }

    /// What to do since the last call.
    pub fn take_actions(&mut self) -> Vec<Action> {
        std::mem::take(&mut self.actions)
    }

    /// What the book holds.
    pub fn status(&mut self, now: Instant) -> NotesStatus {
        let count = |test: fn(&Stage) -> bool| {
            self.entries
                .values()
                .filter(|entry| test(&entry.stage))
                .count()
        };
        let queued = count(|stage| matches!(stage, Stage::Queued | Stage::Asked(_)));
        let under_way = count(|stage| {
            matches!(
                stage,
                Stage::Fetching(_) | Stage::Fetched(_) | Stage::Checking(_) | Stage::Unsettled(_)
            )
        });
        let live = count(|stage| matches!(stage, Stage::Live(_)));
        NotesStatus {
            peers: self.peers.len(),
            queued,
            under_way,
            live,
            next_height: self.next_height(),
            work_counted: self.work.is_ready(),
            relayer_key: self.relayer_key().map(|key| {
                let allowance = self.key_allowance(&key, now);
                KeyStatus {
                    key_hash: hex::encode(key),
                    worth: self.work.worth(&key),
                    lost: allowance.lost,
                    allowance_left: allowance.left(),
                    paused_seconds: allowance.paused.map(|paused| paused.as_secs()),
                }
            }),
            relayers: self.relayers(now),
            sent_through_relayers: self.errands_status(),
            relaying: self.relaying_status(now),
            pool_bar: self.tip.as_ref().map(|tip| PoolBar {
                bar: self.settings.bar.clone(),
                envelope: self.settings.envelope,
                reward: tip.reward,
                interval: tip.interval,
            }),
        }
    }

    /// The work each of `keys` did in the share chain's last week, in the
    /// order asked.
    pub fn worth(&self, keys: &[KeyHash]) -> Vec<u64> {
        keys.iter().map(|key| self.work.worth(key)).collect()
    }

    /// What this node can say of the payload `id` to whoever asks: that the
    /// pool has it, that it has no verdict yet, or why it was given up. `None`
    /// when it knows nothing of it, and nothing of one that another miner is to
    /// announce for this node.
    pub fn look(&self, id: &Txid) -> Option<Result<Submitted, Refused>> {
        match self.entries.get(id) {
            Some(entry) => Some(entry.report(self.next_height())),
            None => self.outcomes.get(id).map(|(answer, _)| answer.clone()),
        }
    }

    /// Whether notes can be judged: the tip and the week's work are known.
    fn is_ready(&self) -> bool {
        self.tip.is_some() && self.work.is_ready()
    }

    /// The height of the next block; 0 before the first template.
    fn next_height(&self) -> u32 {
        self.tip.as_ref().map_or(0, |tip| tip.next_height)
    }

    /// The commit in the newest block that burned most for `id`. Others may
    /// give it another size; which is true shows once its bytes are here.
    fn open_commit(&self, id: &Txid) -> Option<Commit> {
        self.commits
            .range((*id, 0)..=(*id, u32::MAX))
            .map(|(_, commit)| *commit)
            .filter(|commit| !self.is_refused(id, &[Barred::Size(commit.note.size)]))
            .max_by_key(|commit| commit.burned)
    }

    /// Whether `commit` is in the newest block.
    fn is_open(&self, commit: &Commit) -> bool {
        self.commits.get(&commit.named()) == Some(commit)
    }

    /// Whether `want` has ended: its note expired, or the block after its
    /// commit's was found. This node's own note is signed again.
    fn is_over(&self, want: &Want) -> bool {
        match want {
            Want::Own => false,
            Want::Given(note) | Want::Note(note) => note.claim.expiry < self.next_height(),
            Want::Relay(relay) => relay.claim.expiry < self.next_height(),
            Want::Envelope(commit) => !self.is_open(commit),
        }
    }

    fn send(&mut self, peer: PeerId, message: OutOfBandMessage) {
        self.actions.push(Action::Send(peer, message));
    }

    /// `peer` takes these messages. This node dialed it if `is_dialed`.
    pub fn on_peer_joined(&mut self, peer: PeerId, is_dialed: bool, now: Instant) {
        self.shunned.retain(|_, until| *until > now);
        if self.shunned.contains_key(&peer) {
            return;
        }
        self.peers.insert(peer, Peer::new(is_dialed, now));
        if self.is_ready() {
            self.ask(peer, now);
        }
        let envelopes = self.live_envelopes();
        if !envelopes.is_empty() {
            self.send(peer, OutOfBandMessage::Inventory(envelopes));
        }
    }

    /// `peer` has gone.
    pub fn on_peer_left(&mut self, peer: PeerId, now: Instant) {
        self.peers.remove(&peer);
        self.relaying.forget(peer);
        self.forget_source(peer, now);
    }

    /// Stop listening to `peer`, which is at fault.
    fn shun(&mut self, peer: PeerId, now: Instant, why: &str) {
        info!("Not listening to peer {peer} about out-of-band payloads for a day: {why}");
        self.peers.remove(&peer);
        self.shunned.retain(|_, until| *until > now);
        if self.shunned.len() < MAX_SHUNNED {
            self.shunned.insert(peer, now + SHUN_SPAN);
        }
        self.relaying.forget(peer);
        self.forget_source(peer, now);
    }

    /// Fetch nothing more from `peer`.
    fn forget_source(&mut self, peer: PeerId, now: Instant) {
        self.early.remove(&peer);
        self.workless.retain(|(_, known)| *known != peer);
        let served: Vec<Txid> = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.is_served_by(peer))
            .map(|(id, _)| *id)
            .collect();
        for id in served {
            self.fetch_failed(id, peer, true, now);
        }
    }

    /// Ask `peer` for the notes it holds, and tell it what this node does
    /// for others, since a message told once may have been lost.
    fn ask(&mut self, peer: PeerId, now: Instant) {
        if let Some(known) = self.peers.get_mut(&peer) {
            known.asked = Some(now);
            self.asked.get_or_insert(now);
            self.send(peer, OutOfBandMessage::GetNotes);
            if let Some(offer) = self.offer.clone() {
                self.send(peer, OutOfBandMessage::Offer(offer));
            }
        }
    }

    fn ask_every_peer(&mut self, now: Instant) {
        self.asked = Some(now);
        let peers: Vec<PeerId> = self.peers.keys().copied().collect();
        for peer in peers {
            self.ask(peer, now);
        }
    }

    /// The live payloads whose commit is in the newest block, which other
    /// nodes still take.
    fn live_envelopes(&self) -> Vec<Txid> {
        self.entries
            .iter()
            .filter(|(_, entry)| matches!(entry.stage, Stage::Live(_)) && entry.is_envelope())
            .map(|(id, _)| *id)
            .take(MAX_NOTES_PER_MESSAGE)
            .collect()
    }

    /// The share chain's work moved on. Keys that had no work yet and whose
    /// notes were dropped for that are looked at once more: their peer is
    /// asked for its notes if the key now has work and this node was ready
    /// before the count, and the entries are forgotten otherwise.
    pub fn on_work(&mut self, work: ShareWork, now: Instant) {
        let was_ready = self.is_ready();
        self.work = work;
        let became_ready = !was_ready && self.is_ready();
        if became_ready {
            self.ask_every_peer(now);
        }
        let mut asked_peers: Vec<PeerId> = Vec::with_capacity(self.workless.len());
        while let Some((key, peer)) = self.workless.pop_front() {
            if was_ready && self.work.worth(&key) > 0 && !asked_peers.contains(&peer) {
                self.ask(peer, now);
                asked_peers.push(peer);
            }
        }
    }

    /// The service's tip moved on, or there is none.
    pub fn on_tip(&mut self, tip: Option<Tip>, now: Instant) {
        let was_ready = self.is_ready();
        let height_before = self.next_height();
        self.tip = tip;
        let Some(tip) = &self.tip else {
            return;
        };
        let next_height = tip.next_height;
        let commits: BTreeMap<(Txid, u32), Commit> = tip
            .commits
            .iter()
            .map(|commit| (commit.named(), *commit))
            .collect();
        if !was_ready && self.is_ready() {
            self.ask_every_peer(now);
        }
        if next_height == height_before && commits == self.commits {
            return;
        }
        self.commits = commits;
        self.refused
            .retain(|(_, barred), until| *until >= next_height && *barred != Barred::Envelope);
        self.outcomes.retain(|_, (_, until)| *until >= next_height);
        self.drop_late(now);
        for (peer, ids) in std::mem::take(&mut self.early) {
            for id in ids {
                // The ids kept were for this block's commits. On the same
                // height a rival block may still name the rest.
                if self.open_commit(&id).is_some() || next_height == height_before {
                    self.on_id(peer, id);
                }
            }
        }
    }

    /// Drop the notes past their expiry and the envelopes whose block is no
    /// longer the newest. A live payload goes on with the next that wants
    /// it, and this node's notes for its own payloads are signed again.
    fn drop_late(&mut self, now: Instant) {
        let next_height = self.next_height();
        let ids: Vec<Txid> = self.entries.keys().copied().collect();
        for id in ids {
            let Some(entry) = self.entries.get(&id) else {
                continue;
            };
            match &entry.stage {
                // Their outcome is on its way, and is the first want's.
                Stage::Checking(_) | Stage::Unsettled(_) => {}
                Stage::Live(accepted) => {
                    let is_over = match entry.wants.front() {
                        // This node's own note may end before the want.
                        Some(Want::Own | Want::Relay(_)) => self
                            .shelf
                            .note(&id)
                            .is_none_or(|note| note.claim.expiry < next_height),
                        Some(want) => self.is_over(want),
                        None => true,
                    };
                    if !is_over {
                        continue;
                    }
                    let accepted = accepted.clone();
                    let is_with_pool = matches!(entry.wants.front(), Some(Want::Envelope(_)));
                    // The request may be good for some blocks more. A note for
                    // those alone would show that it was asked for.
                    if matches!(entry.wants.front(), Some(Want::Relay(_)))
                        && let Some(entry) = self.entries.get_mut(&id)
                    {
                        entry.wants.pop_front();
                    }
                    match self.next_note(&accepted, now) {
                        Ok(note) => {
                            self.shelf.announce_with(&id, note.clone());
                            self.announce(&id, note);
                        }
                        Err(why) => {
                            // Its nodes keep an envelope's past the block that
                            // its bytes had to come before.
                            let not_announced = (!is_with_pool).then_some(why);
                            let submitted = Submitted {
                                accepted,
                                not_announced,
                            };
                            self.remember_answer(id, Ok(submitted));
                            self.remove(&id, now);
                        }
                    }
                }
                Stage::Queued | Stage::Asked(_) | Stage::Fetching(_) | Stage::Fetched(_) => {
                    let over: Vec<Want> = entry
                        .wants
                        .iter()
                        .filter(|want| self.is_over(want))
                        .cloned()
                        .collect();
                    self.drop_wants(&id, now, |want| over.contains(want));
                }
            }
        }
    }

    /// Forget the payload `id`, and stop offering it.
    fn remove(&mut self, id: &Txid, now: Instant) {
        self.end_work(id, now);
        let Some(mut entry) = self.entries.remove(id) else {
            return;
        };
        // A visitor's may go before its check.
        entry.answer(&Err(Refused::no_verdict(
            "a block or another transaction of its key came first",
        )));
        if matches!(entry.stage, Stage::Live(_)) {
            self.shelf.remove(id);
        }
    }

    /// The work on the payload `id` is over for the key it was held against,
    /// which pays for it if it is still in doubt.
    fn end_work(&mut self, id: &Txid, now: Instant) {
        let Some(entry) = self.entries.get_mut(id) else {
            return;
        };
        let is_in_doubt = entry.doubt.take().is_some();
        if let Some(key) = entry.begun.take() {
            self.ledger.end(&key);
            if is_in_doubt {
                self.ledger.lost(&key, now);
            }
        }
    }

    /// Refuse the announcements of the payload `id` that `barred` covers
    /// until the block at `until` is past, or longer if they are already.
    fn refuse_until(&mut self, id: Txid, barred: Barred, until: u32) {
        make_room(&mut self.refused, &(id, barred), |until| *until);
        let last = self.refused.entry((id, barred)).or_insert(until);
        *last = until.max(*last);
    }

    /// Remember why the payload `id` was given up.
    fn remember(&mut self, id: Txid, refused: Refused) {
        self.remember_answer(id, Err(refused));
    }

    /// Remember what to say of the payload `id`, for as long as a note of
    /// this node's holds.
    fn remember_answer(&mut self, id: Txid, answer: Result<Submitted, Refused>) {
        make_room(&mut self.outcomes, &id, |(_, until)| *until);
        let until = (self.next_height() + OWN_NOTE_BLOCKS).saturating_sub(1);
        self.outcomes.insert(id, (answer, until));
    }

    /// Whether the payload `id` is refused from all of `barred`.
    fn is_refused(&self, id: &Txid, barred: &[Barred]) -> bool {
        barred
            .iter()
            .any(|barred| self.refused.contains_key(&(*id, *barred)))
    }

    /// Whether the payload `claim` names is refused as it stands there, or
    /// from `by`.
    fn is_refused_as(&self, claim: &Claim, by: Barred) -> bool {
        self.is_refused(
            &claim.id,
            &[Barred::All, Barred::Notes, Barred::Size(claim.size), by],
        )
    }

    /// `message` from `peer`: sent by itself, or an answer.
    pub fn on_message(&mut self, peer: PeerId, message: OutOfBandMessage, now: Instant) {
        if !self.peers.contains_key(&peer) {
            return;
        }
        match message {
            OutOfBandMessage::Notes(notes) => {
                for note in notes {
                    // A bad signature ends the listening.
                    if !self.peers.contains_key(&peer) {
                        return;
                    }
                    self.on_note(peer, note, now);
                }
            }
            OutOfBandMessage::Inventory(ids) => {
                for id in ids {
                    self.on_id(peer, id);
                }
            }
            OutOfBandMessage::Payload(chunk) => self.on_chunk(peer, chunk, now),
            OutOfBandMessage::NotFound(id) => self.on_not_found(peer, id, now),
            OutOfBandMessage::Offer(offer) => self.on_offer(peer, offer, now),
            OutOfBandMessage::Swap(request) => self.on_swap(peer, request, now),
            OutOfBandMessage::Relay(claim) => self.on_paid_request(peer, claim, now),
            OutOfBandMessage::Declined(id) => self.on_declined(peer, id, now),
            // Answered from the shelf before they come here.
            OutOfBandMessage::GetNotes | OutOfBandMessage::GetPayload { .. } => {}
        }
    }

    /// Whether a payload is worth fetching if `claim` is true of it: it can
    /// still be mined, has a size a payload may have and the next block has
    /// room for, and clears the bar if its check takes no time.
    fn is_worth_fetching(&self, claim: &Claim) -> bool {
        let Some(tip) = &self.tip else {
            return false;
        };
        let size = u64::from(claim.size);
        expiry_is_open(claim.expiry, tip.next_height)
            && size >= MIN_TRANSACTION_SIZE as u64
            && size <= self.settings.max_payload_bytes
            && size <= tip.largest_payload
            && claim.fee
                >= self.settings.bar.bar(
                    size,
                    Duration::ZERO,
                    tip.reward,
                    tip.interval,
                    Route::Note,
                )
    }

    /// Whether `peer` may have one more signature checked at `now`.
    fn may_check(&mut self, peer: PeerId, now: Instant) -> bool {
        self.peers
            .get_mut(&peer)
            .is_some_and(|known| known.may_check(now))
    }

    /// A note `peer` sent: the cheapest checks first, the signature last.
    fn on_note(&mut self, peer: PeerId, note: SignedClaim, now: Instant) {
        let claim = note.claim;
        if note.purpose != Purpose::Note || !self.is_worth_fetching(&claim) {
            return;
        }
        let source = Source {
            peer,
            size: Some(claim.size),
            asks: false,
        };
        if let Some(entry) = self.entries.get_mut(&claim.id) {
            if matches!(entry.stage, Stage::Live(_)) {
                return;
            }
            // The same note from another peer: its signature is checked.
            if entry
                .wants
                .iter()
                .any(|want| want.peer_note() == Some(&note))
            {
                entry.add_source(source);
                return;
            }
        }
        if !self.may_check(peer, now) {
            debug!("Note for {} from {peer}: it sends too many", claim.id);
            return;
        }
        if !note.is_signed(self.settings.network, self.settings.genesis) {
            self.shun(peer, now, "it sent a note with a bad signature");
            return;
        }
        let key = note.key_hash();
        if self.is_refused_as(&claim, Barred::Key(key)) {
            return;
        }
        let mut takes_note = true;
        if let Some(entry) = self.entries.get_mut(&claim.id) {
            // Either way the peer has the bytes.
            takes_note = entry.has_room_for(&key);
        }
        let allowance = self.key_allowance(&key, now);
        if allowance.weekly == 0 {
            debug!("Note for {} by a key with no work yet", claim.id);
            self.remember_workless(key, peer);
            return;
        }
        if allowance.left() == 0 {
            debug!("Note for {} by a key with nothing left", claim.id);
            return;
        }
        self.errand_is_heard(&claim.id, &key);
        if let Some(entry) = self.entries.get_mut(&claim.id) {
            entry.add_source(source);
            if takes_note {
                entry.add_want(Want::Note(note));
            }
            return;
        }
        self.queue(claim.id, Want::Note(note), source);
        self.trim_queue(now);
    }

    /// The payload id `id`, which `peer` serves, from an envelope if a
    /// commit in the newest block names it.
    fn on_id(&mut self, peer: PeerId, id: Txid) {
        if self.is_refused(&id, &[Barred::All, Barred::Envelope]) {
            return;
        }
        let Some(commit) = self.open_commit(&id) else {
            // Each peer has room of its own, which no other can fill.
            let ids = self.early.entry(peer).or_default();
            if ids.len() < MAX_EARLY_IDS && !ids.contains(&id) {
                ids.push(id);
            }
            return;
        };
        let want = Want::Envelope(commit);
        let source = Source {
            peer,
            size: None,
            asks: false,
        };
        let Some(entry) = self.entries.get_mut(&id) else {
            self.queue(id, want, source);
            return;
        };
        if matches!(entry.stage, Stage::Live(_)) {
            return;
        }
        entry.add_source(source);
        if !entry.wants.contains(&want) {
            entry.add_want(want);
        }
    }

    fn queue(&mut self, id: Txid, want: Want, source: Source) {
        self.insert(id, vec![want], vec![source], Stage::Queued, Vec::new());
    }

    /// Take the payload `id` on for `wants`, which are in the order of their
    /// classes ([`Want::rank`]).
    fn insert(
        &mut self,
        id: Txid,
        wants: Vec<Want>,
        sources: Vec<Source>,
        stage: Stage,
        replies: Vec<Reply>,
    ) {
        self.arrivals += 1;
        let came_at = self.next_height();
        self.entries.insert(
            id,
            Entry {
                wants: wants.into(),
                seen: self.arrivals,
                came_at,
                sources,
                stage,
                begun: None,
                doubt: None,
                replies,
            },
        );
    }

    /// Keep at most [`MAX_QUEUED_NOTES`] notes waiting: the one that claims
    /// the lowest fee goes, of the keys with more notes waiting than they may
    /// lose if there are any. A claim costs nothing until it is checked, so
    /// without that one key could push out everyone else's.
    fn trim_queue(&mut self, now: Instant) {
        let queued: Vec<(Txid, KeyHash, Rank)> = self
            .entries
            .iter()
            .filter(|(_, entry)| matches!(entry.stage, Stage::Queued))
            .filter_map(|(id, entry)| Some((*id, entry.wants.front()?.peer_key()?, entry.rank())))
            .collect();
        if queued.len() <= MAX_QUEUED_NOTES {
            return;
        }
        let mut waiting: HashMap<KeyHash, u64> = HashMap::new();
        for (_, key, _) in &queued {
            *waiting.entry(*key).or_default() += 1;
        }
        waiting.retain(|key, count| *count > self.key_allowance(key, now).left());
        if let Some((last, ..)) = queued
            .into_iter()
            .max_by_key(|(_, key, rank)| (waiting.contains_key(key), *rank))
        {
            self.remove(&last, now);
        }
    }

    fn key_allowance(&mut self, key: &KeyHash, now: Instant) -> Allowance {
        let worth = self.work.worth(key);
        self.ledger.allowance(key, worth, now)
    }

    /// Remember `peer` as the first one to ask again about `key`, whose note
    /// came before its work was counted. One key has one entry; past
    /// [`MAX_WORKLESS_KEYS`] the oldest goes.
    fn remember_workless(&mut self, key: KeyHash, peer: PeerId) {
        if self.workless.iter().any(|(known, _)| *known == key) {
            return;
        }
        while self.workless.len() >= MAX_WORKLESS_KEYS {
            self.workless.pop_front();
        }
        self.workless.push_back((key, peer));
    }

    /// Whether other nodes take a note by `key` now, as far as this node
    /// can tell.
    fn may_announce(&mut self, key: &KeyHash, now: Instant) -> Result<(), String> {
        if !self.work.is_ready() {
            return Err(NOT_COUNTED.to_string());
        }
        let allowance = self.key_allowance(key, now);
        if allowance.weekly == 0 {
            return Err(
                "its key has no share in the last week that is deep enough to count".to_string(),
            );
        }
        if let Some(paused) = allowance.paused {
            return Err(format!(
                "a false claim pauses its key for {} more hours",
                paused.as_secs().div_ceil(3_600)
            ));
        }
        if allowance.left() == 0 {
            return Err(format!(
                "its key lost {} notes in the last week, all its shares allow",
                allowance.lost
            ));
        }
        Ok(())
    }

    /// This node's own note for `accepted`, which ends at `last_height` at
    /// the latest.
    fn sign_own(
        &mut self,
        accepted: &Accepted,
        last_height: u32,
        now: Instant,
    ) -> Result<SignedClaim, String> {
        let next_height = self.next_height();
        if next_height == 0 {
            return Err("there is no template yet".to_string());
        }
        let Some(key) = &self.key else {
            return Err(NO_KEY.to_string());
        };
        // They would count it as lost, or not look at it at all.
        if accepted.fee < accepted.pool_bar {
            return Err(format!(
                "other nodes take it for {} sat or more, and it pays {}",
                accepted.pool_bar, accepted.fee
            ));
        }
        let claim = Claim {
            id: accepted.id,
            fee: accepted.fee,
            size: u32::try_from(accepted.size).map_err(|_| "it is too large".to_string())?,
            expiry: last_height.min(next_height + OWN_NOTE_BLOCKS - 1),
        };
        let note = claim
            .sign(
                Purpose::Note,
                key,
                self.settings.network,
                self.settings.genesis,
            )
            .map_err(|error| error.to_string())?;
        self.may_announce(&note.key_hash(), now)?;
        Ok(note)
    }

    /// Whether other nodes take `claim`, signed elsewhere, at its expiry.
    fn check_expiry(&self, claim: &Claim) -> Result<(), String> {
        if expiry_is_open(claim.expiry, self.next_height()) {
            return Ok(());
        }
        Err(format!(
            "its note expires at height {}, not in the next {MAX_EXPIRY_AHEAD} blocks",
            claim.expiry
        ))
    }

    /// The note to announce `accepted` with for `want`: none for an
    /// envelope, whose commit announces it. An error when it cannot be
    /// announced.
    fn note_for(
        &mut self,
        want: &Want,
        accepted: &Accepted,
        now: Instant,
    ) -> Result<Option<SignedClaim>, String> {
        match want {
            Want::Own => self.sign_own(accepted, u32::MAX, now).map(Some),
            Want::Given(note) => {
                check_claim(&note.claim, accepted.size, accepted.fee)?;
                self.check_expiry(&note.claim)?;
                self.may_announce(&note.key_hash(), now)?;
                Ok(Some(note.clone()))
            }
            Want::Relay(relay) => {
                if self.is_over(want) {
                    return Err("the request to announce it has expired".to_string());
                }
                if !self.is_paid_for(relay) {
                    return Err("it does not pay this node to announce it".to_string());
                }
                // Like a note for a payload of this node's own, so that no
                // one can tell the two apart.
                self.sign_own(accepted, relay.claim.expiry, now).map(Some)
            }
            Want::Note(note) => {
                if note.claim.expiry < self.next_height() {
                    return Err("its note has expired".to_string());
                }
                Ok(Some(note.clone()))
            }
            Want::Envelope(commit) => {
                if !self.is_open(commit) {
                    return Err("the block after its commit's was found".to_string());
                }
                Ok(None)
            }
        }
    }

    /// The note to announce the payload `accepted` with from now on: that of
    /// the first of its wants it can be announced for, which drops those
    /// before it. The first reason why not, when there is none.
    fn next_note(
        &mut self,
        accepted: &Accepted,
        now: Instant,
    ) -> Result<Option<SignedClaim>, String> {
        let mut why_not = None;
        loop {
            let first = self
                .entries
                .get(&accepted.id)
                .and_then(|entry| entry.wants.front().cloned());
            let Some(want) = first else {
                return Err(why_not.unwrap_or_else(|| "no true note announces it".to_string()));
            };
            match self.note_for(&want, accepted, now) {
                Ok(note) => return Ok(note),
                Err(why) if want.route() == Route::Local => {
                    info!("Payload {} is not announced: {why}", accepted.id);
                    why_not.get_or_insert(why);
                }
                Err(why) => {
                    debug!("Payload {} is not announced: {why}", accepted.id);
                    why_not.get_or_insert(why);
                }
            }
            if let Some(entry) = self.entries.get_mut(&accepted.id) {
                entry.wants.pop_front();
            }
        }
    }

    /// The message that announces the live payload `id`, with its `note` if
    /// it has one.
    fn announcement(id: &Txid, note: Option<SignedClaim>) -> OutOfBandMessage {
        match note {
            Some(note) => OutOfBandMessage::Notes(vec![note]),
            None => OutOfBandMessage::Inventory(vec![*id]),
        }
    }

    /// Tell every peer about the live payload `id`, except those that told
    /// this node of it the same way.
    fn announce(&mut self, id: &Txid, note: Option<SignedClaim>) {
        let has_note = note.is_some();
        let message = Self::announcement(id, note);
        let told: Vec<PeerId> = self
            .entries
            .get(id)
            .into_iter()
            .flat_map(|entry| &entry.sources)
            // One that sent the id alone knows of no note, and one that
            // asked this node to announce it waits for this.
            .filter(|source| !source.asks && (source.size.is_some() || !has_note))
            .map(|source| source.peer)
            .collect();
        let peers: Vec<PeerId> = self
            .peers
            .keys()
            .filter(|peer| !told.contains(peer))
            .copied()
            .collect();
        for peer in peers {
            self.send(peer, message.clone());
        }
        if let Some(entry) = self.entries.get_mut(id) {
            for source in &mut entry.sources {
                source.asks = false;
            }
        }
    }

    /// The operator sent `payload`, to check, hold and announce, or to have
    /// another miner announce it; or a visitor did.
    pub fn on_submission(
        &mut self,
        payload: Payload,
        announce: Announce,
        reply: Reply,
        now: Instant,
    ) {
        let id = payload.id();
        let want = match announce {
            Announce::Fast => Want::Own,
            Announce::Private => return self.send_out(payload, Against::OwnKey, reply, now),
            Announce::Paid => return self.send_out(payload, Against::Payment, reply, now),
            Announce::Visitor(voucher) => {
                return self.on_visitor(payload, voucher.as_ref(), reply, now);
            }
            Announce::With(note) => {
                if let Err(why) = self.note_names(&note, &payload) {
                    let _ = reply.send(Err(Refused::FalseClaim(why)));
                    return;
                }
                match note.purpose {
                    Purpose::Note => Want::Given(note),
                    Purpose::Swap => {
                        return self.send_out(payload, Against::Given(note), reply, now);
                    }
                }
            }
            Announce::Envelope => match self.open_commit(&id) {
                Some(commit) => Want::Envelope(commit),
                None => {
                    let _ = reply.send(Err(Refused::no_commit(id)));
                    return;
                }
            },
        };
        // This node announces it itself, so no other is asked to.
        self.drop_errand(&id);
        let next_height = self.next_height();
        let Some(entry) = self.entries.get_mut(&id) else {
            let check = check_of(&want, &payload, true, Duration::ZERO);
            let stage = Stage::Checking(payload);
            self.insert(id, vec![want], Vec::new(), stage, vec![reply]);
            self.actions.push(check);
            return;
        };
        match &entry.stage {
            Stage::Live(_) => {
                let _ = reply.send(entry.report(next_height));
            }
            Stage::Checking(_) => {
                entry.wants.push_back(want);
                entry.replies.push(reply);
            }
            Stage::Unsettled(_) => {
                entry.wants.push_back(want);
                let _ = reply.send(entry.report(next_height));
            }
            Stage::Queued | Stage::Asked(_) | Stage::Fetching(_) | Stage::Fetched(_) => {
                self.actions
                    .push(check_of(&want, &payload, true, Duration::ZERO));
                entry.wants.push_front(want);
                entry.stage = Stage::Checking(payload);
                entry.replies.push(reply);
                entry.doubt = None;
                self.end_work(&id, now);
            }
        }
    }

    /// Whether `note` is signed and names `payload`.
    fn note_names(&self, note: &SignedClaim, payload: &Payload) -> Result<(), String> {
        if !note.is_signed(self.settings.network, self.settings.genesis) {
            return Err("the note is not signed for this share chain".to_string());
        }
        if note.claim.id != payload.id() {
            return Err(format!(
                "the note names {}, the payload is {}",
                note.claim.id,
                payload.id()
            ));
        }
        Ok(())
    }

    /// A part of a payload from `peer`: the first bytes it was asked for, or
    /// the next.
    fn on_chunk(&mut self, peer: PeerId, chunk: Chunk, now: Instant) {
        let id = chunk.id;
        let Some(entry) = self.entries.get_mut(&id) else {
            return;
        };
        let (size, here) = match &entry.stage {
            Stage::Fetching(fetch) if fetch.peer == peer && fetch.asked.is_some() => {
                (Some(fetch.size), fetch.bytes.len())
            }
            Stage::Asked(_) if entry.is_asked_of(peer) => {
                let source = entry.sources.iter().find(|source| source.peer == peer);
                (source.and_then(|source| source.size), 0)
            }
            _ => return,
        };
        let is_announced = match size {
            Some(size) => chunk.size == size,
            // The peer sent the id alone, and those that name it may differ
            // on its size.
            None => {
                self.commits.contains_key(&(id, chunk.size))
                    || entry
                        .wants
                        .iter()
                        .any(|want| want.size() == Some(chunk.size))
            }
        };
        if !is_announced {
            debug!(
                "Payload {id} has {} bytes at {peer}, not the size announced",
                chunk.size
            );
            // The commit of a rival block may give it that size.
            self.stalled(id, peer, now);
            return;
        }
        let left = (chunk.size as usize).saturating_sub(here);
        if chunk.offset as usize != here || chunk.bytes.len() != left.min(CHUNK_BYTES) {
            self.shun(peer, now, "it sent another part of a payload than asked");
            return;
        }
        // The first to send some serves the rest, once there is room.
        if !matches!(entry.stage, Stage::Fetching(_)) {
            entry.stage = Stage::Fetching(Fetch {
                peer,
                size: chunk.size,
                bytes: Vec::new(),
                started: now,
                asked: None,
            });
        }
        let Stage::Fetching(fetch) = &mut entry.stage else {
            return;
        };
        fetch.bytes.extend_from_slice(&chunk.bytes);
        if fetch.bytes.len() < chunk.size as usize {
            if fetch.asked.is_some() {
                fetch.asked = Some(now);
                let offset = fetch.bytes.len() as u32;
                self.send(peer, OutOfBandMessage::GetPayload { id, offset });
            }
            return;
        }
        if let Some(known) = self.peers.get_mut(&peer) {
            known.stalls = 0;
            known.misses = 0;
        }
        match Payload::from_bytes(id, &fetch.bytes) {
            Ok(payload) => self.on_bytes(payload, now),
            Err(BytesError::WrongBytes) => {
                self.shun(peer, now, "it sent other bytes than the payload it named");
            }
            Err(BytesError::NotAPayload(why)) => {
                info!("The {} bytes named {id} are no payload: {why}", chunk.size);
                self.size_is_false(id, chunk.size, now);
                self.shun(peer, now, "it announced bytes that are no payload");
            }
        }
    }

    /// All bytes of `payload` are here. It waits for its check, unless it was
    /// to pay this node and does not.
    fn on_bytes(&mut self, payload: Payload, now: Instant) {
        let id = payload.id();
        if let Some(entry) = self.entries.get_mut(&id) {
            entry.stage = Stage::Fetched(payload);
        }
        self.look_for_payment(id, now);
    }

    /// Whether the payload `id` may wait here for its check in `lane`: the
    /// others that do, and those that are coming, take up its room.
    fn has_room(&self, lane: Lane, id: &Txid) -> bool {
        let next_height = self.next_height();
        let taken = self.entries.iter().filter(|(other, entry)| {
            *other != id
                && entry.lane() == lane
                && (entry.is_to_check(next_height) || entry.is_coming())
        });
        taken.count() < lane.room()
    }

    /// What has `size` bytes and hashes to `id` is no payload: the txids of a
    /// package, joined, hash to its id too. Whoever gave the payload that
    /// size made a false claim; at another it may be one.
    fn size_is_false(&mut self, id: Txid, size: u32, now: Instant) {
        let Some(entry) = self.entries.get(&id) else {
            return;
        };
        let false_wants: Vec<Want> = entry
            .wants
            .iter()
            .filter(|want| Barred::Size(size).covers(want))
            .cloned()
            .collect();
        let until = self
            .last_height_wanted(&false_wants)
            .max(self.next_height());
        self.refuse_until(id, Barred::Size(size), until);
        for key in false_wants.iter().filter_map(Want::peer_key) {
            self.false_claim(key, now);
        }
        // Another commit may give it its true size.
        if false_wants
            .iter()
            .any(|want| matches!(want, Want::Envelope(_)))
            && let Some(commit) = self.open_commit(&id)
            && let Some(entry) = self.entries.get_mut(&id)
        {
            entry.add_want(Want::Envelope(commit));
        }
        self.drop_wants(&id, now, |want| Barred::Size(size).covers(want));
    }

    /// Every note for the payload `id` is a false claim: it can never be
    /// mined.
    fn all_claims_false(&mut self, id: Txid, now: Instant) {
        let Some(entry) = self.entries.get(&id) else {
            return;
        };
        let until = self.last_height_wanted(&entry.wants);
        let keys: Vec<KeyHash> = entry.wants.iter().filter_map(Want::peer_key).collect();
        self.refuse_until(id, Barred::All, until);
        for key in keys {
            self.false_claim(key, now);
        }
    }

    /// Drop the wants of the payload `id` that `is_over` finds, and the
    /// payload with its last. The work for a key whose want is dropped is
    /// over.
    fn drop_wants(&mut self, id: &Txid, now: Instant, is_over: impl Fn(&Want) -> bool) {
        let Some(entry) = self.entries.get_mut(id) else {
            return;
        };
        entry.wants.retain(|want| !is_over(want));
        if entry.wants.is_empty() {
            self.remove(id, now);
        } else if let Some(key) = entry.begun
            && !entry.wants.iter().any(|want| want.peer_key() == Some(key))
        {
            self.end_work(id, now);
        }
    }

    /// The last height any of `wants` wants its payload at.
    fn last_height_wanted<'a>(&self, wants: impl IntoIterator<Item = &'a Want>) -> u32 {
        wants
            .into_iter()
            .map(|want| match want {
                Want::Note(note) | Want::Given(note) => note.claim.expiry,
                Want::Relay(relay) => relay.claim.expiry,
                // Late after the next block.
                Want::Own | Want::Envelope(_) => self.next_height(),
            })
            .max()
            .unwrap_or(0)
    }

    /// `key` signed a false claim: it is paused, and what it has waiting is
    /// dropped.
    fn false_claim(&mut self, key: KeyHash, now: Instant) {
        warn!(
            "Share key {} signed a false claim: its notes are ignored for a week",
            hex::encode(key)
        );
        self.ledger.false_claim(&key, now);
        let waiting: Vec<Txid> = self
            .entries
            .iter()
            .filter(|(_, entry)| matches!(entry.stage, Stage::Queued | Stage::Asked(_)))
            .map(|(id, _)| *id)
            .collect();
        for id in waiting {
            self.drop_wants(&id, now, |want| want.peer_key() == Some(key));
        }
    }

    /// `peer` does not serve the payload it announced: it is mined, spent
    /// or expired there. Nobody's fault.
    fn on_not_found(&mut self, peer: PeerId, id: Txid, now: Instant) {
        let is_asked = self
            .entries
            .get(&id)
            .is_some_and(|entry| entry.is_asked_of(peer) || entry.is_fetched_from(peer));
        if !is_asked {
            return;
        }
        if let Some(known) = self.peers.get_mut(&peer) {
            known.misses = known.misses.saturating_add(1);
        }
        self.fetch_failed(id, peer, false, now);
    }

    /// `peer` did not deliver the payload `id` as it was announced. It is at
    /// fault after [`MAX_STALLS`] in a row.
    fn stalled(&mut self, id: Txid, peer: PeerId, now: Instant) {
        let stalls = self.peers.get_mut(&peer).map_or(0, |peer| {
            peer.stalls += 1;
            peer.stalls
        });
        if stalls >= MAX_STALLS {
            self.shun(peer, now, "it left three payloads in a row undelivered");
        } else {
            self.fetch_failed(id, peer, true, now);
        }
    }

    /// `peer` does not deliver the payload `id`. If it was asked to, the next
    /// peer that announced it is asked. Without one, a payload the peer
    /// should have had waits a while for another peer, and one it no longer
    /// has is dropped.
    fn fetch_failed(&mut self, id: Txid, peer: PeerId, should_have: bool, now: Instant) {
        let Some(entry) = self.entries.get_mut(&id) else {
            return;
        };
        entry.sources.retain(|source| source.peer != peer);
        if !entry.is_asked_of(peer) && !entry.is_fetched_from(peer) {
            return;
        }
        match &mut entry.stage {
            Stage::Asked(asked) if asked.len() > 1 => asked.retain(|(asked, _)| *asked != peer),
            stage => *stage = Stage::Queued,
        }
        if should_have && entry.sources.is_empty() && entry.doubt.is_none() {
            let until = now + SOURCE_WAIT;
            entry.doubt = Some(Doubt::Undelivered { until });
        }
    }

    /// What became of a payload.
    pub fn on_settled(&mut self, settled: Settled, now: Instant) {
        let Settled { id, fate } = settled;
        match fate {
            // It needs no one's help any more.
            Fate::Mined { height } => {
                self.drop_errand(&id);
                // After a reorg it may be mined again, at another height.
                if self.entries.contains_key(&id) || self.outcomes.contains_key(&id) {
                    let refused = Refused::AlreadyPublic {
                        reason: format!("block {height} holds it"),
                        mined_at: Some(height),
                    };
                    self.remember(id, refused);
                }
            }
            Fate::LostRace => {
                self.stop_errand(&id, SPENT_FIRST, now);
                // Such as one that a block held until a reorg.
                if self.outcomes.contains_key(&id) {
                    self.remember(id, Refused::LostRace(SPENT_FIRST.to_string()));
                }
            }
            Fate::Gone if matches!(self.outcomes.get(&id), Some((Ok(_), _))) => {
                self.remember(id, no_longer_kept());
            }
            // A reorg undid the block that held it, and it is held again.
            Fate::Accepted(ref accepted)
                if matches!(
                    self.outcomes.get(&id),
                    Some((Err(Refused::AlreadyPublic { .. }), _))
                ) =>
            {
                self.remember_answer(id, Ok(Submitted::announced(accepted.clone())));
            }
            _ => {}
        }
        let Some(entry) = self.entries.get(&id) else {
            return;
        };
        let is_checking = matches!(entry.stage, Stage::Checking(_));
        let is_unsettled = matches!(entry.stage, Stage::Unsettled(_));
        let is_live = matches!(entry.stage, Stage::Live(_));
        match fate {
            Fate::Accepted(accepted) if is_checking || is_unsettled => {
                self.free_check(&id);
                self.accept(id, accepted, now);
            }
            Fate::Refused(refused) if is_checking || is_unsettled => {
                self.free_check(&id);
                self.refuse(id, refused, now);
            }
            // The answer to another submission of it.
            Fate::Accepted(_) | Fate::Refused(_) => {}
            // What it met before the check under way.
            _ if is_checking => {}
            Fate::LostRace if is_unsettled || is_live => self.lost_race(id, now),
            Fate::LostRace | Fate::Mined { .. } => {
                let until = self.last_height_wanted(&entry.wants);
                if let (Fate::Mined { .. }, Some(Want::Relay(relay))) = (&fate, entry.wants.front())
                {
                    self.relaying.mined(relay);
                }
                if fate == Fate::LostRace {
                    self.remember(id, Refused::LostRace(SPENT_FIRST.to_string()));
                }
                self.settle_doubt(&id, now);
                self.refuse_until(id, Barred::All, until);
                self.remove(&id, now);
            }
            Fate::Gone if is_unsettled || is_live => {
                self.remember(id, no_longer_kept());
                self.remove(&id, now);
            }
            Fate::Gone => {}
        }
    }

    /// The service has room for another check.
    fn free_check(&mut self, id: &Txid) {
        if self.checking == Some(*id) {
            self.checking = None;
        }
    }

    /// A payload the service had taken or kept lost a coin it spends: one of
    /// its key's allowance, whatever was in doubt before.
    fn lost_race(&mut self, id: Txid, now: Instant) {
        self.settle_doubt(&id, now);
        let Some(entry) = self.entries.get(&id) else {
            return;
        };
        let until = self.last_height_wanted(&entry.wants);
        let is_live = matches!(entry.stage, Stage::Live(_));
        let mut payers: Vec<KeyHash> = match entry.wants.front() {
            Some(Want::Own) => self.relayer_key().into_iter().collect(),
            Some(Want::Given(note) | Want::Note(note)) => vec![note.key_hash()],
            Some(Want::Relay(relay)) => {
                let mut payers = Vec::from_iter(relay.key);
                if is_live {
                    // This node's note announced it.
                    payers.extend(self.relayer_key());
                    self.relaying.lost(relay, now);
                }
                payers
            }
            Some(Want::Envelope(_)) | None => Vec::new(),
        };
        payers.dedup();
        for key in payers {
            self.ledger.lost(&key, now);
        }
        self.remember(id, Refused::LostRace(SPENT_FIRST.to_string()));
        self.refuse_until(id, Barred::All, until);
        self.remove(&id, now);
    }

    /// The service took the payload `id`: offer it to the pool, for the
    /// first of its wants it can be announced for.
    fn accept(&mut self, id: Txid, accepted: Accepted, now: Instant) {
        self.outcomes.remove(&id);
        self.settle_doubt(&id, now);
        self.drop_false_claims(&accepted, now);
        let announced = self.next_note(&accepted, now);
        let Some(entry) = self.entries.get_mut(&id) else {
            return;
        };
        let submitted = Submitted {
            accepted: accepted.clone(),
            not_announced: announced.clone().err(),
        };
        entry.answer(&Ok(submitted.clone()));
        let stage = std::mem::replace(&mut entry.stage, Stage::Live(accepted));
        match (announced, stage) {
            (Ok(note), Stage::Checking(payload) | Stage::Unsettled(payload)) => {
                self.shelf.put(id, payload.bytes(), note.clone());
                self.errand_is_live(&id, note.as_ref());
                self.announce(&id, note);
            }
            _ => {
                // This node keeps it all the same.
                self.remember_answer(id, Ok(submitted));
                self.remove(&id, now);
            }
        }
    }

    /// The payload `accepted` shows which of the peers' claims for it are
    /// not true. Their keys are paused, checked with it or not, and a peer
    /// whose claim no key answers for is not listened to.
    fn drop_false_claims(&mut self, accepted: &Accepted, now: Instant) {
        let Some(entry) = self.entries.get_mut(&accepted.id) else {
            return;
        };
        let is_false = |want: &Want| {
            want.peer_claim()
                .is_some_and(|claim| check_claim(claim, accepted.size, accepted.fee).is_err())
        };
        let false_wants: Vec<Want> = entry
            .wants
            .iter()
            .filter(|want| is_false(want))
            .cloned()
            .collect();
        entry.wants.retain(|want| !is_false(want));
        for want in false_wants {
            match (want.peer_key(), &want) {
                (Some(key), _) => self.false_claim(key, now),
                (None, Want::Relay(relay)) => self.shun_asker(relay, now),
                (None, _) => {}
            }
        }
    }

    /// There is a verdict on the payload `id`: the work on it is over, and
    /// what went wrong before no longer counts.
    fn settle_doubt(&mut self, id: &Txid, now: Instant) {
        if let Some(entry) = self.entries.get_mut(id) {
            entry.doubt = None;
        }
        self.end_work(id, now);
    }

    /// The service did not take the payload `id`.
    fn refuse(&mut self, id: Txid, refused: Refused, now: Instant) {
        if let Refused::NoVerdict { kept, .. } = refused {
            if let Some(entry) = self.entries.get_mut(&id) {
                if matches!(entry.lane(), Lane::Paid | Lane::Visitor) {
                    self.relaying.forget_paid_check();
                }
                entry.answer(&Err(refused));
                entry.stage = match std::mem::replace(&mut entry.stage, Stage::Queued) {
                    Stage::Checking(payload) => Stage::Unsettled(payload),
                    stage => stage,
                };
            }
            if !kept {
                self.remove(&id, now);
            }
            return;
        }
        let Some(entry) = self.entries.get(&id) else {
            return;
        };
        let Some(front) = entry.wants.front().cloned() else {
            return;
        };
        let key = front.peer_key();
        let came_at = entry.came_at;
        let is_second_look = matches!(entry.doubt, Some(Doubt::TooEarly { .. }));
        let may_be_early = match &refused {
            Refused::LostRace(_) | Refused::Rules(_) | Refused::Invalid(_) => true,
            // The service may be a block behind its node.
            Refused::AlreadyPublic { mined_at, .. } => {
                mined_at.is_none_or(|height| height < came_at)
            }
            _ => false,
        };
        if may_be_early && key.is_some() && !front.is_visitors() && !is_second_look {
            debug!("Payload {id} is looked at again after the next block: {refused}");
            self.look_again(id, refused);
            return;
        }
        let wants = entry.wants.clone();
        self.settle_doubt(&id, now);
        let barred = match (&refused, &front) {
            // No key answered for it, so it says little of the others.
            (_, Want::Relay(relay)) if relay.key.is_none() => {
                self.paid_check_failed(relay, &refused, now);
                // A visitor may come again at once: the rest bounds the work.
                relay.peer.map(|_| Barred::Paid)
            }
            // It needs no miner.
            (Refused::AlreadyPublic { .. }, _) => Some(Barred::All),
            // Its key may vouch for it again after the next block.
            (_, want) if want.is_visitors() => key.map(Barred::Voucher),
            (Refused::FalseClaim(_), _) => key.map(Barred::Key),
            // Its price, its timing, a rival or a coin not known yet: its
            // other way in gets its own look.
            (_, Want::Envelope(_)) => Some(Barred::Envelope),
            // Looked at twice, it can have no miner.
            (Refused::Invalid(_) | Refused::NotAPayload(_), _) if key.is_some() => {
                Some(Barred::All)
            }
            // The operator's was looked at once.
            (_, Want::Own | Want::Given(_)) if may_be_early => None,
            _ => Some(Barred::Notes),
        };
        let was_asked_for = match &front {
            Want::Note(note) => self.errand_is_refused(&id, note, &refused, now),
            _ => false,
        };
        match (&refused, key) {
            (_, None) => {}
            // Its miner did what this node asked of it.
            _ if was_asked_for => {}
            // A visitor could not check it first, and claims nothing of it.
            (Refused::Invalid(_) | Refused::NotAPayload(_), Some(_)) if !front.is_visitors() => {
                self.all_claims_false(id, now);
            }
            (Refused::FalseClaim(_), Some(key)) => self.false_claim(key, now),
            // A block found since it came holds it: its note did its work.
            (
                Refused::AlreadyPublic {
                    mined_at: Some(height),
                    ..
                },
                Some(_),
            ) if *height >= came_at => {}
            (_, Some(key)) => self.ledger.lost(&key, now),
        }
        if let Some(barred) = barred {
            let covered = wants.iter().filter(|want| barred.covers(want));
            self.refuse_until(id, barred, self.last_height_wanted(covered));
        }
        if let Some(entry) = self.entries.get_mut(&id) {
            entry.wants.pop_front();
            entry
                .wants
                .retain(|want| !barred.is_some_and(|barred| barred.covers(want)));
        }
        if self.check_next_want(id, now) {
            return;
        }
        debug!("Payload {id} refused: {refused}");
        if let Some(entry) = self.entries.get_mut(&id) {
            entry.answer(&Err(refused.clone()));
        }
        if refused.is_of_payload() {
            self.remember(id, refused);
        }
        self.remove(&id, now);
    }

    /// Look at the payload `id`, which was `refused`, once more after the
    /// next block. Its bytes stay here until then, while all that wait like
    /// this come to no more than the largest payload.
    fn look_again(&mut self, id: Txid, refused: Refused) {
        let next_height = self.next_height();
        let waiting: u64 = self
            .entries
            .values()
            .filter(|entry| entry.is_early(next_height))
            .filter_map(|entry| match &entry.stage {
                Stage::Fetched(payload) => Some(payload.size()),
                _ => None,
            })
            .sum();
        let room = self.settings.max_payload_bytes.saturating_sub(waiting);
        let Some(entry) = self.entries.get_mut(&id) else {
            return;
        };
        entry.doubt = Some(Doubt::TooEarly {
            next_height: next_height + 1,
        });
        // Whoever handed it in here had a look, and may come again.
        entry.answer(&Err(refused));
        entry
            .wants
            .retain(|want| want.is_of_peer() || matches!(want, Want::Envelope(_)));
        // An envelope that came during the check does not wait.
        entry
            .wants
            .make_contiguous()
            .sort_by_key(|want| want.rank().0);
        entry.stage = match std::mem::replace(&mut entry.stage, Stage::Queued) {
            Stage::Checking(payload) | Stage::Unsettled(payload) if payload.size() <= room => {
                Stage::Fetched(payload)
            }
            _ => Stage::Queued,
        };
    }

    /// Have the payload `id`, whose bytes are here, checked for the first
    /// want left that is not over and whose key has room for it. Returns
    /// false when there is none.
    fn check_next_want(&mut self, id: Txid, now: Instant) -> bool {
        loop {
            let first = self
                .entries
                .get(&id)
                .and_then(|entry| entry.wants.front().cloned());
            let Some(want) = first else {
                return false;
            };
            let key = want.peer_key();
            let has_room = !self.is_over(&want)
                && key.is_none_or(|key| self.ledger.begin(&key, self.work.worth(&key), now));
            let Some(entry) = self.entries.get_mut(&id) else {
                return false;
            };
            if !has_room {
                entry.wants.pop_front();
                continue;
            }
            entry.begun = key;
            match std::mem::replace(&mut entry.stage, Stage::Queued) {
                Stage::Checking(payload) | Stage::Unsettled(payload) => {
                    let is_local = matches!(want, Want::Own | Want::Given(_));
                    if is_local {
                        self.actions
                            .push(check_of(&want, &payload, true, Duration::ZERO));
                        entry.stage = Stage::Checking(payload);
                    } else {
                        entry.stage = Stage::Fetched(payload);
                    }
                    return true;
                }
                _ => return false,
            }
        }
    }

    /// Move the work on at `now`: give up on late peers, hand the service the
    /// next payload to check, fetch what there is room for, and see to the
    /// payloads announced for others and by others.
    pub fn advance(&mut self, now: Instant) {
        let late: Vec<(Txid, PeerId)> = self
            .entries
            .iter()
            .flat_map(|(id, entry)| entry.late_peers(now).into_iter().map(|peer| (*id, peer)))
            .collect();
        for (id, peer) in late {
            self.stalled(id, peer, now);
        }
        let given_up: Vec<Txid> = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.is_given_up(now))
            .map(|(id, _)| *id)
            .collect();
        for id in given_up {
            debug!("No peer delivered payload {id}");
            self.remove(&id, now);
        }
        self.answer_requests();
        self.run_errands(now);
        self.check_next(now);
        self.fetch_next(now);
        if self.is_ready()
            && self
                .asked
                .is_none_or(|asked| now.duration_since(asked) >= ASK_EVERY)
        {
            self.ledger.forget_old(now);
            // The one asked longest ago, never asked first.
            if let Some(peer) = self
                .peers
                .iter()
                .min_by_key(|(id, peer)| (peer.asked, **id))
                .map(|(id, _)| *id)
            {
                self.asked = Some(now);
                self.ask(peer, now);
            }
        }
    }

    /// Hand the service the best payload that is here, one at a time: an
    /// operator's own submissions do not wait behind the pool's.
    fn check_next(&mut self, now: Instant) {
        if self.checking.is_some() {
            return;
        }
        let next_height = self.next_height();
        let mut here: Vec<(Rank, Txid)> = self
            .entries
            .iter()
            .filter(|(_, entry)| matches!(entry.stage, Stage::Fetched(_)))
            .filter(|(_, entry)| !entry.is_early(next_height))
            .filter(|(_, entry)| !self.relaying.is_resting(entry.lane(), now))
            .map(|(id, entry)| (entry.rank(), *id))
            .collect();
        here.sort_unstable();
        for (_, id) in here {
            // One fetched for an envelope may go on for a note.
            if !self.begin_work(&id, now) {
                continue;
            }
            let delay = self.check_delay(&id);
            let Some(entry) = self.entries.get_mut(&id) else {
                continue;
            };
            let Some(want) = entry.wants.front() else {
                continue;
            };
            if matches!(want.lane(), Lane::Paid | Lane::Visitor) {
                self.relaying.begin_paid_check(now);
            }
            // One that a peer told of is announced as that peer said.
            let is_for_pool =
                want.is_visitors() || (!want.is_of_peer() && !entry.replies.is_empty());
            if let Stage::Fetched(payload) = std::mem::replace(&mut entry.stage, Stage::Queued) {
                self.actions
                    .push(check_of(want, &payload, is_for_pool, delay));
                entry.stage = Stage::Checking(payload);
                self.checking = Some(id);
                return;
            }
        }
    }

    /// Go on with the payloads there is room for, best first: fetch the rest
    /// of those whose first bytes are here, and ask for the first bytes of
    /// others. A question takes no room, so a peer that is slow to answer
    /// holds nothing up. None is asked while as many payloads as there is
    /// room for wait for their check. A peer is asked for one payload of a
    /// lane at a time.
    fn fetch_next(&mut self, now: Instant) {
        if !self.is_ready() {
            return;
        }
        let next_height = self.next_height();
        // For each lane, the payloads to check and those that are coming.
        let mut to_check = [0; LANES];
        let mut coming = [0; LANES];
        let mut busy: Vec<(PeerId, Lane)> = Vec::new();
        for entry in self.entries.values() {
            let lane = entry.lane();
            match &entry.stage {
                Stage::Asked(asked) => busy.extend(asked.iter().map(|(peer, _)| (*peer, lane))),
                Stage::Fetching(fetch) => {
                    busy.push((fetch.peer, lane));
                    coming[lane as usize] += usize::from(fetch.asked.is_some());
                }
                _ => to_check[lane as usize] += usize::from(entry.is_to_check(next_height)),
            }
        }
        let mut waiting: Vec<(Rank, Txid)> = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.is_paused() || entry.may_ask(next_height, now))
            .map(|(id, entry)| (entry.rank(), *id))
            .collect();
        waiting.sort_unstable();
        for (_, id) in waiting {
            let Some(entry) = self.entries.get_mut(&id) else {
                continue;
            };
            let lane = entry.lane();
            let room = if self.relaying.is_resting(lane, now) {
                0
            } else {
                lane.room()
            };
            if let Stage::Fetching(fetch) = &mut entry.stage {
                if to_check[lane as usize] + coming[lane as usize] < room {
                    coming[lane as usize] += 1;
                    fetch.started = now;
                    fetch.asked = Some(now);
                    let (peer, offset) = (fetch.peer, fetch.bytes.len() as u32);
                    self.send(peer, OutOfBandMessage::GetPayload { id, offset });
                }
                continue;
            }
            if to_check[lane as usize] >= room {
                continue;
            }
            let Some(peer) = self.next_source(&id, lane, &busy) else {
                continue;
            };
            if !self.begin_work(&id, now) {
                continue;
            }
            let Some(entry) = self.entries.get_mut(&id) else {
                continue;
            };
            match &mut entry.stage {
                Stage::Asked(asked) => asked.push((peer, now)),
                stage => *stage = Stage::Asked(vec![(peer, now)]),
            }
            self.send(peer, OutOfBandMessage::GetPayload { id, offset: 0 });
            busy.push((peer, lane));
        }
    }

    /// The peer to ask for the payload `id` next, of those not `busy` in its
    /// `lane`: the one that left the fewest undelivered since its last, then
    /// one this node dialed, then the one that announced it first.
    fn next_source(&self, id: &Txid, lane: Lane, busy: &[(PeerId, Lane)]) -> Option<PeerId> {
        self.entries
            .get(id)?
            .sources
            .iter()
            .map(|source| source.peer)
            .filter(|peer| !busy.contains(&(*peer, lane)))
            .min_by_key(|peer| {
                self.peers.get(peer).map_or((u32::MAX, true), |known| {
                    (known.stalls.saturating_add(known.misses), !known.is_dialed)
                })
            })
    }

    /// Hold the work on the payload `id` against the key whose note is the
    /// first that wants it; an envelope's is held against none. Returns false
    /// when that key has no room for it now. A key with nothing left leaves
    /// the payload to the next that announced it.
    fn begin_work(&mut self, id: &Txid, now: Instant) -> bool {
        let Some(entry) = self.entries.get(id) else {
            return false;
        };
        let key = entry.wants.front().and_then(Want::peer_key);
        let Some(key) = key.filter(|_| entry.begun != key) else {
            return true;
        };
        if self.key_allowance(&key, now).left() == 0 {
            self.drop_wants(id, now, |want| want.peer_key() == Some(key));
            return false;
        }
        let worth = self.work.worth(&key);
        if !self.ledger.begin(&key, worth, now) {
            return false;
        }
        if let Some(entry) = self.entries.get_mut(id) {
            entry.begun = Some(key);
        }
        true
    }
}

/// Make room for `key` in `map`, which holds [`MAX_REFUSED`] at most: the one
/// that is forgotten first goes, by the height `until` finds.
fn make_room<K: Copy + Eq + Hash, V>(map: &mut HashMap<K, V>, key: &K, until: impl Fn(&V) -> u32) {
    if map.len() < MAX_REFUSED || map.contains_key(key) {
        return;
    }
    let first = map
        .iter()
        .min_by_key(|(_, value)| until(value))
        .map(|(key, _)| *key);
    if let Some(first) = first {
        map.remove(&first);
    }
}

/// What to say of a payload that the service has dropped.
fn no_longer_kept() -> Refused {
    let reason = "it was here and is no longer kept: its time ran out, or another took its place";
    Refused::Rules(reason.to_string())
}

/// Whether a note expiring at `expiry` is taken when the next block is at
/// `next_height`: it can still be mined, and it ends within
/// [`MAX_EXPIRY_AHEAD`] blocks of the tip.
fn expiry_is_open(expiry: u32, next_height: u32) -> bool {
    expiry >= next_height && expiry < next_height.saturating_add(MAX_EXPIRY_AHEAD)
}

/// Whether `claim` is true of a payload of `size` bytes that pays `fee`: its
/// exact size, and a fee it pays.
fn check_claim(claim: &Claim, size: u64, fee: u64) -> Result<(), String> {
    if u64::from(claim.size) == size && claim.fee <= fee {
        return Ok(());
    }
    Err(format!(
        "its note claims {} sat for {} bytes, it pays {fee} sat for {size}",
        claim.fee, claim.size
    ))
}

/// The check `want` asks for `payload`, `after` a while. The operator's own
/// claims no fee; a claim at all has a payload held already answered as held.
fn check_of(want: &Want, payload: &Payload, is_for_pool: bool, after: Duration) -> Action {
    let claim = match want {
        Want::Own => u32::try_from(payload.size()).ok().map(|size| Claim {
            id: payload.id(),
            fee: 0,
            size,
            expiry: u32::MAX,
        }),
        Want::Given(note) | Want::Note(note) => Some(note.claim),
        Want::Relay(relay) => Some(relay.claim),
        Want::Envelope(_) => None,
    };
    Action::Check {
        payload: payload.clone(),
        route: want.route(),
        claim,
        is_for_pool,
        after,
    }
}

#[cfg(test)]
mod tests;
