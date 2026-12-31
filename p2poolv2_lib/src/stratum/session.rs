// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::accounting::stats::metrics::MetricsHandle;
use crate::address::Address as P2PoolAddress;
use crate::shares::coinbase_limit::CoinbaseLimit;
use crate::stratum::work::error::WorkError;
use crate::stratum::work::level_policy::PayoutLevelChoice;
use crate::stratum::work::prepared_notify::PreparedNotifyParams;
use crate::utils::time_provider::SystemTimeProvider;
use crate::{
    stratum::difficulty_adjuster::{DifficultyAdjusterTrait, SETTLING_SECONDS, SILENT_SECONDS},
    utils::time_provider::TimeProvider,
};
use bitcoin::secp256k1::rand::{self, Rng};
use p2poolv2_wallet::payout_address::PayoutAddress;
use p2poolv2_wallet::share_owner::ShareOwner;
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tracing::warn;

/// Use 4 byte extranonce1
pub const EXTRANONCE1_SIZE: usize = 4;
/// Use 8 byte extranonce2
pub const EXTRANONCE2_SIZE: usize = 8;

/// Manages each sessions for each miner connection.
///
/// Stores the session ID, extranonce1, and other session-related data.
pub struct Session<D: DifficultyAdjusterTrait> {
    /// Unique session ID
    pub id: String,
    /// extranonce1 in le. Sent to the miner, computed from the session ID
    pub enonce1: u32,
    /// Extranonce1 in le, as a hex string. Sent to miner.
    pub enonce1_hex: String,
    /// Did the mine subscribe already?
    pub subscribed: bool,
    /// Optional username of the miner, supplied by the miner, we just store it in session
    pub username: Option<String>,
    /// bitcoin address used as user identifier
    pub btcaddress: Option<String>,
    /// Parsed and network-checked bitcoin Address, set once at authorization time
    pub parsed_address: Option<PayoutAddress>,
    /// Share chain address from the `p2p=` password option, owning this miner's
    /// share coinbase outputs. Set once at authorization time. Distinct from
    /// `parsed_address`, which is the bitcoin payout address on the other chain.
    pub miner_address: Option<P2PoolAddress>,
    /// Share owner committed into the work notify. Taproot for Bitcoin, a
    /// 20-byte P2PKH hash for Bitcoin Cash. Set once at authorization.
    pub share_owner: Option<ShareOwner>,
    /// Bitcoin Cash donation in basis points, resolved from the miner login.
    /// `Some(0)` is an explicit opt-out; Bitcoin leaves this unset.
    pub donation: Option<u16>,
    /// Bitcoin Cash payout level choice from the miner login (`min-payout=`
    /// or `fee-tolerance=`). `None` takes the node's level.
    pub payout_level: Option<PayoutLevelChoice>,
    /// Set once the node has warned this session that it lowered the
    /// miner's payout level (`stratum::work::level_policy`), so the warning
    /// is logged once per session.
    pub payout_level_warned: bool,
    /// The longest coinbase the miner says it can read (`max-coinbase=`), as
    /// a limit its shares may set. Without the option it is none.
    pub coinbase_limit: CoinbaseLimit,
    /// Set once the node has warned this session that its jobs are longer
    /// than [`Self::coinbase_limit`]
    /// ([`Self::job_params`]).
    pub coinbase_limit_warned: bool,
    /// Worker name for the mining device
    pub workername: Option<String>,
    /// Optional password of the miner, supplied by the miner, we just store it in session
    pub password: Option<String>,
    /// User ID from the store
    pub user_id: Option<u64>,
    /// Worker ID from the store
    pub worker_id: Option<u64>,
    /// Difficulty adjuster for the session
    pub difficulty_adjuster: D,
    /// version_mask used in this session, defaults to one provided from config
    pub version_mask: i32,
    /// Difficulty suggested by the client
    pub suggested_difficulty: Option<u64>,
    /// True when the miner set its difficulty with `d=` or `th=` in the
    /// authorize password. An explicit password difficulty takes precedence
    /// over a later mining.suggest_difficulty, which firmware often sends
    /// automatically.
    pub difficulty_from_password: bool,
    /// Instant when the session was created
    pub connected_at: SystemTime,
    /// Instant when the last valid share was submitted
    pub last_share_time: Option<SystemTime>,
    /// When the session handed in its first hash that was accepted, `None`
    /// before that ([`Self::settled_hashrate`]).
    pub first_accepted_share: Option<SystemTime>,
    /// Authorization failed once
    pub auth_failed_once: bool,
    /// Set after authorization to trigger the first notify from the watch channel
    pub needs_first_notify: bool,
    /// Previous block hash and nBits of the last job sent to this miner. A
    /// job on another previous block, or with other nBits, is sent with
    /// `clean_jobs`.
    pub last_job_tip: Option<(String, String)>,
    /// The miner asked for `pickaxe-merge` in `mining.configure` and the
    /// node merge-mines tokens: each job's leaves and each token win's
    /// proof follow (`stratum::merge_disclosure`).
    pub merge_disclosure: bool,
    /// The operator's configured `minimum_difficulty`, the floor of the
    /// session wherever the job ceiling is not below it
    /// ([`Self::hold_share_difficulty_ceiling`]).
    pub minimum_difficulty: u64,
}

impl<D: DifficultyAdjusterTrait> Session<D> {
    /// The params of a job the pool builds from `prepared` for this session's
    /// miner: rebuilt for its own donation, payout address and coinbase limit
    /// (`PreparedNotifyParams::for_login`), or `None` when `prepared` is
    /// theirs as it is.
    ///
    /// Before share version 3 no share can keep the limit. The first time a
    /// job is then longer than the limit, a warning says so.
    pub(crate) fn job_params(
        &mut self,
        prepared: &PreparedNotifyParams,
    ) -> Result<Option<Arc<PreparedNotifyParams>>, WorkError> {
        let own = prepared.for_login(
            self.donation,
            self.parsed_address.as_ref(),
            self.coinbase_limit,
        )?;
        let params = own.as_deref().unwrap_or(prepared);
        if !self.coinbase_limit_warned && params.outgrows(self.coinbase_limit) {
            self.coinbase_limit_warned = true;
            warn!(
                "The device of {} may not read the pool's coinbase: it has {} bytes, and its \
                 max-coinbase= sets a limit of {}. The share chain keeps that limit from share \
                 version {} on, which its miners have not voted in yet",
                self.username.as_deref().unwrap_or("a miner"),
                params.coinbase_size(),
                self.coinbase_limit.bytes().unwrap_or_default(),
                crate::shares::share_version::BCH_SHARE_VERSION_3,
            );
        }
        Ok(own)
    }

    /// Creates a new session with the given minimum difficulty.
    pub fn new(
        start_difficulty: u64,
        minimum_difficulty: u64,
        maximum_difficulty: Option<u64>,
        version_mask: i32,
    ) -> Self {
        let id = Session::<D>::generate_id();
        let enonce1 = id.to_le();
        let now = SystemTimeProvider.now();
        Self {
            id: hex::encode(id.to_be_bytes()),
            enonce1,
            enonce1_hex: hex::encode(enonce1.to_le_bytes()),
            subscribed: false,
            username: None,
            workername: None,
            btcaddress: None,
            parsed_address: None,
            miner_address: None,
            share_owner: None,
            donation: None,
            payout_level: None,
            payout_level_warned: false,
            coinbase_limit: CoinbaseLimit::NONE,
            coinbase_limit_warned: false,
            password: None,
            user_id: None,
            worker_id: None,
            difficulty_adjuster: D::new(start_difficulty, minimum_difficulty, maximum_difficulty),
            version_mask,
            suggested_difficulty: None,
            difficulty_from_password: false,
            connected_at: now,
            last_share_time: None,
            first_accepted_share: None,
            auth_failed_once: false,
            needs_first_notify: false,
            last_job_tip: None,
            merge_disclosure: false,
            minimum_difficulty,
        }
    }

    /// Hold the session at `ceiling`, the difficulty from which its job pays
    /// the miner (`PreparedNotifyParams::session_ceiling_difficulty`): down
    /// when the session sits above it, and up to the configured floor when
    /// the ceiling is at or above that floor and the session sits below it. A
    /// ceiling below the floor only ever lowers: a floor above it would cost
    /// the miner part of its pay, so it stays ignored. Returns the difficulty
    /// the session moved to, `None` when it did not move.
    pub fn hold_share_difficulty_ceiling(&mut self, ceiling: Option<u64>) -> Option<u64> {
        let moved = self
            .difficulty_adjuster
            .set_share_difficulty_ceiling(ceiling);
        if moved.is_none()
            && let Some(ceiling) = ceiling
            && ceiling >= self.minimum_difficulty
            && self.difficulty_adjuster.get_current_difficulty() < self.minimum_difficulty
        {
            self.difficulty_adjuster
                .set_current_difficulty(self.minimum_difficulty);
            return Some(self.minimum_difficulty);
        }
        moved
    }

    /// The hashrate of the miner behind this session, by the payout address
    /// it authorized with, as the metrics actor last published it: all of
    /// that miner's connections together, so each gets the same heavier
    /// target.
    pub fn miner_hashrate(&self, metrics: &MetricsHandle) -> Option<f64> {
        self.btcaddress
            .as_deref()
            .and_then(|address| metrics.miner_hashrate(address))
    }

    /// `measured`, what the node measured for this session's miner
    /// ([`Self::miner_hashrate`]), once it says something about the device
    /// behind the session; `None` until then.
    ///
    /// That is more than [`SETTLING_SECONDS`] after the session's first
    /// accepted share. Before it the measure may be of other devices with the
    /// same payout address alone, or of too few shares. A session without an
    /// accepted share [`SILENT_SECONDS`] after it connected is known from then
    /// on: its miner is too slow for the difficulty it was given. A known
    /// miner stays known until the session ends, and one nothing was measured
    /// of counts as no hashrate at all.
    pub fn settled_hashrate(&self, measured: Option<f64>, now: SystemTime) -> Option<f64> {
        let silent_until = self.connected_at + Duration::from_secs_f64(SILENT_SECONDS);
        let known_after = match self.first_accepted_share {
            Some(first_accepted) if first_accepted < silent_until => {
                first_accepted + Duration::from_secs_f64(SETTLING_SECONDS)
            }
            _ => silent_until,
        };
        (now > known_after).then(|| measured.unwrap_or(0.0))
    }

    /// Generates a random session ID.
    fn generate_id() -> u32 {
        let mut rng = rand::thread_rng();
        rng.r#gen::<u32>()
    }
}

#[cfg(test)]
mod tests {
    use p2poolv2_config::DEFAULT_VERSION_MASK;

    use super::*;
    use crate::stratum::difficulty_adjuster::DifficultyAdjuster;

    /// A session that reads coinbases of 6,000 bytes, on a job of `prepared`
    /// params paying 400 miners on a share chain at `version`: whether its job
    /// fits it, and whether it was warned.
    fn job_for_a_short_reader(version: u32) -> (bool, bool) {
        let prepared = crate::test_utils::test_bch_prepared_at_version(400, version);
        let mut session = Session::<DifficultyAdjuster>::new(1, 1, None, DEFAULT_VERSION_MASK);
        session.coinbase_limit = CoinbaseLimit::at_most(6_000).unwrap();
        let own = session.job_params(&prepared).unwrap();
        let params = own.as_deref().unwrap_or(&prepared);
        (
            !params.outgrows(session.coinbase_limit),
            session.coinbase_limit_warned,
        )
    }

    #[test]
    fn from_share_version_three_a_job_fits_what_the_miner_reads() {
        assert_eq!(
            job_for_a_short_reader(crate::shares::share_version::BCH_SHARE_VERSION_3),
            (true, false)
        );
    }

    #[test]
    fn before_share_version_three_a_miner_is_warned_that_its_job_is_too_long() {
        assert_eq!(
            job_for_a_short_reader(crate::shares::share_version::BCH_SHARE_VERSION_2),
            (false, true)
        );
    }

    #[test]
    fn test_new_session() {
        let min_difficulty = 1000;
        let start_difficulty = 100;
        let session = Session::<DifficultyAdjuster>::new(
            start_difficulty,
            min_difficulty,
            Some(2000),
            DEFAULT_VERSION_MASK,
        );

        assert_eq!(
            session.difficulty_adjuster.pool_minimum_difficulty,
            min_difficulty
        );
        assert_eq!(
            session.difficulty_adjuster.current_difficulty,
            start_difficulty
        );
        assert_ne!(session.id, "");

        // Verify that id and enonce1_hex are reverse encodings of each other
        let id_bytes = hex::decode(&session.id).unwrap();
        let enonce1_hex_bytes = hex::decode(&session.enonce1_hex).unwrap();
        assert_eq!(
            id_bytes,
            enonce1_hex_bytes.iter().rev().cloned().collect::<Vec<_>>()
        );

        // session.id is BE encoded
        assert_eq!(
            session.enonce1,
            u32::from_be_bytes(
                hex::decode(session.id)
                    .unwrap()
                    .as_slice()
                    .try_into()
                    .unwrap()
            )
        );

        // session.enonce1 is LE encoded
        assert_eq!(
            session.enonce1,
            u32::from_le_bytes(
                hex::decode(&session.enonce1_hex)
                    .unwrap()
                    .try_into()
                    .unwrap()
            )
        );
        assert!(!session.subscribed);
        assert_eq!(session.donation, None);
    }

    #[test]
    fn test_get_current_difficulty() {
        let session =
            Session::<DifficultyAdjuster>::new(100, 2000, Some(3000), DEFAULT_VERSION_MASK);

        assert_eq!(session.difficulty_adjuster.current_difficulty, 100);
    }

    /// A seed below the floor comes up to it when the ceiling is at or
    /// above the floor: the lift half of `clamp(seed, floor, chain)`.
    #[test]
    fn hold_lifts_a_session_below_the_floor_to_the_floor() {
        let mut session = Session::<DifficultyAdjuster>::new(300, 500, None, DEFAULT_VERSION_MASK);

        assert_eq!(
            session.hold_share_difficulty_ceiling(Some(16307)),
            Some(500)
        );
        assert_eq!(session.difficulty_adjuster.current_difficulty, 500);
    }

    /// A seed above the chain comes down to it: the chain half of
    /// `clamp(seed, floor, chain)`.
    #[test]
    fn hold_lowers_a_session_above_the_chain_to_the_chain() {
        let mut session = Session::<DifficultyAdjuster>::new(5000, 500, None, DEFAULT_VERSION_MASK);

        assert_eq!(
            session.hold_share_difficulty_ceiling(Some(2000)),
            Some(2000)
        );
        assert_eq!(session.difficulty_adjuster.current_difficulty, 2000);
    }

    /// A seed inside both the floor and the chain stands: the connect rule
    /// reports no move.
    #[test]
    fn hold_leaves_a_seed_between_the_floor_and_the_chain() {
        let mut session = Session::<DifficultyAdjuster>::new(776, 500, None, DEFAULT_VERSION_MASK);

        assert_eq!(session.hold_share_difficulty_ceiling(Some(16307)), None);
        assert_eq!(session.difficulty_adjuster.current_difficulty, 776);
    }

    /// A ceiling below the floor (the weak regime) only ever lowers: the
    /// floor must not raise a session above the chain's own weight.
    #[test]
    fn hold_never_lifts_a_session_to_a_ceiling_below_the_floor() {
        let mut session = Session::<DifficultyAdjuster>::new(300, 500, None, DEFAULT_VERSION_MASK);

        assert_eq!(session.hold_share_difficulty_ceiling(Some(4)), Some(4));
        assert_eq!(session.difficulty_adjuster.current_difficulty, 4);
    }

    /// For 30 seconds after the first accepted share the hashrate is not
    /// known: what the node measures for the address may still be other,
    /// smaller devices of the same miner.
    #[test]
    fn a_miner_is_not_known_30_seconds_after_its_first_accepted_share() {
        let mut session = Session::<DifficultyAdjuster>::new(1000, 1, None, DEFAULT_VERSION_MASK);
        let now = SystemTime::now();
        session.first_accepted_share = Some(now - Duration::from_secs(30));

        assert_eq!(session.settled_hashrate(Some(1.0e12), now), None);
    }

    /// After that it is what the node measures for the address.
    #[test]
    fn a_miner_has_its_measured_hashrate_31_seconds_after_its_first_accepted_share() {
        let mut session = Session::<DifficultyAdjuster>::new(1000, 1, None, DEFAULT_VERSION_MASK);
        let now = SystemTime::now();
        session.first_accepted_share = Some(now - Duration::from_secs(31));

        assert_eq!(session.settled_hashrate(Some(1.0e12), now), Some(1.0e12));
    }

    /// A miner so slow that nothing of it is in the measured window is known
    /// to be slow, which is not the same as not known.
    #[test]
    fn a_settled_miner_the_node_measured_nothing_of_counts_as_slow() {
        let mut session = Session::<DifficultyAdjuster>::new(1000, 1, None, DEFAULT_VERSION_MASK);
        let now = SystemTime::now();
        session.first_accepted_share = Some(now - Duration::from_secs(3600));

        assert_eq!(session.settled_hashrate(None, now), Some(0.0));
    }

    /// A hash that misses every target the session was given took no work to
    /// find. Vardiff counts it all the same, but it tells nothing about the
    /// miner.
    #[test]
    fn a_refused_submission_does_not_make_a_miner_known() {
        let mut session = Session::<DifficultyAdjuster>::new(1000, 1, None, DEFAULT_VERSION_MASK);
        let now = SystemTime::now();
        session.connected_at = now - Duration::from_secs(60);
        session.difficulty_adjuster.first_share_timestamp = Some(now - Duration::from_secs(60));

        assert_eq!(session.settled_hashrate(None, now), None);
    }

    /// A device that has handed in nothing for two minutes may still be
    /// starting.
    #[test]
    fn a_silent_miner_is_not_known_120_seconds_after_it_connected() {
        let mut session = Session::<DifficultyAdjuster>::new(1000, 1, None, DEFAULT_VERSION_MASK);
        let now = SystemTime::now();
        session.connected_at = now - Duration::from_secs(120);

        assert_eq!(session.settled_hashrate(None, now), None);
    }

    /// After that it is a device too slow for the difficulty it was given.
    #[test]
    fn a_silent_miner_counts_as_slow_121_seconds_after_it_connected() {
        let mut session = Session::<DifficultyAdjuster>::new(1000, 1, None, DEFAULT_VERSION_MASK);
        let now = SystemTime::now();
        session.connected_at = now - Duration::from_secs(121);

        assert_eq!(session.settled_hashrate(None, now), Some(0.0));
    }

    /// The first share of a miner already known as slow does not make it
    /// unknown again, which would take it back up to the operator's floor.
    #[test]
    fn a_silent_miner_stays_known_when_its_first_share_comes() {
        let mut session = Session::<DifficultyAdjuster>::new(1000, 1, None, DEFAULT_VERSION_MASK);
        let now = SystemTime::now();
        session.connected_at = now - Duration::from_secs(130);
        session.first_accepted_share = Some(now - Duration::from_secs(10));

        assert_eq!(session.settled_hashrate(None, now), Some(0.0));
    }

    /// A first share a second before the two minutes are over is measured for
    /// its 30 seconds like any other.
    #[test]
    fn a_first_share_within_two_minutes_is_measured_for_30_seconds() {
        let mut session = Session::<DifficultyAdjuster>::new(1000, 1, None, DEFAULT_VERSION_MASK);
        let now = SystemTime::now();
        session.connected_at = now - Duration::from_secs(129);
        session.first_accepted_share = Some(now - Duration::from_secs(10));

        assert_eq!(session.settled_hashrate(None, now), None);
    }
}
