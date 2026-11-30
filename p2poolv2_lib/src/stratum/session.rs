// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::address::Address as P2PoolAddress;
use crate::stratum::work::level_policy::PayoutLevelChoice;
use crate::utils::time_provider::SystemTimeProvider;
use crate::{
    stratum::difficulty_adjuster::DifficultyAdjusterTrait, utils::time_provider::TimeProvider,
};
use bitcoin::secp256k1::rand::{self, Rng};
use p2poolv2_wallet::payout_address::PayoutAddress;
use p2poolv2_wallet::share_owner::ShareOwner;
use std::time::SystemTime;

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
    /// The operator's configured `minimum_difficulty`, kept so the job
    /// ceiling can be chosen against it (`session_ceiling_difficulty`).
    pub minimum_difficulty: u64,
}

impl<D: DifficultyAdjusterTrait> Session<D> {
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
            password: None,
            user_id: None,
            worker_id: None,
            difficulty_adjuster: D::new(start_difficulty, minimum_difficulty, maximum_difficulty),
            version_mask,
            suggested_difficulty: None,
            difficulty_from_password: false,
            connected_at: now,
            last_share_time: None,
            auth_failed_once: false,
            needs_first_notify: false,
            last_job_tip: None,
            merge_disclosure: false,
            minimum_difficulty,
        }
    }

    /// Hold the session at this job's share difficulty `ceiling`: down when
    /// the session sits above it, and up to the configured floor when the
    /// ceiling is at or above that floor and the session sits below it. A
    /// ceiling below the floor (the weak regime) only ever lowers, so the
    /// floor stays ignored while the chain is below it. Returns the
    /// difficulty the session moved to, `None` when it did not move.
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
}
