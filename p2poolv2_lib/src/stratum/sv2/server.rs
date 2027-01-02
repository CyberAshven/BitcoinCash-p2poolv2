// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Local Stratum V2 listener.
//!
//! Connections use authenticated Noise when an authority is configured.
//! Job Declaration
//! and Mining are separate connections that share one [`super::JobRegistry`].
//! A Mining connection may also open standard and extended channels, which
//! get a job for every template the SV1 server sees (see `super::mining`).

use super::large_templates::{
    CHAIN_MAX_TX_SIZE, LARGE_TEMPLATES_EXTENSION, SET_CUSTOM_MINING_JOB_COINBASE_OUTPUTS,
};
use super::mining::{
    MiningChannels, WORKER_TRACKING_EXTENSION, custom_job_error, is_mining_channel_message,
};
use super::noise::NoiseTransport;
use super::payout_outputs::{PAYOUT_OUTPUTS_EXTENSION, VERIFY_PAYOUT_OUTPUTS};
use super::printable::check_printable;
use super::session::{
    JobRegistry, PoolTransactionCache, Sv2Connection, Sv2Message, WithoutLargeTemplates,
    encode_extension_frame,
};
use crate::accounting::payout::AnchorWeights;
use crate::config::Sv2Authority;
use crate::shares::merge_mining::MergeMiningCommitment;
use crate::stratum::merge_disclosure::{
    EXTENSIONS_NEGOTIATION, MERGE_DISCLOSURE_EXTENSION, REQUEST_EXTENSIONS,
    REQUEST_EXTENSIONS_ERROR, REQUEST_EXTENSIONS_SUCCESS, extensions_error_payload,
    extensions_payload, requested_extensions,
};
use crate::stratum::server::StratumContext;
use crate::stratum::work::prepared_notify::PreparedNotifyParams;
use crate::utils::tcp_listener::TcpListenerSet;
use binary_sv2::Deserialize;
use job_declaration_sv2::{
    AllocateMiningJobToken, MESSAGE_TYPE_ALLOCATE_MINING_JOB_TOKEN,
    MESSAGE_TYPE_DECLARE_MINING_JOB, MESSAGE_TYPE_PROVIDE_MISSING_TRANSACTIONS_SUCCESS,
    MESSAGE_TYPE_PUSH_SOLUTION,
};
use mining_sv2::{
    MESSAGE_TYPE_SET_CUSTOM_MINING_JOB, MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED,
    MESSAGE_TYPE_SUBMIT_SHARES_STANDARD, SetCustomMiningJob,
};
use std::future;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep_until, timeout};
use tracing::{debug, error, warn};

/// Time a client has to complete the Noise handshake after connecting.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Time a connection may go without work before it is closed: from
/// connecting to its first work message, and between two work messages
/// ([`is_work`]). The same 900 s the Stratum V1 server gives a session to
/// submit its first share and between two shares. Without it a client that
/// connects and stays silent, or only sets up, held its permit under the
/// shared connection cap until it closed, and enough of them refused every
/// new miner.
const IDLE_TIMEOUT: Duration = Duration::from_secs(900);

/// Time a client has to take one message. Nothing else of its connection
/// happens meanwhile, so the messages that came behind the answered one wait
/// as well, and [`IDLE_TIMEOUT`] is not looked at. The longest message is a
/// job whose coinbase fills its 1,000,000 bytes, which a link of 34 kB/s
/// carries in this time. Jobs come more often than that, so a slower client
/// could not keep up with them.
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a stop waits for the connections to end. Each finishes the share
/// it has, which takes longest for a found block on its way to the Bitcoin
/// node.
const CONNECTIONS_END_WAIT: Duration = Duration::from_secs(5);

/// Watch channel the SV1 notifier publishes prepared templates on.
pub(crate) type TemplateReceiver = watch::Receiver<Option<Arc<PreparedNotifyParams>>>;

/// What a listener needs to serve Mining Protocol channels: the SV1 stratum
/// context, the version-rolling mask, and the template watch.
pub(crate) struct Sv2Mining {
    pub ctx: StratumContext,
    pub version_mask: i32,
    pub template_rx: TemplateReceiver,
}

/// Bind the Stratum V2 listener on every address `hostname:port` resolves
/// to, all on one port.
///
/// A host name such as `localhost` works as well as an IP literal, and one
/// that resolves to both IPv4 and IPv6 serves both, as the Stratum V1, TLS,
/// Electrum and API listeners do. An address that fails to bind is logged
/// and skipped; an error here means no address bound, so the node has no
/// SV2 socket and the caller should stop.
pub async fn bind(hostname: &str, port: u16) -> Result<TcpListenerSet, std::io::Error> {
    TcpListenerSet::bind(hostname, port, "Stratum V2").await
}

/// Serve `listener` until `shutdown` changes or its sender is dropped, and
/// return once its connections have ended ([`let_connections_end`]).
///
/// `merge_mining` is `Some` for Bitcoin Cash, where every allocated job token
/// carries the AuxPoW commitment output. Bitcoin passes `None`. `mining` is
/// `None` when the listener only speaks Job Declaration. With `authority`,
/// every connection must complete the Noise NX handshake signed by that key
/// before any message; without it frames are unencrypted, which the
/// specification allows only between local roles. `anchor_weights` is the
/// share-chain window a `VerifyPayoutOutputs` request is recomputed from;
/// `None` when this node does not pay from that window. A failed accept is
/// logged and the listener keeps serving, after the pause
/// [`TcpListenerSet::accept`] makes.
///
/// Each connection holds a permit from `connection_limit`, the semaphore the
/// SV1 server takes its own permits from, so the two ports share one
/// connection cap. A connection arriving with no permit left is closed.
///
/// On a Bitcoin Cash node a Job Declaration connection, and a Mining
/// connection that selects its own work, is served only once it negotiates
/// the large templates extension (`0x4C54`); each one refused for want of it
/// is logged as a warning naming its address
/// (`Sv2Connection::refuse_without_large_templates`).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn serve<ShutdownSignal>(
    mut listener: TcpListenerSet,
    connection_limit: Arc<Semaphore>,
    pool_transactions: PoolTransactionCache,
    merge_mining: Option<MergeMiningCommitment>,
    mining: Option<Sv2Mining>,
    authority: Option<Sv2Authority>,
    anchor_weights: Option<Arc<dyn AnchorWeights>>,
    takes_coinbase_only: bool,
    mut shutdown: watch::Receiver<ShutdownSignal>,
) where
    ShutdownSignal: Send + Sync + 'static,
{
    let registry = Arc::new(Mutex::new(
        JobRegistry::new(pool_transactions, merge_mining).with_coinbase_only(takes_coinbase_only),
    ));
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, peer)) => {
                        let permit = match Arc::clone(&connection_limit).try_acquire_owned() {
                            Ok(permit) => permit,
                            Err(_) => {
                                debug!("Stratum connection limit reached, rejecting SV2 {peer}");
                                continue;
                            }
                        };
                        let connection_mining = mining.as_ref().map(|services| Sv2Mining {
                            ctx: services.ctx.clone(),
                            version_mask: services.version_mask,
                            template_rx: services.template_rx.clone(),
                        });
                        connections.spawn(handle_connection(
                            stream,
                            peer,
                            permit,
                            Arc::clone(&registry),
                            connection_mining,
                            authority,
                            anchor_weights.clone(),
                            shutdown.clone(),
                        ));
                    }
                    Err(accept_error) => error!("Stratum V2 accept failed: {accept_error}"),
                }
            }
            Some(_) = connections.join_next() => {}
            _ = shutdown.changed() => break,
        }
    }
    drop(listener);
    let_connections_end(connections).await;
}

/// Wait until every connection has ended, and cut off the ones that have not
/// after [`CONNECTIONS_END_WAIT`].
async fn let_connections_end(mut connections: JoinSet<()>) {
    let all_ended = async { while connections.join_next().await.is_some() {} };
    if timeout(CONNECTIONS_END_WAIT, all_ended).await.is_err() {
        warn!(
            "Stratum V2 connections did not end within {CONNECTIONS_END_WAIT:?}, cutting off {}",
            connections.len()
        );
    }
}

/// Serve one connection until it closes, fails, or the listener stops.
///
/// `peer` is the client's address, which a refusal for want of the large
/// templates extension names in its warning. `_permit` is the connection's
/// place under the shared cap, released when
/// this returns. A Noise handshake that does not finish within
/// [`HANDSHAKE_TIMEOUT`] closes the connection, so an idle socket cannot
/// hold a permit before it has proven it speaks SV2. After that a connection
/// that sends no work message ([`is_work`]) for [`IDLE_TIMEOUT`], counted
/// from connecting and then from its last work message, is closed too:
/// setting up, opening channels or updating them keeps no connection open.
#[allow(clippy::too_many_arguments)]
async fn handle_connection<ShutdownSignal>(
    mut stream: TcpStream,
    peer: SocketAddr,
    _permit: OwnedSemaphorePermit,
    registry: Arc<Mutex<JobRegistry>>,
    mining: Option<Sv2Mining>,
    authority: Option<Sv2Authority>,
    anchor_weights: Option<Arc<dyn AnchorWeights>>,
    mut shutdown: watch::Receiver<ShutdownSignal>,
) {
    let mut idle_deadline = Instant::now() + IDLE_TIMEOUT;
    let mut noise = match authority {
        Some(authority) => {
            let handshake = NoiseTransport::accept(&mut stream, &authority);
            let shaken = tokio::select! {
                shaken = timeout(HANDSHAKE_TIMEOUT, handshake) => shaken,
                _ = shutdown.changed() => return,
            };
            match shaken {
                Ok(Ok(transport)) => Some(transport),
                Ok(Err(handshake_error)) => {
                    debug!("Stratum V2 handshake failed: {handshake_error}");
                    return;
                }
                Err(_) => {
                    debug!("Stratum V2 handshake timed out");
                    return;
                }
            }
        }
        None => None,
    };
    let mut connection = Sv2Connection::new(registry).with_peer(peer);
    let (mut template_rx, mut channels) = match mining {
        Some(services) => (
            Some(services.template_rx),
            Some(MiningChannels::new(services.ctx, services.version_mask)),
        ),
        None => (None, None),
    };
    let (mut reader, mut writer) = stream.into_split();
    let mut buffer = vec![0u8; 4096];
    loop {
        let frames = tokio::select! {
            read = reader.read(&mut buffer) => {
                let count = match read {
                    Ok(0) | Err(_) => break,
                    Ok(count) => count,
                };
                let messages = match noise.as_mut() {
                    Some(transport) => transport.decode(&buffer[..count]),
                    None => connection.decode(&buffer[..count]),
                };
                let messages = match messages {
                    Ok(messages) => messages,
                    Err(reason) => {
                        debug!("Closing the Stratum V2 connection of {peer}: {reason}");
                        break;
                    }
                };
                let worked = messages
                    .iter()
                    .any(|message| is_work(message.extension_type, message.message_type));
                let answered = answer_in_turn(
                    &mut connection,
                    channels.as_mut(),
                    template_rx.as_ref(),
                    anchor_weights.as_deref(),
                    messages,
                    noise.as_mut(),
                    &mut writer,
                    &mut shutdown,
                )
                .await;
                match answered {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(reason) => {
                        debug!("Closing the Stratum V2 connection of {peer}: {reason}");
                        break;
                    }
                }
                if worked {
                    idle_deadline = Instant::now() + IDLE_TIMEOUT;
                }
                Vec::new()
            }
            prepared = next_template(template_rx.as_mut()) => {
                match (prepared, channels.as_mut()) {
                    (Some(prepared), Some(channels)) => {
                        let mut frames = channels.on_template(&prepared).await;
                        match connection.on_template(&prepared) {
                            Ok(stale) => frames.extend(stale),
                            Err(_) => break,
                        }
                        frames
                    }
                    (None, Some(_)) => break,
                    _ => Vec::new(),
                }
            }
            _ = shutdown.changed() => break,
            () = sleep_until(idle_deadline) => {
                debug!("Closing a Stratum V2 connection with no work for {IDLE_TIMEOUT:?}");
                break;
            }
        };
        if !write_frames(frames, noise.as_mut(), &mut writer, &mut shutdown).await {
            break;
        }
    }
    if let Some(channels) = channels.as_mut() {
        channels.close_all().await;
    }
}

/// Answer each of `messages`, and return whether the connection goes on.
///
/// The answer to one message is written before the next message is handled.
/// An error closes the connection; what was answered before it has been sent.
///
/// When an answer cannot be written, because the client is gone or does not
/// take it, or the node stops, the connection ends, but the messages behind it
/// are still handled without an answer: a share or a solution among them may
/// be a block. Only a request for a job token is left out, as nobody would
/// receive the token.
#[allow(clippy::too_many_arguments)]
async fn answer_in_turn<ShutdownSignal>(
    connection: &mut Sv2Connection,
    mut channels: Option<&mut MiningChannels>,
    template_rx: Option<&TemplateReceiver>,
    anchor_weights: Option<&dyn AnchorWeights>,
    messages: Vec<Sv2Message>,
    mut noise: Option<&mut NoiseTransport>,
    writer: &mut (impl AsyncWrite + Unpin),
    shutdown: &mut watch::Receiver<ShutdownSignal>,
) -> Result<bool, String> {
    let mut writable = true;
    for message in messages {
        let asks_for_token = message.extension_type == 0
            && message.message_type == MESSAGE_TYPE_ALLOCATE_MINING_JOB_TOKEN;
        if !writable && asks_for_token {
            continue;
        }
        let frames = handle_messages(
            connection,
            channels.as_deref_mut(),
            template_rx,
            anchor_weights,
            vec![message],
        )
        .await?;
        writable = writable && write_frames(frames, noise.as_deref_mut(), writer, shutdown).await;
        // A `SetupConnection.Error`, or a refusal for want of `0x4C54`,
        // ends the connection once it is written.
        if connection.is_closing() {
            return Ok(false);
        }
    }
    Ok(writable)
}

/// Write `frames` in order, encrypted on a connection with `noise`, and
/// return whether the connection goes on.
async fn write_frames<ShutdownSignal>(
    frames: Vec<Vec<u8>>,
    mut noise: Option<&mut NoiseTransport>,
    writer: &mut (impl AsyncWrite + Unpin),
    shutdown: &mut watch::Receiver<ShutdownSignal>,
) -> bool {
    for frame in frames {
        let wire = match noise.as_deref_mut() {
            Some(transport) => match transport.encrypt(frame) {
                Ok(encrypted) => encrypted,
                Err(_) => return false,
            },
            None => frame,
        };
        if !write_frame(writer, &wire, shutdown).await {
            return false;
        }
    }
    true
}

/// Write one frame to the client and return whether the connection goes on.
///
/// A client that reads gets its answer although the listener stops. One that
/// does not read would hold up the stop, so its connection ends. Without a
/// stop it ends after [`WRITE_TIMEOUT`].
async fn write_frame<ShutdownSignal>(
    writer: &mut (impl AsyncWrite + Unpin),
    wire: &[u8],
    shutdown: &mut watch::Receiver<ShutdownSignal>,
) -> bool {
    tokio::select! {
        biased;
        written = timeout(WRITE_TIMEOUT, writer.write_all(wire)) => match written {
            Ok(written) => written.is_ok(),
            Err(_) => {
                debug!("A Stratum V2 client did not take a message within {WRITE_TIMEOUT:?}");
                false
            }
        },
        _ = shutdown.changed() => false,
    }
}

/// Whether a message is work, which keeps its connection open for another
/// [`IDLE_TIMEOUT`]: a share submission or a custom job on a Mining
/// connection, and on a Job Declaration connection a token allocation, a job
/// declaration, the transactions it was missing, a pushed solution, or a
/// message of the requested payout outputs (`0x5052`) or large templates
/// (`0x4C54`) extension. Setting up, the extensions negotiation, opening,
/// updating and closing channels are not work: a client that only does them
/// mines nothing.
fn is_work(extension_type: u16, message_type: u8) -> bool {
    match extension_type {
        0 => matches!(
            message_type,
            MESSAGE_TYPE_SUBMIT_SHARES_STANDARD
                | MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED
                | MESSAGE_TYPE_SET_CUSTOM_MINING_JOB
                | MESSAGE_TYPE_ALLOCATE_MINING_JOB_TOKEN
                | MESSAGE_TYPE_DECLARE_MINING_JOB
                | MESSAGE_TYPE_PROVIDE_MISSING_TRANSACTIONS_SUCCESS
                | MESSAGE_TYPE_PUSH_SOLUTION
        ),
        PAYOUT_OUTPUTS_EXTENSION | LARGE_TEMPLATES_EXTENSION => true,
        _ => false,
    }
}

/// Answer a `RequestExtensions` (`0x0001`, `0x00`).
///
/// - The merge-mining disclosure extension (`0x4D4D`) is granted when asked
///   for on a connection with mining channels, whenever it comes after
///   `SetupConnection`, as Pickaxe's specification of it allows.
/// - Worker-Specific Hashrate Tracking (`0x0002`) is granted when asked for
///   on a Mining connection before its first mining channel message, as the
///   extensions negotiation orders. The node never requires it.
/// - The requested payout outputs extension (`0x5052`) is granted when asked
///   for on a Job Declaration connection of a Bitcoin Cash node whose
///   listener serves mining. Without mining the node can neither resolve a
///   token's identity nor watch templates for `PayoutOutputsStale`, so it
///   does not offer `0x5052`.
/// - The large templates extension (`0x4C54`) is granted as
///   `Sv2Connection::grant_large_templates` says.
///
/// The answer is `RequestExtensions.Success` with the granted extensions,
/// leaving every other one out. A Job Declaration or work-selection Mining
/// connection on a Bitcoin Cash node must ask for `0x4C54`
/// (`Sv2Connection::requires_large_templates`, CHIP-2026-12 Serving Bitcoin
/// Cash): one that does not gets `RequestExtensions.Error` requiring it,
/// grants nothing, is logged as a warning naming its address and what it
/// asked for (`Sv2Connection::refuse_without_large_templates`), and is
/// closed after the answer. Otherwise, when a request
/// asks for extensions and none is granted, the answer is
/// `RequestExtensions.Error` with all of them unsupported and none required,
/// as the negotiation requires; the client mines on without them. A request
/// before `SetupConnection`, or one that is not exactly one request, closes
/// the connection.
fn negotiate_extensions(
    connection: &mut Sv2Connection,
    mut channels: Option<&mut MiningChannels>,
    payload: &[u8],
) -> Result<Vec<Vec<u8>>, String> {
    if !connection.is_set_up() {
        return Err("extensions requested before SetupConnection".to_string());
    }
    let (request, asked) = requested_extensions(payload).ok_or("malformed RequestExtensions")?;
    let serves_mining = channels.is_some();
    if !asked.contains(&LARGE_TEMPLATES_EXTENSION) && connection.requires_large_templates() {
        let supported = |id: &u16| match *id {
            MERGE_DISCLOSURE_EXTENSION => serves_mining,
            WORKER_TRACKING_EXTENSION => serves_mining && connection.is_mining(),
            PAYOUT_OUTPUTS_EXTENSION => serves_mining && !connection.is_mining(),
            LARGE_TEMPLATES_EXTENSION => true,
            _ => false,
        };
        let unsupported = asked
            .iter()
            .copied()
            .filter(|id| !supported(id))
            .collect::<Vec<_>>();
        return Ok(vec![connection.refuse_without_large_templates(
            request,
            &unsupported,
            WithoutLargeTemplates::Requested(&asked),
        )?]);
    }
    let mut granted = Vec::with_capacity(4);
    if let Some(channels) = channels.as_deref_mut()
        && asked.contains(&MERGE_DISCLOSURE_EXTENSION)
    {
        channels.grant_merge_disclosure();
        granted.push(MERGE_DISCLOSURE_EXTENSION);
    }
    if let Some(channels) = channels.as_deref_mut()
        && connection.is_mining()
        && asked.contains(&WORKER_TRACKING_EXTENSION)
        && channels.grant_worker_tracking()
    {
        granted.push(WORKER_TRACKING_EXTENSION);
    }
    if serves_mining
        && asked.contains(&PAYOUT_OUTPUTS_EXTENSION)
        && connection.grant_payout_outputs()
    {
        granted.push(PAYOUT_OUTPUTS_EXTENSION);
    }
    if asked.contains(&LARGE_TEMPLATES_EXTENSION) && connection.grant_large_templates() {
        if connection.is_mining()
            && let Some(channels) = channels
        {
            channels.grant_large_templates();
        }
        granted.push(LARGE_TEMPLATES_EXTENSION);
    }
    connection.negotiated();
    if granted.is_empty() && !asked.is_empty() {
        return Ok(vec![encode_extension_frame(
            EXTENSIONS_NEGOTIATION,
            REQUEST_EXTENSIONS_ERROR,
            false,
            &extensions_error_payload(request, &asked),
        )?]);
    }
    Ok(vec![encode_extension_frame(
        EXTENSIONS_NEGOTIATION,
        REQUEST_EXTENSIONS_SUCCESS,
        false,
        &extensions_payload(request, &granted),
    )?])
}

/// Answer each complete message.
///
/// Mining channel messages need a connection that set up the Mining Protocol
/// on a listener with mining enabled; anything else is an error that closes
/// the connection. The extension messages taken are the extensions
/// negotiation's request (`negotiate_extensions`) and, on a connection that
/// negotiated it, `RequestPayoutOutputs` and `VerifyPayoutOutputs`
/// (`super::payout_outputs`); a message of another extension closes the
/// connection.
///
/// An allocation's `user_identifier` is resolved here, as a mining channel's
/// identity, so the token can remember whom its payout outputs pay.
async fn handle_messages(
    connection: &mut Sv2Connection,
    mut channels: Option<&mut MiningChannels>,
    template_rx: Option<&TemplateReceiver>,
    anchor_weights: Option<&dyn AnchorWeights>,
    messages: Vec<Sv2Message>,
) -> Result<Vec<Vec<u8>>, String> {
    let mut frames = Vec::with_capacity(messages.len());
    for message in messages {
        let Sv2Message {
            extension_type,
            message_type,
            mut payload,
            channel_message,
        } = message;
        if extension_type == EXTENSIONS_NEGOTIATION && message_type == REQUEST_EXTENSIONS {
            frames.extend(negotiate_extensions(
                connection,
                channels.as_deref_mut(),
                &payload,
            )?);
            if connection.is_closing() {
                break;
            }
            continue;
        }
        if extension_type == PAYOUT_OUTPUTS_EXTENSION && connection.has_payout_outputs() {
            if message_type == VERIFY_PAYOUT_OUTPUTS {
                let identity_of = |user: &str| {
                    channels
                        .as_deref()
                        .and_then(|channels| channels.payout_identity(user))
                };
                // The chain line of the coinbase tag the answer writes.
                let share_chain_id =
                    current_template(template_rx).and_then(|prepared| prepared.share_chain_id());
                frames.extend(connection.handle_verify_payout_outputs(
                    &mut payload,
                    identity_of,
                    anchor_weights,
                    share_chain_id,
                )?);
            } else {
                frames.extend(connection.handle_payout_outputs(message_type, &mut payload)?);
            }
            continue;
        }
        if extension_type == LARGE_TEMPLATES_EXTENSION && connection.has_large_templates() {
            if message_type == SET_CUSTOM_MINING_JOB_COINBASE_OUTPUTS {
                let channels = match (channels.as_deref_mut(), connection.can_select_work()) {
                    (Some(channels), true) => channels,
                    _ => {
                        return Err(
                            "SetCustomMiningJob.CoinbaseOutputs on a connection that cannot set custom jobs"
                                .to_string(),
                        );
                    }
                };
                let max_coinbase_size = connection
                    .template_bounds()
                    .map_or(CHAIN_MAX_TX_SIZE, |bounds| bounds.max_coinbase_size);
                channels.on_custom_outputs_chunk(
                    &mut payload,
                    channel_message,
                    max_coinbase_size,
                )?;
                continue;
            }
            if channel_message {
                return Err(format!(
                    "large templates message type {message_type} with the channel bit set"
                ));
            }
            frames.extend(connection.handle_large_templates(message_type, &mut payload)?);
            continue;
        }
        if extension_type != 0 {
            return Err(format!(
                "unsupported Stratum V2 extension {extension_type:#06x}"
            ));
        }
        let responses = if message_type == MESSAGE_TYPE_SET_CUSTOM_MINING_JOB {
            let request =
                SetCustomMiningJob::from_bytes(&mut payload).map_err(|error| error.to_string())?;
            // The job ends its `0x06` chunks whatever the answer.
            let output_chunks = channels
                .as_deref_mut()
                .map(|channels| channels.take_custom_outputs(&request))
                .unwrap_or_default();
            if !connection.can_select_work() {
                custom_job_error(&request, "work-selection-not-negotiated")?
            } else if let Some(refusal) =
                connection.large_templates_refusal("SetCustomMiningJob")?
            {
                vec![refusal]
            } else if let Some(channels) = channels.as_mut() {
                match connection.take_declared_job(request.token.as_bytes()) {
                    Ok(declared) => {
                        channels
                            .install_custom_job(
                                &request,
                                output_chunks,
                                declared,
                                current_template(template_rx),
                            )
                            .await?
                    }
                    Err(_) => custom_job_error(&request, "invalid-mining-job-token")?,
                }
            } else {
                custom_job_error(&request, "mining-unavailable")?
            }
        } else if message_type == MESSAGE_TYPE_ALLOCATE_MINING_JOB_TOKEN {
            let request = AllocateMiningJobToken::from_bytes(&mut payload)
                .map_err(|error| error.to_string())?;
            check_printable(
                "AllocateMiningJobToken.user_identifier",
                request.user_identifier.as_bytes(),
            )?;
            let user_identifier = request.user_identifier.as_utf8_or_hex();
            let identity = channels
                .as_deref()
                .and_then(|channels| channels.payout_identity(&user_identifier));
            connection.on_allocate(request.request_id, &user_identifier, identity)?
        } else if message_type == MESSAGE_TYPE_PUSH_SOLUTION {
            if let Some(block) = connection.push_solution(&mut payload)? {
                match channels.as_deref() {
                    Some(channels) => channels.submit_pushed_solution(block).await,
                    None => warn!(
                        "PushSolution for block {} on a listener without mining: not submitted",
                        block.block_hash()
                    ),
                }
            }
            Vec::new()
        } else if is_mining_channel_message(message_type) {
            let channels = match (channels.as_mut(), connection.is_mining()) {
                (Some(channels), true) => channels,
                (Some(_), false) => return Err("mining channel before Mining setup".to_string()),
                (None, _) => return Err("mining channels are not enabled".to_string()),
            };
            let current = current_template(template_rx);
            channels.handle(message_type, &mut payload, current).await?
        } else {
            connection.handle_message(message_type, &mut payload)?
        };
        frames.extend(responses);
        if connection.is_closing() {
            break;
        }
    }
    Ok(frames)
}

/// The latest prepared template, for a new channel's first job and for the
/// share chain a `VerifyPayoutOutputs` answer's coinbase tag names.
///
/// Reads without marking the template seen: [`next_template`] must still
/// wake for it so every open channel gets the job. Marking it here dropped
/// a template that arrived while a share submission was being handled, and
/// the connection's channels kept mining the old one.
fn current_template(template_rx: Option<&TemplateReceiver>) -> Option<Arc<PreparedNotifyParams>> {
    template_rx.and_then(|receiver| receiver.borrow().clone())
}

/// Wait for the next prepared template. Never resolves without a template
/// watch, or once the notifier has dropped its sender.
async fn next_template(
    template_rx: Option<&mut TemplateReceiver>,
) -> Option<Arc<PreparedNotifyParams>> {
    match template_rx {
        Some(receiver) => match receiver.changed().await {
            Ok(()) => receiver.borrow_and_update().clone(),
            Err(_) => future::pending().await,
        },
        None => future::pending().await,
    }
}

#[cfg(test)]
mod tests;
