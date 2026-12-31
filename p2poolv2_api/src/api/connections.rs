// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The connections of the web port: how many it serves at once, and how long
//! a request may take to arrive.
//!
//! `axum::serve` limits neither. Its connections take their files from the
//! same process as the miners, the peers and the share store, so visitors
//! could leave none for those.

use axum::Router;
use hyper::server::conn::http1;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use p2poolv2_lib::utils::open_files::OPEN_FILES;
use p2poolv2_lib::utils::tcp_listener::TcpListenerSet;
use std::io;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use tokio::time::{Instant, timeout_at};
use tokio_util::io::InspectReader;
use tower_http::timeout::RequestBodyTimeout;
use tracing::{info, trace, warn};

/// A connection closes when the head of a request is not complete this long
/// after the connection opened or the last answer left, and when the body of
/// a request stands still this long. A program that asks every 30 seconds
/// keeps its connection, instead of asking just as it closes.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(35);

/// A warning whose cause lasts goes into the log this often.
const WARNING_INTERVAL: Duration = Duration::from_secs(60);

/// How many connections the web port serves at once in a process that may
/// open `open_files` files: a twentieth of them, counting [`OPEN_FILES`] at
/// most. Miners may take nine tenths, so another twentieth is left for the
/// share store, the peers and the logs.
pub(crate) fn connection_limit(open_files: u64) -> usize {
    (open_files.min(OPEN_FILES) / 20) as usize
}

/// Serve `app` on `listeners` until `stop` is set, with at most
/// `connection_limit` connections at once on all their addresses together.
///
/// A client beyond the limit waits in the system's queue, where it takes no
/// file of this process, and is served when a connection closes.
pub(crate) async fn serve(
    mut listeners: TcpListenerSet,
    app: Router,
    connection_limit: usize,
    stop: watch::Receiver<bool>,
) {
    let mut places = Places::new(connection_limit);
    let mut next_warning = Instant::now();
    while let Some(accepted) = tokio::select! {
        accepted = accept(&mut listeners, &mut places) => Some(accepted),
        () = stopped(stop.clone()) => None,
    } {
        match accepted {
            Ok(stream) => {
                tokio::spawn(serve_connection(stream, app.clone(), stopped(stop.clone())));
            }
            Err(error) => {
                if next_warning <= Instant::now() {
                    warn!("API server accept failed: {error}");
                    next_warning = Instant::now() + WARNING_INTERVAL;
                }
            }
        }
    }
    info!("API server stopped listening");
}

/// The places for connections. One that is taken is free again when its
/// permit drops.
struct Places {
    free: Arc<Semaphore>,
    total: usize,
    next_warning: Instant,
}

impl Places {
    fn new(total: usize) -> Self {
        Self {
            free: Arc::new(Semaphore::new(total)),
            total,
            next_warning: Instant::now(),
        }
    }

    /// Take a place as soon as one is free. For as long as none is, the log
    /// says so every [`WARNING_INTERVAL`].
    async fn take(&mut self) -> io::Result<OwnedSemaphorePermit> {
        loop {
            if self.free.available_permits() == 0 && self.next_warning <= Instant::now() {
                warn!(
                    "API server has {} connections, as many as it serves at once; \
                     others wait until one closes",
                    self.total
                );
                self.next_warning = Instant::now() + WARNING_INTERVAL;
            }
            let place = Arc::clone(&self.free).acquire_owned();
            if let Ok(place) = timeout_at(self.next_warning, place).await {
                return place.map_err(io::Error::other);
            }
        }
    }
}

/// Accept a connection once one of `places` is free.
///
/// The stream owns its place. An upgrade hands the stream to the task of the
/// WebSocket, and the place is free again only when that closes it.
async fn accept(
    listeners: &mut TcpListenerSet,
    places: &mut Places,
) -> io::Result<impl AsyncRead + AsyncWrite + Send + Unpin + use<>> {
    let place = places.take().await?;
    let (stream, _) = listeners.accept().await?;
    Ok(InspectReader::new(stream, move |_: &[u8]| {
        let _ = &place;
    }))
}

/// Answer the requests on `stream` until it closes. After `stopped` it still
/// gets the answer to a request that has arrived, and then closes.
///
/// This is hyper's HTTP/1 server itself: the one in `axum::serve` waits for
/// the first bytes of a connection without a time limit.
async fn serve_connection(
    stream: impl AsyncRead + AsyncWrite + Send + Unpin + 'static,
    app: Router,
    stopped: impl Future<Output = ()>,
) {
    let app = RequestBodyTimeout::new(app, REQUEST_TIMEOUT);
    let mut connection = pin!(
        http1::Builder::new()
            .timer(TokioTimer::new())
            .header_read_timeout(REQUEST_TIMEOUT)
            .serve_connection(TokioIo::new(stream), TowerToHyperService::new(app))
            .with_upgrades()
    );
    let served = tokio::select! {
        served = connection.as_mut() => served,
        () = stopped => {
            connection.as_mut().graceful_shutdown();
            connection.await
        }
    };
    if let Err(error) = served {
        trace!("API connection closed: {error}");
    }
}

/// Wait until `stop` is set or its sender is gone.
async fn stopped(mut stop: watch::Receiver<bool>) {
    let _ = stop.wait_for(|stopped| *stopped).await;
}

#[cfg(test)]
mod tests;
