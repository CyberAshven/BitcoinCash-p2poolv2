// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

#[cfg(unix)]
use tokio::signal::unix::{self, SignalKind};

use std::process::ExitCode;
use tokio::{sync::watch, task::JoinHandle};
use tracing::info;

/// Reason for shutdown - used to determine exit code
/// Correct exit code will help service runners
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShutdownReason {
    /// No shutdown requested yet
    None,
    /// Clean shutdown from user signal (ctrl-c, SIGTERM, SIGHUP)
    Signal,
    /// Shutdown due to component error
    Error,
}

impl ShutdownReason {
    /// The exit code of a node that stops for this reason: success only when
    /// a signal asked for it.
    pub fn exit_code(self) -> ExitCode {
        if self == Self::Signal {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        }
    }
}

/// What `start` comes to, or the exit code for a stop that is asked for
/// first, also before this call. `start` is dropped then, where it waits.
pub(crate) async fn unless_stopped<T>(
    mut exit_receiver: watch::Receiver<ShutdownReason>,
    start: impl Future<Output = Result<T, ExitCode>>,
) -> Result<T, ExitCode> {
    tokio::select! {
        started = start => started,
        Ok(reason) = exit_receiver.wait_for(|reason| *reason != ShutdownReason::None) => {
            info!("Shutdown requested before the node had started, exiting.");
            Err(reason.exit_code())
        }
    }
}

#[cfg(unix)]
pub fn setup_signal_handler(exit_sender: watch::Sender<ShutdownReason>) -> JoinHandle<()> {
    let mut exit_receiver = exit_sender.subscribe();
    // future: improve this by implementing sigterm. Maybe usr1 and 2 for things like committing to disk
    tokio::spawn(async move {
        let mut hangup =
            unix::signal(SignalKind::hangup()).expect("Failed to listen to hangup signal");
        let mut terminate =
            unix::signal(SignalKind::terminate()).expect("Failed to listen to terminate signal");

        let sig = tokio::select! {
            _ = exit_receiver.changed() => None,
            _ = tokio::signal::ctrl_c() => Some(SignalKind::interrupt()),
            _ = hangup.recv() => Some(SignalKind::hangup()),
            _ = terminate.recv() => Some(SignalKind::terminate()),
        };

        if let Some(sig) = sig {
            info!("Received signal {sig:?}. Stopping...");
            let _ = exit_sender.send(ShutdownReason::Signal);
        };
    })
}

#[cfg(not(unix))]
pub fn setup_signal_handler(exit_sender: watch::Sender<ShutdownReason>) -> JoinHandle<()> {
    let mut exit_receiver = exit_sender.subscribe();
    tokio::spawn(async move {
        tokio::select! {
            _ = exit_receiver.changed() => {},
            _ = tokio::signal::ctrl_c() => {
                info!("Received ctrl-c signal. Stopping...");
                let _ = exit_sender.send(ShutdownReason::Signal);
            },
        };
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::watch;

    #[test]
    fn a_stop_by_signal_is_a_success() {
        assert_eq!(ShutdownReason::Signal.exit_code(), ExitCode::SUCCESS);
    }

    #[test]
    fn a_stop_because_of_an_error_is_a_failure() {
        assert_eq!(ShutdownReason::Error.exit_code(), ExitCode::FAILURE);
    }

    #[tokio::test]
    async fn a_start_that_nobody_stops_completes() {
        let exit_sender = watch::Sender::new(ShutdownReason::None);

        let started = unless_stopped(exit_sender.subscribe(), async { Ok("node") }).await;

        assert_eq!(started, Ok("node"));
    }

    /// Nobody is left who could ask for a stop.
    #[tokio::test]
    async fn a_start_goes_on_when_the_channel_closes() {
        let (exit_sender, exit_receiver) = watch::channel(ShutdownReason::None);
        drop(exit_sender);

        let started = unless_stopped(exit_receiver, async {
            tokio::task::yield_now().await;
            Ok("node")
        })
        .await;

        assert_eq!(started, Ok("node"));
    }

    #[tokio::test]
    async fn a_stop_from_before_ends_a_start_that_waits() {
        let exit_sender = watch::Sender::new(ShutdownReason::Signal);

        let started: Result<(), ExitCode> =
            unless_stopped(exit_sender.subscribe(), std::future::pending()).await;

        assert_eq!(started, Err(ExitCode::SUCCESS));
    }

    /// As when the miners' port is taken, while the headers are still learned.
    #[tokio::test]
    async fn a_worker_that_fails_ends_a_start_that_waits() {
        let exit_sender = watch::Sender::new(ShutdownReason::None);
        let exit_receiver = exit_sender.subscribe();

        let started: Result<(), ExitCode> = unless_stopped(exit_receiver, async {
            exit_sender.send(ShutdownReason::Error).unwrap();
            std::future::pending().await
        })
        .await;

        assert_eq!(started, Err(ExitCode::FAILURE));
    }

    #[tokio::test]
    async fn test_signal_handler_exits_on_shutdown_signal() {
        let (exit_sender, _) = watch::channel(ShutdownReason::None);
        let handle = setup_signal_handler(exit_sender.clone());

        // Send shutdown signal via the watch channel
        exit_sender.send(ShutdownReason::Signal).unwrap();

        // Handler should exit promptly
        let result = tokio::time::timeout(std::time::Duration::from_millis(100), handle).await;

        assert!(
            result.is_ok(),
            "Handler should exit when shutdown signal is sent"
        );
    }
}
