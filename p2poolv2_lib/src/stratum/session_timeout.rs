// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::stratum::difficulty_adjuster::DifficultyAdjuster;
use crate::stratum::error::Error;
use crate::stratum::session::Session;
use crate::utils::time_provider::TimeProvider;
use std::net::SocketAddr;
use tracing::error;

/// Timeout period to wait for first share (seconds)
pub const FIRST_SHARE_TIMEOUT: u64 = 900;
/// Timeout period between two shares (seconds)
pub const INACTIVITY_TIMEOUT: u64 = 900;
/// Check for timeout ever interval period (seconds)
pub const MONITOR_INTERVAL: u64 = 1;

/// Checks for session timeouts based on initialization and inactivity periods
///
/// A session that has not submitted a share times out
/// [`FIRST_SHARE_TIMEOUT`] after it connected, whether or not it subscribed
/// and authorized; one that has times out [`INACTIVITY_TIMEOUT`] after its
/// last share. Before, an authorized session that never submitted a share
/// never timed out, and held its place under the connection cap until it
/// closed. `client_address` is the remote stratum client, included in
/// timeout logs.
pub fn check_session_timeouts<T: TimeProvider>(
    session: &Session<DifficultyAdjuster>,
    time_provider: &T,
    client_address: SocketAddr,
) -> Result<(), Error> {
    let (since, timeout, kind) = match session.last_share_time {
        Some(last_share_received_at) => (last_share_received_at, INACTIVITY_TIMEOUT, "Inactivity"),
        None => (session.connected_at, FIRST_SHARE_TIMEOUT, "First share"),
    };
    let elapsed = match time_provider.now().duration_since(since) {
        Ok(elapsed) => elapsed,
        Err(_) => {
            error!("Error retrieving the duration since the session's last activity");
            return Err(Error::TimeoutError);
        }
    };
    if elapsed >= tokio::time::Duration::from_secs(timeout) {
        error!("{kind} timeout for {client_address}");
        return Err(Error::TimeoutError);
    }
    Ok(())
}

#[cfg(test)]
mod timeout_test {
    use super::*;
    use crate::stratum::difficulty_adjuster::DifficultyAdjuster;
    use crate::stratum::error::Error;
    use crate::utils::time_provider::TestTimeProvider;
    use std::net::{IpAddr, Ipv4Addr};
    use std::time::{Duration, SystemTime};

    const TEST_CLIENT_ADDRESS: SocketAddr =
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 3333);

    #[test]
    fn test_inactivity_timeout_not_subscribed() {
        let mut test_time_provider = TestTimeProvider::new(SystemTime::now());
        let connection_time = test_time_provider.now();

        let mut session = Session::<DifficultyAdjuster>::new(1, 1, None, 0);
        session.subscribed = false;
        session.username = Some("miner".to_string());
        session.connected_at = connection_time;
        session.last_share_time = None;

        test_time_provider.set_since_epoch(test_time_provider.seconds_since_epoch() + 901); // One second more than first share timeout
        let result = check_session_timeouts(&session, &test_time_provider, TEST_CLIENT_ADDRESS);

        assert!(matches!(result, Err(Error::TimeoutError)));
    }

    #[test]
    fn test_inactivity_timeout_not_authorized() {
        let mut test_time_provider = TestTimeProvider::new(SystemTime::now());
        let connection_time = test_time_provider.now();

        let mut session = Session::<DifficultyAdjuster>::new(1, 1, None, 0);
        session.subscribed = true;
        session.username = None;
        session.connected_at = connection_time;
        session.last_share_time = None;

        test_time_provider.set_since_epoch(test_time_provider.seconds_since_epoch() + 901); // One second more than first share timeout
        let result = check_session_timeouts(&session, &test_time_provider, TEST_CLIENT_ADDRESS);

        assert!(matches!(result, Err(Error::TimeoutError)));
    }

    #[test]
    fn test_first_share_timeout() {
        let mut test_time_provider = TestTimeProvider::new(SystemTime::now());
        let connection_time = test_time_provider.now();

        let mut session = Session::<DifficultyAdjuster>::new(1, 1, None, 0);
        session.subscribed = true;
        session.username = Some("miner".to_string());
        session.connected_at = connection_time;
        session.last_share_time = Some(connection_time);

        test_time_provider.set_since_epoch(test_time_provider.seconds_since_epoch() + 901); // One second more than inactivity timeout
        let result = check_session_timeouts(&session, &test_time_provider, TEST_CLIENT_ADDRESS);

        assert!(matches!(result, Err(Error::TimeoutError)));
    }

    /// A session set up at `connected_at`, subscribed and authorized, that
    /// last shared at `last_share`.
    fn authorized_session(
        connected_at: SystemTime,
        last_share: Option<SystemTime>,
    ) -> Session<DifficultyAdjuster> {
        let mut session = Session::<DifficultyAdjuster>::new(1, 1, None, 0);
        session.subscribed = true;
        session.username = Some("miner".to_string());
        session.connected_at = connected_at;
        session.last_share_time = last_share;
        session
    }

    /// An authorized session that never submits a share times out
    /// `FIRST_SHARE_TIMEOUT` after it connected: kept one second before,
    /// closed at the deadline.
    #[test]
    fn an_authorized_session_without_shares_times_out_at_the_first_share_timeout() {
        // A whole second, so the deadlines fall on whole seconds.
        let mut time_provider =
            TestTimeProvider::new(SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000));
        let session = authorized_session(time_provider.now(), None);
        let start = time_provider.seconds_since_epoch();

        time_provider.set_since_epoch(start + FIRST_SHARE_TIMEOUT - 1);
        assert!(check_session_timeouts(&session, &time_provider, TEST_CLIENT_ADDRESS).is_ok());

        time_provider.set_since_epoch(start + FIRST_SHARE_TIMEOUT);
        assert!(matches!(
            check_session_timeouts(&session, &time_provider, TEST_CLIENT_ADDRESS),
            Err(Error::TimeoutError)
        ));
    }

    /// After a share the deadline is `INACTIVITY_TIMEOUT` after that share,
    /// not after connecting: a share 600 s in keeps the session one second
    /// before 600 s plus the timeout, and closes it then.
    #[test]
    fn a_share_moves_the_deadline_to_the_inactivity_timeout_after_it() {
        // A whole second, so the deadlines fall on whole seconds.
        let mut time_provider =
            TestTimeProvider::new(SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000));
        let connected_at = time_provider.now();
        let start = time_provider.seconds_since_epoch();
        time_provider.set_since_epoch(start + 600);
        let session = authorized_session(connected_at, Some(time_provider.now()));

        time_provider.set_since_epoch(start + 600 + INACTIVITY_TIMEOUT - 1);
        assert!(check_session_timeouts(&session, &time_provider, TEST_CLIENT_ADDRESS).is_ok());

        time_provider.set_since_epoch(start + 600 + INACTIVITY_TIMEOUT);
        assert!(matches!(
            check_session_timeouts(&session, &time_provider, TEST_CLIENT_ADDRESS),
            Err(Error::TimeoutError)
        ));
    }
}
