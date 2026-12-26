// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

pub mod receivers;
pub mod senders;

use crate::node::SwarmSend;
use crate::node::messages::{GetData, Message};
use crate::node::organise_worker::CandidateChangedSignal;
use crate::node::p2p_message_handlers::receivers::bch_headers::learn_carried_bch_headers;
use crate::node::p2p_message_handlers::receivers::block_receiver::BlockReceiverHandle;
use crate::node::request_response_handler::block_fetcher::BlockFetcherHandle;
use crate::node::validation_worker::ValidationSender;
use crate::node::weak_share_worker::{WeakShareEvent, WeakShareEventSender};
use crate::service::p2p_service::RequestContext;
#[cfg(test)]
#[mockall_double::double]
use crate::shares::chain::chain_store_handle::ChainStoreHandle;
#[cfg(not(test))]
use crate::shares::chain::chain_store_handle::ChainStoreHandle;
use crate::shares::transaction_pool::{ShareTransactionPool, SubmitOutcome, TransactionSource};
use crate::shares::validation::ShareValidator;
use crate::shares::weak::WeakShare;
use crate::shares::weak_pool::WeakShareSource;
use crate::utils::time_provider::TimeProvider;
use bitcoin::BlockHash;
use receivers::getblocks::handle_getblocks;
use receivers::getdata::{handle_getdata_block, handle_getdata_txid, handle_getdata_weak_share};
use receivers::getheaders::handle_getheaders;
use receivers::handshake::handle_handshake;
use receivers::inventory::handle_inventory;
use receivers::request_missing_blocks::request_headers_for_missing_blocks;
use receivers::share_blocks::{handle_share_block, report_block_not_delivered};
use receivers::share_headers::handle_share_headers;
use receivers::share_with_weak_hashes::{
    handle_get_carried_weak_shares, handle_share_with_weak_hashes,
};
use receivers::share_without_payouts::handle_share_without_payouts;
use std::error::Error;
use std::sync::Arc;
use tokio::sync::mpsc;
use tracing::{debug, error};

/// Most headers a `ShareHeaders` response carries (before completing the
/// last height).
///
/// Sized so the worst case fits `MAX_P2P_MESSAGE_SIZE`: every header with
/// worst-case fields, its bitcoin merkle root included, and its own coinbase
/// branch of `MAX_COINBASE_MERKLE_BRANCH_LENGTH` (32) entries and a declared
/// BCH coinbase descriptor -- 1,584 bytes a header, so 600 headers plus a
/// dense height of 20 take about 982 KB. Real batches omit the root and
/// share a branch per block template, at well under 1 KB a header.
/// `test_full_share_headers_response_fits_max_message_size` guards it.
pub(crate) const MAX_HEADERS_IN_RESPONSE: usize = 600;

/// The Tower service that processes inbound P2P requests.
pub async fn handle_request<C: Send + Sync + 'static, T: TimeProvider + Send + Sync>(
    ctx: RequestContext<C, T>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    debug!("Received request {} from peer: {}", ctx.request, ctx.peer);
    match ctx.request {
        Message::GetShareHeaders(request) => {
            handle_getheaders(
                request,
                ctx.chain_store_handle,
                ctx.response_channel,
                ctx.swarm_tx,
            )
            .await
        }
        Message::GetShareBlocks(block_hashes, stop_block_hash) => {
            handle_getblocks(
                block_hashes,
                stop_block_hash,
                ctx.chain_store_handle,
                ctx.response_channel,
                ctx.swarm_tx,
            )
            .await
        }
        Message::Inventory(inventory) => {
            let weak_fetch_tx = ctx
                .weak_share_tx
                .as_ref()
                .map(|sender| sender.fetch_sender());
            handle_inventory(
                inventory,
                ctx.peer,
                ctx.chain_store_handle,
                ctx.response_channel,
                ctx.swarm_tx,
                weak_fetch_tx,
            )
            .await
        }
        Message::NotFound(not_found) => {
            handle_not_found_request(not_found, ctx.peer, ctx.response_channel, ctx.swarm_tx).await
        }
        Message::GetData(get_data) => {
            debug!("Received get data: {:?}", get_data);
            match get_data {
                GetData::Block(block_hash) => {
                    handle_getdata_block(
                        block_hash,
                        ctx.chain_store_handle,
                        ctx.response_channel,
                        ctx.swarm_tx,
                    )
                    .await
                }
                GetData::Txid(txid) => {
                    handle_getdata_txid(txid, ctx.response_channel, ctx.swarm_tx).await
                }
                GetData::WeakShare(hash) => {
                    // Clone the pool handle so this await does not borrow the
                    // sender. The clone shares the worker's pool.
                    let weak_pool = ctx.weak_share_tx.as_ref().map(|sender| sender.pool());
                    handle_getdata_weak_share(
                        hash,
                        weak_pool.as_ref(),
                        ctx.response_channel,
                        ctx.swarm_tx,
                    )
                    .await
                }
            }
        }
        Message::Transaction(transaction) => {
            handle_share_transaction(
                transaction,
                ctx.peer,
                ctx.share_transaction_pool.as_ref(),
                ctx.response_channel,
                ctx.swarm_tx,
            )
            .await
        }
        Message::WeakShare(weak_share) => {
            handle_weak_share(
                weak_share,
                ctx.peer,
                ctx.weak_share_tx.as_ref(),
                ctx.response_channel,
                ctx.swarm_tx,
            )
            .await
        }
        Message::Handshake(handshake_data) => {
            handle_handshake(
                handshake_data,
                ctx.peer,
                ctx.chain_store_handle,
                ctx.response_channel,
                ctx.swarm_tx,
            )
            .await
        }
        Message::ShareBlock(share_block, bch_headers) => {
            if let Err(err) = ctx
                .swarm_tx
                .send(SwarmSend::Response(ctx.response_channel, Message::Ack))
                .await
            {
                error!("Failed to send ShareBlock ack to peer {}: {err}", ctx.peer);
                return Err(format!("Failed to send ShareBlock ack: {err}").into());
            }
            learn_carried_bch_headers(
                &bch_headers,
                &ctx.chain_store_handle,
                ctx.share_validator.as_ref(),
            )
            .await?;
            // The block receiver drops a share naming a parent or uncle with
            // no known header; asking for headers brings it back.
            let ancestors: Vec<BlockHash> =
                std::iter::once(share_block.header.prev_share_blockhash)
                    .chain(share_block.header.uncles.iter().copied())
                    .collect();
            handle_share_block(
                share_block,
                ctx.peer,
                &ctx.chain_store_handle,
                ctx.validation_tx,
                &ctx.block_receiver_handle,
                &ctx.block_fetcher_handle,
                ctx.share_validator.as_ref(),
            )
            .await?;
            request_headers_for_missing_blocks(
                &ancestors,
                ctx.peer,
                ctx.chain_store_handle,
                ctx.swarm_tx,
            )
            .await
        }
        Message::ShareWithWeakHashes(share, bch_headers) => {
            if let Err(err) = ctx
                .swarm_tx
                .send(SwarmSend::Response(ctx.response_channel, Message::Ack))
                .await
            {
                error!(
                    "Failed to send ShareWithWeakHashes ack to peer {}: {err}",
                    ctx.peer
                );
                return Err(format!("Failed to send ShareWithWeakHashes ack: {err}").into());
            }
            learn_carried_bch_headers(
                &bch_headers,
                &ctx.chain_store_handle,
                ctx.share_validator.as_ref(),
            )
            .await?;
            let header = &share.share_block().header;
            let ancestors: Vec<BlockHash> = std::iter::once(header.prev_share_blockhash)
                .chain(header.uncles.iter().copied())
                .collect();
            handle_share_with_weak_hashes(
                share,
                ctx.peer,
                &ctx.chain_store_handle,
                ctx.validation_tx,
                &ctx.block_receiver_handle,
                &ctx.block_fetcher_handle,
                &ctx.share_validator,
                ctx.weak_share_tx.as_ref(),
                ctx.swarm_tx.clone(),
            )
            .await?;
            request_headers_for_missing_blocks(
                &ancestors,
                ctx.peer,
                ctx.chain_store_handle,
                ctx.swarm_tx,
            )
            .await
        }
        Message::ShareWithoutPayouts(share, bch_headers) => {
            if let Err(err) = ctx
                .swarm_tx
                .send(SwarmSend::Response(ctx.response_channel, Message::Ack))
                .await
            {
                error!(
                    "Failed to send ShareWithoutPayouts ack to peer {}: {err}",
                    ctx.peer
                );
                return Err(format!("Failed to send ShareWithoutPayouts ack: {err}").into());
            }
            learn_carried_bch_headers(
                &bch_headers,
                &ctx.chain_store_handle,
                ctx.share_validator.as_ref(),
            )
            .await?;
            let header = &share.share_block().header;
            let ancestors: Vec<BlockHash> = std::iter::once(header.prev_share_blockhash)
                .chain(header.uncles.iter().copied())
                .collect();
            handle_share_without_payouts(
                share,
                ctx.peer,
                &ctx.chain_store_handle,
                ctx.validation_tx,
                &ctx.block_receiver_handle,
                &ctx.block_fetcher_handle,
                &ctx.share_validator,
                ctx.weak_share_tx.as_ref(),
                ctx.coinbase_rebuilder.as_ref(),
                ctx.swarm_tx.clone(),
            )
            .await?;
            request_headers_for_missing_blocks(
                &ancestors,
                ctx.peer,
                ctx.chain_store_handle,
                ctx.swarm_tx,
            )
            .await
        }
        Message::GetCarriedWeakShares(share_hash, weak_hashes) => {
            handle_get_carried_weak_shares(
                share_hash,
                weak_hashes,
                ctx.chain_store_handle,
                ctx.response_channel,
                ctx.swarm_tx,
            )
            .await
        }
        Message::OutOfBand(message) => {
            let response = match &ctx.notes {
                Some(notes) => notes.answer(ctx.peer, message),
                None => message.answer_without_service(),
            };
            if let Err(error) = ctx
                .swarm_tx
                .send(SwarmSend::Response(ctx.response_channel, response))
                .await
            {
                error!(
                    "Failed to answer out-of-band message of {}: {error}",
                    ctx.peer
                );
                return Err(format!("Failed to answer out-of-band message: {error}").into());
            }
            Ok(())
        }
        other => {
            debug!("Unexpected request type {other}");
            Ok(())
        }
    }
}

/// Answer a `NotFound` a peer sent as a request with `Ack`. A peer sends
/// `NotFound` only as a response, so nothing is done with it, but the answer
/// closes the peer's stream now instead of at its request timeout.
async fn handle_not_found_request<C: Send + Sync>(
    not_found: GetData,
    peer: libp2p::PeerId,
    response_channel: C,
    swarm_tx: mpsc::Sender<SwarmSend<C>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    debug!("Received not found request {not_found:?} from peer {peer}, acking");
    if let Err(error) = swarm_tx
        .send(SwarmSend::Response(response_channel, Message::Ack))
        .await
    {
        error!("Failed to send NotFound ack to peer {peer}: {error}");
        return Err(format!("Failed to send NotFound ack: {error}").into());
    }
    Ok(())
}

/// Handle a share transaction a peer relayed: acknowledge it, then offer it
/// to the share transaction pool, which checks it, rate limits peers and
/// relays it on when it is new. A transaction the pool refuses is dropped
/// without penalising the peer: it may only have lost a race with another
/// spend or a new share. A node without a pool (Bitcoin) only acknowledges.
async fn handle_share_transaction<C: Send + Sync>(
    transaction: bitcoin::Transaction,
    peer: libp2p::PeerId,
    share_transaction_pool: Option<&ShareTransactionPool>,
    response_channel: C,
    swarm_tx: mpsc::Sender<SwarmSend<C>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    if let Err(error) = swarm_tx
        .send(SwarmSend::Response(response_channel, Message::Ack))
        .await
    {
        error!("Failed to send Transaction ack to peer {peer}: {error}");
        return Err(format!("Failed to send Transaction ack: {error}").into());
    }
    let Some(pool) = share_transaction_pool else {
        debug!("Ignoring share transaction from peer {peer}: this node keeps no pool");
        return Ok(());
    };
    match pool.submit(transaction, TransactionSource::Peer(peer)) {
        Ok(SubmitOutcome::Accepted(txid)) => {
            debug!("Accepted share transaction {txid} from peer {peer}")
        }
        Ok(SubmitOutcome::AlreadyInPool(_)) => {}
        Err(rejection) => debug!("Refused share transaction from peer {peer}: {rejection}"),
    }
    Ok(())
}

/// Handle a weak share a peer relayed: acknowledge it, then hand it to the
/// weak share worker, which checks it once, rate limits the peer and pools
/// and relays it on when it passes. A full worker queue drops it: weak shares
/// are many and small, and a peer that relays a valid one relays it to every
/// peer. A node without the worker (Bitcoin, Hydrapool) only acknowledges.
async fn handle_weak_share<C: Send + Sync>(
    weak_share: WeakShare,
    peer: libp2p::PeerId,
    weak_share_tx: Option<&WeakShareEventSender>,
    response_channel: C,
    swarm_tx: mpsc::Sender<SwarmSend<C>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    if let Err(error) = swarm_tx
        .send(SwarmSend::Response(response_channel, Message::Ack))
        .await
    {
        error!("Failed to send WeakShare ack to peer {peer}: {error}");
        return Err(format!("Failed to send WeakShare ack: {error}").into());
    }
    let Some(weak_share_tx) = weak_share_tx else {
        debug!("Ignoring weak share from peer {peer}: this node keeps no weak pool");
        return Ok(());
    };
    let pow_hash = weak_share.pow_hash();
    if weak_share_tx
        .try_send(WeakShareEvent {
            weak_share,
            source: WeakShareSource::Peer(peer),
        })
        .is_err()
    {
        debug!("Weak share queue full, dropping weak share {pow_hash} from peer {peer}");
    }
    Ok(())
}

/// Handle a response message received from a peer.
///
/// Unlike handle_request, this is called directly without the Tower service
/// layers (rate limiting, inactivity tracking). Responses are solicited by
/// us and libp2p only delivers them for matching outstanding requests, so
/// peer-protection middleware is unnecessary.
///
/// The swarm_tx channel is provided so that individual response handlers can
/// send follow-up messages (e.g. GetShareBlocks after receiving ShareHeaders)
/// back to the peer.
///
/// An error is only logged, and the peer stays connected. A share that came
/// with a carried header failing its check is therefore reported to the
/// block fetcher before the error is returned, or the fetch of that share
/// would wait for its timeout.
#[allow(clippy::too_many_arguments)] // wiring constructor: each parameter is a distinct collaborator, a params struct would only move the list
pub async fn handle_response<C: Send + Sync>(
    peer: libp2p::PeerId,
    response: Message,
    chain_store_handle: ChainStoreHandle,
    swarm_tx: mpsc::Sender<SwarmSend<C>>,
    block_fetcher_handle: BlockFetcherHandle,
    validation_tx: ValidationSender,
    candidate_changed_signal: &CandidateChangedSignal,
    block_receiver_handle: BlockReceiverHandle,
    share_validator: Arc<dyn ShareValidator + Send + Sync>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    debug!("Received response {} from peer: {}", response, peer);
    match response {
        Message::ShareHeaders(share_headers) => handle_share_headers(
            peer,
            share_headers,
            chain_store_handle,
            swarm_tx,
            block_fetcher_handle,
            candidate_changed_signal,
            share_validator.as_ref(),
        )
        .await
        .map_err(|e| {
            error!("Error handling received share headers: {}", e);
            e
        }),
        Message::ShareBlock(share_block, bch_headers) => {
            if let Err(error) = learn_carried_bch_headers(
                &bch_headers,
                &chain_store_handle,
                share_validator.as_ref(),
            )
            .await
            {
                report_block_not_delivered(&block_fetcher_handle, share_block.block_hash(), peer)
                    .await;
                return Err(error);
            }
            handle_share_block(
                share_block,
                peer,
                &chain_store_handle,
                validation_tx,
                &block_receiver_handle,
                &block_fetcher_handle,
                share_validator.as_ref(),
            )
            .await
            .map_err(|e| {
                error!("Failed to add share from response: {}", e);
                format!("Failed to add share from response: {e}").into()
            })
        }
        Message::NotFound(get_data) => {
            debug!("Received not found response from peer: {}", peer);
            match get_data {
                GetData::Block(block_hash) => {
                    report_block_not_delivered(&block_fetcher_handle, block_hash, peer).await;
                }
                GetData::Txid(_) => {}
                // Peeled off before the response worker once weak-share fetches
                // are delivered on their own channel. Nothing to do here.
                GetData::WeakShare(_) => {}
            }
            Ok(())
        }
        Message::Ack => {
            debug!("Received Ack response from peer: {}", peer);
            Ok(())
        }
        other => {
            debug!("Unexpected response type from peer {}: {}", peer, other);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests;
