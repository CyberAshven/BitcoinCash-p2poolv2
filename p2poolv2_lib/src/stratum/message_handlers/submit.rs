// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::accounting::payout::simple_pplns::SimplePplnsShare;
use crate::stratum::pool_share::{
    PoolShare, emit_pool_share, get_true_difficulty, submit_found_block,
};
use crate::stratum::{
    difficulty_adjuster::DifficultyAdjusterTrait,
    error::{Error, StratumErrorCode},
    merge_disclosure::{SV1_MERGE_PROOF, sv1_merge_proof_params},
    messages::{
        ExtensionNotification, Message, Response, SetDifficultyNotification, SimpleRequest,
    },
    server::StratumContext,
    session::Session,
    work::{
        difficulty::validate::validate_bitcoin_difficulty,
        tracker::{JobDetails, JobId},
    },
};
use bitcoin::block::Header;
use serde_json::json;
use std::time::SystemTime;
use tracing::{debug, info};

/// The reply to a share whose nTime its job's nBits do not allow
/// ([`BlockTemplate::allows_ntime`]).
const NTIME_OUT_OF_RANGE: &str = "nTime out of range for the job's nBits";

/// Handle the "mining.submit" message
/// This function is called when a miner submits a share to the Stratum server.
/// It sends a response with the submission status.
///
/// Message format:
///
/// {"id": 1, "method": "mining.submit", "params": ["username", "jobid", "extranonce2", "nTime", "nonce"]}
/// Example message:
/// {"id": 1, "method": "mining.submit", "params": ["username", "4f", "fe36a31b00000000", "504e86ed", "e9695791"]}
/// We can also receive messages with version_mask as the last parameter
/// {"id": 1, "method": "mining.submit", "params": ["username", "jobid", "extranonce2", "nTime", "nonce", "version_mask"]}
/// Example message:
/// {"id": 1, "method": "mining.submit", "params": ["username", "4f", "fe36a31b00000000", "504e86ed", "e9695791", "1fffe000"]}
///
/// The extranonce2 must be exactly EXTRANONCE2_SIZE bytes (16 hex chars), else
/// the submission is rejected with an invalid params error.
///
/// Handling version mask, we check mask is valid and then apply it to the block header
///
/// Where an accepted share goes depends on the pool mode. In P2Poolv2 mode a
/// share meeting the pool target is emitted to the share chain. In Hydrapool
/// mode a share whose hash meets the session difficulty is queued for the PPLNS
/// share worker; it is never emitted.
///
/// On a test network a share whose nTime its job's nBits do not allow under
/// the minimum-difficulty rule ([`BlockTemplate::allows_ntime`]) is refused
/// before it is counted or submitted, so no block the node must refuse goes
/// out.
pub(crate) async fn handle_submit<'a, D: DifficultyAdjusterTrait>(
    message: SimpleRequest<'a>,
    session: &mut Session<D>,
    stratum_context: StratumContext,
) -> Result<Vec<Message<'a>>, Error> {
    debug!("Handling mining.submit message");
    if !session.subscribed {
        return Ok(vec![Message::Response(Response::new_error(
            message.id,
            StratumErrorCode::NotSubscribed,
        ))]);
    }
    if session.user_id.is_none() {
        return Ok(vec![Message::Response(
            Response::new_error(message.id, StratumErrorCode::UnauthorizedWorker)
                .with_message("Not authorized".to_string()),
        )]);
    }
    if message.params.len() < 5 {
        return Err(Error::InvalidParams("Missing parameters".into()));
    }

    let id = message.params[1]
        .as_ref()
        .ok_or_else(|| Error::InvalidParams("Missing job_id".into()))?;

    let job_id =
        u64::from_str_radix(id, 16).map_err(|_| Error::InvalidParams("Invalid job_id".into()))?;

    let job = match stratum_context.tracker_handle.get_job(JobId(job_id)) {
        Some(job) => job,
        None => {
            debug!("Job not found for job_id: {job_id}");
            return Ok(vec![Message::Response(Response::new_error(
                message.id,
                StratumErrorCode::JobNotFound,
            ))]);
        }
    };

    let current_difficulty = session.difficulty_adjuster.get_current_difficulty();

    // version mask from the session - we ignore different version mask sent in a submit message
    let version_mask = session.version_mask;

    // Validate the difficulty of the submitted share
    let validation_result =
        match validate_bitcoin_difficulty(&job, &message, &session.enonce1_hex, version_mask) {
            Ok(result) => result,
            Err(e) => {
                debug!("Share validation failed: {}", e);
                let response = Response::new_error(message.id, StratumErrorCode::OtherUnknown)
                    .with_message(e.to_string());
                return Ok(vec![Message::Response(response)]);
            }
        };

    // On a test network the minimum-difficulty rule ties the job's nBits to
    // the block's time; a share dated on the wrong side of the mark would be
    // a block the node refuses as bad-diffbits.
    if !job
        .blocktemplate
        .allows_ntime(validation_result.header.time)
    {
        debug!(
            "Share nTime {} is not allowed with job {job_id:x}'s nBits",
            validation_result.header.time
        );
        let response = Response::new_error(message.id, StratumErrorCode::OtherUnknown)
            .with_message(NTIME_OUT_OF_RANGE.to_string());
        return Ok(vec![Message::Response(response)]);
    }

    // Compute the block hash once; it is reused for dedup, the pool-target
    // check, and the true-difficulty calculation on this hot path.
    let block_hash = validation_result.header.block_hash();

    let is_new_share = stratum_context
        .tracker_handle
        .add_share(JobId(job_id), block_hash);

    if !is_new_share {
        return Ok(vec![Message::Response(Response::new_error(
            message.id,
            StratumErrorCode::DuplicateShare,
        ))]);
    }

    if validation_result.meets_bitcoin_difficulty {
        submit_found_block(
            &stratum_context,
            validation_result.header,
            validation_result.coinbase.clone(),
            &job,
        )
        .await?;
    }

    // Mining difficulties are tracked as `truediffone`, i.e. difficulty is computed relative to mainnet
    let truediff = get_true_difficulty(&block_hash);
    debug!("True difficulty: {}", truediff);

    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    // params[2] (extranonce2) and params[4] (nonce) are guaranteed present
    // because validate_bitcoin_difficulty already validated them above.
    let extranonce2 = message.params[2]
        .as_ref()
        .expect("validated by validate_bitcoin_difficulty");
    let nonce = message.params[4]
        .as_ref()
        .expect("validated by validate_bitcoin_difficulty");
    let stratum_share = SimplePplnsShare::new(
        session.user_id.unwrap(),
        current_difficulty,
        session.btcaddress.clone().unwrap_or_default(),
        session.workername.clone().unwrap_or_default(),
        timestamp,
        id.to_string(),
        extranonce2.to_string(),
        nonce.to_string(),
    );

    // The hash proves work only up to `truediff`. A share is credited at the
    // session difficulty, so it may only be stored when its hash meets that
    // difficulty. `ignore_difficulty` is a testing aid for the miner response
    // and metrics below; it must never open this gate.
    let hash_meets_session_difficulty = truediff >= current_difficulty as u128;

    emit_pool_share(
        &stratum_context,
        PoolShare {
            job_id: JobId(job_id),
            job: &job,
            header: validation_result.header,
            block_hash,
            coinbase: Some(&validation_result.coinbase),
            share: stratum_share.clone(),
            meets_credited_difficulty: hash_meets_session_difficulty,
        },
    )
    .await?;

    session.last_share_time = Some(SystemTime::now());

    // If we are in testing mode and ignoring difficulty, accept share as meeting current difficulty
    let meets_session_difficulty =
        stratum_context.ignore_difficulty || hash_meets_session_difficulty;

    if meets_session_difficulty {
        session
            .first_accepted_share
            .get_or_insert_with(SystemTime::now);
        let _ = stratum_context
            .metrics
            .record_share_accepted(stratum_share, truediff as u64)
            .await;
    } else {
        let _ = stratum_context.metrics.record_share_rejected().await;
    }

    let (new_difficulty, _is_first_share) = session.difficulty_adjuster.record_share_submission(
        truediff,
        job_id,
        session.suggested_difficulty,
        SystemTime::now(),
    );

    let mut response = vec![Message::Response(Response::new_ok(
        message.id,
        json!(meets_session_difficulty),
    ))];
    if let Some(difficulty) = new_difficulty {
        response.push(Message::SetDifficulty(SetDifficultyNotification::new(
            difficulty,
        )));
    }
    response.extend(token_win_messages(
        &stratum_context,
        session.merge_disclosure,
        JobId(job_id),
        &job,
        &validation_result.header,
        &validation_result.coinbase,
    ));
    Ok(response)
}

/// The proofs of the tokens a share wins, after its acknowledgement: each
/// is logged with the node's wins, and a miner who asked for `pickaxe-merge`
/// gets it as a `pickaxe.merge_proof`. A share wins a token when its hash
/// meets the token's target, whether or not it meets the session's
/// difficulty: the token does not know P2Pool's targets.
fn token_win_messages<'a>(
    stratum_context: &StratumContext,
    merge_disclosure: bool,
    job_id: JobId,
    job: &JobDetails,
    header: &Header,
    coinbase: &bitcoin::Transaction,
) -> Vec<Message<'a>> {
    let Some(tokens) = &job.merge_tokens else {
        return Vec::new();
    };
    let job_id_hex = format!("{job_id:016x}");
    let wins = tokens.wins(
        header,
        coinbase,
        &job.template_merkle_branches,
        stratum_context.token_asert(),
        stratum_context.bch_prev_tick_info(&header.prev_blockhash),
    );
    let mut messages = Vec::with_capacity(wins.len());
    for win in &wins {
        info!(
            "Share {} on job {job_id_hex} wins token {}",
            header.block_hash(),
            hex::encode(win.category)
        );
        if let Some(logs) = &stratum_context.merge_mining_logs {
            logs.log_sv1_win(&job_id_hex, tokens, win);
        }
        if merge_disclosure {
            messages.push(Message::Extension(ExtensionNotification::new(
                SV1_MERGE_PROOF,
                sv1_merge_proof_params(&job_id_hex, win),
            )));
        }
    }
    messages
}

#[cfg(test)]
mod handle_submit_tests;
